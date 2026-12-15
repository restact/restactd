#!/usr/bin/env bash
# Fail when `make fmt` would reformat a wasm-runner pair input (#1743): the committed calibration fingerprints those
# files, so a format that touches one voids it. rustfmt reports only files it would change, which every unformatted
# pair input is.
#
#   FMT_MANIFESTS="<manifests>" scripts/ci/check-fmt-skips-pair.sh   (the Makefile passes its list)
#
# Exit 0 clean, 1 a pair input would be formatted, 2 a tool failed.
set -uo pipefail
cd "$(git rev-parse --show-toplevel)" || exit 2
root=$PWD

pair=$(node --input-type=module -e "
import { pairInputs } from './examples/wasm-runner/calibration/inputs.mjs';
for (const p of Object.keys(pairInputs({ repo: '.' }).files)) if (p.endsWith('.rs')) console.log(p);
") || { echo "check-fmt-skips-pair: could not list the pair's inputs" >&2; exit 2; }
[ -n "$pair" ] || { echo "check-fmt-skips-pair: the pair has no Rust inputs; the input list is broken" >&2; exit 2; }

# would_format ARGS...: repo-relative files that `cargo fmt --check ARGS` would change; exit 2 on a tool failure.
would_format() {
  local out rc
  out=$(cargo fmt "$@" --check 2>&1); rc=$?
  if [ "$rc" -ne 0 ] && ! grep -q '^Diff in ' <<<"$out"; then
    echo "check-fmt-skips-pair: cargo fmt $* --check failed: $out" >&2; return 2
  fi
  sed -n 's/^Diff in \(.*\):[0-9][0-9]*:$/\1/p' <<<"$out" | sed "s|^$root/||" | sort -u
}

changed=$(would_format --all) || exit 2
for m in ${FMT_MANIFESTS:?the Makefile passes FMT_MANIFESTS}; do
  more=$(would_format --manifest-path "$m") || exit 2
  changed+=$'\n'"$more"
done

hits=$(comm -12 <(sort -u <<<"$pair") <(grep -v '^$' <<<"$changed" | sort -u))
if [ -n "$hits" ]; then
  echo "check-fmt-skips-pair: make fmt would reformat these wasm-runner pair inputs and void the calibration:" >&2
  sed 's/^/  /' <<<"$hits" >&2
  echo "Keep them out of FMT_MANIFESTS or behind #[rustfmt::skip] on their mod declaration (#1743)." >&2
  exit 1
fi
echo "check-fmt-skips-pair: make fmt leaves the $(wc -l <<<"$pair") Rust pair inputs alone"
