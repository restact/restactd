# The discovery document (`GET /.well-known/restact`)

The single source of truth for what a REST:ACT server supports. Fetch it FIRST;
gate every optional behavior on it. Never assume the reference host — any
compliant server may implement only the small core plus whatever features it
advertises.

## Shape

```json
{
  "service": {
    "version": "0.1.0",
    "consistency": "conditional | atomic-invocation",
    "objectBinding": "implicit | strict",
    "accessorDispatch": true,
    "lifecycleHooks": true,
    "openapi": "/openapi.json",
    "features": ["data-plane", "code-management", "…"],
    "acceptedSourceLanguages": ["application/wasm", "text/javascript", "…"],
    "defaultCapabilities": { "world": "…", "interfaces": ["…"], "networkAccess": "none", "…": "…" }
  },
  "verbs": [
    { "route": "docs:wordCount", "ownedByCaller": false, "verb": { "name": "wordCount", "kind": "function",
        "binding": "collection", "capabilities": {"…": "…"}, "callGraph": [], "…": "…" } }
  ]
}
```

Discovery lists only the verbs the caller may read or invoke (or owns), without
those the operator's `RESTACT_TRUSTED_AUTHORS` would refuse to them, so two
callers can see different lists; a bad credential gets `401`. Responses vary on
the identity headers. With `verb-owned-by-caller`, each entry carries `ownedByCaller`
(beside `route` and `verb`, never inside `verb`): `true` when the caller owns the
definition at that route and made the latest write of its code, every declaration and its data-property
declarations (a write by another principal, changed or not, makes it `false`, as does a reown until the new owner rewrites them), `false` otherwise and always for the anonymous caller. It is
advice, not authority; with the token absent, treat every verb as another principal's. Act on `true` only when the
request path resolves over the listed routes to exactly one entry, the request is not on object data, the path holds no
percent-encoded octet, and you accept that it says nothing of the verbs the entry composes (`callGraph`). Descriptors are redacted (per-property `default`/`acl`
stripped), and `…:<verb>/meta` carries the same `route` and `verb` plus `owner`, `grants` and more; the full declarations are at `…:<verb>/props`. A read the verb's `read`
policy admits gets the one body (a born-private verb's `meta` is
owner-only, `403` for others).

## Service fields that change client behavior

| Field | Acting on it |
|---|---|
| `consistency` | `atomic-invocation` = a verb's whole write set commits/discards together, but overlapping read-then-write calls can still lose an update of an `instance` property; `conditional` = per-key last-writer-wins |
| `objectBinding` | `strict`: a verb deploys only onto an EXISTING object the deployer owns and may write — `PUT /act/<obj>` first, then deploy, else `409`. `implicit`: independent planes |
| `accessorDispatch` | when true, bare-object CRUD may dispatch to accessor verbs (`:get`/`:list`/`:update`/`:set`/`:create`/`:delete`) instead of serving stored data |
| `lifecycleHooks` | when true, data-plane PUT/DELETE fire a deployed `onCreate`/`onChange`/`onDelete` hook |
| `acceptedSourceLanguages` | the ONLY upload `Content-Type`s that won't `415`. No `text/javascript` here = no JS tier on this host |
| `openapi` | path to a generated OpenAPI 3.1 description of the live surface (`/openapi.json` on the reference host, feature `openapi-document`) — every verb route as a path; useful for enriching tool/request schemas instead of guessing. If the operator loaded a base document (`RESTACT_OPENAPI_SPEC`, ADR-0055), the SAME document also documents the data plane with real property schemas — read it before probing an object by hand |

## Feature tokens (gate before use)

| Token | Unlocks |
|---|---|
| `data-plane` | bare-object `GET`/`PUT`/`DELETE /act/<obj>` |
| `code-management` | `:verb/code` and the verb-property plane (`POST /act/modules` is `verb-reference-deployment`, though older hosts offer it unadvertised) |
| `composition` | verbs calling verbs (`?calls=` declarations) |
| `composition-limits` | a verb can limit one call it makes by fuel, time or both (`compose.invoke-limited`) |
| `source-languages` | non-wasm source uploads (with `acceptedSourceLanguages`) |
| `conditional-requests` | `ETag` / `If-Match` / `If-None-Match` |
| `async-operations` | `202` + `/operations/{id}` |
| `operations-listing` | `GET /operations` |
| `data-properties` | declared per-property ACL/scope/final profiles (`:verb/props`) |
| `object-data-access` | verbs reading/writing object data (the `object` capability) |
| `object-data-read` | verbs reading object data (`get`, `get-at`; the other reads under their own tokens); restactd advertises it with `object-data-access` |
| `object-get-many` | verb `get-many-at` (several properties of one object in one call) |
| `verb-object-query` / `verb-object-query-select` | verb `query` / `query-select` (the same page with named properties only) |
| `object-update` | verb `update-at` / `update-at-if`: write only if the object exists |
| `object-remove-if` | verb `remove-at-if`: remove a property only if a value matches |
| `object-listing` / `object-query` | `GET /act` collection / `?filter=`+`readMask=` |
| `object-listing-prefix` | `GET /act?prefix=<path>/` narrows the listing |
| `binary-values` / `object-binary` / `object-binary-write` | binary object values / verb `get-bytes` / verb `set-bytes` and `remove-bytes` |
| `object-delete` | verb `delete` / `delete-at` |
| `object-binding` | the coupled verb↔object mode (`strict`) is in effect (see `objectBinding`) |
| `delete-refuse-cascade` | `DELETE /act/<obj>?_cascade=refuse` removes no verb: `409` `object-binding` while one would go |
| `ancestor-creation-guard` | creating an object (or a verb) above another principal's object or verb is refused `409` `ancestor-claim` |
| `object-policy` (+`object-policy-read`) | `$policy` on objects (+ `?meta=policy` read-back) |
| `object-read-inheritance` | `$policy` with `"inherit": ["read"]`: its readers read objects below that have no `$policy` |
| `object-list-policy` | `$policy` accepts `list`: who finds the object in listings, apart from `read` |
| `object-create-policy` / `creator-matcher` | in an object `$policy` with `"inherit": true`: `create`, who may create below / `creator` in `write`/`delete`, the owner of the object changed |
| `inherited-matcher` | `inherited` in an object `$policy` `read` list: adds the readers from above |
| `property-inheritance` | per-property `inherit` up the object ancestry |
| `property-max-bytes` | a data-property declaration may carry `maxBytes` (1 to 1,048,576); a larger write is `413` `object-too-large` |
| `caller-identity` / `caller-groups` | verbs reading the caller / the `groups` claim + `group:` matcher |
| `prop-matchers` | `prop:<name>` matchers in property ACLs / object `$policy`: one name, or a list of names |
| `readers-matchers` | `readers:<path>` in verb policy — whoever may read that object, checked live (ADR-0108) |
| `compose-patterns` | wildcard `*:<verb>` entries in `?calls=` |
| `verb-not-deployed` | a route that resolves to no verb answers `404 verb-not-deployed`; a verb that ran never passes that code up (its caller gets `not-found`) |
| `runs-as-owner` | `?runs_as=owner` deploys (setuid-style verbs) |
| `verb-private-default` | new verbs are born owner-only; `exec=public`\|`owner` is strict; an owner re-upload keeps the policy (ADR-0108) |
| `verb-reference-deployment` | `POST /act/modules` (the reference deployment profile) is offered; absent on older hosts that offer it anyway (ADR-0108) |
| `verb-conditional-requests` | per-facet `ETag`s on `:verb/code`/`policy`/`props`, `If-Match` on every verb-management write, `If-None-Match: *` create-only `POST /act/modules` (ADR-0108) |
| `verb-conditional-deployment` | `If-Match` on `POST /act/modules`, compared with the `deploymentTag` of `:verb/meta` or the last `201` (ADR-0108) |
| `active-properties` / `bare-path-accessor-dispatch` / `set-list-accessors` | accessor-verb dispatch details |
| `lifecycle-hooks` | `onCreate`/`onChange`/`onDelete` hook firing |
| `event-subscriptions` / `verb-subscriptions` | SSE object streams / `POST /act/subscriptions` |
| `event-publish-policy` | `$policy.publish` and its `code:` entries decide who publishes to an object's topic; absent with eventing off |
| `ephemeral-events` | `event.publish-ephemeral` and a stream's `?ephemeral=1`: events for open streams only, never stored; absent with eventing off |
| `verb-subscriptions-read-gate` | subscriptions need `read` on the topic at registration and every delivery (`404`/`403` refusals) |
| `delegated-tokens` | grants API `/act/tokens/grants` (`POST`, `GET`, `GET`/`PATCH`/`DELETE {id}`) and `POST /act/tokens/exchange` (RFC 8693); until advertised all answer `404`. `prefixes` in a grant body is refused `400`; a sub-token or delegated token gets `403` `delegation-bound` on the grants API and the exchange, and the actor of a live grant it has exchanged gets it on `POST`/`PATCH` of grants (and on minting sub-tokens), with `restact_bound_by`: `[{id, expires_at}]` for the grants binding it (at most 16, latest expiry first) |
| `delegated-client-actors` | a grant's actor may be a client program (`client:<id>`), redeemed at `POST /act/tokens/grants/redeem` |
| `identity-actor` | `identity.actor()` returns `delegated` under a delegation (the actor id on a disclosing host) |
| `mcp-delegated-tokens` | the `/mcp` facet admits a delegated token, each tool bounded as the equivalent HTTP request (a read-only grant refuses an action there); with `mcp-facet` and `delegated-tokens`; a path-scoped sub-token stays refused |
| `identity-subject-kind` / `identity-real` | `identity.subject-kind()` (always advertised); `identity-real` only when the operator discloses real subjects (`RESTACT_IDENTITY_DISCLOSE_REAL`), else verbs read pairwise ids (ADR-0173) |
| `object-set-subject` | verbs store the caller's real subject in a property with `set-subject`/`set-subject-at` |
| `object-access-read` | `GET /act/<obj>?meta=access` (the caller's own `read`/`write`/`delete`/`manage`; always advertised) |
| `verb-access-read` | `GET /act/<obj>:<verb>/access` (the definition a path runs and the caller's own `read`/`execute`; always advertised) |
| `object-provenance` | `GET /act/<obj>?meta=provenance` (who created/updated, with the delegation actor) |
| `schedules` | `POST /act/schedules` timers |
| `registration-outcomes` | schedule and subscription records carry `lastOutcome`, `lastError`, `consecutiveFailures` |
| `admin-reset` / `admin-checkpoint` | `POST /admin/reset` / `POST /admin/checkpoint` |
| `admin-reown` | `POST /admin/reown` (operator ownership recovery; `RESTACT_ADMIN_REOWN`) |
| `query-input` | function input via `?input=`; a core rule, so every function path takes it and the token is always advertised |
| `openapi-document` | `GET /openapi.json` — a generated OpenAPI 3.1 description of the live surface (always advertised on the reference host); merged with an operator-supplied base document when `RESTACT_OPENAPI_SPEC` is set (ADR-0055) |
| `idempotency-key` | the host honours `Idempotency-Key` on an action (always advertised; an anonymous caller's key is ignored) |
| `verb-schemas` | a deploy may declare `input_schema`/`output_schema` (JSON Schema 2020-12, ≤ 8 KiB each, advisory, never enforced); they appear as `inputSchema`/`outputSchema` in the verb's discovery entry and `meta`, and type `/openapi.json` and `restact mcp` tools (for an HTTP verb the declared output types `body`, not the whole tool result). Send the parameters only when this token is present |
| `verb-owned-by-caller` | every discovery entry carries a boolean `ownedByCaller` (always advertised; ADR-0191). Absent member or token: another principal's code |
| `verb-http-query` | with `verb-http-handler`: `request_query` on deploy, `request.query`/`query-all`, and `httpVerb.requestQuery` (names, then `*`) on the descriptor. Send `request_query` only when the token is present. The refusal of an undeclared query name on a verb call is core and has no token |
| `verb-http-handler` | `http=true` deploys (with `request_headers`, `http_produces`, `redirects`): the verb sets its own status, `Location`, header fields and content type. `service.httpVerbs.requestHeaders` lists the request-header ceiling. An HTTP verb's descriptor carries `httpVerb` (`requestHeaders`, `produces` with its own type first, `redirects`) and lists `rest-act:plugin/request` and `/response` in `interfaces`. Send the parameters only when the token is present |
| `verb-relative-location` | An HTTP verb's `Location` may be a relative reference, which the host resolves against the request URL and sends as a path. Offered with `verb-http-handler` |
| `host-api-root` | Every verb reads the API root's path (`apiRoot()` in JavaScript, `api_root()` in Python; `/act` on restactd). Always advertised on the reference host |
| `webhook-verification` | `verify=<scheme>` and `verify_secret=<ref>` deploys: the host checks a webhook's signature and replay before the verb runs. `service.httpVerbs.webhookSchemes` lists the schemes (`github`, `stripe`, `slack`, `standard-webhooks`). Send the parameters only when the token is present; see `restact-publish-verbs/references/verifiers.md` |
| `invocation-compute-units` | On hosts with authentication, request the cost of a call tree with `Prefer: restact-compute-units`. See `http-cheatsheet.md` for the disclosure rules. |
| `invocation-write-scope` | a request may send `Restact-Write-Scope` (a list of object path prefixes, or `none`) to bound every write its call tree makes as the caller; a write outside it is `403 forbidden`, and the host echoes the applied scope. Send the field only when the token is present; see `http-cheatsheet.md` |

A host may omit any of these. An optional feature that is not advertised is not
a bug — calling it anyway typically yields `501`, `415`, or `404`.

## Validating a discovery document

`scripts/verify-discovery.sh <base-url>` validates the live document against the
vendored x-restact extension schema (`references/x-restact-extension.schema.json`)
— useful to confirm a server is well-formed before debugging your own requests.

Per-resource discovery: `OPTIONS /act/<obj>:<verb>` answers `204` with an `Allow` header (`GET, HEAD, OPTIONS`
for a function, `POST, OPTIONS` for an action); accepted source languages are in the discovery document; `OPTIONS /act/<obj>:<verb>/<prop>` lists the Allow set.
