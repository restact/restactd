#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Deploy validation refuses an upload whose component defines more functions than
# RESTACT_MAX_COMPONENT_FUNCTIONS, before it is compiled, on every route that takes component bytes;
# and it refuses GC reference types (`externref`). Cranelift's compile memory grows with the function
# count whatever each function's size, so a small upload of empty functions must be refused cheaply.
#
# The count is the defined functions of every core module in the component, each module once (an
# instance of it does not count again), imports not counted. The observable for "before any compile"
# is the compile cache: a compile leaves `<sha256>.cwasm` in the cache dir, a refusal must not.
# Both backends.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

LOG="${TMPDIR:-/tmp}/restact-component-limits.log"
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
PASS=0; FAIL=0; HOST=
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-component-limits-work.XXXXXX")"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; rm -rf "$WORK"; }
trap cleanup EXIT
command -v python3 >/dev/null 2>&1 || { echo "this test needs python3 to build fixtures"; exit 2; }
for f in "$DEMO" "$JS_RUNNER" "$PY_RUNNER"; do
  [ -f "$f" ] || { echo "this test needs $f; run scripts/build-examples.sh, scripts/build-js-runner.sh and scripts/build-py-runner.sh"; exit 2; }
done

# Fixtures are built by hand (no toolchain): the demo verb with extra core modules appended. An
# appended module is unused, so the result is still a deployable verb, and its defined functions are
# exactly what the module adds. Specs: `fN` N empty functions; `fNe` the same, each named in an
# element segment (an escaping function); `fNx2` the module instantiated twice; `iN` N imported
# functions (not defined, so not counted) beside one defined function; `x` a module holding an
# externref table.
cat > "$WORK/fx.py" <<'PY'
import sys, re

def leb(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)

def rd(b, i):
    v = s = 0
    while True:
        c = b[i]; i += 1
        v |= (c & 0x7F) << s; s += 7
        if not c & 0x80:
            return v, i

def section(sid, body):
    return bytes([sid]) + leb(len(body)) + body

def module(n, escaped=False, imports=0):
    m = b"\0asm\x01\0\0\0" + section(1, b"\x01\x60\x00\x00")
    if imports:
        imp = leb(imports) + b"".join(b"\x01m" + leb(len(str(k))) + str(k).encode() + b"\x00\x00" for k in range(imports))
        m += section(2, imp)
    n = max(n, 1) if imports else n
    m += section(3, leb(n) + b"\x00" * n)
    if escaped:
        m += section(9, b"\x01\x03\x00" + leb(n) + b"".join(leb(imports + k) for k in range(n)))
    m += section(10, leb(n) + b"\x02\x00\x0b" * n)
    return m

def parse(spec):
    if spec == "x":
        return b"\0asm\x01\0\0\0" + section(4, b"\x01\x6f\x00\x01"), False
    mt = re.fullmatch(r"([fi])(\d+)(e?)(x2)?", spec)
    if not mt:
        sys.exit("bad spec " + spec)
    kind, n, esc, twice = mt.group(1), int(mt.group(2)), bool(mt.group(3)), bool(mt.group(4))
    return (module(1, imports=n) if kind == "i" else module(n, escaped=esc)), twice

def build(demo, specs):
    out = open(demo, "rb").read()
    mods = 0
    # the demo's own core modules come first; the instance section needs the absolute index
    for sid, body in sections(out[8:]):
        if sid == 1:
            mods += 1
    for sp in specs:
        m, twice = parse(sp)
        out += section(1, m)
        if twice:
            out += section(2, b"\x02" + (b"\x00" + leb(mods) + b"\x00") * 2)
        mods += 1
    return out

def sections(b):
    i = 0
    while i < len(b):
        sid = b[i]; i += 1
        ln, i = rd(b, i)
        yield sid, b[i:i + ln]
        i += ln

def defined(mod):
    total = 0
    for sid, body in sections(mod[8:]):
        if sid == 3:
            total += rd(body, 0)[0]
    return total

def count(comp):
    total = 0
    for sid, body in sections(comp[8:]):
        if sid == 1:
            total += defined(body)
        elif sid == 4:
            total += count(body)
    return total

if sys.argv[1] == "count":
    print(count(open(sys.argv[2], "rb").read()))
elif sys.argv[1] == "build":
    open(sys.argv[3], "wb").write(build(sys.argv[2], sys.argv[4:]))
PY
fx() { python3 -I "$WORK/fx.py" "$@"; }

BASE="$(fx count "$DEMO")"
case "$BASE" in ''|*[!0-9]*) echo "could not count the demo's functions ($BASE)"; exit 2;; esac
LIMIT=$((BASE + 50))

start_host() { # start_host <limit|default> [KEY=VAL env...]
  local lim="$1"; shift
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  CL_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-component-limits.XXXXXX")"
  CACHE="$CL_DATA/cache"
  local l=(); [ "$lim" != default ] && l=(RESTACT_MAX_COMPONENT_FUNCTIONS="$lim")
  env RESTACT_DATA_DIR="$CL_DATA" RESTACT_COMPILE_CACHE_DIR="$CACHE" \
      RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" RESTACT_OBJECT_BINDING=implicit \
      "${l[@]}" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# cached <file>: is there a compile-cache entry for exactly these bytes?
cached() {
  local sha; sha="$(sha256sum "$1" | cut -d' ' -f1)"
  [ -n "$(find "$CACHE" -name "$sha.cwasm" 2>/dev/null)" ]
}

RESP="$WORK/resp"
# req <method> <url> <file> -> sets CODE and BODY
req() {
  CODE="$(curl -gs -o "$RESP" -w '%{http_code}' -X "$1" -H 'Content-Type: application/wasm' --data-binary "@$3" "$B/v1/$2")"
  BODY="$(cat "$RESP")"
}
rcode() { printf '%s' "$BODY" | python3 -I -c 'import sys,json; print(json.load(sys.stdin).get("restact_code",""))' 2>/dev/null; }

# accepted <desc> <method> <url> <file> <want-status>: passes the cap, so it is compiled and cached.
accepted() {
  req "$2" "$3" "$4"
  if [ "$CODE" != "$5" ]; then bad "$1 — wanted $5, got $CODE: $BODY"
  elif ! cached "$4"; then bad "$1 — accepted but no compile-cache entry, so the cache observable is not seeing compiles"
  else ok "$1 (HTTP $CODE, compiled)"; fi
}

# refused <desc> <method> <url> <file> <count> <limit>: 400 invalid-component naming both numbers,
# and nothing was compiled.
refused() {
  req "$2" "$3" "$4"
  if [ "$CODE" != 400 ] || [ "$(rcode)" != invalid-component ]; then bad "$1 — wanted 400 invalid-component, got $CODE: $BODY"; return; fi
  case "$BODY" in *unction*) ;; *) bad "$1 — the refusal does not speak of functions: $BODY"; return;; esac
  if ! printf '%s' "$BODY" | grep -Eq "(^|[^0-9])$5([^0-9]|$)" || ! printf '%s' "$BODY" | grep -Eq "(^|[^0-9])$6([^0-9]|$)"; then
    bad "$1 — the refusal must name the count $5 and the limit $6: $BODY"; return
  fi
  if cached "$4"; then bad "$1 — refused, but the component was compiled first (cache entry exists)"; return; fi
  ok "$1 (400 invalid-component naming $5 and $6, nothing compiled)"
}

matrix() { # matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  start_host "$LIMIT" "$@" || return 1
  
  # Exactly at the limit: accepted. One over: refused. Same bytes otherwise.
  fx build "$DEMO" "$WORK/at.wasm" f50;   accepted "[$p] POST at the limit ($LIMIT functions)" POST "modules?verb=cl:at&kind=action&$WALL" "$WORK/at.wasm" 201
  fx build "$DEMO" "$WORK/over.wasm" f51; refused  "[$p] POST at the limit + 1" POST "modules?verb=cl:over&kind=action&$WALL" "$WORK/over.wasm" $((LIMIT + 1)) "$LIMIT"
  CODE="$(curl -gs -o "$RESP" -w '%{http_code}' -X POST --data-binary 'count a b c' "$B/v1/cl:over")"
  [ "$CODE" = 404 ] && ok "[$p] the refused upload deployed nothing" || bad "[$p] the refused verb is reachable ($CODE)"

  # The replacement path: PUT :verb/code onto a deployed verb.
  accepted "[$p] PUT code at the limit" PUT "cl:at/code" "$WORK/at.wasm" 204
  refused  "[$p] PUT code at the limit + 1" PUT "cl:at/code" "$WORK/over.wasm" $((LIMIT + 1)) "$LIMIT"

  # One module instantiated twice counts once; two different modules sum; imports do not count; an
  # escaping function counts like any other.
  fx build "$DEMO" "$WORK/twice.wasm" f50x2;   accepted "[$p] a module instantiated twice counts once" POST "modules?verb=cl:twice&kind=action&$WALL" "$WORK/twice.wasm" 201
  fx build "$DEMO" "$WORK/sum.wasm" f30 f20;   accepted "[$p] two different modules sum, at the limit" POST "modules?verb=cl:sum&kind=action&$WALL" "$WORK/sum.wasm" 201
  fx build "$DEMO" "$WORK/sum1.wasm" f30 f21;  refused  "[$p] two different modules sum, one over" POST "modules?verb=cl:sum1&kind=action&$WALL" "$WORK/sum1.wasm" $((LIMIT + 1)) "$LIMIT"
  fx build "$DEMO" "$WORK/imp.wasm" i500;      accepted "[$p] imported functions are not counted (500 imports, 1 defined)" POST "modules?verb=cl:imp&kind=action&$WALL" "$WORK/imp.wasm" 201
  fx build "$DEMO" "$WORK/esc.wasm" f51e;      refused  "[$p] escaping functions count too" POST "modules?verb=cl:esc&kind=action&$WALL" "$WORK/esc.wasm" $((LIMIT + 1)) "$LIMIT"
  fx build "$DEMO" "$WORK/twice2.wasm" f51x2;  refused  "[$p] one module instantiated twice is still over the limit once" POST "modules?verb=cl:twice2&kind=action&$WALL" "$WORK/twice2.wasm" $((LIMIT + 1)) "$LIMIT"

  # Negative: a refusal is free of side effects and does not poison the host; a verb that is
  # already deployed keeps answering after the refused replacement.
  CODE="$(curl -gs -o "$RESP" -w '%{http_code}' -X POST --data-binary 'count a b c' "$B/v1/cl:at")"
  [ "$CODE" = 200 ] && ok "[$p] the verb kept serving after the refused replacement" || bad "[$p] the verb stopped serving ($CODE)"
}

default_limit() { # a host with the setting unset applies the built-in default
  local p="$1"; shift
  start_host default "$@" || return 1
  # Far above any sane default and under wasmparser's per-module 1,000,000.
  fx build "$DEMO" "$WORK/huge.wasm" f200000
  req POST "modules?verb=cl:huge&kind=action&$WALL" "$WORK/huge.wasm"
  if [ "$CODE" = 400 ] && [ "$(rcode)" = invalid-component ] && printf '%s' "$BODY" | grep -q "$((BASE + 200000))" && ! cached "$WORK/huge.wasm"; then
    ok "[$p] unset: $((BASE + 200000)) functions are refused by the default before any compile"
  else
    bad "[$p] unset: the default must refuse $((BASE + 200000)) functions, naming the count, without compiling; got $CODE: $BODY"
  fi
  # Every shipped example verb stays well under the default.
  local ex n=0 nbad=0
  for ex in examples/*/target/wasm32-wasip*/release/*.wasm; do
    case "$ex" in */js_runner.wasm|*/py_runner.wasm|*/netizen.wasm) continue;; esac
    n=$((n + 1))
    req POST "modules?verb=ex/$n:op&kind=action&$WALL" "$ex"
    [ "$CODE" = 201 ] || { nbad=$((nbad + 1)); bad "[$p] example $ex did not deploy under the default: $CODE: $(printf '%.200s' "$BODY")"; }
  done
  [ "$n" -gt 0 ] && [ "$nbad" = 0 ] && ok "[$p] $n example verbs deploy under the default"
  # The runners register at boot under the default (their verbs are accepted only when they did).
  CODE="$(curl -gs -o "$RESP" -w '%{http_code}' -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "js"; }' "$B/v1/modules?verb=cl:js&kind=action&lang=text/javascript&$WALL")"
  [ "$CODE" = 201 ] && ok "[$p] the JavaScript runner registers under the default (a JS verb deploys)" || bad "[$p] a JS verb did not deploy under the default: $CODE: $(cat "$RESP")"
  CODE="$(curl -gs -o "$RESP" -w '%{http_code}' -X POST -H 'Content-Type: text/x-python' --data-binary 'def invoke(i): return "py"' "$B/v1/modules?verb=cl:py&kind=action&lang=text/x-python&$WALL")"
  [ "$CODE" = 201 ] && ok "[$p] the Python runner registers under the default (a Python verb deploys)" || bad "[$p] a Python verb did not deploy under the default: $CODE: $(cat "$RESP")"
  grep -Eq 'javascript: .*sha256' "$LOG" && grep -Eq 'python: .*sha256' "$LOG" && ok "[$p] both runners are on the boot line" || bad "[$p] a runner is not on the boot line (see $LOG)"
}

gc_types() { # externref is refused whatever the function cap is
  local p="$1"; shift
  start_host "$LIMIT" "$@" || return 1
  # The demo verb plus a module holding one externref table: a deployable verb apart from the type.
  local probe="$WORK/externref.wasm"
  fx build "$DEMO" "$probe" x
  req POST "modules?verb=cl:ext&kind=action&$WALL" "$probe"
  if [ "$CODE" = 400 ] && [ "$(rcode)" = invalid-component ] && printf '%s' "$BODY" | grep -q 'gc types are disallowed'; then
    ok "[$p] an externref component is refused 400 invalid-component (gc types are disallowed)"
  else
    bad "[$p] an externref component must be refused as gc types: $CODE: $BODY"
  fi
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

say "Function cap: in-process backend"
matrix "cap-inproc"
say "Function cap: process isolation"
matrix "cap-iso" RESTACT_ISOLATION=process
grep -q 'per-request worker process' "$LOG" && ok "[cap-iso] worker isolation enabled" || bad "[cap-iso] isolation not enabled (see $LOG)"
say "Built-in default: in-process backend"
default_limit "default-inproc"
say "Built-in default: process isolation"
default_limit "default-iso" RESTACT_ISOLATION=process
say "GC types: both backends"
gc_types "gc-inproc"
gc_types "gc-iso" RESTACT_ISOLATION=process

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
