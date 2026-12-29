---
status: accepted
summary: >-
  Deploying a verb at a fresh key is authorized by the coupled object-binding gate (`strict`: object
  ownership and write, resolved through the concrete ancestor of a wildcard route), not
  by ADR-0060's exact-key write ACL, which stays exact-key-only. Strict is the default on
  authenticated hosts (ADR-0113); implicit hosts keep the documented gap.
---
# ADR-0079 — Fresh-key verb deploy is authorized by the object-binding gate, not by ADR-0060

## Context

[ADR-0060](0060-verb-redeploy-write-acl.md) closed verb *replacement*: a `POST /act/modules` at an
**already-registered exact key** must satisfy that registration's `write` ACL. Its D1 leaves fresh
keys unchanged ("no registration at the exact key → first deployer becomes owner"), recording the
residual that an implicit-binding multi-user host can have a more-specific fresh key shadow an
inherited verb, "gated by object ownership only in coupled modes."

That residual is a real authorization gap on an `implicit` host: an authenticated user can deploy a
**new** verb under another user's workspace prefix (`object_binding_gate` short-circuits under
`implicit`), where an application's navigation verbs may place it in the victim's view and it runs
with the victim's authority. The question is whether ADR-0060 D1 must grow a fresh-key branch, or
whether the authorization already exists elsewhere.

## Decision

### D1 — No new mechanism: the coupled object-binding gate *is* fresh-key authorization

The host already has one correct answer to "who may define a verb on this object": the
`RESTACT_OBJECT_BINDING` coupled modes (ADR-0030). Its Decision states the property directly —
"Defining/mutating a verb requires object-write authority, on EVERY path (coupled modes) …
otherwise anyone could add a verb to anyone's object." `object_binding_gate` (`management.rs`)
runs on the upload path *before* the component is compiled and on every verb-mutating property
write, as an ownership and write check against the object, independent of whether a registration exists. Three
exemptions: an operator's root-scope `DELETE :verb/code` (removal introduces no code) skips the gate, a rollback
does not enforce ancestor ownership, and a `PUT :verb/props` that only opens closed data properties passes for a
caller who may remove the verb ([ADR-0222](0222-a-closed-data-property-is-kept.md) D6).
ADR-0060 D1 stays exact-key-only and gains no fresh-key branch.

A `PUT :verb/code` over an inherited verb also creates at a fresh key, and is authorized as a creation
plus `read` on the inherited code ([ADR-0215](0215-saving-code-over-an-inherited-verb.md)).

`implicit` is an *uncoupled* plane by definition (the gate's first line is `if
!binding.is_coupled() { return Proceed }`) and cannot gate on object ownership without ceasing to
be `implicit`. `strict` is the default on a host with authentication configured
([ADR-0113](0113-authenticated-host-defaults-to-strict-binding.md)), so the gate applies to authenticated hosts without operator action; an explicit
`implicit` there boots with a `warning:`. `implicit` remains the default on a host with no
authentication, where anonymous may write anyway.

`strict` refuses `409` where the object is absent, so an unclaimed path cannot be taken by deploying a verb
there.

### D2 — A wildcard route is gated on its concrete ancestor

A wildcard-bearing route is not unownable and does not short-circuit. The gate resolves it through
`concrete_ancestor` (`registry.rs`), the literal prefix up to the first `{…}` segment, and requires
ownership of *that* object:

| Route | Gated against |
|---|---|
| `ws/{id}:pageView` | `ws` |
| `ws/{id}/pages/{id}/blocks/{id}:cellView` | `ws` |
| `ws/alicews:view` | `ws/alicews` |
| `a/{x}/b/{y}:v` | `a` |
| `:bulkPing` (truly unbound) | nothing — exempt, binds to root |
| `{id}:v` (leading wildcard) | refused `409 object-binding` — binds to every entity, owns none (ADR-0030 SEC-1) |

A wildcard-rooted engine verb is therefore authorized against its **collection root**: deployable
by the principal who owns `ws`, refused `403` for everyone else at every depth. Under `strict` the
root must also exist, so the refusal before that is `409 object-binding`.

## Alternatives rejected

- **Extend ADR-0060 D1 to fresh keys via a literal ancestor's registration `write`.** The ancestor
  *registration's* `write` is the wrong authority: `write` on `notes:homeView` is a
  code-replacement grant on one program (ADR-0060 D2: never ownership, policy control or execution
  authority); reading it as namespace control for the whole subtree overloads one matcher list with
  two meanings. Object ownership is the authority that answers "who governs this path". It would
  also break entity-level customization on multi-user hosts and apply to hosts with no object graph.
- **Make `implicit` gate fresh keys on object ownership.** That is `strict` under another name; it
  would delete the decoupled mode ADR-0030 exists to offer and break function-as-a-service
  deployments where an object is an addressing handle with no stored record.
- **A server-wide "no wildcard overrides" mode.** It addresses the shadowing residual (4 below),
  not the reported gap; no evidence yet distinguishes it from owning your collection roots.
- **A normative draft change.** None needed: no protocol behavior changes, and ADR-0030 already
  specifies the coupled modes' gate.

## Consequences

The residuals `strict` does *not* remove:

1. **`strict` requires the object graph to exist before its verbs.** Deploying on an absent object
   is `409`. An application that seeds its roots and creates objects before deploying per-object
   verbs is unaffected; one that treats verb deploy as the materializing step must create the
   object first ([ADR-0189](0189-remove-auto-create-binding.md)).
2. **Collection roots are land-grabbable, and owning one is powerful.** The data plane is
   first-writer-owns, so on a fresh authenticated host any caller can `PUT /act/ws` and own the root
   every workspace hangs under, then define wildcard verbs (`ws/{id}:anything`) that resolve on
   **every** principal's entity — the class/instance model working as designed. Roots must be
   created by the operator/seed before users can reach the host (a deployment-order obligation;
   see "Who may define a verb where" in [`docs/configuration.md`](../../docs/configuration.md)).
   Tracked as restact#292 (strict binding does not protect an ancestor nobody has created yet).
3. **The gate needs ownership, not only `write`.** Granting another principal `write` on an object — including
   through a governed anchor's inherited policy ([ADR-0062](0062-prefix-inherited-object-policy.md)) — does
   **not** let them define verbs on it. The owner must also be allowed to write the object, as a data-plane write
   would decide it, so an owner whom the effective `$policy` (an anchor's included) does not admit is refused.
   That is the fail-closed direction, and deliberate.
4. **Entity-owner shadowing remains open in every binding mode.** An entity's owner may deploy a
   more-specific fresh key that shadows an inherited engine verb on their own object
   (`ws/bobws:pageView` over `ws/{id}:pageView`) — legitimate customization under the class/instance
   model. But because verbs are run-as-caller, a **shared** object turns that into a confused
   deputy: another principal who opens it executes the owner's substituted code with their own
   authority. Available mitigations are the owner's own: deploy engine verbs `?runs_as=owner`
   ([ADR-0044](0044-runs-as-owner.md)) and treat verb output as untrusted at the client. Whether an
   entity owner *should* be able to shadow a collection owner's verb is a separate design question
   and is not decided here.
5. `DELETE /act/<obj>` cascades to verbs bound exactly to that path (ADR-0030) and is fail-closed
   if any of them is foreign-owned.

Anonymous-open hosts see no change: every caller is `anonymous`, so the ownership half is
transparent; only `strict`'s existence requirement is visible.

Tests are the source of truth: `host/src/tests/http_tests.rs` (`implicit_binding_does_not_gate_a_fresh_key_on_a_foreign_object`
pins the `implicit` gap as present, so closing it silently would force ADR-0030 to be rewritten;
`strict_binding_*`, `coupled_binding_ownership_is_transparent_when_anonymous_open`)
and the `fresh_key_gate` section of `scripts/object-binding-test.sh` on both executor backends.
