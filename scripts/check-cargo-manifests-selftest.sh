#!/usr/bin/env bash
# Self-test of check-cargo-manifests.py (restactd#520): a clean tree passes; each defect fires.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
g="$here/check-cargo-manifests.py"
t="$(mktemp -d "${TMPDIR:-/tmp}/check-cargo-manifests-selftest.XXXXXX")"; trap 'rm -rf "$t"' EXIT
mk() { mkdir -p "$t/$1"; printf '[package]\nname = "%s"\nversion = "0.1.0"\n%s' "$2" "${3:-}" > "$t/$1/Cargo.toml"; }
printf '[workspace]\nmembers = ["host"]\nexclude = ["ex"]\n' > "$t/Cargo.toml"
mk host real; mk ex/a a
python3 "$g" "$t" >/dev/null || { echo "selftest: clean tree must pass" >&2; exit 1; }
mk fx/stray stray
if python3 "$g" "$t" >/dev/null 2>&1; then echo "selftest: stray manifest must fail" >&2; exit 1; fi
printf '\n[workspace]\n' >> "$t/fx/stray/Cargo.toml"
python3 "$g" "$t" >/dev/null || { echo "selftest: own [workspace] must pass" >&2; exit 1; }
mk fx/dup real "
[workspace]
"
if python3 "$g" "$t" >/dev/null 2>&1; then echo "selftest: duplicate member name must fail" >&2; exit 1; fi
echo "check-cargo-manifests-selftest: ok"
