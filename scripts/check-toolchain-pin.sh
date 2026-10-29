#!/usr/bin/env bash
# Guard: the Rust toolchain pin has ONE source of truth (mise.toml's `rust` version) and two
# mirrors that must agree with it — rust-toolchain.toml's `channel` (for rustup-only callers
# and CI) and Cargo.toml's workspace `rust-version` (the pinned version's major.minor).
# The Dockerfile's builder stage (`FROM rust:<X.Y.Z>-... AS builder`) must carry exactly the
# same version; a floating tag such as `rust:1-bookworm` is drift too.
# The cargo-component version the Dockerfile installs (`cargo install cargo-component --version X`)
# must equal every `tool: cargo-component@X` install in .github/workflows/ci.yml; a floating
# install there is drift too.
# Run via `make check-toolchain-pin`; CI's `static` job runs it. Exits non-zero on drift.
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
if [ "$fail" -eq 0 ] && [ -f Dockerfile ]; then
  # The builder stage's image tag, e.g. `FROM [--platform=...] rust:1.99.0-bookworm@sha256:... AS builder`.
  df_v="$(sed -nE 's/^FROM[[:space:]]+(--[^[:space:]]+[[:space:]]+)*rust:([^@[:space:]]+).*[[:space:]][Aa][Ss][[:space:]]+builder[[:space:]]*$/\2/p' Dockerfile | head -1)"
  if [ -z "$df_v" ]; then
    err "Dockerfile has no 'FROM rust:<version>-... AS builder' stage"
  elif [ "${df_v%%-*}" != "$mise_v" ]; then
    err "Dockerfile builder 'rust:$df_v' != mise.toml rust '$mise_v' (the tag must start with the exact pinned version)"
  else
    # Pair the builder's Debian release with every distroless runtime base (cc-debian<N>), so the
    # binary's glibc and libssl match the base it runs on. Only FROM and ARG lines count, in any case
    # and indentation (a comment never does): an ARG default naming cc-debian can feed `FROM ${...}`.
    # Skipped when there is no cc-debian runtime.
    rt_all="$(sed -nE '/^[[:space:]]*([Ff][Rr][Oo][Mm]|[Aa][Rr][Gg])[[:space:]]/s/.*cc-debian([0-9]+).*/\1/p' Dockerfile)"
    if [ -n "$rt_all" ]; then
      b_name="${df_v#*-}"; b_name="${b_name%%-*}"
      case "$b_name" in trixie) b_n=13;; bookworm) b_n=12;; bullseye) b_n=11;; *) b_n="";; esac
      if [ -z "$b_n" ]; then
        err "Dockerfile builder codename '$b_name' is unknown; cannot pair it with the cc-debian runtime"
      else
        for rt_n in $rt_all; do
          [ "$b_n" = "$rt_n" ] || err "Dockerfile builder '$b_name' (Debian $b_n) != runtime cc-debian$rt_n (the glibc must match)"
        done
      fi
    fi
  fi
fi
if [ "$fail" -eq 0 ] && [ -f Dockerfile ] && [ -f .github/workflows/ci.yml ]; then
  cc_df="$(sed -nE 's/^[[:space:]]*RUN[[:space:]].*cargo install[[:space:]].*cargo-component.*--version[[:space:]]+([^[:space:]]+).*/\1/p' Dockerfile | head -1)"
  [ -n "$cc_df" ] || err "Dockerfile has no 'cargo install cargo-component --version X' line"
  while IFS= read -r item; do
    cc_ci="${item#cargo-component}"; cc_ci="${cc_ci#@}"
    [ "$cc_ci" = "$cc_df" ] || err "cargo-component in ci.yml '${cc_ci:-floating}' != Dockerfile '$cc_df' (pin every install to the same version)"
  done < <(sed -nE 's/^[[:space:]]*tool:[[:space:]]*(.*)$/\1/p' .github/workflows/ci.yml | tr ',' '\n' | sed -E 's/#.*//; s/^[[:space:]]+//; s/[[:space:]]+$//' | grep -E '^cargo-component(@|$)' || true)
fi
if [ "$fail" -ne 0 ]; then
  echo "check-toolchain-pin: bump mise.toml, rust-toolchain.toml, Cargo.toml and the Dockerfile builder together." >&2
  exit 1
fi
echo "check-toolchain-pin: ok (Rust $mise_v; rust-version $rv)"
