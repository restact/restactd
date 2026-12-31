---
status: accepted
summary: >-
  A server-wide `RESTACT_OBJECT_BINDING` mode (`service.objectBinding`) couples verbs to objects:
  `implicit` (independent planes) or `strict` (a deploy on a missing object is `409`). Default: `strict` with
  authentication, else `implicit`. `strict` requires owning and being authorized to write the object, and `DELETE /act/<obj>` cascades fail-closed.
---
# ADR-0030 — Server-configurable object-binding modes

See also [ADR-0189](0189-remove-auto-create-binding.md): the modes are `implicit` and `strict`, and "coupled" means `strict`.

See also [ADR-0217](0217-an-object-delete-does-not-remove-an-elevated-verb.md): the `DELETE` cascade is refused
`409` `object-binding` while it would remove a verb that runs as its owner or has the invoker grant, and it
needs the authority of a direct verb delete. [ADR-0222](0222-a-closed-data-property-is-kept.md) refuses it in
the same way for a verb with a closed data property while objects are stored below.

## Context

A verb and the object it binds to live in two **independent planes**. Deploying `zzz:yyy` indexes a
binding in the registry with no check that `zzz` exists, and invocation resolves purely from the
registry. The object index (`objects.log`, populated only by `put_attrs`) and the verb registry are
never reconciled, so you can deploy and invoke `zzz:yyy` on an object that `GET /act/zzz` 404s and
`GET /act` never lists — a "ghost object."

The protocol text ([draft §Conformance](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md)) explicitly allows this:
"verb existence … is independent of whether the server stores object data." That is correct for a
function-as-a-service deployment, where a verb is a free-standing program and the object an addressing
handle. It is wrong for the object-oriented lineage REST:ACT draws on — a **MOO**, where you create an
object (it gets an identity) *before* you can define a verb on it, and the object **owns** its verbs.
The protocol had no vocabulary for that, and the reference host no knob.

Both worlds should be supported without complicating the common case, mirroring how **consistency
levels** ([ADR-0013](0013-consistency-and-transactions.md)) are a spec-defined vocabulary a server
advertises rather than a mechanism the protocol prescribes.

## Decision

A server-wide **object-binding mode**, selected by `RESTACT_OBJECT_BINDING`, advertised in discovery
as `service.objectBinding` and gated by the `object-binding` feature token. It is a *coupled vs
decoupled* axis — **server policy, not a per-verb declaration**:

- **`implicit`** — verbs and object data are independent planes. Deploy neither requires nor creates
  the object.
- **`strict`** — the object owns its verbs: deploying a verb on a missing object is **refused** with `409`
  (`restact_code: object-binding`).

**Default:** a host with authentication configured (an HS256 secret, an OIDC verifier or a trusted
identity header) defaults to `strict`; an explicit `implicit` there is honored with a boot
`warning:`, and an unrecognized value falls back to `strict`. A host with no authentication defaults
to `implicit` (byte-for-byte the plane-independent behavior) ([ADR-0113](0113-authenticated-host-defaults-to-strict-binding.md)).

Design points:

- **What "exists" means.** An object exists iff it has a record in the store's object index
  (`Store::list_objects`, ADR-0028).
- **Existence is ACL-blind.** The gate reads a single `object_owner` (O(1), not an index scan), not
  `object_get`: an object whose every property is read-denied to the caller still *exists* and must
  not be reported absent.
- **Defining/mutating a verb requires ownership and the object's write decision, on EVERY path (coupled
  mode).** Because the object owns its verbs, you may add, replace or remove a verb on it only if you own
  it (`$owner`, the first-writer-owns rule of the data plane) and may write it. The write decision is the
  one the data plane makes for a write of that object: the effective `$policy.write`, a governing
  anchor's under [ADR-0062](0062-prefix-inherited-object-policy.md), and the principal's path-scope
  confinement. The two differ when an owner's own `$policy` leaves the owner out of `write`, or when a
  reduced credential for the owner's subject does not cover writing the object. Either one is refused
  `403` `forbidden`, without naming the owner, as the Objects draft requires. A fault reading the owner
  or the policy is `503`. Without the ownership rule verb owner and object owner could diverge, anyone
  could add a verb to anyone's object, and the object-DELETE cascade would remove verbs the deleter could
  not delete directly. The gate (`object_binding_gate` in `management.rs`) applies uniformly to the upload
  path **and** every verb-mutating route (`PUT :verb/{code,policy,props}`, `DELETE :verb/code`), because
  `PUT :verb/code` can itself define or override a verb on a specific object. `POST :verb/rollback` is
  gated too, but is exempt from the ownership requirement and the write check
  ([ADR-0089](0089-verb-deployment-history.md)): it can only rebind code already recorded in the route's
  history. A `PUT :verb/props` that only opens closed data properties passes the gate where the bound object is
  missing and a `DELETE` of its path by the caller would remove the verb, its closed properties aside
  ([ADR-0222](0222-a-closed-data-property-is-kept.md)). With no authentication every caller is `anonymous`, so
  the check is transparent; it bites only
  under auth. `implicit` does not gate. Verb ownership is fixed (ADR-0111): no route reassigns it, and only
  the operator's `/admin/reown` moves an owner, so divergence can still arise from a mode change on a
  durable store or a `write:public` ancestor shadow-created via `PUT :code` — the **fail-closed
  cascade** below makes any divergence unable to escalate.
- **A caller who may not read the object.** The `403` is given only to a caller who may read the object.
  A caller who may not is answered as for an absent object: `409` `object-binding`
  ([ADR-0023](0023-object-data-capability.md), A6; restact#583). Existence is decided by the object's own
  record (`object_owner`).
- **Wildcards / the concrete ancestor.** The gate tests the **deepest concrete (literal) ancestor**
  of the binding path (`registry::concrete_ancestor`), stopping at the first `{id}`: `zzz:yyy`→`zzz`,
  `counters/{id}:inc`→`counters`, `a/{x}/b/{y}:v`→`a`. Two no-concrete-ancestor cases are distinct
  **(SEC-1)**: a truly **unbound** verb (`:bulk`, empty object path) binds to root and is exempt; a
  **wildcard-rooted** verb (`{id}:v`, `{id}/x:v`) binds to *every* entity and owns none, so under a
  coupled mode it is **refused** (`409`) — otherwise it would resolve and execute on other principals'
  objects. The gate checks object-path emptiness first; `None` from `concrete_ancestor` on a
  non-empty path means a leading wildcard → refuse.
- **Re-deploys are gated like first deploys.** Every upload asks the gate again: a caller who no longer owns
  the object, or may no longer write it, is refused, and an object deleted since makes it `409`.
- **Invocation is never gated.** The mode governs *deploy* and *delete* only. A deployed entity verb
  is still invoked on instances that don't yet hold data (`POST /act/counters/5:increment`); the
  verb's writes bring the instance into existence.
- **Symmetric teardown — `DELETE /act/<obj>`, fail-closed.** `implicit` deletes the object's data only
  (verbs remain). A coupled mode treats the object as the owning entity: it cascades to the verbs
  anchored at that concrete path (bound to it, or an `{id}` pattern whose leading literals are that path)
  — never an inherited ancestor verb — and prunes the `@shared/<path>` state of each removed definition.
  The definitions are listed from the store (`Store::deployments_where`, refined by
  `registry::anchored_at`), not from the deleting node's registry, so a verb another node deployed is
  removed and checked before this node has loaded it
  ([ADR-0118](0118-ancestor-claims-and-verb-shadowing.md)). Deleting the last verb never deletes the
  object. Object-DELETE is **owner-gated**. The cascade is **fail-closed**: before removing anything,
  `object_delete` verifies the caller holds `manage` on *every* bound verb (the owner-only authority a
  direct `DELETE :verb/code` requires, [ADR-0060](0060-verb-redeploy-write-acl.md) D3) and refuses the
  whole delete (`403`) otherwise, so it never escalates past per-verb policy; a `write` grantee of a verb
  cannot remove it by deleting the object. The check, the cascade and the data delete run under the
  object's per-key lock, so the decision can't race a concurrent mutation. `Store::delete_attrs` removes
  the record on every backend.
- **State whose verb is already gone.** The delete also clears `@shared` state stored at the object's own
  path, or at a pattern anchored at it, when its verb is already gone. State stays where a native verb at
  that path declares a `shared` property.
  A commit stores a `shared` value only while a definition at that path still declares the name `shared`.
  Without one the call is refused: with the refusal of the rule that covers the name now, if that rule refuses
  the caller, else `unavailable`. Under `RESTACT_ISOLATION=process` on the filesystem store, the worker checks
  the declarations it loaded at its start.
- **A path that holds no object.** In a coupled mode, a DELETE of it removes the verbs still anchored there when
  the caller may manage every one of them; otherwise it answers `404`. It is refused `409` where the DELETE of
  an object there would be (ADR-0217, [ADR-0222](0222-a-closed-data-property-is-kept.md)). That DELETE also
  clears the
  `@shared` state a delete of the object would clear.
- **The gate lives in the HTTP handler** (`management.rs`), where the mode, principal and the
  `object_owner` seam are in scope, so both executor backends behave identically. It is a **pure
  decision** (`GateDecision`, no side effect). The `403` does not name the owner (no oracle). Startup
  seeding passes the same gate as the anonymous principal ([ADR-0193](0193-startup-seeding.md)).
- **Listing empty objects.** An object holding only `$owner` has an empty readable map. `GET /act/<obj>`
  returns `200 {}`; the listing (`GET /act`) skips empty readable maps to hide ACL-shadowed objects but
  includes an empty object **only for its owner**, preserving the listing ⊆ readable invariant.

## Consequences

- In `strict` you cannot deploy `zzz:yyy` without `zzz`; on a no-auth host `implicit` leaves bootstrap, `spike-smoke` and conformance unchanged.
- **The object owner owns its verb table (coupled modes), with no escalation.** Two independent
  guards uphold it: the deploy/update gate keeps verb-owner == object-owner for the common case, and
  the fail-closed cascade refuses rather than escalating when a divergence exists. The trade-off: an
  object carrying a foreign-owned verb cannot be deleted until that verb is removed — a safe failure
  mode.
- The frozen WIT contract is untouched — an HTTP/storage policy, not a guest capability.
- Advertised in discovery (`service.objectBinding` + `object-binding`), enumerated in the x-restact
  schema (`objectBindingMode` $def + `serviceConfig.objectBinding`), specified in the Objects draft (§Object
  Binding), exercised by `scripts/object-binding-test.sh` and gated in conformance (a discovery check).

## Alternatives considered

- **Per-verb requirement.** Rejected: the need is a deployment policy of the *server* (a MOO is a
  MOO for every verb); a verb demanding "bind me to a real object" adds schema and enforcement
  surface for little gain.
- **Strict as the default.** Rejected for the no-auth posture, where it would break the draft's
  explicit FaaS allowance and the bootstrap/conformance flows that deploy verbs before (or without)
  object data. An authenticated host defaults to `strict` (ADR-0113).
- **Gating against the exact binding path including the wildcard.** Rejected: `counters/{id}` is not
  itself an addressable object and could never satisfy the gate; the concrete ancestor is the deepest
  path that can exist.
