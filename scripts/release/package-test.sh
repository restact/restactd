#!/usr/bin/env bash
# T6 tests for scripts/release/package.sh (red until it exists). Fake inputs only: stub binaries and
# runner/fixture files in a scratch dir, never a cargo build. Contract the implementer must meet:
#   scripts/release/package.sh --product P --version vX.Y.Z [--target T] --out DIR [--bin FILE]
#       [--runners DIR] [--fixtures DIR] --docs DIR --notices DIR [--mtime EPOCH]
#   P: restactd | restactd-full | restact | restact-conformance | restactd-runners
#   asset: DIR/<P>-<version>-<T>.tar.gz  (restactd-runners: DIR/restactd-runners-<version>.tar.gz, no target)
#   top dir = asset name minus .tar.gz; bin/<binary> (0755); data 0644; entries sorted; owner 0/0 (numeric);
#   every mtime = --mtime; gzip header carries no name/time; byte-identical under any umask / input modes.
#   --runners DIR holds js_runner.wasm py_runner.wasm SHA256SUMS -> share/restactd/runners/ (server flavours + runners tarball)
#   --fixtures DIR holds demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js -> share/restact-conformance/fixtures/
#   --runners DIR also holds wasm-runner/{wasm-runner.json,wasm_compiler.wasm,wasm_runner.wasm,SHA256SUMS}; the runners tarball
#       carries those four under share/restactd/runners/wasm-runner/ and the server flavours do not. Its SHA256SUMS must be exactly
#       three bare-name lines in that order that match the files, else the run fails closed with nothing left in --out.
#   --docs DIR holds README.md CHANGELOG.md LICENSE [LICENSE*] -> top dir (all three required for the binary products; the runners
#       tarball takes only LICENSE; any further LICENSE* is copied)
#   --notices DIR holds the generated third-party notices (release/notices): restactd-<T>.txt, restactd-full-<T>.txt,
#       restact-<T>.txt, restact-conformance-<T>.txt, restactd-runners.txt. The product's file is packed byte-equal as
#       THIRD-PARTY-LICENSES.txt (0644) at the top level beside LICENSE; the flag is required, and a missing or empty
#       per-product file fails closed with nothing left in --out.
#   --docs DIR also holds sdk/js/restact.d.ts, sdk/js/restact-web.d.ts, sdk/python/restact.pyi and sdk/python/__builtins__.pyi (the
#       repository root in a release): restactd and restactd-full carry them at
#       share/restactd/types/{js/restact.d.ts,js/restact-web.d.ts,python/restact.pyi,python/__builtins__.pyi},
#       restact at share/restact/types/... (same tails), all 0644 and byte-equal; restact-conformance and restactd-runners carry none.
#       A missing or empty stub fails a product that ships them, naming the file, with nothing left in --out.
#   Must run on macOS: do not rely on GNU tar flags or sha256sum (pack e.g. with python3 tarfile); this test inspects CONTENTS only.
#   Missing input => non-zero exit and nothing (no partial/temp file) left in --out.
set -euo pipefail
# Entry order is bytewise (C); pin the collation so `sort -c` below judges it the same on every machine.
export LC_ALL=C
here="$(cd "$(dirname "$0")" && pwd)"
PKG="$here/package.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/package-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0
sha() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }
chk() { local l="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$l"; else bad "$l"; fi; }

if [ ! -f "$PKG" ]; then bad "scripts/release/package.sh exists"; echo "FAIL: package.sh missing"; exit 1; fi

V=v0.1.0; T=x86_64-unknown-linux-gnu; MT=1700000000
in="$tmp/in"; mkdir -p "$in/runners" "$in/fix" "$in/docs"
printf '#!/bin/sh\necho restactd\n' >"$in/restactd";   printf 'full\n' >"$in/restactd-full"
printf 'cli\n' >"$in/restact"; printf 'conf\n' >"$in/restact-conformance"
printf 'js\n' >"$in/runners/js_runner.wasm"; printf 'py\n' >"$in/runners/py_runner.wasm"; printf 'sums\n' >"$in/runners/SHA256SUMS"
for f in demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js; do printf '%s\n' "$f" >"$in/fix/$f"; done
mkdir -p "$in/docs/sdk/js" "$in/docs/sdk/python"
printf 'declare const obj: unknown;\n' >"$in/docs/sdk/js/restact.d.ts"; printf 'declare function atob(s: string): string;\n' >"$in/docs/sdk/js/restact-web.d.ts"; printf 'obj: object\n' >"$in/docs/sdk/python/restact.pyi"; printf 'from restact import obj\n' >"$in/docs/sdk/python/__builtins__.pyi"
printf 'readme\n' >"$in/docs/README.md"; printf 'log\n' >"$in/docs/CHANGELOG.md"; printf 'lic\n' >"$in/docs/LICENSE"
# The WebAssembly runner pair: sums written from inside the directory, bare names, C-locale byte order.
mkwasm() { # DIR: a valid wasm-runner directory
  mkdir -p "$1"; printf '{"wasmtime":"0"}\n' >"$1/wasm-runner.json"; printf 'compiler\n' >"$1/wasm_compiler.wasm"; printf 'runner\n' >"$1/wasm_runner.wasm"
  ( cd "$1" && sha wasm-runner.json wasm_compiler.wasm wasm_runner.wasm >SHA256SUMS )
}
mkwasm "$in/runners/wasm-runner"
# Stub notices: a distinct body per product so a swapped file is caught.
mkdir -p "$in/notices"
for n in "restactd-$T" "restactd-full-$T" "restact-$T" "restact-conformance-$T" restactd-runners; do
  printf 'THIRD-PARTY NOTICES STUB for %s\nmit text\n' "$n" >"$in/notices/$n.txt"
done
chmod 0600 "$in/notices/"*.txt
nfile() { case "$1" in restactd-runners) echo "$in/notices/restactd-runners.txt" ;; *) echo "$in/notices/$1-$T.txt" ;; esac; }
chmod 0700 "$in/restactd" "$in/restactd-full" "$in/restact" "$in/restact-conformance"; chmod 0600 "$in/runners/"*.wasm "$in/runners/SHA256SUMS" "$in/fix/"* "$in/docs/"*.md "$in/docs/LICENSE" "$in/docs/sdk/js/"* "$in/docs/sdk/python/"* "$in/runners/wasm-runner/"*

run() { # product out [umask] [extra args...]
  local p="$1" o="$2" um="${3:-022}"; shift 3 || shift 2
  local args=(--product "$p" --version "$V" --out "$o" --docs "$in/docs" --mtime "$MT" --notices "$in/notices")
  case "$p" in
    restactd-runners) args+=(--runners "$in/runners") ;;
    restactd|restactd-full) args+=(--target "$T" --bin "$in/$p" --runners "$in/runners") ;;
    restact-conformance) args+=(--target "$T" --bin "$in/restact-conformance" --fixtures "$in/fix") ;;
    *) args+=(--target "$T" --bin "$in/$p") ;;
  esac
  mkdir -p "$o"; ( umask "$um"; bash "$PKG" "${args[@]}" "$@" )
}
# listing: "name mode uid gid uname gname mtime type" per entry, in archive order
lst() { python3 -I - "$1" <<'PY'
import sys, tarfile
for m in tarfile.open(sys.argv[1]):
    print(m.name, oct(m.mode & 0o7777), m.uid, m.gid, m.uname, m.gname, m.mtime, "d" if m.isdir() else "f")
PY
}

for p in restactd restactd-full restact restact-conformance restactd-runners; do
  o="$tmp/o-$p"
  if run "$p" "$o" 022 >"$tmp/$p.log" 2>&1; then ok "package.sh builds $p"; else bad "package.sh builds $p: $(tail -3 "$tmp/$p.log")"; continue; fi
  if [ "$p" = restactd-runners ]; then name="$p-$V"; else name="$p-$V-$T"; fi
  tb="$o/$name.tar.gz"
  chk "$p tarball is named $name.tar.gz" test -f "$tb"
  [ -f "$tb" ] || continue
  chk "$p: only that tarball is left in --out" test "$(ls "$o" | wc -l)" = 1
  if python3 -I - "$tb" <<'PY'
import sys
h = open(sys.argv[1], "rb").read(10)
sys.exit(0 if h[:2] == b"\x1f\x8b" and (h[3] & 8) == 0 and h[4:8] == bytes(4) else 1)
PY
  then ok "$p: gzip header has no FNAME and mtime 0"; else bad "$p: gzip header carries a name or a time"; fi
  L="$(lst "$tb")"
  # grep -q reads from a here-string, never a pipe: under pipefail an early-exiting grep would SIGPIPE the producer.
  NAMES="$(printf '%s\n' "$L" | cut -d' ' -f1)"
  tops="$(printf '%s\n' "$L" | cut -d' ' -f1 | cut -d/ -f1 | sort -u)"
  [ "$tops" = "$name" ] && ok "$p: a single top dir $name" || bad "$p: top dir is '$tops'"
  printf '%s\n' "$L" | cut -d' ' -f1 | sort -c 2>/dev/null && ok "$p: entries are sorted" || bad "$p: entries not sorted"
  bad_own="$(printf '%s\n' "$L" | awk -v mt="$MT" '$3!=0||$4!=0||$5!=""&&$5!="root"||$7!=mt{print $1}')"
  [ -z "$bad_own" ] && ok "$p: owner 0/0 and fixed mtime on all entries" || bad "$p: owner/mtime wrong for: $bad_own"
  bad_mode="$(printf '%s\n' "$L" | awk '$8=="d"&&$2!="0o755"{print $1} $8=="f"&&$1~/\/bin\//&&$2!="0o755"{print $1} $8=="f"&&$1!~/\/bin\//&&$2!="0o644"{print $1}')"
  [ -z "$bad_mode" ] && ok "$p: modes 0755 bin/dirs, 0644 data" || bad "$p: modes wrong for: $bad_mode"
  has() { grep -qx "$name/$1" <<<"$NAMES"; }
  case "$p" in
    restactd|restactd-full)
      has bin/restactd && ok "$p: bin/restactd" || bad "$p: bin/restactd missing"
      for r in js_runner.wasm py_runner.wasm SHA256SUMS; do has "share/restactd/runners/$r" && ok "$p: runners/$r" || bad "$p: runners/$r missing"; done ;;
    restact)
      has "bin/$p" && ok "$p: bin/$p" || bad "$p: bin/$p missing"
      sh_files="$(printf '%s\n' "$L" | awk -v n="$name/share/" '$8=="f" && index($1, n)==1 {print substr($1, length(n) + 1)}' | tr '\n' ' ')"
      [ "$sh_files" = "restact/types/js/restact-web.d.ts restact/types/js/restact.d.ts restact/types/python/__builtins__.pyi restact/types/python/restact.pyi " ] && ok "$p: the only files under share/ are the four stubs under share/restact/types/" || bad "$p: files under share/ are not exactly the four stubs: $sh_files" ;;
    restact-conformance)
      has bin/restact-conformance && ok "$p: bin/restact-conformance" || bad "$p: binary missing"
      for f in demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js; do has "share/restact-conformance/fixtures/$f" && ok "$p: fixtures/$f" || bad "$p: fixtures/$f missing"; done
      nfx="$(grep -c '^[^ ]*/share/restact-conformance/fixtures/[^/]*$' <<<"$NAMES" || true)"
      [ "$nfx" = 9 ] && ok "$p: exactly nine fixtures" || bad "$p: $nfx fixtures, want nine" ;;
    restactd-runners)
      grep -q '/bin/' <<<"$NAMES" && bad "$p: has bin/" || ok "$p: no bin/"
      has share/restactd/runners/js_runner.wasm && ok "$p: runners/js_runner.wasm" || bad "$p: runner missing"
      for r in wasm-runner.json wasm_compiler.wasm wasm_runner.wasm SHA256SUMS; do has "share/restactd/runners/wasm-runner/$r" && ok "$p: runners/wasm-runner/$r" || bad "$p: runners/wasm-runner/$r missing"; done
      n_wr="$(printf '%s\n' "$L" | cut -d' ' -f1 | grep -c "^$name/share/restactd/runners/wasm-runner/[^/]" || true)"
      [ "$n_wr" = 4 ] && ok "$p: exactly four files under wasm-runner/" || bad "$p: $n_wr files under wasm-runner/, want 4" ;;
  esac
  case "$p" in restactd|restactd-full|restact|restact-conformance)
    if grep -qE 'wasm[-_]' <<<"$NAMES"; then bad "$p: carries wasm-runner files"; else ok "$p: no wasm-runner files"; fi ;;
  esac
  # Every product carries LICENSE; the runners tarball carries no README or CHANGELOG.
  if [ "$p" != restactd-runners ]; then
    for d in README.md CHANGELOG.md; do has "$d" && ok "$p: $d" || bad "$p: $d missing"; done
  fi
  has LICENSE && ok "$p: LICENSE" || bad "$p: LICENSE missing"
  # Third-party notices: the product's own generated file, byte for byte, 0644, beside LICENSE.
  has THIRD-PARTY-LICENSES.txt && ok "$p: THIRD-PARTY-LICENSES.txt at the top level" || bad "$p: THIRD-PARTY-LICENSES.txt missing"
  mkdir -p "$tmp/xn-$p"; tar -xzf "$tb" -C "$tmp/xn-$p" 2>/dev/null || true
  chk "$p: THIRD-PARTY-LICENSES.txt is the product's notices file, byte for byte" cmp "$(nfile "$p")" "$tmp/xn-$p/$name/THIRD-PARTY-LICENSES.txt"
  printf '%s\n' "$L" | awk -v n="$name/THIRD-PARTY-LICENSES.txt" '$1==n && $2=="0o644"{f=1} END{exit !f}' && ok "$p: THIRD-PARTY-LICENSES.txt is mode 0644" || bad "$p: THIRD-PARTY-LICENSES.txt is not mode 0644"
  # Editor stubs: the server flavours and the client carry them under their own share dir; the others none.
  case "$p" in restactd|restactd-full) sd=share/restactd/types ;; restact) sd=share/restact/types ;; *) sd="" ;; esac
  if [ -n "$sd" ]; then
    for sf in js/restact.d.ts js/restact-web.d.ts python/restact.pyi python/__builtins__.pyi; do
      has "$sd/$sf" && ok "$p: $sd/$sf" || bad "$p: $sd/$sf missing"
      chk "$p: $sd/$sf is the --docs sdk file, byte for byte" cmp "$in/docs/sdk/${sf%%/*}/${sf#*/}" "$tmp/xn-$p/$name/$sd/$sf"
      printf '%s\n' "$L" | awk -v n="$name/$sd/$sf" '$1==n && $2=="0o644"{f=1} END{exit !f}' && ok "$p: $sd/$sf is mode 0644" || bad "$p: $sd/$sf is not mode 0644 (or missing)"
    done
    nst="$(grep -c "/$sd/" <<<"$NAMES" || true)"
    [ "$nst" = 6 ] && ok "$p: four stubs in two directories under $sd" || bad "$p: $nst entries under $sd, want 6 (js/, python/ and four files)"
  else
    grep -qE '/types/|restact\.d\.ts|\.pyi' <<<"$NAMES" && bad "$p: carries editor stubs" || ok "$p: carries no editor stubs"
  fi
done

# a notices file belongs to ITS product: the slim and full flavours and each target differ
if [ -f "$tmp/xn-restactd/restactd-$V-$T/THIRD-PARTY-LICENSES.txt" ] && [ -f "$tmp/xn-restactd-full/restactd-full-$V-$T/THIRD-PARTY-LICENSES.txt" ]; then
  if cmp -s "$tmp/xn-restactd/restactd-$V-$T/THIRD-PARTY-LICENSES.txt" "$tmp/xn-restactd-full/restactd-full-$V-$T/THIRD-PARTY-LICENSES.txt"; then bad "restactd and restactd-full carry the same notices (each must carry its own)"; else ok "restactd and restactd-full carry different notices files"; fi
else bad "restactd and restactd-full carry different notices files (no archive carries one yet)"; fi

# runner bytes are carried verbatim and identical across the two flavours
if [ -f "$tmp/o-restactd/restactd-$V-$T.tar.gz" ] && [ -f "$tmp/o-restactd-full/restactd-full-$V-$T.tar.gz" ]; then
  x="$tmp/x"; mkdir -p "$x/a" "$x/b"
  tar -xzf "$tmp/o-restactd/restactd-$V-$T.tar.gz" -C "$x/a"; tar -xzf "$tmp/o-restactd-full/restactd-full-$V-$T.tar.gz" -C "$x/b"
  chk "restactd: bin/restactd bytes are the --bin input" cmp "$in/restactd" "$x/a/restactd-$V-$T/bin/restactd"
  chk "both flavours carry identical runner bytes" cmp "$x/a/restactd-$V-$T/share/restactd/runners/js_runner.wasm" "$x/b/restactd-full-$V-$T/share/restactd/runners/js_runner.wasm"
fi

# determinism: umask 022 vs 077 with differently-moded inputs => same sha256
rm -rf "$tmp/d1" "$tmp/d2"
run restactd "$tmp/d1" 022 >/dev/null 2>&1 || true
run restactd "$tmp/d2" 077 >/dev/null 2>&1 || true
a="$(sha "$tmp/d1/"*.tar.gz 2>/dev/null | cut -d' ' -f1 || true)"; b="$(sha "$tmp/d2/"*.tar.gz 2>/dev/null | cut -d' ' -f1 || true)"
[ -n "$a" ] && [ "$a" = "$b" ] && ok "tarball sha256 identical under umask 022 and 077" || bad "tarball sha256 differs/absent across umasks ($a vs $b)"

# the runners tarball is deterministic too, and carries the wasm bytes verbatim
rm -rf "$tmp/r1" "$tmp/r2"
run restactd-runners "$tmp/r1" 022 >/dev/null 2>&1 || true
run restactd-runners "$tmp/r2" 077 >/dev/null 2>&1 || true
a="$(sha "$tmp/r1/"*.tar.gz 2>/dev/null | cut -d' ' -f1 || true)"; b="$(sha "$tmp/r2/"*.tar.gz 2>/dev/null | cut -d' ' -f1 || true)"
[ -n "$a" ] && [ "$a" = "$b" ] && ok "runners tarball sha256 identical under umask 022 and 077" || bad "runners tarball sha256 differs/absent across umasks ($a vs $b)"
if [ -f "$tmp/o-restactd-runners/restactd-runners-$V.tar.gz" ]; then
  mkdir -p "$tmp/xr"; tar -xzf "$tmp/o-restactd-runners/restactd-runners-$V.tar.gz" -C "$tmp/xr"
  for f in wasm-runner.json wasm_compiler.wasm wasm_runner.wasm SHA256SUMS; do
    chk "runners tarball: wasm-runner/$f is the input, byte for byte" cmp "$in/runners/wasm-runner/$f" "$tmp/xr/restactd-runners-$V/share/restactd/runners/wasm-runner/$f"
  done
fi

# fail closed on a wasm-runner SHA256SUMS that is not exactly the three bare, ordered, matching lines
wr_closed() { # label mutator-function: build a bad wasm-runner dir, package it, expect refusal and an empty --out
  local l="$1" fn="$2" d="$in/runners/wasm-runner" save="$tmp/wr-save" o="$tmp/wrc"
  rm -rf "$save"; cp -R "$d" "$save"
  "$fn" "$d"
  rm -rf "$o"
  if run restactd-runners "$o" 022 >"$tmp/wrc.log" 2>&1; then bad "$l must exit non-zero"
  else grep -qiE 'wasm-runner|SHA256SUMS' "$tmp/wrc.log" && ok "$l: refused, naming the wasm-runner sums" || bad "$l: refused without naming wasm-runner or SHA256SUMS: $(tail -2 "$tmp/wrc.log")"; fi
  [ -z "$(ls -A "$o" 2>/dev/null)" ] && ok "$l: nothing left in --out" || bad "$l: left output behind"
  rm -rf "$d"; cp -R "$save" "$d"
}
# shellcheck disable=SC2329  # called through wr_closed
m_content() { printf 'tampered\n' >"$1/wasm_runner.wasm"; }
m_path_dotslash() { ( cd "$1" && sha ./wasm-runner.json ./wasm_compiler.wasm ./wasm_runner.wasm >SHA256SUMS ); }
m_path_dir() { ( cd "$1/.." && sha wasm-runner/wasm-runner.json wasm-runner/wasm_compiler.wasm wasm-runner/wasm_runner.wasm >"$1/SHA256SUMS" ); }
m_no_json() { ( cd "$1" && sha wasm_compiler.wasm wasm_runner.wasm >SHA256SUMS ); }
m_no_runner() { ( cd "$1" && sha wasm-runner.json wasm_compiler.wasm >SHA256SUMS ); }
m_order() { ( cd "$1" && sha wasm_compiler.wasm wasm_runner.wasm wasm-runner.json >SHA256SUMS ); }
m_order2() { ( cd "$1" && sha wasm-runner.json wasm_runner.wasm wasm_compiler.wasm >SHA256SUMS ); }
m_fourth() { printf 'x\n' >"$1/extra.wasm"; ( cd "$1" && sha wasm-runner.json wasm_compiler.wasm wasm_runner.wasm extra.wasm >SHA256SUMS ); }
m_self() { ( cd "$1" && sha wasm-runner.json wasm_compiler.wasm wasm_runner.wasm SHA256SUMS >SHA256SUMS.new 2>/dev/null; mv SHA256SUMS.new SHA256SUMS ); }
m_renamed() { mv "$1/wasm_runner.wasm" "$1/runtime.wasm"; ( cd "$1" && sha wasm-runner.json wasm_compiler.wasm runtime.wasm >SHA256SUMS ); }
m_missing_file() { rm -f "$1/wasm_compiler.wasm"; }
m_no_dir() { rm -rf "$1"; }
m_empty_sums() { : >"$1/SHA256SUMS"; }
wr_closed "a wasm file changed after the sums were written" m_content
wr_closed "sums with a ./ in each name" m_path_dotslash
wr_closed "sums with a directory in each name" m_path_dir
wr_closed "sums without the wasm-runner.json line" m_no_json
wr_closed "sums without the wasm_runner.wasm line" m_no_runner
wr_closed "sums with wasm-runner.json last" m_order
wr_closed "sums with the two wasm files swapped" m_order2
wr_closed "sums with a fourth file" m_fourth
wr_closed "sums that list SHA256SUMS itself" m_self
wr_closed "a renamed runtime component" m_renamed
wr_closed "a missing compiler component" m_missing_file
wr_closed "no wasm-runner directory at all" m_no_dir
wr_closed "an empty wasm-runner SHA256SUMS" m_empty_sums
# a stray file beside the four is never packed
printf 'stray\n' >"$in/runners/wasm-runner/notes.txt"
o="$tmp/stray"; rm -rf "$o"
if run restactd-runners "$o" 022 >/dev/null 2>&1; then
  stray_list="$(tar -tzf "$o"/*.tar.gz)"
  grep -q 'notes.txt' <<<"$stray_list" && bad "a stray file beside the wasm-runner four was packed" || ok "a stray file beside the wasm-runner four is not packed"
else ok "a stray file beside the wasm-runner four is refused"; fi
rm -f "$in/runners/wasm-runner/notes.txt"

# fail closed: each missing input => non-zero, nothing left behind
for miss in "runners/py_runner.wasm" "restactd" "docs/README.md"; do
  save="$tmp/save"; mv "$in/$miss" "$save"
  o="$tmp/fc"; rm -rf "$o"
  if run restactd "$o" 022 >/dev/null 2>&1; then bad "missing $miss must exit non-zero"; else ok "missing $miss exits non-zero"; fi
  [ -z "$(ls -A "$o" 2>/dev/null)" ] && ok "missing $miss leaves nothing in --out" || bad "partial output after missing $miss: $(ls -A "$o")"
  mv "$save" "$in/$miss"
done
for fx in netizen.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm; do
  o="$tmp/fc2"; mv "$in/fix/$fx" "$save"; rm -rf "$o"
  if run restact-conformance "$o" 022 >/dev/null 2>&1; then bad "missing fixture $fx must exit non-zero"; else ok "missing fixture $fx exits non-zero"; fi
  [ -z "$(ls -A "$o" 2>/dev/null)" ] && ok "missing fixture $fx leaves nothing" || bad "partial output after missing fixture $fx"
  mv "$save" "$in/fix/$fx"
done

# a flag a product needs must not silently fall back to the cwd
nf() { # label product extra-args...: package with one required flag left out
  local l="$1" p="$2"; shift 2; local o="$tmp/nf"; rm -rf "$o"; mkdir -p "$o"
  if ( cd "$in/docs" && bash "$PKG" --product "$p" --version "$V" --out "$o" --mtime "$MT" "$@" ) >"$tmp/nf.log" 2>&1; then bad "$l must exit non-zero"
  else grep -q 'is required' "$tmp/nf.log" && ok "$l: refused with a clear message" || bad "$l: refused without the 'is required' message: $(tail -2 "$tmp/nf.log")"; fi
  [ -z "$(ls -A "$o")" ] || bad "$l left output behind"
}
nf "restactd without --runners" restactd --target "$T" --bin "$in/restactd" --docs "$in/docs"
nf "restactd with an empty --runners" restactd --target "$T" --bin "$in/restactd" --docs "$in/docs" --runners ""
nf "restactd-runners without --runners" restactd-runners
nf "restact-conformance without --fixtures" restact-conformance --target "$T" --bin "$in/restact-conformance" --docs "$in/docs"
nf "restact without --docs" restact --target "$T" --bin "$in/restact"

# notices: the flag and each per-product file are required; refusal is clear and leaves nothing behind
nn() { # label product notices-dir-or-"" extra-args...
  local l="$1" p="$2" nd="$3"; shift 3; local o="$tmp/nn"; rm -rf "$o"; mkdir -p "$o"
  local a=(--product "$p" --version "$V" --out "$o" --mtime "$MT" --docs "$in/docs" "$@")
  [ -z "$nd" ] || a+=(--notices "$nd")
  if bash "$PKG" "${a[@]}" >"$tmp/nn.log" 2>&1; then bad "$l must exit non-zero"
  else grep -qiE "${NN_RE:-notices|THIRD-PARTY}" "$tmp/nn.log" && ok "$l: refused, naming the cause" || bad "$l: refused without naming the cause: $(tail -2 "$tmp/nn.log")"; fi
  [ -z "$(ls -A "$o")" ] && ok "$l: nothing left in --out" || bad "$l: left output behind"
}
nn "restactd without --notices" restactd "" --target "$T" --bin "$in/restactd" --runners "$in/runners"
nn "restact without --notices" restact "" --target "$T" --bin "$in/restact"
nn "restactd-runners without --notices" restactd-runners "" --runners "$in/runners"
for miss in "restactd:restactd-$T" "restactd-full:restactd-full-$T" "restact:restact-$T" "restact-conformance:restact-conformance-$T" "restactd-runners:restactd-runners"; do
  mp="${miss%%:*}"; mf="${miss#*:}"
  mv "$in/notices/$mf.txt" "$tmp/nsave"
  case "$mp" in
    restactd-runners) nn "$mp with its notices file missing" "$mp" "$in/notices" --runners "$in/runners" ;;
    restactd|restactd-full) nn "$mp with its notices file missing" "$mp" "$in/notices" --target "$T" --bin "$in/$mp" --runners "$in/runners" ;;
    restact-conformance) nn "$mp with its notices file missing" "$mp" "$in/notices" --target "$T" --bin "$in/$mp" --fixtures "$in/fix" ;;
    *) nn "$mp with its notices file missing" "$mp" "$in/notices" --target "$T" --bin "$in/$mp" ;;
  esac
  mv "$tmp/nsave" "$in/notices/$mf.txt"
done
: >"$tmp/nsave"; mv "$in/notices/restact-$T.txt" "$tmp/nreal"; cp "$tmp/nsave" "$in/notices/restact-$T.txt"
nn "restact with an empty notices file" restact "$in/notices" --target "$T" --bin "$in/restact"
mv "$tmp/nreal" "$in/notices/restact-$T.txt"
# LICENSE is required for every product: a docs directory with README.md and CHANGELOG.md but no LICENSE is refused.
rm -rf "$tmp/docs-nolic"; mkdir -p "$tmp/docs-nolic"; cp "$in/docs/README.md" "$in/docs/CHANGELOG.md" "$tmp/docs-nolic/"
export NN_RE='LICENSE'
nn "restactd without a LICENSE" restactd "$in/notices" --target "$T" --bin "$in/restactd" --runners "$in/runners" --docs "$tmp/docs-nolic"
nn "restactd-full without a LICENSE" restactd-full "$in/notices" --target "$T" --bin "$in/restactd-full" --runners "$in/runners" --docs "$tmp/docs-nolic"
nn "restact without a LICENSE" restact "$in/notices" --target "$T" --bin "$in/restact" --docs "$tmp/docs-nolic"
nn "restact-conformance without a LICENSE" restact-conformance "$in/notices" --target "$T" --bin "$in/restact-conformance" --fixtures "$in/fix" --docs "$tmp/docs-nolic"
nn "restactd-runners without a LICENSE" restactd-runners "$in/notices" --runners "$in/runners" --docs "$tmp/docs-nolic"
unset NN_RE
# Editor stubs: a missing or empty stub refuses a product that ships it, naming the file; the products that do not ship
# them never read them.
STUBF="sdk/js/restact.d.ts sdk/js/restact-web.d.ts sdk/python/restact.pyi sdk/python/__builtins__.pyi"
for sf in $STUBF; do
  for how in missing empty; do
    rm -rf "$tmp/docs-st"; cp -R "$in/docs" "$tmp/docs-st"
    if [ "$how" = missing ]; then rm "$tmp/docs-st/$sf"; else : >"$tmp/docs-st/$sf"; fi
    NN_RE="$(basename "$sf")"; export NN_RE
    nn "restactd with a $how $sf" restactd "$in/notices" --target "$T" --bin "$in/restactd" --runners "$in/runners" --docs "$tmp/docs-st"
    nn "restactd-full with a $how $sf" restactd-full "$in/notices" --target "$T" --bin "$in/restactd-full" --runners "$in/runners" --docs "$tmp/docs-st"
    nn "restact with a $how $sf" restact "$in/notices" --target "$T" --bin "$in/restact" --docs "$tmp/docs-st"
  done
done
unset NN_RE
rm -rf "$tmp/docs-st"; mkdir -p "$tmp/docs-st"; cp "$in/docs/README.md" "$in/docs/CHANGELOG.md" "$in/docs/LICENSE" "$tmp/docs-st/"
for p in restact-conformance restactd-runners; do
  o="$tmp/nost-$p"; rm -rf "$o"
  if run "$p" "$o" 022 --docs "$tmp/docs-st" >/dev/null 2>&1; then ok "$p does not need the editor stubs"; else bad "$p must build without the editor stubs in --docs"; fi
done
# another product's file in the directory never stands in
rm -rf "$tmp/nonly"; mkdir -p "$tmp/nonly"; cp "$in/notices/restactd-$T.txt" "$tmp/nonly/"
nn "restact given only restactd's notices" restact "$tmp/nonly" --target "$T" --bin "$in/restact"

[ "$fail" = 0 ] && echo "package-test: PASS" || { echo "package-test: FAIL"; exit 1; }
