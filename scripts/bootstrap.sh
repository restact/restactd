#!/usr/bin/env bash
# Bootstrap the REST/ACT development toolchain.
#
# Idempotent: safe to re-run. Installs the Rust toolchain + wasm targets,
# the WebAssembly component tooling, and the RFC authoring tooling.
set -euo pipefail

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# ---------------------------------------------------------------------------
# Rust toolchain (pinned by rust-toolchain.toml: stable + wasm32-wasip2)
# ---------------------------------------------------------------------------
say "Rust toolchain"
if ! command -v rustup >/dev/null 2>&1; then
  echo "rustup not found — install from https://rustup.rs and re-run." >&2
  exit 1
fi
rustup show active-toolchain >/dev/null 2>&1 || rustup default stable
rustup target add wasm32-wasip2

# This machine has a known-broken `~/.cargo/bin/rustup` symlink that breaks the
# bare `cargo`/`rustc` shims. Resolve the real toolchain bin dir and expose it.
TOOLCHAIN_BIN="$(dirname "$(rustup which cargo)")"
say "Toolchain bin: $TOOLCHAIN_BIN"
echo "    Add to your shell:  export PATH=\"$TOOLCHAIN_BIN:\$PATH\""
export PATH="$TOOLCHAIN_BIN:$PATH"

cargo --version
rustc --version

# ---------------------------------------------------------------------------
# WebAssembly component tooling
#   - wasm-tools      : validate / inspect / compose components
#   - cargo-component : build Rust -> WASI 0.2 components
#   - wac             : declarative component composition
#   - wkg             : fetch/publish WIT packages & components to OCI registries
# Prefer prebuilt binaries (cargo-binstall) to avoid long source builds.
# ---------------------------------------------------------------------------
say "WASM component tooling"
if ! command -v cargo-binstall >/dev/null 2>&1; then
  echo "    (tip: install cargo-binstall for fast prebuilt installs)"
fi
install_tool() {
  local bin="$1"
  if command -v "$bin" >/dev/null 2>&1; then echo "    $bin: present"; return; fi
  if command -v cargo-binstall >/dev/null 2>&1; then
    cargo binstall -y "$bin"
  else
    cargo install "$bin"
  fi
}
install_tool wasm-tools
install_tool cargo-component
install_tool wac-cli   # provides the `wac` binary
install_tool wkg

# ---------------------------------------------------------------------------
# RFC authoring tooling (kramdown-rfc -> xml2rfc; idnits for linting)
# ---------------------------------------------------------------------------
say "RFC authoring tooling"
command -v gem >/dev/null 2>&1 && gem install --user-install kramdown-rfc || echo "    (ruby/gem missing — skipping kramdown-rfc)"
command -v pip3 >/dev/null 2>&1 && pip3 install --user xml2rfc || echo "    (pip3 missing — skipping xml2rfc)"

say "Done. Verify: cargo --version && wasm-tools --version && kramdown-rfc --version"
