# ADR-0077 — A resuming range cursor for `Store::query` (cross-backend cost parity)

- Status: accepted
- Date: 2026-08-04
- Amended: 2026-08-08 — accepted by the repo owner. Scope: the path-ordered (`order_by: None`)
  resume plus the `query_objects_capped` ACL-loop fallout land in this change; the companion cache
  (stop re-parsing `objects.json` per call) was investigated and **declined** — a metadata-based
  staleness check cannot be proven safe against the isolation-worker freshness requirement across
  every filesystem this host may run on. The property-`order_by` case on Fs/Mem stays
  O(collection), now documented plainly on `Store::query` (this ADR's own "partial fix … worth
  shipping alone" clause + its decline-documentation clause for the hard case). See the amendment
  at the end of this file.
- Amended: 2026-08-11 — the companion cache **ships**, on a second attempt that replaces the
  declined file-metadata fingerprint with an in-memory **generation stamp**. The 2026-08-08 decline
  stands on its own terms (mtime + length cannot prove a change); this amendment does not overturn
  it, it removes the filesystem from the freshness question entirely. See the second amendment at
  the end of this file.

## Context

`Store::query` ([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)) is the ordered,
prefix-scoped, keyset-paginated primitive behind `GET /v1`, the native `query` capability
(ADR-0052), and — since [ADR-0071](0071-verb-object-query.md) — the verb-tier `object.query`
binding. Its contract promises that "every backend returns identical rows/ordering". It does.

**The backends do not have identical *cost*, and only one of them actually resumes a scan.**

- **PostgreSQL** (`host/src/pg/store.rs::query`) pushes the keyset predicate into SQL —
  `… AND (order_expr, object_path) > ($cv, $cp) ORDER BY … LIMIT $n` — and fetches `limit + 1`
  rows. Page 2 costs the same as page 1 and neither costs O(collection). This is a genuinely
  resumed scan.
- **`FsStore`** (`host/src/store.rs`, the `objects.json` override) ranges its sorted index from
  `q.prefix` — **not from the cursor** — reads `get_attrs` for **every** path in the prefix's
  contiguous slice, and only then hands the whole candidate set to `finish_query`, which sorts,
  *drops everything at or before the cursor*, and truncates to `limit`.
- **The default (`MemStore`)** is the same shape over `list_objects()`, without even the prefix
  range.

So on the two non-SQL backends the cursor selects a starting point inside an
already-materialized, already-sorted set. Paging a collection of N objects in P pages costs
**P×N** attribute reads, not N. Nothing in the documented contract says page 2 is cheaper than
page 1 — and on Fs/Mem it isn't.

It is slightly worse than P×N in practice. `ExecCtx::query_objects_capped`
(`host/src/wasm_exec/data.rs`) applies the ACL filter *above* the store, so it loops, re-issuing
`store.query` in batches of `max(2·(limit+1), 64)` until the page fills. Each of those batch calls
is a fresh full-prefix scan on Fs/Mem. One 200-row ACL-filtered page can therefore be several
whole-collection scans.

### Why this is being raised now, and how it should NOT be framed

This ask was deferred once already, deliberately, on this repo's own "measure first" discipline —
the consumer's record (tabularasa `docs/plans/m12-upstream-proposals.md`, Proposal 1a, 2026-07-27)
declined to send it without a release-build measurement. That measurement now exists
(2026-08-04), and **it removes the budget argument**:

> On a release host the consumer's stated budget — verb median < 500 ms at 10,000 rows with
> pagination active — is **MET at 456.3 ms**, without any upstream change.

The earlier headline number (a 1.48× budget miss) was a DEBUG-build artifact and **should not be
quoted for this ask again**. The ask is made on a different basis: **scale-independence, not
budget necessity.**

### The measurement (release build, single machine, 2026-08-04)

Apple M4 Pro (14 cores, 48 GiB, macOS 26.5.2), rustc 1.97.0, `--release` host, median of 5
successive GETs per point, 10,000-row collection, 200-row emitted window. Full method, load
honesty, and raw transcripts: tabularasa `docs/notes/m14-release-ab.md` (the entire matrix was run
twice from fresh boots, agreeing ≤1% at every median). Single-machine numbers; no cross-machine
claim is made.

| point | DEBUG ms | RELEASE ms | ratio |
|---|---|---|---|
| window 200 @ offset 0 | 702.6 | **456.3** | 1.54× |
| window 200 @ offset 9,800 | 698.4 | **455.6** | 1.53× |
| window 1,000 @ offset 0 | 1,035.8 | 663.9 | 1.56× |

Three things follow, and they are the whole argument:

1. **Page depth is flat.** Window 200 at offset 0 and at offset 9,800 differ by **0.2%**
   (456.3 vs 455.6 ms). That is the direct, positive observable of "the cursor does not resume":
   the last page costs exactly what the first page costs, because both read all 10,000 rows.
2. **Release changes the constant, not the shape.** Splitting the release window-200/window-1000
   pair gives ≈0.26 ms per *emitted* row over a read-plus-fixed floor of ≈404 ms for 10,000 rows
   read (≈0.040 ms/row; the DEBUG split is ≈0.062 ms/row — both ~1.5× apart, so the read:emit cost
   *structure* is build-profile-independent). **~89% of the wall clock on that request is the
   re-scan.**
3. **The budget is met by 9% of headroom at exactly the scale that was measured.** Extrapolating
   the same read floor, the 500 ms budget is re-crossed at roughly **~11,000 rows**. A release
   build buys one budget point at one scale. It does not buy scale-independence; only a resumed
   scan does.

A second, independent fixed cost sits underneath the same measurement and cannot be separated
from it by the consumer's black-box numbers: `FsStore::query` calls `read_object_index`, which
re-reads and re-parses the whole `objects.json` from disk on **every** query call — an O(store)
charge independent of prefix, window, and cursor. The consumer measured a related effect directly:
the same verb against a store holding only the 10k fixture ran 1,489.9 ms where a store also
holding the 100/1k/5k fixtures ran 4,780.2 ms — ~3.2× on store contents alone, at identical result
size.

## The ask

**Make the Fs and Mem cursors resume the range scan, so that `Store::query`'s cost matches its
contract on every backend — as the PostgreSQL backend's already does.**

Stated as the parity claim it really is: ADR-0053 guarantees identical rows and ordering across
backends and is silent on cost; today one backend is O(window) and two are O(collection) per page.
Either the guarantee should extend to cost, or the divergence should be documented so a consumer
can plan around it. This ADR asks for the former and would accept the latter.

### What "resume" concretely means, per case

The cases are not equally easy, and pretending otherwise would waste the implementer's time.

- **Path-ordered (`order_by: None`) — cheap and complete.** `FsStore`'s index is a sorted
  `BTreeSet<String>`. Ranging from `Bound::Excluded(cursor.path)` instead of
  `Bound::Included(q.prefix)`, and stopping after `limit + 1` surviving candidates, makes the
  query O(window) — including the `get_attrs` per candidate, which is where the time actually
  goes. This is the majority-of-traffic case and is a small, local change. `MemStore` needs an
  ordered index to get the same property (it has none today; `list_objects` is documented as
  unordered).
- **Path-ordered with a predicate — cheap, with an honest caveat.** Same resume, but a highly
  selective predicate can still walk far past the window before `limit + 1` rows survive. Bounded
  by the existing `MAX_QUERY_SCAN` (10,000) short-page-plus-cursor path, which already exists and
  already documents "drive pagination off the cursor, never off a short page".
- **`order_by` over a property — the hard case.** Fs/Mem hold no index over property values, so an
  ordered page genuinely requires visiting every candidate unless one is built. PostgreSQL gets
  this free from SQL. Three honest options: build a per-property ordered index (real cost, real
  invalidation surface), leave property-ordered queries as documented O(collection) on the
  non-SQL backends, or reject the ask for this case explicitly. **A partial fix that only covers
  the path-ordered case would still remove the majority of the measured cost** and is, in this
  consumer's opinion, worth shipping alone.
- **The ACL loop above the store.** `query_objects_capped`'s re-issued batches must resume from
  the *store* cursor (they already pass one) rather than re-scanning; that falls out of the store
  fix and needs no interface change.

### The companion lever (arguably larger, certainly cheaper)

Independently of the cursor: **stop re-parsing `objects.json` per query call.** A cached index
invalidated on write (the cache field already exists; `list_objects`/`query` deliberately bypass it
for the isolation-worker freshness reason recorded in `store.rs`) would remove an O(store) constant
from every call on every code path, not just paginated ones. The freshness requirement is real —
whatever replaces the re-parse must keep a parent's view of a worker's writes correct — so this is
named as a companion ask, not a shortcut around the first one.

### What is NOT asked for

- No protocol/spec change. The draft's keyset-pagination contract is already correct and already
  backend-neutral; this is reference-host cost, not observable semantics. Rows, ordering, cursor
  values, and short-page behavior must be **byte-identical** before and after.
- No new discovery feature token, no WIT change, no js-runner change, no new capability method.
- No change to `MAX_VERB_QUERY_LIMIT`, `MAX_QUERY_SCAN`, or the chunk-capability rule of ADR-0071.
  This ask is orthogonal to them and must not be used to argue for raising any of them.

## Alternatives the consumer already tried or rejected

- **Just use a release build.** Done, measured, and it *is* the reason the budget argument is
  withdrawn. It moves the constant ~1.5× and leaves the P×N shape untouched (finding 1 above).
- **Push the window into the verb instead** (the consumer's shipped workaround): a measured
  *profitability bound* that declines the batch-read fast path when `scanPages × N` exceeds the
  per-row path's cost by more than 25%. It restores parity but concedes the win — beyond roughly
  two pages, the collection gets no benefit from `object.query` at all. Honest, shipped, and
  exactly the thing a resuming cursor would let be deleted.
- **Ask for more fuel / a bigger guest heap.** Wrong lever family: the cost measured here is
  host-side store I/O, not guest compute. (The consumer separately measured a guest-fuel ceiling
  that is provably immovable by host build profile; different problem, not this one.)
- **Denormalize the collection into one object.** Trades the read cost for a write-contention and
  size cost, and defeats per-object ACLs — the property the ACL-filtered query exists to provide.

## Consequences if accepted

- Paginated collection views become **scale-independent** rather than budget-lucky: page cost
  tracks window size, on every backend, as the primitive's documentation already implies.
- The consumer can lift its profitability bound and delete a measured heuristic from an untrusted
  verb — less app-plane cleverness compensating for a host-plane cost curve.
- Test surface: `store.rs`'s existing `query_identical_across_mem_and_fs_backends` already pins
  cross-backend *result* identity and must stay green unchanged; the new tests are cost/behavior
  tests (a resumed page must not read attrs for rows before the cursor) plus the `scripts/query-test.sh`
  black-box suite on both executor backends.

## Consequences if declined

Also fine, and worth stating so the record is honest. The consumer's shipped workaround holds at
current product scales; the visible effect of declining is that the O(collection) page cost stays,
and the divergence should then be **documented** on `Store::query` — "the PostgreSQL backend
resumes; the Fs and Mem backends re-scan, so page cost is O(collection) there" — so the next
consumer measures it instead of discovering it.

## References

- [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md) — the query primitive and its
  keyset cursor.
- [ADR-0071](0071-verb-object-query.md) — the verb-tier `object.query` binding and the
  chunk-capability clamp.
- Consumer records (tabularasa): `docs/plans/m12-upstream-proposals.md` §"Proposal 1a" (the
  original finding + the shipped profitability bound), `docs/notes/m14-release-ab.md` (the
  release/debug A/B measured here, with raw transcripts), `docs/notes/m12-performance.md` (the
  per-surface baselines).

## Amendment (2026-08-08) — accepted; the path-ordered resume shipped, the cache declined

**What shipped.** `host/src/store.rs` gained a shared core
(`query_path_ordered_resume`/`query_full_prefix_scan`/`query_over_index`, plus the
`cursor_in_scope` guard) used by BOTH `FsStore` (overriding `objects.json`'s prefix scan) and
`MemStore` (which gained a new sorted `index: Mutex<BTreeSet<String>>` mirroring its `attrs` keys —
`list_objects` stays unordered as before; only `query` consults the new index). A path-ordered
(`order_by: None`) query now ranges its backend's sorted path index directly from the cursor
(`Bound::Excluded(cursor.path)` ascending; the same bound as the upper end, reversed, descending)
instead of re-visiting the whole prefix slice, and stops once `limit + 1` candidates have survived
the optional predicate — matching PostgreSQL's already-O(window) per-page cost for the majority
path-ordered case. A cursor that fails the in-scope check (reused across an unrelated prefix, or
otherwise inconsistent) falls back to the full-slice scan, which stays correct for ANY cursor value
(`finish_query`'s post-hoc filter is what actually enforces it) — never a panic, never wrong rows.
Descending WITHOUT a cursor (the very first page) is deliberately NOT specially optimized — finding
"the last N" needs the prefix's upper bound, which this fast path doesn't compute; that case (and
the still-undeclared property-ordered case) routes to the unchanged full-slice scan.
`ExecCtx::query_objects_capped`'s ACL-filtering loop needed NO interface change, exactly as the ADR
predicted — it already threads the store's returned cursor between its batched `store.query` calls,
so once the store resumes, the loop does too.

**Cost evidence (debug build, this change vs. `git stash`'d HEAD, same test bodies):** a 300-row
`FsStore` collection, 20-row pages, path-ordered: page 1 read attrs 21 times (as expected — the
page plus one lookahead row); page 2 (resumed) read attrs 21 times **after** this change vs. **300**
(the whole collection, re-scanned) before it — reproduced identically for `MemStore`. One level up,
`query_objects_capped` over a 500-row collection, 10-row pages: page 2 read attrs ≤ 80 times (one
ACL-loop batch, `max(2·(limit+1), 64)`) after this change vs. **500** (a full re-scan) before it.
Both directions verified by temporarily forcing the dispatch back to the old full-scan path and
confirming the new cost tests fail exactly as designed (a mutation check, not just a green run).
The existing `query_identical_across_mem_and_fs_backends` test was NOT edited and stays green
unchanged; `scripts/query-test.sh` (59 assertions, in-process AND `RESTACT_ISOLATION=process`)
passed unchanged.

**The companion cache was investigated and declined.** The only way to skip re-reading
`objects.json` without breaking the isolation-worker freshness guarantee (review OPS-1: a parent
must see a worker's writes to the SAME file) is some "has it changed?" check cheaper than reading
it — and the only such signal available without a stronger cross-process primitive this store
doesn't otherwise need is OS file metadata (mtime + length). That is not provably safe: filesystem
mtime resolution is not uniformly fine-grained (coarse on some network mounts and older/FAT-family
filesystems), and this file's length does not provably differ across every distinct write (a
delete-then-add pair can net to the same byte count) — so a metadata fingerprint could, in a narrow
but real window, match across two genuinely different states of the file, and the cache would
silently serve a stale index. That is the same "fails OPEN, not closed" shape this file already
treats as unacceptable for `$policy` corruption. Per this ADR's own escape hatch, the cursor half
ships alone; `read_object_index` keeps re-reading fresh on every `list_objects`/`query` call,
unchanged. The reasoning is recorded in full next to the `objects`/`read_calls` fields in
`host/src/store.rs`, not just here.

**`Store::query`'s doc comment** now states the divergence plainly: PostgreSQL and a path-ordered
Fs/Mem query are O(window) per page (including resumed pages); a property-ordered (`order_by:
Some(_)`) query on Fs/Mem remains O(collection) per page, since neither backend holds an index over
property values — the hard case this ADR explicitly declined to build for this pin.

**Tests added:** `store::tests::{fsstore,memstore}_query_resume_does_not_reread_attrs_before_the_cursor`,
`store::tests::fsstore_query_descending_resume_does_not_reread_attrs_past_the_cursor`,
`store::tests::fsstore_query_out_of_scope_cursor_falls_back_safely`, and
`wasm_exec::data::tests::query_objects_capped_resume_does_not_reread_attrs_before_the_cursor` — all
by `get_attrs` CALL COUNT (exact and portable), not wall-clock timing.

## Amendment (2026-08-11) — the companion cache ships: a generation stamp, not a file fingerprint

**Why re-attempt.** The 2026-08-08 amendment shipped the cursor half and declined the companion
cache. It was right about the mechanism it examined and wrong about nothing — but it named its own
escape hatch: *"a provably safe alternative (e.g. an explicit generation counter surfaced through a
cross-process-visible primitive this store doesn't otherwise need) is a bigger design than a
companion lever and was judged out of scope for this pin."* This amendment ships that alternative,
and it turns out **no new cross-process primitive is needed** — the host already owns the only
signal required.

### The mechanism

`FsStore` gains an in-memory generation stamp (`index_gen`) and a stamped cache of the parsed
`objects.json` (`index_cache`). `list_objects`/`query` serve the cached parse while the stamp still
matches; otherwise they parse and re-install. The stamp is bumped on **every** event that can change
the index out from under the cache, and there are exactly two classes of them:

1. **This process's own mutations** — `put_attrs`, `delete_attrs`, `wipe_all`. All three already
   hold the `objects` mutex across their read-merge-write, so the bump — and the install of the
   merged index they already hold in hand, which makes the *next* read free too — sits inside that
   same critical section.
2. **Another process's mutations.** For an `FsStore` data dir that means exactly one thing: an
   isolation worker this process itself spawned (ADR-0019). `ProcessExecutor` calls the new
   `Store::note_foreign_write` the instant it reaps a worker — **before** it republishes the
   worker's events and **before** it returns the worker's response, so nothing a client can observe
   about a completed worker write ever precedes the invalidation. It is wired as a `Drop` guard
   created immediately after `spawn`, fired explicitly on the happy path, so the four early-return
   I/O failures, the timeout kill and a panic all fire it too.

**This is why it answers the decline directly.** The declined design asked the *filesystem* whether
a file had changed and could not get a trustworthy answer (coarse mtime; a delete-then-add pair
netting to an identical length). This design never asks. Process exit is an OS-level fact the parent
already synchronises on to build its response. A reader can therefore not be stale about a
**completed** foreign write, by construction rather than by fingerprint.

Reads take the cache; **writes still read the file fresh**. The read-merge-write that keeps a parent
and a worker from clobbering each other's index entries (review OPS-1) is untouched.

### Why "two hosts over one data dir" is not a third class

It is not a coherent configuration to begin with, cache or no cache: `deployments()` and
`registrations()` serve purely in-memory maps loaded at `open()` and never re-read, so a second host
over the same `FsStore` root already cannot see the first's verb deployments. `write_atomic`'s
unique temp names defend against that interleave because the defence is free, not because the
configuration is supported. Multi-writer deployments are the PostgreSQL backend (ADR-0050), whose
`Store` impl caches nothing and takes the default no-op `note_foreign_write`.

### The bound, stated plainly

A read is served the index as of the last bump, so a write completing **in parallel with an
in-flight read** may not appear in it. That is ordinary concurrent-write linearization — the write
has not returned to its own caller — and is never a lost *completed* write, which is the property
review OPS-1 actually requires. Inside a worker (one process, one invocation, then exit) the same
rule means an invocation reads a consistent snapshot of the index rather than re-sampling it per
call. That is a deliberate narrowing of a previously incidental behaviour, and it is recorded here
rather than discovered later.

### Cost evidence (measured, not asserted)

Apple M4 Pro (14 cores, 48 GiB, macOS 26.5.2), this repo at this branch, `--release` unless stated.

**The removed constant, isolated** — 50 index reads, `objects.json` written directly at each size:

| objects | `objects.json` | uncached read | cached read |
|---|---|---|---|
| 1,000 | 14 KB | 0.318 ms/call | ~0 |
| 5,000 | 70 KB | 0.653 ms/call | ~0 |
| 20,000 | 280 KB | 2.575 ms/call | ~0 |
| 50,000 | 700 KB | 6.791 ms/call | ~0 |

Linear in store size, exactly the O(store) shape this ADR named — and **unbounded**: it is the one
cost that grows with data the request never touches.

**End to end, release A/B over HTTP** — one seeded 5,000-object store, copied per run, walked by
`GET /v1?pageSize=10` (501 pages = 501 parent-side index reads), median of 5 trials, two rounds:

| build | round 1 | round 2 |
|---|---|---|
| baseline (per-call re-parse) | 2,063.4 ms | 2,050.5 ms |
| with the cache | 1,717.4 ms | 1,631.4 ms |

≈350–420 ms off a ~2 s walk (**17–20%**), i.e. ≈0.70–0.84 ms per index read — agreeing with the
isolated 0.653 ms/call at the same size. A request that makes few index reads sees proportionally
little: the same 5,000-object store walked at the default page size (6 pages) moves 330 → 326 ms,
inside the noise. **The lever is per-index-read and additive; it is not a multiplier on anything.**

### A number this amendment declines to inherit

The re-attempt was scheduled on a consumer report of a ~1.9× loss at 5,000 rows attributed to the
per-call re-parse. Measured here, the re-parse at 5,000 objects is **0.65 ms/call release** and
**4.36 ms/call debug** — a 6.7× build-profile gap on this specific cost. A ~1.9× end-to-end gap
therefore cannot be attributed to the re-parse from a release build at that scale, and a consumer
holding such a number should re-measure on a release host before quoting it — the same trap this
ADR's own Context section flagged for the earlier 1.48× figure. The cache ships on the argument this
ADR has made throughout — **removing an unbounded O(store) constant, i.e. scale-independence** — not
on that number.

### Test surface

- `store::tests::fsstore_repeated_reads_parse_the_object_index_once` — the win, by exact parse
  count (10 reads → 1 parse), on a cold second handle so a writer's install cannot make it vacuous.
- `store::tests::fsstore_index_cache_yields_to_this_processs_own_writes` —
  `put_attrs`/`delete_attrs`/`wipe_all` freshness.
- `store::tests::fsstore_index_cache_yields_to_a_reaped_workers_write` / `…_delete` — **the exact
  scenario the first attempt was declined on**, with a mutation check in the middle asserting the
  cache really is engaged, so the freshness assertion cannot pass vacuously.
- `store::tests::fsstore_index_cache_returns_the_same_rows_as_a_cold_store` — rows, ordering and
  cursor identical to a cold store's (§"What is NOT asked for").
- `process_exec::tests::reaping_a_worker_retires_the_parents_cached_object_index` — through the
  **real** spawned `restact-host` subprocess, that `run_in_worker` reaches `note_foreign_write`.
- `scripts/native-test.sh` process-isolation matrix — end to end over HTTP: the parent's `GET /v1`
  is listed *before* a worker creates `ctr/1` (warming its cache) and must list it *after*.

Every one of these was mutation-checked: disabling the reap hook fails the `process_exec` test and
the `native-test.sh` leg (the parent's `GET /v1` never lists the worker-created object — the exact
staleness bug, reproduced on demand); removing the own-write bump fails the own-writes test; making
the cache never serve fails both the win test and the engaged-cache mutation check.
