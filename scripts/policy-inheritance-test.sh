#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Prefix-inherited object policy (ADR-0062).
#
# Runs the host with an HS256 bearer secret + a durable data dir + the feature
# flag `RESTACT_POLICY_INHERITANCE=1`, mints alice/bob/carol JWTs (via openssl),
# and asserts the governed-tree authorization matrix on BOTH executor backends
# (in-process and process isolation, ADR-0019), plus a FLAG-OFF leg proving the
# feature is byte-identical to pre-ADR-0062 when disabled:
#   (1) discovery advertises `object-policy-inheritance` only when the flag is on;
#   (2) a marked (`inherit:true`) anchor on a workspace root governs a policy-less
#       descendant: owner + admitted editor read it, a stranger + anonymous 404
#       (absent-indistinguishable), holding at depth >= 3;
#   (3) `?meta=policy` reports the governing anchor as `source`;
#   (4) creation gate — a stranger cannot first-write under the governed tree
#       (404), an admitted editor can and OWNS the new object;
#   (5) manage-tightening — an editor cannot rewrite a governed child's `$policy`
#       (403), the anchor owner can;
#   (6) revoke (full governance) — removing the editor from the root policy
#       revokes access to everything under it, including editor-authored objects;
#   (7) un-marking the anchor reverts the subtree to public defaults;
#   (8) FLAG OFF — a policy-less child under the same seed is world-readable and
#       the discovery token is absent.
# No example wasm needed (pure data plane + auth). Run from the repo root:
#   ./scripts/policy-inheritance-test.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple).
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }

SECRET="test-secret-$$-padding-to-32-bytes"
B=localhost:$RESTACT_TEST_PORT
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init policy-inheritance; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

# -g (globoff): keep curl from glob-expanding any `{id}` in routes.
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh durable data dir per start.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-policy-inherit.XXXXXX")"
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

ALICE="$(mint alice)"; BOB="$(mint bob)"; CAROL="$(mint carol)"
AH=(-H "Authorization: Bearer $ALICE")
BH=(-H "Authorization: Bearer $BOB")
CH=(-H "Authorization: Bearer $CAROL")

# The marked anchor policies (JSON) — a private workspace root, editor bob added.
ANCHOR_SHARED='{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}'
ANCHOR_REVOKED='{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}'
ANCHOR_UNMARKED='{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'

# suite <backend-label> — the full ADR-0062 matrix with the flag ON.
suite() {
  local m="$1"

  say "[$m] discovery advertises object-policy-inheritance when enabled"
  body "[$m] feature token present" "object-policy-inheritance" "$B/.well-known/restact"

  say "[$m] a marked anchor governs a policy-less descendant"
  # alice creates a private, marked workspace root, then a policy-less child.
  code "[$m] alice creates marked anchor ws" 201 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_SHARED" "$B/v1/ws"
  code "[$m] alice writes policy-less child ws/pages/p1" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"secret"}' "$B/v1/ws/pages/p1"
  # A deep descendant (depth 3) also created by alice.
  code "[$m] alice writes deep child ws/pages/p1/blocks/b1" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"text":"deep"}' "$B/v1/ws/pages/p1/blocks/b1"

  # Reads: owner + editor 200; stranger + anonymous 404 (absent-indistinguishable).
  code "[$m] owner alice reads child" 200 "${AH[@]}" "$B/v1/ws/pages/p1"
  code "[$m] editor bob reads child" 200 "${BH[@]}" "$B/v1/ws/pages/p1"
  code "[$m] stranger carol 404 on child" 404 "${CH[@]}" "$B/v1/ws/pages/p1"
  code "[$m] anonymous 404 on child" 404 "$B/v1/ws/pages/p1"
  code "[$m] stranger carol 404 at depth 3" 404 "${CH[@]}" "$B/v1/ws/pages/p1/blocks/b1"
  code "[$m] owner alice reads depth 3" 200 "${AH[@]}" "$B/v1/ws/pages/p1/blocks/b1"

  say "[$m] ?meta=policy reports the governing anchor as source"
  body "[$m] source is the anchor path" '"source":"ws"' "${AH[@]}" "$B/v1/ws/pages/p1?meta=policy"

  say "[$m] creation gate"
  code "[$m] stranger carol cannot first-write under the tree (404)" 404 -X PUT "${CH[@]}" -H "$JA" -d '{"body":"sneak"}' "$B/v1/ws/pages/p2"
  code "[$m] editor bob first-writes under the tree (201)" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"body":"legit"}' "$B/v1/ws/pages/p2"
  # bob's new object is still governed by alice's anchor — carol still can't read it.
  code "[$m] carol still 404 on bob-authored child" 404 "${CH[@]}" "$B/v1/ws/pages/p2"

  say "[$m] manage-tightening — editor cannot un-private a governed child"
  code "[$m] editor bob cannot rewrite child \$policy (403)" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/v1/ws/pages/p2"
  # The anchor owner alice CAN manage the child's policy.
  code "[$m] anchor owner alice may rewrite child \$policy (204)" 204 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/v1/ws/pages/p2"
  code "[$m] the override took effect — anonymous reads the now-public child" 200 "$B/v1/ws/pages/p2"

  say "[$m] revoke (full governance) — remove editor from the root policy"
  code "[$m] alice revokes bob at the root" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_REVOKED" "$B/v1/ws"
  code "[$m] bob loses access to the still-governed child p1" 404 "${BH[@]}" "$B/v1/ws/pages/p1"
  code "[$m] alice still reads p1" 200 "${AH[@]}" "$B/v1/ws/pages/p1"

  say "[$m] un-marking the anchor reverts the subtree to defaults"
  code "[$m] alice rewrites the anchor WITHOUT the marker" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_UNMARKED" "$B/v1/ws"
  code "[$m] the subtree is public again — anonymous reads p1" 200 "$B/v1/ws/pages/p1"

  say "[$m] a create of an anchor above another principal's object is refused 409 ancestor-claim"
  code "[$m] alice creates sq-anc/inner" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"mine"}' "$B/v1/sq-anc/inner"
  code "[$m] bob PUT sq-anc as a marked anchor above it -> 409" 409 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-anc"
  body "[$m] ... with the ancestor-claim code" '"restact_code":"ancestor-claim"' -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-anc"
  code "[$m] the refused anchor does not exist" 404 "${AH[@]}" "$B/v1/sq-anc"
  code "[$m] alice's object is untouched" 200 "${AH[@]}" "$B/v1/sq-anc/inner"
  code "[$m] alice (the descendant's owner) may create the anchor" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-anc"
}

# off_leg — the flag OFF: the same seed leaves a policy-less child world-readable
# and discovery omits the token (byte-identical to pre-ADR-0062).
off_leg() {
  say "[flag-off] byte-identical when disabled"
  nbody "[flag-off] feature token absent" "object-policy-inheritance" "$B/.well-known/restact"
  code "[flag-off] alice creates 'marked' anchor (inert)" 201 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_SHARED" "$B/v1/ws"
  code "[flag-off] anyone may first-write under it (no creation gate)" 201 -X PUT "${CH[@]}" -H "$JA" -d '{"body":"x"}' "$B/v1/ws/pages/p1"
  code "[flag-off] a policy-less child is world-readable (anonymous 200)" 200 "$B/v1/ws/pages/p1"
  nbody "[flag-off] no source field in ?meta=policy" '"source"' "${AH[@]}" "$B/v1/ws?meta=policy"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

say "Backend: in-process (flag on)"
start_host RESTACT_POLICY_INHERITANCE=1 && suite "in-process"

say "Backend: process isolation (ADR-0019, flag on)"
start_host RESTACT_ISOLATION=process RESTACT_POLICY_INHERITANCE=1 && suite "process"

say "Flag OFF leg (in-process)"
start_host && off_leg

echo
if [ "$FAIL" -eq 0 ]; then
  printf '\033[32mALL %d PASSED\033[0m\n' "$PASS"; exit 0
else
  printf '\033[31m%d FAILED\033[0m (%d passed)\n' "$FAIL" "$PASS"; exit 1
fi
