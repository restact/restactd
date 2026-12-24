---
status: accepted
summary: >-
  Within one ancestry level the most-specific matching verb definition wins: a literal beats a `{id}`
  wildcard at the first segment, from the left, where the patterns differ (`counters/2:increment`
  shadows `counters/{id}:increment`; amended by ADR-0118). Depth still dominates; the rank orders only
  same-depth candidates, and an uploaded verb outranks a native one at the same pattern (ADR-0052).
---
# ADR-0029 — Verb resolution within a level: most-specific match (literal beats wildcard)


## Context

[ADR-0005](0005-objects-verbs-inheritance.md) made the path hierarchy the single-inheritance chain:
invoking `:verb` on `/a/b/c` searches `c`, then `b`, then `a`, then the root, and runs the first
definition found, bound to `c`. The draft (§Verb Resolution and Inheritance) states this as "the
first object on which the verb is defined." Both the prose and [ADR-0005](0005-objects-verbs-inheritance.md)
ranked candidates **only by depth** (how far up the chain), and were silent on a case the
reference implementation actually produces.

A verb definition is not addressed by a single concrete object but by a **path pattern**: a segment
is either a literal object name or a single-segment **wildcard** `{id}` that matches any one
concrete segment (the bound-verb / entity form — [ADR-0006](0006-verbs-are-objects-with-properties.md),
draft §Addressing). So *one level of the hierarchy can hold more than one matching definition*. For
a request on `/counters/2`:

- `counters/{id}:increment` — pattern `[counters, {id}]`, the collection-wide entity verb
- `counters/2:increment` — pattern `[counters, 2]`, an override pinned to one instance

Both patterns have length 2 and both match `counters/2` at the **same** depth, so a depth-only rule
does not separate them. Storage order differs per process (the registry is rebuilt from
`Store::deployments()`), and under the process-isolation backend
([ADR-0019](0019-process-isolation-backend.md)) every request is a fresh worker that reloads it — so
without a tiebreak, resolution was non-deterministic across requests. Two verbs declaring the same
data property name on different patterns of one object had the identical latent non-determinism in
the property-declaration walk ([ADR-0023](0023-object-data-capability.md)'s `resolve_property`).

## Decision

**Within a single ancestry level, the most-specific matching definition wins; a literal segment is
more specific than a `{id}` wildcard.** Among the equal-length patterns that match a concrete
path at one level, the patterns are compared segment by segment from the left; at the first segment
where one has a literal and the other a wildcard, the literal wins (`counters/2` overrides
`counters/{id}`, and `ws/1/{id}/{id}` overrides `ws/{id}/pages/{id}`; [ADR-0118](0118-ancestor-claims-and-verb-shadowing.md)). Resolution does not
depend on definition or storage order. At equal specificity an uploaded verb outranks a native
(host-implemented) one: the rank is `(leftmost-literal order, is_uploaded)` ([ADR-0052](0052-native-verbs-and-embedding-api.md)).

- **The cross-level rule is unchanged.** The ancestor walk still prefers the **deepest** matching
  level first (a longer, more deeply nested path beats a shorter one), *then* applies the
  within-level tiebreak. A deeper wildcard still beats a shallower literal — depth
  dominates, exactly as before; the tiebreak only orders candidates that tie on depth.
- **No genuine ties.** Two *distinct* equal-length patterns that match the same concrete path differ
  somewhere in whether a segment is a literal or a wildcard (literals they share are pinned by the
  path), so the leftmost such segment decides. `insert` already dedups identical
  `(pattern, verb)` definitions, so the most-specific match at a level is unique.
- **Applied uniformly.** The tiebreak is centralized in one `most_specific` helper used by verb
  resolution (`resolve`/`resolve_def`/`info`) **and** the data-property declaration walk
  (`resolve_property`), so the bare-object data plane and `object.get-at` pick the same
  most-specific declaration deterministically.
- **Defense in depth.** `Store::deployments()` (both `MemStore` and `FsStore`) returns records
  **sorted by route**, so the rebuilt registry is reproducible across restarts and isolation workers.
  Correctness does not rely on it; it removes the underlying non-determinism so no future
  order-dependent code can reintroduce the bug.

## Consequences

- **Deterministic, intuitive override.** A concrete-instance verb (`counters/2:increment`) reliably
  shadows the collection-wide wildcard (`counters/{id}:increment`) on both executor backends and
  across process boundaries — the behavior an author expects from "define a more specific verb."
- **Specified.** The draft's §Verb Resolution and Inheritance states the within-level specificity
  rule; `spec/concepts.md` carries a one-line note. The MUST-NOT-depend-on-order clause makes the rule
  testable in the black-box conformance suite.
- **Relation to [ADR-0020](0020-declared-data-properties.md) `property_conflict`.** That check
  rejects two verbs on the *same* pattern declaring the same property (a genuine ambiguity). Two
  verbs on *different* patterns of one object (`counters/{id}` vs `counters/2`) declaring the same
  name are **not** a conflict — they are resolved by specificity, the most-specific object's
  declaration (and its ACL) winning, consistent with verb resolution.
  Declared properties are the exception: matching declarations at one level add up ([ADR-0220](0220-property-rules-of-two-owners-add-up.md)).
- **Frozen WIT untouched.** This is host resolution semantics, not a guest capability — `wit/` and
  the capability surface are unchanged.
