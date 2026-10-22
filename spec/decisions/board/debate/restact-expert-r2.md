# REST:ACT Expert — debate round 2

I checked the party map (`round2-ballot.md:296`). I am a party to B1, B3(b), B4, B6, B9(a) and
B9(b). The facts I argue from are the settled ones in `fact-check-r1.md`, flags 1 to 5.

## Contested items

### B1. The invariant's wording: I concede the framing and hold three qualifiers

**The Architect's strongest point** (architect-r1:207-212, :326-337). Authority is the protected
property, not where objects sit. Stated as authority, the invariant covers definitions by
construction, so sec-r1-1 follows from it rather than being bolted on. A wording about object
positions is false as soon as any admission exists (B4, or a later M12 `create` grant). The
authority wording stays true.

**The case for B1-B (mine).** In substance it is the text En, AI and DX voted for. arch-1 read
"Once an object exists, a new ancestor of it may be created only by its owner or by the operator"
(positions/architect.md:291-293), which is B1-B's first clause almost word for word. B1-B already
limits the definition clause to coupled modes and qualifies the operator act.

**The case against B1-B.** It is true only under B4-B. B4-A falsifies its first clause, and so
would any M12 grant. A rationale that the next decision falsifies is a poor anchor for an ADR.

**The case against B1-A as written.** Each point rests on passed text.
1. Its heading and second sentence ("fixed when the object is created") repeat the claim that
   En, AI, DX and I rejected in ra-5 (tally §4.1 note (a)). Its own fourth sentence contradicts
   them, because the object's owner may add ancestors later.
2. Its fifth sentence says "Creating an object never adds a principal to that set". The
   operator's exempt create does add one: it puts the operator above Q's object. The fourth
   sentence allows this and the fifth forbids it.
3. Its definition clause has no scope. D2 applies the guard under `implicit` with inheritance on
   (0118:87-89). In that mode any deployer may bind a pattern anchored above anyone's object, by
   design (ra-r1-9, passed; security-r1:255-256). So "Only these change that set" is false in a
   mode inside D2's own scope. ra-r1-1 limited the clause with "Under a coupled mode".

**Verdict.** I concede the framing and hold B1-B's three qualifiers. My vote is B1-A as merged
below. A-restact-expert-r2-1 refines my ra-r1-1 into B1-A's framing, which should dissolve the
contest. It includes Se's modifier, and DX's summary only if B4-B carries.

**A-restact-expert-r2-1** (refines A-restact-expert-r1-1 and replaces its text):

> "**No creation adds ancestor authority over another principal's object.** Ancestor authority
> over an object means owning an object above it or, under a coupled mode, a definition anchored
> above it (under `implicit`, any deployer may bind verbs anywhere; D9). Once an object exists,
> the set of principals holding ancestor authority over it grows only by that object's owner's own
> act, or by an operator act on a direct request; no other creation adds a principal to it.
> Deletion and reown never leave a definition holding authority its anchor no longer grants."
>
> Plain-language summary (DX's modifier), kept only if B4-B carries: "No object is created above
> an existing object owned by another principal, except through an operator act."
>
> Re-argue Q1(a') from this invariant, without relying on D8.

This text holds under either B4 outcome. Under B4-A, P owns N and so is already in the set when
it creates X. It says "grows" where B1-A says "changes", so deleting an ancestor needs no
exception.

### B3(b). The caller-visible form at the bound: I concede to Form 1

**Security's strongest point** (security-r1:174-213, :481-498). When a walk over every owner's
rows reaches its bound, whether it hit the bound depends on where foreign rows sort. Four proposed
refusals read differently from a claim: En's own detail, AI's first sentence, DX's separate
detail, and my "MUST NOT use `ancestor-claim`". Each one answers the question "does the first
foreign path sort after my boundary row?". Bisection on that answer recovers paths the caller
cannot read, in about 500 requests after a one-time plant of K rows.

**The case for my ra-r1-6(i).** Two causes under one code blur what `ancestor-claim` means. An
honest writer who creates leaves first and owns more than K descendants is told about other
principals' objects that may not exist.

**Why I concede.** The defect is in my own text, not just in the host. ra-r1-6(i) is draft text.
As written, an independent implementation could build exactly that mixed walk, give the bound a
code of its own, and still comply. A sentence in the standard that permits the oracle is wrong
whatever the reference host does.

**Why Form 1 and not Form 2.** Both satisfy Security, so my lens decides.
- **Form 1 states the property normatively,** so any implementation built from the draft alone is
  safe.
- **Form 1 keeps the store requirement at "an ordered descendant probe"**, which is the
  Downstream's interop line (downstream-merged.md:114). Form 2 makes every implementation count
  the writer's own descendants without touching other principals' rows.
  - On PostgreSQL that is a new expression index (security-r1:492-495). No such index exists
    (fact-check flag 1; `0003_query_indexes.sql:24-25`), so stackumi's PG deployments get a
    migration.
  - On Mem and Fs it is an owner-keyed structure or an unbounded walk.
- **The client's next step is the same for both causes:** create elsewhere, or ask the operator.
  That meets AI's requirement of the same code and the same next step (ai-r1:124). The operator
  log keeps the cause (sec-4).
- **The facts support a bound at all.** Fact-check flag 1 shows the bounded K-walk is one of the
  two forms that kept the pattern index in every plan mode, and it caps the rows visited.

**What Form 1 costs, stated for Chris.** I withdraw ra-r1-6(i) in favour of Security's sentence
(security-r1:489-491).
- `ancestor-claim` will then mean "the server could not establish that no object below X belongs
  to another principal".
- Three texts must say that, and none may assert that a foreign object exists: the code's
  registry row, D4's "the detail says only that objects owned by another principal exist"
  (0118:131-132), and B5's detail.
- Two compliant servers may differ for a writer with more than K of its own descendants, if one
  bounds and the other does not. The MAY permits that, and the operator path resolves it.
- One refinement for C5: scope the MUST NOT to the response (status, code and detail). Timing
  (H4b) still differs between the two cases, and under a strict reading no server could meet
  "MUST NOT reveal".

### B4. The nearest-ancestor admission: I hold B4-B, and withdraw my safety concern

**The Architect's strongest point** (architect-r1:214-230, :429-436). Suppose P owns N, the
nearest existing ancestor of X. Then P already holds every authority that X would give it:
- definitions anchored at N rank the same as definitions anchored at X;
- P can mark N;
- P's hooks on N cover the subtree.

So the admission is safe. It is not a former-owner exemption, and it recovers DX's F5 flow 3
without an operator when the deleter owns the parent.

**I concede the safety argument.** In round 1 my reasons were that its safety depended on D8 and
that Security had not verified it (restact-r1:66-67). Both have changed:
- Security has verified it, with the conditions in sec-r1-7.
- Fact-check flag 2 shows the Architect's literal-count claim matches the computation. P's best
  pattern scores |A|+3 whether it is anchored at A or at `A/x`, because `A/{id}/d/l1/l2` needs
  only A (fact-check-r1:576-590).
- I checked the general case. Under step 4a, take any count win that an X-anchored pattern has
  over Q. Moving its wildcard one segment left gives a pattern anchored at A with the same count,
  and that pattern wins too. On a tie, Q's literal at `x` or `d` wins left-to-right in both cases.

So "it depends on D8" is no longer my reason.

**I hold B4-B, for reasons of sequencing and evolution.**
1. **Strict first is the additive order.** Adding an admission later turns some 409s into 2xx,
   and clients that already treat `ancestor-claim` as terminal absorb that. Removing one later
   turns 2xx into 409 for flows that used to work, which is a breaking tightening. That could
   happen if M12's consent design rejects the admission (Se's grant from the descendants' owner
   and Ar's grant from the owners above are both still open; tally §6).
2. **It changes the draft's REQUIRED rule, and C5 does not list that change.** The proposed text
   says the server "MUST refuse" (0118:299-300). A host that admits needs the exception in the
   draft, or the reference host breaks its own standard. As a MAY, two compliant servers disagree
   on flow 3. As a MUST, every implementation needs typed nearest-ancestor ownership plus
   sec-r1-7(b)'s split between objects and definitions.
3. **Under B23 it cannot take effect in phase 1 anyway.** sec-r1-7(a) gates it on D8's
   left-to-right order, which is step 4b and is Chris's call under C4. Adopting it "in phase 1"
   ships a clause that waits on another draft change he has not approved.
4. **It rescues no stackumi flow.** Flow 3's observed case is an agent anchor. Its nearest
   existing ancestor is `ws/<w>`, which the agent does not own (`research-memo-C.md:130-137`).
5. **Its justification is time-bound** (inference).
   - P is admitted because it owns N now, but X outlives that ownership.
   - After a non-subtree reown of N (ADR-0111), P keeps an object above Q's objects. Without the
     admission, only Q's consent could have produced that state.
   - How long consent lasts is part of M12's design. Security's primitive is "revocable before use
     and consumed by the creation" (security-r1:567).

If B4-A carries, B23 is my condition, and the admission must be added to C5.

### B6. The token where the guard is skipped: I hold B6-B

**The Engineer's strongest point** (engineer-r1:218-220). With no authentication configured,
every writer is the same principal. The guarantee therefore holds trivially, the skip is
consistent with the rule, and the draft needs no change. The draft supports the premise: every
unauthenticated caller is "the *same* anonymous principal", and on an open server it is "the
de-facto owner of resources it creates" (draft:1240-1244).

**Where it fails.** The guarantee is vacuous only on a host that never had authentication.
1. Nothing in the draft or the host forbids turning authentication off over data written while
   it was on. Such a host stores objects owned by real subjects, so D2's premise that "every
   object is anonymous-owned" (0118:90-91) is false there.
2. The proposed draft text says the server "MUST refuse … while any object stored below … is
   owned by a principal other than the writer" (0118:299-300). Alice's objects are owned by a
   principal other than the anonymous writer, so the refusal is required.
3. Under B6-A the reference host skips that refusal while its discovery advertises the token. The
   reference host is then out of step with its own standard. That is the X4 pattern again
   (`discovery.rs:96` against `feature-tokens.md:57`).
4. Ancestors the anonymous principal creates while the host is open persist after
   authentication is restored. The ADR records the reverse transition (0118:367-368) but not this
   one.

**Two further reasons.**
- **One source of truth.** eng-r1-2 already computes `ancestry_guard = auth_configured &&
  (coupled || inheritance)` and stores it on `AppState` (engineer-r1:528-533). Under B6-B,
  discovery advertises from that one boolean. Under B6-A, discovery reads a second expression,
  and it disagrees with the guard on exactly the open hosts. That is the Engineer's own objection
  to a second source that can drift (engineer-r1:202-203).
- **No new concept in the draft.** The draft already makes normative text depend on
  "authentication configured" (draft:513-517, :1243-1245). On an open host, D5's client fallback
  then reads correctly: no token, so the client pre-creates its roots and verifies them
  (0118:141-144).

**Cost.** One clause each in the draft's scope sentence and REQUIRED sentence (C5, ra-r1-6(j)),
and one term in discovery's predicate. Nothing changes for stackumi or restact-mcp, which run with
authentication. **I hold B6-B.**

### B9(a). Flow 6: I concede to Variant B

**The strongest point (AI, Ar, Se), now settled** (fact-check flag 3). Under stackumi's
configuration, any authenticated principal can already take `ws/<name>` outright by putting a
`$policy` in the creating write (`data.rs:2444-2453`). ADR-0085 records name-squatting as
"neither fixed nor worsened" (0085:177-179). Denying the name is not a new capability.

**What my text got right.** D1 adds one mechanism: planting `ws/<name>/x`. By the ADR's own
definition that is H3 (0118:395-397). On stock stackumi none of H3's listed mitigations is in
place: the names are predictable, and no operator is configured (E2).

**Verdict: concede.** "An unmitigated H3 … until M12 lands" overstated this as a new exposure.
It also ignored the remedies stackumi can apply before M12, which the merged text already lists
(downstream-merged.md:96). I vote Variant B.

Drafting note, not a condition: Security's own wording is "Record it under H2/H3"
(security-r1:82). The ADR's H3 entry defines this very mechanism, so "Record it under H2 and H3"
keeps the ADR consistent with itself.

### B9(b). The reorder's squat window: I concede to Variant B

**The strongest point (En, Se, AI, DX), now settled** (fact-check flag 4). In the reordered flow:
- `requireOwned` (`builderSetup.ts:343-346`, applied at `:353-361`) already refuses a foreign
  sub-anchor for 7 of the 8 names;
- `checkLedgerChildren` (`:438-465`) refuses a foreign child of the budget ledger, at probe time
  and again before promotion (`:426-427`);
- the tests already default to the reordered state (`builderSetup.test.ts:76-90`, `:484-500`).

**Verdict: concede fully.** The "new check" I described (restact-r1:28-31, :340-342) already
exists. Variant B is right.

**Drafting notes, not conditions.**
- Variant B's citations should read `:343-361` and `:261-266` (fact-check-r1:365-366).
- Flag 4 found three gaps: `wakes-dropped`, the window between a sub-anchor's GET and its PUT, and
  names under the anchor that nothing probes. All three exist today, independent of the reorder.
  They belong in the stackumi issue as pre-existing items, not as consequences of ADR-0118.
- If B27 carries, stackumi's operator requests for flows 3 and 4 must carry the explicit request
  signal, and the merged text should say so. Stating the downstream cost is the purpose of ra-r1-3.

## Ballot

| B | Vote | Note |
|---|---|---|
| B1 | B1-A, merged as A-restact-expert-r2-1 | party. It includes Se's modifier, and DX's summary only if B4-B carries. |
| B2 | B2-A | weighed lightly. The code already has two creation tests, so B2-B's single `was_created` predicate does not exist. In `host/src/wasm_exec/data.rs`, `$owner` absent is used by `secret_mount_put` (`:585`) and by the data-plane stamp (`:1294`), while `fresh.is_empty()` (`:1279`) is kept for the lifecycle hook; the comment at `:1290-1293` records the split. arch-r1-2 gives every site one definition, which answers En's drift concern. |
| B3(a) | B3a-yes | |
| B3(b) | B3b-1 | party. I withdraw ra-r1-6(i). |
| B4 | B4-B | party. If B4-A carries, B23 is my condition. |
| B5 | B5-C, with B3b-1's constraint | The text must not assert that a foreign object exists. The DX Expert owns the final copy. |
| B6 | B6-B | party |
| B7(a) | B7a-2 | weighed lightly. arch-r1-9's route (i) uses it. |
| B7(b) | B7b-2 | weighed lightly. It is the name ADR-0118:213 and the charge's M11 already use, so it needs no edit. |
| B8 | B8-A | arch-12(b) (offer sealing only where the guard is active, answer 501 elsewhere) must reach the review of the split ADR. |
| B9-text | approve | |
| B9(a) | Variant B | party |
| B9(b) | Variant B | party |
| B10 | approve | (f) amends ADR-0111, which is accepted, so it goes to Chris (C2). |
| B11 | approve | Record both consent designs (tally §6). They answer different questions. A `create` grant from the owner above governs creation under an existing parent (H2). Only a grant from the descendants' owner can admit a creation above existing objects without breaking B1's invariant. In flow 1 the workspace owner is both. |
| B12 | approve | |
| B13 | approve | |
| B14 | approve | |
| B15 | approve | Also run it on PG, which orders deployments by database collation where Mem and Fs order bytewise (fact-check adjacent fact 5). Include a data-plane hook, because the parent resolves and runs those (adjacent fact 3). |
| B16 | approve | author |
| B17 | approve | author |
| B18 | approve | author. Part (iii) stands under B4-B. |
| B19 | approve | |
| B20 | approve | |
| B21 | approve | |
| B22 | approve | |
| B23 | approve | |
| B24 | approve | |
| B25 | approve | It matches D3's existing text (0118:125-129). |
| B26 | approve | only as the fallback if Chris declines C1 |
| B27 | approve | The signal is required on the reference host, not by the draft. Its registration is C7. |
| B28 | approve | |
| B29 | approve | author |

## Final motion votes

- **M1:** approve-with-conditions: B1 as merged in A-restact-expert-r2-1 (B1-A's framing with
  B1-B's three qualifiers); B9-text with B9(b) Variant B; B29; B23 if B4-A carries.
- **M2:** approve. arch-3, arch-r1-7 and eng-4, my conditions in round 1, have all passed.
- **M3:** approve-with-conditions: if B3a-yes, then B3b-1 or B3b-2. My own vote is B3a-yes with
  B3b-1.
- **M4:** approve-with-conditions: B16; B5 under B3b-1's constraint. The status stays 409.
- **M5:** approve-with-conditions: B6-B.
- **M6:** approve.
- **M7:** approve-with-conditions: B17; B26 if Chris declines C1.
- **M8:** approve-with-conditions: B15.
- **M9:** approve.
- **M10:** approve.
- **M11:** approve.
- **M12:** approve-with-conditions: B18.
- **M-final:** approve-with-conditions: the M1–M12 conditions above; Chris rules on C1; Chris
  approves the C5 text, and the specs PR merges with or after the phase-1 host change
  (ra-r1-6(b)); D10 is not accepted by this adoption (M10).

## Dissent (verbatim)

> If B6-A carries: advertising `ancestor-creation-guard` where the guard is skipped is honest only
> on a host that never had authentication. On one that turns it off over existing data, the
> reference host breaks its own MUST while discovery says it keeps it. Scope the rule to servers
> with authentication configured (ra-r1-6(j)) and advertise from the guard's own switch.
> If B4-A carries: an admission shipped now can be withdrawn only by a breaking change; one added
> with M12's consent design is backward-compatible. It also changes the draft's REQUIRED rule,
> which C5 does not list.

## Recommendations to Chris

- **C1:** Approve. ra-r1-7 gates the cascade on the companion token, so an older coupled server
  stays compliant with today's deletion text.
- **C2:** Approve arch-r1-3(f). A reown that leaves anchored definitions behind is F2 again, by
  another route.
- **C3:** Approve ra-r1-2's edit. F2 already makes draft:1319-1320 false for pattern definitions.
- **C4:** Approve D8 (step 4b) and correct `concepts.md:91`. Add one sentence saying that D8's
  totality holds only for today's two segment kinds.
- **C5:** Approve, with these changes:
  - replace (i) with Security's Form 1 sentence, scoped to the response's status, code and
    detail;
  - make the `ancestor-claim` registry row cover the bound;
  - take (j) per B6-B;
  - if B4-A carries, add the admission to the REQUIRED rule.
- **C6:** Resolve X4 toward the registry (`feature-tokens.md:57`). Changing the registry to fit
  `discovery.rs:96` would make the draft follow the implementation.
- **C7:** If the signal is a request header, register it beside {{admin-reown}}. A header that
  clients can learn about only from the reference host's docs is a host-private namespace.
- **C8:** Confirm REOWN `sub:`-only. Both conformance legs already set it
  (`scripts/conformance-test.sh:128, 138, 144`).
