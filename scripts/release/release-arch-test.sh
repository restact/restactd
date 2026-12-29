#!/usr/bin/env bash
# Pins the build-host table of release-local.sh and the arch -> stage/platform mapping of build-linux.sh.
# `uname` is a PATH shim and `docker` a fake that records its arguments and always fails, so nothing builds.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/release-arch-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
mkdir -p "$tmp/shim" "$tmp/out" "$tmp/runners"
cat >"$tmp/shim/uname" <<S
#!/bin/sh
case "\$1" in -s) echo "\${FAKE_OS:-Linux}" ;; -m) echo "\${FAKE_ARCH:-x86_64}" ;; *) echo "\${FAKE_OS:-Linux}" ;; esac
S
cat >"$tmp/shim/docker" <<S
#!/bin/sh
echo "\$*" >>"$tmp/docker.log"
case "\$1" in build) echo sha256:fake ;; esac
exit 1
S
chmod +x "$tmp/shim/uname" "$tmp/shim/docker"

bl() { # arch [extra args] -> runs build-linux.sh under the shim
  local a="$1"; shift; : >"$tmp/docker.log"
  FAKE_ARCH="$a" PATH="$tmp/shim:$PATH" bash "$here/build-linux.sh" --out "$tmp/out" --runners "$tmp/runners" --work "$tmp/work" "$@" >"$tmp/bl.out" 2>&1
}
bl aarch64; grep -q -- '--platform linux/arm64' "$tmp/docker.log" && grep -q -- '--target linux-aarch64' "$tmp/docker.log" && ok "aarch64 host: arm64 platform, stage linux-aarch64" || bad "aarch64 host mapping: $(cat "$tmp/docker.log")"
bl x86_64; grep -q -- '--platform linux/amd64' "$tmp/docker.log" && grep -q -- '--target linux-x86_64' "$tmp/docker.log" && ok "x86_64 host: amd64 platform, stage linux-x86_64" || bad "x86_64 host mapping: $(cat "$tmp/docker.log")"
bl riscv64; rc=$?; [ "$rc" = 2 ] && [ ! -s "$tmp/docker.log" ] && grep -q 'unsupported build host arch' "$tmp/bl.out" && ok "riscv64 host refused before any docker call" || bad "riscv64 not refused (rc=$rc)"
bl x86_64 --arch aarch64; rc=$?; [ "$rc" = 2 ] && [ ! -s "$tmp/docker.log" ] && grep -q 'never cross' "$tmp/bl.out" && ok "--arch differing from the host is refused" || bad "cross --arch not refused (rc=$rc)"

rl() { # arch [env...] -> release-local.sh up to the first build step
  local a="$1"; shift
  ( cd "$here/../.." && env FAKE_ARCH="$a" PATH="$tmp/shim:$PATH" RESTACT_RELEASE_WORK="$tmp/work" OUT="$tmp/rl" SKIP_SMOKE=1 "$@" bash scripts/release/release-local.sh 0.0.0-dev ) >"$tmp/rl.out" 2>&1
}
mkdir -p "$tmp/rd" "$tmp/fx"; for f in js_runner.wasm py_runner.wasm SHA256SUMS; do echo x >"$tmp/rd/$f"; done; mkdir -p "$tmp/rd/wasm-runner"; echo x >"$tmp/rd/wasm-runner/SHA256SUMS"
for f in demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js; do echo x >"$tmp/fx/$f"; done   # build-target.sh refuses missing fixtures before any build
rl riscv64; rc=$?; [ "$rc" = 2 ] && grep -q 'unsupported build host Linux riscv64' "$tmp/rl.out" && ok "release-local refuses Linux riscv64" || bad "riscv64 table (rc=$rc)"
rl aarch64; rc=$?; [ "$rc" = 2 ] && grep -q 'RUNNERS_TARBALL or RUNNERS_DIR' "$tmp/rl.out" && ok "aarch64 without runners: told to name them" || bad "aarch64 runners message (rc=$rc)"
rl aarch64 RUNNERS_DIR="$tmp/rd"; rc=$?; [ "$rc" = 2 ] && grep -q 'FIXTURES_DIR' "$tmp/rl.out" && ok "aarch64 without fixtures: told to name them" || bad "aarch64 fixtures message (rc=$rc)"
: >"$tmp/docker.log"; rl aarch64 RUNNERS_DIR="$tmp/rd" FIXTURES_DIR="$tmp/fx"
grep -q -- '--platform linux/arm64' "$tmp/docker.log" && grep -q -- '--target linux-aarch64' "$tmp/docker.log" && ok "release-local on aarch64 builds the arm64 stage" || bad "release-local aarch64 docker: $(cat "$tmp/docker.log")"
: >"$tmp/docker.log"; rl x86_64 RUNNERS_DIR="$tmp/rd" FIXTURES_DIR="$tmp/fx"
grep -q -- '--platform linux/amd64' "$tmp/docker.log" && grep -q -- '--target linux-x86_64' "$tmp/docker.log" && ok "release-local on x86_64 builds the amd64 stage" || bad "release-local x86_64 docker: $(cat "$tmp/docker.log")"
[ "$fail" = 0 ] && echo "release-arch-test: PASS" || { echo "release-arch-test: FAIL"; exit 1; }
