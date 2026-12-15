---
status: accepted
amends: [39, 43, 44, 45, 196]
summary: >-
  In a lent frame, a verb that does not switch itself and is not native runs only when its owner is the lender or the
  owner recorded for that exact edge when the calling verb was last written (a firing: when the registration was
  created). A shadowing definition or a *: pattern landing on a stranger's verb answers 503 unavailable.
---
# ADR-0197 — Lent authority reaches only owners its lender chose (restactd#2156)

**Status.** Accepted 2026-12-14; choices 1 to 3 below approved by Chris Byrd, 2026-12-14 · **Date:** 2026-12-14 ·
**Amends:** ADR-0039, ADR-0043, ADR-0044, ADR-0045, ADR-0196 · **Feature token:** none · **Driven by:**
restactd#2156; restact-js ADR 0038 section 6 has the shadow half of the hazard and no rule yet ·
**Relates to:** ADR-0052, ADR-0060, ADR-0062, ADR-0118, ADR-0147. No `wit/`, x-restact schema, registry or draft change.

**Amended** on 2026-12-15 (restactd#2193): the fixed detail says which condition applies and how long the refusal
lasts, tells the calling verb's owner to check who owns the verb the route reaches first, and names no route or
principal.

## Context

ADR-0196 makes a lent frame (below a `runs_as=owner` switch or a hook's root, or in a schedule or subscription
firing) run a non-switching verb only when its owner wrote its current code with full authority. It never asks whose
verb was reached, and the caller chooses that more freely than it appears.

- A composed route is a string the calling verb builds, often from its input. The call is admitted on an exact
  declared edge or on `*:<verb>` (ADR-0043), and the definition that runs is whichever one the registry resolves at
  call time: the deepest ancestor first, then the leftmost literal. It belongs to whoever deployed it, which is not
  always the lender and not always the object's owner.
- Under `strict` binding (the default once authentication is on) the owner of an object controls the verbs defined at
  that object's own path, and any authenticated principal may create a fresh root object or a child under another
  principal's. So a stranger can own the object a lent frame is steered to, and a definition there shadows a less
  specific one an owner declared (ADR-0118 allows the shadow on purpose).
- A firing's root is shadowable the same way: the registration stores the route, and each firing resolves it afresh.

Scenarios, all with the lent principal's subject-only authority in the stranger's code:

1. A `runs_as=owner` mover declares `calls=*:accept` and composes `<dest>:accept` from its input. Any
   authenticated caller creates a root of their own, defines a caller-run `accept` there and names it as `dest`.
2. A hook `ws/{id}:onChange` declares `*:notify`. Someone who can create a child under the owner's `ws` defines
   `ws/c:notify` and writes `ws/c`.
3. A `runs_as=owner` verb has the exact edge `ws/1:render`, which reached the owner's `ws/{id}:render` when it was
   written. The owner of `ws/1` defines `ws/1:render` and calls the verb.
4. A schedule targets `ws/1:tick` and the owner of `ws/1` shadows it; every tick runs the shadow.

ADR-0196's checks do not stop any of these: the stranger wrote the shadow's code and, being its owner, wrote it with
full authority. Without authentication every principal is anonymous, a switch to the anonymous principal lends
nothing (ADR-0196 D1), and nothing escalates.

## Decisions

### D1 — The rule

A frame with lent authority (ADR-0196 D1) runs a callee that neither switches (`runs_as=owner`, a hook root) nor is
native only when the callee's owner is one of:

- the **lender**: the principal of the incoming frame, whose authority is lent;
- the owner **pinned** for the edge that admitted the call: for an exact declared edge, the owner of the definition
  that edge reached when the calling verb's owner last wrote its code or declarations; for a firing's root, the owner
  of the target's definition when the registration was created.

A `*:<verb>` edge, an edge that reached nothing at that write, and every edge of a native caller have no pin, so
only the lender qualifies. Otherwise nothing of the callee runs and nothing is charged: `503` `unavailable`, no
`Retry-After`, one fixed detail that names no route or principal ("a verb in this request would run with lent
authority, but the verb it reaches belongs to another principal that neither lends this authority nor was chosen by
the calling verb's owner; this lasts until that owner names it in the calling verb's declared calls, so check who owns
the verb the route reaches first"), recorded for the tree (ADR-0147). A composed child's refusal is its caller's compose error,
which the caller may catch; a firing root's is the firing's outcome, `error` with `lastError.code` `unavailable`.

### D2 — The pin record

`DeploymentRecord.call_owners` maps each exact declared edge to the owner of the definition it resolves to at the
write, from the same resolve that records `action_calls`. It is written wherever `action_calls` is recomputed (a
deployment, `PUT :verb/code`, a rollback, a boot deploy) and carried forward unchanged wherever the kinds are carried
(a policy write, a props write, a reown, a restore). An absent member reads empty, so a record from before the rule
refuses every foreign callee until its owner saves it again, the fail-closed direction.
`RegistrationRecord.target_owner` is set at create, from the owner of the policy the create's `execute` check
already reads, and is absent on an older registration, which then reaches only its registrant's own verbs. Neither
member appears in a representation, discovery, `/openapi.json` or `:verb/meta`.

Saving vouches: a shadow already in place when the calling verb's owner writes the edge is pinned like any other
definition. The pin is the owner's, not the definition's, so the pinned owner replacing its own code or adding a more
specific definition of its own does not refuse.

### D3 — Firing roots

`fire` hands the registration's `target_owner` to the invocation, in the thread-local scope beside the firing mark,
and under isolation as one more `WireRequest` member, `firing_target_owner`, omitted when absent, so a request that is
not a firing is byte-identical to one sent before the rule. The worker re-establishes it around its invoke.

### D4 — Placement and order

The check sits in `invoke_core_resolved` after the `execute` check against the frame's incoming principal, the
fence, the required features and the verify entry gate, and before ADR-0196's writer check, the runs-as switch, the
native dispatch, the cycle and depth checks, the snapshot load and any fuel reservation. After `execute`, so a caller
who may not run the verb learns nothing. Before the writer check, so a delegated write to a shadow answers this
refusal and not `403` `delegation-bound`, which a full-credential re-save by the shadow's owner could not end. It
reads the callee's registry entry, the frame's lent bit and the pin carried on the call edge: no store read, and the
same answer whoever sent the request.

### D5 — Exemptions

- A callee that switches (`runs_as=owner`, a hook root) runs with its own owner's authority and lends nothing it was
  handed; ADR-0196 governs the code an owner may replace.
- A native verb is host code registered once. An upload that shadows a native at a more specific route is a stored
  record and is checked. A native caller's own edges carry no pin.
- A verb owned by the lender runs, whatever pins say.

### D6 — Both backends and every store

The check lives in the one function both executors run, and a worker indexes the same records, so it sees the same
pins. The firing pin crosses as the `WireRequest` member of D3. MemStore, the FsStore manifest and
`registrations.json`, and PostgreSQL (`deployments.record` and `registrations.record` jsonb) keep both members as
serde JSON, so nothing migrates.

### D7 — No feature token, no switch

The rule narrows an existing relaxation and adds no surface. A host that advertises none of `runs-as-owner`,
`lifecycle-hooks`, `schedules` and `verb-subscriptions` has no lent frame. Without `compose-patterns` only the
shadow half applies. An off switch would reopen scenario 1, so there is none.

## Choices made

Approved by Chris Byrd, 2026-12-14.

1. The refusal is `503` `unavailable` (host-attested, the same client guidance as ADR-0196's not-owner refusal).
   Rejected: `403` `forbidden`, which a guest can raise itself and which reads like an `execute` refusal.
2. The pin names the owner of the reached definition, one per edge. Rejected: pinning the definition (route and
   owner), which also refuses when a pinned owner adds a more specific definition of its own, although that owner
   could already change the pinned code.
3. No warning at deploy when an exact edge pins a principal other than the writer. A warning would be an existence and
   ownership oracle about routes the writer may not execute, and a warning has no security effect. Recorded as a
   follow-up, not part of this change.

## Alternatives considered

- **Refuse or warn at deploy a switching verb, hook or registration that declares `*:`.** Breaks legitimate shapes
  (a lender dispatching to destinations that switch, a consumer's apply verbs, the ADR-0043 and 0044 compositions),
  closes only the switching verb itself and nothing transitive, and cannot see a shadow created later. A warning
  secures nothing.
- **Allow only pattern- and shadow-resolved targets that the lender owns or that switch.** "Shadow-resolved" needs a
  record of what the writer saw, which is this decision.
- **Pattern calls in a lent frame reach only verbs that switch.** Cheapest, but it refuses the lender's own per-instance
  class verbs and does nothing for exact-edge shadows (scenarios 3 and 4).
- **Admit the calling verb's own owner on pattern edges.** A pinned library could then dispatch by `*:` to its own
  owner's verbs. It is sound by induction, since every running non-native lent frame's owner is already the lender or
  a chosen owner, provided natives are excluded. Rejected for now so the rule fails closed (Chris Byrd, 2026-12-14);
  it can be adopted if a real library needs it.
- **Run a foreign pattern target as the request caller.** There is no request caller in a firing or a hook, and it
  changes a veto's authority silently.
- **The lender names trusted principals** (a policy action or deploy parameter). A new policy vocabulary, so a draft and
  x-restact schema change; opt-in only, and the default would still be this rule.
- **The lender must own every lent callee.** Breaks shared libraries and a registration to another owner's verb; ADR-0196
  rejected it already.

## Consequences

- A lender's own caller-run verbs, shared libraries reached by an exact edge, and a registration to another owner's
  verb keep working. A verb that dispatches by `*:<verb>` to another principal's verb stops, and the other principal's
  verb switches (`runs_as=owner`) or the dispatch moves to an exact edge the lender's owner writes.
- A calling verb's owner ends a refusal at an exact edge by saving the calling verb again (code or deploy; a policy or
  props write keeps the old pins), which re-records every edge and vouches for whatever the routes reach then, so the
  owner first finds who owns the verb the route reaches: for a shadow another principal deployed, the fix is the route. A
  registration is deleted and created again. The callee's owner ends it by making the verb switch, or its shadow is
  removed.
- A verb saved before this rule has no pins and refuses foreign callees until it is saved again.
- A pinned library's own `*:` call is refused under lent authority too: a pattern edge pins no one, so a library
  verb run on the lender's authority cannot dispatch by pattern to its own owner's verbs. It uses an exact edge, or the
  target switches.
- A verb written by a stranger and shared at a composed path is reachable only if the lending owner chose that owner
  by an exact edge. A consumer whose workspace members define caller-run verbs reached by a steward's `*:` verbs
  loses those until the verbs move to exact edges or switch.
- Registration outcomes gain `unavailable` errors for a shadowed target.

## Channel reach (consumer ADR-0052)

- **HTTP API.** The same `503` on invocation, accessor-served data-plane requests, async operation errors and firing
  outcomes; no new request or response member.
- **The MCP facet.** `invoke_verb` reaches the same path and answers the same code.
- **`restact mcp` bridge.** No change; it passes the problem through.
- **plugins/.** The error-code, publish-options, app-architecture and schedules cheat-sheets name the rule and what
  ends it.
- **restact-js.** It has exact edges only and resolves the deepest definition first, so it has the shadow half
  (restact-js ADR 0038 section 6). No change here.

## Residual risk

- A shadow already in place when the calling verb's owner writes an edge is pinned; saving the verb vouches for it.
  Every code write of the calling verb, a bug-fix `PUT :verb/code` and a rollback included, re-pins every exact edge to
  what resolves at that moment, and its owner cannot see the pins.
- The pinned owner may define more specific verbs wherever it owns objects, and a lending owner trusts that owner's
  code at every route the edge can reach.
- Pins come from the registry of the node that wrote them, which can lag a peer's deployment (the residual of
  ADR-0043); a missed shadow refuses, the safe direction.
- A caller of a public lent verb learns one bit: the reached verb belongs to an owner the lender did not choose. The
  detail names no route.
- Natives stay exempt. Another server without the rule has the hole; the draft does not require the check.

## References

restactd#2156, restactd#2137; restact-js ADR 0038 section 6; ADR-0039, ADR-0043, ADR-0044, ADR-0045, ADR-0052,
ADR-0060, ADR-0062, ADR-0118, ADR-0147, ADR-0196; protocol draft "Composition" rule 2, "Security Considerations".
