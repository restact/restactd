# Never built. Dependabot's docker entry (.github/dependabot.yml) watches this directory, so each
# FROM line below is how an image pinned only where Dependabot cannot look gets bump PRs (restact#1077).
# check-image-pins.sh holds every copy in the tree to the tag AND digest here: a bump of this file
# fails CI's static job until the copies listed beside each line are updated in the same PR.

# .github/workflows/release.yml (setup-buildx driver-opts), scripts/release/stage-images.sh
FROM moby/buildkit:v0.34.1@sha256:99368f3e46177c6405b9740e4461d91cee004128daeecca78d4ceac50ec1da5c AS buildkit
# scripts/release/push-images.sh, scripts/release/stage-images.sh
FROM quay.io/skopeo/stable:v1.22.3@sha256:e946ec32d5b6243a3e8df383bad72b4e11bd0dfcf4690eed09b6378b4deba122 AS skopeo
# Makefile (STRUCTURIZR_IMAGE, the C4 docs gate)
FROM structurizr/structurizr:2026.06.28@sha256:251905a1a2d73195e84b784966babc71b329223fdbb25368261a9e3ba39041c4 AS structurizr
# Makefile (PLAYWRIGHT_IMAGE, the docs site's Mermaid render); its version must also equal docs-site/pnpm-lock.yaml's playwright (make check-playwright-image-test)
FROM mcr.microsoft.com/playwright:v1.64.1-noble@sha256:2f05f8a734509a7b3f26a912639488ee08f58a7b292d14d62271bcff9038768f AS playwright
