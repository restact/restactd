#!/usr/bin/env bash
# Self-test of check-env-namespaces.py (restactd#589, ADR-0128 D2): a clean tree passes; each defect
# fires and names the offending variable.
#
# Interface the gate must keep: `python3 scripts/check-env-namespaces.py [REPO_ROOT]` reads the
# RESTACT_* names that appear as a WHOLE string literal ("RESTACT_FOO", as in env::var("RESTACT_FOO")
# or clap's env = "RESTACT_FOO") in every .rs file under REPO_ROOT/host/src (the host) and
# REPO_ROOT/cli (the client). Exit 0 when clean, 1 on a defect, with the variable name on stderr;
# 2 on a usage or layout error (a root with no host names would otherwise pass vacuously).
set -u
here="$(cd "$(dirname "$0")" && pwd)"
g="$here/check-env-namespaces.py"
t="$(mktemp -d "${TMPDIR:-/tmp}/check-env-namespaces-selftest.XXXXXX")"; trap 'rm -rf "$t"' EXIT
fail=0
bad() { echo "selftest: $1" >&2; fail=1; }

[ -f "$g" ] || { echo "selftest: $g does not exist yet" >&2; exit 1; }

mkdir -p "$t/host/src" "$t/cli/src"
host() { printf '%s\n' "$@" > "$t/host/src/main.rs"; }
cli()  { printf '%s\n' "$@" > "$t/cli/src/main.rs"; }
run()  { python3 "$g" "$t" 2>"$t/err" >"$t/out"; echo $?; }

# expect_fail LABEL VARIABLE: exit 1, and the variable named (so a crash cannot pass for a refusal).
expect_fail() {
  rc=$(run)
  [ "$rc" = 1 ] || bad "$1: wanted exit 1, got $rc"
  grep -q "$2" "$t/err" "$t/out" || bad "$1: output must name $2: $(cat "$t/err" "$t/out")"
}

host 'let a = std::env::var("RESTACT_BIND");' 'let b = std::env::var("RESTACT_MCP");'
cli  'let u = std::env::var("RESTACT_URL");' 'let l = std::env::var("RESTACT_MCP_LISTEN");' '#[arg(env = "RESTACT_TOKEN")] t: String,'
rc=$(run); [ "$rc" = 0 ] || bad "clean tree must pass, got $rc: $(cat "$t/err")"

# A name the client reads that the host also reads.
cli 'let u = std::env::var("RESTACT_URL");' 'let b = std::env::var("RESTACT_BIND");'
expect_fail "client reads a host name" RESTACT_BIND

# The host reading anything in the bridge's namespace, even a name the client does not read.
cli 'let u = std::env::var("RESTACT_URL");'
host 'let a = std::env::var("RESTACT_BIND");' 'let m = std::env::var("RESTACT_MCP_FACET_X");'
expect_fail "host reads RESTACT_MCP_*" RESTACT_MCP_FACET_X

# ...and the exact name RESTACT_MCP stays allowed, with a client RESTACT_MCP_* name beside it.
host 'let a = std::env::var("RESTACT_BIND");' 'let m = std::env::var("RESTACT_MCP");'
cli  'let l = std::env::var("RESTACT_MCP_LISTEN");'
rc=$(run); [ "$rc" = 0 ] || bad "exact RESTACT_MCP must stay allowed, got $rc: $(cat "$t/err")"

# Prose that merely mentions a name is not a read (a mock host's error text, a comment).
cli 'let m = "blob exceeds RESTACT_BIND";' '// see RESTACT_BIND' 'let u = std::env::var("RESTACT_URL");'
rc=$(run); [ "$rc" = 0 ] || bad "a mention inside prose must not count as a read, got $rc: $(cat "$t/err")"

# A client that also reads RESTACT_MCP itself collides with the host's exact name.
cli 'let m = std::env::var("RESTACT_MCP");'
expect_fail "client reads the host's RESTACT_MCP" RESTACT_MCP

# A root with no host names is a layout error, never a pass.
host 'fn main() {}'
cli  'let u = std::env::var("RESTACT_URL");'
rc=$(run); [ "$rc" = 2 ] || bad "no host names must exit 2, got $rc"

[ "$fail" -eq 0 ] && echo "check-env-namespaces-selftest: ok"
exit "$fail"
