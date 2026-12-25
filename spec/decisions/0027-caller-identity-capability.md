---
status: accepted
summary: >-
  A WIT interface `rest-act:plugin/identity` (`subject`/`is-anonymous`/`roles`/`scopes`/`groups`/`claim`)
  lets a verb read its caller. It is ambient and ungated like `host.log` (it grants no authority), exposed as
  `caller` in the JS and Python tiers, with feature tokens `caller-identity` and `caller-groups`.
---
# ADR-0027 — Caller-identity capability (the ambient `identity` interface)

Amended by [ADR-0173](0173-pairwise-caller-identity.md): Sub-decision 1 is superseded for the identifier and claims: a verb reads a pairwise subject by default, `claim()` is withheld except operator-listed names, and the interface stays ambient; roles, scopes and groups keep this record's reasoning.

## Context

[ADR-0017](0017-auth-depth-reference-host.md) and [ADR-0026](0026-frontend-agnostic-identity-seam.md)
establish an authenticated `Principal` (subject, roles, scopes, groups, scalar claims) for every
request. The host threads it to the guest boundary — it drives execute-authorization at every hop
(runs-as-caller, ADR-0008) and the per-property ACLs of the `object` capability
([ADR-0020](0020-declared-data-properties.md) / [ADR-0023](0023-object-data-capability.md)). A verb
also needs to **read** its caller: audit logging ("alice called this"), per-user data keying ("my
todos"), personalization. The `Principal` is already in `HostState`; what is missing is a WIT surface.

## Decision

Add a WIT interface **`rest-act:plugin/identity`** (`wit/identity.wit`, same frozen
`rest-act:plugin@0.1.0` package — additive, exactly like `object` in ADR-0023; `world.wit` stays
byte-unchanged) and a world `plugin-identity` (= `plugin` + `identity`):

```wit
interface identity {
  subject:      func() -> option<string>;          // none when anonymous
  is-anonymous: func() -> bool;
  roles:        func() -> list<string>;
  scopes:       func() -> list<string>;
  groups:       func() -> list<string>;            // feature `caller-groups`
  claim:        func(name: string) -> option<string>;  // scalar token claims
}
```

The fields mirror what the canonical subject matchers (`sub:`/`role:`/`scope:`/`group:`/`claim:`,
ADR-0020/ADR-0032) consume, but on a pairwise host (the
default, [ADR-0173](0173-pairwise-caller-identity.md)) `subject()` is a keyed name per verb owner and
`claim()` is withheld except operator-listed names. The interface also
carries `invoker` (a deploy-time `?invoker=1` grant, ADR-0084) (the one grant-gated function) and `actor`
(ADR-0109 D11; ambient, no deploy grant, discloses only the actor id);
"no grant" below describes the six functions above plus `actor`.

### Sub-decision 1 — ambient, not gated

Unlike `compose` and `object`, these functions are **ambient**: the host links them for any verb that
imports the interface with **no deploy-time grant, no `CapSet` bit, no attenuation and no
per-property ACL** — the same posture as `host.log`.

- **It grants no authority.** The verb already executes *as* this caller (runs-as-caller). Learning
  the caller's own identity is not an escalation.
- **The sandbox's own I/O cannot exfiltrate it.** The sandbox has no `wasi:sockets`/`wasi:http`/
  `wasi:filesystem`. The only sinks are the response (back to that same caller), `host.log` (server
  stderr) and `object.set` (the caller's own ACL-gated data). The gated `llm` capability (ADR-0095)
  is an explicit egress path that can carry a prompt to a third party; no ADR re-evaluates identity
  gating for it, so a verb granted `llm` may place identity in a prompt.
- **Consistency down the tree.** The `Principal` flows unchanged through composition, so a composed
  sub-verb reads the same caller as the root (on a pairwise host, under the name its own owner
  gets). Exceptions: a `runs_as=owner` frame (ADR-0044) reads the
  owner, and a lifecycle hook (ADR-0039) reads the registrant, not the visitor.

A verb still *imports* the interface to call it, so `identity` is visible in the verb's capability
manifest (`interfaces`) and discovery. The `plugin-identity` world serves a leaf verb that wants only
the caller; the `plugin-object` and `plugin-object-compose` worlds also gain the `identity` import,
and the reference host binds a superset world (`plugin-object-compose-event-llm`).

**Alternative considered — gate it like `object`** (a `CapSet` bit + per-verb grant + attenuation).
Rejected: it adds machinery to protect a read-only value that grants no authority and cannot leave the
sandbox on its own. Deny-by-default is about *authority*; identity is *information about the
already-fixed caller*. Should an egress path make that calculus change, gating identity is a one-line
`CapSet` addition behind this same seam.

### Sub-decision 2 — all three tiers

- **wasm components** call `identity::{subject,is-anonymous,roles,scopes,groups,claim}` directly (see
  the `identity-probe` example).
- **JavaScript** (ADR-0024): a `caller` global — `caller.subject()` / `isAnonymous()` / `roles()` /
  `scopes()` / `groups()` / `claim(name)` — bridges the WIT import.
- **Python** (ADR-0025): `caller` is a host dataclass with the snake-case methods (`is_anonymous()`,
  …, `groups()`, `claim(name)`).

Because identity is ambient, every script gets `caller` with no grant.

### `groups()`

ADR-0032 added `Principal.groups` (a `groups` JWT claim on the HS256/OIDC paths +
`RESTACT_TRUSTED_GROUPS_HEADER` on the forwarded-header path) for the `group:` policy matcher;
`groups()` exposes it to verbs, mirroring `roles`.

- **Additive, post-freeze** — the ADR-0033 precedent: already-compiled components importing the
  original five-function subset keep linking.
- **Same ambient posture** as Sub-decision 1.
- **Its own feature token, `caller-groups`.** A component importing `groups` cannot link on an older
  host, so clients need a discovery signal distinct from `caller-identity` (which keeps meaning the
  original surface).

## Consequences

- The host implements one trivial `identity::Host` (reads `self.principal`) with no gating. No changes
  to `CapSet`, `DeployOptions`, the registry or persistence.
- **Process isolation works for free**: the worker already carries the full principal — subject, roles,
  scopes, groups and claims (`WireRequest` in `process_exec.rs`) — so every function resolves
  identically on both backends.
- Discovery advertises the optional features **`caller-identity`** and **`caller-groups`**; a leaf
  verb importing only identity reports world `plugin-identity`.
- The `rest-act:plugin@0.1.0` freeze holds: additive interface + worlds, `world.wit` byte-unchanged.
- Rebuilding the two runners changes their content hashes (the untrusted-script TCB); any
  `RESTACT_JS_RUNNER_SHA` / `RESTACT_PY_RUNNER_SHA` pin must be refreshed.
- Conformance: `IDENT/GROUPS`, gated on `caller-groups`.
