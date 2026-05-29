# ADR-0017 — Authentication & authorization depth for the reference host

- Status: accepted
- Date: 2026-05-29

## Context

Milestone D adds identity and authorization to the reference host (draft §Authorization,
[ADR-0007] policy, [ADR-0008] runs-as-caller). The draft specifies OAuth2/OIDC bearer JWTs, a
canonical allow/deny policy with rich subject matchers (`role:`, `group:`, `scope:`, `claim:`), and
a compact MOO-style profile that is a bidirectional projection of the canonical form. Implementing
the full stack — OIDC discovery, JWKS fetch, RS256 verification, the complete matcher set — is a
large surface and needs external infrastructure (an IdP) to exercise. ADR-0007 explicitly permits
"define rich, implement a subset."

## Decision

**Authentication.** Accept an `Authorization: Bearer <jwt>` token validated as **HS256** against a
configurable shared secret (`RESTACT_JWT_SECRET`). The verifier always checks HS256 and never trusts
the token header's `alg` (no alg-confusion / `none` bypass), and rejects expired tokens. With **no
secret configured**, the host runs in anonymous-only mode: a presented token is rejected (401) and
requests carry the anonymous principal — preserving the spike's open behavior for tests. Production
RS256 + OIDC discovery/JWKS is a later extension behind the same `authenticate()` seam.

**Authorization.** Implement the **MOO simple-profile subset**: a per-verb policy
`{ owner, read, execute, write }` where each action's value is `public` or `owner`. Evaluation is
**default-deny**: access is granted only if the action's visibility admits the principal (`public` →
anyone; `owner` → the token subject equals the verb's owner; an `anonymous`-owned verb admits the
anonymous principal). Canonical rule lists MAY be accepted on the wire but the reference host
implements this subset. Every uploaded verb gets a default policy `{ owner: uploader-or-anonymous,
read: public, execute: public, write: owner }`; the upload `exec` param can set `execute` to `owner`.

**Runs-as-caller** ([ADR-0008]). The caller's principal is threaded through the whole composition
tree; **every** verb invoked — root or composed — has its `execute` policy checked against that same
principal. A composed callee a caller may not execute is refused even when the call edge is declared.
Denials return 401 when the principal is anonymous, 403 when authenticated.

## Rationale

- HS256 + a shared secret is real signature verification that CI can exercise (mint a token with the
  secret) without standing up an IdP; the seam makes RS256/JWKS an additive change.
- The MOO subset covers the flagship cases (public execute, owner write, private verbs) with a tiny,
  testable policy; the canonical engine can grow behind the same `Policy::allows` API.
- Checking `execute` uniformly in the invocation core gives runs-as-caller and capability
  attenuation-by-identity for free across composition, matching [ADR-0008].
- Defaulting verbs to public-execute keeps the existing conformance/smoke surface green while making
  authorization opt-in per verb.

## Consequences

- New `host/src/auth.rs` (Principal + HS256 verification) and `host/src/policy.rs` (MOO Policy).
  `DeployedVerb` and the persisted `DeploymentRecord` carry owner + policy (survive restart).
- 401/403 emitted with `restact_code` `unauthorized` / `forbidden`.
- The verb-property management plane (Milestone F-1) enforces these actions: `GET :verb/code|policy|
  meta` requires `read`, `PUT`/`DELETE :verb/code` and `PUT :verb/policy` require `write` — so
  write-on-overwrite is owner-gated by the same policy.
- **Deferred:** RS256/JWKS/OIDC discovery (production IdP); full canonical matchers
  (`role:`/`group:`/`scope:`/`claim:`). **Per-tenant quotas** were delivered in C-3 (ADR-0016).
