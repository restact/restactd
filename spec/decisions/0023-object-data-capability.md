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
tier anticipated in [`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md) §6 and
[ADR-0009](0009-layered-capability-interfaces.md), reserved by name in the
[capability-interfaces registry](https://github.com/restact/restact/blob/main/registries/capability-interfaces.md). It reuses the property model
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
  read-denied property reads as absent (`none`); a write-ACL denial returns `forbidden`, or, to a
  caller who may not read the object, what a write to an absent object would (Amendment
  2026-10-22); a write to an already-set `final` property returns `property-final`. `get-at(path, name)` reads a property of any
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

1. **Packaging: same package, and `0.1.0` is frozen** ([ADR-0116](0116-wit-freeze-scope.md) scopes the freeze: it starts at outside adoption; before then each change needs the maintainer's approval, and after it the package only grows and `world.wit` is not edited). `world.wit` (`rest-act:plugin@0.1.0`) is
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
  Amended 2026-11-04 (#977): every verb response carries `nosniff` and the strict CSP, whatever its
  type. A script-capable type other than `text/html` (SVG, XHTML, XML, `+xml`, `text/xsl`), and any
  value that is not a single media type, is served as `Content-Disposition: attachment`. A verb's
  `text/html` stays inline under the CSP; a blob's `text/html` is an attachment. Deploy refuses a
  `produces` that is not a single ASCII media type (`400 invalid-input`).
  Amended 2026-11-04 (#1034): the CSP ends in `frame-ancestors 'self'`, which does not fall back to
  `default-src`. Only a page on the host's own origin (such as the built-in docs page) may frame a verb
  response or a blob; every other origin is refused. A cross-origin client shows rendered HTML
  through a `srcdoc` or `blob:` frame (ADR-0091), which response headers do not reach.
  Amended 2026-11-09 (#1016): the CSP ends in a bare `sandbox`. The response gets an opaque origin (no
  same-origin storage or cookies) and a `<meta http-equiv="refresh">` can no longer navigate the reader.
  The sandbox also blocks popups (`target="_blank"`), page-started downloads and media autoplay.
  Remote `img-src` and CSS `url()` stay open, so a separate origin for verb HTML remains the full answer
  to exfiltration. Same-context links, and the docs page's sandboxed frame, are unaffected.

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

## Amendment (2026-10-22, restact#583): a non-reader is answered as for an absent object

Driven by restact#583. The direction: a caller who may not read an object is answered as if the
object were absent, at HTTP and inside verbs. The wording: a non-reader gets whatever an absent
object at that same path would get. The standard text is the draft's §Representations subsection
"Refusing a caller who may not read" (`{#non-reader}`) in
[restact/restact#23](https://github.com/restact/restact/pull/23), a standard change
that merges only with the maintainer's approval. It amends this ADR's write-ACL denial answer
(`forbidden`, Decision above), the data-plane `DELETE` answer that rests on it, and the
ownership-gate answer of [ADR-0030](0030-object-binding-modes.md) under a coupled binding mode.

- **A1: the rule.** A request on an existing object, refused because the caller lacks the authority,
  is answered as the same request at a path with no object would be, when the caller may not read
  the object. It covers a write (data-plane `PUT`/`PATCH`/`POST`, `set`, `set-at`, `set-at-if`), a
  `DELETE`, and, under `auto-create` or `strict`, a verb definition or a verb `code`/`policy` write
  on the object. "May read" is the object-level `read` decision a data-plane `GET` makes (own
  `$policy`, else the governing anchor's, else the default). Any missing authority counts: the
  `write`/`delete` policy, a declared member's ACL, the owner-only `$owner` restatement (ADR-0111),
  a coupled `DELETE`'s authority over the verbs it removes, and the coupled gate's ownership check.
  A caller who may read gets `forbidden` (`403`). A request the caller is authorized to make is
  unaffected.
- **A2: the absent answers.** A `DELETE`: `404` `not-found`. A write: the creation rules' answer,
  which the host gets by running the creation gate for the same request against an empty record (its
  anchor walk visits strict ancestors only, so the object's own record plays no part): not-found
  under an anchor that refuses the caller both `write` and `read`; that anchor's `403` where its
  `read` admits the caller (ADR-0062 rule 5, unchanged); governed creation's `403` where no anchor
  reaches the path and the write carries no `$policy` (ADR-0085). Where those rules admit the write and
  its precondition holds, a write over a per-object cap is `413` `object-too-large`, counted over what
  the caller's own writes would create, never over the stored object. (Amended 2026-12-23 (#2414),
  accepted by Christopher Byrd.) A verb definition or verb-property write under `strict`: `409`
  `object-binding`, with the absent object's detail. At the verb tier the same refusals are an
  `invocation-error` with code `not-found` or `forbidden`.
- **A3: where the absent answer is a success.** A write the creation rules admit, and a deploy under
  `auto-create`, would succeed at a free path, which the server cannot mimic. It refuses with `404`
  `not-found` and never creates the object or defines the verb; the gate never yields its
  auto-create decision for an existing object. The caller learns that the path is taken, and nothing
  else.
- **A4: the answer depends on nothing stored with the object.** Its status, problem body or error
  message, and headers are those of the absent answer it stands for (in the A3 case, the not-found
  answer for a path with no object). The authority over the object is decided before preconditions
  (ADR-0061), a `set-at-if` expected value, `final`, the size caps and any backend call (the secrets
  mount, ADR-0087). A refusal that never depends on stored state keeps its own answer and takes
  precedence: a malformed body, a reserved or `shared`-scoped member, a reserved path, `405`/`415`,
  `forbidden-side-effect`, the anonymous `401`, a sub-token's or delegation's own refusal, and the
  root-scope operator gate.
- **A5: every consistency level.** A buffered write (a bound `set`, and any write under
  `atomic-invocation`, ADR-0046) gets the answer its call returns, from the same authorization check
  as an unbuffered one, creation admission included.
- **A6: coupled binding (amends ADR-0030).** The gate still tests existence against the registry,
  so an object the caller may not read still exists for it: it is never auto-created again and no
  verb is bound to it for that caller. Only the answer changes. In `management.rs`'s gate, a
  non-owner who may not read the object (`Executor::object_directly_readable`, which both backends
  answer in-process) gets the absent answer of its call site: an upload gets `409` under `strict`
  and `404` under `auto-create` (A3); a verb-property write gets the `409` it gets for an absent
  object in both modes. Rollback's exemption from ancestor ownership (ADR-0089 amendment) is
  unchanged. The policy span keeps the true reason (`policy`): spans are operator-side.

**Alternatives considered.** (1) Not-found for every non-reader refusal, this amendment's first
draft: simplest, but under an anchor that lets the caller read the location, a free path answers
`403` and a hidden object `404`. The ruling replaced it. (2) Answering every refused creation
under an anchor not-found, an ADR-0062 change: it closes the same gap from the other side but takes
an honest `403` away from callers who may read the tree. The ruling rejected it. (3) `403`, or a new
`409` "path taken", for the A3 case: each discloses exactly what `404` does. `404` was kept because
it is what the same caller gets from `GET` and `DELETE`, and it needs no new code. (4) Leaving the
binding gate for a later change: its `403`/`409` split under `strict` is the same disclosure with
the same fix, in one decision function using an executor predicate that already exists, so it ships
with the rule.

**Threat model.** A caller that controls a request, or a verb that calls `set`, `set-at` or
`set-at-if` on any path, learns from a refused write, delete or deploy no more than a read of the
same object tells it, except where it may create at that path (A3), a limit the spec states.
Authority is unchanged: nothing refused before is admitted; only the answer to a refusal differs,
and A3 adds that nothing is created. **Backends and stores.** The data-plane decisions sit in the
shared write and delete cores that the process-isolation worker also runs; the binding gate runs in
the HTTP handler on both backends, over two in-process executor reads. Both executor backends and
every store (Mem, Fs, PostgreSQL) answer alike. **Channel reach.** HTTP API: the data-plane write
and `DELETE` statuses, and the deploy and verb-property statuses under a coupled mode. restact-mcp
bridge: it relays the host's status, no change. Plugins: the `restact-data-plane` objects
cheat-sheet and the deploy guidance state the split, and `docs/configuration.md`'s object-binding
table gains the non-reader case. No feature token: this is the plain rule (no deployments to stay
compatible with).

**Residual.** A caller that may create at a path learns whether it is taken (A3). Under a coupled
mode discovery lists every verb route, so an object with a verb bound to it is known to exist. The
authorization decision's cost varies with the governing policy. `wit/object.wit`'s doc comments on
`set`/`set-at` still name only `forbidden`, a comment-only edit that waits for maintainer approval.
How `auto-create` answers a deploy whose object the creation rules refuse to create is a separate
question, proposed as its own issue; A1 mirrors whatever answer it settles.
