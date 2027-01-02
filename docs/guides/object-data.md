# Store and query object data

An object under `/act` can hold named JSON properties and a binary value.
Read and write them over HTTP or use the `object` capability inside a verb.

Start by editing a note over HTTP. Then list notes a page at a time, query
open tasks from a verb and try a transfer that updates two accounts together.

## Prerequisites

- A running restactd on `localhost:8080`. Object data needs the `data-plane` feature, which the reference host advertises.
- The JavaScript tier for the verb examples, with Rust and Python equivalents
  where available. The commands use curl, the accessor example also uses the
  restact client, and the task pagination example uses jq.

## Write, read and delete an object

1. Store properties with `PUT`. The body is a JSON object whose members are any JSON value (stored typed), or `null` to remove a property, and the write merges into whatever is already there.

   ```sh
   curl -X PUT -H 'Content-Type: application/json' \
     --data '{"title":"Hello","kind":"note"}' localhost:8080/act/notes/n1
   ```

   The first write creates the object and returns `201 Created`. A later
   `PUT` merges changes into the existing object and returns `204`.

2. Read it.

   ```sh
   curl -i localhost:8080/act/notes/n1
   ```

   ```http
   HTTP/1.1 200 OK
   content-type: application/json
   etag: "a6622863de43132f54a337e9c2c59be257ea3cf8d68fe252e66cd481f3cd478e"

   {"kind":"note","title":"Hello"}
   ```

3. Add a property. Because `PUT` merges, a second write that names only `extra` keeps `title` and `kind`.

   ```sh
   curl -X PUT -H 'Content-Type: application/json' --data '{"extra":"1"}' localhost:8080/act/notes/n1
   curl localhost:8080/act/notes/n1
   ```

   ```json
   {"extra":"1","kind":"note","title":"Hello"}
   ```

4. Remove a property. A `null` member removes that property and leaves the others alone.

   ```sh
   curl -X PUT -H 'Content-Type: application/json' --data '{"extra":null}' localhost:8080/act/notes/n1
   curl localhost:8080/act/notes/n1
   ```

   ```json
   {"kind":"note","title":"Hello"}
   ```

   A `null` for a property that is not set changes nothing. Removing needs the same authority as setting: the object's write policy and the property's write ACL decide, and a `final` property that is set answers `409` with code `property-final`. A `null` for `$policy` removes the object's own policy, so the object falls back to its governing anchor's policy, or to the default with the readers its folder [hands down](../concepts/identity-and-authority.md#share-what-is-below-a-folder). It needs the authority to rewrite the policy, and it is refused under the connector prefix (`422`) and, with governed creation on, at a path no anchor governs (`403`). A `null` for `$owner`, any other `$` attribute or an `@` name is `400`, and so is any other value that is not a string. A `PUT` with several members is one write, so a refused member refuses all of it. A property that has been removed reads as one that was never set, so an `inherit` property falls back to its ancestor's value or its default. Writing an empty string is not a removal, because the property stays present. Removing the last property leaves the object in place (`GET` answers `{}`) and fires `onChange`; `DELETE` deletes it.

5. Delete the object.

   ```sh
   curl -X DELETE localhost:8080/act/notes/n1       # 204
   curl -i localhost:8080/act/notes/n1              # 404
   ```

`GET` returns only the properties the caller may read. `POST` on an object path answers `405` unless a `create` accessor verb is deployed there, and `PATCH` answers `405` unless a `set` or `update` accessor is. Without accessors the data plane takes `GET`, `PUT` and `DELETE`; to invoke a verb, `POST` to a path with a `:verb` suffix. An object holds at most 1024 properties, 1 MiB of data and 24 MiB once parsed (the host's estimate of the memory it takes); going past any of them is `413`. A JSON document holds at most 1,048,576 values and 65,536 non-empty objects; a body over either is `400 invalid-input`. A string, property name or path holding U+0000 is `400 invalid-input` on every store. [HTTP API](../http-api.md#data-plane-the-noun) lists the rest of the rules.

A verb's declaration of a property may set `maxBytes`, the largest value a write may store in it, counted in bytes: UTF-8 for a string, canonical JSON for any other value. A larger one is `413` ([Property size limits](../http-api.md#property-size-limits)). A larger value stored before the limit stays readable. A write that names the property must then shorten or remove it; a write of other properties is not affected.

- For n characters of any language, declare `maxBytes` as 4 times n. For ASCII, n is enough.
- For a form field with `maxlength="n"`, declare 3 times n. Then the host never refuses what the form let through. (One UTF-16 unit takes at most 3 bytes in UTF-8.)

## Conditional requests

Reads carry an `ETag`. Use it for caching and for safe updates.

```sh
curl -X PUT -H 'Content-Type: application/json' --data '{"title":"One"}' localhost:8080/act/notes/n2
ETAG=$(curl -si localhost:8080/act/notes/n2 | grep -i '^etag' | cut -d' ' -f2 | tr -d '\r')

curl -si -H "If-None-Match: $ETAG" localhost:8080/act/notes/n2 | head -1        # HTTP/1.1 304 Not Modified
curl -si -X PUT -H 'Content-Type: application/json' -H 'If-Match: "stale"' \
  --data '{"title":"X"}' localhost:8080/act/notes/n2 | head -1                   # HTTP/1.1 412 Precondition Failed
curl -si -X PUT -H 'Content-Type: application/json' -H "If-Match: $ETAG" \
  --data '{"title":"Updated"}' localhost:8080/act/notes/n2 | head -1             # HTTP/1.1 204 No Content
curl -si -X PUT -H 'Content-Type: application/json' -H "If-Match: $ETAG" \
  --data '{"title":"Again"}' localhost:8080/act/notes/n2 | head -1               # HTTP/1.1 412 Precondition Failed
```

The last request fails because the successful write changed the tag. `DELETE` honours `If-Match` as well. A client that loses a race gets `412`, rereads and retries.

## Binary values

A `PUT` with a `Content-Type` that is not JSON stores the body as a binary value. A `GET` serves the same bytes back with the stored type.

```sh
curl -X PUT -H 'Content-Type: image/png' --data-binary @avatar.png localhost:8080/act/users/alice/avatar
curl -i localhost:8080/act/users/alice/avatar
```

```http
HTTP/1.1 200 OK
content-type: image/png
cache-control: private, max-age=3600
vary: authorization
x-content-type-options: nosniff
content-security-policy: default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox
etag: "10410a90…"
```

The body is byte-identical to what you stored. The `ETag` is opaque (it also covers the stored type, owner and policy), and `If-None-Match` gives `304`. Script-capable types (`text/html`, `image/svg+xml`, `application/xml`, `text/xml`, `text/xsl`, `multipart/x-mixed-replace` and any `+xml`) are served as downloads instead of rendering inline. A store error while reading the value is `503`, and a stored reference whose bytes are missing or corrupt is `500`; neither is a `404`. A value over `RESTACT_MAX_BLOB_BYTES` (8 MiB by default) is `413`; see [Configuration](../configuration.md).

An object can hold both a binary value and JSON properties. A binary `PUT`
replaces only the bytes. A JSON `PUT` updates only the properties. Use
`application/json`, `text/json`, or any type ending in `+json` for properties.
When the object has both, `GET` returns the bytes. A verb can still read the
properties with `get`.

For a transform such as resizing an image, a compiled Rust verb can read the
bytes with `restact_sdk::object::get_bytes()`. JavaScript and Python verbs can
read up to 6 MiB (a quarter of the script heap) with `obj.getBytes()` or
`obj.get_bytes()`. Larger values raise `memory-limit`, so use a compiled verb
for those.

Compiled verbs can write binary data with `set-bytes` and `set-bytes-at`.
The Rust SDK’s `object` module wraps both operations. You can also use the
generated binding directly, as in
`restact_sdk::bindings::rest_act::plugin::object::set_bytes(content_type, &data)`.
See [Acting on object data](../authoring-verbs.md#acting-on-object-data).

A binary write is a write like any other, whether it comes from a `PUT` or a verb's `set-bytes`: it publishes `onCreate` or `onChange` and runs the object's hooks, with the same payload as a JSON write ([Lifecycle hooks](lifecycle-hooks.md)). The payload never carries the bytes, and a refused write does neither.

## Inherited values

A property declared with `inherit` takes its value from the nearest ancestor object that stores it when the object itself does not. A caller receives the inherited value only if they could read that property on the ancestor directly: the ancestor's `$policy.read` and the property's read ACL there both admit them, and every declaration in effect on the child admits them too ([several can apply](../http-api.md#overlapping-declarations)). The child's declarations are evaluated against the ancestor that holds the value: that ancestor's owner, and the members the caller can read there, not the child's owner. An ancestor that refuses is skipped and the walk continues upward. An ancestor the store cannot read fails a single-object read with `503`; it is not skipped. A listing or query leaves out an object whose ancestor cannot be read instead of failing. If no ancestor admits the caller, the declared `default` applies, checked against the child's own declarations. The inherited value is never copied into the child; it exists only in what the caller reads. Inheritance and the `default` apply only to an object that exists, one holding stored data of its own: a read of an absent object finds nothing, on the data plane and in a verb's `get`. A verb that writes to its bound object has made it exist for its own later `get` calls in that invocation. In a verb, an inherited value also reflects the call's own earlier writes to the ancestor that holds it, including writes [held until it returns](#make-an-invocation-atomic).

The values one read inherits, together with the declared defaults it uses, may take at most 32 MiB once parsed, by the host's estimate of memory. Past that, a `GET` or `HEAD` of the object, or a `PUT` or `DELETE` that sends `If-Match` (or an `If-None-Match` other than `*`), answers `507` with code `memory-limit`. Only values the caller may read count, so what they cannot read never changes the answer. `If-None-Match: *` and `?meta=access` do not answer it, and listings and queries are not held to it. A `PUT` or `DELETE` that sends neither, and that no accessor verb serves, does not read inherited values. To bring an object back under the bound, store smaller values on its ancestors, or set the property on the object itself.

A verb bound to the object is not refused for what the object inherits. A `runs_as=owner` verb, a verb it composes, a hook, and a schedule or subscription firing read an inherited value each time they ask, so repeated `get` calls may see a concurrent write. In a verb that runs as its caller, the host loads the inherited values the verb declares before it runs. When they are over 32 MiB together it loads none, and each `get` resolves its own value when the verb asks, whatever that value's size. Such a verb keeps at most 32 MiB of inherited values for repeated `get` calls: a value that does not fit is returned and resolved again by the next `get`, so repeated `get` calls may then see a concurrent write.

The object and its ancestors are separate records, and a read takes them one after the other. If another request moves a value from an ancestor to the object in that moment, the read can miss the move:

- It finds the value in neither place, and answers with a value from higher up, the declared `default`, or nothing.
- If the ancestor also gets a new value right after the move, it can answer with that one instead of the object's own.

What is stored is correct, and a later request reads it. A `GET`, a listing, a query, `get-at`, and a `get` that looks the value up when the verb asks can meet this on any host. The values loaded before a verb runs can meet it only on PostgreSQL or under `RESTACT_ISOLATION=process`, and the verb then keeps what was loaded for the whole call. To avoid the first case, set the value on the object and leave the ancestor's in place: the object's own value comes first.

## List objects and page through them

`GET /act` lists objects with stored data that the caller can read, sorted
by path in byte order. (An object's [`list`](../concepts/identity-and-authority.md#who-finds-an-object) can name other people.) Create three notes and two todos. The filter below
selects notes, and the first page holds two.

```sh
for i in 1 2 3 4 5; do
  curl -s -X PUT -H 'Content-Type: application/json' \
    --data "{\"title\":\"T$i\",\"kind\":\"$([ $i -le 3 ] && echo note || echo todo)\"}" \
    localhost:8080/act/lib/n$i
done
curl 'localhost:8080/act?pageSize=2&filter=kind=note&readMask=title,kind'
```

```json
{"nextPageToken":"…","objects":[{"path":"lib/n1","properties":2,"values":{"kind":"note","title":"T1"}},{"path":"lib/n2","properties":2,"values":{"kind":"note","title":"T2"}}]}
```

- `pageSize` sets the page length.
- `pageToken` takes the `nextPageToken` from the previous response and returns the following page. The token is opaque and sealed by the server: pass it back unchanged, on the same `filter` and as the same caller. A token the server did not issue for that listing answers `400 invalid-input`; an empty `pageToken` is the first page. A page may be shorter than `pageSize`, even empty, and still carry a `nextPageToken`, so go on until a response has none. A listing that runs past the request's deadline answers `504` `timeout`.
- `filter=name=value` keeps objects whose readable property `name` equals `value`.
- `readMask=a,b` adds a `values` map with just those properties to each entry. Without it, an entry carries only its `path` and a `properties` count. An entry for an object you may list and not read carries only its `path`. `read_mask` is an accepted alias of `readMask`; a request that carries both with different values is `400 invalid-input`.
- `prefix=lib/` keeps only objects whose path begins with `lib/`. It must be empty or end in `/`, and it never lists `lib` itself. A prefix that does not end in `/`, or that no path can start with (two leading `/`, `a//`, a segment starting with `@`, a NUL), answers `400 invalid-input`. One leading `/` is read as if it were not there. Encode a literal `+` as `%2B`. Pass the same `prefix` with every `pageToken`: the token is bound to it. Send `prefix` only when discovery lists `object-listing-prefix`; an older host may ignore it.

```sh
curl 'localhost:8080/act?pageSize=2&filter=kind=note&pageToken=<nextPageToken>'
```

```json
{"objects":[{"path":"lib/n3","properties":2}]}
```

To list one subtree over HTTP, add `prefix=` (feature `object-listing-prefix`). From inside a verb, use `obj.query`, below.

### Accessor verbs and privacy

A `get` or `list` accessor changes what `GET /act/<object>` returns; it does not change who may read the object. Its `execute` policy applies to that one request. A verb's `get-at` and `query`, the `GET /act` listing, event subscriptions and `?meta=` still read under the object's effective `$policy` and property ACLs, and an object with no `$policy` of its own and no anchor above it is read by its owner only, so each note is private to whoever created it. To have one owner govern every note, start the host with [`RESTACT_POLICY_INHERITANCE=1`](../configuration.md) and mark the parent as an anchor with `"inherit": true`, then deploy the accessor:

```sh
echo '{"$policy":{"read":["owner"],"write":["owner"],"inherit":true}}' | restact put notes --content-type application/json
restact deploy get.js --verb 'notes/{id}:get' --kind function
```

Here `owner` is the owner of `notes`, for every note below it that has no `$policy` of its own. Without the variable the write is `400` `invalid-input`. Without the marker the policy covers only `notes` itself, and `notes/1` is read by its own owner, unless it carries a `$policy` that names other readers.

If the accessor's `execute` is narrower than the read it fronts, the deploy prints a `warning:` line. See [HTTP API](../http-api.md#deploy-a-verb).

## Let a verb act on its object

The URL selects the object for an entity verb. For example, if you deploy
`pages/{id}:view`, calling `pages/home:view` acts on `pages/home`. The
`object` capability lets the verb read and write that data. The host checks
each operation against the identity the verb runs as, usually the caller.

| Operation | JavaScript | Python | Rust (`restact_sdk::object`) |
|---|---|---|---|
| Read a property of this object | `obj.get(n)` | `obj.get(n)` | `get(n)` |
| Write a property of this object | `obj.set(n, v)` | `obj.set(n, v)` | `set(n, v)` |
| Read a property of another object | `obj.getAt(p, n)` | `obj.get_at(p, n)` | `get_at(p, n)` |
| Read several properties of one object | `obj.getManyAt(p, names)` | `obj.get_many_at(p, names)` | `get_many_at(p, names)` |
| Write a property of another object | `obj.setAt(p, n, v)` | `obj.set_at(p, n, v)` | `set_at(p, n, v)` |
| Remove a property of this object | `obj.remove(n)` | `obj.remove(n)` | `remove(n)` |
| Remove a property of another object | `obj.removeAt(p, n)` | `obj.remove_at(p, n)` | `remove_at(p, n)` |
| Remove a property only if a property is unchanged | `obj.removeAtIf(p, n, expected, compare)` | `obj.remove_at_if(p, n, expected, compare)` | `remove_at_if(p, n, expected, compare)` |
| Delete this object | `obj.delete()` | `obj.delete()` | `delete()` |
| Delete another object | `obj.deleteAt(p)` | `obj.delete_at(p)` | `delete_at(p)` |
| Remove this object's binary value | `obj.removeBytes()` | `obj.remove_bytes()` | `remove_bytes()` |
| Remove another object's binary value | `obj.removeBytesAt(p)` | `obj.remove_bytes_at(p)` | `remove_bytes_at(p)` |
| Write only if the value is unchanged | `obj.setAtIf(p, n, v, expected)` | `obj.set_at_if(p, n, v, expected)` | `set_at_if(p, n, v, expected)` |
| Write only if the object exists | `obj.updateAt(p, n, v)` | `obj.update_at(p, n, v)` | `update_at(p, n, v)` |
| The same, and only if a property is unchanged | `obj.updateAtIf(p, n, v, expected, compare)` | `obj.update_at_if(p, n, v, expected, compare)` | `update_at_if(p, n, v, expected, compare)` |
| List property, child and verb names | `obj.shape()`, `obj.shapeAt(p)` | `obj.shape()`, `obj.shape_at(p)` | `shape()`, `shape_at(p)` |
| Page of objects under a prefix | `obj.query(opts)` | `obj.query(prefix=…, order_by=…, limit=…, cursor=…)` | `query(…)` |
| The same page, with named properties only | `obj.querySelect(opts)` | `obj.query_select(prefix, properties, …)` | `query_select(…)` |
| The object's own path | `obj.path()` | `obj.path()` | `path()` |

`shape` and `shape_at` examine at most the first 10,000 direct children in path order, readable or not, and list the readable ones among them, so the bound counts children the caller cannot read. Use `query` to see them all.

Reads of an absent or unreadable property return `undefined` (JavaScript), `None` (Python, Rust) and are indistinguishable from each other. A write the caller may not make throws `forbidden`. Only actions may write: a `kind=function` verb that calls a write is refused with `403` and `forbidden-side-effect`.

### Read several properties at once

`getManyAt(path, names)` (Python `get_many_at`, Rust `object::get_many_at`; feature `object-get-many`) reads several properties of one object in one call. Use it instead of one `getAt` for each name. Each name answers as `getAt` would, so a name that is not set, that the caller may not read or that is reserved is left out.

All values that the object itself stores come from one version of it. An inherited or `shared` value is read in the same call and may be of another moment.

One call takes at most 2048 names. More fail with `invalid-input` (`422` for a verb call). Inherited and `shared` values together have a bound of 32 MiB, past which the call fails with `memory-limit`.

```js
function invoke() {
  const page = obj.getManyAt(obj.path(), ["title", "status"]);
  return { title: page.title, status: page.status };
}
```

### Read a value that may be very large

One object can hold 1 MiB, and all of it may be one value. A script pays compute for turning a value into one of its own, most of all for long or nested lists. At the default budget one list of numbers of about 360 KB in JavaScript, or 120 KB in Python, uses all of it. The call then ends with `429` `cpu-budget`, which the verb cannot catch. In a page of `query` or `querySelect` the whole page is lost, and the verb cannot list past that row.

For a property that you declare, a [`maxBytes` in the declaration](../http-api.md#property-size-limits) refuses the large value at the write, for every reader.

If others may write what your verb reads, give the read a size limit (feature `object-get-many`):

```js
function invoke(input) {
  const { path } = JSON.parse(input);
  const read = obj.getManyAt(path, ["title", "tags"], { maxBytes: 4096 });
  if (read.tooLarge.length > 0) return { tooLarge: read.tooLarge };
  return { title: read.properties.title, tags: read.properties.tags };
}
```

`maxBytes` is the most that one value may have: bytes of UTF-8 for a string, bytes of JSON text for anything else. A larger value is not in `properties`, and its name is in `tooLarge`. A name that is in neither has no value that the caller can read, so look at `tooLarge` before you take a missing value for one that is not set. `get` and `getAt` have no such option, so read a single property this way too, with a list of one name.

`query` and `querySelect` take `maxBytes` among their options, and each row then has `tooLarge`:

```js
function invoke() {
  const titles = [], skipped = [];
  let cursor = null;
  do {
    const page = obj.querySelect({ prefix: "docs/", properties: ["title"], maxBytes: 200, limit: 100, cursor: cursor });
    for (const row of page.objects) {
      if (row.tooLarge.includes("title")) skipped.push(row.path);
      else titles.push(row.properties.title);
    }
    cursor = page.cursor;
  } while (cursor);
  return { titles, skipped };
}
```

In Python the option is `max_bytes=`. `obj.get_many_at(path, ["title"], max_bytes=4096)` returns an object with `.properties` and `.too_large`, and a row has `.too_large`.

Choose the limit by what the call reads in all: rows times names times `maxBytes`, over every page. Lists nested in lists cost the most. At the default budget, a total of 100,000 bytes in JavaScript or 30,000 in Python fits whatever the values are, and leaves a little for the rest of the verb. Ordinary text and records cost much less, so a verb that reads more can measure its own data, or be deployed with a higher `fuel=`. Prefer `querySelect`: with `query`, whoever writes an object decides how many properties a row has.

Order such a page by path. When a page is ordered by a property, its cursor carries the value of the last row whatever `maxBytes` says, and a long one costs compute on the way out and back.

A `maxBytes` that is not a whole number of at least 1 is refused with `invalid-input`, also `null` and `undefined`, so a limit is never missing without an error. A Rust verb needs no option. It gets each value as text and can check the length before it parses.

### Find the object's own path

`obj.path()` returns the concrete path the verb was invoked on, never the route pattern it was deployed at. A verb deployed at `ws/{id}/pages/{id}:render` and called on `ws/w1/pages/p3` reads `ws/w1/pages/p3`. This lets a verb address itself without the caller passing the path in:

```js
function invoke(input) {
  const me = obj.path();
  return { path: me, title: obj.getAt(me, "title") };
}
```

It returns `null` (`None` in Rust) when the verb is not bound to an object, as with an unbound `:verb` route, and the host advertises the feature as `object-self-path`. Such a verb has no object to write: `set` and `remove` throw `forbidden`, except for a property declared with `shared` scope. It writes other objects with `setAt`. Call it again inside a composed verb and it reports that verb's own object, not the caller's.

### Query a subtree

`obj.query` returns one page of objects under a path prefix, each with its readable properties. The prefix is empty or ends in `/`, as it does for the listing; any other prefix, or one no object path can begin with, fails the call with `invalid-input`, as the listing answers `400`. It is a single call into the host, so it replaces one `getAt` per column per object, and it is a pure read: a `kind=function` verb may use it. The host advertises it as `verb-object-query`.

Here is a verb that lists a project's open tasks, highest priority first. Seed some tasks:

```sh
for i in 1 2 3 4 5 6 7; do
  curl -s -X PUT -H 'Content-Type: application/json' \
    --data "{\"title\":\"Task $i\",\"priority\":\"0$((i%3+1))\",\"status\":\"$([ $((i%2)) = 0 ] && echo done || echo open)\"}" \
    localhost:8080/act/proj/p1/tasks/t$i
done
```

```js
// top.js
function invoke(input) {
  const opts = input ? JSON.parse(input) : {};
  const page = obj.query({
    prefix: obj.path() + "/tasks/",
    orderBy: "priority",
    descending: true,
    predicate: { key: "status", value: "open" },
    limit: opts.limit || 2,
    cursor: opts.cursor || null,
  });
  return {
    tasks: page.objects.map(r => ({ path: r.path, title: r.properties.title, priority: r.properties.priority })),
    next: page.cursor,
  };
}
```

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @top.js \
  'localhost:8080/act/modules?verb=proj/%7Bid%7D:openTasks&kind=function&lang=text/javascript'
curl -g 'localhost:8080/act/proj/p1:openTasks'
```

```json
{"tasks":[{"path":"proj/p1/tasks/t5","title":"Task 5","priority":"03"},{"path":"proj/p1/tasks/t7","title":"Task 7","priority":"02"}],"next":{…}}
```

Pass `next` back unchanged as `cursor`; it is opaque and chosen by the server, so never build or edit one. A page may hold fewer rows than `limit`, even none, and still carry a cursor, so go on until `next` is `null`, which means there are no more rows. A cursor the host did not issue for the same query and caller fails the invocation with `422 invalid-input`:

```sh
NEXT=$(curl -sg 'localhost:8080/act/proj/p1:openTasks' | jq -c .next)
curl -g -G --data-urlencode "input={\"limit\":2,\"cursor\":$NEXT}" \
  'localhost:8080/act/proj/p1:openTasks'
```

```json
{"tasks":[{"path":"proj/p1/tasks/t1","title":"Task 1","priority":"02"},{"path":"proj/p1/tasks/t3","title":"Task 3","priority":"01"}],"next":null}
```

The options, all optional:

| Option | Meaning |
|---|---|
| `prefix` | Only objects under this path prefix. It is empty or ends in `/`, as the `GET /act` listing prefix does; any other prefix, or one no object path can begin with, fails the call with `invalid-input` before anything is read. A verb without the `object` grant still gets an empty page. Default: the whole store. |
| `orderBy` | A property name to sort by. Default: path order. A row the caller may read the property on sorts on its stored value (not an inherited one); a row where the caller may not read it sorts as if the property were absent, and reports `orderValue` `text("")`, so a hidden value never shows in the order or the cursor. Rows that tie, hidden ones included, sort by path, and `descending` reverses the whole order, the path tie-break included. A declaration by any verb counts. If the order needs every row examined (the property's read access depends on the object, as `owner` and `prop:` do) and the prefix holds more rows than one call may examine, the call fails `501` `unsupported-feature`; narrow the prefix, for instance one prefix per owner (`tasks/<owner>/`), since the count is of every row under the prefix before any filter. |
| `descending` | `true` to reverse the order. |
| `predicate` | `{key, value}`: keep objects whose `key` property equals `value`. |
| `limit` | Page size. The host clamps it to its per-call maximum. A page also ends when its rows reach a share of the memory your verb has for data: at the default memory limit 6 MiB in JavaScript, 2 MiB in Python and 8 MiB in a compiled verb. Go on until there is no cursor. A page can be short, or empty, before the end. A script's page of many small values can use up the default CPU budget before it reaches that size: ask for fewer rows, or deploy the verb with more `fuel`. |
| `cursor` | The `cursor` of the previous page. |
| `maxBytes` | Leave out each value of more bytes and list its name in the row's `tooLarge` (feature `object-get-many`). See [Read a value that may be very large](#read-a-value-that-may-be-very-large). |

An option that is not in this table (or `properties`, for `querySelect`) is refused with `invalid-input`, so a misspelled one never runs as a query without it.

Ordering by a property costs a pass over the whole prefix on every store; see [Query cost](../operate/storage.md#query-cost).

A string value sorts as a string, so zero-pad numeric strings (`"02"`, not `"2"`) when you order by them; stored numbers order after strings, then booleans, arrays and objects. Each row has `path` and `properties` (a plain object of the readable properties). System fields such as `$policy` never appear in `properties`.

### Return only some properties

`obj.querySelect` (feature `verb-object-query-select`) is `obj.query` with a list of property names in `properties`, and each row carries only those. The rows, their order, the page bounds and the refusals are those of `query`. `orderBy` and `predicate` may name a property that you do not select. A name that is not set, that the caller may not read or that is reserved is left out of the row without an error. An empty list gives each row its path and order value and no properties. More than 1,024 names fail the call with `invalid-input`. A cursor is not tied to the selection, so the next page may select other names.

A page counts what its rows carry after the selection, so select to walk rows with large values that the verb could not hold whole: take the small names you need, or none, and read the rest of a row you want with `getAt`.

```js
function invoke() {
  const found = [];
  let cursor = null;
  do {
    const page = obj.querySelect({ prefix: "docs/", properties: ["title"], limit: 100, cursor: cursor });
    for (const row of page.objects) {
      if (row.properties.title === "Release notes") found.push(obj.getAt(row.path, "body"));
    }
    cursor = page.cursor;
  } while (cursor);
  return found;
}
```

In Python the call is `obj.query_select("docs/", ["title"], limit=100, cursor=cursor)`, and in Rust `object::query_select` takes the arguments of `query` followed by `&["title"]`.

### Update safely under contention

`setAtIf(path, name, value, expected)` writes only if the property still equals `expected`, and throws `precondition-failed` otherwise (always, without comparing, for a caller who may write but not read the property); pass `null` to mean "only if absent". The [JavaScript guide](javascript.md#handle-errors) has a complete retry loop. The check and write are atomic on the target object, and the write commits at once. When the target is the verb's own object, a later `get` returns the new value, which replaces an earlier `set` or `remove` of that property by the same call. The comparison uses committed data. It does not see a `set` or `remove` that the call still holds, although `getAt` shows it, so on the verb's own object do not set or remove a property and then compare it in the same call. The same goes for `updateAtIf` and `removeAtIf`. The host advertises it as `object-cas`.

### Write only to an object that exists

`set`, `set-at` and `set-at-if` create the object when none is stored. A verb that updates a record can then bring back one that was deleted a moment before, holding one property and owned by the caller, and `onCreate` fires. Use `updateAt(path, name, value)` (feature `object-update`) instead: it is `setAt` that never creates. It throws `not-found` when no object is stored at `path`, and also when one is that the caller may neither write nor read.

`updateAtIf(path, name, value, expected, compare)` also guards the change: it writes `name` only if the object exists and its property `compare` equals `expected`. Without `compare` the property tested is `name` itself, and an `expected` of `null` means "not set". An absent object is `not-found` and a differing value is `precondition-failed`, so a verb can tell "gone" from "changed". For a property the caller may not read, nothing is compared and the answer is `precondition-failed`. It tests committed state and commits at the call, as `setAtIf` does, so under `atomic-invocation` and in an HTTP verb it is refused with `unsupported-consistency`.

```js
// finish.js, deployed as tasks/{id}:finish (kind=action)
function invoke(input) {
  const me = obj.path();
  obj.updateAt(me, "note", input);                // held; never re-creates a deleted task
  obj.updateAtIf(me, "status", "done", "open");   // commits now; only an open task can be finished
  return { status: "done" };
}
```

```python
# assign.py, deployed as tasks/{id}:assign (kind=action)
def invoke(input):
    # writes "assignee", but only while "status" is "open"
    obj.update_at_if(obj.path(), "assignee", input, expected="open", compare="status")
    return {"assignee": input}
```

An error that the verb does not catch ends the call with that code.

Like `setAt`, `updateAt` on another object commits at the call. On the verb's own object, and for every path under `atomic-invocation` or in an HTTP verb, it is held until the verb returns and checked again at the commit. If the object is gone by then, the call answers `409` `conflict` and none of its held writes is stored. The check is on existence, not identity: an object that was deleted and created again passes. An object this call created exists for `updateAt`. It does not exist for `updateAtIf` while its creation is still held, so on a bound object that the call is creating `updateAtIf` answers `not-found`. An object this call deleted does not exist for either function.

### Remove a property

`remove` and `remove_at` are authorized exactly as `set` and `set_at` of the same name, so a verb never removes what its caller could not. Removing a property that is not set succeeds and changes nothing. A `final` property that is set fails with `property-final`, which [ends the call](../authoring-verbs.md#a-refused-write-of-a-declared-property-ends-the-call) even when the verb catches it. `remove` on the bound object is held until the verb returns and dropped if it fails, and gives `not-found` when the bound object holds no data; `remove_at` commits at the call, as `set_at` does (both are held until success in an HTTP verb and under `atomic-invocation`), and fails with `not-found` when no object is stored at the path, because a removal never creates one. One call can hold removals of at most 1,024 distinct names of one object, with 1 MiB of names in all; the next held removal fails with `object-too-large`. Verbs cannot touch `$` attributes, so a verb cannot remove a policy. A caller who may not read the object gets `not-found` in place of `forbidden`. The host advertises the verb functions as `object-remove`.

`removeAtIf(path, name, expected, compare)` (feature `object-remove-if`) removes `name` only if an object is stored at `path` and its property `compare` (`name` when left out) equals `expected`, where `null` means "not set". Use it to release a lease only while you still hold it: `obj.removeAtIf(path, "lease", mine)`. It is authorized and refused as `removeAt` of another object is, so a name declared `"scope": "shared"` is refused with `forbidden`, on the verb's own object too. An absent object is `not-found` and a differing value is `precondition-failed`, as is any call that compares a property the caller may not read. When the comparison holds and `name` is not set, the call succeeds and changes nothing. It tests committed state and commits at the call, on the verb's own object too, so under `atomic-invocation` and in an HTTP verb it is refused with `unsupported-consistency`.

### Delete an object

`delete` and `delete_at` (feature `object-delete`) delete an object with exactly the authority a data-plane `DELETE` needs for the principal the verb runs as, and answer as it does (`not-found`, `forbidden`, `409` `governing-anchor`). A verb never removes a verb: under strict object binding, deleting an object that a verb definition is anchored to is refused `object-binding` and nothing is deleted; otherwise the delete also clears the `shared` values that removed verbs left at the object's path and at the `{id}` patterns directly anchored at it. Inside the invocation, `get`, `get_at`, `get_many_at`, `get_bytes` and `get_bytes_at` of the deleted path answer as for a free path, and a write to it fails with `conflict`, except `updateAt` and `updateAtIf`, which answer `not-found`. `shape`, `query` and `query_select` read committed state, so they still show the object until the delete commits. `delete` commits when the verb succeeds; `delete_at` commits at the call, or on success in an HTTP verb and under `atomic-invocation`. `remove_bytes` and `remove_bytes_at` clear only an object's binary value and succeed where there is none. If the commit refuses a write held together with a delete, the call answers that write's code and nothing is deleted. Details: [Authoring verbs](../authoring-verbs.md).

### Record the caller

`setSubject(name)` (Python `set_subject`, Rust `object::set_subject`) stores the caller's **real** subject as the text value of `name` on the bound object, and `setSubjectAt(path, name)` does the same on another object. Each is a `set` of that value, but on a host that gives verbs pairwise subjects it is refused with `forbidden` unless the caller's credential carries the `identity:disclose` scope (a delegated credential never counts; see [Authentication](authentication.md#what-a-verb-sees-of-the-caller)). Past that check the same authorization, `final`, quota, hook, event and atomic-invocation rules apply, and the call returns nothing. Use it to fill a property that a `prop:<name>` matcher then names, which is how a verb grants its real caller access when `caller.subject()` is pairwise. Where the frame is on a chain rooted in its verb's owner (a `runs_as=owner` frame, a hook, a schedule or subscription on its registrant's own verb, an owner calling their own verb, or the owner's own verbs composed below those), the value is that owner's own subject and no scope is needed, delegated or not, and an anonymous caller is refused ("the anonymous caller has no subject to write"). Reading the property back with `get` yields the real subject, so a verb granted `object` can learn it that way. Feature `object-set-subject`.

A `prop:<name>` property can also hold a list of names, such as the members of a folder. Each text element names one subject, spelled exactly; any other element names nobody. A verb cannot change that list while the object's own `$policy` names the property: `set`, `setAt`, `setAtIf`, `updateAt`, `updateAtIf`, `setSubject`, `remove`, `removeAtIf` and their counterparts fail with `forbidden`, for the owner too. Change it from a client with a `PUT` of the object and `If-Match`, so that two editors do not overwrite each other. A property that holds one name or none may still be given one name by a verb.

### Count in a shared property

A property declared with `"scope": "shared"` has one value for all objects of the verb's pattern, such as the last ticket number of `tickets/{id}`. A verb counts by reading it and writing the next value:

```js
// number.js
function invoke(input) {
  const n = Number(obj.get("last") || 0) + 1;
  obj.set("last", n);
  return { number: n };
}
```

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @number.js \
  'localhost:8080/act/modules?verb=tickets/{id}:number&kind=action&lang=text/javascript'
curl -gX PUT -H 'Content-Type: application/json' \
  --data '{"dataProperties":[{"name":"last","scope":"shared"}]}' 'localhost:8080/act/tickets/{id}:number/props'
curl -X PUT -H 'Content-Type: application/json' --data '{"title":"Printer is stuck"}' localhost:8080/act/tickets/a
curl -X POST localhost:8080/act/tickets/a:number
```

If two calls overlap, one is stored and the other answers `409` `conflict`, because the value it read has changed. The host stores nothing the refused call still held, so the caller sends it again after a short random wait:

```js
async function takeNumber(url) {
  for (let attempt = 0; attempt < 8; attempt++) {
    const res = await fetch(url, { method: "POST" });
    if (res.ok) return (await res.json()).number;
    if (res.status !== 409) throw new Error(`the call failed with ${res.status}`);
    await new Promise((done) => setTimeout(done, Math.random() * 50 * 2 ** attempt));
  }
  throw new Error("too many calls at once");
}
```

The host compares only the `shared` values that this verb's own code read with `get` or `getAt`, and only when they belong to the same definition as the one it writes. It does not compare a value the verb got from a composed verb, and it never refuses a write of a value the verb did not read. Below `atomic-invocation`, a `setAt` to another object has already committed when the `409` comes, so a repeat does it again. A composed verb's writes have committed too, at every level.

`get` can return the value as it was when the verb started. If a verb composes another one that changes the same `shared` property, and then reads it with `get` and writes it, every attempt answers `409`. Read it with `obj.getAt(obj.path(), name)` after the composed call instead.

A lifecycle hook, a schedule or a subscription has no caller that could send the call again. If one of them counts and gets the `409`, that count is missing. Where every count matters, count in a verb that a client calls and can call again.

## Make an invocation atomic

By default, a verb's writes to its own object are held until it returns and dropped if it fails, but each `setAt` to another object commits at the moment it is called, except in an HTTP verb, whose writes all commit together when it returns. A plain verb that fails halfway therefore leaves its earlier `setAt` writes in place. Start the host with `RESTACT_CONSISTENCY=atomic-invocation` and the whole write set of one invocation, on the bound object and on other objects through `setAt`, `updateAt`, `removeAt`, `deleteAt` and `removeBytesAt`, commits together when the verb returns, and is discarded if it fails.

The level does not check that a value the verb read is still current when its writes commit, except for a [`shared` property](#count-in-a-shared-property). If two overlapping calls read the same property of an object and each writes a new value based on what it read, both can answer `200` and one of the updates is lost. With a verb that only reads two balances and writes two new ones, the balances would no longer add up.

Before trying the transfer, start a local host at the atomic invocation level
described above. Use test accounts and a single trusted caller.

This example uses a numbered marker object for each account. Each transfer
deletes the current marker and creates the next one. If two transfers claim
the same turn, at most one commits. The other stores nothing. The verb debits
the source account before checking for sufficient funds so you can see what
happens to that write when the check fails.

```js
// transfer.js
function claim(account) {
  const turn = Number(obj.getAt(account, "turn"));
  obj.deleteAt(`${account}/turn/${turn}`);            // only one call can delete it
  obj.setAt(`${account}/turn/${turn + 1}`, "open", true);
  obj.setAt(account, "turn", turn + 1);
}

function path(id) {
  if (typeof id !== "string" || !/^[a-z0-9-]+$/.test(id)) throw new Error("not an account id");
  return `acct/${id}`;
}

function invoke(input) {
  const t = JSON.parse(input);
  const source = path(t.from), target = path(t.to);
  if (source === target) throw new Error("from and to are the same account");
  if (!Number.isSafeInteger(t.amount) || t.amount <= 0) throw new Error("amount must be a positive whole number");
  claim(source);                                       // claim both before reading a balance
  claim(target);
  const from = Number(obj.getAt(source, "balance"));
  const to = Number(obj.getAt(target, "balance"));
  obj.setAt(source, "balance", from - t.amount);
  if (from - t.amount < 0) throw new Error("insufficient funds");   // after the first write
  obj.setAt(target, "balance", to + t.amount);
  return { from: from - t.amount, to: to + t.amount };
}
```

```sh
curl -X PUT -H 'Content-Type: application/json' --data '{"balance":100,"turn":0}' localhost:8080/act/acct/a
curl -X PUT -H 'Content-Type: application/json' --data '{"open":true}' localhost:8080/act/acct/a/turn/0
curl -X PUT -H 'Content-Type: application/json' --data '{"balance":50,"turn":0}' localhost:8080/act/acct/b
curl -X PUT -H 'Content-Type: application/json' --data '{"open":true}' localhost:8080/act/acct/b/turn/0
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @transfer.js \
  'localhost:8080/act/modules?verb=bank:transfer&kind=action&lang=text/javascript'
curl -gX POST --data '{"from":"a","to":"b","amount":30}' localhost:8080/act/bank:transfer
curl -gX POST --data '{"from":"a","to":"b","amount":500}' localhost:8080/act/bank:transfer
curl localhost:8080/act/acct/a
```

With `atomic-invocation`:

```json
{"from":70,"to":80}
{"detail":"a script raised an error that it did not handle","restact_code":"script-error","restact_failure":{"message":"Error: insufficient funds","line":24,"column":38,…},…}
{"balance":70,"turn":1}
```

The failed transfer left account `a` at `70`. Under the default level, the same request leaves it at `-430`, because the first `setAt` had already committed.

Events follow the writes. With `atomic-invocation`, what a verb publishes goes out after its writes are stored, and a verb that fails sends nothing. A verb that reports its progress is therefore heard only when it ends. An event on an object that the same call deletes is not sent. Under the default level each event goes out at the call.

Keep balances in whole units, such as cents: with fractions, rounding can change one account and not the other.

A transfer that loses to an overlapping one answers `409` `conflict`, or `404` `not-found` when the marker was already gone at the `deleteAt`. Neither stores anything, so the client can wait a moment and send the transfer again. Limit the number of attempts, because an account that does not exist answers `404` too.

The markers protect a balance only if:

- the verb claims an account before it reads the balance, in the same call that writes it and not through a composed verb;
- everything that writes the balance claims the account first, since a plain `PUT` of the balance skips the check;
- the verb may delete the markers, as its caller or as its owner, and nobody creates or deletes them except through it;
- the host runs `atomic-invocation`, or the verb is an HTTP verb.

The example is written for one trusted caller. If several signed-in users call the verb:

- Deploy it with `runs_as=owner` and `exec=public` (or a narrower `execute` policy), and create the accounts and the first markers as that owner. The caller who creates a marker owns it, and by default only the owner may delete it.
- Deploy it with `invoker=1` too, and have it compare `caller.invoker()` with the identifier you stored on the account it debits. By default this is not the user's sign-in name (see [Who started the call](../authoring-verbs.md#who-started-the-call)). `caller.subject()` is the owner in such a verb. Refuse a call that has no invoker.
- Reserve the paths, because any signed-in user may create an object where none exists, the next marker included. Turn on `RESTACT_POLICY_INHERITANCE` and create `acct` as the owner with `"inherit": true` and `"write": ["owner"]` in its `$policy` (see [Who owns a new object](../concepts/identity-and-authority.md#who-owns-a-new-object)).

A `503`, a `504` or a lost connection can mean that the outcome is unknown, so read the accounts before you send that transfer again. A signed-in client can send an `Idempotency-Key` with each transfer and use the same key when it repeats the call: the host then returns the stored result, or refuses the repeat while it does not know the outcome, instead of paying twice (see [Idempotency](../http-api.md#idempotency)). On the filesystem store, a host that crashes in the middle of a commit can leave some of the writes in place (see [Multi-key commits](../operate/storage.md#multi-key-commits)), so check the accounts after a crash. If the marker that an account's `turn` names is missing, every transfer on that account answers `404` until you create it.

Each transfer also costs one delete and one create for each account, and calls that keep overlapping on one account have to be sent again many times. For a collection, such as the posts of a room, no marker is needed: store each item as its own object, under a name no other call uses, instead of keeping a list in one property.

Two things change at this level. `setAtIf`, `updateAtIf` and `removeAtIf` are refused with `unsupported-consistency` (`501`), because a compare-and-swap commits immediately and cannot join a buffered set, and the host stops advertising `object-cas` and `object-remove-if`. It still advertises `object-update`, because `updateAt` works at this level. Check `consistency` in the [discovery document](../concepts/discovery.md) to see which level a host runs.

## Next steps

- [Compose verbs](composition.md): one verb calling another with the caller's authority.
- [Lifecycle hooks](lifecycle-hooks.md): run a verb when an object is created, changed or deleted.
- [HTTP API](../http-api.md#data-plane-the-noun): every data-plane rule.
- [Authoring reference](../authoring-verbs.md): the object capability from compiled verbs.
