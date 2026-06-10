# ADR-0038 — Object collection query (`filter=` + `read_mask=` on `GET /v1`)

- Status: accepted
- Date: 2026-06-04
- Note: renumbered from ADR-0029 when this branch merged into `main` (whose
  ADR-0029 is "resolution: most-specific match"). Orthogonal work; no design change.

## Context

The object collection listing ([ADR-0028](0028-object-collection-listing.md)) gave `GET /v1` an
enumeration of the caller's readable objects as `{ "objects": [ { "path", "properties" }, … ] }` —
path plus a property *count*, nothing more. That ADR explicitly anticipated this follow-on: *"A future
filtered variant ([AIP-160](https://google.aip.dev/160)) can narrow it further."*

The gap became load-bearing while building a world-building application on REST/ACT (a multiplayer
MOO, now maintained as a separate demo repo). To be idiomatic, each
MOO object (room, thing, exit, player) is a real REST/ACT object at `moo/{id}` with its own data and
ACLs, instead of the whole graph being stuffed into one central object's JSON-blob properties. But
the most common question an object-graph app asks — *"what objects are contained in room `moo/7`?"*
(i.e. which objects have `location == moo/7`) — had no answer:

1. A guest **verb cannot enumerate objects** at all; there is no listing capability in the frozen WIT
   world, only `object.get`/`set`/`get-at` on known paths.
2. `GET /v1` enumerates but returns no property **values** and offers no **filter**, so a client would
   have to `GET /v1` then `GET /v1/<obj>` for every path (N+1) and filter client-side, or the app
   would have to maintain a central reverse index — which reintroduces exactly the cross-object writes
   the per-object design exists to avoid.

[ADR-0011](0011-aip-and-problem-details-alignment.md) already commits REST/ACT to Google AIP
alignment, including AIP-158 (pagination, shipped in ADR-0028), **AIP-160 (filtering)**, and **AIP-161
(field masks)**. So the missing primitive is not new protocol surface — it is completing an alignment
the spec already states.

## Decision

Extend `GET /v1` with two OPTIONAL query parameters, advertised by a new `object-query` feature token:

- **`filter=<key>=<value>` (AIP-160, minimal).** Keep only objects whose **readable** property `<key>`
  equals `<value>`. The grammar implemented is deliberately the minimum useful subset: a single
  property equality. Richer boolean/relational/`AND`-`OR` filter expressions are **deferred** (see
  Consequences) — the demo needs only equality (`location=moo/7`, `class=player`).
- **`read_mask=<a>,<b>,…` (AIP-161).** Project the named properties into a `values` map on each entry:
  `{ "path", "properties", "values": { "<a>": …, "<b>": … } }`. Without `read_mask` the response is
  byte-for-byte the ADR-0028 shape (`{ "path", "properties" }`) — fully backward compatible.

**Security is structural, by reuse.** Both refinements operate on the map returned by the existing
`object_get(path, principal)` — the *same* per-property read-ACL filter the data plane (`GET /v1/<obj>`)
applies. Therefore:

- The filter matches against a property only if the caller may **read** it. A denied or absent
  property is simply not in the readable map, so it never matches — `filter` is not an oracle for
  values the caller cannot already read.
- `read_mask` projects only keys present in the readable map; a masked-but-denied key is silently
  omitted, so the projection can never surface a value `GET /v1/<obj>` would withhold.
- The pre-existing invariant **listing ⊆ readable** (ADR-0028) is preserved unchanged; filter only
  *removes* objects, and the projection only *re-exposes* already-readable values.

A malformed `filter` (no `=`, empty key) is a `400 invalid-filter` (RFC 9457 Problem Details) rather
than a silently-empty result. Pagination (AIP-158) is unchanged: the filter is applied before the
`pageSize` cap, so a full page is `pageSize` *matching* objects and `nextPageToken` still means "more
matching readable objects exist".

The change is confined to `host/src/object_list.rs` (parse + apply) and the `GET /v1` handler in
`host/src/main.rs` (thread `filter` / `read_mask` from the query string). No `Store` or `Executor`
seam changes were needed — `object_get` already returns the values. The frozen WIT contract is
untouched: this is an HTTP feature, not a guest capability.

## Consequences

- **The per-object MOO design becomes navigable without a central index.** Room contents
  (`filter=location=moo/7`), a player's inventory (`filter=location=moo/<player>`), and the online
  roster (`filter=class=player`) are each a single ACL-filtered `GET /v1`, with `read_mask` returning
  the names to render — no N+1 fetches, no reverse-index object to keep cross-object-write-free.
- **Deferred: a real filter grammar.** Only single-property equality is implemented. Inequality,
  substring, conjunction, and numeric comparison are out of scope (tracked in `DEFERRED.md`). This is
  honest minimalism, not a hidden cap: an unrecognized richer expression that happens to contain one
  `=` is interpreted as equality on the substring before the first `=`, which will simply match
  nothing — callers get an empty (not wrong) result. A future ADR can adopt the full AIP-160
  expression language behind the same feature token.
- **Cost.** Filtering and projection add no I/O over ADR-0028 — they consume the `object_get` result
  that was already computed per object. The `pageSize` cap (≤1000) still bounds per-request work; an
  asymmetric-cost enumeration is no worse than the un-filtered listing.
- **Anonymous enumerability** carries over unchanged from ADR-0028: under the default anonymous,
  public-read posture, `filter`/`read_mask` let an unauthenticated caller query/project exactly the
  data they could already `GET /v1/<obj>` — operators who need non-enumerable storage MUST enable auth
  and non-public read ACLs (same guidance as ADR-0028).
- Advertised in discovery (`object-query`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), gated in the conformance suite (`OPT/OBJQUERY-01`), and
  exercised by the demo smoke/e2e suites.
