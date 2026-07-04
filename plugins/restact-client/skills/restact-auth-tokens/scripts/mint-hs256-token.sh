#!/usr/bin/env bash
# mint-hs256-token.sh — mint an HS256 bearer JWT for a REST/ACT server that uses
# shared-secret auth (RESTACT_JWT_SECRET). Needs only openssl + coreutils.
#
#   mint-hs256-token.sh --sub <subject> [options]
#     --secret <s>    HMAC secret (default: $RESTACT_JWT_SECRET)
#     --role <r>      repeatable → `roles` claim (JSON array) → `role:<r>` matcher
#     --group <g>     repeatable → `groups` claim (JSON array) → `group:<g>` matcher
#     --scope <s>     repeatable → `scope` claim (space-joined) → `scope:<s>` matcher
#     --claim <k=v>   repeatable → scalar string claim → `claim:<k>=<v>` matcher
#     --ttl <secs>    expiry from now (default 3600)
#
# Prints the JWT to stdout. Only works when YOU know the server's secret (your
# own/dev server). For OIDC-verified servers, get a token from the IdP instead.
set -euo pipefail

SUB=""
SECRET="${RESTACT_JWT_SECRET:-}"
TTL=3600
ROLES=()
GROUPS_=()
SCOPES=()
CLAIMS=()

usage() { grep '^#   ' "$0" | sed 's/^#   //' >&2; exit 2; }

while [ $# -gt 0 ]; do
  case "$1" in
    --sub) SUB="${2:?--sub needs a value}"; shift ;;
    --secret) SECRET="${2:?--secret needs a value}"; shift ;;
    --role) ROLES+=("${2:?--role needs a value}"); shift ;;
    --group) GROUPS_+=("${2:?--group needs a value}"); shift ;;
    --scope) SCOPES+=("${2:?--scope needs a value}"); shift ;;
    --claim) CLAIMS+=("${2:?--claim needs k=v}"); shift ;;
    --ttl) TTL="${2:?--ttl needs seconds}"; shift ;;
    *) echo "unknown option: $1" >&2; usage ;;
  esac
  shift
done

[ -n "$SUB" ] || { echo "error: --sub is required" >&2; usage; }
[ -n "$SECRET" ] || { echo "error: no secret — pass --secret or set RESTACT_JWT_SECRET" >&2; exit 2; }

# Keep JSON assembly safe without a JSON library: refuse metacharacters.
check_plain() {
  case "$1" in
    *'"'*|*"\\"*)
      echo "error: value may not contain quotes or backslashes: $1" >&2
      exit 2
      ;;
  esac
}
check_plain "$SUB"

json_str_array() {
  # json_str_array v1 v2 … -> ["v1","v2",…]
  local out="" v
  for v in "$@"; do
    check_plain "$v"
    out="$out,\"$v\""
  done
  printf '[%s]' "${out#,}"
}

EXP=$(($(date +%s) + TTL))
claims="{\"sub\":\"$SUB\",\"exp\":$EXP"
if [ ${#ROLES[@]} -gt 0 ]; then
  claims="$claims,\"roles\":$(json_str_array "${ROLES[@]}")"
fi
if [ ${#GROUPS_[@]} -gt 0 ]; then
  claims="$claims,\"groups\":$(json_str_array "${GROUPS_[@]}")"
fi
if [ ${#SCOPES[@]} -gt 0 ]; then
  scope_joined="${SCOPES[*]}"
  check_plain "$scope_joined"
  claims="$claims,\"scope\":\"$scope_joined\""
fi
for kv in ${CLAIMS[@]+"${CLAIMS[@]}"}; do
  k="${kv%%=*}"
  v="${kv#*=}"
  if [ -z "$k" ] || [ "$k" = "$kv" ]; then
    echo "error: --claim needs k=v: $kv" >&2
    exit 2
  fi
  check_plain "$k"; check_plain "$v"
  claims="$claims,\"$k\":\"$v\""
done
claims="$claims}"

b64url() { openssl base64 | tr -d '\n=' | tr '+/' '-_'; }

header='{"alg":"HS256","typ":"JWT"}'
h="$(printf '%s' "$header" | b64url)"
p="$(printf '%s' "$claims" | b64url)"
s="$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)"

printf '%s.%s.%s\n' "$h" "$p" "$s"
