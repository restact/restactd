---
status: proposed
amends: [48, 50, 53, 100, 125]
summary: >-
  Binary object values are deleted when nothing references them. Each store keeps an exact reference
  count in the write's own critical section (Mem mutex, Fs index flock, PostgreSQL triggers), plus pins
  for bytes written before their row commits. A commit naming absent bytes gets 503. Fs
  checkpoints hold reclaim. Two reclaim counters. No feature token, WIT or schema change but PG migration 0014.
---
# ADR-0151 - Blob reference counting and reclamation (restactd#722)

Amended by [ADR-0152](0152-residency-storage-quota.md): reclaim and overwrite credit the owner's stored bytes; the table keeps the name `object_counts`.

Proposed 2026-11-05, from the design for restactd#722; Chris Byrd decided its open questions OQ-2 and OQ-3 on
restactd#722 the same day. Amends ADR-0053 (the blob store is no longer write-once), ADR-0125 (D2: what
makes a snapshot reference-closed), ADR-0050 (schema, the first database triggers, mixed-version safety),
ADR-0048 (the checkpoint now holds reclaim) and ADR-0100 (two metric rows). Replaces restactd#1000's B2
"one deleter"; its B1, B3 and B5 stand. **No feature token and no `wit/`, x-restact extension schema or discovery change** (PostgreSQL does gain a database migration, 0014).
Behaviour is unchanged except that disk is freed and a few rare `503`s are new.

## Context

ADR-0053 stores a binary object value as a content-addressed blob (`blobs/<sha>.wasm`, the `blobs` table)
behind a `$blob` reference in the object's attributes. Nothing ever deleted a blob: an overwrite, a delete
of the object, a trapped `set-bytes` or a refused write left the old bytes on disk for good. Code blobs
(verb components, sources, the runners) share the keyspace and must never go.

Deleting is a race. A new write of the same bytes (dedup makes that ordinary) can meet the reclaim of their
last reference. A binary `PUT` writes its bytes before its row commits, so there is a window in which bytes
exist that no row names. Under process isolation the writer is a worker that may be killed. A live Fs
checkpoint copies `state/` and `blobs/` at different moments (ADR-0125 D2 argued the copy was
reference-closed because blobs were write-once). On PostgreSQL several nodes, some of them an older
version in a rolling upgrade, write the same rows.

## Decisions

### D1. An exact reference count, kept where the row is written

Each blob has a count of rows that name it (`refs`), a `code` mark (a deployment, a deployment's history entry
or a runner names it) and a set of pins. **Code roots** are exactly those three. The mark is not cleared
while the store runs, but the two backends part ways when nothing roots the blob any more. On Fs the boot
pass frees code bytes that are no longer rooted (an undeployed component, or one that fell out of the
history ring), because the marks are rebuilt from the deployments at every start. PostgreSQL keeps them:
the mark is never cleared and `reclaim_unreferenced_blobs` is a no-op there (D5). A blob is reclaimable exactly when `refs = 0`, it is not code, and nothing pins it.
There is no periodic sweep in the normal path.

| Store | Where the count moves | The per-blob lock |
|---|---|---|
| Mem | under the `attrs` mutex, in `blob_meta` | the `blob_meta` mutex |
| Fs | under the index flock, in `blob-refs/<sha>.json` | the index flock |
| PostgreSQL | in the writer's transaction, by triggers, in `blob_refs` | the `blob_refs` row lock |

A write's net change per blob is computed once for the whole write (a batch may repeat a path): gains apply
first, then drops, and a drop that leaves a blob unheld reclaims it in the same critical section. A drop
below zero is clamped, logged as a drift warning, and the blob is kept (the count is known wrong; the next
boot rebuild repairs Fs, and on PostgreSQL the row stays until an operator inspects `blob_refs`; no recount ships).

### D2. Rules C, D and P

- **Rule D (delete).** Bytes are deleted only while holding the blob's lock, and only when
  `refs = 0`, not code, no pins (and, on Fs, no checkpoint hold).
- **Rule C (commit).** A row that gains `$blob = H` commits only while holding H's lock, after seeing H's
  bytes present, and counts the reference in the same critical section or transaction.
- **Rule P (pin before bytes).** `put_data_blob` takes H's lock, records the pin, and only then writes the
  bytes if they are absent. If a reclaimer won the lock first, the writer rewrites the bytes; if the writer
  won, the reclaimer sees the pin.

C and D together make "a committed row's blob is present" an invariant whatever the pins do, and whichever
version of the host wrote the row. P keeps the common case from failing at all: a writer that pinned first
never sees C refuse. A refusal is a typed `NotFound` carrying `BlobGoneFault`; every commit path answers it
`503` (`unavailable`, "the binary value was reclaimed before it committed; retry") and logs a `warn`,
because it means a pin expired or a node that does not pin raced the reclaim. Nothing is stored; a retry
writes the bytes again.

### D3. Pins and scopes; reclaim at the end of an invocation

A pin is `(scope, tree)`. The scope is the process's random id, or, in an isolation worker, the id the
parent sends in the internal `WireRequest.blob_scope` field (not the public protocol). A tree is one
`run_tree`: composed children share their root's tree, a lifecycle hook is a tree of its own so it cannot
release its caller's pins, and the blob funnel uses a one-call tree.

`run_tree` releases its tree on drop (return, error or unwind), but only if the tree pinned something: a JSON-only invocation makes no store call (on PostgreSQL that is a round trip saved). Under process isolation the parent also
releases the worker's whole scope after it reaps the worker, on every exit class (ok, error, timeout kill,
signal, decode failure). The pins live in the shared store, so the parent needs no list of hashes from a
worker that may have been killed; that is why a worker does not report what it wrote. A release fault is
logged and never surfaced to the caller.

Releasing removes the pin and, if the blob is then unheld, deletes it. So an invocation that wrote bytes it
did not commit (a trap, a refusal, a discarded `atomic-invocation` write set, a superseded `set-bytes`)
frees them when it ends. A composed child that committed keeps its blob (ADR-0046).

**The per-scope pin index.** A scope release must not scan every blob. Fs keeps `blob-pins/s<scope>/<sha>`
(empty files) beside the meta: written under the flock before the meta pin, removed after the meta write or reclaim when the scope holds no
pin on that blob, and a scope with no directory costs one failed `read_dir`. Mem keeps a map; PostgreSQL has
the `blob_pins_scope (scope, tree)` index. A tree release on Fs uses a handle-local index and returns
without taking the flock when it has nothing.

**Pin expiry.** A pin outlives its holder only if the process died. Fs drops every pin at boot (no worker
can exist then). On PostgreSQL the leader's prune tick deletes pins older than `RESTACT_PG_RETENTION_SECS`
(default 3600, an existing knob whose configuration row now says so) and reclaims the blobs they kept. A
live invocation older than that loses its pin; if its blob is then reclaimed, its commit is refused by Rule
C and answers `503`.

### D4. Reads re-resolve, then answer 503

A read can lose the race "attributes read, object overwritten, old blob reclaimed, bytes read". On a
missing blob the reader re-reads the attributes: an unchanged `$blob` is a genuine dangling reference
(`500`, as before); a changed one restarts the read on the fresh attributes, read gate included. After
`BLOB_READ_ATTEMPTS` (3) misses it answers `503`. The data-plane `GET` builds the bytes, `$blob-type` and
the ETag from one attributes read. Reads against caller-held attributes (an invocation's staged `set-bytes`
view) do not re-resolve: this invocation's tree pins those blobs, and re-reading the store would serve a
value the invocation has not committed. The tree staged that value itself, so a miss there is bytes lost after the staging, normally an expired pin; a retry rewrites them, so it answers `503`, not the damaged-value `500`. A pin per snapshot read was rejected: a store write per read.

### D5. PostgreSQL: triggers, a lock order, and the mixed-version case

**Why a trigger.** During a rolling upgrade an old node writes `object_attrs` without touching
`blob_refs`. With Rust-side counting its overwrite H1 to H2 would leave `refs(H2)` too low, and a new node
dropping another reference to H2 would delete bytes the old node's row still names. An `AFTER INSERT / UPDATE
/ DELETE ... FOR EACH ROW` trigger on `object_attrs` (migration `0014_blob_refs.sql`) runs Rules C and D in
every writer's transaction, old binaries and operator SQL included. It is three triggers with `WHEN`
clauses, so a write that leaves `$blob` alone (JSON properties, reown, provenance) never calls the
function. A second trigger on `deployments` sets `code` for every hash a record names and refuses a record
that names an absent one, so an old node's deploy is covered too. The refusal is SQLSTATE `RB722`, mapped
to `BlobGoneFault`. Old nodes do not pin, so their only exposure is a rare `503` on a binary `PUT` racing a
reclaim of the same bytes. `TRUNCATE` fires no row trigger, so `wipe_all` lists `blob_refs, blob_pins`.

**The lock order** (restactd#183 builds on this and must follow it):

1. `pg_advisory_xact_lock(PATH_LOCK_CLASS, hashtext(path))`, class `0x0722`, the two-int form, taken in
   hash order for every key of a write;
2. the `object_attrs` rows;
3. the owner counts (`object_counts`, to be `owner_holdings` in #183);
4. the `blob_refs` rows, in sha order. The trigger and the pre-lock take them in one
   `INSERT ... ON CONFLICT DO UPDATE ... ORDER BY sha` statement, because a lock-existing step followed by
   an insert inverts the order against a concurrent insert of a lower sha;
5. the `blob_pins` rows, after their `blob_refs` rows, for every writer of them: the pin write, a release
   and the prune. A release or the prune therefore locks the `blob_refs` rows of the shas it read before it
   deletes their pins, and holds no pin row while it waits for a `blob_refs` lock.

The reason for the first step: a path with no row yet has nothing to lock. Without it a second creator of
the same path could slip in between the full path's read of the old row and its upsert, and hand the
trigger an old blob that this writer had not locked. The first implementation, which pre-locked only the
rows, deadlocked in test R4 about every run. The two-int form cannot collide with the coordinator's one-
bigint object locks (a separate key space); the only other two-int class, `OP_CREATE_LOCK_CLASS`
(`0x6f706331`), differs. Two paths whose `hashtext` collide are merely serialised. The old blob's row is
locked only if it exists, so no zero rows are created.

Only the full write path takes the advisory lock. The single-row fast path (one `UPDATE` of a row whose
owner is unchanged) and `delete_attrs` act on a row that exists, so the row lock they take serves as step 2;
the trigger then follows steps 3 and 4. There is no other writer of `object_attrs` in the host (no restore
or migration path rewrites it).

**`reclaim_unreferenced_blobs` is a no-op on PostgreSQL.** The triggers reclaim as the last reference goes,
and a scan cannot be made safe: a code blob stored by an older node has no mark yet, so it cannot be told
from an orphan. The PostgreSQL recount (`recount_blob_refs`) only ever adds code marks and never deletes, and nothing in production runs it: no route or command reaches it, so today only tests call it. Pin expiry is therefore the
only cleanup for a crashed `put_data_blob`, which is enough: a crash leaves bytes and a pin, and the pin
expires.

### D6. Filesystem: the index flock, shared on the fast path

All of Rules C, D and P serialise on the index flock (`locks/`), which a worker takes through its own
handle. Meta files are read and written only under it and never cached. They are written by rename but not
fsynced: they are derived, and a torn or lost one is repaired by the rebuild at boot.

The "no lock needed" fast path of `put_row` and `put_attrs_batch` (a repeat write that moves no owner count,
no blob and no charge) holds the flock **shared** across its check and its write, not lock-free. With no
lock, a hint read just before a writer moved a reference could make the fast path overwrite a row the locked
writer had just changed: the stale-hint race that failed tests R2 and R3 about every second run on a loaded
machine. A shared hold lets other fast writers run together and excludes only a writer that is mid-move. The
cost is that a plain JSON write now waits behind an exclusive holder; binary writes and deletes of binary
objects serialise on the flock as owner-changing writes already did. Striped per-blob locks are a later
optimisation.

Order inside `put_row`: owner-count increments, the new blob's count, the state file, the index, the old
blob's count and its reclaim, then owner-count decrements. A crash leaves each counter high, never low, and
a failed state write restores both.

`put_data_blob` pins under the flock, then, if the bytes are absent, lets go of it and writes them outside
(an 8 MiB fsync stays out of the global lock; the pin protects them). `put_blob`, the code path, marks `code`
under the flock first.

**Boot.** Opening the store removes `blob-refs/`, `blob-pins/` and any stale hold, then one walk of
`state/` rebuilds the owner counts and the blob counts, and every deployment's current and history hashes
are marked code. After the runners are bootstrapped (they are code blobs, re-put through `put_blob`) and
before the listener binds, every blob with no meta is deleted and the total is logged:
`reclaimed N unreferenced blobs (B bytes)`. If any state file was unreadable the pass deletes nothing and
warns. This also reclaims blobs older hosts leaked, and the orphans in a restored snapshot. Restore needs no
change: `blob-refs/` is derived and outside the snapshot, so the first boot after it rebuilds.

### D7. A live checkpoint holds reclaim

`FsStore::checkpoint` creates `locks/blob-reclaim.hold` under the flock and removes it, on success or
failure, with a drop guard. The file is outside the store artifacts, so a snapshot never carries it. While it
exists every reclaim path (workers included, since they funnel through the same function) keeps the bytes
and writes the meta with `refs = 0` and no pins. When the hold ends, a pass over `blob-refs/` deletes what
became reclaimable, once per checkpoint. Every blob a copied row names therefore stays on disk until the
copy ends, which restores ADR-0125 D2's argument without write-once. Reclaim for an invocation ending
during a checkpoint is delayed, not dropped. Checkpoints are serialised by the D5 admin lock (ADR-0125), so
two holds never overlap; the hold takes no admin lock itself. The Mem dump is diagnostic, has no restore,
and is left unheld on purpose. A stale hold from a crash is removed at boot.

### D8. Observability

Two counters, `restact.store.blob.reclaimed` (blobs) and `restact.store.blob.reclaimed_bytes`, labelled
`restact.store.backend` and `restact.store.blob.path` in {`overwrite`, `release`, `boot`, `checkpoint`,
`pin-expiry`} (ADR-0100 D4 and D5 rows added; both labels are closed sets). Mem and Fs know the size before
the delete; PostgreSQL's release and pin-expiry use `DELETE ... RETURNING` of the length. **The PostgreSQL
trigger path (an overwrite or delete of a row) is not counted**: a trigger cannot hand a size to Rust, and a
shared counter row would be a hot spot. Logs: the drift warning, a `warn` on each Rule C refusal, and the boot
summary.

## Alternatives considered

- **A periodic mark-and-sweep.** Needs a full scan under a lock or a snapshot, still races a pending write,
  and frees nothing until it runs. Kept only as the boot pass on Fs.
- **Counting in Rust (`write_rows`) on PostgreSQL.** Unsafe in a rolling upgrade (D5).
- **A worker reporting what it wrote.** Lost exactly when the worker is killed (D3).
- **A lock-free Fs fast path.** Failed R2 and R3 (D6).
- **Pinning every blob a read snapshot names.** A store write per read (D4).
- **Dropping the pin expiry and keeping pins forever.** A node that dies mid-write would leak its bytes.

## Consequences

- Disk is freed after overwrites, deletes, discarded writes and checkpoints. Quota is **not** credited
  ("no credit on replace", ADR-0057): that belongs to restactd#183, which builds on D5's lock order and D6's
  rules and a possible per-owner tally.
- New `503`s, all rare: a commit for reclaimed bytes (retry), and a read that loses three races.
  `RESTACT_PG_RETENTION_SECS` now also bounds a pin's age.
- A plain JSON write on Fs can wait for an exclusive flock holder.
- New state: `blob-refs/` and `blob-pins/` (Fs, derived, safe to delete while stopped), `locks/blob-reclaim.hold`
  (transient), and the PostgreSQL tables `blob_refs` and `blob_pins`.
- Mixed-version PostgreSQL clusters stay safe (D5). An Fs host cannot be shared across versions.

## Channel reach

HTTP API direct: a binary `PUT` and `GET` can answer the new `503`s, and a verb's `set-bytes` and
`get-bytes` fail with the same status. The `restact mcp` bridge forwards them as tool errors with no code
change. The `/mcp` facet is invoke-only and unaffected.

## Residual risk

- A PostgreSQL pin older than the retention age loses its protection while its invocation still runs; its
  write then fails `503` instead of dangling (accepted).
- A drifted count (clamped at zero) keeps its blob until the next Fs rebuild; PostgreSQL has no
  production repair path yet, so such a blob stays until an operator corrects the row.
- PostgreSQL has no boot orphan pass, so blobs leaked before the migration stay until something writes the
  same hash.
- The PostgreSQL trigger path is invisible in the metrics.
- `release_blob_pins` and the pin expiry in `prune_tick` delete the pins and reclaim in one transaction
  (restactd#1662), so a worker or leader killed between the two, or a reclaim that fails (statement
  timeout, deadlock victim), rolls the pin delete back and leaves the pins for the next release or tick.
  The pin shas are read before the transaction, and an empty read opens none. Residuals: a pin added
  meanwhile for an unseen sha waits for the next release or tick, and a pin with no `blob_refs` row
  (drift) is deleted with no lock and its bytes are never reclaimed. Fs removes the pin-index entry
  after the meta write or the reclaim, so a kill leaves an entry the parent's scope release still visits.
- A worker killed inside `write_atomic` leaves a temp file that no row, pin or reference names. The parent
  removes the ones in `blobs/` and the store root (`objects.json`, `object-counts.json`) by the worker's pid
  after a reap that follows a kill, a signal death or a failed exit. At boot, where no writer runs, the Fs
  store removes every leftover in `blobs/`, in the root (the names `write_atomic` gives) and in `state/`; an
  unremovable one is a warning. After such a reap the parent also clears `state/` and `blob-refs/` of temp files, at
  most once in 10 minutes and only under the exclusive index flock, where no writer has one; a leftover it misses
  waits for the next killed worker or the restart, and a batch's shadow (ADR-0184) always waits for the restart.
  They are not counted as reclaimed blobs.
- Two overlapping holds would share one file; the admin lock prevents it today.

## References

restactd#722, #1000, #183, #227; ADR-0046, ADR-0048, ADR-0050, ADR-0053, ADR-0057, ADR-0072, ADR-0100,
ADR-0125.
