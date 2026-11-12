# Security Expert: debate round 1

## Responses

**R1. The six changed facts.** Five of them confirm Phase 1 findings or settle conditions. One changes how I weigh the guard.
- Fact 1 (#1306) confirms F1. It also gives A-security-1 a structure that already exists: the claim moves into the blocking closure beside `let _slot = slot;`, and `disarm()` runs only after the commit (`fix-1306` worktree, `host/src/invoke.rs:259`, `:358`). Plan :626 ("A request future dropped mid-run releases the claim (RAII like `IdemClaim`)") describes the structure #1306 removes, so it has to change.
- Fact 4 (research B4) confirms F2 and F3. Claim-to-commit can reach about 90 s + ε against a 90 s lapse, and nothing pins the record across the worker IPC.
- Fact 3 meets my M8 condition (the exhaustive `identity_headers` derivation). I drop that condition.
- Fact 2 is an open redirect inside M8. The facilitator's `//` clause closes the known vector. A-security-15 closes the class (R14).
- Fact 6 (research A1, A2) changes how I weigh the guard.
  - Stripe, Svix and Standard Webhooks re-sign every attempt. The identity is route + reference + MAC (D21), so a retry from those senders is a new identity, and the guard dedupes only byte-identical duplicates.
  - For `github` the guard does much more. A redelivery has the same body, so the same MAC and the same identity (A2, an inference). The scheme has no timestamp, so once a delivery is released, anyone holding its bytes can replay it until the secret rotates.
  - Two consequences follow. A long, conservative PostgreSQL lease costs almost no liveness, because it only delays exact duplicates and a github redelivery after a node death (R2). And the "answer below 400" guidance is security guidance, not only DX (R8).

**R2. The REST:ACT Expert's A-restact-4 and my A-security-2: the lapse.** A-restact-4 changed my mind on one point.
- My A-security-2 measured the lease as "max(the wall limit, the worker kill timeout) plus a margin" without saying whose configuration supplies those values. On a PostgreSQL cluster whose nodes have different `RESTACT_MAX_VERB_WALL_MS` or `RESTACT_WORKER_TIMEOUT_MS`, the checking node would judge another node's live claim by its own, shorter numbers. That is F2 again, across nodes.
- A-restact-4's fix is right: the claiming node stamps `lapse_at` in database time, and every node compares `now()` with the stamp.
- A-restact-4 alone still stamps at claim time, and research B4 shows claim time is the wrong origin. The permit wait sits between claim and execution, and with `RESTACT_REQUEST_TIMEOUT_MS=0` that wait is unbounded.
- The two amendments are compatible. A-merge-lapse combines them: a `lapse_at` stamped by the holder, stamped again at execution start, bounded before execution, with token-scoped release.
- Research B4 shows the default lapse is already wrong by ε (T_req 60 s + W 30 s = 90 s against a claim-to-commit of 90 s + ε; `docs/configuration.md:186`, `:191`). On Mem and Fs no lapse is needed at all. The holder is in-process, a panic unwinds and drops the guard (`Cargo.toml:81` keeps unwind), and a restart clears pending claims under the data-directory lock (D21's Fs bullet).

**R3. The Architect's A-architect-2, the REST:ACT Expert's A-restact-1, the Engineer's A-engineer-3 and my A-security-4: one gap, four mechanisms.** One combined amendment satisfies me: A-merge-isolation. From each colleague it takes:
- **Engineer, the refusal status.** For the pin mismatch I take `503 unavailable` (A-engineer-3a) over the Architect's `500`. The verb never ran, the claim is released, and the senders that retry, retry `503` (A1). A skew lasts only as long as a redeploy race, so a retryable status is accurate. Both statuses fail closed.
- **REST:ACT Expert, one verdict before the commit.** A-restact-1 changed my mind. My A-security-4 only made a post-commit breach safe for the claim. A-restact-1 makes such a breach rare by construction: the worker validates the assembled response against the pinned declaration before it commits, so it commits only on the verdict the parent will serve. The parent's check stays as defence in depth, and A-security-4's rule (the claim is accepted, never released) still governs the breach that remains.
- **Architect, one-way trust.** The cost account and the verified mark never come back from `WireResponse`. Claim, accept and release are parent-only.
- **Engineer, the explicit hand-over and the start-delay test seam** (A-engineer-3c, 3d).
- **Mine, the residual.** Research B8 bears on A-security-5. A same-uid worker can read the parent's `/proc/<ppid>/environ`, including `RESTACT_JWT_SECRET`, and any 0600 file such as the token file and the compile-cache key, which also crosses in `WireRequest` (research-memo-B.md:169, :391, :418). `PR_SET_DUMPABLE 0` blocks the environ read only.
  - The parent/worker split is therefore a parity mechanism, not a privilege boundary. ADR-0119's threat bound already places a same-uid compromise out of scope, so this is a residual-risk sentence plus a follow-up issue, not a gate on switching the token on.
  - I fold A-security-5 into the merge as parts (g) and (h).

**R4. The Engineer's A-engineer-2 against my A-security-7 (storage).** I concede, and I withdraw A-security-7.
- Storage bytes and object count are levels tied to an object's `$owner` (ADR-0129; `wasm_exec.rs:2622`), not rates.
- Debiting a delivery's write to the webhook account while the object's `$owner` is another principal splits the debit from the later credit at delete. A ledger that drifts is a quota bypass of its own: a delete would credit an account that was never debited.
- A-engineer-2 keeps the risk I cared about as a stated residual: a `runs_as=caller` receiver fills the shared anonymous storage and object counts, which every other owner's anonymous-writing receiver draws on. Its "use `runs_as=owner` for receivers that store data" advice is the right steer. A-security-11's deploy warning makes that advice visible at the moment it matters, so I keep A-security-11 as a recommendation.

**R5. The Architect's A-architect-5 against the AI Expert's A-ai-13: reaction billing.** I side with the Architect for owner-registered hooks, and with the AI Expert for everything else. A-merge-reaction combines them.
- The draft's cost section bounds the webhook account "so that deliveries cannot exhaust the quota that the owner's own requests draw on" (draft :909-911).
- Hooks are billed to their registrant (`wasm_exec.rs:770-775`; `process_exec.rs:707-720`, per the Architect's F5a). An owner-registered `onChange` hook on objects a receiver writes is therefore driven by third parties and paid from the owner's own account. Research A4 shows how cheaply a third party drives a public-repository receiver: 80 content creations per minute per GitHub account, and anyone can install a public App.
- Debiting that hook to the owner's webhook account does not contradict ADR-0039. The registrant still pays. D20 only picks which of the registrant's two accounts. Research B5 adds precedent for billing the trigger (ADR-0044).
- Subscriptions are asynchronous, so carrying the account across the bus is a larger change. For those I take A-ai-13's position (registrant billing, stated as residual), plus its pattern, which bounds spend by construction: the receiver writes a work item, and an owner-registered schedule drains a fixed number per tick.

**R6. The Architect's A-architect-6, the REST:ACT Expert's A-restact-5 and my A-security-6: `Idempotency-Key`.** One wording: A-merge-idem. It adds an argument the three papers did not make.
- The idempotency cache key is `principal.label() \0 route \0 key` (`host/src/invoke.rs:294`). After D19's swap, every delivery shares the `anonymous` namespace with every unauthenticated caller of that route.
- If any idempotency lookup ran before step 6, an unsigned request carrying a sender's key would be served the delivery's stored response, which leaks it to anyone who guesses or observes the key.
- "Ignored" keyed on the record (verify present), not on the outcome of verification, removes that ordering dependency by construction. A step-order argument in review would only enforce it by procedure.

**R7. The AI Expert's A-ai-9 (model spend).** I support it, and I make it a condition of M5.
- A model-calling receiver on a public repository is model spend funded by third parties (A4).
- Its first bullet puts `llm` and egress on the same key that compute uses.
- If the maintainer declines to qualify ADR-0095 item 8, its F15 branch is ADR-local and stricter than the draft: refuse `llm=allow` on a verify-gated verb in v1. Either branch satisfies me.
- The REST:ACT Expert's A-restact-14 is the conformance half of the same worry: D20's "with no quota configured, neither account is bounded" against the draft's unconditional "MUST bound each webhook account". I approve it but leave it to that lens as a condition.

**R8. The AI Expert's A-ai-12, the DX Expert's A-dx-9 and my A-security-9.**
- A `github` delivery released by a 4xx has no timestamp and no retained identity. It stays replayable by anyone who holds its bytes (logs, proxies, and the `X-Github-Encoded-Secret` incident in research A's adjacent facts) until the secret rotates. Every replay reruns any model call. "Answer below 400 for an event you won't act on" is therefore anti-replay guidance. I add the reason to A-security-9 (revised).
- Research A1 adds a sharper case. A sender that times out and re-signs produces a new identity, which runs concurrently with the first delivery. An HTTP frame cannot use `set-at-if` (R9), so a receiver cannot deduplicate inside the frame.
- The Engineer's subscriber pattern (A-engineer-1) and the AI Expert's work-item pattern (A-ai-13) are therefore the only correct shapes for an act-once receiver. The safe form writes a work item at a path derived from the signed event identifier, so concurrent writes converge, and claims it with `set-at-if` outside the HTTP frame.

**R9. The REST:ACT Expert's A-restact-2, the Engineer's A-engineer-1 and the Architect's A-architect-3: `set-at-if`.**
- I take A-restact-2 as the superset: the refusal, the deploy refusal for `http=true` with `requires` naming `object-cas`, `remove-at` named beside `set-at`, and the PR #90 sentence.
- The other two are compatible with it, and I approve all three. A CAS evaluated at call time but committed with a buffered write set later is a TOCTOU. Refusing it in every HTTP frame fails closed.
- `object-cas` stays advertised. It is frame-scoped, and R8's patterns need it in the subscriber and the schedule.
- `remove-at` is already buffered under atomic invocation (`wasm_exec.rs:2948`). Naming it in D9 and testing it pins that it falls inside D9's discard.

**R10. The Architect's A-architect-1, the Engineer's A-engineer-5 and the REST:ACT Expert's A-restact-11: forward compatibility.** These are one amendment: A-merge-requires.
- I add one belt. The run-time check takes the union of the stored `requires` and the tokens the record's shape implies, so a record that somehow lacks the stamp still fails closed.
- The stored stamp is what protects a binary that cannot parse `HttpDecl`. The shape union protects against a write path that forgets the stamp.

**R11. The Engineer's A-engineer-7 and my A-security-10.**
- The `image-boot-smoke.sh --release` cell satisfies the artifact-level half of A-security-10. Research B2 shows nothing exercises the gate today outside T26's own test.
- I keep the profile check and the docs note.

**R12. The Engineer's A-engineer-4.** I approve all four parts, with two notes.
- **(a)** Research C5 (about 800 syncs/s at p50 1.2 ms) and A3 (545 deliveries/h for a busy org) say throughput doesn't need group commit. The off-reactor half is the real point, and accepting inside the blocking closure (A-security-1) gives it for free. Coalescing must keep "`fdatasync` before the response is sent" for every identity in the batch.
- **(c)** Research B6 supersedes "0015 today": the number is 0018, or the next free number at dispatch. Because sqlx silently applies a lower-numbered migration added later, T17 also re-checks the number against `origin/main` at merge.

**R13. The DX Expert's A-dx-10 (audit rate limits).** I approve it, with one note on scope.
- Step 6 belongs in the rate-limited set with steps 1 to 4. A forged MAC costs an attacker nothing, so every step before acceptance is attacker-driven volume.
- The post-verification lines must never be rate-limited: `guard-full`, `claim-lost`, worker-integrity failure, and `outcome=unknown`. Only key holders reach them, so they are low in volume and high in signal.

**R14. The facilitator's `//` fact (M8).**
- The clause fixes the vector the T4a review found. Research C3 shows the class: url 2.5.8 rewrites form-1 bytes in exactly two ways, and the server sends its own serialization.
- A-security-15 checks the grant against the origin of the exact bytes sent, resolved against the request URL. That closes the class whatever a future url release does. It is one re-parse of a string the server already holds. The `//` clause stays as the named instance.
- I also endorse the REST:ACT Expert's M8 condition: conformance compares `Location` after serialization, never as echoed text.

**R15. Smaller responses.**
- **The Architect's A-architect-4.** I approve it. Today a hook started by `run_tree` with an empty call stack reads the root request's context (`wasm_exec.rs:4387-4389`). That is a cross-tenant read under registrant authority. HTTP headers are already safe there (D6: `request.header` is `invalid-input` outside an HTTP frame), so the leak today is the negotiation context only. That is low severity, so I hold it as a recommendation, not a condition.
- **The Architect's A-architect-11.** The typed `CostAccount` is the structural form of D20. It makes passing a principal label where an account belongs a compile error. I strongly approve it.
- **The Architect's A-architect-10.** Its optional half-of-the-MAC-permits cap per owner tag pairs with my A-security-8. I fold it into A-security-8 (revised).
- **The AI Expert's A-ai-6.** Objects written by deliveries hold third-party text. An agent that reads one could be told to "redeploy with verify=none". Putting the widening operations behind `allow_verb_admin`, while setting `verify` stays ungated, closes that confused-deputy path in the bridge. I strongly approve it.
- **The AI Expert's A-ai-11 and the DX Expert's A-dx-1 and A-ai-1.**
  - The forged-refusal cell under isolation pins ADR-0147's attested codes on the worker path.
  - The CLI and bridge provenance rules rely on a verb never emitting `application/problem+json`. That cell is what makes those rules sound.
- **The Engineer's A-engineer-6(c).** I approve the early flag-to-predicate refactor if `atomic-test.sh`, `object-parity-test.sh` and `remove-test.sh` run on both backends on that commit. The predicate decides which frames buffer, which is D9's discard property.
- **The Architect's A-architect-9 and the REST:ACT Expert's A-restact-8.** They are compatible: the branch starts now, and the merge to main is gated. Security-neutral apart from the Architect's "fallback only after A-architect-1 has merged", which I adopt into A-merge-requires.
- **M2 (the REST:ACT Expert).** I prefer a fixed v1 refusal in PR #90 (A-restact-7) to a MAY. A sender, client or verb author cannot rely on a MAY. The ADR already refuses, so this doesn't change my M2 vote.
- **M10 cut order.** The webhook token goes first, through D2's fallback. T17 and T21 carry the new persistent security state. The Architect's precondition, that the fallback is invocable only once the requires stamp has merged, makes that cut safe. Refusing `llm=allow` first (the AI Expert) is compatible, and is A-ai-9's F15 branch.
- **The GitHub delivery-id gap (facilitator).** Endorsed for PR #90. It has no effect on our identity, which doesn't use `X-GitHub-Delivery`. It does change what a receiver's own dedupe on that header means.

## Stance changes

1. **A-security-7 withdrawn** in favour of A-engineer-2. The Engineer's rates-versus-levels argument is right: the storage and object-count debits must follow `$owner` or the ledger drifts (R4). The risk survives as A-engineer-2's residual plus A-security-11's warning.
2. **The lapse is stamped by the claiming node** (A-restact-4). It is no longer computed from configuration on the checking node, which was a cross-node hole in my own A-security-2 (R2). It is now A-merge-lapse.
3. **The pin-mismatch status is `503`**, the Engineer's choice, not a refusal with `500`. **The worker validates the response before it commits**, which the REST:ACT Expert convinced me makes the post-commit breach rare by construction (R3).
4. **A-security-1 extended, not reversed.** I read the worker reap path (`host/src/process_exec.rs:606-700`). A worker killed after its commit and before its response leaves the parent with no outcome, so the claim must be accepted, not released. Releasing it lets a duplicate run twice. Accepting it costs at most one github redelivery, which then answers the replay without running.
5. **Research A1/A2 changed my weighting** (R1). The guard dedupes only exact duplicates for re-signing senders. For `github` it is the only replay defence, and the scheme has no timestamp. That makes a conservative lease cheap and the below-400 guidance a security matter.
6. **M6: from "object unless" to approve-with-conditions.** #1306 makes A-security-1 an existing pattern. My vote on M6 is object if A-security-1 or A-merge-lapse fails.
7. **M8 condition replaced.** The `identity_headers` derivation landed (fact 3). The new condition is A-security-15 (fact 2).
8. **Reaction billing.** I took no position in Phase 1. I now hold A-merge-reaction (R5).

## Amendment revisions

1. **A-security-1 (revised; D21, plan :626, T21 step 9, T7). The claim's fate belongs to the execution, in #1306's structure.**
   - **The structure.** Replace plan :626's last sentence with: "The claim guard moves into the blocking closure beside the in-flight slot and the wasm permit, as restactd#1306 moves `IdemClaim`. A future dropped before the closure starts releases the claim. Once the closure starts, only the execution's outcome decides it."
   - **Accept** when the commit returns `Ok` (in-process), or when the worker returns a decodable response that reports a commit (isolation).
   - **Release** only when the host knows nothing was committed:
     - an error return;
     - a status of 400 or more (D9 discards);
     - a refusal before the verb ran;
     - the record-pin refusal of A-merge-isolation;
     - a `Command::spawn` error.
   - **An unknown outcome is accepted, never released.** That covers a worker killed at the deadline with no decodable response, killed by a signal, exiting with unparseable or over-limit stdout, or lost to a wait error (`host/src/process_exec.rs:606-618`, `:633-645`, `:667-700`).
     - Such a worker may have committed before it died, and on Fs a SIGKILL can leave a partial commit (research B4).
     - The audit line records `outcome=unknown`.
     - The ADR states the residual: a github admin redelivery of such a delivery within 72 h answers the replay `200` without running. A re-signing sender's retry is a new identity and runs.
   - **Tests first** (unchanged from Phase 1):
     - the client disconnects mid-run, and a resend during the run answers `409`;
     - after the commit, the resend answers `200` with `Restact-Webhook-Replay: 1`;
     - exactly one write persists;
     - the same cells for `Idempotency-Key`, on Mem, Fs and PostgreSQL, under both isolation modes.
   - **New isolation cell:** a worker killed after its commit and before its response (test seam) leaves the identity accepted, and a resend answers the replay.
   - **T7** rebases on #1306 and makes no separate change.

2. **A-security-2: withdrawn.** It is replaced by A-merge-lapse.

3. **A-merge-lapse (new; replaces A-security-2 and A-restact-4; D21 Lapse, T17).**
   - **(a) Mem and Fs.** A pending claim never lapses: its holder is the claiming process's blocking closure (A-security-1). Delete the lapse rule for these stores.
   - **(b) PostgreSQL rows.** Each claim row carries a random 128-bit claim token and a `lapse_at`, both written by the claiming node. The lapse test on every node compares the database's `now()` with `lapse_at`, and never computes a lapse from the checking node's configuration.
   - **(c) The two stamps:**
     - At claim, `lapse_at = now() + P + 30 s`, where P is the pre-start bound in (d).
     - At execution start, when the closure begins with its permit, one `UPDATE … WHERE id = $1 AND token = $2 AND state = 'pending'` sets `lapse_at = now() + E + 30 s`.
     - E bounds execution start to accept. With accept at the commit point, E = max(`RESTACT_MAX_VERB_WALL_MS` + `RESTACT_PG_OP_TIMEOUT_MS`, `RESTACT_WORKER_TIMEOUT_MS`): 65 s at defaults, so the lease is 95 s. If accept follows the post-commit hooks, E adds their bound.
     - The ADR states the formula for the accept point it chooses.
     - If the start stamp updates no row, the claim was lost: the verb does not run, and the delivery answers `503 unavailable`.
   - **(d) The pre-start bound.** A verified delivery waits for its wasm permit no longer than P = `RESTACT_MAX_VERB_WALL_MS`, whatever `RESTACT_REQUEST_TIMEOUT_MS` says. It then releases its claim and answers `503 unavailable`, which the senders that retry, retry (research A1). This removes D21's "with the timeout disabled, twice the maximum wall time plus 60 seconds" case on every store.
   - **(e) Token-scoped accept and release.** A node never accepts or releases a claim it no longer holds. A token-scoped accept that updates no row logs a `claim-lost` audit line.
   - **(f) Tests (T17, T21):**
     - two PostgreSQL nodes with different wall and worker timeouts: a long delivery on the slower node answers `409` on the faster node for its whole run (A-restact-4's leg);
     - a claim whose node is killed lapses at `lapse_at`, and a redelivery then runs;
     - a node whose claim was lost does not run (test seam);
     - on Mem and Fs, a claim held past 2 × (T_req + W) still answers `409`.
   - **(g) Residual risk.** A node that stalls past its lease (a suspended VM, or a store call beyond its op timeout) can commit after another node has run the same identity.
     - Follow-up issue, not a condition: on PostgreSQL in-process, the accept joins the frame's commit transaction, fenced on the claim token, so a lost claim aborts the commit.

4. **A-security-3 (unchanged).** "The route" is the resolved record's stored definition route, never request text. Test: the same delivery sent to a percent-encoded spelling of the route answers the replay.

5. **A-security-4: withdrawn.** It is merged into A-merge-isolation (a), (e).

6. **A-security-5: withdrawn.** It is merged into A-merge-isolation (g), (h), with research B8's additions.

7. **A-merge-isolation (new; replaces A-architect-2, A-restact-1, A-engineer-3, A-security-4 and A-security-5; D13, D21, T8, Residual risk).**
   - **(a) The pin.** `WireRequest` carries the SHA-256 of the parent's resolved `DeploymentRecord` in canonical JSON, which covers the code sha, `HttpDecl` with `verify`, `runs_as`, the grants and `requires`.
     - The worker computes the same digest over the record it resolves. On a mismatch it refuses before running, with `503 unavailable`.
     - The parent releases the claim, since the verb never ran.
   - **(b) One verdict.** The worker validates the assembled response against the pinned declaration before it commits, so it commits only on the verdict the parent will serve. Both sides use the pinned `HttpDecl`, so the double header filter goes.
   - **(c) One-way trust.** The verified mark, the cost account and the switch values flow parent to worker in `WireRequest`, as an explicit hand-over (as `RESTACT_DELEGATION`), never through a worker re-parse. The parent never reads any of them back from `WireResponse`.
   - **(d) Where integrity lives.** D13 states that under isolation the worker's host code performs the commit, the D18 entry gate, the `requires` check and the off switch, and that the parent's re-validation guards the response edge only.
   - **(e) A parent breach.** A breach the parent finds after a worker returned is audited as a worker-integrity failure and answers `500 invalid-verb-response`. Its replay or idempotency claim is accepted, never released.
   - **(f) The guard belongs to the parent.**
     - `webhook_claim`, `webhook_accept` and `webhook_release` run only in the parent.
     - The Fs guard file's load, compaction and `.tmp` cleanup run only in the parent's `SharedState` construction, never in `FsStore::open` (A-engineer-4b).
     - A test pins that a worker's open leaves the file untouched.
     - This stops an honest worker's bug, not a subverted worker (g).
   - **(g) Residual risk, verbatim:** "Process isolation is not a privilege boundary. A worker runs as the server's user and opens the same store. A sandbox escape in a worker can read the parent's environment and the server's 0600 files, commit any writes, and still be answered 500. Verification in the parent gives the two backends one behaviour and keeps the webhook key out of the worker; it does not contain an escape (ADR-0119's threat bound)."
   - **(h) A post-release follow-up issue, not a condition:**
     - the worker drops `RESTACT_SECRETS_TOKEN_FILE` (`secrets.rs:709-711`) and takes the mount pattern from `WireRequest`;
     - the parent sets `PR_SET_DUMPABLE 0` (research B8: it blocks the environ read only);
     - review whether the compile-cache key must cross in `WireRequest` (research-memo-B.md:169);
     - uid, landlock or seccomp separation for the worker.
   - **(i) T8 tests:**
     - a redeploy between the parent's lookup and the worker's start (test seam) gives `503` and no write;
     - a redeploy that narrows `http_produces` between parent and worker never yields persisted writes with a `500`;
     - a `WireResponse` naming another cost account or a verified mark changes nothing.

8. **A-security-6: withdrawn.** It is merged into A-merge-idem.

9. **A-merge-idem (new; replaces A-architect-6, A-restact-5 and A-security-6; D14, D19, T21).**
   - **D14:** "A verify-gated route ignores `Idempotency-Key`. The host neither looks it up, claims it nor stores an entry for it, under any principal; the replay guard is the delivery's only deduplication."
     - The rule is keyed on the record (`verify` present), not on the outcome of verification, so no ordering of steps reaches the idempotency store first (R6; `host/src/invoke.rs:294`).
   - **D19:** a verified delivery carries no delegation actor and no sub-token scope. `caller.actor()` and `caller.invoker()` answer none. A credential, when present, serves only step 3's `execute` check.
   - **Tests:**
     - a delivery with `Idempotency-Key` sent under two valid signatures runs twice and leaves no idempotency entry;
     - an unsigned request with the same key gets the `403`, never a stored response;
     - a delivery with a delegated credential shows the verb no actor or scope.
   - **PR #90:** plan section 7, the Architect's item 17.

10. **A-security-7: withdrawn,** in favour of A-engineer-2 (R4).

11. **A-merge-reaction (new; settles A-architect-5's open choice and replaces A-ai-13's first bullet, keeping its second and third; D20, T19, T25, Residual risk).**
    - **(1) Owner-registered hooks.** A lifecycle hook fired by a verified delivery's commit, whose registrant is the verb's owner, is checked against and debited to the owner's webhook account, as the delivery itself is.
      - The hook keeps its registrant authority, and the registrant still pays, so ADR-0039's rule stands. D20 picks which of the registrant's two accounts (draft :909-911).
    - **(2) Everything else.** Hooks registered by anyone else, subscription deliveries and schedule firings are billed to their registrant, unchanged (ADR-0039, ADR-0045).
    - **(3) Residual risk:** "An owner-registered subscription to a receiver's topic lets senders spend the owner's own account at the sender's event rate."
      - T25 recommends A-ai-13's pattern for costly follow-up work: the receiver writes a work item at a path derived from the signed event identifier, and an owner-registered schedule drains a fixed number per tick through `obj.query`, claiming each with `set-at-if`.
    - **(4) Residual (A-ai-13):** a subscription drops deliveries inside the min-gap after the sender got its 2xx.
    - **(5) T19 test:** a delivery whose commit fires an owner-registered `onChange` hook leaves the owner's own fuel and call counts unchanged, and debits the webhook account.

12. **A-merge-requires (new; replaces A-architect-1, A-engineer-5 and A-restact-11; D3, D4, T3, T7a, PR 2).**
    - In PR 2, whether or not the scope fallback is taken, `HttpDecl` with `verify` (scheme, reference, `accepted_by`) enters the record.
    - On every deploy, replacement and rollback, the host derives the record's `requires` from its shape: `verb-http-handler` whenever `http` is present, and `webhook-verification` whenever `verify` is. It is recomputed on every write and cannot be removed by the deployer.
    - The run-time refusal is the existing `requires` check in `invoke_core` and the worker (#1159), taken over the union of the stored tokens and the tokens the shape implies. T7a keeps only the discovery and `/openapi.json` hiding, keyed on the same predicate.
    - **T7a test:** a stored record JSON carrying `http.verify`, loaded by a build with webhook verification off, answers `501` at the `:verb` route, the MCP facet and accessor dispatch, and is absent from discovery and `/openapi.json`.
    - D2's scope fallback is invocable only once this has merged.

13. **A-security-8 (revised; D17, T21, T25).**
    - On top of single-flight per reference, at most one in-flight key resolve per owner tag (F6), and at most half of the MAC permits per owner tag (A-architect-10's option).
    - If declined, add a Residual-risk line for F6.
    - T25 incident guidance: revoke through `verifiers` or the owner's `read` first, which takes effect at once on every node, then rotate. A deleted secret value keeps verifying on other nodes for up to 30 s.

14. **A-security-9 (revised; D21 capacity, T17, T25).**
    - A per-owner fill gauge, and an audit warning at 80% of the owner cap.
    - The docs cover the capacity arithmetic:
      - the implied sustained rate: 65,536 per 72 h is about 910 per hour, or 15 per minute, per owner for `github`, against research A3's 545 per hour for a busy organisation;
      - a full owner cap refuses all of that owner's verify-gated routes for up to 72 h, and GitHub never retries (A1);
      - anyone can raise events on a public repository (A4: 80 per minute per account), so a `github` receiver for a public repository runs under a separate owner principal.
    - The guide tells receivers to answer 2xx for events they ignore, and says why: a released `github` delivery has no timestamp and stays replayable by anyone holding its bytes until the secret rotates (R8).

15. **A-security-10 (revised; D2, T26).**
    - The artifact-level half is met by A-engineer-7's `image-boot-smoke.sh --release` cell, together with the release workflow running the built binary with each unfinished switch on and expecting the refusal.
    - Unchanged:
      - a static check fails if any profile used by release artifacts sets `debug-assertions`;
      - the docs say an embedder's own profile override voids the gate.

16. **A-security-11 (unchanged; recommended).** A deploy warning when `verify` is set, `runs_as` is `caller`, and the verb imports `object`. It now carries A-engineer-2's residual: "this receiver's writes count against the shared anonymous storage".

17. **A-security-12 (unchanged).**
    - A verify-gated verb reached through a named compose, a `*:` pattern, accessor dispatch, a hook, a schedule, a subscription or the MCP facet answers `403` and takes no claim.
    - The verified mark is consumed at the root, and no non-root frame sees it.
    - A rollback keeps `verify`, as a replacement does (`host/src/wasm_exec/manage.rs:383`).

18. **A-security-13 (revised; PR #90, routed to a maintainer as standard changes).**
    - Claims (draft :867-871): replace "or a request that ended before the verb returned" with "or a request that ended before the verb began to run. A server MUST NOT release a claim while the verb may still commit, or when it cannot tell whether the verb committed."
    - Identity (draft :852-853): add "the route is the verb's route as defined, not the text of the request target".
    - I also endorse the facilitator's `/.//evil.example/` vector and the GitHub delivery-id correction.

19. **A-security-14 (new; plan T8, T17, T21, T22).**
    - A security review round on the T8 isolation diff and the T17 and T21 diffs, against A-security-1, A-merge-lapse, A-merge-isolation and A-security-12, before T22 switches `webhook-verification` on.
    - If it doesn't clear in time, D2's scope fallback is taken. This was my Phase 1 M10 condition, now given an id.

20. **A-security-15 (new; D11, T4a).**
    - The server checks the redirect grant against the origin of the exact `Location` value it will send, resolved against the request's URL by re-parsing that serialization, and then sends exactly that value. A path-form (same-origin) grant passes only when the resolved origin equals the request's.
    - The facilitator's `//` clause stays as the named instance.
    - T4a tests `/.//evil.example/x`, `/..//evil.example` (research C3) and `/\evil.example` (WHATWG treats `\` as `/` in special schemes).

## Final votes

**Motions**
- M1: approve. Weighed lightly; the WIT shape is security-neutral under ADR-0116.
- M2: approve. I prefer the fixed v1 refusal in PR #90 (A-restact-7).
- M3: approve-with-conditions: A-merge-idem, A-restact-2
- M4: approve-with-conditions: A-merge-isolation, A-security-12
- M5: approve-with-conditions: A-engineer-2, A-merge-reaction, A-ai-9 (either branch)
- M6: approve-with-conditions: A-security-1, A-merge-lapse, A-security-3, A-security-9, A-engineer-4. If A-security-1 or A-merge-lapse fails, this vote is object: the guard would not stop the replay it exists to stop.
- M7: approve-with-conditions: A-security-8 (either branch)
- M8: approve-with-conditions: A-security-15
- M9: approve-with-conditions: A-merge-requires, A-security-10
- M10: approve-with-conditions: A-security-14, A-engineer-7. The cut order is the webhook token first, through D2's fallback, once A-merge-requires has merged.
- M11: approve. Weighed lightly.
- M-final: approve-with-conditions: A-security-1, A-merge-lapse, A-security-3, A-security-9, A-engineer-4, A-merge-isolation, A-security-12, A-merge-idem, A-restact-2, A-engineer-2, A-merge-reaction, A-ai-9, A-security-8, A-security-15, A-merge-requires, A-security-10, A-security-14, A-engineer-7

**Merged amendments (mine)**
- A-merge-lapse: approve
- A-merge-isolation: approve
- A-merge-idem: approve
- A-merge-requires: approve
- A-merge-reaction: approve

**Architect**
- A-architect-1: approve (as merged into A-merge-requires)
- A-architect-2: approve (as merged into A-merge-isolation)
- A-architect-3: approve
- A-architect-4: approve
- A-architect-5: approve (as settled by A-merge-reaction)
- A-architect-6: approve (as merged into A-merge-idem)
- A-architect-7: approve
- A-architect-8: abstain (world naming and reporting are outside my lens)
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve

**Engineer**
- A-engineer-1: approve
- A-engineer-2: approve
- A-engineer-3: approve (as merged into A-merge-isolation)
- A-engineer-4: approve (part (c) reads 0018, or the next free number at dispatch, re-checked at merge)
- A-engineer-5: approve (as merged into A-merge-requires)
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve
- A-engineer-9: approve
- A-engineer-10: approve

**REST:ACT Expert**
- A-restact-1: approve (as merged into A-merge-isolation)
- A-restact-2: approve
- A-restact-3: approve
- A-restact-4: approve (as merged into A-merge-lapse)
- A-restact-5: approve (as merged into A-merge-idem)
- A-restact-6: approve
- A-restact-7: approve
- A-restact-8: approve
- A-restact-9: abstain (world derivation for discovery labels is outside my lens)
- A-restact-10: approve
- A-restact-11: approve (as merged into A-merge-requires)
- A-restact-12: approve
- A-restact-13: approve
- A-restact-14: approve

**AI Expert**
- A-ai-1: approve
- A-ai-2: approve
- A-ai-3: approve
- A-ai-4: approve
- A-ai-5: approve
- A-ai-6: approve
- A-ai-7: approve
- A-ai-8: approve
- A-ai-9: approve
- A-ai-10: approve
- A-ai-11: approve
- A-ai-12: approve
- A-ai-13: approve. Its second and third bullets are in A-merge-reaction. Its first bullet is my fallback if A-merge-reaction fails.
- A-ai-14: approve
- A-ai-15: approve
- A-ai-16: approve
- A-ai-17: approve
- A-ai-18: approve

**DX Expert**
- A-dx-1: approve
- A-dx-2: approve
- A-dx-3: approve
- A-dx-4: approve
- A-dx-5: approve
- A-dx-6: approve
- A-dx-7: approve
- A-dx-8: approve
- A-dx-9: approve
- A-dx-10: approve (step 6 belongs in the rate-limited set; the post-verification lines are never rate-limited, R13)
- A-dx-11: abstain (the names are security-neutral)
- A-dx-12: approve
- A-dx-13: approve

**Security Expert (as revised)**
- A-security-1: approve (revised)
- A-security-2: withdrawn; replaced by A-merge-lapse
- A-security-3: approve
- A-security-4: withdrawn; replaced by A-merge-isolation
- A-security-5: withdrawn; replaced by A-merge-isolation (g), (h)
- A-security-6: withdrawn; replaced by A-merge-idem
- A-security-7: withdrawn; replaced by A-engineer-2
- A-security-8: approve (revised)
- A-security-9: approve (revised)
- A-security-10: approve (revised)
- A-security-11: approve
- A-security-12: approve
- A-security-13: approve (revised)
- A-security-14: approve (new)
- A-security-15: approve (new)
