---
status: accepted
summary: >-
  REST:ACT is a single tree of objects addressed by path, and the path hierarchy is the
  inheritance chain. A verb resolves by walking from the leaf to the root, runs bound to the leaf,
  and a descendant overrides an inherited verb.
---
# ADR-0005 — Objects, verbs, and the path tree (inheritance)

## Context

A motivating use case is whole user-built interactive environments (spiritually LambdaMOO /
Second Life), where people create both content *and* programming — made newly feasible because
AI lowers the coding burden. Designing for that grand case should make the common business cases
fall out for free. LambdaMOO's data model (objects with properties + verbs, single inheritance
via a parent chain, owner + permission bits) is a proven fit.

## Decision

Unify REST:ACT on a single tree of **objects** addressed by path:

- A resource at a path is an **object**; its representation is its **data** (properties); verbs
  are addressed off it.
- The **path hierarchy is the inheritance chain.** Invoking `/a/b/c:verb` resolves the verb by
  searching `c`, then `b`, then `a`, then `/`, and runs the first match **bound to `c`** (`this`
  = c). Within one level the most specific match wins (a literal segment beats `{id}`) —
  refined by [ADR-0029](0029-resolution-most-specific-match.md). Verbs (and, by convention,
  properties) are inherited from ancestors.
- Writing a verb/property on a descendant **overrides** the inherited one (prototype semantics).

## Rationale

- One organizing structure (the object tree) serves both trivial APIs (shallow, no inheritance)
  and rich worlds (deep hierarchies with shared behavior) — no separate "framework" needed.
- `/animals/dogs/fido:noise` runs `noise` on `fido` if present, else `dogs`, else `animals`.
- It maps cleanly onto the WASI capability model: a verb is granted a handle to `this` and
  perm-checked access up the parent chain.

## Consequences

- Verb resolution is an ordered walk; the Internet-Draft defines it precisely (first-match,
  bound-to-leaf, override-on-write).
- The rich "object-graph" access (read/write `this`, traverse parents, list children, call other
  verbs) is provided by a *layered* capability interface
  ([ADR-0009](0009-layered-capability-interfaces.md)), not the core, so simple hosts stay simple.
- Pairs with [ADR-0006](0006-verbs-are-objects-with-properties.md) (verbs are themselves
  addressable objects with properties).
