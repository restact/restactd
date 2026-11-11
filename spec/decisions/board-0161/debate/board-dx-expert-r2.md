# Developer Experience Expert: debate round 2

## Responses

- **Security (R4), AI (M5) and Engineer, D-1.** My r1 case for B was that a storage debit "could never be credited back". F-r2-1 shows that holds for every principal: `debit_storage` only adds (`host/src/quota.rs:633-640`), and only `reset()` clears it (:642-651). So it is a write meter, like fuel. The Security Expert's "a delete would credit an account that was never debited" and the AI Expert's "splits one ledger" rest on a credit that does not exist. That leaves the user question: whose quota does a sender's write drain? Under A the answer is the same for every rate dimension, the webhook account. Under B, a flood of deliveries to a `runs_as=caller` receiver uses up `anonymous`'s tally on the node. I move to A.
- **REST:ACT, D7-1.** You are right that the refusal comes at deploy, with a named `400 invalid-call-graph` (ADR D7). That limits the harm of Option B, so B now satisfies my M2 condition. I still prefer A. A fixed refusal can later relax to "MAY admit" without breaking a deployed verb, but a MAY cannot tighten into a MUST. Contest 18 is the same argument, so I vote MUST.
- **REST:ACT, C-1.** "A call the verb may never make" does not hold for an HTTP verb. Every entry runs it in an HTTP frame (ADR D9 :176-178, D15 :286-298), so a declared `object-cas` need can never be met. A warning only reaches structured-first clients if `warnings` is forwarded (research C1). Refusing is the honest answer.
- **REST:ACT, CLI-3.** Your parity point is real. `restact call` reads discovery only without `--get`/`--post`, and it probes routes that the caller's discovery hides (`cli/src/commands.rs:593-615`). I add a wording fix to Option A, below.
- **AI, H-1/H-2.** On H-2, draft :289 says "A later call of a setter replaces the value an earlier call set". It makes stickiness only for a *refused* setter (:290-293). A member that conflicts with an earlier valid call is not a refusal. Option A would contradict the draft. On H-1, I keep the strict rule because it gives one contract per function name (`invoke` returns the body, `handle` returns the envelope), and because strict now can be relaxed later. Lenient now cannot be tightened.
- **AI, contest 10.** A-ai-2r meets my A-dx-14 outcome test. The status and `Location` are in `structuredContent` and in the lead text, so they reach all five C1 clients. And `{status: 204}` validates. One envelope per tool, with a declared schema, is better for an agent than a shape that depends on the status, with the schema demoted to prose. I take A-ai-2r. Your no-schema alternative is an acceptable maintainer fallback.
- **AI, CLI-2.** Your A-ai-1r makes the bridge use the three-part test. CLI-2 B would have `restact call` print "the verb answered 502" for a proxy's HTML page (B1). The bridge and the CLI should give one answer about the same response.
- **AI, G-3/G-4.** Lifecycle hooks are synchronous (`docs/configuration.md:213`). My A-dx-6(d) "or a lifecycle hook reacts to" therefore contradicts the guide's own rule. I take your text.
- **Engineer, CU-1.** Persuaded. T14 and T23 are off the critical path (plan :766), and the webhook token is the only cut that shortens it. Under S-1 A, refusing `llm=allow` is a condition, not a cut.
- **Engineer, contest 19.** I prefer a queue to `503`. GitHub never retries (A1), so a `503` caused by a same-owner key lookup is a lost delivery that the owner has to redeliver by hand.
- **Architect, I-1 and L-4.** "The worker runs exactly the record the parent resolved" is one sentence that the person debugging a `503` can hold. A partial digest needs a field list that has to keep pace with `HttpDecl`, and RQ-3 grows `HttpDecl`. On L-4, answering a lost fence as the guard's `InFlight` case does (`409 conflict`, draft :864) keeps the sender's triage table at three outcomes.
- **Security, ID-1.** A and B are compatible. The swap drops the actor, scope and key, and the idempotency layer skips any verify-gated record. B is the reading of D14's own sentence ("A verify-gated route ignores…").

## Stance changes

1. **D-1: from B to A.** Cause: F-r2-1 (no credit path).
2. **Contest 10: from A-dx-14 as primary to A-ai-2r.** Cause: it meets A-dx-14's outcome test with one shape per tool.
3. **G-3 to schedule only, and G-4 from A to B.** Cause: hooks are synchronous.
4. **CU-1: from D to B.** Cause: plan :766 and the Engineer's path arithmetic.
5. **I-1: from B to A.** Cause: one invariant instead of a field list.
6. **CLI-5: from PR 5 to PR 6.** Cause: no host emits the header before PR 6, so a PR 5 cell has nothing to test.
7. **M2: D7-1 B now satisfies my condition**, though I prefer A. Cause: the REST:ACT Expert's point about the refusal at deploy.
- Held after weighing: L-2 A. Option B's start-time lease can lapse during a long permit wait and give a spurious `409` under load.

## Final votes

### Motions
- M1: approve-with-conditions: item 10 with W-1 A, or W-1 B with W-2 B1 (maintainer)
- M2: approve-with-conditions: item 11; D7-1 A or B (not C); A-dx-6r
- M3: approve-with-conditions: item 3; item 4 with C-1 A; item 7 with H-2 B; A-restact-3; A-ai-1r; contest 10 by A-ai-2r or A-dx-14
- M4: approve-with-conditions: item 1, with I-4's detail
- M5: approve-with-conditions: item 6; item 9 (either D-1, prefer A); item 8 (prefer R-1 A); item 12 (either S-1, prefer A); A-dx-2r, A-dx-7r, A-dx-8, A-ai-4, A-ai-5r, A-ai-10r
- M6: approve-with-conditions: A-security-1r; item 2 with L-1 A; A-security-3; A-engineer-4r; item 13; item 16; A-dx-9r
- M7: approve
- M8: approve-with-conditions: A-dx-4r; A-dx-6r; item 17
- M9: approve-with-conditions: item 5 with RQ-4; A-dx-5; A-dx-12r; A-security-10r
- M10: approve-with-conditions: item 6; item 14 with CU-2 "never cut"; A-engineer-6, A-engineer-7, A-ai-16r, A-ai-18r
- M11: approve-with-conditions: A-dx-11
- M-final: approve-with-conditions:
  - before `verb-http-handler` switches on: items 1, 5 and 7, item 6's PR 5 half, A-dx-4r, A-dx-5, A-ai-4, and contest 10's outcome;
  - before `webhook-verification` switches on: A-security-1r and items 2, 3, 13 and 16;
  - plus A-dx-6r, -7r, -9r, -10, -11 and -12r, or each recorded as an issue with a rationale.

### Merge texts
1. approve. I-1 A; I-2 either (weighed lightly); I-3 A; I-4 `Retry-After: 1` approve. The detail is approved, with a wording fix that is accurate under I-1 A: "the verb's deployment changed while this request was starting; retry".
2. approve. L-1 A, including the token-scoped accept/release and the `claim-lost` audit line; L-2 A, with arc's "or a fixed default when the timeout is disabled"; L-3 A; L-4 A; L-5 both sentences.
3. approve. ID-1 both; ID-2 A.
4. approve. C-1 A; C-2 B; C-3 approve.
5. approve. RQ-1 A; RQ-2, RQ-3, RQ-4 and RQ-5 approve.
6. approve. CLI-1 either. CLI-2 A. CLI-3 A, with the wording fix: "refused locally with the declared list when discovery lists the verb; sent as given otherwise (`--get`/`--post`, or a verb absent from the caller's discovery)". CLI-4 B, which reads as C under S-1 A. CLI-5 PR 6.
7. approve. H-1 B; H-2 B; H-3 approve.
8. approve. R-1 A (weighed lightly); R-2: eng's issue, ai's maintainer reading and rst's "cannot exhaust" sentence each approve.
9. approve. D-1 A. On `quota.rs:646`: no credit path (`quota.rs:633-651`, F-r2-1).
10. approve. W-1 A; W-2 B1. Under B, one reporting rule for every gated interface; it edits the schema's "the reference host does" clause (schema:127), so it goes to a maintainer.
11. approve. D7-1 A.
12. approve. S-1 A; S-2 B.
13. approve.
14. approve. CU-1 B (A also satisfies me while CU-2 holds). CU-2 never cut. CU-3: A-security-1, the CI wiring, T10, A-merge-handle, T27's PR 5 half, T24 and T25 (with its token) each approve. If CU-1 A passes, one line: "While T14 is cut, T24 shows Rust authors the cargo-component world."
15. approve.
16. approve. G-1 A; G-2 A; G-3 A; G-4 B.
17. approve. LO-1: all three cells approve. LO-2: sec's re-parse is required, weighed lightly; it is what makes `/\evil.example` fail by construction. LO-3: B.

### Contested (b)
1. D-1 A
2. R-1 A
3. D7-1 A
4. S-1 A; S-2 B
5. C-1 A
6. G-1 A; G-2 A; G-3 A; G-4 B
7. H-1 B; H-2 B
8. W-1 A; W-2 B1
9. both (A's merge gate and A-restact-8(3)'s tag-time check)
10. A-ai-2r; ai's no-schema alternative is an acceptable maintainer fallback
11-17. as in Merge texts
18. MUST
19. keep the half-permits cap; queue, not `503` (weighed lightly)
20. no position; the Security Expert's call
21. A-architect-12 approve; A-restact-15 approve; A-security-14 approve; A-security-15 approve; A-dx-14 approve (its outcome test, met by A-ai-2r); the single-author merges in items 10-17 approve, as voted above

### Other ids
- A-architect-8 approve; A-restact-8(3) approve; A-restact-7r items 5, 7 and (e) approve, as recommendations to a maintainer.

### Dissent
- If CLI-2 Option B passes, `restact call` will tell an operator that the verb answered a proxy's `502` page or hyper's bodiless `400` (research B1), and the CLI and the bridge (A-ai-1r) will disagree about one response. I would record that as a defect to fix before `verb-http-handler` switches on.
- If H-2 Option A passes, the ADR contradicts draft :289-293, where only a refused setter is sticky.
