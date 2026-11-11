#!/usr/bin/env bash
# watch-operation.sh — poll a REST:ACT async operation until it settles.
#
#   watch-operation.sh <base-url> <operation> [options]
#     <operation>        the 202 Location header exactly as received (a path such as
#                        /restact/operations/<id> already carries the server's prefix, or a
#                        full URL), `operations/<id>`, or a bare operation id
#     <base-url>         the server's base URL; it may carry a path prefix
#     --token <t>        bearer token (default: $RESTACT_TOKEN if set); sent only to the
#                        base URL's own origin
#     --timeout <secs>   give up after this long (default 120)
#     --interval <secs>  poll interval (default 2)
#
# Prints the final operation JSON to stdout.
# Exit: 0 done+result, 1 done+error, 2 timeout/unreachable, 3 usage.
set -euo pipefail

[ $# -ge 2 ] || { echo "usage: watch-operation.sh <base-url> <operation> [--token t] [--timeout s] [--interval s]" >&2; exit 3; }
BASE="${1%/}"; shift
OP="$1"; shift

TOKEN="${RESTACT_TOKEN:-}"
TIMEOUT=120
INTERVAL=2
while [ $# -gt 0 ]; do
  case "$1" in
    --token) TOKEN="${2:?}"; shift ;;
    --timeout) TIMEOUT="${2:?}"; shift ;;
    --interval) INTERVAL="${2:?}"; shift ;;
    *) echo "unknown option: $1" >&2; exit 3 ;;
  esac
  shift
done

# The operand is one of four forms; this script never sees the request URL, so it cannot
# resolve a relative reference (./x, ../x) and refuses one rather than guess:
#   an absolute URL            used as given
#   a path starting with /     replaces the path of the base URL (RFC 3986 section 5), so the
#                              prefix the server wrote is kept and the origin's root is not tried
#   a bare operation id        <base>/operations/<id>
#   operations/<id>            joined to the base as text (base-relative by definition)
origin_of() { printf '%s\n' "$1" | sed -E 's#^([A-Za-z][A-Za-z0-9+.-]*://[^/?\#]*).*#\1#' | tr '[:upper:]' '[:lower:]'; }
case "$BASE" in
  http://*|https://*) ;;
  *) echo "error: <base-url> must start with http:// or https:// (got '$BASE')" >&2; exit 3 ;;
esac
BASE_ORIGIN="$(origin_of "$BASE")"
ID_RE='[A-Za-z0-9_~-][A-Za-z0-9._~-]*'
if [[ "$OP" =~ ^https?:// ]]; then URL="$OP"
elif [[ "$OP" =~ ^/[^/] ]]; then URL="$BASE_ORIGIN$OP"
elif [[ "$OP" =~ ^operations/$ID_RE$ ]]; then URL="$BASE/$OP"
elif [[ "$OP" =~ ^$ID_RE$ ]]; then URL="$BASE/operations/$OP"
else
  echo "error: cannot resolve '$OP' without the request URL; pass the absolute Location, or the path from it" >&2
  exit 3
fi

ARGS=(-gsS --max-time 30)
# The token goes only to the server it was issued for, never to another origin a Location names.
if [ -n "$TOKEN" ] && [ "$(origin_of "$URL")" = "$BASE_ORIGIN" ]; then
  ARGS+=(-H "Authorization: Bearer $TOKEN")
fi

deadline=$(($(date +%s) + TIMEOUT))
while :; do
  if ! body="$(curl "${ARGS[@]}" "$URL")"; then
    echo "error: cannot reach $URL (operations are owner-scoped: a foreign/anonymous token sees 404)" >&2
    exit 2
  fi
  case "$body" in
    *'"done":true'*|*'"done": true'*)
      printf '%s\n' "$body"
      case "$body" in
        *'"error"'*) echo "operation finished with an error" >&2; exit 1 ;;
        *) exit 0 ;;
      esac
      ;;
  esac
  if [ "$(date +%s)" -ge "$deadline" ]; then
    printf '%s\n' "$body"
    echo "timeout: operation not done after ${TIMEOUT}s (DELETE $URL cancels it)" >&2
    exit 2
  fi
  sleep "$INTERVAL"
done
