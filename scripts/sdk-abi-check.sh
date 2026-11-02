#!/usr/bin/env bash
# ABI golden for every guest example (restact#233, #497).
#
# Builds each restact-sdk example (examples/*-sdk) and each cargo-component example that depends on
# wit-bindgen-rt, prints the component's imports and exports with `wasm-tools component wit`, and
# diffs that against the goldens under sdk/rust/abi-golden/. A bindings-generator change (the
# wit-bindgen currency pass) must not change what a built component imports or exports.
#
#   scripts/sdk-abi-check.sh            check against the goldens (exit 1 on a diff)
#   scripts/sdk-abi-check.sh --update   rewrite the goldens from the current build
#
# The two scripting-tier runners (examples/js-runner, py-runner) also depend on wit-bindgen-rt but
# need the WASI SDK / pinned runner toolchain; add them with SDK_ABI_RUNNERS=1.
# Exit 2: wasm-tools or cargo-component is missing.
# Not part of CI (make sdk-abi-check).
set -euo pipefail
cd "$(dirname "$0")/.."

update=0
case "${1:-}" in
  "") ;;
  --update) update=1 ;;
  *) echo "usage: $0 [--update]" >&2; exit 2 ;;
esac

for tool in wasm-tools cargo-component; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "sdk-abi-check: $tool is not installed (mise use -g cargo:$tool)" >&2
    exit 2
  }
done

golden=sdk/rust/abi-golden
mkdir -p "$golden"

sdk_examples=$(for d in examples/*-sdk; do basename "$d"; done | sort)
cc_examples=$(rg -l wit-bindgen-rt --glob 'Cargo.toml' examples 2>/dev/null \
  | sed -e 's|^examples/||' -e 's|/Cargo.toml$||' | sort)
if [ "${SDK_ABI_RUNNERS:-0}" != 1 ]; then
  cc_examples=$(echo "$cc_examples" | grep -vE '^(js|py)-runner$' || true)
fi

fail=0
check() { # check <example> <wasm>
  local ex=$1 wasm=$2 got
  [ -f "$wasm" ] || { echo "FAIL $ex: no component at $wasm"; fail=1; return; }
  got=$(mktemp "${TMPDIR:-/tmp}/sdk-abi-check.XXXXXX")
  wasm-tools component wit "$wasm" >"$got"
  if [ "$update" = 1 ]; then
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
