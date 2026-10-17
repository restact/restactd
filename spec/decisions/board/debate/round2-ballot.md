# ADR-0118 board — round-2 ballot

The facilitator's ballot, drafted from `r1-tally.md`. It takes no position. Options appear in no
order of preference. Ids, member abbreviations (Ar, En, AI, RA, DX, Se) and citations follow the
tally: `architect-r1:N` is `debate/architect-r1.md` line N, and `positions/<member>.md:N` is a
phase-1 paper.

**How to vote.** Every member votes on every line from B1 to B27, whether or not they are a party
to it.
- **B1–B9 (contested).** Pick one option for each question or sub-question, or abstain. You may
  attach a condition.
- **B10–B27.** Approve, object (with a one-line reason), or abstain.
- **B28–B29.** The named members confirm or restate. Anyone may object.
- **C1–C8.** Chris rules. Members may add a one-line recommendation but do not vote.

---

## 1. Contested items (tally §4.1)

### B1. The invariant's wording (tally item 1)

**Question.** Which text becomes D1's invariant?
- **B1-A.** "Ancestor authority is fixed at birth": the set of principals with ancestor authority
  over an object changes only by its owner or an operator act. arch-r1-1 (architect-r1:326-337).
- **B1-B.** "Once an object exists, a new ancestor of it may be created only by that object's owner,
  or by the operator on a direct request". ra-r1-1 (restact-r1:320-327).
- **Modifiers proposed.** Se asks for B1-A to keep B1-B's "on a direct request" qualifier
  (security-r1:235). DX asks for ra-5's first clause to serve as the plain-language summary
  (dx-r1:127-128).

**Parties.** Ar (A) and RA (B).
**On record.** En, AI and DX voted for arch-1, the predecessor of B1-A (engineer-r1:160-161;
ai-r1:236; dx-r1:127-128). Se accepts either and prefers A (security-r1:230-235).
**Notes (tally).** (a) En, AI, DX and RA called ra-5's "fixed at its birth" false or too strong
(engineer-r1:155-156; ai-r1:227-228; dx-r1:124-125; restact-r1:75-76). B1-A's heading says "fixed
at birth", and none of the four has voted on arch-r1-1's own text. (b) arch-r1-1's rationale
(architect-r1:207) rests on the admission that RA withdrew (restact-r1:66-68), which is B4.

### B2. The creation-predicate mechanism (tally item 2)

**Question.** Does each creating site pass an explicit `creates: bool` to the guard, or does the
guard use the one `was_created` predicate that stamps `$owner`?
- **B2-A.** An explicit `creates: bool` from each site, defined as "no stored state before this
  write". arch-r1-2 (architect-r1:339-348).
- **B2-B.** The stamping predicate `was_created`, with no second per-site source. arch-2
  (positions/architect.md:295-297), as the Engineer reads it (engineer-r1:198-205: a per-site bool
  "is a second source of truth that can drift from the stamping predicate").

**Parties.** Ar (A) and En (B). The question is whether B2-A meets En's M1 condition, "A-architect-2".
**On record.** AI (ai-r1:255-256), RA (restact-r1:105-106), DX (dx-r1:151-152) and Se
(security-r1:267) accept the bool.
**Common to both.** "An update to an existing ownerless object is never refused", with eng-3's
test cell.

### B3. The walk bound, and what the caller sees at it (tally item 3)

**Question.** (a) Does phase 1 bound the probe's walk fail-closed, and (b) if it does, what does the
caller observe when the bound is reached?

**(a) A bound in phase 1?**
- **B3a-yes.** A walk bound K (a host constant of 10,000, validated by the bench) that refuses
  fail-closed. sec-r1-3(c) (security-r1:481-498); arch-r1-4, which puts the bound in the Store
  contract (architect-r1:363-380); eng-r1-3 (engineer-r1:536-543).
- **B3a-no.** No cap in phase 1: count the visited rows and bench first. dx-r1-6
  (dx-r1:435-436), after eng-9 (positions/engineer.md:400-404, which its author has since replaced
  with eng-r1-3).

**(b) The caller-visible form at the bound** (only if B3a-yes):
- **B3b-1, Form 1.** The refusal at the bound is identical to a found claim: the same status,
  `restact_code` and detail. The one detail does not assert that a foreign object exists. The
  draft takes Se's sentence in place of ra-r1-6(i). sec-r1-3(c) Form 1 (security-r1:485-491).
- **B3b-2, Form 2.** The bound is decided on P's own descendants only, counted without reference
  to other principals' rows. A distinct code and detail are then allowed, and ra-r1-6(i) stands
  as written. On PG it needs the `((attrs->>'$owner'), object_path text_pattern_ops)` index.
  sec-r1-3(c) Form 2 (security-r1:492-496).
- **B3b-3.** A distinct refusal over the mixed walk. The variants as written:
  - eng-r1-3: 409 `ancestor-claim` with its own detail (engineer-r1:539-540);
  - ai-r1-2's exhaustion variant: the same code and status, with a different first sentence
    (ai-r1:418-420);
  - dx-r1-6: the refusal does not reuse the `ancestor-claim` detail; the code is not stated
    (dx-r1:437-441);
  - ra-r1-6(i): the refusal "MUST NOT use `ancestor-claim`" (restact-r1:382-384).

  The variants differ on the code. AI requires the same code (ai-r1:124-125), and RA forbids it.

**Parties.** (a): Ar, En and Se (yes) against DX (no). (b): Se (Form 1 or Form 2 only) against En,
AI, RA and DX, each of whom wrote a B3b-3 variant. Se calls B3b-3 an oracle on other principals'
paths (security-r1:174-227, :497-498) and objects to dx-r1-6 (security-r1:698).
**On record.** AI prefers measuring first, weighs it lightly, and approved sec-3 including (c)
(ai-r1:123, :630). RA accepts either answer to (a), given ra-r1-6(i) (restact-r1:128-131). Ar
states no caller-visible form. ra-r1-6(i) holds "only with Form 2" (security-r1:675; compatible
with B3b-2 per security-r1:495-496).
**Effect.** B3 decides M3 (tally §3) and constrains B5.

### B4. The nearest-ancestor admission (tally item 4)

**Question.** Does phase 1 adopt the nearest-ancestor admission, or does it go to the M12 issue as
a design input?
- **B4-A.** Adopt it in phase 1: arch-r1-10 (architect-r1:429-436), with sec-r1-7's conditions
  (security-r1:547-556; ballot B23).
- **B4-B.** Leave it out of phase 1; the M12 issue records it as a design input. ra-r1-10(iii)
  (restact-r1:409-415; ballot B18).

**Parties.** Ar (A); RA (B); Se (A, but only with sec-r1-7; security-r1:86, :100).
**On record.** En abstains (engineer-r1:708). AI (ai-r1:67) and DX (dx-r1:570-572) approved ra-6's
version, weighed lightly, and deferred to Se.
**Depends on it.** dx-r1-1's alternate last sentence (dx-r1:362-363); arch-r1-4's "unless r1-10
admits" (architect-r1:369); B23; Se's M1 and M-final clause; one conditional sentence under flow 3
in `downstream-merged.md`. See tally fact-check flag 2: Ar says the argument holds under literal
count too (architect-r1:222-223), while Se gives a counterexample under literal-count-first ranking
(security-r1:92-95).

### B5. The refusal detail text (tally item 5)

**Question.** Which one detail text does every `ancestor-claim` refusal carry?

**It depends on B3.** If B3(b) picks Form 1, the one text must cover both a found claim and the
bound, and must not assert that a foreign object exists (security-r1:301-302, :486-487). Each text
below asserts it. Under any other B3 outcome, the bound's refusal (if there is one) follows B3, and
these texts stand as written.

The options, as written:
- **B5-A**, eng-r1-4 (engineer-r1:553-555):
  > cannot create 'X': objects owned by another principal already exist below it. This is not
  > retryable: create a different path, or ask the host operator to create 'X'.
- **B5-B**, ai-r1-2 (ai-r1:410-413):
  > cannot create '<X>': objects owned by another principal already exist below it, and no
  > principal may create an object above another principal's objects. This is not retryable: the
  > same request is refused until those objects are removed. Create the object at a different
  > path, or ask the host operator to create '<X>'.
- **B5-C**, dx-r1-1 (dx-r1:356-358):
  > cannot create 'X': objects owned by another principal already exist below it, and an object may
  > not be created above another principal's objects. This is not retryable. Create the object at a
  > different path, or ask the host operator to create 'X'.

  dx-r1-1 carries two variants of its own (dx-r1:359-363). One applies if sec-1(b) passes; the
  tally shows its successor, sec-r1-1(b), passing (pred). The other applies if an admission passes
  (B4).

**Parties.** En (A), AI (B) and DX (C).
**On record.** RA and Se say the DX Expert owns the copy (restact-r1:159; security-r1:301). Ar
weighs the wording lightly (architect-r1:471). Se's Form 1 constraint is above.

### B6. The token on a host with no authentication (tally item 6)

**Question.** Where the guard is skipped because no authentication is configured, is
`ancestor-creation-guard` still advertised?
- **B6-A.** Yes. Discovery advertises it from `coupled || inheritance`, with no draft change.
  eng-r1-2's discovery bullet (engineer-r1:533; rationale :218-220).
- **B6-B.** No. The token is never advertised where the guard is skipped, and the draft's scope
  sentence and REQUIRED clause gain "on a server with authentication configured". ra-r1-6(j)
  (restact-r1:384-386).

**Parties.** En (A); RA and Se (B; security-r1:313-314, Se's M5 condition).
**On record.** DX's posture line reads "off (no authentication configured)" but does not say
whether the token is advertised (dx-r1:375). Ar and AI are silent.
**Note.** The skip itself (eng-r1-2's `ancestry_guard` expression) passes on count, so only the
discovery bullet is in question. The draft text in B6-B is also Chris's (C5).

### B7. Audit run modes and the variable's name (tally item 7)

**Question.** (a) Does a background run after bind ship beside `=only`, and (b) is the variable
named `RESTACT_ANCESTRY_AUDIT` or `RESTACT_AUDIT_ANCESTRY`?

**(a) Run modes**
- **B7a-1.** `=only` alone; "There is no serve-and-audit mode". eng-r1-6 (engineer-r1:571-588,
  :585).
- **B7a-2.** `=only`, plus an optional background run after bind. dx-r1-3 calls it `=on`
  (dx-r1:388); arch-r1-9 calls it `=1` (architect-r1:424-425).

**(b) Name**
- **B7b-1.** `RESTACT_ANCESTRY_AUDIT`: eng-r1-6 (engineer-r1:573) and dx-r1-3 (dx-r1:383).
- **B7b-2.** `RESTACT_AUDIT_ANCESTRY`: arch-r1-9 (architect-r1:422).

**Parties.** (a): En (1) against DX and Ar (2). (b): Ar (2) against En and DX (1).
**On record.** RA (C11, weighed lightly): "Both run modes can coexist" (restact-r1:259-263). Se:
either route meets arch-r1-9's rule, and eng-r1-6's exit codes and dx-r1-3's name and line format
are "both fine" (security-r1:356-358). arch-r1-9 passes either way, because its route (ii) alone
meets it.
**Note.** The two B7a-2 texts give the background value different spellings (`=on` and `=1`).

### B8. Security's M10 condition naming arch-12 (tally item 8)

**Question.** Does recording arch-12 as a review input to the split D10 ADR meet Security's M10
condition?
- **B8-A.** Yes. arch-12 (positions/architect.md:342-348) becomes a review input to the split D10
  ADR and is not a condition on this ADR (architect-r1:318-319).
- **B8-B.** No. arch-12 stays an M10 condition on this ADR (security-r1:601).

**Parties.** Se, who holds the condition, and Ar, who withdrew it as one.
**On record.** En, AI, RA and Se approved arch-12 as a phase-2 input. DX abstained.

### B9. One Downstream text (tally item 9)

**Question.** Does the ADR take `downstream-merged.md` as its Downstream section, and which variant
does each of its two divergent sentences take?
- **B9-text.** Approve or object to the merged text. It merges ra-r1-3, eng-r1-7, dx-r1-4,
  ai-r1-1, the Downstream half of arch-r1-11, and sec-r1-6.
- **B9(a), flow 6.**
  - Variant A: "an unmitigated H3 on public, predictable names until M12 lands" (ra-r1-3,
    restact-r1:348).
  - Variant B: "No new capability: H2 already allows `ws/<name>` to be taken outright" (ai-r1-1,
    ai-r1:384; architect-r1:38-42; security-r1:78-79).
- **B9(b), the reorder's squat window.**
  - Variant A: stackumi needs a new check, in which the finisher refuses to promote when a ledger
    child is not owner-owned (ra-r1-3, restact-r1:340-342; :28-31).
  - Variant B: `requireOwned`/`createGuarded` already refuse a pre-planted child, except
    `wakes-dropped` (engineer-r1:113-115; security-r1:44-48; ai-r1:391-392; dx-r1:40-41).

**Parties.** (a): RA (A) against AI, Ar and Se (B). (b): RA (A) against En, Se, AI and DX (B).
**On record.** En's flow-6 sentence (engineer-r1:139-140) is ambiguous (tally flag 3), so En is not
counted on (a). The researcher is checking flags 3 and 4 (`fact-check-r1.md`, pending).

---

## 2. Under-voted amendments (tally §4.2): approve / object

No objection is on record against any of these. The order follows tally §4.2. "Votes so far" counts
only the author and Se.

| B | Amendment | Gist | Votes so far | Condition of |
|---|---|---|---|---|
| B10 | arch-r1-3 (architect-r1:350-361) | Refines sec-1: (c) the exemption excludes orphan definitions only; (f) a reown without `subtree` also moves definitions anchored at `path` (ADR-0111 amendment, C2); (g) one anchor function, `registry::concrete_ancestor`; strike the dispatch-time fallback. (c), (g) and the strike are already in sec-r1-1 (security-r1:435, :447-449), so the open part is (f) | Ar, Se | Ar M1/M7/M-final |
| B11 | arch-r1-11 (architect-r1:438-449) | Its Downstream half is merged into B9. Its M12-issue half: the triggers are flows 1, 2 and 6, and only a `create` grant from the owners already above may admit a new ancestor; a governed-creation `write` grant never does. Tally §6 notes a conflict with Se's out-of-motion consent primitive, a `create` grant from the descendants' owner (security-r1:560-568), and proposes recording both in the M12 issue | Ar; Se AwC(sec-r1-6) | Ar M12 |
| B12 | eng-r1-7 (engineer-r1:589-600) | stackumi Downstream: flows 1–6, sequencing, the regression cell. Fully merged into B9 | En; Se AwC(sec-r1-6) | En M1, M-final |
| B13 | eng-r1-8 (engineer-r1:601-612) | Implementation notes for sec-r1-1: (b) a registry walk that excludes natives and counts toward K; (a) `Registry::verbs_anchored_at(X)` as its own step after Chris; the runbook escape (reown `subtree: true`, then create X); an optional `operator_root_delete` extension; the F2 sequence on both backends | En, Se | En M1, M-final |
| B14 | ai-r1-1 (ai-r1:368-404) | A Consequences sentence on the parent-first order, plus a stackumi Downstream table. Fully merged into B9 (the sentence is a companion edit there) | AI; Se AwC(sec-r1-6) | AI M1 |
| B15 | ai-r1-9 (ai-r1:500-509) | D8 parity cell: a crossed same-level pair, deployed in both orders, names the same verb in-process, after `reload_all`, under process isolation, in discovery's `kind` and in `resolve_kind` | AI, Se | AI M8, Se M8 |
| B16 | ra-r1-6(h) (restact-r1:381) | Draft: "The refusal SHOULD state that resubmitting the request unchanged will not succeed." The draft text is Chris's (C5) | RA; Se AwC(sec-r1-3) | RA M4 |
| B17 | ra-r1-7 (restact-r1:387-392) | Draft text for sec-r1-1(a): a coupled `DELETE` also removes the definitions anchored at the deleted object. It records the ADR-0030 reversal for Chris (C1) | RA, Se | RA M7, Se M7 |
| B18 | ra-r1-10 (restact-r1:409-415) | The M12 issue is filed before acceptance, with (i) the `create` action, (ii) the flow-6 trigger, (iii) the withdrawn admission as a design input, and (iv) the creation-admission function as its plug-in point. (iii) crosses B4 | RA, Se | RA M12, Se M12 |
| B19 | dx-r1-4 (dx-r1:405-426) | Downstream content per flow for the `rev-bump-restact` checklist, and deletion of `0118:363`. Fully merged into B9 | DX; Se AwC(sec-r1-6) | DX M1 |
| B20 | dx-r1-5 (dx-r1:428-433) | One operator-log line per refusal with the prefix `ancestor-claim:`, fields escaped per ADR-0100 ruling 9, plus an `exempt create` line; a test pins both | DX, Se | DX M4 |
| B21 | dx-r1-8 (dx-r1:453-460) | Step 0's log-only prototype also runs stackumi's `e2e-m21-agent` and `smoke-m15-agents.sh`, and its would-refuse lines go into the Downstream section before the guard merges | DX, Se | DX M-final; DX's vote on eng-r1-10 |
| B22 | sec-r1-6 (security-r1:533-545) | A security note in the stackumi Downstream entry: current exposure, structural remedy, interim practice, keep `requireOwned`. Fully merged into B9 | Se | Se M1; Se's condition on ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1 and arch-r1-11 |
| B23 | sec-r1-7 (security-r1:547-556) | Conditions on any nearest-ancestor admission: D8-primary precedence only; foreign objects only, never over a foreign definition; typed ownership; keep the evaluate-first clause. It applies only if B4 adopts an admission | Se | Se M1/M-final (if an admission is adopted) |
| B24 | arch-r1-8 (architect-r1:411-414) | New residual H7b: a descendant committed between X's probe and X's commit ends up below X; phase 1 takes no ancestor intention lock | Ar; Se AwC(sec-r1-5) | none |
| B25 | sec-r1-5 (security-r1:529-531) | H7b sentence: "the window gives a creator nothing beyond H2, because creating X earlier, which D1 always allows, reaches the same state; no ancestor lock is taken" | Se | none |
| B26 | sec-r1-1(a)'s delete-time fallback (security-r1:442-443) | Added by the facilitator, since tally §3 (M7) and §4.3(a) record it but §4.2 does not. If Chris declines the ADR-0030 reversal (C1), a coupled `DELETE /v1/X` is refused (409) while any definition anchored at X is owned by someone other than the deleter. That is a draft change. It applies only if Chris declines C1 | Se | M7's outcome if Chris declines C1 |

## 3. From tally §4.3

| B | Line | Mechanics |
|---|---|---|
| B27 | On the reference host, the operator exemption also requires the explicit request signal (sec-r1-4, security-r1:518-519; eng-r1-9, engineer-r1:617-618). Both amendments pass (pred), so the signal is required unless a member objects. AI, DX, RA and Ar called it "recommended" | Approve / object, all six. En's vote line calls ai-r1-5 "recommended, not a condition" (engineer-r1:366, :719), while his own eng-r1-9 requires the header. En is asked to say which he holds |
| B28 | AI's M7 condition still names "its stated fallback, a dispatch-time anchoring check" (ai-r1:542). Se has dropped that fallback (security-r1:250-254, :393-395). The tally reads the condition as reducing to sec-r1-1 | AI confirms or restates |
| B29 | ra-r1-2 (restact-r1:329-336) passes on predecessor votes that were cast on ra-6 while it still had the admission clause (tally §2.4). The clause itself is now B4 | Ar, En, AI and DX each confirm their predecessor vote or withdraw it |

---

## 4. Chris items (tally §5)

**Chris rules on each of these. Members may add a one-line recommendation but do not vote.**

- **C1. ADR-0030 reversal.** sec-r1-1(a)'s coupled-DELETE cascade of anchored definitions, with
  ra-r1-7 as the draft text (B17). If he declines, Se's delete-time refusal (B26) is the
  replacement, and it is also a draft change.
- **C2. ADR-0111 amendment, arch-r1-3(f).** A reown without `subtree` also selects definitions
  anchored at `path`. If he declines, the reown response and `dryRun` list those definitions, and
  the remediation says `subtree: true` (security-r1:359-361).
- **C3. draft:1319-1320.** "inherits nothing of the old one's ownership or code", which F2
  falsifies. The amendment is in ra-r1-2 (restact-r1:335-336).
- **C4. D8 draft text.** Step 4b, and whether step 1a is D8 itself (eng-r1-5, engineer-r1:559-567),
  plus the restact-specs `concepts.md:91` correction (ra-r1-8, restact-r1:399-400).
- **C5. Draft and registry text.**
  - ra-r1-6 (a)–(j). Of these, (h) is B16, (i) waits on B3, and (j) waits on B6.
  - ra-r1-5's verb-tier sentence.
  - sec-r1-4's exemption restriction text.
  - The Security Considerations bullet, to be merged from ai-r1-6 and ra-r1-9.
  - D5's client sentence (ai-r1-7).
  - `verb-sealing` registered as `reserved`, if it is registered at all (ra-10).
  - The x-restact `featureToken` enum. The specs merge with or after the host change.
- **C6. X4.** The `discovery.rs:96` and `feature-tokens.md:57` divergence. RA and Se say to resolve
  it toward the registry (restact-r1:170-173; security-r1:310-311). En, AI and DX say to file it
  (engineer-r1:334; ai-r1:326; dx-r1:317).
- **C7. The operator signal.** Its name, and whether it is registered beside {{admin-reown}}
  (restact-r1:203-205), which would be a registry change.
- **C8. REOWN, not RESET, as the exemption source.** All six now name REOWN `sub:`-only. This needs
  confirmation only.

---

## 5. Per-member party map

A member is a **party** to a line where they hold a position that conflicts with another member's.
"On record" lists stated leanings that are weighed lightly, cast on a predecessor, or conditional.
**Every member votes on every line from B1 to B27 regardless.** No member is a party to B10–B26: no
objection to any of them is on record. The crossings with B4 (B18, B23) and the §6 note on B11 are
shown on those lines.

| Member | Party to | On record |
|---|---|---|
| Ar | B1, B2, B3(a), B4, B7(a), B7(b), B8, B9(a) | — |
| En | B2, B3(a), B3(b), B5, B6, B7(a), B7(b), B9(b) | B1 (voted arch-1); B27 (asked to reconcile) |
| AI | B3(b), B5, B9(a), B9(b) | B1 (voted arch-1); B3(a) (prefers measuring first, weighed lightly); B4 (approved ra-6, weighed lightly); B28 |
| RA | B1, B3(b), B4, B6, B9(a), B9(b) | B7(a) ("can coexist", weighed lightly) |
| DX | B3(a), B3(b), B5, B7(a), B7(b), B9(b) | B1 (voted arch-1); B4 (approved ra-6, weighed lightly) |
| Se | B3(a), B3(b), B4, B6, B8, B9(a), B9(b) | B1 (accepts either; prefers arch-r1-1 with RA's qualifier); B5 (the Form 1 constraint, via B3) |

The B29 confirmations fall to Ar, En, AI and DX.
