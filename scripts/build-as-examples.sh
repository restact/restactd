#!/usr/bin/env bash
# Compile the AssemblyScript example verbs to core wasm modules.
#
# These are the SAME .ts files the playground compiles in your browser; this
# script exists only so the host can PRE-DEPLOY hello:greet and
# counters/{id}:increment on boot (bootstrap_examples), so discovery and the
# demos page aren't empty on first load. A fresh checkout that skips this just
# starts without the examples pre-deployed — the playground still works.
#
# Requires Node (for the AssemblyScript compiler, fetched via npx).
set -euo pipefail

ASC_VERSION="0.27.36"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/site/examples"
OUT="$ROOT/examples/as-build"
# -O3: optimize; --runtime stub: tiny bump allocator, no GC (one-shot verbs);
# --use abort=: drop the `env.abort` import so the only imports are `restact`.
FLAGS=(-O3 --runtime stub --use "abort=")

mkdir -p "$OUT"
for name in hello counter; do
  echo "compiling $name.ts -> examples/as-build/$name.wasm"
  npx -y -p "assemblyscript@$ASC_VERSION" asc "$SRC/$name.ts" -o "$OUT/$name.wasm" "${FLAGS[@]}"
done
echo "done. (set RESTACT_AS_EXAMPLES_DIR=examples/as-build to bootstrap them)"
