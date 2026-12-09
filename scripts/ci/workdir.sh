#!/usr/bin/env bash
# Persistent PR work directory (restact#367 part b).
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
set -Eeuo pipefail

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
  # Only the main shell falls back; a subshell (a $(...) or pipeline stage) just fails and the
  # main shell's ERR trap sees the non-zero status.
  [ "$BASHPID" = "$$" ] || exit 1
  trap - ERR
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

# Until the commit point (step 8) any failed command falls back to rust-cache; the volume is untrusted
# input, so an error caused by its contents must never fail the job.
trap 'fallback "error at line $LINENO" warn' ERR

# git never runs anything the volume configures: no hooks, no fsmonitor.
G() { git -c core.hooksPath=/dev/null -c core.fsmonitor=false "$@"; }

# ---- 1. volume present and writable
[ -f "$VOL/.restact-ci-volume" ] || fallback "volume marker missing"
probe="$(mktemp -p "$VOL" .probe.XXXXXX 2>/dev/null)" || fallback "volume not writable"
rm -f "$probe"

# ---- 2. lock, held by a background process that outlives this step
for f in .lock EPOCH .state ws cargo; do
  if [ -L "$VOL/$f" ]; then fallback "$f on the volume is a symlink" warn; fi
done
exec 9>> "$VOL/.lock"
flock -n 9 || fallback "volume busy (another job holds the lock)" warn
# shellcheck disable=SC2217  # the redirects detach the holder's stdio; it only keeps fd 9 open
sleep 86400 < /dev/null > /dev/null 2>&1 &
holder=$!

# ---- 3. wipe if due
used_pct() {
  if [ -n "${RESTACT_CI_TEST_USED_PCT:-}" ]; then echo "$RESTACT_CI_TEST_USED_PCT"; return; fi
  df --output=pcent "$VOL" | tail -1 | tr -dc '0-9'
}
wiped=none
now="$(date +%s)"  # wallclock-ok: compared with the EPOCH timestamp stored on the volume across runs
epoch=""
if [ -e "$VOL/EPOCH" ]; then epoch="$(cat "$VOL/EPOCH")"; fi
case "$epoch" in ''|*[!0-9]*) epoch="" ;; esac
pct="$(used_pct)"
case "$pct" in ''|*[!0-9]*) fallback "cannot read the volume's used percentage" warn ;; esac
reason=""
if [ -z "$epoch" ]; then
  echo "$now" > "$VOL/EPOCH"
  wiped=init
elif [ "$pct" -ge 80 ]; then reason=size
elif [ "$weekly" = 1 ] && [ $((now - epoch)) -ge 604800 ]; then reason=weekly
fi
if [ -n "$reason" ]; then
  # EPOCH goes last: a wipe that is cancelled or fails leaves it old, so the next job wipes again.
  find "$VOL" -mindepth 1 -maxdepth 1 ! -name .lock ! -name .restact-ci-volume ! -name EPOCH -exec rm -rf {} +
  rm -f "$VOL/EPOCH"
  echo "$now" > "$VOL/EPOCH"
  wiped="$reason"
fi

# ---- 4. sync the persistent checkout
P="$VOL/ws"
if [ ! -d "$P/.git" ] || [ -L "$P/.git" ] || ! G -C "$P" rev-parse --git-dir >/dev/null 2>&1; then
  rm -rf "$P"
  mkdir -p "$P"
  G init -q --template= "$P"
fi
# Reset anything the volume could configure, then clear flags that hide worktree changes.
rm -rf "$P/.git/hooks" "$P/.git/config" "$P/.git/info/attributes"
G init -q --template= "$P"
find "$P/.git" -name '*.lock' -type f -delete
G -C "$P" ls-files -z | xargs -0 -r git -C "$P" -c core.hooksPath=/dev/null -c core.fsmonitor=false update-index --no-skip-worktree --no-assume-unchanged
eph_head="$(G -C "$GITHUB_WORKSPACE" rev-parse HEAD)"
G -C "$P" fetch -q --no-tags --depth=1 "$GITHUB_WORKSPACE" HEAD
G -C "$P" checkout -q --force --detach FETCH_HEAD
head="$(G -C "$P" rev-parse HEAD)"
{ [ "$head" = "$GITHUB_SHA" ] && [ "$head" = "$eph_head" ]; } || fallback "HEAD $head is not $GITHUB_SHA / $eph_head" warn
# Prove the tree is the PR's: compare against the ephemeral clone's index, whose stat data cannot match.
G --git-dir="$GITHUB_WORKSPACE/.git" --work-tree="$P" diff --quiet --no-ext-diff HEAD || fallback "persistent tree differs from the checkout" warn

# ---- 5. clean (the target roots survive, the wasm-runner harness's nested ones included)
WRH=examples/wasm-runner/harness
for t in "$P"/target "$P"/examples/*/target "$P"/sdk/rust/target "$P/$WRH/target" "$P/$WRH/fixtures/probe/target" "$P/$WRH/fixtures/object-get/target"; do
  if [ -L "$t" ]; then rm -f "$t"; fi
done
G -C "$P" clean -ffdxq -e /target/ -e '/examples/*/target/' -e '/sdk/rust/target/' \
  -e "/$WRH/target/" -e "/$WRH/fixtures/probe/target/" -e "/$WRH/fixtures/object-get/target/"

# ---- 6. scrub the kept target roots: only cargo build state survives
has_state() { # a dir holding a .fingerprint two levels down (no pipeline: SIGPIPE under pipefail)
  local t found; t="$(mktemp "${TMPDIR:-/tmp}/workdir.XXXXXX")"
  find "$1" -mindepth 2 -maxdepth 2 -type d -name .fingerprint -print -quit > "$t"
  if [ -s "$t" ]; then found=0; else found=1; fi
  rm -f "$t"; return "$found"
}
scrub_root() { # a target root
  local r="$1" e b
  [ -d "$r" ] || return 0
  # profile output dirs (hold .fingerprint/): drop every non-directory (uplifts, .d, .cargo-lock)
  local list; list="$(mktemp "${TMPDIR:-/tmp}/workdir.XXXXXX")"
  find "$r" -type d -name .fingerprint -prune > "$list"
  while IFS= read -r fp; do
    find "${fp%/*}" -mindepth 1 -maxdepth 1 ! -type d -exec rm -f {} +
  done < "$list"
  rm -f "$list"
  # root level: keep only known state
  for e in "$r"/* "$r"/.[!.]*; do
    [ -e "$e" ] || [ -L "$e" ] || continue
    b="${e##*/}"
    case "$b" in CACHEDIR.TAG|.rustc_info.json) continue ;; esac
    if [ -d "$e" ] && [ ! -L "$e" ] && { [ -e "$e/CACHEDIR.TAG" ] || [ -d "$e/.fingerprint" ] \
        || has_state "$e"; }; then
      continue
    fi
    rm -rf "$e"
  done
}
for r in "$P/target" "$P"/examples/*/target "$P/sdk/rust/target" "$P/$WRH/target" "$P/$WRH/fixtures/probe/target" "$P/$WRH/fixtures/object-get/target"; do scrub_root "$r"; done
# Cargo creates CARGO_TARGET_TMPDIR only when it compiles a test, so a re-run with fresh binaries
# would find none; put back the empty directory the tests are promised.
mkdir -p "$P/target/tmp"
find "$P" -path "$P/.git" -prune -o -name '*.cwasm' -exec rm -rf {} +
find "$P" -path "$P/.git" -prune -o -name test-compile-cache -exec rm -rf {} + 2>/dev/null || true
left="$(mktemp "${TMPDIR:-/tmp}/workdir.XXXXXX")"
find "$P" -path "$P/.git" -prune -o \( -name '*.cwasm' -o -name test-compile-cache \) -print -quit > "$left"
if [ -s "$left" ]; then fallback "scrub left compile-cache files" warn; fi
rm -f "$left"

# ---- 7. cargo home dirs on the volume (linked into the pod only after the swap)
for d in "$VOL/cargo" "$VOL/cargo/registry" "$VOL/cargo/git"; do
  if [ -L "$d" ]; then rm -f "$d"; fi
done
mkdir -p "$VOL/cargo/registry" "$VOL/cargo/git"

# ---- 8. commit point: swap the workspace for a symlink to the checkout
cd /
mv "$GITHUB_WORKSPACE" "$GITHUB_WORKSPACE.eph" || fallback "cannot move the workspace" warn
if ! ln -s "$P" "$GITHUB_WORKSPACE"; then
  mv "$GITHUB_WORKSPACE.eph" "$GITHUB_WORKSPACE" || true
  fallback "cannot link the workspace" warn
fi
# Past the commit point: failures are loud.
trap - ERR
rm -rf "$GITHUB_WORKSPACE.eph"
CH="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$CH"
for d in registry git; do
  rm -rf "${CH:?}/$d"
  ln -s "$VOL/cargo/$d" "$CH/$d"
done

# ---- 9. report
echo "CARGO_INCREMENTAL=1" >> "$GENV"
{
  echo "mode=volume"
  echo "wiped=$wiped"
} >> "$OUT"
rm -f "$VOL/.state"
{
  echo "job=${GITHUB_JOB:-}"
  echo "run=${GITHUB_RUN_ID:-}"
  echo "sha=$head"
  echo "event=$GITHUB_EVENT_NAME"
  echo "time=$now"
  echo "wipe=$wiped"
} > "$VOL/.state"
echo "persistent workdir: HEAD=$head wiped=$wiped $(df -h "$VOL" | tail -1)"
