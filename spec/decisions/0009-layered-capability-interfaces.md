---
status: accepted
summary: >-
  Host capabilities are layered WIT interfaces that a verb declares deny-by-default and a host
  grants per policy. The core defines only the declaration and granting mechanism, and each
  interface is specified and versioned separately.
---
# ADR-0009 — Layered capability interfaces

## Context

A trivial business verb needs almost no host access; a LambdaMOO-grade verb needs a rich
"world" API (read/write `this`, traverse parents, list children, call other verbs). Baking the
rich API into the core would make the spec heavy and every host implement everything.

## Decision

Host capabilities are **layered WIT interfaces** a verb declares (deny-by-default) and a host
grants per policy:

- **minimal** — `log` and `api-root` ([ADR-0204](0204-api-root-is-act.md) D4), plus the ambient `identity` capability
  ([ADR-0027](0027-caller-identity-capability.md)).
- **world** — the object-graph API for environment-grade use, realized as the `object`
  ([ADR-0023](0023-object-data-capability.md)), `event`
  ([ADR-0039](0039-lifecycle-hooks-and-events.md)) and `llm`
  ([ADR-0095](0095-typed-connectors-llm.md)) interfaces.
- **domain-specific** — additional interfaces (key-value, allow-listed egress, …).

The core protocol defines only the *declaration + granting mechanism*; each interface is
separately specified and versioned. Interfaces ship as additions inside the one `rest-act:plugin`
WIT package under its additive same-package rule, so existing components keep linking.

## Rationale

- Keeps the core small while allowing the grand use case — the project's central design tension.
- A verb's imported interfaces are an exact, auditable capability manifest.
- Hosts implement only the layers they support and advertise them via discovery.

## Consequences

- Each non-core interface is a separately specified WIT interface (designed for a clean WASI 0.3
  async upgrade).
- Discovery/`OPTIONS` must report which capability interfaces a host grants.
