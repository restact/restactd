#!/usr/bin/env bash
# Boot smoke of a built restactd image: scripts/ci/image-boot-smoke.sh IMAGE
#
# Runs the image as its operators do and asserts what only a live container shows:
#   - boots, answers /healthz and the HEALTHCHECK reaches healthy;
#   - persistence: a PUT object survives the container being REMOVED, read back from a NEW container
#     on the same named volume (so /data is writable by the runtime uid and is where the data goes;
#     a restart would keep the writable layer and prove nothing);
#   - docs bootstrap: docs:renderHTML was deployed (RESTACT_EXAMPLES=1; an unreadable wasm
#     artifact skips it silently);
#   - the compile cache is live under /home/nonroot/.cache/restactd (HOME resolves, is writable);
#   - a JavaScript verb and a Python verb deploy and invoke in-process AND under
#     RESTACT_ISOLATION=process (the worker re-exec);
#   - `docker exec <c> restactd token mint` works, and its token is accepted by the server.
# Env: RESTACT_IMAGE_SMOKE_PORT (default 9311) is the loopback port. Exits 2 when it is held.
# Cleanup is name-scoped: it removes only the containers and volumes this run created.
set -u
[ $# -eq 1 ] && [ -n "$1" ] || { echo "usage: $0 IMAGE" >&2; exit 2; }
IMAGE="$1"
PORT="${RESTACT_IMAGE_SMOKE_PORT:-9311}"
command -v docker >/dev/null 2>&1 || { echo "docker not found" >&2; exit 2; }
command -v curl >/dev/null 2>&1 || { echo "curl not found" >&2; exit 2; }
docker image inspect "$IMAGE" >/dev/null 2>&1 || { echo "no such image: $IMAGE" >&2; exit 2; }

if command -v ss >/dev/null 2>&1; then
  [ -z "$(ss -H -ltn "sport = :$PORT" 2>/dev/null)" ] || { echo "port $PORT is held by another process" >&2; exit 2; }
else
  ! (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null || { echo "port $PORT is held by another process" >&2; exit 2; }
fi

TAG="restactd-smoke-$$"
SECRET="image-smoke-secret-$$-padding-to-32-bytes"
B="localhost:$PORT"
VOLS=()
CS=()
cleanup() {
  local c v
  for c in "${CS[@]:-}"; do [ -n "$c" ] && docker rm -f "$c" >/dev/null 2>&1; done
  for v in "${VOLS[@]:-}"; do [ -n "$v" ] && docker volume rm -f "$v" >/dev/null 2>&1; done
}
trap cleanup EXIT

fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

# start NAME VOLUME [extra docker run args...]
start() {
  local name="$1" vol="$2"; shift 2
  CS+=("$name")
  # A volume left by an earlier run would carry stale data and permissions: recreate it, unless a
  # container still uses it (then refuse).
  # A volume this run created itself (in VOLS) is reused as is: that is the persistence leg.
  if [[ " ${VOLS[*]:-} " == *" $vol "* ]]; then :
  elif docker volume inspect "$vol" >/dev/null 2>&1; then
    if [ -n "$(docker ps -aq --filter "volume=$vol")" ]; then echo "volume $vol is in use by a container" >&2; exit 2; fi
    docker volume rm "$vol" >/dev/null 2>&1 || { echo "cannot remove stale volume $vol" >&2; exit 2; }
  fi
  if [[ " ${VOLS[*]:-} " != *" $vol "* ]]; then docker volume create "$vol" >/dev/null; VOLS+=("$vol"); fi
  docker run -d --name "$name" -p "127.0.0.1:$PORT:8080" -v "$vol:/data" \
    -e RESTACT_JWT_SECRET="$SECRET" -e RESTACT_EXAMPLES=1 "$@" "$IMAGE" >/dev/null
}
# wait_healthy NAME: the HEALTHCHECK itself must report healthy, not only /healthz answer.
wait_healthy() {
  local name="$1" st
  for _ in $(seq 1 180); do
    st="$(docker inspect --format '{{.State.Health.Status}}' "$name" 2>/dev/null)"
    [ "$st" = healthy ] && return 0
    [ "$(docker inspect --format '{{.State.Running}}' "$name" 2>/dev/null)" = true ] || return 1
    sleep 1
  done
  return 1
}
logs() { docker logs "$1" 2>&1 | sed 's/\x1b\[[0-9;]*m//g'; }
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

# exercise LABEL NAME: tier verbs under the running container NAME (HS256 on).
exercise() {
  local label="$1" name="$2" tok
  tok="$(docker exec "$name" restactd token mint --sub smoke --ttl 1h 2>/dev/null)"
  case "$tok" in
    *.*.*) ok "[$label] docker exec restactd token mint prints a token" ;;
    *) bad "[$label] docker exec restactd token mint printed no token: '$tok'"; return ;;
  esac
  local H="Authorization: Bearer $tok" W='wall_ms=30000'
  local c body
  # With auth on, object binding is strict: the object a verb binds to must exist first.
  for o in smk$label-js smk$label-py; do
    c="$(code -H "$H" -X PUT -H 'Content-Type: application/json' --data '{}' "$B/v1/$o")"
    case "$c" in 200|201|204) ;; *) bad "[$label] creating object $o answered $c" ;; esac
  done
  c="$(code -H "$H" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "js:"+i; }' "$B/v1/modules?verb=smk$label-js:js&kind=function&lang=text/javascript&$W")"
  [ "$c" = 201 ] && ok "[$label] JS verb deploys (201)" || bad "[$label] JS verb deploy answered $c, want 201"
  body="$(curl -s -H "$H" "$B/v1/smk$label-js:js?input=hey")"
  case "$body" in *js:hey*) ok "[$label] JS verb invokes" ;; *) bad "[$label] JS invoke body: $(printf '%s' "$body" | head -c 200)" ;; esac
  c="$(code -H "$H" -X POST -H 'Content-Type: text/x-python' --data-binary 'def invoke(i): return "py:"+i' "$B/v1/modules?verb=smk$label-py:py&kind=function&lang=text/x-python&$W")"
  [ "$c" = 201 ] && ok "[$label] Python verb deploys (201)" || bad "[$label] Python verb deploy answered $c, want 201"
  body="$(curl -s -H "$H" "$B/v1/smk$label-py:py?input=hey")"
  case "$body" in *py:hey*) ok "[$label] Python verb invokes" ;; *) bad "[$label] Python invoke body: $(printf '%s' "$body" | head -c 200)" ;; esac
  # A forged token must not mint access (the secret is the server's own).
  c="$(code -H 'Authorization: Bearer not.a.token' -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){return i;}' "$B/v1/modules?verb=smk$label-js:forged&kind=function&lang=text/javascript&$W")"
  [ "$c" = 401 ] && ok "[$label] a forged bearer is refused (401)" || bad "[$label] forged bearer answered $c, want 401"
}

# ---- run 1: in-process executor, restart on the same volume ------------------------------------
V1="$TAG-data"; C1="$TAG-a"
start "$C1" "$V1"
if wait_healthy "$C1"; then ok "[in-process] HEALTHCHECK reaches healthy"; else bad "[in-process] container never became healthy"; logs "$C1" | tail -15; fi
[ "$(code "$B/healthz")" = 200 ] && ok "[in-process] /healthz answers 200" || bad "[in-process] /healthz did not answer 200"

L="$(logs "$C1")"
if printf '%s' "$L" | grep -q 'isolation: per-request worker process'; then bad "[in-process] the first run booted with the worker-process executor"; else ok "[in-process] the host booted with the in-process executor"; fi
if printf '%s' "$L" | grep -q 'compile cache: /home/nonroot/.cache/restactd'; then ok "[in-process] compile cache is live under /home/nonroot/.cache/restactd"
else bad "[in-process] no 'compile cache: /home/nonroot/.cache/restactd' line: $(printf '%s' "$L" | grep -i 'compile cache' | head -2 | tr '\n' '|')"; fi
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[in-process] the log has a 'compile cache disabled' warning" || ok "[in-process] no 'compile cache disabled' warning"
if printf '%s' "$L" | grep -q 'bootstrapped docs (docs:renderHTML)'; then ok "[in-process] docs:renderHTML was bootstrapped"
else bad "[in-process] no 'bootstrapped docs (docs:renderHTML)' line (unreadable render_html.wasm?)"; fi

exercise in-process "$C1"
L="$(logs "$C1")"
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[in-process] the log has a 'compile cache disabled' warning after invoke" || ok "[in-process] no 'compile cache disabled' warning after invoke"

TOK="$(docker exec "$C1" restactd token mint --sub smoke --ttl 1h 2>/dev/null)"
c="$(code -H "Authorization: Bearer $TOK" -X PUT -H 'Content-Type: application/json' --data '{"persisted":"yes-77"}' "$B/v1/smoke-persist/one")"
case "$c" in 200|201|204) ok "[persist] PUT object accepted ($c)" ;; *) bad "[persist] PUT object answered $c" ;; esac
# The writable layer dies with the container, so only data on the volume can come back.
docker rm -f "$C1" >/dev/null 2>&1
C1B="$TAG-a2"
start "$C1B" "$V1"
if wait_healthy "$C1B"; then ok "[persist] a NEW container on the same volume is healthy"; else bad "[persist] new container not healthy"; logs "$C1B" | tail -15; fi
body="$(curl -s "$B/v1/smoke-persist/one")"
case "$body" in *yes-77*) ok "[persist] object survived container removal on the same volume" ;; *) bad "[persist] object lost after the container was replaced: $(printf '%s' "$body" | head -c 200)" ;; esac
docker rm -f "$C1B" >/dev/null 2>&1

# ---- run 2: process-isolation executor on a fresh volume ---------------------------------------
V2="$TAG-iso"; C2="$TAG-b"
start "$C2" "$V2" -e RESTACT_ISOLATION=process
if wait_healthy "$C2"; then ok "[process] HEALTHCHECK reaches healthy"; else bad "[process] container never became healthy"; logs "$C2" | tail -15; fi
L="$(logs "$C2")"
# The intercept: this run really is the worker-process backend, and the first was not.
if printf '%s' "$L" | grep -q 'isolation: per-request worker process'; then ok "[process] the host booted with the worker-process executor"
else bad "[process] no 'isolation: per-request worker process' line, so this run did not exercise the worker backend"; fi
printf '%s' "$L" | grep -q 'compile cache: /home/nonroot/.cache/restactd' && ok "[process] compile cache is live under /home/nonroot/.cache/restactd" \
  || bad "[process] no 'compile cache: /home/nonroot/.cache/restactd' line"
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[process] the log has a 'compile cache disabled' warning" || ok "[process] no 'compile cache disabled' warning"
exercise process "$C2"
# A worker re-exec during invoke can warn about the cache only after boot: read the log again.
L="$(logs "$C2")"
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[process] the log has a 'compile cache disabled' warning after invoke" || ok "[process] no 'compile cache disabled' warning after invoke"

exit "$fail"
