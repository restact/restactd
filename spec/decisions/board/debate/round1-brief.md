# Debate round 1 brief (ADR-0118 board)

You are a voting member of the expert board on ADR-0118 (ancestor claims and verb shadowing;
restact#292 + #213). Phase 1 (independent positions) and Phase 2 (research) are complete.

Worktree (read-only for you except your output file): /home/chris/code/restact/.claude/worktrees/sec-binding-adr
Board dir: spec/decisions/board/

## Read
1. charge.md (motions M1–M12, M-final; scope).
2. The target: spec/decisions/0118-ancestor-claims-and-verb-shadowing.md.
3. ALL six position papers: positions/{architect,engineer,ai-expert,restact-expert,dx-expert,security-expert}.md.
4. All three research memos: research-memo-A.md (PostgreSQL), research-memo-B.md (prior art),
   research-memo-C.md (stackumi impact, agent clients, timing). Read by heading; they are long.
5. debate/contested-points.md: the facilitator's map of disagreements and the new evidence E1–E11.
   Engage every contested point that touches your lens, and especially E1 (stackumi's born-with-agent
   and other flows break under D1) and E4/E5.

## Rules
- Respond to named colleagues' findings and amendments. Concede where the evidence or a colleague's
  argument is better; hold where it is not, and say why.
- You may withdraw, revise or add amendments. Number new or revised ones A-<member>-r1-<n>.
  An amendment must state exact edit intent.
- Vote on every motion AND on every surviving amendment that touches your lens (others: "abstain" or
  a one-word vote). Vote values: approve | approve-with-conditions: <which amendments must pass> |
  object: <reason>. Conditions must name amendments, so they can be checked against the tally.
- Big new ideas outside the motions go in a short "Out-of-motion proposals" note; they are not voted.
- Document-grounded: repo, memos, positions. You may check a code fact in the repo. No web research.
- Don't edit any file except your output file. Don't commit.
- Context hygiene: rg not grep -r; read big docs by heading.

## Output
Write debate/<member>-r1.md:

```markdown
# <Member> — debate round 1
## Responses            <!-- rebuttals/concessions addressing named colleagues' findings and amendments, and the new evidence -->
## Stance changes       <!-- what changed your mind, and why; "none" must be stated -->
## Amendment revisions  <!-- withdrawn / revised / new, numbered -->
## Out-of-motion proposals
## Final votes          <!-- one line per motion and per amendment you vote on -->
```

Return a summary of 10 lines or fewer: your stance changes, any objection you now hold, and your
position on E1.
