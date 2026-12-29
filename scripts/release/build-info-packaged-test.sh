#!/usr/bin/env bash
# A packaged crate (.cargo_vcs_info.json beside the manifest) reports its crate version, a source build `dev` (ADR-0124 D2).
# Runs the real host/ and cli/ build scripts in a dependency-free probe crate, offline.
set -u
here="$(cd "$(dirname "$0")" && pwd)"; R="$(cd "$here/../.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/build-info-packaged-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0; n=0; ok() { echo "ok   - $1"; }; bad() { echo "FAIL - $1"; fail=1; }
SHA=2c46581a1b2c3d4e5f60718293a4b5c6d7e8f901

probe() { # crate-dir -> $tmp/<crate-dir>: a copy of its build script around a main that prints the stamped line
  d="$tmp/$1"; mkdir -p "$d/src" "$d/build"
  cp "$R/$1/build.rs" "$d/build.rs"; cp "$R/$1/build/buildinfo.rs" "$d/build/buildinfo.rs"
  printf '[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\nbuild = "build.rs"\n[workspace]\n' > "$d/Cargo.toml"
  printf 'fn main() { println!("{}", env!("RESTACTD_BUILD_INFO")); }\n' > "$d/src/main.rs"
}
run() { # crate-dir [VAR=value ...] -> OUT, RC; a fresh target per cell, so the rerun-if-changed watch is not exercised here
  d="$tmp/$1"; shift
  n=$((n + 1)) # a fresh target per run: the build script watches the vcs file only while it exists
  OUT="$(cd "$d" && env -u RESTACT_RELEASE_VERSION -u RESTACT_BUILD_COMMIT -u RESTACT_BUILD_JS_RUNNER_SHA -u RESTACT_BUILD_PY_RUNNER_SHA \
    CARGO_TARGET_DIR="$tmp/target-$n" "$@" cargo run -q --offline 2>&1)"; RC=$?
}

for c in host cli; do
  probe "$c"
  rm -f "$tmp/$c/.cargo_vcs_info.json"
  run "$c" RESTACT_BUILD_COMMIT=0000000
  case "$OUT" in "dev commit="*) ok "$c: a source build reports dev" ;; *) bad "$c: a source build must report dev; rc=$RC out: $OUT" ;; esac
  printf '{"git":{"sha1":"%s"},"path_in_vcs":"%s"}\n' "$SHA" "$c" > "$tmp/$c/.cargo_vcs_info.json"
  run "$c"
  case "$OUT" in "0.1.0 commit=${SHA:0:12} "*) ok "$c: a packaged crate reports the crate version" ;; *) bad "$c: a packaged crate must report 0.1.0 commit=${SHA:0:12}; rc=$RC out: $OUT" ;; esac
  run "$c" RESTACT_RELEASE_VERSION=0.1.0
  case "$OUT" in "0.1.0 commit="*) ok "$c: a packaged crate with a matching RESTACT_RELEASE_VERSION reports the crate version" ;; *) bad "$c: matching release variable; rc=$RC out: $OUT" ;; esac
  run "$c" RESTACT_RELEASE_VERSION=0.2.0
  if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -q RESTACT_RELEASE_VERSION && printf '%s' "$OUT" | grep -q 0.2.0 && printf '%s' "$OUT" | grep -q 0.1.0; then ok "$c: a packaged crate refuses a RESTACT_RELEASE_VERSION that differs"
  else bad "$c: a differing release variable must fail the build, naming it and both versions; rc=$RC out: $OUT"; fi
done
exit "$fail"
