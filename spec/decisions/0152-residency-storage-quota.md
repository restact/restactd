---
status: accepted
amends: [44, 52, 57, 129, 151, 160]
summary: >-
  RESTACT_QUOTA_STORAGE_BYTES caps the binary-value bytes each owner holds, replacing the per-node
  write meter. Each store keeps the bytes beside the ADR-0129 object count, moved by every write, so
  overwrite and delete free them. A verb's check adds its tree's net and superseded write-through
  bytes. 429 quota; not advertised; PostgreSQL migration 0018.
---
# ADR-0152 — Per-owner storage residency quota (restactd#183)

Amended by [ADR-0208](0208-verb-side-object-delete.md) (2026-12-20): a verb's `delete`/`delete-at` and `remove-bytes`/`remove-bytes-at` follow D3 unchanged; no change of rule.

Proposed 2026-11-07, from the design for restactd#183. Chris Byrd decided its four open questions
(Q1 to Q4) on restactd#183 on 2026-11-05; the design they were answered against was lost, so the
options are reconstructed below. Builds on ADR-0151 (#722, PR #1180). Nathan Byrd approved the
design's remaining choices on 2026-11-07: strict parsing of the variable (D5), keeping the table name
`object_counts` (D2), accepting rolling-upgrade byte drift repaired by a recount (R2), and the PR being
`Part of #227`.

Amends [ADR-0057](0057-windowed-quota.md) (`RESTACT_QUOTA_STORAGE_BYTES` becomes a cap on bytes
held, cluster-wide and durable; the in-memory write meter goes), [ADR-0129](0129-object-count-quota.md)
(the per-owner tally gains a bytes dimension), [ADR-0151](0151-blob-reference-counting-and-reclamation.md)
(its D5 note that `object_counts` becomes `owner_holdings`, and its consequence that quota is not
credited) and [ADR-0044](0044-runs-as-owner.md) section 4, as ADR-0129 did for the count (bytes follow
`$owner`; fuel and calls stay the caller's).

No standard change: no feature token, and no change to `wit/`, the draft, the registries, the
x-restact schema or discovery. The refusal is the registered `429 quota`. PostgreSQL gains
migration 0018.

## Context

`RESTACT_QUOTA_STORAGE_BYTES` counted bytes written, not bytes held. Every binary write debited
its full length to the writer (the frame principal for a verb), dedup ignored; nothing credited it;
the tally lived in memory per node, so it reset on restart and was N times the cap on an N-node
cluster. A user who kept replacing one large value hit the cap while holding little, and a hostile
one refilled storage after every restart. Under process isolation the worker could not meter it at
all, so restactd#227 (a) refused every binary write in a worker with `503` while a cap was set. The
embedding API's `RouteExecutor::object_put_blob` was not metered.

ADR-0129 already keeps an exact, durable, cluster-wide count of objects per `$owner`. ADR-0151 keeps
blobs reference-counted, pins bytes written but not yet committed to their invocation tree, and
reclaims them when the tree ends. Its write paths already read each old row's owner, blob and charge
once under their lock; the charge was unused, waiting for this ADR.

## Rulings (Chris, 2026-11-05)

| | Question | Options | Ruling |
|---|---|---|---|
| Q1 | What a verb's in-flight check counts | A: committed holdings only. B: committed, plus the tree's net change, plus the bytes it wrote through and then superseded, until the call ends. C: every byte the tree wrote through. D: net only | **B** (D3) |
| Q2 | Process isolation before this lands | (a) keep #227's fail-closed `503`. (b) an interim storage allowance handed from parent to worker. (c) let workers write unmetered | (b) is not merged; (a) stays until this lands; this removes it (D6) |
| Q3 | Who a data-plane binary `PUT` is charged to | the writer, or the object's `$owner` | **the owner** (D1) |
| Q4 | JSON attribute bytes | count them now, or leave them bounded by 1 MiB times the object cap | **uncounted**; a post-release follow-up issue |

Why the losing options lost: A lets a tree stage values that each pass and then all fail at commit,
and lets a loop of `set-bytes` on one object fill the disk until the call ends; D has the same loop;
C refuses a same-size overwrite at the cap, contradicting "an overwrite frees the space". Q2 (b)
became unnecessary once the cap moved into the store (D6). Q3's writer option needs a hidden
"charged to" member on every row, and the writer could not delete what fills its count (ADR-0129's
rejected alternative). Q4's count-now option makes every JSON write move the tally, so no write keeps
the PostgreSQL single-statement or Fs shared-lock fast path.

## Decisions

### D1. What is counted, and who is charged

A row's charge is its `$blob-size` when `$owner` and `$blob` are JSON strings and the text of
`$blob-size` (a string's contents or a number's literal) is 1 to 18 ASCII digits; otherwise 0. An
owner's holdings are the sum of the charges of the rows it owns.

- **Each referencing row pays.** A blob named by several rows counts against each row's owner, so
  dedup cannot hide bytes. One owner holding identical bytes at two paths pays twice.
- **The charge follows `$owner` on every path**, as ADR-0129 D1's count does: the data-plane `PUT`
  (Q3), a verb's `set-bytes` and `set-bytes-at` in any frame, `runs_as=owner` (its creations charge
  the verb's owner), lifecycle hooks, the embedding API, and reown, which moves the bytes with the
  row. No site declares anything; the store derives it.
- **Not counted:** code blobs (bounded by `RESTACT_QUOTA_VERBS`), JSON attributes (Q4), rows with
  no `$owner` (internal and legacy rows, as in ADR-0129).
- **`$blob-size` is trusted as `$owner` is.** It is a reserved `$` member that no client or verb
  write may set, and only the host writes it, from the length it measured.

Mem and Fs share one Rust function for the charge and PostgreSQL one SQL expression; a shared test
table pins them equal. This fixes the Fs charge, which read the string `$blob-size` as 0.

### D2. The store keeps the bytes beside the count

Each store keeps `(n, bytes)` per owner, moved by the row each write replaces and the row it writes,
inside that write's lock or transaction (ADR-0129 D2). A batch nets each owner's change across the
whole set first. The cap is a store setting fixed at open, and the tallies are kept whether or not
it is set.

- A write that raises some owner's bytes above the cap writes nothing and fails with the typed
  refusal ADR-0129 D2 defined, which now names its dimension (`objects` or `storage`), so every
  site that maps the count's refusal maps this one too.
- A write that keeps or lowers every owner's bytes is never refused: an owner over its cap can
  always delete, shrink, or overwrite with something no larger. Reown moves bytes and ignores the
  cap, as for the count.
- Owners are judged in ascending order, the count before the bytes for each, so every store names
  the same owner and dimension.

**Memory store:** under the mutex that guards the rows. **Filesystem store:** in
`object-counts.json`, whose value per owner becomes the pair, under `locks/object-index.lock`;
rises before the state file and falls after it (ADR-0151 D6's order), so a crash leaves the bytes
high, never low; the boot rebuild adds the bytes to its one walk of `state/`. A counts file that is missing beside rows is rebuilt under the lock by whichever process reads it first, as a torn one already is; this narrows ADR-0129's "workers never recount" to that repair. **PostgreSQL:** a
`bytes` column on `object_counts` (migration 0018, seeded from the rows), moved by the same
conditional upsert as the count, in ascending owner order. The single-statement fast path also
requires the row's charge to be unchanged, and `delete_attrs` credits the charge in its one
statement.

The table keeps its name. ADR-0151 D5 anticipated `owner_holdings`; a rename would break every
creation on an older node during a rolling upgrade, whose writes still name `object_counts`. An
added column with a default does not. The lock order is ADR-0151 D5's unchanged: the bytes live on
the step-3 row. An owner whose only change is bytes is now locked at step 3 too.

The bytes are kept in Rust, not by a trigger as `blob_refs` are. An older node does not move them,
so a rolling upgrade can leave the tally wrong until a recount. That is a quota error, not the data
loss that drove ADR-0151 to triggers, and a trigger would need the cap in a session setting and a
firing order that keeps the lock order on the fast path.

### D3. A verb's in-flight check (Q1 B)

The store's check is authoritative. The checks before it refuse early, before the bytes land, and
give a guest the code `quota` at the call. They cost nothing when no cap is set.

Each invocation tree keeps a ledger beside its pins, dropped when the tree ends. At a `set-bytes`
or an `atomic-invocation` `set-bytes-at`, with `o` the target's owner after the write, the call is
refused when

    held(o) + through(o) − credit(o) + len − base > cap

- `held(o)` is the store's committed bytes for `o`;
- `through(o)` is the bytes the tree has written through for `o`'s objects that are not the
  committed blob of their path: staged, superseded or discarded;
- `credit(o)` is each path's charge from before the tree that the tree's live stagings will replace,
  credited at most once per tree, so composing many frames over one object cannot multiply it;
- `base` is the target's committed charge, or 0 when the tree is already staging that path or
  committed its blob.

As in D2, this check never refuses a call whose rise `through(o) − credit(o) + len − base` is not
positive, so an owner over its cap can still shrink or rewrite a path at the same size; the store
still judges each commit (D2). The rise counts what
the tree superseded, so a second rewrite of a path already staged in the tree is a rise, and an owner
cannot pin unbounded superseded bytes by rewriting one path in a loop.

`through − credit` is the tree's net change plus what it superseded, which is ruling B. Every byte
the tree writes through stays pinned until the tree ends (ADR-0151 D3), so it stays in `through`
until then, except while it is the committed blob of its path, which `held` already counts. A frame
takes a path's length out of `through` only when its write of that path actually lands (the write
stored the frame's blob; the frame's success is not enough), and a later
write in the tree that replaces a blob the tree committed puts that length back. A conditional-mode
`set-bytes-at` commits at the call, so it reads `through(o) − credit(o)` and records nothing except
that put-back. The ledger is
advisory and can drift under composition; the commit is exact, and a guest that passes the call and
loses at commit is answered as ADR-0129 D4 answers a count loss: the invocation's writes are
discarded and the caller gets `429 quota`. A lifecycle hook fired inside an invocation is also
checked against the bytes the calls that fired it have staged and not stored, for the owner of the
row it writes, less what they replace and never below zero. What the hook stores or removes replaces
the credit those calls hold on that path.

A data-plane or embedding-API `PUT` checks `held(o) − charge(stored row) + len` under the object
lock, after the write gates and ADR-0129's admission (count, then ancestry probe), before its bytes
are written. A row with no owner is not checked.

### D4. The refusal

`429` with the code `quota`, the existing `storage` dimension and `detail`, no `Retry-After`. A
guest sees `invocation-error` code `quota`.

**Hidden objects.** A write to an object the caller may not read is answered as the same write at
an empty path (ADR-0129 D4). For a binary write that answer now includes this check charged to the
caller, after the count, so `429` against `404` says nothing about the hidden object.

### D5. Configuration

`RESTACT_QUOTA_STORAGE_BYTES` is the cap on the bytes each owner holds. It takes ADR-0129 D6's
rules: unset, empty or `off` is no cap; a whole number is the cap (`0` forbids binary values); any
other value refuses boot and names the variable. Before, a bad value silently meant no cap. Storage
is still never windowed (ADR-0057). The boot posture line is unchanged.

The write meter is deleted, not kept as an upload-rate budget. It was never a rate (no window), it
had the per-node, reset-on-restart defects this ADR removes, and a real rate budget would need a
window and a cross-node column that nothing asks for. Churn is already bounded: each binary `PUT`
debits a call, the in-flight caps bound concurrency, `RESTACT_MAX_BLOB_BYTES` bounds one value, and
ADR-0151 frees what an overwrite replaces.

### D6. Process isolation

The parent hands each worker the resolved cap as it hands `RESTACT_QUOTA_OBJECTS`, and a worker
started without it refuses to start. The worker's own store handle enforces the cap against the
shared tally (the Fs file under its flock, the PostgreSQL table), and the whole invocation tree,
with its ledger, runs in the worker. The `503` of restactd#227 (a) is removed, and the allowance of
#227 (b) is not needed.

### D7. Discovery

Not advertised, like every other quota (ADR-0129 D7): the cap is deployment configuration a client
cannot use beyond the `429` it already handles. No feature token, no conformance check. Without a
cap, the tallies are still kept and nothing is refused.

## Threat model

An attacker who controls a request, a verb or an object value can store binary values only as the
principal of its frame, and each is charged to the row's fixed `$owner`. It cannot aim the charge
at a victim: writing into another owner's object needs that owner's write grant, and then raises
the owner's holdings by at most `RESTACT_MAX_BLOB_BYTES` per object it may write. It cannot
understate a charge, since `$blob-size` is reserved and host-written, and dedup does not help. One
tree holds about the cap in flight at most, within D3's advisory drift; concurrent trees can hold
more, transiently, until each ends (R3). An authorized writer of another owner's object learns one bit, whether that owner is at
its cap; the check runs after every authorization gate and hidden objects answer as empty paths.
The check only refuses, so the capability never exceeds the caller's authority.

## Alternatives considered

- **Counting each distinct blob once per owner.** Needs a per-(owner, blob) reference table beside
  `blob_refs`. Rejected: the issue asks for "each referencing owner", and per-row needs no table.
- **Charging the blob's real length** (a stat or `length(bytes)` join) instead of `$blob-size`. A
  read per write for a value the host already wrote and protects. Rejected.
- **A PostgreSQL trigger for the bytes**, exact during rolling upgrades. Rejected in D2.
- **Renaming `object_counts` to `owner_holdings`**, with or without a compatibility view. Rejected
  in D2.
- **A durable reservation for in-flight bytes** in the store. A store write per `set-bytes` and a
  second expiry mechanism for crashed trees; the in-flight term belongs to one tree. Rejected.
- **A new variable for residency, the old one kept as the meter**, or one variable capping both.
  Two knobs and the meter's defects, or the "replacing one value trips the cap" bug. Rejected (D5).
- **Counting code bytes** (modules, sources, history). Shared across owners, bounded by
  `RESTACT_QUOTA_VERBS`. Rejected for now (R5).
- **Advertising the cap.** As ADR-0129 D7. Rejected.

## Consequences

- Overwrites and deletes free storage quota; restarts and extra nodes no longer reset or multiply
  it; binary writes under process isolation work with a cap set.
- A writer can be refused because the object's owner is full.
- A malformed `RESTACT_QUOTA_STORAGE_BYTES` now refuses boot.
- A binary write that changes an owner's bytes leaves the PostgreSQL fast path and locks that
  owner's counts row (a hot row for a busy owner); on the filesystem it rewrites the counts file.
- `Store` gains `storage_cap` and `owner_stored_bytes`, no defaults; the executor's storage-meter
  methods and the in-memory tally are deleted.
- ADR-0151's consequence "quota is not credited" no longer holds.
- The embedding API's binary writes are capped.

## Channel reach

- **HTTP API.** A binary `PUT`, and an action whose verb calls `set-bytes` or `set-bytes-at`, can
  answer `429 quota` by the owner's holdings; an overwrite no longer trips it; binary writes under
  process isolation no longer answer `503`. No route, header, status, code or discovery member
  changes.
- **`restact mcp` bridge.** No change: it forwards problem responses as tool errors. The host's
  `/mcp` facet runs through the same executor.
- **`plugins/`.** The config cheat-sheet's storage row (no longer per node), the `429` row of
  `error-codes.md`, and the quota note in `objects.md`; then `make plugins-sync` and
  `make plugins-check`.
- **Downstream.** Embedder docs that describe the variable as a meter need a wording update.

## Residual risk

- **R1, filesystem overcount.** A crash or a killed worker leaves the bytes high until the next
  boot, as ADR-0129 R1.
- **R2, PostgreSQL drift.** An older node during a rolling upgrade, or a hand edit, moves rows
  without moving the bytes; older nodes do not enforce the cap. The recount in docs/operate/storage.md repairs it.
- **R3, transient disk use above the cap.** Concurrent trees of one principal (at most ADR-0144's
  per-principal cap per node) each write through up to the cap, and a data-plane `PUT` writes its
  bytes before the row check. ADR-0151 reclaims them when each call ends. Another writer that
  overwrites a blob a tree committed hides that blob from the tree's ledger until the tree ends.
- **R4, JSON attributes** (Q4) are bounded only by 1 MiB times `RESTACT_QUOTA_OBJECTS`, and not at
  all without it. The documentation tells operators to set both.
- **R5, code bytes** are bounded only through `RESTACT_QUOTA_VERBS`.
- **R6, shared and delegated buckets.** The shared `anonymous` owner, opted-in `runs_as=owner`
  owners and many identities per person, as ADR-0129 R3, R4 and R6. Nodes with different caps, as
  ADR-0129 R7.
- **R7, legacy ownerless rows** are not charged.
- **R8, double payment.** One owner pays twice for identical bytes at two paths, by design.

## Testing

Store tests on all three stores: the charge table (Rust and SQL), create, overwrite, delete,
dedup, the cap and its exact boundary, a shrinking write over the cap, whole-batch refusal, reown,
the race at the cap (two Fs handles, two PostgreSQL connections), the Fs rebuild from a missing,
tampered or old-format file, migration 0018's seed with an older node's insert, the fast path, and
ADR-0151's lock-order harness with size-changing writes. Host tests on both executor backends for
each D3 and D4 case (including composition crediting a base once and a discarded frame), the
configuration values, and the worker hand-over. `scripts/binary-test.sh`, `scripts/quota-test.sh`
(both backends, restart on one data directory) and `scripts/postgres-test.sh` (trip on one node,
refused on the other, freed by a delete there).

## References

- restactd#183 (this ADR), #227 (set-bytes; its (a) and (b)), #722 and PR #1180 (ADR-0151), #391
  (ADR-0129), #1000 (its P2b item is this one).
- ADR-0044, ADR-0053, ADR-0057, ADR-0111, ADR-0129, ADR-0144, ADR-0145, ADR-0151.
- `host/src/quota.rs`, `host/src/store.rs` (`RowKey`, `put_row`, `ObjectQuotaRefusal`),
  `host/src/pg/store.rs` (`write_rows`, `delete_attrs`), `host/src/wasm_exec.rs` (`CallStack`,
  `stage_bound_blob`, `buffer_foreign_blob`), `host/src/wasm_exec/data.rs`
  (`object_put_blob_pending`), `host/src/wasm_exec/creation.rs` (`hidden_answer`),
  `host/src/data_plane.rs`, `host/src/process_exec.rs`.
