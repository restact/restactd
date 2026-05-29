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
