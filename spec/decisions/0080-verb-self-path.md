---
status: accepted
summary: >-
  The object capability gains path(), returning the CONCRETE path of the bound object (never the
  deployed {id} route pattern), or none for an unbound verb or one without the object grant;
  advertised as feature object-self-path. Per-frame under composition.
---
# ADR-0080 — A verb self-path (`object.path`, feature `object-self-path`)

## Context

`wit/object.wit` has described the `object` capability, since [ADR-0023](0023-object-data-capability.md)
minted it, as acting on "the bound object `this`". `get`, `set`, `shape` and `get-bytes` all read or
write `this`. **No method returns what `this` is.**

For a verb deployed at a concrete route that is harmless — the author wrote the path, so the author
knows it. For a verb deployed at a **pattern** route it is not. `ws/{id}/pages/{id}/blocks/{id}:cellView`
resolves for every block in every page in every workspace; the whole point of the `{id}` binding
([ADR-0005](0005-objects-verbs-inheritance.md)) is that ONE deployment serves N objects. That verb can
read and write its own properties, but it cannot name itself — so it cannot:

- address itself through the path-taking half of its own capability (`get-at` / `set-at` /
  `set-at-if` / `shape-at` / `query`), which is how a verb reaches an ancestor, a sibling, or its own
  subtree;
- `publish` to its own object's topic, which is the address the SSE subscription plane is keyed on
  ([ADR-0039](0039-lifecycle-hooks-and-events.md));
- put its own address in its output, which is how a presentation verb emits a link back to itself.

### What consumers do instead, and what it costs

Consumers stamp an object's own coordinates (`ws`, `page`, `id`) into it at creation so a pattern
verb can later address its own topic. The stamp is:

- **redundant** — it re-encodes, as mutable data, the path the object already has;
- **not enforceable** — an object created by a plain data-plane `PUT` (the protocol's own noun,
  [ADR-0023](0023-object-data-capability.md)) stamps nothing, so it is *permanently* unable to
  address itself;
- **a forgery surface** — the stamp is an ordinary writable property, so a caller who may write
  the object may write a *different* object's coordinates into it. Every downstream call is still
  ACL-gated against the runs-as-caller, so the confused-deputy door stays shut, but the verb's idea
  of "me" is caller-controlled — strictly worse than reading it from the host;
- **a per-consumer reinvention** — the alternative is passing the object's own path in as verb
  *input*, which every caller must get right, and which a `GET` accessor dispatch
  ([ADR-0031](0031-object-policy-inheritance-accessors.md)) cannot do at all: nobody constructs that call.

The host already knows the answer with certainty. `invoke_core` splits the concrete route
(`split_route(route).0`) and hands it to `load_object_snapshot`, which stores it as
`ObjData::object_path` — the instance-attribute storage key every `get`/`set` on `this` already
resolves through. The ask is **exposure, not construction**: one accessor over a `String` the frame
already holds.

## Decision

Expose the bound object's concrete path to the verb tier as one additive method on the `object`
interface, behind a new feature token **`object-self-path`**.

### 1. The WIT binding (additive, on the separately-gated `object` interface)

```wit
/// The path of the bound object `this` — the CONCRETE object the verb was
/// invoked on, never the route pattern it was deployed at.
path: func() -> option<string>;
```

The additive-method precedent is [ADR-0033](0033-object-capability-shape-and-set-at.md)'s
`set-at`/`shape`, [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)'s `get-bytes`,
[ADR-0061](0061-atomic-conditional-writes-and-cas.md)'s `set-at-if` and
[ADR-0071](0071-verb-object-query.md)'s `query`. The frozen `world.wit` is byte-unchanged;
already-compiled components keep linking, because the new function is opt-in by import.

Three properties the ADR is explicit about:

- **Concrete, never the pattern.** A verb deployed at `ws/{id}/pages/{id}:render` and invoked as
  `GET /act/ws/w1/pages/p3:render` reads `ws/w1/pages/p3`. This is the whole point; a binding that
  returned the definition pattern would answer a question nobody asked.
- **A pure read granting no authority.** The caller named this exact path in the request URL to
  reach the verb at all, so returning it discloses nothing the caller did not already supply. It is
  therefore **not** refused for `function` verbs — the same posture `query` takes, and for the same
  reason: view verbs are functions and they are the primary consumer.
- **A property of the invocation, not of stored state.** No store read, no ACL resolution, no
  principal dependence, no interaction with the invocation's buffered writes. It cannot fail.

### 2. `none` means "there is no bound object" — and nothing else

Exactly two cases return `none`:

- an **`unbound`** verb (the service-root form `:verbName`, whose `object_path` is the empty string).
  Reporting `none` rather than `""` spares every guest a special case for a value that is not a path;
- a verb **not granted** the `object` capability. Deny-by-default, matching `shape`/`shape-at`
  (empty shape) and `get-bytes` (`none`) rather than raising: a denied read is indistinguishable
  from an absent one throughout this interface, and consistency is worth more here than a
  distinction no guest can act on. This is also why the method sits on the *gated* `object`
  interface rather than the ambient `identity` interface, despite granting no authority of its own —
  it describes the object binding, and the object binding is what `object` is about.

### 3. The corner cases

These are the cases a downstream consumer will hit; each is pinned by a test rather than left to
fall out.

| Case | Ruling | Why |
|---|---|---|
| `RESTACT_ISOLATION=process` | **Identical.** | The worker is handed the same concrete route and runs the same `invoke_core`. The value is derived from the route, and the route crosses the process boundary intact. |
| `?runs_as=owner` ([ADR-0044](0044-runs-as-owner.md)) | **Unchanged by it.** | setuid rewrites the *principal*, not the object. Two different callers invoking the same object read the same path. |
| **Composition** ([ADR-0043](0043-compose-call-patterns.md)) | **Per FRAME — the callee's own object, not the root frame's.** | Each frame carries its own `HostState` built from its own route. A composed-into verb must be able to address itself no matter who called it; inheriting the caller's path would make a verb's identity depend on its invoker. |
| **Accessor dispatch** ([ADR-0031](0031-object-policy-inheritance-accessors.md)/[ADR-0037](0037-set-list-accessors.md)) | **Concrete.** `GET /act/acc/x1` → `acc/x1`. | Dispatch builds the concrete route `acc/x1:get`. A caller-supplied input cannot cover this case: nobody constructs that invocation, so an accessor verb has no other way to learn its own object. |
| **Lifecycle hook** ([ADR-0035](0035-lifecycle-hooks-on-crud.md)/[ADR-0039](0039-lifecycle-hooks-and-events.md)) | **The MUTATED object**, not the hook's registration pattern. | `fire_hook` builds `<mutated object>:<hook>`. A hook's "me" is the object whose write triggered it — the only answer that lets an `onChange` hook publish to, or write back to, the thing that changed. |
| **Schedule / subscription firing** ([ADR-0045](0045-schedules-and-subscriptions.md)) | Concrete, by the same mechanism. | Registrations invoke a stored concrete route through the same `Executor::invoke`. Not separately pinned: there is no distinct code path to diverge. |

### Scripting / SDK surface

- **js-runner** — `obj.path()`, returning the string or **`null`**.

  ```js
  function invoke(i) {
    const me = obj.path();                              // "ws/w1/pages/p3/blocks/b7"
    publish(me, "onChange", "{}");                      // its own topic — no stamp needed
    return JSON.stringify({ self: me,
                            rows: obj.query({ prefix: me + "/rows/", limit: 200 }).objects });
  }
  ```

  Explicitly `null`, **not** `undefined` — deliberately unlike `obj.get`/`obj.getAt`, whose `none`
  means "this property is absent" and for which `undefined` is idiomatic. A self path is a
  structural fact about the invocation that a verb typically drops straight into an output document,
  and `JSON.stringify({p: undefined})` silently omits the key. ADR-0071 nulls an exhausted
  `page.cursor` for the same reason, in the same runner.
- **Rust guest SDK** — `restact_sdk::object::path() -> Option<String>`, matching the
  `get_bytes`/`set_at_if`/`query` wrapper convention.
- **Python (monty) runner** — `obj.path()`, returning the string or `None`.

### 4. A new feature token `object-self-path`, advertised unconditionally

Its own token, for exactly the reason `object-cas`, `object-binary` and `verb-object-query` each got
one: **a component importing `path` cannot link on an older host**, so a client must be able to gate
deployment of such a verb on an advertised capability rather than discovering the failure at deploy
time. Folding it into `object-data-access` would make that token mean two different things depending
on the host's generation, which is precisely the defect ADR-0071 documented for `object-query`.

Advertisement is unconditional on the reference host, matching its three siblings: the host always
binds the superset world, so the import is always available. The token distinguishes this host
generation from older ones; it is not a runtime toggle, and none is proposed — there is nothing to
switch off that the `object` grant does not already gate per verb.

## Consequences

- **Additive everywhere.** `world.wit` byte-unchanged; existing components link and behave
  identically; the js-runner globals are a superset; hosts omitting the token stay conformant.
- **The `object` grant is unchanged as the authority boundary.** No new grant, no new policy
  surface, no new configuration, no new error code. A verb without the grant reads `none`.
- **WIT growth costs linkability against older hosts,** which is exactly what the token exists to
  let a client detect before deploying.
- **A consumer can retire its stored self-references**; objects created by a plain data-plane `PUT` stop being second-class. Existing stamped objects keep working.
- **It does not make a verb self-aware beyond its object.** `path()` answers "which object", not
  "which verb", "which route pattern", or "which definition path". See Alternatives.

## Alternatives considered

- **Also expose the DEFINITION path** (the resolution pattern, e.g. `ws/{id}/pages/{id}`, which the
  frame already carries as `ObjData::def_path`). Rejected for now: no consumer asked for it, it is a
  resolution-internal detail the rest of the interface deliberately does not surface (`shape` does
  not), and exposing it invites verbs to branch on how they were resolved rather than on what they
  were invoked against. Additive later if a real need appears, as its own token.
- **Expose the whole route (`<object>:<verb>`) or the verb name.** A larger disclosure answering a
  question nobody posed; a verb knows its own name because it is its own source. Rejected as scope
  creep.
- **Put it on the ambient `identity` interface** (ungated, like `log`), on the argument that it
  grants no authority. Rejected: `identity` is about the *caller*, and this is about the *object*.
  Splitting object facts across two interfaces to save a grant check that costs nothing would be a
  worse contract. The deny-by-default `none` is the small price.
- **Return `""` instead of `none` for an unbound verb.** Rejected: an empty string is a valid-looking
  path prefix that would silently make `query("" + "/")` mean something entirely different from what
  the author intended.
- **Keep passing the path in as verb input.** The status quo. It works for callers that construct the
  invocation, cannot work for accessor dispatch or lifecycle hooks (nobody constructs those), makes
  every caller responsible for a fact the host already knows, and — as stored state — is forgeable
  by anyone who may write the object. Rejected.
- **Do nothing.** Defensible: the workaround functions. But it functions by writing derived, mutable
  copies of an object's own identity into the object, and it leaves data-plane-created objects
  permanently degraded. The fix is one accessor over a string the host already holds; the cost/benefit
  is not close.

## get-at of the bound path layers this call's writes over a fresh read (restactd#1273)

`get-at` of the path `path()` answers a name this invocation wrote or removed (`set`, `set-at`, `set-subject`,
`remove`, `remove-at` and `set-bytes` of the bound object) from its own buffer, through the read gate the bound `get` applies,
so a caller who may not read the object gets from it what `get` gives. Every other name is a fresh read of the stored
object, exactly as a `get-at` of any other path, so a compare-and-swap retry loop on `path()` re-reads what other
writers, a composed child or this call's own `set-at-if` committed (ADR-0061: the comparand is what `get-at` returns).
A name this call wrote keeps reading the buffered value, so a loop on self converges only for names this call has not
written.

The exception: when this call created the bound object and the store does not hold it yet, the bound `get`'s
existence rule (restact#539) decides the instance names it did not write. An inherited member then reads as `get`
reads it, the holder's value or the default once the call has written some name, while the stored object has none, so a
swap on that member cannot match until the object is stored. A `shared` name is the definition's state, not the
object's, and is always a fresh read. The path is compared literally, as `set-at` compares it to route a
write of the bound object to `set`; any other path reads the store.

## get and get-at see this call's earlier writes (restactd#2239)

The bound `get` and `get-at` answer from the object as the call's own earlier writes leave it, committed or not
(the Objects draft, "What a read sees").

- A successful write of a property to another object (`set-at`, `set-subject-at`, `set-at-if`, `remove-at`) makes
  the call forget every inherited value it remembered, so the next read resolves it again. A write can change who
  may read a value as well as the value, since a `prop:` matcher names another member of the holder.
- Where the call holds writes to other objects (`atomic-invocation`, an HTTP verb), `get` and `get-at` resolve an
  inherited value with each buffered ancestor in place of its stored record, under the three holder checks of
  [ADR-0112](0112-property-acl-only-narrows.md) A1. A pending create is owned by the principal.
  `query`, `shape` and the `set-at-if` compare still read committed state.
- A `set-at-if` on `path()` that succeeds becomes the bound object's value for `get`, and replaces an earlier
  uncommitted `set` or `remove` of that name, which is not committed over it. This narrows the rule for `get-at` of the bound path:
  a name the call wrote reads from the buffer only until such a swap. A failed swap changes nothing.
  The first swap on an object the call loaded as absent loads the row it stored, owner included, so the rest of the
  call treats the object as existing. The owner may be another principal, who created the object in the meantime.
- Unchanged: a buffered `set` of the bound object is not seen by a `get-at` of one of its children that
  inherits the name. The walk takes it from the stored record.

A delete differs from a held `set`: a frame's `get` and `get-at` take no inherited value from an object that frame
deleted, the bound object with a held `delete()` included, and a `delete-at` forgets remembered inherited values as a
write does. An object created again at a path that `delete-at` removed counts as a holder. The `set-at-if` compare
still reads committed state, so after a held `delete()` it compares a child against the deleted holder's value.

- A composed call's writes are its own, not its caller's. A `get` keeps the inherited value the call loaded or
  first read, until a change named in the next two sections makes it read the property again: one the running verb
  declares is loaded before it runs. This holds for a frame that runs as its caller, up to the 32 MiB bound of
  ADR-0112.
  `get-at` sees the stored one.

## A running call follows a change to who may read a property

When a declaration that can apply to a property has changed since the call loaded the object, `get`, and
`get-at` of an object the call holds writes to, read that property from the store again under the rule in force,
unless the call wrote it and it is still kept where the call wrote it.

A write of a value to a property whose declaration was removed since the call loaded the object, and to which no
declaration applies now, is refused `unavailable`, unless the caller's own checks refuse or drop it first, or
the call is refused `conflict` because an object it updates is gone. A removal of the property is not refused.
This holds for the object the verb is bound to, `set-at-if` on it included, and for objects whose writes the
call holds until its end. A write of another object that is stored at once loads that object at that moment and
follows the rules it finds. On a host with several nodes, a removal made on another node counts once this node
has loaded it.

Under `RESTACT_ISOLATION=process` a call follows the declarations its worker loaded at its start.
Only the check that a `shared` value is still declared reads the declarations from the store, and only on
PostgreSQL.

## A get answers from the loaded copy only what the caller could have read

`get` answers from the copy of the object that the call loaded, while a policy above the object is asked at each `get`. A value that was erased before that policy was opened must not reach a reader it lets in. So where an object has no `$policy` of its own, or takes readers in with `inherited`, the call reads the stored object once more at the first `get` the object's policy allows, after that policy, and compares it with the copy.

- A property answers from the copy for the rest of the call when it is the same and every property that a `prop:` matcher in its read rule names is the same too. The caller could have read it at that moment.
- Any other property is read from the store from then on. The call then sees what another caller, or a call it composed, has written.
- Every property is read from the store from then on when the object is gone or was stored only after the call loaded it, or its `$policy` or `$owner` is not the same, or, once the call has written to the object, when the comparison finds any property that is not the same.
- The `shared` values the call loaded are compared in the same way, with the object's own properties for a `prop:` matcher, at the first such `get` of one.
- What the call wrote answers from its own writes for as long as it is still kept where the call wrote it, and a `get` of it compares nothing. Where a `prop:` matcher in a read rule names a property the call wrote, the property under that rule is compared again at each `get` of it.

A value read from the store is judged by the object as stored, with the call's own writes on it. A write counts there only while the stored object would still accept it from the caller, and `$policy` and `$owner` always come from the store. Whether the save would be refused for the object's size, a storage limit, an object stored below the path or a definition that stands on it is judged at the save, not at the read. While nothing is stored at the path, a call that found it absent answers as its creator. On the memory and file stores a call that loads `shared` values, and a later read of one it did not load, waits for a write of the same object, or another such read, that is under way; the later read waits no longer than until the call's deadline.

`get-at` of an object the call holds writes to follows the same rule, and so does an inherited value taken from such an object. An inherited value the call remembers keeps the decision made on its holder when the call took it, for as long as the property answers from the copy.

Until the call writes to it, nothing is read once more for an object with a path of one segment, which has nothing above it, for an object whose own `$policy` does not hold `inherited` in `read`, or, with policy inheritance off, for the signed-in owner of an object without a `$policy`. Those are judged by what the call loaded. After a write the object is compared like the others.
