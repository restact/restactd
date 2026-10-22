---
status: accepted
summary: >-
  A gated WIT interface `rest-act:plugin/object` (`get`/`set` on the bound object, `get-at` on others) lets a
  verb act on server-side data under the runs-as-caller principal, with scope/`final`/ACL semantics and
  per-key snapshot+merge writes. Added in the same `0.1.0` package, additively, behind `object-data-access`.
---
# ADR-0023 — Object-data access capability (the `object` interface)

## Context

A verb could only `log` and (gated) `compose`. It could not read or write the data of the object it is
bound to. That makes verbs pure input-to-output functions and omits the property that makes REST:ACT
more than a FaaS gateway: code that **acts on server-side data** — its own object (`this`), and
ultimately its ancestors and other ACL-permitted paths. This is the "world" / object-graph capability
tier anticipated in [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md) §6 and
[ADR-0009](0009-layered-capability-interfaces.md), reserved by name in the
[capability-interfaces registry](https://github.com/stackumi/restact-specs/blob/main/registries/capability-interfaces.md). It reuses the property model
of [ADR-0020](0020-declared-data-properties.md) (scope `instance`/`shared`, write-once `final`,
per-property ACLs). Every verb is a component ([ADR-0024](0024-js-scripting-embed-interpret.md)), so the
capability is exposed through WIT.

## Decision

Add a gated WIT interface **`rest-act:plugin/object`** and worlds that combine it with the frozen ones
(`plugin-object` = `plugin` + `object`; `plugin-object-compose` = `plugin-compose` + `object`). The
original surface:

```wit
interface object {
  use types.{invocation-error};
  get: func(name: string) -> option<string>;             // read `this`'s property
  set: func(name: string, value: string) -> result<_, invocation-error>;  // write `this`'s property
  get-at: func(path: string, name: string) -> option<string>;  // read another object's property (ACL-gated)
}
```

Later additive growth: `set-at`/`shape`/`shape-at` ([ADR-0033](0033-object-capability-shape-and-set-at.md)),
`set-at-if` (ADR-0061), `query` (ADR-0071), `path` (ADR-0080), `get-bytes`/`get-bytes-at` (ADR-0053).

- **Reads/writes the bound object `this`, and reads other objects (`get-at`).** Same
  scope/`final`/ACL semantics as ADR-0020, evaluated against the **runs-as-caller** principal: a
  read-denied property reads as absent (`none`); a write-ACL denial returns `forbidden`, or
  `not-found` to a caller who may not read the object (Amendment 2026-10-22); a write to an
  already-set `final` property returns `property-final`. `get-at(path, name)` reads a property of any
  addressable object — an ancestor or any other path — gated by that object's per-property read ACL
  (resolved up its own ancestry via `registry.resolve_property`); an undeclared property defaults to
  instance-scoped, public-read. A verb can never read or write what the caller could not.
- **Gated and attenuated exactly like `compose`.** The host links `object` only for components that
  target an object world; deny-by-default falls out of Wasmtime's import wiring. A `CapSet { data }`
  bit, a `granted_data` deployment flag (`grant ⊆ declared`), and the effective-set intersection carry
  the grant down a composition tree. `?object=deny` at deploy withholds it.
- **Discovery feature token `object-data-access`**; the verb's world/interfaces appear in `:meta` and
  `/.well-known/restact`.

### Sub-decisions

1. **Packaging: same package, and `0.1.0` is frozen** ([ADR-0116](0116-wit-freeze-scope.md) scopes the freeze: contract now, byte-for-byte once outside adopters exist). `world.wit` (`rest-act:plugin@0.1.0`) is
   unchanged; `object` and the new worlds live in `wit/object.wit` **within the same package**. A
   sibling package (`rest-act:object@0.1.0`) validated under `wasm-tools`, but `cargo-component` 0.21
   would not resolve the local cross-package dependency for target-world merging. Bumping `plugin` to
   `@0.2.0` was rejected outright: interface import names are versioned, so existing compiled
   components (importing `…/host@0.1.0`, `…/compose@0.1.0`) would fail to link. The same-package
   addition is purely additive and existing components keep linking. This additive-within-`0.1.0` path
   is now the general rule (draft §The guest contract (WIT)): the package evolves by a new interface or
   a new method, with no version bump, provided the addition is bound to its own feature token.

2. **Component write lifecycle is deadlock-safe, not transactional.** `compose.invoke` runs the nested
   invocation synchronously while the guest is suspended, so holding a store lock across the guest run
   would deadlock (re-entrant on the same object, or AB/BA across concurrent trees). The path
   therefore loads a snapshot under a brief lock (released immediately), buffers `set`s in memory, and
   on **success** merges just the written keys back under a brief per-key lock — **never holding a lock
   across `call_invoke` or a nested invocation**. The pure scope/ACL/`final` decision logic
   (`prop_read`/`prop_write_check`) is shared with the data plane. Writes are last-writer-wins per key
   and not rolled back on a later failure, matching the default `conditional` level
   ([ADR-0013](0013-consistency-and-transactions.md)); `RESTACT_CONSISTENCY=atomic-invocation`
   ([ADR-0046](0046-atomic-invocation-consistency.md)) buffers the whole write set instead.

## Rationale

Mirroring `compose` (a proven, audited pattern) keeps the security story uniform: deny-by-default by
import, attenuation by effective set, enforcement against the runs-as-caller principal. Reusing the
ADR-0020 property model means one set of data semantics. `get`/`set` on `this` plus read-only `get-at`
cover verbs that render or transform their object's data and read inherited or sibling state.

## Consequences

- New `wit/object.wit`; host `object::Host` impl, `CapSet.data`, `declares_data`, `granted_data` on
  `DeployedVerb` + `DeploymentRecord` (serde default true; AND-ed with `declares_data`), the
  `?object=deny` knob, and a `DeployOptions` struct bundling the deploy inputs.
- **Process-isolation parity is automatic**: the worker runs the same `WasmtimeExecutor` against the
  shared store, so the capability works under `RESTACT_ISOLATION=process` with no IPC changes.
- Registry/schema: capability-interfaces entry promoted reserved to provisional; `object-data-access`
  is an `x-restact` feature token; `plugin-object`/`plugin-object-compose` are in the world enum.

## Hardening

- **Reserved-namespace confinement.** The data plane and `get-at` reject empty / `@`-prefixed /
  empty-segment object paths (`is_addressable_object_path`), so `PUT /v1/@shared/<def>` cannot collide
  with the internal shared-property storage key and `get-at` cannot name an internal key.
- **Scope-aware data plane.** `object_put` rejects (`403`) a `shared`-scoped write (it must go through
  a verb's `object.set`); `object_get` excludes `shared` properties, so read and write agree on what a
  concrete object's representation contains.
- **Object-data DoS bounds.** Per-object caps (1024 keys, 1 MiB) → `413`; data-plane writes are
  metered against the per-tenant quota.
- **Rendered HTML.** `render-html` allow-lists link/image URL schemes (dangerous schemes → `#`);
  `produces:text/html` responses carry `X-Content-Type-Options: nosniff` and a strict
  `Content-Security-Policy`.

### Object ownership + reserved fields

- **First-writer-owns.** The first data-plane writer of an object (or a creating capability write) is
  recorded as its owner in the host-managed reserved field `$owner`; an existing ownerless object never
  gains one, and ownership is fixed afterwards (ADR-0111). An *undeclared* property may be written only
  by the owner, so undeclared object data is not world-writable under auth (transparent under the
  anonymous-open default). A *declared* property needs the object's own write (or read) grant **and**
  its ACL — the declared ACL can only narrow, never widen (ADR-0112). `owner` in a property ACL is the
  object's `$owner`; a `shared` read through an object path needs that object's `read`; an inherited
  value needs the caller's read on the ancestor that holds it.
- **`$`-prefixed names are reserved system fields** (concepts §13): never present in an object's
  representation or reachable by a guest verb. Data-plane exceptions are the owner-settable `$policy`
  (ADR-0031) and restating the current `$owner` (a no-op, ADR-0034/ADR-0111). `$owner` is the first
  such field.
- **Deterministic property resolution.** `set_properties` rejects (`409 conflict`) a property name
  already declared by a *different* verb on the same object, so `resolve_property` (and the ACL it
  drives) is order-independent.

## Residual

Per-property binary (non-UTF-8) values are not supported by `get`/`set` (whole-object binary values
exist via `get-bytes`, ADR-0053).

## Amendment (2026-10-22, restact#583): a refused write or delete is not-found to a non-reader

Driven by restact#583. Chris approved the direction on 2026-10-22: a caller who may not read an
object is answered as if the object were absent, at HTTP and inside verbs. The standard text is the
draft's new §Representations subsection "Refusing a caller who may not read" (`{#non-reader}`), in
stackumi/restact-specs branch
[`spec/583-non-reader-absent`](https://github.com/stackumi/restact-specs/compare/main...spec/583-non-reader-absent),
a standard change that merges only with Chris's approval. It amends this ADR's write-ACL denial
answer (`forbidden`, Decision above) and the data-plane `DELETE` answer that rests on it.

- **A1: the rule.** A write to an existing object (data-plane `PUT`/`PATCH`/`POST`, or `set`,
  `set-at`, `set-at-if`) or a `DELETE` of one, refused because the caller lacks the authority, is
  answered not-found when the caller may not read the object: HTTP `404` `not-found`, and at the
  verb tier an `invocation-error` with code `not-found`. "May read" is the object-level `read`
  decision a data-plane `GET` makes (own `$policy`, else the governing anchor's, else the default).
  Any missing authority counts: the `write` or `delete` policy, a declared member's ACL, the
  owner-only `$owner` restatement (ADR-0111), a coupled `DELETE`'s authority over the verbs it
  removes (ADR-0030). A caller who may read the object gets `forbidden` (`403`). A write or delete
  the caller is authorized to make is unaffected.
- **A2: the answer depends on nothing stored.** Its status, problem body or error message, and
  headers are those of the not-found answer for a path that holds no object. Object-level authority
  is decided before preconditions (ADR-0061), a `set-at-if` expected value, `final`, the size caps
  and any backend call (the secrets mount, ADR-0087). A refusal that never depends on stored state
  keeps its own answer and takes precedence, so it is the same whether or not the object exists: a
  malformed body, a reserved or `shared`-scoped member, a reserved path, `405`/`415`,
  `forbidden-side-effect`, the anonymous `401`, and a sub-token's or delegation's own refusal.
- **A3: every consistency level.** A buffered write (a bound `set`, and any write under
  `atomic-invocation`, ADR-0046) gets the answer its call returns, from the same authorization check
  as an unbuffered one.
- **A4: an absent path keeps the creation rules.** A `DELETE` of an absent object is `404`. A write to
  a path that holds no object is a creating write: first-writer-owns, ADR-0062's anchor rule
  (not-found when the creator also may not read the location, else `403`), and ADR-0085's
  governed-creation `403`.

**Threat model.** A caller that controls a request, or a verb that calls `set-at`/`set-at-if` on
any path, learns from a refused write or delete no more than a read of the same object tells it.
Authority is unchanged: nothing is admitted that was refused before; only the answer to a refusal
differs. **Backends and stores.** The decision is made in the shared write and delete cores that the
process-isolation worker also runs, over the object's attributes and effective policy, so both
executor backends and every store (Mem, Fs, PostgreSQL) answer alike. **Channel reach.** HTTP API:
the data-plane `PUT`/`DELETE` status. Verbsmith bridge: it relays the host's status. Plugins: the
`restact-data-plane` objects cheat-sheet states the split. No feature token: this is the plain rule
(no deployments to stay compatible with).

**Residual.** A creating write still shows that a path was free, and the authorization decision's
cost varies with the governing policy. Under a governing anchor, a caller who may read the location
but not write it gets `403` for a refused creation and `404` from an object there whose own
`$policy` denies it read; closing that would change ADR-0062's creation answer and is raised for
Chris on the spec change. The verb plane under a coupled binding mode (ADR-0030: `403` on an
existing object, `409` on an absent one under `strict`) is outside this amendment.
