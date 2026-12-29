#!/usr/bin/env bash
# Guard: cli/src/civil.rs is a byte-identical copy of host/src/civil.rs. The two crates are published
# separately and share no library, so each carries the file.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
if out="$(diff host/src/civil.rs cli/src/civil.rs 2>&1)"; then echo "check-civil-copy: ok"; exit 0; fi
printf '%s\n' "$out" >&2
echo "check-civil-copy: host/src/civil.rs and cli/src/civil.rs differ; make the same edit in both" >&2
exit 1
