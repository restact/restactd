---
status: accepted
summary: >-
  Consistency is an advertised level, never a mandate: eventual, conditional, atomic-invocation or
  transactional. A server must not claim a level it does not provide, and a verb may require a
  minimum level.
---
# ADR-0013 — Consistency is an advertised level, not a mandate

## Context

Stateful applications — and especially user-built worlds (LambdaMOO/Second Life) — need a defined
consistency model: persistent shared state, atomic multi-object changes, isolation under concurrency.
But REST/ACT must also run across a wide implementation range: from a **stateless
function-as-a-service** deployment backed by eventually-consistent external storage, to a
**monolithic** server with a serializable transactional store.

## Decision

Define a **vocabulary of consistency levels** and require a server to **advertise** the level it
provides (it MUST NOT claim a level it does not provide). From weakest to strongest:

- **eventual** — only the backing store's guarantees; a read may not reflect a prior write.
- **conditional** — single-resource operations are immediately consistent and support `ETag` /
  `If-Match` optimistic concurrency (draft §Concurrency).
- **atomic-invocation** — all data a single verb invocation mutates is atomic (commit on return,
  discard on trap/limit failure).
- **transactional** — additionally, a same-server composition tree is one atomic, serializable
  transaction (mirroring the single shared budget); conflicts abort/retry, unresolved → `409`.

A verb MAY declare a minimum required level; a server that cannot meet it refuses the verb
([ADR-0015](0015-conformance-minimal-core.md)). The levels describe **observable guarantees
only** — storage engine, durability, and replication/distributed-consistency are
implementation-defined. Cross-server invocations are always independent; end-to-end retry uses
idempotency keys. Verbs are **stateless**; persistence is in object data. References are links with
application-defined integrity, not core.

The reference host advertises `conditional` by default and `atomic-invocation` under
`RESTACT_CONSISTENCY=atomic-invocation` ([ADR-0046](0046-atomic-invocation-consistency.md));
conditional writes and compare-and-set are
[ADR-0061](0061-atomic-conditional-writes-and-cas.md).

## Alternatives considered

Mandating that every verb invocation is an atomic, serializable transaction would make the FaaS
case non-conformant or force heavy machinery, and would prescribe implementation. Advertising a
level defines the guarantee without prescribing how it is achieved.

## Rationale

- Supports the full implementation range (FaaS eventual ↔ monolith serializable) without
  prescribing mechanism or assuming immediate-vs-eventual.
- The strong levels are exactly the LambdaMOO-faithful "verb/tree = transaction" model — preserved,
  but as an *advertised capability* rather than a global mandate.
- Reuses existing constructs (verb = unit, trap = rollback, tree = shared budget, `ETag` = the
  single-object case).

## Consequences

- The draft's "Consistency" section defines the levels and the advertise-don't-mandate rule;
  consistency level is part of discovery and the conformance model.
- `409` = unresolved write conflict (transactional level); `412` = client `If-Match` failure.
