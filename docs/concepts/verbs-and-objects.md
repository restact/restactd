# Verbs, objects and routes

An object stores data at a path. Attach a verb to one object or use a route pattern to give many objects the same behaviour.

## Paths

```text
GET  /act/animals/dogs/fido            the data of the object animals/dogs/fido
GET  /act/animals/dogs/fido:noise      run the function "noise" on it
POST /act/animals/dogs/fido:feed       run the action "feed" on it
```

The colon separates the object path from the verb name. Use camelCase for verb names and avoid the standard method names. A verb also has URLs of its own.

| URL or suffix | What you can do |
|---|---|
| `/act/animals/dogs/fido:noise/code` | Read or replace the source or component. |
| `/policy` | Check the owner and access policy. |
| `/meta` | Inspect the discovery entry, owner, limits and capabilities. |
| `/props` | Read the declared data properties. |
| `/history` | Find earlier versions. |
| `POST` to `/rollback` | Reactivate an earlier version. |

## Functions and actions

| | Function | Action |
|---|---|---|
| Side effects | none | allowed |
| HTTP method | `GET` | `POST` |
| Cacheable | yes (`ETag`, `304` on a match) | no |
| Composition | may call only functions | may call functions and actions |

You choose the kind at deploy time with `kind=function` or `kind=action`. The server rejects uploads that omit `kind`. A function cannot write object data, publish events or call an action. The host refuses each of those at runtime with `403 forbidden-side-effect`. Function results carry `Cache-Control: private, no-cache` and `Vary: Authorization` because the output can depend on the caller.

An action can take an `Idempotency-Key` header, and when the caller is authenticated a retried request with the same key replays the first result instead of repeating the effect. Anonymous callers get no replay. Long-running actions may return `202` with a `Location` header to poll. See [HTTP API](../http-api.md).

## Bound verbs and route patterns

A verb is deployed at a route, and the route decides which objects it answers for.

| Binding | Route | Matches |
|---|---|---|
| Entity | `docs/{id}:wordCount` | `docs/42:wordCount`, any one segment in place of `{id}` |
| Collection | `docs:bulkImport` | `docs:bulkImport`, and by the lookup below any object under `docs` |
| Unbound | `:ping` | the service root, `/act/:ping` |

When you invoke `docs/42:wordCount`, the verb runs on `docs/42`. A verb can also come from an ancestor. If you call `:ping` on `docs/42`, the server looks at `docs/42`, then `docs`, then the root. It runs the first match on the original object, `docs/42`.

If two routes match at the same level, compare their segments from the left. At the first difference, a literal wins over `{id}` regardless of deployment order. For example, `ws/1/{id}` beats `ws/{id}/pages`. To change an inherited verb for just one object, save [your own definition](../http-api.md#overriding-an-inherited-verb) at that object's route.

A verb can read the concrete path of the object it is bound to, so it can address itself without being told its own name. See the `path` function in [`wit/object.wit`](../../wit/object.wit).

A verb can also [read several properties of one object in one call](../guides/object-data.md#read-several-properties-at-once).

> [!TIP]
> In `curl`, pass `-g` or encode the braces as `%7Bid%7D`, or curl treats `{id}` as a glob.

## Object data as a plain noun

A path without a verb is the object's data. It is a JSON object of typed properties (any JSON value; a top-level `null` removes one).

```sh
curl -X PUT -H 'Content-Type: application/json' \
     --data-binary '{"title":"Hello"}' localhost:8080/act/docs/page
curl localhost:8080/act/docs/page          # {"title":"Hello"}
```

`PUT` merges the fields you send. `GET` returns the properties you are allowed to read. A missing object is `404`. The same data is what a verb sees through its `object` capability, so a verb and a client are two ways to reach one store. A non-JSON `PUT` stores binary content, served back with its content type. The first writer of an object becomes its owner. Properties can be declared with read and write rules, a write-once flag and a size limit. See [Store and query object data](../guides/object-data.md).

## Collections

`GET /act` lists the objects you can read, ordered by path and paged with `pageSize` and `pageToken`. `filter=kind=note` keeps objects whose readable `kind` property equals `note`, and `readMask=title,kind` adds those properties to each entry. A verb can read a page of objects under a prefix with the `query` function of the `object` capability. Both honour the same read rules as a direct `GET`, so a listing contains only what you could fetch one by one.

## Binding modes

The binding mode decides whether an object and its verbs are coupled. The operator sets it with `RESTACT_OBJECT_BINDING`, and discovery reports it as `service.objectBinding`.

| Mode | Deploying a verb on an object that does not exist |
|---|---|
| `implicit` | allowed; object and verbs are independent |
| `strict` | refused with `409`; create the object first |

Under `strict`, you must own the object and have write access to deploy a verb
on it. A successful `DELETE /act/<obj>` removes its data and every verb anchored
there, including `{id}` patterns beneath it. The server checks the whole request
before removing anything.

- If you lack permission to issue a separate `DELETE` for any of those verbs,
  the request fails with `403`, or `404` if you can't read the object.
- If any verb runs as its owner (`runs_as=owner`) or has the invoker grant,
  the request fails with `409`. Delete those verbs first.
- The same conflict applies if there are stored objects below this one and
  any anchored verb declares a property that is `shared` or unreadable by `public`.
  [Declare that property open](../http-api.md#keeping-a-closed-data-property) first.

Servers with authentication default to `strict`. Servers without it default
to `implicit`. See [Configuration](../configuration.md).

## Accessor verbs

A few verb names are reserved to mediate the data plane: `get`, `list`, `create`, `update`, `set` and `delete`. If you deploy a verb with one of these names on an object, a matching request for that object's data (a `GET`, a `PUT` and so on) runs your verb instead of reading or writing the store directly. This lets an object present a computed representation, or validate and transform writes, while clients keep using plain `GET` and `PUT`. By default the accessor runs with the caller's authority. When the accessor is somebody else's, an operator's own write is refused until the operator chooses whether to run it ([HTTP API](../http-api.md#an-operators-object-write-and-accessor-verbs)).

The lifecycle names `onCreate`, `onChange` and `onDelete` are also reserved: they run after a write or delete commits. More broadly, every name of the form `on` plus an uppercase letter (`onFoo`) is a hook name: it deploys only as an action, and as a function it is refused `400`. Discovery tags it `role: "lifecycle-hook"`, but this host fires, and gives owner authority to, only the three above. `on`, `online` and `onboardUser` are ordinary names. See [Lifecycle hooks](../guides/lifecycle-hooks.md).

An accessor's `execute` policy governs only the method it serves. Every other path (a verb's `get-at`, `get-bytes-at` and `query`, the `GET /act` listing, an event subscription, `?meta=`, a sub-token `GET`, `readers:`) reads under the object's `$policy.read` and property ACLs. To keep data private, set `$policy` on the object or under a governing anchor; the accessor shapes the response and does not guard the data. The same holds for write accessors against `$policy.write` and `delete`.

## Native verbs

A verb can also be a function in the host's own Rust code, registered by a program that embeds restactd. A native verb is addressed, composed and authorised exactly like an uploaded one, and it is trusted code, so it consumes no fuel. A native verb's own route cannot be written, and an uploaded verb at a more specific route overrides it only when the embedder opted that native in with `Shadow::Allow`; removing the upload brings the native one back. See [Embed restactd in a Rust app](../building-applications.md).
