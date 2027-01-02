---
status: accepted
amends: [33, 61]
summary: >-
  RESTACT_CONSISTENCY=atomic-invocation makes a verb invocation's whole write set (bound instance, bound shared, foreign set-at targets) commit together under sorted per-key locks at frame success and discard in full on a trap or commit-time refusal. Events wait for that commit. At this level set-at-if is refused and the object-cas token is withdrawn.
---
# ADR-0046 — The `atomic-invocation` consistency level (opt-in)

See also [ADR-0208](0208-verb-side-object-delete.md): the atomic write set holds a verb's delete as well as its puts; a refusal at commit ends the call (see *One commit point*), and then nothing commits, the object remains and no `onDelete` fires.

See also [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): an HTTP verb's frame is always atomic, whatever the consistency level.

See also [ADR-0184](0184-filesystem-batch-rolls-back-on-error.md): the filesystem store's batch rolls back on a write error.

## Context

[ADR-0013] defines the advertised consistency-level vocabulary. The default level is **`conditional`**: per-key last-writer-wins under per-key locks, with ETag/If-Match optimistic concurrency. One invocation's multi-key writes could therefore be observed, and on a mid-flight failure left, half-done: a two-party trade (give gold, take sword) had no home. Two mechanics fell short of the level's "commit on return, discard on trap" contract:

1. A **foreign `object.set-at` committed synchronously mid-invocation**, so a later trap could not take it back. Only the *bound* object's `get`/`set` were buffered.
2. Even the buffered bound writes flushed **per key** (instance, then `@shared`), each independently skippable on a commit-time refusal, so a partial flush was possible.

## Decision

Implement `atomic-invocation` as an **opt-in host mode**: `RESTACT_CONSISTENCY=atomic-invocation`
(default `conditional`). The engine's commit strategy and the
discovery advert read the SAME `consistency_from_env()`, so the advert cannot drift from the
behavior; the env passes through to the isolation worker (not stripped at spawn), so both backends
commit identically.

### Buffering extends to foreign writes

In atomic mode a foreign `set-at` does not commit mid-invocation: `ObjData` gains per-path
`ForeignBuf`s (snapshot loaded on first touch under a brief lock; capped at 32 distinct foreign
paths per invocation, bounding the commit's lock set). The write-authorization core —
**`check_object_write`**, factored out of `write_object_props` so both paths run literally the same
gates — is applied at `set-at` time against the buffered view (a refusal still surfaces to the
guest immediately), and `get-at` on a buffered path reads through the buffer: **read-your-writes
extends to foreign paths**.

### One commit point (`persist_atomic`)

At frame success the ENTIRE write set — bound instance + bound shared + every foreign target —
commits together: all touched per-key locks are acquired in **sorted order** (the deadlock-free
pattern the snapshot loader already uses), every key is reloaded fresh, and the full
`check_object_write` re-runs against the fresh state (subsuming the conditional path's narrower under-lock `final`/`$policy` re-checks). **Any commit-time refusal — or any reload failure — discards
the whole set** (logged): all-or-nothing, foreign writes included, where under `conditional` a foreign write has already committed at its call. What the caller sees depends on the
refusal: a declared property's `final` or `acl` answers `409` `property-final` or `403` `forbidden`, and its `maxBytes`
`413` `object-too-large` ([ADR-0238](0238-a-declaration-limits-the-size-of-a-value.md)); a property whose
declaration moved between `instance` and `shared` during the call answers `503` `unavailable` with `Retry-After: 1`; a
store failure answers `503` (see *Consequences*); an ancestor claim answers `409` `ancestor-claim` (ADR-0118), the
object-count or storage cap `429` `quota`, a lost anchor or a missing parent `409` `conflict` (ADR-0209), and a value
that changed after the frame read it from the `shared` record it writes `409` `conflict` (ADR-0020); a timeout
ends the call as a timeout; any other refusal (`$policy`, the creation gate, the path depth, a `prop:` member list, an
object's size or property count) ends the call with the code the same write gets at the call. Its text is fixed and names no
object and no size, and a caller who may not read the object gets what the same write gets at an empty path. Then each
per-key write is applied; per-path semantics are preserved (a foreign commit stamps `$owner`
first-writer-owns like the data-plane PUT it replaces; the bound buffered `set` does not stamp). Lifecycle reactions fire per changed object after all locks are released (a hook may
re-enter `lock_for`). A trap still discards everything — `persist_object_data` only runs on
success, which the buffering makes complete.

### Events wait for the commit

An event that a verb publishes waits for its frame's commit, as an HTTP verb's event does at every level ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md) D10). The checks on it run at the call, so a refused event is refused there. After the commit the held events go out in call order, under the authorization floor of D10, and after the commit's own `onCreate`, `onChange` and `onDelete`. A frame that fails, a refused commit included, sends none of them. An ephemeral event is held in the same way.

- **Per frame, as the writes are.** A composed verb's events go out with its own commit, so before those its caller already published, and they stay out when the caller fails later. A hook's, a schedule's and a subscription's verb is a frame of its own.
- **Progress is heard at the end.** Nobody hears an event of a running verb at this level.
- **Bounds.** What one call may publish in total (`RESTACT_EVENT_RING_MAX_BYTES`) bounds what it holds.
- **The call's own changes count.** An event on an object that the same call deletes is not sent. When the call changes a property that the object's `$policy.read` names with `prop:`, its events on that object are withheld and the topic gets one gap.
- **Not stored with the writes.** A host that stops between the commit and the send loses the held events, and a commit whose outcome is unknown sends none.

### `set-at-if` at this level

The level and the `object-cas` feature ([ADR-0061](0061-atomic-conditional-writes-and-cas.md)) are mutually exclusive until a write-intent journal admits CAS into the atomic write set. A synchronous CAS commits against committed state, so under buffering it would durably commit a *reference* mid-frame while its buffered *referent* waits for frame end, and a mere trap would manufacture a durable dangling reference.

1. **Refusal at the call site.** While an invocation executes at `atomic-invocation`, a `set-at-if` call MUST fail with a host error (guest-visible code `unsupported-consistency`, message naming the level) and MUST perform no compare and no write. At every other level ADR-0061's synchronous-commit contract stands.
2. **Discovery stays honest.** A host whose advertised level is `atomic-invocation` MUST NOT advertise `object-cas`. The token emission and the refusal read the same `consistency_from_env()` seam. `atomic-conditional` is unaffected (the data-plane `If-Match` path is not part of an invocation frame). Component linking is unaffected: the WIT interface still exports the function, the token is the availability signal and the runtime refusal is its backstop.
3. **The narrowing, stated plainly.** At this level the host offers no lost-update-free collection primitive for an `instance` property (a `shared` one is compared at commit, [ADR-0020](0020-declared-data-properties.md)): a buffered read-modify-write of a JSON-encoded membership list is last-writer-wins at frame commit (the commit-time re-check is an authorization re-check, not a version check). The level suits single-writer and structural frame-atomic workloads, not the create-then-CAS-append pattern.
4. **Re-admission.** CAS intents may rejoin the atomic write set, validated when called, re-validated and committed atomically at frame end under a write-intent journal that also closes the crash-apply residual below. The refusal is then removed in the same change, and the changed conflict-surfacing semantics (a conflict between call and commit propagates after guest return) get their own ADR. Re-admission is additive.

The draft's §consistency-txn and the `set-at-if` doc comment in `wit/object.wit` carry this rule.

### Scope and stance (recorded limits)

- **Observable guarantees only** (ADR-0013's framing): durability is implementation-defined. On FsStore the batch is all or none on any error it returns ([ADR-0184](0184-filesystem-batch-rolls-back-on-error.md)): shadows, stop at the first error, undo, one index append as the commit point ([ADR-0218](0218-object-index-append-only-log.md)). Only a process crash mid-batch, or a failed undo, can still leave earlier keys written (no journal; #229). MemStore is trivially atomic under the held locks, and on PostgreSQL the write set commits in one transaction (`put_attrs_batch`, [ADR-0050](0050-postgres-active-active-backend.md)). The level guarantees that no *refusal, trap, or limit failure* produces a partial commit.
- **Fs write order.** `persist_atomic` applies the batch in the ascending lock order, so a prefix-parent holder lands before its children. A crash inside the batch can leave a reference without its referent. Applying creates before updates and descending path order within each class would restore referent-before-reference for prefix-parentage and update-references-create, and is only a partial fix (references live in opaque app data). The complete fix is the journal.
- **Per-invocation, not per-tree** (`transactional` stays deferred): each composed frame commits at its own success, as ADR-0013 defines the level.
- **All-or-nothing covers foreign writes.** A racing writer that makes any part of the set inadmissible (e.g. wins a `final` write, which answers `409`) discards the whole invocation's writes, keeping the trade indivisible.
- **Foreign-path cap.** 32 distinct foreign paths per invocation (`MAX_FOREIGN_PATHS`) bound the commit's lock set; a larger import frame is refused.
- **Verb-declared minimum level** (the x-restact `consistency` field + ADR-0015's refuse-if-unmet) is out of scope: the host accepts no `?consistency=` deploy param yet (#229).

## Consequences

- A two-party trade is expressible: one action writing both sides either lands entirely or not at all, under every failure mode the host controls (trap, limit, refusal), on both backends.
- `conditional` stays the default: a frame's own writes commit at its success, a foreign write at its call.
- The factored `check_object_write`/`check_object_size` make the data plane, the buffered capability checks and the atomic commit the same decision core (the C1 posture).
- Coverage: `scripts/cas-test.sh` (default and atomic adverts, the discard/commit matrix, the `set-at-if` refusal and `object-cas` withdrawal, on both backends) and conformance `CONS/ATOMIC-DISCARD`, keyed on the ADVERTISED level (a service property, not a feature token).
- A store failure at commit (a reload, a batch write or a write lock that cannot be taken) fails the call with `503` `unavailable` (restact#947, #1109). At this level a reload or lock failure stores nothing, and a `503` from a rolled-back batch is a known failure that stored nothing. Composed frames commit per frame. Under `conditional`, the same failures of the bound-instance, shared-scope or lock step answer the same `503`. The bound object and the shared scope are one batch, so a failed write stores neither, with no hook, event or stamp, unless the filesystem store could not undo it (ADR-0184). A call that deletes its object commits the delete first, so a shared-scope failure can answer `503` after the delete landed. Each foreign `set-at` has already written through. A write that a declared property's `final`, `acl` or `maxBytes` refuses at commit ends the call with `409` `property-final`, `403` `forbidden` or `413` `object-too-large` at both levels, and none of the frame's buffered writes commit. A write to a property whose declaration moved between `instance` and `shared` during the call ends it with `503` `unavailable` and `Retry-After: 1`, also at both levels and with nothing buffered committed; a retry runs under the new declaration. Every other refusal at commit (*One commit point*) ends the call in the same way, also at both levels: no refused write is answered as a success.

[ADR-0013]: 0013-consistency-and-transactions.md
