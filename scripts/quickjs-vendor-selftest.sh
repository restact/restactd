#!/usr/bin/env bash
# Selftest of scripts/quickjs-vendor.sh (ADR-0182): every way the vendored QuickJS tree can stop being
# "the pristine crate, minus EXCLUDE, plus the patch series" must make `--check` fail, and a good copy
# must pass. Fixtures are a tiny synthetic crate and a one-line patch, built under ${TMPDIR:-/tmp}.
#
# Interface pinned here (the script under test must honour it; the defaults are the repo's real paths):
#   QUICKJS_VENDOR_DIR       dir holding SOURCE, patches/ and rquickjs-sys/   (default examples/js-runner/quickjs)
#   QUICKJS_VENDOR_MANIFEST  dir holding the runner's Cargo.toml and Cargo.lock (default examples/js-runner)
#   QUICKJS_VENDOR_CRATE     a local pristine .crate; when set it is the only source (never downloaded), and
#                            it is verified against SOURCE's SHA256 like a download would be
#   Both dir variables are relative to the current directory, which must be inside a git work tree
#   (the tracked-content comparison runs `git ls-files`).
#   --check   exit 0 good; 1 the tree/manifest is wrong (stderr names the offender); 2 the pristine crate is
#             unavailable, does not match SHA256, or SOURCE is malformed (fail closed). Never writes.
#   --write   as --check, then makes the tree match; on exit 2 the tree is left untouched.
#   --selftest is this file.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-vendor-selftest.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

S="$HERE/quickjs-vendor.sh"
if [ ! -x "$S" ]; then
  bad "scripts/quickjs-vendor.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }
gitc() { git -c user.name=selftest -c user.email=selftest@example.invalid "$@"; }

PATCH_BODY='--- a/quickjs.c
+++ b/quickjs.c
@@ -1,3 +1,3 @@
 line one
-line two
+line two patched
 line three'
PATCH2_BODY='--- a/quickjs.c
+++ b/quickjs.c
@@ -1,3 +1,3 @@
 line one
 line two patched
-line three
+line three patched'

# mkgood DIR : DIR/pristine.crate, and DIR/repo, a git repo holding the vendored tree, SOURCE, one patch and
# the runner manifests, all consistent.
mkgood() {
  local d="$1" c="$1/crate/rquickjs-sys-0.0.1" sha
  rm -rf "$d"; mkdir -p "$c/src" "$c/quickjs/docs" "$c/quickjs/.github" "$c/vendor" "$d/repo/quickjs/patches" "$d/repo/manifest"
  printf '[package]\nname = "rquickjs-sys"\nversion = "0.0.1"\n' > "$c/Cargo.toml"
  printf 'pub fn f() {}\n' > "$c/src/lib.rs"
  printf 'fn main() {\n    println!("cargo:rerun-if-env-changed=CC");\n}\n' > "$c/build.rs"
  printf 'line one\nline two\nline three\n' > "$c/quickjs/quickjs.c"
  printf 'MIT notice\n' > "$c/quickjs/LICENSE"
  printf 'a\n' > "$c/quickjs/quickjs.h"
  printf 'docs\n' > "$c/quickjs/docs/index.md"
  printf 'ci\n' > "$c/quickjs/.github/ci.yml"
  printf 'binary\n' > "$c/vendor/libc.a"
  printf 'lock\n' > "$c/Cargo.lock"
  printf '{}\n' > "$c/.cargo-ok"
  tar -C "$d/crate" -czf "$d/pristine.crate" rquickjs-sys-0.0.1
  sha="$(sha256 "$d/pristine.crate")"
  # the vendored tree: the crate minus EXCLUDE, with the patch applied
  mkdir -p "$d/repo/quickjs/rquickjs-sys/src" "$d/repo/quickjs/rquickjs-sys/quickjs"
  cp "$c/Cargo.toml" "$d/repo/quickjs/rquickjs-sys/Cargo.toml"
  cp "$c/src/lib.rs" "$d/repo/quickjs/rquickjs-sys/src/lib.rs"
  cp "$c/build.rs" "$d/repo/quickjs/rquickjs-sys/build.rs"
  cp "$c/quickjs/LICENSE" "$d/repo/quickjs/rquickjs-sys/quickjs/LICENSE"
  cp "$c/quickjs/quickjs.h" "$d/repo/quickjs/rquickjs-sys/quickjs/quickjs.h"
  printf 'line one\nline two patched\nline three\n' > "$d/repo/quickjs/rquickjs-sys/quickjs/quickjs.c"
  printf 'From: selftest\nSubject: [PATCH] one line\n\nUpstream: none yet\nLicense: MIT\n---\n%s\n' "$PATCH_BODY" > "$d/repo/quickjs/patches/0001-one-line.patch"
  cat > "$d/repo/quickjs/SOURCE" <<EOF
CRATE=rquickjs-sys
VERSION=0.0.1
SHA256=$sha
URL=https://invalid.example/rquickjs-sys-0.0.1.crate
QUICKJS_NG_COMMIT=0000000000000000000000000000000000000000
EXCLUDE=vendor/ quickjs/docs/ quickjs/.github/ Cargo.lock .cargo-ok
EOF
  cat > "$d/repo/manifest/Cargo.toml" <<'EOF'
[package]
name = "fake-runner"
version = "0.1.0"
edition = "2021"

[dependencies]
rquickjs = { version = "=0.0.1", default-features = false, features = ["std"] }

[patch.crates-io]
rquickjs-sys = { path = "quickjs/rquickjs-sys" }

[workspace]
exclude = ["quickjs/rquickjs-sys"]
EOF
  cat > "$d/repo/manifest/Cargo.lock" <<'EOF'
version = 4

[[package]]
name = "rquickjs"
version = "0.0.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1111111111111111111111111111111111111111111111111111111111111111"
dependencies = [
 "rquickjs-sys",
]

[[package]]
name = "rquickjs-sys"
version = "0.0.1"
EOF
  ( cd "$d/repo" && git init -q . && git add -A && gitc commit -q -m fixture )
}

GOOD="$TMP/good"; mkgood "$GOOD"
mkdir -p "$TMP/t"

# run DIR ARGS... -> OUT ERR RC (cwd = the fixture repo, temp files into $TMP/t)
run() {
  local d="$1"; shift
  OUT="$(cd "$d/repo" && TMPDIR="$TMP/t" QUICKJS_VENDOR_DIR=quickjs QUICKJS_VENDOR_MANIFEST=manifest \
    QUICKJS_VENDOR_CRATE="${CRATE_OVERRIDE:-$d/pristine.crate}" "$S" "$@" 2>"$TMP/err")"
  RC=$?; ERR="$(cat "$TMP/err")"
}
dirty() { ( cd "$1/repo" && git status --porcelain --ignored ); }
edit() { # edit FILE SED_EXPR
  sed -e "$2" "$1" > "$1.new" && mv "$1.new" "$1"
}
commit() { ( cd "$1/repo" && git add -A -f && gitc commit -q -m mutant ); }
fresh() { rm -rf "$TMP/m"; cp -R "$GOOD" "$TMP/m"; }

# refused DESC RC WORD : after a mutation of $TMP/m, --check exits RC, names WORD, and writes nothing
refused() {
  local desc="$1" rc="$2" word="$3" before after
  before="$(dirty "$TMP/m")"
  run "$TMP/m" --check
  after="$(dirty "$TMP/m")"
  if [ "$RC" -eq "$rc" ] && printf '%s' "$ERR" | grep -qiE -- "$word" && [ "$before" = "$after" ]; then ok "$desc"
  else bad "$desc" "rc=$RC (want $rc) stderr=[$ERR] (want /$word/) tree untouched=$([ "$before" = "$after" ] && echo yes || echo no)"; fi
}
V=quickjs/rquickjs-sys

# ---- a good copy ---------------------------------------------------------------------------------------
run "$GOOD" --check
if [ "$RC" -eq 0 ]; then ok "a pristine crate + series tree passes --check"; else bad "a good tree passes --check" "rc=$RC stderr=[$ERR]"; fi
if [ -z "$(dirty "$GOOD")" ]; then ok "--check writes nothing into the work tree"; else bad "--check writes nothing" "$(dirty "$GOOD")"; fi
if [ -z "$(ls -A "$TMP/t")" ]; then ok "--check leaves nothing behind in TMPDIR"; else bad "--check leaves nothing behind in TMPDIR" "$(ls -A "$TMP/t")"; fi
run "$GOOD"
if [ "$RC" -eq 0 ]; then ok "no argument means --check"; else bad "no argument means --check" "rc=$RC stderr=[$ERR]"; fi

# ---- TMPDIR inside a git work tree (restactd#1680) ---------------------------------------------------------
# git apply run in a temp dir under a repository resolves the patch paths against that repository, so the
# check must not depend on where the caller's TMPDIR lives.
mkdir -p "$TMP/envrepo/tmp"; ( cd "$TMP/envrepo" && git init -q . ) && printf "tmp/\n" > "$TMP/envrepo/.gitignore"
run_in_repo_tmp() { # run_in_repo_tmp DIR -> OUT ERR RC, with TMPDIR inside a git work tree
  OUT="$(cd "$1/repo" && TMPDIR="$TMP/envrepo/tmp" QUICKJS_VENDOR_DIR=quickjs QUICKJS_VENDOR_MANIFEST=manifest \
    QUICKJS_VENDOR_CRATE="$1/pristine.crate" "$S" --check 2>"$TMP/err")"
  RC=$?; ERR="$(cat "$TMP/err")"
}
# The real series carries git-style `diff --git` headers; inside a repository git apply skips such a patch
# (its path is resolved against the enclosing repo), so the fixture uses them too.
gitstyle() { printf 'From: selftest\n\nUpstream: none yet\nLicense: MIT\n---\ndiff --git a/quickjs.c b/quickjs.c\n%s\n' "$PATCH_BODY" > "$1/repo/quickjs/patches/0001-one-line.patch"; commit "$1"; }
fresh; gitstyle "$TMP/m"
run "$TMP/m" --check
if [ "$RC" -eq 0 ]; then ok "a git-style series passes --check with the caller's TMPDIR"; else bad "a git-style series passes --check with the caller's TMPDIR" "rc=$RC stderr=[$ERR]"; fi
run_in_repo_tmp "$TMP/m"
if [ "$RC" -eq 0 ] && ! printf '%s%s' "$OUT" "$ERR" | grep -qi 'differs'; then ok "--check passes on a good tree when TMPDIR is inside a git work tree"
else bad "--check passes on a good tree when TMPDIR is inside a git work tree" "rc=$RC stderr=[$ERR]"; fi
fresh; gitstyle "$TMP/m"; echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"; commit "$TMP/m"
run_in_repo_tmp "$TMP/m"
if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep -q 'quickjs\.c'; then ok "--check still fails on an edited vendored file when TMPDIR is inside a git work tree"
else bad "--check still fails on an edited vendored file when TMPDIR is inside a git work tree" "rc=$RC stderr=[$ERR]"; fi
if [ -z "$(ls -A "$TMP/envrepo/tmp")" ]; then ok "--check leaves nothing behind in a TMPDIR inside a git work tree"; else bad "--check leaves nothing behind in a TMPDIR inside a git work tree" "$(ls -A "$TMP/envrepo/tmp")"; fi

# ---- a colon in TMPDIR ---------------------------------------------------------------------------------------
# git reads the ceiling list as colon-separated, so such a work directory must be refused, never run with every patch skipped.
mkdir -p "$TMP/co:lon"
for mode in --check --write; do
  fresh; gitstyle "$TMP/m"; before="$(dirty "$TMP/m")"
  OUT="$(cd "$TMP/m/repo" && TMPDIR="$TMP/co:lon" QUICKJS_VENDOR_DIR=quickjs QUICKJS_VENDOR_MANIFEST=manifest \
    QUICKJS_VENDOR_CRATE="$TMP/m/pristine.crate" "$S" "$mode" 2>"$TMP/err")"
  RC=$?; ERR="$(cat "$TMP/err")"
  if [ "$RC" -eq 2 ] && printf '%s' "$ERR" | grep -q 'TMPDIR' && [ "$before" = "$(dirty "$TMP/m")" ] && [ -z "$(ls -A "$TMP/co:lon")" ]; then ok "a colon in TMPDIR is refused by $mode (exit 2, nothing written or left behind)"
  else bad "a colon in TMPDIR is refused by $mode" "rc=$RC stderr=[$ERR] tree untouched=$([ "$before" = "$(dirty "$TMP/m")" ] && echo yes || echo no)"; fi
done

# ---- the tree is not pristine + series -------------------------------------------------------------------
fresh; echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"; commit "$TMP/m"
refused "an edited vendored file (committed) fails" 1 'quickjs\.c'
fresh; echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"
refused "an uncommitted edit of a vendored file fails" 1 'quickjs\.c'
fresh; echo x > "$TMP/m/repo/$V/extra.c"; commit "$TMP/m"
refused "an extra tracked file fails" 1 'extra\.c'
fresh; echo x > "$TMP/m/repo/$V/stray.c"
refused "an untracked stray file fails" 1 'stray\.c'
fresh; echo '*.o' > "$TMP/m/repo/.gitignore"; commit "$TMP/m"; echo x > "$TMP/m/repo/$V/hidden.o"
refused "an ignored stray file fails" 1 'hidden\.o'
fresh; ( cd "$TMP/m/repo" && git rm -q "$V/src/lib.rs" ) && commit "$TMP/m"
refused "a missing file fails" 1 'lib\.rs'
fresh; mkdir -p "$TMP/m/repo/$V/vendor"; echo x > "$TMP/m/repo/$V/vendor/libc.a"; commit "$TMP/m"
refused "a kept EXCLUDE file (the prebuilt libc.a) fails" 1 'libc\.a'
fresh; echo 'x' > "$TMP/m/repo/$V/Cargo.lock"; commit "$TMP/m"
refused "a kept crate Cargo.lock fails" 1 'Cargo\.lock'
fresh; ( cd "$TMP/m/repo" && git rm -q "$V/quickjs/LICENSE" ) && commit "$TMP/m"
refused "a deleted upstream LICENSE fails" 1 'LICENSE'

# ---- the series is not what the tree says ---------------------------------------------------------------
fresh; edit "$TMP/m/repo/quickjs/patches/0001-one-line.patch" 's/^ line one/ line uno/'; commit "$TMP/m"
refused "a patch that no longer applies fails" 1 '0001'
fresh; ( cd "$TMP/m/repo" && git rm -q quickjs/patches/0001-one-line.patch ) && commit "$TMP/m"
refused "a missing patch (tree still carries its change) fails" 1 'quickjs\.c'
fresh; printf 'From: selftest\n\nUpstream: none yet\nLicense: MIT\n---\n%s\n' "$PATCH2_BODY" > "$TMP/m/repo/quickjs/patches/0002-more.patch"; commit "$TMP/m"
refused "an extra patch the tree does not carry fails" 1 'quickjs\.c'
fresh; ( cd "$TMP/m/repo" && git rm -q quickjs/patches/0001-one-line.patch ) && printf 'line one\nline two\nline three\n' > "$TMP/m/repo/$V/quickjs/quickjs.c" && commit "$TMP/m"
refused "a vendored tree with an empty series fails (delete the tree, SOURCE and the wiring instead)" 1 'series|patch'

# ---- the pristine source ---------------------------------------------------------------------------------
fresh; edit "$TMP/m/repo/quickjs/SOURCE" 's/^SHA256=.*/SHA256=0000000000000000000000000000000000000000000000000000000000000000/'; commit "$TMP/m"
refused "a wrong SHA256 pin is exit 2 (fail closed)" 2 'sha256|checksum'
fresh; printf 'tampered\n' >> "$TMP/m/pristine.crate"
refused "a pristine .crate that does not match its pin is exit 2" 2 'sha256|checksum'
fresh; grep -v '^SHA256=' "$TMP/m/repo/quickjs/SOURCE" > "$TMP/m/src.new" && mv "$TMP/m/src.new" "$TMP/m/repo/quickjs/SOURCE"; commit "$TMP/m"
refused "a SOURCE without SHA256 is exit 2" 2 'sha256|source'
fresh; CRATE_OVERRIDE="$TMP/m/no-such.crate"
refused "an unavailable pristine .crate is exit 2, never a fallback to an unverified source" 2 'crate|pristine'
CRATE_OVERRIDE=

# ---- the silent "patch not used" fallback and the wiring -------------------------------------------------
fresh; edit "$TMP/m/repo/manifest/Cargo.toml" '/^\[patch.crates-io\]/,/^rquickjs-sys/d'; commit "$TMP/m"
refused "no [patch.crates-io] for rquickjs-sys fails" 1 'patch'
fresh; edit "$TMP/m/repo/manifest/Cargo.toml" 's|path = "quickjs/rquickjs-sys"|path = "elsewhere/rquickjs-sys"|'; commit "$TMP/m"
refused "a [patch] pointing at another path fails" 1 'patch|path'
fresh; edit "$TMP/m/repo/manifest/Cargo.lock" 's|^version = "0.0.1"$|version = "0.0.1"|; /name = "rquickjs-sys"/{n;s|0.0.1|0.0.2|;}'; commit "$TMP/m"
refused "a lock whose rquickjs-sys version no longer matches SOURCE (patch unused after a bump) fails" 1 'version|0\.0\.2|patch'
fresh; printf 'source = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "2222222222222222222222222222222222222222222222222222222222222222"\n' >> "$TMP/m/repo/manifest/Cargo.lock"; commit "$TMP/m"
refused "a lock entry for rquickjs-sys from the registry (the unpatched crate) fails" 1 'source|registry'
fresh; edit "$TMP/m/repo/manifest/Cargo.toml" 's/version = "=0.0.1"/version = "0.0.1"/'; commit "$TMP/m"
refused "an unpinned rquickjs fails" 1 'rquickjs'
fresh; edit "$TMP/m/repo/manifest/Cargo.toml" '/^exclude/d'; commit "$TMP/m"
refused "a workspace without the exclude (third-party code would lint as a member) fails" 1 'exclude|workspace'

# ---- the download URL is never read from SOURCE; the allow-empty opt-in expires --------------------------------
# A SOURCE URL pointing at a crate that matches SHA256 would let a PR repack the crate; the URL is ignored and
# derived from CRATE and VERSION. A fake curl on PATH records the request and fails, so no network is used.
fresh; mkdir -p "$TMP/m/emptyhome" "$TMP/m/bin"
printf '#!/bin/sh\nprintf "%%s\\n" "$@" > "%s/m/curl.args"\nexit 22\n' "$TMP" > "$TMP/m/bin/curl"; chmod +x "$TMP/m/bin/curl"
edit "$TMP/m/repo/quickjs/SOURCE" "s|^URL=.*|URL=file://$TMP/m/pristine.crate|"; commit "$TMP/m"
before="$(dirty "$TMP/m")"
OUT="$(cd "$TMP/m/repo" && env -u QUICKJS_VENDOR_CRATE PATH="$TMP/m/bin:$PATH" CARGO_HOME="$TMP/m/emptyhome" TMPDIR="$TMP/t" QUICKJS_VENDOR_DIR=quickjs QUICKJS_VENDOR_MANIFEST=manifest "$S" --check 2>"$TMP/err")"; RC=$?
if [ "$RC" -eq 2 ] && [ "$(dirty "$TMP/m")" = "$before" ] \
  && grep -qx 'https://static.crates.io/crates/rquickjs-sys/rquickjs-sys-0.0.1.crate' "$TMP/m/curl.args" 2>/dev/null \
  && ! grep -q 'file:' "$TMP/m/curl.args"; then ok "a SOURCE URL is ignored: the crate is fetched from the derived crates.io URL (exit 2)"
else bad "a SOURCE URL is ignored" "rc=$RC curl=[$(cat "$TMP/m/curl.args" 2>/dev/null)] stderr=[$(cat "$TMP/err")]"; fi
fresh; printf 'ALLOW_EMPTY_SERIES=1\n' >> "$TMP/m/repo/quickjs/SOURCE"; commit "$TMP/m"
refused "ALLOW_EMPTY_SERIES with a non-empty series fails (the opt-in must be deleted with the first patch)" 1 'ALLOW_EMPTY_SERIES'
fresh; ( cd "$TMP/m/repo" && git rm -q quickjs/patches/0001-one-line.patch ) && printf 'line one\nline two\nline three\n' > "$TMP/m/repo/$V/quickjs/quickjs.c" && printf 'ALLOW_EMPTY_SERIES=1\n' >> "$TMP/m/repo/quickjs/SOURCE" && commit "$TMP/m"
run "$TMP/m" --check
if [ "$RC" -eq 0 ]; then ok "ALLOW_EMPTY_SERIES with an empty series passes"; else bad "ALLOW_EMPTY_SERIES with an empty series passes" "rc=$RC stderr=[$ERR]"; fi

# ---- a patch may only touch files the crate compiles -----------------------------------------------------
fresh; printf 'From: selftest\n\nUpstream: none yet\nLicense: MIT\n---\n--- a/quickjs.h\n+++ b/quickjs.h\n@@ -1 +1 @@\n-a\n+b\n' > "$TMP/m/repo/quickjs/patches/0002-header.patch"; commit "$TMP/m"
refused "a patch touching a file outside the allowlist (quickjs.h) fails" 1 'changes quickjs/quickjs.h'
fresh; printf 'diff --git a/quickjs.c b/moved.c\nsimilarity index 100%%\nrename from quickjs.c\nrename to moved.c\n' > "$TMP/m/repo/quickjs/patches/0002-rename.patch"; commit "$TMP/m"
refused "a rename patch, which has no ---/+++ lines, is still held to the allowlist" 1 'adds or removes a file.*quickjs/moved.c'
fresh; printf 'diff --git a/quickjs.c b/quickjs.c\nold mode 100644\nnew mode 100755\n' > "$TMP/m/repo/quickjs/patches/0002-mode.patch"; commit "$TMP/m"
refused "a mode-change patch fails" 1 'mode change'
fresh; printf -- '--- /dev/null\n+++ "b/cut\\tils.h"\n@@ -0,0 +1 @@\n+x\n' > "$TMP/m/repo/quickjs/patches/0002-tabname.patch"; commit "$TMP/m"
refused "a new file whose quoted name hides an allowlisted one fails" 1 'adds or removes a file'
fresh; printf -- '--- a/quickjs.h\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n' > "$TMP/m/repo/quickjs/patches/0002-delete.patch"; commit "$TMP/m"
refused "an old-style deletion patch fails" 1 'adds or removes a file.*quickjs/quickjs.h'
fresh; rm "$TMP/m/repo/$V/quickjs/quickjs.h"; ln -s "$GOOD/repo/$V/quickjs/quickjs.h" "$TMP/m/repo/$V/quickjs/quickjs.h"; commit "$TMP/m"
refused "a committed symlink in the vendored tree fails (cmp would follow it)" 1 'symlink'
fresh; printf 'diff --git a/quickjs.h b/quickjs.h\nindex 7898192..6178079 100644\nGIT binary patch\nliteral 2\nJcmYdHdH?\n\nliteral 2\nJcmYdHdH?\n\n' > "$TMP/m/repo/quickjs/patches/0002-binary.patch"; commit "$TMP/m"
refused "a binary patch fails (review cannot read it)" 1 'binary hunk'

# ---- EXCLUDE entries are literal paths that exist --------------------------------------------------------
fresh; edit "$TMP/m/repo/quickjs/SOURCE" 's|^EXCLUDE=.*|& vendor/*|'; commit "$TMP/m"
refused "an EXCLUDE entry that matches nothing (a glob is not expanded) fails" 1 'EXCLUDE'

# ---- more ways to build the unpatched crate --------------------------------------------------------------
fresh; mkdir -p "$TMP/m/repo/manifest/.cargo"; printf '[patch.crates-io]\nrquickjs-sys = { path = "/elsewhere" }\n' > "$TMP/m/repo/manifest/.cargo/config.toml"; commit "$TMP/m"
refused "a cargo config that patches rquickjs-sys (it overrides the manifest) fails" 1 'config'
fresh; mkdir -p "$TMP/m/repo/.cargo"; printf '[patch.crates-io]\nrquickjs-sys = { path = "/elsewhere" }\n' > "$TMP/m/repo/.cargo/config"; commit "$TMP/m"
refused "a cargo config on an ancestor directory that patches rquickjs-sys fails" 1 'config'
fresh; mkdir -p "$TMP/m/repo/manifest/.cargo"; printf '[ patch . "crates-io" ]\n"rquickjs-sys" = { path = "/elsewhere" }\n' > "$TMP/m/repo/manifest/.cargo/config.toml"; commit "$TMP/m"
refused "a cargo config with an unusually spelled [patch] table fails" 1 'config'
fresh; mkdir -p "$TMP/m/repo/manifest/.cargo"; printf '[patch.crates-io]\n"rquickjs\\u002Dsys" = { path = "/elsewhere" }\n' | sed 's/rquickjs/rquick\\u006Ajs/' > "$TMP/m/repo/manifest/.cargo/config.toml"; commit "$TMP/m"
refused "a cargo config spelling the crate with \\u escapes fails" 1 'config'
fresh; printf '\n[[package]]\nname = "rquickjs-sys"\nversion = "0.0.1"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n' >> "$TMP/m/repo/manifest/Cargo.lock"; commit "$TMP/m"
refused "a second rquickjs-sys lock entry fails" 1 'exactly one'

# ---- the crate-level series: crate-patches/*.patch, relative to the crate root, build.rs only ----------------
# The C series cannot carry a build.rs change (its patches apply under quickjs/ and are held to the C allowlist),
# so a second series applies at the crate root and may edit build.rs and nothing else. The two allowlists stay apart.
CP=quickjs/crate-patches
CPN=0001-rerun-if-the-vendored-c-changes.patch
CP_BUILD='diff --git a/build.rs b/build.rs
--- a/build.rs
+++ b/build.rs
@@ -1,3 +1,4 @@
 fn main() {
     println!("cargo:rerun-if-env-changed=CC");
+    println!("cargo:rerun-if-changed=quickjs/quickjs.c");
 }'
# cpatch NAME BODY : write a crate-level patch into the fixture under test ($TMP/m) and commit it
cpatch() {
  mkdir -p "$TMP/m/repo/$CP"
  printf 'From: selftest\n\nUpstream: none yet\nLicense: MIT\n---\n%s\n' "$2" > "$TMP/m/repo/$CP/$1"; commit "$TMP/m"
}
# the vendored tree as it stands once CP_BUILD is applied
apply_build() { printf 'fn main() {\n    println!("cargo:rerun-if-env-changed=CC");\n    println!("cargo:rerun-if-changed=quickjs/quickjs.c");\n}\n' > "$TMP/m/repo/$V/build.rs"; commit "$TMP/m"; }

fresh; cpatch "$CPN" "$CP_BUILD"; apply_build
run "$TMP/m" --check
if [ "$RC" -eq 0 ]; then ok "a crate patch editing build.rs, with the tree carrying the edit, passes --check"; else bad "a crate patch editing build.rs, with the tree carrying the edit, passes --check" "rc=$RC stderr=[$ERR]"; fi
fresh; cpatch "$CPN" "$CP_BUILD"
refused "a crate patch the tree does not carry fails --check naming build.rs" 1 'build\.rs'
run "$TMP/m" --write
if [ "$RC" -eq 0 ]; then ok "--write applies a crate patch (exit 0)"; else bad "--write applies a crate patch (exit 0)" "rc=$RC stderr=[$ERR]"; fi
if grep -q 'rerun-if-changed=quickjs/quickjs.c' "$TMP/m/repo/$V/build.rs" 2>/dev/null; then ok "--write leaves the crate patch's edit in build.rs"; else bad "--write leaves the crate patch's edit in build.rs" "$(cat "$TMP/m/repo/$V/build.rs")"; fi
( cd "$TMP/m/repo" && git add -A )
run "$TMP/m" --check
if [ "$RC" -eq 0 ]; then ok "--check passes after --write of a crate patch"; else bad "--check passes after --write of a crate patch" "rc=$RC stderr=[$ERR]"; fi

fresh; cpatch "$CPN" "$(printf 'diff --git a/quickjs/quickjs.c b/quickjs/quickjs.c\n--- a/quickjs/quickjs.c\n+++ b/quickjs/quickjs.c\n@@ -1,3 +1,3 @@\n line one\n-line two patched\n+line two crate\n line three')"
refused "a crate patch editing quickjs/quickjs.c (the C series' file) is refused" 1 'crate[ -]patch.*quickjs/quickjs\.c'
fresh; cpatch "$CPN" "$(printf 'diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1,3 +1,3 @@\n [package]\n name = "rquickjs-sys"\n-version = "0.0.1"\n+version = "0.0.2"')"
refused "a crate patch editing Cargo.toml is refused" 1 'crate[ -]patch.*Cargo\.toml'
fresh; cpatch "$CPN" "$(printf 'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn f() {}\n+pub fn f() { drop(1) }')"
refused "a crate patch editing src/lib.rs is refused" 1 'crate[ -]patch.*src/lib\.rs'
fresh; cpatch "$CPN" "$(printf 'diff --git a/build.rs b/build.rs\nold mode 100644\nnew mode 100755')"
refused "a crate patch with a mode change is refused" 1 'crate[ -]patch.*mode change'
fresh; cpatch "$CPN" "$(printf 'diff --git a/build.rs b/build.rs\nindex 7898192..6178079 100644\nGIT binary patch\nliteral 2\nJcmYdHdH?\n\nliteral 2\nJcmYdHdH?\n')"
refused "a crate patch with a binary hunk is refused" 1 'crate[ -]patch.*binary hunk'
fresh; cpatch "$CPN" "$(printf -- '--- /dev/null\n+++ b/extra.rs\n@@ -0,0 +1 @@\n+fn x() {}')"
refused "a crate patch that adds a file is refused" 1 'crate[ -]patch.*adds or removes a file'
fresh; cpatch "$CPN" "$(printf 'diff --git a/build.rs b/moved.rs\nsimilarity index 100%%\nrename from build.rs\nrename to moved.rs')"
refused "a crate patch that renames a file is refused" 1 'crate[ -]patch.*adds or removes a file'
fresh; cpatch "$CPN" "$(printf 'diff --git a/build.rs b/copied.rs\nsimilarity index 100%%\ncopy from build.rs\ncopy to copied.rs')"
refused "a crate patch that copies a file is refused" 1 'crate[ -]patch.*adds or removes a file'
# three levels up from the crate root inside the script's work dir is its TMPDIR ($TMP/t), which outlives the run
fresh; rm -f "$TMP/t/outside.txt"; cpatch "$CPN" "$(printf -- '--- /dev/null\n+++ b/../../../outside.txt\n@@ -0,0 +1 @@\n+x')"
refused "a crate patch with a ../ path is refused as an invalid path, naming the patch" 1 'crate[ -]patch 0001-rerun.*invalid path'
if [ ! -e "$TMP/t/outside.txt" ]; then ok "a crate patch with a ../ path writes nothing outside the crate root"; else bad "a crate patch with a ../ path writes nothing outside the crate root" "$TMP/t/outside.txt exists"; fi
fresh; cpatch "$CPN" "$(printf 'diff --git a/build.rs b/build.rs\n--- a/build.rs\n+++ /dev/null\n@@ -1,3 +0,0 @@\n-fn main() {\n-    println!("cargo:rerun-if-env-changed=CC");\n-}')"
refused "a crate patch that deletes build.rs is refused" 1 'crate[ -]patch.*adds or removes a file'
fresh; cpatch "$CPN" "$(printf 'diff --git a/build.rs b/build.rs\n--- a/build.rs\n+++ b/build.rs\n@@ -1,3 +1,4 @@\n fn main() {\n-    println!("cargo:rerun-if-env-changed=LD");\n+    println!("cargo:rerun-if-changed=quickjs/quickjs.c");\n }')"
refused "a crate patch that does not apply fails closed, naming it" 1 '0001-rerun'
# wcell NAME BODY PATTERN : with a crate patch that must be refused, --write on a dirtied tree exits 1, says PATTERN
# and leaves the whole vendored tree byte for byte as it was (a write of the pristine tree would change it)
wcell() {
  fresh; cpatch "$CPN" "$2"
  echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"; echo x > "$TMP/m/repo/$V/stray.c"
  before="$(cd "$TMP/m/repo/$V" && find . -type f | sort | xargs cksum)"; run "$TMP/m" --write
  if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep -Eq "$3" && [ "$(cd "$TMP/m/repo/$V" && find . -type f | sort | xargs cksum)" = "$before" ]; then ok "$1"
  else bad "$1" "rc=$RC stderr=[$ERR]"; fi
}
wcell "--write with a crate patch that does not apply exits 1, names it and leaves the tree untouched" \
  "$(printf 'diff --git a/build.rs b/build.rs\n--- a/build.rs\n+++ b/build.rs\n@@ -1,3 +1,3 @@\n fn main() {\n-    println!("cargo:rerun-if-env-changed=LD");\n+    println!("cargo:rerun-if-changed=quickjs/quickjs.c");\n }')" '0001-rerun'
wcell "--write with a crate patch editing Cargo.toml exits 1, names it and leaves the tree untouched" \
  "$(printf 'diff --git a/Cargo.toml b/Cargo.toml\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1,3 +1,3 @@\n [package]\n name = "rquickjs-sys"\n-version = "0.0.1"\n+version = "0.0.2"')" 'crate[ -]patch.*Cargo\.toml'

# an empty or absent crate-patches/ stays valid (a directory git cannot track empty holds a placeholder)
fresh; mkdir -p "$TMP/m/repo/$CP"; : > "$TMP/m/repo/$CP/.gitkeep"; commit "$TMP/m"
run "$TMP/m" --check
if [ "$RC" -eq 0 ]; then ok "an empty crate-patches/ passes --check"; else bad "an empty crate-patches/ passes --check" "rc=$RC stderr=[$ERR]"; fi
run "$TMP/m" --write
if [ "$RC" -eq 0 ]; then ok "an empty crate-patches/ passes --write"; else bad "an empty crate-patches/ passes --write" "rc=$RC stderr=[$ERR]"; fi
fresh
run "$TMP/m" --check
if [ "$RC" -eq 0 ] && [ ! -e "$TMP/m/repo/$CP" ]; then ok "an absent crate-patches/ passes --check"; else bad "an absent crate-patches/ passes --check" "rc=$RC stderr=[$ERR]"; fi

# ---- --write is the one sanctioned way to change the tree ------------------------------------------------
fresh; echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"; echo x > "$TMP/m/repo/$V/stray.c"; ( cd "$TMP/m/repo" && git rm -q "$V/src/lib.rs" )
run "$TMP/m" --write
if [ "$RC" -eq 0 ]; then ok "--write on a broken tree exits 0"; else bad "--write on a broken tree exits 0" "rc=$RC stderr=[$ERR]"; fi
( cd "$TMP/m/repo" && git add -A )
run "$TMP/m" --check
if [ "$RC" -eq 0 ]; then ok "--check passes after --write"; else bad "--check passes after --write" "rc=$RC stderr=[$ERR]"; fi
if cmp -s "$TMP/m/repo/$V/quickjs/quickjs.c" "$GOOD/repo/$V/quickjs/quickjs.c" && [ -f "$TMP/m/repo/$V/src/lib.rs" ] && [ ! -e "$TMP/m/repo/$V/stray.c" ]; then ok "--write restores edits and missing files and removes strays"; else bad "--write restores the tree"; fi
fresh
run "$TMP/m" --write
if [ "$RC" -eq 0 ] && [ -z "$(dirty "$TMP/m")" ]; then ok "--write on a good tree changes nothing"; else bad "--write on a good tree changes nothing" "rc=$RC $(dirty "$TMP/m")"; fi
fresh; edit "$TMP/m/repo/quickjs/SOURCE" 's/^SHA256=.*/SHA256=0000000000000000000000000000000000000000000000000000000000000000/'; commit "$TMP/m"; echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"
before="$(dirty "$TMP/m")"; run "$TMP/m" --write
if [ "$RC" -eq 2 ] && [ "$(dirty "$TMP/m")" = "$before" ]; then ok "--write with a wrong pin exits 2 and leaves the tree untouched"; else bad "--write with a wrong pin leaves the tree untouched" "rc=$RC"; fi
fresh; edit "$TMP/m/repo/quickjs/patches/0001-one-line.patch" 's/^ line one/ line uno/'; commit "$TMP/m"; echo '/* x */' >> "$TMP/m/repo/$V/quickjs/quickjs.c"
before="$(cksum < "$TMP/m/repo/$V/quickjs/quickjs.c")"; run "$TMP/m" --write
if [ "$RC" -eq 1 ] && [ "$(cksum < "$TMP/m/repo/$V/quickjs/quickjs.c")" = "$before" ]; then ok "--write with a patch that does not apply exits 1 and leaves the tree untouched"; else bad "--write with a failing patch leaves the tree untouched" "rc=$RC"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
