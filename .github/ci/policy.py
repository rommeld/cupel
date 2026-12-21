"""Plan optional CI jobs and verify evidence for reusing a PR run on main."""

from datetime import datetime
import json
import os
from pathlib import Path
import re
import subprocess
import sys


REQUIRED = {"Check PR / Format and audit", "Check PR / CI passed"}
LINUX_TEST = "Check PR / Tests and integration (Linux)"
ACTIONS_APP = 15368
PR_WORKFLOW = ".github/workflows/pull-request.yml"
CHECK_WORKFLOW = ".github/workflows/ci.yml"
PACKAGING_UNRELATED = {b"AGENTS.md", b"CONTRIBUTING.md", b".github/cupel-logo.png"}
DEPENDENCY_CONFIG = {
    b"Cargo.lock", b"Cargo.toml",
    b"deny.toml", b".deny.toml", b"deny.exceptions.toml", b".deny.exceptions.toml",
    b"audit.toml", b".audit.toml",
    b"rust-toolchain", b"rust-toolchain.toml", b".gitmodules",
}


class NoEvidence(ValueError):
    pass


def require(condition, reason):
    if not condition:
        raise NoEvidence(reason)


def oid(value):
    require(isinstance(value, str) and re.fullmatch(r"[0-9a-f]{40}", value) and value != "0" * 40,
            "missing or invalid commit ID")
    return value


def git(*args):
    return subprocess.check_output(["git", *args], stderr=subprocess.PIPE)


def parents(commit):
    return git("show", "-s", "--format=%P", commit).decode().split()


def checked_head(sha):
    head = oid(sha)
    require(git("rev-parse", "HEAD").decode().strip() == head, "checkout does not match the event")
    return head


def changed_paths(base, head, *paths):
    raw = git("diff", "--name-only", "--no-ext-diff", "--no-renames", "--no-relative", "-z", base, head, "--", *paths)
    return raw.split(b"\0")[:-1]


def push_before(event, head):
    require(event["ref"] == "refs/heads/main" and event["after"] == head
            and event["created"] is False and event["deleted"] is False and event["forced"] is False,
            "not a normal push to main")
    return oid(event["before"])


def dependency_path(path):
    parts = path.split(b"/")
    return (parts[-1] in DEPENDENCY_CONFIG or b".cargo" in parts
            or b".rustsec" in parts or parts[0] == b".github")


def plan_paths(kind, event, sha):
    head = checked_head(sha)
    if kind == "pull_request":
        pr = event["pull_request"]
        p = parents(head)
        require(pr["base"]["ref"] == "main" and len(p) == 2 and p[1] == oid(pr["head"]["sha"]),
                "not the expected PR merge checkout")
        base = p[0]
    elif kind == "push":
        base = push_before(event, head)
        git("merge-base", "--is-ancestor", base, head)
    else:
        raise NoEvidence("not an ordinary PR or main push")
    paths = changed_paths(base, head)
    return any(map(dependency_path, paths)), any(path not in PACKAGING_UNRELATED for path in paths)


def gh_api(*args):
    return json.loads(subprocess.check_output(["gh", "api", *args], stderr=subprocess.PIPE, timeout=15))


def check_rules(rules, repository):
    require(all(rule["type"] in {"deletion", "non_fast_forward", "pull_request", "required_status_checks"}
                for rule in rules), "unrecognized active main branch rule")
    sources = {rule["ruleset_id"] for rule in rules if rule["type"] == "pull_request"
               and rule["ruleset_source"] == repository and rule["ruleset_source_type"] == "Repository"
               and "merge" in rule["parameters"]["allowed_merge_methods"]}
    checks = [rule for rule in rules if rule["type"] == "required_status_checks"]
    require(checks and all(rule["ruleset_id"] in sources and rule["ruleset_source"] == repository
                           and {(check["context"], check["integration_id"])
                                for check in rule["parameters"]["required_status_checks"]}
                           == {(name, ACTIONS_APP) for name in REQUIRED} for rule in checks),
            "main does not enforce the expected GitHub Actions PR checks")


def verify_pr(event, sha, repository, pages, api=gh_api):
    head = checked_head(sha)
    before = push_before(event, head)
    p = parents(head)
    require(len(p) == 2 and p[0] == before, "not a single two-parent merge into main")
    require(not changed_paths(before, head, ".github"), "CI configuration changed")
    prs = [pr for page in pages for pr in page if pr["merge_commit_sha"] == head and pr["merged_at"]]
    require(len(prs) == 1, "no unique merged PR for the pushed commit")
    pr, = prs
    number = pr["number"]
    require(type(number) is int and number > 0 and pr["base"]["ref"] == "main"
            and pr["base"]["repo"]["full_name"] == repository and pr["head"]["sha"] == p[1]
            and pr["base"]["sha"] == before
            and (pr["head"]["repo"] or {}).get("full_name") == repository,
            "not a same-repository PR merge into main")

    owner, name = repository.split("/")
    signature = api("graphql", "-f", "owner=" + owner, "-f", "name=" + name, "-f", "oid=" + head,
                    "-f", "query=query($owner:String!,$name:String!,$oid:GitObjectID!){"
                    "repository(owner:$owner,name:$name){object(oid:$oid){... on Commit{"
                    "signature{isValid state wasSignedByGitHub} committer{email}}}}}")
    commit = signature["data"]["repository"]["object"]
    require(commit["signature"] == {"isValid": True, "state": "VALID", "wasSignedByGitHub": True}
            and commit["committer"]["email"] == "noreply@github.com", "not a GitHub-created merge commit")

    repo = f"repos/{repository}"
    check_rules(api(f"{repo}/rules/branches/main"), repository)
    runs = api(f"{repo}/actions/workflows/pull-request.yml/runs?event=pull_request&head_sha={p[1]}&per_page=100")
    require(0 < runs["total_count"] == len(runs["workflow_runs"]) < 100, "missing or truncated PR run list")
    run = max(runs["workflow_runs"], key=lambda run: (datetime.fromisoformat(run["created_at"]), run["id"]))
    merged = datetime.fromisoformat(pr["merged_at"])
    require(run["event"] == "pull_request" and run["path"] == PR_WORKFLOW and run["head_sha"] == p[1]
            and run["repository"]["full_name"] == repository and run["head_repository"]["full_name"] == repository
            and run["head_branch"] == pr["head"]["ref"] and run["status"] == "completed"
            and run["conclusion"] == "success" and datetime.fromisoformat(run["updated_at"]) <= merged,
            "latest PR run is not successful before the merge")

    workflow = f"{repository}/{CHECK_WORKFLOW}"
    refs = [ref for ref in run["referenced_workflows"] if ref["path"].split("@", 1)[0] == workflow]
    require(len(refs) == 1, "no unique reusable CI workflow reference")
    ref, = refs
    tested = oid(ref["sha"])
    require(ref["ref"] == f"refs/pull/{number}/merge" and ref["path"] == f"{workflow}@{tested}",
            "CI ran on a different PR merge ref")
    merge = api(f"{repo}/git/commits/{tested}")
    require(merge["sha"] == tested and [parent["sha"] for parent in merge["parents"]] == p
            and merge["tree"]["sha"] == git("rev-parse", f"{head}^{{tree}}").decode().strip(),
            "PR run did not test the pushed tree against the previous main tip")

    run_id, attempt = run["id"], run["run_attempt"]
    require(type(run_id) is int and run_id > 0 and type(attempt) is int and attempt > 0,
            "invalid PR run attempt")
    jobs = api(f"{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
    require(0 < jobs["total_count"] == len(jobs["jobs"]) < 100, "missing or truncated PR jobs list")
    for name in REQUIRED | {LINUX_TEST}:
        matches = [job for job in jobs["jobs"] if job["name"] == name]
        require(len(matches) == 1, f"no unique PR job: {name}")
        job, = matches
        require(job["head_sha"] == p[1] and job["run_id"] == run_id and job["run_attempt"] == attempt
                and job["status"] == "completed" and job["conclusion"] == "success"
                and datetime.fromisoformat(job["completed_at"]) <= merged, f"PR job did not pass: {name}")
    return run_id


if __name__ == "__main__":
    try:
        kind, sha = os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_SHA"]
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
        if sys.argv[1:] == ["paths"]:
            audit, packaging = plan_paths(kind, event, sha)
            print(f"audit={str(audit).lower()}\npackaging={str(packaging).lower()}")
        elif len(sys.argv) == 3 and sys.argv[1] == "reuse" and kind == "push":
            pages = json.loads(Path(sys.argv[2]).read_bytes())
            print(verify_pr(event, sha, os.environ["GITHUB_REPOSITORY"], pages))
        else:
            raise NoEvidence("unsupported CI invocation")
    except (ValueError, KeyError, TypeError, AttributeError, OSError, subprocess.SubprocessError) as error:
        sys.exit(f"CI evidence unavailable: {error}")
