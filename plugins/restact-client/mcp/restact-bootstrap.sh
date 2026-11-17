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
#      the download entirely. The download tries, in order: an
#      unauthenticated `curl` of the public release URL
#      (${RESTACT_MCP_RELEASE_BASE_URL:-https://github.com/<repo>/releases/download}
#      /<tag>/<asset>), then `gh release download` when `gh` is on PATH, then
#      the GitHub API asset endpoint with $GITHUB_TOKEN / $GH_TOKEN, then
#      step 3. gh and the token only help when the release is not publicly
#      reachable (a network that blocks unauthenticated github.com downloads,
#      or a copy that edits REPO to a private repository).
#      RESTACT_MCP_RELEASE_BASE_URL overrides the base (curl accepts file://,
#      which is how scripts/plugins-e2e.sh serves a local fixture); the pinned
#      sha256 gates whatever any path fetched, so the override cannot run an
#      unverified binary.
#      A sha256 mismatch is a hard failure: the download or the pin is wrong,
#      and building from source instead would hide that.
#   3. Any other failure above (no release yet, unsupported platform, failed
#      download) falls back to `cargo install --locked --git`, so the build
#      uses the committed Cargo.lock: at the pinned commit
#      (RESTACT_MCP_RELEASE_REV), else the pinned tag, else HEAD. Each is
#      cached under its own cargo-install/<rev|tag|head> dir, so a build of an
#      older pin is never run once the pins move. A HEAD build is never run
#      silently: every launch, reuse included, says on stderr that it is
#      unpinned, which commit it was built from and when, and how to rebuild.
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

# head_stamp <root> — records the commit and date a HEAD build was made.
head_stamp() { printf '%s/.restact-head-build' "$1"; }

# built_commit <root> — the commit cargo built, from its install metadata (`...#<sha>`):
# what was compiled, where a git ls-remote before the build could name a later push.
built_commit() {
  local f sha
  for f in "$1/.crates2.json" "$1/.crates.toml"; do
    [ -f "$f" ] || continue
    sha="$(grep -oE 'git\+[^" ]*#[0-9a-f]{40}' "$f" | head -n 1 | sed 's/.*#//')"
    [ -z "$sha" ] || { printf '%s' "$sha"; return 0; }
  done
  return 1
}

# warn_unpinned_head <root> — the launch-time notice for a HEAD build. A missing or empty
# stamp falls back to cargo's metadata and the binary's mtime, so a reuse still says what runs.
warn_unpinned_head() {
  local root="$1" sha="" built="" stamp
  stamp="$(head_stamp "$root")"
  if [ -s "$stamp" ]; then read -r sha built <"$stamp" || true; fi
  { [ -n "$sha" ] && [ "$sha" != unknown ]; } || sha="$(built_commit "$root" || true)"
  [ -n "$built" ] || built="$(date -u -r "$root/bin/restact" +%Y-%m-%d 2>/dev/null || true)"
  log "running an unpinned HEAD build of restact: commit ${sha:-unknown}, built ${built:-unknown}; no release is pinned yet, so this is whatever HEAD was at build time"
  log "to rebuild from the current HEAD, delete $root (the cargo-install/head directory) and relaunch"
}

# cargo_fallback <reason> — logs why, then builds+execs restact via
# `cargo install --locked --git`, pinned to RESTACT_MCP_RELEASE_REV when set,
# else RESTACT_MCP_RELEASE_TAG, else plain HEAD of the default branch. Never
# returns; exits nonzero if cargo itself is unavailable or the install fails.
cargo_fallback() {
  local reason="$1"
  log "$reason"
  if ! command -v cargo >/dev/null 2>&1; then
    log "cargo not found — install Rust (https://rustup.rs), or pre-build restact and set RESTACT_MCP_BOOTSTRAP_BIN to the binary"
    exit 1
  fi

  local rev="${RESTACT_MCP_RELEASE_REV:-}" tag="${RESTACT_MCP_RELEASE_TAG:-}" key pin
  local args=(install --locked --git "https://github.com/$REPO")
  if [ -n "$rev" ]; then
    if ! [[ "$rev" =~ ^[0-9a-f]{40}$ ]]; then
      log "RESTACT_MCP_RELEASE_REV in restact-pins.env is not a 40-character commit id: $rev"
      exit 1
    fi
    key="$rev" pin="commit $rev"
    args+=(--rev "$rev")
  elif [ -n "$tag" ]; then
    key="$tag" pin="tag $tag"
    args+=(--tag "$tag")
  else
    key="head" pin="HEAD, no release pinned yet"
  fi

  local root="$CACHE_ROOT/cargo-install/$key"
  local bin="$root/bin/restact"
  if [ -x "$bin" ]; then
    log "reusing previously cargo-installed binary at $bin"
    [ "$key" != head ] || warn_unpinned_head "$root"
    exec "$bin" ${ARGS[@]+"${ARGS[@]}"}
  fi

  mkdir -p "$root"
  # Let cargo shell out to git so a git credential helper (gh auth setup-git,
  # keychain, ...) can authenticate a fork or private mirror.
  export CARGO_NET_GIT_FETCH_WITH_CLI=true
  args+=(--root "$root" restact)
  log "cargo install --locked --git ($pin) — a first build compiles restact and its dependencies from source and can take several minutes; build ahead of time and set RESTACT_MCP_BOOTSTRAP_BIN to skip it"

  if ! cargo "${args[@]}" >&2; then
    log "cargo install failed"
    exit 1
  fi
  if [ ! -x "$bin" ]; then
    log "cargo install reported success but $bin is missing"
    exit 1
  fi
  if [ "$key" = head ]; then
    # A stamp that cannot be written only costs the date; the notice falls back to cargo's metadata.
    if ! { printf '%s %s\n' "$(built_commit "$root" || echo unknown)" "$(date -u +%Y-%m-%d)" >"$(head_stamp "$root").tmp" \
      && mv -f "$(head_stamp "$root").tmp" "$(head_stamp "$root")"; }; then
      log "could not record the HEAD build stamp under $root"
    fi
    warn_unpinned_head "$root"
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
# Sweep work dirs a killed run left behind (older than an hour; a fresh one may
# belong to a concurrent launch).
find "$TAG_DIR" -maxdepth 1 -name 'restact-bootstrap.*' -mmin +60 -exec rm -rf {} + 2>/dev/null || true
# Everything below happens in a private work dir INSIDE $TAG_DIR (same
# filesystem, so the final move is an atomic rename): the download, the sha256
# check and the extraction all act on that private copy, and only a fully
# extracted, verified tree is renamed into the cache. Removed on every path
# (an `exec` skips traps, so each exit path below calls `fail` or `rm` itself).
WORK="$(mktemp -d "$TAG_DIR/restact-bootstrap.XXXXXX")" || cargo_fallback "cannot create a work dir under $TAG_DIR"
TARBALL="$WORK/$ASSET"

# fail <reason> — drop the work dir, then take the cargo fallback.
fail() {
  rm -rf "$WORK"
  cargo_fallback "$1"
}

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

# download_asset <tag> <asset> <dest> — fetch a release asset: an
# unauthenticated curl of the public release URL, else gh, else the API asset
# endpoint with a token. Each path writes a temp file and moves it into place,
# so a failed or partial download leaves nothing at <dest>. Returns nonzero on
# any failure (caller falls back to cargo). The caller's sha256 check gates
# every path. Never prints a token; all output goes to stderr.
download_asset() {
  local tag="$1" asset="$2" dest="$3" tmp token asset_id url shown
  local -a copts=(--connect-timeout 10)
  tmp="$(mktemp -d "$WORK/dl.XXXXXX")" || return 1
  url="${RESTACT_MCP_RELEASE_BASE_URL:-https://github.com/$REPO/releases/download}/$tag/$asset"
  # Redirects may only go to https (a file:// base is the test fixture's).
  case "$url" in file://*) ;; *) copts+=(--proto-redir "=https") ;; esac
  shown="$(printf '%s' "$url" | sed 's#//[^/@]*@#//#')"   # never log user:pass@
  log "downloading $asset from $shown"
  if curl -fsSL "${copts[@]}" "$url" -o "$tmp/$asset" >&2 && [ -s "$tmp/$asset" ] && mv "$tmp/$asset" "$dest"; then
    rm -rf "$tmp"
    return 0
  fi
  rm -f "$tmp/$asset"
  log "unauthenticated download failed"
  if command -v gh >/dev/null 2>&1; then
    log "downloading $asset via gh release download ($REPO $tag)"
    if gh release download "$tag" --repo "$REPO" --pattern "$asset" --dir "$tmp" >&2 \
      && [ -f "$tmp/$asset" ] && mv "$tmp/$asset" "$dest"; then
      rm -rf "$tmp"
      return 0
    fi
    log "gh release download failed"
  fi
  token="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
  if [ -z "$token" ]; then
    rm -rf "$tmp"
    log "no GITHUB_TOKEN/GH_TOKEN set — no authenticated fallback left for $REPO"
    return 1
  fi
  log "downloading $asset via the GitHub API ($REPO $tag)"
  asset_id="$(curl -fsSL -H "Authorization: Bearer $token" -H 'Accept: application/vnd.github+json' \
    "https://api.github.com/repos/$REPO/releases/tags/$tag" | asset_id_of "$asset")" || { rm -rf "$tmp"; return 1; }
  [ -n "$asset_id" ] || { rm -rf "$tmp"; return 1; }
  if curl -fsSL -H "Authorization: Bearer $token" -H 'Accept: application/octet-stream' \
    "https://api.github.com/repos/$REPO/releases/assets/$asset_id" -o "$tmp/$asset" \
    && mv "$tmp/$asset" "$dest"; then
    rm -rf "$tmp"
    return 0
  fi
  rm -rf "$tmp"
  return 1
}

if ! download_asset "$RESTACT_MCP_RELEASE_TAG" "$ASSET" "$TARBALL"; then
  fail "download of $ASSET failed"
fi

ACTUAL_SHA="$(sha256_of "$TARBALL")" || fail "cannot compute the sha256 of $ASSET"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  rm -rf "$WORK"
  log "sha256 mismatch for $ASSET (expected $EXPECTED_SHA, got $ACTUAL_SHA) — refusing to run an unverified binary"
  log "the download or the pin in restact-pins.env is wrong; this is not retried as a source build"
  log "hint: report it at https://github.com/$REPO/issues; meanwhile build restact yourself and set RESTACT_MCP_BOOTSTRAP_BIN to it"
  exit 1
fi
log "sha256 verified ($ACTUAL_SHA)"

UNPACKED_NAME="restact-$RESTACT_MCP_RELEASE_TAG-$TARGET"
mkdir -p "$WORK/stage" || fail "cannot create a staging dir under $WORK"
if ! tar -xzf "$TARBALL" -C "$WORK/stage"; then
  fail "extraction of $ASSET failed (sha256-verified tarball, but tar rejected its contents)"
fi
chmod +x "$WORK/stage/$UNPACKED_NAME/bin/restact" 2>/dev/null || true
if [ ! -x "$WORK/stage/$UNPACKED_NAME/bin/restact" ]; then
  fail "unpacked $ASSET but $UNPACKED_NAME/bin/restact is missing or not executable"
fi

# Rename the verified tree into place. The slot is never deleted: if the
# rename fails and no runnable binary is there (a partial extract left by an
# older run), that leftover is moved aside into our own work dir with an atomic
# rename and the move is retried once. A concurrent bootstrap that placed a
# runnable tree first wins, and ours is dropped with the work dir.
if ! mv "$WORK/stage/$UNPACKED_NAME" "$TAG_DIR/" 2>/dev/null && [ ! -x "$BIN" ]; then
  mv "${BIN%/bin/restact}" "$WORK/stale" 2>/dev/null || true
  mv "$WORK/stage/$UNPACKED_NAME" "$TAG_DIR/" 2>/dev/null || true
fi
rm -rf "$WORK" 2>/dev/null || true
if [ ! -x "$BIN" ]; then
  cargo_fallback "could not place $UNPACKED_NAME under $TAG_DIR"
fi

log "unpacked -> $BIN"
exec "$BIN" ${ARGS[@]+"${ARGS[@]}"}
