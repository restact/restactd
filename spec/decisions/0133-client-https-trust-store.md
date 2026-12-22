---
status: accepted
summary: >-
  The restact command and the restact mcp bridge verify https servers against the operating system's trust store through
  rustls-platform-verifier, on the ring crypto provider. An http target uses a zero-root client and never loads a trust store.
  An empty store is a clear build error that names the fix.
---
# ADR-0133 — The client verifies https against the operating system trust store (restact#513, restact#217)

Accepted 2026-10-27. The `restact` client crate moved from reqwest 0.12 to 0.13, which
ships no bundled root certificates, so the trust posture had to be chosen. [ADR-0100](0100-observability-tracing-otlp.md)
D12 made the same choice for the host's OTLP exporter; this record applies it to the client.

## Decisions

1. **https verifies against the OS store, for both `restact` and `restact mcp`.** reqwest is built with
   `rustls-no-provider`, which verifies through `rustls-platform-verifier`. There is no skip-verify knob.
   An internal CA that the machine trusts works without further setup.
2. **An http target uses a zero-root client** (`tls_certs_only(Vec::new())`, the ADR-0100 D12 pattern), so a
   plaintext target never loads or depends on a trust store. An http-to-https redirect from such a client
   fails closed.
3. **The crypto provider is ring, not aws-lc-rs**, the same implementation as the host, so the workspace
   builds no C TLS code. `restact::host::ensure_tls_provider()` installs it as the process default and is
   idempotent; every client builder goes through `restact::host::build_client`, which calls it, and the binary
   calls it first in `main`. The install is process-wide. An embedding app that calls `install_default().unwrap()`
   after the client would panic, so it installs its own provider first. An embedder that installs its own
   process-default provider before the client gets that provider instead of ring.
4. **On Linux, `SSL_CERT_FILE` and `SSL_CERT_DIR` replace the system store**; they do not add to it.
5. **An empty store is a clear error.** When an https client cannot be built for want of roots, the error
   prints the whole cause chain and says to install `ca-certificates` or set `SSL_CERT_FILE` (or `SSL_CERT_DIR`).
   A slim container base with no root CAs hits this.

## Residual risk

The client trusts whatever the machine trusts, including a TLS-inspection root that an organisation installs.
The bearer token is visible to such a middlebox. The bundled-roots alternative would not have this property but
would ignore an internal CA the operator has deliberately installed.

On Linux, whoever controls the client's environment now controls its trust anchors. `SSL_CERT_FILE` together
with `HTTPS_PROXY` or `ALL_PROXY`, which is still honoured for https targets, lets that party sit between the client and the
host and read the bearer token. It takes roughly code-execution-level access to the client's environment, but
it is new compared with the bundled roots of reqwest 0.12.

On macOS, the platform verifier may fetch AIA or OCSP data for a certificate the server supplies.

The process-global provider install is acceptable while the library is `publish = false` and only the in-tree
binary embeds it. An outside embedder would mean moving to a preconfigured rustls config.

## Consequences

- One reqwest version (0.13.5) in `Cargo.lock`. reqwest 0.13.5 still depends on tower-http 0.6 while the host is
  on 0.7, so two tower-http majors remain (restact#217).
- Container images that run the client need `ca-certificates` (restactd's runtime image installs it; no first-party image ships the client).

## Amendment (2026-10-30, restact#799): no process-wide provider

Decision 3's last sentence ("An embedder that installs its own process-default provider before the client gets
that provider instead of ring") no longer holds: the library's clients always use `ring`, whatever provider the
embedder installs. An embedder that needs a FIPS or other provider for its own TLS installs it freely, but this
library's clients will not use it.

Library code no longer installs a process-wide rustls provider (restact#799). `ensure_tls_provider()` is gone.
Every reqwest client built by `restact::host::build_client`, and every OTLP exporter client in the host's
`telemetry.rs`, carries its own `rustls::ClientConfig` built with
`ClientConfig::builder_with_provider(ring)` and handed to reqwest through `tls_backend_preconfigured`. An
`https` config verifies through a `rustls_platform_verifier::Verifier` built on the same `ring` provider, so the
platform trust store and the Linux `SSL_CERT_FILE` / `SSL_CERT_DIR` replacement are unchanged. A plain-`http`
config has an empty root set. The OTLP `https://` endpoint now gets this client too, where it used to get the
SDK's own. An embedding app may therefore install any provider, before or after using the library, and
`CryptoProvider::get_default()` stays unset unless it does. No `main` installs one either: nothing the binaries
link needs a process default.

## Amendment (2026-12-22): `ureq` agents

The host's and the conformance runner's `ureq` agents are also given `ring` explicitly. `ureq` is built without a
provider of its own, so that `aws-lc-rs` stays out of the build.
