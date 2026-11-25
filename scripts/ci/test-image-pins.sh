#!/usr/bin/env bash
# Self-test for scripts/ci/check-image-pins.sh.
#
# Contract of the guard under test:
#   check-image-pins.sh [ROOT]     ROOT defaults to the repo root.
#   Scans, under ROOT: Dockerfile* (FROM), docker-compose*.yml / compose*.yml (image:),
#   .github/workflows/*.yml (image:), scripts/**/*.sh and Makefile (the image argument of `docker run`,
#   `docker pull`, and `*_IMAGE ?=`/`:=` assignments).
#   Every external image ref must be `name:tag@sha256:<64 hex>` (tag AND digest). Exempt: `scratch`, a
#   FROM naming an earlier stage, a ref containing `$` (a variable), and a line carrying the marker
#   `# image-pin: local` (an image built earlier in the same job).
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
mk; trk "$D"; printf 'FROM scratch AS s\nARG V=v0.34.1\nFROM moby/buildkit:${V}@%s AS b\n' "$DG" > "$D/Dockerfile.tool"; fix "$D"
verdict fail "fix: a ref with no literal copy is left for a person, not reported synced" "left for a person"
printf '%s' "$OUT" | grep -q 'Dockerfile.tool: moby/buildkit:v0.34.1 ->' && bad "fix: claimed a rewrite it did not make" || ok "fix: claims no rewrite it did not make"
mk; dbot "$D" '["/", "/release"]'; mkdir -p "$D/release"
printf 'FROM moby/buildkit:v0.35.0@%s AS a\n' "$DG" > "$D/Dockerfile"; printf 'FROM moby/buildkit:v0.35.0@%s AS a\n' "$DG3" > "$D/release/b.Dockerfile"
printf 'BUILDKIT_IMAGE=moby/buildkit:v0.34.1@%s\n' "$DG" > "$D/scripts/s.sh"; fix "$D"
grep -qF 'v0.34.1' "$D/scripts/s.sh" && ok "fix: two tracked digests for one tag (mid-bump) is ambiguous, left alone" || bad "fix: picked one of two tracked digests"
mk; trk "$D"; printf 'X=moby/buildkit:v0.34.1@%s # image-pin: local\nY=moby/buildkit:v0.34.1@%s\n' "$DG" "$DG" > "$D/scripts/s.sh"; "$guard" "$D" --fix >/dev/null 2>&1
[ "$(grep -c 'v0.34.1' "$D/scripts/s.sh")" = 1 ] && ok "fix: --fix after ROOT works, and an image-pin: local line is left alone" || bad "fix: $(tr '\n' '|' < "$D/scripts/s.sh")"

# The real tree.
run "$root"
[ "$RC" -eq 0 ] && ok "this repository: every external image ref is tag+digest" \
  || bad "this repository has unpinned image refs ($(printf '%s' "$OUT" | grep -c .) output lines)"
[ -f "$root/scripts/ci/image-pins/Dockerfile" ] && [ ! -e "$root/.github/image-pins" ] \
  && ok "this repository: the tracker lives in scripts/ci/image-pins, not under .github/" \
  || bad "this repository: the tracker must be scripts/ci/image-pins/Dockerfile and .github/image-pins must be gone"

exit "$fail"
