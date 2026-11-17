#!/usr/bin/env python3
"""Independent check of the plugin docs' install commands against a pins file.

Reads each doc as units (an inline code span, a logical line of a fenced block, or the text
outside code of a paragraph), splits a unit into segments at the shell separators, and
requires every segment that mentions stackumi/restactd and `install` or `cargo` to be the
one canonical command exactly. Anything else is reported, never skipped.

  testlib-install-oracle.py <plugins-dir> <pins-file>     print violations
  testlib-install-oracle.py --count <plugins-dir>          print how many canonical commands
"""
import pathlib
import re
import sys

URL = "https://github.com/stackumi/restactd"
HEX40 = "[0-9a-f]" * 40  # no interval, so it behaves the same on every regex engine
EXACT = re.compile(
    r"^cargo install --locked(?: --rev (" + HEX40 + r"))? --git " + re.escape(URL)
    + r"(?: --root (\S+))?(?: --force)? (?:restact|restactd)$"
)
HINT = "a command must sit alone in its own code span or fenced line"


def strip_quote(line):
    return re.sub(r"^[> \t]+", "", line).rstrip()


def inline_split(para):
    """(code spans, text outside code) of one paragraph."""
    spans, outside, i = [], [], 0
    while i < len(para):
        if para[i] != "`":
            j = para.find("`", i)
            j = len(para) if j == -1 else j
            outside.append(para[i:j])
            i = j
            continue
        j = i
        while j < len(para) and para[j] == "`":
            j += 1
        n = j - i
        k = j
        close = -1
        while k < len(para):
            if para[k] == "`":
                e = k
                while e < len(para) and para[e] == "`":
                    e += 1
                if e - k == n:
                    close = k
                    break
                k = e
            else:
                k += 1
        if close == -1:
            outside.append(para[i:j])
            i = j
        else:
            spans.append(para[j:close])
            i = close + n
    return spans, " ".join(outside)


def units(text):
    para, fence, fl = [], None, ""

    def flush():
        if para:
            spans, outside = inline_split(" ".join(para))
            yield from spans
            yield outside
            para.clear()

    for raw in text.splitlines():
        line = strip_quote(raw)
        m = re.match(r"^(```+|~~~+)", line)
        if fence:
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence):
                if fl:
                    yield fl
                fence, fl = None, ""
            elif line.endswith("\\"):
                fl += line[:-1] + " "
            else:
                yield fl + line
                fl = ""
        elif m:
            yield from flush()
            fence = m.group(1)
        elif not line:
            yield from flush()
        else:
            para.append(line)
    yield from flush()


def segments(unit):
    for seg in re.split(r"&&|\|\||;|\|", unit):
        yield " ".join(seg.split())


def ours(path):
    for u in units(path.read_text()):
        for seg in segments(u):
            low = seg.lower()
            if "stackumi/restactd" in low and ("install" in low or "cargo" in low):
                yield seg


def main():
    if sys.argv[1] == "--count":
        print(sum(1 for p in pathlib.Path(sys.argv[2]).rglob("*.md") for s in ours(p) if EXACT.match(s)))
        return 0
    root, pins = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    m = re.search(r'^RESTACT_MCP_RELEASE_REV="([^"]*)"', pins.read_text(), re.M)
    rev = m.group(1) if m else ""
    bad = []
    for p in sorted(root.rglob("*.md")):
        for seg in ours(p):
            c = EXACT.match(seg)
            if not c:
                bad.append(f"{p}: non-canonical install command ({HINT}; write it as "
                           f"`cargo install --locked --git {URL} restact`): {seg[:160]}")
                continue
            if rev and c.group(1) != rev:
                bad.append(f"{p}: not pinned to --rev {rev}: {seg[:160]}")
            if not rev and c.group(1):
                bad.append(f"{p}: --rev with no pinned rev: {seg[:160]}")
            if c.group(2):
                k = re.search(r"cargo-install/([^\s\"']+)", c.group(2))
                if k and k.group(1) != (rev or "head"):
                    bad.append(f"{p}: --root is cargo-install/{k.group(1)}, not cargo-install/{rev or 'head'}: {seg[:160]}")
    print("\n".join(bad))
    return 0


sys.exit(main())
