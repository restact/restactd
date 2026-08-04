# ADR-0077 — A resuming range cursor for `Store::query` (cross-backend cost parity)

- Status: proposed (an incoming design ask from a downstream consumer; no implementation)
- Date: 2026-08-04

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
