---
status: accepted
amends: [39, 45, 50, 110, 143]
summary: >-
  Nothing published on a topic before an object's last deletion reaches a subscriber of the re-created
  object: replay, the gap decision, live SSE, subscriptions and the isolation republish stop at a per-topic deletion floor. Write events are recorded inside the write's lock; a delete records
  its boundary even with events disabled when history persists, and fails closed on Fs too.
---
# ADR-0156 — The deletion floor beyond replay (restactd#1020)

Amended by [ADR-0208](0208-verb-side-object-delete.md) (2026-12-20): under process isolation the worker's own post-delete `onCreate` is kept, which refines D8.

Amended by [ADR-0169](0169-response-byte-budget.md): no gap carries `missed`, the replay gap included (accepted 2026-11-18 by Chris Byrd), so D5's gap count and D6's `Lagged` count are not sent on any backend.

**Implementation.** D1 to D5 ship in the first PR for restactd#1020; D6 to D8 (live-delivery drops, the isolation republish check, the `pre-delete` skip reason) ship in the second.

**Status.** Accepted 2026-11-09 by Nathan Byrd (proposed the same day), who approved the decisions and
the trade-offs below, and the D7 skip-reason name `pre-delete`.
Amends [ADR-0143](0143-sse-replay-stops-at-deletion.md) (D3: the in-process bus can fail; D1: replay
also drops by seq), [ADR-0039](0039-lifecycle-hooks-and-events.md) (when onCreate and onChange are
recorded; the `RESTACT_DISABLE_EVENTS` contract), [ADR-0045](0045-schedules-and-subscriptions.md) (the
same contract), [ADR-0050](0050-postgres-active-active-backend.md) (the restact#669 prune-mark count) and
[ADR-0110](0110-verb-subscriptions-read-gate.md) D3 (a new skip reason). No feature token. No `wit/`,
x-restact schema, registry or draft change. Driven by restactd#1020, the residual-risk list of ADR-0143.

## Context

ADR-0143 made SSE replay stop at an object's last deletion and recorded the onDelete boundary inside the
delete's critical section. It left five paths by which the previous incarnation's events, or a count of
them, still reach a subscriber of a re-created object:

1. **Live delivery has no floor.** On PostgreSQL a node whose LISTEN dropped catches up on reconnect
   (`deliver_since`) and re-injects every missed row through the local bus. A stream that opened on that
   node after the re-create took its replay from the database (cut at the boundary) but its live
   receiver from the local bus, which is behind, so the catch-up delivers the earlier rows live. A
   `?scope=subtree` stream has no replay and is exposed the same way. Under `RESTACT_ISOLATION=process`
   the parent republishes a worker's captured events after the run with **new** seqs, so an event the
   worker produced before a delete made mid-run lands after the boundary, and after the re-create's
   onCreate.
2. **A delete made while `RESTACT_DISABLE_EVENTS` is set records nothing.** History still persists
   across the disabled period (the filesystem durable log, the shared PostgreSQL `event_log`), so it
   replays once events are back on.
3. **The `gap` frame's `missed` count includes pre-deletion events**, in-process (evicted seqs are
   counted without regard to the boundary) and on PostgreSQL (the prune mark accumulates across a
   deletion).
4. **A late onCreate/onChange can follow an onDelete.** Every write publishes after its lock is
   released, so a delete that takes the lock in that gap records its onDelete first. The write's event
   then carries a seq after the boundary; no seq floor can catch it.
5. **The filesystem durable log swallows a failed persist**, so the boundary can be missing from disk
   while the delete proceeds, and a restart replays the earlier history. ADR-0143 D3 said the
   in-process bus cannot fail; once durable, it can.

**Threat model.** Mallory re-creates a path Alice just deleted: any path with an open create policy, an
auto-create binding or a predictable id. Through the paths above she learns Alice's last events (payloads,
the `subject` in lifecycle payloads, timing) or counts of them, and she can time her PUT against Alice's
write or delete (path 4). A verb author gains nothing new: a verb may already publish to any addressable
topic. The leak is Alice's history reaching Mallory's stream. Every decision below only removes a
delivery or a count, or refuses a DELETE. No capability grows, and C1/C2 are unchanged.

## Decisions

**The rule.** Nothing published on a topic before an object's last deletion, nor any count of it, reaches
a subscriber of the re-created object. "Before the deletion" means a seq below the onDelete boundary's
seq or, where a seq is assigned after the fact (the isolation republish), an event published by a worker
that was running when the boundary was recorded.

- **D1 — A per-topic deletion floor.** Each topic in the event bus keeps `deleted_at`, the seq of the last
  onDelete it saw, and keeps it across ring eviction. `EventBus::deletion_floor(topic)` returns it (`0`
  for an unknown topic). D5 to D8 read it. The onDelete itself sits at the floor: it is delivered live, but replay excludes it (`seq > floor`), so a subscriber of the re-created object never gets it.

- **D2 — Write events are recorded inside the write's critical section** (amends ADR-0039, as ADR-0143
  D2 did for onDelete). onCreate and onChange are published after the store write succeeded and before
  the object lock is released; the hook still fires after release. This covers the data-plane write and
  `set-at`, the secrets mount PUT, the verb commit, and the `atomic-invocation` commit (published once the
  whole set has committed, still under the sorted locks; a binary-only commit still publishes nothing).
  The deploy auto-create publishes its onCreate after the deploy commits and before its locks are
  released, never earlier: a failed deploy discards the created object without an onDelete, so an
  earlier record would be a phantom onCreate. The `Executor` trait gains a seam for that publish
  (`object_publish_created`, beside the hook-only `object_fire_created`), which the process executor
  forwards. These publishes stay best-effort: a failed write event does not refuse the write.

- **D3 — The boundary is recorded under the kill switch when history persists** (amends the
  `RESTACT_DISABLE_EVENTS` contract of ADR-0039 and ADR-0045, and `docs/configuration.md`). A delete records
  its onDelete whenever the bus persists history, that is with a filesystem durable log
  (`RESTACT_DURABLE_EVENTS`) or the PostgreSQL transport, and fails closed (`503 unavailable`, nothing
  deleted) when it cannot. An in-memory bus with events off still records nothing: its history cannot
  outlive the restart that re-enabling needs. Only onDelete is recorded; a re-create while disabled records
  no onCreate, and the onDelete alone cuts replay correctly. Nothing on the disabled node subscribes, so the
  event is bookkeeping there; a PostgreSQL peer with events on delivers it like any onDelete. Guest
  `event.publish` and every other host publish still publish nothing (ADR-0120 D10 is unchanged).

- **D4 — The filesystem durable boundary fails closed too** (amends ADR-0143 D3). `DurableLog::append`
  reports whether it persisted, and `publish_delete_checked` returns an error when the bus is durable and
  the persist failed (an encode or store failure; worker capture mode still defers to the parent). The
  DELETE is refused `503 unavailable` and the object is kept. Every other publish stays best-effort
  (ADR-0050). On the filesystem backend the boundary is persisted first and fanned out (ring, live receivers, tap)
  only on success, so a refused delete's onDelete never goes live; this is stricter than the trade-off
  first recorded here. The boundary stays in the log's in-memory list, so the next successful append
  persists it.

- **D5 — Replay and the gap count stop at the floor** (refines ADR-0143 D1; amends ADR-0050's restact#669
  count). In-process, the ring replay also drops any event with a non-zero seq below the floor, because
  ADR-0143's cut is by position and a seq allocated before the boundary can be fanned out after it. A
  resume's `missed` counts only events evicted after the topic's last deletion: evictions at or below
  the floor are not tracked (the onDelete itself is not replayed either), and the untracked overflow resets at a deletion. On PostgreSQL the replay
  statement takes the floor as the larger of the topic's newest onDelete row still in the log and the
  prune mark's `del_seq`, and counts only rows and trimmed marks after `max(cursor, floor)`; a row or count at or below the floor, the onDelete included, is ignored. Migration
  `0015_event_prune_mark_deletion.sql` adds `event_prune_marks.del_seq` (default `0`), relaxes the mark's `CHECK (n > 0)` to `n >= 0`,
  and adds a partial index on `event_log (topic_key, seq) WHERE name = 'onDelete'`. The trim in
  `restact_event_append`, as `0016_event_log_pre_delete_read.sql` defines it, folds a trimmed onDelete
  into the mark: the mark's count restarts at the rows of that batch after it, and `del_seq` rises. When the
  replay holds a boundary, no `gap` frame is sent, as before. A PostgreSQL replay read that fails keeps
  today's count-less `gap`.

- **D6 — Live delivery stops at the floor.** Two filters, both drop-only:
  - *PostgreSQL snapshot head.* `EventTransport::replay` also returns the newest committed seq in the same
    statement's snapshot (`GREATEST(max(seq), trimmed_to)`). Seq order is commit order (ADR-0050,
    restact#669), so every row at or below that head was visible to the replay, which delivered, cut or
    counted it. The SSE stream drops live events, exact and subtree, whose non-zero seq is at or below the
    head; a subtree stream, which replays nothing, takes the same head at subscribe, since every row at or
    below it predates the stream. A
    `Lagged` count received before the stream has passed the head can include pre-head rows; no lag gap
    carries a count now (ADR-0169 "A lag gap carries no count"), so that case no longer exists. This also
    removes today's PostgreSQL replay/live duplicates.
    A seq-0 catch-up `gap` carries the log's `trimmed_to` and is dropped when that is at or below the head
    read before the receiver existed (the earlier head an `onDelete` is measured against), since every row it
    reports lost was then already delivered, cut or counted.
  - *Deletion floor at delivery, every store.* SSE exact, SSE subtree and the subscription loop drop an
    event whose non-zero seq is below `deletion_floor(topic)`. In-process this covers what the snapshot
    head cannot: an out-of-order fan-out, and a subscription-loop backlog that spans a delete, a re-create
    and a new registration.

  A topic's last `onDelete` is never part of a replay (the replay starts after it), so the live path delivers
  one that committed after the stream's receiver existed even when the replay's snapshot head, read later,
  covers its seq.

  A stream that has not yet read its pre-delete events loses them once the delete reaches its node, and
  receives the onDelete if it was open and authorized to read the object when the delete committed. The per-event read gate judges an event against the object now at the path, which
  a reader may have re-created, so keeping those events would show a re-creator the earlier incarnation's
  history. A stream that read them before the delete keeps what it read.

- **D7 — A new subscription skip reason** (amends ADR-0110 D3). An event below its topic's deletion floor
  is a delivery skip with reason **`pre-delete`** (see below). The check runs in
  `delivery_gate_refusal` before the read gate, because it is cheaper and the event belongs to a deleted
  incarnation whatever the registrant may read. It behaves exactly like the read-gate skips: it takes the
  per-event claim, is final, spends no quota or min gap, and writes the existing `warn` line once per
  cluster with `reason=pre-delete`. The closed reason set becomes `not-readable` | `no-pre-delete-snapshot`
  | `pre-delete`. It is not a firing outcome: like a read-gate refusal ([ADR-0146](0146-registration-representation-and-firing-outcomes.md)
  D4) it is never recorded on the registration, since `lastOutcome: skipped` would tell the registrant
  that the earlier incarnation published something. On PostgreSQL the claim also consults the log: a pair
  whose event's topic has a committed onDelete with a higher seq is decided without delivery, so no node
  delivers it even when its local bus has not yet seen the deletion. The log is read after the claim has
  locked the subscription's cursor rows and before it advances them, so a delete committed while the claim
  waited is seen; the refused pair still advances the cursor. That log-only term is decided at the claim, after
  the node's min gap and queue room, so a pair a node's min gap or full queue holds back is not reported as `pre-delete` by it.

  *The name.* `pre-delete` (approved with the ADR) reuses the vocabulary of `no-pre-delete-snapshot` and reads plainly in the
  log line. ADR-0146's codes (`quota`, `delegation-bound`, `application-error`, `internal`) do not apply
  because this skip is not an outcome. Also considered: `below-deletion-floor` (names the mechanism, not
  the cause) and `deleted-incarnation` (precise, longer). The log line keeps its text, "delivery skipped
  by the read gate", so an operator's existing search still finds every skip; the reason tells them apart.

- **D8 — The isolation republish drops overlapped topics.** Before a worker spawns, the parent reads the
  bus's `deletion_mark()` (its current head: in-process the seq counter, on PostgreSQL the highest seq
  fanned out locally, floored at the listener's start head). At republish, a captured event, lifecycle or
  verb, whose topic `deleted_since(mark)` is dropped, with one `warn` line giving the count. A topic is
  deleted since the mark when its `deleted_at` is past the mark or, failing closed, when its history may
  have been lost after the mark (its ring floor, or for an absent topic the bus's drop watermark, is past
  the mark). On PostgreSQL the parent also asks the database (`EventTransport::deleted_since(topics,
  mark)`, one batched query per invocation that captured events): a committed onDelete after the mark, a
  prune mark after it, or `marks_floor` past it (everything, fail closed). The drop is conservative: an
  event the worker published after the mid-run delete is dropped too, including its own onCreate when it
  re-created the path. Hooks the worker fired are unaffected; they ran inside the worker. On PostgreSQL
  the append itself is the deciding check: one transaction takes the event log's ledger lock, repeats the
  `deleted_since` read against committed state and only then appends, so a delete that commits in the window
  after the batched query cannot land an earlier incarnation's event behind its boundary.

- **D9 — No standard change.** The Events draft says a `gap` "MAY carry a `missed` member giving the number
  of events the subscriber did not receive"; excluding events the subscriber was never to receive stays
  inside that. No feature token: like ADR-0143 this is a fix. restact/restact#78 stays the spec-side issue.

**Where each decision applies.** Both executor backends and all three stores behave alike except where a
row says otherwise.

| Decision | Mem | Fs | PostgreSQL | Executors |
|---|---|---|---|---|
| D1 floor, D6 delivery filter, D7 skip | yes | yes | yes, plus the claim check | parent-side on both |
| D2 write events in the lock | yes | yes | yes (advisory lock held across the append) | parent writes on both; worker writes via D8 |
| D3 boundary under the kill switch | no (nothing persists) | with `RESTACT_DURABLE_EVENTS` | yes | deletes run in the parent on both |
| D4 durable boundary fails closed | no | with `RESTACT_DURABLE_EVENTS` | already (ADR-0143) | both |
| D5 replay/count floor | ring | ring | SQL + migration 0015 | parent-side on both |
| D6 snapshot head | no | no | yes | parent-side on both |
| D8 republish drop | n/a | yes | yes, plus the database check | process isolation only |

The one deliberate divergence is D8: in-process an event is published when it happens and its order is
exact, so the in-process executor delivers a post-delete event that process isolation drops.

## Alternatives considered

- **A topic id per incarnation, or purge on delete.** Rejected in ADR-0143: a protocol change, not atomic
  across nodes, and the PostgreSQL trim races a concurrent append.
- **An object incarnation id in the store, carried on every event.** Exact everywhere, but a store schema
  change on all three stores, the worker capture tuple and the event row; much larger than a seq floor.
- **Amend ADR-0143 in place.** Rejected by the maintainer: the change reaches ADR-0039, ADR-0110 and the
  kill-switch contract too, so it is its own record.
- **Discard the Fs durable log at boot when events are disabled** (instead of D3 on Fs). PostgreSQL would
  still need D3, and discarding loses history an operator kept on purpose.
- **Persist before deliver for the Fs boundary** (instead of D4's order). Gives parity with PostgreSQL,
  but holds the rings lock across a whole-log Fs rewrite (up to 4 MiB) and stalls every publisher and
  subscriber behind disk I/O.
- **Allocate in-process seqs under the rings lock**, so fan-out is never out of order. Removes one
  in-process case but not the subscription-loop backlog; the D6 floor filter covers both.
- **A per-stream floor raised by each live onDelete.** Equivalent for SSE, but subscriptions would need
  their own copy; the bus floor serves every consumer.
- **PostgreSQL live floor = the newest seq among the stream's own replay rows.** Wrong when the replay is
  empty; the snapshot head is exact.
- **Workers publish straight to `event_log` on PostgreSQL** (real seqs at publish time). Bypasses the
  parent's re-check of worker events (ADR-0120); rejected.
- **PostgreSQL count without a migration: omit `missed` whenever trimmed rows are involved.** Regresses
  restact#669's counts for every topic.
- **Refuse the subscribe `503` when the PostgreSQL replay read fails.** Turns a transient read error into
  an outage for every subscriber; the count-less `gap` already tells the client it may have missed events.
- **Rely on the local bus on PostgreSQL** (no database check in D7/D8). Leaves a window as long as the
  LISTEN latency, seconds under an outage.

## Consequences

- **Two new `503 unavailable` cases for DELETE**: a filesystem host with `RESTACT_DURABLE_EVENTS` whose data
  directory cannot be written, and a PostgreSQL host with events disabled whose `event_log` cannot record
  the boundary (usually the delete would have failed anyway: same database).
- **On Fs a failed boundary write does not let the onDelete go live** (persist first, fan out on success), so no subscriber sees an onDelete for an object the refused delete kept. This tightens the earlier accepted trade-off.
- **On Fs, publishing inside the write lock moves the durable log's whole-log rewrite under the stripe lock.** With `RESTACT_DURABLE_EVENTS`, each write event's persist rewrites the log (up to `RESTACT_EVENT_RING_MAX_BYTES`) while the object's stripe lock is held, so same-object writers queue behind it. The same cost as the PostgreSQL note below.
- **The kill switch now writes.** With `RESTACT_DISABLE_EVENTS` set and history persisted, each delete
  writes one boundary event. `docs/configuration.md` changes from "publishes nothing".
- **On PostgreSQL every write holds its per-object advisory lock across the `event_log` append.** Writes
  already waited for the append after the lock; same-object writers now queue behind it. ADR-0143 accepted
  the same cost for deletes.
- **Process isolation drops a worker's own post-delete onCreate** (D8). Events are best-effort
  (ADR-0050); the hooks the worker fired are unaffected. Accepted by the maintainer.
- **Costs.** Each delivered event per stream or subscription costs one rings-mutex lookup; each PostgreSQL
  cursored subscribe one indexed subquery plus a `max(seq)` on the primary key; each isolated invocation
  that captured events on PostgreSQL one query (a subprocess spawn already dominates).
- **Clients see fewer frames and smaller counts.** No client change is needed.
- Docs: `docs/http-api.md` (the replay, live and `gap` rule; the DELETE 503 cases), `docs/configuration.md`
  (`RESTACT_DISABLE_EVENTS`, `RESTACT_DURABLE_EVENTS`, the ring-size `gap` wording),
  `docs/architecture/subsystems/executor-backends.md` (the republish rule) and the two cheat-sheets below.

## Channel reach

Consumer of ADR-0052. **HTTP API:** SSE replay, live delivery and `gap` content change, and DELETE gains
the two 503 cases. **`restact mcp` bridge:** forwards those 503s as tool errors with no code change; it does
not consume SSE, and the `/mcp` facet is invoke-only. The `restact` CLI's SSE command needs no change.
**Plugins:** `plugins/restact-client/skills/restact-data-plane/references/listing-and-sse.md` and
`plugins/restact-builder/skills/restact-host-config-deploy/references/config-cheatsheet.md` are updated,
then `make plugins-sync` and the lock re-blessed. **Subscriptions** (the verb channel) get the D7 skip.

## Residual risk

1. A topic dropped from memory under the global ring budget forgets `deleted_at`. Its gap count then falls
   back to the bus-wide drop watermark, a seq distance shared by every topic, not a count of this topic's
   events. The same holds on PostgreSQL once a mark folds into `marks_floor`.
2. PostgreSQL bus-signalled gaps (node catch-up) carry a bus-wide distance and still reach a stream when the
   log trimmed past the head it was measured against (D6). This predates ADR-0143.
3. A failed PostgreSQL replay read leaves the stream with only the local floor and a count-less `gap`.
4. Delivery-time read gates evaluate the current object, so a reader revoked and then re-granted can still
   see the earlier incarnation (restact/restact#78).

## Testing

Cargo tests come first in every step. The ordering probe for D2 deletes the object while a write event is
in flight and asserts onChange is recorded before onDelete, at each publish site, and that a failed deploy
publishes no onCreate. D3/D4 run over a store that fails `put_attrs` on `@events/log`. D5/D6 cover a resume
across an evicted deletion, a binary re-create, a PostgreSQL snapshot head, a straggler below the floor and
the D7 skip. D8 tests the republish helper without a worker. Black-box cells in `scripts/lifecycle-test.sh`
(both backends; the kill-switch restart sequence and a small `RESTACT_EVENT_RING_MAX_BYTES`), in
`scripts/postgres-test.sh` (the disabled-events node, a small `RESTACT_PG_EVENT_LOG_CAP`) and in the process
leg (a verb that publishes, then waits on a control object while the script deletes and re-creates its
object). The PostgreSQL unit tests run against a live database.

## References

restactd#1020, #983, #1099; restact/restact#78; ADR-0039, ADR-0045, ADR-0050, ADR-0052, ADR-0096,
ADR-0110, ADR-0120, ADR-0143, ADR-0146, ADR-0158 (D8 composes its authorization floor with this one); `draft-byrd-restact-events-00` (`gap`).
