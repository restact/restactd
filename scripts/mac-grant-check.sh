#!/usr/bin/env bash
# Run by hand on a Mac with an unlocked login keychain: the grant secret store in the Keychain.
# CI has no macOS job, so this is the check for that store.
#
# Builds restactd and restact, runs `cargo test -p restact`, starts a local restactd (HS256 auth,
# delegation on), then drives `restact grant create | get | mcp | rm` and checks with `security` that the secret
# sits in the login Keychain (service restact, account the grant id) and never in grants/AGENT.toml.
#
# Needs cargo, curl and the `security` tool, and an unlocked login Keychain (an ssh session usually has none).
# Only the live leg touches the Keychain: `cargo test -p restact` keeps grant secrets in files (the test
# builds honour RESTACT_TEST_GRANT_STORE=file) and needs no Keychain access. The live leg's binary is
# unsigned, so macOS may ask to allow it for each item; answer "Always Allow". The script says so and waits
# for Enter unless RESTACT_MAC_CHECK_YES=1 is set or stdin is not a terminal.
# RESTACT_TEST_PORT (default 9181) is the host's port.
# RESTACT_MAC_CHECK_NO_BUILD=1 skips the builds and the cargo test run. The Keychain items it makes are
# removed on exit, also after a failure. Not part of `make ci`.
#
# HOME stays the real one, because the login keychain is found through it; only the restact config
# (RESTACT_CONFIG, XDG_CONFIG_HOME) is private.
set -u

if [ "$(uname -s)" != Darwin ]; then
  echo "mac-grant-check: this check is macOS-only (it needs the Keychain)"; exit 2
fi
for tool in security curl cargo; do
  command -v "$tool" >/dev/null 2>&1 || { echo "mac-grant-check: needs $tool on PATH"; exit 2; }
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
P="${RESTACT_TEST_PORT:-9181}"
HOSTBIN="${RESTACTD_BIN:-$ROOT/target/debug/restactd}"
CLI="${RESTACT_BIN:-$ROOT/target/debug/restact}"
SECRET="mac-grant-check-secret-$$-padding-to-32-bytes"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/restact-mac-grant.XXXXXX")" || { echo "mac-grant-check: mktemp failed"; exit 2; }
CFGDIR="$TMP/cfg"; CFG="$CFGDIR/config.toml"; DATA="$TMP/data"; HLOG="$TMP/host.log"
mkdir -p "$CFGDIR" "$DATA" "$TMP/xdg"
PASS=0; FAIL=0; HOST=; GIDS=()

ok()  { PASS=$((PASS+1)); printf '  PASS %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n' "$*"; }
say() { printf '==> %s\n' "$*"; }

cleanup() {
  [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }
  for g in "${GIDS[@]+"${GIDS[@]}"}"; do
    security delete-generic-password -s restact -a "$g" >/dev/null 2>&1
  done
  [ -n "$TMP" ] && rm -rf "$TMP"
}
trap cleanup EXIT

# cli ARGS...: restact in a clean environment and the private config. Sets RC, OUT, ERR.
cli() {
  env -i PATH="$PATH" HOME="$HOME" RESTACT_CONFIG="$CFG" XDG_CONFIG_HOME="$TMP/xdg" "$CLI" "$@" \
    >"$TMP/out" 2>"$TMP/err" </dev/null
  RC=$?; OUT="$(cat "$TMP/out")"; ERR="$(cat "$TMP/err")"
}
rc_is() {
  if [ "$RC" -eq "$2" ]; then ok "$1"; else bad "$1 (exit $RC, wanted $2): $(printf '%s %s' "$OUT" "$ERR" | head -c 300)"; fi
}
gid_of() { sed -n 's/^grant_id = "\(.*\)"/\1/p' "$CFGDIR/grants/$1.toml" 2>/dev/null; }
in_keychain() { security find-generic-password -s restact -a "$1" >/dev/null 2>&1; }

cat <<'NOTICE'
Note: the live leg stores grant secrets in your login Keychain. macOS may show a Keychain access
dialog for the unsigned restact binary, once per item. Allow each one ("Always Allow"); a denied
dialog fails the leg. Items are removed when the script exits.
NOTICE
if [ "${RESTACT_MAC_CHECK_YES:-}" != 1 ] && [ -t 0 ]; then
  printf 'Press Enter to continue, Ctrl-C to stop: '
  read -r _ || true
fi

if [ "${RESTACT_MAC_CHECK_NO_BUILD:-}" != 1 ]; then
  say "build restactd and restact"
  cargo build -p restactd -p restact || { echo "mac-grant-check: build failed"; exit 1; }
  say "cargo test -p restact"
  if cargo test -p restact; then ok "cargo test -p restact"; else bad "cargo test -p restact"; fi
fi
[ -x "$HOSTBIN" ] && [ -x "$CLI" ] || { echo "mac-grant-check: restactd or restact is not built ($HOSTBIN, $CLI)"; exit 2; }

if lsof -nP -iTCP:"$P" -sTCP:LISTEN >/dev/null 2>&1; then
  echo "mac-grant-check: port $P is in use; set RESTACT_TEST_PORT to a free port"; exit 2
fi

say "start restactd on 127.0.0.1:$P (HS256 auth, delegation on)"
# env -i: nothing of the caller's RESTACT_* (a database URL, process isolation) reaches the host.
env -i PATH="$PATH" HOME="$HOME" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict RESTACT_DATA_DIR="$DATA" \
  RESTACT_BIND="127.0.0.1:$P" "$HOSTBIN" >"$HLOG" 2>&1 &
HOST=$!
up=
for _ in $(seq 1 300); do
  curl -sf "http://127.0.0.1:$P/healthz" >/dev/null 2>&1 && { up=1; break; }
  kill -0 "$HOST" 2>/dev/null || break
  sleep 0.1
done
[ -n "$up" ] || { echo "mac-grant-check: restactd did not come up: $(tail -3 "$HLOG")"; exit 1; }

TOKEN="$(env -i PATH="$PATH" HOME="$HOME" RESTACT_JWT_SECRET="$SECRET" "$HOSTBIN" token mint --sub alice --ttl 1h)" || { echo "mac-grant-check: token mint failed"; exit 1; }
printf '%s\n' "$TOKEN" | env -i PATH="$PATH" HOME="$HOME" RESTACT_CONFIG="$CFG" XDG_CONFIG_HOME="$TMP/xdg" \
  "$CLI" context add real --url "http://127.0.0.1:$P" --token-stdin --use >/dev/null 2>&1 \
  || { echo "mac-grant-check: context add failed"; exit 1; }
printf '{"n":1}' > "$TMP/gdata.json"
cli --context real put gdemo "$TMP/gdata.json"
rc_is "the user writes an object" 0

say "grant create"
cli --context real grant create agent --label mac-check
rc_is "grant create" 0
GID="$(gid_of agent)"
[ -n "$GID" ] && GIDS+=("$GID")
FILE="$CFGDIR/grants/agent.toml"
if [ -n "$GID" ]; then ok "grants/agent.toml names the grant id"; else bad "grants/agent.toml has no grant id"; fi
if grep -q 'store = "keychain"' "$FILE" 2>/dev/null; then ok "the record says store = \"keychain\""; else bad "the record does not say keychain: $(grep '^store' "$FILE" 2>/dev/null)"; fi
if grep -qi 'secret' "$FILE" 2>/dev/null; then bad "grants/agent.toml mentions a secret"; else ok "no secret in grants/agent.toml"; fi
case "$ERR" in *"may be able to read"*) bad "the file warning was printed" ;; *) ok "no file warning on stderr" ;; esac
if [ -n "$GID" ] && in_keychain "$GID"; then ok "the Keychain holds an item for the grant (service restact, account $GID)"; else bad "no Keychain item for the grant"; fi

say "a call through the grant context (exchange)"
cli --context agent get gdemo
rc_is "a read under the grant works" 0
cli --context agent put gdemo "$TMP/gdata.json"
rc_is "a write under a read-only grant is refused" 4
if grep -qi 'secret' "$FILE" 2>/dev/null; then bad "the rotated secret reached grants/agent.toml"; else ok "still no secret in the file after the exchange"; fi
if [ -n "$GID" ] && in_keychain "$GID"; then ok "the Keychain item survives the rotation"; else bad "the Keychain item is gone after the exchange"; fi

say "restact mcp on the grant context (exchange through the Keychain)"
# The item's modification date, read without the secret (reading it with -w would ask for the security tool).
mdat_of() { security find-generic-password -s restact -a "$1" 2>/dev/null | sed -n 's/.*"mdat"<timedate>=0x[0-9A-F]*  *"\([0-9]*\).*/\1/p'; }
BEFORE="$(mdat_of "$GID")"
sleep 1
# stdin stays open until the call's reply arrives (up to 120 s, time to answer a Keychain dialog); the bridge
# exits when it closes.
: >"$TMP/mcp.out"
# The loop reads the file the bridge appends to: that is the wait.
# shellcheck disable=SC2094
{
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"mac-grant-check","version":"0"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_object","arguments":{"path":"gdemo"}}}'
  for _ in $(seq 1 120); do grep -q '"id":2' "$TMP/mcp.out" && break; sleep 1; done
} | env -i PATH="$PATH" HOME="$HOME" RESTACT_CONFIG="$CFG" XDG_CONFIG_HOME="$TMP/xdg" "$CLI" --context agent mcp \
  >>"$TMP/mcp.out" 2>"$TMP/mcp.err"
if grep '"id":2' "$TMP/mcp.out" | grep -q '"result"' && ! grep -q '"isError":true' "$TMP/mcp.out"; then
  ok "the bridge reads gdemo with the grant's token"
else
  bad "the bridge call failed: $(head -c 300 "$TMP/mcp.out") $(head -c 300 "$TMP/mcp.err")"
fi
AFTER="$(mdat_of "$GID")"
if [ -n "$BEFORE" ] && [ -n "$AFTER" ] && [ "$BEFORE" != "$AFTER" ]; then ok "the exchange rewrote the Keychain item"; else bad "the Keychain item did not change through the bridge (mdat $BEFORE -> $AFTER)"; fi
if grep -qi 'secret' "$FILE" 2>/dev/null; then bad "the bridge wrote a secret to grants/agent.toml"; else ok "still no secret in the file after the bridge"; fi

say "create --force replaces the context and drops the old Keychain item"
cli --context real grant create agent --label mac-check --force
rc_is "grant create --force" 0
GID2="$(gid_of agent)"
[ -n "$GID2" ] && GIDS+=("$GID2")
if [ -n "$GID2" ] && [ "$GID2" != "$GID" ]; then ok "the new grant has a new id"; else bad "the id did not change"; fi
if [ -n "$GID" ] && in_keychain "$GID"; then bad "the replaced grant's Keychain item is still there"; else ok "the replaced grant's Keychain item is gone"; fi
if [ -n "$GID2" ] && in_keychain "$GID2"; then ok "the new grant's item is in the Keychain"; else bad "no Keychain item for the new grant"; fi
cli --context agent get gdemo
rc_is "the new grant works" 0

say "grant rm"
cli --context real grant rm agent --yes
rc_is "grant rm" 0
if [ ! -e "$FILE" ]; then ok "grant rm drops the record"; else bad "grants/agent.toml survived grant rm"; fi
if [ -n "$GID2" ] && in_keychain "$GID2"; then bad "the Keychain item survived grant rm"; else ok "the Keychain item is gone after grant rm"; fi
cli --context real grant rm "$GID" --yes
rc_is "the replaced grant is revoked by id" 0

echo
echo "mac-grant-check: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
