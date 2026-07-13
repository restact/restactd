#!/usr/bin/env bash
# verbsmith-bootstrap.sh — the restact-client plugin's MCP `command` (see
# ../.mcp.json). Resolves a `verbsmith` binary and execs it as the MCP server:
#
#   1. VERBSMITH_BOOTSTRAP_BIN env override, if set — exec it directly (used
#      by scripts/plugins-e2e.sh and dev checkouts that already have a build).
#   2. Otherwise read the pinned release (mcp/verbsmith-pins.env, sibling of
#      this script): detect the platform's Rust target triple, download
#      `verbsmith-<tag>-<target>.tar.gz` from the matching GitHub Release,
#      verify it against the pinned sha256, unpack, exec. A cache hit skips
#      the download entirely.
#   3. Any failure above (no release yet, unsupported platform, download or
#      sha mismatch) falls back to `cargo install --git` (HEAD, or the pinned
#      tag if one exists) into the same cache dir.
#
# stdout is the MCP stdio JSON-RPC channel — every diagnostic in this script
# goes to stderr, and the script always ends by `exec`ing the resolved binary
# (never runs it as a child with output left to interleave with our own).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="cognitivegears/restact"
CACHE_ROOT="${XDG_CACHE_HOME:-$HOME/.cache}/restact/verbsmith"

log() { printf 'verbsmith-bootstrap: %s\n' "$*" >&2; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# sha_var_name <target-triple> — the same deterministic mapping used by
# update-mcp-pins.sh / verbsmith-pins.env's own contract comment: uppercase,
# `-` -> `_` (e.g. `x86_64-unknown-linux-gnu` -> `SHA256_X86_64_UNKNOWN_LINUX_GNU`).
sha_var_name() {
  printf 'SHA256_%s' "$(printf '%s' "$1" | tr 'a-z-' 'A-Z_')"
}

# detect_target -> one of the four pinned Rust target triples on stdout, or a
# nonzero exit on an unrecognized OS/arch (caller falls back to cargo).
detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux)
      case "$arch" in
        x86_64) printf 'x86_64-unknown-linux-gnu' ;;
        aarch64) printf 'aarch64-unknown-linux-gnu' ;;
        *) return 1 ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        x86_64) printf 'x86_64-apple-darwin' ;;
        arm64) printf 'aarch64-apple-darwin' ;;
        *) return 1 ;;
      esac
      ;;
    *) return 1 ;;
  esac
}

# cargo_fallback <reason> — logs why, then builds+execs verbsmith via
# `cargo install --git`, pinned to VERBSMITH_RELEASE_TAG when non-empty (else
# plain HEAD of the default branch). Never returns; exits nonzero if cargo
# itself is unavailable or the install fails.
cargo_fallback() {
  local reason="$1"
  log "$reason"
  if ! command -v cargo >/dev/null 2>&1; then
    log "cargo not found — install Rust (https://rustup.rs) to build verbsmith, or wait for a released binary and retry"
    exit 1
  fi

  local root="$CACHE_ROOT/cargo-install"
  local bin="$root/bin/verbsmith"
  if [ -x "$bin" ]; then
    log "reusing previously cargo-installed binary at $bin"
    exec "$bin"
  fi

  mkdir -p "$root"
  local args=(install --git "https://github.com/$REPO" --root "$root")
  if [ -n "${VERBSMITH_RELEASE_TAG:-}" ]; then
    args+=(--tag "$VERBSMITH_RELEASE_TAG")
    log "cargo install --git (tag $VERBSMITH_RELEASE_TAG) — this can take ~30s on a cold build"
  else
    log "cargo install --git (HEAD, no release tag yet) — this can take ~30s on a cold build"
  fi
  args+=(verbsmith)

  if ! cargo "${args[@]}" >&2; then
    log "cargo install failed"
    exit 1
  fi
  if [ ! -x "$bin" ]; then
    log "cargo install reported success but $bin is missing"
    exit 1
  fi
  exec "$bin"
}

# --- 1. VERBSMITH_BOOTSTRAP_BIN short-circuit ---------------------------------
if [ -n "${VERBSMITH_BOOTSTRAP_BIN:-}" ]; then
  if [ ! -x "$VERBSMITH_BOOTSTRAP_BIN" ]; then
    log "VERBSMITH_BOOTSTRAP_BIN=$VERBSMITH_BOOTSTRAP_BIN is not an executable file"
    log "hint: the override must be an absolute path to a built verbsmith binary"
    log "hint: ('cargo build -p verbsmith' in the restact checkout, then export"
    log "hint: VERBSMITH_BOOTSTRAP_BIN=<checkout>/target/debug/verbsmith), or unset"
    log "hint: it to use the pinned-release download / cargo fallback instead."
    exit 1
  fi
  log "VERBSMITH_BOOTSTRAP_BIN override -> $VERBSMITH_BOOTSTRAP_BIN"
  exec "$VERBSMITH_BOOTSTRAP_BIN"
fi

# --- 2. pinned release download ------------------------------------------------
PINS_FILE="$SCRIPT_DIR/verbsmith-pins.env"
if [ ! -f "$PINS_FILE" ]; then
  log "missing pins file at $PINS_FILE"
  exit 1
fi
# shellcheck source=SCRIPTDIR/verbsmith-pins.env disable=SC1091
. "$PINS_FILE"

if [ -z "${VERBSMITH_RELEASE_TAG:-}" ]; then
  cargo_fallback "no verbsmith release published yet (VERBSMITH_RELEASE_TAG is empty)"
fi

TARGET="$(detect_target)" || cargo_fallback "unsupported platform ($(uname -s) $(uname -m)) — no prebuilt verbsmith release for it"

SHA_VAR="$(sha_var_name "$TARGET")"
EXPECTED_SHA="${!SHA_VAR:-}"
if [ -z "$EXPECTED_SHA" ]; then
  cargo_fallback "no pinned sha256 for target $TARGET in verbsmith-pins.env"
fi

TAG_DIR="$CACHE_ROOT/$VERBSMITH_RELEASE_TAG"
ASSET="verbsmith-$VERBSMITH_RELEASE_TAG-$TARGET.tar.gz"
BIN="$TAG_DIR/verbsmith-$VERBSMITH_RELEASE_TAG-$TARGET/verbsmith"

if [ -x "$BIN" ]; then
  log "cache hit -> $BIN"
  exec "$BIN"
fi

mkdir -p "$TAG_DIR"
TARBALL="$TAG_DIR/$ASSET"
URL="https://github.com/$REPO/releases/download/$VERBSMITH_RELEASE_TAG/$ASSET"

log "downloading $URL"
if ! curl -fsSL "$URL" -o "$TARBALL"; then
  rm -f "$TARBALL"
  cargo_fallback "download of $ASSET failed"
fi

ACTUAL_SHA="$(sha256_of "$TARBALL")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  rm -f "$TARBALL"
  cargo_fallback "sha256 mismatch for $ASSET (expected $EXPECTED_SHA, got $ACTUAL_SHA) — refusing to run an unverified binary"
fi
log "sha256 verified ($ACTUAL_SHA)"

if ! tar -xzf "$TARBALL" -C "$TAG_DIR"; then
  rm -f "$TARBALL"
  cargo_fallback "extraction of $ASSET failed (sha256-verified tarball, but tar rejected its contents)"
fi
chmod +x "$BIN" 2>/dev/null || true

if [ ! -x "$BIN" ]; then
  cargo_fallback "unpacked $ASSET but $BIN is missing or not executable"
fi

log "unpacked -> $BIN"
exec "$BIN"
