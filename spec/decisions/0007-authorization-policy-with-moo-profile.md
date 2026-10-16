---
status: accepted
summary: >-
  The canonical authorization model is a general allow/deny policy whose subjects bind to the JWT.
  A compact MOO-style owner/public profile is a bidirectional projection of it, so a host may
  implement only the simple subset.
---
# ADR-0007 — Authorization: canonical policy with a MOO-style profile

## Context

We want both expressive, standards-aligned access control (full ACL/policy bindable to JWT
scopes/claims) *and* LambdaMOO's "anyone can read/run it, only I can change it" simplicity.
Supporting two unrelated models generally is too complex; but a simple model that is a *view* of
the general one gives both.

## Decision

The **canonical, normative model is a general policy** — an ordered allow/deny rule list whose
subjects bind directly to the JWT:

- Subjects: `owner`, `public`, `sub:<id>`, `role:<r>`, `group:<g>`, `scope:<oauth-scope>`,
  `claim:<k>=<v>`.
- Actions: `read`(-data/-code), `write`, `execute`, `manage`.

A compact **MOO-style profile** (`owner` + per-action `read`/`write`/`execute` = `public` |
`owner` | acl-ref) is defined as a **bidirectional projection**:

- simple → canonical: always (a defined, exact expansion).
- canonical → simple: offered only when the policy matches the recognized simple shape; otherwise
  surfaced as "advanced policy."

An implementation MAY accept the profile on the wire and store canonical, MAY restrict itself to
the simple subset, and MAY present either to users — translating between them. The reference
host's verb policy uses the full matcher vocabulary as OR-lists
([ADR-0032](0032-canonical-verb-policy-matchers.md)).

## Rationale

- Full ACL underneath means the protocol can express anything (and integrate with OAuth/OIDC
  infrastructure via scopes/claims) without a later breaking change.
- The MOO profile keeps the *user experience* and a minimal implementation simple — the "cake and
  eat it too".
- "Define rich, implement a subset": a host can ship only the simple subset while the spec defines
  the full model.

## Consequences

- The Internet-Draft defines the policy grammar, the action vocabulary, the JWT subject
  binding, and the exact simple↔canonical mapping (§Authorization policy).
- Per-property policy actions (`read-code`, `write-code`, …) let hosts express "accept uploads but
  don't reveal source" as policy, not a special case
  ([ADR-0006](0006-verbs-are-objects-with-properties.md)).
- Pairs with [ADR-0008](0008-execution-identity-runs-as-caller.md) (execution identity).
