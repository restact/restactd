# Publish options — `POST /act/modules` query parameters

```
POST /act/modules?verb=<route>&kind=function|action[&…]
Content-Type: application/wasm | text/javascript | text/x-python
<component bytes / script source>                → 201 Created
```

An unrecognised parameter is refused `400 invalid-input` and nothing is deployed; names are case-sensitive. `PUT :verb/code` takes no parameters.

| Param | Values | Effect |
|---|---|---|
| `verb` | route id, e.g. `docs:wordCount`, `rooms/{id}:look` (**required**; percent-encode `{`/`}` as `%7B`/`%7D`; default at most 1024 bytes after decoding (`RESTACT_MAX_ROUTE_BYTES`; also applies to `PUT :verb/code` and `PUT :verb/policy`), else `400 invalid-input`) | where the verb binds: entity pattern / collection / unbound |
| `kind` | `function` \| `action` (**required**; missing, empty or any other value is `400 invalid-input`) | taxonomy: function = GET, pure, cacheable; action = POST, side-effecting. The host ENFORCES purity: a function's `object.set`/`event.publish` → `403 forbidden-side-effect`. An action's publish also needs the topic object's `publish` list to admit it (`403 forbidden`) |
| `calls` | comma-separated verb list, e.g. `docs:wordCount,util:fmt` | the declared call graph for composition; at most 256 entries, each within `RESTACT_MAX_ROUTE_BYTES` (1024 by default), else `400 invalid-input`; an entry that begins with a URI scheme and `://` (`https://…`) is `400 invalid-input` too, since an entry names a route on this host, and so is one no call can match (a second `:`, a `.`, `..` or `@…` segment, a verb name that is not camelCase) or that holds a control, format or blank character or a segment that starts or ends with a space (`verb` is held to the same); join entries with a plain `,`, never `%2C`; `rooms/{id}:accept` names the one object called `rooms/{id}`, not a pattern, and draws a `warnings` entry — an undeclared edge is `403` at runtime. Wildcards `*:<verbName>` need feature `compose-patterns` (actions only) |
| `produces` | media type (default `application/json` for a script verb, `application/octet-stream` for a wasm component; a verb that returns text sets `produces=text/plain`; a code replacement or rollback keeps a declared type, and a default follows the new code) | the invocation response `Content-Type`; exactly one ASCII media type of at most 256 bytes, else `400 invalid-input` (a comma list, non-ASCII or longer value is refused). Every response gets nosniff + a strict CSP, and script-capable non-HTML types (SVG, XML) download as attachments, but the verb must still escape HTML itself |
| `description` | UTF-8 prose, ≤ 1024 bytes (ADR-0102) | documentation, not a declaration of behavior — reflected verbatim (never redacted) in `:meta`, discovery, `/openapi.json` and the `/mcp` facet's `list_verbs`. Absent/empty = none declared; over the bound is `400 invalid-input` (never truncated). Decoded STRICTLY (never lossily) — invalid UTF-8 in the value is refused, not silently replaced. Standard form-encoding applies to the value: a literal `+` decodes to a space, so encode a literal `+` in the text as `%2B`. The KEY is percent-decoded before it is matched, but lossily: a key that is not valid UTF-8 becomes U+FFFD, matches no parameter, and is refused `400`. A replacement through this endpoint re-declares it (an omitted value clears it); `PUT :verb/code` and rollback preserve the currently-registered one |
| `requires` | comma-separated lowercase kebab-case feature tokens | the features the verb needs, reflected as `requiresFeatures` in discovery, `:meta` and `/openapi.json` (omitted when none). A malformed list, or more than 256 tokens, is `400 invalid-input`; a repeated key adds its values; a token the host does not advertise in `service.features` is `501 unsupported-feature` naming it, and nothing deploys. Empty = none. A POST re-declares it (omitted clears); `PUT :verb/code` and rollback preserve it. The server adds the tokens a declared shape implies and a deployer cannot remove them. While a required token is not advertised, running the verb (any path, including composition, hooks and firings) is `501 unsupported-feature`, and discovery, `/openapi.json` and `list_verbs` leave it out |
| `input_schema`, `output_schema` | percent-encoded JSON text of one JSON Schema 2020-12, ≤ 8192 bytes each (ADR-0137, feature `verb-schemas`) | advisory documentation, never enforced; typed in discovery (`inputSchema`/`outputSchema`), `/openapi.json` and the `restact mcp` tools. Self-contained: no `$id`/anchors (also none inside an `x-` extension value; a `$id` property name under `properties` or in `dependentRequired` is fine), none of the earlier-draft `definitions`, `dependencies`, `additionalItems`, `id`, `$recursiveAnchor`, `$recursiveRef` (write `$defs`, `dependentSchemas`/`dependentRequired`, `items`); `$ref` only `#/...` pointers that resolve to a subschema, with only URI-fragment characters raw (percent-encode a space) and no `%2F` (write `~1`). Repeating either parameter, or any deploy parameter with invalid UTF-8, is refused. A violation is `400 invalid-input` naming the parameter and node. A POST re-declares them (omitted clears); `PUT :verb/code` and rollback preserve them. Send only when `service.features` has `verb-schemas` |
| `lang` | source media type | the body's source language; wins over the `Content-Type`, which decides when `lang` is absent (neither is `415`); must appear in `service.acceptedSourceLanguages` or the upload is `415` |
| `fuel` | integer ≥ 1 (0 is `400`) | requested per-invocation compute; **clamped** to the server ceiling; a JS or Python source is re-parsed on every call out of this fuel, so a source over roughly 73 KB (Python) or 185 KB (JS), depending on the source, needs a higher value or it answers `429` at the default (a POST over 163,840 bytes of JS or 65,536 of Python with no `fuel` warns in `warnings`). A verb stopped by a trap or its wall is charged up to 120 fuel per nanosecond of its own run time (its whole grant, for a wall stop at the default wall), so request only what it needs |
| `mem_mb` | integer MiB ≥ 1 (0 is `400`) | requested memory, the total across all the verb's linear memories; clamped; for a JavaScript verb at most 160 MiB takes effect; an overflowing value is `400` |
| `wall_ms` | integer ms ≥ 1 (0 is `400`) | requested wall-clock; clamped (the real CPU-time bound; a root verb's value bounds its whole call tree) |
| `exec` | `public` \| `owner` | sets the verb's `execute` policy only. `public` = anyone may invoke it (with `verb-private-default`, `read` stays `owner`). On a host advertising `verb-private-default` (ADR-0108) a new verb is born owner-only for `read`/`execute`/`write`, so pass `exec=public` if anyone else must call it; any other value, empty included, is `400`. On older hosts anything but `owner` was silently public. A non-owner replacement carrying `exec` is `400` |
| `runs_as` | `caller` (default) \| `owner` | `owner` = setuid-style (feature `runs-as-owner`): executes with the owner's subject-only authority; execute policy still checked against the real caller; billing stays the caller's. Every composed verb that does not itself run as its owner then runs only code its own owner wrote with their own credential: another principal's replacement fails `503` `unavailable`, a delegated write `403` `delegation-bound`, until the owner saves the code again (hooks and schedule or subscription firings work the same way). Each must also belong to the owner itself or to the owner an exact `calls` entry reached when the verb was last saved: a `*:name` pattern or another principal's more specific definition is `503` until the calling verb's owner chooses that verb or the route stops reaching it. Saving a verb records the owner each of its exact routes reaches now, so check who owns each first: a shadow another principal put at a more specific route would be lent your authority |
| `http` | `true` (feature `verb-http-handler`) | declares an HTTP verb: the verb reads the request (`request.method()`, declared header fields) and sets its own status, `Location`, header fields and content type (JS/Python define `handle(input)`; see `script-verb-contract.md`). The server adds `verb-http-handler` to `requires`. A wasm component importing `request`/`response` needs it too (else `400` naming `http`). On a host without the token it is an unknown parameter (`400`) and such a component `403 disallowed-import`. The rows below are refused without it |
| `request_query` | comma list, at most 16 names, case-sensitive, `*` allowed | the query parameters the verb may read (feature `verb-http-query`); each 1-64 of `A-Za-z0-9._~-`, never `input`, `access_token` or a `_` name; `*` accepts and drops the rest (the verb still cannot read them); refused with `verify`; an accessor may not name `meta`/`raw`/`scope`/`after`. A deploy of a `text/html` function without `*` warns. Without a declaration, a call that carries any parameter but `input` is `400` |
| `request_headers` | comma list, at most 16 names, case-insensitive | the request header fields the verb may read; each must be inside `service.httpVerbs.requestHeaders` and off the host's deny list (credentials, proxy assertions, identity headers), else `400` naming `request_headers` |
| `http_produces` | comma list of media types, at most 16 | types the verb may set as its content type besides `produces`; the server-written types (`application/problem+json`, `application/problem+xml`, `text/event-stream`) are refused. A `set-content-type` outside `produces` and this list is `500 invalid-verb-response` |
| `verify` / `verify_secret` | scheme name or `none` / the name of a secret (feature `webhook-verification`) | the host checks a webhook's signature before the verb runs; needs `http=true`, an action, a concrete route and `exec=public`; see `references/verifiers.md` |
| `redirects` | `none` (default) \| `same-origin` \| `listed-origins` | grants `302` (function) or `303` (action) with a `Location`: a path, or under `listed-origins` an absolute `https` URL to an origin the operator listed. An accessor verb takes only `none` |
| `object` / `compose` / `event` / `llm` / `webhook` | `allow` \| `deny` | grant or withhold a gated capability the verb declares (a script declares all the runner imports) — a flag never adds an import. Omitted: `object` and `compose` are granted; `event`, `llm` and `webhook` are **withheld** (send `event=allow` to publish, `llm=allow` to call a model), and the `201` `warnings` names each one withheld this way. `imports` in the `201` lists what the verb holds. A redeploy that omits a flag keeps the stored grant. `deny` is always accepted; `allow` for a capability the server lacks (`webhook`; `llm` without `llm-connector`) is `400`. A call through a withheld capability is `403 forbidden` naming the flag. `llm` is the ADR-0095 typed-connector capability; deploy refuses a `function`-kind **wasm-component** verb that declares `llm` at all, and never grants `llm` to a `function`-kind **source-language** verb either — so `llm=deny` is moot for a function either way. A function never holds `event` either, whatever the flag says: it is not in `imports`, and `event.publish` answers `403 forbidden-side-effect`. The host keeps the declaration across `PUT :verb/code`, a rollback and a policy write, granting it only while the code imports the capability. Each takes exactly `allow` or `deny`; any other value is `400 invalid-input` naming the parameter |

`PUT …:verb/code` and rollback keep an HTTP declaration; a `POST /act/modules` redeploy that omits `http` declares none, with a `warnings` entry, except on a verify-gated verb, which keeps its declaration until `verify=none`.

Success is `201 Created`; its body carries a `warnings` array, empty when the deploy drew none. Deploying over an existing route you own replaces it. On a host
advertising `verb-private-default`, the replacement **keeps the verb's current policy** (`exec`, if
given, overrides `execute` only); change anything else with `PUT …/policy`. Older hosts reset the
policy on an owner re-upload, so re-apply it there.

**Create-only** (feature `verb-conditional-requests`): add `-H 'If-None-Match: *'` to deploy only if
the route is free. An existing verb at that route (an empty segment is refused `400`; `{x}` = `{id}` and `a/:x` = `a:x`, as for
replacement) gives `412 precondition-failed` and nothing changes, or the replacement's `401`/`403`
if you could not have replaced it; of concurrent create-only deploys at most one wins (on PostgreSQL across all nodes, via a cluster-wide
lock; a failed re-read of the route answers `503` and writes nothing).
Any other `If-None-Match` on this endpoint is `400`. Without the feature the
header is ignored, so check discovery first.

**Replace only what you read** (feature `verb-conditional-deployment`): a redeploy states every option again, so it
can undo a change made since you read the verb. Take `deploymentTag` (quotes included) from `GET …/meta` or the last
`201` and send it in `If-Match`. A stale tag is `412` and nothing changes: read `…/meta` again, redo the edit, retry.
`If-Match: *` replaces but never creates; no verb of its own at the route is `412`. The code `ETag` is a different tag
and is `412` here. `exec` with `If-Match`, or both preconditions, is `400`. Without the feature any `If-Match` here is `400`.

**Is this endpoint there?** A host advertising `verb-reference-deployment` (ADR-0108) accepts
`POST /act/modules` as documented here. Older hosts accept it without advertising it, so you may
still try; if the host refuses it as unsupported (`404`/`405`/`501`), tell the user this host does
not accept deployment this way, and do not retry.

## Failure modes

| Status | Cause |
|---|---|
| `400` | bad param (an unrecognised query parameter, `request_headers`/`http_produces`/`redirects` without `http=true`, a header name outside the ceiling, named in `detail`; unknown `kind`/`runs_as`/`exec`, with `verb-conditional-requests`, an `If-None-Match` other than `*`, a malformed `If-Match`, `If-Match` with `If-None-Match` or with `exec`, `mem_mb` overflow, `description` or `verb` over 1024 bytes, `calls` over 256 entries, an entry over `RESTACT_MAX_ROUTE_BYTES` or one no call can match, a control, format or blank character in `verb` or `calls`, `produces` over 256 bytes, a *function* declaring a call to an action — `invalid-call-graph`) |
| `400` | `verify` refused: not an action, a pattern route, a reserved accessor or lifecycle leaf, `redirects` other than none, an anonymous owner, `exec` not public, no `http=true`, `requires=object-cas` or `requires=object-remove-if` on any HTTP verb, `llm` granted (deploy a receiver with `llm=deny`), or `verify=none` on an owner-run verb without `runs_as`; `403` `secret-denied`, `secret-not-bound` or `secret-too-short` for the secret (see `references/verifiers.md`) |
| `401` | anonymous mutation on an authed server — send a bearer token |
| `403` | not the owner of the existing route/object, or an owner the object's `$policy.write` leaves out (`strict`); or a wasm import outside the allow-list or one the host does not provide (`disallowed-import` — no world offers `wasi:sockets`, and `wasi:filesystem` is linked with no directories) |
| `412` | `precondition-failed` — `If-None-Match: *` and the route already holds a verb (feature `verb-conditional-requests`), or an `If-Match` that is not the verb's current `deploymentTag` (feature `verb-conditional-deployment`) |
| `409` | object-binding `strict`: the target object doesn't exist, or it isn't yours and you may not read it (a redeploy or a rollback that the verb's rules refuse you gets this too) — `PUT /act/<obj>` first |
| `413` | module/source over the size cap (`payload-too-large`) |
| `415` | `unsupported-language` — no runner registered for the language in `lang` or the `Content-Type`, or the upload has neither |
| `422` | `invalid-source` — the JS/Python failed the deploy-time parse; `detail` carries the engine message + line |
| `503` | `unavailable` + `Retry-After` — the syntax check timed out (host busy / very large source); nothing stored, the source was not judged: retry the same upload |

## Binding modes (check `service.objectBinding`)

- `implicit` (default only when the host has no authentication configured): verbs and object data are independent planes. An authenticated host defaults to `strict`.
- `strict`: deploy requires the object to exist (`409` otherwise) AND be owned by the deployer, who must also be allowed to write it (`403` when its `$policy.write` leaves the owner out). `DELETE /act/<obj>` cascades to every
  verb anchored at the object (bound to it, or an `{id}` pattern beneath it); it is refused whole, `403` (`404` if you
  cannot read the object), unless you could remove every one directly (`manage` on the verb, plus owning and writing the
  object). The object goes first, with the `shared` values at its path and at the `{id}` patterns directly anchored at it (a
  removed verb's too, not a native's): after a `503` either no object or verb was removed, or the object is gone and any
  verb not yet removed remains. Repeat the `DELETE` to remove those: with no object there it clears the same values and
  needs only `manage` on each (else `404`).
  While one runs as its owner or has the invoker grant, the delete is `409` `object-binding` (`restact_blocking_verbs`):
  delete that verb first (with no object at the path, create it again before that). With objects stored below the path,
  it is refused the same way for a verb with a data property that is `shared` or not readable by `public`: declare that
  property `scope: instance`, `read: ["public"]` first (if another verb's rule blocks that write, the detail says what
  to do). `?_cascade=refuse` (feature
  `delete-refuse-cascade`) refuses the delete while any verb would go.

## Requesting limits sensibly

The server clamps every request to its own ceilings, so ask for what the verb
needs and let the clamp protect the host. Read back the *effective* limits from
`GET /act/<obj>:<verb>/meta` after deploying.

## Hook names must be actions

Any name of the form `on` plus an uppercase letter (`onCreate`, `onFoo`) is a hook name. Deploy it with
`kind=action`; as `kind=function` it is refused `400`. Only `onCreate`, `onChange` and `onDelete` are fired
by this host and get the owner-only treatment below. `on`, `online` and `onboardUser` are ordinary names.

## Lifecycle-hook code is owner-only

Replacing the code of a lifecycle hook (`onCreate`, `onChange`, `onDelete`) is owner-only for every
caller, whatever `$policy` grants: a non-owner's `POST /act/modules` redeploy, `PUT …:verb/code`
or `POST …:verb/rollback` on a hook answers `403 forbidden` (under `strict` object binding `409`
`object-binding` if they may not read the object). A `write` grant in the hook verb's own
`policy` does not let the grantee change what the hook runs as the owner. No discovery token gates this.
