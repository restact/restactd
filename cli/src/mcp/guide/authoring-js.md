## JavaScript verbs

The host interprets JavaScript source at invoke time (no build step, no toolchain) —
write a single file defining the entry point:

```js
function invoke(input) {
  // ... your logic ...
  return "some text or an object";  // text needs produces=text/plain; an object is JSON
}
```

`invoke(input)` is the ONLY thing the host looks for: `input` is the request's UTF-8
string body, `""` when there is none, ill-formed bytes as U+FFFD (see "Input delivery" above); a common idiom is to parse it as JSON up
front:

```js
function invoke(input) {
  const args = JSON.parse(input || "{}");
  // ...
}
```

### Globals

Every JS verb runs with the same `runs-as-caller` authority as any other verb tier —
these globals are the host capabilities available to your script, each gated the same
way (declared `calls`, property ACLs, grants, policy) regardless of language:

| Global | What it does |
|---|---|
| `log(...)` / `console.log(...)`, `console.info`/`debug`/`warn`/`error` | structured logging at the method's level; any number of values of any type, joined with a space (an object as its JSON, an `Error` with its stack); a value that cannot be formatted (a cycle, a BigInt inside an object, a throwing `toJSON`) throws and writes nothing |
| `apiRoot()` | the path every link to an object or a verb starts with (`/act`, after the prefix of the server's base URL if it has one), so write `apiRoot() + "/orders/17"`; any verb may call it; feature `host-api-root` |
| `compose(verb, input?)` | call another verb by route; returns its output string; throws on a compose error (the callee must be in this verb's declared `calls`); only the code `verb-not-deployed` means nothing is deployed there, any other code is a refusal |
| `composeLimited(verb, input, {fuel?, wallMs?})` | `compose` with a limit on this call: at least one, none zero, else `invalid-input`. Throws `call-limit` when the call passes one, which only this verb sees (passed on, it becomes `cpu-budget` or `timeout`); what the callee committed stays. Set `wallMs` as well as `fuel` for a verb you do not trust. Feature `composition-limits` |
| `publish(topic, name, data?)` | publish an event; the topic is an object path, and the object's owner decides who publishes there (without a `publish` list in its `$policy`, only the owner and the owner's code; refused `forbidden` or `not-found`); `data` is empty or a JSON object with no top-level `$` member, the name is not `onCreate`/`onChange`/`onDelete`/`gap`, and the host adds `$publisher` (this verb's route); the topic is at most 1024 bytes (`invalid-input`), and event data over 64 KiB stamped, or an invocation's published total over 4 MiB, is `413 payload-too-large` |
| `publishEphemeral(topic, name, data?)` | `publish` for an event that only the streams open on the topic with `?ephemeral=1` receive and that is never stored: no id, no replay, no verb subscription, and nobody is told of a lost one. Same grant, checks and errors; `data` is at most 4096 bytes stamped. Feature `ephemeral-events`; an older runner lacks it |
| `obj.get(name)` | read a property of `this` object; `undefined` if absent OR read-denied — the two cases are indistinguishable, by design (no oracle) |
| `obj.set(name, value)` | write a property of `this`; buffered until the call succeeds (`obj.get` sees it at once; `obj.shape` and `obj.query` do not until it commits); throws at the call for a write-ACL denial or a `final` property, and for a refused creation (the anchor's write policy, the governed-creation gate, a connector path); on an existing object the caller may not read it throws what an absent object would: the creation refusal, else `not-found` |
| `obj.getAt(path, name)` | read a property of ANOTHER object at `path` (ACL-gated as the caller) |
| `obj.getManyAt(path, names)` | read several properties of the object at `path` in one call, as an object with a key for each name that `obj.getAt` would give a value for (at most 2048 names). With a third argument `{maxBytes}` a value of more bytes is not parsed and the answer is `{properties, tooLarge}`, `tooLarge` listing those names: use it when others may write the object, since one large value can end the call with `cpu-budget`. Feature `object-get-many`; an older runner lacks it |
| `obj.setAt(path, name, value)` | write a property of another object at `path`; unlike `obj.set`, this commits at the call (held until success under `atomic-invocation` and in an HTTP verb) |
| `obj.updateAt(path, name, value)` / `obj.updateAtIf(path, name, value, expected, compare?)` | like `obj.setAt`, but never creates an object: `not-found` when none is stored; `updateAtIf` writes only if the property `compare` (default `name`) equals `expected` (`null` = not set), else `precondition-failed` (always, without comparing, for a property the caller may not read, so bound a retry loop), and commits at the call; it throws `unsupported-consistency` under `atomic-invocation` and in an HTTP verb. Feature `object-update`; an older runner lacks these |
| `obj.remove(name)` | remove a property of the bound object (buffered like `obj.set`); removing an unset property succeeds; throws `property-final` for a set `final` property, and `object-too-large` past 1,024 distinct names (or 1 MiB of names) held for one object in a call |
| `obj.removeAt(path, name)` | remove a property of another object at `path`; commits at the call like `obj.setAt` (held until success under `atomic-invocation` and in an HTTP verb); throws `not-found` when no object is stored there |
| `obj.removeAtIf(path, name, expected, compare?)` | like `obj.removeAt`, only if the property `compare` (default `name`) equals `expected` (`null` = not set), else `precondition-failed` (always for a property the caller may not read); `not-found` for an absent object; when the comparison holds and `name` is not set, it succeeds and changes nothing; commits at the call and throws `unsupported-consistency` under `atomic-invocation` and in an HTTP verb. Feature `object-remove-if`; an older runner lacks it |
| `obj.delete()` | delete `this` object (feature `object-delete`, as a data-plane DELETE by the runs-as principal); takes no arguments; buffered like `obj.set`; under strict binding refused `object-binding` when a verb is anchored at the object; later writes to it throw `conflict` (`obj.updateAt`/`obj.updateAtIf`: `not-found`) |
| `obj.deleteAt(path)` | delete another object; commits at the call like `obj.setAt` (held until success under `atomic-invocation` and in an HTTP verb); throws `not-found` when none is stored |
| `obj.removeBytes()` / `obj.removeBytesAt(path)` | remove the binary value of `this` / another object, nothing else; succeeds where there is none |
| `obj.query({prefix, orderBy, descending, predicate, limit, cursor, maxBytes})` | one page of the objects under `prefix` (empty or ending in `/`) that the caller may read: `{objects: [{path, properties, orderValue}], cursor}`; every option may be left out; `predicate` is `{key, value}`; pass `cursor` back unchanged until it is `null` (a short page is not the end); with `maxBytes` (feature `object-get-many`) each row lists in `tooLarge` the names whose value has more bytes and was left out; an option not named here throws `invalid-input`. Feature `verb-object-query` |
| `obj.querySelect({properties, ...})` | `obj.query` with the same options, whose rows carry only the names in `properties`, a required array (`[]` for none, at most 1024); unset or unreadable names are left out. Feature `verb-object-query-select`; an older runner lacks it |
| `obj.shape()` | `{properties, children, verbs}` of `this` object, reflecting only committed state |
| `obj.shapeAt(path)` | same shape summary for another object at `path` |
| `obj.setSubject(name)` / `obj.setSubjectAt(path, name)` | store the caller's REAL subject in a property of `this` / another object (a `set` of it, same checks); feature `object-set-subject`; refused for an anonymous caller and, on a pairwise host, unless the verb's owner started the work (directly or through a `runs_as=owner` verb, with each verb below it owned by the same principal; a verb of yours called from someone else's verb is not exempt) or the caller's own (not delegated) token carries the `identity:disclose` scope. An older runner lacks these |
| `caller.subject()` | the caller's id, or `null` if anonymous; an opaque pairwise id (stable per user per verb owner) unless the host discloses |
| `caller.subjectKind()` | `"pairwise"` or `"real"` (feature `identity-subject-kind`) |
| `caller.isAnonymous()` | `true` when unauthenticated |
| `caller.roles()` / `caller.scopes()` / `caller.groups()` | string arrays (may be empty) |
| `caller.claim(name)` | a single scalar claim value, or `null`; `null` unless the operator lists the name or discloses |
| `caller.actor()` | feature `identity-actor`: the string `"delegated"` when a delegated token bounds this frame (the actor's id on a host that discloses real identities), else `null` |

**Web platform subset (JavaScript only).** Pure computation, no grant, no host import: `TextEncoder`/`TextDecoder` (UTF-8 only; other labels throw `RangeError`), `crypto.getRandomValues` and `crypto.randomUUID` (host secure random; **no `crypto.subtle`**), `structuredClone` (no `transfer`, no `SharedArrayBuffer`; functions, symbols and proxies throw `DataCloneError`), `URL` and `URLSearchParams` (non-ASCII host names throw `TypeError`, use `xn--`; very long input is refused), `self`, `navigator.userAgent` (`"restactd"`) and `reportError`. Feature-detect with `typeof X === "function"`: a verb deployed before the runner gained a name keeps its old runner until you redeploy it, and a missing name is a `ReferenceError` (`422`). Random draws and clocks make a function's answer vary between calls.

**Not available:** `fetch`, `Request`/`Response`/`Headers`, `XMLHttpRequest`, `WebSocket`, `Worker`, `setTimeout`/`setInterval`/`setImmediate` (no event loop), `EventTarget`/`Event`, `AbortController`, `Blob`/`File`/`FormData`, streams, `Intl`, `Temporal`, `Buffer`, `process`, `WebAssembly`, `localStorage`/`indexedDB`, `performance.mark`/`measure`, and the `console` methods beyond `log`/`info`/`debug`/`warn`/`error`. Use `Uint8Array`, `TextEncoder`, `atob` and `globalThis` where a library wants `Buffer` or `global`. Reasons: the repository guide docs/guides/javascript.md.

### Gotchas

- **`obj.shape()`/`obj.shapeAt(path)` children are ONE segment deep, and children are
  full object paths** — not bare segment names. If you want the shape of
  `library/book/1`, you must call `shapeAt("library/book")` and look at its
  `children` — `shapeAt("library")` alone won't reach two levels down. But once you
  have a child entry (e.g. `library/book/1`), it's already the COMPLETE path: pass it
  straight to `getAt`/`shapeAt` as-is — never concatenate it onto the parent path
  yourself (confirmed against the reference host's own `object_shape`,
  `host/src/wasm_exec/data.rs` ~line 830: `children` is built by filtering
  every stored FULL object path by prefix, then collecting the untruncated path
  itself, not the stripped suffix).
- **`obj.get`/`obj.getAt` can't distinguish "absent" from "read-denied".** Both return
  `undefined`. Don't use a missing value as an authorization oracle.
- **`obj.set` is buffered; `obj.setAt` commits at the call.** `obj.get` sees what you
  `obj.set` on `this` in the same call; other requests see it once the call succeeds.
  `obj.remove`, `obj.delete` and `obj.removeBytes` are held the same way. `obj.setAt`,
  `obj.updateAt`, `obj.removeAt`, `obj.deleteAt` and `obj.removeBytesAt` on another object write through
  right away, unless the host runs `atomic-invocation` or the verb is an HTTP verb, which
  hold them until success.
- **`obj.shape`/`obj.shapeAt`/`obj.query`/`obj.querySelect` reflect committed state only.** They never see a
  write this call still holds: a `query` row matches, orders and reads as stored, and an
  object the write would create has no row, and one whose delete is still held keeps its row. Read your own write back with `obj.get`/`obj.getAt`/`obj.getManyAt`.

### Examples

**Hello (string echo; deploy with `produces: "text/plain"`, since a verb deployed without `produces` defaults to `application/json` and a bare string is not JSON):**

```js
function invoke(input) {
  return `hello, ${input}`;
}
```

**Counter (get/set + JSON out):**

```js
function invoke(input) {
  const n = Number(obj.get("views") ?? "0") + 1;
  obj.set("views", String(n));
  return JSON.stringify({ views: n });
}
```

**Aggregate over `shapeAt` (sum a numeric property across a parent's children):**

```js
function invoke(input) {
  const parent = input; // e.g. "library/book"
  const shape = obj.shapeAt(parent);
  let total = 0;
  for (const child of shape.children) {
    // child is already the full object path (e.g. "library/book/1") — pass it to
    // getAt as-is, never concatenate it onto parent (see the gotchas above).
    const raw = obj.getAt(child, "pages");
    if (raw !== undefined) {
      total += Number(raw);
    }
  }
  return JSON.stringify({ pages: total });
}
```

This walks one level of `shapeAt`'s children — each one already a full object
path — reads each child's `pages` via `getAt`, and sums them; to sum a deeper
level, call `shapeAt` again on each child path.
