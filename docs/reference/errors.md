# Errors and status codes

When a request fails, check the HTTP status and the RFC 9457 problem
document. restactd adds `restact_code` to identify the cause and
`restact_verb` to identify the verb. A failed verb or a refusal can add
other fields.

Match on `restact_code` when your client knows how to handle a specific
failure. Most codes are registered in the
[REST:ACT specification](https://github.com/restact/restact) and have the
same meaning across compliant servers. For [codes outside the registry](#codes-outside-the-registry)
or any code you don’t recognize, use the HTTP status.

## Response shape

An error response has the content type `application/problem+json`.

```sh
curl -si localhost:8080/act/nope:verb
```

```http
HTTP/1.1 404 Not Found
content-type: application/problem+json

{"detail":"no verb deployed","restact_code":"verb-not-deployed","restact_verb":":verb","status":404,"title":"Not Found","type":"about:blank"}
```

| Member | Meaning |
|---|---|
| `type` | Always `about:blank`. |
| `title` | The standard reason phrase for `status`. |
| `status` | The HTTP status code. |
| `detail` | A human-readable explanation. Safe to show to a user; it never echoes secrets. |
| `restact_code` | A stable machine-readable code. Match on this, not on `detail`. |
| `restact_verb` | The part of the route from the colon onward, such as `:summarize`. Empty when the request named no verb. |
| `restact_bound_by` | Only on the `403` `delegation-bound` that refuses the actor of a live grant it has exchanged: up to 16 `{id, expires_at}` entries for the grants that bind the caller. See [What the actor's refusal names](../http-api.md#what-the-actors-refusal-names). |
| `errors` | Only on a refusal that one query parameter of the request caused: `errors[0].source.parameter` names the parameter. A verb call or an object-path request has it on the `400` for a parameter it does not take ([on a verb call](../http-api.md#query-parameters-on-a-verb-call), [on an object path](../http-api.md#query-parameters-on-an-object-path)), a [verb-property](../http-api.md#query-parameters-on-a-verb-property) request on the `400` for any parameter, and a deploy when one of its parameters is unknown, malformed, not offered by the host or in conflict with the rest ([A refused deploy parameter](../http-api.md#a-refused-deploy-parameter)). |
| `restact_blocking_verbs` | Only on the `409` `object-binding` that refuses an object `DELETE` under strict binding: the definition paths of the verbs that run as their owner or have the invoker grant, and of the verbs with a [closed data property](../http-api.md#keeping-a-closed-data-property) while objects are stored below, or of every verb the delete would remove when it carries [`_cascade=refuse`](../http-api.md#refusing-the-cascade-delete-refuse-cascade), sorted, at most 16 (an array of 16 may be incomplete). Where a listed verb has a closed property, declare it with `scope` `instance` and `read` `["public"]`. Where that write is refused because another verb's rule overlaps, the `detail` says what to do instead. Delete each listed verb that runs as its owner or has the invoker grant (after `_cascade=refuse`, every listed verb) with `DELETE /act/<verb>/code`, then delete the object. With no object at the path and a listed verb to delete, create it again first. |
| `restact_failure` | The runtime's message and source position for a failed verb, only for a caller who may replace its code. See [A failed verb's runtime message](#a-failed-verbs-runtime-message). |

Check the response headers before retrying.

- A `401` carries `WWW-Authenticate: Bearer`.
- A `408`, a `429` for a full anonymous share or a `429` for a caller’s
  schedule or subscription writes in progress can all indicate a short wait.
  So can a `503` for a full request-body or response budget, a `409`
  `request-in-flight`, a `503` when the store couldn’t claim a key or
  delivery, or a `503` when a store or lock refused a management request. When
  repeating the request is safe and can succeed, the server sends
  `Retry-After: 1`, advising you to wait one second.
- A `504` carries no retry delay. The request hit a deadline that may apply
  again on retry, for example when a stored component is still compiling
  on first use.
- A quota `429` gives the seconds remaining in the quota window. The server
  omits `Retry-After` if waiting won’t help, as with a lifetime cap, storage
  quota or object count limit.
- A `429` for a call that met a limit of its own carries no retry delay. The
  call, or its whole call tree, used up its compute budget (`cpu-budget`) or
  made more model calls than one request may (`llm-calls-exceeded`), and the
  same call does so again. For `cpu-budget`, give the verb more fuel or make
  the call smaller. For `llm-calls-exceeded`, make fewer model calls in one
  request.
- Repeat a `429` only when it carries `Retry-After`.

A body over a size limit is always a `413` problem document on the REST routes.

A `414` or `431` has no body at all, and a node at its connection cap resets a new connection before it answers, so a client sees a connection error and no status. See [Request line and header limits](../http-api.md#request-line-and-header-limits).

## Status codes

| Status | When | Typical `restact_code` |
|---|---|---|
| `400` | The request is malformed: an invalid component (not a component, or one without the `invoke` export, or one that uses a refused WebAssembly feature, or one that compiles more functions than `RESTACT_MAX_COMPONENT_FUNCTIONS` allows, or declares a component-typed import), a body that is not a JSON object, a body that breaks off or has invalid chunked framing, a bad parameter, a `filter=` that is not `key=value`, a malformed `Host` header, an `Idempotency-Key` header over 255 bytes, not printable ASCII, or sent more than once, an `If-Match` or `If-None-Match` on a request whose route cannot evaluate it (a write an accessor verb serves, a verb-route action, an event-stream subscribe) or a malformed one, an invalid call graph, a `function` verb that imports a capability with side effects, or a `Restact-Write-Scope` that is empty, malformed, names more than 16 paths or a member a client cannot address, or that arrives on a route that does not read it (the detail is fixed and names no member; nothing ran). | `invalid-input`, `invalid-component`, `invalid-call-graph`, `forbidden-side-effect`, `invalid-filter` |
| `401` | The request needs authentication and has none, or the bearer token is invalid. A subject the operator [refuses](../operate/storage.md#refuse-a-subject) gets the answer of an invalid token. Once any authentication is configured, an anonymous caller cannot deploy or write. | `unauthorized` |
| `403` | The caller is authenticated but not allowed: the object or verb policy refuses, a publish that the topic's [publish list](../http-api.md#who-may-publish-to-a-topic) does not admit ("may not publish to this topic"), a property write is refused (the detail never names the caller, so a verb cannot learn a subject from a refusal; `set-subject` for an anonymous caller is "the anonymous caller has no subject to write"; on a host with pairwise subjects it is also refused when the caller's credential lacks the `identity:disclose` scope), the verb did not declare the call it made, a verb called `identity.invoker()` where it may not ask who started the call (deployed without `invoker=1`, or reached through a verb of an account that is neither the caller nor the owner of the verb it calls and that the called verb's `invokerVia` does not list, or through code that its owner did not save with their own credential; see [Who started the call](../authoring-verbs.md#who-started-the-call)), a call goes over an edge recorded as a function call to a verb that is now an action (until the caller is deployed again), an upload imports a capability that is not granted or that the host does not provide (a policy write on a verb whose stored code now does gets the same answer), the `Host` header is not on the allowlist, or a cross-origin browser request is not permitted. It is also the answer to a caller the operator's `RESTACT_CREATION_ALLOW` does not admit who would create an object ("creating '<path>' is limited to the accounts the operator allows (RESTACT_CREATION_ALLOW)"; a verb gets an object error `forbidden` with that text), and to one `RESTACT_REGISTRATION_ALLOW` does not admit who creates a schedule or subscription ("registering schedules and subscriptions is limited to the accounts the operator allows (RESTACT_REGISTRATION_ALLOW)"). It is also the answer when a verb would run with the authority of someone who did not save its code and `RESTACT_TRUSTED_AUTHORS` does not list its author ("a verb in this request would run with the authority of someone who did not save its code, and this server allows that only for authors its operator trusts"). `delegation-bound` is also the answer when a verb that would run with an owner's or registrant's lent authority was written by that owner under a delegation (the owner writing the code again with their own credential ends it; see [Lent authority](../http-api.md#lent-authority) and [A refusal under lent authority](#a-refusal-under-lent-authority)). A request under a [`Restact-Write-Scope`](../http-api.md#write-scope-invocation-write-scope) is also `403` `forbidden` for a write, an `event.publish` or an object creation outside the scope ("outside this request's write scope"), for entering a `runs_as=owner` verb another owner holds ("a scoped request does not enter a verb that runs with another owner's authority"), and for a typed connector call through a connector the caller does not own ("a scoped request calls only a connector its caller owns"); the answer is decided from the path before any stored state is read. A delivery to a verb that verifies webhook signatures (`verify`) is also `403` `signature-invalid` when a header field is missing, malformed or outside the time window, or the signature does not match; the detail ends in one reason and the response has no `WWW-Authenticate`. | `forbidden`, `signature-invalid`, `not-declared`, `disallowed-import`, `forbidden-side-effect`, `delegation-bound` |
| `404` | No verb, object, property, operation or route matches. A route that resolves to no verb is `verb-not-deployed`. | `not-found`, `verb-not-deployed` |
| `405` | The method does not fit the verb: `POST` to a function, `GET` to an action, or any other method on a verb route. | `method-not-allowed` |
| `408` | The request body did not arrive before the body deadline. | `timeout` |
| `409` | A repeat of a request the host is still running, under the same `Idempotency-Key` or as the same signed webhook delivery (`request-in-flight`, with `Retry-After: 1`), or a conflict with current state: an `Idempotency-Key` whose first outcome is unknown, a write to a `final` property that is already set (also when it was set while the verb ran), a held `update-at` whose object was deleted before the commit, a call that writes a `shared` property after a `shared` value it read changed (send it again), a verb deployed on an object that does not exist under strict object binding, under strict binding a delete of an object that would remove a verb that runs as its owner or has the invoker grant, or one with a closed data property while objects are stored below (see `restact_blocking_verbs` above), a verb's `delete` of an object a verb is anchored to, a `PUT :verb/props` or `DELETE :verb/code` that would take away a [closed data property](../http-api.md#keeping-a-closed-data-property) while objects it may cover are stored, a write that would create an object above one another principal owns, a delete of an anchor (`inherit: true`) that still governs a stored object, a verb's write to a path it already deleted in the same invocation, a write that lost to a change of a parent or the governing anchor (retry; see [Changed anchor](../operate/troubleshooting.md#a-409-conflict-below-a-governing-anchor)), [saving code over an inherited verb](../http-api.md#overriding-an-inherited-verb) that has authority the new definition cannot be given, or a clash with the verb already deployed. | `request-in-flight`, `conflict`, `property-final`, `object-binding`, `ancestor-claim`, `governing-anchor` |
| `412` | A precondition failed: the `ETag` in `If-Match` is stale or weak (a function's answer has a weak one, which only `If-None-Match` accepts), or `If-None-Match: *` found the resource already exists, or the expected value of a verb's `set-at-if` or `update-at-if` did not match. | `precondition-failed` |
| `413` | The input is over a size limit: a request body or module over its size cap (a module is over 10 MiB), an object or value over a per-object cap (1024 properties, 1 MiB of data, or 24 MiB once parsed), the set of objects one invocation writes over its cap, a blob over `RESTACT_MAX_BLOB_BYTES`, or a published event over its data cap or an invocation's published total. | `payload-too-large`, `object-too-large` |
| `414` | The request target (path and query) is over 64 KiB. The response has no body, and a proxy in front can answer it at a lower limit. A verb deploy sends its metadata in the query, so large schemas, a description or `calls` can reach it; `?input=` on a function call counts too. | none |
| `415` | The upload names a source language the host has no runtime for, or names none (neither `lang` nor a `Content-Type`), or, on a path no `:update` accessor serves, a non-empty data-plane `PUT` body carries no usable `Content-Type` (none, blank, or not a single `type/subtype`, or has a comma anywhere in it); more than one `Content-Type` line is refused whatever the body. | `unsupported-language`, `invalid-input` |
| `422` | The input is understood but refused: uploaded source that fails its syntax check, an error a verb returns for bad input, or an uncaught exception in a script (`script-error`). A guest error with an unrecognised code also maps here. An embedding application's [site check](../building-applications.md#site-checks) refused the result or a stored object, or a preparation covers a plain read of stored data (`result-refused`, with a fixed detail). | `invalid-source`, `invalid-input`, `script-error`, `result-refused` |
| `429` | A budget or quota is used up: the fuel budget, a per-tenant quota, a rate limit, a registration cap, an owner's webhook account (the detail names it), a caller whose running verbs hold its share of the server's instance pool (`Retry-After: 1`; each memory and table of a verb counts), a caller past its share of the keyed calls, `respond-async` starts and signed deliveries a node is starting at once (`Retry-After: 1`, after a wait of a second; nothing was claimed), more than eight of one caller's component compiles already waiting for a slot (anonymous callers share one queue), or, under authentication, the share of request slots or request-body bytes that unauthenticated callers may hold. | `cpu-budget`, `quota` |
| `431` | The request line plus headers are over 128 KiB, or there are more than 100 header fields. The response has no body and the connection closes. A proxy in front can answer it at a lower limit. | none |
| `500` | The host or the verb failed in a way the caller did not cause: a trap, a binary value whose stored bytes are missing or corrupt, a host-side failure that is not the store while serving the request (a failed task, no source of randomness), a script runner that fails (including while validating an upload, for a reason other than a syntax error or the parse exhausting its limits), a stored verb that no longer links against this host (an interface it imports was removed or changed since it was deployed; the verb stays listed, so redeploy it against this host or delete it), or a stored component whose first use could not be compiled within this host's compile limits (detail "the stored component could not be compiled within this host's compile limits"; the limits were lowered or the host was upgraded since the deploy, and a repeat answers the same for ten minutes without compiling again). An HTTP verb whose response breaks a rule (a refused status, header field, `Location` or content type, or a `handle` return that is not `{status, headers, body}`) also answers `500`; the detail names the rule, never the value, and no guest can raise the code. | `trap`, `internal`, `verb-unlinkable`, `invalid-verb-response` |
| `501` | The host does not support something the request needs, such as a feature that is switched off, or a token issuer that is not configured. | `unsupported-feature`, `unsupported-consistency` |
| `502` | An outbound call or model completion reached an upstream that failed or redirected. | `egress-upstream-error`, `egress-redirect-refused`, `llm-upstream-error` |
| `503` | The host cannot serve the request now: the store is unreachable (including on an ancestor read for an inherited value or a governing policy) or refuses a write, a `readers:` matcher in a verb's policy could not be checked and no other matcher admits the caller (`Retry-After: 1`), it cannot be asked whether an `Idempotency-Key` or a webhook delivery is already taken (`Retry-After: 1`; nothing was run), too many asynchronous operations or event subscriptions are open, a server-wide capacity such as the outbound-call concurrency cap, the request-body budget (`RESTACT_MAX_INFLIGHT_BODY_BYTES`) is full (a body-bearing request, refused before anything was done; `Retry-After: 1`), the node's claim capacity for keyed calls, `respond-async` starts and signed deliveries (the PostgreSQL query pool size, else 16) stays full for 1 s (`Retry-After: 1`; nothing was claimed), the blocking-read limit (`RESTACT_MAX_BLOCKING_READS`) stays full for 1 s (a listing, `?meta`, `:verb` property read, discovery, `/openapi.json`, event-subscribe read, schedule or subscription list or item read, or schedule or subscription create, refused before the read; a poll, listing or cancel of a failed [operation](../http-api.md#async-operations) whose reader may be shown `restact_failure`; `Retry-After: 1`), or the response budget (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`) cannot hold a `GET` or `OPTIONS` reply over 64 KiB (nothing was done; `Retry-After: 1`; any other method waits for room, and a wait past the request deadline is a `504`), a property's declaration that changed during a verb's call, so that its writes were refused, or three times in a row during a read or a listing (`Retry-After: 1`, detail "the property's declaration changed during the call; send the request again"), a call or a script deploy that found the server's instance pool empty (`Retry-After: 1`, detail "the server's instance pool has no free slot; retry when other verbs have finished"), an uploaded source's syntax check ran past its window (`Retry-After`; nothing was stored), a component deploy that found no compile slot free in time or whose compile child was killed by the system (`Retry-After: 1`, detail "the host is busy compiling; retry later"), a code replace, rollback or policy write that found the verb changed between its compile and its commit (`Retry-After: 1`, detail "the verb changed while this write was being prepared; retry"; the write changed nothing), an operator reset that found no compile slot free within one compile backstop (`Retry-After: 1`, detail "the host is busy compiling; the reset changed nothing; run it again"), any request but the probes, discovery, `/openapi.json` and the reset made from an operator reset's clear until its wipe ends, and a listing, `?meta` read or event subscription still running then (`Retry-After: 1`, detail "the host is being reset; retry"), a request that finds no verb where it looks for one, an object's accessor included, from that clear until the reset returns (`Retry-After: 1`, the same detail) or, on PostgreSQL, one already running when the host reloads its verbs from the store and drops one (`Retry-After: 1`, detail "the deployed verbs changed while this request was answered; retry"), an ownership move other than a dry run, or a property write or verb removal that would store something, once an operator reset has drained the running invocations and until it returns (`Retry-After: 1`, the same detail), a stored component whose first use needs more CPU time than this host allows or finds no compile slot free in time (`Retry-After`: the seconds a remembered refusal has left, else 1), or a stored object's governing policy cannot be resolved (a non-string `$owner`, an unparseable own `$policy`); a verb's bound write gets code `unavailable`. A signed webhook delivery answers it, with `Retry-After: 1`, when the host could not confirm the key, its binding or the owner's read right (one answer for every cause). A signed delivery the node has no claim capacity left to start gets the same `503` with `Retry-After: 1` and a detail that names the claim capacity. A full replay guard is `503` `unavailable` too, with no `Retry-After` and a detail naming the variable to raise. A verb write on PostgreSQL also answers it when the stored verb cannot be loaded on this node, in which case the detail says an operator must repair it and no retry will help; when its code is missing or damaged, its owner can still redeploy or delete it. A verb that would run with an owner's or registrant's lent authority (below a `runs_as=owner` verb, below a hook's root, or in a schedule or subscription firing) answers it when another principal wrote its current code, or when the verb it reaches belongs to an owner the lender did not choose (a `*:` pattern or a shadowing definition of another principal), with no `Retry-After` and a fixed detail; retrying changes nothing until the owner saves the code again, or, for the second case, until the calling verb's owner chooses the verb it reaches or the route stops reaching it (see [Lent authority](../http-api.md#lent-authority) and [A refusal under lent authority](#a-refusal-under-lent-authority), which says to check who owns what first). A call that reaches a `runs_as=owner` verb whose owner the operator [refuses](../operate/storage.md#refuse-a-subject) answers it with no `Retry-After` and the detail "a verb in this request runs as its owner, and this server runs nothing as that owner now"; it lasts until the operator allows the owner again or gives the verb a new one. A call to a verb whose stored code cannot be read answers it as well (`Retry-After: 1` while a retry can help; none when the code is missing or damaged, and the detail says the owner may redeploy it), as does a property write on such a verb. A `:verb` management request or a deploy whose store read or write fails, or that cannot take its lock, answers it with `Retry-After: 1` (none when a store file is damaged or for a schedule or subscription create, whose outcome is then unknown; a refusal because a `readers:` rule could not be checked always carries it). A read of `:verb/code` or `:verb/history` answers it rather than `404`, and a rollback rather than `409`, when the store could not be read. | `unavailable` |
| `504` | The call ran past its wall-clock limit, or the request ran past the request deadline. | `timeout` |
| `507` | The call exceeded its memory limit, or the values a read [inherits](../guides/object-data.md#inherited-values) are too large to return together. | `memory-limit` |
| `508` | A composed call formed a cycle, or went deeper or wider than the host allows. | `composition-cycle` |

Success and cache responses are not errors, but you will see them next to these: `200`, `201`, `202` (an action `POST` with `Prefer: respond-async`; poll the `Location: /operations/{id}`), `204`, and `304` for a matching `If-None-Match`.

An operation that ends in an error carries the same problem document in its `error` member. A cancelled operation's `error` has `restact_code` `cancelled` and `status` `200`, because the cancellation itself succeeded. `cancelled` is never the code of a response. A read of a failed operation adds [`restact_failure`](#a-failed-verbs-runtime-message) to that `error` for a reader who may see it.

## A refusal under lent authority

If the detail for `503` `unavailable` or `403` `delegation-bound` begins
"a verb in this request would run with lent authority", it explains what
must change. It omits the verb’s name because every caller gets the same
message. Check the route and its owner before saving any code.

| The detail says | Do this |
|---|---|
| its code was not written by its owner | Each verb you own that the request reaches: save it again with your own credential, after the check below. |
| its code was written under a delegation | The same: save each verb you own that the request reaches again with your own credential, after the check below. |
| the verb it reaches belongs to another principal | First find who owns the verb the route reaches. If another principal deployed it at a more specific route than the one you declared (a shadow), choosing it would lend it your authority, so change the route instead (for a registration, delete it and create one for the new route) and the refusal ends once the route stops reaching it. Only when you chose that owner, name the verb exactly in the calling verb's `calls` and save the calling verb again; for a schedule or subscription firing, delete the registration and create it again. A `*:` pattern never pins an owner. |

**Check ownership before saving.** When you save a verb, the host records
who owns the verb at each exact route it calls. Someone else may have added
a more specific definition that now handles the call. Saving would lend
that person your authority. Recreating a schedule or subscription also
records the current owner of its target.

Check the verb you called and each verb it calls, including indirect calls.
Two records can help identify the changed verb, though neither is complete.

- Discovery shows `ownedByCaller` `false` on a verb you own when its latest write was not yours. Discovery has no owner filter, and `false` also shows on every other principal's verb.
- `GET <route>/history` shows `deployedBy` and `deployedVia` for each save. A verb reowned to its writer, and an agent that saves unchanged bytes again, show neither.

If you still can’t identify the verb after checking ownership, review and
save each verb you own in that call tree with your own credential.

## An invalid component

A `400` `invalid-component` on a deploy (`POST /act/modules` or `PUT /act/<verb>/code`) carries the reason in `detail`: the engine's own explanation of a refused feature, or the host's own count when the component is over the size cap (below):

```json
{"detail":"not a valid WebAssembly component: failed to parse WebAssembly module: exceptions proposal not enabled (at offset 0x1b)","restact_code":"invalid-component","restact_verb":":summarize","status":400,"title":"Bad Request","type":"about:blank"}
```

The host pins the WebAssembly features it accepts, and a newer proposal does not turn on by itself when a dependency is upgraded. An upload that uses a proposal outside the accepted set is refused. These are the ones a toolchain is most likely to emit:

| Refused feature | Typical source |
|---|---|
| exception handling | C++ built with `-fwasm-exceptions`; Rust built with `-C panic=unwind` and `-C target-feature=+exception-handling` (needs a rebuilt standard library) |
| garbage collection (GC) and typed function references | Kotlin/Wasm, Dart and other wasm-gc toolchains |
| GC reference types (`externref`; the detail says `gc types are disallowed`) | a guest built with reference types that holds host references, such as `wasm-bindgen` output |
| wide arithmetic | Rust built with `-C target-feature=+wide-arithmetic` |
| threads (shared memory and atomics) | Rust built for `wasm32-wasip1-threads` or with `-C target-feature=+atomics`; C built with `-pthread` |
| component-model async | a component that lifts or lowers with the `async` canonical option, or whose types (an imported interface's included) have a `stream`, a `future` or an `async func`, as many WASI 0.3 interfaces do |
| component-model maps | a component whose types (an imported interface's included) have a `map<K, V>` |
| compact imports | a core module that groups imports under one module name |
| newer component-model name forms | import names with a version suffix, a `[get]` accessor, `implements`, or an `external-id` |

The fix is on the build side: turn the feature off, or use a toolchain mode that does not emit it. The text is the engine's error chain with control characters turned into spaces and invisible characters removed. The whole `detail` is held to 512 characters, with a trailing `…` when it was cut. It never names a path on the host. The `disallowed-import` detail quotes the import name cleaned and capped the same way. A component that parses but lacks the verb's `invoke` export gets the same code with a different `detail`.

A component is also refused when compiling it would build more functions than `RESTACT_MAX_COMPONENT_FUNCTIONS` allows. The count covers the defined functions of every core module, every function type (including those in component type declarations), and for each canonical lift or lower two functions plus an eighth of its function type's size, which counts once for each time the component holding it is instantiated, nested components included; a component whose instantiation graph flattens to more than 2048 instances is refused on that count instead. A component-typed import, or an alias of a component out of an instance, is refused too, because what it instantiates cannot be costed before compiling; define nested components inside the component. All of these are checked before anything is compiled, and the detail names which limit fired and both numbers (`component instantiates 4096 nested component instances; the limit is 2048` for the instance limit) or the construct:

```json
{"detail":"not a valid WebAssembly component: component compiles 61234 functions, types and trampolines; the limit is 50000 (RESTACT_MAX_COMPONENT_FUNCTIONS)","restact_code":"invalid-component","restact_verb":":v","status":400,"title":"Bad Request","type":"about:blank"}
```

A component is refused, after it compiles, when the memory the host would need to keep it loaded is over 128 MiB (twice the compiled-artifact cap), however small the upload. The charge counts the compiled image plus what the engine builds from the component's functions, types, exports and instantiations, so a few kilobytes that declare very many exports or types can reach it; no real component is near it. The `detail` is `not a valid WebAssembly component: the compiled component needs more memory to keep loaded than this host allows (134217728 bytes)`. Split the component, or remove exports and types it does not need.

## Resource limits

A verb runs under three limits. Each has its own status so a client can tell which one it hit.

| Limit | Status | `restact_code` |
|---|---|---|
| Wall-clock time | `504` | `timeout` |
| Fuel (compute) | `429` | `cpu-budget` |
| Memory | `507` | `memory-limit` |

Composed calls share one budget, so a callee can exhaust the caller's fuel. The defaults and the operator ceilings are in [Capabilities and budgets](../concepts/capabilities-and-budgets.md).

A verb can [limit one call](../guides/composition.md#limit-one-call) by compute, time or both. It gives at least one limit and none as zero, or the call fails with `invalid-input`. A call that passes a limit fails with `call-limit`, which only the verb that set the limit sees. If that verb passes the error on, its caller gets `cpu-budget` or `timeout`, so no client receives `call-limit`. What the called verb already committed stays. For a verb you do not trust, set the time limit as well as the fuel limit.

## Errors from outbound calls

For a mediated outbound call or an `llm` request, use the status to narrow
down the cause.

- A `403` means the call was refused by policy (a scoped request, [`Restact-Write-Scope`](../http-api.md#write-scope-invocation-write-scope), also gets `forbidden` for a connector its caller does not own): the destination is not on the allowlist (`egress-not-allowed`), resolves to a blocked address (`egress-blocked-address`), or a connector or secret is not governed or not readable by the caller (`egress-denied`, `egress-connector-ungoverned`, `secret-denied`, `llm-model-not-allowed`).
- A `422` means the connector or request is invalid (`egress-connector-invalid`, `connector-kind-mismatch`, `llm-provider-unsupported`, `budget-unconfigured`, `secret-not-utf8`, and `invalid-input` for a method or header the call does not admit). `egress-connector-invalid` and `budget-unconfigured` also mean that a member the host needs has a value it may not read, stored, inherited or default ([which members](../guides/egress.md#refusals-you-will-meet)); the `detail` does not name it, the host's log does.
- A `413`, `429` or `502` means a bound was hit or the upstream failed (`egress-bounds-exceeded`, `llm-request-too-large`, `llm-calls-exceeded`, `budget-exhausted`, `egress-upstream-error`, `egress-redirect-refused`).
- A `503` means the secret backend or the object store could not be read (the connector, the secret, the budget or its ledger), or the call is refused for capacity: every mediated-call slot is in use or the budget ledger is contended (`secret-unresolvable`, `unavailable`). Retry later.
- A `501` means the call needs something this host does not provide: the mediated call is switched off (`unsupported-feature`), or a typed connector is called from a verb under process isolation (`typed-call-unavailable-under-isolation`).

For errors involving a connector, secret or budget, look up the specific code
for the next step.

| Code | Status | Cause | What to do |
|---|---|---|---|
| `secret-not-declared` | `403` | The connector's `splice` names a secret that its `secretRefs` does not list. | Add the secret to `secretRefs`, or take it out of `splice`. |
| `secret-not-bound` | `403` | The secret does not allow this use: its `connectors` member does not list the connector, or, when a signed webhook receiver is deployed, its `verifiers` member does not list the route and owner. | The secret's owner adds the entry. On a deploy the `detail` gives it. |
| `secret-too-short` | `403` | The value is under 8 bytes for a connector. For a webhook receiver it is under 16 bytes, or is not valid base64 for `standard-webhooks`. | Store a value that meets the rule. |
| `placeholder-in-caller-data` | `403` | The headers or body the verb passed to the call contain the text `${secret:`. | Remove it. A secret is named only in the connector's own `splice`. |
| `budget-ungoverned` | `403` | The budget object an `llm` connector charges, or a row of its ledger, does not have the `$policy` the host requires. | The owner gives the budget object a `$policy` whose `write` and `delete` are each exactly `["owner"]`, and makes sure that owner may write the ledger. |
| `splice-slot-conflict` | `422` | The verb sent a header the connector fills, or a body that already has a value, or cannot take one, where the connector writes. | Leave that header or member out of the call. |
| `splice-body-not-json` | `422` | The connector fills members of the body, and the body is not JSON. | Send a JSON body. |
| `connector-birth-ungoverned` | `422` | Not from a call: a write creates an object under `RESTACT_EGRESS_CONNECTOR_PREFIX` without a `$policy` whose `write` and `delete` are each exactly `["owner"]`, or removes the `$policy` of one there. Or a verb creates, changes or deletes an object there. | Create it with a data-plane `PUT` that carries that `$policy`, and keep the policy. Change or delete it with a direct request, not from a verb. |

See [Outbound calls and secrets](../guides/egress.md).

## Errors from your own verbs

A verb returns an `invocation-error` with a `code` and a `message`
(see [WIT interfaces](wit.md)). A verb may raise four reserved codes itself.
They are `invalid-input`, `forbidden`, `not-found` and `conflict`, with the
statuses listed above.

If a verb tries to raise another reserved code such as `unauthorized`,
`quota`, `cpu-budget`, `timeout` or an `egress-*` code, the host returns
`422` `invalid-input` and names the attempted code in `detail`. That response
carries neither `WWW-Authenticate` nor `Retry-After`. Only the host can
attest those errors. If the host raised the code earlier in the same request,
including in a call the verb made, the code keeps its status and headers.

You can define your own code for an application error. The host returns
`422` and puts your code in `restact_code`, for example `out-of-stock`.

`application-error` is not the code of a response. A schedule or subscription records it in `lastError.code` when a run failed in the verb with a code of the verb's own, so that the record holds only codes the host fixes; see [Schedules](../guides/schedules.md).

## A failed verb's runtime message

A verb can fail with no error of its own: a WebAssembly trap (`500` `trap`), or an exception a script does not catch (`422` `script-error`). What the runtime says about it can hold data the caller may not read, so `detail` is a fixed sentence for every caller:

| `restact_code` | `detail` |
|---|---|
| `trap` | `a verb stopped with a trap` |
| `script-error` | `a script raised an error that it did not handle` |

A `trap` that is the host's own fault, and not something the verb did, says `the host could not run the verb`, and the reason is in the host's log.

The message and the position are in `restact_failure`, sent only to a caller who may replace the code of the verb that failed:

```json
{"detail":"a script raised an error that it did not handle","restact_code":"script-error","restact_failure":{"column":49,"line":1,"message":"Error: nope: x","source":{"name":"js:boom"},"stackFrames":[{"column":49,"line":1,"name":"invoke","source":{"name":"js:boom"}}]},"restact_verb":":boom","status":422,"title":"Unprocessable Entity","type":"about:blank"}
```

| Member of `restact_failure` | Meaning |
|---|---|
| `message` | The runtime's message, at most 4096 bytes. A Python message is the traceback's last part, such as `ValueError: no such title`. A JavaScript message starts with `Error:`, whatever the class of the thrown error. |
| `source.name` | The route the failed verb is deployed at, without a leading slash, such as `pantry/{id}:recount`. |
| `line`, `column` | Where the error arose, counted from 1. A JavaScript column counts UTF-8 bytes. Python reports a line and no column, and a trap reports neither. |
| `stackFrames` | The script's frames, innermost first, at most 32, each with `source`, `line`, `column` and, where the runtime gives one, `name`. |

The member is absent when the runtime gave no message. A response that carries it also carries `Cache-Control: no-store`. The status, the code and every other member are the same with it and without it.

### Who gets it

The server asks whether it would accept a [`PUT :verb/code`](../http-api.md#verb-properties) on the failed verb from the same credential. So these callers get the member: the owner, and anyone else the verb's `write` policy admits who could make that replacement, including a delegated token whose grant is not read-only. These do not:

- a path-scoped token, or a delegated token with a read-only grant;
- an anonymous caller, on a host with authentication;
- anyone but the owner, for a verb only its owner may replace: a lifecycle hook, a `runs_as=owner` verb, a verb that verifies webhook signatures or one with the invoker grant;
- anyone the rules for a root-scope verb or for object binding would refuse the replacement;
- anyone but the failed verb's owner with their own full credential, when the verb ran on [lent authority](../http-api.md#lent-authority), because its message can hold data the lender may read;
- anyone, once the code that failed has been replaced.

On a host with no authentication an anonymous caller can replace the code of an anonymous-owned verb, and gets the member for it. On several nodes sharing PostgreSQL, a node may leave the member out for a newly granted writer until it has loaded the new policy.

### Composed verbs

A calling verb receives the callee’s code and fixed explanation. It never
gets the runtime’s message. If it passes the error through unchanged, the
outer response can include `restact_failure` for the callee. The host checks
whether the caller can replace the callee’s code, even if the caller can’t
edit the outer verb. If the outer verb catches the error and supplies its
own message, the host treats it as a new error.

The host's log records the runtime's text only when a lifecycle hook, a schedule or a subscription firing fails. Keep secrets out of error messages all the same. The `restact` command line and the `restact mcp` bridge print the member with the error. At the host's [`/mcp` endpoint](../guides/ai-agents.md#1-use-the-built-in-mcp-endpoint), a failed call's tool error carries the member under the same test.

## Codes outside the registry

These codes are not in the registry. A client should act on the status and not rely on the spelling.

| Code | Status | Meaning |
|---|---|---|
| `route-error` | the status the embedder's route chose | A route an embedding application mounted failed and named no code the host sends for it. See [Building applications](../building-applications.md). |
| `result-refused` | `422` | A [site check](../building-applications.md#site-checks) refused the result or a stored object, or a preparation covers a plain read of stored data. While a host has a registration, a verb that raises it gets `invalid-input`; with none, the code is a verb's own. |

`script-error` is the code the server gives an uncaught exception in a script verb, and it answers `422`. A script that raises it by hand is answered `422` `invalid-input`.

## Related

- [HTTP API](../http-api.md) for the routes that return these errors.
- [Troubleshooting](../operate/troubleshooting.md) for fixing the common ones.
- The [REST:ACT specification](https://github.com/restact/restact) for the normative error rules.
