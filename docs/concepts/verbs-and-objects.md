# Verbs, objects and routes

Everything restactd serves is an object at a path. An object holds data, and verbs attach to objects or to patterns of objects. This page covers how paths resolve to verbs and how object data behaves.

## Paths

```text
GET  /act/animals/dogs/fido            the data of the object animals/dogs/fido
GET  /act/animals/dogs/fido:noise      run the function "noise" on it
POST /act/animals/dogs/fido:feed       run the action "feed" on it
```

The colon separates the object from the verb. Verb names are camelCase and avoid the standard method names. A verb is itself addressable: `/act/animals/dogs/fido:noise/code` is its source or component, `/policy` holds its owner and access policy, and `/meta` its discovery entry plus its owner, limits and the capabilities it holds. `/props` holds its declared data properties, `/history` its earlier versions, and a `POST` to `/rollback` reactivates one.

## Functions and actions

| | Function | Action |
|---|---|---|
| Side effects | none | allowed |
| HTTP method | `GET` | `POST` |
| Cacheable | yes (`ETag`, `304` on a match) | no |
| Composition | may call only functions | may call functions and actions |

You choose the kind at deploy time with `kind=function` or `kind=action`. If you leave `kind` out, the verb is an action. A function cannot write object data, publish events or call an action. The host refuses each of those at runtime with `403 forbidden-side-effect`. Function results carry `Cache-Control: private, no-cache` and `Vary: Authorization` because the output can depend on the caller.

An action can take an `Idempotency-Key` header, and when the caller is authenticated a retried request with the same key replays the first result instead of repeating the effect. Anonymous callers get no replay. Long-running actions may return `202` with a `Location` header to poll. See [HTTP API](../http-api.md).

## Bound verbs and route patterns

A verb is deployed at a route, and the route decides which objects it answers for.

| Binding | Route | Matches |
|---|---|---|
| Entity | `docs/{id}:wordCount` | `docs/42:wordCount`, any one segment in place of `{id}` |
| Collection | `docs:bulkImport` | `docs:bulkImport`, and by the lookup below any object under `docs` |
| Unbound | `:ping` | the service root, `/act/:ping` |

When you invoke `docs/42:wordCount`, the verb runs bound to the concrete object `docs/42`. Resolution also walks up the path: `:ping` invoked on `docs/42` looks at `docs/42`, then `docs`, then the root, and runs the first match, still bound to `docs/42`. If two routes both match at one level, they are compared segment by segment from the left, and at the first segment where one has a literal and the other a `{id}`, the literal one wins, regardless of deploy order (`ws/1/{id}` beats `ws/{id}/pages`). To change an inherited verb for one object, save code at that object's route: you get [your own definition](../http-api.md#overriding-an-inherited-verb) there.

A verb can read the concrete path of the object it is bound to, so it can address itself without being told its own name. See the `path` function in [`wit/object.wit`](../../wit/object.wit).

> [!TIP]
> In `curl`, pass `-g` or encode the braces as `%7Bid%7D`, or curl treats `{id}` as a glob.

## Object data as a plain noun

A path without a verb is the object's data. It is a JSON object of typed properties (any JSON value; a top-level `null` removes one).

```sh
curl -X PUT -H 'Content-Type: application/json' \
     --data-binary '{"title":"Hello"}' localhost:8080/act/docs/page
curl localhost:8080/act/docs/page          # {"title":"Hello"}
```

`PUT` merges the fields you send. `GET` returns the properties you are allowed to read. A missing object is `404`. The same data is what a verb sees through its `object` capability, so a verb and a client are two ways to reach one store. A non-JSON `PUT` stores binary content, served back with its content type. The first writer of an object becomes its owner. Properties can be declared with read and write rules and a write-once flag. See [Store and query object data](../guides/object-data.md).

## Collections

`GET /act` lists the objects you can read, ordered by path and paged with `pageSize` and `pageToken`. `filter=kind=note` keeps objects whose readable `kind` property equals `note`, and `readMask=title,kind` adds those properties to each entry. A verb can read a page of objects under a prefix with the `query` function of the `object` capability. Both honour the same read rules as a direct `GET`, so a listing contains only what you could fetch one by one.

## Binding modes

The binding mode decides whether an object and its verbs are coupled. The operator sets it with `RESTACT_OBJECT_BINDING`, and discovery reports it as `service.objectBinding`.

| Mode | Deploying a verb on an object that does not exist |
|---|---|
| `implicit` | allowed; object and verbs are independent |
| `strict` | refused with `409`; create the object first |

Under `strict` you also need to own an existing object, and be allowed to write it, to deploy a verb onto it, and `DELETE /act/<obj>` removes every verb anchored at the object (those bound to it and the `{id}` patterns beneath it) along with its data. If you could not remove one of them with its own `DELETE`, the whole delete is refused (`403`, or `404` if you may not read the object). It is also refused, with `409`, while one of them runs as its owner (`runs_as=owner`) or has the invoker grant: delete those verbs first. The same applies, while objects are stored below it, to a verb with a data property that is `shared` or not readable by `public`: [declare that property open](../http-api.md#keeping-a-closed-data-property) first. A server with authentication configured defaults to `strict`; one without defaults to `implicit`. See [Configuration](../configuration.md).

## Accessor verbs

A few verb names are reserved to mediate the data plane: `get`, `list`, `create`, `update`, `set` and `delete`. If you deploy a verb with one of these names on an object, a matching request for that object's data (a `GET`, a `PUT` and so on) runs your verb instead of reading or writing the store directly. This lets an object present a computed representation, or validate and transform writes, while clients keep using plain `GET` and `PUT`. The accessor runs with the caller's authority like any verb. The lifecycle names `onCreate`, `onChange` and `onDelete` are also reserved: they run after a write or delete commits. More broadly, every name of the form `on` plus an uppercase letter (`onFoo`) is a hook name: it deploys only as an action, and as a function it is refused `400`. Discovery tags it `role: "lifecycle-hook"`, but this host fires, and gives owner authority to, only the three above. `on`, `online` and `onboardUser` are ordinary names. See [Lifecycle hooks](../guides/lifecycle-hooks.md).

An accessor's `execute` policy governs only the method it serves. Every other path (a verb's `get-at`, `get-bytes-at` and `query`, the `GET /act` listing, an event subscription, `?meta=`, a sub-token `GET`, `readers:`) reads under the object's `$policy.read` and property ACLs. To keep data private, set `$policy` on the object or under a governing anchor; the accessor shapes the response and does not guard the data. The same holds for write accessors against `$policy.write` and `delete`.

## Native verbs

A verb can also be a function in the host's own Rust code, registered by a program that embeds restactd. A native verb is addressed, composed and authorised exactly like an uploaded one, and it is trusted code, so it consumes no fuel. A native verb's own route cannot be written, and an uploaded verb at a more specific route overrides it only when the embedder opted that native in with `Shadow::Allow`; removing the upload brings the native one back. See [Embed restactd in a Rust app](../building-applications.md).
