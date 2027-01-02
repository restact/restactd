# HTTP API

For your first request, follow the [Quickstart](start/quickstart.md). Use this reference to find the method, path, headers and response for a request to restactd. The [REST:ACT specification](https://github.com/restact/restact) defines the protocol.

| I want to | Where to look |
|---|---|
| Find available verbs and features | [Discovery](#discovery) and [feature flags](reference/features.md) |
| Call a verb | [Run a function with GET](#run-a-function) or [run an action with POST](#run-an-action) |
| Measure the fuel a call used | [Compute per call](#compute-per-call) |
| Store or find data | [Read and write objects](#data-plane-the-noun), [store binary values](#binary-object-values) or [query a collection](#object-collection-get-act-and-queries) |
| Keep a credential for webhooks and outbound calls | [Secrets](#secrets) |
| Publish a verb and control access | [Deploy a verb](#deploy-a-verb) and [edit its policy or code](#verb-properties) |
| Limit writes or retry safely | [Write scope](#write-scope-invocation-write-scope), [conditional requests](#conditional-requests) and [idempotency](#idempotency) |
| Follow work over time | [Event streams](#event-streams-sse), [async operations](#async-operations) and [schedules and subscriptions](#schedules-subscriptions-and-tokens) |
| Diagnose a failed request | [Problem details](#errors--rfc-9457-problem-details) and [troubleshooting](operate/troubleshooting.md) |

The data and verb API is under `/act`. The host also serves `/healthz`, `/readyz`, the discovery
document, `/openapi.json` and `/operations` at the root, `/mcp` when `RESTACT_MCP=1`, `/secrets` when
`RESTACT_SECRETS_URL` is set, and the
operator routes under `/admin` when their variables are set. It serves no website. Unrouted paths return `404`.

> **Base URL.** Append each path in this reference to the server's base URL as text. This preserves any path prefix (restactd's prefix is empty). Resolve `Location` (including on a `202` response) and `service.openapi` against the URL of the request that returned them.

> **`curl` + `{id}` patterns.** When a route contains literal braces (bound-verb patterns), pass
> `-g` (globoff) or URL-encode them as `%7Bid%7D`, or curl mangles the path.

## Addressing

You can address an object, a verb on that object, or a property of the verb.
The same rule applies recursively because a verb is itself an object with properties.

```text
/act/<obj>                     the object's data (the "noun")
/act/<obj>:<verb>              the verb (bare form = invoke)
/act/<obj>:<verb>/<property>   a property of the verb (code, policy, meta, …)
```

A verb's binding determines what `<obj>` looks like:

| Binding | Route example | Matches |
|---|---|---|
| **Entity** | `docs/{id}:wordCount` | `docs/42:wordCount`, `docs/anything:wordCount` |
| **Collection** | `docs:bulkImport` | `docs:bulkImport` |
| **Unbound** (service root) | `:bulkImport` | `/act/:bulkImport` (operator-only to deploy on an auth host) |

`/act/docs/:wordCount` is the same route as `/act/docs:wordCount`; the host rewrites it to the second form first, on a request, a deployment's `verb=` and a `calls=` entry alike.

When you invoke `:ping` on `docs/42`, the host looks for the verb on `docs/42`, then on
`docs`, then at the root. It runs the first match. The original object remains the target
even when the host finds the verb on a parent.

**A leading `/` in a name.** A route or an object path written into a message is a name, not a URL, and is written
with no leading `/`. Given one that begins with `/`, the host reads it as the same name without that `/`, before
it decides authorization, compares or stores it. It removes one only (`//ws/1` is refused) and never
writes it back: a policy sent with `readers:/reports/q3` reads back as `readers:reports/q3`, and a
`Restact-Write-Scope` echo carries no leading `/`. This holds for a path a verb passes to the `object`
interface or composes, a native verb's paths included, the `route`, `path` and `prefix` arguments of the `/mcp`
tools, an event topic in `publish` and in a subscription, the path of a `readers:<path>` matcher, a member of
`Restact-Write-Scope` and the `prefix` of the object listing and of a verb's `query`. A lone `/` is the empty
listing prefix, and is refused as a `readers:` path and as a write-scope member. A path in a request URL is not
such a name: `/act//ws/1` is still refused.

## Verb taxonomy

| | Pure (no side effects) | Side-effecting |
|---|---|---|
| **Name** | Function | Action |
| **HTTP method** | `GET` (safe, cacheable) | `POST` |
| **Composition** | chains freely | chains only when declared |

The host enforces the method: a `POST` to a function, or a `GET` to an action, returns **`405`**.
A `PUT` on a verb's own address is refused and stores nothing. Create a verb with `POST /act/modules`, and edit
the code of one with `PUT` on its `/code`.

## Invocation plane

### Run a function

```sh
GET /act/<obj>:<fn>
```

Send input in the request body or in the `?input=` query string. If you send both, the host
returns `400 invalid-input` before running the verb, even if `input` is empty. This keeps a cache
from storing a response based on the body under a URL keyed by `?input=`. The same rule applies
to an accessor `GET` (`:get`, `:list`) on an object path.

```sh
curl -X GET --data-binary 'count a b c'        localhost:8080/act/text:wc      # body
curl -X GET 'localhost:8080/act/text:wc?input=count%20a%20b'                   # query string
```

`?input=` is part of the request target, which is limited to 64 KiB (path and query together, as sent),
so larger input goes in the body. See [Request line and header limits](#request-line-and-header-limits).

#### Query parameters on a verb call

A verb call takes `input` and nothing else unless the verb declared more. Any other name is refused `400`
`invalid-input` before the verb runs, with `errors[0].source.parameter` naming the offender (the first of the
request-only refusals, `access_token` and `_` names, else the first undeclared name in request order). This is a rule of the core, on every host, with no
feature token and no switch.

| Name | Answer |
|---|---|
| `access_token` | refused whenever sent: send the credential in `Authorization` |
| a name starting with `_` | refused: the prefix is reserved for the protocol, and a verb call takes none |
| `input` on an action | refused: an action's input is its request content |
| a name an HTTP verb declared in `request_query` | accepted, and a repeat is accepted too; the verb reads it |
| any other name | refused, unless the HTTP verb's `request_query` holds `*`, which accepts and drops it |
| a verb that is not an HTTP verb | takes only `input` |

Names are compared after decoding (`+` is a space, `%5Fx` is `_x`), case-sensitively. A declared parameter whose
decoded value is not UTF-8 is `400`. The order matters: `access_token` and `_` names are refused as soon as the
request is authenticated; every other refusal comes after the execute, kind and per-tenant quota checks, so a
caller who may not run the verb gets the `403`, `404`, `405` or `429` it would get without the parameter, and learns
nothing of what the verb declares. The refusal also comes before a keyed replay, an async `202` and a signed
delivery's replay claim, so a re-sent request with an added parameter is `400`, not the stored answer. For the same reason a request with a
query gets the `503` of a `readers:` rule that cannot be checked, not the stored answer or a `202`. An object path
has its own list: see [Query parameters on an object path](#query-parameters-on-an-object-path). A verb's
properties (`…:verb/code` and the others) [take none](#query-parameters-on-a-verb-property).

#### Query parameters on an object path

A request to an object path or to `GET /act` takes only the names below. Any other name is refused `400`
`invalid-input`, with `errors[0].source.parameter` naming it, and nothing is read back, written or deleted.

| Request | Names it takes |
|---|---|
| `GET` or `PUT` of an object, answered by the server itself | none |
| `DELETE` of an object | `_cascade` ([refusing the cascade](#refusing-the-cascade-delete-refuse-cascade)) |
| `GET /act` (the listing) | `prefix`, `pageSize`, `pageToken`, `filter`, `readMask`, `read_mask` |
| `GET ?meta=policy` | `meta`, `raw` |
| any other `GET ?meta=` | `meta` |
| a `GET` that opens an event stream | `scope`, `after`, `ephemeral` |
| served by a function accessor (`:get`, `:list`) | `input`, and the names the verb declares in `request_query` |
| served by an action accessor (`:update`, `:set`, `:create`, `:delete`) | the names the verb declares in `request_query` |

Only an [HTTP verb](#http-verbs) declares names, and a `*` in its `request_query` accepts and drops the rest
(`input` on an action accessor stays refused). `access_token` and every name that starts with `_` are refused
on every request here, except `_cascade` on a `DELETE`, which the server takes itself and does not pass to an
accessor. A name used outside its row, such as `meta` on a `PUT` or `after` without a stream, is
an unknown name. `HEAD` is judged as `GET`. With no accessor, `PATCH` and `POST` are `405`
whatever the other names are. `OPTIONS` does not read the query. A repeated name is accepted: the server's own
handling reads the last value and `request.query` the first.

What the request alone decides (`access_token`, `_` names, a bad value of `_cascade`, and every name on a `?meta=`
read, a stream or the listing) is refused after authentication and the caller-level refusals, before the object is read. Everything
else is refused only after authorization: for a plain `GET`, `PUT` or `DELETE` after the read, write or delete
check and before `If-Match` and `If-None-Match`, and for an accessor after the execute, kind and quota checks.
So a caller with no authority for the request gets the same answer with or without the parameter.

A shared link to a stored page or image that has gained a tracking or cache-busting parameter, such as
`utm_source` or `?v=2`, is refused too. To accept such links, serve the object with a `:get` accessor that is
an HTTP verb and declares `*` in `request_query`.

### Run an action

```sh
POST /act/<obj>:<action>
# with the demo verb seeded (RESTACT_SEED_DIRS naming examples/, or `make run`)
curl -X POST --data-binary 'echo hello' localhost:8080/act/demo:run
```

By default, the host waits for the action to finish and returns the verb's output in the response body (`200`).
To check the result later, send `Prefer: respond-async` on the action `POST`. The host returns
`202` with `Location: /operations/{id}`. Follow that URL as described in
[Async operations](#async-operations). If the host has authentication configured, anonymous callers
always get the synchronous result.

You can limit what an action or function writes with
[`Restact-Write-Scope`](#write-scope-invocation-write-scope).

### HTTP verbs

A verb deployed with `http=true` (feature `verb-http-handler`, offered when discovery lists the token) answers
with a status, header fields and content type of its own; [Authoring verbs](authoring-verbs.md#http-verbs-status-header-fields-and-redirects)
shows how to write one. What a client sees:

- **Status.** A function answers `200`, `204`, `400`, `403`, `404`, `409`, `410`, `415` or `422`, and `302` when
  deployed with a `redirects` grant. An action may also answer `201`, `202` and, with a grant, `303`. The host
  refuses every other status the verb sets (`1xx`, `401`, `407`, `408`, `429`, `5xx`, `304`, `412`, ranges, other
  redirects) with `500` `invalid-verb-response`, whose detail names the rule and never the verb's value. An
  accessor narrows the table by its name (`201` from `create`, `204` from `create`, `update`, `set` and `delete`,
  never `302` or `303`).
- **Header fields.** The verb may set only `Content-Disposition` (rebuilt by the host), `Cache-Control` (a function:
  `no-store` and `must-revalidate` only), `Content-Language` and `Location`, at most 8192 bytes together. It reads
  only the request header fields it declared in `request_headers`, inside the ceiling in
  `service.httpVerbs.requestHeaders`, and only the query parameters it declared in `request_query` (feature
  `verb-http-query`; see [Query parameters on a verb call](#query-parameters-on-a-verb-call)).
- **`Location`.** Sent only with `201`, `302` or `303`, and required by the last two. A path, or with
  `redirects=listed-origins` an absolute `https` URL to an origin the operator listed. With feature
  `verb-relative-location` a relative reference also (`orders/17`, `./orders:view`; one whose first segment holds
  `:` must begin `./`), resolved against the request URL (the route with no query in a composed call, hook,
  accessor or facet frame) and held to the same rules. The host sends the resolved path, query and fragment it
  checked, never the verb's text. For a link in the body, every verb reads the API root's path with
  `host.api-root` (feature `host-api-root`), always `/act` here.
- **Caching.** A function answers `Cache-Control: private, no-cache` (plus the verb's `no-store` or
  `must-revalidate`) and `Vary: Authorization` with the declared request header names. A weak `ETag`, `If-None-Match`
  and `If-Match` apply to a function's `200` only. An action answers `no-store`. `Prefer: respond-async` is ignored.
- **Failure.** A status of `400` or more discards the verb's writes, hooks and events; its body is still served.
  A composed HTTP verb that answers `400` or more fails the caller with the `invalid-input`, `forbidden`,
  `not-found` or `conflict` code its status names.
- **Discovery and OpenAPI.** The verb's descriptor carries `httpVerb` (`requestHeaders`, `requestQuery`, `produces`, `redirects`),
  and `/openapi.json` lists the statuses its kind and grant admit, its declared request header fields as header
  parameters (not `Accept`, `Content-Type` or `Authorization`), its declared query names as query parameters and a `Location` response header on `302` and `303`.
- **MCP facet.** `call_function` and `call_action` answer with `structuredContent` `{status, location?, body?}` at every status; `400`
  and above is a tool error that opens "the verb answered NNN". A body that is not UTF-8 has no `body` member and
  follows as one base64 content item.

### Store failures at commit

A store failure while a verb's buffered writes commit (a reload, a write, or a write lock that cannot be
taken) fails the call with `503` `unavailable`; the caller never sees success for a write that did not
happen. No lifecycle hook, change event or provenance stamp follows the failed write.

- `atomic-invocation`: a reload or lock failure stores nothing. The write set commits in one transaction
  on PostgreSQL. On the filesystem store a write error rolls the whole batch back, so a refused commit
  leaves none of the writes. A `503` can still mean an unknown outcome when the store could not put rows
  back, and after a crash mid-commit some of the writes can be in place.
- `conditional`: the bound object and the verb's shared scope are stored together, so a failed write stores
  neither; on the filesystem store the exceptions above hold here too. A call that also deletes its object commits
  the delete first. Each `set-at` has already committed at its call, so a retry can re-apply it.
- At `atomic-invocation` the events a verb publishes wait for its commit too. They go out after it, in call order, and a
  verb that fails or whose commit is refused sends none. At `conditional` an event goes out at the call.
- An event that waited is not sent when the same call deletes its object. When the call changes a property that the
  object's `$policy.read` names with `prop:`, its events on that object are withheld and the topic gets one `gap`.
- Composed frames commit per frame in both modes, and send their events with their own commit.
- An HTTP verb (`http=true`) commits like `atomic-invocation` at every level, and a status of 400 or more discards the
  write set, the hooks and the events it buffered. A composed HTTP verb, or one fired by a hook, schedule or subscription, that
  answers 400 or more fails with `invalid-input`, `forbidden`, `not-found` or `conflict` (the status names which), and an
  accessor that is an HTTP verb answers the data plane with its own status and header fields and sees the request's method.
- A write that a declared property's `final`, `acl` or `maxBytes` refuses at commit answers `409`
  `property-final`, `403` `forbidden` or `413` `object-too-large`, and commits none of the frame's buffered writes. A `503`
  `unavailable` with `Retry-After: 1` there can mean that the property moved between `instance` and `shared` scope during
  the call, or that its declaration was removed and none applies any more: none of those writes commit, and the request
  can be sent again.
- A held `update-at` whose object was deleted before the commit answers `409` `conflict`, and none of the call's
  held writes is stored.
- A call that read a `shared` property and writes a `shared` one answers `409` `conflict` when a value it read from the
  same shared record has changed since. None of the writes it still held are stored. Send it again
  ([Count in a shared property](guides/object-data.md#count-in-a-shared-property)).
- A held write that the object itself refuses at the commit ends the call with the code the same write gets when it is
  made: `403` `forbidden` (its `$policy`, or governed creation), `404` `not-found` for a caller who may not read the
  object, `413` `object-too-large` (a size cap) or `422` `invalid-input` (the path is too deep, holds a hidden
  character or has a segment that starts or ends with a space). The detail is fixed and names neither the object nor a
  size. None of the writes the call still held are stored, and a delete held with them deletes nothing. Writes to other
  objects that were already stored at the call stay.

## Data plane (the noun)

With the `data-plane` feature, use the object path without a `:verb` suffix to read or write the object's data.

```sh
PUT /act/docs/architecture        # store a JSON object of properties; a null member removes one
GET /act/docs/architecture        # -> {"document": "# Architecture…", "title": "…"}
```

```sh
curl -X PUT -H 'Content-Type: application/json' \
     --data-binary '{"document":"# Hello\n\nbody"}' localhost:8080/act/docs/page   # -> 201 (204 on a later PUT)
curl localhost:8080/act/docs/page          # -> {"document":"# Hello\n\nbody"}
```

`GET` returns the properties the caller may read; `PUT` merges its members, each stored typed (feature `typed-values`: a string, number, boolean, array or object, returned as sent), and a top-level `null` member removes that property (feature `put-null-removes`; a `null` for an unset property changes nothing, `"$policy": null` removes the object's own policy (below), for `$owner` or any other `$` attribute it is `400`, and for a set `final` property `409` `property-final`). Numbers follow I-JSON: finite, and a whole-number value within ±(2^53−1), so `1e21` is `400` `invalid-input` (an integral double folds to an integer and `-0` to `0`; send a larger value as a string). Nesting deeper than 64 levels is `400`. `$` members keep their shapes: `$policy` may be a JSON object (stored and served as a JSON string via `?meta=policy`), a non-string `$owner` or any other `$` member is `400`. The `ETag` is an opaque keyed tag over the readable map plus the object's own stored `$owner` and `$policy`, so a policy write, a policy removal or an owner reassignment changes it (a non-empty body needs a `Content-Type`: `application/json` or a `+json` type for a merge, else the value's own media type), honoring
per-property write ACL and `final`. A string or member name holding U+0000 (in a value or as a property name) is `400` `invalid-input`, on every store, and nothing is written. `GET` of an object with no stored data is `404`. A JSON object read carries `Cache-Control: no-cache` (`private, no-cache` for a signed-in caller) and `Vary` over the identity headers the host reads. On a path no `:update` accessor serves, a `PUT` with a non-empty body and no usable `Content-Type` (none, a blank media type, or one that is not a single `type/subtype`, or has a comma anywhere in it) is `415` `invalid-input` and writes nothing; more than one `Content-Type` line is refused the same way whatever the body. An accessor receives the body unparsed. A `PUT` that creates the object answers `201 Created` and one that replaces or merges into an existing object answers `204 No Content`; neither carries a body. `DELETE` removes the object (`204`). Where the server keeps its event log past a restart (on PostgreSQL, or with `RESTACT_DURABLE_EVENTS`) and cannot write the deletion to it, the `DELETE` is refused `503` and nothing is deleted, with events switched off too. A caller who may not read an existing object gets the answer an absent one gets: `404` from `DELETE`, and from `PUT` the answer the same `PUT` gets at an absent path (the creation rules' refusal where they refuse it, else `404`, and nothing is written); a caller who may read it but not change it gets `403`. `POST` and
`PATCH` go to an accessor verb (`:create`, or `:set` then `:update`) and answer `405` without one. This is the data that [object-capable verbs](authoring-verbs.md#acting-on-object-data)
read and write via the `object` interface.

When a property's declaration changes while a `GET` of the object or a listing runs, the server reads the object again
under the new declaration. After three such changes in a row it answers `503` `unavailable` with `Retry-After: 1`. Send
the request again.

Under strict object binding (`service.objectBinding`), `DELETE` also removes every verb anchored at the object: those bound to it and the `{id}` patterns beneath it. For each of them it needs what `DELETE /act/<verb>/code` needs, that is `manage` on the verb, ownership of the object and write access to it. Otherwise the whole delete is refused `403`, or `404` for a caller who may not read the object, and the refusal names a verb only if the caller's discovery shows it. While the delete would remove a verb that runs as its owner (`runs_as=owner`) or has the invoker grant, it is refused `409` `object-binding` and removes nothing. `restact_blocking_verbs` lists those verbs, sorted, at most 16; an array of 16 may be incomplete. Delete each with `DELETE /act/<verb>/code`, then the object. Other verbs, lifecycle hooks and verify-gated verbs included, go with the object. No parameter or switch lets the `DELETE` remove an elevated verb.

While an object is stored below the path and a verb the delete would remove declares a [closed data
property](#keeping-a-closed-data-property), it is refused `409` `object-binding` the same way, and
`restact_blocking_verbs` lists that verb too. Declare each such property with `scope` `instance` and `read`
`["public"]` (`PUT /act/<verb>/props`), then delete the object. Where that write is refused because another verb's rule
overlaps, the `detail` says what to do instead.

The object and the `shared` values at its path and at the `{id}` patterns directly anchored at it are removed first, in one step, and then its verbs. Those values go also where the verb that stored them is already removed; a native verb keeps its own. If the store fails on the way the answer is `503`: either no object or verb
was removed, or the object is gone and any verb not yet removed is still deployed. Repeat the `DELETE` to remove those.
When it is a verb that could not be removed, the `onDelete` hook still runs, once. At a path that holds no object the
`DELETE` removes the verbs still bound there, clears the same values, and needs only `manage` on each; without it on every one of them the
answer is `404`. The `409`s above apply there too. A closed property is opened as above, without the object. For a verb
that runs as its owner or has the invoker grant, create the object again, delete the verb, then delete the object.

Objects below the deleted one stay.

#### Refusing the cascade (`delete-refuse-cascade`)

`DELETE /act/<obj>?_cascade=refuse` asks that no verb be removed with the object. While the delete would remove any
verb, it is refused `409` `object-binding` and removes nothing, and `restact_blocking_verbs` lists every such verb,
sorted, at most 16. A verb deployed while the request runs counts. With no verb to remove, the delete is the usual
`204`. Under `implicit` binding a `DELETE` removes no verb, and a `:delete` accessor cannot remove one either, so the
parameter has no effect on them.

The only value is `refuse`. Any other, or two different ones, is `400` `invalid-input` naming `_cascade`. The
parameter changes no answer decided before this refusal: a caller refused for lack of authority, or by a failed
precondition, gets the same answer with it. Check that discovery advertises the token before sending it: a server
without the feature may not refuse a parameter it does not know, and would then delete the verbs.

The parameter belongs to the object. On a verb property, such as `DELETE /act/<obj>:<verb>/code?_cascade=refuse`, it is
`400` `invalid-input` with any value, as [every parameter is there](#query-parameters-on-a-verb-property), and nothing
changes: ignored, it would remove a verb for a client that asked for the opposite.

Boundaries:

- **The first writer owns the object.** Undeclared properties follow the effective object policy.
  A declared property's ACL can further restrict access, `final` makes it write-once and
  [`maxBytes`](#property-size-limits) limits the size of its values. A read ACL hides the value, not the write: see [Event streams](#event-streams-sse). Without authentication everyone shares the `anonymous` identity,
  including ownership of objects it creates. With it, a caller who is not signed in is no owner of a
  [seeded object](seeding.md#what-the-host-does) for a write or a delete, inside a verb too. See [Configuration](configuration.md#security).
  With `RESTACT_CREATION_ALLOW` set, only the accounts it lists may create an object where no governing anchor reaches
  the path: any other caller gets `403` `forbidden`, `creating '<path>' is limited to the accounts the operator allows (RESTACT_CREATION_ALLOW)`, also for a path that holds an object the caller may neither read nor write.
- **Inherited values are bounded.** When the inherited values and declared defaults the caller may read take more than 32 MiB once parsed, `GET`, `HEAD` and a write that sends `If-Match` (or an `If-None-Match` other than `*`) answer `507` `memory-limit`. A verb bound to the object is not refused: past the bound, each `get` resolves its value when asked, and repeated gets may then see a concurrent write. A `runs_as=owner` verb, a verb it composes, a hook, and a schedule or subscription firing read an inherited value each time they ask ([Inherited values](guides/object-data.md#inherited-values)).
- **An accessor is not a read boundary.** An accessor's `execute` policy governs only the method it serves. Every other path (a verb's `get-at`, `get-many-at`, `get-bytes-at` and `query`, the `GET /act` listing, an event subscription, `?meta=`, a sub-token `GET`, `readers:`) reads under the object's `$policy.read` and property ACLs (a listing, `query` and a subtree subscription also under its `$policy.list`), and a write accessor has the same relation to `$policy.write` and `delete`. To keep data private, set `$policy` on the object or under a governing anchor; the accessor shapes the response and does not guard the data. See the `Restact-Warning` advisory under [Deploy a verb](#deploy-a-verb).
- **Object policy + ownership.** Two `$`-prefixed fields are client-writable
  through the data plane (every other `$`- or `@`-prefixed member is in a reserved namespace — `400`, nothing stored, and that includes a `null` member):
  - `$policy` — a `{read, write, delete, publish}` baseline policy (canonical matchers; [`publish`](#who-may-publish-to-a-topic) also takes `code:` entries) with an optional [`list`](concepts/identity-and-authority.md#who-finds-an-object), `inherit` and [`create`](concepts/identity-and-authority.md#who-may-create-below-a-folder).
    An object without one is read, written and deleted by its owner only; one that `anonymous` owns is readable by everyone.
    With `"inherit": ["read"]` (feature `object-read-inheritance`), whoever the `read` list admits may also read the objects
    below that have no `$policy`; the nearest object above with a `$policy` decides. `["list"]` hands down who may list them
    (feature `object-list-policy`), and `["read", "list"]` hands down both. In the `read` list of an object's own `$policy`,
    [`inherited`](concepts/identity-and-authority.md#share-what-is-below-a-folder) (feature `inherited-matcher`) stands for whoever a folder above
    lets read the object; in any other list it is `400` `invalid-input`. `"inherit": true` governs everything
    below and needs `RESTACT_POLICY_INHERITANCE`. `false` is the default. A form the host does not apply, `["read"]` below a
    governing anchor included, is `400` `invalid-input`. In a `$policy` with `"inherit": true`, `create`
    (feature `object-create-policy`) says who may create an object below, at any depth; without it `write` does.
    It is exact and takes no `inherited`, `readers:` or `creator`. It gives no right over an object that exists.
    A refused creation is `404` to a caller the anchor does not let read, else `403` `forbidden`. In `write` and
    `delete` of such a policy, `creator` (feature `creator-matcher`) admits the recorded owner of the object written
    or deleted, never an anonymous one, while `owner` stays the anchor's owner. It gives no right to define or
    remove a verb on the object or to set a `$policy`. Without `"inherit": true`, either word is `400`
    `invalid-input`, and so is `creator` in any other list. Both need `RESTACT_POLICY_INHERITANCE`. A `$policy` is set only by the object's
    owner (the governing anchor's owner under inheritance, including for a descendant that is itself a governing anchor: a nested anchor's policy is managed by the anchor above it, not by its own owner; an ownerless object is owned by `anonymous`), who needs no `write`
    grant for it. It must name `read`; an omitted `write` or `delete` is owner-only. Each list it sends holds 1 to 64 known matchers of at most 512 bytes; anything else, `{}` and an empty list included, is `400` `invalid-input` that names the list or member, and nothing of the request is stored. In a stored policy a missing or empty `read`, `write` or `delete` list admits only the owner; without `publish` the [server's default](#who-may-publish-to-a-topic) applies. A caller who may read the object and is not the owner gets `403`; one who may not read it gets `404`. Below an anchor, the anchor's owner names `read`, `write` and `delete` on an object that somebody else owns: a list left out is `400` `invalid-input`, and `owner` in that policy is the object's owner, not the anchor's. Read it back with `GET /act/<obj>?meta=policy` (the **effective** policy +
    `$owner`, `create` when the policy that applies has one, `readFrom`, the folder's path, when a folder above supplies the `read` list, and `listFrom` when one supplies the `list`; answered only to whoever may set `$policy`; any other caller, an anonymous caller once authentication is configured, or a missing object is
    `404`), or `?meta=policy&raw=1` for only the lists the object's own `$policy` sets (an unset list is left out, and the answer is `{}` for an object without a `$policy`). The effective view shows the `publish` list that governs, the server's default included, and leaves it out while eventing is disabled; `raw=1` shows only a stored list. The `?meta=policy` response carries no `ETag`: the effective view can change without the object's tag changing (an anchor's policy, a folder's `read` or `list`, the defaults). To edit a policy without losing a race, `GET /act/<obj>` and keep its `ETag`, then `GET /act/<obj>?meta=policy&raw=1`, then `PUT` the new `$policy` (or `"$policy": null`) with `If-Match: <that ETag>`, and on `412` start again. Read the tag first: one read after the policy could describe a later policy than the one you edited.
    A `prop:<name>` matcher (feature `prop-matchers`) admits each subject the object's `<name>` property names: one name, or a list whose text elements are compared exactly. On a governing anchor the list covers everything below that has no policy of its own. Whoever may write the property decides who gets in. A verb cannot change such a list (`403` `forbidden`); a client does with a `PUT`.
    `"$policy": null` (feature `put-null-removes`) removes the object's own policy, so it falls back to its governing anchor's policy, or to the defaults with the readers a folder hands down. It needs the authority a `$policy` rewrite needs, and is refused under the connector prefix (`422` `connector-birth-ungoverned`), and with `RESTACT_GOVERNED_CREATION=1` at a path no anchor governs (`403`). A verb that creates, changes or deletes an object under the connector prefix gets that `422` too, whoever it runs as.
  - `GET /act/<obj>?meta=provenance` (feature `object-provenance`) returns
    `{created, updated}`, each `{subject, actor?, at}` — who created and last wrote the object
    (every committed mutation, `$policy`/`$owner` and blob writes included), `actor` only for a
    write made under delegation, **never a grant id**; `at` is RFC 3339 UTC to the second. It is
    read-gated by the object's own `read` (a denied or missing object answers as a `GET` does,
    `404`), never part of the representation.
  - `GET /act/<obj>?meta=access` (feature `object-access-read`) returns the caller's own access to the object,
    `{"read": true, "write": <bool>, "delete": <bool>, "manage": <bool>}`, so a client can show or hide a control
    without trying the change. Each member is the decision the matching request would meet, made now for the caller
    and credential that ask. `write` is the object's `write` policy (its own, a governing anchor's or the default),
    the grant a `PUT` of an undeclared member needs; `creator` in `write` or `delete` counts for the object's owner, and nothing here says who may create; `delete` is its `delete` policy, and for a governing anchor also the authority to write its `$policy` that `DELETE` needs (a `409` for stored descendants is not part of it, and neither are the rules for the verbs a `DELETE` would remove under strict binding, so the `DELETE` can still be refused); `manage` is whether the caller
    may set `$policy`, the decision a `$policy` write gets, and holding it also admits `?meta=policy`. A row with neither
    `$owner` nor `$policy` counts as not yet created, so `write` and `manage` also need the creation rules to admit the write: the
    marked anchor's `write` policy (never its `create` list), or, under governed creation with no anchor, a write that carries its own `$policy`
    (`manage` is decided for a write that does). `read` is always `true`, since a caller who may not read the
    object, a missing object and a caller who may write but not read all get the `404` a `GET` of the path
    gives (a `503` when the store or the governing policy cannot be read). A caller who may list the object but not read it gets `403` `forbidden`. A client ignores members it does not know.
    `write`, `delete` and `manage` are also `false` for an anonymous caller once authentication is configured, for a
    read-only delegated grant, and for a request whose `Restact-Write-Scope` does not hold the object's path (the
    response carries the field back as on any `/act` request). A path-scoped sub-token is refused `403`, as for every
    `?meta=` facet. The answer is advisory: it covers the object-level policy only, so a request can still be refused
    by a declared property's `acl` or `final`, a precondition, a quota, the `strict`-mode delete cascade, the
    ancestor-creation guard, a connector-prefix rule, or an accessor verb serving that method, and it
    can change the moment it is sent. It carries no `ETag` and `Cache-Control: no-store`, and a precondition header
    (`If-None-Match`, `If-Match`) is ignored, so a reader gets the `200` and any other caller the `GET`'s refusal.
    A host that does not advertise the feature answers `400` `invalid-input` (unknown meta facet), so check
    discovery first.
  - `$owner` — **ownership is fixed**: no write changes it. `PUT /act/<obj> {"$owner":"<subject>"}`
    is admitted only from the object's current owner **and** only when the value equals that owner
    (after the usual trim), which is a no-op, so a GET-then-PUT keeps working. Any other value, or any
    other caller, is `403` and the write changes nothing; an empty or non-string `$owner` is `400`.
    There is no transfer: *grant* access with `$policy` instead (sharing lends access without moving
    the owner), and copy an object to give someone their own. An operator can recover ownership with
    [`POST /admin/reown`](#operator-ownership-recovery-post-adminreown). A creating write by an
    authenticated caller that carries `$owner` stays `403`, because an absent object's effective
    owner is `anonymous`. An object a verb creates with a bound `object.set` records the frame
    principal as its owner, and no write records an owner on an existing ownerless object. An
    ownerless object's `$owner` is restated, and outside a governing anchor its `$policy` set, as if `anonymous` owned it, so a named
    caller is refused; data-member writes to it claim nothing. With a `$policy` of its own it is an existing object: that policy decides its reads, data-member writes and `DELETE`, and `owner` in it admits no authenticated caller. Without one it counts as not yet created: a governing anchor's write policy, never its `create` list, must admit the caller, and its `owner` matcher means the anchor's `$owner`. With no governing anchor the write is admitted, except under `RESTACT_GOVERNED_CREATION=1`, which refuses it with `403`. The bound `object.set` and the foreign `set-at` follow the same rule. `RESTACT_CREATION_ALLOW` is asked only where nothing is stored, so it does not affect these writes to a stored object. A creation with no `$policy` of its own below a governing anchor and a `DELETE` of that anchor run one after the other; if the anchor changed first, the creation is refused `409` `conflict`, or by governed creation when it is on and no anchor is left. With authentication configured too, a creation also runs one after the other with the creation of a parent path that has no object yet, and can be refused `409` `conflict` when a parent changed during the write; retry (see [Errors](#errors--rfc-9457-problem-details)).
- **`shared`-scoped properties are not writable here** (`403`) — they're single-valued on the
  definition object; write them through a verb's `object.set`. They're also excluded from `GET`
  (they aren't part of a concrete object's representation).
- **The reserved `@` namespace is not addressable** (`400`): `@shared/<def>` storage keys can't be
  read or written through the data plane or `get-at`, and no verb can be deployed or invoked under
  an `@` segment. A property name beginning `@` is reserved like one beginning `$`: a `PUT` member,
  a verb write and a declaration with such a name are refused, and
  reads never return one.
- **A `.` or `..` path segment is not addressable** (`400 invalid-input`), whether sent literally or
  percent-encoded (`%2e`, `%2E`). This applies to every data-plane method including `OPTIONS` and
  `PATCH`, to `:verb` invocation, and to the `prefix` of `GET /act`; the refusal comes before any
  `404` or `405` and does not echo the path. The `:verb/<property>` management routes and verb
  deploy refuse such a path (and an `@` segment) the same way. A verb's own `object` calls refuse
  such a path as they refuse an `@` segment, and a compose target with one answers `not-found`; a schedule or subscription `target` with one is `400 invalid-input`. An object path a verb names is never percent-decoded, so `%2e%2e` there is an ordinary
  name. Other names with dots (`a.b`, `...`, `.hidden`, `x..y`) are valid.
- **An object path is at most 1024 bytes** (after percent-decoding, counted in bytes, so a multi-byte
  character counts as several). A longer path is `400 invalid-input` on every data-plane method, on
  `:verb` invocation and in a verb's `set-at`, `set-at-if`, `update-at`, `update-at-if`, `set-bytes-at`, `remove-at`, `remove-at-if`, `delete-at` and `remove-bytes-at`; the detail
  names the cap and never echoes the path, the refusal comes before any `404` or `405`, and nothing is
  stored or published. A verb's `get-at` and `get-bytes-at` on such a path return none and `shape-at`
  an empty shape, and `get-many-at` an empty list; a compose target over the cap answers `not-found`, and a schedule or subscription
  `target` or `topic` over it is `400 invalid-input` naming the cap. A deploy refuses a route whose
  object part is over the cap, whatever `RESTACT_MAX_ROUTE_BYTES` says. The cap is the event-topic
  cap, since an object's path is its topic. An object stored over the cap by an earlier host can no
  longer be read or deleted over HTTP.
- **A new object's path has at most 32 segments.** A `PUT`, a verb's write or a seed that
  would create a deeper object is refused `400 invalid-input` (a seed refuses startup), and nothing is
  stored or published. The detail names the limit, never the path, and a caller who may neither read
  nor write an object stored there is refused a write as at an absent path. A verb's write is refused at the call;
  if the object it writes is deleted before the commit, the commit refuses it with the same code. An object
  already stored deeper stays readable, writable and deletable. A `shared` property's value is not an
  object and has no such limit.
- **A new object's path holds no hidden character.** A `PUT`, a verb's write or a seed that would
  create an object is refused `invalid-input` (`400` for a `PUT`; a verb gets the error and, uncaught,
  answers `422`; a seed refuses startup) when the path holds a control, format or blank character, or
  when a segment starts or ends with a space. Such characters
  are a line break, U+200B, U+202E, U+3164, U+2800, a no-break space and the full-width space U+3000.
  U+200C, U+200D and variation selectors are accepted directly after a visible non-ASCII character,
  so Persian words and joined emoji work. The detail states the rule, never the path or the
  character. As with the segment limit, the commit refuses a verb's write to such an object deleted
  before it, an object already stored at such a path stays usable, and a
  caller who may neither read nor write it is refused as at an absent path. A deploy and a
  `PUT …/code` hold the route to the same rule, and a deploy each `calls` entry.
- **Per-object caps:** at most 1024 properties, 1 MiB of data and 24 MiB once parsed per object
  (`413` `object-too-large` beyond), and data-plane writes are metered against the per-tenant quota
  (`RESTACT_QUOTA_CALLS`). The parsed size is the host's estimate of the memory the object takes; a
  process can hold more, because the allocator may keep buffers it has freed. A stored object
  already over a cap stays readable; a write that leaves it over is refused and one that brings it
  under is accepted. A verb's write that goes over a cap only at commit, because another write grew the
  object first, ends the call with the same `413`
  ([what is stored then](#store-failures-at-commit)). A removal that a verb holds
  until commit (`remove` or `remove-bytes` on its own object, or any removal where its writes commit
  together) is likewise checked only there. A binary `PUT` or a `set-bytes-at` is checked like any
  other write, with the reference it adds. A `remove-bytes-at` that writes another object at the call
  is not checked: it only makes the object smaller. The limits are fixed.
- **Per-document caps:** a JSON document holds at most 1,048,576 values and 65,536 non-empty objects, in a request body, a verb's `json` property value or a stored object. A body over either is `400 invalid-input` naming the limit, on the data plane and the management routes. A write whose merged object would hold more than either, across all its properties, is `413` like the other object caps.

A `PUT`, `PATCH` or `DELETE` of an object outside a request's [`Restact-Write-Scope`](#write-scope-invocation-write-scope) is `403 forbidden`, decided from the path before any stored state is read and before an accessor verb would run.

#### An operator's object write and accessor verbs

An operator is one of the `RESTACT_ADMIN_REOWN` subjects ([Configuration](configuration.md)) sending a request with
their own credential. When their `PUT`, `PATCH`, `POST` or `DELETE` on an object would run an
[accessor verb](concepts/verbs-and-objects.md#accessor-verbs) that somebody else owns or wrote, the host answers
`403` `forbidden`, runs nothing and names the accessor. The operator repeats the request with one of two entries in
`X-Restact-Operator-Exempt`, a comma-separated list:

- `run-accessor` runs the accessor, as for any caller.
- `skip-accessor`, on `PUT` and `DELETE` only, acts on the stored object without looking for an accessor. `$policy`,
  property ACLs, `final`, the write scope, preconditions and the delete cascade of strict binding apply as they do on
  an object that has no accessor.

Both entries together, or `skip-accessor` on another method, are `400` `invalid-input`. From any other caller
`skip-accessor` is `403` `forbidden`, unless an earlier check already refused the request. A delegated token of an
operator is treated as any caller's. Every operator request that carries either entry is logged.

A native verb, and one that [`RESTACT_TRUSTED_AUTHORS`](concepts/identity-and-authority.md#trusted-authors) trusts,
run without the operator being asked. Code that the operator saved to their own accessor with a delegated credential
counts as their own.

An operator whom only an object's `$policy` admits cannot set `$policy` with `skip-accessor`, and
[reowns](#operator-ownership-recovery-post-adminreown) the object first.

### Binary object values

An object's value can be **binary** — an avatar, post media — not just JSON properties
(features `binary-values` + `object-binary`). A bare-object
`PUT` with a **non-JSON `Content-Type`** stores the body in the content-addressed blob store; the
object's representation then *is* those bytes:

```sh
# store bytes (the object's write policy and the size cap apply; property ACLs and `final` do not)
curl -X PUT -H 'Content-Type: image/png' --data-binary @avatar.png \
     localhost:8080/act/users/alice/avatar
# GET serves them back, byte-identical, with the stored Content-Type + an opaque ETag
curl localhost:8080/act/users/alice/avatar            # -> the PNG bytes (image/png)
```

- A binary `PUT` fires the same lifecycle hooks and publishes the same events as a JSON `PUT`: `onCreate` for a new object, `onChange` for an existing one, and the payload is unchanged (no content type, size or hash). A refused write fires nothing.
- A `GET` of a binary object **always serves the bytes** (with the stored `Content-Type`, a
  opaque `ETag` so `If-None-Match` → `304`, and `nosniff`; the tag is not the content hash: it also covers the stored content type, any readable JSON members, `$owner` and `$policy`, and is bound to the path) — there is no JSON view of it.
  The response is **privately cacheable**: `Cache-Control: private, max-age=3600` +
  `Vary` over the identity headers the host reads (blob reads are ACL-gated per principal, so only a
  browser cache may hold them, keyed on the caller; the `ETag` makes staleness harmless and the `304`
  refreshes both headers). Where a [site check](building-applications.md#site-checks) rule covers the read, it is
  `Cache-Control: private, no-cache` instead.
  Internally the bytes live in the dedup'd blob store and the object keeps a tiny
  `$blob`/`$blob-type`/`$blob-size` reference, so the per-object caps count the reference, not the
  media. A binary write that would take the object's properties and the reference together over a cap is refused
  `413` `object-too-large`, and its bytes are not stored.
- A binary value sits beside the object's JSON properties. A binary `PUT` replaces the binary value and
  leaves the properties as they are, and a JSON `PUT` merges properties and leaves the binary value in
  place. A verb still reads the properties with `get` and `get-at`.
- **Active content is neutralized.** Because the bytes *and* the `Content-Type` are caller-controlled
  and served on the host's own origin, to everyone who may read the object,
  a served blob carries the same restrictive `Content-Security-Policy` as every verb response, and a
  **script-capable** type (`text/html`, `image/svg+xml`, `application/xml`, `text/xml`, `text/xsl`, `multipart/x-mixed-replace`, any `*+xml`) is additionally served
  `Content-Disposition: attachment` — i.e. it **downloads instead of rendering inline**, so a stored
  HTML/SVG object value can't run script same-origin. Images (`image/png`, …) still display inline.
  Conversely, a `Content-Type` in the JSON family (`application/json`, `text/json`, or any `+json` suffix, e.g.
  `application/activity+json`) is **not** binary — it is stored as a queryable JSON noun (property
  merge), not a blob.
- A store error while reading a binary value is never a `404`. An error reading the object's
  attributes or the bytes is `503` (`unavailable`, the fixed message "the object store could not be
  read"). A `$blob` reference whose bytes the store does not have, whose bytes fail the content-hash
  check, or whose stored size is over `RESTACT_MAX_BLOB_BYTES`, is `500` (`internal`, "the stored value is damaged"); the hash or the size and the store error are logged
  with the escaped path, never sent. Writing the same bytes again, to any object, stores a missing copy and replaces one whose content is wrong, for
  every object that holds that value. An answer that the preconditions decide (`304`, `412`, or `400` for a malformed header) does not
  read the bytes, so it does not report that they are damaged or missing; where a [site check](building-applications.md#site-checks)
  covers the read, the bytes are read and checked first. A read that loses the race with an overwrite of the same object
  (the old bytes were reclaimed between reading the attributes and the bytes) reads the object again;
  after three lost races it answers `503` (`unavailable`, with the fixed read message above; a
  verb's `get-bytes` fails with "the object changed while it was being read; retry"). Absent and unreadable objects are `404`, with two exceptions: an
  object the caller may list but not read is `403` `forbidden`, and a governing policy that cannot be resolved is `503`. A verb's `get-bytes` / `get-bytes-at` fail the invocation
  with the same status instead of returning no value.
  A verb's `get`, `get-at`, `get-many-at`, `shape` and `shape-at`, and the load of its bound object before it runs, do the same
  for a store fault: the invocation fails `503`, and absent or unreadable still reads as no value.
- Bytes are deleted once no object references them (see [Binary values and reclamation](operate/storage.md#binary-values-and-reclamation)). A binary write whose bytes were
  reclaimed before it committed, which needs a pin that expired or a node racing the reclaim, answers
  `503` (`unavailable`, "the object store could not be written: the binary value was reclaimed before it committed; retry") and commits nothing.
- The blob is size-capped by `RESTACT_MAX_BLOB_BYTES` (default 8 MiB → `413`), and the bytes a blob `PUT`
  stores are held against the row owner's `RESTACT_QUOTA_STORAGE_BYTES` (an overwrite or a delete frees
  them), and a `PUT` that would take the owner past it is refused `429` `quota`.
- Verbs read these bytes via the `object` capability's [`get-bytes`](authoring-verbs.md#acting-on-object-data)
  (wasm/native, and `obj.getBytes()` / `obj.get_bytes()` in the JS and Python tiers, up to a quarter of
  the script heap) — the read-time media-transform pattern.
- A compiled verb can also write a binary value with `set-bytes(content-type, data)` and
  `set-bytes-at(path, content-type, data)` (feature `object-binary-write`); the script tiers can only
  read and remove (`remove-bytes`, `remove-bytes-at`, which clear the binary value as a data-plane delete of the value would). A verb's write is authorized as a binary `PUT` of that object by the principal the verb runs as (its caller, or its owner for a `runs_as=owner` verb) would be:
  the object's `write` policy decides. As with `set-at`, `set-bytes-at` can write only where that
  principal could have written directly, so a verb is never a confused deputy.
  A principal who may not read an existing object gets the answer a free
  path would give. Property ACLs do not apply, and the object's properties are left as they are.
  - The media type must be a single ASCII type with no control character, else `invalid-input`; an empty one
    stores `application/octet-stream`. A JSON media type (`application/json`, `text/json`, any `+json` type) is refused
    `invalid-input` too, because a client `PUT` with that type writes properties, so no client could overwrite the stored value.
  - A value over `RESTACT_MAX_BLOB_BYTES`, or a write that would take the object over a per-object cap, is refused `object-too-large`, and one that would take the
    row's `$owner` (not the principal the verb runs as) past `RESTACT_QUOTA_STORAGE_BYTES` is refused `quota`.
  - A path that is empty or in the reserved `@` namespace, or a write the policy refuses, is `forbidden`.
  - A path containing U+0000 is `invalid-input`. A write that creates
    the object meets the creation rules a binary `PUT` does (`ancestor-claim`, the object-count `quota`).
  - A `function` verb that calls either gets `forbidden-side-effect`.

### Object collection (`GET /act`) and queries

`GET /act` lists **client-addressable objects with stored data** (feature `object-listing`).
The host includes only the objects you may list: those you can read, unless an object names other people in [`list`](concepts/identity-and-authority.md#who-finds-an-object). It sorts them by path in byte (code-point) order
and returns one page at a time. It shows no value or count you could not read. An entry for an object
you may list and not read holds `path` alone, and a `GET` of it answers `403` `forbidden`:

```sh
GET /act                                  # -> {"objects":[{"path":"docs/architecture","properties":2}, …], "nextPageToken":"…"}
GET /act?pageSize=50&pageToken=<token>    # next page
GET /act?prefix=library/book/             # only objects whose path begins with "library/book/"
GET /act?filter=kind=note                 # only objects whose readable `kind` property == "note" (a stored string matches byte-for-byte; a non-string matches when its canonical JSON equals the literal, so `filter=n=5` matches both "5" and 5)
GET /act?readMask=title,kind              # add a "values" map of just these readable properties to each entry
```

To fetch the next page, copy the sealed `nextPageToken` value unchanged into the next request's
`pageToken`. Keep the same caller, filter and path prefix. If you make up a token, change it, or reuse one from
another filter or subject, the host returns `400 invalid-input`. An empty `pageToken` selects
the first page. You can change `pageSize` between pages.

A page can contain fewer objects than `pageSize`, or even be empty, and still include a `nextPageToken`.
**Stop only when the response omits `nextPageToken`.**

A page ends when it reaches `pageSize` or 64 MiB of returned values, or when the server examines
10,000 objects or makes about 20,000 ancestor reads. A page also ends when it runs out of time for
[site checks](building-applications.md#site-checks) (2,000 ms plus the site's extra time). A listing still running past the request's deadline
(`RESTACT_REQUEST_TIMEOUT_MS`) answers `504` `timeout` and returns no partial page.

`prefix` (feature `object-listing-prefix`) keeps only the objects whose path starts with the given
string. It is empty or ends in `/`, so `ws/7/` lists everything below `ws/7` at any depth and not
`ws/7` itself, which you read with `GET /act/ws/7`. The value is form-decoded, so send a literal `+`
as `%2B`. Two cases answer `400 invalid-input`: a prefix that does not end in `/` (`ws/7`), and one
no listable path can begin with (two leading `/`, an empty segment such as `a//`, a `.` or `..` segment,
a segment that starts with `@`, or a NUL). The `nextPageToken` is bound to its prefix, so repeat the same `prefix` on every
page; a different prefix, or none, is the same `400`. Send `prefix` only when discovery advertises
`object-listing-prefix`: a host without the token may ignore it and return the whole listing. On
PostgreSQL the prefix is a byte range over the `object_attrs_path_pattern` (`text_pattern_ops`)
index, and path order is byte order, the same as on the in-memory and file stores.

`read_mask` is an accepted alias of `readMask`; a request that carries both with different values is `400 invalid-input`.
Any other parameter is `400` `invalid-input`.

The `filter=`/`readMask=` refinement is the **`object-query`** feature (a `filter` that is not
`key=value` is `400 invalid-filter`; a key or value holding U+0000 matches nothing, an empty page on every store); `GET /act` itself
orders **by path**. The richer **ordered query** primitive (order by an *arbitrary property*,
descending, keyset cursor) is reached from verbs through the `object` capability's `query` (feature
`verb-object-query`; `query-select`, feature `verb-object-query-select`, returns only named properties), or by composing a native query verb the platform exposes (e.g.
`feed:candidates`), so a timeline/outbox/search is one indexed query rather than a scan. On the PostgreSQL backend both the
listing and that primitive are indexed SQL. See
[Embed restactd in a Rust app → the query primitive](building-applications.md#the-query-primitive-collections).

### Event streams (SSE)

With eventing enabled (the `event-subscriptions` feature), a bare-object `GET` content-
negotiated with `Accept: text/event-stream` returns a long-lived **Server-Sent Events** stream of the
object's events instead of its representation:

```sh
curl -N -H 'Accept: text/event-stream' localhost:8080/act/rooms/lobby
```

- **Query:** `?after=`, `?scope=` and `?ephemeral=` are the only names a stream takes ([Query parameters on an object path](#query-parameters-on-an-object-path)).
- **Read-gated** like a data-plane `GET`: a caller who could not read the object receives no stream. Each
  event is checked again as it is delivered, so a reader who loses access stops receiving the topic's events, and an
  event published before a later change to who may read the object is withheld.
  The topic's own `onDelete` is checked against the read policy the object had when it was deleted, on every
  store, and is withheld from anyone that policy did not admit. The event carries that policy with each name of a
  `prop:` list in it, within `RESTACT_EVENT_MAX_DATA_BYTES`: where the list is too long for that (somewhat over
  1,000 names of 36 characters at the default), the `onDelete` is delivered to nobody and the server logs a warning.
- **About the object, not its properties:** whoever may read the object gets `onCreate` and `onChange` for every write of
  it, also when a property's read ACL hides what was written. The event names the object and the writer, never a property, and
  `?meta=provenance` says who wrote last to the same readers. If nobody else may learn that a value changed, such as a
  person's position, store it in an object of its own (`people/ann/position`) with its own `$policy`.
- **Site checks:** an embedding application's [site checks](building-applications.md#site-checks) can leave an event out of a
  stream, live or replayed. The stream goes on and sends no `gap` for it.
- **Replay + resume:** each event carries a monotonic `id`, [ephemeral ones](#events-for-open-streams-only) aside; reconnect with `Last-Event-ID: <id>` (or
  `?after=<id>`) to replay only events after it. Replay never includes events from before the object was
  last deleted, and neither does a live stream: an event published before the deletion that the stream has
  not read when the delete reaches its node is dropped, whether or not the path was re-created, and the
  stream receives the deletion's `onDelete`. On PostgreSQL a live stream also drops events its own replay already covered. A subscriber that falls behind receives a `gap` event
  whose data is `{"$publisher":{"kind":"host"}}`, signalling it should reconnect. No `gap` carries `missed`: a
  count could include events the stream would have withheld from it. The same holds when the PostgreSQL log was trimmed
  past a node's cursor. A resume
  whose `Last-Event-ID` is older than the oldest retained event of the topic (evicted by the event-count,
  per-topic byte or across-topic byte bound, or trimmed from the PostgreSQL log) starts with the same `gap`,
  and so does a PostgreSQL replay query that failed. A clean reset also gives a stale cursor a `gap`, and so does an event the server could not finish checking before delivery: the event is withheld and the `gap` says only that. A `gap` frame carries
  no `id:` line, so it never moves the client's `Last-Event-ID`. A fresh subscribe gets none, and a host that
  has restarted without the durable log has no memory of what it dropped, so it sends none either.
- **Authorization floor:** an event published before the latest change to the authority that governs reads of
  its object is never replayed, even to a subscriber who can read the object now. That change is any edit of
  the object's `$policy` (set, changed, removed, or present at creation), a reown of the object, or either of
  those on an ancestor whose policy governs it or hands it readers. So is a committed write that changes a
  property the object's own `$policy.read` names with a `prop:` matcher: a new value, a removal with a `null`
  member, or creating the property again. A write that restates the value, a property no matcher names, a
  matcher only in `write` or `delete`, and the same-named property of a descendant record nothing (a matcher
  reads the members of the object whose policy it is, so the change to an ancestor anchor's property is what
  cuts its descendants). The host cannot tell a narrowing from a
  widening, so a harmless edit cuts replay too. A cursor resume the floor cut starts with a `gap` frame,
  then the events after the change; a fresh subscribe starts after the change and gets no `gap`. The floor is kept with the object as
  a reserved `$replay-floor` attribute, which never appears in a representation and cannot be written.
  Deleting an object whose `$policy` carries `inherit`, or one with a `$policy` below a folder that hands reading down,
  leaves a tombstone at its path
  that cuts replay the same way, so deleting and re-creating it never re-admits earlier events
  published below it. The delete of an anchor is refused `409`
  (`governing-anchor`) while a stored object below still takes its policy from the anchor, and so is any delete that
  would give a stored object below new readers, or would list it to new callers (see `409` under
  [Errors](#errors--rfc-9457-problem-details)); the host removes a tombstone once it can no longer cut anything. The tombstone is an
  internal store key that no request can address, list or write (`400`), and a delete that cannot record it
  is refused `503`.
  The floor also holds back an event that a stream judges only after a change that followed its publish: a stream
  judges each event when it gets to it, so a client that pauses reading, a server under load, or the shared log on
  PostgreSQL can leave an event waiting past a change. An isolated verb's events are held back whenever its run
  overlapped the change. An isolated verb that itself changes a property a `prop:` matcher reads loses its
  events on that object and on the objects whose floor it governs, its own `onChange` included. The `onDelete` the
  server publishes for an object an isolated verb deleted is the exception: it is never held back this way, and goes
  to those who could read the object just before it was deleted. An exact-topic stream gets one `gap` frame
  for a run of events withheld that way,
  and only when its subscriber can read the topic. A subtree stream gets nothing for them, and a verb
  subscription skips them as `not-readable`.
  Changes at the identity provider, and operator settings such as `RESTACT_POLICY_INHERITANCE`, are not
  marked.
- **Publisher stamp:** every frame's `data` is a JSON object carrying a `$publisher` member. It is
  `{"kind":"host"}` for an event the server publishes (data-plane lifecycle events, checkpoint events)
  and `{"kind":"verb","verb":"<deployed route pattern>"}` for one a verb published, such as
  `widget/{id}:notify`, never the concrete route. A client treats a frame whose `$publisher` `kind` it does not recognize as unattested, like one with no `$publisher`.
- **Bounded:** concurrent streams are capped (`RESTACT_MAX_SSE_STREAMS`, `503` past the cap, `429` `quota` past one account's or the anonymous callers' share of it, `503` when the retained replay does not fit `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`, and `503` when the PostgreSQL event log cannot be read at subscribe) and each
  stream ends after `RESTACT_SSE_MAX_SECS`, or when the host begins to stop, so the client reconnects with `Last-Event-ID`. A browser `EventSource`
  does not retry after a refusal such as `429` or `503`, and it cannot see the status: watch for
  `readyState` `EventSource.CLOSED` in its `error` handler and open a new one later, or read the stream with `fetch`.
- **Kill-switch:** with `RESTACT_DISABLE_EVENTS` set, the discovery token is omitted and this same
  request falls through to the normal data-plane representation (the complete kill-switch), which refuses
  `after`, `scope` and `ephemeral`. A delete still
  records its `onDelete` boundary when history persists (`RESTACT_DURABLE_EVENTS` or PostgreSQL) and is
  refused `503` if it cannot, so the object's earlier events never replay after re-enabling.

A verb publishes to its object's stream via the gated `event` capability (`event.publish`); the host
also auto-publishes data-plane changes. An event name is 1-128 bytes with no ASCII control characters (U+0000-U+001F, U+007F);
anything else is refused `invalid-input` at publish (a verb surfaces it as `422`). `onCreate`, `onChange`,
`onDelete` and `gap` are the server's own names: a verb publishing one gets `403 forbidden`. The data is empty or
one JSON object with no top-level member whose name starts with `$` (else `invalid-input`); the host adds the
`$publisher` member and leaves the rest of the text as the verb wrote it. The topic is at most 1024 bytes
(else `invalid-input`, `422` from a verb); the stored data, stamp included, is at most `RESTACT_EVENT_MAX_DATA_BYTES`, and one
invocation publishes at most `RESTACT_EVENT_RING_MAX_BYTES` in total, over either being `413 payload-too-large`
with nothing stored or broadcast. A verb that publishes to a topic
others read thereby discloses its deployed route to them. The object's owner also has to admit the publish
([Who may publish to a topic](#who-may-publish-to-a-topic)). See [Configuration → Eventing](configuration.md#eventing-lifecycle--object-features).

### Events for open streams only

With eventing enabled, the server advertises `ephemeral-events`. A verb can then publish an event with
`event.publish-ephemeral(topic, name, data)` (`publishEphemeral` in JavaScript, `publish_ephemeral` in Python and
Rust) that only the streams open at that moment receive, and that is never stored. Use it for a signal that has no
value a moment later, such as "someone is typing", so that it takes no room in the topic's history.

It needs the same `event` grant as `publish` and makes the same checks in the same order with the same codes, the
[publish list](#who-may-publish-to-a-topic) included, and the host adds `$publisher`. The data is at most 4096 bytes,
counted as sent with `$publisher`, or `RESTACT_EVENT_MAX_DATA_BYTES` where that is smaller; more is
`413 payload-too-large`. Those bytes count toward what one invocation may publish. Success means that the server
accepted the event, not that anyone received it. In an [HTTP verb](#http-verbs), and in any verb at
`atomic-invocation`, the event waits for the commit and is dropped when the writes are.

A stream asks for these events with `?ephemeral=1`; any other value is read as absent:

```sh
curl -N -H 'Accept: text/event-stream' 'localhost:8080/act/rooms/lobby?ephemeral=1'
```

- Only a stream open on the topic itself receives them. A `?scope=subtree` stream on an ancestor does not.
- The frame has the event's name and data and no `id`, so it never moves the client's `Last-Event-ID`.
- Nothing is kept: no replay, no verb subscription and no hook. A stream opened later does not get the event.
- A stream that falls more than 32 ephemeral events behind misses the oldest of them, and no `gap` says so. A node
  holds at most 32 for each topic that a stream has asked for.
- The order between an ephemeral event and the topic's other events is not defined.
- Each delivery is judged as a stored event's is: the read check, the deletion boundary and the authorization floor
  below. A refused one is dropped and causes no `gap`, and so is one the server cannot finish checking.
- On PostgreSQL the event reaches every node. A node that is reconnecting misses it.

A client has to work without any of them, because a lost one is not reported.

### Who may publish to a topic

With eventing enabled, the server advertises `event-publish-policy`, and the owner of an object decides who
publishes to its topic. The `event` grant alone does not allow a publish. The list is the `publish` member of the
object's `$policy`, beside `read`, `write` and `delete`. Whoever may set `$policy` writes it, and a verb never
does.

```json
{"$policy": {"read": ["public"], "publish": ["code:owner"]}}
```

A publish is admitted when any entry admits it. The list has 1 to 64 entries, and a value in an entry has at most
512 bytes.

| Entry | Admits |
|---|---|
| `public`, `owner`, `sub:`, `role:`, `group:`, `scope:`, `claim:`, `prop:` | the principal the publishing frame runs as, judged as in `write` |
| `code:owner` | code written by the object's owner, whoever runs it |
| `code:sub:<id>` | code written by that subject, whoever runs it |
| `{"code": …, "verb": …}` | that code, deployed at that route |
| `{"code": …, "principal": …}` | that code, run as that principal |

- **The principal** is the caller, the verb's owner under `runs_as=owner`, or the registrant for a hook, a schedule
  or a subscription. Only the caller's own frame carries roles, groups, scopes and claims, so `group:team` does not
  admit a hook whose registrant is in the team.
- **`prop:`** compares the stored value, so whoever may write that property decides who publishes.
- **`code:`** matches when the named subject owns the running verb definition and wrote its current code with their own
  full credential. A composed verb is judged as itself. Code that a write-share holder or a delegated credential saved
  does not match until the owner saves it again, and neither does a verb whose owner an operator changed. A verb that
  `anonymous` owns counts as written by its owner until a named principal replaces its code. A native verb never
  matches. `code:` is `400` in every other list.
- **An entry object** has `code`, which is `owner` or `sub:<id>`, and `verb`, `principal` or both. It admits a publish
  when every member matches. `verb` is one route, such as `rooms/{id}:say`, with no `*`; the name of a path parameter
  does not matter. A route where nothing is deployed is accepted and matches nothing.

An empty list, an entry of no form above, an unknown member, `code` on its own and a value over the cap are `400`
`invalid-input`, and nothing is stored.

**Without a list,** the server's default applies, `["owner", "code:owner"]`: the owner may publish through any verb
they run, and code the owner wrote may publish whoever runs it. An operator sets another default with
[`RESTACT_EVENT_PUBLISH_DEFAULT`](configuration.md#eventing-lifecycle--object-features). An owner's list replaces the
default, so it can admit more or fewer than the default does.

**Which policy governs.** The object's own `$policy`. An object without one takes the policy of the nearest marked
anchor under `RESTACT_POLICY_INHERITANCE`, and `owner` then means the anchor's owner. An object with its own
`$policy` and no `publish` takes the default, not the anchor's list. A path with nothing stored and no anchor has no
owner, so `owner` and `code:owner` match nobody there: create the object before a verb publishes to it. Where no
anchor governs, an object the publishing verb has written and the server has not stored yet belongs to the principal
the verb runs as. Write before you publish; a verb it composes may not see that write.

**A refused publish** is an error the verb can handle. The event is not stored, counted or delivered, and it fires
nothing. A principal that may read the object gets `403` `forbidden`, "may not publish to this topic". One that may not
is refused as the same publish with nothing stored at the path would be, `forbidden` or `404` `not-found`. Where that
publish would be admitted, the answer is `404` `not-found`, which shows that something is stored there. A `$policy`
the server cannot read is `503` `unavailable`.

The list governs what verbs publish. It does not apply to the server's own events (`onCreate`, `onChange`,
`onDelete`, `gap` and the `@host` topics), and it does not decide who reads a stream. An event that an HTTP verb, a
verb at `atomic-invocation` or an isolated verb still holds when the list changes is withheld. With `RESTACT_DISABLE_EVENTS` set, the token is not
advertised, and the list is stored but not judged.

[Schedules and subscriptions](guides/schedules.md#who-can-publish-to-a-topic) has a worked chat room.

## Secrets

A server with `RESTACT_SECRETS_URL` set (feature `secrets-management`) keeps credentials for
[outbound calls](guides/egress.md) and [webhook keys](guides/webhooks.md) at `/secrets/<name>`. The value goes to a separate
backend and no request reads it back. Without the variable every request to `/secrets` is `404` `not-found`.

A secret is not an object. The object at `/act/ws/1/key` and the secret `ws/1/key` have nothing to do with each other.
No verb, hook, schedule, event stream or `/mcp` tool can read a secret or name one, and a change of a secret publishes no
event and fires no hook.

```sh
# The value is in secret.txt. It reaches the request on stdin, never as an argument.
jq -Rs '{value: rtrimstr("\n"), connectors: ["ws/1/connectors/pay"]}' < secret.txt |
  curl -X PUT "$BASE/secrets/ws/1/key" -H "authorization: Bearer $TOKEN" \
    -H 'content-type: application/json' --data-binary @-
# 201 {"connectors":["ws/1/connectors/pay"],"verifiers":[],"version":"5f0c…"}
```

| Request | Answer |
|---|---|
| `PUT /secrets/<name>` | Creates the secret (`201`) or changes the members it names (`200`). |
| `GET`, `HEAD /secrets/<name>` | The members except `value`, with an `ETag`. |
| `GET /secrets/<name>?meta=policy` (with `raw=1`), `?meta=access` | As on an object. `?meta=policy` answers the secret's own owner only. |
| `DELETE /secrets/<name>` | Removes every value the secret had, then the secret (`204`). |
| `GET`, `HEAD /secrets` | Lists the secrets the caller may read. |
| `OPTIONS` on both | The allowed methods. Any other method is `405`. |

**Names.** A name is an object path, so it may have several segments. It is printable ASCII without a space or any of
`:?#%\{}`, and no segment is empty, `.` or `..`, or starts with `@`. Any other name is `400`.

**Members of a `PUT`.** A member that the body leaves out keeps what it has.

| Member | Content |
|---|---|
| `value` | A string. Its UTF-8 bytes are the secret, at most 32,768 of them. A longer one is `413` `payload-too-large`. |
| `connectors` | An array of connector paths that may use the secret. `[]` clears it. |
| `verifiers` | An array of `{"route": …, "owner": …}`: the verbs whose [deliveries](guides/webhooks.md) it checks. `[]` clears it. |
| `$policy` | `read`, `write`, `delete` and `"inherit": false`. `list`, `create`, `publish`, `creator`, another `inherit` and a `prop:` matcher are `400`. |
| `$owner` | Only the current owner's own name, sent by that owner. It changes nothing. |

A secret without a `value` is allowed and cannot be used until it gets one. The arrays are JSON arrays, not strings that hold
JSON. `null`, `version`, an unknown or repeated member and a body that is not one JSON object are `400`, and no refusal
quotes the body. The body needs `Content-Type: application/json` (`415` without it).

**The version.** Every new value gets a new, random `version` that no earlier value of that name had. Compare it for equality only.

**Who may do what.** The rules are those of an object at the same path that carries the secret's `$policy`.

- A new secret is its creator's alone. The creating `PUT` may carry an owner-only `$policy`, and a broader one is `400`. Share it with a later `PUT`.
- `read` lets a principal see the secret and use it through a connector it lists. `write` lets them change the value and both lists,
  and does not include `read`. `delete` lets them delete it.
- Only the secret's own owner may change its `$policy`. An owner of a [governing anchor](concepts/identity-and-authority.md)
  made above it later gets no authority over the secret.
- Where somebody else owns an object below the name, a create is `409` `ancestor-claim`, as for an object.
- A caller who may not read a secret gets the answers of a name nobody uses: `404`.
- With authentication configured, an anonymous `PUT` or `DELETE` is `401`. A path-scoped sub-token is `403` on every method, and
  a delegated token may not send a `value` (`403` `delegation-bound`).

**Conditional requests.** `If-Match` and `If-None-Match` work on every `PUT` and `DELETE` as on an object, and
`If-None-Match: *` only creates. A caller who may write but not read gets `412` for any `If-Match`, no `ETag`, and an answer that holds
at most the `version` it made. `Idempotency-Key` and `Prefer: respond-async` have no effect here, and `Restact-Write-Scope` is `400`.

**When the backend or the store fails** the answer is `503` `unavailable`. After a `503` to a `PUT` with a `value` you cannot tell whether
the new value is in service. The `version` shows only the state at that moment, because the earlier write can still land. Send the `PUT`
again: once it succeeds, its value is the one in service. A `PUT` or `DELETE` that the earlier write overtakes is `503` too: send it
again. After a failed `DELETE` the secret is still listed and may have lost its
value, so a use of it can be refused. Repeat the `DELETE` to complete it, or `PUT` a new `value` to put the secret back in service.
Changes of one secret run one after the other.

**Listing.** `GET /secrets?prefix=ws/1/&pageSize=50` answers `{"secrets": [{"name": …, "version": …, "connectors": …, "verifiers": …}], "nextPageToken": …}`
in order of name. `prefix`, `pageToken` and the largest page (1000) are those of [the object collection](#object-collection-get-act-and-queries). A page can
hold fewer entries than asked for and still have a `nextPageToken`, so go on until there is none.

**Limits and bookkeeping.** A secret counts as one object towards its owner's object quota, and a `PUT` or
`DELETE` as one call towards the caller's call quota (`429` `quota` past either). An [operator reset](#operator-clean-reset-post-adminreset)
discards secrets, and a [reown](#operator-ownership-recovery-post-adminreown) never moves one. So when the owner is gone, only somebody whom the
secret's policy names in `delete` can remove it. A secret made before authentication was configured belongs to `anonymous`, and after that
only a reset removes it. Every request that reaches `/secrets`, except `OPTIONS`, writes one log line, also when the client
disconnects, and it never holds the value or its length:

```text
secrets-audit: op=rotate path=ws/1/key principal=alice outcome=ok ts=1798409282
```

`op` is `get`, `policy`, `access`, `list`, `create`, `rotate` (a new value), `update` (other members), `put` (a `PUT` that did not succeed),
`delete` or `other`. `outcome` is `ok`, `denied` (`401`, `403`), `not-found`, `refused` (another `4xx`), `unavailable` (`503`), `error` (another `5xx`, a
request over its deadline included), or `cancelled`: the request ended before its work began, or was a read. A `PUT` or `DELETE` that had begun is finished, and the line has its
real outcome. A name that is not valid, or a caller that is not known, is `-`.

## Management plane

### Deploy a verb

```text
POST /act/modules?verb=<route-id>&kind=function|action[&calls=<a,b,...>][&produces=<media-type>][&description=<text>][&input_schema=<json>][&output_schema=<json>][&exec=public|owner][&object=allow|deny][&compose=allow|deny][&event=allow|deny][&llm=allow|deny][&webhook=allow|deny][&http=true][&request_headers=<name,...>][&request_query=<name,...|*>][&http_produces=<media-type,...>][&redirects=none|same-origin|listed-origins][&lang=…][&fuel=<n>][&mem_mb=<n>][&wall_ms=<n>][&runs_as=owner][&invoker=1][&requires=<feature,...>]
[If-None-Match: *]                     (create-only; feature verb-conditional-requests)
[If-Match: "<deploymentTag>" | *]      (replace only; feature verb-conditional-deployment)
Content-Type: application/wasm        (or another advertised source language)
<component or module bytes>
```

A query parameter outside this list is refused `400 invalid-input`, naming it in `detail`, and nothing is
deployed. Names are case-sensitive (`Kind` is unknown) and are matched after percent-decoding. A
caller that is not authenticated on a host that requires it gets `401` first. `PUT :verb/code` takes no
query parameters, so any there is refused the same way.

`kind` is required: `function` or `action`, in lower case. An upload without it, or with any other value, an
empty one included, is refused `400 invalid-input` naming `kind`, and nothing is deployed.

`fuel`, `mem_mb` and `wall_ms` are whole numbers of at least 1. The server lowers a value above its ceiling to the
ceiling, and refuses 0 with `400 invalid-input`. Omit the parameter for the default.

A route that a native verb (one the embedding program registered in Rust) provides is not writable.
`POST /act/modules`, `PUT …/code`, `DELETE …/code`, `PUT …/policy`, `PUT …/props` and `POST …/rollback` at the native's own route answer `403`
`forbidden` with the detail `the verb at this route is provided by the server and cannot be written`, before the media
type, the body or any stored state is read, whatever the native's policy says. `POST /act/modules`, `PUT …/code`, `POST …/rollback` and `PUT …/policy`
at a route that would win over a native on some path (a deeper pattern, or one of the same depth with a literal
where the native has `{id}`, for the same verb name), where the write would create the definition, answer `403`
`forbidden` with `a server-provided verb covers this route`, unless the embedder registered that native with
`Shadow::Allow` (see [Embed restactd in a Rust app](building-applications.md)). Neither detail names a native route. A
removal, or a policy or props write on a definition that already exists at a shadowing route, is never refused as a
shadow. At a native's own route the native is the definition: a record stored there before the native was registered
is neither resolved nor listed, and these writes cannot reach it. An anonymous caller on a host that requires
authentication gets `401` first.

All of a deploy's metadata travels in the query string, so a deploy whose schemas, `description` and
`calls` push the request target past 64 KiB once encoded is refused `414` even when each field is within
its own limit; shorten them. A proxy in front may allow far less: nginx accepts an 8 KiB request line by
default and an AWS ALB 16 KiB. See [Request line and header limits](#request-line-and-header-limits).

`description` is deployer-authored prose, for people and models — documentation, not a
declaration of behavior; no effect on invocation, authorization, or any other property. UTF-8, ≤
1024 bytes after decoding; over the bound is `400 invalid-input`, never truncated. (The `verb` route is likewise bounded: 1024 decoded bytes by default, `RESTACT_MAX_ROUTE_BYTES`; over it is `400 invalid-input`, `route exceeds N bytes (got M)`. Its object part may hold no `:`, since no request can name a route with two; a placeholder is `{id}`, never `{id:int}`.) Absent or empty
→ none declared. Reflected verbatim (never redacted) in discovery, `:verb/meta`,
`/openapi.json`'s `x-restact-verb`, and the `/mcp` facet's `list_verbs`. A POST replacement
re-declares it (an omitted value clears a previously-declared one); `PUT :verb/code` and a rollback
preserve the currently-registered one. The KEY is percent-decoded before it is
matched, so `%64escription=…` is `description`; decoding the key is lossy, so a key that is not valid UTF-8 matches nothing and is refused `400`.
A value of any deploy parameter that is not valid UTF-8 is `400 invalid-input` naming the parameter, never read lossily
(`kind=%FF` is not an action, `lang=%FF` is not a language). A `+` in a name or value is a space, so send a literal `+` as `%2B`.

`requires` declares the feature tokens the verb needs, as a comma-separated list of lowercase
kebab-case names (`requires=data-plane,event-subscriptions`); an empty value declares none. A value
that is not such a list, or names more than 256 tokens, is `400 invalid-input`; a repeated
`requires` key adds its values. A token this host does not advertise in `service.features` is
`501 unsupported-feature` naming it; either way nothing is deployed. The list is reflected as
`requiresFeatures` in discovery, `:verb/meta` and `/openapi.json`'s `x-restact-verb`, and omitted
when none was declared. A POST re-declares it (an omitted value clears it); `PUT :verb/code` and a
rollback preserve it. While the host does not advertise a token a deployed verb requires, running
the verb answers `501 unsupported-feature` naming it, and the verb does not run. That holds on
every path that runs a deployed verb for a caller allowed to execute it: a direct request
(including one with an `Idempotency-Key`), accessor dispatch, a call composed from another verb, a
lifecycle hook, and a schedule or subscription firing. An asynchronous start is accepted, and its
operation ends with the same error.

The server adds to `requires` the tokens a verb's declared shape implies, and a deployer cannot
remove them. The host enforces the merged list on every invocation. The `requires` list a registered
verb answers with (`:verb/meta`, discovery and `/openapi.json`) shows it, as does a verb deployed or
rewritten by this host; a record stored by an earlier host is merged when it loads.
A verb whose required token this host does not advertise is also left out of discovery,
`/openapi.json` and the `/mcp` facet's `list_verbs`; it comes back when the token is advertised
again.

`calls` is split on a literal `,` before each entry is percent-decoded, so a `,` inside a route is written `%2C`; a client encodes each entry and joins them with a raw comma. Entries are recorded in canonical form (`a/:x` is recorded as `a:x`), and an empty value declares no calls. Each edge's kind is recorded when the verb's code or declarations are written (a deploy, a code replacement, a rollback); the `…/meta` `callGraph` shows the recorded kinds. A call over an edge recorded as a function call whose target is now an action is refused `403` `forbidden-side-effect` until the verb is written again, and an exact declared edge wins over a matching `*:<verb>` pattern.

`calls` lists at most 256 entries, counted as supplied (non-empty entries, before de-duplication), and each entry, once decoded, is at most `RESTACT_MAX_ROUTE_BYTES` bytes (1024 by default). Over either bound is `400 invalid-input` (`calls exceeds 256 entries (got M)`, `calls entry exceeds N bytes (got M)`), never truncated, and nothing is deployed. An entry that begins with a URI scheme and `://` (`https://other.example/a:b`) is `400 invalid-input` too: a `calls` entry names a route on this host. So is an entry without a `*` that no call can match: one whose object path has a `:`, a `.`, `..` or `@…` segment, holds a control, format or blank character, has a segment that starts or ends with a space, or is over 1024 bytes, or whose verb name is not camelCase (`a:b:c`, `a/../b:x`, `a:Bad-name`). A list whose separating commas are written `%2C` is one entry with a second `:`, so it is refused too.

An entry without a `*` names one object, also when a segment is written `{…}`: `rooms/{id}:accept` allows a call to the object called `rooms/{id}` and to no other room. The deploy is accepted, and its `warnings` names each such entry (the first eight, then a count). To call `accept` on any object, declare `*:accept`, which a function and an HTTP verb may not do.

`input_schema` and `output_schema` (feature `verb-schemas`, always advertised) declare the verb's
input and output as JSON Schema 2020-12, each the percent-encoded JSON text of one schema, at most
8192 bytes after decoding. They are documentation for clients and models: the host never validates
an invocation against them. A schema must be self-contained: a JSON object or a boolean, `$schema`
only at the root and only the 2020-12 URI, no `$id`, `$anchor`, `$dynamicAnchor`, `$dynamicRef` or
`$vocabulary`, and none of the earlier-draft keywords `definitions`, `dependencies`, `additionalItems`,
`id`, `$recursiveAnchor` and `$recursiveRef` (the message names the 2020-12 spelling: `$defs`,
`dependentSchemas` or `dependentRequired`, `items` after `prefixItems`). Inside the value of a keyword that is
neither a schema keyword nor one of `const`, `default`, `enum` and `examples` (an `x-` extension, say), no object
at any depth may have a member named `$id`, `$anchor` or `$dynamicAnchor`; a property named `$id` under
`properties`, or a member name of `dependentRequired` (its values must still be arrays of unique strings), is
fine. Every `$ref` is `#` or a `#/...` JSON Pointer that resolves to a subschema inside the document, written with only the characters a URI fragment allows (percent-encode a space, a quote or a
non-ASCII character) and with no `%2F` (write `~1` for a `/` in a name). The schema is at most 64
levels deep, with no U+0000, no repeated member name, no member named `$serde_json::private::RawValue`, and every
standard keyword of the right shape. A number is read as the binary64 its text names. A violation is `400 invalid-input` naming the parameter and
the pointer of the node, and nothing is deployed. They are emitted unredacted as `inputSchema` and
`outputSchema` in discovery, `:verb/meta` and `x-restact-verb`, and re-declared by every POST
(omitting one clears it); `PUT :verb/code` and a rollback preserve the registered ones. Giving
either parameter more than once is `400 invalid-input` (names compare after decoding, so `input%5Fschema`
counts). A host that does not advertise the token refuses the parameters as unknown deploy parameters, so
clients check `service.features` first.

`fuel` is the verb's per-invocation compute, clamped to the operator ceiling. A verb that calls this one can [limit that call further](guides/composition.md#limit-one-call). A JavaScript or Python
verb is parsed on every call out of that fuel, so a large source (roughly 73 KB of Python or 185 KB
of JavaScript, depending on the source) can exhaust the default and answer `429` unless it is
deployed with a higher `fuel`. A `POST /act/modules` of a JavaScript source over 163,840 bytes or a
Python source over 65,536 bytes with no `fuel` says so in its `warnings`; those lines hold at the default 200 million fuel, and an operator ceiling below it lowers them in proportion.

`produces` declares the verb's **output media type** (e.g. `text/html`), which the invocation
response carries. Absent, a script verb (`lang=text/javascript` or `text/x-python`) answers `application/json`, the type its runner returns for an object or array, and a wasm component answers `application/octet-stream`. A verb that returns text sets `produces=text/plain`. A redeploy that leaves it out goes back to the default. A code replacement or a rollback keeps a declared type, and an undeclared one follows the language of the new code. It must be exactly one ASCII media type of at most 256 bytes, parameters included
(optional parameters allowed, no comma list): anything else is `400 invalid-input`.

**Capability grants.** A verb holds a gated capability when its code declares it and its deployment
grants it. A component declares a capability by importing its interface; a JavaScript or Python verb
declares every capability the shared runner imports. The grant flags `object`, `compose`, `event`,
`llm` and `webhook` each take exactly `allow` or `deny`; any other value is `400 invalid-input`
naming the parameter. What an omitted flag means depends on the capability, and is the same for every
language:

- `object` and `compose` are granted when the flag is omitted or `allow`, and withheld with `deny`.
- `event` (event publish), `llm` (the typed-connector capability) and `webhook` are granted only
  with `allow`. An omitted flag withholds them, as `deny` does: they spend money, send data to a
  third party, or reach subscribers and start other verbs, so the deployer names them.

A flag never adds an import: `allow` for a capability the code does not declare is accepted and
grants nothing. A verb whose declared capability is withheld deploys, and each call through that
capability is refused `403 forbidden` with a detail that names the flag. When the frame lacks the
capability because a verb that composed it does not hold it, the detail says so.

`deny` is accepted for all five flags. `allow` for a capability this server does not implement is
`400 invalid-input` naming the parameter, and nothing is deployed: `webhook=allow` always (this
host has no `webhook` capability), and `llm=allow` on a server that does not advertise
`llm-connector`. A request that sends `deny` for every capability a verb does not need works on
every server.

The `201` body's `imports` lists the interfaces the verb holds: what it declares, less each gated
interface the deployment withheld. Its `warnings` has one string for each declared capability
withheld because its flag was omitted (`event is withheld: …`). A function can hold neither
`event` nor `llm`, whatever its flags say, so neither is listed or named for one, and its
`event.publish` or `event.publish-ephemeral` gets `403` `forbidden-side-effect`. A stated `event=allow` is still stored, so a
redeploy of the route as an action holds it. Deploy refuses a `function`-kind wasm component that
declares `llm` at all.

A redeploy to a route that already holds a verb keeps the stored grant, granted or withheld, for
each flag it omits; only a stated flag changes it. The omitted-flag rule above applies at the first
deploy, and at a redeploy whose code declares a capability no earlier deploy of the verb declared.
`PUT :verb/code`, a rollback and a policy write change no grant: a replacement that drops an import
and a later one that restores it end granted, and a stored `deny` stays denied. A verb stored
before this rule keeps the grants it was deployed with.

The verb's [discovery entry](#discovery) and `meta` list the same interfaces as `imports`. For
example, a script deployed with `object=deny` cannot read object data through `obj`, and one
deployed without `event=allow` cannot `publish`.

> [!WARNING]
> `produces: text/html` is attacker-controlled output. A verb that renders object data to
> HTML is emitting bytes derived from possibly-malicious uploaded data. The host hardens every verb
> response with `X-Content-Type-Options: nosniff` and a strict `Content-Security-Policy` (and serves
> a script-capable non-HTML type such as SVG or XML as `Content-Disposition: attachment`), but the
> **verb must still** escape raw HTML *and* allow-list URL schemes (reject `javascript:`/`data:` in
> links/images) — see [`render-html`](../examples/render-html/) for the reference. Don't serve such
> output same-origin with privileged cookies.
>
> The policy ends in a bare `sandbox`, which gives the response an opaque origin (it cannot read or
> write same-origin storage or cookies) and stops a `<meta http-equiv="refresh">` in verb-authored
> HTML from navigating the reader, a channel no other directive covers. It also blocks popups
> (`target="_blank"`), downloads started from the page, and media autoplay, so those links and
> buttons in a verb's HTML do nothing. It does not stop the page sending data to a remote image URL,
> including a CSS `url()` in inline style (`img-src` stays open), so the rule above holds.
>
> The policy's `frame-ancestors 'self'` lets only a page on the host's own origin frame a verb
> response or a served blob; an `<iframe>` on any other origin is refused. An app served from a
> different origin than the host fetches the HTML and shows it in a `srcdoc` or `blob:` frame. The
> host's CSP does not reach that frame, so give it a `sandbox` attribute **without**
> `allow-same-origin`; the frame then has an opaque origin and cannot touch the app's page. A worked snippet
> is in [Show a verb's HTML in your app](guides/browser-apps.md#show-a-verbs-html-in-your-app).

The host validates the upload, checks the import allow-list (rejecting disallowed imports with
`403 disallowed-import`), content-addresses and persists it, and registers the route. Returns
`201 Created` with a `Location` of `/act/<verb>` and a body of `verb`, `kind`, `sha256`, `deploymentTag`, `imports` and `warnings` (an array of strings, empty when the deploy drew none). A create and a replacement both draw these warnings; `PUT …/code` answers `204` with no body and carries none of them, nor any `Restact-Warning` member for them, so they are `POST /act/modules` only:

- When you omit `fuel`, the host warns if parsing the source on every call could exhaust the compute budget and cause `429` `cpu-budget`. At the default 200 million fuel, the warning appears above 163,840 bytes for JavaScript or 65,536 bytes for Python. Setting `RESTACT_MAX_VERB_FUEL` below 200 million lowers both thresholds proportionally. The warning names the language, source size and effective default fuel, and suggests raising `?fuel=`. When the default already equals the ceiling, reduce the source size or ask the operator to raise the ceiling.
- A verb named `get`, `list`, `create`, `update`, `set` or `delete`, with accessor dispatch on, gets one entry saying the name is an accessor, which method and path it now serves on its object, and that it is not a read or write boundary: the object's `$policy` is. It also carries the `Restact-Warning` member `accessor-name;verb=<name>`.
- Each `calls` entry with a `{…}` segment gets one entry saying that it names one object and is no pattern: the first eight are named and the rest counted.
- A [lifecycle hook](guides/lifecycle-hooks.md#objects-the-hooks-owner-cannot-read), on a server with authentication and with hooks on, gets one entry when the hook's owner could not read somebody else's object at its pattern that stores no `$policy`: the hook is skipped for such an object. The entry names two ways out, `$policy.read` on the object or `"inherit": ["read"]` on a folder above it.

**`Restact-Warning`.** A `POST /act/modules` of a verb under an accessor name, with accessor dispatch on, carries the member `accessor-name;verb=<name>` (see the warnings above), beside the member below when that applies. Deploying a verb named `get` or `list` with accessor dispatch on, and a `PUT …/policy` that changes such a verb's policy, can answer with a `Restact-Warning` header (a list of tokens with parameters) when the verb's `execute` policy is narrower than the read it fronts:

```
Restact-Warning: accessor-read-boundary;verb=get;target=object
```

`verb` is `get` or `list`. `target` is `object` for a concrete route, where the check reads the object the verb is deployed on, and `instance` for a pattern route whose only `{…}` is the last segment, where it reads the policy a new instance gets without its own (the default, or the nearest governing anchor). The header appears only when the caller manages what it needs to look at, and never for any other route shape, a refused read or a store fault. Both `201` and `204` carry it; a code-only edit or a rollback keeps the policy and sends nothing. A `PUT …/code` that creates a definition sends it as a deploy does. The check follows `readers:` matchers one level when the caller manages the object they name, at most 8 of them, each costing a read of that object and its ancestors. It does not see a `$policy` widened afterwards, an instance created with its own wider policy, or descendants served through the ancestry walk, so silence is not a guarantee. The header is advisory, is not advertised in discovery and does not change the status or body; a client ignores members it does not know. A browser client reads it when [`RESTACT_CORS_ALLOW_ORIGIN`](configuration.md) is set. The `restact` command line prints it and the [`restact mcp` bridge](../cli/docs/mcp/README.md) returns it. The rule behind it is in the data plane's boundaries above.

A `PUT …/props` that is accepted while another verb's declaration of the same name overlaps answers its `204` with the member `property-overlap`. `GET …:verb/history` lists the overlaps in [`propertyOverlaps`](#overlapping-declarations).

**Private by default (feature `verb-private-default`).** A new verb's `read`, `execute` and
`write` policies admit only the deployer. Other principals cannot see it in [discovery](#discovery)
until the owner shares it. Set `exec=public` to let anyone discover and invoke it while keeping
`read` and `write` private. Set `exec=owner` to limit execution to the owner. Any other `exec` value, empty included, is
`400 invalid-input`. On an anonymous-open host (no auth configured) every caller is the owning
anonymous principal. The host still validates `exec` and preserves the policy on replacement.
Without the feature, a new verb defaults to `public` for `read` and `execute` and `owner` for `write`.

**Whose authority applies.** `exec` controls who can invoke the verb. By default, the verb
uses that caller's authority. With `runs_as=owner`, the host checks the caller's permission to execute
first, then runs the verb with the owner's subject alone. The host charges ordinary invocations
to the original caller and verified webhook deliveries to the verb owner's separate webhook account.
See [Identity and authority](concepts/identity-and-authority.md#running-as-the-owner).

**Replacing a verb.** A `POST` at a route that already holds a registration replaces it. A
replacement by the owner **keeps the existing policy**; `exec`, when given, overrides `execute` and
nothing else. To change any other part of the policy, use `PUT …/policy`. A replacement by a
non-owner holding `write` keeps the policy verbatim and refuses `exec` (`400`).

**Create-only (feature `verb-conditional-requests`).** Send `If-None-Match: *` to create the verb
only if the route is free: when a registration already exists at that exact route (the reference
host refuses an object path with an empty segment, `400`, and treats any `{name}` wildcard as `{id}`, exactly as for replacement),
the host answers `412 precondition-failed` and changes nothing, or the replacement's `401`/`403` if
you could not have replaced that verb (under `strict` object binding `409` `object-binding`, as for an absent object, if you may
not read the object either). Of concurrent create-only requests for one route, at most one succeeds (on PostgreSQL
across all nodes; see the paragraph on conditional management writes below). Any other `If-None-Match` value is
`400`, and so is `If-None-Match` together with `If-Match`.

**Replace only what you read (feature `verb-conditional-deployment`).** A deploy states every option again, so two
people who each read a verb, change it and deploy it can undo each other's work. To prevent that, send the verb's
deployment tag in `If-Match`. The tag is the `deploymentTag` member, quotes included, of the `201` of a deploy and of
`GET …/meta`.

- The deploy replaces the verb only if the tag still matches. If the code or an option changed since you read it, the
  answer is `412` `precondition-failed` and nothing changes: read `…/meta` again and repeat your change.
- `If-Match: *` replaces whatever is there and never creates. A route without a verb of its own is `412` for a tag and
  for `*`, also when it inherits one.
- `exec` with `If-Match` is `400`: it changes the policy, which the tag does not cover. Deploy first, then set
  `execute` with `PUT …/policy`, which has a tag of its own.
- The comparison comes after the authorization checks and in the same serialized step as the write. Of several deploys
  that send the same tag and change the verb, one succeeds.
- The tag covers the code and every option that `…/meta` shows under `verb`, except the data properties. A change of
  only the `verify_secret` name keeps it. `PUT …/code` and a rollback to another version change it. So can an upgrade of the
  server or a new limit set by the operator; the next conditional deploy is then `412` once.

Without the feature an `If-Match` here is `400`. A verb has four tags, each for its own writes:

| Tag | Where you read it | Where you send it in `If-Match` | Changes with |
|---|---|---|---|
| deployment | `deploymentTag` in the `201` of a deploy and in `GET …/meta` | `POST /act/modules` | the code and the options |
| code | `ETag` of `GET …/code` and `PUT …/code` | `PUT …/code`, `DELETE …/code`, `POST …/rollback` | the code |
| policy | `ETag` of `GET …/policy` and `PUT …/policy` | `PUT …/policy` | the policy |
| data properties | `ETag` of `GET …/props` and `PUT …/props` | `PUT …/props` | the data properties |

**Discovering the endpoint (feature `verb-reference-deployment`).** A host that advertises
it accepts `POST /act/modules` as described here. A host without the token may still accept it, so a client may try; if the host refuses it as unsupported (`404`, `405` or `501`), it does not accept verb deployment this way; do not retry.

```sh
curl -X POST -H 'Content-Type: application/wasm' --data-binary @verb.wasm 'localhost:8080/act/modules?verb=docs:summarize&kind=action&calls=docs:wordCount&exec=public'
# create-only: 412 if docs:summarize already exists
curl -X POST -H 'If-None-Match: *' -H 'Content-Type: application/wasm' --data-binary @verb.wasm 'localhost:8080/act/modules?verb=docs:summarize&kind=action'
# replace only the deployment you read: 412 if somebody deployed in between
TAG=$(curl -s localhost:8080/act/docs:summarize/meta | jq -r .deploymentTag)
curl -X POST -H "If-Match: $TAG" -H 'Content-Type: application/wasm' --data-binary @verb.wasm 'localhost:8080/act/modules?verb=docs:summarize&kind=action&fuel=50000000'
```

**Source languages.** The upload names the language of its body. The `?lang=` query parameter decides when it is
sent, whatever the `Content-Type` says. Without it the `Content-Type` decides, its parameters ignored:
`application/wasm` is a WebAssembly component. An upload with neither is refused `415` (`unsupported-language`)
and nothing is stored, so with `curl --data-binary`, which sends `application/x-www-form-urlencoded` by default,
always name the type. With the optional
`source-languages` feature the host accepts `text/javascript`: the script is stored as the verb's source and **interpreted**
server-side by the shared QuickJS runner (no client compile, no per-upload compilation). The upload
is syntax-checked at deploy by a compile-only parse; a script that does not parse is rejected
**`422` (`restact_code: invalid-source`)**, carrying the engine's message — instead of a `201` that
only fails at first invoke. A check that outruns the operator's window (`RESTACT_SOURCE_VALIDATE_WALL_MS`) is
not a verdict on the script: it is **`503` `unavailable`** with `Retry-After`, and nothing is stored. Runtime faults still surface at invoke (`script-error`). A language with
no registered runtime returns `415` (`unsupported-language`).

```sh
curl -X POST -H 'Content-Type: text/javascript' --data-binary @verb.js \
     'localhost:8080/act/modules?verb=docs:summarize&kind=function&lang=text/javascript'   # -> 201
```

The host likewise accepts `text/x-python` when its monty runner is present; the same
deploy shape applies with a `def invoke(input)` script:

```sh
curl -X POST -H 'Content-Type: text/x-python' --data-binary @verb.py \
     'localhost:8080/act/modules?verb=docs:summarize&kind=function&lang=text/x-python'   # -> 201
```

`http=true` declares an HTTP verb (feature `verb-http-handler`, offered when discovery lists the token). The
other four parameters are refused without it: `request_query` names the query parameters the verb reads (feature `verb-http-query`; at most 16 names of 1 to 64 unreserved characters, never `input`, `access_token` or a name starting with `_`; `*` makes the verb accept and drop the others; refused with `verify`; an accessor may not name `meta`, `raw`, `scope`, `after` or `ephemeral`), `request_headers` names the request header fields the verb reads
(at most 16, each in the ceiling listed in discovery as `service.httpVerbs.requestHeaders` and off the host's deny list), `http_produces` the media types it may set besides `produces` (at most 16, none
that only the server writes), and `redirects` the redirect grant (`none` by default; `none` only on an accessor).
On a host that does not offer the token these are unknown parameters (`400`). The server adds `verb-http-handler` to
the verb's `requires`. A code replacement and a rollback keep the declaration; a profile deployment states it again,
and omitting it declares none, with a warning, unless the verb is verify-gated: that verb keeps its declaration until `verify=none`.

#### A refused deploy parameter

A refusal that one query parameter caused names it in `errors[0].source.parameter`: `fuel=abc` and an unknown
parameter are a `400`, a `requires` token the host lacks is a `501`. Where two parameters conflict, it names the first
one in the `detail` to which the request gave a conflicting value; a refused call graph always names `calls`. The
`exec` that `verify` needs is named even when the request left it out. The name is the parameter as decoded from the
query, never its value; an unknown name is escaped and cut to 64 characters.

A `401`, a `409`, a `412`, a quota refusal and a refusal of the body have no `errors`, and neither has a `403`.
There are also none on a refusal about what a secret holds, or on one where the value
at fault was kept from the stored verb and the request sent no parameter of that conflict.

`PUT …/code` names an unknown parameter the same way.

### Verb properties

A verb is an object; its facets are addressed as properties and operated on with ordinary HTTP
methods. The conventional (RECOMMENDED, not required) names are below.

`PUT …/code` can create a definition at the request's concrete route ([Overriding an inherited verb](#overriding-an-inherited-verb)). It and `PUT …/policy` refuse a route over `RESTACT_MAX_ROUTE_BYTES` (default 1024 bytes, counting the longer of the decoded route and its stored `{id}` form) with `400 invalid-input`; reads, `DELETE`, `PUT …/props` and rollback of a stored route are not checked against that bound, but no route's object part can exceed the 1024-byte object-path cap.

| Property | `GET` | `PUT` | `DELETE` | Notes |
|---|---|---|---|---|
| `…/code` | read effective code (`Accept` negotiates source vs. wasm, and a script verb's answer lists `Accept` in `Vary`); `ETag` = sha256 of the source (or the component) | upload/replace (`Content-Type` = language); where the verb is only inherited, create your own definition ([below](#overriding-an-inherited-verb)) | remove | wrong type → `415`; oversized → `413`; a `GET` carries `X-Content-Type-Options: nosniff` and the strict Content-Security-Policy that verb output gets |
| `…/policy` | read the authorization policy (with its own `ETag`†) | set the actions you send (omitted actions keep their value; fail-closed validation → `400`); owner-only (`manage`); the `owner` member can only restate the current owner; `404` where no definition is stored at the route | — | `{owner, read, execute, write}`, and `invokerVia` when it is set; each action is one matcher or an OR-list |
| `…/meta` | the verb's discovery entry and more: `route` and `verb` exactly as discovery gives them (kind, binding, limits, declared capabilities, call graph; a data property's `default` and `acl` are not in it, `…/props` has them), plus `owner`, `grants` (the gated capabilities the verb holds, `[]` when none), `limits`, `deploymentTag` (the tag a [conditional deploy](#deploy-a-verb) sends; a native verb has none), `sourceMediaType` (only for a verb deployed from source), `boundVia` (only while the verb is stamped) and `paused: true` (only while a hook is paused); no `ownedByCaller`; every reader gets the same body | — | — | read-only |
| `…/access` | what an invocation at this path runs and whether you may read and run it ([below](#your-own-access-to-a-verb)) | — | — | read-only; feature `verb-access-read` |
| `…/props` | declared data properties, a JSON object whose only member is `dataProperties`, an array of declarations (with its own `ETag`†) | replace every declaration with the same object (a bare array, a missing or non-array `dataProperties`, or a declaration or `acl` that is not an object is `400 invalid-input` and changes nothing; a name beginning `$` or `@` is reserved → `400`; each `name` and `type` at most 256 bytes, at most 256 declarations, `scope`, if present, `instance` or `shared`, each `acl.read`/`acl.write` list 1 to 64 matchers of at most 512 bytes, each a known [matcher](concepts/identity-and-authority.md) for a property ACL, and `sub:`, `role:`, `group:`, `scope:` and `claim:` followed by a name (leave a list out for its default: `read` `public`, `write` `owner`), and a `default` at most 64 KiB (measured as a stored value), `maxBytes` (feature `property-max-bytes`) an integer from 1 to 1,048,576 that a `default` beside it does not exceed, and the whole array at most 2 MiB once parsed (the same estimate as the per-object cap), else `400 invalid-input`, never truncated, and the old declarations stay (a stored set that breaks one of these rules still loads; `GET` shows a stored matcher the server does not know as it was stored, and sending that answer back is refused until it is corrected); a declaration member other than `name`, `scope`, `final`, `type`, `default`, `maxBytes`, `inherit` and `acl`, an `acl` member other than `read` and `write`, or a body member other than `dataProperties` is the same `400`, never ignored). A name that another verb's rule covers can be `409` ([below](#overlapping-declarations)) | — | the data-property profile |

Every property that serves `GET` serves `HEAD` under the `GET`'s authorization (the same status, `ETag` and `Content-Length`, no body), and `OPTIONS` and a `405` list `HEAD` in `Allow` beside `GET`.

Each policy action (`read`/`execute`/`write`) is an OR-list of **canonical subject matchers** —
`public`, `owner`, `sub:<id>`, `role:<r>`, `group:<g>`, `scope:<s>`, `claim:<k>=<v>` (the
same vocabulary as per-property ACLs and object `$policy`), plus, in verb policy only,
`readers:<path>` (feature `readers-matchers`): it admits whoever may currently `read` the
object at `<path>`, checked on every request, so sharing or unsharing that object shares or unshares
the verb. The matcher does not admit a caller who may not read the object, and an object that is
absent or whose `$policy` is malformed admits no one. When the host cannot read what the rule needs and
no other matcher admits the caller, the answer is `503` `unavailable` with `Retry-After` in place of
`401` or `403`, and listings leave the verb out. `readers:` in object `$policy` or a property ACL is `400`. **Careful:** `readers:` admits every caller,
anonymous included, when it points at an object that everyone may read: one that `anonymous` owns, or one whose own `$policy` or
folder names `public`. Point it at an object whose own `$policy` names its readers.

A verb created through `POST /act/modules` starts owner-only for every action
(feature `verb-private-default`). Use `exec=public` to open `execute`.
`PUT …/policy` accepts a JSON object with only `owner`, `read`, `execute`, `write` and `invokerVia`.
Omitted actions keep their current values, so `{"execute":"owner"}` leaves `read` and
`write` alone. Each action takes a matcher string or a nonempty array of up to
**64 matchers**, each at most **512 bytes**. An unknown member, an invalid action value
or matcher, or either limit exceeded returns `400 invalid-input` without changing the policy.
`GET` returns a single matcher as a string and multiple matchers as an array.

`invokerVia` (feature `identity-invoker`) names the accounts whose `runs_as=owner` verbs may call this
verb for somebody else, so that it can still ask who that is with `invoker()`
([Who started the call](authoring-verbs.md#who-started-the-call)). It takes one `sub:<id>` matcher or an array of
them, within the same limits, and any other matcher is `400` `invalid-input`. It lets nobody call the verb:
`execute` does that. A write that leaves it out keeps it and an empty array clears it. A redeploy, a code
replacement and a rollback keep it. `GET` shows it only when it is set.

A verb's owner is fixed. The `owner` member of a `PUT …/policy` body is read like this:

| `owner` member | Result |
|---|---|
| absent | the owner is kept |
| a string exactly equal to the current owner (no trimming, no case folding) | no-op; the rest of the body applies |
| a string that differs | `403` `forbidden`; nothing in the body is applied |
| present but not a string | `400` `invalid-input` |

Re-registration, an edit by `PUT …/code`, `PUT …/props` and rollback keep the owner too. A `PUT …/code` that [creates a definition](#overriding-an-inherited-verb) makes the caller its owner. An operator can recover
ownership with [`POST /admin/reown`](#operator-ownership-recovery-post-adminreown).

**History and rollback (feature `verb-history`).** `GET …:verb/history` returns the verb's current
hash triple, owner and timestamps plus a bounded, newest-first list of superseded deployments (never the
code bytes); it needs `write` on the verb. It also lists [overlapping data-property declarations](#overlapping-declarations) in `propertyOverlaps`, when there are any. The current code, and each entry whose code was written through a delegated credential, carries `deployedVia`, the delegation's actor, beside `deployedBy`. `POST …:verb/rollback`, naming a history entry by its full
hash triple, rebinds the verb's code to that version and changes nothing else (owner and policy are
kept). It is gated like `PUT …/code`. Under `strict` object binding a caller whom the verb's rules refuse and who may not read the object gets `409` `object-binding`, as for an absent object. A component's code replace, a rollback to a component and a policy write on one compile under the same compile scheduler as a deploy, before any lock and holding no wasm permit while they wait; one that finds the verb changed between that compile and its commit is `503` "the verb changed while this write was being prepared; retry" (`Retry-After: 1`) and changes nothing.

A policy write also checks the stored code. Where that check fails, the write answers as a deploy of the code does, for example `400` `invalid-call-graph` (a function whose callee has since become an action) or `403` `disallowed-import` (an import the host no longer offers), with no `Retry-After`, and changes nothing. Deploy the verb again with code and calls the host accepts.

**Store faults on the management plane.** A `:verb` request or a deploy whose store read or write fails, or
that cannot take its lock, is `503` `unavailable` with `Retry-After: 1`. That covers `GET` and `HEAD` of
`…:verb/code` and `…:verb/history`, an `If-Match` the host could not evaluate and a rollback whose version
could not be read. A write refused because one of the store's files is damaged (an operator restores it from a
backup) is a `503` with no `Retry-After`, except that one refused because a `readers:` rule could not be
checked carries it; a damaged PostgreSQL record is answered like a failed read, with it. Stored code that is missing or damaged is not a store fault.
`GET …:verb/code` then answers `404` `not-found`, "no code stored" for a component and "no source stored" for a
source verb, whose `Accept: application/wasm` still returns the runner component. A rollback to such code is `409` `conflict`. So is a policy write on a component whose current
code is lost; a props write on a component, and a policy write on a source verb, are a `503` with no `Retry-After`.

† **Conditional management (feature `verb-conditional-requests`).** `code`, `policy` and
`props` each carry their own `ETag`, and a policy change never invalidates a code tag (or the
reverse). `If-Match` is honoured on `PUT`/`DELETE …/code`, `PUT …/policy`, `PUT …/props` and
`POST …/rollback` (compared with the current code tag: use the `ETag` of the default, source
representation of `GET …/code`, not of an `Accept: application/wasm` read); a stale tag is `412 precondition-failed` and
nothing changes. The tag names the stored code, so a guarded `PUT …/code` may upload another language. Successful `PUT`s return the new tag. Preconditions are checked only after
authorization: a caller without the right gets its `401`/`403`, never a `412`. The reference host runs every
write to a verb, and every `POST /act/modules` to the same exact path pattern and verb name (a write to an instance
path of a wildcard verb is keyed on that instance path), in one serialized step, so two conditional writers to one
facet cannot both succeed and a policy write is never lost to a concurrent re-upload. On PostgreSQL the step is cluster-wide: it
holds a `verb:`-namespaced advisory lock, and re-reads the route from the store before the gate, precondition and write;
if that re-read fails, or the stored verb cannot be loaded on that node, the answer is `503` and nothing is written (only the failed re-read carries `Retry-After: 1`). When the stored code is missing or damaged, the verb's owner can still replace the code, roll it back or delete the verb, and an operator can delete a root-scope verb; send that write without `If-Match` or with `If-Match: *`, which matches every verb that exists, because a tag read before the loss may no longer match. A write to an
instance path of a wildcard verb is authorized against the definition the store holds, not this node's possibly stale copy; if its
exact key was deleted while the write waited for the lock, the answer is `503` and nothing is written. A stored definition this node cannot load fails the write only if it could be the one that resolves, and then the `503` says an operator must repair it (a transient read error says to retry). `PUT …/props` takes one
lock per number of path segments on every backend, and on PostgreSQL its check for [overlapping declarations](#overlapping-declarations)
reads the shared store, so it sees those of every node (`503` when they cannot be read); this check assumes every node registers the same native
verbs. In-process and filesystem hosts serialize within the
process. An `If-Match` or `If-None-Match`
value that is not visible ASCII is `400`, never ignored.
Without the token,
only `PUT …/code` honours `If-Match`.

Choose the example you need. **The DELETE command removes the verb.** The policy examples
after it assume the verb is still deployed.

```sh
curl localhost:8080/act/docs:summarize/meta
curl -i -X OPTIONS localhost:8080/act/docs:summarize/code     # the Allow set for this property
# simple (string) form — owner-only execute:
curl -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"owner"}' \
     localhost:8080/act/docs:summarize/policy                  # -> 204
# rich form — execute admits either role (OR-list):
curl -X PUT -H 'Content-Type: application/json' \
     --data-binary '{"execute":["role:editor","role:admin"]}' \
     localhost:8080/act/docs:summarize/policy                  # -> 204
curl -X DELETE localhost:8080/act/docs:summarize/code          # -> 204
# share with whoever can read workspace ws/1 (feature readers-matchers):
curl -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":["owner","readers:ws/1"]}' \
     localhost:8080/act/docs:summarize/policy                  # -> 204
# conditional policy edit (feature verb-conditional-requests):
curl -i localhost:8080/act/docs:summarize/policy               # -> 200, ETag: "<tag>"
curl -X PUT -H 'If-Match: "<tag>"' -H 'Content-Type: application/json' \
     --data-binary '{"read":"public"}' localhost:8080/act/docs:summarize/policy   # -> 204, or 412 if changed
```

#### Your own access to a verb

`GET …/access` (feature `verb-access-read`) says which definition a path runs and what you
may do with it, without running it. `GET /act/lists/42:tidy/access` answers, for example:

```json
{"route": "lists/{id}:tidy", "kind": "action", "runsAs": "owner", "invoker": false, "read": false, "execute": true}
```

- `route` is the pattern of the definition that would run, as discovery shows it, and `kind` is `function` or `action`.
  `runsAs` is `owner` or `caller`, and `invoker` says whether the verb can learn who called it. All six members are always there.
- `read` is whether you may read `…/meta` and `…/code`. `execute` is whether the verb's policy and the operator's trusted
  authors let you run it. It is `false` for an action when you hold a read-only delegated grant.
- `"execute": true` is no promise. The call can still be refused, for example by a quota or because the verb cannot run as
  its owner now. A verb that checks a webhook signature also needs a valid signature.
- Whoever may read `…/meta`, or is shown the verb in discovery, gets this answer. Anyone else gets what `GET …/meta` gives
  them (`401`, `403` or `404`), and a policy the server cannot decide is `503`.
- The answer names no owner, has no `ETag`, carries `Cache-Control: no-store` and ignores preconditions.

#### Keeping a closed data property

A data property is closed when it is `shared`, or its `read` list does not hold `public`. While an object is stored
that such a rule may cover, the rule is not taken away:

- a `PUT …/props` that leaves out its name is refused `409` `conflict` and stores nothing;
- a `DELETE …/code` of a verb that declares one is refused `409` `conflict` and removes nothing.

The rule of a verb may cover the objects below the part of its path before the first `{…}`. A path with no `{…}`
covers the object at it too, and a path that begins with `{…}`, like a verb with no object path, covers every object.
Neither write is refused for an `instance` name that another verb which stays declares with the same `read` list, on a
path of the same length that covers every object the rule may cover. One such verb is enough, whatever other
overlapping rules of the name say, because they all apply together. A `shared` name is always held. The `detail`
names the properties that are held. To remove one, first write it with `scope` `instance` and `read` `["public"]` in a `PUT …/props`, then
remove it. After that first write, everyone who may read an object can then read a value it holds under that name. A
`PUT …/props` that keeps the name, a code replacement, a rollback and a redeployment are not refused for this. Write
limits are not held: a `write` list or `final` goes with its declaration, without a refusal. Under strict object
binding, a `DELETE` of an object is held by the same rules while objects are stored below it
([Data plane](#data-plane-the-noun)). Where the write that opens a rule would itself be refused for overlapping
another verb's ([Overlapping declarations](#overlapping-declarations)), the `detail` says so and what to do instead,
without naming the other verb. Where the stored declarations hold a matcher the server does not accept, that write
would repeat it and be refused, so the `detail` says that whoever may write the declarations has to correct it first.
For a path that begins with `{…}` under `strict` binding, the server
takes no such correction, and the `detail` says what is left. The refusal of a delete names the matcher. The refusal of a `PUT …/props` names none; `GET …/props` shows it to
whoever may read the declarations. A higher owner has to remove its rule, or give it the same `read` list where both are
`instance` rules and that rule covers every object of yours; opening theirs is not enough. Where an object `DELETE` is
held by two overlapping rules, and one is open or both are `instance` rules with the same `read` list, first delete one
verb's code, the open one if there is one, then open the rule that stays. Two overlapping closed rules that differ, or
are shared, have no step besides deleting the objects stored below; saves refuse such a pair, so it comes only from a
native verb, a changed owner above, or a record stored without that check.

A `PUT …/props` that only opens closed declarations (the same names, every other field unchanged) is also accepted
where the write would otherwise be refused and the caller can remove the verb: under strict binding, when the object
the verb is bound to is missing and a `DELETE` of that path would remove the verb but for its closed
properties; and for the root-scope operator on a verb at root scope. A write accepted only for this reason needs `If-Match` with the
current tag of the declarations: without it the refusal is the ordinary one, and a stale tag is `412`. The root-scope
operator on a verb at root scope and, for a verb with a closed
declaration, whoever may delete its missing bound object in the case above may also `GET …/props` of it.

#### Property size limits

With the feature `property-max-bytes`, a declaration of either scope may carry `maxBytes`: the largest value, in bytes, that a write stores in the property. A string counts its UTF-8 bytes and any other value its canonical JSON. A host without the feature refuses the member with `400` `invalid-input`.

Every write of a value is checked, from a client or a verb. A larger one is `413` `object-too-large`, and the `detail` names the property and the limit. A verb may catch the error and store a shorter value; this refusal does not end the call, as one by `acl` or `final` does. Where no object is stored, a `set-at-if` whose comparison fails answers `precondition-failed`, whatever the size of the new value. A write held until the commit is checked again there, and if it no longer fits, the call answers `413` and none of its held writes is stored.

A stored value that is over a new limit stays readable. The next write of the property must fit, or the property is removed: a removal is never refused for size. A binary value is not covered.

#### Query parameters on a verb property

No property takes a query parameter. A request that carries one is refused `400` `invalid-input`, with the name in
`detail` and in `errors[0].source.parameter`, and nothing changes. This holds for every property and every method but
`OPTIONS`, which does not read the query. Names are compared after decoding, an empty name (`?=x`) is a name too, and a
refusal never repeats the value. Of several names it reports `access_token` or one that starts with `_` first, else the
first sent.

The request alone decides it, so the answer is the same whether or not the verb exists or the caller may read it. An
unknown property name, or a method the property lacks, is `400` with a parameter and `404` or `405` without one. These
answers come first: the `401` or `403` that the credential alone decides, the `403` for a write to a server-provided
verb, the `501` for a nested verb path, and the `400` for a body that repeats a member name or holds U+0000.

#### Overlapping declarations

Two verbs can declare the same data property for the same objects, for example one on `notes/{id}` and one on `notes/7`. Their patterns overlap when they have the same number of segments and at each position the segments are equal or one is a `{…}`. A `PUT …/props` is refused `409` `conflict`, and changes nothing, when it declares

- a name that an overlapping rule of a higher owner covers. A rule belongs to the owner of its verb. The higher owner is the one who owns the first object, from the top, on the path that both patterns spell out the same way; if neither owns one there, the later save is refused;
- a `shared` name that any other overlapping rule covers, whoever owns it;
- a name that another verb on exactly the same pattern declares, whoever owns it.

The detail lists the refused names of the request together, up to 4096 bytes, and then counts the rest. It names the other verb only if you may read that verb. A name whose stored declaration you send unchanged is not checked again.

Other overlaps are accepted with `Restact-Warning: property-overlap`: two `instance` rules of one owner, and a rule of the higher owner over an older one.

The rules for a name on patterns of the same number of segments apply together to the objects they match:

- reading needs every `acl.read` list to admit the caller, and writing or removing needs every `acl.write` list;
- one `final` rule makes the property write-once;
- the smallest `maxBytes` applies;
- one `instance` rule makes the value the object's own, and `owner` then means the object's owner in every list, those of the `shared` rules included;
- `default`, `inherit` and `type` come from the most specific rule of that scope (from the left, a literal segment before a `{…}`; on one pattern, a native verb before an uploaded one);
- when every rule is `shared`, `owner` in each list means the owner of the verb that carries it, and the value is stored for the most specific pattern.

A rule on a pattern with more segments does not add up with these: it replaces them for the objects it matches. So declare a rule on the pattern of the objects that carry the property, and treat a missing property in a verb as the restrictive case, since a read list can hide it.

To see which names overlap, read `GET …:verb/history`, which needs `write` on the verb. Its `propertyOverlaps` member, left out when empty, is an array of `{"name", "kind", "route"}`. `route` is the other verb, sent only if you may read it; verbs you may not read share one entry per name and kind. `kind` is `same-level`; `instance-over-shared` when your rule is `shared` and the other is `instance`; or `deeper` when the other pattern has more segments and replaces your rule for the objects it matches. The array holds at most 256 entries, ordered by name, kind and route. When some were left out, the body also has `"propertyOverlapsTruncated": true`.

#### Overriding an inherited verb

Writing follows the prototype model. `GET …/code` returns the effective code, resolving up the chain,
and `PUT /act/docs/42:noise/code` writes `noise` *on that entity*. What it does depends on what is
there:

| Definition stored at the exact route | Verb inherited | `PUT …/code` |
|---|---|---|
| yes | either | edits that definition (`204`); needs `write` on it |
| no | yes | creates a definition you own (`201`) |
| no | no | `404` `not-found`; nothing is stored |

**Who may override.** You need what a `POST /act/modules` at that route needs, plus `read` on the
inherited code. You do not need `write` on the inherited verb. A caller who may not read the code
gets the answer `GET …/code` gives.

**The answer.** `201` with `ETag`, `Location` and the body of a deployment; its `warnings` name each
capability that was withheld. `If-Match` is compared with the inherited code, which is what
`GET …/code` returns. `If-None-Match` on `PUT …/code` is `400`, for an edit too: to create only,
use `POST /act/modules` with `If-None-Match: *`.

**What the new definition holds.**

- You own it, and only the owner may write it. It runs as its caller.
- It keeps the kind, limits (within the server's ceiling), `calls`, `requires`, `produces`, the
  `http` declaration, description, input and output schemas, and every capability the inherited
  verb had withheld. The kind and owner behind each call are recorded again.
- It keeps the inherited `read` and `execute` rules, where `owner` now means you. So an override of
  a public verb is public at once, and where `execute` does not admit you, you cannot run it until
  you set its policy.
- Its history starts empty. Data-property declarations are not copied: the inherited ones still
  apply to the object.
- It counts against your verb quota.

**What is refused.** The write is `409` `conflict`, naming `POST /act/modules`, when the inherited
verb runs as its owner, is a lifecycle hook, verifies webhooks, has the `invoker`, `event` or `llm`
grant, or is provided by the server.

**Policy.** A policy write creates nothing. `PUT …/policy` where no definition is stored at the
exact route is `404` `not-found`, as `PUT …/props` is there. A caller without `manage` on the
inherited verb gets that refusal first. To give one path its own rules, save the code there, then
set the policy.

Which properties exist, and which methods each accepts, is host-defined and discoverable — clients
learn it from `OPTIONS` (the `Allow` header) and the discovery manifest, never by guessing.

## Discovery

Check the discovery manifest for supported features. Send an OPTIONS request to a verb or property to see which methods it accepts.

```sh
GET /.well-known/restact          # the discovery manifest
OPTIONS /act/<obj>:<verb>          # 204 with Allow: GET, HEAD, OPTIONS (function) or POST, OPTIONS (action)
OPTIONS /act/<obj>:<verb>/<prop>   # the Allow set for a property
```

The discovery document advertises the service `version`, `consistency` level, the optional
`features` the host supports, `defaultCapabilities`, and the verbs with their kinds, limits,
declared capabilities, and call graph (each edge with the kind recorded when the caller was written). A verb the server provides itself (a native verb) carries `maxDurationSeconds` but not `maxComputeUnits` or `maxMemoryBytes`, which it is exempt from; the same holds for the `verb` member of its `:verb/meta` and for its `/openapi.json` descriptor. It lists only the verbs the caller may read, invoke or
manage, without those `RESTACT_TRUSTED_AUTHORS` would refuse to them (an owner still sees their own), so two callers can see different lists; a credential that fails is refused `401`, and no
credential is the anonymous caller. Each response carries `Vary` over the identity headers the host
reads, and every response carries `Cache-Control: no-cache` (`private, no-cache` when computed for a signed-in caller).

Each entry of `verbs` is `{ "route", "ownedByCaller", "verb" }` (feature `verb-owned-by-caller`, always advertised).
`ownedByCaller` is `true` when the caller owns the definition at that route and its current owner made the latest write of
its code, of each declaration and of its data-property declarations (a later `PUT :verb/code`, redeployment, rollback or `PUT :verb/props` by another principal makes it `false`,
whether or not it changed anything, and after a reown it is `false` for the new owner until it has rewritten them), `false` otherwise, and always `false` for
the anonymous caller, even on an open host. For a delegated token it is the grant's subject's answer. It is on every
entry, not inside `verb`, so `:verb/meta` (whose `route` and `verb` equal the entry's), `/openapi.json` and `$verbs` do not carry it. It names no principal
and grants nothing: it is advice for a client choosing whether to scope another principal's code, and the host consults it
for no decision. A route that holds a native and a stored upload at the same key lists once, as the native; the
dormant upload is not listed. The `/mcp` facet's `list_verbs` returns
the same entries.

A client acts on `true` only when it resolves the request path over the listed routes and exactly one entry carries it,
the request is not on an object's data, and the path holds no percent-encoded octet. `true` says nothing about the verbs
an entry composes (its `callGraph`), which resolve at call time and can be another principal's.

`service.acceptedSourceLanguages` lists the source languages an upload may name, in `?lang=` or its `Content-Type`. It always
includes `application/wasm`. Each registered runner adds its language, `text/javascript` or
`text/x-python`. Either runner enables `source-languages`. A host with only the Python runner
advertises the token and refuses `text/javascript` with `415`.

`service.openapi` (always `/openapi.json` on the reference host, feature token `openapi-document`) points at a generated OpenAPI 3.1 description of the server's live surface — every
verb route the caller may read or invoke as a path (the same filter as discovery), `x-restact` carried through. `GET /openapi.json` serves it
unconditionally. A verb that declares `inputSchema`/`outputSchema` has each emitted once under
`components.schemas` (named from a hash of the route, so bounded by the schema size, not the
route length) and referenced as `{"$ref": "#/components/schemas/<name>"}` from the request body,
the `200` response and, for a function, a `?input=` query parameter; a verb that declares none is
unchanged. A `$ref` inside a schema in `x-restact-verb` points into that schema, not into the OpenAPI
document, so a tool that resolves references uses the schemas under `components.schemas`. A client
(or the MCP bridge, `cli/src/mcp/`) can use the document to enrich tool/request schemas instead of
guessing from the discovery document alone.

An operator MAY additionally set `RESTACT_OPENAPI_SPEC=<path>` to an OpenAPI 3.1 **base document**: the host then MERGES it with the same generated parts on every request instead of serving
the bare generated document. `info."x-restact"` and each verb's `x-restact-verb` always stay live (a
stale operator claim can never survive a merge); a path/method the base already documents keeps the
operator's own operation object, refreshing only its descriptor; everything else in the base — notably
the bare-object **data plane**, which the generator has no way to document on its own — passes through
untouched. The host performs no automated data-plane generation or inference: the base is the only
source of that documentation. `openapi/examples/library.openapi.yaml` is a worked example (the
book-API demo's data plane).

**Presentation verbs** (feature token `presentation-verbs`, always advertised): a
`kind=function` verb deployed with `?produces=application/vnd.restact.ui+json` returns a declarative
**UI document** — a JSON tree of components from a fixed catalog (the trust boundary) that a
catalog-aware client renders. The type is compared by type and subtype, case-insensitively and ignoring
parameters. Only a function may declare it: a deploy of an action whose `produces`, or any `http_produces`
entry, is the UI type is refused `400` `invalid-input` naming the parameter, and nothing is deployed. Such a
function carries `role: "view"` in its descriptor (unless its name is a reserved accessor or hook name (`on`
plus an uppercase letter), where the `produces` type is the equivalent signal), so a client builds its
navigation from discovery: untemplated views (`library:homeView`) are top-level,
templated ones (`library/book/{id}:detailView`) are per-object. See
the presentation verbs in [the REST:ACT specification](https://github.com/restact/restact).

## Cross-cutting semantics

An embedding application may register [site checks](building-applications.md#site-checks) on addresses. An answer from a covered
verb or object, or from `GET /act` with a `filter` or `readMask` under a prefix a rule reaches, is `private` or stricter in `Cache-Control` (verb properties are not marked), a function result, action answer, HTTP verb answer, raised error or plainly read stored object it refuses is `422` `result-refused`, a listed object it refuses shows no values, an event it refuses is left out of the stream, and
a response carries no `Restact-Read-Set` where the application replaced a function's input. Discovery does not advertise them.

A route that resolves to no verb definition answers `404` with `restact_code` `verb-not-deployed` and
the fixed detail `no verb deployed`, for every method and every caller. Resolution reads only the
deployed definitions (the ones discovery lists), never the object's stored data or who may read it,
so the answer says nothing about which objects exist. Other checks keep their place: a `.` or `..`
segment is `400`, a bad credential is `401`/`403`, and a wrong method on a deployed verb is `405`.
A route with an empty segment, and a bare path that names no verb, are plain `404 not-found`. A route
with an `@` segment is refused `400 invalid-input` at the edge, before resolution (the `@` namespace is
reserved).
The host advertises the feature `verb-not-deployed` in `service.features`.

A verb that ran never produces the code for its caller. When a verb returns `verb-not-deployed`, or
passes it up from a call it made, the caller of that verb gets `404 not-found` with the same
message. A composing verb can therefore read `verb-not-deployed`, and only that, as "nothing is
deployed there". See [Composition](authoring-verbs.md#distinguishing-host-errors-both-scripting-tiers).

### Compute per call

When discovery lists `invocation-compute-units`, send `Prefer: restact-compute-units` to measure a synchronous
verb call. For example, to size the `fuel=` limit for your report function, call it with a typical input
and inspect the response headers. The bare preference is case-insensitive and can share a list with other preferences.

```sh
curl -i -H "Authorization: Bearer $TOKEN" -H 'Prefer: restact-compute-units' \
  'http://localhost:8080/act/reports:weekly?input=team'
```

An answer such as `Restact-Compute-Units: 18432` means the root and all the verbs it composed spent
18,432 units of this server's fuel together. Compare runs on the same server with the same runtime.
Servers can count in different units. Native code consumes no Wasm fuel. Lifecycle hooks run on their
own budgets. To estimate a daily `RESTACT_QUOTA_FUEL`, allow for larger inputs, failed calls and
deployment validation too.

The host advertises this feature when authentication is configured. You must own **every** verb
that ran, including composed verbs, or call directly as [an operator](configuration.md) named in
`RESTACT_ADMIN_REOWN`. The host checks the original caller even across a `runs_as=owner` switch.
A delegated credential for the owner must also be able to replace each definition's code. A read-only
grant or a single `runs_as=owner` frame rules it out. A request's write scope limits invocation writes
and leaves credential authority unchanged. Other callers get the usual answer. An absent field never
means zero.

The field can appear on a successful function or action, including an accessor or an HTTP verb that
redirects the caller. A `304` can carry it too because the host ran the function to check its validator. The host replaces
all cache directives with `Cache-Control: no-store` whenever it sends the count. It omits the count on errors, asynchronous starts, replays,
verified webhook deliveries and calls with site-supplied replacement input. A trap anywhere in the
tree, even one a parent catches, also suppresses the count because the quota may include an estimate.

### Write scope (`invocation-write-scope`)

A caller can bound what one request writes with the request field `Restact-Write-Scope`. It only ever turns an allow
into a deny: a write the caller could not make anyway stays refused, and it is checked together with any bound a delegated
token carries. Discovery advertises the feature token `invocation-write-scope`.

```sh
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Restact-Write-Scope: "ws/1", "ws/2/notes"' \
     --data-binary '...' localhost:8080/act/ws/1:summarize
curl -X POST -H 'Restact-Write-Scope: none' localhost:8080/act/ws/1:summarize   # writes nothing
```

**Syntax.** The value is an RFC 9651 List of 1 to 16 Strings with no parameters, or the single Token `none`. Each string
is an object path as written after `/act/`: no leading `/` (one sent literally is removed before the member is decoded and is not echoed; `%2F` is not), concrete segments (no `:`, `*`, `{` or `}`, no empty, `.`,
`..` or `@` segment), no verb, percent-decoded once. A member holds the object it names and everything beneath it, matched
by segment: `ws/1` holds `ws/1` and `ws/1/a`, not `ws/10`. An empty value, a malformed one, more than 16 members or a
member that is not an address a client could use is `400 invalid-input` with a fixed detail that names no member, and
nothing runs. The limit of 16 is fixed.

**Where it applies.** A verb invocation (a function accepts and echoes it and changes nothing, since it writes nothing) and
an object-data request, including its own `PUT`, `PATCH` and `DELETE`. On a `/mcp` request it is read on the `POST` that carries a
`tools/call` of `call_function` or `call_action`; any other tool answers a `400` tool error, and any other `/mcp` message that carries the field
is HTTP `400`. A `POST /mcp` is authenticated before the field is read, so a credential that fails verification is an HTTP `401` even when the field
is also wrong. On every other route, including a `:verb/<property>` route, the field is `400 invalid-input`.

**The rule.** Every write made with the scoping caller's authority anywhere in the call tree, including the composed calls
and the asynchronous operation the request starts, whose target lies outside the scope is `403 forbidden`. The
writes are `set`, `set-at`, `set-at-if`, `update-at`, `update-at-if`, `remove`, `remove-at`, `remove-at-if`, `delete`, `delete-at`, `remove-bytes`, `remove-bytes-at`, `set-bytes`, `set-bytes-at`, `set-subject` and `set-subject-at`, object
creation, `event.publish` and `event.publish-ephemeral` (their target is the topic) and the request's own data-plane write. The target of a `shared` property
is the object it is declared on. The answer is decided from the path before any stored state at the target is read, so it is
the same whether or not the object exists, and it carries the fixed detail "outside this request's write scope". The
guest sees its ordinary `forbidden` error; there is no new `restact_code`. Reads are not scoped, and a lifecycle hook
the caller registered runs as the caller outside the scope.

**Other principals' authority.** A frame is bound when it runs as the scoping caller: the caller's own verb, a composed
call, or a `runs_as=owner` verb the caller owns. A scoped request that would enter a `runs_as=owner` verb owned by
someone else, as the request's own verb or beneath it, a function included, is `403 forbidden` ("a scoped request does
not enter a verb that runs with another owner's authority"). A typed connector call (`llm.complete`) is refused the same
way unless the connector's stored `$owner` is the caller ("a scoped request calls only a connector its caller owns"), because
it sends the caller's data to a destination the connector's owner chose. An anonymous scoped caller is bound like any other
and owns nothing, so it enters no owner's verb and calls no connector.

**Response.** A response to a scoped request carries `Restact-Write-Scope` with the applied scope, except the `400` that
refused the field. The scope is applied from dispatch on, so a `504` after dispatch echoes it and a refusal before dispatch
(the `Host` check, the in-flight cap) or a `408` does not. A cacheable response that carries it also carries
`Vary: Restact-Write-Scope`. A result replayed for an `Idempotency-Key` carries the scope of the original request, and no
field when the original was unscoped, whatever the replaying request sent. The `restact` option is
[`--write-scope`](cli.md#call).

### Lent authority

Some frames run with authority that the request that reached them did not bring: every frame below a `runs_as=owner` verb (the owner's), every frame below the root of a lifecycle hook (the hook owner's), and every frame of a schedule or subscription firing (the registrant's). A switch to the anonymous principal lends nothing. In such a frame, a verb that does not run as its owner, and is not native, starts only when its own owner wrote its current code with their own full credential. Otherwise nothing of it runs and nothing is charged:

| Who wrote the code | Answer |
|---|---|
| a principal other than the verb's owner (a holder of a `write` share, say), no recorded writer (a seeded verb), a record that does not say who wrote it, or a verb moved to the principal who wrote it | `503` `unavailable`, no `Retry-After` |
| the verb's owner, with a delegated token, as the record says | `403` `delegation-bound` |

The details are fixed sentences that name no route or principal, and the answer is the same for every caller, the owner included. A composed verb may catch the refusal; a request that passes it up gets the host's status. The owner ends a refusal by writing the code again with their own credential: a new `POST /act/modules`, `PUT :verb/code` with the same bytes (`GET :verb/code` returns them), or a rollback. A policy or props write, a delegated write and an operator reown do not. A call made directly, as its caller, is not affected, so a write-share holder's replacement still runs for the callers who choose it.

The error detail explains the condition and how long it lasts. To identify the affected verb,
check each verb the request reaches. If you own a verb and discovery shows `ownedByCaller` as
`false`, someone else may have written part of its current definition. Discovery has no owner filter,
so you also see `false` for other principals' verbs. `GET <route>/history` shows `deployedBy` and
`deployedVia` for each save. Both checks can miss a verb transferred to its writer or an agent
saving unchanged bytes again.

**Before saving, check who owns the verb at each exact route.** Saving records the owner the route
reaches now. If another principal deployed a verb at a more specific route, that verb shadows the one
you intended to call. Saving would lend it your authority. If you find a shadow, correct the route first.
If you're still unsure who last saved the code after those checks, save each verb you own in the
call chain again with your own credential.

A lent frame also starts such a verb only when it reaches an owner the lender chose. The verb's owner must be the principal whose authority is lent, or the owner that the calling verb recorded for the exact call when its own owner last wrote its code or declarations. Saving a verb records, for each exact route in its `calls`, the owner of the definition that route reaches at that moment; a `*:<verb>` pattern, a route that reaches nothing yet, and any call a native verb makes record none. A schedule or subscription records the owner of its target the same way when it is created. So a pattern that lands on another principal's verb, or an object's owner who defines a more specific verb at a route the caller declared, is refused with `503` `unavailable`, no `Retry-After` and a fixed detail that names no route or principal. A verb that runs as its owner is not refused, since it runs with its own owner's authority and carries nothing of the lender's. The calling verb's owner ends the refusal at an exact route by choosing the verb it reaches, which is writing the calling verb again (a new `POST /act/modules`, `PUT :verb/code` or a rollback) after checking who owns that verb, or by changing the route so that it stops reaching it; a write records whatever owner the route reaches then; a policy, props or reown write keeps what was recorded. A verb saved by an older host records nothing, so it refuses other principals' verbs until it is written again. A registration is deleted and created again. The calling verb's owner first finds who owns the verb the route reaches. If it is a verb another principal deployed at a more specific route (a shadow), naming it in the declared `calls` would lend it the owner's authority, so the fix is the route, not the calls. Only when the owner chose that other principal's verb is the fix to save the calling verb again with the callee named exactly in its `calls`, since a `*:<verb>` pattern records no owner. The refusal is checked after `execute`, so a caller who may not run the verb learns nothing from it.

### Errors — RFC 9457 Problem Details

Errors use `application/problem+json` with REST:ACT extension members (`restact_code`,
`restact_verb`). Status codes reuse standard HTTP:

| Code | Meaning |
|---|---|
| `200` / `202` | success / accepted (async) |
| `400` | bad input (e.g. missing `:verb`, invalid policy, a request body that breaks off or has invalid chunked framing); `invalid-component` when an upload is not a valid WebAssembly component or lacks the verb world's `invoke` export, or it compiles more functions, types and trampolines than `RESTACT_MAX_COMPONENT_FUNCTIONS` allows (`detail` names which limit fired and both numbers; refused before compiling), declares a component-typed import or an instance-export alias of a component, or would need more than 128 MiB to keep loaded once compiled, or uses GC types (nothing is stored) |
| `401` / `403` | unauthenticated / forbidden (incl. `disallowed-import`, which also covers an import the host does not provide, and `not-declared` for a call edge the verb did not declare) |
| `403` (`forbidden`) | also: a `Host` outside `RESTACT_ALLOWED_HOSTS`, or a cross-origin browser request that is not allowed |
| `404` | no such property/resolution/object (`not-found`); a route that resolves to no verb is `verb-not-deployed` |
| `405` | method/taxonomy mismatch (GET on action, POST on function) |
| `408` | the request-body transfer deadline, for a request whose content was still arriving (`restact_code: timeout`) |
| `409` | `request-in-flight`, with `Retry-After: 1`: a repeat of an `Idempotency-Key` request, or a signed webhook delivery, whose first execution is still running. Otherwise a conflict: an `Idempotency-Key` request whose outcome is unknown: under `RESTACT_ISOLATION=process` a worker lost without a reply (detail "lost before it answered"), or a store fault at the commit of an atomic invocation, when the host can't tell what was written, or on PostgreSQL a key still claimed with no outcome for longer than any request could hold it, a write to a `final` property (`property-final`, also when the property was set while the verb ran), a deploy that violates the object-binding mode, an object `DELETE` under strict binding that would remove a verb that runs as its owner or has the invoker grant, or one with a closed data property while objects are stored below (or any verb, with `_cascade=refuse`), or a verb's delete under strict binding that would cascade to a verb (all `object-binding`), a create above another principal's object or verb definition (`ancestor-claim`, when the host advertises `ancestor-creation-guard`), a `DELETE` of an anchor that still governs a stored object (`governing-anchor`, when the host advertises `object-policy-inheritance`: the delete also needs the authority to write the anchor's `$policy`, and is refused while an object below it stores no `$policy`, or one whose `read` list holds `inherited`, and has no nearer anchor, or when the check passes 10,000 objects; delete those objects, give each a `$policy` without `inherited`, or remove the `inherit` marker first), a `DELETE` of an object with a `$policy` that would give a stored object below it new readers, or would list it to new callers (`governing-anchor`, when the host advertises `object-read-inheritance`; the same exits), a verb's write to a path it already deleted in the same invocation, a verb's held `update-at` whose object was deleted before the commit (`conflict`), a write below a governing anchor that changed while the write was in progress (`conflict`, when the host advertises `object-policy-inheritance`: a write that creates an object with no `$policy` of its own, removes an object's `$policy`, starts to use `inherited` in its `read` list or un-marks a nested anchor stores nothing if the anchor above it was deleted, un-marked or replaced by a nearer one during the write; with governed creation on and no anchor left, a creation or a `$policy` removal gets that rule's `403` instead; before sending the write again, confirm that the anchor is still there and marked (`?meta=policy&raw=1`, answered to whoever may set its `$policy`; a plain `GET` does not show the mark), because with no marked anchor above and governed creation off the object is then stored with no inherited policy), a creation that lost to a parent's change during the write (`conflict`, with policy inheritance and authentication on, for example when a parent was deleted, or one deeper than 4 segments was created with a marked policy: nothing is stored by the refused write; retry), a `PUT …/props` or `DELETE …/code` that would take away a [closed data property](#keeping-a-closed-data-property) while objects it may cover are stored (`conflict`), or a concurrent management write |
| `412` | precondition (`If-Match` / `If-None-Match`) failed |
| `413` | request content over a size cap (`payload-too-large`, for a module and for any request body, including one the HTTP layer rejects), or an object over its per-object cap or a property value over its declared `maxBytes` (`object-too-large`) |
| `414` | the request target (path and query) is over 64 KiB; the response has no body. A proxy in front can also answer it, at a lower limit |
| `415` | unsupported source language, or an upload that names none |
| `422` | source upload failed the compile-only syntax check (`invalid-source`), or a script raised an error at invoke that it did not catch (`script-error`; see [a failed verb's runtime message](reference/errors.md#a-failed-verbs-runtime-message)), or a verb returned a host-reserved code it may not raise (anything but `invalid-input`, `forbidden`, `not-found` and `conflict`), answered `invalid-input` with the attempted code in the detail, or an embedding application's [site check](building-applications.md#site-checks) refused the result or a stored object (`result-refused`) |
| `429` | quota / rate / fuel budget exhausted (repeat a `429` only when it carries `Retry-After`; a used-up fuel budget, `cpu-budget`, carries none), a deploy or code write that would create a verb past the owner's verb cap or a schedule or subscription past the per-tenant registration cap (`quota`, no `Retry-After`; delete one), or the caller already has its maximum number of verbs executing or object reads (data-plane `GET`/`HEAD`, the facet's `get_object`) running, or of in-flight `Idempotency-Key` requests, or its share of the keyed calls and `respond-async` starts a node is starting (`Retry-After: 1`, after a wait of a second; nothing was claimed), or of schedule and subscription creates and deletes (`Retry-After: 1`), or of open event streams (`Retry-After: 1`), or, under authentication, an unauthenticated caller's share of the request slots, of the body budget or of the open event streams is full (`Retry-After: 1`; nothing was done) |
| `431` | the request line plus headers are over 128 KiB, or there are more than 100 header fields; the response has no body and the connection closes. A proxy in front can also answer it, at a lower limit |
| `500` | the guest trapped (`trap`; `detail` is a fixed sentence, see [a failed verb's runtime message](reference/errors.md#a-failed-verbs-runtime-message)), a binary value's `$blob` reference is dangling or corrupt (`internal`), the script runner failed, including while validating an upload with an error that does not describe the source (`internal`; only a syntax error, or the parse exhausting its limits, is `422 invalid-source`), a host fault that is not the store, such as a failed task (`internal`), a stored verb no longer links against this host (`verb-unlinkable`), a stored component's first use could not be compiled within this host's compile limits (`internal`; a repeat answers the same for ten minutes), or an HTTP verb's response broke a rule (`invalid-verb-response`: a refused status, header field, `Location` or content type, or a `handle` return of the wrong shape; the detail names the rule, never the verb's value) |
| `501` | unsupported feature (host can't satisfy a verb's requirement, or a needed setting such as the HS256 secret that issues a token is absent) |
| `502` | an upstream call failed: mediated egress or the `llm` connector (`egress-upstream-error`, `llm-upstream-error`) |
| `503` | the backing store or the secrets backend is unreachable or refuses a write (`unavailable`; a management request then sends `Retry-After: 1` when a repeat is safe and can succeed, see [Verb properties](#verb-properties)), a `readers:` matcher in a verb's policy could not be checked and no other matcher admits the caller (`Retry-After: 1`), a server-wide capacity is full (the in-flight `Idempotency-Key` table, the node's claim capacity for keyed calls and `respond-async` starts (`Retry-After: 1`, after a wait of a second; nothing was claimed) and the request-body budget, `RESTACT_MAX_INFLIGHT_BODY_BYTES`, and the blocking-read limit, `RESTACT_MAX_BLOCKING_READS`, which a read of a failed operation can also meet, among them, and the response budget, `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`, which refuses a `GET` or `OPTIONS` whose body over 64 KiB does not fit: nothing was done, retry after `Retry-After`; any other method waits for room instead, because its effect has already happened), including a failing `/readyz`, a store that could not be asked whether an `Idempotency-Key` or a webhook delivery is already taken (`Retry-After: 1`; nothing was run), a source upload's syntax check timed out (`unavailable` + `Retry-After`, nothing stored; `RESTACT_SOURCE_VALIDATE_WALL_MS`), or a stored component's first use needs more CPU time than the host allows or finds no compile slot free in time (`unavailable` + `Retry-After`), or a `runs_as=owner` verb the call reaches belongs to a subject the operator [refuses](operate/storage.md#refuse-a-subject) (`unavailable`, no `Retry-After`) |
| `504` | wall-clock timeout (time a verb spends sleeping or waiting on a WASI clock counts; a result or an error that a verb returns after the deadline is a `504` too, except that a script stopped by its memory or compute limit keeps that limit's answer; a host call the verb starts after the deadline takes no effect, and one that finished before it stays, except that under `atomic-invocation` consistency, or in an HTTP verb (`http=true`), a write to another object is buffered and dropped too, and so is an event that the verb published. A native verb's `504` is sent when its handler returns, since native code cannot be stopped, or at the request timeout) or the request timeout (`restact_code: timeout`), including a `POST`, `PUT`, `PATCH` or `DELETE` that waited past the deadline for room in the response budget (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`), or a stored component's first use still compiling at the deadline |
| `507` | memory limit exceeded (including the wasm stack), or the values an object [inherits](guides/object-data.md#inherited-values) are over the bound for one read |
| `508` | composition cycle / depth / fan-out exceeded |

A `503` `unavailable` or `403` `delegation-bound` can also mean that a verb below a lent frame was not written by its owner with their own credential, or, for the `503`, that it belongs to an owner the lender did not choose; the detail says how long it lasts, and [Lent authority](#lent-authority) says how to find the verb and what to do.

With `RESTACT_TRUSTED_AUTHORS` set, a `403` `forbidden` can also mean that a verb in the request would run with the authority of someone who did not save its code, and that its author is not one the operator trusts. The detail is fixed and names no verb. Nothing of that verb ran, and a repeat gets the same answer until its code is saved by a trusted author or the operator changes the list. An asynchronous start still answers `202`, and the operation ends with this error. See [Trusted authors](concepts/identity-and-authority.md#trusted-authors).

A `403 forbidden` detail names the refused action and path (`may not write 'links/x'`), never a principal: a verb that
composes or writes sees the same text, so a refusal cannot be used to read the caller's, an owner's or a delegation
actor's identity.

A request whose `Host` is not `localhost`, `127.0.0.1`, `[::1]` or listed in `RESTACT_ALLOWED_HOSTS` gets
`403 forbidden` (`/healthz` and `/readyz` are exempt); a duplicate, non-text or malformed `Host` gets
`400 invalid-input`. A CORS preflight is no exception. A request that is not `GET`/`HEAD`/`OPTIONS`, or any request to `/mcp`, is refused with
`403 forbidden` when a browser marks it cross-origin (`Sec-Fetch-Site`, else `Origin` against the request's
authority) and its origin is not listed in `RESTACT_CORS_ALLOW_ORIGIN`. Clients that send neither header
(curl, SDKs, the bridge) are unaffected. The detail names the variable to set and never echoes the value.

With `RESTACT_CORS_ALLOW_ORIGIN` set, the host answers a preflight (an `OPTIONS` with `Origin` and
`Access-Control-Request-Method`) with a permitted `Host` `200` on every path without authentication; any other
`OPTIONS` answers as it does without the variable. Every response to an admitted origin, a refusal included, exposes the same
header fields, among them `ETag`, `Location`, `Retry-After`, `Link`, `Allow` and `WWW-Authenticate`; the two lists are
in the `RESTACT_CORS_ALLOW_ORIGIN` row of [Configuration](configuration.md).

A URL path containing `%00` (a decoded U+0000) is `400 invalid-input` on every route and method, reads and
deletes included, before authentication; the query string is not checked, because verb input travels there.
The upload parameters of `POST /act/modules` (`verb`, `description`, `calls`, the schemas) may not contain `%00` either.

A URL path that is not valid UTF-8 once decoded (`/act/a%FF`) is `400 invalid-input` with a problem body. That holds for an object path and for the id of an operation, schedule, subscription or grant. A deploy whose `verb` is not valid UTF-8 is refused the same way and deploys nothing.

A JSON request body the host parses must not repeat a member name in any object, at any depth. Such a
body is refused `400 invalid-input`, naming the member, after authentication and before any authorization
or lookup, so every authenticated caller gets the same answer. An anonymous mutation on a host with auth
configured is `401` first, without the body being parsed; with no auth configured the check runs first.
This covers data-plane `PUT` bodies sent as JSON (a non-JSON body is stored as a blob, and an
accessor-mediated data-plane `PUT` is checked the same way), verb policy, props and rollback bodies,
sub-token mint, grants (create and patch; redeem is unauthenticated and answers `400` to everyone),
schedules, subscriptions, `/admin/reown` and the JSON-RPC body of `POST /mcp` (a `400` with a JSON-RPC
parse error). A disabled schedule or subscription surface still answers `501`. A string or member name holding U+0000 in those same bodies is refused `400 invalid-input` the same way,
before any lookup (the detail never echoes the value); a `$policy` matcher
holding it is refused too. The member name `$serde_json::private::RawValue` (serde_json's raw-value marker) is refused
the same way at any depth in each of those bodies, including `POST /mcp`, and wherever the host parses JSON it stores: a property name, a verb schema (an upload parameter), a declared default; the verb tier refuses it too. Verb input is not parsed by
the host and is not covered, which includes the `POST` and `PATCH` bodies an accessor verb receives.

### Request line and header limits

The request target (path and query together) may be at most 64 KiB; a longer one is answered `414` with no
body. The request line plus all headers may be at most 128 KiB, with at most 100 header fields; a larger or
longer head is answered `431` with no body and the connection closes. Neither limit is configurable.
Query strings are what reach the target limit: `?input=` on a function call and the metadata of a deploy
(see [Deploy a verb](#deploy-a-verb)). A proxy in front can answer either status with a lower limit of its
own, so a bare `414` or `431` does not say which hop refused.

A node holding `RESTACT_MAX_CONNECTIONS` open connections resets new ones before any byte is exchanged, so a
client sees a connection error, not a status; retrying later, or on another node, is safe. A host with `RESTACT_MAX_CONNECTIONS_PER_SOURCE` set also resets a new connection, the same way, when its source already holds that many. Connections that
do not send a complete request head within `RESTACT_HEADER_READ_TIMEOUT_MS` are closed without a response,
which also closes an idle keep-alive connection. A response sent before the request body was read to the end, a `405` or `408` for example, carries `Connection: close` on HTTP/1.x, so the client knows the connection ends and does not reuse it. See [Configuration](configuration.md).

### Conditional requests

`ETag` + `If-None-Match` / `If-Match` (RFC 7232) for caching and optimistic concurrency:

```sh
curl -i -X GET -H 'If-None-Match: *' localhost:8080/act/docs:summarize/code   # -> 304
```

The object tag covers the object's own stored `$owner` and `$policy` as well as its members (a governing anchor's policy is not included), so an `If-Match` also fails when the policy or owner changed since the read. The tag is opaque and keyed to the store and the path: do not derive it from content. A failed `If-Match` precondition returns `412`. On the object data plane (`GET` and `PUT /act/<obj>`) both
headers go through one parser: repeated header lines combine as one comma list, `*` cannot be mixed with
entity-tags, and a value that is not a quoted entity-tag or contains bytes outside visible ASCII is
`400 invalid-input`. An undeclared [query parameter](#query-parameters-on-an-object-path) is refused at the
point where a malformed header is, and before it. `If-Match` compares strongly (a `W/` validator never matches) and `If-None-Match`
compares weakly.

Preconditions apply only where the response without them would be a success or a `412` (RFC 9110 section
13.2.1). On a `GET`, a well-formed `If-Match` that does not match the current `ETag` of a readable object
is `412`, and a matching `If-None-Match` (including `*` on an existing object) is `304`. An object that is
absent or not readable by the caller is the plain `404` whatever the headers say, and a malformed header
is `400` only for a caller who may read the object. `If-Match` is evaluated first.

On a `PUT` the same rule applies to JSON values and binary values, evaluated inside the
write lock after the write-authority check (RFC 9110 section 13.2.1). A caller who may read an object but
not write it gets `403`, never a `412` that shows whether its state matched, and never a `400` for a malformed
header. A caller who may not read an existing object
is answered as the same request is at an absent path, where a write that would create is still refused the same way: the precondition's outcome (`412` for an `If-Match`
that nothing can satisfy, `400` for a malformed header) is part of that
answer, and so is each later creation refusal, in this order: `413` `object-too-large` where the write alone is over a
per-object cap (the stored object's size does not count), `429` `quota` where the caller already holds
`RESTACT_QUOTA_OBJECTS` objects, `409` `ancestor-claim`, and, for a binary value, `429` `quota` over the storage
quota; `404` comes only after them. `If-None-Match: *` makes the write create-only: it creates
the object when none exists and returns `412` when one does, and the check and the write are one atomic
step, so of several concurrent first-creates exactly one wins. An `If-None-Match` list of validators returns
`412` when one matches the object's current `ETag` and proceeds otherwise; `If-Match` returns `412` when none
matches. For a binary value the `ETag` is the opaque tag that `GET` serves (not the content hash). With both headers, `If-Match`
is evaluated first.
A caller who may write an object but not read it is sent no `ETag`, so `If-Match` (a list or `*`) is
always `412` for them and an `If-None-Match` list never matches; `If-None-Match: *` still refuses an
existing object.

`DELETE /act/<obj>` follows the same rule, evaluated in the delete's critical section after the existence
and delete-authority checks: `If-Match` with a stale validator is `412` and the object stays, a binary
value compares against the tag `GET` serves, repeated `If-Match` lines combine, and
`If-None-Match: *` on an existing object is `412`. An absent object is `404` (strict object binding can still remove
verbs left at its path, but not under `If-Match`), and a caller who may not
delete gets `403` whatever the headers say. In a coupled object-binding mode the caller's authority over
the bound verbs is checked before the precondition, so a caller who may delete the object but not a
verb bound to it gets `403`. The `409` `object-binding` refusal for verbs that run as their owner or have the invoker grant, for verbs with a closed data property, or for any verb under `_cascade=refuse`, comes after the precondition, so a stale `If-Match` is `412`.

Where a verb makes the write, the host has no stored tag to compare. A `PUT`, `PATCH`, `POST` or `DELETE`
that an accessor verb serves (`:update`, `:set`, `:create`, `:delete`), and a verb-route action
(`POST /act/<obj>:<action>`, including `Prefer: respond-async`), is refused with `400 invalid-input` when it
carries any `If-Match` or `If-None-Match`, well-formed or not. The verb does not run and no idempotency record
is written. The authentication, delegation and anonymous-mutation checks answer first, so a caller they
refuse gets their `401` or `403`. To guard such a write, put a version field in the body, or use `set-at-if`
or `update-at-if` from a verb. A read that a verb serves, `GET` on an accessor-served object (`:get`, `:list`) or
`GET /act/<obj>:<function>`, carries a weak `ETag` over its output (`W/"…"`) and evaluates both headers against
it, after the verb's own policy has allowed the call. An `If-None-Match` that names the tag, with or without
`W/`, alone or in a list, or `*`, answers `304`. `If-Match` compares strongly, so any list of tags is `412`,
the current tag included, and only `*` passes. A malformed value is `400`. A native function may pick its
representation from `Accept`. When the run read that field, sent or not, the `200` and the `304` carry
`Vary: Authorization, Accept` and the `ETag` covers the content type as well as the bytes, so the tag of
one representation does not match another. `GET /act/<obj>?meta=<facet>` evaluates them
after its read or manage check: it has no `ETag`, so a list in `If-Match` is `412` and `*` passes, and `*` in
`If-None-Match` is `304`. An event-stream subscribe (`Accept: text/event-stream`) with either header is `400`
once the caller may read the topic. With `RESTACT_ACCESSOR_DISPATCH=off` the bare path is the plain data
plane described above.

Every `405` carries an `Allow` header listing the same methods `OPTIONS` reports for that path, whether
the mismatch is a wrong method on a verb, on a verb property, or on a plain object. A method sent to a verb
that is not deployed is `404`, the same answer `OPTIONS` gives.

A function's path and a plain object's path serve `HEAD` as their `GET` without the body, so their `Allow` lists `HEAD`
wherever it lists `GET`. A function's is `GET, HEAD, OPTIONS`; an action's is `POST, OPTIONS`.

On the four registration paths (`/act/schedules`, `/act/subscriptions` and their `/{id}` items) `HEAD` behaves as `GET`, `OPTIONS` answers `204` without authentication, and any other method is `405` with `Allow: GET, HEAD, POST, OPTIONS` (collections) or `Allow: GET, HEAD, DELETE, OPTIONS` (items).

These fixed routes also answer `OPTIONS` `204` and a `405` problem whose `Allow` is that list: `/act` (`GET, HEAD, OPTIONS`), `/act/modules` (`POST, OPTIONS`), `/operations` (`GET, HEAD, OPTIONS`), `/operations/{id}` (`GET, HEAD, DELETE, OPTIONS`), `/act/tokens/sub` (`POST, OPTIONS`; present only while `RESTACT_SUB_TOKENS` is on, else `404` for every method), and the grants routes (present only while delegation is live; collection `POST, GET, HEAD, OPTIONS`, item `GET, HEAD, PATCH, DELETE, OPTIONS`, `/act/tokens/exchange` and `/act/tokens/grants/redeem` `POST, OPTIONS`, all `no-store`). `/.well-known/restact`, `/openapi.json`, `/healthz` and `/readyz` (`GET, HEAD, OPTIONS`) and `/admin/reset`, `/admin/reown` and `/admin/checkpoint` (`POST, OPTIONS`) do the same; an admin route that is not enabled answers a `404` `not-found` problem with no `Allow` to every method, `OPTIONS` included.

On the verb plane, `If-Match` beyond `PUT …/code` and create-only `If-None-Match: *` on `POST /act/modules`
need the `verb-conditional-requests` feature, and `If-Match` on `POST /act/modules` needs
`verb-conditional-deployment` (see [Verb properties](#verb-properties) and [Deploy a verb](#deploy-a-verb)).

### Idempotency

To avoid running an action twice if a connection drops, authenticate and send one
`Idempotency-Key` header with the first request and each retry. Use the same key each time, at most 255 bytes
of printable ASCII. A longer value, any other character or a repeated header causes `400` `invalid-input`
naming the header. The host checks this even for anonymous callers and requests with `Prefer: respond-async`.
If validation fails, it claims no key and starts no work.

When the same authenticated caller reuses the key on the same route, the host replays the stored
result with its Content-Type, **even if the request body changed**. Both modes share the key.
A `respond-async` request can replay a synchronous result, and a synchronous request can replay a stored `202`.

If the host refuses a retry because of the key, check the error code before trying again.

- `409` `request-in-flight` with `Retry-After: 1` means the first request may still be running. Only the host can
  return this code. You can safely retry with the same key after waiting at least as long as `Retry-After` specifies.
- `409` `conflict` means you need to find out what happened to the earlier request before retrying.

On PostgreSQL a key whose first request recorded no outcome (the node stopped, a database write that settles or releases the key failed,
or the reply to the claim was lost) answers `request-in-flight` only while a live request could still hold it. After
that, about three minutes at the default settings, it answers `409` `conflict` with no `Retry-After`, saying that the
first request recorded no outcome and may still be running, and the action is not run again under that key until
the key is removed, once it is older than both `RESTACT_PG_RETENTION_SECS` and that limit. The key is then new again. If the store cannot be asked about a key (PostgreSQL), the answer is `503` `unavailable` with `Retry-After: 1` and nothing runs. The key is scoped to the caller and the route, so the same key on another route
runs normally. With `Prefer: respond-async` the first request's `202` (its `Location` and body) is the stored
result: a repeat replays it and starts no second operation, even if that operation failed, so use a new key to retry
a failed operation. The exception is an operation the host accepted and could not start before it [stopped](operate/docker.md#stop-a-host): it ends as failed with `unavailable` and releases the key, so a repeat runs the action. Anonymous callers share one identity, so their valid key is ignored and the action just runs.
A synchronous run that ended in an error normally releases the key, so a repeat runs the action again. The exception is a
write refused by a declared property's `acl` or `final`, which
[ends the call](authoring-verbs.md#a-refused-write-of-a-declared-property-ends-the-call): that `403` or `409` is the stored
result and a repeat replays it, unless an embedder's [site check](building-applications.md#what-is-checked-and-what-you-can-skip)
refused it, which releases the key. A verb deployed with `http=true` stores only an answer below `400`, and one that a site check refuses releases the key.
A request whose client timed out or disconnected keeps its key claimed until its verb ends: a retry
meanwhile answers `409` `request-in-flight`, then replays the result. Under `RESTACT_ISOLATION=process`, a worker lost without a reply (killed, or no readable output) may have committed, so its key keeps answering `409` `conflict` with the detail "lost before it answered" until the entry ages out and the action is not run again: read back the state the call would have changed, and send a new key only if the write is missing. A store fault at the commit of an atomic invocation does the same, in process or isolated, because the host can't tell what was written. A host without PostgreSQL bounds the keys it holds: a
new key answers `503` `unavailable` while the whole server's table of in-flight keys is full, and `429`
`quota` with `Retry-After: 1` while the caller already holds its share of them (a quarter of the table).
Once the table is full, a new key evicts the oldest stored result of the caller holding the most of
them. Each caller keeps about an even share of the stored results among the callers holding them, so a
caller with many identities counts as many callers. Stored results are best-effort: once one is evicted, a
retry with its key runs the action again.

Claiming a key is a store call, so a node bounds how many it makes at once: the claim capacity, which is the
PostgreSQL query pool size (`RESTACT_PG_POOL_SIZE`) and 16 on the other stores. A caller may have a quarter of it
starting at a time. A keyed call or a `respond-async` start past that share waits for the
caller's own earlier ones, and answers `429` `quota` with `Retry-After: 1` if its share is still full after a
second. A keyed call or `respond-async` start that holds its share but finds the whole node's capacity full for that second answers `503`
`unavailable` with `Retry-After: 1`. Either way nothing was claimed, started or run, so retry with the same key.
This covers keyed actions and HTTP-verb actions, every `respond-async` start (keyed or not) and verified webhook deliveries; a replay
takes a share too, because the claim is what decides it.

A replay of a scoped call carries the [write scope](#write-scope-invocation-write-scope) its original ran under (or none), not the replaying request's. In a PostgreSQL cluster of mixed versions, a node that predates the feature answers `500` to a replay of a scoped record; nothing re-runs, so it is safe to retry on an upgraded node.

The claim key is the caller, the route and the `Idempotency-Key` value, not the method. So when two methods reach
the same route, one key replays the first response to the other: a `PUT /act/o` and a `PATCH /act/o` that both
dispatch to an `update` accessor, or `POST /act/o:update` and `PUT /act/o`. This follows from the host ignoring the
body: it never compares a repeat's content with the first request's. An HTTP verb's stored response is its whole
response (status, header fields, content type and body); only a status below `400` is stored.

### Async operations

[HTTP verbs](#http-verbs) always run synchronously and ignore `Prefer: respond-async`.
For a regular action, a `POST` with that preference returns `202 Accepted` with
`Location: /operations/{id}` and the operation resource in its first state as the body,
`{"name":"operations/{id}","done":false}`. Poll the operation resource; `DELETE` cancels it:

```sh
GET    /operations           # the caller's own operations, oldest first
GET    /operations/{id}      # AIP-151 fields: name, done, result or error
DELETE /operations/{id}      # cancel
```

The `error` of a failed operation is the problem a synchronous call would have answered. Its
[`restact_failure`](reference/errors.md#a-failed-verbs-runtime-message) member is not part of what was stored as
`error`: each poll, listing and cancel decides again with the credential that reads, so a read-only token of the
same owner, or an owner who has since lost the right to write the verb, does not get it. A read that carries the
member is `Cache-Control: no-store`. Deciding takes a place under the blocking-read limit, so a read that could
carry it gets `503` `unavailable` with `Retry-After: 1` when the limit stays full for 1 s; for `GET /operations`
that is the whole listing. A cancel meets this only for an operation that had already failed, and changes nothing.

Both routes are owner-scoped: another tenant's operations are invisible (404 on the item route,
absent from the listing). The listing is unpaginated by design, so a response is the complete list (feature token `operations-listing`). Creating an operation evicts a settled operation past a bound of 1024, never an in-flight one (once evicted, its poll answers `404`): in memory the bound covers the whole host, which keeps at most 1024 operations, and the evicted one is the oldest settled operation of the caller holding the most, so each caller keeps about an even share among the callers holding them; on PostgreSQL it covers each caller's settled operations, so a caller keeps at most 1024 in flight and 2048 in all. On PostgreSQL a store failure is `503` `unavailable`. A start that finds its caller's share of the node's start capacity full for a second is refused `429` `quota` with `Retry-After: 1`, and one that finds the whole node full for that second `503` `unavailable` with `Retry-After: 1`; no operation was created and a key on the request is free to send again. The listing can also answer `503` `unavailable` while the retention prune holds an at-cap caller's old settled rows, until that prune commits (or, if it fails, until the caller's next accepted create or the next prune tick); retry. A U+0000 in a recorded error's code or detail is shown as U+FFFD.
An operation keeps the [write scope](#write-scope-invocation-write-scope) of the request that started it for its whole run, and the `202` echoes it.
A cancelled operation is `done`, and its `error` is a problem document with `restact_code` `cancelled` and
`status` `200` ([Errors](reference/errors.md)).

On a host with authentication configured an anonymous caller has no operations: its
`Prefer: respond-async` is ignored (the action runs synchronously), `GET /operations` is empty,
`GET /operations/{id}` is `404` and `DELETE /operations/{id}` is `401`.

## Other endpoints

| Route | Purpose |
|---|---|
| `GET /healthz` | Liveness probe (`ok`). |
| `GET /readyz` | Readiness probe: `200` when the backing store answers, `503` when it does not. |
| `/secrets`, `/secrets/<name>` | Credentials for outbound calls and webhooks, see [Secrets](#secrets). |
| `POST /admin/reset` | Operator clean-reset (opt-in) — see below. |
| `POST /admin/checkpoint` | Durable checkpoint (opt-in) — see below. |
| `POST /admin/reown` | Operator ownership recovery (opt-in) — see below. |

### Schedules, subscriptions and tokens

These routes are brief here; the guides carry the worked examples.

| Route | Purpose |
|---|---|
| `POST`/`GET /act/schedules`, `GET`/`DELETE /act/schedules/{id}` | Register a timer that invokes an action every `intervalSeconds`; owner-scoped (with authentication configured an anonymous caller owns none: empty list, `404` on an item). See [Schedules and subscriptions](guides/schedules.md). |
| `POST`/`GET /act/subscriptions`, `GET`/`DELETE /act/subscriptions/{id}` | Register an action to run on events published to a topic object; an event inside the [minimum gap](#subscription-minimum-gap) is dropped. Owner-scoped like schedules (with authentication configured an anonymous caller owns none). See [Schedules and subscriptions](guides/schedules.md). |
| `POST /act/tokens/sub` | Mint a short-lived read-only token limited to a path prefix (feature `path-scoped-tokens`; needs `RESTACT_JWT_SECRET`; `RESTACT_SUB_TOKENS=off` removes the route). See [Hand out a path-scoped sub-token](guides/authentication.md#hand-out-a-path-scoped-sub-token). |
| `POST`/`GET /act/tokens/grants`, `GET`/`PATCH`/`DELETE /act/tokens/grants/{id}`, `POST /act/tokens/grants/redeem`, `POST /act/tokens/exchange` | Delegated-token grants and the token exchange (feature `delegated-tokens`; see `RESTACT_DELEGATION`). Creating or renewing a grant from a credential whose roles, groups, scopes or claims contain U+0000 is `400`. |
| `/mcp` | The remote MCP facet, mounted only when `RESTACT_MCP=1` (feature `mcp-facet`). Every `POST` is authenticated before its message is read: a credential that fails verification is an HTTP `401` with `WWW-Authenticate: Bearer`, and a request without one is anonymous. A request that sends `Mcp-Session-Id` or `MCP-Protocol-Version` more than once is an HTTP `400`. A body that cannot be read holds no JSON-RPC message to answer, so its refusal is an HTTP problem document: `400` `invalid-input` when it breaks off or has invalid chunked framing, `413` `payload-too-large` when it is over the size limit. What a policy or a tool refuses is a tool error, whose one text item serializes the same problem object as `structuredContent`. For a failed verb that object carries [`restact_failure`](reference/errors.md#a-failed-verbs-runtime-message) under the same test as over HTTP, and `get_operation` reads a failed operation as the poll does. Once the credential is accepted, the endpoint's answer to a `POST` is `Cache-Control: no-store`. A `408`, `429` or `503` made before the endpoint has the whole body and the request-deadline `504` come without that header and with nothing of a verb's failure. It admits a delegated token while delegation is on (feature `mcp-delegated-tokens`): each tool has the outcome of the equivalent HTTP request made with that token, and `call_action` of an action under a read-only grant is refused `403` `delegation-bound` once its route resolves (`call_function` of an action is the `405` below). A path-scoped sub-token is refused. Its tools are `call_function`, `call_action`, `get_operation`, `list_verbs`, `list_objects` and `get_object`. The two call tools check a route's path as HTTP does: a `.`, `..` or `@` segment before the verb, or an object path over 1024 bytes, is `400` `invalid-input`, and a second verb `501` `unsupported-feature`. A call with an argument that the tool's input schema does not list is a `400` `invalid-input` tool error that names one such argument, and nothing runs; what goes inside `input` is the verb's to judge. A tool that takes no arguments ignores one named `random_string`, a filler parameter that a client may show a model on such a tool. A call of the wrong kind is a `405` `method-not-allowed` tool error that names the other tool. |

### What the actor's refusal names

A principal that is the actor of a live grant it has exchanged is refused `403` `delegation-bound` on
`POST` and `PATCH` of the grants API and on `POST /act/tokens/sub`, even with its own bearer token.
`GET` and `DELETE` still work. The grants API lists only the grants a caller made, so the refusal
names the grants that bind the caller in `restact_bound_by`:

```json
{"type":"about:blank","title":"Forbidden","status":403,"restact_code":"delegation-bound","restact_verb":"","detail":"a principal that is the actor of a live grant it has exchanged may not create or renew grants","restact_bound_by":[{"id":"…","expires_at":1797552000}]}
```

Each entry holds a grant's `id` and its `expires_at` in unix seconds, and nothing else from the grant.
The array has at most 16 entries, the latest `expires_at` first and then by `id`. An array of 16 may be
incomplete, but its first entry still shows when the last of the binding grants expires. To stop being
bound, ask each grant's subject to revoke it, or wait until it expires. The subject can revoke a grant
sooner or renew it, so the time is not a promise. No other `delegation-bound` refusal has this member,
and the response is `Cache-Control: no-store`.

### Registration bodies and the schedule firing input

A registration body is strict. `POST /act/schedules` takes `target` and `intervalSeconds`;
`POST /act/subscriptions` takes `target`, `topic` and `event`. An unknown member (host-owned ones such as
`id`, `createdAt`, `lastFiredAt` and `lastOutcome` included) or one of the wrong type is `400 invalid-input`, and
nothing is created. `PUT` and `PATCH` on an item are `405 method-not-allowed` with an `Allow` that names `GET` and
`DELETE` and neither `PUT` nor `PATCH`. The per-owner cap (`RESTACT_MAX_SCHEDULES`, `RESTACT_MAX_SUBSCRIPTIONS`)
answers `429` `quota` without a `Retry-After`, since the cap does not reset with time. Nodes that share one
PostgreSQL database count against the same cap. An authenticated caller who already has
`RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL` (4) creates or deletes running is refused at once with `429` `quota` and
`Retry-After: 1`; a refused `DELETE` removes nothing.
With `RESTACT_REGISTRATION_ALLOW` set, a create by an authenticated caller it does not list is `403` `forbidden`,
`registering schedules and subscriptions is limited to the accounts the operator allows (RESTACT_REGISTRATION_ALLOW)`,
answered before the body's members are checked and before a write slot is taken. Listing, reading and deleting are not affected, and existing registrations keep firing.

A create whose store write fails is `503` `unavailable` with no `Retry-After`: the outcome is unknown and each
create gets a new id, so list your registrations before you repeat it. With PostgreSQL the list can miss a create that
was stored until the node's next reload (`RESTACT_PG_RESYNC_INTERVAL_SECS`, 60 seconds by default), so wait that long
before you take an absent entry as not created. A `DELETE` whose store write fails is
`503` with `Retry-After: 1` and is safe to repeat (no `Retry-After` when the store's registrations file is damaged).

`lastFiredAt` is absent until a schedule's first firing; a subscription has none. Each schedule firing's input is
members `event` (`"schedule"`), `schedule`, `target`, `firedAt` and `dueAt`: `dueAt` is when the firing was due, so a late firing shows
both. `registration-outcomes` is advertised alongside `schedules` or `verb-subscriptions` and promises the members below.

### Registration firing outcome

A schedule or subscription record carries the outcome of its last firing, as read-only members the
host writes. A caller cannot set them: a `POST` body naming one is `400 invalid-input`, and `PUT` and `PATCH` on an item are `405`.

| Member | Meaning |
|---|---|
| `lastOutcome` | `ok`, `error` or `skipped`. Absent until the first firing is recorded. |
| `lastError` | `{"code", "at"}` for the last `error` or `skipped` firing. `at` is the firing's start time, in unix seconds. An `ok` leaves it in place. |
| `consecutiveFailures` | Firings in a row that ended `error`. `ok` resets it to `0`; `skipped` leaves it unchanged. Present once `lastOutcome` is. |
| `nextFireAt` | Schedules only: the next due time in unix seconds, one interval after the last firing (after creation, before the first). Computed when read, never stored. |

`error` means the target ran and failed, or the firing task itself failed. `skipped` means the server
refused the firing before the target ran, for quota (`quota`) or delegation (`delegation-bound`). A quota
the target meets while running, or returns itself, is an `error` and counts. A firing runs its target, and what
the target composes, with the registrant's lent authority: a verb there that does not run as its owner runs only
when its owner wrote its current code with their own credential, and only when it belongs to the registrant or to an owner the
lender chose (see [Lent authority](#lent-authority)); the target's own owner is the one recorded when the registration was created.
Another principal's code, and a target another owner has shadowed since, is an `error` with `lastError.code` `unavailable`; code
its owner wrote under a delegation is `skipped` with `delegation-bound`. While the operator [refuses](operate/storage.md#refuse-a-subject)
the registrant, a firing does not start and is an `error` with `unavailable` as well. The owner saving the code again with their own credential
ends the first; the shadow case ends when the registrant deletes the registration and creates it again after checking who owns the verb the target's route reaches, or with a different route (creating it records that owner and lends it the registrant's authority). To find the code another principal wrote, see [Lent authority](#lent-authority).

`lastError.code` is a registered `restact_code` (such as `trap`, `timeout`, `cpu-budget` or
`forbidden`) kept as it is, `script-error` for an exception a script did not catch, `application-error`
for a failure that arose in the verb with a code of its own, or `internal` for any other host-side failure
(a store error, an unavailable secrets backend, a failed firing task). No message or detail text is ever stored or shown. A firing dropped because the
queue is full, or because its registration was deleted while it waited, records nothing, and neither
does an event dropped inside the [minimum gap](#subscription-minimum-gap) or a delivery refused by the read gate below. A record changes only when its outcome does: the first
firing, any failure, a skip that differs from the last one, and the first `ok` after a non-`ok`. A run of `ok` firings
writes nothing, and a repeated identical skip leaves `lastError.at` at the first skip of the run.
When firings of one registration finish out of order, an outcome older than the newest one recorded
is normally ignored.

### Subscription minimum gap

On one node a subscription fires at most once per minimum gap (`RESTACT_SUB_MIN_GAP_MS`, 1,000 ms by default), counted from
the moment the host takes the firing. An event that arrives inside the gap is dropped: it is not queued, not
delivered when the gap ends, and not retried. No outcome member records the drop. The host logs one `warn` line. Each node keeps its own gap, so with several nodes on one
PostgreSQL database another node can still deliver the event.

A target should therefore read the current state of the object and not count events. The last event of a burst can be
the dropped one, and then the target does not run for it; a schedule that compares the states covers that case.

### Verb subscriptions are read-gated (`verb-subscriptions-read-gate`)

`POST /act/subscriptions {"topic","target"}` requires `read` on the topic object at registration
**and at every delivery**. Registration on a topic the caller cannot read, or that does
not exist, is `404 not-found` (the same refusal SSE gives; create the topic object first). A topic
the caller can read but the subscription's subject-only registrant cannot (readable only through a
role, group, scope or claim matcher) is `403 forbidden`. Each delivery is re-checked against the
registrant's current read authority, before the min gap and the quota; a refused delivery is
skipped, never retried, invisible to the registrant, and logged as one content-free `warn` line.
An event published before the topic's last deletion is skipped the same way with `reason=pre-delete`, checked
before the read gate on a node that has seen the deletion, even when the registrant can read the re-created object.
On PostgreSQL a deletion only the shared log knows is decided at the claim, after the node's min gap and queue room.
An `onDelete` is checked against the read policy the object had when it was deleted, which the event carries
with it on every store, PostgreSQL included. An `onDelete` that carries none is skipped. Advertised as `verb-subscriptions-read-gate`
alongside `verb-subscriptions`; it cannot be turned off.

### Operator clean-reset (`POST /admin/reset`)

Returns a running host to its **post-boot state** — equivalent to stopping the process,
deleting the data dir, and starting again, without restarting. Wipes all tenant state:
deployed verbs + blobs, object data + listing, [secrets](#secrets) (their values in the backend too, as far as it answers; one left behind can never be used), schedules/subscriptions, event replay rings + the
durable event log, quota tallies, the idempotency cache and operations table — then re-runs the
same idempotent startup wiring (it registers the script runners and applies `RESTACT_SEED_DIRS`; see [Seed content at startup](seeding.md)). A script tier that `RESTACT_REQUIRE_SCRIPT_TIERS` names stops a start when its runner does not register, but not a reset. The SSE event-id counter deliberately survives, so a client
reconnecting with its old `Last-Event-ID` replays exactly the post-reset events; live SSE streams
end and `EventSource` clients auto-reconnect.

**OFF by default.** Enable with `RESTACT_ADMIN_RESET=<matcher-list>` (the canonical subject
matchers, e.g. `role:admin`, or `public` for an intentionally-open localhost host — see
[Configuration](configuration.md)); unconfigured, the route answers `404` like any unknown path
and the `admin-reset` discovery feature token is omitted. With auth configured, an anonymous
`POST` is `401` (the anonymous-mutation rule) and a non-matching principal `403`.

```sh
POST /admin/reset              # → 200 {"reset":true}; 409 `conflict` while a checkpoint or another reset runs; 503 `unavailable` (`Retry-After: 1`) when the reset cannot quiesce or the host is busy compiling, and the reset changed nothing
```

The reset first drains running invocations by holding the whole `RESTACT_MAX_WASM_INFLIGHT` budget. Within the same 10 s it
waits for a running property write, a verb removal and an ownership move (`POST /admin/reown`). If they do not finish
within 10 s, or the cap is `0` (unbounded) or above `4294967295` (more than it can hold), it releases everything, wipes nothing and answers
`503` with a detail that says the reset changed nothing; a timeout can be run again, and the unbounded cap needs
`RESTACT_MAX_WASM_INFLIGHT` between 1 and `4294967295` first. Once the running invocations have
drained, and until the reset returns, an ownership move other than a dry run, and a property write or a verb removal
that would store something, answer `503` `unavailable` with `Retry-After: 1`. A schedule or subscription that is still being
created when the wipe starts answers `503` `unavailable` with `Retry-After: 1` and is not stored. A delegation grant
whose creation overlaps the reset, or a schedule or subscription created after the wipe while the reset still runs, can
remain afterwards, as if it had been created just after it.

The reset takes the compile scheduler's priority lease after the drain and before it wipes
anything. It waits for a running compile at most one compile backstop (`2 x` the CPU limit `+ 1` s); past that it
releases everything, wipes nothing and answers `503` "the host is busy compiling; the reset changed nothing; run it
again". Once it holds the lease it keeps it through the reseed. The reset is exempt from `RESTACT_REQUEST_TIMEOUT_MS`,
like a checkpoint. Its full bound is the drain (10 s), plus the lease wait, plus the wipe, plus the reseed, in which
each built-in compile is cut at one backstop.

Name a **dedicated operator subject** in `RESTACT_ADMIN_RESET` (and in `RESTACT_ADMIN_REOWN`, below),
one that is used for nothing else. The gate matches the caller's subject, so any full bearer minted
under that subject carries the same power, for example a user bearer that a plugin minted for it.
Only delegated and path-scoped tokens are refused.

Only a `sub:<id>` entry of the list makes a caller a root-scope operator (the one who may deploy a verb at the service root or on a leading-wildcard route, [Configuration](configuration.md)). A `role:`, `group:`, `scope:`, `claim:` or `public` entry admits `POST /admin/reset` and nothing at root scope.

**On PostgreSQL the reset is not atomic across the cluster.** It clears the local registry, then wipes
the shared store, while the other nodes keep serving and writing. A management write on another node
can land between the two steps, and the next resync heals the registry. The reset waits for work on its
own node only. Treat it as a stopped-cluster operation: stop the other nodes, make sure no management
write is in flight, reset on one, then restart them.

From the moment a reset clears the host until the store is wiped, every request except the probes, discovery,
`/openapi.json` and this route answers `503` `unavailable` with `Retry-After: 1` and the detail "the host is being
reset; retry". So does a listing, a `?meta` read or an event subscription that is still running then.

While the reset then applies the seeds, and until it returns, a request that looks for a verb and finds none gets the same
`503`, not the answer for a verb that is not deployed. That covers a `:verb` management request and, unless
`RESTACT_ACCESSOR_DISPATCH` is off, a request for an object that has no accessor verb for its method.

On PostgreSQL, a request that finds no verb and was running when the host reloaded its verbs from the store and dropped one answers `503`
`unavailable` with `Retry-After: 1` and the detail "the deployed verbs changed while this request was answered; retry".

When the wipe fails, this route answers `500` `internal`, with the reason in the server log only. The host
rebuilds its registry from what the store still holds, so property declarations keep applying. If it cannot list the store either, or the clear or the wipe stops unexpectedly, it answers every request
except the probes, discovery, `/openapi.json` and this route with `503` `unavailable` and `Retry-After: 1` until a reset
wipes or a reconcile reads the store.

### Operator ownership recovery (`POST /admin/reown`)

If an owner leaves, use this route to transfer their verbs and objects under a given path to another
subject. Ordinary writes cannot transfer ownership.

**OFF by default.** Enable with `RESTACT_ADMIN_REOWN=<sub:…,sub:…>`: `sub:` matchers only, none of
them `sub:anonymous`, and authentication must be configured. Anything else leaves the route off and
prints a boot `warning:` line. Unconfigured, the route answers `404` (`OPTIONS` too) and discovery
omits the `admin-reown` feature token. Name a **dedicated operator subject** here: a full bearer
minted under that subject has the same power (only delegated and path-scoped tokens are refused).

Gate order: off `404` (whatever the body size); then the 64 KiB body cap, `413`, **before
authentication** (so an anonymous caller or a non-operator also gets `413` for an oversized body);
then an invalid credential `401`; a path-scoped sub-token `403`; anonymous `401`; a caller matching
no configured subject `403`; then the body, `400` `invalid-input` when invalid.

```sh
POST /admin/reown   Content-Type: application/json
{ "from": "bob", "to": "carol", "path": "ws/acme", "subtree": true, "dryRun": false }
# → 200 {"from":"bob","to":"carol","path":"ws/acme","subtree":true,"dryRun":false,
#        "verbs":[{"route":"ws/acme/{id}:onCreate","runsAsCleared":false,"invokerCleared":false,"paused":true}],
#        "objects":12,"skipped":{"secrets":1}}
```

A body is `400` when it has an unknown member; when `from` or `to` is missing, not a string, empty
after trimming, has leading or trailing whitespace, or contains a control character; when
`from == to`; when `to` is `anonymous` or begins `client:`; when `path` is missing or not a
data-plane object path (no leading `/`, first segment not `act`, no `:`, no `@` segment, no `.` or `..` or empty
segment, nothing at or under the reserved delegation paths); or when `subtree` or `dryRun` is not a
boolean. `from: "anonymous"` is allowed.

When the server is down or the route is off, [`restactd reown`](operate/storage.md#move-ownership-offline) runs the same move offline and prints this `200` body with `--json`.

The request body is limited to about 64 KiB: a larger one is
`413` (and with the route off, `404`).

What moves, and what does not:

- Selection is literal and owner-filtered: an object whose path equals `path` (or, with `subtree`,
  lies under it) **and** whose stored owner is `from`, and a stored verb deployment whose route is
  anchored at `path` (or, with `subtree`, under it) **and** whose owner is `from`. A route's anchor
  is its leading run of literal segments, so `ws/acme/{id}:onCreate` is anchored at `ws/acme`. Native verbs are never selected.
- A moved verb takes the new owner, loses `runs_as=owner`, the invoker grant and its `invokerVia` list, and, if it is a
  lifecycle hook (`onCreate`, `onChange`, `onDelete`), is **paused**: it does not fire until its new
  owner redeploys its code. The new owner re-opts in with their own credential. Policies are kept.
- A moved verb's code still records its previous owner as its writer, so the verb is refused under another
  verb's lent authority (a `runs_as=owner` caller, a hook's composition, a firing) until its new owner writes
  its code; see [Lent authority](#lent-authority).
- A moved object changes only its owner. No hook fires and no event is published. Its event replay
  starts after the move, so a subscriber who could read the topic as the old owner's reader does not
  replay what was published before it.
- **Not moved:** schedules and subscriptions (they keep firing as their registrant), grants and
  sub-tokens (the subject's own credentials), and [secrets](#secrets), whose values the old owner
  supplied (skipped and counted in `skipped.secrets`). Nobody can take over a secret: its new keeper stores the value again under another name, or under
  the same one after a `DELETE` by somebody its policy admits.
- `dryRun: true` validates, selects and reports, and writes nothing.
- Each item is atomic; the call as a whole is not. A part-way store error is `503` `unavailable`
  carrying the `verbs`, `objects` and `skipped` counts already done, and a retry finishes the move.
  A `PUT …/policy` that races a reown of the same verb answers `409 conflict`.
- Each non-dry-run call writes one operator-log line on `restact.mgmt`. A call that stopped part-way
  (a store error, or a panic in the move) ends its line with ` (stopped part-way)`; a completed call's
  line never does. The line is written even when the client disconnects mid-call.

### Durable checkpoint (`POST /admin/checkpoint`)

For a filesystem store, the host copies the store to `<checkpoint-dir>/checkpoint-<ts>-<seq>`
as a best-effort point-in-time snapshot (crash-stop consistency). To restore, stop the host
and run `restactd restore --from <snapshot>`. It verifies the snapshot before replacing the
store. Keep the deployment's `identity.key` separately and put it in the data directory
before restoring to a new volume. See [Backup and restore](operate/storage.md#backup-and-restore).
An in-memory checkpoint is a diagnostic dump only. PostgreSQL requires its own backup tools.

Around each run the host publishes `checkpoint-started` /
`checkpoint-finished {ok, snapshot, durationMs}` on the reserved **`@host/checkpoint`** topic —
guests can subscribe (verb subscriptions, or SSE on `/act/@host/checkpoint` as any authenticated
principal) but can never publish there.

The manual route is off by default (`404`). Set `RESTACT_ADMIN_CHECKPOINT=<matcher-list>`
to enable it. With authentication configured, anonymous callers get `401` and callers
outside the list get `403`. A positive `RESTACT_CHECKPOINT_INTERVAL_SECS` schedules
automatic snapshots independently (minimum 30 seconds). Either setting advertises
`admin-checkpoint`. With only the timer enabled, `POST /admin/checkpoint` still returns `404`.
The host keeps the newest `RESTACT_CHECKPOINT_KEEP` snapshots (default 8).
Snapshots survive `POST /admin/reset`.
A checkpoint and a reset never overlap: one that finds the other running (or another checkpoint) is
refused `409` and never queued, and an interval tick that finds the lock held is skipped. The
checkpoint request is exempt from `RESTACT_REQUEST_TIMEOUT_MS`.

```sh
POST /admin/checkpoint         # → 200 {"checkpoint":true,"snapshot":"checkpoint-…","durationMs":…}; 409 `conflict` while a reset or another checkpoint runs
```
