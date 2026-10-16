# HANDOFF — pointer index (shared file; several sessions run at once)

Each session keeps its own handoff file (`.claude/HANDOFF-<program>.md` or
`.superpowers/sdd/<program>/HANDOFF*.md`) and resumes only from that. This file only points.

- **Active programs:** none recorded yet (index created 2026-10-14). A session that starts a
  program adds one line here: program, its handoff path, owning session, one-line state.
- **Backlog of record:** GitHub issues on `stackumi/restactd`, ranked in the org Project
  [Stackumi roadmap](https://github.com/orgs/stackumi/projects/1) (`DEFERRED.md` is a frozen stub;
  old `D-` ids map in `docs/deferred-issue-map.md`).
