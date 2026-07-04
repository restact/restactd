#!/usr/bin/env bash
# plugins-e2e.sh — exercise the agent-plugin helper scripts (plugins/) end-to-end
# against a locally built host, so the skills stay EXECUTABLY honest: if the wire
# surface changes, this suite breaks before a user's agent does.
#
# Drives ONLY shipped plugin scripts (discover/verify/mint/deploy/invoke/preflight)
# plus the Codex/Cursor installer's lock semantics. Starts its own host with auth
# ON (HS256) and RESTACT_OBJECT_BINDING=strict — the pickiest client-visible mode.
#
# Prereqs: the host builds (cargo), and the JS runner TCB exists
# (scripts/build-js-runner.sh) — the deploy tests upload text/javascript.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1

B="${RESTACT_BASE:-http://127.0.0.1:8080}"
SECRET="plugins-e2e-secret"
CLIENT="$ROOT/plugins/restact-client/skills"
BUILDER="$ROOT/plugins/restact-builder/skills"
JS_RUNNER="${RESTACT_JS_RUNNER_WASM:-$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm}"

PASS=0
FAIL=0
ok()  { PASS=$((PASS + 1)); printf '  ok   : %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL : %s\n' "$1"; }
say() { printf '\n=== %s ===\n' "$1"; }

[ -f "$JS_RUNNER" ] || {
  echo "missing JS runner ($JS_RUNNER) — run: scripts/build-js-runner.sh" >&2
  exit 1
}

say "build + start host (HS256 auth, strict object binding)"
cargo build -p restact-host || exit 1
DATA_DIR="$(mktemp -d)"
env RESTACT_JWT_SECRET="$SECRET" \
    RESTACT_OBJECT_BINDING=strict \
    RESTACT_DATA_DIR="$DATA_DIR" \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
    ./target/debug/restact-host >"$DATA_DIR/host.log" 2>&1 &
HOST_PID=$!
cleanup() {
  kill "$HOST_PID" 2>/dev/null
  wait "$HOST_PID" 2>/dev/null
  rm -rf "$DATA_DIR" "$TMPPROJ"
}
TMPPROJ=""
trap cleanup EXIT
# A cold DEBUG host compiles the JS runner component at startup — sub-second on
# a warm local machine, minutes on a CI runner (same ceiling as spike-smoke.sh).
started=""
for _ in $(seq 1 3000); do
  curl -fsS "$B/healthz" >/dev/null 2>&1 && { started=1; break; }
  sleep 0.1
done
[ -n "$started" ] || { echo "host did not start within 300s; log follows:"; cat "$DATA_DIR/host.log"; exit 1; }
ok "host up at $B"

say "restact-http-basics: discover.sh"
if out="$("$CLIENT/restact-http-basics/scripts/discover.sh" "$B")"; then
  case "$out" in
    *data-plane*) ok "discover lists the data-plane feature" ;;
    *) bad "discover output lacks data-plane: $out" ;;
  esac
  case "$out" in
    *text/javascript*) ok "discover lists text/javascript" ;;
    *) bad "discover output lacks text/javascript" ;;
  esac
else
  bad "discover.sh failed"
fi

say "restact-http-basics: verify-discovery.sh (vendored schema)"
"$CLIENT/restact-http-basics/scripts/verify-discovery.sh" "$B"
rc=$?
if [ "$rc" -eq 0 ]; then ok "live discovery validates against the vendored x-restact schema"
elif [ "$rc" -eq 2 ]; then ok "verify-discovery gracefully skipped (jsonschema not installed)"
else bad "verify-discovery reported an INVALID discovery document"; fi

say "restact-build-application: preflight.sh"
if "$BUILDER/restact-build-application/scripts/preflight.sh" "$B" \
     --require data-plane --require code-management --require-lang text/javascript >/dev/null; then
  ok "preflight passes on advertised features"
else
  bad "preflight failed on features the host advertises"
fi
if "$BUILDER/restact-build-application/scripts/preflight.sh" "$B" \
     --require no-such-feature >/dev/null 2>&1; then
  bad "preflight passed on a feature the host does not advertise"
else
  ok "preflight fails fast on a missing feature"
fi

say "restact-auth-tokens: mint-hs256-token.sh"
TOKEN="$("$CLIENT/restact-auth-tokens/scripts/mint-hs256-token.sh" --sub e2e --role tester --secret "$SECRET")"
case "$TOKEN" in
  *.*.*) ok "minted an HS256 JWT" ;;
  *) bad "mint output does not look like a JWT: $TOKEN" ;;
esac

say "strict binding: object first, then deploy"
code="$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" --data-binary '{"name":"e2e"}' "$B/v1/e2e")"
if [ "$code" = 200 ] || [ "$code" = 204 ]; then ok "PUT /v1/e2e ($code)"; else bad "PUT /v1/e2e -> $code"; fi

DEPLOY="$CLIENT/restact-publish-verbs/scripts/deploy-verb.sh"
TPL="$CLIENT/restact-publish-verbs/references/templates"
INVOKE="$CLIENT/restact-http-basics/scripts/invoke.sh"

if "$DEPLOY" "$B" e2e:hello "$TPL/hello.js" --kind function --token "$TOKEN" >/dev/null; then
  ok "deployed e2e:hello (function, text/javascript)"
else
  bad "deploy of e2e:hello failed"
fi
out="$("$INVOKE" "$B" e2e:hello --input world --token "$TOKEN" 2>/dev/null)"
case "$out" in
  *"Hello, world"*) ok "invoke e2e:hello -> $out" ;;
  *) bad "invoke e2e:hello returned: $out" ;;
esac

say "action verb with object state (counter template)"
if "$DEPLOY" "$B" e2e:count "$TPL/counter.js" --token "$TOKEN" >/dev/null; then
  ok "deployed e2e:count (action)"
else
  bad "deploy of e2e:count failed"
fi
one="$("$INVOKE" "$B" e2e:count --post --token "$TOKEN" 2>/dev/null)"
two="$("$INVOKE" "$B" e2e:count --post --token "$TOKEN" 2>/dev/null)"
case "$one" in *'"count":1'*) ok "first POST -> $one" ;; *) bad "first POST -> $one" ;; esac
case "$two" in *'"count":2'*) ok "second POST -> $two" ;; *) bad "second POST -> $two" ;; esac

say "negative paths (the script must explain, not just fail)"
if out="$("$DEPLOY" "$B" e2e:nope "$TPL/hello.js" --lang text/x-ruby --token "$TOKEN" 2>&1)"; then
  bad "deploy with an unsupported language unexpectedly succeeded"
else
  case "$out" in
    *415*) ok "unsupported language -> explained 415" ;;
    *) bad "415 not surfaced: $out" ;;
  esac
fi
if out="$("$DEPLOY" "$B" no-such-obj:hello "$TPL/hello.js" --token "$TOKEN" 2>&1)"; then
  bad "deploy onto a missing object under strict binding unexpectedly succeeded"
else
  case "$out" in
    *409*) ok "strict binding violation -> explained 409" ;;
    *) bad "409 not surfaced: $out" ;;
  esac
fi
if out="$("$DEPLOY" "$B" e2e:anon "$TPL/hello.js" 2>&1)"; then
  bad "anonymous deploy on an authed host unexpectedly succeeded"
else
  case "$out" in
    *401*) ok "anonymous mutation -> explained 401" ;;
    *) bad "401 not surfaced: $out" ;;
  esac
fi
printf 'function invoke( {' >"$DATA_DIR/broken.js"
if out="$("$DEPLOY" "$B" e2e:broken "$DATA_DIR/broken.js" --token "$TOKEN" 2>&1)"; then
  bad "syntactically-broken JS unexpectedly deployed"
else
  case "$out" in
    *422*) ok "parse failure -> explained 422 invalid-source" ;;
    *) bad "422 not surfaced: $out" ;;
  esac
fi

say "installer: copy, lock, check, modify, force, uninstall"
TMPPROJ="$(mktemp -d)"
if command -v python3 >/dev/null 2>&1; then
  mkdir -p "$TMPPROJ/.agents/skills"
  printf '%s\n' '{"version":1,"skills":{"ast-grep":{"sourceType":"github"}}}' \
    >"$TMPPROJ/.agents/skills/skills-lock.json"
fi
if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" >/dev/null; then
  n="$(find "$TMPPROJ/.agents/skills" -mindepth 2 -maxdepth 2 -name SKILL.md | wc -l | tr -d ' ')"
  if [ "$n" = 5 ]; then ok "installed 5 client skills"; else bad "expected 5 skills, found $n"; fi
else
  bad "install-skills.sh failed"
fi
if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" --check >/dev/null; then
  ok "--check reports up-to-date after install"
else
  bad "--check nonzero right after install"
fi
echo "// local tweak" >>"$TMPPROJ/.agents/skills/restact-http-basics/SKILL.md"
if command -v python3 >/dev/null 2>&1; then
  if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" >/dev/null 2>&1; then
    bad "reinstall clobbered a locally-modified skill without --force"
  else
    ok "reinstall refuses a locally-modified skill"
  fi
  if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" --force >/dev/null; then
    ok "--force reinstall succeeds"
  else
    bad "--force reinstall failed"
  fi
  if grep -q 'ast-grep' "$TMPPROJ/.agents/skills/skills-lock.json"; then
    ok "foreign skills-lock.json entry preserved"
  else
    bad "foreign skills-lock.json entry clobbered"
  fi
fi
if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" --uninstall >/dev/null; then
  if [ -e "$TMPPROJ/.agents/skills/restact-http-basics" ]; then
    bad "uninstall left skill dirs behind"
  else
    ok "uninstall removed the skills"
  fi
else
  bad "uninstall failed"
fi

printf '\n--- %d passed, %d failed ---\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
