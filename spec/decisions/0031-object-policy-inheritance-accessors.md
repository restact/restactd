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

See also [ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md): a governed object's `$policy` is managed by the nearest marked anchor above it alone.

## Context

CRUD on the bare-object data plane ([ADR-0023](0023-object-data-capability.md)) had three gaps that
kept REST access and verb-mediated access on different rails:

1. **No object-level read gate.** `PUT`/`DELETE /act/<obj>` enforced ownership (`$owner`,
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
`{ read, write, delete }`, with an optional `list` ([ADR-0228](0228-a-separate-list-permission.md)), each a list of the
canonical subject matchers
([ADR-0007](0007-authorization-policy-with-moo-profile.md)):
`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:` (ADR-0032) and the per-instance `prop:`
(ADR-0042). An optional fourth list, `publish`, takes the same matchers and entries that name the code
([ADR-0223](0223-who-may-publish-to-a-topic.md)). The policy is stored next to `$owner`, never appears in
the representation, and is set only by the object owner through the data plane — `$policy` is the **one** `$`-prefixed field a client may write
(a documented exception to the reserved-field rule), with no `write` grant involved. An ownerless object
is owned by `anonymous` (ADR-0111); under `RESTACT_POLICY_INHERITANCE=1` a governed object's `$policy`
belongs to the owner of its nearest marked anchor
(ADR-0062/0064, [ADR-0200](0200-nested-anchor-policy-managed-by-anchor-above.md)). A stored `$policy`
that does not parse at all is deny-all, even with inheritance off (ADR-0062, restact#205).

A `$policy` names `read`; an omitted `write` or `delete` is `[owner]`. Each list holds 1 to 64 entries of
at most 512 bytes, and none is empty: an owner who wants to admit nobody else writes `[owner]`. A write
whose `$policy` breaks this, or holds a matcher or member the host does not know, is a `400` that names the
list or the member, and nothing of it is stored. A stored record is read closed: a list that is absent or
empty is `[owner]`, `read` included, and an unrecognized matcher is `Subject::Never`.

An object without a `$policy` has the default `read=[owner]`, `write=[owner]`, `delete=[owner]`, with
`owner` resolving against `$owner`. One with no recorded owner, or one `anonymous` owns, has
`read=[public]`. A folder can hand its readers down to an object without a `$policy`
([ADR-0226](0226-new-objects-are-private.md)).

A `$policy` on somebody else's object names `read`, `write` and `delete`; one that leaves a list out is a
`400` that names the list. Only a marked anchor's owner can write one
([ADR-0062](0062-prefix-inherited-object-policy.md)). `owner` in it is the object's own owner, often the
person who created the object, so an omitted list would give that person, or every anonymous caller where
the owner is `anonymous`, an access nobody wrote down. Ownership is judged on the row the write would
store: a creating write is its caller's own, and an object with no recorded owner is `anonymous`'s. The
check runs under the object's lock, after the permission checks and the preconditions, so a caller who may
not set the `$policy` still gets the `403` or `404` and learns nothing from it.

- **read** gates `GET` (and the `GET /act` listing, unless the policy has a `list` of its own); a denial reads as
  `404` (absent-indistinguishable — no existence oracle).
- **write** governs *undeclared* properties. A **declared** property needs the
  object's own write grant **and** its ACL: the declared ACL can only **narrow**, never widen or
  override the object gate (ADR-0112). `owner` in a property ACL is the object's `$owner`.
- **delete** gates `DELETE`, enforced inside `object_delete` under the object lock (atomic with the
  delete; the coupled-mode verb cascade, ADR-0030, is unchanged).

The read gate is a **hard outer gate** (object must allow *and* the per-property ACL must allow), so
making an object private hides every property. Reads and writes both default to the owner.

**Reading it back — feature `object-policy-read`.** `GET /act/<obj>?meta=policy` returns the
**effective** policy as `{ owner, read, write, delete }` wire tokens, and `publish` while eventing is on
(ADR-0223), with defaults filled for any dimension `$policy` left unset; `&raw=1` returns the stored policy
instead (ADR-0034). The read answers only the principal that may set `$policy`: the owner, or under inheritance the nearest marked anchor's
owner. Anyone else (and a non-existent object), and an anonymous caller once authentication is
configured, gets `404`, with no existence or authorization oracle; a `role:`/`scope:`/`sub:` `write`
grantee does not qualify. **Do not "harmonize" this with the verb `:policy` GET**: that is a **read** gate
returning `401`/`403` (a verb's existence can be confirmed by name, since invoking it is refused and never answered
as absent, ADR-0139), whereas this object channel is
an owner-only gate returning `404` so a policy read leaks no existence or authority signal. A **query** channel is used (not
`obj:policy`, which the dispatcher would parse as invoking a verb named `policy`); the representation
GET is byte-unchanged. An unknown `?meta=` facet is a `400`.

### 2. Property value inheritance (`inherit`) — feature `property-inheritance`

A per-property boolean **`inherit`** (default false). When set, reading a concrete object that lacks
the property locally falls back to the **nearest ancestor's stored value** (walking
`docs/123 → docs`), then to the declared **`default`** (the base case of the `default` fallback
ADR-0040 introduced). When false nothing inherits, so plain REST is unaffected; undeclared properties
never inherit. `inherit` is meaningful only for `instance` scope and is rejected on a `shared`
declaration. A declared `default` is never read for a non-`inherit` or `shared` member (ADR-0040). **An inherited value needs the caller's read on the ancestor that holds it**; an
unreadable ancestor reads as absent (ADR-0112).

Inheritance is applied identically on both read paths: a walk evaluates the member ACL at the ancestor
holding the value ([ADR-0112](0112-property-acl-only-narrows.md)). The REST data plane fills inherited
values in `object_get` (no guest lock held). The verb path collects them in `invoke_core`, during the brief
snapshot phase before the guest runs, into a map separate from the object's attributes
(a member that only another verb declares is resolved at the frame's first `get` of it), and the bound
`get` falls back to the gated default, so `object.get`/`get-at` return the same values without making the
pure `prop_read` decision logic store-aware. This preserves ADR-0023's deadlock-safety rule.

The values one read inherits, with the declared defaults it uses, may take at most 32 MiB once parsed (the
host's estimate). Past that the read answers `507` `memory-limit`
([ADR-0112](0112-property-acl-only-narrows.md), restactd#2360).

**Existence is "has its own stored data"; inheritance only *enriches* an existing object.** An object
exists on the data plane iff it has its own stored attributes (the same notion as `GET /act`).
Inheritance fills unset declared properties on objects that already exist; it must **never** make a
never-created path readable because some ancestor declares an `inherit` property with a `default`.
`ExecCtx::read_object` enforces this with an early `attrs.is_empty() → None` guard *before* the
inheritance merge, so `GET /act/<phantom>` is `404` (and an SSE subscribe on it too). The same gate
applies to the `object` capability for FOREIGN paths: `get-at` resolves an inherited value only when
the target has its own stored data, and `shape`/`shape-at` derive from `read_object`. The bound `this`
follows the same rule on every tier (Wasm, JS, Python, accessor dispatch, native): a verb's `object.get`
on an object with no stored data reads absent, with no inherited value and no declared `default`.
The invocation's own uncommitted writes count toward existence:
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

**An operator's own request.** When a `PUT`, `PATCH`, `POST` or `DELETE` on an object by a `RESTACT_ADMIN_REOWN`
subject would dispatch to an accessor that somebody else owns or wrote, the host answers `403` `forbidden`, runs
nothing and names the accessor. A native verb and one that `RESTACT_TRUSTED_AUTHORS` trusts (a listed author's, or a
seeded one where `seeded` is listed; ADR-0227) run as for any caller. The operator repeats the request with
`X-Restact-Operator-Exempt` and one of two values:

- `run-accessor` runs the accessor, as for any caller.
- `skip-accessor`, on `PUT` and `DELETE`, goes to the stored-data engine without looking for an accessor. Only the
  dispatch is skipped: `$policy`, property ACLs, `final`, the write scope, preconditions and the `strict` delete
  cascade decide as they do on an object without an accessor. On another method it is refused `400` `invalid-input`.

From any other caller, a delegated or sub-scoped token included, `skip-accessor` is refused and nothing runs:
`403` `forbidden`, unless an earlier check already refused the request. Both values together are refused `400` `invalid-input`. Every operator request that carries one of them
is logged. A delegated token
of that subject is not its own request: it dispatches as any caller's does, within its grant. An owner or a writer has no such request, since an application may validate in its accessor.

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
  creation's path and creator), but any verb bound at the root is reachable from every object, and
  the root is exempt from the ownership gate. Creating or replacing one (deploy, `PUT :verb/code`,
  rollback) is `403` unless auth is off or the caller is a root-scope operator (never a path-scoped
  sub-token or a delegated request: ADR-0109 D7, restact#285), with a fixed refusal text per case. It
  applies in every binding mode; with no operator configured nobody may. Verbs and hooks bound to an
  owned object (`obj:onCreate`) are unaffected.
  The root-scope operator is a subject named by a `sub:<id>` entry of `RESTACT_ADMIN_RESET`, compared as
  the `sub:` matcher compares it, never `sub:anonymous` or an empty id (restact#197). A `role:`, `group:`,
  `scope:`, `claim:` or `public` entry of that list admits `/admin/reset` and nothing at root scope. The
  same subject list decides every root-scope operator act below (deploy, `PUT :code`, rollback, `:props`,
  the operator's `DELETE`), and the refusal never depends on stored state: it is decided before the verb is
  looked up, so a not-yet-deployed root verb is refused rather than `404`.
- **Non-canonical paths.** An object path with an empty segment, or a leading or trailing `/` (also
  after percent-decoding), is `400 invalid-input` at deploy and on every `:verb/<prop>` route for
  every caller: the registry drops empty segments, so `/:get`, `//:get`, `/{id}:get` would otherwise
  alias root scope past the gate.
  A path `/a/:x` is first rewritten to `/a:x` (draft, Addressing) and is not such a path; it
  reaches this gate as its canonical form (`{id}/:get` is `{id}:get`, `403` to a non-operator). A leading `:verb`
  or one after an empty segment is never joined, so `/:get`, `//:get` and `a//:x` stay refused.
- **Operator clean-up.** The operator may `DELETE :code` of any root-scope verb on an auth-on host (find one
  with `GET /act/:onCreate/meta` or discovery). While a closed data property of the verb may cover a stored
  object, the operator opens the property first ([ADR-0222](0222-a-closed-data-property-is-kept.md)), which
  needs no `write` on the verb either. The core draft's "Verbs at Root Scope" section permits
  this (a MAY, restact#197): a server may let an operator subject remove a verb at root scope without that verb's
  `write` authority, because removal introduces no code.
- **Root `:props`.** `PUT :verb/props` at root scope is operator-only (`403` otherwise): a declared
  property ACL resolves registry-wide, so a root declaration can still narrow, hide a member, make it
  `final` or inject a default across every object.
- **Not covered:** a non-root ancestor an attacker does not own, under `implicit` binding, can still
  host a captured accessor; the root-scope gate is root-only. [ADR-0113](0113-authenticated-host-defaults-to-strict-binding.md) D7 covers that case.
- `RESTACT_ACCESSOR_DISPATCH=off` does not stop hooks; `RESTACT_LIFECYCLE_HOOKS=off` does.

This is host policy within the latitude the draft leaves a server, so it is not a standard change and
has no conformance check.

## Rationale

- **One engine, two front doors.** The atomic decision primitives (`PropAcl`/`PropScope`/`final`/
  `ObjectPolicy`) are shared, so REST and verb access enforce the same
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
  `wasm_exec.rs` collects inherited values in the snapshot and honors `inherit` in `get-at`; `deploy.rs`
  validates accessor name/kind; `server/dispatch.rs` dispatches; `discovery.rs` advertises the features.
- **Process-isolation parity is automatic, no wire change.** `$policy` rides in the same per-object
  attrs map as `$owner`, read parent-side; an accessor verb runs in the worker like any verb.
- **Frozen WIT untouched.** Host policy/resolution/dispatch + a new `dataProperty` field and feature
  tokens; no guest-facing capability change.
- **`x-restact` schema** carries `dataProperty.inherit`, the `object-policy`/`property-inheritance`
  feature tokens and `serviceConfig.accessorDispatch`.
