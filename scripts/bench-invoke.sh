#!/usr/bin/env bash
# Informational micro-benchmark of the invocation hot path — NOT a pass/fail test.
#
# Measures end-to-end throughput of a POST action invocation with ApacheBench,
# which keeps connections alive so the number reflects server-side cost
# (verb resolution + cached-InstancePre instantiation + run + budget debit)
# rather than per-request client fork overhead. Requires `ab`.
#
# Usage:  ./scripts/bench-invoke.sh [requests] [concurrency]   (defaults 5000 8)
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v ab >/dev/null 2>&1 || { echo "this benchmark needs ApacheBench (ab)"; exit 2; }

N="${1:-5000}"
C="${2:-8}"
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm

echo "building host + demo guest (release host)…"
cargo build --release -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }

. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
test_host_preflight
./target/release/restact-host >/dev/null 2>&1 &
HOST=$!
trap 'kill $HOST 2>/dev/null' EXIT
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done

B=localhost:$RESTACT_TEST_PORT
curl -gs -o /dev/null -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=bench:run"
BODY="${TMPDIR:-/tmp}/restact-bench-body.txt"
printf 'echo benchmark' > "$BODY"

echo "ab: $N requests, concurrency $C, POST /v1/bench:run (cached InstancePre)"
ab -k -n "$N" -c "$C" -p "$BODY" -T application/octet-stream "http://$B/v1/bench:run" 2>/dev/null \
  | grep -E 'Complete requests|Failed requests|Requests per second|Time per request'
