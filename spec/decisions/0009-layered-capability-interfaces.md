# ADR-0009 — Layered capability interfaces

- Status: accepted
- Date: 2026-05-29

## Context

A trivial business verb needs almost no host access; a LambdaMOO-grade verb needs a rich
"world" API (read/write `this`, traverse parents, list children, call other verbs). Baking the
rich API into the core would make the spec heavy and every host implement everything.

## Decision

Host capabilities are **layered WIT interfaces** a verb declares (deny-by-default) and a host
grants per policy:

- **minimal** — `log` only.
- **world** — the object-graph API for environment-grade use.
- **domain-specific** — additional interfaces (key-value, allow-listed egress, …).

The core protocol defines only the *declaration + granting mechanism*; each interface is
separately specified and versioned.

## Rationale

- Keeps the core small while allowing the grand use case — the project's central design tension.
- A verb's imported interfaces are an exact, auditable capability manifest.
- Hosts implement only the layers they support and advertise them via discovery.

## Consequences

- The `world` interface is a significant, separately-specified WIT package (designed for a clean
  WASI 0.3 async upgrade).
- Discovery/`OPTIONS` must report which capability interfaces a host grants.
- The Phase 1 spike implements only `log` + a gated `compose.invoke`; `world` is Phase 4+.
