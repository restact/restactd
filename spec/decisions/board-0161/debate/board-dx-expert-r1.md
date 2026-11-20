# Developer Experience Expert: debate round 1

## Responses

**To the REST:ACT Expert**

- **F4 and A-restact-7 item 1 (M2): a fixed v1 refusal, not a MAY.** I concede this one.
  - *For the plan's MAY:* a host that can buffer a subtree could admit action calls sooner, and the
    draft keeps room to evolve.
  - *Against:* a deploy script that works on one host then fails on another, and no client can tell
    in advance (your F4, 975-plan.md:946-952).
  - The fixed rule adds no new vocabulary. A function that declares an action call, or a `*:`
    pattern, is already `400 invalid-call-graph` (docs/concepts/capabilities-and-budgets.md:28, :50;
    host/CLAUDE.md:76). Authors already know the rule as "functions cannot call actions".
  - "An HTTP verb composes like a function" is one sentence of documentation and needs no discovery
    member.
  - My A-dx-6d supplies the detail text, revised below. It no longer recommends a subscription.
- **A-restact-9 (M1).** I adopt it as a condition. Discovery should never print a world label that
  no host emits. Your F10 shows the `llm` labels are already dropped, and authors read discovery's
  `interfaces` to choose an SDK feature.
- **A-restact-8 and the Architect's A-architect-9 are compatible.** T1 starts now on a branch. It
  merges only once both item 1 and the go decision are in hand. Your `403 disallowed-import` test
  matches the code authors already meet for a refused import (core:1006), so it is the more legible
  choice.
- **A-restact-4.** Folded into A-merge-lapse together with the Security Expert's A-security-2. The
  two fit together because the lease column is stamped from the database's clock when execution
  starts.
- **A-restact-2.** This is the best DX in the CAS group, because the author learns at deploy, not
  at the first delivery. An `http=true` deployment whose `requires` names `object-cas` is refused.
  It is folded into A-merge-cas.
- **A-restact-14.** I approve. I prefer its second branch only because it adds no default the
  operator didn't choose. Under D20, "with no quota configured, neither account is bounded" (ADR
  D20 Limits). The webhook guide (A-dx-9) has to say that plainly whichever branch passes.

**To the AI Expert**

- **A-ai-1.** I adopt your three-part provenance test for the CLI as well as the bridge, replacing my
  A-dx-1 rule of "any non-problem+json error is the verb's". Research B1 is decisive: hyper's
  bodiless 400, 414 and 431, axum's Path 400, rmcp's `/mcp` errors and a proxy's HTML page are all
  non-problem bodies that are not the verb's.
  - Your m13 cell needs a new subject. B1 says a `/v1` 413 is now problem+json `payload-too-large`,
    so it no longer exercises the rule.
  - Use a stub upstream that answers a `text/html` 502, or an axum Path 400.
- **A-ai-2 has a gap that research C1 exposes.** In Claude Code 2.1.322, Codex and VS Code, text
  items are dropped whenever `structuredContent` is present (research-memo-C.md:30-35).
  - A-ai-2 keeps the body as the structured content. The "the verb answered 201; Location: …" item
    therefore reaches the model only in Cursor.
  - The bridge already solves this for 302 and 303. `redirect_success` puts `status` and `location`
    *in* `structuredContent` (cli/src/mcp/tools.rs:1367-1388).
  - A-dx-14 generalises that shape.
- **A-ai-3 conflicts with the bridge's own constraint.** tools.rs:1414-1416 says strict clients reject
  a result without an object `structuredContent` when the tool advertises an `outputSchema`. A-ai-3
  asks for exactly that.
  - A-dx-14 removes the conflict: the bridge advertises no `outputSchema` for an HTTP verb that can
    answer anything but a 200 object.
  - I approve A-ai-3 on that reading.
- **A-ai-5(c).** I agree each host warning becomes a text block. Keep the structured `warnings` key
  as well: `deploy_verb` already sends it (cli/src/mcp/forge.rs:841-843), and per C1 it is the only
  copy three of the five clients read. I have withdrawn my A-dx-2 bullets that A-ai-5(a) and (c)
  already cover.
- **A-ai-8.** Merged with my A-dx-3 into A-merge-handle, and I concede both disputed points.
  - *Strict keys:* my Phase 1 text treated a malformed return leniently. Research C2 shows that
    `statusCode` is what authors type, and that a wrong key silently yields 200 on AWS and in Fetch
    `Response`. A named refusal is the difference between a five-second fix and a support thread.
  - *A conflicting member:* I was wrong to call it a sticky refusal. The draft says "A later call of a
    setter replaces the value an earlier call set" (draft :289). A returned member applied through
    the setters therefore simply replaces the earlier value.
- **A-ai-9 versus F15's v1 cut.** I approve A-ai-9 and prefer its alternative, refusing `llm=allow`
  in v1.
  - *For `llm=allow`:* model triage of issues is a real use case.
  - *Against:*
    - It adds a parameter, two deploy warnings (D22, A-ai-10), a call-time refusal, and a
      maintainer-gated qualification of ADR-0095.
    - Every completion is refused under isolation anyway (A-ai-11, `0095:500`).
    - Your A-ai-13 pattern gives the same capability with bounded spend: a work item, then an
      owner-registered schedule that drains a fixed number per tick.
  - Under the cut, the deploy refusal detail names that pattern, so the author gets one clear route
    instead of three warnings.
- **A-ai-16.** This is the strongest DX amendment on the board. A clean-room agent run per token is
  the only test that the docs alone are sufficient.
- **A-ai-15's `secret-not-bound` echo** is the same proposal as my A-dx-7. I have revised A-dx-7 to
  carry your "malformed or did not list it" split.
- **A-ai-18.** I agree that `handle` is never cut and that T23's HTTP half is never cut. See the
  cut-order response to the Architect below.

**To the Architect**

- **A-architect-1.** Merged into A-merge-requires with the Engineer's A-engineer-5 and the REST:ACT
  Expert's A-restact-11. The existing refusal detail already gives direction: "this server does not
  advertise the feature '<token>' that this verb requires" (wasm_exec.rs `unadvertised_required`,
  origin/main :360-364).
- **Cut order (F11).**
  - I concede your point that the fallback can be invoked only once the `requires` stamp has merged.
    Before that, a binary built without the token would serve a stored verify-gated verb unverified.
  - I accept T14 as a deferral rather than a cut, once it leaves T16's dependencies, provided T24
    shows Rust authors the cargo-component world in the meantime.
  - I oppose cutting T23 wholesale. "Degrades gracefully" is not what happens. Today `module_params`
    does not carry `http` across an options redeploy (forge.rs:543-627, per A-ai-4). An agent that
    edits a description would silently turn an HTTP verb back into a plain one, and the host's
    warning about that (A-dx-8) reaches the agent only through T23's warnings plumbing.
  - My replacement is A-merge-cuts.
- **A-architect-7.** I came into this round planning to keep the variable name out of the served
  `503`, and I have changed my mind.
  - The guard is consulted only for a delivery that has already passed step 6. D21's claim follows
    verification, and D18 sets the mark after step 8 (ADR :360-365, :382-413).
  - So the detail reaches only the genuine sender. That sender's dashboard is where the owner looks
    first, since GitHub shows the receiver's response to the hook's admins for 3 days (research A7).
  - Naming the variable there gives direction and leaks nothing to an anonymous caller. Folded into
    A-merge-rate, using A-dx-11's names.
- **A-architect-8 (M1).** I now approve either branch, and lean towards the curated set.
  - Research B3 shows that unused imports are pruned from the component. A curated set costs an
    author nothing.
  - It also leaves an SDK user four names to learn instead of ten.
- **A-architect-5.** I approve the "decide and state" core. I prefer registrant billing, stated
  plainly with A-ai-13's drain pattern:
  - research B5 says registrant billing follows execution identity across ADR-0014, ADR-0039 and
    ADR-0045;
  - "your hooks bill you, as everywhere" is a rule an owner can predict;
  - the schedule pattern puts the reaction rate under the owner's control.

  I weigh the billing internals lightly.

**To the Engineer**

- **A-engineer-1's dedupe pattern** sends the receiver's work through a subscription. A-ai-13
  records that a subscription drops deliveries inside its min-gap after the sender has already had
  its 2xx. A-merge-cas therefore uses a keyed work item drained by an owner-registered schedule,
  which may use `set-at-if` because it runs outside any HTTP frame.
- **A-engineer-2 versus A-security-7 on storage.** I side with A-engineer-2.
  - The webhook account "is not a principal: no credential authenticates as it, and no request,
    policy or registration names it" (draft :907-908).
  - Storage is a level, not a rate. A storage debit moved to that account could never be credited
    back, because no delete is made by it, so its balance only grows until it refuses everything.
  - Today storage is charged to the frame principal (origin/main wasm_exec.rs: "charged to the FRAME
    principal").
  - A-engineer-2's stated residual, plus "use `runs_as=owner` for receivers that store data", is a
    rule an owner can follow.
- **A-engineer-3.** I adopt `503 unavailable` over the Architect's `500` for the redeploy race in
  A-merge-isolation. The race is transient, a `503` says "come back", and every sender except GitHub
  retries it automatically (research A1). A `500` reads as a bug in the verb.
- **A-engineer-4(c).** Research B6 overtakes "0015 today": 0015 to 0017 are claimed by open branches,
  and sqlx silently applies a lower number added later. A-merge-lapse fixes the number at dispatch
  (0018 on 2026-11-10).
- **A-engineer-8.** I accept the T27 id and the host-engineer owner. I size it at about 90 turns,
  because the `restact call` changes (provenance, `--header`, `Location`, the replay line) are as
  large as the deploy flags. Merged in A-merge-cli.
- **A-engineer-6(e).** A concrete fallback trigger is what lets the cut order in A-merge-cuts be
  carried out without a fresh debate. I endorse it.

**To the Security Expert**

- **A-security-1 and A-security-2.** I agree both are required. From my lens, they are what makes the
  sender's view coherent:
  - a resend during a run answers `409`, which every sender except GitHub retries (A1);
  - a resend after the commit answers the `200` replay;
  - neither ever produces a second run.

  The guide's triage table (A-dx-9) states exactly those three outcomes.
- **A-security-4 "accepts, never releases".** I agree. The owner will then see a `500` in the sender
  dashboard for work that did happen, so the audit reason `worker-integrity` gets a triage row that
  says exactly that.
- **A-security-7.** I object, for the reason given in the response to the Engineer above. I weigh it
  lightly, since quota internals are outside my lens.
- **A-security-10.** I approve. My A-dx-12 supplies its copy, now with the house `fatal:` prefix.
- **A question for M8, not an amendment.** NOT_ALLOWED_DETAIL is deliberately uniform so that "a
  deployer cannot learn which names the server reads identity from" (975-t3 http_verb/mod.rs:108-110).
  - Suppose discovery publishes the *effective* ceiling, which my A-dx-6c pointer assumes. A default
    name missing from it then reveals the identity header without any refusal at all.
  - I think the leak is minor, since proxy header names are rarely secret, but it is the Security
    Expert's call. If it matters, the fix belongs in discovery, not in the detail.

**On the changed facts**

- **Fact 2, the `//` open redirect.** I endorse the facilitator's clause. T4a's detail, "Location
  resolves to a network-path reference (its dot segments leave a leading //)" (commit 84b63cca),
  names the cause in words an author can act on. Under the sticky refusal the served `500` repeats
  it.
- **Fact 3.** T3's line now names the variable, and I credit that. It still logs at `info`
  (`parse_ceiling`, 975-t3 mod.rs:141-151), and the D1 no-mount line is `info` too (:279-284).
  - *For `info`:* the drop follows from the operator's own configuration, and warning about
    intended behaviour breeds alert fatigue.
  - *Against:* the operator set an identity header for authentication, not to change which webhook
    headers verbs may declare. The consequence lands somewhere else, later, as a `501` to a verb
    author.
  - The house warns even on a deliberate `*` (origin/main lib.rs:1638, "RESTACT_ALLOWED_HOSTS=*
    turns the Host check off").
  - I keep `warning:`.
- **Fact 6, A1 and A2.** These create a trap the guide must name. GitHub's Redeliver keeps
  `X-GitHub-Delivery`, and research infers it keeps the MAC too.
  - Redelivering an *accepted* delivery within 72 hours therefore answers the `200` replay, and the
    verb does not run.
  - An owner who fixes a bug and clicks Redeliver sees green and gets nothing.
  - What helps: the delivery log shows response headers, so `Restact-Webhook-Replay: 1` is visible
    there. The remedy is to reprocess from a stored work item. Added to A-dx-9 and A-dx-13.
- **Adjacent fact 8.** GitHub sets no minimum secret length, so a short secret is a first-contact
  failure. `secret-too-short` already exists at deploy (draft :720), but its detail needs to say what
  to do next. Added as A-dx-6(f).

## Stance changes

1. **M2: from "MAY, with a good detail" to "a fixed v1 refusal".** The REST:ACT Expert's F4 persuaded
   me: host-dependent refusals with no discovery signal are the worst kind of legibility hole, and
   the fixed rule reuses `invalid-call-graph` and the "functions cannot call actions" rule authors
   already know.
2. **M4: from approve to approve-with-conditions (A-merge-isolation).** Research B4 shows that nothing
   pins the record across the worker IPC, and that claim to commit takes about 90 s + ε against a
   90 s lapse. The user sees a `500`, with writes that persisted and a released claim. The sender
   retries and the work runs twice, which is the most confusing outcome possible.
3. **M1: from approve to approve-with-conditions (A-restact-9, A-architect-8).** Research B3 makes the
   curated set free for authors, and discovery must not print labels that no host emits.
4. **The `handle` envelope.** Strict keys instead of my lenient return rules (A-ai-8, research C2),
   and a returned member replaces a setter's value rather than tripping the sticky refusal (draft
   :289).
5. **CLI provenance.** A-ai-1's three-part test replaces "not problem+json" (research B1).
6. **Bridge results.** A new requirement, A-dx-14: status and `Location` reach the model in every
   client in research C1's table.
7. **Cut order.** My Phase 1 order was "the webhook token first". It becomes:
   - defer T14;
   - cut `llm=allow` on verify-gated verbs (the AI Expert);
   - then the webhook token, only once A-merge-requires has merged (the Architect).
   - T23's HTTP half and T27's PR 5 half are never cut. Here I oppose the Architect's cut of T23.
8. **A-architect-7.** I now support naming the variable in the served `guard-full` detail, because
   only a verified sender reaches it.
9. **The D7 workaround.** It no longer recommends "publish an event for a subscription" (A-ai-13's
   min-gap loss, research B5's billing). It recommends a work item drained by an owner-registered
   schedule.
10. **Self-correction.** A-dx-12's boot line uses `fatal:`, the house prefix for a refusal
    (origin/main lib.rs:488, :589), not `error:`.

## Amendment revisions

**Merged amendments, with exact text**

1. **A-merge-handle (D16, T12, T13). Replaces A-dx-3 and A-ai-8.**
   - In frame mode `0x03` the runner calls `handle(input)` when the script defines it, and applies
     its return as the response. Otherwise it calls `invoke(input)`, whose return keeps today's
     meaning, the body, in both modes. Mode `0x01` never looks for `handle`.
   - `handle` returns an object whose keys are a subset of `status`, `headers` and `body`.
     - Any other key is `500 invalid-verb-response` with the detail "handle returned 'statusCode';
       its keys are status, headers, body".
     - A non-object return gets "handle returned a <type>; return {status, headers, body}".
   - `body` follows `invoke`'s return rules.
   - `headers` names match case-insensitively. `content-type` goes to `set-content-type` and every
     other name to `set-header`, so the setter rules and the sticky refusal apply unchanged.
   - The members are applied through the setters after `handle` returns. A member therefore replaces
     what a setter call made during `handle` set (draft :289), and an absent member leaves that value
     in force.
   - Tests pin that a top-level `const response = …` or `let request = …` shadows the global without
     error in both modes, and the same for the Python equivalents.
   - A setter or `request.header` call in a mode-`0x01` frame is refused with "response.setStatus is
     available only to a verb deployed with http=true", naming the actual call.
   - The JS and Python authoring guides, `restact.d.ts` and `restact.pyi` say that under `http=true`
     a function named `handle` is the entry point, and show its return.
   - T12 and T13 add one cell per rule.
2. **A-merge-cli (new plan task T27, which A-ai-7 calls T23a). Replaces A-dx-1, A-engineer-8 and
   A-ai-7.** Owner: host-engineer. About 90 turns in two dispatches, after T3 and T20.
   - **PR 5, deploy.** `restact deploy` gains flags for `http`, `request_headers`, `http_produces` and
     `redirects`, spelled in the form `docs/cli.md` already uses for list parameters.
     - `RunsAsArg` gains `Caller`, so `--runs-as caller|owner` sends what it names
       (cli/src/commands.rs:46-51, :443-446).
     - Each HTTP flag is refused locally, naming the feature, when discovery lacks
       `verb-http-handler`. This is the same gate as A-ai-5(e).
     - Human-mode deploy prints each of the host's `warnings` to stderr with the prefix `warning: `.
   - **PR 5, call.** `restact call` decides provenance by A-ai-1's three-part test: an HTTP verb, a
     status in its kind's baseline at 400 or more, and a content type in its `produces`.
     - Such an answer is the verb's own. It is printed as-is, after a stderr lead "the verb answered
       <status>", and exits 1. Everything else keeps today's exit mapping (cli/src/exit.rs,
       cli/src/problem.rs).
     - For an HTTP verb, a `201`, `302` or `303` that carries `Location` exits 0 and prints
       `Location: <value>` to stderr. `--json` output includes `status` and `location`.
     - `Restact-Webhook-Replay: 1` prints "replayed: the verb did not run".
     - `restact call` gains a repeatable `--header NAME:VALUE`, limited to the names discovery
       declares for the verb. Any other name is refused locally with the declared list.
   - **PR 6.** `--verify <scheme>` and `--verify-secret <ref>`, gated on `webhook-verification`.
     `--llm allow|deny` is added only if the v1 `llm=allow` cut is not taken.
   - **Tests and docs.** `scripts/cli-test.sh` cells for each, `docs/cli.md`, plugin cheat-sheet rows
     that teach the CLI path rather than curl, and the `restact-pins.env` bump at the release ritual.
3. **A-merge-isolation (D13, D21, T8, Residual risk). Replaces A-architect-2, A-restact-1,
   A-engineer-3 and A-security-4, and carries A-security-5.**
   - **The pin.** `WireRequest` carries what the parent resolved: the deployment's content hash and a
     digest of its `HttpDecl`, `verify` included.
   - **A mismatch.** The worker compares this with its own record before running. On a mismatch it
     runs nothing and answers `503 unavailable` with "the verb was redeployed while this request was
     starting; retry", and the parent releases any replay or idempotency claim.
   - **Validation before commit.** The worker validates the response against the pinned declaration
     before it commits, so it commits on the verdict the parent will serve.
   - **The parent's re-validation.** The parent still re-validates. A breach it finds after the worker
     returns is audited as `worker-integrity` and answers `500`. It accepts the claim and never
     releases it, because the writes are durable.
   - **D13 states** that under isolation the worker's host code performs the commit, the entry gate
     and the off-switch check, and that the parent's re-validation guards the response edge. The
     parent never takes the cost account or the verified mark from `WireResponse`.
   - **D21 states** that claim, accept and release run only in the parent. The Fs guard file's load,
     compaction and `.tmp` cleanup run only when the parent's `SharedState` is constructed, never in
     `FsStore::open`. A test pins that a worker open leaves the file untouched.
   - **The switches** reach the worker as an explicit hand-over, never by re-parsing the environment.
   - **T8 cells:**
     - a redeploy between the parent's lookup and the worker's start answers `503`, persists no
       write and releases the claim;
     - a narrowing redeploy never yields persisted writes together with a `500`;
     - a setter refusal's served detail is identical on both backends.
   - **Residual risk** adds A-security-5's sentence ("Process isolation is not a privilege
     boundary…"). The follow-up issue A-security-5 lists is filed.
4. **A-merge-lapse (D21 Lapse, T17). Replaces A-security-2 and A-restact-4, and the migration number
   in A-engineer-4(c).**
   - **Mem and Fs.** A pending claim never lapses. Its holder is in-process, its guard releases it on
     any outcome that does not commit (a panic included), and a restart clears pending claims under
     the data-directory lock.
   - **The special case goes.** The disabled-timeout special case is removed.
   - **PostgreSQL.** The `webhook_replay` row gains `lapse_at`.
     - At claim time it is set to the database's `now()` plus the request timeout plus a commit
       margin.
     - When execution starts, the holder stamps it again: `now()` plus max(maximum wall time, worker
       kill timeout) plus the commit margin.
     - A node decides whether a claim has lapsed by comparing the database's `now()` with `lapse_at`,
       never with its own configuration.
   - **Tests.**
     - A PostgreSQL leg with two nodes configured with different timeouts.
     - With small timeouts configured, a delivery whose execution outlives the old claim-time lapse
       (research B4) is not run twice: a resend during it answers `409`.
   - **The migration** takes the next number free of open branches at dispatch (0018 on 2026-11-10,
     research B6), never a number below one already applied.
5. **A-merge-requires (D3, D4, T3, T7a, PR 2). Replaces A-architect-1, A-engineer-5 and
   A-restact-11.**
   - **The stamp.** On every deploy, replace, profile write and rollback, the host derives the
     record's `requires`: `verb-http-handler` whenever `http` is present, and `webhook-verification`
     whenever `http.verify` is.
     - The tokens are recomputed from the record's shape and a deployer cannot remove them.
     - A deployer-supplied `requires` is merged with them.
     - The record view and the docs say the server adds them.
   - **PR 2.** `HttpDecl.verify` (scheme, reference, `accepted_by`) enters the record in PR 2.
   - **The run-time refusal** for an off or unknown token is the existing `invoke_core` and worker
     check (#1159), with its existing detail "this server does not advertise the feature '<token>'
     that this verb requires". T7a keeps only the discovery and OpenAPI hiding, keyed on the same
     predicate.
   - **T7a's test.** A stored record JSON carrying `http.verify`, loaded by a build with webhook
     verification off, answers `501` with that detail at every entry: the `:verb` route, the MCP
     facet and accessor dispatch.
   - **Landing.** It lands in PR 2 whether or not the fallback is invoked. The scope fallback can be
     invoked only after it has merged.
6. **A-merge-idem (D14, D19, T21). Replaces A-architect-6, A-restact-5 and A-security-6.**
   - A verify-gated route ignores `Idempotency-Key`; the replay guard is its deduplication.
   - A verified delivery carries no delegation actor, no sub-token scope and no `Idempotency-Key`.
     The swap to `anonymous`, and the removal of those three, come before idempotency handling.
   - There is a test for each, and no idempotency record is written for a delivery.
   - PR #90 gets A-restact-5's sentence.
   - T25 adds one line: "`Idempotency-Key` is ignored on a verify-gated route; the delivery's own
     identity deduplicates it."
7. **A-merge-cas (D9, Consequences, T6, T25). Replaces A-architect-3, A-engineer-1 and A-restact-2.**
   - **The refusal.** An HTTP frame is atomic at every consistency level. `set-at-if` in it, or in any
     frame beneath it, therefore fails without writing, as `unsupported-consistency`, with the detail
     "set-at-if is not available in an HTTP verb's call tree: its writes commit together when the
     root returns". D9 names `remove-at` beside `set-at`.
   - `object-cas` stays advertised.
   - **At deploy.** A deployment with `http=true` whose `requires` names `object-cas` is refused
     `400 invalid-input`, naming both.
   - **Tests.** T6 cells in Wasm, JS and Python, on both backends, at `eventual` and `atomic`.
   - **The once-per-event pattern (T25).**
     - The receiver writes a work item keyed by the delivery's signed identifier, with a plain
       `set-at`, which a repeat overwrites with the same content.
     - An owner-registered schedule claims each item with `set-at-if`, outside any HTTP frame.
   - PR #90 gets the sentence of A-restact-2 and the Architect's item 15.
8. **A-merge-rate (D21 Capacity, T17, T25, docs/configuration.md). Replaces A-architect-7 and the
   capacity half of A-security-9.** It uses A-dx-11's names, or the ADR's if A-dx-11 fails.
   - **The rates.** D21 and the configuration rows state the sustained rate the defaults allow for
     `github`: 65536 identities over 72 h is about 910 an hour, or 15 a minute.
     - Research A3's busiest sampled org peaked at 545 an hour.
     - One GitHub account at its content-creation limit of 80 a minute (A4) could fill an owner's cap
       in about 14 hours.
   - **A full guard.** A full owner cap refuses every one of that owner's verify-gated routes.
   - **On a public repository,** a `github` receiver gets its own owner principal.
   - **The gauge.** A per-owner fill gauge, and an audit warning at 80% of the owner cap naming the
     owner tag and the variable.
   - **The served detail.** The `guard-full` `503` detail names the scope and its variable:
     - "the replay guard for this route's owner is full; the server operator can raise
       RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER";
     - or "this server's replay guard is full; the server operator can raise
       RESTACT_WEBHOOK_MAX_REPLAY_IDS".

     It is reachable only after a passing MAC.
9. **A-merge-cuts (plan §0, §5). Replaces the cut list in my F14. A-architect-9, A-ai-18 and
   A-engineer-6(e) stand beside it.**
   - **Defer before cutting.** T14 leaves T16's dependencies and lands when it is ready. Meanwhile
     T24 shows Rust authors the cargo-component world.
   - **Cut 1.** `llm=allow` on verify-gated verbs. The deploy refusal names the work-item-plus-schedule
     pattern.
   - **Cut 2.** The `webhook-verification` token, through D2's fallback.
     - It can be invoked only after A-merge-requires has merged, at A-engineer-6(e)'s trigger.
     - It ships with A-dx-12's release note and configuration row.
   - **Never cut:**
     - T7a, T8, T10 and T26;
     - A-merge-isolation, A-merge-requires and A-merge-handle;
     - T23's HTTP half and T27's PR 5 half;
     - T24, and T25 together with its token.

**My own amendments**

10. **A-dx-1: withdrawn**, into A-merge-cli.
11. **A-dx-2: revised to two bullets.**
    - The `deploy_verb` description names the F5 rule: "clearing verify on a verb that runs as its
      owner also needs runs_as".
    - Forwarded host warnings stay in the structured `warnings` key (forge.rs:841-843) as well as in
      A-ai-5(c)'s text blocks.

    The `runs_as` widening and warnings forwarding are withdrawn, since A-ai-5(a) and (c) cover them.
12. **A-dx-3: withdrawn**, into A-merge-handle.
13. **A-dx-4: revised text.** It keeps T3's wording, which already names the variable:
    `warning: 'webhook-id' leaves the default request-header ceiling: RESTACT_TRUSTED_IDENTITY_HEADER names it as a header the server reads identity from; a deployment that declares it is refused, and a stored verb that declares it answers 501`.
    - The D1 no-mount line becomes `warning: RESTACT_WEBHOOK_VERIFICATION is on but no secrets mount is configured, so webhook verification is not offered`.
    - The per-stored-verb `501` line and the effective-ceiling `info` line are unchanged from Phase 1.
14. **A-dx-5: unchanged, plus one variant.** Under T26's gate, a dependent webhook variable gets
    `warning: <VAR> has no effect: webhook verification is not in this release`. The gap still
    stands: `config_from_values` returns before it parses the dependent lists when handlers are off.
15. **A-dx-6: revised.**
    - **(d)** now reads: "an HTTP verb may call only functions in this version; '<callee>' is an
      action. To start work, write an object that an owner-registered schedule drains or a lifecycle
      hook reacts to". The code is `400 invalid-call-graph` at deploy, and the same at run time
      (M2).
    - **(f), new: the `secret-too-short` detail.** "the secret is shorter than the 16 bytes webhook
      verification needs; generate a longer one at the sender (GitHub accepts any length; `openssl
      rand -hex 32` gives 64 characters) and write it to the reference again". The length is not
      printed.
    - **(g), new: the F5 detail wording, in scope.** "verify=none removes the signature check from a
      verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm
      that, or runs_as=caller to run it as each caller".
    - **(a), (b), (c) and (e)** are unchanged. (e) is also carried by A-merge-handle and
      A-merge-isolation.
16. **A-dx-7: revised.** It absorbs A-ai-15's last bullet. The detail says whether `verifiers` was
    malformed or parsed without the entry, and prints the exact expected entry
    `{"route":"…","owner":"…"}`. This is at deploy only, after `read` has passed.
17. **A-dx-8: unchanged.**
18. **A-dx-9: revised.** It adds these to T25's acceptance list:
    - **GitHub's Redeliver.** Redelivering an accepted delivery within 72 h is a `200` replay, and
      the verb does not run. Look for `Restact-Webhook-Replay: 1` in the delivery log's response
      headers. Reprocess from the stored work item instead.
    - **The sender's view of a resend:** `409` during a run, the `200` replay after a commit, and a
      new run after a release.
    - **The signing recipes** follow research A8's tools: Stripe CLI `listen`, the Standard Webhooks
      `sign`, `svix signature`, and GitHub's published HMAC test vector as a docs-tested cell.
    - **Answer 2xx for ignored events** (A-security-9, A-ai-12), with its trade-off: it holds a guard
      slot, but it cannot be replayed into spend.
    - **Incident guidance:** revoke through `verifiers` or `read` first, then rotate (A-security-8).
    - **Rotation per sender (A6).** GitHub holds one secret, so its rotation has a gap and the recipe
      says so. Stripe and Svix overlap for 24 h.
    - **A-engineer-10's four items.**
    - **Triage rows** for `worker-integrity` and `key-too-short`.
19. **A-dx-10: unchanged.**
20. **A-dx-11: unchanged.**
    - *For the ADR's names:* they are shorter, and five colleagues accepted them.
    - *Against:* `REPLAY_MAX` reads as "the most replays allowed", which is the opposite of what it
      caps.
    - Every sibling puts `MAX_` before the noun: `RESTACT_MAX_WASM_INFLIGHT`,
      `RESTACT_MAX_BLOB_BYTES`, and this feature's own `RESTACT_WEBHOOK_MAX_BODY_BYTES`.
    - There are no deployments, so the rename costs nothing now and is permanent later.
21. **A-dx-12: revised prefix.**
    `fatal: RESTACT_WEBHOOK_VERIFICATION=on, but webhook verification is not finished in this release; unset the variable or set it to off`.
    The rest is unchanged.
22. **A-dx-13: one item added.** A post-release issue for an owner-only way to reprocess an accepted
    delivery identity, such as a `forget` on the owner's own claim. The A-ai-14 discovery settings
    hash also goes on that list.
23. **A-dx-14, new (D15 Channel reach, T23). Status and `Location` reach the model in every client.**
    - **No `outputSchema`.** For an HTTP verb that can answer anything other than a 200 object (an
      action, or any verb whose `redirects` is not `none`), the bridge advertises no `outputSchema`.
      The verb's output schema goes in the tool description.
    - **The result shape.**
      - For such a tool, a `200` object body keeps today's shape (cli/src/mcp/tools.rs:1355-1363).
      - Any other status, a `Location`, or an empty body gives a result whose `structuredContent` is
        `{"status", "location"?, "contentType", "body"?}`. This is the shape `redirect_success`
        already uses (tools.rs:1367-1388).
      - It also gets a first text item that begins with the status line, for Cursor.
    - **Tests.** T23 adds one m13 cell per shape.
    - **The condition** is the outcome, not the mechanism. In each of research C1's five clients the
      model sees the status and `Location`, and no result is one a strict client rejects
      (tools.rs:1414-1416). The AI Expert may substitute an advertised envelope `outputSchema` that
      meets it.

## Final votes

**Motions**

- M1: approve-with-conditions: A-restact-9, A-architect-8
- M2: approve-with-conditions: A-restact-7, A-dx-6
- M3: approve-with-conditions: A-merge-handle, A-merge-cas, A-merge-idem, A-restact-3, A-ai-1, A-dx-14
- M4: approve-with-conditions: A-merge-isolation
- M5: approve-with-conditions: A-merge-cli, A-dx-2, A-dx-7, A-dx-8, A-ai-4, A-ai-5, A-ai-10, A-engineer-2, A-architect-5, A-ai-9 (or the v1 `llm=allow` cut in A-merge-cuts)
- M6: approve-with-conditions: A-security-1, A-merge-lapse, A-security-3, A-engineer-4, A-merge-rate, A-dx-9
- M7: approve
- M8: approve-with-conditions: A-dx-4, A-dx-6 (the facilitator's `//` clause is endorsed and assumed)
- M9: approve-with-conditions: A-merge-requires, A-dx-5, A-dx-12, A-security-10
- M10: approve-with-conditions: A-merge-cli, A-merge-cuts, A-engineer-6, A-engineer-7, A-ai-16, A-ai-18
- M11: approve-with-conditions: A-dx-11
- M-final: approve-with-conditions:
  - before `verb-http-handler` switches on: A-merge-requires, A-merge-isolation, A-merge-handle, A-merge-cli (its PR 5 half), A-dx-4, A-dx-5, A-dx-14 and A-ai-4;
  - before `webhook-verification` switches on: A-security-1, A-merge-lapse, A-merge-idem, A-merge-rate, A-dx-6, A-dx-7, A-dx-9, A-dx-10, A-dx-11 and A-dx-12, or each recorded as an issue with a rationale.

**Merged and new amendments**

- A-merge-handle: approve
- A-merge-cli: approve
- A-merge-isolation: approve
- A-merge-lapse: approve
- A-merge-requires: approve
- A-merge-idem: approve
- A-merge-cas: approve
- A-merge-rate: approve
- A-merge-cuts: approve
- A-dx-14: approve

**Architect**

- A-architect-1: approve (folded into A-merge-requires)
- A-architect-2: approve (folded into A-merge-isolation, which uses `503` for the race)
- A-architect-3: approve (folded into A-merge-cas)
- A-architect-4: approve (weighed lightly; internal seam)
- A-architect-5: approve (prefer registrant billing, stated with A-ai-13's pattern)
- A-architect-6: approve (folded into A-merge-idem)
- A-architect-7: approve (folded into A-merge-rate)
- A-architect-8: approve (either branch; leaning curated, per B3)
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve

**Engineer**

- A-engineer-1: approve (folded into A-merge-cas, with the schedule pattern replacing the subscriber)
- A-engineer-2: approve
- A-engineer-3: approve (folded into A-merge-isolation)
- A-engineer-4: approve (part (c) as corrected in A-merge-lapse)
- A-engineer-5: approve (folded into A-merge-requires)
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve (folded into A-merge-cli)
- A-engineer-9: approve
- A-engineer-10: approve

**REST:ACT Expert**

- A-restact-1: approve (folded into A-merge-isolation)
- A-restact-2: approve (folded into A-merge-cas)
- A-restact-3: approve
- A-restact-4: approve (folded into A-merge-lapse)
- A-restact-5: approve (folded into A-merge-idem)
- A-restact-6: approve (weighed lightly)
- A-restact-7: approve
- A-restact-8: approve
- A-restact-9: approve
- A-restact-10: approve
- A-restact-11: approve (folded into A-merge-requires)
- A-restact-12: approve (weighed lightly)
- A-restact-13: approve
- A-restact-14: approve

**Security Expert**

- A-security-1: approve
- A-security-2: approve (folded into A-merge-lapse)
- A-security-3: approve
- A-security-4: approve (folded into A-merge-isolation)
- A-security-5: approve (carried by A-merge-isolation)
- A-security-6: approve (folded into A-merge-idem)
- A-security-7: object (a storage debit to an account that no request names can never be credited; prefer A-engineer-2's residual; weighed lightly)
- A-security-8: approve
- A-security-9: approve (its capacity half folded into A-merge-rate, its guide half into A-dx-9)
- A-security-10: approve
- A-security-11: approve
- A-security-12: approve
- A-security-13: approve (weighed lightly; standard change routes to a maintainer)

**AI Expert**

- A-ai-1: approve (with the m13 cell moved to a non-problem answer per B1)
- A-ai-2: approve (with A-dx-14, so the status line survives C1)
- A-ai-3: approve (on A-dx-14's reading, which removes the conflict with tools.rs:1414-1416)
- A-ai-4: approve
- A-ai-5: approve (keep the structured `warnings` key)
- A-ai-6: approve
- A-ai-7: approve (folded into A-merge-cli)
- A-ai-8: approve (folded into A-merge-handle)
- A-ai-9: approve (prefer its alternative, the v1 `llm=allow` cut)
- A-ai-10: approve
- A-ai-11: approve
- A-ai-12: approve
- A-ai-13: approve
- A-ai-14: approve
- A-ai-15: approve (its `secret-not-bound` bullet merged into A-dx-7)
- A-ai-16: approve
- A-ai-17: approve
- A-ai-18: approve

**Developer Experience Expert (as revised)**

- A-dx-1: approve (withdrawn into A-merge-cli)
- A-dx-2: approve
- A-dx-3: approve (withdrawn into A-merge-handle)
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
- A-dx-14: approve
