# ADR-0079 — Fresh-key verb deploy is authorized by the object-binding gate, not by ADR-0060

- Status: accepted
- Date: 2026-08-04
- Relates to: [ADR-0030](0030-object-binding-modes.md) (the mechanism),
  [ADR-0060](0060-verb-redeploy-write-acl.md) (whose residual this dispositions)
- Feature token: none added or withdrawn (`object-binding` is unchanged)
- Env flag: none added (`RESTACT_OBJECT_BINDING` is unchanged)
- Host code change: **none.** The deliverable is tests, this record, and documentation.

## Context

[ADR-0060](0060-verb-redeploy-write-acl.md) closed verb *replacement*: a `POST /v1/modules` at an
**already-registered exact key** must satisfy that registration's `write` ACL. Its D1 says fresh
keys are deliberately unchanged ("no registration at the exact key → first deployer becomes owner"),
and its Consequences record the residual in one line: an implicit-binding multi-user host can still
have a more-specific fresh key shadow an inherited verb, "gated by object ownership only in coupled
modes."

The downstream consumer (tabularasa) reported that residual as a live authorization gap, verbatim:

> ADR-0060's D1/D2/D3 **are** implemented at the pin, so verb *replacement* is `write`-gated. But
> the D1 gate only runs for an existing registration (`host/src/management.rs`: "a fresh exact
> key… is unaffected: first-deployer-owns"), and `object_binding_gate` short-circuits under the
> default `Implicit` binding, which tabularasa never overrides. So an authenticated user can deploy
> a **new** verb under another user's workspace prefix, where the consumer's nav verbs place it in
> the victim's sidebar and it runs with the victim's authority.

Every factual claim in that report is correct. The question this ADR answers is what should be done
about it — and specifically whether ADR-0060 D1 must grow a fresh-key branch, or whether the
authorization already exists somewhere the consumer had not adopted.

**Verification of the ADR-0060 status line.** ADR-0060 was still marked `proposed (design accepted
in direction; implementation is a follow-up task)`. That is stale, and this task verified so
directly against `main` at `83bd9f6`, reading each enforcement point the ADR itself specified:

| Decision | Enforcement point (`83bd9f6`) | Verified |
|---|---|---|
| D1 exact-key `write` gate on `POST /v1/modules` | `management.rs:327` (`exec.verb_registration_at`, an exact-key lookup) → `:328` `reg.policy.allows(Action::Write, &who)`, `401`/`403` split at `:330-335`; backed by `registry.rs:290` `resolve_exact` (+ its own unit tests at `registry.rs:631`, `:645`) | ✅ |
| D2 non-owner preserves owner/policy, refuses `exec` + `runs_as` | `management.rs:347-379` — `exec_param_present` → `400 invalid-input`; `opts.runs_as_owner` → `403`; `reg.runs_as_owner` → `403`; `opts.policy = reg.policy.clone()` | ✅ |
| D2 `PUT :verb/code` runs-as-owner is owner-only | `management.rs:582-598` (against the **resolved** registration, via `verb_info`) | ✅ |
| D3 `DELETE :verb/code` is `manage` | `management.rs:700` | ✅ |
| D3 `PUT :verb/policy` is `manage` | `management.rs:721` | ✅ |
| D3 `Action::Manage` = implicit `[owner]` | `policy.rs:28` (variant), `:105`/`:117` (`allows`), unit-tested `policy.rs:531-546` | ✅ |

The in-crate suite named in ADR-0060's test plan is present (`redeploy_existing_route_requires_write_acl`,
`redeploy_by_owner_allowed`, `redeploy_by_write_grantee_allowed_and_preserves_policy`,
`runs_as_owner_verb_replaceable_only_by_owner`, `policy_put_is_manage_owner_only`,
`code_delete_is_manage_owner_only`, `native_shadow_requires_native_write_acl`), as is the black-box
"Redeploy honors the write ACL (ADR-0060)" section of `scripts/auth-test.sh`. **ADR-0060 is
implemented; its status line was the only thing left undone.**

## Investigation

Two candidate mechanisms were named. Both were read from the code and then confirmed empirically.

### Does `RESTACT_OBJECT_BINDING=strict` cover a fresh key?

Yes, and it is the *designed* answer, not a coincidence. ADR-0030's own Decision text already states
the property the report asks for — "Defining/mutating a verb requires object-write authority, on
EVERY path (coupled modes) … without it, verb owner (= the uploader) and object owner (= the first
data writer) could diverge — **anyone could add a verb to anyone's object**". `object_binding_gate`
(`management.rs:106`) runs on the upload path *before* the component is compiled, and on every
verb-mutating property write (`management.rs:520`), and it is an ownership check against the object,
entirely independent of whether a registration already exists. That is precisely a fresh-key gate.
Its first line is `if !binding.is_coupled() { return Proceed }` — which is the whole of the reported
gap: `implicit` is an *uncoupled* plane by definition and cannot gate on object ownership without
ceasing to be `implicit`.

### The critical sub-question: what happens to a wildcard route?

A wildcard-bearing route is **not** unownable, and it does **not** short-circuit. The gate resolves
it through `registry::concrete_ancestor` (`registry.rs:439`), which takes the literal prefix up to
the first `{…}` segment, and requires ownership of *that* object:

| Route | Gated against |
|---|---|
| `ws/{id}:pageView` | `ws` |
| `ws/{id}/pages/{id}/blocks/{id}:cellView` | `ws` |
| `ws/alicews:view` | `ws/alicews` |
| `a/{x}/b/{y}:v` | `a` |
| `:bulkPing` (truly unbound) | nothing — exempt, binds to root |
| `{id}:v` (leading wildcard) | **refused `409 object-binding`** — binds to every entity, owns none (ADR-0030 SEC-1) |

So a wildcard-rooted engine verb is authorized against its **collection root**: deployable by the
principal who owns `ws`, refused (`403`) for everyone else, at every depth — because every depth
resolves to the same concrete ancestor. Under `strict` the root must also *exist* first, so the
refusal before that is `409 object-binding` rather than `403`.

Empirically confirmed (see Evidence): under `strict` + HS256, bob is refused at `403` on alice's
existing object, `409` on an absent deeper path, `403` on all three wildcard depths under a root he
does not own, and `409` on a leading wildcard — while the engine verb the root owner deployed still
resolves and executes on bob's own workspace, and bob may still extend his own object.

## Decision

### D1 — No new mechanism. The coupled object-binding gate *is* fresh-key authorization

The reference host already has exactly one correct answer to "who may define a verb on this object",
and it is `RESTACT_OBJECT_BINDING` in a coupled mode. ADR-0060 D1 stays exact-key-only and gains no
fresh-key branch. No host code changes.

`strict` is the recommendation over `auto-create` for any application that creates its own object
graph: the two are identical where the object **exists** (owner or `403`), and differ only where it
is absent — `auto-create` mints it caller-owned, so an unclaimed path is still squattable, whereas
`strict` refuses.

### D2 — ADR-0060 flips to `accepted`

With D1/D2/D3 verified implemented above, ADR-0060's status is corrected and an amendment recording
this verification is appended to it. It also gains its missing row in `spec/decisions/README.md`.

### D3 — The finding is pinned by tests and made discoverable, in both directions

Six in-crate HTTP tests (`host/src/http_tests.rs`) and a two-principal `strict`+HS256 black-box
section run on **both** executor backends (`scripts/object-binding-test.sh`,
`fresh_key_gate`). Both directions are pinned deliberately: the `implicit` residual is asserted as
*present* (`implicit_binding_does_not_gate_a_fresh_key_on_a_foreign_object`), so if it ever silently
closes, `implicit` has stopped being an uncoupled plane and ADR-0030 needs rewriting rather than a
quiet behavior change. `docs/configuration.md` gains a "Who may define a verb where" security
subsection, an expanded `RESTACT_OBJECT_BINDING` row, and a production-checklist item.

## Alternatives rejected

- **Extend ADR-0060 D1 to fresh keys via a literal ancestor's registration `write`.** ADR-0060
  already rejected this ("Ancestor-resolved gating for new, more-specific keys"), and this task
  re-examined the rejection rather than inheriting it. It holds, and for a reason stronger than the
  original wording: the ancestor *registration's* `write` is the wrong authority to ask. `write` on
  `notes:homeView` is a **code-replacement grant on one program** (ADR-0060 D2 is explicit that it is
  never ownership, policy control, or execution authority) — reading it as "and also the right to
  govern the whole subtree's namespace" overloads one matcher list with two unrelated meanings, and
  an owner who opened `write` to a collaborator would silently be handing over namespace control they
  never conceded. The authority that *does* answer "who governs this path" is object ownership, which
  is what the coupled gate consults. It would also break entity-level customization on multi-user
  hosts (the MOO override-on-your-own-object model) and would apply to hosts that have no object
  graph at all.
- **Make `implicit` gate fresh keys on object ownership.** That is `strict` (or `auto-create`) under
  a different name; implementing it would delete the decoupled mode ADR-0030 exists to offer, and
  break every function-as-a-service deployment where an object is an addressing handle with no
  stored record. A *default* change is likewise refused here: the default is load-bearing for
  anonymous-open hosts, restact's own CI, the conformance suite, and every downstream dev loop.
- **A server-wide "no wildcard overrides" mode** (ADR-0060's other deferred candidate). Still
  deferred: it addresses the *shadowing* residual below, not the reported gap, and no evidence yet
  distinguishes it from the simpler answer of owning your collection roots. Adding a fourth binding
  axis on speculation is the YAGNI case.
- **A normative draft change.** None is needed: no protocol behavior changes, and ADR-0030 §Object
  binding already specifies the coupled modes' gate. This branch deliberately touches no normative
  text.

## Compatibility

Bit-identical everywhere, by construction — there is no host code change. Specifically:

- **Anonymous-open hosts** (restact CI, conformance, `spike-smoke`, the consumer's CI): unchanged,
  and the coupled gate's *ownership* half remains transparent there anyway — every caller is
  `anonymous`, so every object matches its owner. Only `strict`'s pre-existing existence requirement
  is visible, exactly as since ADR-0030. Pinned by
  `coupled_binding_ownership_is_transparent_when_anonymous_open`.
- **`implicit` hosts** (the default): unchanged, residual intact and now asserted.
- **Coupled-mode hosts:** unchanged; the behavior these tests describe has been shipping since
  ADR-0030.

## Consequences, and the residuals `strict` does *not* remove

Stated plainly, because an adopter who reads only D1 would get three of these wrong:

1. **`strict` requires the object graph to exist before its verbs.** Deploying on an absent object is
   `409`. An application that seeds its roots and creates objects before deploying per-object verbs
   is unaffected; one that treats verb deploy as the materializing step must switch to
   `auto-create` — and accept its weaker absent-object half.
2. **Collection roots are land-grabbable, and owning one is powerful.** The data plane is
   first-writer-owns, so on a fresh auth host *any* authenticated caller can `PUT /v1/ws` and become
   the owner of the root every workspace hangs under. That owner may then define wildcard verbs
   (`ws/{id}:anything`) which resolve on **every** principal's entity — the MOO class/instance model
   working as designed (`strict_binding_root_owner_defines_behavior_for_foreign_entities` pins it).
   Roots must therefore be created by the operator/seed **before** users can reach the host. This is
   a deployment-order obligation, not a host bug, and it is now in the production checklist.
3. **The gate is `$owner`-only; it does not read the object's `$policy`.** Granting another principal
   `write` on an object — including through a governed anchor's inherited policy
   ([ADR-0062](0062-prefix-inherited-object-policy.md)) — does **not** let them define verbs on it.
   Verb definition follows ownership alone. That is the fail-closed direction, and it is deliberate.
4. **Entity-owner shadowing remains open, in every binding mode.** An entity's owner may deploy a
   more-specific fresh key that shadows an inherited engine verb *on their own object*
   (`ws/bobws:pageView` over `ws/{id}:pageView`) — legitimate customization under the MOO model, and
   allowed by design. But because verbs are run-as-caller, a **shared** object turns that into a
   confused deputy: another principal who opens the shared object executes the owner's substituted
   code with their own authority. Nothing in this ADR changes that, and no binding mode addresses it.
   Mitigations available today are the owner's own: deploy engine verbs `?runs_as=owner`
   ([ADR-0044](0044-runs-as-owner.md)) so authority does not follow the viewer, and treat verb output
   as untrusted at the client (the consumer's catalog trust boundary already does). Whether an entity
   owner *should* be able to shadow a collection owner's verb is a design question worth its own
   ruling; it is recorded here and in `DEFERRED.md`, not decided.

## Adoption note (downstream consumers)

To get the protection, a consumer must:

1. **Set `RESTACT_OBJECT_BINDING=strict`** (advertised as `service.objectBinding`, gated by the
   `object-binding` feature token — a client can check both in discovery).
2. **Create every collection root, credentialed, before opening the host to users** — `ws`, and any
   other literal prefix a wildcard-rooted engine verb is rooted at. Whoever writes one first owns it,
   and that owner is the only principal who may deploy the engine verbs (residual 2).
3. **Deploy wildcard-rooted engine verbs as that root's owner.** `ws/{id}:pageView` and
   `ws/{id}/pages/{id}/blocks/{id}:cellView` both gate on `ws`.
4. **Ensure any object a verb is deployed on already exists** — for a seed/agent flow that deploys a
   per-object verb, create the object first (residual 1). Deploys onto not-yet-created objects that
   previously succeeded under `implicit` will now return `409 object-binding`.
5. **Expect `DELETE /v1/<obj>` to cascade** to verbs bound exactly to that path (ADR-0030), and to be
   fail-closed if any of them is foreign-owned.

An anonymous-open consumer CI leg needs no change: ownership is transparent there. Only strict's
existence requirement is observable, so a CI leg that deploys onto an object it never created is the
one thing to check.

## Evidence

In-crate (`host/src/http_tests.rs`, HS256 two-principal):

- `implicit_binding_does_not_gate_a_fresh_key_on_a_foreign_object` — the residual, asserted present.
- `strict_binding_refuses_a_fresh_key_under_a_foreign_object` — `403` on an existing foreign object
  (no owner named — SEC-4), `409` on an absent deeper path, nothing registered either way, and the
  owner still admitted.
- `strict_binding_gates_wildcard_routes_on_their_concrete_ancestor` — the wildcard answer, at three
  depths, plus the leading-wildcard `409`, plus the root-before-deploy `409`, plus proof the engine
  verb still resolves and executes on a foreign entity.
- `strict_binding_root_owner_defines_behavior_for_foreign_entities` — residual 2.
- `auto_create_binding_gates_a_fresh_key_on_an_existing_foreign_object` — the weaker mode's two
  halves.
- `coupled_binding_ownership_is_transparent_when_anonymous_open` — the compatibility claim.

Black-box (`scripts/object-binding-test.sh`, `fresh_key_gate`, 15 assertions run twice — in-process
and `RESTACT_ISOLATION=process`): the same matrix over HTTP against a real host. The gate runs
parent-side on both backends; the isolation leg additionally proves the authorized engine verb still
executes in a worker.


## Amendment (restact#282, ADR-0113): the upstream default adopts `strict` on authenticated hosts

Decision 1's reliance on an operator choosing a coupled mode is superseded for authenticated hosts:
`strict` is now their default. The ownership gate described here applies to them without
configuration.
