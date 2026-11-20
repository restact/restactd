# Engineering Expert: debate round 1

Code citations are to `origin/main` unless marked. "Plan" is `975-plan.md`; "ADR" is ADR-0161 in the fix-975
worktree.

## Responses

### New evidence I bring to the debate
- **The `set-at-if` refusal already exists, and the plan already widens it.** `wasm_exec.rs:2550` returns
  `unsupported-consistency` ("set-at-if is not admitted under the atomic-invocation level; ...") whenever
  `ctx.atomic_invocation` holds. Plan T6 (plan:267) replaces every test of that flag with the per-frame predicate,
  and it names this site (about 2547). So once T6 lands, an HTTP frame refuses `set-at-if` whatever the draft says.
  This settles the M3 merge question, and it is why I withdraw my N1 "MAY" below. What remains is wording, a
  detail text that does not claim "the atomic-invocation level" on an `eventual` host, and tests.
- **`remove-at` is already buffered.** At the atomic level a foreign `remove-at` goes to `buffer_foreign_remove`
  (`wasm_exec.rs:3271`). So naming it in D9 (A-restact-2) costs text and T6 cells, not code.
- **The root request carrier already exists.** `invoke_core` reads `crate::request::current()` only when the call
  stack is empty (`wasm_exec.rs:4387-4391`), and the worker receives it (`process_exec.rs:806`). A-architect-4's
  single carrier extends this seam rather than building a new one.
- **The two-node PostgreSQL harness already exists.** `scripts/postgres-test.sh:4` runs nodes A and B against one
  database. A-restact-4's two-node leg is therefore a cell in it, not a new harness.
- **Review base rate.** T3, T4 and T18 were implemented and reviewed on 11-10.
  - T3 needed three review rounds: R1 had 2 Critical and 4 Important findings (`975-t3-review.md:10`), R2 had 1
    Important (:255), and R3 turned on a narrow spec point (:394) before the coordinator approved it (:509).
  - T4 needed two rounds (`975-t4-review.md:6`, :243), and its follow-up T4a drew a Critical (:364).
  - The plan's calendar assumes about one round per task. Two to three rounds is the observed rate, and it bears
    on M10.
- **No replay-cap variable name exists in code yet.** `rg RESTACT_WEBHOOK_REPLAY_MAX` over the fix-975 worktree
  finds only the ADR, so A-dx-11's rename is free today.

### M1: WIT shape
- **Architect A-architect-8 (a curated set, or no new world family before #1302).**
  - For the curated set: B3 shows that unused imports are pruned, so a guest built against a bigger world carries
    nothing it does not call. Each world is also another fixed choice in the SDK's `build.rs` (B3) and another
    feature combination that `clippy-guests` must compile.
  - Against it: restact's F10 is right that the llm precedent's label is already dropped from discovery, and ten
    worlds are mechanical text.
  - Engineering verdict: the cost difference this release is small. The cost that matters is the growth of the
    SDK feature matrix, which the fallback sentence caps. I approve A-architect-8, weighed lightly.
- **Restact A-restact-9:** approve. Fixing T11's derivation for `llm` is a few lines in the same function.
- **The T1 contest (A-restact-8 against A-architect-9).** The two are compatible: build and review T1 now on a
  branch, and merge it only with item 1 decided and a go decision taken.
  - The engineering catch: T5 through T15 all build on T1's bindings. If T1 stays unmerged until the end, the whole
    verb half becomes a stacked series against a moving `wasm_exec.rs`.
  - So the go decision belongs **before T5 is dispatched**, not at the switch-on. I put this in A-engineer-6 (g).
  - I also approve A-restact-8's `403 disallowed-import` test fix.

### M2: D7
- **Restact (a fixed v1 refusal against a MAY).**
  - For the fixed refusal: the host already refuses action callees under D7, so the code is the same either way. A
    fixed rule is one deterministic conformance assertion. A MAY cannot be asserted without a discovery member
    saying which way the host chose.
  - Against it: it is a standard choice, outside my lens.
  - I lean to restact's fixed refusal on test-story grounds. I approve dx A-dx-6 (d), the detail that names the
    workaround.

### M3: execution model
- **The `set-at-if` merge (architect A-architect-3, my A-engineer-1, restact A-restact-2, ai).**
  - Given `wasm_exec.rs:2550` and plan:267 (above), "refused in every HTTP frame" is what the plan builds. The draft
    should say so as architect's item 15 does: "MUST refuse ... rather than commit it before the frame returns". A
    MAY would leave conformance nothing to check.
  - On restact's deploy-time refusal: the comment beside `wasm_exec.rs:2550` says discovery withdraws `object-cas` at
    the atomic level so the incompatibility is discoverable before any call. An HTTP frame on an `eventual` host
    keeps `object-cas` advertised, because other verbs may use it. So `400` at deploy for `http=true` with
    `requires` naming `object-cas` is the discoverable equivalent, and it is cheap now that `parse_requires`
    exists (`management.rs:242`).
  - **I concede to ai (A-ai-13) on the receiver pattern.** My "publish an event and dedupe in the subscriber" runs
    into the subscription min-gap drops. Use a work item keyed by the signed event id instead, claimed with
    `set-at-if` in an owner-registered schedule.
  - Merged as **A-merge-cas**.
- **Idempotency-Key (architect A-architect-6, restact A-restact-5, security A-security-6).**
  - Security's wording carries the mechanism: drop the header at the swap, before idempotency handling.
    Architect's carries the effect: it is ignored. Restact's is where D14 records it.
  - One deterministic test closes it: no idempotency row on any store after a delivery that carries the header.
  - **Sequencing:** #1306 (branch `fix/1306-idem-claim-lifetime`, open) is restructuring this very path in
    `invoke.rs`. T7 should depend on #1306, not redo it.
  - Merged as **A-merge-idem**.
- **Restact A-restact-3 (ADR-0158's floor for buffered events):** approve.
  - ADR-0158 D7 already gives the isolation republish an `S0` captured before dispatch. D8 says "whichever change
    lands first introduces the shared helper".
  - #1286, which implements ADR-0158, is open. If it merges before T6, T6 adds only the in-process `S0` term.
    Otherwise T6 builds the helper. The plan should name #1286 as T6's soft dependency (A-engineer-6 (g)).
- **Architect A-architect-4:** approve. It is the same seam as my T5 split: T5a builds the carrier and the
  `invoke_http` wrapper over `invoke_core`, and T5b builds the setters. The two do not conflict.
- **The D16 envelope (dx A-dx-3, ai A-ai-8):** approve. Strict keys give a closed test table, where lenient keys
  leave an open one, and C2 shows that a wrong key silently gives 200 elsewhere.

### M4: isolation
- **The four mechanisms (architect A-architect-2, restact A-restact-1, my A-engineer-3, security A-security-4).**
  One amendment satisfies all four, and **A-merge-isolation** is it. Each colleague's required part is in it:
  - **architect:** the parent's declaration is pinned, and the cost account and verified mark never come from
    `WireResponse`;
  - **restact:** the worker validates the response against the declaration the parent will serve, before it
    commits;
  - **security:** the worker runs exactly the parent's record, a post-commit breach never releases a claim, and
    the event is audited;
  - **mine:** D13 says where commit integrity lives.
- **Where I still differ with the architect: 503, not 500, for a pin mismatch.**
  - For 500: a mismatch is a host-internal inconsistency.
  - Against 500: nothing ran. The cause is a deploy racing a delivery, which is transient by construction. A1 lists
    503 among the statuses the retrying senders retry, and releasing the claim is only correct when nothing ran.
    That makes the mismatch "unavailable", not "broken".
  - I keep 503 with `Retry-After: 1`, but I would not object if the board chose 500. The claim release is the
    load-bearing part.
- **Security A-security-5:** approve. B8 shows that a same-uid worker reads the parent's environ and its 0600
  files, and `PR_SET_DUMPABLE` covers only the environ. A residual line and a follow-up issue are the honest
  answer for this release. A uid split is not small, and it is out of scope.

### M5: webhook account, D22, F5
- **Storage (my A-engineer-2 against security A-security-7). I concede to security.**
  - My Phase 1 case for keeping storage on the frame principal assumed a ledger that credits on delete. It does
    not. `debit_storage` (`quota.rs:646`) is a per-node cumulative `saturating_add` tally with no credit function,
    cleared only by a restart or an admin reset. Moving its key breaks nothing.
  - The object count is different. `RESTACT_QUOTA_OBJECTS` counts per `$owner` and frees on delete, so it is a
    level keyed on who owns the object. Re-keying it would orphan the credits. It stays on `$owner` as a residual.
  - Merged as **A-merge-cost-dimensions**.
- **Model spend (ai A-ai-9 against restact A-restact-14).**
  - A-ai-9, "the sub-ceiling under the webhook key": as I read D20, the webhook account key begins with U+0001. A
    budget's `subCeilings` map is written by an owner, and its keys are subjects. So no budget can name that key,
    and "consult the sub-ceiling" always finds none. The call-time rule therefore reduces to "refuse unless the
    budget names a top-level ceiling". That is cheap, and correct.
  - The check keys on the frame's cost account being a webhook account. It is needed in-process only, since `llm`
    is refused under isolation (`0095:500`).
  - The v1 cut (refuse `llm=allow` on a verify-gated verb at deploy) is cheaper still: one deploy check and one
    cell. It is my preference, but either branch is buildable.
  - **A-restact-14:** approve, through its second branch. A finite default bound would switch on quota machinery
    for one account type on hosts that configure no quota at all: a new code path, a boot line and a docs row.
    Making D20 depend on PR #90's item 7 costs nothing in code.
- **Reaction billing (architect A-architect-5, ai A-ai-13).**
  - For billing the webhook account (B5's ADR-0044 precedent): a delivery's downstream cost then lands on the
    account that bounds it.
  - Against it, on cost:
    - hooks are tractable, because the worker's `hook_usage` is already a (registrant, fuel) list the parent
      debits, though the in-process path needs plumbing;
    - subscriptions would need the cost account persisted with the event in the log, which is not small and
      touches every store.
  - v1 should state registrant billing (ADR-0039, ADR-0045) with a residual line, and file the re-keying as a
    post-release issue. Merged as **A-merge-reaction-billing**.
- **The CLI task (dx A-dx-1, ai A-ai-7, my A-engineer-8).** One task, T27, at about 100 turns, which fits under
  the 150-turn dispatch rule. Merged as **A-merge-cli**. The bridge parts (A-dx-2, A-ai-4, A-ai-5) stay in T23.
- **Ai A-ai-5:** T23 grows to about 170 turns, past the 150-turn dispatch rule (CLAUDE.md, Orchestration). It must
  split, and A-ai-18's HTTP and webhook halves are the natural line. I approve on that basis.
- **Security A-security-11:** approve. The deploy path already inspects imports to answer `403
  disallowed-import`, so knowing that the verb imports `object` costs nothing.

### M6: replay guard
- **Security A-security-1:** approve. It is #1306's structure: the claim lives in the blocking closure, and only
  the closure's outcome accepts or releases it. The guard should reuse that code, not mirror it. #1306's
  `quota-test.sh` cell (the client closes, the verb keeps running) is the template for the FIN cell on each store.
- **The lapse (security A-security-2, restact A-restact-4).** They are compatible, as contested-points suggests.
  B4 (claim to commit about 90 s + ε, against a 90 s lapse) shows that the current lapse is simply wrong.
  - Mem and Fs need no lapse: the claim lives in the executing process, and a restart clears it.
  - On PostgreSQL, a `lapse_at` column in database time, written by the claiming node and re-stamped at execution
    start, satisfies both: security's lease and restact's "the checking node does not decide".
  - The re-stamp must be conditional. A claim that lapsed and was taken while queued must not run.
  - Merged as **A-merge-lapse**.
  - Test it at SQL level with injected `lapse_at`, never by waiting out a timer (flakes are bugs).
- **My A-engineer-4, against C5.**
  - fdatasync runs at about 800 per second serially on odyssey, against an org peak of about 46 per minute (A3).
    Group commit is not needed. I downgrade it to optional.
  - The sync must still leave the reactor. A 1 to 2 ms block on an async worker thread stalls every request on that
    thread.
  - The migration number follows B6. Revised text below.
- **Architect A-architect-7:** approve. Its guard-full detail names whatever A-dx-11 settles.
- **Security A-security-9:** approve, with one 2 a.m. note. The 80% warning fires once per crossing of the
  threshold, not on every delivery, or it becomes a log storm on exactly the owner who is already in trouble.
- **Ai A-ai-12:** approve, with an engineering caveat for the guide.
  - "Check that object first" is check-then-act. An HTTP frame cannot use `set-at-if` (A-merge-cas), so two
    concurrent attempts can both see it absent.
  - That happens when a re-signing sender retries while a slow first attempt is still running a model call.
    Stripe and Svix sign each attempt anew, so the guard sees a new identity (A2).
  - The guide should call it best-effort and send exactly-once work to the A-merge-cas work-item pattern.
- **DX A-dx-9:** approve. A signing recipe that a black-box suite executes is the only kind of doc that stays
  right.

### M7: key cache
- **Security A-security-8:** approve. A per-owner try-lock beside the single-flight map is small.
  - In my opinion a second same-owner resolve should answer 503 with `Retry-After`, not queue, so that it holds no
    request slot.
  - The test is a seam that holds one owner's resolve open while a second owner proceeds. It is deterministic,
    with no timing.
- **Architect A-architect-10:** approve. Its optional half-permits cap is the CPU-side twin of A-security-8 and can
  share its owner-keyed map.

### M8: response rules, ceiling, deny
- **DX A-dx-4:** approve. T3 landed `info` (contested fact 3), and the change to `warning:` is a level and a test
  string. An operator who removed a default header name needs to see that at boot.
- **The open-redirect clause (contested fact 2):** support. T4a's test should pin C3's vectors (`/.//evil.example`,
  `/..//evil.example`) as fixed unit cases. CI should not run a fuzz loop.
- **Restact (conformance compares `Location` after serialization):** approve. Only the serialized form is what a
  client follows.

### M9: switches and release gate
- **Forward compatibility (architect A-architect-1, my A-engineer-5, restact A-restact-11). I concede to the
  architect.**
  - Record-level `requires` is on main (#1276). It is parsed by `parse_requires` (`management.rs:242`) and
    enforced in `invoke_core` (`wasm_exec.rs:4430`, `unadvertised_required` at :360) as a 501
    `unsupported-feature` on every path, the worker included (the parent ships its advertised set;
    `worker_refuses_a_verb_requiring_an_unadvertised_feature`, `process_exec.rs:2117`).
  - It fails closed when the advertised set is unset. No `v*` tag exists, so every releasable binary has it.
  - Stamping the tokens covers every future restrictive member, not just `verify`. It also collapses T7a's seven
    call sites into the one check that already runs in the worker. That beats my "the field in PR 2".
  - Merged as **A-merge-forward-compat**.
- **Security A-security-10:** approve. It is the same cell as my A-engineer-7 image-boot item. One `--release`
  boot cell in `image-boot-smoke.sh` satisfies both.
- **DX A-dx-5 and A-dx-12:** approve. Both are boot-matrix cells in T3 or T26, and both are deterministic.
- **Architect A-architect-11:** approve. A typed `CostAccount` makes "the wrong key" a compile error, not a review
  finding.

### M10: plan
- **The calendar (architect A-architect-9, against the plan's 8 to 12 days).** I accept the architect's 12 to 16
  working days for both tokens, and 8 to 11 for the verb token. My critical path (about 930 implementer turns)
  counts implementer turns only. The observed two to three review rounds per task (above) are what turn it into
  the architect's figure.
- **Cut order.**
  - The architect's "T14, then T23, before the webhook token" trims lanes, not days: neither is on the critical
    path (my F9.2).
  - The webhook token is the only cut that shortens the path (930 to 760 turns). It must come only after
    A-merge-forward-compat has merged. On that last point the architect and I agree.
  - The fallback needs a dated trigger, so that it is a rule rather than a judgment under pressure. See
    A-engineer-6 (e).
  - Ai's cut (`llm=allow` on verify-gated verbs) is a scope cut that costs nothing. It is the second branch of A-ai-9.
- **Security's review round on T17 and T21:** approve. It is off the path and cheap compared with a finding after
  T22.
- **Ai A-ai-18:** approve. It is CLAUDE.md's "docs move with the code" rule (2026-10-28) applied to the readiness
  constant, and it adds no new work.
- **Restact A-restact-10:** approve. A Wasm fixture lets conformance run the probe with no runner built.
- **Ai A-ai-16:** approve, as a recorded manual acceptance step only. An agent run is neither deterministic nor
  credential-free, so it must never become a CI gate.

### M11: names
- **DX A-dx-11:** approve. No code carries the names yet, so renaming before release is free, and after release it
  is a compatibility shim.

### PR #90 sentences
- **Restact (MUSTs rather than MAYs):** support, on test grounds. A MUST becomes a conformance assertion; a MAY
  becomes a discovery member or nothing.
- **My N1:** withdrawn in favour of architect item 15 and A-merge-cas.
- **My N2 (E12 compute cost):** kept.

## Stance changes

1. **Storage bytes move to the webhook account** (security A-security-7). The ledger I was protecting does not
   exist: `debit_storage` never credits (`quota.rs:646`). Only the object count, which does credit, stays.
2. **Forward compatibility uses A-architect-1's `requires` stamping**, not my "`HttpDecl.verify` in PR 2". The
   `requires` check on main is already enforced everywhere, the worker included. It fails closed, and it
   generalizes.
3. **N1 changes from a MAY to "MUST NOT commit before the frame returns: refuse"** (architect item 15, restact
   A-restact-2). Main already refuses at the atomic level (`wasm_exec.rs:2550`), and T6 converts that site
   (plan:267).
4. **The receiver pattern changes from "publish an event and dedupe in the subscriber" to A-ai-13's work item with
   an owner-registered schedule drain.** The subscription min-gap drops deliveries.
5. **Group commit is optional** (C5: about 800 serial syncs per second against about 46 per minute at org peak).
   The off-reactor requirement stays.
6. **The migration number is the next free one at dispatch (0018 today), never one below main's highest** (B6:
   sqlx silently applies a late lower number). My 0015 was wrong.
7. **The lapse follows A-security-2, with restact's `lapse_at` column.** B4 shows that the existing lapse can fire
   before a legitimate commit ends.
8. **The calendar is the architect's 12 to 16 days.** The base rate is T3's three review rounds and T4's two, plus
   T4a.
9. **New: the T1 go decision belongs before T5's dispatch**, so that the verb half is not a long stack against
   `wasm_exec.rs`.
10. **Unchanged:** 503 rather than 500 for a pin mismatch. I hold it, but would not object to 500.

## Amendment revisions

1. **A-engineer-1: withdrawn**, into A-merge-cas (item 13).
2. **A-engineer-2: withdrawn**, into A-merge-cost-dimensions (item 15). Its storage line was wrong.
3. **A-engineer-3: withdrawn**, into A-merge-isolation (item 12).
4. **A-engineer-4: revised** (D21, T17; M6). New text:
   - **(a)** Fs `webhook_accept` runs on the blocking pool, never on an async worker thread. It appends under the
     mutex and calls `fdatasync` before it returns. Coalescing concurrent accepts (group commit) is optional (C5).
     PostgreSQL claim, accept and release are likewise called only from blocking context.
   - **(b)** Moved into A-merge-isolation (the parent-only journal).
   - **(c)** T17's migration takes the next free number on `origin/main` at dispatch (0018 today, B6). Before
     merge it is re-checked so that it is above main's highest applied number. It is never left below a number
     that another PR has since landed, because sqlx 0.9 silently applies a late lower number.
   - **(d)** One shared cap-semantics test table runs against Mem, Fs and PostgreSQL. It covers the global cap, the
     per-owner cap, refusal when full, and retention expiry, with retention driven by an injected clock and no
     sleeps.
5. **A-engineer-5: withdrawn**, into A-merge-forward-compat (item 11).
6. **A-engineer-6: revised** (plan §2, §5; M10). New text:
   - **(a)** The critical path is T1 → T5a → T5b → T6 → T8 → T15 → T21a → T21b → T22, about 930 implementer turns.
     T16 runs in parallel from T15 and joins at T22. The verb-only path ends at T16 (about 760). The calendar is
     12 to 16 working days for both tokens and 8 to 11 for the verb token, at two to three review rounds per
     task.
   - **(b)** T5 splits:
     - T5a: `HttpEntry`, `HttpOutcome`, the A-architect-4 root carrier, `invoke_http` over `invoke_core` on all
       three `Executor` implementations, `HostState.http` and the sticky refusal;
     - T5b: the setters' host implementations, assembled validation, and `examples/http-probe`, a Wasm fixture
       per A-restact-10.
   - **(c)** T6's flag-to-predicate refactor lands first, as a no-behaviour-change commit merged early.
   - **(d)** Size: 15k to 25k lines (ADR-0109 scale).
   - **(e)** The fallback trigger: if T16 has merged and T21b has not, five working days before the planned flip,
     the coordinator invokes D2's fallback. The fallback may be invoked only after A-merge-forward-compat has
     merged.
   - **(f)** Never cut: T7a's discovery and OpenAPI hiding, T8, T26, A-merge-isolation, A-merge-forward-compat, or
     the CI wiring.
   - **(g)** Dependencies made explicit:
     - the T1 go decision (A-restact-8) is taken before T5a is dispatched;
     - T7 depends on #1306;
     - T6 names #1286 (ADR-0158) as a soft dependency for A-restact-3's shared floor predicate;
     - T23 splits into an HTTP half and a webhook half (A-ai-5, A-ai-18), each under 150 turns.
7. **A-engineer-7: revised** (plan T8, T17, T21, T22, T26; M10). New text:
   - `scripts/ci/lanes.txt` entries, with lane and measured duration, for `http-verbs` and `webhook`.
   - PostgreSQL cells in `scripts/postgres-test.sh`, using its existing two-node harness (A-merge-lapse, the guard's
     cross-node claim), within the job budget.
   - A secrets-mount conformance leg in `scripts/conformance-test.sh`, with both tokens added to
     `RESTACT_CONFORMANCE_REQUIRE_FEATURES` once switched on.
   - `hmac` and `sha2` in `conformance/Cargo.toml`, cleared by cargo-deny.
   - One `image-boot-smoke.sh --release` cell asserting the release-gate refusal. It satisfies A-security-10's
     artifact smoke test too.
   - The migration line moves to A-engineer-4 (c).
8. **A-engineer-8: withdrawn**, into A-merge-cli (item 18).
9. **A-engineer-9: kept unchanged.** The idempotency replay envelope gains a leading format byte (`invoke.rs:647`),
   rebased onto #1306's restructured path.
10. **A-engineer-10: kept, revised.** Its "identical switch values across nodes" line is the same docs row as
    A-ai-14 and A-architect-10's uniformity sentence, and one row in `docs/configuration.md` satisfies all three.
    The other lines are unchanged:
    - the per-node in-flight slot (N × cap);
    - NTP;
    - the isolation and `RESTACT_QUOTA_STORAGE_BYTES` binary-write refusal, which is unchanged by
      A-merge-cost-dimensions.
11. **New: A-merge-forward-compat** (ADR D2, D4; plan T3, T7a, T20; M9). It replaces A-engineer-5, A-architect-1
    and A-restact-11.
    - The host stamps `verb-http-handler` into `DeploymentRecord.requires` for every record with `http`, and
      `webhook-verification` for every record with `http.verify`.
    - The stamped set is a union with the deployer's own `requires`. It is recomputed from the record's shape on
      every deploy, replace, options redeploy and rollback, and a deploy parameter cannot remove it.
    - It lands in PR 2, with T3 and T7a.
    - Enforcement is the existing `invoke_core` check (`wasm_exec.rs:4430`): a 501 `unsupported-feature` on every
      entry, the worker included. T7a keeps only discovery and OpenAPI hiding.
    - **Tests:**
      - a stored record JSON carrying `http.verify` and its stamped `requires`, loaded by a binary whose
        advertised set lacks the token, answers 501 at the `:verb` route, the MCP facet and accessor dispatch, and
        in the worker (`process_exec.rs:2117` is the template);
      - a redeploy whose `requires` omits a stamped token still stores it.
    - D2's scope fallback may be invoked only after this has merged.
12. **New: A-merge-isolation** (ADR D13; plan T5, T8, T17; M4). It replaces A-engineer-3, A-architect-2,
    A-restact-1 and A-security-4. A-security-5 stays separate.
    - **The pin.** `WireRequest` carries a pin: one shared function's digest over the root record's code hash,
      source hash, `HttpDecl` (including `verify`) and `runs_as`. A record revision would serve if one exists.
    - **A mismatch.** The worker recomputes the pin from its own snapshot. On a mismatch it refuses before running
      any guest code: `503 unavailable` with `Retry-After: 1`. The parent releases the replay claim, since nothing
      ran.
    - **The response check.** The worker validates the response against the pinned declaration before it commits.
      The parent's header re-filter becomes an assertion.
    - **The root only.** The pin covers the root alone. Callees are functions (D7) and cannot write, so skew
      beneath the root persists nothing.
    - **Parent-owned state.** The parent takes the cost account and the verified mark from its own state, never
      from `WireResponse`. Advertised features and switch values reach the worker in the existing
      `advertised_features` hand-over, never by re-parsing the environment.
    - **A post-commit breach.** If the worker reported a status below 400 but the parent's D11 or D12 check fails,
      the parent audits `worker-integrity`, answers 500 and **accepts** the claim, because the writes are durable.
      No check that runs after the commit releases a claim.
    - **D13 states** that under isolation the worker's host code performs the commit, the entry gate and the off
      switch, and that the parent's re-validation guards the response edge only.
    - **Claim, accept and release run only in the parent.** The Fs guard journal is never opened by a worker: it is
      excluded from the worker's store open and from compaction there. A test pins that a worker open leaves the
      file untouched.
    - **Tests are deterministic:**
      - a worker unit test fed a stale pin refuses without running;
      - a parent test maps the refusal to 503 and a released claim;
      - a parent test maps a post-commit breach to 500 and an accepted claim;
      - a T8 black-box cell shows honest-path parity on both backends.
      No timing-race cell.
    - **Docs:** on PostgreSQL, the parent's NOTIFY-fed registry and the worker's database snapshot can disagree
      during a deploy (B4). So a 503 is expected in deploy windows only.
13. **New: A-merge-cas** (ADR D9, Consequences; plan T6, T25; PR #90; M3). It replaces A-engineer-1, A-architect-3
    and A-restact-2.
    - D9 states that `set-at-if` in an HTTP frame, or beneath one, fails with `unsupported-consistency` and is never
      compared or committed. Its detail names the HTTP frame ("set-at-if is not admitted in an HTTP verb's frame,
      which commits atomically when it returns"), not the global level. This is T6's per-frame predicate at the
      `wasm_exec.rs:2550` site.
    - `object-cas` stays advertised.
    - D9 names `remove-at` beside `set-at` as buffered.
    - A deploy with `http=true` whose `requires` names `object-cas` is refused `400 invalid-input`, with a detail
      giving the reason.
    - T6 adds cells in Wasm, JS and Python on both backends, in `atomic-test.sh` and `py-parity-test.sh`, at
      `eventual` and at `atomic-invocation`.
    - Consequences and T25 document the exactly-once pattern: the receiver writes a work item keyed by the signed
      event id, and an owner-registered schedule or hook claims it with `set-at-if`.
    - The PR #90 sentence is architect item 15: "MUST refuse it rather than commit it before the frame returns".
14. **New: A-merge-idem** (ADR D14, D19; plan T7, T21; PR #90; M3). It replaces A-architect-6, A-restact-5 and
    A-security-6.
    - A verified delivery carries no delegation actor, no sub-token scope and no `Idempotency-Key`.
    - The `:verb` arm drops all three at the anonymous swap, before idempotency handling. So the header is ignored,
      and the replay guard is the delivery's only deduplication. D14 records this.
    - A test on Mem, Fs and PostgreSQL shows that a delivery carrying the header writes no idempotency row and is
      not replayed from one.
    - It is PR #90 item 17.
    - T7 builds on #1306's restructured claim path.
15. **New: A-merge-cost-dimensions** (ADR D20; plan T19; PR #90 N2; M5). It replaces A-engineer-2 and
    A-security-7. D20's "Billing" becomes a table for a verified delivery:
    - **The cost account:** fuel, calls, egress calls, bytes and wall time (`egress.rs:1398`), the guest-log
      bucket (`wasm_exec.rs:2074`), storage bytes (`wasm_exec.rs:2621-2654`, `debit_storage`), and the in-flight
      slot.
    - **`$owner`:** the object count (`RESTACT_QUOTA_OBJECTS`). The residual line says that a receiver running as
      the caller creates objects counted against the anonymous principal's `$owner` count, and recommends
      `runs_as=owner` for receivers that create objects.
    - T19 adds tests for egress, the log bucket and storage under the webhook account.
    - The isolation binary-write refusal is unchanged.
16. **New: A-merge-lapse** (ADR D21; plan T17; M6). It replaces A-security-2 and A-restact-4, and it contains
    A-security-2's substance whole.
    - **Mem and Fs:** a pending claim never lapses. It belongs to the executing process and ends only with the
      execution's outcome (A-security-1). A restart clears it.
    - **PostgreSQL:**
      - The claim row has a `lapse_at` timestamp, written in database time (`now()`) by the claiming node.
      - The claim is inserted with `lapse_at = now() + lease`, and re-stamped once when execution starts. The
        re-stamp is a conditional `UPDATE` that matches only this node's claim token.
      - If the re-stamp matches no row, the claim lapsed and was taken while queued. The execution then does not
        run, and the delivery answers 503 with `Retry-After`.
      - lease = max(the maximum verb wall time, the worker kill timeout under isolation) + a commit margin, which
        the ADR names as a constant.
      - Another node treats a claim as lapsed only when `lapse_at < now()`. No node computes another node's lapse
        from its own configuration.
    - The disabled-timeout special case is deleted.
    - **Tests:**
      - Mem and Fs: a pending claim survives past every configured timeout and ends only by its outcome.
      - PostgreSQL: SQL-level cells with injected `lapse_at` values (past, future, and a re-stamp losing to a
        takeover), plus one cell in `postgres-test.sh`'s two-node harness with different timeouts on A and B.
      - No test waits on a timer.
17. **New: A-merge-reaction-billing** (ADR D20, Consequences, Residual risk; PR #90 item 16; M5). It replaces
    A-architect-5 and A-ai-13.
    - D20 states that hooks, schedules and subscriptions fired by a delivery's writes or events are billed to
      their registrant, as everywhere else (ADR-0039, ADR-0045).
    - Residual risk records that an owner who registers a hook or subscription over a receiver's objects pays for
      reactions the sender triggers, and that a subscription drops deliveries inside its min-gap after the sender
      got its 2xx.
    - Consequences and T25 replace "publish an event for a subscription" with the work-item and owner-schedule
      drain pattern, which drains a fixed number per tick through `obj.query`.
    - A post-release issue covers re-keying owner-registered hook usage to the webhook account. Hooks are
      tractable: the worker's `hook_usage` is a (registrant, fuel) list that the parent already debits. The issue
      notes that subscriptions would need the cost account persisted with the event.
18. **New: A-merge-cli** (plan, new task T27; M5, M10). It replaces A-engineer-8, A-ai-7 and A-dx-1.
    - About 100 turns. The owner is the agent that owns `cli/` per the roster. It depends on T3 and T20.
    - **PR 5:**
      - `restact deploy` gains `--http`, `--request-headers`, `--http-produces` and `--redirects`;
      - `RunsAsArg` gains `caller`;
      - the deploy response's `warnings` are printed (A-dx-8);
      - `restact call` follows A-dx-1:
        - a non-problem error body exits 1, not 4;
        - a 3xx with `Location` exits 0;
        - `--header` is added.
    - **PR 6:** `--verify` and `--verify-secret`, and `--llm allow`, which meets A-ai-9's deploy rule.
    - `scripts/cli-test.sh` cells, `docs/cli.md`, the cheat-sheet rows, and a `restact-pins.env` bump at the release
      ritual.
    - The bridge stays in T23 (A-dx-2, A-ai-4, A-ai-5).

## Final votes

### Motions
- M1: approve (weighed lightly; the WIT shape is the architect's and restact's domain)
- M2: approve
- M3: approve-with-conditions: A-merge-cas, A-merge-idem, A-restact-3
- M4: approve-with-conditions: A-merge-isolation, A-security-5
- M5: approve-with-conditions: A-merge-cost-dimensions, A-merge-reaction-billing, A-merge-cli, A-ai-9
- M6: approve-with-conditions: A-security-1, A-merge-lapse, A-engineer-4
- M7: approve
- M8: approve
- M9: approve-with-conditions: A-merge-forward-compat, A-security-10, A-engineer-7
- M10: approve-with-conditions: A-engineer-6, A-engineer-7, A-merge-cli
- M11: approve
- M-final: approve-with-conditions:
  - in ADR-0161 before acceptance: A-merge-forward-compat, A-merge-isolation, A-merge-cas, A-merge-idem,
    A-merge-cost-dimensions, A-merge-lapse and A-security-1;
  - in the plan before T5a is dispatched: A-engineer-4, A-engineer-6, A-engineer-7 and A-merge-cli.

### Merged amendments
- A-merge-forward-compat: approve
- A-merge-isolation: approve
- A-merge-cas: approve
- A-merge-idem: approve
- A-merge-cost-dimensions: approve
- A-merge-lapse: approve
- A-merge-reaction-billing: approve
- A-merge-cli: approve

### Original amendments, as revised
Where an original is replaced by a merge, "approve" means as a fallback if the merge fails. It does not mean in
addition to the merge.

**Mine**
- A-engineer-1: object (withdrawn: its "MAY" and its subscriber-dedupe pattern are wrong; A-merge-cas replaces it)
- A-engineer-2: object (withdrawn: its storage line is wrong per `quota.rs:646`; A-merge-cost-dimensions replaces
  it)
- A-engineer-3: approve (fallback; A-merge-isolation replaces it)
- A-engineer-4: approve (revised)
- A-engineer-5: approve (fallback; A-merge-forward-compat replaces it)
- A-engineer-6: approve (revised)
- A-engineer-7: approve (revised)
- A-engineer-8: approve (fallback; A-merge-cli replaces it)
- A-engineer-9: approve
- A-engineer-10: approve (revised)

**Architect**
- A-architect-1: approve (A-merge-forward-compat)
- A-architect-2: approve (A-merge-isolation; I prefer 503 to 500 for the pre-run refusal)
- A-architect-3: approve (A-merge-cas)
- A-architect-4: approve
- A-architect-5: approve (A-merge-reaction-billing decides it: registrant billing in v1)
- A-architect-6: approve (A-merge-idem)
- A-architect-7: approve
- A-architect-8: approve (weighed lightly)
- A-architect-9: approve (compatible with A-restact-8 when the go decision precedes T5a)
- A-architect-10: approve
- A-architect-11: approve

**Security**
- A-security-1: approve
- A-security-2: approve (contained whole in A-merge-lapse)
- A-security-3: approve
- A-security-4: approve (contained in A-merge-isolation)
- A-security-5: approve
- A-security-6: approve (A-merge-idem)
- A-security-7: approve (stance change)
- A-security-8: approve
- A-security-9: approve (warn once per threshold crossing)
- A-security-10: approve
- A-security-11: approve
- A-security-12: approve
- A-security-13: approve (a standard change, routed to a maintainer)

**REST:ACT**
- A-restact-1: approve (A-merge-isolation)
- A-restact-2: approve (A-merge-cas)
- A-restact-3: approve
- A-restact-4: approve (A-merge-lapse)
- A-restact-5: approve (A-merge-idem)
- A-restact-6: approve
- A-restact-7: approve (weighed on test grounds: a MUST is assertable)
- A-restact-8: approve
- A-restact-9: approve
- A-restact-10: approve
- A-restact-11: approve (A-merge-forward-compat)
- A-restact-12: approve
- A-restact-13: approve (weighed lightly)
- A-restact-14: approve (its second branch, PR #90 item 7, preferred)

**DX**
- A-dx-1: approve (A-merge-cli)
- A-dx-2: approve
- A-dx-3: approve
- A-dx-4: approve
- A-dx-5: approve
- A-dx-6: approve
- A-dx-7: approve
- A-dx-8: approve
- A-dx-9: approve
- A-dx-10: approve
- A-dx-11: approve
- A-dx-12: approve
- A-dx-13: approve

**AI**
- A-ai-1: approve
- A-ai-2: approve
- A-ai-3: approve
- A-ai-4: approve
- A-ai-5: approve (T23 splits into halves under 150 turns each)
- A-ai-6: approve
- A-ai-7: approve (A-merge-cli)
- A-ai-8: approve
- A-ai-9: approve (I prefer the v1 cut; the sub-ceiling branch reduces to "a top-level ceiling is required")
- A-ai-10: approve
- A-ai-11: approve
- A-ai-12: approve (the guide calls check-then-act best-effort, per A-merge-cas)
- A-ai-13: approve (A-merge-reaction-billing)
- A-ai-14: approve
- A-ai-15: approve
- A-ai-16: approve (a recorded manual acceptance step, never a CI gate)
- A-ai-17: approve
- A-ai-18: approve
