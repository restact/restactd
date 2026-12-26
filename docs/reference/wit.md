# WIT interfaces

Every verb is a WebAssembly component that targets one world of the WIT package `rest-act:plugin@0.1.0`. The world a verb targets lists the only host functions it can call, so it doubles as the verb's capability manifest.

The package lives in [`wit/`](../../wit/). Check it with `wasm-tools component wit wit/`.

## Worlds

A world imports interfaces and exports one function, `invoke`. A host links only the imports a component declares, so a verb that does not import `compose` cannot reach it.

| World | Imports | Use |
|---|---|---|
| `plugin` | `host` | The minimal verb: structured logging and the API root's path. |
| `plugin-compose` | `host`, `compose` | Calls other verbs. |
| `plugin-identity` | `host`, `identity` | Reads who is calling. |
| `plugin-object` | `host`, `object`, `identity` | Reads and writes the data of its object. |
| `plugin-object-compose` | `host`, `compose`, `object`, `identity` | Object data and composition. |
| `plugin-object-event` | `host`, `object`, `identity`, `event` | Object data and event publishing. |
| `plugin-object-compose-event` | `host`, `compose`, `object`, `identity`, `event` | Object data, composition and events. |
| `plugin-llm` | `host`, `llm` | Model completions only. |
| `plugin-object-llm` | `host`, `object`, `identity`, `llm` | Object data and model completions. |
| `plugin-object-compose-event-llm` | `host`, `compose`, `object`, `identity`, `event`, `llm` | Everything above except HTTP verbs. |
| `plugin-http-handler` | `host`, `request`, `response` | An HTTP-shaped verb. Gated `request` and `response`, feature `verb-http-handler`. |
| `plugin-object-http-handler` | `host`, `object`, `identity`, `request`, `response` | Object data and an HTTP response. |
| `plugin-object-compose-event-http-handler` | `host`, `compose`, `object`, `identity`, `event`, `request`, `response` | Object data, composition, events and an HTTP response. |
| `plugin-object-compose-event-llm-http-handler` | `host`, `compose`, `object`, `identity`, `event`, `llm`, `request`, `response` | Everything above. The reference host binds this world, so it can instantiate a verb built against any of the others. |

No world offers `wasi:sockets`, and `wasi:filesystem` is linked with no directories, so a verb has nothing to read or write. Outbound network access goes through the host, not through the guest; see [Outbound calls and secrets](../guides/egress.md).

## The entry point

Every world exports the same function.

```wit
export invoke: func(input: payload) -> result<payload, invocation-error>;
```

`payload` is `list<u8>`. The HTTP layer carries the encoding, which is JSON by default. An `invocation-error` has a stable `code` and a human-readable `message`; the host maps the code to an HTTP status and a problem document. See [Errors and status codes](errors.md).

## Interfaces

### host

Ambient: every verb gets it.

| Function | Meaning |
|---|---|
| `log(level, message)` | Emit a log record. Levels are `trace`, `debug`, `info`, `warn`, `error`. Rate-limited per tenant. |
| `api-root()` | The path of the API root as a client reaches it: the base URL's path prefix, then `/act`. `/act` on restactd, the same in every call. Feature `host-api-root`, always advertised here. |

### compose

Gated by the `plugin-compose` family of worlds, and by the call graph declared at deploy time with `?calls=`, each edge's kind recorded when the verb is written.

| Function | Meaning |
|---|---|
| `invoke(verb, input)` | Call another verb by route id, for example `docs:wordCount`. The callee runs as the same caller (or as its owner, when it was deployed with `runs_as=owner`) and draws from the same budget. |

See [Compose verbs](../guides/composition.md).

### object

Gated. Reads and writes the data properties of the object the verb is bound to, and of other objects by path. The host checks each operation against the principal the verb runs as. By default that is the caller. With `runs_as=owner` it is the verb’s owner. A helper can also inherit [lent authority](../concepts/identity-and-authority.md#lent-authority).

| Function | Meaning | Feature |
|---|---|---|
| `get(name)` | Read a property of the bound object. `none` when absent or not readable. | `object-data-read` |
| `set(name, value)` | Write a property of the bound object. Buffered and merged only if the invocation succeeds. | `object-data-access` |
| `get-at(path, name)` | Read a property of another object. On the bound object's own path (`path()`), a name this invocation wrote or removed reads from its buffer and any other name is read fresh from the store, except that an inherited member of an object this call is still creating reads as `get` does, so a `set-at-if` on it cannot match until the object is stored. | `object-data-read` |
| `set-at(path, name, value)` | Write a property of another object. Allowed only if the caller could write it through the data plane. | `object-data-access` |
| `remove(name)` | Remove a property of the bound object, under the authority `set` needs. Removing an unset property succeeds; `not-found` when the bound object holds no data. Buffered and applied only if the invocation succeeds. More than 1,024 distinct names, or 1 MiB of names, removed from one object in a call is `object-too-large`. | `object-remove` |
| `remove-at(path, name)` | Remove a property of another object. Allowed only if the caller could remove it through the data plane. `not-found` when no object is stored at `path`. When it is held until the invocation succeeds (`atomic-invocation`, an HTTP verb), the limit of `remove` applies to each object. | `object-remove` |
| `delete()` / `delete-at(path)` | Delete the bound object / another object, authorized and refused as a data-plane `DELETE` by the principal the verb runs as. Under strict object binding, refused `object-binding` when a definition is anchored at the object. `not-found` where nothing is stored; a write to a deleted path in the same invocation is `conflict`. | `object-delete` |
| `remove-bytes()` / `remove-bytes-at(path)` | Remove a binary value only, authorized as `set-bytes`. Succeeds, changing nothing, where there is none; `not-found` where no object is stored. | `object-binary-write` |
| `set-at-if(path, name, value, expected)` | Write only if the current value equals `expected` (`none` means absent). Atomic compare-and-swap. A caller who may write but not read the property always gets `precondition-failed` and `expected` is never compared. | `object-cas` |
| `shape()` / `shape-at(path)` | List readable property names, readable child paths and invokable verb names. Examines at most the first 10,000 children in path order, readable or not; page with `query` for all. Reads committed state: writes this invocation still holds are not listed. | `object-data-access` |
| `get-bytes()` / `get-bytes-at(path)` | Read a stored binary value as a content type and bytes. | `object-binary` |
| `set-bytes(content-type, data)` / `set-bytes-at(path, content-type, data)` | Write a binary value, authorized as a binary `PUT` by the caller. A JSON media type is `invalid-input`; over the size cap is `object-too-large`. | `object-binary-write` |
| `query(prefix, order-by, descending, predicate, limit, cursor)` | One ordered, access-filtered, cursor-paginated page of objects under a path prefix that is empty or ends in `/`; any other prefix, or one ending in `/` that no object path can begin with, fails the invocation with `invalid-input`. The host caps `limit`. Reads committed state: writes this invocation still holds are not matched, ordered or shown, and an object they would create has no row. | `verb-object-query` |
| `path()` | The concrete path of the object the verb was invoked on, not the route pattern it is deployed at. `none` for an unbound verb, or when the object grant is withheld. | `object-self-path` |
| `set-subject(name)` / `set-subject-at(path, name)` | Write the frame's runs-as principal's **real** subject as the text value of a property, as `set` / `set-at` would, and return nothing. An anonymous caller is `forbidden`: "the anonymous caller has no subject to write". On a host with pairwise subjects a caller whose credential lacks the `identity:disclose` scope is `forbidden` too, unless the frame is on a chain rooted in its verb's owner (a `runs_as=owner` frame, a hook, a caller using their own verb, and the owner's own verbs composed below those). A delegated credential's scope never counts, so a delegated caller is refused except where the owner's chain applies, as when it runs its grantor's own verb or a `runs_as=owner` verb. See [Store and query object data](../guides/object-data.md#record-the-caller). | `object-set-subject` |

A property value is a `property-value` variant (feature `typed-values`): `text(string)` for a JSON string, carried raw, and `json(string)` for any other JSON value as JSON text, which the host emits in RFC 8785 canonical form. A stored string reads as `text`; anything else reads as `json`. On a write, `json` must parse and a number whose value is a whole number must lie within ±(2^53−1) (so `1e21` is refused) and nesting is bounded at 64 levels, else `invalid-input`; `json("null")` is refused with `invalid-input` (a stored property is never null); a `json` payload that parses to a string is stored as that string; the host folds integral doubles to integers and `-0` to `0`. `set-at-if` compares stored forms: `text` byte for byte, `json` by canonical form, and a `text` never equals a `json`. A `query` row's `properties` and `order-value` carry `property-value` too: the order value is `text` for a string, an absent property, or a property the caller may not read on that row (`text("")`), and `json` otherwise. A row whose property the caller may not read sorts as an absent one, ties break by path, and `descending` reverses the whole order. Where the read access depends on the row, a query over more rows than one call examines fails `unsupported-feature`.

`set-at-if` is refused with `unsupported-consistency` under the `atomic-invocation` consistency level, where the host stops advertising `object-cas`, and in an HTTP verb (`http=true`) at every level. See [Store and query object data](../guides/object-data.md) and the [features table](features.md).

### identity

Ambient except for `invoker`. This interface reports the effective principal. Reading it grants no new authority.

| Function | Meaning | Feature |
|---|---|---|
| `subject()` | The effective principal’s subject, or `none` when anonymous. Pairwise (an opaque per-owner identifier) unless the host discloses; see `subject-kind`. | `caller-identity` |
| `is-anonymous()` | True when there is no subject. | `caller-identity` |
| `roles()` | The effective principal’s roles. | `caller-identity` |
| `scopes()` | The effective principal’s scopes. | `caller-identity` |
| `groups()` | The effective principal’s group memberships. | `caller-groups` |
| `claim(name)` | One scalar token claim, stringified, or `none`. `none` unless the host discloses or the operator lists the name. | `caller-identity` |
| `invoker()` | The subject on whose behalf the invocation tree runs, or `none` when anonymous. Ends the verb with `forbidden` unless it was deployed with `?invoker=1` and may ask here; see [Who started the call](../authoring-verbs.md#who-started-the-call). | `identity-invoker` |
| `actor()` | The string `delegated` when a delegation bounds this frame, or `none`; a disclosing host returns the actor's id instead. Never reveals the delegating subject. | `identity-actor` |
| `subject-kind()` | `subject-form` (`enum { real, pairwise }`): the form of every subject this interface returns on this host. Script tiers return the case name as a string. | `identity-subject-kind` |

`subject` and `invoker` are computed per frame from the frame's verb owner and runs-as principal; hook input and event payloads carry real subjects by design. Native verbs read the same values a verb of their owner reads; server code reaches the real identity only through the `real_*` accessors of `NativeCtx` and the raw `header()`. See [Identity and authority](../concepts/identity-and-authority.md).

### event

Gated.

| Function | Meaning |
|---|---|
| `publish(topic, name, data)` | Publish an event on a topic, which is an object path. Subscribers receive it over Server-Sent Events. The name is 1-128 bytes with no ASCII control characters; anything else is refused with `invalid-input`. A `function` verb cannot publish. A publish that the topic's [publish list](../http-api.md#who-may-publish-to-a-topic) does not admit fails `forbidden`, or `not-found` where the frame's principal may not learn that the object exists. |

Needs `event-subscriptions`. See [Schedules and subscriptions](../guides/schedules.md).

### request and response

Gated by `verb-http-handler`. `request` has `method()`, `header(name)`, `query(name)` (first value or none) and `query-all(name)` (every value in order); the two query reads are the feature `verb-http-query` and fail `invalid-input` for a name the verb did not declare in `request_query`; `response` has `set-status`, `set-header` and `set-content-type`. A script verb that does not declare itself an HTTP verb (`http=true`) ends the call `500` `trap` on any call of either interface, `method()` included; the same holds for every script verb while the host does not advertise the token. A component that imports either interface without `http=true` is refused at upload (`400` `invalid-input`, naming `http`); while the host does not advertise the token, the import is refused as `disallowed-import`.

### llm

Gated. Present only in the `plugin-llm`, `plugin-object-llm`, `plugin-object-compose-event-llm` and `plugin-object-compose-event-llm-http-handler` worlds.

| Function | Meaning |
|---|---|
| `complete(req)` | One bounded, synchronous, text-only model completion through a connector object. Returns the text, whether a non-text block of the response was left out of it (`dropped-content`), a stop reason, the model that answered and token usage. |

A completion request names the connector path, an optional system prompt, a list of role/content messages, and optionally a model, an output-token limit and a temperature (finite, passed to the provider as given). `complete` has side effects, so deploy refuses a `function` verb that imports it. It is also refused under process isolation. Needs `llm-connector`. See [Outbound calls and secrets](../guides/egress.md).

## Stability

The package is `0.1.0` and is not frozen yet. It freezes at outside adoption: the first release that is not a release candidate, or earlier if a maintainer declares it. A release candidate does not freeze it. Until then a change to any file under `wit/` needs a maintainer's approval, and a change to an existing declaration lands together with every component built against the package. After the freeze `world.wit` (the `plugin` and `plugin-compose` worlds) is not edited at all, so components compiled then keep linking. A breaking change after the freeze means a new package version.

New capabilities, before and after the freeze, arrive as additions in the same package `0.1.0`, each behind its own feature token: a new interface in its own file, a new world that includes an existing one, or a new method on an existing interface (every interface is in its own file, none in `world.wit`). Adding an import never breaks an existing component, because the host binds the superset world.

A component that imports a newer method cannot link on a host that predates it. For that reason each such method has its own [feature token](features.md) in discovery, and a client checks for the token before deploying a verb that needs the method. The host checks linking at deploy: an upload that imports something the host does not provide is refused with `403` `disallowed-import` naming the import, and a component that links but lacks the world's `invoke` export is refused with `400` `invalid-component` naming the export. Nothing is stored for a refused upload.

Choose the smallest world that covers what your verb does. The deploy step rejects a component that imports something outside the host's allow-list or that the host does not provide, and `llm` when `llm-connector` is not enabled. A grant withheld from a verb, by `?object=deny` or by leaving out `?event=allow`, is not checked at deploy; it is enforced at call time, and the deploy response's `warnings` names a capability withheld because its flag was omitted.
