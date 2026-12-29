#!/usr/bin/env bash
# Self-test for scripts/check-toolchain-pin.sh.
#
# The guard derives its root from its own location, so each row copies it into a throwaway tree
# next to synthetic mise.toml / rust-toolchain.toml / Cargo.toml / Dockerfile files.
# New rule under test: the Dockerfile builder stage `FROM rust:<X.Y.Z>-... AS builder` must carry
# exactly mise.toml's Rust version (a floating `rust:1-bookworm` or any other version is drift), and the
# Dockerfile's cargo-component version must equal every cargo-component install in the workflows and actions.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
real="$(cd "$here/.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-toolchain-pin-selftest.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
DG="sha256:$(printf 'c%.0s' $(seq 64))"
n=0
# tree <builder-FROM-line>: a consistent 1.99.1 tree whose Dockerfile builder is the given line.
tree() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts"; cp "$here/check-toolchain-pin.sh" "$D/scripts/"
  printf '[tools]\nrust = { version = "1.99.1", components = "rustfmt,clippy" }\n' > "$D/mise.toml"
  printf '[toolchain]\nchannel = "1.99.1"\n' > "$D/rust-toolchain.toml"
  printf '[workspace.package]\nrust-version = "1.99"\n' > "$D/Cargo.toml"
  printf '%s\n%s\nRUN cargo install cargo-component --locked --version %s\nFROM %s AS runtime\n' "${RT_ARG:-}" "$1" "${CC_DF:-0.21.1}" "${RT_FROM:-debian:bookworm-slim@$DG}" > "$D/Dockerfile"
  mkdir -p "$D/.github/workflows"
  printf 'jobs:\n  a:\n    steps:\n      - with:\n          tool: cargo-component@%s\n  b:\n    steps:\n      - with:\n          tool: %s\n' \
    "${CC_CI:-0.21.1}" "${CC_CI2:-cargo-component@0.21.1}" > "$D/.github/workflows/ci.yml"
}
run() { OUT="$("$D/scripts/check-toolchain-pin.sh" 2>&1)"; RC=$?; }

tree "FROM rust:1.99.1-bookworm@$DG AS builder"; run
[ "$RC" -eq 0 ] && ok "builder == mise.toml version: accepted" || bad "matching builder refused: $OUT"

tree "FROM rust:1.99.0-bookworm@$DG AS builder"; run
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'dockerfile'; then ok "builder 1.99.0 vs mise 1.99.1: refused, names the Dockerfile"
else bad "differing builder version must fail naming the Dockerfile; rc=$RC out: $OUT"; fi

tree "FROM rust:1-bookworm AS builder"; run
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'dockerfile'; then ok "floating rust:1-bookworm builder: refused"
else bad "floating builder must fail naming the Dockerfile; rc=$RC out: $OUT"; fi

tree "FROM --platform=\$BUILDPLATFORM rust:1.99.1-bookworm@$DG AS builder"; run
[ "$RC" -eq 0 ] && ok "builder with --platform and matching version: accepted" || bad "--platform builder refused: $OUT"

# release/build.Dockerfile: its Rust image is a literal `FROM rust:<mise version>-<suite>@sha256:<digest> AS runners`
# (no versions.env, no ARG default); the guard must read that line itself.
rel_case() { # want label needle runners-body
  tree "FROM rust:1.99.1-bookworm@$DG AS builder"; mkdir -p "$D/release"; printf '%s\n' "$4" > "$D/release/build.Dockerfile"; run
  if [ "$1" = pass ]; then [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  elif [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF "$3"; then ok "$2: refused, names $3"
  else bad "$2: wanted non-zero naming $3; rc=$RC out: $OUT"; fi
}
rel_case pass "release FROM == mise version, digest"      "" "FROM --platform=linux/amd64 rust:1.99.1-trixie@$DG AS runners"
rel_case fail "release FROM 1.99.0 vs mise 1.99.1"        "release/build.Dockerfile" "FROM rust:1.99.0-trixie@$DG AS runners"
rel_case fail "release FROM without a digest"             "release/build.Dockerfile" "FROM rust:1.99.1-trixie AS runners"
rel_case fail "release FROM \${RUST_IMAGE} indirection"   "release/build.Dockerfile" "$(printf 'ARG RUST_IMAGE=rust:1.99.1-trixie@%s\nFROM ${RUST_IMAGE} AS runners' "$DG")"
rel_case fail "release/build.Dockerfile with no rust FROM" "release/build.Dockerfile" "FROM debian:bookworm-slim@$DG AS runners"

# cargo-component: the Dockerfile's `cargo install --version` must equal ci.yml's pinned version, and every
# other cargo-component install in ci.yml (floating or otherwise) must equal it too.
cc_case() { # want label  (CC_DF / CC_CI / CC_CI2 set by the caller)
  tree "FROM rust:1.99.1-bookworm@$DG AS builder"; run
  if [ "$1" = pass ]; then
    [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  else
    if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'cargo-component'; then ok "$2: refused, names cargo-component"
    else bad "$2: wanted non-zero naming cargo-component; rc=$RC out: $OUT"; fi
  fi
}
cc_case pass "cargo-component: Dockerfile == every ci.yml install"
CC_DF=0.21.0 cc_case fail "cargo-component: Dockerfile 0.21.0 vs ci.yml 0.21.1"
CC_CI=0.21.2 CC_CI2=cargo-component@0.21.2 cc_case fail "cargo-component: ci.yml 0.21.2 vs Dockerfile 0.21.1"
CC_CI2=cargo-component cc_case fail "cargo-component: a floating install in ci.yml"
CC_CI2=cargo-component@0.21.2 cc_case fail "cargo-component: second ci.yml install differs from the first"

# ---- restactd#711 hardening: cargo-component installs in every YAML spelling and in workflows other than ci.yml. ----
# extra_cc <relative-path> <file-body>: a consistent tree (Dockerfile cargo-component 0.21.1) plus one more
# workflow/action file carrying the given body.
extra_cc() { # want label path body
  tree "FROM rust:1.99.1-bookworm@$DG AS builder"; mkdir -p "$D/$(dirname "$3")"; printf '%s\n' "$4" > "$D/$3"; run
  if [ "$1" = pass ]; then
    [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  else
    if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'cargo-component'; then ok "$2: refused, names cargo-component"
    else bad "$2: wanted non-zero naming cargo-component; rc=$RC out: $OUT"; fi
  fi
}
wfbody() { printf 'jobs:\n  a:\n    steps:\n%s\n' "$1"; }
# list-item form
extra_cc pass "ci.yml-style '- tool:' item, matching"      .github/workflows/ci.yml "$(wfbody '      - tool: cargo-component@0.21.1')"
extra_cc fail "'- tool:' item (step starts with tool:), drifted" .github/workflows/ci.yml "$(wfbody '      - tool: cargo-component@0.21.0')"
extra_cc fail "'- tool:' item, floating"                    .github/workflows/ci.yml "$(wfbody '      - tool: cargo-component')"
# quoted values
extra_cc pass "quoted tool value, matching"                 .github/workflows/ci.yml "$(wfbody '      - with:
          tool: "cargo-component@0.21.1"')"
extra_cc fail "double-quoted tool value, drifted"           .github/workflows/ci.yml "$(wfbody '      - with:
          tool: "cargo-component@0.21.0"')"
extra_cc fail "single-quoted tool value, drifted"           .github/workflows/ci.yml "$(wfbody "      - with:
          tool: 'cargo-component@0.21.0'")"
extra_cc fail "quoted comma list, cargo-component drifted"  .github/workflows/ci.yml "$(wfbody '      - with:
          tool: "cargo-nextest@0.9.100,cargo-component@0.21.0"')"
extra_cc pass "quoted comma list, cargo-component matching" .github/workflows/ci.yml "$(wfbody '      - with:
          tool: "cargo-nextest@0.9.100,cargo-component@0.21.1"')"
# flow mapping
extra_cc pass "flow with: { tool: }, matching"              .github/workflows/ci.yml "$(wfbody '      - with: { tool: cargo-component@0.21.1 }')"
extra_cc fail "flow with: { tool: }, drifted"               .github/workflows/ci.yml "$(wfbody '      - with: { tool: cargo-component@0.21.0 }')"
extra_cc fail "flow with: { tool: }, floating"              .github/workflows/ci.yml "$(wfbody '      - with: { tool: cargo-component }')"
extra_cc fail "flow with: { tool: \"...\" }, drifted"        .github/workflows/ci.yml "$(wfbody '      - with: { tool: "cargo-component@0.21.0" }')"
extra_cc pass "flow with: { tool: , other key }, matching"  .github/workflows/ci.yml "$(wfbody '      - with: { tool: cargo-component@0.21.1, fallback: none }')"
extra_cc fail "flow with: { tool: , other key }, drifted"   .github/workflows/ci.yml "$(wfbody '      - with: { tool: cargo-component@0.21.0, fallback: none }')"
# other workflows, .yaml, and composite actions
extra_cc pass "release.yml install, matching"               .github/workflows/release.yml "$(wfbody '      - with:
          tool: cargo-component@0.21.1')"
extra_cc fail "release.yml install, drifted"                .github/workflows/release.yml "$(wfbody '      - with:
          tool: cargo-component@0.21.0')"
extra_cc fail "release.yml install, floating"               .github/workflows/release.yml "$(wfbody '      - with:
          tool: cargo-component')"
extra_cc fail "nightly.yaml (.yaml extension) install, drifted" .github/workflows/nightly.yaml "$(wfbody '      - with:
          tool: cargo-component@0.21.0')"
extra_cc fail "composite action install, drifted"           .github/actions/x/action.yml "$(printf 'runs:\n  using: composite\n  steps:\n    - uses: taiki-e/install-action@%s # v2\n      with:\n        tool: cargo-component@0.21.0\n' "$(printf 'd%.0s' $(seq 40))")"
extra_cc pass "another workflow with no cargo-component"    .github/workflows/other.yml "$(wfbody '      - with:
          tool: cargo-nextest@0.9.100')"

# install-action's own list syntax ("whitespace or comma separated"), block scalars, a value on the next line,
# and a space before the colon: the tool values are read from the PARSED YAML.
extra_cc fail "whitespace-separated list, cargo-component drifted"   .github/workflows/ci.yml "$(wfbody '      - with:
          tool: shellcheck cargo-component@0.21.0')"
extra_cc pass "whitespace-separated list, cargo-component matching"  .github/workflows/ci.yml "$(wfbody '      - with:
          tool: shellcheck cargo-component@0.21.1')"
extra_cc fail "literal block scalar (|), drifted"                    .github/workflows/ci.yml "$(wfbody '      - with:
          tool: |
            shellcheck
            cargo-component@0.21.0')"
extra_cc pass "literal block scalar (|), matching"                   .github/workflows/ci.yml "$(wfbody '      - with:
          tool: |
            shellcheck
            cargo-component@0.21.1')"
extra_cc fail "folded block scalar (>-) with commas, drifted"        .github/workflows/ci.yml "$(wfbody '      - with:
          tool: >-
            shellcheck,
            cargo-component@0.21.0')"
extra_cc fail "block scalar, floating cargo-component"               .github/workflows/ci.yml "$(wfbody '      - with:
          tool: |
            cargo-component')"
extra_cc fail "value on the next line, drifted"                      .github/workflows/ci.yml "$(wfbody '      - with:
          tool:
            cargo-component@0.21.0')"
extra_cc fail "space before the colon (tool : x), drifted"           .github/workflows/ci.yml "$(wfbody '      - with:
          tool : cargo-component@0.21.0')"
extra_cc fail "tool given as a YAML list, drifted"                   .github/workflows/ci.yml "$(wfbody '      - with:
          tool: [shellcheck, cargo-component@0.21.0]')"
extra_cc fail "anchor and alias, drifted"                            .github/workflows/ci.yml "$(wfbody '      - with:
          tool: &t cargo-component@0.21.0
      - with:
          tool: *t')"
extra_cc fail "a workflow that does not parse is refused"            .github/workflows/ci.yml "$(wfbody '      - with: [unclosed
          tool: cargo-component@0.21.1')"

# PyYAML from the user site (`pip install --user`, bootstrap's default) must be found: the guard runs
# `python3 -E -P`, not `-I`. The shadow yaml in a throwaway HOME's user site records that it was imported, then
# hands over to the real PyYAML (found through REAL_USERSITE when that is where it lives).
has_user_site() { python3 -E -P -c "import site,sys; sys.exit(not site.ENABLE_USER_SITE)" 2>/dev/null; }  # false in a venv
if ! has_user_site; then if [ -n "${CI:-}" ]; then bad "user-site PyYAML: CI is set but this python3 has no user site (CI is not a venv)"; else echo "skip - PyYAML from the user site: this python3 has no user site (a venv)"; fi
else
tree "FROM rust:1.99.1-bookworm@$DG AS builder"; mkdir -p "$tmp/home$n"
real_us="$(python3 -E -c 'import site; print(site.getusersitepackages())')"
us="$(HOME="$tmp/home$n" python3 -E -c 'import site; print(site.getusersitepackages())')"
mkdir -p "$us/yaml"
cat > "$us/yaml/__init__.py" <<'PYEOF'
import os, sys
open(os.environ["YAMLMARK"], "a").write(" ".join(sys.argv) + "\n")
_d = os.path.realpath(os.path.dirname(os.path.dirname(__file__)))
sys.path[:] = [p for p in sys.path if os.path.realpath(p or ".") != _d]
if os.environ.get("REAL_USERSITE"):
    sys.path.append(os.environ["REAL_USERSITE"])
del sys.modules[__name__]
import yaml as _real
sys.modules[__name__] = _real
PYEOF
OUT="$(HOME="$tmp/home$n" YAMLMARK="$tmp/mark$n" REAL_USERSITE="$real_us" "$D/scripts/check-toolchain-pin.sh" 2>&1)"; RC=$?
if [ "$RC" -eq 0 ] && grep -q "^- " "$tmp/mark$n" 2>/dev/null; then ok "PyYAML from the user site is found (python3 -E -P, not -I)"
else bad "user-site PyYAML: wanted exit 0 with the user-site yaml imported; rc=$RC marker=$([ -e "$tmp/mark$n" ] && echo yes || echo no) out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
fi

# Builder/runtime release pairing: the builder's Debian release (`rust:X-<codename>`) must be the release the
# distroless runtime (`cc-debian<N>`) is built from (trixie = 13, bookworm = 12, bullseye = 11), so the
# binary's glibc and libssl match the base it runs on. Expected to name `cc-debian` and exit non-zero on a
# mismatch; check-toolchain-pin.sh gains this rule (restact#525).
pair_case() { # want label builder-codename runtime-release-number
  RT_ARG="ARG RUNTIME_BASE=gcr.io/distroless/cc-debian$4:nonroot@$DG" RT_FROM='${RUNTIME_BASE}' \
    tree "FROM rust:1.99.1-$3@$DG AS builder"; run
  if [ "$1" = pass ]; then
    [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  else
    if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'cc-debian'; then ok "$2: refused, names cc-debian"
    else bad "$2: wanted non-zero naming cc-debian; rc=$RC out: $OUT"; fi
  fi
}
pair_case pass "builder trixie + runtime cc-debian13" trixie 13
pair_case fail "builder bookworm + runtime cc-debian13" bookworm 13
pair_case fail "builder forky + runtime cc-debian13" forky 13
pair_case fail "builder trixie + runtime cc-debian12" trixie 12

# The same rule on the CURRENT Dockerfile shape: a header comment that mentions cc-debian, `ARG RUNTIME_BASE=runtime-base`,
# literal cc-debian<N> FROM lines for runtime-base and runtime-debug-base, and `FROM ${RUNTIME_BASE} AS runtime`.
# A comment must never decide the pairing, and each runtime base stage must agree with the builder.
real_pair_case() { # want label builder-codename base-n debug-n comment-n
  tree "FROM rust:1.99.1-$3@$DG AS builder"
  {
    printf '# syntax=docker/dockerfile:1.7\n#\n# runtime  gcr.io/distroless/cc-debian%s:nonroot, same glibc as the builder\n\n' "$6"
    printf 'ARG RUNTIME_BASE=runtime-base\n\n'
    printf 'FROM gcr.io/distroless/cc-debian%s:nonroot@%s AS runtime-base\n' "$4" "$DG"
    printf 'FROM gcr.io/distroless/cc-debian%s:debug-nonroot@%s AS runtime-debug-base\n\n' "$5" "$DG"
    printf 'FROM rust:1.99.1-%s@%s AS builder\n' "$3" "$DG"
    printf 'RUN cargo install cargo-component --locked --version 0.21.1\n'
    printf 'FROM ${RUNTIME_BASE} AS runtime\n'
  } > "$D/Dockerfile"
  run
  if [ "$1" = pass ]; then
    [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $OUT"
  else
    if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qi 'cc-debian'; then ok "$2: refused, names cc-debian"
    else bad "$2: wanted non-zero naming cc-debian; rc=$RC out: $OUT"; fi
  fi
}
real_pair_case pass "real shape: trixie, both stages 13, comment says 12" trixie 13 13 12
real_pair_case fail "real shape: trixie builder, both runtime stages cc-debian12" trixie 12 12 13
real_pair_case fail "real shape: bookworm builder, stages 13, comment edited to 12" bookworm 13 13 12
real_pair_case fail "real shape: trixie builder, only runtime-debug-base cc-debian12" trixie 13 12 13

# The real tree: the guard passes only while mise.toml, rust-toolchain.toml, Cargo.toml and the Dockerfile builder stage agree.
OUT="$("$real/scripts/check-toolchain-pin.sh" 2>&1)"; RC=$?
if [ "$RC" -ne 0 ] || ! printf '%s' "$OUT" | grep -q 'ok'; then
  [ "$RC" -eq 0 ] && ok "this repository passes" || bad "this repository's own pins fail: $OUT"
else
  # Guard exits 0 on the real tree: it only counts if the Dockerfile really pins the mise version.
  mv_="$(sed -nE 's/^rust = \{ version = "([^"]+)".*/\1/p' "$real/mise.toml")"
  grep -qE "^FROM .*rust:${mv_//./\\.}-" "$real/Dockerfile" && ok "this repository passes with a pinned builder" \
    || bad "guard passes the real tree although the Dockerfile builder is not rust:$mv_ (guard does not read the Dockerfile)"
fi

# Real tree, asserted directly: every cargo-component install in ci.yml carries the Dockerfile's version.
dfv="$(sed -nE 's/.*cargo install cargo-component .*--version ([0-9.]+).*/\1/p' "$real/Dockerfile" | head -1)"
ccs="$(sed -nE 's/^[[:space:]]*(-[[:space:]]+)?tool:[[:space:]]*(.*cargo-component[^,#[:space:]]*).*/\2/p' "$real/.github/workflows/ci.yml" | sed -E 's/.*(cargo-component(@[0-9.]+)?).*/\1/')"
offenders="$(printf '%s\n' "$ccs" | grep -vFx "cargo-component@$dfv" | grep . | wc -l)"
[ -n "$dfv" ] && [ "$offenders" -eq 0 ] && ok "this repository: every ci.yml cargo-component install is @$dfv, the Dockerfile's" \
  || bad "this repository: $offenders ci.yml cargo-component install(s) are not cargo-component@$dfv (the Dockerfile's version)"

# release/versions.env (T5): the non-image pins of the release runner build. CARGO_COMPONENT_VERSION must equal the
# Dockerfile's and every ci.yml install. The Rust image is NOT here: it is the literal FROM line of
# release/build.Dockerfile (rel_case above), so versions.env carries no RUST_IMAGE.
HEX64="$(printf 'a%.0s' $(seq 64))"
venv() { # CARGO_COMPONENT_VERSION  -> writes $D/release/versions.env into the tree just built
  mkdir -p "$D/release"
  printf 'CARGO_COMPONENT_VERSION=%s\nWASI_SDK_VERSION=24.0\nWASI_SDK_SHA256_X86_64=%s\n' "$1" "$HEX64" > "$D/release/versions.env"
}
ve_case() { # want label cc
  tree "FROM rust:1.99.1-bookworm@$DG AS builder"; venv "$3"; run
  if [ "$1" = pass ]; then
    [ "$RC" -eq 0 ] && ok "versions.env, $2: accepted" || bad "versions.env, $2: wanted exit 0, got $RC: $OUT"
  else
    if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -q 'versions.env'; then ok "versions.env, $2: refused, names versions.env"
    else bad "versions.env, $2: wanted non-zero naming versions.env; rc=$RC out: $OUT"; fi
  fi
}
ve_case pass "no RUST_IMAGE, consistent with the Dockerfile and ci.yml" 0.21.1
ve_case fail "cargo-component 0.21.0 vs ci.yml/Dockerfile 0.21.1" 0.21.0
ve_case fail "floating cargo-component" ""

# Real tree: release/build.Dockerfile's FROM carries mise.toml's Rust version with a digest; versions.env has the
# matching cargo-component and no RUST_IMAGE.
ve="$real/release/versions.env"; rd="$real/release/build.Dockerfile"
mv_="$(sed -nE 's/^rust = \{ version = "([^"]+)".*/\1/p' "$real/mise.toml")"
grep -qE "^FROM( --platform=[^ ]+)? rust:${mv_//./\\.}-[a-z]+@sha256:[0-9a-f]{64} AS runners" "$rd" \
  && ok "this repository: release/build.Dockerfile FROM is rust:$mv_ with a digest" \
  || bad "this repository: release/build.Dockerfile has no literal 'FROM rust:$mv_-<suite>@sha256:<digest> AS runners'"
if [ -f "$ve" ]; then
  grep -qE "^CARGO_COMPONENT_VERSION=${dfv//./\\.}$" "$ve" \
    && ok "this repository: release/versions.env CARGO_COMPONENT_VERSION == $dfv" \
    || bad "this repository: release/versions.env CARGO_COMPONENT_VERSION != the Dockerfile's $dfv"
else
  bad "this repository: release/versions.env does not exist (T5)"
fi

exit "$fail"
