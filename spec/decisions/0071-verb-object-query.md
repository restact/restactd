---
status: accepted
summary: >-
  Verbs get object.query (feature verb-object-query): an ACL-filtered, cursor-paginated page of
  objects under a prefix with order-by, one equality predicate and a host-clamped per-call limit
  (1000), the primitive GET /act uses. Pure read, committed state only. Its cursor and the GET /act
  pageToken are AEAD-sealed under a store-held key, bound to query and subject (restact#291).
  Wall-clock bounded.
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
HTTP plane (`GET /act`, `object_list.rs`) and from native verbs
([ADR-0052](0052-native-verbs-and-embedding-api.md)'s `NativeCtx::query`). What is missing is only
the **uploaded**-verb reach: the ask is exposure, not construction.

One naming hazard is load-bearing. The token `object-query` already exists: the HTTP plane's
`filter=`/`read_mask=` grammar on `GET /act`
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
  what N `get-at` calls would have returned; the predicate runs after the ACL. An object whose policy has a
  `list` is left out for a principal it does not admit ([ADR-0228](0228-a-separate-list-permission.md)). The binding is an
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
  `JSON.stringify`. The cursor is opaque and sealed ([below](#sealed-continuation-tokens-restact291)): a verb threads back
  the object it was handed, and one the host did not issue fails the invocation with `invalid-input`.
- **Rust guest SDK** `restact_sdk::object::query(...)` plus `QueryPage`/`QueryObject`/`QueryCursor`.
- **Python (monty) runner** `obj.query(prefix=..., order_by=..., descending=..., predicate=..., limit=...,
  cursor=...)`, returning a page with `.objects` and `.cursor`.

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
  checks under HS256 auth) and the unit cases `verb_query_clamps_the_per_call_limit`,
  `verb_query_acl_filters_for_a_non_owner_caller` and `verb_query_predicate_and_cursor_paginate` in
  `wasm_exec/data.rs`, run by `verb_query_acl_filters_cases` (and `set_at_if_retry_cases` for the retry cases). There is no conformance item: exercising the binding requires deploying a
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

Uploaded verbs in both script tiers and the Rust SDK, native verbs and the HTTP plane.

## Residual risk

For rows, none beyond ACL parity with `get-at`: the binding reads only what the caller could
already read. For the continuation cursor, see the residual risk of sealed tokens.

## Sealed continuation tokens (restact#291)

### Context

The query core (`ExecCtx::query_objects_capped`) emits a continuation position in two cases. After
a full page it is the last row returned. When the per-request candidate-scan cap
(`MAX_QUERY_SCAN`, 10 000) stops the scan, it is the last row *examined*, recorded before the ACL
check, so it can be a row the caller cannot read. Handed back verbatim (`query-cursor { order-value,
path }` for `object.query`, a bare-path `nextPageToken` for `GET /act`, restact#380), that position would
disclose, when paging a prefix full of unreadable objects, one denied path and its order value per
10 000 rows scanned, and would accept any position a caller made up, which the
draft already forbids clients to rely on (§Collections: a client MUST NOT construct or mutate a
`pageToken`).

Both are sealed with authenticated encryption under a key the host generates at first boot and
keeps in the shared store; a token the server did not issue is refused with `invalid-input`;
`query-cursor` keeps its declaration, so the only `wit/` change is its doc comment; no draft change.

### Decisions

**A1. One sealing layer, in the executor core.** Every consumer of the shared query takes and
returns sealed tokens only: `GET /act` and the host MCP facet's `list_objects` (both through
`list_objects_op`), `object.query`, `NativeCtx::query`, and the embedding API's
`Executor::query_objects`. The raw `(order_value, path)` position (`store::Cursor`) stays below the
executor, where the stores need it, and leaves the crate-root re-export. The ACL loop is untouched.

**A2. Primitive and format.** ChaCha20-Poly1305 (RFC 8439) from `ring` 0.17, taken as a direct
dependency; `ring` is already compiled into every host build through `ureq` and `rustls`, so the
dependency tree does not grow. A token is base64url without padding (URL-safe as issued) of
`version ‖ nonce(12) ‖ ciphertext ‖ tag(16)`, with a fresh random 96-bit nonce per token. New tokens
carry version `0x02`, whose plaintext is `rank(1) ‖ u32be(len(order_value)) ‖ order_value ‖
u32be(len(path)) ‖ path` (the one-byte type rank, 1 to 5, is ADR-0136 D4's), zero-padded to a multiple
of 64 bytes. Tokens of pages that end at a cap carry version `0x03` (B3). Version `0x01`, the same
plaintext without the rank, still opens (rank 1, a string order value). Under path order (effective `order_by` none) the order value is the path, so
that field is left empty and opening restores it from the path; a non-empty one there is refused.
The stored 32 bytes are the AEAD key, with no derivation step.

**A3. What a token is bound to.** The AEAD's associated data is
`"restact-page-token" ‖ version ‖ plane ‖ lp(prefix) ‖ opt(order_by) ‖ u8(descending) ‖
opt(lp(key) ‖ lp(value)) ‖ opt(subject) ‖ [0x01 when the ordering places rows per caller]`, where `lp` is a
u32be length prefix and `opt` is `0x00` for none or `0x01` then the `lp` value.

- `plane` is `0x01` for the listing (`GET /act`, the MCP facet, `Executor::query_objects`) and
  `0x02` for the verb query (`object.query`, `NativeCtx::query`).
- `order_by` is the *effective* ordering. A column orders a page by its stored values only if the row
  filter could show it to this caller on every declaration of that name: instance scope and a read ACL
  that statically admits the caller. The listing's is always none.
  Otherwise (a `shared`-scope declaration, or a read ACL that needs the row or does not admit the
  caller) each row is placed by what this caller may read on it, on Mem and
  Fs: a row whose value the caller may read orders on its stored value (not an inherited one); any other
  row orders as one where the column is absent, with the order value `text("")`. Rows with equal keys
  order by path, and `descending` reverses the whole order, the path tie-break included. A hidden
  row's place and order value depend on its path alone. Such an ordering is bound by the trailing
  `0x01`, so a token minted under a static order, under path order, or under another caller's
  placement is refused, and its sealed position is the effective key, never a stored value the caller
  may not read. The first row of the order can be any row, so the prefix is examined in path order and
  past the scan or ancestor-read bound the call fails `unsupported-feature` (`501`) rather than ending
  a page whose cursor would point into an order not yet seen. PostgreSQL places rows the same way,
  reading the prefix in path order in batches and keeping only the page's window, at most the page's size limit of
  it (B4).
- The predicate is the listing's `filter=` or the query's `predicate`.
- `subject` is the `Principal.subject` the query runs as (anonymous: none). Under `runs_as=owner`
  (ADR-0044) that is the owner, so such a verb's cursor works only when threaded back into a frame
  running as the same owner.
- Not bound: page size (`pageSize`/`limit` may change between pages, AIP-158), `read_mask`, and time.
  Scopes, roles, groups and claims are bound only on a placed ordering, by a digest of them beside
  the subject, because two credentials of one subject can read different rows there. A `claim:` matcher
  can name any claim, so every claim counts except the registered ones a renewal changes (`exp`, `iat`,
  `nbf`, `jti`, `auth_time`, `nonce`); a renewed token of the same user resumes the cursor. There is no expiry. A token grants nothing: it positions a scan whose
  rows are each re-checked against the presenting caller's current authority. The draft permits
  expiry without requiring it, and a resumable job may keep a cursor in object data between runs.

**A4. The key lives in the store.** A new `Store` method with no default body, insert-if-absent
then read back: the store adopts the caller's fresh random key only when none exists and always
returns the stored one. It is outside the object namespace, so no data-plane path, listing, query,
discovery field or OpenAPI document can reach it, and it is never logged.

- **Mem:** a once-cell in the `MemStore`, as ephemeral as everything else there.
- **Fs:** `<RESTACT_DATA_DIR>/page-token.key`, created and checked as ADR-0119 D3's default cache
  key is: written 0600 to a `create_new` temp file and hard-linked into place, so concurrent
  processes agree on whichever link lands first; read with `O_NOFOLLOW|O_NONBLOCK` and checked on
  the open handle (regular file, owned by the server's user, no group or other bits, exactly 32
  bytes). A file failing a check refuses boot, as a corrupt manifest does. `checkpoint` does not
  copy it and `wipe_all` does not remove it.
- **PostgreSQL:** migration `0007_host_keys.sql` adds `host_keys (name text primary key, key bytea
  not null check (octet_length(key) = 32))`. `INSERT … ON CONFLICT (name) DO NOTHING`, then
  `SELECT`: two nodes booting together both read back the row that won. `wipe_all` leaves the
  table alone.
- Only the server creates the key, at boot, before it builds its executor: it draws 32 random
  bytes and calls the insert-if-absent method, and a failure is a fatal boot refusal, as a bad
  compile-cache key file is. The executor constructor takes the loaded key and does no key I/O.
- A process-isolation worker builds its executor per invocation and uses a second, load-only
  method, `load_page_token_key`: it reopens the same data directory or database and reads the
  server's key, so the data plane (run in the server) and the verb query (run in the worker)
  agree. An absent or unreadable key fails that invocation and creates nothing. The key is
  therefore written only at server boot, never on a request path, and C2 (function purity) holds.
- No configuration and no rotation mechanism. Deleting the key with every node stopped invalidates
  outstanding tokens and is the whole procedure. Deleting it while nodes run is unsupported: a
  running server keeps its in-memory key, its isolation workers fail every invocation until it
  restarts, and a node restarted first creates a key the others do not share.

**A5. Refusal.** Any failure to open a token (not base64url, wrong version, too short, failed
authentication: tampered, truncated, sealed under another key, or bound to another query, plane or
subject) is one outcome with one message, so the response says nothing about which check failed.

- **Data plane** (`GET /act`, the MCP facet): `400` problem `invalid-input`, the status the draft
  gives a stale token. An empty `pageToken` still means the first page (AIP-158). A malformed
  `filter` is checked first and stays `400 invalid-filter`.
- **Verb plane:** `object.query` has no error variant and its declaration stays as is, so a refused
  cursor traps the guest. The host bindgen makes `object.query`, and only it, a trappable import;
  the host returns a typed error that trap classification maps to `InvokeError::Refused { code:
  "invalid-input" }`. The invocation answers `422 invalid-input` (the code's existing status; the
  draft gives `invalid-input` 400 or 422), a composing parent receives `invocation-error { code:
  "invalid-input" }`, and the isolation worker reports the same. A cursor with a non-empty `path`
  or an empty `order-value` is refused the same way; the first page is `none`. Deny-by-default
  comes first: without the `object` grant the page is empty whatever cursor is passed.
- **Native verbs:** `NativeCtx::query` returns the refusal as `InvocationError { code:
  "invalid-input" }`.
- Order in the core: the reserved-column check (an empty page), then the effective
  ordering, then opening the token, then the scan.
- A sealing failure (the random source failed) is a host error, `500` on either plane, never a raw
  position.

**A6. Progress.** The sealed position is still the last row examined, readable or not, so a capped
scan over a long unreadable run keeps advancing: N unreadable rows cost ceil(N / 10 000) empty
pages, each with a token. Sealing changes what a token discloses, not where the scan resumes.

**A7. No transition.** A plaintext position is refused like any other unissued token.

**A8. No feature token, no switch.** This corrects `object-listing` and `verb-object-query`, whose
tokens the draft already calls opaque; a host that does not seal stays conformant. An off switch
would only re-open the disclosure.

### Alternatives considered

- **Seal at the HTTP and WIT edges only.** Native verbs and embedders would keep receiving raw
  positions; the demo `sys:query` returned them as JSON. Rejected for A1.
- **Resume from the last returned row only** (restact#380's other option). A capped page with no
  readable row has no returned row, so the scan could not get past an unreadable run without
  disclosing its position.
- **An HMAC over a plaintext position.** Stops forgery and hides nothing.
- **Deterministic sealing** (a nonce derived from the plaintext). A function verb that returns a
  cursor would keep a stable `ETag`, but equal tokens mean equal positions, so re-running one capped
  scan would show whether an unreadable object was written or removed inside its window.
- **RustCrypto `chacha20poly1305`** (about six new crates to review) or **AES-256-GCM** (equal in
  `ring`; ChaCha20 is constant-time without AES instructions). XChaCha20 and AES-GCM-SIV are not in
  `ring`.
- **The worker receives the key on stdin**, as ADR-0119 D3 passes the cache key. The worker already
  opens the store; a second channel adds a wire field and a second source of truth for one 32-byte
  read per spawn.
- **Every executor inserts the key if absent.** The worker builds its executor per invocation, so a
  key deleted under a running server would be recreated on a request path, one the server lacks.
- **A per-process, per-boot or configured key.** The first two break tokens across PostgreSQL
  nodes, the worker and restarts; the third is an operator step with nothing to decide.
- **An empty page, or a restart from page one, for a refused verb cursor.** The first makes a stale
  cursor look like the end of the data, the second silently repeats rows. Recording the refusal and
  failing the invocation at return would let writes made on the false premise commit first under
  the default consistency level.

### Consequences

- Clients that already treated the token as opaque are unaffected: restact-mcp, the JS and Rust SDK
  round trips, the plugins. A client that built a `pageToken` now gets `400`. A downstream
  embedder does: it seeks `GET /act` by setting `pageToken` to a path prefix, because the listing has
  no `prefix` parameter. It pins restactd by revision, so nothing breaks before it bumps; the
  replacement is undecided and tracked downstream.
- A refused verb cursor is a trap the verb cannot catch (a composing parent can). A verb that keeps
  a cursor across invocations fails until the cursor is cleared if the key is regenerated (a
  restored Fs checkpoint, a deleted key) or its effective ordering flips (a policy change on the
  order column). Such a verb needs a way to reset its stored cursor.
- A function verb that returns a cursor in its output gets a new `ETag` on every call, so
  revalidating it never answers `304`.
- Tokens are longer: a position whose plaintext fits 64 bytes (a path of up to 56 bytes under path
  order) seals to 124 characters, and each further 64 bytes adds about 86. No new size bound: the
  URI limit and guest memory already bound what arrives, and opening is linear.
- Embedding API: `Executor::query_objects`, `WasmtimeExecutor::query_objects` and
  `NativeCtx::query` take and return `String` tokens and can return a refusal; `Cursor` is not
  exported.
- `http_tests::object_listing_paginates` stops pinning `nextPageToken == "a/2"` (that pinned the
  disclosure); the demo `sys:query` takes and returns a `cursor` string and `postgres-test.sh`
  follows.
- Out of scope: `GET /act/tokens/grants` pages only the caller's own grants, so its cursor has no
  ACL boundary to hide.
- Both executor backends and all three stores share one sealing path; the stores differ only in
  where the 32 bytes live.

### Channel reach

HTTP API: `GET /act` (token format, `400`) and verb invocations (`422 invalid-input`). Host MCP
facet: inherited through `list_objects_op`. restact-mcp bridge: forwards the token opaquely,
unchanged. Plugins: the data-plane cheat-sheet says the token is server-issued and refused when
built; `restact-embed-host`'s `hostbuilder.md` documents the new signatures. JS tier and Rust SDK:
unchanged round trip. Python tier: unchanged round trip.

### Residual risk

- Count: a capped empty page still says "at least 10 000 candidates here that you cannot read".
- Length: the token of a full page discloses, to within 64 bytes, the length of its last returned row's
  path (path order) or of its order value plus path (property order), all of which the caller has just
  received. The token of a capped page has a fixed length.
- Nonces: with random 96-bit nonces the chance of any collision after 2^32 tokens under one key is
  about 2^-33, and every caller sets its own issue rate (each page issues one). A collision gives
  the XOR of the two plaintexts and allows forgery under that nonce; with one of the two positions
  known (the last row of a page its holder read), the other is revealed. A forged position only
  moves the forger's own ACL-filtered scan.
- Subjectless principals: an authenticated principal with no `sub` binds as anonymous, so its
  tokens and anonymous ones are interchangeable; rows are filtered for whoever presents them.
- Hard links: the Fs key file is hard-linked into place, so a data directory on a filesystem
  without hard links refuses boot (the compile cache, an optimization, turns itself off instead).
- Empty tokens: an empty `pageToken` is the first page (AIP-158), but an empty verb `order-value`
  is refused, since the verb plane's first page is `none`.
- The key: whoever can read `page-token.key` or the `host_keys` row can open old tokens and mint
  positions. That reader already holds the store, and `pg_dump` output carries the row with the data
  it protects.
- Sessions of one subject share tokens regardless of scopes; rows are filtered for the session that
  presents the token.

## The invocation's wall clock (restactd#1600)

A verb's `object.query` checks the invocation's wall-clock deadline before each store batch, the first
included, and before each row's permission check. The query carries the deadline into the store, and the
Mem and Fs scans check it before each object read. Once it has passed, the invocation ends with `timeout`
(504 at the root), as any overrun does. The call never returns a short page, and a JavaScript or Python verb
cannot catch the error.

- The accepted overrun is one record read plus one row's ancestor walk (memoised, bounded by path depth) on
  every backend. On PostgreSQL the read is one statement, for a page's keys or for a few records.
- `GET /act` and the `/mcp` listing pass the request's deadline (B5). The native
  `query` capability passes none.
- No knob, feature token, `wit/` or spec change.

## A refused prefix fails the invocation (restactd#2202)

A verb's `object.query` fails the invocation with `invalid-input` (`422` at the root) on every prefix
`GET /act` refuses: a non-empty prefix that does not end in `/`, or one no object path can begin with (a
leading `/`, `//`, `.` or `..`, a segment that starts with `@`, U+0000). It replaces the empty page with no
cursor. The check runs before anything is read, and the error text is the listing's own and never contains
the prefix. The native `query` capability refuses the same way.

- Deny-by-default still comes first: a verb without the `object` grant (the grant check) gets
  an empty page whatever the prefix, so a verb without the grant learns nothing from `query`, not even
  whether a prefix is valid.
- An isolation worker reports the same `invalid-input` as the in-process executor.
- No knob or feature token. The only `wit/` change is the doc comment of `query` (comment only); the spec
  text for the prefix rule is in restact/restact.
- [ADR-0028](0028-object-collection-listing.md) and [ADR-0140](0140-nul-refused-on-every-write-surface.md)
  state the same rule.

## Pages bounded by bytes (restactd#2360)

A page of `object.query`, of the native `query` capability and of the object listing is bounded by bytes as well
as by rows, and the host holds a few records at a time while it builds one. Where a page ends
depends on the rows the caller receives and on two counts, not on the size of a row it may not read.

**B1. What ends a page.** Rows are examined in the order of the query. A page ends at the first of these:

- it holds `limit` rows and another readable row exists;
- it holds at least one row, and the next readable row would take it past the page's size limit (B6);
- 10,000 rows have been examined, or 20,000 ancestor reads counted;
- no row is left.

In every case but the last the page carries a token, so a page can be shorter than `limit` while rows remain.
Page by the token, never by a short page. A row larger than the limit is returned on a page of its own.

A row weighs the estimated in-memory size of what the page holds for it: the properties the caller may read
(inherited values and used defaults included), its path, and its order value: the text of a string, and the
estimated in-memory size of an array or object. The estimate is ADR-0136's parsed-size limit estimate, so Mem, Fs
and PostgreSQL end a page at the same row. A row the caller may not read, and a property withheld from the caller,
weigh nothing.

**B2. How a page is built.** The store first returns the keys of the next rows (type rank, sort key, path), then
the records behind them (B7), up to 4 MiB at a time in path order and 16 MiB in property order, and at least one.
The page loop judges each record, keeps what the caller may read and drops the rest. Where such a load ends is not
visible.

- A sort key longer than 1,024 bytes is held as its first 1,024 bytes and a SHA-256 digest. Two keys that share
  those bytes are compared in full, by SQL on PostgreSQL and by reading the row again on Mem and Fs. The order
  is unchanged: strings by all their bytes.
- Ancestors are read after the rows they judge, in every load, and are shared between the rows of that load
  only.
- The ancestor-read count does not depend on what the host still holds. An ancestor that was read once for a
  group of rows (max(2 x (limit + 1), 64)) and is read again only because its record was dropped is not
  counted again.
- Only the record that was loaded is judged and returned. A row deleted between the two steps, or whose order
  property changed, is skipped. It counts as examined, and if it now sorts after the page's end a later
  page returns it. Rows that did not change are neither lost nor repeated.

**B3. Tokens of capped pages.** A page that ends at a full count or at its size limit carries the `0x02` token of
ADR-0136 D4, whose position is the last row returned. A page that ends at one of the two caps carries a token of
version `0x03`, whose position is the last row examined. Its plaintext is a flag byte, the type rank, the first
1,024 bytes of the sort key, the key's digest when it was cut, and the path, zero-padded to 1,088 bytes in path
order and 2,112 bytes in property order. All such tokens of one ordering have the same length, whatever row the
page ended at. Binding, key and refusal are those of A3 to A5, and `0x01` and `0x02` tokens still open.

When a `0x03` token holds a cut key, the next page reads that row again to continue right after it. If the row
has changed or is gone, the page starts at the first row that shares the key's first 1,024 bytes. No row is
skipped; rows sharing those bytes may be returned a second time.

**B4. Placed ordering.** A query ordered by a property whose read access depends on the row keeps at most the
page's size limit (B6) of readable rows while it examines the prefix. If more qualify, the page is shorter and
carries a token at its last row, which is where a page of the same rows under an ordinary property ends. The `unsupported-feature`
failure (`501`) is unchanged: it answers the two counts, never the bytes.

**B5. The listing stops with its request.** `GET /act` and the `/mcp` listing pass the request's deadline
(`RESTACT_REQUEST_TIMEOUT_MS`) to the scan. When it passes, the client receives `504` `timeout`, and
the scan ends and returns its read permit. The native `query` capability passes no deadline.

**B6. The size limit of a page.** The object listing and the native `query` capability end a page at 64 MiB. A
verb's `query` ends it at a share of the memory the page has to fit in, and never above 64 MiB: a quarter of the
script heap of 24 MiB (the verb's memory limit when that is lower) for a JavaScript verb, so 6 MiB; a twelfth of it
for a Python verb, so 2 MiB, because the Python runner holds each value in several forms at once; and a quarter of
the memory limit for a compiled verb, so 8 MiB at the default. The rest is for the copy that crosses into the guest,
for values that take more room in a script engine than the estimate says, and for the verb's own data. The limit
follows from the deployment, so it has no setting, and it is the same on both executor backends. It never makes a
page empty: a page holds its first row whatever that weighs. A single row larger than the verb's memory still ends
the verb with `memory-limit`.

**B7. What a load builds.** The object listing, `shape`, `shape-at` and `query-select` do not ask the store for
whole records. Of each record they get every property name, every `$` member, and the values that are returned,
filtered on or ordered by. Any other value may be left out. The store then marks it as left out and says one thing
about it: whether it names the caller's subject, as ADR-0042 defines it for a `prop:` matcher. A load counts the
size of what was asked for, the same on every store.

- The read rules decide as they would over the whole record. They use names, `$owner`, `$policy` and, for a `prop:`
  matcher, whether the value names the caller. That answer comes from the same read of the record as the rest. A
  matcher that asks anything else of a value must have it loaded.
- A value left out is never returned as empty, null or shortened. A read that needs one fails with `unavailable`.
- A row that a site check judges (ADR-0221) is loaded whole, and so is an ancestor. Writes, deletes and publishing
  read whole records.
- The memory store shares its records and leaves nothing out. The file store reads the whole file and skips the
  values. PostgreSQL leaves them out in SQL. All three compare a list with the subject by the same rule: its own
  text elements, byte for byte.

### Alternatives considered

- **End the page after a fixed amount of examined data.** The simplest bound, and page ends would then tell a
  caller how large the rows it may not read are.
- **Count every ancestor read.** Same objection: large ancestors are dropped sooner and read more often, so
  their size would move the page end.
- **Order by the first 1,024 bytes of a string, then by path.** No digests and no second read, but it changes
  the documented order.
- **Fail a query whose rows are too large.** One large object would make a shared prefix unreadable for
  everyone.
- **Keep the full sort key in every token.** The length of a capped token would follow the value of a row the
  caller may not read.

### Consequences

- A client that follows the token needs no change. One that takes a short page for the last one loses rows, as it
  does at the two caps.
- A verb that stops at a short page, or reads one page only, misses rows. A page can also be empty with a token, when
  one of the two counts ended it.
- An embedder's `query_objects` can return a short page with a token, also for `limit = 0`.
- Property order reads every examined row twice, and an ancestor may be read more than once, so a query that runs
  close to its deadline can pass it.
- On PostgreSQL a page takes several short statements in place of one. Each is read to its end, so its
  connection goes back to the pool clean.
- Tokens of capped pages are about 1,490 characters in path order and 2,855 in property order.
- Both executor backends run the same code. No knob, feature token, `wit/`, schema or draft change.

### Residual risk

- **Count.** Unchanged: a capped page says that 10,000 rows were examined, or 20,000 ancestor reads counted, and
  that some of those rows may be unreadable.
- **Time.** Unchanged: response time, the wall deadline and PostgreSQL's `statement_timeout` follow the work
  done, and large rows take longer to read whether or not the caller may read them.
- **Changed positions.** Rows can repeat after a capped page, as B3 describes, when the row it ended at has an
  order value over 1,024 bytes and changes before the next page. That row may be one the caller may not read, so
  a repeat can tell the caller that such a row changed. While it keeps changing, and enough rows share those
  bytes, the walk may not move on.

### Channel reach

HTTP API: `GET /act` and verbs that call `object.query`. Host MCP facet: inherited through the listing. `restact
mcp`: forwards tokens unread, no change. Plugins: the data-plane cheat-sheet says that a page may be short for
any reason and that only a missing token ends the walk. JavaScript, Python and Rust guests: no change.

## Selected properties (restactd#2756)

**C1.** `query-select` is `query` with a list of property names, additive under ADR-0116, token
`verb-object-query-select`, which needs `verb-object-query`. A host without it refuses the import at upload. The
reference host has no switch for it.

**C2.** The selection is applied after the read rules and the filter. It never changes which rows a page can hold,
only how many fit. Filter and order may use names that are not selected; their values are dropped once the row is
placed.

**C3.** A name that is unset, unreadable or reserved is left out without an error. An empty list gives paths and
order values only. More than 1024 names, the most an object holds, fail the invocation with `invalid-input`.

**C4.** The page limit weighs what the row carries after the selection. A verb that may meet a row too large to
hold selects the small names it needs, or none, and reads the rest with `get-at` or, several at once, with
`get-many-at` (ADR-0237). A cursor is not bound to the
selection.

**C5.** The store builds only the values that the selection, the filter and the order name (B7). It may still read the
whole record from disk.

Alternatives: an option on `query` (a breaking edit, and ignored by a script on an older runner); a list of names
to leave out (a new property would appear unasked). Channel reach: verbs only; the object listing has `readMask`.
Residual risk: none beyond `query`, since every selection is a subset of what the same caller gets from it.

## References

ADR-0023, ADR-0033, ADR-0038, ADR-0044, ADR-0050, ADR-0052, ADR-0053, ADR-0061, ADR-0062,
ADR-0070, ADR-0077, ADR-0119; Objects draft §Object Data Access; draft §Collections; restact#261, restact#291,
restact#380; RFC 8439.
