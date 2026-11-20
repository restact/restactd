# Security Expert — position (Phase 1)

## Verdict summary

ADR-0161 is a careful, mostly structural design. D7 makes the draft's subtree discard true by
construction through C2. D8 gives every non-root frame a synthetic request, so no hook or callee can
read a credential header. D12's fixed deny, D17's steps-before-key ordering, D18's single entry
gate and D3's fail-closed off switch all hold up under attack. My objection is to one part of the
replay guard. The guard ties a claim's lifetime to the request, but the verb's execution outlives
the request. The plan releases a claim when the request future is dropped, yet the verb keeps
running and commits (F1). Separately, the lapse formula can expire a claim whose holder is still
alive (F2). Either path lets the holder of one captured delivery run it several times at once, which
is exactly what the guard exists to stop. Both fixes are small and well precedented in the code. With
them, and with the isolation-commit ordering in F3, I approve. Process isolation is not a privilege
boundary (F4). The ADR should say so rather than imply containment.

## Proponent case

- **C2 carries D7's weight.** A function can write no object, blob or event: `set-bytes` refuses at
  `host/src/wasm_exec.rs:2575-2580`, and the function→action compose edge refuses at
  `wasm_exec.rs:4218-4222`. Once an HTTP verb may compose only functions (ADR :151-159), "discard
  the frame and the frames beneath it" (draft :552-563) is enforced by the engine, not by review.
  Deferring subtree buffering is the right security trade for a pre-release ship.
- **Credentials stay at the root.** D8 (ADR :163-175) gives every non-root frame, hooks included, a
  synthetic request with no header fields, and the root sees only names inside the ceiling. FIXED_DENY
  (`.claude/worktrees/975-t3/host/src/http_verb/mod.rs:109-116`) covers every name the draft
  requires.
  - The in-flight rework (same file :228-244, uncommitted) derives the identity headers by exhaustive
    destructuring of `TrustedHeaders` and `OidcConfig`. A header that auth starts reading therefore
    fails to compile until someone classifies it. That is D12's structural rule (ADR :243-247) done
    properly.
- **The response side is closed.** The draft admits only four response fields and lists the ones
  that may never be admitted (draft :440-469). The `Location` rules include the WHATWG-parser
  vectors (draft :471-519). D11 checks are made three times, the last in the parent.
- **The verifier runs in a safe order.**
  - Steps 1-4 run before any key work (ADR :313-327).
  - A forger without the key cannot add an identity, because the claim comes after the MAC (plan
    :619-622).
  - Revoking the `verifiers` listing or the owner's `read` takes effect on every node at once, since
    both are store reads on each delivery (ADR :325-327).
  - The MAC uses `ring::hmac::verify`, a constant-time comparison.
- **D18 is the right enforcement point** (ADR :362-365). One check in `invoke_core` covers the
  `:verb` route, composition (named and `*:`), hooks, schedules, subscriptions, accessor dispatch and
  the MCP facet. Only the parent mints the mark, after step 8.
- **The failure paths fail closed.**
  - With the switch off, a stored HTTP verb answers `501`, and a verify-gated verb never runs
    unverified (ADR :117-124).
  - A full guard answers `503` and never evicts an identity.
  - A mixed-switch cluster and a checkpoint restored into a host whose switch is off both answer `501`.
- **The webhook account separates the bills** (ADR :370-380). Deliveries can exhaust neither the
  owner's own account nor the shared anonymous in-flight bucket.
  - `"\u{1}webhook\u{1}"` is unforgeable because every identity path refuses a control character
    (`host/src/auth.rs:663`).
  - The owner cap (ADR :402-414) stops one owner who signs its own deliveries from filling the host's
    guard.

## Adversarial case

- **The guard trusts the request lifetime more than it should.**
  - In this host, the request future and the verb's execution are separate lifetimes. `spawn_blocking`
    work cannot be cancelled. Under isolation, the worker runs inside that closure until it exits or
    its own kill timer fires (`host/src/process_exec.rs:205-221`).
  - The draft's own release rule, "a request that ended before the verb returned" (draft :868-871),
    and the plan's "RAII like `IdemClaim`" (plan :623) both release a claim on the wrong event. The
    lapse formula (ADR :415-416, plan :496) assumes the execution is bounded by "timeout plus wall
    time". It is not: a cold compile in the worker, the queue for a wasm permit, the worker's 30-second
    kill timer and the commit all fall outside that bound.
- **"Verification runs only in the parent" reads like a trust boundary, but it is not one.**
  - The worker is the same binary, runs as the same user and opens the same store (`process_exec.rs:209-221`).
  - On PostgreSQL it inherits `RESTACT_DATABASE_URL` (`process_exec.rs:395-403`).
  - It also inherits the secrets configuration. `worker_command` removes only a deny-list of
    variables, with no `env_clear` (`process_exec.rs:341-413`).
  - A wasmtime escape inside a worker can therefore write any object, write `webhook-replay.log` or
    the PostgreSQL guard table, and read the OpenBao token file. D13's re-validation by the parent
    happens after the worker has already committed.
- **Cost attribution is incomplete.** D20 moves fuel and calls to the webhook account. The storage
  tenant, however, is hard-wired to the frame principal (`wasm_exec.rs:2604-2617`). Under `runs_as=caller`
  that principal is `anonymous`, which the draft forbids (draft :906-908). Under `runs_as=owner` it
  is the owner's own account, which the draft also forbids (draft :909-911).
- **One owner, or one noisy sender, can hurt more than its own route.**
  - Third parties can drive an owner's guard cap through a public GitHub repository.
  - A malicious owner's references can occupy the host-wide pool of four resolve permits.
- **The release gate keys on `debug_assertions`.** That holds structurally for our own artifacts and
  only procedurally for anyone else's build.

## Findings

**F1 — The replay claim is released when the request ends, while the verb may still commit
(high; new).**
- **Attacker:** anyone holding one captured signed delivery: a Stripe delivery within its 300 s
  window, or a `github` delivery at any time. Typical sources are a proxy or log, a CI artifact, or the
  repository's "Recent Deliveries" page.
- **Capability:** they can resend bytes and drop the connection. They need no key.
- **Path:**
  1. Send the delivery. It is verified and Claimed, and the verb starts on a blocking thread.
  2. Disconnect, or let the request timeout fire. The future is dropped, and the planned RAII guard
     releases the claim (plan :623). The repo's own `IdemClaim` comment confirms that disconnect and
     timeout both drop the future (`host/src/invoke.rs:240-245`). The verb keeps running, because the
     closure owns the work (`invoke.rs:333-347`). It then commits.
  3. Resend. The identity is no longer pending, so the delivery is Claimed again and runs
     concurrently. Repeat N times.
- **Prize:** N executions of one signed event, for example N credits for one `payment_intent.succeeded`.
  The draft's "anti-replay, not deduplication" note (draft :876-879) tells verbs to deduplicate on the
  event identifier. That is defence in depth, not a reason to ship a guard that does not guard.
- **Honest senders hit it too.** A GitHub "Redeliver" of a slow delivery runs concurrently with the
  first. With the fix it would get `409` while the first runs and the `200` replay afterwards.
- **Precedent for the fix:** the code already moves the in-flight slot (`invoke.rs:337-338`) and the
  plan's resolve permit (plan :626) into the closure for this reason.
- **The same defect exists today in the Idempotency-Key path:** `IdemClaim` releases on drop while the
  action still commits (`invoke.rs:246-262`, `:318-348`). T7 already rewrites that envelope (plan
  :291), so fixing both together is complementary.

**F2 — The lapse can expire a claim whose holder is alive (medium-high; new).**
- **Evidence:**
  - "A pending claim lapses after the request timeout plus the maximum verb wall time" (ADR :415-416).
  - Mem and Fs apply this in-process with `Instant` (plan :496).
  - On Fs, pending claims "stay in memory", and the data-directory lock already makes a restart treat
    them as lapsed (ADR :424-425).
  - So on Mem and Fs, an in-process lapse can fire only while the holder is alive, or after a bug.
    Process death already clears the claim.
- **Attacker:** the same as F1, plus load. Nothing needs to crash.
- **Path:**
  1. Claim at T0.
  2. Wait for a wasm permit, up to the timeout.
  3. Cold compile in the worker. Compile time is outside the epoch wall clock.
  4. Run up to the wall limit. Under isolation, run up to the worker's kill timer (30 s,
     `process_exec.rs:205`).
  5. Commit (fdatasync, or PG commit).
  6. A resend after T0 + timeout + wall finds the claim lapsed and runs again.
- **PostgreSQL:** another node judges the lapse against the database clock, so a slow but live node
  gets the same treatment.
- **Disabled timeout:** "twice the wall time plus 60 s" is a guess with no bound behind it (plan section
  7 item 10).
- **Prize:** the same as F1.

**F3 — Under isolation, the parent's re-validation happens after the worker's commit (medium; new).**
- **Evidence:**
  - D13 has the parent re-check the response against its own record, and a breach becomes `500`
    (ADR :266-268).
  - D10 has the parent publish events only below 400 (ADR :193-194).
  - The worker commits its writes itself, over the same store (`process_exec.rs:209-221`).
  - Plan T8's test makes a forged worker status into a `500` (plan :337-338).
  - The worker re-resolves the record (ADR :263-265), so a redeploy between the two resolutions can
    make the parent and the worker judge different records.
- **What goes wrong when they disagree:**
  - the writes persist;
  - hooks have fired;
  - events are dropped;
  - the client is told `500`;
  - by D21, `≥400` releases the replay claim, so the delivery runs again.
- **Draft rules broken:** "a verb can never tell its caller that a request failed while the request's
  writes persist" (draft :562-563), and the replay guarantee.
- **Attacker:** a deployer racing their own redeploy, which is low value. The real concern is
  correctness under a buggy or compromised worker, and a guard that releases on a status computed
  after the commit.

**F4 — Answer to Q1, the TCB under process isolation: the parent/worker split is a parity and
robustness boundary, not a privilege boundary (medium; documentation plus a follow-up issue).**
- **Evidence:**
  - The worker inherits `RESTACT_SECRETS_URL`, `RESTACT_SECRETS_MOUNT` and
    `RESTACT_SECRETS_TOKEN_FILE`. The removal list at `process_exec.rs:341-413` omits them.
  - The worker reads only URL and MOUNT, and only to derive the mount pattern (`host/src/secrets.rs:709-711`).
  - The token file path (`secrets.rs:612`) is therefore surplus authority in the worker.
- **Attacker:** a malicious upload that escapes wasmtime, Cranelift, QuickJS or monty inside a worker.
- **Prize:** the same uid's reach:
  - the OpenBao token, and every owner's webhook secret behind it;
  - every object on the store;
  - the replay guard (Fs log, or PG table).
- **What the ADR can claim:**
  - D13/D17's "verify only in the parent" (ADR :269-270) gives honest-worker parity and keeps the
    secret value out of the per-invocation process, which honours ADR-0094 D2.2 (`spec/decisions/0094-mediated-outbound-call.md:195-202`).
  - It cannot contain an escape.
  - The ADR should not imply otherwise. This is pre-existing and not caused by 0161, but 0161 is the
    first feature to keep a security-critical ledger (the guard) where a worker can write it.

**F5 — An owner's guard cap can be filled by third parties, and the default caps imply low
sustained rates (medium; partly new).**
- **Attacker:** anyone who can make GitHub send deliveries, with no secret needed. On a public
  repository that means opening issues, commenting or starring, from many accounts; the draft notes
  this exposure at :1016-1021.
- **Path:**
  - `github` identities are kept 72 h. The owner cap is 65,536 (ADR :404-407), which is about 910
    deliveries an hour sustained.
  - Once the cap is full, every verify-gated route of that owner answers `503`, including an unrelated
    Stripe route, for up to 72 h (ADR :402-414).
- **Implied rates:** the host default of 262,144 identities over 259,200 s is about 1 github delivery
  per second, host-wide.
- **The ADR covers part of this:** the owner cap stops one owner starving the rest, and "four owners
  fill the host" is acknowledged (ADR :604-605). The cross-route blast radius within one owner, and the
  implied rates, are not stated anywhere an operator will read.

**F6 — The key-resolve semaphore is host-wide, so one owner's references can monopolise it (low-medium; new).**
- **Evidence:**
  - Step 5 resolves the key before step 6's MAC.
  - Resolves share one pool of four permits, and cold misses wait for one (plan :624-630).
  - Positive entries live 30 s and negative entries 5 s.
- **Attacker:** a malicious authenticated owner who deploys many verify-gated verbs over many
  references, plus anonymous traffic forging deliveries to them. Forgeries cost nothing at steps 1-4
  (ADR :319-321).
- **Path:**
  - Each reference costs at least one resolve every 30 s (cache expiry).
  - It costs one more every 5 s through refresh-on-mismatch, although `try_acquire` only takes free
    permits.
  - With thousands of references, the FIFO queue of cold misses grows. Other owners' 30 s refreshes
    queue behind it past the request timeout, and their deliveries fail with `503`/`408` host-wide.
- **Prize:** host-wide denial of webhook intake, for the cost of one account's deployments.
- **Multi-node:** a key revoked by deleting its value in the backend keeps verifying on other nodes
  for up to 30 s (ADR :611-616). The "next mismatch" path never fires for an attacker who holds the old
  key. Incident guidance should say to revoke through `verifiers` or the owner's `read`, which take
  effect at once on every node, before rotating.

**F7 — The storage quota dimension bypasses the webhook account (low-medium; new).**
- **Evidence:** `set_bytes_value` charges storage to `self.principal.label()`, "charged to the FRAME
  principal: the owner for a runs-as=owner verb" (`wasm_exec.rs:2603-2617`). T19 replaces
  `principal.label()` "at the quota check and debit sites" (plan :565), but its tests cover only fuel
  and calls (plan :572-574).
- **Path:**
  - Under `runs_as=caller`, a delivery that stores bytes debits `anonymous`'s shared storage tally.
  - Under `runs_as=owner`, it debits the owner's own storage quota, which deliveries can then exhaust.
- **Breaks:** draft :906-911, both MUST clauses.

**F8 — The identity's "route" must be the stored definition route (low; new).**
- **Background:** the concrete-route invariant (draft :705) and step 2's equality check (draft :776-779)
  stop `{id}` multiplication.
- **Risk:** if the implementation hashes request text such as the raw URI (ADR :388-389 does not say
  which), each percent-encoded spelling of one route is a fresh identity, and so a fresh replay of one
  captured delivery.
- **Why it can happen:** the handler's `Path` extractor already percent-decodes, but an implementer
  reaching for `uri()` would not notice.

**F9 — D19 and D18 need their edges stated and tested (low; completeness).**
- **D19's swap must happen early.** The `:verb` POST arm passes `deleg.actor` (`host/src/lib.rs`
  `:verb` arm, around :5121) and decides the Idempotency-Key with the principal it holds
  (`invoke.rs:280-287`).
- **What a verified delivery must carry:** no delegation actor, no sub-token scope and no
  Idempotency-Key. The swap to `anonymous` must precede idempotency handling. Otherwise
  `caller.actor()` names a delegator while `is_anonymous()` is true, and a credentialed resend could key
  a cache entry.
- **D18 tests:** every entry needs one, not only the `:verb` route.

**F10 — `runs_as=caller` receivers write anonymous-writable state (low; comment on the F5 ruling,
not a re-litigation).** The ADR already names it (ADR :622-628). The sharper form: anything a
`runs_as=caller` receiver writes can also be written by any anonymous caller through any public
action that writes it, and on an open host through the data plane. So the signature protects nothing
that receiver stores. A deploy warning is cheap and steers authors to `runs_as=owner`.

**F11 — M8, header-ceiling leakage: sound once the in-flight T3 rework lands (informational).**
- **Credentials:** none reach a verb. The deny covers the draft's list and every configured identity
  header, the latter structurally (see the Proponent case).
- **Client-IP fields** (`Forwarded`, `X-Forwarded-For`, `X-Real-IP`) are not on the deny. They are
  personal data, not credentials, and the ceiling is the operator's control (draft :355-357).
- **Dropped default names:** T3 drops a default ceiling name that collides with an identity header,
  rather than refusing boot (`mod.rs:135-147`). The resulting ceiling meets the draft's MUST. The only
  leak is that discovery's ceiling omits that name, which needs an absurd configuration (an identity
  header named `x-github-event`). Accept it, with plan section 7 item 13.

**F12 — M9, can the release gate be bypassed? Not by an external attacker. A packager can, and our
artifacts are covered (low).**
- **Our artifacts:**
  - No profile sets `debug-assertions` (`Cargo.toml:40-85`).
  - The image builds `--release` (`Dockerfile:119`).
  - The tarballs build `--profile dist`, which inherits from release (`Cargo.toml:80-85`).
  - T26 lands in the same PR as T3 (plan :767), so the switch never sits on main ungated.
- **Who can bypass it:** someone who sets `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true` or
  `-Cdebug-assertions`, or an embedder (ADR-0052) who sets `[profile.release.package.restactd]
  debug-assertions = true`. Either gets a release binary that honours the switch.
- **What is missing:** a check on the artifact itself. T26 tests the pure function only (plan
  :736-739).

**F13 — Multi-node behaviour (answer to Q1).**
- **Fs and Mem are single-node by construction:** ADR-0125's flock.
- **On PostgreSQL:**
  - Claims are exact (`INSERT … ON CONFLICT`).
  - The caps overshoot by claim rate × 10 s × nodes (ADR :441-444). That is acceptable and documented.
  - The in-flight slot is per node, so an account gets N× the concurrency on N nodes (`host/src/principal_inflight.rs:52-88`). The docs should say so.
  - Key invalidation is local: up to 30 s elsewhere, as in F6.
  - Clock lag over 60 s allows a replay after the prune (ADR :609-610, documented).
  - F2's lapse is the one multi-node gap that is not documented.

**F14 — Abuse economics for anonymous senders (answer to Q1).**
- **A forger without the key:**
  - costs four store reads and up to a 12 MiB MAC under the `max(2, cores/2)` semaphore;
  - is bounded by `RESTACT_MAX_INFLIGHT` and the body deadline, as any public `/v1` POST is
    (ADR :617-621);
  - adds no identities and no charge to any account. That is fine.
- **A captured delivery the verb answered with ≥400:**
  - is released, so it is replayable forever (`github`) or for 300 s (timestamped);
  - each replay runs the verb, billed to the webhook account;
  - on the reference default (no quota), that is unbounded compute at a quarter of
    `RESTACT_MAX_WASM_INFLIGHT`.
- **That is no worse than any public action,** but authors who believe "only GitHub can call this"
  should know it. A receiver should answer `2xx` (for example `202`/`204`) for events it ignores, so
  that the identity is kept, and reserve `≥400` for failures worth a retry.
- **Plan section 7 item 7** (bound the account when the owner's is bounded) is the honest wording,
  since the draft's MUST (draft :909-911) is otherwise unmet on a no-quota host.

**F15 — Answer to Q2: is the critical path realistic, and what to cut first? (opinion, grounded in plan :760-772).**
- **The estimate:** eight sequential dispatch cycles and 8-12 working days with three lanes.
- **verb-http-handler:** realistic.
- **webhook-verification:** realistic only if T17 and T21, the novel security state machine (the
  guard on three stores, plus the pipeline), get one dedicated security review round on their diffs
  before T22 flips the constant. Budget about two days for that, and for F1/F2.
- **Cut order:**
  1. The `webhook-verification` token (T17, T19-T22, the webhook half of T25), via D2's scope fallback
     (ADR :112-114). The gate makes deferral fail closed: verify-gated records answer `501`.
  2. T23 (the MCP bridge) and T14 (the SDK), which are security-neutral.
- **Never cut:** T7a, T26, T8, or (if verification ships) D18's gate.
- **If verification must ship,** prefer shipping it with F1 and F2 fixed over shipping it on schedule
  without them.

**F16 — Answer to Q3: draft sentences for PR #90.**
- **Support from plan section 7 (plan :945-1013):**
  - 1 (MAY refuse an action call graph);
  - 2 (events);
  - 3 (Location origin);
  - 5 (a credential on a delivery);
  - 6 (concurrency follows the cost account);
  - 7 (bound when the owner's account is bounded);
  - 8 (scheme fields regardless of the ceiling);
  - 12, 13 and 14.
- **Leave out:** 10 is superseded by A-security-2. 4, 9 and 11 are neutral for security.
- **Add two:**
  - Replace "or a request that ended before the verb returned" (draft :870-871) with "or a request
    that ended before the verb began to run. A server MUST NOT release a claim while the verb may still
    commit."
  - Add to the identity (draft :852-853): "the route is the verb's route as defined, not the text of
    the request target."

## Research questions

1. In the pinned hyper and axum versions, does an HTTP/1.1 client disconnect drop the handler future
   while the handler awaits a `spawn_blocking` join? Does an HTTP/2 `RST_STREAM` drop it? (This
   decides whether F1 needs only a disconnect or a request timeout. Both are reachable; the answer
   sizes it.)
2. Does GitHub's "Redeliver" resend a byte-identical body and `X-Hub-Signature-256`, so that the
   identity is the same? Does GitHub retry automatically? Do Stripe, Slack and Standard Webhooks
   retries always re-sign with a new timestamp? (This bounds F1/F2 for honest senders.)
3. What are realistic peak GitHub delivery rates for a busy public repository (events per hour), to
   size the 72 h owner cap in F5 and the docs' rate formula?
4. From the repo: on the reference host, is a cold component compile in the worker, and is the
   PostgreSQL or Fs commit, inside the epoch wall-time limit or outside it? What is the maximum time
   between `webhook_claim` and the end of the commit under isolation? (This sizes F2's window and the
   lease bound in A-security-2.)
5. Can a same-uid child process read the parent's `/proc/<ppid>/environ` and a `0600` token file in
   the reference container image (non-root, default Docker seccomp, no Yama/landlock)? What privilege
   separation do comparable re-exec sandboxes use? (This sizes F4's follow-up.)

## Proposed amendments

- **A-security-1 (D21, plan T21 step 9; also T7). The claim's fate belongs to the execution.**
  - Replace "A request future dropped mid-run releases the claim (RAII like `IdemClaim`)" (plan
    :623) with: "The claim guard moves into the blocking closure, beside the in-flight slot and the
    wasm permit. A future dropped before the closure starts releases the claim. Once it starts, only
    the execution's outcome accepts the claim (commit) or releases it (no commit)."
  - T7 moves `IdemClaim` the same way.
  - Tests first:
    - the client disconnects mid-run, and a resend during the run answers `409`;
    - after the commit, the resend answers `200` with `Restact-Webhook-Replay: 1`;
    - exactly one write persists;
    - the same cells for Idempotency-Key, on Mem, Fs and PostgreSQL, under both isolation modes.
- **A-security-2 (D21 Lapse, T17).**
  - On Mem and Fs, a pending claim never lapses. Its holder is in-process, and a restart already
    clears it (ADR :424-425). A claim is released only by the holder's guard, which a panic also
    drops.
  - On PostgreSQL, the holder stamps the claim again when its execution starts (one `UPDATE`).
  - The lapse is measured from that stamp: max(the wall limit, the worker kill timeout) plus a fixed
    commit margin. The special case for a disabled timeout goes.
- **A-security-3 (D21 identity).**
  - "The route" is the resolved record's stored definition route, never request text.
  - Test: the same delivery sent to a percent-encoded spelling of the route answers the replay.
- **A-security-4 (D13, D9, T8).**
  - `WireRequest` carries the digest of the record the parent resolved. The worker refuses, without
    running, when its own record differs.
  - A parent re-validation breach after a worker return is audited as a worker integrity failure and
    answers `500`. It never releases a replay or idempotency claim (it accepts it, since the writes
    are durable).
  - Add one Residual-risk line for the `500`-with-writes case of a misbehaving worker.
- **A-security-5 (Residual risk, and a follow-up issue).**
  - Add: "Process isolation is not a privilege boundary. A worker runs as the server's user, opens
    the same store and inherits its secrets configuration. Verification in the parent gives the two
    backends one behaviour and keeps the key out of the worker, but it does not contain a sandbox
    escape."
  - File a post-release issue covering:
    - the worker drops `RESTACT_SECRETS_TOKEN_FILE`, which is unused there (`secrets.rs:709-711`);
    - the worker takes the mount pattern from `WireRequest`, not from the environment;
    - privilege separation (uid, landlock or seccomp) for the worker.
- **A-security-6 (D19, T21).**
  - Enumerate what a verified delivery carries: no delegation actor, no sub-token scope and no
    Idempotency-Key.
  - The swap to `anonymous` precedes idempotency handling.
  - Tests for each.
- **A-security-7 (D20, T19).**
  - Every quota dimension the tree checks or debits uses the cost account, the storage check and
    debit included (`wasm_exec.rs:2603-2617`).
  - T19's tests add a storage cell: the owner's and anonymous's storage are unchanged by a delivery.
- **A-security-8 (D17 key cache, T21).**
  - On top of single-flight per reference, allow at most one in-flight resolve per owner (keyed by the
    D21 owner tag), so one owner holds at most one of the four permits.
  - If declined, add a Residual-risk line for F6.
  - T25: the incident guidance (revoke through `verifiers` or `read` first, then rotate).
- **A-security-9 (D21 capacity, T25, T17).**
  - A per-owner fill gauge, and an audit warning at 80% of the owner cap.
  - The docs give the implied rate (cap ÷ retention), say that a full owner cap refuses all of that
    owner's verify-gated routes, and recommend a separate owner principal for a `github` receiver on a
    public repository.
  - The guide tells receivers to answer `2xx` for events they ignore (F14).
- **A-security-10 (D2, T26).**
  - The release workflow and the image structure check run the built release binary with each
    unfinished switch on, and expect the boot refusal while the constant is `false`.
  - A static check fails if any profile that release artifacts use sets `debug-assertions`.
  - The configuration docs say that an embedder's own profile override voids the gate.
- **A-security-11 (D22, T20).** Add a deploy warning when `verify` is set, `runs_as` is `caller`, and
  the verb imports `object` (F10).
- **A-security-12 (D18, T21 tests).**
  - A verify-gated verb reached through a named compose, a `*:` pattern, accessor dispatch, a hook, a
    schedule, a subscription or the MCP facet answers `403` and takes no claim.
  - The verified mark is consumed at the root and is never visible to a non-root frame.
  - A rollback, like a replacement, keeps `verify` (`host/src/wasm_exec/manage.rs:383`, `replace_options` from the live record).
- **A-security-13 (PR #90).** The two sentences in F16, routed to a maintainer as standard changes.

## Provisional votes

- M1: approve. WIT shape is security-neutral and additive under ADR-0116. I weighed the world count's ergonomics lightly.
- M2: approve. Functions-only composition makes the subtree discard structural through C2.
- M3: approve-with-conditions: A-security-4. The worker runs exactly the parent's record, and no check that runs after the commit can release a claim. The run-time function-only compose refusal also applies at non-root HTTP frames, with a test.
- M4: approve-with-conditions: A-security-5's Residual-risk sentence and follow-up issue, plus A-security-12's D18 entry tests.
- M5: approve-with-conditions: A-security-6 (D19 drops the actor, sub-token and Idempotency-Key before idempotency handling) and A-security-7 (storage billed to the webhook account). A-security-11 is recommended, not required.
- M6: approve-with-conditions: A-security-1 (the claim is decided by the execution, never by the request future), A-security-2 (no in-process lapse; a PostgreSQL lease from execution start), A-security-3 (the identity route is the definition route), and A-security-9's docs and gauge. Without A-security-1 and A-security-2 my vote is object: the guard would not stop the replay it exists to stop.
- M7: approve-with-conditions: A-security-8 (per-owner resolve fairness, or a Residual-risk line) and the revocation guidance in T25.
- M8: approve-with-conditions: the in-flight exhaustive `identity_headers` derivation (975-t3 `mod.rs:228-244`) lands with T3, so the D12 deny is structural.
- M9: approve-with-conditions: A-security-10 (an artifact-level smoke test of the gate, and a no-debug-assertions profile check).
- M10: approve-with-conditions: fold A-security-1/2/3/6/12 into T21 and T17's tests-first lists, A-security-4 into T8, and A-security-7 into T19. Add a security review round on the T17 and T21 diffs before T22. If that review does not clear in time, D2's scope fallback is taken.
- M11: approve. Names are security-neutral, apart from the `Restact-*` reservation, which the draft already keeps (draft :459-460). Weighed lightly.
- M-final: approve-with-conditions: A-security-1, A-security-2, A-security-4 and A-security-10 are required. The rest are recommended.
