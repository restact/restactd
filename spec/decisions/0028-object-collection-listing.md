---
status: accepted
summary: >-
  `GET /act` lists the objects the caller may read, or may list (ADR-0228), `{objects:[{path, properties}]}`,
  behind feature `object-listing`. It uses the ordered `Executor::query_objects` primitive with an ACL filter
  and keyset pagination (`pageSize` max 1000,
  sealed `pageToken`). Feature `object-listing-prefix` adds `?prefix=`, a prefix ending in `/` (restact#456).
---
# ADR-0028 — Object collection listing (`GET /act`)

See also [ADR-0218](0218-object-index-append-only-log.md): the `FsStore` index is the append-only log `objects.log`, and a damaged index is an error, never an empty one.

## Context

The object data plane ([ADR-0023](0023-object-data-capability.md)) lets a client read and write a
bare object's stored representation (`GET`/`PUT /act/<obj>`), but a caller had to already know an
object's path: nothing enumerated the objects that have data. A build-and-test loop (seed an object,
read it back, see what exists) needs enumeration.

Two constraints shape it:

1. **`FsStore` can't recover paths from disk.** Object state lives at
   `state/<sha256(object_path)>.json` and the file holds only the attribute map, so the path is
   unrecoverable by scanning the directory.
2. **The threat model is untrusted callers.** A listing must not become a way to discover objects —
   or property counts — a caller could not already read directly.

## Decision

Add an OPTIONAL, discovery-gated **object collection listing**: `GET /act` returns
`{ "objects": [ { "path", "properties" }, … ] }`, advertised by the `object-listing` feature token.

- **Store seam.** The store keeps an object-path index: `MemStore` uses its attribute-map keys;
  `FsStore` keeps an append-only index, `objects.log` ([ADR-0218](0218-object-index-append-only-log.md)),
  that is **authoritative on disk**: a process reads what others appended. This matters under process
  isolation: an isolation worker has its own `FsStore`, so an in-memory authority would make the parent's
  `GET /act` miss objects a worker created. A damaged index is an error, never an empty one; the data under
  `state/` is intact. Object `DELETE` ([ADR-0030](0030-object-binding-modes.md)) prunes the index via
  `delete_attrs`.
- **Executor seam.** `GET /act` runs on `Executor::query_objects` (the ordered, keyset-cursor `query`
  primitive of [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)), which adds the ACL filter
  over the store's raw keys. The
  `@` namespace and other non-addressable keys (`is_addressable_object_path`) are excluded. The
  process backend delegates to its in-process `inner`.
- **Invariant.** For an object whose policy has no `list` ([ADR-0228](0228-a-separate-list-permission.md)), the listing
  includes a path only when the caller's ACL-filtered read of it is
  non-empty (an empty object is listed for its owner, ADR-0030); `properties` is that map's size.
  **The listing is a subset of what `GET /act/<obj>` would reveal** — it can never name such an object, or
  count a property of any object, the caller couldn't read directly. A `list` can name one: its row then holds `path` alone.
- **Pagination.** Paginated per [AIP-158](https://google.aip.dev/158): `?pageSize` (default and hard
  max 1000, `MAX_PAGE_SIZE`) bounds per-request work — without a cap, an unauthenticated O(objects)
  scan is an asymmetric-cost DoS. `?pageToken` is an opaque token the server sealed ([ADR-0071](0071-verb-object-query.md),
  restact#291) and resumes after the position the previous page reached; the response
  carries `nextPageToken` when a further readable object exists, or when the page ended at an examination cap
  before the prefix was exhausted, and never truncates silently. Further narrowing is ADR-0038 (`filter`, `read_mask`) and the `prefix` parameter
  below.
- **Routing.** `GET /act` (the API root = the object collection). It does not overlap `/act/modules` or
  the `/act/{*path}` catch-all (which requires at least one segment). `/act/objects` was rejected: it
  would shadow an object literally named `objects`.
- **Access log.** With `RESTACT_ACCESS_LOG` set (off by default), data-plane and listing requests log
  one `access method=… path=… subject=… status=…` line to stderr — never object values. See below.

## Consequences

- **Security posture — anonymous enumerability.** On a host with no authentication configured and
  public-read undeclared properties, `GET /act` lets any caller enumerate every object that has
  readable data in one request. This is a *strict subset* of what the data plane already exposes
  anonymously; only the "must already know the path" obscurity is removed, which was never a
  security control. Operators who want non-enumerable storage MUST enable auth and non-public read
  ACLs (an authenticated host defaults to `strict` object binding, ADR-0113), and SHOULD rate-limit
  (`RESTACT_MAX_INFLIGHT`, a reverse proxy) before exposing `GET /act` to untrusted callers; the
  per-tenant quota meters writes/fuel, not this read.
- The frozen WIT contract is untouched — an HTTP/storage feature, not a guest capability.
- Advertised in discovery (`object-listing`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), specified in the Objects draft (§Object collection listing),
  gated in conformance (`OPT/OBJLIST-01`, `AUTHZ/OBJLIST-FILTER`).

## Access log

[ADR-0100](0100-observability-tracing-otlp.md) D10 governs the `access …` line.

**Escaping, unconditionally.** `path` and `subject` pass through `escape_field` before the line is
built, so one access event is exactly one stderr line and one field is exactly one token: every ASCII
control byte (tab included), the space and the backslash become a `\xNN` escape. A parser MAY split
the line on single ASCII spaces and read each field at its first occurrence. `path` comes from the
**matched route parameter**, never from `req.uri()` — an invariant to preserve. The grammar
`access method=… path=… subject=… status=…` is fixed.

**Scope.** `RESTACT_ACCESS_LOG` covers every emitting site: the bare-object data plane, the
`?meta=…` facet read, the accessor-dispatch exit, the `GET /act` listing, the SSE subscribe arm (a
synthetic `method=GET-SSE`), registration create and delete, the sub-token mint (at `/tokens/sub`,
without the `/act` prefix), the grant and token routes (`/act/tokens/grants`, `/act/tokens/exchange`,
grant redeem) and the MCP facet (synthetic method `MCP`). The authoritative list is the operator
row in [`docs/configuration.md`](../../docs/configuration.md). `RESTACT_ACCESS_LOG_INVOCATIONS` (default off, inert unless
`RESTACT_ACCESS_LOG` is on) extends the same line to verb invocations, one line per invocation, with
`path` including the `:verb` suffix and no new field. It is a second switch rather than a widening
because this line's volume is deployed behaviour. The line never logs object values and remains the
unsampled record of record: ADR-0100's metric route labels fold into an overflow series past their
cardinality limit, and this line does not.

## A `prefix` on the listing (feature `object-listing-prefix`, restact#456)

restact#456 is the first of three options for a downstream consumer that pages through one subtree of the
store. It builds on sealed page tokens (restact#291, [ADR-0071](0071-verb-object-query.md)) and on
byte-order paging on PostgreSQL (restact#378, L7). Feature token: `object-listing-prefix`. A prefix must end
in `/` (L2); the standard changes are L11.

### Context

Without the parameter, `GET /act` cannot be narrowed to a subtree, so a client has to walk the whole listing.
Seeking into it with a hand-built `pageToken` is not possible: a sealed token (restact#291) answers
`400 invalid-input`, and the draft forbids building one (§Collections).

The shared core already took a prefix. `ExecCtx::query_objects` has a `prefix` argument, `object.query`
passes the verb's, and the sealed token's AAD binds it (ADR-0071, A3). On the HTTP side the parameter is a
validator and a feature token.

A client-side filter in the MCP `list_objects` tools would drop non-matching entries from the page
the host returned, so a caller would get sparse or empty pages and still walk the whole store
(`cli/docs/mcp/SPEC-GAPS.md` (j)).

The cost is real on PostgreSQL. Matching the prefix with `object_path LIKE $1`, ordered by
`object_path` in the database collation, is expensive: restact#378 records that `LIKE $1` loses the
`object_attrs_path_pattern` index under generic plans, which sqlx's cached statements reach after five
executions, and that in `en_US` and ICU databases even custom plans walk the primary key: about 200k rows
read. Without the parameter only a deployer whose verb holds the `object` grant could choose the prefix. The
parameter gives the choice to every caller, anonymous ones included on a read-open host.

### Decisions

**L1. Token `object-listing-prefix`, advertised unconditionally.** It names one observable
behaviour: `GET /act` honours `prefix`. It is not folded into `object-query`, because hosts have
advertised that token since ADR-0038 while ignoring `prefix`, and a client could not tell them apart
(registry rules: one token per independently observable behaviour, and a token is never redefined).
There is no runtime switch, as there is none for `object-query`: a prefixed listing is a subset of
the unprefixed one under the same caps (L6), so turning it off would only send clients back to
walking the whole store. The standard's off-switch is the absent token (L8).

**L2. A string prefix that ends in `/`.** `GET /act?prefix=P` lists the objects the unprefixed
listing would list whose path begins with P. P is empty or ends in `/`; any other value is
`400 invalid-input` (L4). An empty or absent `prefix` is the whole listing, and the two are the same
request for token purposes (both bind `""`).
- Decoding and comparison. P is the parameter's form-urlencoded value
  (`application/x-www-form-urlencoded`, which is how axum's `Query` decodes it and how reqwest's
  `.query()` encodes it), so `+` decodes to a space and `%2B` to a literal `+`. P is then compared
  with each path code point by code point: case-sensitive, no Unicode normalisation, no further
  decoding.
- What it selects. `ws/7/` selects every path below `ws/7` at any depth, and not `ws/7` itself, which
  a client reads with `GET /act/ws/7`.
- It is still a plain string prefix. On a P that ends in `/`, a string match and a whole-segment
  match select the same rows, so `Store::query`, the token's `lp(prefix)` AAD field (ADR-0071 A3) and
  `obj.query` keep one meaning, and no store needs segment logic. The `/` rule is the one check
  `object_list::prefix_refusal`, which every caller of the listing and query planes gets.
- Why `/` is required: a timing channel. Each unreadable row in range costs the host a store read
  and an ACL evaluation (`read_object_from_attrs`) before it is dropped, so the time an empty page
  takes grows with the number of unreadable rows the prefix covers. With any string allowed, an
  anonymous caller on a read-open host could send `vault/a`, `vault/b` and so on, extend whichever
  came back slow, and spell out the names of paths it cannot read one character at a time, in about
  (alphabet size × name length) requests per name. With `/` required, each probe tests one whole
  guessed segment name: a dictionary attack, not extraction. Residual risk states what that still
  reveals.
- `obj.query` refuses the same prefixes the listing does, so it offers no finer probe than the listing
  (see "`obj.query` refuses the prefixes the listing refuses" below). Probing through it needs a verb that holds the `object`
  grant: a deployer's choice, not a surface every host exposes. Under auth an anonymous caller cannot deploy
  (M3); with no auth configured anyone can, which Residual risk covers.

**L3. No path-scoped listing route.** `GET /act/<prefix>/` would overload the data-plane path, where
a trailing `/` is already `400 invalid-input` and accessor dispatch (ADR-0037) answers `GET` with a
bound `:list` verb. `GET /act/<parent>/children` would shadow an object of that name, as
`/act/objects` would have. A `:list` accessor stays app-defined and `obj.query` the verb-tier twin.

**L4. Validation, in `list_objects_op`.** A non-empty prefix is refused with `400 invalid-input`
when:
- it does not end in `/` (`a`, `ws/7`): the L2 rule;
- no listable path can begin with it, that is, `is_addressable_object_path` rejects it once its
  trailing `/` is removed: it begins with `/` (`/` alone included), contains an empty segment
  (`a//`, `a//b/`), or has a segment beginning with `@` (`@x/`, `a/@/`, `a/@x/`);
- it contains U+0000, which PostgreSQL text cannot hold. Without that check the request would be a
  store error on PostgreSQL and a normal page on Mem and Fs.

The second refusal also keeps the scan cap honest, and must never be relaxed. The row loop in
`ExecCtx::query_objects_capped` skips a non-addressable row before it counts toward
`MAX_QUERY_SCAN` (the `is_addressable_object_path` check comes before `scanned += 1`). Every row a
prefix like `@shared/` reaches is non-addressable, so such a request would read the whole range
without the cap ever firing. `obj.query` refuses such a prefix with the same check.

Nothing else is checked:
- No length cap on the prefix. The host caps a stored object path at 1024 bytes, but a prefix is not a
  stored path, matching is linear
  in the prefix, the token's size does not depend on it (the prefix is AAD, not plaintext), and the
  URI limit bounds it. A cap would be a number with no store rule behind it.
- Other control characters, `:` and spaces are accepted. A stored object's path can hold them, and the
  listing returns it, so its owner can ask for it. Which characters a new path may hold is ADR-0234's.
  The prefix is never logged or echoed (L6).

There are two fixed problem details, one for a missing trailing `/` and one for a prefix no path can
begin with, and neither contains the value. Check order: authenticate, refuse a sub-token (`403`),
parse `filter` (`400 invalid-filter`), check `prefix` (`400 invalid-input`), open the token (`400
invalid-input`, ADR-0071 A5). The refusals make the likely client mistakes visible: a leading `/`
copied from a URL would otherwise return an empty listing that reads as "no data".

**L5. The token is bound to its prefix.** Nothing new is built. The AAD's `lp(prefix)` field (ADR-0071
A3) carries the request's prefix instead of `""`. A `pageToken` issued under one prefix and presented
with another, or with none, fails to open and gets the one `400 invalid-input`. `pageSize` and
`read_mask` stay unbound and may change between pages. The token is new and no older host carries it,
so the draft makes this refusal a MUST for a host that advertises it, and a client can rely on a
token never re-scoping a walk.

**L6. Authority and caps are unchanged, and the prefix is never logged.** The prefix only narrows the
range handed to the existing loop in `ExecCtx::query_objects_capped`. Every row is still read through
the presenting principal's ACL (`read_object_from_attrs`, the owner-empty rule, the filter on the
readable map). `MAX_QUERY_SCAN` (10 000 candidates per request) and `MAX_PAGE_SIZE` (1000) apply,
and a capped scan still returns an empty page with a token (ADR-0071 A6). A sub-token is
still refused at `sub_tokens::deny_unscoped` before any parameter is read: ADR-0092 gives a v1
sub-token a direct read of an in-scope object and nothing more, and listing its subtree would widen
that. The access log keeps `path=/act`, and the prefix gets no span attribute. The loop's two
diagnostics, `store_error` (a failed store read) and `scan_cap_hit` (a capped scan), never print the
prefix; they name the plane (listing or query). Both are reachable by
callers, the second on demand by anyone who aims a prefix at 10 000 unreadable rows, and the prefix
is caller-chosen text that says what the caller was looking for. That covers `obj.query` too,
whose prefix may carry its caller's input. A log-capture test over a fault-injecting store pins that
a marker prefix reaches neither line.

**L7. Stores and backends.** Both executor backends run the listing in the parent (the process
backend delegates `query_objects` to `inner`), so they agree by construction. Mem and Fs already
serve a prefix as a range over their sorted path index (`query_over_index`): start at the first path
not less than P, stop at the first that does not start with P, O(range + page) attribute reads. Fs
clones its in-memory index. PostgreSQL uses a byte range (restact#378):
- The prefix becomes a byte range: `object_path ~>=~ $lo AND object_path ~<~ $hi`, where `$hi` is P
  with its last character replaced by the next Unicode scalar value (trailing U+10FFFF characters are
  dropped first, and with nothing left there is no upper bound). For a listing prefix that is P with
  its final `/` replaced by `0`; `obj.query` needs the general rule. In UTF-8, code-point order is
  byte order, so the range holds exactly the paths that start with P and needs no `LIKE` recheck.
  Memo A measured that this form keeps an `Index Cond` on `object_attrs_path_pattern` under generic
  plans on PostgreSQL 16, 17 and 18, in libc, ICU and C databases. An empty prefix adds no predicate.
- Path order becomes byte order: `ORDER BY object_path USING ~<~` (`~>~` descending), with the
  keyset `object_path ~>~ $c` (`~<~` descending). The `text_pattern_ops` index supplies that order,
  so a page reads O(page) index entries.
- Property order compares bytewise too: `ORDER BY coalesce(attrs->>$k, '') USING ~<~, object_path
  USING ~<~`, keyset `(ov ~>~ $cv OR (ov = $cv AND object_path ~>~ $cp))`. Equality under a
  deterministic collation is byte equality. Property order stays the O(prefix) case ADR-0071
  documents.
- `PgStore::list_objects` orders bytewise as well.
- If the planner does not use the index for `ORDER BY … USING ~<~` (the EXPLAIN test decides), the
  fallback is `COLLATE "C"` ordering and ranges over a new index
  `object_attrs_path_c ON object_attrs (object_path COLLATE "C")` in a new migration. Memo A
  measured that a `COLLATE "C"` range needs that index; the primary key does not serve it.

PostgreSQL page order is therefore byte order, not the database collation, for `GET /act` and for
`obj.query`, and matches Mem and Fs, the parity ADR-0053 and ADR-0071 claim.

**L8. Discovery and the absent host.** A host that does not advertise `object-listing-prefix` may
ignore `prefix`, as a host without `object-query` may ignore `filter`, so a client MUST NOT send it
unless the token is advertised. That is the draft rule. A client that needs a subtree on such a host
pages the whole listing and filters, which is what restact-mcp does there (L10). The reference host
advertises the token wherever it advertises `object-listing`.

**L9. OpenAPI.** `openapi_doc.rs` needs no change: it generates operations only for deployed verbs,
the data plane is documented only by an operator's base document (ADR-0055), and the token reaches
`x-restact.features` through `service_config_json`. The worked base documents under
`openapi/examples/` stay as they are; YAML golden fixtures in `host/tests` and `mcp/tests` pin them.

**L10. MCP.** Both MCP `list_objects` tools keep the contract they document, a plain string prefix
(`"library/book"` still means paths that start with `library/book`), and narrow server-side as far
as L2 allows. The tool splits the prefix after its last `/`. The head, through that `/` and possibly
empty, goes to the host as `prefix=`; a non-empty tail is matched by the tool over the page the host
returns. A prefix that ends in `/` therefore gets full
pages, and only a tail can make a page sparse; the tool descriptions say to end the prefix with `/`.
The tail match runs over rows the host has already ACL-filtered, so an unreadable row costs it
nothing and it reopens no timing channel. A head the host refuses (`/a/`, `a//`) comes back as a
tool error carrying the host's problem. A page token is bound to the head, so a caller continues a
walk by repeating the same prefix.
- The host facet passes the head into `list_objects_op` and keeps `filter_by_prefix` for the tail
  only.
- restact-mcp also talks to other hosts. When the head is non-empty it discovers first. On a host
  advertising `object-listing-prefix` it sends the head as `prefix=` (form-encoded by the query
  builder, like `pageToken`) and filters bridge-side only by the tail. Elsewhere it sends no
  `prefix=` and filters by the whole prefix. The rows are the same either way. restact-mcp keeps its
  stricter `route::data_path` check on the argument.

**L11. Standard surfaces.** No `wit/` change. The Objects draft has a paragraph in §Object collection listing
and a Security Considerations item, and the feature-tokens registry has the `object-listing-prefix` row. The
x-restact schema's `featureToken` enum has `object-listing-prefix`: spike-smoke validates live discovery
against it (`openapi/scripts/check_discovery.py`), so the host cannot advertise the token without it.

### Alternatives considered

- **Any string prefix**, with no `/` rule (`ws/1` matching `ws/1`, `ws/1/a` and `ws/10`). Lost to
  the timing channel in L2: it lets an anonymous caller extract unreadable names one character at a
  time. It would have kept the HTTP parameter identical to `obj.query`'s; the MCP tools keep that
  contract by splitting the prefix (L10).
- **Segment-aware matching of an unterminated prefix** (`ws/1` meaning the subtree of `ws/1`, root
  included). Lost: it gives the AAD's prefix field a second meaning and puts segment logic in every
  store, where the `/` rule gets the same subtree with a plain string compare. Segment boundaries
  carry authority only where access is granted (a sub-token's scope, ADR-0092), and the listing
  prefix grants none (L6).
- **Hide the per-row cost instead** (pad every page to its worst-case time, or add a delay per
  dropped row). Lost: it makes every caller pay the worst case, depends on store and load, and a
  timing defence that holds across Mem, Fs and PostgreSQL could not be tested.
- **Refuse an unterminated prefix in the MCP tools too.** Lost: both tools document a string prefix
  (`"library/book"`) and agents use it. The head-and-tail split keeps that contract without
  reopening the timing channel, because the tail is matched over readable rows only (L10).
- **Fold into `object-query`.** Lost: hosts advertising it since ADR-0038 would silently ignore
  `prefix` (L1).
- **A path-scoped route** (`GET /act/<prefix>/`, `/act/<parent>/children`). Lost to routing collisions
  (L3).
- **Answer an unlistable prefix with an empty page.** Lost on the HTTP plane: the common mistake, a
  leading `/`, would look like an empty store. `obj.query` refuses the same
  prefixes (below).
- **Refuse every control character in a prefix.** Lost: a stored path can hold them (ADR-0234 refuses
  them only in a new one), the data plane reads them, and the prefix is neither logged nor echoed, so the
  refusal would close no injection surface and would only make such paths unlistable by prefix. Only
  U+0000, which PostgreSQL cannot store, is refused.
- **Leave PostgreSQL on `LIKE $1` and fix restact#378 later.** Lost: with the parameter public, a
  prefix late in collation order makes each anonymous request walk the table. The scan cap does not
  bound that, because it counts the candidates the ACL loop sees, not the rows the database discards.
- **`COLLATE "C"` as the primary fix.** Kept as the fallback (L7). It needs a new index and a
  migration, where the pattern operators reuse the index migration 0003 already builds.
- **A seek parameter** (`startAt=<path>`) that keeps the old seek-and-read-on behaviour. Lost: it
  brings back a client-chosen scan position, which restact#291 removed, and the consumers' own
  `startsWith` filters show they want the subtree. Call sites that read past the subtree are reviewed
  downstream.
- **The other two downstream options** (a sidecar-deployed `obj.query` verb; walk and filter
  client-side). Not chosen: the first makes the sidecar deploy and version a verb to read a listing,
  and the second is O(store) per call and truncates silently at the sidecar's page limit.
- **Let a sub-token list inside its scope.** Lost: it widens ADR-0092's v1 sub-token authority, which
  is a direct read only. That needs its own decision.
- **A length cap** (L4) **or a runtime switch** (L1). Lost.

### Consequences

- `GET /act?prefix=ws/7/` costs O(subtree) on every store, where a client without the
  parameter pages the whole store. The downstream sidecar needs no built tokens. A client that wants `ws/7`
  and its subtree lists `prefix=ws/7/` and reads `ws/7` directly.
- PostgreSQL listing and `obj.query` pages come back in byte order, as on Mem and Fs, with no `LIKE`
  predicate.
- The draft (a paragraph and a Security Considerations item), the feature-tokens registry and the
  schema's `featureToken` enum carry the parameter (L11).
- The query loop's `store_error` and `scan_cap_hit` lines do not carry the prefix, for the listing
  and for `obj.query` (L6).
- Conformance gains `OPT/OBJLIST-PREFIX-01` and `AUTHZ/OBJLIST-PREFIX`, both gated on
  `object-listing-prefix`. Their page-token sub-checks run only when the host returns a
  `nextPageToken`, because pagination itself is optional.
- Both MCP `list_objects` tools narrow server-side where they can, and their descriptions stop
  warning of sparse pages for a prefix that ends in `/`.

### Channel reach (consumer ADR-0052)

HTTP API: the new parameter and its two `400`s, and byte order on PostgreSQL. Host MCP facet:
`list_objects` sends the prefix's head to the server, matches a tail locally, and returns the host's
refusal as a tool error. restact-mcp bridge: the same split where the token is advertised, the
bridge-side filter elsewhere, the same rows either way. `plugins/` skills: the `restact-data-plane`
listing cheat-sheet (`references/listing-and-sse.md`) and its `SKILL.md` gain the parameter, the
trailing-`/` rule and the gating rule; `docs/http-api.md` is their canonical source, so
`plugins/tools/sources.lock` is re-blessed. Verb tier: unchanged except PostgreSQL order (L7) and the
diagnostics (L6). JS and Python runners: unchanged.

### Residual risk

- **Whole-segment probing.** The `/` rule narrows the timing channel to whole segments; it does not
  close it. A caller who guesses a full segment path such as `vault/alice/` can time that request
  against one it knows to be empty and learn whether unreadable rows sit below `vault/alice`, and
  roughly how many. It learns nothing about a name it does not guess, and it cannot test a leaf:
  `vault/alice/` never matches `vault/alice` itself, so an object with no children shows up only in
  its parent's total. Common names (users, tenants, dates) stay open to a dictionary attack at one
  request per guess, for anyone who can read the listing.
- **The count residual holds per segment.** ADR-0071's A6 still applies under a prefix: an empty
  page that carries a token says "at least 10 000 candidates you cannot read under this prefix", and
  repeated paging counts them to within 10 000.
- **The verb tier gets no finer probe.** `obj.query` refuses the prefixes the listing refuses (below), so a
  verb with the `object` grant probes at the same whole-segment granularity. With no auth configured anyone
  may deploy and list (M3). A host that exposes the listing to untrusted callers enables auth, non-public read
  ACLs and rate limiting.
- With `filter`, a prefix narrows the probe further; the filter matches readable values only.
- On Mem and Fs, a path that contains U+0000 cannot be reached by a prefix that includes the NUL,
  only under a shorter prefix.
- A token from an unprefixed walk is refused if the client adds `prefix` part-way through; the client
  restarts the walk. restact-mcp can hit this once, when a host gains the token between two calls.

### References

ADR-0023, ADR-0037, ADR-0038, ADR-0052, ADR-0053, ADR-0055, ADR-0071 (restact#291),
ADR-0092; Objects draft §Object collection listing; draft §Collections, Security Considerations; restact#291,
restact#378, restact#380, restact#456, restact#458; restact-mcp `mcp/SPEC-GAPS.md` (j).

## `obj.query` refuses the prefixes the listing refuses (restactd#2202)

A verb's `object.query` and the native `query` capability fail the invocation with `invalid-input` on a
prefix `GET /act` refuses, before any read, instead of answering an empty page. A verb without the `object`
grant still gets an empty page. Details: [ADR-0071](0071-verb-object-query.md).

## Every listing-plane caller is checked (restactd#2238)

The prefix check sits in the shared query core, so every caller of the listing plane gets it, not only the
`GET /act` handler: an embedder's custom route calling `RouteExecutor::query_objects` included. A route that
forwards a client prefix gets `PageTokenError::PrefixRefused` before any read, with the listing's own text and
never the prefix, and maps it to its own status. Host-chosen prefixes (the demo's `""`) are inside the grammar.

## A new object's path has at most 32 segments (restactd#2334)

Creating an object whose path has more than 32 segments is refused
`400` `invalid-input` by every way of creating one, before the ancestor and policy walks, which read one
level per segment. Only creation is limited: an object stored deeper stays usable. Rows that are not
objects (a shared property's, the host's own) are not held to it.

## What a listing page holds (restactd#2360)

- **A page may be short.** Besides `pageSize` and the two examination caps, a page ends when the values it
  returns pass 64 MiB ([ADR-0071](0071-verb-object-query.md)). It then has fewer
  entries than `pageSize` and a `nextPageToken`. `nextPageToken` alone says whether more objects follow.
- **It holds what it returns.** For each entry the host keeps the path, the number of readable properties and
  the values `readMask` names. A listing without `readMask` keeps no values, so only the row counts end its
  pages. `properties` and `values` are unaffected, inherited values and defaults included.
- **It stops with its request.** When the request's deadline passes, the client gets `504` `timeout` and the
  scan ends.
- **It tells nothing about the rest.** Where a page ends, and how long its token is, does not depend on the size
  of an object or an ancestor the caller may not read. A page that ends at an examination cap still shows that
  many objects were examined.
- The `/mcp` listing shares all of this. Embedders keep `query_objects` with full readable maps, bounded in the
  same way.
