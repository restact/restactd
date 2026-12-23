---
status: accepted
supersedes: [40]
summary: >-
  Three layered, optional capabilities make the object the entity: an owner-settable object `$policy`
  (`{read,write,delete}`, readable via `?meta=policy`), opt-in per-property value `inherit` (with a
  `default` base case), and accessor-verb dispatch of bare-object CRUD (`:get`/`:list`/`:update`/`:set`/
  `:create`/`:delete`). Root-scope verbs are operator-only under auth. A declared ACL only narrows.
---
# ADR-0031 — Object-level policy, property value inheritance, and accessor-verb dispatch

Amended by [ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md): a governed object's $policy is managed by the nearest marked anchor above it alone, so the "and, for an anchor that is itself governed, its own owner too" clause no longer holds.

## Context

CRUD on the bare-object data plane ([ADR-0023](0023-object-data-capability.md)) had three gaps that
kept REST access and verb-mediated access on different rails:

1. **No object-level read gate.** `PUT`/`DELETE /v1/<obj>` enforced ownership (`$owner`,
   first-writer-owns) plus per-property write ACLs, but `GET` had no object-level gate: every
   public-read property was world-readable and there was no way to make an *object* private.
2. **No value inheritance.** `registry.resolve_property` inherits a property's *declaration*
   (scope/`final`/ACL) down the path hierarchy ([ADR-0020](0020-declared-data-properties.md)), but
   values never inherited, and the `default` field of a declaration was never read back.
3. **Accessor verbs were specified but unbuilt.** The Objects draft (§Active Properties,
   [ADR-0012](0012-active-properties-accessor-verbs.md)) and the `x-restact` schema reserve
   `get`/`list`/`create`/`update`/`set`/`delete` with a `role`/name/kind contract, and make bare-path
   dispatch to a defined `:get` "OPTIONAL, server-selected". The host never dispatched to them.

The data plane (`data.rs`) and the `object` capability (`props.rs`) also each enforced
scope/ACL/`final`, so "the same behavior via REST or via a verb" had to be made structural.

## Decision

Three layered, optional, backward-compatible capabilities. The unifying idea: **the object is the
entity, and a small number of *standard verbs* (accessors) are the canonical CRUD path** — but when no
accessor is deployed, the same object-level policy and property semantics apply to the stored
representation, so REST and verb access agree by construction.

### 1. Object-level policy (`$policy`) — feature `object-policy`

A reserved object attribute **`$policy`** holds a baseline authorization policy
`{ read, write, delete }`, each a list of the canonical subject matchers
([ADR-0007](0007-authorization-policy-with-moo-profile.md)):
`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:` (ADR-0032) and the per-instance `prop:`
(ADR-0042). It is stored next to `$owner`, never appears in the representation, and is set by the
object owner through the data plane — `$policy` is the **one** `$`-prefixed field a client may write
(a documented exception to the reserved-field rule), gated by the object's current `write` policy. An
ownerless object's `$policy` write is gated as if `anonymous` owned it (ADR-0111); under
`RESTACT_POLICY_INHERITANCE=1` a governed descendant's `$policy` is gated by the anchor owner
(ADR-0062/0064). A malformed policy (unrecognized matcher) is a `400`, fail-closed (`Subject::Never`). A stored `$policy`
that does not parse at all is deny-all, even with inheritance off (ADR-0062, restact#205).

`ObjectPolicy::default()` is `read=[public]`, `write=[owner]`, `delete=[owner]`, with `owner`
resolving against `$owner`, so the gate is transparent until an owner sets a restrictive `$policy`.

- **read** gates `GET` (and the `GET /v1` listing, which is built on the same read); a denial reads as
  `404` (absent-indistinguishable — no existence oracle).
- **write** governs *undeclared* properties (and `$policy` itself). A **declared** property needs the
  object's own write grant **and** its ACL: the declared ACL can only **narrow**, never widen or
  override the object gate (ADR-0112). `owner` in a property ACL is the object's `$owner`.
- **delete** gates `DELETE`, enforced inside `object_delete` under the object lock (atomic with the
  delete; the coupled-mode verb cascade, ADR-0030, is unchanged).

The read gate is a **hard outer gate** (object must allow *and* the per-property ACL must allow), so
making an object private hides every property. Reads default-expose (so you need a gate to hide),
writes default-restrict.

**Reading it back — feature `object-policy-read`.** `GET /v1/<obj>?meta=policy` returns the
**effective** policy as `{ owner, read, write, delete }` wire tokens (defaults filled for any
dimension `$policy` left unset); `&raw=1` returns the stored policy instead (ADR-0034). The read is
gated on **manage authority** — the same `write` policy that governs *setting* `$policy` — so the
owner and any delegated `role:`/`scope:`/`sub:` manager qualify, while everyone else (and a
non-existent object) gets `404`, with no existence or authorization oracle. **Do not "harmonize"
this with the verb `:policy` GET**: that is a **read** gate returning `401`/`403` (a verb's existence
is already public via discovery), whereas this object channel is a **manage (write)** gate returning
`404` so a policy read leaks no existence or authority signal. A **query** channel is used (not
`obj:policy`, which the dispatcher would parse as invoking a verb named `policy`); the representation
GET is byte-unchanged. An unknown `?meta=` facet is a `400`.

**Amendment (2026-11-11):** the read-back is no longer gated on the `write` policy. `$policy` is set
only by the object's owner (an ownerless object is owned by `anonymous`; under inheritance a governed
object takes its nearest marked anchor's owner (and, for an anchor that is itself governed, its own owner too)), with no `write` grant involved, and `?meta=policy`
answers exactly that principal. Anyone else, and an anonymous caller once authentication is
configured, gets `404`. A delegated `role:`/`scope:`/`sub:` manager no longer qualifies.

### 2. Property value inheritance (`inherit`) — feature `property-inheritance`

A per-property boolean **`inherit`** (default false). When set, reading a concrete object that lacks
the property locally falls back to the **nearest ancestor's stored value** (walking
`docs/123 → docs`), then to the declared **`default`** (the base case of the `default` fallback
ADR-0040 introduced). When false nothing inherits, so plain REST is unaffected; undeclared properties
never inherit. `inherit` is meaningful only for `instance` scope and is rejected on a `shared`
declaration. A declared `default` is never read for a non-`inherit` or `shared` member (ADR-0040
amendment, 2026-11-08). **An inherited value needs the caller's read on the ancestor that holds it**; an
unreadable ancestor reads as absent (ADR-0112).

Inheritance is applied identically on both read paths through one store-aware helper
(`inherited_value_for`): the REST data plane fills inherited values in `object_get` (no guest lock
held), and the verb path **seeds them into the snapshot** in `invoke_core` — during the brief snapshot
phase, before the guest runs — so `object.get`/`get-at` return the same values without making the pure
`prop_read` decision logic store-aware. This preserves ADR-0023's deadlock-safety rule.

*Note (2026-10-19, ADR-0112 Amendment, restact#407): `inherited_value_for` is replaced by a walk
that evaluates the member ACL at the ancestor holding the value. The verb snapshot no longer seeds
inherited values or defaults into the object's attributes. It keeps holder-admitted values in a
separate map, and the bound `get` falls back to the gated default as before. Where this ADR names
`inherited_value_for` or snapshot seeding (here, Rationale, Consequences), it describes the code
before that amendment.*

**Amendment (2026-12-23, restactd#2360):** the values one read inherits, with the declared defaults it
uses, may take at most 32 MiB once parsed (the host's estimate). Past that the read answers `507`
`memory-limit`. See the amendment of the same date in [ADR-0112](0112-property-acl-only-narrows.md).
Accepted by Christopher Byrd, 2026-12-23.

**Existence is "has its own stored data"; inheritance only *enriches* an existing object.** An object
exists on the data plane iff it has its own stored attributes (the same notion as `GET /v1`).
Inheritance fills unset declared properties on objects that already exist; it must **never** make a
never-created path readable because some ancestor declares an `inherit` property with a `default`.
`ExecCtx::read_object` enforces this with an early `attrs.is_empty() → None` guard *before* the
inheritance merge, so `GET /v1/<phantom>` is `404` (and an SSE subscribe on it too). The same gate
applies to the `object` capability for FOREIGN paths: `get-at` resolves an inherited value only when
the target has its own stored data, and `shape`/`shape-at` derive from `read_object`. The bound `this`
follows the same rule on every tier (Wasm, JS, Python, accessor dispatch, native): a verb's `object.get`
on an object with no stored data reads absent, with no inherited value and no declared `default`.
**Amendment (2026-11-09):** this replaces an earlier asymmetry that let the bound `get` of a never-stored
path see inherited values and defaults. The invocation's own uncommitted writes count toward existence:
once the verb has `set` a member on its bound object, its later reads of that object inherit and default
as usual, resolved lazily because the snapshot cannot know the write is coming.

### 3. Accessor-verb dispatch — features `active-properties` + `bare-path-accessor-dispatch`

A bare-object CRUD request dispatches to a defined accessor verb, **on by default**
(`RESTACT_ACCESSOR_DISPATCH=off` is a kill-switch; advertised as `service.accessorDispatch`). Per
method, candidates are tried in preference order and the first deployed wins
(`accessor_for_method` in `server/dispatch.rs`; ADR-0037 added `set`/`list`, feature `set-list-accessors`):

| Method | Accessors tried | Kind |
|---|---|---|
| `GET` | `get`, then `list` (collection enumeration) | function |
| `PUT` | `update` | action |
| `PATCH` | `set` (partial/property write), then `update` | action |
| `POST` | `create` | action |
| `DELETE` | `delete` | action |

If the accessor resolves (ancestry walk, like any verb), the request is invoked through the **ordinary
verb path** (`invoke_op`/`invoke_action`) — inheriting its `execute` policy, capabilities,
composition, shared budget, cycle/depth bounds, idempotency and async — and its result becomes the
response. If none resolves, the request falls through to the stored-data engine unchanged, so "on by
default" is safe: dispatch activates only once an accessor is *deployed*.

The layering closes here: object-level authorization is the baseline `$policy` with no code, **or**
the accessor verb's own `execute` policy with code — when a CRUD request dispatches to an accessor,
that verb's policy governs, overriding the baseline gate.

The host **enforces** the reserved-name/kind contract: deploying `get`/`list` requires a function,
`create`/`update`/`set`/`delete` an action, else `400` (`DeployError::InvalidAccessor`). This makes
on-by-default dispatch safe — a `get` verb is guaranteed to be the GET-safe function the dispatcher
invokes.

### 4. Root-scope verbs are operator-only

Accessor resolution walks up to the service root, and the root is exempt from the object-binding
ownership gate, so without a rule any authenticated principal could bind a reserved accessor at the
root and capture every bare data-plane request, running as the caller.

- **Root scope** is the unbound service root OR a route whose first segment is a wildcard (`{id}:get`,
  `{id}/x:get`); it is decided by `registry::concrete_ancestor(route).is_none()`, the registry's own
  parse.
- **Refused names** at root scope: every verb name. The reserved accessors and the lifecycle hooks
  (`onCreate`, `onChange`, `onDelete`) are the sharpest cases (a root-scope hook sees every
  creation's path and creator), but any verb bound at the root is reachable from every object.
  Creating or replacing one (deploy, `PUT :verb/code`, rollback) is `403` unless auth is off or the
  caller matches the `RESTACT_ADMIN_RESET` operator matcher (never a path-scoped sub-token or a delegated request: ADR-0109 D7, restact#285). It applies in every binding mode; with
  no operator configured nobody may. Verbs and hooks bound to an owned object (`obj:onCreate`) are unaffected.
  **Amendment (2026-11-24, restact#197):** the root-scope operator is a subject named by a `sub:<id>` entry of
  `RESTACT_ADMIN_RESET`, compared as the `sub:` matcher compares it, never `sub:anonymous` or an empty id. A `role:`,
  `group:`, `scope:`, `claim:` or `public` entry of that list admits `/admin/reset` and nothing at root scope. The
  same subject list decides every root-scope operator act below (deploy, `PUT :code`, rollback, `:props`, the
  operator's `DELETE`), and the refusal never depends on stored state: it is decided before the verb is looked up.
- **Non-canonical paths.** An object path with an empty segment, or a leading or trailing `/` (also
  after percent-decoding), is `400 invalid-input` at deploy and on every `:verb/<prop>` route for
  every caller: the registry drops empty segments, so `/:get`, `//:get`, `/{id}:get` would otherwise
  alias root scope past the gate.
  **Amendment (2026-11-17, restactd#1482):** `/a/:x` is first rewritten to `/a:x` (draft, Addressing) and is not such a path; it
  reaches this gate as its canonical form (`{id}/:get` is `{id}:get`, `403` to a non-operator). A leading `:verb`
  or one after an empty segment is never joined, so `/:get`, `//:get` and `a//:x` stay refused.
- **Operator clean-up.** The operator may `DELETE :code` of any root-scope verb on an auth-on host
  (find one with `GET /v1/:onCreate/meta` or discovery). The core draft's "Verbs at Root Scope" section permits
  this (a MAY, restact#197): a server may let an operator subject remove a verb at root scope without that verb's
  `write` authority, because removal introduces no code.
- **Root `:props`.** `PUT :verb/props` at root scope is operator-only (`403` otherwise): a declared
  property ACL resolves registry-wide, so a root declaration can still narrow, hide a member, make it
  `final` or inject a default across every object.
- **Not covered:** a non-root ancestor an attacker does not own, under `implicit` binding, can still
  host a captured accessor; the root-scope gate is root-only. [ADR-0113](0113-authenticated-host-defaults-to-strict-binding.md) D7 covers that case.
- `RESTACT_ACCESSOR_DISPATCH=off` does not stop hooks; `RESTACT_LIFECYCLE_HOOKS=off` does.

*Note (2026-10-20, restact#469): the operator-only rule covers every verb name at root scope, not only
the reserved accessors and hooks. A root-scope verb of any name is reachable from every object, and
the root is exempt from the ownership gate, so on an auth host deploy, `PUT :verb/code` and rollback
there answer `403` to anyone but the operator, with a fixed refusal text per case. Where this section names
only accessors and hooks, it describes the code before that amendment. The decision is made before
the existence lookup, so a not-yet-deployed root verb is refused rather than `404`.*

This is host policy within the latitude the draft leaves a server, so it is not a standard change and
has no conformance check.

## Rationale

- **One engine, two front doors.** The atomic decision primitives (`PropAcl`/`PropScope`/`final`/
  `ObjectPolicy`/`inherited_value_for`) are shared, so REST and verb access enforce the same
  semantics. The data plane resolves each stored key's declaration individually (a concrete object's
  keys may be declared by *different* verbs with different owners), which `prop_read`'s single-owner
  aggregate can't express — but both compose the same primitives.
- **Safe by default, powerful by declaration.** `$policy`/`inherit`/accessors all default to exactly
  the plain behavior; opting in is an explicit, discoverable act.
- **No new core machinery for accessors.** Routing dispatch through the existing invoke path means
  composition, budget, attenuation, idempotency and async are inherited for free.

## Consequences

- `policy.rs` gains `ObjectPolicy` + `PropertyDef.inherit`; `store.rs` gains `PropertyDefRecord.inherit`,
  `ObjectPolicyRecord` and `object_policy_from_attrs`; `registry.rs` gains `effective_properties`;
  `data.rs`/`data_plane.rs` gain the three gates, the `$policy` carve-out and the inheritance read;
  `wasm_exec.rs` seeds inherited values in the snapshot and honors `inherit` in `get-at`; `deploy.rs`
  validates accessor name/kind; `server/dispatch.rs` dispatches; `discovery.rs` advertises the features.
- **Process-isolation parity is automatic, no wire change.** `$policy` rides in the same per-object
  attrs map as `$owner`, read parent-side; an accessor verb runs in the worker like any verb.
- **Frozen WIT untouched.** Host policy/resolution/dispatch + a new `dataProperty` field and feature
  tokens; no guest-facing capability change.
- **`x-restact` schema** carries `dataProperty.inherit`, the `object-policy`/`property-inheritance`
  feature tokens and `serviceConfig.accessorDispatch`.

## Residual

Cross-verb-ancestor-declared inheritance in the verb path is not supported: the verb path keys
inheritance off the resolved verb's own declarations (the `ObjData.props` model).
