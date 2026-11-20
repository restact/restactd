---
status: accepted
summary: >-
  The Store gains an ordered, prefix-scoped query primitive (backing GET /v1, the native query and the uploaded-verb query); a per-request Accept/Content-Type negotiation context for native verbs; binary object values stored as content-addressed blobs behind a $blob reference; and a fixed 4096-stripe per-key lock array. Features binary-values and object-binary.
---
# ADR-0053 — Data-plane enablers: ordered query primitive, representation negotiation, binary object values, striped per-key locks

Amended by [ADR-0151](0151-blob-reference-counting-and-reclamation.md): binary values are now reference counted and deleted when nothing references them, so the blob store is no longer write-once.
Amended by [ADR-0157](0157-binary-writes-fire-hooks-and-events.md): a binary write fires onCreate or onChange and publishes the lifecycle event.
Amended by [ADR-0160](0160-verb-tier-binary-write.md): a compiled verb writes a binary value with set-bytes and set-bytes-at (feature object-binary-write), the verb-tier write this ADR left out of scope.
Amended 2026-11-19 (restactd#1690): `RESTACT_MAX_BLOB_BYTES` bounds a read of the stored value as well as a write. A stored value over it is not read: it answers the damaged-value `500` and the log names its size. Lowering the cap makes values stored above it unreadable until the cap is raised; nothing is deleted. Every blob read is bounded by its class, a verb component or runner at 10 MiB, a script source at 256 KiB, and a binary value at this cap, and a stored blob over its bound is treated as a corrupt one. The store read the Decision names as `get_blob` is now `get_blob_bounded`.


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
path) and are recorded together with the striped lock array they ride on.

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
the deploy-time `produces` (`invoke_op` / `invoke_action` read it back via `produced_response_with_read_set`). So a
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

- Behavior is identical on `MemStore`/`FsStore`/`PgStore` and under `RESTACT_ISOLATION=process` (the data plane runs in the parent, so isolation delegates to the in-process executor). The request context does not cross to an isolation worker, so `Accept` negotiation by a native verb is in-process.
- New env: `RESTACT_MAX_BLOB_BYTES` (blob cap). New discovery features: `binary-values` and `object-binary`; both are in the x-restact `featureToken` enum.
- The per-key lock structure is the fixed striped array, never cleared ([ADR-0047](0047-admin-clean-reset.md) relies on this).
- Coverage: `scripts/binary-test.sh` and `scripts/native-test.sh` (both backends), plus unit tests for `Store::query` across backends, the striped-lock deadlock safety and `query_objects` ACL scoping. The `GET /v1` rebase is behavior-preserving.
- **Out of scope:** `order_by` and richer filters on the `GET /v1` HTTP surface (#226), `set-bytes` and blob garbage collection (#227), a request-context WIT capability for uploaded accessors (#231), and streaming large media.
