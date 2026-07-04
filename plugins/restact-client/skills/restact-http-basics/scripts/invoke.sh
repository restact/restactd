#!/usr/bin/env bash
# invoke.sh — invoke a REST/ACT verb with the curl details handled:
# `-g` (route patterns like {id} must not be glob-expanded), method-by-kind
# (function=GET, action=POST), input via body or ?input=, bearer auth,
# Idempotency-Key, and RFC 9457 problem+json decoding on failure.
#
#   invoke.sh <base-url> <route> [options]
#     <route>              e.g. docs:wordCount, docs/42:look, profiles/{id}:view
#     --post               action invoke (POST). Default is GET (function).
#     --input <string>     input payload (default: sent as the request body)
#     --input-file <file>  input payload from a file
#     --query              send --input via ?input= (URL-encoded) instead of body
#     --token <t>          bearer token (default: $RESTACT_TOKEN if set)
#     --accept <mime>      Accept header
#     --idempotency-key <k>
#     --header 'K: V'      extra header (repeatable)
#
# Prints the response body to stdout, the status to stderr. Exit: 0 on 2xx/3xx,
# 1 on 4xx/5xx (with a decoded problem+json explanation), 2 on usage error.
set -euo pipefail

usage() { grep '^#   ' "$0" | sed 's/^#   //' >&2; exit 2; }

[ $# -ge 2 ] || usage
BASE="${1%/}"; shift
ROUTE="$1"; shift

METHOD="GET"
INPUT=""
INPUT_SET=""
VIA_QUERY=""
TOKEN="${RESTACT_TOKEN:-}"
ACCEPT=""
IDEM_KEY=""
EXTRA_HEADERS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --post) METHOD="POST" ;;
    --input) INPUT="${2:?--input needs a value}"; INPUT_SET=1; shift ;;
    --input-file) INPUT="$(cat "${2:?--input-file needs a path}")"; INPUT_SET=1; shift ;;
    --query) VIA_QUERY=1 ;;
    --token) TOKEN="${2:?--token needs a value}"; shift ;;
    --accept) ACCEPT="${2:?--accept needs a value}"; shift ;;
    --idempotency-key) IDEM_KEY="${2:?--idempotency-key needs a value}"; shift ;;
    --header) EXTRA_HEADERS+=("${2:?--header needs a value}"); shift ;;
    *) echo "unknown option: $1" >&2; usage ;;
  esac
  shift
done

# Literal braces in bound-verb routes must reach the server percent-encoded.
ENC_ROUTE="${ROUTE//\{/%7B}"
ENC_ROUTE="${ENC_ROUTE//\}/%7D}"
URL="$BASE/v1/$ENC_ROUTE"

ARGS=(-gsS -X "$METHOD" -w $'\n%{http_code}\t%{content_type}' --max-time 120)
[ -n "$TOKEN" ] && ARGS+=(-H "Authorization: Bearer $TOKEN")
[ -n "$ACCEPT" ] && ARGS+=(-H "Accept: $ACCEPT")
[ -n "$IDEM_KEY" ] && ARGS+=(-H "Idempotency-Key: $IDEM_KEY")
for h in ${EXTRA_HEADERS[@]+"${EXTRA_HEADERS[@]}"}; do ARGS+=(-H "$h"); done

if [ -n "$INPUT_SET" ]; then
  if [ -n "$VIA_QUERY" ]; then
    [ "$METHOD" = "GET" ] || { echo "--query only makes sense for a GET (function) invoke" >&2; exit 2; }
    ARGS+=(-G --data-urlencode "input=$INPUT")
  else
    ARGS+=(--data-binary "$INPUT")
  fi
fi

out="$(curl "${ARGS[@]}" "$URL")"
meta="${out##*$'\n'}"
body="${out%$'\n'*}"
[ "$body" = "$out" ] && body=""
status="${meta%%$'\t'*}"
ctype="${meta#*$'\t'}"

printf '%s\n' "$body"
echo "status: $status" >&2

case "$status" in
  2??|3??) exit 0 ;;
esac

# Failure: decode problem+json if that's what came back.
case "$ctype" in
  *application/problem+json*)
    if command -v python3 >/dev/null 2>&1; then
      printf '%s' "$body" | python3 -c '
import json, sys
try:
    p = json.load(sys.stdin)
except Exception:
    sys.exit(0)
for k in ("title", "detail", "restact_code", "restact_verb"):
    if p.get(k):
        print(f"{k}: {p[k]}", file=sys.stderr)
'
    fi
    ;;
esac

case "$status" in
  401) echo "hint: unauthenticated — the server has auth configured; pass --token (see the restact-auth-tokens skill)" >&2 ;;
  403) echo "hint: forbidden — the verb/object policy denies this caller (or an undeclared capability/call edge)" >&2 ;;
  404) echo "hint: no such verb/object — check the route against discover.sh output" >&2 ;;
  405) echo "hint: method/taxonomy mismatch — functions are GET, actions are POST (add/remove --post)" >&2 ;;
  408) echo "hint: verb exceeded its wall-clock limit" >&2 ;;
  429) echo "hint: fuel budget or per-tenant quota exhausted" >&2 ;;
esac
exit 1
