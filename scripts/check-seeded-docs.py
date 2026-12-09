#!/usr/bin/env python3
"""Guard: the pages the docs bundle seeds exist with the right titles, and site/docs.html lists the same pages.

docs/restact-seed.json (ADR-0193) is the source of truth: each `docs/<stem>` object entry names a page under docs/
and carries the title "<first '# ' heading> — REST:ACT". The DOCS rows of site/docs.html must name exactly those stems.
A docs-only change skips the heavy cargo tests, so this runs in the always-on static job.

Usage: check-seeded-docs.py [REPO_ROOT]
Exit 0 clean, 1 on a defect (named on stderr), 2 on a layout error (including a manifest that is not JSON).
"""
import json
import pathlib
import re
import sys
from typing import NoReturn

TITLE_SUFFIX = " — REST:ACT"


def layout(msg: str) -> NoReturn:
    print(f"check-seeded-docs: {msg}", file=sys.stderr)
    sys.exit(2)


def read(root: pathlib.Path, rel: str) -> str:
    try:
        return (root / rel).read_text(encoding="utf-8")
    except OSError as e:
        layout(f"cannot read {rel}: {e}")


def manifest_pages(root: pathlib.Path) -> tuple[dict[str, dict], list[str]]:
    """The `docs/<stem>` object entries of docs/restact-seed.json, by stem, and the stems it lists twice."""
    try:
        doc = json.loads(read(root, "docs/restact-seed.json"))
    except ValueError as e:
        layout(f"docs/restact-seed.json is not JSON: {e}")
    entries = doc.get("entries") if isinstance(doc, dict) else None
    if not isinstance(entries, list):
        layout("docs/restact-seed.json has no `entries` array")
    pages: dict[str, dict] = {}
    dupes: list[str] = []
    for e in entries:
        obj = e.get("object") if isinstance(e, dict) else None
        if isinstance(obj, str) and obj.startswith("docs/") and "/" not in obj[5:] and obj[5:]:
            if obj[5:] in pages:
                dupes.append(obj[5:])
            pages[obj[5:]] = e
    if not pages:
        layout("docs/restact-seed.json has no `docs/<stem>` object entry")
    return pages, dupes


def site_rows(root: pathlib.Path) -> set[str]:
    html = read(root, "site/docs.html")
    i = html.find("const DOCS = [")
    if i < 0:
        layout("site/docs.html has no `const DOCS = [`")
    body = html[i + len("const DOCS = ["):]
    j = body.find("];")
    if j < 0:
        layout("the DOCS array in site/docs.html is not closed")
    rows = set(re.findall(r'\[\s*"([^"]*)"', body[:j]))
    if not rows:
        layout("the DOCS array in site/docs.html is empty")
    return rows


def first_heading(text: str) -> str | None:
    for line in text.splitlines():
        if line.startswith("# "):
            return line[2:].strip()
    return None


def main() -> int:
    if len(sys.argv) > 2:
        print("usage: check-seeded-docs.py [REPO_ROOT]", file=sys.stderr)
        return 2
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(__file__).resolve().parent.parent
    pages, dupes = manifest_pages(root)
    bad = [f"the manifest lists docs/{stem} more than once" for stem in sorted(set(dupes))]
    for stem, entry in sorted(pages.items()):
        text = entry.get("text")
        fname = text.get("document") if isinstance(text, dict) else None
        if fname != f"{stem}.md":
            bad.append(f"docs/{stem} reads {fname!r}, not {stem}.md")
        page = root / "docs" / f"{stem}.md"
        if not page.is_file():
            bad.append(f"the manifest names {stem}, but docs/{stem}.md does not exist")
            continue
        h1 = first_heading(page.read_text(encoding="utf-8"))
        members = entry.get("members")
        title = members.get("title") if isinstance(members, dict) else None
        if h1 is None:
            bad.append(f"docs/{stem}.md has no '# ' heading to derive the title from")
        elif title != h1 + TITLE_SUFFIX:
            bad.append(f"the title of {stem} is {title!r}, but docs/{stem}.md's heading gives {h1 + TITLE_SUFFIX!r}")
    got = site_rows(root)
    want = set(pages)
    for s in sorted(want - got):
        bad.append(f"site/docs.html DOCS is missing {s}, which the manifest seeds")
    for s in sorted(got - want):
        bad.append(f"site/docs.html DOCS names {s}, which the manifest does not seed")
    for b in bad:
        print(f"check-seeded-docs: {b}", file=sys.stderr)
    if not bad:
        print(f"check-seeded-docs: ok ({len(want)} pages)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
