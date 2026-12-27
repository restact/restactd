#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init binary; LOG="$RUN_DIR/host.log"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/restact-binary-tmp.XXXXXX")"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }
body() { local d="$1" w="$2"; shift 2; local b; b="$(curl -gs "$@")"; case "$b" in *"$w"*) ok "$d";; *) bad "$d — wanted body *$w* (got: ${b:0:300})";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local b; b="$(curl -gs "$@")"; case "$b" in *"$w"*) bad "$d — body unexpectedly has *$w* (got: ${b:0:300})";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; rm -rf "$TMP"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {  # start_host [extra KEY=VAL env...]
  stop_host
  if [ -z "${KEEP_DATA:-}" ]; then
    [ -n "$DATA" ] && rm -rf "$DATA"
    DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-binary.XXXXXX")"
  fi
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
  code "[$label] PUT binary avatar (image/png)" 201 \
       -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar.png" "$B/act/users/alice/avatar"
  hdr  "[$label] GET avatar serves image/png" "image/png" -X GET "$B/act/users/alice/avatar"
  hdr  "[$label] GET avatar carries an ETag" "etag:" -X GET "$B/act/users/alice/avatar"
  hdr  "[$label] GET avatar is private-cacheable" "cache-control: private, max-age=3600" -X GET "$B/act/users/alice/avatar"
  hdr  "[$label] GET avatar varies on Authorization" "vary: Authorization" -X GET "$B/act/users/alice/avatar"
  curl -gs "$B/act/users/alice/avatar" -o "$TMP/back.png"
  if cmp -s "$TMP/avatar.png" "$TMP/back.png"; then
    ok "[$label] avatar round-trips byte-identical"
  else
    bad "[$label] avatar bytes differ after round-trip"
  fi
  # Conditional GET: the content-hash ETag drives a 304 on a matching If-None-Match.
  ET="$(curl -gs -o /dev/null -D - -X GET "$B/act/users/alice/avatar" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  code "[$label] conditional GET (If-None-Match → 304)" 304 -X GET -H "If-None-Match: $ET" "$B/act/users/alice/avatar"
  hdr  "[$label] 304 refreshes Cache-Control" "cache-control: private, max-age=3600" -X GET -H "If-None-Match: $ET" "$B/act/users/alice/avatar"
  # ADR-0148 (restact#252): a binary object's ETag is an opaque keyed tag covering its
  # `$policy` and content type, not the content hash.
  local eo="etag/bin" e0 e1 e2 asha
  asha="$(sha256sum "$TMP/avatar.png" | cut -d' ' -f1)"
  code "[$label] ADR-0148: PUT $eo (image/png)" 201 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar.png" "$B/act/$eo"
  e0="$(curl -gs -o /dev/null -D - "$B/act/$eo" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  if [ -n "$e0" ] && [ "$e0" != "\"$asha\"" ]; then ok "[$label] ADR-0148: the binary tag is not the content hash"; else bad "[$label] ADR-0148: the binary tag is the content hash ($e0)"; fi
  code "[$label] ADR-0148: a 304 repeats the tag" 304 -H "If-None-Match: $e0" "$B/act/$eo"
  code "[$label] ADR-0148: a JSON \$policy PUT on a binary object" 204 -X PUT -H 'Content-Type: application/json' -d '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/$eo"
  e1="$(curl -gs -o /dev/null -D - "$B/act/$eo" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  if [ -n "$e1" ] && [ "$e1" != "$e0" ]; then ok "[$label] ADR-0148: a \$policy write changed the binary tag"; else bad "[$label] ADR-0148: binary tag unchanged by a \$policy write ($e0 -> $e1)"; fi
  code "[$label] ADR-0148: binary PUT with the pre-policy tag -> 412" 412 -X PUT -H 'Content-Type: image/png' -H "If-Match: $e0" --data-binary @"$TMP/avatar.png" "$B/act/$eo"
  code "[$label] ADR-0148: DELETE with the pre-policy tag -> 412" 412 -X DELETE -H "If-Match: $e0" "$B/act/$eo"
  code "[$label] ADR-0148: binary PUT with the current tag -> 204" 204 -X PUT -H 'Content-Type: image/png' -H "If-Match: $e1" --data-binary @"$TMP/avatar.png" "$B/act/$eo"
  e2="$(curl -gs -o /dev/null -D - "$B/act/$eo" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  code "[$label] ADR-0148: DELETE with the current tag -> 204" 204 -X DELETE -H "If-Match: $e2" "$B/act/$eo"
  code "[$label] ADR-0148: PUT $eo again (image/png)" 201 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar.png" "$B/act/$eo"
  e0="$(curl -gs -o /dev/null -D - "$B/act/$eo" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  code "[$label] ADR-0148: the same bytes as image/jpeg" 204 -X PUT -H 'Content-Type: image/jpeg' --data-binary @"$TMP/avatar.png" "$B/act/$eo"
  e1="$(curl -gs -o /dev/null -D - "$B/act/$eo" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  if [ -n "$e1" ] && [ "$e1" != "$e0" ]; then ok "[$label] ADR-0148: another content type changed the binary tag"; else bad "[$label] ADR-0148: binary tag unchanged by a content-type change ($e0 -> $e1)"; fi
  # Overwrite: a second binary PUT replaces the stored bytes.
  printf 'COMPLETELY-NEW-avatar-bytes' > "$TMP/avatar2.png"
  code "[$label] overwrite avatar" 204 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar2.png" "$B/act/users/alice/avatar"
  # A tab is legal in an HTTP field value but never in a content type: the blob write refuses it (ADR-0126 D3).
  code "[$label] PUT blob with a tab in its Content-Type" 422 -X PUT -H $'Content-Type: image/png\tx' --data-binary @"$TMP/avatar2.png" "$B/act/users/alice/tabbed"
  code "[$label] the refused tabbed blob was not stored" 404 -X GET "$B/act/users/alice/tabbed"
  body "[$label] the tabbed Content-Type is invalid-input" 'invalid-input' -X PUT -H $'Content-Type: image/png\tx' --data-binary @"$TMP/avatar2.png" "$B/act/users/alice/tabbed"
  # restact#660: a non-empty body with no Content-Type is refused, not read as a JSON merge.
  # '-H "Content-Type:"' removes the header curl would add for --data-binary.
  code "[$label] unlabelled JSON PUT is refused" 415 -X PUT -H 'Content-Type:' --data-binary '{"k":"v"}' "$B/act/nolabel660/a"
  body "[$label] the unlabelled PUT is an invalid-input problem" 'invalid-input' -X PUT -H 'Content-Type:' --data-binary '{"k":"v"}' "$B/act/nolabel660/a"
  code "[$label] the refused unlabelled PUT wrote nothing" 404 -X GET "$B/act/nolabel660/a"
  code "[$label] the same body labelled application/json merges" 201 -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v"}' "$B/act/nolabel660/a"
  curl -gs "$B/act/users/alice/avatar" -o "$TMP/back2.png"
  if cmp -s "$TMP/avatar2.png" "$TMP/back2.png"; then
    ok "[$label] overwrite serves the new bytes"
  else
    bad "[$label] overwrite did not replace the bytes"
  fi
  # An oversized upload is refused (413) by the RESTACT_MAX_BLOB_BYTES cap.
  head -c 2000000 /dev/zero > "$TMP/big.bin"
  code "[$label] PUT over the blob cap → 413" 413 \
       -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/big.bin" "$B/act/users/alice/big"
  # The per-object caps count the stored properties and the binary reference together.
  awk 'BEGIN { printf "{"; for (i = 0; i < 1023; i++) printf "%s\"p%d\":1", (i ? "," : ""), i; printf "}" }' > "$TMP/full.json"
  code "[$label] a JSON object just under the property cap" 201 \
       -X PUT -H 'Content-Type: application/json' --data-binary @"$TMP/full.json" "$B/act/capped/full"
  body "[$label] a binary PUT that would pass it is object-too-large" 'object-too-large' \
       -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/avatar2.png" "$B/act/capped/full"
  body "[$label] ... and the object is as it was" '"p1022":1' "$B/act/capped/full"
  if [ -n "$OP" ]; then
    code "[$label] deploy capped/tools:probe (action)" 201 \
         -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=capped/tools:probe&kind=action&$WALL"
    body "[$label] a verb's set-bytes-at that would pass it is object-too-large" 'object-too-large' \
         -X POST --data-binary 'setbytesat capped/full image/png x' "$B/act/capped/tools:probe"
    body "[$label] ... and the object is still as it was" '"p1022":1' "$B/act/capped/full"
    body "[$label] control: the same call on another object" 'ok' \
         -X POST --data-binary 'setbytesat capped/other image/png x' "$B/act/capped/tools:probe"
  fi
  # A JSON PUT to a different object still works (the binary branch is Content-Type-gated).
  code "[$label] JSON PUT still works" 201 \
       -X PUT -H 'Content-Type: application/json' -d '{"name":"alice"}' "$B/act/users/alice"

  # ADR-0053 verb capability: an UPLOADED verb reads the bound object's binary value
  # via `object::get-bytes` / `get-bytes-at` (the WIT path, distinct from NativeCtx).
  # obj-probe `bytes` renders `type=<ct> len=<n>`; skipped when cargo-component is absent.
  if [ -n "$OP" ]; then
    # A fresh, known-length payload so the reported length is deterministic.
    printf 'PNGDATA12345' > "$TMP/known.png"   # 12 bytes
    code "[$label] PUT known avatar (12 bytes)" 201 \
         -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/known.png" "$B/act/users/carol/avatar"
    code "[$label] deploy users/carol/avatar:probe (action)" 201 \
         -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=users/carol/avatar:probe&kind=action&$WALL"
    body "[$label] VERB object.get-bytes reads this blob" 'type=image/png len=12' \
         -X POST --data-binary 'bytes' "$B/act/users/carol/avatar:probe"
    # get-bytes-at: a verb bound elsewhere reads a FOREIGN object's blob, ACL-gated.
    code "[$label] deploy tools:probe (action)" 201 \
         -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=tools:probe&kind=action&$WALL"
    body "[$label] VERB object.get-bytes-at reads foreign blob" 'type=image/png len=12' \
         -X POST --data-binary 'bytesat users/carol/avatar' "$B/act/tools:probe"
    # A non-binary object yields <none> (the JSON-valued users/alice has no $blob).
    body "[$label] get-bytes-at on a non-binary object → <none>" '<none>' \
         -X POST --data-binary 'bytesat users/alice' "$B/act/tools:probe"
  fi
}

cargo build -q -p restactd || { echo "build failed"; exit 1; }
# Build obj-probe (cargo-component) for the verb-level get-bytes assertions; if it is
# unavailable (fresh checkout without cargo-component), skip those assertions only.
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
if ! build_guest component obj-probe; then
  guests_prebuilt && exit 2
  say "obj-probe build unavailable — skipping verb-level get-bytes assertions"
  OP=
fi
run_matrix "in-process"
run_matrix "process-isolation" RESTACT_ISOLATION=process

# Script verbs read binary values (ADR-0126, restact#559, #561): `obj.getBytes()` /
# `obj.getBytesAt(path)` (JavaScript) and `obj.get_bytes()` / `obj.get_bytes_at(path)` (Python),
# capped at a quarter of the 24 MiB script heap (6,291,456 bytes) before the value is read. Both
# runners, both backends, under HS256 so the read gate has a second caller (bob). A runner that is
# not built skips its legs; RESTACT_REQUIRE_JS=1 / RESTACT_REQUIRE_PY=1 turn that skip into a failure.
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
CAP=6291456
SECRET="binary-script-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
mkblob() { [ -f "$TMP/blob-$1" ] || head -c "$1" /dev/zero | LC_ALL=C tr '\0' '\253' > "$TMP/blob-$1"; }  # N bytes of 0xAB

need_runner() {  # need_runner <wasm> <label> <REQUIRE_VAR>: 0 when the leg should run
  [ -f "$1" ] && return 0
  if [ "${!3:-}" = 1 ]; then bad "$2 runner not built ($1) but $3=1"; else say "skip: $2 runner not built"; fi
  return 1
}

script_matrix() {  # script_matrix <label> <js|py> [extra env...]
  local label="$1" lang="$2"; shift 2
  local ct undef tru at bound fn catch_at catch_b raw
  local A=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)")
  local DEP="exec=public&$WALL"
  case "$lang" in
    js) ct='Content-Type: text/javascript'; local L=text/javascript; undef=undefined; tru=true
      at='function invoke(i){ var r = obj.getBytesAt(i); if (r === undefined) return "undefined"; var d = r.data; return r.contentType+":"+d.length+":"+d[0]+":"+d[d.length-1]+":"+(d instanceof Uint8Array); }'
      bound='function invoke(i){ var r = obj.getBytes(); if (r === undefined) return "undefined"; var d = r.data; return r.contentType+":"+d.length+":"+d[0]+":"+d[d.length-1]+":"+(d instanceof Uint8Array); }'
      catch_at='function invoke(i){ try { var r = obj.getBytesAt(i); return r === undefined ? "undefined" : "read"; } catch (e) { return "caught:" + (String(e.message).indexOf("memory-limit") >= 0); } }'
      catch_b='function invoke(i){ try { var r = obj.getBytes(); return r === undefined ? "undefined" : "read"; } catch (e) { return "caught:" + (String(e.message).indexOf("memory-limit") >= 0); } }'
      raw='function invoke(i){ var r = obj.getBytesAt(i); return r.data; }' ;;
    py) ct='Content-Type: text/x-python'; local L=text/x-python; undef=none; tru=True
      at=$'def invoke(i):\n    r = obj.get_bytes_at(i)\n    if r is None:\n        return "none"\n    ct, d = r\n    return ct + ":" + str(len(d)) + ":" + str(d[0]) + ":" + str(d[len(d) - 1]) + ":" + str(isinstance(d, bytes))\n'
      bound=$'def invoke(i):\n    r = obj.get_bytes()\n    if r is None:\n        return "none"\n    ct, d = r\n    return ct + ":" + str(len(d)) + ":" + str(d[0]) + ":" + str(d[len(d) - 1]) + ":" + str(isinstance(d, bytes))\n'
      catch_at=$'def invoke(i):\n    try:\n        r = obj.get_bytes_at(i)\n        return "none" if r is None else "read"\n    except Exception as e:\n        return "caught:" + str("memory-limit" in str(e))\n'
      catch_b=$'def invoke(i):\n    try:\n        r = obj.get_bytes()\n        return "none" if r is None else "read"\n    except Exception as e:\n        return "caught:" + str("memory-limit" in str(e))\n'
      raw=$'def invoke(i):\n    r = obj.get_bytes_at(i)\n    return r.data\n' ;;
  esac
  local P="[$label/$lang]"
  say "Script verbs read binary values — $label, $lang"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOB_BYTES=16777216 "$@" || return
  mkblob "$CAP"; mkblob $((CAP+1)); mkblob 12582912
  head -c 3000 /dev/urandom > "$TMP/rand.bin"

  # Stored values (alice owns them): at the cap, one over, a private pair, a JSON object, 12 MiB.
  code "$P PUT blob at the cap"      201 "${A[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/blob-$CAP" "$B/act/media/atcap"
  code "$P anyone may read media/atcap" 204 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"$policy":{"read":["public"]}}' "$B/act/media/atcap"
  code "$P PUT blob one byte over"   201 "${A[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/blob-$((CAP+1))" "$B/act/media/over"
  code "$P PUT 12 MiB blob"          201 "${A[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/blob-12582912" "$B/act/media/big12"
  code "$P PUT random 3000 B blob"   201 "${A[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/rand.bin" "$B/act/media/rand"
  code "$P PUT JSON object"          201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"name":"alice"}' "$B/act/users/alice"
  for pv in "private-small:3000" "private-over:$((CAP+1))"; do
    local pn="${pv%%:*}" pl="${pv##*:}"; mkblob "$pl"
    code "$P PUT \$policy read=alice on media/$pn" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"$policy":{"read":["sub:alice"]}}' "$B/act/media/$pn"
    code "$P PUT blob onto media/$pn"              204 "${A[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/blob-$pl" "$B/act/media/$pn"
  done

  # Authenticated hosts bind strictly: a verb must sit on an object its deployer owns.
  code "$P PUT tools/x (alice's host object for the readers)" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"name":"readers"}' "$B/act/tools/x"
  # Deploy: an unbound reader (tools/x:rdat), bound readers, a catching pair, a function, a raw returner.
  local U="$B/act/modules"
  code "$P deploy tools/x:rdat"          201 "${A[@]}" -X POST -H "$ct" --data-binary "$at"       "$U?verb=tools/x:rdat&kind=action&lang=$L&$DEP"
  code "$P deploy tools/x:rdcatch"       201 "${A[@]}" -X POST -H "$ct" --data-binary "$catch_at" "$U?verb=tools/x:rdcatch&kind=action&lang=$L&$DEP"
  code "$P deploy tools/x:rdraw"         201 "${A[@]}" -X POST -H "$ct" --data-binary "$raw"      "$U?verb=tools/x:rdraw&kind=action&lang=$L&$DEP"
  local r
  for r in atcap over big12 rand; do
    code "$P deploy media/$r:rd"       201 "${A[@]}" -X POST -H "$ct" --data-binary "$bound"    "$U?verb=media/$r:rd&kind=action&lang=$L&$DEP"
  done
  code "$P deploy media/over:rdcatch"  201 "${A[@]}" -X POST -H "$ct" --data-binary "$catch_b"  "$U?verb=media/over:rdcatch&kind=action&lang=$L&$DEP"
  code "$P deploy media/atcap:fnrd (function)" 201 "${A[@]}" -X POST -H "$ct" --data-binary "$bound" "$U?verb=media/atcap:fnrd&kind=function&lang=$L&$DEP"
  code "$P deploy users/alice:rd"      201 "${A[@]}" -X POST -H "$ct" --data-binary "$bound"    "$U?verb=users/alice:rd&kind=action&lang=$L&$DEP"

  # At the cap: both reads succeed with the whole value (0xAB = 171 at both ends).
  body "$P bound read at the cap"   "image/png:$CAP:171:171:$tru" "${A[@]}" -X POST "$B/act/media/atcap:rd"
  body "$P at-read at the cap"      "image/png:$CAP:171:171:$tru" "${A[@]}" -X POST --data-binary 'media/atcap' "$B/act/tools/x:rdat"
  body "$P a function may read (GET)" "image/png:$CAP:171:171:$tru" "${A[@]}" -X GET "$B/act/media/atcap:fnrd"
  body "$P a small value reads whole" "application/octet-stream:3000:" "${A[@]}" -X POST "$B/act/media/rand:rd"

  # One byte over, uncaught: 507 memory-limit, the D4 detail (host constants only).
  code "$P bound read one over, uncaught -> 507"  507 "${A[@]}" -X POST "$B/act/media/over:rd"
  code "$P at-read one over, uncaught -> 507"     507 "${A[@]}" -X POST --data-binary 'media/over' "$B/act/tools/x:rdat"
  body "$P 507 names the code"           'memory-limit'   "${A[@]}" -X POST --data-binary 'media/over' "$B/act/tools/x:rdat"
  body "$P 507 names the limit"          '6291456'        "${A[@]}" -X POST --data-binary 'media/over' "$B/act/tools/x:rdat"
  body "$P 507 points at compiled verbs" 'compiled verb'  "${A[@]}" -X POST --data-binary 'media/over' "$B/act/tools/x:rdat"
  nbody "$P 507 does not echo the object's path" 'media/over' "${A[@]}" -X POST --data-binary 'media/over' "$B/act/tools/x:rdat"
  # Caught: the script's own 200.
  body "$P bound read one over, caught"  "caught:$tru" "${A[@]}" -X POST "$B/act/media/over:rdcatch"
  code "$P bound read one over, caught is 200" 200 "${A[@]}" -X POST "$B/act/media/over:rdcatch"
  body "$P at-read one over, caught"     "caught:$tru" "${A[@]}" -X POST --data-binary 'media/over' "$B/act/tools/x:rdcatch"

  # none: absent, a JSON object, an unaddressable path, a bound JSON object.
  body "$P absent -> $undef"           "$undef" "${A[@]}" -X POST --data-binary 'media/nope' "$B/act/tools/x:rdat"
  body "$P JSON object -> $undef"      "$undef" "${A[@]}" -X POST --data-binary 'users/alice' "$B/act/tools/x:rdat"
  body "$P unaddressable path -> $undef" "$undef" "${A[@]}" -X POST --data-raw '@shared/x' "$B/act/tools/x:rdat"
  body "$P bound JSON object -> $undef" "$undef" "${A[@]}" -X POST "$B/act/users/alice:rd"

  # The read gate: bob may not read alice's private blobs, at any size, and learns nothing of
  # their size (never the over-cap refusal).
  body  "$P bob: private small -> $undef"      "$undef" "${BOB[@]}" -X POST --data-binary 'media/private-small' "$B/act/tools/x:rdat"
  body  "$P bob: private over-cap -> $undef"   "$undef" "${BOB[@]}" -X POST --data-binary 'media/private-over' "$B/act/tools/x:rdat"
  nbody "$P bob: private over-cap shows no limit" 'memory-limit' "${BOB[@]}" -X POST --data-binary 'media/private-over' "$B/act/tools/x:rdat"
  code  "$P bob: private over-cap is a 200, not a 507" 200 "${BOB[@]}" -X POST --data-binary 'media/private-over' "$B/act/tools/x:rdat"
  body  "$P alice reads her private small blob" "image/png:3000:171:171:$tru" "${A[@]}" -X POST --data-binary 'media/private-small' "$B/act/tools/x:rdat"
  body  "$P bob reads a public blob at the cap" "image/png:$CAP:171:171:$tru" "${BOB[@]}" -X POST --data-binary 'media/atcap' "$B/act/tools/x:rdat"

  # A 12 MiB value (RESTACT_MAX_BLOB_BYTES=16 MiB): the script tier refuses it ...
  code "$P 12 MiB bound read, uncaught -> 507" 507 "${A[@]}" -X POST "$B/act/media/big12:rd"
  code "$P 12 MiB at-read, uncaught -> 507"    507 "${A[@]}" -X POST --data-binary 'media/big12' "$B/act/tools/x:rdat"
  # ... while a compiled verb reads it whole (the cap is for script frames only).
  if [ -n "$OP" ]; then
    code "$P deploy tools/x:probe (compiled)" 201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$U?verb=tools/x:probe&kind=action&$DEP"
    body "$P compiled verb reads the 12 MiB value whole" 'type=application/octet-stream len=12582912' "${A[@]}" -X POST --data-binary 'bytesat media/big12' "$B/act/tools/x:probe"
    body "$P compiled verb reads one-over whole"         "type=image/png len=$((CAP+1))" "${A[@]}" -X POST --data-binary "bytesat media/over" "$B/act/tools/x:probe"
  fi

  # restact#561 (ADR-0126 D7): a verb that returns the bytes it read returns them unchanged.
  curl -gs "${A[@]}" -X POST --data-binary 'media/rand' "$B/act/tools/x:rdraw" -o "$TMP/raw-back.bin"
  if cmp -s "$TMP/rand.bin" "$TMP/raw-back.bin"; then ok "$P a verb returns the stored bytes unchanged"; else bad "$P returned bytes differ from the stored bytes ($(wc -c < "$TMP/raw-back.bin") of 3000)"; fi
}

if ! command -v openssl >/dev/null 2>&1; then
  say "skip: script-verb binary reads need openssl to mint JWTs"
else
  if need_runner "$JS_RUNNER" "JavaScript" RESTACT_REQUIRE_JS; then
    script_matrix "in-process" js
    script_matrix "process-isolation" js RESTACT_ISOLATION=process
  fi
  if need_runner "$PY_RUNNER" "Python" RESTACT_REQUIRE_PY; then
    script_matrix "in-process" py
    script_matrix "process-isolation" py RESTACT_ISOLATION=process
  fi
fi

# Oversize blob reads on the script tier (JavaScript), HS256 so the read gate has a second caller. RESTACT_MAX_BLOB_BYTES is
# 16 MiB here, above the script heap's quarter (6 MiB), so the two bounds differ.
#   a value between the two is still memory-limit (the caller's own cap); a file planted over the 16 MiB ceiling is
#       a 500, not memory-limit (the stored size, not the cap, decided it).
#   a script source planted over 256 KiB is a 500 and is logged with its size; put back it runs again.
#   a caller denied read gets the same answer for a planted object as for an absent one (the gate runs first).
oversize_script_matrix() {  # oversize_script_matrix <label> [extra env...]
  local label="$1"; shift
  local P="[$label/js]" CEIL=16777216 SRC_CEIL=262144
  local A=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)")
  local U="$B/act/modules" DEP="exec=public&$WALL"
  say "Oversize blob reads, script tier — $label"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOB_BYTES=$CEIL "$@" || return
  local rd='function invoke(i){ var r = obj.getBytesAt(i); return r === undefined ? "undefined" : "read:" + r.data.length; }'
  code "$P PUT tools/x" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"name":"readers"}' "$B/act/tools/x"
  code "$P deploy tools/x:rd" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$rd" "$U?verb=tools/x:rd&kind=action&lang=text/javascript&$DEP"
  mkblob 8388608
  code "$P PUT an 8 MiB value (between heap/4 and the ceiling)" 201 "${A[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/blob-8388608" "$B/act/media/mid"
  code "$P 8 MiB script get-bytes is memory-limit (507), as before" 507 "${A[@]}" -X POST --data-binary 'media/mid' "$B/act/tools/x:rd"
  # A file planted over the ceiling under an honest, small `$blob-size`: the size pre-check passes, so the store's
  # bound is what refuses it, as damage and not as the caller's memory-limit.
  head -c 3000 /dev/urandom > "$TMP/small.bin"
  code "$P PUT a 3000-byte value" 201 "${A[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/small.bin" "$B/act/media/small"
  local sha f; sha="$(sha256sum "$TMP/small.bin" | cut -d' ' -f1)"
  f="$(find "$DATA/store/blobs" -name "$sha.*" -type f | head -1)"
  if [ -z "$f" ]; then bad "$P no blob file for $sha"; else
    cp "$f" "$TMP/small.blob"
    truncate -s $((CEIL + 1)) "$f"
    local before n; before="$(wc -l <"$LOG")"
    code "$P a blob planted over the ceiling is a 500, not memory-limit" 500 "${A[@]}" -X POST --data-binary 'media/small' "$B/act/tools/x:rd"
    nbody "$P ... and the body does not say memory-limit" 'memory-limit' "${A[@]}" -X POST --data-binary 'media/small' "$B/act/tools/x:rd"
    sleep 0.3
    n="$(tail -n +$((before + 1)) "$LOG" | grep -c -- "$sha.*$((CEIL + 1))\|$((CEIL + 1)).*$sha")"
    [ "$n" -ge 1 ] && ok "$P the log names the sha and the stored size" || bad "$P no log line names $sha and $((CEIL + 1))"
    cp "$TMP/small.blob" "$f"
  fi

  # media/priv is readable by alice only; its blob is planted over the ceiling. Bob gets what an absent object gets.
  head -c 3000 /dev/urandom > "$TMP/priv.bin"
  code "$P PUT \$policy read=alice on media/priv" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"$policy":{"read":["sub:alice"]}}' "$B/act/media/priv"
  code "$P PUT blob onto media/priv" 204 "${A[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/priv.bin" "$B/act/media/priv"
  local psha pf; psha="$(sha256sum "$TMP/priv.bin" | cut -d' ' -f1)"
  pf="$(find "$DATA/store/blobs" -name "$psha.*" -type f | head -1)"
  if [ -z "$pf" ]; then bad "$P no blob file for $psha"; else
    cp "$pf" "$TMP/priv.blob"; truncate -s $((CEIL + 1)) "$pf"
    local absent planted
    absent="$(curl -gs -w ' %{http_code}' "${BOB[@]}" -X POST --data-binary 'media/nope' "$B/act/tools/x:rd")"
    planted="$(curl -gs -w ' %{http_code}' "${BOB[@]}" -X POST --data-binary 'media/priv' "$B/act/tools/x:rd")"
    [ "$absent" = "$planted" ] && [ -n "$absent" ] && ok "$P a denied caller gets the absent answer for a planted object ($absent)" || bad "$P absent='$absent' planted='$planted'"
    code "$P the denied caller's data-plane GET is 404, as for an absent object" 404 "${BOB[@]}" "$B/act/media/priv"
    code "$P the owner's GET of the planted object is 500" 500 "${A[@]}" "$B/act/media/priv"
    cp "$TMP/priv.blob" "$pf"
  fi

  # a planted source. Restart so no cached copy hides the read.
  local src='function invoke(i){ return "src-ok"; }' ssha sf
  code "$P deploy tools/x:src" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$src" "$U?verb=tools/x:src&kind=action&lang=text/javascript&$DEP"
  ssha="$(printf '%s' "$src" | sha256sum | cut -d' ' -f1)"
  sf="$(find "$DATA/store/blobs" -name "$ssha.*" -type f | head -1)"
  if [ -z "$sf" ]; then bad "$P no source blob file for $ssha"; else
    cp "$sf" "$TMP/src.blob"
    stop_host; truncate -s $((SRC_CEIL + 1)) "$sf"
    KEEP_DATA=1 start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOB_BYTES=$CEIL "$@" || return
    local before n; before="$(wc -l <"$LOG")"
    code "$P invoking a verb whose source is over 256 KiB -> 500" 500 "${A[@]}" -X POST "$B/act/tools/x:src"
    sleep 0.3
    n="$(tail -n +$((before + 1)) "$LOG" | grep -c -- "$ssha.*$((SRC_CEIL + 1))\|$((SRC_CEIL + 1)).*$ssha")"
    [ "$n" -ge 1 ] && ok "$P the log names the source sha and its stored size" || bad "$P no log line names $ssha and $((SRC_CEIL + 1))"
    stop_host; cp "$TMP/src.blob" "$sf"
    KEEP_DATA=1 start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOB_BYTES=$CEIL "$@" || return
    body "$P the source put back runs again" "src-ok" "${A[@]}" -X POST "$B/act/tools/x:src"
  fi
  stop_host; rm -rf "$DATA"; DATA=
}
if ! command -v openssl >/dev/null 2>&1; then
  say "skip: the oversize script-tier legs need openssl to mint JWTs"
elif need_runner "$JS_RUNNER" "JavaScript" RESTACT_REQUIRE_JS; then
  oversize_script_matrix "in-process"
  oversize_script_matrix "process-isolation" RESTACT_ISOLATION=process
fi

# restact#227: an uploaded verb WRITES a binary value (`object.set-bytes` / `set-bytes-at`, feature
# `object-binary-write`). obj-probe is the compiled verb: `setbytes <ct> <text>`, `setbytesat <path> <ct>
# <text>`, `setbytesn <ct> <n>` (n pattern bytes), `setbytes-trap <ct> <text>` / `setbytesat-trap ...` (write,
# then the invocation fails), `getat`, and `multi` (several commands in one invocation). In-process legs here;
# the process-isolation storage-quota legs belong to the isolation plumbing (restact#227 dispatch b). Until that
# lands a set-bytes under isolation with a storage cap must FAIL CLOSED: refused (429 or 503), never stored.
status_of() { curl -gs -o /dev/null -w '%{http_code}' "$@"; }
code_in() {  # code_in <desc> "<code> <code>..." <curl args>: the status must be one of the listed codes
  local d="$1" want="$2"; shift 2; local c; c="$(status_of "$@")"
  case " $want " in *" $c "*) ok "$d (HTTP $c)";; *) bad "$d — wanted one of [$want], got $c";; esac
}
write_matrix() {  # write_matrix <label> [extra env...]
  local label="$1"; shift
  local P="[$label]" ATT=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)")
  local JSONH='Content-Type: application/json' U="$B/act/modules" DEP="exec=public&$WALL"
  say "Verbs write binary values (set-bytes) — $label"
  start_host RESTACT_JWT_SECRET="$SECRET" "$@" || return
  # alice's objects: wr/home (only she may write), wr/shared (bob may write too), wr/private (nobody else
  # reads or writes). Each carries a JSON property that must survive a binary write.
  code "$P PUT wr/home"    201 "${ATT[@]}" -X PUT -H "$JSONH" -d '{"k":"v","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/wr/home"
  code "$P PUT wr/shared"  201 "${ATT[@]}" -X PUT -H "$JSONH" -d '{"k":"v","$policy":{"read":["public"],"write":["owner","sub:bob"]}}' "$B/act/wr/shared"
  code "$P PUT wr/private" 201 "${ATT[@]}" -X PUT -H "$JSONH" -d '{"k":"v","$policy":{"read":["owner"],"write":["owner"]}}' "$B/act/wr/private"
  local o
  for o in home shared private; do
    code "$P deploy wr/$o:probe" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$U?verb=wr/$o:probe&kind=action&$DEP"
  done

  # Write, then read it back over HTTP: byte-identical, with the stored type and the content-hash ETag
  # (the same ETag a binary PUT of the same bytes carries).
  body "$P owner's verb writes its own object" 'ok' "${ATT[@]}" -X POST --data-binary 'setbytes image/png hello-set-bytes' "$B/act/wr/home:probe"
  printf 'hello-set-bytes' > "$TMP/want.bin"
  curl -gs "${ATT[@]}" "$B/act/wr/home" -o "$TMP/wr-back.bin"
  if cmp -s "$TMP/want.bin" "$TMP/wr-back.bin"; then ok "$P the written bytes read back byte-identical"; else bad "$P the written bytes differ ($(wc -c < "$TMP/wr-back.bin") bytes read)"; fi
  hdr "$P GET serves the written type" 'content-type: image/png' "${ATT[@]}" "$B/act/wr/home"
  local e1 e2
  e1="$(curl -gs -o /dev/null -D - "${ATT[@]}" "$B/act/wr/home" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  # ADR-0148: the tag is bound to the path, so compare ONE path's tag after the verb write and after a PUT of the same bytes and type.
  code "$P a binary PUT of the same bytes and type over the verb's write" 204 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/want.bin" "$B/act/wr/home"
  e2="$(curl -gs -o /dev/null -D - "${ATT[@]}" "$B/act/wr/home" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
  if [ -n "$e1" ] && [ "$e1" = "$e2" ]; then ok "$P the verb-written ETag equals a PUT's (same path)"; else bad "$P ETag differs from a PUT's ($e1 vs $e2)"; fi
  body "$P the JSON property survives a binary write" 'v' "${ATT[@]}" -X POST --data-binary 'getat wr/home k' "$B/act/wr/shared:probe"
  # The empty type is stored as application/octet-stream.
  body "$P empty content type" 'ok' "${ATT[@]}" -X POST --data-binary 'setbytes - raw' "$B/act/wr/home:probe"
  hdr "$P ... is served as application/octet-stream" 'content-type: application/octet-stream' "${ATT[@]}" "$B/act/wr/home"

  # Authorization is the binary PUT's: a listed writer may, a non-writer gets 403, and a caller who may
  # not even read gets the same answer a binary PUT gets there (the free-path answer, no oracle).
  code "$P bob (listed writer) writes wr/shared" 200 "${BOB[@]}" -X POST --data-binary 'setbytes text/plain by-bob' "$B/act/wr/shared:probe"
  body "$P ... and it reads back" 'by-bob' "${BOB[@]}" "$B/act/wr/shared"
  code "$P bob (reader, not a writer) is refused on wr/home" 403 "${BOB[@]}" -X POST --data-binary 'setbytes text/plain nope' "$B/act/wr/home:probe"
  nbody "$P ... and nothing was written" 'nope' "${ATT[@]}" "$B/act/wr/home"
  local put_st; put_st="$(status_of "${BOB[@]}" -X PUT -H 'Content-Type: text/plain' --data-binary nope "$B/act/wr/private")"
  code "$P bob (non-reader) gets the answer a binary PUT gets ($put_st)" "$put_st" "${BOB[@]}" -X POST --data-binary 'setbytes text/plain nope' "$B/act/wr/private:probe"
  nbody "$P ... nothing was written to wr/private" 'nope' "${ATT[@]}" "$B/act/wr/private"

  # Refusals: a JSON type, a comma list, and a control character are 4xx and store nothing.
  code "$P a JSON type is refused (422)" 422 "${BOB[@]}" -X POST --data-binary 'setbytes application/json {"x":1}' "$B/act/wr/shared:probe"
  code "$P a comma-list type is refused (422)" 422 "${BOB[@]}" -X POST --data-binary 'setbytes text/plain,text/html x' "$B/act/wr/shared:probe"
  code "$P a control character in the type is refused (422)" 422 "${BOB[@]}" -X POST --data-binary 'setbytes text/plain%01x x' "$B/act/wr/shared:probe"
  body "$P wr/shared still serves bob's bytes" 'by-bob' "${BOB[@]}" "$B/act/wr/shared"

  # The cap (RESTACT_MAX_BLOB_BYTES=1 MiB here): exactly the cap is stored, one byte over is 413.
  code "$P a write of exactly the cap" 200 "${BOB[@]}" -X POST --data-binary 'setbytesn application/octet-stream 1048576' "$B/act/wr/shared:probe"
  curl -gs "${BOB[@]}" "$B/act/wr/shared" -o "$TMP/wr-cap.bin"
  [ "$(wc -c < "$TMP/wr-cap.bin")" -eq 1048576 ] && ok "$P exactly the cap reads back whole" || bad "$P the cap-sized write reads back $(wc -c < "$TMP/wr-cap.bin") bytes"
  code "$P a write one byte over the cap → 413" 413 "${BOB[@]}" -X POST --data-binary 'setbytesn application/octet-stream 1048577' "$B/act/wr/shared:probe"
  cmp -s <(head -c 1048576 "$TMP/wr-cap.bin") "$TMP/wr-cap.bin" && ok "$P ... and the stored value is the cap-sized one" || bad "$P the over-cap write replaced the value"

  # A trap after a write discards it (the bound reference is buffered until the invocation succeeds).
  body "$P control: a write that does not trap" 'ok' "${BOB[@]}" -X POST --data-binary 'setbytes text/plain before-trap' "$B/act/wr/shared:probe"
  body "$P a write followed by a trap ends in the probe's trap (not a refused write)" 'probe-trap' "${BOB[@]}" -X POST --data-binary 'setbytes-trap text/plain TRAPPED' "$B/act/wr/shared:probe"
  body  "$P ... and the trapped write is not visible" 'before-trap' "${BOB[@]}" "$B/act/wr/shared"

  # A foreign write (another object than the bound one, whose -at is buffered like set-bytes): committed
  # at the call by default, discarded by a trap under atomic-invocation.
  body "$P setbytesat then a trap ends in the probe's trap (not a refused write)" 'probe-trap' "${BOB[@]}" -X POST --data-binary 'setbytesat-trap wr/foreign-trap text/plain foreign-trapped' "$B/act/wr/shared:probe"
  if [ "${RESTACT_CONSISTENCY:-}" = atomic-invocation ] || printf '%s ' "$@" | grep -q 'RESTACT_CONSISTENCY=atomic-invocation'; then
    nbody "$P atomic-invocation: the foreign write was discarded by the trap" 'foreign-trapped' "${BOB[@]}" "$B/act/wr/foreign-trap"
  else
    body  "$P conditional: the foreign write committed at the call and survived the trap" 'foreign-trapped' "${BOB[@]}" "$B/act/wr/foreign-trap"
  fi
  # Reading what the invocation wrote, before it ends.
  body "$P read-your-writes inside one invocation" 'type=text/plain text=ryw' "${BOB[@]}" -X POST --data-binary $'multi\nsetbytes text/plain ryw\nbytestext' "$B/act/wr/shared:probe"
}

quota_matrix() {  # quota_matrix <label> [env...]: the owner's second object is refused once the cap is held
  local label="$1"; shift
  local P="[$label]" ATT=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)")
  local POL='"$policy":{"read":["public"],"write":["owner","sub:bob"]}'
  say "set-bytes against RESTACT_QUOTA_STORAGE_BYTES — $label"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_QUOTA_STORAGE_BYTES=100 "$@" || return
  code "$P PUT wr/q" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",$POL}" "$B/act/wr/q"
  code "$P PUT wr/q2 (a second object of alice's)" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",$POL}" "$B/act/wr/q2"
  code "$P deploy wr/q:probe" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=wr/q:probe&kind=action&exec=public&$WALL"
  local sixty; sixty="$(head -c 60 /dev/zero | tr '\0' 'a')"
  code "$P the first 60 bytes fit under the 100-byte cap" 200 "${BOB[@]}" -X POST --data-binary "setbytes text/plain $sixty" "$B/act/wr/q:probe"
  # Residency: an overwrite of the held object fits (60 replaces 60); only a second object adds bytes.
  code "$P overwriting the same object fits" 200 "${BOB[@]}" -X POST --data-binary "setbytes text/plain $sixty" "$B/act/wr/q:probe"
  local r; r="$(curl -gsi "${BOB[@]}" -X POST --data-binary "setbytesat wr/q2 text/plain $sixty" "$B/act/wr/q:probe" | tr -d '\r')"
  case "$r" in HTTP/*" 429"*) ok "$P a second object over the cap -> 429";; *) bad "$P second object: wanted 429, got $(printf '%s' "$r" | head -1)";; esac
  case "$r" in *'"restact_code":"quota"'*) ok "$P ... code quota (never closed/503)";; *) bad "$P ... no quota code in: $(printf '%s' "$r" | tail -1)";; esac
  body "$P control: the bound object still holds its blob" 'text/plain' "${BOB[@]}" -X POST --data-binary 'bytes' "$B/act/wr/q:probe"
  nbody "$P ... wr/q2 holds no bytes" "$sixty" "${BOB[@]}" "$B/act/wr/q2"
}

# A hook's binary write counts what the call that fired it has staged. One host per cell: the cap is per owner.
hook_host() {  # hook_host <label> [env...]: cap 100, alice's wr/q (bound) and wr/mk (the hook's witness), hooks on wr/h/{id}
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_QUOTA_STORAGE_BYTES=100 RESTACT_OBJECT_BINDING=implicit "${@:2}" || return
  code "$1 PUT wr/q" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",$POL}" "$B/act/wr/q"
  code "$1 PUT wr/mk" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"n\":\"1\",$POL}" "$B/act/wr/mk"
}

hook_deploy() {  # hook_deploy <label> <verb> [query]
  code "$1 deploy $2" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$2&kind=action&exec=public&$WALL${3:-}"
}

hook_quota_matrix() {  # hook_quota_matrix <label> [env...]
  local label="$1"; shift
  local P="[$label]" ATT=(-H "Authorization: Bearer $(mint alice)")
  local POL='"$policy":{"read":["public"],"write":["owner"]}'
  local a60 x50 x40; a60="$(head -c 60 /dev/zero | tr '\0' 'a')"; x50="$(head -c 50 /dev/zero | tr '\0' 'x')"; x40="$(head -c 40 /dev/zero | tr '\0' 'y')"
  local x r
  say "a lifecycle hook against RESTACT_QUOTA_STORAGE_BYTES — $label"
  for x in "$x50" "$x40"; do
    hook_host "$P" "$@" || return
    hook_deploy "$P" wr/q:probe
    hook_deploy "$P" 'wr/h/%7Bid%7D:onCreate'
    hook_deploy "$P" 'wr/h/%7Bid%7D:onChange'
    code "$P 60 bytes staged, then a hook writes ${#x} more" 200 "${ATT[@]}" -X POST \
         --data-binary $'multi\n'"setbytes text/plain $a60"$'\n'"setat wr/h/1 hook-ops setbytesat wr/x text/plain $x;;setat wr/mk ran 1" "$B/act/wr/q:probe"
    body "$P ... the hook ran" '"ran":"1"' "${ATT[@]}" "$B/act/wr/mk"
    body "$P ... the caller's 60 bytes are stored" "$a60" "${ATT[@]}" "$B/act/wr/q"
    if [ "${#x}" = 50 ]; then
      code "$P ... the hook's 50 bytes were refused" 404 "${ATT[@]}" "$B/act/wr/x"
    else
      body "$P control: the hook's 40 bytes are exactly the room left" "$x" "${ATT[@]}" "$B/act/wr/x"
    fi
  done
  hook_host "$P" RESTACT_CONSISTENCY=atomic-invocation "$@" || return
  code "$P PUT wr/h/1 with its hook script" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' \
       -d "{\"hook-ops\":\"setbytesat wr/x text/plain $x50;;setat wr/mk ran 1\",$POL}" "$B/act/wr/h/1"
  hook_deploy "$P" 'wr/h/%7Bid%7D:probe'
  hook_deploy "$P" 'wr/h/%7Bid%7D:onCreate'
  hook_deploy "$P" 'wr/h/%7Bid%7D:onChange'
  hook_deploy "$P" wr/q:probe '&calls=wr/h/1:probe'
  r="$(curl -gs -o /dev/null -w '%{http_code}' "${ATT[@]}" -X POST --data-binary $'multi\n'"setbytes text/plain $a60"$'\ncall wr/h/1:probe set k v' "$B/act/wr/q:probe")"
  [ "$r" = 200 ] && ok "$P atomic: a composed commit's hook does not fail the call" || bad "$P atomic composed commit: wanted 200, got $r"
  body "$P ... the hook ran" '"ran":"1"' "${ATT[@]}" "$B/act/wr/mk"
  body "$P ... the composed write is stored" '"k":"v"' "${ATT[@]}" "$B/act/wr/h/1"
  code "$P ... the hook's 50 bytes were refused" 404 "${ATT[@]}" "$B/act/wr/x"
}

if [ -n "$OP" ] && command -v openssl >/dev/null 2>&1; then
  write_matrix "in-process" RESTACT_MAX_BLOB_BYTES=1048576
  write_matrix "in-process atomic-invocation" RESTACT_MAX_BLOB_BYTES=1048576 RESTACT_CONSISTENCY=atomic-invocation
  quota_matrix "in-process"
  quota_matrix "process-isolation" RESTACT_ISOLATION=process
  hook_quota_matrix "in-process"
  hook_quota_matrix "process-isolation" RESTACT_ISOLATION=process
else
  say "skip: verb-level set-bytes legs need obj-probe (cargo-component) and openssl"
fi

# A binary value stored at a slot path BEFORE a secrets mount covers it is never served afterwards
# and the next mediated write drops its reference. Same data dir, restarted with the mount; both
# backends; the HTTP GET and (when obj-probe is built) the verb tier's get-bytes / get-bytes-at.
mount_matrix() {  # mount_matrix <label> [extra env...]
  local label="$1"; shift
  say "Pre-mount binary value on a secrets mount path — $label"
  local sdir sfile tok slot=ws/w1/secrets/k other=ws/w1/pages/logo
  sdir="$(mktemp -d "$TMP/secrets.XXXXXX")"; chmod 700 "$sdir"; sfile="$sdir/secrets.json"
  printf '{}' > "$sfile"; chmod 600 "$sfile"
  tok="$(mint alice)"
  start_host RESTACT_JWT_SECRET="$SECRET" "$@" || return
  printf 'PRE-MOUNT-PNG-BYTES' > "$TMP/pre.png"
  code "[$label] (no mount yet) PUT binary at the future slot" 201 -X PUT -H "Authorization: Bearer $tok" \
       -H 'Content-Type: image/png' --data-binary @"$TMP/pre.png" "$B/act/$slot"
  code "[$label] (no mount yet) PUT binary at a non-mount path" 201 -X PUT -H "Authorization: Bearer $tok" \
       -H 'Content-Type: image/png' --data-binary @"$TMP/pre.png" "$B/act/$other"
  body "[$label] (no mount yet) the slot serves its bytes" 'PRE-MOUNT-PNG-BYTES' -H "Authorization: Bearer $tok" "$B/act/$slot"
  KEEP_DATA=1 start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_SECRETS_URL="file:$sfile" \
       RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' "$@" || return
  nbody "[$label] GET of the slot never serves the pre-mount bytes" 'PRE-MOUNT-PNG-BYTES' -H "Authorization: Bearer $tok" "$B/act/$slot"
  nbody "[$label] GET (Accept: image/png) never serves them" 'PRE-MOUNT-PNG-BYTES' -H 'Accept: image/png' -H "Authorization: Bearer $tok" "$B/act/$slot"
  local h; h="$(curl -gs -o /dev/null -D - -H "Authorization: Bearer $tok" "$B/act/$slot" | tr -d '\r')"
  case "$h" in *'content-type: image/png'*) bad "[$label] the slot is still answered as image/png";; *) ok "[$label] the slot is not answered as image/png";; esac
  # A slot answers as a mount object with no blob: its metadata representation carries the usual
  # weak representation ETag, never the blob's content hash.
  local bsha; bsha="$(sha256sum "$TMP/pre.png" | cut -d' ' -f1)"
  case "$h" in *"$bsha"*) bad "[$label] the slot GET carries a content-hash ETag";; *) ok "[$label] the slot GET carries no blob ETag";; esac
  # ADR-0148: the slot ETag is an opaque keyed tag now, so only its presence and not-the-hash are pinned.
  case "$h" in *'etag: "'*) ok "[$label] the slot GET carries an ETag";; *) bad "[$label] the slot GET carries no ETag ($h)";; esac
  body "[$label] guard: the non-mount blob is still served" 'PRE-MOUNT-PNG-BYTES' -H "Authorization: Bearer $tok" "$B/act/$other"
  if [ -n "$OP" ]; then
    code "[$label] deploy $slot:probe" 201 -X POST -H "Authorization: Bearer $tok" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$slot:probe&kind=action&$WALL"
    body "[$label] VERB get-bytes on the slot -> <none>" '<none>' -X POST -H "Authorization: Bearer $tok" --data-binary 'bytes' "$B/act/$slot:probe"
    code "[$label] deploy $other:probe" 201 -X POST -H "Authorization: Bearer $tok" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$other:probe&kind=action&$WALL"
    body "[$label] VERB get-bytes-at the slot -> <none>" '<none>' -X POST -H "Authorization: Bearer $tok" --data-binary "bytesat $slot" "$B/act/$other:probe"
    body "[$label] guard: get-bytes-at a non-mount blob still reads it" 'type=image/png' -X POST -H "Authorization: Bearer $tok" --data-binary "bytesat $other" "$B/act/$other:probe"
  fi
  code "[$label] a seal of the slot" 200 -X POST -H "Authorization: Bearer $tok" -H 'Content-Type: application/json' -d '{"value":"sk-test-rotated"}' "$B/act/$slot:seal"
  nbody "[$label] after the seal: still no pre-mount bytes" 'PRE-MOUNT-PNG-BYTES' -H "Authorization: Bearer $tok" "$B/act/$slot"
  nbody "[$label] after the seal: no blob reference in the representation" '$blob' -H "Authorization: Bearer $tok" "$B/act/$slot"
  stop_host; rm -rf "$DATA"; DATA=
}
mount_matrix "in-process"
mount_matrix "process-isolation" RESTACT_ISOLATION=process

# restact#999: a store error reading a binary value is NOT "no such object". On the filesystem store,
# damage the blob file behind a stored `$blob` reference and read it three ways (HTTP GET, and when obj-probe
# is built a verb's get-bytes / get-bytes-at), on both backends:
#   file deleted (dangling ref)                      -> 500
#   file's bytes do not hash to its name (corrupt)   -> 500 (an integrity fault, never 404)
#   file unreadable (a directory in its place, or
#   mode 000 when not root)                          -> 503 (a store fault; the host path never reaches the client)
# Absent objects stay 404 / "no value", and the value reads again once the file is restored.
fault_matrix() {  # fault_matrix <label> [extra env...]
  local label="$1"; shift
  say "Binary read faults on the filesystem store — $label"
  start_host "$@" || return
  local obj=users/dave/avatar other=tools
  printf 'PNGDATA12345' > "$TMP/dave.png"
  local sha f; sha="$(sha256sum "$TMP/dave.png" | cut -d' ' -f1)"
  code "[$label] PUT the binary value" 201 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/dave.png" "$B/act/$obj"
  f="$(find "$DATA/store/blobs" -name "$sha.*" -type f | head -1)"
  if [ -z "$f" ]; then bad "[$label] could not find the blob file for $sha under the data dir"; return; fi
  cp "$f" "$TMP/dave.blob"
  if [ -n "$OP" ]; then
    code "[$label] deploy $obj:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$obj:probe&kind=action&$WALL"
    code "[$label] deploy $other:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$other:probe&kind=action&$WALL"
  fi
  reads() {  # reads <tag> <want GET> <want verb status>
    local tag="$1" wg="$2" wv="$3"
    code "[$label] $tag: GET" "$wg" "$B/act/$obj"
    if [ -n "$OP" ]; then
      code "[$label] $tag: VERB get-bytes" "$wv" -X POST --data-binary 'bytes' "$B/act/$obj:probe"
      code "[$label] $tag: VERB get-bytes-at" "$wv" -X POST --data-binary "bytesat $obj" "$B/act/$other:probe"
    fi
  }
  reads "control" 200 200
  # Absent: the plain answers, unchanged by the faults below.
  absent() {
    code "[$label] $1: GET of an absent object stays 404" 404 "$B/act/users/dave/nope"
    [ -n "$OP" ] && body "[$label] $1: get-bytes-at of an absent object stays <none>" '<none>' -X POST --data-binary 'bytesat users/dave/nope' "$B/act/$other:probe"
  }
  absent "control"

  rm -f "$f"
  reads "blob file deleted (dangling ref)" 500 500
  absent "blob file deleted"
  cp "$TMP/dave.blob" "$f"
  reads "restored" 200 200

  printf 'tampered-bytes-that-do-not-hash-to-the-name' > "$f"
  reads "blob file corrupt (hash mismatch)" 500 500
  code "[$label] PUT the same bytes over the corrupt file" 204 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/dave.png" "$B/act/$obj"
  reads "corrupt file replaced by the same upload" 200 200

  rm -f "$f"; mkdir "$f"
  # A directory in place of the blob file is not a stored blob: damage, like a link.
  reads "blob path is a directory (not a regular file)" 500 500
  nbody "[$label] the 500 never names a host path" "$DATA" "$B/act/$obj"
  rmdir "$f"; cp "$TMP/dave.blob" "$f"
  if [ "$(id -u)" != 0 ]; then
    chmod 000 "$f"
    reads "blob file mode 000 (read error)" 503 503
    chmod 644 "$f"
  fi
  reads "restored again" 200 200
  stop_host; rm -rf "$DATA"; DATA=
}
fault_matrix "in-process"
fault_matrix "process-isolation" RESTACT_ISOLATION=process

# A read is bounded by its class ceiling. A blob file planted one byte over the ceiling (a sparse
# file, as a writer that bypassed the host would leave) is refused as damaged and logged ONCE with its stored size;
# the body never names the size, and the original reads again once it is put back. Filesystem store, both backends.
CAP=1048576
big_planted() { truncate -s "$1" "$2"; }  # big_planted <bytes> <file>: a sparse file of that length
oversize_matrix() {  # oversize_matrix <label> [extra env...]
  local label="$1"; shift
  say "Oversize blob reads — $label"
  start_host "$@" || return
  local obj=users/erin/avatar over=$((CAP + 1)) sha f
  printf 'PNGDATA-1690' > "$TMP/erin.png"
  sha="$(sha256sum "$TMP/erin.png" | cut -d' ' -f1)"
  code "[$label] PUT the binary value" 201 -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/erin.png" "$B/act/$obj"
  f="$(find "$DATA/store/blobs" -name "$sha.*" -type f | head -1)"
  if [ -z "$f" ]; then bad "[$label] no blob file for $sha"; return; fi
  cp "$f" "$TMP/erin.blob"
  code "[$label] control: GET" 200 "$B/act/$obj"
  # the planted file is the damaged-value 500; the log names the sha and the stored size, exactly once.
  big_planted "$over" "$f"
  local before n; before="$(wc -l <"$LOG")"
  code "[$label] GET of a blob one byte over RESTACT_MAX_BLOB_BYTES -> 500" 500 "$B/act/$obj"
  sleep 0.3
  n="$(tail -n +$((before + 1)) "$LOG" | grep -c -- "$sha.*$over\|$over.*$sha")"
  [ "$n" -eq 1 ] && ok "[$label] exactly one log line names the sha and the stored size ($over)" || bad "[$label] $n log lines name $sha and $over, wanted 1"
  body "[$label] the body says the value is damaged" "damaged" "$B/act/$obj"
  nbody "[$label] the body never names the stored size" "$over" "$B/act/$obj"
  nbody "[$label] the body never names a host path" "$DATA" "$B/act/$obj"
  cp "$TMP/erin.blob" "$f"
  code "[$label] the original put back reads again -> 200" 200 "$B/act/$obj"
  # Compiled get-bytes: the verb tier is refused the same way.
  if [ -n "$OP" ]; then
    code "[$label] deploy $obj:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$obj:probe&kind=action&$WALL"
    big_planted "$over" "$f"
    code "[$label] compiled get-bytes of an oversize blob -> 500" 500 -X POST --data-binary 'bytes' "$B/act/$obj:probe"
    cp "$TMP/erin.blob" "$f"
    code "[$label] restored -> 200" 200 -X POST --data-binary 'bytes' "$B/act/$obj:probe"
    # a planted component is refused as damaged, logged with its size, and reads again once restored.
    local csha cf; csha="$(sha256sum "$OP" | cut -d' ' -f1)"
    cf="$(find "$DATA/store/blobs" -name "$csha.*" -type f | head -1)"
    if [ -z "$cf" ]; then bad "[$label] no component blob file for $csha"; else
      cp "$cf" "$TMP/probe.blob"
      stop_host; big_planted $((10 * 1048576 + 1)) "$cf"
      KEEP_DATA=1 start_host "$@" || return
      # The index load at boot reads the component (and logs it); a restart starts a fresh log.
      code "[$label] GET :verb/code of an oversize component -> 404" 404 "$B/act/$obj:probe/code"
      sleep 0.3
      n="$(grep -c -- "$csha.*10485761\|10485761.*$csha" "$LOG")"
      [ "$n" -ge 1 ] && ok "[$label] the log names the component sha and its stored size" || bad "[$label] no log line names $csha and 10485761"
      stop_host; cp "$TMP/probe.blob" "$cf"
      KEEP_DATA=1 start_host "$@" || return
      code "[$label] restored component -> GET :verb/code 200" 200 "$B/act/$obj:probe/code"
    fi
  fi
  stop_host; rm -rf "$DATA"; DATA=
}
oversize_matrix "in-process"
oversize_matrix "process-isolation" RESTACT_ISOLATION=process

# the write cap is the read ceiling. A 2 KiB value read under a 1 KiB cap is the damaged-value
# 500 plus a log line naming its size; raising the cap reads the same bytes again, nothing deleted.
lowered_cap_matrix() {  # lowered_cap_matrix <label> [extra env...]
  local label="$1"; shift
  say "Lowered RESTACT_MAX_BLOB_BYTES — $label"
  start_host "$@" || return
  head -c 2048 /dev/zero | LC_ALL=C tr '\0' 'x' > "$TMP/two-k.bin"
  local sha; sha="$(sha256sum "$TMP/two-k.bin" | cut -d' ' -f1)"
  code "[$label] PUT 2 KiB under the 1 MiB cap" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/two-k.bin" "$B/act/lowcap/v"
  stop_host
  KEEP_DATA=1 start_host "$@" RESTACT_MAX_BLOB_BYTES=1024 || return
  code "[$label] GET with the cap lowered to 1024 -> 500" 500 "$B/act/lowcap/v"
  sleep 0.3
  grep -q -- "$sha.*2048\|2048.*$sha" "$LOG" && ok "[$label] the log names the sha and the stored size (2048)" || bad "[$label] no log line names $sha and 2048"
  stop_host
  KEEP_DATA=1 start_host "$@" RESTACT_MAX_BLOB_BYTES=4096 || return
  curl -gs "$B/act/lowcap/v" -o "$TMP/two-k.back"
  cmp -s "$TMP/two-k.bin" "$TMP/two-k.back" && ok "[$label] cap raised, the same bytes read again" || bad "[$label] bytes differ or the read failed after raising the cap"
  stop_host; rm -rf "$DATA"; DATA=
}
lowered_cap_matrix "in-process"
lowered_cap_matrix "process-isolation" RESTACT_ISOLATION=process

# restact#722: a blob nothing references is deleted, and a blob something references never is. Observed on
# the filesystem store: `$DATA/store/blobs/<sha>.wasm` exists or it does not. Three legs: in-process, in-process
# under atomic-invocation, and process isolation (whose workers write through their own store handle).
sha_of() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
blob_file() { printf '%s/store/blobs/%s.wasm' "$DATA" "$1"; }
blob_is() {  # blob_is <desc> <present|absent> <sha>
  if [ -f "$(blob_file "$3")" ]; then [ "$2" = present ] && ok "$1" || bad "$1 — the blob file $3 exists"
  else [ "$2" = absent ] && ok "$1" || bad "$1 — the blob file $3 is missing"; fi
}
# G10, never live: every `$blob` a stored object names has its file. <min> guards against a vacuous pass.
assert_closed() {  # assert_closed <desc> <min refs seen>
  local d="$1" min="$2" s refs missing=""
  refs="$(cat "$DATA"/store/state/*.json 2>/dev/null | grep -o '"\$blob" *: *"[0-9a-f]\{64\}"' | grep -o '[0-9a-f]\{64\}' | sort -u)"
  for s in $refs; do [ -f "$(blob_file "$s")" ] || missing="$missing $s"; done
  if [ "$(printf '%s\n' "$refs" | grep -c .)" -lt "$min" ]; then bad "$d: G10 saw fewer than $min stored references"
  elif [ -n "$missing" ]; then bad "$d: G10 a stored reference has no blob file:$missing"
  else ok "$d: G10 every stored reference has its blob file"; fi
}
mint_wizard() { local exp h p sig; exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"root\",\"exp\":$exp,\"roles\":[\"wizard\"]}" | b64url)
  sig=$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
gc_matrix() {  # gc_matrix <label> [extra env...]
  local label="$1"; shift
  local P="[$label]" t="$label-$$" atomic=0 iso=0
  printf '%s ' "$@" | grep -q 'RESTACT_CONSISTENCY=atomic-invocation' && atomic=1
  printf '%s ' "$@" | grep -q 'RESTACT_ISOLATION=process' && iso=1
  say "Orphaned blobs are reclaimed (#722) — $label"
  start_host "$@" || return
  # G1: an overwrite deletes the old bytes.
  a="g1-a-$t"; b="g1-b-$t"; sa="$(sha_of "$a")"; sb="$(sha_of "$b")"
  code "$P G1 PUT A" 201 -X PUT -H 'Content-Type: image/png' --data-binary "$a" "$B/act/gc/g1"
  blob_is "$P G1 A is stored" present "$sa"
  code "$P G1 PUT B over it" 204 -X PUT -H 'Content-Type: image/png' --data-binary "$b" "$B/act/gc/g1"
  blob_is "$P G1 A's file is gone" absent "$sa"
  blob_is "$P G1 B's file is present" present "$sb"
  body "$P G1 GET serves B" "$b" "$B/act/gc/g1"
  assert_closed "$P after G1" 1
  # G2: a delete deletes the bytes.
  code "$P G2 DELETE" 204 -X DELETE "$B/act/gc/g1"
  blob_is "$P G2 B's file is gone" absent "$sb"
  assert_closed "$P after G2" 0
  # G3: dedup. Two paths hold the same bytes; the file goes with the last reference.
  a="g3-$t"; sa="$(sha_of "$a")"
  code "$P G3 PUT at the first path" 201 -X PUT -H 'Content-Type: image/png' --data-binary "$a" "$B/act/gc/g3a"
  code "$P G3 PUT the same bytes at the second path" 201 -X PUT -H 'Content-Type: image/png' --data-binary "$a" "$B/act/gc/g3b"
  code "$P G3 DELETE the first" 204 -X DELETE "$B/act/gc/g3a"
  blob_is "$P G3 the file stays for the other path" present "$sa"
  body "$P G3 the other path still serves it" "$a" "$B/act/gc/g3b"
  assert_closed "$P after G3's first delete" 1
  code "$P G3 DELETE the second" 204 -X DELETE "$B/act/gc/g3b"
  blob_is "$P G3 the file is gone with the last reference" absent "$sa"
  assert_closed "$P after G3" 0
  if [ -n "$OP" ]; then
    local V="$B/act/modules?exec=public&kind=action&$WALL" one="g4-one-$t" two="g4-two-$t"
    # G4: two set-bytes in one invocation keep the last.
    code "$P deploy gc/g4:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$V&verb=gc/g4:probe"
    code "$P G4 create the object" 201 -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/gc/g4"
    body "$P G4 the invocation succeeds" 'ok' -X POST --data-binary $'multi\nsetbytes text/plain '"$one"$'\nsetbytes text/plain '"$two" "$B/act/gc/g4:probe"
    blob_is "$P G4 the first write's file is gone" absent "$(sha_of "$one")"
    blob_is "$P G4 the last write's file is present" present "$(sha_of "$two")"
    body "$P G4 the object serves the last write" "$two" "$B/act/gc/g4"
    assert_closed "$P after G4" 1
    # G5: a write whose invocation traps. Bound: never committed, so reclaimed. Foreign (-at): discarded
    # and reclaimed under atomic-invocation, committed (so kept) under conditional.
    local bound="g5-bound-$t" foreign="g5-foreign-$t"
    code "$P deploy gc/g5:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$V&verb=gc/g5:probe"
    code "$P G5 create the bound object" 201 -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/gc/g5"
    code "$P G5 create the foreign object" 201 -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/gc/g5f"
    body "$P G5 setbytes-trap ends in the probe's trap" 'probe-trap' -X POST --data-binary "setbytes-trap text/plain $bound" "$B/act/gc/g5:probe"
    blob_is "$P G5 the trapped bound write is gone" absent "$(sha_of "$bound")"
    body "$P G5 setbytesat-trap ends in the probe's trap" 'probe-trap' -X POST --data-binary "setbytesat-trap gc/g5f text/plain $foreign" "$B/act/gc/g5:probe"
    if [ "$atomic" = 1 ]; then
      blob_is "$P G5 atomic-invocation: the discarded foreign write is gone" absent "$(sha_of "$foreign")"
    else
      blob_is "$P G5 conditional: the committed foreign write is kept" present "$(sha_of "$foreign")"
      body "$P G5 conditional: and served" "$foreign" "$B/act/gc/g5f"
    fi
    assert_closed "$P after G5" 0
    # G6: a data value byte-identical to a deployed component shares its blob; deleting the value must
    # not delete the component.
    local csha; csha="$(sha256sum "$OP" | cut -d' ' -f1)"
    code "$P deploy gc/g6:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$V&verb=gc/g6:probe"
    blob_is "$P G6 control: the component's blob is stored" present "$csha"
    code "$P G6 PUT the component's own bytes as a value" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$OP" "$B/act/gc/g6"
    code "$P G6 DELETE the value" 204 -X DELETE "$B/act/gc/g6"
    blob_is "$P G6 the component's file remains" present "$csha"
    code "$P G6 the verb still invokes" 200 -X POST --data-binary 'bytes' "$B/act/gc/g6:probe"
    assert_closed "$P after G6" 0
    # G9 (isolation only): a worker killed at the deadline after a set-bytes reports nothing, and the
    # parent still reclaims what it wrote. The watcher proves the worker wrote before the kill.
    if [ "$iso" = 1 ]; then
      local spin="g9-spin-$t" ssha seen="$TMP/g9.seen"; ssha="$(sha_of "$spin")"; rm -f "$seen"
      stop_host; KEEP_DATA=1 start_host RESTACT_WORKER_TIMEOUT_MS=6000 "$@" || return
      code "$P deploy gc/g9:probe" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?exec=public&kind=action&wall_ms=120000&fuel=100000000000000&verb=gc/g9:probe"
      code "$P G9 create the object" 201 -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/gc/g9"
      ( for _ in $(seq 1 1000); do [ -f "$(blob_file "$ssha")" ] && { : > "$seen"; break; }; sleep 0.02; done ) &
      local wp=$!
      code "$P G9 the spinning worker is killed at the deadline" 504 -X POST --data-binary "setbytes-spin text/plain $spin" "$B/act/gc/g9:probe"
      kill "$wp" 2>/dev/null; wait "$wp" 2>/dev/null
      [ -f "$seen" ] && ok "$P G9 the worker wrote its blob before the kill" || bad "$P G9 the worker never wrote before the kill (vacuous)"
      blob_is "$P G9 the killed worker's blob is gone" absent "$ssha"
      assert_closed "$P after G9" 0
    fi
  else
    say "skip: G4-G6 and G9 need obj-probe (cargo-component)"
  fi
  stop_host; rm -rf "$DATA"; DATA=

  # G7: a restart. An overwrite after it still reclaims, and a file nothing references (planted while the
  # host is down) is swept at boot.
  start_host "$@" || return
  a="g7-a-$t"; b="g7-b-$t"; sa="$(sha_of "$a")"; sb="$(sha_of "$b")"
  code "$P G7 PUT A" 201 -X PUT -H 'Content-Type: image/png' --data-binary "$a" "$B/act/gc/g7"
  stop_host
  local orphan="g7-orphan-$t" osha; osha="$(sha_of "$orphan")"
  printf '%s' "$orphan" > "$(blob_file "$osha")"
  KEEP_DATA=1 start_host "$@" || return
  blob_is "$P G7 the planted orphan is swept at boot" absent "$osha"
  blob_is "$P G7 the referenced blob survives the boot" present "$sa"
  body "$P G7 and is served" "$a" "$B/act/gc/g7"
  code "$P G7 overwrite after the restart" 204 -X PUT -H 'Content-Type: image/png' --data-binary "$b" "$B/act/gc/g7"
  blob_is "$P G7 A is reclaimed after the restart" absent "$sa"
  blob_is "$P G7 B is present" present "$sb"
  assert_closed "$P after G7" 1
  stop_host; rm -rf "$DATA"; DATA=

  # G8: checkpoint, overwrite, offline restore, boot. The restored value reads back and its blob exists.
  if command -v openssl >/dev/null 2>&1; then
    local W=(-H "Authorization: Bearer $(mint_wizard)") snap
    start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_CHECKPOINT=role:wizard "$@" || return
    a="g8-a-$t"; b="g8-b-$t"; sa="$(sha_of "$a")"; sb="$(sha_of "$b")"
    code "$P G8 PUT A" 201 "${W[@]}" -X PUT -H 'Content-Type: image/png' --data-binary "$a" "$B/act/gc/g8"
    snap="$(curl -gs "${W[@]}" -X POST "$B/admin/checkpoint" | sed -n 's/.*"snapshot":"\([^"]*\)".*/\1/p')"
    [ -n "$snap" ] && [ -d "$DATA/snapshots/$snap" ] && ok "$P G8 checkpoint taken ($snap)" || bad "$P G8 no checkpoint snapshot"
    code "$P G8 overwrite with B" 204 "${W[@]}" -X PUT -H 'Content-Type: image/png' --data-binary "$b" "$B/act/gc/g8"
    blob_is "$P G8 A is reclaimed by the overwrite" absent "$sa"
    local snapdir="$DATA/snapshots/$snap"
    stop_host
    if env RESTACT_DATA_DIR="$DATA" ./target/debug/restactd restore --from "$snapdir" >"$TMP/restore.out" 2>&1; then ok "$P G8 offline restore"; else bad "$P G8 restore failed: $(head -c 300 "$TMP/restore.out")"; fi
    KEEP_DATA=1 start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_CHECKPOINT=role:wizard "$@" || return
    body "$P G8 the restored value reads back" "$a" "${W[@]}" "$B/act/gc/g8"
    blob_is "$P G8 the restored value's blob exists" present "$sa"
    blob_is "$P G8 the overwritten-then-restored-away blob is swept at boot" absent "$sb"
    assert_closed "$P after G8" 1
    stop_host; rm -rf "$DATA"; DATA=
  else
    say "skip: G8 needs openssl"
  fi
}
gc_matrix "in-process"
gc_matrix "in-process atomic-invocation" RESTACT_CONSISTENCY=atomic-invocation
gc_matrix "process-isolation" RESTACT_ISOLATION=process

# Binary writes publish the lifecycle event a JSON write does (ADR-0157), to an exact-topic and a
# `?scope=subtree` subscriber; a verb's set-bytes and set-bytes-at too (the parent republishes a worker's).
# A stream is read until the frame a cell expects arrives or SSE_WAIT seconds pass, never for a fixed window: a
# host stalled by disk pressure for a few seconds otherwise outlives the reader and the frame is "missing".
SSE_WAIT="${SSE_WAIT:-60}"
sse_await() {  # sse_await <file> <pattern>: wait for a line matching <pattern> in <file>, up to SSE_WAIT seconds
  # A reader that has exited (a 4xx/5xx answer, its own cap) can add nothing, so the wait ends then; sse_start
  # leaves the reader's pid beside its output file.
  local i pid="" pf="${1%.hdr}.pid"
  [ -f "$pf" ] && pid="$(cat "$pf")"
  for ((i = 0; i < SSE_WAIT * 20; i++)); do
    grep -q -- "$2" "$1" 2>/dev/null && return 0
    if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then grep -q -- "$2" "$1" 2>/dev/null; return; fi
    sleep 0.05
  done
  return 1
}
sse_start() {  # sse_start <outfile> <url> [curl args...]: a background event-stream reader, returned once the host holds the subscription
  local out="$1" url="$2"; shift 2
  : >"$out"; rm -f "$out.hdr" "$out.pid"
  curl -gsN -m $((SSE_WAIT * 2 + 60)) -D "$out.hdr" -H 'Accept: text/event-stream' "$@" "$url" >"$out" 2>/dev/null &
  SSE_PID=$!
  echo "$SSE_PID" >"$out.pid"
  # The headers go out only once the subscription exists, so a write after this point is never missed.
  sse_await "$out.hdr" '^HTTP/[0-9.]* 200' || bad "no event-stream response from $url within ${SSE_WAIT}s"
}
sse_stop() {  # sse_stop <pid>...: end the readers started above
  [ $# -gt 0 ] || return 0  # a bare wait would also reap every other background job
  kill "$@" 2>/dev/null; wait "$@" 2>/dev/null
}
sse_has() {  # sse_has <desc> <file> <pattern>
  sse_await "$2" "$3" && ok "$1" || bad "$1 — no '$3' in the stream ($(tr '\n' ' ' < "$2" | head -c 400))"
}
sse_lacks() {  # sse_lacks <desc> <file> <pattern>
  grep -q -- "$3" "$2" && bad "$1 — '$3' in the stream ($(tr '\n' ' ' < "$2" | head -c 400))" || ok "$1"
}
sse_order() {  # sse_order <desc> <file>: the first onCreate frame precedes the first onChange frame
  local c ch
  c="$(grep -n '^event: onCreate' "$2" | head -1 | cut -d: -f1)"; ch="$(grep -n '^event: onChange' "$2" | head -1 | cut -d: -f1)"
  if [ -n "$c" ] && [ -n "$ch" ] && [ "$c" -lt "$ch" ]; then ok "$1"; else bad "$1 — onCreate at line '${c:-none}', onChange at '${ch:-none}'"; fi
}
events_matrix() {  # events_matrix <label> [extra env...]
  local label="$1"; shift
  local P="[$label]" ATT=(-H "Authorization: Bearer $(mint alice)") S1 S2 S3 S4 P1 P2
  local POL='{"read":["public"],"write":["owner"],"delete":["owner"]}'
  say "Binary writes publish lifecycle events (ADR-0157) — $label"
  start_host RESTACT_JWT_SECRET="$SECRET" "$@" || return
  S1="$TMP/ev1.sse"; S2="$TMP/ev2.sse"; S3="$TMP/ev3.sse"; S4="$TMP/ev4.sse"
  printf '\x89PNG\r\n\x1a\nev-one-\x00' > "$TMP/ev1.png"; printf '\x89PNG\r\n\x1a\nev-two-\x00' > "$TMP/ev2.png"

  # An exact-topic subscriber: the create is replayed from the start of the object's life, the overwrite is live.
  code "$P binary PUT creates evb/one" 201 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/ev1.png" "$B/act/evb/one"
  sse_start "$S1" "$B/act/evb/one" "${ATT[@]}" -H 'Last-Event-ID: 0'; P1=$SSE_PID
  code "$P binary PUT overwrites evb/one" 204 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/ev2.png" "$B/act/evb/one"
  sse_has   "$P the binary create published onCreate" "$S1" '^event: onCreate'
  sse_has   "$P the binary overwrite published onChange" "$S1" '^event: onChange'
  sse_stop "$P1"
  sse_order "$P onCreate precedes onChange" "$S1"
  sse_has   "$P the event names the object" "$S1" '"object":"evb/one"'
  sse_has   "$P the event carries the writer" "$S1" '"subject":"alice"'
  sse_has   "$P the event carries the host publisher stamp" "$S1" '"\$publisher"'
  sse_lacks "$P the payload has no \$blob member" "$S1" '\$blob'

  # A subtree subscriber on the parent sees the descendant's binary writes (ADR-0083).
  code "$P PUT parent evs" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",\"\$policy\":$POL}" "$B/act/evs"
  sse_start "$S2" "$B/act/evs?scope=subtree" "${ATT[@]}"; P1=$SSE_PID
  code "$P binary PUT creates evs/child" 201 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/ev1.png" "$B/act/evs/child"
  code "$P binary PUT overwrites evs/child" 204 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/ev2.png" "$B/act/evs/child"
  sse_has   "$P the subtree subscriber saw the descendant's onCreate" "$S2" '^event: onCreate'
  sse_has   "$P ... and its onChange" "$S2" '^event: onChange'
  sse_stop "$P1"
  sse_has   "$P ... naming the descendant" "$S2" '"object":"evs/child"'
  sse_lacks "$P the subtree payload has no \$blob member" "$S2" '\$blob'

  # A write refused before it commits publishes nothing: the stream stays at the control's frames.
  code "$P PUT evr JSON (control object)" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",\"\$policy\":$POL}" "$B/act/evr"
  sse_start "$S3" "$B/act/evr" "${ATT[@]}"; P1=$SSE_PID
  head -c 2000000 /dev/zero > "$TMP/ev-big.bin"
  code "$P over the blob cap is refused (413)" 413 "${ATT[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/ev-big.bin" "$B/act/evr"
  code "$P a body with no Content-Type is refused (415)" 415 "${ATT[@]}" -X PUT -H 'Content-Type:' --data-binary @"$TMP/ev1.png" "$B/act/evr"
  code "$P a failed If-Match is refused (412)" 412 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' -H 'If-Match: "nope"' --data-binary @"$TMP/ev1.png" "$B/act/evr"
  code "$P control: a binary PUT that is accepted" 204 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/ev1.png" "$B/act/evr"
  # The accepted write's frame comes first: an onDelete moves the deletion floor when it is published, and a stream
  # still unread at it loses its earlier events (ADR-0156), so the marker below could drop the frame being counted.
  # The settle covers a frame a refused write would wrongly have published just before it.
  sse_await "$S3" '^event: onChange' || bad "$P the accepted write's onChange never reached the stream"
  sleep 1
  # Events on one topic arrive in order, so once the delete's onDelete is here nothing earlier is still in flight.
  code "$P DELETE evr (the marker that ends the stream's expected frames)" 204 "${ATT[@]}" -X DELETE "$B/act/evr"
  sse_await "$S3" '^event: onDelete' || bad "$P the delete marker's onDelete never reached the stream"
  sse_stop "$P1"
  local nch; nch="$(grep -c '^event: onChange' "$S3")"
  [ "$nch" = 1 ] && ok "$P exactly one onChange: the accepted write's, none from the three refusals" || bad "$P wanted exactly 1 onChange frame, got $nch ($(tr '\n' ' ' < "$S3" | head -c 300))"

  # DELETE of a binary object is an ordinary delete.
  code "$P binary PUT creates evd" 201 "${ATT[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$TMP/ev1.png" "$B/act/evd"
  sse_start "$S4" "$B/act/evd" "${ATT[@]}" -H 'Last-Event-ID: 0'; P1=$SSE_PID
  code "$P DELETE evd" 204 "${ATT[@]}" -X DELETE "$B/act/evd"
  sse_has   "$P pins: the delete of a binary object published onDelete" "$S4" '^event: onDelete'
  sse_stop "$P1"

  # A verb's writes (obj-probe): set-bytes on the bound object, set-bytes-at on another.
  if [ -n "$OP" ]; then
    local V1="$TMP/ev5.sse" V2="$TMP/ev6.sse"
    code "$P PUT evv/home" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",\"\$policy\":$POL}" "$B/act/evv/home"
    code "$P PUT evv/foreign" 201 "${ATT[@]}" -X PUT -H 'Content-Type: application/json' -d "{\"k\":\"v\",\"\$policy\":$POL}" "$B/act/evv/foreign"
    code "$P deploy evv/home:probe" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=evv/home:probe&kind=action&object=allow&exec=public&$WALL"
    sse_start "$V1" "$B/act/evv/home" "${ATT[@]}"; P1=$SSE_PID
    sse_start "$V2" "$B/act/evv/foreign" "${ATT[@]}"; P2=$SSE_PID
    body "$P the verb's set-bytes" 'ok' "${ATT[@]}" -X POST --data-binary 'setbytes image/png via-verb' "$B/act/evv/home:probe"
    body "$P the verb's set-bytes-at" 'ok' "${ATT[@]}" -X POST --data-binary 'setbytesat evv/foreign image/png via-verb-at' "$B/act/evv/home:probe"
    sse_has   "$P set-bytes published onChange on the bound object" "$V1" '^event: onChange'
    sse_has   "$P ... naming it" "$V1" '"object":"evv/home"'
    sse_has   "$P set-bytes-at published onChange on the other object" "$V2" '^event: onChange'
    sse_has   "$P ... naming it" "$V2" '"object":"evv/foreign"'
    sse_has   "$P ... as an event with a stream id (a parent-sequenced frame)" "$V2" '^id: '
    sse_stop "$P1" "$P2"
    sse_lacks "$P the verb's event payload has no \$blob member" "$V2" '\$blob'
    # A function cannot write bytes, and the refusal publishes nothing: the replay's onChange count does not move.
    local n0 n1 REPLAY_N
    # The replay is the ring's retained frames written back to back once the subscription exists: wait for the
    # verb write's onChange, then settle so a frame a refused write wrongly published would be here too. Sets
    # REPLAY_N (a command substitution would lose the verdicts).
    replay_changes() {
      local f="$TMP/ev7.sse"
      sse_start "$f" "$B/act/evv/home" "${ATT[@]}" -H 'Last-Event-ID: 0'
      sse_await "$f" '^event: onChange' || bad "$P the replay holds no onChange within ${SSE_WAIT}s"
      sleep 1
      sse_stop "$SSE_PID"
      REPLAY_N="$(grep -c '^event: onChange' "$f")"
    }
    code "$P deploy evv/home:fprobe (function)" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=evv/home:fprobe&kind=function&object=allow&exec=public&$WALL"
    replay_changes; n0=$REPLAY_N
    [ "$n0" -ge 1 ] && ok "$P control: the bound object's replay holds the verb write's onChange ($n0)" || bad "$P control: no onChange in the bound object's replay"
    code "$P a function's set-bytes is refused (403)" 403 "${ATT[@]}" -X GET --data-binary 'setbytes image/png nope' "$B/act/evv/home:fprobe"
    replay_changes; n1=$REPLAY_N
    [ "$n1" = "$n0" ] && ok "$P a refused verb write published nothing (onChange count stays $n1)" || bad "$P a refused verb write published ($n0 -> $n1 onChange events)"
  fi
  stop_host
}
events_matrix "in-process"
events_matrix "in-process atomic-invocation" RESTACT_CONSISTENCY=atomic-invocation
events_matrix "process-isolation" RESTACT_ISOLATION=process

# restact-sdk wrappers `object::set_bytes` / `set_bytes_at` (feature `object-binary-write`): examples/bytes-sdk
# writes through the SDK, not the raw bindings. Both backends. A build failure is a FAIL, not a skip, because
# the section is the proof the wrappers exist. The storage-quota leg mirrors quota_matrix: an overwrite fits,
# a second object past the cap is 429, on both backends.
BS=examples/bytes-sdk/target/wasm32-wasip2/release/bytes_sdk.wasm
BS_OK=1
if ! build_guest sdk bytes-sdk; then
  bad "examples/bytes-sdk failed to build (the SDK lacks object::set_bytes / set_bytes_at?)"; BS_OK=
fi
sdk_write_matrix() {  # sdk_write_matrix <label> [extra env...]
  local label="$1"; shift
  local P="[$label]" ATT=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)")
  local JSONH='Content-Type: application/json' U="$B/act/modules" DEP="exec=public&$WALL"
  say "restact-sdk set_bytes / set_bytes_at (bytes-sdk) — $label"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOB_BYTES=1048576 "$@" || return
  code "$P PUT sdkw/home (only alice writes)" 201 "${ATT[@]}" -X PUT -H "$JSONH" -d '{"k":"v","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/sdkw/home"
  code "$P PUT sdkw/shared (bob may write)" 201 "${ATT[@]}" -X PUT -H "$JSONH" -d '{"k":"v","$policy":{"read":["public"],"write":["owner","sub:bob"]}}' "$B/act/sdkw/shared"
  local o
  for o in home shared; do
    code "$P deploy sdkw/$o:w" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$BS" "$U?verb=sdkw/$o:w&kind=action&$DEP"
  done

  # set_bytes: the bound object serves the exact bytes with the written type.
  body "$P set_bytes on the bound object" 'ok' "${ATT[@]}" -X POST --data-binary 'set image/png sdk-bytes-1' "$B/act/sdkw/home:w"
  printf 'sdk-bytes-1' > "$TMP/sdk-want.bin"
  curl -gs "${ATT[@]}" "$B/act/sdkw/home" -o "$TMP/sdk-back.bin"
  if cmp -s "$TMP/sdk-want.bin" "$TMP/sdk-back.bin"; then ok "$P GET serves the exact bytes written"; else bad "$P GET bytes differ ($(wc -c < "$TMP/sdk-back.bin") read)"; fi
  hdr "$P GET serves the written content type" 'content-type: image/png' "${ATT[@]}" "$B/act/sdkw/home"

  # set_bytes_at: a verb writes a foreign object its caller may write; the bytes and type read back.
  body "$P set_bytes_at on a foreign object the caller may write (alice)" 'ok' "${ATT[@]}" -X POST --data-binary 'setat sdkw/shared text/plain by-alice' "$B/act/sdkw/home:w"
  body "$P ... and it reads back" 'by-alice' "${ATT[@]}" "$B/act/sdkw/shared"
  hdr "$P ... with its type" 'content-type: text/plain' "${ATT[@]}" "$B/act/sdkw/shared"
  # Thumbnail: read one value, write a derived one.
  body "$P thumb reads one object and writes the bound one" 'len=8' "${BOB[@]}" -X POST --data-binary 'thumb sdkw/home' "$B/act/sdkw/shared:w"
  body "$P ... the thumbnail is the first 8 bytes" 'sdk-byte' "${BOB[@]}" "$B/act/sdkw/shared"
  hdr "$P ... with the source's type" 'content-type: image/png' "${BOB[@]}" "$B/act/sdkw/shared"
  nbody "$P ... and only those" 'sdk-bytes-1' "${BOB[@]}" "$B/act/sdkw/shared"

  # Authority: bob's verb may not write alice's object, by either wrapper; the refusal stores nothing.
  code "$P foreign set_bytes_at without authority is refused (403)" 403 "${BOB[@]}" -X POST --data-binary 'setat sdkw/home text/plain nope' "$B/act/sdkw/shared:w"
  nbody "$P ... and nothing was written there" 'nope' "${ATT[@]}" "$B/act/sdkw/home"
  code "$P bound set_bytes without authority is refused (403)" 403 "${BOB[@]}" -X POST --data-binary 'set text/plain nope' "$B/act/sdkw/home:w"
  nbody "$P ... and nothing was written (bound)" 'nope' "${ATT[@]}" "$B/act/sdkw/home"
  code "$P the reserved @ namespace is refused (403)" 403 "${ATT[@]}" -X POST --data-binary 'setat @/x text/plain nope' "$B/act/sdkw/home:w"
  code "$P a JSON type is refused (422)" 422 "${BOB[@]}" -X POST --data-binary 'set application/json {"x":1}' "$B/act/sdkw/shared:w"
  body "$P the bytes bob last wrote survive the refusals" 'sdk-byte' "${BOB[@]}" "$B/act/sdkw/shared"

  # Caps: exactly RESTACT_MAX_BLOB_BYTES is stored, one over is 413 and leaves the value alone.
  code "$P a write of exactly the cap" 200 "${BOB[@]}" -X POST --data-binary 'setn application/octet-stream 1048576' "$B/act/sdkw/shared:w"
  code "$P a write one byte over the cap -> 413" 413 "${BOB[@]}" -X POST --data-binary 'setn application/octet-stream 1048577' "$B/act/sdkw/shared:w"
  curl -gs "${BOB[@]}" "$B/act/sdkw/shared" -o "$TMP/sdk-cap.bin"
  [ "$(wc -c < "$TMP/sdk-cap.bin")" -eq 1048576 ] && ok "$P ... the stored value is still the cap-sized one" || bad "$P the over-cap write changed the value ($(wc -c < "$TMP/sdk-cap.bin") bytes)"

  # Storage residency (ADR-0152), a fresh host with a 100-byte cap: the owner's holdings are capped, so an
  # overwrite of the held object fits and only a second object that adds bytes is refused.
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_QUOTA_STORAGE_BYTES=100 "$@" || return
  local pol='"$policy":{"read":["public"],"write":["owner","sub:bob"]}'
  code "$P PUT sdkw/q" 201 "${ATT[@]}" -X PUT -H "$JSONH" -d "{\"k\":\"v\",$pol}" "$B/act/sdkw/q"
  code "$P PUT sdkw/q2 (a second object of alice's)" 201 "${ATT[@]}" -X PUT -H "$JSONH" -d "{\"k\":\"v\",$pol}" "$B/act/sdkw/q2"
  code "$P deploy sdkw/q:w" 201 "${ATT[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$BS" "$U?verb=sdkw/q:w&kind=action&$DEP"
  local sixty; sixty="$(head -c 60 /dev/zero | tr '\0' 'a')"
  code "$P the first 60 bytes fit under the 100-byte cap" 200 "${BOB[@]}" -X POST --data-binary "set text/plain $sixty" "$B/act/sdkw/q:w"
  code "$P overwriting the held object with set_bytes fits (replaces its own bytes)" 200 "${BOB[@]}" -X POST --data-binary "set text/plain $sixty" "$B/act/sdkw/q:w"
  code "$P overwriting it with set_bytes_at fits too" 200 "${BOB[@]}" -X POST --data-binary "setat sdkw/q text/plain $sixty" "$B/act/sdkw/q:w"
  code "$P set_bytes_at onto a second object past the cap -> 429" 429 "${BOB[@]}" -X POST --data-binary "setat sdkw/q2 text/plain $sixty" "$B/act/sdkw/q:w"
  nbody "$P ... the refused write stored nothing on the second object" "$sixty" "${BOB[@]}" "$B/act/sdkw/q2"
  body "$P ... and the first object still holds its blob" "$sixty" "${BOB[@]}" "$B/act/sdkw/q"
  stop_host
}
if [ -n "$BS_OK" ] && command -v openssl >/dev/null 2>&1; then
  sdk_write_matrix "in-process"
  sdk_write_matrix "process-isolation" RESTACT_ISOLATION=process
elif [ -n "$BS_OK" ]; then
  say "skip: the bytes-sdk legs need openssl"
fi

# Per-owner STORAGE residency cap (ADR-0152, RESTACT_QUOTA_STORAGE_BYTES): the cap bounds the blob
# bytes an owner holds NOW, so an overwrite replaces its own bytes, a delete frees them, and only
# a write that would take the holdings past the cap is 429. Cap = 1500 bytes; each blob is 1000.
say "Storage quota — RESTACT_QUOTA_STORAGE_BYTES bounds the blob bytes held"
start_host RESTACT_QUOTA_STORAGE_BYTES=1500 || true
head -c 1000 /dev/zero > "$TMP/k1.bin"
code "[quota] 1st blob (1000B, under 1500 cap) -> 201" 201 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/a"
code "[quota] overwriting the held object, repeatedly, fits -> 204" 204 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/a"
code "[quota] ... and again -> 204" 204 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/a"
code "[quota] 2nd object (→2000B held, over cap) -> 429" 429 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/b"
# ADR-0057 signaling: a STORAGE 429 is not a "wait and retry" condition (stored
# bytes don't expire with time), so it names the dimension and carries NO
# Retry-After — unlike a windowed fuel/calls 429.
sresp="$(curl -gsi -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/c")"
case "$sresp" in
  *'per-tenant storage quota exhausted'*) ok "[quota] storage 429 names the storage dimension" ;;
  *) bad "[quota] storage 429 detail: $(printf '%s' "$sresp" | tail -1)" ;;
esac
if printf '%s' "$sresp" | grep -qi '^retry-after:'; then
  bad "[quota] storage 429 must not promise a Retry-After"
else
  ok "[quota] storage 429 carries no Retry-After (waiting never helps)"
fi
# A delete frees the bytes: the refused object now fits, and is then refused again behind a third.
code "[quota] DELETE the held object -> 204" 204 -X DELETE "$B/act/store/a"
code "[quota] the refused blob now fits -> 201" 201 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/b"
code "[quota] and a further object is refused again -> 429" 429 \
     -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$TMP/k1.bin" "$B/act/store/d"
# A JSON PUT is unaffected by the storage cap (storage ≠ compute/calls).
code "[quota] JSON PUT unaffected by storage cap -> 201" 201 \
     -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/store/json"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
