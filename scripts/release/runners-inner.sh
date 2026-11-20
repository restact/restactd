#!/usr/bin/env bash
# The one build of the two runner components (js_runner.wasm, py_runner.wasm), shared by the `runners` stage of
# release/build.Dockerfile (scripts/release/build-runners.sh, the release) and the `runners` stage of the
# development Dockerfile, so both images carry the same bytes from the same pinned toolchain (restact#795).
#   runners-inner.sh toolchain    the wasm32-wasip2 target, cargo-component and the WASI SDK, checked against its
#                                 sha256 before it is unpacked to /opt/wasi-sdk (set ENV WASI_SDK=/opt/wasi-sdk after)
#   runners-inner.sh build OUT    both runners, --locked, from /src (a fixed path, so two builds give identical
#                                 bytes); writes them and a SHA256SUMS into OUT
# The pins come from the environment (build-runners.sh passes release/versions.env as build args) or, when all three
# are unset, from a versions.env beside this script (the development Dockerfile copies it there). A partly set
# environment is never topped up from the file: the unset pin fails below.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
if [ -z "${CARGO_COMPONENT_VERSION:-}${WASI_SDK_VERSION:-}${WASI_SDK_SHA256_X86_64:-}" ] && [ -f "$here/versions.env" ]; then
  # shellcheck source=/dev/null
  . "$here/versions.env"
fi

case "${1:-}" in
  toolchain)
    : "${CARGO_COMPONENT_VERSION:?unset (release/versions.env)}" "${WASI_SDK_VERSION:?unset}" "${WASI_SDK_SHA256_X86_64:?unset}"
    rustup target add wasm32-wasip2
    cargo install cargo-component --locked --version "${CARGO_COMPONENT_VERSION}"
    # WASI_SDK (set by the caller's ENV) makes rquickjs-sys use this SDK and never download one. The SDK is the
    # x86_64 build, so both callers run this stage as linux/amd64. Separate statements, so set -e stops on each.
    curl -fsSL -o /tmp/wasi-sdk.tar.gz \
        "https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-${WASI_SDK_VERSION%%.*}/wasi-sdk-${WASI_SDK_VERSION}-x86_64-linux.tar.gz"
    echo "${WASI_SDK_SHA256_X86_64}  /tmp/wasi-sdk.tar.gz" | sha256sum -c -
    mkdir /opt/wasi-sdk
    tar -xzf /tmp/wasi-sdk.tar.gz -C /opt/wasi-sdk --strip-components 1
    rm /tmp/wasi-sdk.tar.gz
    ;;
  build)
    out="${2:?usage: runners-inner.sh build OUT}"
    [ "$PWD" = /src ] || { echo "runners-inner.sh: build from /src (the fixed path), not $PWD" >&2; exit 2; }
    # The build root and CARGO_HOME (/usr/local/cargo in both rust images) are mapped as scripts/build-js-runner.sh
    # maps them, so these bytes match a local build. The py runner takes neither map.
    (cd examples/js-runner && CFLAGS_wasm32_wasip2="-ffile-prefix-map=/src=." RUSTFLAGS="--remap-path-prefix=/src=. --remap-path-prefix=/usr/local/cargo=/cargo" cargo component build --locked --release --target wasm32-wasip2)
    (cd examples/py-runner && cargo component build --locked --release --target wasm32-wasip2)
    mkdir -p "$out"
    cp examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm \
       examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm "$out/"
    (cd "$out" && sha256sum js_runner.wasm py_runner.wasm > SHA256SUMS)
    ;;
  *) echo "usage: runners-inner.sh toolchain | build OUT" >&2; exit 2 ;;
esac
