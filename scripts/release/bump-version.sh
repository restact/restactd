#!/usr/bin/env bash
# Bump (or check) the lockstep release version. restact#523, docs/project/releasing.md.
#
#   bump-version.sh X.Y.Z[-pre] [--sdk A.B.C[-pre]] [--date YYYY-MM-DD]
#   bump-version.sh --check
#
# The first form rewrites the workspace version in the root Cargo.toml (the version and the
# exact `=` requirements in [workspace.dependencies]), the Cargo.lock entries of the workspace
# members, and, for a final version, renames `## [Unreleased]` in CHANGELOG.md. With --sdk it does
# the same for the SDK (sdk/rust and the restact-sdk entries of the SDK locks). The files that ship
# inside a crate and name its version (CRATE_DOC, SDK_DOCS) move with it. Everything is
# validated and built in a scratch directory first; a failed bump leaves the tree untouched.
# It never commits, tags or pushes, and it never builds: the lock entries are edited as text.
#
# The second form edits nothing and needs neither cargo nor the network.
#
# The tree is the one this script lives in (<root>/scripts/release/). Portable: bash 3.2, POSIX
# sed/awk, no `sed -i`, no `date -d`.
set -u
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SDK_LOCKS="sdk/rust/Cargo.lock examples/word-count-sdk/Cargo.lock examples/summarize-sdk/Cargo.lock examples/clock-probe-sdk/Cargo.lock examples/obj-probe-wscope-sdk/Cargo.lock examples/obj-probe-sdk/Cargo.lock examples/bytes-sdk/Cargo.lock examples/http-sdk/Cargo.lock"
# Files published inside a crate that name its version: a published crate cannot be corrected.
CRATE_DOC="cli/README.md"
SDK_DOCS="sdk/rust/README.md sdk/rust/src/lib.rs"
# Workspace crates other than members that must carry an exact `=` requirement in
# [workspace.dependencies] (a publishable lockstep crate pins them).
REQUIRED_REQS="restact-cwasm"

die() { printf 'bump-version: %s\n' "$*" >&2; exit 1; }
usage() {
  printf 'usage: bump-version.sh X.Y.Z[-pre] [--sdk A.B.C[-pre]] [--date YYYY-MM-DD]\n       bump-version.sh --check\n' >&2
  exit 2
}

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/bump-version.XXXXXX")" || die "cannot create a scratch directory"
trap 'rm -rf "$SCRATCH"' EXIT

# ---------------------------------------------------------------------------------------------
# Versions
# ---------------------------------------------------------------------------------------------
NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
VER_RE="^${NUM}\\.${NUM}\\.${NUM}(-${PREID}(\\.${PREID})*)?\$"

valid_version() { [[ "$1" =~ $VER_RE ]]; }
is_final() { case "$1" in *-*) return 1 ;; *) return 0 ;; esac; }

num_cmp() { # numbers without leading zeros: longer is larger, else text order
  if [ "${#1}" -ne "${#2}" ]; then
    [ "${#1}" -lt "${#2}" ] && CMP=-1 || CMP=1
  elif [ "$1" = "$2" ]; then CMP=0
  elif [[ "$1" < "$2" ]]; then CMP=-1
  else CMP=1; fi
}
semver_cmp() { # semver_cmp A B -> CMP in -1/0/1
  local a="$1" b="$2" ac bc ap="" bp="" i
  ac="${a%%-*}"; bc="${b%%-*}"
  [ "$a" != "$ac" ] && ap="${a#*-}"
  [ "$b" != "$bc" ] && bp="${b#*-}"
  local -a AC BC
  IFS=. read -r -a AC <<<"$ac"
  IFS=. read -r -a BC <<<"$bc"
  for i in 0 1 2; do
    num_cmp "${AC[$i]}" "${BC[$i]}"
    [ "$CMP" -ne 0 ] && return 0
  done
  if [ -z "$ap" ] && [ -z "$bp" ]; then CMP=0; return 0; fi
  if [ -z "$ap" ]; then CMP=1; return 0; fi
  if [ -z "$bp" ]; then CMP=-1; return 0; fi
  local -a A B
  IFS=. read -r -a A <<<"$ap"
  IFS=. read -r -a B <<<"$bp"
  i=0
  while [ "$i" -lt "${#A[@]}" ] && [ "$i" -lt "${#B[@]}" ]; do
    local x="${A[$i]}" y="${B[$i]}"
    local xn=0 yn=0
    [[ "$x" =~ ^[0-9]+$ ]] && xn=1
    [[ "$y" =~ ^[0-9]+$ ]] && yn=1
    if [ $xn -eq 1 ] && [ $yn -eq 1 ]; then
      num_cmp "$x" "$y"; [ "$CMP" -ne 0 ] && return 0
    elif [ $xn -eq 1 ]; then CMP=-1; return 0
    elif [ $yn -eq 1 ]; then CMP=1; return 0
    elif [ "$x" != "$y" ]; then
      if [[ "$x" < "$y" ]]; then CMP=-1; else CMP=1; fi
      return 0
    fi
    i=$((i + 1))
  done
  if [ "${#A[@]}" -lt "${#B[@]}" ]; then CMP=-1
  elif [ "${#A[@]}" -gt "${#B[@]}" ]; then CMP=1
  else CMP=0; fi
}

valid_date() {
  [[ "$1" =~ ^([0-9]{4})-([0-9]{2})-([0-9]{2})$ ]] || return 1
  local y=$((10#${BASH_REMATCH[1]})) m=$((10#${BASH_REMATCH[2]})) d=$((10#${BASH_REMATCH[3]})) dim
  [ "$m" -ge 1 ] && [ "$m" -le 12 ] || return 1
  case "$m" in
    1|3|5|7|8|10|12) dim=31 ;;
    4|6|9|11) dim=30 ;;
    2) if [ $((y % 400)) -eq 0 ] || { [ $((y % 4)) -eq 0 ] && [ $((y % 100)) -ne 0 ]; }; then dim=29; else dim=28; fi ;;
  esac
  [ "$d" -ge 1 ] && [ "$d" -le "$dim" ]
}

# ---------------------------------------------------------------------------------------------
# Readers (text only). Each prints facts; the shell asserts on them.
# ---------------------------------------------------------------------------------------------
# root_facts FILE -> "ws VERSION" for each version line in [workspace.package],
#                    "req NAME VERSION" for each `version = "=X"` in [workspace.dependencies],
#                    "member DIR" for each entry of [workspace] members.
root_facts() {
  awk '
    function q(s,   a) { split(s, a, "\""); return a[2] }
    /^[ \t]*\[/ { sec = $0; sub(/[ \t]*(#.*)?$/, "", sec); inmem = 0 }
    sec == "[workspace]" && /^members[ \t]*=/ { inmem = 1; buf = "" }
    inmem { buf = buf $0 "\n"; if ($0 ~ /\]/) { inmem = 0; n = split(buf, parts, "\""); for (i = 2; i <= n; i += 2) print "member " parts[i] } }
    sec == "[workspace.package]" && /^version[ \t]*=[ \t]*"/ { print "ws " q($0) }
    sec == "[workspace.dependencies]" && match($0, /[ {,]version[ \t]*=[ \t]*"=[^"]*"/) {
      name = $0; sub(/[ \t]*=.*/, "", name)
      ver = substr(q(substr($0, RSTART, RLENGTH)), 2)
      path = ""
      if (match($0, /[ {,]path[ \t]*=[ \t]*"[^"]*"/)) path = q(substr($0, RSTART, RLENGTH))
      print "req " name " " ver " " path
    }
  ' "$1"
}
# member_facts FILE -> "name N", and "wsver" when [package] inherits the workspace version,
#                      "ownver V" when it has its own.
member_facts() {
  awk '
    /^[ \t]*\[/ { sec = $0; sub(/[ \t]*(#.*)?$/, "", sec) }
    sec == "[package]" && /^name[ \t]*=[ \t]*"/ { split($0, a, "\""); print "name " a[2] }
    sec == "[package]" && /^version\.workspace[ \t]*=[ \t]*true/ { print "wsver" }
    sec == "[package]" && /^version[ \t]*=[ \t]*\{[ \t]*workspace[ \t]*=[ \t]*true/ { print "wsver" }
    sec == "[package]" && /^version[ \t]*=[ \t]*"/ { split($0, a, "\""); print "ownver " a[2] }
  ' "$1"
}
# pkg_version FILE -> the [package] version of a plain manifest
pkg_version() {
  awk '/^[ \t]*\[/ { sec = $0; sub(/[ \t]*(#.*)?$/, "", sec) }
       sec == "[package]" && /^version[ \t]*=[ \t]*"/ { split($0, a, "\""); print a[2] }' "$1"
}
# lock_versions FILE NAME... -> "NAME VERSION" for each [[package]] entry with a listed name
lock_versions() {
  local f="$1"; shift
  NAMES="$*" awk '
    BEGIN { n = split(ENVIRON["NAMES"], l, " "); for (i = 1; i <= n; i++) want[l[i]] = 1 }
    /^\[\[package\]\]/ { cur = "" }
    /^name[ \t]*=[ \t]*"/ { split($0, a, "\""); cur = a[2] }
    /^version[ \t]*=[ \t]*"/ && cur != "" && (cur in want) { split($0, a, "\""); print cur " " a[2]; cur = "" }
  ' "$f"
}
# unreleased_state FILE -> "none" | "dup" | "empty" | "filled"
unreleased_state() {
  awk '
    /^## / { if (inu) inu = 0 }
    /^## \[Unreleased\][ \t]*$/ { n++; inu = 1; next }
    inu && NF && $0 !~ /^#/ { filled = 1 }
    END { if (n == 0) print "none"; else if (n > 1) print "dup"; else if (filled) print "filled"; else print "empty" }
  ' "$1"
}

# The one line of a crate's doc that names its version: `VERSION=X` or `restact-sdk = "X"` (in a doc
# comment too). Group 1 is what precedes the version.
DOC_LINE='(VERSION=|(//! )?restact-sdk = ")'
# doc_versions FILE -> the version on each such line
doc_versions() { sed -nE "s,^${DOC_LINE}([^\" ]*).*,\\3,p" "$1"; }
# doc_mentions FILE -> every version named anywhere in the file, but not the WIT package's or an address
doc_mentions() {
  sed -E -e 's#(rest-act:plugin[a-z/-]*@)[0-9.]+#\1#g' -e 's#[0-9]+(\.[0-9]+){3,}##g' "$1" \
    | grep -oE '[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]*[0-9A-Za-z])?' | sort -u
}

# ---------------------------------------------------------------------------------------------
# Writers: each writes the edited copy of $1 to $2.
# ---------------------------------------------------------------------------------------------
edit_root() { # edit_root SRC DST VERSION NAME... : NAME... are the lockstep requirement keys
  local src="$1" dst="$2" ver="$3"; shift 3
  VER="$ver" NAMES="$*" awk '
    BEGIN { n = split(ENVIRON["NAMES"], l, " "); for (i = 1; i <= n; i++) want[l[i]] = 1 }
    /^[ \t]*\[/ { sec = $0; sub(/[ \t]*(#.*)?$/, "", sec) }
    sec == "[workspace.package]" && /^version[ \t]*=[ \t]*"/ {
      i = index($0, "\""); rest = substr($0, i + 1); j = index(rest, "\"")
      print substr($0, 1, i) ENVIRON["VER"] substr(rest, j); next }
    sec == "[workspace.dependencies]" && match($0, /[ {,]version[ \t]*=[ \t]*"=[^"]*"/) {
      name = $0; sub(/[ \t]*=.*/, "", name)
      if (!(name in want)) { print; next }
      print substr($0, 1, RSTART) "version = \"=" ENVIRON["VER"] "\"" substr($0, RSTART + RLENGTH); next }
    { print }
  ' "$src" >"$dst"
}
edit_lock() { # edit_lock SRC DST VERSION NAME...
  local src="$1" dst="$2" ver="$3"; shift 3
  VER="$ver" NAMES="$*" awk '
    BEGIN { n = split(ENVIRON["NAMES"], l, " "); for (i = 1; i <= n; i++) want[l[i]] = 1 }
    /^\[\[package\]\]/ { cur = "" }
    /^name[ \t]*=[ \t]*"/ { split($0, a, "\""); cur = a[2] }
    /^version[ \t]*=[ \t]*"/ && cur != "" && (cur in want) { print "version = \"" ENVIRON["VER"] "\""; cur = ""; next }
    { print }
  ' "$src" >"$dst"
}
edit_pkg_version() { # edit_pkg_version SRC DST VERSION : the [package] version line
  VER="$3" awk '
    /^[ \t]*\[/ { sec = $0; sub(/[ \t]*(#.*)?$/, "", sec) }
    sec == "[package]" && !done && /^version[ \t]*=[ \t]*"/ { print "version = \"" ENVIRON["VER"] "\""; done = 1; next }
    { print }
  ' "$1" >"$2"
}
edit_doc() { sed -E "s,^${DOC_LINE}[^\" ]*,\\1$3," "$1" >"$2"; } # edit_doc SRC DST VERSION
edit_changelog() { # edit_changelog SRC DST VERSION DATE : rename Unreleased, fresh one above
  VER="$3" DATE="$4" awk '
    /^## \[Unreleased\][ \t]*$/ { print; print ""; print "## [" ENVIRON["VER"] "] - " ENVIRON["DATE"]; next }
    { print }
  ' "$1" >"$2"
}

# ---------------------------------------------------------------------------------------------
# The tree
# ---------------------------------------------------------------------------------------------
ERRS=0
fail() { printf 'bump-version: %s\n' "$*" >&2; ERRS=$((ERRS + 1)); }

# Read the facts every mode needs. Sets WS_VER, MEMBER_DIRS, MEMBER_NAMES (space separated), and
# records drift as it goes (the callers decide whether drift is fatal: --check reports all of it,
# a bump stops at the first).
load_tree() {
  [ -f "$ROOT/Cargo.toml" ] || die "no Cargo.toml in $ROOT"
  root_facts "$ROOT/Cargo.toml" >"$SCRATCH/root.facts"
  WS_VER=""
  local n
  n="$(grep -c '^ws ' "$SCRATCH/root.facts")"
  [ "$n" = 1 ] || fail "Cargo.toml: expected exactly one version line in [workspace.package], found $n"
  WS_VER="$(sed -n 's/^ws //p' "$SCRATCH/root.facts" | head -1)"
  MEMBER_DIRS="$(sed -n 's/^member //p' "$SCRATCH/root.facts" | tr '\n' ' ')"
  [ -n "$MEMBER_DIRS" ] || fail "Cargo.toml: no [workspace] members found"
  MEMBER_NAMES=""
  local d name
  for d in $MEMBER_DIRS; do
    case "$d" in *\**|*\?*) fail "Cargo.toml: members entry '$d' is a glob; list members explicitly"; continue ;; esac
    if [ ! -f "$ROOT/$d/Cargo.toml" ]; then fail "$d/Cargo.toml: missing"; continue; fi
    member_facts "$ROOT/$d/Cargo.toml" >"$SCRATCH/member.facts"
    name="$(sed -n 's/^name //p' "$SCRATCH/member.facts" | head -1)"
    [ -n "$name" ] || { fail "$d/Cargo.toml: no package name"; continue; }
    MEMBER_NAMES="$MEMBER_NAMES$name "
    if ! grep -q '^wsver$' "$SCRATCH/member.facts"; then
      fail "$d/Cargo.toml ($name): must say version.workspace = true (it has its own version)"
    fi
  done
  # Only a workspace member's key (or a path = into a member) is lockstep; an external pin is not.
  LOCK_NAMES=""
  local pth m
  while read -r _ r _ pth; do
    m=0
    case " $MEMBER_NAMES" in *" $r "*) m=1 ;; esac
    if [ -n "$pth" ]; then for d in $MEMBER_DIRS; do [ "$pth" = "$d" ] && m=1; done; fi
    [ $m = 1 ] && LOCK_NAMES="$LOCK_NAMES$r "
  done <<EOF2
$(grep '^req ' "$SCRATCH/root.facts")
EOF2
  REQ_NAMES="$LOCK_NAMES"
  # exact requirements: each required name once, every other one once too
  local r cnt
  for r in $REQUIRED_REQS; do
    case " $LOCK_NAMES" in *" $r "*) ;; *) fail "Cargo.toml: [workspace.dependencies] needs exactly one version = \"=X\" requirement for $r, found 0"; continue ;; esac
    cnt="$(grep -c "^req $r " "$SCRATCH/root.facts")"
    [ "$cnt" = 1 ] || fail "Cargo.toml: [workspace.dependencies] needs exactly one version = \"=X\" requirement for $r, found $cnt"
  done
  for r in $REQ_NAMES; do
    cnt="$(grep -c "^req $r " "$SCRATCH/root.facts")"
    [ "$cnt" = 1 ] || fail "Cargo.toml: more than one = requirement for $r"
  done
}

# expect_lock FILE LABEL VERSION NAME... : each name appears once at VERSION
expect_lock() {
  local f="$1" label="$2" want="$3"; shift 3
  if [ ! -f "$f" ]; then fail "$label: missing"; return; fi
  lock_versions "$f" "$@" >"$SCRATCH/lock.facts"
  local nm cnt got
  for nm in "$@"; do
    cnt="$(grep -c "^$nm " "$SCRATCH/lock.facts")"
    if [ "$cnt" != 1 ]; then fail "$label: expected one $nm entry, found $cnt"; continue; fi
    got="$(sed -n "s/^$nm //p" "$SCRATCH/lock.facts")"
    [ "$got" = "$want" ] || fail "$label: $nm is $got, want $want"
  done
}

# expect_doc FILE LABEL VERSION : one version line at VERSION, and no other version in the text
expect_doc() {
  [ -f "$1" ] || { fail "$2: missing"; return; }
  local got v
  got="$(doc_versions "$1")"
  if [ -z "$got" ]; then fail "$2: no line names the crate's version"
  elif [ "$got" != "$3" ]; then fail "$2: names version $(printf '%s' "$got" | tr '\n' ' '), want one line with $3"; fi
  for v in $(doc_mentions "$1"); do
    [ "$v" = "$3" ] || [ "$v" = "$got" ] || fail "$2: also names $v, want $3"
  done
}

check_changelog() { # check_changelog FILE LABEL
  [ -f "$1" ] || { fail "$2: missing"; return; }
  case "$(unreleased_state "$1")" in
    none) fail "$2: no '## [Unreleased]' heading" ;;
    dup)  fail "$2: more than one '## [Unreleased]' heading" ;;
  esac
}

check_reqs() {
  local r got
  for r in $REQ_NAMES; do
    got="$(sed -n "s/^req $r \([^ ]*\).*/\1/p" "$SCRATCH/root.facts")"
    [ "$got" = "$WS_VER" ] || fail "Cargo.toml: $r requires =$got, workspace version is $WS_VER"
  done
}

do_check() {
  load_tree
  local nm
  check_reqs
  # shellcheck disable=SC2086
  expect_lock "$ROOT/Cargo.lock" "Cargo.lock" "$WS_VER" $MEMBER_NAMES
  check_changelog "$ROOT/CHANGELOG.md" "CHANGELOG.md"
  expect_doc "$ROOT/$CRATE_DOC" "$CRATE_DOC" "$WS_VER"
  if [ -f "$ROOT/sdk/rust/Cargo.toml" ]; then
    local sv lk doc
    sv="$(pkg_version "$ROOT/sdk/rust/Cargo.toml")"
    [ -n "$sv" ] || fail "sdk/rust/Cargo.toml: no [package] version"
    for lk in $SDK_LOCKS; do expect_lock "$ROOT/$lk" "$lk" "$sv" restact-sdk; done
    for doc in $SDK_DOCS; do expect_doc "$ROOT/$doc" "$doc" "$sv"; done
    check_changelog "$ROOT/sdk/rust/CHANGELOG.md" "sdk/rust/CHANGELOG.md"
  else
    fail "sdk/rust/Cargo.toml: missing"
  fi
  if [ "$ERRS" -ne 0 ]; then
    printf 'bump-version: --check found %s problem(s); fix them or run scripts/release/bump-version.sh\n' "$ERRS" >&2
    exit 1
  fi
  printf 'bump-version: ok (workspace %s, sdk %s)\n' "$WS_VER" "$sv"
}

# ---------------------------------------------------------------------------------------------
# Arguments
# ---------------------------------------------------------------------------------------------
NEW="" SDK_NEW="" DATE="" CHECK=0 HAVE_SDK=0 HAVE_DATE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --check) CHECK=1; shift ;;
    --sdk) [ $# -ge 2 ] || usage; SDK_NEW="$2"; HAVE_SDK=1; shift 2 ;;
    --date) [ $# -ge 2 ] || usage; DATE="$2"; HAVE_DATE=1; shift 2 ;;
    -*) printf 'bump-version: unknown option %s\n' "$1" >&2; usage ;;
    *) [ -z "$NEW" ] || usage; NEW="$1"; shift ;;
  esac
done

if [ "$CHECK" = 1 ]; then
  [ -z "$NEW" ] && [ "$HAVE_SDK" = 0 ] && [ "$HAVE_DATE" = 0 ] || usage
  do_check
  exit 0
fi

[ -n "$NEW" ] || usage
valid_version "$NEW" || die "'$NEW' is not MAJOR.MINOR.PATCH[-prerelease] (no leading v, no build metadata)"
if [ "$HAVE_SDK" = 1 ]; then
  valid_version "$SDK_NEW" || die "--sdk '$SDK_NEW' is not MAJOR.MINOR.PATCH[-prerelease]"
fi
if [ "$HAVE_DATE" = 1 ]; then
  valid_date "$DATE" || die "--date '$DATE' is not a real YYYY-MM-DD date"
else
  DATE="$(date +%Y-%m-%d)"
fi

# ---------------------------------------------------------------------------------------------
# Validate, then build every edited file in the scratch directory
# ---------------------------------------------------------------------------------------------
load_tree
check_reqs
[ "$ERRS" -eq 0 ] || die "the tree is not consistent; run scripts/release/bump-version.sh --check"
valid_version "$WS_VER" || die "the current workspace version '$WS_VER' is malformed"
semver_cmp "$NEW" "$WS_VER"
[ "$CMP" -eq 1 ] || die "the new version $NEW must be greater than the current $WS_VER"

STAGE="$SCRATCH/stage"; mkdir -p "$STAGE"
EDITS=""   # lines "REL STAGEFILE"
add_edit() { EDITS="$EDITS$1 $2
"; }
bump_doc() { # bump_doc REL STAGEFILE OLD NEW
  expect_doc "$ROOT/$1" "$1" "$3"
  [ "$ERRS" -eq 0 ] || die "$1 is not consistent; run scripts/release/bump-version.sh --check"
  edit_doc "$ROOT/$1" "$2" "$4"
  expect_doc "$2" "$1" "$4"
  [ "$ERRS" -eq 0 ] || die "$1 would still name an old version; change that text first"
  add_edit "$1" "$2"
}

# shellcheck disable=SC2086
edit_root "$ROOT/Cargo.toml" "$STAGE/root.toml" "$NEW" $REQ_NAMES
add_edit Cargo.toml "$STAGE/root.toml"
# shellcheck disable=SC2086
edit_lock "$ROOT/Cargo.lock" "$STAGE/root.lock" "$NEW" $MEMBER_NAMES
# shellcheck disable=SC2086
expect_lock "$ROOT/Cargo.lock" "Cargo.lock" "$WS_VER" $MEMBER_NAMES
add_edit Cargo.lock "$STAGE/root.lock"
[ "$ERRS" -eq 0 ] || die "Cargo.lock is not consistent; run scripts/release/bump-version.sh --check"
bump_doc "$CRATE_DOC" "$STAGE/crate-doc" "$WS_VER" "$NEW"

if is_final "$NEW"; then
  [ -f "$ROOT/CHANGELOG.md" ] || die "CHANGELOG.md is missing"
  case "$(unreleased_state "$ROOT/CHANGELOG.md")" in
    filled) ;;
    none) die "CHANGELOG.md has no '## [Unreleased]' heading" ;;
    dup) die "CHANGELOG.md has more than one '## [Unreleased]' heading" ;;
    *) die "the '## [Unreleased]' section of CHANGELOG.md is empty; write the release notes first" ;;
  esac
  edit_changelog "$ROOT/CHANGELOG.md" "$STAGE/changelog.md" "$NEW" "$DATE"
  add_edit CHANGELOG.md "$STAGE/changelog.md"
fi

if [ "$HAVE_SDK" = 1 ]; then
  [ -f "$ROOT/sdk/rust/Cargo.toml" ] || die "sdk/rust/Cargo.toml is missing"
  SDK_CUR="$(pkg_version "$ROOT/sdk/rust/Cargo.toml")"
  valid_version "$SDK_CUR" || die "the current SDK version '$SDK_CUR' is malformed"
  semver_cmp "$SDK_NEW" "$SDK_CUR"
  [ "$CMP" -eq 1 ] || die "the new SDK version $SDK_NEW must be greater than the current $SDK_CUR"
  edit_pkg_version "$ROOT/sdk/rust/Cargo.toml" "$STAGE/sdk.toml" "$SDK_NEW"
  add_edit sdk/rust/Cargo.toml "$STAGE/sdk.toml"
  i=0
  for lk in $SDK_LOCKS; do
    i=$((i + 1))
    expect_lock "$ROOT/$lk" "$lk" "$SDK_CUR" restact-sdk
    [ "$ERRS" -eq 0 ] || die "an SDK lock is not consistent; run scripts/release/bump-version.sh --check"
    edit_lock "$ROOT/$lk" "$STAGE/sdklock.$i" "$SDK_NEW" restact-sdk
    add_edit "$lk" "$STAGE/sdklock.$i"
  done
  i=0
  for doc in $SDK_DOCS; do
    i=$((i + 1))
    bump_doc "$doc" "$STAGE/sdkdoc.$i" "$SDK_CUR" "$SDK_NEW"
  done
  if is_final "$SDK_NEW"; then
    [ -f "$ROOT/sdk/rust/CHANGELOG.md" ] || die "sdk/rust/CHANGELOG.md is missing"
    case "$(unreleased_state "$ROOT/sdk/rust/CHANGELOG.md")" in
      filled) ;;
      none) die "sdk/rust/CHANGELOG.md has no '## [Unreleased]' heading" ;;
      dup) die "sdk/rust/CHANGELOG.md has more than one '## [Unreleased]' heading" ;;
      *) die "the '## [Unreleased]' section of sdk/rust/CHANGELOG.md is empty; write the SDK release notes first" ;;
    esac
    edit_changelog "$ROOT/sdk/rust/CHANGELOG.md" "$STAGE/sdk-changelog.md" "$SDK_NEW" "$DATE"
    add_edit sdk/rust/CHANGELOG.md "$STAGE/sdk-changelog.md"
  fi
fi
[ "$ERRS" -eq 0 ] || die "the tree is not consistent; run scripts/release/bump-version.sh --check"

# Verify the staged result before touching the tree: the root manifest and the lock must read back
# as the new version, and the line counts must not have moved.
root_facts "$STAGE/root.toml" >"$SCRATCH/after.facts"
[ "$(grep -c '^ws ' "$SCRATCH/after.facts")" = 1 ] && [ "$(sed -n 's/^ws //p' "$SCRATCH/after.facts")" = "$NEW" ] \
  || die "internal error: the staged workspace version did not read back as $NEW"
for r in $REQ_NAMES; do
  [ "$(sed -n "s/^req $r \([^ ]*\).*/\1/p" "$SCRATCH/after.facts")" = "$NEW" ] || die "internal error: the staged $r requirement did not read back as $NEW"
done
# shellcheck disable=SC2086
expect_lock "$STAGE/root.lock" "staged Cargo.lock" "$NEW" $MEMBER_NAMES
[ "$ERRS" -eq 0 ] || die "internal error: the staged lock did not read back as $NEW"
[ "$(wc -l <"$ROOT/Cargo.lock")" = "$(wc -l <"$STAGE/root.lock")" ] || die "internal error: the staged lock changed length"

# ---------------------------------------------------------------------------------------------
# Commit the edits (the validation is over; copy over each file, keeping its mode)
# ---------------------------------------------------------------------------------------------
printf '%s' "$EDITS" | while read -r rel stage; do
  [ -n "$rel" ] || continue
  cat "$stage" >"$ROOT/$rel" || exit 1
done || die "writing the edited files failed; inspect with git diff and git checkout to restore"

printf 'bump-version: workspace %s -> %s' "$WS_VER" "$NEW"
[ "$HAVE_SDK" = 1 ] && printf ', sdk %s -> %s' "$SDK_CUR" "$SDK_NEW"
printf '\nchanged:\n'
printf '%s' "$EDITS" | while read -r rel stage; do [ -n "$rel" ] && printf '  %s\n' "$rel"; done
cat <<EOF

Nothing is committed. Next:
  git diff                       # review
  scripts/release/bump-version.sh --check
  git switch -c release/v$NEW && git commit -am "release: v$NEW"
  open a PR; once it is merged and green, tag the merge commit:
  git tag v$NEW <merge-commit> && git push origin v$NEW
See docs/project/releasing.md.
EOF
