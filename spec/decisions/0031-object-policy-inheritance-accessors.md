# ADR-0031 — Object-level policy, property value inheritance, and accessor-verb dispatch

- Status: accepted
- Date: 2026-06-07

## Context

CRUD on the bare-object data plane ([ADR-0023](0023-object-data-capability.md)) had three gaps that
made permissions inconsistent and kept REST access and verb-mediated access on slightly different
rails:

1. **No object-level read gate.** `PUT`/`DELETE /v1/<obj>` enforced ownership (`$owner`,
   first-writer-owns) plus per-property write ACLs, but **`GET` had no object-level gate** — every
   public-read property was world-readable and there was no way to make an *object* private. The only
   system field was `$owner`; there was no object policy at all. The "full object-level policy" was
   the named remaining increment in `DEFERRED.md`.
2. **No value inheritance.** `registry.resolve_property` already inherits a property's *declaration*
   (scope/`final`/ACL) down the path hierarchy ([ADR-0020](0020-declared-data-properties.md)), but
   **values never inherited** — `GET /v1/docs/123` returned only `docs/123`'s own stored keys. The
   `default` field on a property declaration was round-tripped on the wire and **never read back** —
   dead metadata.
3. **Accessor verbs were specified but unbuilt.** The draft (§Active Properties,
   [ADR-0012](0012-active-properties-accessor-verbs.md)) and the `x-restact` schema already **reserve**
   `get`/`list`/`create`/`update`/`set`/`delete` with a `role`/name/kind contract, and say bare-path
   dispatch to a defined `:get` is "OPTIONAL, server-selected, default off." The host never dispatched
   to them and never enforced the reserved-name/kind rules; `handle_v1` routed every bare object path
   straight to stored data.

The data plane (`data.rs`) and the `object` capability (`props.rs`) also each enforced
scope/ACL/`final`, so "the same behavior whether you touch an object via REST or via a verb" was a
goal, not a guarantee.

## Decision

Add three layered, optional, backward-compatible capabilities. The unifying idea: **the object is
the entity, and a small number of *standard verbs* (accessors) are the canonical CRUD path** — but
when no accessor is deployed, the same object-level policy and property semantics apply to the stored
representation, so REST and verb access agree by construction.

### 1. Object-level policy (`$policy`) — feature `object-policy`

A reserved object attribute **`$policy`** holds a baseline authorization policy
`{ read, write, delete }`, each a list of the canonical subject matchers
([ADR-0007](0007-authorization-policy-with-moo-profile.md)): `public`/`owner`/`sub:`/`role:`/`scope:`/
`claim:`. It is stored next to `$owner`, never appears in the representation, and is set by the object
owner through the data plane — `$policy` is the **one** `$`-prefixed field a client may write (a
documented exception to the reserved-field rule), gated by the object's current `write` policy (or the
first-writer rule on an unowned object). A malformed policy (unrecognized matcher) is a `400`,
fail-closed (`Subject::Never`).

`ObjectPolicy::default()` reproduces **today's behavior exactly**: `read=[public]`, `write=[owner]`,
`delete=[owner]`, with `owner` resolving against `$owner`. So the object-level gate is transparent
until an owner sets a restrictive `$policy`. Enforcement:

- **read** gates `GET` (and the `GET /v1` listing, which is built on `object_get`); a denial reads as
  `404` (absent-indistinguishable — no existence oracle, consistent with per-property read denials).
- **write** governs *undeclared* properties (and `$policy` itself); the default reproduces
  first-writer-owns. **Declared** properties keep their own authoritative write ACL (ADR-0023), so
  role/scope delegation works independent of object ownership.
- **delete** gates `DELETE`, enforced inside `object_delete` under the object lock (atomic with the
  delete; the coupled-mode verb cascade, ADR-0030, is unchanged).

The read gate is a **hard outer gate** (object must allow *and* the per-property ACL must allow), so
making an object private hides every property; the write gate is the **baseline for undeclared
state**, which a declared property's ACL overrides — reads default-expose (so you need a gate to
hide), writes default-restrict (so declaration is how you open up).

**Reading it back — feature `object-policy-read` (shipped).** `$policy` stays out of the
representation, but a manager can read it through a metadata channel rather than re-deriving it blindly:
`GET /v1/<obj>?meta=policy` returns the **effective** policy as `{ owner, read, write, delete }` wire
tokens (defaults filled for any dimension `$policy` left unset). The read is gated on **manage
authority** — the same `write` policy that governs *setting* `$policy` — so "if you can change it, you
can read it" (read-before-write); the owner and any delegated `role:`/`scope:`/`sub:` manager qualify,
while everyone else (and a non-existent object) gets `404`, absent-indistinguishable, no
existence/authorization oracle. This is structurally *like* the verb `:policy`/`:meta` sub-resources —
object-level metadata lives on a side channel, never in the noun's representation (concepts §13) — but it
is **not a verbatim mirror, by design**: the verb `:policy` GET is a **read** gate that returns
`401`/`403` on denial (a verb's existence is already public via discovery), whereas this object channel
is a **manage (write)** gate that returns `404` on denial, chosen so a policy read leaks no existence or
authority signal on an object. **Do not "harmonize" the two** — switching this channel to a read-gate or
a `403` would reintroduce an oracle. A **query** channel is used (not `obj:policy`, which the dispatcher
would parse as invoking a verb named `policy`), following the data plane's existing `?input=`/`?pageSize`
convention; the representation GET is byte-unchanged. An unknown `?meta=` facet is a `400`. (A `raw` view
that distinguishes an explicitly-default dimension from an unset one remains future work.)

### 2. Property value inheritance (`inherit`) — feature `property-inheritance`

A new per-property boolean **`inherit`** (default false). When set, reading a concrete object that
lacks the property locally falls back to the **nearest ancestor's stored value** (walking the path
hierarchy `docs/123 → docs`), then to the declared **`default`** — promoting the formerly-dead
`default` field to the base case. When false (the default) nothing inherits, so plain REST is
unaffected; undeclared properties never inherit. `inherit` is meaningful only for `instance` scope
(a `shared` property already has one value) and is rejected on a `shared` declaration.

Inheritance is applied identically on both read paths because both go through one store-aware helper
(`data::inherited_value`): the REST data plane fills inherited values in `object_get` (no guest lock
held), and the verb path **seeds them into the snapshot** in `invoke_core` — during the brief
snapshot phase, before the guest runs — so `object.get`/`get-at` return the same values without making
the pure `prop_read` decision logic store-aware. This preserves ADR-0023's deadlock-safety rule (no
store lock across a guest run or nested compose).

**Existence is "has its own stored data"; inheritance only *enriches* an existing object.** An object
exists on the data plane iff it has its own stored attributes (the same notion the `GET /v1` listing
uses — `Store::list_objects` enumerates only objects with stored state). Inheritance fills in *unset
declared properties on objects that already exist*; it must **never** make a never-created path
readable just because some ancestor/prototype declares an `inherit` property with a `default`.
`ExecCtx::read_object` enforces this with an early `attrs.is_empty() → None` guard *before* the
inheritance loop, so `GET /v1/<phantom>` is a `404` (and an `Accept: text/event-stream` subscribe on it
`404`s too — the SSE gate runs through the same `object_get`), consistent with the listing. The same
existence gate applies to the **`object` capability** for FOREIGN paths: `object.get-at` resolves an
inherited value only when the target has its own stored data (`!attrs.is_empty()`), and
`object.shape`/`shape-at` derive their `properties` from `read_object`, so neither exposes an
inheritance/existence oracle the data plane would not. **Asymmetry by design:** a verb reading its OWN
bound `this` via `object.get` still sees inherited defaults even on a never-stored path, because the
snapshot is built for a *deliberate invocation on that path* (`GET /v1/<path>:verb`), not an existence
probe — the data plane and the run-as-caller capability draw the existence line at the same place
(stored data) for everything except the verb's own bound object, which is in scope by virtue of being
invoked. *(This corrected an earlier regression where the merge of the local + inherited maps dropped
the original `attrs.is_empty()` short-circuit, making `GET /v1/<any-descendant-of-a-prototype>` return
`200` for never-created paths.)*

### 3. Accessor-verb dispatch — features `active-properties` + `bare-path-accessor-dispatch`

A bare-object CRUD request dispatches to a defined accessor verb, **on by default**
(`RESTACT_ACCESSOR_DISPATCH=off` disables it as a kill-switch; advertised as `service.accessorDispatch`):

| Method | Accessor | Kind |
|---|---|---|
| `GET` | `get` | function |
| `PUT` / `PATCH` | `update` | action |
| `POST` | `create` | action |
| `DELETE` | `delete` | action |

(`set` = single-property write and `list` = collection enumeration are reserved but not yet
dispatched — **now dispatched in [ADR-0037](0037-set-list-accessors.md)**: `PATCH`→`:set` (generalized
to a partial/property write) then `:update`, and `GET`→`:get` then `:list`.) If the accessor resolves
(ancestry walk, like any verb), the request is invoked through
the **ordinary verb path** (`invoke_op`/`invoke_action`) — inheriting its `execute` policy,
capabilities, composition, shared budget, cycle/depth bounds, idempotency, and async — and its result
becomes the response. If no accessor resolves, the request falls through to the stored-data engine
unchanged. So "on by default" is safe: dispatch only activates once an accessor is *deployed*, and the
reserved names were never usable as application verbs.

This is where the **layering** closes: object-level authorization is the baseline `$policy` with no
code, **or** the accessor verb's own `execute` policy with code — when a CRUD request dispatches to an
accessor, that verb's policy governs (it is the verb being invoked), overriding the baseline gate.

The host now **enforces** the reserved-name/kind contract the schema already specified: deploying
`get`/`list` requires a function, `create`/`update`/`set`/`delete` an action, else `400`
(`DeployError::InvalidAccessor`). This is what makes on-by-default dispatch safe — a `get` verb is
guaranteed to be the GET-safe function the dispatcher invokes.

## Rationale

- **One engine, two front doors.** The atomic decision primitives (`PropAcl`/`PropScope`/`final`/
  `ObjectPolicy`/`inherited_value`) are shared, so REST and verb access enforce the same semantics.
  The data plane resolves each stored key's declaration individually (a concrete object's keys may be
  declared by *different* verbs with different owners), which `prop_read`'s single-owner aggregate
  can't express — but both compose the same primitives, so behavior matches.
- **Safe by default, powerful by declaration.** `$policy`/`inherit`/accessors all default to exactly
  today's behavior; opting in is an explicit, discoverable act (a policy doc, an `inherit` flag, a
  deployed accessor). The conformance core and existing deployments are unchanged.
- **No new core machinery for accessors.** Routing dispatch through the existing invoke path means
  composition, budget, attenuation, idempotency, and async are inherited for free — the central
  elegance over a bespoke handler.

## Consequences

- `policy.rs` gains `ObjectPolicy` + `PropertyDef.inherit`; `store.rs` gains
  `PropertyDefRecord.inherit`, `ObjectPolicyRecord`, and `object_policy_from_attrs`; `registry.rs`
  gains `effective_properties`; `data.rs`/`data_plane.rs` gain the three gates, the `$policy`
  carve-out, and the inheritance read; `wasm_exec.rs` seeds inherited values in the snapshot and
  honors `inherit` in `get-at`; `deploy.rs` validates accessor name/kind; `main.rs` dispatches +
  `RESTACT_ACCESSOR_DISPATCH`; `discovery.rs` advertises the features + `accessorDispatch`.
- **Process-isolation parity is automatic, no wire change.** `$policy` rides in the same per-object
  attrs map as `$owner`, read parent-side by `object_get`/`put`/`delete` (which `ProcessExecutor`
  delegates to `inner`); an accessor verb runs in the worker like any verb, reaching storage via its
  granted `object` capability. `WireRequest`/`WireResponse` are untouched.
- **Frozen WIT untouched.** This is host policy/resolution/dispatch + a new `dataProperty` field and
  feature tokens — no guest-facing capability change. `wit/` is byte-unchanged.
- **`x-restact` schema** adds `dataProperty.inherit`, the `object-policy`/`property-inheritance`
  feature tokens (the `active-properties`/`bare-path-accessor-dispatch` tokens and the accessor
  `role`/name/kind validation were already present), and `serviceConfig.accessorDispatch`.

## Still deferred

`set` (single-property) and `list` (collection-enumeration) accessor dispatch; ownership
transfer/grant and a richer canonical *object* policy beyond `{read,write,delete}`; a `raw` `$policy`
read (the `?meta=policy` channel above returns the *effective* policy, so an explicitly-default
dimension is indistinguishable from an unset one); cross-verb-ancestor-declared inheritance in the verb
path (the verb path keys inheritance off the resolved verb's own declarations, matching the existing
`ObjData.props` model). Tracked in `DEFERRED.md`.

## Verification

`spike-smoke.sh` and a new `accessor-test.sh` exercise the object read gate (`$policy.read` → `404`),
`$policy` write authority + malformed-policy `400`, delete via `$policy.delete`, value inheritance
(ancestor value, local override, `default` base case, non-`inherit` untouched), accessor dispatch
(`:get` serves a computed body, `:create` makes `POST` work, fall-through serves stored data), and the
deploy-time accessor name/kind `400` — green on **both** executor backends (in-process +
`RESTACT_ISOLATION=process`). Unit tests cover `ObjectPolicy` (default-equals-today), the `inherit`
round-trip, `$policy` parse/fail-closed, `effective_properties`, and `ancestor_paths`.

## Amendment (restact#279): root-bound reserved accessors are operator-only

Accessor resolution walks up to the service root, and the root is exempt from the object-binding
ownership gate, so any authenticated principal could bind a reserved accessor at `:get`/`:update`/…
and capture every bare data-plane request that has no more specific accessor, running as the
caller. The host now refuses (`403`, problem+json) creating or replacing a reserved accessor
(`get`, `list`, `create`, `update`, `set`, `delete`) at the unbound service root — via deploy,
`PUT :verb/code` or rollback — unless auth is off or the caller matches the `RESTACT_ADMIN_RESET`
operator matcher. It applies in every binding mode; with no operator configured nobody may.
This is host policy within the latitude the draft leaves a server (§Active Properties lets a server
dispatch by default; it does not oblige it to accept the verb from any principal), so it is not a
standard change and has no conformance check.

Scope extension: "root scope" is the service root OR a route whose first segment is a wildcard
(`{id}:get`, `{id}/x:get`), which matches every top-level object, and the refused names are the
reserved accessors AND the lifecycle hooks (`onCreate`, `onChange`, `onDelete`): a root-scope hook
sees every creation's path and creator. Same operator rule, every binding mode, auth-on only, on
deploy, `PUT :verb/code` and rollback. Owned-object hooks (`obj:onCreate`) are unaffected. Not
covered: non-root ancestors an attacker does not own under `implicit` binding (the implicit-binding
model itself).

Fix round (security review of the above, restact#284): (a) root scope is decided by
`registry::concrete_ancestor(route).is_none()`, the registry's own parse, and a non-canonical object
path (empty segment, leading or trailing `/`, also after percent-decoding) is `400 invalid-input` at
deploy and on every `:verb/<prop>` route for every caller, because the registry drops empty segments
and `/:get`, `//:get`, `/{id}:get` otherwise aliased root scope past the gate under `implicit`
binding. No new problem type: `invalid-input` is the host's existing validation code. (b) The operator
may `DELETE :code` of any root-scope verb on an auth-on host (the only clean-up for a registration that
predates the gate; `/admin/reset` is not the remedy); find one with `GET /v1/:onCreate/meta` or
discovery. (c) `PUT :verb/props` at root scope is operator-only (`403` otherwise): a declared property
ACL resolves registry-wide and replaces the object-level `$policy.write`, so a root declaration
reshaped every object. Whether a declared ACL may ever widen past `$policy.write` is an open
interpretation question tracked in restact#284. `RESTACT_ACCESSOR_DISPATCH=off` does not stop hooks;
`RESTACT_LIFECYCLE_HOOKS=off` is the hook stopgap. Not covered: restact#282.


## Amendment (restact#284, ADR-0112): a declared ACL only narrows; inherited values are read-gated

"Declared properties keep their own authoritative write ACL" and "which a declared property's ACL
overrides" are withdrawn: a declared member needs the object's own grant and its ACL. Value
inheritance now needs the caller's read on the ancestor that holds the value (an unreadable ancestor
reads as absent). The #279 amendment's root-`:props` gate stays, now because a root declaration can
still narrow, hide a member, make it `final` or inject a default across every object; restact#284 is
resolved by ADR-0112 and restact#282 by ADR-0113.
