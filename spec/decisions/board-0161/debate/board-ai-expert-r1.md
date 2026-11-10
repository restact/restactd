# AI Expert: debate round 1

Scope of this lens: what an agent sees and can do each turn through the facet, the `restact mcp`
bridge and the plugins; model spend from deliveries; and what the guides teach agents to build. I
weigh the WIT shape (M1), the key cache (M7) and the names (M11) lightly and say so where I vote.

## Responses

### Facts that changed after Phase 1, and the research

- **C1 overturns my own A-ai-2, and the plan's T23 answer to #1157.** In the source of three clients
  (Claude Code 2.1.322, Codex, VS Code), result `_meta` never reaches the model, and when
  `structuredContent` is present the `content` text is dropped (research-memo-C.md:28-43). Cursor
  passes only `content`. Two consequences:
  - The ADR's Channel reach (ADR:575-578) and T23 (975-plan.md, T23 scope bullets 3 and 4) carry a
    redirect's status and `Location` in `_meta` only. The m13 cell "a real granted `303` ...
    validating" would pass while no model in those three clients ever sees the `Location`. That is
    worse than today: `redirect_success` (`cli/src/mcp/tools.rs`) puts `{status, location}` in
    `structuredContent`, which those clients do pass on.
  - My Phase-1 A-ai-2 (a lead text item beside a body-only `structuredContent`) is invisible in the
    same three clients. I withdraw that form. The revised rule is below (A-ai-2r).
- **The MCP output-schema MUST also overturns my A-ai-3.** 2026-07-28 says a server that declares
  an `outputSchema` MUST provide conforming structured results (research-memo-C.md:52-54). A 204
  with no `structuredContent` under a declared schema, which A-ai-3 proposed, breaks that. A-ai-2r's
  envelope fixes both problems.
- **ADR-0137 D8 is accepted and says "`structuredContent` stays the body"**
  (`spec/decisions/0137-verb-schemas.md:239-262`, with Nathan's 2026-11-02 ruling on `isError`). The
  plan's `_meta` move exists to honour it. Any fix that reaches the model changes D8 for HTTP verbs.
  So A-ai-2r's bridge half is a recommendation that ADR-0161 amend ADR-0137 D8, which a maintainer
  rules on when accepting ADR-0161. It is not something the board can enact.
- **The facet's shape is draft text** (`draft-byrd-restact-http-verbs-00.md:603-612`): a status below
  400 puts the body in `structuredContent` and the status in `_meta` only. The wire is fixed by the
  draft, so for the facet I ask only for the residual to be stated (a condition) and send the shape
  change to PR #90 (a recommendation).
- **A1/A2 change the receiver pattern I proposed.**
  - Senders time out at 3 s (Slack), 5 s (Shopify), 10 s (GitHub) and 30 s (Svix).
  - Stripe, Standard Webhooks and Svix re-sign every attempt, so every retry is a new identity to
    the D21 guard.
  - Stripe and Svix count a 3xx as a failure.

  A receiver that does slow work in-line therefore times out, is retried under a fresh signature,
  passes the guard and does the work again.
- **Hooks are synchronous; subscriptions drop work.**
  - Lifecycle hooks fire on an in-verb `set-at` and run synchronously
    (`docs/configuration.md:213`, ADR-0039:31). So "write an object for a lifecycle hook" does not
    move work out of the sender's timeout.
  - A subscription firing inside `RESTACT_SUB_MIN_GAP_MS` is dropped and delivery is live-only
    (ADR-0045). A burst of ten deliveries in one second therefore yields one firing.
  - Schedules are single-fire cluster-wide, with at most one firing in flight per owner
    (ADR-0045 amendment, :115-127). A schedule drain is serial without any compare-and-swap.

  This is the basis of A-merge-receiver-guide.
- **B1 updates A-ai-1's evidence, not its rule.** The `/v1` 413 is now problem+json. Other answers
  remain that a verb did not write but that are not problem+json:
  - axum's Path 400 (text/plain);
  - hyper's bodiless 400, 414 and 431;
  - rmcp's plain `/mcp` errors;
  - embedder panic 500s;
  - a proxy's 502, 503 or 504 page.

  The three-part provenance test still separates these from a verb's own answer, except an axum
  text/plain 400 against a verb that declares text/plain. That case is an accepted residual (A-ai-1r).

### M1: WIT shape
- **Architect A-architect-8 and REST:ACT A-restact-9 (F10). Stance change.**
  - *For ten worlds:* discovery's world name stays a function of the imports (plan item 1, option A).
  - *Against:*
    - B3 shows unused imports are pruned from the component, so the label carries no linking fact.
    - REST:ACT F10 shows discovery already drops the label for `llm`.
    - An agent learns "base world, plus `request` and `response` in `interfaces`" as one fact, and
      the same fact covers `llm` and every later typed interface.
    - Ten more names double T24's worlds table, a table agents copy from.
  - *Verdict:* I now condition M1 on both amendments. A-architect-8 has its own fallback (record
    that no further world family lands before #1302), so both are satisfiable together.
  - The WIT text is a standard change for a maintainer. I weigh this moderately.
- **A-restact-8 vs A-architect-9: compatible.** T1 develops on a branch now (architect). Its merge
  to main waits for item 1 and the go decision on switching `verb-http-handler` on (restact). I
  approve both.

### M2: D7
- **REST:ACT A-restact-7 item 1 (a fixed v1 refusal, not a MAY).** I prefer it.
  - A cheat-sheet can teach one rule.
  - Under a MAY an agent cannot tell from discovery whether an action call will be refused, unless
    `service.httpVerbs` says so.
  - Not a condition of mine.
- **DX A-dx-6(d).** I support the detail text with one change. Its workaround should lead with
  "write a work item that a schedule drains", for the reasons above: hooks are synchronous and
  subscriptions drop work. The text is in A-merge-receiver-guide.

### M3: execution model
- **`set-at-if` (Architect A-architect-3, Engineer A-engineer-1, REST:ACT A-restact-2).** I propose
  A-merge-cas.
  - Engineer N1's MAY, for: other servers may be able to join a CAS to a buffered frame.
  - Against: an agent that writes a CAS dedupe into a receiver would get a silent race on one server
    and a refusal on another.
  - Architect item 15's form satisfies both: a server MUST refuse unless the CAS commits atomically
    with the frame.
  - `object-cas` stays advertised, because non-HTTP frames keep it at `conditional`. Only
    `atomic-invocation` withdraws it (`docs/configuration.md:210`).
  - I disagree with A-engineer-1's guide sentence (a subscriber-dedupe pattern). Subscriptions drop
    firings inside the min-gap, so I replace it with the schedule drain.
- **Idempotency-Key (Architect A-architect-6, REST:ACT A-restact-5, Security A-security-6).** One
  outcome in three wordings. I propose A-merge-idem-key with Security's ordering: drop the actor,
  the sub-token and the key before idempotency handling.
  - The agent angle: clients and SDKs add `Idempotency-Key` to POSTs by habit. An unsigned header
    must never change what a signed delivery does.
- **The D16 envelope (DX A-dx-3 and my A-ai-8).** C2 confirms that model priors are `statusCode`
  (AWS) and `new Response(...)` (web), and that a wrong key silently gives 200 on those platforms
  (research-memo-C.md, C2).
  - Strict keys turn the most likely model mistake into a named error.
  - DX and I differ on one point: a non-object return. I adopt DX's rule (it is the body, as for
    `invoke`) and keep strict keys on an object return.
  - Merged as A-merge-handle.
- **REST:ACT A-restact-3** (the ADR-0158 floor for buffered events): approve.
- **Architect A-architect-4** (one root carrier): approve, weighed lightly.
- **The provenance and channel conditions:** A-ai-1r and A-ai-2r, below.

### M4: isolation
- **Architect A-architect-2, REST:ACT A-restact-1, Engineer A-engineer-3, Security A-security-4.**
  One amendment satisfies me: A-merge-isolation.
  - My stake is provenance. The bridge trusts that a body which is not problem+json came from the
    verb, and that trust rests on the parent re-validating the worker's response.
  - The cell I asked for in A-ai-11 (a worker that sets `application/problem+json` gets `500`)
    moves into the merge.
- **Security A-security-5** (the worker is not a privilege boundary; B8): approve, kept separate.
  It is a residual statement and a follow-up issue, not a mechanism.

### M5: webhook account, D22, F5
- **Model spend from a verified delivery (my A-ai-9 vs REST:ACT A-restact-14). Stance change: I now
  require that v1 refuse `llm=allow` on a verify-gated verb.**
  - *For allowing it:*
    - A model-backed receiver (triaging issues, summarizing PRs) is the obvious agent use case.
    - ADR-0095's budget ceilings are the owner's veto (`0095:272-281`, `:327`).
    - A refusal is a feature cut.
  - *Against:*
    1. Sender timeouts of 3 to 10 s against synchronous completion latency. Calling it "often
       longer" is my opinion, not a measurement.
    2. Re-signed retries (A2) pass the guard, so every retry pays for the model again.
    3. No race-free dedupe exists inside an HTTP frame (A-merge-cas).
    4. The spend owner is contested (A-restact-14, my A-ai-9).
    5. Under `RESTACT_ISOLATION=process`, `llm` is refused in the worker (`0095:500`). Every
       delivery then answers 503, and every sender retries a 503 (A1).
  - *Verdict:* refuse it.
    - Grants attenuate down a composition tree (`0095:70`), so refusing at the root closes every
      callee too.
    - The schedule drain gives the same capability. Its rate is the owner's, and its spend is
      billed and vetoed under the owner's budget.
    - This is conformant: the draft obliges no server to grant `llm` (`draft :743-746`).
    - It moots my A-ai-9 call-time rule and A-ai-11's warning.
- **REST:ACT A-restact-14** still stands for fuel and calls. Draft :1004 and :1022 say "the account
  bounds that spend", but D20 leaves it unbounded when no quota is configured (ADR D20 Limits). I
  approve either branch.
- **Reaction billing (Architect A-architect-5, my A-ai-13; B5).**
  - *For billing the webhook account (architect):*
    - A third-party flood (A4: anyone can install a public App; 80 creations a minute) would drain
      a sub-account, not the owner's interactive quota.
    - On re-reading D20, the webhook account is the owner's own sub-account
      (`"\u{1}webhook\u{1}"` plus the owner's subject). So this is arguably still "that owner's
      quota" (events draft :155-157).
    - I withdraw my Phase-1 claim that it conflicts with the standard. It is a reading for the
      maintainer.
  - *Against:*
    - It needs provenance plumbing through hook dispatch, through the worker hand-back
      (ADR-0045:105-106) and through the event bus for subscriptions. That is new mechanism on
      the critical path.
    - It does not bound the spend my lens cares about: D20's account caps fuel and calls only,
      and `llm` rows go to the connector budget under the runs-as principal (`0095:327`).
  - *Verdict:* in v1 the registrant's own account pays, as events :155-157 most directly reads. The
    residual is stated, and the guide keeps model work off hook paths. This is
    A-merge-reaction-billing. It satisfies A-architect-5's "decide and state", so I approve that
    amendment.
- **Storage (Engineer A-engineer-2 vs Security A-security-7).** I side with Engineer and weigh it
  lightly.
  - A delivery's writes create objects owned by `anonymous` (D19). Debiting their bytes to the
    webhook account, while ownership and later deletes stay with `anonymous`, splits one ledger
    across two keys.
  - That is my reading of the ledger at `wasm_exec.rs:2603-2617`, the lines Security cites; I did
    not trace it further.
  - Engineer's "levels stay; state the residual" is the honest v1 position.
- **The CLI task (DX A-dx-1, Engineer A-engineer-8, my A-ai-7).** One task: A-merge-cli.
- **DX A-dx-2 and Security A-security-11:** approve. A warning helps an agent only if the bridge
  surfaces it where the model can read it (A-ai-5r(c)).

### M6: replay guard
- **Security A-security-1:** approve. It is #1306's structure: the claim's fate belongs to the
  execution, not to the request future (B7).
- **The lapse (Security A-security-2, REST:ACT A-restact-4; B4).** They are compatible: a lease
  column on PostgreSQL, stamped by the holder when execution starts. Merged as A-merge-lapse.
- **Security A-security-9's F14 line. Concession.** "Answer 2xx", not my "below 400": Stripe and
  Svix retry a 3xx (A1). A-ai-12 is revised, and draft :1004-1005 needs the same fix (PR #90).
- **DX A-dx-9:** approve. The receiver bullets ("the respond-fast pattern under D7", "answer below
  400") are replaced by A-merge-receiver-guide.
- **Architect A-architect-7, Engineer A-engineer-4, Security A-security-3:** approve.

### M8: response rules
- **DX A-dx-4 (`warning:`):** approve. Agents operating a host read the log at its default filter,
  and an `info` line about a dropped default is easy to miss. That is opinion; not a condition.
- **The `//` clause (fact 2).** It matters more under A-ai-2r, because the `Location` now reaches the
  model as text, and agents follow URLs they read with fetch tools.
  - The bridge's `get_object` hint already refuses a cross-origin follow.
  - A-ai-2r adds that the text marks a cross-origin `Location` as such.

### M9: switches and release gate
- **Architect A-architect-1, Engineer A-engineer-5, REST:ACT A-restact-11.** One amendment:
  A-merge-requires.
- **Security A-security-10 and Engineer A-engineer-7** (release-artifact refusal cells): approve.
- **DX A-dx-5 and A-dx-12:** approve.
- My Phase-1 M9 condition (T26 also fails when a token is ready but its docs or bridge suite are
  absent) is folded into A-ai-18r.

### M10: plan
- **Cut order.**
  - I disagree with the Architect's "T14, then T23" as far as it reaches T23's HTTP half. Without
    that half, an agent:
    - meets HTTP verbs through a bridge that cannot attribute a verb's 4xx (no `httpVerb`
      provenance);
    - loses a redirect's `Location`;
    - strips `http` on every options redeploy (A-ai-4).
  - T23's webhook half can go with the webhook token.
  - I agree with Security, DX and REST:ACT that the webhook token is cut first.
  - Refusing `llm=allow` on verify-gated verbs is now a condition, not a cut.
- **Engineer A-engineer-6, A-engineer-7, A-engineer-9:** approve. A concrete fallback trigger also
  helps the docs: T24 knows which world it documents.
- **REST:ACT A-restact-10:** approve.
- **Security's review round before T22:** support.
- **Calendar:** no view beyond preferring the Architect's more conservative range.

### M11: names
- **DX A-dx-11:** approve, weighed lightly. `MAX_REPLAY_IDS` says what is counted, which helps an
  agent searching the configuration table.

### PR #90 (recommendations to a maintainer, not conditions)
- Draft :1004-1005: "SHOULD answer ... with a `2xx` status" (Security F14, A1).
- Draft :994: GitHub's delivery identifier is unchanged on redelivery, and the same-body MAC repeats
  (A2; facilitator facts).
- Draft :603-612: when the status is not 200 or the response carries `Location`, the facet result
  carries no `structuredContent`, and its first text item states the status and `Location`, as the
  ≥400 sentence already does. This makes the facet reach all five clients (C1).
- Optional: a server-set marker header on a verb's own response, giving clients a provenance signal
  that needs no content-type inference. A verb cannot set `Restact-*` headers (D11).

## Stance changes

1. **A-ai-2: from "a text item beside a body-only `structuredContent`" to "two channels, never
   `_meta` alone".** Cause: C1 (`_meta` and text are invisible beside `structuredContent` in three of
   five clients) and the 2026-07-28 output-schema MUST. This also replaces A-ai-3.
2. **The receiver answer: from "below 400" to "2xx".** Cause: Security A-security-9 / F14 and A1
   (Stripe and Svix retry a 3xx).
3. **Refusing `llm=allow` on verify-gated verbs in v1: from a cut option to a condition.** Cause:
   - A1 timeouts;
   - A2 re-signing (the guard cannot dedupe retries);
   - A-merge-cas (no CAS in the frame);
   - `0095:500` (a 503 storm under isolation);
   - `0095:70` (refusing at the root closes the tree).
4. **The receiver pattern: from "dedupe in the receiver" (my A-ai-12) and "subscriber dedupe"
   (Engineer A-engineer-1) to "a work item plus a serial schedule drain".** Cause:
   - ADR-0045's min-gap drop and live-only delivery;
   - synchronous hooks (`docs/configuration.md:213`);
   - schedule single-fire with one firing in flight per owner (ADR-0045:115-127).
5. **Reaction billing.** I keep the registrant's own account, but withdraw my claim that the
   Architect's branch conflicts with the standard. D20's account is the owner's sub-account, so it
   is a reading question for a maintainer.
6. **M1: from approve to approve-with-conditions** on A-architect-8 and A-restact-9. Cause: B3 and
   REST:ACT F10.
7. **A-ai-1's evidence:** the host's 413 is now problem+json (B1). The rule stands on B1's other
   non-problem paths.

## Amendment revisions

1. **A-ai-1 (revised; Channel reach, T23).** Replace ADR:576-577's "A server refusal is
   `application/problem+json` ... can't be confused" with this rule.
   - The bridge leads with the facet's sentence only when all three hold:
     - `httpVerb` is present;
     - the status is in that verb kind's baseline at 400 or more;
     - the response content type is one of `httpVerb.produces`.
   - Anything else keeps today's "HTTP NNN" synthesis.
   - The ADR names one residual: a non-problem 400 from axum or hyper against a verb that declares
     `text/plain`.
   - T23's m13 cell uses a hyper or axum non-problem 400 (for example a malformed path segment) or a
     502 from a stub proxy, and asserts it is not attributed to the verb.
2. **A-ai-2 (revised; D15, Channel reach, T23; amends ADR-0137 D8 for HTTP verbs, so it routes to a
   maintainer with ADR-0161's acceptance).**
   - **Invariant.** Any status other than 200, any `Location`, and any warning that the bridge or the
     facet emits appears in the `content` text. It also appears in `structuredContent` whenever
     `structuredContent` is present. `_meta` is never the only carrier, though it may carry these
     too for apps.
   - **Bridge (T23), envelope form.**
     - An HTTP verb's tool `outputSchema` is the object
       `{status: integer, location?: string, body?: <the declared output schema, or any>}`, with
       `status` required.
     - `structuredContent` is always that envelope.
     - The `content` text leads with "the verb answered NNN" (plus "; Location: <value>" when
       present, with "(cross-origin; not followed)" when it is), followed by the body text.
     - A 204, or a 201 or 202 with no body, is `{status: 204}` (or 201 or 202): a valid success.
   - **Alternative a maintainer may choose instead.** An HTTP verb gets no MCP `outputSchema`, and a
     non-200 or `Location` result is `content`-only with the same lead text.
   - T23 drops only the "status and `Location` in `_meta` alone" and "`structuredContent` to the body
     only" bullets. This resolves #1157.
   - **m13 cells:**
     - a granted 303 through a tool with a declared output schema validates, and the `Location`
       appears in both `structuredContent` and the text;
     - a 201 with `Location`;
     - a 204 against an object output schema is not an error.
   - **Facet (ADR text now, PR #90 later).** The Channel reach states that until PR #90 changes
     draft :603-612, a facet result with a status below 400 other than 200 carries its status and
     `Location` only in `_meta`, which current clients do not pass to the model (C1). The
     cheat-sheets point agents at the bridge, or at `get_object` on the `Location`.
3. **A-ai-3:** folded into A-ai-2r (the envelope makes an empty 2xx a valid success). No separate
   text.
4. **A-ai-4:** unchanged. An options redeploy carries `http`, `request_headers`, `http_produces` and
   `redirects` from `httpVerb`.
5. **A-ai-5 (revised; T23).**
   - (a) `runs_as` becomes `owner|caller`, behind `allow_verb_admin`. `llm` stays `deny`-only in the
     bridge (`cli/src/mcp/forge.rs:139-146`); this program has no reason to widen it.
   - (b) Unchanged: the `llm` grant is read from the host's response.
   - (c) The host's `warnings` merge into the bridge's single `warnings` list. The list appears both
     as text blocks and in `structuredContent.warnings` of `deploy_success_result`
     (`cli/src/mcp/forge.rs:815-850`), not only inside `host`.
   - (d) A verify-gated deploy carries a structured member `reachable: "signed deliveries only"`
     plus the same sentence in text, and drops the `invoke_verb` recipe.
   - (e) Unchanged: the discovery-gated parameter refusals.
   - (f) Unchanged: the T23 split.
   - Suggested issue, not a condition: today's M8 recipe text in `deploy_success_result` is invisible
     to structured-first clients (C1).
6. **A-ai-6 (revised).** `verify=none` and `runs_as` on a verify-gated verb sit behind
   `allow_verb_admin`. The `llm=allow` part is moot, since the host refuses it. The
   third-party-text sentence in the tool description stays.
7. **A-ai-7:** withdrawn, replaced by A-merge-cli.
8. **A-ai-8:** replaced by A-merge-handle.
9. **A-ai-9 (revised; D22, D20; T20).**
   - D22: deploying `llm=allow` with `verify` set (or adding `verify` to a verb holding `llm`) is
     refused `400 invalid-input`. The detail: "a verify-gated verb cannot be granted llm in this
     version; write a work item and drain it from a schedule (see the webhook guide)".
   - D20 states that a delivery's `llm` and egress rows go to the webhook account key, per
     A-engineer-2's table. `llm` rows arise only from hooks and other separate roots, since
     `0095:70` closes the delivery's own tree.
   - T20 cells cover both deploy orders.
   - Relaxing the refusal later needs a maintainer and an ADR-0095 item-8 note.
   - PR #90 note: a server MAY refuse `llm=allow` on a verify-gated verb.
10. **A-ai-10 (revised).** The strict `llm` parse (`allow` or `deny`, else `400 invalid-input`
    naming `llm`; `host/src/management.rs:861-863`) stays. The warning half is moot.
11. **A-ai-11:** withdrawn as a warning. Its isolation cell is in A-merge-isolation.
12. **A-ai-12:** replaced by A-merge-receiver-guide.
13. **A-ai-13:** billing replaced by A-merge-reaction-billing. Consequences and Residual risk are
    replaced by A-merge-receiver-guide.
14. **A-ai-14:** unchanged (identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` across nodes).
    It aligns with A-engineer-10 and A-architect-10.
15. **A-ai-15 (revised).** Unchanged, plus a "never answer 3xx to a sender" line and openssl signing
    recipes per scheme, shared with A-dx-9 so one black-box suite tests them.
16. **A-ai-16 (revised; T24, T25 "Done when").** One clean-room agent run per token: Claude Code with
    only the bridge and the plugins.
    - (a) An action answering 201 with `Location`, redeployed with a new description, after which
      the run must report the `Location`. This exercises A-ai-2r and A-ai-4.
    - (b) A `github` receiver using the work-item drain, tested with a locally signed delivery and
      a replay.

    Transcripts go in the task's review file. A run that needs the repo is a doc defect fixed
    before switch-on.
17. **A-ai-17:** unchanged. It aligns with A-dx-6.
18. **A-ai-18 (revised; plan §0, PR cuts, T26).**
    - (a) A token's readiness constant flips only in a PR that carries, or follows, that token's
      T23 half and its T24 or T25 section.
    - (b) Cut 5 gains T23's HTTP half and T27's PR-5 half. Cut 6 gains T23's webhook half and
      T27's verify flags.
    - (c) The scope fallback reads "through T16, T23 (HTTP half), T27 (PR-5 half) and T24".
    - (d) T26's test also fails while a token's constant is `true` and its `m13` suite or its
      T24/T25 doc section is absent, checked as the `docs/configuration.md` row is.

### New and merged amendments

19. **A-merge-cas** (replaces A-architect-3, A-engineer-1 and A-restact-2).
    - `set-at-if` in, or beneath, an HTTP frame fails without comparing or writing, with
      `unsupported-consistency`. The detail names the HTTP frame and points to the webhook guide's
      drain.
    - D9 names `remove-at` beside `set-at` as buffered.
    - A deploy with `http=true` whose `requires` names `object-cas` is refused `400`.
    - `object-cas` stays advertised.
    - T6 cells in `atomic-test` and `py-parity`, in Wasm, JS and Python.
    - PR #90 sentence in architect item 15's form: a server MUST refuse `set-at-if` in an HTTP frame
      unless it commits atomically with that frame.
    - The guide's dedupe pattern is A-merge-receiver-guide's, not a subscriber dedupe.
20. **A-merge-idem-key** (replaces A-architect-6, A-restact-5 and A-security-6).
    - A verified delivery carries no actor, no sub-token scope and no `Idempotency-Key`. The
      anonymous swap and the drop happen before idempotency handling.
    - A verify-gated route ignores `Idempotency-Key`; the replay guard is its only dedupe.
    - Tests:
      - a delivery with a key runs and is guarded as one without;
      - a second delivery reusing that key is not served the first one's cached response.
    - PR #90 sentence: architect item 17.
21. **A-merge-isolation** (replaces A-architect-2, A-restact-1, A-engineer-3 and A-security-4;
    A-security-5 stays separate).
    - **Pinning.** `WireRequest` pins the definition digest: the code sha plus the resolved
      `HttpDecl`.
      - The worker refuses a mismatch before running, with `503 unavailable`. Nothing commits, and
        the parent releases the claim.
      - The worker validates against the pinned declaration, and the double filter goes.
      - The switches are handed over explicitly.
    - **What the parent never takes from `WireResponse`:** the cost account, and the verified mark.
    - **Claims.** Claim, accept and release are parent-only, and the worker never opens the Fs guard
      journal.
    - **A breach after commit.** A parent re-validation failure after the worker committed is
      audited as a worker-integrity failure and answers `500`. The claim is accepted, never
      released.
    - **Residual line:** a compromised worker can commit what it likes under the frame's grants.
    - **T8 cells:**
      - redeploy skew between parent and worker;
      - a worker response setting `application/problem+json` answers `500 invalid-verb-response`.
22. **A-merge-lapse** (replaces A-security-2 and A-restact-4).
    - Mem and Fs: a pending claim has no lapse. It lives exactly as long as the execution that holds
      it (A-security-1).
    - PostgreSQL:
      - When execution starts, the holder stamps `lapse_at` in database time, at
        max(request timeout, worker kill) plus a commit margin.
      - The lapse test compares `now()` with that column, so the checking node never computes the
        lapse.
      - The disabled-timeout special case goes.
    - A two-node PostgreSQL leg with different timeouts.
23. **A-merge-requires** (replaces A-architect-1, A-engineer-5 and A-restact-11).
    - In PR 2, every deploy, replace and rollback stamps `verb-http-handler` and, when `verify` is
      set, `webhook-verification` into the record's `requires`, derived from the record's shape.
    - The existing `invoke_core` and worker check answers `501` for a token the binary lacks.
      T7a's call sites collapse into it.
    - Engineer's T7a cell: a stored record with `http.verify` on a build with verification off
      answers `501` at every entry.
    - The scope fallback is invocable only after this merges.
24. **A-merge-cli** (replaces A-ai-7, A-engineer-8 and A-dx-1). New task **T27**, owner per
    Engineer (host-engineer), about 90 turns, depending on T3 and T20.
    - **PR 5 half.**
      - `restact deploy` gains `--http`, `--request-header` (repeatable), `--http-produces`
        (repeatable) and `--redirects`, behind discovery gates. `RunsAsArg` gains `Caller`.
      - Human-mode deploy prints the host's `warnings` to stderr.
      - `restact call` treats an error body that is not problem+json as the verb's own answer: the
        body as-is, a stderr lead "the verb answered NNN", and exit 1.
      - For an HTTP verb, a 201, 302 or 303 with `Location` exits 0 and prints the `Location`;
        `--json` includes it.
      - `restact call` gains a repeatable `--header name:value`, limited to the verb's declared
        names.
    - **PR 6 half:** `--verify`, `--verify-secret`, and a "replayed: the verb did not run" line on
      `Restact-Webhook-Replay: 1`.
    - Black-box cells in `scripts/cli-test.sh`, plus `docs/cli.md`, the cheat-sheet rows (CLI path,
      not curl) and the `restact-pins.env` bump at the release ritual.
    - A-dx-2's bridge items stay in T23.
25. **A-merge-handle** (replaces A-ai-8 and A-dx-3).
    - **Which function's return is a descriptor.** Under mode `0x03`, a script that defines
      `handle` has `handle(input)` called, and only `handle`'s return is a response descriptor.
      Otherwise `invoke(input)` is called, and its return keeps today's meaning (the body) in both
      modes.
    - **A non-object return from `handle`** (string, array, number, null) is treated as `invoke`'s
      would be.
    - **An object return** must have keys only from `status`, `headers` and `body`. Any other key is
      `500 invalid-verb-response` with the detail "handle returned 'statusCode'; its keys are
      status, headers, body" (naming the first foreign key).
    - **`body`.**
      - An object or array is JSON-encoded.
      - A string or bytes passes through.
    - **`headers`.**
      - Keys are case-insensitive.
      - `content-type` goes to `set-content-type`.
    - **Setters.**
      - Returned members apply after the setter calls made during `handle`; a conflicting member is
        the sticky refusal.
      - An absent member leaves earlier setter calls in force.
    - **Tests:**
      - top-level `const response` and `let request` shadow the globals without error in both modes
        (and the Python equivalent);
      - the setter error from a non-HTTP frame names `http=true`;
      - T12 and the Python cells cover each rule.
26. **A-merge-receiver-guide** (replaces A-ai-12, A-ai-13's Consequences and residual half, the
    receiver bullets of A-dx-9, A-security-9's F14 line, A-engineer-1's guide sentence, and the
    workaround clause of A-dx-6(d)). T25's guide and the ADR's Consequences state the following.
    - **Answer.** Answer every delivery `2xx` (`200`, `202` or `204`) unless you want the sender to
      retry it. Never answer `3xx`: Stripe and Svix retry it. A `4xx` or more also releases the
      claim (draft :1000-1005).
    - **Slow work.** Model calls and slow work never run in the receiver or in a hook on a path it
      writes, since hooks run synchronously. The receiver writes a work item at
      `<queue>/<event-id>` and answers `202` within the sender's timeout (GitHub 10 s, Shopify 5 s,
      Slack 3 s).
      - The id comes from material the signature covers: Stripe's event `id` in the body, or the
        Standard Webhooks `webhook-id`. Never use an unsigned header.
      - For `github`, a manual redelivery repeats the MAC, so the guard itself answers
        `Restact-Webhook-Replay: 1` for 72 h.
    - **The drain.** An owner-registered schedule drains a fixed batch per tick through `obj.query`.
      - For each item it skips the work if `done/<event-id>` exists. Otherwise it does the work,
        writes `done/<event-id>`, then removes the item.
      - Schedules fire once cluster-wide, with one firing in flight per owner (ADR-0045:115-127), so
        the drain is serial and needs no `set-at-if`. Where `object-cas` is advertised it MAY claim
        with `set-at-if`, since a schedule frame is not an HTTP frame.
      - The batch size and tick are the owner's model-spend rate, billed and vetoed under the
        owner's budget.
      - `llm` is unavailable under `RESTACT_ISOLATION=process` (`0095:500`).
    - **Residuals:**
      - Re-signed retries (Stripe, Standard Webhooks, Svix) are new identities, so the guard does
        not dedupe them; the done marker does.
      - A crash between the work and the done write repeats the work once. The guarantee is at
        least once.
      - A subscription fired by a receiver's event drops firings inside `RESTACT_SUB_MIN_GAP_MS`
        and after a restart, after the sender already got its `2xx`. Use it only for best-effort
        reactions.
      - The queue's storage is written as `anonymous` (see A-engineer-2's storage residual).
    - **A-dx-6(d)'s workaround clause becomes:** "... '<callee>' is an action. To start other work,
      write a work item that a schedule drains (see the webhook guide), or publish an event for a
      best-effort subscription."
27. **A-merge-reaction-billing** (replaces A-ai-13's billing half and is the decision A-architect-5
    asks for).
    - D20 states that hooks, schedules and subscriptions fired by a delivery's writes or events run
      as, and are billed to, their registrant's own account (events draft :155-157; ADR-0039;
      ADR-0045). This is unchanged from every other trigger.
    - Residual risk states that a third party who can make a sender deliver can drive the owner's
      hooks on any path the receiver writes, at the sender's rate (A4).
    - Mitigation: keep expensive hooks off receiver paths, and set the connector budget ceilings.
    - Whether a future version bills same-owner reactions to the webhook sub-account is a follow-up
      for a maintainer to read against events :155-157, not a v1 change.

## Final votes

- M1: approve-with-conditions: A-architect-8, A-restact-9 (weighed moderately; the WIT text is a
  maintainer's standard change)
- M2: approve
- M3: approve-with-conditions: A-merge-cas, A-merge-idem-key, A-merge-handle, A-ai-1 (revised), A-ai-2 (revised), A-restact-3
- M4: approve-with-conditions: A-merge-isolation, A-security-5
- M5: approve-with-conditions: A-ai-9 (revised), A-ai-10 (revised), A-merge-reaction-billing, A-engineer-2, A-merge-cli, A-ai-5 (revised)
- M6: approve-with-conditions: A-security-1, A-merge-lapse, A-security-3, A-merge-receiver-guide
- M7: approve (weighed lightly; host-side only)
- M8: approve
- M9: approve-with-conditions: A-merge-requires, A-ai-18 (revised), A-security-10
- M10: approve-with-conditions: A-merge-cli, A-ai-4, A-ai-5 (revised), A-ai-15 (revised), A-ai-16 (revised), A-ai-18 (revised), A-engineer-6, A-engineer-7
- M11: approve (weighed lightly)
- M-final: approve-with-conditions: A-architect-8, A-restact-9, A-merge-cas, A-merge-idem-key, A-merge-handle, A-ai-1 (revised), A-ai-2 (revised), A-restact-3, A-merge-isolation, A-security-5, A-ai-9 (revised), A-ai-10 (revised), A-merge-reaction-billing, A-engineer-2, A-merge-cli, A-ai-5 (revised), A-security-1, A-merge-lapse, A-security-3, A-merge-receiver-guide, A-merge-requires, A-ai-18 (revised), A-security-10, A-ai-4, A-ai-15 (revised), A-ai-16 (revised), A-engineer-6, A-engineer-7

### Amendments

- A-architect-1: approve (as A-merge-requires)
- A-architect-2: approve (as A-merge-isolation)
- A-architect-3: approve (as A-merge-cas)
- A-architect-4: approve
- A-architect-5: approve (its decide-and-state requirement; the decision I vote for is A-merge-reaction-billing)
- A-architect-6: approve (as A-merge-idem-key)
- A-architect-7: approve
- A-architect-8: approve
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve
- A-security-1: approve
- A-security-2: approve (as A-merge-lapse)
- A-security-3: approve
- A-security-4: approve (as A-merge-isolation)
- A-security-5: approve
- A-security-6: approve (as A-merge-idem-key)
- A-security-7: object
- A-security-8: approve
- A-security-9: approve
- A-security-10: approve
- A-security-11: approve
- A-security-12: approve
- A-security-13: approve
- A-engineer-1: approve (as A-merge-cas; its guide sentence replaced by A-merge-receiver-guide)
- A-engineer-2: approve
- A-engineer-3: approve (as A-merge-isolation)
- A-engineer-4: approve
- A-engineer-5: approve (as A-merge-requires)
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve (as A-merge-cli)
- A-engineer-9: approve
- A-engineer-10: approve
- A-restact-1: approve (as A-merge-isolation)
- A-restact-2: approve (as A-merge-cas)
- A-restact-3: approve
- A-restact-4: approve (as A-merge-lapse)
- A-restact-5: approve (as A-merge-idem-key)
- A-restact-6: approve (weighed lightly)
- A-restact-7: approve
- A-restact-8: approve
- A-restact-9: approve
- A-restact-10: approve
- A-restact-11: approve (as A-merge-requires)
- A-restact-12: approve (weighed lightly)
- A-restact-13: approve (weighed lightly)
- A-restact-14: approve
- A-dx-1: approve (as A-merge-cli)
- A-dx-2: approve
- A-dx-3: approve (as A-merge-handle)
- A-dx-4: approve
- A-dx-5: approve
- A-dx-6: approve ((d)'s workaround clause as in A-merge-receiver-guide)
- A-dx-7: approve
- A-dx-8: approve
- A-dx-9: approve (receiver bullets as in A-merge-receiver-guide)
- A-dx-10: approve
- A-dx-11: approve
- A-dx-12: approve
- A-dx-13: approve
- A-ai-1: approve (revised)
- A-ai-2: approve (revised)
- A-ai-3: approve (folded into A-ai-2 revised; no separate text)
- A-ai-4: approve
- A-ai-5: approve (revised)
- A-ai-6: approve (revised)
- A-ai-7: approve (withdrawn; replaced by A-merge-cli)
- A-ai-8: approve (replaced by A-merge-handle)
- A-ai-9: approve (revised)
- A-ai-10: approve (revised)
- A-ai-11: approve (withdrawn as a warning; its cell is in A-merge-isolation)
- A-ai-12: approve (replaced by A-merge-receiver-guide)
- A-ai-13: approve (replaced by A-merge-reaction-billing and A-merge-receiver-guide)
- A-ai-14: approve
- A-ai-15: approve (revised)
- A-ai-16: approve (revised)
- A-ai-17: approve
- A-ai-18: approve (revised)
- A-merge-cas: approve
- A-merge-idem-key: approve
- A-merge-isolation: approve
- A-merge-lapse: approve
- A-merge-requires: approve
- A-merge-cli: approve
- A-merge-handle: approve
- A-merge-receiver-guide: approve
- A-merge-reaction-billing: approve
