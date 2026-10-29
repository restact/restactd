# Release build container (restactd release cut, T5). Today one stage:
#   runners  - the two trusted runner components (QuickJS JS tier, monty Python tier) built from
#              pinned inputs: the Rust image by digest (the FROM line below), cargo-component and a
#              WASI SDK checked against a sha256 (release/versions.env). Dependencies are `--locked`; the
#              sources sit at the fixed path /src, so two builds give identical bytes.
# Build it with scripts/release/build-runners.sh (make release-runners), which passes versions.env
# as build args and --platform linux/amd64; the ARG defaults below mirror it (scripts/check-toolchain-pin.sh keeps them equal).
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
RUN cd examples/js-runner && cargo component build --locked --release --target wasm32-wasip2
RUN cd examples/py-runner && cargo component build --locked --release --target wasm32-wasip2
RUN mkdir /out \
    && cp examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm \
          examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm /out/ \
    && cd /out && sha256sum js_runner.wasm py_runner.wasm > SHA256SUMS

# Only the artifacts leave the build: `docker build --target runners-export --output type=local,dest=DIR`.
FROM scratch AS runners-export
COPY --from=runners /out/ /
