"""Apply published metadata to a fresh main checkout without replacing its lockfile."""

import json
from pathlib import Path
import subprocess
import sys
import tomllib

from changelog import sections, stable_version, unreleased_notes


def sync(pages):
    published = [
        (version, release["tag_name"]) for page in pages for release in page
        if not release["draft"] and not release["prerelease"] and release["published_at"]
        and (version := stable_version(release["tag_name"])) is not None
    ]
    if not published:
        return
    version, tag = max(published)
    manifest = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    workspace = stable_version("v" + manifest["workspace"]["package"]["version"])
    if workspace is None:
        raise SystemExit("Expected a stable workspace version on main")

    path = Path("CHANGELOG.md")
    current = path.read_text(encoding="utf-8")
    history = dict(sections(current))
    if workspace > version or any((stable_version(name) or ()) > version for name in history):
        return

    released = subprocess.check_output(["git", "show", f"refs/tags/{tag}:CHANGELOG.md"], text=True)
    releases = dict(sections(released))
    if next(iter(releases), None) != tag:
        raise SystemExit(f"The tagged changelog does not start with the {tag} release")
    history.pop("Unreleased", None)
    missing = []
    for name, section in releases.items():
        if name in history:
            break
        missing.append(section)
    pending = unreleased_notes(current, released)
    first = next(iter(sections(current)), None)
    preamble = current.split(first[1], 1)[0] if first else current.rstrip() + "\n\n"
    unreleased = "## [Unreleased]\n\n" + (f"{pending}\n\n" if pending else "")

    if version != workspace:
        setter = Path(__file__).with_name("set-workspace-version.sh")
        subprocess.run(["sh", str(setter), tag[1:]], check=True)
        subprocess.run(["cargo", "update", "--workspace"], check=True)
    path.write_text(preamble + unreleased + "".join(missing) + "".join(history.values()), encoding="utf-8")


if __name__ == "__main__":
    sync(json.load(sys.stdin))
