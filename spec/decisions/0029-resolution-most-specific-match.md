# ADR-0029 — Verb resolution within a level: most-specific match (literal beats wildcard)

- Status: accepted
- Date: 2026-06-06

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

Both patterns have length 2 and both match the concrete path `counters/2` at the **same** depth. The
depth-only rule does not separate them, and the original code (`registry.rs::resolve`) fell through
to "the first matching entry in the registry's `Vec`," with no tiebreak preferring the literal.

That `Vec` is rebuilt from `Store::deployments()`, which returned records in **`HashMap` iteration
order** — randomized per *process* by Rust's `RandomState`. In-process this is invisible (the
registry is built once and the arbitrary-but-frozen choice never changes). Under the
process-isolation backend ([ADR-0019](0019-process-isolation-backend.md)), **every request is a
fresh worker process** that reloads the registry, so each request drew a new random ordering of the
two definitions. The observed symptom: invoking `counters/2:increment` repeatedly alternated between
the `+2` override and the `+1` wildcard (`2,1,2,1,…`) — resolution flapping with the per-process hash
seed. Two verbs declaring the same data property name on different patterns of one object had the
identical latent non-determinism in the property-declaration walk
([ADR-0023](0023-object-data-capability.md)'s `resolve_property`).

## Decision

**Within a single ancestry level, the most-specific matching definition wins; a literal segment is
more specific than a `{id}` wildcard.** Specificity is the count of literal (non-wildcard) segments
in the pattern — among the equal-length patterns that match a concrete path at one level, the one
with the most literals is selected (`counters/2` overrides `counters/{id}`). Resolution no longer
depends on definition or storage order.

- **The cross-level rule is unchanged.** The ancestor walk still prefers the **deepest** matching
  level first (a longer, more deeply nested path beats a shorter one), *then* applies the
  within-level specificity tiebreak. A deeper wildcard still beats a shallower literal — depth
  dominates, exactly as before; specificity only orders candidates that tie on depth.
- **No genuine ties.** Two *distinct* equal-length patterns that match the same concrete path and
  have the same literal count would have to differ only at literal positions whose values are pinned
  by that concrete path — i.e. they are the same pattern. `insert` already dedups identical
  `(pattern, verb)` definitions, so the most-specific match at a level is unique.
- **Applied uniformly.** The tiebreak is centralized in one `most_specific` helper used by verb
  resolution (`resolve`/`resolve_def`/`info`) **and** the data-property declaration walk
  (`resolve_property`), so the bare-object data plane and `object.get-at` pick the same
  most-specific declaration deterministically.
- **Defense in depth.** `Store::deployments()` (both `MemStore` and `FsStore`) now returns records
  **sorted by route**, so the rebuilt registry is reproducible across restarts and isolation workers.
  This is belt-and-suspenders — correctness no longer relies on it, but it removes the underlying
  non-determinism so no future order-dependent code can silently reintroduce the bug.

## Consequences

- **Deterministic, intuitive override.** A concrete-instance verb (`counters/2:increment`) reliably
  shadows the collection-wide wildcard (`counters/{id}:increment`) on both executor backends and
  across process boundaries — the behavior an author expects from "define a more specific verb."
- **Spec gap closed.** The draft's §Verb Resolution and Inheritance now states the within-level
  specificity rule explicitly (it previously specified only the depth walk). `spec/concepts.md` gains
  a one-line note. The MUST-NOT-depend-on-order clause makes the rule testable in the black-box
  conformance suite.
- **Relation to [ADR-0020](0020-declared-data-properties.md) `property_conflict`.** That check
  rejects two verbs on the *same* pattern declaring the same property (a genuine ambiguity). Two
  verbs on *different* patterns of one object (`counters/{id}` vs `counters/2`) declaring the same
  name are **not** a conflict — they are now resolved by specificity, the most-specific object's
  declaration (and its ACL) winning, consistent with verb resolution.
- **Frozen WIT untouched.** This is host resolution semantics, not a guest capability — `wit/` and
  the capability surface are unchanged.
- **Tests.** `registry.rs` gains `resolve_literal_overrides_same_depth_wildcard`, which asserts the
  literal wins under *both* insertion orders (the order-independence the bug violated).
