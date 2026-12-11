"""Offline tests for preparing manual and automatic releases without pushing."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

PACKAGING = Path(__file__).resolve().parent


class PrepareReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cupel-prepare-release-test-")
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.work = root / "checkout"
        self.work.mkdir()
        tools = root / "tools"
        tools.mkdir()
        cargo = tools / "cargo"
        cargo.write_text("""#!/bin/sh
set -eu
[ "$*" = 'update --workspace' ]
[ "${FAIL_CARGO:-0}" = 0 ]
awk -F '"' '/^version = / { print $2; exit }' Cargo.toml > Cargo.lock
""")
        cargo.chmod(0o755)
        self.env = {**os.environ, "PATH": f"{tools}{os.pathsep}{os.defpath}"}
        self.event = root / "event.json"
        self.git("init", "--initial-branch=main")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.com")
        self.git("config", "commit.gpgsign", "false")
        (self.work / "Cargo.toml").write_text('[workspace.package]\nversion = "0.33.10"\n')
        (self.work / "Cargo.lock").write_text("0.33.10\n")
        (self.work / "CHANGELOG.md").write_text("# Changelog\n\n## [v0.33.10] - 2026-10-27\n\n- Previous release\n")
        self.git("add", ".")
        self.git("commit", "-m", "previous release")
        self.git("tag", "v0.33.10")
        (self.work / "README.md").write_text("Example change\n")
        self.git("add", ".")
        self.git("commit", "-m", "example change")
        self.head = self.git("rev-parse", "HEAD")

    def git(self, *args):
        return subprocess.run(
            ["git", *args], cwd=self.work, env=self.env,
            capture_output=True, text=True, check=True, timeout=10,
        ).stdout.strip()

    def prepare(self, tag="v0.33.11"):
        return subprocess.run(
            ["sh", str(PACKAGING / "prepare-release.sh"), tag],
            cwd=self.work, env=self.env, capture_output=True, text=True, timeout=30,
        )

    def prepare_merge(self, number, body, author="OWNER"):
        self.event.write_text(json.dumps({
            "pull_request": {"number": number, "body": body, "author_association": author},
        }))
        result = subprocess.run(
            [sys.executable, str(PACKAGING / "prepare-merge-release.py")],
            cwd=self.work, env={**self.env, "GITHUB_EVENT_PATH": str(self.event)},
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def test_prepares_only_metadata_without_committing_or_tagging(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "HEAD"), self.head)
        self.assertEqual(self.git("tag", "--list"), "v0.33.10")
        self.assertEqual(self.git("diff", "--cached", "--name-only"), "")
        self.assertEqual(
            self.git("diff", "--name-only").splitlines(),
            ["CHANGELOG.md", "Cargo.lock", "Cargo.toml"],
        )
        changelog = (self.work / "CHANGELOG.md").read_text()
        self.assertIn("## [v0.33.11]", changelog)
        self.assertIn("- example change", changelog)
        self.assertNotIn("- previous release", changelog)
        self.assertIn('version = "0.33.11"', (self.work / "Cargo.toml").read_text())
        self.assertEqual((self.work / "Cargo.lock").read_text(), "0.33.11\n")

    def test_preparing_twice_is_idempotent(self):
        self.assertEqual(self.prepare().returncode, 0)
        prepared = self.git("diff")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("diff"), prepared)

    def test_existing_tag_backfill_excludes_later_commits(self):
        self.git("tag", "v0.33.11")
        (self.work / "LATER.md").write_text("later\n")
        self.git("add", ".")
        self.git("commit", "-m", "later change")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        changelog = (self.work / "CHANGELOG.md").read_text()
        self.assertIn("- example change", changelog)
        self.assertNotIn("- later change", changelog)

    def test_invalid_tag_does_not_modify_files(self):
        for tag in ("0.33.11", "v0.33", "vnot-a-version"):
            with self.subTest(tag=tag):
                self.assertNotEqual(self.prepare(tag).returncode, 0)
                self.assertEqual(self.git("status", "--porcelain"), "")

    def test_prerelease_tag(self):
        result = self.prepare("v0.33.11-beta.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('version = "0.33.11-beta.1"', (self.work / "Cargo.toml").read_text())

    def test_first_release_uses_all_history(self):
        self.git("tag", "-d", "v0.33.10")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        changelog = (self.work / "CHANGELOG.md").read_text()
        self.assertIn("- previous release", changelog)
        self.assertIn("- example change", changelog)

    def test_cargo_failure_does_not_write_changelog(self):
        original = (self.work / "CHANGELOG.md").read_text()
        self.env["FAIL_CARGO"] = "1"
        self.assertNotEqual(self.prepare().returncode, 0)
        self.assertEqual((self.work / "CHANGELOG.md").read_text(), original)
        self.assertEqual(self.git("rev-parse", "HEAD"), self.head)

    def test_merge_without_an_eligible_description_does_not_tag(self):
        cases = [
            (None, "OWNER"),
            ("Use `Changelog: fixed` to release", "OWNER"),
            ("Changlog: refact", "OWNER"),
            ("Changelog: added", "NONE"),
        ]
        for body, author in cases:
            with self.subTest(body=body, author=author):
                self.assertEqual(self.prepare_merge(1, body, author), "")
        self.assertEqual(self.git("tag", "--list"), "v0.33.10")
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_merge_rerun_preserves_original_tag(self):
        self.assertEqual(self.prepare_merge(1, "Changelog: fixed"), "v0.33.11")
        tagged = self.git("rev-parse", "v0.33.11")
        self.assertEqual(self.git("rev-parse", "v0.33.11^"), self.head)
        self.assertEqual(self.git("rev-parse", "main"), self.head)
        self.git("switch", "main")
        self.assertEqual(self.prepare_merge(1, "Changelog: added"), "v0.33.11")
        self.assertEqual(self.git("rev-parse", "v0.33.11"), tagged)
        self.assertEqual(self.git("tag", "--list"), "v0.33.10\nv0.33.11")

    def test_patch_directives_are_independent(self):
        for directive in ("changed", "fixed", "patched"):
            with self.subTest(directive=directive):
                self.assertEqual(self.prepare_merge(1, f"Changlog: {directive}"), "v0.33.11")
                self.git("switch", "main")
                self.git("tag", "-d", "v0.33.11")

    def test_successive_merges_use_previous_tag_only_release(self):
        body = "## Summary\r\nRelease the feature.\r\n\r\nChangelog: fixed\r\nChanglog: added"
        self.git("tag", "v9.0.0-rc.1")
        notes = self.work / "CHANGELOG.md"
        with notes.open("a") as changelog:
            changelog.write("\n## [Unreleased]\n\n- A hand-written entry\n  with a continuation.\n")
        self.git("commit", "-am", "document the feature")
        self.assertEqual(self.prepare_merge(1, body, "MEMBER"), "v0.34.0")
        self.git("switch", "main")
        with notes.open("a") as changelog:
            changelog.write("- Another hand-written entry\n")
        (self.work / "README.md").write_text("Another change\n")
        self.git("commit", "-am", "second change")
        self.assertEqual(self.prepare_merge(2, "Changlog: patched"), "v0.34.1")

        changelog = self.git("show", "v0.34.1:CHANGELOG.md")
        new_section, prior_section = changelog.split("## [v0.34.0]", 1)
        self.assertIn("## [v0.34.1]", new_section)
        self.assertNotIn("## [Unreleased]", changelog)
        self.assertIn("- Another hand-written entry", new_section)
        self.assertNotIn("- A hand-written entry", new_section)
        self.assertIn("- A hand-written entry\n  with a continuation.", prior_section)
        self.assertIn("- second change", new_section)
        self.assertNotIn("- example change", new_section)
        self.assertIn("- example change", prior_section)
        self.assertEqual(self.git("show", "v0.34.1:Cargo.lock"), "0.34.1")

        self.git("switch", "--detach", self.head)
        self.assertEqual(self.prepare_merge(3, body), "")

    def test_published_release_sync_updates_workspace_and_keeps_newer_notes(self):
        notes = self.work / "CHANGELOG.md"
        shipped = "- A released entry\n  with a continuation.\n"
        pending = "- A newer entry\n  with its own continuation.\n"
        _, history = notes.read_text().split("\n\n", 1)
        original = f"# Changelog\n\n## [Unreleased]\n\n{shipped}\n{history}"
        notes.write_text(original)
        self.git("commit", "-am", "document the feature")
        self.assertEqual(self.prepare_merge(1, "Changelog: fixed"), "v0.33.11")

        self.git("switch", "main")
        notes.write_text(original.replace(shipped, shipped + pending))
        self.git("commit", "-am", "document a newer change")

        def sync():
            result = subprocess.run(
                [sys.executable, str(PACKAGING / "sync-release-changelog.py"), "v0.33.11", "2026-10-29"],
                cwd=self.work, env=self.env, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

        sync()
        updated = notes.read_text()
        unreleased, released = updated.split("## [v0.33.11] - 2026-10-29\n", 1)
        self.assertEqual(unreleased, "# Changelog\n\n## [Unreleased]\n\n" + pending + "\n")
        self.assertIn(shipped, released)
        self.assertNotIn(pending, released)
        self.assertIn("## [v0.33.10] - 2026-10-27", released)
        self.assertEqual((self.work / "Cargo.toml").read_text(), '[workspace.package]\nversion = "0.33.11"\n')
        self.assertEqual((self.work / "Cargo.lock").read_text(), "0.33.11\n")
        self.assertEqual(self.git("diff", "--name-only").splitlines(), ["CHANGELOG.md", "Cargo.lock", "Cargo.toml"])
        self.git("commit", "-am", "changelog: refresh unreleased")
        sync()
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_unreleased_refresh_replaces_the_preview_since_the_latest_stable_tag(self):
        self.assertEqual(self.prepare().returncode, 0)
        self.git("commit", "-am", "changelog: v0.33.11")
        self.git("tag", "v0.33.11")
        self.git("commit", "--allow-empty", "-m", "changelog: refresh unreleased")
        self.git("commit", "--allow-empty", "-m", "unreleased change")
        self.git("tag", "v9.0.0-rc.1")
        preview = self.work / "CHANGELOG.unreleased.md"
        preview.write_text("Outdated preview\n")
        result = subprocess.run(
            ["sh", str(PACKAGING / "update-changelog.sh"), "Unreleased", preview.name],
            cwd=self.work, env=self.env, capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(preview.read_text(), "## [Unreleased]\n\n- unreleased change\n")
        self.assertEqual(self.git("status", "--porcelain"), "?? CHANGELOG.unreleased.md")


if __name__ == "__main__":
    unittest.main()
