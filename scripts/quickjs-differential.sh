#!/usr/bin/env bash
# Opt-in (not in `make ci`): the T5a corpus (host/tests/data/quickjs-differential) must give the same output on the
# pristine runner (the crate pinned in SOURCE, no patches) and the patched one (ADR-0173). Two cold QuickJS builds.
#
#   scripts/quickjs-differential.sh            check both runners against the goldens, so against each other
#   UPDATE=1 scripts/quickjs-differential.sh   rewrite the goldens from the PRISTINE build, then check the patched one
#
# Not done here: the cost corpus (the patched runner's fuel per builtin call against the pristine one's, design
# section 4). It needs the poll sites, which land with the patches after 0002; this prints a note until then.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"
W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-differential.XXXXXX")"
[ "${KEEP:-0}" = 1 ] && echo "work dir kept: $W" || trap 'rm -rf "$W"' EXIT

echo "== patched runner"
./scripts/build-js-runner.sh >"$W/patched.log" 2>&1 || { tail -n 30 "$W/patched.log" >&2; echo "quickjs-differential: the patched build failed" >&2; exit 1; }
patched="$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
cp "$patched" "$W/patched.wasm"

# The pristine build is the same crate sources with the [patch] and exclude removed, so cargo takes rquickjs-sys
# from the registry; the committed lock fixes every other version.
echo "== pristine runner (rquickjs-sys from the registry)"
mkdir -p "$W/p/examples"
cp -R wit "$W/p/wit"
mkdir "$W/p/examples/js-runner"
cp -R examples/js-runner/src examples/js-runner/Cargo.lock "$W/p/examples/js-runner/"
# rquickjs-core asks for a caret `rquickjs-sys`, so the exact pin from SOURCE goes in as a direct dependency, and the
# resolved lock entry is checked against SOURCE's crate hash below.
src() { sed -n "s/^$1=//p" examples/js-runner/quickjs/SOURCE | head -n1; }
VERSION="$(src VERSION)"; SHA="$(src SHA256)"
[ -n "$VERSION" ] && [ -n "$SHA" ] || { echo "quickjs-differential: SOURCE needs VERSION and SHA256" >&2; exit 1; }
awk -v pin="rquickjs-sys = \"=$VERSION\"" '/^# The vendored rquickjs-sys/{skip=1} !skip{print} /^\[dependencies\]/{print pin}' \
  examples/js-runner/Cargo.toml >"$W/p/examples/js-runner/Cargo.toml"
printf '\n[workspace]\n' >>"$W/p/examples/js-runner/Cargo.toml"
( cd "$W/p/examples/js-runner" && CARGO_TARGET_DIR="$W/p/target" cargo component build --release --target wasm32-wasip2 ) \
  >"$W/pristine.log" 2>&1 || { tail -n 30 "$W/pristine.log" >&2; echo "quickjs-differential: the pristine build failed" >&2; exit 1; }
blk="$(awk '/^name = "rquickjs-sys"$/{s=1;next} s&&/^(\[\[|$)/{exit} s{print}' "$W/p/examples/js-runner/Cargo.lock")"
if ! printf '%s\n' "$blk" | grep -qx "version = \"$VERSION\"" || ! printf '%s\n' "$blk" | grep -qx "checksum = \"$SHA\""; then
  echo "quickjs-differential: the pristine build did not resolve rquickjs-sys $VERSION with checksum $SHA (SOURCE); it is not the pinned crate" >&2
  printf '%s\n' "$blk" >&2; exit 1
fi
pristine="$W/p/target/wasm32-wasip2/release/js_runner.wasm"
[ -f "$pristine" ] || { echo "quickjs-differential: no pristine runner at $pristine" >&2; exit 1; }
if cmp -s "$pristine" "$W/patched.wasm"; then
  echo "quickjs-differential: the pristine and the patched runner are byte-identical; the patches are not in the build" >&2; exit 1
fi

run() { # $1 = runner, $2 = label
  echo "== T5a corpus on the $2 runner"
  QUICKJS_DIFFERENTIAL_WASM="$1" RESTACT_REQUIRE_JS=1 cargo test -p restactd --test js_runner_differential
}
run "$pristine" pristine
UPDATE= run "$W/patched.wasm" patched
echo "== cost corpus: not run (needs the poll sites, which come after patch 0002)"
echo "== quickjs-differential: ok (pristine and patched runners agree on the corpus)"
