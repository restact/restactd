#!/usr/bin/env bash
# Guard the COMMITTED examples/*/src/bindings.rs against drift from the canonical wit/.
#
# Every Rust example verb is a cargo-component package whose `[package.metadata.
# component.target]` points at `../../wit`. cargo-component regenerates
# `src/bindings.rs` on every build, but the generated file is also TRACKED — so a
# `wit/` change that nobody rebuilt the examples after leaves the committed
# bindings silently stale (an interface method exists in the standard and is
# simply absent from the example's bindings). That is exactly what happened
# between 2026-08-04 and 2026-09-15: five examples lacked `identity.invoker`
# (ADR-0084) and four carried the pre-amendment `set-at-if` doc contract
# (ADR-0046's amendment), and no gate saw it.
#
# Mechanism: for each tracked bindings.rs, copy the package's Cargo.toml + src/
# and the canonical wit/ into a throwaway tree that preserves the `../../wit`
# relative layout, DELETE the copied bindings.rs, regenerate with the repo's own
# tool (`cargo component bindings` — the same generator `cargo component build`
# runs), and diff the result against the committed file. Nothing under the real
# worktree is written or mutated, so an interrupted run cannot leave the tree
# dirty.
#
# Exit 0 = every committed bindings.rs is what wit/ generates today.
# Exit 1 = drift, with a unified diff per offending file (named).
# Exit 2 = the guard could not run (cargo-component missing).
#
# NOTE ON THE GENERATOR VERSION: the diff is only as stable as the cargo-component
# that produces it. CI pins cargo-component for the job that runs this guard (see
# .github/workflows/ci.yml, the `static` job) so a drift report means a `wit/`
# change, not a tool release. If this script reports drift you did not cause,
# compare `cargo component --version` against that pin before regenerating.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()   { printf '  \033[32mok\033[0m   %s\n' "$*"; }
bad()  { printf '  \033[31mDRIFT\033[0m %s\n' "$*"; }

if ! command -v cargo-component >/dev/null 2>&1; then
  echo "ERROR: cargo-component is not installed — this guard cannot run." >&2
  echo "       Install the version CI pins with ./scripts/bootstrap.sh" >&2
  exit 2
fi

say "Regenerating committed bindings with $(cargo component --version)"

# Tracked generated bindings, one level deep only (a nested crate such as
# examples/wasm-runner/harness uses wasmtime bindgen, not cargo-component). git ls-files (not find)
# so an untracked scratch copy under examples/ can never be mistaken for a guarded file.
mapfile -t FILES < <(git ls-files ':(glob)examples/*/src/bindings.rs' | sort)
if [ "${#FILES[@]}" -eq 0 ]; then
  echo "ERROR: no tracked examples/*/src/bindings.rs found — the guard is looking in the wrong place." >&2
  exit 2
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/restact-check-bindings.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

# One copy of the canonical wit/ for the whole run; every package resolves it as
# ../../wit from $TMP/examples/<name>.
cp -R wit "$TMP/wit"

FAIL=0
for f in "${FILES[@]}"; do
  pkg="${f%/src/bindings.rs}"              # examples/<name>
  cp_dir="$TMP/$pkg"
  mkdir -p "$cp_dir"
  cp "$pkg/Cargo.toml" "$cp_dir/Cargo.toml"
  cp -R "$pkg/src" "$cp_dir/src"
  # Regenerate from nothing: if the generator silently produced no file, the diff
  # below must fail rather than pass on the copy we brought along.
  rm -f "$cp_dir/src/bindings.rs"

  if ! ( cd "$cp_dir" && cargo component bindings ) >"$TMP/gen.log" 2>&1; then
    bad "$f — cargo component bindings failed for $pkg:"
    sed 's/^/        /' "$TMP/gen.log" >&2
    FAIL=1
    continue
  fi

  if [ ! -f "$cp_dir/src/bindings.rs" ]; then
    bad "$f — cargo component bindings produced no src/bindings.rs for $pkg"
    FAIL=1
    continue
  fi

  if diff -u "$f" "$cp_dir/src/bindings.rs" \
       --label "$f (committed)" --label "$f (generated from wit/)"; then
    ok "$f"
  else
    bad "$f"
    FAIL=1
  fi
done

if [ "$FAIL" -ne 0 ]; then
  cat >&2 <<'EOT'

ERROR: committed bindings.rs files have drifted from what wit/ generates.
       Regenerate and commit them:

         for ex in examples/*/; do [ -f "$ex/src/bindings.rs" ] && ( cd "$ex" && cargo component bindings ); done
         git add examples/*/src/bindings.rs

       (`./scripts/build-examples.sh` regenerates them too, as a side effect of
       building.) If you did not change wit/, check `cargo component --version`
       against the pin in .github/workflows/ci.yml before committing the result.
EOT
  exit 1
fi

say "All ${#FILES[@]} committed bindings.rs match what wit/ generates."
