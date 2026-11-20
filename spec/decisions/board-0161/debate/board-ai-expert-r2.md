# AI Expert: debate round 2

## Responses

- **Facilitator F-r2-1, and Security R4, on D-1.** My round 1 vote for A-engineer-2's storage row rested on "splits one ledger across two keys", which assumes a later delete credits someone. Nothing does: `debit_storage` only adds (quota.rs:633-640), `reset` only clears (quota.rs:644-652), and no line in quota.rs subtracts from `storage`. Under B, a `runs_as=caller` receiver's bytes land on the shared `anonymous` tally, which never shrinks before a restart. One owner's sender can then fill it for every anonymous-writing receiver on the node. I move to A.
  - Note for the facilitator, not a motion: the storage refusal detail says "delete objects or blobs to free budget" (quota.rs:159-160). That is false for this meter. An agent that follows it deletes data and is refused again. Please file it as an issue.
- **Security R5 (R-1).** I hold A.
  - B bounds fuel and calls for owner hooks. It does not bound model spend: an owner hook's `llm` rows go to the connector budget's `bySubject[<runs-as principal>]` (ADR-0095:380-381) under either option.
  - What protects spend is item 16, which keeps model work off hook paths. B is a defensible reading, and the maintainer rules on it (d).
- **DX (H-1, H-2).** On H-2 you are right. Draft :289 says "A later call of a setter replaces the value an earlier call set", and the sticky refusal there covers a *refused* setter, not a conflicting value. I move to B.
  - On H-1 I also take your error rule. In research C2, Cloudflare Workers answer a non-`Response` return with a TypeError (research-memo-C.md:161), and that is the nearest analogue to an opt-in `handle`.
  - My opinion, not research: Python authors carry Flask's `return body, 404` habit. Under H-1 A that tuple becomes a JSON array body with a `200`, a wrong answer that nothing reports.
- **DX's A-dx-14 against my A-ai-2r (contest 10).** I adopt A-dx-14.
  - Both meet my invariant: the status and the `Location` appear in `structuredContent` and in the text, never in `_meta` alone (research-memo-C.md:28-43).
  - A-dx-14 changes accepted ADR-0137 D8 less. A 200 object body keeps D8's shape, and its envelope is the one `redirect_success` already emits (cli/src/mcp/tools.rs:1367-1388), so agents have seen it before.
  - Residual (opinion, not a condition): a 200 body whose keys are `status` and `location` looks like the envelope, and only a non-200 result gets the text lead.
- **Architect, Engineer, DX and Security (G-1).** I concede.
  - My "serial drain" relied on ADR-0045's one-firing-per-owner lane, but that pool is in-process (ADR-0045:115-127). Two of one owner's schedules can therefore fire on two PostgreSQL nodes at once.
  - An agent that tests its drain by calling it directly also races the tick, and agents test that way routinely.
  - A one-line wording fix is in the merge-text votes below.
- **REST:ACT (G-2, C-1).**
  - G-2: a subscriber cannot be "the exactly-once one", because firings inside `RESTACT_SUB_MIN_GAP_MS` are dropped (docs/configuration.md:209). Some events never reach it.
  - C-1: a deploy warning reaches a model only if the bridge copies it into text (A-ai-5r(c)), and every call of that verb fails at run time anyway. A refusal at deploy is the first signal an agent can act on.
- **Engineer (CLI-2).** I move to A. Under B, a proxy's 502 page or axum's text/plain 400 (research B1) prints as the verb's own answer, and an agent goes off to edit verb code that never ran. The CLI should apply the bridge's three-part test (A-ai-1r).
- **Architect (RQ-1, CU-2).**
  - RQ-1: I move to A. The common text says "every record write", and B's list omits the options redeploy (A-ai-4, forge.rs:543-627).
  - CU-2: A-ai-18r(a) passed 6/6 and ties the HTTP token's readiness flip to T23's HTTP half. Cutting that half therefore means not flipping the token.
- **L-2, L-3, L-4.**
  - L-2: I drop D. With no claim-time stamp, a node that dies between claim and start leaves a PostgreSQL row that never lapses.
  - L-3: I move from my B to A. The request timeout can be disabled, which is the reason D21's special case existed; the wall limit cannot.
  - L-4: A. Draft :864 makes a duplicate in flight `409 conflict`, and a node whose fence was lost holds exactly such a duplicate.

## Stance changes

1. D-1: from B to A. Cause: F-r2-1; my round 1 drift premise was false.
2. H-1: from A to B. H-2: from A to B. Cause: draft :289; research C2's Cloudflare row.
3. Contest 10: from A-ai-2r to A-dx-14. A-ai-2r stays acceptable.
4. G-1: from B to A. Cause: ADR-0045's pool is per node; agents invoke their drains directly.
5. CLI-2: from B to A, for consistency with A-ai-1r. Cause: research B1.
6. RQ-1: from B to A. Cause: the options redeploy.
7. Lapse: I accept L-1 A. L-2 moves from D to B, and L-3 from B to A.

## Final votes

### Motions

My conditions hold under every option on the ballot unless a line says otherwise.
- M1: approve-with-conditions: item 10 is restated to the maintainer with the corrected facts. Any W option satisfies this; I prefer W-1 A. Weighed moderately.
- M2: approve
- M3: approve-with-conditions: item 4 with C-1 A; item 3 (ID-1 A, or both); item 7 (either H option; I prefer B and B); A-ai-1r; A-dx-14 or A-ai-2r; A-restact-3
- M4: approve-with-conditions: item 1 (any I option); A-security-5, folded or separate
- M5: approve-with-conditions: A-ai-9r with S-1 A; A-ai-10r; item 8's common text (R-1 either); item 6; A-ai-5r. D-1 A is my preference, not a condition.
- M6: approve-with-conditions: A-security-1; item 2 with L-1 A; A-security-3; item 16
- M7: approve (weighed lightly)
- M8: approve
- M9: approve-with-conditions: item 5; A-ai-18r; A-security-10
- M10: approve-with-conditions: item 6; A-ai-4; A-ai-5r; A-ai-15r; A-ai-16r; A-ai-18r; A-engineer-6; A-engineer-7
- M11: approve (weighed lightly)
- M-final: approve-with-conditions: the union of my M1 to M10 conditions above

### Merge texts

1. approve. I-1: either (lean A: "any record change" is one rule to test). I-2: A. I-3: either. I-4: approve `Retry-After: 1`; approve dx's detail.
2. approve. L-1: A, with sec's token-scoped accept and release. L-2: B. L-3: A (C is A with the margin named; acceptable). L-4: A. L-5: adopt both sentences.
3. approve. ID-1: both. B's record-keyed predicate governs the idempotency layer, because every delivery shares the `anonymous` cache namespace (invoke.rs:294, sec R6). A's drop governs what the verb sees. ID-2: A.
4. approve. C-1: A. C-2: B. C-3: approve.
5. approve. RQ-1: A. RQ-2: approve. RQ-3: approve; a missing token should answer `501`, not `403`, so an agent reads it as a server gap. RQ-4: approve. RQ-5: approve.
6. approve. CLI-1: either. CLI-2: A. CLI-3: A. CLI-4: C. CLI-5: PR 6, because the replay header exists only once the guard ships.
7. approve. H-1: B. H-2: B. H-3: approve.
8. approve. R-1: A. R-2: approve eng's issue, approve ai's maintainer reading, and approve rst's "cannot exhaust" scoping sentence; the last is the honest claim.
9. approve. D-1: A. Credit path at quota.rs:646: none (quota.rs:633-640 adds; :644-652 clears on reset).
10. approve. W-1: A. W-2, under B: B1. One naming convention for agents beats two, and B1's edit to schema:128's "the reference host does" clause goes to the maintainer.
11. approve. D7-1: A.
12. approve. S-1: A. S-2: either.
13. approve
14. approve. CU-1: B. CU-2: never cut. CU-3: approve A-security-1; approve the CI wiring; approve dx's list, reading T24 and T25 as never cut while their token ships.
15. approve
16. approve, with a one-line wording fix to G-1 A: "each item is claimed with `set-at-if` (the pattern needs `object-cas`, which `atomic-invocation` withdraws; docs/configuration.md:210)". G-1: A. G-2: A. G-3: A, because hooks are synchronous (docs/configuration.md:213). G-4: B.
17. approve. LO-1: approve `/%2e%2e//evil.example`, `/%2E//evil.example` and `/\evil.example`. LO-2: sec's re-parse method is required. The `Location` reaches the model as text, and agents follow URLs they read. LO-3: B (weighed lightly).

### Contested (b)

1. D-1 A
2. R-1 A (maintainer rules)
3. D7-1 A
4. S-1 A; S-2 either
5. C-1 A
6. G-1 A; G-2 A; G-3 A; G-4 B
7. H-1 B; H-2 B
8. W-1 A; W-2 B1 (maintainer)
9. both: T1 waits for the go decision, and the tag-time check guards ADR-0116's freeze.
10. A-dx-14; A-ai-2r acceptable. Recommendation to the maintainer: this amends ADR-0137 D8 for an HTTP verb's non-200, `Location` or empty results only.
11 to 17. As in the merge texts above.
18. MUST (weighed lightly). An agent steered into clearing `verify` on an owner-run verb meets the same refusal on every server, and a cheat-sheet then teaches one rule.
19. Keep the half-permits cap: MAC CPU is a separate resource from key resolves. A second same-owner resolve answers `503` with `Retry-After`.
20. Defer to sec's confirmation; no AI-lens stake.
21. See Other ids.

### Other ids

- A-architect-12: approve (its conformance clause as LO-3 decides)
- A-restact-15: approve
- A-security-14: approve
- A-security-15: approve
- A-dx-14: approve
- A-merge-worlds: approve
- A-merge-d7: object. Its PR #90 sentence is D7-1 B; I approve its host text under item 11.
- A-merge-webhook-spend: object. It makes S-1 B primary, and I require S-1 A.
- A-merge-rate: approve
- A-merge-cuts: approve (common text; options as above)
- A-merge-multinode: approve
- A-merge-receiver-guide: approve, as amended by G-1 A

### Dissent

If v1 admits `llm=allow` on a verify-gated verb, I dissent. Senders re-sign their retries, so each retry is a new identity that passes the guard and pays for the model again (research A2). An HTTP frame has no race-free dedupe (item 4). Under process isolation every completion is refused (ADR-0095:498-501), so every delivery answers `503`, and every retrying sender retries it (research A1). The owner-scheduled drain offers the same capability at the owner's own rate and under the owner's own budget.
