"""Render GitHub release notes from the tagged changelog."""

from pathlib import Path
import subprocess
import sys

from changelog import sections, stable_version


if __name__ == "__main__":
    tag, repository = sys.argv[1:]
    version = stable_version(tag)
    tagged_sections = dict(sections(Path("CHANGELOG.md").read_text(encoding="utf-8")))
    if version is None or next(iter(tagged_sections), None) != tag:
        raise SystemExit(f"The tagged changelog does not start with the {tag} release")
    tags = set(subprocess.check_output(["git", "tag", "--list", "v*"], text=True).splitlines())
    print(tagged_sections[tag].partition("\n")[2].strip())
    previous = next((name for name in tagged_sections if name in tags
                     and (prior := stable_version(name)) is not None and prior < version), None)
    if previous:
        print(f"\n**Full changelog**: [{previous}...{tag}]({repository}/compare/{previous}...{tag})")
