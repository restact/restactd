#!/usr/bin/env bash
# Static + stubbed tests for T5 (pinned, reproducible runner builds). No Docker, no compile.
# Pins: release-cut-2026-10-29 section 5 T5 / release.md 4.5. Expected interface:
#   release/versions.env          CARGO_COMPONENT_VERSION, WASI_SDK_VERSION, WASI_SDK_SHA256_X86_64
#   release/build.Dockerfile      a `runners` stage that runs scripts/release/runners-inner.sh
#   scripts/release/runners-inner.sh   the toolchain (checksum-verified WASI SDK) and the two --locked runner builds,
#                                 run by the dev Dockerfile's `runners` stage as well (restact#795)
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
RI="$R/scripts/release/runners-inner.sh"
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

# Guards that must bite (mutants of the real runners-inner.sh, which holds the runner steps both Dockerfiles run): the
# SDK checksum must not be soft, and both runner builds must be --locked. Each check runs on the real file (must pass)
# and on a mutated copy (must fail).
# shellcheck disable=SC2329  # called through chk/mutant
sum_strict() { grep -qE 'sha256sum -c' "$1" && ! grep -E 'sha256sum -c' "$1" | grep -q '||' && ! grep -qE '\|\|[[:space:]]*(true|:)([[:space:]]|$)' "$1"; }
# shellcheck disable=SC2329
locked_both() { [ "$(grep -cE 'cargo component build' "$1")" -eq 2 ] && [ "$(grep -E 'cargo component build' "$1" | grep -c -- '--locked')" -eq 2 ]; }
mutant() { # label check sed-expr
  local m="$tmp/mut.sh"
  chk "$1 (real file passes)" "$2" "$RI"
  sed -E "$3" "$RI" > "$m"
  if cmp -s "$RI" "$m"; then bad "$1: mutation did not apply"
  elif "$2" "$m"; then bad "$1: mutated runners-inner.sh still passes the check"; else ok "$1: mutant caught"; fi
}
mutant "SDK checksum is not soft (sha256sum -c ... || true)" sum_strict 's/sha256sum -c -$/sha256sum -c - || true/'
# shellcheck disable=SC2329
sum_aborts() { grep -qE '^set -[a-z]*e' "$1" && grep -qE '^[[:space:]]*echo [^|]*\| sha256sum -c -[[:space:]]*$' "$1"; }
# shellcheck disable=SC2329
install_locked() { grep -E 'cargo install cargo-component' "$1" | grep -q -- '--locked'; }
mutant "SDK checksum failure aborts the build (its own statement under set -e)" sum_aborts 's/^set -euo pipefail/set -uo pipefail/'
mutant "SDK checksum failure aborts the build (not hidden in an if / && chain)" sum_aborts 's/(sha256sum -c -)$/\1 \&\& true/'
mutant "cargo install cargo-component is --locked" install_locked 's/ --locked( --version)/\1/'
mutant "js runner build is --locked" locked_both '/js-runner/ s/ --locked//'
mutant "py runner build is --locked" locked_both '/py-runner/ s/ --locked//'
chk "scripts/build-py-runner.sh builds --locked" grep -qE '^[[:space:]]*cargo component build .*--locked' "$R/scripts/build-py-runner.sh"

JS="$R/scripts/build-js-runner.sh"

# Behavioural cells: run the real script against a stub cargo that records the environment `cargo component build`
# sees and creates the expected wasm. Rust panic locations embed $CARGO_HOME and QuickJS's __FILE__ embeds the
# checkout root, so both must be mapped out for a path-independent runner.
sb="$tmp/stub"; mkdir -p "$sb/scripts" "$sb/examples/js-runner" "$sb/release" "$sb/bin" "$sb/home"
cp "$JS" "$sb/scripts/"; cp "$VE" "$sb/release/"
# The stub is bash: dash, the Ubuntu runners' sh, drops CFLAGS_wasm32-wasip2 from the environment it
# passes on (a hyphen is not a shell name), and the real cargo is a binary that receives it.
cat > "$sb/bin/cargo" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *--version*) echo "cargo-component-component 0.0.0" ;;
  *"component build"*) env > "$STUB_ENV_OUT"; mkdir -p target/wasm32-wasip2/release; : > target/wasm32-wasip2/release/js_runner.wasm ;;
esac
exit 0
STUB
printf '#!/bin/sh\necho "rustc 1.0.0"\n' > "$sb/bin/rustc"; chmod +x "$sb/bin/cargo" "$sb/bin/rustc"
# stub_run OUTFILE [VAR=value ...]: the script under a clean environment plus the given variables; returns its status.
# STUB_DIR overrides the directory it runs from (a symlink to the stub tree); NOHOME=1 leaves HOME unset.
stub_run() {
  local out="$1"; shift
  local -a home_arg=(HOME="$sb/home"); [ -n "${NOHOME:-}" ] && home_arg=(-u HOME)
  ( cd "${STUB_DIR:-$sb}" && env -u CARGO_HOME -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CFLAGS -u TARGET_CFLAGS \
      -u CFLAGS_wasm32_wasip2 -u 'CFLAGS_wasm32-wasip2' "${home_arg[@]}" \
      PATH="$sb/bin:$PATH" STUB_ENV_OUT="$out" "$@" \
      bash scripts/build-js-runner.sh >/dev/null 2>&1 )
}
# envval FILE NAME: the value of NAME in a recorded `env` dump (empty when unset).
envval() { sed -n "s/^$2=//p" "$1" | head -1; }
# cc 1.10 joins every set form (TARGET_CFLAGS, CFLAGS_wasm32_wasip2, CFLAGS_wasm32-wasip2) rather than taking the
# first; plain CFLAGS is left out because rquickjs-sys replaces it with its sysroot flags for wasi before cc reads it.
cc_flags() {
  local v out=""
  for v in TARGET_CFLAGS CFLAGS_wasm32_wasip2 CFLAGS_wasm32-wasip2; do
    out="$out $(sed -n "s/^$v=//p" "$1" | head -1)"
  done
  echo "$out"
}
# tokens FLAGS: one whitespace-separated token per line.
tokens() { printf '%s' "$1" | tr -s ' ' '\n' | sed '/^$/d'; }
phys="$(cd "$sb" && pwd -P)"

ch="$tmp/cargohome"; mkdir -p "$ch"
stub_run "$tmp/r1.env" CARGO_HOME="$ch" RUSTFLAGS="-Ccaller-flag"
rf="$(envval "$tmp/r1.env" RUSTFLAGS)"
case "$rf" in *-Ccaller-flag*) ok "RUSTFLAGS: the caller's value survives" ;; *) bad "RUSTFLAGS lost the caller's value: '$rf'" ;; esac
case "$rf" in *"--remap-path-prefix=$ch="*) ok "RUSTFLAGS maps CARGO_HOME out of panic locations" ;; *) bad "RUSTFLAGS has no --remap-path-prefix=$ch=...: '$rf'" ;; esac
canon_set="$(printf '%s' "$rf" | tr ' ' '\n' | sed -n "s|^--remap-path-prefix=$ch=||p" | head -1)"
case "$rf" in *"--remap-path-prefix=$phys=."*) ok "RUSTFLAGS maps the checkout root out of path-crate locations" ;; *) bad "RUSTFLAGS has no --remap-path-prefix=$phys=.: '$rf'" ;; esac
# rustc applies the last matching mapping, so the root map must come first or a CARGO_HOME inside the checkout loses its /cargo form.
rtok="$(tokens "$rf")"
if [ "$(printf '%s\n' "$rtok" | grep -n -- "--remap-path-prefix=$phys=\\." | cut -d: -f1)" -lt "$(printf '%s\n' "$rtok" | grep -n -- "--remap-path-prefix=$ch=/cargo" | cut -d: -f1)" ]; then ok "the root remap precedes the cargo-home remap"
else bad "the root remap must come before the cargo-home remap: '$rf'"; fi
mkdir -p "$tmp/sp ace" && cp -R "$sb/." "$tmp/sp ace/"
STUB_DIR="$tmp/sp ace" stub_run "$tmp/ws.env" CARGO_HOME="$ch"
if [ -f "$tmp/ws.env" ] && ! grep -qE '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS)=.*--remap-path-prefix=[^ ]*/sp ace' "$tmp/ws.env" && grep -qE '^RUSTFLAGS=.*=/cargo' "$tmp/ws.env"; then ok "a root path with whitespace gets no root remap (the cargo-home remap stays)"
else bad "a checkout path with whitespace must not be put in RUSTFLAGS: '$(envval "$tmp/ws.env" RUSTFLAGS)'"; fi

stub_run "$tmp/r2.env"
rf="$(envval "$tmp/r2.env" RUSTFLAGS)"
case "$rf" in *"--remap-path-prefix=$sb/home/.cargo="*) ok "RUSTFLAGS maps \$HOME/.cargo when CARGO_HOME is unset" ;; *) bad "RUSTFLAGS has no remap of \$HOME/.cargo when CARGO_HOME is unset: '$rf'" ;; esac
canon_unset="$(printf '%s' "$rf" | tr ' ' '\n' | sed -n "s|^--remap-path-prefix=$sb/home/.cargo=||p" | head -1)"
if [ -n "$canon_set" ] && [ "$canon_set" = "$canon_unset" ]; then ok "the cargo-home remap target is one canonical value"; else bad "cargo-home remap target differs between CARGO_HOME set ('$canon_set') and unset ('$canon_unset')"; fi

# CARGO_ENCODED_RUSTFLAGS (0x1f separated) takes precedence over RUSTFLAGS, so the remap must reach it.
us="$(printf '\037')"
stub_run "$tmp/r3.env" CARGO_HOME="$ch" "CARGO_ENCODED_RUSTFLAGS=-Ccaller-enc${us}-Cother"
enc="$(envval "$tmp/r3.env" CARGO_ENCODED_RUSTFLAGS)"
want="$(printf '%s\n%s\n%s\n%s' "-Ccaller-enc" "-Cother" "--remap-path-prefix=$phys=." "--remap-path-prefix=$ch=/cargo")"
if [ "$(printf '%s' "$enc" | tr '\037' '\n')" = "$want" ]; then ok "CARGO_ENCODED_RUSTFLAGS: the caller's two flags, the root remap, then the cargo-home remap, 0x1f separated"
else bad "CARGO_ENCODED_RUSTFLAGS must split on 0x1f into the caller's two flags, the root remap and the cargo-home remap; got '$(printf '%s' "$enc" | tr '\037' '|')'"; fi
stub_run "$tmp/r3e.env" CARGO_HOME="$ch" CARGO_ENCODED_RUSTFLAGS=
enc="$(envval "$tmp/r3e.env" CARGO_ENCODED_RUSTFLAGS)"
if [ "$enc" = "--remap-path-prefix=$phys=.${us}--remap-path-prefix=$ch=/cargo" ]; then ok "set-but-empty CARGO_ENCODED_RUSTFLAGS gets the two remaps alone, no leading empty element"
else bad "set-but-empty CARGO_ENCODED_RUSTFLAGS must become exactly the root and cargo-home remaps; got '$(printf '%s' "$enc" | tr '\037' '|')'"; fi

# No HOME and no CARGO_HOME: the build still runs and simply skips the cargo-home remap.
rm -f "$tmp/r5.env"
NOHOME=1 stub_run "$tmp/r5.env"; rc=$?
if [ "$rc" -eq 0 ] && [ -f "$tmp/r5.env" ]; then ok "build-js-runner.sh runs with HOME and CARGO_HOME unset"
else bad "build-js-runner.sh must run with HOME and CARGO_HOME unset (exit $rc, build recorded: $([ -f "$tmp/r5.env" ] && echo yes || echo no))"; fi
if [ -f "$tmp/r5.env" ] && ! grep -qE '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS)=.*--remap-path-prefix=[^ ]*=/cargo' "$tmp/r5.env" \
   && grep -qE "^RUSTFLAGS=.*--remap-path-prefix=$phys=\\.( |\$)" "$tmp/r5.env"; then ok "no cargo-home remap when HOME and CARGO_HOME are unset, the root remap stays"
else bad "with HOME and CARGO_HOME unset there must be no cargo-home remap and still the root remap (or the build never ran)"; fi

# The C flags cc will use: every set form is joined, so each one the caller sets must survive exactly once.
stub_run "$tmp/c1.env" CFLAGS_wasm32_wasip2=-DU "CFLAGS_wasm32-wasip2=-DH"
cf="$(cc_flags "$tmp/c1.env")"
case "$cf" in *-DU*) ok "underscored CFLAGS_wasm32_wasip2: the caller's flag reaches cc" ;; *) bad "caller's -DU lost from the effective cc flags: '$cf'" ;; esac
case "$cf" in *-DH*) ok "hyphenated CFLAGS_wasm32-wasip2: the caller's flag reaches cc" ;; *) bad "caller's -DH lost from the effective cc flags: '$cf'" ;; esac
case "$cf" in *-ffile-prefix-map=*) ok "the file-prefix map reaches cc beside both caller forms" ;; *) bad "no file-prefix map in the effective cc flags: '$cf'" ;; esac

stub_run "$tmp/c2.env" TARGET_CFLAGS=-DT
n="$(tokens "$(cc_flags "$tmp/c2.env")" | grep -cxF -- '-DT')"
if [ "$n" -eq 1 ]; then ok "TARGET_CFLAGS reaches cc exactly once"; else bad "TARGET_CFLAGS must appear once in the effective cc flags, found $n"; fi

stub_run "$tmp/c3.env" CFLAGS="-DHOST -march=native"
cf="$(cc_flags "$tmp/c3.env")"
case "$cf" in *-DHOST*|*-march*) bad "host CFLAGS leaked into the effective cc flags (rquickjs-sys drops them for wasi): '$cf'" ;; *) ok "host CFLAGS stay out of the effective cc flags" ;; esac

stub_run "$tmp/c4.env"
t="$(tokens "$(cc_flags "$tmp/c4.env")")"
if [ "$t" = "-ffile-prefix-map=$phys=." ]; then ok "with no caller flags the effective cc flags are exactly the map of the physical root"
else bad "effective cc flags must be exactly -ffile-prefix-map=$phys=.; got '$t'"; fi

ln -s "$sb" "$tmp/link"
STUB_DIR="$tmp/link" stub_run "$tmp/c5.env"
t="$(tokens "$(cc_flags "$tmp/c5.env")")"
if [ "$t" = "-ffile-prefix-map=$phys=." ]; then ok "a symlinked checkout maps the physical root, not the link path"
else bad "a symlinked checkout must map the physical root $phys; got '$t'"; fi

# Both images build through runners-inner.sh: the maps ride on its js-runner build only, so the py runner and the
# fixtures stage never inherit them.
rij="$(sed -e ':a;/\\$/N;s/\\\n//;ta' "$RI")"
js_run="$(printf '%s\n' "$rij" | grep -E '^ *\(cd examples/js-runner.*cargo component build' | head -1)"
py_run="$(printf '%s\n' "$rij" | grep -E '^ *\(cd examples/py-runner.*cargo component build' | head -1)"
case "$js_run" in *CFLAGS_wasm32_wasip2=*-ffile-prefix-map=/src=.*) ok "runners-inner.sh js-runner build maps its build root /src for the C compile" ;; *) bad "runners-inner.sh js-runner build must set CFLAGS_wasm32_wasip2 with -ffile-prefix-map=/src=.: '$js_run'" ;; esac
case "$js_run" in *RUSTFLAGS=*--remap-path-prefix=/src=.*) ok "runners-inner.sh js-runner build remaps its build root /src for rustc (the vendored QuickJS is a path crate)" ;; *) bad "runners-inner.sh js-runner build must set RUSTFLAGS with --remap-path-prefix=/src=.: '$js_run'" ;; esac
case "$js_run" in *RUSTFLAGS=*--remap-path-prefix=/usr/local/cargo=*) ok "runners-inner.sh js-runner build remaps /usr/local/cargo" ;; *) bad "runners-inner.sh js-runner build must set RUSTFLAGS with --remap-path-prefix=/usr/local/cargo=...: '$js_run'" ;; esac
case "$py_run" in ''|*CFLAGS_wasm32_wasip2*|*RUSTFLAGS*|*prefix-map*) bad "runners-inner.sh py-runner build must exist and carry neither map: '$py_run'" ;; *) ok "runners-inner.sh py-runner build carries neither map" ;; esac
for f in "$DF" "$R/Dockerfile"; do
  chk "$(basename "$f") has no stage-wide ENV CFLAGS_wasm32_wasip2 or ENV RUSTFLAGS" sh -c "! grep -qE '^ENV (CFLAGS_wasm32_wasip2|RUSTFLAGS)=' '$f'"
done
df_canon="$(printf '%s' "$js_run" | grep -oE -- '--remap-path-prefix=/usr/local/cargo=[^ "]+' | head -1 | sed 's|^--remap-path-prefix=/usr/local/cargo=||')"
if [ -n "$df_canon" ] && [ "$df_canon" = "$canon_set" ]; then ok "runners-inner.sh remaps /usr/local/cargo to the script's canonical value"
else bad "runners-inner.sh must remap /usr/local/cargo to the script's value ('$canon_set'); found '$df_canon'"; fi

chk "release/build.Dockerfile exists" test -f "$DF"
fx_stage="$(awk '/^FROM runners AS fixtures[[:space:]]*$/{p=1;next} /^FROM /{p=0} p' "$DF")"
for need in 'COPY sdk/rust ./sdk/rust' 'COPY examples/obj-probe-wscope-sdk ./examples/obj-probe-wscope-sdk' 'COPY examples/obj-probe-sdk ./examples/obj-probe-sdk' 'COPY examples/bytes-sdk ./examples/bytes-sdk'; do
  chk "the fixtures stage has '$need' (the SDK examples depend on sdk/rust by path)" sh -c 'printf "%s\n" "$1" | grep -qxF "$2"' _ "$fx_stage" "$need"
done
chk "the fixtures stage copies examples/http-probe-query beside examples/http-probe (it includes http-probe's ops.rs by path)" \
  sh -c 'printf "%s\n" "$1" | grep -qxF "COPY examples/http-probe ./examples/http-probe" && printf "%s\n" "$1" | grep -qxF "COPY examples/http-probe-query ./examples/http-probe-query"' _ "$fx_stage"
chk "fixtures-inner.sh builds examples/http-probe-query" grep -qE '^[^#]*cd examples/http-probe-query && cargo component build --locked' "$R/scripts/release/fixtures-inner.sh"
chk "fixtures-inner.sh copies examples/http-probe-query's http_probe_query.wasm" grep -qE '^[^#]*examples/http-probe-query/target/wasm32-wasip1/release/http_probe_query.wasm' "$R/scripts/release/fixtures-inner.sh"
for pair in obj-probe-wscope-sdk:obj_probe_wscope_sdk.wasm obj-probe-sdk:obj_probe_sdk.wasm bytes-sdk:bytes_sdk.wasm; do
  ex="${pair%%:*}"; out="${pair##*:}"
  # Code lines only: a comment naming the file must not satisfy either check.
  chk "fixtures-inner.sh builds examples/$ex" grep -qE "^[^#]*cd examples/$ex && cargo build" "$R/scripts/release/fixtures-inner.sh"
  chk "fixtures-inner.sh copies examples/$ex's $out" grep -qE "^[^#]*examples/$ex/target/wasm32-wasip2/release/$out" "$R/scripts/release/fixtures-inner.sh"
done
chk "build.Dockerfile has a runners stage" grep -qiE '^FROM .* AS runners[[:space:]]*$' "$DF"
chk "runners-inner.sh exists and is executable" test -x "$RI"
chk "runners-inner.sh is shellcheck-clean" sh -c "! command -v shellcheck >/dev/null || shellcheck '$RI'"
chk "runners-inner.sh verifies the WASI SDK checksum (sha256sum -c / shasum -c)" grep -qE 'sha256sum -c|shasum -a 256 -c' "$RI"
chk "runners-inner.sh builds --locked" grep -qE 'component build .*--locked|--locked .*component build' "$RI"
chk "runners-inner.sh builds at the fixed /src path (it refuses any other)" grep -qE '"\$PWD" = /src' "$RI"
chk "runners-inner.sh takes its pins from versions.env (no inline floating cargo-component)" \
  sh -c "! grep -E 'cargo install cargo-component' '$RI' | grep -vqE -- '--version|CARGO_COMPONENT_VERSION'"
# Both Dockerfiles build their runners through it, from the same Rust image and /src, with WASI_SDK set (restact#795).
for f in "$DF" "$R/Dockerfile"; do
  n="${f#"$R"/}"
  chk "$n: the runners stage runs runners-inner.sh toolchain, then build" \
    sh -c "grep -qE '^RUN .*runners-inner\.sh toolchain' '$f' && grep -qE '^RUN .*runners-inner\.sh build ' '$f'"
  chk "$n: the runners stage sets WASI_SDK so rquickjs-sys never downloads one" grep -qE '^ENV WASI_SDK=/opt/wasi-sdk' "$f"
  chk "$n: the runners stage builds at WORKDIR /src" grep -qE '^WORKDIR /src' "$f"
  chk "$n: no runner is built outside runners-inner.sh" sh -c "! grep -qE 'build-(js|py)-runner\.sh|(js|py)-runner.*cargo component build' '$f'"
done
chk "the runners stages of both Dockerfiles use the same Rust image" \
  sh -c "[ \"\$(sed -nE 's/^FROM (--platform=[^ ]+ )?(rust:[^ ]+) AS runners\$/\\2/p' '$DF')\" = \"\$(sed -nE 's/^FROM (--platform=[^ ]+ )?(rust:[^ ]+) AS runners\$/\\2/p' '$R/Dockerfile')\" ]"
chk "Dockerfile: the runners stage is linux/amd64 (the WASI SDK pin is the x86_64 build)" \
  grep -qE '^FROM --platform=linux/amd64 rust:[^ ]+ AS runners$' "$R/Dockerfile"
# The dev image joins the optional tiers through bind mounts: a COPY from an empty tier stage hits BuildKit's cache of
# the full one, so a WITH_JS=false build after a default build would still carry js_runner.wasm.
chk "Dockerfile: the tiers join by bind mount, not COPY --from=js|py" \
  sh -c "grep -qE 'mount=type=bind,from=js,' '$R/Dockerfile' && grep -qE 'mount=type=bind,from=py,' '$R/Dockerfile' && ! grep -qE '^COPY --from=(js|py) ' '$R/Dockerfile'"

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
