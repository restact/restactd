# Debate round 2 brief (ADR-0118 board)

You are a voting member of the expert board on ADR-0118 (ancestor claims and verb shadowing,
restact#292 and #213). This is the **final** round. After it, votes are final.

The worktree is /home/chris/code/restact/.claude/worktrees/sec-binding-adr, and the board directory is
`spec/decisions/board/`. It is read-only for you, except for your output file.

## Read
1. `debate/r1-tally.md`: the neutral tally of round 1, with the vote tables, provisional outcomes,
   contested items and fact-check flags.
2. `debate/round2-ballot.md`: the questions this round decides (B1–B29), with the per-member party map.
   C1–C8 are Chris's to rule on, so you may add a one-line recommendation but do not vote on them.
3. `debate/fact-check-r1.md`: the researcher's settlement of the facts members disputed in round 1
   (PG probe plans, stackumi's `requireOwned`, #370 parent/worker authority, the `ws/<name>`
   squat, literal-count ranking). **These facts are settled. Argue from them, not against them.**
4. `debate/downstream-merged.md`: one merged Downstream text with labelled variants. It is ballot item
   B9.
5. The round-1 papers of the colleagues you contest each item with (`debate/<member>-r1.md`), at the
   cited lines. Read them by heading.

## Rules
- **Engage only the items you are party to** (see the ballot's party map). For each one, answer the
  opposing party's strongest point, then either concede or hold and say why. A colleague's round-1
  argument may already have persuaded you, and conceding is a good outcome.
- **Vote on EVERY ballot line, B1–B29.** For the items you are not party to, a one-word vote is enough.
  - Vote values: `approve`, `object: <reason>`, or for a multi-option item the option label. Use
    `abstain` only if the item is truly outside your lens.
  - `approve-with-conditions` is allowed only when the condition names ballot items or amendments
    that are themselves on this ballot.
- **Then give your final vote on each motion M1–M12 and M-final.** Base it on the ballot outcomes you
  expect, and state any condition as ballot ids.
- **No new amendments.** You may refine wording only of an amendment you authored, when that
  dissolves a contest. Mark it `A-<member>-r2-<n>`, with the exact text.
- If you still object to anything, write the objection as a **dissent you would want quoted verbatim**
  to Chris. Keep it to 5 lines or fewer, in your own words.
- Ground every claim in documents only: the repo, the memos, the papers and the fact-check. No web
  research.
- Edit no file except your output file, and commit nothing.
- Search with rg, never `grep -r`, and read big docs by heading.

## Output
Write `debate/<member>-r2.md`:

```markdown
# <Member> — debate round 2
## Contested items        <!-- one subsection per item you are party to: response, concede/hold, reason -->
## Ballot                 <!-- one line per B1–B29 -->
## Final motion votes     <!-- M1–M12, M-final -->
## Dissent (verbatim)     <!-- or "none" -->
## Recommendations to Chris  <!-- optional, one line per C-item -->
```

Return a summary of 8 lines or fewer, covering what you conceded, any dissent you hold, and your M-final vote.
