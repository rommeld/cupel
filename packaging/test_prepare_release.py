"""Offline tests for preparing manual and automatic releases without pushing."""

import itertools
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

PACKAGING = Path(__file__).resolve().parent
REPOSITORY = "example/cupel"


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
version=$(awk -F '"' '/^version = / { print $2; exit }' Cargo.toml)
{ printf '%s\n' "$version"; tail -n +2 Cargo.lock; } > Cargo.lock.tmp
mv Cargo.lock.tmp Cargo.lock
""")
        cargo.chmod(0o755)
        self.env = {**os.environ, "PATH": f"{tools}{os.pathsep}{os.defpath}"}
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
        candidate = self.candidate(self.pr(number, body, author))
        return self.prepare_candidate(json.loads(candidate)) if candidate else ""

    def script(self, name, *args, data=None, env=None):
        return subprocess.run(
            [sys.executable, str(PACKAGING / name), *args], cwd=self.work,
            env={**self.env, **(env or {})}, input=json.dumps(data),
            capture_output=True, text=True, timeout=30,
        )

    def pr(self, number, body, author):
        return {
            "number": number, "body": body, "author_association": author,
            "merged_at": "2026-10-28T00:00:00Z", "merge_commit_sha": self.git("rev-parse", "HEAD"),
            "base": {"ref": "main"}, "head": {"ref": "topic", "repo": {"full_name": REPOSITORY}},
        }

    def candidate(self, *prs):
        result = self.script("prepare-merge-release.py", "candidate", data=[list(prs)], env={
            "GITHUB_REPOSITORY": REPOSITORY, "GITHUB_SHA": self.git("rev-parse", "HEAD"),
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def prepare_candidate(self, release):
        result = self.script("prepare-merge-release.py", "prepare", data=release)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def release_notes(self, tag):
        self.git("switch", "--detach", tag)
        result = self.script("release-notes.py", tag, f"https://github.com/{REPOSITORY}")
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def sync(self, *tags):
        result = self.script("sync-release-metadata.py", data=[[
            {"tag_name": tag, "published_at": "2026-10-28T00:00:00Z", "draft": False, "prerelease": False}
            for tag in tags
        ]])
        self.assertEqual(result.returncode, 0, result.stderr)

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

    def test_only_trusted_exact_merge_can_trigger_release_across_pr_combinations(self):
        invalid = []
        template = self.pr(1, "Changelog: fixed", "OWNER")
        for number, (merged, same_commit, main, local) in enumerate(
            itertools.product((False, True), repeat=4), start=1
        ):
            if merged and same_commit and main and local:
                continue
            invalid.append({
                **template,
                "number": number,
                "merged_at": template["merged_at"] if merged else None,
                "merge_commit_sha": self.head if same_commit else "0" * 40,
                "base": {"ref": "main" if main else "topic"},
                "head": {"ref": "topic", "repo": {"full_name": REPOSITORY if local else "fork/cupel"}},
            })
        for author in ("NONE", "CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR"):
            invalid.append(self.pr(len(invalid) + 1, "Changelog: fixed", author))
        self.assertEqual(self.candidate(*invalid), "")
        for author, action in itertools.product(("OWNER", "MEMBER", "COLLABORATOR"),
                                                ("fixed", "changed", "patched", "added")):
            with self.subTest(author=author, action=action):
                pr = self.pr(100, f"Summary\r\nChangelog: {action}\r\n", author)
                result = json.loads(self.candidate(*invalid, pr))
                bump = "minor" if action == "added" else "patch"
                self.assertEqual(result, {"sha": self.head, "number": 100, "bump": bump})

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
        self.assertEqual(self.prepare_merge(1, None), "v0.33.11")
        self.assertEqual(self.git("rev-parse", "v0.33.11"), tagged)
        self.assertEqual(self.git("tag", "--list"), "v0.33.10\nv0.33.11")

    def test_only_the_exact_merge_result_can_release(self):
        base = self.git("rev-parse", "HEAD^1")
        self.git("switch", "-c", "topic", base)
        self.git("commit", "--allow-empty", "-m", "topic")
        topic = self.git("rev-parse", "HEAD")
        self.git("switch", "main")
        for merge in ("reverse parents", "merge", "squash", "rebase"):
            with self.subTest(merge=merge):
                self.git("reset", "--hard", self.head)
                if merge == "reverse parents":
                    self.git("switch", "--detach", topic)
                    self.git("merge", "--no-ff", "main", "-m", "reverse merge")
                    self.assertEqual(self.git("rev-parse", "HEAD^1"), topic)
                elif merge == "merge":
                    self.git("merge", "--no-ff", "topic", "-m", "merge")
                elif merge == "squash":
                    self.git("merge", "--squash", "topic")
                    self.git("commit", "--allow-empty", "-m", "squash")
                else:
                    self.git("cherry-pick", "--allow-empty", topic)
                sha = self.git("rev-parse", "HEAD")
                pr = self.pr(1, None, "OWNER")
                self.assertEqual(self.candidate(pr), "")
                pr["body"] = "Changelog: fixed"
                self.assertEqual(self.candidate(dict(pr, merge_commit_sha=topic)), "")
                tag = self.prepare_candidate(json.loads(self.candidate(pr)))
                self.assertEqual(self.git("rev-parse", f"{tag}^"), sha)
                self.git("switch", "main")
                self.git("tag", "-d", tag)
                self.git("commit", "--allow-empty", "-m", "later push")
                release = {"sha": sha, "number": 1, "bump": "patch"}
                result = self.script("prepare-merge-release.py", "prepare", data=release)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("does not match the checked merge SHA", result.stderr)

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
        first_merge = self.git("rev-parse", "v0.34.0^")
        first_notes = self.release_notes("v0.34.0")
        self.assertIn("- A hand-written entry", first_notes)
        self.assertIn("/compare/v0.33.10...v0.34.0", first_notes)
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
        self.assertIn('version = "0.34.1"', self.git("show", "v0.34.1:Cargo.toml"))
        self.assertEqual(self.git("show", "v0.34.1:Cargo.lock"), "0.34.1")
        self.assertIn('version = "0.33.10"', self.git("show", "main:Cargo.toml"))
        self.assertEqual(self.git("show", "main:Cargo.lock"), "0.33.10")
        self.assertNotIn("## [v0.34.0]", self.git("show", "main:CHANGELOG.md"))

        second_notes = self.release_notes("v0.34.1")
        self.assertIn("- Another hand-written entry", second_notes)
        self.assertNotIn("- A hand-written entry", second_notes)
        self.assertIn("/compare/v0.34.0...v0.34.1", second_notes)
        self.git("switch", "--detach", first_merge)
        self.assertEqual(self.prepare_merge(1, None), "v0.34.0")
        self.assertEqual(self.release_notes("v0.34.0"), first_notes)

        self.git("switch", "--detach", self.head)
        self.assertEqual(self.prepare_merge(3, body), "")

    def test_first_automatic_release_notes_have_no_compare_link(self):
        self.git("tag", "-d", "v0.33.10")
        tag = self.prepare_merge(1, "Changelog: fixed")
        notes = self.release_notes(tag)
        self.assertIn("- example change", notes)
        self.assertNotIn("/compare/", notes)

    def test_sync_preserves_intervening_main_edits_and_never_rolls_back(self):
        notes = self.work / "CHANGELOG.md"
        notes.write_text(notes.read_text() + "\n## [Unreleased]\n\n- First release note\n")
        self.git("commit", "-am", "first change")
        first = self.prepare_merge(1, "Changelog: fixed")
        self.git("switch", "main")
        self.sync(first)
        self.git("commit", "-am", "changelog: refresh unreleased")

        contents = notes.read_text().replace("## [Unreleased]\n\n", "## [Unreleased]\n\n- Second release note\n\n")
        notes.write_text(contents)
        self.git("commit", "-am", "second change")
        second = self.prepare_merge(2, "Changelog: fixed")
        self.git("switch", "main")
        contents = notes.read_text().replace("- Second release note", "- Second release note\n- Pending note\n  with a continuation.")
        notes.write_text(contents.replace("- Previous release", "- Corrected previous release"))
        manifest = self.work / "Cargo.toml"
        manifest.write_text(manifest.read_text() + '\n[workspace.dependencies]\nexample = "2.0"\n')
        lockfile = self.work / "Cargo.lock"
        lockfile.write_text(lockfile.read_text() + "example 2.0\n")
        self.git("commit", "-am", "new dependency and pending notes")

        self.sync(second, first)
        self.assertEqual(self.git("diff", "--name-only").splitlines(), ["CHANGELOG.md", "Cargo.lock", "Cargo.toml"])
        self.assertEqual(
            notes.read_text().split(f"## [{second}]", 1)[0],
            "# Changelog\n\n## [Unreleased]\n\n- Pending note\n  with a continuation.\n\n",
        )
        self.assertEqual(notes.read_text().count("- Second release note"), 1)
        self.assertIn("- Corrected previous release", notes.read_text())
        self.assertIn('example = "2.0"', manifest.read_text())
        self.assertEqual(lockfile.read_text(), f"{second[1:]}\nexample 2.0\n")
        self.git("commit", "-am", "changelog: refresh unreleased")
        self.sync(first)
        self.sync(first, second)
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
