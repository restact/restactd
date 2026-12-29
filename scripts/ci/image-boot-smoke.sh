#!/usr/bin/env bash
# Boot smoke of a built restactd image: scripts/ci/image-boot-smoke.sh IMAGE
#
# Runs the image as its operators do and asserts what only a live container shows:
#   - boots, answers /healthz and the HEALTHCHECK reaches healthy;
#   - persistence: a PUT object survives the container being REMOVED, read back from a NEW container
#     on the same named volume (so /data is writable by the runtime uid and is where the data goes;
#     a restart would keep the writable layer and prove nothing);
#   - seeding: the examples directory deployed docs:renderHTML and every seed line reports no failure (RESTACT_SEED_DIRS names the
#     bundles under /app; only a missing artifact is skipped, an unreadable one refuses boot);
#   - the compile cache is live under /home/nonroot/.cache/restactd (HOME resolves, is writable);
#   - a JavaScript verb and a Python verb deploy and invoke in-process AND under
#     RESTACT_ISOLATION=process (the worker re-exec), whose boot line shows the workers confined;
#   - `docker exec <c> restactd token mint` works, and its token is accepted by the server;
#   - the published run line (README "Run with Docker"): RESTACT_ALLOW_UNAUTHENTICATED_BIND=1, a named volume, a loopback
#     publish and no JWT secret boots healthy, and a JavaScript function deploys and is called with plain curl.
#
# Release mode (the release image of release/image.Dockerfile, restact#485):
#   image-boot-smoke.sh --release slim|full --version V --commit C --js-sha H --py-sha H IMAGE
# Seeding (RESTACT_SEED_DIRS) is not used; instead it asserts the boot line
# `layout: installed`, the `restactd --version` tokens (version V, commit a clean prefix (7 to 12 hex) of C and
# never -dirty, features=none for slim or openbao,otel,postgres for full, js-runner=H, py-runner=H), and
# the database url: a slim image refuses RESTACT_DATABASE_URL naming the -full image, a full image gets as
# far as connecting and fails on the unreachable database.
# Env: RESTACT_IMAGE_SMOKE_PORT (default 9311) is the loopback port. Exits 2 when it is held.
# Cleanup is name-scoped: it removes only the containers and volumes this run created.
set -u
RELEASE=""
USAGE="usage: $0 IMAGE | $0 --release slim|full --version V --commit C --js-sha H --py-sha H IMAGE"
if [ "${1:-}" = --release ]; then
  RELEASE="${2:-}"; shift; [ $# -gt 0 ] && shift
  case "$RELEASE" in slim|full) ;; *) echo "$USAGE" >&2; exit 2 ;; esac
  WANT_VER="" WANT_COMMIT="" WANT_JS="" WANT_PY=""
  while [ $# -gt 1 ]; do
    case "$1" in
      --version) WANT_VER="$2" ;; --commit) WANT_COMMIT="$2" ;; --js-sha) WANT_JS="$2" ;; --py-sha) WANT_PY="$2" ;;
      *) echo "$USAGE" >&2; exit 2 ;;
    esac
    shift 2
  done
  [ -n "$WANT_VER" ] && [[ "$WANT_COMMIT" =~ ^[0-9a-f]{40}$ ]] && [[ "$WANT_JS" =~ ^[0-9a-f]{64}$ ]] && [[ "$WANT_PY" =~ ^[0-9a-f]{64}$ ]] \
    || { echo "$USAGE" >&2; exit 2; }
fi
[ $# -eq 1 ] && [ -n "$1" ] || { echo "$USAGE" >&2; exit 2; }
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

EX=(-e RESTACT_SEED_DIRS=/app/examples:/app/docs)
[ -z "$RELEASE" ] || EX=()   # the release image carries no example content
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
  local -a envs=(-e RESTACT_JWT_SECRET="$SECRET" ${EX[@]+"${EX[@]}"})
  # The published line carries no secret and no example content, only the flag that lets it bind.
  [ -z "${PUBLISHED:-}" ] || envs=(-e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1)
  docker run -d --name "$name" -p "127.0.0.1:$PORT:8080" -v "$vol:/data" \
    "${envs[@]}" "$@" "$IMAGE" >/dev/null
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
    c="$(code -H "$H" -X PUT -H 'Content-Type: application/json' --data '{}' "$B/act/$o")"
    case "$c" in 200|201|204) ;; *) bad "[$label] creating object $o answered $c" ;; esac
  done
  c="$(code -H "$H" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "js:"+i; }' "$B/act/modules?verb=smk$label-js:js&kind=function&lang=text/javascript&$W")"
  [ "$c" = 201 ] && ok "[$label] JS verb deploys (201)" || bad "[$label] JS verb deploy answered $c, want 201"
  body="$(curl -s -H "$H" "$B/act/smk$label-js:js?input=hey")"
  case "$body" in *js:hey*) ok "[$label] JS verb invokes" ;; *) bad "[$label] JS invoke body: $(printf '%s' "$body" | head -c 200)" ;; esac
  c="$(code -H "$H" -X POST -H 'Content-Type: text/x-python' --data-binary 'def invoke(i): return "py:"+i' "$B/act/modules?verb=smk$label-py:py&kind=function&lang=text/x-python&$W")"
  [ "$c" = 201 ] && ok "[$label] Python verb deploys (201)" || bad "[$label] Python verb deploy answered $c, want 201"
  body="$(curl -s -H "$H" "$B/act/smk$label-py:py?input=hey")"
  case "$body" in *py:hey*) ok "[$label] Python verb invokes" ;; *) bad "[$label] Python invoke body: $(printf '%s' "$body" | head -c 200)" ;; esac
  # A forged token must not mint access (the secret is the server's own).
  c="$(code -H 'Authorization: Bearer not.a.token' -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){return i;}' "$B/act/modules?verb=smk$label-js:forged&kind=function&lang=text/javascript&$W")"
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
if [ -n "$RELEASE" ]; then
  if printf '%s' "$L" | grep -q 'layout: installed'; then ok "[in-process] the boot line says layout: installed"
  else bad "[in-process] no 'layout: installed' boot line (the runners were not found by the installed layout): $(printf '%s' "$L" | grep -i 'layout' | head -2 | tr '\n' '|')"; fi
else
  if printf '%s' "$L" | grep '^seed: /app/examples: ' | grep -q 'docs:renderHTML'; then ok "[in-process] docs:renderHTML was seeded"
  else bad "[in-process] the examples seed line does not name docs:renderHTML (render_html.wasm missing?): $(printf '%s' "$L" | grep '^seed: ' | head -3 | tr '\n' '|')"; fi
  if [ "$(printf '%s' "$L" | grep -c '^seed: ')" = 2 ] && ! printf '%s' "$L" | grep '^seed: ' | grep -qv 'failed 0$'; then ok "[in-process] every seed line reports failed 0"
  else bad "[in-process] a seed line is missing or reports a failure: $(printf '%s' "$L" | grep '^seed: ' | tr '\n' '|')"; fi
  for d in /app/docs /app/examples; do
    if printf '%s' "$L" | grep "^seed: $d: " | grep -q 'skipped 0;'; then ok "[in-process] the $d seed line skipped nothing"
    else bad "[in-process] the $d seed line is missing or skipped an entry: $(printf '%s' "$L" | grep "^seed: $d: " | head -1)"; fi
  done
fi

exercise in-process "$C1"
L="$(logs "$C1")"
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[in-process] the log has a 'compile cache disabled' warning after invoke" || ok "[in-process] no 'compile cache disabled' warning after invoke"

TOK="$(docker exec "$C1" restactd token mint --sub smoke --ttl 1h 2>/dev/null)"
c="$(code -H "Authorization: Bearer $TOK" -X PUT -H 'Content-Type: application/json' --data '{"persisted":"yes-77"}' "$B/act/smoke-persist/one")"
case "$c" in 200|201|204) ok "[persist] PUT object accepted ($c)" ;; *) bad "[persist] PUT object answered $c" ;; esac
# The writable layer dies with the container, so only data on the volume can come back.
docker rm -f "$C1" >/dev/null 2>&1
C1B="$TAG-a2"
start "$C1B" "$V1"
if wait_healthy "$C1B"; then ok "[persist] a NEW container on the same volume is healthy"; else bad "[persist] new container not healthy"; logs "$C1B" | tail -15; fi
body="$(curl -s -H "Authorization: Bearer $TOK" "$B/act/smoke-persist/one")"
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
# A healthy boot alone does not show the workers are confined: the default must log the enforced plan, not a downgrade.
if printf '%s' "$L" | grep -Eq 'worker confinement: landlock abi [0-9]+.*seccomp socket filter.*\(RESTACT_WORKER_CONFINEMENT=required\)'; then
  ok "[process] the boot line says the workers are confined (Landlock and the socket filter, required)"
else bad "[process] no enforced 'worker confinement: landlock abi ...' boot line: $(printf '%s' "$L" | grep -i 'worker confinement' | head -2 | tr '\n' '|')"; fi
printf '%s' "$L" | grep -q 'warning: worker confinement' && bad "[process] the log has a worker confinement warning: $(printf '%s' "$L" | grep 'warning: worker confinement' | head -1)" \
  || ok "[process] no worker confinement warning"
printf '%s' "$L" | grep -q 'compile cache: /home/nonroot/.cache/restactd' && ok "[process] compile cache is live under /home/nonroot/.cache/restactd" \
  || bad "[process] no 'compile cache: /home/nonroot/.cache/restactd' line"
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[process] the log has a 'compile cache disabled' warning" || ok "[process] no 'compile cache disabled' warning"
exercise process "$C2"
# A worker re-exec during invoke can warn about the cache only after boot: read the log again.
L="$(logs "$C2")"
printf '%s' "$L" | grep -q 'compile cache disabled' && bad "[process] the log has a 'compile cache disabled' warning after invoke" || ok "[process] no 'compile cache disabled' warning after invoke"

# ---- run 3: the published run line, no secret ---------------------------------------------------
docker rm -f "$C2" >/dev/null 2>&1
CP="$TAG-pub"
PUBLISHED=1 start "$CP" "$TAG-pubv"
if wait_healthy "$CP"; then ok "[published] the README run line (no JWT secret) reaches healthy"
else bad "[published] the README run line never became healthy"; logs "$CP" | tail -15; fi
c="$(code -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "js:"+i; }' "$B/act/modules?verb=greeter:hello&kind=function&lang=text/javascript")"
[ "$c" = 201 ] && ok "[published] an anonymous JavaScript deploy answers 201" || bad "[published] an anonymous deploy answered $c, want 201"
body="$(curl -s "$B/act/greeter:hello?input=Ada")"
case "$body" in *js:Ada*) ok "[published] the deployed function is called with plain curl" ;; *) bad "[published] the call returned: $(printf '%s' "$body" | head -c 200)" ;; esac
docker rm -f "$CP" >/dev/null 2>&1

# ---- release mode: the version line, and the database url on the slim/full asymmetry ---------------
if [ -n "$RELEASE" ]; then
  VL="$(docker run --rm "$IMAGE" --version 2>&1)"
  want_features=none; [ "$RELEASE" = full ] && want_features=openbao,otel,postgres
  case " $VL " in *" restactd $WANT_VER "*) ok "[version] version token is $WANT_VER" ;; *) bad "[version] version token is not $WANT_VER: $VL" ;; esac
  # The token is the build's short commit (7 hex from release-local and the tarball smoke, at most 12), never -dirty:
  # it must be a prefix of the commit given.
  gc="$(printf '%s\n' "$VL" | tr ' ' '\n' | sed -n 's/^commit=//p' | head -1)"
  if [[ "$gc" =~ ^[0-9a-f]{7,12}$ ]] && [ "${WANT_COMMIT:0:${#gc}}" = "$gc" ]; then ok "[version] commit token $gc is a prefix of $WANT_COMMIT"
  else bad "[version] commit token '$gc' is not a clean prefix of $WANT_COMMIT (never -dirty): $VL"; fi
  case " $VL " in *" features=$want_features "*) ok "[version] features=$want_features" ;; *) bad "[version] features token is not $want_features: $VL" ;; esac
  case " $VL " in *" js-runner=$WANT_JS "*|*" js-runner=$WANT_JS") ok "[version] js-runner token equals the runners job's hash" ;; *) bad "[version] js-runner token is not $WANT_JS: $VL" ;; esac
  case " $VL " in *" py-runner=$WANT_PY "*|*" py-runner=$WANT_PY") ok "[version] py-runner token equals the runners job's hash" ;; *) bad "[version] py-runner token is not $WANT_PY: $VL" ;; esac

  docker rm -f "$C2" >/dev/null 2>&1   # free the port for the database legs
  CD="$TAG-db"
  # One connect attempt and a short acquire timeout, so the full image fails in seconds, not after the retry schedule.
  start "$CD" "$TAG-dbv" -e "RESTACT_DATABASE_URL=postgres://restact:smoke@127.0.0.1:1/restact" \
    -e RESTACT_PG_CONNECT_ATTEMPTS=1 -e RESTACT_PG_ACQUIRE_TIMEOUT_MS=2000
  for _ in $(seq 1 30); do
    [ "$(docker inspect --format '{{.State.Running}}' "$CD" 2>/dev/null)" = true ] || break
    sleep 1
  done
  DL="$(logs "$CD")"
  if [ "$(docker inspect --format '{{.State.Running}}' "$CD" 2>/dev/null)" = true ]; then
    bad "[database] the $RELEASE image kept running with an unreachable RESTACT_DATABASE_URL (the database url was ignored)"
  elif [ "$RELEASE" = slim ]; then
    if ! printf '%s' "$DL" | grep -q 'without the `postgres` feature'; then
      bad "[database] the slim image did not refuse RESTACT_DATABASE_URL as built without postgres: $(printf '%s' "$DL" | tail -2 | tr '\n' '|')"
    elif printf '%s' "$DL" | grep -qE -- '-full|restactd-full'; then ok "[database] the slim image refuses RESTACT_DATABASE_URL and names the -full image"
    else bad "[database] the slim refusal does not name the -full image"; fi
  else
    if printf '%s' "$DL" | grep -q 'without the `postgres` feature'; then bad "[database] the full image refused RESTACT_DATABASE_URL as built without postgres"
    elif printf '%s' "$DL" | grep -qF 'fatal: cannot connect to RESTACT_DATABASE_URL'; then ok "[database] the full image fails on the connection to the unreachable database"
    else bad "[database] the full image exited without a connection error: $(printf '%s' "$DL" | tail -2 | tr '\n' '|')"; fi
  fi
fi

exit "$fail"
