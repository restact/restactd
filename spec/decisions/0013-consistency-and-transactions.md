# ADR-0013 — Verb invocation is the unit of consistency

- Status: accepted
- Date: 2026-05-29

## Context

Stateful applications — and especially user-built worlds (LambdaMOO/Second Life) — need a defined
consistency model: persistent shared object state, atomic multi-object changes (give X from A to
B), and isolation when verbs run concurrently. The draft had single-resource `ETag` concurrency but
no contract for what a verb can rely on when it mutates state. LambdaMOO's defining property is that
a task is a transaction.

## Decision

Make the **verb invocation the unit of consistency**, reusing constructs already in the spec:

- **Atomic.** All data a verb mutates (its bound object + anything it changes via host
  capabilities) commits on normal return and rolls back on trap / limit-failure. (A verb already
  either returns or traps; we extend trap to discard writes.)
- **One tree = one transaction.** A same-server composition tree commits/rolls back together —
  mirroring the single shared budget ([ADR/§8]). Cross-server calls are *separate* transactions
  (no distributed transaction); end-to-end retry uses idempotency keys.
- **Isolated.** Default is serializable, implemented optimistically: a conflict aborts (and the
  server MAY retry); unresolvable conflict → `409`. `ETag`/`If-Match` is the client-facing,
  single-object case of the same mechanism. A verb MAY declare tolerance for weaker isolation.
- **Verbs are stateless.** No state survives between invocations; all persistence is in object
  data. (States the model explicitly; also the right model for the world case.)
- **Mechanism is host-defined.** The spec fixes only the observable contract, not the storage
  engine, durability, or distributed-consistency implementation.
- **References (re: #3).** Atomicity covers the objects an invocation actually mutates (by path).
  Cross-object references are expressed as links ([ADR-0011]); referential integrity (cascades,
  etc.) is application-defined, NOT core.

## Rationale

- It is the single most valuable guarantee for stateful/MOO use, and it is LambdaMOO-faithful.
- It reuses existing semantics (verb = unit, trap = rollback, tree = shared budget → shared txn,
  ETag = single-object case), so it adds a contract, not new machinery.
- Keeping the mechanism host-defined preserves leanness and lets simple hosts implement the minimum.

## Consequences

- A short "Consistency and Transactions" section in the draft and a note in `concepts.md`.
- `409` is reused for unresolved write conflicts; `412` remains the client `If-Match` case.
- Triggered/scheduled invocations ([ADR-0014]) are each their own transaction.
