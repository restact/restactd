# ADR-0053 — Data-plane enablers for the customizable-platform substrate: ordered query primitive, representation negotiation, and binary object values

- Status: accepted
- Date: 2026-06-20

## Context

[ADR-0052](0052-native-verbs-and-embedding-api.md) added the *compute* half of the safe-extensibility
substrate (native verbs + the embedding API), so a host platform can expose its own functionality as
composable, run-as-caller verbs. Building a real platform on it (the motivating example: a
customizable ActivityPub/Mastodon server whose users shape their own feed/search/views) also needs
three *data-plane* capabilities the host lacked:

1. **An ordered, prefix-scoped query.** `GET /v1` was a full scan of every object + a per-object ACL
   read + a single `key=value` equality filter — `O(all objects)` per request, with no ordering. A
   timeline / collection (the headline native verb `feed:candidates`) is meaningless without
   `order_by` over a bounded prefix.
2. **`Accept`-based representation negotiation.** ActivityPub serves `application/activity+json`; a
   native accessor must read the request `Accept` and choose its `Content-Type`. The host had no
   negotiation — `produces` was a single deploy-time value and the bare-object `GET` was always
   `application/json`.
3. **Binary object values.** Avatars / media are table-stakes for a social platform. The attribute
   model is UTF-8-strings-only (`BTreeMap<String,String>`), so binary had no home.

These three are independent of native verbs (they touch the store, the data plane, and the invoke
path) but were delivered as one effort with ADR-0052, so they are recorded together here.

## Decision

### 1. The Store ordered query primitive (+ the per-key lock fix it rides on)

Add a `Store::query(Query) -> (Vec<QueryRow>, Option<Cursor>)` primitive (`store.rs`): a `prefix`
scope, an optional `order_by` property (lexicographic — callers store ISO-8601 / zero-padded values),
an optional `key=value` predicate, a keyset `cursor`, and a `limit`. A **default impl** (full scan,
used by `MemStore` + `FsStore` — the prefix filter already gates the expensive `get_attrs`) plus an
**indexed SQL override on PostgreSQL** (`pg/store.rs`: the prefix / predicate / order / keyset cursor
push down to the DB). A shared `finish_query` / `page_from_sorted` guarantees byte-identical ordering
+ pagination across all three backends.

Above the store, `Executor::query_objects(prefix, order_by, descending, predicate, limit, cursor,
principal)` applies the **same per-property read-ACL gate** `object_get` uses (factored as
`read_object_from_attrs` so candidate rows are filtered with no second read), with an **over-fetch
loop** so an ACL drop after the store's `LIMIT` never silently truncates a page (the `GET /v1`
no-silent-token guarantee is preserved). `GET /v1` is **rebased** on `query_objects` (behavior-
preserving — the legacy bare-path `pageToken` still works; on PostgreSQL the listing is now a real
indexed query). The primitive also backs the native `query` capability ([ADR-0052](0052-native-verbs-and-embedding-api.md)).

The unbounded per-key lock map (`InProcessCoordinator.locks`) is replaced with a **fixed striped lock
array** (4096 stripes); `with_locks` / `persist_atomic` acquire by sorted, deduped **stripe index** so
two keys colliding on a stripe cannot self-deadlock. PostgreSQL (advisory locks) is unaffected.

### 2. `Accept`-based representation negotiation

A per-request `RequestContext` (`request.rs`) carries the `Accept` + method and a one-shot channel
for a per-invocation response `Content-Type`. It is exposed to the ROOT invocation frame via a
thread-local (the invoke tree runs synchronously on one blocking-pool thread; composed sub-frames do
not negotiate). A native verb reads `accept()` / `method()` and may `set_content_type(..)`, overriding
the deploy-time `produces` (`invoke_op` / `invoke_action` read it back via `produced_response`). So a
native `users/{id}:get` returns `application/activity+json` for an AP client and HTML otherwise.

### 3. Binary / blob object values

A bare-object `PUT` with a **non-JSON Content-Type** stores the body as the object's binary
representation: the bytes go to the existing **content-addressed blob store** (`put_blob`/`get_blob`,
dedup'd), and the object's attrs hold a small reserved reference (`$blob` / `$blob-type` /
`$blob-size`) — so the per-object attribute cap + whole-map rewrite apply only to the tiny reference,
not the media. A `GET` on such an object serves the bytes with the stored `Content-Type`, a content-
hash `ETag`, and `nosniff`. Gated by the object-level write/read policy (`$policy`, first-writer-owns)
under the object's write lock; size-capped by `RESTACT_MAX_BLOB_BYTES` (default 8 MiB → `413`).
A native verb reads a stored blob via `NativeCtx::get_bytes`, and an **uploaded** wasm verb via the
additive `object` methods **`get-bytes`/`get-bytes-at`** (`option<tuple<string, list<u8>>>` =
`(content-type, bytes)`, the same object-level read gate as `get`/`get-at`; an `restact-sdk` wrapper
exposes them) — the read-time-transform pattern: a verb's output is already binary, so an `avatar:get`
accessor needs only the read, no `set-bytes`. The data-plane PUT/GET is advertised as the
`binary-values` feature; the uploaded-verb capability as the `object-binary` feature (a separate token
because a component importing `get-bytes` cannot link on an older host).

## Rationale

The query primitive is the minimal *genuinely ordered/indexed* surface (not fan-out-on-write), reuses
the audited ACL path verbatim (one security implementation), and is identical across backends by
construction. Negotiation rides a thread-local rather than threading a new parameter through
`run_tree`/`invoke_core`/`HostState`, keeping the hot path's signatures untouched. Binary reuses the
content-addressed blob store and the `$`-reserved-field convention, so it adds first-class media
without a new storage subsystem and without touching the frozen WIT.

## Consequences

- `store.rs` (`Query`/`QueryRow`/`Cursor`/`QueryObject` + `query`/`finish_query`/`page_from_sorted`),
  `pg/store.rs` (SQL override), `coordinator.rs` (striped locks), `wasm_exec/data.rs`
  (`query_objects`, `read_object_from_attrs`, `object_put_blob`/`object_get_blob`), `object_list.rs`
  (rebase), `request.rs` (new), `invoke.rs` + `data_plane.rs` + `main.rs` (negotiation + binary
  threading), `executors.rs`/`process_exec.rs` (new trait methods; the data plane runs in the parent
  so isolation delegates to the in-process executor).
- **Both backends + isolation**: green on `MemStore`/`FsStore`/`PgStore` and `RESTACT_ISOLATION=process`.
- New env: `RESTACT_MAX_BLOB_BYTES` (blob cap). New discovery feature: `binary-values`.
- x-restact schema: `binary-values` added to the `featureToken` enum.

## Verification

`scripts/binary-test.sh` (binary PUT/GET round-trip byte-identical, `Content-Type`, ETag, the
size-cap `413`, JSON PUT unaffected — both backends); `scripts/native-test.sh` (the native `query`
capability + `Accept` negotiation in-process); unit tests for `Store::query` (ordered/prefix/predicate/
cursor identical across `MemStore`/`FsStore`), the striped-lock deadlock-safety, `query_objects` ACL
scoping, and `object_put_blob`/`object_get_blob`/`get_bytes`. The existing suites (`spike-smoke.sh`,
`conformance-test.sh`) stay green — the `GET /v1` rebase is behavior-preserving.

## Deferred

- **Query**: `order_by` / richer AIP-160 filter (AND/OR, comparisons) on the `GET /v1` HTTP surface
  (the primitive supports `order_by`; native verbs use it directly); a FsStore secondary sort index;
  the JSON:API representation document shape.
- **Per-key write perf**: a property write still rewrites the whole attribute map (`put_attrs_delta` /
  FsStore value-sharding) — the striped lock map is the perf fix that landed.
- **Negotiation**: the request context does not cross to an isolation worker (Accept-negotiation by a
  native verb is in-process); a read-only request-context **WIT** capability for *uploaded* accessors.
- **Binary**: `set-bytes` (a verb persisting modified binary); binary in the JS/Python tiers; streaming
  large media (WASI 0.3); blob garbage-collection of orphaned media. *(Shipped: a WIT
  **`get-bytes`/`get-bytes-at`** for *uploaded* wasm verbs — additive on the frozen `object` interface,
  feature `object-binary`, with an `restact-sdk` wrapper; exercised by `obj-probe` in
  `scripts/binary-test.sh` on both backends. Native verbs already had `NativeCtx::get_bytes`.)* Tracked
  in [`DEFERRED.md`](../../DEFERRED.md).
