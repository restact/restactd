#!/usr/bin/env python3
"""Guard (restactd#520): every Cargo.toml in the repo must be safe for `cargo install --git`.

Cargo loads EVERY manifest in a checkout. A manifest under the root workspace's directory that is
not a member, not in `workspace.exclude` and has no `[workspace]` table of its own aborts the
install ("current package believes it's in a workspace when it's not"); a non-member package that
shares a member's name leaves `cargo install <name>` with two candidates.

It also holds the lowest version a manifest may accept where older ones are unsafe (FLOORS): the lock file
protects this repo's builds, not a project that embeds the crate.

Usage: check-cargo-manifests.py [REPO_ROOT]   (default: the repo this script lives in)
Self-test: scripts/check-cargo-manifests-selftest.sh. Run via `make check-cargo-manifests`.
"""
import fnmatch
import os
import re
import sys
import tomllib

# (manifest directory, dependency): lowest major.minor. rmcp logs /mcp payloads at `trace` since 3.13, and
# `no_mcp_payloads` in host/src/telemetry.rs drops only `trace`; 3.16 is what the lock file has.
FLOORS = {("host", "rmcp"): (3, 16)}

SKIP = {"target", "node_modules", ".git", ".claude"}


def manifests(root):
    for d, dirs, files in os.walk(root):
        dirs[:] = [x for x in dirs if x not in SKIP]
        if "Cargo.toml" in files:
            yield os.path.relpath(d, root)


def load(root, rel):
    with open(os.path.join(root, rel, "Cargo.toml"), "rb") as f:
        return tomllib.load(f)


def under(rel, pat):
    return rel == pat or rel.startswith(pat.rstrip("/") + "/")


def floor_error(rel, dep, floor, data):
    spec = data.get("dependencies", {}).get(dep)
    want = f"{floor[0]}.{floor[1]} or later"
    req = spec if isinstance(spec, str) else (spec or {}).get("version")
    if req is None:
        return f"{rel}/Cargo.toml: [dependencies] must name {dep} with its own version, {want}"
    m = re.fullmatch(r"[=^~]?\s*(\d+)\.(\d+)(\.\d+)?", req)
    if m and (int(m[1]), int(m[2])) >= floor:
        return None
    return f"{rel}/Cargo.toml: {dep} = \"{req}\" must be a plain requirement of {want}"


def main(root):
    root = os.path.abspath(root)
    ws = load(root, ".").get("workspace", {})
    members = ws.get("members", [])
    excludes = ws.get("exclude", [])
    errs, floors, names = [], [], {}
    for rel in sorted(manifests(root)):
        data = load(root, rel)
        name = data.get("package", {}).get("name")
        is_member = rel == "." or any(fnmatch.fnmatch(rel, m) for m in members)
        if not is_member and not any(under(rel, e) for e in excludes) and "workspace" not in data:
            errs.append(f"{rel}/Cargo.toml: not a workspace member, not in workspace.exclude and no own [workspace] table")
        floors += [floor_error(rel, dep, low, data) for (at, dep), low in FLOORS.items() if at == rel]
        if name:
            names.setdefault(name, []).append((rel, is_member))
    for name, hits in sorted(names.items()):
        if len(hits) > 1 and any(m for _, m in hits):
            errs.append(f"package name '{name}' is shared by a workspace member and " + ", ".join(r for r, m in hits if not m))
    floors = [e for e in floors if e]
    for e in errs + floors:
        print(f"check-cargo-manifests: {e}", file=sys.stderr)
    if errs:
        print("check-cargo-manifests: `cargo install --git` would fail or be ambiguous (restactd#520).", file=sys.stderr)
    if errs or floors:
        return 1
    print(f"check-cargo-manifests: ok ({sum(len(h) for h in names.values())} packages)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), "..")))
