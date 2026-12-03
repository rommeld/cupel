"""Prepare a tag for a merged GitHub PR without modifying a branch or pushing."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib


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
        if re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
            version = tuple(map(int, tag[1:].split(".")))
            yield version, tag, subject if kind == "tag" else ""


def is_ancestor(ancestor, descendant):
    result = subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, descendant])
    if result.returncode == 1:
        return False
    result.check_returncode()
    return True


def unreleased_notes(changelog, published):
    section = re.search(r"^## \[Unreleased\][ \t]*\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if section is None:
        return ""
    entries = re.split(r"\n(?=\S)", section[1].strip())
    history = f"\n{published}\n"
    return "\n".join(entry for entry in entries if f"\n{entry.rstrip()}\n" not in history).strip()


def prepare(pr):
    marker = f"Release PR #{pr['number']}"
    tags = list(stable_tags())
    for _, tag, subject in tags:
        if subject == marker:
            return tag

    bump = release_bump(pr)
    if bump is None:
        print("No eligible changelog directive in the PR description; skipping release", file=sys.stderr)
        return ""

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
    git("tag", "-a", tag, "-m", marker)
    return tag


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    print(prepare(event["pull_request"]))
