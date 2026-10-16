#!/usr/bin/env bash
# preflight.sh — verify a live REST:ACT host advertises the features and source languages an
# application needs, BEFORE seeding it. Fetches /.well-known/restact, parses
# .service.features[] and .service.acceptedSourceLanguages[], prints an OK/MISSING table, and
# exits non-zero listing every missing requirement. Model: moo-code seed.sh's fail-fast
# feature loop, generalized.
#
# Usage:
#   preflight.sh <base-url> [--require <feature>]... [--require-lang <mime>]...
#
# Examples:
#   preflight.sh http://127.0.0.1:8080                       # just print what's advertised
#   preflight.sh http://127.0.0.1:8080 --require schedules --require runs-as-owner
#   preflight.sh http://127.0.0.1:8080 --require-lang text/javascript --require-lang text/x-python
#
# Dependency-light: curl, plus jq OR python3 OR a grep fallback (in that preference order).
# Portable macOS/Linux (no GNU-only flags). Exit codes: 0 all present, 1 something missing or
# host unreachable, 2 usage error.
set -euo pipefail

usage() {
	cat >&2 <<'EOF'
Usage: preflight.sh <base-url> [--require <feature>]... [--require-lang <mime>]...
  <base-url>          e.g. http://127.0.0.1:8080 (no trailing /v1)
  --require <f>       a feature token that must appear in service.features (repeatable)
  --require-lang <m>  a source MIME that must appear in service.acceptedSourceLanguages
                      (e.g. text/javascript, text/x-python; repeatable)
EOF
}

BASE=""
REQ_FEATURES=()
REQ_LANGS=()

while [ "$#" -gt 0 ]; do
	case "$1" in
	--require)
		shift
		[ "$#" -gt 0 ] || {
			printf 'preflight: --require needs a value\n' >&2
			exit 2
		}
		REQ_FEATURES+=("$1")
		;;
	--require-lang)
		shift
		[ "$#" -gt 0 ] || {
			printf 'preflight: --require-lang needs a value\n' >&2
			exit 2
		}
		REQ_LANGS+=("$1")
		;;
	-h | --help)
		usage
		exit 0
		;;
	-*)
		printf 'preflight: unknown option %s\n' "$1" >&2
		usage
		exit 2
		;;
	*)
		if [ -z "$BASE" ]; then
			BASE="$1"
		else
			printf 'preflight: unexpected argument %s\n' "$1" >&2
			exit 2
		fi
		;;
	esac
	shift
done

[ -n "$BASE" ] || {
	usage
	exit 2
}
BASE="${BASE%/}" # strip a trailing slash

DOC=""
if ! DOC="$(curl -fsS "$BASE/.well-known/restact")"; then
	printf 'preflight: cannot fetch %s/.well-known/restact (is the host up?)\n' "$BASE" >&2
	exit 1
fi

# extract <key> — print the newline-separated string values of service.<key>[].
extract() {
	key="$1"
	if command -v jq >/dev/null 2>&1; then
		printf '%s' "$DOC" | jq -r --arg k "$key" '.service[$k][]? // empty'
	elif command -v python3 >/dev/null 2>&1; then
		printf '%s' "$DOC" | python3 -c '
import sys, json
d = json.load(sys.stdin)
for x in d.get("service", {}).get(sys.argv[1], []):
    print(x)
' "$key"
	else
		# Fallback: no jq/python3. Pull the "<key>": [ ... ] array and split quoted strings.
		# The first quoted token in each match is the key name itself, so drop line 1.
		printf '%s' "$DOC" |
			tr -d '\n' |
			grep -oE "\"$key\"[[:space:]]*:[[:space:]]*\[[^]]*\]" |
			grep -oE '"[^"]*"' |
			tr -d '"' |
			tail -n +2
	fi
}

ADVERTISED_FEATURES="$(extract features || true)"
ADVERTISED_LANGS="$(extract acceptedSourceLanguages || true)"

# has <needle> <newline-list>
has() { printf '%s\n' "$2" | grep -qxF -- "$1"; }

printf '\nHost: %s\n' "$BASE"
printf '  advertised features (%s): %s\n' \
	"$(printf '%s\n' "$ADVERTISED_FEATURES" | grep -c . || true)" \
	"$(printf '%s' "$ADVERTISED_FEATURES" | tr '\n' ' ')"
printf '  accepted source languages: %s\n\n' \
	"$(printf '%s' "$ADVERTISED_LANGS" | tr '\n' ' ')"

missing=0
n_req=$((${#REQ_FEATURES[@]} + ${#REQ_LANGS[@]}))
if [ "$n_req" -eq 0 ]; then
	printf 'No requirements given — probe only. Re-run with --require/--require-lang to gate.\n'
	exit 0
fi

printf '%-30s %-8s %s\n' "REQUIREMENT" "KIND" "STATUS"
printf '%-30s %-8s %s\n' "------------------------------" "--------" "-------"

if [ "${#REQ_FEATURES[@]}" -gt 0 ]; then
	for f in "${REQ_FEATURES[@]}"; do
		if has "$f" "$ADVERTISED_FEATURES"; then
			printf '%-30s %-8s %s\n' "$f" "feature" "OK"
		else
			printf '%-30s %-8s %s\n' "$f" "feature" "MISSING"
			missing=$((missing + 1))
		fi
	done
fi

if [ "${#REQ_LANGS[@]}" -gt 0 ]; then
	for m in "${REQ_LANGS[@]}"; do
		if has "$m" "$ADVERTISED_LANGS"; then
			printf '%-30s %-8s %s\n' "$m" "lang" "OK"
		else
			printf '%-30s %-8s %s\n' "$m" "lang" "MISSING"
			missing=$((missing + 1))
		fi
	done
fi

if [ "$missing" -gt 0 ]; then
	printf '\npreflight: %s requirement(s) MISSING — the host cannot run this application.\n' "$missing" >&2
	printf 'A missing feature means the host was built/configured without it; a missing language\n' >&2
	printf 'means no runner is installed (a PUT of that source type returns 415). See\n' >&2
	printf 'restact-host-config-deploy to enable them.\n' >&2
	exit 1
fi

printf '\npreflight: all requirements satisfied.\n'
