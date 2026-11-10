---
status: proposed
amends: [50, 83, 110, 120]
summary: >-
  An onDelete carries the read policy that governed the object at deletion, resolved under the delete
  lock into principal-independent atoms, in place of its attributes. Mem and Fs keep it in memory only;
  PostgreSQL stores it in an event_log column cleared after RESTACT_PG_RETENTION_SECS. One store-free
  check gates every onDelete event delivery. The hook gate is unchanged. No feature token.
---
# ADR-0159 — An `onDelete` carries its pre-delete read set on every transport (restactd#219)

Proposed 2026-11-10. Driven by restactd#219, which Chris Byrd moved to pre-release on 2026-11-10.
Resolves ADR-0110 residual 1 and removes the exact-topic carve-out in its residual 3. Amends:

- ADR-0050: `event_log` gains a column and `restact_event_append` a parameter (migration 0016);
- ADR-0083: what an `onDelete` carries for the subtree read gate, and the ring no longer keeps it;
- ADR-0110: `onDelete` deliveries work on PostgreSQL, and alternative M's premise is restated (D6);
- ADR-0120 D8: the hook gate keeps its rule and its mechanism; moving it to the carried set is open (D4, Q4).

It composes with ADR-0143 and with [ADR-0158](0158-sse-replay-authorization-floor.md) (D4 tombstones,
D7 late deliveries), and leaves ADR-0156 (restactd#1020, in flight) untouched. **No feature token, and
no `wit/`, x-restact schema, registry or discovery change.** The draft needs no normative change; one
clarification is flagged for a maintainer (Q1).

## Context

The Events draft decides an `onDelete` delivery on the authorization the object had "as a GET an
instant earlier", and a server that cannot establish it must not deliver. The host captures the
object's attributes under the delete lock (`delete_pre_attrs`, `#[serde(skip)]`) and every gate
re-resolves the policy from them. Three problems follow.

1. **PostgreSQL delivers no `onDelete` to a gated consumer.** Every node, the origin included,
   rebuilds events from `event_log` rows, which hold no snapshot. Verb subscriptions and subtree SSE
   fail closed with `no-pre-delete-snapshot`. The exact-topic stream admits a snapshot-less `onDelete`
   by a carve-out (restact#308), so on PostgreSQL a reader revoked after open still receives its
   topic's deletion.
2. **The gate walks the anchor live.** For an object that inherits its policy (ADR-0062), the gate
   resolves the governing anchor from the store at delivery, not at deletion. If the anchor is
   deleted or widened in between, the walk reaches a wider policy, up to the `read=[public]` default,
   and the `onDelete` reaches a principal who could not read the object an instant before it went.
   Subscription and subtree deliveries run on other tasks after the lock is released, so the window is
   real on Mem and Fs too.
3. **Retention.** The snapshot is every attribute of the deleted object: content, owner, policy and
   any secret-mount metadata. Rings keep it in memory until eviction, which ADR-0083 said they would
   not. Carrying it across PostgreSQL as it stands would write deleted content into the shared log.

## Decisions

### D1. An `onDelete` carries its pre-delete read set

`object_delete_locked` already computes the object's `EffectivePolicy` (own `$policy`, else the
nearest marked anchor's, else the default) to decide the delete, inside the critical section. After
every refusal a client can cause and before `publish_delete_boundary`, it turns that same value's
`read` list into the **pre-delete read set**. This adds no store read, and the set comes from the same
state the delete was decided on.

- **Form.** The set is the `ReadAtom` normalization ADR-0149 already uses (`policy::read_atoms` over
  the effective policy's owner and context attributes): `Everyone`, `Anon`, `Sub`, `Role`, `Group`,
  `Scope`, `Claim`. The `owner` matcher becomes `Sub(owner)`, or `Anon` for the anonymous owner.
  `prop:<name>` becomes `Sub(value)` when the governing record's stored value is a string, and
  nothing otherwise. `readers:` and unparseable matchers become nothing. The set is sorted and
  deduplicated, and any `Everyone` collapses it to `[Everyone]`.
- **Admission.** A principal is admitted when some atom admits it: `Everyone` admits all; `Anon`
  admits a principal with no subject; `Sub(s)` admits subject `s`; the others test the principal's
  roles, groups, scopes or claims.
- **Parity rule.** For every principal whose subject is not the reserved `anonymous`, the set admits
  exactly the principals `EffectivePolicy::allows_read` admits. A credential naming `anonymous` is
  refused on every authentication path (the M3 posture), and for it the set never admits where
  `allows_read` would not, because `read_atoms` drops an owner or `prop:` value of `anonymous`. A
  table test pins the rule. `read_atoms` matches every `Subject` variant with no wildcard arm, so a new
  matcher kind cannot compile until it is placed.
- **Contents.** Matcher names and the subjects they resolve to. No object content, no `write` or
  `delete` list, and no `$owner` unless the read policy names `owner`. The default policy stores
  `[Everyone]`, which names no one.
- **Cap.** The encoded set plus the event's data may not exceed `RESTACT_EVENT_MAX_DATA_BYTES`, the
  largest event a verb may publish, so the log's byte bound and its boot check do not move. A set over
  the cap is replaced by the empty set, which admits no one. One `warn` line names the escaped object
  path and the size, never a matcher. The cap applies before the transport, so every store agrees.
- **Type.** `Event.pre_delete_read: Option<Arc<PreDeleteRead>>` replaces `delete_pre_attrs` and is
  still `#[serde(skip)]`. `None` means the event carries no set (reason `no-pre-delete-snapshot`, the
  name ADR-0110 D3 fixed); an empty set means no one is admitted (reason `not-readable`).

### D2. Where the set travels

- **In process (Mem, Fs).** The set rides the `Event` on the topic channel, the subtree channels and
  the global tap. `fan_out` removes it before the ring push, and the durable log never serialized it.
  Replay never holds an `onDelete` (ADR-0143's incarnation rule), so nothing reads it there. It never
  reaches disk, and the ring's byte budget stops counting it.
- **PostgreSQL.** `event_log` gains a nullable `pre_delete_read text` column holding a strict JSON
  encoding of the atoms, with `CHECK (pre_delete_read IS NULL OR name = 'onDelete')`.
  `restact_event_append` takes it as a new parameter and inserts it in the same statement, so the set
  commits with its event and before the `NOTIFY`. The row's `bytes` charge includes the encoded
  length, so the ledger counts it. `deliver_since` selects the column and decodes it strictly: unknown
  atom kinds or any malformation yield `None` (fail closed) and one `warn` line naming the seq.
  `replay` does not select it.
- **Transport seam.** `EventTransport::publish` gains the typed set, and encoding lives in one place
  beside the type. The NOTIFY payload stays the bare seq.
- **The origin node** receives its own `onDelete` through LISTEN like every peer, so no node is
  special.
- **Both executor backends.** `ProcessExecutor::object_delete` runs in the parent, so the set is
  computed by the same code under either backend. A worker never publishes `onDelete` (ADR-0120 D1),
  and the capture protocol carries `(topic, name, data)` only.

### D3. PostgreSQL clears the set after the retention window

The set is needed only until every node has drained its row. The leader prune tick sets
`pre_delete_read` to NULL on rows whose `created_at` is older than `RESTACT_PG_RETENTION_SECS` (default
3600), in the same batched, `SKIP LOCKED` style as its other prunes. A partial index on `created_at`
`WHERE pre_delete_read IS NOT NULL` keeps the scan to the few rows that hold one. The row itself stays
for replay and gap accounting. `bytes` is not reduced, so the ledger stays an upper bound. A node that
drains a row after the clear sees `None` and withholds it, which affects only a node more than the
window behind. A verb subscription is delivered by whichever node claims it first, normally a current
one. The byte and row bounds delete rows sooner on a busy log.

### D4. One store-free gate for every `onDelete` event delivery

- **`event_read_gate`.** Its `onDelete` branch checks the carried set: `None` gives
  `no-pre-delete-snapshot`, a set that admits the principal gives `Ok`, anything else `not-readable`.
  It reads no store and walks no anchor. That one gate serves subtree SSE (ADR-0083), verb
  subscriptions (ADR-0110), and the exact-topic stream's live delivery and replay re-gate (restact#308).
- **The exact-topic carve-out goes.** `sse_admits` stops admitting `no-pre-delete-snapshot`, so a
  topic's own `onDelete` passes the same gate as any other delivery, on every store. A real `onDelete`
  always carries a set, so this changes nothing on Mem and Fs. On PostgreSQL it ends the delivery to a
  subscriber who lost read before the deletion.
- **Hooks.** `fire_hook`'s `onDelete` registrant check keeps its current mechanism: the attributes
  snapshot taken under the delete lock, resolved to a policy and walked against the live anchors after
  unlock. ADR-0120 D8's rule, the pre-delete authorization of the registrant's subject-only principal,
  is unchanged. `object_delete_locked` still returns the attributes. Moving the hook to the carried set
  is Q4; its decision goes in a later amendment.
- **`Executor::object_readable_from_snapshot` is removed** from the trait and its three
  implementations, since nothing calls it.

| Consumer | Mem / Fs today | PostgreSQL today | After |
|---|---|---|---|
| Subtree SSE | snapshot, live anchor walk | always suppressed | carried set |
| Verb subscription | snapshot, live anchor walk | always skipped | carried set |
| Exact-topic SSE, live | snapshot, live anchor walk | admitted ungated (carve-out) | carried set |
| `onDelete` hook | snapshot, anchor walk after unlock | snapshot, anchor walk after unlock | unchanged (Q4) |

### D5. Composition with ADR-0143 and ADR-0158

- **ADR-0158 D7 (late deliveries).** Every PostgreSQL event is late. For a late `onDelete` the gate
  runs the set check first, then the floor check; both must pass. Whichever change lands second adds
  its term to the branch.
- **ADR-0158 D4 (tombstones).** The tombstone and the set are produced in the same critical section.
  `floor(topic)` counts tombstones at ancestor paths only, so deleting a marked anchor never withholds
  that anchor's own `onDelete`. A later change on an ancestor raises the floor above the event's seq
  and withholds a late delivery, the safe direction. A test pins both.
- **Fields.** The late mark and the set are separate never-serialized `Event` fields, and
  `deliver_since` sets both.
- **ADR-0143.** Unchanged. Replay holds no `onDelete`, so it never needs the set, and the replay
  filter's re-gate now fails closed for any `onDelete` that reaches it.
- **ADR-0156** changes where replay starts and the republish predicate, not the `onDelete` branch.

### D6. A skip still takes the subscription claim

With the set carried, every node reaches the same `onDelete` verdict from the same set and the same
subject-only registrant. The claim no longer guards finality for these skips; it keeps the skip logged
once cluster-wide and the cursor monotonic. Its cost was the reason to drop it: with no set on
PostgreSQL every `onDelete` skipped on every node. Now a skip happens only for a registrant who could
not read the object, and its claim rides the event's batched claim statement (restact#691). ADR-0110
alternative M's premise reads "every node reaches the same verdict from the same shared state and the
same carried read set".

### D7. Optional-feature contract

No token. This is an authorization fix inside the meaning of tokens already advertised
(`event-subscriptions`, `verb-subscriptions-read-gate`, `targeted-invalidation`), and no response or
frame changes shape: an `onDelete` frame is still `{event, object, subject}` plus the publisher stamp.
There is no off switch, as for every read gate. A server that cannot carry the set withholds the
event, which the draft permits and `AUTHZ/SUBDELIVER-DELETE` detects for a reader at delete time.

### D8. Parity

The same resolution produces the same set on every store and both backends (D2). Mem and Fs carry it
on the in-process bus and PostgreSQL in the column, and all three reach the one gate (D4). The proof
is the parity table test, cargo tests of the bus and both transports, the conformance checks run by
`scripts/conformance-test.sh` on both backends, and the PostgreSQL two-node suite in both executor
modes.

## Threat model

- **A verb author** cannot publish an `onDelete` (`403`, ADR-0120 D1) or set the field: it is
  host-only, never parsed from `data`, and a worker's capture carries no such field. A verb that writes
  a property a `prop:` matcher reads needs write authority on that property, and that already decides
  who the live policy admits. The set reflects the state a GET an instant earlier would see.
- **An object value** becomes a `Sub` atom only through a `prop:` matcher. An oversized value hits the
  cap and empties the set, which only withholds that object's own `onDelete`. A writer could already
  do that by setting the value to another subject. The cap equals the largest verb event, so deletes
  give no faster way to flush the shared log than publishing does.
- **A deleter** gets the set computed only after the delete gate and preconditions pass, from the
  stored policy. A refused delete publishes nothing. The deleter chooses nothing in the set.
- **A subscriber** receives an `onDelete` only when the set admits it. The set never reaches the wire,
  a log line or a metric label.
- **A database role.** One that can write `event_log` could forge a set, as it could forge event data
  or rewrite policies; the database is in the trusted base (ADR-0050). One that can read `event_log`
  sees a deleted object's read set for at most the retention window, and can already read every live
  object's policy in `attrs`. NOTIFY still carries only the seq, so a role with LISTEN but no table
  grant learns nothing new.
- **A malformed or cleared column** decodes to `None` and is withheld.
- **Authority.** A principal is admitted exactly when the effective read policy at the delete admitted
  it (D1's parity rule), which is what a `GET` an instant earlier answered `200` for. No capability
  widens, and no invariant in `CLAUDE.md` or `host/CLAUDE.md` is weakened. The live anchor walk this
  removes was the one place a wider, later policy could decide.

## Alternatives considered

1. **Carry the full attributes across PostgreSQL.** It writes deleted content, owner and secret-mount
   metadata into the shared log and its backups until trimmed, multiplies row size, and keeps the live
   anchor walk. It fails the data-minimisation test outright.
2. **Carry a governance subset** (`$owner`, `$policy`, the values `prop:` matchers read). Smaller, but
   the gate still walks the anchor at delivery, with problem 2's widening, store reads for every
   subscriber, and `write`/`delete` lists no gate needs.
3. **Precompute a verdict per subscription at the delete.** SSE connections on other nodes cannot be
   enumerated. It adds store reads inside the critical section and stores registration ids.
4. **Carry one "public" bit.** The smallest option, but it denies every legitimate reader of a private
   object, the owner included, and fails `AUTHZ/SUBDELIVER-DELETE`.
5. **Put the set inside `data`.** `data` is the wire payload, so one serializer slip shows the
   policy to every subscriber.
6. **Send it in the NOTIFY payload instead of a column.** Nothing would stay in the table, but any
   role that can connect may LISTEN with no table grant, payloads are capped at 8000 bytes, and a
   reconnecting node loses them.
7. **A side table keyed by seq.** It needs a cascade on every trim, cannot express the
   `name = 'onDelete'` check without a trigger, and costs a second insert. Retention is the same as a
   column's.
8. **Hash or HMAC the atoms.** It needs a cluster-wide key and its rotation. The deleter's subject is
   already plaintext in `data`, a database reader sees live policies, and D3 bounds retention. Q2
   records it.
9. **Keep the live anchor walk.** It decides on a policy later than the one the draft names, and pays a
   store walk per subscriber per event.
10. **Keep the exact-topic carve-out.** Nothing needs it once a real `onDelete` always carries a set,
    and it is the PostgreSQL leak in problem 1.
11. **Drop the claim for an `onDelete` skip.** It saves at most one batched statement per event on a
    node where every candidate skipped, at the price of one log line per node per skip (D6).
12. **Refuse a delete whose set is over the cap.** It turns an oversized policy or property into a
    denial of service on its owner's own delete. Withholding the notifications is the smaller loss.

## Consequences

- **PostgreSQL delivers `onDelete`** to verb subscriptions, subtree streams and the topic's own
  stream, each gated on pre-delete authority. `scripts/postgres-test.sh` phase H2's pinned skip flips
  to a delivery, and phase H5 needs another way to drive the claim path.
- **Mem and Fs** stop keeping deleted objects' attributes in the rings, and the `onDelete` gate stops
  reading the store. An inherited object's `onDelete` is decided by its anchor's policy at the delete,
  not at delivery: the one observable change on these stores, and the fix for problem 2.
- **Migration 0016** (verify the number at implementation: 0013 and 0015 are claimed on other
  branches) adds the column, the check, the partial index, and drops and recreates
  `restact_event_append` with the new parameter and the same `SET search_path FROM CURRENT`. There is
  no 8-argument overload: nothing is deployed, so there is nothing to stay compatible with, and an
  older binary against a migrated database cannot publish.
- **Code.** `policy.rs` (the type, admission, encoding), `wasm_exec/data.rs`, `wasm_exec.rs`,
  `events.rs`, `registrations.rs`, `lib.rs`, `pg/events.rs`, `pg/mod.rs`, the executor trait and its
  implementations, and their tests.
- **Docs.** `docs/http-api.md` (the "on PostgreSQL every `onDelete` delivery is skipped" sentence),
  `docs/configuration.md` (`RESTACT_EVENT_RING_MAX_BYTES` no longer counts a snapshot;
  `RESTACT_PG_EVENT_LOG_MAX_BYTES` counts the set; `RESTACT_PG_RETENTION_SECS` and
  `RESTACT_PG_PRUNE_INTERVAL_SECS` describe the clear), the schedules-events plugin cheat-sheet,
  and "Amended by" notes on ADR-0050, 0083, 0110 and 0120 when this is accepted.
- **Conformance.** New checks for the topic's own and the subtree `onDelete` gates;
  `AUTHZ/SUBDELIVER-DELETE`'s comment about PostgreSQL goes.

## Channel reach

Host-side and channel-neutral (ADR-0052). The gate runs in the server, so the HTTP API's SSE and
subscription surfaces, the `restact mcp` bridge's registration tools and the `plugins/` skills all see
the same deliveries without change. Only the plugin cheat-sheet's PostgreSQL caveat changes, and the
bridge needs no edit.

## Residual risk

1. **A PostgreSQL node more than `RESTACT_PG_RETENTION_SECS` behind** withholds the `onDelete` rows it
   drains late. It fails closed.
2. **Broadcast slots** hold a set in memory until a later event overwrites the slot. The bound is the
   channel capacity, and nothing reaches disk.
3. **Principal-side matchers** use the principal the gate is given, as every read gate does: the SSE
   subscriber's credentials from open, and the registrant's subject-only principal for subscriptions
   and hooks.
4. **A PostgreSQL backup** taken inside the window carries the recent sets with their rows.
5. **The parity rule rests on `read_atoms` and `matches_ctx` staying in step.** The exhaustive match
   catches a new matcher kind; the table test catches a changed one only if it covers the case.

## Open questions

- **Q1 (spec, flag only).** The Events draft, and the per-event gate stackumi/restact#112 adds, should
  say a topic's own `onDelete` on an exact-topic stream is decided on pre-delete authorization like
  every other `onDelete` delivery. A maintainer decides whether #112 or a follow-up carries it.
  Recommendation: add it to #112.
- **Q2.** Hash the atoms (alternative 8)? Recommendation: no.
- **Q3.** Over the cap, withhold (D1) rather than refuse the delete (alternative 12)? Recommendation:
  withhold.
- **Q4.** Move the hook gate to the carried set (D4, ADR-0120 D8's mechanism)? Recommendation: yes. It
  is a separate task and can be dropped without touching the rest. Open: the hook keeps its current
  mechanism, and the decision goes in a later amendment to this ADR.
- **Q5.** Reuse `RESTACT_PG_RETENTION_SECS` for the clear rather than add a variable or skip the clear?
  Recommendation: reuse.
- **Q6.** Order against restactd#1278's late-delivery task and ADR-0156. Recommendation: land after
  #1278's first two tasks; the later of this and the late-delivery task adds its gate term.

## References

- restactd#219; restact#308 (exact-topic per-event gate); restact#683 and restact#691 (claims).
- ADR-0050, ADR-0062, ADR-0083, ADR-0110 (residuals 1 and 3, alternative M), ADR-0120 D1 and D8,
  ADR-0143, ADR-0149 (`read_atoms`), [ADR-0158](0158-sse-replay-authorization-floor.md) D4 and D7.
- Events draft, `onDelete` delivery and its authorization (`restact-specs/draft-byrd-restact-events-00.md`);
  stackumi/restact#112.
- `host/src/wasm_exec/data.rs` (`object_delete_locked`, `EffectivePolicy`), `host/src/policy.rs`
  (`read_atoms`, `matches_ctx`), `host/src/events.rs`, `host/src/registrations.rs`
  (`event_read_gate`), `host/src/lib.rs` (`sse_subscribe`), `host/src/pg/events.rs`,
  `host/src/pg/mod.rs` (`prune_tick`), `host/src/pg/migrations/0010_event_log_bounds.sql`.
