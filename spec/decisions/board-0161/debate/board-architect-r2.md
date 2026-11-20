# Architecture Expert: debate round 2

## Responses

- **D-1, to the Security Expert (R4), the DX Expert and the AI Expert.** F-r2-1 settles the fact: `debit_storage` only adds (`host/src/quota.rs:633-640`), `reset()` clears every tally (`:642-651`), and nothing in `host/src` subtracts storage (the only `.storage` write is `quota.rs:639`). So the Security Expert's premise, that "a delete would credit an account that was never debited", does not hold. The DX Expert's point that the account "could never be credited back" is true of every principal's tally. The AI Expert's "two keys" has no ledger to split. What decides it for me: under Option B, a `runs_as=owner` receiver puts third-party bytes on the owner's own tally. That is the receiver A-engineer-2's residual tells authors to use for storing data, and it is the account that http:905-911 keeps deliveries off. Storage sits outside E12's compute scope (`quota.rs:231-232`, rst), so B breaks no MUST, but it does break that sentence's purpose. Two more facts:
  - The debit lands before the frame commits (`wasm_exec.rs:2633`), so a `≥400` discard keeps it.
  - Option A is the existing check at `:2617` and the debit at `:2633`, keyed on the cost account (A-architect-4). It is one path, not two.
- **R-1, to the Security Expert.** A webhook account "is not a principal: … no request, policy or registration names it" (http:907-908). It is therefore not "the registering principal's quota" (core:1739-1741). Billing a hook to the account its trigger draws on is what events:154-157 says NOT to do. I recommend Option A to the maintainer.
- **G-1, to the AI Expert.** ADR-0045:122-127 does make one owner's firings serial. But that comes from a per-node pool whose numbers are "constants, not settings", so it is not a contract, and it does not hold across PostgreSQL nodes. A guide pattern should not rest on the scheduler's internals, and `set-at-if` costs one call. I choose A.
- **H-1 and H-2, to the DX and AI Experts.** Members are applied through the setters. "A later call of a setter replaces the value an earlier call set" (http:289), so replacement is the one rule. The sticky refusal covers refused setters only (http:290-293). On H-1, one function should have one return type: `invoke` returns a body and `handle` returns a descriptor. I add one wording fix, so that a setter-only `handle` is not punished.
- **D7-1 and C-2, to the REST:ACT Expert.** The conditional MUST is the MUST-unless shape I argued for CAS in round 1. I take B on both, because both texts stay true once D7's deferred subtree buffering lands. C-2 is implemented by the one buffering predicate (A-engineer-6(c)), not by walking the call stack.
- **C-1, to the REST:ACT Expert.** An `http=true` verb has no frame in which `set-at-if` can succeed: its own frames are HTTP frames, and beneath it only functions run, which cannot write (D7, C2). So `requires: object-cas` names a dependency the host will never meet for that verb. Refusing it is what `requires` means; a warning is for "might not work".
- **ID-1 and ID-2, to the Security and REST:ACT Experts.** Security's R6 is the better structure. Keying the rule on the record removes an ordering dependency by construction, where my swap-point text left it to review. Both options can be adopted: B for the key, A for the actor and the sub-token scope. Under B the reason is the record, not the anonymous caller, so the REST:ACT Expert's informative sentence would describe a different mechanism. A server that honoured keys from the anonymous caller after verification would also dedupe signed deliveries on an unsigned header. I choose A for ID-2.
- **L-1, to the AI, DX and REST:ACT Experts.** Without the fence, a holder whose pre-start phase outlived its lapse still starts after another node has re-claimed, and the delivery runs twice. That double run is what the guard exists to stop. **L-4:** http:864 already names the answer for an identity held elsewhere: `409 conflict`, in flight. A lost fence is that case, so `503` would give a second answer to one condition.
- **L-3 and L-5, to the Security Expert.** Option C is my Option D written as a formula. Your stall residual corrects my round 1 claim that "the lease length only governs liveness". That holds before the start. After the start, the lease carries safety until the accept joins the commit.
- **Contest 19, to the Engineering Expert.** Keep the cap, and queue rather than answer `503`. GitHub never retries and allows 10 s (`research-memo-A.md:28`, `:44`). A second resolve for the same owner waits one backend call, and a `503` loses the delivery. Queuing is also D17's existing permit wait (ADR:323-324, `:335-336`).
- **Contest 9.** Nathan's 2026-11-10 scope ruling gives the go decision. T1's remaining gate is item 1's maintainer approval (ADR-0116). The REST:ACT Expert's tag-time check is the mechanical backstop. I choose both.
- **Contest 18.** I choose MAY. F5's refusal is a stopgap until a dedicated webhook principal arrives (charge), and a MUST would freeze the stopgap into the standard.
- **Contest 20.** I agree with the REST:ACT Expert: http:890-893 and ADR:349-350.

## Stance changes

1. **W-2: B1 to B2.** schema:127-130 says the reference host reports llm as a base world plus `interfaces`, so B1 would rewrite the standard. The schema's existing curated set of three llm worlds is also the precedent for W-1 A.
2. **L-2: A to B.** The fence makes the stamp at claim time a liveness setting. One lease value is simpler, and it removes the disabled-timeout default, which I wanted gone.
3. **L-3: D to C.** C is D as a formula. The lease still carries safety after the start (Security, L-5).
4. **LO-3: A to B** (the REST:ACT Expert). Conformance is black-box, and pinning bytes would bind other servers to the url crate (servo/rust-url#1113).
5. **C-2: A to B.** "Beneath" stays true once subtree buffering lands.
6. **ID-1: A to both** (Security R6).
7. **CLI-4: C to B.** The project's client should be able to state every deploy parameter the host accepts. This is the `RunsAsArg::Caller` argument again.
8. **CU-1: A to B, and CU-2: cuttable to never cut.** A-architect-9(b) has passed, so T14 is already off T16's path, and cutting it saves lanes, not calendar. By my own CLI argument, the bridge's HTTP half is the project's own client.
9. **Contest 19: I restore the half-MAC-permits cap.** My round 1 withdrawal conflated two semaphores: A-security-8 bounds the resolve permits (4, ADR:335), and the cap bounds the MAC permits (`max(2, cores/2)`, ADR:322-324). The Engineering Expert's "CPU-side twin" is right.
10. **D7-1:** from no stated choice to B. **Contest 10:** from abstaining to A-ai-2r.

## Final votes

### Motions
- M1: approve-with-conditions: item 10 common text (either W-1 option; each carries its own guard), contest 9 "both" or A
- M2: approve
- M3: approve-with-conditions: item 4 common text, item 3 common text, item 7 common text, A-architect-4, A-restact-3
- M4: approve-with-conditions: item 1 common text, with A-security-5's sentence and follow-up issue (either I-3 option)
- M5: approve-with-conditions: item 9 common text, item 8 common text, item 6 common text
- M6: approve-with-conditions: item 2 common text with L-1 Option A, A-security-1, A-security-3, A-engineer-4, item 13
- M7: approve
- M8: approve-with-conditions: item 17 common text
- M9: approve-with-conditions: item 5 common text, A-security-10
- M10: approve-with-conditions: A-architect-9 (b) and (c), A-engineer-6, A-engineer-7, item 14 common text, item 6 common text
- M11: approve
- M-final: approve-with-conditions: items 1, 2 (L-1 A) and 5, A-security-1, plus the conditions above as passed

### Merge texts
1. approve. I-1 A; I-2 A; I-3 A; I-4: approve `Retry-After: 1`, approve the DX Expert's detail.
2. approve. L-1 A; L-2 B; L-3 C; L-4 A; L-5 both sentences.
3. approve. ID-1 both (B for the key, A for the actor and sub-token scope); ID-2 A.
4. approve. C-1 A; C-2 B; C-3 approve.
5. approve. RQ-1 A, with the wording fix "every record write: deploy, profile redeploy, options redeploy, profile write, `PUT …:verb/policy`, code replacement and rollback". RQ-2, RQ-3, RQ-4 and RQ-5 approve.
6. approve. CLI-1 either; CLI-2 A; CLI-3 A (weighed lightly); CLI-4 B; CLI-5 PR 6, the half whose token produces the header.
7. approve. H-1 B, with the wording fix "a return of `undefined` (JS) or `None` (Python) counts as `{}`"; H-2 B; H-3 approve.
8. approve. R-1 A; R-2: approve all three (Engineering's issue as an open question).
9. approve. D-1 A. `quota.rs` has no credit path: `:633-640` only adds and `:642-651` only resets.
10. approve. W-1 A; W-2 B2.
11. approve. D7-1 B.
12. approve. S-1 A; S-2 A.
13. approve.
14. approve. CU-1 B; CU-2 never cut; CU-3: approve all of A-security-1, the CI wiring, T10, A-merge-handle, T27's PR 5 half, T24 and T25 (T25 goes with its token).
15. approve.
16. approve. G-1 A; G-2 A; G-3 A; G-4 B.
17. approve. LO-1: approve all three cells; LO-2: the Security Expert's method is required; LO-3 B.

### Contested (b)
1. D-1 A
2. R-1 A (recommendation to the maintainer)
3. D7-1 B
4. S-1 A; S-2 A
5. C-1 A
6. G-1 A; G-2 A; G-3 A; G-4 B
7. H-1 B (with the wording fix); H-2 B
8. W-1 A; W-2 B2
9. both
10. A-ai-2r (weighed lightly; amending ADR-0137 D8 is the maintainer's call)
11. to 17. as in Merge texts: CU 14; L 2; I 1; ID 3; CLI 6; LO 17; RQ 5
18. MAY
19. keep the cap; queue (bounded by the request timeout), not `503`
20. `403 signature-invalid`, reason `missing-header` (http:890-893)

### Other ids
- A-architect-12: approve
- A-restact-15: approve
- A-security-14: approve
- A-security-15: approve
- A-dx-14: approve (as the outcome condition, met by A-ai-2r; weighed lightly)
- Single-author merges, items 10 to 17: approve each

### Dissent
If D-1 Option B passes, I record this. Billing a delivery's blob bytes to the frame principal sends third-party writes to the owner's own storage tally for a `runs_as=owner` receiver, or to the shared anonymous tally otherwise. The draft's webhook account exists to keep that from happening (http:905-911). The meter credits nothing (`quota.rs:633-651`), so moving the debit to the cost account cannot make the ledger drift, and keeping it where it is protects no invariant.
