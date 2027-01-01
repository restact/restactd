---
status: accepted
summary: >-
  The `object` capability gains `set-at` (write another object's property, gated as a data-plane PUT by the
  same caller) and `shape`/`shape-at` (read-only, ACL-filtered
  properties/children/verbs). Additive in the `0.1.0` package; foreign writes commit at the default `conditional` level (buffered under `atomic-invocation`, ADR-0046). `shape` lists children by parent (restactd#1583).
---
# ADR-0033 — Object-data capability increment: introspection (`shape`) + arbitrary-path write (`set-at`)


## Context

[ADR-0023] introduced the gated `object` capability so a verb can act on the server-side data of the
object it is bound to: `get`/`set` on `this` and `get-at` to read another object by path, all ACL- and
scope-aware against the runs-as-caller principal. Two pieces were held **reserved** in the
[capability-interfaces registry](https://github.com/restact/restact/blob/main/registries/capability-interfaces.md):

- **`set-at`** — the *write* counterpart of `get-at` (write a property on another object by path). It
  was deferred as "the confused-deputy case": a verb writing a foreign object must not become a deputy
  that writes something its caller couldn't.
- **`list`** — enumerate an object's children/properties, so a verb can discover an object's shape
  rather than only reading names it already knows.

A verb could therefore *read* the object graph (its own data + `get-at` on others) but could neither
*write* beyond `this` nor *discover* structure. This ADR adds both.

## Decision

Add three functions to the existing `object` interface in `wit/object.wit` (additive in the frozen
`rest-act:plugin@0.1.0` package — `world.wit` is byte-unchanged, and a host that provides a *superset*
of the interface still satisfies an already-compiled component that imports only the original subset,
so existing verbs keep linking):

```wit
record object-shape {
  properties: list<string>,   // readable declared/stored property names
  children:   list<string>,   // readable direct child object paths
  verbs:      list<string>,   // verb names invokable on the object
}
set-at: func(path: string, name: string, value: string) -> result<_, invocation-error>;
shape:  func() -> object-shape;            // the bound object `this`
shape-at: func(path: string) -> object-shape;   // another object by path
```

(The introspection verbs are named **`shape`/`shape-at`**, not `list`, because `list` is a reserved
WIT keyword — the `list<T>` type. The record groups the three navigation axes —
properties **and** children **and** verbs — so one call yields an object's full shape.)

**1. `set-at` reuses the data-plane write core (the confused-deputy mitigation).** The bound-object
write validation in `object_put` (per-property write ACL with the declaring owner, `final`, scope,
the object-level `$policy.write` for undeclared properties, first-writer-owns, per-object size caps,
atomic read-modify-write under the target's lock) is in **`ExecCtx::write_object_props`**,
shared by the data plane (`WasmtimeExecutor::object_put` delegates) and `set-at`. So a `set-at`
write is gated **exactly as a data-plane `PUT /act/<path>` by the same caller** — the cross-object
write-policy intersection. A verb is never a confused deputy: it can only write what its
runs-as-caller principal could write directly. `set-at` additionally rejects the reserved `@`/`$`
namespaces (a verb may not set another object's `$policy`/`$owner` or forge `@shared` state),
`shared`-scoped declared properties (write those through a bound verb's `set`) and every path under the
connector prefix ([ADR-0094](0094-mediated-outbound-call.md) D1). The runs-as-caller
principal must hold the target object's `write` grant (first-writer-owns and the creation gate
unchanged) **and** the property's ACL — the ACL only narrows (ADR-0112). The `shared` arm of `get-at`
is likewise read-gated by the object's `read`.

**2. `set-at` writes commit synchronously** (under the default `conditional` level), distinct from the bound-object `set` (which buffers and
merges only if the whole invocation succeeds, ADR-0023). A foreign-object write is an explicit
external effect, performed under the target's lock with its own atomic RMW (no lock held across a
nested invocation, so the deadlock-safety rule holds). The returned `result` is therefore
authoritative — the guest learns the true outcome synchronously, rather than a buffered write that
can still be refused at the commit. The cost is that foreign writes are not rolled back if the invocation
later traps; this is acceptable (each write was independently authorized for the caller). Under
`RESTACT_CONSISTENCY=atomic-invocation` ([ADR-0046](0046-atomic-invocation-consistency.md)) a foreign
`set-at` is instead buffered (`buffer_foreign_set`) and commits with the frame, all-or-nothing.

**3. `shape`/`shape-at` are read-only and ACL-filtered**, reusing the same read core (`object_get`'s
logic was likewise extracted to `ExecCtx::read_object`, so the data plane and the capability share one
read path). `properties` are exactly the names a `get`/`GET /act/<obj>` would expose (object-level
`$policy.read` gate + per-property read ACL + value inheritance). `children`, which leave out what the principal may not list (ADR-0228), are the direct child
object paths (one segment deeper) that have stored data and pass the caller's read gate (mirroring
`GET /act`). `verbs` are the verb names invokable on the concrete path — resolved up the path ancestry
and `{id}` patterns (`Registry::visible_resolvable_verbs`), so an entity instance sees the verbs bound to its
`{id}` definition. A name is listed only when the verb that resolves for it is visible to the frame's
principal, by discovery's rule ([ADR-0139](0139-policy-filtered-verb-listing.md) D4).
`shape` reflects **committed** state: a property written earlier in the same invocation via `set` is
not visible until commit (use `get` for an in-flight read of `this`).

Both scripting tiers expose the increment: the JavaScript runner gains `obj.setAt`/`obj.shape`/
`obj.shapeAt` (shape → a plain JS object), the Python runner `obj.set_at`/`obj.shape`/`obj.shape_at`
(shape → a frozen dataclass with `.properties`/`.children`/`.verbs`).

## Rationale

- Reusing `object_put`'s validated write *is* the cross-object write-policy intersection — there is
  no second authorization path to get wrong, and the confused-deputy property falls out of
  runs-as-caller. Extracting the read/write core onto `ExecCtx` removes the only place the authz logic
  could have been duplicated (the data plane lives on `WasmtimeExecutor`; the capability lives on
  `HostState`, which holds only an `ExecCtx`).
- A single `object-shape` record answers "what does this object look like?" in one call across all
  three axes the consumer cares about, instead of three keyword-colliding `list*` functions.
- Synchronous foreign writes give the guest a truthful result and avoid a buffered-merge-failure class
  that can't be reported back to the caller.

## Consequences

- `wit/object.wit` gains `object-shape` + `shape`/`shape-at`/`set-at` (additive). `host/src/wasm_exec/
  data.rs` extracts `read_object`/`write_object_props`/`object_paths` + adds `object_shape`/
  `object_set_at` onto `ExecCtx`; `wasm_exec.rs` implements the `object::Host` methods;
  `registry.rs` adds `resolvable_verbs`. The capability-interfaces registry promotes `set-at`/`list`
  from *reserved* to *provisional*.

## Residual

Per-property binary (non-UTF-8) values: `get`/`set`/`get-at`/`set-at` take and return `string`. Whole-object
binary values exist via `get-bytes`/`get-bytes-at` ([ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md)).

## The child-examination bound (restact/restact#148)

`shape`/`shape-at` examine at most the first 10,000 direct children in sorted path order. The bound counts
the candidates examined, readable or not, before the per-child read, so it bounds the work whatever a
principal can read; the readable ones among them are listed. Every backend examines the same children: each
store produces the byte order itself (below). The objects draft sets a floor of 1,000 for any server's
limit, and 10,000 is above it. A verb that needs every child pages with `query` ([ADR-0071](0071-verb-object-query.md)).

## The children listing and the deadline (restactd#1583)

- Each store lists an object's direct children by parent through `Store::object_children`, so a `shape` call
  reads its parent's children and not the whole store:
  - Mem and Fs skip-scan the sorted path index.
  - PostgreSQL uses a partial index on the parent path (migration 0021, `object_attrs_parent_path`, keys of at most
    1,024 bytes).

  Each store produces byte order itself, and store-parity tests pin that every store examines the same children.
- The call reads the children in chunks of 256 and still examines at most the first 10,000 addressable children.
- The call checks the invocation's wall-clock deadline before each store read. When it has passed, the invocation
  ends with `timeout` (504 at the root), as any overrun does. It never returns a partial result, and a JavaScript or
  Python verb cannot catch it.
- A call costs O(children examined) store reads.
- No knob, feature token, `wit/` or spec change.

[ADR-0023]: 0023-object-data-capability.md
