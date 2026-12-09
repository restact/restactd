# REST:ACT host image. Multi-stage:
#   runners  — rust:<mise.toml's Rust pin>-trixie: the JS & Python runner components, built by
#              scripts/release/runners-inner.sh exactly as the release builds them (restact#795).
#   builder  — the same Rust image: native host binary + the Rust wasm verb guests (cargo-component).
#   runtime  — gcr.io/distroless/cc-debian13:nonroot: same glibc (Debian 13) as the builder, no
#              shell and no package manager, uid/gid 65532, with
#              the repo layout reproduced under /app so the host's relative
#              default paths (RESTACT_*_WASM, site/, docs/) resolve, and the
#              built-in static site + same-origin repo_doc routes resolve when
#              an operator opts in with `-e RESTACT_BUILTIN_SITE=1` (ADR-0106
#              — the image does NOT set this itself; off is the binary's own
#              default).
#              The example content (demo verbs, JS/Python examples, docs
#              objects, renderers) is off as well: set
#              `-e RESTACT_SEED_DIRS=/app/examples:/app/site/examples:/app/docs`
#              to seed it (ADR-0193). The scripting runners register either way.
#
# The two language tiers are optional (ADR-0024 JS / ADR-0025 Python). They are
# ON by default; `--build-arg WITH_JS=false` / `--build-arg WITH_PY=false` (exactly `true` or `false`)
# produce a lighter image whose host simply starts without that tier (bootstrap
# is best-effort — a missing runner wasm is skipped, not fatal).

ARG RUNTIME_BASE=runtime-base
ARG WITH_JS=true
ARG WITH_PY=true

# The runtime bases are literal FROM lines so Dependabot sees and refreshes their digests.
# runtime-debug-base (busybox) is used only when `make docker-build-debug` passes
# RUNTIME_BASE=runtime-debug-base; BuildKit skips it in every other build.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea AS runtime-base
FROM gcr.io/distroless/cc-debian13:debug-nonroot@sha256:05f88e288b11f6194f6f962387816daf3e8f7f2436c7a3a405695585fa8d948b AS runtime-debug-base

# ---- Runners: the JS (ADR-0024) and Python (ADR-0025) runner components -------
# Built exactly as the release builds them (restact#795): scripts/release/runners-inner.sh, the script
# release/build.Dockerfile's `runners` stage runs, with release/versions.env's pins (cargo-component, and a WASI
# SDK checked against its sha256), the same Rust image and the same /src path, so these are the release bytes.
# linux/amd64 as in the release: the pinned WASI SDK is the x86_64 build, and the output is wasm either way.
FROM --platform=linux/amd64 rust:1.99.1-trixie@sha256:8a4e90c7946b74626488b1446f712c0fe0ed1a596cbd3d871684bc9c5433ae07 AS runners
COPY release/versions.env scripts/release/runners-inner.sh /opt/runners/
RUN bash /opt/runners/runners-inner.sh toolchain
ENV WASI_SDK=/opt/wasi-sdk
WORKDIR /src
COPY wit ./wit
COPY examples/js-runner ./examples/js-runner
COPY examples/py-runner ./examples/py-runner
RUN bash /opt/runners/runners-inner.sh build /out

# WITH_JS / WITH_PY pick one of these per tier and take exactly `true` or `false` (another value names a stage that
# does not exist, and the build fails). A tier that is off copies nothing; with both off BuildKit never builds the
# runners stage.
FROM scratch AS js-false
FROM scratch AS js-true
COPY --from=runners /out/js_runner.wasm /
FROM scratch AS py-false
FROM scratch AS py-true
COPY --from=runners /out/py_runner.wasm /
FROM js-${WITH_JS} AS js
FROM py-${WITH_PY} AS py

# ---- Builder: native host (glibc) + the Rust wasm guests via cargo-component ----
FROM rust:1.99.1-trixie@sha256:8a4e90c7946b74626488b1446f712c0fe0ed1a596cbd3d871684bc9c5433ae07 AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# The toolchain pins wasm32-wasip2; the Rust example verbs + demo emit
# wasm32-wasip1. Add both explicitly so a clean image never races on an
# implicit target-std fetch.
RUN rustup target add wasm32-wasip2 wasm32-wasip1

# cargo-component builds the Rust wasm components (the runners are built in their own stage above). Pinned to the
# version CI installs (`tool: cargo-component@...` in ci.yml, which scripts/bootstrap.sh reads);
# bump the two together.
RUN cargo install cargo-component --locked --version 0.21.1

WORKDIR /src
COPY . .

# Each step copies its artifact OUT of the BuildKit cache mount before the mount
# is unmounted — cache-mount contents do not persist into the image layer.
#
# Step order matters for layer sharing: the wasm guests (1–2) do not depend on
# WITH_PG, and the host build (3) does — keeping it LAST lets the default and -pg
# image variants share every wasm layer and diverge only on the final cargo
# build. The runners stage above does not depend on it either.

# 1) demo guest — gates demo:run / demo:other (also built by build-examples.sh).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    (cd examples/demo && cargo component build --release) && \
    mkdir -p /out/examples/demo/target/wasm32-wasip1/release && \
    cp examples/demo/target/wasm32-wasip1/release/demo.wasm \
       /out/examples/demo/target/wasm32-wasip1/release/

# 2) Rust example verbs. render-html is the docs renderer; the rest are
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

# 3) Native host binary (the shipped artifact) — LAST, because it is the only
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

# ---- Prep: the world-readable /out tree (the runners join it here) and the empty /data directory ----
# The runtime stage has no shell, so every chmod happens here. cargo-component emits some wasip1
# component artifacts mode 0600, which the non-root runtime user could not read. Seeding skips
# only a missing file; an unreadable one refuses boot, even in an optional entry.
FROM builder AS prep
# The tiers join through bind mounts, not `COPY --from=js /`: BuildKit reuses a COPY's cached result from an empty
# stage across stage choices, so a WITH_JS=false build after a default one would carry the runner (docker 29.9).
RUN --mount=type=bind,from=js,target=/tiers/js --mount=type=bind,from=py,target=/tiers/py \
    mkdir -p /out/examples/js-runner/target/wasm32-wasip2/release /out/examples/py-runner/target/wasm32-wasip2/release && \
    cp -a /tiers/js/. /out/examples/js-runner/target/wasm32-wasip2/release/ && \
    cp -a /tiers/py/. /out/examples/py-runner/target/wasm32-wasip2/release/
RUN cp examples/restact-seed.json /out/examples/restact-seed.json && \
    chmod -R a+rX /out /src/site /src/docs /src/openapi /src/wit /src/conformance && \
    chmod 0755 /restactd && \
    mkdir -p /prep/data /prep/doc && \
    cp LICENSE /prep/doc/LICENSE && \
    cp "release/notices/restactd-full-$(uname -m)-unknown-linux-gnu.txt" /prep/doc/THIRD-PARTY-LICENSES.txt && \
    chmod 0644 /prep/doc/LICENSE /prep/doc/THIRD-PARTY-LICENSES.txt

# ---- Runtime: distroless cc (Debian 13), non-root 65532 -----------------------
# Same glibc as the builder. CA roots are in the base; the HEALTHCHECK below is restactd itself.
FROM ${RUNTIME_BASE} AS runtime

WORKDIR /app

COPY --from=prep /restactd        /usr/local/bin/restactd

# wasm artifacts at their natural relative paths so the host's default
# RESTACT_*_WASM paths resolve with cwd=/app.
COPY --from=prep /out/examples        /app/examples

# The built-in static site + the read-only repo docs it links same-origin
# (openapi, examples, conformance, wit) — both OFF by default (ADR-0106); an
# operator turns them on with `-e RESTACT_BUILTIN_SITE=1`. docs/ and site/examples
# each carry a restact-seed.json bundle (examples/ gets its own copy in the prep
# stage); they are read only when RESTACT_SEED_DIRS names them. spec/ is left out:
# the site links nothing under it.
COPY --from=prep /src/site            /app/site
COPY --from=prep /src/docs            /app/docs
COPY --from=prep /src/openapi         /app/openapi
COPY --from=prep /src/wit             /app/wit
COPY --from=prep /src/conformance     /app/conformance

# The durable store, owned by the runtime user; the process-isolation worker re-exec inherits
# the same uid.
COPY --from=prep --chown=65532:65532 /prep/data /data
# The licence and the third-party notices; the full notices cover any WITH_PG / WITH_OPENBAO choice.
COPY --from=prep /prep/doc/ /usr/local/share/doc/restactd/
VOLUME ["/data"]

USER 65532:65532

# HOME is where the compile cache (~/.cache/restactd) lives.
ENV HOME=/home/nonroot \
    RESTACT_BIND=0.0.0.0:8080 \
    RESTACT_DATA_DIR=/data \
    RUST_BACKTRACE=1
# The image binds 0.0.0.0 but answers only to loopback Host names until this is
# overridden with the names clients use (ADR-0117 D2).
ENV RESTACT_ALLOWED_HOSTS=localhost
# The HEALTHCHECK probes this loopback listener, which a connection flood on 8080 cannot reach.
# `-e RESTACT_PROBE_BIND=off` turns it off (the check then probes RESTACT_BIND).
ENV RESTACT_PROBE_BIND=127.0.0.1:8081
# Process isolation (ADR-0019) is OFF by default. Enable per-request worker
# isolation with: docker run -e RESTACT_ISOLATION=process ...
# (RESTACT_DATA_DIR is already set; it re-execs /usr/local/bin/restactd).

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=40s --retries=3 \
    CMD ["restactd", "healthcheck"]

# cwd stays /app (WORKDIR) so relative default paths resolve, and repo_doc
# resolves when RESTACT_BUILTIN_SITE=1 is set (ADR-0106).
ENTRYPOINT ["restactd"]
