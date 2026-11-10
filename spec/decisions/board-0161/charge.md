# Board charge: ADR-0161 and the #975 plan (2026-11-10)

Convened by Chris Byrd. The output feeds the final plan that Nathan Byrd reviews on restactd#975.

## Target
- **The ADR:** `/home/chris/code/restact/.claude/worktrees/fix-975/spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md` (branch feat/975-http-verbs, commit 6ea50f59). It covers HTTP-shaped verbs and webhook verification in the reference host.
- **The plan:** `/home/chris/code/restact/.superpowers/sdd/release-coord/975-plan.md`, with 26 tasks plus T4a and T7a, PR cuts, sizes, and recommendations on the draft's open items. Section 7 lists where the draft and the host disagree or the draft is silent.

## Materials
- **The draft:** the HTTP Verbs extension draft, `/home/chris/code/restact-specs-wt/975-http-verbs/draft-byrd-restact-http-verbs-00.md` (branch spec/975-http-verbs, stackumi/restact PR #90).
- **The coordinator's critical review (F1–F10):** `/home/chris/code/restact/.superpowers/sdd/release-coord/975-critical-review.md`. The architect has already amended the ADR for it.
- **Task tests and review notes:** in `/home/chris/code/restact/.superpowers/sdd/release-coord/`:
  - T3: `975-t3-tests.md`, `975-t3-review.md`.
  - T4: `975-t4-tests.md`, `975-t4-review.md`.
  - T18: `975-t18-tests.md`, `975-t18-review.md`.
  - These cover what is already built: T4's response rules and T18's schemes are approved; T3's switches and deploy parameters are being reworked after review.
- **Repo guidance:** `/home/chris/code/restact/CLAUDE.md` and `/home/chris/code/restact/host/CLAUDE.md`.
- **ADRs the target amends or cites:** under `/home/chris/code/restact/spec/decisions/`, read by heading: 0023, 0024, 0025, 0036, 0044, 0046, 0050, 0087, 0094, 0116, 0125, 0147, 0153, 0158.
- **The current code:** host/src, in the main checkout `/home/chris/code/restact`. Built work is in `.claude/worktrees/975-t3` (T3 with T4 merged) and `.claude/worktrees/975-t18`.

## Out of scope (rulings in force: comment if you must, but do not re-litigate)
- **Pre-release scope.** The feature ships before the public release (Nathan, 2026-11-10).
- **2026-11-05 security-review decisions.** A verified delivery runs as the anonymous principal, and a delivery is billed to a separate webhook account, never the owner's own.
- **F5 (Chris, 2026-11-10).** `verify=none` on a verify-gated verb that runs as its owner is refused unless the deploy restates `runs_as`. The post-release direction is a dedicated webhook principal. The exact wording is in scope (M5).
- **F6 (Chris, 2026-11-10).** An unfinished token's switch refuses boot in a release build. The mechanism is in scope (M9).
- **The wire.** The draft fixes it. The board may recommend draft changes as items for PR #90, but the ADR does not edit the draft.

## Motions
- **M1 (WIT shape).** Adopt plan item 1: a new `wit/http.wit` holding the draft's `request` and `response` interfaces, plus ten `-http-handler` worlds (one per existing world), with the host binding the superset. The direction for avoiding further world doubling goes to the post-release issue restactd#1302. This needs a maintainer's approval as a standard change; the board advises.
- **M2 (D7).** In v1 an HTTP verb composes functions only (refused at deploy and at run time). Buffering the whole subtree is deferred, and the draft gains a sentence saying a server MAY refuse such a verb.
- **M3 (D8–D10, D14, D15).** Adopt the execution model:
  - per-frame request and response state with explicit provenance (no thread-local);
  - an HTTP frame is always atomic, and a status ≥ 400 discards its writes and buffered events but still serves the body;
  - events are published only after the commit;
  - response building, idempotent replay, and the behaviour at the other entries (composition, registrations, accessors, the MCP facet).
- **M4 (D13, D17, D18).** Adopt the isolation and trust boundary:
  - the parent re-validates the worker's response;
  - signature verification runs only in the parent, after the body cap and before `invoke_http`;
  - the entry gate refuses a verify-gated record in every frame except a verified root.
- **M5 (D19, D20, D22 and F5).** Adopt the webhook account mechanics: the U+0001 key, billing, limits and the concurrency slot. Also adopt D22's deploy rules, including F5's refusal as written: an explicit `runs_as` of either value is required, not only `owner`.
- **M6 (D21 with F1, F4 and F10).** Adopt the replay guard:
  - the identity is the route, the reference and the computed MAC;
  - retention is the signed timestamp plus 360 s, or 72 h for github;
  - a per-owner sub-cap of a quarter of the host cap;
  - on Fs, `webhook-replay.log` with fdatasync on accept, joined to the checkpoint plan;
  - on PostgreSQL, a table using the database clock, with counts refreshed at most every 10 s;
  - the residual risks as stated (the crash window, github's 72 h, restore forgetting identities).
- **M7 (D17 with F2).** Adopt the resolved-key cache:
  - 30 s TTL for every backend, values held in `SecretValue`;
  - single-flight resolves under a 4-permit semaphore, with a 5 s negative cache;
  - refresh-on-mismatch, gated by `try_acquire`;
  - invalidation when the mount writes or deletes a key.
- **M8 (D11, D12).** Adopt:
  - the response rules, including F8: `Location` is sent as the url crate's serialization;
  - the request header ceiling: the draft's 14 default names, with `RESTACT_VERB_HTTP_REQUEST_HEADERS` only adding names and no way to remove one;
  - the fixed deny built from every identity header the host resolves;
  - an identity header equal to a default name leaves the ceiling with a boot log line rather than refusing boot.
- **M9 (D1–D3 with F6).** Adopt two strict switches from one source, the complete off switch (D3), and the release gate:
  - a per-token readiness constant;
  - a release build is identified by the absence of `debug_assertions`;
  - task T26 merges before the public release.
- **M10 (the plan).** Adopt the plan's task breakdown, its ordering, the PR cuts (PR 2 = T3 + T4 + T4a + T7a + T18 + T26) and its sizing (about 2,900 implementer turns over 30 dispatches). Also adopt the pre-agreed scope fallback: if time runs short, `verb-http-handler` ships first and `webhook-verification` follows as its own token.
- **M11 (names).** Adopt the names in the ADR's Names list (the draft's names for the tokens and variables, plus `RESTACT_WEBHOOK_MAX_BODY_BYTES`, `RESTACT_WEBHOOK_REPLAY_MAX` and `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER`), pending the maintainer's names decision.
- **M-final.** Adopt ADR-0161 and the plan as amended by the motions that pass.

## The maintainer's questions
1. Are there gaps or concerns the coordinator's review and the architect missed? In particular: multi-node behaviour, abuse economics for anonymous senders, and the TCB boundary under process isolation.
2. Is the plan's critical path realistic for a pre-release ship, and what would you cut first?
3. Which draft sentences should go to PR #90? Plan section 7 lists the candidates.

## Facilitator
The main session (release coordinator, session 53c705eb). Phase files are under `/home/chris/code/restact/.superpowers/sdd/release-coord/975-board/`.
