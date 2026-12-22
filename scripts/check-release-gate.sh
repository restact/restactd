#!/usr/bin/env bash
# Guard (ADR-0161 D2): no Cargo profile used for release artifacts sets `debug-assertions`.
# The host compiles its debug-only test seams under `cfg(debug_assertions)`: env-driven hooks that
# bend the compile-ceiling probes (boot.rs `bend_probes`) and pause the deploy path
# (compile_cache.rs `deploy_hit_pause`, `deploy_handoff_pause`, compile_cache/sched.rs, store.rs `test_pause`). A release
# build is one without it, so a profile that sets it would ship those hooks. Every profile except
# dev, test and bench is checked, in every Cargo.toml under the root, package overrides included.
# Self-test: scripts/check-release-gate-selftest.sh. Exit 0 clean, 1 on a violation (on stderr).
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exec python3 -I - "$ROOT" <<'PY'
import os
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
            bad.append(f"{path}: profile '{name}' sets debug-assertions = true, which would ship the debug-only test seams")

for b in bad:
    print(f"check-release-gate: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
