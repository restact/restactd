# ADR-0027 — Caller-identity capability (the ambient `identity` interface)

- Status: accepted
- Date: 2026-06-02

## Context

[ADR-0017](0017-auth-depth-reference-host.md) and [ADR-0026](0026-frontend-agnostic-identity-seam.md)
established an authenticated `Principal` (subject, roles, scopes, scalar claims) for every request,
from either a bearer JWT or a trusted forwarded-identity header. The host already threads that
`Principal` all the way to the guest boundary — it drives execute-authorization at every hop
(runs-as-caller, ADR-0008) and the per-property ACLs of the `object` capability
([ADR-0020](0020-declared-data-properties.md) / [ADR-0023](0023-object-data-capability.md)).

But a verb could not **read** its caller. There was no host capability exposing the identity. That
blocks the obvious next-step use cases: audit logging ("alice called this"), per-user data keying
("my todos"), and personalization — all of which the protocol's run-as-caller model otherwise
invites.

The `Principal` is already in `HostState`; what was missing was a WIT surface to read it.

## Decision

Add a new WIT interface **`rest-act:plugin/identity`** (in a new `wit/identity.wit`, same frozen
`rest-act:plugin@0.1.0` package — additive, exactly like `object` in ADR-0023; `world.wit` stays
byte-unchanged) and a world `plugin-identity` (= `plugin` + `identity`). The interface:

```wit
interface identity {
  subject:      func() -> option<string>;          // none when anonymous
  is-anonymous: func() -> bool;
  roles:        func() -> list<string>;
  scopes:       func() -> list<string>;
  claim:        func(name: string) -> option<string>;  // scalar token claims
}
```

The fields mirror exactly what the canonical subject matchers (`sub:`/`role:`/`scope:`/`claim:`,
ADR-0020) already consume, so a verb sees the same identity the ACL engine does.

### Sub-decision 1 — ambient, not gated

Unlike `compose` and `object`, `identity` is **ambient**: the host links it for any verb that
imports it with **no deploy-time grant, no `CapSet` bit, no attenuation, and no per-property ACL** —
the same posture as `host.log`. The reasoning:

- **It grants no authority.** The verb already executes *as* this caller (runs-as-caller). Learning
  the caller's own identity is not an escalation; it cannot do anything with the identity it could
  not already do.
- **The value cannot leak.** The sandbox has no `wasi:sockets`/`wasi:http`/`wasi:filesystem` egress.
  The only sinks are the response (which goes back to that same caller), `host.log` (server stderr),
  and `object.set` (the caller's own ACL-gated data). None is exfiltration.
- **Consistency down the tree.** The `Principal` flows unchanged through composition, so a composed
  sub-verb reads the same caller as the root — no attenuation is meaningful for read-only identity.

A verb still *imports* the interface to call it (unavoidable for a wasm component), so `identity`
remains visible in the verb's capability manifest (`interfaces`) and discovery — it is ambient like
`host`, which is likewise always available yet not named in the gated-world taxonomy. The standalone
`plugin-identity` world is added for a leaf verb that wants only the caller; the `plugin-object` and
`plugin-object-compose` worlds also gain the `identity` import (the per-user-data case is the
headline use), and the reference host binds the latter as its superset world.

**Alternative considered — gate it like `object`** (a `CapSet` bit + per-verb grant + attenuation).
Rejected: it adds machinery (grant plumbing, discovery reporting, attenuation) to protect a
read-only value that grants no authority and cannot leave the sandbox. Deny-by-default is about
*authority*; identity is *information about the already-fixed caller*. (The privacy calculus changes
if/when egress is added; gating identity is then a one-line `CapSet` addition behind this same seam.)

### Sub-decision 2 — all three tiers

The capability is exposed uniformly:

- **wasm components** call `identity::{subject,is-anonymous,roles,scopes,claim}` directly (see the
  `identity-probe` example, which targets `plugin-identity`).
- **JavaScript** (ADR-0024): the QuickJS runner exposes a `caller` global —
  `caller.subject()` / `caller.isAnonymous()` / `caller.roles()` / `caller.scopes()` /
  `caller.claim(name)` — bridging the WIT import, like `obj`/`compose`.
- **Python** (ADR-0025): the monty runner exposes `caller` as a host dataclass with the snake-case
  methods `caller.subject()` / `caller.is_anonymous()` / `caller.roles()` / `caller.scopes()` /
  `caller.claim(name)`.

Because identity is ambient, every script gets `caller` with no grant. Rebuilding the two runners
changes their content hashes (the untrusted-script TCB); any `RESTACT_JS_RUNNER_SHA` /
`RESTACT_PY_RUNNER_SHA` pins must be refreshed.

## Consequences

- The host implements one trivial `identity::Host` (reads `self.principal`) with no gating, mirroring
  `host::Host::log`. No changes to `CapSet`, `DeployOptions`, the registry, or persistence.
- **Process isolation works for free**: the worker already carries the full principal — subject,
  roles, scopes, *and* claims (`WireRequest` in `process_exec.rs`, reconstructed in `run_worker`) —
  for the ACL checks, so `claim()` resolves identically on both backends.
- Discovery advertises a new optional feature **`caller-identity`**; a source-language verb lists
  `rest-act:plugin/identity` in its effective interfaces; a leaf verb importing only identity reports
  world `plugin-identity`.
- The `rest-act:plugin@0.1.0` freeze holds: additive interface + worlds, `world.wit` byte-unchanged,
  already-compiled components keep linking (the host binds a superset of their imports).
- Coverage: `identity-probe` + `caller_identity_wasm_tier` / `js_caller_identity` /
  `py_caller_identity` (in-crate HTTP tests), plus `auth-test.sh` (real-binary bearer +
  forwarded-header round-trip) and `spike-smoke.sh` (anonymous path + discovery feature).

## Addendum (2026-06-11) — `groups()`

[ADR-0032](0032-canonical-verb-policy-matchers.md) added `Principal.groups` (a `groups` JWT claim
on the HS256/OIDC paths + `RESTACT_TRUSTED_GROUPS_HEADER` on the forwarded-header path) for the
`group:` *policy* matcher, but did not extend this WIT interface — a verb could read its caller's
roles and scopes but not groups. Requested by the MOO demo (an `:accept` veto admitting
`group:builders` had to be expressed in the data plane instead).

The interface gains one function, mirroring `roles`:

```wit
groups: func() -> list<string>;
```

- **Additive, post-freeze** — exactly the ADR-0033 precedent: interfaces outside the byte-frozen
  `world.wit` may gain functions; already-compiled components (importing the original five-function
  subset) keep linking unchanged.
- **Same ambient posture.** Groups are part of the already-fixed caller; Sub-decision 1's reasoning
  applies unchanged.
- **Its own feature token, `caller-groups`.** A component importing `groups` cannot link on an older
  host that provides only the original five functions, so clients need a discovery signal distinct
  from `caller-identity` (which keeps meaning the original surface).
- **All three tiers**, as in Sub-decision 2: wasm `identity::groups()`, JS `caller.groups()`, Python
  `caller.groups()`. Both runners are rebuilt (TCB content change — refresh any
  `RESTACT_JS_RUNNER_SHA` / `RESTACT_PY_RUNNER_SHA` pins); process isolation again works for free
  (`WireRequest` already carries groups).
- Coverage: `groups` commands in `identity-probe` + the three tier tests, `auth-test.sh` (JWT
  `groups` claim round-trip), `spike-smoke.sh` (token + anonymous-empty), and the conformance
  `IDENT/GROUPS` check gated on `caller-groups`.
