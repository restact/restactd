#!/usr/bin/env bash
# Guard (ADR-0161 D2): the static half of the release gate.
#   (a) No Cargo profile used for release artifacts sets `debug-assertions`. A release build is one
#       without it, so a profile that sets it would switch the gate off. Every profile except dev,
#       test and bench is checked, in every Cargo.toml under the root, package overrides included.
#   (b) A tree holding wit/http.wit is not taggable while VERB_HTTP_HANDLER_READY is false, so a
#       release never ships WIT for a feature it refuses to run.
# Self-test: scripts/check-release-gate-selftest.sh. Exit 0 clean, 1 on a violation (on stderr).
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exec python3 -I - "$ROOT" <<'PY'
import os
import re
import sys
import tomllib

root = sys.argv[1]
SKIP = {"target", "node_modules", ".git", ".claude", ".superpowers"}
NON_RELEASE = {"dev", "test", "bench"}
bad = []


def sets_it(table):
    """True when this table, or one nested in it (package overrides, build-override), turns it on."""
    if not isinstance(table, dict):
        return False
    if table.get("debug-assertions") is True:
        return True
    return any(sets_it(v) for v in table.values())


for d, dirs, files in os.walk(root):
    dirs[:] = [x for x in dirs if x not in SKIP]
    if "Cargo.toml" not in files:
        continue
    path = os.path.relpath(os.path.join(d, "Cargo.toml"), root)
    try:
        with open(os.path.join(d, "Cargo.toml"), "rb") as f:
            doc = tomllib.load(f)
    except (OSError, tomllib.TOMLDecodeError) as e:
        bad.append(f"{path}: cannot read: {e}")
        continue
    for name, table in (doc.get("profile") or {}).items():
        if name not in NON_RELEASE and sets_it(table):
            bad.append(f"{path}: profile '{name}' sets debug-assertions = true, which switches the release gate off")

wit = os.path.join(root, "wit", "http.wit")
if os.path.exists(wit):
    mod = os.path.join(root, "host", "src", "http_verb", "mod.rs")
    try:
        text = open(mod, encoding="utf-8").read()
    except OSError:
        text = ""
    m = re.search(r"const\s+VERB_HTTP_HANDLER_READY\s*:\s*bool\s*=\s*(true|false)\s*;", text)
    if not m:
        bad.append("wit/http.wit exists but VERB_HTTP_HANDLER_READY cannot be read from host/src/http_verb/mod.rs")
    elif m.group(1) != "true":
        bad.append("wit/http.wit exists while VERB_HTTP_HANDLER_READY is false: a release must not ship WIT for a feature it refuses to run")

for b in bad:
    print(f"check-release-gate: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
