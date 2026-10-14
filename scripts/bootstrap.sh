#!/usr/bin/env bash
# Bootstrap the REST/ACT development toolchain.
#
# Idempotent: safe to re-run. Installs the Rust toolchain + wasm targets,
# the WebAssembly component tooling, and the RFC authoring tooling.
set -euo pipefail
# rustup resolves rust-toolchain.toml from the current directory: run from the repo root so
# the pinned toolchain is what gets installed, wherever this script is invoked from.
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# ---------------------------------------------------------------------------
# Rust toolchain (pinned by rust-toolchain.toml, mirroring mise.toml: exact version + wasm32-wasip2)
# ---------------------------------------------------------------------------
say "Rust toolchain"
if ! command -v rustup >/dev/null 2>&1; then
  echo "rustup not found — install from https://rustup.rs and re-run." >&2
  exit 1
fi
# No argument: installs exactly what rust-toolchain.toml names (components + targets too).
rustup toolchain install --profile minimal
rustup target add wasm32-wasip2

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

# ---------------------------------------------------------------------------
# Git hooks: the gitleaks secret scan of staged changes (.githooks/pre-commit; gitleaks is
# pinned in mise.toml — `mise install`). Never bypass it with --no-verify.
# ---------------------------------------------------------------------------
say "Git hooks"
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  git config core.hooksPath .githooks && echo "    core.hooksPath -> .githooks"
fi

say "Done. Verify: cargo --version && wasm-tools --version && kramdown-rfc --version"
