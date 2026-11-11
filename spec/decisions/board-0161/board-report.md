# Board report: ADR-0161 HTTP-shaped verbs and webhook verification + #975 plan (2026-11-10)

## Verdict

**Consensus with dissents.**
- **Motions.** Every motion (M1 to M11 and M-final) carries 6 of 6 once each member's conditions are checked against what passed. One condition is for rst to confirm: its M10 condition names A-restact-7, two parts of which changed in round 2; read strictly, M10 is 5 of 6.
- **Round 1 deadlocks closed in round 2:** storage billing (D-1, after the facilitator's `quota.rs` fact-check moved ai, dx and sec), reaction billing (R-1), the CAS deploy refusal (C-1), the `handle` rules (H-1, H-2) and the receiver guide (G-1 to G-4).
- **Dissents.** One dissent is sustained and unconditional: sec, on the bridge result shape (contest 10). Five members filed conditional dissents (arc, eng, ai, rst, dx), and none was triggered.
- **Below a clean four on first choice:** contest 10, the L-3 lease formula, and contest 19's second-resolve answer.
- **Maintainer queue:** WIT item 1, ADR-0137 D8, the PR #90 sentences, and the names.

## Vote table

Round 2 final votes. A = approve; C = approve-with-conditions with all conditions passed. Conditions are in `votes.md` (a) and (f).

| Motion | arc | eng | ai | rst | dx | sec | Result |
|---|---|---|---|---|---|---|---|
| M1 WIT shape | C | A | C | C | C | A | 6/6 (maintainer: ADR-0116) |
| M2 D7 | A | A | A | C | C | A | 6/6 |
| M3 execution | C | C | C* | C | C* | C | 6/6 (*needs ADR-0137 D8 ruling) |
| M4 isolation | C | C | C | C | C | C | 6/6 |
| M5 webhook account | C | C | C | C | C | C | 6/6 |
| M6 replay guard | C | C | C | C | C | C | 6/6 |
| M7 key cache | A | A | A | A | A | C | 6/6 |
| M8 response rules | C | C | A | C | C | C | 6/6 |
| M9 switches, gate | C | C | C | C | C | C | 6/6 |
| M10 plan | C | C | C | C† | C | C | 6/6 (†rst to confirm; else 5/6) |
| M11 names | A | A | A | A | C | A | 6/6 (maintainer's names decision) |
| M-final | C | C | C* | C | C* | C | 6/6 |

## Adopted amendments

Tallies are round 2 unless marked r1. Topic and option ids are from `debate/r2-ballot.md`; votes are in `votes.md`. "Apply item N's common text" means the consolidated text in `debate/r2-ballot.md` (a) N, which every member approved in round 2. The entry lists only the options and fixes that resolve it.

### ADR: Switches and advertisement (D1 to D4)

- **Stamped `requires`** (item 5; RQ-1 A, RQ-2 to RQ-5; 6/6). Apply item 5's common text, plus:
  - Stamp "every record write: deploy, profile redeploy, options redeploy, profile write, `PUT …:verb/policy`, code replacement and rollback" at the single record-save chokepoint, with one cell per path.
  - Check the union of the stored and shape-implied tokens (RQ-2).
  - Stamp one token per future restrictive `HttpDecl` member, and run D18's gate after this check, so a missing token answers `501`, not `403` (RQ-3).
  - The record view and docs say the server adds the stamps (RQ-4).
  - The test also asserts absence from discovery and `/openapi.json` (RQ-5).
- **Boot lines** (A-dx-4r, A-dx-5, A-dx-12r; r1 6/6).
  - Ceiling drop: `warning: 'webhook-id' leaves the default request-header ceiling: RESTACT_TRUSTED_IDENTITY_HEADER names it as a header the server reads identity from; a deployment that declares it is refused, and a stored verb that declares it answers 501`.
  - No mount: `warning: RESTACT_WEBHOOK_VERIFICATION is on but no secrets mount is configured, so webhook verification is not offered`.
  - The per-stored-verb `501` line becomes a `warning:`. An info line prints the effective ceiling.
  - The dependent variables are always parsed and validated. An inert one logs `warning: <VAR> has no effect while <SWITCH> is off`, or under T26 `… has no effect: webhook verification is not in this release`.
  - Release gate: `fatal: RESTACT_WEBHOOK_VERIFICATION=on, but webhook verification is not finished in this release; unset the variable or set it to off`. Under the fallback: a CHANGELOG line and a configuration row.
- **Release gate artifact** (A-security-10r; r1 6/6). A static check fails if a release profile sets `debug-assertions`. The docs say an embedder's profile override voids the gate. The release workflow runs the binary with each unfinished switch on and expects the refusal; the CI section has the smoke cell.
- **Typed `CostAccount`** (A-architect-11; r1 6/6). The T26 gate is deleted with its last constant. Add a native-verbs sentence in D15. Document the `verify`/`runs_as` stickiness asymmetry, including whether an options redeploy without `http` clears it.

### ADR: Deployment

- **CAS** (C-1 A, 6/6): `http=true` with `requires: object-cas` is refused `400 invalid-input`, naming both.
- **`llm=allow` on a verify-gated verb** (S-1 A, A-ai-9r; 6/6).
  - Deploying `llm=allow` with `verify` set, or adding `verify` to a verb that holds `llm`, is refused `400 invalid-input`. The refusal keys on the **effective** grant (eng's fix).
  - Detail: "a verify-gated verb cannot be granted llm in this version; write a work item and drain it from a schedule (see the webhook guide)". It also names `llm=deny`.
  - T20 cells cover both deploy orders. Relaxing the refusal later needs a maintainer and an ADR-0095 item-8 note. The strict `llm` parse stays (A-ai-10r).
- **Deploy response** (A-dx-8, A-ai-4; r1 6/6).
  - `warnings` is always present as an array.
  - `http` is the effective declaration.
  - A new warning fires when a profile redeploy removes `http`.
  - An options redeploy carries `http`, `request_headers`, `http_produces` and `redirects`.
- **Deploy warning** (A-security-11; r1 6/6). When `verify` is set, `runs_as` is `caller` and the verb imports `object`: "this receiver's writes count against the shared anonymous storage".
- **Details** (A-dx-6r, A-dx-7r; r1 6/6).
  - An unknown parameter of an unadvertised token names the feature.
  - Remove "not supported by this server" by T20.
  - `request_headers` points at `service.httpVerbs.requestHeaders`.
  - `secret-too-short`: "the secret is shorter than the 16 bytes webhook verification needs; generate a longer one at the sender (GitHub accepts any length; `openssl rand -hex 32` gives 64 characters) and write it to the reference again".
  - F5: "verify=none removes the signature check from a verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that, or runs_as=caller to run it as each caller".
  - `secret-not-bound` (deploy only, after `read`): says whether `verifiers` was malformed or lacks the entry, and prints `{"route":"…","owner":"…"}`.

### ADR: Execution (D7 to D16)

- **D7** (D7-1 A 5/6; A-dx-6(d) with G-4 B 6/6). The host text stays: `400 invalid-call-graph` at deploy, refused at run time. Detail: "an HTTP verb may call only functions in this version; '<callee>' is an action. To start work, write a work item that a schedule drains (see the webhook guide), or publish an event for a best-effort subscription".
- **Root carrier** (A-architect-4; r1 6/6). `invoke_http` wraps `invoke_core`. The cost account parameterizes the existing tenant check and debit.
- **D9 CAS** (C-2 B 4/6, C-3 6/6).
  - `set-at-if` in, or beneath, an HTTP frame fails `unsupported-consistency`. It is never compared and writes nothing, and the detail names the HTTP frame. `object-cas` stays advertised.
  - `remove-at` and `remove` (ADR-0127) are buffered and discarded beside `set-at`.
  - T6 cells: Wasm, JS and Python on both backends, at `eventual` and at the atomic level, plus "`remove-at` is discarded on a `4xx`".
- **D10** (A-restact-3; r1 6/6). The buffer captures the bus high-water `S0` at frame start. Before each publish, ADR-0158's floor predicate drops the event with a seq-0 `gap` once the topic floor reaches `S0`. Add a T6 test.
- **D11 `Location`** (item 17; A-architect-12, A-restact-15, A-security-15 6/6; LO-1, LO-2, LO-3 B 6/6).
  - The server re-parses the exact serialization it will send, resolves it against the request URL, checks the grant against that origin, and sends exactly that value. A path-form grant passes only when the resolved origin equals the request's.
  - "A path-form value whose serialization begins `//` is refused."
  - T4a cells, each refused under every grant: `/.//evil.example/x`, `/..//evil.example`, `/%2e%2e//evil.example`, `/%2E//evil.example`, `/\evil.example`.
  - "Conformance checks the `Location` the server sent, after serialization: its origin resolved against the request URL (RFC 3986 §5) and the absence of a leading `//` or `/\`, never its exact bytes."
- **D13 isolation** (item 1; I-1 A, I-3 A, I-4 6/6; I-2 A 5/6). Apply r2-ballot.md (a) 1's common text, with these resolutions:
  - The pin is a SHA-256 digest of the whole resolved `DeploymentRecord`, serialized canonically (including `input_schema` and `output_schema`).
  - The `503` carries `Retry-After: 1` and the detail "the verb's deployment changed while this request was starting; retry".
  - The parent's silent second header filter is removed. Its D12 check stays as the `worker-integrity` detector (eng's reading).
  - A-security-5's residual sentence is folded in. Its follow-up issue includes the compile-cache HMAC key.
- **D14, D19 idempotency** (item 3; ID-1 both, ID-2 A; 6/6). Apply item 3's common text: the actor, the scope and `Idempotency-Key` are dropped at the anonymous swap. In addition (ID-1 B):
  - Keyed on the record (`verify` present), the host never looks up, claims or stores an idempotency entry for a verify-gated verb, under any principal.
  - Cell: an unsigned request with the same key gets the `403`, never a stored response.
  - The replay envelope gains a leading format byte (A-engineer-9; r1 6/6).
- **D15 bridge provenance** (A-ai-1r; r1 6/6). Replace ADR:576-577's problem+json sentence. The bridge leads with the facet's sentence only when `httpVerb` is present, the status is in the kind's baseline at 400 or more, and the content type is in `httpVerb.produces`; otherwise it keeps "HTTP NNN". Residual: a non-problem 400 from axum or hyper against a `text/plain` verb. The result shape is open (contest 10).
- **D16 `handle`** (item 7; H-1 B, H-2 B, H-3; 6/6). Apply item 7's common text, plus:
  - A non-object return is an error, "handle returned a <type>; return {status, headers, body}". `undefined` (JS) or `None` (Python) counts as `{}` (arc's fix).
  - A returned member replaces an earlier setter's value (draft :289). Only a refused setter is sticky.
  - Mode `0x01` never looks for `handle`. The guides, `restact.d.ts` and `restact.pyi` document it.
- **Setter details** (A-dx-6(e); r1 6/6).
  - "response.setStatus is available only to a verb deployed with http=true".
  - The sticky refusal names the first refused call and the rule.
  - Under isolation, the served detail is the worker's first refusal.

### ADR: Webhook verification (D17 to D22)

- **D17** (A-security-8r; r1 6/6; cap kept 6/6). Single-flight per reference; at most one in-flight key resolve per owner tag; at most half the MAC permits per owner tag. A second same-owner resolve is open (contest 19).
- **D18** (A-security-12; r1 6/6). A verify-gated verb reached through a named compose, a `*:` pattern, accessor dispatch, a hook, a schedule, a subscription or the MCP facet answers `403` and takes no claim. The verified mark is consumed at the root, and a rollback keeps `verify`. Facet cell: `403 signature-invalid`, reason `missing-header` (contest 20).
- **D20 billing** (D-1 A, R-1 A, R-2; 6/6). Apply items 8 and 9's common text:
  - **Blob-storage bytes go to the cost account** (D-1 A). T19 cell: the owner's and `anonymous`'s storage tallies are unchanged by a delivery (`set_storage_cap`).
  - Owner-registered hooks fired by a delivery bill the owner's own account (R-1 A).
  - R-2's three follow-ups: an issue to re-key owner hook usage (eng; an open question); a maintainer reading of events :155-157 (ai); rst's PR #90 sentence.
  - T19's `429` detail names "the owner's webhook account".
- **D20, a host with no quota** (S-2 B 4/6). D20 keeps its reading. T22's switch-on waits for PR #90 item 7.
- **D21 claim fate** (A-security-1r, A-security-3; r1 6/6).
  - The claim guard moves into the blocking closure beside the in-flight slot and the wasm permit (as #1306 moves `IdemClaim`). A future dropped before the closure starts releases the claim.
  - **Accept** on commit `Ok`, or on a decodable worker response that reports a commit.
  - **Release** only on: an error return; a status of 400 or more; a refusal before the verb ran; the pin refusal; a `Command::spawn` error.
  - **An unknown outcome is accepted**, with `outcome=unknown` audited. That covers a kill at the deadline, a signal, bad or over-limit stdout, and a wait error. The Redeliver residual is stated.
  - Tests:
    - a disconnect mid-run, then a resend, gives `409`;
    - after the commit, the resend gives `200` with `Restact-Webhook-Replay: 1`;
    - exactly one write persists;
    - the same for `Idempotency-Key`, on all stores, under both isolation modes;
    - a worker killed between commit and response leaves the identity accepted.
  - "The route" is the stored definition route, never request text. A percent-encoded spelling replays.
- **D21 lapse** (item 2; L-1 A 6/6, L-2 B 5/6, L-4 A 5/6, L-5 6/6). Apply item 2's common text, with these resolutions:
  - **Fence.** Each claim row carries a 128-bit holder token. The start re-stamp is `UPDATE … WHERE id AND token AND state = 'pending'`, and zero rows means the verb does not run. Accept and release are token-scoped, with a `claim-lost` audit line.
  - **Stamps.** The claim-time stamp is now() plus the same lease as at start. The lease is max(wall limit, worker kill timeout) plus a commit margin covering `RESTACT_PG_OP_TIMEOUT_MS`; sec's formula gives E + 30 s, with E = max(wall + `RESTACT_PG_OP_TIMEOUT_MS`, worker timeout), which is 95 s at defaults. L-3 is still open (see "What the board could not settle").
  - **Lost fence.** It "answers as `webhook_claim` would now answer for that identity (`InFlight` → `409`; `Accepted` → the `200` replay)".
  - **Residuals.** Two are stated: a node that dies between commit and accept can run the delivery again (arc); a node that stalls past its lease can commit after another node has run the identity (sec). A follow-up issue joins the accept to the commit transaction.
- **D21 capacity** (item 13; 6/6): item 13's text as written. sec confirms the `guard-full` detail.
- **Guard I/O** (A-engineer-4r (a), (d); r1 6/6). Fs `webhook_accept` runs on the blocking pool, appends under the mutex and calls `fdatasync`. PostgreSQL claim, accept and release run in blocking context. One cap-semantics table (global cap, per-owner cap, full, retention) runs against Mem, Fs and PostgreSQL on an injected clock.

### ADR: Codes, Consequences, Residual risk, frontmatter

- **Observability** (A-dx-10; r1 6/6).
  - `webhook-audit:` lines go under the target `restact.webhook.audit`, rate-limited per reason for steps 1 to 4, with a dropped-line counter.
  - Counter `restact.webhook.deliveries` with `scheme`, `outcome` and `reason` labels.
  - Documented in `docs/operate/observability.md`.
- **Multinode** (item 15; 6/6): item 15's text as written.
- **Receiver pattern** (item 16; G-1 A, G-2 A, G-3 A, G-4 B; 6/6). Apply item 16's common text, with these resolutions:
  - The drain is an owner-registered **schedule** only (not a hook). "each item is claimed with `set-at-if` (the pattern needs `object-cas`, which `atomic-invocation` withdraws; docs/configuration.md:210)".
  - There is no subscriber-dedupe pattern; subscriptions are best-effort.
- **Frontmatter** (A-restact-12r, A-restact-13r; r1 6/6).
  - `amends` gains 57, 61, 127, 144, 145 and 158, or each goes to References if its text is unchanged. It does not gain 95, since S-1 A passed.
  - References gains 39, 45 and 129.
  - State that ADR-0153 is `proposed`.
  - Downstream names the derived `requires` tokens and T23 at about 170 turns.

### Plan: gates, path, cuts (§0, §2, §5)

- **T1 gate** (contest 9 both; 6/6).
  - T1 builds now on a branch, and PR 1 merges once the maintainer approves item 1. arc and eng read Nathan's 2026-11-10 scope ruling as the go decision.
  - The release check refuses to tag a commit holding `wit/http.wit` while the `verb-http-handler` readiness constant is false (A-restact-8(3)).
  - T1 expects `403 disallowed-import` (A-restact-8(1)).
- **PR #90 gate** (A-restact-6r; r1 6/6). Before a token's readiness constant flips, PR #90 carries that token's sentences (merged or approved for merge), following the options that passed. ADR-0161 is `accepted` before T16 flips the first constant.
- **Path** (A-engineer-6r, A-architect-9r (b), (c); r1 6/6).
  - The critical path is T1 → T5a → T5b → T6 → T8 → T15 → T21a → T21b → T22, about 930 turns. The verb-only path ends at T16, about 760 turns. Calendar: 12 to 16 working days for both tokens, 8 to 11 for the verb token. Size: 15k to 25k lines.
  - T5a covers `HttpEntry`, `HttpOutcome`, the root carrier, `invoke_http` on all three executors, `HostState.http` and the sticky refusal.
  - T5b covers the setters, assembled validation, and `examples/http-probe` (Wasm).
  - T6's flag-to-predicate refactor lands first.
  - Dependencies: T7 on #1306; T6 softly on #1286. T16 does not depend on T14. T23 splits into an HTTP half and a webhook half.
- **Cuts** (item 14; CU-1 B, CU-2 never, CU-3; 6/6, A-merge-handle 5/6).
  - The only cut is the webhook token, through D2's fallback. It is allowed only after item 5 merges, "if T16 has merged and T21b has not, five working days before the planned flip". It is also taken if A-security-14's review does not clear.
  - Never cut: T7a, T8, T26, items 1 and 5, A-security-1, the CI wiring, T10, A-merge-handle, T23's HTTP half, T27's PR 5 half, and T24 and T25 while their token ships.
- **Flips** (A-ai-18r; r1 6/6).
  - A constant flips only in or after the PR carrying that token's T23 half and its T24 or T25 section.
  - Cut 5 gains T23's HTTP half and T27's PR 5 half; cut 6 gains T23's webhook half and the verify flags.
  - The fallback reads "through T16, T23 (HTTP half), T27 (PR-5 half) and T24".
  - T26 fails while a flipped token lacks its `m13` suite or its doc section.
- **Security review** (A-security-14; 6/6). Review the T8, T17 and T21 diffs against A-security-1, items 1 and 2, and A-security-12, before T22.

### Plan: task changes

- **T3:** item 5 and the boot lines.
- **T4a:** five cells.
- **T6:** item 4; A-restact-3.
- **T7, T21:** item 3; A-security-1r.
- **T8:** item 1.
- **T16:** `http-probe` ships as a Wasm conformance fixture. Conformance asserts only draft text (A-restact-10).
- **T17:** item 2 and A-engineer-4r. The migration takes the next free number at dispatch (0018 today) and is re-checked against `origin/main` at merge. Add a two-node PostgreSQL leg with different timeouts, with no timer waits, and item 13's gauge.
- **T19:** items 8 and 9.
- **T20:** S-1, C-1 and A-dx-7r cells.
- **T22:** waits on PR #90 item 7 and A-security-14.
- **T23** (A-ai-5r, A-ai-6r, A-ai-17, A-dx-2r; r1 6/6).
  - `runs_as` becomes `owner|caller` behind `allow_verb_admin`, and `llm` stays deny-only.
  - Host warnings merge into the bridge's `warnings`, both as text and in `structuredContent.warnings`.
  - A verify-gated deploy returns `reachable: "signed deliveries only"` and no `invoke_verb` recipe.
  - `verify=none` and `runs_as` on a verify-gated verb need `allow_verb_admin`.
  - The `deploy_verb` description names the F5 rule.
  - A tool whose declared names fall outside the ceiling is omitted or annotated "always 501 on this host".
  - The m13 provenance cell uses a hyper or axum non-problem 400 or a stub-proxy 502.
- **T24, T25** (A-ai-15r, A-ai-16r, A-dx-9r, A-security-8r, A-security-9r; r1 6/6).
  - HTTP sections in `cli/src/mcp/guide/`, and a verifiers cheat-sheet.
  - Signing recipes: openssl per scheme, the Stripe CLI, Standard Webhooks, `svix`, and GitHub's test vector.
  - The guidance:
    - never answer `3xx`;
    - Redeliver is a `200` replay;
    - the sender's view of a resend;
    - answer 2xx for ignored events;
    - revoke via `verifiers` or `read` before rotating;
    - rotation per sender.
  - Triage rows for `worker-integrity` and `key-too-short`.
  - One clean-room agent run per token (a 201 + `Location` action; a `github` work-item receiver), with the transcripts in the review file.
- **New T27, the CLI** (item 6; CLI-2 A, CLI-3 A, CLI-4 B, CLI-5 PR 6; 6/6). Apply item 6's common text, with these resolutions:
  - Error provenance uses A-ai-1r's three-part test.
  - `--header` "refused locally with the declared list when discovery lists the verb; sent as given otherwise (`--get`/`--post`, or a verb absent from the caller's discovery)".
  - The replay line goes in PR 6. There is no `--llm allow`, because B's condition is false under S-1 A.
  - The size is 90 to 100 turns.
- **CI** (A-engineer-7r; r1 6/6).
  - `scripts/ci/lanes.txt` lanes `http-verbs` and `webhook`.
  - PostgreSQL cells in `scripts/postgres-test.sh`.
  - A secrets-mount conformance leg.
  - `hmac` and `sha2` in `conformance/Cargo.toml`.
  - An `image-boot-smoke.sh --release` cell.
- **Post-release issues.**
  - An owner verification status.
  - `restact webhook sign`.
  - An owner-only `forget`.
  - A discovery hash of the multinode settings.
  - Re-keying owner hook usage.
  - Accept-in-commit.
  - The A-security-5 follow-up with the compile-cache key.

### Fix-the-fact, not voted (facilitator-facts.md, facilitator-facts-r2.md)

- **D11:** "A path-form value whose serialization begins `//` is refused." It is already on feat/975-t3 (de8ba7fa, 84b63cca).
- **GitHub redelivery:** GitHub keeps `X-GitHub-Delivery` the same on redelivery, which contradicts draft :994. This is a draft gap.
- **Migrations:** 0015 to 0017 are claimed by open branches. T17 takes the next free number at dispatch.
- **Blob meter:** `quota.rs`'s blob meter only adds, and clears only on `reset()` or a restart. It counts the bytes written per node since boot and charges the frame principal.
- **#1306:** the fix is approved and up as PR #1312, not yet merged (facilitator correction: facilitator-facts-r2.md said "on main"). T7 depends on it.
- **Raised by ai and rst, not a motion.** The detail at `quota.rs:159-160` ("delete objects or blobs to free budget") promises a credit that does not exist. Filed as restactd#1311.

### PR #90 sentences the board recommends (each needs a maintainer)

- **§7 item 1 (D7-1 A, 5/6):** a fixed v1 refusal of an HTTP verb's call to an action on every server. A server that buffers whole subtrees later lifts it behind its own token.
- **CAS (6/6):** "A server that cannot include a conditional write in the commit of an HTTP verb's frame MUST refuse it in that frame, without writing, rather than commit it before the frame returns."
- **Idempotency (ID-2 A, 6/6):** "A server ignores `Idempotency-Key` on a request to a verify-gated verb; the replay guard is its deduplication."
- **`Location` (6/6):**
  - "A server checks the origin of the `Location` value it sends; when it sends a normalized form of the verb's value, it checks that form, and it never sends a value that begins with two slashes."
  - The vector `/.//evil.example/` | any grant | refused, plus a `/\` row (sec).
  - It states the property only (LO-2).
- **§7 item 5, a MUST (r1 6/6):** "A server runs a verified delivery with the authority {{exec-identity}} sets for the anonymous caller even when the request also carries a valid credential; the credential is still authenticated, and the `execute` policy is evaluated against it."
- **§7 item 12:** a MUST, 4/6 (arc and rst: MAY).
- **§7 item 7 (S-2 B, 4/6):** rewrite http:1000-1004 and :1021-1022 ("the account bounds that spend") to fit its purpose clause.
- **GitHub (A-restact-7r(e), (f)):**
  - Correct http:994: the identifier is unsigned and stable on redelivery.
  - Scope http:876 to schemes that sign a timestamp.
  - Add: "a sender that redelivers the same signed content, as `github` does, presents the same identity, so the server answers it as a replay unless the first delivery was released."
  - Put F7's items into `registries/webhook-schemes.md` as test vectors.
- **Claims (A-security-13r, r1 6/6):**
  - At :867-871, replace "or a request that ended before the verb returned" with "or a request that ended before the verb began to run. A server MUST NOT release a claim while the verb may still commit, or when it cannot tell whether the verb committed."
  - At :852-853, add "the route is the verb's route as defined, not the text of the request target".
- **Billing:**
  - N2 as worded in rst's r1 A-merge-dimensions (storage to the account).
  - rst's R-2 sentence, scoping http:909-911's "cannot exhaust" to the delivery's own tree.
- **`llm`:** "a server MAY refuse `llm=allow` on a verify-gated verb" (A-ai-9r).
- **ai's notes (lightly):** :1004-1005 "2xx"; :994; the facet shape at :603-612.
- **Ride along under A-restact-6r:** item 2 (events), item 13 (a default ceiling name on the deny), item 14.

## Sustained dissents

Verbatim from each member's round 2 "Dissent" section.

- **Architecture Expert** (conditional on D-1 B; **not triggered**, D-1 A 6/6): "If D-1 Option B passes, I record this. Billing a delivery's blob bytes to the frame principal sends third-party writes to the owner's own storage tally for a `runs_as=owner` receiver, or to the shared anonymous tally otherwise. The draft's webhook account exists to keep that from happening (http:905-911). The meter credits nothing (`quota.rs:633-651`), so moving the debit to the cost account cannot make the ledger drift, and keeping it where it is protects no invariant."
- **Engineering Expert** (conditional on D-1 B; **not triggered**): "If D-1 B passes: Option B bills a `runs_as=owner` receiver's blob bytes to the owner's own storage tally, which the 2026-11-05 ruling says a delivery never draws on. It also lets one sender exhaust `anonymous`'s tally for a whole node. The reason given for B was a credit path, and that path does not exist (`quota.rs:646-664`)."
- **AI Expert** (conditional; **not triggered**, S-1 A 6/6): "If v1 admits `llm=allow` on a verify-gated verb, I dissent. Senders re-sign their retries, so each retry is a new identity that passes the guard and pays for the model again (research A2). An HTTP frame has no race-free dedupe (item 4). Under process isolation every completion is refused (ADR-0095:498-501), so every delivery answers `503`, and every retrying sender retries it (research A1). The owner-scheduled drain offers the same capability at the owner's own rate and under the owner's own budget."
- **REST:ACT Expert** (two conditional dissents; **neither triggered**, LO-3 B 6/6, R-1 A 6/6):
  - "**LO-3.** If conformance asserts the exact bytes of `Location`, I dissent. The suite defines compliance, and byte equality makes one URL library's serialization normative, so an independent server that sends a safe, same-origin value fails. Assert the resolved origin and the absence of a leading `//`, nothing more."
  - "**R-1 B.** If R-1 B is adopted without a standard text, I dissent. Billing owner-registered hooks to the webhook account contradicts core:1740 and the draft's "not a principal" (http:908-909) until PR #90 or the core says otherwise."
- **Developer Experience Expert** (two conditional dissents; **neither triggered**, CLI-2 A 6/6, H-2 B 6/6):
  - "If CLI-2 Option B passes, `restact call` will tell an operator that the verb answered a proxy's `502` page or hyper's bodiless `400` (research B1), and the CLI and the bridge (A-ai-1r) will disagree about one response. I would record that as a defect to fix before `verb-http-handler` switches on."
  - "If H-2 Option A passes, the ADR contradicts draft :289-293, where only a refused setter is sticky."
- **Security Expert** (stated "whatever the outcome", so **standing**; it is met in substance if the maintainer adopts A-ai-2r, and triggered in full if A-dx-14's shape is adopted): "A bridge result whose shape depends on the status lets a verb's 200 body impersonate the host's status envelope. Today a 200 object is the whole `structuredContent` (`cli/src/mcp/tools.rs:1355-1363`), and a redirect's `structuredContent` is `{status, location, contentType}` (`:1367-1388`). Clients that drop text when `structuredContent` is present (research C1) cannot tell the two apart. The envelope must be unconditional, with `status` always written by the host."

**Minority votes not filed as dissents:**
- arc: D7-1 B; item 12 MAY; S-2 A.
- eng: I-2 B; L-4 B; C-2 A; an object to A-merge-handle on the never-cut list.
- rst: C-2 A; item 12 MAY.
- dx: L-2 A.
- sec: S-2 A.

## What the board could not settle

1. **Bridge result shape (contest 10; amends ADR-0137 D8).**
   - First choices split 3 to 3: A-ai-2r (arc lightly, dx, sec) and A-dx-14 (eng, ai, rst).
   - A-ai-2r reaches 4 counting ai's "acceptable". A-dx-14 passed 5/6 as an outcome test; sec objects to its shape.
   - Options:
     - A-ai-2r: an envelope `outputSchema` `{status, location?, body?}`, with `structuredContent` always the envelope;
     - A-dx-14: no `outputSchema`, and a 200 object body unwrapped;
     - ai's no-schema alternative.
   - rst: the facet half waits for PR #90. ai's and dx's M3 and M-final approvals depend on this ruling.
2. **WIT item 1 (M1; ADR-0116).** The board recommends W-1 A 6/6: the curated set (`plugin-http-handler`, `plugin-object-http-handler`, `plugin-object-compose-event-http-handler`, the superset), reported as the base world plus `request`/`response` in `interfaces`. W-2 is moot.
3. **Second same-owner resolve (contest 19).** Split 3 to 3: queue, bounded by the request timeout (arc, dx lightly, sec), or `503` with `Retry-After` (eng, ai, rst lightly). The cap is kept 6/6. The ADR keeps its current D17 text and marks this open.
4. **L-3 lease.**
   - First choices split 3 to 3: C (arc, eng, sec) and A (ai, rst, dx).
   - Counting acceptances, each reaches 4: ai accepts C, and sec accepts A if its margin covers `RESTACT_PG_OP_TIMEOUT_MS`.
   - The facilitator applies C (E + 30 s): it reaches 4 with ai's stated acceptance (arc, eng, sec, ai). A reaches 4 only with sec's conditional acceptance. rst and dx preferred A; a maintainer may switch it.
5. **rst's M10 condition (A-restact-7).** Part (a) was superseded by D7-1 A, which rst voted for. Part (c), item 12 MAY, lost 4/6.
6. **Reaction billing.** The maintainer's reading of events :155-157 against http:909-911 (R-2). R-1 A is the board's 6/6 recommendation.
7. **The host with no quota (S-2).** B (4/6) holds T22 for PR #90 item 7. A (arc, sec) would set a finite default.
8. **The PR #90 sentences** listed above.
9. **Names (M11, A-dx-11).** `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `_PER_OWNER`, against the ADR's `REPLAY_MAX` names.
10. **ADR-0153** is `proposed`. If it is rejected, D15's facet text is rebased.
11. **Flagged fix.** arc's H-1 fix (`undefined`/`None` counts as `{}`) narrows H-1 B. No member objected, but no other member saw it before voting.

ADR-0095 item 8 is no longer needed, since S-1 A is a deploy refusal (sec, rst).

## Process notes

- **Rounds.**
  - Phase 1 positions (`positions/`).
  - Research questions, then memos A (senders), B (codebase) and C (agent clients), plus a summary.
  - Debate round 1, then `debate/r1-tally.md` and `debate/r2-ballot.md`.
  - Debate round 2 (final votes, in `votes.md`).
- **Fact-checks.**
  - `facilitator-facts.md` (before r1): the `//` serialization, the GitHub delivery id, migration numbers.
  - `debate/facilitator-facts-r2.md` (before r2): the blob meter has no credit path; #1306 and the T4a `//` refusal are on main.
  - F-r2-1 settled the factual dispute behind D-1's 3-to-3 split: ai, dx and sec moved, and sec withdrew its R4 premise.
- **Parallel writing.**
  - In r1, votes on colleagues' amendments were cast on their Phase 1 text, and no one could see another member's new or merged ids. That is why 21 ids sat under 4 after r1. Round 2 voted on all of them.
  - Round 2 was also written in parallel. The wording fixes in `votes.md` (e) are adopted for want of objection, not on anyone's explicit approval.
- **Crossings in r2.**
  - C-2: arc moved A to B, while eng and rst moved B to A.
  - D7-1: rst moved B to A, while arc moved to B.
  - Contest 10: ai and dx each moved to the other's text.
- **Confidence limits.**
  - Several votes are "weighed lightly".
  - sec says it now votes on A-architect-8 and A-dx-11 but gives no per-id line.
  - eng cites `quota.rs` at 7ed5ba4d (:646-664), the others at 2782b37e (:633-651).
  - The facilitator checked `quota.rs` but not every member's line cite.
