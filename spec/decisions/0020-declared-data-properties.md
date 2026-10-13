# ADR-0020 — Declared data properties (shared / final / per-property ACL)

- Status: accepted
- Date: 2026-05-30

> **Note (ADR-0024).** This ADR was written when declared-property reads/writes flowed through a
> core-module `restact` `attr_*` byte ABI. That core-module execution path has since been **retired**
> ([ADR-0024](0024-js-scripting-embed-interpret.md)); every verb is now a wasip2 component, and the
> property model below is reached through the gated `object` capability and the bare-object data
> plane ([ADR-0023](0023-object-data-capability.md)). The *decision* — the declared-property
> profile (scope / `final` / ACL) and its `prop_read`/`prop_write_check` enforcement — is unchanged;
> only the now-retired `attr_*`-ABI descriptions are historical.

## Context

The reference host stores per-object attribute state that a verb reads and writes (then via the
[ADR-0019] core path's `attr_*` ABI; now via the `object` capability, [ADR-0023]). That state is keyed by the **concrete** object path,
so two entities under one bound-verb definition (`counters/{id}`) have independent values. This is the
right default, but it cannot express **shared/global** state safely: a site-wide hit counter — one
value every caller increments — is only *accidentally* expressible (deploy a verb on a literal path),
with no way to **declare** that the state is shared, write-once, or access-controlled. Shared writable
state then happens by accident rather than by design, and cannot be bounded.

The draft ([§Representations]) already anticipated this: it defines objects as having data plus verbs,
defers data-property semantics to "a future profile", and reserves the `rest-act:plugin/kv` and
`…/world` capability interfaces. [ADR-0007] defines a canonical authorization vocabulary (subjects
`public`/`owner`/`sub:`/`role:`/`scope:`/`claim:`, per-property actions) of which [ADR-0017]
implements only the MOO `public`/`owner` subset.

## Decision

Add an OPTIONAL **Declared Data Properties** profile (feature token `data-properties`, draft
§Declared Data Properties). An object declares named data properties, each with:

- **`scope`** — `instance` (default; the existing per-concrete-object behavior) or `shared` (one value
  stored on the object the property is *declared on* — the resolution-ancestor / definition pattern —
  so all instances share it). This is the inheritance model of [ADR-0005] applied to data.
- **`final`** — write-once; a write to an already-set value fails `property-final` (409).
- **`acl`** — `{ read, write }` lists of **canonical subject matchers**, evaluated *in addition to*
  the verb's `execute` policy (it can only further restrict). A denied read reads as absent; a denied
  write fails `forbidden` (403). We **pull forward the canonical matchers** ([ADR-0007]) here —
  `public`/`owner`/`sub:`/`role:`/`scope:`/`claim:<k>=<v>` — for the property ACL, while verb `Policy`
  stays the MOO subset ([ADR-0017]); the matcher engine is shared and can upgrade verb policy later.

An **undeclared** property keeps today's behavior exactly (instance, mutable, public read), so the
feature is backward-compatible — opting into shared/global/restricted state is the act of declaring it.

**Reference-host realization.** Declarations are submitted through a registered `props` verb property
(`GET`/`PUT …:verb/props`, JSON), persisted on the verb's `DeploymentRecord`, and resolved with the
verb (so they ride the same ancestor walk). At invocation the host loads both the concrete
(`instance`) and the `@shared/<definition-path>` (`shared`) attribute maps; reads/writes route by the
property's declared scope and enforce the ACL/`final` rules (the pure decision logic is
`prop_read`/`prop_write_check`); a refused write aborts the invocation (nothing persists). A
per-storage-key lock serializes writers so a shared counter cannot lose updates. The worker
(process-isolation backend, [ADR-0019]) carries the full principal so `role:`/`scope:`/`claim:` ACLs
behave identically across backends. (At the time this was reached through the core-module `attr_*`
byte ABI; that path has since been retired and the same model is now reached through the `object`
capability + data plane, [ADR-0023]/[ADR-0024].)

## Rationale

- **Safety by declaration.** The dangerous thing — global writable state — now requires an explicit,
  discoverable declaration; the safe per-instance default needs no ceremony.
- **No new core concept.** `shared` reuses the existing inheritance/resolution model (value on the
  ancestor); `acl` reuses the canonical authorization vocabulary already in the draft; the storage
  reuses the attribute store with a `@shared/` namespace. The draft, schema (strict
  `additionalProperties:false`, extended only with a new `dataProperty` `$def` + feature token), and
  host all grow by a thin, optional layer.
- **Correctness over raw throughput.** Per-key serialization gives lost-update safety for many-writer
  shared properties without implementing full transactions; a richer server can use the
  `conditional`/`transactional` levels ([ADR-0013]).

## Consequences

- `host/src/policy.rs` gains `Subject` matchers, `PropAcl`, `PropScope`, `PropertyDef`; `auth.rs`
  `Principal` carries scalar JWT claims; `store.rs` `DeploymentRecord` carries `data_properties`;
  `registry.rs` resolves the definition path; `wasm_exec.rs` enforces the scope/ACL/`final` rules
  (originally at the core `attr_*` ABI, now via the `object` capability + data plane, [ADR-0023]/[ADR-0024]);
  `main.rs` exposes `props` and advertises the feature; the `Executor` seam + worker wire carry it.
- New errors `property-final` (409) and `forbidden` (403, already emitted by auth) are in the draft
  §Errors table; the `x-restact` schema gains `dataProperty`/`subjectMatcher`/`propertyAcl` and the
  `data-properties` feature token; `props` is registered in the Verb Property Names registry.
- **Deferred:** the full `/obj` object data plane and JSON:API rendering; transactional/serializable
  cross-tree consistency (we serialize per-key only); the reserved `rest-act:plugin/kv` and `…/world`
  capabilities; upgrading verb `Policy` itself to the canonical matchers.
## Amendment (restact#284, ADR-0112): a declared property's ACL only narrows

The sentences that make a declared property's ACL authoritative, or independent of the object's own
policy or ownership, are withdrawn. A declared member must satisfy the object's own write (or read)
grant AND its ACL; the ACL can only narrow. `owner` in a property ACL is the object's `$owner`, a
`shared` read through an object path needs that object's `read`, and an inherited value needs the
caller's read on the ancestor that holds it. See ADR-0112.


[ADR-0005]: 0005-objects-verbs-inheritance.md
[ADR-0007]: 0007-authorization-policy-with-moo-profile.md
[ADR-0013]: 0013-consistency-and-transactions.md
[ADR-0017]: 0017-auth-depth-reference-host.md
[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0023]: 0023-object-data-capability.md
[ADR-0024]: 0024-js-scripting-embed-interpret.md
