---
status: accepted
amends: [118, 199]
summary: >-
  With policy inheritance on, a write newly governed by a marked anchor holds a lock on that anchor while it stores, so
  it and a DELETE of the anchor take turns. With the ancestor-creation guard also on, a creation holds its missing
  parents the same way, at most 5 keys. A write whose anchor changed before it took the lock is refused 409
  conflict. The delete's descendant walk reads a fresh index.
---
# ADR-0209 — A write below a governing anchor holds the anchor (restactd#2262)

**Status.** Accepted 2026-12-22 (Chris: the losing write is refused `409` `conflict` with nothing stored, and creations
under one marked anchor take turns on the filesystem and in-memory stores; proposed 2026-12-21) · **Date:** 2026-12-21 · **Amends:** ADR-0199 (its open creation race), ADR-0118 (D1, D3, H7 and H7b) · **Feature token:** none;
the rule is part of `object-policy-inheritance` · **Driven by:** restactd#2262, restactd#2329 · **Relates to:** ADR-0046, ADR-0050,
ADR-0062, ADR-0072, ADR-0077, ADR-0085, ADR-0118, ADR-0185. No `wit/`, x-restact schema, draft or registry change.

## Context

ADR-0199 refuses the `DELETE` of a marked anchor (`$policy` with `inherit: true`) while a stored descendant takes its
policy from it. The delete walks the descendants and removes the anchor under the anchor's write lock. Without
a lock on the anchor and a fresh index, two things let an object end up below a deleted anchor, with no policy, outside
the control its owner had set.

- **The locks do not meet.** A creating write holds the new object's lock and not the anchor's. A creation that passed
  the anchor's `write` policy before the walk can store its object after the removal. Clearing a descendant's
  `$policy`, or removing the marker from an anchor nested below, races the delete the same way.
- **The walk can read an old index.** The filesystem store caches the list of object paths and drops the cache when it
  writes, or when an isolation worker exits. A verb in a worker can create an object below the anchor and keep
  running. Until that worker exits, a walk over the cached list in the parent does not see the object. No overlap of locks is involved, and the
  verb's author chooses how long the worker runs.

The Objects draft says a server SHOULD make the check and the removal one step. It does not say what a write that
loses to the delete gets.

## Decisions

D1 to D6 apply on a host with `RESTACT_POLICY_INHERITANCE` on. With it off, one case remains: a write that leaves an
object below a folder whose deletion would then be refused by [ADR-0226](0226-new-objects-are-private.md) D5 holds that
folder in the same way, with the same two passes and the same `409` `conflict`.

**D1. Which writes hold the anchor.** A write is newly governed when, comparing the stored attributes before and after
it, either the object ends taking policy from above and was absent or did not before, or the object was a marked anchor before
and is not one after. An object takes policy from above when it stores no `$policy`, or one whose `read` list holds
`inherited` (ADR-0062). Such a write holds a lock on the nearest marked anchor above the object from before it re-checks that anchor
until it is stored. Apart from a bound creation that ends up storing nothing (D2), no other write takes the anchor's lock: not an
ordinary update, a creation that carries its own `$policy` without `inherited`, a
reown, or a creation with no marked anchor above it. The rule covers the data plane, binary values, the
`object` capability at both consistency levels, native verbs and seeding, in-process and in a worker.

*Missing parents.* On a host where the ancestor-creation guard (ADR-0118) is also on, a write that
creates an object also holds a shared lock on each parent path that has no stored object, up to its nearest marked
anchor, or up to the root when there is none. A creation that carries its own `$policy` holds them too, without the
anchor unless that policy holds `inherited`, and so does the first `seal` of a secret. The creation of such a parent holds the same lock exclusively, so the
two run one after the other. A creation whose parents are all stored takes no parent lock. With the guard off, or with
inheritance off, both objects stored is a result that one order of the two creations gives, and no parent lock is taken.

*The fold.* A missing parent deeper than 4 segments is not locked by name: the creation holds the path's first 4
segments, shared, in place of all of them. A creation that stores a marked `$policy` deeper than 4 segments holds that
same prefix exclusively, asked for after the gate, so a refused caller never holds it, and it always runs the second
pass. The key depends only on the path, so nothing created or deleted between the passes moves it. A key wanted both
ways is taken once, exclusively, so nothing upgrades a lock. So one creation names at most 5 keys (its own and 4
others), and one atomic invocation at most 166 (33 objects of 5 keys each and `@shared`).

**D2. Two passes.** The anchor is known only once the object has been read under its own lock, and locks are taken in one
sorted acquisition. The write therefore runs under the object's lock first. On the data plane, and in a write a verb
makes at the call (`set-at` or `set-bytes-at` on another object at the `conditional` level, or `set-at-if`), a write
that passes every authorization, precondition and size check and turns out to be newly governed stops before the
ancestor-creation and storage checks and before it has stored, stamped or published anything. A bound `object.set` commit asks earlier, right after the creation gate and before it decides which names it
may write or checks the size, so a creation whose names would all be dropped can still take the second pass or be
refused `409`. An atomic commit asks after it has checked the whole set, the ancestor-creation check included, and
before it stores or publishes anything. The write then releases its locks, takes the object's lock, the anchor's and
those of the missing parents together, and runs again from the start. The second pass reads the object and the anchor again and repeats every check.
There is no third pass. An atomic write set asks for all its anchors and missing parents at once, so one second pass holds them all. The
passes are in `wasm_exec/governor_hold.rs`. The missing parents are found by the walk that finds the anchor, so the
first pass makes no extra read. A creation with no missing parent, no anchor to hold and no marked `$policy` deeper
than 4 segments makes one pass and takes only its own lock. A missing parent that the same atomic set creates is
already held.

**D3. A changed anchor refuses the write.** If the object is still newly governed on the second pass and its nearest
marked anchor is not the one the first pass found (there is none, or it is another), the write is refused `409`
`conflict` and stores nothing. The detail says that the policy governing the object changed during the write, and names
neither the anchor nor any other object. A refusal the second pass finds on its own comes first. The data plane and a
write made at the call answer it (`404`, `403`, `412`, governed creation's `403` included). At commit, an authorization
refusal drops the write as any commit-time one does (the whole set under atomic invocation) and the call succeeds (a
set holding a verb's delete answers `409` `conflict` instead, ADR-0208 D5). One by a declared property's `final` or
`acl` ends the call instead, with `409` `property-final` or `403` `forbidden`, and so does a property whose declaration
moved between `instance` and `shared` during the call, with `503` `unavailable`; none of the frame's buffered writes
commit (ADR-0046). A write made at the call gets the `409` as its own error, code `conflict`. When a verb's writes are committed after
it returns, the `409` fails the invocation, as `ancestor-claim` does: the bound and `@shared` writes
are dropped and an atomic set is discarded whole, while conditional writes that already landed stay. A native verb's
commit refused this way also answers the caller `409` `conflict`, whatever the verb returns. The Objects draft does not
say what the losing write gets; `conflict` is this host's choice, the code it already answers when a policy write races a
reown.

A creation is checked against the parents the second pass finds. A parent stored since the first pass with a marked
policy that does not admit the caller gives the ordinary `404` or `403` (at commit, the write is dropped as above).
One that admits the caller becomes the anchor of a creation with no `$policy` of its own: when the first pass had found
no anchor, the object is stored under it if the parent has at most 4 segments, because its own key is held; if it is deeper, the write is refused `409` `conflict` and a retry succeeds. If a
parent that was stored on the first pass is gone on the second and no held key covers it, the creation is refused `409`
`conflict` as for a changed anchor. A bound or atomic write that loses this race at commit answers `409` `conflict`; only
a refusal by the creation gate at commit is dropped and answered as success.

**D4. The nearest anchor is enough.** While it is held it cannot be deleted, un-marked or rewritten. An anchor that
appears nearer to the object has its own delete and its own walk, which either finds the object or ran before the object
existed; the object then falls to the anchor that is held. The same reason limits the parents: one above the nearest
marked anchor does not decide who may create the object, so its lock is not taken.

**D5. Shared mode.** `Coordinator` gains `with_locks_shared(exclusive, shared, body)`. Its default takes every key
exclusively. PostgreSQL overrides it with `pg_advisory_lock_shared` for the shared keys, on the same connection and in
the same sorted order, so creations under one anchor, or under one missing parent, do not wait for each other across nodes. A key in both lists is
taken once, exclusively. In-process and file locks keep the default: the in-process stripes are plain mutexes, and a
stream of shared `flock` holders can starve the owner's exclusive request. So on the filesystem and in-memory stores,
creations under one anchor take turns, and so do creations under one missing parent.

**D6. The walk reads a fresh index.** The descendant walk drops the store's cached path list before its first page. At
commit it holds the anchor's lock, so every write that held that lock before it has finished; the call-time check of a
buffered verb delete (ADR-0208) walks with no lock, and the commit walks again under it. Each walk is one more parse of
the index file on the filesystem store (two for a buffered verb delete) and nothing on the others.

## Alternatives considered

- **Take the anchor's exclusive lock for every creation.** Correct and simpler, and what the default of D5 does. On
  PostgreSQL it serializes every creation under a workspace across all nodes, and each waiting writer holds one of the
  lock pool's connections.
- **Check the anchor again just before storing, under the object's lock.** The delete can still fall between the check
  and the write.
- **Store, verify, undo.** The object is outside the anchor's rule in between and its event has gone out.
- **Make the check part of the store's write.** The delete's walk would have to join the same transaction, on three
  stores, two of which have none.
- **Read the object before locking, then take both locks at once.** It adds a read to every update to save a pass on some
  creations.
- **Lock every ancestor.** More locks, and no case that the anchor (D4) and the missing parents (D1) leave open.
- **Take no parent lock.** A marked parent and another principal's object below it could
  both be stored, which no order of the two creations allows.
- **Probe again after storing the parent.** The parent is readable and its event has gone out before it is undone.
- **Refuse a path with too many segments or missing parents,** in place of the fold. To fit a stock PostgreSQL lock table
  alone, the limit would be about 4 segments, below paths the project documents, and a limit on missing parents makes one
  request succeed or fail by what others stored.
- **No bound.** A creation can have 511 missing parents and an atomic set about 16,900. A stock PostgreSQL 16 server ran
  out of lock-table space at 12,880 advisory locks, and while the table is full, new connections and writes fail for
  every database on the server.
- **Hold only the topmost missing parent.** Fewer keys, but a parent stored or deleted between the passes leaves the held
  key not covering the ones below it, and a marked creation would take that parent exclusively across nodes.
- **Fold at 2 or 3 segments.** Fewer keys, over much wider prefixes: at 3, one private page would block every creation
  below any page of the same workspace.
- **A cap on the keys of one acquisition.** A refusal at commit, after the verb has run, that depends on what is stored.
- **Store the object ungoverned when its anchor is gone,** as a request sent after the delete would. The order is
  legitimate, but the caller asked to create under the anchor's rule and would get an object outside it.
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
- A creation below a parent path that nobody has stored makes the second pass, at the cost given above for a creation
  below an anchor. Storing an object at that path removes it. The second pass takes one lock for each held key.
- In-process and with file locks, creations under one missing parent take turns, whoever makes them, the bytes of a
  binary value and a secret's backend call included. Creations with missing parents deeper than 4 segments under one
  4-segment prefix take turns even when they share no missing parent.
- A creation waits for a write to a path it holds, the creation of a missing parent and its descendant probe included.
- A creation with a marked `$policy` deeper than 4 segments always makes two passes, even with every parent stored, and
  waits for other creations holding that prefix, across nodes on PostgreSQL.
- An ordinary write to the object stored at a 4-segment prefix waits for the creations holding it, and they for it.
- The number 4 is fixed, not a setting.
- A caller the anchor does not admit is refused before the anchor's lock or a parent's is requested, so the answer's
  timing tells it nothing about either.
- A write still uses one connection of the PostgreSQL lock pool, with one statement and one lock-table entry for each
  key. The lock table should have room for 166 entries for each lock-pool connection of every node
  (`docs/operate/storage.md`).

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
- A creation whose parents were all stored holds none of them. If the owner of one deletes it and creates it again with a
  marked policy while that creation is storing, the object ends up inside the new private area. The owner could have
  marked the parent it already had.
- An unmarked object deeper than 4 segments takes no prefix, so it and a creation below it can both be stored. "The
  parent first" gives the same result.

## References

- ADR-0118 (ancestor claims), ADR-0062 (inherited policy, the creation rule), ADR-0085 (governed creation), ADR-0199 (deleting a governing anchor)
- ADR-0046 (atomic invocation), ADR-0050 (coordinator), ADR-0072 (file locks), ADR-0077 (index cache)
- draft-byrd-restact-objects, "Deleting a governing anchor"
- `host/src/coordinator.rs`, `host/src/pg/coordinator.rs`, `host/src/wasm_exec/anchor_delete.rs`,
  `host/src/wasm_exec/governor_hold.rs`, `host/src/wasm_exec/data.rs`, `host/src/wasm_exec.rs`
