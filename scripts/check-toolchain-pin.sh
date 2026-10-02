#!/usr/bin/env bash
# Guard: the Rust toolchain pin has ONE source of truth (mise.toml's `rust` version) and two
# mirrors that must agree with it — rust-toolchain.toml's `channel` (for rustup-only callers
# and CI) and Cargo.toml's workspace `rust-version` (the pinned version's major.minor).
# Run via `make check-toolchain-pin`; CI's lint-test job runs it. Exits non-zero on drift.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# mise.toml: rust = { version = "X.Y.Z", ... }   (or the short form rust = "X.Y.Z")
mise_v="$(sed -nE 's/^[[:space:]]*rust[[:space:]]*=[[:space:]]*\{[^}]*version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p; s/^[[:space:]]*rust[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' mise.toml | head -1)"
# rust-toolchain.toml: channel = "X.Y.Z"
chan="$(sed -nE 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' rust-toolchain.toml | head -1)"
# Cargo.toml: rust-version = "X.Y" under [workspace.package]
rv="$(sed -nE 's/^[[:space:]]*rust-version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' Cargo.toml | head -1)"

fail=0
err() { echo "check-toolchain-pin: $*" >&2; fail=1; }

[ -n "$mise_v" ] || err "no rust version found in mise.toml"
[ -n "$chan" ] || err "no channel found in rust-toolchain.toml"
[ -n "$rv" ] || err "no rust-version found in Cargo.toml"
if [ "$fail" -eq 0 ]; then
  case "$mise_v" in [0-9]*.[0-9]*.[0-9]*) ;; *) err "mise.toml rust version '$mise_v' is not an exact X.Y.Z";; esac
  [ "$chan" = "$mise_v" ] || err "rust-toolchain.toml channel '$chan' != mise.toml rust '$mise_v'"
  mm="${mise_v%.*}"
  [ "$rv" = "$mm" ] || err "Cargo.toml rust-version '$rv' != major.minor '$mm' of the pinned $mise_v"
fi
if [ "$fail" -ne 0 ]; then
  echo "check-toolchain-pin: bump mise.toml, rust-toolchain.toml and Cargo.toml together." >&2
  exit 1
fi
echo "check-toolchain-pin: ok (Rust $mise_v; rust-version $rv)"
