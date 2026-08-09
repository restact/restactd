# ADR-0071 — A verb-tier object query (`object.query`, feature `verb-object-query`)

- Status: **accepted 2026-08-08** (a stale status line, not a fresh ruling: shipped in full and
  advertised long before this flip — the `verb-object-query` token is pushed unconditionally by
  `host/src/discovery.rs`, `object.query` is in `wit/object.wit` with an `obj.query(opts)`
  js-runner binding and a `restact_sdk::object::query` wrapper, the draft's §Object Data Access
  carries the normative MUST-clamp / MUST-paginate-off-the-cursor rules, and
  `scripts/query-test.sh` runs on both executor backends in CI's `suites` job. Batch-flipped with
  ADR-0078 and ADR-0080; the ADR-0060/ADR-0079 failure mode recurring.)
- Date: 2026-07-26

## Context

A verb that renders a collection — a table view, a document's block list, a workspace tree — reads
its rows one property at a time. The `object` capability
([ADR-0023](0023-object-data-access.md), [ADR-0033](0033-object-data-access-set-at-shape.md)) gives
it `get`/`get-at`, and nothing else: a view over N objects with C readable properties costs N×C
wasm↔host crossings, each re-entering the ACL resolver and (on `FsStore`) the state file.

The downstream driver measured what that costs. Tabularasa's M12 hardening milestone instrumented
its three surfaces at 100 / 1k / 5k / 10k rows against the pinned reference host (debug build;
`docs/notes/m12-performance.md` in that repo):

- **Grid:** ≈0.47–0.62 ms/row, ≈4.7–6.2 s extrapolated for a plain 10k-row render, 6.2 s measured
  for the sort+filter variant. (An M9 baseline at 500 rows × 5 columns had already put it at
  ≈0.41 ms/row, so this is a stable per-row cost, not a scale artifact.)
- **Document:** ≈0.15 ms/block (1.54 s at 10k). **Tree:** ≈0.27 ms/node, bending superlinear to
  ≈0.60 (2.98 s at 5k).
- **Read cost dominates.** Emitting two-thirds fewer rows saved no time (493 ms sort+filter vs
  471 ms plain at 1k) and bytes emitted did not predict latency across surfaces (the 10k document
  emits 6.7× the bytes of the 10k tree in half the time). The time is in the reads.
- **Read cost also dominates repaint.** The grid's 5.6 s SSE trigger→visible at 10k is the ~6.2 s
  verb re-render, not the DOM (max long task 497 ms) — past the client's 2.5 s poll interval, so
  full-view repaint-per-event structurally cannot keep up.
- **The heap wall.** A plain 10k-row grid does not merely render slowly — it does not render. The
  js-runner's QuickJS runtime caps at 24 MiB (`new_runtime()` in `examples/js-runner/src/lib.rs`)
  and the emission `422 script-error`s at 5k and 10k, independent of `fuel`/`wall_ms`/`mem_mb`.

Pagination fixes the emission side, and the consumer is pursuing it separately. It does **not**
fix the read side: a sorted or filtered window must still visit every candidate row to know which
rows survive into the window. Absent a read-side lever, the consumer's own budget (verb median
< 500 ms at 10k **with pagination active**) is ~10× out of reach.

**The finding that reshapes the ask.** The host already implements the primitive. `Store::query`
([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)) offers prefix scope, `order_by`
over a property, `descending`, a single `key == value` equality predicate, `limit`, and a keyset
`(order_value, path)` continuation cursor — a default scan on `MemStore`/`FsStore`, an indexed SQL
query on PostgreSQL ([ADR-0050](0050-postgres-active-active-backend.md)). `Executor::query_objects`
layers the security model over it: candidate rows are addressability-checked, dropped when the
principal cannot read them, the predicate is applied to the **readable** map (so a denied property
is no information-leak oracle), the batch is over-fetched so ACL drops never silently truncate a
page, and a candidate-scan cap bounds the work with a continuation cursor. It is tested
(`store.rs`'s `query_predicate_and_keyset_pagination`, the capped-scan-with-continuation HTTP test)
and it is already reachable from two places: the HTTP plane (`GET /v1`, `object_list.rs`) and
**native** host-implemented verbs ([ADR-0052](0052-embedding-and-native-verbs.md)'s `NativeCtx::query`).

What is missing is only the **uploaded**-verb reach: no WIT binding, no script binding, no feature
token. The ask is exposure, not construction.

One naming hazard is load-bearing. A feature token named `object-query` already exists — the HTTP
plane's `filter=`/`read_mask=` grammar on `GET /v1`
([ADR-0038](0038-object-listing-query-refinement.md)) — and it has been advertised
**unconditionally** by every reference host since. It cannot be reused for the verb tier: a client
gating on it would see it advertised by hosts that have no verb binding at all, and the
non-advertising fallback the consumer promises to keep would never engage.

## Decision

Expose `Executor::query_objects` to the verb tier as one additive method on the `object` interface,
behind a new feature token **`verb-object-query`**.

### 1. The WIT binding (additive, on the separately-gated `object` interface)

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

The additive-method precedent is ADR-0033's `set-at`/`shape`, ADR-0053's `get-bytes`, and
[ADR-0061](0061-atomic-conditional-writes-and-cas.md)'s `set-at-if`. The frozen `world.wit` is
byte-unchanged; already-compiled components keep linking.

Semantics are exactly `query_objects`', with three properties the ADR is explicit about:

- **ACL parity, not attenuation and not widening.** Each row is filtered by the same gate `get-at`
  applies — the whole-object `$policy` read (including
  [ADR-0062](0062-prefix-inherited-object-policy.md)'s inherited anchors) and the per-property ACL,
  resolved against the runs-as-caller. `properties` is the readable map, exactly the set N `get-at`
  calls would have returned. The predicate runs on the readable map, after the ACL, so it cannot
  confirm a hidden value. The binding is an **accelerator over reads the caller could already
  make**.
- **A pure read.** Unlike `set-at`/`set-at-if`, `query` is not refused for `function` verbs. View
  verbs are functions; they are the entire point.
- **Committed state only.** `query` does not read through the invocation's buffered bound-object
  writes (nor, under `atomic-invocation`, through buffered foreign ones) — `shape`/`shape-at` set
  that precedent, and a page half-committed and half-in-flight would have no coherent ordering or
  cursor. A verb needing its own in-flight value uses `get`.

### 2. Chunk-capability is a host-enforced invariant, not a convention

The host **clamps** `limit` to a per-call maximum and reads `limit = 0` as that maximum rather than
as the store's "unbounded". The reference host's cap is **1000**, defined as
`wasm_exec::data::MAX_VERB_QUERY_LIMIT = object_list::MAX_PAGE_SIZE` — literally the HTTP plane's
own page bound, so the two planes over one primitive cannot promise different envelopes.

This is the load-bearing design rule, and it is the reason the ADR does not simply hand the guest
`query_objects`' full signature. A single call returning 10k readable attribute maps into a 24 MiB
QuickJS heap recreates the exact wall the measurements diagnosed. Making the cap a *documented
recommendation* would leave the runtime one careless verb away from that wall; making it a clamp
makes the binding chunk-capable **by construction**. Over-large limits clamp silently and return a
continuation cursor — pagination progresses rather than the call failing — which is the same
posture the candidate-scan cap already had, and why the contract says: *drive pagination off the
cursor, never off a short page.*

The draft is amended with the normative form of this: a server MUST clamp, MUST NOT treat any
`limit` as unbounded, and a caller MUST drive pagination off the cursor.

### 3. A new feature token `verb-object-query`, advertised unconditionally

Its own token, for the reason `object-cas` is its own token rather than part of
`atomic-conditional`: a component importing `query` **cannot link on an older host**, so the
capability needs an advertisement a client can gate on before deploying such a verb. It is
deliberately **not** the existing `object-query` (see Context) — that token names the HTTP plane's
`filter=`/`read_mask=` grammar, is advertised unconditionally back to ADR-0038, and a verb-tier
gate keyed on it would fire on hosts with no binding.

Advertisement is unconditional on the reference host, matching `object-cas`/`object-binary`: the
host always binds the superset world, so the import is always available. The token's job is to
distinguish this host generation from older ones, not to reflect a runtime toggle. (A host that
grew a kill switch for the capability would advertise conditionally on it, exactly as
`lifecycle-hooks`/`event-subscriptions` do; none is proposed, because there is nothing to switch
off that the `object` grant does not already gate per verb.)

### Scripting / SDK surface

- **js-runner** — `obj.query(opts)`, an options object so the six-parameter signature stays
  readable at the call site:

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

  Every field is optional (`{}` = whole store, path order, ascending, no predicate, host cap, first
  page). A page crosses as `{ objects: [{ path, properties: {…}, orderValue }], cursor: {orderValue,
  path} | null }` — `properties` a plain object so a verb reads `row.properties.title`, and `cursor`
  explicitly `null` (not `undefined`) at exhaustion so a page round-trips through `JSON.stringify`.
  The cursor is opaque by contract; a verb threads back the object it was handed. Reading its fields
  is safe regardless — a forged cursor only relocates the caller's own scan start, and every row is
  still ACL-filtered.
- **Rust guest SDK** — `restact_sdk::object::query(...)` plus the re-exported `QueryPage` /
  `QueryObject` / `QueryCursor`, matching the `set_at_if`/`get_bytes` wrapper convention.
- **Python (monty) runner** — deliberately lagged, matching this repo's own precedent for
  `get_bytes` (ADR-0053) and `set_at_if` (ADR-0061). The py-runner `obj` bridge can add `query`
  in a later increment with no protocol change.

### Guidance the consumer is expected to follow (recorded, not enforced)

Ordering is **lexicographic over the stored string value**. Pushing down an ordering whose encoding
is not lexicographically correct silently produces wrong results, so only text, ISO-8601 dates, and
zero-padded numbers are honest to push down; numeric ordering over unpadded values stays in the
verb, over chunked reads. Two usage tiers follow, and the second is strictly optional:

1. **Batch reads** — replace the per-row `get-at` loop with cursor-chunked pages. Safe for every
   column type, because all interpretation stays in the verb; the win is the collapsed crossing
   count.
2. **Pushdown where honest** — for pushable orderings and equality filters, push `order-by` +
   `predicate` + `limit` and read only the window: O(rows) becomes O(window). Where the sort is not
   pushable, pushing the *filter* alone still cuts the read set to the survivors.

Consumers should keep the non-binding path for hosts that do not advertise the token. Unlike
ADR-0061's no-fallback rule — which was about correctness, since a silent fallback would
reintroduce the very race being fixed — this is a performance capability, so a discovery-gated fast
path over a retained slow path is the honest posture.

## Consequences

- **Additive everywhere.** `world.wit` byte-unchanged; existing components link and behave
  identically (the new function is opt-in by import); the js-runner globals are a superset; hosts
  omitting the token stay conformant.
- **The `object` grant is unchanged as the authority boundary.** A verb without it gets an empty
  page (deny-by-default, as `shape-at` does) — no new grant, no new policy surface, no new
  configuration.
- **A real js-runner rebuild.** The runner changed, so `js_runner.wasm` and its sha256 must be
  rebuilt and every downstream vendored copy resynced at the rev bump (the standing checklist — the
  ADR-0061 shape, not a no-op).
- **WIT growth costs linkability against older hosts,** which is exactly what the token exists to
  let a client detect before deploying.
- **Honest limits.** This does not make the string-typed attribute model relational: one equality
  predicate, no ranges, no boolean composition, no numeric or collation-aware ordering. It reduces
  crossings and enables windowed reads where the encoding cooperates. The measured ≈0.5 ms/row is
  crossing overhead + host read + verb compute in an unmeasured proportion, so the batching win is
  not yet quantified; the O(window) win for pushable views is structural and does not depend on that
  split.
- **The cap is a visible contract.** A verb that ignores the cursor sees at most 1000 rows. That is
  intentional, and the reason the draft requires cursor-driven pagination rather than short-page
  detection.

## Alternatives considered

- **A batch-get-only binding** ("read N objects under a prefix with limit/offset", no ordering or
  predicate pushdown). The smaller nominal surface, and it captures the crossing-collapse win. But
  at the implementation level it is not a smaller change: the host primitive already implements the
  union, so batch-get *is* this binding called with no predicate and path order. Declining the
  pushdown fields would have cost a few WIT record fields' worth of surface and given up the
  O(window) case entirely. Rejected as a false economy.
- **Verbs self-calling the HTTP plane** (`GET /v1?filter=…` through an egress capability). No
  egress capability exists, inventing one to reach the host's own store would be a far larger
  authority grant than the query itself, and it would re-enter the whole request pipeline per page.
  Rejected.
- **A richer query grammar** (ranges, conjunctions, typed collation). Not justified by the evidence
  in hand, and it would commit the string-only attribute model to semantics it cannot honestly
  provide. Deferred to a measurement-driven future decision, exactly as ADR-0061 deferred the native
  list type.
- **Raising the js-runner's 24 MiB heap instead.** Assessed by the consumer and declined: it fixes
  no latency, payload, paint, or repaint cost, yields no promisable table-size envelope (the
  measured OOM threshold is not stable across conditions), and becomes moot once reads and emission
  are both chunked. Recorded here because the two proposals were assessed together.
- **Do nothing.** Pagination alone ships; 10k rows become renderable with multi-second latency. A
  defensible outcome, and the reason this ADR is a proposal with measurements attached rather than a
  correctness fix.

## Testing

- **Host unit tests** (`wasm_exec/data.rs`, over `ExecCtx::verb_query` — the exact core the binding
  calls): `verb_query_clamps_the_per_call_limit` (limit 0 → the cap plus a cursor, an absurd limit
  → the cap, a within-cap limit honored exactly); `verb_query_acl_filters_for_a_non_owner_caller`
  (owner sees a `$policy.read:["owner"]` tree, a non-owner sees only the public object and only its
  readable properties, cross-checked against `get-at`, and a predicate on a denied property matches
  nothing while the owner's identical predicate matches);
  `verb_query_predicate_and_cursor_paginate` (a paged walk over a predicate + ordering visits every
  survivor once, in order, terminating with no cursor; descending reverses; rows carry the readable
  map and the order value).
- **Black-box `scripts/query-test.sh`** (`make query-test`, folded into `make suites` and the CI
  suites job), 59 assertions on both executor backends: discovery advertises `verb-object-query`
  while `object-query` remains distinct and advertised; a **function** verb calls `obj.query` and
  gets paths + readable maps with the reserved `$` namespace never exposed and the prefix really
  scoping; ordering, `descending`, and the equality predicate push down; chunked walks at page sizes
  1/5/400 cover every row exactly once and terminate; the limit cap holds against `limit: 0`, an
  absurd limit, and an omitted limit over a 1005-object tree while the cursor still walks the whole
  set; and, under HS256 auth, a non-owner's query over an owner-only tree returns nothing (the data
  plane refusing the same read), the owner's returns the rows, a predicate on a read-denied property
  is no oracle, and anonymous is denied identically.
- **No conformance case.** Exercising the binding requires deploying a verb, and the conformance
  suite cannot assume a scripting tier — the same reason ADR-0061 gave conformance cases to
  `atomic-conditional` (HTTP plane) but not to `object-cas` (verb tier).
