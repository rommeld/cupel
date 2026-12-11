import argparse
from datetime import date
from pathlib import Path
import re
import subprocess
import tomllib

from changelog import unreleased_notes

STABLE_TAG = r"v[0-9]+\.[0-9]+\.[0-9]+"
DATED_HEADING = re.compile(rf"^## \[({STABLE_TAG})\] - ([0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}})$", re.M)


def main():
    parser = argparse.ArgumentParser(description="Sync the changelog and workspace version from a published release tag.")
    parser.add_argument("tag")
    parser.add_argument("published_on", type=date.fromisoformat)
    args = parser.parse_args()
    if not re.fullmatch(STABLE_TAG, args.tag):
        parser.error("expected a stable release tag in vX.Y.Z form")

    published = subprocess.check_output(
        ["git", "show", f"refs/tags/{args.tag}:CHANGELOG.md"], encoding="utf-8",
    )
    first = re.search(r"^## \[", published, re.M)
    heading = DATED_HEADING.match(published, first.start()) if first else None
    if heading is None or heading[1] != args.tag:
        raise SystemExit(f"tag {args.tag} does not start with its release changelog section")

    path = Path("CHANGELOG.md")
    current = path.read_text(encoding="utf-8")
    pending = unreleased_notes(current, published)
    dates = dict(DATED_HEADING.findall(current))
    dates[args.tag] = args.published_on.isoformat()
    history = DATED_HEADING.sub(
        lambda match: f"## [{match[1]}] - {dates.get(match[1], match[2])}",
        published[heading.start():],
    )
    unreleased = "## [Unreleased]\n\n" + (f"{pending}\n\n" if pending else "")
    version = args.tag[1:]
    manifest = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    if manifest["workspace"]["package"]["version"] != version:
        setter = Path(__file__).with_name("set-workspace-version.sh")
        subprocess.run(["sh", str(setter), version], check=True)
        subprocess.run(["cargo", "update", "--workspace"], check=True)
    path.write_text(published[:heading.start()] + unreleased + history, encoding="utf-8")


if __name__ == "__main__":
    main()
