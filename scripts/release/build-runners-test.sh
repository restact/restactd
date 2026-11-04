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

chk "release/build.Dockerfile exists" test -f "$DF"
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
# The dev image joins the optional tiers through bind mounts: a COPY from an empty tier stage hits BuildKit's cache of
# the full one, so a WITH_JS=false build after a default build would still carry js_runner.wasm.
chk "Dockerfile: the runners stage is linux/amd64 (the WASI SDK pin is the x86_64 build)" \
  grep -qE '^FROM --platform=linux/amd64 rust:[^ ]+ AS runners$' "$R/Dockerfile"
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
