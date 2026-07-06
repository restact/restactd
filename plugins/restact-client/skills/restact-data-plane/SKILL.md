---
name: restact-data-plane
description: Read and write object data on a REST/ACT (restact) server — the noun side. Use for PUT/GET/DELETE /v1/<obj>, storing JSON properties or binary blobs, setting object $policy and $owner, listing objects with GET /v1 pageSize/pageToken/filter, ETag conditional requests, or subscribing to live object events over SSE (Accept: text/event-stream).
---

# REST/ACT object data (the noun)

> **Prefer the bundled MCP tools when available.** This plugin ships the
> `restact` MCP server (the verbsmith bridge, launched via `.mcp.json`) — its
> `resources/list` and `resources/read` map onto `GET /v1` and `GET /v1/<obj>`
> directly, so reading object data through `mcp__restact__*` needs no curl at
> all. Writes (`PUT`/`DELETE`) have no MCP resource-write equivalent yet, so
> the HTTP workflow below still applies for mutating object data, on any
> client.

> **Iron rule: discover first.** `GET <base>/.well-known/restact` — the data
> plane needs feature `data-plane`; listing needs `object-listing`; `$policy`
> needs `object-policy`; blobs need `binary-values`; SSE needs
> `event-subscriptions`. Also read `service.objectBinding` and
> `service.accessorDispatch` — they change what CRUD does (below).

> **Then read the OpenAPI document, before probing an object by hand.**
> `service.openapi` → `GET /openapi.json` (over MCP, a resource). Discovery
> never describes object *properties* — but when the operator supplies a base
> spec (ADR-0055), the OpenAPI document does, with real per-field schemas for
> `PUT`/`GET`. Absent that, fall back to a probing `GET`.

## The four operations

```sh
curl -gsS -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"title":"Hello"}' "$BASE/v1/docs/page"   # write (MERGES fields)
curl -gsS "$BASE/v1/docs/page"                             # read (404 if no data)
curl -gsS "$BASE/v1"                                       # list readable objects
curl -gsS -X DELETE "$BASE/v1/docs/page"                   # delete (policy-gated)
```

Add `-H "Authorization: Bearer $TOKEN"` on servers with auth — anonymous
writes are `401` once auth is configured.

## Rules that bite (full semantics: references/objects.md)

- **PUT merges, values are strings.** `{"count": "3"}` not `{"count": 3}`;
  booleans come back as `"true"` — compare strings.
- **First-writer-owns.** Whoever writes an object first becomes `$owner`;
  create your objects under your own identity before deploying verbs onto them
  (mandatory under `objectBinding: strict`).
- **Only `$policy` and `$owner`** are client-writable `$` fields; anything else
  `$`/`@`-prefixed is reserved (`400`). A `$policy` dimension write REPLACES
  its matcher list — include `owner` again on purpose.
- **`$owner` is a transfer**, owner-only and irreversible, and the target
  subject is not validated — a typo strands the object.
- **POST/DELETE on a plain data object** are `405` unless an accessor verb
  (`:create`/`:delete`) is deployed and `accessorDispatch` is on.
- A computed-looking `GET`? Accessor dispatch — an accessor verb (`:get`) is
  shadowing the stored data (references/objects.md § accessor dispatch).

## Binary values

`PUT` with a non-JSON `Content-Type` stores raw bytes (avatar, media); `GET`
serves them back byte-identical with the stored type and a content-hash ETag.
Server-capped size (`413`); HTML/SVG downloads instead of rendering
(anti-XSS). Details: `references/objects.md`.

## Listing & queries

`GET /v1` lists the caller's readable objects (path-ordered, keyset-paginated);
`?filter=kind=note&read_mask=title` refines (feature `object-query`). An empty
list may just mean *your token* can't read anything. Details + SSE:
`references/listing-and-sse.md`.

## Live updates (SSE)

```sh
curl -N -gsS -H 'Accept: text/event-stream' "$BASE/v1/rooms/lobby"
```

Monotonic event ids; resume with `Last-Event-ID`; browser clients must be
same-origin (reverse-proxy pattern) — `references/listing-and-sse.md`.

## Concurrency

Use `If-Match: <etag>` on writes when racing other writers (`412` = re-GET and
re-apply). On servers advertising `consistency: atomic-invocation`, a verb's
whole write set commits or discards together — but *your* data-plane PUTs are
still per-request.

## Related skills

- `restact-http-basics` — discovery, addressing, error triage
- `restact-auth-tokens` — object `$policy` matchers, whose token owns what
- `restact-publish-verbs` — verbs that read/write this data via `obj.*`
- `restact-schedules-events` — reacting to object changes with subscriptions
