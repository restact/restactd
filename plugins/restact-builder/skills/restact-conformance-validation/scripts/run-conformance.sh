#!/usr/bin/env bash
# run-conformance.sh — run the REST:ACT black-box conformance suite against a live server.
# Locates the restactd repo (which carries the `restact-conformance` crate), then runs
# `cargo run -p restact-conformance`, passing the base URL + optional token/fixtures through.
#
# The suite fetches the server's /.well-known/restact, asserts the mandatory core plus every
# OPTIONAL feature the server advertises, and SKIPs unadvertised features (not FAIL). Exit code
# is non-zero on any FAIL.
#
# Repo discovery order:
#   1. $RESTACT_REPO (must contain conformance/Cargo.toml)
#   2. walk up from the current directory looking for conformance/Cargo.toml
#   3. a cache clone at ${XDG_CACHE_HOME:-$HOME/.cache}/restact-conformance/restactd
#      (offered interactively; in a non-interactive shell it prints the clone command and exits)
#
# Env passed through to the suite:
#   RESTACT_BASE_URL            server under test (default http://127.0.0.1:8080); the base
#                               URL may carry a path prefix
#   RESTACT_CONFORMANCE_TOKEN   bearer the runner deploys fixtures with (required if the
#                               target host has auth configured)
#   RESTACT_TOKEN_ALICE / RESTACT_TOKEN_BOB   two distinct-subject bearers enabling the
#                               authorization checks (optional; unset -> those checks SKIP)
#   RESTACT_CONFORMANCE_NO_SETUP=1  assume conf:* fixtures are pre-deployed (skip setup)
#   RESTACT_FIX_DEMO / _WC / _NET / _HTTP / _OBJPROBE / _OBJPROBE_EVENT / _BYTES   fixture component paths (optional)
set -euo pipefail

CLONE_URL="https://github.com/stackumi/restactd"
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/restact-conformance/restactd"

has_conformance() { [ -f "$1/conformance/Cargo.toml" ]; }

find_repo_upward() {
	dir="$(pwd)"
	while :; do
		if has_conformance "$dir"; then
			printf '%s\n' "$dir"
			return 0
		fi
		[ "$dir" = "/" ] && return 1
		dir="$(dirname "$dir")"
	done
}

REPO=""
if [ -n "${RESTACT_REPO:-}" ]; then
	if has_conformance "$RESTACT_REPO"; then
		REPO="$RESTACT_REPO"
	else
		printf 'run-conformance: RESTACT_REPO=%s has no conformance/Cargo.toml\n' "$RESTACT_REPO" >&2
		exit 2
	fi
elif REPO="$(find_repo_upward)"; then
	:
elif has_conformance "$CACHE_DIR"; then
	REPO="$CACHE_DIR"
else
	# Not found anywhere — offer to clone (interactive only).
	if [ -t 0 ] && [ -t 1 ]; then
		printf 'restactd repo not found. Clone a shallow copy to %s? [y/N] ' "$CACHE_DIR"
		read -r reply
		case "$reply" in
		[yY] | [yY][eE][sS])
			command -v git >/dev/null 2>&1 || { printf 'run-conformance: git not installed\n' >&2; exit 1; }
			mkdir -p "$(dirname "$CACHE_DIR")"
			git clone --depth 1 "$CLONE_URL" "$CACHE_DIR"
			REPO="$CACHE_DIR"
			;;
		*)
			printf 'run-conformance: declined; set RESTACT_REPO to a checkout and re-run.\n' >&2
			exit 1
			;;
		esac
	else
		printf 'run-conformance: restactd repo not found and shell is non-interactive.\n' >&2
		printf 'Clone it and set RESTACT_REPO, e.g.:\n' >&2
		printf '  git clone --depth 1 %s %s\n' "$CLONE_URL" "$CACHE_DIR" >&2
		printf '  RESTACT_REPO=%s %s\n' "$CACHE_DIR" "$0" >&2
		exit 1
	fi
fi

command -v cargo >/dev/null 2>&1 || {
	printf 'run-conformance: cargo (Rust toolchain) is required to build the suite.\n' >&2
	exit 1
}

export RESTACT_BASE_URL="${RESTACT_BASE_URL:-http://127.0.0.1:8080}"

printf '==> conformance repo: %s\n' "$REPO"
printf '==> target server:    %s\n' "$RESTACT_BASE_URL"
if [ -n "${RESTACT_CONFORMANCE_TOKEN:-}" ]; then
	printf '==> setup auth:       bearer token set (fixture deploys authenticated)\n'
else
	printf '==> setup auth:       no token (fixture deploys are anonymous — fails on an authed host)\n'
fi
if [ -n "${RESTACT_TOKEN_ALICE:-}" ] && [ -n "${RESTACT_TOKEN_BOB:-}" ]; then
	printf '==> authz pair:       alice/bob tokens set (authorization checks enabled)\n'
else
	printf '==> authz pair:       unset (authorization checks will SKIP)\n'
fi
if [ "${RESTACT_CONFORMANCE_NO_SETUP:-}" = "1" ]; then
	printf '==> fixtures:         NO_SETUP=1 (assuming conf:* fixtures are pre-deployed)\n'
fi

# cargo run inherits the RESTACT_* env vars above. `--manifest-path` lets us run from anywhere
# without cd-ing (which would need a subshell). Anything after `--` would go to the suite binary.
exec cargo run --quiet --manifest-path "$REPO/Cargo.toml" -p restact-conformance
