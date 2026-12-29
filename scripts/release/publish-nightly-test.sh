#!/usr/bin/env bash
# Tests for scripts/release/publish-nightly.sh: publish a nightly prerelease and prune old ones.
#
#   publish-nightly.sh --tag TAG --version VERSION --sha SHA --assets DIR [--today YYYYMMDD] [--keep-days N]
#   needs GH_TOKEN and GH_REPO in the environment (as gh does); --today defaults to today in UTC, --keep-days to 90.
#
# A stub `gh` shadows the real one on PATH. It logs every call (one line of argv, and the working directory) and
# answers from per-case state: the tag ref (absent, at a sha, or an API error), the release (absent, a draft, published,
# or an API error) and the `gh release list` JSON. The real checksums.sh and asset-names.sh derive the asset sets, so the
# fixtures are the exact x86-only set for a version.
#
# Contract pinned here:
#   - validation (tag, version, sha, the asset set and its checksums.txt) comes before any write; a rejected call makes
#     no write (no tag ref, no release create/delete/upload/edit);
#   - the tag ref is read from the API: absent -> created on SHA, at SHA -> reused, at another commit or any other
#     API error -> failure (an error is never read as absent);
#   - the release: absent -> created; a draft -> deleted (never with --cleanup-tag) then created; published -> failure;
#     created as a prerelease with --verify-tag, uploading exactly the listed assets and checksums.txt, from inside DIR;
#   - after a successful create, `gh release list` prunes: only published prereleases whose tag is nightly-D[.N]; the newest
#     is kept; any other whose tag DATE is earlier than today - keep-days goes, with --yes --cleanup-tag.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/publish-nightly-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

S="$HERE/publish-nightly.sh"
if [ ! -x "$S" ]; then
  bad "scripts/release/publish-nightly.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi
for t in jq sha256sum; do
  command -v "$t" >/dev/null 2>&1 || { bad "the test needs $t on PATH"; printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1; }
done

mkdir -p "$TMP/bin" "$TMP/cwd"
cat > "$TMP/bin/gh" <<'GH'
#!/usr/bin/env bash
# The stub gh: logs argv and cwd per call, answers from $STATE.
printf '%s\n' "$*" >> "$STATE/calls"
printf '%s\n' "$PWD" >> "$STATE/cwds"
args=("$@")
jqx=""
for ((i = 0; i < ${#args[@]}; i++)); do
  case "${args[$i]}" in
    --jq|-q) jqx="${args[$((i + 1))]:-}" ;;
    --jq=*) jqx="${args[$i]#--jq=}" ;;
  esac
done
emit() { if [ -n "$jqx" ]; then jq -r "$jqx"; else cat; fi; }
mode() { cat "$STATE/$1" 2>/dev/null; }
case "$1" in
  api)
    method=GET; fields=0; path=""
    for ((i = 1; i < ${#args[@]}; i++)); do
      case "${args[$i]}" in
        -X|--method) method="${args[$((i + 1))]:-}" ;;
        -XPOST) method=POST ;;
        --method=*) method="${args[$i]#--method=}" ;;
        -f|-F|--field|--raw-field|--input) fields=1 ;;
        *repos/*) path="${args[$i]}" ;;
      esac
    done
    [ "$method" = GET ] && [ "$fields" = 1 ] && method=POST
    if [ "$method" = DELETE ] && [ -f "$STATE/ref_delete_fail" ]; then echo 'gh: Reference does not exist (HTTP 422)' >&2; exit 1; fi
    if [ "$method" != GET ]; then
      if [ -f "$STATE/api_write_fail" ]; then echo 'gh: Validation Failed (HTTP 422)' >&2; exit 1; fi
      echo '{"ref":"refs/tags/created"}'; exit 0
    fi
    case "$path" in
      *matching-refs*)
        st="$(mode tag)"
        case "$st" in
          absent) echo '[]' | emit ;;
          sha:*) printf '[{"ref":"refs/tags/t","object":{"sha":"%s","type":"commit"}}]\n' "${st#sha:}" | emit ;;
          *) echo 'gh: Server Error (HTTP 500)' >&2; exit 1 ;;
        esac ;;
      */tags/*)
        st="$(mode tag)"
        case "$st" in
          absent) echo '{"message":"Not Found","status":"404"}'; echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
          sha:*) printf '{"ref":"refs/tags/t","object":{"sha":"%s","type":"commit"}}\n' "${st#sha:}" | emit ;;
          err403) echo '{"message":"API rate limit exceeded"}'; echo 'gh: API rate limit exceeded (HTTP 403)' >&2; exit 1 ;;
          *) echo '{"message":"Server Error"}'; echo 'gh: Server Error (HTTP 500)' >&2; exit 1 ;;
        esac ;;
      *) echo "stub gh: unexpected api read of $path" >&2; exit 1 ;;
    esac ;;
  release)
    case "${2:-}" in
      view)
        case "$(mode rel)" in
          absent) echo 'release not found' >&2; exit 1 ;;
          draft) printf '{"isDraft":true,"isPrerelease":true,"tagName":"t"}\n' | emit ;;
          published) printf '{"isDraft":false,"isPrerelease":true,"tagName":"t"}\n' | emit ;;
          *) echo 'HTTP 500: Internal Server Error (https://api.github.com/repos/x/y/releases/tags/t)' >&2; exit 1 ;;
        esac ;;
      create)
        for ((i = 0; i < ${#args[@]}; i++)); do
          [ "${args[$i]}" = --notes-file ] && cp "${args[$((i + 1))]}" "$STATE/notes" 2>/dev/null
        done
        if [ -f "$STATE/create_fail" ]; then
          [ -f "$STATE/rel_after_failed_create" ] && cp "$STATE/rel_after_failed_create" "$STATE/rel"
          echo 'gh: create failed' >&2; exit 1
        fi
        exit 0 ;;
      delete)
        if [ -f "$STATE/delete_fail" ] && grep -qxF "${3:-}" "$STATE/delete_fail"; then echo 'gh: delete failed' >&2; exit 1; fi
        exit 0 ;;
      list) emit < "$STATE/list.json" ;;
      *) exit 0 ;;
    esac ;;
  *) exit 0 ;;
esac
GH
chmod +x "$TMP/bin/gh"

GOODSHA=0123456789abcdef0123456789abcdef01234567
OTHERSHA=fedcba9876543210fedcba9876543210fedcba98
TODAY=20261112
X86=x86_64-unknown-linux-gnu
ago() { date -u -d "$TODAY - $1 days" +%Y%m%d; }

mkassets() { # mkassets DIR VERSION : the exact --x86-only set, with real checksums.txt
  local d="$1" v="$2" p
  mkdir -p "$d"
  for p in "restactd-runners-v$v.tar.gz" "restactd-v$v-$X86.tar.gz" "restactd-full-v$v-$X86.tar.gz" "restact-v$v-$X86.tar.gz" "restact-conformance-v$v-$X86.tar.gz"; do
    printf 'bytes of %s\n' "$p" > "$d/$p"
  done
  "$HERE/checksums.sh" --x86-only "$d" "$v" >/dev/null 2>&1 || : # a malformed version has no derivable set; that case is rejected on the version anyway
}

CN=0
newcase() { # newcase [VERSION] : a fresh case dir with the good asset set; sets CASE, ST, ASSETS, and the default tag state
  local v="${1:-0.0.0-nightly.$TODAY}"
  CN=$((CN + 1)); CASE="$TMP/c$CN"; ST="$CASE/state"; ASSETS="$CASE/assets"
  mkdir -p "$ST"
  mkassets "$ASSETS" "$v"
  : > "$ST/calls"; : > "$ST/cwds"
  echo absent > "$ST/tag"; echo absent > "$ST/rel"; echo '[]' > "$ST/list.json"
}
setlist() { # setlist ITEM... : ITEM is TAG, TAG:np (not a prerelease) or TAG:dr (a draft); createdAt is deliberately uniform
  local out="" sep="" it tag pre dr
  for it in "$@"; do
    tag="${it%%:*}"; pre=true; dr=false
    case "$it" in *:np) pre=false ;; *:dr) dr=true ;; esac
    out="$out$sep{\"tagName\":\"$tag\",\"name\":\"$tag\",\"isPrerelease\":$pre,\"isDraft\":$dr,\"createdAt\":\"2026-11-12T00:00:00Z\"}"; sep=","
  done
  printf '[%s]\n' "$out" > "$ST/list.json"
}
TOKEN_VAL=ghs_T1445distinctiveTokenValue
PNENV=()   # extra NAME=value pairs for the next pn call (the workflow exports TAG, VERSION and SHA beside the flags)
pn() { # pn ARGS... : run the script from a neutral directory with the stub gh first on PATH; sets OUT ERR RC
  OUT="$(cd "$TMP/cwd" && env ${PNENV[@]+"${PNENV[@]}"} PATH="$TMP/bin:$PATH" STATE="$ST" GH_TOKEN="$TOKEN_VAL" GH_REPO=acme/widgets "$S" "$@" 2>"$TMP/err")"; RC=$?
  ERR="$(cat "$TMP/err")"
}
std() { # std [TAG] [VERSION] [SHA] : the default arguments for the current case
  printf '%s\n' --tag "${1:-nightly-$TODAY}" --version "${2:-0.0.0-nightly.$TODAY}" --sha "${3:-$GOODSHA}" --assets "$ASSETS"
}
runstd() { mapfile -t _a < <(std); pn "${_a[@]}" --today "$TODAY" "$@"; }

WRITE_RE='^(release (create|delete|edit|upload|archive)( |$)|api .*( -X (POST|PUT|PATCH|DELETE)| --method[= ](POST|PUT|PATCH|DELETE)| -XPOST| -f | -F | --field | --raw-field | --input ))'
writes() { grep -E "$WRITE_RE" "$ST/calls"; }
nwrites() { grep -cE "$WRITE_RE" "$ST/calls"; }
# expect_rejected DESC WORD : a nonzero exit (1 or 2), stderr naming WORD, and no write call at all
expect_rejected() {
  local desc="$1" word="$2" n; n="$(nwrites)"
  if { [ "$RC" -eq 1 ] || [ "$RC" -eq 2 ]; } && printf '%s' "$ERR" | grep -qiE -- "$word" && [ "$n" -eq 0 ] \
     && { [ "$RC" -eq 2 ] || printf '%s' "$ERR" | grep -q '^publish-nightly: '; }; then ok "$desc"
  else bad "$desc" "rc=$RC (want 1 or 2) stderr=[$ERR] (want /$word/ and a 'publish-nightly: ' prefix on exit 1) writes=$n [$(writes | tr '\n' ';')]"; fi
}
expect_usage() { # expect_usage DESC ARGS... : exit 2, a usage line on stderr, nothing written
  local desc="$1"; shift
  newcase; pn "$@"
  if [ "$RC" -eq 2 ] && [ -n "$ERR" ] && [ "$(nwrites)" -eq 0 ]; then ok "$desc"; else bad "$desc" "rc=$RC (want 2) stderr=[$ERR] writes=$(nwrites)"; fi
}
lineno() { grep -nE "$1" "$ST/calls" | head -1 | cut -d: -f1; }

# ---- usage -----------------------------------------------------------------------------------------
expect_usage "no arguments is a usage error (exit 2)"
newcase; mapfile -t A < <(std)
expect_usage "an unknown option is a usage error" "${A[@]}" --bogus
for miss in --tag --version --sha --assets; do
  newcase; mapfile -t A < <(std)
  B=(); skip=0
  for ((i = 0; i < ${#A[@]}; i++)); do
    if [ "$skip" -eq 1 ]; then skip=0; continue; fi
    if [ "${A[$i]}" = "$miss" ]; then skip=1; continue; fi
    B+=("${A[$i]}")
  done
  pn "${B[@]}"
  if [ "$RC" -eq 2 ] && [ "$(nwrites)" -eq 0 ]; then ok "usage: a call without $miss is a usage error"; else bad "usage: a call without $miss is a usage error" "rc=$RC stderr=[$ERR]"; fi
done
for bad_kv in "--keep-days abc" "--keep-days -1" "--keep-days 1.5" "--keep-days" "--today 2026111" "--today abcdefgh" "--today 202611123" "--today"; do
  newcase; mapfile -t A < <(std)
  # shellcheck disable=SC2086
  pn "${A[@]}" $bad_kv
  if [ "$RC" -eq 2 ] && [ "$(nwrites)" -eq 0 ]; then ok "usage: [$bad_kv] is a usage error"; else bad "usage: [$bad_kv] is a usage error" "rc=$RC stderr=[$ERR] writes=$(nwrites)"; fi
done
newcase; mapfile -t A < <(std)
OUT="$(cd "$TMP/cwd" && env -u GH_REPO PATH="$TMP/bin:$PATH" STATE="$ST" GH_TOKEN=t "$S" "${A[@]}" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
if [ "$RC" -ne 0 ] && [ "$(nwrites)" -eq 0 ] && printf '%s' "$ERR" | grep -q 'GH_REPO'; then ok "a missing GH_REPO is refused, naming it, with no write"; else bad "a missing GH_REPO is refused" "rc=$RC stderr=[$ERR] writes=$(nwrites)"; fi
newcase; mapfile -t A < <(std)
OUT="$(cd "$TMP/cwd" && env -u GH_TOKEN PATH="$TMP/bin:$PATH" STATE="$ST" GH_REPO=acme/widgets "$S" "${A[@]}" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
if [ "$RC" -ne 0 ] && [ "$(nwrites)" -eq 0 ] && printf '%s' "$ERR" | grep -q 'GH_TOKEN'; then ok "a missing GH_TOKEN is refused, naming it, with no write"; else bad "a missing GH_TOKEN is refused" "rc=$RC stderr=[$ERR] writes=$(nwrites)"; fi

# ---- the workflow's environment ------------------------------------------------------------------------
# The workflow step exports TAG, VERSION and SHA and passes the same values as flags: the script must parse flags only.
newcase; PNENV=("TAG=nightly-$TODAY" "VERSION=0.0.0-nightly.$TODAY" "SHA=$GOODSHA"); runstd; PNENV=()
if [ "$RC" -eq 0 ] && grep -qE '^release create ' "$ST/calls"; then ok "TAG, VERSION and SHA exported beside the same flags do not make the flags a repeat (exit 0, release created)"
else bad "TAG, VERSION and SHA exported beside the same flags must still publish" "rc=$RC stderr=[$ERR]"; fi
newcase; PNENV=("TAG=nightly-20200101" "VERSION=9.9.9" "SHA=$OTHERSHA"); runstd; PNENV=()
if [ "$RC" -eq 0 ] && grep -qE "^release create nightly-$TODAY( |\$)" "$ST/calls" && grep -q "sha=$GOODSHA" "$ST/calls" && ! grep -q "$OTHERSHA\|nightly-20200101" "$ST/calls"; then ok "exported TAG, VERSION and SHA that differ from the flags are ignored: the flags win"
else bad "exported TAG/VERSION/SHA must be ignored in favour of the flags" "rc=$RC stderr=[$ERR] calls=[$(tr '\n' ';' < "$ST/calls")]"; fi
for miss in --tag --version --sha; do
  newcase; mapfile -t A < <(std); B=(); skip=0
  for ((i = 0; i < ${#A[@]}; i++)); do
    if [ "$skip" -eq 1 ]; then skip=0; continue; fi
    if [ "${A[$i]}" = "$miss" ]; then skip=1; continue; fi
    B+=("${A[$i]}")
  done
  # only the omitted flag's variable is exported, so a read from the environment is the one thing that could satisfy it
  case "$miss" in --tag) PNENV=("TAG=nightly-$TODAY") ;; --version) PNENV=("VERSION=0.0.0-nightly.$TODAY") ;; --sha) PNENV=("SHA=$GOODSHA") ;; esac
  pn "${B[@]}" --today "$TODAY"; PNENV=()
  if [ "$RC" -eq 2 ] && [ "$(nwrites)" -eq 0 ]; then ok "a call without $miss is a usage error even when the variable is exported"; else bad "a call without $miss is a usage error even when the variable is exported" "rc=$RC stderr=[$ERR] writes=$(nwrites)"; fi
done

# ---- validation before any write ------------------------------------------------------------------
# A bad TAG, each with a version and asset set that agree with it, so only the tag shape is wrong.
for t in nightly-2026111 nightly-foo v0.1.0 nightly-20261112.0 nightly-20261112.01 nightly-20261112.x nightly-20261112.2.3 xnightly-20261112 nightly-20261112-extra "nightly-20261112;rm" "nightly-2026111x"; do
  suffix="${t#nightly-}"
  newcase "0.0.0-nightly.$suffix"
  pn --tag "$t" --version "0.0.0-nightly.$suffix" --sha "$GOODSHA" --assets "$ASSETS" --today "$TODAY"
  expect_rejected "a malformed tag [$t] is rejected before any write" 'tag'
done
# A VERSION that is not <X.Y.Z>-nightly.<the tag's suffix>.
vcase() { # vcase DESC TAG VERSION : the assets are built for VERSION, so only the version/tag relation is wrong
  newcase "$3"; pn --tag "$2" --version "$3" --sha "$GOODSHA" --assets "$ASSETS" --today "$TODAY"
  expect_rejected "$1" 'version'
}
vcase "a version whose date differs from the tag's is rejected" nightly-20261112 0.0.0-nightly.20261113
vcase "a numbered version on the bare tag is rejected" nightly-20261112 0.0.0-nightly.20261112.2
vcase "a bare version on a numbered tag is rejected" nightly-20261112.2 0.0.0-nightly.20261112
vcase "a different number than the tag's is rejected" nightly-20261112.2 0.0.0-nightly.20261112.3
vcase "a version without X.Y.Z is rejected" nightly-20261112 nightly.20261112
vcase "a two-part base version is rejected" nightly-20261112 0.0-nightly.20261112
vcase "a four-part base version is rejected" nightly-20261112 0.0.0.1-nightly.20261112
vcase "a v-prefixed version is rejected" nightly-20261112 v0.0.0-nightly.20261112
vcase "a non-nightly prerelease label is rejected" nightly-20261112 0.0.0-rc.1
vcase "a trailing suffix after the nightly date is rejected" nightly-20261112 0.0.0-nightly.20261112-x
vcase "a plain release version is rejected" nightly-20261112 0.0.0
# A bad SHA.
for sh in ABCDEF0123456789abcdef0123456789abcdef01 0123456789abcdef0123456789abcdef0123456 0123456789abcdef0123456789abcdef012345678 0123456789abcdef0123456789abcdef0123456g abc1234 main "" "0123456789abcdef0123456789abcdef01234567 "; do
  newcase; pn --tag "nightly-$TODAY" --version "0.0.0-nightly.$TODAY" --sha "$sh" --assets "$ASSETS" --today "$TODAY"
  expect_rejected "a sha that is not 40 lowercase hex [$sh] is rejected before any write" 'sha'
done
# The asset set.
newcase; pn --tag "nightly-$TODAY" --version "0.0.0-nightly.$TODAY" --sha "$GOODSHA" --assets "$CASE/nope" --today "$TODAY"
expect_rejected "a missing assets directory is rejected" 'assets?|director|exist'
newcase; echo extra > "$ASSETS/notes.md"; runstd
expect_rejected "an extra file in the assets directory is rejected before any write" 'notes\.md|asset|unexpected|not list'
newcase; echo docs > "$ASSETS/restactd-docs-v0.0.0-nightly.$TODAY.tar.gz"; runstd
expect_rejected "a docs tarball (not part of the private set) is rejected" 'docs|asset|unexpected|not list'
newcase; rm "$ASSETS/restact-v0.0.0-nightly.$TODAY-$X86.tar.gz"; runstd
expect_rejected "a file that checksums.txt lists but is missing is rejected" 'restact-v|asset|missing'
newcase; rm "$ASSETS/checksums.txt"; runstd
expect_rejected "a missing checksums.txt is rejected" 'checksums'
newcase; echo tampered >> "$ASSETS/restactd-v0.0.0-nightly.$TODAY-$X86.tar.gz"; runstd
expect_rejected "a tarball that no longer matches checksums.txt is rejected" 'checksum|sha256|FAILED|asset'
# checksums.txt must equal what checksums.sh --x86-only derives for VERSION, byte for byte.
newcase; mkdir "$CASE/full"
for p in restactd restactd-full restact restact-conformance; do printf 'a64 %s\n' "$p" > "$ASSETS/$p-v0.0.0-nightly.$TODAY-aarch64-unknown-linux-gnu.tar.gz"; done
( cd "$ASSETS" && sha256sum -- *.tar.gz > checksums.txt )
runstd
expect_rejected "a consistent but wider asset set (aarch64 archives listed and present) is not the derived x86-only set" 'checksums|asset|unexpected|derive'
newcase; ( cd "$ASSETS" && sed '/restact-conformance-/d' checksums.txt > c.new && mv c.new checksums.txt && rm "restact-conformance-v0.0.0-nightly.$TODAY-$X86.tar.gz" )
runstd
expect_rejected "a consistent but narrower asset set (a product dropped from the list and the directory) is rejected" 'checksums|asset|missing|derive'
newcase; ( cd "$ASSETS" && sort -r checksums.txt > c.new && mv c.new checksums.txt )
runstd
expect_rejected "a checksums.txt whose lines are in another order is not byte-identical to the derived one" 'checksums|differ|derive'
newcase; ( cd "$ASSETS" && sed 's/^\([0-9a-f]*\)  /\1 */' checksums.txt > c.new && mv c.new checksums.txt )
runstd
expect_rejected "a checksums.txt in binary mode (name prefixed by *) is not byte-identical to the derived one" 'checksums|differ|derive'
newcase "0.0.0-nightly.20261113"; mkassets "$CASE/other" "0.0.0-nightly.20261113"
rm -rf "$ASSETS"; mkassets "$ASSETS" "0.0.0-nightly.20261111"
pn --tag nightly-20261113 --version 0.0.0-nightly.20261113 --sha "$GOODSHA" --assets "$ASSETS" --today 20261113
expect_rejected "an asset set built for another version is rejected" 'checksums|asset|missing|unexpected|version'

# ---- the happy path: tag absent, release absent ----------------------------------------------------
TAG="nightly-$TODAY"; VER="0.0.0-nightly.$TODAY"
newcase; runstd
if [ "$RC" -eq 0 ]; then ok "a fresh nightly publishes (exit 0)"; else bad "a fresh nightly publishes (exit 0)" "rc=$RC stderr=[$ERR]"; fi
n="$(nwrites)"
if [ "$n" -eq 2 ]; then ok "a fresh nightly makes exactly two write calls (the tag ref, the release)"; else bad "a fresh nightly makes exactly two write calls" "writes=$n [$(writes | tr '\n' ';')]"; fi
tl="$(grep -E '^api ' "$ST/calls" | grep -E '( -X | --method[= ]|-XPOST)POST|-X POST|--method POST|--method=POST' || true)"
if [ "$(printf '%s\n' "$tl" | grep -c .)" -eq 1 ] && printf '%s' "$tl" | grep -q 'repos/acme/widgets/git/refs\( \|$\)' \
   && printf '%s' "$tl" | grep -q "ref=refs/tags/$TAG\( \|$\)" && printf '%s' "$tl" | grep -q "sha=$GOODSHA\( \|$\)"; then
  ok "the tag is created with gh api -X POST repos/<repo>/git/refs -f ref=refs/tags/TAG -f sha=SHA"
else bad "the tag is created with gh api -X POST repos/<repo>/git/refs -f ref=refs/tags/TAG -f sha=SHA" "got [$tl]"; fi
# The reads happened (the stub answered them), so the intercept fired and the cases below are not vacuous.
if grep -E '^api ' "$ST/calls" | grep -v -E 'POST| -f ' | grep -q "tags/$TAG"; then ok "the tag ref was asked of the API before it was created"; else bad "the tag ref was asked of the API before it was created" "$(cat "$ST/calls")"; fi
if [ "$(lineno "^api .*tags/$TAG")" -lt "$(lineno 'POST')" ] 2>/dev/null; then ok "the tag is looked up before it is created"; else bad "the tag is looked up before it is created"; fi
grep -qE "^release view $TAG( |\$)" "$ST/calls" && ok "the release state was asked with gh release view TAG" || bad "the release state was asked with gh release view TAG" "$(cat "$ST/calls")"
if [ "$(lineno 'POST')" -lt "$(lineno '^release create')" ] 2>/dev/null; then ok "the tag exists before gh release create --verify-tag runs"; else bad "the tag must be created before the release"; fi

check_create() { # check_create TAG VERSION : sets CREATE_WHY (empty when the one create call is right)
  local tag="$1" ver="$2" line n toks=() pos=() flags=" " i t want got cn cwd d
  CREATE_WHY=""
  line="$(grep -E '^release create ' "$ST/calls")"; n="$(printf '%s\n' "$line" | grep -c .)"
  [ "$n" -eq 1 ] || { CREATE_WHY="want exactly one gh release create, got $n"; return; }
  read -ra toks <<<"$line"
  for ((i = 2; i < ${#toks[@]}; i++)); do
    t="${toks[$i]}"
    case "$t" in
      --title|--notes-file|--notes|-t|-F|-n) flags="$flags$t=${toks[$((i + 1))]:-} "; i=$((i + 1)) ;;
      -*) flags="$flags$t " ;;
      *) pos+=("$t") ;;
    esac
  done
  [ "${pos[0]:-}" = "$tag" ] || { CREATE_WHY="the first positional must be the tag $tag, got ${pos[0]:-nothing}"; return; }
  case "$flags" in *" --prerelease "*|*" --prerelease=true "*) ;; *) CREATE_WHY="--prerelease is missing: [$flags]"; return ;; esac
  case "$flags" in *" --verify-tag "*) ;; *) CREATE_WHY="--verify-tag is missing: [$flags]"; return ;; esac
  case "$flags" in *" --title=$tag "*) ;; *) CREATE_WHY="--title $tag is missing: [$flags]"; return ;; esac
  case "$flags" in *" --notes-file="*) ;; *) CREATE_WHY="--notes-file is missing: [$flags]"; return ;; esac
  case "$flags" in *" --draft"*|*" --generate-notes"*|*" --target"*) CREATE_WHY="a draft, generated notes or --target is not wanted: [$flags]"; return ;; esac
  want="$( { (cd "$ASSETS" && sed -E 's/^[0-9a-f]{64} [ *]//' checksums.txt); echo checksums.txt; } | sort )"
  got="$(printf '%s\n' "${pos[@]:1}" | sort)"
  [ "$want" = "$got" ] || { CREATE_WHY="the uploaded names differ from the derived set. want: $(printf '%s' "$want" | tr '\n' ' ') got: $(printf '%s' "$got" | tr '\n' ' ')"; return; }
  [ "$(printf '%s\n' "${pos[@]:1}" | sort | uniq -d | wc -l)" -eq 0 ] || { CREATE_WHY="an asset is named twice"; return; }
  case "$line" in *\**|*..*|*/*) ;; esac
  for t in "${pos[@]:1}"; do case "$t" in */*|*\**) CREATE_WHY="asset [$t] is not a bare name"; return ;; esac; done
  cn="$(grep -nE '^release create ' "$ST/calls" | head -1 | cut -d: -f1)"
  cwd="$(sed -n "${cn}p" "$ST/cwds")"; d="$(cd "$ASSETS" && pwd -P)"
  [ "$(cd "$cwd" 2>/dev/null && pwd -P)" = "$d" ] || { CREATE_WHY="gh release create must run from inside the assets directory ($d), ran in $cwd"; return; }
  [ -s "$ST/notes" ] || { CREATE_WHY="the notes file was empty or missing when gh release create ran"; return; }
  grep -q "$GOODSHA" "$ST/notes" || { CREATE_WHY="the notes do not name the commit"; return; }
  grep -qi 'nightly' "$ST/notes" || { CREATE_WHY="the notes do not say it is a nightly"; return; }
  grep -q 'checksums.txt' "$ST/notes" || { CREATE_WHY="the notes do not point at checksums.txt"; return; }
  : "$ver" "$got"
}
newcase; runstd; check_create "$TAG" "$VER"
if [ -z "$CREATE_WHY" ]; then ok "the release is created as a prerelease, --verify-tag, titled with the tag, exactly the listed assets and checksums.txt, from inside the assets directory, with notes naming the commit"
else bad "the release create call is exactly right" "$CREATE_WHY; calls: $(tr '\n' ';' < "$ST/calls")"; fi
if grep -E '^release list ' "$ST/calls" | grep -q -- '--limit 1000' && grep -E '^release list ' "$ST/calls" | grep -q 'tagName' \
   && grep -E '^release list ' "$ST/calls" | grep -q 'isPrerelease' && grep -E '^release list ' "$ST/calls" | grep -q 'isDraft'; then ok "the prune lists releases with --limit 1000 and the tagName, isPrerelease and isDraft fields"
else bad "the prune lists releases with --limit 1000 and tagName, isPrerelease, isDraft" "$(grep '^release list' "$ST/calls")"; fi
if [ "$(lineno '^release create')" -lt "$(lineno '^release list')" ] 2>/dev/null; then ok "the prune runs after the create"; else bad "the prune runs after the create"; fi
# The number-suffixed tag is the same call shape.
newcase "0.0.0-nightly.$TODAY.2"; pn --tag "nightly-$TODAY.2" --version "0.0.0-nightly.$TODAY.2" --sha "$GOODSHA" --assets "$ASSETS" --today "$TODAY"
check_create "nightly-$TODAY.2" "0.0.0-nightly.$TODAY.2"
if [ "$RC" -eq 0 ] && [ -z "$CREATE_WHY" ]; then ok "a numbered nightly (.2) publishes"; else bad "a numbered nightly (.2) publishes" "rc=$RC err=[$ERR] why=$CREATE_WHY"; fi

# A --keep-days that date cannot use fails before the first write, not after the release is published.
newcase; runstd --keep-days 99999999999999
if [ "$RC" -ne 0 ] && [ "$(nwrites)" -eq 0 ]; then ok "an unusable --keep-days fails with no write call"; else bad "an unusable --keep-days must fail before any write" "rc=$RC stderr=[$ERR] writes=$(nwrites) [$(writes | tr '\n' ';')]"; fi

# ---- a failed create: the tag this run made is removed, nothing else is ---------------------------------
# DELETE calls aimed at git refs, as the tag names they carry.
ref_deletes() { grep -E '^api .*(-X DELETE|--method[= ]DELETE)' "$ST/calls" | grep -oE 'git/refs/[^ ]*' ; }
expect_one_tag_delete() { # expect_one_tag_delete DESC TAG : exactly one DELETE, of refs/tags/TAG, after the failed create, exit 1 naming the create
  local desc="$1" tag="$2" cn dn nd
  cn="$(lineno '^release create')"; dn="$(lineno '(-X DELETE|--method[= ]DELETE)')"; nd="$(grep -cE '(-X DELETE|--method[= ]DELETE)' "$ST/calls")"
  if [ "$RC" -eq 1 ] && [ "$nd" -eq 1 ] && grep -qE "^api -X DELETE repos/acme/widgets/git/refs/tags/$tag\$" "$ST/calls" \
     && [ -n "$cn" ] && [ -n "$dn" ] && [ "$dn" -gt "$cn" ] && printf '%s' "$ERR" | grep -q '^publish-nightly: ' && printf '%s' "$ERR" | grep -qi 'create' \
     && ! grep -qE '^release (list|delete)' "$ST/calls"; then ok "$desc"
  else bad "$desc" "rc=$RC deletes=$nd stderr=[$ERR] calls=[$(tr '\n' ';' < "$ST/calls")]"; fi
}
expect_no_tag_delete() { # expect_no_tag_delete DESC : exit 1 naming the create failure, no DELETE, no prune
  local desc="$1"
  if [ "$RC" -eq 1 ] && ! grep -qE '(-X DELETE|--method[= ]DELETE)' "$ST/calls" && grep -qE '^release create' "$ST/calls" && printf '%s' "$ERR" | grep -q '^publish-nightly: ' \
     && printf '%s' "$ERR" | grep -qi 'create' && ! grep -qE '^release (list|delete)' "$ST/calls"; then ok "$desc"
  else bad "$desc" "rc=$RC stderr=[$ERR] calls=[$(tr '\n' ';' < "$ST/calls")]"; fi
}
newcase; touch "$ST/create_fail"; runstd
expect_one_tag_delete "a failed create after this run made the tag, with no release left, deletes exactly that tag ref" "$TAG"
grep -qE "^release view $TAG" "$ST/calls" && [ "$(lineno "^release view $TAG")" != "" ] && ok "the release state was read" || bad "the release state was never read"
vn="$(grep -nE "^release view $TAG" "$ST/calls" | tail -1 | cut -d: -f1)"; cn="$(lineno '^release create')"; dn="$(lineno '(-X DELETE|--method[= ]DELETE)')"
if [ -n "$vn" ] && [ "$vn" -gt "$cn" ] && [ "$vn" -lt "$dn" ] 2>/dev/null; then ok "the release is looked up again after the failed create and before the tag is deleted"; else bad "the release must be looked up again between the failed create and the tag delete" "view=$vn create=$cn delete=$dn"; fi
newcase "0.0.0-nightly.$TODAY.2"; touch "$ST/create_fail"
pn --tag "nightly-$TODAY.2" --version "0.0.0-nightly.$TODAY.2" --sha "$GOODSHA" --assets "$ASSETS" --today "$TODAY"
expect_one_tag_delete "a numbered tag is deleted the same way" "nightly-$TODAY.2"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; touch "$ST/create_fail"; runstd
expect_no_tag_delete "a failed create on a tag that already existed at SHA (reused) never deletes it"
newcase; touch "$ST/create_fail"; echo draft > "$ST/rel_after_failed_create"; runstd
expect_no_tag_delete "a failed create that left a draft keeps the tag (the re-run path handles the draft)"
newcase; touch "$ST/create_fail"; echo err > "$ST/rel_after_failed_create"; runstd
expect_no_tag_delete "a failed create followed by a failing release lookup keeps the tag (an error is not proof the release is absent)"
grep -qE "^release view $TAG" "$ST/calls" && [ "$(grep -cE "^release view $TAG" "$ST/calls")" -ge 2 ] && ok "the failing lookup after the failed create was actually made" || bad "the lookup after the failed create was never made" "$(cat "$ST/calls")"
newcase; touch "$ST/create_fail"; echo published > "$ST/rel_after_failed_create"; runstd
expect_no_tag_delete "a failed create after which a published release exists keeps the tag"
newcase; touch "$ST/create_fail" "$ST/ref_delete_fail"; runstd
if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep -q '^publish-nightly: ' && printf '%s' "$ERR" | grep -qi 'create' && printf '%s' "$ERR" | grep -qiE 'delet|remov|tag' \
   && [ "$(grep -cE '(-X DELETE|--method[= ]DELETE)' "$ST/calls")" -eq 1 ] && ! grep -qE '^release (list|delete)' "$ST/calls"; then ok "a failed tag removal after a failed create is reported beside the create failure, still exit 1"
else bad "a failed tag removal is reported beside the create failure" "rc=$RC stderr=[$ERR] calls=[$(tr '\n' ';' < "$ST/calls")]"; fi
# Whatever the case, no DELETE ever targets another ref.
for mode in plain reused draft deletefail viewerr published; do
  newcase; touch "$ST/create_fail"
  case "$mode" in reused) echo "sha:$GOODSHA" > "$ST/tag" ;; draft) echo draft > "$ST/rel_after_failed_create" ;; viewerr) echo err > "$ST/rel_after_failed_create" ;; published) echo published > "$ST/rel_after_failed_create" ;; deletefail) touch "$ST/ref_delete_fail" ;; esac
  runstd
  other="$(ref_deletes | grep -vxF "git/refs/tags/$TAG" || true)"
  if [ -z "$other" ]; then ok "[$mode] no ref other than refs/tags/$TAG is ever deleted"; else bad "[$mode] a DELETE targeted another ref" "$other"; fi
done
# A successful publish never deletes a tag.
newcase; runstd
if ! grep -qE '(-X DELETE|--method[= ]DELETE)' "$ST/calls" && [ "$RC" -eq 0 ]; then ok "a successful publish makes no ref DELETE"; else bad "a successful publish must make no ref DELETE" "rc=$RC calls=[$(tr '\n' ';' < "$ST/calls")]"; fi

# ---- the tag ref -----------------------------------------------------------------------------------
newcase; echo "sha:$GOODSHA" > "$ST/tag"; runstd
if [ "$RC" -eq 0 ] && [ "$(nwrites)" -eq 1 ] && grep -qE '^release create ' "$ST/calls" && ! grep -qE 'POST' "$ST/calls"; then ok "a tag already at SHA is reused: no tag write, the release is created"; else bad "a tag already at SHA is reused" "rc=$RC err=[$ERR] writes=[$(writes | tr '\n' ';')]"; fi
newcase; echo "sha:$OTHERSHA" > "$ST/tag"; runstd
if [ "$RC" -eq 1 ] && [ "$(nwrites)" -eq 0 ] && printf '%s' "$ERR" | grep -q '^publish-nightly: ' && printf '%s' "$ERR" | grep -q "$TAG"; then ok "a tag at another commit fails, naming the tag, with no write"; else bad "a tag at another commit fails with no write" "rc=$RC err=[$ERR] writes=[$(writes | tr '\n' ';')]"; fi
grep -qE "^api .*tags/$TAG" "$ST/calls" && ok "the tag at another commit was actually read (the stub answered)" || bad "the tag was never read" "$(cat "$ST/calls")"
newcase; echo err > "$ST/tag"; runstd
if [ "$RC" -eq 1 ] && [ "$(nwrites)" -eq 0 ] && printf '%s' "$ERR" | grep -q '^publish-nightly: '; then ok "a server error reading the tag fails: it is never read as absent, so no tag is created"; else bad "a server error reading the tag fails with no write" "rc=$RC err=[$ERR] writes=[$(writes | tr '\n' ';')]"; fi
newcase; echo err403 > "$ST/tag"; runstd
if [ "$RC" -eq 1 ] && [ "$(nwrites)" -eq 0 ]; then ok "a rate-limit error reading the tag fails with no write"; else bad "a rate-limit error reading the tag fails with no write" "rc=$RC err=[$ERR] writes=[$(writes | tr '\n' ';')]"; fi
newcase; touch "$ST/api_write_fail"; runstd
if [ "$RC" -ne 0 ] && ! grep -qE '^release create' "$ST/calls"; then ok "a failed tag creation stops before the release is created"; else bad "a failed tag creation stops before the release is created" "rc=$RC calls=[$(tr '\n' ';' < "$ST/calls")]"; fi

# ---- the release -----------------------------------------------------------------------------------
newcase; echo "sha:$GOODSHA" > "$ST/tag"; echo draft > "$ST/rel"; runstd
dl="$(grep -E '^release delete ' "$ST/calls")"
if [ "$RC" -eq 0 ] && [ "$(printf '%s\n' "$dl" | grep -c .)" -eq 1 ] && printf '%s' "$dl" | grep -q "^release delete $TAG --yes\$" \
   && [ "$(lineno '^release delete')" -lt "$(lineno '^release create')" ]; then ok "a draft (a failed earlier upload) is deleted with --yes only, never --cleanup-tag, then the release is created"
else bad "a draft is deleted with --yes only, then created" "rc=$RC err=[$ERR] calls=[$(tr '\n' ';' < "$ST/calls")]"; fi
check_create "$TAG" "$VER"; [ -z "$CREATE_WHY" ] && ok "the release recreated after a draft is the same exact create call" || bad "the release recreated after a draft is the same exact create call" "$CREATE_WHY"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; echo published > "$ST/rel"; runstd
if [ "$RC" -eq 1 ] && [ "$(nwrites)" -eq 0 ] && printf '%s' "$ERR" | grep -qiE 'immutable|published' && printf '%s' "$ERR" | grep -q '^publish-nightly: '; then ok "a published nightly fails (a nightly is immutable) with no write, no prune"; else bad "a published nightly fails with no write" "rc=$RC err=[$ERR] writes=[$(writes | tr '\n' ';')]"; fi
grep -qE "^release view $TAG" "$ST/calls" && ok "the published release was actually looked up" || bad "the release was never looked up" "$(cat "$ST/calls")"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; echo err > "$ST/rel"; runstd
if [ "$RC" -eq 1 ] && [ "$(nwrites)" -eq 0 ] && printf '%s' "$ERR" | grep -q '^publish-nightly: '; then ok "an API error reading the release fails: it is never read as absent, nothing is written"; else bad "an API error reading the release fails with no write" "rc=$RC err=[$ERR] writes=[$(writes | tr '\n' ';')]"; fi
newcase; echo "sha:$GOODSHA" > "$ST/tag"; touch "$ST/create_fail"; setlist "$TAG" "nightly-$(ago 200)"; runstd
if [ "$RC" -ne 0 ] && ! grep -qE '^release delete' "$ST/calls"; then ok "a failed create prunes nothing and fails the job"; else bad "a failed create prunes nothing and fails the job" "rc=$RC calls=[$(tr '\n' ';' < "$ST/calls")]"; fi

# ---- the prune -------------------------------------------------------------------------------------
# prune_deletes: the tags deleted after the create (prune), sorted, one line each; the prune flags are checked too.
prune_deletes() {
  local cn; cn="$(lineno '^release create')"
  awk -v c="${cn:-0}" 'NR > c && /^release delete /' "$ST/calls" | while read -r _ _ t rest; do
    case " $rest " in *" --yes "*) case " $rest " in *" --cleanup-tag "*) printf '%s\n' "$t"; continue ;; esac ;; esac; printf '%s(missing --yes --cleanup-tag)\n' "$t"
  done | sort
}
expect_pruned() { # expect_pruned DESC TAG... : exactly these were deleted by the prune
  local desc="$1"; shift
  local want got; want="$(printf '%s\n' "$@" | sed '/^$/d' | sort)"; got="$(prune_deletes)"
  if [ "$RC" -eq 0 ] && [ "$want" = "$got" ] && grep -qE '^release create' "$ST/calls" && grep -qE '^release list' "$ST/calls"; then ok "$desc"
  else bad "$desc" "rc=$RC err=[$ERR] want deleted=[$(printf '%s' "$want" | tr '\n' ' ')] got=[$(printf '%s' "$got" | tr '\n' ' ')]"; fi
}
old91="nightly-$(ago 91)"; old90="nightly-$(ago 90)"; old89="nightly-$(ago 89)"; old30="nightly-$(ago 30)"; old200="nightly-$(ago 200).4"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" "$old91" "$old90" "$old89" "$old30" "$old200"; runstd
expect_pruned "prune: a tag 91 days old goes, 90 days and under stay, the newest stays (default window 90 days)" "$old91" "$old200"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" "nightly-$(ago 11)" "nightly-$(ago 10)" "nightly-$(ago 5)"; runstd --keep-days 10
expect_pruned "prune: --keep-days 10 deletes 11 days old and keeps 10" "nightly-$(ago 11)"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" "nightly-$(ago 200)" "nightly-$(ago 400)"
mapfile -t A < <(std); pn "${A[@]}"
expect_pruned "prune: --today defaults to today in UTC" "nightly-$(ago 200)" "nightly-$(ago 400)"
# The newest candidate is never deleted, even past the window.
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG"; mapfile -t A < <(std); pn "${A[@]}" --today 20270601
expect_pruned "prune: the newest nightly is kept even when it is past the window"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" nightly-20261001; mapfile -t A < <(std); pn "${A[@]}" --today 20270601
expect_pruned "prune: only the newest is kept when every nightly is past the window" nightly-20261001
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist nightly-20250101; runstd
expect_pruned "prune: the newest candidate in the list is kept even when it is not the one just published"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist nightly-20250101 nightly-20250601:np; runstd
expect_pruned "prune: a newer non-prerelease does not make the older prerelease deletable (the newest candidate is a prerelease)"
# Date, then N, with the bare tag as 1.
newcase; echo "sha:$GOODSHA" > "$ST/tag"
setlist "nightly-20250101" "nightly-20250101.2" "nightly-20250101.10" "nightly-20250101.9" "nightly-20241231.30"
runstd
expect_pruned "prune: newest is by date then number, bare = 1, .10 above .9" "nightly-20250101" "nightly-20250101.2" "nightly-20250101.9" "nightly-20241231.30"
# Only published prereleases named nightly-D[.N] are ever touched.
newcase; echo "sha:$GOODSHA" > "$ST/tag"
setlist "$TAG" nightly-foo v0.1.0 nightly-2026111 nightly-20250103.0 nightly-20250104.x nightly-20250105.01 xnightly-20250106 nightly-20250107-extra NIGHTLY-20250108 \
  nightly-20250109:np nightly-20250110:dr v0.0.9:np nightly-20250112.2.3 "nightly-20250113"
runstd
expect_pruned "prune: never touches a non-matching name, a non-prerelease, a draft or a v* release; deletes the one old nightly among them" "nightly-20250113"
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" nightly-20250101:np nightly-20250102:dr nightly-20250103; runstd
expect_pruned "prune: a non-prerelease and a draft nightly-* are never deleted, a plain old prerelease is" nightly-20250103
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" nightly-20250101:np nightly-20250102:dr; runstd
expect_pruned "prune: nothing is deleted when only a non-prerelease and a draft are old"
# The age comes from the tag's date, not the release's creation time (the list says every release was created today).
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" "$old91"; runstd
expect_pruned "prune: the tag's date decides the age, not the creation time" "$old91"
# A delete failure fails the job.
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" "$old91" "nightly-$(ago 95)"; printf '%s\n' "$old91" > "$ST/delete_fail"; runstd
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q '^publish-nightly: '; then ok "a failed prune delete fails the job"; else bad "a failed prune delete fails the job" "rc=$RC err=[$ERR]"; fi
grep -q "^release delete $old91 " "$ST/calls" && ok "the failing delete was actually attempted" || bad "the failing delete was never attempted" "$(cat "$ST/calls")"
# Prune deletes are never repeated or aimed at the tag just published.
newcase; echo "sha:$GOODSHA" > "$ST/tag"; setlist "$TAG" "$old91"; runstd
if ! grep -qE "^release delete $TAG( |\$)" "$ST/calls"; then ok "the tag just published is never deleted"; else bad "the tag just published was deleted" "$(cat "$ST/calls")"; fi
# The draft cleanup is not a prune: a prune delete carries --cleanup-tag, the draft delete does not (checked above), and the
# token never reaches stdout or stderr.
newcase; echo "sha:$GOODSHA" > "$ST/tag"; runstd
if [ "$RC" -eq 0 ] && ! printf '%s%s' "$OUT" "$ERR" | grep -qF "$TOKEN_VAL" && ! grep -qF "$TOKEN_VAL" "$ST/calls"; then ok "the token value reaches neither stdout, stderr nor a gh argument"; else bad "the token value leaked, or the run failed" "rc=$RC $OUT $ERR"; fi

# ---- a nightly of a release candidate --------------------------------------------------------------
# X.Y.Z-rc.N.nightly.D[.N]: the tag is still nightly-D[.N].
for sfx in "$TODAY" "$TODAY.2"; do
  rv="0.1.0-rc.1.nightly.$sfx"
  newcase "$rv"
  if [ "$(grep -c -- "-v$rv" "$ASSETS/checksums.txt" 2>/dev/null)" -eq 5 ]; then ok "the $rv fixture holds the five x86-only assets"; else bad "the $rv fixture holds the five x86-only assets" "$(ls "$ASSETS")"; fi
  pn --tag "nightly-$sfx" --version "$rv" --sha "$GOODSHA" --assets "$ASSETS" --today "$TODAY"
  if [ "$RC" -eq 0 ] && [ "$(nwrites)" -eq 2 ]; then ok "an rc nightly ($rv) publishes"; else bad "an rc nightly ($rv) publishes" "rc=$RC stderr=[$ERR] writes=$(nwrites)"; fi
  check_create "nightly-$sfx" "$rv"
  if [ -z "$CREATE_WHY" ]; then ok "an rc nightly ($rv) is created with exactly its own asset set"; else bad "an rc nightly ($rv) is created with exactly its own asset set" "$CREATE_WHY"; fi
done
vcase "an rc version whose date differs from the tag's is rejected" nightly-20261112 0.1.0-rc.1.nightly.20261113
vcase "a numbered rc version on the bare tag is rejected" nightly-20261112 0.1.0-rc.1.nightly.20261112.2
vcase "a bare rc version on a numbered tag is rejected" nightly-20261112.2 0.1.0-rc.1.nightly.20261112
vcase "a different rc nightly number than the tag's is rejected" nightly-20261112.2 0.1.0-rc.1.nightly.20261112.3
for badrv in 0.1.0-rc.1-nightly.20261112 0.1.0-rc.01.nightly.20261112 0.1.0-rc.nightly.20261112 0.1.0-rc.1.2.nightly.20261112 0.1.0-beta.1.nightly.20261112 0.1.0-rc.1.nightly 0.1.0.rc.1.nightly.20261112; do
  vcase "the version $badrv is rejected" nightly-20261112 "$badrv"
done

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
