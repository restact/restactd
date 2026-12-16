---
status: accepted
amends: [102, 136]
summary: >-
  A write whose caller- or verb-supplied text contains U+0000 is refused on every store, before any
  side effect: 400 invalid-input on HTTP and the verb tier, because PostgreSQL cannot hold it. Stored
  data is not re-checked. A recorded async-operation error has U+0000 replaced with U+FFFD. No
  feature token, WIT, schema, registry or draft change.
---
# ADR-0140 — U+0000 is refused on every write surface (restactd#863)

Proposed 2026-11-03; accepted 2026-11-03. Driven by restactd#863 (raised in the #808 design).
Ruling: Nathan, 2026-11-03 — refuse on every write surface, every store, `400 invalid-input`,
before any side effect; stored data keeps loading; no escaping. He approved the rulings in
Decisions (D3-D5) the same day. Amends ADR-0136 (D2) and ADR-0102 (D1). No feature token.
**No `wit/` change.**

## Context

PostgreSQL `text` refuses a NUL byte (22021) and `jsonb` a `\u0000` escape (22P05); the reference
schema keeps records as jsonb and paths/keys as text (`host/src/pg/migrations/0001_init.sql`).
MemStore and FsStore accept both. A value, name, path, route, description, matcher, registration or
grant containing U+0000 therefore stored on Mem/Fs and failed on PostgreSQL: as a 500, as a
silently dropped verb write (the buffered `set` merge logs and drops a store error), or as an async
operation that never settled.

## Decisions

- **D1 — The rule.** A write is refused when caller- or verb-supplied text it would persist contains
  U+0000: any string or member name in a property value, a property name, an object path, a route,
  an upload parameter, any string or member name of a JSON request body the host acts on, and a
  credential snapshot a grant records. HTTP: `400 invalid-input`; verb tier: `invalid-input`.
  Refused before any side effect; the detail names the rule and never echoes the value. Other
  control characters are not affected.
- **D2 — Choke points.** `normalize_value` (values; ADR-0136 D2 gains a string rule);
  `strict_json::from_slice` (request bodies; its duplicate-member pre-check is unchanged); a
  router-wide URL-path guard (`%00`); `is_addressable_object_path`; the upload query; the verb-tier
  and write-core property-name funnels; grant create and renew. Nothing in a `Store` impl, so every
  store and both executor backends answer alike. Because the body check is the JSON parser's, it
  also refuses what is beyond store parity: a secrets-mount `value` and a `$policy` matcher holding
  U+0000 are `400`.
- **D3 — URL paths.** A path containing `%00` is `400` on all methods, reads and deletes included
  (ruling Q1), before authentication. Only the path is checked, never the query string: verb input
  travels in `?input=` and is not covered.
- **D4 — Not refused.** Verb input and output, blob bytes, script source, async and idempotency
  results (bytea), and event `data` (stored as JSON text with the escape intact; ruling Q2, so no
  `wit/` change).
- **D5 — Async operation errors.** U+0000 in a recorded error's code or detail is replaced with
  U+FFFD (ruling Q3): the caller already holds a `202`, so nothing can be refused. Grant create and
  renew refuse a credential snapshot holding U+0000 with `400` (ruling Q6).
- **D6 — Stored data.** No boot or read check; a field a write carries over is not re-validated.
  Objects or verbs a pre-ADR file-store host stored at a U+0000 path become unaddressable.
  A property it stored under a U+0000 name stays readable but cannot be removed on its own (the
  removal is a write naming it); deleting the whole object is the clean-up.
- **D7 — No token, no standard change.** A restriction, not a capability; an off-switch would
  restore the divergence. No draft or spec sentence (ruling Q4). Precedent: ADR-0136 D6, #808,
  ADR-0102's bound.
  No conformance check: a server that accepts U+0000 is still conformant, and with no feature token
  a check could not be discovery-gated. The host's own tests carry the rule.

## Implementation note

The U+0000 check on `PUT :policy`, `PUT :props` and `POST :rollback` bodies runs in
`host/src/server/dispatch.rs` beside the duplicate-member check, before any lookup, so a missing verb and a
bad body answer alike.

## Alternatives considered

Escaping (ruled out; breaks read-back and canonical equality); store-layer refusal (too late,
after side effects, and silently dropped on the buffered path); PG error mapping (inverts the
divergence); refusing `%00` in the query (refuses verb input); refusing all C0 controls (refuses
real data).

## Consequences

Clients sending U+0000 get `400`/`invalid-input` on every host build. PostgreSQL and the file store
accept exactly the same writes. Docs: `docs/http-api.md`, `docs/authoring-verbs.md`,
`docs/building-applications.md`, `docs/guides/object-data.md`, `docs/operate/storage.md`, plugin
cheat-sheets.

## Channel reach (consumer ADR-0052)

HTTP API direct; the `restact mcp` bridge forwards host refusals as tool errors, no code change; the
host `/mcp` facet is invoke-only, tool arguments unaffected; plugins: cheat-sheet lines.

## Residual risk

A future write surface that bypasses the choke points; legacy file-store data at U+0000 paths.

## Read-side note (2026-11-05, restactd#937; Chris)

A read parameter holding U+0000 matches nothing; an order-by key holding it orders as absent. On
PostgreSQL this is done before the bind: a predicate with a NUL answers an empty
page (a cursor carrying one is never sealed by this host, so on the listing and verb tiers it is refused
`invalid-input` before the store), an order-by key with a NUL is never bound and reads as a property no object has, and a
keyed lookup (grant, token-exchange `subject_token`, blob, deployment, attrs, registration) answers
not found, so the exchange is `401 invalid_grant` as on Mem and Fs.

Exceptions: `GET /v1?prefix=` and URL paths are refused `400` on every store (`?prefix=` by object_list's own check, paths by D3), before any
store is reached. A verb-tier prefix (`obj.query`, native `query`) holding U+0000 is refused the same way:
the invocation fails with `invalid-input` before the store (amendment of 2026-12-15 to
[ADR-0071](0071-verb-object-query.md); the prefix used to reach the store and answer an empty page).

## References

restactd#863, #808, #862, #937; ADR-0050, ADR-0102, ADR-0120 D2, ADR-0126 D3, ADR-0136.
