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

URL = "https://github.com/restact/restactd"
HEX40 = "[0-9a-f]" * 40  # no interval, so it behaves the same on every regex engine
KEY = "(" + HEX40 + "|head)"
ROOT = r'"\$\{XDG_CACHE_HOME:-\$HOME/\.cache\}"/restact/restact/cargo-install/' + KEY
CANON = re.compile(
    r"^cargo install --locked(?: --rev (" + HEX40 + r"))? --git " + re.escape(URL)
    + r"(?: --root " + ROOT + r")? (?:restact|restactd)$",
    re.ASCII,
)
FORBIDDEN_OUTSIDE = ["`", "$", "{", "}", ";", "|", "&", "\\", "--", "stackumi", "<code", "<pre"]  # internal-refs:allow
HINT = "an install command sits alone on one line: a fenced line, or one inline span"
CANON_FORM = f"cargo install --locked --git {URL} restact"


def normalize(raw):
    line = raw[:-1] if raw.endswith("\r") else raw
    line = line.lstrip(" \t")
    while line.startswith(">"):
        line = line[1:].lstrip(" \t")
    line = re.sub(r"^(?:[-*+]|[0-9]+[.)]) +", "", line)
    return line.strip(" \t")


def _trig(low):
    if "--git" in low:
        return True
    if "restact/restactd" in low and any(w in low for w in ("cargo", "install", "--git")):
        return True
    return "cargo" in low and "install" in low and re.search(r"(?<![0-9A-Za-z_])restactd?(?![0-9A-Za-z_])", low, re.ASCII) is not None


def triggered(line):
    """Judged on the line as written and on a copy with quote, backslash and entity noise removed."""
    named = re.sub(r"&[A-Za-z][A-Za-z0-9]*;", "", line)
    plain = re.sub(r"&#[xX]?[0-9a-fA-F]+;", lambda m: _entity(m.group(0)), named)
    bare = re.sub(r"[\"'\\]", "", plain)
    return _trig(line.lower()) or _trig(bare.lower())


def _entity(text):
    body = text[2:-1]
    try:
        return chr(int(body[1:], 16) if body[0] in "xX" else int(body))
    except (ValueError, OverflowError):
        return ""


def squash(text):
    return re.sub(r"[ \t]+", " ", text).strip(" \t")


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
    with open(path, encoding="utf-8", errors="replace", newline="") as fh:
        raws = fh.read().split("\n")
    prev_cont = False
    for n, raw in enumerate(raws, 1):
        line = normalize(raw)
        if triggered(line):
            yield n, line, prev_cont
        prev_cont = raw[:-1].endswith("\\") if raw.endswith("\r") else raw.endswith("\\")


def main():
    if sys.argv[1] == "--count":
        print(sum(1 for p in pathlib.Path(sys.argv[2]).rglob("*.md") for _, l, cont in lines_of(p) if canonical(l) and not cont))
        return 0
    root, pins = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    m = re.search(r'^RESTACT_MCP_RELEASE_REV="([^"]*)"', pins.read_text(), re.M)
    rev = m.group(1) if m else ""
    bad = []
    for p in sorted(root.rglob("*.md")):
        for n, line, cont in lines_of(p):
            c = canonical(line)
            if cont:
                bad.append(f"{p}:{n}: non-canonical install command (follows a line ending in a backslash): {line[:160]}")
                continue
            if not c:
                bad.append(f"{p}:{n}: non-canonical install command ({HINT}; write it as `{CANON_FORM}`): {line[:160]}")
                continue
            if rev and c.group(1) != rev:
                bad.append(f"{p}:{n}: not pinned to --rev {rev}: {line[:160]}")
            if not rev and c.group(1):
                bad.append(f"{p}:{n}: --rev with no pinned rev: {line[:160]}")
            key = c.group(2)
            if key and key != (rev or "head"):
                bad.append(f"{p}:{n}: --root key {key} is not {rev or 'head'}: {line[:160]}")
    print("\n".join(bad))
    return 0


sys.exit(main())
