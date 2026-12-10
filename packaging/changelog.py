import re


def unreleased_notes(changelog, published):
    section = re.search(r"^## \[Unreleased\][ \t]*\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if section is None:
        return ""
    entries = re.split(r"\n(?=\S)", section[1].strip())
    history = f"\n{published}\n"
    return "\n".join(entry for entry in entries if f"\n{entry.rstrip()}\n" not in history).strip()
