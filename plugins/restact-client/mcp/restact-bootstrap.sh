#!/usr/bin/env bash
# restact-bootstrap.sh — the restact-client plugin's MCP `command` (see
# ../.mcp.json). Resolves a `restact` binary and execs it with the arguments
# it was given (`mcp`, so the bridge runs as `restact mcp`):
#
#   1. RESTACT_MCP_BOOTSTRAP_BIN env override, if set — exec it directly (used
#      by scripts/plugins-e2e.sh and dev checkouts that already have a build).
#   2. Otherwise read the pinned release (mcp/restact-pins.env, sibling of
#      this script): detect the platform's Rust target triple, download
#      `restact-<tag>-<target>.tar.gz` from the matching GitHub Release,
#      verify it against the pinned sha256, unpack, exec. A cache hit skips
#      the download entirely. The repo is private, so the download is
#      authenticated: `gh release download` when `gh` is on PATH (and works),
#      else the GitHub API asset endpoint with $GITHUB_TOKEN / $GH_TOKEN, else (no
#      credential at all) straight to step 3.
#   3. Any failure above (no release yet, unsupported platform, download or
#      sha mismatch) falls back to `cargo install --git` (HEAD, or the pinned
#      tag if one exists) into the same cache dir.
#
# stdout is the MCP stdio JSON-RPC channel — every diagnostic in this script
# goes to stderr, and the script always ends by `exec`ing the resolved binary
# (never runs it as a child with output left to interleave with our own).
set -euo pipefail

# The arguments the plugin passes (`mcp`), handed to the resolved binary.
ARGS=("$@")

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="stackumi/restactd"
CACHE_ROOT="${XDG_CACHE_HOME:-$HOME/.cache}/restact/restact"

log() { printf 'restact-bootstrap: %s\n' "$*" >&2; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# sha_var_name <target-triple> — the same deterministic mapping used by
# update-restact-pins.sh / restact-pins.env's own contract comment: uppercase,
# `-` -> `_` (e.g. `x86_64-unknown-linux-gnu` -> `SHA256_X86_64_UNKNOWN_LINUX_GNU`).
sha_var_name() {
  printf 'SHA256_%s' "$(printf '%s' "$1" | tr 'a-z-' 'A-Z_')"
}

# detect_target -> one of the three pinned Rust target triples on stdout, or a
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
        arm64) printf 'aarch64-apple-darwin' ;;
        x86_64)
          # A shell translated by Rosetta on Apple silicon reports x86_64;
          # the machine can run the arm64 prebuilt. Any sysctl failure or
          # other answer means a real Intel Mac.
          if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = "1" ]; then
            printf 'aarch64-apple-darwin'
          else
            return 1
          fi
          ;;
        *) return 1 ;;
      esac
      ;;
    *) return 1 ;;
  esac
}

# cargo_fallback <reason> — logs why, then builds+execs restact via
# `cargo install --git`, pinned to RESTACT_MCP_RELEASE_TAG when non-empty (else
# plain HEAD of the default branch). Never returns; exits nonzero if cargo
# itself is unavailable or the install fails.
cargo_fallback() {
  local reason="$1"
  log "$reason"
  if ! command -v cargo >/dev/null 2>&1; then
    log "cargo not found — install Rust (https://rustup.rs), or pre-build restact and set RESTACT_MCP_BOOTSTRAP_BIN to the binary"
    exit 1
  fi

  local root="$CACHE_ROOT/cargo-install"
  local bin="$root/bin/restact"
  if [ -x "$bin" ]; then
    log "reusing previously cargo-installed binary at $bin"
    exec "$bin" ${ARGS[@]+"${ARGS[@]}"}
  fi

  mkdir -p "$root"
  # The repo is private: let cargo shell out to git so the user's credential
  # helper (gh auth setup-git, keychain, ...) can authenticate the fetch.
  export CARGO_NET_GIT_FETCH_WITH_CLI=true
  local args=(install --git "https://github.com/$REPO" --root "$root")
  if [ -n "${RESTACT_MCP_RELEASE_TAG:-}" ]; then
    args+=(--tag "$RESTACT_MCP_RELEASE_TAG")
    log "cargo install --git (tag $RESTACT_MCP_RELEASE_TAG) — a first build compiles restact and its dependencies from source and can take several minutes; build ahead of time and set RESTACT_MCP_BOOTSTRAP_BIN to skip it"
  else
    log "cargo install --git (HEAD, no release tag yet) — a first build compiles restact and its dependencies from source and can take several minutes; build ahead of time and set RESTACT_MCP_BOOTSTRAP_BIN to skip it"
  fi
  args+=(restact)

  if ! cargo "${args[@]}" >&2; then
    log "cargo install failed"
    exit 1
  fi
  if [ ! -x "$bin" ]; then
    log "cargo install reported success but $bin is missing"
    exit 1
  fi
  exec "$bin" ${ARGS[@]+"${ARGS[@]}"}
}

# --- 1. RESTACT_MCP_BOOTSTRAP_BIN short-circuit ---------------------------------
if [ -n "${RESTACT_MCP_BOOTSTRAP_BIN:-}" ]; then
  if [ ! -x "$RESTACT_MCP_BOOTSTRAP_BIN" ]; then
    log "RESTACT_MCP_BOOTSTRAP_BIN=$RESTACT_MCP_BOOTSTRAP_BIN is not an executable file"
    log "hint: the override must be an absolute path to a built restact binary"
    log "hint: ('cargo build -p restact' in the restact checkout, then export"
    log "hint: RESTACT_MCP_BOOTSTRAP_BIN=<checkout>/target/debug/restact), or unset"
    log "hint: it to use the pinned-release download / cargo fallback instead."
    exit 1
  fi
  log "RESTACT_MCP_BOOTSTRAP_BIN override -> $RESTACT_MCP_BOOTSTRAP_BIN"
  exec "$RESTACT_MCP_BOOTSTRAP_BIN" ${ARGS[@]+"${ARGS[@]}"}
fi

# --- 2. pinned release download ------------------------------------------------
PINS_FILE="$SCRIPT_DIR/restact-pins.env"
if [ ! -f "$PINS_FILE" ]; then
  log "missing pins file at $PINS_FILE"
  exit 1
fi
# shellcheck source=SCRIPTDIR/restact-pins.env disable=SC1091
. "$PINS_FILE"

if [ -z "${RESTACT_MCP_RELEASE_TAG:-}" ]; then
  cargo_fallback "no restact release published yet (RESTACT_MCP_RELEASE_TAG is empty)"
fi

TARGET="$(detect_target)" || cargo_fallback "unsupported platform ($(uname -s) $(uname -m)) — no prebuilt restact release for it"

SHA_VAR="$(sha_var_name "$TARGET")"
EXPECTED_SHA="${!SHA_VAR:-}"
if [ -z "$EXPECTED_SHA" ]; then
  cargo_fallback "no pinned sha256 for target $TARGET in restact-pins.env"
fi

TAG_DIR="$CACHE_ROOT/$RESTACT_MCP_RELEASE_TAG"
ASSET="restact-$RESTACT_MCP_RELEASE_TAG-$TARGET.tar.gz"
BIN="$TAG_DIR/restact-$RESTACT_MCP_RELEASE_TAG-$TARGET/bin/restact"

if [ -x "$BIN" ]; then
  log "cache hit -> $BIN"
  exec "$BIN" ${ARGS[@]+"${ARGS[@]}"}
fi

mkdir -p "$TAG_DIR"
TARBALL="$TAG_DIR/$ASSET"

# asset_id_of <asset-name> — read a release JSON on stdin, print the named
# asset's numeric id (jq, else python3). Empty output = not found / no parser.
asset_id_of() {
  if command -v jq >/dev/null 2>&1; then
    jq -r --arg n "$1" '.assets[]? | select(.name == $n) | .id' | head -n1
  elif command -v python3 >/dev/null 2>&1; then
    ASSET="$1" python3 -c 'import json,os,sys
for a in json.load(sys.stdin).get("assets", []):
    if a.get("name") == os.environ["ASSET"]:
        print(a["id"]); break'
  fi
}

# download_asset <tag> <asset> <dest> — fetch a release asset from the PRIVATE
# repo. Returns nonzero on any failure (caller falls back to cargo). Never
# prints a token; all output goes to stderr.
download_asset() {
  local tag="$1" asset="$2" dest="$3" tmp token asset_id
  if command -v gh >/dev/null 2>&1; then
    tmp="$(mktemp -d "${TMPDIR:-/tmp}/restact-bootstrap.XXXXXX")"
    log "downloading $asset via gh release download ($REPO $tag)"
    if gh release download "$tag" --repo "$REPO" --pattern "$asset" --dir "$tmp" >&2 \
      && [ -f "$tmp/$asset" ] && mv "$tmp/$asset" "$dest"; then
      rm -rf "$tmp"
      return 0
    fi
    rm -rf "$tmp"
    log "gh release download failed"
  fi
  token="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
  if [ -z "$token" ]; then
    log "no gh CLI and no GITHUB_TOKEN/GH_TOKEN — cannot download from the private repo $REPO"
    return 1
  fi
  log "downloading $asset via the GitHub API ($REPO $tag)"
  asset_id="$(curl -fsSL -H "Authorization: Bearer $token" -H 'Accept: application/vnd.github+json' \
    "https://api.github.com/repos/$REPO/releases/tags/$tag" | asset_id_of "$asset")" || return 1
  [ -n "$asset_id" ] || return 1
  curl -fsSL -H "Authorization: Bearer $token" -H 'Accept: application/octet-stream' \
    "https://api.github.com/repos/$REPO/releases/assets/$asset_id" -o "$dest"
}

if ! download_asset "$RESTACT_MCP_RELEASE_TAG" "$ASSET" "$TARBALL"; then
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
exec "$BIN" ${ARGS[@]+"${ARGS[@]}"}
