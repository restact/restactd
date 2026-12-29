#!/usr/bin/env bash
# Offline self-test for scripts/ci/check-image-pins-resolve.sh and `check-image-pins.sh --list`.
#
# Contract of the scripts under test:
#   check-image-pins.sh --list [ROOT]
#     Prints every unique digest-pinned ref the pins check sees under ROOT, one per line, as
#         <name:tag@sha256:digest> <file:line>
#     (single space), the file:line being the first place the ref occurs. Exit 0; 1 when a file cannot be parsed,
#     naming it on stderr, with the refs of the rest still printed.
#   check-image-pins-resolve.sh [ROOT]
#     Asks each listed ref's registry whether its digest is still served and prints one line per ref:
#         OK <ref>
#         MISSING <ref> <file:line> (<http status>)
#         SKIPPED <ref> <reason>          (a network or auth failure, or no answer)
#     Exit 0 only when every line is OK; 1 on any MISSING or SKIPPED; 2 on a usage error (an unknown option).
#   Offline mode: RESTACT_IMAGE_RESOLVE_FIXTURES=<dir> replaces the network with <dir>/status.map, one
#     `<registry-host>/<repo>@sha256:<digest> <status>` line per manifest the script would ask for
#     (blank lines and `#` comments allowed). The key is the registry the ref maps to and its repository
#     path, no tag: docker.io is registry-1.docker.io and a bare repository gains `library/`; quay.io, ghcr.io,
#     mcr.microsoft.com and gcr.io map to themselves. <status> is an HTTP status or `error`. 200 serves; 404 and
#     410 are MISSING (the registry says the manifest is not there); every other status (401, 403, 408, 429,
#     5xx, ...) and `error` say nothing about the digest and are SKIPPED with the status in the reason. A ref whose
#     key is absent is SKIPPED. In this mode no curl, wget or network call may run.
#   Two extensions of <status>, both for the retry and the token realm:
#     `503,200`  a comma list: the n-th request for that key gets the n-th status, the last one repeats. The check
#                retries a SKIPPED answer once, so `503,200` is OK and `503,503` stays SKIPPED.
#     `bearer:<realm-url>`  the manifest answers 401 with a bearer challenge naming that realm. A realm that is not
#                https must be SKIPPED (reason naming the realm) before any fetch; an https realm is not fetchable here.
#   RESTACT_IMAGE_RESOLVE_RETRY_DELAY=<seconds> sets the pause before the retry (default 5); the test sets 0.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
resolve="$here/check-image-pins-resolve.sh"
pins="$here/check-image-pins.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-image-pins-resolve.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$resolve" ] || { echo "FAIL - $resolve is missing or not executable"; exit 1; }

# Network tripwires: any of these on PATH records the call and fails.
mkdir -p "$tmp/bin"
for c in curl wget; do
  printf '#!/bin/sh\necho "$0 $*" >> "%s/netcall"\nexit 7\n' "$tmp" > "$tmp/bin/$c"; chmod +x "$tmp/bin/$c"
done

d() { printf 'sha256:%s' "$(printf "$1%.0s" $(seq 64))"; }
DA="$(d a)"; DB="$(d b)"; DC="$(d c)"; DD="$(d d)"
n=0
mk() { n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts" "$D.fx"; : > "$D.fx/status.map"; }
fxline() { printf '%s %s\n' "$1" "$2" >> "$D.fx/status.map"; }
# An unreachable proxy makes any real urllib call fail loudly, since the curl/wget tripwires cannot see python.
run() { OUT="$(PATH="$tmp/bin:$PATH" HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 RESTACT_IMAGE_RESOLVE_RETRY_DELAY=0 RESTACT_IMAGE_RESOLVE_FIXTURES="$D.fx" "$resolve" "$@" 2>"$tmp/err")"; RC=$?; }
has() { printf '%s\n' "$OUT" | grep -qxF -- "$1"; }

# All OK.
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\nFROM quay.io/skopeo/stable:v1.25.1-immutable@%s AS s\n' "$DA" "$DB" > "$D/Dockerfile"
fxline "registry-1.docker.io/library/rust@$DA" 200
fxline "quay.io/skopeo/stable@$DB" 200
run "$D"
[ "$RC" -eq 0 ] && ok "all served: exit 0" || bad "all served: wanted exit 0, got $RC: $OUT"
has "OK rust:1.99.1-bookworm@$DA" && has "OK quay.io/skopeo/stable:v1.25.1-immutable@$DB" && ok "all served: one OK line per ref" || bad "all served: OK lines missing: $OUT"
[ ! -e "$tmp/netcall" ] && ok "offline mode ran no curl or wget" || bad "offline mode called the network: $(cat "$tmp/netcall")"

# One MISSING names the ref, its file:line and the status; the rest still report.
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\nFROM quay.io/skopeo/stable:v1.22.3@%s AS s\n' "$DA" "$DB" > "$D/Dockerfile"
fxline "registry-1.docker.io/library/rust@$DA" 200
fxline "quay.io/skopeo/stable@$DB" 404
run "$D"
[ "$RC" -eq 1 ] && ok "one digest gone: exit 1" || bad "one digest gone: wanted exit 1, got $RC: $OUT"
has "MISSING quay.io/skopeo/stable:v1.22.3@$DB Dockerfile:2 (404)" && ok "one digest gone: MISSING names ref, file:line and status" || bad "one digest gone: MISSING line wrong: $OUT"
has "OK rust:1.99.1-bookworm@$DA" && ok "one digest gone: the served ref is still reported OK" || bad "one digest gone: OK line lost: $OUT"

# Only 404 and 410 are MISSING. A refusal, a rate limit or a server error says nothing about the digest: SKIPPED
# with the status, so the nightly never tells a person to repin an image whose registry merely refused the runner.
for st in 404 410; do
  mk
  printf 'FROM quay.io/x/y:1@%s AS c\n' "$DB" > "$D/Dockerfile"; fxline "quay.io/x/y@$DB" "$st"
  run "$D"
  [ "$RC" -eq 1 ] && has "MISSING quay.io/x/y:1@$DB Dockerfile:1 ($st)" && ok "status $st: MISSING with file:line, exit 1" || bad "status $st: rc=$RC out: $OUT"
done
for st in 401 403 408 429 500 503; do
  mk
  printf 'FROM quay.io/x/y:1@%s AS c\n' "$DB" > "$D/Dockerfile"; fxline "quay.io/x/y@$DB" "$st"
  run "$D"
  if [ "$RC" -eq 1 ] && has "SKIPPED quay.io/x/y:1@$DB HTTP $st" && ! printf '%s\n' "$OUT" | grep -q '^MISSING'; then
    ok "status $st: SKIPPED naming the status, never MISSING, exit 1"
  else bad "status $st: rc=$RC out: $OUT"; fi
done

# One retry for anything but 200, 404 and 410: a transient answer then 200 is OK, two in a row stay SKIPPED.
mk
printf 'FROM quay.io/x/y:1@%s AS c\n' "$DB" > "$D/Dockerfile"; fxline "quay.io/x/y@$DB" "503,200"
run "$D"
[ "$RC" -eq 0 ] && has "OK quay.io/x/y:1@$DB" && ok "retry: 503 then 200 is OK" || bad "retry: 503 then 200: rc=$RC out: $OUT"
mk
printf 'FROM quay.io/x/y:1@%s AS c\n' "$DB" > "$D/Dockerfile"; fxline "quay.io/x/y@$DB" "503,503"
run "$D"
[ "$RC" -eq 1 ] && has "SKIPPED quay.io/x/y:1@$DB HTTP 503" && ok "retry: 503 twice stays SKIPPED, exit 1" || bad "retry: 503 twice: rc=$RC out: $OUT"
mk
printf 'FROM quay.io/x/y:1@%s AS c\n' "$DB" > "$D/Dockerfile"; fxline "quay.io/x/y@$DB" "404,200"
run "$D"
[ "$RC" -eq 1 ] && has "MISSING quay.io/x/y:1@$DB Dockerfile:1 (404)" && ok "retry: a 404 is final, not retried" || bad "retry: 404 then 200: rc=$RC out: $OUT"

# The token realm comes from the registry's own challenge: only https may be fetched, never http, file or the like.
for realm in http://127.0.0.1:9/token file:///etc/hostname ftp://127.0.0.1/t; do
  mk
  printf 'FROM quay.io/x/y:1@%s AS c\n' "$DB" > "$D/Dockerfile"; fxline "quay.io/x/y@$DB" "bearer:$realm"
  run "$D"
  if [ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qE "^SKIPPED quay.io/x/y:1@$DB .*realm" && [ ! -e "$tmp/netcall" ]; then
    ok "realm $realm: SKIPPED naming the realm, not fetched"
  else bad "realm $realm: rc=$RC out: $OUT"; fi
done

# SKIPPED: a network failure, and a ref no answer exists for. Both are red.
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\n' "$DA" > "$D/Dockerfile"
fxline "registry-1.docker.io/library/rust@$DA" error
run "$D"
[ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qE "^SKIPPED rust:1\.99\.1-bookworm@$DA ." && ok "network failure: SKIPPED with a reason, exit 1" || bad "network failure: rc=$RC out: $OUT"
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\n' "$DA" > "$D/Dockerfile"
run "$D"
[ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -qE "^SKIPPED rust:1\.99\.1-bookworm@$DA ." && ok "no fixture answer: SKIPPED, exit 1" || bad "no fixture answer: rc=$RC out: $OUT"
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\nFROM quay.io/x/y:1@%s AS c\n' "$DA" "$DB" > "$D/Dockerfile"
fxline "registry-1.docker.io/library/rust@$DA" 200
fxline "quay.io/x/y@$DB" error
run "$D"
[ "$RC" -eq 1 ] && has "OK rust:1.99.1-bookworm@$DA" && ok "one skipped among served refs: still exit 1" || bad "one skipped among served: rc=$RC out: $OUT"

# Registry mapping: the fixture key is the host and repository the manifest request goes to.
mk
printf 'FROM alpine:3.20@%s AS a\nFROM docker.io/library/busybox:1.37@%s AS b\nFROM docker.io/moby/buildkit:v0.35.0@%s AS c\n' "$DA" "$DB" "$DC" > "$D/Dockerfile"
printf 'FROM ghcr.io/o/r:1@%s AS d\nFROM mcr.microsoft.com/playwright:v1.50.0@%s AS e\nFROM gcr.io/distroless/cc:nonroot@%s AS f\n' "$DD" "$(d e)" "$(d f)" > "$D/Dockerfile.two"
fxline "registry-1.docker.io/library/alpine@$DA" 200
fxline "registry-1.docker.io/library/busybox@$DB" 200
fxline "registry-1.docker.io/moby/buildkit@$DC" 200
fxline "ghcr.io/o/r@$DD" 200
fxline "mcr.microsoft.com/playwright@$(d e)" 200
fxline "gcr.io/distroless/cc@$(d f)" 200
run "$D"
[ "$RC" -eq 0 ] && ok "mapping: docker.io bare and library/, org repos, ghcr, mcr and gcr all resolve to their registries" || bad "mapping: rc=$RC out: $OUT"
mk
printf 'FROM alpine:3.20@%s AS a\n' "$DA" > "$D/Dockerfile"
fxline "docker.io/library/alpine@$DA" 200
fxline "alpine@$DA" 200
fxline "registry-1.docker.io/alpine@$DA" 200
run "$D"
[ "$RC" -eq 1 ] && printf '%s\n' "$OUT" | grep -q '^SKIPPED alpine' && ok "mapping: a bare docker.io name is not asked for unmapped or without library/" || bad "mapping: unmapped keys answered it: rc=$RC out: $OUT"

# --list: unique refs, first file:line, same output for any scan order of duplicates.
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\nRUN true\nFROM rust:1.99.1-bookworm@%s AS c\nFROM alpine:3.20@%s\n' "$DA" "$DA" "$DB" > "$D/Dockerfile"
OUT="$("$pins" --list "$D" 2>&1)"; RC=$?
[ "$RC" -eq 0 ] && ok "--list: exit 0" || bad "--list: wanted exit 0, got $RC: $OUT"
[ "$(printf '%s\n' "$OUT" | grep -c .)" -eq 2 ] && ok "--list: a ref carried twice is printed once" || bad "--list: wanted 2 lines: $OUT"
has "rust:1.99.1-bookworm@$DA Dockerfile:1" && has "alpine:3.20@$DB Dockerfile:4" && ok "--list: name:tag@digest then the first file:line" || bad "--list: lines wrong: $OUT"
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\n' "$DA" > "$D/Dockerfile"
printf 'BUILDKIT_IMAGE=%s\nIMG=%s\n' "moby/buildkit:v0.35.0@$DC" "rust:1.99.1-bookworm@$DA" > "$D/scripts/s.sh"
OUT="$("$pins" --list "$D" 2>&1)"
[ "$(printf '%s\n' "$OUT" | grep -c .)" -eq 2 ] && printf '%s\n' "$OUT" | grep -qE "^moby/buildkit:v0.35.0@$DC scripts/s.sh:1$" && ok "--list: sees refs in scripts and dedupes across files" || bad "--list: across files: $OUT"
# --list prints nothing for a ref the pins check calls a violation (a tag with no digest is not resolvable).
mk
printf 'FROM rust:1-bookworm AS b\n' > "$D/Dockerfile"
OUT="$("$pins" --list "$D" 2>/dev/null)"
[ -z "$OUT" ] && ok "--list: an unpinned ref is not listed" || bad "--list: listed an unpinned ref: $OUT"

# A file the scan cannot parse may hold refs: --list says so and fails, and the check fails with it.
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\n' "$DA" > "$D/Dockerfile"
printf 'services:\n  s:\n    image: [\n' > "$D/docker-compose.yml"
OUT="$("$pins" --list "$D" 2>"$tmp/err")"; RC=$?
[ "$RC" -eq 1 ] && ok "--list, an unparseable file: exit 1" || bad "--list, unparseable file: wanted exit 1, got $RC: $OUT"
grep -qF 'docker-compose.yml' "$tmp/err" && ok "--list, an unparseable file: named on stderr" || bad "--list, unparseable file: not named: $(cat "$tmp/err")"
has "rust:1.99.1-bookworm@$DA Dockerfile:1" && [ "$(printf '%s\n' "$OUT" | grep -c .)" -eq 1 ] && ok "--list, an unparseable file: stdout keeps the refs it read" || bad "--list, unparseable file: stdout: $OUT"
fxline "registry-1.docker.io/library/rust@$DA" 200
run "$D"
[ "$RC" -eq 1 ] && grep -qF 'docker-compose.yml' "$tmp/err" && ok "an unparseable file fails the resolve check" || bad "unparseable file: resolve check: wanted exit 1 naming it, got $RC: $OUT $(cat "$tmp/err")"

# A tree with no pinned ref is red: a scan that finds nothing is not a pass.
mk
printf 'FROM scratch\n' > "$D/Dockerfile"
run "$D"
[ "$RC" -eq 1 ] && ok "no refs found: exit 1" || bad "no refs found: wanted exit 1, got $RC: $OUT"
OUT="$("$pins" --fix --list "$D" 2>&1)"; RC=$?
[ "$RC" -eq 2 ] && ok "--fix with --list: exit 2" || bad "--fix --list: wanted exit 2, got $RC: $OUT"

# Usage: an unknown option is exit 2 and runs no check.
mk
printf 'FROM rust:1.99.1-bookworm@%s AS b\n' "$DA" > "$D/Dockerfile"; fxline "registry-1.docker.io/library/rust@$DA" 200
run --nonsense "$D"
[ "$RC" -eq 2 ] && ok "unknown option: exit 2" || bad "unknown option: wanted exit 2, got $RC: $OUT"
[ -z "$OUT" ] || ! printf '%s\n' "$OUT" | grep -q '^OK ' && ok "unknown option: no ref is checked" || bad "unknown option: checked refs anyway: $OUT"

[ ! -e "$tmp/netcall" ] && ok "no case touched the network" || bad "a case called the network: $(cat "$tmp/netcall")"
exit "$fail"
