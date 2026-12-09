#!/usr/bin/env bash
# Self-test for scripts/ci/workdir.sh, the persistent PR work directory (restact#367 part b). Run by `make ci-workdir-test` and
# CI's `static` job. Everything lives under a tmpdir: no network, no real /restact-ci.
#
# Interface this test pins for workdir.sh (the design leaves these open):
#   RESTACT_CI_VOLUME            the volume dir (default /restact-ci); the tests point it at a fake
#   RESTACT_CI_TEST_USED_PCT     test hook: overrides the measured used-% of the volume's filesystem
#   outputs                      `mode=volume|cache` and `wiped=none|init|weekly|size` on $GITHUB_OUTPUT
#   the lock                     a background process keeps $VOLUME/.lock open after attach exits
# The volume sits on a different filesystem (/dev/shm) than the workspace ($TMPDIR) when possible:
# the workspace swap must not assume where either lives.
# shellcheck disable=SC2015  # `cond && ok || bad` is the reporting idiom; ok never fails
set -u
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
WORKDIR_SH="${WORKDIR_SH:-$here/workdir.sh}"
fail=0
ok()  { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
check() { # description, then a command
  local d="$1"; shift
  if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi
}

T="$(mktemp -d "${TMPDIR:-/tmp}/workdir-test.XXXXXX")"
VBASE="$T"
if [ -d /dev/shm ] && [ -w /dev/shm ]; then VBASE="$(mktemp -d /dev/shm/workdir-test.XXXXXX)"; fi

kill_holders() { # kill by PID every process of ours holding a fake-volume lock under $1 (no fuser/psmisc in the runner image)
  # One ls pass for all locks, not find: GNU find aborts with a core dump when a process exits while it walks its /proc/<pid>/fd.
  local base pid; base="$(readlink -f "$1")"
  # shellcheck disable=SC2012  # fd names are numbers and the lock paths have no spaces
  while IFS= read -r pid; do
    kill "$pid" 2>/dev/null || true
  done < <(ls -l /proc/[0-9]*/fd 2>/dev/null | awk -v b="$base/" '
    /^\/proc\/[0-9]+\/fd:$/ { split($0, p, "/"); pid = p[3] }
    NF > 2 && $(NF-1) == "->" && index($NF, b) == 1 && $NF ~ /\/\.lock$/ && !seen[pid]++ { print pid }')
}
release_locks() { # free every fake-volume lock (the attach step leaves a background holder) and assert it is free
  local f i
  kill_holders "$VBASE"
  for f in "$VBASE"/*/.lock; do
    [ -e "$f" ] || continue
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
      flock -n "$f" true 2>/dev/null && break
      sleep 0.1
    done
    flock -n "$f" true 2>/dev/null || bad "lock $f still held after its holder was killed"
  done
  for i in $(jobs -p); do kill "$i" 2>/dev/null || true; done
}
cleanup() {
  release_locks
  chmod -R u+rwx "$T" "$VBASE" 2>/dev/null || true
  rm -rf "$T"; [ "$VBASE" = "$T" ] || rm -rf "$VBASE"
}
trap cleanup EXIT

if [ ! -f "$WORKDIR_SH" ]; then
  bad "scripts/ci/workdir.sh does not exist"
  echo "FAILED: workdir.sh is missing (expected until restact#367b is implemented)"
  # Fall through: the static guard below is independent and still reports.
fi

# ---------------------------------------------------------------- fixtures
GIT() { git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false "$@"; }
ORIGIN="$T/origin"
mkdir -p "$ORIGIN/src" "$ORIGIN/examples/js-runner" "$ORIGIN/sdk/rust"
(
  cd "$ORIGIN" || exit 1
  git init -q -b main .
  printf '[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
  printf '[[package]]\nname = "probe"\nversion = "0.1.0"\n' > Cargo.lock
  echo 'fn main() { println!("one"); }' > src/main.rs
  echo 'pub fn other() {}' > src/other.rs
  printf '/target\n/examples/*/target\n/sdk/rust/target\nignored.txt\nnode_modules/\n/.data/\n' > .gitignore
  echo x > examples/js-runner/README
  echo x > sdk/rust/README
  GIT add -A && GIT commit -q -m c1
  echo 'fn main() { println!("two"); }' > src/main.rs
  GIT commit -q -am c2
) || { echo "fixture setup failed"; exit 2; }
C1="$(git -C "$ORIGIN" rev-parse HEAD~1)"
C2="$(git -C "$ORIGIN" rev-parse HEAD)"

N=0
new_run() { # sha -> fresh ephemeral workspace at that commit, fresh GITHUB_* files; sets W, OUT, ENVF, SHA
  N=$((N + 1))
  RUN="$T/run$N"; mkdir -p "$RUN"
  W="$RUN/work/restact"; mkdir -p "$RUN/work"
  git clone -q "file://$ORIGIN" "$W" 2>/dev/null && git -C "$W" checkout -q "$1" 2>/dev/null
  SHA="$1"; OUT="$RUN/output"; ENVF="$RUN/env"; : > "$OUT"; : > "$ENVF"
  # A checkout credential the swap must drop along with the ephemeral clone.
  git -C "$W" config http.https://github.com/.extraheader "AUTHORIZATION: basic SECRET"
}
new_vol() { # -> a fake volume with the marker
  VOL="$VBASE/vol$N$RANDOM"; mkdir -p "$VOL"; : > "$VOL/.restact-ci-volume"
}
attach() { # [args...]; env: EVENT, extra env via ATTACH_ENV array. Sets RC; output to files (no pipes: the lock holder lingers)
  local h="$RUN/home"; mkdir -p "$h/.cargo"
  ( cd "$W" && env -i PATH="$PATH" HOME="$h" RUSTUP_HOME="${RUSTUP_HOME:-$REAL_HOME/.rustup}" \
      CARGO_HOME="$h/.cargo" TMPDIR="$T" \
      GITHUB_EVENT_NAME="${EVENT:-pull_request}" GITHUB_WORKSPACE="$W" GITHUB_SHA="$SHA" \
      GITHUB_OUTPUT="$OUT" GITHUB_ENV="$ENVF" RESTACT_CI_VOLUME="$VOL" "${ATTACH_ENV[@]}" \
      bash "$WORKDIR_SH" attach "$@" ) > "$RUN/log" 2>&1 < /dev/null
  RC=$?
}
REAL_HOME="$HOME"
ATTACH_ENV=()
out() { sed -n "s/^$1=//p" "$OUT" | tail -1; }
mt() { stat -c %.9Y "$1"; }
lock_held() { ! flock -n "$VOL/.lock" true 2>/dev/null; }

have_script=1; [ -f "$WORKDIR_SH" ] || have_script=0
if [ "$have_script" = 0 ]; then
  # Without the script every case would fail identically; run one representative attach so the
  # failure output names the missing file, then go straight to the static guard.
  new_run "$C1"; new_vol; attach
  bad "attach could not run (rc=$RC): $(head -c 200 "$RUN/log")"
fi

if [ "$have_script" = 1 ]; then

# ---------------------------------------------------------------- not a PR
new_run "$C1"; new_vol; EVENT=push attach
[ "$RC" = 1 ] && ok "non-PR event exits 1" || bad "non-PR event exits 1 (rc=$RC)"
[ ! -L "$W" ] && [ ! -e "$VOL/ws" ] && [ ! -e "$VOL/.state" ] && ok "non-PR touches neither workspace nor volume" || bad "non-PR touches neither workspace nor volume"
new_run "$C1"; new_vol; EVENT=workflow_dispatch attach
[ "$RC" = 1 ] && ok "workflow_dispatch exits 1" || bad "workflow_dispatch exits 1 (rc=$RC)"
EVENT=

# ---------------------------------------------------------------- cold-boot preconditions (ruling 4)
new_run "$C1"; new_vol; mkdir -p "$RUN/home/.cache/restactd"; mkdir -p "$RUN/home"
# attach() creates $h/.cargo only; the cache dir above sits in the same fake HOME.
attach
[ "$RC" = 1 ] && [ ! -L "$W" ] && ok "pre-existing \$HOME/.cache/restactd fails the job" || bad "pre-existing \$HOME/.cache/restactd fails the job (rc=$RC)"
new_run "$C1"; new_vol; mkdir -p "$RUN/xdg/restactd"; ATTACH_ENV=(XDG_CACHE_HOME="$RUN/xdg"); attach
[ "$RC" = 1 ] && ok "pre-existing \$XDG_CACHE_HOME/restactd fails the job" || bad "pre-existing \$XDG_CACHE_HOME/restactd fails the job (rc=$RC)"
new_run "$C1"; new_vol; ATTACH_ENV=(RESTACT_COMPILE_CACHE_DIR="$RUN/cc"); attach
[ "$RC" = 1 ] && ok "RESTACT_COMPILE_CACHE_DIR set fails the job" || bad "RESTACT_COMPILE_CACHE_DIR set fails the job (rc=$RC)"
ATTACH_ENV=()

# ---------------------------------------------------------------- fallback is total and correct
no_pointing_into_vol() { # the pod's cargo home must not be left pointing into the volume after a fallback
  local x; for x in registry git; do
    case "$(readlink "$RUN/home/.cargo/$x" 2>/dev/null)" in "$VOL"/*) return 1 ;; esac
  done
}
workspace_intact() { # a fallback must leave the ephemeral checkout exactly as checkout made it
  [ ! -L "$W" ] && [ -d "$W" ] && [ -d "$W/.git" ] && [ -f "$W/Cargo.toml" ] && [ -f "$W/src/main.rs" ] && [ -f "$W/src/other.rs" ] \
    && [ -z "$(git -C "$W" status --porcelain 2>&1)" ]
}
expect_cache() { # description
  local nmode; nmode="$(grep -c '^mode=' "$OUT")"
  if [ "$RC" = 0 ] && [ "$(out mode)" = cache ] && [ "$nmode" = 1 ] && workspace_intact && no_pointing_into_vol; then
    ok "$1"
  else bad "$1 (rc=$RC mode='$(out mode)' mode-lines=$nmode intact=$(workspace_intact && echo y || echo n) cargo-clean=$(no_pointing_into_vol && echo y || echo n))"; fi
}
lock_free_after_fallback() { # the fallback must kill the WHOLE lock holder, not just a wrapper subshell
  local i; for i in 1 2 3 4 5 6 7 8 9 10; do lock_held || break; sleep 0.1; done
  lock_held && bad "$1: lock still held after the fallback exited" || ok "$1: lock released by the fallback"
}
new_run "$C1"; new_vol; rm -f "$VOL/.restact-ci-volume"; attach
expect_cache "no marker -> mode=cache, workspace untouched, exit 0"
[ ! -e "$VOL/ws" ] && ok "no marker: nothing written to the volume" || bad "no marker: nothing written to the volume"

if [ "$(id -u)" != 0 ]; then
  new_run "$C1"; new_vol; chmod 555 "$VOL"; attach; chmod 755 "$VOL"
  expect_cache "unwritable volume -> mode=cache"
else echo "skip unwritable-volume case (root)"; fi

new_run "$C1"; new_vol; echo "$(( $(date +%s) - 100 ))" > "$VOL/EPOCH"; mkdir -p "$VOL/ws"  # wallclock-ok: stamps the volume EPOCH file, a wall-clock timestamp the script under test compares
( exec 9>"$VOL/.lock"; flock -n 9 && exec sleep 60 ) &
holder=$!; sleep 0.3
attach --weekly-wipe
expect_cache "held lock -> mode=cache"
[ -d "$VOL/ws" ] && ok "held lock: a busy volume is not wiped or modified" || bad "held lock: a busy volume is not wiped or modified"
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null

# ---------------------------------------------------------------- first use
new_run "$C1"; new_vol; : > "$VOL/canary"
attach
[ "$RC" = 0 ] && [ "$(out mode)" = volume ] && ok "first use attaches (mode=volume)" || bad "first use attaches (rc=$RC mode='$(out mode)'): $(tail -3 "$RUN/log")"
[ -s "$VOL/EPOCH" ] && [ -e "$VOL/canary" ] && ok "first use writes EPOCH and does not wipe" || bad "first use writes EPOCH and does not wipe"
case "$(out wiped)" in none|init) ok "first use reports wiped=$(out wiped)";; *) bad "first use reports wiped=none|init (got '$(out wiped)')";; esac
lock_held && ok "the job keeps the volume lock after attach exits" || bad "the job keeps the volume lock after attach exits"
git -C "$VOL/ws" remote | grep -q . && bad "persistent clone has no remote" || ok "persistent clone has no remote"
grep -rq SECRET "$VOL/ws/.git/config" && bad "checkout credential did not reach the volume" || ok "checkout credential did not reach the volume"
[ "$(git -C "$VOL/ws" rev-parse HEAD)" = "$C1" ] && ok "volume checkout is at the job's commit" || bad "volume checkout is at the job's commit"
grep -q '^CARGO_INCREMENTAL=1$' "$ENVF" && ok "PR volume mode sets CARGO_INCREMENTAL=1 in GITHUB_ENV" || bad "PR volume mode sets CARGO_INCREMENTAL=1 in GITHUB_ENV"

# ---------------------------------------------------------------- swap
[ -L "$W" ] && [ "$(readlink "$W")" = "$VOL/ws" ] && ok "workspace is a symlink to the volume checkout" || bad "workspace is a symlink to <volume>/ws"
[ ! -e "$W.eph" ] && ok "the ephemeral copy is gone" || bad "the ephemeral copy is gone"
[ -f "$W/src/main.rs" ] && ok "workspace content reachable through the symlink" || bad "workspace content reachable through the symlink"
# Registry/git caches live on the volume; rustup proxies stay in the pod.
[ -L "$RUN/home/.cargo/registry" ] && [ "$(readlink "$RUN/home/.cargo/registry")" = "$VOL/cargo/registry" ] \
  && [ -L "$RUN/home/.cargo/git" ] && [ "$(readlink "$RUN/home/.cargo/git")" = "$VOL/cargo/git" ] \
  && ok "HOME/.cargo/{registry,git} point at the volume" || bad "HOME/.cargo/{registry,git} point at the volume"
release_locks

# ---------------------------------------------------------------- weekly wipe
wipe_case() { # description, epoch age seconds, args, expect-wiped(0/1)
  new_run "$C1"; new_vol; : > "$VOL/canary"; echo "$(( $(date +%s) - $2 ))" > "$VOL/EPOCH"  # wallclock-ok: stamps the volume EPOCH file, a wall-clock timestamp the script under test compares
  local before; before="$(cat "$VOL/EPOCH")"
  attach ${3:+"$3"}
  if [ "$4" = 1 ]; then
    [ "$RC" = 0 ] && [ ! -e "$VOL/canary" ] && [ "$(out wiped)" = weekly ] && [ -e "$VOL/.lock" ] && [ -e "$VOL/.restact-ci-volume" ] \
      && [ "$(cat "$VOL/EPOCH")" -gt "$before" ] && [ "$(out mode)" = volume ] && ok "$1" || bad "$1 (rc=$RC wiped='$(out wiped)')"
  else
    [ "$RC" = 0 ] && [ -e "$VOL/canary" ] && [ "$(out wiped)" = none ] && [ "$(cat "$VOL/EPOCH")" = "$before" ] && ok "$1" || bad "$1 (rc=$RC wiped='$(out wiped)')"
  fi
  release_locks
}
wipe_case "EPOCH 8 days old + --weekly-wipe wipes (keeps .lock and marker, resets EPOCH)" 691200 --weekly-wipe 1
wipe_case "EPOCH 8 days old without --weekly-wipe does not wipe" 691200 "" 0
wipe_case "EPOCH 6 days old + --weekly-wipe does not wipe" 518400 --weekly-wipe 0

# ---------------------------------------------------------------- size cap
size_case() { # description, pct, expect(0/1), args
  new_run "$C1"; new_vol; : > "$VOL/canary"; date +%s > "$VOL/EPOCH"  # wallclock-ok: stamps the volume EPOCH file, a wall-clock timestamp the script under test compares
  ATTACH_ENV=(RESTACT_CI_TEST_USED_PCT="$2"); attach ${4:+"$4"}; ATTACH_ENV=()
  if [ "$3" = 1 ]; then
    [ "$RC" = 0 ] && [ ! -e "$VOL/canary" ] && [ "$(out wiped)" = size ] && ok "$1" || bad "$1 (rc=$RC wiped='$(out wiped)')"
  else
    [ "$RC" = 0 ] && [ -e "$VOL/canary" ] && [ "$(out wiped)" = none ] && ok "$1" || bad "$1 (rc=$RC wiped='$(out wiped)')"
  fi
  release_locks
}
size_case "80% used wipes in any job (no flag)" 80 1 ""
size_case "79% used does not wipe" 79 0 ""

# ---------------------------------------------------------------- sync keeps mtimes of unchanged files
new_run "$C1"; new_vol; attach; release_locks
# (No backdating: touching files behind git's back makes the index stat-dirty and git rewrites them.)
m_other="$(mt "$VOL/ws/src/other.rs")"; m_main="$(mt "$VOL/ws/src/main.rs")"; sleep 0.2
new_run "$C2"; attach; release_locks
[ "$RC" = 0 ] && [ "$(git -C "$VOL/ws" rev-parse HEAD)" = "$C2" ] && ok "second job syncs to the new commit" || bad "second job syncs to the new commit (rc=$RC)"
[ "$(mt "$VOL/ws/src/other.rs")" = "$m_other" ] && ok "unchanged file keeps its mtime" || bad "unchanged file keeps its mtime"
[ "$(mt "$VOL/ws/src/main.rs")" != "$m_main" ] && ok "changed file gets a new mtime" || bad "changed file gets a new mtime"

# ---------------------------------------------------------------- clean and scrub
new_run "$C1"; new_vol; attach; release_locks
P="$VOL/ws"
OUTSIDE="$RUN/outside"; mkdir -p "$OUTSIDE"; echo keep > "$OUTSIDE/sentinel"
(
  cd "$P" || exit 1
  # untracked / ignored droppings outside the target roots
  echo j > junk.txt; echo i > ignored.txt; mkdir -p .data node_modules host; echo d > .data/x; echo m > node_modules/m
  echo p > default.profraw; : > host/stray.cwasm
  : > .git/index.lock
  # target/ : kept roots and droppings
  mkdir -p target/debug/.fingerprint/probe-1 target/debug/deps target/debug/incremental/probe-1 target/debug/build/b \
           target/release/.fingerprint/probe-2 target/release/deps \
           target/test-compile-cache target/tmp target/check-unsafe-selftest target/odd-dir
  : > target/CACHEDIR.TAG; : > target/.rustc_info.json; : > target/check-unsafe-selftest/CACHEDIR.TAG
  : > target/debug/restactd; : > target/debug/restactd.d; : > target/debug/.cargo-lock; : > target/debug/libx.rlib
  : > target/debug/deps/libprobe.rlib; : > target/debug/.fingerprint/probe-1/dep-bin-probe
  : > target/debug/incremental/probe-1/state; : > target/debug/build/b/out
  : > target/release/restactd; : > target/release/deps/y.rlib
  : > target/test-compile-cache/a.cwasm; : > target/tmp/t; : > target/loose-file; : > target/odd-dir/f
  : > target/debug/deps/stale.cwasm
  # example target root with a wasm uplift
  mkdir -p examples/js-runner/target/wasm32-wasip2/release/.fingerprint/r examples/js-runner/target/wasm32-wasip2/release/deps
  : > examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
  : > examples/js-runner/target/wasm32-wasip2/release/deps/z.rlib
  : > examples/js-runner/target/CACHEDIR.TAG
  # the wasm-runner harness's nested target roots (two and three levels down)
  for n in examples/wasm-runner/harness examples/wasm-runner/harness/fixtures/probe examples/wasm-runner/harness/fixtures/object-get; do
    mkdir -p "$n/target/debug/.fingerprint/h" "$n/target/debug/deps"; : > "$n/target/debug/deps/h.rlib"; : > "$n/target/CACHEDIR.TAG"
  done
  # sdk target root that is a symlink to somewhere else: must be removed, never followed
  ln -s "$OUTSIDE" sdk/rust/target
)
new_run "$C1"; attach; release_locks
[ "$RC" = 0 ] && [ "$(out mode)" = volume ] && ok "re-attach over a dirty tree succeeds" || bad "re-attach over a dirty tree succeeds (rc=$RC): $(tail -3 "$RUN/log")"
gone() { [ ! -e "$P/$1" ] && [ ! -L "$P/$1" ]; }
kept() { [ -e "$P/$1" ]; }
for f in junk.txt ignored.txt .data node_modules default.profraw host/stray.cwasm .git/index.lock; do
  gone "$f" && ok "removed untracked/ignored: $f" || bad "removed untracked/ignored: $f"
done
for f in target target/debug/deps/libprobe.rlib target/debug/.fingerprint/probe-1/dep-bin-probe target/debug/incremental/probe-1/state \
         target/debug/build/b/out target/release/deps/y.rlib target/CACHEDIR.TAG target/.rustc_info.json target/check-unsafe-selftest/CACHEDIR.TAG \
         examples/js-runner/target/wasm32-wasip2/release/deps/z.rlib examples/js-runner/target/CACHEDIR.TAG \
         examples/wasm-runner/harness/target/debug/deps/h.rlib examples/wasm-runner/harness/target/CACHEDIR.TAG \
         examples/wasm-runner/harness/fixtures/probe/target/debug/deps/h.rlib \
         examples/wasm-runner/harness/fixtures/object-get/target/debug/deps/h.rlib; do
  kept "$f" && ok "kept build state: $f" || bad "kept build state: $f"
done
for f in target/debug/restactd target/debug/restactd.d target/debug/.cargo-lock target/debug/libx.rlib target/release/restactd \
         examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm; do
  gone "$f" && ok "scrubbed uplifted artifact: $f" || bad "scrubbed uplifted artifact: $f"
done
[ -d "$P/target/tmp" ] && [ -z "$(ls -A "$P/target/tmp")" ] \
  && ok "target/tmp is present and empty" || bad "target/tmp is present and empty"
for f in target/test-compile-cache target/tmp/t target/loose-file target/odd-dir target/debug/deps/stale.cwasm; do
  gone "$f" && ok "scrubbed cache/dropping: $f" || bad "scrubbed cache/dropping: $f"
done
[ -z "$(find "$P" -name '*.cwasm' -print -quit)" ] && [ -z "$(find "$P" -name test-compile-cache -print -quit)" ] \
  && ok "no *.cwasm or test-compile-cache anywhere" || bad "no *.cwasm or test-compile-cache anywhere"
[ ! -L "$P/sdk/rust/target" ] && [ "$(cat "$OUTSIDE/sentinel" 2>/dev/null)" = keep ] \
  && ok "a symlinked target root is removed without following it" || bad "a symlinked target root is removed without following it"
if [ -d "$P/sdk/rust/target" ]; then bad "symlinked target root is not replaced by anything the job did not build"; fi

# ---------------------------------------------------------------- cargo freshness on a tiny crate
if command -v cargo >/dev/null 2>&1; then
  build() { ( cd "$W" && env -i PATH="$PATH" HOME="$RUN/home" RUSTUP_HOME="$REAL_HOME/.rustup" CARGO_HOME="$RUN/home/.cargo" \
      CARGO_INCREMENTAL=1 cargo build --offline ) > "$RUN/build.log" 2>&1; }
  new_run "$C1"; new_vol; attach; release_locks
  if [ "$(out mode)" = volume ]; then
    build
    grep -q 'Compiling probe' "$RUN/build.log" && ok "cold build compiles the crate" || bad "cold build compiles the crate: $(tail -3 "$RUN/build.log")"
    new_run "$C1"; attach; release_locks
    build
    if ! grep -q 'Compiling' "$RUN/build.log" && [ -x "$VOL/ws/target/debug/probe" ]; then
      ok "same commit, new job: no Compiling, uplifted binary re-linked"
    else bad "same commit, new job: no Compiling, uplifted binary re-linked: $(cat "$RUN/build.log")"; fi
    new_run "$C2"; attach; release_locks
    build
    grep -q 'Compiling probe' "$RUN/build.log" && ok "a source change recompiles" || bad "a source change recompiles"
  else bad "freshness case needs a successful attach (mode='$(out mode)')"; fi
else echo "skip cargo freshness (no cargo)"; fi

# ---------------------------------------------------------------- errors during prep fall back (never exit 1)
primed() { new_run "$C1"; new_vol; attach; release_locks; P="$VOL/ws"; new_run "$1"; }  # ws exists; sets up the next job
new_run "$C1"; new_vol; mkdir -p "$VOL/EPOCH"; attach
expect_cache "EPOCH that is a directory -> fallback, exit 0"
lock_free_after_fallback "EPOCH directory"
release_locks

if [ "$(id -u)" != 0 ]; then
  primed "$C1"; mkdir -p "$P/target/debug/.fingerprint/x" "$P/target/odd/sub"; : > "$P/target/odd/sub/f"; chmod 000 "$P/target/odd"
  attach; chmod 755 "$P/target/odd" 2>/dev/null
  expect_cache "an unremovable path under a target root -> fallback, exit 0, workspace intact"
  lock_free_after_fallback "unremovable path"
  no_pointing_into_vol && ok "prep error: cargo home not left pointing into the volume" || bad "prep error: cargo home not left pointing into the volume"
  release_locks

  # failed swap: the workspace's parent is read-only, so mv fails after every earlier step succeeded
  new_run "$C1"; new_vol; chmod 555 "$RUN/work"; attach; chmod 755 "$RUN/work"
  expect_cache "failed workspace swap -> fallback, exit 0"
  no_pointing_into_vol && ok "failed swap: ~/.cargo/{registry,git} not left pointing into the volume" || bad "failed swap: ~/.cargo/{registry,git} not left pointing into the volume"
  release_locks
else echo "skip prep-error and failed-swap cases (root)"; fi

# ---------------------------------------------------------------- failure after the commit point is loud
new_run "$C1"; new_vol; mkdir -p "$RUN/envdir"; ENVF="$RUN/envdir"; attach
if [ "$RC" != 0 ] && [ -L "$W" ] && ! grep -q '^mode=cache' "$OUT"; then ok "a failure after the swap exits non-zero and never reports mode=cache"
else bad "a failure after the swap exits non-zero and never reports mode=cache (rc=$RC symlink=$([ -L "$W" ] && echo y || echo n) mode='$(out mode)')"; fi
release_locks

# ---------------------------------------------------------------- corrupt persistent repo
corrupt_case() { # description, then a command run in $P
  primed "$C2"; ( cd "$P" && "$@" ) 2>/dev/null
  attach
  if [ "$RC" = 0 ] && { [ "$(out mode)" = cache ] || { [ "$(out mode)" = volume ] && [ "$(git -C "$VOL/ws" rev-parse HEAD)" = "$C2" ]; }; }; then
    ok "corrupt ws/.git ($DESC) -> re-init or fallback"
  else bad "corrupt ws/.git ($DESC) -> re-init or fallback (rc=$RC mode='$(out mode)')"; fi
  release_locks
}
DESC="garbage HEAD";    corrupt_case sh -c 'echo garbage > .git/HEAD'
DESC="garbage config";  corrupt_case sh -c 'echo "[broken" > .git/config'
DESC="trashed objects"; corrupt_case sh -c 'find .git/objects -type f -exec truncate -s0 {} +; : > .git/index'

# ---------------------------------------------------------------- the HEAD check has teeth
new_run "$C1"; new_vol; SHA="$C2"; attach
expect_cache "GITHUB_SHA that is not the checkout's commit -> fallback"
release_locks

# ---------------------------------------------------------------- the volume is untrusted input
new_run "$C1"; new_vol; echo precious > "$RUN/victim"; ln -s "$RUN/victim" "$VOL/.lock"; attach
[ "$(cat "$RUN/victim")" = precious ] && ok ".lock symlinked outside the volume: the target file is untouched" || bad ".lock symlinked outside the volume: the target file is untouched"
[ "$RC" = 0 ] && ok ".lock symlink: exit 0 (fallback or recreated lock)" || bad ".lock symlink: exit 0 (rc=$RC)"
release_locks; rm -f "$VOL/.lock"

primed "$C2"
mkdir -p "$P/.git/hooks"
for h in post-checkout post-merge reference-transaction; do
  printf '#!/bin/sh\ntouch "%s/hook-%s"\n' "$T" "$h" > "$P/.git/hooks/$h"; chmod +x "$P/.git/hooks/$h"
done
printf '[core]\n\tfsmonitor = touch %s/hook-fsmonitor\n\thooksPath = %s/.git/hooks\n' "$T" "$P" >> "$P/.git/config"
attach
ls "$T"/hook-* >/dev/null 2>&1 && bad "planted git hooks/fsmonitor in the volume ran: $(printf '%s ' "$T"/hook-*)" || ok "planted git hooks and core.fsmonitor in the volume never run"
[ "$RC" = 0 ] && ok "planted hooks: exit 0" || bad "planted hooks: exit 0 (rc=$RC)"
release_locks

poison_case() { # description, then commands run in $P to plant poison before the job at $C2
  primed "$C2"; ( cd "$P" && "$@" ) >/dev/null 2>&1
  attach
  if [ "$RC" != 0 ]; then bad "$DESC: exit 0 (rc=$RC)"; release_locks; return; fi
  if [ "$(out mode)" = cache ]; then ok "$DESC -> fallback"; release_locks; return; fi
  local f diffs=""
  for f in Cargo.toml Cargo.lock src/main.rs src/other.rs .gitignore; do
    git -C "$ORIGIN" show "$C2:$f" 2>/dev/null | cmp -s - "$VOL/ws/$f" || diffs="$diffs $f"
  done
  [ -z "$diffs" ] && ok "$DESC -> tree matches the PR" || bad "$DESC -> mode=volume with poisoned content:$diffs"
  release_locks
}
DESC="skip-worktree tracked file poisoned"; poison_case sh -c 'git update-index --skip-worktree src/other.rs; echo POISON > src/other.rs'
DESC="assume-unchanged tracked file poisoned"; poison_case sh -c 'git update-index --assume-unchanged Cargo.lock; echo POISON > Cargo.lock'
DESC="plain modified tracked file"; poison_case sh -c 'echo POISON > Cargo.toml'

# ---------------------------------------------------------------- wipe is restartable
if [ "$(id -u)" != 0 ]; then
  new_run "$C1"; new_vol; attach; release_locks
  echo "$(( $(date +%s) - 691200 ))" > "$VOL/EPOCH"; before="$(cat "$VOL/EPOCH")"  # wallclock-ok: stamps the volume EPOCH file, a wall-clock timestamp the script under test compares
  mkdir -p "$VOL/stuck/sub"; : > "$VOL/stuck/sub/f"; chmod 000 "$VOL/stuck"   # the wipe cannot finish
  new_run "$C1"; attach --weekly-wipe
  chmod 755 "$VOL/stuck"
  expect_cache "a wipe that cannot finish -> fallback"
  [ "$(cat "$VOL/EPOCH" 2>/dev/null)" = "$before" ] && ok "an unfinished wipe leaves EPOCH old (deleted last, so the next job retries)" || bad "an unfinished wipe leaves EPOCH old (got '$(cat "$VOL/EPOCH" 2>/dev/null)')"
  release_locks
  new_run "$C1"; attach --weekly-wipe
  [ "$RC" = 0 ] && [ "$(out wiped)" = weekly ] && [ ! -e "$VOL/stuck" ] && ok "the next job completes the wipe" || bad "the next job completes the wipe (rc=$RC wiped='$(out wiped)')"
  release_locks
fi
# What a correctly ordered, cancelled wipe leaves: leftovers plus the old EPOCH. The next job wipes.
new_run "$C1"; new_vol; : > "$VOL/leftover"; echo "$(( $(date +%s) - 691200 ))" > "$VOL/EPOCH"  # wallclock-ok: stamps the volume EPOCH file, a wall-clock timestamp the script under test compares
attach --weekly-wipe
[ "$(out wiped)" = weekly ] && [ ! -e "$VOL/leftover" ] && ok "old EPOCH with leftovers -> the wipe runs again" || bad "old EPOCH with leftovers -> the wipe runs again"
release_locks

# ---------------------------------------------------------------- unparseable usage reading
new_run "$C1"; new_vol; : > "$VOL/canary"; date +%s > "$VOL/EPOCH"  # wallclock-ok: stamps the volume EPOCH file, a wall-clock timestamp the script under test compares
ATTACH_ENV=(RESTACT_CI_TEST_USED_PCT=garbage); attach; ATTACH_ENV=()
expect_cache "unparseable used-% -> fallback to cache, not a silent no-wipe"
lock_free_after_fallback "unparseable used-%"
[ -e "$VOL/canary" ] && ok "unparseable used-%: nothing wiped" || bad "unparseable used-%: nothing wiped"
release_locks

fi # have_script

# ---------------------------------------------------------------- static guard on ci.yml
python3 -I - "$repo" <<'PY' || fail=1
import re, sys, subprocess, pathlib
import yaml
repo = pathlib.Path(sys.argv[1])
wf = yaml.safe_load((repo / ".github/workflows/ci.yml").read_text())
errs = []
def norm(s): return re.sub(r"\s+", " ", str(s).replace("${{", "").replace("}}", "")).strip()
heavy = {n: j for n, j in wf["jobs"].items() if "arc-restact" in str(j.get("runs-on"))}
want = {"lint-test", "gate", "suites-host", "suites-lanes", "postgres", "otel", "wasm-runner"}
if set(heavy) != want:
    errs.append(f"arc-restact jobs are {sorted(heavy)}, expected {sorted(want)}")
for n, j in wf["jobs"].items():
    steps = j.get("steps", [])
    att = [i for i, s in enumerate(steps) if "workdir.sh" in str(s.get("run", ""))]
    if n not in heavy:
        if att: errs.append(f"{n}: only arc-restact jobs may attach the persistent workdir")
        continue
    co = [i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/checkout")]
    rc = [i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("Swatinem/rust-cache")]
    if len(att) != 1 or not co or not rc:
        errs.append(f"{n}: needs exactly one workdir.sh step plus checkout and rust-cache (attach={att} checkout={co} cache={rc})"); continue
    a, s = att[0], steps[att[0]]
    if not (co[0] < a < rc[0]): errs.append(f"{n}: order must be checkout < attach < rust-cache")
    cond = norm(s.get("if", ""))
    clauses = [c.strip() for c in cond.split("&&")]
    ev = [c for c in clauses if "github.event_name" in c]
    bad_if = (not cond or "||" in cond or ev != ["github.event_name == 'pull_request'"]
              or any(("github.ref" in c or "refs/heads" in c or re.search(r"\bpush\b", c)
                      or "workflow_dispatch" in c) for c in clauses))
    if bad_if:
        errs.append(f"{n}: attach step if: must AND github.event_name == 'pull_request' and name no push/main/ref/OR (got {cond!r})")
    if "runner.environment == 'self-hosted'" not in clauses: errs.append(f"{n}: attach step must require runner.environment == 'self-hosted'")
    if "dependabot" not in cond: errs.append(f"{n}: attach step must exclude dependabot PRs")
    if "attach" not in str(s["run"]): errs.append(f"{n}: step must run `workdir.sh attach`")
    if s.get("id") != "ws": errs.append(f"{n}: attach step must have id: ws")
    if ("--weekly-wipe" in str(s["run"])) != (n == "lint-test"):
        errs.append(f"{n}: --weekly-wipe belongs to lint-test and only lint-test")
    c = steps[rc[0]]
    if norm(c.get("if", "")) != "steps.ws.outputs.mode != 'volume' && github.event_name != 'schedule'":
        errs.append(f"{n}: rust-cache must carry if: steps.ws.outputs.mode != 'volume' && github.event_name != 'schedule' (got {c.get('if')!r})")
    if "save-if" not in (c.get("with") or {}):
        errs.append(f"{n}: rust-cache must keep its save-if (main-only save)")
if int(wf["jobs"]["lint-test"].get("timeout-minutes", 0)) < 30:
    errs.append("lint-test timeout-minutes must be at least 30 (the weekly cold run)")
tracked = subprocess.run(["git", "-C", str(repo), "ls-files"], capture_output=True, text=True, check=True).stdout.split()
allowed = {"scripts/ci/workdir.sh", "scripts/ci/test-workdir.sh"}
for f in tracked:
    p = repo / f
    if f in allowed or not p.is_file() or f.startswith((".superpowers/", ".claude/")): continue  # internal-refs:allow (untracked agent dirs)
    try: txt = p.read_text()
    except Exception: continue
    if f == ".github/workflows/ci.yml":  # a header comment may name the volume; code may not
        txt = "\n".join(re.sub(r"(^|\s)#.*", "", l) for l in txt.splitlines())
    if "/restact-ci" in txt: errs.append(f"{f}: /restact-ci may appear only in workdir.sh and its test")
for e in errs: print("FAIL static guard:", e)
if not errs: print("ok   static guard: seven arc-restact jobs gated, rust-cache conditioned, /restact-ci confined")
sys.exit(1 if errs else 0)
PY

if [ "$fail" = 0 ]; then echo "all workdir checks passed"; else echo "workdir checks FAILED"; exit 1; fi
