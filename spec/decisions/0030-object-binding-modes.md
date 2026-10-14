# ADR-0030 — Server-configurable object-binding modes

- Status: accepted
- Date: 2026-06-06

## Context

A verb and the object it binds to have lived in two **independent planes**. Deploying `zzz:yyy`
indexes a binding in the registry with no check that `zzz` exists, and invocation resolves purely from
the registry — never consulting the object data store. The object index (`objects.json`, populated
only by `put_attrs`) and the verb registry are never reconciled. The observable result: you can deploy
and invoke `zzz:yyy` on an object that `GET /v1/zzz` 404s and `GET /v1` never lists — a "ghost object."

The frozen protocol text ([draft §Conformance](../draft-byrd-restact-protocol-00.md)) *explicitly*
allows this: "verb existence … is independent of whether the server stores object data." That is
correct for a function-as-a-service deployment, where a verb is a free-standing program and the object
is just an addressing handle. But it is wrong for the object-oriented lineage REST/ACT draws on — a
**MOO**, where you `@create` an object (it gets an identity) *before* you can define a verb on it, and
the object **owns** its verbs. There, defining a verb on a nonexistent object is meaningless and must
fail. The protocol had no vocabulary for that, and the reference host no knob.

We want to support both worlds without making the common case more complex, mirroring how
**consistency levels** ([ADR-0013](0013-consistency-and-transactions.md)) are a spec-defined
vocabulary a server advertises rather than a mechanism the protocol prescribes.

## Decision

Add a server-wide **object-binding mode**, selected by `RESTACT_OBJECT_BINDING`, advertised in
discovery as `service.objectBinding`, and gated by the `object-binding` feature token. It is a
*coupled vs decoupled* axis — **server policy, not a per-verb declaration** (a verb cannot demand it):

- **`implicit`** (default) — verbs and object data are independent planes. Deploy neither requires nor
  creates the object. Exactly today's behavior; all existing flows and tests are unchanged.
- **`auto-create`** — the object owns its verbs. Deploying a verb on a not-yet-existing object
  materializes an empty, **caller-owned** object record (via the existing `object_put` write, which
  sets `$owner` and indexes the path), so it becomes GETable (`200 {}`) and listed.
- **`strict`** — same coupling, but deploying on a missing object is **refused** with `409`
  (`restact_code: object-binding`).

Design points:

- **What "exists" means.** An object exists iff it has a record in the store's object index (the set
  `Store::list_objects` surfaces). This reuses the index ADR-0028 already maintains; `auto-create`
  simply adds an empty owned record, which fixes the ghost-object inconsistency.
- **Existence is ACL-blind.** The gate tests the raw index (`object_paths()`), not `object_get` — an
  object whose every property is read-denied to the caller still *exists* and must not be reported
  absent.
- **Defining/mutating a verb requires object-write authority, on EVERY path (coupled modes).** Because
  the object owns its verbs, you may add/replace/remove a verb on an *existing* object only if you can
  write it — i.e. you own it (`$owner`). This is the same first-writer-owns rule the data plane
  enforces, and it closes a cross-owner escalation: without it, verb owner (= the uploader) and object
  owner (= the first data writer) could diverge — anyone could add a verb to anyone's object — and the
  object-DELETE cascade would then remove verbs the deleter could not delete directly (`:code` DELETE
  is owner-gated). With the check, every verb on an object is owned by that object's owner, so the
  cascade only ever removes verbs that owner controls. `auto-create`'s *first* deploy is exempt: the
  object does not yet exist, so the deploy creates it and the deployer becomes its owner. The gate
  (`management::object_binding_gate`) is applied uniformly to **both** the upload path
  (`POST /v1/modules`) **and** the verb-mutating property writes (`PUT :verb/{code,policy,props}` and
  `DELETE :verb/code` — the only routes that define/replace/remove a verb), because `PUT :verb/code`
  can itself *define or override* a verb on the specific object (and `strict` must not let it shadow a
  verb onto a non-existent object). Under the anonymous-open default every
  caller is `anonymous`, so the check is transparent; it bites only under auth. `implicit` does not
  couple the planes and so does not gate at all. A verb-property update *can* still re-persist an
  inherited definition's owner (so a `write:public` ancestor shadow-created via `PUT :code`, or an
  explicit `PUT :policy` owner-transfer, can leave a verb whose owner differs from the object's). That
  no longer matters for the cascade — the **fail-closed cascade** below makes any such divergence
  unable to escalate.
- **Wildcards / the concrete ancestor.** Verbs bind to path *patterns*, not always to one concrete
  object. The gate tests the **deepest concrete (literal) ancestor** of the binding path, stopping at
  the first `{id}`: `zzz:yyy`→`zzz`, `counters/{id}:inc`→`counters`, `a/{x}/b/{y}:v`→`a`. A new
  `registry::concrete_ancestor` computes it. Two no-concrete-ancestor cases are NOT the same and must be
  distinguished (the original code conflated them — review SEC-1): a truly **unbound** verb (`:bulk`,
  empty object path) binds to root and is exempt; a **wildcard-rooted** verb (`{id}:v`, `{id}/x:v`) binds
  to *every* entity and owns none, so under a coupled mode it is **refused** (`409`) — otherwise it would
  resolve and execute on other principals' objects. The gate checks object-path emptiness first; a
  `None` from `concrete_ancestor` on a *non-empty* path therefore means a leading wildcard → refuse.
- **Re-deploys are not re-gated.** A re-deploy of an existing verb passes naturally: its object already
  exists from the first deploy (created by `auto-create`, or required by `strict`). No special-casing
  is needed — the existence check alone is sufficient.
- **Invocation is never gated.** The mode governs *deploy* and *delete* only. A deployed entity verb
  is still invoked on instances that don't yet hold data (`POST /v1/counters/5:increment`), and the
  verb's writes bring the instance into existence — unchanged from `implicit`.
- **Symmetric teardown — `DELETE /v1/<obj>`, fail-closed.** Implemented now (it was missing; `DELETE`
  on a bare object returned 405, and `Store` had no `delete_attrs` — ADR-0028's "prune-on-DELETE"
  follow-up). `implicit` deletes the object's data only (verbs remain). A coupled mode treats the object
  as the owning entity: it cascades to the verbs bound **exactly** to that concrete path — never an
  inherited `{id}`/ancestor verb, which belongs to other objects (a `verbs_on_exact_path` registry
  query) — and prunes that object's `@shared/<path>` state. Deleting the last verb never deletes the
  object. Object-DELETE is **owner-gated** ($owner). Crucially the cascade is **fail-closed** (review
  SEC-2): before removing anything, `object_delete` verifies the caller may delete *every* bound verb
  (the same `write` authority a direct `DELETE :verb/code` requires) and refuses the whole delete (403)
  otherwise — so it can never escalate past the per-verb policy even when an owner divergence exists.
  The fail-closed check + the cascade + the data delete all run under the object's per-key lock, so the
  decision can't race a concurrent mutation (review SEC-6/TOCTOU).
- **The gate lives in the HTTP handler** (`management.rs`), where the mode, principal, and the
  `object_owner`/`object_put` seams are in scope, so it works identically for both executor backends
  (the process-isolation backend runs deploy + the data plane parent-side). It is a **pure decision**
  (`GateDecision` — no side effect, review SEC-5): existence + ownership come from a single `object_owner`
  read (O(1), not an index scan — review PERF-2), and `auto-create` is **deferred to after a successful,
  metered deploy** (review SEC-3/PERF-4) inside the upload `spawn_blocking` (off the reactor — review
  PERF-1), so a rejected upload mints no object. The 403 does not name the owner (no oracle — review
  SEC-4). Verb-property *updates* do not auto-create (deploy is the only materializing path), and only
  the real mutating `(prop, method)` pairs are gated. Bootstrap deploys go straight through the executor
  (bypassing the gate); to keep a coupled-mode demo self-consistent, bootstrap pre-creates each verb's
  backing object so `docs:renderHTML`, `demo:*`, `counters/{id}:…` are backed by real, listable objects.
- **Listing empty objects.** An `auto-create`d object has only `$owner`, so its readable map is empty.
  `GET /v1/<obj>` already returns `200 {}` (the `is_empty` guard runs before `$owner` is filtered). The
  listing (`GET /v1`) skips empty readable maps to hide ACL-shadowed objects; it now includes an empty
  object **only for its owner**, surfacing auto-created objects without leaking objects whose every
  property is read-denied (the listing ⊆ readable invariant holds, since an owner can read their own
  object).

## Consequences

- The user-facing gap closes: in `strict` you cannot deploy `zzz:yyy` without `zzz`; in `auto-create`
  the object becomes real and discoverable; `implicit` is byte-for-byte the old behavior and stays the
  default, so bootstrap, `spike-smoke`, and conformance are unchanged out of the box.
- **The object owner owns its verb table (coupled modes), with no escalation.** Deploying on an existing
  object requires owning it, *and* the cascade is fail-closed, so two independent guards uphold the
  property: a caller can never delete a verb through the cascade that they could not delete directly —
  the deploy/update gate keeps verb-owner == object-owner for the common case, and even when a divergence
  does arise (an `implicit`-then-coupled mode change on a durable store, a `write:public` shadow-create,
  or a `PUT :policy` owner-transfer) the fail-closed cascade refuses rather than escalating. The
  trade-off: an object carrying a foreign-owned verb cannot be deleted until that verb is removed/
  reassigned — an acceptable, safe failure mode.
- `Store` gains `delete_attrs` (both backends; `FsStore` prunes `objects.json` + the per-process cache,
  resolving the ADR-0028 append-only-index follow-up). The cross-process index race ADR-0028 noted is
  unchanged in kind; a DELETE-prune self-heals on the next write, acceptable for v1.
- The frozen WIT contract is untouched — this is an HTTP/storage policy, not a guest capability.
- Advertised in discovery (`service.objectBinding` + the `object-binding` feature token), enumerated in
  the x-restact schema (`objectBindingMode` $def + `serviceConfig.objectBinding`), specified in the
  draft (§Object binding), exercised in `scripts/object-binding-test.sh` and host integration tests
  (incl. SEC-1/2/3 regressions), and gated in the conformance suite (a discovery check).
- **Object-creation is quota-bounded (review SEC-3/R-1).** A deploy that would MINT a new object
  (`auto-create`) is metered AND **refused (`429`) when the tenant is over its call quota** — checked
  before the deploy, so it neither runs nor creates anything; a re-deploy onto an existing object is not
  a mint and is unaffected. So under a configured `RESTACT_QUOTA_CALLS` an attacker cannot squat objects
  even with valid components.
- **Deferred hardening (post-review).** Two lower-priority items remain: (a) a **global/tenant
  object-count cap** for the *quota-unset* default (where, as for the data plane generally, writes are
  unbounded); the `objects.json` index would also want sharding/KV at very large counts (review
  PERF-3/5); and (b) **batching the cascade's per-verb `deployments.json` rewrite** into a single write
  for an object with many verbs. Neither affects correctness or the security posture.

## Alternatives considered

- **Per-verb requirement (mirroring the per-verb consistency minimum).** Rejected: the need is a
  deployment policy of the *server* (a MOO is a MOO for every verb), and a verb demanding "I must be
  bound to a real object" adds schema + enforcement surface for little gain. Kept server-only.
- **Strict as the default.** Rejected: it would break the spec's explicit FaaS allowance and ~10
  bootstrap/conformance flows that deploy verbs before (or without) object data.
- **Gating against the exact binding path including the wildcard.** Rejected: a pattern like
  `counters/{id}` is not itself an addressable object and could never satisfy the gate; the concrete
  ancestor is the deepest path that can actually exist.


## Amendment (restact#282, ADR-0113): the default depends on authentication

`implicit` is no longer the default everywhere. A host with authentication configured (an HS256
secret, an OIDC verifier or a trusted identity header) defaults to `strict`; an explicit `implicit`
there is honored with a boot `warning:`, and an unrecognized value falls back to `strict`. A host with
no authentication still defaults to `implicit`. "Strict as the default" above was rejected for the
backward-compatible anonymous posture, which is unchanged.
