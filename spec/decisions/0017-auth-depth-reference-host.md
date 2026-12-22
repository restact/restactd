---
status: accepted
summary: >-
  The reference host authenticates HS256 bearer JWTs against a shared secret, never trusting the
  token alg. Every verb in a composition tree has its execute policy checked against the one
  caller, and uploaded verbs are born owner-only.
---
# ADR-0017 — Authentication & authorization depth for the reference host

Amended by [ADR-0176](0176-hs256-tokens-must-expire.md): an HS256 token must carry `exp`, and its lifetime is capped.

## Context

The reference host needs identity and authorization (draft §Authorization,
[ADR-0007](0007-authorization-policy-with-moo-profile.md) policy,
[ADR-0008](0008-execution-identity-runs-as-caller.md) runs-as-caller). The draft specifies
OAuth2/OIDC bearer JWTs and a canonical allow/deny policy with rich subject matchers. A first
implementation needed real signature verification that CI can exercise without standing up an
IdP, and ADR-0007 permits "define rich, implement a subset."

## Decision

**Authentication.** Accept an `Authorization: Bearer <jwt>` token validated as **HS256** against a
configurable shared secret (`RESTACT_JWT_SECRET`). The verifier always checks HS256 and never trusts
the token header's `alg` (no alg-confusion / `none` bypass), and rejects expired tokens. With **no
secret configured**, the host runs in anonymous-only mode: a presented token is rejected (401) and
requests carry the anonymous principal. OIDC/JWKS verification and a trusted forwarded-identity
header are additive behind the same `authenticate()` seam
([ADR-0026](0026-frontend-agnostic-identity-seam.md)).

**Authorization.** Evaluation is **default-deny**: an action is granted only if one of the verb
policy's matchers admits the principal. Verb policy is `{ owner, read, execute, write }` with each
action an OR-list of the full canonical matcher vocabulary
([ADR-0032](0032-canonical-verb-policy-matchers.md), superseding this ADR's original
`public`/`owner` subset). An uploaded verb is **born owner-only**
([ADR-0108](0108-verbs-private-by-default.md), superseding this ADR's original public default);
the upload `exec` parameter widens `execute`, and an unknown value is a `400`.

**Runs-as-caller** ([ADR-0008](0008-execution-identity-runs-as-caller.md)). The caller's principal
is threaded through the whole composition tree; **every** verb invoked — root or composed — has its
`execute` policy checked against that same principal. A composed callee a caller may not execute is
refused even when the call edge is declared. Denials return 401 when the principal is anonymous,
403 when authenticated.

## Rationale

- HS256 + a shared secret is real signature verification that CI can exercise (mint a token with the
  secret); the seam makes RS256/JWKS an additive change.
- Checking `execute` uniformly in the invocation core gives runs-as-caller and capability
  attenuation-by-identity for free across composition, matching ADR-0008.

## Consequences

- `DeployedVerb` and the persisted `DeploymentRecord` carry owner + policy (they survive restart).
- 401/403 are emitted with `restact_code` `unauthorized` / `forbidden`.
- The verb-property management plane enforces these actions: `GET :verb/code|policy|meta` requires
  `read`, `PUT`/`DELETE :verb/code` and `PUT :verb/policy` require `write` — so
  write-on-overwrite is owner-gated by the same policy.
