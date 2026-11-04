#!/usr/bin/env bash
# Format every Rust crate with rustfmt in one commit, then record that commit in .git-blame-ignore-revs.
#
#   scripts/format-once.sh             format, check the gate, commit, record the commit (never pushes)
#   scripts/format-once.sh --fmt-only  format only: no clean-tree check, no commit. For a branch that
#                                      is still open when the format commit lands (see the follow-up below).
#
# Crates formatted: the Cargo workspace, sdk/rust, and every examples/*/Cargo.toml (the runners
# included). The latter two sit outside the workspace, so `cargo fmt --all` does not reach them.
# rustfmt does not always settle in one pass, so the format step repeats until a pass changes nothing,
# up to MAX_PASSES.
#
# Exit 0 done, 1 refused or the format did not settle or `make fmt-check` still fails, 2 usage.
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

MAX_PASSES=5
FMT_ONLY=0
case "${1:-}" in
  "") ;;
  --fmt-only) FMT_ONLY=1 ;;
  *) echo "usage: scripts/format-once.sh [--fmt-only]" >&2; exit 2 ;;
esac

TRAILERS='Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>
Claude-Session: https://claude.ai/code/session_01RWgdtkg4MkB4ASjynqPmxj'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# Every crate manifest outside the workspace, so a new example is covered with no edit here.
manifests() { ls sdk/rust/Cargo.toml examples/*/Cargo.toml; }

format_all() {
  cargo fmt --all
  local m
  for m in $(manifests); do cargo fmt --manifest-path "$m"; done
}

# A fingerprint of every tracked and untracked Rust file, to see whether a pass changed anything.
fingerprint() {
  git ls-files -z --cached --others --exclude-standard -- '*.rs' | sort -z | xargs -0 sha256sum | sha256sum
}

if [ "$FMT_ONLY" = 0 ]; then
  if [ -n "$(git status --porcelain)" ]; then
    echo "format-once: the working tree is not clean; commit or stash first" >&2
    exit 1
  fi
fi

before=$(fingerprint)
settled=0
for pass in $(seq 1 "$MAX_PASSES"); do
  say "rustfmt pass $pass"
  format_all
  after=$(fingerprint)
  if [ "$after" = "$before" ]; then settled=1; break; fi
  before=$after
done
if [ "$settled" = 0 ]; then
  echo "format-once: still changing after $MAX_PASSES passes; not committing" >&2
  exit 1
fi
say "settled after $((pass - 1)) changing pass(es)"

say "make fmt-check"
make fmt-check

if [ "$FMT_ONLY" = 1 ]; then
  echo "format-once: formatted (--fmt-only); nothing committed"
  exit 0
fi

git add -A -- '*.rs'
if git diff --cached --quiet; then
  echo "format-once: nothing to commit; the tree was already formatted" >&2
  exit 1
fi
git commit -q -m "style: format the Rust code with rustfmt" -m "$TRAILERS"
sha=$(git rev-parse HEAD)

printf '# style: format the Rust code with rustfmt\n%s\n' "$sha" >> .git-blame-ignore-revs
git add .git-blame-ignore-revs
git commit -q -m "chore: add the format commit to .git-blame-ignore-revs" -m "$TRAILERS"

cat <<MSG

Format commit: $sha (nothing was pushed)

A branch that is still open does this once, on the branch:
  git merge ${sha}^                     # the main this commit was made on; the branch may have merged it already
  scripts/format-once.sh --fmt-only     # or: cargo fmt --all, then cargo fmt --manifest-path <crate>/Cargo.toml
                                        #     for sdk/rust and each examples/*, repeated until nothing changes
  git commit -am "style: format the Rust code with rustfmt"
  git merge -s ours $sha                # takes in the format commit's history, keeps the branch's formatted files
  git merge origin/main                 # any later main commits now merge cleanly
MSG
