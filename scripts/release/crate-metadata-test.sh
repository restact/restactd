#!/usr/bin/env bash
# T4: the publish metadata every crates.io crate needs (release.md 6.2), read with `cargo metadata
# --no-deps --offline` (no compile). Each crate is publishable, so `publish` must not restrict it.
set -u
here="$(cd "$(dirname "$0")" && pwd)"; R="$(cd "$here/../.." && pwd)"
cd "$R" || exit 2
meta="$(cargo metadata --no-deps --offline --format-version 1 2>/dev/null)" || { echo "FAIL - cargo metadata failed"; exit 1; }
# restact-sdk is its own workspace (sdk/rust), published beside the four.
sdkmeta="$(cargo metadata --no-deps --offline --format-version 1 --manifest-path sdk/rust/Cargo.toml 2>/dev/null)" || { echo "FAIL - cargo metadata (sdk/rust) failed"; exit 1; }
printf '%s\n%s' "$meta" "$sdkmeta" | python3 -I -c '
import json, sys, os
import re
raw = sys.stdin.read().split("\n", 1)
m = json.loads(raw[0]); ws = {p["name"] for p in m["packages"]}; m["packages"] += json.loads(raw[1])["packages"]; root = os.getcwd(); fail = 0
def bad(s):
    global fail; fail = 1; print("FAIL - " + s)
def ok(s): print("ok   - " + s)
want = {"restact-cwasm", "restactd", "restact-conformance", "restact", "restact-sdk"}
pk = {p["name"]: p for p in m["packages"]}
# a new workspace member must be added to the list above (or published deliberately), not skipped
for n in sorted(ws - want): bad(n + ": workspace member not covered by the publish-metadata check")
for n in sorted(want):
    p = pk.get(n)
    if not p: bad(n + ": not a workspace member"); continue
    errs = []
    if p.get("repository") != "https://github.com/restact/restactd": errs.append("repository must be https://github.com/restact/restactd (inherited from [workspace.package]), got %r" % p.get("repository"))
    if not p.get("description"): errs.append("description missing")
    if not p.get("license"): errs.append("license missing")
    kw = p.get("keywords") or []
    if not (1 <= len(kw) <= 5): errs.append("keywords must be 1..5 entries, got %r" % kw)
    # crates.io (and cargo publish) refuse a keyword over 20 characters or outside this alphabet
    for k in kw:
        if len(k) > 20 or not re.fullmatch(r"[A-Za-z][A-Za-z0-9_+-]*", k): errs.append("keyword %r is not a valid crates.io keyword" % k)
    if not p.get("categories"): errs.append("categories missing")
    elif len(p["categories"]) > 5: errs.append("categories must be at most 5 entries, got %r" % p["categories"])
    if not p.get("rust_version"): errs.append("rust-version missing")
    rd = p.get("readme")
    d = os.path.dirname(p["manifest_path"])
    if not rd: errs.append("readme not declared")
    elif not os.path.isfile(os.path.join(d, rd)): errs.append("readme %s does not exist in the crate dir" % rd)
    if p.get("publish") is not None: errs.append("publish must not be restricted (publishable crate), got %r" % p.get("publish"))
    # include: declared in the manifest text (cargo metadata does not expose it)
    txt = open(p["manifest_path"]).read()
    # restact-sdk lists what to leave out instead; the others list what to carry.
    if n == "restact-sdk":
        if not any(l.strip().startswith("exclude") for l in txt.splitlines()): errs.append("no exclude list in Cargo.toml")
    elif not any(l.strip().startswith("include") for l in txt.splitlines()): errs.append("no include list in Cargo.toml")
    elif "README.md" not in txt.split("include",1)[1].split("]",1)[0]: errs.append("include list omits README.md")
    for e in errs: bad(n + ": " + e)
    if not errs: ok(n + ": publish metadata complete")
# restactd ships docs.rs features and its README as the crates.io page
host = open(os.path.join(root, "host/Cargo.toml")).read()
if "[package.metadata.docs.rs]" in host: ok("restactd: docs.rs metadata")
else: bad("restactd: [package.metadata.docs.rs] missing")
# the cwasm crate says it is internal
d = (pk.get("restact-cwasm") or {}).get("description") or ""
if "internal" in d.lower(): ok("restact-cwasm: description marks it internal")
else: bad("restact-cwasm: description must say the crate is internal to restactd")
# lockstep: internal requirements stay exact
for n in ("restactd",):
    for dep in pk.get(n, {}).get("dependencies", []):
        if dep["name"] == "restact-cwasm" and not dep["req"].startswith("="): bad("restactd: restact-cwasm requirement must be exact (=), got " + dep["req"])
sys.exit(fail)
'
rc=$?
for c in host/cwasm cli conformance host sdk/rust; do
  [ -f "$R/$c/README.md" ] && echo "ok   - $c/README.md exists" || { echo "FAIL - $c/README.md missing (crates.io page)"; rc=1; }
done
exit "$rc"
