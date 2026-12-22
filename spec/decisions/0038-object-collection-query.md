---
status: accepted
summary: >-
  `GET /v1` accepts `filter=<key>=<value>` (AIP-160 minimal: single-property equality on a readable property)
  and `readMask=<a>,<b>` (AIP-161: project values into a `values` map), advertised as `object-query`. Both
  operate on the caller's ACL-filtered view, so listing stays a subset of what `GET /v1/<obj>` reveals.
---
# ADR-0038 — Object collection query (`filter=` + `read_mask=` on `GET /v1`)

## Context

The object collection listing ([ADR-0028](0028-object-collection-listing.md)) gives `GET /v1` an
enumeration of the caller's readable objects as `{ "objects": [ { "path", "properties" }, … ] }` —
path plus a property *count*, nothing more. That ADR anticipated a filtered variant
([AIP-160](https://google.aip.dev/160)).

The most common question an object-graph application asks — *"what objects are contained in room
`moo/7`?"* (objects whose `location == moo/7`) — had no answer. `GET /v1` returns no property
**values** and offers no **filter**, so a client would have to `GET /v1` then `GET /v1/<obj>` for
every path (N+1) and filter client-side, or maintain a central reverse index, which reintroduces
exactly the cross-object writes the per-object design exists to avoid.

[ADR-0011](0011-alignment-google-aip-jsonapi.md) already commits REST:ACT to Google AIP alignment,
including AIP-158 (pagination, ADR-0028), **AIP-160 (filtering)** and **AIP-161 (field masks)**. The
missing primitive is not new protocol surface — it completes an alignment the spec already states.

## Decision

Extend `GET /v1` with two OPTIONAL query parameters, advertised by the `object-query` feature token:

- **`filter=<key>=<value>` (AIP-160, minimal).** Keep only objects whose **readable** property `<key>`
  equals `<value>`. The grammar is deliberately the minimum useful subset: a single property equality
  (`location=moo/7`, `class=player`). Richer boolean/relational expressions are not offered at this
  surface; an expression containing one `=` is read as equality on the substring before the first
  `=`, which matches nothing, so callers get an empty (not wrong) result.
- **`read_mask=<a>,<b>,…` (AIP-161).** Project the named properties into a `values` map on each entry:
  `{ "path", "properties", "values": { "<a>": …, "<b>": … } }`. Without `read_mask` the response is
  byte-for-byte the ADR-0028 shape.

**Security is structural, by reuse.** Both refinements operate on the caller's ACL-filtered read of
each object — the *same* per-property read-ACL filter the data plane (`GET /v1/<obj>`) applies
(`query_objects` with predicate pushdown since ADR-0053). Therefore:

- The filter matches a property only if the caller may **read** it. A denied or absent property is
  not in the readable map, so `filter` is not an oracle for values the caller cannot already read.
- `read_mask` projects only keys present in the readable map; a masked-but-denied key is silently
  omitted.
- The invariant **listing ⊆ readable** (ADR-0028) is preserved: filter only *removes* objects and the
  projection only *re-exposes* already-readable values.

A malformed `filter` (no `=`, empty key) is a `400 invalid-filter` (RFC 9457 Problem Details), not a
silently-empty result. Pagination (AIP-158) is unchanged: the filter applies before the `pageSize`
cap, so a full page is `pageSize` *matching* objects and `nextPageToken` still means "more matching
readable objects exist".

The change is confined to `host/src/object_list.rs` (parse + apply) and `list_objects_handler`
(threads `filter` / `read_mask` from the query string). The frozen WIT contract is untouched: this is
an HTTP feature, not a guest capability (a verb reads objects with `shape` ADR-0033 / `query`
ADR-0071).

## Consequences

- **An object graph is navigable without a central index.** Room contents (`filter=location=moo/7`)
  or a roster (`filter=class=player`) are each a single ACL-filtered `GET /v1`, with `read_mask`
  returning the names to render — no N+1 fetches.
- **Cost.** The `pageSize` cap (≤1000) still bounds per-request work; an enumeration is no worse than
  the un-filtered listing.
- **Anonymous enumerability** carries over from ADR-0028: on a no-auth host, `filter`/`read_mask` let
  an unauthenticated caller query exactly the data they could already `GET /v1/<obj>`; operators who
  need non-enumerable storage MUST enable auth and non-public read ACLs.
- Advertised in discovery (`object-query`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), gated in conformance (`OPT/OBJQUERY-01`). A future ADR
  can adopt the full AIP-160 expression language behind the same feature token.

## Amendment (2026-12-21): the preferred spelling is `readMask`

The listing parameter is `readMask`, matching the AIP camelCase of [ADR-0011](0011-alignment-google-aip-jsonapi.md).
`read_mask`, as written above, is an accepted alias. A request carrying both with identical decoded values is
read as carrying one; with different decoded values it is `400 invalid-input` and neither wins.
The alias alone is accepted, so an intermediary that inspects the mask checks both spellings.
