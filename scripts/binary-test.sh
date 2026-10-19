#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Binary / blob object values (ADR-0053) end-to-end, on BOTH executor backends.
#
# A non-JSON Content-Type on a bare-object PUT stores the body as the object's binary
# representation (content-addressed blob + a `$blob` reference); a GET serves the bytes
# back with the stored Content-Type, byte-identical, with a content-hash ETag. The
# `RESTACT_MAX_BLOB_BYTES` cap rejects an oversized upload (413). Builds + starts its
# own host over a durable data dir (so the blob store + isolation work).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"; cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-binary.log"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/restact-binary-tmp.XXXXXX")"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }
body() { local d="$1" w="$2"; shift 2; local b; b="$(curl -gs "$@")"; case "$b" in *"$w"*) ok "$d";; *) bad "$d — wanted body *$w* (got: $b)";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; rm -rf "$TMP"; }
trap cleanup EXIT

start_host() {  # start_host [extra KEY=VAL env...]
  stop_host; [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-binary.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" RESTACT_MAX_BLOB_BYTES=1048576 "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

run_matrix() {  # run_matrix <label> [extra env...]
  local label="$1"; shift
  say "Binary object values — $label"
  start_host "$@" || return
  # A tiny PNG-ish payload (binary, with a NUL + CR to ensure it is not valid JSON).
  printf '\x89PNG\r\n\x1a\nhello-\x00-avatar' > "$TMP/avatar.png"
  code "[$label] PUT binary avatar (image/png)" 204 \
       -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar.png" "$B/v1/users/alice/avatar"
  hdr  "[$label] GET avatar serves image/png" "image/png" -X GET "$B/v1/users/alice/avatar"
  hdr  "[$label] GET avatar carries an ETag" "etag:" -X GET "$B/v1/users/alice/avatar"
  hdr  "[$label] GET avatar is private-cacheable" "cache-control: private, max-age=3600" -X GET "$B/v1/users/alice/avatar"
  hdr  "[$label] GET avatar varies on Authorization" "vary: authorization" -X GET "$B/v1/users/alice/avatar"
  curl -gs "$B/v1/users/alice/avatar" -o "$TMP/back.png"
  if cmp -s "$TMP/avatar.png" "$TMP/back.png"; then
    ok "[$label] avatar round-trips byte-identical"
  else
    bad "[$label] avatar bytes differ after round-trip"
  fi
  # Conditional GET: the content-hash ETag drives a 304 on a matching If-None-Match.
  ET="$(curl -gs -o /dev/null -D - -X GET "$B/v1/users/alice/avatar" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  code "[$label] conditional GET (If-None-Match → 304)" 304 -X GET -H "If-None-Match: $ET" "$B/v1/users/alice/avatar"
  hdr  "[$label] 304 refreshes Cache-Control" "cache-control: private, max-age=3600" -X GET -H "If-None-Match: $ET" "$B/v1/users/alice/avatar"
  # Overwrite: a second binary PUT replaces the stored bytes.
  printf 'COMPLETELY-NEW-avatar-bytes' > "$TMP/avatar2.png"
  code "[$label] overwrite avatar" 204 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar2.png" "$B/v1/users/alice/avatar"
  curl -gs "$B/v1/users/alice/avatar" -o "$TMP/back2.png"
  if cmp -s "$TMP/avatar2.png" "$TMP/back2.png"; then
    ok "[$label] overwrite serves the new bytes"
  else
    bad "[$label] overwrite did not replace the bytes"
  fi
  # An oversized upload is refused (413) by the RESTACT_MAX_BLOB_BYTES cap.
  head -c 2000000 /dev/zero > "$TMP/big.bin"
  code "[$label] PUT over the blob cap → 413" 413 \
       -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/big.bin" "$B/v1/users/alice/big"
  # A JSON PUT to a different object still works (the binary branch is Content-Type-gated).
  code "[$label] JSON PUT still works" 204 \
       -X PUT -H 'Content-Type: application/json' -d '{"name":"alice"}' "$B/v1/users/alice"

  # ADR-0053 verb capability: an UPLOADED verb reads the bound object's binary value
  # via `object::get-bytes` / `get-bytes-at` (the WIT path, distinct from NativeCtx).
  # obj-probe `bytes` renders `type=<ct> len=<n>`; skipped when cargo-component is absent.
  if [ -n "$OP" ]; then
    # A fresh, known-length payload so the reported length is deterministic.
    printf 'PNGDATA12345' > "$TMP/known.png"   # 12 bytes
    code "[$label] PUT known avatar (12 bytes)" 204 \
         -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/known.png" "$B/v1/users/carol/avatar"
    code "[$label] deploy users/carol/avatar:probe (action)" 201 \
         -X POST --data-binary @"$OP" "$B/v1/modules?verb=users/carol/avatar:probe&kind=action&$WALL"
    body "[$label] VERB object.get-bytes reads this blob" 'type=image/png len=12' \
         -X POST --data-binary 'bytes' "$B/v1/users/carol/avatar:probe"
    # get-bytes-at: a verb bound elsewhere reads a FOREIGN object's blob, ACL-gated.
    code "[$label] deploy tools:probe (action)" 201 \
         -X POST --data-binary @"$OP" "$B/v1/modules?verb=tools:probe&kind=action&$WALL"
    body "[$label] VERB object.get-bytes-at reads foreign blob" 'type=image/png len=12' \
         -X POST --data-binary 'bytesat users/carol/avatar' "$B/v1/tools:probe"
    # A non-binary object yields <none> (the JSON-valued users/alice has no $blob).
    body "[$label] get-bytes-at on a non-binary object → <none>" '<none>' \
         -X POST --data-binary 'bytesat users/alice' "$B/v1/tools:probe"
  fi
}

cargo build -q -p restactd || { echo "build failed"; exit 1; }
# Build obj-probe (cargo-component) for the verb-level get-bytes assertions; if it is
# unavailable (fresh checkout without cargo-component), skip those assertions only.
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
if ! ( cd examples/obj-probe && cargo component build --release >/dev/null 2>&1 ); then
  say "obj-probe build unavailable — skipping verb-level get-bytes assertions"
  OP=
fi
run_matrix "in-process"
run_matrix "process-isolation" RESTACT_ISOLATION=process

# Per-tenant STORAGE quota (ADR-0053, RESTACT_QUOTA_STORAGE_BYTES): a blob is metered
# against a dedicated storage dimension (not fuel), checked BEFORE the write → over-cap
# PUT is 429. Cap = 1500 bytes; each PUT below is ~1000 bytes.
say "Storage quota — RESTACT_QUOTA_STORAGE_BYTES bounds cumulative blob bytes"
start_host RESTACT_QUOTA_STORAGE_BYTES=1500 || true
head -c 1000 /dev/zero > "$TMP/k1.bin"
code "[quota] 1st blob (1000B, under 1500 cap) -> 204" 204 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/v1/store/a"
code "[quota] 2nd blob (→2000B, over cap) -> 429" 429 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/v1/store/b"
# ADR-0057 signaling: a STORAGE 429 is not a "wait and retry" condition (stored
# bytes don't expire with time), so it names the dimension and carries NO
# Retry-After — unlike a windowed fuel/calls 429.
sresp="$(curl -gsi -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/v1/store/c")"
case "$sresp" in
  *'per-tenant storage quota exhausted'*) ok "[quota] storage 429 names the storage dimension" ;;
  *) bad "[quota] storage 429 detail: $(printf '%s' "$sresp" | tail -1)" ;;
esac
if printf '%s' "$sresp" | grep -qi '^retry-after:'; then
  bad "[quota] storage 429 must not promise a Retry-After"
else
  ok "[quota] storage 429 carries no Retry-After (waiting never helps)"
fi
# A JSON PUT is unaffected by the storage cap (storage ≠ compute/calls).
code "[quota] JSON PUT unaffected by storage cap -> 204" 204 \
     -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/v1/store/json"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
