---
status: accepted
summary: >-
  The trust model assumes untrusted end-user uploads: any authenticated user may upload a verb that
  others invoke, so the full sandbox and abuse-mitigation stack is in scope. Module signing is a
  draft SHOULD that the reference host does not implement.
---
# ADR-0003 — Assume untrusted end-user uploads from day one

## Context

REST:ACT's motivating vision is end users (and their AI assistants) uploading verbs that run
server-side, invoked by *other* users. We could have started with a lighter "operator-curated
modules" model and deferred the abuse surface. We chose not to.

## Decision

The trust model is **untrusted end-user uploads**. Any authenticated user may upload a verb
that others invoke. The full sandbox + abuse-mitigation stack is **in scope**, not deferred.

## Rationale

- It is the truest expression of the project's purpose; a curated-only model would validate a
  different, easier problem and risk a protocol that doesn't actually survive its real use case.
- Designing the security model first prevents retrofitting it (notoriously failure-prone).

## Consequences

In scope:

- **Sandbox:** deny-by-default capabilities (WIT world); no filesystem/sockets by default.
- **Resource limits:** epoch (wall-clock) + optional fuel (CPU) + memory limiter; bounded
  stack; opt-in per-request OS-process isolation as defense-in-depth
  ([ADR-0019](0019-process-isolation-backend.md)).
- **Quotas / denial-of-wallet:** per-tenant fuel, invocation-count and storage quotas
  ([ADR-0057](0057-windowed-quota.md)), fail-closed in process (the PostgreSQL cross-node quota
  read fails open, [ADR-0050](0050-postgres-active-active-backend.md)); a single *shared* budget across a
  composition call tree.
- **Upload pipeline:** size cap, structural validation, import allow-listing,
  content-addressed storage and uploader provenance. Module signing is a SHOULD in the draft
  (§Security Considerations, "Supply chain"), technology-neutral and not a conformance
  requirement; the reference host does not sign, and runs no static scan beyond the import
  allow-list.
- **Authority:** the three-party (platform / owner / visitor) model (concepts §7).

The Internet-Draft's Security Considerations must *honestly* flag the unsolved problems:
in-process Spectre, JIT/AOT compiler bugs in the TCB, metering calibration as an attack
surface, undetectable malicious AI-generated code, memory-unsafe guest languages, and
cross-user authority confusion.
