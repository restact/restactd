# Security Expert — debate round 2

Read for this round: `r1-tally.md`, `round2-ballot.md`, `fact-check-r1.md`, `downstream-merged.md`,
and the round-1 papers of the Architect, Engineer, AI, REST:ACT and DX Experts at the lines cited.
Code facts were re-checked in this worktree at c5aca4e. I take the fact-check as settled.

Party map verified against `round2-ballot.md:298`: I am party to B3(a), B3(b), B4, B6, B8, B9(a)
and B9(b). Two fact-check flags bear on my round-1 claims. On both of them **I concede**:
- **Flag 1** (the SQL form), under B3(a);
- **Flag 2** (literal-count ranking), under B4.

I also correct a defect I found in my own B26, under "Also on my record".

## Contested items

### B3(a): a walk bound in phase 1 (against the DX Expert)

**The DX Expert's strongest point** (dx-r1:174-177). A fail-closed K refuses P when P re-creates its
own deleted collection root above more than K of its own rows. Nothing foreign was found, and on
stock stackumi there is no operator to help (E2). The AI Expert adds that agents often write leaves
before their container (ai-r1:117-119). That cost is real, and it falls on honest users.

**Why I hold.** The fact-check makes an unbounded walk worse than I argued in round 1, not better.
- **There is no object-count quota** (engineer-r1:277), and a refused create is unmetered while it
  holds X's lock (C2.1).
- **Rows can be made expensive.** Memo C measured 9–13 µs per row once `attrs` is TOASTed
  (research-memo-C:572-573), and the probe reads `attrs->>'$owner'`.
- **So without K the attack is cheap.** P plants 10^6 rows with fat `attrs`, plus one row from a
  second account so that the create stays refused. Each `PUT /v1/X` then costs about 10 s of
  database time, and P can repeat it at will. With K = 10,000 the same request costs at most about
  0.13 s.
- **A bound in the statement costs nothing when it is in the right form.** Fact-check flag 1, rows
  (c) and (d): with `ORDER BY object_path USING ~<~`, the bounded K-walk used
  `object_attrs_path_pattern` in all four plan modes. It visited 0, 100 or 1,000 rows on the small
  prefixes, the same as the unbounded form.

**The honest-user cost shrinks if B4-A passes.** A writer who owns X's nearest existing ancestor is
admitted without any walk (architect-r1:369, :379). The bound then bites only when X is a root, or
when X's parent belongs to someone else. For those cases the operator remains, as
arch-r1-4's Consequences sentence says.

**Hold B3a-yes**, with K a documented host constant, not an env var. That is also dx-r1-6's own
terms for a cap (dx-r1:440).

**Concession on fact-check flag 1 (A-security-expert-r2-2).** In sec-r1-2 I called arch-r1-5's
plain `ORDER BY object_path` "equivalent" to eng-r1-1's `USING ~<~` (security-r1:464-465). As
measured, that is false:
- form (b) walks the whole primary key (211,104 rows) for every prefix of 1,000 rows or more, and,
  under a generic plan, for an empty prefix too;
- form (d2), the K-walk with a plain `ORDER BY`, walks 206,103 rows, so a bound placed in that
  statement bounds nothing.

I refine my own amendment. This dissolves the arch-r1-5/eng-r1-1 SQL crossing (tally flag 1):

> **A-security-expert-r2-2 (refines A-security-expert-r1-2).**
> - **SQL.** Adopt A-engineer-r1-1's bounded statement verbatim: `ORDER BY object_path USING ~<~`
>   inside, with `LIMIT $4`. A-architect-r1-5's plain `ORDER BY object_path` is not an alternative:
>   it walks the primary key (fact-check flag 1, rows (b) and (d2)).
> - **The plan-shape test** runs the statement the store actually issues, under a literal
>   execution and under `force_generic_plan`. It asserts **both**:
>   - an Index Scan on `object_attrs_path_pattern`, with the range in `Index Cond`;
>   - the index's name. A pkey walk is also an "Index Scan" and would pass a test that checks
>     only the node type.
> - **Any latency assertion** pins `synchronize_seqscans = off` (fact-check adjacent fact 2).
> - Unchanged: the owner predicate `(attrs->>'$owner') IS DISTINCT FROM $3`, the collation rows,
>   and the `pg_a_ancestry_*` names.

### B3(b): what the caller sees at the bound (against the Engineer, AI, REST:ACT and DX Experts)

**The opposing case at its strongest.**
- **DX: honesty.** "Nothing foreign was found, so the refusal cannot honestly reuse the
  `ancestor-claim` copy" (dx-r1:177, :437).
- **AI: one route for agents.** The exhaustion refusal must keep "the same code and the same next
  step, so that agents' routing does not fork" (ai-r1:124-125).
- **REST:ACT: the normative edge.** Without a distinct refusal that the draft allows, "two servers
  will refuse differently with no way to tell why" (restact-r1:128-131).
- **Engineer: the operator should know the cause.** Exhaustion gets "its own detail"
  (engineer-r1:539-540).

**Why I hold.** The oracle is untouched by the fact-check, and every B3b-3 variant has it.
- **The mechanism.** eng-r1-1's statement numbers the first K rows under `X/` in path order,
  whatever their owner. It returns "exhausted" exactly when all K are the caller's own.
- **The attack.** The caller plants K−1 rows that sort low, plus one boundary row b. Each
  `PUT /v1/X` then answers whether the first foreign path sorts after b. A distinct refusal
  delivers that answer noiselessly, one bit per request, and moving b bisects the foreign name
  (security-r1:184-201).
- **What it does to H4.** The ADR's H4 is "one bit of 'something foreign exists below X'"
  (0118:398). B3b-3 turns that bit into the exact paths of objects the caller cannot read.
- **The variants.** All four show it:
  - En's text ("too many objects exist below it to verify");
  - AI's changed first sentence;
  - DX's distinct detail;
  - RA's distinct code.
- **Candour on timing.** Form 1 does not remove H4b, the timing version of the same signal. It
  removes the noiseless version. The fact-check measured (d) at about 3.5 ms for K = 5,000, with
  up to 4× run-to-run variance under load. So the timing channel needs many samples per bit,
  where a distinct refusal gives one bit per request.

**Each colleague's underlying need is met by Form 1 or Form 2.**
- **DX (honesty).** Form 1's text asserts nothing that is false in either case
  (A-security-expert-r2-3 below). Form 1 is also the DX Expert's own split applied to the bound:
  "the caller learns what to do, and the operator learns why" (dx-r1:198-199). The next step is
  the same for both causes, and B20's operator-log line carries the cause.
- **AI (one route).** Form 1 keeps the same code, status and next step for both causes. Its only
  change is the one AI proposed to vary: the first sentence. That sentence is the oracle.
- **REST:ACT (normative).** Form 1 is normative too. My draft sentence (security-r1:489-491) tells
  every implementer and client that `ancestor-claim` may mean "could not confirm". If RA needs the
  distinction to be visible, Form 2 gives it safely, and ra-r1-6(i) then stands as written
  (security-r1:492-496).
- **Engineer (operator).** The operator log names the bound and the prefix (sec-4, B20). The
  visited count is on the span, which the caller never sees.

**Hold B3b-1.** B3b-2 is acceptable. I object to B3b-3.

**A-security-expert-r2-3 (refines the Form 1 example text of A-security-expert-r1-3(c); it
dissolves the B3/B5 crossing, since no B5 text as written fits Form 1).** Under B3b-1, the one
detail is B5-C with only its first clause changed. The DX Expert keeps the final copy, within the
constraint that the text asserts no existence and is one text for both causes:

> cannot create 'X': the server cannot confirm that no objects owned by another principal exist
> below it, and an object may not be created above another principal's objects. This is not
> retryable. Create the object at a different path, or ask the host operator to create 'X'.

The same single text is the verb-tier `invocation-error` message. Under Form 1, eng-r1-4's
commit-time `warning:` line is also one line for both causes.

### B4: the nearest-ancestor admission (with the Architect, against the REST:ACT Expert)

**Concession on fact-check flag 2.** My round-1 counterexample (security-r1:92-95) was arithmetic
without a conclusion. P's `A/{id}/d/l1/l2` is anchored at A, scores |A|+3, and outranks Q without X.
The Architect was right that the argument "holds under literal count and under D8 alike"
(architect-r1:222-223).

The general form:
- Take any concrete path c below X, of length n. N is X's nearest existing ancestor, owned by P.
- The pattern that is c with only segment |N|+1 replaced by `{id}` is anchored at N. It has n−1
  literals, the most any pattern not bound at c itself can have (fact-check flag 2).
- **Literal count (today, ties by `Vec` order).** Any X-anchored pattern has at most n−1 literals,
  so it gives P no win, and no tie, that P lacks without X.
- **D8, and eng-r1-5's count-then-left-to-right tiebreak.** Every one of Q's patterns anchored at
  Q's objects below X has a literal at segment |X|+1. That is exactly where every X-anchored
  pattern has its first wildcard, so Q wins every pair.
- **Policy.** Marking N governs the same descendants that a marked X would (architect-r1:224).

So owning X adds nothing that owning N does not already give. **I withdraw sec-r1-7(a)**
("D8-primary only"). That answers the REST:ACT Expert's stated reason for the withdrawal: "Its
safety argument also depends on D8, and Security has not verified it" (restact-r1:66-67). It is now
verified, and it does not depend on D8.

**The REST:ACT Expert's remaining points.**
- **"It rescues none of E1's six flows"** (restact-r1:62). That is true of stackumi, but it is not
  a safety argument. The admission recovers flow 3 when the deleter owns the parent
  (architect-r1:229-230). It also removes the bound's cost for a parent's owner (B3(a) above).
- **"It is the M12 special case of an owner granting `create` to itself"** (restact-r1:67-68).
  This is RA's strongest point: deferring it fails safe, and B4-B is safe.

**Why I still prefer A.** A refusal that protects no one sends its user to the operator
credential. Each routine REOWN act wears down H6's "trusted, audited acts" (0118:402-403), and it
teaches people to use the exemption casually. Evaluated first, the admission also skips the store
probe and its H4b timing channel for that writer.

**Hold B4-A**, with B23 as refined below. The admission needs draft text, and its normative form
(MUST or MAY) is the REST:ACT Expert's lens and Chris's ruling (C5). If Chris declines that text,
B4-B is the safe fallback, and I accept it.

**A-security-expert-r2-1 (refines A-security-expert-r1-7, ballot B23; it drops (a) on fact-check
flag 2).** These are the conditions on any nearest-ancestor admission (A-architect-r1-10):
- **(b)** It admits over foreign objects only. A non-native definition anchored at X or below it
  and owned by someone other than P (A-security-expert-r1-1(b)) refuses regardless. That registry
  walk runs even when the admission is evaluated before the store probe. Otherwise, creating X
  re-arms an orphan over P's subtree, which is F2 aimed at P.
- **(c)** The ancestor's ownership is compared by type: an ownerless ancestor is owned by no one.
- **(d)** An implementation may evaluate the admission before the store probe.
- **Withdrawn: (a), D8-primary only.** Owning X gives no ranking that owning N lacks, under any of
  the three orders (fact-check flag 2). The admission therefore does not wait for step 4b.

### B6: the token on a host with no authentication (against the Engineer)

**The Engineer's strongest point.** "On an open host the guarantee is true trivially (there is only
one principal), so the token can still be advertised from the mode and flag … it needs no draft
change" (engineer-r1:218-220).

**Why I hold.**
- **One writer is not one owner.** Take a store written while authentication was configured, then
  served open: authentication was turned off, or a backup was restored into an open host. That
  store holds objects owned by named principals.
  - Without the skip, `anonymous` would be refused above them, because `except_owner` is `None`
    for an anonymous P (engineer-r1:214-216).
  - With the skip, `anonymous` is admitted. Under strict binding it can then anchor patterns over
    alice's objects (`management.rs:350-368`).
  - So the guarantee is false in a configuration operators can reach.
- **The Engineer already agreed to the rule that settles it.** "The token and the guard read the
  same `AppState` field" (engineer-r1:333).
  - eng-r1-2 stores `ancestry_guard = auth_configured && (coupled || inheritance)` on `AppState`
    (engineer-r1:528-529).
  - It then advertises from a different expression, `coupled || inheritance` (engineer-r1:533).
  - B6-B makes discovery read `ancestry_guard`, the same field the guard reads.
- **A token is a claim to clients.** D5's client fallback and conformance both gate on it. A token
  that promises a refusal the host will not make is "a signal that means nothing"
  (security-r1:307-309).

**The cost.** A draft scope clause, which Chris rules on (C5). The severity is low, because open
hosts are open by intent. The fix costs nothing.

**Hold B6-B.**

### B8: Security's M10 condition naming arch-12 (against the Architect)

**I concede: B8-A.** The Architect's case holds.
- **The condition has nothing to bind.** M10 sends D10 to its own proposed ADR (ra-10). A
  condition naming phase-2 text binds nothing in this ADR.
- **What I wanted is enforced elsewhere.** The structural part was arch-12(b): no seal where the
  guard is inactive. While `verb-sealing` is registered only as `reserved`, if at all (ra-10), no
  host can offer a seal, so that holds by construction until the split ADR is accepted.

I read B8-A as including what the tally already records: arch-12, sec-9 and ai-10 are review inputs
that the split ADR must answer.

### B9(a): flow 6 (against the REST:ACT Expert)

**The REST:ACT Expert's strongest point** (restact-r1:38-42). Workspace names are human-chosen,
public and enumerable. On stock stackumi, H3's listed mitigations are absent: unpredictable ids do
not apply to chosen names, and there is no operator. So "unmitigated" is literally true there.

**Why I hold Variant B.**
- **Flag 3 settled it.** Any authenticated principal can already take `ws/<name>` outright:
  `data.rs:2444-2453`, and ADR-0085:177-179, "neither fixed nor worsened". So the capability to deny
  a name predates D1.
- **What D1 adds.** A second route to the same denial. It is stealthier, because the plant is
  invisible at `ws/<name>`. Its prize is smaller: the planter gets no root, so none of H2's
  authority over children created later.
- **One remedy covers both routes.** Govern `ws`, or use server-unique ids (eng-r1-7, in the merged
  text). That shows they are one risk.
- **"Unmitigated" is true of H2 on stackumi as well.** Reading Variant A as a new regression ranks
  the risk wrongly. My round-1 label, "under H2/H3" (security-r1:82), is already recorded in the
  merged text's source comment.

### B9(b): the reorder's squat window (against the REST:ACT Expert)

**The REST:ACT Expert's strongest point** (restact-r1:28-31). Once the agent owns the anchor, it
could create its own ledger children before the owner's finisher runs.

**The fact-check settled the claim in Variant B** (flag 4).
- `requireOwned` (`builderSetup.ts:343-346`, applied at `:353-361`) refuses a pre-planted
  sub-anchor for 7 of the 8 names.
- `checkLedgerChildren` (`:438-465`) refuses a foreign budget-ledger child, at probe time and again
  before promotion (`:426-427`).
- The reordered state is already the tests' default (`builderSetup.test.ts:76-90`).

**RA's worry has a true residue,** though not the one Variant A names. Three gaps exist today, in
either order, and the reorder does not widen them:
- `wakes-dropped`;
- a plant that lands between `createGuarded`'s GET and its PUT;
- names under the anchor that nobody probes.

**Hold Variant B,** and give that residue a home in my own security note. This dissolves the
contest: Variant B's factual claim stands, and RA's "the ADR states the need" is met for the gaps
that actually exist.

**Citations.** The merged text's `:343-377` and `:262-267` should become `:343-361` and `:261-266`,
per the fact-check. That is editorial.

> **A-security-expert-r2-4 (refines the last bullet of A-security-expert-r1-6, ballot B22).**
> Replace "Keep the existing check" with:
>
> **Keep the existing checks, and know their gaps.**
> - `requireOwned` (`builderSetup.ts:343-346`, applied at `:353-361`) and `checkLedgerChildren`
>   (`:438-465`, run again before promotion at `:426-427`) stay in the reordered flow.
> - They already refuse a pre-planted child for seven of the eight sub-anchor names, and every
>   foreign budget-ledger child.
> - Three gaps exist today in either order, and the reorder does not widen them:
>   - `wakes-dropped`, which is unmarked by design (`seed-agent-ledger.sh:115-117`);
>   - a plant between `createGuarded`'s GET and its PUT (`:261-266`), because the host has no
>     create-if-absent precondition (`data.rs:2551-2563`);
>   - any name under the anchor outside the eight that are probed.
> - Whether to close them is stackumi's call.

### Also on my record: a defect in my own B26

I am not a party to B26, but it has only my vote, and on rereading it I found a defect.
- **The text as worded.** If Chris declines C1, a coupled `DELETE /v1/X` is refused while a
  definition anchored at X is owned "by someone other than the deleter".
- **The flaw.** That exempts the deleter's own definitions. With C1 declined they outlive X.
  sec-r1-1(b) catches only a re-creation of X itself, not a leaf created below the absent X: that
  gap is H1b (security-r1:453-456).
- **The attack it leaves open.** The deleter is the attacker:
  1. deploy `X/{id}:v`;
  2. delete X;
  3. wait for someone to create `X/1` leaf-first, which governed creation admits when it carries a
     `$policy`.

  Anyone who then invokes `X/1:v` runs the deleter's code with their own authority. That is F2
  again, and it makes H1b a live, recurring hole instead of a legacy one.

The correction keeps the delete-time refusal and drops the ownership qualifier:

> **A-security-expert-r2-5 (corrects A-security-expert-r1-1(a)'s fallback, ballot B26; applies
> only if Chris declines C1).**
> - **The rule.** A coupled `DELETE /v1/X` is refused (409) while any non-native definition is
>   anchored at X (`registry::concrete_ancestor(route) == X`), whoever owns it. Definitions that
>   ADR-0030's exact-path cascade already removes do not count.
> - **The deleter's own definitions.** The deleter removes them first. X exists and is theirs, so
>   the binding gate admits that.
> - **Definitions another principal owns.** Under a coupled mode such a definition can only be
>   legacy or reown-made, and audit item 3 lists it. It needs its owner, a `subtree: true` reown,
>   or the operator.
> - **Status.** This is a draft change, for Chris.

**This is not a squatter's veto.** Under a coupled mode, nobody but X's owner can deploy at X
(`management.rs:350-368`). That is unlike a refusal keyed on foreign descendant objects, which
anyone can plant (restact-r1:419-425; security-r1:374).

**If the facilitator rules the correction out of order, I withdraw B26.** I will not ask the board
to adopt a guarantee that does not hold. Under C1-declined, H1b must then be named as a live
residual, and my M7 vote becomes object (see below). Both outcomes strengthen my C1 recommendation.

## Ballot

- **B1:** B1-A, with the REST:ACT Expert's "on a direct request" qualifier for the operator act.
  Lightly weighed: "fixed" should read as "never grows except by the owner or an operator act",
  since an ancestor's owner who deletes it shrinks the set.
- **B2:** B2-A. Not a party. Today two stamping predicates exist: "`$owner` absent" in
  `secret_mount_put` (`data.rs:585`) and `fresh.is_empty()` in `object_put` (`data.rs:1279`). So
  B2-B's "one `was_created`" is not one yet. B2-A's single definition, with a test cell per site,
  removes the drift the Engineer fears.
- **B3(a):** B3a-yes.
- **B3(b):** B3b-1. B3b-2 is acceptable. I object to B3b-3: it is the position oracle.
- **B4:** B4-A, with B23 as refined (A-security-expert-r2-1).
- **B5:** B5-C, the DX Expert's copy. Condition: under B3b-1, its first clause is the non-asserting
  one in A-security-expert-r2-3.
- **B6:** B6-B.
- **B7(a):** B7a-2, weighed lightly. A live run one release ahead gives operators more chances to
  see D8's flips.
- **B7(b):** B7b-1, weighed lightly.
- **B8:** B8-A (conceded).
- **B9-text:** approve, with B22 as refined (A-security-expert-r2-4) and the fact-check's
  citations.
- **B9(a):** Variant B.
- **B9(b):** Variant B.
- **B10:** approve. A non-subtree reown is the one operator act that manufactures an orphan.
- **B11:** approve. I read it with tally §6: the M12 issue records both consent sources, mine (the
  descendants' owner) and arch-r1-11's (the owners above). A grant from the owners above adds a
  principal to the descendants' ancestor set, which B1's invariant forbids. So the M12 ADR has to
  choose between them.
- **B12:** approve.
- **B13:** approve.
- **B14:** approve.
- **B15:** approve.
- **B16:** approve. The sentence is true for both causes under Form 1.
- **B17:** approve.
- **B18:** approve. If B4-A passes, (iii) records the adopted admission as M12's baseline rather
  than as a withdrawn input.
- **B19:** approve.
- **B20:** approve. The line goes to the operator log only, never to responses, guest-visible
  errors or span attributes.
- **B21:** approve.
- **B22:** approve, as refined (A-security-expert-r2-4).
- **B23:** approve, as refined (A-security-expert-r2-1).
- **B24:** approve-with-conditions: B25.
- **B25:** approve.
- **B26:** approve, as corrected (A-security-expert-r2-5); moot if Chris approves C1. If the
  correction is ruled out of order, I withdraw B26.
- **B27:** approve.
- **B28:** approve. AI's condition reduces to sec-r1-1.
- **B29:** approve.

## Final motion votes

- **M1:** approve-with-conditions: B9 (the text), B22 (as refined), B23 (as refined; only if B4
  resolves B4-A).
- **M2:** approve.
- **M3:** approve-with-conditions:
  - B3a-yes;
  - B3b-1 or B3b-2;
  - sec-r1-2 as refined by A-security-expert-r2-2, as fact-check flag 1 requires.
- **M4:** approve-with-conditions: B3b-1 or B3b-2; B5 (under B3b-1, adapted per
  A-security-expert-r2-3); B20.
- **M5:** approve-with-conditions: B6-B.
- **M6:** approve-with-conditions: B27.
- **M7:** approve-with-conditions: B17 if Chris approves C1, or B26 as corrected
  (A-security-expert-r2-5) if he declines it.
  - If he declines C1 and the correction is out of order, this vote is object. M7's consent
    argument is unsound while a definition can outlive its anchor's ownership, which the Architect
    concedes (architect-r1:110-112).
- **M8:** approve-with-conditions: B15.
- **M9:** approve.
- **M10:** approve. My arch-12 condition is met by B8-A.
- **M11:** approve.
- **M12:** approve-with-conditions: B18, B11.
- **M-final:** approve-with-conditions:
  - B3a-yes;
  - B3b-1 or B3b-2;
  - B17 or B26 as corrected, per C1;
  - B23 as refined, if B4-A;
  - sec-r1-2 as refined (A-security-expert-r2-2).

  If B3(a) resolves "no", or B3(b) resolves B3b-3, this vote is **object**, and the dissent below
  applies.

## Dissent (verbatim)

> A walk bound whose refusal reads differently from a found claim turns H4's one bit into a
> noiseless oracle on paths the caller cannot read: plant K−1 rows, move one boundary row, bisect.
> Every B3b-3 variant does this, and the caller gains nothing from it, because the next step is the
> same and the operator log already holds the cause. Form 1 or Form 2 closes it at no loss. With no
> bound at all, any principal can pin a database worker for seconds per unmetered, repeatable create.

## Recommendations to Chris

- **C1:** Approve the cascade. If you decline it, every coupled DELETE leaves live orphans (H1b), and
  the minimum replacement is B26 as corrected, which is also a draft change.
- **C2:** Approve arch-r1-3(f). Listing the orphans in `dryRun` is documentation, not a guarantee.
- **C3:** Approve ra-r1-2's amendment. draft:1319-1320 is false under F2 until the cascade ships.
- **C4:** Approve. With A-security-expert-r2-1, the nearest-ancestor admission no longer waits for
  step 4b.
- **C5:** If B3b-1 passes, take my Form 1 sentence (security-r1:489-491) in place of ra-r1-6(i).
  Take (j) per B6-B, and sec-r1-4's restriction text.
- **C6:** Resolve toward the registry. An unconditional `object-binding` promises a coupled mode the
  host may not be enforcing.
- **C7:** Name the signal freely, but keep it out of restact-mcp's forwarded header set
  (`mcp/src/host.rs:555-568`), so a bridged agent holding an operator bearer cannot send it.
- **C8:** Confirm REOWN `sub:`-only.
