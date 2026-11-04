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

# The cargo-component version is read from the "Install cargo-component (pinned)" step of ci.yml; check-toolchain-pin.sh
# enforces that the Dockerfile and every workflow and action install carry the same version. The wasm-tools version is
# read from mise.toml. `bootstrap.sh --print-ci-pins` prints both, so scripts/ci/test-bootstrap.sh checks the
# same extraction this script uses. RESTACT_BOOTSTRAP_CI_YML and RESTACT_BOOTSTRAP_MISE point the reads at
# other files (the test's mutation copies).
ci_cargo_component_pin() {
  sed -n 's/^ *tool: cargo-component@\([0-9]*\.[0-9]*\.[0-9]*\)[[:space:]]*$/\1/p' "${RESTACT_BOOTSTRAP_CI_YML:-.github/workflows/ci.yml}" | head -n 1
}
mise_wasm_tools_pin() {
  sed -n 's/^wasm-tools = "\([0-9]*\.[0-9]*\.[0-9]*\)"[[:space:]]*$/\1/p' "${RESTACT_BOOTSTRAP_MISE:-mise.toml}" | head -n 1
}
if [ "${1:-}" = "--print-ci-pins" ]; then
  cc=$(ci_cargo_component_pin || true); wt=$(mise_wasm_tools_pin || true)
  echo "cargo-component=$cc"
  echo "wasm-tools=$wt"
  [ -n "$cc" ] && [ -n "$wt" ]
  exit
fi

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
# WebAssembly component tooling, each at one pinned version, installed with --locked
#   - cargo-component : build Rust -> WASI 0.2 components (pinned in ci.yml, below)
#   - wasm-tools      : validate / inspect components; `make sdk-abi-check` diffs its output
#                       against committed goldens (pinned in mise.toml)
# Prefer prebuilt binaries (cargo-binstall) to avoid long source builds.
# ---------------------------------------------------------------------------
say "WASM component tooling"
if ! command -v cargo-binstall >/dev/null 2>&1; then
  echo "    (tip: install cargo-binstall for fast prebuilt installs)"
fi
# install_pinned BINARY VERSION: present at that version, else installed at it. A different version
# earlier on PATH than ~/.cargo/bin still wins after the install, so that case is reported.
on_path_version() { command -v "$1" >/dev/null 2>&1 && "$1" --version | awk '{print $2}'; }
install_pinned() {
  local bin="$1" ver="$2"
  if [ "$(on_path_version "$bin")" = "$ver" ]; then
    echo "    $bin: present ($ver)"
    return
  elif command -v cargo-binstall >/dev/null 2>&1; then
    cargo binstall -y --locked "$bin@$ver"
  else
    cargo install --locked --version "$ver" "$bin"
  fi
  if [ "$(on_path_version "$bin")" != "$ver" ]; then
    echo "    $bin: installed $ver, but $(command -v "$bin" || echo "nothing on PATH") reports '$(on_path_version "$bin")'; put ~/.cargo/bin first on PATH"
  fi
}
WASM_TOOLS_VERSION="$(mise_wasm_tools_pin)"
if [ -z "$WASM_TOOLS_VERSION" ]; then
  echo "could not read the wasm-tools pin from mise.toml" >&2
  exit 1
fi
install_pinned wasm-tools "$WASM_TOOLS_VERSION"

# cargo-component is pinned to the version CI uses (the "Install cargo-component" step in
# .github/workflows/ci.yml): `make check-bindings` diffs its output against committed files.
CARGO_COMPONENT_VERSION="$(ci_cargo_component_pin)"
if [ -z "$CARGO_COMPONENT_VERSION" ]; then
  echo "could not read the cargo-component pin from .github/workflows/ci.yml" >&2
  exit 1
fi
install_pinned cargo-component "$CARGO_COMPONENT_VERSION"

# ---------------------------------------------------------------------------
# Gate tools, all pinned in mise.toml: gitleaks (the pre-commit scan and `make secrets-scan`),
# cargo-deny (`make deny`), cargo-nextest (`make host-tests`), the shellcheck linter (`make plugins-check`), node (`make js-test`,
# scripts/oidc-test.sh), and actionlint + zizmor (`make workflow-lint`). Python's PyYAML and jsonschema serve `make openapi-validate` and
# `make plugins-check`.
# ---------------------------------------------------------------------------
say "Gate tools (gitleaks, cargo-deny, cargo-nextest, shellcheck, node, actionlint, zizmor)"
if command -v mise >/dev/null 2>&1; then
  mise trust --quiet mise.toml
  mise install gitleaks cargo-deny "aqua:nextest-rs/nextest/cargo-nextest" shellcheck node actionlint zizmor
else
  echo "    mise not found: install it from https://mise.jdx.dev and re-run, or install the versions"
  echo "    pinned in mise.toml (gitleaks, cargo-deny, cargo-nextest, shellcheck, node, actionlint, zizmor) by hand."
fi

# A gate tool counts as present when it is on PATH, because `make deny`, `make js-test` and
# `make plugins-check` run it from PATH. gitleaks also counts when only mise finds it: the pre-commit
# hook and `make secrets-scan` resolve it through `mise which`; `make workflow-lint` does the same for
# actionlint and zizmor.
missing=""
for t in gitleaks cargo-deny cargo-nextest shellcheck node actionlint zizmor; do
  if command -v "$t" >/dev/null 2>&1; then
    echo "    $t: present"
  elif { [ "$t" = gitleaks ] || [ "$t" = actionlint ] || [ "$t" = zizmor ]; } && command -v mise >/dev/null 2>&1 && mise which "$t" >/dev/null 2>&1; then
    echo "    $t: present (through mise, which is how the hook and the make targets find it)"
  elif command -v mise >/dev/null 2>&1 && mise which "$t" >/dev/null 2>&1; then
    echo "    $t: installed by mise but not on PATH, so make cannot find it"
    echo "    fix: add 'eval \"\$(mise activate bash)\"' to your shell rc (zsh/fish: the matching mise activate),"
    echo "    or put mise's shims directory (~/.local/share/mise/shims) on PATH, then open a new shell"
    missing="$missing $t(not-on-PATH)"
  else
    echo "    $t: MISSING"; missing="$missing $t"
  fi
done

say "Python gates (PyYAML, jsonschema)"
# openapi/scripts/validate.py needs only jsonschema's Draft202012Validator; plugins-check needs yaml.
py_ok() { python3 -E -P -c 'import yaml; from jsonschema import Draft202012Validator' >/dev/null 2>&1; }
if py_ok; then
  echo "    PyYAML + jsonschema: present"
elif ! command -v python3 >/dev/null 2>&1; then
  echo "    PyYAML + jsonschema: MISSING (python3 not found; install Python 3, then re-run)"
  missing="$missing python3"
elif ! python3 -E -P -c pass >/dev/null 2>&1; then
  echo "    PyYAML + jsonschema: MISSING (Python 3.11 or newer is required; python3 here is older)"
  missing="$missing python3(3.11+)"
elif ! python3 -m pip --version >/dev/null 2>&1; then
  echo "    PyYAML + jsonschema: MISSING (pip not found for python3; install pip, or the distro packages python3-yaml python3-jsonschema)"
  missing="$missing pyyaml/jsonschema"
else
  # PyYAML has no wheel for the newest Pythons, so pip builds it: the hashed build tools go in first and
  # --no-build-isolation makes the build use them (scripts/ci/requirements.txt header).
  { python3 -m pip install --user --quiet --require-hashes -r scripts/ci/build-requirements.txt \
      && python3 -m pip install --user --quiet --require-hashes --no-build-isolation -r scripts/ci/requirements.txt; } 2>/dev/null \
    || { python3 -m pip install --quiet --require-hashes -r scripts/ci/build-requirements.txt \
      && python3 -m pip install --quiet --require-hashes --no-build-isolation -r scripts/ci/requirements.txt; } 2>/dev/null || true
  if py_ok; then
    echo "    PyYAML + jsonschema: installed"
  else
    echo "    PyYAML + jsonschema: MISSING (pip install failed or was refused, probably an externally managed Python)"
    echo "    run: python3 -m venv .venv && .venv/bin/pip install --require-hashes -r scripts/ci/build-requirements.txt && .venv/bin/pip install --require-hashes --no-build-isolation -r scripts/ci/requirements.txt, then put .venv/bin first on PATH"
    echo "    (or: pipx/uv/distro packages python3-yaml python3-jsonschema)"
    missing="$missing pyyaml/jsonschema"
  fi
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
