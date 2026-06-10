# ADR-0040 — Property-value inheritance (declared `default` is read down the ancestry)

- Status: accepted, superseded-by ADR-0031
- Date: 2026-06-05
- Note: renumbered from ADR-0031 (which on `main` is "object-policy, property
  inheritance, accessor dispatch") when this branch merged — and **folded into that
  ADR-0031**, which is the canonical superset. `main`'s mechanism inherits an
  ancestor's stored value (and then the `default`) when a property declares
  `inherit: true`; this ADR's bare-`default` fallback is the special case of it.
  Retained for history; new work follows ADR-0031.

## Context

Data properties ([ADR-0020](0020-data-property-acls.md) / [ADR-0023](0023-object-data-capability.md))
let a verb declare named properties on its object with a `scope` (`instance`/`shared`), a `final`
(write-once) flag, per-property read/write ACLs, and an optional **`default`**. Declarations resolve
up the path hierarchy (`Registry::resolve_property`), exactly like verbs — a property declared on a
prototype object is in force for every descendant.

But the `default` field, though parsed and persisted end-to-end (`PropertyDefRecord` ↔ `PropertyDef`),
was **never consumed**: `prop_read` returned `map.get(name)` with no fallback, `object.get-at` read the
stored map directly, and the data-plane representation listed only stored attributes. So "declare a
default on the prototype; every instance inherits it until it sets its own" — the single most
characteristic MOO behavior (`$thing.description` defined once, overridden per object) and a natural
consequence of REST/ACT's ancestor-walk resolution — did not actually work.

This gap became load-bearing while building a world-building application on REST/ACT (a multiplayer
MOO, now maintained as a separate demo repo), whose objects now
live under prototype subtrees (`moo/room/{id}`, `moo/thing/{id}`, players at `moo/u/<subject>`) so the
ancestor walk does real work. Property-value inheritance is the data-side twin of verb override:
a value set on a prototype should be the default for every child, and a child storing its own value
should shadow it.

## Decision

When a **declared** property has no stored value on the object, fall back to the resolved
declaration's `default`. This is realized at every read path:

- **`prop_read`** (the bound `object.get`): `map.get(name).cloned().or_else(|| p.default.clone())`.
- **`object.get-at`**: after reading the target's stored value, fall back to the resolved
  declaration's `default` (the declaration is resolved at the *target* path, so a default on the
  target's prototype is inherited).
- **The data-plane representation** (`GET /v1/<obj>`, and therefore `read_mask` queries): a new
  `Registry::properties_for` enumerates every property declared on the object's ancestry
  (most-specific-first, deduplicated by name); for each instance-scoped, read-permitted property with
  a `default` and no stored value, the default is surfaced in the representation.

Semantics:

- The fallback applies only to **declared** properties — an undeclared property has no declaration to
  carry a default, so its behavior is unchanged (backward compatible).
- The read **ACL is applied first**: a read-denied property never leaks its default.
- A **stored value always shadows** the default (including a value of the empty string — presence, not
  truthiness, is the test).
- `shared`-scoped defaults follow the same rule against the single `@shared/<def>` value; they are not
  part of a concrete object's representation (consistent with ADR-0020) so the data-plane injection is
  limited to instance scope.

This is **additive and discovery-gated** under a new optional feature token, **`property-defaults`**,
advertised in the discovery document and added to the `featureToken` enum in
`openapi/x-restact-extension.schema.json`. A server that does not implement it simply does not
advertise it, and the gated conformance check (`OPT/PROPDEF-01`) skips. The frozen WIT world
(`rest-act:plugin@0.1.0`) is untouched — this is purely host read-path behavior over an existing
declared field.

## Consequences

- A prototype can establish a baseline value once (e.g. an `aura`/`condition` on `$thing`), inherited
  by every instance and overridable per object — the MOO model, expressed through REST/ACT's existing
  resolution rules rather than new surface.
- The previously dead `PropertyDef.default` becomes meaningful; no migration is needed because nothing
  relied on it being ignored.
- Conformance gains `OPT/PROPDEF-01` (default visible on a child, override shadows it); the demo
  declares an `aura` default on the root `moo:examine` verb and surfaces it through the Python
  `examine` verb and the data plane.

## Alternatives considered

- **Materialize defaults on write** (copy the default into each instance at create time): rejected —
  it loses the live-inheritance property (changing the prototype default would not affect existing
  instances) and writes data the client never set.
- **Default only in the verb read path, not the data plane**: rejected as incoherent — the noun and
  the verb must agree on what an object's property *is*; a default that `object.get` sees but
  `GET /v1/<obj>` omits would be a surprising split.
