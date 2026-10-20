---
status: accepted
summary: >-
  `GET /v1` lists the caller's readable objects, `{objects:[{path, properties}]}`, behind feature
  `object-listing`. It runs on the ordered `Executor::query_objects` primitive with an ACL filter (so
  listing is a subset of what `GET /v1/<obj>` reveals) and keyset pagination (`pageSize` max 1000,
  sealed `pageToken`). Feature `object-listing-prefix` adds `?prefix=`, a string prefix (restact#456).
---
# ADR-0028 — Object collection listing (`GET /v1`)

## Context

The object data plane ([ADR-0023](0023-object-data-capability.md)) lets a client read and write a
bare object's stored representation (`GET`/`PUT /v1/<obj>`), but a caller had to already know an
object's path: nothing enumerated the objects that have data. A build-and-test loop (seed an object,
read it back, see what exists) needs enumeration.

Two constraints shape it:

1. **`FsStore` can't recover paths from disk.** Object state lives at
   `state/<sha256(object_path)>.json` and the file holds only the attribute map, so the path is
   unrecoverable by scanning the directory.
2. **The threat model is untrusted callers.** A listing must not become a way to discover objects —
   or property counts — a caller could not already read directly.

## Decision

Add an OPTIONAL, discovery-gated **object collection listing**: `GET /v1` returns
`{ "objects": [ { "path", "properties" }, … ] }`, advertised by the `object-listing` feature token.

- **Store seam.** The store keeps an object-path index: `MemStore` uses its attribute-map keys;
  `FsStore` keeps an `objects.json` index (mirroring `deployments.json`) that is **authoritative on
  disk** — read fresh, and read-merge-written for a not-yet-seen path, with a per-process
  "definitely-indexed" cache only to skip repeat I/O. This matters under process isolation: an
  isolation worker has its own `FsStore`, so an in-memory authority would make the parent's `GET /v1`
  miss objects a worker created. A corrupt `objects.json` degrades to an empty index with a warning;
  the data under `state/` is intact. Object `DELETE` ([ADR-0030](0030-object-binding-modes.md)) prunes
  the index via `delete_attrs`.
- **Executor seam.** `GET /v1` runs on `Executor::query_objects` (the ordered, keyset-cursor `query`
  primitive of [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md), which rebased this
  implementation behavior-preservingly), which adds the ACL filter over the store's raw keys. Objects written before `objects.json` existed are not listed until rewritten (there is no
  backfill). The
  `@` namespace and other non-addressable keys (`is_addressable_object_path`) are excluded. The
  process backend delegates to its in-process `inner`.
- **Invariant.** The listing includes a path only when the caller's ACL-filtered read of it is
  non-empty (an empty object is listed for its owner, ADR-0030); `properties` is that map's size.
  **The listing is a subset of what `GET /v1/<obj>` would reveal** — it can never name an object, or
  count a property, the caller couldn't read directly.
- **Pagination.** Paginated per [AIP-158](https://google.aip.dev/158): `?pageSize` (default and hard
  max 1000, `MAX_PAGE_SIZE`) bounds per-request work — without a cap, an unauthenticated O(objects)
  scan is an asymmetric-cost DoS. `?pageToken` is an opaque token the server sealed ([ADR-0071](0071-verb-object-query.md),
  restact#291 amendment) and resumes after the position the previous page reached; the response
  carries `nextPageToken` **only** when a further readable object exists — never a silent
  truncation. Further narrowing is ADR-0038 (`filter`, `read_mask`) and this ADR's restact#456
  amendment (`prefix`).
- **Routing.** `GET /v1` (the API root = the object collection). It does not overlap `/v1/modules` or
  the `/v1/{*path}` catch-all (which requires at least one segment). `/v1/objects` was rejected: it
  would shadow an object literally named `objects`.
- **Access log.** With `RESTACT_ACCESS_LOG` set (off by default), data-plane and listing requests log
  one `access method=… path=… subject=… status=…` line to stderr — never object values. See below.

## Consequences

- **Security posture — anonymous enumerability.** On a host with no authentication configured and
  public-read undeclared properties, `GET /v1` lets any caller enumerate every object that has
  readable data in one request. This is a *strict subset* of what the data plane already exposes
  anonymously; only the "must already know the path" obscurity is removed, which was never a
  security control. Operators who want non-enumerable storage MUST enable auth and non-public read
  ACLs (an authenticated host defaults to `strict` object binding, ADR-0113), and SHOULD rate-limit
  (`RESTACT_MAX_INFLIGHT`, a reverse proxy) before exposing `GET /v1` to untrusted callers; the
  per-tenant quota meters writes/fuel, not this read.
- A rare cross-process interleave of two first-writes can drop one from the index; it self-heals on
  that path's next write.
- The frozen WIT contract is untouched — an HTTP/storage feature, not a guest capability.
- Advertised in discovery (`object-listing`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), specified in the draft (§Object collection listing),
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
`?meta=…` facet read, the accessor-dispatch exit, the `GET /v1` listing, the SSE subscribe arm (a
synthetic `method=GET-SSE`), registration create and delete, the sub-token mint (at `/tokens/sub`,
without the `/v1` prefix), the grant and token routes (`/v1/tokens/grants`, `/tokens/exchange`,
grant redeem) and the MCP facet (synthetic method `MCP`). The authoritative list is the operator
row in [`docs/configuration.md`](../../docs/configuration.md). `RESTACT_ACCESS_LOG_INVOCATIONS` (default off, inert unless
`RESTACT_ACCESS_LOG` is on) extends the same line to verb invocations, one line per invocation, with
`path` including the `:verb` suffix and no new field. It is a second switch rather than a widening
because this line's volume is deployed behaviour. The line never logs object values and remains the
unsampled record of record: ADR-0100's metric route labels fold into an overflow series past their
cardinality limit, and this line does not.

## Amendment (2026-10-19, restact#456): a `prefix` on the listing (feature `object-listing-prefix`)

Driven by restact#456, which Chris approved on 2026-10-19 as option 1 of stackumi/stackumi#690. It
builds on restact#291 (sealed page tokens, [ADR-0071](0071-verb-object-query.md)'s amendment of the
same date) and takes in the PostgreSQL fix for restact#378 as a prerequisite. New feature token:
`object-listing-prefix`. The draft gains one paragraph in §Object collection listing, the
feature-tokens registry one row, and the x-restact schema's `featureToken` enum one entry (L11).

### Context

`GET /v1` cannot be narrowed to a subtree. A client that wants the objects under `ws/7/` walks the
whole listing or seeks into it. The stackumi sidecar seeks: `queryTailPaged`
(`agent/src/hostWriter.ts`) and several ledgers and scripts send `pageToken=<the prefix without its
trailing slash>` and keep the entries that start with the prefix. restact#291 seals the token and
refuses one the server did not issue, so each of those seeks now answers `400 invalid-input`. The
draft already forbade building a token (§Collections).

The shared core already takes a prefix. `ExecCtx::query_objects` has a `prefix` argument:
`object.query` passes the verb's, and `list_objects_op` passes `""`. The sealed token's AAD already
binds it (ADR-0071 amendment, A3). On the HTTP side this is a parameter, a validator and a feature
token.

Both MCP surfaces fake it today. verbsmith's `list_objects` (`filter_objects_by_prefix` in
`mcp/src/tools.rs`) and the host facet's (`filter_by_prefix` in `host/src/mcp_facet.rs`) take a
`prefix` and drop non-matching entries from the page the host returned. A caller gets sparse or
empty pages and still walks the whole store (verbsmith `mcp/SPEC-GAPS.md` (j)).

The cost shows on PostgreSQL. `PgStore::query` matches the prefix with `object_path LIKE $1` and
orders by `object_path` in the database collation. restact#378, from research memo A
(`spec/decisions/board/research-memo-A.md`), measured that `LIKE $1` loses the
`object_attrs_path_pattern` index under generic plans, which sqlx's cached statements reach after
five executions, and that in `en_US` and ICU databases even custom plans walk the primary key: about
200k rows read to return 51. Until now only a deployer whose verb holds the `object` grant could
choose the prefix. This amendment gives the choice to every caller, anonymous ones included on a
read-open host.

### Decisions

**L1. Token `object-listing-prefix`, advertised unconditionally.** It names one observable
behaviour: `GET /v1` honours `prefix`. It is not folded into `object-query`, because hosts have
advertised that token since ADR-0038 while ignoring `prefix`, and a client could not tell them apart
(registry rules: one token per independently observable behaviour, and a token is never redefined).
The name follows the base-plus-refinement pattern of `object-policy-read` and
`object-policy-inheritance`. There is no runtime switch, as there is none for `object-query`: a
prefixed listing is a subset of the unprefixed one and costs no more under the same caps (L6), so
turning it off would only send clients back to walking the whole store. The standard's off-switch is
the absent token (L8).

**L2. A string prefix over the decoded path.** `GET /v1?prefix=P` lists the objects the unprefixed
listing would list whose path begins with the characters of P. Matching is exact and case-sensitive
with no normalisation. The only decoding is the query string's own percent-decoding, so a literal
`+` is sent as `%2B`, as in any query value. Matching is not segment-aware: `ws/1` matches `ws/1`,
`ws/1/a` and `ws/10`. A caller that wants one subtree ends the prefix with `/`; the trailing `/` is
allowed, not required. An empty or absent `prefix` is the whole listing, and the two are the same
request for token purposes (both bind `""`). Why a string prefix:
- It is what the shared core already means. `Store::query`, `obj.query` and the token's AAD treat
  the prefix as a string prefix. A second meaning on the HTTP plane would split one AAD field across
  two semantics.
- It is what every current caller does: verbsmith's interim filter, the host facet's, and the
  sidecar's `startsWith`.
- It expresses more. A segment-aware match is a string prefix ending in `/`, plus the subtree root
  if wanted, so a client can get it. The reverse does not hold.
- Segment boundaries stay where they carry authority. A sub-token's scope (ADR-0092,
  `sub_tokens::in_scope`) is segment-aware because it grants access; the listing prefix grants none
  (L6).

**L3. No path-scoped listing route.** The parameter is the only way to narrow. `GET /v1/<prefix>/`
would overload the data-plane path: a trailing `/` is already `400 invalid-input` there, and
accessor dispatch (ADR-0037) answers `GET` on an object with its `:list` verb when one is bound.
`GET /v1/<parent>/children` or similar would shadow an object of that name, which is why
`/v1/objects` lost in the original decision. A `:list` accessor stays app-defined and `obj.query`
stays the verb-tier twin.

**L4. Validation, in `list_objects_op`.** A non-empty prefix is refused with `400 invalid-input`
when no listable path can begin with it, that is, when `is_addressable_object_path` rejects it after
one trailing `/` is removed:
- it begins with `/` (`/` alone included);
- it contains an empty segment (`a//b`, `a//`);
- it has a segment beginning with `@` (`@x`, `a/@`, `a/@x/`).

It is also refused when it contains U+0000, which PostgreSQL text cannot hold. Without that check the
request would be a store error on PostgreSQL and a normal page on Mem and Fs. Nothing else is
checked:
- No length cap. The host caps path length nowhere, `obj.query` takes any prefix, matching is linear
  in the prefix, the token's size does not depend on it (the prefix is AAD, not plaintext), and the
  URI limit bounds it. A cap would be a number with no store rule behind it.
- Other control characters, `:` and spaces are accepted. `is_addressable_object_path` accepts them
  in paths that a verb or the data plane can write and the listing returns, and the prefix is never
  logged or echoed (L6).

The problem detail is fixed text and never contains the value. Check order: authenticate, refuse a
sub-token (`403`), parse `filter` (`400 invalid-filter`), check `prefix` (`400 invalid-input`), open
the token (`400 invalid-input`, ADR-0071 A5). The refusal makes the likely client mistake visible: a
leading `/` copied from a URL would otherwise return an empty listing that reads as "no data".

**L5. The token is bound to its prefix.** Nothing new is built. The AAD's `lp(prefix)` field (ADR-0071
A3) carries the request's prefix instead of `""`. A `pageToken` issued under one prefix and presented
with another, or with none, fails to open and gets the one `400 invalid-input`. `pageSize` and
`read_mask` stay unbound and may change between pages. The token is new and no older host carries it,
so the draft makes this refusal a MUST for a host that advertises it, and a client can rely on a
token never re-scoping a walk.

**L6. Authority, caps and logging are unchanged.** The prefix only narrows the range handed to the
existing loop in `ExecCtx::query_objects_capped`. Every row is still read through the presenting
principal's ACL (`read_object_from_attrs`, the owner-empty rule, the filter on the readable map).
`MAX_QUERY_SCAN` (10 000 candidates per request) and `MAX_PAGE_SIZE` (1000) apply as before, and a
capped scan still returns an empty page with a token (ADR-0071 A6). A sub-token is still refused at
`sub_tokens::deny_unscoped` before any parameter is read: ADR-0092 gives a v1 sub-token a direct read
of an in-scope object and nothing more, and listing its subtree would widen that. The access log
keeps `path=/v1`. The prefix is not logged and gets no span attribute: it is caller-chosen text that
can say what a caller is looking for.

**L7. Stores and backends.** Both executor backends run the listing in the parent (the process
backend delegates `query_objects` to `inner`), so they agree by construction. Mem and Fs already
serve a prefix as a range over their sorted path index (`query_over_index`): start at the first path
not less than P, stop at the first that does not start with P, O(range + page) attribute reads. Fs
clones its in-memory index, as today. PostgreSQL gets the restact#378 fix first, as its own change in
this program (`Closes #378`), landing before the parameter or with it:
- The prefix becomes a byte range: `object_path ~>=~ $lo AND object_path ~<~ $hi`, where `$hi` is P
  with its last character replaced by the next Unicode scalar value (trailing U+10FFFF characters are
  dropped first, and with nothing left there is no upper bound). In UTF-8, code-point order is byte
  order, so the range holds exactly the paths that start with P and needs no `LIKE` recheck. Memo A
  measured that this form keeps an `Index Cond` on `object_attrs_path_pattern` under generic plans
  on PostgreSQL 16, 17 and 18, in libc, ICU and C databases. An empty prefix adds no predicate.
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
  `object_attrs_path_c ON object_attrs (object_path COLLATE "C")` in migration `0008`. Memo A
  measured that a `COLLATE "C"` range needs that index; the primary key does not serve it.

PostgreSQL page order therefore changes from the database collation to byte order, for `GET /v1` and
for `obj.query`, and matches Mem and Fs, the parity ADR-0053 and ADR-0071 already claim. There are no
deployments to migrate, so there is no compatibility switch. A walk that straddles the upgrade may
skip or repeat rows, as any change of order would.

**L8. Discovery and the absent host.** A host that does not advertise `object-listing-prefix` may
ignore `prefix`, as a host without `object-query` may ignore `filter`, so a client MUST NOT send it
unless the token is advertised. That is the draft rule. A client that needs a subtree on such a host
pages the whole listing and filters, which is what verbsmith does there (L10). The reference host
advertises the token wherever it advertises `object-listing`.

**L9. OpenAPI.** `openapi_doc.rs` needs no change. It generates operations only for deployed verbs,
the data plane is documented only by an operator's base document (ADR-0055), and the token reaches
`x-restact.features` through `service_config_json`. The worked base documents
(`openapi/examples/library.openapi.yaml`, `docs.openapi.yaml`) are left as they are: they describe
what those example apps' clients send, and both are pinned by the YAML golden fixtures under
`host/tests/fixtures/yaml-golden/` and `mcp/tests/fixtures/yaml-golden/`.

**L10. MCP.** The host facet's `list_objects` passes `prefix` into `list_objects_op` and drops
`filter_by_prefix`. A bad prefix becomes a tool error carrying the host's problem, and the tool
description stops calling the filter bridge-side. verbsmith also talks to other hosts, so when
`prefix` is set it discovers first: on a host advertising `object-listing-prefix` it sends `prefix=`
(percent-encoded by the query builder, like `pageToken`) and does not filter; elsewhere it keeps
`filter_objects_by_prefix`. Both paths give the same string semantics, and verbsmith keeps its
stricter `route::data_path` check on the argument. `mcp/SPEC-GAPS.md` (j) becomes shipped.

**L11. Standard surfaces.** No `wit/` change. The draft gains one paragraph in §Object collection
listing and the registry the `object-listing-prefix` row (restact-specs branch `feat/list-prefix`).
The registry's `object-listing` row loses "under a prefix", which was never true. The x-restact
schema's `featureToken` enum needs one more entry: spike-smoke validates live discovery against it
(`openapi/scripts/check_discovery.py`), so the host cannot advertise the token without it. Every
token has taken the same one-line addition; it still needs Chris's approval.

### Alternatives considered

- **Segment-aware matching** (P names whole segments, so `ws/1` would not match `ws/10`). Lost: it
  gives the AAD's prefix field a second meaning beside `obj.query`'s, breaks parity with every current
  caller, and expresses less (L2).
- **Require a trailing `/`.** Lost: it forbids a legitimate string prefix and the subtree root, and
  gains nothing a client cannot get by appending `/`.
- **Fold into `object-query`.** Lost: hosts advertising it since ADR-0038 would silently ignore
  `prefix` (L1).
- **A path-scoped route** (`GET /v1/<prefix>/`, `/v1/<parent>/children`). Lost to routing collisions
  (L3).
- **Answer an unlistable prefix with an empty page**, as `obj.query` does. Lost on the HTTP plane:
  the common mistake, a leading `/`, would look like an empty store. `obj.query` keeps its empty page:
  a verb builds prefixes from data it holds (`obj.path() + "/"`), and turning that page into a trap
  would change shipped verb behaviour for no safety gain.
- **Refuse every control character.** Lost: paths can hold them, the data plane reads them, and the
  prefix is neither logged nor echoed, so the refusal would close no injection surface and would only
  make such paths unlistable by prefix. Only U+0000, which PostgreSQL cannot store, is refused.
- **A length cap.** Lost (L4).
- **Leave PostgreSQL on `LIKE $1` and fix restact#378 later.** Lost: with the parameter public, a
  prefix late in collation order makes each anonymous request walk the table. The scan cap does not
  bound that, because it counts the candidates the ACL loop sees, not the rows the database discards.
- **`COLLATE "C"` as the primary fix.** Kept as the fallback (L7). It needs a new index and a
  migration, where the pattern operators reuse the index migration 0003 already builds.
- **A seek parameter** (`startAt=<path>`) that keeps the old seek-and-read-on behaviour. Lost: it
  brings back a client-chosen scan position, which restact#291 removed, and the consumers' own
  `startsWith` filters show they want the subtree. Call sites that read past the subtree are reviewed
  in stackumi#690.
- **stackumi#690 options 2 and 3** (a sidecar-deployed `obj.query` verb; walk and filter
  client-side). Not chosen: the first makes the sidecar deploy and version a verb to read a listing,
  and the second is O(store) per call and truncates silently at the sidecar's page limit.
- **Let a sub-token list inside its scope.** Lost: it widens ADR-0092's v1 sub-token authority, which
  is a direct read only. That needs its own decision.
- **A runtime switch.** Lost (L1).

### Consequences

- `GET /v1?prefix=ws/7/` costs O(subtree) on every store, where a client used to page the whole
  store. The stackumi sidecar can stop building tokens (stackumi#690).
- PostgreSQL listing and `obj.query` pages come back in byte order, as on Mem and Fs. `like_prefix`
  and the `LIKE` predicate go away.
- The draft and the feature-tokens registry change (restact-specs `feat/list-prefix`), plus one
  schema enum line.
- Conformance gains `OPT/OBJLIST-PREFIX-01` and `AUTHZ/OBJLIST-PREFIX`, both gated on
  `object-listing-prefix`.
- verbsmith narrows server-side on hosts that support it, and its tool description stops warning of
  sparse pages there.

### Channel reach (consumer ADR-0052)

HTTP API: the new parameter and its `400`, and byte order on PostgreSQL. Host MCP facet:
`list_objects` passes the prefix through and returns the host's refusal as a tool error. verbsmith
bridge: server-side prefix where advertised, the bridge-side filter elsewhere, the same rows either
way. `plugins/` skills: the `restact-data-plane` listing cheat-sheet (`references/listing-and-sse.md`)
and its `SKILL.md` gain the parameter and the gating rule; `docs/http-api.md` is their canonical
source, so `plugins/tools/sources.lock` is re-blessed. Verb tier: unchanged except PostgreSQL order
(L7). JS and Python runners: unchanged.

### Residual risk

- ADR-0071's count residual (A6) becomes aimable. An empty page that carries a token says "at least
  10 000 candidates you cannot read under this prefix", and repeated paging counts them to within
  10 000. Timing gives the same at a finer grain: a prefix over many unreadable rows comes back empty
  more slowly. Both were already open to any caller able to deploy a verb with the `object` grant,
  through `obj.query`. This extends them to every caller, anonymous ones included where reads are
  open. The posture of this ADR's Consequences applies: a host that exposes the listing to untrusted
  callers enables auth and rate limiting.
- With `filter`, a prefix narrows the probe further. The filter still matches readable values only,
  so this adds no value oracle.
- On Mem and Fs, a path that contains U+0000 cannot be reached by a prefix that includes the NUL. It
  still lists under a shorter prefix.
- A token from an unprefixed walk is refused if the client adds `prefix` part-way through; the client
  restarts the walk. verbsmith can hit this once, when a host gains the token between two calls.

### References

ADR-0023, ADR-0037, ADR-0038, ADR-0052, ADR-0053, ADR-0055, ADR-0071 (restact#291 amendment),
ADR-0092; draft §Object collection listing, §Collections; restact#291, restact#378, restact#380,
restact#456; stackumi#690; verbsmith `mcp/SPEC-GAPS.md` (j); research memo A
(`spec/decisions/board/research-memo-A.md`).
