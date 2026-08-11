# ADR-0084 — `identity.invoker()`: the host-asserted frame originator, under a deploy-time grant (feature `identity-invoker`)

- Status: accepted 2026-08-10 — implemented on branch `feat/identity-invoker-adr-0084`,
  [PR #62](https://github.com/cognitivegears/restact/pull/62) (T18.11): the host-side grant
  storage + frame-originator tracking (`invoke_core`'s `invoker` thread, never reassigned by a
  `runs_as_owner` switch), the `wit/identity.wit` + js-runner `caller.invoker()` binding (real
  `js_runner.wasm` rebuild), descriptor visibility (`invoker: true`), discovery gating
  (`identity-invoker`, unconditional), the ADR's own test matrix (9 in-crate tests + a
  conformance check, both executor backends), and the draft §Caller Identity sentence landed
  verbatim. **Merge is pending Chris's byte-for-byte verification of that sentence** per the
  standing spec-change protocol — do not merge PR #62 until that review lands.
- Date: 2026-08-07
- Revised: 2026-08-08 — **the deploy-time grant variant is now the proposal**, replacing the
  original ambient shape (which this ADR had itself pre-offered the grant as fallback for). See
  "Why this ADR was rewritten" below.

## Why this ADR was rewritten

As first drafted, this ADR proposed `invoker()` as an **ambient** method on the `identity`
interface, with a deploy-time grant named as a fallback if ambient were judged too wide. A
foundations audit (2026-08-08) found that the ambient shape **contradicts the draft as written**:
draft §Caller Identity says *"A server MUST NOT expose, through this interface, any identity other
than the request's runs-as-caller principal"*, and an ambient `invoker()` inside a `runs_as=owner`
frame does exactly that. Worse, the ADR's own text conceded that the interface's ambience rationale
("reveals no authority the frame does not already embody; the value cannot leave except back to the
same caller") **does not transfer** to this method — so the shape was being justified on new grounds
while sitting inside a MUST NOT written for the old ones.

The ADR's own fallback is the better proposal on the merits, not merely the safer one, and it is
adopted here as the primary shape. Both recorded consumers had already stated they accept either
form, so nothing downstream is lost. The ambient variant is retained below as a rejected
alternative with the argument that was made for it, so a future reader finds a decision rather than
a deletion.

## Context — this is a recorded ask, twice over

- **moo-code's #1 open host request** (its HOST-REQUESTS.md §(g), the one request in that file
  still open): *"an ambient, host-asserted, unforgeable accessor exposing the subject that
  triggered a `runs_as=owner` invocation."* Two independent moo features hit the wall
  (`registry:allocate` accounting and the `@qt` quota transfer), each forced into an
  offer/consume handshake that exists **only because this method doesn't**.
- **[ADR-0044](0044-runs-as-owner.md)'s own threat model** names it — quoted in full, because the
  tail carries a reservation this ADR must answer, not elide: *"a compose/HTTP input is
  caller-controlled, so an input field would be trivially forgeable. A future ambient
  `identity.invoker()` (host-asserted, unforgeable) is the right vehicle **if demos need to know
  the trigger; excluded here to keep the surface minimal**."*

The minimal-surface rationale was correct on 2026-06-11, when the method had zero consumers and
`runs_as` itself was the day's surface. It no longer holds: there are now three recorded
consumers across two downstream repos — moo's `registry:allocate` accounting and `@qt` (each
shipping a workaround contraption today) and tabularasa's steward-apply verb (its Governance
milestone, the driving consumer for this filing) — and the workarounds are themselves surface:
moo's offer/consume handshake is five coordinated writes plus a replay cursor per use site,
invented once per consumer, versus one read-only accessor defined once in the host. The economy
argument has flipped sides. This ADR is the named vehicle, pinned.

## The ask

One additive method on the existing `identity` interface (`wit/identity.wit`, package
`rest-act:plugin@0.1.0`), reachable **only under a deploy-time grant on the verb that reads it**.
Illustrative sketch — the implementer owns the final WIT text:

```wit
/// The frame originator: the subject on whose behalf this whole invocation
/// tree runs — the principal against which the OUTERMOST authority-switched
/// frame's execute policy was checked, threaded unchanged through every
/// descendant frame. In a tree with no authority switch, equals subject().
/// Returns none when the originator is anonymous, AND when the reading verb
/// was not deployed with the invoker grant (deny-by-default). Host-asserted;
/// never derived from request input. Advertised as the `identity-invoker`
/// feature.
invoker: func() -> option<string>;
```

### The grant

`?invoker=1` at deploy, mirroring `runs_as=owner`'s existing deploy-time idiom
([ADR-0044](0044-runs-as-owner.md)) exactly:

1. **Set by the deployer, at deploy, on the reading verb** — never by a caller, never at invoke
   time, and never through a header or input field. Changing it is a redeploy, governed by the
   existing verb-replacement rule (draft §Verb declaration), so it cannot be flipped by anyone who
   could not already replace the verb's code.
2. **Descriptor-visible.** The verb descriptor advertises the grant (`invoker: true`), so it appears
   in discovery and in `OPTIONS`, exactly as `runsAs: "owner"` does. A caller can therefore
   determine **before invoking** that this verb will learn who triggered it, and decline. That is
   the whole difference from the ambient shape: the disclosure becomes an inspectable property of
   the verb rather than an invisible property of the host.
3. **Deny-by-default.** Without the grant, `invoker()` returns `none` in every frame. This is
   indistinguishable, to the verb, from an anonymous originator — deliberately, since a verb that
   needs the value is deployed with the flag by its own owner, and no consumer needs to tell the
   two apart. Callers get the honest signal from the descriptor, which is where it belongs.
4. **Per-frame.** The grant is evaluated against each frame's own verb descriptor, not inherited
   down a compose tree: a granted verb composed into by an ungranted one still reads the
   originator, and an ungranted callee of a granted caller still reads `none`. A grant is a
   property of the code that reads the value, which is the only place the disclosure lands.

### Semantics when granted, pinned

1. **Frame originator, not immediate caller.** `invoker()` returns the subject of the principal
   that invoked the **outermost** authority-switched frame (`runs_as=owner`, ADR-0044; registrant
   synthesis, [ADR-0039](0039-lifecycle-hooks-and-events.md)/
   [ADR-0045](0045-schedules-and-subscriptions.md)) in the current chain — ADR-0044 step 1's
   "real caller", captured at the moment execute policy was checked against it. Once set, the
   value threads down the entire subtree **unchanged**; a nested second `runs_as=owner` frame
   does *not* re-anchor it.

   Why immediate-caller is wrong, argued on the driving consumer: an approval flow is
   `human → steward:apply (runs_as=owner O) → helper (runs_as=owner O2)`. Under immediate-caller
   semantics the helper would see `O` — the *code's authority*, not the *intent's origin* — and a
   steward that refactors one step into a composed helper silently changes who gets recorded as
   approver. Frame-originator semantics record the human in every frame of the tree, which is the
   only value an audit trail can mean. (Immediate caller is also already derivable where it
   matters: a callee's execute policy was just checked against it.)

2. **Total within a granted frame, never trap.** In a tree with **no** authority switch,
   `invoker()` equals `subject()` — "the subject on whose behalf this tree runs" is well-defined in
   every frame, so a granted verb can log or key on it unconditionally, no am-I-switched branching.
   Anonymous originator → `none` (matching `subject()`'s convention). A granted frame can detect "I
   am running switched" by `invoker() != subject()`; the one ambiguity — an owner directly invoking
   their own `runs_as=owner` verb — is genuinely indistinguishable and harmless (authority and
   origin coincide).

3. **Server-initiated trees.** A schedule/subscription firing or lifecycle hook has no external
   caller; its originator is the **registrant** (the synthesized principal the tree starts as),
   so a granted frame reads the registrant subject — including through any `runs_as=owner` frame
   the firing reaches. Consistent with rule 1: the registrant *is* the principal the outermost
   frame's execute policy was checked against (ADR-0045 checks the target's execute policy against
   the synthesized registrant principal at registration time, mirroring what every firing runs as).

4. **Subject only.** No roles, scopes, groups, or claims of the originator are exposed — the same
   conservative attenuation as ADR-0044's owner synthesis (`registrant_principal`, the shared
   helper). Exposing originator roles would leak authority context into owner frames and reopen
   the threat modeling this method is meant to close cheaply.

5. **Unforgeable by construction.** The value is threaded by the host in `invoke_core` beside the
   existing principal switch — the same spine every path shares (direct HTTP, compose, accessor
   dispatch, both executor backends; ADR-0044: "the switch lives in `invoke_core`, so every path
   gets it uniformly"). It is never read from headers, input documents, or query params. Unlike
   any in-band field, it is therefore **safe to use as an authorization or accounting input** —
   that is the entire point (moo's per-subject quota debit; tabularasa's approver record). This
   *upgrades* ADR-0044's guidance: verb input remains attacker-controlled, but `invoker()`
   becomes the one caller-derived value that isn't.

### How this sits with draft §Caller Identity

Draft §Caller Identity currently reads, in a paragraph whose subject is the interface's
**ambience**: *"Unlike composition and object-data access, this capability is ambient: it conveys no
authority beyond what the caller already holds … A server MUST NOT expose, through this interface,
any identity other than the request's runs-as-caller principal."*

The grant variant does not rely on the ambience rationale — it deliberately gives up ambience,
placing this one method on the same deny-by-default, explicitly-granted, manifest-visible footing as
composition and object-data access, which is precisely the door draft §The guest contract (WIT)
describes for a new ability. But the MUST NOT, read literally, names the *interface*, not its
ambient surface, so accepting this ADR **requires one sentence of draft text**. Stating it here
verbatim, so acceptance is a decision rather than a discovery:

> A server MAY additionally expose, through this interface, the **frame originator** of an
> authority-switched invocation ({{exec-identity}}), as an OPTIONAL feature (token
> `identity-invoker`). This exposure is NOT ambient: it MUST be granted at deploy time on the
> reading verb, MUST be advertised in that verb's descriptor so callers can inspect it before
> invoking, and MUST return none where it has not been granted. Apart from this explicitly granted
> value, a server MUST NOT expose through this interface any identity other than the request's
> runs-as-caller principal.

That amendment lands with the implementing change, not with this ADR: while this ADR is `proposed`
and unimplemented, the draft correctly describes a server that does not have the feature.

### WIT additivity and versioning

The `rest-act:plugin@0.1.0` package is frozen; the established idiom is **a new method on an
existing interface, a new discovery feature token, no world/package version change** — exactly
how `identity` itself gained `groups()` ([ADR-0027](0027-caller-identity-capability.md)'s
addendum, feature `caller-groups`), and how the object interface has grown since
([ADR-0033](0033-object-capability-shape-and-set-at.md) `set-at`/`shape`,
[ADR-0061](0061-atomic-conditional-writes-and-cas.md) `object-cas`,
[ADR-0071](0071-verb-object-query.md) `verb-object-query`,
[ADR-0080](0080-verb-self-path.md) `object-self-path`). Already-compiled components keep linking
(they never import the new method); a component that *does* import `invoker` fails to link on an
older host — which is the versioning mechanism working as designed, and why the feature token
exists: authors probe discovery for `identity-invoker` before deploying a verb that imports it.
Per the same precedents, a js-runner binding (`caller.invoker()`) means a real `js_runner.wasm`
rebuild + downstream vendored resync; the py-runner may lag, per the
`get-bytes`/`set-at-if`/`query`/`path` precedent.

Note that under the grant variant the token and the grant answer two different questions: the
**token** says the server implements the method at all (so the component will link and the deploy
flag is accepted); the **grant** says this particular verb may read a value through it.

### The exposure, argued on its own terms

The information at stake is real and the grant does not make it free — it makes it visible and
opt-in. Stated without varnish:

- **It is the setuid norm, and ADR-0044 chose the setuid frame.** Unix setuid programs have
  always seen the real uid beside the effective one (`getuid()` next to `geteuid()`) — the
  invoked-code-knows-who-invoked-it contract is fifty years of precedent for exactly this
  authority shape, not a novel disclosure.
- **The information already flows — today it flows forged.** A caller who triggers an owner's
  verb has disclosed their identity to the host (execute policy evaluated it) and, in every
  caller-run frame, to verb code (`subject()`); caller-run verbs routinely persist it (`$owner`
  stamps, history attribution). The only place it is hidden is inside switched frames — and the
  recorded consumers all smuggle it there anyway, via input fields (forgeable) or offer/consume
  contraptions. `invoker()` replaces unverified flow with host-asserted flow; it does not create
  the flow.
- **What the grant buys, and it is the decisive difference: there is no retroactive delta.**
  Under the ambient shape, every already-deployed `runs_as=owner` verb would have gained caller
  visibility the day the feature shipped — a behavior change to running systems, affecting verbs
  whose owners never asked for it. Under the grant, nothing changes for any existing verb until its
  own owner redeploys with `?invoker=1`, and the redeploy is visible in the descriptor from that
  moment. A caller who assumed pseudonymity toward verb owners loses it only against verbs that
  say so.

## Consumers

- **tabularasa (the driving one, its Governance milestone):** a steward-apply verb
  (`runs_as=owner`, deployed `?invoker=1`) executes an approved proposal and records
  `approvedBy: caller.invoker()` — the human whose click triggered the apply, host-asserted,
  un-spoofable by the proposal document or any composed layer. Without this method, the approver
  would be a client-supplied input field — exactly the forgery ADR-0044 warns about — or another
  offer/consume handshake. The verb is its own, so it sets its own grant.
- **moo-code (recorded, HOST-REQUESTS.md §(g)):** `registry:allocate` debits a tamper-proof
  per-subject tally wholly inside the owner frame (today: a caller-owned tally object a client
  can reset — quota enforced for cooperating clients only); `@qt` collapses from a five-write
  offer/consume handshake with a wizard-side replay cursor to a single verb naming the receiver
  directly. Both verbs are wizard-owned, so both are grantable by their own deployer.

## Alternatives considered

- **Ambient exposure (this ADR's own original proposal).** Rejected, and this is the substantive
  change of the 2026-08-08 revision. Against it: it contradicts draft §Caller Identity's MUST NOT
  as written; the interface's ambience rationale does not transfer (the ADR conceded this while
  proposing it); it silently changes the behavior of every deployed `runs_as=owner` verb on the day
  it ships; and the disclosure is invisible to callers, who have no descriptor field to inspect and
  no way to decline. For it, honestly: it is a single subject string, it is one fewer deploy flag
  and one fewer descriptor field, and it costs no per-verb configuration. That saving is real but
  small, and it is exactly what buys caller-inspectable disclosure — a bad trade for a value whose
  entire purpose is to be recorded about a third party.
- **Immediate-caller semantics.** Lost per rule 1: records code authority instead of intent
  origin, and makes attribution refactoring-sensitive.
- **`none` outside switched frames** (the strictly-minimal reading of moo's ask). Lost: forces
  every granted consumer to branch on frame kind for a value that has an obvious total meaning, and
  "am I switched" stays derivable under the total semantics anyway.
- **An in-band trigger field in hook-style payloads, generalized.** Works for host-constructed
  hook payloads only; compose/HTTP inputs are caller-controlled — rejected by ADR-0044 itself,
  which is what makes this method the right vehicle.
- **Full originator principal (roles/claims included).** Lost per rule 4 — wider than any named
  consumer needs, and it re-imports the authority-leak questions ADR-0044's subject-only
  synthesis settled.
- **A per-object or per-caller policy on who may be revealed.** Lost as scope: it would be a second
  authorization surface for a single subject string, and the descriptor-visible grant already gives
  the caller the one thing a policy would give them — advance notice, with the option not to invoke.

## Non-goals

No change to execute-policy evaluation, billing (ADR-0044 rule 4: cost never switches — the
denial-of-wallet analysis there is untouched), C2 function purity, or the `runs_as` mechanics
themselves. This is a read-only, host-asserted, subject-only accessor behind a deploy-time grant,
plus one discovery token and one descriptor field.

## Consequences if accepted

- **No retroactive delta.** Existing verbs are unaffected until their own owner redeploys with
  `?invoker=1`; from that redeploy the disclosure is visible in the verb's descriptor. Release notes
  should still say the capability exists.
- `wit/identity.wit` gains one method; discovery gains `identity-invoker`; the verb descriptor gains
  an `invoker` boolean beside `runsAs`; the deploy surface gains `?invoker=1`; the js-runner gains a
  binding (real wasm rebuild + downstream vendored resync); the frozen `world.wit` is untouched.
- Draft §Caller Identity gains the sentence drafted above, in the same change.
- Both moo workarounds become deletable (the offer/consume handshake and the cooperating-clients
  quota caveat); the driving consumer's approver record becomes host-asserted.
- Test surface, per the ADR-0044/0080 pattern: in-crate coverage for the unswitched-equals-subject
  case, the nested-switch non-re-anchor, the registrant-originator firing, anonymous → `none`,
  **ungranted → `none` on every path**, the per-frame grant (granted callee under ungranted caller
  and the converse), the descriptor field, accessor dispatch, and both executor backends; a
  conformance check gated on `identity-invoker`; the discovery token in `spike-smoke.sh`.

## Consequences if declined

The recorded consumers keep their workarounds: moo's quota stays cooperating-clients-only and
`@qt` keeps its five-write handshake; tabularasa's approver record ships as a client-supplied
field explicitly labeled unverified, or adopts the offer/consume shape. ADR-0044's "excluded here
to keep the surface minimal" then deserves an amendment recording that the exclusion was
re-examined with three consumers on the table and reaffirmed — so the next consumer finds a
decision, not a deferral.

## References

- [ADR-0044](0044-runs-as-owner.md) — the setuid frame, the deploy-time-grant idiom this ADR
  mirrors, the threat-model sentence naming this method, and the billing asymmetry preserved here;
  [ADR-0008](0008-execution-identity-runs-as-caller.md) — the C1 default;
  [ADR-0027](0027-caller-identity-capability.md) — the `identity` interface and the `groups()`
  addendum this ask's additivity follows; [ADR-0039](0039-lifecycle-hooks-and-events.md) /
  [ADR-0045](0045-schedules-and-subscriptions.md) — registrant authority and the
  registration-time execute check rule 3 mirrors; [ADR-0079](0079-fresh-key-deploy-authorization.md)
  — the expose-existing-authority posture the grant variant keeps this ask inside.
- `wit/identity.wit` (the interface extended), `host/src/wasm_exec.rs` (`invoke_core`, the
  principal-switch spine the value threads beside), and the descriptor/deploy path that already
  carries `runs_as=owner`.
- Consumer records: moo-code `HOST-REQUESTS.md` §(g) and its DESIGN.md forgery analysis;
  tabularasa `docs/notes/upstream-ask-identity-invoker.md` (the approved ask this ADR files),
  `docs/plans/next-phase-roadmap.md` (the consumer milestone), and
  `docs/notes/adr-foundations-audit-2026-08-08.md` (the audit finding that drove this revision).
