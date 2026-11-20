# REST:ACT Expert: debate round 2

Grounding: the r2 facts, ballot and tally, the r1 files, main 2782b37e, PR #90 drafts e7e269a ("http", "core").

## Responses

**D-1 (Security R4, AI, DX).** The fact is settled: `debit_storage` only adds (`host/src/quota.rs:633-640`), and
only `reset` clears it (`:642-650`). R4's "a delete would credit an account that was never debited" and the AI
Expert's "splits one ledger" describe a credit that does not exist. DX's "only grows until it refuses everything"
holds for every tally today, so it does not tell A from B. What does tell them apart is whose writes get refused:
- Under B, a `runs_as=caller` receiver debits `anonymous`, the tally the anonymous data plane uses too
  (`data_plane.rs:323`). One sender can then refuse every anonymous binary write on that node until a restart.
- Under `runs_as=owner`, B debits the owner's own account, which http:906-911 keeps deliveries away from.
- Under A, the damage stays in one owner's webhook account. I hold A.
- Not an amendment: the detail at `quota.rs:159-160` ("delete objects or blobs to free budget") promises the
  missing credit, which likely seeded round 1's split.

**R-1 (Security R5).** *For B:* the registrant still pays; D20 only picks which of its accounts. *Against:* a
webhook account "is not a principal" (http:908-909); core:1740 bounds server-initiated runs "by the registering
principal's quota"; E12 reaches only the call tree beneath an invocation (core:385-386), and a hook is a separate
root; and a delivery taint would have to cross the commit into the hook dispatcher (board-architect-r1.md:160-162).
I hold A. B needs a maintainer's standard text first (d).

**D7-1 (Engineering, DX, AI).** The Engineer moves me: "A MAY cannot be asserted without a discovery member"
(board-engineer-r1.md:50-52). My B's "MAY admit" is optional behaviour with no token, which the
small-core-plus-advertised-features model rules out. A fixed refusal is testable. A server that buffers subtrees
can later lift it behind its own token.

**C-1 and C-2 (Architecture, DX, Security).** A function refuses `set-at-if` with `forbidden-side-effect` before
the consistency check (`wasm_exec.rs:2511-2516`, ahead of `:2533`), and D7 leaves only functions beneath an HTTP
frame. So "beneath" is dead text or a cell expecting the wrong code (board-architect-r1.md:83-85). No frame of an
HTTP verb's tree can then use `object-cas`, so a `requires` naming it asks for what the host can never supply; the
deploy refusal is the deploy-time form of the `501` rule. I concede both.

**G-1 to G-4 (Architecture, AI).** Subscription delivery is live-only (0045:74-79) and drops a firing inside the
min gap after the sender has its 2xx (0045:84-89), so a subscriber is not exactly-once; I withdraw that claim. To
the AI Expert on G-1: one firing per owner (0045:122) holds per node only, since a peer can claim the next tick;
claim each item with `set-at-if`.

**H-2 (AI).** The draft says "A later call of a setter replaces the value an earlier call set" (http:289-290).
The sticky refusal covers only a refused argument (:290-293). A runner that applies `handle`'s return through the
setters gets B for free. A adds a refusal the draft does not have.

**L-4 (Engineering, Security).** While a delivery is in flight, the draft fixes the answer to a duplicate as `409`
"at once" (http:863-865). `503` is its capacity answer (:873-874). A request that lost its fence is now the
duplicate, so `503` breaks a MUST. A one-line wording fix to Option A: "answers as `webhook_claim` would now
answer for that identity (`InFlight` → `409`; `Accepted` → the `200` replay)".

**ID-2.** As D7-1: a fixed rule is testable (two deliveries with one key and different MACs both run), and the
core's MAY (core:613-615) leaves Security R6's anonymous-namespace leak open on a server that honours the key. An
extension may tighten its own mechanism.

**S-1 (AI, Architecture).** Grants attenuate down the tree (0095:70) and the worker refuses `llm` (0095:500), so
the refusal covers every callee. Item 9 already moves egress. All that was left of my B was ADR-0095's llm rows,
which belong to an accepted ADR.

**S-2 (Architecture).** I hold B.
- On a host with no quota, anonymous public calls are already unbounded. A default for webhooks alone singles out
  deliveries without closing that wider gap.
- The draft's unconditional MUST overreaches its own purpose clause (http:910-911). Item 7 brings the text back to
  that purpose; it does not bend the draft to fit the implementation.

**LO-3 (Architecture, Security).**
- If conformance compared `Location` bytes, the url crate's serialization would become the definition of compliant
  (url 2.5.8 maps `'` to `%27`; servo/rust-url#1113 changes a drive letter). A server built on another library
  would fail.
- A wording fix that reconciles A and B: "Conformance checks the `Location` the server sent, after serialization:
  its origin resolved against the request URL (RFC 3986 §5) and the absence of a leading `//`, never its exact
  bytes."

**Contest 18 (item 12).** I hold MAY. Unlike D7, no existing MUST forces this refusal, and charge.md's
post-release direction (a dedicated webhook principal) removes its premise. A MUST would write an interim host
posture into the standard. A client that restates `runs_as` works on every server either way.

**Contest 9.** Both. A stops an early merge. B is the only check that fires when ADR-0116 freezes `wit/`, at
the first tag.

**Contest 20 (Security).** The cell expects `403 signature-invalid`, reason `missing-header` (http:891-893;
ADR-0161:349-350), not D18's `forbidden`.

**CLI-2.** My round 1 text contradicted my own note on axum's and hyper's non-problem 400s. The CLI should use
the bridge's A-ai-1r test.

## Stance changes
1. D7-1: B → A (the Engineer's testability point; a later token lifts the refusal, not a MAY).
2. C-1: warning → refusal. C-2: B → A (the order of checks in `wasm_exec.rs`; the Architect).
3. G-2: kept → removed (ADR-0045's min gap; the Architect).
4. S-1: B → A (the AI Expert, 0095:70 and :500; the Architect).
5. ID-2: B → A (testable; Security R6).
6. I-1: B → A. Item 5 puts the stamps on the record, and `runs_as` and grants can drift too. A store generation
   that changes on every record write satisfies A.
7. RQ-1: B → A (the common text says "every record write").
8. CLI-2 B → A; CLI-3 B → A (`call` already reads discovery to gate `--header`); CLI-5 PR 5 → PR 6 (webhook-only
   output belongs in the cuttable half).
9. M5 no longer depends on D-1 (I still vote A): the meter is a no-op without `RESTACT_QUOTA_STORAGE_BYTES`
   (quota.rs:634-636), and B states its residual.

Held: D-1 A, R-1 A, S-2 B, LO-3 B, item 12 MAY.

## Final votes
### Motions
- M1: approve-with-conditions: item 10 (W-1 A, or W-1 B with W-2 B2); contest 9 A, B or both
- M2: approve-with-conditions: D7-1 A or B (not C); A-dx-6
- M3: approve-with-conditions: the common texts of items 3, 4 and 7; A-restact-3; A-architect-4
- M4: approve-with-conditions: item 1's common text; A-security-5 (I-3 either)
- M5: approve-with-conditions: the common texts of items 6, 8 and 9; S-1 A or B; R-1 A, or R-1 B only with a
  maintainer's standard text
- M6: approve-with-conditions: A-security-1; item 2's common text with L-1 A and L-4 A; A-security-3; A-engineer-4
- M7: approve (weighed lightly)
- M8: approve-with-conditions: item 17's common text; LO-3 B, or A with my wording fix; A-dx-4
- M9: approve-with-conditions: item 5's common text; RQ-2; A-security-10; A-engineer-7
- M10: approve-with-conditions: A-restact-6 (its list of sentences follows the options that pass); A-restact-7; the
  common texts of items 6 and 14; A-engineer-6; A-ai-18
- M11: approve
- M-final: approve-with-conditions: the common texts of items 1, 3, 4 and 5; item 2 with L-1 A; A-security-1;
  A-restact-6

### Merge texts
1. approve. I-1 A; I-2 A; I-3 either (approve the follow-up issue, including the compile-cache key); I-4: approve
   `Retry-After: 1` and approve dx's detail.
2. approve. L-1 A, including Security's token-scoped accept and release; L-2 B; L-3 A; L-4 A, with the wording fix;
   L-5 both.
3. approve. ID-1 both (B is the structural form of A, and they combine); ID-2 A.
4. approve. C-1 A; C-2 A; C-3 approve.
5. approve. RQ-1 A; RQ-2, RQ-3, RQ-4 and RQ-5 approve.
6. approve. CLI-1 either; CLI-2 A; CLI-3 A; CLI-4 B; CLI-5 PR 6.
7. approve. H-1 B; H-2 B; H-3 approve.
8. approve. R-1 A. R-2: approve the Engineer's issue, the AI Expert's maintainer reading, and my sentence.
9. approve. D-1 A. `quota.rs` has no credit path: :633-640 only adds and :642-650 clears everything.
10. approve. W-1 A; W-2 B2.
11. approve. D7-1 A.
12. approve. S-1 A; S-2 B.
13. approve.
14. approve. CU-1 B; CU-2 never cut. CU-3: approve each of A-security-1, the CI wiring, T10, A-merge-handle, T27's
    PR 5 half, T24 and T25 (T25 ships with the webhook token).
    - T10: with `mcp-facet` advertised, http:603-612 binds the facet, so a cut breaks conformance.
    - `handle` added later would change the meaning of a `0x03` script that already defines that name.
15. approve.
16. approve. G-1 A; G-2 A; G-3 A; G-4 B.
17. approve. LO-1: approve all three cells. LO-2: required in the host (D11) but not in PR #90, which states the
    property only. LO-3 B, or A with my wording fix.

### Contested (b)
- 1: A. 2: A. 3: A. 4: S-1 A, S-2 B. 5: A. 6: G-1 A, G-2 A, G-3 A, G-4 B. 7: H-1 B, H-2 B.
- 8: W-1 A, W-2 B2 (a maintainer rules). 9: both. 11 to 17: as in Merge texts. 18: MAY.
- 10: A-dx-14 (a maintainer rules). It is the narrowest change to ADR-0137 D8: it extends `redirect_success`
  (`cli/src/mcp/tools.rs:1367-1388`) and keeps a 200 body unwrapped, as the draft's facet does (http:605-606).
- 19: keep the cap; `503` with `Retry-After` (weighed lightly). 20: `403 signature-invalid`, reason
  `missing-header`. 21: see Other ids.

### Other ids
- Approve: A-architect-12, A-restact-15, A-security-14, A-security-15 (method host-only, LO-2), A-dx-14.
- A-merge-d7: approve its host half; D7-1 A replaces its PR #90 sentence.
- A-merge-webhook-spend: approve as resolved by S-1 A and S-2 B.
- A-merge-receiver-guide: approve, with G-1 to G-4 as voted.
- Approve: A-merge-worlds, A-merge-rate, A-merge-cuts, A-merge-multinode, and the three texts of item 17.
- (d) recommendations: W-1 A, R-1 A, D7-1 A, item 4's CAS sentence, ID-2 A, item 12 MAY, S-2 B (PR #90 item 7),
  A-dx-14; ADR-0153 stays marked `proposed` (A-restact-12r).

### Dissent
- **LO-3.** If conformance asserts the exact bytes of `Location`, I dissent. The suite defines compliance, and
  byte equality makes one URL library's serialization normative, so an independent server that sends a safe,
  same-origin value fails. Assert the resolved origin and the absence of a leading `//`, nothing more.
- **R-1 B.** If R-1 B is adopted without a standard text, I dissent. Billing owner-registered hooks to the webhook
  account contradicts core:1740 and the draft's "not a principal" (http:908-909) until PR #90 or the core says
  otherwise.
