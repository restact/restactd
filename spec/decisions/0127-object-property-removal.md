---
status: accepted
amends: [23, 33, 46]
summary: >-
  A property can be removed: the object interface gains remove and remove-at (feature
  object-remove), and a null member in a data-plane PUT removes that property (feature
  put-null-removes). Removal needs exactly the authority setting the property needs; a set final
  property and $owner cannot be removed, and removing $policy needs the authority to rewrite it. An
  effective removal is a change.
---
# ADR-0127 — Removing an object property (restactd #197)

Accepted 2026-10-29 (proposed 2026-10-23). Driven by restactd #197, a migration need from
a downstream embedder. Implemented. Amends [ADR-0023](0023-object-data-capability.md) and
[ADR-0033](0033-object-capability-shape-and-set-at.md) (the `object` interface gains two functions,
and a data-plane `PUT` member may be `null`) and [ADR-0046](0046-atomic-invocation-consistency.md)
(the atomic write set carries removals).

A removal that a declared property's `final` or `acl` refuses at commit ends the call.

This ADR asks for standard changes, each needing the maintainer's approval: two functions added to
`wit/object.wit` (additive under [ADR-0116](0116-wit-freeze-scope.md) D2), two feature tokens in the
restact-specs registry and the `featureToken` enum of `openapi/x-restact-extension.schema.json`, and
draft text listed under "Draft and registry changes".

## Context

Without a removal operation, neither plane can delete a property: a verb's `set`/`set-at` and a data-plane
`PUT` only write values. A stale key can be tolerated or read around, never removed. An embedder has two live cases
(#197):

1. Older connector records carry a legacy `secretRef` key holding the string `"null"`, which
   the embedder's strict write validator refuses. A migration cannot strip it.
2. An older budget state root may carry a dead top-level `nextLedgerSeq` copy that every writer
   ignores.

Writing an empty string is not a removal. The property stays present, `final` treats it as set, and
an `inherit` property no longer falls back to its ancestor's value or its default.

## Decision

### D1. The verb tier: `remove` and `remove-at`

Two functions join the existing `object` interface. Proposed text for `wit/object.wit`:

```wit
    /// Remove a data property of `this` (ADR-0127, feature `object-remove`).
    /// Afterwards it reads as a property that was never set: none, or, for an
    /// `inherit` property, the inherited value or its default. Authorized
    /// exactly as `set` of the same name. Returns an error on a write-ACL denial
    /// (`forbidden`), a `final` property that is set (`property-final`), or an
    /// instance-scoped name on a `this` that holds no data (`not-found`). A
    /// `shared`-scoped name is removed from the verb's shared state, where
    /// `set` writes it. Removing a property that is not set succeeds and
    /// changes nothing. The host persists the removal only if the whole
    /// invocation succeeds.
    remove: func(name: string) -> result<_, invocation-error>;

    /// Remove a data property of ANOTHER object by path (ADR-0127, feature
    /// `object-remove`), under the same cross-object write-policy intersection
    /// as `set-at`: permitted only if the caller could have removed it through
    /// the data plane, so a verb is never a confused deputy. Like `set-at`, it
    /// commits synchronously at the call (buffered at the `atomic-invocation`
    /// level), and a `remove-at` of the verb's OWN bound object is equivalent
    /// to `remove`. Returns `not-found` when no object is stored at `path`: a
    /// removal never creates one. Rejects the reserved `@`/`$` namespaces and
    /// `shared`-scoped properties.
    remove-at: func(path: string, name: string) -> result<_, invocation-error>;
```

Existing components keep linking. A component that imports either function cannot link on a host
without them, so they take their own token (D3), as `set-at-if`, `get-bytes`, `query` and `path` did.

A call runs these steps in order. Steps 1, 2, 3, 5 and 6 are the checks `set` and `set-at` make:

1. The verb holds the `object` grant, else `forbidden`.
2. The verb is not a `function`, else `forbidden-side-effect`. Nothing is buffered or written.
3. The name and path pass the checks `set` and `set-at` make, with the same `forbidden` refusals:
   no name in the reserved `@` or `$` namespaces, no unaddressable path, and on a secrets-mount path
   neither of the mount-reserved names `value` and `version`
   ([ADR-0087](0087-secrets-backend-and-mediated-mount.md) R1). Verbs stay policy-blind
   ([ADR-0062](0062-prefix-inherited-object-policy.md) R2), so no verb removes `$policy`.
   A foreign `remove-at` also refuses a `shared`-scoped property, as a foreign `set-at` does.
   No credential bound needs a check here. A path-scoped sub-token invokes no verb
   ([ADR-0092](0092-path-scoped-sub-tokens.md) D4), and a read-only delegation grant admits only
   functions ([ADR-0109](0109-delegated-tokens.md) D5), whose removals step 2 refuses. A delegated token with a write grant removes what its subject may. The call's
   `Restact-Write-Scope` ([ADR-0187](0187-caller-set-write-scope.md)) is checked here, from the target's
   path alone, so its refusal is the same whether or not an object is stored at the path.
4. For an instance-scoped or undeclared name, an object is stored at the target in the invocation's
   view (committed state plus this invocation's buffered writes), else `not-found`. The target is the
   instance: `this` for `remove`, `path` for `remove-at`, never the definition object. A bound
   `remove` of a `shared`-scoped name skips this step. Its target is the verb's shared state, which
   the host keeps under the storage key `@shared/<def>`, keyed on the definition path the verb is
   deployed at, not on `this` (`ObjData::def_path`, `host/src/wasm_exec.rs`). That state is not an
   object, so neither `this` nor the shared state has to exist; a shared state that does not hold
   the name is left alone at step 7.
5. Authority, exactly as for `set` of that name: the object's `write` grant, the property's declared
   write ACL ([ADR-0112](0112-property-acl-only-narrows.md)). For a
   `shared`-scoped name no object grant applies, as for `set`: the declared write ACL decides, with
   `owner` meaning the declaration's owner, and a verb cannot remove another verb's shared state. A
   refused caller who may read the object gets `forbidden`. One who may not gets `not-found`, the
   answer at a path with no object (the draft's non-reader rule).
6. A `final` property that is set gives `property-final`.
7. The removal is recorded: buffered for a bound `remove` (and for any removal at
   `atomic-invocation`), committed at once for a foreign `remove-at`. Whether it removes anything is
   decided against the state it commits to (D5); a property that is not set there is left alone, and
   the call still succeeds. A buffered removal past the bound on held names (D5, Size) gets
   `object-too-large` here, after every check above, and records nothing.

Authority is decided before `final` and before the property's presence, so neither answer depends
on what is stored for a caller who lacks authority. The write scope is decided before existence, like
every refusal that does not depend on stored state ([ADR-0023](0023-object-data-capability.md) A4 and
the draft's non-reader rule), so a scoped call cannot use a removal to learn whether an object outside
its scope exists.

The WIT doc comments land without the "ADR-0127, " prefix shown above, since `wit/` carries no
ADR ids.

**Not included: `remove-at-if`.** No consumer asked for a conditional removal, and both #197 cases
are one-time migrations. It would be refused at `atomic-invocation` as `set-at-if` is, for the same
reason. Existing compare-and-swap loops already see a removal correctly, because `set-at-if`
compares `expected` with what `get-at` returns for that caller (`check_precondition`,
`host/src/wasm_exec/data.rs`). After a removal that is none for an ordinary property, so
`expected = none` succeeds. For an `inherit` property it is the inherited value or the default, so
`expected = none` succeeds only when neither exists, and `expected` must otherwise name that value.
An `expected` holding the removed value gets `precondition-failed`, unless that value is also what
`get-at` now returns. A conditional removal can be added later as one more function with its own
token.

### D2. The data plane: `null` in a `PUT` removes

On a server advertising `put-null-removes`, a member whose value is JSON `null` in a
`PUT /act/<obj>` body removes that property, the meaning a JSON merge patch gives `null`
(RFC 7396). Any other member value sets the property ([ADR-0136](0136-typed-property-values.md)).

- **Authority.** The credential's bounds are decided first, from the request and the credential
  alone, as for any `PUT`. A `null` member is then authorized exactly as a write of that member: the
  object's `write` policy, the member's declared write ACL, and the `shared`-scope refusal (`403`).
  This holds at a free path too: a `null` for a member whose declared write ACL refuses the caller
  is refused there, although `PUT {}` would succeed. A set `final` member gives `409` `property-final`. The non-reader rule applies
  unchanged, and authority is decided before `final` and preconditions.
- **One write.** A `PUT` stays one write however its members mix sets and removals: one authority
  decision, one critical section, one provenance stamp, one change event, one `onChange`. Any
  refused member refuses the whole `PUT` with nothing written.
- **A missing property.** A `null` for a property that is not set changes nothing for that property.
  The `PUT` around it is still a write: it needs write authority, and once admitted it is recorded
  as `PUT {}` and a same-value `PUT` are. That is the restactd #612 rule: a write needs write
  authority even with no effective change, and a refused write records no provenance, publishes no
  change event and fires no lifecycle hook.
- **A missing object.** A `PUT` whose members are all `null` on a path with no object creates an
  empty owned object, as `PUT {}` does (a merge patch applied to a missing target treats it as
  `{}`). The creation rules, the governed-creation gate
  ([ADR-0085](0085-governed-creation-gate.md)) and the non-reader rule apply as for `PUT {}`. A
  `"$policy": null` member does not count as the creating write carrying its own `$policy`.
- **`$owner`.** `"$owner": null` is refused with `400` `invalid-input`. Ownership is
  fixed ([ADR-0111](0111-ownership-is-fixed-admin-reown.md)).
- **Other `$` names.** A `null` for any `$` name other than `$policy` is refused with `400`, as any
  value for those names is.
- **Secrets mount.** On a mount path, `value` and `version` keep their rules: `"value": null` is
  `400`, and `version` is never caller-written ([ADR-0087](0087-secrets-backend-and-mediated-mount.md)).
  A `null` member may not accompany `value`, as no non-string member may.
- **Accessor verbs.** A `PUT`, `PATCH` or `POST` dispatched to an accessor verb
  ([ADR-0031](0031-object-policy-inheritance-accessors.md) §3,
  [ADR-0037](0037-set-list-accessors.md)) passes its body to the verb unchanged, `null` members
  included. This rule governs only the host's own `PUT` merge, used when no `update` accessor
  resolves.

### D3. Two feature tokens

- `object-remove`: the verb-tier `remove` and `remove-at`, in the WIT and in both script runners.
- `put-null-removes`: D2's data-plane rule.

The registry's rule is one token per independently observable behaviour. A server can have one
without the other (a data plane with no verb tier, or the reverse), and each has precedent as a
pair: `binary-values` with `object-binary`, `object-query` with `verb-object-query`, and
`atomic-conditional` with `object-cas`. The names are proposals for the registry PR.

The reference host advertises both unconditionally, with no environment variable, as it does
`object-self-path`; the off-switch is the token's absence. Removal grants nothing beyond `set`. A
malicious verb removes only what its caller could set, never `$owner` or `$policy`, and a `function`
cannot remove at all. A malicious request removes only within its own write authority, and the
`$policy` case is gated as a rewrite (D4). An `inherit` property that falls back after a removal
shows its ancestor's value only to a caller who may read that ancestor.

A host without `object-remove` refuses a component that imports `remove` or `remove-at` at upload,
with `403` `disallowed-import`. That is the draft's §WIT contract rule for an unsupported import,
and the rule `llm` follows ([ADR-0095](0095-typed-connectors-llm.md) D8). The reference host refuses such a component at upload (restactd
[#625](https://github.com/restact/restactd/issues/625)).

A verb that declares `object-remove` in its descriptor's `requiresFeatures` is a separate case.
Draft §Conformance and Feature Discovery has a host that cannot meet a declared requirement refuse
to deploy or invoke the verb, and it SHOULD answer `501` `unsupported-feature`. That rule is unchanged here; the reference host
does not read `requiresFeatures` today. Clients and the SDK gate on the token.

A host without `put-null-removes` answers a `null` member with `400`. The draft should
also forbid storing a `null` member as a value on any server, since coercing `null` to a string is
how a key like `secretRef: "null"` comes to exist.

### D4. `$policy` removal

`"$policy": null` removes the object's own policy. The object then falls back to the nearest
governing anchor's policy, or to the default (`read: [public]`, `write: [owner]`,
`delete: [owner]`). That fallback can widen access, so removal needs exactly the authority that
rewriting `$policy` needs:

- an ungoverned object: [ADR-0031](0031-object-policy-inheritance-accessors.md)'s write gate on
  `$policy`;
- a governed descendant: the governing anchor owner's manage act
  ([ADR-0062](0062-prefix-inherited-object-policy.md) Q3);
- a marked anchor's own policy: its own owner
  ([ADR-0064](0064-manage-gated-anchor-policy-rewrite.md)). Removing it also ungoverns the anchor's
  descendants that have no policy of their own. On a host with governed creation, a marked anchor
  that no ancestor anchor reaches gets the governed-creation refusal below, because the removal
  would leave it without a policy; its owner can rewrite the policy to `{}` instead.

The host refuses the removal where it requires an object to carry a policy of its own, because
removal would make an object the host would not have let anyone create:

- a secrets-mount path: `422` `invalid-input`. A policy-less slot is the exposed legacy state that
  ADR-0087 D6 item 6 repairs on the owner's next value write;
- a path under the connector prefix: the born-governed refusal of
  [ADR-0094](0094-mediated-outbound-call.md) (amendment item 6), the same answer a creating write
  without a `$policy` gets there;
- on a host with governed creation, a path no governing anchor reaches: the governed-creation `403`
  of ADR-0085.

These refusals come after the authority decision, so a caller without authority gets only the
authority answer, or the non-reader answer if it may not read. Each is decided on the path and on
the policy the write would leave the object with, whatever is stored there: on these paths the host
refuses any write that would leave an object without a policy of its own.

At a free path there is no policy to remove. A `PUT` whose only member is `"$policy": null` is
`PUT {}` (D2), and it gets `PUT {}`'s answer there:

- On the connector prefix, and on a path no governing anchor reaches on a host with governed
  creation, that answer is the same refusal, because the creating write carries no `$policy` of its
  own.
- On a secrets-mount path, the host stamps the owner-only birth policy into the creating write
  before its gates run (`write_object_props_held`, `host/src/wasm_exec/data.rs`). The creation gate
  (`check_creation_gate`) and the manage gates then judge the request as carrying that policy, as
  they judge `PUT {}` there. If they admit it, it creates an empty slot owned by the caller, with
  the birth policy and no value. So on the mount the answer depends on what is stored: `422` at an
  existing slot, a create at a free one. Neither leaves a policy-less slot. A legacy slot that holds
  attributes but no `$owner` is judged as a creating write, as `PUT {}` is there: it gets the
  owner-only birth policy.
- Elsewhere it runs the creation gate with no `$policy` of its own and no manage gate, and it
  creates an empty object owned by the caller, with no policy of its own.

A deliberate widening stays possible with an explicit `$policy` rewrite.

### D5. Consistency

A removal joins the invocation's write set like a `set` of the same name.

- **Bound `remove`** is buffered as a tombstone for the name: the overlay drops the value, and the
  commit removes the name from the freshly read object. The commit merge copies buffered
  values in (`persist_object_data`), so it needs the tombstone to remove anything. A `set` after a
  `remove` of the same name replaces the tombstone, and a `remove` after a `set` replaces the value;
  the last call wins.
- **Default (`conditional`) level.** The commit is best effort per name, as for `set`. Each removal
  is re-checked against fresh state under the object's write lock. One that a racing `$policy`
  change now refuses is dropped with a warning, and the other names commit. One that a declared
  property's `final` or `acl` now refuses ends the call with `409` `property-final` or `403`
  `forbidden`, and none of the frame's buffered writes commit. A foreign `remove-at` commits
  synchronously at the call, under the same lock `set-at` takes (and the cross-node lock of
  [ADR-0072](0072-cross-process-write-coordination.md) on PostgreSQL), and survives a later trap.
- **HTTP verbs.** An HTTP verb's removals are buffered and discarded with its other writes
  ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md)).
- **`atomic-invocation`.** `remove` and `remove-at` are allowed (unlike `set-at-if`). A foreign
  removal is buffered in the per-path foreign buffer and counts toward its 32-path cap. The whole
  write set commits on return or is discarded on a trap, and a removal refused at commit discards
  the whole set as a refused `set-at` does. An object deleted while the verb ran is not a refusal:
  its removals have no effect.
- **Read-your-writes.** After `remove`, `get` within the invocation answers as for a property that
  was never set, including an `inherit` property's inherited value or default. Under
  `atomic-invocation`, `get-at` of another object sees a buffered foreign removal. `get-at` and
  `set-at-if` of the verb's own object read committed state, as they do after a bound `set`.
  `shape` and `query` read committed state: a buffered removal is invisible to them, as a buffered
  `set` is, and a committed one reads as a property never set.
- **Effective commits only.** A commit is stored and stamped only if it carries at least one `set`
  or one removal of a property that is present in the fresh state. A removal of a property that is
  absent at commit has no effect. If every name in a commit was dropped or had no effect, nothing is
  stored, stamped, published or hooked (#612). A `set` followed by a `remove` on an object that did
  not exist creates no object. This relies on the `admitted.is_empty()`
  early return in `persist_object_data` (restactd #612, `host/src/wasm_exec.rs`).
- **Presence at a free path.** Where nothing is stored, the invocation sees an object (a later `remove`
  does not answer `not-found`) and counts a pending create against the owner's object cap only while
  some buffered write leaves a property or a binary value set there. A `set` then `remove` of the
  same name leaves nothing, so the path behaves as if neither call had been made. One predicate
  (`leaves_set`: a written name still in the overlay) decides this for the bound and foreign buffers.
- **Size.** A removal only shrinks an object, so the result never fails the size caps. The names of the
  removals a call holds for one object are themselves bounded by those caps, 1,024 names and 1 MiB of text;
  the next one is refused (D1 step 7). A name longer than 1 MiB fits no object, so it is not held. A `PUT` that mixes
  sets and removals is checked on its result.

Every store already replaces an object's whole attribute map on write (`put_attrs` in
`host/src/store.rs` for Mem and Fs, and `host/src/pg/store.rs` for PostgreSQL), and the atomic batch
is one transaction on PostgreSQL. A removal is the merged map without the name, decided in the
shared executor code, so no store changes and no migration is needed. Both executor backends run the
same `ObjData` and commit code; the process-isolation worker is not special-cased.

### D6. Lifecycle hooks, events and provenance

An effective removal is a change.

- It fires `onChange`, never `onCreate` or `onDelete`
  ([ADR-0039](0039-lifecycle-hooks-and-events.md); the hook gates of
  [ADR-0120](0120-event-and-hook-integrity.md) apply unchanged).
- It publishes the ordinary change event: `{event: "onChange", object, subject}` plus the
  host-set `$publisher`. A change event names no property for a set and names none for a removal;
  a subscriber re-reads the object.
- It stamps provenance `updated` with the subject and actor, and so changes the object's `ETag`.
- It never deletes the object, even when it removes the last data member. `$owner` and provenance
  remain, so a `GET` still answers `200` with whatever members the caller may read. `DELETE` is the
  way to delete an object.
- An object left with no member a caller may read is listed only to its owner. The `GET /act`
  listing, `query` pages and `shape` children already apply that rule to an object with no readable
  property (`query_objects_capped` and `shape` in `host/src/wasm_exec/data.rs`), so a removal that
  empties an object drops it from every other caller's listing.

### D7. Runners, SDK and native verbs

- JavaScript: `obj.remove(name)` and `obj.removeAt(path, name)`. Python: `obj.remove(name)` and
  `obj.remove_at(path, name)`. Errors surface through the runners' existing host-error convention,
  as for `setAt`.
- A script verb keeps the runner blob it was deployed with (ADR-0116 D4). One deployed before the
  runner gained these methods gets them only when its source is redeployed.
- Rust SDK: `remove` and `remove_at` beside `set` and `set_at` under the `object` feature, with the
  vendored WIT under `sdk/rust/wit/` (`make check-sdk-wit`).
- The script-visible surface: rows in `sdk/bindings.json` and the stubs in `sdk/js/restact.d.ts`,
  `sdk/python/restact.pyi` and `sdk/python/__builtins__.pyi` (`make check-verb-types`); committed
  example bindings regenerated (`make check-bindings`).
- Native verbs: `NativeCtx` (`host/src/wasm_exec/native.rs`) gains `remove` and `remove_at`, so an
  embedder's verbs have the same primitive. This is a Rust API addition, not a standard change.

### D8. Draft and registry changes

A separate restact-specs PR, after this ADR is accepted:

1. `registries/feature-tokens.md`: rows for `object-remove` and `put-null-removes`.
2. `registries/capability-interfaces.md`: the `rest-act:plugin/object` row adds `remove` and
   `remove-at`.
3. §Object Data Access: bullets for `remove` and `remove-at` (D1's order of checks, `not-found` on a
   missing object, the `object-remove` token, and the `403` `disallowed-import` refusal of D3 by a
   server with `object-data-access` but without `object-remove`).
4. §Declared Data Properties: the definition of `final` covers "a write to a value that is already
   set". Extend it to a removal of a value that is already set, so the `property-final` `409` for a
   removal has a normative source.
5. §Refusing a caller who may not read: add `remove` and `remove-at` to the covered writes, and give
   their free-path answer as `not-found`, since a removal never creates.
6. §Object data (the noun) and §Native representation: D2's `null` rule under `put-null-removes`,
   including the `$policy` and `$owner` cases, and a rule that no server stores a `null` member as a
   value.
7. The WIT appendix: the `object` function list adds `remove` and `remove-at`.
8. §Consistency and §Publishing events: a removal is part of the write set, and an effective one is
   a change (`onChange`).

In this repository, the `featureToken` enum in `openapi/x-restact-extension.schema.json` gains both
tokens (a standard change), then `python3 openapi/scripts/validate.py`.

## Alternatives considered

- **One token for both planes.** Simpler for clients, but it breaks the one-behaviour rule and the
  paired precedent, and a server with only a data plane could not advertise its half.
- **No data-plane form; removal only through a verb.** Rejected: one #197 case is a plain data
  migration, and forcing a verb deploy to delete a key adds a deploy right and a code path to a
  one-line change.
- **A separate `DELETE /act/<obj>/<property>` route.** Rejected: it adds a URL form the protocol does
  not have, collides with the path tree (a property name would read as a child object), and gives no
  way to remove and set in one write. `null` in a merge is the established JSON meaning.
- **Removing an absent property is an error.** Rejected: every migration would need a read first,
  and a retried removal would fail after the first one succeeded.
- **A `PUT` whose removals all hit absent properties records nothing.** Rejected for the data plane:
  `PUT {}` and a same-value `PUT` are recorded, and a `PUT` that sometimes stamps and
  sometimes does not, depending on stored state, is harder to reason about. The verb tier differs
  because its commit is already per name and already drops names.
- **Include `remove-at-if` now.** Rejected for now (D1): no consumer, and it inherits `set-at-if`'s
  refusal at `atomic-invocation`.
- **Let verbs remove `$policy`.** Rejected: verbs stay policy-blind (ADR-0062 R2), and
  [ADR-0099](0099-object-create-private.md), which would relax that for creation, is still proposed.
- **Allow `$policy` removal everywhere, relying on the manage gates.** The same authority could
  rewrite the policy to anything, so this grants no new power. Rejected for the three paths in D4
  because removal there recreates a state the host refuses at birth, and a client used to merge
  patches could do it by accident.
- **A `removed` list in the change event.** Rejected: change events name no properties for sets, and
  a list would show property names to subscribers whose read ACL might not cover them.

## Consequences

- The embedder's migrations can strip `secretRef` and the stale `nextLedgerSeq` once a host
  advertises the tokens, closing both #197 cases downstream.
- `final` gains a sharper meaning: a set `final` property cannot be blanked or removed.
- A client that sent `null` and relied on the `400` now changes data on a host with the token.
  restactd has no deployments, so no compatibility mode is kept.
- The commit code carries a tombstone set beside the written-name set, in both the bound buffer and
  the foreign buffer. That is the main implementation cost.

## Channel reach

- **HTTP API:** D2 on `PUT /act/<obj>`, and D1 through any deployed verb.
- **restact-mcp bridge:** `put_object` passes `value` through unchanged (`cli/src/mcp/tools.rs:1170`),
  so `null` reaches the host; its description (`:1086`, "String-valued properties") gains the rule,
  and `cli/src/mcp/guide/authoring-js.md` and `authoring-core.md` list the new methods.
- **`restact` CLI:** `put_object` (`cli/src/host.rs:869`) passes the JSON through; docs only.
- **Plugins:** `restact-client`'s `restact-data-plane/references/objects.md` and
  `restact-publish-verbs/references/script-verb-contract.md`; `restact-builder`'s
  `restact-rust-verb-sdk` skill and `sdk-cheatsheet.md`, and `restact-embed-host`'s
  `hostbuilder.md`. Then `make plugins-sync` and `make plugins-check`.
- **Docs:** `docs/http-api.md`, `docs/guides/object-data.md`, `docs/guides/javascript.md`,
  `docs/guides/python.md`, `docs/guides/rust.md`, `docs/authoring-verbs.md`,
  `docs/reference/wit.md`, `docs/reference/features.md`.

## Testing

Tests come first and run on both executor backends and every store, with the PostgreSQL leg for
the store and cross-node cases.

- **Authority.** Refused without the `write` grant, by a declared write ACL, and for a
  `shared`-scoped property. A set `final` property gives `property-final`; an unset one is removed
  with no effect. `"$owner": null` gives `400`. A function verb gets `forbidden-side-effect` and
  nothing changes. Reserved and mount-reserved names are refused at the verb tier.
- **`$policy`.** An owner removes an ungoverned object's policy and an anonymous read then succeeds
  under the default. A governed descendant's removal needs the anchor owner; a marked anchor's needs
  its own owner and ungoverns its policy-less descendants. D4's three refusals hold, and an
  all-`null` `PUT` at a free secrets-mount path creates a birth-stamped slot.
- **Non-reader.** `remove-at` on an existing object the caller may neither read nor write gives the
  status, code and message of a free path (`not-found`); a `null` `PUT` gets the creation answer.
- **Consistency.** Default level: a buffered `remove` is discarded on a trap and a foreign
  `remove-at` survives it. `atomic-invocation`: bound and foreign removals commit or discard
  together and count toward the 32-path cap. A racing `$policy` change drops one name with a warning;
  a declared `final` or `acl` that now refuses ends the call; a commit with no effective change
  leaves no provenance, event or hook. Read-your-writes,
  including an `inherit` fallback; set-then-remove and remove-then-set; set-then-remove on a fresh
  object creates nothing.
- **Data plane and lifecycle.** `null` mixed with sets is one stamp, one event, one hook; `null` for
  an absent property behaves as `PUT {}`; an all-`null` `PUT` on a free path creates an empty owned
  object. An effective removal fires `onChange` only and changes the `ETag`; removing the last data
  member leaves the object readable. A removal survives a restart on Fs and PostgreSQL and is seen
  on another PostgreSQL node.
- **Where.** Unit tests beside the object-capability tests; a new black-box group in `scripts/cas-test.sh` (HS256
  auth, JS and Python probes); `spike-smoke.sh` assertions for `null`; conformance checks gated on
  each token (JS probes `SKIP` without a source tier, as `CORE/METH-06` does); one `mcp/scripts`
  check; `make check-verb-types check-sdk-wit check-bindings`.

## Implementation plan

Each task starts with test-engineer's failing tests and ends with code-reviewer.

1. **Approval.** The maintainer approves this ADR, D1's WIT text, both tokens and the restact-specs PR (D8).
2. **Data plane.** `host/src/data_plane.rs` (the `PUT` loop), `write_object_props_held` in
   `host/src/wasm_exec/data.rs` (removals, D4), the `put-null-removes` token, the schema enum.
3. **Verb tier.** `wit/object.wit`, the linker, the `ObjData` and foreign-buffer tombstones and both
   commit paths in `host/src/wasm_exec.rs`, `NativeCtx`, the `object-remove` token.
4. **Runners and SDK.** Both runners, `sdk/rust`, `sdk/js`, `sdk/python`, `sdk/bindings.json`, and
   regenerated example bindings.
5. **Conformance**, then **bridge** (mcp-engineer: the `put_object` description), then **docs**
   (docs-keeper: Channel reach, `make plugins-sync plugins-check`).

## Residual risk

1. **Accidental widening on the data plane.** A client that builds merge patches by habit can send
   `"$policy": null` and widen access, within its own authority. D4's gates bound it to callers who
   could rewrite the policy anyway; nothing stops an authorized caller from doing it by mistake.
2. **Script verbs and runner builds.** A script verb is not import-checked: its runner is. A
   JavaScript or Python verb that calls `obj.remove` deploys on any host with that tier, and if its
   runner lacks the method the call fails with a script error, not at deploy. That happens on a host
   without `object-remove`, and on a host with the token whose runner file is an older build, since
   the host advertises the token without checking the runner it loaded. Clients gate on the token,
   and operators rebuild both runners with the host. A verb deployed before the runner gained the
   method never calls it, because changing its source is a redeploy, which picks up the current
   runner.
3. **Change events name no property.** A subscriber that cares which property went must re-read and
   compare, as it already must for a set.
4. **No `remove-at-if`.** A lease or claim that wants to clear a key conditionally must keep using a
   sentinel value through `set-at-if`, which leaves a dead value stored.

## References

- restactd #197, #612 (fixed by PR #615), #625; the restact-specs non-reader rule (§Refusing a
  caller who may not read), §WIT contract and Objects draft §Declared Data Properties
- ADR-0023, 0031, 0033, 0037, 0039, 0046, 0061, 0062, 0064, 0072, 0085, 0087, 0094, 0095, 0099,
  0111, 0112, 0116 and 0120, linked where the text cites them
- RFC 7396, JSON Merge Patch
