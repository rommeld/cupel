import re


def stable_version(tag):
    if re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        return tuple(map(int, tag[1:].split(".")))
    return None


def sections(changelog):
    headings = list(re.finditer(r"^## \[([^\]\n]+)\][^\n]*\n", changelog, re.M))
    for heading, following in zip(headings, headings[1:] + [None]):
        end = following.start() if following else len(changelog)
        yield heading[1], changelog[heading.start():end]


def unreleased_notes(changelog, published):
    section = re.search(r"^## \[Unreleased\][ \t]*\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if section is None:
        return ""
    entries = re.split(r"\n(?=\S)", section[1].strip())
    history = f"\n{published}\n"
    return "\n".join(entry for entry in entries if f"\n{entry.rstrip()}\n" not in history).strip()
