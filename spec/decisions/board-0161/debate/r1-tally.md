# Debate round 1 tally: ADR-0161 board (2026-11-10)

Sources: `debate/board-{architect,engineer,ai-expert,restact-expert,dx-expert,security-expert}-r1.md`, "Final votes" sections, cited below as arc, eng, ai, rst, dx, sec. Pass rule: at least 4 of 6. An `approve-with-conditions` counts as approve only if its conditions pass.

The six files were written in parallel: a vote on a colleague's amendment is on its Phase 1 text, and no member could vote on another's new or merged ids. Fewer than four votes below mostly means "not yet voted on", not rejected.

## (a) Motions: round 1 final votes

AwC = approve-with-conditions; "r" = revised text. Short ids in this table only: m-x = A-merge-x, arc-n = A-architect-n, eng-n = A-engineer-n, rst-n = A-restact-n, sec-n = A-security-n, dx-n, ai-n likewise.

| Motion | arc | eng | ai | rst | dx | sec |
|---|---|---|---|---|---|---|
| M1 | AwC: m-worlds, rst-8 | approve ("weighed lightly") | AwC: arc-8, rst-9 | AwC: arc-8 (either branch), rst-8 | AwC: rst-9, arc-8 | approve ("weighed lightly") |
| M2 | approve | approve | approve | AwC: m-d7, dx-6 | AwC: rst-7, dx-6 | approve |
| M3 | AwC: m-cas, m-idem, arc-4, rst-3, dx-3, ai-8 | AwC: m-cas, m-idem, rst-3 | AwC: m-cas, m-idem-key, m-handle, ai-1r, ai-2r, rst-3 | AwC: m-cas, m-idempotency, rst-3, arc-4, dx-3, ai-8 | AwC: m-handle, m-cas, m-idem, rst-3, ai-1, dx-14 | AwC: m-idem, rst-2 |
| M4 | AwC: m-isolation, sec-5 | AwC: m-isolation, sec-5 | AwC: m-isolation, sec-5 | AwC: m-isolation, sec-5 | AwC: m-isolation | AwC: m-isolation, sec-12 |
| M5 | AwC: m-dimensions, ai-13, m-cli | AwC: m-cost-dimensions, m-reaction-billing, m-cli, ai-9 | AwC: ai-9r, ai-10r, m-reaction-billing, eng-2, m-cli, ai-5r | AwC: m-webhook-spend, m-reaction-billing, m-dimensions, m-cli | AwC: m-cli, dx-2, dx-7, dx-8, ai-4, ai-5, ai-10, eng-2, arc-5, ai-9 "(or the v1 `llm=allow` cut in m-cuts)" | AwC: eng-2, m-reaction, ai-9 "(either branch)" |
| M6 | AwC: sec-1, m-lapse, sec-3, eng-4, arc-7 | AwC: sec-1, m-lapse, eng-4 | AwC: sec-1, m-lapse, sec-3, m-receiver-guide | AwC: sec-1, m-lapse, sec-3, eng-4 | AwC: sec-1, m-lapse, sec-3, eng-4, m-rate, dx-9 | AwC: sec-1, m-lapse, sec-3, sec-9, eng-4; "object" if sec-1 or m-lapse fails |
| M7 | approve | approve | approve | approve | approve | AwC: sec-8 "(either branch)" |
| M8 | AwC: arc-12 | approve | approve | AwC: rst-15, dx-4 | AwC: dx-4, dx-6 | AwC: sec-15 |
| M9 | AwC: m-forward-compat, sec-10 | AwC: m-forward-compat, sec-10, eng-7 | AwC: m-requires, ai-18r, sec-10 | AwC: m-requires, sec-10, eng-7 | AwC: m-requires, dx-5, dx-12, sec-10 | AwC: m-requires, sec-10 |
| M10 | AwC: arc-9, eng-6, eng-7 | AwC: eng-6, eng-7, m-cli | AwC: m-cli, ai-4, ai-5r, ai-15r, ai-16r, ai-18r, eng-6, eng-7 | AwC: rst-6, rst-7, rst-10, m-cli, eng-6, ai-18 | AwC: m-cli, m-cuts, eng-6, eng-7, ai-16, ai-18 | AwC: sec-14, eng-7 |
| M11 | approve | approve | approve ("weighed lightly") | approve | AwC: dx-11 | approve ("weighed lightly") |
| M-final | AwC: m-forward-compat, m-isolation, m-lapse, sec-1, "plus the conditions above as passed" | AwC: ADR: m-forward-compat, m-isolation, m-cas, m-idem, m-cost-dimensions, m-lapse, sec-1; plan "before T5a is dispatched": eng-4, eng-6, eng-7, m-cli | AwC: the union of its M1 to M10 conditions (28 ids) | AwC: m-isolation, m-lapse, m-cas, m-idempotency, m-requires, sec-1, rst-6 | AwC, split by token: before `verb-http-handler` switches on (m-requires, m-isolation, m-handle, m-cli PR 5 half, dx-4, dx-5, dx-14, ai-4); before `webhook-verification` (sec-1, m-lapse, m-idem, m-rate, dx-6, dx-7, dx-9, dx-10, dx-11, dx-12), "or each recorded as an issue with a rationale" | AwC: 18 ids (its M3 to M10 conditions) |

No member objects to any motion outright. Every motion has six approve or AwC votes, so each motion's outcome turns on its conditions; see (b) and r2-ballot.md.

## (b) Amendments

Votes: arc eng ai rst dx sec; A approve, O object, X abstain, W own withdrawal (no vote), `-` none cast. Status: "→ x" replaced by x; W withdrawn; r revised; m-x = A-merge-x. "pass" = at least 4 approvals on the id as voted; some approvals carry different readings (notes below).

| id | owner | status | votes | A/O/X | prov. |
|---|---|---|---|---|---|
| A-architect-1 | arc | → m-requires/fwd-compat | AAAAAA | 6/0/0 | pass |
| A-architect-2 | arc | → m-isolation | AAAAAA | 6/0/0 | pass |
| A-architect-3 | arc | → m-cas | AAAAAA | 6/0/0 | pass |
| A-architect-4 | arc | live | AAAAAA | 6/0/0 | pass |
| A-architect-5 | arc | W (for A-ai-13) | OAAOAA | 4/2/0 | pass |
| A-architect-6 | arc | → m-idem | AAAAAA | 6/0/0 | pass |
| A-architect-7 | arc | live r | AAAAAA | 6/0/0 | pass |
| A-architect-8 | arc | → m-worlds | AAAAAX | 5/0/1 | pass |
| A-architect-9 | arc | live r | AAAAAA | 6/0/0 | pass |
| A-architect-10 | arc | → m-multinode | AAAAAA | 6/0/0 | pass |
| A-architect-11 | arc | live | AAAAAA | 6/0/0 | pass |
| A-architect-12 | arc | new | A----- | 1/0/0 | fail |
| A-engineer-1 | eng | W → m-cas | OOAAAA | 4/2/0 | pass |
| A-engineer-2 | eng | W → m-cost-dimensions | AOAAAA | 5/1/0 | pass |
| A-engineer-3 | eng | W → m-isolation | AAAAAA | 6/0/0 | pass |
| A-engineer-4 | eng | live r | AAAAAA | 6/0/0 | pass |
| A-engineer-5 | eng | W → m-forward-compat | AAAAAA | 6/0/0 | pass |
| A-engineer-6 | eng | live r | AAAAAA | 6/0/0 | pass |
| A-engineer-7 | eng | live r | AAAAAA | 6/0/0 | pass |
| A-engineer-8 | eng | W → m-cli | AAAAAA | 6/0/0 | pass |
| A-engineer-9 | eng | live | AAAAAA | 6/0/0 | pass |
| A-engineer-10 | eng | live r | AAAAAA | 6/0/0 | pass |
| A-ai-1 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-ai-2 | ai | live r | XAAAAA | 5/0/1 | pass |
| A-ai-3 | ai | → A-ai-2r | XAAAAA | 5/0/1 | pass |
| A-ai-4 | ai | live | AAAAAA | 6/0/0 | pass |
| A-ai-5 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-ai-6 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-ai-7 | ai | W → m-cli | AAAAAA | 6/0/0 | pass |
| A-ai-8 | ai | → m-handle | AAAAAA | 6/0/0 | pass |
| A-ai-9 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-ai-10 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-ai-11 | ai | W (warning); cell → m-isolation | AAAAAA | 6/0/0 | pass |
| A-ai-12 | ai | → m-receiver-guide | AAAAAA | 6/0/0 | pass |
| A-ai-13 | ai | → m-reaction-billing, receiver-guide | AAAAAA | 6/0/0 | pass |
| A-ai-14 | ai | live | AAAAAA | 6/0/0 | pass |
| A-ai-15 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-ai-16 | ai | live r | XAAAAA | 5/0/1 | pass |
| A-ai-17 | ai | live | AAAAAA | 6/0/0 | pass |
| A-ai-18 | ai | live r | AAAAAA | 6/0/0 | pass |
| A-restact-1 | rst | W → m-isolation | AAAAAA | 6/0/0 | pass |
| A-restact-2 | rst | W → m-cas | AAAAAA | 6/0/0 | pass |
| A-restact-3 | rst | live | AAAAAA | 6/0/0 | pass |
| A-restact-4 | rst | W → m-lapse | AAAAAA | 6/0/0 | pass |
| A-restact-5 | rst | W → m-idempotency | AAAAAA | 6/0/0 | pass |
| A-restact-6 | rst | live r | AAAAAA | 6/0/0 | pass |
| A-restact-7 | rst | live r | AAAAAA | 6/0/0 | pass |
| A-restact-8 | rst | live r | AAAAAA | 6/0/0 | pass |
| A-restact-9 | rst | W | AAAOAX | 4/1/1 | pass |
| A-restact-10 | rst | live | AAAAAA | 6/0/0 | pass |
| A-restact-11 | rst | W → m-requires | AAAAAA | 6/0/0 | pass |
| A-restact-12 | rst | live r | AAAAAA | 6/0/0 | pass |
| A-restact-13 | rst | live r | AAAAAA | 6/0/0 | pass |
| A-restact-14 | rst | W → m-webhook-spend | AAAAAA | 6/0/0 | pass |
| A-restact-15 | rst | new | ---A-- | 1/0/0 | fail |
| A-dx-1 | dx | W → m-cli | AAAAAA | 6/0/0 | pass |
| A-dx-2 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-3 | dx | W → m-handle | AAAAAA | 6/0/0 | pass |
| A-dx-4 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-5 | dx | live | AAAAAA | 6/0/0 | pass |
| A-dx-6 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-7 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-8 | dx | live | AAAAAA | 6/0/0 | pass |
| A-dx-9 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-10 | dx | live | AAAAAA | 6/0/0 | pass |
| A-dx-11 | dx | live | AAAAAX | 5/0/1 | pass |
| A-dx-12 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-13 | dx | live r | AAAAAA | 6/0/0 | pass |
| A-dx-14 | dx | new | ----A- | 1/0/0 | fail |
| A-security-1 | sec | live r | AAAAAA | 6/0/0 | pass |
| A-security-2 | sec | W → m-lapse | AAAAAW | 5/0/0 | pass |
| A-security-3 | sec | live | AAAAAA | 6/0/0 | pass |
| A-security-4 | sec | W → m-isolation | AAAAAW | 5/0/0 | pass |
| A-security-5 | sec | W → m-isolation (g)(h) | AAAAAW | 5/0/0 | pass |
| A-security-6 | sec | W → m-idem | AAAAAW | 5/0/0 | pass |
| A-security-7 | sec | W (for A-engineer-2) | OAOAOW | 2/3/0 | fail |
| A-security-8 | sec | live r | AAAAAA | 6/0/0 | pass |
| A-security-9 | sec | live r | AAAAAA | 6/0/0 | pass |
| A-security-10 | sec | live r | AAAAAA | 6/0/0 | pass |
| A-security-11 | sec | live | AAAAAA | 6/0/0 | pass |
| A-security-12 | sec | live | AAAAAA | 6/0/0 | pass |
| A-security-13 | sec | live r | AAAAAA | 6/0/0 | pass |
| A-security-14 | sec | new | -----A | 1/0/0 | fail |
| A-security-15 | sec | new | -----A | 1/0/0 | fail |
| m-isolation | all six | live | AAAAAA | 6/0/0 | pass |
| m-lapse | all six | live | AAAAAA | 6/0/0 | pass |
| m-idem | arc,eng,dx,sec | live | AA--AA | 4/0/0 | pass |
| m-idem-key | ai | live | --A--- | 1/0/0 | fail |
| m-idempotency | rst | live | ---A-- | 1/0/0 | fail |
| m-cas | arc,eng,ai,rst,dx | live | AAAAA- | 5/0/0 | pass |
| m-forward-compat | arc,eng | live | AA---- | 2/0/0 | fail |
| m-requires | ai,rst,dx,sec | live | --AAAA | 4/0/0 | pass |
| m-cli | arc,eng,ai,rst,dx | live | AAAAA- | 5/0/0 | pass |
| m-handle | ai,dx | live | --A-A- | 2/0/0 | fail |
| m-reaction | sec | live | -----A | 1/0/0 | fail |
| m-reaction-billing | eng,ai,rst | live | -AAA-- | 3/0/0 | fail |
| m-dimensions | arc,rst | live | A--A-- | 2/0/0 | fail |
| m-cost-dimensions | eng | live | -A---- | 1/0/0 | fail |
| m-worlds | arc | live | A----- | 1/0/0 | fail |
| m-d7 | rst | live | ---A-- | 1/0/0 | fail |
| m-webhook-spend | rst | live | ---A-- | 1/0/0 | fail |
| m-rate | dx | live | ----A- | 1/0/0 | fail |
| m-cuts | dx | live | ----A- | 1/0/0 | fail |
| m-multinode | arc | live | A----- | 1/0/0 | fail |
| m-receiver-guide | ai | live | --A--- | 1/0/0 | fail |

**Topic-level counts for merges** (each member who wrote a same-topic text approves their own):
- isolation 6/6; lapse 6/6; idempotency (three ids) 6/6; requires / forward-compat (two ids) 6/6; CLI 5 texts, plus sec approving A-dx-1, A-ai-7 and A-engineer-8.
- CAS: 5 texts (arc, eng, ai, rst, dx); sec conditions M3 on A-restact-2 instead.
- reaction billing: registrant's own account, 5 (eng, ai and rst texts; arc "withdraw[s] A-architect-5 in favour of A-ai-13"; dx "I prefer registrant billing"); owner-registered hooks to the webhook account, 1 (sec, A-merge-reaction).
- storage bytes: to the cost account, 3 (arc, eng, rst); stay on `$owner` / frame principal as in A-engineer-2, 3 (ai, dx, sec). **3 to 3: neither reaches 4.**

**Approvals that carry different readings:**
- A-engineer-2 (5 A): arc approves originals as "approval of their substance as merged", which moves storage; rst approves "except its storage-bytes row". Only ai, dx and sec approve the storage row as written.
- A-architect-5 (4 A): eng, ai and dx approve "decide and state" settled by registrant billing; sec approves it "as settled by A-merge-reaction", the opposite branch.
- A-restact-7, A-restact-2, A-restact-9, A-ai-9, A-ai-2: approvals rest on different texts; see (d) items 3, 8, 9, 6 and 5.

## (c) Same-named merges: substantive differences only

**A-merge-isolation** (all six). Agreed: a `WireRequest` pin; mismatch → `503 unavailable` before running, claim released; validate before commit; post-commit breach → `500`, claim accepted; claim/accept/release parent-only; worker never opens the guard file; D13 says where integrity lives.
- *Pin coverage.* arc: digest of the record, "at least the code shas, `http`, `runs_as`, `requires` and the ACLs". eng: "code hash, source hash, `HttpDecl` (including `verify`) and `runs_as`"; "The pin covers the root alone". ai: "the code sha plus the resolved `HttpDecl`". rst: "content hash plus a digest of its `HttpDecl`, or the record's generation if the store keeps one". dx: "content hash and a digest of its `HttpDecl`, `verify` included". sec: "SHA-256 of the parent's resolved `DeploymentRecord` in canonical JSON", covering code sha, `HttpDecl`, `runs_as`, "the grants and `requires`".
- *503 extras.* eng adds "`Retry-After: 1`" and "would not object if the board chose 500". dx adds the detail "the verb was redeployed while this request was starting; retry".
- *The parent's header re-filter.* arc, ai, rst, sec: the double filter "goes". eng: it "becomes an assertion". dx: "The parent still re-validates".
- *Switch hand-over.* arc: tokens only from `advertised_features`; ceiling and redirect origins via `worker_command`. eng: switch values in "the existing `advertised_features` hand-over". rst, sec: `worker_command` "as `RESTACT_DELEGATION`"; sec also sends the verified mark and cost account parent to worker in `WireRequest`.
- *A-security-5.* Separate in eng, ai, rst. Folded in by arc (residual sentence only; follow-up issue separate, adds the compile-cache HMAC key), dx (sentence, issue "is filed") and sec (verbatim sentence as (g), follow-up list as (h)).
- *Residual wording.* ai: "a compromised worker can commit what it likes under the frame's grants". rst: "A compromised or skewed worker can commit writes and still be answered `500`". arc: both sec's sentence and "a compromised worker can commit writes and still be answered 500".
- *Single-author items.* arc: lease re-stamp before hand-off. eng: "No timing-race cell"; 503 "expected in deploy windows only". ai: the problem+json → `500` cell. dx: setter detail identical on both backends. sec: a forged `WireResponse` account "changes nothing"; D13 also names "the D18 entry gate, the `requires` check".

**A-merge-lapse** (all six). Agreed: no lapse on Mem/Fs; PostgreSQL `lapse_at` in database time, tested against `now()` only; the disabled-timeout case goes; a two-node leg.
- *Fence.* arc: a `holder` token, `UPDATE … WHERE id = $id AND holder = $me AND state = pending`. eng: a conditional `UPDATE` "that matches only this node's claim token". sec: "a random 128-bit claim token", `WHERE id = $1 AND token = $2 AND state = 'pending'`, plus "(e) Token-scoped accept and release" with a `claim-lost` audit line. rst, dx, ai: no token or conditional clause stated.
- *Claim-time stamp.* arc: now() + "the request timeout, or a fixed default when the timeout is disabled". eng: now() + lease. rst: now() + max(`RESTACT_MAX_VERB_WALL_MS`, `RESTACT_WORKER_TIMEOUT_MS`) + margin, at claim and at start. dx: now() + "the request timeout plus a commit margin". sec: now() + P + 30 s. ai: stamps only "When execution starts".
- *Pre-start bound.* sec only: the permit wait is capped at P = `RESTACT_MAX_VERB_WALL_MS` "whatever `RESTACT_REQUEST_TIMEOUT_MS` says", then the claim is released with `503`.
- *Lease at start.* arc: isolation "the worker kill timer plus the parent's accept"; in-process "the wall limit plus the store's commit bound". eng, dx: max(wall, worker kill) + margin. ai: "max(request timeout, worker kill) plus a commit margin". rst: max(WALL_MS, WORKER_TIMEOUT_MS) + fixed margin. sec: E + 30 s, E = max(WALL + `RESTACT_PG_OP_TIMEOUT_MS`, WORKER_TIMEOUT) = "65 s at defaults, so the lease is 95 s".
- *A lost fence answers:* arc "as the guard's `InFlight` case does"; eng "503 with `Retry-After`"; sec "`503 unavailable`"; others silent.
- *Residual.* arc: a node dying "between its commit and its accept" runs once more. sec: a node stalling past its lease "can commit after another node has run the same identity". Follow-ups: arc "fold the accept into the commit transaction on PostgreSQL"; sec "the accept joins the frame's commit transaction, fenced on the claim token".
- *Also:* rst, dx carry the migration number; eng: SQL-level tests, "never by waiting out a timer"; arc retires plan §7 item 10.

**A-merge-idem** (arc, eng, dx, sec) / **-idem-key** (ai) / **-idempotency** (rst). Agreed: no actor, sub-token scope or `Idempotency-Key` on a verified delivery; the guard is the only dedupe.
- *Mechanism.* arc, eng, ai, rst, dx: dropped at the anonymous swap, before idempotency handling. sec: "keyed on the record (`verify` present), not on the outcome of verification … The host neither looks it up, claims it nor stores an entry for it, under any principal".
- *PR #90.* arc: "A server ignores Idempotency-Key on a verify-gated verb; the replay guard is its deduplication." eng, ai, sec: "architect item 17". dx: "A-restact-5's sentence". rst: informative only, "A verified delivery runs as the anonymous caller, so a server that declines `Idempotency-Key` from that caller declines it here…", "no standard change is required" (core:613-615).
- *Single-author:* sec test "an unsigned request with the same key gets the `403`"; eng "T7 builds on #1306"; dx a T25 line.

**A-merge-cas** (arc, eng, ai, rst, dx; sec relies on A-restact-2). Agreed: `set-at-if` refused `unsupported-consistency`, detail naming the HTTP frame; `object-cas` stays advertised; `remove-at` named; T6 cells, three tiers, both backends.
- *Deploy of `http=true` with `requires: object-cas`.* arc, ai: "refused `400`". eng: "`400 invalid-input`". dx: "`400 invalid-input`, naming both". rst: "succeeds, with a warning". (sec, through A-restact-2's Phase 1 text: refused.)
- *Scope.* arc: "'in an HTTP frame' is the whole rule". eng, ai, rst, dx: "in, or beneath".
- *Exactly-once guide pattern.* arc, eng, dx: work item drained by an owner schedule, claimed with `set-at-if` (eng: "an owner-registered schedule or hook"). ai: refers to A-merge-receiver-guide. rst: "T25 gives the subscriber dedupe pattern".
- *Also:* rst names `remove` too and adds a `remove-at` 4xx cell; test levels: eng "`atomic-invocation`", rst "the default level", dx "`atomic`" (each with `eventual`).

**A-merge-forward-compat** (arc, eng) / **-requires** (ai, rst, dx, sec). Agreed: shape-derived, irremovable stamps merged with the deployer's `requires`; the existing check answers `501`; T7a keeps only the hiding; PR 2; fallback only after merge.
- *Writes that restamp.* arc: "deploy, profile redeploy, `PUT …:verb/policy`, code replacement and rollback". eng: "deploy, replace, options redeploy and rollback". dx: "deploy, replace, profile write and rollback". ai, rst, sec: "deploy, replace(ment) and rollback".
- *Single-author:* sec: check "the union of the stored tokens and the tokens the shape implies". arc: a token per future restrictive `HttpDecl` member; D18 after the check "so … `501`, not `403`"; hook, schedule, subscription and unknown-member test cells. dx: the record view and docs say the server adds them.

**A-merge-cli** (arc, eng, ai, rst, dx). Agreed: T27 after T3 and T20; four HTTP deploy flags; `RunsAsArg` gains `Caller`; host `warnings` printed; `--verify`/`--verify-secret` in PR 6; bridge stays in T23.
- *Turns.* arc, ai, rst, dx: about 90 (dx "in two dispatches"; rst "two dispatches if it passes 150"). eng: about 100.
- *Owner.* ai, rst, dx: host-engineer. arc: "owner per roster". eng: "the agent that owns `cli/` per the roster".
- *Error provenance in `restact call`.* arc, dx: A-ai-1's three-part test, "never by the problem+json test alone" (arc). ai: "treats an error body that is not problem+json as the verb's own". eng, rst: follows A-dx-1 ("a non-problem error body exits 1, not 4").
- *`--header` with an undeclared name.* arc, ai: "limited to the verb's declared names". dx: "refused locally with the declared list". rst: "warns when discovery does not list the name". eng: no limit stated.
- *`--llm allow`.* eng, rst: in PR 6. dx: "only if the v1 `llm=allow` cut is not taken". arc, ai: absent.
- *Replay line.* PR 5 in rst and dx; PR 6 in ai; arc lists it under `restact call` without assigning a half; absent in eng.

**A-merge-handle** (ai, dx). Agreed: `handle` under `0x03` only; `invoke` unchanged; strict keys (`500 invalid-verb-response` naming the key); case-insensitive headers; shadowing tests; setter error names `http=true`.
- *Non-object return.* ai: "treated as `invoke`'s would be". dx: "A non-object return gets 'handle returned a <type>; return {status, headers, body}'".
- *A returned member that conflicts with a setter call.* ai: "a conflicting member is the sticky refusal". dx: "A member therefore replaces what a setter call made during `handle` set (draft :289)".
- *Also (dx):* "Mode `0x01` never looks for `handle`"; guides, `.d.ts`, `.pyi`.

**A-merge-reaction** (sec) vs **-reaction-billing** (eng, ai, rst). Agreed: subscriptions and schedules bill their registrant; residual and drain stated.
- *Owner-registered hooks fired by a delivery.* sec: "checked against and debited to the owner's webhook account", with a T19 test. eng, ai, rst: "billed to their registrant('s own account)".
- *Follow-up.* eng: "A post-release issue covers re-keying owner-registered hook usage to the webhook account". ai: "a follow-up for a maintainer to read against events :155-157, not a v1 change". rst: none; adds the PR #90 sentence scoping http:909-911's "cannot exhaust".

**A-merge-dimensions** (arc, rst) / **-cost-dimensions** (eng). The three texts agree: storage bytes follow the cost account, the object count stays on `$owner` as residual. Differences are wording only (arc "Stays on the stamped `$owner`"; rst "Frame principal or `$owner`"); rst supplies N2 text; eng keeps "The isolation binary-write refusal is unchanged". The opposing text is A-engineer-2 as written (ai, dx, sec).

**A-merge-worlds** (arc only). Its ten-worlds branch keeps A-restact-9's "T11 derives llm and http world names consistently", which rst withdrew as contradicting schema:127-130. rst, ai and dx vote A-architect-8 directly.

**A-merge-d7** (rst only): a conditional MUST that lets a subtree-buffering server "MAY admit them". Opposed reading: see (d) 3.

**A-merge-webhook-spend** (rst only): call-time rule primary, refusal fallback; see (d) 6.

**A-merge-rate** (dx only). Overlaps A-architect-7r and A-security-9r. Shared: about 910 an hour per owner for `github` at 65536; a per-owner gauge and an 80% warning. dx alone puts both variable names in the served `guard-full` detail; arc names "the per-owner cap variable"; eng: the warning "fires once per crossing of the threshold".

**A-merge-cuts** (dx only): see (d) 4.

**A-merge-multinode** (arc only). Compatible with eng's "one row in `docs/configuration.md` satisfies all three"; the settings-hash follow-up is also in A-dx-13r.

**A-merge-receiver-guide** (ai only). It differs from the CAS texts on one point: the schedule drain "is serial and needs no `set-at-if`" and "MAY claim with `set-at-if`", where arc, eng, dx and sec have the schedule claim each item with `set-at-if`.

## (d) Votes that moved since Phase 1, and crossings

1. **Storage billing (crossing).** sec withdrew A-security-7: "the storage and object-count debits must follow `$owner` or the ledger drifts" (sec R4). At the same time eng ("The ledger I was protecting does not exist: `debit_storage` never credits"), arc (stance 6) and rst (stance 3) moved to A-security-7's position. ai and dx held A-engineer-2. The members disagree on a fact: sec says "a delete would credit an account that was never debited"; eng, arc and rst cite `quota.rs:646` as having no credit path. Result 3 to 3.
2. **Reaction billing (crossing).** arc withdrew A-architect-5's webhook-account branch, because "The events draft already bills the registrant normatively" (arc stance 2). sec moved from no position to that branch (A-merge-reaction), citing arc's F5a. ai withdrew its Phase 1 claim of a conflict with the standard ("a reading question for a maintainer"); rst hardened ("breaks two MUSTs", core:1739-1741, events:154-157).
3. **M2 (crossing).** rst moved from "a fixed v1 refusal on every server" to "a conditional MUST (A-merge-d7)". dx moved from "MAY, with a good detail" to "a fixed v1 refusal" and names A-restact-7 as its condition. eng "lean[s] to restact's fixed refusal"; ai "prefer[s] it"; sec "prefer[s] a fixed v1 refusal". rst also moved plan §7 item 12 from MUST to MAY.
4. **Cut order (crossing).** arc moved to the webhook token first, then T14, then the T23 halves. dx moved away from webhook-first: defer T14, cut `llm=allow`, then the webhook token. rst moved to the `llm=allow` cut first. ai turned the `llm=allow` refusal from a cut into a condition. ai and dx oppose cutting T23's HTTP half; arc lists "the T23 halves" third. eng: the webhook token "is the only cut that shortens the path". sec: webhook token first. All four never-cut lists share T7a, T8, T26, the isolation merge and the requires stamp; arc adds A-security-1, eng the CI wiring, dx T10, A-merge-handle, T23's HTTP half, T27's PR 5 half, T24 and T25.
5. **A-ai-2 / A-dx-14 and ADR-0137 D8.** ai withdrew its Phase 1 lead-text form after C1; its revision makes `structuredContent` always an envelope `{status, location?, body?}` with a declared envelope `outputSchema`, and offers "no MCP `outputSchema`" as a maintainer's alternative. dx's A-dx-14 makes no `outputSchema` primary, keeps a 200 object body in today's shape, adds `contentType`, and says "The AI Expert may substitute an advertised envelope `outputSchema`". ai: the bridge half "amend[s] ADR-0137 D8". rst: the facet half waits for PR #90. arc abstains.
6. **`llm=allow` on verify-gated verbs (crossing).** ai moved from A-ai-9's call-time rule to "v1 refuse `llm=allow`" as a condition. rst moved the other way, adopting A-ai-9's original primary in A-merge-webhook-spend, with the refusal as fallback. arc ("structurally I prefer the stated alternative"), eng ("It is my preference") and dx ("prefer its alternative") favour the refusal; sec: "Either branch satisfies me".
7. **A-merge-handle (crossing).** On a non-object return, dx's Phase 1 A-dx-3 treated it "as `invoke`'s would be", and ai's Phase 1 A-ai-8 required an object; in round 1 each adopted the other's rule. On a conflicting member, dx's Phase 1 text said "sticky refusal", and ai's merge now says that, while dx now says the member "replaces".
8. **A-restact-2's deploy refusal (crossing).** rst dropped it ("over-reach; no support"); dx ("the best DX in the CAS group") and sec ("the superset") adopted it.
9. **A-restact-9 (crossing).** rst withdrew it; ai and dx moved M1 from approve to conditions naming it.
10. **T1 merge gate (crossing).** arc narrowed A-architect-9 to "T1 does not merge to main before the go decision"; eng, ai and dx agree. rst dropped the go-decision gate ("Nathan's scope ruling moots the go decision") for a tag-time check.
11. **Subscriber dedupe.** eng conceded to A-ai-13's schedule drain; rst keeps "The subscriber pattern is the exactly-once one"; sec counts both as correct shapes (R8).
12. **Per-owner MAC permits.** arc withdrew A-architect-10's half-permits cap in favour of A-security-8; sec folded that cap into A-security-8r.
13. **Converged:** pin mismatch `503` (arc moved from 500); A-dx-4 `warning:` 6/6; A-ai-12 "below 400" → "2xx" (ai to sec F14); sec's M6 "object unless" → AwC.
