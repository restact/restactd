# Phase 1 brief: independent review (expert board, ADR-0118)

You are a voting member of the expert board. Your lens and standing conduct rules are in your
agent file.

1. Read the charge: `/home/chris/code/restact/.claude/worktrees/sec-binding-adr/spec/decisions/board/charge.md`.
   It names the target, the materials and motions M1–M12 plus M-final.
2. Read the target ADR and the materials that bear on your lens. Verify claims against the
   code in the worktree `/home/chris/code/restact/.claude/worktrees/sec-binding-adr` and the draft
   in `/home/chris/code/restact-specs`.
3. **Document-grounded only.** Use the repo and the provided materials; do no web research. Anything
   that needs the web becomes a research question. Do NOT read other members' position papers;
   independence is the point.
4. Write your position to
   `/home/chris/code/restact/.claude/worktrees/sec-binding-adr/spec/decisions/board/positions/<member>.md`
   (`<member>` = architect | engineer | ai-expert | restact-expert | dx-expert | security-expert),
   using exactly this template:

```markdown
# <Member> — position (Phase 1)
## Verdict summary        <!-- 3–5 sentences -->
## Proponent case         <!-- strongest honest case FOR, within your lens -->
## Adversarial case       <!-- strongest honest case AGAINST, within your lens -->
## Findings               <!-- numbered F1, F2, …; each with cited evidence (file:line) -->
## Research questions     <!-- max 5, concrete, answerable; for the board researcher -->
## Proposed amendments    <!-- numbered A-<member>-1, …; exact edit intent, not vibes -->
## Provisional votes      <!-- one line per motion: M<n>: approve | approve-with-conditions: … | object: … -->
```

5. Don't edit the ADR or any code. Don't commit.
6. Context hygiene: search with `rg` (never `grep -r` from the root; it crawls `target/`); use
   `graft callers`/`graft ask` for "who calls X"; read big docs by heading.
7. Return a summary of no more than 10 lines: verdict, your top 2 findings, and any objections.
