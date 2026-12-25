---
status: accepted
summary: >-
  REST:ACT is a compatible extension of Google AIP, inheriting its naming, masks, pagination and
  operations conventions in camelCase. Errors are RFC 9457, JSON:API is an optional representation,
  and system fields use a $ prefix.
---
# ADR-0011 — Align with Google AIP; RFC 9457 errors; optional JSON:API

## Context

The `:verb` syntax comes from Google's API Design Guide (AIP-136). We should determine whether
REST:ACT can be framed as a compatible *extension* of AIP, and what to adopt from JSON:API, rather
than reinventing resource naming, partial updates, pagination, concurrency, and error formats.

## Decision

**Position REST:ACT as a compatible extension of Google AIP.** AIP-136 only ever places a
colon-verb at the *end* of a path and is silent on what follows, so REST:ACT's recursive
`/obj:verb/prop:verb2` addressing is a **non-conflicting superset** — any AIP-136 endpoint is a
valid REST:ACT endpoint.

Inherit from AIP: resource naming (122), standard methods → HTTP verbs (131–135), custom-method
colon + naming + GET/POST rules (136), field masks (161), pagination (158), `filter` (160) and
ordering (132), and the operations object fields `done`/`result`/`error`/`metadata` (151) on the
async `/operations/{id}` resource. Query parameters and members are spelled **camelCase**, not
AIP's snake_case: `readMask`, `updateMask`, `pageSize`, `pageToken`, `nextPageToken`, `orderBy`.
The host also accepts the AIP snake_case spelling of the masks (`read_mask`, as ADR-0038 specifies for
`GET /act`).

**Adapt to HTTP-native** where AIP uses body fields (gRPC has no headers): concurrency via `ETag`
+ `If-Match`/`If-None-Match` (RFC 7232, `412` on mismatch) instead of an in-body etag; HATEOAS via
`Link` headers and/or `$links`.

**Errors: RFC 9457** stays primary; add an `errors` array extension with JSON:API-style
`source.pointer`/`source.parameter` for multi-field validation. AIP-193's gRPC `Status` is not
adopted; an optional `restact_grpc_code` member carries the `google.rpc.Code` name for interop.

**Representations:** native = plain JSON keyed by path. Offer **JSON:API**
(`application/vnd.api+json`) as an optional, content-negotiated representation for `relationships`
+ `included` HATEOAS. Do not adopt HAL. Avoid JSON:API's `:`-prefixed extension members (collides
with the verb separator).

**Reserved system fields** use a **`$` prefix** (`$name`, `$uid`, `$create_time`, `$links`, …),
chosen over a leading `_` because JSON:API forbids leading underscore (the `_`/HAL alternative was
considered and declined to preserve JSON:API compatibility).

## Rationale

- Inheriting AIP gives a mature, widely-understood design surface and lets us say "extends Google
  AIP" — strong for adoption and for the Internet-Draft's credibility.
- The extension is provably non-conflicting (AIP-136 is silent past the colon-verb).
- RFC 9457 is the IETF standard and content-type-tagged; JSON:API contributes the precise
  `source.pointer` for validation errors and an optional rich HATEOAS representation.

## Consequences

- The Internet-Draft adopts these conventions (concurrency, pagination, partial responses,
  HATEOAS links).
