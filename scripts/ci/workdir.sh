#!/usr/bin/env bash
# Persistent PR work directory (restact#367 part b; design
# .superpowers/sdd/ci-review/DESIGN-367b-persistent-workdir.md, section 4).
#
#   scripts/ci/workdir.sh attach [--weekly-wipe]
#
# Run straight after actions/checkout in a PR job. It brings a persistent git checkout on the CI
# volume to the job's commit (git rewrites only differing files, so unchanged mtimes survive and
# cargo builds incrementally), scrubs it, and swaps $GITHUB_WORKSPACE for a symlink to it.
# Order matters: the swap is the commit point. Every failure before it falls back to mode=cache
# (the job stays correct on its ephemeral checkout and ci.yml runs rust-cache); the preconditions
# fail the job instead.
#
# Rulings: main and workflow_dispatch never use the volume (exit 1 unless a pull_request);
# the weekly wipe is in-job, no scheduled run; the compile cache ~/.cache/restactd never persists.
# Test hooks (scripts/ci/test-workdir.sh): RESTACT_CI_VOLUME (default /restact-ci) and
# RESTACT_CI_TEST_USED_PCT. Outputs: mode=volume|cache, wiped=none|init|weekly|size.
set -euo pipefail

VOL="${RESTACT_CI_VOLUME:-/restact-ci}"
cmd="${1:-}"; shift || true
weekly=0
for a in "$@"; do
  case "$a" in
    --weekly-wipe) weekly=1 ;;
    *) echo "workdir.sh: unknown argument: $a" >&2; exit 2 ;;
  esac
done
[ "$cmd" = attach ] || { echo "usage: workdir.sh attach [--weekly-wipe]" >&2; exit 2; }

OUT="${GITHUB_OUTPUT:-/dev/null}"
GENV="${GITHUB_ENV:-/dev/null}"
holder=""

fallback() { # reason [warn]
  [ -z "$holder" ] || kill "$holder" 2>/dev/null || true
  if [ "${2:-}" = warn ]; then echo "::warning::persistent workdir: $1; using rust-cache"
  else echo "::notice::persistent workdir: $1; using rust-cache"; fi
  echo "mode=cache" >> "$OUT"
  exit 0
}

# ---- 0. preconditions: these fail the job
if [ "${GITHUB_EVENT_NAME:-}" != pull_request ]; then
  echo "workdir.sh: refusing to run for event '${GITHUB_EVENT_NAME:-}' (pull_request only)" >&2; exit 1
fi
if [ -n "${RESTACT_COMPILE_CACHE_DIR:-}" ]; then
  echo "workdir.sh: RESTACT_COMPILE_CACHE_DIR is set; the compile cache must start cold" >&2; exit 1
fi
for d in "${HOME:-/nonexistent}/.cache/restactd" "${XDG_CACHE_HOME:-/nonexistent}/restactd"; do
  if [ -e "$d" ]; then echo "workdir.sh: compile cache exists at $d; it must never persist" >&2; exit 1; fi
done
: "${GITHUB_WORKSPACE:?}" "${GITHUB_SHA:?}"

# ---- 1. volume present and writable
[ -f "$VOL/.restact-ci-volume" ] || fallback "volume marker missing"
probe="$VOL/.probe.$$"
{ : > "$probe"; } 2>/dev/null || fallback "volume not writable"
rm -f "$probe"

# ---- 2. lock, held by a background process that outlives this step
exec 9> "$VOL/.lock" || fallback "cannot open lock" warn
flock -n 9 || fallback "volume busy (another job holds the lock)" warn
sleep 86400 &
holder=$!

# ---- 3. wipe if due
used_pct() {
  if [ -n "${RESTACT_CI_TEST_USED_PCT:-}" ]; then echo "$RESTACT_CI_TEST_USED_PCT"; return; fi
  df --output=pcent "$VOL" | tail -1 | tr -dc '0-9' || echo 0
}
wiped=none
now="$(date +%s)"
epoch=""
[ ! -s "$VOL/EPOCH" ] || epoch="$(cat "$VOL/EPOCH")"
case "$epoch" in ''|*[!0-9]*) epoch="" ;; esac
reason=""
if [ -z "$epoch" ]; then
  echo "$now" > "$VOL/EPOCH" || fallback "cannot write EPOCH" warn
  wiped=init
elif [ "$(used_pct)" -ge 80 ]; then reason=size
elif [ "$weekly" = 1 ] && [ $((now - epoch)) -ge 604800 ]; then reason=weekly
fi
if [ -n "$reason" ]; then
  find "$VOL" -mindepth 1 -maxdepth 1 ! -name .lock ! -name .restact-ci-volume -exec rm -rf {} + \
    || fallback "wipe failed" warn
  echo "$now" > "$VOL/EPOCH" || fallback "cannot write EPOCH" warn
  wiped="$reason"
fi

# ---- 4. sync the persistent checkout
P="$VOL/ws"
if [ ! -d "$P/.git" ] || ! git -C "$P" rev-parse --git-dir >/dev/null 2>&1; then
  rm -rf "$P"
  if ! { mkdir -p "$P" && git init -q "$P"; }; then fallback "git init failed" warn; fi
fi
find "$P/.git" -name '*.lock' -type f -delete 2>/dev/null || true
eph_head="$(git -C "$GITHUB_WORKSPACE" rev-parse HEAD)"
git -C "$P" fetch -q --no-tags --depth=1 "$GITHUB_WORKSPACE" HEAD || fallback "fetch failed" warn
git -C "$P" checkout -q --force --detach FETCH_HEAD || fallback "checkout failed" warn
head="$(git -C "$P" rev-parse HEAD)"
{ [ "$head" = "$GITHUB_SHA" ] && [ "$head" = "$eph_head" ]; } || fallback "HEAD $head is not $GITHUB_SHA / $eph_head" warn

# ---- 5. clean (the three target roots survive)
for t in target examples/*/target sdk/rust/target; do
  [ ! -L "$P/$t" ] || rm -f "$P/$t"
done
git -C "$P" clean -ffdxq -e /target/ -e '/examples/*/target/' -e '/sdk/rust/target/' || fallback "clean failed" warn

# ---- 6. scrub the kept target roots: only cargo build state survives
scrub_root() { # a target root
  local r="$1" e b
  [ -d "$r" ] || return 0
  # profile output dirs (hold .fingerprint/): drop every non-directory (uplifts, .d, .cargo-lock)
  while IFS= read -r fp; do
    find "$(dirname "$fp")" -mindepth 1 -maxdepth 1 ! -type d -exec rm -f {} +
  done < <(find "$r" -type d -name .fingerprint -prune)
  # root level: keep only known state
  for e in "$r"/* "$r"/.[!.]*; do
    [ -e "$e" ] || [ -L "$e" ] || continue
    b="$(basename "$e")"
    case "$b" in CACHEDIR.TAG|.rustc_info.json) continue ;; esac
    if [ -d "$e" ] && [ ! -L "$e" ] && { [ -e "$e/CACHEDIR.TAG" ] || [ -d "$e/.fingerprint" ] \
        || find "$e" -mindepth 2 -maxdepth 2 -type d -name .fingerprint -print -quit | grep -q .; }; then
      continue
    fi
    rm -rf "$e"
  done
}
for r in "$P/target" "$P"/examples/*/target "$P/sdk/rust/target"; do scrub_root "$r"; done
find "$P" -path "$P/.git" -prune -o -name '*.cwasm' -exec rm -rf {} +
find "$P" -path "$P/.git" -prune -o -name test-compile-cache -exec rm -rf {} + 2>/dev/null || true
if [ -n "$(find "$P" -path "$P/.git" -prune -o \( -name '*.cwasm' -o -name test-compile-cache \) -print -quit)" ]; then
  fallback "scrub left compile-cache files" warn
fi

# ---- 7. cargo home: registry and git on the volume, bin stays in the pod
CH="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$VOL/cargo/registry" "$VOL/cargo/git" "$CH" || fallback "cannot create cargo dirs" warn
for d in registry git; do
  rm -rf "${CH:?}/$d"
  ln -s "$VOL/cargo/$d" "$CH/$d" || fallback "cannot link cargo $d" warn
done

# ---- 8. commit point: swap the workspace for a symlink to the checkout
cd /
mv "$GITHUB_WORKSPACE" "$GITHUB_WORKSPACE.eph" || fallback "cannot move the workspace" warn
if ! ln -s "$P" "$GITHUB_WORKSPACE"; then
  mv "$GITHUB_WORKSPACE.eph" "$GITHUB_WORKSPACE" || true
  fallback "cannot link the workspace" warn
fi
rm -rf "$GITHUB_WORKSPACE.eph"

# ---- 9. report
echo "CARGO_INCREMENTAL=1" >> "$GENV"
{
  echo "mode=volume"
  echo "wiped=$wiped"
} >> "$OUT"
{
  echo "job=${GITHUB_JOB:-}"
  echo "run=${GITHUB_RUN_ID:-}"
  echo "sha=$head"
  echo "event=$GITHUB_EVENT_NAME"
  echo "time=$now"
  echo "wipe=$wiped"
} > "$VOL/.state" || true
echo "persistent workdir: HEAD=$head wiped=$wiped $(df -h "$VOL" | tail -1)"
