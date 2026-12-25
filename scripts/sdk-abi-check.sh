#!/usr/bin/env bash
# ABI golden for every guest example (restact#233, #497).
#
# Builds each restact-sdk example (examples/*-sdk) and each cargo-component example that depends on
# wit-bindgen-rt, prints the component's imports and exports with `wasm-tools component wit`, and
# diffs that against the goldens under sdk/rust/abi-golden/. A bindings-generator change (the
# wit-bindgen currency pass) must not change what a built component imports or exports.
#
# The goldens leave out `wasi:clocks`: its imports, its package and every `use` of it. std and the
# wasip1 adapter pull the clocks into every guest, and which clock functions appear changes with the Rust and
# cargo-component versions. The goldens therefore record none, those an example uses itself included. Everything else stays recorded, `rest-act:plugin` and
# the other `wasi:*` interfaces included. Regenerate with --update, never by hand.
#
#   scripts/sdk-abi-check.sh            check against the goldens (exit 1 on a diff)
#   scripts/sdk-abi-check.sh --update   rewrite the goldens from the current build
#   scripts/sdk-abi-check.sh --goldens  only check that every example has a golden and every golden an example
#
# The two scripting-tier runners (examples/js-runner, py-runner) also depend on wit-bindgen-rt but
# need the WASI SDK / pinned runner toolchain; add them with SDK_ABI_RUNNERS=1.
# Exit 2: wasm-tools or cargo-component is missing.
# CI runs only --goldens (make check-abi-goldens), which builds nothing, so a stale golden is found by
# make sdk-abi-check alone.
set -euo pipefail
cd "$(dirname "$0")/.."

update=0 goldens_only=0
case "${1:-}" in
  "") ;;
  --update) update=1 ;;
  --goldens) goldens_only=1 ;;
  *) echo "usage: $0 [--update|--goldens]" >&2; exit 2 ;;
esac

golden=sdk/rust/abi-golden

# grep, not rg, because the CI runner image has no ripgrep.
names() { sed -e 's|^examples/||' -e 's|/Cargo.toml$||' | sort; }
sdk_examples=$(for f in examples/*-sdk/Cargo.toml; do [ ! -f "$f" ] || echo "$f"; done | names)
cc_examples=$({ grep -l wit-bindgen-rt examples/*/Cargo.toml 2>/dev/null || true; } | names)
runners=$(grep -xE '(js|py)-runner' <<<"$cc_examples" || true)
if [ "${SDK_ABI_RUNNERS:-0}" != 1 ]; then
  cc_examples=$(grep -vxE '(js|py)-runner' <<<"$cc_examples" || true)
fi

[ -n "$sdk_examples" ] || { echo "sdk-abi-check: found no SDK example under examples/" >&2; exit 1; }
[ -n "$cc_examples" ] || { echo "sdk-abi-check: found no cargo-component example under examples/" >&2; exit 1; }

if [ "$goldens_only" = 1 ]; then
  bad=0
  for ex in $sdk_examples $cc_examples; do
    [ -f "$golden/$ex.wit" ] || {
      echo "FAIL $ex: no golden at $golden/$ex.wit; run scripts/sdk-abi-check.sh --update" >&2
      bad=1
    }
  done
  for f in "$golden"/*.wit; do
    [ -f "$f" ] || continue
    ex=$(basename "$f" .wit)
    grep -qxF -- "$ex" <<<"$sdk_examples"$'\n'"$cc_examples"$'\n'"$runners" || {
      echo "FAIL $f: no example named $ex; delete the golden" >&2
      bad=1
    }
  done
  [ "$bad" = 0 ] || exit 1
  echo "sdk-abi-check: every example has a golden and every golden an example"
  exit 0
fi

for tool in wasm-tools cargo-component; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "sdk-abi-check: $tool is not installed (mise use -g cargo:$tool)" >&2
    exit 2
  }
done

mkdir -p "$golden"

# drop_clocks: `wasm-tools component wit` text on stdin, the same text without wasi:clocks on stdout.
drop_clocks() {
  awk '
    /^package wasi:clocks@/ { skip = 1; next }
    skip == 1 { if ($0 == "}") skip = 2; next }
    skip == 2 && $0 == "" { next }
    { skip = 0 }
    /^ *(import|use) wasi:clocks\// { next }
    { print }
  '
}

fail=0
check() { # check <example> <wasm>
  local ex=$1 wasm=$2 got
  [ -f "$wasm" ] || { echo "FAIL $ex: no component at $wasm"; fail=1; return; }
  got=$(mktemp "${TMPDIR:-/tmp}/sdk-abi-check.XXXXXX")
  wasm-tools component wit "$wasm" | drop_clocks >"$got"
  if grep -n 'wasi:clocks' "$got"; then
    echo "FAIL $ex: wasi:clocks survived drop_clocks; the wasm-tools output format changed"; fail=1
  elif [ "$update" = 1 ]; then
    cp "$got" "$golden/$ex.wit"
    echo "updated $golden/$ex.wit"
  elif [ ! -f "$golden/$ex.wit" ]; then
    echo "FAIL $ex: no golden at $golden/$ex.wit"; fail=1
  elif diff -u "$golden/$ex.wit" "$got"; then
    echo "ok   $ex"
  else
    echo "FAIL $ex: component ABI differs from $golden/$ex.wit"; fail=1
  fi
  rm -f "$got"
}

for ex in $sdk_examples; do
  echo "==> building examples/$ex"
  ( cd "examples/$ex" && cargo build --release --target wasm32-wasip2 )
  check "$ex" "examples/$ex/target/wasm32-wasip2/release/${ex//-/_}.wasm"
done

for ex in $cc_examples; do
  echo "==> building examples/$ex"
  if [ "$ex" = netizen ]; then
    # netizen imports wasi:sockets on purpose and targets wasm32-wasip2 (scripts/build-examples.sh).
    ( cd "examples/$ex" && cargo component build --release --target wasm32-wasip2 )
    check "$ex" "examples/$ex/target/wasm32-wasip2/release/${ex//-/_}.wasm"
  else
    ( cd "examples/$ex" && cargo component build --release )
    check "$ex" "examples/$ex/target/wasm32-wasip1/release/${ex//-/_}.wasm"
  fi
done

[ "$fail" = 0 ] || { echo "sdk-abi-check: FAILED"; exit 1; }
echo "sdk-abi-check: all component ABIs match $golden"
