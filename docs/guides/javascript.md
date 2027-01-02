# Write verbs in JavaScript

Upload a JavaScript file and call it over HTTP without a local build step.
The host stores your source and runs it in a shared QuickJS runner with the
same sandbox, limits and capability checks as a compiled verb.

Start with a greeting, then count page views, check who called your verb and
call another verb. See the [authoring reference](../authoring-verbs.md) for
the full list of globals and how they work.

## Prerequisites

- A running restactd with the JavaScript tier enabled. [Install](../start/install.md) shows how to build the runner; a host without it answers `415` to a JavaScript upload.
- `curl`, and a shell. Commands use `localhost:8080`; the `-g` flag stops curl from treating `{id}` as a glob.

Check discovery for the JavaScript media type, text/javascript. The other
languages listed depend on which runners the host has installed.

```sh
curl -s localhost:8080/.well-known/restact | grep -o '"acceptedSourceLanguages":\[[^]]*\]'
```

```text
"acceptedSourceLanguages":["application/wasm","text/javascript","text/x-python"]
```

## A function you can call with GET

A verb is a function or an action. A function has no side effects, is called with `GET`, and its responses can be cached. An action may write data and is called with `POST`. You choose the kind at deploy time.

1. Write the verb. It defines `invoke(input)`, where `input` is the request body or `?input=` value as a string. The bytes are decoded as UTF-8, with each ill-formed sequence replaced by U+FFFD, and a call with no input passes `""`.

   ```js
   // hello.js
   function invoke(input) {
     const name = input.trim() || "world";
     log("greeting " + name);
     return "Hello, " + name + "!";
   }
   ```

2. Deploy it. The `lang` parameter names the source language, and `verb` is the route.

   ```sh
   curl -gX POST -H 'Content-Type: text/javascript' --data-binary @hello.js \
     'localhost:8080/act/modules?verb=greet:hello&kind=function&lang=text/javascript&produces=text/plain'
   ```

   Set `produces=text/plain` because this verb returns a string. The default
   for scripts is `application/json`. Without `produces=text/plain`, a client
   might try to parse the greeting as JSON.

   The host parses the script before it answers. The `201` body lists the imports the verb ended up with and its content hash.

3. Call it.

   ```sh
   curl -g 'localhost:8080/act/greet:hello?input=Ada'
   ```

   ```text
   Hello, Ada!
   ```

   A request body works too: `curl -g -X GET --data-binary 'Grace' localhost:8080/act/greet:hello`.

4. Try the wrong method. The host enforces the function/action split.

   ```sh
   curl -gX POST localhost:8080/act/greet:hello
   ```

   ```json
   {"detail":"verb is a Function; invoke it with GET","restact_code":"method-not-allowed","restact_verb":":hello","status":405,"title":"Method Not Allowed","type":"about:blank"}
   ```

`greet:hello` is a collection verb. You can call it without specifying an
individual object. The script’s return value becomes the response body.
Look in the host’s log for the structured record from `log`, which appears as
`[guest greet:hello log info] greeting Ada`.

## Return structured data

A string passes through unchanged, so it needs `produces=text/plain`. An object, array, number or boolean is serialized with `JSON.stringify` and answers `application/json`, the default for a script verb. `null` and `undefined` give an empty body, and so does a function or a symbol returned on its own. A BigInt or a value with a cycle fails the call `422` `script-error`. The input is always text. A `Uint8Array` or `ArrayBuffer` return value is sent as raw bytes, labelled with the verb's `produces` type, so a verb that returns bytes deploys with its own type (`application/octet-stream` if it has no better one). To accept binary input, use a [Rust verb](rust.md).

Replace the source with the version below. A `PUT …/code` would keep the old
`produces` type. Deploy again with `POST` and omit `produces` to restore the
default, `application/json`.

```js
// hello.js
function invoke(input) {
  const name = input.trim() || "world";
  return { greeting: "Hello, " + name + "!", length: name.length };
}
```

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @hello.js \
  'localhost:8080/act/modules?verb=greet:hello&kind=function&lang=text/javascript'
curl -g 'localhost:8080/act/greet:hello?input=Ada'
```

```json
{"greeting":"Hello, Ada!","length":3}
```

`GET /act/greet:hello/code` with `Accept: text/javascript` returns the stored source. A script that does not parse is refused at upload with `422` and `restact_code: invalid-source`, and the stored version stays as it was:

```sh
curl -gX PUT -H 'Content-Type: text/javascript' --data-binary 'function invoke( {' \
  localhost:8080/act/greet:hello/code
```

```json
{"detail":"Error: invalid property name\n    at verb:1:19\n","restact_code":"invalid-source","restact_verb":":hello","status":422,"title":"Unprocessable Entity","type":"about:blank"}
```

## An action that uses object data

An entity verb is bound to an object: the route `pages/{id}:view` runs against `pages/home`, `pages/about` and any other `pages/<name>`. Inside the script, `obj` reads and writes that object's data.

```js
// view.js
function invoke(input) {
  const n = Number(obj.get("views") ?? 0) + 1;
  obj.set("views", n);
  log("page viewed " + n + " times");
  return { views: n, path: obj.path() };
}
```

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @view.js \
  'localhost:8080/act/modules?verb=pages/%7Bid%7D:view&kind=action&lang=text/javascript'
curl -gX POST localhost:8080/act/pages/home:view
curl -gX POST localhost:8080/act/pages/home:view
curl localhost:8080/act/pages/home
```

```json
{"views":1,"path":"pages/home"}
{"views":2,"path":"pages/home"}
{"views":2}
```

The deploy URL spells `{id}` as `%7Bid%7D` so the query string stays valid. The `-g` flag stops curl from treating braces as a glob in the other commands.

Property values are typed. `obj.get` returns `undefined` when the property is absent or the caller may not read it. If you declare `kind=function`, the host refuses the write: functions may read object data but not change it (`403`, `forbidden-side-effect`).

The runner stores each property as text or JSON.

| JavaScript | Stored as | Read back as |
|---|---|---|
| a string | `text` | the same string (the string `"5"` stays a string) |
| a number, boolean, array or object | `json` (via `JSON.stringify`) | the `JSON.parse`d value |
| `undefined` or `null` | refused: `invalid-input` (`422`); use `obj.remove` | n/a |

For `obj.setAtIf`, `obj.updateAtIf` and `obj.removeAtIf`, `expected` maps the same way, and `null` or `undefined` means "absent". Query rows carry the same typed `properties` and `orderValue`.

The `obj` object has these methods:

| Method | Does |
|---|---|
| `obj.get(name)`, `obj.set(name, value)` | Read or write a property of the bound object. |
| `obj.getAt(path, name)`, `obj.setAt(path, name, value)` | Read or write a property of another object, checked against the caller's permissions. |
| `obj.getManyAt(path, names)` | Read several properties of one object in one call (feature `object-get-many`). The answer is an object without a prototype, with a key for each name in `names` that `getAt` would give a value for. See [Read several properties at once](object-data.md#read-several-properties-at-once). |
| `obj.delete()`, `obj.deleteAt(path)` | Delete the bound object or another object (feature `object-delete`), checked as a data-plane `DELETE` by the principal the verb runs as. `delete` takes no arguments. Throws `not-found`, `forbidden`, `governing-anchor`, or `object-binding` when strict binding would cascade to a verb; a later write to the path throws `conflict`. See [Authoring verbs](../authoring-verbs.md). |
| `obj.removeBytes()`, `obj.removeBytesAt(path)` | Remove the binary value of the bound object or of another object (feature `object-binary-write`), authorized as `set-bytes` is. Succeeds where there is no binary value. |
| `obj.remove(name)`, `obj.removeAt(path, name)` | Remove a property of the bound object or of another object, checked against the caller's permissions like a write. Removing an unset property succeeds. `remove` throws `not-found` when the bound object holds no data, and `removeAt` throws `not-found` when no object is stored at `path`. |
| `obj.removeAtIf(path, name, expected, compare)` | `removeAt` only if the property `compare` (default `name`) equals `expected` (feature `object-remove-if`). Throws `not-found` for an absent object and `precondition-failed` for a differing value. See [Remove a property](object-data.md#remove-a-property). |
| `obj.setAtIf(path, name, value, expected)` | Write only if the current value equals `expected` (`null` means "absent"). Throws `precondition-failed` otherwise, always and without comparing for a caller who may write but not read the property, so bound a retry loop. |
| `obj.updateAt(path, name, value)`, `obj.updateAtIf(path, name, value, expected, compare)` | Write only if an object is stored at `path` (feature `object-update`), and for the second only if the property `compare` (default `name`) equals `expected`. Throws `not-found` for an absent object and `precondition-failed` for a differing value. See [Write only to an object that exists](object-data.md#write-only-to-an-object-that-exists). |
| `obj.shape()`, `obj.shapeAt(path)` | `{properties, children, verbs}` that the caller can see. At most the first 10,000 direct children in path order are examined, readable or not, so the bound counts children the caller cannot read. Use `obj.query` to see them all. |
| `obj.setSubject(name)`, `obj.setSubjectAt(path, name)` | Store the caller's real subject in a property (a `set` of it, same checks; refused for an anonymous caller, and for a caller without the `identity:disclose` scope on a pairwise host). Returns nothing. Feature `object-set-subject`. |
| `obj.path()` | The concrete path the verb was invoked on, for example `pages/home`. |
| `obj.getBytes()`, `obj.getBytesAt(path)` | The binary value of the bound or another object as `{contentType, data}` with `data` a `Uint8Array`, or `undefined` when there is none. |
| `obj.query(options)` | A page of objects under a path prefix (empty or ending in `/`; any other prefix, or one ending in `/` that no object path can begin with, fails the call with `invalid-input`). See [Store and query object data](object-data.md). |
| `obj.querySelect(options)` | `obj.query` whose rows carry only `options.properties`, an array of names that is required and may be empty (feature `verb-object-query-select`). |
| `obj.getManyAt(path, names)`, `obj.getManyAt(path, names, { maxBytes })` | Several properties of one object in one call, as an object without a prototype (feature `object-get-many`). With `maxBytes` it returns `{ properties, tooLarge }` and leaves out each value of more bytes; `query` and `querySelect` take the option too. See [Read a value that may be very large](object-data.md#read-a-value-that-may-be-very-large). In all of these and in `composeLimited`, an option that the function does not have throws `invalid-input`. |

A value over 6 MiB (a quarter of the script heap) throws an error whose message carries `memory-limit`; read it from a [Rust verb](rust.md). A verb can return a `Uint8Array` or `ArrayBuffer` and the response body is those bytes, sent with the type the deployment declares in `produces` (set `application/octet-stream` or the real type, since a script verb otherwise defaults to `application/json`):

```js
function invoke(input) {
  const img = obj.getBytes();
  return img ? img.data : "";
}
```

### What a read sees after a write

`obj.get`, `obj.getAt` and `obj.getManyAt` see writes from the current call. `obj.query`,
`obj.querySelect`, `obj.shape` and `obj.shapeAt` see only committed data. Until a write commits,
a query still filters and sorts on the old value. New objects don’t appear
yet, and objects marked for deletion still do. This keeps page order and
cursors independent of pending writes. Use `get` to read back a pending change.

`obj.setAtIf`, `obj.updateAtIf` and `obj.removeAtIf` compare with committed data too.
After `obj.set("status", "done")`, a comparison on the verb's own object still sees the
old status, although `obj.getAt` shows the new one. Do not set or remove a property and then
compare it in the same call.

On the bound object, the host holds `set`, `remove`, `delete` and `removeBytes`
until the call succeeds. On another object, `setAt`, `updateAt`, `removeAt`, `deleteAt` and
`removeBytesAt` normally commit immediately, so a later `query` can see them.
With `atomic-invocation` or an HTTP verb, the host holds those writes too.

Save this action as finish.js to see how the two reads differ.

```js
function invoke(input) {
  obj.set("status", "done");
  const open = obj.query({ prefix: "chores/", predicate: { key: "status", value: "open" } });
  return {
    get: obj.get("status"),
    open: open.objects.map((row) => row.path),
  };
}
```

```sh
curl -X PUT -H 'Content-Type: application/json' --data '{"status":"open"}' localhost:8080/act/chores/1
curl -X PUT -H 'Content-Type: application/json' --data '{"status":"open"}' localhost:8080/act/chores/2
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @finish.js \
  'localhost:8080/act/modules?verb=chores/%7Bid%7D:finish&kind=action&lang=text/javascript'
curl -X POST localhost:8080/act/chores/1:finish
```

The verb writes `done` and then queries for `open` chores. `obj.get` answers with the new value, and the query still lists `chores/1`:

```json
{"get":"done","open":["chores/1","chores/2"]}
```

The write committed when the call returned, so calling `finish` on `chores/2` afterwards no longer lists `chores/1`:

```sh
curl -X POST localhost:8080/act/chores/2:finish
```

```json
{"get":"done","open":["chores/2"]}
```

## Read the caller

`caller` reports the identity the verb runs under. It grants no authority.
By default, `caller.subject()` is an opaque pairwise identifier, stable for
one user across verbs with the same owner. `caller.claim()` returns `undefined`
except for names the operator lists. `caller.subjectKind()` tells you which
form you have (`"pairwise"` or `"real"`).

To record the real subject, call `obj.setSubject(name)`. On a pairwise host,
callers outside the verb owner’s chain need the `identity:disclose` scope.

```js
function invoke(input) {
  return {
    subject: caller.subject(),
    anonymous: caller.isAnonymous(),
    roles: caller.roles(),
    scopes: caller.scopes(),
    groups: caller.groups(),
    kind: caller.subjectKind(),
  };
}
```

Save the function above as whoami.js and deploy it.

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @whoami.js \
  'localhost:8080/act/modules?verb=util:whoami&kind=function&lang=text/javascript'
```

Call it with `curl localhost:8080/act/util:whoami`. Without authentication, every caller is anonymous. Look for these fields in the result,
`{"anonymous":true,"roles":[],"scopes":[],"groups":[]}`, along with the
host’s identity mode in the kind field. The missing subject is
`undefined`, so `JSON.stringify` leaves it out. On an authenticated host,
use a bearer token for `alice` with `roles: ["editor"]`. Create the `util`
object with a `PUT` and deploy the verb with that token first, then call it.

```sh
curl -g -H "Authorization: Bearer $TOKEN" localhost:8080/act/util:whoami
```

```json
{"subject":"UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs","anonymous":false,"roles":["editor"],"scopes":[],"groups":[],"kind":"pairwise"}
```

[Add authentication](authentication.md) shows how to configure tokens.
[Identity and authority](../concepts/identity-and-authority.md) explains when
a verb runs as the caller and when it runs as the owner.

## Call another verb

`compose(verb, input)` runs another verb and returns its output as a string. `composeLimited` does the same [within a limit you set for that call](composition.md#limit-one-call). Declare every verb you intend to call with `calls=` at deploy time:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return i.toUpperCase(); }' \
  'localhost:8080/act/modules?verb=util:shout&kind=function&lang=text/javascript&produces=text/plain'

curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return compose("util:shout", "hello " + i); }' \
  'localhost:8080/act/modules?verb=util:greetLoud&kind=function&lang=text/javascript&calls=util:shout&produces=text/plain'

curl -g 'localhost:8080/act/util:greetLoud?input=ada'
```

```text
HELLO ADA
```

An undeclared call is refused with `403` and `restact_code: not-declared`. [Compose verbs](composition.md) covers budgets, errors and cycles.

## Handle errors

An error your script does not catch becomes a `422` with `restact_code: script-error`. `detail` is the same sentence for every caller. The error text and the line and column in your script are in `restact_failure`, which you get because you may replace the verb's code:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i) { throw new Error("nope: " + i); }' \
  'localhost:8080/act/modules?verb=js:boom&kind=function&lang=text/javascript'
curl 'localhost:8080/act/js:boom?input=x'
```

```json
{"detail":"a script raised an error that it did not handle","restact_code":"script-error","restact_failure":{"column":49,"line":1,"message":"Error: nope: x","source":{"name":"js:boom"},"stackFrames":[{"column":49,"line":1,"name":"invoke","source":{"name":"js:boom"}}]},"restact_verb":":boom","status":422,"title":"Unprocessable Entity","type":"about:blank"}
```

Columns count UTF-8 bytes from 1. A caller who may not replace the verb gets no `restact_failure`; [Errors](../reference/errors.md#a-failed-verbs-runtime-message) has the rule. A failed lifecycle hook, schedule or subscription firing also writes the text to the host's log. Keep secrets out of error messages.

A failure inside a host capability (a denied write, a failed `setAtIf`, an undeclared `compose`) is also a catchable exception, but it has no `.code` property. The code travels inside the message, between SOH characters (`\u0001`). Use this helper to read it, and rethrow what you do not handle:

```js
function hostCode(e) {
  const m = String((e && e.message) || "");
  return m.startsWith("\u0001restact-host-error\u0001") ? m.split("\u0001")[2] : null;
}
```

If a [declared property’s](../authoring-verbs.md#a-refused-write-of-a-declared-property-ends-the-call) `acl` or `final` rule blocks a write, catching the exception won’t save the call. The host returns the refusal and discards any pending writes.

If an uncaught host error reaches the top of the script, the caller gets the original status, such as `403` for `forbidden`. Throwing a new `Error` in its place keeps the code only if its message carries the tag, and otherwise gives a generic `script-error`. A tag you write yourself cannot claim a code only the host may raise, such as `quota` or `unauthorized`: that is answered `422` `invalid-input`, unless the host itself raised that code earlier in the same request. A tag you write with `script-error`, the code of an uncaught exception, is answered `422` `invalid-input` too. In a composed call, `verb-not-deployed`, and only that code, means nothing is deployed at the route; any other code, `not-found` included, is a refusal. See [Distinguishing host errors](../authoring-verbs.md#distinguishing-host-errors-both-scripting-tiers).

Include the helper above in the same file as this counter. The counter uses
`setAtIf` to write only if the stored value still matches the value it read.
If another request wins the race, the counter tries again, up to five attempts.

```js
function invoke(input) {
  const path = obj.path();
  for (let attempt = 0; attempt < 5; attempt++) {
    const current = obj.getAt(path, "count");
    const next = String(Number(current ?? "0") + 1);
    try {
      obj.setAtIf(path, "count", next, current);
      return { count: Number(next), attempts: attempt + 1 };
    } catch (e) {
      if (hostCode(e) !== "precondition-failed") throw e;
    }
  }
  throw new Error("too much contention");
}
```

Save both functions as inc.js, deploy the action and call it three times.

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @inc.js \
  'localhost:8080/act/modules?verb=counters/%7Bid%7D:inc&kind=action&lang=text/javascript'
curl -X POST localhost:8080/act/counters/home:inc
curl -X POST localhost:8080/act/counters/home:inc
curl -X POST localhost:8080/act/counters/home:inc
```

```json
{"count":1,"attempts":1}
{"count":2,"attempts":1}
{"count":3,"attempts":1}
```

## What the runner provides and what it does not

| Available | Not available |
|---|---|
| Modern ECMAScript (arrow functions, destructuring, template strings, optional chaining), `JSON`, `Math`, `Date`, `Map`, `Set`, `RegExp`, `BigInt`, typed arrays, `Atomics` (`Atomics.wait` throws `TypeError`, since a call cannot block, and there is no `Atomics.waitAsync`), `Uint8Array.fromBase64`, `toBase64`, `fromHex` and `toHex`, iterator helpers, `atob`/`btoa`, `encodeURIComponent`, `performance.now`, `DOMException` | `fetch`, `XMLHttpRequest`, `WebSocket`, sockets, a filesystem, `Request`, `Response`, `FormData`, `Worker`, `WebAssembly` |
| `TextEncoder`, `TextDecoder`, `crypto`, `structuredClone`, `URL`, `URLSearchParams`, `self`, `navigator.userAgent` and `reportError`, with the limits [below](#web-platform-globals) | `setTimeout`, `setInterval`, `setImmediate`, `require`, ES `import`, `Buffer`, `process`, `Intl`, `Temporal`, streams, `localStorage`, `indexedDB`; the rest are [listed below](#left-out-on-purpose) with a reason each |
| `log` and `console.log`, `info`, `debug`, `warn` and `error` (below), `apiRoot`, `compose`, `composeLimited`, `obj`, `caller`, `publish(topic, name, data)` (events, when the verb is deployed with `event=allow` and the topic's [publish list](../http-api.md#who-may-publish-to-a-topic) admits it), `publishEphemeral(topic, name, data)` (the same for [open streams only](../http-api.md#events-for-open-streams-only)), `llm.complete(request)` (messages take the role `"user"` or `"assistant"`, and the host refuses any other; only when the host has an llm connector configured, and not in a function) | Other `console` methods (`table`, `group`, `time`, `assert`, `trace` and the rest) |
| Promises: an `async` entry point, `.then`, `await` and `queueMicrotask` | Waiting on anything outside the call: a promise that never settles ends the call `422` `script-error` |

### Web platform globals

These are plain computation inside the call. None of them reaches the host, the network or storage, and none needs a grant. Detect them the way you would in a browser, with `typeof URL === "function"`: a missing name is a `ReferenceError`, answered `422` `script-error`. A verb keeps the runner it was deployed with, so deploy it again after a runner upgrade to get new names.

| Global | What it does, and where it differs from a browser |
|---|---|
| `TextEncoder` | `encode` and `encodeInto`, UTF-8 only. A lone surrogate becomes U+FFFD. |
| `TextDecoder` | UTF-8 only: the label `utf-8` and the other WHATWG labels for UTF-8, any other label throws `RangeError`. `fatal`, `ignoreBOM` and `stream` work. Accepts any `ArrayBuffer` or view, so it reads what `obj.getBytes()` returns. |
| `crypto` | `getRandomValues(view)` for integer views up to 65,536 bytes (a longer one throws `QuotaExceededError`) and `randomUUID()`, from the host's secure random source, not from `Math.random`. There is no `crypto.subtle`: a library that hashes or signs through it fails, so bundle a pure-JavaScript implementation or call a verb. |
| `structuredClone(value)` | Plain objects, arrays, `Map`, `Set`, `Date`, `RegExp`, errors, wrapper primitives, `ArrayBuffer`, typed arrays and `DataView`, with cycles and shared references kept. A function, symbol, `Proxy`, `Promise`, `WeakMap` or `SharedArrayBuffer` throws `DataCloneError`. A non-empty `transfer` list throws too: nothing in one call has another realm to transfer to. |
| `URL`, `URLSearchParams` | The WHATWG interfaces, including `URL.canParse` and `URL.parse`. A URL input may be at most 16 KiB of UTF-8 (16,384 bytes, a lone surrogate counting three): a longer one throws `TypeError` ("The URL is too long"), whether it is the constructor's input or base, an `href` or any other setter's value (the URL is left as it was). So does a `searchParams` change that would make the URL's query longer than that, or a change or setter that could take the URL past 53,248 bytes. `URL.canParse` answers `false` and `URL.parse` `null` for such an input, and a malformed one throws `TypeError` ("Invalid URL"). An `href` can be longer than the input limit, because percent-encoding makes a character up to nine bytes, and `new URL` then refuses it. A parse costs about 150 fuel a character (2.4M for 16,384 ASCII characters) and up to about 450 for characters that percent-encode to six bytes (3.7M for 8,192 of them), or 660 for nine (3.6M for 5,461 of them); the dearest input a search found, a 16 KiB user name of control characters, costs 7.1M. A host name with non-ASCII characters throws `TypeError`; write it in its `xn--` form. A special-scheme (`http`, `https`, `ws`, `wss`, `ftp`, `file`) host longer than 255 characters once percent-escapes are decoded, or with an `xn--` label longer than 63, throws the same `TypeError` ("The URL is too long"), as a `host` or `hostname` setter does. A `blob:` URL's `origin` is `"null"` when its inner URL is over these limits, and when it is not an `http`, `https` or `file` URL. There is no `createObjectURL`. |
| `self` | The global object, as in a worker. Libraries use it to find the global. |
| `navigator.userAgent` | The string `"restactd"`. Libraries read it to detect the runtime. |
| `reportError(e)` | Writes `e` as `console.error` does. It dispatches no event. |

`crypto.getRandomValues`, `crypto.randomUUID`, `Date.now` and `Math.random` give a different answer on each call, so a function that uses one is not deterministic between calls.

### Left out on purpose

Each of these either needs an event loop or an I/O source a call does not have, or has no use inside one synchronous call. Where a library needs one, bundle a pure-JavaScript equivalent.

| Name | Why it is not there |
|---|---|
| `fetch`, `Request`, `Response`, `XMLHttpRequest`, `WebSocket`, `EventSource`, `BroadcastChannel`, `Worker` | Network I/O and concurrency are capabilities the host grants. Outbound calls are mediated by the host ([egress](egress.md)); another verb is reached with `compose`. |
| `setTimeout`, `setInterval`, `setImmediate` | There is no event loop, and the host's deadline owns wall-clock time. |
| `EventTarget`, `Event`, `CustomEvent` | A single synchronous call has no event source. A library that extends `EventTarget` can bundle `event-target-shim`. |
| `AbortController`, `AbortSignal` | They cancel I/O or timers, and nothing in a call can be cancelled from outside. |
| `Headers` | It exists to carry fetch headers. An HTTP verb reads and sets headers through `request` and `response`. |
| `Blob`, `File`, `FormData` | They have no consumer without fetch or streams. `Uint8Array` and `TextEncoder` cover byte work, and multipart parsing belongs to an HTTP verb. |
| `ReadableStream`, `WritableStream`, `TransformStream`, `TextEncoderStream`, `TextDecoderStream`, `CompressionStream`, `DecompressionStream` | Streams need an event loop and backpressure. A native inflater is a decompression-bomb surface; bundle `fflate` if you need one. |
| `MessageChannel`, `MessagePort`, `MessageEvent`, `ErrorEvent`, `onerror`, `onunhandledrejection` | There is no other realm to message and no global event. An unhandled rejection ends the call `422`. |
| `performance.mark`, `performance.measure`, `PerformanceObserver` | A timeline nothing reads. `performance.now()` works. |
| `console.table`, `group`, `time`, `assert`, `trace`, `dir`, `count` | They format for an interactive console. Use `log` and the five level methods. |
| `crypto.subtle`, `CryptoKey`, `SubtleCrypto` | Left out by decision; see [`crypto`](#web-platform-globals) above. |
| `URLPattern` | A large pattern compiler, and routing is the host's job. |
| `WebAssembly` | The runner holds no second execution engine. Deploy the wasm as its own verb and `compose` it. |
| `Intl`, `Temporal` | Locale and time-zone data run to megabytes. Format with `toISOString` or a bundled formatter. |
| `Buffer`, `process`, `global`, `require` | Node APIs. `process.env` would expose the host's environment, and defining `process` or `global` flips libraries into their Node paths. Use `Uint8Array`, `TextEncoder`, `atob`, `globalThis` and `self`. There is no module loader; `restact deploy --lib` concatenates shared source ahead of a verb. |
| `localStorage`, `sessionStorage`, `indexedDB`, `caches` | Storage is the `obj` capability. |

`log(...)` and the `console` methods write one line to the host log: `log`, `console.log` and `console.info` at info level, and `console.debug`, `console.warn` and `console.error` at their own levels. Each takes any number of values, joined with a space. A string is written as itself, an `Error` as its name, message and stack, a function as `[Function: name]`, a symbol as `Symbol(description)`, any other object or array as its JSON, and anything else as `String(value)`. Formatting can run the verb's own code (a `toJSON`, a getter), so a value it cannot format, such as an object with a cycle or a BigInt inside it, a `toJSON` that throws, or a string argument with a lone surrogate, throws at the call, and nothing is written. The runner passes on at most the first 64 KiB of a line. The host drops a whole line longer than `RESTACT_GUEST_LOG_MAX_BYTES` (4096 bytes by default, counting its `[guest <route> log <level>]` prefix and after control characters are escaped, so each newline of a stack costs 4 bytes) and limits how many lines a tenant writes; a dropped line is counted, not written.

Queued promise jobs run to completion inside the call, under the same compute, memory and wall-clock limits. An `async` `invoke` or `handle` answers its resolved value, and a rejection ends the call like a throw. If the entry point throws, no queued job runs. A promise rejected with no handler by the time the queue is empty, a job that throws, and an entry promise that never settles each end the call `422` `script-error`. A rejection handled before the queue empties is no failure. Work the script's top level queues runs before the entry point is called, and a rejection from it must be handled by the time that queue is empty, or the call fails, even if the entry point would have handled it later. Work queued while the runner reads the answer (a `toJSON` or a getter on the returned value) runs before the call answers, and the bytes already read stay the answer. A `FinalizationRegistry` cleanup callback runs as an ordinary job when the collector queued it; when is the engine's choice, so do not depend on it.

Every invocation runs under per-request limits, which discovery reports under `defaultCapabilities`: 200 million compute units, 2 seconds of wall-clock time and 32 MiB of memory by default. The runner also caps its own heap at 24 MiB and declares a 160 MiB linear-memory maximum, so a `mem_mb` above 160 has no further effect for a JavaScript verb.

- A script that runs out of compute is stopped with `429` and `restact_code: cpu-budget`. A tight `while (true) {}` hits this in a fraction of a second.
- A script that allocates past the heap cap fails with `507` and `restact_code: memory-limit`, whether or not the heap was lowered for the call. The engine ends the call at the first refused allocation and it cannot be caught, so a script that catches or absorbs the failure and returns normally gets `507` too, and a call whose heap sits within a few allocations of the cap can get it without having failed in the script. A host global such as `obj` or `console` is built when the script first uses it, so with the heap almost full that first use can end the call this way. An `InternalError` (`string too long`, or one a script constructs) is uncatchable too: no `catch` runs, and the call ends `422` wherever it is raised, inside a `Promise` executor included; only a refused heap allocation turns a returned value into `507`. Raising `mem_mb` does not raise the 24 MiB heap.
- A script that recurses past the runner's 192 KiB stack also ends with `507` and `restact_code: memory-limit`, with the detail `script stack limit exceeded`. That is about 680 plain frames, about 600 through a getter and about 200 through `Array.prototype.map`. The overflow cannot be caught: no `catch` or `finally` runs, and a builtin that would swallow an error, such as a `Promise` executor, does not let the call return, so the call still ends with `memory-limit`. A script's own `throw new RangeError(...)` with the same message is an ordinary error. If a verb needs more depth, make it iterate. A source nested deeply enough to overflow the parser is refused at deploy with `422` (`restact_code: invalid-source`); the detail depends on whether the engine's check or the host's stack stopped the parse. Very deep nesting inside a native parser, such as `JSON.parse` of thousands of levels, can exhaust the host's stack first; the answer is still `507` `memory-limit`.
- Wall-clock overruns are `504`; memory overruns at the sandbox level are `507`.

Source is parsed on every invocation, out of the run fuel, so keep hot scripts small and give a large source a higher `?fuel=` (a deploy over 163,840 bytes without one warns; see [Capabilities and budgets](../concepts/capabilities-and-budgets.md#metering)). The runner is a single trusted component shared by every JavaScript verb; what a script can reach is decided by the host's grants, ACLs and policy, not by the script.

## Editor completion and type checks

The runner installs `obj`, `caller`, `log`, `apiRoot`, `compose`, `composeLimited`, `publish`, `publishEphemeral`, `llm` and `console` as globals, so an editor reports them as undefined. [`sdk/js/restact.d.ts`](../../sdk/js/restact.d.ts) declares them. Copy it next to your verb and add `/// <reference path="restact.d.ts" />`, or list it in `tsconfig.json` with `checkJs` on. A release carries it too: `share/restactd/types/js/restact.d.ts` in the `restactd` archives (and at `/usr/local/share/restactd/types/js/` in the images), `share/restact/types/js/` in the `restact` client archive. [`sdk/README.md`](../../sdk/README.md#editor-types-for-javascript-and-python-verbs) has the config.

The file declares what the runner exposes through the host. [`sdk/js/restact-web.d.ts`](../../sdk/js/restact-web.d.ts) declares the web globals above, plus `atob`, `btoa`, `performance` and `DOMException`, and is added the same way. `queueMicrotask` exists in the engine too and its callbacks run inside the call.

## Next steps

- [Store and query object data](object-data.md): conditional writes, collections, `obj.query`.
- [Compose verbs](composition.md): shared budgets and run-as-caller through a call chain.
- [Write verbs in Python](python.md): the same model with a different runner.
- [Authoring reference](../authoring-verbs.md): every global, the world model and the compiled-verb path.
