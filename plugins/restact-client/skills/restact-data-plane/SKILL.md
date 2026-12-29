---
name: restact-data-plane
description: 'Read and write object data on a REST:ACT (restact) server — the noun side. Use for PUT/GET/DELETE /act/<obj>, storing JSON properties or binary blobs, setting object $policy and $owner, listing objects with GET /act pageSize/pageToken/filter, ETag conditional requests, or subscribing to live object events over SSE (Accept: text/event-stream).'
---

# REST:ACT object data (the noun)

> **Prefer the bundled MCP tools when available.** This plugin ships the
> `restact` MCP server (the `restact mcp` bridge, launched via `.mcp.json`) — its
> `resources/list`/`resources/read` (or the built-in `list_objects`/
> `get_object` tools) map onto `GET /act`/`GET /act/<obj>` directly, and the
> built-in `put_object`/`delete_object` tools cover `PUT`/`DELETE` too (unless
> the operator disabled them via `RESTACT_MCP_ALLOW_DATA_WRITES=0`), so reading
> AND writing object data through `mcp__restact__*` needs no curl at all. The
> HTTP workflow below is the fallback for Codex/Cursor, other MCP-less
> environments, or a bridge with data writes disabled. The object tools refuse
> a path with `?`, `#` or `:` (a verb facet or `?meta=policy`); use
> `get_policy` for an object's policy, `get_provenance` for who last changed it
> and when (needs `object-provenance`), `get_access` for the caller's own
> `read`/`write`/`delete`/`manage` on an object (needs `object-access-read`), and
> `get_verb`, `call_function` and `call_action` for verbs.
> `RESTACT_MCP_FOREIGN_ACTIONS` (default `read-only`) also scopes them, with a token (under `read-only` or `refuse`): on a host
> with `invocation-write-scope` each write is limited to its own path and the
> paths under it, so an accessor verb dispatched by it writes only there; on
> a host without it the write is refused when a listed accessor is another
> principal's. `allow` turns this off. `RESTACT_MCP_WRITE_SCOPE` (`none` or up to 16 path prefixes) bounds every write
> of every call (beside `RESTACT_MCP_FOREIGN_ACTIONS` the narrower scope wins); the deploy and registration tools are refused under it, and a host without
> `invocation-write-scope` is refused.
> Binary values: `put_blob`/`get_blob` (only when `RESTACT_MCP_FILE_ROOT` is set; see
> `references/objects.md`).

> **Iron rule: discover first.** `GET <base>/.well-known/restact` — the data
> plane needs feature `data-plane`; listing needs `object-listing`; `$policy`
> needs `object-policy`; blobs need `binary-values`; SSE needs
> `event-subscriptions`. Also read `service.objectBinding` and
> `service.accessorDispatch` — they change what CRUD does (below).

> **The URL you are given is a base URL** and may carry a path. Append paths to
> it as text, follow `Location` and other URI references by resolving them
> against the request URL, and never try the origin's root
> (`restact-http-basics` has the rule).

> **Then read the OpenAPI document, before probing an object by hand.**
> `service.openapi` → `GET /openapi.json` (over MCP, a resource). Discovery
> never describes object *properties* — but when the operator supplies a base
> spec (ADR-0055), the OpenAPI document does, with real per-field schemas for
> `PUT`/`GET`. Absent that, fall back to a probing `GET`.

## The four operations

```sh
echo '{"title":"Hello"}' | restact put docs/page --content-type application/json  # write (MERGES fields)
restact get docs/page                                      # read (404 if no data)
restact ls objects                                         # list the objects you may find
restact rm docs/page --yes                                 # delete (policy-gated)
```

The raw requests are `PUT`, `GET`, `GET /act` and `DELETE` on `$BASE/act/docs/page`
(`curl -g`, with `-H "Authorization: Bearer $TOKEN"` on servers with auth).
Anonymous writes are `401` once auth is configured.

## Rules that bite (full semantics: references/objects.md)

- **PUT merges, values are typed.** `{"count": 3}` stores and returns a number
  (I-JSON: finite, whole numbers within ±(2^53−1)); `"3"` stays a string.
- **A `null` member removes a property; `""` does not.** U+0000 is `400` in a path (`%00`), `?prefix=` or a written value; in `filter=` it matches nothing (an empty page). A verb query refuses it in its `prefix` with `invalid-input`; a NUL in its predicate gives an empty page, and one in its order-by orders as absent.
- **First-writer-owns.** Whoever writes an object first becomes `$owner`;
  create your objects under your own identity before deploying verbs onto them
  (mandatory under `objectBinding: strict`).
- **Only `$policy` and `$owner`** are client-writable `$` fields; anything else
  `$`/`@`-prefixed is reserved (`400`). A `$policy` write replaces the
  whole rule, so name every list and every matcher you still want.
- **`$owner` is fixed.** No write changes it: only the owner may send it, and
  only restating the current owner works (a no-op); anything else is `403`. An
  operator can recover it, via `POST /admin/reown` (feature `admin-reown`, `RESTACT_ADMIN_REOWN`).
  Share with `$policy` instead. (Recovering a departed owner's objects is an
  operator act, not something an agent does.)
- **POST/DELETE on a plain data object** are `405` unless an accessor verb
  (`:create`/`:delete`) is deployed and `accessorDispatch` is on.
- A computed-looking `GET`? Accessor dispatch — an accessor verb (`:get`) is
  shadowing the stored data (references/objects.md § accessor dispatch). An accessor is not a read
  boundary: set `$policy` to keep the data private.

## Binary values

`PUT` with a non-JSON `Content-Type` stores raw bytes (avatar, media); `GET`
serves them back byte-identical with the stored type and an opaque ETag. On a path no `:update` accessor serves, a non-empty body with no, a blank, or a malformed `Content-Type` (a comma anywhere in it, or not `type/subtype`) is `415` and writes nothing; more than one `Content-Type` line is refused whatever the body.
Server-capped size (`413`); HTML/SVG downloads instead of rendering
(anti-XSS). Details: `references/objects.md`.

## Listing & queries

`GET /act` lists the objects the caller may find (path-ordered, keyset-paginated);
`?filter=kind=note&readMask=title` refines (feature `object-query`);
`?prefix=library/book/` narrows to a path prefix ending in `/` (feature
`object-listing-prefix`; repeat it on every page). An empty
list may just mean *your token* can't read anything. Details + SSE:
`references/listing-and-sse.md`.

## Live updates (SSE)

```sh
restact events tail rooms/lobby          # reconnects with Last-Event-ID
curl -N -gsS -H 'Accept: text/event-stream' "$BASE/act/rooms/lobby"   # raw
```

Monotonic event ids; resume with `Last-Event-ID`; browser clients must be
same-origin (reverse-proxy pattern) — `references/listing-and-sse.md`.

## Concurrency

Use `If-Match: <etag>` on writes when racing other writers (`412` = re-GET and
re-apply). The ETag also covers the object's own `$policy` and `$owner`. To edit a policy: `GET` the object and keep its `ETag`, `GET ?meta=policy&raw=1` (no ETag of its own), `PUT` `$policy` with `If-Match`, and on `412` restart. On servers advertising `consistency: atomic-invocation`, a verb's
whole write set commits or discards together — but *your* data-plane PUTs are
still per-request.

## Related skills

- `restact-http-basics` — discovery, addressing, error triage
- `restact-auth-tokens` — object `$policy` matchers, whose token owns what
- `restact-publish-verbs` — verbs that read/write this data via `obj.*`
- `restact-schedules-events` — reacting to object changes with subscriptions
