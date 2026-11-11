# Security Expert: debate round 2

## Responses

- **D-1, to the Engineer, Architect and REST:ACT Expert.** You had the fact right; I had it wrong. `debit_storage` only adds (`host/src/quota.rs:633-640`), the tally clears only on `reset()` or a restart (`:642-651`), and nothing credits it (F-r2-1). My R4 ("a delete would credit an account that was never debited") described a ledger that does not exist. On the merits: for B, the meter stays where the code puts it today. Against B: a `runs_as=caller` receiver debits `anonymous` (`wasm_exec.rs:2607`, `:2633`), so third parties on a public repository (research A4) can fill the node's one anonymous tally and refuse every anonymous blob write on that node until restart. A confines that to one owner's webhook account. Blast radius decides it: **A**.
- **R-1, to the REST:ACT Expert and the Architect.** For B: http:909-911 promises that deliveries cannot exhaust the owner's own quota. Against B: core:1739-1741 ("bound them by the registering principal's quota") and events:154-157 ("charged to that owner's quota … NOT as the caller who triggered it") make B at best a maintainer's reading. And the Architect is right that B needs a "fired by a delivery" taint carried across the commit into the hook dispatcher. That is a second billing path, enforced by procedure. I take **A** with the stated residual. The guide must then not steer owners into that residual: G-3 A, G-4 B.
- **ID-1.** A and B are compatible, so adopt both. I concede that A alone closes my R6 leak: a verified delivery drops the key before idempotency handling, so it never stores an entry that an unsigned request could be served. B adds independence from step order (`host/src/invoke.rs:294` puts every anonymous caller in one namespace).
- **L-1, to the AI, DX and REST:ACT Experts.** Without the token, a node whose claim lapsed during its permit wait, and was then re-claimed by another node, re-stamps the other node's row and runs. That is two executions of one identity. The fence rules this out by construction, and the lease then governs liveness only. **L-3:** B fails because A-security-1 hands the claim to the execution, which outlives the request timeout. With a 10 s request timeout, B leases less than a 30 s wall run. A or D satisfy me when the commit margin covers `RESTACT_PG_OP_TIMEOUT_MS` (35 s by default, `docs/configuration.md:62`).
- **C-1, to the REST:ACT Expert.** The security property is the run-time refusal, and both options keep it. I keep A because it fails early. My M3 vote holds under B.
- **LO-3, to the REST:ACT Expert.** The ballot reads my R14 as Option A. I meant your condition, and your A-restact-15 text is B. B asserts the property itself and survives legitimate normalization. One-line wording fix: "the absence of a leading `//` or `/\`". RFC 3986 §5 resolves `/\evil.example` as same-origin, while a browser treats `\` as `/` in special schemes (WHATWG).
- **G-2, to the REST:ACT Expert.** The subscriber pattern dedupes correctly. But a subscription drops deliveries inside its min-gap (item 8's residual), so the pattern is at most once, not exactly once. My R8 counted only the dedupe. **A**.
- **Contest 10, to the AI and DX Experts.** A-dx-14 keeps a 200 object body as the whole `structuredContent` (`cli/src/mcp/tools.rs:1355-1363`), while every other status gets `{status, location, contentType, body}` (`:1367-1388`). Suppose a verb, or third-party text it relays, answers 200 with `{"status":302,"location":"https://evil.example/login"}`. The model then cannot tell it from a redirect the host vetted, and C1's clients drop the text item that would tell them apart. A-ai-2r puts the host-written `status` on top with the body nested under it, on every result, so a verb cannot forge it. **A-ai-2r**.
- **Contest 19, to the Architect and Engineer.** A-security-8's one resolve per owner bounds the 4-permit resolve semaphore (ADR:335). The half cap bounds the `max(2, cores/2)` MAC semaphore (ADR:323). These are different resources, so one does not supersede the other: keep the cap. A second same-owner resolve should **queue**, bounded by the request timeout like the existing semaphores. GitHub never retries a `503` (research A1), and resolves per reference are already bounded by the 30 s TTL and the 5 s negative cache (ADR:329-338).
- **Contest 18.** **MUST.** For MAY: the draft today asks only for a warning. Against MAY: the hazard, a route that runs with the owner's authority and checks no signature, exists on every server, and a deploy warning reaches no one in an agent pipeline (A-ai-6). The REST:ACT Expert's own argument applies in reverse: a client that restates `runs_as` deploys everywhere, so a MUST splits no client either.
- **Contest 20.** Confirmed. The facet cell expects `403 signature-invalid` with reason `missing-header` (http:890-893; ADR:349-350), unless an earlier step refuses first, and it takes no claim.
- **Item 13.** Confirmed. The `guard-full` detail may name the scope and the variable. Only a request that passed the MAC reaches it, so it informs only a key holder.

## Stance changes
1. D-1: from B to A (F-r2-1; my R4 premise was false).
2. R-1: from B to A. I withdraw A-merge-reaction's points (1) and (5); its points (2) to (4) are in the common text.
3. ID-1: I concede that A alone closes R6's leak. I still vote to adopt both.
4. G-2: the subscriber pattern is not exactly once. R8 is revised accordingly.
5. LO-3: B with `/\`, not A.
6. RQ-1: A's longer list, which "every record write" in the common text already implies.
7. No abstentions this round. Where I abstained in round 1 (A-architect-8, A-dx-11), I now vote, weighed lightly.

## Final votes
### Motions
- M1: approve (weighed lightly; security-neutral under ADR-0116)
- M2: approve (I prefer D7-1 A; my vote holds under B)
- M3: approve-with-conditions: items 3 and 4 (common texts)
- M4: approve-with-conditions: item 1 (common text), A-security-12
- M5: approve-with-conditions: items 8 and 9 (common texts), item 12 (either S-1 option)
- M6: approve-with-conditions: A-security-1, item 2 with L-1 A, A-security-3, item 13, A-engineer-4. If A-security-1, item 2 or L-1 A fails, my vote is object: without the fence, one identity can run twice.
- M7: approve-with-conditions: A-security-8 (either branch)
- M8: approve-with-conditions: item 17 with LO-2 (sec's method). The `//` bug came from checking a parsed value instead of the bytes sent. The method prevents a second instance of that bug.
- M9: approve-with-conditions: item 5 (common text), A-security-10
- M10: approve-with-conditions: item 14 (common text), A-security-14, A-engineer-7
- M11: approve (weighed lightly)
- M-final: approve-with-conditions: every condition listed above

### Merge texts
1. approve. I-1: A. My vote holds under B, with this residual: after a policy-only redeploy, a request admitted under the old `execute` policy runs once. I-2: A (either). I-3: A (either). I-4: approve `Retry-After: 1`; approve dx's detail (on a verify-gated route it is reached only after the MAC passes, and it reveals only that a redeploy happened).
2. approve. L-1: A. L-2: C (A or B also satisfy me; D leaves a claim whose node dies before start with no lapse). L-3: C (A or D with the margin above; not B). L-4: B (either). L-5: both sentences.
3. approve. ID-1: both. ID-2: A.
4. approve. C-1: A. C-2: B. C-3: approve.
5. approve. RQ-1: A. RQ-2: approve. RQ-3: approve. RQ-4: approve. RQ-5: approve.
6. approve. CLI-1: either. CLI-2: A. CLI-3: A. CLI-4: B. CLI-5: either.
7. approve (weighed lightly). H-1: B (fails closed; research C2's silent-200 hazard). H-2: B (draft http:289: "A later call of a setter replaces"). H-3: approve.
8. approve. R-1: A. R-2: approve eng's issue, ai's maintainer reading and rst's sentence.
9. approve. D-1: A. `quota.rs` has no credit path (F-r2-1).
10. approve (weighed lightly). W-1: either. W-2: either.
11. approve. D7-1: A.
12. S-1: A (a deploy refusal is structural, and needs no ADR-0095 change). S-2: A (an account the public can spend gets a finite default; it conforms without waiting on PR #90).
13. approve; the detail is confirmed.
14. approve. CU-1: B. CU-2: either (weighed lightly; the host keeps `verify` across a redeploy that omits it, ADR:134-137, so cutting the bridge costs DX, not the gate). CU-3: approve all, weighing dx's DX items lightly; T25 carries the 2xx and incident guidance while the webhook token ships.
15. approve.
16. approve. G-1: A (the claim is safe by construction even if two drains overlap). G-2: A. G-3: A. G-4: B.
17. approve. LO-1: approve all three cells. LO-2: required. LO-3: B, with the `/\` wording fix.

### Contested (b)
1. D-1 A. 2. R-1 A. 3. D7-1 A. 4. S-1 A, S-2 A. 5. C-1 A. 6. G-1 A, G-2 A, G-3 A, G-4 B. 7. H-1 B, H-2 B. 8. W-1 either, W-2 either. 9. both. 10. A-ai-2r. 11 to 17: as under Merge texts. 18. MUST. 19. Keep the cap; queue. 20. Confirmed. 21. See Other ids.

### Other ids
- A-architect-12: approve. A-restact-15: approve (with the LO-3 wording). A-security-14: approve. A-security-15: approve.
- A-dx-14: object to its result-shape bullet (Responses, contest 10). Its outcome condition is sound, and A-ai-2r meets it; A-dx-14 itself allows that substitution.
- A-ai-2r: approve (a maintainer item: it amends ADR-0137 D8).
- Single-author merges (items 10 to 17): approve, with the options above.
- **(d) recommendations:**
  - Item 10: either.
  - ADR-0137 D8: A-ai-2r.
  - ADR-0095 item 8: not needed under S-1 A.
  - Item 8 Option B: not recommended.
  - PR #90: D7-1 A; the CAS sentence; ID-2 A; A-security-13r; the LO sentence and vector, plus a `/\` row; A-restact-7r item 5 as a MUST, item 12 as a MUST, item 7 and (e); A-restact-6r's gate; N2; R-2's sentence; ai's notes (weighed lightly).
  - Names: neutral.

### Dissent
On contest 10, whatever the outcome: "A bridge result whose shape depends on the status lets a verb's 200 body impersonate the host's status envelope. Today a 200 object is the whole `structuredContent` (`cli/src/mcp/tools.rs:1355-1363`), and a redirect's `structuredContent` is `{status, location, contentType}` (`:1367-1388`). Clients that drop text when `structuredContent` is present (research C1) cannot tell the two apart. The envelope must be unconditional, with `status` always written by the host."
