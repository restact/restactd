---
name: expert-board
description: Convene the expert board to review a proposal, design, plan, or ADR — six voting experts (Architecture, Engineering, AI, REST:ACT, Developer Experience, Security) plus a non-voting Researcher review the document from both proponent and adversarial standpoints, research open questions, debate each other by name, and vote to consensus, producing a board report and an amended document. Use whenever a maintainer asks to run something "past the board", "past the experts", get a "consensus review", or wants a major proposal pressure-tested before adoption.
---

# Expert board — convene, debate, vote, conclude

You (the main session) are the **facilitator**: you run the process, compile documents,
tally votes, and synthesize — you do not vote, and you guard the process rather than any
position. The board exists to catch what one mind misses and to force contested points into
the open *before* a maintainer rules; a board that converges without friction has failed.

**The roster** (agents in `.claude/agents/`): six voting members — `board-architect`,
`board-engineer`, `board-ai-expert`, `board-restact-expert`, `board-dx-expert`,
`board-security-expert` — plus the non-voting `board-researcher`. Each agent file carries
the member's lens and standing conduct rules; your dispatch briefs carry the per-phase
protocol, reading list, and output paths. No expert is ever run on Fable (Chris's 2026-09-08 ruling:
Fable is the main session only); the facilitator carries Fable-grade judgment itself. Every
voting expert runs at `effort: xhigh` (set in its agent file; Chris, 2026-09-25); the
researcher runs on sonnet at the default effort (Chris, 2026-11-17).

**Cost note:** a full board run is seven-plus dispatches on high model tiers. Convene it for
documents that deserve it (a phase proposal, a new capability or feature family, an ADR with teeth, a normative spec change) — not
for routine reviews, which `code-reviewer` owns.

## Phase 0 — Charge

1. Identify the **target document** and the **supporting materials** (for a research-backed
   proposal, the sibling research notes; always include `CLAUDE.md` and anything the target
   cites as load-bearing).
2. Create the board directory in the untracked scratch area: `.superpowers/board/<target-slug>/`
   (never beside the target; board transcripts are not committed). All `board/` paths below are
   relative to it. If occupied by a prior run, add `-YYYY-MM-DD` to the slug.
3. Write `board/charge.md`: the target and materials list; the **motions** — the discrete
   decisions actually up for a vote (draw them from the target's key decisions and open
   items; 5–12 motions is the workable range; number them M1, M2, …); any questions the maintainer
   specifically asked; and anything explicitly *out of scope* (e.g., decisions a maintainer already
   ruled on — the board may comment but not re-litigate them).

Motions must be votable as written — "Adopt §3.2's attribution model" is a motion; "discuss
attribution" is not. Add a final catch-all motion: "M-final: adopt the target document as
amended by the motions that pass."

## Phase 1 — Independent review (parallel)

Dispatch **all six experts in one message**, each with a self-contained brief:

- The charge (inline or by path), the target path, the materials list.
- The phase rule: **document-grounded only** — repo + provided materials, no web research;
  web needs become research questions. No reading other members' positions (independence is
  what makes convergence meaningful).
- Output path: `board/positions/<member>.md`, using this template:

```markdown
# <Member> — position (Phase 1)
## Verdict summary        <!-- 3–5 sentences -->
## Proponent case         <!-- strongest honest case FOR, within your lens -->
## Adversarial case       <!-- strongest honest case AGAINST, within your lens -->
## Findings               <!-- numbered F1, F2, …; each with cited evidence -->
## Research questions     <!-- max 5, concrete, answerable; for the board researcher -->
## Proposed amendments    <!-- numbered A-<member>-1, …; exact edit intent, not vibes -->
## Provisional votes      <!-- one line per motion: M<n>: approve | approve-with-conditions: … | object: … -->
```

Run these in the background; collect the ≤10-line summaries as they land.

## Phase 2 — Research

1. Read the six position papers' research-question sections. Deduplicate and consolidate
   into `board/research-questions.md` (attribute each question to its asker(s); drop
   questions the repo answers trivially — answer those yourself inline in the file).
2. Dispatch `board-researcher` (split into 2–3 parallel dispatches if the questions span
   unrelated domains) → `board/research-memo.md` (or `-1/-2/-3` merged by you). The
   researcher answers exactly what was asked, with sources, taking no positions.

## Phase 3 — Debate (parallel; max two rounds)

1. Compile `board/debate/contested-points.md`: for each motion, the provisional vote tally
   and the specific disagreements — who found what, who proposed which amendments, where
   positions conflict. Quote or cite the position papers; keep your own editorializing out.
2. Dispatch all six experts in one message again. Each brief: read **all** position papers,
   the research memo, and the contested-points file; write
   `board/debate/<member>-r1.md`:

```markdown
# <Member> — debate round 1
## Responses            <!-- rebuttals/concessions addressing named colleagues' findings and amendments -->
## Stance changes       <!-- what changed your mind, and why; "none" is acceptable but must be stated -->
## Amendment revisions  <!-- withdrawn / revised / new amendments, numbered -->
## Final votes          <!-- one line per motion and per surviving amendment -->
```

3. Tally. A **second round is run only for motions still contested** (votes moved between
   rounds, or an objection is neither withdrawn nor answered by an adopted amendment) — and
   only the members party to the contest are re-dispatched, with the round-1 debate files.
   After round 2, votes are final regardless.

## Phase 4 — Votes and consensus rules

Tally into `board/votes.md`: a table of members × motions/amendments, then per-motion
outcomes.

- **Adoption threshold:** a motion or amendment passes at **≥⅔ of voting members** (≥4 of
  6). `approve-with-conditions` counts as approve **iff** its condition is satisfied by an
  amendment that passes; otherwise it counts as an objection.
- **Consensus** = every motion resolved with **zero sustained objections** (an objection is
  resolved when its holder withdraws it in debate or a passing amendment satisfies it).
- **No consensus** on a motion = record the majority outcome AND the dissent **verbatim**
  (the dissenter's own words, not your summary). Dissents are a first-class output — a maintainer
  rules on them; the board does not bury them.
- Ties and sub-⅔ majorities: the motion fails as proposed; record the split and the nearest
  variant that could pass, if the debate surfaced one.

## Phase 5 — Report and amended document

1. Write `board/board-report.md`:

```markdown
# Board report — <target> (<date>)
## Verdict            <!-- consensus / consensus-with-dissents / no consensus, one paragraph -->
## Vote table         <!-- members × motions -->
## Adopted amendments <!-- each: what changed, moved by whom, final tally -->
## Sustained dissents <!-- verbatim, attributed -->
## What the board could not settle  <!-- items needing a maintainer's ruling, with the live options -->
## Process notes      <!-- rounds run, escalations, anything that limits confidence -->
```

2. **Apply the adopted amendments to the target document** (version-bump its header, citing
   the board report). Amendments the board adopted are applied faithfully even where you
   disagree — note your own reservations, if any, in the report's process notes, clearly
   marked as the facilitator's and outside the vote.
3. Present to the maintainer who convened the board: verdict first, then adopted changes, then
   sustained dissents and unsettled items — those are their queue. The board concludes; it does not implement.

## Failure modes to guard against

- **Groupthink**: if all six Phase-1 positions agree on everything, say so skeptically in
  the report — unanimous independent convergence is possible but rare; check whether the
  charge's motions were too soft.
- **The facilitator's thumb**: your contested-points file and report must survive the test
  "would every member sign this as a fair account of what they said?"
- **Scope creep**: experts will propose redesigns; only motions and amendments get votes.
  Big new ideas go to the report's unsettled-items section as candidates for a future cycle.
- **Stale ground truth**: if debate reveals the target document misstates the codebase,
  fix-the-fact is not a motion — verify in source, correct the target, and note it.
