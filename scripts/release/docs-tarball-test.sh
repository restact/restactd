#!/usr/bin/env bash
# Tests for scripts/release/docs-tarball.sh (restact#901), red until it exists. Fake dist trees only:
# no docs build, no network. Contract pinned here:
#   scripts/release/docs-tarball.sh --version vX.Y.Z[-pre] --dist DIR --out DIR [--mtime EPOCH]
#   Packs DIR (the built docs site) into OUT/restactd-docs-<version>.tar.gz under the single top
#   directory restactd-docs-<version>/, and writes OUT/restactd-docs-<version>.tar.gz.sha256 beside it
#   in `sha256sum` format (`<64 hex>  <name>` plus a newline, hex first).
#   Deterministic like package.sh: sorted entries, one mtime (--mtime, else SOURCE_DATE_EPOCH), owner
#   and group 0 with numeric ids, fixed modes, no pax time headers, a gzip header with no name or time.
#   Refuses (exit 1, `docs-tarball: <reason>` on stderr, nothing left in OUT): DIR missing or empty,
#   no index.html or non-empty 404.html at DIR's top, any symlink or other non-regular entry (FIFO) under DIR,
#   an unreadable subdirectory, a malformed version.
#   Usage errors (no args, a missing required option, an unknown option): exit 2.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
S="$HERE/docs-tarball.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/docs-tarball-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

if [ ! -x "$S" ]; then
  bad "scripts/release/docs-tarball.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

V=v0.1.0; MT=1700000000
NAME="restactd-docs-$V"
mkdist() { # mkdist DIR : a small built site
  rm -rf "$1"; mkdir -p "$1/guide/deep" "$1/_astro"
  printf '<a href="/docs/guide/">g</a>\n' > "$1/index.html"
  printf 'guide\n' > "$1/guide/index.html"
  printf 'deep\n' > "$1/guide/deep/page.html"
  printf 'js\n' > "$1/_astro/a.1234.js"
  printf 'sitemap\n' > "$1/sitemap-index.xml"
  printf 'not found\n' > "$1/404.html"
  chmod 0600 "$1/index.html" "$1/_astro/a.1234.js"; chmod 0700 "$1/guide"
}
run() { # run ARGS... -> OUT ERR RC
  OUT="$("$S" "$@" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
}
lst() { python3 -I - "$1" <<'PY'
import sys, tarfile
for m in tarfile.open(sys.argv[1]):
    print(m.name, oct(m.mode & 0o7777), m.uid, m.gid, m.uname, m.gname, m.mtime, "d" if m.isdir() else ("f" if m.isfile() else "other"), len(m.pax_headers))
PY
}
refused() { # refused DESC WORD ARGS... : exit 1, a docs-tarball: line naming WORD, nothing left in the out dir
  local desc="$1" word="$2"; shift 2
  run "$@"
  local left; left="$(ls -A "$TMP/refout" 2>/dev/null | wc -l)"
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q '^docs-tarball: ' && printf '%s' "$ERR" | grep -qiE -- "$word" && [ "$left" -eq 0 ]; then ok "$desc"
  else bad "$desc" "rc=$RC (want 1) stdout=[$OUT] stderr=[$ERR] (want /$word/) files left in out=$left"; fi
}

D="$TMP/dist"; mkdist "$D"

# ---- a good pack ----------------------------------------------------------------------------------
O="$TMP/o1"; mkdir -p "$O"
run --version "$V" --dist "$D" --out "$O" --mtime "$MT"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "a good pack exits 0 with nothing on stdout" || bad "a good pack exits 0 with nothing on stdout" "rc=$RC stdout=[$OUT] stderr=[$ERR]"
TB="$O/$NAME.tar.gz"
[ -f "$TB" ] && ok "the tarball is OUT/restactd-docs-<tag>.tar.gz" || bad "the tarball is OUT/restactd-docs-<tag>.tar.gz" "$(ls "$O")"
[ -f "$TB.sha256" ] && ok "the .sha256 sits beside it" || bad "the .sha256 sits beside it" "$(ls "$O")"
[ "$(ls "$O" | wc -l)" -eq 2 ] && ok "OUT holds exactly the tarball and its .sha256" || bad "OUT holds exactly the tarball and its .sha256" "$(ls "$O")"

if [ -f "$TB" ]; then
  L="$(lst "$TB")"
  tops="$(printf '%s\n' "$L" | cut -d' ' -f1 | cut -d/ -f1 | sort -u)"
  [ "$tops" = "$NAME" ] && ok "one top directory, restactd-docs-<tag>/" || bad "one top directory, restactd-docs-<tag>/" "tops=[$tops]"
  for f in index.html 404.html guide/index.html guide/deep/page.html _astro/a.1234.js sitemap-index.xml; do
    printf '%s\n' "$L" | cut -d' ' -f1 | grep -qx "$NAME/$f" && ok "the archive holds $NAME/$f" || bad "the archive holds $NAME/$f"
  done
  python3 -I - "$TB" "$D" "$NAME" <<'PY' && ok "file contents match the dist tree byte for byte" || bad "file contents match the dist tree byte for byte"
import sys, tarfile, os
tb, d, name = sys.argv[1:4]
t = tarfile.open(tb)
n = 0
for m in t:
    if m.isfile():
        rel = m.name[len(name) + 1:]
        if t.extractfile(m).read() != open(os.path.join(d, rel), "rb").read():
            sys.exit(1)
        n += 1
sys.exit(0 if n == 6 else 1)
PY
  printf '%s\n' "$L" | cut -d' ' -f1 | sort -c 2>/dev/null && ok "entries are sorted" || bad "entries are not sorted"
  b="$(printf '%s\n' "$L" | awk -v mt="$MT" '$3!=0||$4!=0||($5!=""&&$5!="root")||($6!=""&&$6!="root")||$7!=mt{print $1}')"
  [ -z "$b" ] && ok "owner 0/0 and every mtime = --mtime" || bad "owner 0/0 and every mtime = --mtime" "wrong: $b"
  b="$(printf '%s\n' "$L" | awk '$8=="d"&&$2!="0o755"{print $1} $8=="f"&&$2!="0o644"{print $1} $8=="other"{print $1}')"
  [ -z "$b" ] && ok "modes 0755 for directories and 0644 for files, whatever the input modes" || bad "modes 0755 dirs / 0644 files" "wrong: $b"
  b="$(printf '%s\n' "$L" | awk '$9!=0{print $1}')"
  [ -z "$b" ] && ok "no pax headers (they carry times)" || bad "no pax headers" "on: $b"
  python3 -I - "$TB" <<'PY' && ok "the gzip header carries no name and mtime 0" || bad "the gzip header carries a name or a time"
import sys
h = open(sys.argv[1], "rb").read(10)
sys.exit(0 if h[:2] == b"\x1f\x8b" and (h[3] & 8) == 0 and h[4:8] == bytes(4) else 1)
PY
fi

# ---- the .sha256 -----------------------------------------------------------------------------------
if [ -f "$TB.sha256" ]; then
  want="$(cd "$O" && sha256sum "$NAME.tar.gz")"
  [ "$(cat "$TB.sha256")" = "$want" ] && ok ".sha256 is '<hex>  <name>' (two spaces, hex first)" || bad ".sha256 is '<hex>  <name>'" "got [$(cat "$TB.sha256")]"
  [ "$(tail -c1 "$TB.sha256" | od -An -c | tr -d ' ')" = '\n' ] && [ "$(wc -l < "$TB.sha256")" -eq 1 ] && ok ".sha256 is one line ending in a newline" || bad ".sha256 is one line ending in a newline"
  (cd "$O" && sha256sum -c --strict "$NAME.tar.gz.sha256" >/dev/null 2>&1) && ok "sha256sum -c accepts the .sha256 run in the out dir" || bad "sha256sum -c accepts the .sha256 run in the out dir"
fi

# ---- determinism ------------------------------------------------------------------------------------
O2="$TMP/o2"; mkdir -p "$O2"
run --version "$V" --dist "$D" --out "$O2" --mtime "$MT"
cmp -s "$TB" "$O2/$NAME.tar.gz" && ok "two runs give byte-identical tarballs" || bad "two runs give byte-identical tarballs"
cmp -s "$TB.sha256" "$O2/$NAME.tar.gz.sha256" && ok "two runs give identical .sha256 files" || bad "two runs give identical .sha256 files"
D2="$TMP/dist2"; mkdist "$D2"
touch -d '2001-02-03 04:05:06' "$D2/index.html" "$D2/guide" "$D2/guide/deep/page.html"
touch -d '2030-01-01' "$D2/_astro/a.1234.js" "$D2/_astro"
chmod 0755 "$D2/index.html" "$D2/guide"; chmod 0640 "$D2/_astro/a.1234.js"
O3="$TMP/o3"; mkdir -p "$O3"
( umask 077; "$S" --version "$V" --dist "$D2" --out "$O3" --mtime "$MT" >/dev/null 2>&1 )
cmp -s "$TB" "$O3/$NAME.tar.gz" && ok "other file mtimes, modes and umask give the same bytes" || bad "other file mtimes, modes and umask give the same bytes"
O3b="$TMP/o3b"; mkdir -p "$O3b"
"$S" --version "$V" --dist "$D" --out "$O3b" --mtime 1700000001 >/dev/null 2>&1
if [ -f "$O3b/$NAME.tar.gz" ] && ! cmp -s "$TB" "$O3b/$NAME.tar.gz"; then ok "a different --mtime changes the bytes (the mtime is really applied)"; else bad "a different --mtime changes the bytes"; fi
O4="$TMP/o4"; mkdir -p "$O4"
SOURCE_DATE_EPOCH="$MT" "$S" --version "$V" --dist "$D" --out "$O4" >/dev/null 2>&1
cmp -s "$TB" "$O4/$NAME.tar.gz" && ok "without --mtime, SOURCE_DATE_EPOCH is the mtime" || bad "without --mtime, SOURCE_DATE_EPOCH is the mtime"

# ---- versions ---------------------------------------------------------------------------------------
for v in v0.0.0-dev v0.1.0-rc.1 v12.34.56; do
  O5="$TMP/v-$v"; mkdir -p "$O5"
  run --version "$v" --dist "$D" --out "$O5" --mtime "$MT"
  [ "$RC" -eq 0 ] && [ -f "$O5/restactd-docs-$v.tar.gz" ] && [ -f "$O5/restactd-docs-$v.tar.gz.sha256" ] && ok "version $v is accepted and names the assets" || bad "version $v is accepted and names the assets" "rc=$RC err=[$ERR] $(ls "$O5")"
  if [ -f "$O5/restactd-docs-$v.tar.gz.sha256" ]; then
    (cd "$O5" && sha256sum -c --strict "restactd-docs-$v.tar.gz.sha256" >/dev/null 2>&1) && ok "the $v .sha256 verifies" || bad "the $v .sha256 verifies"
    python3 -I - "$O5/restactd-docs-$v.tar.gz" "restactd-docs-$v" <<'PY' && ok "the $v top directory is restactd-docs-$v" || bad "the $v top directory is restactd-docs-$v"
import sys, tarfile
sys.exit(0 if {m.name.split("/")[0] for m in tarfile.open(sys.argv[1])} == {sys.argv[2]} else 1)
PY
  fi
done

# ---- refusals: exit 1, `docs-tarball: <reason>`, nothing left in OUT -----------------------------------
mkdir -p "$TMP/refout"
refused "a missing dist dir is refused" 'dist|exist|missing' --version "$V" --dist "$TMP/nope" --out "$TMP/refout" --mtime "$MT"
mkdir "$TMP/emptydist"
refused "an empty dist dir is refused" 'empty' --version "$V" --dist "$TMP/emptydist" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/noindex"; rm "$TMP/noindex/index.html"
refused "a dist without a top-level index.html is refused" 'index\.html' --version "$V" --dist "$TMP/noindex" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/nestedindex"; rm "$TMP/nestedindex/index.html"; mkdir -p "$TMP/nestedindex/x"; echo i > "$TMP/nestedindex/x/index.html"
refused "an index.html only in a subdirectory does not count" 'index\.html' --version "$V" --dist "$TMP/nestedindex" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/no404"; rm "$TMP/no404/404.html"
refused "a dist without a top-level 404.html is refused" '404\.html' --version "$V" --dist "$TMP/no404" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/empty404"; : > "$TMP/empty404/404.html"
refused "an empty 404.html is refused" '404\.html' --version "$V" --dist "$TMP/empty404" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/fifo"; mkfifo "$TMP/fifo/guide/pipe"
refused "a FIFO in the tree is refused, naming it" 'pipe|neither' --version "$V" --dist "$TMP/fifo" --out "$TMP/refout" --mtime "$MT"
if [ "$(id -u)" -ne 0 ]; then
  mkdist "$TMP/unread"; chmod 000 "$TMP/unread/guide/deep"
  refused "an unreadable subdirectory is refused, not skipped" '.' --version "$V" --dist "$TMP/unread" --out "$TMP/refout" --mtime "$MT"
  chmod 755 "$TMP/unread/guide/deep"
fi
mkdist "$TMP/symfile"; ln -s index.html "$TMP/symfile/link.html"
refused "a symlinked file is refused, naming it" 'symlink|link\.html' --version "$V" --dist "$TMP/symfile" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/symdeep"; ln -s /etc/passwd "$TMP/symdeep/guide/deep/passwd"
refused "a symlink deep in the tree is refused" 'symlink|passwd' --version "$V" --dist "$TMP/symdeep" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/symdir"; ln -s /etc "$TMP/symdir/etc"
refused "a symlinked directory is refused" 'symlink|etc' --version "$V" --dist "$TMP/symdir" --out "$TMP/refout" --mtime "$MT"
mkdist "$TMP/dangling"; ln -s nowhere "$TMP/dangling/dangling"
refused "a dangling symlink is refused" 'symlink|dangling' --version "$V" --dist "$TMP/dangling" --out "$TMP/refout" --mtime "$MT"
for v in 0.1.0 v1.2 vX.Y.Z v0.1.0-rc..1 'v0.1.0;touch${IFS}pwned' 'v0.1.0/../x' v01.2.3 "$(printf 'v0.1.0\nx')" ''; do
  refused "version [$(printf '%s' "$v" | tr '\n' '|')] is refused" 'version' --version "$v" --dist "$D" --out "$TMP/refout" --mtime "$MT"
done
[ ! -e "$TMP/pwned" ] && [ ! -e "$PWD/pwned" ] && ok "a metacharacter version executes nothing" || bad "a metacharacter version created a file"
refused "a non-numeric --mtime is refused" 'mtime' --version "$V" --dist "$D" --out "$TMP/refout" --mtime abc

# ---- usage: exit 2 ----------------------------------------------------------------------------------------
usage() { # usage DESC ARGS...
  local desc="$1"; shift
  run "$@"
  [ "$RC" -eq 2 ] && [ -z "$OUT" ] && ok "$desc" || bad "$desc" "rc=$RC (want 2) stdout=[$OUT]"
}
usage "no arguments is a usage error (exit 2)"
usage "a missing --version is a usage error (exit 2)" --dist "$D" --out "$TMP/u1" --mtime "$MT"
usage "a missing --dist is a usage error (exit 2)" --version "$V" --out "$TMP/u1" --mtime "$MT"
usage "a missing --out is a usage error (exit 2)" --version "$V" --dist "$D" --mtime "$MT"
usage "an unknown option is a usage error (exit 2)" --version "$V" --dist "$D" --out "$TMP/u1" --bogus x
usage "an option with no value is a usage error (exit 2)" --version "$V" --dist "$D" --out
[ ! -e "$TMP/u1" ] && ok "a usage error creates nothing" || bad "a usage error creates nothing"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
