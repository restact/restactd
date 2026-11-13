#!/usr/bin/env bash
# Guard (ADR-0161 D2): the static half of the release gate.
#   check-release-gate.sh          what every change must hold (CI's static job):
#     (a) no Cargo profile used for release artifacts sets `debug-assertions`. A release build is one
#         without it, so a profile that sets it would switch the gate off. Every profile except dev,
#         test and bench is checked, in every Cargo.toml under the root, package overrides included;
#     (c) a readiness constant set to true needs its token's bridge suite
#         (cli/scripts/mcp/m14-http-verbs.sh) and its guide section (an HTTP section in
#         docs/authoring-verbs.md; a docs/guides/*webhook*.md guide). Nothing to check while both
#         constants are false.
#   check-release-gate.sh --tag    the same, plus what only a tag must hold (run by preflight.sh):
#     (b) a tree holding wit/http.wit is not taggable while VERB_HTTP_HANDLER_READY is false, so a
#         release never ships WIT for a feature it refuses to run. Main holds the file legitimately
#         between its landing and the flip, so CI does not check it.
# Self-test: scripts/check-release-gate-selftest.sh. Exit 0 clean, 1 on a violation (on stderr), 2 on usage.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
case "${1:-}" in "") TAG=0 ;; --tag) TAG=1 ;; *) echo "usage: check-release-gate.sh [--tag]" >&2; exit 2 ;; esac
exec python3 -I - "$ROOT" "$TAG" <<'PY'
import os
import re
import sys
import tomllib

root = sys.argv[1]
tag = sys.argv[2] == "1"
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

mod = os.path.join(root, "host", "src", "http_verb", "mod.rs")
try:
    text = open(mod, encoding="utf-8").read()
except OSError:
    text = ""


def const(name):
    m = re.search(r"const\s+" + name + r"\s*:\s*bool\s*=\s*(true|false)\s*;", text)
    return None if not m else m.group(1) == "true"


handlers, webhook = const("VERB_HTTP_HANDLER_READY"), const("WEBHOOK_VERIFICATION_READY")

wit = os.path.join(root, "wit", "http.wit")
if tag and os.path.exists(wit):
    if handlers is None:
        bad.append("wit/http.wit exists but VERB_HTTP_HANDLER_READY cannot be read from host/src/http_verb/mod.rs")
    elif not handlers:
        bad.append("wit/http.wit exists while VERB_HTTP_HANDLER_READY is false: a release must not ship WIT for a feature it refuses to run")


def read(rel):
    try:
        return open(os.path.join(root, rel), encoding="utf-8").read()
    except OSError:
        return ""


def guide_ok(token):
    if token == "handlers":
        return re.search(r"(?m)^#+ .*\bHTTP\b", read("docs/authoring-verbs.md")) is not None
    d = os.path.join(root, "docs", "guides")
    return os.path.isdir(d) and any("webhook" in f.lower() and f.endswith(".md") for f in os.listdir(d))


for flag, name, const_name in ((handlers, "handlers", "VERB_HTTP_HANDLER_READY"), (webhook, "webhook", "WEBHOOK_VERIFICATION_READY")):
    if flag is not True:
        continue
    if not os.path.exists(os.path.join(root, "cli", "scripts", "mcp", "m14-http-verbs.sh")):
        bad.append(f"{const_name} is true but cli/scripts/mcp/m14-http-verbs.sh does not exist")
    if not guide_ok(name):
        want = "an HTTP section in docs/authoring-verbs.md" if name == "handlers" else "a webhook guide under docs/guides/"
        bad.append(f"{const_name} is true but {want} does not exist")

for b in bad:
    print(f"check-release-gate: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
