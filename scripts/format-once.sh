#!/usr/bin/env bash
# Format every Rust crate with rustfmt in one commit, then record that commit in .git-blame-ignore-revs.
#
#   scripts/format-once.sh             format, check the gate, commit, record the commit (never pushes)
#   scripts/format-once.sh --fmt-only  format only: no clean-tree check, no commit. For a branch that
#                                      is still open when the format commit lands (see the follow-up below).
#
# The crates come from `make fmt` / `make fmt-check` (the workspace, sdk/rust and every examples/*
# crate, the runners included), so the crate list lives in the Makefile only. rustfmt does not always
# settle in one pass, so the format step repeats until a pass changes nothing, up to MAX_PASSES.
#
# Environment: FORMAT_ONCE_TRAILERS, empty by default, is appended verbatim as the trailer block of
# both commits (for example a Co-Authored-By line).
#
# Exit 0 done, 1 refused, a format or `make fmt-check` failure, or a format that did not settle, 2 usage.
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

MAX_PASSES=5
FMT_ONLY=0
case "${1:-}" in
  "") ;;
  --fmt-only) FMT_ONLY=1 ;;
  *) echo "usage: scripts/format-once.sh [--fmt-only]" >&2; exit 2 ;;
esac

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

# commit MESSAGE: the message, then FORMAT_ONCE_TRAILERS verbatim when set.
commit() {
  if [ -n "${FORMAT_ONCE_TRAILERS:-}" ]; then git commit -q -m "$1" -m "$FORMAT_ONCE_TRAILERS"; else git commit -q -m "$1"; fi
}

# A fingerprint of every tracked and untracked Rust file, to see whether a pass changed anything.
fingerprint() {
  git ls-files -z --cached --others --exclude-standard -- '*.rs' | sort -z | xargs -0 git hash-object -- | git hash-object --stdin
}

if [ -n "$(git ls-files -u)" ]; then
  echo "format-once: unmerged paths; resolve the conflicts first" >&2
  exit 1
fi
if [ "$FMT_ONLY" = 0 ] && [ -n "$(git status --porcelain)" ]; then
  echo "format-once: the working tree is not clean; commit or stash first" >&2
  exit 1
fi

before=$(fingerprint)
settled=0
for pass in $(seq 1 "$MAX_PASSES"); do
  say "rustfmt pass $pass"
  make --no-print-directory fmt || { echo "format-once: make fmt failed" >&2; exit 1; }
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
make --no-print-directory fmt-check || { echo "format-once: make fmt-check still fails" >&2; exit 1; }
say "make check-calibration-inputs"
make --no-print-directory check-calibration-inputs || {
  echo "format-once: the format changed a wasm-runner pair input; its calibration no longer matches (#1743)" >&2; exit 1; }

if [ "$FMT_ONLY" = 1 ]; then
  echo "format-once: formatted (--fmt-only); nothing committed"
  exit 0
fi

git add -A -- '*.rs'
if git diff --cached --quiet; then
  echo "format-once: nothing to commit; the tree was already formatted" >&2
  exit 1
fi
commit "style: format the Rust code with rustfmt"
sha=$(git rev-parse HEAD)

printf '# style: format the Rust code with rustfmt\n%s\n' "$sha" >> .git-blame-ignore-revs
git add .git-blame-ignore-revs
commit "chore: add the format commit to .git-blame-ignore-revs"

cat <<MSG

Format commit: $sha (nothing was pushed)

A branch that is still open does this once, on the branch:
  # the main this commit was made on; resolve any conflicts and commit before the next step
  git merge ${sha}^
  # format with the same rules; or run make fmt until nothing changes
  scripts/format-once.sh --fmt-only
  git commit -am "style: format the Rust code with rustfmt"
  # take in the format commit's history and keep the branch's formatted files
  git merge -s ours $sha
  # later main commits now merge cleanly
  git merge origin/main
MSG
