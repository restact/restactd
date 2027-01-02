# WIT interfaces

A WIT world lists the host functions a WebAssembly component can import.
When building a verb, choose the smallest world in `rest-act:plugin@0.1.0`
that covers the operations your verb needs.

The package lives in [`wit/`](../../wit/). Check it with `wasm-tools component wit wit/`.

## Worlds

Each world imports interfaces and exports `invoke`. The host links only
imports the component declares. For example, a verb must import `compose`
to call another verb. An import alone doesn’t guarantee access. The host
also checks capability grants and permissions.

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

`payload` is `list<u8>`. The HTTP layer identifies the media type. Script
verbs default to JSON and compiled components default to raw binary. An
`invocation-error` has a stable `code` and a human-readable `message`.
The host maps the code to an HTTP status and a problem document. See
[Errors and status codes](errors.md).

## Interfaces

### host

Every verb has access to this interface without a separate grant.

| Function | Meaning |
|---|---|
| `log(level, message)` | Emit a log record. Levels are `trace`, `debug`, `info`, `warn`, `error`. Rate-limited per tenant. |
| `api-root()` | The path of the API root as a client reaches it: the base URL's path prefix, then `/act`. `/act` on restactd, the same in every call. Feature `host-api-root`, always advertised here. |

### compose

Choose a world that imports composition, such as `plugin-compose`. Declare
the routes the verb can call with `?calls=` when you deploy it. The host
records each target’s kind when you save the verb.

| Function | Meaning |
|---|---|
| `invoke(verb, input)` | Call another verb by route id, for example `docs:wordCount`. The callee runs as the same caller (or as its owner, when it was deployed with `runs_as=owner`) and draws from the same budget. |
| `invoke-limited(verb, input, limits)` | `invoke` with a limit on this call: `fuel`, `wall-ms` or both, neither zero, else `invalid-input`. A call that passes one fails with `call-limit`, which only this verb sees; passed on it becomes `cpu-budget` or `timeout`. What the called verb committed stays. Set `wall-ms` as well as `fuel` for a verb you do not trust. Feature `composition-limits`. |

See [Compose verbs](../guides/composition.md).

### object

This interface requires a grant. Use it to read and write properties of the
bound object or address other objects by path. The host checks each operation
against the identity the verb runs as. By default that’s the caller. With
`runs_as=owner`, it’s the verb’s owner. A helper can also inherit
[lent authority](../concepts/identity-and-authority.md#lent-authority).

| Function | Meaning | Feature |
|---|---|---|
| `get(name)` | Read a property of the bound object. `none` when absent or not readable. | `object-data-read` |
| `set(name, value)` | Write a property of the bound object. Buffered and merged only if the invocation succeeds. | `object-data-access` |
| `get-at(path, name)` | Read a property of another object. On the bound object's own path (`path()`), a name this invocation wrote or removed reads from its buffer and any other name is read fresh from the store, except that an inherited member of an object this call is still creating reads as `get` does, so a `set-at-if` on it cannot match until the object is stored. | `object-data-read` |
| `get-many-at(path, names)` | Read several properties of one object in one call: a pair of name and value for each name that `get-at` would give a value for, sorted by name, a repeated name once. A name that is unset, unreadable or reserved is left out. The values that the object itself stores come from one version of it. More than 2048 names are `invalid-input`; inherited and `shared` values too large together (32 MiB) are `memory-limit`. | `object-get-many` |
| `set-at(path, name, value)` | Write a property of another object. Allowed only if the caller could write it through the data plane. | `object-data-access` |
| `remove(name)` | Remove a property of the bound object, under the authority `set` needs. Removing an unset property succeeds; `not-found` when the bound object holds no data. Buffered and applied only if the invocation succeeds. More than 1,024 distinct names, or 1 MiB of names, removed from one object in a call is `object-too-large`. | `object-remove` |
| `remove-at(path, name)` | Remove a property of another object. Allowed only if the caller could remove it through the data plane. `not-found` when no object is stored at `path`. When it is held until the invocation succeeds (`atomic-invocation`, an HTTP verb), the limit of `remove` applies to each object. | `object-remove` |
| `remove-at-if(path, name, expected, compare)` | `remove-at` only if the object exists and its property `compare` (`name` when none) equals `expected` (`none` means not set). `not-found` or `precondition-failed`; commits at the call. When the comparison holds and `name` is not set, it succeeds and changes nothing. | `object-remove-if` |
| `delete()` / `delete-at(path)` | Delete the bound object / another object, authorized and refused as a data-plane `DELETE` by the principal the verb runs as. Under strict object binding, refused `object-binding` when a definition is anchored at the object. `not-found` where nothing is stored; a write to a deleted path in the same invocation is `conflict`, and an `update-at` or `update-at-if` of it is `not-found`. | `object-delete` |
| `remove-bytes()` / `remove-bytes-at(path)` | Remove a binary value only, authorized as `set-bytes`. Succeeds, changing nothing, where there is none; `not-found` where no object is stored. | `object-binary-write` |
| `set-at-if(path, name, value, expected)` | Write only if the current value equals `expected` (`none` means absent). Atomic compare-and-swap. A caller who may write but not read the property always gets `precondition-failed` and `expected` is never compared. | `object-cas` |
| `update-at(path, name, value)` | `set-at` that never creates: `not-found` when no object is stored at `path`, or the caller may neither write nor read it. A held write whose object is gone at the commit fails the invocation with `conflict`. | `object-update` |
| `update-at-if(path, name, value, expected, compare)` | Write only if the object exists and its property `compare` (`name` when none) equals `expected` (`none` means not set). `not-found` or `precondition-failed`; commits at the call. | `object-update` |
| `shape()` / `shape-at(path)` | List readable property names, readable child paths and invokable verb names. Examines at most the first 10,000 children in path order, readable or not; page with `query` for all. Reads committed state: writes this invocation still holds are not listed. | `object-data-access` |
| `get-bytes()` / `get-bytes-at(path)` | Read a stored binary value as a content type and bytes. | `object-binary` |
| `set-bytes(content-type, data)` / `set-bytes-at(path, content-type, data)` | Write a binary value, authorized as a binary `PUT` by the caller. A JSON media type is `invalid-input`; over the size cap is `object-too-large`. | `object-binary-write` |
| `query(prefix, order-by, descending, predicate, limit, cursor)` | One ordered, access-filtered, cursor-paginated page of objects under a path prefix that is empty or ends in `/`; any other prefix, or one ending in `/` that no object path can begin with, fails the invocation with `invalid-input`. The host caps `limit`. Reads committed state: writes this invocation still holds are not matched, ordered or shown, and an object they would create has no row. | `verb-object-query` |
| `query-select(prefix, order-by, descending, predicate, limit, cursor, properties)` | `query` whose rows carry only the named properties, none for an empty list. A name that is unset, unreadable or reserved is left out; more than 1,024 names are `invalid-input`. | `verb-object-query-select` |
| `path()` | The concrete path of the object the verb was invoked on, not the route pattern it is deployed at. `none` for an unbound verb, or when the object grant is withheld. | `object-self-path` |
| `set-subject(name)` / `set-subject-at(path, name)` | Write the frame's runs-as principal's **real** subject as the text value of a property, as `set` / `set-at` would, and return nothing. An anonymous caller is `forbidden`: "the anonymous caller has no subject to write". On a host with pairwise subjects a caller whose credential lacks the `identity:disclose` scope is `forbidden` too, unless the frame is on a chain rooted in its verb's owner (a `runs_as=owner` frame, a hook, a caller using their own verb, and the owner's own verbs composed below those). A delegated credential's scope never counts, so a delegated caller is refused except where the owner's chain applies, as when it runs its grantor's own verb or a `runs_as=owner` verb. See [Store and query object data](../guides/object-data.md#record-the-caller). | `object-set-subject` |

The `property-value` variant (feature `typed-values`) represents a JSON string
as `text(string)` with no extra encoding. Other values use `json(string)`
with JSON text in RFC 8785 canonical form. Stored strings read back as `text`
and other values as `json`.

On write, `json` must parse. Whole numbers must fall within ±(2^53−1), so
`1e21` fails, and nesting is limited to 64 levels. Violations return
`invalid-input`. The host also rejects `json("null")` with `invalid-input`
because a stored property can’t be null. A `json` payload that parses to a
string is stored as that string. The host converts integral doubles to
integers and `-0` to `0`.

`set-at-if`, `update-at-if` and `remove-at-if` compare `text` values byte for byte and `json` values in
canonical form. A `text` value never equals a `json` value.

In a `query` or `query-select` row, both `properties` and `order-value` use `property-value`.
The order value is `text` for a string. An absent or unreadable property gives
an empty string (`text("")`). Other values use `json`.

Unreadable properties sort as absent. Ties break by path, and `descending`
reverses the entire order, including ties. If read permissions vary by row
and the query requires examining more rows than one call allows, the host
returns `unsupported-feature`.

`set-at-if` is refused with `unsupported-consistency` under the `atomic-invocation` consistency level, where the host stops advertising `object-cas`, and in an HTTP verb (`http=true`) at every level. `update-at-if` and `remove-at-if` are refused in the same two places, and `object-remove-if` is withdrawn with `object-cas`. The host still advertises `object-update` at `atomic-invocation`, so check `consistency` before you rely on `update-at-if`. See [Store and query object data](../guides/object-data.md) and the [features table](features.md).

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

Publishing events requires a grant.

| Function | Meaning |
|---|---|
| `publish(topic, name, data)` | Publish an event on a topic, which is an object path. Subscribers receive it over Server-Sent Events. The name is 1-128 bytes with no ASCII control characters; anything else is refused with `invalid-input`. A `function` verb cannot publish. A publish that the topic's [publish list](../http-api.md#who-may-publish-to-a-topic) does not admit fails `forbidden`, or `not-found` where the frame's principal may not learn that the object exists. |
| `publish-ephemeral(topic, name, data)` | `publish` for an event that only the streams open on the topic with `?ephemeral=1` receive: no id, no replay, no verb subscription, nothing stored. Same checks and errors; `data` is at most 4096 bytes, `$publisher` counted. Feature `ephemeral-events`. See [Events for open streams only](../http-api.md#events-for-open-streams-only). |

Needs `event-subscriptions`. See [Schedules and subscriptions](../guides/schedules.md).

### request and response

Check discovery for `verb-http-handler` before using either interface.

- `request` provides `method()`, `header(name)`, `query(name)` for the first
  value or none, and `query-all(name)` for all values in order. Both query
  methods require `verb-http-query` and return `invalid-input` for names
  you didn’t declare in `request_query`.
- `response` provides `set-status`, `set-header` and `set-content-type`.

If a script isn’t deployed as an HTTP verb (`http=true`), calling either
interface ends the call with `500` `trap`, even for `method()`. The same
happens for all scripts if the host doesn’t advertise the feature.

For a compiled component, the host checks at upload. Importing either
interface without `http=true` gives `400` `invalid-input` naming `http`.
If the host doesn’t advertise the feature, it returns `disallowed-import`.

### llm

This interface requires a grant and is available only in `plugin-llm`,
`plugin-object-llm`, `plugin-object-compose-event-llm` and
`plugin-object-compose-event-llm-http-handler`.

| Function | Meaning |
|---|---|
| `complete(req)` | One bounded, synchronous, text-only model completion through a connector object. Returns the text, whether a non-text block of the response was left out of it (`dropped-content`), a stop reason, the model that answered and token usage. |

A completion request names the connector path, an optional system prompt, a list of role/content messages, and optionally a model, an output-token limit and a temperature (finite, passed to the provider as given). `complete` has side effects, so deploy refuses a `function` verb that imports it. It is also refused under process isolation. Needs `llm-connector`. See [Outbound calls and secrets](../guides/egress.md).

## Stability

The package is `0.1.0` and is not frozen yet. It freezes at outside adoption: the first release that is not a release candidate, or earlier if a maintainer declares it. A release candidate does not freeze it. Until then a change to any file under `wit/` needs a maintainer's approval, and a change to an existing declaration lands together with every component built against the package. After the freeze `world.wit` (the `plugin` and `plugin-compose` worlds) is not edited at all, so components compiled then keep linking. A breaking change after the freeze means a new package version.

New capabilities, before and after the freeze, arrive as additions in the same package `0.1.0`, each behind its own feature token: a new interface in its own file, a new world that includes an existing one, or a new method on an existing interface (every interface is in its own file, none in `world.wit`). Adding an import never breaks an existing component, because the host binds the superset world.

A component that imports a newer method cannot link on a host that predates it. For that reason each such method has its own [feature token](features.md) in discovery, and a client checks for the token before deploying a verb that needs the method. The host checks linking at deploy: an upload that imports something the host does not provide is refused with `403` `disallowed-import` naming the import, and a component that links but lacks the world's `invoke` export is refused with `400` `invalid-component` naming the export. Nothing is stored for a refused upload.

Choose the smallest world that covers what your verb does. The deploy step rejects a component that imports something outside the host's allow-list or that the host does not provide, and `llm` when `llm-connector` is not enabled. A grant withheld from a verb, by `?object=deny` or by leaving out `?event=allow`, is not checked at deploy; it is enforced at call time, and the deploy response's `warnings` names a capability withheld because its flag was omitted.
