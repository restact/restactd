#!/usr/bin/env bash
# Fails when a suite run by scripts/ci/lanes.txt builds a guest outside the RESTACT_GUESTS_PREBUILT
# guard (restact#1234): a lane's rebuild exposes a core module to a lane reading the same .wasm.
# Scanned: the lanes.txt commands, every suite they name, cli/scripts/mcp/*.sh, scripts/lib/*.sh and any file those
# source. Comments are stripped and backslash continuations joined first. A build line is allowed only if it, or the
# non-comment line before it, names guests_prebuilt; the build_guest function in scripts/lib/test-host.sh is exempt.
# shellcheck disable=SC2013  # file lists have no spaces
# Not caught: a build through variable indirection (`$CC build`). Usage: check-guests-prebuilt.sh [REPO_ROOT].
ROOT="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
cd "$ROOT" || exit 2
T="$(mktemp -d "${TMPDIR:-/tmp}/guests-prebuilt.XXXXXX")" || exit 2
trap 'rm -rf "$T"' EXIT

CMDW='(^|[;&|{!]|\([[:space:]]|then|elif|else|do)[[:space:]]*(![[:space:]]*)?'
PAT="cargo[[:space:]]+component[[:space:]]+build|cargo[[:space:]]+build[^|;&]*--target[ =]wasm32|${CMDW}\"?[^[:space:];&|()]*/?build-(examples|js-runner|py-runner)\\.sh|bash[[:space:]]+[^[:space:];&|()]*build-(examples|js-runner|py-runner)\\.sh|make[^|;&]*[[:space:]](build-all|build-examples|build-runners|build-js-runner|build-py-runner)([[:space:]]|\$)"

# scan LABEL FILE : print offending lines
scan() {
  awk '{ if (sub(/\\$/, "")) { buf = buf $0 " "; next } print buf $0; buf = "" }' "$2" \
    | sed -E 's/(^|[[:space:]])#.*$/\1/' \
    | PAT="$PAT" LABEL="$1" awk '
        BEGIN { pat = ENVIRON["PAT"] }
        /^[[:space:]]*(echo|say|printf) / { n++; next }
        { n++ }
        $0 ~ pat && $0 !~ /guests_prebuilt/ && prev !~ /guests_prebuilt/ { printf "%s:%d: %s\n", ENVIRON["LABEL"], n, $0 }
        $0 !~ /^[[:space:]]*$/ { prev = $0 }'
}

sed -nE 's/^[^#|]*\|[^|]*\|//p' scripts/ci/lanes.txt >"$T/lanes-cmds"
{ grep -oE '(\./)?scripts/[A-Za-z0-9_./-]+\.sh' "$T/lanes-cmds"; ls cli/scripts/mcp/*.sh scripts/lib/*.sh 2>/dev/null; } | sed 's|^\./||' | sort -u >"$T/files"
# pull in sourced helpers, to a fixed point
while :; do
  before="$(wc -l <"$T/files")"
  for f in $(cat "$T/files"); do
    [ -f "$f" ] || continue
    for b in $(sed -nE 's/^[[:space:]]*(\.|source)[[:space:]]+[^#;]*[/"]([A-Za-z0-9_.-]+\.sh).*/\2/p' "$f"); do
      for d in scripts scripts/lib cli/scripts/mcp; do [ -f "$d/$b" ] && echo "$d/$b" >>"$T/files"; done
    done
  done
  sort -u "$T/files" -o "$T/files"
  [ "$(wc -l <"$T/files")" = "$before" ] && break
done

hits="$(scan "scripts/ci/lanes.txt" "$T/lanes-cmds")"
for f in $(cat "$T/files"); do
  [ -f "$f" ] || continue
  src="$f"
  if [ "$f" = scripts/lib/test-host.sh ]; then
    awk '/^build_guest\(\) \{/ { skip = 1 } !skip { print } skip && /^\}/ { skip = 0 }' "$f" >"$T/th.sh"; src="$T/th.sh"
  fi
  hits="$hits$(scan "$f" "$src")"$'\n'
done
hits="$(printf '%s' "$hits" | sed '/^$/d')"
if [ -n "$hits" ]; then printf '%s\n' "$hits"; echo "FAIL: a lane suite builds a guest outside build_guest/guests_prebuilt (restact#1234)" >&2; exit 1; fi
echo "ok   no lane suite builds a guest outside the guests_prebuilt guard"
