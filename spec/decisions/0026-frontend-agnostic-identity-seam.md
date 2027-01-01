---
status: accepted
summary: >-
  Identity is an ordered chain tried in `authenticate_request`: trusted forwarded-identity header (no
  signature, only behind a proxy), then OIDC/JWKS-verified RS256/ES256 bearer, then HS256 bearer, then
  anonymous. All are deployment config, vendor-neutral, and not advertised in discovery.
---
# ADR-0026 — Frontend-agnostic identity seam (trusted forwarded identity)


## Context

The reference host authenticates with a single source: an `Authorization: Bearer` HS256 JWT verified
against `RESTACT_JWT_SECRET`, falling back to the `anonymous` principal ([ADR-0017]). Many real
deployments instead place restact behind an authenticating reverse proxy — Cloudflare Access,
oauth2-proxy, Authelia, Keycloak, Tailscale Serve, Traefik forward-auth — that has *already*
authenticated the user and forwards the identity in a request header. Without a way to consume that
identity the caller would stay `anonymous` behind a perimeter that knows exactly who it is.

restact accepts that forwarded identity **without baking in any vendor**: it stays open-source and
integrable with multiple frontends, and no vendor-specific header name or branding belongs in it.
Header trust needs no JWKS/OIDC infrastructure, and cryptographic verification is a config-only
upgrade on the same chain.

## Decision

**An ordered identity chain** in `authenticate_request`, each step producing the same `Principal`
([ADR-0017]) shape (`subject`/`scopes`/`roles`/`claims`). The first source that yields a non-anonymous
principal wins:

1. **Trusted forwarded identity** (Phase 1 — no crypto).
2. **OIDC/JWKS-verified bearer JWT** (Phase 2 — RS256/ES256; see Consequences).
3. **HS256 bearer** ([ADR-0017]).
4. **Anonymous** (fallback).

Path-scoped sub-tokens (ADR-0092) and delegated tokens (ADR-0109) extend the chain; a trusted header
presented together with a delegated-audience bearer is refused. A credential for a subject the operator refuses
([ADR-0225](0225-an-operator-can-refuse-a-subject.md)) is refused as one that failed to verify, whichever source it comes
from, and the chain does not go on to the next source.

**Precedence is deliberate: trusted header first.** A configured trusted header represents an
already-authenticated user from the perimeter, so it is consulted before the bearer path and wins even
when a (different-subject) bearer token is also presented. An absent or empty trusted header falls
through to the bearer path — so service tokens still authenticate there — and never errors.

**Phase 1 — trusted forwarded-identity header (no signature).** Four env vars, vendor-neutral, all
naming *headers* (not values):

- `RESTACT_TRUSTED_IDENTITY_HEADER` — header carrying the subject → `Principal.subject`. **Presence of
  this var is the enable switch**; default unset → feature off.
- `RESTACT_TRUSTED_ROLES_HEADER` *(optional)* — comma/whitespace-separated → `Principal.roles`.
- `RESTACT_TRUSTED_SCOPES_HEADER` *(optional)* — whitespace-separated → `Principal.scopes`.
- `RESTACT_TRUSTED_GROUPS_HEADER` *(optional)* — → `Principal.groups` (ADR-0032).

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
  config; `authenticate_request` (`host/src/edge_auth.rs`) tries the trusted source first. Auth runs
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
- **Phase 2: generic cryptographic JWT verification.** Verify a forwarded JWT, still
  vendor-neutral: config `RESTACT_OIDC_ISSUER` / `RESTACT_OIDC_JWKS_URL` / `RESTACT_OIDC_AUDIENCE`
  (audience **must** be validated) / `RESTACT_OIDC_JWT_HEADER` / `RESTACT_OIDC_SUBJECT_CLAIM` /
  `RESTACT_OIDC_ROLES_CLAIM` / `RESTACT_OIDC_GROUPS_CLAIM` (+ `RESTACT_OIDC_JWKS_TTL_SECS`). Phase 2 is the verified alternative to Phase 1's trust assumption: a deployment
  runs header-trust for a demo and switches to verification for production by changing config only.

  Implemented in `host/src/oidc.rs` (`jsonwebtoken` for signature + JWK decode, `ureq`/rustls for the
  HTTPS JWKS fetch), wired into `authenticate_request` between the trusted-header and HS256 steps.
  Design decisions:

  - **Algorithm pinned from the JWK, never the token header** (`RSA`→RS256, `EC P-256`→ES256). Only
    RS256/ES256 are accepted; `jsonwebtoken` then rejects a header `alg` disagreeing with the pinned
    one — so alg-confusion and `alg:none` cannot bypass verification.
  - **Audience validation is mandatory** — the verifier cannot be built without an audience, and a
    *partial* `RESTACT_OIDC_*` config is refused at startup (never half-on). `iss`/`aud` are checked
    by `jsonwebtoken`; `exp`/`nbf`/`iat` are checked here against an injected `now` so the logic is
    deterministic + unit-testable and reproduces **SEC-M3** (a zero/unavailable clock rejects an
    `exp`-bearing token). The subject claim → `Principal.subject`; the roles claim → `Principal.roles`;
    the groups claim → `Principal.groups`; scalar claims reuse `auth.rs:scalar_claims_from_value`
    (shared with the HS256 path).
  - **The operator names one claim for roles and one for groups.** `RESTACT_OIDC_ROLES_CLAIM`
    (`roles` by default) and `RESTACT_OIDC_GROUPS_CLAIM` (`groups` by default). A value that starts
    with `/` is a JSON Pointer (RFC 6901), such as `/realm_access/roles`. Any other value is the
    whole name of a top-level claim, such as `https://example.com/roles`; a dot in it is part of the
    name. The named claim replaces the default and is not added to it, so there is one place to check
    at the identity provider.
    - **The claim has to be a list of strings.** With anything else, a single string and a list with
      one other entry included, the caller has no roles (or no groups) at all. Part of a list is
      never used and a string is never split. The caller is still signed in: in a policy a role only
      adds access ([ADR-0224](0224-what-the-access-model-leaves-out.md)). A verb whose own code turns
      a role away does not see that role then.
    - **The operator is told.** The startup line names both claims. A claim of another form logs a
      warning with the name of the variable and the JSON type found, never a value. Where the
      variable is set, a token without the claim is logged too, until a token has carried it. Each
      kind is logged at once and then at most once in ten minutes for each variable, with the number
      of tokens.
    - **Startup refuses** a value that is blank, has white space at an end or a control character,
      is a malformed pointer or one with an empty part, or names a claim with a meaning of its own:
      `iss`, `sub`, `aud`, `exp`, `nbf`, `iat`, `jti`, `scope`, `act` and the subject claim.
    - **Not affected:** `claim:` matchers, the trusted headers and HS256 tokens, whose claims stay
      `roles` and `groups`. A delegation grant keeps the roles and groups it recorded until it is
      renewed ([ADR-0109](0109-delegated-tokens.md)).
  - **JWKS fetch is fail-closed, size-capped, TTL-cached, and throttled** — a flood of bogus-`kid`
    tokens can't amplify into a JWKS-fetch DoS (a minimum interval bounds refetches). The blocking
    fetch sits behind a `JwksProvider` seam (so the crypto + claim logic is unit-tested offline) and
    runs via `spawn_blocking`, so it never stalls the async reactor.
  - **Precedence + fail-closed.** OIDC, when configured, owns its header on *success*. Only the benign
    "not an OIDC token" case (e.g. an HS256 service token on the same header) falls through to HS256;
    a token that IS an OIDC token and fails verification gets an immediate `401` and never silently
    becomes anonymous.

  Like the other auth modes it is **deployment config, not a protocol capability**: not advertised in
  discovery, no conformance change.

  Known trade-offs:
  - **JWKS URL must be HTTPS.** A remote plaintext `RESTACT_OIDC_JWKS_URL` is refused at startup
    (`jwks_url_is_secure` in `boot.rs`); only loopback `http://` is allowed (the test harness). The
    JWKS is the trust root — a plaintext fetch is MITM-able into a full auth bypass. Likewise an
    invalid `RESTACT_OIDC_JWT_HEADER` is refused (would silently never match → OIDC inert).
  - **Key-rotation window.** The unknown-`kid` refetch is throttled (≥60s between fetches) to bound a
    bogus-`kid` DoS; the cost is that a token signed with a freshly-rotated key can `401` for up to
    ~60s until the cache refreshes (fails closed, self-heals). Documented in `docs/configuration.md`.
  - **Flat subject namespace.** OIDC and HS256 subjects are not issuer-namespaced, so running both on
    overlapping subject spaces lets a (leaked) HS256 token impersonate an OIDC subject. Documented as
    a one-source-per-namespace deployment rule rather than enforced in code.
  - **Who can change the claim.** The signature proves that the provider issued the token, not who chose
    the roles in it. Where the named claim is filled from a field that users edit themselves, each user
    chooses their own roles. Every verb that a user calls can read the two lists, so a claim that
    holds an address or an id would also undo pairwise subjects ([ADR-0173](0173-pairwise-caller-identity.md)).
  - **Perf:** the parsed `DecodingKey` is cached per JWKS key (restact#202).

[ADR-0008]: 0008-execution-identity-runs-as-caller.md
[ADR-0017]: 0017-auth-depth-reference-host.md
[ADR-0020]: 0020-declared-data-properties.md
