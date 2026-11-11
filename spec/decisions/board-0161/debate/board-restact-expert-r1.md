# REST:ACT Expert: debate round 1

Grounding for this round: the six position papers, `research-memo.md` (A, B, C), `facilitator-facts.md`,
`contested-points.md`, ADR-0161 at 6ea50f59, the plan, the PR #90 drafts at
`restact-specs-wt/975-http-verbs` (e7e269a), and origin/main at 7ed5ba4d. Line numbers marked
"core" are `draft-byrd-restact-protocol-00.md` and "http" are `draft-byrd-restact-http-verbs-00.md`
on the PR #90 branch. A label "opinion" marks anything not grounded in a file.

## Responses

### M1: WIT shape

**The Architecture Expert's A-architect-8 against my A-restact-9.**
- *For ten worlds:*
  - each world names one exact import set;
  - the family stays symmetric with today's six;
  - restact-sdk's `build.rs` can only pick a fixed world (research B3), so an SDK author who wants
    exactly "http plus object" needs a world with that name.
- *Against:*
  - Research B3 shows wit-component drops the imports a component never calls, so the world a
    component was built against is not observable. Discovery already derives the world from imports
    (`host/src/discovery.rs:635-643`).
  - The schema already lets a server report a gated interface as base world plus `interfaces`, and
    says the reference host does (`openapi/x-restact-extension.schema.json:127-130`, the llm MAY).
  - `httpVerb` in the descriptor already marks an HTTP verb, so the world name carries nothing a
    client needs.
  - After ADR-0116's freeze, worlds are additive-only and permanent. Ten worlds double the family
    for every later gated interface.
- *Verdict:* the architect is right and my F10 remedy was wrong. A-restact-9 would have T11 invent
  llm world names, contradicting schema:128 and the reporting the host chose under ADR-0095. I
  withdraw it and support A-architect-8. Its fallback branch (record that no further gated interface
  adds a world family before #1302) also meets my condition if the maintainer keeps ten worlds.

**A-architect-9 and my A-restact-8 are compatible.**
- Nathan's pre-release scope ruling (out of scope here) answers the "go decision" my A-restact-8
  gated on, so I drop that gate.
- My real concern is narrower: under ADR-0116 the first public release freezes `wit/`. If
  `verb-http-handler` is cut late, a merged `wit/http.wit` ships frozen and unused, and an
  additive-only package can never drop it.
- A tag-time check covers that without delaying T1. See A-restact-8 (revised).
- The test fix stands: a disallowed import is `403 disallowed-import` (`host/src/management.rs:1564-1569`
  on main), not the `400` the plan's T1 test expects (plan:114).

### M2: D7

**The plan's MAY and the Engineering Expert's N1, against my fixed v1 refusal.**
- *For a fixed refusal on every server:* every server would behave alike, and a portable verb could
  rely on it.
- *Against:*
  - The commit predicate is already a MUST: the server discards the writes "of the frame that set it
    and of the frames beneath it".
  - A server that commits a composed action when the action returns cannot meet that MUST. Such a
    server is therefore already obliged to refuse, and a fixed refusal adds nothing for it.
  - A server that buffers the whole subtree can meet the predicate, and a fixed refusal would forbid
    it a correct behaviour.
  - The refusal comes at deployment (`400 invalid-call-graph`, ADR D7), so the deployer learns the
    answer when it matters. That makes my proposed `service.httpVerbs` advertisement unnecessary.
- *Verdict:* I concede to the engineer and the plan on the substance. The sentence should say *why*
  a server refuses, as a conditional MUST, rather than give a bare permission. A bare MAY invites a
  reader to think a non-buffering server may admit actions and silently break the predicate. See
  A-merge-d7.
- The DX Expert's A-dx-6(d) detail text is part of it.

### M3: execution model

**`set-at-if` in an HTTP frame (Architecture A-architect-3, Engineering A-engineer-1, my A-restact-2).**
- The open question is whether the host refuses it in every HTTP frame (architect, engineer) or the
  draft sentence is a MAY (engineer N1). Both can hold, because they answer different things:
  - **The host:** refuses in every HTTP frame. Its HTTP frame is atomic (D9), and the atomic level
    already refuses CAS with `unsupported-consistency` (`host/src/wasm_exec.rs:2552`).
  - **The draft:** "MUST refuse unless it commits the conditional write atomically with the frame".
    That extends the Objects draft's atomic-invocation rule rather than inventing a new one.
- `object-cas` stays advertised. It is true for every other frame, and withdrawing it would hide a
  working feature.
- I drop my deploy refusal of `requires: object-cas` on an HTTP verb. It refuses a deployment for a
  call the verb may never make, and nobody else wanted it. A deploy warning (A-dx-8's `warnings`
  array) gives the same help.
- **The Engineering Expert's dedupe pattern** stays in the guide: a subscriber deduplicates with
  `set-at-if`. A note on the AI Expert's A-ai-12: research A2 shows Stripe, Standard Webhooks and
  Svix re-sign each retry, so each retry is a new replay identity. The receiver's record keyed by a
  payload identifier is therefore the only dedupe for those senders.
  - Opinion, flagged for the AI Expert: unless the atomic commit validates the frame's read set, a
    check-then-write inside the HTTP frame races a concurrent re-signed retry. The subscriber
    pattern is the exactly-once one.
- See A-merge-cas.

**Idempotency-Key on a verify-gated verb (Architecture A-architect-6, Security A-security-6, my A-restact-5).**
- All three say the same thing. The Security Expert's ordering (the swap to `anonymous` precedes
  idempotency handling) is the part that makes it hold.
- It needs no standard change. A verified delivery runs as the anonymous caller (D19), and the core
  already lets a server decline `Idempotency-Key` from that caller (core:613-615, :1193-1195).
- PR #90 gets an informative sentence only. See A-merge-idempotency.

**My A-restact-3:** unopposed, kept. Buffered events keep ADR-0158's replay floor.

**Architecture A-architect-4** (one root-request carrier; `invoke_http` as a wrapper over
`invoke_core`). I approve. It also helps A-engineer-6(b)'s T5 split: one seam instead of two.

**The D16 envelope for `handle` only, with strict keys (DX A-dx-3, AI A-ai-8).**
- I approve both. Research C2 is decisive: no platform teaches a plain `{status, headers, body}`,
  and a wrong key silently gives `200` elsewhere.
- From the standard's side, `invoke`'s meaning must not change with a deploy flag. Today's verbs
  keep their contract.

### M4: isolation

**One combined amendment.** Architecture A-architect-2, Engineering A-engineer-3, Security
A-security-4 and my A-restact-1 describe one gap: the worker commits before the parent re-validates.
Research B4 shows nothing pins the record across `WireRequest`, not even a code sha. A-merge-isolation
combines them, with two choices made:
- **`503 unavailable` (engineer), not `500` (architect), for a pin mismatch before the run.**
  - Nothing has run, and the cause is a transient redeploy race.
  - The parent releases the claim, so a sender that retries `503` (research A1: Stripe, Slack,
    Shopify, Standard Webhooks, Svix) delivers again and runs once.
  - A `500` would tell the sender something broke that a retry cannot fix.
- **A post-commit breach accepts the claim (security), never releases it.** The writes are durable,
  so releasing would invite a second run.

Security A-security-5 (the worker is not a privilege boundary; research B8) stays separate. It is a
residual line and a follow-up issue, not a mechanism, and I approve it.

### M5: webhook account, D22, F5

**Reaction billing (Architecture A-architect-5, AI A-ai-13).**
- *For the architect's recommendation (charge owner-registered hooks fired by a delivery to the
  webhook account):*
  - http:909-911 promises that deliveries "cannot exhaust the quota that the owner's own requests
    draw on";
  - a hook that a delivery's write fires does draw on it;
  - the architect's F5(a) says the change is small.
- *Against:*
  - The core says of every server-initiated invocation, hooks, subscriptions and schedules included:
    "A server MUST bound them by the registering principal's quota" (core:1739-1741).
  - The Events draft says a hook is "charged to that owner's quota … NOT as the caller who
    triggered it" (events:154-157).
  - E12 covers "the compute cost of an invocation, and of the call tree beneath it" (core:385-386).
    A hook is a separate invocation and is not beneath the delivery's tree.
  - So the recommended branch breaks two MUSTs, and no extension point covers it.
  - Research B5 notes the precedent for billing the trigger (ADR-0035's original) was superseded
    within three days.
- *Verdict:* registrant billing, stated, with the residual and A-ai-13's work-item pattern. The real
  defect is the draft's over-broad "cannot exhaust". PR #90 should scope it to the delivery's own
  tree and say reactions bill as the Events draft says. The owner who registered the hook made the
  act that accepts the cost, which is E12's own test of acceptance (core:388-390). See
  A-merge-reaction-billing. I object to A-architect-5 only in its recommended branch.

**Storage (Engineering A-engineer-2 against Security A-security-7).** My stance changed here.
- I came in opposed to A-security-7, on the belief that storage is a balance credited on delete,
  which an account nobody can act on could not clean up. The code says otherwise:
  - the blob-storage meter is "cumulative stored binary-blob bytes", per node (`host/src/quota.rs:228-233`);
  - it is debited (`quota.rs:646`) and never credited: there is no credit path anywhere in `host/src`;
  - the debit is keyed by the frame principal (`wasm_exec.rs:2621-2654`).
- It is a write meter, so keying it to the cost account moves no standing balance. It is the
  security expert's simplest close of a real hole: under `runs_as=caller`, a third party fills the
  shared anonymous meter host-wide.
- The core makes per-tenant quota attribution a SHOULD-level host choice (core:1736-1737) and does
  not tie storage to E12. The code's own comment says storage "is a cost dimension distinct from
  compute" (`quota.rs:231-232`). So this is a host decision that needs no standard change.
- The object count (ADR-0129) is different. It counts objects a principal owns, held in the store,
  and cannot move to an account that owns nothing. The Engineering Expert's residual stands for it.
- See A-merge-dimensions. It keeps A-engineer-2's table and moves one row.

**Model and egress spend (AI A-ai-9, my A-restact-14).**
- *The text:*
  - http:906-907 says a server "MUST NOT attribute a delivery's cost to … the anonymous principal".
  - ADR-0095 item 8 bills the real caller "exactly as quota already works" (0095:446-448).
- *The reading:* once E12 moves quota for a delivery, "exactly as quota already works" points the
  llm sub-ceiling and the egress tallies at the webhook account too. The AI Expert's first branch is
  that reading of item 8, not a reversal of it. It still needs a maintainer's confirmation, since it
  touches an accepted ADR.
- *The bound:* D20's "with no quota configured, neither account is bounded" (ADR:377-378) breaks the
  letter of "MUST bound each webhook account" (http:909-911).
  - It meets the clause's purpose: with no quota there is none for deliveries to exhaust.
  - The fix is a text fix (plan §7 item 7), not a host change.
  - The model-spend refusal in A-ai-9 bounds the expensive dimension regardless.
- See A-merge-webhook-spend, which replaces A-ai-9 and my A-restact-14 with one text.

**The CLI path** (DX A-dx-1, AI A-ai-7, Engineering A-engineer-8).
- All three propose the same task. A-merge-cli picks one: T27, owner host-engineer per A-engineer-8,
  about 90 turns, with DX's PR 5 and PR 6 cuts.
- The AI Expert's `--header` is limited to the declared names. I make it a warning instead: the host
  already ignores undeclared names, and a hard client-side refusal would need discovery parity on
  every call.

**Security A-security-11** (a deploy warning for `verify` + `runs_as=caller` + `object`): approve.

### M6: replay guard

**The lapse (Security A-security-2, my A-restact-4).** Compatible. Together they are the lease the
facilitator describes:
- no lapse in-process;
- on PostgreSQL, a `lapse_at` column in database time, re-stamped at execution start by the holder.

The holder writes its own deadline, so nodes with different configurations stop disagreeing, which
was my F8. Research B4's 90 s + ε against a 90 s lapse is the concrete failure this removes. See
A-merge-lapse.

**Security A-security-1** (the claim's fate belongs to the execution) is required, and I approve it
unchanged.
- The same structure is now the #1306 fix on main (fact 1), so it is no longer speculative.
- Research B7 (an HTTP/1.1 FIN drops the future while the `spawn_blocking` work commits) is the
  failure it prevents.

**Security A-security-3** (identity route = definition route): approve.
- It is also an interop rule: two servers that hash different spellings of one route would disagree
  on what a replay is.
- It joins A-security-13's PR #90 sentence.

**Engineering A-engineer-4:**
- approve, with (c) read as "the next free number at dispatch, 0018 today" (research B6, facilitator
  fact 3);
- on (a), research C5 (`fdatasync` at about 1-2 ms, about 800/s) against A3's 46 events per minute
  says group commit is optional, but running `fdatasync` off the reactor is not.

**Architecture A-architect-7, Security A-security-9, AI A-ai-12, DX A-dx-9:** approve.
- The sustained-rate ceiling is arithmetic the operator needs.
- Security notes that a public repository lets third parties fill one owner's 72 h cap. Research A4
  (80 creations per minute per GitHub account) makes that cheap, so the "separate owner principal
  for a public-repo receiver" advice belongs in the docs.

**The AI Expert's A-ai-2, facet half.**
- The bridge half is fine.
- The facet half cannot ship "now as a documented host addition". The PR #90 text fixes a successful
  facet result's content as "the verb's body, unchanged" and puts status and location in `_meta`
  (http:605-612).
- Research C1 also cuts against the text item where the body is JSON: Claude Code, Codex and VS Code
  drop `content` text when `structuredContent` is present.
- The facet half therefore waits for PR #90 to change the shape. The AI Expert's F16 sentence should
  weigh C1 before choosing that shape.

### M7: key cache

Security A-security-8: approve, or its residual line. I weigh it lightly; per-owner fairness is a
host choice the draft leaves open.

### M8: response rules, ceiling, deny

**The `//` clause (facilitator fact 2).** I endorse it, and add the principle behind it: the origin
check applies to the bytes the server sends.
- Research C3 shows the verb's own text `/..//evil.example` resolves same-origin in the url crate,
  Node URL and Python `urljoin`. The *serialization* creates the hazard.
- So servers that send the verb's text and servers that send a serialization are both safe only if
  each checks what it sends.
- Conformance must compare the resolved origin of the sent value, and the absence of a leading `//`,
  never exact bytes.
- The url crate's drive-letter deviation (`/Z:/..` to `/Z:/`, servo/rust-url#1113) is a second
  reason not to pin bytes.
- See A-restact-15.

**DX A-dx-4 (`warning:` against T3's `info`).**
- *For `info`:* nothing is refused at boot.
- *Against:* an operator-configured identity header silently turns a verb's declared header into a
  `501` at run time, and the boot line is the only notice.
- Approve `warning:`.

### M9: switches and release gate

**`requires` (Architecture A-architect-1, Engineering A-engineer-5, my A-restact-11).**
- They are one amendment. #1276 put `requires` on `DeploymentRecord` (`host/src/store.rs:146-148`)
  with the run-time check (`wasm_exec.rs:360`, `:4430`).
- My F13 (records fail open on an older binary) is answered by stamping the derived tokens.
- I withdraw A-restact-11. See A-merge-requires.
- Security A-security-10 and Engineering A-engineer-7's release-image boot cell: approve. Research B2
  shows nothing outside T26's own test exercises the gate.
- The AI Expert's point that T26 also fails while a token is "ready" but its docs or bridge suite
  are missing matches the ADR's own "each token's section is a release gate". It is carried by
  A-ai-18.

### M10: plan, and the maintainer's Q2

**Cut order.**
- The AI Expert's first cut (refuse `llm=allow` on verify-gated verbs in v1) is the cheapest, and it
  is conformant. A server may refuse more than the draft requires, and http:743-746 only requires
  withholding `llm` unless granted.
- Then the webhook token through D2's fallback (Security, DX, and me in Phase 1), invocable only
  after A-merge-requires has merged (the architect's precondition, which I accept), and on
  A-engineer-6(e)'s concrete trigger.
- Never cut T7a, T8, T26, A-merge-isolation or A-merge-requires (the engineer's list, extended).

**Calendar.**
- The Engineering Expert's corrected path (about 930 implementer turns, 760 verb-only) and the
  Architecture Expert's 12-16 days measure different things and do not conflict.
- I approve both corrections over the plan's figures, weighing the arithmetic lightly.

**Security's review round on the T17/T21 diffs before T22:** endorse.

**Conformance (my A-restact-10):** unchanged. `http-probe` becomes a Wasm fixture, so conformance
does not depend on a host's script tiers, which the draft does not define.

### M11: names

DX A-dx-11: approve. The replay-cap names are host-only, so renaming before the release costs nothing
and later costs a deprecation. The switches the draft names stay as they are.

### Interop notes on colleagues' test amendments

- **Security A-security-12:** the MCP facet cell must expect what the draft and D17 say, not D18's
  `forbidden`. That is `403 signature-invalid`, reason `missing-header` (http:890-893;
  ADR-0161:349-350), unless an earlier step refuses first.
- **AI A-ai-1:** right on the facts. Research B1 lists host answers that are not problem+json (axum's
  Path 400, hyper's 400/414/431), so "not problem+json" cannot mean "the verb's".

## Stance changes

1. **M1, world shape.**
   - From: A-restact-9 (derive llm world names).
   - To: A-architect-8 (the curated set, reported as base world plus `interfaces`).
   - Why:
     - research B3 (imports pruned, so the build world is unobservable);
     - the schema's existing llm MAY (schema:127-130);
     - `httpVerb` already marks HTTP verbs;
     - my own F10 showed the label is already dropped for llm, which argues for the precedent, not
       against it.
2. **M2, D7.**
   - From: a fixed v1 refusal on every server, plus a `service.httpVerbs` advertisement.
   - To: a conditional MUST (A-merge-d7).
   - Why: the commit predicate's existing MUST already forces a non-buffering server to refuse, the
     deploy-time refusal informs the deployer, and a buffering server should not be forbidden.
   - Credit: the Engineering Expert's N1 and the plan.
3. **M5, storage.**
   - From: objecting to A-security-7.
   - To: adopting it for the blob-storage meter.
   - Why: `quota.rs:228-233`, `:646` and the absence of any credit path show it is a write meter, not
     a balance. The object count stays as the Engineering Expert's residual.
4. **M5, reactions.**
   - From: leaning towards "decide either way".
   - To: registrant billing, firmly.
   - Why: core:1739-1741, which I had not weighed in Phase 1, is a MUST for server-initiated
     invocations that the architect's recommended branch would break.
5. **A-restact-2:** the deploy refusal of `requires: object-cas` becomes a deploy warning
   (over-reach; no support).
6. **Plan §7 item 12:** MUST becomes MAY. A client that restates `runs_as` deploys on every server,
   so the MAY does not split clients, and the host's stricter refusal is the ruled behaviour either
   way.
7. **A-restact-8:** the go-decision gate becomes a tag-time check, since Nathan's scope ruling moots
   the go decision. The freeze risk remains.
8. **Cut order:** the AI Expert's `llm=allow` cut first, before the webhook token.

## Amendment revisions

1. **A-restact-1: withdrawn**, into A-merge-isolation.
2. **A-restact-2: withdrawn**, into A-merge-cas. The deploy refusal becomes a warning.
3. **A-restact-3: unchanged.**
4. **A-restact-4: withdrawn**, into A-merge-lapse.
5. **A-restact-5: withdrawn**, into A-merge-idempotency.
6. **A-restact-6 (revised).**
   - Before a token's readiness constant flips, PR #90 carries the sentences that make the host's
     behaviour for that token conformant on paper. "Carries" means merged, or approved by a
     maintainer for merge.
   - For `verb-http-handler`:
     - §7 item 1 in A-merge-d7's wording;
     - item 2 (events);
     - item 13 (a default ceiling name on the deny);
     - A-merge-cas's sentence;
     - A-restact-15's `Location` sentence and vector.
   - For `webhook-verification`:
     - item 5 (MUST);
     - item 7 with the rewrite of http:1000-1004 and :1021-1022;
     - item 12 (MAY);
     - item 14;
     - A-security-13's two sentences;
     - A-merge-idempotency's sentence;
     - A-merge-reaction-billing's sentence;
     - N2 as worded in A-merge-dimensions;
     - the corrected GitHub delivery-id sentence (A-restact-7(e)).
   - The other §7 items ride along without gating.
   - ADR-0161 is `accepted` before T16 flips the first constant.
7. **A-restact-7 (revised).**
   - (a) Item 1 takes A-merge-d7's conditional-MUST wording.
   - (b) Item 5 is a MUST: "A server runs a verified delivery with the authority {{exec-identity}}
     sets for the anonymous caller even when the request also carries a valid credential; the
     credential is still authenticated, and the `execute` policy is evaluated against it."
   - (c) Item 12 is a MAY, worded as the plan suggests.
   - (d) Item 7 is tied to the rewrite of the Released deliveries and Cost bullets, which today say
     "the account bounds that spend".
   - (e) Correct http:994: GitHub's identifier is unsigned and stays the same on redelivery (research
     A2). Scope http:876 ("A sender that retries signs again with a new timestamp") to schemes that
     sign a timestamp, and add: "a sender that redelivers the same signed content, as `github` does,
     presents the same identity, so the server answers it as a replay unless the first delivery was
     released."
   - (f) Add F7's missing items, with T18's readings and the `http_produces` bound as test vectors in
     `registries/webhook-schemes.md`.
8. **A-restact-8 (revised).**
   - (1) T1's test expects `403 disallowed-import` (`management.rs:1564-1569`), not `400`.
   - (2) T1 builds now on a branch (A-architect-9), and PR 1 merges once the maintainer approves
     plan item 1.
   - (3) The release check (`make check-version` or the release workflow) refuses to tag a commit that
     holds `wit/http.wit` while the `verb-http-handler` readiness constant is false. ADR-0116 freezes
     the package at the first public release, and an additive-only package can never drop an
     interface it shipped.
9. **A-restact-9: withdrawn.** It contradicts schema:127-130 and the host's ADR-0095 reporting. I
   support A-architect-8 instead.
10. **A-restact-10: unchanged.**
11. **A-restact-11: withdrawn**, into A-merge-requires.
12. **A-restact-12 (revised).**
    - ADR-0161's `amends` gains 57, 61, 127, 144, 145 and 158, or each goes to References where its
      text is unchanged.
    - It also gains 95, if A-merge-webhook-spend's reading of item 8 is adopted.
    - References gains 39, 45 and 129.
    - The ADR states that ADR-0153 is `proposed`. If 0153 is rejected, ADR-0161's amendment of it
      strands, and D15's facet text is rebased on whatever replaces it.
13. **A-restact-13 (unchanged, one addition).**
    - The Downstream line also names the derived `requires` tokens, which a stackumi bump sees in
      stored records and in `requiresFeatures`.
    - It also names the bridge's T23 at about 170 turns (A-ai-5(f)).
14. **A-restact-14: withdrawn**, into A-merge-webhook-spend.
15. **A-restact-15 (new; D11, T4a, PR #90, conformance).**
    - **ADR text.** D11 gains "The origin check applies to the bytes the server sends", together with
      the facilitator's clause "A path-form value whose serialization begins `//` is refused."
    - **T4a cells**, each refused under every grant:
      - `/.//evil.example/x`;
      - `/..//evil.example`;
      - `/%2e%2e//evil.example`;
      - `/%2E//evil.example`.
    - **PR #90:**
      - "A server checks the origin of the `Location` value it sends; when it sends a normalized
        form of the verb's value, it checks that form, and it never sends a value that begins with
        two slashes";
      - plus the vector row `/.//evil.example/` | any grant | refused.
    - **Conformance** asserts two things only: the origin of the sent value resolved against the
      request URL (RFC 3986 §5), and the absence of a leading `//`. It never asserts exact bytes,
      because of:
      - the text against serialization drift;
      - url 2.5.8's `'` to `%27` mapping in the query;
      - the drive-letter deviation `/Z:/..` to `/Z:/` (servo/rust-url#1113).

### Merged amendments (exact text)

**A-merge-isolation.** Replaces A-restact-1, A-architect-2, A-engineer-3 and A-security-4.
A-security-5 stays separate.

D13 is rewritten:
1. **The pin.**
   - `WireRequest` pins the parent's resolved definition: the deployment's content hash plus a digest
     of its `HttpDecl`, or the record's generation if the store keeps one.
   - The worker compares that pin with its own record before running.
   - On a mismatch it refuses with `503 unavailable`, runs nothing and commits nothing, and the parent
     releases any replay or idempotency claim.
2. **Validation before commit.**
   - The worker validates the response against the pinned declaration before its commit, as the
     in-process path does.
   - The double filter of request headers goes.
3. **Switch values** reach the worker as an explicit hand-over (`worker_command`, as
   `RESTACT_DELEGATION` does), never through a re-parse.
4. **Parent ownership.**
   - The verified mark, the cost account and the claim are parent-owned.
   - Claim, accept and release run only in the parent.
   - The worker never opens or maintains the Fs replay journal (with A-engineer-4(b)).
   - The parent never takes the cost account or the verified mark from `WireResponse`.
5. **What the ADR states.**
   - Under isolation the worker performs the commit, the entry gate and the off switch, so commit
     integrity rests on the worker's host code. The parent's re-validation guards the response edge.
   - A breach the parent finds after the worker returns is audited as a worker-integrity failure. It
     answers `500` and accepts the claim, since the writes are durable.
6. **Residual risk:** "A compromised or skewed worker can commit writes and still be answered `500`."
7. **T8 cells.**
   - A redeploy between the parent's lookup and the worker's start, through a test seam, yields `503`
     and no persisted write.
   - A redeploy that narrows `http_produces` never yields persisted writes together with a `500`.

**A-merge-lapse.** Replaces A-restact-4 and A-security-2. A-security-1 stays separate and required.

D21 "Lapse" is replaced:
1. **Mem and Fs.**
   - A pending claim never lapses.
   - Its holder is the parent process, and its guard (A-security-1) accepts or releases it.
   - A panic drops the guard, and a restart clears the claim.
2. **PostgreSQL.**
   - The row gains `lapse_at` (`timestamptz`).
   - The claiming node sets it in database time at claim, and again when the execution starts (one
     `UPDATE`), to `now()` + max(`RESTACT_MAX_VERB_WALL_MS`, `RESTACT_WORKER_TIMEOUT_MS`) + a fixed
     commit margin.
   - Every node's lapse test is `now() > lapse_at`, never a reading of its own configuration.
   - The special case for a disabled request timeout goes.
3. **Migration number.** T17's migration takes the next free number at dispatch, 0018 today.
4. **Test.** A PostgreSQL leg runs two nodes with different wall and worker timeouts. It shows that a
   long first delivery is not lapsed by the node with the shorter configuration.

**A-merge-idempotency.** Replaces A-architect-6, A-restact-5 and A-security-6.

1. **ADR (D14 and D19).**
   - A verify-gated verb ignores `Idempotency-Key`.
   - On a verified delivery the server first swaps to the anonymous principal and drops the
     delegation actor, any sub-token scope and the `Idempotency-Key`.
   - Only then does idempotency handling run, so it does nothing. The replay guard is the delivery's
     only deduplication.
   - This uses the core's existing permission to decline `Idempotency-Key` from the anonymous caller
     (core:613-615, :1193-1195), so no standard change is required.
2. **PR #90 informative sentence:** "A verified delivery runs as the anonymous caller, so a server
   that declines `Idempotency-Key` from that caller declines it here; the replay guard is the
   delivery's deduplication."
3. **Tests.**
   - A delivery that carries an `Idempotency-Key` and a delegated token runs once per replay identity
     and leaves no idempotency entry.
   - The verb sees no actor and no scope.

**A-merge-cas.** Replaces A-architect-3, A-engineer-1 and A-restact-2.

1. **D9 gains:**
   - "`set-at-if` is refused `unsupported-consistency` in an HTTP frame and beneath it, at every
     consistency level, with a detail naming the HTTP frame, and writes nothing."
   - "`object-cas` stays advertised: it holds for every other frame."
   - "`remove-at` and `remove` (ADR-0127) are buffered and discarded with `set-at`."
2. **T6 cells,** in Wasm, JS and Python on both backends, at `eventual` and at the default level:
   - `set-at-if` is refused;
   - a `remove-at` is discarded on a `4xx`.
3. **Deploy warning.** A deploy of `http=true` whose `requires` names `object-cas` succeeds, with a
   warning in the deploy `warnings` (A-dx-8).
4. **Guide.** T25 gives the subscriber dedupe pattern.
5. **PR #90:** "A server that cannot include a conditional write in the commit of an HTTP verb's frame
   MUST refuse it in that frame, without writing, rather than commit it before the frame returns."

**A-merge-requires.** Replaces A-architect-1, A-engineer-5 and A-restact-11.

1. **D4 gains:**
   - The host derives the record's `requires` on every deploy, replace and rollback:
     `verb-http-handler` whenever `http` is present, and `webhook-verification` whenever `http.verify`
     is.
   - The tokens are recomputed from the record's shape and merged with the deployer's own. The
     deployer cannot remove them.
2. **`HttpDecl.verify`** (scheme, reference, `accepted_by`) enters the record in PR 2, with T3 and
   T7a.
3. **The run-time refusal** is the existing `invoke_core` and worker check (`wasm_exec.rs:360`,
   `:4430`), answering `501 unsupported-feature` naming the token.
   - T7a keeps only the discovery and OpenAPI hiding, keyed on the same predicate.
4. **Tests.**
   - A stored record carrying `http.verify`, loaded by a build with webhook verification off, answers
     `501` at the `:verb` route, the facet and accessor dispatch.
   - A record carrying `http` answers `501` with handlers off.
5. **Ordering.** It lands in PR 2, before any fallback can be invoked.

**A-merge-cli.** Replaces A-dx-1, A-ai-7 and A-engineer-8. A-dx-2 and A-ai-5 (the bridge) stay
separate.

- **The task.** T27, owner host-engineer, about 90 turns (two dispatches if it passes 150), after T3
  and T20.
- **PR 5 cut.**
  - `restact deploy` gains:
    - `--http`;
    - `--request-header <name>` (repeatable);
    - `--http-produces <type>` (repeatable);
    - `--redirects none|same-origin|listed-origins`;
    - `--runs-as caller|owner` (`RunsAsArg` gains `Caller`).
  - Deploy prints the host's `warnings` to stderr.
  - `restact call` follows A-dx-1's provenance and exit rules:
    - a non-problem+json error from an HTTP verb is the verb's answer, and exits 1;
    - a `201`, `302` or `303` with `Location` exits 0 and prints the `Location`;
    - it prints the replay line on `Restact-Webhook-Replay: 1`.
  - `restact call` also gains `--header NAME:VALUE` (repeatable; it warns when discovery does not
    list the name for the verb), and its `--json` output includes `location`.
- **PR 6 cut:** `--verify <scheme>`, `--verify-secret <ref>` and `--llm allow`.
- **Gating.** Each flag is refused with a named reason when discovery lacks its token (A-ai-5(e)).
- **Docs and pins.**
  - `docs/cli.md`;
  - `scripts/cli-test.sh` cells;
  - the plugin cheat-sheets document the CLI path, not curl;
  - `restact-pins.env` at the release ritual.

**A-merge-d7.** Replaces my Phase 1 F4 remedy, and is the wording for plan §7 item 1. A-dx-6(d) stays.

1. **The host:** D7 stays as written.
2. **PR #90 §7 item 1 reads:** "A server that commits a composed frame's writes when that frame
   returns cannot meet the commit predicate for an action beneath an HTTP verb's frame. It MUST
   therefore refuse to deploy an HTTP verb whose declared call graph names an action, or a pattern
   that can resolve to one (`400` `invalid-call-graph`), and MUST refuse at run time a call from an
   HTTP verb's frame to an action. A server that holds the whole subtree's writes until the HTTP
   frame's outcome is known MAY admit them."
3. **Ordering.** It lands in PR #90 before T16.

**A-merge-webhook-spend.** Replaces A-ai-9 and A-restact-14. It needs a maintainer: the first point
reads ADR-0095 item 8.

1. **D20 gains "Model and egress spend".**
   - For a verified delivery, the egress tallies (calls, bytes, wall time), and the llm budget's
     sub-ceiling lookup and its `bySubject` row, use the webhook account key, the same key that
     compute and concurrency use.
   - This applies ADR-0095 item 8's "exactly as quota already works" to E12's attribution, and keeps
     the cost off the anonymous principal (http:906-907).
2. **D22 call-time rule.**
   - From a verified delivery, a completion whose budget names neither `ceilingCalls` nor
     `ceilingUsdMicros` is refused with the existing `budget-unconfigured` family.
   - If the maintainer declines points 1 and 2, v1 refuses `llm=allow` on a verify-gated verb at
     deployment instead.
3. **D20 "Limits" keeps "with no quota configured, neither account is bounded"** only as the host's
   reading of plan §7 item 7: "bound it whenever the owner's own account is bounded".
   - T22's switch-on waits for PR #90 to carry item 7 and the rewrite of http:1000-1004 and
     :1021-1022.
   - Meanwhile the D22 `llm=allow` warning says whether the webhook account is bounded on this host
     (A-ai-10).

**A-merge-reaction-billing.** Replaces A-architect-5 and A-ai-13.

1. **D20 states:**
   - Lifecycle hooks, subscriptions and schedules fired by a delivery's writes or events are billed
     to their registrant, as events:154-157 and core:1739-1741 require.
   - E12 does not reach them, because they are not beneath the delivery's call tree.
2. **Consequences** carries A-ai-13's pattern: the receiver writes a work item, and an
   owner-registered schedule drains a fixed number per tick through `obj.query`.
3. **Residual risk.**
   - An owner who registers a hook or subscription on what a receiver writes or publishes lets a
     sender spend the owner's own quota through it, bounded by that registration's limits.
   - A subscription drops deliveries inside its min-gap after the sender got its `2xx`.
4. **PR #90 (§7 item 16):** "A reaction that a delivery's writes or events cause is a separate
   invocation, and its cost is attributed as {{RESTACT-EVENTS}} says, to its registrant." This scopes
   http:909-911's "cannot exhaust" to the delivery's own tree.

**A-merge-dimensions.** Replaces A-engineer-2 and A-security-7.

1. **D20 "Billing" becomes A-engineer-2's table, with one row moved.**
   - **Cost account:**
     - fuel and calls;
     - egress calls, bytes and wall time (`egress.rs:1398`);
     - the guest-log bucket (`wasm_exec.rs:2074`);
     - the in-flight slot;
     - the blob-storage meter (`wasm_exec.rs:2621-2654`). It is a cumulative per-node write meter
       with no credit path (`quota.rs:228-233`, `:646`), so keying it to the account moves no
       balance.
   - **Frame principal or `$owner`, stated as residual:** the object count (ADR-0129).
2. **Residual risk:** "a receiver that runs as the caller creates objects owned by `anonymous`,
   counted against that principal's object cap; use `runs_as=owner` for receivers that store data."
3. **T19 tests** egress, the log bucket and storage. The owner's and anonymous's storage meters are
   unchanged by a delivery.
4. **PR #90 N2:** "E12's compute cost is what the invocation consumes while it runs (execution,
   calls, outbound calls, log output, concurrency); counts of stored objects follow the Objects
   draft's owner."

## Final votes

### Motions
- M1: approve-with-conditions: A-architect-8 (either branch), A-restact-8
- M2: approve-with-conditions: A-merge-d7, A-dx-6
- M3: approve-with-conditions: A-merge-cas, A-merge-idempotency, A-restact-3, A-architect-4, A-dx-3, A-ai-8
- M4: approve-with-conditions: A-merge-isolation, A-security-5
- M5: approve-with-conditions: A-merge-webhook-spend, A-merge-reaction-billing, A-merge-dimensions, A-merge-cli
- M6: approve-with-conditions: A-security-1, A-merge-lapse, A-security-3, A-engineer-4
- M7: approve
- M8: approve-with-conditions: A-restact-15, A-dx-4
- M9: approve-with-conditions: A-merge-requires, A-security-10, A-engineer-7
- M10: approve-with-conditions: A-restact-6, A-restact-7, A-restact-10, A-merge-cli, A-engineer-6, A-ai-18
- M11: approve
- M-final: approve-with-conditions: A-merge-isolation, A-merge-lapse, A-merge-cas, A-merge-idempotency, A-merge-requires, A-security-1, A-restact-6

### Merged amendments
- A-merge-isolation: approve
- A-merge-lapse: approve
- A-merge-idempotency: approve
- A-merge-cas: approve
- A-merge-requires: approve
- A-merge-cli: approve
- A-merge-d7: approve
- A-merge-webhook-spend: approve
- A-merge-reaction-billing: approve
- A-merge-dimensions: approve

### Architecture
- A-architect-1: approve (carried by A-merge-requires)
- A-architect-2: approve (carried by A-merge-isolation, which answers `503` rather than `500`)
- A-architect-3: approve (carried by A-merge-cas)
- A-architect-4: approve
- A-architect-5: object. Its recommended branch breaks core:1739-1741 and events:154-157, and no
  extension point covers it. I would approve it revised to registrant billing, as A-merge-reaction-billing.
- A-architect-6: approve (carried by A-merge-idempotency)
- A-architect-7: approve
- A-architect-8: approve
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve

### Engineering
- A-engineer-1: approve (carried by A-merge-cas)
- A-engineer-2: approve, except its storage-bytes row (A-merge-dimensions moves it)
- A-engineer-3: approve (carried by A-merge-isolation)
- A-engineer-4: approve ((c) as the next free number at dispatch, 0018 today)
- A-engineer-5: approve (carried by A-merge-requires)
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve (carried by A-merge-cli)
- A-engineer-9: approve (weighed lightly; host-internal)
- A-engineer-10: approve

### Security
- A-security-1: approve
- A-security-2: approve (carried by A-merge-lapse)
- A-security-3: approve
- A-security-4: approve (carried by A-merge-isolation)
- A-security-5: approve
- A-security-6: approve (carried by A-merge-idempotency)
- A-security-7: approve for the storage meter; the object count stays a residual (A-merge-dimensions)
- A-security-8: approve (weighed lightly)
- A-security-9: approve
- A-security-10: approve
- A-security-11: approve
- A-security-12: approve (the facet cell expects `403 signature-invalid`, reason `missing-header`,
  per http:890-893)
- A-security-13: approve (a standard change; routes to a maintainer)

### Developer Experience
- A-dx-1: approve (carried by A-merge-cli)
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

### AI
- A-ai-1: approve
- A-ai-2: approve (the bridge half now; the facet half only once PR #90 changes the shape fixed at
  http:605-612)
- A-ai-3: approve
- A-ai-4: approve
- A-ai-5: approve
- A-ai-6: approve
- A-ai-7: approve (carried by A-merge-cli)
- A-ai-8: approve
- A-ai-9: approve (carried by A-merge-webhook-spend; needs a maintainer)
- A-ai-10: approve
- A-ai-11: approve
- A-ai-12: approve
- A-ai-13: approve (carried by A-merge-reaction-billing)
- A-ai-14: approve
- A-ai-15: approve
- A-ai-16: approve
- A-ai-17: approve
- A-ai-18: approve

### REST:ACT (mine, as revised)
- A-restact-1: approve (withdrawn into A-merge-isolation; stands only if the merge fails)
- A-restact-2: approve (withdrawn into A-merge-cas; the deploy refusal is dropped)
- A-restact-3: approve
- A-restact-4: approve (withdrawn into A-merge-lapse; stands only if the merge fails)
- A-restact-5: approve (withdrawn into A-merge-idempotency; stands only if the merge fails)
- A-restact-6: approve (as revised)
- A-restact-7: approve (as revised)
- A-restact-8: approve (as revised)
- A-restact-9: object (withdrawn; contradicts schema:127-130 and the ADR-0095 reporting)
- A-restact-10: approve
- A-restact-11: approve (withdrawn into A-merge-requires; stands only if the merge fails)
- A-restact-12: approve (as revised)
- A-restact-13: approve (as revised)
- A-restact-14: approve (withdrawn into A-merge-webhook-spend; stands only if the merge fails)
- A-restact-15: approve
