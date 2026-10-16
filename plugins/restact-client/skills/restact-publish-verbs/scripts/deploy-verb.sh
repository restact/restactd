#!/usr/bin/env bash
# deploy-verb.sh — publish a verb (JavaScript / Python / wasm component) to a
# REST:ACT server, with the sharp edges handled: Content-Type by extension,
# brace encoding in routes, query-param assembly, shared-lib concatenation for
# script tiers, and status-code explanation (415/422/409/…).
#
#   deploy-verb.sh <base-url> <route> <source-file> [options]
#     <route>            e.g. docs:wordCount, rooms/{id}:look (braces auto-encoded)
#     --kind function|action   verb kind (default: action; functions are GET/pure)
#     --calls <a,b>      declared call graph (composition)
#     --produces <mime>  output media type (default application/octet-stream)
#     --lang <mime>      source language; default by extension:
#                        .js→text/javascript  .py→text/x-python  .wasm→application/wasm
#     --fuel <n> --mem-mb <n> --wall-ms <n>   requested limits (server-clamped)
#     --runs-as owner    setuid-style: run with the OWNER's authority (feature runs-as-owner)
#     --exec public|owner  set the new verb's execute policy only (ADR-0108: a new verb is
#                        born owner-only on a host advertising verb-private-default, so pass
#                        --exec public if anyone else must call it; ignored with --update)
#     --deny <cap>       withhold a declared gated capability: object|compose|event (repeatable)
#     --lib <file>       prepend a shared-library file to the source (script tiers
#                        only — there is no module system server-side; repeatable)
#     --token <t>        bearer token (default: $RESTACT_TOKEN if set)
#     --update           replace the code of an EXISTING verb (PUT …/code) instead
#                        of creating a route (POST /v1/modules)
#
# Exit: 0 on success (201/204/200), 1 on failure (with an explanation), 2 usage.
set -euo pipefail

usage() { grep '^#   ' "$0" | sed 's/^#   //' >&2; exit 2; }

[ $# -ge 3 ] || usage
BASE="${1%/}"; shift
ROUTE="$1"; shift
SRC="$1"; shift
[ -f "$SRC" ] || { echo "error: no such file: $SRC" >&2; exit 2; }

KIND="action"
CALLS=""
PRODUCES=""
LANG_MIME=""
FUEL=""
MEM_MB=""
WALL_MS=""
RUNS_AS=""
EXEC=""
DENIES=()
LIBS=()
TOKEN="${RESTACT_TOKEN:-}"
UPDATE=""

while [ $# -gt 0 ]; do
  case "$1" in
    --kind) KIND="${2:?--kind needs function|action}"; shift ;;
    --calls) CALLS="${2:?--calls needs a list}"; shift ;;
    --produces) PRODUCES="${2:?--produces needs a mime type}"; shift ;;
    --lang) LANG_MIME="${2:?--lang needs a mime type}"; shift ;;
    --fuel) FUEL="${2:?--fuel needs a number}"; shift ;;
    --mem-mb) MEM_MB="${2:?--mem-mb needs a number}"; shift ;;
    --wall-ms) WALL_MS="${2:?--wall-ms needs a number}"; shift ;;
    --runs-as) RUNS_AS="${2:?--runs-as needs owner|caller}"; shift ;;
    --exec) EXEC="${2:?--exec needs public|owner}"; shift ;;
    --deny) DENIES+=("${2:?--deny needs object|compose|event}"); shift ;;
    --lib) LIBS+=("${2:?--lib needs a path}"); shift ;;
    --token) TOKEN="${2:?--token needs a value}"; shift ;;
    --update) UPDATE=1 ;;
    *) echo "unknown option: $1" >&2; usage ;;
  esac
  shift
done

case "$KIND" in function|action) ;; *) echo "error: --kind must be function or action" >&2; exit 2 ;; esac

if [ -z "$LANG_MIME" ]; then
  case "$SRC" in
    *.js|*.mjs) LANG_MIME="text/javascript" ;;
    *.py) LANG_MIME="text/x-python" ;;
    *.wasm) LANG_MIME="application/wasm" ;;
    *) echo "error: cannot infer language from '$SRC' — pass --lang <mime>" >&2; exit 2 ;;
  esac
fi

if [ ${#LIBS[@]} -gt 0 ] && [ "$LANG_MIME" = "application/wasm" ]; then
  echo "error: --lib is for script tiers only (a wasm component is a single artifact)" >&2
  exit 2
fi

# Assemble the body: shared libs are concatenated BEFORE the source (script
# tiers have no import/module system server-side).
TMP=""
# shellcheck disable=SC2317,SC2329  # invoked via the EXIT trap (2317 = pre-0.10 shellcheck)
cleanup() { [ -z "$TMP" ] || rm -f "$TMP"; }
trap cleanup EXIT
BODY_PATH="$SRC"
if [ ${#LIBS[@]} -gt 0 ]; then
  TMP="$(mktemp)"
  for lib in "${LIBS[@]}"; do
    [ -f "$lib" ] || { echo "error: no such lib: $lib" >&2; exit 2; }
    cat "$lib" >>"$TMP"
    printf '\n' >>"$TMP"
  done
  cat "$SRC" >>"$TMP"
  BODY_PATH="$TMP"
fi

ENC_ROUTE="${ROUTE//\{/%7B}"
ENC_ROUTE="${ENC_ROUTE//\}/%7D}"

ARGS=(-gsS -w $'\n%{http_code}' --max-time 120 -H "Content-Type: $LANG_MIME" --data-binary "@$BODY_PATH")
[ -n "$TOKEN" ] && ARGS+=(-H "Authorization: Bearer $TOKEN")

if [ -n "$UPDATE" ]; then
  URL="$BASE/v1/$ENC_ROUTE/code"
  ARGS+=(-X PUT)
else
  Q="verb=$ENC_ROUTE&kind=$KIND"
  [ "$LANG_MIME" != "application/wasm" ] && Q="$Q&lang=$LANG_MIME"
  [ -n "$CALLS" ] && Q="$Q&calls=$CALLS"
  [ -n "$PRODUCES" ] && Q="$Q&produces=$PRODUCES"
  [ -n "$FUEL" ] && Q="$Q&fuel=$FUEL"
  [ -n "$MEM_MB" ] && Q="$Q&mem_mb=$MEM_MB"
  [ -n "$WALL_MS" ] && Q="$Q&wall_ms=$WALL_MS"
  [ -n "$RUNS_AS" ] && Q="$Q&runs_as=$RUNS_AS"
  [ -n "$EXEC" ] && Q="$Q&exec=$EXEC"
  for d in ${DENIES[@]+"${DENIES[@]}"}; do Q="$Q&$d=deny"; done
  URL="$BASE/v1/modules?$Q"
  ARGS+=(-X POST)
fi

out="$(curl "${ARGS[@]}" "$URL")"
status="${out##*$'\n'}"
body="${out%$'\n'*}"
[ "$body" = "$out" ] && body=""

case "$status" in
  200|201|204)
    if [ -n "$UPDATE" ]; then
      echo "ok ($status): replaced code of $ROUTE"
    else
      echo "ok ($status): deployed $ROUTE ($KIND, $LANG_MIME)"
    fi
    exit 0
    ;;
esac

echo "deploy failed: HTTP $status" >&2
[ -n "$body" ] && printf '%s\n' "$body" >&2
case "$status" in
  400) echo "hint: bad parameter — check kind/calls/runs_as values, mem_mb bounds, or a function declaring an action call" >&2 ;;
  401) echo "hint: auth is configured and deploying is a mutation — pass --token (restact-auth-tokens skill)" >&2 ;;
  403) echo "hint: not the verb's owner, or the wasm imports a disallowed interface (restact_code: disallowed-import)" >&2 ;;
  404) [ -n "$UPDATE" ] && echo "hint: no such verb route — deploy without --update first" >&2 ;;
  409) echo "hint: strict object binding — the target object must exist and be owned by you: PUT /v1/<obj> first, then deploy" >&2 ;;
  413) echo "hint: module/source too large for this server" >&2 ;;
  415) echo "hint: this server has no runner for $LANG_MIME — check service.acceptedSourceLanguages (discover.sh)" >&2 ;;
  422) echo "hint: the source failed the deploy-time parse (invalid-source) — the body above names the syntax error" >&2 ;;
esac
exit 1
