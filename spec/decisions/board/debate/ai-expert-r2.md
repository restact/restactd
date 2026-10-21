# AI Expert — debate round 2

Member: `ai-expert`. Read: `r1-tally.md`, `round2-ballot.md`, `fact-check-r1.md` (taken as
settled), `downstream-merged.md`, and the cited lines of the Security, Engineer, REST:ACT, DX and
Architect round-1 papers. Citations follow the tally (`security-r1:N` is
`debate/security-expert-r1.md` line N). The party map is right. I am a party to B3(b), B5, B9(a)
and B9(b), and on record for B1, B3(a), B4 and B28.

## Contested items

### B3(b): what the caller sees at the bound

**The opposing party's strongest point.** Security says that any refusal at the bound that reads
differently from a claim is an exact position oracle (security-r1:174-227, :481-498).
- I checked it against the walk the Engineer measured. That walk numbers the first K rows under
  `X/` in path order, all owners included, and reports exhaustion only when none of them is foreign
  (engineer-r1:44-47).
- So "bound" against "claim" answers one question: does the first foreign path sort after the
  creator's K-th own row? A creator who plants K−1 low-sorting rows and one movable boundary row
  can bisect a path it cannot read.
- My variant kept the code and status and changed only the first sentence (ai-r1:418-420). A
  different sentence is still a difference the attacker can read, so my variant is the oracle too.

**I concede B3b-3, my own variant included.**

**Form 1 or Form 2.** Both close the oracle. Within my lens:
- **For Form 2.** The claim keeps its direct sentence ("objects owned by another principal
  already exist below it"), which is the clearest text for a model. The bound can then get its own
  true detail.
- **Against Form 2 as balloted**, which carries ra-r1-6(i)'s "MUST NOT use `ancestor-claim`":
  - **A second code with the same next step.** Both refusals send the caller to a different path
    or to the operator. The Architect's Consequences sentence says the same for the bound
    (architect-r1:379-380).
  - **Clients keyed on the code fork.** A client keyed on `ancestor-claim` falls into its default
    branch on the other code. stackumi's `ensureAnchor` is the live case. The Downstream text makes
    `409 ancestor-claim` terminal there (downstream-merged:64-66), but its default today is a retry
    every 30 s (ai-r1:19-21). That is flow 1's failure again, reached through the bound.
  - **A bound-specific detail invites a bad fix.** A detail such as "you own too many objects
    below X" invites the one remedy we least want an agent to try: deleting its own objects to get
    under the limit. This is opinion and untested.
  - **A new index for a rare case.** Form 2 needs an
    `((attrs->>'$owner'), object_path text_pattern_ops)` index, maintained on every object write
    (security-r1:492-495). Honest callers reach the bound only with 10,000 own descendants under an
    absent X. I weigh this lightly; it is the Engineer's lens.
- **For Form 1.**
  - One code, one text and one branch in every client and cheat-sheet.
  - No new index.
  - The operator log still records which cause it was (security-r1:210; dx-r1-5).
  - The bounded K-walk is index-served in every plan mode and visits at most K rows (fact-check
    flag 1, form (d)). So the refusal at the bound has a fixed cost per attempt.
- **Against Form 1.** The common case loses its direct sentence. A hedged sentence ("could not
  confirm") may read to a model as a transient failure. The sentence after it, "This is not
  retryable", is the counter. Whether either wording changes what models do is unmeasured
  (ai-r1:527-531).

**Answers to the other B3b-3 parties, since I now vote against their variants.**
- **REST:ACT** (restact-r1:128-131): two servers must not refuse differently with no way to tell
  why. Under Form 1, Security's draft sentence makes the bounded refusal normative and the same on
  every server (security-r1:489-491). Clients handle one code everywhere.
- **DX** (dx-r1:177): nothing foreign was found, so the claim copy would lie. That is true of all
  three B5 texts as written. A-ai-expert-r2-1 (under B5) is true in both cases.
- **Engineer** (engineer-r1:539-540): "too many objects exist below it to verify" is honest, but
  over his mixed walk it is the oracle.

**Vote: B3b-1 (Form 1).** B3b-2 is my second choice, and under it I would not object to M3.

### B5: the refusal detail text

**The opposing parties' strongest points.**
- **The Engineer (B5-A): fewer clauses, so fewer claims that can be false.** That lands on my
  B5-B twice:
  - "no principal may create an object above another principal's objects" is false for the
    operator, whom D1 exempts;
  - "the same request is refused until those objects are removed" asserts existence, so it fails
    Form 1. It is also false at the bound, and it points an agent at a removal it cannot perform.
- **The DX Expert (B5-C): DX owns the copy** (restact-r1:159; security-r1:301). B5-C keeps the
  rule clause I argued for, in a form that is true of the operator ("an object may not be
  created…").

**I concede to B5-C.** My reason for the removal clause was E2: the next step must exist with no
operator. "Create the object at a different path" already gives one in all three texts.
- I keep the rule clause over B5-A. A stated rule lets a model generalize to the next path it
  tries. That is opinion.
- The rest of ai-r1-2 is untouched by B5 and stands:
  - one text at every site and for every caller;
  - X only, never a descendant or an owner;
  - the same text as the verb-tier `invocation-error` message.

**If B3b-1 passes, B5-C's first clause cannot stand**, because it asserts that foreign objects
exist (ballot B5 note). So that Form 1 has a compliant text on the record, I refine my own
amendment to B5-C's wording with only that clause changed. sec-r1-1(b)'s definitions wording is
already folded in (dx-r1:360-361). X is escaped per ADR-0100 ruling 9.

**A-ai-expert-r2-1** (refines A-ai-expert-r1-2's text; applies only under B3b-1; the DX Expert
owns the final copy):

> cannot create 'X': an object may not be created above another principal's objects or verb
> definitions, and the server could not confirm that everything at or below 'X' belongs to the
> creator. This is not retryable. Create the object at a different path, or ask the host operator
> to create 'X'.

- It is true in both causes, and it asserts no foreign object.
- It carries B16's substance: resubmitting unchanged fails.
- If B4-A passes, keep this last sentence, not dx-r1-1's "ask the owner of the enclosing object".
  Under B23 the admission applies only in some cases, so that advice would sometimes be false.

**Vote: B5-C, or A-ai-expert-r2-1 if B3b-1 passes.**

### B9(a): flow 6

**The opposing party's strongest point** (REST:ACT, restact-r1:38-42, :348). Flow 6 is denial by
planting.
- ADR-0118 names that H3, not H2 (`0118:395-397`).
- H3's three listed mitigations are unpredictable ids, the operator exemption and operator
  clean-up. None of them exists on stock stackumi: the names are human-chosen and public, and no
  operator is configured (E2). So "unmitigated" is accurate.
- My Variant B's "Record it under H2" files it in the wrong residual. **I concede both points.**

**What I hold.** "No new capability" is settled (fact-check flag 3). The same principal can
already take `ws/<name>` outright. Two further points:
- **D1 also removes something.** Today a victim's later create succeeds over a plant, and the plant
  ends up inside her workspace (fact-check flag 3, "Planting below a missing name"). D1 turns that
  silent plant into a visible refusal (engineer-r1:139-142).
- **"Until M12 lands" overstates.** The same Downstream entry lists remedies stackumi can ship
  sooner: governing `ws`, or server-unique ids.

**A-ai-expert-r2-2** (refines A-ai-expert-r1-1's flow-6 row; replaces both variant bullets of
`downstream-merged.md` flow 6; the other flow-6 bullets stay):

> - This is H3, denial by planting, on public, predictable names. It adds no capability: the same
>   principal can already take `ws/<name>` outright under H2 (governed creation is on,
>   `compose.yaml:60`, and `data.rs:2444-2453` admits a self-anchoring create). It is a second,
>   less visible route to the same denial: a client that probes only `ws/<name>` sees nothing
>   (security-r1:80). D1 also removes the silent plant inside a future workspace that today's host
>   admits. On stock stackumi none of H3's mitigations applies (the names are human-chosen, and no
>   operator is configured), so both routes stay unmitigated until one of the remedies below ships
>   or M12 lands.

It keeps every word of Variant A's claim and adds the settled fact.

**Vote: A-ai-expert-r2-2.** If only the variants as written may be chosen: Variant B, with "under
H2" read as "under H3".

### B9(b): the reorder's squat window

**The opposing party's strongest point** (restact-r1:26-31). The current order looks deliberate:
the owner claims the ledger slots first so that the agent cannot. Once the anchor exists first, the
agent, holding editor rights, could create its own `${anchor}/counters` ahead of the owner.

**Answer.** The protection REST:ACT infers from the order is already a check, and a tested one
(fact-check flag 4):
- `requireOwned` refuses a foreign sub-anchor for 7 of the 8 names (`builderSetup.ts:343-346`,
  applied at `:353-361`).
- `builderSetup.test.ts:484-493` pins exactly REST:ACT's case: "a sub-anchor (counters) the agent
  created is refused even when the state is absent".
- `checkLedgerChildren` (`:438-465`) refuses a foreign budget-ledger child, and runs again before
  promotion (`:426-427`).

**What I concede.** Variant B as written understates the gaps. "Except `wakes-dropped`" leaves out
two of the three that the fact-check found, though all three predate the reorder.

**A-ai-expert-r2-3** (refines A-ai-expert-r1-1's `requireOwned` bullet, the source of Variant B;
replaces both variants and corrects the merged text's `:343-377` cite):

> - **The reorder's squat window** (once the anchor exists, the agent could create a child under it
>   before the owner does). No new check is needed for it. The finisher already refuses a
>   sub-anchor someone else created, for 7 of its 8 names (`requireOwned`, `builderSetup.ts:343-346`,
>   applied at `:353-361`; pinned by `builderSetup.test.ts:484-493`). It also refuses a foreign
>   budget-ledger child (`checkLedgerChildren`, `:438-465`, re-run before promotion at
>   `:426-427`). Three gaps remain, and all three exist in today's code with or without the
>   reorder: `${anchor}/wakes-dropped`, which is unmarked by design; a plant between
>   `createGuarded`'s GET and PUT (`:261-266`), since only ledger children are re-checked before
>   promotion and the host has no create-if-absent precondition; and names under the anchor
>   outside the eight probed. Whether to close them is stackumi's design call.

**Vote: A-ai-expert-r2-3.** If only the variants as written may be chosen: Variant B.

### B28: my M7 condition, restated

The dispatch-time fallback my condition named is gone (security-r1:250-254), and I withdraw that
clause.
- **What remains is sec-r1-1**, which passes (pred). Two parts carry my condition:
  - **(b), the coupled-mode probe of foreign definitions** (implemented per B13). It refuses
    anyone else re-creating X above a definition that outlived X.
  - **(a), the cascade** (B17; Chris's C1). Without it, definitions still outlive their anchor in
    one case (b) cannot see: a leaf another principal later creates *below* the absent anchor. (b)
    probes only at and below the path being created.
- That case is the injection-and-spend path I raised in round 1 (ai-r1:240-249). Code that neither
  the leaf's owner nor its caller chose runs with the caller's authority, and accessors included.
- **So my M7 condition is B17.** B26 does not replace it; see my B26 line and my dissent.

## Ballot

- **B1:** B1-B.
  - My round-1 vote for arch-1 carries to B1-B's text, not to B1-A's. B1-B keeps arch-1's sentence
    nearly word for word, adds "on a direct request", and scopes its definition clause to coupled
    modes.
  - B1-A says that only the owner or an operator changes the set of principals holding ancestor
    authority, which it defines to include definitions. That is false under `implicit` with
    inheritance on, a mode M2 guards, where any deployer may bind patterns anywhere
    (security-r1:255-256).
  - B1-A's heading, "fixed at birth", is also the phrase four of us called false in ra-5
    (ai-r1:227-228).
  - Wording note for Chris: B1-B's second clause ("only by its own owner's act") omits the
    operator that its first clause names.
- **B2:** B2-A. The bool is defined as no stored state, which is the stamping predicate, and
  eng-3's cell pins that the two agree. An explicit argument also shows which site decided.
- **B3(a):** B3a-yes. This is a stance change from my lightly weighed measure-first preference
  (ai-r1:123).
  - A refused create is unmetered and holds X's lock, and there is no object-count quota
    (security-r1:698). So an unbounded walk is a cost lever, which is my lens.
  - The bench still sets K, so the substance of measure-first is kept.
- **B3(b):** B3b-1.
- **B4:** B4-B. This is a stance change from my lightly weighed approval of ra-6.
  - Under B23 the admission applies only where D8 is primary, and never over a foreign
    definition. So the one fixed detail cannot truthfully send an agent to "the owner of the
    enclosing object".
  - REST:ACT found that it rescues none of E1's six flows for the flow's own principal
    (restact-r1:62-64). The M12 issue (B18(iii)) is the right home for it.
- **B5:** B5-C, or A-ai-expert-r2-1 if B3b-1 passes.
- **B6:** B6-B. The token is read by clients and agents as a guarantee about other principals.
  On a host with no authentication there are no other principals, so advertising it overstates.
  B6-B also keeps ai-r1-7's restact-mcp flag truthful.
- **B7(a):** B7a-1, weighed lightly. One mode, with exit codes that automation can gate on.
- **B7(b):** B7b-1, weighed lightly. It matches the `ancestry-audit:` line prefix that dx-r1-3
  fixes.
- **B8:** B8-A. D10 is deferred, so a condition on this ADR would bind nothing.
- **B9:** B9-text approve. B9(a): A-ai-expert-r2-2 (as written: Variant B). B9(b):
  A-ai-expert-r2-3 (as written: Variant B).
- **B10:** approve. A reown without `subtree` that leaves anchored definitions with the old owner
  produces an orphan by (c)'s own definition.
- **B11:** approve. Record Security's consent primitive beside it in the M12 issue (tally §6).
- **B12:** approve.
- **B13:** approve.
- **B14:** approve (mine; merged into B9, refined by A-ai-expert-r2-2 and r2-3).
- **B15:** approve (mine).
- **B16:** approve.
- **B17:** approve. It is my M7 condition.
- **B18:** approve.
- **B19:** approve.
- **B20:** approve.
- **B21:** approve. A would-refuse count from stackumi's own agent legs is the only measurement of
  agent behavior this plan will have before the guard merges.
- **B22:** approve.
- **B23:** approve (only if B4-A passes).
- **B24:** approve.
- **B25:** approve.
- **B26:** object.
  - As written, B26 refuses a coupled `DELETE /v1/X` only over definitions owned by someone other
    than the deleter. The deleter's own `X/{id}:…` patterns, accessors included, therefore outlive
    X.
  - They then govern any leaf another principal later creates below the absent X, with no ancestor
    object there to consent to.
  - That makes both B1 texts false. It also makes H1b no longer legacy-only, contrary to
    security-r1:260.
  - The repair is the author's to make: refuse while any definition is anchored at X, the
    deleter's own included. The deleter can remove its own first, because X still exists.
- **B27:** approve. This is a stance change from "recommended" (ai-r1:217-219). restact-mcp's
  header set is closed (`mcp/src/host.rs:555-568`). So requiring the signal takes the exemption
  away from every agent session through the bridge, even one that holds the operator's bearer.
  That is my H6 concern (ai-r1-4).
- **B28:** restated, as above. The condition is B17. The dispatch-time fallback is withdrawn.
- **B29:** I confirm my predecessor vote. ra-r1-2 as it now stands, without the admission, is
  approved. Its F5 sentence is my own round-1 finding.

## Final motion votes

- **M1:** approve-with-conditions: B2, B9, B14. B1 either option. sec-r1-1, sec-6 and dx-r1-9
  already pass.
- **M2:** approve. My condition, arch-r1-7, passes.
- **M3:** approve-with-conditions: B3, with B3a-yes and either B3b-1 or B3b-2. Never B3b-3.
  - A note for the facilitator, not a condition: per fact-check flag 1, the merged SQL must be
    eng-r1-1's `ORDER BY object_path USING ~<~` form.
  - arch-r1-5's plain `ORDER BY` walks the whole primary key: 211,104 rows, even for an empty
    prefix under a generic plan. Every create an agent issues in a loop would pay that.
- **M4:** approve-with-conditions: B5 (B5-C, or A-ai-expert-r2-1 under B3b-1), B16.
- **M5:** approve. B6-B is preferred, not a condition.
- **M6:** approve. sec-r1-4 and ai-r1-4 pass, and I approve B27.
- **M7:** approve-with-conditions: B17. If Chris declines C1, this condition is unmet, and my
  dissent applies.
- **M8:** approve-with-conditions: B15.
- **M9:** approve.
- **M10:** approve.
- **M11:** approve.
- **M12:** approve.
- **M-final:** approve-with-conditions: B3, B5, B9, B15. For agents, these are the load-bearing
  ones:
  - one terminal detail with two next steps, and no oracle at the bound;
  - stackumi's flows 1 and 2 shipping before its bump;
  - the parity cell.

  M7's own condition, B17, is not a condition of M-final. I do not block adoption on C1, but see
  my dissent.

## Dissent (verbatim)

> If Chris declines the ADR-0030 cascade (C1), B26 is not a safe substitute. It lets the deleter's
> own `X/{id}:…` patterns, accessors included, outlive X. They then run, with the caller's
> authority, on any object another principal later creates below the absent X, with no ancestor
> there to consent to. Both B1 invariants and M7's premise are then false. Approve C1, or have B26
> refuse while any definition is anchored at X, the deleter's own included.

## Recommendations to Chris

- **C1:** approve the cascade (B17). Its only fallback on the ballot, B26, leaves the deleter's
  own anchored definitions as orphans (see the dissent).
- **C2:** approve arch-r1-3(f). Otherwise a non-subtree reown leaves the old owner's code over the
  new owner's object, the same orphan class.
- **C3:** approve ra-r1-2's amendment of draft:1319-1320. F2 falsifies the current text.
- **C4:** approve D8's draft text (weighed lightly). The B15 parity cell ships with whichever
  ordering step lands first.
- **C5:** approve.
  - If B3b-1 passes, Security's sentence replaces ra-r1-6(i), and the `ancestor-claim` registry row
    should read true of the bound as well.
  - For agents, the texts that matter most are the merged Security Considerations bullet, D5's
    client sentence and ra-r1-6(h).
- **C6:** file X4 as its own issue (weighed lightly).
- **C7:** name the signal so that no bridge or SDK sends it by default (the memo B, B6 caveat), and
  keep restact-mcp's header set closed to it.
- **C8:** confirm REOWN `sub:`-only.
