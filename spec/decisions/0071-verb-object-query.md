---
status: accepted
summary: >-
  Verbs get object.query (feature verb-object-query): an ACL-filtered, cursor-paginated page of
  objects under a prefix with order-by, one equality predicate and a host-clamped per-call limit
  (1000), exposing the same Executor::query_objects primitive GET /v1 uses. Pure read, committed
  state only.
---
# ADR-0071 — A verb-tier object query (`object.query`, feature `verb-object-query`)

## Context

A verb that renders a collection (a table view, a document's block list, a workspace tree) reads
its rows one property at a time. The `object` capability
([ADR-0023](0023-object-data-capability.md), [ADR-0033](0033-object-capability-shape-and-set-at.md))
gives it `get`/`get-at` and nothing else, so a view over N objects with C readable properties costs
N×C wasm-to-host crossings, each re-entering the ACL resolver and (on `FsStore`) the state file.

Measured at 100 to 10k rows, read cost dominates both render and repaint: per-row cost is stable
(about half a millisecond per row on the grid surface), emitting fewer rows saves no time, and bytes
emitted do not predict latency across surfaces. A full-view repaint per event structurally cannot
keep up with a few-second poll interval at 10k rows. Independently, a plain 10k-row grid does not
merely render slowly, it does not render: the js-runner's QuickJS runtime caps at 24 MiB
(`new_runtime()` in `examples/js-runner/src/lib.rs`) and emission fails `422 script-error`
independent of `fuel`/`wall_ms`/`mem_mb`.

Windowed emission (ADR-0070) fixes the emission side. It does **not** fix the read side: a sorted or
filtered window must still visit every candidate row to know which survive.

**The host already implements the primitive.** `Store::query`
([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)) offers prefix scope, `order_by`
over a property, `descending`, a single `key == value` equality predicate, `limit` and a keyset
`(order_value, path)` continuation cursor: a default scan on `MemStore`/`FsStore`, an indexed SQL
query on PostgreSQL ([ADR-0050](0050-postgres-active-active-backend.md)). `Executor::query_objects`
layers the security model over it: candidates are addressability-checked and dropped when the
principal cannot read them, the predicate is applied to the **readable** map (so a denied property
is no information-leak oracle), the batch is over-fetched so ACL drops never silently truncate a
page, and a candidate-scan cap bounds the work with a continuation cursor. It is reachable from the
HTTP plane (`GET /v1`, `object_list.rs`) and from native verbs
([ADR-0052](0052-native-verbs-and-embedding-api.md)'s `NativeCtx::query`). What is missing is only
the **uploaded**-verb reach: the ask is exposure, not construction.

One naming hazard is load-bearing. The token `object-query` already exists: the HTTP plane's
`filter=`/`read_mask=` grammar on `GET /v1`
([ADR-0038](0038-object-collection-query.md)), advertised unconditionally. It cannot be reused for
the verb tier, since a client gating on it would see it on hosts with no verb binding.

## Decision

Expose `Executor::query_objects` to the verb tier as one additive method on the `object` interface,
behind a new feature token **`verb-object-query`**.

### 1. The WIT binding (additive, on the separately gated `object` interface)

```wit
record query-cursor  { order-value: string, path: string }
record query-object  { path: string, properties: list<tuple<string, string>>, order-value: string }
record query-page    { objects: list<query-object>, cursor: option<query-cursor> }

query: func(prefix: string,
            order-by: option<string>,
            descending: bool,
            predicate: option<tuple<string, string>>,
            limit: u32,
            cursor: option<query-cursor>) -> query-page;
```

Additive-method precedent: ADR-0033's `set-at`/`shape`, ADR-0053's `get-bytes`,
[ADR-0061](0061-atomic-conditional-writes-and-cas.md)'s `set-at-if`. `world.wit` is byte-unchanged.
Semantics are exactly `query_objects`', with three explicit properties:

- **ACL parity, neither attenuation nor widening.** Each row is filtered by the gate `get-at`
  applies: the whole-object `$policy` read (including ADR-0062's inherited anchors) and the
  per-property ACL, resolved against the runs-as-caller. `properties` is the readable map, exactly
  what N `get-at` calls would have returned; the predicate runs after the ACL. The binding is an
  **accelerator over reads the caller could already make**.
- **A pure read.** Unlike `set-at`/`set-at-if`, `query` is not refused for `function` verbs; view
  verbs are functions and are the point.
- **Committed state only.** `query` does not read through the invocation's buffered bound-object
  writes (nor, under `atomic-invocation`, buffered foreign ones), matching `shape`/`shape-at`; a
  page half-committed and half-in-flight has no coherent ordering or cursor. A verb needing its own
  in-flight value uses `get`.

### 2. Chunk-capability is a host-enforced invariant

The host **clamps** `limit` to a per-call maximum and reads `limit = 0` as that maximum, not as the
store's "unbounded". The reference cap is **1000**, defined as
`MAX_VERB_QUERY_LIMIT = object_list::MAX_PAGE_SIZE`: the HTTP plane's own page bound, so the two
planes over one primitive cannot promise different envelopes.

This is the load-bearing rule. A single call returning 10k readable attribute maps into a 24 MiB
QuickJS heap recreates the wall the measurements diagnosed; a documented recommendation would leave
the runtime one careless verb from it, whereas a clamp makes the binding chunk-capable by
construction. Over-large limits clamp silently and return a continuation cursor, so pagination
progresses rather than the call failing: *drive pagination off the cursor, never off a short page.*
The draft carries the normative form: a server MUST clamp, MUST NOT treat any `limit` as unbounded,
and a caller MUST drive pagination off the cursor.

### 3. A new feature token `verb-object-query`, advertised unconditionally

Its own token, for the reason `object-cas` is its own: a component importing `query` cannot link on
an older host, so a client needs an advertisement to gate on before deploying such a verb. It is
deliberately **not** `object-query` (above). Advertisement is unconditional on the reference host
(the host always binds the superset world), matching `object-cas`/`object-binary`; there is no
runtime toggle because the per-verb `object` grant already gates the capability.

### Scripting / SDK surface

- **js-runner** `obj.query(opts)`, an options object; every field optional (`{}` is the whole store,
  path order, ascending, no predicate, host cap, first page):

  ```js
  let cursor = null, rows = [];
  do {
    const page = obj.query({ prefix: "tables/t1/rows/", orderBy: "ord",
                             predicate: { key: "status", value: "open" },
                             limit: 200, cursor });
    for (const r of page.objects) rows.push(r.properties);   // one crossing per PAGE
    cursor = page.cursor;
  } while (cursor);
  ```

  A page crosses as `{ objects: [{ path, properties: {...}, orderValue }], cursor: {orderValue,
  path} | null }`, with `cursor` explicitly `null` at exhaustion so a page round-trips through
  `JSON.stringify`. The cursor is opaque; a verb threads back the object it was handed. A forged
  cursor only relocates the caller's own scan start, and every row is still ACL-filtered.
- **Rust guest SDK** `restact_sdk::object::query(...)` plus `QueryPage`/`QueryObject`/`QueryCursor`.
- **Python (monty) runner**: no `query` bridge (as with `get_bytes` and `set_at_if`).

### Usage guidance (non-normative)

Ordering is **lexicographic over the stored string value**, so only text, ISO-8601 dates and
zero-padded numbers are honest to push down; numeric ordering over unpadded values stays in the verb.
Two tiers: (1) **batch reads**, replacing the per-row `get-at` loop with cursor-chunked pages (safe
for every column type; the win is the collapsed crossing count); (2) **pushdown where honest**:
`order-by` + `predicate` + `limit` so only the window is read (O(rows) becomes O(window)), or the
filter alone to cut the read set to survivors. Keep a non-binding path for hosts that do not
advertise the token; unlike ADR-0061's no-fallback rule (a correctness matter), this is a
performance capability.

## Consequences

- Additive everywhere: `world.wit` byte-unchanged, existing components link unchanged, hosts
  omitting the token stay conformant.
- The `object` grant remains the authority boundary: a verb without it gets an empty page
  (deny-by-default, as `shape-at`); no new grant, policy surface or configuration.
- The js-runner changed, so `js_runner.wasm` and its sha256 are rebuilt.
- WIT growth costs linkability against older hosts, which the token lets a client detect.
- Honest limits: the string-typed attribute model does not become relational (one equality
  predicate, no ranges, no boolean composition, no numeric or collation-aware ordering). A verb that
  ignores the cursor sees at most 1000 rows, intentionally.
- Coverage: `scripts/query-test.sh` (both backends, including ACL parity and no-oracle predicate
  checks under HS256 auth) and the unit tests `verb_query_clamps_the_per_call_limit`,
  `verb_query_acl_filters_for_a_non_owner_caller` and `verb_query_predicate_and_cursor_paginate` in
  `wasm_exec/data.rs`. There is no conformance item: exercising the binding requires deploying a
  verb, and the suite cannot assume a scripting tier.

## Alternatives considered

- **A batch-get-only binding** (no ordering or predicate pushdown). The host primitive already
  implements the union, so batch-get is this binding with no predicate and path order; declining the
  pushdown fields saves a few WIT record fields and gives up the O(window) case. Rejected.
- **Verbs self-calling the HTTP plane** through an egress capability. No verb-side egress capability
  exists (ADR-0094's mediated egress serves embedder routes, not verbs), and inventing one to reach
  the host's own store is a far larger authority grant than the query, re-entering the whole request
  pipeline per page. Rejected.
- **A richer query grammar** (ranges, conjunctions, typed collation). Not justified by the evidence,
  and it would commit the string-only attribute model to semantics it cannot honestly provide.
- **Raising the js-runner's 24 MiB heap.** Fixes no latency, payload or repaint cost and yields no
  promisable table-size envelope (the failure threshold is not stable); moot once reads and emission
  are both chunked.

## Channel reach

Uploaded verbs in the JS tier and the Rust SDK; native verbs and the HTTP plane already had the
primitive. Not the Python tier.

## Residual risk

None beyond ACL parity with `get-at`: the binding reads only what the caller could already read.

## References

ADR-0023, ADR-0033, ADR-0038, ADR-0050, ADR-0052, ADR-0053, ADR-0061, ADR-0062, ADR-0070,
ADR-0077; draft §Object Data Access.
