#!/usr/bin/env bash
# M9 task 4 — put_blob / get_blob (DESIGN.md D26): a PNG round-trips byte-identically with its
# Content-Type and ETag, RESTACT_MCP_MAX_BLOB_BYTES refuses an oversize file locally, the host's own
# 413 surfaces as a tool error, file-root escapes and facet paths are refused before anything
# reaches the host, get_blob never overwrites or creates directories, and with the root unset both
# tools are absent. Written BEFORE the implementation (TDD): every round below is red until it lands.
#
# The "host does not advertise binary-values" gate cannot be reproduced black-box (the reference
# host advertises the token unconditionally, ADR-0053); the unit tests in cli/src/mcp/tools.rs and
# cli/src/mcp/bridge.rs (m9_blob_tests) pin that direction against a mock host.
#
# Port/kill discipline: this suite runs its host on its OWN port and kills only by the PID lib.sh
# recorded (`stop_host`) — it deliberately has no by-pattern kill.
set -u
cd "$(dirname "$0")" || exit 1
M9B_PORT="${M9B_PORT:-18193}"
BASE="http://127.0.0.1:$M9B_PORT"
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner

# The host's own blob cap (ADR-0053): 1 MiB, so a 2 MiB upload is the host's 413 while the
# bridge's default 25 MiB local cap lets it through.
HOSTENV="RESTACT_BIND=127.0.0.1:$M9B_PORT"
HOST_CAP=1048576

call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
tool_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }
refused_call() { printf '%s' "$BODY" | jq -e '(has("error")) or (.result.isError == true)' >/dev/null 2>&1; }
# the host's status for GET /v1/<path>, never following anything
status_of() { curl -gs -o /dev/null -w '%{http_code}' "$BASE/v1/$1"; }

# A PNG-shaped file: the real 8-byte signature, then bytes that are not valid UTF-8.
make_png() { { printf '\x89PNG\r\n\x1a\n\x00\xff\xfe'; head -c "$2" /dev/urandom; } >"$1"; }

run_roundtrip_round() {
  say "M9 task 4 — a PNG round-trips byte-identically with Content-Type and ETag"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" "RESTACT_MAX_BLOB_BYTES=$HOST_CAP" || exit 1
  make_png "$FILE_ROOT/logo.png" 5000
  mkdir "$FILE_ROOT/dl"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true

  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | index("put_blob")) != null and ([.result.tools[].name] | index("get_blob")) != null
      and ((.result.tools[] | select(.name=="get_blob") | .inputSchema.properties) | has("inline") and has("overwrite"))
    ' >/dev/null 2>&1; then
    ok "with RESTACT_MCP_FILE_ROOT set, put_blob and get_blob are listed (get_blob offers inline and overwrite)"
  else
    bad "blob tools missing or incomplete in tools/list: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi

  call put_blob '{"path":"art/logo","file":"logo.png","content_type":"image/png"}'
  tool_ok && ok "put_blob uploads logo.png" || bad "put_blob failed: $BODY"

  curl -gs -D "$FILE_ROOT/h.txt" -o "$FILE_ROOT/served.png" "$BASE/v1/art/logo"
  if cmp -s "$FILE_ROOT/logo.png" "$FILE_ROOT/served.png"; then
    ok "the host serves the exact bytes that were uploaded"
  else
    bad "host bytes differ from the uploaded file"
  fi
  if grep -qi '^content-type: *image/png' "$FILE_ROOT/h.txt"; then
    ok "the host stored Content-Type image/png"
  else
    bad "host Content-Type is not image/png: $(grep -i '^content-type' "$FILE_ROOT/h.txt")"
  fi
  ETAG=$(grep -i '^etag:' "$FILE_ROOT/h.txt" | sed 's/^[^:]*: *//' | tr -d '\r')
  [ -n "$ETAG" ] && ok "the host served an ETag ($ETAG)" || bad "no ETag served"

  # JSON-family types and empty files are not blob uploads: refused locally, nothing sent.
  echo '{"title":"from-file"}' >"$FILE_ROOT/settings.json"
  : >"$FILE_ROOT/empty.bin"
  for ct in application/json 'Application/JSON; charset=utf-8' text/json application/ld+json; do
    call put_blob "$(jq -nc --arg c "$ct" '{path:"art/jsonput",file:"settings.json",content_type:$c}')"
    refused_call && ok "put_blob refuses content type '$ct'" || bad "put_blob accepted '$ct': $BODY"
  done
  call put_blob '{"path":"art/jsonput","file":"empty.bin","content_type":"application/octet-stream"}'
  refused_call && ok "put_blob refuses an empty file" || bad "put_blob accepted an empty file: $BODY"
  [ "$(status_of art/jsonput)" = "404" ] && ok "none of the refused uploads touched art/jsonput" || bad "art/jsonput exists on the host"

  call get_blob '{"path":"art/logo","file":"dl/copy.png"}'
  if tool_ok && cmp -s "$FILE_ROOT/logo.png" "$FILE_ROOT/dl/copy.png"; then
    ok "get_blob writes a byte-identical copy under the root"
  else
    bad "get_blob copy missing or different: $BODY"
  fi
  SIZE=$(wc -c <"$FILE_ROOT/logo.png" | tr -d ' ')
  if printf '%s' "$BODY" | jq -e --argjson n "$SIZE" --arg etag "$ETAG" '
      .result.structuredContent.bytes == $n
      and .result.structuredContent.contentType == "image/png"
      and .result.structuredContent.etag == $etag
    ' >/dev/null 2>&1; then
    ok "get_blob reports {bytes, contentType, etag} matching the host"
  else
    bad "get_blob result lacks matching bytes/contentType/etag (size=$SIZE etag=$ETAG): $BODY"
  fi

  # no overwrite without the flag, the file stays byte-identical
  head -c 64 /dev/urandom >"$FILE_ROOT/dl/keep.bin"
  cp "$FILE_ROOT/dl/keep.bin" "$FILE_ROOT/keep.orig"
  call get_blob '{"path":"art/logo","file":"dl/keep.bin"}'
  if refused_call && cmp -s "$FILE_ROOT/dl/keep.bin" "$FILE_ROOT/keep.orig"; then
    ok "get_blob onto an existing file is refused and the file is untouched"
  else
    bad "get_blob overwrote (or did not refuse) an existing file: $BODY"
  fi
  call get_blob '{"path":"art/logo","file":"dl/keep.bin","overwrite":true}'
  if tool_ok && cmp -s "$FILE_ROOT/logo.png" "$FILE_ROOT/dl/keep.bin"; then
    ok "overwrite:true replaces the file"
  else
    bad "overwrite:true did not replace the file: $BODY"
  fi

  # inline: base64 for at most 64 KiB
  call get_blob '{"path":"art/logo","file":"dl/inline.png","inline":true}'
  if tool_ok && [ "$(printf '%s' "$BODY" | jq -r '.result.structuredContent.base64' | base64 -d | cmp - "$FILE_ROOT/logo.png" && echo same)" = "same" ]; then
    ok "inline:true returns the bytes as base64"
  else
    bad "inline:true did not return the exact bytes as base64: $BODY"
  fi
  head -c 70000 /dev/urandom >"$FILE_ROOT/big.bin"
  call put_blob '{"path":"art/big","file":"big.bin","content_type":"application/octet-stream"}'
  tool_ok || bad "seed put_blob of a 70000-byte blob failed: $BODY"
  call get_blob '{"path":"art/big","file":"dl/big-inline.bin","inline":true}'
  if refused_call && [ ! -e "$FILE_ROOT/dl/big-inline.bin" ]; then
    ok "inline:true above 64 KiB is refused"
  else
    bad "inline above 64 KiB must be refused: $BODY"
  fi
  call get_blob '{"path":"art/big","file":"dl/big.bin"}'
  if tool_ok && cmp -s "$FILE_ROOT/big.bin" "$FILE_ROOT/dl/big.bin"; then
    ok "the same 70000-byte blob downloads to a file"
  else
    bad "70000-byte blob did not download to a file: $BODY"
  fi

  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
}

run_cap_round() {
  say "M9 task 4 — RESTACT_MCP_MAX_BLOB_BYTES refuses locally; the host's 413 surfaces"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" "RESTACT_MAX_BLOB_BYTES=$HOST_CAP" || exit 1
  head -c 500 /dev/urandom >"$FILE_ROOT/ok.bin"
  head -c 2000 /dev/urandom >"$FILE_ROOT/over.bin"
  head -c $((HOST_CAP * 2)) /dev/urandom >"$FILE_ROOT/huge.bin"

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_MAX_BLOB_BYTES=1000
  call put_blob '{"path":"art/ok","file":"ok.bin","content_type":"application/octet-stream"}'
  tool_ok && ok "a file under RESTACT_MCP_MAX_BLOB_BYTES uploads" || bad "an under-cap file was refused: $BODY"
  call put_blob '{"path":"art/over","file":"over.bin","content_type":"application/octet-stream"}'
  if refused_call && printf '%s' "$BODY" | jq -e '[.. | strings] | join(" ") | test("RESTACT_MCP_MAX_BLOB_BYTES")' >/dev/null 2>&1; then
    ok "a 2000-byte file over RESTACT_MCP_MAX_BLOB_BYTES=1000 is refused, naming the knob"
  else
    bad "an over-cap file must be refused naming the knob: $BODY"
  fi
  call get_object '{"path":"art/ok"}'
  if tool_ok && printf '%s' "$BODY" | jq -e '(.result.content // []) | length > 0' >/dev/null 2>&1; then
    ok "get_object of a 500-byte object under RESTACT_MCP_MAX_BLOB_BYTES=1000 returns inline"
  else
    bad "an under-cap get_object must return inline: $BODY"
  fi
  head -c 1500 /dev/urandom >"$FILE_ROOT/mid.bin"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: application/octet-stream' --data-binary @"$FILE_ROOT/mid.bin" "$BASE/v1/art/mid")" = "201" ] \
    || bad "seeding art/mid (1500 bytes) failed"
  call get_object '{"path":"art/mid"}'
  if refused_call && printf '%s' "$BODY" | jq -e '[.. | strings] | join(" ") | test("RESTACT_MCP_MAX_BLOB_BYTES")' >/dev/null 2>&1; then
    ok "get_object of a 1500-byte object over RESTACT_MCP_MAX_BLOB_BYTES=1000 is refused, naming the knob"
  else
    bad "an over-cap get_object must be refused naming the knob: $BODY"
  fi
  [ "$(status_of art/over)" = "404" ] && ok "the refused file never reached the host" || bad "art/over exists on the host"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT"
  call put_blob '{"path":"art/huge","file":"huge.bin","content_type":"application/octet-stream"}'
  if printf '%s' "$BODY" | jq -e '.result.isError == true and .result.structuredContent.status == 413' >/dev/null 2>&1; then
    ok "a file over the HOST's blob cap (default local cap lets it through) is the host's 413 as a tool error"
  else
    bad "the host's 413 should surface as a tool error with status 413: $BODY"
  fi
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
}

run_confinement_round() {
  say "M9 task 4 — root escapes and facet paths are refused before anything reaches the host"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  OUTSIDE=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || exit 1
  make_png "$FILE_ROOT/logo.png" 200
  echo "secret" >"$OUTSIDE/secret.txt"
  mkdir "$FILE_ROOT/sub"
  ln -s "$OUTSIDE/secret.txt" "$FILE_ROOT/leak.txt"
  ln -s "$OUTSIDE" "$FILE_ROOT/portal"
  ln -s "$OUTSIDE/planted.png" "$FILE_ROOT/dangling.png"
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true

  call put_blob '{"path":"art/ok","file":"logo.png","content_type":"image/png"}'
  tool_ok && ok "control: a file inside the root uploads" || bad "control upload failed: $BODY"

  for f in "../$(basename "$OUTSIDE")/secret.txt" "sub/../../$(basename "$OUTSIDE")/secret.txt" "$OUTSIDE/secret.txt" \
           "leak.txt" "portal/secret.txt" "sub" "." "logo.png/"; do
    call put_blob "$(jq -nc --arg f "$f" '{path:"art/escape",file:$f,content_type:"text/plain"}')"
    refused_call && ok "put_blob refuses file '$f'" || bad "put_blob accepted file '$f': $BODY"
  done
  [ "$(status_of art/escape)" = "404" ] && ok "none of the refused uploads created art/escape" || bad "art/escape exists on the host"

  call get_blob '{"path":"art/ok","file":"fresh.png"}'
  tool_ok && ok "control: get_blob writes a new file in the root" || bad "control download failed: $BODY"
  for f in "../$(basename "$OUTSIDE")/x.png" "$OUTSIDE/x.png" "portal/x.png" "leak.txt" "dangling.png" "nodir/x.png" "sub/"; do
    call get_blob "$(jq -nc --arg f "$f" '{path:"art/ok",file:$f,overwrite:true}')"
    refused_call && ok "get_blob refuses file '$f' even with overwrite" || bad "get_blob accepted file '$f': $BODY"
  done
  if [ "$(cat "$OUTSIDE/secret.txt")" = "secret" ] && [ ! -e "$OUTSIDE/x.png" ] && [ ! -e "$OUTSIDE/planted.png" ] && [ ! -e "$FILE_ROOT/nodir" ]; then
    ok "nothing was written outside the root and no directory was created"
  else
    bad "a refused download still wrote outside the root or created a directory"
  fi

  for p in 'art/ok?meta=policy' 'art/ok#f' 'art/ok:verb' 'art/../ok' 'art/a%2Fb'; do
    call put_blob "$(jq -nc --arg p "$p" '{path:$p,file:"logo.png",content_type:"image/png"}')"
    refused_call && ok "put_blob refuses path '$p'" || bad "put_blob accepted path '$p': $BODY"
    call get_blob "$(jq -nc --arg p "$p" '{path:$p,file:"other.png"}')"
    refused_call && ok "get_blob refuses path '$p'" || bad "get_blob accepted path '$p': $BODY"
  done
  [ ! -e "$FILE_ROOT/other.png" ] && ok "a refused path wrote no file" || bad "other.png was written for a refused path"

  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT" "$OUTSIDE"
}

run_gating_round() {
  say "M9 task 4 — gates: no root means no blob tools; data writes off means no put_blob"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || exit 1
  mcp_start RESTACT_MCP_HOST_URL="$BASE"
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | (index("put_blob") == null) and (index("get_blob") == null)' >/dev/null 2>&1; then
    ok "with RESTACT_MCP_FILE_ROOT unset, put_blob and get_blob are both absent"
  else
    bad "blob tools listed with no file root: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  call put_blob '{"path":"art/x","file":"x.png","content_type":"image/png"}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && ok "calling put_blob anyway is invalid_params" || bad "put_blob without a root should be -32602: $BODY"
  call get_blob '{"path":"art/x","file":"x.png"}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && ok "calling get_blob anyway is invalid_params" || bad "get_blob without a root should be -32602: $BODY"
  mcp_stop

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=false
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | (index("put_blob") == null) and (index("get_blob") != null)' >/dev/null 2>&1; then
    ok "with data writes off, get_blob is listed and put_blob is not"
  else
    bad "RESTACT_MCP_ALLOW_DATA_WRITES=false should hide only put_blob: $(printf '%s' "$BODY" | jq -c '[.result.tools[].name]')"
  fi
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
}

run_overwrite_gate_round() {
  say "#1012 — get_blob overwrite needs RESTACT_MCP_ALLOW_DATA_WRITES; a replaced file is 0600"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || exit 1
  # seed the blob straight on the host: put_blob is not listed with data writes off
  printf '\x89PNG\r\n\x1a\n\x00\xff\xfe' >"$FILE_ROOT/seed.png"
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: image/png' --data-binary @"$FILE_ROOT/seed.png" "$BASE/v1/art/seed")" = "201" ] \
    && ok "seeded art/seed on the host" || bad "could not seed art/seed on the host"
  mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=false
  mcp_req tools/list '{}'
  if printf '%s' "$BODY" | jq -e '
      ([.result.tools[].name] | (index("get_blob") != null) and (index("put_blob") == null))
      and ((.result.tools[] | select(.name=="get_blob") | .inputSchema.properties) | has("inline") and (has("overwrite") | not))
    ' >/dev/null 2>&1; then
    ok "data writes off: get_blob is listed without an overwrite property; put_blob is not listed"
  else
    bad "data-writes-off listing wrong: $(printf '%s' "$BODY" | jq -c '[.result.tools[] | {name, props: (.inputSchema.properties // {} | keys)}] | map(select(.name|test("blob")))')"
  fi

  call get_blob '{"path":"art/seed","file":"new.png"}'
  if tool_ok && cmp -s "$FILE_ROOT/seed.png" "$FILE_ROOT/new.png"; then
    ok "data writes off: get_blob still downloads to a new file"
  else
    bad "get_blob to a new file failed with data writes off: $BODY"
  fi

  head -c 64 /dev/urandom >"$FILE_ROOT/keep.bin"
  chmod 755 "$FILE_ROOT/keep.bin"
  cp "$FILE_ROOT/keep.bin" "$FILE_ROOT/keep.orig"
  call get_blob '{"path":"art/seed","file":"keep.bin","overwrite":true}'
  if printf '%s' "$BODY" | jq -e '.error.code == -32602 and (.error.message | contains("RESTACT_MCP_ALLOW_DATA_WRITES"))' >/dev/null 2>&1; then
    ok "data writes off: overwrite:true is invalid_params naming RESTACT_MCP_ALLOW_DATA_WRITES"
  else
    bad "overwrite:true with data writes off must be -32602 naming the switch: $BODY"
  fi
  if cmp -s "$FILE_ROOT/keep.bin" "$FILE_ROOT/keep.orig" && [ "$(mode_of "$FILE_ROOT/keep.bin")" = "755" ]; then
    ok "the refused overwrite left the file byte-identical with its mode unchanged"
  else
    bad "the refused overwrite changed keep.bin (mode $(mode_of "$FILE_ROOT/keep.bin"))"
  fi
  call get_blob '{"path":"art/seed","file":"keep.bin","overwrite":false}'
  refused_call && cmp -s "$FILE_ROOT/keep.bin" "$FILE_ROOT/keep.orig" \
    && ok "overwrite:false onto an existing file is refused like omitted; file untouched" \
    || bad "overwrite:false onto an existing file must be refused: $BODY"
  call get_blob '{"path":"art/seed","file":"fresh.png","overwrite":false}'
  tool_ok && cmp -s "$FILE_ROOT/seed.png" "$FILE_ROOT/fresh.png" \
    && ok "overwrite:false to a new file behaves as omitted" || bad "overwrite:false to a new file failed: $BODY"
  call put_blob '{"path":"art/nope","file":"seed.png","content_type":"image/png"}'
  printf '%s' "$BODY" | jq -e '.error.code == -32602' >/dev/null 2>&1 && ok "put_blob is refused at call time" || bad "put_blob should be -32602: $BODY"
  mcp_stop

  # switch on: overwrite replaces the file, and the replacement is 0600 (the exec bit is not kept)
  mcp_start RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_FILE_ROOT="$FILE_ROOT" RESTACT_MCP_ALLOW_DATA_WRITES=true
  mcp_req tools/list '{}'
  printf '%s' "$BODY" | jq -e '(.result.tools[] | select(.name=="get_blob") | .inputSchema.properties) | has("overwrite")' >/dev/null 2>&1 \
    && ok "data writes on: get_blob offers overwrite" || bad "data writes on: overwrite missing from get_blob's schema"
  call get_blob '{"path":"art/seed","file":"keep.bin","overwrite":true}'
  if tool_ok && cmp -s "$FILE_ROOT/seed.png" "$FILE_ROOT/keep.bin"; then
    ok "data writes on: overwrite:true replaces the file"
  else
    bad "data writes on: overwrite:true did not replace the file: $BODY"
  fi
  [ "$(mode_of "$FILE_ROOT/keep.bin")" = "600" ] && ok "the replaced file is mode 0600" || bad "replaced file mode is $(mode_of "$FILE_ROOT/keep.bin"), want 600"
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
}

run_binary_read_round() {
  say "#1171 — get_object and resources/read return a binary body byte-exact (image block / blob contents)"
  FILE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/m9-blobs.XXXXXX")
  start_host "$HOSTENV" || exit 1
  make_png "$FILE_ROOT/pic.png" 3000
  [ "$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'content-type: image/png' --data-binary @"$FILE_ROOT/pic.png" "$BASE/v1/art/pic")" = "201" ] \
    && ok "seeded art/pic on the host" || bad "could not seed art/pic on the host"
  mcp_start RESTACT_MCP_HOST_URL="$BASE"

  call get_object '{"path":"art/pic"}'
  printf '%s' "$BODY" | jq -r '.result.content[0] | select(.type=="image") | .data' | base64 -d >"$FILE_ROOT/via-tool.png"
  if printf '%s' "$BODY" | jq -e '.result.isError != true and (.result.content | length) == 1 and .result.content[0].type == "image" and .result.content[0].mimeType == "image/png" and (.result._meta.etag | type) == "string"' >/dev/null 2>&1 \
    && cmp -s "$FILE_ROOT/via-tool.png" "$FILE_ROOT/pic.png"; then
    ok "get_object returns one image block whose bytes equal what was put"
  else
    bad "get_object did not return the exact PNG as an image block: $(printf '%s' "$BODY" | head -c 400)"
  fi

  mcp_req resources/read "$(jq -nc --arg u "$BASE/v1/art/pic" '{uri:$u}')"
  printf '%s' "$BODY" | jq -r '.result.contents[0].blob // empty' | base64 -d >"$FILE_ROOT/via-res.png"
  if printf '%s' "$BODY" | jq -e '(.result.contents | length) == 1 and (.result.contents[0] | has("blob")) and .result.contents[0].mimeType == "image/png"' >/dev/null 2>&1 \
    && cmp -s "$FILE_ROOT/via-res.png" "$FILE_ROOT/pic.png"; then
    ok "resources/read returns a blob contents entry whose bytes equal what was put"
  else
    bad "resources/read did not return the exact PNG as a blob: $(printf '%s' "$BODY" | head -c 400)"
  fi
  mcp_stop
  stop_host
  rm -rf "$FILE_ROOT"
}

run_roundtrip_round
run_cap_round
run_confinement_round
run_gating_round
run_overwrite_gate_round
run_binary_read_round

summary
