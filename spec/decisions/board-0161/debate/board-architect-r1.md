# Architecture Expert: debate round 1

Targets as in Phase 1: ADR-0161 at 6ea50f59
(`.claude/worktrees/fix-975/spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md`) and
`.superpowers/sdd/release-coord/975-plan.md`. Code citations are `origin/main` unless marked.

## Responses

### M4: the four isolation mechanisms (engineer A-engineer-3, security A-security-4/5, restact A-restact-1)

- **For merging them.** All four describe the same defect: under isolation, the worker commits
  before the parent re-validates. A disagreement then answers 500 with durable writes, and the claim
  is released. Research B4 adds that nothing pins the record across the IPC at all, not even a code
  sha. The four amendments are four views of one fix: pin the record, validate before the commit,
  and never let a post-commit check release a claim.
- **Against merging them.** A merged text could hide a choice that a member needs. The choices that
  matter are the pin's coverage, the refusal status and the claim's fate. A-merge-isolation states
  each one.
- **The Engineering Expert's A-engineer-3(a) changes my mind on the status.** A skewed worker should
  answer `503 unavailable`, not the `500` I proposed in A-architect-2.
  - Nothing has been committed.
  - The cause is transient: a redeploy race, or on multi-node PostgreSQL a parent registry that has
    not yet converged through NOTIFY while the worker reads the database directly.
  - Research A1 says the retrying senders retry `503`, so a retry is exactly the right outcome.
  - `500` would misreport a race as a server fault.
- **The Security Expert's A-security-4 is right that a post-commit breach must accept the claim,
  never release it.** The writes are durable, and releasing the claim invites a second execution.
  A-merge-isolation adopts this. The REST:ACT Expert's A-restact-1 supplies the matching residual
  line: "a compromised worker can commit writes and still be answered 500".
- **On the engineer's (c), explicit hand-over of the switches.** Agreed, with one refinement. The
  token switches already cross per request as `WireRequest.advertised_features`
  (`host/src/process_exec.rs:71`, applied at `host/src/lib.rs:3760`). The existing `requires` check
  reads exactly that set (`host/src/wasm_exec.rs:4430`). So the worker's off switch needs no new
  channel.
  - The worker also needs the ceiling and the redirect origins to validate the response before
    commit. Those values take the `worker_command` hand-over the engineer names. The worker never
    re-parses the operator's environment.
- **Security A-security-5.** I support the residual sentence and the follow-up issue. B8 shows that
  `WireRequest` also hands the worker the compile-cache HMAC key (`process_exec.rs:58`, `:489`).
  That key belongs in the same follow-up issue, because a same-uid worker is not a boundary for it
  either.

### M9: forward compatibility (engineer A-engineer-5, restact A-restact-11, my A-architect-1)

- **For the merge.** All three want the same outcome: a binary that does not implement a stored
  record's declaration fails closed with `501`, not 403, 404 or a silent run.
  - #1159 already gives the record a `requires` list.
  - #1159 also gives `invoke_core` a check on that list, placed after the execute check, "on this
    one path every invocation takes: a root, a composed call, a lifecycle hook and a schedule or
    subscription firing" (`wasm_exec.rs:4424-4433`). The worker runs the same check against the
    advertised set it receives.
  - Stamping the two tokens into `requires` therefore reuses the one invoke core and the one check.
    It does not add T7a's seven call sites as a second predicate.
  - The REST:ACT Expert's A-restact-11 is satisfied by the existing field. No release-blocking issue
    is needed.
- **Against the merge.** A stamped token shows up in the verb's public `requiresFeatures`
  (`host/src/discovery.rs:727-729`). That is accurate, because the verb does require the token, so
  I count it as a feature, not a cost.
  - Discovery today lists `requiresFeatures` and does not hide such a verb. T7a's hiding keeps a
    small predicate of its own, scoped to stamped tokens so that #1159's general semantics don't
    change.
- **I object to the Engineering Expert's alternative in A-engineer-5** (`deny_unknown_fields` with a
  fail-closed skip-and-log on record load). It is a second mechanism, and its failure mode is worse:
  - the verb vanishes and answers 404, not 501;
  - discovery and the store disagree;
  - a rollback cannot restore what was skipped.

  The stamp makes the same record readable everywhere and refusable everywhere.
- **Synergy with the Security Expert's A-security-12.** A rollback keeps `verify`
  (`host/src/wasm_exec/manage.rs:383`), and A-merge-forward-compat recomputes the stamps on rollback
  too. The two together close the "rollback past the switch" case.

### M3: `set-at-if` (engineer A-engineer-1 and N1, restact A-restact-2, my A-architect-3)

- **The case for the engineer's N1 MAY.** It leaves room for a server that commits the
  compare-and-swap together with the frame's write set.
- **The case against.** A server that does neither (refuse the CAS, or include it in the frame's
  commit) is non-conformant. The verb would observe a CAS succeed whose write is later discarded at
  400 or more, or applied after its comparison went stale. That is why the Objects draft refuses CAS
  at `atomic-invocation`. A MAY would permit exactly the broken middle.
  - A-merge-cas therefore uses a MUST-unless sentence, which keeps the engineer's room ("unless it
    commits it in the frame's commit") without the broken middle.
- **"In it or beneath it" (A-engineer-1).** Only functions run beneath an HTTP frame (D7, ADR:151),
  and a function cannot write (C2, `forbidden-side-effect`). "In an HTTP frame" is the whole rule,
  and the ADR can say so in a clause.
- **I object to A-engineer-1's Consequences sentence**, "publishes an event and deduplicates with
  `set-at-if` in the subscriber". The AI Expert's A-ai-13 is right that it loses work.
  - A subscription drops any firing inside `RESTACT_SUB_MIN_GAP_MS`, which defaults to 1000 ms
    (ADR-0045:84-89). The sender already has its 2xx by then, so the event is gone.
  - A lifecycle hook is not lossless either. A hook's quota exhaustion or trap is logged and
    swallowed (ADR-0039, "Synchronous and best-effort").
  - The lossless pattern is A-ai-13's: a work item keyed by a signed payload identifier, drained by an
    owner-registered schedule through `obj.query`. A-merge-cas uses that sentence, and the ADR's own
    Consequences text (ADR:549-550) gets the same correction.

### M3: Idempotency-Key (security A-security-6, restact A-restact-5, my A-architect-6)

- **For the merge.** Each of the three texts names one face of the same rule. A delivery's run
  principal is fixed before any principal-keyed edge step, and the replay guard is its only
  deduplication.
  - Two deduplicators on one request would need a defined order and a defined key (whose principal:
    the credential's, or anonymous?).
  - The precedent is D14's handling of `Prefer: respond-async`, which is ignored. Ignoring the key
    removes the question rather than answering it twice.
- **Against.** A sender that sends an `Idempotency-Key` loses nothing it relied on. No surveyed
  sender documents one (research A7). I find no cost.
- A-merge-idem combines the three texts.

### M6: the lapse (security A-security-1/A-security-2, restact A-restact-4)

- **The Security Expert's A-security-1 is adopted without change.** #1306 now uses the same
  structure (fact 1). The B7 disconnect evidence makes a request-future-owned claim a live defect,
  not a hypothetical one.
- **On A-security-2 and A-restact-4: they are compatible, and B4 shows that neither is enough
  alone.**
  - A lapse measured from the claim can expire while a started execution is still allowed to commit.
    B4 puts claim-to-commit at about T_req + W + ε, roughly 90 s + ε, against D21's 90 s.
  - A lapse measured from the start of execution (security) fixes the arithmetic.
  - A `lapse_at` column in database time (restact) fixes the two-nodes-two-configurations case.
  - Neither stops a holder whose pre-start phase outlived its lapse from starting anyway, after
    another node has re-claimed the identity.
- **The structural fix is a fenced lease.**
  - The claim row carries a holder token.
  - The re-stamp at execution start is a conditional `UPDATE … WHERE holder = $me AND state =
    pending`. Zero rows means the execution does not run.
  - Safety then comes from the fence. The lease length only governs liveness.
  - This also retires plan §7 item 10 (lapse with no request timeout) and D21's "twice the maximum
    wall time plus 60 seconds" special case (ADR:415-416). Both existed only because the bound
    carried safety.
- **One residual remains on PostgreSQL.** A node that dies after its commit and before its accept
  leaves the claim to lapse, so the delivery can run once more. This is the at-least-once behaviour
  the ADR already accepts for an Fs crash (ADR:428-431).
  - Folding the accept into the frame's commit transaction would close it on PostgreSQL. I record
    that as a follow-up, not a condition.

### M5: dimensions (security A-security-7 against engineer A-engineer-2)

- **The case for A-security-7.** Every dimension a delivery spends should leave the owner's and
  anonymous's buckets untouched, or the third party spends someone else's budget.
- **The case for A-engineer-2.** The level dimensions belong to the object's owner.
- **The code splits the difference, so the conflict is narrower than it looks.**
  - The blob-storage quota is a debit-only, per-writer, in-process tally. `debit_storage` only adds
    (`host/src/quota.rs:646-654`), and the tally is never credited on delete. Keying it to the cost
    account causes no ledger drift, so the Security Expert is right about storage.
  - The object count is a true level. It is "the number of stored objects whose `$owner` is its
    label" (ADR-0129:52-53). A webhook account cannot be an object's `$owner`, so the count cannot
    follow the cost account, and the Engineering Expert is right that it stays a stated residual.
- A-security-7 as written ("every quota dimension the tree checks") would sweep in the object count.
  I therefore vote it `object` and offer A-merge-dimensions.
- The Security Expert's A-security-11 deploy warning is the right mitigation for the residual that
  remains.

### M5: reaction billing (AI Expert A-ai-13, my A-architect-5)

- **The case for my Phase 1 recommendation** (debit reactions whose registrant is the delivery's
  owner to the webhook account). A delivery flood drains the owner's own account through its hooks.
- **The case against, which now persuades me:**
  - The events draft already bills the registrant normatively ("charged to that owner's quota … NOT
    as the caller who triggered it", research B5). My rule would contradict the standard.
  - My rule would have to carry a "triggered by a delivery" taint across the commit boundary into the
    hook dispatcher and the event bus. That is a hidden coupling, and exactly the kind of second
    billing path the engine shouldn't grow.
  - Registrant billing follows execution identity everywhere else (ADR-0014, ADR-0039, ADR-0045).
- I withdraw A-architect-5 in favour of A-ai-13. A-ai-13 states the rule, records the drain as a
  residual, and bounds it with the schedule-drain pattern.
- My proposed PR #90 item 16 is withdrawn, since the draft already says it.

### M5: model spend (AI Expert A-ai-9, REST:ACT A-restact-14)

- **Weighed lightly; mostly outside my lens.**
- **On A-ai-9, structurally I prefer the stated alternative**: refuse `llm=allow` on a verify-gated
  verb in v1.
  - The primary proposal threads the cost account into ADR-0095's budget rows, a second consumer
    inside the llm subsystem that qualifies an accepted ADR.
  - The refusal is a deploy-time `400`, and a later token relaxes it without migration.
  - A-ai-11 shows that every completion is refused under isolation anyway (ADR-0095:500).
- **On A-restact-14, a finite default is cleaner than a dependency on the draft.** Plan §7 item 7
  shows that the reference host's default (no quota configured) leaves the webhook account unbounded,
  against the draft's "MUST bound each webhook account".
  - A host-only default fixes that without a standard change.
  - An account the public can spend is a principled place for an asymmetric default.

### M5 and M10: the CLI consensus (DX A-dx-1/A-dx-2, AI A-ai-5/A-ai-7, engineer A-engineer-8)

- **One task, and it belongs under M5.** F5 (out of scope to re-litigate) refuses `verify=none` on an
  owner-run verb unless the deployment restates `runs_as`.
  - Today the reference CLI cannot state `runs_as=caller`, because `RunsAsArg` lacks `Caller`
    (`cli/src/commands.rs:46-51`).
  - A host rule that the project's own client cannot satisfy is a layering gap, so this is a
    condition, not polish.
- **One structural correction to A-dx-1's `restact call` rule.** It attributes any non-problem+json
  error body to the verb. Research B1 lists host answers that are not problem+json:
  - axum's Path 400;
  - hyper's bodiless 400, 414 and 431;
  - the embedder routes' panic 500s.

  So the problem+json test misattributes those answers. The AI Expert's A-ai-1 already has the right
  discriminator for the bridge: an `httpVerb` descriptor, a status in the kind baseline, and a
  content type in `produces`. The two clients should share that one rule. A-merge-cli says so.
- B1 also shows that the ADR's Channel reach claim (ADR:576-577, "so the two can't be confused") is
  false as written. A-ai-1 replaces it.

### M1: worlds (REST:ACT A-restact-8/A-restact-9, my A-architect-8/A-architect-9)

- **B3 strengthens the curated set.**
  - wit-component prunes the imports a verb never calls.
  - `generate!` accepts an undeclared inline world.

  So the world name a host reports is derived from the imports the component actually has. It is
  never the world the author named, and the host cannot recover that.
  - Ten named worlds therefore buy only SDK feature names and documentation.
  - Under ADR-0116 they become ten permanent names at adoption.
  - The family doubles with each future gated interface.
- **The case for ten worlds remains.** They are explicit, and the four members who approved them
  weigh this lightly. I keep my fallback: if ten are kept, the ADR and #1302 record that no further
  family is added.
- **The REST:ACT Expert's A-restact-9 is the consistency half of the same point.** Discovery derives
  no llm world today, so T11 must derive llm and http alike, whichever set is chosen.
  A-merge-worlds combines the two.
- **A-restact-8 and my A-architect-9 are compatible, and the REST:ACT Expert's F11 changes my view
  of when T1 may merge.**
  - Merging WIT to main that might not switch on before the release puts world names into the first
    public release, where ADR-0116 freezes them.
  - So T1 builds now on a branch, and merges only with item 1 answered and the go decision made.
  - The cost of holding T1 is a stack of PRs 3 to 5 against main's `wasm_exec.rs` churn. I add one
    ask: the maintainers make the go decision before T5 starts. PR 2 and the engineer's early T6
    refactor (A-engineer-6(c)) have no WIT dependency in the plan's file lists, and they merge
    regardless.

### M10: cut order and calendar

- **I concede the cut order to the Security, DX and REST:ACT Experts: the `webhook-verification`
  token is cut first, through D2's fallback.** The evidence since Phase 1 has moved the risk into the
  webhook half:
  - B4 brought the fenced lease;
  - B7 and #1306 brought the claim-in-closure work;
  - B6 brought the migration number;
  - the three stores need parity.

  The engineer's corrected path also shows that T17 to T22 sit off the verb-only path, so cutting
  them shortens the calendar most for the least design loss.
  - T14 (Rust SDK) is second, then the T23 bridge halves.
  - The precondition is unchanged: the fallback is invocable only after A-merge-forward-compat has
    merged. Otherwise a record carrying `verify` loads silently on a build that ignores it.
- **The AI Expert's `llm=allow` cut is compatible.** It is a deploy refusal, cheap and reversible.
- **The engineer's never-cut list** (T7a, T8, T26, A-engineer-3, A-engineer-5) matches mine. I add
  A-security-1.
- **Calendar.** I accept the Engineering Expert's A-engineer-6(a) path: T21 does not depend on T16,
  about 930 implementer turns, or 760 for the verb alone. My own 12 to 16 working days (8 to 11 for
  the verb token) stays labelled as opinion, consistent with those turns at three lanes.
- **I support the Security Expert's security review round** on the T17 and T21 diffs before T22. It
  is the diff that carries the fence and the parent-only claim rules.

### Other colleagues' items

- **DX A-dx-3 and AI A-ai-8 compose.** Under both, `invoke`'s return keeps one meaning in both modes.
  That removes a mode-dependent interpretation of the same function, a hidden coupling between the
  deploy flag and the runner.
  - A-dx-3 settles non-object returns.
  - A-ai-8(b) settles unknown keys.

  The runners should take both.
- **REST:ACT A-restact-3.** Applying ADR-0158's existing floor predicate to the in-process frame
  buffer keeps one replay rule for both backends. ADR-0158 shares that predicate with ADR-0156 and
  today checks only isolation republish. Approve.
- **Security A-security-8 supersedes the optional half of my A-architect-10** (cap one owner at half
  the MAC permits). One in-flight resolve per owner is the stricter and simpler rule. I withdraw mine.
- **DX A-dx-4.** A dropped default name makes every declaring verb answer 501, which an operator has
  to act on. That is a `warning:`, not `info` (fact 3).
- **Facilitator fact 2, the `//` open redirect.** The clause fixes the symptom. The structural rule
  is T4a's own title: the server checks the bytes it will send, after serialization, never the verb's
  input text. Research C3 shows that url 2.5.8 rewrites form-1 bytes (dot-segment removal) and so
  creates the `//`. New amendment A-architect-12 states the rule. The `//` refusal is one consequence
  of it, and the REST:ACT Expert's "conformance compares `Location` after serialization" is the
  matching vector.
- **Engineer A-engineer-4(c) against facilitator fact B6.** The number must be the next free one at
  merge, not at filing. sqlx silently applies a lower-numbered migration added later (B6). I recommend
  a static check that a new migration is numbered above every one on `origin/main`.
  - For A-engineer-4(a): A-security-1 already puts accept in the blocking closure, which takes
    `fdatasync` off the reactor. Group commit is optional at C5's 1 to 2 ms (opinion).
- **AI A-ai-2, A-ai-3 and A-ai-16** depend on MCP client behaviour, which is outside my lens, and I
  abstain. One fact for the AI Expert: research C1 reports that Claude Code, Codex and VS Code drop
  the `content` text when `structuredContent` is present. A-ai-2's leading text item would then be
  invisible in those three clients whenever an output schema exists.
- **On the maintainer's Q1 gaps:**
  - multi-node is covered by A-merge-multinode, A-merge-lapse and A-merge-isolation's 503 on registry
    skew;
  - abuse economics by A-merge-dimensions, A-restact-14 and A-security-9;
  - the TCB by A-security-5's residual and its follow-up issue.

## Stance changes

1. **The worker-pin mismatch answers `503 unavailable`, not `500`** (A-engineer-3). Nothing has been
   committed, the cause is transient (a redeploy race or NOTIFY lag), and a retry is correct. 500
   misreported it.
2. **Reaction billing: I withdraw A-architect-5 and adopt A-ai-13's registrant rule.** The events
   draft bills the registrant normatively (B5), and my rule needed a cross-commit taint, which is a
   second billing path. I keep the drain as a stated residual.
3. **The subscription workaround loses work** (A-ai-13; ADR-0045:84-89 min-gap; ADR-0039 hooks are
   best-effort). I now reject the ADR's Consequences advice (ADR:550) and A-engineer-1's subscriber
   sentence. The owner-registered schedule drain is the lossless pattern.
4. **The claim belongs to the execution** (A-security-1). Adopted on the #1306 and B7 evidence.
5. **A plain lapse is not enough on PostgreSQL.** I moved from "state the bound" to a fenced lease
   that combines A-security-2 and A-restact-4. Safety comes from the holder fence; the lease length
   is liveness only.
6. **Storage bytes follow the cost account, and only the object count stays on `$owner`.** Reading
   `quota.rs:646-654` showed that storage is a debit-only tally, so moving it causes no drift. In
   Phase 1 I had grouped every level dimension together.
7. **T1 does not merge to main before the go decision** (A-restact-8, F11 and ADR-0116's freeze).
   That narrows my A-architect-9, and I add the ask that the decision come before T5.
8. **The cut order now cuts the webhook token first** (security, DX and REST:ACT), and the critical
   path is the engineer's (A-engineer-6(a)).
9. **A-security-8 replaces my optional per-owner permit cap** in A-architect-10.

## Amendment revisions

1. **A-merge-forward-compat** (M9). Replaces A-architect-1, A-engineer-5 (the primary text; its
   `deny_unknown_fields` alternative is rejected) and A-restact-11.
   - (a) On every record write, the host recomputes the record's `requires` stamps from the record's
     shape. Record writes are: deploy, profile redeploy, `PUT …:verb/policy`, code replacement and
     rollback.
     - `verb-http-handler` is stamped whenever `http` is present.
     - `webhook-verification` is stamped whenever `http.verify` is present.
     - A deployer cannot remove a stamp, and deployer-declared tokens are kept beside it.
     - Each future restrictive member of `HttpDecl` gets its own stamped token.
   - (b) The run-time half of D3/T7a is the existing `invoke_core` `requires` check
     (`wasm_exec.rs:4424-4433`) and the worker's copy of it. That copy reads
     `WireRequest.advertised_features`, which meets A-engineer-3(c) for the tokens.
     - D18's gate is placed after this check, so a node without the token answers `501`, not `403`.
     - T7a keeps the discovery and `/openapi.json` hiding, keyed on a stamped token the node doesn't
       advertise, plus one cell per entry.
   - (c) It lands in PR 2 whether or not the fallback is invoked.
   - (d) Test: a stored record carrying `http.verify` (and an unknown `HttpDecl` member), with its
     stamps, loaded by a build with webhook verification off, answers `501` naming
     `webhook-verification` at every entry. The entries are the `:verb` route, the facet, accessor
     dispatch, a hook, a schedule and a subscription.
   - (e) It replaces plan:607's reasoning. D2's scope fallback is invocable only after this merges.
2. **A-merge-isolation** (M4). Replaces A-architect-2, A-restact-1, A-engineer-3 and A-security-4.
   It carries A-security-5's residual sentence; A-security-5's follow-up issue stays separate.
   - `WireRequest` pins a digest of the deployment record as the parent resolved it. The digest covers
     at least the code shas, `http`, `runs_as`, `requires` and the ACLs; `DeploymentRecord` has no
     generation counter to use instead.
   - The verified mark and the cost account are bound to that pin.
   - On a mismatch, the worker refuses before running with `503 unavailable`. Nothing is committed,
     and the parent releases its claims.
   - The worker validates the assembled response against the pinned declaration *before* it commits.
     D13's double request filter goes, because the pin makes it redundant.
   - A re-validation breach that the parent finds after the worker returns is audited as a
     worker-integrity failure. It answers `500` and **accepts** the replay or idempotency claim. It
     never releases it.
   - The worker takes the token switches only from `advertised_features`. It takes the ceiling and the
     redirect origins by the `worker_command` hand-over (as `RESTACT_DELEGATION`), never by
     re-parsing the environment.
   - The parent never takes the cost account or the verified mark from `WireResponse`.
   - D13 states that under isolation the worker's host code performs the commit, the entry gate and
     the off switch. The parent governs the response edge only.
   - Claim, accept and release run only in the parent. Under the fenced lease of revision 4, the
     parent re-stamps immediately before handing the request to the worker.
   - The guard file is opened, loaded and compacted only by the parent's `SharedState`, never by
     `FsStore::open` or any worker path. A test pins that a worker open leaves the file untouched.
   - T8 cell: a redeploy between the parent's lookup and the worker's start (through a test seam)
     yields the `503`, no persisted write and a released claim.
   - Residual risk adds A-security-5's "Process isolation is not a privilege boundary …" sentence and
     "a compromised worker can commit writes and still be answered 500".
   - The A-security-5 follow-up issue also lists the compile-cache HMAC key that `WireRequest` hands
     the worker (`process_exec.rs:58`).
3. **A-merge-cas** (M3). Replaces A-architect-3, A-engineer-1 and A-restact-2.
   - D9 gains: in an HTTP frame, `set-at-if` fails without writing (`unsupported-consistency`), with a
     detail naming the HTTP frame, not the consistency level. Only functions run beneath an HTTP
     frame (D7), and they cannot write, so "in an HTTP frame" is the whole rule.
   - D9 names `remove-at` beside `set-at` as buffered.
   - `object-cas` stays advertised.
   - A deployment with `http=true` whose `requires` names `object-cas` is refused `400`.
   - T6 cells on both backends, in Wasm, JS and Python (atomic-test and py-parity).
   - Consequences (replacing ADR:549-550 and A-engineer-1's subscriber sentence): "A receiver that must
     act once per event writes a work item keyed by a signed payload identifier. An owner-registered
     schedule drains a bounded number per tick through `obj.query` and claims each with `set-at-if`
     (A-ai-13). A subscription drops firings inside its min-gap and a hook is best-effort, so neither
     is a lossless consumer."
   - PR #90 sentence: "A server MUST NOT commit a conditional write made in an HTTP verb's frame
     before that frame's commit; a server that cannot include it in the frame's commit MUST refuse
     it."
4. **A-merge-lapse** (M6). Replaces A-security-2 and A-restact-4, and satisfies both.
   - **Mem and Fs.** A pending claim never lapses. The holder's guard (A-security-1) ends it, and a
     restart clears it.
   - **D21.** The "twice the maximum wall time plus 60 seconds" special case goes, and so does plan §7
     item 10.
   - **PostgreSQL.** Each `webhook_replay` row carries a `holder` token and a `lapse_at` in database
     time.
     - At claim, `lapse_at = now() + the pre-start bound`. The bound is the request timeout, or a
       fixed default when the timeout is disabled.
     - At execution start, a fenced `UPDATE … SET lapse_at = now() + lease WHERE id = $id AND holder
       = $me AND state = pending` runs. Under isolation, the parent runs it before the hand-off.
     - Zero rows means the execution does not run. The delivery answers as the guard's `InFlight`
       case does.
   - **The lease** is the longest time a started execution can still commit, plus a margin:
     - under isolation, the worker kill timer plus the parent's accept;
     - in-process, the wall limit plus the store's commit bound (on PostgreSQL, the statement timeout
       the commit runs under).
   - Lapse is tested only against `lapse_at`, never against this node's configuration.
   - Tests:
     - a two-node PostgreSQL leg with different timeouts;
     - a fencing cell: a claim lapses pre-start, another node re-claims, and the first holder does not
       run;
     - the B4 case of 90 s + ε.
   - Residual line: "A PostgreSQL node that dies between its commit and its accept can let the delivery
     run once more after the lease, as after an Fs crash." Follow-up issue: fold the accept into the
     commit transaction on PostgreSQL.
5. **A-merge-idem** (M3). Replaces A-architect-6, A-restact-5 and A-security-6.
   - D19 gains: a verified delivery carries no delegation actor, no sub-token scope and no
     Idempotency-Key. The run principal and the cost account are fixed in the `:verb` arm before any
     principal-keyed edge step: idempotency, async and the in-flight slot.
   - D14 gains: a verify-gated verb ignores `Idempotency-Key`, as it ignores `Prefer: respond-async`.
     The replay guard is its only deduplication.
   - Tests: no idempotency entry is created; `actor` is none and `is_anonymous` is true.
   - PR #90 sentence: "A server ignores Idempotency-Key on a verify-gated verb; the replay guard is
     its deduplication."
6. **A-merge-dimensions** (M5). Replaces A-engineer-2 and A-security-7.
   - D20's "Billing" becomes A-engineer-2's table.
   - **Follows the cost account:**
     - fuel and calls;
     - egress calls, bytes and wall time (`egress.rs:1398`);
     - the guest-log bucket (`wasm_exec.rs:2074`);
     - the in-flight slot;
     - the blob-storage tally, check and debit, which is a debit-only per-writer tally
       (`quota.rs:548-554`, `:646-654`), so moving it causes no drift.
   - **Stays on the stamped `$owner`, stated as residual:** the object count, because ADR-0129 counts
     stored objects by `$owner` and a webhook account cannot own objects.
   - Residual sentence (A-engineer-2): "a receiver that runs as the caller adds to the shared anonymous
     object count; use `runs_as=owner` for receivers that store data." A-security-11's deploy warning
     is its mitigation.
   - T19 tests the egress, the log bucket and a storage cell: the owner's and anonymous's storage
     tallies are unchanged by a delivery.
   - PR #90 candidate N2 is unchanged.
7. **A-merge-cli** (M5, M10). Replaces A-engineer-8, A-ai-7 and the CLI half of A-dx-1. The bridge
   halves (A-dx-2, A-ai-5) stay in T23, split into two dispatches per A-ai-5(f).
   - One task, T27, owner per roster, about 90 turns. The HTTP flags follow T3; the verify flags
     follow T20.
   - `restact deploy` gains:
     - `--http`, `--request-header` (repeatable), `--http-produces` (repeatable) and `--redirects`,
       behind `verb-http-handler`;
     - `--verify` and `--verify-secret`, behind `webhook-verification`.

     Each flag is refused with a named reason when discovery lacks its token (the `verb-schemas`
     precedent).
   - `RunsAsArg` gains `Caller`. Human-mode deploy prints the host's `warnings` to stderr.
   - `restact call`:
     - gains a repeatable `--header`, limited to the verb's declared names;
     - attributes an error body to the verb only under A-ai-1's three-part rule (an `httpVerb`
       descriptor, a status in the kind baseline, a content type in `produces`), never by the
       problem+json test alone (B1);
     - prints `Location` (to stderr; in `--json` output as `location`);
     - prints a replay line on `Restact-Webhook-Replay: 1`.
   - Also: `scripts/cli-test.sh` cells, `docs/cli.md`, the cheat-sheet rows and the `restact-pins.env`
     bump at the release ritual.
   - The HTTP half lands in cut 5 and the verify half in cut 6, matching A-ai-18.
8. **A-merge-worlds** (M1). Replaces A-architect-8 and A-restact-9.
   - Restate item 1 to the maintainer with the corrected facts:
     - discovery emits no llm worlds today;
     - wit-component prunes uncalled imports, so a reported world is derived from actual imports
       (B3);
     - `generate!` accepts an inline undeclared world;
     - the host cannot infer the author's world.
   - Recommend the curated set (`plugin-http-handler`, `plugin-object-http-handler`,
     `plugin-object-compose-event-http-handler` and the superset), with discovery reporting the base
     world plus `request` and `response` in `interfaces`, by extending the schema's llm MAY sentence.
   - If ten worlds are kept: T11 derives llm and http world names consistently, and ADR-0161 and
     #1302 record that no further gated interface adds a world family before #1302 lands.
   - Standard change; it routes to a maintainer.
9. **A-merge-multinode** (Residual risk, docs; M5 and M6). Replaces A-architect-10, A-engineer-10 and
   A-ai-14. One paragraph in Residual risk and `docs/configuration.md`:
   - every node on one store runs identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` values, or
     discovery and an agent's tool list differ per node; the stamp then makes a lagging node fail
     closed;
   - the in-flight slot and the MAC permits are per node (N × the cap);
   - PostgreSQL's per-owner count can overshoot between 10-second refreshes (ADR:440-444);
   - nodes need NTP;
   - a receiver under isolation with `RESTACT_QUOTA_STORAGE_BYTES` set has its binary writes refused.
   - Follow-up issue, not a condition: discovery carries a hash of these settings (A-ai-14).
10. **A-architect-7, revised** (M6). The guard-full detail names the per-owner cap variable by its
    final name (A-dx-11) and the implied sustained rate:
    - under `github`, cap ÷ 72 h, about 910 an hour per owner at the default 65536;
    - against research A3's 545 an hour for a busy organisation, and A4's 80 a minute per hostile
      account.

    The gauge, the docs and the guide text are A-security-9's.
11. **A-architect-9, revised** (M10).
    - (a) T1 starts now on a branch. PR 1 merges only once item 1 is answered and A-restact-8's go
      decision is made. The maintainers are asked for that decision before T5 starts. PR 2 and
      A-engineer-6(c)'s T6 refactor merge regardless.
    - (b) T16 does not depend on T14.
    - (c) The critical path is A-engineer-6(a)'s. Calendar, as opinion: 12 to 16 working days for both
      tokens, 8 to 11 for `verb-http-handler`, after item 1 and the go decision.
    - (d) Cut order:
      - first the webhook token through D2's fallback, invocable only after A-merge-forward-compat
        merges;
      - then T14;
      - then the T23 halves.

      Never cut T7a, T8, T26, A-merge-forward-compat, A-merge-isolation or A-security-1.
12. **A-architect-12, new** (D11, T4a; M8). D11 states that the server checks the exact bytes it will
    send, the serialization, never the verb's input text. A path-form value whose serialization begins
    `//` is refused as one consequence (facilitator fact 2). Conformance compares `Location` after
    serialization, and the `/.//evil.example/` vector joins PR #90's list.
13. **Withdrawn:**
    - A-architect-5 (superseded by A-ai-13);
    - A-architect-10's optional half-permits cap (superseded by A-security-8);
    - my PR #90 item 16 (the events draft already bills the registrant).
14. **Unchanged:**
    - A-architect-4 (one root-request carrier; `invoke_http` as a wrapper over `invoke_core`; the cost
      account parameterizes the existing tenant check and debit);
    - A-architect-11 (a typed `CostAccount`; the T26 gate is deleted with the last constant; a
      native-verbs sentence in D15; the `verify` and `runs_as` stickiness asymmetry documented, which
      also states whether an options redeploy that omits `http` clears it, the case behind A-ai-4 and
      A-dx-8).

## Final votes

- M1: approve-with-conditions: A-merge-worlds, A-restact-8
- M2: approve
- M3: approve-with-conditions: A-merge-cas, A-merge-idem, A-architect-4, A-restact-3, A-dx-3, A-ai-8
- M4: approve-with-conditions: A-merge-isolation, A-security-5
- M5: approve-with-conditions: A-merge-dimensions, A-ai-13, A-merge-cli
- M6: approve-with-conditions: A-security-1, A-merge-lapse, A-security-3, A-engineer-4, A-architect-7
- M7: approve
- M8: approve-with-conditions: A-architect-12
- M9: approve-with-conditions: A-merge-forward-compat, A-security-10
- M10: approve-with-conditions: A-architect-9, A-engineer-6, A-engineer-7
- M11: approve
- M-final: approve-with-conditions: A-merge-forward-compat, A-merge-isolation, A-merge-lapse, A-security-1, plus the conditions above as passed

- A-merge-forward-compat: approve
- A-merge-isolation: approve
- A-merge-cas: approve
- A-merge-lapse: approve
- A-merge-idem: approve
- A-merge-dimensions: approve
- A-merge-cli: approve
- A-merge-worlds: approve
- A-merge-multinode: approve
- A-architect-1: approve
- A-architect-2: approve
- A-architect-3: approve
- A-architect-4: approve
- A-architect-5: object
- A-architect-6: approve
- A-architect-7: approve
- A-architect-8: approve
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve
- A-architect-12: approve
- A-security-1: approve
- A-security-2: approve
- A-security-3: approve
- A-security-4: approve
- A-security-5: approve
- A-security-6: approve
- A-security-7: object
- A-security-8: approve
- A-security-9: approve
- A-security-10: approve
- A-security-11: approve
- A-security-12: approve
- A-security-13: approve
- A-engineer-1: object
- A-engineer-2: approve
- A-engineer-3: approve
- A-engineer-4: approve
- A-engineer-5: approve
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve
- A-engineer-9: approve
- A-engineer-10: approve
- A-restact-1: approve
- A-restact-2: approve
- A-restact-3: approve
- A-restact-4: approve
- A-restact-5: approve
- A-restact-6: approve
- A-restact-7: approve
- A-restact-8: approve
- A-restact-9: approve
- A-restact-10: approve
- A-restact-11: approve
- A-restact-12: approve
- A-restact-13: approve
- A-restact-14: approve
- A-dx-1: approve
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
- A-ai-1: approve
- A-ai-2: abstain
- A-ai-3: abstain
- A-ai-4: approve
- A-ai-5: approve
- A-ai-6: approve
- A-ai-7: approve
- A-ai-8: approve
- A-ai-9: approve
- A-ai-10: approve
- A-ai-11: approve
- A-ai-12: approve
- A-ai-13: approve
- A-ai-14: approve
- A-ai-15: approve
- A-ai-16: abstain
- A-ai-17: approve
- A-ai-18: approve

Vote notes, kept off the vote lines:
- Each `object` is on the original text as written:
  - A-architect-5 is withdrawn;
  - A-security-7 would move the object count, which ADR-0129 keys on `$owner`;
  - A-engineer-1's subscriber-dedupe sentence loses deliveries inside the min-gap.

  Their substance is carried by A-ai-13, A-merge-dimensions and A-merge-cas.
- Approvals of originals replaced by a merge mean approval of their substance as merged.
- Weighed lightly: A-restact-7 (the draft's modality), A-restact-14, A-ai-9 (I prefer its
  refuse-`llm=allow`-in-v1 alternative), A-dx-6 to A-dx-13 and A-ai-10 to A-ai-17 (wording, docs and
  client surfaces).
- The three abstentions are MCP client rendering, which is outside my lens. C1 bears on A-ai-2 (see
  Responses).
