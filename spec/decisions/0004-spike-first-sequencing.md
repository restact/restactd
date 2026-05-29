# ADR-0004 — Sequence spike → spec → implementation

- Status: accepted
- Date: 2026-05-28

## Context

The deliverables are an Internet-Draft spec, a reference implementation + SDK, an OpenAPI
extension, and a website. A pure spec-first order (write the RFC, then implement against it)
risks producing a spec with details that are awkward or impossible to implement — especially
given the hard security/resource-metering requirements (ADR-0003).

## Decision

Sequence the work as **spike → spec → implementation**:

1. A **security-aware tracer-bullet spike** — the smallest end-to-end slice that *survives
   hostile input* (upload → sandboxed invoke with time/memory limits + capability deny-by-default
   + content addressing + a minimal shared-budget composition path).
2. The **Internet-Draft v0**, written against what the spike proved; the spike's observed
   timings and ceilings seed the spec's recommended defaults.
3. The **OpenAPI `x-restact` extension** + frozen WIT contract.
4. The **hardened reference implementation**, then conformance suite, then website.

## Rationale

- A working tracer bullet turns unknowns (does epoch interruption actually stop a hostile loop?
  does import allow-listing reject `wasi:sockets`? does a shared budget halt a fan-out chain?)
  into measured facts before they are written as normative requirements.
- The spike is explicitly throwaway-grade in everything *except* its security spine, which is
  real and carried forward.

## Consequences

- Slightly later start on the formal spec text, in exchange for a spec that reflects reality.
- The spike has hard **adversarial exit criteria** (see task list / Phase 1) that must pass
  before spec authoring begins.
- "Standard drives code" provenance is preserved overall: the spike informs the spec, and the
  hardened implementation is then built to the spec and checked by the conformance suite.
