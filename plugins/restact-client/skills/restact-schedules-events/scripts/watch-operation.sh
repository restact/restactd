#!/usr/bin/env bash
# watch-operation.sh — poll a REST/ACT async operation until it settles.
#
#   watch-operation.sh <base-url> <operation> [options]
#     <operation>        an id, `/operations/<id>` path, or full URL
#                        (i.e. whatever the 202 Location header gave you)
#     --token <t>        bearer token (default: $RESTACT_TOKEN if set)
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

case "$OP" in
  http://*|https://*) URL="$OP" ;;
  /operations/*) URL="$BASE$OP" ;;
  operations/*) URL="$BASE/$OP" ;;
  *) URL="$BASE/operations/$OP" ;;
esac

ARGS=(-gsS --max-time 30)
[ -n "$TOKEN" ] && ARGS+=(-H "Authorization: Bearer $TOKEN")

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
