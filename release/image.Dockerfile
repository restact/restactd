# The release image (restact#485 T8): the slim and the -full restactd image, assembled from the release
# tarball binaries. Nothing is compiled here and nothing runs: the distroless base has no shell, so
# every step is a COPY.
#
#   docker buildx build -f release/image.Dockerfile --build-arg FLAVOUR=slim|full \
#       --build-arg RESTACT_RELEASE_VERSION=X.Y.Z --build-arg RESTACT_BUILD_COMMIT=<sha> .
#
# The context is dist/<flavour>/linux-<arch>/bin/restactd and THIRD-PARTY-LICENSES.txt (both unpacked from the
# tarballs by scripts/release/stage-images.sh), dist/runners/ (js_runner.wasm, py_runner.wasm, SHA256SUMS) and
# release/data/ and LICENSE. scripts/release/stage-images.sh builds it twice and compares the digests; it is the
# only caller. The binary finds the runners through the installed layout: /usr/local/bin/restactd looks
# for the sibling /usr/local/share/restactd. No /app, site, docs, spec or examples ship.
#
# The pinned base is the same ref and digest as the root Dockerfile's runtime-base. The binary is the
# manylinux build (glibc 2.28 or later), which runs on this base's glibc.

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2

ARG FLAVOUR
ARG TARGETARCH
ARG RESTACT_RELEASE_VERSION
ARG RESTACT_BUILD_COMMIT

# Root-owned and read-only for the runtime user: a compromised verb must not be able to replace the TCB.
# The runners keep the modes of the staged files (stage-images.sh sets 0644): --chmod on a COPY also sets
# the mode of the directories it creates, and a 0644 directory cannot be entered, so the installed layout
# would not be found.
COPY --chmod=0755 dist/${FLAVOUR}/linux-${TARGETARCH}/bin/restactd /usr/local/bin/restactd
COPY dist/runners/js_runner.wasm dist/runners/py_runner.wasm dist/runners/SHA256SUMS /usr/local/share/restactd/runners/

# The durable store, owned by the runtime user; the process-isolation worker re-exec inherits the uid.
COPY --chown=65532:65532 release/data/ /data/
COPY LICENSE /usr/local/share/doc/restactd/LICENSE
COPY dist/${FLAVOUR}/linux-${TARGETARCH}/THIRD-PARTY-LICENSES.txt /usr/local/share/doc/restactd/
VOLUME ["/data"]

WORKDIR /
USER 65532:65532

# HOME is where the compile cache (~/.cache/restactd) lives. The image binds 0.0.0.0 but answers only to
# loopback Host names until RESTACT_ALLOWED_HOSTS names the hosts clients use (ADR-0117 D2).
ENV HOME=/home/nonroot \
    RESTACT_BIND=0.0.0.0:8080 \
    RESTACT_DATA_DIR=/data \
    RESTACT_ALLOWED_HOSTS=localhost \
    RUST_BACKTRACE=1

EXPOSE 8080

LABEL org.opencontainers.image.source="https://github.com/stackumi/restactd" \
      org.opencontainers.image.version="${RESTACT_RELEASE_VERSION}" \
      org.opencontainers.image.revision="${RESTACT_BUILD_COMMIT}" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.description="restactd (${FLAVOUR}): the REST:ACT reference host"

HEALTHCHECK --interval=30s --timeout=3s --start-period=40s --retries=3 \
    CMD ["restactd", "healthcheck"]

ENTRYPOINT ["restactd"]
