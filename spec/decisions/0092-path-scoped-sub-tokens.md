# ADR-0092 — Path-scoped sub-tokens (feature `path-scoped-tokens`)

- Status: proposed
- Date: 2026-08-12

## Context

This is an incoming ask from the downstream consumer (`cognitivegears/tabularasa`, its M20
sandbox-iframe milestone), whose owner approved this text on 2026-08-12.

REST/ACT has no credential weaker than a full principal. Every authenticated bearer carries the
principal's complete authority over everything its policy reaches: `Principal`
(`host/src/auth.rs`) carries `subject`/`scopes`/`roles`/`groups`/`claims` and no path dimension;
the identity chain (trusted headers → OIDC/JWKS → HS256 bearer) yields a full principal on every
path; there is no sub-token concept, no mint endpoint, no TTL plumbing, no `aud`-scoped
credential anywhere. (The reference `POST /demo/token` is a *downstream* embedder route, not a
host primitive — there is no mint scaffolding to extend.)

A growing class of consumers needs the opposite: a credential deliberately **attenuated** below
the caller — confined to one subtree, read-only, and expiring soon. The motivating consumer is
an opaque-origin sandboxed UI surface (the companion [ADR-0091] `sandboxIframe` node) that must
fetch scoped data as untrusted code, but the primitive is general: any principal that wants to
delegate a minimal, temporary, read-only view of a subtree — to a sandboxed frame, a short-lived
share link's fetcher, an embedded widget — needs the same shape.

The defining safety property is **attenuation-only**: a sub-token can never confer a right its
minting principal does not already hold. It is a *narrowing*, never an expansion. This makes it
the safest possible new credential to add — the worst a bug can do is fail to narrow far enough,
never grant something new — and it is what lets the host reason about a sub-token as "the
minting principal, but less."

## Decision

**D1 — `Principal` gains an optional path-scope dimension.** A new optional field records that
this credential is confined to a path prefix and is read-only:

```rust
// host/src/auth.rs (illustrative — the implementing PR owns the exact shape)
pub struct Principal {
    // ... existing: subject, scopes, roles, groups, claims ...
    /// Present only for a sub-token (D2). When present, this credential is
    /// CONFINED: authorization is additionally gated on the object path being
    /// within `prefix`, and only read is ever permitted (D4). Absent for an
    /// ordinary principal, which is unaffected.
    pub sub_scope: Option<SubScope>,
}
pub struct SubScope {
    /// The single path prefix this credential may read within (v1: exactly one).
    pub prefix: String,
    /// Read-only in v1 — always true; the field exists so a later write-capable
    /// version is an additive change, not a reinterpretation of the token.
    pub read_only: bool,
}
```

An ordinary principal has `sub_scope: None` and behaves exactly as today — a purely additive
field, invisible to every existing path.

**D2 — a mint endpoint, `POST /v1/tokens/sub`.** Available only when the feature token
`path-scoped-tokens` is advertised. Request body:

```json
{ "prefix": "<object-path-prefix>", "ttl_seconds": 300 }
```

(`ttl_seconds` optional, host-clamped.) Behavior:

- **Authenticated only.** An anonymous caller is refused `401`, unconditionally — even though
  the anonymous principal's own read rights would still be the ⊆ bound, minting is refused
  outright: an unauthenticated mint surface collapses the per-principal rate limit into one
  shared anonymous bucket, and an anonymous sub-token buys nothing an anonymous read cannot
  already do.
- **Scope ⊆ minter, enforced at mint.** The host checks that the calling principal can itself
  **read** `prefix` (the same read gate the data plane uses). A `prefix` the caller could not
  read is refused `403` — a sub-token can never be minted for something the minter cannot
  reach. This is the load-bearing attenuation check; it is done at mint against the *live*
  policy, never trusted from the request.
- **Read-only, v1.** The minted token is stamped read-only unconditionally. `ttl_seconds` is
  clamped to a host ceiling: default **300 s**, ceiling **900 s** (both host constants,
  reported in discovery); a request over the ceiling is clamped, not refused.
- **Separate `aud`.** The minted JWT carries `aud: "restact-subtoken"` (a host constant) so a
  sub-token is structurally distinguishable from an ordinary bearer at every downstream gate.
  It also carries the confining `prefix`, the `read_only` marker, `sub` = the minting
  principal's subject (provenance), `exp`, and `iat`.
- **Signed HS256** against the same shared secret as ordinary bearers, and — like every other
  token — the verifier **always checks HS256 and never trusts the token header's `alg`** (the
  existing no-alg-confusion / no-`none`-bypass rule). A dedicated signing key is a possible
  hardening, rejected for v1 as unnecessary complexity — the `aud` + scope claims already make
  a sub-token unusable as an ordinary bearer (see Alternatives).
- **Rate-limited per principal.** Mint is a cheap DoS vector if unbounded (each call is a
  signature). A per-principal token-bucket limit returns `429` on exhaustion (the host's
  existing quota machinery is the natural home). Limits are host constants.

Response `200`:

```json
{ "token": "<jwt>", "expires_at": 1765500000, "prefix": "<prefix>", "read_only": true }
```

**D3 — the verifier recognizes a sub-token.** On the bearer path, when a validated token
carries `aud: "restact-subtoken"`, the resulting `Principal` is populated with
`sub_scope: Some(...)` from the token's `prefix`/`read_only` claims (and the minting
principal's `subject` for provenance/logging). The token is **not** rehydrated into an
authority-bearing principal beyond what the scope permits — a sub-token authenticates a
*confined read view*, not the full principal. The sub-token's matchers for policy evaluation
are exactly the minting principal's, so a read inside the scope resolves against the same
`$policy` the minter's own read would — with the scope + read-only gates of D4 applied on top,
which can only ever *deny*, never grant.

**D4 — authorization-path enforcement.** In the policy evaluation path (and every gate that
consults it), when `principal.sub_scope` is present:

1. **Read outside the prefix → deny.** Any object path not within `sub_scope.prefix` is `403`
   regardless of what the underlying policy would allow.
2. **Any non-read action → deny.** Write, delete, manage, and verb deployment are `403` for a
   sub-token in v1, unconditionally, independent of the underlying principal's grants.
   Read-only is a structural property of the credential, not a policy question — a read-only
   sub-token is read-only even against a permissive `$policy`.
3. **In-scope read → the ordinary read gate.** A read within the prefix is authorized exactly
   as the minting principal's read would be — no *new* grant; attenuation only.

These are all *additional* denials layered on top of the existing evaluation; a sub-token can
never turn a `deny` into an `allow`.

**D5 — a sub-token cannot mint a sub-token.** `POST /v1/tokens/sub` presented with a sub-token
is refused `403` (minting is a non-read action, so D4.2 already denies it; the endpoint states
it explicitly to foreclose any confusion). This prevents scope-laundering and depth attacks.

**D6 — CORS / opaque-origin reachability.** The primary consumer is an **opaque-origin**
`sandbox="allow-scripts"` iframe (no `allow-same-origin`, [ADR-0091]), whose fetches to the
host are **cross-origin with `Origin: null`**. For the iframe to fetch its scoped data, the
sub-token read path must succeed under `Origin: null`. Decision: the existing env-gated CORS
layer ([ADR-0041], `RESTACT_CORS_ALLOW_ORIGIN`, `allow_credentials` never set — the property
that keeps `*` legal) is extended so that a **sub-token request** (identified by its `aud`) is
permitted from `Origin: null` for **reads within scope only**, with no credential reflection —
a narrow, sub-token-specific allowance rather than a blanket `null`-origin opening. This is not
a CSRF/credential-reflection risk: the frame must *possess* the sub-token to read (it travels
in the `Authorization` header, not a cookie), and the token is already confined + read-only +
short-lived. Recorded fallback if the narrow allowance proves impractical in implementation:
requiring the deployment to add `null` to `RESTACT_CORS_ALLOW_ORIGIN` — it works, but it opens
`null` for *all* requests and pushes a subtle misconfiguration onto every operator, so it is
the fallback, not the design.

**D7 — the feature token `path-scoped-tokens`.** Advertised in `service.features` when the mint
endpoint and enforcement are present. A client MUST gate its mint attempts on it (the standing
"MUST NOT assume an unadvertised feature" rule). One token names the whole
independently-observable behavior (mint + scope enforcement + read-only refusal), per the
registry's one-token-one-behavior policy.

## Consequences

- A new, strictly-attenuating credential exists: confined, read-only, short-lived, always ⊆ its
  minter. The worst a bug can do is under-narrow, never over-grant.
- `Principal` grows one optional field; every existing path is unaffected (`sub_scope: None`).
- The authorization path grows a small, deny-only pre-gate; for sub-tokens specifically it can
  only ever turn an `allow` into a `deny`, never the reverse.
- Mint is rate-limited; an unbounded mint would be a signature-DoS.
- The `Origin: null` reachability is a real, documented host obligation (D6) — the sub-token is
  only as useful as the opaque-origin frame's ability to present it.
- Draft §-text and route documentation beyond the token-registry row land with the implementing
  change (the ADR-0084/ADR-0089 sequencing); the token row + schema enum land with this
  proposal (the ADR-0087 shape). The host implementation is a separate PR.
- **Open for future asks (not v1, deliberately):** write-capable sub-tokens (a scoped write
  grant, still ⊆ minter); multi-prefix / set-of-scopes tokens; a dedicated signing key; an
  operator env-gate disabling the mint endpoint host-side (raised and considered by the
  downstream consumer's owner 2026-08-12; ruled **deferred, not v1** — the downstream embedder
  gates its own mint requests, covering the only consumer that exists, and the endpoint's mint
  of a read-only ⊆-subset token to an already-authenticated caller is not itself a hazard
  worth widening this greenfield surface for).

## Alternatives considered

- **Reuse OIDC/OAuth token-exchange (RFC 8693)** — heavier than needed: it presumes an external
  IdP round-trip and a token-exchange grant surface the host does not have. A scoped,
  read-only, short-TTL sub-token is a small host-native primitive, not an IdP feature.
  Recorded as the "correct at scale, wrong for now" option.
- **Encode the scope in a `scope:` claim on an ordinary bearer** — conflates two things:
  `scopes` today are *additive* capability grants (they widen), and a path confinement
  *narrows*. Overloading the same field to sometimes-widen and sometimes-narrow is a footgun; a
  distinct `sub_scope` + distinct `aud` keeps "this credential is attenuated" structurally
  legible at every gate.
- **A dedicated signing key for sub-tokens** — real defense-in-depth (a leaked bearer secret
  wouldn't forge sub-tokens and vice versa), but not load-bearing: the `aud` + scope +
  read-only gates already make each token kind unusable as the other. Deferred to a hardening
  follow-on.
- **Client-side scoping (the embedder fetches and forwards data into the frame)** — keeps the
  sub-token out of the frame entirely, but then the frame never authenticates and cannot fetch
  live/paged data itself, which is the point. Rejected because it defeats the feature; the
  containment must be the *token's* attenuation, not the embedder's mediation.

[ADR-0041]: 0041-cors-for-browser-clients.md
[ADR-0091]: 0091-ui-catalog-v014-sandbox-iframe.md
