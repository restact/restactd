# ADR-0026 — Frontend-agnostic identity seam (trusted forwarded identity)

- Status: accepted
- Date: 2026-06-02

## Context

The reference host authenticates with a single source: an `Authorization: Bearer` HS256 JWT verified
against `RESTACT_JWT_SECRET`, falling back to the `anonymous` principal ([ADR-0017]). Many real
deployments instead place restact behind an authenticating reverse proxy — Cloudflare Access,
oauth2-proxy, Authelia, Keycloak, Tailscale Serve, Traefik forward-auth — that has *already*
authenticated the user and forwards the identity in a request header. restact had no way to consume
that identity, so it stayed `anonymous` even behind a perimeter that knew exactly who the caller was.

We want restact to accept that forwarded identity **without baking in any vendor**: it must stay
open-source and integrable with multiple frontends. The reference deployment happens to use
Cloudflare Access, but no Cloudflare-specific header name or branding belongs in restact — Cloudflare
is one example among many. We also want to avoid pulling in JWKS/OIDC infrastructure for the first
step, while leaving a clean path to add cryptographic verification later.

## Decision

**An ordered identity chain** in `authenticate_request`, each step producing the same `Principal`
([ADR-0017]) shape (`subject`/`scopes`/`roles`/`claims`). The first source that yields a non-anonymous
principal wins:

1. **Trusted forwarded identity** (this ADR, Phase 1 — no crypto).
2. **HS256 bearer** ([ADR-0017], unchanged).
3. **Anonymous** (existing fallback).

**Precedence is deliberate: trusted header first.** A configured trusted header represents an
already-authenticated user from the perimeter, so it is consulted before the bearer path and wins even
when a (different-subject) bearer token is also presented. An absent or empty trusted header falls
through to the bearer path — so service tokens still authenticate there — and never errors.

**Phase 1 — trusted forwarded-identity header (no signature).** Three env vars, vendor-neutral, all
naming *headers* (not values):

- `RESTACT_TRUSTED_IDENTITY_HEADER` — header carrying the subject → `Principal.subject`. **Presence of
  this var is the enable switch**; default unset → feature off.
- `RESTACT_TRUSTED_ROLES_HEADER` *(optional)* — comma/whitespace-separated → `Principal.roles`.
- `RESTACT_TRUSTED_SCOPES_HEADER` *(optional)* — whitespace-separated → `Principal.scopes`.

The header value is taken **at face value** — no signature, no JWT decode. restact trusts it *because
the deployment guarantees restact is only reachable through the proxy.* The host emits a startup log
line naming the trusted header (never the per-request value beyond the existing `principal.label()`
provenance), so the mode is never a silent surprise. `Principal.claims` is empty on this path, so
`subject:`/`role:`/`scope:` ACL matchers apply but `claim:<k>=<v>` does not.

This is **deployment-side auth config, not a protocol capability** — like HS256 bearer auth, it is not
advertised in the discovery document / `service.features`, and there is no conformance change.

## Rationale

- Header-trust is the lowest-friction way to honor an identity a perimeter proxy already established,
  works with *every* such proxy, and needs no new dependency or external infrastructure to exercise in
  CI (set the env var, send the header).
- Reusing the `Principal` shape and the existing `execute`/ACL machinery means runs-as-caller
  ([ADR-0008]) and per-property ACLs ([ADR-0020]) apply to a forwarded identity unchanged.
- Trusted-header-first matches the perimeter model and keeps the rule a single documented sentence;
  the absent-header fall-through preserves the bearer path for service tokens.
- Keeping it off by default and out of discovery preserves the safe anonymous-only default and the
  frozen protocol contract.

## Consequences

- `host/src/auth.rs` gains `TrustedHeaders` + `principal_from_trusted_headers`; `AppState` carries the
  config; `authenticate_request` (`host/src/main.rs`) tries the trusted source first. Auth runs
  host-side before process-isolation dispatch, so the worker — which reconstructs the principal from
  the wire request and never authenticates — is unaffected, and the header *names* (not secrets) need
  no propagation or stripping.
- The trust assumption is a sharp edge: if restact is reachable directly (not only via the proxy), any
  client can spoof identity by sending the header. This is documented prominently in
  `docs/configuration.md` (caveat + production-checklist item) and surfaced in the startup log.
- If the configured header appears **more than once** on a request, the **first value wins**
  (`HeaderMap::get`); restact does not concatenate or prefer the last. A correctly-configured proxy must
  therefore strip any client-supplied copy and set its own — duplication is out-of-contract and only
  arises when the strip half of the trust assumption is misconfigured.
- **Deferred — Phase 2: generic cryptographic JWT verification.** Verify a forwarded JWT, still
  vendor-neutral: config `RESTACT_OIDC_ISSUER` / `RESTACT_OIDC_JWKS_URL` / `RESTACT_OIDC_AUDIENCE`
  (audience **must** be validated) / `RESTACT_OIDC_JWT_HEADER` / `RESTACT_OIDC_SUBJECT_CLAIM`; fetch +
  cache JWKS (TTL + refetch on unknown `kid`, fail-closed on fetch failure), pin RS256/ES256 per the
  JWK, verify `iss`/`aud`/`exp`/`nbf`/`iat` (fail-closed on a zero clock, mirroring SEC-M3), map the
  subject claim → `Principal.subject`, and flatten scalar claims via `auth.rs:scalar_claims`. Phase 2
  **supersedes** Phase 1's trust assumption: a deployment runs header-trust for a demo and switches to
  verification for production by changing config only. It is a separate change (adds an RS256/JWKS
  verifier + an HTTPS client for JWKS); tracked in `DEFERRED.md`.

[ADR-0008]: 0008-execution-identity-runs-as-caller.md
[ADR-0017]: 0017-auth-depth-reference-host.md
[ADR-0020]: 0020-declared-data-properties.md
