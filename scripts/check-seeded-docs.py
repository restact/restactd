#!/usr/bin/env python3
"""Guard: the pages the host seeds as `docs/<name>` exist, and the places that repeat the list agree.

SEEDED_DOCS in host/src/bootstrap.rs is the source of truth. Every entry must exist as
docs/<stem>.md, and the DOCS rows of site/docs.html and the `for ... in` list of
scripts/seed-docs.sh must name exactly the same pages. A docs-only change skips the heavy cargo
tests, so this runs in the always-on static job (host/tests/docs_allowlist_423.rs keeps the same
checks for the cargo run).

Usage: check-seeded-docs.py [REPO_ROOT]
Exit 0 clean, 1 on a defect (named on stderr), 2 on a layout error.
"""
import pathlib
import re
import sys
from typing import NoReturn


def layout(msg: str) -> NoReturn:
    print(f"check-seeded-docs: {msg}", file=sys.stderr)
    sys.exit(2)


def read(root: pathlib.Path, rel: str) -> str:
    try:
        return (root / rel).read_text(encoding="utf-8")
    except OSError as e:
        layout(f"cannot read {rel}: {e}")


def the_const(root: pathlib.Path) -> set[str]:
    src = read(root, "host/src/bootstrap.rs")
    m = re.search(r"const SEEDED_DOCS[^=]*=\s*&?\[(.*?)\]", src, re.S)
    if not m:
        layout("host/src/bootstrap.rs has no `const SEEDED_DOCS` array")
    names = set(re.findall(r'"([^"]*)"', m.group(1)))
    if not names:
        layout("SEEDED_DOCS is empty")
    return names


def site_rows(root: pathlib.Path) -> set[str]:
    html = read(root, "site/docs.html")
    i = html.find("const DOCS = [")
    if i < 0:
        layout("site/docs.html has no `const DOCS = [`")
    body = html[i + len("const DOCS = ["):]
    j = body.find("];")
    if j < 0:
        layout("the DOCS array in site/docs.html is not closed")
    return set(re.findall(r'\[\s*"([^"]*)"', body[:j]))


def seed_loop(root: pathlib.Path) -> set[str]:
    words: list[str] = []
    in_loop = False
    found = False
    for line in read(root, "scripts/seed-docs.sh").splitlines():
        t = line.strip()
        if not in_loop:
            if t.startswith("for ") and " in " in t:
                in_loop = found = True
                t = t.split(" in ", 1)[1]
            else:
                continue
        for w in t.split():
            w = w.rstrip(";")
            if w == "\\":
                continue
            if w == "do":
                in_loop = False
                break
            words.append(w.rstrip("\\").strip("\"'"))
        if found and not in_loop:
            break
    if not found:
        layout("scripts/seed-docs.sh has no `for <var> in <stems>; do` loop")
    return set(words)


def main() -> int:
    if len(sys.argv) > 2:
        print("usage: check-seeded-docs.py [REPO_ROOT]", file=sys.stderr)
        return 2
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(__file__).resolve().parent.parent
    want = the_const(root)
    bad = []
    for stem in sorted(want):
        if not (root / "docs" / f"{stem}.md").is_file():
            bad.append(f"SEEDED_DOCS names {stem}, but docs/{stem}.md does not exist")
    for what, got in (("site/docs.html DOCS", site_rows(root)), ("scripts/seed-docs.sh loop", seed_loop(root))):
        for s in sorted(want - got):
            bad.append(f"{what} is missing {s}, which SEEDED_DOCS lists")
        for s in sorted(got - want):
            bad.append(f"{what} names {s}, which SEEDED_DOCS does not list")
    for b in bad:
        print(f"check-seeded-docs: {b}", file=sys.stderr)
    if not bad:
        print(f"check-seeded-docs: ok ({len(want)} pages)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
