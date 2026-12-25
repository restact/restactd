---
status: accepted
amends: [62, 83, 96, 110, 111, 131, 143, 175]
summary: >-
  An event published before the latest change to the authority governing reads of its object is never
  replayed, counted in missed, or delivered after that change. A $policy or $owner change on the object or its
  governing ancestors, or a marked anchor's deletion, records the event sequence's epoch and high-water
  mark. A cursor resume that loses events gets a gap without missed.
---
# ADR-0158 — Event replay stops at an authorization change (restactd#1278)

Amended by [ADR-0208](0208-verb-side-object-delete.md) (2026-12-20): under process isolation the host's own worker `onDelete` is never dropped: over budget, with a bad read set or in a reply whose events are not allowed, it is recorded with a deny-all read set and one gap, and a gap on a deleted topic reaches only principals the delete's read set admits.

**Amended 2026-12-23 (restactd#2294): a worker's own `onDelete` is not held to the floor at the republish.** D7's republish check applies to every event of a run except the host's own `onDelete` on an addressable object. That event carries the read set computed under the delete lock (ADR-0159 D1), which says who could read the object just before it was removed, so the set alone decides who receives it, as at the delivery gate. The parent still records it with a set that admits no one, and sends one gap, when the set is missing, oversized or undecodable, when the reply is over its lifecycle budget, or when its events are not allowed. Every other event of the run stays held to the floor, its own `onCreate`, `onChange` and verb events included: a worker's `pending` mark replaces whatever mark was stored, so the parent cannot tell the run's own change from another principal's.

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): its floor applies to an HTTP frame's events, which wait for the commit.

Amended by [ADR-0199](0199-deleting-a-governing-anchor.md): a marked anchor is not deleted while a stored descendant takes its policy from it, so D4's tombstone now covers only an object created below the anchor's path after the delete or in a race with it; and deleting a marked anchor takes owner authority over its `$policy`.

No gap carries `missed`: not a live lag gap, the PostgreSQL trim gap or the open-time replay gap, on any backend, for the same reason. Accepted 2026-11-18 by Chris Byrd; see ADR-0169 "A lag gap carries no count". Wherever this ADR describes a counted replay gap, read it as count-less.

Accepted 2026-11-10 by Chris Byrd, with Q1 (`prop:` matchers move the floor, D11) and Q2 (tombstones, D4) decided as recommended. On 2026-11-10 he also accepted two amendments: a mark of another epoch withholds every event retained from before the boot, up to `boot_seq` (D2), and the per-path sweep rule (D4). On 2026-11-11 he accepted a third: the isolation republish dates a run by a sequence value reserved at its dispatch on both backends, and a run's own `pending` commit holds back its events like any other change during the run (D7, D10). On 2026-11-18 he accepted a fourth, with verb subscriptions in the same change and the gate's added store reads and the two residual behaviours recorded below: every delivery gate holds an event to the floor, not only one drained from the shared log, and reads the floor itself after its read check, so an event published before a change and judged after it is withheld on every store and both backends (D7, D8, D10). From the design for restactd#1278. He approved the behaviour on 2026-11-10
(restact/restact#78: an authorization floor at every server-visible change, a gap without `missed`,
and replay decided at open). Amends:

- ADR-0143: replay also stops at an authorization change, and the gap rule changes;
- ADR-0096: a cursorless replay starts after that change;
- ADR-0062: deleting a marked anchor leaves a tombstone and can now be refused `503`;
- ADR-0111 and ADR-0131: the one object owner write records the mark, online and offline;
- ADR-0083 and ADR-0110: subtree and verb-subscription deliveries decided after an authorization change are held
  to the same floor;
- ADR-0175: an open stream's per-event gate also reads the floor of an event its read check admits.

The draft text is restact/restact#112, which needs a maintainer's approval like any change to the
standard. It composes with ADR-0156, the deletion floor of restactd#1020, which is in flight. **No
feature token and no `wit/`, x-restact schema or discovery change.**

## Context

ADR-0143's residual: a reader who is revoked and then re-granted can replay what was published while
they were out. The SSE read gate decides once, at open, against the object's current state, and replay
then returns every retained event after the cursor. So:

1. An owner narrows `$policy.read` from `[sub:bob]` to `[owner]`.
2. A verb publishes private data on the topic.
3. The owner restores `[sub:bob]`.
4. Bob reconnects with his old `Last-Event-ID` and receives step 2's events.

The same holds for every input to the read decision the host controls:

- a marked anchor's policy, which governs its descendants (ADR-0062);
- a reown, which changes what the `owner` matcher means (ADR-0111, ADR-0131);
- the deletion of a marked anchor, which hands its descendants to the default `read=[public]`, so
  anyone can replay their history.

Three delivery paths have the same flaw for live events:

- **A stream that has not reached the event.** An SSE stream judges each event when it reaches it, against the
  object as it is then. A client that stops reading, a gate that waits for a read permit (ADR-0175), or the
  subscription loop's backlog can put that long after the publish.
- **PostgreSQL drain.** On PostgreSQL every event reaches a node through the LISTEN-driven drain
  (`deliver_since`, `host/src/pg/events.rs`). After a reconnect, that drain can deliver events minutes
  old to SSE streams and to verb subscriptions.
- **Isolation republish.** Under process isolation, the parent republishes a worker's events after the
  run.

All three decide authorization at delivery time, about events produced earlier.

## Decisions

### D1. The rule

A server never replays, counts in a gap's `missed`, or delivers an event published at or before the most
recent **authorization change** for the event's object, once that change has committed. That point is the
object's floor. An authorization change is any of these:

- **(a)** A change of the object's stored `$policy`. This covers setting, changing and removing it,
  and creating the object with one.
- **(b)** A change of the object's `$owner` on an object that already existed. Only reown does this,
  online or offline. The data plane can only restate the current owner (ADR-0111 D1), which changes
  nothing.
- **(c)** Either change on an ancestor that the object's governance walk reads. When the object has no
  `$policy` of its own and inheritance is on, the walk reads every ancestor, nearest first, up to and
  including the nearest marked anchor, or every ancestor when none is marked. So the rule covers:
  - creating or removing a `$policy` on an intermediate ancestor, which can mark or unmark it;
  - changing the policy of the governing anchor;
  - reowning the governing anchor.
- **(d)** The deletion of a marked anchor anywhere on that walk (D4).

The host cannot tell a narrowing from a widening when matchers name roles, groups, claims or
properties, so every change counts, harmless ones included. The cost is replay lost across a harmless
edit. A creation that stamps `$owner` is not a change. ADR-0143's incarnation boundary already covers
creation.

### D2. The mark

The mark is the pair `(epoch, seq)`. It is read inside the change's critical section, just before the
write.

`seq` is the largest event sequence number allocated so far:

- **In-process bus:** the bus counter (`EventBus.seq`).
- **PostgreSQL:** the `event_log` sequence's `last_value`, or 0 when `is_called` is false. This is an
  upper bound on every allocated number, committed or not. An append that races the change therefore
  either sits at or below the mark, and is withheld (the safe side), or was allocated after the read.
  `max(seq)` over the table would miss an append still in flight below the head.

"Published at or before the change" means `event.seq <= seq`.

`epoch` names the sequence space:

- **Non-durable bus.** It mints a random epoch at boot, because its counter restarts at 0.
- **Durable bus** (`RESTACT_DURABLE_EVENTS=1`). It stores its epoch with the log under `@events/log`
  and keeps it when it resumes the counter. If the log is missing, it mints a new one.
- **PostgreSQL.** The epoch is a constant. The sequence never restarts, because the clean reset
  truncates without `RESTART IDENTITY`.

A mark of the current epoch withholds up to its own `seq`. A mark of another epoch cannot be placed
among the current seqs, so it withholds every event retained from before this boot: up to the
high-water the bus resumed at boot, `boot_seq`. A durable boot can follow a
boot without the log, which changes an object's authority in an epoch of its own and then resumes the
old epoch over the old events; the foreign mark must keep those events away from the readers the change
added.

- **Durable bus.** `boot_seq` is the log's largest `seq`. The rule cannot tell a mark made during a
  suspension from one made before the epoch began, so any object whose latest authorization mark is of
  another epoch loses replay of the events retained before boot, at every restart, until its next
  authorization change. That covers every mark made before `RESTACT_DURABLE_EVENTS` was first enabled
  and before the log was last lost. Replay of events published after the boot is unaffected. The cost
  fails safe, and is the price of a rule that holds however an epoch changes.
- **Non-durable bus.** `boot_seq` is 0 and nothing earlier is retained.
- **PostgreSQL.** `event_log` keeps every boot's events, so the rule is not free there: the bus returns
  `u64::MAX` for a constant-epoch transport, and a foreign mark withholds everything. No store is marked
  outside the constant epoch (the server wires the transport before any write, a worker captures,
  reown reads the sequence, and backups carry marks with their events), so the case arises only from a
  hand-edited record, and then it fails closed.

The alternative is for a foreign mark to withhold nothing, which has no cost but is correct only while an
epoch never resumes over events older than a change made outside it. That needs a serving boot without
durable events to delete `@events/log`, a boot that adopts an epoch only with its log from one read, and
no worker or command ever writing the record.

Marks are recorded whether or not events are enabled. A durable log written before
`RESTACT_DISABLE_EVENTS` was set can still be replayed once events are back on.

### D3. Where the mark lives

The mark is a reserved attribute, `$replay-floor`, holding the string `"<epoch>:<seq>"`. It sits on
the object whose `$policy`, `$owner` or `prop:`-read property changed (D11) and is written by the same `put_attrs` as the change.
That makes it atomic with the change on every store, the same way `$provenance` is (ADR-0109 D10):
one map rewrite on Mem and Fs, one row on PostgreSQL.

Like every `$` name, it never appears in:

- a readable map, a listing, a query row or `shape`;
- `?meta=policy` or provenance.

A client write that names it is refused `400`, and a verb's `set`, `set-at` or `remove` refuses it.
It is outside the ETag basis, which names only `$owner`, `$policy` and the blob reference (ADR-0148 D1),
and a mark only changes alongside one of those or a `prop:` property.

Three code paths write it:

- the data-plane `PUT` or `PATCH` that changes `$policy` (a `null` removal included);
- `move_object_owner` (`host/src/reown.rs`), the one owner write, for both the online and offline
  reown;
- any commit that changes a `prop:`-read property (D11): the data plane, the verb commits and the secrets mount.

A verb cannot write a `$` name; a worker's `prop:` commit stores `pending:<parent epoch>`, not a mark (D11).

**Offline reown** has no running bus, so it takes the mark from the store:

- **PostgreSQL:** the sequence and the constant epoch. The command runs as one more node (ADR-0131).
- **Filesystem with a durable log:** the epoch and highest `seq` in `@events/log`.
- **Filesystem without one:** no mark. Nothing is retained across the restart that follows.

### D4. A deleted marked anchor leaves a tombstone

Deleting an object whose stored `$policy` carries `inherit: true` writes the store key
`@replay-floor/<path>`, holding the mark taken at the deletion. The `@` namespace is reserved: a key
there is never addressable as an object, listed or counted, just like `@shared/`.

- **When it is written.** Inside the delete's critical section, next to ADR-0143's `onDelete` boundary
  and before the store delete. This happens whatever `RESTACT_POLICY_INHERITANCE` says, so turning
  inheritance on later still finds the tombstone.
- **Failure.** If the key cannot be written, the `DELETE` is refused `503` and nothing is deleted,
  which is ADR-0143 D3's rule. The key is written right after the `onDelete` boundary and before the
  cascade, a secrets purge or any other removal, so a later failure leaves a tombstone over a live anchor.
  That only withholds more history, which is safe.
- **Re-creating the path does not remove it.** A re-created object without a policy no longer governs
  anything, but the tombstone still records when its descendants changed hands.
- **Sweep.** A tombstone at a path withholds only events on that path or below it, so it is removed once no
  such event that it withholds is retained anywhere a current or later boot can serve one. Those places are
  this bus's rings, the durable `@events/log` record whatever epoch it records (a later durable boot resumes
  it even after a boot that kept no log), and on PostgreSQL the retained `event_log` rows. An event is one the
  tombstone withholds when it is of the tombstone's epoch at or below its `seq`, or of any other epoch, whose
  seqs cannot be compared (D2). The sweep only reads `@events/log`; a record or log that cannot be read or
  parsed keeps every tombstone. It runs at boot and hourly on every serving parent, whether or not events
  are served, and reads the tombstones through a paginated prefix query, never a listing of every object.
  With events off nothing this boot publishes keeps a tombstone, so it goes at the next sweep unless the durable
  log record, at most 256 events, holds one under its path. On
  PostgreSQL replay is served only from `event_log`, so the check is one indexed range lookup on the topic per
  tombstone; this node's rings are counted too, which only keeps a tombstone longer. The sweep gathers the
  retained events after reading each page of tombstones, so a tombstone written while it runs is judged
  against a set that already holds the events it withholds.
- **Unmarked policies** never govern descendants, so deleting one changes no one's authority and
  leaves nothing.

### D5. The floor of a topic

`floor(topic)` is the highest current-epoch mark among:

- the object's own `$replay-floor`;
- when the object has no `$policy` of its own and inheritance is on, the `$replay-floor` of every
  ancestor the walk reads, plus the tombstone at every ancestor path on that walk, whether something
  is stored there now or not.

It is one executor method, which `ProcessExecutor` delegates to its inner executor as it does
`object_get`. It reuses `nearest_marked_anchor`'s walk, whose attribute reads already carry the marks,
so the floor and the read gate always agree about who governs. The only new reads are the tombstones.
A host topic (`@host/…`) has no object and no floor.

### D6. SSE replay

At subscribe, after the open read gate passes and the bus snapshot is taken, the server runs the read gate
again and then reads `F = floor(topic)`, both in one blocking read. Marks only grow, so reading after the gate
never yields less than the state the gate decided on, and a change that lands between the open gate and the
snapshot is refused by the second gate or cut by `F`.

Replay is the retained events with `seq > max(cursor, F, ADR-0156's deletion floor)`, then ADR-0143's
incarnation rule. Gap frames:

- **A boundary is held** in what remains: no gap, as ADR-0143 D1 says.
- **The floor withheld events from a cursor resume.** Three things must all hold:
  - the subscriber sent a cursor, `Last-Event-ID` or `?after=`, greater than 0;
  - `F` is above that cursor;
  - a retained event lay between the cursor and `F`, or the bus reports that the cursor lost events.

  Then one `gap` frame without `missed`. The count cannot be split at `F`, and it must not include
  withheld events, so it is left out.
- **Otherwise** the frame is unchanged.
- **A cursorless subscribe** starts after `F` and gets no gap. ADR-0096 gives it nothing to repair.

The bus API is unchanged. `subscribe_with_gap(topic, cursor)` returns what it does today, and
`sse_subscribe` applies the floor.

### D7. Deliveries decided after the publish

The floor also bounds every delivery decided after the event was published: a stream or the subscription loop
that reaches the event late, an event drained from the shared log, a worker's events republished after its run.
Two terms decide such a delivery, in this order: ADR-0156's deletion term, then the authorization floor. One
predicate holds both (D8).

- **The delivery gate.** `event_read_gate` serves exact-topic SSE live delivery, subtree delivery (ADR-0083) and
  verb-subscription delivery (ADR-0110), on every store and both executor backends. It first applies the read gate
  and refuses an event the subscriber may not read. Only then does it read `floor(topic)` and refuse an event whose
  `seq <= floor(topic)`. A floor that cannot be read refuses.

  Each gate reads the floor itself, for its own subscriber, when it judges the event, so a stream that reaches an
  event after a later change is held to that change. The floor is read after the read check: a change is written
  in the same record as its mark, and marks only grow, so any change the read check saw is in the floor the gate
  reads next. Read the other way round, a change landing between the two reads could widen the read check's answer
  and be missing from the floor. The comparison includes the mark itself, because a mark is the highest seq
  allocated when the change read it, so the event at the mark was published before the change.

  An event judged before a change that follows its publish commits is delivered under the authority it was
  published under. One judged after such a change commits is withheld, whichever way the change went.

  Three kinds of event are not held to the floor:
  - an `onDelete`, whose read set, taken under the delete lock (ADR-0159), already describes the authority just
    before the deletion;
  - a host topic's (`@host/…`) events, since a host topic has no object and no floor (D5);
  - a seq-0 `gap`, which has no seq to compare.

  Each consumer handles the refusal its own way:

  | Consumer | On a refusal |
  |---|---|
  | Exact-topic SSE | One `gap` frame without `missed` per run of refused events. Only a subscriber that passes the read gate reaches the floor check, so the gap tells a reader of the topic only that something was withheld. |
  | Subtree delivery | Suppressed with no frame (ADR-0083's no-stand-in rule). |
  | Verb subscription | Skipped and logged as `not-readable`. ADR-0110 D3's closed reason set does not grow. |

  The floor is read in the gate, never in the PostgreSQL drain, which runs on the PostgreSQL runtime, where a
  blocking store call would stall that runtime. An SSE stream's gate runs its reads on the blocking pool under a
  read permit (ADR-0175).
- **Isolation republish.** Before it starts a worker, the parent reserves a sequence value `S0`: the next value
  of the bus counter in-process, and `nextval` of the event sequence on PostgreSQL. No event is ever given that
  value. Marks are read from the same counter (D2), so a mark stamped before the dispatch is below `S0` and one
  stamped after it is at or above `S0`. After the run, the parent reads `floor(topic)` for each topic the run's
  events name. When that floor is at or above `S0`, or cannot be read, every event of the run on that topic is
  dropped, except the host's own `onDelete`, which its read set decides. The topic's exact-topic
  subscribers on this node that can read it get one seq-0 `gap`. Subtree
  streams get nothing, and verb subscriptions never see the events. If the reservation fails, `S0` is 0, which
  drops the run's events on every marked topic, except the host's own `onDelete`.

  The republished events take new seqs, above any mark stamped during the run, so the delivery gate cannot see a
  change the run overlapped; this check can. The delivery gate then covers the time from the republish to each
  stream's gate.

  This includes the run's own commit. A worker's `pending` mark (D11) reads as above `S0`, so a run that changes
  a property a `prop:` matcher reads loses its events, the host's own `onDelete` aside, on every topic that mark
  governs, its own `onChange` among them. The in-process executor dates each event by its own seq instead (D10).

### D8. Composing with ADR-0143 and ADR-0156

Replay starts after `max(cursor, deletion floor, authorization floor)` and then applies ADR-0143's
incarnation rule. Every delivery decided after the publish tests both floors with one predicate. The republish
applies the deletion term and then the floor to each topic. The delivery gate applies the deletion term before the
read gate and the floor after it (D7), and an SSE stream applies the deletion term again after the gate's reads,
since those reads judge the object as it is by then. Neither floor's withheld events are counted.

### D9. Optional-feature contract

There is no feature token, because the response shapes do not change. A gap without `missed` is
already valid: `missed` is optional. There
is also no off-switch, since this is an authorization fix. `RESTACT_DISABLE_EVENTS` still turns
eventing off.

A host without the floor replays across authorization changes, as before. The conformance check is
gated on `event-subscriptions` and `object-policy`. Until restact/restact#112 merges, it maps to the
reference host's own behaviour (`Doc::Restactd`).

### D10. Parity

The mark is stored with the object, and the floor is computed above the `Store` trait, so Mem, Fs and
PostgreSQL behave alike. They differ only in where the high-water mark is read (D2) and where `S0` is reserved
(D7): the bus counter in-process, the event sequence on PostgreSQL. The rule is the same on both.

The in-process and isolation backends apply the same floor:

- every mark writer runs in the parent, except a worker's `pending` stamp, which the parent replaces (D11);
- the floor is computed in the parent;
- the republish check runs in the parent.

They differ, on purpose, in what an event is dated by. The in-process executor dates each event by its seq, so a
delivery gate that judges it before a later change delivers it, and one that judges it after withholds it. An
isolated run's events are delivered after the run and are dated by `S0`, its dispatch, so an authorization change
the run itself commits drops all of its events except the host's own `onDelete`, its own `onChange`
included, while in-process the events published
before that commit reach the streams that judge them before it. ADR-0156 D8 makes the same trade for a deletion
during a run. The difference only ever withholds more.

Isolation needs Fs or PostgreSQL, so Mem never meets a worker.

### D11. A write to a property a `prop:` matcher reads moves the floor

A `prop:` matcher in the object's own `$policy.read` makes a property's value part of who may read. A
committed write that changes such a property is an authorization change under D1 and records a mark.

- **In-process:** the write records the mark in the same `put_attrs`, like a `$policy` write.
- **Isolation:** a worker cannot read the parent's counter, so its commit stores `pending:<epoch>`, the
  parent's epoch (sent with the request), and reports the paths it stamped. A mark that does not parse is
  above every event, as `pending` of the current epoch is; of another epoch it withholds the boot's history
  (D2). On the default bus a crash costs one boot; under a durable or PostgreSQL epoch a stale one holds until
  the next real mark. After the run, the parent replaces exactly the reported paths by compare-and-set under the object's
  lock, never over a newer real mark, with events disabled too. The replacing mark is read then, after the
  commit, so it bounds every event accepted before the commit. D7 has already dropped the run's events, except the host's own
  `onDelete`, on the topics the `pending` mark governs.

## Threat model

- **A subscriber who regains read** cannot replay, or receive in a delivery judged after the change, an
  event published before it, or see it counted. It learns only that a gap exists between its cursor and the change, with
  no content and no count, which is what the standard's SHOULD-gap rule accepts.
- **A verb author** cannot write `$replay-floor` (verbs refuse `$` names) or a tombstone (`@` paths are
  not addressable), and cannot forge the lifecycle events (ADR-0120).
- **A verb author under isolation** gains nothing by ordering its publishes around its own commit. Every event of
  a run whose topic's floor reached `S0` except the host's own `onDelete`, including through the run's
  own `pending`, is dropped. A run whose
  `prop:` write stores `pending` also drops concurrent isolated runs' events on that object until it ends. That
  needs write authority over a property that already decides who reads the object.
- **A caller who controls a request** that names `$replay-floor` gets `400`. Moving an object's floor
  takes owner authority over its `$policy`, or delete authority over a marked anchor, and those already
  govern that object's replay. A floor only reaches the object and the subtree that inherits from it,
  so no one can cut replay outside what they govern.
- **Tombstone growth.** Each tombstone costs creating a marked anchor, which counts against the object
  quota, and deleting it. D4's sweep keeps one only while an event under its path that it withholds is
  retained. With events off nothing this boot publishes keeps a tombstone, so it goes at the next sweep unless
  the durable log record, at most 256 events, holds one under its path. With events on, the deletion
  publishes `onDelete` on its own path. After a sweep, each remaining tombstone withholds a retained event at
  or under its path, so the ring and log budgets, times the path depth, bound them. Between sweeps they are
  bounded by the deletions since the last one.
- **Lowering a floor.** Nothing can. Marks only move forward within an epoch, and only a
  maintainer-run restore can bring back older ones.
- **Object values** cannot write a mark directly. A write to a property a `prop:` matcher reads moves
  the floor through D11.

## Alternatives considered

1. **A boundary event in the stream**, like ADR-0143's `onCreate` and `onDelete`. It works for the
   object's own policy but fails for inherited policy. Rings are per topic, so the anchor's boundary can
   be evicted while a descendant keeps older events. Copying the boundary to every descendant topic is
   unbounded, and it needs a new reserved name.
2. **A side key for every mark**, with no attribute. It is uniform and survives deletion by itself,
   but it costs two writes per change, which are not atomic on Fs, and one more read per walked path.
   The attribute rides the write and the walk that already happen. The side key is used only where a
   mark must outlive its object.
3. **A policy version stamped on each event.** It costs a governance walk at every publish, because a
   custom event's publisher does not hold the governing record. It also grows every retained event and
   still needs the walk at replay.
4. **Re-gating each retained event against the authority at its publish time.** The host keeps no
   history of policy states to do this with.
5. **One host-wide floor.** It needs a single read, but any user's policy edit would cut every
   subscriber's replay. That is a lever an attacker can pull at will.
6. **Wall-clock marks.** Events carry no time, and PostgreSQL nodes' clocks drift apart. A sequence
   mark compares in the space replay already uses.
7. **Bumping the surviving anchor instead of leaving a tombstone.** It needs the ancestor's lock while
   holding the deleted object's, which inverts the lock order. It also withholds that anchor's whole
   subtree, and with no surviving anchor it falls back to alternative 5.
8. **Purging retained events on a change.** This is not atomic across nodes, the reason ADR-0143
   rejected it too.
9. **Counting only widenings.** Role, group, claim and `prop:` matchers cannot be compared.

## Consequences

- A cursor resume after any policy or owner edit gets a gap without `missed`, then the events after
  the edit. A client handles it like any gap and refetches. A cursorless subscribe loses the events
  from before the edit.
- **Storage.** Objects whose policy or owner changed carry one more reserved attribute. Each deleted
  marked anchor keeps a small key for as long as its events are retained.
- **PostgreSQL cost.** Each `$policy` or `$owner` change costs one sequence read, and each isolated invocation
  one `nextval`.
- **Gate cost.** A delivery gate that admits an event then reads its floor: the object, and under inheritance each
  ancestor the walk reads and the tombstone at each. That roughly doubles the gate's store reads for an admitted
  event, for each subscriber, under the same read permit (ADR-0175). A refused event costs no floor read.
  An open exact-topic stream repeats its read check after the bus snapshot, before the floor read, so each open
  costs one more read check (the object and, under inheritance, each ancestor), under the permit it already holds.
- **Live delivery.** A stream that has not reached an event when a change to its object's authority commits gets
  one `gap` without `missed` for the run of events published before the change, harmless edits included, and
  refetches. A stream that keeps up sees no difference. A verb subscription skips those events as `not-readable`.
- **Isolation.** An action that changes a property a `prop:` matcher reads loses its events on the topics the
  change governs, its own `onChange` included. A reader of the object gets one `gap` and refetches. A verb
  subscription is not run for that change.
- **CLI.** `restact events tail` needs no change. `cli/src/sse.rs` keeps only `id`, `event` and
  `data`, and never reads `missed`. A gap has no `id:`, so the resume cursor stays where it was, and
  the gap prints like any event.
- **Tests.** Cargo unit tests, a new `scripts/replay-floor-test.sh` on both backends, PostgreSQL legs,
  and `OPT/EVENT-REPLAY-AUTHZ-FLOOR` in the conformance suite.
- **Docs.** The SSE section of `docs/http-api.md`, the events and lifecycle guides, the object-policy
  and reown pages, and the schedules-events cheat-sheet.

## Channel reach

- **HTTP API:** directly, through SSE replay, the gap frame and live delivery.
- **`restact mcp` bridge:** no change. It has no SSE surface, and the subscriptions it registers follow
  D7.
- **`restact events tail`:** prints the gap and needs no change.
- **`plugins/`:** the schedules-events cheat-sheet carries the replay rule and the gap.

## Residual risk

1. Changes at the identity provider (roles, groups, claims) and operator changes are outside what the
   host can mark. The operator changes are `RESTACT_POLICY_INHERITANCE`, the trusted-header mapping
   and the auth configuration.
2. A write committed before the change but published after the mark is read is replayed. This is
   `on_object_write` publishing after the lock is released. restactd#1020 closes it by publishing
   inside the critical section.
3. A restore of an older checkpoint can bring back older marks while a durable log remains. A restore
   is a maintainer action the host does not mark.
4. A mark that withholds everything silences live delivery as well as replay. A worker's `pending` mark withholds
   every event judged on its object, and on the subtree it governs, until the parent replaces it after the run. The
   parent learns which objects to replace from the worker's reply or, when there is no usable reply, from the
   `mark` frames the worker sent before it stored each mark. The current-epoch mark stays in place when the parent
   stops before it replaces it, when the replacement fails, and on the objects past `MAX_PENDING_MARKS` in one
   run. It also stays when, on PostgreSQL, a statement the worker had already sent commits after the replacement, and
   when the parent could not read the worker's last frames within the 250 ms it allows. The mark withholds for every
   reader, the owner included. On the default bus a restart bounds it to that boot's history; under a durable or PostgreSQL epoch it
   holds until the object's next authorization change. An unparseable mark, which only store corruption produces,
   does the same.
   Whether a verb can force one: the marks exist only for a writer of a property a `prop:` read matcher names, who
   can already change who reads that object, so no authority is gained and events are lost, never leaked. A verb
   can stamp more than `MAX_PENDING_MARKS` objects in one run if it may write that many such properties. It cannot
   make the parent kill the worker or send an undecodable reply by executing wasm alone: the worker stops wasm at its own,
   earlier deadline and still answers, a trap is an ordinary error reply whose marks are reported and replaced,
   and the reply bound is sized above anything a legitimate reply holds. Whether a verb can hold a host call past
   the kill deadline is not established here; a failing host or a signal from outside the guest needs no verb.
5. A durable Fs log resumes its counter at the highest persisted seq. That can be below existing marks, when the
   last persists were lost or when values reserved for isolated runs (D7) were never used by an event. The first
   events after such a restart sit at or below those marks, and replay withholds them until the counter passes.
   The same events are withheld from live delivery until the counter passes the marks.
   A floor read that fails in a delivery gate or the republish withholds. All of these lose events and never leak them.
6. The delegation-grant re-issue residual on the subscriber side stays as it is.
7. A change reads its mark inside the object's critical section, before its write commits. An event accepted for
   the topic between that read and the commit gets a seq above the mark and stays replayable, and deliverable to a
   stream that reaches it later, to readers the change admits. Under isolation the same holds when a worker
   publishes in that window after `S0` was reserved. The window is one store write.
8. Every change counts, so a harmless edit withholds from a stream every event published before it that the stream
   had not yet judged. Two streams on one topic can disagree: one that keeps up receives an event, one that lags
   gets a `gap` for it. Under read saturation (ADR-0175) streams lag more, so more of them see such gaps, and the
   floor read lengthens each gate's hold on its permit.
9. The republish reads each topic's floor once, before it publishes the run's events. A change that commits
   between that read and a publish is not seen: its mark is below the republished seqs, so those events reach
   live streams and replay to readers it admits. The window is one reply's republish.
10. On PostgreSQL the republish's `gap` reaches only the subscribers of the node that ran the worker. Other nodes'
    subscribers get neither the events nor a gap.

## Open questions

- **Q3. Order with ADR-0156.** *Recommendation:* whichever lands first owns the shared floor helper and
  the republish predicate, and the other adds its term (D8). Agree this with Nathan on restactd#1020.

## References

restactd#1278, #1020, #1259, #983; restact/restact#78, #112; ADR-0039, ADR-0050, ADR-0062, ADR-0083,
ADR-0096, ADR-0109, ADR-0110, ADR-0111, ADR-0120, ADR-0131, ADR-0143, ADR-0148, ADR-0156, ADR-0169, ADR-0175.
