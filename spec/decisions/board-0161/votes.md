# Final votes: ADR-0161 board, round 2 (2026-11-10)

Sources: `debate/board-{architect,engineer,ai-expert,restact-expert,dx-expert,security-expert}-r2.md`, "Final votes" and "Dissent" sections. Cited as arc, eng, ai, rst, dx, sec. Ballot topics and option ids are `debate/r2-ballot.md`'s.

Rules applied:
- An item passes with at least 4 of 6.
- An approve-with-conditions (AwC) counts as approve only if every condition it names passes.
- An "either" or "acceptable" counts toward each option it names.
- "lightly" marks a vote the member weighed lightly.

## (a) Motions: round 2 final votes

Short ids in this table: `i<n>` = ballot item n's common text; arc-n = A-architect-n, eng-n = A-engineer-n, and likewise for the other members.

| Motion | arc | eng | ai | rst | dx | sec |
|---|---|---|---|---|---|---|
| M1 | AwC: i10; contest 9 both or A | approve (lightly; W-1 A preferred) | AwC: i10 restated to the maintainer (any W option) | AwC: i10 (W-1 A, or W-1 B with W-2 B2); contest 9 A, B or both | AwC: i10 with W-1 A, or W-1 B with W-2 B1 | approve (lightly) |
| M2 | approve | approve (D7-1 A preferred) | approve | AwC: D7-1 A or B; dx-6 | AwC: i11; D7-1 A or B; dx-6r | approve (D7-1 A preferred) |
| M3 | AwC: i4, i3, i7, arc-4, rst-3 | AwC: i4, i3, rst-3 | AwC: i4 with C-1 A; i3; i7; ai-1r; dx-14 or ai-2r; rst-3 | AwC: i3, i4, i7; rst-3; arc-4 | AwC: i3; i4 with C-1 A; i7 with H-2 B; rst-3; ai-1r; contest 10 by ai-2r or dx-14 | AwC: i3, i4 |
| M4 | AwC: i1 with sec-5's sentence and follow-up (either I-3) | AwC: i1; sec-5 | AwC: i1; sec-5 | AwC: i1; sec-5 | AwC: i1 with I-4's detail | AwC: i1; sec-12 |
| M5 | AwC: i9, i8, i6 | AwC: i9, i8, i6; S-1 either | AwC: ai-9r with S-1 A; ai-10r; i8; i6; ai-5r | AwC: i6, i8, i9; S-1 A or B; R-1 A (or B only with a standard text) | AwC: i6, i9, i8, i12; dx-2r, dx-7r, dx-8, ai-4, ai-5r, ai-10r | AwC: i8, i9, i12 |
| M6 | AwC: i2 with L-1 A; sec-1, sec-3, eng-4; i13 | AwC: sec-1; i2 with L-1 A; eng-4 | AwC: sec-1; i2 with L-1 A; sec-3; i16 | AwC: sec-1; i2 with L-1 A and L-4 A; sec-3; eng-4 | AwC: sec-1r; i2 with L-1 A; sec-3; eng-4r; i13; i16; dx-9r | AwC: sec-1; i2 with L-1 A; sec-3; i13; eng-4. Object if sec-1, i2 or L-1 A fails |
| M7 | approve | approve | approve (lightly) | approve (lightly) | approve | AwC: sec-8 (either branch) |
| M8 | AwC: i17 | AwC: i17 | approve | AwC: i17; LO-3 B, or A with rst's fix; dx-4 | AwC: dx-4r; dx-6r; i17 | AwC: i17 with LO-2 |
| M9 | AwC: i5; sec-10 | AwC: i5; sec-10; eng-7 | AwC: i5; ai-18r; sec-10 | AwC: i5; RQ-2; sec-10; eng-7 | AwC: i5 with RQ-4; dx-5; dx-12r; sec-10r | AwC: i5; sec-10 |
| M10 | AwC: arc-9 (b)(c); eng-6; eng-7; i14; i6 | AwC: eng-6; eng-7; i6; i14 | AwC: i6; ai-4, ai-5r, ai-15r, ai-16r, ai-18r; eng-6; eng-7 | AwC: rst-6 (its list follows the options that pass); rst-7; i6; i14; eng-6; ai-18 | AwC: i6; i14 with CU-2 never cut; eng-6; eng-7; ai-16r; ai-18r | AwC: i14; sec-14; eng-7 |
| M11 | approve | approve | approve (lightly) | approve | AwC: dx-11 | approve (lightly) |
| M-final | AwC: i1, i2 (L-1 A), i5; sec-1; "plus the conditions above as passed" | AwC: ADR: i1, i2 (L-1 A), i3, i4, i5, i9, sec-1; plan before T5a: eng-4, eng-6, eng-7, i6, i14 | AwC: union of its M1 to M10 conditions | AwC: i1, i3, i4, i5; i2 with L-1 A; sec-1; rst-6 | AwC: before `verb-http-handler`: i1, i5, i7, i6 PR 5 half, dx-4r, dx-5, ai-4, contest 10's outcome; before `webhook-verification`: sec-1r, i2, i3, i13, i16; plus dx-6r, -7r, -9r, -10, -11, -12r "or each recorded as an issue with a rationale" | AwC: every condition listed above |

## (b) Ballot topics (r2-ballot.md (a) 1 to 17)

Votes are listed as arc / eng / ai / rst / dx / sec. Every member approved the common text of all 17 topics; sec gave options only for item 12.

| Item | Option | arc / eng / ai / rst / dx / sec | Outcome |
|---|---|---|---|
| 1 isolation | I-1 | A / A / either (lean A) / A / A / A (holds under B) | **A 6/6**: whole-record digest |
| | I-2 | A / B ("A is acceptable only if 'removed' drops just the silent second filter") / A / A / either / A (either) | **A 5/6**, read with eng's clause (e) |
| | I-3 | A / either / either / either / A / A (either) | **A 6/6**: folded in |
| | I-4 `Retry-After: 1` | approve ×6 | **adopted 6/6** |
| | I-4 dx detail | approve ×6 | **adopted 6/6**, with dx's wording fix (e) |
| 2 lapse | L-1 | A ×6 (ai, rst, dx: "including" sec's token-scoped accept/release; dx: and the `claim-lost` audit line) | **A 6/6**, with sec's additions |
| | L-2 | B / B (C acceptable) / B / B / A / C (A or B also satisfy) | **B 5/6** (dx holds A) |
| | L-3 | C / C / A (C "acceptable") / A / A / C (A or D "when the commit margin covers `RESTACT_PG_OP_TIMEOUT_MS`"; not B) | First choices 3 to 3. Counting acceptances, C reaches 4 (arc, eng, sec, ai) and A reaches 4 (ai, rst, dx, sec on its margin condition). The text both 4-sets accept: see board report, D21 |
| | L-4 | A / B / A / A (with fix) / A / B (either) | **A 5/6**, with rst's wording fix (e) |
| | L-5 | both ×6 | **both sentences 6/6** |
| 3 idempotency | ID-1 | both ×6 | **both 6/6** (A for actor and scope, B for the key) |
| | ID-2 | A ×6 | **A 6/6** |
| 4 CAS | C-1 | A ×6 | **A 6/6**: refused at deploy |
| | C-2 | B / A / B / A / B / B | **B 4/6**: "in, or beneath" (eng, rst object to "beneath") |
| | C-3 | approve ×6 | **adopted 6/6** |
| 5 requires | RQ-1 | A ×6 | **A 6/6**, with arc's and eng's wording (e) |
| | RQ-2 to RQ-5 | approve ×6 each | **adopted 6/6** |
| 6 CLI | CLI-1 | either ×6 | no preference; editor sets 90 to 100 turns |
| | CLI-2 | A ×6 | **A 6/6**: three-part test |
| | CLI-3 | A (lightly) / either / A / A / A (with fix) / A | **A 6/6**, with dx's fix (e) |
| | CLI-4 | B / C / C / B / B ("reads as C under S-1 A") / B | **B 4/6**. B's own condition ("only if the refusal is not adopted") is false because S-1 A passed, so the flag is absent; C (eng, ai) gives the same result |
| | CLI-5 | PR 6 / PR 6 / PR 6 / PR 6 / PR 6 / either | **PR 6, 6/6** |
| 7 handle | H-1 | B ×6 | **B 6/6**, with arc's fix (e) |
| | H-2 | B ×6 | **B 6/6** |
| | H-3 | approve ×6 | **adopted 6/6** |
| 8 reaction | R-1 | A ×6 (sec withdrew A-merge-reaction (1) and (5)) | **A 6/6** |
| | R-2 eng issue / ai reading / rst sentence | approve ×6 each (arc: eng's issue "as an open question") | **all three adopted 6/6** |
| 9 dimensions | D-1 | A ×6 | **A 6/6**. All six state that `quota.rs` has no credit path |
| 10 worlds | W-1 | A / A / A / A / A / either | **A 6/6** |
| | W-2 (only under W-1 B) | B2 / B2 (lightly) / B1 / B2 / B1 / either | B2 4/6 (counting sec); moot, since W-1 A passed |
| 11 D7 | D7-1 | B / A / A / A / A / A | **A 5/6** (arc B) |
| 12 spend | S-1 | A ×6 (eng with wording fix) | **A 6/6** |
| | S-2 | A / B / either / B / B / A | **B 4/6** (eng, rst, dx, ai); A has 3 (arc, sec, ai) |
| 13 rate | text | approve ×6; sec confirms the detail | **adopted 6/6** |
| 14 cuts | CU-1 | B ×6 | **B 6/6**: the webhook token first |
| | CU-2 | never / never / never / never / never / either (lightly) | **never cut 6/6** |
| | CU-3 A-security-1, CI wiring, T10, T27 PR 5 half, T24, T25 | approve ×6 each | **adopted 6/6** (T24 and T25 never cut while their token ships) |
| | CU-3 A-merge-handle | approve / **object** / approve / approve / approve / approve | **adopted 5/6** (eng objects) |
| 15 multinode | text | approve ×6 | **adopted 6/6** |
| 16 guide | G-1 | A ×6 (ai with wording fix) | **A 6/6** |
| | G-2 / G-3 / G-4 | A ×6 / A ×6 / B ×6 | **removed / schedule only / ai's text**, each 6/6 |
| 17 `Location` | LO-1 | three cells approve ×6 | **adopted 6/6** |
| | LO-2 | required ×6 (rst: in the host, not in PR #90; dx lightly) | **required 6/6**, scoped by rst's fix |
| | LO-3 | B ×6 (ai lightly; sec with `/\` fix) | **B 6/6**, with rst's and sec's fixes |

## (c) Contested items (r2-ballot.md (b))

| # | Topic | arc / eng / ai / rst / dx / sec | Outcome |
|---|---|---|---|
| 1 | D-1 storage bytes | A ×6 | **A 6/6**. In r1 the split was 3 to 3; ai, dx and sec moved after F-r2-1 |
| 2 | R-1 owner hooks | A ×6 | **A 6/6** (sec moved) |
| 3 | D7-1 | B / A / A / A / A / A | **A 5/6**. A crossing: rst moved B to A, and arc moved to B |
| 4 | S-1; S-2 | S-1 A ×6; S-2 A / B / either / B / B / A | **S-1 A 6/6; S-2 B 4/6** |
| 5 | C-1 | A ×6 | **A 6/6** (rst moved) |
| 6 | G-1 to G-4 | A, A, A, B ×6 | **all 6/6** (rst, ai, sec moved) |
| 7 | H-1; H-2 | B; B ×6 | **B, B 6/6** (ai moved) |
| 8 | W-1; W-2 | see item 10 | **W-1 A 6/6**; W-2 moot |
| 9 | T1 gate | both ×6 (eng: "with A's decision read as the maintainer's approval of item 1"; arc: Nathan's 2026-11-10 scope ruling is the go decision) | **both 6/6** |
| 10 | bridge result shape | A-ai-2r (lightly) / A-dx-14 / A-dx-14 (A-ai-2r "acceptable") / A-dx-14 / A-ai-2r (ai's no-schema alternative "acceptable") / A-ai-2r (objects to A-dx-14's shape) | First choices 3 to 3. A-ai-2r reaches 4 counting ai's acceptance; A-dx-14's shape has 3 and one objection. A crossing: ai and dx each moved to the other's text. Needs a maintainer (ADR-0137 D8) |
| 11 to 17 | option sets | see (b) | see (b) |
| 18 | plan §7 item 12 | MAY / MUST (lightly) / MUST (lightly) / MAY / MUST / MUST | **MUST 4/6**. A PR #90 recommendation for the maintainer |
| 19 | half-MAC-permits cap; a second same-owner resolve | cap: keep ×6. Resolve: queue / 503 + `Retry-After` / 503 + `Retry-After` / 503 + `Retry-After` (lightly) / queue (lightly) / queue | **cap kept 6/6. Resolve: no option reached 4 (3 to 3)**. Nearest text: arc and sec's "queue, bounded by the request timeout like the existing semaphores" |
| 20 | facet cell | arc, eng, rst, sec: `403 signature-invalid`, reason `missing-header`; ai defers; dx no position | **adopted 4/6, no objection** |
| 21 | new and single-author ids | see (d) | see (d) |

## (d) New and single-author ids

| id | arc / eng / ai / rst / dx / sec | Outcome |
|---|---|---|
| A-architect-12 | approve ×6 (eng, ai: the conformance clause is read as LO-3 decides) | **pass 6/6**; its conformance clause is replaced by LO-3 B |
| A-restact-15 | approve ×6 (sec: with the LO-3 wording) | **pass 6/6** |
| A-security-14 | approve ×6 | **pass 6/6** |
| A-security-15 | approve ×6 (rst: method host-only) | **pass 6/6** |
| A-dx-14 | approve (as an outcome condition met by A-ai-2r) / approve / approve / approve / approve / **object** to its result-shape bullet | **pass 5/6 as an outcome test**. Its shape is contest 10 |
| A-ai-2r | r1: 5/0/1. r2: arc, dx, sec choose it; ai "acceptable" | goes to the maintainer (contest 10) |
| A-merge-worlds, -rate, -cuts, -multinode, -receiver-guide | approve ×6 (receiver-guide as amended by G-1 to G-4) | **pass 6/6** |
| A-merge-d7 | approve / approve / **object** to its PR #90 sentence, approves its host text / approve its host half / approve / approve | **host text 6/6**. Its PR #90 sentence is replaced by D7-1 A |
| A-merge-webhook-spend | approve / approve / **object** (made S-1 B primary) / approve as resolved by S-1 A and S-2 B / approve / approve | **pass as resolved by S-1 A, S-2 B**. ai's ground (S-1 B primary) did not survive |
| A-architect-8 | r1 5/0/1. In r2 dx approves and sec "now vote[s], weighed lightly" (no per-id line) | **pass**; WIT goes to the maintainer |
| A-dx-11 | r1 5/0/1. In r2 sec "now vote[s], weighed lightly" (no per-id line) | **pass**; names go to the maintainer |
| A-restact-8(3), A-restact-7r items 5, 7, (e) | dx approves as maintainer recommendations; r1 6/6 | **pass** (contest 9 both) |
| A-restact-7r(a) item 1 conditional MUST | replaced by D7-1 A with rst's own vote | **superseded** |
| A-restact-7r(c) item 12 MAY | contest 18: MUST 4/6 | **fails** as worded |

## (e) One-line wording fixes offered in round 2

None of these fixes drew an objection from any member, so all are adopted unless a line says otherwise. No two fixes conflict; one pair is combined and two items are flagged.

- **Item 1, I-2 (eng).** "Removed" means the silent second header filter is dropped. The parent's D12 check stays, as the detector of a `worker-integrity` breach.
- **Item 1, I-4 detail (dx).** "the verb's deployment changed while this request was starting; retry". This replaces the ballot's "the verb was redeployed …", which is inaccurate under I-1 A.
- **Item 1, I-3 (rst).** The follow-up issue includes the compile-cache key.
- **Item 2, L-4 (rst).** "answers as `webhook_claim` would now answer for that identity (`InFlight` → `409`; `Accepted` → the `200` replay)". eng voted L-4 B.
- **Item 2, L-3 (sec).** A or D is acceptable "when the commit margin covers `RESTACT_PG_OP_TIMEOUT_MS` (35 s by default)".
- **Item 5, RQ-1 (arc).** "every record write: deploy, profile redeploy, options redeploy, profile write, `PUT …:verb/policy`, code replacement and rollback".
- **Item 5, RQ-1 (eng).** "Stamp at the single record-save chokepoint, with one test cell per listed path."
- **Item 6, CLI-3 (dx).** "refused locally with the declared list when discovery lists the verb; sent as given otherwise (`--get`/`--post`, or a verb absent from the caller's discovery)".
- **Item 7, H-1 (arc).** "a return of `undefined` (JS) or `None` (Python) counts as `{}`".
  - **Flag:** this carves an exception out of H-1 B's error rule ("handle returned a <type>"). The other five did not see it before voting.
- **Item 12, S-1 (eng).** "the refusal keys on the effective grant, and its detail names `llm=deny`". It is additive to A-ai-9r's detail.
- **Item 16, G-1 (ai).** "each item is claimed with `set-at-if` (the pattern needs `object-cas`, which `atomic-invocation` withdraws; docs/configuration.md:210)".
- **Item 17, LO-2 (rst).** The re-parse method is required in the host (D11), not in PR #90, which states the property only.
- **Item 17, LO-3: rst's and sec's fixes are combined.**
  - rst: "Conformance checks the `Location` the server sent, after serialization: its origin resolved against the request URL (RFC 3986 §5) and the absence of a leading `//`, never its exact bytes."
  - sec adds "or `/\`". Combined: "… and the absence of a leading `//` or `/\`, never its exact bytes."
  - No conflict between them.
- **Item 14, CU-3 (dx).** "While T14 is cut, T24 shows Rust authors the cargo-component world." It applied only under CU-1 A, so it is moot.
- **Not a motion: the `quota.rs:159-160` detail (ai, rst).**
  - The storage refusal detail says "delete objects or blobs to free budget", which is false for a meter that is never credited.
  - ai asks that it be filed as an issue.

## (f) Motion outcomes: conditions checked against what passed

| Motion | Outcome | Notes |
|---|---|---|
| M1 | **6/6 approve** | All conditions met (i10 passed with W-1 A; contest 9 both). Item 1 is a WIT change: the board recommends; the maintainer approves (ADR-0116) |
| M2 | **6/6** | D7-1 A satisfies rst's and dx's "A or B" |
| M3 | **6/6** | ai's "A-dx-14 or A-ai-2r" and dx's "contest 10 by A-ai-2r or A-dx-14" are met at board level. Both texts amend ADR-0137 D8, so both approvals stand only if the maintainer adopts one of them (or A-ai-2r's no-schema alternative) |
| M4 | **6/6** | I-3 A folds A-security-5. dx's I-4 detail is adopted. A-security-12 passed in r1 |
| M5 | **6/6** | S-1 A meets ai's condition; R-1 A meets rst's |
| M6 | **6/6** | L-1 A and L-4 A passed. sec's object trigger did not fire |
| M7 | **6/6** | A-security-8 passed with the cap kept (contest 19) |
| M8 | **6/6** | LO-2 required; LO-3 B |
| M9 | **6/6** | RQ-2 and RQ-4 passed |
| M10 | **6/6 on the stated conditions, with one item for rst to confirm** | rst names "A-restact-7". Two of its parts changed: (a) was replaced by D7-1 A with rst's own vote, and (c) item 12 MAY lost to MUST 4/6. If rst's condition is read strictly, rst's M10 counts as object, and M10 passes 5/6. rst attached "its list follows the options that pass" to A-restact-6, not to A-restact-7. Every other condition passed |
| M11 | **6/6** | A-dx-11 passed; it is subject to the maintainer's names decision |
| M-final | **6/6** | Every listed condition passed. dx's "contest 10's outcome" and ai's union carry the same ADR-0137 D8 dependency as M3 |
