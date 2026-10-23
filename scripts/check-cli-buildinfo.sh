#!/usr/bin/env bash
# Guard: cli/build/buildinfo.rs is a byte-identical copy of host/build/buildinfo.rs (the
# --version grammar, commit capture and the dev/release rule live in one text, copied so each
# package ships its own build script). Design: oss-readiness cli.md 8, T6 (restact#486).
# Run via `make check-cli-buildinfo`. Exits non-zero on drift or when the copy is missing.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
host=host/build/buildinfo.rs
cli=cli/build/buildinfo.rs
[ -f "$host" ] || { echo "check-cli-buildinfo: $host is missing" >&2; exit 1; }
[ -f "$cli" ] || { echo "check-cli-buildinfo: $cli is missing (the restact CLI build script needs its copy of $host)" >&2; exit 1; }
if ! cmp -s "$host" "$cli"; then
  echo "check-cli-buildinfo: $cli differs from $host; edit the host copy and re-copy:" >&2
  echo "  cp $host $cli" >&2
  diff -u "$host" "$cli" | head -20 >&2 || true
  exit 1
fi
echo "check-cli-buildinfo: ok"
