#!/usr/bin/env bash
# Guard: examples/playground/ holds only the playground bundle (restactd#2002 class). `make playground` serves the
# directory whole, so a build directory, a data directory or a stray file in it would be served with the page.
# Usage: scripts/check-playground-bundle.sh [REPO_ROOT]   (checks the working tree, ignored files included)
# Exit 0 clean, 1 on a stray file (named on stderr), 2 on a layout error.
set -u
root="${1:-$(cd "$(dirname "$0")/.." && pwd)}"
dir="$root/examples/playground"
[ -d "$dir" ] || { echo "check-playground-bundle: $dir does not exist" >&2; exit 2; }
bad=0
while IFS= read -r f; do
  rel="${f#"$dir"/}"
  case "$rel" in
    .gitignore|index.html|play.js|style.css|play.test.mjs|README.md) ;;
    examples/*.js|examples/*.py) case "${rel#examples/}" in */*) bad=1; echo "check-playground-bundle: $rel is not part of the bundle" >&2 ;; esac ;;
    *) bad=1; echo "check-playground-bundle: examples/playground/$rel is not part of the bundle" >&2 ;;
  esac
done < <(find "$dir" -type f | LC_ALL=C sort)
# A link could point a served path outside the directory.
while IFS= read -r f; do bad=1; echo "check-playground-bundle: examples/playground/${f#"$dir"/} is a symlink" >&2; done < <(find "$dir" -type l | LC_ALL=C sort)
[ "$bad" = 0 ] || exit 1
for need in index.html play.js style.css; do
  [ -f "$dir/$need" ] || { echo "check-playground-bundle: examples/playground/$need is missing" >&2; exit 2; }
done
echo "check-playground-bundle: clean"
