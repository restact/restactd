#!/usr/bin/env bash
# Guard: host/wit/ is a byte-identical copy of wit/, in BOTH directions (an edited, missing or extra
# file fails). A published restactd cannot read ../wit, so wasmtime's bindgen! reads host/wit; this is
# a packaging copy, not a second source: wit/ stays the one canonical contract. To refresh after a wit/
# change a maintainer approved: rm -r host/wit && cp -r wit host/wit.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
if [ ! -d host/wit ]; then echo "check-host-wit: host/wit/ is missing (cp -r wit host/wit)" >&2; exit 1; fi
if out="$(diff -rq wit host/wit 2>&1)"; then echo "check-host-wit: ok"; exit 0; fi
printf '%s\n' "$out" >&2
echo "check-host-wit: host/wit drifted from wit/; re-copy it (rm -r host/wit && cp -r wit host/wit)" >&2
exit 1
