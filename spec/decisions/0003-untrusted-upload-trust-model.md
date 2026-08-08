# ADR-0003 — Assume untrusted end-user uploads from day one

- Status: accepted
- Date: 2026-05-28

## Context

REST/ACT's motivating vision is end users (and their AI assistants) uploading verbs that run
server-side, invoked by *other* users. We could have started with a lighter "operator-curated
modules" model and deferred the abuse surface. We chose not to.

## Decision

The v1 trust model is **untrusted end-user uploads**. Any authenticated user may upload a verb
that others invoke. The full sandbox + abuse-mitigation stack is **in scope for v1**, not
deferred.

## Rationale

- It is the truest expression of the project's purpose; a curated-only v1 would validate a
  different, easier problem and risk a protocol that doesn't actually survive its real use case.
- Designing the security model first prevents retrofitting it (notoriously failure-prone).

## Consequences

In scope from the start:

- **Sandbox:** deny-by-default capabilities (WIT world); no filesystem/sockets by default.
- **Resource limits:** epoch (wall-clock) + optional fuel (CPU) + memory limiter; bounded
  stack; per-tenant OS-process isolation as defense-in-depth.
- **Quotas / denial-of-wallet:** per-tenant CPU-second + invocation budgets, fail-closed circuit
  breakers, billing caps; a single *shared* budget across a composition call tree.
- **Upload pipeline:** size cap, structural validation, import allow-listing, static scan,
  Sigstore signing tied to uploader identity, content-addressed storage.
- **Authority:** the three-party (platform / owner / visitor) model (concepts §7).

The Internet-Draft's Security Considerations must *honestly* flag the unsolved problems:
in-process Spectre, JIT/AOT compiler bugs in the TCB, metering calibration as an attack
surface, undetectable malicious AI-generated code, memory-unsafe guest languages, and
cross-user authority confusion.

> **Annotation, 2026-08-08 (historical note; the decision above is unchanged).** One in-scope item
> above landed weaker than this ADR states it, and the record should say so rather than leave the
> two documents disagreeing. **"Sigstore signing tied to uploader identity"** is written here as a
> v1 in-scope commitment; in the draft it became a **SHOULD** in §Security Considerations
> ("Supply chain and AI-generated code": servers SHOULD content-address and sign stored modules,
> record provenance tied to the uploader's identity, and complement static checks with runtime
> behavioral monitoring) — technology-neutral, no named signing system, and not a conformance
> requirement. The reference host implements the content-addressing and provenance halves; it does
> not sign. The softening was deliberate: a protocol specification should not mandate one
> ecosystem's signing infrastructure, and a MUST no implementation satisfies is worse than an
> honest SHOULD. The rest of the in-scope list stands as written and shipped. This ADR's own
> closing paragraph — that the draft must *honestly* flag what is unsolved — is what makes this
> annotation the consistent outcome rather than a retreat from it.
