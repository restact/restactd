---
status: accepted
amends: [199]
summary: >-
  With policy inheritance on, a write that makes an object newly governed by a marked anchor holds a lock on that
  anchor while it stores, so it and a DELETE of the anchor run one after the other. A write whose governing anchor
  changed before it could take the lock is refused 409 conflict. The delete's descendant walk reads a fresh index.
---
# ADR-0209 — A write below a governing anchor holds the anchor (restactd#2262)

**Status.** Accepted 2026-12-22 (Chris: the losing write is refused `409` `conflict` with nothing stored, and creations
under one marked anchor take turns on the filesystem and in-memory stores; proposed 2026-12-21) · **Date:** 2026-12-21 · **Amends:** ADR-0199 (its open creation race) · **Feature token:** none;
the rule is part of `object-policy-inheritance` · **Driven by:** restactd#2262 · **Relates to:** ADR-0046, ADR-0050,
ADR-0062, ADR-0072, ADR-0077, ADR-0085, ADR-0118, ADR-0185. No `wit/`, x-restact schema, draft or registry change.

## Context

ADR-0199 refuses the `DELETE` of a marked anchor (`$policy` with `inherit: true`) while a stored descendant takes its
policy from it. The delete walks the descendants and removes the anchor under the anchor's write lock. As ADR-0199 left
it, two things let an object end up below a deleted anchor, with no policy, readable by anyone.

- **The locks do not meet.** A creating write holds the new object's lock and not the anchor's. A creation that passed
  the anchor's `write` policy before the walk can store its object after the removal. Clearing a descendant's
  `$policy`, or removing the marker from an anchor nested below, races the delete the same way.
- **The walk can read an old index.** The filesystem store caches the list of object paths and drops the cache when it
  writes, or when an isolation worker exits. A verb in a worker can create an object below the anchor and keep
  running. Until that worker exits, the parent's walk does not see the object. No overlap of locks is involved, and the
  verb's author chooses how long the worker runs.

The Objects draft says a server SHOULD make the check and the removal one step. It does not say what a write that
loses to the delete gets.

## Decisions

These apply on a host with `RESTACT_POLICY_INHERITANCE` on. With it off, nothing changes.

**D1. Which writes hold the anchor.** A write is newly governed when, comparing the stored attributes before and after
it, either the object ends without a `$policy` and was absent or had one before, or the object was a marked anchor and
no longer is. Such a write holds a lock on the nearest marked anchor above the object from before it re-checks that anchor
until it is stored. Apart from a bound creation that ends up storing nothing (D2), no other write takes the lock: an
ordinary update, a creation that carries its own `$policy`, a
reown, and a creation with no marked anchor above it are as before. The rule covers the data plane, binary values, the
`object` capability at both consistency levels, native verbs and seeding, in-process and in a worker.

**D2. Two passes.** The anchor is known only once the object has been read under its own lock, and locks are taken in one
sorted acquisition. The write therefore runs under the object's lock first. On the data plane, and in a write a verb
makes at the call (`set-at` or `set-bytes-at` on another object at the `conditional` level, or `set-at-if`), a write
that passes every authorization, precondition and size check and turns out to be newly governed stops before the
ancestor-creation and storage checks and before it has stored, stamped or published anything. A bound `object.set` commit asks earlier, right after the creation gate and before it decides which names it
may write or checks the size, so a creation whose names would all be dropped can still take the second pass or be
refused `409`. An atomic commit asks after it has checked the whole set, the ancestor-creation check included, and
before it stores or publishes anything. The write then releases its locks, takes the object's lock and the anchor's
together, and runs again from the start. The second pass reads the object and the anchor again and repeats every check.
There is no third pass. An atomic write set asks for all its anchors at once, so one second pass holds them all. The
passes are in `wasm_exec/governor_hold.rs`.

**D3. A changed anchor refuses the write.** If the object is still newly governed on the second pass and its nearest
marked anchor is not the one the first pass found (there is none, or it is another), the write is refused `409`
`conflict` and stores nothing. The detail says that the policy governing the object changed during the write, and names
neither the anchor nor any other object. A refusal the second pass finds on its own comes first. The data plane and a
write made at the call answer it (`404`, `403`, `412`, governed creation's `403` included). At commit, an authorization
refusal drops the write as any commit-time one does (the whole set under atomic invocation) and the call succeeds (a
set holding a verb's delete answers `409` `conflict` instead, ADR-0208 D5). A write made at the call gets the `409` as its own error, code `conflict`. When a verb's writes are committed after
it returns, the `409` fails the invocation, as `ancestor-claim` does: the bound and `@shared` writes
are dropped and an atomic set is discarded whole, while conditional writes that already landed stay. A native verb's
commit refused this way also answers the caller `409` `conflict`, whatever the verb returns. The Objects draft does not
say what the losing write gets; `conflict` is this host's choice, the code it already answers when a policy write races a
reown.

**D4. The nearest anchor is enough.** While it is held it cannot be deleted, un-marked or rewritten. An anchor that
appears nearer to the object has its own delete and its own walk, which either finds the object or ran before the object
existed; the object then falls to the anchor that is held.

**D5. Shared mode.** `Coordinator` gains `with_locks_shared(exclusive, shared, body)`. Its default takes every key
exclusively. PostgreSQL overrides it with `pg_advisory_lock_shared` for the shared keys, on the same connection and in
the same sorted order, so creations under one anchor do not wait for each other across nodes. A key in both lists is
taken once, exclusively. In-process and file locks keep the default: the in-process stripes are plain mutexes, and a
stream of shared `flock` holders can starve the owner's exclusive request. So on the filesystem and in-memory stores,
creations under one anchor take turns.

**D6. The walk reads a fresh index.** The descendant walk drops the store's cached path list before its first page. It
holds the anchor's lock, so every write that held that lock before it has finished. This is one more parse of the index
file on the filesystem store and nothing on the others.

## Alternatives considered

- **Take the anchor's exclusive lock for every creation.** Correct and simpler, and what the default of D5 does. On
  PostgreSQL it serializes every creation under a workspace across all nodes, and each waiting writer holds one of the
  lock pool's connections.
- **Check the anchor again just before storing, under the object's lock.** The delete can still fall between the check
  and the write.
- **Store, verify, undo.** The object is public in between and its event has gone out.
- **Make the check part of the store's write.** The delete's walk would have to join the same transaction, on three
  stores, two of which have none.
- **Read the object before locking, then take both locks at once.** It adds a read to every update to save a pass on some
  creations.
- **Lock every ancestor.** More locks, and no case D4 leaves open.
- **Store the object ungoverned when its anchor is gone,** as a request sent after the delete would. The order is
  legitimate, but the caller asked to create inside a private tree and would get a public object.
- **Answer `503` `unavailable`.** Nothing failed, and the code invites a blind retry, which would then store the object
  ungoverned.
- **Retry against the new anchor.** Unbounded while anchors change, and it stores the object under a policy the caller
  did not see.

## Consequences

- A creation and a delete of its anchor are ordered. Creation first: the delete answers `409` `governing-anchor`. Delete
  first: the creation answers `409` `conflict`, or, with governed creation on and no anchor left, that rule's own refusal
  (D3). A cleared `$policy` and an un-marked nested anchor are ordered the same way.
- A creation below a marked anchor runs its checks twice. On PostgreSQL that is one more
  acquisition and release of the locks and one more read of the object and its ancestors. An ordinary update pays none.
- In-process and with file locks, creations below one anchor take turns. The filesystem store already serialized most of
  a creation, but not the bytes of a binary value: binary creations below one anchor serialize on the filesystem store,
  so two large ones write one after the other. With the in-process coordinator, a verb bound to the anchor can also wait
  for a creation below it when it loads the anchor's data.
- A creation below an anchor waits for a write to the anchor, and for a delete's walk of up to 10,000 objects. On
  PostgreSQL the wait is bounded by `RESTACT_PG_STATEMENT_TIMEOUT_MS` and `RESTACT_PG_OP_TIMEOUT_MS` (only the second when
  the first is `0`), as for any contended object.
- A caller the anchor does not admit is refused before the anchor's lock is requested, so the answer's timing tells it
  nothing about the anchor.
- A write still uses one connection of the PostgreSQL lock pool.

## Channel reach (consumer ADR-0052)

Host-side. The HTTP API gains one cause for the existing `409` `conflict`; no token, header or body member is new.
`restact mcp` passes the problem document through unchanged. The data-plane and error-code cheat-sheets of the plugins
describe the answer.

## Residual risk

- The owner of an anchor can still remove its `$policy` or marker, which changes what governs the objects below it
  (ADR-0199 D5).
- A PostgreSQL lock connection lost during a write releases its locks early, as for every write.
- A crash of the filesystem store between an object's file and the index leaves an object that neither a listing nor the
  walk finds until it is written again.
- Listings in the parent of an isolating host still show a worker's new objects only after the worker exits (ADR-0077).

## References

- ADR-0062 (inherited policy, the creation rule), ADR-0085 (governed creation), ADR-0199 (deleting a governing anchor)
- ADR-0046 (atomic invocation), ADR-0050 (coordinator), ADR-0072 (file locks), ADR-0077 (index cache)
- draft-byrd-restact-objects, "Deleting a governing anchor"
- `host/src/coordinator.rs`, `host/src/pg/coordinator.rs`, `host/src/wasm_exec/anchor_delete.rs`,
  `host/src/wasm_exec/governor_hold.rs`, `host/src/wasm_exec/data.rs`, `host/src/wasm_exec.rs`
