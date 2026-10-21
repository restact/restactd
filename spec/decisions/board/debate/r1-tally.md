# ADR-0118 board — debate round 1 tally

Non-voting tally for the facilitator. Sources: `debate/{architect,engineer,ai-expert,restact-expert,dx-expert,security-expert}-r1.md`
(cited as `architect-r1:N`, `engineer-r1:N`, `ai-r1:N`, `restact-r1:N`, `dx-r1:N`, `security-r1:N`), the
phase-1 `positions/*.md` (only to read a replaced amendment's text), `contested-points.md` and the research memos.

## Conventions

- **Ids.** `arch-N` = A-architect-N, `eng-N` = A-engineer-N, `ai-N` = A-ai-expert-N, `ra-N` = A-restact-expert-N,
  `dx-N` = A-dx-expert-N, `sec-N` = A-security-expert-N. `-r1-N` ids are round-1 amendments.
- **Members.** Ar = Architect, En = Engineer, AI = AI Expert, RA = REST:ACT Expert, DX = DX Expert, Se = Security Expert.
- **Votes.** A = approve, AwC(x) = approve-with-conditions naming x, O = object, Ab = abstain, `—` = no vote recorded.
- **Members wrote in parallel.** Only Security read the other r1 papers and voted on their r1 amendments. Everyone
  else voted on phase-1 ids only. So:
  - **(pred)** marks a vote cast on the predecessor that the author named as replaced by this r1 amendment. The vote is
    counted for the successor **only where the successor keeps the predecessor's substance**. Where the substance
    reversed (eng-9 → eng-r1-3), the vote is not carried, and the ledger says so.
  - A condition naming a replaced id is mapped to that id's successor (table in §3).
  - **under-voted** = an r1 amendment with no predecessor, so only its author and Security have voted (at most 2).
    No objection is on record against these. They are not "failed"; they need a round-2 vote.
- **Outcome labels.** *passes* = at least 4 approvals, no unanswered objection, and conditions met. *passes (pred)* = the
  same, counting (pred) votes. *contested* = an unanswered objection, or a crossing with another adopted-looking
  text (§4). *pending* = the outcome waits on a contested item or an under-voted condition.
- **Firm** (§3) = every condition of that member's motion vote is an amendment that passes now.

## 1. Motion votes (final r1)

No member objects to any motion. Every vote is approve-with-conditions except Ar and En on M9 (plain approve).
Lines: Ar `architect-r1:465-484`, En `engineer-r1:655-677`, AI `ai-r1:536-548`, RA `restact-r1:437-449`,
DX `dx-r1:483-499`, Se `security-r1:592-604`.

| M | Ar | En | AI | RA | DX | Se |
|---|---|---|---|---|---|---|
| M1 | arch-r1-1, arch-r1-2, sec-1 (as amended by arch-r1-3), sec-6 | arch-1, arch-2, sec-1 (a)–(e) without its dispatch-time fallback (with eng-r1-8), sec-6 with eng-r1-2, ra-9 as extended by eng-r1-7 | arch-1, eng-3, sec-1, sec-6, dx-7, ai-r1-1 | ra-r1-1, arch-2, eng-3, sec-1, sec-6, ra-r1-2, ra-r1-3 | arch-1, "arch-2 or eng-3", dx-r1-4, dx-r1-9 | sec-r1-1, "arch-r1-1 (or ra-r1-1)", arch-r1-2, sec-6, ra-r1-3, sec-r1-6, sec-r1-7 (if any nearest-ancestor admission is adopted) |
| M2 | arch-3, arch-r1-7, sec-4, eng-8 | arch-3, arch-4 with eng-r1-2, eng-8, sec-4 | arch-4 | arch-3, arch-4, eng-4 | arch-4, "arch-10 or eng-8" | arch-3, sec-4, arch-r1-7, eng-r1-2 |
| M3 | arch-r1-4, arch-r1-5, eng-1 (as amended by sec-6) | eng-r1-1, arch-8 with eng-2, sec-3 with eng-r1-3 | eng-1 (`~>=~`/`~<~` form), sec-3 (part (a)) | eng-1, eng-2, sec-3(a)(b) | eng-1, dx-r1-6 | sec-r1-2, sec-r1-3 |
| M4 | eng-6, dx-2 ("I weigh the detail wording lightly") | eng-r1-4 | ai-r1-2, ai-r1-3, dx-1, dx-2 | dx-1, dx-2, ra-r1-5, ra-r1-6(f)(h) | dx-1, dx-2, dx-r1-1, sec-4, dx-r1-5 | eng-r1-4, dx-r1-1, sec-4, sec-r1-3 (the bound's caller-visible form), ra-r1-5 |
| M5 | arch-5 (with eng-4/dx-4), eng-11, arch-14 | arch-5 (= eng-4 = dx-4), eng-11 | eng-4, ai-r1-7 | arch-5, ra-r1-4, ra-r1-6(a)(b)(c)(d)(g) | dx-r1-2, "eng-11 or ra-2" | arch-5, eng-r1-2, ra-r1-4, ra-r1-6 (g)(j) |
| M6 | arch-r1-6, eng-7 | eng-r1-9, sec-5 | sec-5, ai-r1-4 | sec-5, arch-6, eng-7(c)(d), ai-2 | sec-5, dx-6, ai-2 | sec-r1-4 |
| M7 | sec-1 (as amended by arch-r1-3) | sec-1 ("(a)–(d) close the orphan class at creation time") | sec-1 "(or its stated fallback, a dispatch-time anchoring check)" | sec-1(a)(d), ra-r1-7 | sec-1 | sec-r1-1, ra-r1-7 |
| M8 | eng-12, arch-11, ra-7, arch-r1-9 | eng-r1-5 | ai-r1-9 (eng-12 "recommended, not required") | eng-12, ra-r1-8, arch-11 | ra-7, arch-11 | eng-r1-5, arch-r1-9, arch-11, ra-r1-8, ai-r1-9 |
| M9 | approve | approve | ai-r1-6, ai-7 | ra-r1-9, ai-7 | "sec-8 or ai-6" | ai-r1-6, ra-r1-9, ai-7 |
| M10 | ra-10, eng-15 | eng-15 (or ra-10 or dx-10) | dx-10, eng-15 | ra-10 | ra-10 | ra-10, sec-9, arch-12 |
| M11 | arch-r1-9, sec-10 | eng-r1-6, sec-10 | sec-10 | sec-10 | dx-r1-3, sec-10 | sec-10, arch-r1-9 |
| M12 | ai-11 (with arch-r1-11's triggers) | ai-11 | ai-r1-8 | ra-r1-10 | ai-11 | ra-r1-10 |
| M-final | arch-r1-1–r1-7, r1-9; arch-3, arch-5; sec-1; eng-6; eng-12; ra-10 | eng-r1-1, -2, -4, -5, -7, -8, -9; sec-1 ((a)–(e), no fallback); arch-2, arch-3; eng-r1-10's sequencing | "the motion conditions above" | the M1–M12 conditions; Chris rules on ra-r1-7's reversal of ADR-0030; Chris approves the draft, registry and x-restact enum text, merging with or after the host change (ra-r1-6(b)); D10 not accepted | "the conditions above, plus dx-r1-7 and dx-r1-8" | sec-r1-1, sec-r1-2, sec-r1-3 (a)(c), sec-r1-4, arch-r1-7; sec-r1-7 if any nearest-ancestor admission is adopted |

## 2. Amendment ledger

Count column: unconditional approvals, then "+n cond" for AwC votes whose conditions are open. Columns Ar–Se
give each member's vote; "(pred)" as in Conventions.

### 2.1 Architect

| Id | Gist | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|---|
| arch-3 | One creation-admission function, explicit origin, after full write authz | A | A | A | A | A | A | 6 | passes |
| arch-5 | Token trigger keyed on resolved mode / inheritance | A | A | A | A | A | A | 6 | passes |
| arch-11 | (kept unchanged) | A | A | A | A | A | A | 6 | passes |
| arch-14 | "and"→"or" (duplicates ra-8(c)) | A | A | A | A | A | A | 6 | passes |
| arch-r1-1 | Invariant: "Ancestor authority is fixed at birth…" (replaces arch-1, claims to merge ra-5) | A | A (pred) | A (pred) | A (pred, "merged into r1-1") | A (pred) | A | 2 / 6 with pred | **contested** (§4 item 1) |
| arch-r1-2 | Creating write = no stored state; each site passes explicit `creates: bool` (replaces arch-2, merges eng-3) | A | A (pred) | A (pred) | A (pred) | A (pred) | A | 2 / 6 | passes (pred); crossover flagged (§4 item 2) |
| arch-r1-3 | Refines sec-1: (c) orphans only, (f) non-subtree reown moves anchored defs (ADR-0111, Chris), (g) one anchor fn, strike dispatch fallback | A | — | — | — | — | A | 2 | under-voted. (c), (g) and the strike are carried inside sec-r1-1 (security-r1:435, 447-449); (f) → Chris (§5) |
| arch-r1-4 | Store contract `probe_foreign_descendant(prefix, owner, bound)`, `BoundReached` fail-closed (replaces arch-8) | A | A (pred) | Ab (pred) | A (pred) | A (pred) | AwC(sec-r1-3) | 4 +1 cond | contract passes (pred); **the bound is new text** (arch-8 had none, positions/architect.md:327-330) → §4 item 3 |
| arch-r1-5 | PG SQL `~>=~`/`~<~` … `ORDER BY object_path LIMIT 1` (replaces arch-7) | A | AwC(eng-r1-1) (pred) | A (pred) | AwC(eng-1) (pred) | A (pred) | AwC(sec-r1-3) | 3 +2 cond met +1 open | passes (pred). SQL must be merged with eng-r1-1's (flag 1) |
| arch-r1-6 | M6 "direct" defined; edge boolean; no verb-frame exemption (replaces arch-6) | A | A (pred) | A (pred) | A (pred) | A (pred) | A | 6 | passes (pred) |
| arch-r1-7 | arch-4's worker switch + evidence (`process_exec.rs:297`) | A | A (pred) | A (pred) | A (pred) | A (pred) | A | 6 | passes (pred) |
| arch-r1-8 | New residual H7b (concurrent window) | A | — | — | — | — | AwC(sec-r1-5) | 1 +1 cond | under-voted; not a motion condition |
| arch-r1-9 | D11/D8 audit rule; two routes; "Both may ship" (replaces arch-13) | A | A (pred) | A (pred, weighed lightly) | A (pred) | A (pred) | A | 6 | passes (pred). Name differs from eng/dx (§4 item 7) |
| arch-r1-10 | Nearest-ancestor admission evaluation rule (revives ra-6's withdrawn clause) | A | Ab (on ra-6) | A (on ra-6, "weighed lightly") | author of ra-6 withdrew the clause | A (on ra-6, "DX lens only") | AwC(sec-r1-7) | 1 +1 cond (+2 on ra-6's text) | **contested** (§4 item 4) |
| arch-r1-11 | Downstream list + M12 issue triggers (flows 1, 2, 6) and consent requirement | A | — | — | — | — | AwC(sec-r1-6) | 1 +1 cond | under-voted (Ar's M12 condition) |

Withdrawn (Architect, architect-r1:316-321): arch-9 (folded into sec-1(a) and dx-7); arch-10 (superseded by
eng-8, ra-11 and sec-1(d)); arch-12 ("No longer a condition on this ADR. It is carried as a review input to the split
D10 ADR"). Replaced: arch-1, -2, -6, -7, -8, -13. arch-4 is unchanged and carried by arch-r1-7.

### 2.2 Engineer

| Id | Gist | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|---|
| eng-2 | Fs: delete the stale note; lock the merge or name the residual | A | A | Ab | A | A | A | 5 | passes |
| eng-4 | Token predicate (= arch-5 = dx-4) | A | A | A | A | A | A | 6 | passes |
| eng-8 | Auto-create rollback; #371 closed in the same PR | A | A | A | A | A | A | 6 | passes |
| eng-10 | Residual H7 | A | A | A | A | A | A | 6 | passes |
| eng-11 | Conformance check on an existing leg | A | A | A (weighed lightly) | AwC(ra-r1-4) | A | AwC(ra-r1-4) | 4 +2 cond met | passes |
| eng-15 | (standing) | A | A | A | A | A | A | 6 | passes |
| eng-r1-1 | Bounded PG SQL with `ORDER BY … USING ~<~ LIMIT $4`; plan-shape tests (revises eng-1) | AwC(sec-6) (pred) | A | A (pred) | A (pred) | A (pred) | AwC(sec-r1-3: "its exhaustion row is for the operator log only") | 4 +1 cond met +1 open | passes (pred); its `n = $4` exhaustion branch follows §4 item 3 |
| eng-r1-2 | `ancestry_guard = auth_configured && (coupled or inheritance)` on `AppState`, passed to workers; discovery advertises from coupled/inheritance (revises eng-5) | A (pred) | A | A (pred) | AwC(ra-r1-6(j)) (pred) | A (pred) | A | 5 +1 open | passes on count; **its discovery bullet crosses ra-r1-6(j)** (§4 item 6) |
| eng-r1-3 | Walk bound K = 10,000; exhaustion = 409 `ancestor-claim` "with its own detail" (revises eng-9) | AwC(arch-r1-4) (on eng-9) | A | A (on eng-9) | A (on eng-9) | A (on eng-9) | AwC(sec-r1-3: "replace "its own detail" with Form 1, or use Form 2") | 1 +1 open | pred votes **not carried**: eng-9 said "No cap in phase 1" (positions/engineer.md:404). **contested** (§4 item 3) |
| eng-r1-4 | D4 surfacing: `restact_status` arm, call-time pre-check, `warning:` line, one detail text (revises eng-6) | A (pred) | A | A (pred) | A (pred) | A (pred) | AwC(sec-r1-3) | 5 +1 open | **contested** on the detail text (§4 item 5) |
| eng-r1-5 | D8 sequencing: 1a = D8 if Chris approves, else deterministic tiebreak; overlap stays legal (revises eng-12) | A (pred) | A | A (pred) | A (pred) | A (pred) | AwC(sec-r1-7) | 5 +1 open | passes (pred) |
| eng-r1-6 | `RESTACT_ANCESTRY_AUDIT=only`, exit 0/3/1, three items, "no serve-and-audit mode" (replaces eng-13) | A (pred) | A | Ab (pred) | A (pred) | AwC(dx-r1-3) (pred) | A | 4 +1 open | passes on count; **crosses dx-r1-3** (§4 item 7) |
| eng-r1-7 | Downstream: stackumi section, flows 1–6 (extends ra-9) | — | A | — | — | — | AwC(sec-r1-6) | 1 +1 cond | under-voted (En's M1 condition) |
| eng-r1-8 | Implementation notes for sec-1 ((a) `verbs_anchored_at`, (b) registry walk, runbook escape) | — | A | — | — | — | A | 2 | under-voted (En's M1/M-final condition); cited by sec-r1-1(a)(b) |
| eng-r1-9 | M6 mechanism: REOWN `sub:`, origin enum, edge boolean, reference host "also requires" the explicit header (replaces eng-7) | A (pred) | A | A (pred) | A (pred) | A (pred, "(a) with REOWN") | A | 6 | passes (pred) |
| eng-r1-10 | Plan steps 0, 1a, 1b-i, 1b-ii, 1c, 1d (replaces eng-14) | A (pred) | A | A (pred, weighed lightly) | A (pred) | AwC(dx-r1-8) (pred) | A (weighed lightly) | 5 +1 open | passes (pred) |

Withdrawn (Engineer, engineer-r1:485): eng-3, "into A-architect-2/3. Its test cell carries over." Replaced: eng-1, -5,
-6, -7, -9, -12, -13, -14.

### 2.3 AI Expert

| Id | Gist | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|---|
| ai-7 | File S5 as an issue, cited in H5 | A | A | A | A | A | A | 6 | passes |
| ai-8 | Context row on `llm` spend (not a condition) | Ab | Ab | A | A | A | A | 4 | passes |
| ai-10 | Phase-2 constraint | A ("as input to the split ADR") | A | A | A | Ab | A | 5 | passes, as a phase-2 constraint |
| ai-r1-1 | Consequences sentence + stackumi Downstream table (new) | — | — | A | — | — | AwC(sec-r1-6) | 1 +1 cond | under-voted (AI's M1 condition) |
| ai-r1-2 | One detail text for every site; exhaustion variant keeps code (replaces ai-4) | A (pred) | A (pred) | A | A (pred) | A (pred, "text as merged in A-dx-expert-r1-1") | AwC(sec-r1-3: "the exhaustion variant must be Form 1's shared text") | 5 +1 open | **contested** (§4 items 3, 5) |
| ai-r1-3 | Channel reach edits; m7 assertion (revises ai-5) | A (pred) | A (pred) | A | A (pred) | A (pred) | A | 6 | passes (pred) |
| ai-r1-4 | H6 sentence; exempt-create log; verb-frame cells (revises ai-2) | A (pred) | A (pred) | A | A (pred) | A (pred) | A | 6 | passes (pred) |
| ai-r1-5 | Explicit request header on the reference host (AI: "recommended, not a condition") (revises ai-3) | A (pred) | A (pred, "recommended, not a condition") | A | A (pred, registered beside {{admin-reown}}) | A (pred, "as a recommendation") | A ("required on the reference host via sec-r1-4") | 6 | passes (pred); required-vs-recommended noted in §4.3 |
| ai-r1-6 | Security Considerations bullet: read-only delegated grant; sub-token host fact (merges ai-6, sec-8) | A (pred) | A (pred) | A | AwC(ra-r1-9) (pred) | A (pred) | A | 5 +1 cond met | passes (pred) |
| ai-r1-7 | D5 client sentence non-normative; restact-mcp flag (revises ai-9) | A (pred) | A (pred) | A | A (pred) | A (pred) | A | 6 | passes (pred) |
| ai-r1-8 | M12 issue before acceptance; trigger; cases; interim guidance (revises ai-11) | AwC(arch-r1-11) (pred) | A (pred) | A | A (pred) | A (pred) | A | 5 +1 open | passes (pred) |
| ai-r1-9 | D8 parity cell (new) | — | — | A | — | — | A | 2 | under-voted (AI's and Se's M8 condition) |

Withdrawn (AI, ai-r1:357-359, 551-552): ai-1 ("carried by A-security-expert-5(a)–(c) and A-engineer-7(c)"); ai-4
("replaced by A-ai-expert-r1-2"). Superseded: ai-2, -3, -5, -6, -9, -11 (ai-r1:553).

### 2.4 REST:ACT Expert

| Id | Gist | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|---|
| ra-10 | D10 to its own proposed ADR; `verb-sealing` `reserved` if registered | A | A | A | A | A | A | 6 | passes |
| ra-r1-1 | Invariant: "Once an object exists, a new ancestor of it may be created only by that object's owner, or by the operator on a direct request…" (replaces ra-5) | AwC(arch-r1-1) (on ra-5) | AwC(arch-1) (on ra-5) | O (on ra-5) | A | O (on ra-5) | A | 2 +2 cond on the rival text | **contested** (§4 item 1). AI's and DX's objections targeted ra-5's "fixed at its birth" clause, which ra-r1-1 drops; whether they stand is unknown |
| ra-r1-2 | Consequences (F5; host-internal writes not probed); draft:1319-1320 amendment (ra-6 minus the admission clause) | AwC(arch-r1-10) (on ra-6) | Ab (on ra-6) | A (on ra-6, weighed lightly) | A | A (on ra-6, DX lens only) | A | 4 | passes (pred). Ambiguous: the pred votes were cast on the text that still had the admission; Ar's condition concerns only the removed clause. Draft part → Chris |
| ra-r1-3 | "Downstream" section: flows 1–6, stackumi issue before the phase-1 PR merges (revises ra-9) | AwC(arch-r1-11) (pred) | AwC(eng-r1-7) (pred) | A (pred, "merged with A-ai-expert-r1-1") | A | A (pred) | AwC(sec-r1-6) | 3 +3 cond on under-voted texts | pending (§4 item 9) |
| ra-r1-4 | Inheritance on the process-isolation conformance leg (replaces ra-2) | A (pred) | AwC(eng-11) (pred) | A (pred, weighed lightly) | A | A (pred) | A | 5 +1 cond met | passes (pred) |
| ra-r1-5 | Draft sentence: refusal reported to the verb at the write, else discard per {{consistency-txn}} (revises ra-3) | A (pred) | A (pred) | A (pred) | A | A (pred) | A | 6 | passes (pred) |
| ra-r1-6 (a)–(f) | Registry/draft hygiene as in phase 1 (revises ra-8) | A (pred) | A (pred) | A (pred) | A | A (pred) | AwC(sec-r1-3) | 5 +1 open | passes (pred) |
| ra-r1-6 (g) | REQUIRED clause uses arch-5's mode-keyed wording | — | — | — | A | — | AwC(sec-r1-3) | — | passes through arch-5's content (6) |
| ra-r1-6 (h) | Draft SHOULD: resubmitting unchanged will not succeed | — | — | — | A | — | AwC(sec-r1-3) | 1 +1 open | under-voted (RA's M4 condition) |
| ra-r1-6 (i) | If a bound: "MAY refuse … MUST NOT use `ancestor-claim`" | — | — | — | A | — | AwC: "(i) holds only with Form 2" | — | **contested** (§4 item 3) |
| ra-r1-6 (j) | If the no-auth skip: draft scope gains "on a server with authentication configured"; token never advertised where skipped | — | — | — | A | — | A (Se's M5 condition) | 2 | **contested** (§4 item 6) |
| ra-r1-7 | Draft text for sec-1(a) cascade; record the ADR-0030 reversal for Chris | — | — | — | A | — | A | 2 | under-voted + Chris (§5). Its substance, sec-r1-1(a), passes (pred) |
| ra-r1-8 | D8 no-token rationale, CORE/RES-05, corrections incl. `concepts.md:91` (revises ra-7) | A (pred) | A (pred) | A (pred) | A | A (pred) | A | 6 | passes (pred) |
| ra-r1-9 | Security Considerations bullet wording; read-only {{delegated-tokens}} mitigation (revises ra-12) | A (pred) | A (pred) | A (pred) | A | A (pred) | A | 6 | passes (pred) |
| ra-r1-10 | M12 issue content: (i) `create` action, (ii) flow-6 trigger, (iii) the withdrawn admission as design input, (iv) plug-in point | — | — | — | A | — | A | 2 | under-voted (RA's and Se's M12 condition). (iii) crosses arch-r1-10 (§4 item 4) |

Withdrawn (REST:ACT, restact-r1:309-314): ra-1 (for sec-5 plus arch-6); ra-2 (replaced by r1-4); ra-4 (for eng-1); ra-5
(replaced by r1-1); ra-11 (for eng-8 and arch-10). The ra-6 admission clause is withdrawn (restact-r1:66-68, 297-298).

### 2.5 DX Expert

| Id | Gist | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|---|
| dx-1 | Surfacing (merged with eng-6, ra-3) | A | A | A | A | A | A | 6 | passes |
| dx-2 | (unchanged) | A | A | A | A | A | A | 6 | passes |
| dx-6 | Bootstrap warning (merged with eng-7(d)) | AwC(arch-r1-6) | A | A | A | A | A | 5 +1 cond met | passes |
| dx-r1-1 | One detail text; variants if sec-1(b) or ra-6 pass (revises dx-3) | A (pred) | A (pred) | A (pred, "merged into A-ai-expert-r1-2") | A (pred) | A | AwC(sec-r1-3) | 5 +1 open | **contested** (§4 items 3, 5) |
| dx-r1-2 | Token trigger, boot posture line, REOWN surfaces (revises dx-4) | A (pred) | A (pred) | A (pred) | A (pred) | A | A | 6 | passes (pred) |
| dx-r1-3 | `RESTACT_ANCESTRY_AUDIT`: `=only` exit 0/3/1, optional `=on`, line format, runbook (revises dx-8) | A (pred) | AwC(eng-r1-6, "audit-and-exit only") (pred) | A (pred) | A (pred) | A | A | 5 +1 open | passes on count; **crosses eng-r1-6** (§4 item 7) |
| dx-r1-4 | Downstream content per flow; deletes `0118:363` (new) | — | — | — | — | A | AwC(sec-r1-6) | 1 +1 cond | under-voted (DX's M1 condition) |
| dx-r1-5 | Operator-log line format `ancestor-claim:` (new) | — | — | — | — | A | A | 2 | under-voted (DX's M4 condition) |
| dx-r1-6 | No fail-closed walk cap in phase 1; if a cap, a refusal distinct from the claim (new) | — | — | — | — | A | **O** (security-r1:698) | 1, 1 objection | **contested** (§4 item 3) |
| dx-r1-7 | Channel reach + one authoring rule (revises dx-9) | A (pred) | A (pred) | A (pred) | A (pred) | A | A | 6 | passes (pred) |
| dx-r1-8 | Step 0 also runs stackumi's `e2e-m21-agent` and `smoke-m15-agents.sh` (new) | — | — | — | — | A | A | 2 | under-voted (DX's M-final condition) |
| dx-r1-9 | F5 record; cascade paragraph if sec-1(a) passes (revises dx-7) | A (pred) | A (pred) | A (pred) | A (pred) | A | A | 6 | passes (pred) |

Withdrawn (DX, dx-r1:342-348): dx-5 ("subsumed by the REOWN `sub:`-only matcher"); dx-10 ("in favour of
A-restact-expert-10"); dx-11 ("It had no support"). Revised: dx-3, -4, -7, -8, -9.

### 2.6 Security Expert

| Id | Gist | Ar | En | AI | RA | DX | Se | Count | Outcome |
|---|---|---|---|---|---|---|---|---|---|
| sec-4 | Placement last; operator log for the foreign path | A | A | A | A | A | A | 6 | passes |
| sec-6 | `IS DISTINCT FROM`, ownerless = foreign | A | AwC(eng-r1-2) | A (weighed lightly) | A | A | A | 5 +1 cond | passes |
| sec-9 | Phase-2 review requirements | A ("as input to the split ADR") | A | A | A | Ab | A | 5 | passes, as phase-2 requirements |
| sec-10 | Audit item 3 (orphan definitions) | A | A | A | A | A | A | 6 | passes |
| sec-11 | (kept) | A | A | A | A | A | A | 6 | passes |
| sec-r1-1 | Definitions never outlive their anchor's ownership: (a) cascade + **new delete-time fallback**, (b) coupled-only probe of definitions, (c) orphans only, (d) auto-create rollback, (e) H1b, (f) tests (replaces sec-1) | AwC(arch-r1-3) (pred) | A (a)–(e) (pred); would object to the dispatch-time fallback (engineer-r1:689-691) | A (pred) | A (pred) | AwC(dx-r1-1, dx-r1-9) (pred) | A | 4 +1 cond met +1 open | passes (pred). The delete-time fallback (security-r1:442-443) has only Se's vote. (a) → Chris |
| sec-r1-2 | Adopt eng-r1-1's (or arch-r1-5's) SQL and tests; drop "never `LIKE`" (replaces sec-2) | AwC(arch-r1-5) (pred) | AwC(eng-r1-1) (pred) | A (pred) | AwC(eng-1) (pred) | A (pred) | A | 6, all conds met | passes (pred) |
| sec-r1-3 (a)(b)(d) | Probe error fails closed; no worker snapshot; residual H4b | AwC(arch-r1-4) (pred) | A (pred) | A (pred) | AwC(ra-r1-6(i)) (pred) | AwC(dx-r1-6) (pred, "(a), (b) and (d) as written") | A | 6 | passes (pred) |
| sec-r1-3 (c) | Bound K = 10,000; caller-visible form must be Form 1 or Form 2 | (via arch-r1-4) | (via eng-r1-3) | A on sec-3 incl. (c), "I prefer A-engineer-9's measure-first approach" | AwC(ra-r1-6(i)) | not approved: dx-r1-6 | A | — | **contested** (§4 item 3) |
| sec-r1-4 | One exemption text: REOWN `sub:`, edge predicate, origin enum, explicit signal required on the reference host, exempt-create log (replaces sec-5) | A (pred) | A (pred) | A (pred) | A (pred) | A (pred) | A | 6 | passes (pred) |
| sec-r1-5 | H7b sentence (new) | — | — | — | — | — | A | 1 | under-voted |
| sec-r1-6 | Downstream security note for stackumi (new) | — | — | — | — | — | A | 1 | under-voted (Se's M1 condition, and Se's condition on five downstream texts) |
| sec-r1-7 | Conditions on any nearest-ancestor admission: D8-primary only, objects only, typed ownership (new) | — | — | — | — | — | A | 1 | tied to §4 item 4 |

Withdrawn (Security, security-r1:421-427): sec-7 ("in favour of A-architect-r1-9"); sec-8 ("in favour of A-ai-expert-r1-6,
A-restact-expert-r1-9 and A-ai-expert-7"). Replaced: sec-1, -2, -3, -5.

## 3. Provisional motion outcomes

**Condition mapping used** (author-designated successors): arch-1→arch-r1-1, arch-2→arch-r1-2, arch-4→arch-r1-7,
arch-6→arch-r1-6, arch-8→arch-r1-4, arch-10→withdrawn (DX's alternative eng-8 used), eng-1→eng-r1-1,
eng-3→arch-r1-2 (withdrawn "into A-architect-2/3"), eng-6→eng-r1-4, eng-7→eng-r1-9, eng-12→eng-r1-5,
ai-2→ai-r1-4, ai-6→ai-r1-6, ai-11→ai-r1-8, ra-2→ra-r1-4 (DX's alternative eng-11 also passes), ra-7→ra-r1-8,
ra-9→ra-r1-3, dx-7→dx-r1-9, dx-10→ra-10 (withdrawn "in favour of" it), sec-1→sec-r1-1, sec-3→sec-r1-3,
sec-5→sec-r1-4, sec-8→ai-r1-6 (withdrawn "in favour of" it).

| M | Firm | Pending (member: open condition) | Provisional |
|---|---|---|---|
| M1 | 0 | Ar: arch-r1-1 (item 1), arch-r1-2 (item 2). En: arch-r1-1 (item 1), arch-r1-2 (item 2), eng-r1-8 and eng-r1-7 (under-voted), eng-r1-2 (item 6). AI: arch-r1-1 (item 1), ai-r1-1 (under-voted). RA: ra-r1-1 (item 1), ra-r1-3 (under-voted chain). DX: arch-r1-1 (item 1), dx-r1-4 (under-voted). Se: ra-r1-3, sec-r1-6 (under-voted), sec-r1-7 (item 4); Se's invariant condition is met by either text | **pending.** Item 1 decides it: under arch-r1-1, RA's condition fails (max 5); under ra-r1-1, the four arch-1/arch-r1-1 conditions fail (max 2) |
| M2 | 4 (Ar, AI, RA, DX) | En, Se: eng-r1-2, which passes on count but whose discovery bullet is item 6 | **passes** (≥4) |
| M3 | 2 (AI, RA) | Ar: the bound in arch-r1-4. En: eng-r1-3 / sec-r1-3(c). DX: dx-r1-6. Se: sec-r1-3(c). DX's and Se's conditions exclude each other | **pending.** With a bound in a form Ar and En accept: 5 (DX out). With no bound: 3 (AI, RA, DX), and M3 **fails** |
| M4 | 1 (Ar, on substance; his only open point is the detail wording, which he "weigh[s] … lightly") | En: eng-r1-4 (item 5). AI: ai-r1-2 (items 3, 5). RA: ra-r1-6(h) (under-voted). DX: dx-r1-1 (item 5), dx-r1-5 (under-voted). Se: eng-r1-4 and dx-r1-1 (item 5), sec-r1-3 (item 3) | **pending.** Only one detail text can win; the other two authors' conditions then fail unless they accept the merge |
| M5 | 5 (Ar, En, AI, RA, DX) | Se: ra-r1-6(j) (item 6) | **passes** |
| M6 | 6 (all via successors) | none | **passes** |
| M7 | 4 (Ar via sec-r1-1, which carries arch-r1-3's (c), (g) and the fallback strike; En; AI; DX) | RA, Se: ra-r1-7 (under-voted; Chris). AI's condition still names a dispatch-time fallback that no longer exists (§4.3) | **passes**, if Chris approves sec-r1-1(a)'s ADR-0030 reversal. If he declines, the replacement delete-time fallback has only Se's vote |
| M8 | 4 (Ar, En, RA, DX) | AI, Se: ai-r1-9 (under-voted) | **passes** |
| M9 | 6 | none | **passes** |
| M10 | 5 (Ar, En, AI via ra-10, RA, DX) | Se: arch-12, withdrawn as a condition by its author (item 8) | **passes** |
| M11 | 4 (Ar, AI, RA, Se) | En: eng-r1-6; DX: dx-r1-3 (item 7) | **passes** |
| M12 | 3 (En, AI, DX) | Ar: arch-r1-11 (under-voted). RA, Se: ra-r1-10 (under-voted) | **pending**, uncontested except ra-r1-10(iii) vs arch-r1-10 (item 4) |
| M-final | 0 | all six, on items 1–7 and the under-voted list | **pending** |

## 4. Round-2 list

### 4.1 Contested items

**Item 1. The invariant's wording.** Which merged text becomes D1's invariant: arch-r1-1 or ra-r1-1? Both authors
say their text merges the other's. Parties: Architect against REST:ACT. En, AI and DX voted for arch-1 (the
predecessor); Security accepts either.
- Ar (architect-r1:329-330): "**Ancestor authority is fixed at birth.** The principals holding ancestor authority over an
  object are fixed when the object is created."
- RA (restact-r1:323-324): "Once an object exists, a new ancestor of it may be created only by that object's owner, or by
  the operator on a direct request;"
- En (engineer-r1:160-161): "I prefer A-architect-1. Taking A-restact-expert-5's "except through an operator act" into it
  costs nothing."
- AI (ai-r1:236): "I vote for A-architect-1, and against A-restact-expert-5 as written."
- DX (dx-r1:127-128): "Vote: A-architect-1 for the ADR's invariant, with A-restact-expert-5's first clause reused as the
  plain-language summary."
- Se (security-r1:230, 234-235): "Either merged text satisfies me." … "I prefer the Architect's." … "Keep the REST:ACT
  Expert's "on a direct request" qualifier for the operator act."
- Notes. (a) arch-r1-1's heading says "fixed at birth". En (engineer-r1:155), AI (ai-r1:227-228), DX (dx-r1:124-125) and
  RA itself (restact-r1:75-76) called ra-5's "fixed at its birth" false or too strong. None of the four has voted on
  arch-r1-1's own text. (b) arch-r1-1's rationale, "Neither wording survives A-restact-expert-6." (architect-r1:207),
  rests on the admission that RA withdrew (restact-r1:66-68).

**Item 2. The creation-predicate mechanism (a crossover).** Does arch-r1-2's "explicit `creates: bool` from each
site" satisfy the Engineer's M1 condition "A-architect-2", given that the Engineer withdrew eng-3 arguing against
that same bool? Parties: Architect and Engineer. The other four accept the bool.
- Ar (architect-r1:183-184): "Your mechanism is better: an explicit `creates: bool` from each site, never the "`$owner`
  absent" test. A-architect-r1-2 merges the two."
- En (engineer-r1:202-203): "A-engineer-3 had each site pass its own bool. That is a second source of truth that can drift
  from the stamping predicate."
- AI (ai-r1:255-256): "I prefer A-engineer-3's explicit `creates: bool`, since a derived predicate hides which site
  decided."
- RA (restact-r1:105-106): "the engineer gives the mechanism (an explicit `creates: bool`). Adopt both."
- DX (dx-r1:151-152): "A-architect-2 (the definition is `was_created`) and A-engineer-3 (pass an explicit `creates` flag)
  fit together"
- Se (security-r1:267): "I concede to A-architect-r1-2, which merges A-architect-2 and A-engineer-3."

**Item 3. The walk bound, and what the caller sees at it.** (a) Is there a fail-closed bound in phase 1? (b) If so, is
the refusal at the bound Form 1 (identical to a claim, with a detail that does not assert existence), Form 2 (decided
on the creator's own rows; a distinct refusal is then allowed), or a distinct refusal over a mixed walk? Parties: DX
(no bound) against Security (a bound, Form 1 or 2 only); Engineer, AI and REST:ACT each wrote a distinct-refusal
variant, which Security says is an oracle. This decides M3 (§3) and constrains item 5.
- DX (dx-r1:181-182): "I support A-engineer-9 (count the rows visited, bench, no cap in phase 1). If the board adopts a
  cap anyway, A-dx-expert-r1-6 sets its terms."
- Se (security-r1:483-484, 497-498): "What the caller observes at the bound must not depend on where other principals'
  rows sort." … "Mixing the forms is not allowed: a walk cap whose exhaustion reads differently from a claim is the
  oracle." Objection to dx-r1-6 at security-r1:698.
- En (engineer-r1:539-540): "On exhaustion the write is refused 409 `ancestor-claim` with its own detail: "cannot create
  'X': too many objects exist below it to verify; ask the host operator"."
- Ar (architect-r1:149-150, 369): "The bound belongs in the Store contract from phase 1." … "`BoundReached` refuses
  fail-closed, unless r1-10 admits." (He states no caller-visible form.)
- AI (ai-r1:123-124): "I prefer A-engineer-9's measure-first approach, and weigh this lightly." / "If (c) passes, its
  exhaustion refusal must keep the same code and the same next step".
- RA (restact-r1:128-131): "That refusal must not carry `ancestor-claim`, and the draft must allow it" … "With that, I
  accept either the cap or A-engineer-9's measure-first approach."
- Tally of (a): for a bound, Ar, En and Se, plus AI's approval of sec-3 including (c), "weighed lightly"; RA accepts
  either; DX is against. Ripples: ra-r1-6(i) holds "only with Form 2" (security-r1:675). Form 1 needs a claim detail that
  "does not assert existence" (security-r1:486-487), and all three item-5 texts assert it.

**Item 4. The nearest-ancestor admission (arch-r1-10 with sec-r1-7).** Adopt it in phase 1, or send it to the M12 issue
as ra-r1-10(iii) does? Parties: Architect (adopt) against REST:ACT (withdrew it); Security conditional; the Engineer
abstains; AI and DX approved ra-6's version, weighing it lightly.
- Ar (architect-r1:214-215): "A-restact-expert-6. I now support it (stance change k), with an evaluation rule
  (A-architect-r1-10)."
- RA (restact-r1:66-67): "Its safety argument also depends on D8, and Security has not verified it. I withdraw the
  admission clause from phase 1 and send it to the M12 issue as a design input"
- Se (security-r1:86, 100): "It is safe only under D8's left-to-right precedence." … "Both conditions are in
  A-security-expert-r1-7. With them, A-architect-r1-10 is sound"
- En (engineer-r1:708): "A-restact-expert-6: abstain. Security's verification decides"
- AI (ai-r1:67): "I approve it, weighed lightly, and leave the verification to the Security Expert."
- DX (dx-r1:570-572): "approve (DX lens only. … I weigh its safety lightly and defer to the Security Expert's
  verification)"
- Dependents: dx-r1-1's alternate last sentence (dx-r1:362-363); arch-r1-4's "unless r1-10 admits" (architect-r1:369);
  Se's M1 and M-final sec-r1-7 clause. See flag 2.

**Item 5. The refusal detail text.** Which one text? There are three variants, each passing on its predecessor's
votes. RA and Se say the DX Expert owns the copy; Ar weighs the wording lightly. The text depends on item 3 (Form 1).
- En (engineer-r1:553-554): "cannot create 'X': objects owned by another principal already exist below it. This is not
  retryable: create a different path, or ask the host operator to create 'X'."
- AI (ai-r1:410-411): "cannot create '<X>': objects owned by another principal already exist below it, and no principal
  may create an object above another principal's objects. This is not retryable: the same request is refused until those
  objects are removed." (continues to :413)
- DX (dx-r1:356-357): "cannot create 'X': objects owned by another principal already exist below it, and an object may
  not be created above another principal's objects. This is not retryable." (continues to :358)
- RA (restact-r1:159): "A-dx-expert-3 and A-ai-expert-4 are compatible. The DX Expert should own the copy."
- Se (security-r1:301-302): "One detail text, owned by the DX Expert … with one constraint from me: if Form 1 of the
  bound is adopted, the same text covers both causes."
- Ar (architect-r1:471): "I weigh the detail wording lightly."

**Item 6. The token on a host with no authentication.** When the guard is skipped because no authentication is
configured (eng-r1-2), is `ancestor-creation-guard` still advertised, or never advertised, with a draft scope clause
(ra-r1-6(j))? Parties: Engineer against REST:ACT and Security. DX's posture line shows the guard "off (no authentication
configured)" (dx-r1:375) but does not say whether the token is advertised. Ar and AI are silent.
- En (engineer-r1:218-219, 533): "On an open host the guarantee is true trivially (there is only one principal), so the
  token can still be advertised from the mode and flag." … "Discovery advertises the token from `coupled || inheritance`"
- RA (restact-r1:384-386): "the draft's scope sentence and the REQUIRED clause both gain "on a server with authentication
  configured". The token is then never advertised where the guard is skipped."
- Se (security-r1:313-314): "Skipping it is honest only with A-restact-expert-r1-6(j) in the draft, so that the token is
  never advertised where the guard is skipped."

**Item 7. Audit run modes and the variable's name.** Does a background (serve-and-audit) mode ship beside `=only`? And
is the variable `RESTACT_ANCESTRY_AUDIT` (eng-r1-6 at engineer-r1:573; dx-r1-3 at dx-r1:383) or
`RESTACT_AUDIT_ANCESTRY` (arch-r1-9 at architect-r1:422)? Parties: Engineer against DX on the mode; Architect against
Engineer and DX on the name.
- En (engineer-r1:585, 426-427): "There is no serve-and-audit mode." … "I would drop A-dx-expert-8's "runs on every boot
  while set", which is a second mode with no consumer."
- DX (dx-r1:388): "**`=on` (optional).** A-engineer-13's single background run after bind."
- Ar (architect-r1:424-425): "**Both may ship.** `=1` runs in the background after bind, and `=only` runs before bind and
  exits."
- RA (restact-r1:259): "**Run modes.** Both run modes can coexist:"
- Se (security-r1:356-358): "Either route satisfies the rule" … "A-engineer-r1-6's exit codes … and A-dx-expert-r1-3's
  name and line format are both fine."
- arch-r1-9's rule is met by its route (ii) (`=only`) alone, so arch-r1-9 passes whichever way this goes.

**Item 8 (minor). Security's M10 condition names arch-12** (security-r1:601). Its author withdrew it as a condition and
carries it "as a review input to the split D10 ADR" (architect-r1:318-319). En, AI, RA and Se approved it as a phase-2
input, and DX abstained. Question for Se: is recording arch-12 as a review input to the split ADR enough?

**Item 9 (minor). One Downstream text.** There are six overlapping texts: ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1,
arch-r1-11's Downstream half, and sec-r1-6. They agree on flows 1–2 (container first), REOWN for flows 3–4, and the
client handling 409. They diverge on flow 6:
- RA (restact-r1:348): "**Flow 6:** an unmitigated H3 on public, predictable names until M12 lands."
- AI (ai-r1:384): "No new capability: H2 already allows `ws/<name>` to be taken outright". Ar (architect-r1:38) and
  Se (security-r1:78-79) agree with AI.
- They also diverge on the reorder's squat window (flag 4). Proposed: the facilitator drafts one merged text for a
  single round-2 vote.

### 4.2 Under-voted conditions (no objection on record; need round-2 votes)

| Amendment | Votes so far | Condition of |
|---|---|---|
| arch-r1-3 ((f) only; the rest is carried in sec-r1-1) | Ar, Se | Ar M1/M7/M-final (via "sec-1 as amended by arch-r1-3"); (f) is Chris's |
| arch-r1-11 | Ar, Se (cond sec-r1-6) | Ar M12 |
| eng-r1-7 | En, Se (cond sec-r1-6) | En M1, M-final |
| eng-r1-8 | En, Se | En M1, M-final |
| ai-r1-1 | AI, Se (cond sec-r1-6) | AI M1 |
| ai-r1-9 | AI, Se | AI M8, Se M8 |
| ra-r1-6(h) | RA, Se (cond) | RA M4 |
| ra-r1-7 | RA, Se | RA M7, Se M7 (and Chris) |
| ra-r1-10 | RA, Se | RA M12, Se M12 |
| dx-r1-4 | DX, Se (cond sec-r1-6) | DX M1 |
| dx-r1-5 | DX, Se | DX M4 |
| dx-r1-8 | DX, Se | DX M-final; DX's vote on eng-r1-10 |
| sec-r1-6 | Se | Se M1; Se's condition on ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1, arch-r1-11 |
| sec-r1-7 | Se | Se M1/M-final, only if item 4 adopts an admission |
| arch-r1-8, sec-r1-5 | Ar + Se; Se | no motion condition |

### 4.3 Candidates checked and found not contested

- **Dispatch-time fallback.** Security dropped it (security-r1:250-254, 393-395). Ar and En had said they would object to
  it (architect-r1:489-490; engineer-r1:689-691). What remains: (a) sec-r1-1(a)'s new delete-time fallback, "a coupled
  `DELETE /v1/X` is refused (409) while any definition anchored at X is owned by someone other than the deleter"
  (security-r1:442-443), has only Security's vote; (b) AI's M7 condition still reads "or its stated fallback, a
  dispatch-time anchoring check" (ai-r1:542). That alternative no longer exists, so AI's condition reduces to sec-r1-1.
- **DX's and AI's objections to ra-5.** Moot: ra-5 is withdrawn (restact-r1:313). The live question is item 1.
- **The 4a/4b split.** All six support it, and eng-r1-5 passes (pred). DX's wish that "4a and 4b ship in one release if
  Chris approves the draft text in time" (dx-r1:262-264) is a preference, not a condition. eng-r1-5 already makes step
  1a "D8 itself if Chris approves its draft text before 1a is scheduled" (engineer-r1:559).
- **The explicit operator signal.** No objection. It is required on the reference host in sec-r1-4 (security-r1:518-519)
  and in eng-r1-9 (engineer-r1:617-618), and "recommended" per AI (ai-r1:561), DX (dx-r1:245-246), RA (restact-r1:202) and
  Ar (architect-r1:256). **The Engineer's record is inconsistent:** his vote line says "A-ai-expert-3 is recommended, not a
  condition" (engineer-r1:719; also :366), but his own M6 condition eng-r1-9 requires the header. Because sec-r1-4 and
  eng-r1-9 both pass, the header is required on the reference host unless someone objects in round 2. Its name and
  registration are Chris's (§5).

## 5. Items needing Chris's ruling

1. **ADR-0030 reversal**: sec-r1-1(a)'s coupled-DELETE cascade of anchored definitions; draft text ra-r1-7
   (draft:544-551; `0030:83-90`; `registry.rs:826`; restact-r1:94-95). If he declines, Security's replacement, a
   delete-time refusal, is also a draft change, and only Security has voted on it (security-r1:442-443).
2. **ADR-0111 amendment** arch-r1-3(f): a reown without `subtree` also selects definitions anchored at `path`
   (architect-r1:354-357). If he declines, the reown response and `dryRun` list the anchored definitions, and the
   remediation text says `subtree: true` (security-r1:359-361).
3. **Draft:1319-1320**, "inherits nothing of the old one's ownership or code", which F2 falsifies. Amendment in ra-r1-2
   (restact-r1:87-89, 335-336).
4. **D8 draft text** (step 4b, and whether 1a is D8 itself; eng-r1-5, engineer-r1:559-567) and the restact-specs
   `concepts.md:91` correction (ra-r1-8, restact-r1:399-400).
5. **Draft and registry text**:
   - ra-r1-6 (a)–(j): "and"→"or" ((c), = arch-14); the REQUIRED clause ((g), = arch-5/eng-4); (h) the SHOULD on
     resubmission; (i) against Security's Form 1 replacement sentence (security-r1:489-491), pending item 3; (j) the
     authentication-configured scope, pending item 6;
   - ra-r1-5's verb-tier sentence (restact-r1:364-366);
   - sec-r1-4's exemption restriction text (security-r1:523-524);
   - the Security Considerations bullet (ai-r1-6 and ra-r1-9, ai-r1:467-471 and restact-r1:404-408, to be merged);
   - D5's client sentence (ai-r1-7, ai-r1:478-480);
   - `verb-sealing` "registered as `reserved` if it is registered at all" (ra-10);
   - the x-restact `featureToken` enum (RA M-final, restact-r1:449). The specs merge "with or after" the host change.
6. **X4**: the `discovery.rs:96` against `feature-tokens.md:57` divergence. RA and Se say to resolve it toward the
   registry (restact-r1:170-173; security-r1:310-311). En, AI and DX say to file it (engineer-r1:334; ai-r1:326; dx-r1:317).
7. **The operator signal**: its name ("Chris chooses its name", ai-r1:459; "Chris names it", security-r1:519), and
   whether it is registered beside {{admin-reown}} (restact-r1:203-205), which would be a registry change.
8. **REOWN rather than RESET as the exemption source.** arch-6 had left the choice to Chris. All six now name REOWN
   `sub:`-only (sec-r1-4; dx-r1:325-327). Confirmation only.

## 6. Out-of-motion findings

| From | Finding | Proposed disposition |
|---|---|---|
| AI (ai-r1:512-521) | restact-mcp: omit `structuredContent` on `isError` results (VS Code fallback, Cursor `outputSchema` bug) | File a restactd bridge issue. Not filed: a search of stackumi/restactd for "structuredContent" returned nothing |
| AI (ai-r1:523-524) | Mark `ancestor-claim`, `object-binding`, `delegation-bound` non-retryable when MCP gains the field (SEP-2643) | Note in the same bridge issue |
| AI (ai-r1:525-526) | restact-mcp `kind_for_route` adopts the D8 order | Add to the D8 plan step, or file beside #370 |
| AI (ai-r1:527-531) | Optional agent-behaviour eval, not a CI gate | File as an enhancement, or drop |
| Security (security-r1:560-568) | M12: in-band consent primitive (a `create` grant from the descendants' owner) | M12 issue content. It conflicts with arch-r1-11's "only a `create` grant from the owners already above" (architect-r1:446-447); record both in the issue |
| Security (security-r1:569-573) | Covering index `((attrs->>'$owner'), object_path text_pattern_ops)` | Engineer's bench input; needed for Form 2 (item 3) |
| Security (security-r1:574-585) | GET /v1 scan-cap `nextPageToken` names unreadable paths | Filed: stackumi/restactd#380, OPEN, "security: GET /v1 nextPageToken can name a path the caller cannot read (scan-cap cursor)" (verified) |
| Security (security-r1:586-587) | stackumi: keep an agent's restraints out of agent-owned subtrees | Goes into the stackumi downstream issue (with sec-r1-6) |
| Engineer (engineer-r1:642-644); Ar (architect-r1:459-460) | Same `~>=~`/`~<~` + `USING ~<~` fix for `query` | Already filed: #378, OPEN (verified) |
| Engineer (engineer-r1:645-646) | Per-principal object-count quota | File an issue. It bears on Security's objection to dx-r1-6 ("there is no object-count quota") |
| Engineer (engineer-r1:647-649) | restactd argv surface (`restactd audit`, `restactd reown`) | File as an enhancement |
| Engineer (engineer-r1:610-611) | Optionally extend `operator_root_delete` to orphans | Note in eng-r1-8; "Optional, not a condition" |
| Architect (architect-r1:452-454) | Parent-required hierarchy-mode ADR (M12 end state) | Future ADR; link from the M12 issue |
| Architect (architect-r1:455-458) | `Registry::anchored_under(prefix)` for the five anchor consumers | Implementation note for sec-r1-1 / eng-r1-8 |
| Architect (architect-r1:345-346) | `secret_mount_put` `$owner` stamping on a legacy ownerless slot, against ADR-0111 D1 (`data.rs:585`/`:669`) | File separately, as arch-r1-2 says |
| REST:ACT (restact-r1:419-425) | Refuse a coupled DELETE of an object with foreign descendants | File its own issue. Se: "it hands a squatter a veto" and "I prefer cascade plus operator recovery" (security-r1:374, 378); DX leans toward refusing (dx-r1:84-87) |
| REST:ACT (restact-r1:426-429) | `restact_grpc_code` → `FAILED_PRECONDITION` for `ancestor-claim` | Registry note for Chris; the host emits it nowhere today |
| REST:ACT (restact-r1:430-432) | D8 totality holds only for today's two segment kinds | One sentence in D8 (draft text, Chris) |
| DX (dx-r1:472-475) | Designated-owner creation | M12 issue content |
| DX (dx-r1:476-478) | Pre-announced objection to any warn-only mode | Record; nothing proposed |
| DX (dx-r1:283-286, 345-346) | Does `RESTACT_VERB_SEALING=off` earn its place? | Phase-2 (split D10) ADR |

The stackumi downstream issue that ra-r1-3 requires before the phase-1 PR merges (restact-r1:350-351) is amendment
content, not an out-of-motion finding. A search of stackumi/stackumi for "ancestor-claim" found nothing filed.

## 7. Fact-check flags

1. **The PG plan for the probe.**
   - E4 (contested-points:56-57) says the bytewise forms "use the `object_attrs_path_pattern` index with literal values".
   - The Engineer measured the literal (custom-plan) `~>=~ 'ws/' AND ~<~ 'ws0' … LIMIT 1` probe as a Seq Scan: 210,000
     rows filtered, 47.1 ms (engineer-r1:22).
   - Memo A had found the literal `LIMIT 1` trap, but for the `LIKE` form (research-memo-A:548-551). For `~>=~`, memo A
     reports only the generic plan, which kept the index (research-memo-A:228). Memo C:578 says "The generic plan for a
     prepared statement chose a sequential scan".
   - So E4's sentence does not hold for the probe's `LIMIT 1` shape.
   - arch-r1-5's SQL orders by plain `ORDER BY object_path` (architect-r1:383-385). eng-r1-1 uses `ORDER BY object_path
     USING ~<~`, and the Engineer's explanation rests on the index delivering that order (engineer-r1:36-37). Security
     calls the two "equivalent" (security-r1:464-465). Nobody measured the plain form.
   - *My inference, not verified:* under a non-C collation, a plain `ORDER BY` uses the database collation, which the
     `text_pattern_ops` index does not deliver.
   - arch-r1-5's prose says "Bound `$4` caps the visited rows", but `$4` does not appear in its SQL.
2. **The nearest-ancestor admission under literal count.**
   - Ar: "That holds under literal count and under D8 alike, so the argument does not rest on D8."
     (architect-r1:222-223).
   - Security gives a counterexample under literal-count-first ranking: P's `A/x/{id}/lit/lit` has |A|+3 literals against
     Q's `A/x/d/{id}/{id}` with |A|+2 (security-r1:92-95).
   - RA: "Its safety argument also depends on D8" (restact-r1:66).
3. **Flow 6.**
   - En: "Today the squatter cannot deny the name, but can silently plant objects inside the victim's future subtree."
     (engineer-r1:139-140).
   - AI (ai-r1:46-50), Ar (architect-r1:38-40) and Se (security-r1:78-79) say a squatter can already take `ws/<name>`
     outright under governed creation (`data.rs:2443-2450`).
   - The Engineer's sentence may mean "deny by planting", which is ambiguous. RA's "real availability regression"
     (restact-r1:38) is an assessment, not a fact; it is item 9.
4. **The reorder's squat window.**
   - RA: "Reordering therefore costs stackumi a new check. … it would also have to refuse when a ledger child is not
     owner-owned." (restact-r1:28-31; also ra-r1-3 at restact-r1:340-342).
   - En (engineer-r1:113-114), Se (security-r1:44-48) and AI (ai-r1:391-392) say `requireOwned`
     (`builderSetup.ts:343-377`) already refuses a pre-planted child, except the unmarked `wakes-dropped`. DX cites
     `createGuarded` (`builderSetup.ts:262-267`) for the same (dx-r1:40-41).
5. **Severity of the #370 parent/worker divergence (E5).**
   - Ar: "one request can be authorized in the parent against one verb and run in the worker as another"
     (architect-r1:93-94). RA: "a correctness and authorization bug today" (restact-r1:221-222).
   - AI: "Enforcement is in the worker … so execution is not bypassed" (ai-r1:137). Se: "Enforcement fails safe", and the
     parent's policy pre-check is "observability-only" (security-r1:142-146, citing `process_exec.rs:882` and
     `wasm_exec.rs:3297`).
   - Whether the parent-side decision authorizes anything is a code fact to settle before the ADR words E5.
