# Developer Experience Expert — position (Phase 1)

## Verdict summary

The design is legible where it counts: refusals name the parameter and the rule without becoming
an oracle, the F5 detail gives direction in one sentence, and the readiness-constant release gate
promises operators that what ships is either finished or refuses to start. The DX gaps sit at the
edges the ADR's "Channel reach" leaves out: the `restact` CLI can neither deploy an HTTP verb nor
follow the F5 refusal's own `runs_as=caller` advice, and its redeploy silently strips `http`. The
D16 envelope can reinterpret an existing `invoke` return value, and the webhook loop (secret
binding, testing, replay, production triage) gives an owner less help than a uniform `503` and
operator-only audit lines require. The built T3 code already drifts from the ADR toward silence:
a dropped default ceiling name is not logged, and dependent variables are ignored, unvalidated,
while their switch is off. Every vote below is approve or approve-with-conditions, and no
condition reopens a ruling; each is a detail text, a boot line, a guide section, or a small CLI
and bridge task.

## Proponent case

Within my lens, this is the strongest honest case for the proposal.

- **The surface is small for what it buys.**
  - **Two tokens and four documented variables.** The draft names only four
    (`draft-byrd-restact-http-verbs-00.md:1075-1081`); the three webhook limits are host-only.
  - **Six deploy parameters, gated by token.** They are gated by D5
    (`0161-…:138-143`), so a host without the token refuses `verify` as an unknown parameter
    rather than deploying an unverified receiver. That is safe by default, with no extra
    configuration.
- **The refusal copy gives direction.**
  - **The F5 detail** (`0161-…:452-456`) says what happened, why it is dangerous, and both ways
    forward in one sentence.
  - **The step-4 reasons** (`missing-header`, `stale-timestamp`, and the rest,
    `draft…:920-925`) tell a sender exactly what to fix about its own request, and step 5's uniform
    `503` (`draft…:925-927`) correctly keeps the oracle closed.
  - **The deploy refusals in T3** name the offending value, for example
    `request_headers: '<name>' is not in this server's request-header allowlist`
    (`.claude/worktrees/975-t3/host/src/http_verb/mod.rs`, deploy detail).
- **Boot behaviour is loud and strict.**
  - **Strict booleans.** Both switches parse strictly and refuse on any other value
    (`0161-…:82-83`), using the shared `parse_switch` (`host/src/lib.rs:3219-3225`).
  - **A hostile ceiling refuses to start.** A ceiling that names a denied field refuses boot, and the
    T3 detail tells the operator to "remove it".
  - **The release gate makes an honest promise.** Each token "is either complete … or its switch
    refuses boot" (`0161-…:109-111`). The readiness-constant test
    (`0161-…:101-103`) makes the docs and the code agree mechanically, which is exactly the
    day-thirty property operators need.
- **The response rules protect the author.**
  - **Clients see what was checked.** Rebuilding `Content-Disposition` and serializing `Location`
    (`0161-…:208-220`) means a verb author never has to reason about how various clients parse
    their header text.
  - **One sticky refusal.** The first-setter refusal gives one clear failure, not a cascade.
- **D7 steers authors to the right pattern.**
  - **Respond fast, then work.** Webhook senders want a quick 2xx. The ADR's workaround
    (`0161-…:549-550`: publish an event or write an object) is that pattern.
- **Process isolation is invisible to the author.**
  - **Verification runs only in the parent** (D13, `0161-…:269-270`), so both backends verify
    identically by construction. An author never sees a backend-dependent signature result.
- **The webhook account and the owner cap are fair.**
  - **One noisy owner can't hurt the rest.** It cannot take down every other owner's receivers
    (`0161-…:407-409`). That is the multi-tenant fairness operators would otherwise have to build
    themselves.

## Adversarial case

This is the strongest honest case against it, walking real users through it.

1. **A CLI user.**
   - The user runs `restact deploy hook.js --verb 'gh:receive' --kind action` and finds no `--http`
     flag (`docs/cli.md:55-78`).
   - The user falls back to curl, deploys with `http=true&verify=github&…`, and later redeploys
     with the CLI. Under D4 a profile deployment must declare `http` again (`0161-…:134-137`), so a
     non-verify-gated HTTP verb silently stops being one. Its `response.setStatus` calls then fail
     with `500`.
   - If the verb is verify-gated and runs as its owner, the F5 refusal tells the user to "state
     runs_as=caller". Neither the CLI (`cli/src/commands.rs:46-51`, `RunsAsArg { Owner }`) nor the
     bridge (`cli/src/mcp/forge.rs:137`, `&["owner"]`) can send that value. The refusal points at a
     door the project's own tools have no handle for.
2. **A JavaScript author.**
   - Today an `invoke` returning `{status: "ok", body: …}` is serialized with `JSON.stringify`
     (`docs/guides/javascript.md:72`).
   - D16 says mode `0x03` "calls … `handle(input)` when it defines one, else `invoke(input)`, and
     applies a returned `{status, headers, body}`" (`0161-…:302-305`). Read naturally, that also
     applies to `invoke`'s return. The same script redeployed with `http=true` now answers `500`, or
     worse, a domain object that happens to carry `status: 404` is served as a 404.
   - The draft's own appendix limits the envelope to `handle` (`draft…:1092-1094`). The ADR is
     looser than the standard it implements.
3. **A webhook owner on day one.**
   - **Binding the secret.** The owner writes a secret whose `verifiers` member is double-encoded
     JSON compared byte for byte (`0161-…:447`; the egress recipe at
     `docs/guides/egress.md:133-157` shows how easy that is to get wrong). The owner must also know
     the canonical route string before the first deploy.
   - **Testing.** The owner tests with curl and a hand-made HMAC. The second identical curl answers
     an empty `200` with `Restact-Webhook-Replay: 1`, and the edited code never runs
     (`draft…:864-868`). Under `github` that holds for 72 hours (`0161-…:391-392`). Without `-i`
     the header is invisible.
4. **The same owner in production.**
   - **A blind 503.** GitHub's delivery log shows `503`. The detail is identical for every step-5
     condition by design (`draft…:925-927`), and the `webhook-audit:` reason (`0161-…:351-353`)
     goes to the operator's log, which a tenant on a shared host cannot read. No owner-visible
     channel exists, and no metric is planned (`rg metric` over the plan and the ADR finds only a
     PostgreSQL counter row).
   - **Log noise.** Every refusal from internet scanners hitting a public receiver writes a log line,
     so the operator's real signal drowns.
5. **An operator.**
   - **A silent drop.** The operator sets
     `RESTACT_TRUSTED_IDENTITY_HEADER=webhook-id` (an unusual but legal choice). T3 drops the
     default ceiling name with no line at all (`975-t3/host/src/http_verb/mod.rs:135-158`), contrary
     to D12's promised boot line (`0161-…:231-235`). Stripe-style verbs that declared it answer
     `501`, and nothing says why.
   - **A config that changes meaning when the switch flips.** The operator also sets
     `RESTACT_VERB_HTTP_REQUEST_HEADERS=authorization` while the switch is off. The host boots
     silently, since the lists are not parsed (`mod.rs:195-211`). The day the switch turns on, the
     same configuration refuses to start.
6. **Cost against the calendar.**
   - The plan is about 2,900 implementer turns and 4,800 to 6,300 agent turns, over eight
     sequential dispatch cycles (`975-plan.md:759-763`), on a pre-release clock.
   - The size of the new operator surface (seven variables, the release gate, the audit vocabulary
     of 17 reasons) is real even if each piece is justified.

**Verdict after both.**
- **The adversarial walks are almost all about reach, not design.** The core mechanisms are sound,
  and the refusal philosophy is right.
- **Every failure above is fixed by a detail text, a boot line, a guide section or a small CLI and
  bridge task.** None needs a new mechanism or reopens a ruling.
- **Hence the conditional approvals.**

## Findings

**F1. The `restact` CLI is outside Channel reach and outside the plan. This is my top finding.**
- **Missing from the design.**
  - Channel reach lists the HTTP API, the `/mcp` facet, the bridge and the plugins, and no CLI
    (`0161-…:568-586`).
  - No plan task (T1-T26) touches `cli/src/commands.rs` outside `cli/src/mcp/`.
- **Deploy.**
  - `restact deploy` has no `http`, `request_headers`, `http_produces`, `redirects`, `verify` or
    `verify_secret` flag (`docs/cli.md:55-78`).
  - `--runs-as` accepts only `owner` (`cli/src/commands.rs:46-51`, `:443-446`). The bridge is the
    same (`cli/src/mcp/forge.rs:137`).
  - Consequence: the F5 detail's second option (`runs_as=caller`, `0161-…:454-456`) cannot be
    followed through either project tool.
  - Consequence: a CLI profile redeploy of an HTTP verb drops `http` (D4, `0161-…:134-137`); see F8.
- **Call.**
  - **A verb's own error looks like a server refusal.** `restact call` maps any `401`/`403` to
    exit 4 (`cli/src/exit.rs:18-25`), so a verb's own `403` exits as an authentication failure,
    contrary to `docs/cli.md:160` ("A verb that answers with an error also exits 1"). It also
    synthesizes a problem object with title `HTTP <status>` from a non-problem body
    (`cli/src/problem.rs:37-62`).
  - **This undoes the bridge's guarantee.** The ADR says "A server refusal is
    `application/problem+json`, a type a verb can't declare, so the two can't be confused"
    (`0161-…:576-578`), and the draft says a client "presents it as the verb's, never as the
    server's" (`draft…:1019-1020`). The CLI erases that distinction.
  - **Redirects exit 1.** A `3xx` "is reported with its Location and exits 1" (`docs/cli.md:146`),
    so an HTTP verb's successful `303` reads as a failure in scripts.
  - **No request headers.** `restact call` cannot send arbitrary request headers (only `--accept`
    and `--idempotency-key`, `cli/src/commands.rs:128-131`), so a CLI user cannot exercise a verb
    that reads `accept-language`.
- **Amendment:** A-dx-1 and A-dx-2.

**F2. The D16 envelope is ambiguous and can break existing scripts.**
- **The ambiguity.** `0161-…:302-305` applies `{status, headers, body}` after "handle(input) … else
  invoke(input)". It is unclear whether the envelope applies to `invoke`'s return. The draft
  appendix says `handle` only (`draft…:1092-1094`). Plan T12 copies the ADR's ambiguous wording
  (`975-plan.md:398-412`).
- **Why it matters.** `invoke`'s return contract is documented (`docs/guides/javascript.md:72`,
  `:142`): objects are JSON-encoded. Reinterpreting it under `http=true` breaks the "add `http=true`
  to an existing verb" path, the most natural migration.
- **Return rules for `handle` that nothing defines yet:**
  - a non-object return (a string, a `Uint8Array`, `null`);
  - an object `body`, which should be JSON-encoded as `invoke` does;
  - case-insensitive `headers` keys;
  - absent members leaving earlier setter calls in force;
  - ordering against setter calls made during `handle`;
  - a `content-type` member, which goes to `set-content-type` (`0161-…:304`), while the case of
    `Content-Type` is not stated.
- **A side effect.** A helper function that happens to be named `handle` becomes the entry point
  under `http=true`. Mode `0x01` protects old verbs (`0161-…:305-306`), but the guide must say this.
- **Amendment:** A-dx-3.

**F3. The built T3 code is silent where the ADR promises a line, and it uses `info` where the host
convention is `warning:`.**
- **The silent drop.** `parse_ceiling` drops a denied default name silently
  (`.claude/worktrees/975-t3/host/src/http_verb/mod.rs:135-158`, HEAD c67ba327; `rg` finds no
  other log site). D12 requires "one line naming the field and the variable that put it on the
  deny" (`0161-…:231-235`).
- **The D1 no-mount line** is `tracing::info!` without the `warning:` prefix (`mod.rs:240-246`).
  Boot warnings elsewhere are `warning:` lines on `TARGET_BOOT` (`host/src/lib.rs:1477`, `:1505`,
  `:1901`), which is what operators grep for.
- **The per-stored-verb `501` line** (`0161-…:259-260`) should be a `warning:` too.
- **The deny's source.** The deny is built from a second hard-coded list of variable names
  (`mod.rs:250-258`), not from the resolved authentication configuration as D12 says. When a new
  identity-header variable is added, this list silently goes stale. This is mostly the Security
  Expert's concern; I flag the maintenance hazard.
- **Amendment:** A-dx-4.

**F4. Dependent variables are silently ignored, and never validated, while their switch is off.**
- **The code.** `config_from_values` returns `Ok(None)` before parsing
  `RESTACT_VERB_HTTP_REQUEST_HEADERS` and `RESTACT_VERB_HTTP_REDIRECT_ORIGINS` when handlers are
  off (`mod.rs:195-211`).
- **The trap.** A configuration that boots today refuses tomorrow after only the switch changes.
  T26 flips the default on, so this trap is armed for every operator who set a variable early.
- **The same gap in two other places.**
  - `RESTACT_WEBHOOK_VERIFICATION=on` with handlers off has no specified line. D1 covers only the
    no-mount case (`0161-…:88-89`).
  - The three host-only webhook limits are in the same position.
- **Precedent.** The repo already refuses a meaningless dependent auth variable (restact#415). A
  `warning:` is enough here, since no posture weakens, but validation must always run.
- **The post-flip case.** The D1 no-mount line must fire only when `RESTACT_WEBHOOK_VERIFICATION`
  is explicitly set, not from the post-flip default. Otherwise every default host with no secrets
  mount logs a spurious line. T3 reads the raw value (`mod.rs:240-246`); T26 must keep that.
- **Amendment:** A-dx-5.

**F5. Names (M11).**
- **The ceiling variable.** `RESTACT_VERB_HTTP_REQUEST_HEADERS` reads like the set, but it only
  adds (`draft…:1080`; no removal, `0161-…:236-239`).
  - Renaming it costs a PR #90 edit, since the draft names it.
  - Keeping it is acceptable if the docs row leads with "Adds names to the default ceiling; a
    default name cannot be removed" and boot prints the effective ceiling when the variable is set.
- **The replay caps.** `RESTACT_WEBHOOK_REPLAY_MAX` and `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER`
  (`0161-…:402-405`) break the house pattern `…_MAX_<noun>`:
  - `RESTACT_MAX_BLOB_BYTES`, `RESTACT_MAX_INFLIGHT` and `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`
    (`docs/configuration.md:187`, `:192`);
  - `RESTACT_EGRESS_MAX_INFLIGHT` and `RESTACT_EGRESS_MAX_REQUEST_BYTES`;
  - the sibling `RESTACT_WEBHOOK_MAX_BODY_BYTES` in this very feature.
  - "REPLAY_MAX" also hides the unit: identities, not bytes or seconds.
  - These names are host-only (absent from `draft…:1071-1081`), so a rename is free before release.
- **The token names and switch prefix** (`verb-http-handler`, `webhook-verification`,
  `RESTACT_VERB_HTTP_*`) match the draft and are consistent. I support plan item 2's choice.
- **Amendment:** A-dx-11.

**F6. Refusal details on the deploy path.**
- **(a) Unknown parameter.** "unknown deploy parameter 'verify'; the parameters are …"
  (`.claude/worktrees/975-t3/host/src/management.rs:101`) is what D5 relies on for a host without
  the token.
  - An author who just read the webhook guide reads that as a typo or a bug.
  - When the parameter belongs to a token the server does not advertise, the detail should name the
    token. This is no oracle, since discovery is public.
- **(b) The staging detail.** "`{name}` is not supported by this server" with both switches on
  (`management.rs:250-255`; T3 review m4) must not survive T20.
- **(c) Request headers.** The `request_headers` refusal should point at discovery
  `service.httpVerbs.requestHeaders` (`draft…:640-664`). That list never contains a deny name, so
  pointing at it leaks nothing.
- **(d) D7.** The D7 detail names the callee but not the way out
  (`.claude/worktrees/975-t3/host/src/wasm_exec/deploy.rs:115-123`). The workaround text already
  exists in `0161-…:549-550`.
- **(e) Setter misuse, the most likely first mistake.**
  - A script calls `response.setStatus(201)` in a verb deployed without `http=true`. That is a
    sticky `invalid-verb-response`, so the author sees `500`, and `request.header` answers
    `invalid-input` for every name (`0161-…:146-150`).
  - The detail must name the call and say "deploy with http=true".
  - The sticky first-setter refusal must name the first refused call and the rule it broke.
  - Under process isolation, the detail served must be the worker's specific one, not a generic
    detail from the parent's re-check (D13, `0161-…:266-268`), so the two backends read the same.
- **Amendment:** A-dx-6.

**F7. The secret-binding step: the deploy-time detail can afford to be specific.**
- **The trap.** D22 parses `verifiers` "as `connectors` is. A malformed member lists nothing"
  (`0161-…:447`).
  - The member is a JSON string holding a JSON array of `{route, owner}`, compared byte for byte.
  - Egress already gives a malformed `connectors` member its own reason ("`connectors` is not JSON",
    "not a JSON array of strings") and a direct not-bound detail (`host/src/egress.rs:1880-1903`).
- **Why specificity is safe at deploy.**
  - The deployer has already passed the `read` check, which runs before the binding check
    (`0161-…:448-450`), so naming the exact expected entry tells them nothing they could not read:
    `{"route":"<route as discovery writes it>","owner":"<deployer subject>"}`.
  - The same detail should say whether the member parsed.
  - This also solves the chicken-and-egg problem of knowing the canonical route string before the
    first deploy.
- **What stays the same.** The delivery-time `503` stays uniform.
- **Amendment:** A-dx-7.

**F8. Redeploy and the deploy response. The "kept declarations" response member is undefined.**
- **What exists.**
  - T20 says "the response names the kept declarations" (`975-plan.md:586`), but no member name or
    shape is given anywhere.
  - D22 adds `warnings` (`0161-…:463-465`).
  - Today's `201` body is `{verb, kind, sha256, imports}` (`host/src/management.rs:1373-1387`).
- **The silent drop on redeploy.**
  - A profile redeploy of a non-verify-gated HTTP verb that omits `http` silently turns it into an
    ordinary verb (D4, `0161-…:134-137`).
  - With the CLI unable to send `http` (F1), every CLI redeploy does this.
  - A warning costs nothing and makes the drop visible.
- **Surfacing warnings in the tools.**
  - The bridge already carries a `warnings` slice into `structuredContent.warnings`
    (`cli/src/mcp/forge.rs:815-851`); it should forward the host's.
  - The CLI should print them to stderr.
- **Amendment:** A-dx-8, A-dx-1 and A-dx-2.

**F9. Testing a receiver is harder than it needs to be, and the replay trap will cost every new
user an hour.**
- **Only signed deliveries get in.** The entry gate keeps the facet and composition out
  (`draft…:885-895`), so the only way in is a correctly signed request.
- **The replay trap.**
  - A repeated test payload under `github` is an accepted replay for 72 hours: an empty `200`,
    `Restact-Webhook-Replay: 1`, and the verb does not run (`draft…:864-868`; `0161-…:391-392`).
  - The identity is the route, the reference and the MAC (`0161-…:388-389`), so editing the verb's
    code does not change it.
- **What the guide (T25, `975-plan.md:713-726`) needs:**
  - copy-paste openssl-and-curl signing recipes per scheme;
  - "vary the body or the timestamp on every test";
  - "use `curl -i` to see the replay header".
- **Delight opportunity.** A `restact webhook sign --scheme … --secret-file … --body @f` helper that
  prints the headers, and `restact call` printing "replayed: the verb did not run" (post-release
  follow-up).
- **Amendment:** A-dx-9 and A-dx-13.

**F10. Debugging a production refusal: the owner has no view, and the operator gets a flood.**
- **The owner has no channel.**
  - `webhook-audit:` lines (`0161-…:351-353`) reach only the operator. On a multi-tenant host the
    owner sees the sender's dashboard saying `503`, which is identical for all six step-5 reasons
    (`draft…:925-927`), or `503 guard-full` for up to 72 hours when the owner's cap fills
    (`0161-…:407-409`).
  - F7 catches most binding errors at deploy. Revocation, rotation and `owner-changed` happen later.
- **The operator has no metric, and a flood instead.**
  - Every refusal writes a line, including `missing-header` from scanners on a public route.
  - Observability already has the pattern to copy: per-feature counters without a route label
    (`docs/operate/observability.md:110-125`, for example `restact.egress.calls`), and a dropped-line
    counter for a rate-limited log (`restact.guest.log.dropped`).
- **Amendment:** A-dx-10, and an owner-visible status as a filed post-release issue (A-dx-13).

**F11. The F5 detail and M5's account.**
- **The wording.** The F5 text (`0161-…:452-456`) is clear and actionable. My only conditions are
  that both tools can act on it (F1) and that the bridge's `deploy_verb` description lists
  `runs_as=caller` (`0161-…:575-582`).
- **The webhook account** (D20) is invisible to authors except as a `429` `quota` at step 8. The
  T19 `429` detail (`975-plan.md:568`) should say it is the owner's webhook account, not the
  owner's own, or an owner will chase the wrong quota.

**F12. The release gate (M9). The mechanism is good, and the copy and fallback notes need care.**
- **Copy.** The boot line "names the variable and says the feature is not finished in this build"
  (`0161-…:104-106`). It should end with the operator's action: unset it, or set it to `off`.
  Suggesting a debug build to an operator is the wrong direction.
- **The scope fallback.**
  - Under the fallback (`0161-…:112-114`), the draft's informative appendix (`draft…:1075-1078`)
    and any copied docs describe webhook verification, while the release refuses its switch.
  - A CHANGELOG and release-notes line, and a configuration row that says "not in this release",
    are needed. Otherwise the first operator reads the draft, sets the variable, and gets a refusal
    that looks like a bug.
- **Explicit `off`.** An explicit `=off` must boot a release build; T26's matrix covers it
  (`975-plan.md:728-742`). Keep that cell.

**F13. Q1: gaps the coordinator and the architect missed (multi-node, abuse economics, the TCB
under isolation).**
- **Multi-node rotation.**
  - The ADR handles the cache well: a 30-second TTL, a re-resolve on mismatch, and local
    invalidation (`0161-…:328-347`).
  - No operator recipe says what a sender sees during rotation on a cluster. A `github`-scheme
    sender signs with one secret, so a rotation is a window of refused deliveries on nodes holding
    the old key. That window is bounded by the re-resolve, which is itself rate-limited
    (`rate-limited` reason).
  - The guide needs a rotation recipe per scheme (research question 2). The "nodes need NTP" note
    (`0161-…:400-401`) belongs in the operator docs, not only the ADR.
- **Abuse economics for anonymous senders. This one is mainly for the Security Expert; the DX
  consequence is author guidance.**
  - Release rules: a delivery whose outcome is `400` or more releases its claim (`draft…:868-871`).
  - Under `github`, which has no timestamp, step 4 never goes stale. So a captured delivery that the
    verb answers with a 4xx can be replayed indefinitely, each run billed to the owner's webhook
    account and bounded only by that account. The draft already says so (`draft…:1000-1003`), so
    this is not a missed gap in the design; it is a missed gap in the plan's author guidance.
  - The draft's SHOULD, answer below `400` for a delivery you will not act on
    (`draft…:1004-1005`), is therefore the most important sentence in the authoring guide, and it
    needs its reason next to it. Neither T24 nor T25 (`975-plan.md:701-726`) lists it.
  - Separately, a forged delivery of the right form costs the host three store reads at step 5
    (`0161-…:325-327`) plus a log line, paid by no account. The operator's only lever is the proxy,
    and the operator docs should say so.
- **The TCB boundary under process isolation, from my lens.**
  - Verification in the parent is good DX: one behaviour on both backends.
  - The gap is detail parity. The parent re-runs D11 (`0161-…:266-268`), and the plan must
    guarantee the detail the author sees is the specific one from the worker's first refused setter,
    identical on both backends (F6e).
- **The bridge and agent users.**
  - Under the draft's SHOULD NOT (`draft…:663`), an agent user cannot invoke a verify-gated verb.
  - The plugin cheat-sheets should say so, or an agent will report "the tool is missing".

**F14. Q2: is the critical path realistic, and what to cut first?**
- **Realistic only for `verb-http-handler` alone, and only with prompt answers.**
  - The path is eight sequential cycles (`975-plan.md:763`) and 8 to 12 working days after item 1 is
    answered, plus review latency on the WIT and schema PRs (`975-plan.md:764`).
  - Every review round that bounces adds a cycle.
- **Cut first: the webhook token,** per the agreed fallback (`0161-…:112-114`): T17, T19 to T22 and
  T25 move to the follow-on token.
- **Cut second: bridge and OpenAPI niceties that change no user decision.** That means the
  per-status OpenAPI listing and the `_meta` redirect detail in T23. Keep the bridge's handling of
  a verb's own error status, which is a correctness item.
- **Never cut:** T7a, T26, the docs gates (T16 and T24's HTTP sections, `975-plan.md:480`, `:487`),
  and the CLI task in A-dx-1.
  - The CLI task is small: about one dispatch of 60 to 100 turns, in my estimate.
  - Without it, `restact deploy` silently undeclares HTTP verbs on redeploy (F8). That is a
    day-thirty bug that ships with the first token.

**F15. Q3: which draft sentences should go to PR #90 (plan §7, `975-plan.md:942-1013`).**
- **Support:**
  - 1: the MAY to refuse an action call graph. Without it, D7 is non-conformant on paper.
  - 2: events.
  - 3: the `Location` origin.
  - 4: preconditions on a non-`200`.
  - 5: a credential on a signed delivery.
  - 6: concurrency follows the cost account.
  - 7: bounding the account whenever the owner's is bounded.
  - 8: scheme fields are read whatever the ceiling holds. This prevents a real misreading by
    operators.
  - 12: the F5 MAY.
  - 13, strongly: a default ceiling name on the deny is not part of the ceiling. The literal reading
    of `draft…:355` refuses boot for a configuration the operator never wrote, which is the worst
    possible boot failure to debug.
  - 14: `rate-limited` against the key the server holds.
- **Support with a DX rider:**
  - 9: discovery keeps listing a verb whose declared names fell outside a narrowed ceiling. Add that
    its `501` detail names the missing field, so an author knows to ask the operator.
- **Not needed in the draft:**
  - 10 is informative only.
  - 11 is an issue-text fix, not draft text.
- **Also send:** the T4 tests' 13 draft-silent readings and T18's standard-webhooks entry without
  `,` (ignored), as one batch.
- **New candidate, low priority and possibly post-release:** "A server MAY tell an authenticated
  owner of a verify-gated verb which step-5 condition refused its deliveries". That keeps the
  anonymous oracle closed while unblocking owners (F10). The ADR's D16 should also match the
  appendix's `handle`-only sentence (`draft…:1092-1094`), but that is an ADR edit, not PR #90.

## Research questions

1. For GitHub, Stripe, Slack and Standard Webhooks senders: which response statuses trigger a
   retry (4xx, 5xx, timeouts), on what schedule, and for how long? This decides the guide's advice
   on answering below `400`, and whether a uniform `503` gets retried while a binding is being
   fixed.
2. Does each of those four senders support overlapping secrets during rotation? (For example,
   Stripe's multiple `v1` signatures during a roll, Standard Webhooks' space-separated signatures,
   and GitHub's single secret.) What is each vendor's documented rotation procedure? This is needed
   for a per-scheme rotation recipe on a multi-node host.
3. What is the maximum delivery body each sender sends (GitHub's documented payload cap, Stripe's,
   Slack's)? Would any real delivery exceed the 12 MiB default and be refused `too-large`?
4. Do existing webhook receivers and gateways (Svix, Hookdeck, AWS EventBridge API destinations,
   Stripe's dashboard) show the receiving owner a per-endpoint view of recent verification
   failures? What do they reveal, and to whom?
5. Which local-testing tools are conventional per sender (Stripe CLI `listen` and `trigger`,
   GitHub "Redeliver", the Svix CLI, Standard Webhooks reference signers)? A guide recipe or a
   future `restact webhook sign` should follow those conventions.

## Proposed amendments

**A-dx-1. Add a CLI task to the plan and a CLI bullet to the ADR's Channel reach.**
- **Deploy.** `restact deploy` gains:
  - `--http`;
  - `--request-header <name>` (repeatable);
  - `--http-produces <type>` (repeatable);
  - `--redirects none|same-origin|listed-origins`;
  - in PR 6, `--verify <scheme>` and `--verify-secret <ref>`.
- **`--runs-as`.** `RunsAsArg` gains `Caller`, and `--runs-as caller|owner` sends what it names
  (`cli/src/commands.rs:46-51`, `:443-446`).
- **Call.** `restact call` changes as follows:
  - It treats a non-`application/problem+json` error body as the verb's own answer. It prints the
    body as-is with a stderr lead "the verb answered <status>" and exits 1, never 4. Server problems
    keep today's exit mapping (`cli/src/exit.rs:18-25`, `cli/src/problem.rs:37-62`).
  - For a verb that discovery marks as an HTTP verb, a `201`, `302` or `303` with a `Location` exits
    0 and prints the `Location` to stderr.
  - It prints a "replayed: the verb did not run" line on `Restact-Webhook-Replay: 1`.
  - It gains a repeatable `--header name:value`.
- **Warnings.** `restact deploy` prints host `warnings` to stderr.
- **Docs.** Update `docs/cli.md`.
- **Cuts.** The deploy, call and warning parts land in PR 5; the verify flags in PR 6.

**A-dx-2. Bridge.**
- Widen `require_closed("runs_as", …, &["owner"])` to `["owner","caller"]` (`cli/src/mcp/forge.rs:137`).
- Forward the host's deploy `warnings` through the existing slot (`forge.rs:815-851`).
- Have the `deploy_verb` description name the F5 rule.
- Add these to T23.

**A-dx-3. D16 and T12, plus their Python counterpart.**
- **Scope the envelope.** Replace "calls … `handle(input)` when it defines one, else
  `invoke(input)`, and applies a returned `{status, headers, body}`" with this: the runner calls
  `handle(input)` when the script defines it, and applies its returned `{status, headers, body}`.
  Otherwise it calls `invoke(input)`, whose return keeps today's rules in both modes.
- **Define `handle`'s return:**
  - a non-object return is treated as `invoke`'s would be;
  - an object or array `body` is JSON-encoded, and a string or bytes `body` passes through;
  - `headers` keys are case-insensitive, and `content-type` goes to `set-content-type`;
  - an absent member leaves earlier setter calls in force;
  - returned members apply after the setter calls made during `handle`, and a conflicting member
    is the sticky refusal.
- **Guides and tests.** The authoring guides state that a function named `handle` becomes the
  entry point under `http=true`. T12's cells and the Python cells test each rule.

**A-dx-4. Boot lines: `warning:` on `TARGET_BOOT`.**
- **The silent drop is a bug in T3.** Fix `parse_ceiling`'s silent drop
  (`.claude/worktrees/975-t3/host/src/http_verb/mod.rs:135-158`) as T3 rework, not later. Suggested
  text: `warning: RESTACT_TRUSTED_IDENTITY_HEADER names 'webhook-id', a default verb request header; it is left out of the request-header ceiling, and verbs that declare it answer 501`.
- **The D1 no-mount line** becomes a `warning:`.
- **The per-stored-verb `501` line** becomes a `warning:` naming the verb and the missing field.
- **A new info line** prints the effective ceiling when `RESTACT_VERB_HTTP_REQUEST_HEADERS` is set.

**A-dx-5. Dependent variables are always validated, and warned about when inert.**
- Parse and validate `RESTACT_VERB_HTTP_REQUEST_HEADERS`, `RESTACT_VERB_HTTP_REDIRECT_ORIGINS` and
  the three webhook limits whatever the switches say. An invalid value refuses boot either way.
- A valid value with its switch off logs `warning: <VAR> has no effect while <SWITCH> is off`.
- `RESTACT_WEBHOOK_VERIFICATION=on` with handlers off logs the same kind of warning.
- T26 keeps the D1 no-mount line tied to an explicitly set variable, not the post-flip default.
- Add the cells to T3's or T26's boot matrix.

**A-dx-6. Refusal detail texts. Detail text only; no new codes.**
- **(a) Unknown parameters.** When an unknown parameter belongs to a token the server does not
  advertise, the detail becomes "unknown deploy parameter 'verify': it needs the feature
  'webhook-verification', which this server does not advertise".
- **(b) The staging detail.** Remove "not supported by this server" by T20.
- **(c) Request headers.** The `request_headers` detail adds "see `service.httpVerbs.requestHeaders`
  in discovery".
- **(d) D7, at deploy and at run time.** The detail becomes "an HTTP verb may call only functions in
  this version; '<callee>' is an action. Publish an event for a subscription, or write an object
  for a lifecycle hook, to start the work".
- **(e) Setter misuse.**
  - A setter or `request.header` used in a non-HTTP frame: "response.setStatus is available only to
    a verb deployed with http=true".
  - The sticky refusal names the first refused call and the rule, for example "response.setHeader('x-foo'): a verb may set only content-disposition, cache-control, content-language and location".
  - Under isolation, the served detail is the worker's first refusal. A conformance or black-box
    cell compares the detail on both backends.
- **The `429` detail.** T19's `429` detail names "the owner's webhook account".

**A-dx-7. D22: a specific deploy-time `secret-not-bound` detail.**
- When `verifiers` is malformed, the detail says so in the egress style (`host/src/egress.rs:1880-1903`).
- When it parsed but lacks the entry, the detail prints the exact expected entry,
  `{"route":"…","owner":"…"}`.
- This applies at deploy only, after the `read` check has passed. Delivery-time `503`s stay uniform.
- T20 adds the cells.

**A-dx-8. Define the deploy response members.**
- **`warnings`:** an array of strings. It is always present on deploy (empty when there are none),
  so clients need no existence check.
- **`http`:** the effective declaration after the write (request headers, `http_produces`,
  redirects, and verify scheme and reference). This is what T20's "names the kept declarations"
  means.
- **A new warning:** a profile redeploy that removes `http` from a record that had it.

**A-dx-9. T25 webhook guide acceptance contents.** Model it on `docs/guides/egress.md`.
- the end-to-end setup:
  - the secret write, with a double-encoded `verifiers` example and the exact route form;
  - the deploy with `verify`;
- a signing recipe per scheme in openssl and curl, run by a black-box suite so the docs stay tested;
- the replay trap:
  - vary the body or the timestamp;
  - use `curl -i`;
  - `github` holds identities for 72 hours;
- a triage table of all 17 audit reasons, each with its owner or operator fix;
- a "Refusals you will meet" table (deploy codes plus delivery statuses), as at
  `docs/guides/egress.md:235-246`;
- the respond-fast pattern under D7;
- "answer below 400 for a delivery you won't act on", with the reason (F13);
- a rotation recipe per scheme for multi-node hosts;
- NTP;
- "a verify-gated verb is not offered as an MCP tool", in the cheat-sheets.

**A-dx-10. Observability.**
- Emit `webhook-audit:` lines under a dedicated tracing target, such as `restact.webhook.audit`, so
  `RESTACT_LOG` can tune them.
- Rate-limit lines from steps 1 to 4 per reason, with a dropped-line counter like
  `restact.guest.log.dropped`.
- Add a counter `restact.webhook.deliveries` with `scheme`, `outcome` and `reason` labels and no
  route label.
- Document both in `docs/operate/observability.md`.
- This is cuttable to post-release only together with the webhook token.

**A-dx-11. Names.**
- Rename `RESTACT_WEBHOOK_REPLAY_MAX` to `RESTACT_WEBHOOK_MAX_REPLAY_IDS`, and
  `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER` to `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`.
- Keep `RESTACT_VERB_HTTP_REQUEST_HEADERS`. Its `docs/configuration.md` row leads with "Adds…; a
  default name cannot be removed", and A-dx-4 logs the effective ceiling.

**A-dx-12. Release gate copy and fallback notes.**
- **Boot line:** `error: RESTACT_WEBHOOK_VERIFICATION=on, but webhook verification is not finished in this release; unset the variable or set it to off`.
- **Under the scope fallback:** a CHANGELOG and release-notes line, and a configuration row saying
  the feature is not in this release.
- **T26** keeps the release-build `=off` boot cell.

**A-dx-13. File post-release issues instead of building now.**
- an owner-readable verification status for a verify-gated verb (the last refusal reason and time;
  owner-only);
- a `restact webhook sign` helper;
- optionally, the step-5 owner MAY for PR #90 (F15).

## Provisional votes

- **M1:** approve. I weighed the WIT shape lightly, since it is the Architecture and REST:ACT
  experts' domain. Script and SDK authors never see the ten worlds if the SDK feature hides them.
- **M2:** approve-with-conditions: the D7 deploy and run-time refusal details name the action and
  the workaround (A-dx-6d).
- **M3:** approve-with-conditions: D16 and T12 limit the `{status, headers, body}` envelope to
  `handle` and define its return rules (A-dx-3), and setter-misuse and sticky-refusal details name
  the call and the fix, identical on both backends (A-dx-6e).
- **M4:** approve. I weighed the cryptographic and isolation internals lightly. The parent-side
  verification gives identical behaviour on both backends, which is the DX property I care about.
- **M5:** approve-with-conditions: the CLI and bridge can send `runs_as=caller` and surface the
  host's `warnings` (A-dx-1, A-dx-2); the deploy response's `warnings` and `http` members are defined,
  with a warning when a redeploy drops `http` (A-dx-8); the deploy-time `secret-not-bound` detail
  names the expected `verifiers` entry (A-dx-7).
- **M6:** approve-with-conditions: the webhook guide documents the replay trap, the `curl -i`
  check and the 4xx-releases-the-claim guidance (A-dx-9).
- **M7:** approve. Its only user-visible effect is rotation timing, which A-dx-9's rotation recipe
  covers.
- **M8:** approve-with-conditions: the dropped-default-name boot line is implemented as a `warning:`
  (fixing the silent drop in T3 at `mod.rs:135-158`), the effective ceiling is logged when the
  variable is set, and the `request_headers` refusal points at discovery's ceiling
  (A-dx-4, A-dx-6c).
- **M9:** approve-with-conditions: dependent variables are always validated, and warned about when
  their switch is off (A-dx-5); the release-gate line tells the operator to unset the variable or
  set it to `off`; and the scope fallback ships a release note and configuration row (A-dx-12).
- **M10:** approve-with-conditions: add the CLI task (A-dx-1) to PR 5 (the verify flags to PR 6);
  make A-dx-9 T25's acceptance list; and cut in the order of F14 (the webhook token first, never
  T7a, T26, the docs gates or the CLI task).
- **M11:** approve-with-conditions: rename the replay caps to `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and
  `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`, and document that `RESTACT_VERB_HTTP_REQUEST_HEADERS`
  only adds (A-dx-11).
- **M-final:** approve-with-conditions: A-dx-1, A-dx-3, A-dx-4 and A-dx-5 are adopted before the
  `verb-http-handler` token switches on. Those four change what a user can do or see at first
  contact. A-dx-6 to A-dx-12 are adopted before the `webhook-verification` token switches on, or
  are recorded as issues with a rationale.
