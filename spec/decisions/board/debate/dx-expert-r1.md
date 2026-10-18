# Developer Experience Expert — debate round 1

Member slug `dx-expert`. Inputs: `charge.md`, ADR-0118 at this worktree, the six position papers,
memos A/B/C and `debate/contested-points.md`. I checked code facts in this worktree, in the
`sec/object-core` worktree (one precedent, cited as such) and in the stackumi checkout at
`/home/chris/code/stackumi`. Line numbers are from those trees today.

## Responses

### E1 and C1.1: does D1 survive stackumi's flows?

**Flow 1, born-with-agent.** This is what Bob, a stackumi user, would see under D1 as written:

1. **t = 0.** Bob creates a workspace in the browser. Step 6 of `createWorkspace` runs
   `ensureBuilderSetup` (`client/src/apps.ts:822-827`). It writes the planner's entries under
   `ws/<w>/agents/builder`, skips the anchor and returns `waiting` (`builderSetup.ts:411-423`).
   Every write returns 2xx.
2. **The rail.** It shows "The agent is joining this workspace.", and then the `joiningLate` copy:
   "The agent hasn't joined yet. It joins as soon as its service is running; you can keep working
   meanwhile." (`client/src/rail/railState.ts:365-369`).
3. **t ≤ 30 s.** The builder sidecar GETs the anchor and gets 404. It PUTs the anchor and gets
   `409 ancestor-claim`. It logs `workspaceWatch: anchor ensure for ws/<w>: PUT answered 409`
   (`agent/src/workspaceWatch.ts:180-183`). Only the status is logged; the Problem's
   `restact_code` and `detail` are thrown away.
4. **Every 30 s after that.** The same thing happens again.

Bob is told forever that the service is not running, which is false. The operator sees a bare
"409" in the agent log. No human ever reads restact's detail. This is the silent degradation my
lens exists to catch, and memo C's adjacent fact 2 found it too. The guard is working as designed:
the agent really is creating an object above the owner's objects.

*The case for D1 here.* The end state stackumi wants is an agent-owned anchor above owner-owned
ledger rows. D1 does not forbid that end state. It forbids reaching it child-first.
- Stackumi already implements and tests the parent-first order. The "anchor present (agent-owned,
  unmarked)" path writes the children under an existing anchor and then promotes it last
  (`builderSetup.ts:411-430`; `client/tests/builderSetup.test.ts:161`).
- The fix is a move, not a redesign: return `waiting` before writing the entries under an absent
  anchor. The "joining" state ("pattern, grant present, anchor absent",
  `born-with-agent-plan.md:396`) keeps its meaning; it just has no children yet.
- A planted child is already handled. `createGuarded` (`builderSetup.ts:262-267`) refuses with
  "appeared while setting up" if the agent pre-plants one, so the reorder fails closed.
- Parent-first is the order every true hierarchy in memo B requires (E3, B2/B3). It is also the
  order M12's deferred parent-authority rule will require. Stackumi changes once, toward where the
  standard is heading.

*The case against.* The two parties trust each other completely: the owner granted the agent
editor rights on purpose, and W10 says the agent creates its own anchor. D1 cannot tell that
consent from an attack. The refusal reaches no human. Stock stackumi has no operator (E2) and no
kill switch (D7), so a host bump would break enrollment for every new workspace until the client
ships. A blunt rule with no in-band recovery is a real DX cost.

*Can restact express that consent?*
- **Option (b), A-restact-expert-6, does not.** I confirm the facilitator's fact check: the
  nearest existing ancestor of the anchor is `ws/<w>`, which Bob owns, not the agent.
- **A variant that does would be unsafe.** "Admit X when every foreign descendant is owned by the
  owner of X's nearest existing ancestor" admits exactly flow 1. It is also #292 one level down:
  any principal that Bob's policy lets create a direct child could insert itself above Bob's
  objects and, under a coupled mode, bind verbs over them.
- **A real consent mechanism would be new.** Bob would have to name the agent as the owner of a
  create. That is designated-owner creation, which belongs to M12's follow-up (see Out-of-motion).

**Verdict on flow 1: option (a).** D1 stands. Restact's part is a refusal someone can read
(A-dx-expert-2, A-dx-expert-r1-1, A-dx-expert-r1-5), a concrete downstream checklist
(A-dx-expert-r1-4) and a pre-merge canary (A-dx-expert-r1-8). Stackumi pins restact by rev
(`stackumi/docs/host-changes.md`, the `rev-bump-restact` skill), so it adopts the guard on its own
schedule. The checklist must be in that skill's hands before bump 14.

**Flow 2, `threadPost`, is worse than memo C states.** Alice and Carol post the first messages into
a new thread at the same moment.
- Both message claims commit at once under `conditional` (`ws_threadPost.js:213-300`).
- Both root `setAtIf` calls then meet the other poster's message and are refused at the call.
- The JS runner passes the uncaught host code through (`examples/js-runner/src/lib.rs:576-583`).
  Today `restact_status` sends an unknown `ancestor-claim` to the default arm, so the caller gets a
  `422` (`host/src/http_util.rs:211`). Each poster's message is already stored.
- A retry claims a new message id, which commits, and is refused again.
- From then on, every post by anyone stores a message and then fails. Nobody but the operator can
  create the root.

That is a partial-success failure that grows with each retry. The fix is root-first: move the
create-if-absent `setAtIf` (`:288`, `:586`) above the claim loop. It accepts the empty-root case
that the comment at `:274-285` traded away, and an empty root is harmless. Restact owes two things
here: the 409 arm, and "not retryable" in the detail, so that a client stops retrying.

**Flow 3 (delete, then re-create)** is my Phase-1 F5. A-dx-expert-r1-9 records it, and A-architect-9
files the choice. My lean for that issue: a coupled DELETE that would leave a path impossible to
re-create is better refused up front than allowed silently. That is opinion, and the issue should
weigh it.

**Flows 4 and 5** are ordering rules for seeds and proposal templates. They go in the Downstream
section and the authoring docs (A-dx-expert-r1-4, A-dx-expert-r1-7).

**Flow 6 (a squatter denies a workspace name).** Under governed creation, `ws` is unmarked
(`seed-workspace.sh:58-77`). ADR-0085 branch 2 admits any creating write that carries a `$policy`
(`0085:40-55`), so a stranger can plant `ws/<name>/x`. Under D1 the victim's `createWorkspace`
gets a 409. Without D1 the stranger's object would sit silently inside the victim's workspace. A
visible denial is the better failure, and ADR-0118's own Consequences already say so for #631.
Stackumi still has to render it as "name not available" (A-dx-expert-r1-4).

**A concession.** My Phase-1 paper said legitimate flows are mostly unaffected. E1 shows that was
wrong: one shipped feature, and one concurrent path, break outright. ADR-0118's Consequences line
"Stackumi already pre-creates its roots" (`0118:363`) is wrong for the same reason, and
A-dx-expert-r1-4 replaces it.

### E2 and M5/D7: no operator, no kill switch

*For a kill switch.* With inheritance on, `implicit` binding does not turn the guard off (D2). On
stock stackumi (E2) the only escape from a broken flow is to roll back the image.

*Against a kill switch.*
- A switch would reopen #292 with one line, and it would turn the REQUIRED token into a lie or
  make it flap.
- Stackumi adopts by a reviewed rev bump, not by surprise. The canary (A-dx-expert-r1-8) and the
  checklist (A-dx-expert-r1-4) do the job a switch would do, before deploy instead of after.

*Verdict:* hold D7. The exemption state must still be visible at boot, so that E2's situation is
announced rather than discovered (A-dx-expert-r1-2). I reject a shipped warn-only mode for the same
reasons as a switch. The Engineer's log-only prototype (A-engineer-14, step 0) is a measurement
tool, never a mode.

### C1.2: the invariant's wording

Both proposals are readable. A-restact-expert-5's first clause ("no object is ever created above an
existing object owned by another principal, except through an operator act") is the best one-line
summary for docs and copy. Its second clause, "the chain of ancestors above an object is fixed at
its birth", is false: D1 lets P create above P's own objects, and A-restact-expert-6 would add more
exceptions. A reader who believes it will predict the host wrongly. A-architect-1 is accurate as
written. Vote: A-architect-1 for the ADR's invariant, with A-restact-expert-5's first clause reused
as the plain-language summary.

### C1.3 and C7.1: A-security-expert-1 (anchored definitions)

I support it on DX grounds, independently of the security case. Today an orphaned definition is a
zombie that its own owner cannot manage:
- Under a coupled mode, `DELETE :verb/code` is a verb mutation (`management.rs:1264`) and goes
  through the binding gate.
- If the anchor is absent under `strict`, the owner's DELETE gets a 409 whose copy talks about
  deploying (`management.rs:385-386`).
- If someone else re-created the anchor, the owner gets a 403 (`:376`).

A cascade gives one rule a developer can predict: an object owns what is bound to it. Part (a) is a
draft change for Chris. My conditions are that the refusal copy covers definitions
(A-dx-expert-r1-1) and that the docs state the wider cascade next to the coupled-DELETE text
(A-dx-expert-r1-9).

Security's fallback, a dispatch-time anchoring check, is worse DX. A verb would stop resolving
because of an ownership change elsewhere, and a 404 would give no hint why. That is a second reason
I now condition M7 on A-security-expert-1.

### C1.4 and C1.5

A-architect-2 (the definition is `was_created`) and A-engineer-3 (pass an explicit `creates` flag)
fit together: the ADR states the definition, and the code passes it explicitly. On day thirty it
matters that an update to an existing ownerless object is never refused: an operator who turned
auth on later must still be able to edit old objects. I weigh C1.5's mechanism lightly. With #276
reserving `anonymous`, the two forms behave the same for callers.

### C2.3: auto-create

This is a DX finding, not only a race. Under `auto-create`, a management write on a verb whose
object is absent gets `409 object-binding`, "deploy the verb via POST /v1/modules to create it"
(`management.rs:1301-1320`). So a verb registered after a refused materialization cannot even be
deleted by the person who deployed it, and redeploying meets the same refusal. A-architect-10 and
A-engineer-8's rollback are needed. I add that condition to M2.

### C3: the probe (E4, E8)

**C3.1.** I concede to the Engineer and the Architect. The Engineer measured the fail-open on
`postgres:16`. E4 shows that only `~>=~`/`~<~` keep the index under sqlx's generic plans. So
A-engineer-1 is first; escaped `LIKE` is correct but becomes a sequential scan after five
executions. A-security-expert-2 and A-restact-expert-4 both allow `~>=~`/`~<~`, so the board can
converge on them. A collation bug costs more than a missed claim: on an ICU database a wrong
predicate can also produce spurious 409s, which no user could explain.

**C3.2.** A fail-closed cap K (A-security-expert-3(c)) has P, re-creating P's own deleted
collection root above 10k of P's own rows, refused with a detail that names only a bound. On stock
stackumi nobody can create it for them (E2).
- Nothing foreign was found, so the refusal cannot honestly reuse the `ancestor-claim` copy.
- E4/A4 also show that the split predicate is no free fix: the planner picked a sequential scan on
  default settings.

I support A-engineer-9 (count the rows visited, bench, no cap in phase 1). If the board adopts a
cap anyway, A-dx-expert-r1-6 sets its terms. I weigh E8's timing channel lightly; that is the
Security Expert's call.

### C4: the refusal

**C4.1. A precedent now exists in this repo.** The `sec/object-core` fix for restact#327 refuses a
connector birth on a buffered bound `set` "HERE, at the call, AFTER the authorization gates (no
existence oracle for the prefix), so the guest sees `connector-birth-ungoverned` instead of losing
the write silently; the commit-time recheck is the race backstop" (`sec/object-core` 3ead121,
`host/src/wasm_exec.rs:1719-1725`). A-dx-expert-1, A-engineer-6 and A-restact-expert-3 ask for the
same shape. I support both of the details where they differ: A-engineer-6's tested `warning:` line
for the race-only commit discard (operators need it), and A-restact-expert-3's draft sentence
(implementers need it).

**C4.2. One text.** A-dx-expert-r1-1 merges my A-dx-expert-3 with A-ai-expert-4: it names X, says
"not retryable", gives two next steps, and never names a descendant or an owner. The descendant and
owner go to the operator log (A-security-expert-4), in the format of A-dx-expert-r1-5. The split is
deliberate: the caller learns what to do, and the operator learns why.

**C4.3 and E7: keep 409.**
- 409 groups the refusal with restact's other state conflicts (`object-binding`, `conflict`,
  `property-final`; `http_util.rs` 409 arm), which client code already handles together.
- 403 would claim that the caller lacks authority over X, which is false. A-security-expert-4's
  placement means the caller already passed every authorization check.
- 400/422 lands in restact's `invalid-input` fallback (`http_util.rs:211`), which tells the caller
  their input is malformed. That is worse than today's accident.
- Google's FAILED_PRECONDITION→400 mapping is coherent inside Google's taxonomy. Restact's taxonomy
  already puts this class at 409.
- RFC 9110's "resolve and resubmit" fits: the resolution is a different path, or an operator act.

The retry risk is real. Flow 1's agent is a code loop, not an LLM, so the fix is in the detail text
for agents and in the downstream checklist for code clients.

### C5: the token

**C5.1.** We agree. A-dx-expert-r1-2 keeps the trigger as A-architect-5 and A-engineer-4 word it,
and adds the boot posture line, which now includes the exemption state.

**C5.2.** I am indifferent between A-engineer-11 and A-restact-expert-2. What I need is that the
check cannot skip silently in our CI. Both satisfy that.

**C5.3.** I approve A-ai-expert-9: a bridge warning when the token is absent is the client-side twin
of the boot line.

### C6: the operator exemption

**C6.1. I concede.** The matcher is `RESTACT_ADMIN_REOWN`'s `sub:`-only set (A-architect-6,
A-restact-expert-1, A-security-expert-5(b)). Its parser already refuses `public`, `role:`,
`group:`, `scope:`, `claim:`, `owner`, `prop:` and `sub:anonymous`, refuses an open host, and
prints a boot `warning:` (`docs/configuration.md:419`; `lib.rs:1394-1400`). So it subsumes my
A-dx-expert-5 with no new rule, and the exemption has one variable with one meaning. A-engineer-7(a)'s
RESET variant would need the boot warning that REOWN already has. Withdrawn below.

**C6.2.** I approve the edge-computed flag (A-security-expert-5(a), A-engineer-7(b)) as the
mechanism and A-architect-6 as its definition; they are compatible. I also now support
A-ai-expert-3, the explicit request signal.
- Memo C's adjacent fact 6 shows the trap. If REOWN names an everyday account (Skylab's steward is
  chris's), that account's ordinary client and agent sessions are exempt on direct requests.
- The guard then refuses Alice and admits Chris on the same flow. That is a "works for the
  operator" bug that nobody can reproduce from a test account.
- A signal makes the behaviour the same for every account and makes the exempt act deliberate,
  which matches E10's S3/GCS precedent.

The surface is one header, which the bridge's closed header set never forwards. I leave it as a
recommendation, not a condition, because the docs already tell operators to name a dedicated
subject (`configuration.md:417,419`).

**C6.3.** A-dx-expert-6 stands, and A-engineer-7(d) is the same accessor sentence; merge them. Memo
C's adjacent fact 1 notes that accessor dispatch is off on stackumi, so the caveat matters for other
hosts. Bootstrap's `ensure_backing_object` still throws its result away (`host/src/bootstrap.rs:34-49`),
and ADR-0085 D3's degrade-path precedent says to name the outcome.

**C6.4 and E11.** #285 is fixed on `sec/principal`. A-security-expert-5(c) is satisfied once batch 1
merges.

### C8: precedence (E5, E6)

**C8.1.** D8's single sentence is the easiest rule to teach: at the first segment where two patterns
differ, a literal beats `{id}`. It is also how axum, restact's own router, behaves (E6). E5 makes
#370 a correctness bug today, because the parent and its worker can disagree. A-engineer-12's 4a
fixes that now without a spec change, so I approve it. The day-thirty cost is two flips, one at 4a
and one at 4b, and therefore two audits. I prefer that 4a and 4b ship in one release if Chris
approves the draft text in time. The docs should describe only the rule in force at each step.

**C8.2.** I reject Go-style refusal of overlaps at deploy for a multi-tenant host. The conflicting
pattern may belong to another principal. Naming it is an oracle, and a first deployer could block
later ones (a second H3). Existing overlaps would also need a migration. Go's precedent assumes one
author per program.

**C8.4.** I approve A-architect-11 and A-restact-expert-7. Correcting `concepts.md` and ADR-0029 is
documentation reach.

### C9: shadowing

I change my M9 vote to conditional. The ADR's mitigation advises visitors to use a path-scoped
sub-token, which cannot invoke verbs at all (A-security-expert-8, A-ai-expert-6). A developer who
follows the ADR's advice would hit a wall. The text must name the read-only delegated grant, or say
honestly that there is none.

### C10: sealing

I withdraw A-dx-expert-10 in favour of A-restact-expert-10's form (a separate proposed ADR, or "not
accepted by this ADR"; no draft text in phase 1), together with A-engineer-15. My one question
carries over to that ADR: does `RESTACT_VERB_SEALING=off` earn its place, given that it silently
stops enforcing seals that class owners believe hold? I abstain on the C10.2 design constraints
(A-architect-12, A-security-expert-9, A-ai-expert-10). They are inputs to that ADR, not decisions
for this one.

### C11: the audit (E9)

`restactd` has no argv parsing at all. `main.rs` only calls `run_default()`, and the worker mode is
selected by env (`RESTACT_WORKER`). A CLI subcommand, the E9 norm, would add a whole new interface
for one report.
- The closest fit for operators is an env-selected one-shot that runs before bind and exits
  (A-security-expert-7, A-architect-13). Operators can run it as a Helm-hook Job or a
  `docker run --rm` against the data volume, which matches E9's "run once from one place".
- A-engineer-13's background run is acceptable as a second value of the same variable. The one-shot
  should be the documented upgrade step.

A-dx-expert-r1-3 settles the name, the values, the exit codes and the line prefix, and folds in
A-security-expert-10's item 3 and A-engineer-13's `done` line.

### C12: parent authority

I now condition M12 on A-ai-expert-11 (file the issue before acceptance, plus the interim
guidance). E1 and E3 together show that parent-first is where this protocol ends up. Filing the
issue now tells downstream authors which order to converge on, and flow 1's reorder is that order.

### Cross-cutting

- **X1.** I approve A-engineer-14, and A-dx-expert-r1-8 adds stackumi's legs to its step 0. I also
  approve A-restact-expert-8(b): the specs merge with or after the host change.
- **X2.** I approve the record-only residuals (A-engineer-10's H7, A-security-expert-3(d),
  A-security-expert-11).
- **X3.** A-dx-expert-r1-4 gives A-restact-expert-9's Downstream section its content.
- **X4.** File it, as three of us said.

## Stance changes

1. **"Legitimate flows are mostly unaffected" (Phase 1): withdrawn.** E1 (memo C, C1(c)) shows
   that flow 1 breaks on every new workspace and that flow 2 fails in a way that grows with each
   retry. My M1 vote stays conditional. Its conditions now include the Downstream content
   (A-dx-expert-r1-4), and M-final adds the canary (A-dx-expert-r1-8).
2. **The exemption matcher moves to REOWN `sub:`-only**, from "RESET, but never `public`". The
   Architect's, REST:ACT Expert's and Security Expert's argument is better: REOWN's parser already
   enforces what I asked for (`configuration.md:419`). A-dx-expert-5 is withdrawn.
3. **M3: from "approve, weighed lightly" to conditional on A-engineer-1.** The Engineer's measured
   fail-open on `postgres:16` and E4's generic-plan result changed this. A wrong predicate is a
   correctness bug that users meet as unexplained 409s or as missed claims.
4. **M2, M7, M8, M9 and M12 gain conditions.** M2: ghost auto-create verbs cannot be managed
   (`management.rs:1301-1320`). M7: zombie definitions cannot be managed (`:376`, `:385`, `:1264`),
   and Security's fallback is worse DX. M8: documentation reach. M9: the ADR advises a mitigation
   that cannot invoke. M12: E1 and E3.
5. **A-ai-expert-3: from unweighed to support** (as a recommendation), because of memo C's adjacent
   fact 6 and the "works for the operator" trap.
6. **The refusal copy now says "not retryable"**, from E7 and flow 2's retry growth. A-dx-expert-3 is
   revised as A-dx-expert-r1-1.

## Amendment revisions

**Withdrawn**
- **A-dx-expert-5** is subsumed by the REOWN `sub:`-only matcher. Its boot-line and docs asks move
  into A-dx-expert-r1-2.
- **A-dx-expert-10** is withdrawn in favour of A-restact-expert-10. The `RESTACT_VERB_SEALING=off`
  question carries over into the phase-2 ADR.
- **A-dx-expert-11** (rename to `-gate`) is withdrawn. It had no support, a late rename costs churn,
  and "guard" is the ADR's own word.

**Unchanged.** A-dx-expert-1 (merged with A-engineer-6 and A-restact-expert-3), A-dx-expert-2 and
A-dx-expert-6 (merged with A-engineer-7(d)).

**A-dx-expert-r1-1 (D4; revises A-dx-expert-3; merges A-ai-expert-4).** The refusal detail is one
text, the same for every caller and every site. X is escaped per ADR-0100 ruling 9:

> cannot create 'X': objects owned by another principal already exist below it, and an object may
> not be created above another principal's objects. This is not retryable. Create the object at a
> different path, or ask the host operator to create 'X'.

- If A-security-expert-1(b) passes, "objects owned by another principal already exist below it"
  becomes "objects or verb definitions owned by another principal already exist at or below it".
- If A-restact-expert-6 passes, the last sentence becomes "…or ask the owner of the enclosing object
  or the host operator to create 'X'."
- The detail never names a descendant or an owner.
- The bridge renders it as A-ai-expert-4 specifies.
- The strict `object-binding` detail (`management.rs:385`) adds that creating the object may itself
  be refused with `ancestor-claim`.

**A-dx-expert-r1-2 (D5, D7, draft text, registry row; revises A-dx-expert-4).**
- **Trigger.** The token is advertised from A-architect-4's single `AppState` field: resolved mode
  coupled, or inheritance on. It is never keyed on the `object-binding` token.
- **Posture line.** The boot prints one line, beside `object binding:` (`lib.rs:1339`):
  - `ancestor-creation guard: on (strict binding, policy inheritance on); operator exemption: [sub:ops-1] (RESTACT_ADMIN_REOWN)`
  - `…; operator exemption: none (RESTACT_ADMIN_REOWN unset)`
  - `ancestor-creation guard: off (no authentication configured)` (A-engineer-5's wording)
  - `ancestor-creation guard: off (implicit binding, policy inheritance off)`
- **REOWN's surfaces.** The REOWN boot line (`lib.rs:1394`) and its `docs/configuration.md` row say
  it also carries ADR-0118's direct-create exemption.
- **ADR-0113.** Its `implicit` warning adds that the guard is off.

**A-dx-expert-r1-3 (D11; revises A-dx-expert-8; reconciles A-security-expert-7, A-architect-13 and
A-engineer-13).**
- **Name.** `RESTACT_ANCESTRY_AUDIT`, which matches the `RESTACT_<subject>_<aspect>` pattern
  (`RESTACT_POLICY_INHERITANCE`, `RESTACT_ADMIN_REOWN`).
- **`=only`.** The documented upgrade step: run before the listener binds, print, and exit. Exit
  `0` means no findings, `3` means findings, and `1` means the audit could not complete. A pipeline
  can then tell "review these" from "broken".
- **`=on` (optional).** A-engineer-13's single background run after bind.
- **Lines.** Every line carries the prefix `ancestry-audit:`. A finding names the ancestor, its
  owner, its class (`after`/`before`/`unknown`), the descendant count, the number of other owners,
  what it hosts, and the remediation call. Remediation includes A-security-expert-10's
  `subtree: true`. The run ends with
  `ancestry-audit: done (<claims> claimed ancestors, <pairs> precedence changes, <orphans> orphan definitions)`.
- **Without the variable.** A single boot line appears only when N > 0, built from the registry with
  no store scan: `N same-level pattern pairs resolve differently since ADR-0118; set RESTACT_ANCESTRY_AUDIT=only to list them`.
- **PostgreSQL.** Run it from one node or one Job.
- **Runbook.** `docs/configuration.md` gains "Recovering from `ancestor-claim`". It covers:
  - reading the operator log line (A-dx-expert-r1-5);
  - the three remedies: a different path; the descendants' owners delete first; or the operator
    creates X directly and then reowns X (not subtree) to the intended owner;
  - reown with `subtree: true` for orphan definitions;
  - re-creating a deleted root (F5);
  - that REOWN is the only exemption source.

**A-dx-expert-r1-4 (new; fills A-restact-expert-9's "Downstream" section; replaces `0118:363`).**
Delete "Stackumi already pre-creates its roots." The Downstream section lists E1's flows, each with
its change, as the stackumi entry for the `rev-bump-restact` checklist:
1. **Born-with-agent.**
   - Write nothing under an absent anchor: return `waiting` before those entries
     (`builderSetup.ts:411-423`), and flip `builderSetup.test.ts:151-159`.
   - One-time cleanup at upgrade: for a workspace stuck in "joining", the owner deletes the children
     it created under the absent anchor, then re-runs.
   - `ensureAnchor` logs `restact_code` and `detail`, and treats `ancestor-claim` as terminal. The
     rail then shows "couldn't finish joining: <detail>" (`railState.ts:370-373`), not
     `joiningLate`.
2. **`threadPost`.** Create the root (create-if-absent) before the message claim (`:288`, `:586`).
3. **Object delete.** The objects screen (`objectsScreen.ts:546`) warns before deleting an object
   that has other principals' descendants: its path cannot be re-created while they exist.
4. **Seeds.** Seeds run before users exist (`deploy.md:251-266`). A seed refused with
   `ancestor-claim` stops and says to use the operator credential.
5. **Proposals.** Proposal templates create containers before children, and the `ws_applyProposal`
   post-CAS window documents `ancestor-claim`.
6. **Workspace names.** `createWorkspace` renders `409 ancestor-claim` on `ws/<name>` as "this name
   is not available".

For independent implementations, the section keeps A-restact-expert-9's ordered-probe requirement.

**A-dx-expert-r1-5 (new; extends A-security-expert-4).** The operator-log line for each refusal goes
on one stable target with the prefix `ancestor-claim:`. Every field is escaped per ADR-0100
ruling 9. For example:
`ancestor-claim: refused create of 'ws/1/agents/b' by agent:1:b at <site>: first foreign object 'ws/1/agents/b/counters' owned by user:alice`.
The kind is `object` or `definition`. An exempted create logs
`ancestor-claim: exempt create of 'X' by sub:ops-1` (A-ai-expert-2). A test pins both lines.

**A-dx-expert-r1-6 (new; D3; applies to A-security-expert-3(c)).** No fail-closed walk cap in
phase 1; adopt A-engineer-9's measurement first. If the board adopts a cap anyway:
- The refusal does not reuse the `ancestor-claim` detail, because nothing foreign was found.
- It says the server reached its check limit below 'X' and to ask the host operator.
- The operator log names K and the prefix.
- K is a documented constant, not a new env var, until a measurement shows operators need to tune
  it.

**A-dx-expert-r1-7 (Channel reach; revises A-dx-expert-9; merges A-ai-expert-5 and the A-ai-expert-11
guidance).**
- **The 409 row.** Keep A-dx-expert-9's list, and split the 409 row by `restact_code` as
  A-ai-expert-5 does.
- **The authoring rule.** Add one sentence to `docs/authoring-verbs.md`, the builder
  `app-architecture.md` and `seeding-playbook.md`, and the client `restact-data-plane` skill: "When
  more than one principal will write inside a subtree, create the container object first, as the
  principal who should own it. The host refuses a container created after another principal's
  children (409 `ancestor-claim`), and only the operator can override that."

**A-dx-expert-r1-8 (new; Implementation plan; extends A-engineer-14 step 0).** Step 0's log-only
prototype also runs:
- stackumi's `e2e-m21-agent` leg (`client/e2e/m21-born-with-agent.spec.ts`), the only test that
  drives flow 1 in the browser's order;
- `scripts/smoke-m15-agents.sh`.

Each would-refuse line it logs is recorded in the Downstream section (A-dx-expert-r1-4) before the
guard merges. The guard does not wait on stackumi, but the bump-14 checklist does.

**A-dx-expert-r1-9 (Consequences, Residual risk, docs; revises A-dx-expert-7).**
- **F5.** Keep the record that deleting an ancestor above other principals' objects cannot be undone
  without the operator. Put it next to the coupled-DELETE text in `docs/configuration.md` and the
  client `objects.md`.
- **The cascade.** If A-security-expert-1(a) passes, the same paragraph says that a coupled DELETE
  also removes every verb bound under the object's patterns, and that the deployer must redeploy
  them after re-creating the object.

## Out-of-motion proposals

- **Designated-owner creation, for the M12 issue.** Flow 1 is consented: the owner planned for the
  agent to own the anchor. A future `create` action could let the owner of X's parent create X
  with a named, consenting principal as `$owner`. That keeps owner-first setup flows possible
  without D1's hole. It belongs in the parent-authority follow-up (A-ai-expert-11), not here.
- **No shipped warn-only mode.** If anyone proposes one in round 2, I will object. It is D7's kill
  switch in disguise, and it makes `ancestor-creation-guard` advertise a refusal the host does not
  make.

## Final votes

**Motions**
- M1: approve-with-conditions: A-architect-1, A-architect-2 or A-engineer-3, A-dx-expert-r1-4,
  A-dx-expert-r1-9
- M2: approve-with-conditions: A-architect-4, A-architect-10 or A-engineer-8
- M3: approve-with-conditions: A-engineer-1, A-dx-expert-r1-6 (weighed lightly beyond these;
  performance is the Engineer's lens)
- M4: approve-with-conditions: A-dx-expert-1, A-dx-expert-2, A-dx-expert-r1-1, A-security-expert-4,
  A-dx-expert-r1-5
- M5: approve-with-conditions: A-dx-expert-r1-2, A-engineer-11 or A-restact-expert-2
- M6: approve-with-conditions: A-security-expert-5, A-dx-expert-6, A-ai-expert-2
- M7: approve-with-conditions: A-security-expert-1
- M8: approve-with-conditions: A-restact-expert-7, A-architect-11
- M9: approve-with-conditions: A-security-expert-8 or A-ai-expert-6
- M10: approve-with-conditions: A-restact-expert-10
- M11: approve-with-conditions: A-dx-expert-r1-3, A-security-expert-10
- M12: approve-with-conditions: A-ai-expert-11
- M-final: approve-with-conditions: the conditions above, plus A-dx-expert-r1-7 and
  A-dx-expert-r1-8

**My amendments**
- A-dx-expert-1: approve
- A-dx-expert-2: approve
- A-dx-expert-6: approve
- A-dx-expert-r1-1: approve
- A-dx-expert-r1-2: approve
- A-dx-expert-r1-3: approve
- A-dx-expert-r1-4: approve
- A-dx-expert-r1-5: approve
- A-dx-expert-r1-6: approve
- A-dx-expert-r1-7: approve
- A-dx-expert-r1-8: approve
- A-dx-expert-r1-9: approve

**Architect**
- A-architect-1: approve
- A-architect-2: approve
- A-architect-3: approve
- A-architect-4: approve
- A-architect-5: approve
- A-architect-6: approve
- A-architect-7: approve (E4 resolves it to `~>=~`/`~<~`)
- A-architect-8: approve
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve
- A-architect-12: abstain
- A-architect-13: approve
- A-architect-14: approve

**Engineer**
- A-engineer-1: approve
- A-engineer-2: approve
- A-engineer-3: approve
- A-engineer-4: approve
- A-engineer-5: approve
- A-engineer-6: approve
- A-engineer-7: approve ((a) with REOWN)
- A-engineer-8: approve
- A-engineer-9: approve
- A-engineer-10: approve
- A-engineer-11: approve
- A-engineer-12: approve
- A-engineer-13: approve-with-conditions: A-dx-expert-r1-3
- A-engineer-14: approve-with-conditions: A-dx-expert-r1-8
- A-engineer-15: approve

**AI Expert**
- A-ai-expert-1: approve
- A-ai-expert-2: approve
- A-ai-expert-3: approve (as a recommendation)
- A-ai-expert-4: approve (text as merged in A-dx-expert-r1-1)
- A-ai-expert-5: approve
- A-ai-expert-6: approve
- A-ai-expert-7: approve
- A-ai-expert-8: approve
- A-ai-expert-9: approve
- A-ai-expert-10: abstain
- A-ai-expert-11: approve

**REST:ACT Expert**
- A-restact-expert-1: approve
- A-restact-expert-2: approve
- A-restact-expert-3: approve
- A-restact-expert-4: approve (E4 resolves it to `~>=~`/`~<~`)
- A-restact-expert-5: object: its second clause ("the chain of ancestors above an object is fixed
  at its birth") is false under D1, which admits P above P's own objects, so a reader would predict
  the host wrongly; adopt A-architect-1, with this amendment's first clause as the plain-language
  summary
- A-restact-expert-6: approve (DX lens only. It helps collaborative intermediates and flows 2, 3
  and 5 in part, but not flow 1. I weigh its safety lightly and defer to the Security Expert's
  verification)
- A-restact-expert-7: approve
- A-restact-expert-8: approve
- A-restact-expert-9: approve
- A-restact-expert-10: approve
- A-restact-expert-11: approve
- A-restact-expert-12: approve

**Security Expert**
- A-security-expert-1: approve-with-conditions: A-dx-expert-r1-1, A-dx-expert-r1-9
- A-security-expert-2: approve (E4 resolves it to `~>=~`/`~<~`)
- A-security-expert-3: approve-with-conditions: A-dx-expert-r1-6 (parts (a), (b) and (d) as
  written)
- A-security-expert-4: approve
- A-security-expert-5: approve
- A-security-expert-6: approve
- A-security-expert-7: approve-with-conditions: A-dx-expert-r1-3
- A-security-expert-8: approve
- A-security-expert-9: abstain
- A-security-expert-10: approve
- A-security-expert-11: approve
