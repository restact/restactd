#!/usr/bin/env python3
"""Independent check of the plugin docs' install commands against a pins file.

Markdown is ignored: every raw line is judged on its own. A line that looks like an install
(see triggered) must be the canonical command bare, or inside exactly one inline span with
harmless text around it; anything else is reported, never skipped.

  testlib-install-oracle.py <plugins-dir> <pins-file>     print violations
  testlib-install-oracle.py --count <plugins-dir>          print how many canonical commands
"""
import pathlib
import re
import sys

URL = "https://github.com/stackumi/restactd"
HEX40 = "[0-9a-f]" * 40  # no interval, so it behaves the same on every regex engine
KEY = "(" + HEX40 + "|head)"
ROOT = (
    r'(?:"\$\{XDG_CACHE_HOME:-\$HOME/\.cache\}"/restact/restact/cargo-install/' + KEY
    + r"|[A-Za-z0-9_./~-]+/cargo-install/" + KEY + ")"
)
CANON = re.compile(
    r"^cargo install --locked(?: --rev (" + HEX40 + r"))? --git " + re.escape(URL)
    + r"(?: --root " + ROOT + r")? (?:restact|restactd)$"
)
FORBIDDEN_OUTSIDE = ["`", "$", "{", "}", ";", "|", "&", "\\", "--", "stackumi", "<code", "<pre"]
HINT = "an install command sits alone on one line: a fenced line, or one inline span"
CANON_FORM = f"cargo install --locked --git {URL} restact"


def normalize(raw):
    line = raw.rstrip("\r\n")
    line = line.rstrip("\r") if line.endswith("\r") else line
    line = line.lstrip(" \t")
    while line.startswith(">"):
        line = line[1:].lstrip(" \t")
    line = re.sub(r"^(?:[-*+]|[0-9]+[.)]) +", "", line)
    return line.strip(" \t")


def triggered(line):
    low = line.lower()
    if "--git" in low:
        return True
    if "stackumi/restactd" in low and any(w in low for w in ("cargo", "install", "--git")):
        return True
    return "cargo" in low and "install" in low and re.search(r"\brestactd?\b", low) is not None


def squash(text):
    return re.sub(r"[ \t]+", " ", text).strip()


def canonical(line):
    """The CANON match of a triggered line, or None."""
    if line.count("`") == 0:
        return CANON.match(squash(line))
    if line.count("`") == 2:
        before, inner, after = line.split("`")
        outside = (before + " " + after).lower()
        if any(f in outside for f in FORBIDDEN_OUTSIDE):
            return None
        return CANON.match(squash(inner))
    return None


def lines_of(path):
    for n, raw in enumerate(path.read_text().split("\n"), 1):
        line = normalize(raw)
        if triggered(line):
            yield n, line


def main():
    if sys.argv[1] == "--count":
        print(sum(1 for p in pathlib.Path(sys.argv[2]).rglob("*.md") for _, l in lines_of(p) if canonical(l)))
        return 0
    root, pins = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    m = re.search(r'^RESTACT_MCP_RELEASE_REV="([^"]*)"', pins.read_text(), re.M)
    rev = m.group(1) if m else ""
    bad = []
    for p in sorted(root.rglob("*.md")):
        for n, line in lines_of(p):
            c = canonical(line)
            if not c:
                bad.append(f"{p}:{n}: non-canonical install command ({HINT}; write it as `{CANON_FORM}`): {line[:160]}")
                continue
            if rev and c.group(1) != rev:
                bad.append(f"{p}:{n}: not pinned to --rev {rev}: {line[:160]}")
            if not rev and c.group(1):
                bad.append(f"{p}:{n}: --rev with no pinned rev: {line[:160]}")
            key = c.group(2) or c.group(3)
            if key and key != (rev or "head"):
                bad.append(f"{p}:{n}: --root key {key} is not {rev or 'head'}: {line[:160]}")
    print("\n".join(bad))
    return 0


sys.exit(main())
