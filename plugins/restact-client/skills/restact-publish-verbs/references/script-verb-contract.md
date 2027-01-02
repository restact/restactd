# The script-verb contract (JavaScript & Python tiers)

A script verb is ONE file defining a single entry point. It is stored as source
and *interpreted* server-side (QuickJS for `text/javascript`, monty for
`text/x-python`) inside the same sandbox, limits, and capability gates as any
wasm verb. Upload the source as one file, without a build step or module imports.

```js
// JavaScript: function invoke(input)
function invoke(input) {
  const n = Number(obj.get("views") ?? 0) + 1;
  obj.set("views", n);
  return { views: n };            // objects/arrays are JSON-stringified
}
```

```python
# Python: def invoke(input)
def invoke(input):
    v = obj.get("count")
    n = (v if isinstance(v, int) else 0) + 1
    obj.set("count", n)
    return {"count": n}           # dict/list/number are JSON-serialized
```

## HTTP verbs: `handle(input)` (feature `verb-http-handler`)

Deployed with `http=true`, a script defines `handle(input)` instead of
`invoke` and returns the response; without `http=true` `handle` is never called. A JavaScript `handle` that is not a function counts as not defined, so `invoke` runs; Python calls whatever `handle` is bound to. In JavaScript both may be `async`: queued promise work (`.then`, `await`, `queueMicrotask`) runs to completion inside the call, and an `async` entry answers its resolved value. An unhandled rejection, a job that throws, or an entry promise that never settles ends the call `422` `script-error`; an entry that throws runs no job. A tagged error keeps its own code there: a rejection reason or a job's error that carries a code answers with that code, as it does when the entry throws it. Jobs the top level queued run before the entry is called (a rejection from them must be handled by then, or the call fails), and jobs queued while the answer is read (`toJSON`, a getter) run before the call answers. A `FinalizationRegistry` callback runs as an ordinary job, at a time the engine chooses. Python entry points are synchronous: a top-level `async def invoke` with no `handle` (or `async def handle` with no `invoke`) is refused at upload (`422` `invalid-source`), and an entry that returns a coroutine or `asyncio.gather(...)` fails the call `422` `script-error`; use `asyncio.run(...)` inside a plain `def`.

```js
function handle(input) {
  if (input === "") return { status: 422, headers: { "content-type": "text/plain" }, body: "send the text" };
  const n = Number(obj.get("count") || 0) + 1;
  obj.set("count", n);
  obj.setAt("demo/notes/" + n, "text", input);          // the new resource is a child object
  const lang = request.header("accept-language");        // null when the request has none
  return { status: 201, headers: { location: "/act/demo/notes/" + n, "content-type": "text/plain" },
           body: lang === null ? "created" : "created (" + lang + ")" };
}
// A signed webhook receiver is the same shape plus verify=<scheme> and verify_secret=<ref> (references/verifiers.md):
// it derives a work-item key from signed payload fields, writes the item and answers 202; a schedule drains the items.
// deploy: an action on `demo` with http=true, request_headers=accept-language, http_produces=text/plain
```

| Member | Meaning |
|---|---|
| `status` | integer; absent keeps what `response.setStatus(n)` set |
| `headers` | names to strings: `content-type` goes to the content-type setter, others to `setHeader` (only `Content-Disposition`, `Cache-Control` (a function only: `no-store`, `must-revalidate`), `Content-Language`, `Location`; at most 8192 bytes together) |
| `body` | what `invoke` may return |

Python: `response.set_status/set_header/set_content_type`, `request.method()`, `request.header(name)`, `request.query(name)`, `request.query_all(name)`.
`Location` may also be a relative reference (feature `verb-relative-location`): resolved against the request URL (the route, no query, in a composed/hook/accessor/facet frame) and sent as the resolved path (`orders/17` from `/act/orders:place` is sent `/act/orders/17`); a first segment holding `:` needs `./` (`./orders:view`); a result that leaves the origin or begins `//` is refused; the value is at most 2048 bytes.
Without `http=true` any call of `request` or `response`, `method()` included, ends the call `500 trap`. A verb that composes such a verb receives `trap` from `compose` and may catch it; the trap ends only the callee.
Any other key (e.g. `statusCode`, or a JS symbol key), a refused status or header, or an undeclared content type is
`500 invalid-verb-response` (the detail names the rule, never your value), unless the call then traps, runs
out of CPU or memory, or does not catch a `cpu-budget` or `memory-limit` error, which answers as that does.
A function may answer
`200 204 400 403 404 409 410 415 422` (and `302` with a `redirects` grant); an action also `201 202` (and
`303`). `401`, `429`, `5xx` are the host's. `Location` only with `201`/`302`/`303`. A status of `400` or more
discards the verb's writes, hooks and events; the body is still sent. `request.query(name)`/`request.queryAll(name)` (Python `query_all`) read only the parameters declared in `request_query` (first value or null / every value in order; undeclared = `invalid-input`). `request.header` reads only the names
declared in `request_headers`. An accessor's `request_query` also decides which query names a bare-object request may carry (a `:list` that pages declares `pageSize,pageToken`). An HTTP verb composes functions only and cannot call `set-at-if`, `update-at-if` or `remove-at-if`.

## Text in, and the object-value trap

- `input` is a **string** (the raw request body / `?input=`, UTF-8 decoded, ill-formed
  bytes as U+FFFD; `""` when there is none).
  If the caller sent JSON, **you must parse it** (`JSON.parse(input)` /
  a manual parse in Python).
- The return value becomes the body: a string passes through, so a verb that
  returns text sets `produces=text/plain` (a script verb answers
  `application/json` unless it declares another type);
  object/array/dict/number/boolean are JSON-serialized; `null`/`None` → empty body
  (in JS so is a function or symbol; a BigInt or cycle is `script-error`);
  a JS `Uint8Array`/`ArrayBuffer` or Python `bytes` is sent as raw bytes
  under the verb's `produces` type, so a verb that returns bytes sets its own
  (`application/octet-stream` if it has no better one).
- **Object property values are typed** (feature `typed-values`). `obj.get("count")`
  returns the stored value parsed (`3`, `true`, a list/dict, or a string), and
  `obj.set("count", 3)` stores a number. JS `undefined`/`null` and Python `None`
  as a value are refused (`invalid-input`; use `obj.remove`). A path, property name or string holding U+0000, or a path over 1024 bytes, is `invalid-input` too, and so is a write that would create an object with more than 32 path segments, or at a path that holds a control, format or blank character or a segment with a space at its edge. Numbers are I-JSON
  (finite, whole numbers within ±(2^53−1)); put bigger values in strings.
  A property written as a string (`"3"`) reads back as a string, so check the
  type when a client may have written it (the editor stubs type a value as
  `RestactValue` in `restact.d.ts` and `PropertyValue` in `restact.pyi`, so `tsc --checkJs` and
  Pyright ask for that narrowing before arithmetic; a `restact` release archive carries the stubs
  under `share/restact/types/`). `setAtIf`/`set_at_if`, `updateAtIf`/`update_at_if` and `removeAtIf`/`remove_at_if` `expected`
  matches the stored form (text vs JSON never match across kinds); `null`/`None`
  expected means absent. A Python tuple, set, bytes, date, class instance or
  non-str-key dict passed to `obj.set`/`set_at`/`set_at_if`/`update_at`/`update_at_if` is refused with
  `invalid-input`. **Redeploy every stored script verb after upgrading to
  this release** (an old runner blob answers `500 verb-unlinkable`).
- Request input is UTF-8 text (binary input is not preserved). A script can read a stored
  binary value up to 6 MiB (`obj.getBytes()` / `obj.get_bytes()`); for larger values or heavy
  transforms, author the verb in Rust/wasm. Script verbs cannot write a binary value; a compiled verb
  can (`set-bytes` / `set-bytes-at`, feature `object-binary-write`); they can remove one (`removeBytes` / `removeBytesAt`).
- A thrown error that carries the host-error tag by hand is not the host's: a code the host reserves
  (`unauthorized`, `quota`, `cpu-budget`, ...) other than `forbidden`, `not-found`, `conflict` and
  `invalid-input` answers `invalid-input` naming it, and so does `script-error`, the code of an
  uncaught exception. A tag whose code has no `U+0001` after it is no tag, and answers `script-error`. Only an error the host raised in this request
  (rethrown as caught) keeps its code and status.

## Capability globals

The shared runner imports the host interfaces. Check each script's discovery
entry for its effective grants. A script still needs a declared call target
for composition and permission under the relevant policies and property ACLs.

By default the script acts as its caller. With `runs_as=owner`, the host checks
the caller's execute permission first, then uses the verb owner's subject
without roles, scopes, groups or claims.
An operator who sets `RESTACT_TRUSTED_AUTHORS` limits whose code acts as its caller:
if you are not listed, other signed-in callers get `403` and your deploy warns you.
Deploy with `runs_as=owner`, or without `object`, `compose`, `event` and `llm`.

| JavaScript | Python | Bridges to | Notes |
|---|---|---|---|
| `log(...)` / `console.log`/`info`/`debug`/`warn`/`error` | `log(msg)` | `host.log` | JS: any values, joined with a space (objects as JSON), at the method's level; the host drops a line over 4096 bytes |
| `apiRoot()` | `api_root()` | `host.api-root` | the API root's path as a client reaches it (`/act` on restactd, `/restact/act` on a server mounted at `/restact`), in every verb, `http=true` or not. Start a link you write with it, `apiRoot() + "/orders/17"`; never pass it to `obj` or `compose`. Feature `host-api-root` (`requires=host-api-root` if the verb needs it) |
| `compose(verb, input?)` | `compose(verb, input)` | `compose.invoke` | returns the callee's output string; throws/raises on error; edge must be in `?calls=`. An undeployed target throws code `verb-not-deployed` (read it with `hostCode(e)`/`host_code(e)`); only that code means absent, every other failure is a refusal |
| `composeLimited(verb, input, {fuel?, wallMs?})` | `compose_limited(verb, input="", fuel=None, wall_ms=None)` | `compose.invoke-limited` | `compose` with a limit on this call: at least one, none zero, else `invalid-input`. `call-limit` when the call passes one, seen only by this verb (passed on it becomes `cpu-budget` or `timeout`); what the callee committed stays. Set the time limit as well as fuel for a verb you do not trust. Feature `composition-limits` |
| `obj.get(name)` | `obj.get(name)` | `object.get` | `undefined`/`None` = absent OR read-denied; sees this call's own writes, as `getAt` does, including an inherited value after a write to or delete of its holder, and a successful `setAtIf` or `updateAtIf`, or a `removeAtIf` that removes, on `path()`; past 32 MiB parsed of inherited values the verb still runs, each get resolves its value when asked and repeated gets may see a concurrent write; a `runs_as=owner` verb, a verb it composes, a hook or a firing reads an inherited value each time it asks; where the object's readers come from an object above it, a property that changed between the load and the first allowed `get` is read from the store from then on, and so is every property of an object absent at the start that another call stored before the first `get`; once this call wrote to the object, any change found when the call compares sends every name the call did not write to the store; a value read from the store is judged by the stored object with this call's own writes on it, for as long as the stored object would accept them |
| `obj.set(name, value)` | `obj.set(name, value)` | `object.set` | throws/raises at the call on ACL denial (`forbidden`), a set `final` property (a refusal by a declared property's `acl` or `final` ends the call even when caught: see below), `object-too-large` over the property's declared `maxBytes` (catchable; so is every other write function's), any write under the host's connector prefix (`connector-birth-ungoverned`), or a refused creation (anchor `create` or `write` list, governed-creation gate, `object-too-large` over a per-object cap, then `quota` at the object limit, then `ancestor-claim`); an existing object the caller may not read gives what an absent one would: the creation refusal, else `not-found` |
| `obj.getAt(path, name)` | `obj.get_at(path, name)` | `object.get-at` | another object's property (note camelCase vs snake_case); an inherited value over the one-read bound ends the call with `507` `memory-limit` |
| `obj.setAt(path, name, value)` | `obj.set_at(path, name, value)` | `object.set-at` | cross-object write using the script's effective permissions; no verb changes a list of names that the object's own `$policy` names with `prop:` in any of its lists (`forbidden`, `set`/`remove` included) |
| `obj.delete()` / `obj.deleteAt(path)` | `obj.delete()` / `obj.delete_at(path)` | `object.delete` / `delete-at` | delete an object (feature `object-delete`), authorized as a data-plane `DELETE` by the runs-as principal; `delete` takes no arguments; `not-found`, `forbidden`, `governing-anchor`; under strict binding `object-binding` when a verb is anchored there (a verb never removes a verb); a later write to the path throws `conflict` (`updateAt`/`updateAtIf`: `not-found`); a commit that refuses a write held with it deletes nothing |
| `obj.removeBytes()` / `obj.removeBytesAt(path)` | `obj.remove_bytes()` / `obj.remove_bytes_at(path)` | `object.remove-bytes` / `remove-bytes-at` | remove the binary value only (feature `object-binary-write`); succeeds where none is stored |
| `obj.remove(name)` / `obj.removeAt(path, name)` | `obj.remove(name)` / `obj.remove_at(path, name)` | `object.remove` / `remove-at` | remove a property, authorized as the matching write; unset = success; throws/raises `property-final` for a set `final` property; `removeAt`/`remove_at` throws `not-found` with no object at `path`; held removals past 1,024 distinct names (or 1 MiB of names) of one object in a call throw `object-too-large` |
| `obj.removeAtIf(path, name, expected, compare?)` | `obj.remove_at_if(path, name, expected=None, compare=None)` | `object.remove-at-if` | `removeAt` only if the property `compare` (default `name`) is `expected` (`null`/`None` = not set), else `precondition-failed` (always, uncompared, for a property the caller may not read); `not-found` for an absent object; comparison met and `name` unset = success, nothing changes; commits at the call, `unsupported-consistency` under `atomic-invocation` and in an HTTP verb (feature `object-remove-if`) |
| `obj.getBytes()` / `obj.getBytesAt(p)` | `obj.get_bytes()` / `obj.get_bytes_at(p)` | `object.get-bytes` | `{contentType, data: Uint8Array}` / `(content_type, data)` or `undefined`/`None`; over 6 MiB raises `memory-limit` |
| `obj.setAtIf(path, name, value, expected)` | `obj.set_at_if(path, name, value, expected=None)` | `object.set-at-if` | compare-and-swap on committed data (a `set` or `remove` this call still holds is not seen, though `getAt` shows it; same for `updateAtIf` and `removeAtIf`); `expected` null/`None` = iff absent; throws/raises `precondition-failed` when stale (always, uncompared, for a caller who may write but not read the property: bound retries); `unavailable` when the property is not stored on the object and its declaration changes during the comparison |
| `obj.updateAt(path, name, value)` / `obj.updateAtIf(path, name, value, expected, compare?)` | `obj.update_at(path, name, value)` / `obj.update_at_if(path, name, value, expected=None, compare=None)` | `object.update-at` / `update-at-if` | writes that never create (feature `object-update`): `not-found` for an absent object, and for the second `precondition-failed` when the property `compare` (default `name`) is not `expected` (`null`/`None` = not set; always, uncompared, for a property the caller may not read: bound retries); `updateAt` on the verb's own object, and on every path under `atomic-invocation` or in an HTTP verb, is held and fails `conflict` at the commit if the object is gone; `updateAtIf` commits at the call and is `unsupported-consistency` under `atomic-invocation` and in an HTTP verb; a `null`/`None` value is `invalid-input` |
| `obj.path()` | `obj.path()` | `object.path` | concrete path of the bound object, `null`/`None` when unbound (called at `/act/:name`); such a call has no object, so `set`/`remove` throw `forbidden` except for a `shared`-scoped name |
| `obj.query({prefix, orderBy, descending, predicate, limit, cursor, maxBytes})` | `obj.query(prefix=, order_by=, descending=, predicate=, limit=, cursor=, max_bytes=)` | `object.query` | one ACL-filtered page: `objects[]` of `{path, properties, orderValue}` (Python: `.path`, `.properties`, `.order_value`) and `cursor` (null/`None` when done; pass it back as-is; a page shorter than `limit`, even empty, can still have one); `prefix` is empty or ends in `/` and could begin an object path, any other fails the call with `invalid-input`; feature `verb-object-query`; an `orderBy` property whose read access depends on the row needs the whole prefix, so past 10,000 rows it fails `unsupported-feature` (narrow the prefix); reads committed state, not writes this call still holds; in JavaScript a member that an options object does not have is `invalid-input`, here and in `querySelect`, `getManyAt`, `composeLimited` and `llm.complete` (Python's `llm.complete` too) |
| `obj.querySelect({properties, ...})` | `obj.query_select(prefix, properties, ...)` | `object.query-select` | `query` whose rows carry only the named properties; `properties` is required and may be empty; Python's `prefix` must be given, `None` = the whole store; unset or unreadable names are left out; over 1024 names `invalid-input`; feature `verb-object-query-select` |
| `obj.getManyAt(path, names, {maxBytes}?)` | `obj.get_many_at(path, names, max_bytes=)` | `object.get-many-at` | several properties of one object in one call, a key for each name `getAt` would give a value for (unset, unreadable or reserved names left out); the object's own values are of one version; over 2048 names `invalid-input` (`422`); inherited and `shared` values over 32 MiB together `memory-limit`; feature `object-get-many`. With `maxBytes` it returns `{properties, tooLarge}` (Python `.properties`, `.too_large`) and a value of more bytes is left out and named. `query` and `querySelect` take `maxBytes` too, and rows then have `tooLarge`. Set it whenever others may write what the verb reads: one large value otherwise ends the call with `429` `cpu-budget`, which a script cannot catch. `null`/`None` is refused |
| `llm.complete(req)` | `llm.complete(req)` | `llm.complete` | one dict; needs the `llm` grant (deploy with `llm=allow`), not in a `function`; `maxOutputTokens` (JS) is `max_output_tokens` (Python) |
| `obj.shape()` / `obj.shapeAt(p)` | `obj.shape()` / `obj.shape_at(p)` | `object.shape` | `{properties, children, verbs}`; examines at most the first 10,000 children in path order, readable or not; use query to see all; reads committed state, not writes this call still holds |
| `caller.subject()` | `caller.subject()` | `identity.subject` | Anonymous callers have no subject (`undefined` in JavaScript, `None` in Python). By default the server returns an opaque, pairwise ID. It stays the same across verbs owned by one account and differs across owners (ADR-0173). |
| `caller.subjectKind()` | `caller.subject_kind()` | `identity.subject-kind` | `"pairwise"` or `"real"` (feature `identity-subject-kind`) |
| `obj.setSubject(name)` / `obj.setSubjectAt(path, name)` | `obj.set_subject(name)` / `obj.set_subject_at(path, name)` | `object.set-subject`/`set-subject-at` | stores the caller's REAL subject in a property (a `set` of it); feature `object-set-subject`; anonymous caller refused; on a pairwise host the caller's token needs scope `identity:disclose` (never a delegated one; a frame on a chain rooted in its verb's owner, such as `runs_as=owner`, a hook, or the owner's own verb called by the owner, is exempt, delegated or not; on OIDC the IdP must issue the scope) |
| `caller.isAnonymous()` | `caller.is_anonymous()` | `identity.is-anonymous` | |
| `caller.roles()` / `caller.scopes()` | `caller.roles()` / `caller.scopes()` | `identity.roles/scopes` | arrays/lists |
| `caller.groups()` | `caller.groups()` | `identity.groups` | feature `caller-groups` |
| `caller.claim(name)` | `caller.claim(name)` | `identity.claim` | Returns a scalar claim as a string. A missing or withheld claim returns `undefined` in JavaScript or `None` in Python. Unless the host discloses real identities, only claims listed in `RESTACT_IDENTITY_CLAIMS` are visible. |
| `caller.invoker()` | `caller.invoker()` | `identity.invoker` | feature `identity-invoker`: the original caller under `runs_as=owner`; `undefined`/`None` only when nobody is signed in. Ends the verb with `403` (not catchable, so ask before you write) unless it was deployed with `?invoker=1`, and below another owner's `runs_as=owner` verb unless `invokerVia` in this verb's policy lists that owner |
| `caller.actor()` | `caller.actor()` | `identity.actor` | With delegation, returns `delegated` or the real actor ID if the host discloses it. Without delegation, returns `undefined` in JavaScript or `None` in Python. This ambient capability uses the `identity-actor` feature. |

**`publish(topic, name, data)`** (`event.publish`; action only, deploy with `event=allow`). The topic is an object path. The object's `$policy.publish` list, else the host default (the owner and the owner's code), must admit the publish: `forbidden`; a caller who may not read the topic can get `not-found`. Create the object first. A verb that publishes a topic and payload from its input is open to anyone who may run it.

**`publishEphemeral` / `publish_ephemeral(topic, name, data)`** (`event.publish-ephemeral`, feature `ephemeral-events`). Same grant, checks and errors as `publish`, for streams open now with `?ephemeral=1`: never stored, no replay, no subscription, `data` at most 4096 bytes stamped. Success does not mean anyone received it.

**Web platform subset (JavaScript only).** Pure computation, no grant, no host import: `TextEncoder`/`TextDecoder` (UTF-8 only; other labels throw `RangeError`), `crypto.getRandomValues` and `crypto.randomUUID` (host secure random; **no `crypto.subtle`**), `structuredClone` (no `transfer`, no `SharedArrayBuffer`; functions, symbols and proxies throw `DataCloneError`), `URL` and `URLSearchParams` (non-ASCII host names throw `TypeError`, use `xn--`; very long input is refused), `self`, `navigator.userAgent` (`"restactd"`) and `reportError`. Feature-detect with `typeof X === "function"`: a verb deployed before the runner gained a name keeps its old runner until you redeploy it, and a missing name is a `ReferenceError` (`422`). Random draws and clocks make a function's answer vary between calls.

**Not available:** `fetch`, `Request`/`Response`/`Headers`, `XMLHttpRequest`, `WebSocket`, `Worker`, `setTimeout`/`setInterval`/`setImmediate` (no event loop), `EventTarget`/`Event`, `AbortController`, `Blob`/`File`/`FormData`, streams, `Intl`, `Temporal`, `Buffer`, `process`, `WebAssembly`, `localStorage`/`indexedDB`, `performance.mark`/`measure`, and the `console` methods beyond `log`/`info`/`debug`/`warn`/`error`. Use `Uint8Array`, `TextEncoder`, `atob` and `globalThis` where a library wants `Buffer` or `global`. Reasons: the JavaScript guide, "What the runner provides" (docs/guides/javascript.md).

## No module system → concatenate

There is no `import`/`require`. Shared helpers live in a lib file that you
**concatenate ahead of each verb's source at deploy time** —
`restact deploy --verb 'rooms/{id}:look' --kind function --lib _lib.js verbs/look.js` does exactly this
(each `--lib`, in the order given, is followed by one newline, then the source) (the pattern
scales to dozens of verbs sharing one helper file).

## Errors

- **Deploy time**: the source is parse-checked; a syntax error is rejected
  `422` (`restact_code: invalid-source`) with the engine's message + line —
  you never get a `201` that fails at first invoke.
- **Invoke time**: an uncaught exception is `422` `script-error` with a fixed
  `detail`. The message and source position are in the `restact_failure` member,
  sent only to a caller who may replace the verb's code (that is your debugging
  channel). Never put secrets in error messages: the host log keeps those of failed hooks and firings.
- A JS verb that exhausts the runner's 24 MiB heap answers `507` `memory-limit`
  (uncatchable: a script that catches or absorbs the failure and returns still gets `507`; an `InternalError` is
  uncatchable too and answers `422`, inside a `Promise` executor too). Recursing past the runner's
  192 KiB stack (about 680 plain frames) is also `507` `memory-limit`, but uncatchable: no `catch` runs.
  Python's heap limit raises `MemoryError`, a `422` `script-error`.
- A write that a **declared property's** `acl` (`403 forbidden`) or `final` (`409 property-final`) refuses ends the
  call with that refusal even when the script catches it: later writes, `compose` and `publish` are refused and the
  writes still held are dropped. Writes to other objects that already committed stay (all but `atomic-invocation` and
  HTTP verbs commit them at the call). The rule is checked again when the held writes commit, so a change made by another
  call can still end this one with the same refusal and none of them stored. A verb that composed the refused one may catch its error and go on. The object's own policy, a failed
  `setAtIf`, `updateAtIf`, `removeAtIf` and other refusals stay catchable.
- A write still held that the object itself refuses at the commit (its policy, a size cap, governed creation, a path
  that is too deep, holds a hidden character or has a segment that starts or ends with a space)
  ends the call with the code the same write gets when it is made, and none of the held writes are stored.
- Where the writes are held (`atomic-invocation`, HTTP verbs), `publish` and `publishEphemeral` are too: the events go out
  after the commit, in call order, and a call that fails sends none. Elsewhere an event goes out at the call.
- Holding writes until success (`atomic-invocation`, HTTP verbs) does not prevent lost updates: two overlapping calls
  that read and write the same `instance` property can both succeed. A `shared` one is compared: a call that writes the
  shared record after a value it read there changed answers `409` `conflict`, stores none of its held writes, and can be
  sent again. For an `instance` property, claim a numbered marker object first (delete turn `n`, create
  turn `n+1`) under the conditions in `docs/guides/object-data.md`, or give each item its own object.
- The source is re-parsed on **every invocation** (no bytecode cache) — keep
  hot verbs small.
