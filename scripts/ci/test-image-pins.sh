#!/usr/bin/env bash
# Self-test for scripts/ci/check-image-pins.sh.
#
# Contract of the guard under test:
#   check-image-pins.sh [ROOT]     ROOT defaults to the repo root. Needs PyYAML (found in the user site too).
#   Scans, under ROOT: Dockerfile* and *.Dockerfile (syntax=, FROM, COPY|ADD --from=, RUN --mount from=, with
#   BuildKit ARG expansion), docker-compose*.yml / compose*.yml and the workflows and composite actions (parsed
#   YAML: image:, container:, uses: docker://), scripts/**/*.sh and Makefile (the image argument of `docker
#   run|create|pull`, `*_IMAGE ?=` assignments, a BuildKit `image=` driver option).
#   Every external image ref must be `name:tag@sha256:<64 hex>` (tag AND digest). Exempt: `scratch`, a
#   FROM naming an earlier stage, a ref containing `$` outside a Dockerfile, and a line carrying the marker
#   `# image-pin: local` (an image built earlier in the same job). In a Dockerfile an empty or still-variable
#   ref is a finding.
#   One name:tag carries one digest everywhere. With a .github/dependabot.yml, every ref must also equal (tag
#   AND digest) a ref in a file Dependabot's docker or docker-compose entries watch (restact#1077).
#   Exit 0 when clean; exit 1 otherwise, printing `file:line: <ref>` per violation.
#   A docker or docker-compose entry whose directory (literal or glob) lies under /.github is a violation:
#   GitHub refuses a Dependabot docker PR that writes under .github/. The tracker lives in scripts/ci/image-pins.
# The last row runs the guard on the real tree: it fails until Dockerfile, compose files and scripts pin
# and the tracker sits outside .github/.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
guard="$here/check-image-pins.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-image-pins.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

[ -x "$guard" ] || { echo "FAIL - $guard is missing or not executable"; exit 1; }

DG="sha256:$(printf 'b%.0s' $(seq 64))"
n=0
mk() { n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/scripts"; }
run() { OUT="$("$guard" "$1" 2>&1)"; RC=$?; }
verdict() { # want(pass|fail) label needle
  if [ "$1" = pass ]; then
    [ "$RC" -eq 0 ] && ok "$2: accepted" || bad "$2: wanted exit 0, got $RC: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"
  else
    if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "$3"; then ok "$2: refused, output names $3"
    else bad "$2: wanted non-zero naming '$3'; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
  fi
}
docker_() { # want label needle dockerfile-body
  mk; printf '%s\n' "$4" > "$D/Dockerfile"; run "$D"; verdict "$1" "$2" "$3"
}
compose_() { mk; printf 'services:\n  s:\n    %s\n' "$4" > "$D/docker-compose.yml"; run "$D"; verdict "$1" "$2" "$3"; }
script_()  { mk; printf '#!/usr/bin/env bash\n%s\n' "$4" > "$D/scripts/x.sh"; run "$D"; verdict "$1" "$2" "$3"; }

# Dockerfile FROM
docker_ pass "FROM tag+digest"                   ""                 "FROM rust:1.99.1-bookworm@$DG AS builder"
docker_ pass "FROM --platform, tag+digest"       ""                 "FROM --platform=\$BUILDPLATFORM debian:bookworm-slim@$DG AS runtime"
docker_ pass "FROM scratch"                      ""                 "FROM scratch"
docker_ pass "FROM an earlier stage"             ""                 "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nFROM builder AS test\nFROM debian:bookworm-slim@%s' "$DG" "$DG")"
docker_ fail "FROM floating major tag"           "rust:1-bookworm"  "FROM rust:1-bookworm AS builder"
docker_ fail "FROM tag only"                     "debian:bookworm-slim" "FROM debian:bookworm-slim"
docker_ fail "FROM digest only (no tag)"         "rust@sha256"      "FROM rust@$DG"
docker_ fail "FROM untagged"                     "debian"           "FROM debian"
docker_ fail "FROM --platform, tag only"         "alpine:3.20"      "FROM --platform=linux/amd64 alpine:3.20 AS x"
docker_ fail "bad second stage after good first" "debian:bookworm-slim" "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nFROM debian:bookworm-slim AS runtime' "$DG")"
docker_ fail "digest not 64 hex"                 "postgres:16"      "FROM postgres:16@sha256:abc123"
# The frontend line (`# syntax=docker/dockerfile:...`) is an external image pull: it needs the digest too.
docker_ fail "syntax= frontend without a digest"        "docker/dockerfile:1.7" "$(printf '# syntax=docker/dockerfile:1.7\nFROM rust:1.99.1-bookworm@%s AS builder' "$DG")"
docker_ pass "syntax= frontend with a digest"           ""                 "$(printf '# syntax=docker/dockerfile:1.7@%s\nFROM rust:1.99.1-bookworm@%s AS builder' "$DG" "$DG")"
docker_ pass "no syntax= line"                          ""                 "FROM rust:1.99.1-bookworm@$DG AS builder"
# *.Dockerfile names (release/build.Dockerfile) are Dockerfiles too.
mk; mkdir -p "$D/release"; printf 'FROM rust:1-trixie AS runners\n' > "$D/release/x.Dockerfile"; run "$D"; verdict fail "release/x.Dockerfile, floating FROM" "rust:1-trixie"
mk; mkdir -p "$D/release"; printf 'FROM rust:1.99.1-trixie@%s AS runners\n' "$DG" > "$D/release/x.Dockerfile"; run "$D"; verdict pass "release/x.Dockerfile, pinned FROM" ""
# compose
compose_ pass "compose image tag+digest"         ""                 "image: postgres:16@$DG"
compose_ pass "compose image quoted"             ""                 "image: \"postgres:16@$DG\""
compose_ fail "compose image tag only"          "postgres:16"      "image: postgres:16"
compose_ fail "compose image floating"          "busybox:1"        "image: busybox:1"
compose_ pass "compose local marker"             ""                 "image: restactd:dev # image-pin: local"
# scripts
script_ pass "docker run, tag+digest"            ""                 "docker run --rm --network host postgres:16@$DG psql -c x"
script_ pass "docker run, variable image"        ""                 "docker run --rm \"\$img\" --version"
script_ pass "docker run, local marker"          ""                 "docker run --rm restactd-check:default --version # image-pin: local"
script_ fail "docker run, tag only"              "postgres:16"      "docker run -d --name pg -e POSTGRES_PASSWORD=x postgres:16"
script_ fail "docker run after flags, tag only"  "openbao/openbao:2" "docker run --rm -p 8200:8200 openbao/openbao:2"
script_ fail "docker pull, tag only"             "busybox:1"        "docker pull busybox:1"
# Makefile image variable
mk; printf 'STRUCTURIZR_IMAGE ?= structurizr/structurizr:latest\n' > "$D/Makefile"; run "$D"; verdict fail "Makefile *_IMAGE assignment, floating" "structurizr/structurizr:latest"
mk; printf 'STRUCTURIZR_IMAGE ?= structurizr/structurizr:2025.11.09@%s\n' "$DG" > "$D/Makefile"; run "$D"; verdict pass "Makefile *_IMAGE assignment, pinned" ""
# workflow service image
mk; mkdir -p "$D/.github/workflows"; printf 'jobs:\n  j:\n    services:\n      pg:\n        image: postgres:16\n' > "$D/.github/workflows/ci.yml"; run "$D"; verdict fail "workflow service image, tag only" "postgres:16"

# Image refs reached indirectly: an ARG default a FROM uses, COPY --from, a ${VAR:-default} default.
DG2="sha256:$(printf 'c%.0s' $(seq 64))"
docker_ fail "FROM \${ARG} whose default is floating"   "rust:1-bookworm"  "$(printf 'ARG B=rust:1-bookworm\nFROM ${B} AS builder')"
docker_ pass "FROM \${ARG} whose default is pinned"     ""                 "$(printf 'ARG B=rust:1.99.1-bookworm@%s\nFROM ${B} AS builder' "$DG")"
docker_ pass "ARG default no FROM uses"                  ""                 "$(printf 'ARG GREETING=hello:world\nFROM rust:1.99.1-bookworm@%s AS builder' "$DG")"
docker_ fail "COPY --from= an external image, tag only"  "alpine:3"         "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nCOPY --from=alpine:3 /bin/sh /sh' "$DG")"
docker_ pass "COPY --from= a pinned image"               ""                 "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nCOPY --from=alpine:3.20@%s /bin/sh /sh' "$DG" "$DG")"
docker_ pass "COPY --from= a stage name"                 ""                 "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nFROM scratch\nCOPY --from=builder /a /a' "$DG")"
docker_ pass "COPY --from= a stage index"                ""                 "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nFROM scratch\nCOPY --from=0 /a /a' "$DG")"
compose_ fail "compose image \${X:-default}, floating"   "postgres:16"      'image: ${X:-postgres:16}'
compose_ pass "compose image \${X:-default}, pinned"     ""                 "image: \${X:-postgres:16@$DG}"

# Indirection shapes the first pass missed: partial interpolation, several names on one ARG, quoted defaults.
docker_ fail "FROM rust:\${V} with a floating ARG default"    "rust:1-bookworm"  "$(printf 'ARG V=1-bookworm\nFROM rust:${V} AS builder')"
docker_ pass "FROM rust:\${V}@digest with a pinned-tag default" ""               "$(printf 'ARG V=1.99.1-bookworm\nFROM rust:${V}@%s AS builder' "$DG")"
docker_ fail "multi-name ARG, floating image default"         "debian:12"        "$(printf 'ARG A=1 C=debian:12\nFROM ${C}')"
docker_ pass "multi-name ARG, pinned image default"           ""                 "$(printf 'ARG A=1 C=debian:12@%s\nFROM ${C}' "$DG")"
compose_ fail "compose image double-quoted \${X:-default}, floating" "postgres:17" 'image: "${X:-postgres:17}"'
compose_ fail "compose image single-quoted \${X:-default}, floating" "redis:7"     "image: '\${X:-redis:7}'"
compose_ pass "compose image double-quoted \${X:-default}, pinned"   ""            "image: \"\${X:-postgres:17@$DG}\""
compose_ pass "compose image single-quoted \${X:-default}, pinned"   ""            "image: '\${X:-redis:7@$DG}'"

# Workflows and composite actions: container:, run: lines, action.yml, and the test-* exemption.
wf_() { # want label needle workflow-body
  mk; mkdir -p "$D/.github/workflows"; printf '%s\n' "$4" > "$D/.github/workflows/ci.yml"; run "$D"; verdict "$1" "$2" "$3"; }
wf_ fail "workflow container: scalar, tag only"        "node:20"        "$(printf 'jobs:\n  j:\n    container: node:20\n    steps: []')"
wf_ pass "workflow container: scalar, pinned"          ""               "$(printf 'jobs:\n  j:\n    container: node:20@%s\n    steps: []' "$DG")"
wf_ fail "workflow container: image: block, tag only"  "node:20"        "$(printf 'jobs:\n  j:\n    container:\n      image: node:20\n    steps: []')"
wf_ fail "workflow container: { image: } flow form"    "node:20"        "$(printf 'jobs:\n  j:\n    container: { image: node:20 }\n    steps: []')"
wf_ fail "workflow run: docker run, tag only"          "postgres:16"    "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker run --rm postgres:16 true')"
wf_ fail "workflow run: | block, docker run tag only"  "postgres:16"    "$(printf 'jobs:\n  j:\n    steps:\n      - run: |\n          echo hi\n          docker run --rm postgres:16 true')"
wf_ pass "workflow run: docker run, pinned"            ""               "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker run --rm postgres:16@%s true' "$DG")"
wf_ pass "workflow run: docker run, local marker"      ""               "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker run --rm restactd:ci true # image-pin: local')"
wf_ fail "workflow run: same line WITHOUT the marker"  "restactd:ci"     "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker run --rm restactd:ci true')"
act_() { mk; mkdir -p "$D/.github/actions/x"; printf '%s\n' "$4" > "$D/.github/actions/x/action.yml"; run "$D"; verdict "$1" "$2" "$3"; }
act_ fail "action.yml run: docker run, tag only"       "postgres:16"    "$(printf 'name: x\nruns:\n  using: composite\n  steps:\n    - shell: bash\n      run: docker run --rm postgres:16 true')"
act_ fail "action.yml docker image, tag only"          "alpine:3"       "$(printf 'name: x\nruns:\n  using: docker\n  image: docker://alpine:3')"
act_ fail "action.yml image: key, tag only"            "node:20"        "$(printf 'name: x\nruns:\n  using: composite\n  steps: []\nimage: node:20')"
mk; mkdir -p "$D/scripts/lib"; printf '#!/usr/bin/env bash\ndocker run --rm postgres:16 true\n' > "$D/scripts/lib/test-host.sh"; run "$D"
verdict fail "scripts/lib/test-host.sh is scanned (test-* exemption is narrow)" "postgres:16"
mk; mkdir -p "$D/scripts/ci"; printf '#!/usr/bin/env bash\ndocker run --rm postgres:16 true\n' > "$D/scripts/ci/test-image-pins.sh"; run "$D"
verdict pass "scripts/ci/test-image-pins.sh (the self-test's own probes) is exempt" ""

# BuildKit's own image is an external image: `buildx create --driver-opt image=REF` and setup-buildx's
# `driver-opts: image=REF` must be tag+digest, or the builder floats on moby/buildkit:buildx-stable-1 (PR-3 review I3).
script_ fail "buildx create --driver-opt image=, tag only"    "moby/buildkit:v0.34.1" 'docker buildx create --name b --driver docker-container --driver-opt image=moby/buildkit:v0.34.1'
script_ fail "buildx create --driver-opt \"image=\", floating"  "moby/buildkit:buildx-stable-1" 'docker buildx create --name b --driver docker-container --driver-opt "image=moby/buildkit:buildx-stable-1"'
script_ pass "buildx create --driver-opt image=, tag+digest"  ""                      "docker buildx create --name b --driver docker-container --driver-opt image=moby/buildkit:v0.34.1@$DG"
script_ pass "buildx create with no image option"             ""                      'docker buildx create --name b --driver docker-container'
script_ fail "a BUILDKIT_IMAGE assignment, tag only"           "moby/buildkit:v0.34.1" 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1'
wf_ fail "workflow setup-buildx driver-opts image=, floating" "moby/buildkit:buildx-stable-1" "$(printf 'jobs:\n  j:\n    steps:\n      - uses: docker/setup-buildx-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f\n        with:\n          driver-opts: image=moby/buildkit:buildx-stable-1')"
wf_ pass "workflow setup-buildx driver-opts image=, pinned"   ""                      "$(printf 'jobs:\n  j:\n    steps:\n      - uses: docker/setup-buildx-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f\n        with:\n          driver-opts: image=moby/buildkit:v0.34.1@%s' "$DG")"

# One name:tag, one digest across the tree.
mk; printf 'services:\n  s:\n    image: postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; printf 'FROM postgres:16@%s AS x\n' "$DG2" > "$D/Dockerfile"; run "$D"
verdict fail "same name:tag, two digests in two files" "postgres:16"
mk; printf 'services:\n  s:\n    image: postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; printf 'FROM postgres:16@%s AS x\n' "$DG" > "$D/Dockerfile"; run "$D"
verdict pass "same name:tag, same digest in two files" ""

# ---- restactd#711 hardening. ----
# ARG defaults in FROM. An ARG that is undeclared, or declared with no default, is empty (BuildKit), so the ref
# is checked as written with that part removed; the LAST global declaration wins; a quoted default is the
# unquoted value.
docker_ fail "FROM rust:\${V}\${UNSET}: undeclared ARG is empty, floating tag still caught" "rust:1-bookworm" "$(printf 'ARG V=1-bookworm\nFROM rust:${V}${UNSET} AS builder')"
docker_ pass "FROM rust:\${V}\${UNSET}: undeclared ARG is empty, pinned ref accepted"        ""                 "$(printf 'ARG V=1.99.1-bookworm@%s\nFROM rust:${V}${UNSET} AS builder' "$DG")"
docker_ fail "FROM rust:\${B} with ARG B declared without a default is rust:"               "Dockerfile:2: rust:" "$(printf 'ARG B\nFROM rust:${B} AS builder')"
docker_ pass "ARG declared twice, last wins: pinned last"                                    ""                 "$(printf 'ARG B=rust:1-bookworm\nARG B=rust:1.99.1-bookworm@%s\nFROM ${B} AS builder' "$DG")"
docker_ fail "ARG declared twice, last wins: floating last"                                  "rust:1-bookworm"  "$(printf 'ARG B=rust:1.99.1-bookworm@%s\nARG B=rust:1-bookworm\nFROM ${B} AS builder' "$DG")"
docker_ pass "quoted ARG default, pinned tag (no false positive)"                            ""                 "$(printf 'ARG V="1.99.1-bookworm"\nFROM rust:${V}@%s AS builder' "$DG")"
docker_ pass "single-quoted whole-image ARG default, pinned"                                 ""                 "$(printf "ARG B='rust:1.99.1-bookworm@%s'\nFROM \${B} AS builder" "$DG")"
docker_ fail "quoted ARG default, floating tag, reported unquoted"                           "rust:1-bookworm"  "$(printf 'ARG V="1-bookworm"\nFROM rust:${V} AS builder')"

# ARG substitution in the other places an image is named.
copyarg='ARG IMG=alpine:3'
docker_ fail "COPY --from=\${IMG}, floating default"        "alpine:3"  "$(printf '%s\nFROM rust:1.99.1-bookworm@%s AS builder\nCOPY --from=${IMG} /bin/sh /sh' "$copyarg" "$DG")"
docker_ pass "COPY --from=\${IMG}, pinned default"          ""          "$(printf 'ARG IMG=alpine:3.20@%s\nFROM rust:1.99.1-bookworm@%s AS builder\nCOPY --from=${IMG} /bin/sh /sh' "$DG" "$DG")"
docker_ fail "RUN --mount=from=\${IMG}, floating default"   "alpine:3"  "$(printf '%s\nFROM rust:1.99.1-bookworm@%s AS builder\nRUN --mount=type=bind,from=${IMG},target=/m true' "$copyarg" "$DG")"
docker_ pass "RUN --mount=from=\${IMG}, pinned default"     ""          "$(printf 'ARG IMG=alpine:3.20@%s\nFROM rust:1.99.1-bookworm@%s AS builder\nRUN --mount=type=bind,from=${IMG},target=/m true' "$DG" "$DG")"
docker_ fail "ONBUILD COPY --from=, tag only"               "alpine:3"  "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nONBUILD COPY --from=alpine:3 /bin/sh /sh' "$DG")"
docker_ fail "ONBUILD RUN --mount=from=, tag only"          "alpine:3"  "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nONBUILD RUN --mount=type=bind,from=alpine:3,target=/m true' "$DG")"
docker_ pass "ONBUILD COPY --from= a pinned image"          ""          "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nONBUILD COPY --from=alpine:3.20@%s /bin/sh /sh' "$DG" "$DG")"
docker_ pass "ONBUILD COPY --from= a stage name"            ""          "$(printf 'FROM rust:1.99.1-bookworm@%s AS builder\nFROM scratch\nONBUILD COPY --from=builder /a /a' "$DG")"

# More spellings of docker run/pull/create, and shell parameter defaults.
script_ fail "docker container run, tag only"               "postgres:16" "docker container run --rm postgres:16 true"
script_ pass "docker container run, pinned"                 ""            "docker container run --rm postgres:16@$DG true"
script_ fail "docker container create, tag only"            "postgres:16" "docker container create --name x postgres:16"
script_ fail "docker image pull, tag only"                  "busybox:1"   "docker image pull busybox:1"
script_ pass "docker image pull, pinned"                    ""            "docker image pull busybox:1@$DG"
script_ fail "docker run \"\${X:=img}\" default, floating"  "postgres:16" 'docker run --rm "${X:=postgres:16}" true'
script_ pass "docker run \"\${X:=img}\" default, pinned"    ""            "docker run --rm \"\${X:=postgres:16@$DG}\" true"
script_ fail "docker run nested \${X:-\${Y:-img}}, floating" "postgres:16" 'docker run --rm "${X:-${Y:-postgres:16}}" true'
script_ pass "docker run nested \${X:-\${Y:-img}}, pinned"  ""            "docker run --rm \"\${X:-\${Y:-postgres:16@$DG}}\" true"
compose_ fail "compose image nested \${X:-\${Y:-img}}, floating" "postgres:16" 'image: ${X:-${Y:-postgres:16}}'
compose_ pass "compose image nested \${X:-\${Y:-img}}, pinned"   ""            "image: \${X:-\${Y:-postgres:16@$DG}}"
# The local marker inside a `\` continuation covers the whole command; without it the same command is refused.
script_ pass "marker on the last physical line of a \\ continuation"  "" "$(printf 'docker run --rm \\\n  restactd-check:default \\\n  --version # image-pin: local')"
script_ fail "same continuation WITHOUT the marker"                    "restactd-check:default" "$(printf 'docker run --rm \\\n  restactd-check:default \\\n  --version')"
wf_ pass "workflow run: | with a marker inside a \\ continuation"       "" "$(printf 'jobs:\n  j:\n    steps:\n      - run: |\n          docker run --rm \\\n            restactd:ci \\\n            true # image-pin: local')"
wf_ fail "workflow run: | continuation WITHOUT the marker"              "restactd:ci" "$(printf 'jobs:\n  j:\n    steps:\n      - run: |\n          docker run --rm \\\n            restactd:ci \\\n            true')"
# A marker in one command must not excuse a different command that follows it.
script_ fail "a marker on one docker run does not cover the next"       "postgres:16" "$(printf 'docker run --rm restactd:ci true # image-pin: local\ndocker run --rm postgres:16 true')"

# docker run options that take a value: the word after one is NOT the image. Every option below is in
# `docker run --help` (docker 29) and missing from the guard's list; the value is a plain word that must not be
# read as the image.
for opt in -c --annotation --blkio-weight-device --cgroup-parent --cgroupns --cpu-period --cpu-quota --cpu-rt-period \
           --cpu-rt-runtime --cpu-shares --cpuset-cpus --cpuset-mems --detach-keys --device-cgroup-rule \
           --device-read-bps --device-read-iops --device-write-bps --device-write-iops --dns-option --dns-search \
           --domainname --expose --health-interval --health-retries --health-start-interval --health-start-period \
           --health-timeout --ip --ip6 --isolation --label-file --link --link-local-ip --log-opt --mac-address \
           --memory-reservation --memory-swap --memory-swappiness --network-alias --oom-score-adj --pids-limit \
           --runtime --stop-timeout --storage-opt --sysctl --umask --userns --uts --volume-driver --volumes-from; do
  script_ fail "docker run $opt v1 postgres:16: image after the option's value is checked" "postgres:16" "docker run --rm $opt v1 postgres:16 true"
done
script_ pass "docker run --domainname example.com, pinned image"  "" "docker run --rm --domainname example.com postgres:16@$DG true"
script_ pass "docker run -c 512, pinned image"                    "" "docker run --rm -c 512 postgres:16@$DG true"
script_ pass "docker run --opt=value forms still accepted"        "" "docker run --rm --domainname=example.com --pids-limit=10 postgres:16@$DG true"

# One digest per name:tag: the same image spelled docker.io/library/x:t is x:t, and a `uses: docker://` ref
# counts as a use of its name:tag.
mk; printf 'services:\n  s:\n    image: docker.io/library/postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; printf 'FROM postgres:16@%s AS x\n' "$DG2" > "$D/Dockerfile"; run "$D"
verdict fail "docker.io/library/postgres:16 and postgres:16 with two digests" "postgres:16"
mk; printf 'services:\n  s:\n    image: docker.io/library/postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; printf 'FROM postgres:16@%s AS x\n' "$DG" > "$D/Dockerfile"; run "$D"
verdict pass "docker.io/library/postgres:16 and postgres:16 with one digest" ""
mk; printf 'services:\n  s:\n    image: docker.io/library/postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; printf 'FROM docker.io/library/postgres:16@%s AS x\n' "$DG2" > "$D/Dockerfile"; run "$D"
verdict fail "docker.io/library/postgres:16 in two files, two digests" "postgres:16"
mk; printf 'FROM alpine:3.20@%s AS x\n' "$DG" > "$D/Dockerfile"; mkdir -p "$D/.github/workflows"
printf 'jobs:\n  j:\n    steps:\n      - uses: docker://alpine:3.20@%s\n' "$DG2" > "$D/.github/workflows/ci.yml"; run "$D"
verdict fail "uses: docker://alpine:3.20 digest differs from the Dockerfile's" "alpine:3.20"
mk; printf 'FROM alpine:3.20@%s AS x\n' "$DG" > "$D/Dockerfile"; mkdir -p "$D/.github/workflows"
printf 'jobs:\n  j:\n    steps:\n      - uses: docker://alpine:3.20@%s\n' "$DG" > "$D/.github/workflows/ci.yml"; run "$D"
verdict pass "uses: docker://alpine:3.20 with the Dockerfile's digest" ""

# YAML shapes a line-by-line regex misses or misreads (compose files, workflows, composite actions): a plain
# scalar on the next line, an anchor before the value, a quoted key. The guard should read the parsed value.
mk; printf 'services:\n  s:\n    image:\n      postgres:16\n' > "$D/docker-compose.yml"; run "$D"
verdict fail "compose image: value on the next line, tag only" "postgres:16"
mk; printf 'services:\n  s:\n    image:\n      postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; run "$D"
verdict pass "compose image: value on the next line, pinned" ""
mk; printf 'services:\n  s:\n    image: &img postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; run "$D"
verdict pass "compose image: with an anchor, pinned (the anchor is not the image)" ""
mk; printf 'services:\n  s:\n    image: &img postgres:16\n' > "$D/docker-compose.yml"; run "$D"
verdict fail "compose image: with an anchor, tag only (reported as the image, not the anchor)" "postgres:16"
mk; printf 'services:\n  s:\n    "image": postgres:16\n' > "$D/docker-compose.yml"; run "$D"
verdict fail "compose quoted key \"image\", tag only" "postgres:16"
wf_ fail "workflow container: block with a quoted image key, tag only" "node:20" "$(printf 'jobs:\n  j:\n    container:\n      "image": node:20\n    steps: []')"
wf_ fail "workflow container: image on the next line, tag only"       "node:20" "$(printf 'jobs:\n  j:\n    container:\n      image:\n        node:20\n    steps: []')"

# ---- restactd#711: more guard behaviour. ----
# PyYAML from the user site (bootstrap's `pip install --user`) must be found, like the actions guard: the
# guard runs `python3 -E -P`, not `-I` (which disables the user site). The shadow yaml records that IT was
# imported by the guard's own interpreter, then hands over to the real PyYAML.
has_user_site() { python3 -E -P -c "import site,sys; sys.exit(not site.ENABLE_USER_SITE)" 2>/dev/null; }  # false in a venv
if ! has_user_site; then if [ -n "${CI:-}" ]; then bad "user-site PyYAML: CI is set but this python3 has no user site (CI is not a venv)"; else echo "skip - PyYAML from the user site: this python3 has no user site (a venv)"; fi
else
mk; mkdir -p "$tmp/home$n"; printf 'FROM rust:1.99.1-bookworm@%s AS b\n' "$DG" > "$D/Dockerfile"
real_us="$(python3 -E -c 'import site; print(site.getusersitepackages())')"  # where the caller's own PyYAML may live
us="$(HOME="$tmp/home$n" python3 -E -c 'import site; print(site.getusersitepackages())')"
mkdir -p "$us/yaml"
cat > "$us/yaml/__init__.py" <<'PYEOF'
import os, sys
open(os.environ["YAMLMARK"], "a").close()
_d = os.path.realpath(os.path.dirname(os.path.dirname(__file__)))
sys.path[:] = [p for p in sys.path if os.path.realpath(p or ".") != _d]
if os.environ.get("REAL_USERSITE"):
    sys.path.append(os.environ["REAL_USERSITE"])
del sys.modules[__name__]
import yaml as _real
sys.modules[__name__] = _real
PYEOF
OUT="$(HOME="$tmp/home$n" YAMLMARK="$tmp/mark$n" REAL_USERSITE="$real_us" "$guard" "$D" 2>&1)"; RC=$?
if [ "$RC" -eq 0 ] && [ -e "$tmp/mark$n" ]; then ok "PyYAML from the user site is found (python3 -E -P, not -I)"
else bad "user-site PyYAML: wanted exit 0 with the user-site yaml imported; rc=$RC marker=$([ -e "$tmp/mark$n" ] && echo yes || echo no) out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
fi

# ${NAME:-w} / ${NAME:=w} / ${NAME-w} use NAME's declared value (BuildKit); w only when NAME is unset (or
# empty, for the colon forms). ${NAME:+w} / ${NAME+w} are w when NAME is set.
docker_ fail "FROM \${IMG:-pinned} with a declared floating IMG is the floating value"   "rust:1-bookworm" "$(printf 'ARG IMG=rust:1-bookworm\nFROM ${IMG:-rust:1.99.1-bookworm@%s} AS builder' "$DG")"
docker_ pass "FROM \${IMG:-floating} with a declared pinned IMG is the pinned value"     ""                "$(printf 'ARG IMG=rust:1.99.1-bookworm@%s\nFROM ${IMG:-rust:1-bookworm} AS builder' "$DG")"
docker_ fail "FROM \${IMG:-floating} with IMG unset uses the floating default"           "rust:1-bookworm" "FROM \${IMG:-rust:1-bookworm} AS builder"
docker_ pass "FROM \${IMG:-pinned} with IMG unset uses the pinned default"               ""                "FROM \${IMG:-rust:1.99.1-bookworm@$DG} AS builder"
docker_ fail "FROM \${IMG:-floating} with IMG declared empty uses the default"           "rust:1-bookworm" "$(printf 'ARG IMG=\nFROM ${IMG:-rust:1-bookworm} AS builder')"
docker_ fail "FROM \${IMG-pinned}: declared (even empty) IMG wins, here empty"            "<empty image reference>" "$(printf 'ARG IMG=\nFROM ${IMG-rust:1.99.1-bookworm@%s} AS builder' "$DG")"
docker_ fail "FROM \${IMG:=pinned} with a declared floating IMG"                          "rust:1-bookworm" "$(printf 'ARG IMG=rust:1-bookworm\nFROM ${IMG:=rust:1.99.1-bookworm@%s} AS builder' "$DG")"
docker_ pass "FROM rust:1.99.1-bookworm\${V:+x}@digest: \${V:+w} is empty when V is unset" "" "FROM rust:1.99.1-bookworm\${V:+x}@$DG AS builder"
docker_ fail "FROM \${IMG:+floating}: IMG set, so the word is the image"                 "rust:1-bookworm" "$(printf 'ARG IMG=a\nFROM ${IMG:+rust:1-bookworm} AS builder')"

# The strict branch (an empty or still-variable ref is a finding) and global versus stage ARG scope.
docker_ fail "FROM \${IMG#x}: an unsupported expansion is unresolved, not exempt"       "unresolved variable" "$(printf 'ARG IMG=rust:1-bookworm\nFROM ${IMG#x} AS builder')"
docker_ fail "FROM \${IMG:?err}: an unsupported expansion is unresolved"                 "unresolved variable" "$(printf 'ARG IMG=rust:1-bookworm\nFROM ${IMG:?err} AS builder')"
docker_ fail "FROM with only an undeclared ARG is an empty reference"                    "<empty image reference>" "$(printf 'FROM ${NOPE} AS builder')"
docker_ fail "global ARG IMG floating, a stage re-declares it pinned: FROM uses the global" "rust:1-bookworm" "$(printf 'ARG IMG=rust:1-bookworm\nFROM scratch AS a\nARG IMG=rust:1.99.1-bookworm@%s\nFROM ${IMG}' "$DG")"
docker_ pass "global ARG IMG pinned, a stage re-declares it floating: FROM uses the global" "" "$(printf 'ARG IMG=rust:1.99.1-bookworm@%s\nFROM scratch AS a\nARG IMG=rust:1-bookworm\nFROM ${IMG}' "$DG")"
docker_ fail "stage ARG does not leak into the next stage's COPY --from"               "alpine:3" "$(printf 'ARG IMG=alpine:3\nFROM scratch AS a\nARG IMG=alpine:3.20@%s\nFROM scratch AS b\nCOPY --from=${IMG} /x /x' "$DG")"

# Valid ARG shapes the model must accept.
docker_ pass "valueless global re-declaration keeps the value"                           "" "$(printf 'ARG IMG=rust:1.99.1-bookworm@%s\nARG IMG\nFROM ${IMG} AS builder' "$DG")"
docker_ pass "valueless stage ARG inherits the global default (COPY --from)"             "" "$(printf 'ARG IMG=alpine:3.20@%s\nFROM scratch AS a\nARG IMG\nCOPY --from=${IMG} /x /x' "$DG")"
docker_ pass "ARG default built from an earlier ARG"                                     "" "$(printf 'ARG V=1.99.1-bookworm\nARG B=rust:${V}@%s\nFROM ${B} AS builder' "$DG")"
docker_ fail "ARG default built from an earlier ARG, floating"                           "rust:1-bookworm" "$(printf 'ARG V=1-bookworm\nARG B=rust:${V}\nFROM ${B} AS builder')"

# image: / container: written inside a workflow `run:` block (a compose file via heredoc) is still checked.
wf_ fail "workflow run: heredoc compose file, image tag only"   "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: |\n          cat > c.yml <<EOF\n          services:\n            s:\n              image: postgres:16\n          EOF\n          docker compose -f c.yml up')"
wf_ pass "workflow run: heredoc compose file, image pinned"     ""            "$(printf 'jobs:\n  j:\n    steps:\n      - run: |\n          cat > c.yml <<EOF\n          services:\n            s:\n              image: postgres:16@%s\n          EOF' "$DG")"
wf_ pass "workflow run: heredoc compose file, local marker"     ""            "$(printf 'jobs:\n  j:\n    steps:\n      - run: |\n          cat > c.yml <<EOF\n          services:\n            s:\n              image: restactd:ci # image-pin: local\n          EOF')"

# library/x:t is x:t.
mk; printf 'services:\n  s:\n    image: library/postgres:16@%s\n' "$DG" > "$D/docker-compose.yml"; printf 'FROM postgres:16@%s AS x\n' "$DG2" > "$D/Dockerfile"; run "$D"
verdict fail "library/postgres:16 and postgres:16 with two digests" "postgres:16"
# docker pull options with values, and docker's global options before the subcommand.
script_ fail "docker pull --platform linux/amd64 busybox:1: the image is not the platform" "busybox:1" "docker pull --platform linux/amd64 busybox:1"
script_ pass "docker pull --platform linux/amd64, pinned"                                  ""          "docker pull --platform linux/amd64 busybox:1@$DG"
script_ pass "docker pull -a (all tags, boolean) then a pinned image"                      ""          "docker pull -a busybox:1@$DG"
script_ fail "docker --context x run, tag only"                                            "postgres:16" "docker --context x run --rm postgres:16 true"
script_ fail "docker -H tcp://h container run, tag only"                                   "postgres:16" "docker -H tcp://h container run --rm postgres:16 true"
script_ pass "docker --context x run, pinned"                                              ""          "docker --context x run --rm postgres:16@$DG true"
script_ pass "docker-compose is not docker run"                                            ""          "docker-compose run --rm web true"
# A recursive YAML alias is handled without a traceback.
mk; printf 'services:\n  s: &s\n    image: postgres:16@%s\n    again: *s\n' "$DG" > "$D/docker-compose.yml"; run "$D"
if [ "$RC" -eq 0 ] && ! printf '%s' "$OUT" | grep -q Traceback; then ok "recursive alias in compose: no traceback, accepted"
else bad "recursive alias: wanted exit 0 without a traceback; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
mk; { printf 'services:\n  s:\n    image: postgres:16@%s\n    x: ' "$DG"; for _ in $(seq 1 3000); do printf '['; done; for _ in $(seq 1 3000); do printf ']'; done; printf '\n'; } > "$D/docker-compose.yml"; run "$D"
if ! printf '%s' "$OUT" | grep -q Traceback; then ok "deeply nested YAML: no traceback"
else bad "deeply nested YAML: traceback; rc=$RC out: $(printf '%s' "$OUT" | head -3 | tr '\n' '|')"; fi
# Composite actions at any depth, and a local `uses: ./x` target, are scanned.
mk; mkdir -p "$D/.github/actions/a/b"; printf 'name: x\nruns:\n  using: composite\n  steps:\n    - shell: bash\n      run: docker run --rm postgres:16 true\n' > "$D/.github/actions/a/b/action.yml"; run "$D"
verdict fail "a composite action two levels under .github/actions is scanned" "postgres:16"
mk; mkdir -p "$D/.github/workflows" "$D/tools/act"; printf 'name: x\nruns:\n  using: composite\n  steps:\n    - shell: bash\n      run: docker run --rm postgres:16 true\n' > "$D/tools/act/action.yml"
printf 'jobs:\n  j:\n    steps:\n      - uses: ./tools/act\n' > "$D/.github/workflows/ci.yml"; run "$D"
verdict fail "a local action outside .github/actions, reached by uses: ./tools/act, is scanned" "postgres:16"


# Every docker invocation on a line is checked, not just the first `docker` word.
script_ fail "docker image inspect X || docker pull, tag only"       "postgres:16" "docker image inspect postgres:16 >/dev/null 2>&1 || docker pull postgres:16"
script_ fail "docker build && docker run, tag only"                  "postgres:16" "docker build -t x . && docker run --rm postgres:16 true"
script_ fail "command -v docker && docker run, tag only"             "postgres:16" "command -v docker && docker run --rm postgres:16 true"
script_ fail "docker info; docker pull, tag only"                    "busybox:1"   "docker info >/dev/null; docker pull busybox:1"
script_ fail "docker build \\ continuation && docker run, tag only"  "postgres:16" "$(printf 'docker build -t x . \\\n  && docker run --rm postgres:16 true')"
script_ fail "docker run piped after docker ps, tag only"            "postgres:16" "docker ps | docker run --rm postgres:16 true"
wf_ fail "workflow run: docker compose version && docker run, tag only" "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker compose version && docker run --rm postgres:16 true')"
script_ pass "two pinned docker invocations on one line"             ""            "docker pull postgres:16@$DG && docker run --rm postgres:16@$DG true"
script_ pass "docker build then a pinned docker run"                 ""            "docker build -t x . && docker run --rm postgres:16@$DG true"

# BuildKit sets TARGETPLATFORM/OS/ARCH/VARIANT and BUILDPLATFORM/OS/ARCH/VARIANT in every Dockerfile: a ${X:-default}
# on one of them is never the default, and an ARG of that name cannot override it.
for v in BUILDPLATFORM BUILDOS BUILDARCH BUILDVARIANT TARGETPLATFORM TARGETOS TARGETARCH TARGETVARIANT; do
  docker_ fail "FROM img:\${$v:-<pinned>}: BuildKit sets $v, so the default is not the ref" "unresolved variable" "FROM evil.example/img:\${$v:-1.2.3@$DG}"
done
# Under :+ the VARIANT args are empty on amd64 and a global `ARG X=` overrides, so any expansion of an automatic ARG is unresolved.
docker_ fail "FROM img\${TARGETARCH:+:pinned}: an automatic ARG under :+ is unresolved"  "unresolved variable" "FROM evil.example/img:\${TARGETARCH:+1.2.3@$DG}"
docker_ fail "FROM img\${TARGETVARIANT:+:<pinned>} (empty on amd64)"        "unresolved variable" "FROM evil.example/img\${TARGETVARIANT:+:1.2.3@$DG}"
docker_ fail "FROM img\${BUILDVARIANT:+:<pinned>} (empty on amd64)"         "unresolved variable" "FROM evil.example/img\${BUILDVARIANT:+:1.2.3@$DG}"
docker_ fail "ARG TARGETARCH= (empty) then \${TARGETARCH:+:<pinned>}"        "unresolved variable" "$(printf 'ARG TARGETARCH=\nFROM evil.example/img${TARGETARCH:+:1.2.3@%s}' "$DG")"
script_ pass "an echoed message that contains 'docker create failed' is not an image"  "" 'docker create "$IMAGE" || { echo "docker create failed" >&2; exit 2; }'
docker_ fail "ARG TARGETARCH=<pinned> does not override BuildKit's TARGETARCH"   "unresolved variable" "$(printf 'ARG TARGETARCH=1.2.3@%s\nFROM evil.example/img:${TARGETARCH}' "$DG")"
docker_ pass "FROM --platform=\$BUILDPLATFORM with a pinned image still passes"  ""                    "FROM --platform=\$BUILDPLATFORM evil.example/img:1.2.3@$DG"

# Quoting: a quoted argument with a space is one token, a docker word inside a command substitution or an
# sh -c string is still an invocation, and only prose that echo/printf opened is exempt.
script_ fail 'CID="$(docker create ...)" substitution, tag only'      "postgres:16" 'CID="$(docker create postgres:16)"'
script_ fail 'id="$(docker run -d ...)" substitution, tag only'       "postgres:16" 'id="$(docker run -d postgres:16)"'
script_ fail 'echo "pg: $(docker run -d ...)" substitution'          "postgres:16" 'echo "pg: $(docker run -d postgres:16)"'
script_ fail 'echo "`docker pull ...`" backticks'                    "postgres:16" 'echo "`docker pull postgres:16`"'
script_ fail 'bash -c "docker pull ..."'                             "x:1"         'bash -c "docker pull x:1"'
script_ fail "sh -c 'docker run ...'"                                "postgres:16" "sh -c 'docker run --rm postgres:16'"
script_ fail 'ssh host "docker run --rm ..."'                        "postgres:16" 'ssh host "docker run --rm postgres:16"'
script_ fail 'docker run -e "A=b c" (a quoted value with a space)'   "postgres:16" 'docker run --rm -e "POSTGRES_PASSWORD=a b" postgres:16'
script_ fail 'docker run --name "my db"'                             "postgres:16" 'docker run --name "my db" postgres:16 true'
script_ fail 'docker run -e "X= " floating image (a lone quote is not the image)' "evil.example/img:latest" 'docker run -e "X= " evil.example/img:latest'
script_ fail 'quote open across a \ continuation'                    "postgres:16" "$(printf 'docker run --rm -e "MSG=hello \\\n  world" \\\n  postgres:16 true')"
script_ pass "echo of a message mentioning docker create"            ""            'docker create "$IMAGE" || { echo "docker create failed" >&2; exit 2; }'
script_ pass "echo -n of a message mentioning docker pull"           ""            'echo -n "docker pull postgres:16 failed"'
script_ pass "printf of a message mentioning docker pull"            ""            "printf 'docker pull postgres:16 failed\\n'"
script_ pass "quoted pinned image"                                   ""            "docker run --rm \"postgres:16@$DG\" true"

# An unclosed quote must not hide the image: the tail is re-lexed with a closing quote appended, and a quote that
# stays open past the end of the line (with no image seen) is a finding.
script_ fail "release build shape: --user \"\$(id -u):\$(id -g)\" then a multi-line bash -c '"  "rust:1-bookworm" "$(printf 'docker run --rm --platform $plat --user "$(id -u):$(id -g)" \\\n  -v "$ROOT:/src:ro" -e HOME=/work/home \\\n  -w /src rust:1-bookworm bash -c '"'"'\n    set -e\n    true\n  '"'"'')"
script_ fail 'docker run -e "X= $Y" img true # it'"'"'s'              "postgres:16" 'docker run --rm -e "X= $Y" postgres:16 true # it'"'"'s'
script_ fail 'docker run -e "X= " floating # it'"'"'s'                  "evil.example/img:latest" 'docker run -e "X= " evil.example/img:latest # it'"'"'s'
script_ fail "sh -c \"docker run -e 'X= ' img\" (enclosing double quote)" "evil.example/img:latest" "sh -c \"docker run -e 'X= ' evil.example/img:latest\""
script_ fail "sh -c \"docker run --rm -e 'X= \$Y' img\""              "postgres:16" "sh -c \"docker run --rm -e 'X= \$Y' postgres:16\""
script_ fail 'CID="$(docker run -d -e '"'"'X= '"'"' img)"'              "postgres:16" 'CID="$(docker run -d -e '"'"'X= '"'"' postgres:16)"'
wf_ fail "YAML-quoted run: with a single-quoted value holding a space" "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: "docker run --rm -e '"'"'X= $Y'"'"' postgres:16"')"
script_ fail "a quote open across a plain newline, no image before it" "continue past the end of the line" "$(printf 'docker run --rm -e "MSG=hello\nworld" postgres:16 true')"
script_ pass "a pinned image after an apostrophe in a trailing comment" "" "docker run --rm -e \"X= \$Y\" postgres:16@$DG true # it's"

# Redirections can sit anywhere in a simple command; they and their targets are not the image.
script_ fail "docker run --rm >/dev/null postgres:16"       "postgres:16" 'docker run --rm >/dev/null postgres:16 true'
script_ fail "docker pull -q > /dev/null busybox:1"         "busybox:1"   'docker pull -q > /dev/null busybox:1'
script_ fail "docker run -i --rm < in.sql postgres:16"      "postgres:16" 'docker run -i --rm < in.sql postgres:16 psql'
script_ fail "docker run --rm >>log postgres:16"            "postgres:16" 'docker run --rm >>log postgres:16 true'
script_ fail "docker run --rm &>/dev/null postgres:16"      "postgres:16" 'docker run --rm &>/dev/null postgres:16 true'
script_ fail "docker run --rm 2>&1 postgres:16"             "postgres:16" 'docker run --rm 2>&1 postgres:16 true'
script_ fail "docker run --rm 2>/dev/null postgres:16"      "postgres:16" 'docker run --rm 2>/dev/null postgres:16 true'
script_ pass "pinned image with >/dev/null 2>&1 after it"   ""            "docker run --rm postgres:16@$DG true >/dev/null 2>&1"
script_ pass "pinned image after a redirection"             ""            "docker run --rm >/dev/null postgres:16@$DG true"
script_ pass "pinned image after 2>/dev/null"               ""            "docker run --rm 2>/dev/null postgres:16@$DG true"
script_ fail "docker run --rm && docker pull: the && ends the first command" "busybox:1" 'docker run --rm && docker pull busybox:1'
script_ pass "docker run --rm && a pinned docker pull: the && is not an image" "" "docker run --rm && docker pull busybox:1@$DG"
script_ pass "docker run --rm ; (no image) reports nothing for the operator" "" 'docker run --rm ;'
# The finding prints the image without a trailing quote, paren or backtick.
script_ fail 'CID="$(docker create postgres:16)" is reported as postgres:16, not postgres:16)"' "postgres:16" 'CID="$(docker create postgres:16)"'

# Round 5: an option word, a list-valued expansion or a flag cluster before the image must not hide it.
script_ fail 'image-boot-smoke shape: ${EX[@]+"${EX[@]}"} "$@" <literal image>' "ghcr.io/restact/restactd:latest" 'docker run --rm ${EX[@]+"${EX[@]}"} "$@" ghcr.io/restact/restactd:latest --version'
script_ fail 'docker run "${args[@]}" postgres:16'          "postgres:16" 'docker run "${args[@]}" postgres:16 true'
script_ fail 'docker run --rm "$@" alpine:3'                "alpine:3"    'docker run --rm "$@" alpine:3'
script_ fail 'docker run --rm ${PLATFORM:+--platform "$PLATFORM"} rust:1' "rust:1" 'docker run --rm ${PLATFORM:+--platform "$PLATFORM"} rust:1 true'
script_ fail 'docker run -e A=1 ${GPU:+--gpus all} alpine:3' "alpine:3"   'docker run --rm -e A=1 ${GPU:+--gpus all} alpine:3'
script_ fail 'docker run -dp "$PG_PORT:5432" postgres:16'   "postgres:16" 'docker run -dp "$PG_PORT:5432" postgres:16'
script_ fail 'docker run -dv "$PWD:/src" alpine:3 ls'       "alpine:3"    'docker run -dv "$PWD:/src" alpine:3 ls'
script_ fail 'docker run -itv "$PWD:/w" alpine:3 sh'        "alpine:3"    'docker run -itv "$PWD:/w" alpine:3 sh'
script_ fail 'docker run --dns-opt "$O" alpine:3'           "alpine:3"    'docker run --dns-opt "$O" alpine:3'
script_ pass 'docker run -dp 5432:5432 <pinned>'            ""            "docker run -dp 5432:5432 postgres:16@$DG"
script_ pass 'docker run --rm "${args[@]}" "$IMG" true'     ""            'docker run --rm "${args[@]}" "$IMG" true'
# Makefile recipe prefixes (-, @) are not part of the word `docker`.
mkf_() { mk; printf '%s\n' "$4" > "$D/Makefile"; run "$D"; verdict "$1" "$2" "$3"; }
mkf_ fail 'Makefile -docker pull'    "alpine:3" "$(printf 'x:\n\t-docker pull alpine:3')"
mkf_ fail 'Makefile @docker pull'    "alpine:3" "$(printf 'x:\n\t@docker pull alpine:3')"
mkf_ fail 'Makefile -@docker pull'   "alpine:3" "$(printf 'x:\n\t-@docker pull alpine:3')"
mkf_ fail 'Makefile @-docker pull'   "alpine:3" "$(printf 'x:\n\t@-docker pull alpine:3')"
mkf_ pass 'Makefile -docker rm -f'   ""         "$(printf 'x:\n\t-docker rm -f c')"
script_ pass 'nvidia-docker run is not docker' "" 'nvidia-docker run alpine:3'
# A YAML-folded or quoted run: is the command after YAML joins or unquotes it.
wf_ fail 'run: >- folded docker run'  "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: >-\n          docker run --rm\n          postgres:16 true')"
wf_ fail 'run: > folded docker run'   "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: >\n          docker run --rm\n          postgres:16 true')"
wf_ fail 'double-quoted multi-line run:' "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: "docker run --rm\n          postgres:16 true"')"
wf_ fail 'plain multi-line run:'      "postgres:16" "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker run --rm\n          postgres:16 true')"
wf_ pass 'run: >- with a pinned image' "" "$(printf 'jobs:\n  j:\n    steps:\n      - run: >-\n          docker run --rm\n          postgres:16@%s true' "$DG")"
wf_ pass 'run: >- carrying the marker' "" "$(printf 'jobs:\n  j:\n    steps:\n      - run: >-\n          docker run --rm # image-pin: local\n          postgres:16 true')"
# A backtick closes a substitution: the old rstrip(")") reported `postgres:16@dg` with its backtick.
script_ pass 'X=`docker create <pinned>` (backtick after the image)' "" "X=\`docker create postgres:16@$DG\`"
wf_ fail "single-quoted run: with '' escapes" "postgres:16" "$(printf "jobs:\n  j:\n    steps:\n      - run: 'docker run --rm -e ''MSG=hi \$USER'' postgres:16 true'")"
wf_ pass 'plain multi-line run: whose last line carries the marker' "" "$(printf 'jobs:\n  j:\n    steps:\n      - run: docker build -t restactd:ci . &&\n          docker run --rm restactd:ci true # image-pin: local')"
mk; mkdir -p "$D/.github/workflows" "$D/tools/act"; printf 'name: x\nruns:\n  using: composite\n  steps:\n    - shell: bash\n      run: >-\n        docker run --rm\n        postgres:16 true\n' > "$D/tools/act/action.yml"
printf 'jobs:\n  j:\n    steps:\n      - uses: ./tools/act\n' > "$D/.github/workflows/ci.yml"; run "$D"
verdict fail "a folded run: in a local action reached by uses: ./tools/act" "postgres:16"

# Tracked images (restact#1077): with a .github/dependabot.yml, every image ref must carry a tag and
# digest that a Dependabot-watched file (a docker or docker-compose entry's directory) also carries.
DG3="sha256:$(printf 'c%.0s' $(seq 64))"
dbot() { # D, then the docker entry's directories as a YAML flow list
  mkdir -p "$1/.github" "$1/scripts/ci/image-pins"
  printf 'version: 2\nupdates:\n  - package-ecosystem: "docker"\n    directories: %s\n  - package-ecosystem: "docker-compose"\n    directory: "/"\n' "$2" > "$1/.github/dependabot.yml"
}
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM moby/buildkit:v0.34.1@%s AS buildkit\n' "$DG" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/stage.sh"; run "$D"
verdict pass "tracked: a script copy matches the tracker" ""
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM moby/buildkit:v0.34.1@%s AS buildkit\n' "$DG" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG3" > "$D/scripts/stage.sh"; run "$D"
verdict fail "tracked: a copy with the tracker's tag but another digest" "moby/buildkit:v0.34.1"
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM moby/buildkit:v0.35.0@%s AS buildkit\n' "$DG3" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/stage.sh"; run "$D"
verdict fail "tracked: the tracker's tag bumped, a copy left on the old tag" "moby/buildkit:v0.34.1"
mk; dbot "$D" '["/"]'
printf 'services:\n  s:\n    image: postgres:17@%s\n' "$DG3" > "$D/docker-compose.postgres.yml"
mkdir -p "$D/.github/workflows"; printf 'jobs:\n  j:\n    services:\n      pg:\n        image: postgres:16@%s\n' "$DG" > "$D/.github/workflows/ci.yml"; run "$D"
verdict fail "tracked: compose tag bumped, a workflow services copy left behind" "postgres:16"
mk; dbot "$D" '["/"]'
printf 'SKOPEO=x\ndocker run --rm quay.io/skopeo/stable:v1.22.3@%s copy a b\n' "$DG" > "$D/scripts/push.sh"; run "$D"
verdict fail "tracked: an image no Dependabot-watched file carries" "quay.io/skopeo/stable:v1.22.3"
mk; dbot "$D" '["/"]'
printf 'FROM moby/buildkit:v0.34.1@%s AS buildkit\n' "$DG" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/stage.sh"; run "$D"
verdict fail "tracked: a tracker in a directory dependabot.yml does not list watches nothing" "moby/buildkit:v0.34.1"
mk; dbot "$D" '["/"]'
printf 'FROM gcr.io/distroless/cc:nonroot@%s AS a\nFROM gcr.io/distroless/cc:debug-nonroot@%s AS b\n' "$DG" "$DG3" > "$D/Dockerfile"
printf 'docker pull gcr.io/distroless/cc:debug-nonroot@%s\n' "$DG3" > "$D/scripts/pull.sh"; run "$D"
verdict pass "tracked: two tracked tags of one image, a copy of either" ""
mk; printf 'docker pull quay.io/skopeo/stable:v1.22.3@%s\n' "$DG" > "$D/scripts/pull.sh"; run "$D"
verdict pass "no dependabot.yml: the tracking rule is off" ""
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM quay.io/skopeo/stable:v1.22.3@%s AS skopeo\n' "$DG" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'SKOPEO=quay.io/skopeo/stable:v1.22.2@%s\n' "$DG3" > "$D/scripts/push.sh"; run "$D"
verdict fail "tracked: a pin held in an ordinary variable is checked too" "quay.io/skopeo/stable:v1.22.2"
mk; printf 'SKOPEO=quay.io/skopeo/stable@%s\n' "$DG" > "$D/scripts/push.sh"; run "$D"
verdict fail "a digest-only ref in an ordinary variable has no tag" "quay.io/skopeo/stable@"
trk() { # D: a tracker carrying buildkit v0.35.0 with digest DG3, watched
  dbot "$1" '["/", "/scripts/ci/image-pins"]'
  printf 'FROM moby/buildkit:v0.35.0@%s AS buildkit\n' "$DG3" > "$1/scripts/ci/image-pins/Dockerfile"
}
mk; trk "$D"; printf 'export BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a stale copy in an exported _IMAGE variable" "moby/buildkit:v0.34.1"
mk; trk "$D"; printf 'build_image=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a stale copy in a lower-case image= variable" "moby/buildkit:v0.34.1"
mk; trk "$D"; printf 'docker run --rm moby/buildkit:v0.35.0@%s sh -c "docker pull moby/buildkit:v0.34.1@%s"\n' "$DG3" "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a stale second image on a docker run line" "moby/buildkit:v0.34.1"
mk; trk "$D"; printf 'B="${B:-moby/buildkit:v0.34.1@%s}"\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a stale copy as a \${VAR:-default}" "moby/buildkit:v0.34.1"
mk; trk "$D"; printf 'R=reg.example:5000/tool:1.0@%s\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a registry with a port is read whole" "reg.example:5000/tool:1.0"
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM scratch AS x\nCOPY --from=moby/buildkit:v0.34.1@%s /a /a\n' "$DG" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: only FROM lines track (Dependabot does not bump COPY --from=)" "moby/buildkit:v0.34.1"
mk; dbot "$D" '["/", "/scripts/ci/*"]'; mkdir -p "$D/scripts/ci/image-pins/deep"
printf 'FROM moby/buildkit:v0.34.1@%s AS buildkit\n' "$DG" > "$D/scripts/ci/image-pins/deep/Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a directory glob's * does not cross /" "moby/buildkit:v0.34.1"
fix() { OUT="$("$guard" --fix "$1" 2>&1)"; RC=$?; }
# GitHub refuses a Dependabot docker PR that writes under .github/, so a docker or docker-compose entry
# watching a directory there is a violation whatever else is true of the tree.
ghdir() { # D, ecosystem, directories (YAML flow list)
  mkdir -p "$1/.github/image-pins"
  printf 'version: 2\nupdates:\n  - package-ecosystem: "docker"\n    directory: "/"\n  - package-ecosystem: "%s"\n    directories: %s\n' "$2" "$3" > "$1/.github/dependabot.yml"
  printf 'FROM moby/buildkit:v0.34.1@%s AS buildkit\n' "$DG" > "$1/.github/image-pins/Dockerfile"
}
mk; ghdir "$D" docker '["/.github/image-pins"]'; run "$D"
verdict fail "dependabot: a docker entry under /.github is refused" "GitHub refuses"
mk; ghdir "$D" docker '["/.github/*"]'; run "$D"
verdict fail "dependabot: a docker entry with a /.github/* glob is refused" "GitHub refuses"
mk; ghdir "$D" docker-compose '["/.github/image-pins"]'; run "$D"
verdict fail "dependabot: a docker-compose entry under /.github is refused" "GitHub refuses"
mk; ghdir "$D" docker-compose '["/.github/*"]'; run "$D"
verdict fail "dependabot: a docker-compose entry with a /.github/* glob is refused" "GitHub refuses"
mk; ghdir "$D" docker '["/.github"]'; run "$D"
verdict fail "dependabot: a docker entry on /.github itself is refused" "GitHub refuses"
mk; mkdir -p "$D/.github"; printf 'version: 2\nupdates:\n  - package-ecosystem: "github-actions"\n    directory: "/.github"\n  - package-ecosystem: "docker"\n    directory: "/"\n' > "$D/.github/dependabot.yml"; run "$D"
verdict pass "dependabot: a github-actions entry under /.github is fine" ""

# An -immutable tag is a tag like any other: quay.io never overwrites it, so Dependabot's bump of the
# tracker is a real tag-and-digest change.
IMM="quay.io/skopeo/stable:v1.25.1-immutable@$DG"
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM %s AS skopeo\n' "$IMM" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'SKOPEO=%s\n' "$IMM" > "$D/scripts/push.sh"; run "$D"
verdict pass "tracked: an -immutable tag, tracker and a script copy agree" ""
mk; dbot "$D" '["/", "/scripts/ci/image-pins"]'
printf 'FROM %s AS skopeo\n' "$IMM" > "$D/scripts/ci/image-pins/Dockerfile"
printf 'SKOPEO=quay.io/skopeo/stable:v1.22.3-immutable@%s\n' "$DG3" > "$D/scripts/push.sh"; run "$D"
verdict fail "tracked: a stale -immutable copy fails" "quay.io/skopeo/stable:v1.22.3-immutable"
fix "$D"; verdict pass "fix: a stale script copy is rewritten to the tracked -immutable tag" ""
grep -qF "$IMM" "$D/scripts/push.sh" && ok "fix: the script now carries the -immutable tag and digest" || bad "fix: push.sh is $(cat "$D/scripts/push.sh")"

mk; trk "$D"; mkdir -p "$D/docs"; printf 'Run `docker run moby/buildkit:v0.34.1@%s` or `docker run restactd`.\n' "$DG" > "$D/docs/x.md"; run "$D"
verdict fail "tracked: a stale pinned copy in docs (unpinned doc examples are not refs)" "docs/x.md:1: moby/buildkit:v0.34.1"
mk; trk "$D"; mkdir -p "$D/docs"; printf 'Run `docker run restactd` or `docker pull moby/buildkit`.\n' > "$D/docs/x.md"; run "$D"
verdict pass "docs: unpinned example commands are prose" ""
mk; trk "$D"; printf 'BUILDKIT_IMAGE=${REG}/moby/buildkit:v0.35.0@%s\ndocker run "$(MIRROR)/x:1@%s"\nX=img:${TAG}@%s\n' "$DG3" "$DG" "$DG" > "$D/scripts/s.sh"; run "$D"
verdict pass "tracked: a ref built from a variable (registry, tag) stays exempt" ""
mk; trk "$D"; printf 'B="${B-moby/buildkit:v0.34.1@%s}"\n' "$DG" > "$D/scripts/s.sh"; run "$D"
verdict fail "tracked: a stale copy as a \${VAR-default} is named whole" "scripts/s.sh:1: moby/buildkit:v0.34.1 is"
mk; trk "$D"; mkdir -p "$D/docs"; printf 'cosign verify ghcr.io/x/y@%s\nsee https://example.test/x:1@%s\n' "$DG" "$DG" > "$D/docs/x.md"; run "$D"
verdict pass "docs: a digest-only ref or a URL is prose, not a copy" ""
mk; mkdir -p "$D/.github"; printf 'version: 2\nupdates:\n  - "docker"\n' > "$D/.github/dependabot.yml"; run "$D"
verdict fail "tracked: a malformed dependabot.yml fails with a message" "dependabot.yml"

# --fix (restact#1077): rewrite every stale copy from the ref Dependabot bumps, then re-check.
sum_() { (cd "$1" && find . -type f ! -path './.github/dependabot.yml' -exec sha256sum {} + | sort | sha256sum); }
mk; trk "$D"; mkdir -p "$D/.github/workflows" "$D/docs"
printf 'services:\n  pg:\n    image: postgres:17@%s\n' "$DG3" > "$D/docker-compose.postgres.yml"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\nB="${B:-moby/buildkit:v0.34.1@%s}"\ndocker run --rm postgres:16@%s\n' "$DG" "$DG" "$DG" > "$D/scripts/s.sh"
printf 'jobs:\n  j:\n    services:\n      pg:\n        image: postgres:16@%s\n    steps:\n      - uses: docker/setup-buildx-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f\n        with:\n          driver-opts: image=moby/buildkit:v0.34.1@%s\n' "$DG" "$DG" > "$D/.github/workflows/ci.yml"
printf 'X_IMAGE ?= moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/Makefile"
printf 'Run `docker run postgres:16@%s`.\n' "$DG" > "$D/docs/x.md"
run "$D"; verdict fail "fix: before, the stale copies fail" "postgres:16"
fix "$D"; verdict pass "fix: a tag-and-digest bump is synced to every copy" ""
grep -rqF 'v0.34.1' "$D" && bad "fix: an old buildkit tag is left: $(grep -rlF v0.34.1 "$D" | tr '\n' ' ')" || ok "fix: no old buildkit tag is left"
grep -qF "\${B:-moby/buildkit:v0.35.0@$DG3}" "$D/scripts/s.sh" && ok "fix: a \${VAR:-default} keeps its shape" || bad "fix: \${VAR:-default} rewritten wrongly: $(sed -n 2p "$D/scripts/s.sh")"
run "$D"; verdict pass "fix: the guard is green afterwards" ""
h1="$(sum_ "$D")"; fix "$D"; h2="$(sum_ "$D")"
[ "$RC" -eq 0 ] && [ "$h1" = "$h2" ] && ok "fix: a second run changes nothing" || bad "fix: not idempotent (rc=$RC)"
mk; trk "$D"; printf 'BUILDKIT_IMAGE=moby/buildkit:v0.35.0@%s\n' "$DG" > "$D/scripts/s.sh"; fix "$D"
verdict pass "fix: a copy on the tracked tag with another digest gets the tracked digest" ""
mk; dbot "$D" '["/"]'
printf 'FROM gcr.io/distroless/cc:nonroot@%s AS a\nFROM gcr.io/distroless/cc:debug-nonroot@%s AS b\n' "$DG" "$DG3" > "$D/Dockerfile"
printf 'docker pull gcr.io/distroless/cc:latest@%s\n' "$DG" > "$D/scripts/s.sh"; fix "$D"
verdict fail "fix: a copy whose tag matches none of several tracked tags is left for a person" "gcr.io/distroless/cc:latest"
mk; dbot "$D" '["/"]'; printf 'docker pull quay.io/skopeo/stable:v1.22.3@%s\n' "$DG" > "$D/scripts/s.sh"; fix "$D"
verdict fail "fix: an untracked image is left for a person" "quay.io/skopeo/stable:v1.22.3"
mk; trk "$D"; mkdir -p "$D/docs" "$D/.github/workflows"
printf 'Pinned to moby/buildkit:v0.34.1@%s.\n' "$DG" > "$D/docs/x.md"
printf 'jobs:\n  j:\n    steps:\n      - uses: docker://moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/.github/workflows/w.yml"
printf 'B=moby/buildkit:v0.34.1@%s\r\nC=1\r\n' "$DG" > "$D/scripts/crlf.sh"
fix "$D"; verdict pass "fix: a ref before a period, after docker://, and in a CRLF file" ""
grep -q $'\r$' "$D/scripts/crlf.sh" && ok "fix: CRLF line endings are kept" || bad "fix: CRLF line endings were lost"
mk; trk "$D"; printf 'ARG V=v0.34.1\nFROM scratch AS s\nFROM moby/buildkit:${V}@%s AS b\n' "$DG" > "$D/Dockerfile.tool"; fix "$D"
verdict fail "fix: a ref with no literal copy is left for a person, not reported synced" "left for a person"
printf '%s' "$OUT" | grep -q 'Dockerfile.tool: moby/buildkit:v0.34.1 ->' && bad "fix: claimed a rewrite it did not make" || ok "fix: claims no rewrite it did not make"
mk; dbot "$D" '["/", "/release"]'; mkdir -p "$D/release"
printf 'FROM moby/buildkit:v0.35.0@%s AS a\n' "$DG" > "$D/Dockerfile"; printf 'FROM moby/buildkit:v0.35.0@%s AS a\n' "$DG3" > "$D/release/b.Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/s.sh"; fix "$D"
grep -qF 'v0.34.1' "$D/scripts/s.sh" && ok "fix: two tracked digests for one tag (mid-bump) is ambiguous, left alone" || bad "fix: picked one of two tracked digests"
mk; trk "$D"; printf 'X=moby/buildkit:v0.34.1@%s # image-pin: local\nY=moby/buildkit:v0.34.1@%s\n' "$DG" "$DG" > "$D/scripts/s.sh"; "$guard" "$D" --fix >/dev/null 2>&1
[ "$(grep -c 'v0.34.1' "$D/scripts/s.sh")" = 1 ] && ok "fix: --fix after ROOT works, and an image-pin: local line is left alone" || bad "fix: $(tr '\n' '|' < "$D/scripts/s.sh")"

# A list of images (a matrix axis) is checked item by item; a value the parsed walk cannot check is left to the
# line scan.
mx_() { # want label needle text-under-matrix
  wf_ "$1" "$2" "$3" "$(printf 'jobs:\n  j:\n    strategy:\n      matrix:\n%s' "$4")"; }
mx_ fail "image: flow list"                      "postgres:15" '        image: [postgres:16, postgres:15]'
mx_ fail "image: flow list of quoted items"      "alpine:3"    "        image: [\"redis:7\", 'alpine:3']"
mx_ fail "image: multi-line flow list"           "ci.yml:7: busybox:1" "$(printf '        image: [\n          postgres:16@%s,\n          busybox:1\n        ]' "$DG")"
mx_ fail "container: flow list"                  "node:20"     '        container: [node:20]'
mx_ fail "image: block list"                     "ci.yml:6: postgres:16" "$(printf '        image:\n          - postgres:16')"
mx_ fail "image: list, only the second item unpinned" "ci.yml:5: busybox:1" "        image: [postgres:16@$DG, busybox:1]"
mx_ pass "image: fully pinned flow list"         ""            "        image: [postgres:16@$DG, redis:7@$DG]"
mx_ pass "image: fully pinned multi-line list"   ""            "$(printf '        image: [\n          postgres:16@%s\n        ]' "$DG")"
mx_ pass "image: list item with the local mark"  ""            "$(printf '        image:\n          - restactd:ci # image-pin: local\n          - postgres:16@%s' "$DG")"
mx_ fail "image: a list inside the list"         "ci.yml:5:"   '        image: [[postgres:16]]'
mx_ fail "image: a mapping inside the list"      "ci.yml:5:"   '        image: [{name: postgres:16}]'
ml_() { # want label needle matrix-value, all on one line
  wf_ "$1" "$2" "$3" "$(printf 'jobs:\n  j:\n    strategy:\n      matrix: %s' "$4")"; }
ml_ fail "image: a one-line mapping value"       "ci.yml:4:"   '{image: {name: postgres:16}}'
ml_ fail "image: a nested list beside a pinned container" "ci.yml:4:" "{image: [[postgres:16]], container: node:20@$DG}"
ml_ fail "image: a nested list beside a pinned image" "ci.yml:4:" "{include: [{image: postgres:16@$DG}, {image: [[redis:7]]}]}"
mx_ pass "image: an empty list"                  ""            '        image: []'
ml_ pass "image: one-line pinned refs"           ""            "{include: [{image: postgres:16@$DG}, {container: {image: node:20@$DG}}]}"
wf_ pass "container: a block mapping with an aliased pinned image" "" "$(printf 'x: &img postgres:16@%s\njobs:\n  j:\n    container:\n      image: *img' "$DG")"

# The real tree.
run "$root"
[ "$RC" -eq 0 ] && ok "this repository: every external image ref is tag+digest" \
  || bad "this repository has unpinned image refs ($(printf '%s' "$OUT" | grep -c .) output lines)"
[ -f "$root/scripts/ci/image-pins/Dockerfile" ] && [ ! -e "$root/.github/image-pins" ] \
  && ok "this repository: the tracker lives in scripts/ci/image-pins, not under .github/" \
  || bad "this repository: the tracker must be scripts/ci/image-pins/Dockerfile and .github/image-pins must be gone"

exit "$fail"
