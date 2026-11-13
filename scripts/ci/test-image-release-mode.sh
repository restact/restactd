#!/usr/bin/env bash
# Tests for the RELEASE MODE of the image scripts (restact#485 T8, the 2026-10-29 cut, section 4):
#
#   image-structure.sh --release IMAGE
#       the release image holds no /app, site, docs, spec or examples; /usr/local/share/restactd/runners
#       holds exactly js_runner.wasm, py_runner.wasm and SHA256SUMS; the binary and the runners are
#       root-owned and not writable by the runtime user; the OCI source, version and revision labels exist.
#   image-boot-smoke.sh --release slim|full --version V --commit C --js-sha H --py-sha H IMAGE
#       adds to the dev smoke: `restactd --version` carries version V, commit C (its first 12 hex, never
#       -dirty), features=none (slim) or openbao,otel,postgres (full) and the two runner hashes; the boot
#       log has the `layout: installed` line; the docs bootstrap line is NOT required; a slim image refuses
#       RESTACT_DATABASE_URL naming -full or restactd-full; a full image fails on the CONNECTION instead.
#       A failed check prints `FAIL - <what>` and exits 1; a usage error exits 2.
#
# Two halves, neither needs a restactd binary:
#   A. structure: tiny `FROM scratch` fixture images built with docker (needs a docker daemon), one good
#      and one per mutation, each a way a release image could go wrong.
#   B. boot smoke: scripts/ci/fixtures/fake-docker models the container (see its header); the smoke
#      runs against it with scenario knobs. Each failing scenario asserts the exit code AND which check
#      reported, so a harness error (exit 2) can never pass as a refusal.
# Env: RESTACT_RELMODE_PORT (default 9321) is the loopback port; RESTACT_RELMODE_TAG (default
# restactd-relmode-test:<pid>) prefixes the fixture image tags as <prefix>-<name>; they are removed on exit.
set -u
cd "$(dirname "$0")/../.." || exit 2
ROOT="$PWD"
PORT="${RESTACT_RELMODE_PORT:-9321}"
TAGP="${RESTACT_RELMODE_TAG:-restactd-relmode-test:$$}"
STRUCT=scripts/ci/image-structure.sh
SMOKE=scripts/ci/image-boot-smoke.sh
TMP="$(mktemp -d "${TMPDIR:-/tmp}/relmode.XXXXXX")"
IMGS=()
cleanup() {
  local i
  for i in "${IMGS[@]:-}"; do [ -n "$i" ] && docker rmi -f "$i" >/dev/null 2>&1; done
  rm -rf "$TMP"
}
trap cleanup EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

if command -v ss >/dev/null 2>&1 && [ -n "$(ss -H -ltn "sport = :$PORT" 2>/dev/null)" ]; then
  echo "port $PORT is held by another process" >&2; exit 2
fi
command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1 || { echo "a docker daemon is required (half A)" >&2; exit 2; }

# ======================================================================================================
# A. image-structure.sh --release against scratch fixtures
# ======================================================================================================
REV=0123456789abcdef0123456789abcdef01234567
# mk_img NAME MUTATION : builds $TAGP:NAME and records it for removal.
mk_img() {
  local name="$1" mut="$2" c="$TMP/ctx-$1" tag="$TAGP-$1"
  mkdir -p "$c/runners" "$c/data" "$c/app" "$c/site"
  printf 'fake-restactd\n' > "$c/restactd"; chmod 0755 "$c/restactd"
  printf 'js\n' > "$c/runners/js_runner.wasm"; printf 'py\n' > "$c/runners/py_runner.wasm"
  printf 'sums\n' > "$c/runners/SHA256SUMS"; chmod 0644 "$c/runners/"*
  printf 'ca\n' > "$c/ca.crt"; : > "$c/data/.keep"; printf 'x\n' > "$c/app/x.txt"; printf 'x\n' > "$c/site/index.html"
  local bin_chown="" run_chown="" extra="" lbl_src="org.opencontainers.image.source=https://github.com/stackumi/restactd" rev="$REV"
  case "$mut" in
    good) ;;
    has-app) extra='COPY app/ /app/' ;;
    site-dir) extra='COPY site/ /site/' ;;
    extra-runner) printf 'z\n' > "$c/runners/extra.wasm"; chmod 0644 "$c/runners/extra.wasm" ;;
    no-sums) rm "$c/runners/SHA256SUMS" ;;
    no-py) rm "$c/runners/py_runner.wasm" ;;
    runners-owned) run_chown='--chown=65532:65532' ;;
    bin-owned) bin_chown='--chown=65532:65532' ;;
    runner-writable) chmod 0666 "$c/runners/js_runner.wasm" ;;
    runners-dir-0644) run_chown='--chmod=0644' ;;   # COPY --chmod also sets the mode of the directories it creates
    no-source) lbl_src="x.test/none=1" ;;
    bad-revision) rev=main ;;
    *) echo "mk_img: unknown mutation $mut" >&2; return 2 ;;
  esac
  cat > "$c/Dockerfile" <<DOCKERFILE
FROM scratch
COPY $bin_chown restactd /usr/local/bin/restactd
COPY $run_chown runners/ /usr/local/share/restactd/runners/
COPY ca.crt /etc/ssl/certs/ca-certificates.crt
COPY --chown=65532:65532 data/ /data/
$extra
USER 65532:65532
LABEL $lbl_src org.opencontainers.image.version=0.1.0 org.opencontainers.image.revision=$rev org.opencontainers.image.description="restactd slim"
HEALTHCHECK CMD ["restactd","healthcheck"]
ENTRYPOINT ["restactd"]
DOCKERFILE
  IMGS+=("$tag")
  ( umask 022; ulimit -c 0; DOCKER_BUILDKIT=1 docker build -q -t "$tag" "$c" >/dev/null 2>"$TMP/build-$name.err" ) \
    || { bad "building fixture image $name" "$(head -3 "$TMP/build-$name.err")"; return 1; }
}
struct() { # struct IMAGE -> OUT RC
  OUT="$(bash "$STRUCT" --release "$1" 2>&1)"; RC=$?
}
struct_bad() { # struct_bad NAME REGEX DESC : exit 1 and a FAIL line matching REGEX
  if ! mk_img "$1" "$1"; then return; fi
  struct "$TAGP-$1"
  if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -iE "^FAIL.*($2)" >/dev/null; then ok "$3"
  else bad "$3" "rc=$RC (want 1 and a FAIL line matching /$2/): $(printf '%s' "$OUT" | grep -E '^FAIL|usage|no such' | head -3 | tr '\n' ';')"; fi
}

# The fixture itself is a valid image for the DEV mode (so a red release row is about release mode).
mk_img good good && {
  OUT="$(bash "$STRUCT" "$TAGP-good" 2>&1)"; RC=$?
  if [ "$RC" -eq 0 ]; then ok "the good fixture passes the dev-mode structure check (the fixture is sound)"; else bad "the good fixture fails dev mode" "$(printf '%s' "$OUT" | grep '^FAIL' | head -3 | tr '\n' ';')"; fi
}
struct "$TAGP-good"
if [ "$RC" -eq 0 ] && ! printf '%s' "$OUT" | grep -q '^FAIL'; then ok "release mode accepts the good release image"; else bad "release mode accepts the good release image" "rc=$RC $(printf '%s' "$OUT" | head -3 | tr '\n' ';')"; fi

struct_bad has-app        '/app|app'                  "release mode rejects an image that carries /app"
struct_bad site-dir       'site'                      "release mode rejects an image that carries a site tree"
struct_bad extra-runner   'extra|runners|exactly'     "release mode rejects an unexpected file in the runners directory"
struct_bad no-sums        'SHA256SUMS'                "release mode rejects a runners directory without SHA256SUMS"
struct_bad no-py          'py_runner|runners|exactly' "release mode rejects a runners directory without the Python runner"
# Security: a runtime-uid-writable binary or runner lets a compromised verb replace the TCB.
struct_bad runners-owned  'root|owner|writable'       "release mode rejects runners owned by the runtime user"
struct_bad bin-owned      'root|owner|writable'       "release mode rejects a restactd binary owned by the runtime user"
# The directories: not enterable (a 0644 directory hides the runners) and owned by the runtime user (it could swap the files).
struct_bad runners-dir-0644 'directory /usr/local/share/restactd/runners' "release mode rejects a runners directory the runtime user cannot enter (mode 0644)"
struct_bad runners-owned  'directory /usr/local/share/restactd/runners must be root-owned' "release mode rejects a runners DIRECTORY owned by the runtime user (named as the directory, not only its files)"
struct_bad runner-writable 'writable|mode|permission' "release mode rejects a world-writable runner"
struct_bad no-source      'source'                    "release mode rejects an image with no source label"
struct_bad bad-revision   'revision'                  "release mode rejects a revision label that is not a commit hash"
# Usage: no image.
OUT="$(bash "$STRUCT" --release 2>&1)"; RC=$?
if [ "$RC" -eq 2 ] && printf '%s' "$OUT" | grep -qi 'usage'; then ok "--release without an image is a usage error (exit 2)"; else bad "--release without an image" "rc=$RC out=[$(printf '%s' "$OUT" | head -2 | tr '\n' ';')]"; fi

# ======================================================================================================
# B. image-boot-smoke.sh --release against the fake docker
# ======================================================================================================
FAKEBIN="$TMP/fakebin"; mkdir -p "$FAKEBIN"
printf '#!/usr/bin/env bash\nexec "%s/scripts/ci/fixtures/fake-docker/docker" "$@"\n' "$ROOT" > "$FAKEBIN/docker"; chmod +x "$FAKEBIN/docker"

VER=0.1.0
COMMIT=3f2a9c1d0b7e5a4c6d8e9f0a1b2c3d4e5f607182
JS=6c1e0f4a9b3d2c58e7a1f0b94d6c3e2a5b8f7d1c0e9a4b3c2d5f6e7a8b9c0d1e
PY=a90b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b
OTHER=0000000000000000000000000000000000000000000000000000000000000000
vline() { # vline VERSION COMMIT12 FEATURES JS PY
  printf 'restactd %s commit=%s target=x86_64-unknown-linux-gnu profile=release features=%s js-runner=%s py-runner=%s' "$1" "$2" "$3" "$4" "$5"
}
C12="${COMMIT:0:12}"
SLIM_V="$(vline $VER "$C12" none "$JS" "$PY")"
FULL_V="$(vline $VER "$C12" openbao,otel,postgres "$JS" "$PY")"

n=0
# smoke FLAVOUR VERSIONLINE FAKE_VAR=val... -> OUT RC. The image name is a placeholder: the fake accepts it.
smoke() {
  local flavour="$1" line="$2"; shift 2
  n=$((n + 1))
  local st="$TMP/state-$n"; mkdir -p "$st"
  OUT="$(env PATH="$FAKEBIN:$PATH" FAKE_DOCKER_STATE="$st" RESTACT_IMAGE_SMOKE_PORT="$PORT" FAKE_VERSION_LINE="$line" "$@" \
    bash "$SMOKE" --release "$flavour" --version "$VER" --commit "$COMMIT" --js-sha "$JS" --py-sha "$PY" restactd:fake 2>&1)"; RC=$?
  # The fake kills its server on `docker rm`; reap anything it leaked on this scenario's port.
  local pids
  pids="$(ss -H -ltnp "sport = :$PORT" 2>/dev/null | sed -n 's/.*pid=\([0-9]*\).*/\1/p' | sort -u)"
  # shellcheck disable=SC2086
  [ -n "$pids" ] && kill $pids 2>/dev/null
  return 0
}
smoke_ok() { # smoke_ok DESC FLAVOUR LINE VARS...
  local desc="$1"; shift
  smoke "$@"
  if [ "$RC" -eq 0 ] && ! printf '%s' "$OUT" | grep -q '^FAIL'; then ok "$desc"
  else bad "$desc" "rc=$RC $(printf '%s' "$OUT" | grep -E '^FAIL|usage|no such|fake docker' | head -4 | tr '\n' ';')"; fi
}
smoke_bad() { # smoke_bad DESC REGEX FLAVOUR LINE VARS... : exit 1, and the FAIL line names the failed check
  local desc="$1" re="$2"; shift 2
  smoke "$@"
  if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -iE "^FAIL.*($re)" >/dev/null; then ok "$desc"
  else bad "$desc" "rc=$RC (want 1 and a FAIL line matching /$re/): $(printf '%s' "$OUT" | grep -E '^FAIL|usage|no such|fake docker' | head -4 | tr '\n' ';')"; fi
}
REL_SLIM=(FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=refuse)
REL_FULL=(FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=connect-fail)

# -- the dev mode is unchanged (and proves the fake is faithful enough for the dev smoke) -------------
n=$((n + 1)); mkdir -p "$TMP/state-$n"
OUT="$(env PATH="$FAKEBIN:$PATH" FAKE_DOCKER_STATE="$TMP/state-$n" RESTACT_IMAGE_SMOKE_PORT="$PORT" FAKE_LAYOUT=checkout FAKE_DOCS=1 bash "$SMOKE" restactd:fake 2>&1)"; RC=$?
if [ "$RC" -eq 0 ]; then ok "dev mode (no --release) still passes against the fake container"; else bad "dev mode against the fake" "rc=$RC $(printf '%s' "$OUT" | grep -E '^FAIL|fake docker' | head -3 | tr '\n' ';')"; fi
n=$((n + 1)); mkdir -p "$TMP/state-$n"
OUT="$(env PATH="$FAKEBIN:$PATH" FAKE_DOCKER_STATE="$TMP/state-$n" RESTACT_IMAGE_SMOKE_PORT="$PORT" FAKE_DOCS=0 bash "$SMOKE" restactd:fake 2>&1)"; RC=$?
if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -qi '^FAIL.*docs'; then ok "dev mode still requires the docs bootstrap line"; else bad "dev mode without the docs line" "rc=$RC"; fi

# -- release mode: the good images --------------------------------------------------------------------
smoke_ok "a good slim image passes (installed layout, no docs line, refuses the database url)" slim "$SLIM_V" "${REL_SLIM[@]}"
smoke_ok "a good full image passes (installed layout, fails on the database connection)" full "$FULL_V" "${REL_FULL[@]}"

# -- the fake refuses what the real binary refuses: an unauthenticated 0.0.0.0 bind comes before the gate, so a
# gate cell that omitted the secret would fail with this line and never see the gate's.
n=$((n + 1)); mkdir -p "$TMP/state-$n"
OUT="$(env PATH="$FAKEBIN:$PATH" FAKE_DOCKER_STATE="$TMP/state-$n" docker run --rm -e RESTACT_VERB_HTTP_HANDLERS=on restactd:fake 2>&1)"; RC=$? # image-pin: local
if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -q 'no authentication is configured' && ! printf '%s' "$OUT" | grep -q 'not finished in this release'; then ok "an unfinished switch without a secret meets the unauthenticated-bind refusal, not the gate"
else bad "the fake's unauthenticated-bind refusal" "rc=$RC out=[$OUT]"; fi

# -- release mode: --version tokens -------------------------------------------------------------------
smoke_bad "a wrong version token is reported"           'version' slim "$(vline 0.1.1 "$C12" none "$JS" "$PY")" "${REL_SLIM[@]}"
smoke_bad "a wrong commit token is reported"            'commit'  slim "$(vline $VER aaaaaaaaaaaa none "$JS" "$PY")" "${REL_SLIM[@]}"
smoke_bad "a -dirty commit token is reported"           'commit|dirty' slim "$(vline $VER "$C12-dirty" none "$JS" "$PY")" "${REL_SLIM[@]}"
smoke_bad "a wrong js-runner hash is reported"          'js-runner|js runner' slim "$(vline $VER "$C12" none "$OTHER" "$PY")" "${REL_SLIM[@]}"
smoke_bad "a wrong py-runner hash is reported"          'py-runner|py runner' slim "$(vline $VER "$C12" none "$JS" "$OTHER")" "${REL_SLIM[@]}"
smoke_bad "a missing py-runner token is reported"       'py-runner|py runner' slim "restactd $VER commit=$C12 target=x86_64-unknown-linux-gnu profile=release features=none js-runner=$JS" "${REL_SLIM[@]}"
smoke_bad "a slim image that reports postgres features is reported" 'features' slim "$FULL_V" "${REL_SLIM[@]}"
smoke_bad "a full image that reports no features is reported"       'features' full "$SLIM_V" "${REL_FULL[@]}"

# -- release mode: layout and tiers -------------------------------------------------------------------
smoke_bad "a checkout-layout boot is reported (the image must run in installed mode)" 'layout' slim "$SLIM_V" FAKE_LAYOUT=checkout FAKE_DOCS=0 FAKE_DB=refuse
smoke_bad "a missing JavaScript tier is reported" 'java|js' slim "$SLIM_V" "${REL_SLIM[@]}" FAKE_TIERS=py
smoke_bad "a missing Python tier is reported"     'python|py' slim "$SLIM_V" "${REL_SLIM[@]}" FAKE_TIERS=js

# -- release mode: the database url, the slim/full asymmetry -------------------------------------------
smoke_bad "a slim image that boots with RESTACT_DATABASE_URL set is reported"  'database|postgres|refus' slim "$SLIM_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=ignore
smoke_bad "a slim image that tries to connect (postgres compiled in) is reported" 'database|postgres|refus' slim "$SLIM_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=connect-fail
smoke_bad "a slim refusal that does not point at -full is reported" 'full' slim "$SLIM_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=refuse-nohint
smoke_bad "a full image that refuses the database url (postgres not compiled in) is reported" 'database|postgres' full "$FULL_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=refuse
smoke_bad "a full image whose log merely mentions a connection is not a database failure" 'database|connect' full "$FULL_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=noise
# The smoke's gate leg runs only for a token whose readiness constant is false (ADR-0161 D2); with every token finished
# it has nothing to refuse, so an image that ignores the gate passes.
if grep -Eq 'const[[:space:]]+(VERB_HTTP_HANDLER|WEBHOOK_VERIFICATION)_READY[[:space:]]*:[[:space:]]*bool[[:space:]]*=[[:space:]]*false' "$ROOT/host/src/http_verb/mod.rs"; then
smoke_bad "an image that boots with an unfinished switch on is reported (the release gate)" 'gate|finished' slim "$SLIM_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=refuse FAKE_GATE=ignore
else
smoke_ok "no gate leg runs once every token is finished" slim "$SLIM_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=refuse FAKE_GATE=ignore
fi
smoke_bad "a full image that ignores the database url is reported" 'database|postgres|connect' full "$FULL_V" FAKE_LAYOUT=installed FAKE_DOCS=0 FAKE_DB=ignore

# -- usage ----------------------------------------------------------------------------------------------
usage_bad() { # usage_bad DESC ARGS... : exit 2 and a message that is about the release flags, not "no such image"
  local desc="$1"; shift
  n=$((n + 1)); mkdir -p "$TMP/state-$n"
  OUT="$(env PATH="$FAKEBIN:$PATH" FAKE_DOCKER_STATE="$TMP/state-$n" bash "$SMOKE" "$@" 2>&1)"; RC=$?
  if [ "$RC" -eq 2 ] && printf '%s' "$OUT" | grep -qiE 'usage.*--release' && ! printf '%s' "$OUT" | grep -q 'no such image'; then ok "$desc"
  else bad "$desc" "rc=$RC out=[$(printf '%s' "$OUT" | head -2 | tr '\n' ';')]"; fi
}
usage_bad "--release without a flavour is a usage error"            --release
usage_bad "an unknown flavour is a usage error"                     --release both --version "$VER" --commit "$COMMIT" --js-sha "$JS" --py-sha "$PY" restactd:fake
usage_bad "--release without --version is a usage error"            --release slim --commit "$COMMIT" --js-sha "$JS" --py-sha "$PY" restactd:fake
usage_bad "--release without --js-sha is a usage error"             --release slim --version "$VER" --commit "$COMMIT" --py-sha "$PY" restactd:fake
usage_bad "a malformed --js-sha is a usage error"                   --release slim --version "$VER" --commit "$COMMIT" --js-sha zz --py-sha "$PY" restactd:fake
usage_bad "a malformed --commit is a usage error"                   --release slim --version "$VER" --commit main --js-sha "$JS" --py-sha "$PY" restactd:fake

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
