# ADR-0084 — `identity.invoker()`: the host-asserted frame originator (feature `identity-invoker`)

- Status: proposed (an incoming design ask from two downstream consumers; no implementation)
- Date: 2026-08-07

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
shipping a workaround contraption today) and tabularasa's steward-apply verb (its M17 milestone,
the driving consumer for this filing) — and the workarounds are themselves surface: moo's
offer/consume handshake is five coordinated writes plus a replay cursor per use site, invented
once per consumer, versus one read-only accessor defined once in the host. The economy argument
has flipped sides. This ADR is the named vehicle, pinned.

## The ask

One additive method on the existing `identity` interface (`wit/identity.wit`, package
`rest-act:plugin@0.1.0`). Illustrative sketch — the implementer owns the final WIT text:

```wit
/// The frame originator: the subject on whose behalf this whole invocation
/// tree runs — the principal against which the OUTERMOST authority-switched
/// frame's execute policy was checked, threaded unchanged through every
/// descendant frame. In a tree with no authority switch, equals subject().
/// None when the originator is anonymous. Host-asserted; never derived from
/// request input. Advertised as the `identity-invoker` feature.
invoker: func() -> option<string>;
```

### Semantics, pinned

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

2. **Total, never trap.** In a tree with **no** authority switch, `invoker()` equals `subject()`
   — "the subject on whose behalf this tree runs" is well-defined in every frame, so verbs can
   log or key on it unconditionally, no am-I-switched branching. Anonymous originator → `none`
   (matching `subject()`'s convention). A frame can detect "I am running switched" by
   `invoker() != subject()`; the one ambiguity — an owner directly invoking their own
   `runs_as=owner` verb — is genuinely indistinguishable and harmless (authority and origin
   coincide).

3. **Server-initiated trees.** A schedule/subscription firing or lifecycle hook has no external
   caller; its originator is the **registrant** (the synthesized principal the tree starts as),
   so `invoker()` returns the registrant subject in every frame below — including through any
   `runs_as=owner` frame the firing reaches. Consistent with rule 1: the registrant *is* the
   principal the outermost frame's execute policy was checked against (ADR-0045 checks the
   target's execute policy against the synthesized registrant principal at registration time,
   mirroring what every firing runs as).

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
Per the same precedents, a js-runner binding (`identity.invoker()`) means a real `js_runner.wasm`
rebuild + downstream vendored resync; the py-runner may lag, per the
`get-bytes`/`set-at-if`/`query`/`path` precedent.

### Ambient — argued on this method's own terms

`identity`'s existing ambience rationale ("reveals no authority the frame doesn't already embody;
the value cannot leave except back to the same caller") does **not** transfer to `invoker()`, and
this ADR does not borrow it: in a `runs_as=owner` frame the verb is *not* executing as the
invoker, and the value *can* leave — into owner-authored storage, readable by the owner and
whoever they grant. That outbound flow is the feature (audit trails, per-subject tallies), so the
exposure must be justified directly:

- **It is the setuid norm, and ADR-0044 chose the setuid frame.** Unix setuid programs have
  always seen the real uid beside the effective one (`getuid()` next to `geteuid()`) — the
  invoked-code-knows-who-invoked-it contract is fifty years of precedent for exactly this
  authority shape, not a novel disclosure.
- **The information already flows — today it flows forged.** A caller who triggers an owner's
  verb has disclosed their identity to the host (execute policy evaluated it) and, in every
  caller-run frame, to verb code (`subject()`); caller-run verbs routinely persist it (`$owner`
  stamps, history attribution). The only place it is hidden is inside switched frames — and the
  recorded consumers all smuggle it there anyway, via input fields (forgeable) or offer/consume
  contraptions (five writes and a cursor). `invoker()` replaces unverified flow with
  host-asserted flow; it does not create the flow.
- **The delta, stated without varnish: every already-deployed `runs_as=owner` verb gains caller
  visibility the day this ships.** A caller who assumed pseudonymity toward a verb *owner* (while
  authenticated to the host) loses it for switched frames. No spec text ever promised that
  pseudonymity — ADR-0044 withheld the identity to keep surface minimal, not as a caller privacy
  guarantee — but it is a behavior change to running systems and is restated in the consequences
  below so it is decided, not discovered.

**Fallback if this repo judges ambient too wide:** a deploy-time opt-in on the *consuming* verb
(`?invoker=1`, mirroring `runs_as`'s own deploy-time idiom), making the disclosure visible in the
verb's descriptor so callers can inspect it. The driving consumer's verb is its own either way,
so it accepts the grant variant without complaint — ambient is proposed first only because the
value is a single subject string, the exposure argument above stands on its own, and a grant adds
a descriptor field plus a policy question (who may flip it?) for marginal caller benefit.

## Consumers

- **tabularasa (the driving one, its M17):** a steward-apply verb (`runs_as=owner`) executes an
  approved proposal and records `approvedBy: identity.invoker()` — the human whose click
  triggered the apply, host-asserted, un-spoofable by the proposal document or any composed
  layer. Without this method, the approver would be a client-supplied input field — exactly the
  forgery ADR-0044 warns about — or another offer/consume handshake.
- **moo-code (recorded, HOST-REQUESTS.md §(g)):** `registry:allocate` debits a tamper-proof
  per-subject tally wholly inside the owner frame (today: a caller-owned tally object a client
  can reset — quota enforced for cooperating clients only); `@qt` collapses from a five-write
  offer/consume handshake with a wizard-side replay cursor to a single verb naming the receiver
  directly.

## Alternatives considered

- **Immediate-caller semantics.** Lost per rule 1: records code authority instead of intent
  origin, and makes attribution refactoring-sensitive.
- **`none` outside switched frames** (the strictly-minimal reading of moo's ask). Lost: forces
  every consumer to branch on frame kind for a value that has an obvious total meaning, and
  "am I switched" stays derivable under the total semantics anyway.
- **An in-band trigger field in hook-style payloads, generalized.** Works for host-constructed
  hook payloads only; compose/HTTP inputs are caller-controlled — rejected by ADR-0044 itself,
  which is what makes this method the right vehicle.
- **Full originator principal (roles/claims included).** Lost per rule 4 — wider than any named
  consumer needs, and it re-imports the authority-leak questions ADR-0044's subject-only
  synthesis settled.
- **Deploy-time grant (`?invoker=1`) as the primary shape.** Not lost — offered: it is the named
  fallback above, and both consumers accept it. Ambient is proposed first on the argument given
  there; the grant variant trades a descriptor field and a who-may-flip-it policy question for
  caller-inspectable disclosure.

## Non-goals

No change to execute-policy evaluation, billing (ADR-0044 rule 4: cost never switches — the
denial-of-wallet analysis there is untouched), C2 function purity, or the `runs_as` mechanics
themselves. This is a read-only, host-asserted, subject-only accessor plus one discovery token.

## Consequences if accepted

- **The retroactive delta, plainly: every already-deployed `runs_as=owner` verb gains caller
  visibility the day this ships** (or, under the grant variant, the day its owner redeploys with
  `?invoker=1`). Callers relying on de-facto pseudonymity toward verb owners inside switched
  frames lose it; that reliance was never promised, but shipping this is the moment it is
  formally withdrawn, and release notes should say so.
- `wit/identity.wit` gains one method; discovery gains `identity-invoker`; the js-runner gains a
  binding (real wasm rebuild + downstream vendored resync); the frozen `world.wit` is untouched.
- Both moo workarounds become deletable (the offer/consume handshake and the cooperating-clients
  quota caveat); the driving consumer's approver record becomes host-asserted.
- Test surface, per the ADR-0044/0080 pattern: in-crate coverage for the unswitched-equals-
  subject case, the nested-switch non-re-anchor, the registrant-originator firing, anonymous →
  `none`, accessor dispatch, and both executor backends; a conformance check gated on
  `identity-invoker`; the discovery token in `spike-smoke.sh`.

## Consequences if declined

The recorded consumers keep their workarounds: moo's quota stays cooperating-clients-only and
`@qt` keeps its five-write handshake; tabularasa's approver record ships as a client-supplied
field explicitly labeled unverified, or adopts the offer/consume shape. ADR-0044's "excluded here
to keep the surface minimal" then deserves an amendment recording that the exclusion was
re-examined with three consumers on the table and reaffirmed — so the next consumer finds a
decision, not a deferral.

## References

- [ADR-0044](0044-runs-as-owner.md) — the setuid frame, the threat-model sentence naming this
  method, the billing asymmetry preserved here; [ADR-0008](0008-execution-identity-runs-as-caller.md)
  — the C1 default; [ADR-0027](0027-caller-identity-capability.md) — the `identity` interface and
  the `groups()` addendum this ask's additivity follows; [ADR-0039](0039-lifecycle-hooks-and-events.md)
  / [ADR-0045](0045-schedules-and-subscriptions.md) — registrant authority and the
  registration-time execute check rule 3 mirrors.
- `wit/identity.wit` (the interface extended), `host/src/wasm_exec.rs` (`invoke_core`, the
  principal-switch spine the value threads beside).
- Consumer records: moo-code `HOST-REQUESTS.md` §(g) and its DESIGN.md forgery analysis;
  tabularasa `docs/notes/upstream-ask-identity-invoker.md` (the approved ask this ADR files) and
  `docs/plans/next-phase-roadmap.md` (the M17 consumer milestone).
