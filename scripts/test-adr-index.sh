#!/usr/bin/env bash
# test-adr-index.sh — fixture-driven tests for scripts/adr-index.py (ADR lint + README index).
# Each case is copied to a temp dir first, so --write never mutates a fixture.
# Runs all 62 fixture cases inside a single Python process (no per-case interpreter spawn).
# Run directly or via `make adr-index-test`. Exit 0 = all passed, 1 = a failure.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/adr-index.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

python3 - "$REPO_ROOT" "$TMP" <<'PY'
import contextlib
import importlib.util
import io
import os
import shutil
import sys
from pathlib import Path

repo_root = Path(sys.argv[1])
tmp = Path(sys.argv[2])
data = repo_root / "scripts" / "testdata" / "adr-index"
work_root = tmp / "work"
work_root.mkdir(parents=True, exist_ok=True)

spec = importlib.util.spec_from_file_location("adr_index", repo_root / "scripts" / "adr-index.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

failures = 0
def ok(msg):
    print(f"PASS  {msg}")
def bad(msg):
    global failures
    failures += 1
    print(f"FAIL  {msg}")

def reset(case):
    p = work_root / case
    if p.exists():
        shutil.rmtree(p)

def run(case, mode):
    work = work_root / case
    if not work.exists():
        shutil.copytree(data / case, work)
    buf = io.StringIO()
    old_cwd = os.getcwd()
    old_argv = sys.argv
    try:
        os.chdir(work_root)
        sys.argv = ["adr-index.py", mode, "--dir", case]
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            try:
                rc = mod.main()
            except SystemExit as e:
                rc = e.code if isinstance(e.code, int) else 1
    finally:
        os.chdir(old_cwd)
        sys.argv = old_argv
    return work, rc, buf.getvalue()

def expect_rc(label, rc, want, out):
    if rc == want:
        ok(f"{label}: exit {want}")
    else:
        head = "\n".join(out.splitlines()[:5])
        bad(f"{label}: expected exit {want}, got {rc}; output: {head}")

def expect_out(label, out, sub):
    if sub in out:
        ok(f"{label}: output names '{sub}'")
    else:
        head = "\n".join(out.splitlines()[:5])
        bad(f"{label}: output missing '{sub}'; output: {head}")

def err_case(case, fname, line, sub):
    reset(case)
    _, rc, out = run(case, "--check")
    expect_rc(f"{case} ({fname})", rc, 1, out)
    prefix = f"{case}/{fname}:{line}:"
    if any(ln.startswith(prefix) and sub in ln for ln in out.splitlines()):
        ok(f"{case}: {fname}:{line}: '{sub}'")
    else:
        head = "\n".join(out.splitlines()[:5])
        bad(f"{case}: no '{prefix}' line containing '{sub}'; output: {head}")
    return out

def ok_case(case):
    reset(case)
    _, rc, out = run(case, "--check")
    expect_rc(case, rc, 0, out)
    return out

def no_out(case, out, needle):
    if needle in out:
        bad(f"{case}: output unexpectedly mentions '{needle}'")
    else:
        ok(f"{case}: output free of '{needle}'")

# --- valid corpus ---
reset("valid-current")
_, rc, out = run("valid-current", "--check")
expect_rc("valid-current --check", rc, 0, out)

reset("valid")
work, rc, out = run("valid", "--check")
expect_rc("valid (stale README) --check", rc, 1, out)
expect_out("valid (stale README) --check", out, "README.md")
work, rc, out = run("valid", "--write")
expect_rc("valid --write", rc, 0, out)
expected_readme = (data / "valid-expected" / "README.md").read_bytes()
actual_readme = (work / "README.md").read_bytes()
if actual_readme == expected_readme:
    ok("valid --write: README matches expected byte-for-byte")
else:
    bad("valid --write: README differs from valid-expected/README.md")
first_write = actual_readme
work, rc, out = run("valid", "--write")
expect_rc("valid --write (2nd run)", rc, 0, out)
if (work / "README.md").read_bytes() == first_write:
    ok("valid --write idempotent")
else:
    bad("valid --write not idempotent")
work, rc, out = run("valid", "--check")
expect_rc("valid --check after --write", rc, 0, out)
readme_text = (work / "README.md").read_text("utf-8")
exp_text = expected_readme.decode("utf-8")
for needle in ("Intro text kept verbatim.", "Trailing notes | kept."):
    (ok if needle in readme_text else bad)(f"text outside markers preserved: {needle}")
for needle in ("superseded by 0003", "amended by 0003, 0004", r"Pipe \| title", r"a \| pipe", "[0001](0001-first-decision.md)"):
    (ok if (needle in exp_text and needle in readme_text) else bad)(f"generated cell: {needle}")
if "stale" in (data / "valid" / "README.md").read_text("utf-8"):
    ok("fixture left unmodified")
else:
    bad("fixture valid/README.md was mutated")

# --- error cases ---
error_cases = [
    ("missing-frontmatter", "0002-second.md", 1, "missing frontmatter", False),
    ("unterminated-frontmatter", "0002-second.md", 1, "unterminated frontmatter", False),
    ("unknown-key", "0002-second.md", 3, "unknown key", False),
    ("duplicate-key", "0002-second.md", 5, "duplicate key", False),
    ("bad-status", "0002-second.md", 2, "invalid status", False),
    ("superseded-no-by", "0002-second.md", 1, "superseded-by", False),
    ("supersededby-on-accepted", "0002-second.md", 3, "must be empty unless", False),
    ("supersedes-recip-a", "0002-second.md", 3, "reciprocity", False),
    ("supersedes-recip-b", "0001-first.md", 3, "reciprocity", False),
    ("list-nonexistent", "0002-second.md", 3, "nonexistent", False),
    ("self-reference", "0002-second.md", 3, "itself", False),
    ("list-leading-zero", "0002-second.md", 3, "write 1, not 0001", False),
    ("list-duplicate", "0002-second.md", 3, "duplicate element", False),
    ("list-malformed", "0002-x.md", 3, "inline integer list", False),
    ("list-malformed", "0003-x.md", 3, "inline integer list", False),
    ("list-malformed", "0004-x.md", 3, "inline integer list", False),
    ("duplicate-prefix", "0002-other.md", 1, "duplicate ADR number", False),
    ("h1-mismatch", "0002-second.md", 6, "does not match filename", False),
    ("missing-h1", "0002-second.md", 1, "missing H1", False),
    ("h1-nospace", "0002-second.md", 6, "malformed H1", False),
    ("h1-doubledash", "0002-second.md", 6, "malformed H1", False),
    ("missing-status", "0002-second.md", 1, "missing status", True),
    ("h1-doublespace", "0002-second.md", 6, "malformed H1", False),
    ("h1-trailing-space", "0002-second.md", 6, "malformed H1", False),
    ("h1-empty-title", "0002-second.md", 6, "malformed H1", False),
    ("h1-dash-title", "0002-second.md", 6, "malformed H1", False),
    ("invalid-utf8", "0002-second.md", 1, "not valid UTF-8", True),
    ("missing-summary", "0002-second.md", 1, "missing required key 'summary'", False),
    ("summary-plain", "0002-second.md", 3, "summary must use", False),
    ("summary-blank-line", "0002-second.md", 5, "blank line", False),
    ("summary-too-long", "0002-second.md", 3, "exceeds 400 characters", False),
    ("summary-401", "0002-second.md", 3, "exceeds 400 characters", False),
    ("legacy-status", "0002-second.md", 8, "legacy header bullet", False),
    ("legacy-date", "0002-second.md", 8, "legacy header bullet", False),
    ("bad-filename", "0002_bad.md", 1, "filename must be", False),
    ("crlf-adr", "0002-second.md", 1, "use LF line endings", False),
    ("crlf-readme", "README.md", 1, "use LF line endings", False),
    ("size-1001", "0002-second.md", 1, "1000-line", False),
    ("markers-missing", "README.md", 1, "marker", False),
    ("readme-quoted-marker", "README.md", 3, "marker", False),
    ("readme-duplicate-marker", "README.md", 6, "marker", False),
]
for case, fname, line, sub, no_tb in error_cases:
    out = err_case(case, fname, line, sub)
    if no_tb:
        (bad if "Traceback" in out else ok)(f"{case}: no traceback")

# --- valid edge cases ---
for c in ("valid-indented-rule", "valid-bom", "valid-blank-after-summary", "valid-blank-before-key", "valid-dotted-slug", "summary-400"):
    ok_case(c)
out = ok_case("size-400")
no_out("size-400", out, "0002-second.md")

for c in ("size-401", "size-1000"):
    reset(c)
    _, rc, out = run(c, "--check")
    expect_rc(c, rc, 0, out)
    if any(f"{c}/0002-second.md:1:" in ln and "400-line" in ln for ln in out.splitlines()):
        ok(f"{c}: warning '{c}/0002-second.md:1: ... 400-line'")
    else:
        bad(f"{c}: missing 400-line warning")
    if c == "size-1000":
        no_out("size-1000", out, "1000-line")

# --- README marker errors: --write must not write ---
for c in ("invalid-utf8", "readme-quoted-marker", "readme-duplicate-marker", "markers-missing", "crlf-readme"):
    reset(c)
    work, rc, out = run(c, "--write")
    expect_rc(f"{c} --write", rc, 1, out)
    if (work / "README.md").read_bytes() == (data / c / "README.md").read_bytes():
        ok(f"{c} --write: README byte-identical")
    else:
        bad(f"{c} --write modified README")

# --- stale README ---
reset("stale-readme")
_, rc, out = run("stale-readme", "--check")
expect_rc("stale-readme --check", rc, 1, out)
expect_out("stale-readme --check", out, "stale-readme/README.md:1:")
expect_out("stale-readme --check", out, "stale")
_, rc, out = run("stale-readme", "--write")
expect_rc("stale-readme --write", rc, 0, out)
_, rc, out = run("stale-readme", "--check")
expect_rc("stale-readme --check after --write", rc, 0, out)

# --- --write with validation errors leaves README untouched ---
reset("bad-status")
work, rc, out = run("bad-status", "--write")
expect_rc("bad-status --write", rc, 1, out)
expect_out("bad-status --write", out, "bad-status/0002-second.md:2:")
if (work / "README.md").read_bytes() == (data / "bad-status" / "README.md").read_bytes():
    ok("bad-status --write: README unchanged")
else:
    bad("bad-status --write modified README")

print()
if failures == 0:
    print("adr-index tests: all passed")
else:
    print(f"adr-index tests: {failures} failure(s)")
    sys.exit(1)
PY
