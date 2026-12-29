#!/usr/bin/env bash
# Self-test of check-cargo-manifests.py (restactd#520): a clean tree passes; each defect fires.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
g="$here/check-cargo-manifests.py"
t="$(mktemp -d "${TMPDIR:-/tmp}/check-cargo-manifests-selftest.XXXXXX")"; trap 'rm -rf "$t"' EXIT
mk() { mkdir -p "$t/$1"; printf '[package]\nname = "%s"\nversion = "0.1.0"\n%s' "$2" "${3:-}" > "$t/$1/Cargo.toml"; }
printf '[workspace]\nmembers = ["host"]\nexclude = ["ex"]\n' > "$t/Cargo.toml"
mk host real '[dependencies]
rmcp = "3.16"
'; mk ex/a a
python3 "$g" "$t" >/dev/null || { echo "selftest: clean tree must pass" >&2; exit 1; }
mk fx/stray stray
if python3 "$g" "$t" >/dev/null 2>&1; then echo "selftest: stray manifest must fail" >&2; exit 1; fi
printf '\n[workspace]\n' >> "$t/fx/stray/Cargo.toml"
python3 "$g" "$t" >/dev/null || { echo "selftest: own [workspace] must pass" >&2; exit 1; }
mk fx/dup real "
[workspace]
"
if python3 "$g" "$t" >/dev/null 2>&1; then echo "selftest: duplicate member name must fail" >&2; exit 1; fi
rm "$t/fx/dup/Cargo.toml"
for req in '"3.16"' '"=3.16.2"' '"4.0"' '{ version = "3.20", features = ["server"] }'; do
  mk host real "[dependencies]
rmcp = $req
"
  python3 "$g" "$t" >/dev/null || { echo "selftest: rmcp = $req must pass" >&2; exit 1; }
done
for req in '"3.7"' '"3.15.9"' '"3"' '">=3.7"' '{ version = "3.7", features = ["server"] }' '{ path = "../rmcp" }' '{ workspace = true }'; do
  mk host real "[dependencies]
rmcp = $req
"
  if out="$(python3 "$g" "$t" 2>&1)"; then echo "selftest: rmcp = $req must fail" >&2; exit 1; fi
  case "$out" in *"host/Cargo.toml: "*rmcp*"3.16 or later"*) ;; *) echo "selftest: rmcp = $req failed for another reason: $out" >&2; exit 1 ;; esac
done
for deps in '' '[dependencies]
mcp = { package = "rmcp", version = "3.7" }
' "[target.'cfg(unix)'.dependencies]
rmcp = \"3.7\"
"; do
  mk host real "$deps"
  if python3 "$g" "$t" >/dev/null 2>&1; then echo "selftest: rmcp missing from [dependencies] must fail: $deps" >&2; exit 1; fi
done
echo "check-cargo-manifests-selftest: ok"
