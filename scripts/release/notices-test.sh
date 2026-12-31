#!/usr/bin/env bash
# Tests for scripts/release/notices.sh, the third-party licence notices generator and gates (#1750).
# Offline: cargo and cargo-about are stubs (fixtures/notices/bin) that serve recorded output.
#
# Contract pinned here
#   notices.sh MODE [--root DIR] [--target T]      DIR defaults to the checkout holding the script
#     --generate           write release/notices/<artifact>.txt (13 files), fingerprint.txt and notices.lock
#     --check              offline, no cargo: the files exist and are exactly the expected set, notices.lock matches
#                          the generator's own inputs and the outputs, the product table agrees with checksums.sh
#                          TARGETS / build-binaries.sh --features / package.sh products, texts.toml hashes and
#                          base-config refusals hold, the vendored-text names@versions equal the Cargo.lock ones, the
#                          toolchain section equals rust-toolchain.toml and release/versions.env WASI_SDK_VERSION, and
#                          the js-runner build target (build-js-runner.sh, runners-inner.sh) is wasm32-wasip2
#     --verify             regenerate into a temp dir and byte-compare with the committed files
#     --fingerprint-check  rustc's sysroot, cargo fetch and cargo metadata only (never cargo-about): recompute fingerprint.txt for the
#                          graphs of --target T and diff; also fails on a NOTICE file not listed in the base config
#     --graph-check        cargo tree per graph of --target T; every crate must be in the file's index (names)
#   Exit 0 ok, 1 refusal (`notices: <reason>` on stderr, naming the crate or file), 2 usage.
#   Tools are found on PATH: `cargo-about` (`--version` must say 0.9.3) and `cargo`. Calls the stubs log:
#     cargo fetch --locked --manifest-path M
#     cargo metadata --format-version 1 --locked --filter-platform T --manifest-path M [--features F | --no-default-features]
#     cargo tree --manifest-path M -e normal,build --locked --target T --prefix none --format '{p}' [--features F | --no-default-features]
#     cargo-about generate --frozen --format json -c CFG -m M [--features F | --no-default-features] --target T --threshold N -o OUT
#   The graph's crates are the packages reachable from the workspace members over normal and build edges (dev edges
#   never count); workspace members are first-party and are left out, a non-member path crate stays.
# Inputs under the root: deny.toml, release/notices/{about.base.toml,texts.toml,texts/*}, release/versions.env,
#   rust-toolchain.toml, Cargo.lock + examples/*/Cargo.lock, the scripts named above.
# about.base.toml keys: ignore-dev-dependencies, [crate.clarify] tables (passed on), and generator-only `prefer`,
#   `fallback-ok`, `threshold`, [[notice]] (crate, path, carry, evidence), all stripped before cargo-about runs. `accepted` is
#   refused: the list is deny.toml's [licenses] allow, the `prefer` entries first; deny `exceptions` become per-crate
#   `accepted`; `--threshold` is deny's confidence-threshold.
# texts.toml: [[text]] crate+version+(alias="name@version"|file+repo+commit+path)+sha256[+elected]; alias sha256 is of the text
#   cargo-about reports for the aliased crate, file sha256 of the file; [toolchain] rust, wasi-sdk and
#   [[toolchain.component]] (name, license, tie = "rust"|"wasi-sdk", runners = true, file, sha256).
# Output format: see fixtures/notices/golden/*.txt. No crate versions anywhere in the committed files.
# shellcheck disable=SC2015,SC2012,SC2034  # `cond && ok || bad` is the reporting idiom; ok never fails
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd -P)"
REPO="$(cd "$HERE/../.." && pwd -P)"
FX="$HERE/fixtures/notices"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/notices-test.XXXXXX")"
TMP="$(cd "$TMP" && pwd -P)"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; return 0; }

if [ ! -x "$HERE/notices.sh" ] || [ ! -f "$HERE/notices.py" ]; then
  bad "scripts/release/notices.sh and notices.py exist (the generator is not written yet)"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

R="" REG="" FXD="" O=""
TARGETS="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin"
edit() { # edit FILE SED-EXPR : in place, and the file must change
  cp "$1" "$1.orig"; sed -e "$2" "$1.orig" > "$1"
  if cmp -s "$1" "$1.orig"; then rm -f "$1.orig"; bad "test bug: edit left $1 unchanged ($2)"; return 1; fi
  rm -f "$1.orig"
}
lock() { printf 'version = 4\n\n'; local p; for p in "$@"; do printf '[[package]]\nname = "%s"\nversion = "%s"\n\n' "${p%@*}" "${p#*@}"; done; }

fresh() { # fresh NAME : a private fixture root with no generated files; sets R REG FXD O
  local b="$TMP/$1"
  R="$b/root" REG="$b/home/.cargo/registry/src/index.crates.io-fix" FXD="$b/fx" O="$b/out"
  mkdir -p "$R/scripts/release" "$REG" "$FXD" "$O" "$R/examples"
  cp -R "$FX/root/." "$R/"
  cp -R "$FX/." "$FXD/"
  cp -R "$FX/reg/." "$REG/"
  local l t; for t in x86_64-unknown-linux-gnu wasm32-wasip2; do
    mkdir -p "$FXD/sysroot/lib/rustlib/$t/lib"
    for l in std core rustc_demangle memchr test; do : > "$FXD/sysroot/lib/rustlib/$t/lib/lib$l-0123456789abcdef.rlib"; done
  done
  local f
  for f in notices.sh notices.py checksums.sh build-binaries.sh package.sh runners-inner.sh; do cp "$REPO/scripts/release/$f" "$R/scripts/release/"; done
  cp "$REPO/scripts/build-js-runner.sh" "$R/scripts/"
  printf '[toolchain]\nchannel = "1.99.1"\n' > "$R/rust-toolchain.toml"
  printf 'WASI_SDK_VERSION=24.0\n' > "$R/release/versions.env"
  lock tokio@1.40.0 serde@1.0.200 > "$R/Cargo.lock"
  local m
  for m in host cli conformance; do mkdir -p "$R/$m"; printf '[package]\nname = "%s"\n' "$m" > "$R/$m/Cargo.toml"; done
  for m in js-runner py-runner wasm-runner demo word-count http-probe http-probe-query netizen obj-probe-wscope-sdk obj-probe-sdk bytes-sdk; do
    mkdir -p "$R/examples/$m"; printf '[package]\nname = "%s"\n' "$m" > "$R/examples/$m/Cargo.toml"
    lock "dep-$m@1.0.0" > "$R/examples/$m/Cargo.lock"
  done
  lock rquickjs@0.14.0 rquickjs-core@0.14.0 rquickjs-sys@0.14.0 > "$R/examples/js-runner/Cargo.lock"
  lock monty@1.4.0 > "$R/examples/py-runner/Cargo.lock"
  mkdir -p "$R/examples/js-runner/quickjs"
  cp -R "$FX/rootfiles/rquickjs-sys" "$R/examples/js-runner/quickjs/"
  printf '[package]\nname = "rquickjs-sys"\n' > "$R/examples/js-runner/quickjs/rquickjs-sys/Cargo.toml"
}
clone() { cloneof base "$1"; }
cloneof() { # cloneof SRC NAME : a copy of the generated tree SRC; sets R REG FXD O
  cp -R "$TMP/$1" "$TMP/$2"
  local b="$TMP/$2"
  R="$b/root" REG="$b/home/.cargo/registry/src/index.crates.io-fix" FXD="$b/fx" O="$b/out"
  : > "$O/calls.log"
}
nt() { # nt MODE-AND-ARGS... -> OUT ERR RC (the root is always passed)
  OUT="$(cd "$TMP" && PATH="$FXD/bin:$PATH" NOTICES_FIXTURES="$FXD" NOTICES_STUB_OUT="$O" NOTICES_STUB_ROOT="$R" NOTICES_STUB_REG="$REG" \
    NOTICES_STUB_ABOUT_VERSION="${AV:-}" NOTICES_STUB_TREE_EXTRA="${TREE_EXTRA:-}" "$R/scripts/release/notices.sh" "$@" --root "$R" 2>"$TMP/err")"; RC=$?
  ERR="$(cat "$TMP/err")"
}
wantok()   { if [ "$RC" -eq 0 ]; then ok "$1"; else bad "$1" "rc=$RC stderr=[$(printf '%s' "$ERR" | head -n 3 | tr '\n' '|')]"; fi; }
wantfail() { # wantfail DESC REGEX : refused (rc 1) and the message names REGEX
  if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep -qiE -- "$2"; then ok "$1"
  else bad "$1" "want rc=1 and /$2/, got rc=$RC stderr=[$(printf '%s' "$ERR" | head -n 3 | tr '\n' '|')]"; fi
}
OUTS="restactd restactd-full restact restact-conformance"
expected_files() {
  local t p
  for t in $TARGETS; do for p in $OUTS; do printf '%s-%s.txt\n' "$p" "$t"; done; done
  printf 'restactd-runners.txt\nfingerprint.txt\n'
}
has() { grep -qF -- "$2" "$1"; }
tq() { # tq FILE PYEXPR : evaluate PYEXPR over the parsed TOML `d`
  python3 - "$1" "$2" <<'PY'
import sys
import tomllib
d = tomllib.load(open(sys.argv[1], "rb"))
print(eval(sys.argv[2]))
PY
}
MUT="$FX/mut.py"

# ---- the base run ------------------------------------------------------------------------------------------------------
fresh base
nt --generate
wantok "generate succeeds on the recorded fixtures"
NO="$R/release/notices"
if [ "$RC" -ne 0 ]; then
  printf '\n%d passed, %d failed (the base generate failed, nothing below can run)\n' "$pass" "$fail"; exit 1
fi
want_calls() { # DESC REGEX : against the current run's log ($O changes with every clone)
  if grep -qE -- "$2" "$O/calls.log"; then ok "$1"; else bad "$1" "no logged call matches /$2/"; fi
}
want_calls "the stub cargo-about ran, frozen, JSON, with deny's threshold" '^about generate .*--frozen'
want_calls "cargo-about is asked for JSON" '^about generate .*--format json'
want_calls "the threshold is deny.toml's confidence-threshold" '^about generate .*--threshold 0\.8'
for t in $TARGETS; do want_calls "host graph runs for $t" "^about generate .*host/Cargo.toml.*--target $t|^about generate .*--target $t.*host/Cargo.toml"; done
want_calls "the js-runner graph runs for wasm32-wasip2" '^about generate .*js-runner/Cargo.toml.*wasm32-wasip2|^about generate .*wasm32-wasip2.*js-runner/Cargo.toml'
want_calls "a fixture graph runs for wasm32-wasip1" 'wasm32-wasip1'
want_calls "the query probe's graph runs for wasm32-wasip1" 'http-probe-query/Cargo.toml.*wasm32-wasip1|wasm32-wasip1.*http-probe-query/Cargo.toml'
want_calls "the write-scope probe's graph runs for wasm32-wasip2" 'obj-probe-wscope-sdk/Cargo.toml.*wasm32-wasip2|wasm32-wasip2.*obj-probe-wscope-sdk/Cargo.toml'
want_calls "the full flavour passes openbao, otel and postgres" '^about generate .*openbao.*otel.*postgres'
want_calls "wasm-runner also runs without default features" '^about generate .*wasm-runner/Cargo.toml.*--no-default-features|^about generate .*--no-default-features.*wasm-runner/Cargo.toml'
want_calls "cargo fetch is --locked" '^cargo fetch .*--locked'
want_calls "cargo metadata is --locked and platform-filtered" '^cargo metadata .*--locked.*--filter-platform|^cargo metadata .*--filter-platform.*--locked'

got="$(cd "$NO" && ls ./*.txt | sed 's#^\./##' | sort)"
want="$(expected_files | sort)"
[ "$got" = "$want" ] && ok "release/notices holds exactly the 13 notices files plus fingerprint.txt" || bad "file set differs" "got: $(printf '%s' "$got" | tr '\n' ' ')"
[ -f "$NO/notices.lock" ] && ok "notices.lock is written" || bad "notices.lock is written"

G="$FX/golden"
cmp -s "$NO/restactd-x86_64-unknown-linux-gnu.txt" "$G/restactd-x86_64-unknown-linux-gnu.txt" && ok "golden render: restactd x86_64 (runners merged, licence election line, toolchain section)" \
  || bad "golden render: restactd x86_64" "diff -u $G/restactd-x86_64-unknown-linux-gnu.txt $NO/restactd-x86_64-unknown-linux-gnu.txt"
cmp -s "$NO/restact-x86_64-unknown-linux-gnu.txt" "$G/restact-x86_64-unknown-linux-gnu.txt" && ok "golden render: restact x86_64 (Rust std only, no runner toolchain)" \
  || bad "golden render: restact x86_64"

X="$NO/restactd-x86_64-unknown-linux-gnu.txt"
grep -qE '^(restactd|restact-cwasm) ' "$X" && bad "first-party crates are excluded from the index" || ok "first-party members (restactd, restact-cwasm) are excluded from the index"
grep -qE '^rquickjs-sys MIT$' "$X" && ok "a non-member path crate (rquickjs-sys) is kept" || bad "a non-member path crate (rquickjs-sys) is kept"
grep -q '^devonly' "$X" && bad "a dev-only dependency is left out" || ok "a dev-only dependency is left out"
ver_hits="$(cat "$NO"/*.txt | grep -cE '1\.40\.0|0\.7\.10|1\.0\.200|0\.14\.0|1\.4\.0|0\.39\.0|2\.5\.0')"
[ "$ver_hits" -eq 0 ] && ok "no crate version appears in any committed file, fingerprint included" || bad "$ver_hits crate-version hits in the committed files"
has "$NO/restactd-full-x86_64-unknown-linux-gnu.txt" "openbao-fixture MIT" && ! has "$X" "openbao-fixture" && ok "restactd-full carries the feature graph, restactd does not" || bad "restactd-full carries openbao-fixture, restactd does not"
has "$X" "monty MIT" && has "$X" "rquickjs-core MIT" && ok "restactd carries both runners' graphs" || bad "restactd carries both runners' graphs"
RS="$NO/restact-x86_64-unknown-linux-gnu.txt"
{ has "$RS" "bitflags " && ! has "$RS" "tokio"; } && ok "restact carries only the client graph" || bad "restact carries only the client graph"
C="$NO/restact-conformance-aarch64-apple-darwin.txt"
{ has "$C" "bitflags " && has "$C" "wit-bindgen-rt "; } && ok "restact-conformance adds the shipped fixtures' graphs" || bad "restact-conformance adds the fixtures' graphs (wit-bindgen-rt)"
RN="$NO/restactd-runners.txt"
if has "$RN" "wasm-crate-a " && has "$RN" "wasm-crate-b " && has "$RN" "rquickjs-sys " && has "$RN" "monty " && ! has "$RN" "tokio"; then
  ok "the runners file is the union of js, py and wasm-runner (default and --no-default-features), no host crates"
else bad "the runners file is the union of the three runners"; fi
{ has "$RN" "wasi-libc (WASI SDK) 24.0" && has "$RS" "Rust standard library" && ! has "$RS" "wasi-libc"; } && ok "toolchain section: wasi-libc only where runners ship, Rust std everywhere" || bad "toolchain section scoping (wasi-libc only with runners)"
n="$(grep -c 'LLVM-EXCEPTION-FIXTURE-TEXT' "$X")"
python3 - "$X" <<'PY' && ok "LLVM exception text is appended for the crate that names it, once, and not for plain Apache crates" || bad "LLVM exception append" "marker count $n"
import sys
t = open(sys.argv[1]).read()
parts = t.split("-" * 80 + "\n")
hit = [i for i, p in enumerate(parts) if "LLVM-EXCEPTION-FIXTURE-TEXT" in p]
assert len(hit) == 1, hit
used = parts[hit[0] - 1]
assert "wasmtime-internal-core" in used and "serde" not in used, used
PY
has "$X" "ittapi: BSD-3-Clause (declared GPL-2.0-only OR BSD-3-Clause)" && ok "the OR side taken for ittapi is stated" || bad "the OR side taken for ittapi is stated"
abs_hits="$(cat "$NO"/*.txt | grep -cE "/home|\.cargo|registry|$TMP")"
[ "$abs_hits" -eq 0 ] && ok "no absolute path, .cargo or registry in the outputs" || bad "$abs_hits absolute-path lines in the outputs"
perm="$(python3 -c 'import os,sys; print(oct(os.stat(sys.argv[1]).st_mode & 0o777))' "$X")"
[ "$perm" = 0o644 ] && ok "outputs are mode 0644" || bad "output mode is $perm"

# accept list and config handed to cargo-about
CFG="$(ls "$O"/cfg-*.toml | head -n 1)"
[ -n "$CFG" ] && ok "the stub saw the config it was handed" || bad "no config reached cargo-about"
acc="$(tq "$CFG" 'd.get("accepted")' 2>&1)"
[ "$acc" = "['Apache-2.0', 'MIT', 'Apache-2.0 WITH LLVM-exception', 'BSD-3-Clause', 'Unicode-3.0']" ] && ok "accepted = prefer entries first, then deny's allow list in deny's order" || bad "accepted list" "$acc"
extra_keys="$(tq "$CFG" '[k for k in ("prefer","fallback-ok","threshold","notice") if k in d]' 2>&1)"
[ "$extra_keys" = "[]" ] && ok "generator-only keys are stripped before cargo-about" || bad "generator-only keys leaked to cargo-about" "$extra_keys"
cl="$(tq "$CFG" 'd["rquickjs-sys"]["clarify"]["license"]' 2>&1)"
[ "$cl" = MIT ] && ok "clarifications and the rest of the base config are passed on" || bad "rquickjs-sys clarification passed on" "$cl"
[ "$(tq "$CFG" 'd.get("ignore-dev-dependencies")' 2>&1)" = True ] && ok "ignore-dev-dependencies is passed on" || bad "ignore-dev-dependencies is passed on"

# ---- accept-list refusals ----------------------------------------------------------------------------------------------
fresh r1; printf 'accepted = ["MIT"]\n' >> "$R/release/notices/about.base.toml"
nt --generate; wantfail "a base config that sets accepted is refused" 'accepted'
fresh r2; edit "$R/release/notices/about.base.toml" 's/^prefer = .*/prefer = ["GPL-3.0-only"]/'
nt --generate; wantfail "a prefer entry deny.toml does not allow is refused" 'GPL-3.0-only|prefer'
fresh r3; edit "$R/release/notices/about.base.toml" 's/^ignore-dev-dependencies = true/ignore-dev-dependencies = true\nthreshold = 0.9/'
nt --generate; wantfail "a threshold other than deny's is refused" 'threshold'
fresh r4; edit "$R/deny.toml" 's/^exceptions = \[\]/exceptions = [{ name = "ring", allow = ["OpenSSL"] }]/'
nt --generate; wantok "a deny exception does not stop the run"
c4="$(ls "$O"/cfg-*.toml | head -n 1)"
[ "$(tq "$c4" 'd["ring"]["accepted"]' 2>&1)" = "['OpenSSL']" ] && ok "a deny exception becomes the crate's own accepted list" || bad "deny exception becomes per-crate accepted"
fresh r5; AV=0.9.2 nt --generate; wantfail "a cargo-about other than 0.9.3 is refused" '0\.9\.3'

# ---- renderer gates ----------------------------------------------------------------------------------------------------
fresh f1; python3 "$MUT" "$FXD" "$REG" add fbmit 1.0.0 MIT --fallback
nt --generate; wantfail "a canonical-text fallback outside fallback-ok fails, naming the crate" 'fbmit'
fresh f2; python3 "$MUT" "$FXD" "$REG" add fbmit 1.0.0 MIT --fallback; edit "$R/release/notices/about.base.toml" 's/^fallback-ok = .*/fallback-ok = ["Apache-2.0", "MIT"]/'
nt --generate; wantok "the same fallback passes once its licence is in fallback-ok"
fresh f3; python3 "$MUT" "$FXD" "$REG" add noticey 1.0.0 MIT --notice
nt --generate; wantfail "an unreviewed NOTICE file fails, naming crate and file" 'noticey.*NOTICE|NOTICE.*noticey'
fresh f4; python3 "$MUT" "$FXD" "$REG" add noticey 1.0.0 MIT --notice
printf '\n[[notice]]\ncrate = "noticey"\npath = "NOTICE"\ncarry = true\nevidence = "fixture review"\n' >> "$R/release/notices/about.base.toml"
nt --generate; wantok "a reviewed NOTICE passes"
has "$R/release/notices/restactd-x86_64-unknown-linux-gnu.txt" "NOTICE-FIXTURE-TEXT of noticey" && ok "a reviewed carry=true NOTICE is carried into the output" || bad "a reviewed carry=true NOTICE is carried"
has "$R/release/notices/restactd-x86_64-unknown-linux-gnu.txt" "wasi-libc provenance note" && bad "a carry=false NOTICE stays out of the output" || ok "a carry=false NOTICE (rquickjs-sys) stays out of the output"
fresh f5; python3 "$MUT" "$FXD" "$REG" retext rquickjs "RQUICKJS-CHANGED-TEXT"
nt --generate; wantfail "an alias whose source text changed (sha mismatch) fails, naming the crate" 'rquickjs'
fresh f6; python3 "$MUT" "$FXD" "$REG" bump monty 1.4.0 1.5.0
nt --generate; wantfail "a vendored text for another version than the graph's fails, naming the crate" 'monty'
fresh f7; printf 'tampered\n' >> "$R/release/notices/texts/monty-MIT.txt"
nt --generate; wantfail "a vendored text whose sha256 moved fails" 'monty|sha'

# ---- determinism -------------------------------------------------------------------------------------------------------
fresh d1; ( umask 002; nt --generate ); fresh d2; ( umask 022; nt --generate )
if diff -r "$TMP/d1/root/release/notices" "$TMP/d2/root/release/notices" >/dev/null 2>&1; then ok "the same bytes under umask 002 and 022"; else bad "outputs differ between umask 002 and 022"; fi

# ---- --check (offline) -------------------------------------------------------------------------------------------------
clone c0; nt --check
wantok "--check passes on freshly generated files"
[ ! -s "$O/calls.log" ] && ok "--check runs no cargo and no cargo-about" || bad "--check ran a tool: $(head -n 2 "$O/calls.log" | tr '\n' '|')"
clone c1; printf 'x\n' >> "$R/release/notices/restact-x86_64-unknown-linux-gnu.txt"; nt --check
wantfail "a tampered output fails and says to run make notices" 'make notices'
clone c2; rm "$R/release/notices/restact-conformance-aarch64-apple-darwin.txt"; nt --check
wantfail "a missing file fails, naming it" 'restact-conformance-aarch64-apple-darwin'
clone c3; rm "$R/release/notices/fingerprint.txt"; nt --check
wantfail "a missing fingerprint.txt fails" 'fingerprint'
clone c4; printf 'x\n' > "$R/release/notices/restactd-extra.txt"; nt --check
wantfail "an extra file fails, naming it" 'restactd-extra'
clone c5; printf '# edited\n' >> "$R/release/notices/about.base.toml"; nt --check
wantfail "an edited base config without a regenerate fails" 'about\.base|make notices'
clone c6; printf '# edited\n' >> "$R/release/notices/texts/llvm-exception.txt"; nt --check
wantfail "an edited text file without a regenerate fails" 'llvm-exception|texts|make notices'
clone c7; printf '# edited\n' >> "$R/scripts/release/notices.py"; nt --check
wantfail "an edited generator script without a regenerate fails" 'notices\.py|make notices'
clone c8; edit "$R/Cargo.lock" 's/1\.40\.0/1.41.0/'; nt --check
wantok "a dependency bump in Cargo.lock does not fail --check (lockfiles are not hashed)"
clone c9; edit "$R/scripts/release/checksums.sh" 's/aarch64-apple-darwin" DOCS=1/aarch64-apple-darwin riscv64gc-unknown-linux-gnu" DOCS=1/'; nt --check
wantfail "drift: a target added to checksums.sh TARGETS fails" 'checksums\.sh|TARGETS|riscv64'
clone c10; edit "$R/scripts/release/build-binaries.sh" 's/--features openbao,otel,postgres/--features openbao,otel/'; nt --check
wantfail "drift: build-binaries.sh --features changed fails" 'build-binaries|features'
clone c11; edit "$R/scripts/release/package.sh" 's/"restact-conformance": "restact-conformance"}/"restact-conformance": "restact-conformance", "restact-extra": "restact-extra"}/'; nt --check
wantfail "drift: a product added to package.sh fails" 'package\.sh|restact-extra|product'
clone c12; lock monty@1.5.0 > "$R/examples/py-runner/Cargo.lock"; nt --check
wantfail "vendored-text tie: a vendored-text crate whose Cargo.lock version moved fails, naming it" 'monty'
clone c13; lock rquickjs@0.15.0 rquickjs-core@0.14.0 rquickjs-sys@0.14.0 > "$R/examples/js-runner/Cargo.lock"; nt --check
wantfail "vendored-text tie: an alias source crate whose version moved fails" 'rquickjs'
clone c14; printf '[toolchain]\nchannel = "1.100.0"\n' > "$R/rust-toolchain.toml"; nt --check
wantfail "toolchain tie: a Rust toolchain bump fails until the section is renewed" 'rust|1\.99\.1|1\.100\.0'
clone c14b; python3 - "$R/release/notices/texts.toml" <<'PY'
import re, sys
p = sys.argv[1]
s = open(p).read()
open(p, "w").write(re.sub(r"\[toolchain\.component\.crates\]\n(?:.+\n)+", "", s))
PY
nt --check
wantfail "standard library crates: --check refuses a section that names none" 'names no crates'
clone c15; printf 'WASI_SDK_VERSION=25.0\n' > "$R/release/versions.env"; nt --check
wantfail "toolchain tie: a WASI SDK bump fails until the section is renewed" 'wasi|24\.0|25\.0'
clone c16; edit "$R/scripts/build-js-runner.sh" 's/--target wasm32-wasip2/--target wasm32-unknown-unknown/'; nt --check
wantfail "js-runner target: the js-runner building for a target that links wasi-libc's libc.a fails" 'js-runner|wasm32|wasi-libc|NOTICE'
clone c17; edit "$R/scripts/release/runners-inner.sh" 's/cd examples\/js-runner \&\& CFLAGS_wasm32_wasip2="\([^"]*\)" RUSTFLAGS="\([^"]*\)" cargo component build --locked --release --target wasm32-wasip2/cd examples\/js-runner \&\& cargo component build --locked --release --target wasm32-unknown-unknown/'; nt --check
wantfail "js-runner target: the release build script's js-runner target is checked too" 'js-runner|wasm32|wasi-libc|NOTICE'
clone c18; printf 'accepted = ["MIT"]\n' >> "$R/release/notices/about.base.toml"; nt --check
wantfail "--check refuses a base config that sets accepted" 'accepted'
clone c19; edit "$R/release/notices/about.base.toml" '/^evidence = /d'; nt --check
wantfail "a reviewed NOTICE without evidence is refused" 'evidence'
clone c20; nt --bogus; [ "$RC" -eq 2 ] && ok "an unknown mode is a usage error (2)" || bad "unknown mode exit code" "rc=$RC"

# ---- --verify ----------------------------------------------------------------------------------------------------------
clone v1; nt --verify; wantok "--verify regenerates and matches"
want_calls "--verify really regenerates (cargo-about ran)" '^about generate '
clone v2; printf 'x\n' >> "$R/release/notices/restactd-runners.txt"; nt --verify
wantfail "--verify fails on a changed output" 'restactd-runners|make notices'

# ---- --fingerprint-check -----------------------------------------------------------------------------------------------
T=x86_64-unknown-linux-gnu
grep -q 'devonly' "$NO/fingerprint.txt" && bad "fingerprint.txt leaves out dev-only crates" || ok "fingerprint.txt leaves out dev-only crates"
grep -q 'tokio' "$NO/fingerprint.txt" && ok "fingerprint.txt has one line per graph crate name" || bad "fingerprint.txt has tokio"
clone p0; nt --fingerprint-check --target $T
wantok "fingerprint-check passes on unchanged inputs"
{ grep -q '^cargo fetch' "$O/calls.log" && grep -q '^cargo metadata' "$O/calls.log" && ! grep -q '^about' "$O/calls.log"; } \
  && ok "fingerprint-check uses cargo fetch and cargo metadata, never cargo-about" || bad "fingerprint-check tool use" "$(cut -c1-60 "$O/calls.log" | sort -u | head -n 4 | tr '\n' '|')"
SYS=sysroot/lib/rustlib
clone p0a; : > "$FXD/$SYS/$T/lib/libnewstd-0123456789abcdef.rlib"; nt --fingerprint-check --target $T
wantfail "standard library crates: one the installed toolchain adds fails, naming it" 'newstd'
clone p0b; : > "$FXD/$SYS/wasm32-wasip2/lib/libwasip2-0123456789abcdef.rlib"; nt --fingerprint-check --target $T
wantfail "standard library crates: the runners' target is checked too" 'wasip2'
for d in $T wasm32-wasip2; do
  clone "p0c-$d"; rm -r "${FXD:?}/$SYS/$d"; nt --fingerprint-check --target $T
  wantfail "standard library crates: a toolchain without the library of $d fails, it does not pass unchecked" 'lacks the Rust standard library'
done
clone p1; python3 "$MUT" "$FXD" "$REG" bump tokio 1.40.0 1.41.0; nt --fingerprint-check --target $T
wantok "a version-only bump (same expression, same licence files) passes"
clone p2; python3 "$MUT" "$FXD" "$REG" add newcrate 0.1.0 MIT; nt --fingerprint-check --target $T
wantfail "an added crate fails, naming it" 'newcrate'
clone p3; python3 "$MUT" "$FXD" "$REG" remove landlock; nt --fingerprint-check --target $T
wantfail "a removed crate fails, naming it" 'landlock'
clone p4; python3 "$MUT" "$FXD" "$REG" setlic tokio "MIT OR Apache-2.0"; nt --fingerprint-check --target $T
wantfail "a changed licence expression fails, naming the crate" 'tokio'
clone p5; printf 'A DIFFERENT LICENCE TEXT\n' > "$REG/tokio-1.40.0/LICENSE"; nt --fingerprint-check --target $T
wantfail "a changed licence text fails, naming the crate" 'tokio'
clone p6; printf 'a notice\n' > "$REG/tokio-1.40.0/NOTICE"; nt --fingerprint-check --target $T
wantfail "an unreviewed NOTICE file appearing in a crate fails" 'tokio.*NOTICE|NOTICE.*tokio|NOTICE'

# ---- --graph-check -----------------------------------------------------------------------------------------------------
clone g0; nt --graph-check --target $T
wantok "graph-check passes when every crate is in the index"
want_calls "graph-check asks cargo tree for normal+build edges, locked, for the target" "^cargo tree .*-e normal,build.*--locked.*--target $T|^cargo tree .*--target $T.*-e normal,build"
clone g1; TREE_EXTRA="newcrate v0.1.0" nt --graph-check --target $T
wantfail "a crate absent from the file's index fails, naming it" 'newcrate'

# ---- licence texts taken from in-crate files that are not root licence files ------------------------------------------------
# ring, schemars, encoding_rs and tracing-core ship licence text in src/**: cargo-about reads those files, so the fingerprint
# records and hashes each one, and a refusal names the crate and the path.
SP=src/lic/HEADER.txt
fresh sp; python3 "$MUT" "$FXD" "$REG" add srccrate 0.1.0 MIT --srcpath "$SP" --text 'HEADER-FIXTURE permission is hereby granted'
nt --generate
wantok "generate succeeds for a crate whose licence text is an in-crate non-root file"
has "$R/release/notices/fingerprint.txt" "$SP=" && ok "the fingerprint records the in-crate path with its hash" || bad "the fingerprint records $SP="
grep -E "^host@$T	srccrate	" "$R/release/notices/fingerprint.txt" | grep -qE "	$SP=[0-9a-f]{64}$" \
  && ok "the recorded path is a fifth column on the crate's own row" || bad "the recorded path is a fifth column of the srccrate row"
grep -qE '^host@[^	]*	tokio	[^	]*	[^	]*	-$' "$R/release/notices/fingerprint.txt" && ok "a crate with only root licence files records no path" || bad "tokio's row records no path"
cloneof sp s0; nt --fingerprint-check --target $T
wantok "fingerprint-check passes on unchanged recorded paths"
cloneof sp s1; python3 "$MUT" "$FXD" "$REG" bump srccrate 0.1.0 0.1.1; nt --fingerprint-check --target $T
wantok "a version-only bump that leaves every recorded in-crate file unchanged passes"
cloneof sp s2; python3 "$MUT" "$FXD" "$REG" bump srccrate 0.1.0 0.1.1; printf 'HEADER-FIXTURE changed in 0.1.1\n' > "$REG/srccrate-0.1.1/$SP"; nt --fingerprint-check --target $T
wantfail "a bump that changes a recorded in-crate file fails, naming the crate and the path" "srccrate.*$SP|$SP.*srccrate"
cloneof sp s3; python3 "$MUT" "$FXD" "$REG" bump srccrate 0.1.0 0.1.1; rm "$REG/srccrate-0.1.1/$SP"; nt --fingerprint-check --target $T
wantfail "a bump that drops a recorded in-crate file fails, naming the crate and the path" "srccrate.*(lost|gone).*$SP|$SP.*srccrate"
cloneof sp s4; python3 "$MUT" "$FXD" "$REG" bump srccrate 0.1.0 0.1.1; mkdir -p "$REG/srccrate-0.1.1/src/other"; printf 'unrelated source\n' > "$REG/srccrate-0.1.1/src/other/x.rs"; nt --fingerprint-check --target $T
wantok "an unrelated new source file does not trip the fingerprint (only --verify sees a newly added licence-bearing file)"
fresh rp; python3 "$MUT" "$FXD" "$REG" add sharedcrate 0.1.0 MIT --srcpath "$SP" --reportas tokio-1.40.0/LICENSE --text 'HEADER-FIXTURE permission is hereby granted'
nt --generate
wantok "generate succeeds when cargo-about reports a licence file from another crate and the crate holds the same text in a nested file"
grep -E "^host@$T	sharedcrate	" "$R/release/notices/fingerprint.txt" | grep -qE "	$SP=[0-9a-f]{64}$" \
  && ok "the crate's own nested file with the same text is the recorded source" || bad "the crate's own nested file with the same text is the recorded source"
fresh sl; python3 "$MUT" "$FXD" "$REG" add slicecrate 0.1.0 MIT --text 'SLICE-FIXTURE permission is hereby granted'
printf 'WHOLE-FILE-FIXTURE preamble\nSLICE-FIXTURE permission is hereby granted\nepilogue\n' > "$REG/slicecrate-0.1.0/LICENSE"
nt --generate
wantok "generate succeeds when the text is a slice of a root licence file cargo-about names"
fresh ps; python3 "$MUT" "$FXD" "$REG" add partcrate 0.1.0 MIT --srcpath src/README.md --text 'PART-FIXTURE permission is hereby granted'
printf 'PART-FIXTURE readme preamble\nPART-FIXTURE permission is hereby granted\nmore readme\n' > "$REG/partcrate-0.1.0/src/README.md"
nt --generate
wantok "generate succeeds when the text is a slice of an uncovered in-crate file cargo-about names"
grep -E "^host@$T	partcrate	" "$R/release/notices/fingerprint.txt" | grep -qE "	src/README.md=[0-9a-f]{64}$" \
  && ok "an uncovered in-crate file holding the text as part of it is the recorded source" || bad "an uncovered in-crate file holding the text as part of it is the recorded source"
fresh dg; python3 "$MUT" "$FXD" "$REG" add dangcrate 0.1.0 MIT --srcpath "$SP" --text 'HEADER-FIXTURE permission is hereby granted'
ln -s nowhere-at-all "$REG/dangcrate-0.1.0/src/dangling"
nt --generate
wantok "generate skips a dangling symlink in a crate while looking for a licence text"
fresh so; python3 "$MUT" "$FXD" "$REG" add outcrate 0.1.0 MIT --srcpath ../outside/LICENSE --text 'OUTSIDE-FIXTURE'
nt --generate
wantfail "generate refuses a crate whose licence text cannot be traced to one of its own files" 'outcrate.*cannot tell'
fresh ao; python3 "$MUT" "$FXD" "$REG" add ghostcrate 0.1.0 MIT --about-only
nt --generate
wantfail "generate refuses a crate the notices would ship but the fingerprint graph lacks" 'ghostcrate.*fingerprint'

# ---- a licence text a crate holds in more than one file ------------------------------------------------------------------
# cargo-about names one file per distinct text, and which one depends on the directory walk order of the file system, so the
# fingerprint row must be a function of the crate's files and the text, never of the file cargo-about named.
DT='DUPTEXT-FIXTURE permission is hereby granted'
N1=src/lic/a/HEADER.txt
N2=src/lic/b/HEADER.txt
named() { # named REGPATH : cargo-about names that registry file as the source of dupcrate's text
  python3 - "$FXD/about/host.json" "$1" <<'PY'
import json, sys
p, rel = sys.argv[1:]
d = json.load(open(p))
n = 0
for lic in d["licenses"]:
    if any(u["crate"]["name"] == "dupcrate" for u in lic["used_by"]):
        lic["source_path"] = "@REG@/" + rel
        n += 1
assert n == 1, "dupcrate has %d licence items" % n
open(p, "w").write(json.dumps(d, indent=1, sort_keys=True) + "\n")
PY
}
duprow() { grep -E "^host@$T	dupcrate	" "$R/release/notices/fingerprint.txt" | cut -f5; }
dupgen() { # dupgen NAME ROOT(yes|no) NAMED : dupcrate holds the text in N1 and (yes) its root LICENSE or (no) N2; then generate
  fresh "$1"
  if [ "$2" = yes ]; then
    python3 "$MUT" "$FXD" "$REG" add dupcrate 0.1.0 MIT --text "$DT"
    mkdir -p "$REG/dupcrate-0.1.0/$(dirname "$N1")"; printf '%s' "$DT" > "$REG/dupcrate-0.1.0/$N1"
  else
    python3 "$MUT" "$FXD" "$REG" add dupcrate 0.1.0 MIT --srcpath "$N1" --text "$DT"
    mkdir -p "$REG/dupcrate-0.1.0/$(dirname "$N2")"; printf '%s' "$DT" > "$REG/dupcrate-0.1.0/$N2"
  fi
  named "$3"
  nt --generate
}
dupgen dr1 yes dupcrate-0.1.0/LICENSE;  wantok "generate succeeds when cargo-about names the root licence file of a crate that repeats the text in a nested file"; RA="$(duprow)"
dupgen dr2 yes "dupcrate-0.1.0/$N1";    wantok "generate succeeds when cargo-about names the nested copy of a text the root licence file also holds"; RB="$(duprow)"
dupgen dr3 yes tokio-1.40.0/LICENSE;    wantok "generate succeeds when cargo-about names another crate's file for a text the crate holds at its root and nested"; RC3="$(duprow)"
[ "$RA" = "-" ] && ok "a text a root licence file holds records no path, however the crate repeats it" || bad "a text a root licence file holds records no path" "row=[$RA]"
[ "$RB" = "$RA" ] && ok "naming the nested copy of a root-held text gives the same row as naming the root file" || bad "naming the nested copy of a root-held text gives the same row as naming the root file" "root=[$RA] nested=[$RB]"
[ "$RC3" = "$RA" ] && ok "naming another crate's file for a root-held text gives the same row as naming the root file" || bad "naming another crate's file for a root-held text gives the same row as naming the root file" "root=[$RA] other=[$RC3]"
dupgen db1 no "dupcrate-0.1.0/$N1";     wantok "generate succeeds when cargo-about names the first of two nested copies"; RD1="$(duprow)"
dupgen db2 no "dupcrate-0.1.0/$N2";     wantok "generate succeeds when cargo-about names the second of two nested copies"; RD2="$(duprow)"
dupgen db3 no tokio-1.40.0/LICENSE;     wantok "generate succeeds when cargo-about names another crate's file for a text held in two nested files"; RD3="$(duprow)"
[ "$RD1" = "$RD2" ] && ok "two nested copies of a text give the same row whichever one cargo-about names" || bad "two nested copies of a text give the same row whichever one cargo-about names" "first=[$RD1] second=[$RD2]"
[ "$RD1" = "$RD3" ] && ok "two nested copies of a text give the same row when another crate's file is named" || bad "two nested copies of a text give the same row when another crate's file is named" "first=[$RD1] other=[$RD3]"
case "$RD1" in *"$N1="*"$N2="*|*"$N2="*"$N1="*) ok "two nested copies of a text with no root copy are both recorded, path=sha256 each";;
  *) bad "two nested copies of a text with no root copy are both recorded" "row=[$RD1]";; esac

# On a mismatch the diffs of the differing files go to stderr before the `notices:` line, capped at VCAP lines in all.
# On a mismatch the diff of each differing file goes to stderr before the `notices:` line, capped at VCAP lines.
VCAP=200
clone vd1; printf 'CHANGED-LINE-FIXTURE\n' >> "$R/release/notices/restactd-runners.txt"; nt --verify
printf '%s\n' "$ERR" | grep -qE '^--- .*restactd-runners' && printf '%s\n' "$ERR" | grep -qE '^\+\+\+ .*restactd-runners' \
  && ok "--verify prints unified diff headers naming the differing file" || bad "--verify prints unified diff headers naming the differing file" "stderr=[$(printf '%s' "$ERR" | head -n 3 | tr '\n' '|')]"
printf '%s\n' "$ERR" | grep -qE '^[-+]CHANGED-LINE-FIXTURE$' && ok "--verify's diff shows the changed line" || bad "--verify's diff shows the changed line"
dl="$(printf '%s\n' "$ERR" | grep -nE '^\+\+\+ ' | head -n 1 | cut -d: -f1)"; nl="$(printf '%s\n' "$ERR" | grep -nE '^notices: .*differs from a fresh regeneration' | head -n 1 | cut -d: -f1)"
[ -n "$dl" ] && [ -n "$nl" ] && [ "$dl" -lt "$nl" ] && ok "--verify prints the diff before the 'differs from a fresh regeneration' line" || bad "--verify prints the diff before the 'differs from a fresh regeneration' line" "diff line=[$dl] notices line=[$nl]"
[ "$RC" -eq 1 ] && ok "--verify still exits 1 on a mismatch" || bad "--verify still exits 1 on a mismatch" "rc=$RC"
clone vd2; seq 1 5000 | sed 's/^/DIFFERENT-LINE-FIXTURE /' > "$R/release/notices/restactd-runners.txt"; nt --verify
n="$(printf '%s\n' "$ERR" | wc -l)"
[ "$n" -le $((VCAP + 20)) ] && ok "--verify caps a long diff (at about $VCAP lines)" || bad "--verify caps a long diff (at about $VCAP lines)" "stderr has $n lines"
printf '%s\n' "$ERR" | grep -qE '^--- .*restactd-runners' && printf '%s\n' "$ERR" | grep -qiE 'truncat|capped|more lines|omitted' \
  && ok "--verify marks a capped diff as truncated" || bad "--verify marks a capped diff as truncated" "stderr head=[$(printf '%s' "$ERR" | head -n 2 | tr '\n' '|')]"
clone vd3; for f in restactd-runners.txt restactd-x86_64-unknown-linux-gnu.txt; do seq 1 5000 | sed 's/^/DIFFERENT-LINE-FIXTURE /' > "$R/release/notices/$f"; done; nt --verify
n="$(printf '%s\n' "$ERR" | wc -l)"
[ "$n" -le $((VCAP + 20)) ] && ok "--verify spends one line budget across several differing files" || bad "--verify spends one line budget across several differing files" "stderr has $n lines"
clone vd4; printf '%s' "$(cat "$R/release/notices/restactd-runners.txt")" > "$R/release/notices/restactd-runners.txt"; nt --verify
printf '%s\n' "$ERR" | grep -qE 'only in line endings or the final newline' && printf '%s\n' "$ERR" | grep -q 'restactd-runners' \
  && ok "--verify says so when a file differs only in line endings or the final newline" || bad "--verify says so when a file differs only in line endings or the final newline" "stderr=[$(printf '%s' "$ERR" | head -n 3 | tr '\n' '|')]"

# ---- the LLVM exception is appended once -------------------------------------------------------------------------------------
M='LLVM Exceptions to the Apache 2.0 License'
X='LLVM-EXCEPTION-FIXTURE-TEXT'
base_n="$(grep -c "$X" "$NO/restactd-x86_64-unknown-linux-gnu.txt")"
fresh lv; python3 "$MUT" "$FXD" "$REG" add llvmcrate 0.1.0 "Apache-2.0 WITH LLVM-exception" --text "Apache licence body
---- $M ----
the crate's own copy of the exception"
nt --generate
wantok "generate succeeds for an LLVM-exception crate that ships its own copy of the exception"
lv_n="$(grep -c "$X" "$R/release/notices/restactd-x86_64-unknown-linux-gnu.txt")"
[ "$lv_n" -eq "$base_n" ] && ok "a crate's own copy of the LLVM exception is not appended a second time" \
  || bad "a crate's own copy of the LLVM exception is not appended a second time" "the exception text appears $lv_n times, the baseline has $base_n"

# A crate's other licence item that quotes the exception heading must not suppress the exception on its Apache item, and a
# plain Apache crate sharing that Apache text keeps its own group without the exception.
fresh lq; AP='Apache licence body shared'
python3 "$MUT" "$FXD" "$REG" add llvmquote 0.1.0 "Apache-2.0 WITH LLVM-exception OR MIT" --text "$AP" --also-text "MIT body
---- $M ----
quoted in the MIT item"
python3 "$MUT" "$FXD" "$REG" add plainapache 0.1.0 Apache-2.0 --text "$AP"
nt --generate
wantok "generate succeeds for an LLVM-exception crate whose other licence item quotes the exception heading"
python3 - "$R/release/notices/restactd-x86_64-unknown-linux-gnu.txt" <<'PY' && ok "the exception follows the Apache item of the WITH-LLVM crate and not the plain Apache crate sharing that text" || bad "LLVM exception scoped to the Apache item"
import sys
parts = open(sys.argv[1]).read().split("-" * 80 + "\n")
def group(name):
    for i, p in enumerate(parts):
        if p.startswith("Used by:") and ("  " + name + "\n") in p:
            return parts[i + 1]
    raise SystemExit("no group names " + name)
X = "LLVM-EXCEPTION-FIXTURE-TEXT"
used = [p for p in parts if p.startswith("Used by:") and "  llvmquote\n" in p]
assert any(X in parts[i + 1] and "Apache licence body shared" in parts[i + 1] for i, p in enumerate(parts) if p in used), "the Apache group of llvmquote lacks the exception"
assert X not in group("plainapache"), "the plain Apache crate's group carries the exception"
assert "plainapache" not in "".join(p for p in used if X in p)
PY

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
