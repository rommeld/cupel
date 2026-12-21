"""Exercise the CI policy with real Git trees and recorded API response shapes."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


POLICY = Path(__file__).resolve().parents[1] / ".github/ci/policy.py"
REPO = "example/cupel"
COMPLETED = "2026-12-18T23:24:32Z"
MERGED = "2026-12-18T23:37:51Z"


class CiPolicyTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "checkout"
        self.repo.mkdir()
        self.git("init", "--initial-branch=main", "--template=")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.base = self.commit("Cargo.lock")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo, text=True, stderr=subprocess.PIPE).strip()

    def commit(self, path):
        target = self.repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(path)
        self.git("add", "--", path)
        self.git("commit", "-m", path)
        return self.git("rev-parse", "HEAD")

    def push(self, head, **changes):
        return {"ref": "refs/heads/main", "before": self.base, "after": head,
                "created": False, "deleted": False, "forced": False, **changes}

    def policy(self, kind, event, *args):
        event_path = self.root / "event.json"
        event_path.write_text(json.dumps(event))
        return subprocess.run(
            [sys.executable, str(POLICY), *args], cwd=self.repo, text=True, capture_output=True, timeout=10,
            env={**os.environ, "PATH": f"{self.root}{os.pathsep}{os.environ['PATH']}",
                 "GITHUB_EVENT_NAME": kind, "GITHUB_EVENT_PATH": str(event_path),
                 "GITHUB_SHA": self.git("rev-parse", "HEAD"), "GITHUB_REPOSITORY": REPO},
        )

    def paths(self, kind, event, audit, packaging):
        result = self.policy(kind, event, "paths")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, f"audit={audit}\npackaging={packaging}\n")

    def test_selects_optional_jobs_only_from_the_verified_tree_range(self):
        for path, audit, packaging in [
            ("CONTRIBUTING.md", "false", "false"),
            ("crates/cupel-tui/src/main.rs", "false", "true"),
            ("crates/example/Cargo.toml", "true", "true"),
            (".cargo/audit.toml", "true", "true"),
            (".deny.toml", "true", "true"),
            ("deny.exceptions.toml", "true", "true"),
            (".deny.exceptions.toml", "true", "true"),
            (".config/deny.exceptions.toml", "true", "true"),
            (".github/workflows/ci.yml", "true", "true"),
        ]:
            with self.subTest(path=path):
                self.git("switch", "--detach", self.base)
                topic = self.commit(path)
                self.git("switch", "main")
                self.git("merge", "--no-ff", "-m", "test merge", topic)
                head = self.git("rev-parse", "HEAD")
                self.paths("pull_request", {"pull_request": {"base": {"ref": "main"}, "head": {"sha": topic}}},
                           audit, packaging)
                self.paths("push", self.push(head), audit, packaging)
                self.git("reset", "--hard", self.base)

        self.git("mv", "Cargo.lock", "CONTRIBUTING.md")
        self.git("commit", "-m", "remove lockfile with rename")
        head = self.git("rev-parse", "HEAD")
        self.paths("push", self.push(head), "true", "true")
        result = self.policy("push", self.push(head, before="f" * 40), "paths")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")

    def test_reuses_only_a_successful_pr_run_for_the_exact_merge_tree(self):
        self.git("switch", "-c", "topic")
        topic = self.commit("CONTRIBUTING.md")
        self.git("switch", "main")
        self.git("merge", "--no-ff", "-m", "merged on main", topic)
        head = self.git("rev-parse", "HEAD")
        tree = self.git("rev-parse", "HEAD^{tree}")
        tested = self.git("commit-tree", tree, "-p", self.base, "-p", topic, "-m", "synthetic PR merge")
        prs = self.root / "prs.json"
        prs.write_text(json.dumps([[{"number": 1, "merged_at": MERGED, "merge_commit_sha": head,
                                    "base": {"ref": "main", "sha": self.base, "repo": {"full_name": REPO}},
                                    "head": {"ref": "topic", "sha": topic, "repo": {"full_name": REPO}}}]]))

        required = ["Check PR / Format and audit", "Check PR / CI passed"]
        workflow = f"{REPO}/.github/workflows/ci.yml"
        run = {"id": 12, "run_attempt": 1, "path": ".github/workflows/pull-request.yml", "event": "pull_request",
               "head_sha": topic, "head_branch": "topic", "head_repository": {"full_name": REPO},
               "repository": {"full_name": REPO}, "status": "completed", "conclusion": "success",
               "created_at": COMPLETED, "updated_at": COMPLETED,
               "referenced_workflows": [{"path": f"{workflow}@{tested}", "sha": tested, "ref": "refs/pull/1/merge"}]}
        jobs = [{"name": name, "run_id": 12, "run_attempt": 1, "head_sha": topic, "status": "completed",
                 "conclusion": "success", "completed_at": COMPLETED}
                for name in [*required, "Check PR / Tests and integration (Linux)"]]
        rule = {"ruleset_id": 7, "ruleset_source": REPO, "ruleset_source_type": "Repository"}
        rules = [{**rule, "type": "pull_request", "parameters": {"allowed_merge_methods": ["merge", "squash", "rebase"]}},
                 {**rule, "type": "required_status_checks", "parameters": {"required_status_checks": [
                     {"context": name, "integration_id": 15368} for name in required]}}]
        merge = {"sha": tested, "tree": {"sha": tree}, "parents": [{"sha": self.base}, {"sha": topic}]}
        signed = {"isValid": True, "state": "VALID", "wasSignedByGitHub": True}
        commit = {"signature": signed, "committer": {"email": "noreply@github.com"}}
        gh = self.root / "gh"
        gh.write_text("#!/bin/sh\nexec " + f'"{sys.executable}" "{self.root / "response.py"}" "$@"\n')
        gh.chmod(0o755)
        (self.root / "response.py").write_text(
            "import json, sys\nfrom pathlib import Path\n"
            "print(json.dumps(json.loads(Path(__file__).with_name('api.json').read_text())[sys.argv[2]]))\n"
        )
        replies = self.root / "api.json"

        def replay():
            replies.write_text(json.dumps({
                "graphql": {"data": {"repository": {"object": commit}}},
                f"repos/{REPO}/rules/branches/main": rules,
                f"repos/{REPO}/actions/workflows/pull-request.yml/runs?event=pull_request&head_sha={topic}&per_page=100":
                    {"total_count": 1, "workflow_runs": [run]},
                f"repos/{REPO}/git/commits/{tested}": merge,
                f"repos/{REPO}/actions/runs/12/attempts/1/jobs?per_page=100": {"total_count": len(jobs), "jobs": jobs},
            }))

        replay()
        result = self.policy("push", self.push(head), "reuse", str(prs))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "12\n")

        for target, key, value in [
            (signed, "wasSignedByGitHub", False),
            (rules[1]["parameters"], "required_status_checks", []),
            (run, "conclusion", "cancelled"),
            (run, "referenced_workflows", []),
            (merge, "tree", {"sha": self.git("rev-parse", f"{self.base}^{{tree}}")}),
            (merge, "parents", [{"sha": topic}, {"sha": self.base}]),
            (jobs[1], "conclusion", "failure"),
        ]:
            with self.subTest(key=key):
                previous = target[key]
                target[key] = value
                replay()
                target[key] = previous
                result = self.policy("push", self.push(head), "reuse", str(prs))
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

        replay()
        for method in ("squash", "rebase"):
            with self.subTest(method=method):
                single_parent = self.git("commit-tree", tree, "-p", self.base, "-m", method)
                self.git("switch", "--detach", single_parent)
                result = self.policy("push", self.push(single_parent), "reuse", str(prs))
                self.assertIn("not a single two-parent merge", result.stderr)
                self.assertEqual(result.stdout, "")
