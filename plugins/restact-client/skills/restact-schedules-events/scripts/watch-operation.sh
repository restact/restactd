#!/usr/bin/env bash
# watch-operation.sh — poll a REST:ACT async operation until it settles.
#
#   watch-operation.sh <base-url> <operation> [options]
#     <operation>        the 202 Location header exactly as received (a path such as
#                        /restact/operations/<id> already carries the server's prefix, or a
#                        full URL), or a bare operation id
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

# A Location is a URI reference: resolve it against the request URL (RFC 3986 section 5),
# not by joining text. A path starting with / replaces the path of the base, so the prefix
# is the server's to write; an absolute URL is used as given.
origin_of() { printf '%s\n' "$1" | sed -E 's#^([A-Za-z][A-Za-z0-9+.-]*://[^/?\#]*).*#\1#' | tr '[:upper:]' '[:lower:]'; }
BASE_ORIGIN="$(origin_of "$BASE")"
case "$OP" in
  http://*|https://*) URL="$OP" ;;
  //*) URL="${BASE%%://*}:$OP" ;;
  /*) URL="$BASE_ORIGIN$OP" ;;
  operations/*) URL="$BASE/$OP" ;;
  *) URL="$BASE/operations/$OP" ;;
esac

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
