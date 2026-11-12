#!/usr/bin/env bash
# Smoke-test a REAL restactd release tarball (and optionally the conformance tarball), release.md 9.5.
#   smoke.sh <restactd tarball> --flavour slim|full [--commit HEX] [<conformance tarball>]
# Exit 0: every check passed. 1: a check failed. 2: usage error (also a busy port).
# Extracts to a scratch prefix and runs bin/restactd from a cwd that is neither the repo nor the prefix,
# bound to 127.0.0.1:$RESTACT_TEST_PORT (default 9351). Checks:
#   --version: the version token equals the tarball's, commit= is 7 lowercase hex (equal to --commit when given; a *-dev
#     version is exempt from the format), features=none|openbao,otel,postgres, runner tokens
#     equal the shipped SHA256SUMS; boot: layout line `installed`, both tiers on with
#     `(pin: this release build)`, /healthz, /readyz, a JavaScript and a Python verb deploy and invoke;
#   a tampered runner: `javascript: off` and a JavaScript deploy gets 415;
#   RESTACT_DATABASE_URL: slim refuses naming restactd-full, full tries to connect (the driver is in);
#   slim on Linux: ldd lists no libpq or ssl; the conformance tarball passes in-process and under
#   RESTACT_ISOLATION=process.
# A `*-dev` tarball (built without RESTACT_RELEASE_VERSION) reports the version token `dev`; a `X.Y.Z-nightly.D[.N]` one
# reports X.Y.Z, the crate version it was stamped with.
# Portable to macOS: bash 3.2, POSIX tools, sha256 through python3, never pkill: only the pids started here are killed.
set -u
# Resolved before any cd: build-target.sh passes a relative $0.
src_root="$(cd "$(dirname "$0")/../.." && pwd)"

usage() { echo "usage: smoke.sh <restactd tarball> --flavour slim|full [--commit HEX] [<conformance tarball>]" >&2; exit 2; }
tarball=""; conf=""; flavour=""; want_commit=""
while [ $# -gt 0 ]; do
  case "$1" in
    --flavour) [ $# -ge 2 ] || usage; flavour="$2"; shift 2 ;;
    --commit) [ $# -ge 2 ] || usage; want_commit="$2"; shift 2 ;;
    -*) usage ;;
    *) if [ -z "$tarball" ]; then tarball="$1"; elif [ -z "$conf" ]; then conf="$1"; else usage; fi; shift ;;
  esac
done
case "$flavour" in slim|full) ;; *) usage ;; esac
[ -n "$tarball" ] && [ -f "$tarball" ] || { echo "smoke: restactd tarball not found: ${tarball:-(none)}" >&2; exit 2; }
if [ -n "$conf" ] && [ ! -f "$conf" ]; then echo "smoke: conformance tarball not found: $conf" >&2; exit 2; fi
command -v curl >/dev/null 2>&1 || { echo "smoke: curl is required" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "smoke: python3 is required" >&2; exit 2; }

# The suite's own environment must not leak into the host under test.
PORT="${RESTACT_TEST_PORT:-9351}"
for v in $(env | sed -n 's/^\(RESTACT_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$v"; done
BASE="http://127.0.0.1:$PORT"

work="$(mktemp -d "${TMPDIR:-/tmp}/restact-smoke.XXXXXX")" || exit 2
pids=""
cleanup() {
  for p in $pids; do kill "$p" 2>/dev/null; done
  for p in $pids; do wait "$p" 2>/dev/null; done
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

fails=0
is()   { [ "$1" = "$2" ]; }
ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; fails=$((fails + 1)); }
chk()  { if [ "$1" = 0 ]; then ok "$2"; else bad "$2"; fi; }
sha256_of() { python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"; }

if curl -s -o /dev/null --max-time 2 "$BASE/healthz" 2>/dev/null; then
  echo "smoke: something already answers on $BASE; set RESTACT_TEST_PORT to a free port" >&2; exit 2
fi

ex="$work/ex"; mkdir -p "$ex" "$work/cwd"
tar -xzf "$tarball" -C "$ex" || { echo "smoke: cannot extract $tarball" >&2; exit 2; }
top="$(ls "$ex")"
# The release version comes from the top directory, restactd[-full]-vX.Y.Z-<target> (the tarball's own name may be anything).
version="$(printf '%s\n' "$top" | sed -E 's/^restactd(-full)?-v(.+)-(x86_64|aarch64)-.*$/\2/')"
if [ "$version" = "$top" ] || [ -z "$version" ]; then echo "smoke: top directory $top is not restactd[-full]-vX.Y.Z-<target>" >&2; exit 2; fi
case "$flavour:$top" in slim:restactd-full-*|full:restactd-v*) echo "smoke: --flavour $flavour does not match $top" >&2; exit 2 ;; esac
prefix="$ex/$top"
bin="$prefix/bin/restactd"
[ -x "$bin" ] || { echo "smoke: $top has no executable bin/restactd" >&2; exit 2; }
cd "$work/cwd" || exit 2

# ---- --version -----------------------------------------------------------------------------------
vline="$("$bin" --version 2>&1)"
echo "version line: $vline"
vtok="$(printf '%s\n' "$vline" | awk '{print $2}')"
want_tok="$version"
nightly_re='^[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}(\.[1-9][0-9]*)?$'
case "$version" in *-dev) want_tok=dev ;; esac
if [[ "$version" =~ $nightly_re ]]; then want_tok="${version%%-nightly.*}"; fi
if [ "$vtok" = "$want_tok" ]; then ok "version token is $want_tok"; else bad "version token '$vtok' differs from the tarball's $version (want $want_tok)"; fi
got_commit="$(printf '%s\n' "$vline" | tr ' ' '\n' | sed -n 's/^commit=//p')"
case "$version" in
  *-dev) ok "commit=$got_commit (a -dev build: format not checked)" ;;
  *) if printf '%s\n' "$got_commit" | grep -Eq '^[0-9a-f]{7}$'; then ok "commit=$got_commit is 7 lowercase hex"; else bad "commit='$got_commit' is not 7 lowercase hex"; fi ;;
esac
if [ -n "$want_commit" ]; then
  if [ "$got_commit" = "$want_commit" ]; then ok "commit equals the expected $want_commit"; else bad "commit='$got_commit' differs from the expected $want_commit"; fi
fi
case "$flavour" in slim) want_feat=none ;; full) want_feat=openbao,otel,postgres ;; esac
got_feat="$(printf '%s\n' "$vline" | tr ' ' '\n' | sed -n 's/^features=//p')"
if [ "$got_feat" = "$want_feat" ]; then ok "features=$want_feat"; else bad "features=$got_feat, want $want_feat for the $flavour flavour"; fi
runners="$prefix/share/restactd/runners"
for t in js py; do
  tok="$(printf '%s\n' "$vline" | tr ' ' '\n' | sed -n "s/^$t-runner=//p")"
  file="${t}_runner.wasm"
  if [ ! -f "$runners/$file" ]; then bad "runner $file is not in the tarball"; continue; fi
  if [ -z "$tok" ]; then bad "--version carries no $t-runner= token: the build is not stamped with its runners"; continue; fi
  [ "$tok" = "$(sha256_of "$runners/$file")" ] && ok "$t-runner token equals the shipped $file" || bad "$t-runner token differs from the shipped $file"
done

# ---- host helpers --------------------------------------------------------------------------------
cur=""; curlog=""
# start_host LOGNAME PREFIX [VAR=value...]: boots PREFIX/bin/restactd on $PORT from the neutral cwd. Sets cur (pid), curlog.
start_host() {
  local name="$1" pre="$2"; shift 2
  curlog="$work/$name.log"
  local data="$work/data-$name"; mkdir -p "$data"
  ( cd "$work/cwd" && exec env RESTACT_BIND="127.0.0.1:$PORT" RESTACT_DATA_DIR="$data" "$@" "$pre/bin/restactd" ) >"$curlog" 2>&1 &
  cur=$!
  pids="$pids $cur"
}
# wait_ready: 0 once /healthz answers, 1 if the host exits or 300 s pass.
wait_ready() {
  local i=0
  while [ $i -lt 3000 ]; do
    if curl -sf --max-time 2 "$BASE/healthz" >/dev/null 2>&1; then return 0; fi
    kill -0 "$cur" 2>/dev/null || return 1
    sleep 0.1; i=$((i + 1))
  done
  return 1
}
stop_host() {
  kill "$cur" 2>/dev/null; wait "$cur" 2>/dev/null
  local i=0
  while curl -s -o /dev/null --max-time 1 "$BASE/healthz" 2>/dev/null && [ $i -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
  pids=""
}
code() { curl -s -o /dev/null -w '%{http_code}' --max-time 60 "$@"; }
deploy() { # lang ctype verb source
  curl -s -o /dev/null -w '%{http_code}' --max-time 60 -X POST -H "Content-Type: $2" --data-binary "$4" \
    "$BASE/v1/modules?verb=$3&kind=function&lang=$1&wall_ms=30000"
}
dump_log() { echo "---- host log ($1) ----"; tail -40 "$1"; echo "----"; }

# ---- installed-mode boot -------------------------------------------------------------------------
start_host boot "$prefix"
if wait_ready; then
  ok "installed host boots on $BASE"
  grep -q '^layout: installed ' "$curlog"; chk $? "boot line says layout: installed"
  grep -Eq '^javascript: .*\(pin: this release build\)$' "$curlog"; chk $? "javascript: on with (pin: this release build)"
  grep -Eq '^python: .*\(pin: this release build\)$' "$curlog"; chk $? "python: on with (pin: this release build)"
  is "$(code "$BASE/healthz")" 200; chk $? "/healthz is 200"
  is "$(code "$BASE/readyz")" 200; chk $? "/readyz is 200"
  is "$(deploy text/javascript text/javascript smk:js 'function invoke(i){return "js:"+i;}')" 201; chk $? "deploy a JavaScript verb -> 201"
  curl -s --max-time 60 "$BASE/v1/smk:js?input=hey" | grep -q 'js:hey'; chk $? "invoke the JavaScript verb"
  is "$(deploy text/x-python text/x-python smk:py 'def invoke(i): return "py:"+i')" 201; chk $? "deploy a Python verb -> 201"
  curl -s --max-time 60 "$BASE/v1/smk:py?input=hey" | grep -q 'py:hey'; chk $? "invoke the Python verb"
else
  bad "installed host did not become ready"; dump_log "$curlog"
fi
stop_host

# ---- a tampered runner ---------------------------------------------------------------------------
tam="$work/tampered"; cp -R "$prefix" "$tam" && printf 'x' >>"$tam/share/restactd/runners/js_runner.wasm"
start_host tamper "$tam"
if wait_ready; then
  grep -q '^javascript: off' "$curlog"; chk $? "a tampered js_runner.wasm gives javascript: off"
  grep -Eq '^python: .*\(pin: this release build\)$' "$curlog"; chk $? "the untouched Python tier stays on"
  is "$(deploy text/javascript text/javascript smk:js 'function invoke(i){return i;}')" 415; chk $? "a JavaScript deploy on the tampered host gets 415"
else
  bad "the tampered-runner host did not become ready"; dump_log "$curlog"
fi
stop_host
rm -rf "$tam"

# ---- RESTACT_DATABASE_URL ------------------------------------------------------------------------
DBURL='postgres://smoke:smoke@127.0.0.1:1/smoke?sslmode=disable'
start_host db "$prefix" RESTACT_DATABASE_URL="$DBURL" RESTACT_PG_ALLOW_PLAINTEXT=1
i=0; while kill -0 "$cur" 2>/dev/null && [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
if kill -0 "$cur" 2>/dev/null; then
  bad "RESTACT_DATABASE_URL: the host kept running (expected a refusal or a connection failure)"
else
  wait "$cur" 2>/dev/null; dbrc=$?
  if [ "$flavour" = slim ]; then
    is "$dbrc" 1; chk $? "slim with RESTACT_DATABASE_URL exits 1 (got $dbrc)"
    grep -q 'restactd-full' "$curlog"; chk $? "the slim refusal names restactd-full"
  else
    [ "$dbrc" != 0 ]; chk $? "full with an unreachable RESTACT_DATABASE_URL fails to boot (exit $dbrc)"
    ! grep -q 'built without the `postgres` feature' "$curlog"; chk $? "full is not refused for lacking the postgres feature"
  fi
fi
kill "$cur" 2>/dev/null; wait "$cur" 2>/dev/null; pids=""

# ---- the release gate ----------------------------------------------------------------------------
# A release build refuses an unfinished token's switch (ADR-0161 D2). A token is unfinished while its
# readiness constant is false; once the constant is deleted with the gate, nothing is checked.
gate_src="$src_root/host/src/http_verb/mod.rs"
for pair in RESTACT_VERB_HTTP_HANDLERS:VERB_HTTP_HANDLER_READY RESTACT_WEBHOOK_VERIFICATION:WEBHOOK_VERIFICATION_READY; do
  gvar="${pair%%:*}"; gconst="${pair##*:}"
  # Skipped only when the gate is deleted (the constant is gone) or the token is finished; a constant that is present but unreadable fails.
  if [ ! -f "$gate_src" ]; then bad "cannot read $gate_src to decide whether $gvar is unfinished"; continue; fi
  gline="$(grep -E "const[[:space:]]+$gconst[[:space:]]*:[[:space:]]*bool[[:space:]]*=[[:space:]]*(true|false)[[:space:]]*;" "$gate_src")"
  case "$gline" in
    *true*) continue ;;
    "") if grep -Eq "const[[:space:]]+$gconst\b" "$gate_src"; then bad "cannot parse $gconst in $gate_src"; fi; continue ;;
  esac
  start_host "gate-$gvar" "$prefix" "$gvar=on"
  i=0; while kill -0 "$cur" 2>/dev/null && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done
  if kill -0 "$cur" 2>/dev/null; then
    bad "$gvar=on: the release binary kept running (the release gate did not refuse it)"
  else
    wait "$cur" 2>/dev/null; grc=$?
    is "$grc" 1; chk $? "$gvar=on exits 1 (got $grc)"
    grep -q "^fatal: $gvar=on, but .* not finished in this release" "$curlog"; chk $? "$gvar=on prints the release gate's fatal line"
  fi
  kill "$cur" 2>/dev/null; wait "$cur" 2>/dev/null; pids=""
done

# ---- slim: no libpq or ssl ----------------------------------------------------------------------
if [ "$flavour" = slim ] && [ "$(uname -s)" = Linux ] && command -v ldd >/dev/null 2>&1; then
  libs="$(ldd "$bin" 2>&1)"
  ! printf '%s\n' "$libs" | grep -Eqi 'libpq|libssl|libcrypto'; chk $? "ldd lists no libpq or ssl on the slim binary"
fi

# ---- conformance tarball -------------------------------------------------------------------------
if [ -n "$conf" ]; then
  cex="$work/cex"; mkdir -p "$cex"
  if tar -xzf "$conf" -C "$cex"; then
    ctop="$(ls "$cex")"; cbin="$cex/$ctop/bin/restact-conformance"
    if [ -x "$cbin" ]; then
      run_conf() { # label [VAR=value...]
        local label="$1"; shift
        start_host "conf-$label" "$prefix" RESTACT_OBJECT_BINDING=implicit "$@"
        if wait_ready; then
          ( cd "$work/cwd" && RESTACT_BASE_URL="$BASE" "$cbin" ) >"$work/conf-$label.out" 2>&1
          local rc=$?
          [ "$rc" = 0 ]; chk $? "restact-conformance passes $label (exit $rc)"
          if [ "$rc" != 0 ]; then echo "---- conformance ($label) ----"; grep -E 'FAIL|fatal|error' "$work/conf-$label.out" | head -20; tail -5 "$work/conf-$label.out"; fi
          ! grep -q 'fixture path env' "$work/conf-$label.out"; chk $? "$label: the fixtures next to the binary were found (no RESTACT_FIX_* needed)"
        else
          bad "the $label host did not become ready"; dump_log "$curlog"
        fi
        stop_host
      }
      run_conf in-process
      run_conf process-isolation RESTACT_ISOLATION=process RESTACT_POLICY_INHERITANCE=1
    else
      bad "$ctop has no executable bin/restact-conformance"
    fi
  else
    bad "cannot extract the conformance tarball $conf"
  fi
fi

if [ "$fails" = 0 ]; then echo "smoke: PASS ($flavour, $version)"; exit 0; fi
echo "smoke: FAIL ($fails check(s))"; exit 1
