# Never built. Dependabot's docker entry (.github/dependabot.yml) watches this directory, so each
# FROM line below is how an image pinned only where Dependabot cannot look gets bump PRs (restact#1077).
# It sits outside .github/ because GitHub refuses a Dependabot docker PR that writes under it.
# check-image-pins.sh holds every copy in the tree to the tag AND digest here: a bump of this file
# fails CI's static job until the copies listed beside each line are updated in the same PR.

# .github/workflows/release.yml (setup-buildx driver-opts), scripts/release/stage-images.sh
FROM moby/buildkit:v0.35.0@sha256:aa632b921ef07411d2cb77292cd34213d4f7b384001d6fceef1e1f25bf9752bb AS buildkit
# scripts/release/push-images.sh, scripts/release/stage-images.sh; an -immutable tag because quay.io rebuilds the plain version tags daily
FROM quay.io/skopeo/stable:v1.25.1-immutable@sha256:497c4983a5dd1bfb85d953edabb534f6d34ddee7db19871d45a3f8eff0173281 AS skopeo
# Makefile (STRUCTURIZR_IMAGE, the C4 docs gate)
FROM structurizr/structurizr:2026.10.26@sha256:8aebde645a7cc8d3b9e1e774cd6d75a84ce45d74ae70eb783876182fe7db31a2 AS structurizr
# Makefile (PLAYWRIGHT_IMAGE, the docs site's Mermaid render); its version must also equal docs-site/pnpm-lock.yaml's playwright (make check-playwright-image-test)
FROM mcr.microsoft.com/playwright:v1.65.1-noble@sha256:1507cbfc550a63a6b7396791ca4f00df17beb56342d2447b3f106c306f525579 AS playwright
