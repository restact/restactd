#!/usr/bin/env bash
# Static and stubbed tests for the WebAssembly runner pair's release wiring (ADR-0162). No Docker, no
# cargo build: the inner script runs against a fake `cargo` in a scratch tree.
#
# Contract pinned here:
#   release/build.Dockerfile        a `wasm-runner` stage `FROM rust-toolchain` (no new literal FROM) that runs
#                                   scripts/release/wasm-runner-inner.sh; `runners-export` copies /out/wasm-runner.
#   scripts/release/wasm-runner-inner.sh DIR
#                                   run from the source root; builds examples/wasm-runner twice with `cargo` from
#                                   PATH (each build `--locked`, one default features and one `--no-default-features`),
#                                   each output read from examples/wasm-runner/target/wasm32-wasip2/release/wasm_runner.wasm;
#                                   writes DIR/{wasm_compiler.wasm,wasm_runner.wasm,wasm-runner.json,SHA256SUMS}.
#   SHA256SUMS                      exactly three `<64 hex>  <name>` lines, bare names, in C-locale byte order
#                                   (wasm-runner.json, wasm_compiler.wasm, wasm_runner.wasm), never listing itself; it
#                                   verifies with `sha256sum -c` inside any copy of the directory. The two wasm names are
#                                   fixed because jco names its generated core modules after them.
set -u
export LC_ALL=C
here="$(cd "$(dirname "$0")" && pwd)"
R="$(cd "$here/../.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/wasm-runner-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
chk() { local l="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$l"; else bad "$l"; fi; }
sha() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

DF="$R/release/build.Dockerfile"; INNER="$R/scripts/release/wasm-runner-inner.sh"; CRATE="$R/examples/wasm-runner"

# ---- Dockerfile ----------------------------------------------------------------------------------------
stage() { awk -v want="$1" '/^FROM /{on = ($0 ~ (" AS " want "[[:space:]]*$"))} on' "$DF"; }
chk "Dockerfile: a wasm-runner stage is FROM rust-toolchain" grep -qE '^FROM rust-toolchain AS wasm-runner[[:space:]]*$' "$DF"
n_from_rust="$(grep -cE '^FROM( --platform=[^ ]+)? rust:' "$DF")"
[ "$n_from_rust" = 2 ] && ok "Dockerfile: still exactly two literal rust FROM lines (no new pin)" || bad "Dockerfile: $n_from_rust literal rust FROM lines, want 2"
WS="$(stage wasm-runner)"
if printf '%s' "$WS" | grep -q 'wasm32-wasip2' && printf '%s' "$WS" | grep -q 'rustup target add'; then ok "wasm-runner stage adds the wasm32-wasip2 target"; else bad "wasm-runner stage adds the wasm32-wasip2 target"; fi
printf '%s' "$WS" | grep -q 'COPY wit' && ok "wasm-runner stage copies wit/" || bad "wasm-runner stage copies wit/"
printf '%s' "$WS" | grep -q 'examples/wasm-runner' && ok "wasm-runner stage copies examples/wasm-runner" || bad "wasm-runner stage copies examples/wasm-runner"
# Every `#[path]` target under the crate's src, resolved from the declaring file, must be copied by the stage to the
# same path under its WORKDIR (/src), on its own or inside a copied directory, or the build fails only at release time.
path_targets_copied() {  # ROOT STAGE_TEXT
  python3 -I - "$1" "$2" <<'PY'
import os, re, sys
root, stage = sys.argv[1], sys.argv[2]
def dest(d):
    d = d.rstrip("/")
    return d[len("/src/"):] if d.startswith("/src/") else d[2:] if d.startswith("./") else d
copies = [l.split() for l in stage.splitlines() if l.startswith("COPY ")]
copied = [c[1].rstrip("/") for c in copies if len(c) == 3 and not c[1].startswith("--") and dest(c[2]) == c[1].rstrip("/")]
srcdir = os.path.join(root, "examples/wasm-runner/src")
found = 0
for d, _, files in os.walk(srcdir):
    for f in files:
        if not f.endswith(".rs"):
            continue
        here = os.path.join(d, f)
        for m in re.finditer(r'#\[path\s*=\s*"([^"]+)"\]', open(here).read()):
            found += 1
            rel = os.path.relpath(os.path.normpath(os.path.join(d, m.group(1))), root)
            if not any(rel == c or rel.startswith(c + "/") for c in copied):
                print("not copied by the stage: " + rel)
                sys.exit(1)
sys.exit(0 if found else 1)
PY
}
chk "wasm-runner stage copies every #[path] target of the runner's sources" path_targets_copied "$R" "$WS"
stub="$(printf '%s\n' "$WS" | grep -v 'component_count')"
if path_targets_copied "$R" "$stub" >/dev/null 2>&1; then bad "self-test: a #[path] target the stage does not copy is refused"; else ok "self-test: a #[path] target the stage does not copy is refused"; fi
moved="$(printf '%s\n' "$WS" | sed 's#\./host/src/wasm_exec/component_count\.rs$#./component_count.rs#')"
if [ "$moved" != "$WS" ] && ! path_targets_copied "$R" "$moved" >/dev/null 2>&1; then ok "self-test: a #[path] target copied to the wrong path is refused"; else bad "self-test: a #[path] target copied to the wrong path is refused"; fi
printf '%s' "$WS" | grep -q 'wasm-runner-inner.sh' && ok "wasm-runner stage runs wasm-runner-inner.sh" || bad "wasm-runner stage runs wasm-runner-inner.sh"
printf '%s' "$WS" | grep -q '/out/wasm-runner' && ok "wasm-runner stage writes /out/wasm-runner" || bad "wasm-runner stage writes /out/wasm-runner"
RX="$(stage runners-export)"
printf '%s' "$RX" | grep -qE 'COPY --from=wasm-runner /out/wasm-runner(/)? /wasm-runner/?' && ok "runners-export copies /out/wasm-runner" || bad "runners-export copies /out/wasm-runner (COPY --from=wasm-runner /out/wasm-runner /wasm-runner/)"
printf '%s' "$RX" | grep -qE 'COPY --from=runners /out/ /' && ok "runners-export still copies the js and py runners" || bad "runners-export still copies the js and py runners"

# ---- the inner script: build flags -----------------------------------------------------------------------
if [ ! -f "$INNER" ]; then
  bad "scripts/release/wasm-runner-inner.sh exists"
else
  [ -x "$INNER" ] && ok "wasm-runner-inner.sh is executable" || bad "wasm-runner-inner.sh is executable"
  cargo_lines="$(grep -E '(^|[^[:alnum:]_.-])cargo[[:space:]]+(build|rustc)' "$INNER" | grep -v '^[[:space:]]*#')"
  [ "$(printf '%s\n' "$cargo_lines" | grep -c .)" = 2 ] && ok "inner script: exactly two cargo build invocations" || bad "inner script: want exactly two cargo build/rustc lines, got: $cargo_lines"
  [ "$(printf '%s\n' "$cargo_lines" | grep -c -- '--locked')" = 2 ] && ok "inner script: both builds are --locked" || bad "inner script: both builds must be --locked"
  [ "$(printf '%s\n' "$cargo_lines" | grep -c -- '--no-default-features')" = 1 ] && ok "inner script: exactly one build is --no-default-features (the runtime build)" || bad "inner script: exactly one build must be --no-default-features"
  [ "$(printf '%s\n' "$cargo_lines" | grep -c -- '--target wasm32-wasip2')" = 2 ] && ok "inner script: both builds target wasm32-wasip2" || bad "inner script: both builds must target wasm32-wasip2"
fi

# ---- the declared linear-memory maxima: one flag per build, equal to wasm-runner.json ----------------------
# The compiler build's 1024 MiB is restactd's compile ceiling and the runtime build's 2112 MiB is inner memory's
# growth peak; with no outside cap the declared maximum is the only memory bound a host gets (ADR-0162 D12).
json_max() { python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["limits"][sys.argv[2]])' "$CRATE/wasm-runner.json" "$1" 2>/dev/null; }
WANT_COMPILER_MAX="$(json_max compiler_max_memory)"; WANT_RUNNER_MAX="$(json_max runner_max_memory)"
[ "$WANT_COMPILER_MAX" = 1073741824 ] && [ "$WANT_RUNNER_MAX" = 2214592512 ] && ok "wasm-runner.json declares 1073741824 (compiler) and 2214592512 (runtime)" || bad "wasm-runner.json limits.compiler_max_memory / runner_max_memory are 1073741824 / 2214592512 (got '$WANT_COMPILER_MAX' / '$WANT_RUNNER_MAX')"
# check_max_flags COMPILER_MAX RUNNER_MAX: the script text on stdin. Two cargo build/rustc lines; each carries exactly one --max-memory=;
# the line without --no-default-features (the compiler) carries the compiler's value, the other the runtime's.
check_max_flags() {
  local cmax="$1" rmax="$2" lines compiler runner
  lines="$(grep -E '(^|[^[:alnum:]_.-])cargo[[:space:]]+(build|rustc)' | grep -v '^[[:space:]]*#')"
  [ "$(printf '%s\n' "$lines" | grep -c .)" = 2 ] || return 1
  compiler="$(printf '%s\n' "$lines" | grep -v -- '--no-default-features')"; runner="$(printf '%s\n' "$lines" | grep -- '--no-default-features')"
  [ "$(printf '%s\n' "$compiler" | grep -c .)" = 1 ] && [ "$(printf '%s\n' "$runner" | grep -c .)" = 1 ] || return 1
  [ "$(printf '%s' "$compiler" | grep -o -- '--max-memory=' | wc -l | tr -d ' ')" = 1 ] || return 1
  [ "$(printf '%s' "$runner" | grep -o -- '--max-memory=' | wc -l | tr -d ' ')" = 1 ] || return 1
  [ -n "$cmax" ] && [ -n "$rmax" ] || return 1
  printf '%s' "$compiler" | grep -qE -- "--max-memory=$cmax([^0-9]|\$)" || return 1
  printf '%s' "$runner" | grep -qE -- "--max-memory=$rmax([^0-9]|\$)"
}
DEV="$R/scripts/build-wasm-runner.sh"
[ -f "$INNER" ] && chk "inner script: each build declares its maximum, equal to wasm-runner.json" check_max_flags "$WANT_COMPILER_MAX" "$WANT_RUNNER_MAX" <"$INNER" || bad "inner script: each build declares its maximum, equal to wasm-runner.json"
chk "dev build script: each build declares its maximum, equal to wasm-runner.json" check_max_flags "$WANT_COMPILER_MAX" "$WANT_RUNNER_MAX" <"$DEV"
# Mutants of a known-good copy of the inner script (the compiler line given the flag): each must fail the
# check, or the check is vacuous. The control proves the copy itself passes.
if [ -f "$INNER" ]; then
  GOOD_INNER="$tmp/inner-good.sh"
  sed -E 's#^(cargo )build( --locked --release --target wasm32-wasip2 --manifest-path "\$MANIFEST")$#\1rustc\2 -- -C link-arg=--max-memory=1073741824#' "$INNER" >"$GOOD_INNER"
  chk "max-flag checker: accepts a copy of the inner script whose compiler line carries 1073741824" check_max_flags 1073741824 2214592512 <"$GOOD_INNER"
  max_mut() { # label, sed program
    if sed -E "$2" "$GOOD_INNER" | check_max_flags 1073741824 2214592512; then bad "max-flag checker rejects: $1"; else ok "max-flag checker rejects: $1"; fi
  }
  max_mut "the two values swapped" 's/--max-memory=1073741824/--max-memory=@@/; s/--max-memory=2214592512/--max-memory=1073741824/; s/@@/2214592512/'
  max_mut "the compiler's flag dropped" 's# -- -C link-arg=--max-memory=1073741824##'
  max_mut "the compiler build back to cargo build without the flag" 's/cargo rustc( --locked --release --target wasm32-wasip2 --manifest-path "\$MANIFEST")( -- -C link-arg=--max-memory=1073741824)/cargo build\1/'
  max_mut "the runtime's flag duplicated" 's/(link-arg=--max-memory=2214592512)/\1 -C link-arg=--max-memory=2214592512/'
  max_mut "the compiler's flag duplicated" 's/(link-arg=--max-memory=1073741824)/\1 -C link-arg=--max-memory=1073741824/'
  max_mut "the runtime's value changed" 's/2214592512/2214592513/'
fi

# ---- SHA256SUMS: the format checker, then the inner script's output against it ----------------------------
# check_wasm_sums DIR: 0 when DIR holds exactly the pair's four files and a SHA256SUMS in the pinned format.
check_wasm_sums() {
  local d="$1" names want
  local f="$d/SHA256SUMS"
  [ -f "$f" ] || return 1
  [ "$(find "$d" -mindepth 1 | wc -l | tr -d ' ')" = 4 ] || return 1
  [ -f "$d/wasm-runner.json" ] && [ -f "$d/wasm_compiler.wasm" ] && [ -f "$d/wasm_runner.wasm" ] || return 1
  [ "$(wc -l <"$f" | tr -d ' ')" = 3 ] || return 1
  grep -qEv '^[0-9a-f]{64}  [^/ ]+$' "$f" && return 1
  names="$(awk '{print $2}' "$f" | tr '\n' ' ')"
  want="wasm-runner.json wasm_compiler.wasm wasm_runner.wasm "
  [ "$names" = "$want" ] || return 1
  [ "$(awk '{print $2}' "$f" | sort | tr '\n' ' ')" = "$want" ] || return 1
  case "$names" in *./*|*SHA256SUMS*) return 1 ;; esac
  # A fresh copy elsewhere verifies from inside it.
  local c="$tmp/verify-copy"; rm -rf "$c"; mkdir -p "$c" && cp "$d/"* "$c/" || return 1
  ( cd "$c" && if command -v sha256sum >/dev/null 2>&1; then sha256sum -c SHA256SUMS; else shasum -a 256 -c SHA256SUMS; fi ) >/dev/null 2>&1
}

# A valid directory built by hand proves the checker accepts the good shape; mutants prove each rule bites.
mk_good() { rm -rf "$1"; mkdir -p "$1"; cp "$CRATE/wasm-runner.json" "$1/wasm-runner.json"; printf 'compiler\n' >"$1/wasm_compiler.wasm"; printf 'runner\n' >"$1/wasm_runner.wasm"; ( cd "$1" && sha wasm-runner.json wasm_compiler.wasm wasm_runner.wasm >SHA256SUMS ); }
g="$tmp/good"; mk_good "$g"
chk "format checker: accepts the three-line bare-name C-order file" check_wasm_sums "$g"
mut() { # label then a shell snippet run with D set to a fresh good directory
  local l="$1" body="$2" D="$tmp/mut"; mk_good "$D"
  ( cd "$D" && eval "$body" ) >/dev/null 2>&1
  if check_wasm_sums "$D"; then bad "format checker rejects: $l"; else ok "format checker rejects: $l"; fi
}
mut "a ./ prefix on the names" 'sha ./wasm-runner.json ./wasm_compiler.wasm ./wasm_runner.wasm >SHA256SUMS'
mut "a directory in the names" 'cd .. && sha mut/wasm-runner.json mut/wasm_compiler.wasm mut/wasm_runner.wasm >mut/SHA256SUMS'
mut "wasm-runner.json last" 'sha wasm_compiler.wasm wasm_runner.wasm wasm-runner.json >SHA256SUMS'
mut "the two wasm names swapped" 'sha wasm-runner.json wasm_runner.wasm wasm_compiler.wasm >SHA256SUMS'
mut "a missing wasm-runner.json line" 'sha wasm_compiler.wasm wasm_runner.wasm >SHA256SUMS'
mut "a fourth line (a fourth file)" 'printf x >extra.wasm; sha wasm-runner.json wasm_compiler.wasm wasm_runner.wasm extra.wasm >SHA256SUMS'
mut "a fourth file in the directory the sums do not list" 'printf x >extra.wasm'
mut "SHA256SUMS listing itself" 'sha wasm-runner.json wasm_compiler.wasm wasm_runner.wasm SHA256SUMS >S2; mv S2 SHA256SUMS'
mut "a renamed runtime component" 'mv wasm_runner.wasm runtime.wasm; sha wasm-runner.json wasm_compiler.wasm runtime.wasm >SHA256SUMS'
mut "a renamed compiler component" 'mv wasm_compiler.wasm compiler.wasm; sha wasm-runner.json compiler.wasm wasm_runner.wasm >SHA256SUMS'
mut "a changed wasm file" 'printf tampered >wasm_runner.wasm'
mut "binary-mode lines (a * before the name)" 'sha -b wasm-runner.json wasm_compiler.wasm wasm_runner.wasm >SHA256SUMS'
mut "a short hash" 'sed -i.bak "1s/^[0-9a-f]/X/" SHA256SUMS; rm -f SHA256SUMS.bak'

# The inner script, run against a fake cargo: its output must satisfy the checker.
if [ -f "$INNER" ]; then
  work="$tmp/src"; mkdir -p "$work/examples" "$tmp/bin"
  cp "$CRATE/wasm-runner.json" "$tmp/wasm-runner.json.orig"
  mkdir -p "$work/examples/wasm-runner"; cp "$CRATE/wasm-runner.json" "$work/examples/wasm-runner/"
  cat >"$tmp/bin/cargo" <<'FAKE'
#!/usr/bin/env bash
# A stand-in for cargo: a build writes the cdylib the real one would, with bytes that differ per feature set.
case "$1" in build|rustc) ;; *) exit 0 ;; esac
variant=compiler; for a in "$@"; do [ "$a" = --no-default-features ] && variant=runtime; done
out=examples/wasm-runner/target/wasm32-wasip2/release; [ -d examples/wasm-runner ] || out=target/wasm32-wasip2/release
max=none; for a in "$@"; do case "$a" in -C) ;; link-arg=--max-memory=*) max="${a#link-arg=--max-memory=}" ;; esac; done
mkdir -p "$out"; printf 'fake %s build max=%s\n' "$variant" "$max" >"$out/wasm_runner.wasm"
echo "$*" >>"$FAKE_CARGO_LOG"
FAKE
  chmod +x "$tmp/bin/cargo"
  o="$tmp/inner-out"; : >"$tmp/cargo.log"
  if ( cd "$work" && PATH="$tmp/bin:$PATH" FAKE_CARGO_LOG="$tmp/cargo.log" bash "$INNER" "$o" ) >"$tmp/inner.log" 2>&1; then ok "inner script runs to completion on stub inputs"
  else bad "inner script runs to completion on stub inputs: $(tail -3 "$tmp/inner.log")"; fi
  [ -d "$o" ] && chk "inner output: SHA256SUMS is exactly the pinned format, with exactly four files" check_wasm_sums "$o" || bad "inner output: SHA256SUMS is exactly the pinned format, with exactly four files"
  if [ -f "$o/wasm_compiler.wasm" ] && [ -f "$o/wasm_runner.wasm" ]; then
    grep -q 'compiler build' "$o/wasm_compiler.wasm" && grep -q 'runtime build' "$o/wasm_runner.wasm" \
      && ok "inner output: wasm_compiler.wasm is the default-features build, wasm_runner.wasm the --no-default-features build" \
      || bad "inner output: the two builds are mixed up or not renamed (compiler=$(cat "$o/wasm_compiler.wasm") runner=$(cat "$o/wasm_runner.wasm"))"
  else bad "inner output: wasm_compiler.wasm and wasm_runner.wasm exist"; fi
  grep -q "max=$WANT_COMPILER_MAX\$" "$o/wasm_compiler.wasm" 2>/dev/null && grep -q "max=$WANT_RUNNER_MAX\$" "$o/wasm_runner.wasm" 2>/dev/null \
    && ok "inner output: the compiler build was asked for the 1024 MiB maximum and the runtime build for 2112 MiB" \
    || bad "inner output: the builds' --max-memory values (compiler=$(cat "$o/wasm_compiler.wasm" 2>/dev/null) runner=$(cat "$o/wasm_runner.wasm" 2>/dev/null))"
  [ -f "$o/wasm-runner.json" ] && cmp -s "$o/wasm-runner.json" "$CRATE/wasm-runner.json" && ok "inner output: wasm-runner.json is the committed file, verbatim" || bad "inner output: wasm-runner.json is the committed file, verbatim"
  # The inner script must not depend on the checkout's own bytes: two runs give the same SHA256SUMS.
  o2="$tmp/inner-out2"
  ( cd "$work" && PATH="$tmp/bin:$PATH" FAKE_CARGO_LOG="$tmp/cargo.log" bash "$INNER" "$o2" ) >/dev/null 2>&1
  [ -f "$o/SHA256SUMS" ] && cmp -s "$o/SHA256SUMS" "$o2/SHA256SUMS" && ok "inner output: two runs give the same SHA256SUMS" || bad "inner output: two runs give the same SHA256SUMS"
  [ "$(grep -c . "$tmp/cargo.log")" -ge 2 ] && ok "inner script invoked cargo (the stub intercept fired)" || bad "the fake cargo was never invoked, so the checks above are vacuous"
else
  bad "inner script output is checked (needs scripts/release/wasm-runner-inner.sh)"
fi

# ---- lockstep: one Wasmtime version, and the features the JSON records ------------------------------------
py_lock() { python3 -I - "$R" <<'PY'
import json, re, sys, tomllib
r = sys.argv[1]
def load(p):
    with open(p, "rb") as f:
        return tomllib.load(f)
def lock_version(path, name):
    vs = [p["version"] for p in load(path)["package"] if p["name"] == name]
    return vs[0] if len(vs) == 1 else "ambiguous:" + ",".join(vs)
host = load(r + "/host/Cargo.toml")["dependencies"]
crate = load(r + "/examples/wasm-runner/Cargo.toml")
harness = load(r + "/examples/wasm-runner/harness/Cargo.toml")["dependencies"]
meta = json.load(open(r + "/examples/wasm-runner/wasm-runner.json"))
def req(d):
    return (d if isinstance(d, str) else d["version"]).lstrip("=^~ ")
vals = {
    "host/Cargo.toml wasmtime": req(host["wasmtime"]),
    "examples/wasm-runner/Cargo.toml wasmtime": req(crate["dependencies"]["wasmtime"]),
    "examples/wasm-runner/Cargo.toml wasmtime-environ": req(crate["dependencies"]["wasmtime-environ"]),
    "examples/wasm-runner/harness/Cargo.toml wasmtime": req(harness["wasmtime"]),
    "examples/wasm-runner/harness/Cargo.toml wasmtime-wasi": req(harness["wasmtime-wasi"]),
    "examples/wasm-runner/harness/Cargo.lock wasmtime": lock_version(r + "/examples/wasm-runner/harness/Cargo.lock", "wasmtime"),
    "Cargo.lock wasmtime": lock_version(r + "/Cargo.lock", "wasmtime"),
    "examples/wasm-runner/Cargo.lock wasmtime": lock_version(r + "/examples/wasm-runner/Cargo.lock", "wasmtime"),
    "wasm-runner.json wasmtime": meta["wasmtime"],
}
print(json.dumps(vals))
base = crate["dependencies"]["wasmtime"]["features"]
runner = sorted(meta["features"]["runner"])
compiler = sorted(meta["features"]["compiler"])
print(json.dumps({"manifest_runner": sorted(base), "json_runner": runner,
                  "manifest_compiler": sorted(set(base) | {"cranelift"}), "json_compiler": compiler,
                  "default": crate["features"]["default"], "compiler_feature": crate["features"]["compiler"]}))
PY
}
if lockout="$(py_lock 2>&1)"; then
  vers="$(printf '%s\n' "$lockout" | sed -n 1p)"; feats="$(printf '%s\n' "$lockout" | sed -n 2p)"
  n_distinct="$(python3 -I -c 'import json,sys; print(len(set(json.loads(sys.argv[1]).values())))' "$vers")"
  [ "$n_distinct" = 1 ] && ok "Wasmtime is one version in the host, crate and harness manifests, the three Cargo.lock files and wasm-runner.json" || bad "Wasmtime versions differ: $vers"
  python3 -I -c '
import json, sys
f = json.loads(sys.argv[1])
sys.exit(0 if f["manifest_runner"] == f["json_runner"] else 1)' "$feats" && ok "wasm-runner.json features.runner equal the manifest's wasmtime features" || bad "wasm-runner.json features.runner differ from the manifest: $feats"
  python3 -I -c '
import json, sys
f = json.loads(sys.argv[1])
sys.exit(0 if f["manifest_compiler"] == f["json_compiler"] and f["default"] == ["compiler"] and "wasmtime/cranelift" in f["compiler_feature"] else 1)' "$feats" && ok "wasm-runner.json features.compiler are the manifest's plus cranelift (the default build)" || bad "wasm-runner.json features.compiler differ from the manifest: $feats"
else
  bad "lockstep check could not read the manifests: $lockout"
fi

# ---- release-local.sh and the notes call ------------------------------------------------------------------
RL="$R/scripts/release/release-local.sh"
chk "release-local.sh passes --wasm-runner-sums to notes.sh" grep -q -- '--wasm-runner-sums' "$RL"
chk "release-local.sh checks for the wasm-runner directory before it packs the runners tarball" grep -qE '^for f in [^;]*wasm-runner/SHA256SUMS; do \[ -s ' "$RL"

[ "$fail" = 0 ] && echo "wasm-runner-test: PASS" || { echo "wasm-runner-test: FAIL"; exit 1; }
