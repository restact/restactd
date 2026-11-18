# Release build container (restactd release cut, T5). The runner stages:
#   runners  - the two trusted runner components (QuickJS JS tier, monty Python tier) built from
#              pinned inputs: the Rust image by digest (the FROM line below), cargo-component and a
#              WASI SDK checked against a sha256 (release/versions.env). Dependencies are `--locked`; the
#              sources sit at the fixed path /src, so two builds give identical bytes.
#   wasm-runner - the WebAssembly runner pair (compiler and runtime builds), cargo on the same toolchain, each build with its declared memory maximum.
# The `linux-x86_64` and `linux-aarch64` stages are the toolchains for the Linux release binaries: manylinux_2_28 (glibc 2.28,
# so the binaries run on anything from RHEL 8 / Debian 10 up) with the Rust toolchain of the pinned rust image copied in (rustup's
# dist toolchain itself runs on glibc 2.17). Nothing compiles in the image: scripts/release/build-linux.sh runs the
# cargo builds in a container of it over a bind mount. `fixtures` builds the conformance wasm fixtures on top of `runners`.
# Build it with scripts/release/build-runners.sh (make release-runners), which passes versions.env
# as build args and --platform linux/amd64 (the runner wasm is always the x86_64 build; the aarch64 stage builds only host binaries, natively); the ARG defaults below mirror it (scripts/check-toolchain-pin.sh keeps them equal).
# The Rust image is a literal FROM so check-image-pins, check-toolchain-pin and Dependabot all see it.
FROM rust:1.99.1-trixie@sha256:09027f873d45b8ecd1dc86f1fa13b7a62b875c961f017a0e331267b350430137 AS runners
ARG CARGO_COMPONENT_VERSION=0.21.1
ARG WASI_SDK_VERSION=24.0
ARG WASI_SDK_SHA256_X86_64=c6c38aab56e5de88adf6c1ebc9c3ae8da72f88ec2b656fb024eda8d4167a0bc5

RUN rustup target add wasm32-wasip2
RUN cargo install cargo-component --locked --version "${CARGO_COMPONENT_VERSION}"

# The WASI SDK, verified before it is unpacked. WASI_SDK makes rquickjs-sys use it and never download.
RUN curl -fsSL -o /tmp/wasi-sdk.tar.gz \
        "https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-${WASI_SDK_VERSION%%.*}/wasi-sdk-${WASI_SDK_VERSION}-x86_64-linux.tar.gz" \
    && echo "${WASI_SDK_SHA256_X86_64}  /tmp/wasi-sdk.tar.gz" | sha256sum -c - \
    && mkdir /opt/wasi-sdk && tar -xzf /tmp/wasi-sdk.tar.gz -C /opt/wasi-sdk --strip-components 1 \
    && rm /tmp/wasi-sdk.tar.gz
ENV WASI_SDK=/opt/wasi-sdk

WORKDIR /src
COPY wit ./wit
COPY examples/js-runner ./examples/js-runner
COPY examples/py-runner ./examples/py-runner
# Build root (C and Rust) and CARGO_HOME mapped as scripts/build-js-runner.sh does, so these bytes match a local build.
RUN cd examples/js-runner && CFLAGS_wasm32_wasip2="-ffile-prefix-map=/src=." RUSTFLAGS="--remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/src=." cargo component build --locked --release --target wasm32-wasip2
RUN cd examples/py-runner && cargo component build --locked --release --target wasm32-wasip2
RUN mkdir /out \
    && cp examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm \
          examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm /out/ \
    && cd /out && sha256sum js_runner.wasm py_runner.wasm > SHA256SUMS

# Conformance fixtures (the conformance tarball's share/restact-conformance/fixtures): on top of the runners stage's toolchain.
FROM runners AS fixtures
RUN rustup target add wasm32-wasip1
COPY examples/demo ./examples/demo
COPY examples/word-count ./examples/word-count
COPY examples/netizen ./examples/netizen
COPY examples/http-probe ./examples/http-probe
COPY scripts/release/fixtures-inner.sh /usr/local/bin/fixtures-inner.sh
RUN fixtures-inner.sh /fixtures

FROM scratch AS fixtures-export
COPY --from=fixtures /fixtures/ /

# The Rust toolchain source for the linux-x86_64 and linux-aarch64 stages: the same pinned image as `runners` (check-toolchain-pin reads the first rust FROM).
FROM rust:1.99.1-trixie@sha256:09027f873d45b8ecd1dc86f1fa13b7a62b875c961f017a0e331267b350430137 AS rust-toolchain

# The WebAssembly runner pair (ADR-0162): cargo on the pinned toolchain, no WASI SDK or cargo-component.
FROM rust-toolchain AS wasm-runner
RUN rustup target add wasm32-wasip2
WORKDIR /src
COPY wit ./wit
COPY examples/wasm-runner ./examples/wasm-runner
# The runner includes restactd's count source by `#[path]`, so the stage needs that one file at its tree path.
COPY host/src/wasm_exec/component_count.rs ./host/src/wasm_exec/component_count.rs
COPY scripts/release/wasm-runner-inner.sh /usr/local/bin/wasm-runner-inner.sh
RUN wasm-runner-inner.sh /out/wasm-runner

FROM quay.io/pypa/manylinux_2_28_x86_64:2026.11.01-2@sha256:7e41b1c7fd64dfc69703a1124b43c404382973ee06ec5d764b85c34d2221fded AS linux-x86_64
COPY --from=rust-toolchain /usr/local/rustup /usr/local/rustup
COPY --from=rust-toolchain /usr/local/cargo /usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup \
    PATH=/usr/local/cargo/bin:$PATH

# The rust-toolchain digest is a multi-arch index, so `--platform linux/arm64` resolves the arm64 toolchain.
FROM quay.io/pypa/manylinux_2_28_aarch64:2026.11.01-2@sha256:54b271d9562a3686298880df05367909e949ed317e7b1b79b59c696d75f78676 AS linux-aarch64
COPY --from=rust-toolchain /usr/local/rustup /usr/local/rustup
COPY --from=rust-toolchain /usr/local/cargo /usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup \
    PATH=/usr/local/cargo/bin:$PATH

# Only the artifacts leave the build: `docker build --target runners-export --output type=local,dest=DIR`.
FROM scratch AS runners-export
COPY --from=runners /out/ /
COPY --from=wasm-runner /out/wasm-runner /wasm-runner/
