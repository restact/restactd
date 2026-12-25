#!/usr/bin/env bash
# Tests for scripts/release/sbom.sh (restactd#792). Stand-ins for cargo and cargo-cyclonedx on PATH: no network, no build.
#   sbom.sh --version vX.Y.Z[-pre] --out DIR [--root DIR]
#   sbom.sh --image OCI.tar --crates SBOM --out FILE
#   Writes OUT/<product>-<version>.cdx.json for the four archive products and the three runners.
#   Refuses (exit 1, `sbom: <reason>` on stderr, nothing left in OUT) a wrong cargo-cyclonedx version and a crate that
#   cargo builds but the SBOM lacks. Usage: exit 2.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
S="$HERE/sbom.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/sbom-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }
t()   { local d="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d" "$*"; fi; }

R="$TMP/root"; BIN="$TMP/bin"; mkdir -p "$BIN"
for d in host cli conformance examples/js-runner examples/py-runner examples/wasm-runner; do mkdir -p "$R/$d"; : > "$R/$d/Cargo.toml"; done
cat > "$BIN/fake.py" <<'PY'
import json, os, sys
a = sys.argv[1:]
def opt(n):
    return a[a.index(n) + 1] if n in a else ""
man = opt("--manifest-path"); d = os.path.dirname(man); name = {"host": "restactd", "cli": "restact"}.get(os.path.basename(d), os.path.basename(d))
target, full, nodef = opt("--target"), "postgres" in opt("--features"), "--no-default-features" in a
REG = "registry+https://github.com/rust-lang/crates.io-index#"
built = ["dep-a@1.0.0"]
if "darwin" in target: built.append("mac-only@2.0.0")
if full: built.append("sqlx@0.9.1")
if name == "wasm-runner" and not nodef: built.append("compiler@3.0.0")
if a[0] == "fetch":
    assert "--locked" in a
elif a[0] == "tree":
    assert "--locked" in a and "normal,build" in a
    print("%s v0.1.0 (%s)" % (name, d))
    for b in built: print("%s v%s" % tuple(b.split("@")))
    print("local-dep v0.1.0 (%s/local)" % d)
    if os.environ.get("FAKE_EXTRA_BUILT"): print("unlisted v9.9.9")
elif a[0] == "cyclonedx" and "--version" in a:
    print("cargo-cyclonedx-cyclonedx " + os.environ.get("FAKE_CDX_VERSION", "0.5.10"))
elif a[0] == "cyclonedx":
    root = "path+file://%s#%s@0.1.0" % (d, name); local = "path+file://%s/local#local-dep@0.1.0" % d
    refs = [REG + b for b in built + ["never-built@6.6.6"]] + [local]
    comp = lambda ref: {"type": "library", "bom-ref": ref, "name": ref.split("#")[1].split("@")[0], "version": ref.split("@")[-1], "scope": "excluded" if name == "restactd" else "required",
                        "purl": "pkg:cargo/" + ref.split("#")[1] + ("?download_url=file://local" if ref == local else "")}
    bom = {"bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1,
           "metadata": {"timestamp": "2001-01-01T00:00:00Z", "component": dict(comp(root), type="application", purl="pkg:cargo/x@0.1.0?download_url=file://.",
                        components=[{"type": "library", "bom-ref": root + " bin-target-0", "name": "t"}])},
           "components": [comp(r) for r in refs],
           "dependencies": [{"ref": root, "dependsOn": refs}] + [{"ref": r} for r in refs]}
    for where in (d, os.path.join(os.path.dirname(d), "sibling")):   # the real tool writes one beside every workspace member
        os.makedirs(where, exist_ok=True)
        json.dump(bom, open(os.path.join(where, opt("--override-filename") + ".json"), "w"))
else:
    sys.exit("fake: unexpected " + repr(a))
PY
for n in cargo cargo-cyclonedx; do printf '#!/bin/sh\nexec python3 -I "%s" "$@"\n' "$BIN/fake.py" > "$BIN/$n"; chmod +x "$BIN/$n"; done
run() { PATH="$BIN:$PATH" SOURCE_DATE_EPOCH=1760000000 "$S" "$@" >/dev/null 2>"$TMP/err"; RC=$?; ERR="$(cat "$TMP/err")"; }

O="$TMP/out"; run --version v0.1.0 --out "$O" --root "$R"
[ "$RC" -eq 0 ] && ok "a good run exits 0" || bad "a good run exits 0" "rc=$RC err=[$ERR]"
want="$(for p in js-runner py-runner restact restact-conformance restactd restactd-full wasm-runner; do echo "$p-v0.1.0.cdx.json"; done | sort)"
[ "$(ls "$O" 2>/dev/null)" = "$want" ] && ok "one SBOM per archive product and per runner" || bad "one SBOM per archive product and per runner" "$(ls "$O" 2>&1)"
left="$(find "$R" -name '*.json')"
[ -z "$left" ] && ok "nothing is left in the source tree" || bad "nothing is left in the source tree" "$left"

F="$O/restactd-full-v0.1.0.cdx.json" D="$O/restactd-v0.1.0.cdx.json"
has()  { jq -e --arg n "$2" '[.components[].name] | index($n) != null' "$1"; }
hasnt() { jq -e --arg n "$2" '[.components[].name] | index($n) == null' "$1"; }
t "the document has the three fields the attestation needs" jq -e '.bomFormat == "CycloneDX" and .specVersion == "1.5" and (.serialNumber | test("^urn:uuid:[0-9a-f-]{36}$"))' "$F"
t "the subject is the product at the release version" jq -e '.metadata.component | .name == "restactd-full" and .version == "0.1.0"' "$F"
t "the timestamp is SOURCE_DATE_EPOCH" jq -e '.metadata.timestamp == "2025-10-09T08:53:20Z"' "$F"
t "a feature's crate is in the full flavour" has "$F" sqlx
t "and not in the slim one" hasnt "$D" sqlx
t "a crate no build compiles is left out" hasnt "$F" never-built
t "a host SBOM holds the crates of the runners it ships" has "$D" py-runner
t "but not the wasm-runner it does not ship" hasnt "$D" wasm-runner
t "the client's SBOM holds no runner" hasnt "$O/restact-v0.1.0.cdx.json" js-runner
t "the wasm-runner SBOM covers the compiler half too" has "$O/wasm-runner-v0.1.0.cdx.json" compiler
t "a crate built for one target only names that target" jq -e '.components[] | select(.name == "mac-only") | [.properties[].value] == ["aarch64-apple-darwin"]' "$D"
t "a crate built for every target names none" jq -e '.components[] | select(.name == "dep-a") | has("properties") | not' "$D"
t "a crate only one graph builds into the output is required" jq -e '.components[] | select(.name == "dep-a") | .scope == "required"' "$D"
t "no component is listed twice" jq -e '[.components[]."bom-ref"] | length == (unique | length)' "$D"
t "every dependency reference resolves" jq -e '([.components[]."bom-ref"] + [.metadata.component."bom-ref"]) as $r | [.dependencies[] | .ref, (.dependsOn // [])[]] - $r == []' "$D"
if grep -qF "$TMP" "$O"/*.json || grep -q 'download_url=file' "$O"/*.json; then bad "no build path is in any SBOM"; else ok "no build path is in any SBOM"; fi

run --version v0.1.0 --out "$TMP/again" --root "$R"
if diff -r "$O" "$TMP/again" >/dev/null; then ok "two runs write the same bytes"; else bad "two runs write the same bytes"; fi

refused() { # refused DESC WORD : exit 1, a sbom: line naming WORD, nothing left in OUT or the tree
  run --version v0.1.0 --out "$TMP/r" --root "$R"
  if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep '^sbom: ' | grep -qF -- "$2" && [ -z "$(ls "$TMP/r" 2>/dev/null)" ] && [ -z "$(find "$R" -name '*.json')" ]; then ok "$1"; else bad "$1" "rc=$RC err=[$ERR]"; fi
}
export FAKE_EXTRA_BUILT=1; refused "a built crate the SBOM lacks is refused, naming it" unlisted; unset FAKE_EXTRA_BUILT
export FAKE_CDX_VERSION=0.5.9; refused "another cargo-cyclonedx version is refused" 0.5.10; unset FAKE_CDX_VERSION
for args in "" "--version v0.1.0" "--version 0.1.0 --out $TMP/u" "--version v0.1.0 --out $TMP/u --bogus x"; do
  # shellcheck disable=SC2086
  run $args; [ "$RC" -eq 2 ] && ok "usage: [$args]" || bad "usage: [$args]" "rc=$RC"
done

# ---- the image mode: the flavour's crates plus the Debian packages the built archive holds -------------------------
cat > "$BIN/oci.py" <<'PY'
import hashlib, io, json, sys, tarfile
out, arches, pkgs = sys.argv[1], sys.argv[2].split(","), sys.argv[3] == "pkgs"
blobs = {}
def blob(b):
    d = hashlib.sha256(b).hexdigest(); blobs["blobs/sha256/" + d] = b; return {"digest": "sha256:" + d, "size": len(b)}
def tar(files, mode):
    f = io.BytesIO()
    with tarfile.open(fileobj=f, mode=mode) as t:
        for n, b in files.items():
            i = tarfile.TarInfo(n); i.size = len(b); t.addfile(i, io.BytesIO(b))
    return f.getvalue()
ms = []
for a in arches:
    base = {"etc/os-release": b'ID=debian\nVERSION_ID="13"\n'}
    if pkgs:
        base["var/lib/dpkg/status.d/libc6"] = ("Package: libc6\nVersion: 2.41-12+deb13u1\nArchitecture: %s\nDescription: C\n more\n" % a).encode()
        base["var/lib/dpkg/status.d/libc6.md5sums"] = b"0 x\n"
        base["./var/lib/dpkg/status.d/tzdata"] = b"Package: tzdata\nVersion: 2026b-0+deb13u1\nArchitecture: all\n"
    layers = [blob(tar(base, "w:gz")), blob(tar({"usr/local/bin/restactd": b"x"}, "w"))]
    ms.append(dict(blob(json.dumps({"config": blob(b"{}"), "layers": layers}).encode()), platform={"os": "linux", "architecture": a}))
top = blob(json.dumps({"manifests": ms}).encode())
open(out, "wb").write(tar(dict(blobs, **{"index.json": json.dumps({"manifests": [top]}).encode()}), "w"))
PY
python3 -I "$BIN/oci.py" "$TMP/a.tar" amd64,arm64 pkgs; python3 -I "$BIN/oci.py" "$TMP/bare.tar" amd64 none
I="$TMP/image.cdx.json"; run --image "$TMP/a.tar" --crates "$D" --out "$I"
if [ "$RC" -eq 0 ]; then ok "the image mode exits 0"; else bad "the image mode exits 0" "rc=$RC err=[$ERR]"; fi
t "the image SBOM has the three fields the attestation needs" jq -e '.bomFormat == "CycloneDX" and .specVersion == "1.5" and (.serialNumber | test("^urn:uuid:"))' "$I"
t "its serial number is not the crate SBOM's" jq -e --slurpfile d "$D" '.serialNumber != $d[0].serialNumber' "$I"
t "its subject is the image" jq -e '.metadata.component | .type == "container" and .name == "ghcr.io/restact/restactd" and .version == "0.1.0"' "$I"
t "it lists the Debian packages of every platform" jq -e '[.components[].purl | select(startswith("pkg:deb/"))] == ["pkg:deb/debian/libc6@2.41-12%2Bdeb13u1?arch=amd64&distro=debian-13","pkg:deb/debian/libc6@2.41-12%2Bdeb13u1?arch=arm64&distro=debian-13","pkg:deb/debian/tzdata@2026b-0%2Bdeb13u1?arch=all&distro=debian-13"]' "$I"
t "it keeps the crates and the runners" jq -e '[.components[].name] | index("dep-a") != null and index("py-runner") != null' "$I"
t "it leaves out a crate built for macOS only" hasnt "$I" mac-only
t "no reference in it dangles" jq -e '([.components[]."bom-ref"] + [.metadata.component."bom-ref"]) as $r | [.dependencies[] | .ref, (.dependsOn // [])[]] - $r == []' "$I"
run --image "$TMP/bare.tar" --crates "$D" --out "$TMP/bare.json"
if [ "$RC" -eq 1 ] && [ ! -e "$TMP/bare.json" ] && printf '%s' "$ERR" | grep -q '^sbom: .*package'; then ok "an image with no package list is refused"; else bad "an image with no package list is refused" "rc=$RC err=[$ERR]"; fi
run --image "$TMP/none.tar" --crates "$D" --out "$TMP/bare.json"
if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep -q '^sbom: '; then ok "a missing archive is refused"; else bad "a missing archive is refused" "rc=$RC err=[$ERR]"; fi
echo '{}' > "$TMP/empty.json"; echo nojson > "$TMP/bad.json"
for c in empty bad; do
  run --image "$TMP/a.tar" --crates "$TMP/$c.json" --out "$TMP/bare.json"
  if [ "$RC" -eq 1 ] && [ ! -e "$TMP/bare.json" ] && [ "$(printf '%s\n' "$ERR" | wc -l)" -eq 1 ] && printf '%s' "$ERR" | grep -q '^sbom: '; then ok "a crate SBOM that is $c is refused in one line"; else bad "a crate SBOM that is $c is refused in one line" "rc=$RC err=[$ERR]"; fi
done
run --image "$TMP/a.tar" --out "$TMP/bare.json"
if [ "$RC" -eq 2 ]; then ok "usage: --image without --crates"; else bad "usage: --image without --crates" "rc=$RC"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"; [ "$fail" -eq 0 ]
