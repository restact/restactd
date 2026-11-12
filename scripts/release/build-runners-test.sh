#!/usr/bin/env bash
# Static + stubbed tests for T5 (pinned, reproducible runner builds). No Docker, no compile.
# Pins: release-cut-2026-10-29 section 5 T5 / release.md 4.5. Expected interface:
#   release/versions.env          CARGO_COMPONENT_VERSION, WASI_SDK_VERSION, WASI_SDK_SHA256_X86_64
#   release/build.Dockerfile      a `runners` stage
#   scripts/release/build-runners.sh, `make release-runners`
#   scripts/build-{js,py}-runner.sh warn on stderr when cargo-component differs from the pin.
# The check-toolchain-pin rules live in scripts/check-toolchain-pin-selftest.sh.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
R="$(cd "$here/../.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/build-runners-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
chk() { # label cmd...
  local l="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$l"; else bad "$l"; fi
}

VE="$R/release/versions.env"; DF="$R/release/build.Dockerfile"; BR="$R/scripts/release/build-runners.sh"
chk "release/versions.env exists" test -f "$VE"
for k in CARGO_COMPONENT_VERSION WASI_SDK_VERSION WASI_SDK_SHA256_X86_64; do
  chk "versions.env defines $k" grep -qE "^$k=.+" "$VE"
done
chk "WASI_SDK_SHA256_X86_64 is 64 lowercase hex" grep -qE '^WASI_SDK_SHA256_X86_64=[0-9a-f]{64}$' "$VE"
chk "WASI_SDK_VERSION is an exact version (not latest)" grep -qE '^WASI_SDK_VERSION=[0-9]+(\.[0-9]+)*$' "$VE"

# --- r1 review rows: the Rust image is a literal digest-pinned FROM (so check-image-pins, check-toolchain-pin and
# Dependabot all see it), not versions.env / an ARG default ---
chk "versions.env no longer carries RUST_IMAGE (the image pin lives in the FROM line only)" sh -c "! grep -qE '^RUST_IMAGE=' '$VE'"
chk "build-runners.sh passes no RUST_IMAGE build arg" sh -c "! grep -q RUST_IMAGE '$R/scripts/release/build-runners.sh'"
chk "build.Dockerfile has no ARG RUST_IMAGE" sh -c "! grep -qE '^ARG RUST_IMAGE' '$DF'"
chk "build.Dockerfile has no FROM \${...} for the Rust image" sh -c "! grep -qE '^FROM .*\\$\\{' '$DF'"
mise_v="$(sed -nE 's/^rust = \{ version = "([^"]+)".*/\1/p' "$R/mise.toml")"
chk "runners stage is a literal FROM rust:$mise_v-<suite>@sha256:<64 hex> AS runners" \
  grep -qE "^FROM( --platform=[^ ]+)? rust:${mise_v//./\\.}-[a-z]+@sha256:[0-9a-f]{64} AS runners[[:space:]]*$" "$DF"
chk "build.Dockerfile has no '# syntax=' frontend line without an @sha256 digest" \
  sh -c "! grep -E '^# *syntax=' '$DF' | grep -qvE '@sha256:[0-9a-f]{64}'"
chk "runners stage installs no clang/llvm via apt (rquickjs-sys compiles with \$WASI_SDK/bin/clang)" \
  sh -c "! sed -e ':a;/\\\\\$/N;s/\\\\\\n//;ta' '$DF' | grep -E 'apt(-get)? install' | grep -qE 'clang|llvm'"
chk "dependabot: ONE docker entry covers / and /release (directories:) in a group, no separate /release entry" \
  python3 -I -c "
import sys, yaml
d=yaml.safe_load(open('$R/.github/dependabot.yml'))
dk=[u for u in d['updates'] if u['package-ecosystem']=='docker']
sep=[u for u in dk if u.get('directory')=='/release']
both=[u for u in dk if {'/','/release'} <= set(u.get('directories',[])) and (u.get('groups') or u.get('multi-ecosystem-group'))]
sys.exit(0 if both and not sep else 1)"

# Guards that must bite (mutants of the real Dockerfile): the SDK checksum must not be soft, and both
# runner builds must be --locked. Each check runs on the real file (must pass) and on a mutated copy (must fail).
# shellcheck disable=SC2329  # called through chk/mutant
sum_strict() { grep -qE 'sha256sum -c' "$1" && ! grep -E 'sha256sum -c' "$1" | grep -q '||' && ! grep -qE '\|\|[[:space:]]*(true|:)([[:space:]]|$)' "$1"; }
# shellcheck disable=SC2329
locked_both() { [ "$(grep -cE 'cargo component build' "$1")" -eq 2 ] && [ "$(grep -E 'cargo component build' "$1" | grep -c -- '--locked')" -eq 2 ]; }
mutant() { # label check sed-expr
  local m="$tmp/mut.Dockerfile"
  chk "$1 (real file passes)" "$2" "$DF"
  sed -E "$3" "$DF" > "$m"
  if cmp -s "$DF" "$m"; then bad "$1: mutation did not apply"
  elif "$2" "$m"; then bad "$1: mutated Dockerfile still passes the check"; else ok "$1: mutant caught"; fi
}
mutant "SDK checksum is not soft (sha256sum -c ... || true)" sum_strict 's/sha256sum -c - /sha256sum -c - || true /'
# shellcheck disable=SC2329
sum_aborts() { sed -e ':a;/\\$/N;s/\\\n//;ta' "$1" | grep -qE 'sha256sum -c -[[:space:]]*&&'; }
# shellcheck disable=SC2329
install_locked() { grep -E 'cargo install cargo-component' "$1" | grep -q -- '--locked'; }
mutant "SDK checksum failure aborts the build (sha256sum -c ... && ...)" sum_aborts 's/^([[:space:]]*)&& mkdir \/opt/\1; mkdir \/opt/'
mutant "cargo install cargo-component is --locked" install_locked 's/ --locked( --version)/\1/'
mutant "js runner build is --locked" locked_both '/js-runner/ s/ --locked//'
mutant "py runner build is --locked" locked_both '/py-runner/ s/ --locked//'
chk "scripts/build-py-runner.sh builds --locked" grep -qE '^[[:space:]]*cargo component build .*--locked' "$R/scripts/build-py-runner.sh"

# The C compile of QuickJS must not embed the build root: a file-prefix map on the C flags, appended to
# (never replacing) the caller's CFLAGS in the dev script; the Dockerfile has no caller flags to keep.
JS="$R/scripts/build-js-runner.sh"
# shellcheck disable=SC2329
maps_root() { grep -E 'CFLAGS' "$1" | grep -qE -- '-f(file|debug)-prefix-map='; }
# shellcheck disable=SC2329
appends_cflags() { grep -E 'CFLAGS_wasm32_wasip2=|TARGET_CFLAGS=' "$1" | grep -qE '\$\{?(CFLAGS_wasm32_wasip2|TARGET_CFLAGS)(:-[^}]*)?\}?'; }
chk "build-js-runner.sh passes a file-prefix map to the C compile" maps_root "$JS"
chk "build-js-runner.sh appends to the caller's C flags instead of replacing them" appends_cflags "$JS"
chk "build.Dockerfile runners stage passes a file-prefix map to the C compile" maps_root "$DF"
chk "build.Dockerfile runners stage maps its build root /src" sh -c "grep -E 'CFLAGS' '$DF' | grep -qE -- '-f(file|debug)-prefix-map=/src'"
# A flag that overrides the caller's value must be caught by the append check.
printf 'export CFLAGS_wasm32_wasip2="-ffile-prefix-map=/x=."\n' > "$tmp/override.sh"
if appends_cflags "$tmp/override.sh"; then bad "append check accepts a flag that overrides the caller's CFLAGS"; else ok "append check: override mutant caught"; fi

# Behavioural cells: run the real script against a stub cargo that records the environment `cargo component build`
# sees and creates the expected wasm. Rust panic locations embed $CARGO_HOME, and cc prefers the hyphenated
# CFLAGS_wasm32-wasip2 over the underscored name, so both must be neutralised for a path-independent runner.
sb="$tmp/stub"; mkdir -p "$sb/scripts" "$sb/examples/js-runner" "$sb/release" "$sb/bin" "$sb/home"
cp "$JS" "$sb/scripts/"; cp "$VE" "$sb/release/"
cat > "$sb/bin/cargo" <<'STUB'
#!/bin/sh
case "$*" in
  *--version*) echo "cargo-component-component 0.0.0" ;;
  *"component build"*) env > "$STUB_ENV_OUT"; mkdir -p target/wasm32-wasip2/release; : > target/wasm32-wasip2/release/js_runner.wasm ;;
esac
exit 0
STUB
printf '#!/bin/sh\necho "rustc 1.0.0"\n' > "$sb/bin/rustc"; chmod +x "$sb/bin/cargo" "$sb/bin/rustc"
# stub_run OUTFILE [VAR=value ...]: the script under a clean-ish environment plus the given variables.
stub_run() {
  local out="$1"; shift
  ( cd "$sb" && env -u CARGO_HOME -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CFLAGS -u TARGET_CFLAGS \
      -u CFLAGS_wasm32_wasip2 "CFLAGS_wasm32-wasip2=" HOME="$sb/home" PATH="$sb/bin:$PATH" STUB_ENV_OUT="$out" "$@" \
      bash scripts/build-js-runner.sh >/dev/null 2>&1 )
}
# envval FILE NAME: the value of NAME in a recorded `env` dump (empty when unset).
envval() { sed -n "s/^$2=//p" "$1" | head -1; }
# effective cc flags: the hyphenated name wins over the underscored one when set and non-empty.
cc_flags() { local h; h="$(sed -n 's/^CFLAGS_wasm32-wasip2=//p' "$1" | head -1)"; if [ -n "$h" ]; then echo "$h"; else envval "$1" CFLAGS_wasm32_wasip2; fi; }

ch="$tmp/cargohome"; mkdir -p "$ch"
stub_run "$tmp/r1.env" CARGO_HOME="$ch" RUSTFLAGS="-Ccaller-flag"
rf="$(envval "$tmp/r1.env" RUSTFLAGS)"
case "$rf" in *-Ccaller-flag*) ok "RUSTFLAGS: the caller's value survives" ;; *) bad "RUSTFLAGS lost the caller's value: '$rf'" ;; esac
case "$rf" in *"--remap-path-prefix=$ch="*) ok "RUSTFLAGS maps CARGO_HOME out of panic locations" ;; *) bad "RUSTFLAGS has no --remap-path-prefix=$ch=...: '$rf'" ;; esac
canon_set="$(printf '%s' "$rf" | tr ' ' '\n' | sed -n "s|^--remap-path-prefix=$ch=||p" | head -1)"

stub_run "$tmp/r2.env"
rf="$(envval "$tmp/r2.env" RUSTFLAGS)"
case "$rf" in *"--remap-path-prefix=$sb/home/.cargo="*) ok "RUSTFLAGS maps \$HOME/.cargo when CARGO_HOME is unset" ;; *) bad "RUSTFLAGS has no remap of \$HOME/.cargo when CARGO_HOME is unset: '$rf'" ;; esac
canon_unset="$(printf '%s' "$rf" | tr ' ' '\n' | sed -n "s|^--remap-path-prefix=$sb/home/.cargo=||p" | head -1)"
if [ -n "$canon_set" ] && [ "$canon_set" = "$canon_unset" ]; then ok "the cargo-home remap target is one canonical value"; else bad "cargo-home remap target differs between CARGO_HOME set ('$canon_set') and unset ('$canon_unset')"; fi

# CARGO_ENCODED_RUSTFLAGS (0x1f separated) takes precedence over RUSTFLAGS, so the remap must reach it.
us="$(printf '\037')"
stub_run "$tmp/r3.env" CARGO_HOME="$ch" "CARGO_ENCODED_RUSTFLAGS=-Ccaller-enc${us}-Cother"
enc="$(envval "$tmp/r3.env" CARGO_ENCODED_RUSTFLAGS)"
case "$enc" in *-Ccaller-enc*-Cother*) ok "CARGO_ENCODED_RUSTFLAGS: the caller's value survives" ;; *) bad "CARGO_ENCODED_RUSTFLAGS lost the caller's value: '$enc'" ;; esac
case "$enc" in *"--remap-path-prefix=$ch="*) ok "CARGO_ENCODED_RUSTFLAGS carries the cargo-home remap" ;; *) bad "CARGO_ENCODED_RUSTFLAGS has no remap of $ch: '$enc'" ;; esac

stub_run "$tmp/r4.env" "CFLAGS_wasm32-wasip2=-DCALLER"
cf="$(cc_flags "$tmp/r4.env")"
case "$cf" in *-DCALLER*) ok "hyphenated CFLAGS_wasm32-wasip2: the caller's flag reaches cc" ;; *) bad "hyphenated CFLAGS: caller's -DCALLER lost from effective cc flags: '$cf'" ;; esac
case "$cf" in *-ffile-prefix-map=*) ok "hyphenated CFLAGS_wasm32-wasip2 does not bypass the file-prefix map" ;; *) bad "hyphenated CFLAGS bypasses the file-prefix map: '$cf'" ;; esac

# The release image must map its cargo home to the same canonical value the dev script uses.
df_canon="$(grep -oE -- '--remap-path-prefix=/usr/local/cargo=[^ "]+' "$DF" | head -1 | sed 's|^--remap-path-prefix=/usr/local/cargo=||')"
if [ -n "$df_canon" ] && [ "$df_canon" = "$canon_set" ]; then ok "build.Dockerfile runners stage remaps /usr/local/cargo to the script's canonical value"
else bad "build.Dockerfile must remap /usr/local/cargo to the script's value ('$canon_set'); found '$df_canon'"; fi

chk "release/build.Dockerfile exists" test -f "$DF"
chk "build.Dockerfile has a runners stage" grep -qiE '^FROM .* AS runners[[:space:]]*$' "$DF"
chk "runners stage verifies the WASI SDK checksum (sha256sum -c / shasum -c)" grep -qE 'sha256sum -c|shasum -a 256 -c' "$DF"
chk "runners stage builds --locked" grep -qE 'component build .*--locked|--locked .*component build' "$DF"
chk "runners stage sets WASI_SDK so rquickjs-sys never downloads one" grep -qE 'WASI_SDK(_PATH)?=|ENV WASI_SDK' "$DF"
chk "runners stage builds at a fixed /src path" grep -qE 'WORKDIR /src|/src' "$DF"
chk "build.Dockerfile takes its pins from versions.env (no inline floating cargo-component)" \
  sh -c "test -f '$DF' && ! grep -E 'cargo install cargo-component' '$DF' | grep -vqE -- '--version|CARGO_COMPONENT_VERSION'"

chk "scripts/release/build-runners.sh exists and is executable" test -x "$BR"
chk "build-runners.sh parses (bash -n)" bash -n "$BR"
chk "build-runners.sh builds for --platform linux/amd64 (the FROM carries no --platform)" grep -q -- "--platform linux/amd64" "$BR"
chk "build.Dockerfile FROM carries no --platform flag" sh -c "! grep -qE '^FROM --platform' '$DF'"
chk "build-runners.sh reads release/versions.env" grep -q 'versions.env' "$BR"
chk "build-runners.sh uses release/build.Dockerfile" grep -q 'build.Dockerfile' "$BR"
if command -v shellcheck >/dev/null 2>&1; then chk "build-runners.sh is shellcheck-clean" shellcheck "$BR"; fi

chk "Makefile has a release-runners target" grep -qE '^release-runners:' "$R/Makefile"
chk "make release-runners calls build-runners.sh" sh -c "grep -A3 -E '^release-runners:' '$R/Makefile' | grep -q build-runners.sh"
chk "dependabot docker ecosystem covers /release" \
  python3 -c "
import re,sys
t=open('$R/.github/dependabot.yml').read()
blocks=re.split(r'\n  - package-ecosystem:', t)
sys.exit(0 if any(b.lstrip().startswith('\"docker\"') and re.search(r'/release', b) for b in blocks) else 1)"

# Pin-mismatch warning in the dev runner scripts: run a copy in a throwaway tree with a stub cargo/rustc.
for r in js py; do
  t="$tmp/$r"; mkdir -p "$t/scripts" "$t/examples/$r-runner" "$t/release" "$t/bin"
  cp "$R/scripts/build-$r-runner.sh" "$t/scripts/"
  printf 'RUST_IMAGE=rust:1.99.1-trixie@sha256:%s\nCARGO_COMPONENT_VERSION=0.21.1\nWASI_SDK_VERSION=24.0\nWASI_SDK_SHA256_X86_64=%s\n' \
    "$(printf 'a%.0s' $(seq 64))" "$(printf 'b%.0s' $(seq 64))" > "$t/release/versions.env"
  printf '#!/bin/sh\ncase "$*" in\n *--version*) echo "cargo-component-component $FAKE_CC";; *) exit 0;; esac\n' > "$t/bin/cargo"
  printf '#!/bin/sh\necho "rustc 1.99.1"\n' > "$t/bin/rustc"; chmod +x "$t/bin/cargo" "$t/bin/rustc"
  # mismatch -> warning on stderr naming cargo-component, the installed and the pinned version
  ERR="$(cd "$t" && PATH="$t/bin:$PATH" FAKE_CC=0.20.0 bash scripts/build-$r-runner.sh 2>&1 >/dev/null)"
  if printf '%s' "$ERR" | grep -qi 'warn' && printf '%s' "$ERR" | grep -q '0\.20\.0' && printf '%s' "$ERR" | grep -q '0\.21\.1'; then
    ok "build-$r-runner.sh warns when cargo-component 0.20.0 != pin 0.21.1"
  else bad "build-$r-runner.sh must warn (stderr) naming 0.20.0 and the pin 0.21.1; got: $ERR"; fi
  # match -> no warning
  ERR="$(cd "$t" && PATH="$t/bin:$PATH" FAKE_CC=0.21.1 bash scripts/build-$r-runner.sh 2>&1 >/dev/null)"
  if printf '%s' "$ERR" | grep -qi 'warn'; then bad "build-$r-runner.sh warned although cargo-component matches the pin: $ERR"
  else ok "build-$r-runner.sh is silent when cargo-component == pin"; fi
done
exit "$fail"
