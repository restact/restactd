# ADR-0023 — Object-data access capability (the `object` interface)

- Status: accepted
- Date: 2026-05-31

> **Note (ADR-0024).** This ADR was written while two execution paths coexisted: wasip2 components
> and core modules (browser-compiled AssemblyScript) over the `restact` `attr_*` byte ABI. The
> core-module path has since been **retired** ([ADR-0024](0024-js-scripting-embed-interpret.md)) —
> every verb is now a component, and JavaScript is *interpreted* by a shared component runner that
> reaches this `object` capability like any component. The decision below — the gated `object`
> interface and its semantics — is unchanged; the contrasts with the now-gone "core path" are
> historical (the deadlock-safety reasoning in sub-decision 2 still describes why the component
> lifecycle is snapshot+merge rather than lock-held).

## Context

Through ADR-0022 a verb could only `log` and (gated) `compose`. It could not read or write the data
of the object it is bound to. That makes verbs pure input→output functions and omits the property
that makes REST/ACT more than a FaaS gateway: code that **acts on server-side data** — its own
object (`this`), and ultimately its ancestors and other ACL-permitted paths. This is the "world" /
object-graph capability tier anticipated in [`concepts.md`](../concepts.md) §6 and
[ADR-0009](0009-layered-capability-interfaces.md), reserved by name in the
[capability-interfaces registry](../registries/capability-interfaces.md), and deferred in
[ADR-0020](0020-declared-data-properties.md) ("the reserved `…/world` capabilit[y]").

The data model already existed for **core modules** (browser-compiled AssemblyScript): the `attr_*`
byte ABI reads/writes per-object attributes with scope (`instance`/`shared`), write-once (`final`),
and per-property ACLs (ADR-0020). What was missing was exposing that model to **wasip2 components**
(the `cargo-component` / Rust path) through the WIT contract.

## Decision

Add a new, gated WIT interface **`rest-act:plugin/object`** and two worlds that combine it with the
frozen ones: `plugin-object` (= `plugin` + `object`) and `plugin-object-compose` (= `plugin-compose`
+ `object`). The interface, in this first increment:

```wit
interface object {
  use types.{invocation-error};
  get: func(name: string) -> option<string>;             // read `this`'s property
  set: func(name: string, value: string) -> result<_, invocation-error>;  // write `this`'s property
  get-at: func(path: string, name: string) -> option<string>;  // read another object's property (ACL-gated)
}
```

- **Reads/writes the bound object `this`, and reads other objects (`get-at`).** The same
  scope/`final`/ACL semantics as the core ABI (ADR-0020), evaluated against the **runs-as-caller**
  principal: a read-denied property reads as absent (`none`); a write-ACL denial returns `forbidden`;
  a write to an already-set `final` property returns `property-final`. `get-at(path, name)` reads a
  property of any object — an ancestor on the inheritance chain or any other path — gated by that
  object's per-property read ACL (resolved up its own ancestry via `registry.resolve_property`); an
  undeclared property defaults to instance-scoped, public-read. A verb can never read or write what
  the caller could not. Arbitrary-path **writes** (`set-at`) remain deferred (the confused-deputy
  case; cross-object write-policy intersection).
- **Gated and attenuated exactly like `compose`.** The host links `object` only for components that
  target an object world; deny-by-default falls out of Wasmtime's import wiring. A `CapSet { data }`
  bit, a `granted_data` deployment flag (`grant ⊆ declared`), and the effective-set intersection
  carry the grant down a composition tree.
- **Discovery feature token `object-data-access`**; the verb's world/interfaces appear in `:meta`
  and `/.well-known/restact`.

### Two sub-decisions worth recording

1. **Packaging: same package, not a sibling, and `0.1.0` is byte-frozen.** `world.wit`
   (`rest-act:plugin@0.1.0`) is unchanged; `object` and the new worlds are added in a new file
   `wit/object.wit` **within the same package**. A sibling package (`rest-act:object@0.1.0`)
   validated under `wasm-tools` but `cargo-component` 0.21 would not resolve the local cross-package
   dependency for target-world merging. Bumping `plugin` to `@0.2.0` was rejected outright: interface
   import names are versioned, so existing compiled components (which import `…/host@0.1.0`,
   `…/compose@0.1.0`) would fail to link. The same-package addition is **purely additive** — the
   frozen interfaces and worlds are untouched, existing components keep linking (verified) — and the
   capability id `rest-act:plugin/object@0.1.0` matches the registry's reserved slot. The cost is
   that the `0.1.0` package gains an interface without a version bump; this is an explicit, additive
   exception to the freeze, taken because a bump would break linking.

   > **Annotation, 2026-08-08 (historical note; the decision above is unchanged).** What this
   > sub-decision called "an explicit, additive exception to the freeze" did not stay an exception —
   > it became the doctrine. Draft §The guest contract (WIT) now states the general rule this case
   > first exercised: the package evolves additively, by a new interface *or* a new method on an
   > existing one, with no version bump, provided the addition is bound to its own feature token
   > (because a component importing it cannot link on an older server). Every later growth of the
   > guest contract has taken this path — ADR-0027's `groups()` (`caller-groups`), ADR-0033's
   > `set-at`/`shape`, ADR-0061's `set-at-if` (`object-cas`), ADR-0071's `query`
   > (`verb-object-query`), ADR-0080's `path` (`object-self-path`). A reader arriving here should
   > take this passage as the origin of that rule, not as a one-off carve-out later work departed
   > from.

2. **Component write lifecycle is deadlock-safe, not transactional.** The core-module path holds a
   per-object lock across its whole load→run→persist cycle; that is safe only because core modules
   are leaf-only (no composition). Components **can** compose, and `compose.invoke` runs the nested
   invocation synchronously while the guest is suspended — so holding a store lock across the guest
   run would deadlock (re-entrant on the same object, or AB/BA across concurrent trees). Therefore
   the component path: loads a snapshot under a brief lock (released immediately), buffers `set`s in
   memory, and on **success** merges just the written keys back under a brief per-key lock — **never
   holding a lock across `call_invoke` or a nested invocation**. The pure scope/ACL/`final` decision
   logic (`prop_read`/`prop_write_check`) is shared with the core path; the I/O lifecycle is not.

## Rationale

Mirroring `compose` (a proven, audited pattern) keeps the security story uniform: deny-by-default by
import, attenuation by effective set, enforcement against the runs-as-caller principal. Reusing the
ADR-0020 property model (scope/`final`/ACL) means components and core modules share one set of data
semantics. `get`/`set` on `this` plus read-only `get-at` for ancestors/other paths cover the
motivating uses — verbs that render or transform their object's data, and that read inherited or
sibling state — while deferring the genuinely harder arbitrary-path **write** problem (`set-at`),
which needs cross-object write-policy intersection.

## Consequences

- New `wit/object.wit`; host `object::Host` impl, `CapSet.data`, `declares_data`, `granted_data` on
  `DeployedVerb` + `DeploymentRecord` (serde default true; AND-ed with `declares_data`), `?object=deny`
  deploy knob. `deploy()` inputs were bundled into a `DeployOptions` struct (the arg list was growing
  past clarity across the `Executor` seam and both backends).
- **Process-isolation parity is automatic**: the worker runs the same `WasmtimeExecutor` against the
  shared store, so the capability works under `RESTACT_ISOLATION=process` with no IPC changes
  (verified).
- Consistency: component data writes are last-writer-wins per key and are not rolled back on a later
  failure — consistent with the host's advertised `conditional` level
  ([ADR-0013](0013-consistency-and-transactions.md)); atomic-invocation/transactional remain deferred.
- Registry/schema: capability-interfaces entry promoted reserved→provisional; `object-data-access`
  added to the `x-restact` feature tokens; `plugin-object`/`plugin-object-compose` added to the world
  enum.

## Hardening from the comprehensive review

A multi-dimensional review of this feature surfaced issues the green suite missed; the following are
fixed and regression-tested:

- **Reserved-namespace confinement.** The data plane and `get-at` reject empty / `@`-prefixed /
  empty-segment object paths (`is_addressable_object_path`). Previously a `PUT /v1/@shared/<def>`
  collided with the internal shared-property storage key and let an anonymous caller read/forge
  component-private shared state, bypassing its ACL and `final`.
- **Scope-aware data plane.** `object_put` rejects (`403`) a `shared`-scoped write (it must go through
  a verb's `object.set`); `object_get` excludes `shared` properties. Read and write now agree on what
  a concrete object's representation contains.
- **`get-at` is addressable-only**, so a verb can't name an internal storage key and read it ACL-free.
- **Object-data DoS bounds.** Per-object caps (1024 keys, 1 MiB) → `413`; data-plane writes are
  metered against the per-tenant quota.
- **`render-html` / rendered HTML.** Link/image URL schemes are allow-listed (dangerous schemes →
  `#`); `produces:text/html` responses carry `X-Content-Type-Options: nosniff` and a strict
  `Content-Security-Policy`.

### Object ownership + reserved fields (review follow-up, implemented)

- **First-writer-owns.** The first data-plane writer of an object is recorded as its owner in a
  host-managed reserved field `$owner`. An *undeclared* property may then be written only by the
  owner — so undeclared object data is **not** world-writable under auth (transparent under the
  anonymous-open default, where every principal is `anonymous`). A *declared* property follows its own
  write ACL, which is authoritative.
- **`$`-prefixed names are reserved system fields** (concepts §13): never writable or readable by a
  guest verb or a data-plane client, and never present in an object's representation. `$owner` is the
  first such field.
- **Deterministic property resolution.** `set_properties` rejects (`409 conflict`) a property name
  already declared by a *different* verb on the same object, so `resolve_property` (and the ACL it
  drives) is order-independent.

### Remaining ceiling (v1, documented)

A *full* object-level policy (ownership transfer/grant, explicit public-write opt-in, owner-gated
reads) beyond first-writer-owns ties into the canonical policy model ([ADR-0007]) and remains future
work (see `DEFERRED.md`). Declaring a property with an `acl`/`final` is the way to restrict a
specific property today.

## Verification

`spike-smoke.sh` round-trips `set`→`get` across invocations (persistence), confirms independent
`instance` state per concrete object, the read/write ACL outcomes, `final` → `409`, and that a
compose+data verb does not deadlock — green on **both** executor backends. The existing suite (incl.
all pre-`object` examples and composition) stays green, confirming the additive WIT change preserves
back-compat. (The core-module data-property checks were retired with that path in [ADR-0024](0024-js-scripting-embed-interpret.md).)

## Still deferred

`set-at` (arbitrary-path writes; the confused-deputy-adjacent case needing cross-object write-policy
intersection); `list` (enumerate children/properties); binary (non-UTF-8) property values;
atomic-invocation/transactional consistency for cross-tree data mutations. (`get-at` — read up the
parent chain / other ACL-permitted paths — is now implemented.) Tracked in
[`DEFERRED.md`](../../DEFERRED.md).

## Amendment (restact#284, ADR-0112): a declared property's ACL only narrows

The sentences that make a declared property's ACL authoritative, or independent of the object's own
policy or ownership, are withdrawn (here: "a declared property follows its own write ACL, which is authoritative"). A declared member must satisfy the object's own write (or read)
grant AND its ACL; the ACL can only narrow. `owner` in a property ACL is the object's `$owner`, a
`shared` read through an object path needs that object's `read`, and an inherited value needs the
caller's read on the ancestor that holds it. See ADR-0112.
