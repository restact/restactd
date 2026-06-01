#!/usr/bin/env bash
# Build the Rust example verbs (WASI 0.2 components) with cargo-component.
# Output: examples/<name>/target/wasm32-wasip1/release/<name>.wasm (the host's
# bootstrap_docs / bootstrap_demo read these paths). The AssemblyScript examples
# are built separately by build-as-examples.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

for ex in render-html render-pdf obj-probe word-count summarize; do
  if [ -d "examples/$ex" ]; then
    echo "==> building examples/$ex"
    ( cd "examples/$ex" && cargo component build --release )
  fi
done
echo "built Rust example verbs -> examples/*/target/wasm32-wasip1/release/*.wasm"
