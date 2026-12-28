"""Stamp the documentation for a validated release or a local preview."""

from pathlib import Path
import re
import subprocess
import sys
import tomllib


def version(manifest):
    value = tomllib.loads(manifest)["workspace"]["package"]["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", value):
        raise ValueError(f"Not a stable Cupel version: {value}")
    return value


def render(index, tag, current, previous):
    if tag != f"v{current}":
        raise ValueError(f"Release {tag} does not match Cargo.toml version {current}")
    if tuple(map(int, current.split("."))) <= tuple(map(int, previous.split("."))):
        raise ValueError(f"Expected a version bump from {previous} to {current}")
    return stamp(index, current)


def stamp(index, current):
    marker = '<span id="cupel-version">'
    if index.count(marker) != 1:
        raise ValueError("Expected one Cupel version in the documentation")
    before, rest = index.split(marker)
    _, after = rest.split("</span>", 1)
    return f"{before}{marker}{current}</span>{after}"


if __name__ == "__main__":
    page = Path("website/documentation/index.html")
    current = version(Path("Cargo.toml").read_text())
    if sys.argv[1:] == ["--preview"]:
        page.write_text(stamp(page.read_text(), current))
    else:
        previous = version(subprocess.check_output(["git", "show", "HEAD^:Cargo.toml"], text=True))
        page.write_text(render(page.read_text(), sys.argv[1], current, previous))
