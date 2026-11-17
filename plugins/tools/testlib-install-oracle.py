#!/usr/bin/env python3
"""Independent check of the plugin docs' install commands against a pins file.

Written separately from the updater's reader and looser than it: any span that runs from
`cargo <ws>` to the next backtick (or the next `cargo`, or a blank line) and mentions
stackumi/restactd in any spelling must be the one canonical command, else it is reported.

  testlib-install-oracle.py <plugins-dir> <pins-file>     print violations
  testlib-install-oracle.py --count <plugins-dir>          print how many canonical commands
"""
import pathlib
import re
import sys

URL = "https://github.com/stackumi/restactd"
CANON = re.compile(
    r"cargo install --locked(?: --rev ([0-9a-f]{40}))? --git " + re.escape(URL) + r"(?=[\s`\"';,)]|\.(?:\s|$)|$)"
)


def groups(text):
    cur = []
    for line in text.splitlines():
        body = re.sub(r"^[> \t]+", "", line).rstrip()
        if not body:
            if cur:
                yield " ".join(cur)
            cur = []
        else:
            cur.append(body)
    if cur:
        yield " ".join(cur)


def spans(group):
    starts = [m.start() for m in re.finditer(r"(?<![\w-])\$?\{?cargo[\w.]*\}?(?=\s)", group, re.I)]
    for i, s in enumerate(starts):
        end = len(group)
        tick = group.find("`", s)
        if tick != -1:
            end = min(end, tick)
        if i + 1 < len(starts):
            end = min(end, starts[i + 1])
        yield group[s:end]


def ours(path):
    for g in groups(path.read_text()):
        for sp in spans(g):
            if "install" in sp.lower() and "stackumi/restactd" in sp.lower():
                yield sp


def main():
    if sys.argv[1] == "--count":
        n = sum(1 for p in pathlib.Path(sys.argv[2]).rglob("*.md") for sp in ours(p) if CANON.search(sp))
        print(n)
        return 0
    root, pins = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    m = re.search(r'^RESTACT_MCP_RELEASE_REV="([^"]*)"', pins.read_text(), re.M)
    rev = m.group(1) if m else ""
    bad = []
    for p in sorted(root.rglob("*.md")):
        for sp in ours(p):
            c = CANON.search(sp)
            if not c:
                bad.append(f"{p}: non-canonical install command: {sp[:140]}")
                continue
            ext = sp[c.start():]
            after = sp[c.end():].split()
            i = 0
            while i < len(after):
                t = after[i].rstrip(".,;)")
                if t == "--root" and i + 1 < len(after):
                    i += 1
                elif t not in ("--force", "restact", "restactd") and t.startswith("-"):
                    bad.append(f"{p}: flag after the URL not allowed ({t}): {sp[:140]}")
                i += 1
            if "--tag" in ext:
                bad.append(f"{p}: carries --tag: {sp[:140]}")
            if ext.count("--rev") > 1:
                bad.append(f"{p}: more than one --rev: {sp[:140]}")
            if rev and c.group(1) != rev:
                bad.append(f"{p}: not pinned to --rev {rev}: {sp[:140]}")
            if not rev and c.group(1):
                bad.append(f"{p}: --rev with no pinned rev: {sp[:140]}")
            for r in re.findall(r"cargo-install/([^\s\"']+)", ext):
                if r != (rev or "head"):
                    bad.append(f"{p}: --root is cargo-install/{r}, not cargo-install/{rev or 'head'}: {sp[:140]}")
    print("\n".join(bad))
    return 0


sys.exit(main())
