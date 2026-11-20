# Engineering Expert: debate round 2

Code cites are `origin/main` 7ed5ba4d unless marked.

## Responses
- **DX and AI Experts, D-1 (contest 1).** Your reasons for Option B rest on a credit path. dx: the debit "could never be credited back". ai: it "splits one ledger across two keys". F-r2-1 and the code show that the frame-principal tally is never credited either. `debit_storage` only adds (`quota.rs:646-653`), and `reset()` (:657-664) is the only thing that clears it. Both options therefore "only grow". What differs is whose cap fills:
  - Under B, a `runs_as=caller` receiver fills `anonymous`'s tally for the whole node, and every anonymous blob write on that node then gets `quota` until a restart. A `runs_as=owner` receiver fills the owner's own tally, which the 2026-11-05 ruling says a delivery never draws on.
  - Under A, the bytes land on that owner's webhook account.
  - A costs one line. HTTP frames buffer (D9), and callees cannot write (D7), so `let tenant` at `wasm_exec.rs:2625` is the only site. The T19 cell uses the existing `set_storage_cap` seam (`quota.rs:627`).
  - **Security Expert:** your R4 premise ("a delete would credit an account never debited") is the one F-r2-1 refutes. I ask you to reconsider.
- **Security Expert, R-1.** I keep registrant billing.
  - Option B has to carry a "fired by a delivery" taint and the account across the commit into the hook dispatcher on both backends (the Architect's coupling point).
  - B also needs a maintainer's reading of core:1739-1741 (the REST:ACT Expert's citation). A is zero code.
  - R-2's issue keeps your case open.
- **REST:ACT Expert, D7-1.** A conditional MUST cannot be asserted by conformance without a discovery member, and you dropped `service.httpVerbs`. A server that later buffers whole subtrees should advertise that with its own token, per this repo's discovery-gating rule. Option A stays.
- **REST:ACT Expert, C-1.** A deploy refusal is accurate, because the requirement can never be met in any HTTP frame. A warning deploys a verb whose declared `requires` can never be satisfied.
- **REST:ACT Expert, G-2.** "firings inside the gap are dropped (logged)" (`registrations.rs:64-65`). The subscriber pattern is therefore not exactly-once.
- **AI Expert, G-1.** As I read ADR-0045's amendment (:119-127), the per-owner lane and the "four host-wide" limit live in each node's pool. So on PostgreSQL a slow drain on one node does not stop another node from claiming the next due firing. With `set-at-if`, the drain is correct whatever the scheduler does.
- **AI and DX Experts, H-2.** Draft :289 says "A later call of a setter replaces the value an earlier call set". If the members are applied as setter calls, Option B is the draft's own rule, with no new refusal. H-1 B matches the strict-keys rule.
- **Architect, L-4.** A re-stamp that updates zero rows cannot tell a takeover in flight from one already accepted or released. A `503` is true in every case. Senders treat `409` and `503` alike (research-memo-A.md:47-48), and GitHub retries neither.
- **Architect and Security Expert, contest 19.** One in-flight resolve per owner bounds secret-mount I/O, not MAC CPU. While the key is cached (30 s), a forged-MAC flood on one owner's route resolves nothing and still computes one MAC per request. The half-permits cap is the bound on that, so keep it.
- **AI Expert, S-1 A (wording fix to item 12).** `management.rs:1035-1037` grants a declared `llm` by default: to every Wasm verb that imports it, and to every script verb on an llm-connector host. As worded, a JS receiver on such a host would be refused unless it states `llm=deny`. Fix: "the refusal keys on the effective grant, and its detail names `llm=deny`".

## Stance changes
1. **I-1: field digest → whole-record digest** (Architect, Security Expert).
   - A field list rots as `DeploymentRecord` grows (`store.rs:75` onwards: grants, ACLs, `paused`, `delegation`).
   - A whole-record digest mismatches only on a real write, which gives the in-process backend's one-snapshot behaviour.
   - Caveat: the digest must serialize `input_schema` and `output_schema` (`serde_json::Value`) canonically.
2. **C-2: "in, or beneath" → "in an HTTP frame"** (Architect).
   - `wasm_exec.rs:2529-2533` refuses any write by a function with `forbidden-side-effect`, before the consistency check at :2539.
   - Only functions run beneath an HTTP frame (D7). "Beneath" is therefore vacuous, and a test written to it would expect the wrong code.
3. **L-3: my max(wall, kill) + margin → the Security Expert's E + 30 s.** `RESTACT_PG_OP_TIMEOUT_MS` defaults to the statement timeout plus 5000, which is 35 s (`docs/configuration.md:64`). My constant margin undercounted the commit.
4. **CLI-2: → A-ai-1's three-part test** (Architect, research B1). Hyper's bodiless 400, 414 and 431 are not the verb's.
5. **CLI-4: `--llm allow` → absent.** The host's default already grants (`management.rs:1035`), and the CLI already has `--deny llm` (`cli/src/commands.rs:44`), so the flag would change nothing.
6. **G-3: "schedule or hook" → schedule only** (AI Expert). Hooks fire synchronously on in-verb writes (`docs/configuration.md:213`, ADR-0039), so a hook runs inside the sender's timeout.
7. **LO-3: → Option B** (REST:ACT Expert).
   - Exact bytes differ across url releases (servo/rust-url#1113) and across servers that send the verb's text.
   - A byte-exact conformance check fails compliant servers. That makes it a flake by dependency bump.
8. **W-2: A-restact-9 → B2**, weighed lightly. schema:127-130.

## Final votes
### Motions
- M1: approve (weighed lightly; W-1 A preferred)
- M2: approve (D7-1 A preferred)
- M3: approve-with-conditions: item 4 common text, item 3 common text, A-restact-3
- M4: approve-with-conditions: item 1 common text, A-security-5 (folded or separate)
- M5: approve-with-conditions:
  - the common text of items 9, 8 and 6;
  - item 12 S-1 (either option).
- M6: approve-with-conditions:
  - A-security-1;
  - item 2 common text with L-1 A (the fence carries the safety);
  - A-engineer-4.
- M7: approve
- M8: approve-with-conditions: item 17 common text
- M9: approve-with-conditions: item 5 common text, A-security-10, A-engineer-7
- M10: approve-with-conditions:
  - A-engineer-6 and A-engineer-7;
  - the common text of items 6 and 14.
- M11: approve
- M-final: approve-with-conditions:
  - **ADR:** the common text of items 1, 2 (with L-1 A), 3, 4, 5 and 9, plus A-security-1;
  - **plan, before T5a is dispatched:** A-engineer-4, A-engineer-6, A-engineer-7, and the common text of items 6 and 14.

### Merge texts
1. approve.
   - I-1 A; I-2 B.
     - B keeps the parent's D12 check as the detector of a `worker-integrity` breach.
     - A is acceptable only if "removed" drops just the silent second filter.
   - I-3 either.
   - I-4: `Retry-After: 1` approve; dx's detail approve.
2. approve.
   - L-1 A; L-2 B (C acceptable); L-3 C; L-4 B.
   - L-5: both sentences.
3. approve.
   - ID-1: A and B together. A is the drop at the swap. B is the skip keyed on the record, with its `403` cell, and costs one predicate on a record already resolved.
   - ID-2 A.
4. approve. C-1 A; C-2 A; C-3 approve.
5. approve. RQ-1 A. Stamp at the single record-save chokepoint, with one test cell per listed path. RQ-2, RQ-3, RQ-4 and RQ-5: approve.
6. approve. CLI-1 either; CLI-2 A; CLI-3 either; CLI-4 C; CLI-5 PR 6 (the header exists only once T21 has landed).
7. approve. H-1 B; H-2 B; H-3 approve.
8. approve. R-1 A. R-2: eng approve, ai approve, rst approve.
9. approve. D-1 A. `quota.rs` has no credit path: the only write to `storage` is `saturating_add` (:652), cleared only by `reset()` (:663). This is :633 and :644 at 2782b37e.
10. approve (lightly). W-1 A; W-2 B2.
11. approve. D7-1 A.
12. approve. S-1 A, with the wording fix above; S-2 B.
13. approve.
14. approve. CU-1 B. CU-2: never cut (`forge.rs:603-630` rebuilds the redeploy from discovery and carries no `http`).
    - CU-3, approve: A-security-1, the CI wiring, T10, T27's PR 5 half, T24, T25.
    - CU-3, object: A-merge-handle. Without it authors fall back on the setters, which is less convenient but not a hazard. A never-cut list should hold only items whose absence does harm.
15. approve.
16. approve. G-1 A; G-2 A; G-3 A; G-4 B.
17. approve.
    - LO-1: all three cells approve.
    - LO-2: sec's method is required. It is one join and an origin compare, and it closes the class.
    - LO-3 B.

### Contested (b)
1. D-1 A
2. R-1 A
3. D7-1 A
4. S-1 A; S-2 B
5. C-1 A
6. G-1 A; G-2 A; G-3 A; G-4 B
7. H-1 B; H-2 B
8. W-1 A; W-2 B2 (lightly)
9. Both, with A's decision read as the maintainer's approval of item 1.
10. A-dx-14. Its condition is the outcome, which admits A-ai-2r's envelope, and it extends `redirect_success` (`cli/src/mcp/tools.rs:1367-1388`).
11-17. As chosen under (a).
18. MUST, on test grounds (lightly).
19. Keep the cap. A second resolve for the same owner answers `503` with `Retry-After`, not a queue.
20. The REST:ACT Expert's expectation, `403 signature-invalid` with reason `missing-header`, pinned on both backends.

### Other ids
- A-architect-12: approve (its conformance clause read as LO-3 B)
- A-restact-15: approve
- A-security-14: approve
- A-security-15: approve
- A-dx-14: approve
- Single-author merges in items 10 to 17: as voted under (a).

### Dissent
If D-1 B passes: Option B bills a `runs_as=owner` receiver's blob bytes to the owner's own storage tally, which the 2026-11-05 ruling says a delivery never draws on. It also lets one sender exhaust `anonymous`'s tally for a whole node. The reason given for B was a credit path, and that path does not exist (`quota.rs:646-664`).
