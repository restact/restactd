---
status: accepted
amends: [60]
summary: >-
  identity.invoker() returns the subject on whose behalf an invocation tree runs (the frame originator),
  only to a verb its owner deployed with ?invoker=1 (descriptor-visible, per-frame). Without the grant, or
  below a runs_as=owner verb whose owner the reading verb's invokerVia does not list, the read ends the verb
  with 403. Never derived from input; feature identity-invoker.
---
# ADR-0084 — `identity.invoker()`: the host-asserted frame originator, under a deploy-time grant (feature `identity-invoker`)

## Context

Inside a `runs_as=owner` frame ([ADR-0044](0044-runs-as-owner.md)) a verb sees its owner as
`subject()`; the real caller is hidden. A verb that must attribute work to the human who triggered
it (a per-subject quota debit, an approver record) has only forgeable options: an input field
(caller-controlled, which ADR-0044's threat model calls "trivially forgeable") or an
offer/consume handshake of coordinated writes plus a replay cursor per use site. ADR-0044 named
"a future ambient `identity.invoker()` (host-asserted, unforgeable)" as the right vehicle and
excluded it "to keep the surface minimal". The workaround cost exceeds the surface cost: two
downstream consumers were forced into forgeable or contrived workarounds, and the workaround is
itself surface, invented once per consumer instead of once in the host.

An **ambient** `invoker()` (like the rest of `identity`) contradicts this sentence of the draft's
§Caller Identity: "A server MUST NOT expose, through this interface, any identity other than the
request's runs-as-caller principal". The interface's ambience rationale (it reveals no authority the
frame does not already embody) does not transfer to a method whose purpose is to reveal a third
party. The deploy-time grant shape below does not rely on ambience.

## Decision

One additive method on the existing `identity` interface (`wit/identity.wit`, package
`rest-act:plugin@0.1.0`), `invoker: func() -> option<string>`, reachable **only under a deploy-time
grant on the verb that reads it**, and advertised as the discovery feature
**`identity-invoker`**. Unless the operator discloses (`identity-real`), it returns the pairwise form of
the originator over the frame's verb owner ([ADR-0173](0173-pairwise-caller-identity.md)). The shipped WIT in `wit/identity.wit` is the normative text; draft
§Caller Identity carries the MUST-level contract (optional feature; not ambient; granted at deploy
time; descriptor-visible; refused where not granted).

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
3. **Deny-by-default.** Without the grant a call of `invoker()` ends the verb with `403` `forbidden`
   in every frame, and the detail says to deploy the verb with `invoker=1`. Returning `none` would
   look like an anonymous originator: a verb that keeps a list of blocked people would let everybody
   in, and nobody would see an error.
4. **Per-frame.** The grant is evaluated against each frame's own verb descriptor, not inherited
   down a compose tree: a granted verb composed into by an ungranted one can still read the
   originator; an ungranted callee of a granted caller is refused.

### Semantics when granted

1. **Frame originator, not immediate caller.** `invoker()` returns the subject of the principal that
   invoked the **outermost** authority-switched frame (`runs_as=owner`; registrant synthesis,
   [ADR-0039](0039-lifecycle-hooks-and-events.md)/[ADR-0045](0045-schedules-and-subscriptions.md))
   — ADR-0044 step 1's "real caller", captured when execute policy was checked against it. It
   threads down the whole subtree **unchanged**; a nested `runs_as=owner` frame does not re-anchor
   it (`invoke_core`'s `invoker` thread is never reassigned by a switch). Immediate-caller
   semantics would record the code's authority instead of the intent's origin, and a refactor into
   a composed helper would silently change who is recorded as approver.
2. **The originator or a refusal, never another name.** With no authority switch `invoker()` equals
   `subject()`; an anonymous originator returns `none`, and `none` means nothing else. Where rule 6
   does not let the frame read the originator, the verb ends. A frame that reads a value detects "I
   am running switched" by `invoker() != subject()`; the one ambiguity (an owner invoking their own
   `runs_as=owner` verb) is harmless since authority and origin coincide.
3. **Server-initiated trees.** A schedule or subscription firing or a lifecycle hook has no external
   caller; its originator is the **registrant** (the synthesized principal the tree starts as),
   including through any `runs_as=owner` frame the firing reaches, and rule 6 applies to it as to any
   other originator.
4. **Subject only.** No roles, scopes, groups or claims of the originator, the same attenuation as
   ADR-0044's owner synthesis (`registrant_principal`).
5. **Unforgeable by construction.** The host threads the value in `invoke_core` beside the existing
   principal switch, the spine every path shares (direct HTTP, compose, accessor dispatch, both
   executor backends). It is never read from headers, inputs or query params, so unlike any in-band
   field it is **safe to use as an authorization or accounting input** — the one caller-derived
   value that is not attacker-controlled. Verb input remains attacker-controlled.
6. **Read only where every step of the call chain can be relied on.** A composed verb's execute policy is
   checked against the principal the calling frame runs as. Below another owner's `runs_as=owner`
   verb that is this other owner, whose code chose the call, and not the originator. A frame may
   therefore read the originator only when, at every call on the way from the root down to it, the
   calling frame runs as one of these, compared by subject:
   - the principal the tree started as;
   - the owner of the verb it calls. The anonymous owner does not count, since it is nobody's
     account;
   - an account that the policy of the verb it calls lists in `invokerVia` (rule 7).

   The root frame may always read it. One owner's verbs, and code that runs as the caller, pass it
   on, and a later step cannot repair one that was not allowed. In every other frame the read ends
   the verb with `403` `forbidden`. Verb code cannot catch this: a caught error would become an answer, such
   as "not on the list". The detail is a fixed sentence that says what to set and names no
   principal and no route. A composing verb gets an `invocation-error` with the code `forbidden`,
   and the status stays `403` when it passes that on. A verb that does not ask is not affected.
   `NativeCtx::invoker()` and `real_invoker()` follow the same rule and return the refusal; the
   invocation then fails with `forbidden` even if the handler ignores it.
7. **`invokerVia`: the accounts the verb's owner trusts to call for somebody else.** It is an
   optional member of the verb's policy: `{"execute":["sub:site"],"invokerVia":["sub:site"]}`.
   - It takes one `sub:<id>` matcher or an array of them, at most 64, each at most 512 bytes. Any
     other matcher is `400` `invalid-input`. There is no value for "every account", which would be
     the case rule 6 closes.
   - Only the verb's owner may set it (`manage`). A policy write that leaves it out keeps it, an
     empty array clears it, and a redeploy, a code replacement and a rollback keep it. A definition
     that another principal creates by saving code over an inherited verb
     ([ADR-0215](0215-saving-code-over-an-inherited-verb.md)) starts without it, and `admin-reown`
     clears it together with the grant.
   - `GET …:verb/policy` shows it, when it is not empty, to whoever may read the policy. The
     descriptor does not, since that would publish account names to everybody who may discover the
     verb.
   - It admits nobody to the verb, which `execute` decides, and a listed account cannot make up a
     name: the value is still the originator the host recorded. Without the `invoker` grant it has
     no effect.
   - It is stored in the deployment record beside the grant, so both execution modes and every store
     apply it alike. A native verb's list is in its `NativeVerbSpec`, beside `invoker_grant`.

### Additivity and versioning

The idiom for the `rest-act:plugin@0.1.0` package ([ADR-0116](0116-wit-freeze-scope.md)) is a new method on an existing interface
plus a feature token and no world/package version change (as `identity.groups()` in
[ADR-0027](0027-caller-identity-capability.md), and the object interface's growth in ADR-0033/0061/
0071/0080). Already-compiled components keep linking; a component importing `invoker` fails to link
on an older host, which is why authors probe discovery for `identity-invoker` first. The **token**
says the server implements the method; the **grant** says this verb may read a value through it.
The js-runner and the py-runner expose `caller.invoker()`.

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

- **Ambient exposure.** Rejected: it contradicts that MUST NOT, its ambience
  rationale does not transfer, it silently changes every deployed `runs_as=owner` verb, and the
  disclosure is invisible to callers. Its saving (one fewer flag and descriptor field) is small and
  is exactly what buys caller-inspectable disclosure.
- **Immediate-caller semantics.** Lost per rule 1.
- **`none` outside switched frames.** Lost: forces every granted consumer to branch on frame kind;
  "am I switched" stays derivable under the total semantics.
- **The originator in every frame of a granted verb.** Lost: another owner's `runs_as=owner` verb
  could call a granted verb in the name of its own caller, and the reading verb could not tell.
- **The calling owner in place of the originator, below that owner's switch.** Lost: an application
  that asks a person's hook "may this visitor come in?" would be named in the visitor's place, so a
  list of blocked people would let everybody in without an error.
- **`none` below another owner's switch.** Lost: a verb cannot tell it from an anonymous originator.
- **Refusing the call instead of the read.** Lost: it refuses verbs that do not use the value on that
  path.
- **An error value the verb can handle.** Lost: a `catch` around the read would turn the refusal
  into an answer.
- **An operator's list of trusted accounts.** Lost: the operator would answer for the owner of each
  reading verb, and on a server without a list no such verb could be asked. It can be added later.
- **A deploy parameter beside `invoker=1`.** Lost: each redeploy that forgot it would drop it, and
  showing it would put account names in the descriptor.
- **Trusting each account that `execute` names.** Lost: `execute` also names people who call
  directly, and each one's `runs_as=owner` verb could then use anybody's name.
- **Listing verbs instead of accounts.** Lost: it needs rules for patterns and shadowing. Only the
  owner of a `runs_as=owner` verb can change its code, so the account is what is trusted.
- **A second function that names the account whose code made the call.** Not a substitute: a verb
  that calls only `invoker()` would keep the gap. It can be added later.
- **An in-band trigger field in hook-style payloads.** Works only for host-constructed payloads;
  compose/HTTP inputs are caller-controlled.
- **Full originator principal (roles/claims).** Wider than any consumer needs; re-imports the
  authority-leak questions ADR-0044's subject-only synthesis settled.
- **A per-object or per-caller policy on who may be revealed.** A second authorization surface for
  one subject string; the descriptor-visible grant already gives the caller advance notice.

## Consequences

- `wit/identity.wit` gains one method; discovery gains `identity-invoker`; the descriptor gains an
  `invoker` boolean beside `runsAs`; the deploy surface gains `?invoker=1`; the js-runner gains a
  binding; `world.wit` is untouched.
- No change to execute-policy evaluation, billing (ADR-0044 rule 4: cost never switches), function
  purity, or the `runs_as` mechanics. The consumer workarounds (offer/consume handshakes, a
  client-supplied approver field) become deletable.
- **A hook that an application asks about a visitor has to list the application's account.** Its owner
  sets this once. Without the entry every read of `invoker()` in the hook fails, so the mistake is
  seen and lets nobody in.
- **A shared helper that calls `invoker()` cannot be used from a stranger's `runs_as=owner` verb**
  unless its owner lists that stranger. The way round is an outer verb that runs as the caller, calls
  the helper and leaves only the privileged part to a `runs_as=owner` verb.
- **Listing an account trusts every `runs_as=owner` verb it has or will have.** A call that reaches such
  a verb through an account it did not allow is refused all the same (rule 6).
- **A verb should ask before it writes.** What it wrote before a refusal is treated as after any other
  failure.
- **What stays with the originator in every frame:** billing, quotas, llm budget keys, the audit
  line, the write scope and site checks. They do not depend on whether a verb may read it.
- **What a hostile owner gains:** nothing. Names are only withheld. Its `runs_as=owner` verb can make its
  own call fail, and learns from that that the called verb does not list its account.
- **Reach.** HTTP and `/mcp` get the rule from the host. The policy tool of `restact mcp` sends and shows
  `invokerVia`.
- Tests are the source of truth: in-crate coverage for unswitched-equals-subject, rule 6 over nested
  switches of one owner and of several, registrant-originator firing, anonymous, the refusal
  without the grant on every path, per-frame grant and the descriptor field (both executor
  backends), `invokerVia` on every store, the owner-only grant gate in `management.rs`, and
  conformance checks gated on `identity-invoker`.

## References

- [ADR-0044](0044-runs-as-owner.md) — the setuid frame, the deploy-time-grant idiom, the
  threat-model sentence naming this method; [ADR-0008](0008-execution-identity-runs-as-caller.md);
  [ADR-0027](0027-caller-identity-capability.md); [ADR-0039](0039-lifecycle-hooks-and-events.md) /
  [ADR-0045](0045-schedules-and-subscriptions.md) — registrant authority;
  [ADR-0060](0060-verb-redeploy-write-acl.md) — the owner-only precedent.
- `wit/identity.wit`, `invoke_core` in `host/src/wasm_exec.rs`, and the descriptor/deploy path in
  `host/src/management.rs` that already carries `runs_as=owner`.
