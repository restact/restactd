---
status: accepted
amends: [60]
summary: >-
  identity.invoker() returns the subject on whose behalf an authority-switched invocation tree runs
  (the frame originator, unchanged down the tree), only to a verb deployed with ?invoker=1 by its
  owner (descriptor-visible, deny-by-default, per-frame). Subject only, never derived from input;
  advertised as feature identity-invoker.
---
# ADR-0084 — `identity.invoker()`: the host-asserted frame originator, under a deploy-time grant (feature `identity-invoker`)

Amended by [ADR-0173](0173-pairwise-caller-identity.md): `invoker()` returns the pairwise form of the originator over the frame's verb owner unless the operator discloses (`identity-real`).

## Context

Inside a `runs_as=owner` frame ([ADR-0044](0044-runs-as-owner.md)) a verb sees its owner as
`subject()`; the real caller is hidden. A verb that must attribute work to the human who triggered
it (a per-subject quota debit, an approver record) has only forgeable options: an input field
(caller-controlled, which ADR-0044's threat model calls "trivially forgeable") or an
offer/consume handshake of coordinated writes plus a replay cursor per use site. ADR-0044 named
"a future ambient `identity.invoker()` (host-asserted, unforgeable)" as the right vehicle and
excluded it "to keep the surface minimal". The workaround cost now exceeds the surface cost: two
downstream consumers were forced into forgeable or contrived workarounds, and the workaround is
itself surface, invented once per consumer instead of once in the host.

An **ambient** `invoker()` (like the rest of `identity`) contradicts the draft's §Caller Identity
as it stood: "A server MUST NOT expose, through this interface, any identity other than the
request's runs-as-caller principal". The interface's ambience rationale (it reveals no authority the
frame does not already embody) does not transfer to a method whose purpose is to reveal a third
party. The deploy-time grant shape below does not rely on ambience.

## Decision

One additive method on the existing `identity` interface (`wit/identity.wit`, package
`rest-act:plugin@0.1.0`), `invoker: func() -> option<string>`, reachable **only under a deploy-time
grant on the verb that reads it**, and advertised as the discovery feature
**`identity-invoker`**. The shipped WIT in `wit/identity.wit` is the normative text; draft
§Caller Identity carries the MUST-level contract (optional feature; not ambient; granted at deploy
time; descriptor-visible; none where not granted).

### The grant

`?invoker=1` at deploy, mirroring `runs_as=owner`'s deploy-time idiom:

1. **Owner-only, at deploy, on the reading verb.** Only the verb's **owner** may set it, never a
   caller, never at invoke time, never through a header or input field. A `write`-grantee
   (ADR-0060) cannot set it on a fresh replacement and cannot replace the code under a preserved
   grant (`PUT :verb/code` refuses a non-owner when the resolved verb carries the grant): the grant
   is descriptor-visible precisely so a caller can trust who chose it, and replacing the code under
   it would let unreviewed code read the originator. This mirrors ADR-0060 D2/D3 for `runs_as=owner`.
   `admin-reown` clears the grant ([ADR-0111](0111-ownership-is-fixed-admin-reown.md)).
2. **Descriptor-visible.** The verb descriptor advertises `invoker: true` in discovery and `OPTIONS`,
   as `runsAs: "owner"` does, so a caller can determine **before invoking** that the verb will
   learn who triggered it, and decline. The disclosure is an inspectable property of the verb.
3. **Deny-by-default.** Without the grant `invoker()` returns `none` in every frame, which a verb
   cannot tell from an anonymous originator (deliberate: a verb that needs the value is deployed
   with the flag by its own owner).
4. **Per-frame.** The grant is evaluated against each frame's own verb descriptor, not inherited
   down a compose tree: a granted verb composed into by an ungranted one still reads the
   originator; an ungranted callee of a granted caller reads `none`.

### Semantics when granted

1. **Frame originator, not immediate caller.** `invoker()` returns the subject of the principal that
   invoked the **outermost** authority-switched frame (`runs_as=owner`; registrant synthesis,
   [ADR-0039](0039-lifecycle-hooks-and-events.md)/[ADR-0045](0045-schedules-and-subscriptions.md))
   — ADR-0044 step 1's "real caller", captured when execute policy was checked against it. It
   threads down the whole subtree **unchanged**; a nested `runs_as=owner` frame does not re-anchor
   it (`invoke_core`'s `invoker` thread is never reassigned by a switch). Immediate-caller
   semantics would record the code's authority instead of the intent's origin, and a refactor into
   a composed helper would silently change who is recorded as approver.
2. **Total within a granted frame, never trap.** With no authority switch `invoker()` equals
   `subject()`; an anonymous originator returns `none`. A granted frame detects "I am running
   switched" by `invoker() != subject()`; the one ambiguity (an owner invoking their own
   `runs_as=owner` verb) is harmless since authority and origin coincide.
3. **Server-initiated trees.** A schedule or subscription firing or a lifecycle hook has no external
   caller; its originator is the **registrant** (the synthesized principal the tree starts as),
   including through any `runs_as=owner` frame the firing reaches.
4. **Subject only.** No roles, scopes, groups or claims of the originator, the same attenuation as
   ADR-0044's owner synthesis (`registrant_principal`).
5. **Unforgeable by construction.** The host threads the value in `invoke_core` beside the existing
   principal switch, the spine every path shares (direct HTTP, compose, accessor dispatch, both
   executor backends). It is never read from headers, inputs or query params, so unlike any in-band
   field it is **safe to use as an authorization or accounting input** — the one caller-derived
   value that is not attacker-controlled. Verb input remains attacker-controlled.

### Additivity and versioning

The `rest-act:plugin@0.1.0` package is frozen; the idiom is a new method on an existing interface
plus a feature token and no world/package version change (as `identity.groups()` in
[ADR-0027](0027-caller-identity-capability.md), and the object interface's growth in ADR-0033/0061/
0071/0080). Already-compiled components keep linking; a component importing `invoker` fails to link
on an older host, which is why authors probe discovery for `identity-invoker` first. The **token**
says the server implements the method; the **grant** says this verb may read a value through it.
The js-runner exposes `caller.invoker()`; the py-runner may lag, per the
`get-bytes`/`set-at-if`/`query`/`path` precedent.

### The exposure, argued on its own terms

- **It is the setuid norm.** Setuid programs have always seen the real uid beside the effective one;
  ADR-0044 chose the setuid frame.
- **The information already flows, today forged.** A caller who triggers an owner's verb has
  disclosed their identity to the host and, in caller-run frames, to verb code; it is hidden only
  inside switched frames, where consumers smuggle it anyway. `invoker()` replaces unverified flow
  with host-asserted flow; it does not create the flow.
- **No retroactive delta.** An ambient shape would have given every already-deployed `runs_as=owner`
  verb caller visibility the day it shipped. Under the grant nothing changes for any existing verb
  until its own owner redeploys with `?invoker=1`, visible in the descriptor from then on. A caller
  who assumed pseudonymity toward verb owners loses it only against verbs that say so.

## Alternatives considered

- **Ambient exposure.** Rejected: it contradicts the draft's MUST NOT as it stood, its ambience
  rationale does not transfer, it silently changes every deployed `runs_as=owner` verb, and the
  disclosure is invisible to callers. Its saving (one fewer flag and descriptor field) is small and
  is exactly what buys caller-inspectable disclosure.
- **Immediate-caller semantics.** Lost per rule 1.
- **`none` outside switched frames.** Lost: forces every granted consumer to branch on frame kind;
  "am I switched" stays derivable under the total semantics.
- **An in-band trigger field in hook-style payloads.** Works only for host-constructed payloads;
  compose/HTTP inputs are caller-controlled.
- **Full originator principal (roles/claims).** Wider than any consumer needs; re-imports the
  authority-leak questions ADR-0044's subject-only synthesis settled.
- **A per-object or per-caller policy on who may be revealed.** A second authorization surface for
  one subject string; the descriptor-visible grant already gives the caller advance notice.

## Consequences

- `wit/identity.wit` gains one method; discovery gains `identity-invoker`; the descriptor gains an
  `invoker` boolean beside `runsAs`; the deploy surface gains `?invoker=1`; the js-runner gains a
  binding; the frozen `world.wit` is untouched.
- No change to execute-policy evaluation, billing (ADR-0044 rule 4: cost never switches), function
  purity, or the `runs_as` mechanics. The consumer workarounds (offer/consume handshakes, a
  client-supplied approver field) become deletable.
- Tests are the source of truth: in-crate coverage for unswitched-equals-subject, nested-switch
  non-re-anchor, registrant-originator firing, anonymous, ungranted-is-`none` on every path,
  per-frame grant and the descriptor field (both executor backends), the owner-only grant gate in
  `management.rs`, and a conformance check gated on `identity-invoker`.

## References

- [ADR-0044](0044-runs-as-owner.md) — the setuid frame, the deploy-time-grant idiom, the
  threat-model sentence naming this method; [ADR-0008](0008-execution-identity-runs-as-caller.md);
  [ADR-0027](0027-caller-identity-capability.md); [ADR-0039](0039-lifecycle-hooks-and-events.md) /
  [ADR-0045](0045-schedules-and-subscriptions.md) — registrant authority;
  [ADR-0060](0060-verb-redeploy-write-acl.md) — the owner-only precedent.
- `wit/identity.wit`, `invoke_core` in `host/src/wasm_exec.rs`, and the descriptor/deploy path in
  `host/src/management.rs` that already carries `runs_as=owner`.
