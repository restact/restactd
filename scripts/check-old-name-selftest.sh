#!/usr/bin/env bash
# Contract test for `make check-old-name` and the retired `restact-mcp` BINARY name (restact#486, T9).
#
# The bridge is the `restact mcp` subcommand; no shell or JSON file may launch, build or install a binary
# named `restact-mcp`. What stays allowed: the MCP serverInfo string `"restact-mcp"`, the `restact-mcp:`
# resource URI scheme, the `restact-mcp-blackbox` client name, and the RESTACT_MCP_* environment names.
# Other file types (Markdown, ADRs, the CHANGELOG) may name the old binary in prose.
#
# Each row adds one throwaway file to a TEMPORARY git index (GIT_INDEX_FILE), so the repository's own
# index is never touched, writes it into the working tree, runs the real gate, and removes it again.
# The unmodified tree must pass first, or every "fails" row below would prove nothing.
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root" || exit 1
tmpidx="$(mktemp -u "${TMPDIR:-/tmp}/old-name-index.XXXXXX")"
fixture_dir="scripts"
made=()
cleanup() { for f in "${made[@]}"; do rm -f "$root/$f"; done; rm -f "$tmpidx"; }
trap cleanup EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

# gate <name> <content>: stage <name> in a temporary index, run the real gate, set RC and OUT.
gate() {
  local name="$fixture_dir/$1" content="$2"
  printf '%s\n' "$content" > "$root/$name"; made+=("$name")
  GIT_INDEX_FILE="$tmpidx" git read-tree HEAD || { echo "cannot read HEAD into a temporary index"; exit 2; }
  GIT_INDEX_FILE="$tmpidx" git update-index --add -- "$name" || { echo "cannot stage $name"; exit 2; }
  OUT="$(GIT_INDEX_FILE="$tmpidx" make --no-print-directory check-old-name 2>&1)"; RC=$?
  rm -f "$root/$name"
}
fails() { # fails <label> <name> <content>
  gate "$2" "$3"
  if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -q "$2"; then ok "$1: refused, and the output names the file"
  else bad "$1: wanted the gate to fail naming $2; rc=$RC out: $(printf '%s' "$OUT" | tail -3 | tr '\n' '|' | head -c 300)"; fi
}
passes() { # passes <label> <name> <content>
  gate "$2" "$3"
  [ "$RC" -eq 0 ] && ok "$1: allowed" || bad "$1: wanted the gate to pass; rc=$RC out: $(printf '%s' "$OUT" | tail -3 | tr '\n' '|' | head -c 300)"
}

# Baseline: the real tree passes (a gate that fails on a clean tree makes every row below vacuous).
GIT_INDEX_FILE="$tmpidx" git read-tree HEAD
OUT="$(GIT_INDEX_FILE="$tmpidx" make --no-print-directory check-old-name 2>&1)"; RC=$?
[ "$RC" -eq 0 ] && ok "baseline: the unmodified tree passes" || bad "baseline: the unmodified tree fails: $(printf '%s' "$OUT" | tail -3 | tr '\n' '|' | head -c 300)"

# The rebrand tool's own unit self-test runs inside the gate, so it cannot drift unnoticed (restact#535).
if make --no-print-directory -n check-old-name 2>/dev/null | grep -q 'scripts/rebrand/test_rebrand.py'; then
  ok "check-old-name runs scripts/rebrand/test_rebrand.py"
else bad "check-old-name does not run scripts/rebrand/test_rebrand.py (restact#535)"; fi

# Forbidden: the old binary name in a shell file or a JSON file.
fails "shell: exec of the old binary"        old-name-fixture-1.sh '#!/usr/bin/env bash
exec restact-mcp "$@"'
fails "shell: cargo build -p restact-mcp"    old-name-fixture-2.sh '#!/usr/bin/env bash
cargo build -p restact-mcp'
fails "shell: a target/debug path"           old-name-fixture-3.sh '#!/usr/bin/env bash
BIN="$ROOT/target/debug/restact-mcp"'
fails "shell: cargo install --git ... restact-mcp" old-name-fixture-4.sh '#!/usr/bin/env bash
cargo install --git https://example.invalid/r.git restact-mcp'
fails "json: an MCP server command"          old-name-fixture-5.json '{"mcpServers":{"x":{"command":"restact-mcp"}}}'

# Allowed: the names that stay.
passes "shell: the serverInfo string"        old-name-fixture-6.sh '#!/usr/bin/env bash
jq -e ".result.serverInfo.name == \"restact-mcp\"" <<<"$1"'
passes "shell: the resource URI scheme"      old-name-fixture-7.sh '#!/usr/bin/env bash
uri="restact-mcp:guide/authoring"'
passes "shell: the client name restact-mcp-blackbox" old-name-fixture-8.sh '#!/usr/bin/env bash
name=restact-mcp-blackbox'
passes "shell: RESTACT_MCP_* environment names" old-name-fixture-9.sh '#!/usr/bin/env bash
export RESTACT_MCP_HOST_URL=http://127.0.0.1:8080 RESTACT_MCP_BEARER=x'
passes "markdown: prose may name the old binary" old-name-fixture-10.md 'The restact-mcp binary was replaced by `restact mcp`.'

exit "$fail"
