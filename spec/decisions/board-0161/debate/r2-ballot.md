# Round 2 ballot: ADR-0161 board (2026-11-10)

Built from `debate/r1-tally.md` and the six `*-r1.md` files. Members: arc, eng, ai, rst, dx, sec. Pass rule: at least 4 of 6. For each item, vote approve, object or abstain; where options are listed, name one option (or "either") and say whether your motion conditions still hold under each. The facilitator has not chosen between options. Text in quotes is a member's own.

## (a) Consolidated merge texts

### 1. A-merge-isolation (D13, D21, T8). Replaces A-architect-2, A-restact-1, A-engineer-3, A-security-4; carries A-ai-11's cell.
Common text (all six):
- `WireRequest` carries a pin of the parent's resolved definition. The worker compares it with its own record before running any guest code. On a mismatch it runs nothing, commits nothing and answers `503 unavailable`; the parent releases any replay or idempotency claim.
- The worker validates the assembled response against the pinned declaration before it commits.
- The verified mark, the cost account and the switch values reach the worker by an explicit hand-over, never by a re-parse of the environment. The parent never takes the cost account or the verified mark from `WireResponse`.
- A breach the parent finds after the worker returned is audited as `worker-integrity`, answers `500`, and accepts the claim; it never releases it.
- D13 states that under isolation the worker's host code performs the commit, the entry gate and the off switch, and that the parent's re-validation guards the response edge only.
- Claim, accept and release run only in the parent. The Fs guard file is loaded, compacted and cleaned only in the parent's `SharedState`, never in `FsStore::open`; a test pins that a worker open leaves it untouched.
- Residual risk: "A compromised or skewed worker can commit writes and still be answered `500`" (rst; arc equivalent), plus A-security-5's sentence (see I-3).
- T8 cells, deterministic (eng): a redeploy between lookup and worker start gives `503`, no persisted write and a released claim; a narrowing redeploy never yields persisted writes with a `500` (rst, dx, sec); a worker answer with `application/problem+json` gives `500 invalid-verb-response` (ai); a forged `WireResponse` account or mark "changes nothing" (sec); a setter refusal's served detail is identical on both backends (dx).
- Options:
  - **I-1 pin coverage.** Option A (arc, sec): a digest of the whole resolved `DeploymentRecord`, covering code shas, `HttpDecl` with `verify`, `runs_as`, the grants/ACLs and `requires`. Option B (eng, ai, rst, dx): the code or content hash plus a digest of `HttpDecl` (eng adds source hash and `runs_as`, and "The pin covers the root alone"; rst: "or the record's generation if the store keeps one").
  - **I-2 the parent's header re-filter.** Option A (arc, ai, rst, sec): removed. Option B (eng): kept "as an assertion".
  - **I-3 A-security-5.** Option A (arc, dx, sec): folded into this merge. Option B (eng, ai, rst): stays a separate amendment. Its follow-up issue includes the compile-cache HMAC key (arc, sec).
  - **I-4 the 503's extras.** eng: `Retry-After: 1`. dx: the detail "the verb was redeployed while this request was starting; retry". Vote each.

### 2. A-merge-lapse (D21, T17). Replaces A-security-2, A-restact-4; the migration line of A-engineer-4(c).
Common text (all six):
- Mem and Fs: a pending claim never lapses; it ends only with the execution's outcome (A-security-1), and a restart clears it.
- PostgreSQL: each row has `lapse_at` (`timestamptz`) in database time. Every node's lapse test is `now() > lapse_at`, never its own configuration. The holder re-stamps it when execution starts.
- D21's disabled-timeout special case is deleted.
- T17's migration takes the next free number at dispatch (0018 today) and is re-checked against `origin/main` at merge.
- Tests: a two-node PostgreSQL leg with different timeouts; no test waits on a timer (eng).
- Options:
  - **L-1 fence.** Option A (arc, eng, sec): the claim row carries a holder token; the start re-stamp is `UPDATE … WHERE id AND token AND state = 'pending'`; zero rows means the verb does not run. sec adds token-scoped accept and release with a `claim-lost` audit line. Option B (ai, dx, rst texts): a plain re-stamp, no token stated. ai, dx and rst: say whether you accept Option A.
  - **L-2 claim-time stamp.** A (arc, dx): now() + the request timeout (arc: "or a fixed default when the timeout is disabled"; dx: plus a commit margin). B (eng, rst): now() + the same lease as at start. C (sec): now() + P + 30 s, with the permit wait capped at P = `RESTACT_MAX_VERB_WALL_MS` "whatever `RESTACT_REQUEST_TIMEOUT_MS` says", then release and `503`. D (ai): no claim-time stamp.
  - **L-3 lease at start.** A (eng, rst, dx): max(max wall time, worker kill timeout) + a named commit margin. B (ai): max(request timeout, worker kill) + margin. C (sec): E + 30 s, E = max(wall + `RESTACT_PG_OP_TIMEOUT_MS`, worker timeout), "95 s" at defaults. D (arc): under isolation the kill timer plus the parent's accept; in-process the wall limit plus the store's commit bound.
  - **L-4 a lost fence answers.** Option A (arc): "as the guard's `InFlight` case does". Option B (eng, sec): `503` (eng: with `Retry-After`).
  - **L-5 residual and follow-up.** arc: a node dying "between its commit and its accept" can run the delivery once more. sec: a node stalling past its lease "can commit after another node has run the same identity". Both file a follow-up to join the accept to the commit transaction. Adopt both sentences, or one.

### 3. A-merge-idem / -idem-key / -idempotency (D14, D19, T21). Replaces A-architect-6, A-restact-5, A-security-6.
Common text (all six):
- D19: a verified delivery carries no delegation actor, no sub-token scope and no `Idempotency-Key`; `caller.actor()` and `caller.invoker()` answer none.
- D14: "A verify-gated route ignores `Idempotency-Key`; the replay guard is its deduplication."
- Tests on Mem, Fs and PostgreSQL: a delivery carrying the header writes no idempotency entry and is not served one; the verb sees no actor or scope. T7 builds on #1306 (eng). T25 gets dx's one line.
- Options:
  - **ID-1 mechanism.** Option A (arc, eng, ai, rst, dx): drop the three at the anonymous swap, before idempotency handling. Option B (sec): "keyed on the record (`verify` present), not on the outcome of verification": the host "neither looks it up, claims it nor stores an entry for it, under any principal", with the test "an unsigned request with the same key gets the `403`, never a stored response". Say whether A and B can both be adopted.
  - **ID-2 PR #90 sentence.** Option A (arc item 17; eng, ai, sec; dx cites A-restact-5's equivalent): "A server ignores `Idempotency-Key` on a request to a verify-gated verb; the replay guard is its deduplication." Option B (rst), informative: "A verified delivery runs as the anonymous caller, so a server that declines `Idempotency-Key` from that caller declines it here; the replay guard is the delivery's deduplication."

### 4. A-merge-cas (D9, T6, T25, PR #90). Replaces A-architect-3, A-engineer-1, A-restact-2.
Common text (arc, eng, ai, rst, dx; sec through A-restact-2):
- `set-at-if` in an HTTP frame fails with `unsupported-consistency`, is never compared and writes nothing, with a detail naming the HTTP frame rather than the consistency level. `object-cas` stays advertised. D9 names `remove-at` beside `set-at` as buffered and discarded.
- T6 cells in Wasm, JS and Python on both backends, at `eventual` and at the atomic level.
- PR #90: "A server that cannot include a conditional write in the commit of an HTTP verb's frame MUST refuse it in that frame, without writing, rather than commit it before the frame returns." (rst; arc, eng and ai wordings are equivalent forms.)
- Options:
  - **C-1 deploy of `http=true` with `requires: object-cas`.** Option A (arc, eng, ai, dx; sec via A-restact-2): refused `400 invalid-input`, naming both. Option B (rst): succeeds with a deploy warning.
  - **C-2 scope words.** Option A (arc): "in an HTTP frame" ("is the whole rule"). Option B (eng, ai, rst, dx): "in, or beneath, an HTTP frame".
  - **C-3** rst also names `remove` (ADR-0127) and adds a "`remove-at` is discarded on a `4xx`" cell. Vote.
  - The guide pattern is item 16.

### 5. A-merge-requires / -forward-compat (D3, D4, T3, T7a, PR 2). Replaces A-architect-1, A-engineer-5, A-restact-11.
Common text (all six):
- In PR 2, `HttpDecl` with `verify` enters the record, whether or not the fallback is taken.
- On every record write the host derives `requires` from the record's shape: `verb-http-handler` whenever `http` is present, `webhook-verification` whenever `http.verify` is. The stamps are merged with the deployer's own tokens and cannot be removed.
- The run-time refusal is the existing `invoke_core` and worker check, answering `501 unsupported-feature` with its existing detail. T7a keeps only the discovery and `/openapi.json` hiding, keyed on the same predicate.
- Test: a stored record carrying `http.verify`, loaded by a build with verification off, answers `501` at the `:verb` route, the MCP facet and accessor dispatch, and in the worker; a redeploy omitting a stamped token still stores it (eng).
- D2's scope fallback is invocable only after this merges.
- Options and single-author additions (vote each):
  - **RQ-1 which writes re-stamp.** Option A (arc): "deploy, profile redeploy, `PUT …:verb/policy`, code replacement and rollback" (eng adds options redeploy; dx profile write). Option B (ai, rst, sec): "deploy, replace and rollback".
  - **RQ-2 (sec):** the check takes "the union of the stored tokens and the tokens the shape implies".
  - **RQ-3 (arc):** one stamped token per future restrictive `HttpDecl` member; D18's gate after this check so a missing token answers `501`, not `403`; cells for hook, schedule, subscription and an unknown `HttpDecl` member.
  - **RQ-4 (dx):** the record view and docs say the server adds the stamps.
  - **RQ-5 (sec):** the record is also absent from discovery and `/openapi.json` in the test.

### 6. A-merge-cli (new task T27). Replaces A-dx-1, A-ai-7, A-engineer-8; bridge stays in T23.
Common text (arc, eng, ai, rst, dx):
- T27, after T3 and T20, owner host-engineer (arc, eng: "per roster").
- PR 5 half: `restact deploy` gains `--http`, `--request-header` (repeatable), `--http-produces` (repeatable), `--redirects`; `RunsAsArg` gains `Caller`; each flag refused locally, naming the feature, when discovery lacks its token; human-mode deploy prints the host's `warnings` to stderr. `restact call`: a `201`, `302` or `303` with `Location` exits 0 and prints the `Location` to stderr; `--json` includes `location`; a repeatable `--header`.
- PR 6 half: `--verify <scheme>`, `--verify-secret <ref>`.
- `scripts/cli-test.sh` cells, `docs/cli.md`, cheat-sheet rows teaching the CLI path, `restact-pins.env` bump at the release ritual.
- Options:
  - **CLI-1 size.** about 90 turns (arc, ai, rst, dx) or about 100 (eng).
  - **CLI-2 error provenance.** Option A (arc, dx): A-ai-1's three-part test, "never by the problem+json test alone". Option B (eng, ai, rst): a non-problem+json error from an HTTP verb is the verb's own, exit 1.
  - **CLI-3 `--header` with an undeclared name.** Option A (arc, ai, dx): refused locally with the declared list. Option B (rst): a warning.
  - **CLI-4 `--llm allow` in PR 6.** Option A (eng, rst): yes. Option B (dx): only if the `llm=allow` refusal (item 12) is not adopted. Option C (arc, ai): absent.
  - **CLI-5 the replay line** ("replayed: the verb did not run" on `Restact-Webhook-Replay: 1`): PR 5 (rst, dx) or PR 6 (ai); arc lists it without a half; eng omits it.

### 7. A-merge-handle (D16, T12, T13). Replaces A-dx-3, A-ai-8.
Common text (ai, dx):
- In mode `0x03` the runner calls `handle(input)` when the script defines it and applies its return as the response; otherwise `invoke(input)`, whose return keeps today's meaning in both modes.
- An object return's keys must be a subset of `status`, `headers`, `body`; any other key is `500 invalid-verb-response` with "handle returned 'statusCode'; its keys are status, headers, body".
- `body` follows `invoke`'s return rules. `headers` names match case-insensitively; `content-type` goes to `set-content-type`. An absent member leaves earlier setter calls in force.
- Tests: top-level `const response` / `let request` shadow the globals in both modes (and Python); a setter call in a non-HTTP frame is refused naming `http=true`. T12 and the Python cells cover each rule.
- Options:
  - **H-1 a non-object return from `handle`.** Option A (ai): "treated as `invoke`'s would be". Option B (dx): an error, "handle returned a <type>; return {status, headers, body}".
  - **H-2 a returned member that conflicts with a setter call during `handle`.** Option A (ai): "the sticky refusal". Option B (dx): it replaces the setter's value ("draft :289").
  - **H-3 (dx):** "Mode `0x01` never looks for `handle`"; the guides, `restact.d.ts` and `restact.pyi` document `handle`. Vote.

### 8. A-merge-reaction / A-merge-reaction-billing (D20, T19, T25). Replaces A-architect-5, A-ai-13's billing.
Common text (eng, ai, rst, sec):
- Subscriptions, schedules, and hooks registered by anyone other than the verb's owner, when fired by a delivery's writes or events, are billed to their registrant (ADR-0039, ADR-0045).
- Residual: an owner's registration on what a receiver writes or publishes lets senders spend the owner's quota at the sender's rate; a subscription drops deliveries inside its min-gap after the sender got its `2xx`.
- Consequences and T25 carry the work-item and owner-schedule drain (item 16).
- Options:
  - **R-1 owner-registered hooks fired by a delivery's commit.** Option A (eng, ai, rst; arc by adopting A-ai-13; dx "prefer registrant billing"): billed to the registrant's own account. Option B (sec): "checked against and debited to the owner's webhook account", with a T19 test. Needs maintainer (see d).
  - **R-2 follow-up.** eng: a post-release issue to re-key owner hook usage to the webhook account. ai: a maintainer reading against events :155-157. rst: a PR #90 sentence scoping http:909-911's "cannot exhaust" to the delivery's own tree. Vote each.

### 9. A-merge-dimensions / -cost-dimensions vs A-engineer-2 (D20, T19).
Common text (all six):
- To the cost account: fuel, calls, egress calls, bytes and wall time, the guest-log bucket, the in-flight slot.
- On `$owner`, stated as residual: the object count; "use `runs_as=owner` for receivers that store data"; A-security-11's deploy warning is the mitigation. The isolation binary-write refusal is unchanged. T19 tests egress and the log bucket.
- Options:
  - **D-1 blob-storage bytes.** Option A (arc, eng, rst): to the cost account, with a T19 cell that the owner's and anonymous's storage tallies are unchanged by a delivery, and rst's N2 text. Option B (ai, dx, sec; A-engineer-2 as written): on the frame principal, stated as residual. Both sides: state whether `quota.rs:646` has any credit path; the r1 files disagree on this (sec R4 against eng, arc, rst).

### 10. A-merge-worlds (M1, item 1). arc's text; relates to A-architect-8, A-restact-9.
Common text: item 1 is restated to the maintainer with the corrected facts (discovery emits no llm worlds; wit-component prunes uncalled imports; `generate!` accepts an inline world; the host cannot infer the author's world). Standard change.
- Options:
  - **W-1.** Option A (arc recommends; rst, dx lean; ai): the curated set (`plugin-http-handler`, `plugin-object-http-handler`, `plugin-object-compose-event-http-handler`, the superset), reported as base world plus `request` and `response` in `interfaces`. Option B: ten worlds, and ADR-0161 and #1302 record that no further gated interface adds a world family first.
  - **W-2 under Option B.** Option B1 (arc text; ai, dx conditions via A-restact-9): T11 derives llm and http world names alike. Option B2 (rst): not, because it "contradicts schema:127-130".

### 11. A-merge-d7 / A-restact-7 item 1 (M2).
Common text: the host's D7 stays as written (`400 invalid-call-graph` at deploy, refused at run time); A-dx-6(d)'s detail names the workaround (text: item 16).
- **D7-1 the PR #90 item 1 sentence.** Option A (dx condition; eng, ai, sec prefer): a fixed v1 refusal on every server. Option B (rst, A-merge-d7): "MUST therefore refuse … A server that holds the whole subtree's writes until the HTTP frame's outcome is known MAY admit them." Option C (the plan): a MAY; no member names it as their choice in r1.

### 12. A-merge-webhook-spend / A-ai-9r (D20, D22, M5).
- **S-1.** Option A (ai, required; arc, eng, dx prefer; sec "either"): deploying `llm=allow` with `verify` set, or adding `verify` to a verb holding `llm`, is refused `400 invalid-input` with ai's detail; T20 cells for both orders; PR #90 note "a server MAY refuse". Option B (rst; sec "either"): llm sub-ceiling, `bySubject` row and egress tallies use the webhook key, and a completion whose budget names no ceiling is refused `budget-unconfigured`; refusal only "If the maintainer declines points 1 and 2".
- **S-2 the unbounded webhook account with no quota configured (A-restact-14).** Option A (arc prefers): a finite host default. Option B (eng, dx prefer; rst's merge): D20 keeps the reading and T22's switch-on waits for PR #90 item 7. ai and sec: either.

### 13. A-merge-rate (D21 capacity). dx's text with A-architect-7r and A-security-9r.
Common text: D21 and the configuration rows state the `github` rate at the defaults: 65536 over 72 h is about 910 an hour (15 a minute) per owner, against research A3's 545 an hour and A4's 80 a minute per account. A full owner cap refuses all that owner's verify-gated routes for up to 72 h, and GitHub never retries. A public-repository `github` receiver gets its own owner principal. A per-owner fill gauge, and an audit warning at 80% that fires once per crossing (eng). The `guard-full` `503` detail names the scope and its variable (dx, arc); it is reachable only after a passing MAC. The guide says to answer 2xx for ignored events, with sec's reason. sec: confirm the served detail.

### 14. A-merge-cuts (plan §0, §5; M10). dx's text with A-architect-9(d), A-engineer-6(e)(f), A-security-14.
Common text: the fallback is invocable only after item 5 merges, at A-engineer-6(e)'s trigger ("if T16 has merged and T21b has not, five working days before the planned flip"). Never cut: T7a, T8, T26, item 1, item 5. If A-security-14's review does not clear in time, the fallback is taken.
- **CU-1 order.** Option A (arc): the webhook token, then T14, then the T23 halves. Option B (eng, sec, ai): the webhook token first. Option C (rst): the `llm=allow` cut, then the webhook token. Option D (dx): defer T14 out of T16's dependencies, cut `llm=allow`, then the webhook token. (ai: the `llm=allow` refusal is a condition, not a cut.)
- **CU-2 T23's HTTP half.** Never cut (ai, dx) or cuttable (arc).
- **CU-3 never-cut additions.** A-security-1 (arc); the CI wiring (eng); T10, A-merge-handle, T27's PR 5 half, T24, T25 (dx). Vote each.

### 15. A-merge-multinode (Residual risk, docs). arc's text with A-engineer-10r, A-ai-14.
Common text: one Residual-risk paragraph and one `docs/configuration.md` row: all nodes on one store run identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` values (the stamp makes a lagging node fail closed); the in-flight slot and MAC permits are per node (N × the cap); PostgreSQL's per-owner count can overshoot between 10 s refreshes; nodes need NTP; a receiver under isolation with `RESTACT_QUOTA_STORAGE_BYTES` set has binary writes refused. Follow-up issue: a discovery hash of these settings (arc, A-ai-14, A-dx-13r). No differences found.

### 16. A-merge-receiver-guide (T25, Consequences). ai's text with the CAS guide lines and A-dx-9r.
Common text: answer every delivery `2xx` unless you want a retry, never `3xx`; model calls and slow work never run in the receiver or in a hook on a path it writes; the receiver writes a work item keyed by a signed identifier (never an unsigned header) and answers `202` within the sender's timeout; an owner-registered schedule drains a fixed batch per tick through `obj.query`; residuals: re-signed retries are new identities, a crash repeats work once, a subscription drops firings inside the min-gap; GitHub Redeliver of an accepted delivery within 72 h is a `200` replay (A-dx-9r).
- **G-1 claiming in the drain.** Option A (arc, eng, dx, sec): each item is claimed with `set-at-if`. Option B (ai): the drain "is serial and needs no `set-at-if`" and "MAY claim with `set-at-if`".
- **G-2 a subscriber-dedupe pattern.** Option A (arc, eng, ai, dx): removed; subscriptions are best-effort only. Option B (rst: "The subscriber pattern is the exactly-once one"; sec R8 counts it correct): kept beside the work item.
- **G-3 hooks.** eng's text lets "an owner-registered schedule or hook" claim the item, and dx's A-dx-6(d) says "or a lifecycle hook reacts to"; ai says hooks run synchronously and slow work never runs in them. Option A: schedule only. Option B: schedule or hook.
- **G-4 A-dx-6(d) workaround clause.** Option A (dx r1): "write an object that an owner-registered schedule drains or a lifecycle hook reacts to". Option B (ai): "write a work item that a schedule drains (see the webhook guide), or publish an event for a best-effort subscription".

### 17. `Location` checking (D11, T4a; M8). Three texts on one topic: A-architect-12, A-restact-15, A-security-15.
Common text: D11 states that the server checks the bytes it will send, never the verb's input text; "A path-form value whose serialization begins `//` is refused" (facilitator); T4a fixed cells `/.//evil.example/x` and `/..//evil.example`; PR #90 vector `/.//evil.example/` | any grant | refused.
- **LO-1 cells.** rst adds `/%2e%2e//evil.example` and `/%2E//evil.example`; sec adds `/\evil.example`. Vote each.
- **LO-2 method.** sec: re-parse the serialization, resolve it against the request URL, pass a path-form grant only when the resolved origin equals the request's, then send exactly that value. arc and rst state the rule without the re-parse step. Say whether sec's method is required.
- **LO-3 conformance.** Option A (arc; sec endorses rst's M8 condition): "Conformance compares `Location` after serialization". Option B (rst): it asserts only the origin of the sent value and the absence of a leading `//`, "never … exact bytes".

## (b) Contested items for round 2

| # | Question | Live options | Parties |
|---|---|---|---|
| 1 | Do blob-storage bytes from a delivery go to the cost account? | D-1 A / B | all six (3 to 3) |
| 2 | Which account pays for owner-registered hooks a delivery fires? | R-1 A / B | sec against eng, ai, rst; arc, dx |
| 3 | PR #90 item 1 (D7): fixed refusal or conditional MUST? | D7-1 A / B / C | rst, dx; eng, ai, sec; arc |
| 4 | `llm=allow` on verify-gated verbs, and the unbounded account | S-1, S-2 | ai, rst; all |
| 5 | Is a deploy with `requires: object-cas` refused? | C-1 A / B | rst against dx, sec, arc, eng, ai |
| 6 | The exactly-once receiver pattern | G-1 to G-4 | rst, ai, sec, eng, dx, arc |
| 7 | `handle`'s non-object return and conflicting member | H-1, H-2 | ai, dx; arc, rst (M3 conditions name A-dx-3, A-ai-8) |
| 8 | World set, and whether T11 derives llm names | W-1, W-2 | arc, rst, ai, dx |
| 9 | Does T1 merge before a go decision? A: no, decision before T5 (arc, eng, ai, dx). B: no go decision needed; a release check refuses to tag `wit/http.wit` while the readiness constant is false (rst, A-restact-8(3)) | A / B / both | rst, arc, eng, ai, dx |
| 10 | Bridge result shape for HTTP verbs: A-ai-2r's envelope `outputSchema` (status always, body nested) or A-dx-14's no `outputSchema` with a 200 object body unchanged and `contentType` added | A-ai-2r / A-dx-14 / ai's no-schema alternative | ai, dx; rst (facet waits for PR #90); arc abstained |
| 11 to 17 | Option sets in (a): CU (cuts), L (lapse), I (isolation), ID (idempotency), CLI, LO (`Location`), RQ (requires) | as listed in (a) | all six; LO mainly arc, rst, sec; ID mainly sec, rst; RQ arc, eng, dx against ai, rst, sec |
| 18 | Plan §7 item 12: rst moved it from MUST to MAY in A-restact-7r (Phase 1 approvals were on MUST) | MUST / MAY | rst; all |
| 19 | A-security-8r adds the half-MAC-permits cap that arc withdrew as superseded; eng suggests a second same-owner resolve answers `503` | keep / drop the cap; 503 or queue | sec, arc, eng |
| 20 | A-security-12's facet cell: rst expects "`403 signature-invalid`, reason `missing-header`" | sec to confirm | sec, rst |
| 21 | New ids with one vote: A-architect-12, A-restact-15, A-security-14, A-security-15, A-dx-14, and every single-author merge (items 10 to 17) | approve / object | all six |

## (c) Passing without contest (round 2 can skip)

At least 4 approvals, no objection on substance, and no option open. Ids are the members' round 1 revisions.
- **Architect:** A-architect-4, A-architect-9 (b) and (c), A-architect-11; A-architect-7 and A-architect-10 as carried by items 13 and 15.
- **Engineer:** A-engineer-4 (as revised), A-engineer-6 (except (g)'s first bullet, which is contest 9), A-engineer-7, A-engineer-9, A-engineer-10.
- **AI:** A-ai-1r (bridge rule), A-ai-4, A-ai-5r, A-ai-6r, A-ai-10r, A-ai-14, A-ai-15r, A-ai-16r (5 A, 1 X), A-ai-17, A-ai-18r.
- **REST:ACT:** A-restact-3, A-restact-8(1) (`403 disallowed-import`), A-restact-10, A-restact-12r, A-restact-13r.
- **DX:** A-dx-2r, A-dx-4r (`warning:`), A-dx-5, A-dx-6r (a), (b), (c), (e), (f), (g), A-dx-7r, A-dx-8, A-dx-9r, A-dx-10 (with sec's R13 scope note), A-dx-11 (5 A, 1 X), A-dx-12r, A-dx-13r.
- **Security:** A-security-1r, A-security-3, A-security-9r, A-security-10r, A-security-11, A-security-13r (but see d).
- **Merges, common text only:** items 1, 2, 3, 5 and 15 above.
- **Motions whose conditions are all in this list or in items 1, 2, 3, 5:** M4, M7 (A-security-8 "either branch"), M9. M11 passes (A-dx-11 5/0/1) pending the maintainer's names decision.

## (d) Needs maintainer

The board's r1 positions above are its recommendation input.
- **WIT and the x-restact schema (ADR-0116):** M1, items 10 (W-1, W-2) and A-architect-8 (5 A, 1 X). Item 10 Option A also extends "the schema's llm MAY sentence" (arc). A-restact-8(3)'s tag-time check follows from ADR-0116's freeze.
- **ADR-0137 D8:** contest 10 (A-ai-2r, A-dx-14). ai: "a recommendation that ADR-0161 amend ADR-0137 D8".
- **ADR-0095 item 8:** item 12 Option B (A-merge-webhook-spend points 1 and 2); A-ai-9r says relaxing the refusal later "needs a maintainer and an ADR-0095 item-8 note"; A-restact-12r adds 95 to `amends` if Option B passes.
- **The standard (core and Events drafts):** item 8 Option B. rst: it "breaks two MUSTs" (core:1739-1741, events:154-157). ai: "a reading question for a maintainer".
- **PR #90 sentences:** D7-1; the CAS sentence (item 4); ID-2; A-security-13r (claims, identity route); LO's sentence and vector; A-restact-7r items 5 (MUST), 12 (MAY; contest 18), 7 and (e) (GitHub delivery id); A-restact-6r's gate that these land before each readiness flip; rst's N2 text (item 9 Option A); R-2's "cannot exhaust" sentence; ai's draft notes (:1004-1005 "2xx", :994, the facet shape at :603-612); S-2 Option B (PR #90 item 7).
- **Names:** M11 and A-dx-11's rename, "pending the maintainer's names decision" (charge).
- **ADR-0153:** A-restact-12r notes it is `proposed`; if rejected, D15's facet text is rebased.
