"""Prepare a tag for a merged GitHub PR without modifying a branch or pushing."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

from changelog import stable_version, unreleased_notes


def git(*args):
    return subprocess.check_output(["git", *args], text=True)


def release_bump(pr):
    if pr["author_association"] not in {"OWNER", "MEMBER", "COLLABORATOR"}:
        return None
    directives = {
        line.strip().replace("Changlog:", "Changelog:", 1)
        for line in (pr["body"] or "").splitlines()
    }
    if "Changelog: added" in directives:
        return "minor"
    if directives & {"Changelog: changed", "Changelog: fixed", "Changelog: patched"}:
        return "patch"
    return None


def stable_tags():
    fields = "--format=%(refname:lstrip=2) %(objecttype) %(contents:subject)"
    for line in git("tag", "--list", "v*", fields).splitlines():
        tag, kind, subject = line.split(" ", 2)
        if (version := stable_version(tag)) is not None:
            yield version, tag, subject if kind == "tag" else ""


def is_ancestor(ancestor, descendant):
    result = subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, descendant])
    if result.returncode == 1:
        return False
    result.check_returncode()
    return True


def existing_tag(tags, number):
    marker = f"Release PR #{number}"
    for _, tag, subject in tags:
        if subject == marker:
            return tag
    return None


def candidate(pages, repository, sha):
    for page in pages:
        for pr in page:
            head = pr["head"]
            if (not pr["merged_at"] or pr["merge_commit_sha"] != sha
                    or pr["base"]["ref"] != "main" or (head["repo"] or {}).get("full_name") != repository
                    or head["ref"] == "automation/published-changelog"):
                continue
            bump = release_bump(pr)
            if bump or existing_tag(stable_tags(), pr["number"]):
                return {"sha": sha, "number": pr["number"], "bump": bump}
    return None


def prepare(release):
    sha, number, bump = release["sha"], release["number"], release["bump"]
    if git("rev-parse", "HEAD").strip() != sha:
        raise SystemExit("Release checkout does not match the checked merge SHA")
    tags = list(stable_tags())
    if tag := existing_tag(tags, number):
        if git("rev-parse", f"refs/tags/{tag}^").strip() != sha:
            raise SystemExit(f"Release tag {tag} does not descend directly from the checked merge SHA")
        return tag

    if bump is None:
        raise SystemExit(f"Missing release tag for PR #{number}")

    changelog = Path("CHANGELOG.md")
    source = changelog.read_text(encoding="utf-8")
    published = ""
    if tags:
        (major, minor, patch), previous, _ = max(tags)
        if is_ancestor("HEAD", previous):
            print(f"Merge already included in {previous}; skipping release", file=sys.stderr)
            return ""
        published = git("show", f"{previous}:CHANGELOG.md")
        if not is_ancestor(previous, "HEAD"):
            changelog.write_text(published, encoding="utf-8")
    else:
        previous = ""
        workspace = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]
        major, minor, patch = map(int, workspace["package"]["version"].split("."))

    tag = f"v{major}.{minor + 1}.0" if bump == "minor" else f"v{major}.{minor}.{patch + 1}"
    script = Path(__file__).with_name("prepare-release.sh")
    git("switch", "--detach")
    subprocess.run(["sh", str(script), tag, previous], check=True, stdout=sys.stderr)
    notes = unreleased_notes(source, published)
    if notes:
        rendered = changelog.read_text(encoding="utf-8")
        rendered = re.sub(rf"^## \[{re.escape(tag)}\] - [^\n]+\n\n",
                          lambda heading: f"{heading[0]}{notes}\n\n", rendered, count=1, flags=re.M)
        changelog.write_text(rendered, encoding="utf-8")
    git("add", "--", "Cargo.toml", "Cargo.lock", "CHANGELOG.md")
    git("commit", "-m", f"changelog: {tag}")
    git("tag", "-a", tag, "-m", f"Release PR #{number}")
    return tag


if __name__ == "__main__":
    data = json.load(sys.stdin)
    if sys.argv[1:] == ["candidate"]:
        release = candidate(data, os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_SHA"])
        print(json.dumps(release) if release else "")
    elif sys.argv[1:] == ["prepare"]:
        print(prepare(data))
    else:
        raise SystemExit("usage: prepare-merge-release.py candidate|prepare")
