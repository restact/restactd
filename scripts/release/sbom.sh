#!/usr/bin/env bash
# CycloneDX SBOMs for the release archives and the runner components (restactd#792).
#   sbom.sh --version vX.Y.Z[-pre] --out DIR [--root DIR]
#   sbom.sh --image OCI.tar --crates SBOM --out FILE
# Writes OUT/<product>-<version>.cdx.json for restactd, restactd-full, restact and restact-conformance (each covers its
# three targets and the components packed in it) and for js-runner, py-runner and wasm-runner. Needs cargo,
# cargo-cyclonedx 0.5.10 and network or a warm registry; it compiles nothing.
# The second form writes one image's SBOM: the crate SBOM of its flavour plus the Debian packages in the OCI archive. The
# images carry no SBOM of their own, since stage-images.sh compares two builds byte for byte and a scan of the binary
# would list no crate.
# Exit 0 ok, 1 refusal (`sbom: <reason>` on stderr, nothing left in OUT), 2 usage. The work is in sbom.py (stdlib only).
set -u
HERE="$(cd "$(dirname "$0")" && pwd -P)"
command -v python3 >/dev/null 2>&1 || { echo "sbom: python3 is required" >&2; exit 1; }
exec python3 -I "$HERE/sbom.py" "$@"
