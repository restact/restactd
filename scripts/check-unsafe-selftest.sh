#!/usr/bin/env bash
# Self-test for scripts/check-unsafe.sh (ADR-0119 D7, restact#323 review): the guard must not be
# evadable by a spelling it did not anticipate. It copies host/cwasm into a temp dir, mutates the
# copy, and runs the guard against it with CHECK_UNSAFE_CWASM_DIR=<copy> (the env var that names the
# crate directory to check; the guard defaults to host/cwasm). The pristine copy must PASS and every
# variant below must FAIL.
# Run via `make check-unsafe` (and so `make ci`).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
GUARD="$ROOT/scripts/check-unsafe.sh"
SRC="$ROOT/host/cwasm"
work="$(mktemp -d "${TMPDIR:-/tmp}/check-unsafe-selftest.XXXXXX")"
trap 'rm -rf "$work"' EXIT
fail=0
bad() { echo "check-unsafe-selftest: $*" >&2; fail=1; }

run_guard() { # $1 = crate dir
  (cd "$ROOT" && CHECK_UNSAFE_CWASM_DIR="$1" "$GUARD") >"$work/out.log" 2>&1
}

# The guard compiles the crate with rustc (counting unsafe_code diagnostics), so each copy lives in
# its own tiny workspace (`restact-cwasm` inherits edition/license/rust-version from it) with the
# repo's Cargo.lock. One target directory is shared by every case, so wasmtime is built
# once (the first run is slow; later runs reuse it).
export CARGO_TARGET_DIR="${CHECK_UNSAFE_TARGET_DIR:-$ROOT/target/check-unsafe-selftest}"

fresh() { # $1 = variant name; prints the crate copy's path ($work/<name>/cwasm)
  local w="$work/$1" d="$work/$1/cwasm"
  mkdir -p "$d"
  {
    printf '[workspace]\nresolver = "2"\nmembers = ["cwasm"]\n\n'
    sed -n '/^\[workspace.package\]/,/^$/p' "$ROOT/Cargo.toml"
  } >"$w/Cargo.toml"
  cp "$ROOT/Cargo.lock" "$w/Cargo.lock"
  cp -R "$SRC/Cargo.toml" "$SRC/src" "$d/"
  echo "$d"
}

expect_pass() {
  run_guard "$1" || { bad "$2: the pristine crate must pass, guard said:"; sed 's/^/    /' "$work/out.log" >&2; }
}
expect_fail() { # $1 = dir, $2 = label
  if run_guard "$1"; then bad "$2: the guard PASSED a variant that must fail"; else echo "ok (fails as required): $2"; fi
}

# 0. the guard honours the parameter at all: an empty directory is not a passing crate
empty="$work/empty"; mkdir -p "$empty"
expect_fail "$empty" "sentinel: an empty crate directory"

# 1. pristine
d="$(fresh pristine)"; expect_pass "$d" "pristine copy"

# 2. combined allow attribute, `unsafe` and `{` on separate lines
d="$(fresh combined_allow_split_block)"
cat >>"$d/src/lib.rs" <<'RS'

#[allow(unsafe_code, dead_code)]
fn second(engine: &Engine, artifact: &[u8]) {
    let _ = unsafe
    {
        Component::deserialize(engine, artifact)
    };
}
RS
expect_fail "$d" "#[allow(unsafe_code, dead_code)] with unsafe and { on separate lines"

# 3. #[expect(unsafe_code)]
d="$(fresh expect_attr)"
cat >>"$d/src/lib.rs" <<'RS'

#[expect(unsafe_code)]
fn second(engine: &Engine, artifact: &[u8]) {
    let _ = unsafe { Component::deserialize(engine, artifact) };
}
RS
expect_fail "$d" "#[expect(unsafe_code)]"

# 4. allow attribute split across lines
d="$(fresh multiline_allow)"
cat >>"$d/src/lib.rs" <<'RS'

#[allow(
    unsafe_code
)]
fn second(engine: &Engine, artifact: &[u8]) {
    let _ = unsafe { Component::deserialize(engine, artifact) };
}
RS
expect_fail "$d" "#[allow(\\n unsafe_code\\n)] split across lines"

# 5. unsafe extern block
d="$(fresh unsafe_extern)"
cat >>"$d/src/lib.rs" <<'RS'

unsafe extern "C" {
    pub fn abs(x: i32) -> i32;
}
RS
expect_fail "$d" 'unsafe extern "C" { ... }'

# 6. #[unsafe(no_mangle)]
d="$(fresh unsafe_no_mangle)"
cat >>"$d/src/lib.rs" <<'RS'

#[unsafe(no_mangle)]
pub extern "C" fn restact_second() {}
RS
expect_fail "$d" "#[unsafe(no_mangle)]"

# 7. the crate's own lint table turned to allow, with a decoy "deny" in another table
d="$(fresh manifest_decoy)"
sed -i 's/^unsafe_code = "deny"/unsafe_code = "allow"/' "$d/Cargo.toml"
printf '\n[package.metadata.x]\nunsafe_code = "deny"\n' >>"$d/Cargo.toml"
grep -q '^unsafe_code = "allow"' "$d/Cargo.toml" || bad "manifest_decoy: the mutation did not apply"
expect_fail "$d" '[lints.rust] unsafe_code = "allow" with a decoy "deny" under [package.metadata.x]'

# 8. a #[path] module outside src/
d="$(fresh path_module)"
mkdir -p "$d/extra"
cat >"$d/extra/x.rs" <<'RS'
#[allow(unsafe_code)]
pub fn y() {
    // SAFETY: none; this is the evasion under test.
    unsafe { core::hint::unreachable_unchecked() }
}
RS
printf '\n#[path = "../extra/x.rs"]\nmod x;\n' >>"$d/src/lib.rs"
expect_fail "$d" "a #[path] module outside src/"

# ---- re-review variants (restact#323): the reviewer's exact probes

# 9. #[path] to a file OUTSIDE the crate directory
d="$(fresh path_outside_crate)"
mkdir -p "$work/outside"
cat >"$work/outside/evil.rs" <<'RS'
#[allow(unsafe_code)]
pub fn y() -> u8 { unsafe { *core::ptr::null::<u8>() } }
RS
printf '\n#[path = "%s"]\nmod evil;\n' "$work/outside/evil.rs" >>"$d/src/lib.rs"
expect_fail "$d" '#[path = "<file outside the crate dir>"] mod evil;'

# 10. include! of a file outside the crate directory
d="$(fresh include_outside_crate)"
printf '\ninclude!("%s");\n' "$work/outside/evil.rs" >>"$d/src/lib.rs"
expect_fail "$d" 'include!("<file outside the crate dir>")'

# 11. cfg_attr-wrapped allow + #[no_mangle]
d="$(fresh cfg_attr_no_mangle)"
cat >>"$d/src/lib.rs" <<'RS'

#[cfg_attr(all(), allow(unsafe_code))]
#[no_mangle]
pub extern "C" fn restact_second() {}
RS
expect_fail "$d" '#[cfg_attr(all(), allow(unsafe_code))] + #[no_mangle]'

# 12. crate-level cfg_attr allow + #[export_name] / #[link_section]
d="$(fresh cfg_attr_export_name)"
sed -i '1i #![cfg_attr(all(), allow(unsafe_code))]' "$d/src/lib.rs"
cat >>"$d/src/lib.rs" <<'RS'

#[export_name = "restact_third"]
pub extern "C" fn third() {}
#[link_section = ".init_array"]
pub static INIT: extern "C" fn() = third;
RS
expect_fail "$d" '#![cfg_attr(all(), allow(unsafe_code))] + #[export_name] + #[link_section = ".init_array"]'

# 13. a raw C string cr"\" desyncs a naive lexer and hides a second allow + unsafe block
d="$(fresh craw_desync)"
cat >>"$d/src/lib.rs" <<'RS'

pub const _PAD: &core::ffi::CStr = cr"\";
#[allow(unsafe_code)]
pub fn second(engine: &Engine, artifact: &[u8]) -> bool {
    unsafe { Component::deserialize(engine, artifact) }.is_ok()
}
// "
RS
expect_fail "$d" 'cr"\" raw C string hides a second allow + unsafe block before a later // " comment'

# 14. controls: benign constructs must not break the guard (nested comment hiding nothing real)
d="$(fresh benign_nested_comment)"
printf '\n/* outer /* inner */ still a comment, no unsafe code here */\n' >>"$d/src/lib.rs"
expect_pass "$d" "a nested block comment with no unsafe"

# ---- two reviewed sites (restactd#1638, ADR-0119): the inherited-descriptor step is the second. The crate may
# hold exactly two `allow(unsafe_code)` sites, each beside its own SAFETY: comment; a third, or a site without
# one, fails. The pristine crate has both sites; the variants below build on it.
second_site() { # $1 = file to append to, $2 = function name, $3 = "safety" or "bare"
  {
    printf '\n'
    [ "$3" = safety ] && printf '// SAFETY: fixture; a zeroed byte is a valid u8.\n'
    printf '#[allow(unsafe_code)]\n#[allow(dead_code)]\nfn %s() -> u8 {\n' "$2"
    [ "$3" = safety ] && printf '    // SAFETY: a zeroed byte is a valid u8.\n'
    printf '    unsafe { core::mem::zeroed::<u8>() }\n}\n'
  } >>"$1"
}

# 31. the crate's own lib.rs already has the site, so a pristine crate plus one more is the third: fails
d="$(fresh third_site_in_lib)"; second_site "$d/src/lib.rs" third_one safety
expect_fail "$d" "pristine crate plus one more allow(unsafe_code) site (a third)"

# 32. a third site in a separate module
d="$(fresh third_site_in_module)"
second_site "$d/src/extra.rs" third_one safety
printf '\nmod extra;\n' >>"$d/src/lib.rs"
expect_fail "$d" "a third allow(unsafe_code) site in a new module"

# 33. the two sites are pinned to their files: one in src/lib.rs and one in src/inherited_fds.rs. A crate whose
# two sites sit elsewhere (both in lib.rs, or the second in another module) has the right counts and still fails
# the compiler's per-file check, so moving a site is a visible, reviewed change to the guard.
d="$(fresh two_sites_both_in_lib)"
rm "$d/src/inherited_fds.rs"
sed -i '/^#\[cfg(unix)\]$/d; /^pub mod inherited_fds;$/d' "$d/src/lib.rs"
second_site "$d/src/lib.rs" second_one safety
expect_fail "$d" "two sites, both in lib.rs (inherited_fds.rs holds none)"

d="$(fresh two_sites_second_in_other_module)"
mv "$d/src/inherited_fds.rs" "$d/src/inherited.rs"
sed -i 's/^pub mod inherited_fds;$/pub mod inherited;/' "$d/src/lib.rs"
expect_fail "$d" "two sites, the second in a module that is not src/inherited_fds.rs"

# 34. a site whose SAFETY: comment is not directly above its unsafe fails, even though the same file has one
# elsewhere, and so does a site with no SAFETY: comment at all.
d="$(fresh safety_not_adjacent)"
sed -i 's/^    let r = unsafe {$/    let _pad = 0;\n    let r = unsafe {/' "$d/src/inherited_fds.rs"
grep -q '_pad' "$d/src/inherited_fds.rs" || bad "safety_not_adjacent: the mutation did not apply"
expect_fail "$d" "a SAFETY: comment in the file but not directly above the unsafe"

d="$(fresh safety_missing)"
sed -i '/SAFETY:/d' "$d/src/inherited_fds.rs"
grep -q 'SAFETY:' "$d/src/inherited_fds.rs" && bad "safety_missing: the mutation did not apply"
expect_fail "$d" "an unsafe in inherited_fds.rs with no SAFETY: comment (lib.rs keeps its own)"

# 34b. a module named `target` is source, not the crate's build directory: its site is counted by the lexer (a
# third allow), and with the real second site compiled out by #[cfg(any())] the totals alone would look right, so
# the compiler's per-file count catches it too.
d="$(fresh site_in_a_module_named_target)"
mkdir "$d/src/target"
cat >"$d/src/target/mod.rs" <<'RS'
// SAFETY: fixture.
#[allow(unsafe_code)]
pub fn hidden(p: *const u8) -> u8 {
    // SAFETY: fixture.
    unsafe { *p }
}
RS
printf '\nmod target;\n' >>"$d/src/lib.rs"
sed -i 's/^fn sys(op: Op)/#[cfg(any())]\nfn sys(op: Op)/' "$d/src/inherited_fds.rs"
grep -q 'cfg(any())' "$d/src/inherited_fds.rs" || bad "site_in_a_module_named_target: the mutation did not apply"
expect_fail "$d" "a site in src/target/mod.rs with the real second site compiled out"

# 35. any unsafe in host/src is rejected (the host crate keeps `forbid`). A fake repo root carries the real guard,
# the real host manifest and one host/src file; the control without the unsafe block passes.
fake="$work/fakeroot"
mkdir -p "$fake/scripts" "$fake/host/src"
cp "$GUARD" "$fake/scripts/check-unsafe.sh"
cp "$ROOT/host/Cargo.toml" "$fake/host/Cargo.toml"
printf 'pub fn fine() {}\n' >"$fake/host/src/x.rs"
d="$(fresh host_src_control)"
run_fake() { (cd "$fake" && CHECK_UNSAFE_CWASM_DIR="$1" CHECK_UNSAFE_WASM_RUNNER_DIR="$ROOT/examples/wasm-runner" "$fake/scripts/check-unsafe.sh") >"$work/out.log" 2>&1; }
run_fake "$d" || { bad "host_src_control: a fake root with a clean host/src must pass, guard said:"; sed 's/^/    /' "$work/out.log" >&2; }
printf 'pub fn bad() { unsafe { core::hint::unreachable_unchecked() } }\n' >"$fake/host/src/x.rs"
if run_fake "$d"; then bad "host_src_unsafe: the guard PASSED an unsafe block in host/src"; else echo "ok (fails as required): an unsafe block in host/src"; fi
printf '#![allow(unsafe_code)]\npub fn f() {}\n' >"$fake/host/src/x.rs"
if run_fake "$d"; then bad "host_src_allow: the guard PASSED an allow(unsafe_code) in host/src"; else echo "ok (fails as required): an allow(unsafe_code) in host/src"; fi

# ---- third review (restact#323): the guard counts with the compiler (`cargo rustc -p
# restact-cwasm --lib -- -F unsafe_code`: one E0453 and one unsafe_code diagnostic in each of src/lib.rs and
# src/inherited_fds.rs, none elsewhere) and rejects manifest keys that move code. Which check catches which:
#   15 (C raw string, 6 hashes)       compiler count (a lexer can be desynced)
#   16 (cfg_attr path), 17 (r#path)   compiler count: the module is compiled, so its allow is an extra E0453
#   18 (use core::include as inc)     compiler count
#   19 ([lib] path outside)           manifest check (key rejected) AND compiler (diagnostic outside src/)
#   20 (build = outside)              manifest check (key rejected)
#   21-24 ([[bin]]/[[test]]/[[example]]/[[bench]] with path)  manifest check (key rejected)
mkdir -p "$work/outside"
cat >"$work/outside/evil.rs" <<'RS'
#[allow(unsafe_code)]
pub fn y(p: *const u8) -> u8 { unsafe { *p } }
RS

# 15.
d="$(fresh craw_6_hashes)"
cat >>"$d/src/lib.rs" <<'RS'

pub const _PAD: &core::ffi::CStr = cr######"\"######;
#[allow(unsafe_code)]
pub fn second(p: *const u8) -> u8 { unsafe { *p } }
// "
RS
expect_fail "$d" 'cr######"\"###### (C raw string, 6 hashes) hiding a second allow + unsafe'

# 16.
d="$(fresh cfg_attr_path)"
printf '\n#[cfg_attr(all(), path = "%s")]\nmod evil;\n' "$work/outside/evil.rs" >>"$d/src/lib.rs"
expect_fail "$d" '#[cfg_attr(all(), path = "<outside>")] mod evil;'

# 17.
d="$(fresh raw_path_attr)"
printf '\n#[r#path = "%s"]\nmod evil;\n' "$work/outside/evil.rs" >>"$d/src/lib.rs"
expect_fail "$d" '#[r#path = "<outside>"] mod evil;'

# 18.
d="$(fresh include_alias)"
printf '\nmod evil { use core::include as inc; inc!("%s"); }\n' "$work/outside/evil.rs" >>"$d/src/lib.rs"
expect_fail "$d" 'mod evil { use core::include as inc; inc!("<outside>"); }'

# 19.
d="$(fresh lib_path_outside)"
cp "$d/src/lib.rs" "$work/outside/real_lib.rs"
cat "$work/outside/evil.rs" >>"$work/outside/real_lib.rs"
printf '\n[lib]\npath = "%s"\n' "$work/outside/real_lib.rs" >>"$d/Cargo.toml"
expect_fail "$d" '[lib] path = "<outside>/real_lib.rs" (src/lib.rs left as a decoy)'

# 20.
d="$(fresh build_outside)"
printf 'fn main() {}\n' >"$work/outside/build.rs"
python3 -I - "$d/Cargo.toml" "$work/outside/build.rs" <<'PY'
import sys, re
p, b = sys.argv[1], sys.argv[2]
t = open(p).read()
t = re.sub(r'(\[package\][^\[]*)', lambda m: m.group(1).rstrip() + f'\nbuild = "{b}"\n\n', t, count=1)
open(p, "w").write(t)
PY
grep -q '^build = ' "$d/Cargo.toml" || bad "build_outside: the mutation did not apply"
expect_fail "$d" 'build = "<outside>/build.rs"'

# 21-24.
for kind in bin test example bench; do
  d="$(fresh "target_path_$kind")"
  mkdir -p "$d/extra"
  printf 'fn main() {}\n' >"$d/extra/t.rs"
  printf '\n[[%s]]\nname = "t"\npath = "extra/t.rs"\n' "$kind" >>"$d/Cargo.toml"
  expect_fail "$d" "[[$kind]] with a path key"
done

# ---- review 4 (N1): build-time code the guard must not allow in the crate
# 25. a bare build.rs (cargo auto-detects it and runs it at build time)
d="$(fresh bare_build_rs)"
printf 'fn main() {}\n' >"$d/build.rs"
expect_fail "$d" "a bare build.rs at the crate root"
if run_guard "$d"; then :; elif ! grep -q 'build\.rs' "$work/out.log"; then bad "bare build.rs: the guard's message must name build.rs"; fi

# 26. a [build-dependencies] table
d="$(fresh build_dependencies)"
printf '\n[build-dependencies]\ncc = "1"\n' >>"$d/Cargo.toml"
expect_fail "$d" "a [build-dependencies] table"

# 27. a target-specific build-dependencies table
d="$(fresh target_build_dependencies)"
printf "\n[target.'cfg(unix)'.build-dependencies]\ncc = \"1\"\n" >>"$d/Cargo.toml"
expect_fail "$d" "a [target.'cfg(unix)'.build-dependencies] table"

# 28. cargo fails before compiling anything (a cold registry that cannot fetch, restact#403): the
# guard must say cargo failed, show cargo's stderr, and not blame the diagnostic counts.
d="$(fresh cargo_fails)"
realcargo="$(command -v cargo)"
mkdir -p "$work/fakebin"
cat >"$work/fakebin/cargo" <<SH
#!/bin/sh
if [ "\$1" = rustc ]; then echo 'error: no matching package named wasmtime found' >&2; exit 101; fi
exec "$realcargo" "\$@"
SH
chmod +x "$work/fakebin/cargo"
if PATH="$work/fakebin:$PATH" run_guard "$d"; then bad "cargo_fails: the guard PASSED when cargo never compiled the crate"; else echo "ok (fails as required): cargo fails before compiling"; fi
grep -q 'did not compile .*cwasm' "$work/out.log" || bad "cargo_fails: the guard must print 'did not compile <dir>'"
grep -q 'no matching package named wasmtime found' "$work/out.log" || bad "cargo_fails: the guard must show cargo's stderr"
if grep -q 'the compiler reports 0' "$work/out.log"; then bad "cargo_fails: the guard blamed the diagnostic counts for a cargo failure"; fi

# 29. the compile must be able to fetch: no --offline
if grep -q -- '--offline' "$GUARD"; then bad "check-unsafe.sh must not pass --offline (a cold registry must fetch)"; fi

# 30. a dependency that does not compile (restact#397): the guard must show rustc's own error for it
# (here "unclosed delimiter"), and must not spend one of its three error slots on rustc's trailing
# "aborting due to N previous errors" summary.
d="$(fresh dep_does_not_compile)"
mkdir -p "$work/dep_does_not_compile/brokendep/src"
printf '[package]\nname = "brokendep"\nversion = "0.0.0"\nedition = "2021"\n' >"$work/dep_does_not_compile/brokendep/Cargo.toml"
printf 'pub fn x( {\n' >"$work/dep_does_not_compile/brokendep/src/lib.rs"
printf '\n[dependencies.brokendep]\npath = "../brokendep"\n' >>"$d/Cargo.toml"
if run_guard "$d"; then bad "dep_does_not_compile: the guard PASSED when a dependency failed to compile"; else echo "ok (fails as required): a dependency that does not compile"; fi
grep -q 'did not compile .*cwasm' "$work/out.log" || bad "dep_does_not_compile: the guard must print 'did not compile <dir>'"
grep -q 'unclosed delimiter' "$work/out.log" || bad "dep_does_not_compile: the guard must show rustc's 'unclosed delimiter' error"
if grep -q 'aborting due to' "$work/out.log"; then bad "dep_does_not_compile: an error slot was spent on rustc's 'aborting due to' summary"; fi

# ---- the wasm-runner section: exactly two allows (artifact.rs: the one deserialize; platform.rs:
# the custom-platform C API), exactly one `deserialize` call and nothing else that loads precompiled
# code, a SAFETY: comment beside each allow, and unsafe_code = "deny" in the manifest. The directory
# the guard checks for it comes from CHECK_UNSAFE_WASM_RUNNER_DIR (default examples/wasm-runner).
# The copy holds what the real crate holds and nothing more: Wasmtime is a sibling stub crate
# outside the guarded directory, so the guard is held to counting what the crate itself contains.
run_guard_wr() { # $1 = wasm-runner crate dir
  (cd "$ROOT" && CHECK_UNSAFE_WASM_RUNNER_DIR="$1" "$GUARD") >"$work/out.log" 2>&1
}
wr_expect_pass() {
  run_guard_wr "$1" || { bad "$2: the pristine wasm-runner copy must pass, guard said:"; sed 's/^/    /' "$work/out.log" >&2; }
}
wr_expect_fail() { # $1 = dir, $2 = label
  if run_guard_wr "$1"; then bad "wasm-runner: the guard PASSED a variant that must fail ($2)"; else echo "ok (fails as required): wasm-runner $2"; fi
}
wr_fresh() { # $1 = variant name; prints the crate dir
  local w="$work/wr_$1" d="$work/wr_$1/wasm-runner"
  mkdir -p "$d/src" "$w/wasmtime/src"
  cat >"$w/wasmtime/Cargo.toml" <<'TOML'
[package]
name = "wasmtime"
version = "0.0.0"
edition = "2021"

[workspace]
TOML
  cat >"$w/wasmtime/src/lib.rs" <<'RS'
pub mod component {
    pub struct Component;
    impl Component {
        pub unsafe fn deserialize(_e: &(), _b: &[u8]) -> Result<Component, ()> { Ok(Component) }
        pub unsafe fn deserialize_file(_e: &(), _p: &str) -> Result<Component, ()> { Ok(Component) }
        pub unsafe fn deserialize_raw(_e: &(), _b: &[u8]) -> Result<Component, ()> { Ok(Component) }
    }
}
pub struct Module;
impl Module {
    pub unsafe fn deserialize(_e: &(), _b: &[u8]) -> Result<Module, ()> { Ok(Module) }
}
RS
  cat >"$d/Cargo.toml" <<'TOML'
[package]
name = "wasm-runner"
version = "0.1.0"
edition = "2021"
publish = false

[dependencies]
wasmtime = { path = "../wasmtime" }

[lints.rust]
unsafe_code = "deny"

[workspace]
TOML
  cat >"$d/src/lib.rs" <<'RS'
mod artifact;
mod platform;
RS
  cat >"$d/src/artifact.rs" <<'RS'
use wasmtime::component::Component;

// SAFETY: the caller has checked the sha256 of `bytes` against the run header.
#[allow(unsafe_code)]
pub fn load_artifact(bytes: &[u8]) -> Result<Component, ()> {
    unsafe { Component::deserialize(&(), bytes) }
}
RS
  cat >"$d/src/platform.rs" <<'RS'
// SAFETY: these are the custom-platform entry points Wasmtime links against.
#![allow(unsafe_code)]

#[no_mangle]
pub unsafe extern "C" fn wasmtime_tls_get() -> *mut u8 {
    core::ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn wasmtime_tls_set(_p: *mut u8) {}

#[no_mangle]
pub unsafe extern "C" fn wasmtime_mprotect(_p: *mut u8, _n: usize, _f: u32) -> i32 {
    0
}
RS
  echo "$d"
}
# Replace the one deserialize call in artifact.rs with $2 (a Rust statement block body).
wr_body() { # $1 = dir, $2 = new body
  python3 -I - "$1/src/artifact.rs" "$2" <<'PY'
import sys
p, body = sys.argv[1], sys.argv[2]
t = open(p).read().replace("    unsafe { Component::deserialize(&(), bytes) }\n", body + "\n")
open(p, "w").write(t)
PY
}

wr_empty="$work/wr_empty"; mkdir -p "$wr_empty"
wr_expect_fail "$wr_empty" "sentinel: an empty crate directory"

d="$(wr_fresh pristine)"; wr_expect_pass "$d" "pristine wasm-runner copy"

d="$(wr_fresh third_allow)"
cat >>"$d/src/lib.rs" <<'RS'

#[allow(unsafe_code)]
fn third() {
    let _ = unsafe { core::mem::zeroed::<u8>() };
}
RS
wr_expect_fail "$d" "a third #[allow(unsafe_code)]"

d="$(wr_fresh unsafe_in_third_file)"
printf 'pub fn zero() -> u8 {\n    unsafe { core::mem::zeroed::<u8>() }\n}\n' >"$d/src/extra.rs"
printf 'mod extra;\n' >>"$d/src/lib.rs"
wr_expect_fail "$d" "an unsafe block in a third file, allow count unchanged"

d="$(wr_fresh second_deserialize)"
wr_body "$d" '    let first = unsafe { Component::deserialize(&(), bytes) };
    let _second = unsafe { Component::deserialize(&(), bytes) };
    first'
wr_expect_fail "$d" "two Component::deserialize calls under the one allow"

d="$(wr_fresh deserialize_file)"
wr_body "$d" '    let _file = unsafe { Component::deserialize_file(&(), "artifact.bin") };
    unsafe { Component::deserialize(&(), bytes) }'
wr_expect_fail "$d" "Component::deserialize_file beside the one deserialize"

d="$(wr_fresh deserialize_raw)"
wr_body "$d" '    let _raw = unsafe { Component::deserialize_raw(&(), bytes) };
    unsafe { Component::deserialize(&(), bytes) }'
wr_expect_fail "$d" "Component::deserialize_raw beside the one deserialize"

d="$(wr_fresh module_deserialize)"
wr_body "$d" '    let _m = unsafe { wasmtime::Module::deserialize(&(), bytes) };
    unsafe { Component::deserialize(&(), bytes) }'
wr_expect_fail "$d" "wasmtime::Module::deserialize beside the one deserialize"

d="$(wr_fresh alias_use_as)"
wr_body "$d" '    use wasmtime::component::Component as C;
    let _a = unsafe { C::deserialize(&(), bytes) };
    unsafe { Component::deserialize(&(), bytes) }'
wr_expect_fail "$d" "use ... Component as C; C::deserialize"

d="$(wr_fresh alias_angle_brackets)"
wr_body "$d" '    let _a = unsafe { <Component>::deserialize(&(), bytes) };
    unsafe { Component::deserialize(&(), bytes) }'
wr_expect_fail "$d" "<Component>::deserialize"

d="$(wr_fresh deserialize_in_platform)"
python3 -I - "$d/src/artifact.rs" "$d/src/platform.rs" <<'PY'
import sys
a, p = sys.argv[1], sys.argv[2]
t = open(a).read().replace("    unsafe { Component::deserialize(&(), bytes) }\n", "    Err(())\n")
open(a, "w").write(t)
q = open(p).read() + "\npub unsafe fn load(bytes: &[u8]) -> Result<wasmtime::component::Component, ()> {\n    wasmtime::component::Component::deserialize(&(), bytes)\n}\n"
open(p, "w").write(q)
PY
wr_expect_fail "$d" "the one deserialize moved into platform.rs"

d="$(wr_fresh manifest_lint_not_deny)"
sed -i 's/^unsafe_code = "deny"/unsafe_code = "warn"/' "$d/Cargo.toml"
grep -q 'unsafe_code = "warn"' "$d/Cargo.toml" || bad "manifest_lint_not_deny: the mutation did not apply"
wr_expect_fail "$d" 'manifest unsafe_code = "warn"'

d="$(wr_fresh manifest_lint_missing)"
sed -i '/^\[lints.rust\]/d; /^unsafe_code = /d' "$d/Cargo.toml"
wr_expect_fail "$d" "manifest without an unsafe_code lint"

d="$(wr_fresh no_safety_comment)"
sed -i '/SAFETY:/d' "$d/src/artifact.rs"
grep -q 'SAFETY' "$d/src/artifact.rs" && bad "no_safety_comment: the mutation did not apply"
wr_expect_fail "$d" "artifact.rs without a SAFETY: comment"

d="$(wr_fresh no_safety_comment_platform)"
sed -i '/SAFETY:/d' "$d/src/platform.rs"
grep -q 'SAFETY' "$d/src/platform.rs" && bad "no_safety_comment_platform: the mutation did not apply"
wr_expect_fail "$d" "platform.rs without a SAFETY: comment"

d="$(wr_fresh platform_allow_dropped)"
sed -i '/#!\[allow(unsafe_code)\]/d' "$d/src/platform.rs"
wr_expect_fail "$d" "platform.rs without its allow"

# The one shared #[path] (restactd's compiled-unit count): allowed once in lib.rs, at that exact path, and
# the file it names is held to the no-unsafe rules. src/../../../ of a copy is $work, as for the real crate.
shared="$work/host/src/wasm_exec/component_count.rs"; mkdir -p "$(dirname "$shared")"
add_shared() { printf '\n#[path = "../../../host/src/wasm_exec/component_count.rs"]\nmod component_count;\n' >>"$1/src/lib.rs"; }
printf 'pub(crate) const N: usize = 1;\n' >"$shared"
d="$(wr_fresh shared_path)"; add_shared "$d"; wr_expect_pass "$d" "the shared component_count #[path]"
d="$(wr_fresh shared_path_twice)"; add_shared "$d"; printf '#[path = "../../../host/src/wasm_exec/component_count.rs"]\nmod again;\n' >>"$d/src/lib.rs"
wr_expect_fail "$d" "the shared #[path] used twice"
d="$(wr_fresh shared_path_decoy)"; printf '\n// #[path = "../../../host/src/wasm_exec/component_count.rs"]\n#[path = "%s"]\nmod evil;\n' "$work/outside/evil.rs" >>"$d/src/lib.rs"
wr_expect_fail "$d" "a commented copy of the shared #[path] beside another #[path]"
d="$(wr_fresh shared_path_other_file)"; add_shared "$d"; mv "$d/src/lib.rs" "$d/src/x.rs"; printf 'mod artifact;\nmod platform;\nmod x;\n' >"$d/src/lib.rs"
wr_expect_fail "$d" "the shared #[path] outside lib.rs"
printf 'pub fn f() { unsafe { core::hint::unreachable_unchecked() } }\n' >"$shared"
d="$(wr_fresh shared_file_unsafe)"; add_shared "$d"; wr_expect_fail "$d" "the shared file holds an unsafe block"
printf '#![allow(unsafe_code)]\n' >"$shared"
d="$(wr_fresh shared_file_allow)"; add_shared "$d"; wr_expect_fail "$d" "the shared file holds an allow(unsafe_code)"
rm -f "$shared"
d="$(wr_fresh shared_file_missing)"; add_shared "$d"; wr_expect_fail "$d" "the shared file is missing"

[ "$fail" = 0 ] && echo "check-unsafe-selftest: ok"
exit "$fail"
