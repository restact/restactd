---
status: accepted
summary: >-
  Store::query's keyset cursor resumes the range scan on FsStore and MemStore for path-ordered
  queries (page cost O(window), as on PostgreSQL), and FsStore caches the parsed object index under
  an in-memory generation stamp bumped on own writes and on reaping an isolation worker.
  Property-ordered queries on Fs/Mem stay O(collection).
  A page holds sort keys and a few MiB of records, not its rows.
---
# ADR-0077 — A resuming range cursor for `Store::query` (cross-backend cost parity)

Amended by [ADR-0218](0218-object-index-append-only-log.md) (2026-12-22): amendment 2's generation stamp stays, but the index is `objects.log`; a stale view reads only the new lines, and writes catch up the same way instead of reading the file whole.

## Context

`Store::query` ([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)) is the ordered,
prefix-scoped, keyset-paginated primitive behind `GET /v1`, the native `query` capability
(ADR-0052), and — since [ADR-0071](0071-verb-object-query.md) — the verb-tier `object.query`
binding. Its contract promises identical rows and ordering on every backend. It did not promise,
and did not deliver, identical *cost*: PostgreSQL pushes the keyset predicate into SQL and resumes
the scan (page 2 costs what page 1 costs), but `FsStore` and `MemStore` ranged the index from the
prefix, read attributes for every path in the slice, and only then dropped everything at or before
the cursor. Paging N objects in P pages cost P×N attribute reads; a measured 10,000-row collection
cost the same for the last page as for the first (page cost flat with depth, i.e. the cursor did
not resume). `ExecCtx::query_objects_capped` applies the ACL filter above the store and re-issues
`store.query` in batches, so each batch was another whole-prefix scan. Separately, `FsStore`
re-read and re-parsed the whole `objects.json` on every query — an O(store) constant independent
of prefix, window and cursor.

## Decision

**Make the Fs and Mem cursors resume the range scan so `Store::query`'s cost matches its contract
on every backend, with no observable change** (rows, ordering, cursor values and short-page
behavior are byte-identical; no spec, WIT, discovery or js-runner change; `MAX_VERB_QUERY_LIMIT`,
`MAX_QUERY_SCAN` and ADR-0071's chunk-capability rule are untouched).

1. **Path-ordered (`order_by: None`) queries resume from the cursor.** A shared core in `store.rs`
   (`query_path_ordered_resume`, with `query_full_prefix_scan`/`query_over_index` and the
   `cursor_in_scope` guard) serves both `FsStore` and `MemStore`. It ranges the sorted path index
   from `Bound::Excluded(cursor.path)` (reversed for descending) and stops once `limit + 1`
   candidates survive the optional predicate. `MemStore` gained a sorted `index` mirroring its
   attrs keys (`list_objects` stays unordered). A selective predicate can still walk far, bounded
   by `MAX_QUERY_SCAN` and the standing rule "drive pagination off the cursor, never off a short
   page". A cursor that fails the in-scope check falls back to the full-slice scan, correct for any
   cursor value. The first page of a descending query is not specially optimized (it would need
   the prefix's upper bound) and takes the full-slice scan. The page loop reads no records for it (amendment of 2026-12-23). `query_objects_capped`'s ACL loop
   needed no interface change (item 4, the ACL loop): it already threads the store's cursor between batches.

2. **`FsStore` caches the parsed `objects.json` under an in-memory generation stamp** (amendment 2,
   the companion lever; `index_gen`, `index_cache`). Reads serve the cached parse while the stamp matches. The stamp is bumped on
   exactly two classes of event: (a) this process's own mutations (`put_attrs`, `delete_attrs`,
   `wipe_all`, inside the `objects` mutex they already hold, installing the merged index so the
   next read is free); (b) another process's mutations — for an `FsStore` data dir, only an
   isolation worker this process spawned: `ProcessExecutor` calls `Store::note_foreign_write` the
   instant it reaps a worker, before republishing the worker's events and before returning its
   response, via a `Drop` guard created right after `spawn` so every failure path fires it too.
   A parent must see a completed worker write, by construction: process exit is an OS-level fact
   the parent already synchronises on, so the freshness question never asks the filesystem.
   **Writes still read the file fresh** (review OPS-1), so the read-merge-write that keeps parent and worker from
   clobbering each other's index entries is untouched. The PostgreSQL `Store` caches nothing and
   takes the default no-op `note_foreign_write`.

3. **Property-`order_by` on Fs/Mem stays O(collection) per page** (What is NOT asked for) — neither backend holds an index
   over property values, and building one (real cost, real invalidation surface) is out of scope.
   `Store::query`'s doc comment states the divergence plainly; PostgreSQL gets it from SQL.
   Amended 2026-11-24: a page costs one pass over the prefix, holding the keys of about 10,000 rows in
   memory (not the rows, and not the whole prefix), and `query_objects_bounded` does not repeat the pass per ACL batch when filtering leaves
   the page short; `MAX_QUERY_SCAN` and `MAX_QUERY_ANCESTOR_READS` still end a page short with a cursor. The rows it examines are read a second time, by path
   (amendment of 2026-12-23).

## Alternatives considered

- **Just use a release build:** moves the constant ~1.5× and leaves the P×N shape.
- **A verb-side profitability bound** (decline the batch-read fast path beyond ~two pages): restores
  parity but concedes the win; it is what a resuming cursor lets a verb delete.
- **More fuel or a bigger guest heap:** wrong lever; the cost is host-side store I/O.
- **Denormalize the collection into one object:** trades read cost for write contention and defeats
  per-object ACLs.
- **A file-metadata (mtime + length) fingerprint for the index cache:** rejected as not provably
  fresh — mtime resolution is coarse on some filesystems and a delete-then-add pair can net to the
  same length, so the cache could silently serve a stale index (the fail-open shape the host
  treats as unacceptable for `$policy`). The generation stamp replaced it.
- **A per-property ordered index on Fs/Mem:** deferred as above.

## Consequences

- Paginated collection views are scale-independent on every backend: page cost tracks window size.
- **Cost divergence that remains, on purpose:** property-ordered queries on Fs/Mem are
  O(collection) per page, PostgreSQL's are not.
  One page is one pass over the prefix (2026-11-24), not one per ACL batch, plus one read per examined row. Correction
  (2026-11-24): PostgreSQL has no index over property values either (the order key is dynamic, the
  path index only narrows the rows the sort runs over), so its property-ordered call scans and
  sorts the matching prefix in SQL, and a sparse page takes one such call per batch (64 rows, or twice the page size when larger).
- A read is served the index as of the last bump, so a write completing in parallel with an
  in-flight read may not appear in it — ordinary concurrent-write linearization, never a lost
  *completed* write. Inside a worker the same rule gives an invocation a consistent snapshot of
  the index rather than a per-call re-sample.
- Two hosts over one `FsStore` data dir is not a supported configuration (deployments and
  registrations are in-memory maps loaded at `open()`); multi-writer deployments use PostgreSQL
  (ADR-0050).
- Tests are the source of truth: `store.rs` tests pin cross-backend result identity
  (`query_identical_across_mem_and_fs_backends`), attribute-read call counts for resumed pages
  and the one-parse-per-many-reads cache behavior, and cache freshness against own writes and a
  reaped worker's writes; `process_exec.rs` pins that reaping a worker retires the parent's cache;
  `scripts/query-test.sh` and `scripts/native-test.sh` cover it over HTTP on both executor
  backends.

## Amendment (2026-12-23, restactd#2360): a page holds keys, then a few records

Accepted by Christopher Byrd, 2026-12-23.

The page loop above the stores no longer asks for whole rows. It asks for the keys of the next rows, then loads
records by path until a byte limit ([ADR-0071](0071-verb-object-query.md), amendment of the same date). Rows,
order and cursors are the same on every store.

- **Path order, Fs and Mem.** Keys come from the sorted path index and no record is read to find them. This
  holds for the first page of a descending query as well. A page costs one record read per loaded row.
- **Property order, Fs and Mem.** Decision 3 stands: no index over property values, and one pass over the prefix
  per page, however many loads the page takes. The pass reads one record at a time and keeps the keys of about
  10,000 rows, not the rows. The rows the page examines are then read a second time, by path.
- **Long values.** Rows whose order values are equal in their first 1,024 bytes are read again during the pass,
  to compare the values in full. Order by a short property where cost matters.
- **PostgreSQL.** The ordered statement returns keys. Records are read by primary key in short statements,
  starting at 64 rows and growing while every row is used. After a load that reached its limit the next load
  asks for about twice what was used. Every statement is read to its end.

**Alternatives considered.** One pass per load would need no second read of a row but costs the whole prefix
each time, the shape this ADR removed. Ending a PostgreSQL result early leaves the rest of it to be read by the
connection's next user.

**Consequences.** A property-ordered page on Fs and Mem costs the prefix plus the rows it examines. A PostgreSQL
page costs more round trips and holds less. `Store::query` keeps its contract for its other
callers.

## References

- [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md) — the query primitive and its
  keyset cursor.
- [ADR-0071](0071-verb-object-query.md) — the verb-tier `object.query` binding and chunk clamp.
