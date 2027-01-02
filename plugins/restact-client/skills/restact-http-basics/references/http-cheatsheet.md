# REST:ACT wire-surface cheat-sheet

Distilled from the reference host's `docs/http-api.md`. Everything here is
feature-gated: confirm the relevant token in `service.features` (see
`discovery.md`) before relying on an endpoint.

Every path here is relative to the base URL you were given, which may carry a path
prefix. Append it as text; resolve `Location` and `service.openapi` against the request URL.

All API routes live under `/act`. Always pass `curl -g` (globoff) when a route
contains literal `{id}` braces, or percent-encode them (`%7Bid%7D`).

## Addressing (the whole grammar)

```
/act/<obj>                     the object's DATA (the "noun")
/act/<obj>:<verb>              the verb (bare form = invoke)
/act/<obj>:<verb>/<property>   a property of the verb (code, policy, meta, props)
```

Verb bindings: **entity** (`docs/{id}:wordCount` matches `docs/42:wordCount`),
**collection** (`docs:bulkImport`), **unbound** (`/act/:bulkImport`). Invocation
resolves UP the path hierarchy: `:ping` on `docs/42` searches `docs/42`, then
`docs`, then the root, and runs the first match — bound to the original target.
`/act/docs/:wordCount` is the same route as `/act/docs:wordCount` (rewritten first, everywhere a route is named).

## Invocation plane

| What | Request | Notes |
|---|---|---|
| Run a function | `GET /act/<obj>:<fn>` | pure, safe, cacheable. Input = request body, or `?input=`; both at once is `400 invalid-input` |
| Run an action | `POST /act/<obj>:<action>` | side-effecting. Input = request body |
| Wrong method | → `405` with an `Allow` header | functions are GET-only, actions POST-only |
| Measure a call | With `invocation-compute-units`, send `Prefer: restact-compute-units`. An owner of every called verb or a direct operator can receive `Restact-Compute-Units` in server-local units with `no-store`, including on `304`. Delegates need code replacement rights on every frame and no `runs_as=owner`. No count on replay, error, trap, site-replaced input, verified webhook or async start. |
| Bound the writes | `Restact-Write-Scope: "ws/1", "ws/2/notes"` (RFC 9651 List of 1-16 Strings, each an object path after `/act/`, held by segment: `ws/1` holds `ws/1/a`, not `ws/10`) or the Token `none`; feature `invocation-write-scope`. A write anywhere in the call tree outside it, or entering another owner's `runs_as=owner` verb, or a connector the caller does not own → `403 forbidden`; a bad field, or the field on any other route → `400`. Echoed on the response; replays carry the original's. `restact call --write-scope P` / `--write-scope-none`; with `--json` a successful answer has `writeScope` (the echoed field value, quotes included, or `null`) and a `write-scope-unconfirmed` entry in `warnings` |
| Long-running | → `202` + `Location: /operations/{id}` | see async below. An HTTP verb's own `202` is not this operation |

Output `Content-Type` is the verb's declared `produces` (default
`application/json` for a script verb, `application/octet-stream` for a wasm
component; a verb that returns text sets `produces=text/plain`). A function whose `produces` is
`application/vnd.restact.ui+json` (by type and subtype, ignoring case and
parameters) is a **presentation verb** (feature `presentation-verbs`): its
output is a declarative UI document a catalog-aware client renders; such
verbs carry `role: "view"` in their discovery descriptor. Deploying an action
with that `produces` or `http_produces` type is `400 invalid-input`.

## HTTP verbs (feature `verb-http-handler`)

A verb deployed with `http=true` answers with a status, header fields and content type of its own
(`restact-publish-verbs` has the deploy options and the `handle` contract).

- **Status.** A function: `200 204 400 403 404 409 410 415 422`, and `302` with a `redirects` grant. An action
  also `201 202`, and `303`. Any other status the verb sets (`1xx`, `401`, `407`, `408`, `429`, `5xx`, `304`,
  `412`) is `500 invalid-verb-response`. An accessor's name narrows the table (`201` from `create`; `204` from
  `create/update/set/delete`; never `302`/`303`).
- **Header fields.** It sets only `Content-Disposition` (rebuilt by the host), `Cache-Control` (a function:
  `no-store`/`must-revalidate` only), `Content-Language`, `Location`; it reads only the request headers it
  declared in `request_headers`, and only the query parameters it declared in `request_query` (`verb-http-query`).
- **Query on any verb call.** A name other than `input` that the verb did not declare is `400` and the verb does not run; `access_token`, a `_` name and `?input=` on an action are `400` too; an HTTP verb's `*` in `request_query` accepts and drops the rest. The refusal comes after the execute, kind and quota checks. Object paths follow the same rule (below).
- **`Location`.** Only with `201`, `302`, `303` (the last two require it); a path, or an absolute `https` URL
  to an origin the operator listed, or with `verb-relative-location` a relative reference (the host sends it
  resolved to a path). Resolve it against the request URL; a client never auto-follows.
- **Caching.** A function answers `Cache-Control: private, no-cache` and `Vary: Authorization` plus its declared
  header names; a function's `ETag`/`If-None-Match`/`If-Match` apply to a `200` only, and the tag is weak, so
  `If-Match` passes only with `*`. An action answers `no-store`;
  `Prefer: respond-async` is ignored. With an `Idempotency-Key` the whole stored response replays, below `400`
  only; the claim key ignores the method, so `PUT` and `PATCH` reaching one `:update` accessor share a replay.
- **Failure.** A status of `400` or more discards the verb's writes, hooks and events; its body is still served.
  A composed HTTP verb answering `400` or more fails its caller with the `invalid-input`/`forbidden`/`not-found`/
  `conflict` code the status names.
- **Over MCP** (`/mcp` facet, `restact mcp` bridge): the tool result is `{status, location?, body?}`; read
  `structuredContent.body`. `400` or more is a tool error whose first item opens "the verb answered NNN". The facet checks a presented
  credential on every `POST /mcp`: a bad or expired one is an HTTP `401`, not a tool result. A plain verb's
  JSON result is `structuredContent` itself: any JSON value on MCP `2026-07-28`, an object only on an older revision (else read the text). Send
  `Mcp-Session-Id` and `MCP-Protocol-Version` at most once each: a repeat is a `400`. An argument a built-in tool's
  schema does not list is refused and nothing runs: a `400` `invalid-input` tool error at `/mcp`, JSON-RPC `-32602` from the
  bridge. `idempotency_key` is an argument of the bridge's `call_action`, `put_object` and `delete_object` only. A tool that takes no arguments ignores
  `random_string`.
- **Signed webhooks** (feature `webhook-verification`). A verb deployed with `verify` takes only deliveries the host verified: bad signature `403 signature-invalid`; the same delivery again `200` with `Restact-Webhook-Replay: 1`; a duplicate while the first runs `409` `request-in-flight` (`Retry-After: 1`); an unconfirmable key, binding or owner read `503` + `Retry-After: 1`; a full replay guard `503` with no `Retry-After` (the detail names the variable to raise); a spent webhook account `429`. See `restact-publish-verbs/references/verifiers.md`.
- **Discovery/OpenAPI.** The descriptor has `httpVerb` (`requestHeaders`, `requestQuery`, `produces`, `redirects`); `/openapi.json`
  lists the statuses the kind and grant admit, declared request headers as header parameters, and a `Location`
  header on `302`/`303`.

## Data plane (feature `data-plane`)

| What | Request | Notes |
|---|---|---|
| Write object data | `PUT /act/<obj>` with `Content-Type: application/json` | merges typed properties (any JSON value), a top-level `null` member removes one; per-property write ACL + `final` honored |
| Read object data | `GET /act/<obj>` | properties the caller may read; no stored data → `404` |
| Delete object | `DELETE /act/<obj>` | under `strict` binding cascades to anchored verbs; `409` `object-binding` while one runs as its owner or has the invoker grant, or, with objects stored below, has a `shared` or not publicly readable data property (declare it open first); `?_cascade=refuse` (feature `delete-refuse-cascade`) refuses while any verb would go |
| Binary value | `PUT /act/<obj>` with a non-JSON `Content-Type` | features `binary-values`/`object-binary`: stores the bytes as a blob; `GET` serves them back with the stored type + an opaque ETag (not the content hash, ADR-0148); capped by the server (`413` over); sits beside the object's JSON properties, neither `PUT` touches the other; a compiled verb writes one with `set-bytes` (`object-binary-write`); any verb removes one with `remove-bytes`; a verb deletes an object with `delete`/`delete-at` (`object-delete`) |
| List objects | `GET /act?pageSize=&pageToken=` | feature `object-listing`; ACL-filtered, path-ordered; `pageToken` is server-issued, never built (else `400 invalid-input`); a short or empty page can still carry `nextPageToken`, so go on until there is none; `504` `timeout` past the request deadline |
| List under a prefix | `GET /act?prefix=library/book/` | feature `object-listing-prefix`; ends in `/` (else `400 invalid-input`), `%2B` for `+`, same prefix on every page; send only when advertised |
| Query refinement | `GET /act?filter=kind=note&readMask=title,kind` | feature `object-query` |
| Read effective policy | `GET /act/<obj>?meta=policy[&raw=1]` | answered only to whoever may set `$policy` (its owner); else `404` |
| Read your own access | `GET /act/<obj>?meta=access` | feature `object-access-read`; `{read,write,delete,manage}` booleans for the caller; advisory, `no-store`, no `ETag`; a non-reader gets the `404` a `GET` gives |
| SSE event stream | `GET /act/<obj>` with `Accept: text/event-stream` | feature `event-subscriptions`; resume with `Last-Event-ID`; `?ephemeral=1` adds never-stored events with no `id` (feature `ephemeral-events`) |

Rules that bite:
- A query name the request does not take is `400`. Plain `GET`/`PUT`/`DELETE` take none; `?meta=policy` takes `raw` too;
  a stream takes `scope`, `after` and `ephemeral`; the listing takes `prefix`, `pageSize`, `pageToken`, `filter`, `readMask`/`read_mask`;
  an accessor takes `input` (function only) and its `request_query` names (`*` drops the rest). Never `access_token` or `_` names, except `_cascade=refuse` on `DELETE` of an object (check the feature token first). `…:verb/code` and the other verb properties take no parameter at all: any is `400` and nothing changes.
- The first writer becomes `$owner`. By default only the owner can read, write
  or delete (an object `anonymous` owns is public-read). Undeclared properties follow
  the effective object policy. Set `$policy.read` to share data.
- Client-writable `$` fields: **only** `$policy` (`{read,write,delete,publish}`
  lists; `publish` says who publishes to the object's topic, feature `event-publish-policy`) and `$owner` (fixed: only a restatement of the current owner is accepted, else `403`).
  Any other `$`/`@` field → `400`.
- A JSON request body that repeats a member name at any depth → `400 invalid-input`, after authentication and before any authorization or lookup (anonymous mutation on an auth-configured host is `401` first). Verb input is not checked. A member (or property) named `$serde_json::private::RawValue` is `400 invalid-input` in every JSON body the host parses, `/mcp` included.
- A data-plane write body must carry a media type: a non-empty `PUT` with no, a blank or a malformed `Content-Type` (or more than one) → `415`, except on a path an `:update` accessor serves, which gets the body unparsed. A body-inspecting proxy in front must read bodies the same way (decoded JSON escapes, repeated names refused); see "Running behind a filtering proxy" in the host's `docs/operate/production.md`.
- Without an accessor, `POST` and `PATCH` return `405`. A successful `DELETE` returns `204`.
- Per-object caps: ~1024 properties / 1 MiB / 24 MiB once parsed (`413` beyond); a JSON document over ~1M values or ~65k non-empty objects is `400`.

## Management plane (feature `code-management`)

Deploy a new verb:

```
POST /act/modules?verb=<route>[&kind=function|action][&calls=a,b][&produces=<mime>]
     [&description=<text>][&input_schema=<json>][&output_schema=<json>][&lang=<mime>][&fuel=N][&mem_mb=N][&wall_ms=N][&runs_as=caller|owner]
     [&exec=public|owner]
     [&object=deny][&compose=deny][&event=allow][&llm=allow]   # event/llm/webhook: withheld unless allow
     [&http=true][&request_headers=a,b][&request_query=a,b|*][&http_produces=<mime>,…][&redirects=none|same-origin|listed-origins]
Content-Type: application/wasm | text/javascript | text/x-python
<bytes / source>                                          → 201 Created
```

An unrecognised query parameter is `400 invalid-input` (named in `detail`); nothing is deployed.

`calls` is split on a raw `,` before each entry is percent-decoded (a `,` inside a route is `%2C`); entries are recorded in canonical form (`a/:x` as `a:x`), and an empty value declares none. Each edge's kind is recorded when the verb is written; a call over an edge recorded as a function whose target became an action is `403 forbidden-side-effect` until the caller is redeployed.

Verb properties (a verb is an object; discover the Allow set with `OPTIONS`):

| Property | GET | PUT | DELETE |
|---|---|---|---|
| `…:<verb>/code` | effective code (`Accept` negotiates source vs wasm) | replace (`Content-Type` = language) → `204` | remove → `204` |
| `…:<verb>/policy` | current policy | `{owner?, read, execute, write, invokerVia?}` matchers (omitted members keep their value; `invokerVia` takes `sub:` only) → `204`; bad matcher → `400` | — |
| `…:<verb>/meta` | the discovery entry (`route`, `verb`: kind, limits, caps, call graph, description, schemas) plus `owner`, `grants`, `limits`, `sourceMediaType`, `boundVia`, `paused`; `HEAD` wherever `GET` | — | — |
| `…:<verb>/access` | which definition the path runs and your own access: `{route,kind,runsAs,invoker,read,execute}`; feature `verb-access-read`; `no-store`, no `ETag`; `execute: true` is no promise | — | — |
| `…:<verb>/props` | declared data-property profile | declare properties → `204` | — |

Policy matchers (OR-list per action): `public`, `owner`, `sub:<id>`,
`role:<r>`, `group:<g>`, `scope:<s>`, `claim:<k>=<v>` and, with `readers-matchers`,
`readers:<path>`. With `verb-private-default`, a new verb defaults to `owner` for
`read`, `execute` and `write`. Without it, `read` and `execute` default to `public`.
Read the owner from `…:<verb>/policy`. Use `exec=public` to share execution.
By default the verb acts as the caller. With `runs_as=owner`, the host checks
the caller's execute permission first and then runs the verb as its owner.

## Async operations, idempotency, conditional requests

| What | Request |
|---|---|
| Poll an operation | `GET /operations/{id}` → AIP-151 `{done, result?, error?, metadata}` |
| List own operations | `GET /operations` (feature `operations-listing`; owner-scoped; with auth configured an anonymous caller gets no operations: respond-async ignored, list empty, `GET` 404, `DELETE` 401) |
| Cancel | `DELETE /operations/{id}` |
| Retry-safe action | send `Idempotency-Key: <key>`; replay returns the original result; a repeat while the first is still running (even if its client timed out) → `409` `request-in-flight` (`Retry-After: 1`; wait that long and repeat with the same key), then a replay (under process isolation a worker lost without a reply, a store fault at the commit when the host can't tell what was written, or on PostgreSQL a key left with no recorded outcome, answers `409` `conflict`, which is not to be retried: read back the state the call would have changed and send a new key only if the write is missing); a synchronous run that ended in an error normally keeps no result, so a repeat with the same key runs again; `503` `unavailable` while the whole server's table of in-flight keys is full, `429` `quota` (`Retry-After: 1`) while the caller holds its share of them (retry with backoff) |
| Caching / concurrency | `ETag` + `If-None-Match` (→ `304`) / `If-Match` (failed → `412`); `PUT` + `If-None-Match: *` = create-only (exists → `412`); an action (`POST …:action`) or an accessor-served write with either header is `400 invalid-input`, never ignored |

## Schedules & subscriptions (features `schedules`, `verb-subscriptions`)

| What | Request |
|---|---|
| Create schedule | `POST /act/schedules` |
| List / read / delete | `GET /act/schedules`, `GET`/`DELETE /act/schedules/{id}` |
| Create subscription | `POST /act/subscriptions` |
| List / read / delete | `GET /act/subscriptions`, `GET`/`DELETE /act/subscriptions/{id}` |

Owner-scoped, per-tenant-capped. Registration with the feature disabled → `501`.

## Browser calls from another origin
Only on a host that lists the page's origin (`RESTACT_CORS_ALLOW_ORIGIN`). A script may send `Authorization`,
`Content-Type`, `If-Match`, `If-None-Match`, `Idempotency-Key`, `Prefer`, `Restact-Write-Scope`, `Last-Event-ID`,
`MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`, and read `Restact-Compute-Units`, `ETag`, `Location`, `Retry-After`, `Link`, `Allow` and
`WWW-Authenticate`, on refusals too. A field tied to a feature is listed only while the feature is advertised. A verb's
declared request headers are not allowed cross-origin. A preflight to a `Host` the server does not serve gets `403`,
like any request.

## Discovery & health

| What | Request |
|---|---|
| Service manifest | `GET /.well-known/restact` |
| Generated OpenAPI 3.1 description | `GET /openapi.json` (`service.openapi`, feature `openapi-document`, always served; merges an operator base doc when `RESTACT_OPENAPI_SPEC` is set, ADR-0055 — may then document the data plane too; a verb with declared schemas has them once under `components.schemas`) |
| Allowed methods for a verb (`204` + `Allow`) | `OPTIONS /act/<obj>:<verb>` |
| Allow set for a property | `OPTIONS /act/<obj>:<verb>/<prop>` |
| Liveness | `GET /healthz` |
| Admin clean-reset | `POST /admin/reset` (feature `admin-reset`; `404` unless the operator enabled it; `409 conflict` while a checkpoint runs, so retry; `503` (`Retry-After`) when running invocations, property writes, verb removals or ownership moves do not end in 10 s, or the host is busy compiling, nothing was changed, so run it again (always `503` when `RESTACT_MAX_WASM_INFLIGHT` is `0` or above `4294967295`); `500` when the wipe fails (the reason is in the server log only; on the filesystem store every object is then still there or every one is gone); from its clear until its wipe ends, other requests (not the probes, discovery or `/openapi.json`) and a listing, `?meta` read or subscription still running get `503` `Retry-After: 1`, and until it returns so does a request that finds no verb or no accessor; on PostgreSQL stop the other nodes and have no management writes in flight) |
| Operator ownership recovery | `POST /admin/reown` (feature `admin-reown`; `404` unless `RESTACT_ADMIN_REOWN=sub:<id>` is set). Ownership is otherwise fixed; this is the only way an owner changes |
