#!/usr/bin/env bash
# Pairwise caller identity (ADR-0173): what a verb reads of its caller is a per-owner identifier computed
# under a store-wide identity key, and the key's lifecycle (boot, refusal, operator command, checkpoint and
# restore) keeps those identifiers stable.
#
# Starts its own hosts (RESTACT_TEST_PORT) over a durable data directory, on both executor backends
# (in-process and RESTACT_ISOLATION=process), and asserts:
#   (1) the key and key id are created at first boot (mode 0600, 32 octets) and survive a restart;
#   (2) identifiers: 43 characters of base64url that are not the name, the same across a restart, different for
#       two callers; discovery advertises identity-subject-kind and object-set-subject, not identity-real;
#   (3) boot over data refuses by case, naming the remedy, and each remedy works: never had a key (run
#       `identity-key create`), lost (put the key back), differs (put the matching key back);
#   (3b) the store records its identity mode: a boot whose RESTACT_IDENTITY_DISCLOSE_REAL disagrees over data refuses
#       naming the command, and `restactd identity-key mode <pairwise|real>` (exit codes 0/1/2/3/6) switches it;
#   (4) `restactd identity-key create [--replace]` exit codes 0/1/2/3/6, and never printing the key;
#   (5) a disclosing boot over data with no key runs keyless and advertises identity-real;
#   (6) RESTACT_IDENTITY_CLAIMS: a listed claim reads, `sub` never does, and a value that names `sub` refuses boot;
#   (7) a checkpoint carries the key id but not the key; restoring into a fresh directory then refuses (lost key)
#       until the key is placed, after which the identifiers are the ones read before;
#   (7b) an online reset keeps the key id: reset, checkpoint, restore beside a different key still refuses, the same key boots;
#   (8) set-subject names the caller for a prop: matcher, which a pairwise subject written with set cannot do;
#   (10) invoker() is 403 below another account's verb, caller-run or runs_as=owner, unless the called verb lists that
#       account in invokerVia, and below code its owner did not save (ADR-0084, ADR-0241), a composing verb may catch
#       that refusal, and the page example of docs/authoring-verbs.md answers as printed; pairwise and under
#       RESTACT_IDENTITY_DISCLOSE_REAL;
#   (9) native verbs read what a guest reads (RESTACT_DEMO_NATIVE=1): the demo `sys:objects` answers the caller's
#       pairwise identifier over owner `anonymous`, an uploaded verb that composes it never reads the real name,
#       and a disclosing host answers the real name on both paths. Under ISO=1 the whole tree runs in the worker.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-8088}"
. ./scripts/lib/test-host.sh   # cwd is the repo root (cd above); RESTACT_TEST_PORT knob + port-scoped cleanup (restact#300)
. ./scripts/lib/run-dir.sh
unset RESTACT_SEED_DIRS   # this suite's hosts boot without example content
B=localhost:$RESTACT_TEST_PORT
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; run_dir_init pairwise-identity; LOG="$RUN_DIR/host.log"
BIN=./target/debug/restactd

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; run_dir_finish "$rc"; }
trap cleanup EXIT

[ -x "$BIN" ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }
command -v openssl >/dev/null 2>&1 || { echo "openssl required" >&2; exit 1; }
test_host_preflight

SECRET="test-secret-padding-to-32-bytes-or-more"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() {  # mint <sub> [extra-claims-json-fragment]
  local sub="$1" extra="${2:+,$2}" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp$extra}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
ALICE="$(mint alice)"; BOB="$(mint bob)"; WIZ="$(mint root '"roles":["wizard"]')"
TENANT_ALICE="$(mint alice '"tenant":"acme"')"

# The JS tier carries every identity probe. RESTACT_REQUIRE_JS=1 (CI) refuses to pass without it.
HAVE_JS=1
[ -f examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm ] || HAVE_JS=0
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "RESTACT_REQUIRE_JS=1 but the JS runner is unavailable" >&2; exit 2; fi

# --- host helpers ---------------------------------------------------------------------------------
# boot DIR [env...]: start a host over DIR and wait for /healthz. Returns 1 if it exits first.
boot() {
  local dir="$1"; shift
  stop_host
  env RESTACT_DATA_DIR="$dir" RESTACT_JWT_SECRET="$SECRET" RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT \
      RESTACT_OBJECT_BINDING=implicit ${ISO:+RESTACT_ISOLATION=process} "$@" "$BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do
    curl -sf "$B/healthz" >/dev/null 2>&1 && return 0
    kill -0 "$HOST" 2>/dev/null || { HOST=; return 1; }
    sleep 0.1
  done
  bad "host did not become ready (see $LOG)"; return 1
}
# refuses DESC PATTERN DIR [env...]: the host must exit non-zero without ever serving, its log naming PATTERN.
refuses() {
  local desc="$1" pat="$2" dir="$3" rc=0; shift 3
  if boot "$dir" "$@"; then bad "$desc — the host booted; it must refuse"; stop_host; return 1; fi
  if grep -qF -- "$pat" "$LOG"; then ok "$desc (refused, naming: $pat)"; else bad "$desc — refused without naming '$pat': $(tail -3 "$LOG")"; fi
}
# runs DESC DIR [env...]: the host must boot.
runs() { local desc="$1" dir="$2"; shift 2; if boot "$dir" "$@"; then ok "$desc"; else bad "$desc — the host exited: $(tail -3 "$LOG")"; return 1; fi; }
# ctl DIR ARGS...: run a restactd subcommand over DIR with the host stopped; sets CTL_RC and CTL_OUT (stdout+stderr).
ctl() {
  local dir="$1"; shift
  CTL_OUT="$(env RESTACT_DATA_DIR="$dir" "$BIN" "$@" 2>&1)"; CTL_RC=$?
}
want_rc() { [ "$CTL_RC" = "$2" ] && ok "$1 (exit $CTL_RC)" || bad "$1 — wanted exit $2, got $CTL_RC: $CTL_OUT"; }
# key_forms FILE: the key as hex, base64 and base64url, so a leak is caught in any encoding.
key_forms() {
  KF_HEX="$(od -An -tx1 "$1" | tr -d ' \n')"; KF_B64="$(openssl base64 -A <"$1")"
  KF_B64U="$(printf '%s' "$KF_B64" | tr '+/' '-_' | tr -d '=')"; KF_B64="${KF_B64%%=*}"
}
fresh_dir() { mktemp -d "$RUN_DIR/data.XXXXXX"; }
copy_dir()  { local d; d="$(fresh_dir)"; cp -Rp "$1/." "$d/"; printf '%s' "$d"; }

# --- verbs ----------------------------------------------------------------------------------------
deploy_js() {  # deploy_js ROUTE QUERY SRC [TOKEN]
  curl -gs -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer ${4:-$ALICE}" -H 'Content-Type: text/javascript' \
    --data-binary "$3" "$B/act/modules?verb=$1&kind=action&exec=public&lang=text/javascript&wall_ms=30000$2"
}
WHO_SRC='function invoke(i){ return caller.subject()||"anon"; }'
read_as() { curl -gs -X POST -H "Authorization: Bearer $1" --data-binary x "$B/act/$2"; }
# pairwise NAME VALUE: the reference host's form of a subject (43 base64url characters), and not the name itself.
pairwise() { printf '%s' "$2" | grep -Eq '^[A-Za-z0-9_-]{43}$' && [ "$2" != "$1" ]; }
discovery() { curl -gs "$B/.well-known/restact"; }

# seed DIR: boot a fresh directory, deploy the whoami verb, record what alice and bob read of it, stop.
seed() {
  local dir="$1"
  runs "[$LABEL] a fresh directory boots" "$dir" || return 1
  [ "$(deploy_js pwid:who '' "$WHO_SRC")" = 201 ] && ok "[$LABEL] whoami deployed" || bad "[$LABEL] whoami deploy failed"
  ID_A="$(read_as "$ALICE" pwid:who)"; ID_B="$(read_as "$BOB" pwid:who)"
  stop_host
}

matrix() {
  LABEL="$1"; ISO="${2:-}"
  say "($LABEL) the key at first boot, identifiers, and the seed store"
  SEED="$(fresh_dir)"
  seed "$SEED" || return 1
  [ -f "$SEED/identity.key" ] && ok "[$LABEL] identity.key created at first boot" || bad "[$LABEL] identity.key missing"
  [ -f "$SEED/store/identity.key-id" ] && ok "[$LABEL] identity.key-id recorded" || bad "[$LABEL] identity.key-id missing"
  [ "$(file_size "$SEED/identity.key" 2>/dev/null)" = 32 ] && ok "[$LABEL] the key is 32 octets" || bad "[$LABEL] the key is not 32 octets"
  [ "$(file_mode "$SEED/identity.key" 2>/dev/null)" = 600 ] && ok "[$LABEL] the key is mode 0600" || bad "[$LABEL] the key is not mode 0600"
  if [ "$HAVE_JS" = 1 ]; then
    pairwise alice "$ID_A" && ok "[$LABEL] alice reads a pairwise identifier" || bad "[$LABEL] alice reads '$ID_A', not a pairwise identifier"
    pairwise bob "$ID_B" && ok "[$LABEL] bob reads a pairwise identifier" || bad "[$LABEL] bob reads '$ID_B', not a pairwise identifier"
    [ -n "$ID_A" ] && [ "$ID_A" != "$ID_B" ] && ok "[$LABEL] two callers read different identifiers" || bad "[$LABEL] alice and bob read '$ID_A' / '$ID_B'"
  fi

  say "($LABEL) a restart keeps the key and the identifiers"
  W="$(copy_dir "$SEED")"
  runs "[$LABEL] restart over the seed store" "$W" || return 1
  d="$(discovery)"
  case "$d" in *'"identity-subject-kind"'*) ok "[$LABEL] discovery advertises identity-subject-kind";; *) bad "[$LABEL] discovery lacks identity-subject-kind";; esac
  case "$d" in *'"object-set-subject"'*) ok "[$LABEL] discovery advertises object-set-subject";; *) bad "[$LABEL] discovery lacks object-set-subject";; esac
  case "$d" in *'"identity-real"'*) bad "[$LABEL] discovery advertises identity-real on a pairwise host";; *) ok "[$LABEL] discovery omits identity-real";; esac
  if [ "$HAVE_JS" = 1 ]; then
    [ "$(read_as "$ALICE" pwid:who)" = "$ID_A" ] && pairwise alice "$ID_A" && ok "[$LABEL] alice's identifier survives a restart" || bad "[$LABEL] alice's identifier changed or is not pairwise across a restart"
  fi
  cmp -s "$SEED/identity.key" "$W/identity.key" && ok "[$LABEL] the key is unchanged by a restart" || bad "[$LABEL] the key changed across a restart"
  key_forms "$W/identity.key"
  if grep -qF -e "$KF_HEX" -e "$KF_B64" -e "$KF_B64U" "$LOG"; then bad "[$LABEL] the key appears in the host log"; else ok "[$LABEL] the key is not in the host log (hex, base64, base64url)"; fi
  stop_host

  say "($LABEL) set-subject names the caller for a prop: matcher"
  if [ "$HAVE_JS" = 1 ]; then
    W="$(copy_dir "$SEED")"
    runs "[$LABEL] host for set-subject" "$W" || return 1
    CLAIM_SRC='function invoke(i){ if (i === "pw") { obj.set("for", caller.subject()); } else { obj.setSubject("for"); } return "ok"; }'
    [ "$(deploy_js 'pwss/%7Bid%7D:claim' '&object=allow' "$CLAIM_SRC")" = 201 ] && ok "[$LABEL] claim verb deployed" || bad "[$LABEL] claim verb deploy failed"
    code "[$LABEL] props declared" 204 -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" \
      --data-binary '{"dataProperties":[{"name":"for","acl":{"read":["public"],"write":["public"]}},{"name":"body","acl":{"read":["prop:for"],"write":["public"]}}]}' "$B/act/pwss/%7Bid%7D:claim/props"
    for n in 1 2; do curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary '{"body":"private note","$policy":{"read":["public"],"write":["public"]}}' "$B/act/pwss/$n"; done
    get_as() { curl -gs -H "Authorization: Bearer $1" "$B/act/pwss/$2"; }
    case "$(get_as "$BOB" 1)" in *'private note'*) bad "[$LABEL] control: bob read the gated body before any claim";; *) ok "[$LABEL] control: bob cannot read the gated body yet";; esac
    code "[$LABEL] bob's set-subject call succeeds" 200 -X POST -H "Authorization: Bearer $(mint bob '"scope":"identity:disclose"')" --data-binary sv "$B/act/pwss/1:claim"
    case "$(get_as "$BOB" 1)" in *'private note'*) ok "[$LABEL] after set-subject the prop:for matcher admits bob";; *) bad "[$LABEL] bob still cannot read after set-subject";; esac
    case "$(get_as "$ALICE" 1)" in *'private note'*) bad "[$LABEL] alice (not the claimant) reads the gated body";; *) ok "[$LABEL] alice, who is not named, still cannot read it";; esac
    code "[$LABEL] a verb writing subject() with set succeeds" 200 -X POST -H "Authorization: Bearer $BOB" --data-binary pw "$B/act/pwss/2:claim"
    get_as "$ALICE" 2 | grep -Eq '"for":"[A-Za-z0-9_-]{43}"' && ok "[$LABEL] the pw write landed: for holds a pairwise identifier" || bad "[$LABEL] the pw write did not land (for is absent or not pairwise)"
    case "$(get_as "$BOB" 2)" in *'private note'*) bad "[$LABEL] a pairwise subject written with set admitted its caller";; *) ok "[$LABEL] a pairwise subject written with set admits nobody";; esac
    anon="$(curl -gs -w '\n%{http_code}' -X POST --data-binary sv "$B/act/pwss/2:claim")"
    case "$anon" in *forbidden*'no subject to write'*403|*'no subject to write'*forbidden*403) ok "[$LABEL] the anonymous caller's set-subject is forbidden";; *) bad "[$LABEL] anonymous set-subject: $anon";; esac
    stop_host
  fi

  say "($LABEL) native verbs read pairwise identifiers"
  if [ "$HAVE_JS" = 1 ]; then
    key_forms "$SEED/identity.key"
    # D2's anonymous-owner message: five zero octets, then the subject.
    want_anon() { printf '\0\0\0\0\0%s' "$1" | openssl dgst -sha256 -mac HMAC -macopt "hexkey:$KF_HEX" -binary | b64url; }
    WANT_A="$(want_anon alice)"
    nat_subject() { sed -n 's/.*"subject":"\([^"]*\)".*/\1/p'; }
    W="$(copy_dir "$SEED")"
    runs "[$LABEL] host with the demo native verb" "$W" RESTACT_DEMO_NATIVE=1 || return 1
    NAT_A="$(curl -gs -H "Authorization: Bearer $ALICE" "$B/act/sys:objects" | nat_subject)"
    [ -n "$NAT_A" ] && [ "$NAT_A" = "$WANT_A" ] && ok "[$LABEL] sys:objects answers alice's identifier over owner anonymous" || bad "[$LABEL] sys:objects subject is '$NAT_A', wanted '$WANT_A'"
    [ "$NAT_A" != alice ] && ok "[$LABEL] sys:objects does not answer the real name" || bad "[$LABEL] sys:objects answered the real name"
    case "$(curl -gs "$B/act/sys:objects")" in *'"subject":null'*) ok "[$LABEL] control: an anonymous caller reads a null subject";; *) bad "[$LABEL] anonymous sys:objects subject is not null";; esac
    COMP_SRC='function invoke(i){ return JSON.stringify({mine: caller.subject()||null, got: JSON.parse(compose("sys:objects",""))}); }'
    [ "$(deploy_js 'pwnat:comp' '&calls=sys:objects' "$COMP_SRC" "$BOB")" = 201 ] && ok "[$LABEL] composer of sys:objects deployed by bob" || bad "[$LABEL] composer deploy failed"
    got="$(read_as "$ALICE" pwnat:comp)"
    case "$got" in *'"alice"'*|*alice*) bad "[$LABEL] a composer read the real name through sys:objects: $got";; *) ok "[$LABEL] a composer of sys:objects never reads the real name";; esac
    cs="$(printf '%s' "$got" | sed -n 's/.*"got":{[^}]*"subject":"\([^"]*\)".*/\1/p')"
    [ -n "$cs" ] && [ "$cs" = "$WANT_A" ] && ok "[$LABEL] the composed native answers alice's identifier over owner anonymous" || bad "[$LABEL] composed subject '$cs', wanted '$WANT_A': $got"
    mine="$(printf '%s' "$got" | sed -n 's/.*"mine":"\([^"]*\)".*/\1/p')"
    [ -n "$mine" ] && [ "$mine" != "$cs" ] && ok "[$LABEL] the composer's own identifier differs from the native's" || bad "[$LABEL] composer mine='$mine' native='$cs'"
    stop_host
    W="$(copy_dir "$SEED")"
    ctl "$W" identity-key mode real; want_rc "[$LABEL] the native cell's copy switched to real" 0
    runs "[$LABEL] a disclosing host with the demo native verb" "$W" RESTACT_DEMO_NATIVE=1 RESTACT_IDENTITY_DISCLOSE_REAL=1 || return 1
    case "$(curl -gs -H "Authorization: Bearer $ALICE" "$B/act/sys:objects")" in *'"subject":"alice"'*) ok "[$LABEL] disclosing: sys:objects answers the real name";; *) bad "[$LABEL] disclosing: sys:objects did not answer alice";; esac
    [ "$(deploy_js 'pwnat:comp' '&calls=sys:objects' "$COMP_SRC" "$BOB")" = 201 ] && ok "[$LABEL] composer deployed on the disclosing host" || bad "[$LABEL] disclosing composer deploy failed"
    case "$(read_as "$ALICE" pwnat:comp)" in *'"subject":"alice"'*) ok "[$LABEL] disclosing: the composed native answers the real name";; *) bad "[$LABEL] disclosing: the composed native did not answer alice";; esac
    stop_host
  fi

  say "($LABEL) boot over data refuses by case, and each remedy works"
  W="$(copy_dir "$SEED")"; rm -f "$W/identity.key" "$W/store/identity.key-id"
  refuses "[$LABEL] never had a key" 'has never had an identity key' "$W"
  refuses "[$LABEL] never had a key names its remedy" 'identity-key create' "$W"
  ctl "$W" identity-key create; want_rc "[$LABEL] identity-key create over data with no key" 0
  key_forms "$W/identity.key"
  case "$CTL_OUT" in *"$KF_HEX"*|*"$KF_B64"*|*"$KF_B64U"*) bad "[$LABEL] identity-key create printed the key";; *) ok "[$LABEL] identity-key create does not print the key";; esac
  runs "[$LABEL] boots after identity-key create" "$W"; stop_host

  W="$(copy_dir "$SEED")"; rm -f "$W/identity.key"
  refuses "[$LABEL] lost key" 'identity key that is missing' "$W"
  ctl "$W" identity-key create; want_rc "[$LABEL] identity-key create when a key id is recorded but the key is gone" 1
  W2="$(copy_dir "$W")"
  ctl "$W2" identity-key create --replace; want_rc "[$LABEL] lost key: identity-key create --replace" 0
  runs "[$LABEL] boots after the lost-key --replace" "$W2"; stop_host
  W3="$(copy_dir "$W")"
  ctl "$W3" identity-key mode real; want_rc "[$LABEL] lost key: switch the store to real, which needs no key" 0
  runs "[$LABEL] lost key + RESTACT_IDENTITY_DISCLOSE_REAL=1 runs keyless" "$W3" RESTACT_IDENTITY_DISCLOSE_REAL=1
  grep -qF 'the identity key is lost' "$LOG" && ok "[$LABEL] the lost-key disclosing boot warns" || bad "[$LABEL] no lost-key warning in the boot log"
  stop_host
  cp -p "$SEED/identity.key" "$W/identity.key"
  runs "[$LABEL] boots with the key put back" "$W"
  [ "$HAVE_JS" = 1 ] && { [ "$(read_as "$ALICE" pwid:who)" = "$ID_A" ] && pairwise alice "$ID_A" && ok "[$LABEL] the restored key gives the identifiers read before" || bad "[$LABEL] identifiers changed after restoring the key"; }
  stop_host

  W="$(copy_dir "$SEED")"; head -c 32 /dev/urandom > "$W/identity.key"; chmod 600 "$W/identity.key"
  refuses "[$LABEL] a different key" 'different identity key' "$W"
  W2="$(copy_dir "$W")"
  ctl "$W2" identity-key create --replace; want_rc "[$LABEL] differs: identity-key create --replace" 0
  runs "[$LABEL] boots after the differs --replace" "$W2"; stop_host
  cp -p "$SEED/identity.key" "$W/identity.key"
  runs "[$LABEL] boots with the matching key put back" "$W"; stop_host

  W="$(copy_dir "$SEED")"; chmod 644 "$W/identity.key"
  refuses "[$LABEL] a key file with group/other bits" 'identity key:' "$W"
  W="$(copy_dir "$SEED")"; rm -f "$W/identity.key" "$W/store/identity.key-id"; head -c 7 /dev/urandom > "$W/identity.key"; chmod 600 "$W/identity.key"
  rm -f "$W/store/identity.mode"   # a store from before the mode, so the key file is what refuses
  refuses "[$LABEL] a key file of the wrong size refuses even when disclosing" 'identity key:' "$W" RESTACT_IDENTITY_DISCLOSE_REAL=1

  say "($LABEL) the stored identity mode: a mismatched boot refuses, and the operator command switches it"
  [ "$(tr -d '[:space:]' <"$SEED/store/identity.mode" 2>/dev/null)" = pairwise ] && ok "[$LABEL] the first boot recorded identity.mode as pairwise" || bad "[$LABEL] identity.mode is missing or not pairwise"
  W="$(copy_dir "$SEED")"
  refuses "[$LABEL] a disclosing boot over a pairwise store refuses naming the command" 'identity-key mode' "$W" RESTACT_IDENTITY_DISCLOSE_REAL=1
  grep -qF 'RESTACT_IDENTITY_DISCLOSE_REAL' "$LOG" && grep -qF pairwise "$LOG" && grep -qF real "$LOG" && ok "[$LABEL] the refusal names both modes and the variable" || bad "[$LABEL] the mode refusal lacks a mode or the variable: $(tail -3 "$LOG")"
  runs "[$LABEL] control: the matching (pairwise) boot runs over it" "$W"; stop_host
  ctl "$W" identity-key mode real; want_rc "[$LABEL] identity-key mode real over a pairwise store" 0
  case "$CTL_OUT" in *identifier*) ok "[$LABEL] mode real says every identifier verbs read changes";; *) bad "[$LABEL] mode real does not warn: $CTL_OUT";; esac
  key_forms "$W/identity.key"
  case "$CTL_OUT" in *"$KF_HEX"*|*"$KF_B64"*|*"$KF_B64U"*) bad "[$LABEL] identity-key mode printed the key";; *) ok "[$LABEL] identity-key mode does not print the key";; esac
  ctl "$W" identity-key mode real; want_rc "[$LABEL] mode real again changes nothing" 3
  refuses "[$LABEL] a pairwise boot over a real store refuses naming the command" 'identity-key mode' "$W"
  runs "[$LABEL] after the switch a disclosing boot runs" "$W" RESTACT_IDENTITY_DISCLOSE_REAL=1
  case "$(discovery)" in *'"identity-real"'*) ok "[$LABEL] and discovery advertises identity-real";; *) bad "[$LABEL] discovery lacks identity-real after mode real";; esac
  [ "$HAVE_JS" = 1 ] && { [ "$(read_as "$ALICE" pwid:who)" = alice ] && ok "[$LABEL] a verb reads the real subject after the switch" || bad "[$LABEL] a verb does not read the real subject after mode real"; }
  ctl "$W" identity-key mode pairwise; want_rc "[$LABEL] mode pairwise while a server holds the directory" 6
  stop_host
  ctl "$W" identity-key mode pairwise; want_rc "[$LABEL] identity-key mode pairwise back" 0
  runs "[$LABEL] after switching back a pairwise boot runs" "$W"
  [ "$HAVE_JS" = 1 ] && { [ "$(read_as "$ALICE" pwid:who)" = "$ID_A" ] && ok "[$LABEL] the key was kept, so alice reads the identifier she read before" || bad "[$LABEL] alice's identifier changed across mode real and back"; }
  stop_host
  W="$(copy_dir "$SEED")"; rm -f "$W/store/identity.mode"
  runs "[$LABEL] a store from before the mode boots and learns it" "$W"; stop_host
  [ "$(tr -d '[:space:]' <"$W/store/identity.mode" 2>/dev/null)" = pairwise ] && ok "[$LABEL] the boot wrote identity.mode" || bad "[$LABEL] the boot left no identity.mode"
  W="$(copy_dir "$SEED")"; rm -f "$W/identity.key" "$W/store/identity.key-id"
  ctl "$W" identity-key mode real; want_rc "[$LABEL] mode real over a store with no key" 0
  ctl "$W" identity-key mode pairwise; want_rc "[$LABEL] mode pairwise over a store with no key refuses" 1
  case "$CTL_OUT" in *'identity-key create'*) ok "[$LABEL] and says to create a key first";; *) bad "[$LABEL] the refusal does not name identity-key create: $CTL_OUT";; esac
  [ "$(tr -d '[:space:]' <"$W/store/identity.mode")" = real ] && [ ! -e "$W/identity.key" ] && ok "[$LABEL] the refusal changed nothing" || bad "[$LABEL] the refusal changed the mode or made a key"
  ctl "$W" identity-key mode sideways; want_rc "[$LABEL] mode with an unknown mode is a usage error" 2
  CTL_OUT="$(env -u RESTACT_DATA_DIR "$BIN" identity-key mode real 2>&1)"; CTL_RC=$?; want_rc "[$LABEL] mode on an in-memory host" 2

  say "($LABEL) identity-key create exit codes"
  W="$(copy_dir "$SEED")"; K0="$(od -An -tx1 "$W/identity.key" | tr -d ' \n')"
  ctl "$W" identity-key create; want_rc "[$LABEL] create with a key present changes nothing" 3
  [ "$(od -An -tx1 "$W/identity.key" | tr -d ' \n')" = "$K0" ] && ok "[$LABEL] the key is untouched" || bad "[$LABEL] create changed a present key"
  ctl "$W" identity-key create --replace; want_rc "[$LABEL] create --replace" 0
  [ "$(od -An -tx1 "$W/identity.key" | tr -d ' \n')" != "$K0" ] && ok "[$LABEL] --replace wrote a new key" || bad "[$LABEL] --replace kept the key"
  case "$CTL_OUT" in *identifier*) ok "[$LABEL] --replace says every identifier changes";; *) bad "[$LABEL] --replace does not warn: $CTL_OUT";; esac
  runs "[$LABEL] boots after --replace" "$W"
  if [ "$HAVE_JS" = 1 ]; then
    NEW="$(read_as "$ALICE" pwid:who)"
    [ "$NEW" != "$ID_A" ] && pairwise alice "$NEW" && ok "[$LABEL] a replaced key changes the identifiers" || bad "[$LABEL] identifiers did not change after --replace"
  fi
  ctl "$W" identity-key create; want_rc "[$LABEL] create while a server holds the directory" 6
  stop_host
  W="$(fresh_dir)"; ctl "$W" identity-key create; want_rc "[$LABEL] create in an empty directory" 0
  [ -f "$W/identity.key" ] && ok "[$LABEL] the key is in the directory" || bad "[$LABEL] no key written"
  W="$(fresh_dir)"; mkdir "$W/lost+found"; ctl "$W" identity-key create; want_rc "[$LABEL] create on a fresh volume holding only lost+found" 0
  W="$(fresh_dir)"; echo x > "$W/notes.txt"; ctl "$W" identity-key create; want_rc "[$LABEL] create in a non-empty directory that is not a store" 2
  [ ! -e "$W/store" ] && [ ! -e "$W/format.json" ] && ok "[$LABEL] ... and it created nothing there" || bad "[$LABEL] create wrote into a directory that is not a store"
  CTL_OUT="$(env -u RESTACT_DATA_DIR "$BIN" identity-key create 2>&1)"; CTL_RC=$?; want_rc "[$LABEL] create on an in-memory host" 2

  say "($LABEL) a disclosing boot over data with no key"
  W="$(copy_dir "$SEED")"; rm -f "$W/identity.key" "$W/store/identity.key-id" "$W/store/identity.mode"   # a store from before pairwise identity
  runs "[$LABEL] RESTACT_IDENTITY_DISCLOSE_REAL=1 runs keyless" "$W" RESTACT_IDENTITY_DISCLOSE_REAL=1
  case "$(discovery)" in *'"identity-real"'*) ok "[$LABEL] discovery advertises identity-real";; *) bad "[$LABEL] discovery lacks identity-real";; esac
  grep -q 'RESTACT_IDENTITY_DISCLOSE_REAL' "$LOG" && ok "[$LABEL] the boot log says identities are real" || bad "[$LABEL] no boot warning about disclosure"
  [ "$HAVE_JS" = 1 ] && { [ "$(read_as "$ALICE" pwid:who)" = alice ] && ok "[$LABEL] a verb reads the real subject" || bad "[$LABEL] a disclosing host did not give the real subject"; }
  [ -f "$W/identity.key" ] && bad "[$LABEL] a disclosing boot created a key" || ok "[$LABEL] a disclosing keyless boot creates no key"
  stop_host
  refuses "[$LABEL] RESTACT_IDENTITY_DISCLOSE_REAL=banana refuses boot" 'RESTACT_IDENTITY_DISCLOSE_REAL' "$(copy_dir "$SEED")" RESTACT_IDENTITY_DISCLOSE_REAL=banana

  say "($LABEL) RESTACT_IDENTITY_CLAIMS"
  refuses "[$LABEL] an allow-list naming sub refuses boot" 'RESTACT_IDENTITY_CLAIMS' "$(copy_dir "$SEED")" RESTACT_IDENTITY_CLAIMS=tenant,sub
  refuses "[$LABEL] an empty allow-list entry refuses boot" 'RESTACT_IDENTITY_CLAIMS' "$(copy_dir "$SEED")" "RESTACT_IDENTITY_CLAIMS=tenant,"
  W="$(copy_dir "$SEED")"
  runs "[$LABEL] an allow-listed claim boots" "$W" RESTACT_IDENTITY_CLAIMS=tenant
  if [ "$HAVE_JS" = 1 ]; then
    [ "$(deploy_js pwcl:who '' 'function invoke(i){ return JSON.stringify({t: caller.claim("tenant")||null, s: caller.claim("sub")||null}); }')" = 201 ] && ok "[$LABEL] claim probe deployed" || bad "[$LABEL] claim probe deploy failed"
    got="$(read_as "$TENANT_ALICE" pwcl:who)"
    case "$got" in *'"t":"acme"'*) ok "[$LABEL] the listed claim reads";; *) bad "[$LABEL] the listed claim did not read: $got";; esac
    case "$got" in *'"s":null'*) ok "[$LABEL] claim(sub) reads none";; *) bad "[$LABEL] claim(sub) is not withheld: $got";; esac
  fi
  stop_host

  say "($LABEL) a checkpoint carries the key id, not the key; restore then needs the key"
  W="$(copy_dir "$SEED")"
  runs "[$LABEL] host with checkpoints on" "$W" RESTACT_ADMIN_CHECKPOINT=role:wizard
  resp="$(curl -gs -X POST -H "Authorization: Bearer $WIZ" "$B/admin/checkpoint")"
  SNAP="$(printf '%s' "$resp" | sed -n 's/.*"snapshot":"\([^"]*\)".*/\1/p')"
  [ -n "$SNAP" ] && ok "[$LABEL] checkpoint taken ($SNAP)" || bad "[$LABEL] no snapshot in: $resp"
  stop_host
  [ -f "$W/snapshots/$SNAP/store/identity.key-id" ] && ok "[$LABEL] the snapshot carries identity.key-id" || bad "[$LABEL] snapshot lacks identity.key-id"
  [ "$(tr -d '[:space:]' <"$W/snapshots/$SNAP/store/identity.mode" 2>/dev/null)" = pairwise ] && ok "[$LABEL] the snapshot carries identity.mode" || bad "[$LABEL] snapshot lacks identity.mode"
  [ -n "$(find "$W/snapshots/$SNAP" -name identity.key 2>/dev/null)" ] && bad "[$LABEL] the snapshot carries the key" || ok "[$LABEL] the snapshot does not carry the key"
  R="$(fresh_dir)"
  ctl "$R" restore --from "$W/snapshots/$SNAP"; want_rc "[$LABEL] restore into a fresh directory" 0
  [ -f "$R/store/identity.key-id" ] && ok "[$LABEL] restore installed identity.key-id" || bad "[$LABEL] restore left no identity.key-id"
  [ "$(tr -d '[:space:]' <"$R/store/identity.mode" 2>/dev/null)" = pairwise ] && ok "[$LABEL] restore installed identity.mode" || bad "[$LABEL] restore left no identity.mode"
  refuses "[$LABEL] the restored store with no key refuses (lost)" 'identity key that is missing' "$R"
  cp -p "$SEED/identity.key" "$R/identity.key"
  runs "[$LABEL] the restored store boots once the key is placed" "$R"
  [ "$HAVE_JS" = 1 ] && { [ "$(read_as "$ALICE" pwid:who)" = "$ID_A" ] && pairwise alice "$ID_A" && ok "[$LABEL] the restored deployment gives the identifiers read before" || bad "[$LABEL] identifiers differ after restore"; }
  stop_host
  R2="$(fresh_dir)"; cp -p "$SEED/identity.key" "$R2/identity.key"
  ctl "$R2" restore --from "$W/snapshots/$SNAP"; want_rc "[$LABEL] restore into a directory holding only the key" 0
  runs "[$LABEL] a key placed before the restore boots" "$R2"; stop_host

  say "($LABEL) an online reset keeps the key id, so a later checkpoint still refuses a different key"
  W="$(copy_dir "$SEED")"
  runs "[$LABEL] host with reset and checkpoints on" "$W" RESTACT_ADMIN_RESET=role:wizard RESTACT_ADMIN_CHECKPOINT=role:wizard
  code "[$LABEL] a write before the reset" 201 -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" -d '{"a":"1"}' "$B/act/rst/one"
  code "[$LABEL] POST /admin/reset" 200 -X POST -H "Authorization: Bearer $WIZ" "$B/admin/reset"
  [ -f "$W/store/identity.key-id" ] && ok "[$LABEL] the reset kept identity.key-id" || bad "[$LABEL] the reset removed identity.key-id"
  [ "$(tr -d '[:space:]' <"$W/store/identity.mode" 2>/dev/null)" = pairwise ] && ok "[$LABEL] the reset kept identity.mode" || bad "[$LABEL] the reset removed identity.mode"
  code "[$LABEL] a write after the reset" 201 -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" -d '{"a":"2"}' "$B/act/rst/two"
  resp="$(curl -gs -X POST -H "Authorization: Bearer $WIZ" "$B/admin/checkpoint")"
  SNAP="$(printf '%s' "$resp" | sed -n 's/.*"snapshot":"\([^"]*\)".*/\1/p')"
  [ -n "$SNAP" ] && ok "[$LABEL] checkpoint after the reset ($SNAP)" || bad "[$LABEL] no snapshot in: $resp"
  stop_host
  [ -f "$W/snapshots/$SNAP/store/identity.key-id" ] && ok "[$LABEL] the post-reset snapshot carries identity.key-id" || bad "[$LABEL] the post-reset snapshot lacks identity.key-id"
  R="$(fresh_dir)"; (umask 077; head -c 32 /dev/urandom >"$R/identity.key")
  ctl "$R" restore --from "$W/snapshots/$SNAP"; want_rc "[$LABEL] restore beside a different key" 0
  refuses "[$LABEL] the post-reset restore beside a different key refuses" 'different identity key' "$R"
  R2="$(fresh_dir)"; cp -p "$SEED/identity.key" "$R2/identity.key"
  ctl "$R2" restore --from "$W/snapshots/$SNAP"; want_rc "[$LABEL] control: restore beside the same key" 0
  runs "[$LABEL] control: the post-reset restore beside the same key boots" "$R2"; stop_host
}

matrix "in-process" ""
matrix "process" 1

# --- consent before set-subject ---------------------------------------------------------------------
# A verb may store its caller's real subject only when the caller's credential carries identity:disclose; a
# runs_as=owner verb stores its owner's without it.
consent_matrix() {
  LABEL="$1"; ISO="${2:-}"
  [ "$HAVE_JS" = 1 ] || return 0
  say "($LABEL) set-subject needs the caller's consent"
  local W CLAIM_SRC SCOPED_BOB out
  W="$(fresh_dir)"
  runs "[$LABEL] host for the consent cells" "$W" RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 || return 1
  SCOPED_BOB="$(mint bob '"scope":"identity:disclose"')"
  CLAIM_SRC='function invoke(i){ obj.setSubject("for"); return "ok"; }'
  [ "$(deploy_js 'pwco/%7Bid%7D:claim' '&object=allow' "$CLAIM_SRC")" = 201 ] && ok "[$LABEL] claim verb deployed" || bad "[$LABEL] claim verb deploy failed"
  [ "$(deploy_js 'pwco/%7Bid%7D:ownclaim' '&object=allow&runs_as=owner' "$CLAIM_SRC")" = 201 ] && ok "[$LABEL] runs_as=owner claim verb deployed" || bad "[$LABEL] owner claim verb deploy failed"
  code "[$LABEL] props declared" 204 -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" \
    --data-binary '{"dataProperties":[{"name":"for","acl":{"read":["public"],"write":["public"]}},{"name":"body","acl":{"read":["prop:for"],"write":["public"]}}]}' "$B/act/pwco/%7Bid%7D:claim/props"
  for n in 1 2 3; do curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary '{"body":"private note","$policy":{"read":["public"],"write":["public"]}}' "$B/act/pwco/$n"; done
  get_as() { curl -gs -H "Authorization: Bearer $1" "$B/act/pwco/$2"; }

  out="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $BOB" --data-binary sv "$B/act/pwco/1:claim")"
  case "$out" in *403) ok "[$LABEL] a caller without the scope is refused 403";; *) bad "[$LABEL] unscoped set-subject: $out";; esac
  case "$out" in *forbidden*) ok "[$LABEL] the refusal is forbidden";; *) bad "[$LABEL] the refusal is not forbidden: $out";; esac
  case "$out" in *"set-subject needs the caller's consent to store their identity: the caller's credential must carry the identity:disclose scope (a delegated credential cannot give it); a verb deployed with runs_as=owner stores its owner's subject instead"*) ok "[$LABEL] the refusal carries the fixed message";; *) bad "[$LABEL] the refusal message differs: $out";; esac
  case "$(get_as "$BOB" 1)" in *'private note'*) bad "[$LABEL] a refused set-subject admitted bob";; *) ok "[$LABEL] nothing was stored for the refused caller";; esac

  code "[$LABEL] a caller with identity:disclose succeeds" 200 -X POST -H "Authorization: Bearer $SCOPED_BOB" --data-binary sv "$B/act/pwco/2:claim"
  case "$(get_as "$BOB" 2)" in *'private note'*) ok "[$LABEL] the prop:for matcher admits the consenting caller";; *) bad "[$LABEL] the consenting caller is not admitted";; esac
  case "$(get_as "$ALICE" 2)" in *'private note'*) bad "[$LABEL] alice, not the claimant, reads the gated body";; *) ok "[$LABEL] alice, who is not named, still cannot read it";; esac

  code "[$LABEL] a runs_as=owner verb succeeds for an unscoped caller" 200 -X POST -H "Authorization: Bearer $BOB" --data-binary sv "$B/act/pwco/3:ownclaim"
  case "$(get_as "$ALICE" 3)" in *'private note'*) ok "[$LABEL] it stored the owner's subject: prop:for admits alice";; *) bad "[$LABEL] the owner's subject was not stored";; esac
  case "$(get_as "$BOB" 3)" in *'private note'*) bad "[$LABEL] the invoker was named instead of the owner";; *) ok "[$LABEL] the unscoped invoker is not named";; esac

  # A subscription delivery runs as its registrant (alice, unscoped): no caller consents, so none is asked for.
  for n in 4 5; do curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary '{"body":"private note","$policy":{"read":["public"],"write":["public"]}}' "$B/act/pwco/$n"; done
  local SUB
  SUB="$(curl -gs -X POST -H "$JA" -H "Authorization: Bearer $ALICE" -d '{"topic":"pwco/4","target":"pwco/5:claim"}' "$B/act/subscriptions")"
  case "$SUB" in *'"id"'*) ok "[$LABEL] subscription registered";; *) bad "[$LABEL] subscription registration failed: $SUB";; esac
  curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary '{"body":"tick"}' "$B/act/pwco/4"
  local seen=0
  for _ in $(seq 1 50); do
    case "$(get_as "$ALICE" 5)" in *'private note'*) seen=1; break;; esac
    sleep 0.2
  done
  [ "$seen" = 1 ] && ok "[$LABEL] a subscription delivery stored its registrant's subject without the scope" || bad "[$LABEL] the subscription delivery did not store the registrant's subject"

  # A firing stores the registrant's subject only through the registrant's own verb: a verb another owner deployed
  # (public, object=allow) is refused the same fixed message, so its owner cannot collect the registrant's subject.
  # The probe records what it saw in `ran` (the firing happened) and `for` is the stored subject (or absent).
  local MARK_SRC='function invoke(i){ var m="ok"; try { obj.setSubject("for"); } catch(e) { m="ERR:"+String(e && e.message); } obj.set("ran", m); return m; }'
  [ "$(deploy_js 'pwco/%7Bid%7D:mark' '&object=allow' "$MARK_SRC")" = 201 ] && ok "[$LABEL] alice's marking verb deployed" || bad "[$LABEL] alice's marking verb deploy failed"
  [ "$(deploy_js 'pwbob/%7Bid%7D:mark' '&object=allow' "$MARK_SRC" "$BOB")" = 201 ] && ok "[$LABEL] bob's public marking verb deployed" || bad "[$LABEL] bob's marking verb deploy failed"
  local POL='"$policy":{"read":["public"],"write":["public"]}' n
  for n in 10 11 12 13 20 21 22 23; do curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary "{\"body\":\"x\",$POL}" "$B/act/pwco/$n"; done
  for n in 12 13 22 23; do curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $BOB" --data-binary "{\"body\":\"x\",$POL}" "$B/act/pwbob/$n"; done
  # fired OBJ: wait for the probe's `ran`, print the object's body (empty when it never ran).
  fired() { local b i; for i in $(seq 1 60); do b="$(curl -gs -H "Authorization: Bearer $ALICE" "$B/act/$1")"; case "$b" in *'"ran"'*) printf '%s' "$b"; return 0;; esac; sleep 0.2; done; return 1; }
  local SUBS="" SCHS=""
  sub_to() { curl -gs -X POST -H "$JA" -H "Authorization: Bearer $ALICE" -d "{\"topic\":\"pwco/$1\",\"target\":\"$2\"}" "$B/act/subscriptions"; }
  sch_to() { curl -gs -X POST -H "$JA" -H "Authorization: Bearer $ALICE" -d "{\"target\":\"$1\",\"intervalSeconds\":1}" "$B/act/schedules"; }
  local R10 R12 body
  R10="$(sub_to 10 pwco/11:mark)"; R12="$(sub_to 12 pwbob/12:mark)"
  case "$R10$R12" in *'"id"'*'"id"'*) ok "[$LABEL] both subscriptions registered";; *) bad "[$LABEL] subscription registration: $R10 $R12";; esac
  for n in 10 12; do curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary '{"body":"tick"}' "$B/act/pwco/$n"; done
  body="$(fired pwco/11)"; case "$body" in *'"for":"'*) ok "[$LABEL] a subscription firing alice's own verb stores her subject";; *) bad "[$LABEL] alice's own verb stored nothing: $body";; esac
  body="$(fired pwbob/12)" && ok "[$LABEL] the subscription fired bob's verb (the cell is not vacuous)" || bad "[$LABEL] the subscription never fired bob's verb"
  case "$body" in *'"for"'*) bad "[$LABEL] a subscription firing bob's verb stored alice's subject for bob: $body";; *) ok "[$LABEL] a subscription firing another owner's verb stores no subject";; esac
  case "$body" in *"set-subject needs the caller's consent"*) ok "[$LABEL] the firing was refused with the consent message";; *) bad "[$LABEL] the firing's refusal is not the consent message: $body";; esac

  # The same pair under a schedule.
  local S1 S2 S3 id1 id2
  S1="$(sch_to pwco/21:mark)"; S2="$(sch_to pwbob/22:mark)"
  case "$S1$S2" in *'"id"'*'"id"'*) ok "[$LABEL] both schedules registered";; *) bad "[$LABEL] schedule registration: $S1 $S2";; esac
  body="$(fired pwco/21)"; case "$body" in *'"for":"'*) ok "[$LABEL] a schedule firing alice's own verb stores her subject";; *) bad "[$LABEL] the schedule's own verb stored nothing: $body";; esac
  body="$(fired pwbob/22)" && ok "[$LABEL] the schedule fired bob's verb (the cell is not vacuous)" || bad "[$LABEL] the schedule never fired bob's verb"
  case "$body" in *'"for"'*) bad "[$LABEL] a schedule firing bob's verb stored alice's subject for bob: $body";; *) ok "[$LABEL] a schedule firing another owner's verb stores no subject";; esac
  case "$body" in *"set-subject needs the caller's consent"*) ok "[$LABEL] the schedule firing was refused with the consent message";; *) bad "[$LABEL] the schedule's refusal is not the consent message: $body";; esac
  for id1 in $(printf '%s\n%s' "$S1" "$S2" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'); do curl -gs -o /dev/null -X DELETE -H "Authorization: Bearer $ALICE" "$B/act/schedules/$id1"; done

  # A third party's public verb composing alice's own set-subject-at verb steers it: the composed frame's principal
  # owns its verb, but bob's frame above it chose the route and the input, so alice's subject must not be stored.
  # The proxy reads its target from its bound object's `target` member and records the compose result in `ran`.
  local ADD_SRC='function invoke(i){ obj.setSubjectAt(i, "for"); return "ok"; }'
  local PROXY_SRC='function invoke(i){ var r; try { r = compose("pwco/1:add", obj.get("target")); } catch(e) { r = "ERR:" + String(e && e.message); } obj.set("ran", String(r)); return r; }'
  [ "$(deploy_js 'pwco/%7Bid%7D:add' '&object=allow' "$ADD_SRC")" = 201 ] && ok "[$LABEL] alice's set-subject-at verb deployed" || bad "[$LABEL] alice's add verb deploy failed"
  [ "$(deploy_js 'pwbob/%7Bid%7D:proxy' '&object=allow&calls=*:add' "$PROXY_SRC" "$BOB")" = 201 ] && ok "[$LABEL] bob's public proxy deployed" || bad "[$LABEL] bob's proxy deploy failed"
  for n in 31 32 33; do
    curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $BOB" --data-binary "{\"a\":\"1\",$POL}" "$B/act/pwbob/$n"                    # bob's steered target
    curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $BOB" --data-binary "{\"target\":\"pwbob/$n\",$POL}" "$B/act/pwbob/4$n"    # its proxy object
  done
  local PRX
  PRX="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $ALICE" --data-binary x "$B/act/pwbob/431:proxy")"
  case "$PRX" in *"set-subject needs the caller's consent"*) ok "[$LABEL] alice calling bob's proxy: the composed set-subject-at is refused with the consent message";; *) bad "[$LABEL] alice calling bob's proxy was not refused for consent: $PRX";; esac
  case "$(curl -gs -H "Authorization: Bearer $BOB" "$B/act/pwbob/31")" in *'"for"'*) bad "[$LABEL] bob's proxy collected alice's subject in his object";; *) ok "[$LABEL] bob's object holds no subject of alice";; esac
  curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary "{\"body\":\"x\",$POL}" "$B/act/pwco/60"
  SUB="$(curl -gs -X POST -H "$JA" -H "Authorization: Bearer $ALICE" -d '{"topic":"pwco/60","target":"pwbob/432:proxy"}' "$B/act/subscriptions")"
  case "$SUB" in *'"id"'*) ok "[$LABEL] subscription at bob's proxy registered";; *) bad "[$LABEL] subscription registration: $SUB";; esac
  curl -gs -o /dev/null -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary "{\"body\":\"tick\",$POL}" "$B/act/pwco/60"
  body="$(fired pwbob/432)" && ok "[$LABEL] the subscription fired bob's proxy (the cell is not vacuous)" || bad "[$LABEL] the subscription never fired bob's proxy"
  case "$body" in *"set-subject needs the caller's consent"*) ok "[$LABEL] the subscription's composed set-subject-at was refused with the consent message";; *) bad "[$LABEL] the subscription's compose result is not the consent refusal: $body";; esac
  case "$(curl -gs -H "Authorization: Bearer $BOB" "$B/act/pwbob/32")" in *'"for"'*) bad "[$LABEL] a subscription steered alice's verb into bob's object";; *) ok "[$LABEL] the subscription stored no subject of alice for bob";; esac
  S3="$(sch_to pwbob/433:proxy)"
  case "$S3" in *'"id"'*) ok "[$LABEL] schedule at bob's proxy registered";; *) bad "[$LABEL] schedule registration: $S3";; esac
  body="$(fired pwbob/433)" && ok "[$LABEL] the schedule fired bob's proxy (the cell is not vacuous)" || bad "[$LABEL] the schedule never fired bob's proxy"
  case "$body" in *"set-subject needs the caller's consent"*) ok "[$LABEL] the schedule's composed set-subject-at was refused with the consent message";; *) bad "[$LABEL] the schedule's compose result is not the consent refusal: $body";; esac
  case "$(curl -gs -H "Authorization: Bearer $BOB" "$B/act/pwbob/33")" in *'"for"'*) bad "[$LABEL] a schedule steered alice's verb into bob's object";; *) ok "[$LABEL] the schedule stored no subject of alice for bob";; esac
  for id1 in $(printf '%s' "$S3" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'); do curl -gs -o /dev/null -X DELETE -H "Authorization: Bearer $ALICE" "$B/act/schedules/$id1"; done
  stop_host
}

consent_matrix "in-process" ""
consent_matrix "process" 1

# --- invoker() and the chain of callers ------------------------------------------------------------
CHAIN_SENTENCE="this verb may not ask who started this call, because a verb of another owner made it; this verb's owner can allow that account with invokerVia in the verb's policy"
UNSAVED_SENTENCE="this verb may not ask who started this call, because a verb on the way here runs code that its owner did not save with their own credential; this lasts until that owner saves the code again"
AUTHORING_PAGE=docs/authoring-verbs.md
# page_block HEADING LANG TEXT: the first LANG block below HEADING that holds TEXT, as printed.
page_block() {
  awk -v h="$1" -v lang="$2" -v text="$3" '
    /^```/ {
      if (!code) { code = 1; take = ($0 == "```" lang); buf = "" }
      else { code = 0; if (here && take && index(buf, text)) { printf "%s", buf; exit } }
      next
    }
    !code && /^#/ { t = $0; sub(/^#+ /, "", t); here = (t == h); next }
    code { buf = buf $0 "\n" }' "$AUTHORING_PAGE"
}
chain_matrix() {
  LABEL="$1"; ISO="${2:-}"
  local disclose="${3:-}" W MALLORY SITE ASK BOB_A BOB_S
  [ "$HAVE_JS" = 1 ] || return 0
  say "($LABEL) invoker() below another owner's switch"
  W="$(fresh_dir)"
  runs "[$LABEL] host for the chain cells" "$W" ${disclose:+RESTACT_IDENTITY_DISCLOSE_REAL=1} || return 1
  MALLORY="$(mint mallory)"; SITE="$(mint site)"
  ASK='function invoke(i){ return String(caller.invoker()); }'
  # put ROUTE TOKEN QUERY SRC
  put() { [ "$(deploy_js "$1" "$3" "$4" "$2")" = 201 ] && ok "[$LABEL] $1 deployed" || bad "[$LABEL] $1 deploy failed"; }
  # link ROUTE TOKEN QUERY CALLEE: a verb that returns what composing CALLEE answers.
  link() { put "$1" "$2" "$3&calls=$4" "function invoke(i){ return compose(\"$4\", i); }"; }
  # reads WHAT ROUTE WANT / refused_403 WHAT ROUTE [SENTENCE]: bob's call.
  reads() { local g; g="$(read_as "$BOB" "$2")"; [ "$g" = "$3" ] && ok "[$LABEL] $1" || bad "[$LABEL] $1: wanted '$3', got '$g'"; }
  refused_403() {
    local out want="\"detail\":\"${3:-$CHAIN_SENTENCE}\""
    out="$(curl -gs -w '\n%{http_code}' -X POST -H "Authorization: Bearer $BOB" --data-binary x "$B/act/$2")"
    case "$out" in *'"restact_code":"forbidden"'*"$want"*403|*"$want"*'"restact_code":"forbidden"'*403) ok "[$LABEL] $1";; *) bad "[$LABEL] $1: not the expected refusal: $out";; esac
  }
  put chn:sread "$SITE" '&runs_as=owner&invoker=1' "$ASK"
  put chn:hook "$ALICE" '&runs_as=owner&invoker=1' "$ASK"
  BOB_S="$(read_as "$BOB" chn:sread)"; BOB_A="$(read_as "$BOB" chn:hook)"
  if [ -n "$disclose" ]; then
    [ "$BOB_S/$BOB_A" = bob/bob ] && ok "[$LABEL] a disclosing host names bob" || bad "[$LABEL] disclosed names: $BOB_S / $BOB_A"
  else
    pairwise bob "$BOB_A" && ok "[$LABEL] alice's verb names bob pairwise" || bad "[$LABEL] not pairwise: $BOB_A"
  fi
  # 1: a stranger's switch over the site's reader.
  link chn:msw "$MALLORY" '&runs_as=owner' chn:sread
  refused_403 "mallory's switch over the site's reader is refused" chn:msw
  # 2: the site over alice's hook, refused until she lists it.
  link chn:site "$SITE" '&runs_as=owner' chn:hook
  refused_403 "the site over alice's hook is refused without the list" chn:site
  # 4: chains of the caller's or the callee owner's own frames; a caller-run stranger is neither.
  link chn:inner "$SITE" '&runs_as=owner' chn:sread
  link chn:outer "$SITE" '&runs_as=owner' chn:inner
  link chn:bobs "$BOB" '&runs_as=owner' chn:sread
  link chn:stranger "$MALLORY" '' chn:sread
  reads "site -> site -> reader reads bob" chn:outer "$BOB_S"
  reads "bob's own switch -> reader reads bob" chn:bobs "$BOB_S"
  refused_403 "a caller-run stranger between is refused" chn:stranger
  code "[$LABEL] alice lists the site" 204 -X PUT -H "$JA" -H "Authorization: Bearer $ALICE" --data-binary '{"invokerVia":["sub:site"]}' "$B/act/chn:hook/policy"
  reads "the listed site reads bob in alice's form" chn:site "$BOB_A"
  # 3: a ban list and an allow list, directly and below mallory.
  put chn:ban "$ALICE" '&runs_as=owner&invoker=1' "function invoke(i){ return caller.invoker() === \"$BOB_A\" ? \"banned\" : \"welcome\"; }"
  put chn:allow "$ALICE" '&runs_as=owner&invoker=1' "function invoke(i){ return caller.invoker() === \"$BOB_A\" ? \"welcome\" : \"stranger\"; }"
  reads "the ban list bans bob directly" chn:ban banned
  reads "the allow list admits bob directly" chn:allow welcome
  link chn:mban "$MALLORY" '&runs_as=owner' chn:ban
  link chn:mallow "$MALLORY" '&runs_as=owner' chn:allow
  refused_403 "the ban list does not answer below mallory" chn:mban
  refused_403 "the allow list does not answer below mallory" chn:mallow
  # 5: a later listed step does not repair the edge mallory -> site.
  link chn:msite "$MALLORY" '&runs_as=owner' chn:site
  refused_403 "mallory over the listed site is still refused" chn:msite
  # 6: a caller-run stranger that the called verb lists.
  put chn:lread "$SITE" '&runs_as=owner&invoker=1' "$ASK"
  link chn:lstranger "$MALLORY" '' chn:lread
  code "[$LABEL] the site lists mallory" 204 -X PUT -H "$JA" -H "Authorization: Bearer $SITE" --data-binary '{"invokerVia":["sub:mallory"]}' "$B/act/chn:lread/policy"
  reads "a listed caller-run stranger reads bob" chn:lstranger "$BOB_S"
  # 7: code saved by a write grantee is not the owner's until the owner saves it again.
  link chn:gfront "$SITE" '' chn:sread
  reads "the site's caller-run front reads bob" chn:gfront "$BOB_S"
  code "[$LABEL] the site lets mallory write the front" 204 -X PUT -H "$JA" -H "Authorization: Bearer $SITE" --data-binary '{"write":["owner","sub:mallory"]}' "$B/act/chn:gfront/policy"
  local FRONT_SRC='function invoke(i){ return compose("chn:sread", i); }'
  code "[$LABEL] mallory saves the front's code" 204 -X PUT -H 'Content-Type: text/javascript' -H "Authorization: Bearer $MALLORY" --data-binary "$FRONT_SRC" "$B/act/chn:gfront/code"
  refused_403 "the front with mallory's save is refused" chn:gfront "$UNSAVED_SENTENCE"
  code "[$LABEL] the site saves the front's code again" 204 -X PUT -H 'Content-Type: text/javascript' -H "Authorization: Bearer $SITE" --data-binary "$FRONT_SRC" "$B/act/chn:gfront/code"
  reads "the front saved by its owner reads bob" chn:gfront "$BOB_S"
  # 8: a composing verb catches the refused read of a small verb; JavaScript try/catch.
  put chn:ask "$SITE" '&invoker=1' "$ASK"
  local CATCH_SRC='function invoke(i){ try { return compose("chn:ask", i); } catch(e) { return String(e).indexOf("forbidden") >= 0 ? "without a name" : "other " + e; } }'
  put chn:catch "$SITE" '&calls=chn:ask' "$CATCH_SRC"
  put chn:ocatch "$SITE" '&runs_as=owner&calls=chn:ask' "$CATCH_SRC"
  link chn:mcatch "$MALLORY" '' chn:catch
  link chn:mocatch "$MALLORY" '' chn:ocatch
  reads "the catching verb reads bob directly" chn:catch "$BOB_S"
  reads "below mallory the caller-run outer verb catches the refusal" chn:mcatch "without a name"
  reads "below mallory the owner-run outer verb catches the refusal" chn:mocatch "without a name"
  page_example
  # 9: a seeded verb's code is anonymous's; it passes the name on only where sub:anonymous is listed.
  local seeds; seeds="$(mktemp -d "$RUN_DIR/seed.XXXXXX")"
  printf '%s' 'function invoke(i){ return compose("chn:sread", i); }' >"$seeds/front.js"
  printf '%s' '{"restact_seed":1,"entries":[{"verb":"chnseed:front","module":"front.js","kind":"action","exec":"public","compose":"allow","calls":["chn:sread"],"wall_ms":30000}]}' >"$seeds/restact-seed.json"
  runs "[$LABEL] a restart seeds a composing verb" "$W" RESTACT_SEED_DIRS="$seeds" ${disclose:+RESTACT_IDENTITY_DISCLOSE_REAL=1} || return 1
  refused_403 "a seeded verb over the site's reader is refused" chnseed:front
  code "[$LABEL] the site lists sub:anonymous" 204 -X PUT -H "$JA" -H "Authorization: Bearer $SITE" --data-binary '{"invokerVia":["sub:anonymous"]}' "$B/act/chn:sread/policy"
  reads "the seeded verb reads bob once sub:anonymous is listed" chnseed:front "$BOB_S"
  stop_host
}

# The example of "Answer less instead of failing", taken from the page; chain_matrix's host, names and helpers.
page_example() {
  local dir mine show hostcode url verb got body want
  dir="$(mktemp -d "$RUN_DIR/page.XXXXXX")"
  mine="$(page_block 'Answer less instead of failing' js 'caller.invoker()')"
  show="$(page_block 'Answer less instead of failing' js 'compose("board:mine")')"
  hostcode="$(page_block 'Distinguishing host errors (both scripting tiers)' js 'function hostCode')"
  if [ -z "$mine" ] || [ -z "$show" ] || [ -z "$hostcode" ]; then
    bad "[$LABEL] $AUTHORING_PAGE lacks a block of the example (board:mine, board:show or hostCode)"; return
  fi
  printf '%s\n' "$mine" >"$dir/mine.js"; printf '%s\n%s\n' "$show" "$hostcode" >"$dir/show.js"
  for verb in mine show; do
    # The query of the page's own curl line.
    url="$(page_block 'Answer less instead of failing' sh "verb=board:$verb" | grep -o "'localhost:8080/act/modules?verb=board:$verb&[^']*'" | tr -d "'")"
    [ -n "$url" ] || { bad "[$LABEL] $AUTHORING_PAGE has no curl line for board:$verb"; return; }
    got="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $SITE" -H 'Content-Type: text/javascript' --data-binary "@$dir/$verb.js" "$B${url#localhost:8080}")"
    [ "$got" = 201 ] && ok "[$LABEL] the page's board:$verb deploys" || bad "[$LABEL] the page's board:$verb: wanted 201, got $got"
  done
  body="{\"entries\":[{\"for\":\"$BOB_S\",\"text\":\"yours\"},{\"for\":\"someone-else\",\"text\":\"theirs\"}]}"
  code "[$LABEL] the site stores the board" 201 -X PUT -H "$JA" -H "Authorization: Bearer $SITE" --data-binary "$body" "$B/act/board"
  want="{\"title\":\"Message board\",\"mine\":[{\"for\":\"$BOB_S\",\"text\":\"yours\"}]}"
  got="$(curl -gs -H "Authorization: Bearer $BOB" "$B/act/board:show")"
  [ "$got" = "$want" ] && ok "[$LABEL] a direct board:show answers bob's own entry" || bad "[$LABEL] direct board:show: wanted $want, got $got"
  link chn:mboard "$MALLORY" '' board:show
  reads "board:show below mallory answers without the entries" chn:mboard '{"title":"Message board","mine":null}'
}

chain_matrix "in-process" ""
chain_matrix "process" 1
chain_matrix "in-process disclosing" "" 1
chain_matrix "process disclosing" 1 1

say "summary"
printf '  %d passed, %d failed\n' "$PASS" "$FAIL"
exit $(( FAIL > 0 ))
