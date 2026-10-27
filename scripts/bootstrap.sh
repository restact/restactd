#!/usr/bin/env bash
# Bootstrap the REST:ACT development toolchain.
#
# Idempotent: safe to re-run. Installs the Rust toolchain + wasm targets,
# the WebAssembly component tooling, the tools `make ci` and the first commit need, and the git hooks.
# Needs no sudo: everything lands under ~/.cargo, mise's data directory or the user site.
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
install_tool wac-cli   # provides the `wac` binary
install_tool wkg

# cargo-component is pinned to the version CI uses (the "Install cargo-component" step in
# .github/workflows/ci.yml): `make check-bindings` diffs its output against committed files.
CARGO_COMPONENT_VERSION="$(sed -n 's/^ *tool: cargo-component@\([0-9.]*\).*/\1/p' .github/workflows/ci.yml | head -n 1)"
if [ -z "$CARGO_COMPONENT_VERSION" ]; then
  echo "could not read the cargo-component pin from .github/workflows/ci.yml" >&2
  exit 1
fi
if command -v cargo-component >/dev/null 2>&1 \
   && [ "$(cargo-component --version | awk '{print $2}')" = "$CARGO_COMPONENT_VERSION" ]; then
  echo "    cargo-component: present ($CARGO_COMPONENT_VERSION)"
elif command -v cargo-binstall >/dev/null 2>&1; then
  cargo binstall -y --locked "cargo-component@$CARGO_COMPONENT_VERSION"
else
  cargo install --locked --version "$CARGO_COMPONENT_VERSION" cargo-component
fi

# ---------------------------------------------------------------------------
# Gate tools, all pinned in mise.toml: gitleaks (the pre-commit scan and `make secrets-scan`),
# cargo-deny (`make deny`), the shellcheck linter (`make plugins-check`) and node (`make js-test`,
# scripts/oidc-test.sh). Python's PyYAML and jsonschema serve `make openapi-validate` and
# `make plugins-check`.
# ---------------------------------------------------------------------------
say "Gate tools (gitleaks, cargo-deny, shellcheck, node)"
if command -v mise >/dev/null 2>&1; then
  mise trust --quiet mise.toml
  mise install gitleaks cargo-deny shellcheck node
else
  echo "    mise not found: install it from https://mise.jdx.dev and re-run, or install the versions"
  echo "    pinned in mise.toml (gitleaks, cargo-deny, shellcheck, node) by hand."
fi

# A tool is found on PATH or through mise's pinned install.
have_tool() {
  command -v "$1" >/dev/null 2>&1 && return 0
  command -v mise >/dev/null 2>&1 && mise which "$1" >/dev/null 2>&1
}
missing=""
for t in gitleaks cargo-deny shellcheck node; do
  if have_tool "$t"; then echo "    $t: present"; else echo "    $t: MISSING"; missing="$missing $t"; fi
done

say "Python gates (PyYAML, jsonschema)"
if python3 -c 'import yaml, jsonschema, referencing' >/dev/null 2>&1; then
  echo "    PyYAML + jsonschema: present"
elif python3 -m pip install --user --quiet pyyaml jsonschema 2>/dev/null \
     || python3 -m pip install --quiet pyyaml jsonschema 2>/dev/null; then
  echo "    PyYAML + jsonschema: installed"
else
  echo "    PyYAML + jsonschema: MISSING (pip refused, probably an externally managed Python)"
  echo "    run: python3 -m venv .venv && .venv/bin/pip install pyyaml jsonschema, then put .venv/bin first on PATH"
  echo "    (or: pipx/uv/distro packages python3-yaml python3-jsonschema)"
  missing="$missing pyyaml/jsonschema"
fi

# ---------------------------------------------------------------------------
# Git hooks: the gitleaks secret scan of staged changes (.githooks/pre-commit; gitleaks is
# pinned in mise.toml and installed above). Never bypass it with --no-verify.
# ---------------------------------------------------------------------------
say "Git hooks"
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  git config core.hooksPath .githooks && echo "    core.hooksPath -> .githooks"
fi

if [ -n "$missing" ]; then
  echo "bootstrap: still missing:$missing" >&2
  exit 1
fi
say "Done. Verify: cargo --version && wasm-tools --version && make ci-static"
