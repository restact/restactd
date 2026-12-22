#!/usr/bin/env bash
# Build the Rust example verbs (WASI 0.2 components) with cargo-component.
# Output: examples/<name>/target/wasm32-wasip1/release/<name>.wasm (the host's
# examples/restact-seed.json names these paths). The shared JavaScript runner
# is built separately by build-js-runner.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

# EXAMPLES="demo word-count" builds only those; unset builds them all.
want() { [ -z "${EXAMPLES:-}" ] || case " $EXAMPLES " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

for ex in demo render-html render-pdf obj-probe obj-remove-probe identity-probe http-probe http-probe-gated http-probe-query word-count summarize lifecycle-hook; do
  if want "$ex" && [ -d "examples/$ex" ]; then
    echo "==> building examples/$ex"
    ( cd "examples/$ex" && cargo component build --release )
  fi
done
# netizen imports wasi:sockets on purpose: the upload-rejection tests need a component the
# host must refuse. It targets wasm32-wasip2 explicitly.
if want netizen && [ -d examples/netizen ]; then
  echo "==> building examples/netizen (wasm32-wasip2)"
  ( cd examples/netizen && cargo component build --release --target wasm32-wasip2 )
fi
echo "built Rust example verbs -> examples/*/target/wasm32-wasip1/release/*.wasm"

# SDK-authored examples (restact-sdk, ADR-0036) build with PLAIN cargo: the SDK
# carries the wit-bindgen export, and the wasm32-wasip2 target componentizes the
# cdylib — no cargo-component needed. Output is under wasm32-wasip2/release/.
for ex in word-count-sdk summarize-sdk clock-probe-sdk obj-probe-wscope-sdk obj-probe-sdk bytes-sdk http-sdk; do
  if want "$ex" && [ -d "examples/$ex" ]; then
    echo "==> building examples/$ex (restact-sdk, wasm32-wasip2)"
    ( cd "examples/$ex" && cargo build --release --target wasm32-wasip2 )
  fi
done
echo "built restact-sdk example verbs -> examples/*-sdk/target/wasm32-wasip2/release/*.wasm"
