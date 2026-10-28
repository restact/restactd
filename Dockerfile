# syntax=docker/dockerfile:1.7
#
# REST:ACT host image. Multi-stage:
#   builder  — rust:<mise.toml's Rust pin>-bookworm: native host binary + the wasm verb guests / the
#              shared JS & Python runner components (cargo-component).
#   runtime  — debian:bookworm-slim: same glibc as the builder, non-root, with
#              the repo layout reproduced under /app so the host's relative
#              default paths (RESTACT_*_WASM, site/, docs/) resolve, and the
#              built-in static site + same-origin repo_doc routes resolve when
#              an operator opts in with `-e RESTACT_BUILTIN_SITE=1` (ADR-0106
#              — the image does NOT set this itself; off is the binary's own
#              default).
#              The example content (demo verbs, JS/Python examples, docs
#              objects, renderers) is off as well: set `-e RESTACT_EXAMPLES=1`
#              to seed it (ADR-0132). The scripting runners register either way.
#
# The two language tiers are optional (ADR-0024 JS / ADR-0025 Python). They are
# ON by default; `--build-arg WITH_JS=false` / `--build-arg WITH_PY=false`
# produce a lighter image whose host simply starts without that tier (bootstrap
# is best-effort — a missing runner wasm is skipped, not fatal).

# ---- Builder: native host (glibc) + wasm guests via cargo-component ----------
FROM rust:1.99.1-bookworm@sha256:e9da6f6c3ed5095fd5d33bf7cdf309830a178a8147888f1b2f76d5769bd9306c AS builder
ARG WITH_JS=true
ARG WITH_PY=true

# clang/llvm + curl/xz: the JS runner's rquickjs `bundled` build downloads a
# WASI SDK and compiles QuickJS from C.
RUN apt-get update && apt-get install -y --no-install-recommends \
        clang \
        llvm \
        curl \
        xz-utils \
        pkg-config \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# The toolchain pins wasm32-wasip2; the Rust example verbs + demo emit
# wasm32-wasip1. Add both explicitly so a clean image never races on an
# implicit target-std fetch.
RUN rustup target add wasm32-wasip2 wasm32-wasip1

# cargo-component builds every wasm component (verbs + the two runners). Pinned to the
# version CI installs (`tool: cargo-component@...` in ci.yml, which scripts/bootstrap.sh reads);
# bump the two together.
RUN cargo install cargo-component --locked --version 0.21.1

WORKDIR /src
COPY . .

# Each step copies its artifact OUT of the BuildKit cache mount before the mount
# is unmounted — cache-mount contents do not persist into the image layer.
#
# Step order matters for layer sharing: the wasm guests/runners (1–4) do not
# depend on WITH_PG, and the host build (5) does — keeping it LAST lets the
# default and -pg image variants share every expensive wasm layer (notably the
# JS runner's WASI-SDK download + QuickJS C compile) and diverge only on the
# final cargo build.

# 1) demo guest — gates demo:run / demo:other (also built by build-examples.sh).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    (cd examples/demo && cargo component build --release) && \
    mkdir -p /out/examples/demo/target/wasm32-wasip1/release && \
    cp examples/demo/target/wasm32-wasip1/release/demo.wasm \
       /out/examples/demo/target/wasm32-wasip1/release/

# 2) Rust example verbs. render-html gates the docs bootstrap; the rest are
#    demo verbs. cargo-component emits underscore-named wasm (render-html ->
#    render_html.wasm) which is exactly what the host's defaults expect.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    bash scripts/build-examples.sh && \
    for ex in render-html render-pdf obj-probe word-count summarize; do \
      wasm="$(echo "$ex" | tr '-' '_')" && \
      mkdir -p /out/examples/$ex/target/wasm32-wasip1/release && \
      cp examples/$ex/target/wasm32-wasip1/release/$wasm.wasm \
         /out/examples/$ex/target/wasm32-wasip1/release/ ; \
    done

# 3) JS runner (heavy: WASI SDK download + QuickJS C compile). ADR-0024.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    if [ "$WITH_JS" = "true" ]; then \
      bash scripts/build-js-runner.sh && \
      mkdir -p /out/examples/js-runner/target/wasm32-wasip2/release && \
      cp examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm \
         /out/examples/js-runner/target/wasm32-wasip2/release/ ; \
    fi

# 4) Python runner (pure Rust; fetches the pinned monty crate from crates.io). ADR-0025.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    if [ "$WITH_PY" = "true" ]; then \
      bash scripts/build-py-runner.sh && \
      mkdir -p /out/examples/py-runner/target/wasm32-wasip2/release && \
      cp examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm \
         /out/examples/py-runner/target/wasm32-wasip2/release/ ; \
    fi

# 5) Native host binary (the shipped artifact) — LAST, because it is the only
# step that varies with WITH_PG / WITH_OPENBAO (see the layer-sharing note above).
# `WITH_PG=true` compiles the optional PostgreSQL active-active backend
# (ADR-0050); `WITH_OPENBAO=true` compiles the optional OpenBao secrets backend
# (ADR-0087 D2, tranche b). Both default off — the default build is unchanged.
ARG WITH_PG=false
ARG WITH_OPENBAO=false
# The commit `restactd --version` reports (restact#478). .dockerignore excludes .git, so the
# build cannot read it; pass --build-arg RESTACT_BUILD_COMMIT=<sha>. Empty reports `unknown`.
ARG RESTACT_BUILD_COMMIT=
# The version `restactd --version` reports. Set it to the release tag without its `v`; the build
# fails when it differs from the crate version (restact#523). Empty reports `dev`.
ARG RESTACT_RELEASE_VERSION=
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    RESTACT_RELEASE_VERSION="$RESTACT_RELEASE_VERSION" cargo build -p restactd --release \
      $([ "$WITH_PG" = true ] && echo --features postgres) \
      $([ "$WITH_OPENBAO" = true ] && echo --features openbao) && \
    cp target/release/restactd /restactd

# ---- Runtime: debian:bookworm-slim (same glibc as the builder) ---------------
FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS runtime

# ca-certificates for outbound TLS. The HEALTHCHECK below is restactd itself, so the image
# carries no curl.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Non-root runtime user. /data (the durable store) is chowned to it; the
# process-isolation worker re-exec inherits the same uid.
RUN useradd --system --uid 10001 --create-home --home-dir /home/restact restact

WORKDIR /app

COPY --from=builder /restactd        /usr/local/bin/restactd

# wasm artifacts at their natural relative paths so the host's default
# RESTACT_*_WASM paths resolve with cwd=/app.
COPY --from=builder /out/examples        /app/examples

# The built-in static site + the read-only repo docs it serves same-origin
# (repo_doc SAFE list: spec, openapi, examples, conformance, wit, docs) — both
# OFF by default (ADR-0106); an operator turns them on with
# `-e RESTACT_BUILTIN_SITE=1`. Copied unconditionally: site/examples also
# feeds the example-verb bootstrap, which runs only with RESTACT_EXAMPLES=1.
COPY --from=builder /src/site            /app/site
COPY --from=builder /src/docs            /app/docs
COPY --from=builder /src/spec            /app/spec
COPY --from=builder /src/openapi         /app/openapi
COPY --from=builder /src/wit             /app/wit
COPY --from=builder /src/conformance     /app/conformance

# Make the copied tree world-readable: cargo-component emits some wasip1
# component artifacts mode 0600, which the non-root runtime user can't read
# (and an unreadable render_html.wasm silently skips the docs bootstrap).
RUN chmod -R a+rX /app && \
    mkdir -p /data && chown restact:restact /data
VOLUME ["/data"]

USER restact

# Expose beyond localhost (the host defaults to 127.0.0.1, unreachable from
# outside the container) and persist to the /data volume by default.
ENV RESTACT_BIND=0.0.0.0:8080 \
    RESTACT_DATA_DIR=/data \
    RUST_BACKTRACE=1
# The image binds 0.0.0.0 but answers only to loopback Host names until this is
# overridden with the names clients use (ADR-0117 D2).
ENV RESTACT_ALLOWED_HOSTS=localhost
# Process isolation (ADR-0019) is OFF by default. Enable per-request worker
# isolation with: docker run -e RESTACT_ISOLATION=process ...
# (RESTACT_DATA_DIR is already set; it re-execs /usr/local/bin/restactd).

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=40s --retries=3 \
    CMD ["restactd", "healthcheck"]

# cwd stays /app (WORKDIR) so relative default paths resolve, and repo_doc
# resolves when RESTACT_BUILTIN_SITE=1 is set (ADR-0106).
ENTRYPOINT ["restactd"]
