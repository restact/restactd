# ADR-0118 board: final votes (2026-10-17)

Facilitator's tally of the final round. Round 2 was the last round, so these votes are final. The
facilitator does not vote and takes no position.

Sources: `debate/round2-ballot.md` (ballot), the six round-2 papers and, for amendments that passed
in round 1 and were not re-balloted, `debate/r1-tally.md` §2. Citations of the form
`architect-r2:N` mean `debate/architect-r2.md` line N, and the same pattern applies to the other
papers (`engineer-r2`, `ai-r2`, `restact-r2`, `dx-r2`, `security-r2`, and `-r1` for round 1).

## Legend and rules applied

- **Members.** Ar = Architect, En = Engineer, AI = AI Expert, RA = REST:ACT Expert, DX = DX Expert,
  Se = Security Expert.
- **Codes.** A = approve. AwC = approve-with-conditions. O = object. Ab = abstain. For a
  multi-option line, the cell shows the option chosen. "(lt)" means the member weighed the vote
  lightly. "(conc.)" means the member conceded to that option in round 2.
- **Threshold.** An item or motion passes with 4 or more of 6.
- **AwC.** An AwC counts as approve only if every one of its conditions is a ballot item or
  amendment that itself passes. Otherwise it counts as an objection. An alternative condition is
  met if one of its branches passes. A condition that depends on a ruling from Chris is marked
  **pending Chris**, and both branches are shown.
- **Multi-option items.** The option with 4 or more votes wins. If no option reaches 4, the item
  fails as proposed. The split is then recorded, together with the nearest variant that could pass.
- **Refinements.** A member may refine only their own amendment. The winning option carries its
  author's latest refinement. The round-2 papers were written in parallel, so each round-2
  refinement was voted on in its exact wording by its author alone. Every other member's vote was
  cast on the ballot's wording, which is the earlier wording. §2 lists these cases.

## 1. Ballot B1–B29 (final)

| B | Item | Ar | En | AI | RA | DX | Se | Outcome |
|---|---|---|---|---|---|---|---|---|
| B1 | Invariant wording: B1-A (arch-r1-1) or B1-B (ra-r1-1) | B, cond. B24 (met) | B (because B4-B passed) | B | A, as merged in A-ra-r2-1 | A, with Se's qualifier and DX's lead | A, with RA's qualifier (lt) | **Fails, 3–3.** Neither option reaches 4. See §5. |
| B2 | Creation predicate: B2-A explicit `creates` or B2-B `was_created` | A | A (conc.) | A | A (lt) | A (lt) | A | **B2-A, 6–0.** Carries A-ar-r2-1. |
| B3(a) | Walk bound in phase 1 | yes | yes | yes | yes | yes (conc.) | yes | **B3a-yes, 6–0** |
| B3(b) | Caller-visible form at the bound | 1 | 1 (conc.) | 1 | 1 (conc.; withdrew ra-r1-6(i)) | 1 (conc.; B3b-2 acceptable) | 1 (B3b-2 acceptable) | **B3b-1 (Form 1), 6–0.** All B3b-3 variants were withdrawn or conceded. |
| B4 | Nearest-ancestor admission: B4-A now, or B4-B to M12 | B (conc.) | B (lt) | B | B | B | A, with B23 as A-se-r2-1; accepts B4-B as "the safe fallback" (security-r2:164) | **B4-B, 5–1** |
| B5 | One refusal detail text | C (lt) | C; pre-approves DX's Form-1 copy | C, or A-ai-r2-1 under B3b-1; DX owns the final copy | C, under B3b-1's constraint | C, as A-dx-r2-1 | C, cond. non-asserting first clause (A-se-r2-3) | **B5-C, 6–0.** Carries A-dx-r2-1. AI's and Se's lines: see §6. |
| B6 | Token where the guard is skipped | B | B (conc.) | B | B | B | B | **B6-B, 6–0** |
| B7(a) | Audit run modes | 1 | 1 | 1 (lt) | 2 (lt) | 1 (conc.) | 2 (lt) | **B7a-1 (`=only` alone), 4–2** |
| B7(b) | Variable name | 1 (conc.) | 1 (lt) | 1 (lt) | 2 (lt) | 1 | 1 (lt) | **B7b-1 `RESTACT_ANCESTRY_AUDIT`, 5–1** |
| B8 | arch-12 as a review input, not an M10 condition | A | A | A | A | A (lt) | A (conc.) | **B8-A, 6–0** |
| B9-text | Merged Downstream text | A | A | A | A | A | A, with B22 as refined and the fact-check citations | **Passes, 6–0** |
| B9(a) | Flow 6 | B | B | B, as A-ai-r2-2 | B (conc.) | B | B | **Variant B, 6–0.** Carries A-ai-r2-2. |
| B9(b) | Reorder's squat window | B | B | B, as A-ai-r2-3 | B (conc.) | B, with flag-4 citations | B | **Variant B, 6–0.** Carries A-ai-r2-3. |
| B10 | arch-r1-3 ((f) is Chris's, C2) | A | A | A | A | A | A | **6–0** |
| B11 | arch-r1-11, M12-issue half | A, as A-ar-r2-3 | A | A | A | A | A | **6–0.** Carries A-ar-r2-3. |
| B12 | eng-r1-7 (merged into B9) | A | A | A | A | A | A | **6–0** |
| B13 | eng-r1-8 | A | A | A | A | A | A | **6–0** |
| B14 | ai-r1-1 (merged into B9) | A | A | A | A | A | A | **6–0** |
| B15 | ai-r1-9, D8 parity cell | A | A | A | A | A | A | **6–0** |
| B16 | ra-r1-6(h), the "resubmitting unchanged" SHOULD | A | A | A | A | A | A | **6–0** |
| B17 | ra-r1-7, cascade draft text (C1) | A | A | A | A | A | A | **6–0**, pending Chris (C1) |
| B18 | ra-r1-10, the M12 issue | A | A | A | A | A | A | **6–0** |
| B19 | dx-r1-4 (merged into B9) | A | A | A | A | A | A | **6–0** |
| B20 | dx-r1-5, operator-log line | A | A | A | A | A, as A-dx-r2-2 | A | **6–0.** Carries A-dx-r2-2. |
| B21 | dx-r1-8, step-0 canary | A | A | A | A | A | A | **6–0** |
| B22 | sec-r1-6, the stackumi security note | A | A | A | A | A | A, as A-se-r2-4 | **6–0.** Carries A-se-r2-4. |
| B23 | sec-r1-7, conditions on any admission | A (as M12 input) | A (only if B4-A) | A (only if B4-A) | A | A (only if B4-A) | A, as A-se-r2-1 | **6–0, but inoperative in phase 1:** it applies only under B4-A, and B4-B won. It goes to the M12 issue as a design input (B18(iii)). |
| B24 | arch-r1-8, residual H7b | A | A | A | A | A | AwC(B25): met | **6–0** |
| B25 | sec-r1-5, the H7b sentence | A | A | A | A | A | A | **6–0** |
| B26 | Delete-time refusal if Chris declines C1 | A | A | **O** | A (fallback only) | A (fallback only) | A, as corrected (A-se-r2-5) | **5–1.** Carries A-se-r2-5. Applies only if Chris declines C1. See §3. |
| B27 | Operator signal required on the reference host | A | A | A | A | A | A | **6–0** |
| B28 | AI's M7 condition | A (reduces to sec-r1-1) | A (tally's reading) | **restated:** the condition is B17, and the dispatch-time fallback is withdrawn (ai-r2:178-190, :262) | A | A | A | **Resolved.** AI's M7 condition is B17. No objection was raised. |
| B29 | ra-r1-2, predecessor votes | confirm | A (replaces the abstention) | confirm | A (author) | confirm | A | **6–0** |

## 2. Round-2 refinements, withdrawals and corrections

### 2.1 Refinements carried by a passing line

Every refinement below is its author's own. Only the author voted on its exact text. The other
members voted on the ballot's wording.

| Refinement | Author | Refines | Defined at | Line it rides on | Earlier-wording votes |
|---|---|---|---|---|---|
| A-ar-r2-1 | Ar | arch-r1-2 | architect-r2:56-66 | B2-A | En, AI, RA, DX, Se voted B2-A on the arch-r1-2 wording |
| A-ar-r2-2 | Ar | arch-r1-4 | architect-r2:96-108 | arch-r1-4 (passed in r1 on predecessor votes; the bound itself is settled by B3a-yes) | not re-balloted; consistent with B3a-yes, B3b-1 and B4-B |
| A-ar-r2-3 | Ar | arch-r1-11, M12 half | architect-r2:265-273 | B11 | En, AI, RA, DX, Se voted on the ballot's B11 gist. AI, DX and Se asked for both consent models to be recorded, which the refinement does |
| A-ar-r2-4 | Ar | arch-r1-9 | architect-r2:170-175 | arch-r1-9 (r1, 6 on predecessor votes); B7a-1 | consistent with B7a-1 and B7b-1 |
| A-eng-r2-1 | En | eng-r1-3 | engineer-r2:114-128 | B3a-yes + B3b-1 | Its log-line example is superseded by A-dx-r2-2 (B20). A-eng-r2-1 itself says the line is "in A-dx-expert-r1-5's format" |
| A-eng-r2-3 | En | eng-r1-6 | engineer-r2:206-212 | eng-r1-6 (r1); B7a-1 | consistent with A-ar-r2-4 and A-dx-r2-3 |
| A-eng-r2-4 | En | eng-r1-9 test cells | engineer-r2:270-277 | eng-r1-9 (r1, 6 on predecessor votes); B27 | the other five voted B27 on the ballot's wording |
| A-ai-r2-2 | AI | ai-r1-1 flow-6 row | ai-r2:127-139 | B9(a) Variant B (whose source is ai-r1-1) | Ar, En, RA, DX, Se voted Variant B as written |
| A-ai-r2-3 | AI | ai-r1-1 `requireOwned` bullet | ai-r2:162-174 | B9(b) Variant B | Ar, En, RA, DX, Se voted Variant B as written. DX, RA and Se asked for the corrected citations, which the refinement applies |
| A-ra-r2-1 | RA | ra-r1-1 | restact-r2:40-52 | B1. **B1 failed**, so this rides on nothing. It is the nearest passable variant (§5) | only RA voted on this text |
| A-dx-r2-1 | DX | dx-r1-1 | dx-r2:143-164 | B5-C; it also carries B16's sentence word for word | Ar, RA voted B5-C with DX owning the copy. En pre-approved DX's Form-1 copy (engineer-r2:154-155). For AI and Se, see §6 |
| A-dx-r2-2 | DX | dx-r1-5 | dx-r2:179-189 | B20 | the other five voted B20 on the ballot's wording |
| A-dx-r2-3 | DX | dx-r1-3 | dx-r2:240-257 | dx-r1-3 (r1); B7a-1 and B7b-1 | not re-balloted. DX's own M11 condition |
| A-se-r2-1 | Se | sec-r1-7 (drops (a)) | security-r2:166-175 | B23, which is inoperative under B4-B | an M12 design input |
| A-se-r2-2 | Se | sec-r1-2 | security-r2:55-66 | sec-r1-2 (r1, 6); M3 | Se's own M3 condition. En, AI and DX stated the same SQL fact in their M3 lines |
| A-se-r2-4 | Se | sec-r1-6, last bullet | security-r2:263-276 | B22 | the other five voted B22 on the ballot's wording |
| A-se-r2-5 | Se | sec-r1-1(a)'s fallback | security-r2:297-307 | B26 | Ar, En, RA and DX approved the earlier wording. AI objected to it (§3) |

### 2.2 Refinements superseded (no passing line carries them)

- **A-eng-r2-2** (engineer-r2:145-156), En's Form-1 detail. En states: "If the DX Expert's round-2
  paper offers a Form-1 refinement of B5-C, that text replaces mine, and I approve it now." DX's
  paper does offer one (A-dx-r2-1).
- **A-ai-r2-1** (ai-r2:94-105), AI's Form-1 detail. It is "the DX Expert owns the final copy" text.
- **A-se-r2-3** (security-r2:115-125), Se's Form-1 example. It says: "The DX Expert keeps the final
  copy, within the constraint that the text asserts no existence and is one text for both causes."

### 2.3 Withdrawals on the record

| Withdrawn | By | Where | Effect |
|---|---|---|---|
| arch-r1-1 (the B1-A text) | Ar | architect-r2:29-30 | B1-A's author withdrew its text. RA, DX and Se still voted B1-A, each with modifiers |
| arch-r1-5 (D3 PG SQL, plain `ORDER BY`) | Ar | architect-r2:114-122 | Ar's M3 condition "arch-r1-5" maps to eng-r1-1. Se's "equivalent" claim falls with it |
| ra-r1-6(i) ("MUST NOT use `ancestor-claim`" at the bound) | RA | restact-r2:92-93, :236 | replaced by Se's Form-1 draft sentence (C5) |
| dx-r1-6 (no cap in phase 1) | DX | dx-r2:10, :52 | DX votes B3a-yes |
| sec-r1-7(a) (D8-primary only) | Se | security-r2:145-147 | the conditions on the admission no longer wait for step 4b |
| The dispatch-time fallback in AI's M7 condition | AI | ai-r2:180-181 | B28 is resolved |
| The `=on` background mode in dx-r1-3 | DX | dx-r2:211-212 | consistent with B7a-1 |
| En's flow-6 sentence, retracted and corrected | En | engineer-r2:281-288 | En votes Variant B on B9(a) |
| B26 if the correction is ruled out of order (conditional) | Se | security-r2:313-315, :362 | **not triggered.** The correction is to Se's own amendment, so it is in order (§3) |

## 3. B26 and the AI Expert's objection

- **AI's objection** (ai-r2:248-257) was made against the ballot's wording, which refused the
  delete only over definitions "owned by someone other than the deleter". AI named the repair as
  "refuse while any definition is anchored at X, the deleter's own included", and said "the repair
  is the author's to make".
- **A-se-r2-5** (security-r2:297-307) is that repair, made by B26's author:
  - the delete is refused "while any non-native definition is anchored at X
    (`registry::concrete_ancestor(route) == X`), whoever owns it";
  - the deleter removes its own definitions first.

  It excludes definitions that ADR-0030's exact-path cascade already removes. Those die with X,
  so the exclusion does not reopen AI's case of `X/{id}:…` patterns.
- **The correction is in order.** B26's only source is sec-r1-1(a)'s fallback, which is Se's own
  amendment. Se's conditional withdrawal of B26 (security-r2:313-315) therefore does not apply.
- **The count stays 5–1.** AI wrote in parallel and did not vote on A-se-r2-5. Votes are final,
  and AI's recorded vote is O. B26 passes either way.
- **AI's M7 vote is unaffected by B26.** Its only condition is B17 (ai-r2:190, :279-280), which
  takes effect only if Chris approves C1.

## 4. Motions M1–M12 and M-final

### 4.1 Vote table (counted)

| M | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|
| M1 guard rule | AwC: met | AwC: met | AwC: met, except "B1 either option" (see 4.2) | AwC: **fails** (B1) → O | AwC: met | AwC: met | **4–2 strict**; 5–1 if AI's B1 phrase is a note | **Passes** |
| M2 scope | A | A | A | A | A | A | 6–0 | **Passes** |
| M3 probe | AwC: met | AwC: met | AwC: met | AwC: met | AwC: met | AwC: met | 6–0 | **Passes** |
| M4 refusal | AwC: met | AwC: met | AwC: met | AwC: met | AwC: met | AwC: met (see §6) | 6–0 | **Passes** |
| M5 discovery, off-switch | AwC: met | A | A | AwC: met | A | AwC: met | 6–0 | **Passes** |
| M6 operator exemption | A | AwC: met | A | A | A | AwC: met | 6–0 | **Passes** |
| M7 no dispatch-time consent | AwC: pending Chris, met on both branches | AwC: pending Chris, met on both | AwC: **pending Chris**: met if C1 is approved, O if declined | AwC: pending Chris, met on both | AwC: pending Chris, met on both | AwC: pending Chris, met on both | **6–0 if C1 is approved; 5–1 if declined** | **Passes on both branches** |
| M8 precedence | AwC: met | A | AwC: met | AwC: met | A | AwC: met | 6–0 | **Passes** |
| M9 shadowing | A | A | A | A | A | A | 6–0 | **Passes** |
| M10 sealing deferred | AwC: met | A | A | A | A (lt) | A | 6–0 | **Passes** |
| M11 migration | A | A | A | A | AwC: met | A | 6–0 | **Passes** |
| M12 out of scope | AwC: met | A | A | AwC: met | A | AwC: met | 6–0 | **Passes** |
| M-final adopt as amended | AwC: met (C1 pending, both branches) | AwC: met | AwC: met | AwC: **fails** (B1, via "the M1–M12 conditions") → O; other parts pending Chris | AwC: met (C1 pending, both branches) | AwC: met (C1 pending, both branches) | **5–1 strict** | **Passes** |

### 4.2 Each condition and its status

- **M1**
  - **Ar** (architect-r2:281). B2-A passes; B10 passes; B24 passes. **Met.**
  - **En** (engineer-r2:346). B9-text with B9(b) Variant B passes; B13 passes. **Met.**
  - **AI** (ai-r2:268-269). B2, B9 and B14 pass. The line continues: "B1 either option. sec-r1-1,
    sec-6 and dx-r1-9 already pass."
    - Read as a condition, "B1 either option" is unmet, because neither B1 option reached 4, and
      AI counts as O.
    - Read as a statement that AI is indifferent between B1's options, it imposes nothing.
    - The strict count above uses the first reading. See §6.
  - **RA** (restact-r2:269-270). "B1 as merged in A-restact-expert-r2-1 … **fails**." B9-text with
    B9(b) Variant B passes; B29 passes; B23 is not applicable. **Counts as O.**
  - **DX** (dx-r2:366). B9-text with B19 passes. **Met.**
  - **Se** (security-r2:369-370). B9 text passes; B22 as refined passes; B23 is not applicable
    (B4-B). **Met.**
- **M2.** All six approve without conditions.
- **M3**
  - **Ar.** B3a-yes passes; B3(b) Form 1 passes. **Met.**
  - **En.** B3a-yes and B3b-1 pass. His SQL note (eng-r1-1's `USING ~<~` form) is met by
    A-se-r2-2. **Met.**
  - **AI.** B3a-yes and B3b-1 pass ("never B3b-3"). **Met.**
  - **RA.** If B3a-yes, then B3b-1 or B3b-2: B3b-1 passes. **Met.**
  - **DX.** B3a-yes and B3b-1 pass. **Met.**
  - **Se.** B3a-yes passes; B3b-1 passes; sec-r1-2 as refined by A-se-r2-2 passes. **Met.**
- **M4**
  - **Ar.** B3(b) is Form 1. **Met.**
  - **En.** B5 resolves to one text that meets B3(b): B5-C carrying A-dx-r2-1. **Met.**
  - **AI.** B5 (B5-C, or A-ai-r2-1 under B3b-1) is met by B5-C; B16 passes. **Met.**
  - **RA.** B16 passes; B5 under B3b-1's constraint: A-dx-r2-1 asserts no existence. **Met.**
  - **DX.** B5 is A-dx-r2-1 under B3b-1; B20 is A-dx-r2-2. **Met.**
  - **Se.** B3b-1 passes; B20 passes; B5 "adapted per A-se-r2-3". **Read as met** (§6).
- **M5.** Ar, RA and Se all condition on B6-B, which passes: **met.** En, AI and DX approve. AI and
  DX state that B6-B is a preference, not a condition. The draft clause that B6-B adds is Chris's
  (C5).
- **M6.** En and Se condition on B27, which passes: **met.** The other four approve.
- **M7.** C1 is Chris's ruling.
  - **Ar** (architect-r2:288). B10; B17, or B26 if Chris declines C1.
    - C1 approved: B10 and B17 are met.
    - C1 declined: B10 and B26 are met.
    - **Met on both branches.**
  - **En** (engineer-r2:356). B13; B26 if Chris declines C1. **Met on both branches.**
  - **AI** (ai-r2:279-280). B17 only: "If Chris declines C1, this condition is unmet, and my dissent
    applies."
    - C1 approved: **met.**
    - C1 declined: **O.**
  - **RA** (restact-r2:277). B17; B26 if Chris declines C1. **Met on both branches.**
  - **DX** (dx-r2:377). B17, or B26 if Chris declines C1. **Met on both branches.**
  - **Se** (security-r2:380-383). B17 if C1 is approved, or B26 as corrected if it is declined.
    The correction is in order (§3). **Met on both branches.**
- **M8.** Ar, AI, RA and Se condition on B15, which passes: **met.** En and DX approve.
- **M9.** All six approve.
- **M10.** Ar's condition, B8-A, passes: **met.** Se: "My arch-12 condition is met by B8-A."
- **M11.** DX's condition is A-dx-r2-3 with its name following B7(b) (B7b-1). It is consistent
  with B7a-1 and B7b-1, both of which pass, and no member contested it. **Met.**
- **M12.** Ar's B11 and B18 pass; RA's B18 passes; Se's B18 and B11 pass. **Met.**
- **M-final**
  - **Ar** (architect-r2:294-295). B2-A; B3a-yes with Form 1 or 2; B6-B; B10; B17, or B26 if C1
    is declined. **Met on both C1 branches.**
  - **En** (engineer-r2:362-363). B3a-yes; B3b-1 or B3b-2; B5 as one text meeting B3(b); B9-text;
    B13; B27. **Met.**
  - **AI** (ai-r2:286-293). B3, B5, B9, B15. **Met.** AI states that B17 "is not a condition of
    M-final".
  - **RA** (restact-r2:283-285). Four conditions:
    - "the M1–M12 conditions above". These include B1 as A-ra-r2-1, which **fails**;
    - "Chris rules on C1", which is **pending Chris**;
    - "Chris approves the C5 text, and the specs PR merges with or after the phase-1 host change",
      which is **pending Chris**;
    - "D10 is not accepted by this adoption (M10)", which is **met**.

    **Counts as O.**
  - **DX** (dx-r2:383-388). B3a-yes with Form 1 or 2; B5 and B20 as in M4; B9-text with B19; B21;
    B17, or B26 per C1. **Met on both C1 branches.**
  - **Se** (security-r2:390-398). B3a-yes; B3b-1 or B3b-2; B17 or B26 as corrected, per C1; B23 is
    not applicable; A-se-r2-2. **Met on both C1 branches.**

### 4.3 Per-motion outcomes

All thirteen motions carry. The strict counts are:
- M1: 4–2 (or 5–1);
- M2 to M6, and M8 to M12: 6–0 each;
- M7: 6–0, or 5–1 if Chris declines C1;
- M-final: 5–1.

## 5. B1: the split and the nearest passable variant

- **Split, 3–3.**
  - B1-B: Ar (cond. B24), En and AI.
  - B1-A: RA (as A-ra-r2-1), DX (with Se's qualifier and his own lead) and Se (with RA's qualifier,
    "never grows").
- **Crossing.**
  - B1-A's author withdrew arch-r1-1 and voted B1-B (architect-r2:29-30).
  - B1-B's author rewrote ra-r1-1 into B1-A's framing and voted B1-A (restact-r2:36-52).
  - The authors crossed sides.
- **Nearest passable variant: A-ra-r2-1** (restact-r2:40-52). Only RA voted on its text. On the
  record:
  - **Se's** modifiers are in it: "on a direct request", and "grows" instead of "changes".
  - **AI's** objection to B1-A is that the definition clause is false under `implicit`
    (ai-r2:198-201). The variant scopes that clause to coupled modes.
  - **DX's** objection is the "fixed at birth" heading (dx-r2:291-299). The variant drops it, but
    it keeps DX's lead only as a summary, and only under B4-B. DX's vote asked for that lead to be
    the bold lead.
  - **Ar's** condition is that H7b is named as the invariant's one exception (B24). The variant
    does not name H7b.
  - **Ar** also notes that the sentence "Deletion and reown never leave a definition holding
    authority its anchor no longer grants" is false if Chris declines C2 (architect-r2:26-29). The
    variant keeps that sentence.
  - **Ar and AI** both note that B1-B's second clause omits the operator (architect-r2:32-35;
    ai-r2:203-204). The variant includes the operator.
  - **En** objected to B1-A's "fixed when the object is created" (engineer-r2:299). The variant
    does not contain it.
- **Disposition.** Votes are final, so the text goes to Chris as **C9**. Until he rules, D1's
  invariant (0118:81-85) keeps its proposed wording.

## 6. Votes that could not be determined unambiguously

1. **AI on M1.** "B1 either option" (ai-r2:268) can be read as a condition, which is unmet, or as
   indifference between B1's options. It changes M1 from 5–1 to 4–2. M1 passes on either reading.
2. **AI on B5 and M4.**
   - AI's B5 line reads "B5-C, or A-ai-expert-r2-1 if B3b-1 passes". B3b-1 passed, so the line
     names AI's own Form-1 text. That text "refines A-ai-expert-r1-2" (B5-B's source) onto B5-C's
     wording, and says "the DX Expert owns the final copy".
   - She is counted for B5-C. B5-C has 5 without her.
   - Her M4 condition is an alternative ("B5-C, or …"), so B5-C passing meets it.
3. **Se on B5 and M4.**
   - The condition is "its first clause is the non-asserting one in A-security-expert-r2-3".
   - DX's carried first clause ("objects or verb definitions at or below it might belong to another
     principal") is worded differently, but it asserts no existence and is one text for both
     causes. A-se-r2-3 sets exactly those two constraints and leaves DX the final copy.
   - It is read as met. If it is not, M4 is 5–1 and still passes.
4. **Votes cast on earlier wordings** (§2.1). These cover B2, B5, B9(a), B9(b), B11, B20, B22 and
   B26. Each refinement is its author's own and narrows or clarifies rather than reversing. No
   member's vote is reversed by the carried text, except possibly AI's B26 objection, which the
   correction answers in the terms she gave (§3).
5. **B28** was restated rather than confirmed. AI withdrew the dispatch-time fallback and named
   B17 as her M7 condition, so the tally's reading ("reduces to sec-r1-1") is narrowed to B17.
6. **RA's M-final** also depends on Chris (C1 and C5). It would remain pending even if C9 resolved
   B1 in A-ra-r2-1's favour.

## 7. Consensus determination

- **Consensus requires zero sustained objections. There are sustained objections:**
  - RA on M1 and on M-final, through the failed B1 condition;
  - AI on M1, under the strict reading.
- **Contingent on Chris:**
  - AI on M7, only if Chris declines C1;
  - RA's M-final parts on C1 and C5.
- **Result. No consensus on the strict count, though every motion carries.**
- **If Chris adopts A-ra-r2-1 as C9:**
  - RA's B1 condition and AI's "either option" are both met, and M1 and M-final go to 6–0 (RA's
    C1 and C5 parts stay pending);
  - the only open objection is then AI's on M7 if C1 is declined;
  - the result would be consensus if C1 is approved, and consensus with AI's dissent if it is
    declined.
