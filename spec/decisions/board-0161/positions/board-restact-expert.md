# REST:ACT Expert — position (Phase 1)

## Verdict summary

ADR-0161 follows the HTTP Verbs draft closely on the wire. It gets the hard parts right: the per-frame
request state, the parent-side verifier, discovery gating through one source, and the absent-server
rules. I support it with conditions, not an objection.

The coordinator's review and the architect missed three gaps, and each breaks a rule the standard
already states:
- Under process isolation, the worker commits writes and fires hooks before the parent re-checks the
  status, so the parent can answer `500 invalid-verb-response` after writes have landed (F1).
- `set-at-if` (`object-cas`) inside an always-atomic HTTP frame is undecided (F2).
- D10's deferred publish reopens ADR-0158's authorization floor for in-process events (F3).

Separately, the host as designed departs from the draft in four places. D7 narrows what the draft
fixes, D20 and D22 break a MUST, and D19 takes one side of an ambiguity in the draft's own text. The
PR #90 sentences that make those behaviours conformant should be fixed rules where they can be, not
MAYs. They should also land before either token is advertised. Plan §7 is not yet the complete list
for PR #90 (F7).

## Proponent case

**Fidelity on the wire.** The ADR does not edit the draft (ADR-0161:25-29), and almost every decision
is a direct reading of it:
- the status table and setter stickiness (D9, D11; draft:286-299, 402-438);
- the synthetic request for every non-root frame (D8; draft:359-369);
- the ceiling and the fixed deny (D12; draft:340-357);
- the nine verification steps in order, parent-only (D17; draft:770-806);
- the entry gate (D18; draft:887-895);
- the closed audit set (draft:933-951);
- the MCP facet's lead sentence and `_meta` (D15; draft:603-612).

**Small core plus advertised features.** It is done properly:
- D1 builds both tokens from the same `AppState` fields that every gate reads, as `secrets-management`
  already does (host/src/discovery.rs:400-402).
- D5 derives the accepted deploy parameters from the advertised tokens. A host without the token
  refuses `verify` through the core's unknown-parameter rule, as draft:211-214 intends.
- D3 meets the draft's rule for a held but unadvertised verb at every entry (draft:215-221).
- D2 and T26 keep a staging variable from reaching a release in a usable state.

**The evolution model is respected.**
- The WIT change is purely additive: a new file, no edit to an existing declaration (ADR-0116 D2).
- The isolation frame mode `0x03` is private between the host and its own runner, so it needs no
  standard change (D16).
- Every reference-host choice that is not on the wire is labelled host-only (ADR-0161:584-586).

**Honest about risk.** The ADR lists its own residuals plainly: the crash window, restores, github's
72 h, clock skew and portability (ADR-0161:588-628).

## Adversarial case

**The host departs from the draft in four places.** Each is ruled or reasoned, but each runs against a MUST,
a fixed table, or a normative pointer:
- **D7:** refuses an HTTP action that composes an action. The draft refuses only functions
  (draft:329-331) and fixes a commit predicate over "frames beneath" (draft:556-561, 633).
- **D19:** runs a credentialed delivery as `anonymous`. The draft's normative pointer is the core's
  "Execution identity" (draft:914-916), which gives the caller's principal (core:1297). Its gloss,
  "which is the anonymous caller's", assumes an anonymous sender, so the two disagree for alice.
- **D20:** leaves the webhook account unbounded when no quota is set (ADR-0161:376-378). The draft says
  "MUST bound each webhook account" (draft:909-911).
- **D22:** refuses a `verify=none` that the draft says to accept and only warn about (draft:691-693,
  739-741).

Plan §7 answers three of these by changing the draft to match the host, and two of them with a MAY.
A MAY without a discovery signal is a portability hole: the same deployment works on one compliant
server and is refused on another, and conformance can only test "either".

**Cross-extension interactions are missing.**
- The Objects draft forbids the CAS inside an atomic frame (objects:562-569).
- The Events floor (ADR-0158) assumes that in-process events fan out at the call.
- The isolation worker writes the shared store itself.

All three meet D9 and D10, and neither the ADR nor the plan mentions them.

**Ten worlds freeze at the release.** The plan's case for them rests partly on a claim the current
discovery code already contradicts (F10).

## Findings

**F1 — Under isolation, the commit verdict and the served status can disagree (high; Q1, the TCB).**

The facts:
- The isolation worker writes the shared store: "a worker process EXISTS and may write the shared
  store" (host/src/process_exec.rs:495-499).
- The worker also runs lifecycle hooks (`WireResponse.hook_usage`, process_exec.rs:161-164).
- D13 has the parent re-check the assembled response against *its own* record, and turns a breach
  into `500 invalid-verb-response` (ADR-0161:266-268).
- That code's registered meaning is "the server discarded what it set and its writes" (draft:673).
- At 400 or more, D21 releases the claim (draft:868-870), so the sender redelivers and the verb runs
  again on top of writes that persisted.

The parent and worker can disagree without any compromise:
- Each resolves the record separately. ADR-0161:263-265 already concedes the skew for request headers.
- Suppose a redeploy that narrows `http_produces` or `redirects` lands between the two resolutions.
  The worker then commits on a type or status that the parent refuses.

The fix:
- The parent ships the `HttpDecl` it resolved, or the record's revision, in `WireRequest`.
- The worker checks the response against that declaration. For request headers it uses the
  intersection with its own record, as now.
- The parent's re-check then fails only for a compromised worker. Keep it as defence in depth: log a
  worker-integrity line, and state the residual that a compromised worker can commit and still be
  answered `500`.

**F2 — `set-at-if` in an always-atomic HTTP frame is undecided (high; missed by both reviews).**

What the rules say:
- The Objects draft: at `atomic-invocation`, a server "MUST NOT admit the `object-cas`
  compare-and-swap within an invocation — the call MUST fail without writing — and MUST NOT advertise
  the `object-cas` feature" (objects:562-569).
- ADR-0046:48-51 and ADR-0061:86-91 say the same.
- The host refuses at wasm_exec.rs:2532 by reading `ctx.atomic_invocation`.

What D9 changes:
- D9 makes an HTTP frame atomic whatever `RESTACT_CONSISTENCY` says (ADR-0161:176-180).
- The host stays at `conditional` and keeps advertising `object-cas`.
- T6 replaces each `atomic_invocation` test with the per-frame predicate (975-plan.md:265-266).

The two possible outcomes are both wrong:
- If T6 swaps that site too, `set-at-if` is refused silently in HTTP frames, with a detail naming a
  level the host does not run at. No ADR decision, test or draft text covers it.
- If T6 leaves that site alone, the CAS commits synchronously and breaks the commit predicate
  (draft:556-561).

The gaps in coverage:
- ADR-0161, the plan and the HTTP draft never mention `set-at-if` or `object-cas`
  (`rg` over all three finds nothing).
- D9 names only foreign `set-at`. `remove-at` "commits at the call as a `set-at` does" (objects:594,
  816), so it must be buffered too.

**F3 — D10 reopens ADR-0158's replay floor for in-process events (high; missed).**

- ADR-0158, accepted 2026-11-10, never replays an event published before a `$policy` or `$owner`
  change.
- In-process delivery "gets no check" because it "fans out at publish" (0158:221-222).
- Isolation republish reads the bus high-water `S0` before dispatch, and drops an event whose topic
  floor reached `S0` (0158:215-220).
- D10 defers in-process publication of an HTTP frame's events until after the commit, up to the
  verb's wall time later (ADR-0161:188-194).
- So an event emitted under the old authority can be sequenced after a concurrent widening, and
  becomes replayable to readers that the widening admits. That is exactly what 0158 closes.
- ADR-0161 never cites 0158.
- The fix: apply 0158's shared predicate, with `S0` captured at frame start, before publishing each
  buffered event.

**F4 — D7 narrows the draft, and a MAY is the wrong repair (medium; interop).**

- The draft's commit predicate and composition table are "fixed" (draft:633). The draft expects an
  HTTP action's subtree to be discarded (draft:556-561).
- Plan §7 item 1 proposes "A server MAY refuse" (975-plan.md:946-952). A deploy script that works
  against the draft then fails on the reference host, and no client can tell beforehand.

Make it a **fixed v1 rule** instead:
- every server refuses `http=true` with a declared action call or a `*:` pattern;
- the code is `400 invalid-call-graph` at deploy, and a named code at run time;
- a later token relaxes the rule. That is additive evolution, and the reference host's
  "lift it later" (ADR-0161:488-493) then has a wire-visible signal.

If Nathan prefers a MAY, then `service.httpVerbs` needs a member saying whether action calls are
admitted. Either way, the sentence lands before T16 advertises the token. Until then the host's
residual "Portability" (ADR-0161:620-622) is a known conformance failure.

**F5 — For a credentialed delivery the draft's text is ambiguous, not silent (medium; spec
fidelity).**

- Draft:914-916: the verb "runs with the authority the 'Execution identity' section of {{RESTACT}}
  sets, which is the anonymous caller's unless the verb runs as its owner". The pointer it defers to
  sets "the caller's principal" (core:1297), so for a signed delivery that also carries alice's bearer
  the pointer says alice and the gloss says anonymous.
- D19 runs a credentialed delivery as `anonymous`, while evaluating `execute` against the credentialed
  caller (ADR-0161:366-369). That follows the gloss.
- Plan §7 item 5 treats this as an assumption the draft leaves unstated (975-plan.md:965-968). It is
  closer to an internal conflict, because the normative pointer reads the other way.
- The 2026-11-05 ruling stands. Under it, PR #90 must *replace* draft:914-916 with a MUST: a verified
  delivery runs with the anonymous principal's authority, or its owner's under `runs_as=owner`,
  whatever credential it carries; the credential is still authenticated and `execute` is evaluated
  against it.
- That rests on ADR-0142's "narrow freely" rule, which is only `proposed` (0142 frontmatter), or on a
  new core extension point (core:339). Otherwise a second server built from the draft runs alice's
  signed delivery as alice, and the two servers diverge on what the verb can write.

**F6 — D22 and D20 contradict MUSTs (medium).**

- **D22 (F5 ruling).** It refuses a `verify=none` that draft:691-693 says a server "MUST accept".
  - §7 item 12 proposes a MAY.
  - Recommend a MUST for every server instead. The reason, a silent change of authority, does not
    depend on the server, and uniformity removes a portability split.
  - The detail text in M5 is clear and points only at values the host accepts. `runs_as=caller` is
    accepted (host/src/management.rs:890-896).
- **D20.** It leaves the webhook account unbounded with no quota (ADR-0161:376-378), against "MUST
  bound each webhook account" (draft:909-911).
  - §7 item 7 changes the draft to match the host.
  - That is coherent only if PR #90 also rewrites "The account bounds that spend" (draft:1000-1005)
    and the Cost consideration (draft:1021-1022). Core E12 says the extension "states how a server
    bounds" the cost (core:384-392).
  - Otherwise the host needs a finite default bound for webhook accounts.

**F7 — Plan §7 is incomplete as the PR #90 list (medium; Q3).**

Missing from it:
- **F8's `Location` serialization.**
  - The bytes the host sends differ from the verb's text: dot segments are resolved, and WHATWG's
    special-scheme query set encodes `'`.
  - The draft requires a rebuilt value only for `Content-Disposition` (draft:445-447). Conformance
    vectors that compare the echoed text would fail on the reference host.
- **The CAS rule of F2.**
- **`Idempotency-Key` on verify-gated routes (F9).**
- **The per-owner replay cap answered as capacity `503`** (draft:873-874 speaks only of "cannot
  record").
- **A bound on the `http_produces` count.**
  - T3 review I2 calls for one (975-t3-review.md:103-117).
  - The fixed table bounds only request header names (draft:628), so a host bound is a silent
    narrowing.
- **The task notes' readings.**
  - T4's 13 readings (975-t4-tests.md:55-83).
  - T18's scheme readings (975-t18-tests.md:20-24; 975-t18-review.md:143-147).
  - These are conformance-vector material. They belong in the registry entries' test vectors
    (draft:1058-1060), or two servers will disagree on `malformed-header` and `mismatch`.
- **Drift in the informative appendix.**
  - "four environment variables" (draft:1073), when the host now uses seven.
  - "keeps delivery identities for the minimum retention" (draft:1091-1092), when the host keeps them
    to the signed timestamp plus 360 s (ADR-0161:389-392).
  - A Mem store whose deployments do not survive a restart (ADR-0161:417) against "MUST keep them
    across a restart" (draft:860-861). One sentence settles it.

**F8 — On PostgreSQL, a claim's lapse comes from the evaluating node's settings (medium; Q1,
multi-node).**

- The lapse is the request timeout plus the maximum wall time (ADR-0161:415-416), "folded in" to the
  `INSERT … ON CONFLICT` (ADR-0161:440).
- The table stores only `claimed_at` (975-plan.md:516-521).
- So a node with a shorter timeout lapses a claim that another node is still running, and the delivery
  runs twice. The draft forbids that: "not while the first delivery could still be running"
  (draft:870-871).
- The fix: a `lapse_at` column, set at claim time from the claiming node's own lapse in database time.

**F9 — `Idempotency-Key` on a verify-gated route is unspecified (low-medium).**

- The host ignores the key for anonymous principals, and otherwise keys it on label, route and key
  (host/src/invoke.rs:276-287).
- D19 runs as anonymous after authenticating the credential. D14 adds the v2 envelope (ADR-0161:283-284).
- Neither says which principal keys a verified delivery, or where the lookup sits relative to steps 1
  to 8.
- State it plainly: a verify-gated route ignores `Idempotency-Key`, and the replay guard is its
  deduplication. Add a PR #90 sentence, since the draft's Idempotency paragraph (draft:582-585) is
  silent too.

**F10 — The case for ten worlds is partly wrong (medium; M1).**

- **The core and the precedent.** The core adds "a NEW interface (and a NEW WIT *world*)"
  (core:995). Precedent adds a few worlds, not a doubling: `event` added two (wit/event.wit:37,47)
  and `llm` three (wit/llm.wit:103,111,122).
- **The plan's claimed benefit.** Option A says "discovery's world name stays a function of what the
  verb imports" (975-plan.md:782-785).
- **What discovery does today:**
  - it never emits an `llm` world (host/src/discovery.rs:624-638), although the schema's `world`
    enum lists all three;
  - the descriptor already carries `capabilities.interfaces`, the import set (discovery.rs:556-557),
    which is restactd#1302's direction, half-built.
- Ten worlds are still acceptable: additive, about 40 lines.
- But they freeze permanently at the release (ADR-0116 D5, 0116:109-116). The maintainer should
  answer item 1 on the corrected facts, and T11 must fix the `llm` derivation, or the new names
  become enum values that no host emits.

**F11 — When T1 merges, against the freeze (medium; Q2).**

- If `verb-http-handler` does not switch on before the public release, `request`, `response` and ten
  worlds freeze in `0.1.0` with no released host granting them (D2: the import is refused,
  ADR-0161:97-98).
- Any WIT lesson learned in T5 to T16 then needs a new package version (ADR-0116 D5).
- So T1 should merge to main only once there is a go decision that the token switches on before the
  release. Otherwise it stays on its branch. The scope fallback, where webhooks slip, has no WIT
  surface and is unaffected.

**F12 — Conformance reach and statuses (low-medium; interop).**

- **Probes.** T16 writes its probes as JavaScript verbs (975-plan.md:468), so a second implementation
  without a JS tier cannot run them.
  - Conformance already ships Wasm fixtures (conformance/src/main.rs:14-16, 247-262).
  - The fix: ship T5's `http-probe` component as a fixture.
- **The import refusal status.** T1's test expects an ungranted import to be refused `400` at upload
  (975-plan.md:115).
  - The core says `403` (core:1006).
  - The host answers `403 disallowed-import` (host/src/management.rs:1399-1403).
- **What conformance may encode.** Only the draft's text. D7, D22, D12's dropping of a default name
  and the 60 s margin stay in the host's own suites unless PR #90 adopts them.

**F13 — Records fail open on older binaries (low now; Q1, mixed versions and rollback).**

- `DeploymentRecord` has no `deny_unknown_fields` (host/src/store.rs:74-75).
- A binary that predates T3 drops `http` and `verify`, and would run a verify-gated verb as a plain
  public action, unverified.
- No such binary is released, so nothing is exposed today.
- But this is the last cheap moment to add a fail-closed marker before the record format goes public:
  `requires: [token…]` on the record, with an unknown token meaning `501`. Otherwise every later
  extension field repeats the hazard in mixed-version PostgreSQL clusters and binary rollbacks.

**F14 — ADR bookkeeping (low; status honesty).**

- **The `amends` list is incomplete** (ADR-0161:3):
  - D20 rekeys ADR-0144's in-flight cap ("Key. The requesting principal's label", 0144:24) and the
    quota keys (ADR-0057, ADR-0145);
  - D9 touches ADR-0061 and ADR-0127;
  - D10 touches ADR-0158.
- **ADR-0153**, which ADR-0161 amends, is itself `proposed`.
- **PR 2** merges code for proposed decisions. That is acceptable, since it is inert behind T26.
  But ADR-0161 must be accepted before T16 advertises, and "Approvals this design waits on"
  (ADR-0161:25-29) should list the PR #90 sentences that make D7, D19, D20 and D22 conformant.

**F15 — Abuse economics (Q1; weighed lightly, since these belong to the Security Expert).**

- **Forged deliveries** are bounded by bandwidth and the MAC semaphore (ADR-0161:322-324). The
  semaphore is host-wide, with no fairness per owner, so a flood at one route delays every owner's
  genuine deliveries up to the request timeout.
  - Whether that loses deliveries depends on sender retry behaviour (research question 2).
- **Owners who sign their own deliveries.** Four of them fill the host's guard (ADR-0161:604-605). On
  a host with self-service identity that is a low bar, and every route answers `503` for up to 72 h.
  In my opinion the default share should be 1/16.
- **Released deliveries** on a host with no quota run without bound (F6).
- **The U+0001 account key** rests on every identity path refusing control characters (root CLAUDE.md,
  "External subjects are restricted"). Pin that with a test.

**F16 — Downstream burden (low).**

- **stackumi's Rust surface is untouched.** It uses only `restactd::run`, `RouteHandler`,
  `RouteContext::mediated_call` and telemetry (stackumi/src). So D17's move of `SecretValue` and
  D21's new `SharedState` methods break nothing there.
- **A bump past PR 5 and PR 6** changes stackumi's host:
  - two tokens turn on by default;
  - verify-gated routes reachable by anonymous callers open on any stackumi host with a secrets
    mount, which egress implies;
  - a new PostgreSQL migration;
  - the CORS exposed-header change (D14);
  - the runner hashes change.
- The ADR's Channel reach (ADR-0161:568-586) should name these, so that stackumi's
  `docs/host-changes.md` entry is mechanical.
- **No extra burden on the `restact mcp` bridge for redirects.** The client already follows no
  redirect on any request that carries the bearer or a body (cli/src/host.rs:100-108, 265-271;
  cli/src/client.rs:96-109). The bridge therefore sees a verb's 3xx, as T23 assumes.

**F17 — Q1: gaps the coordinator and architect missed.**

- **Multi-node:** F8; F13; and node-config skew. Different `RESTACT_VERB_HTTP_REQUEST_HEADERS` values
  make discovery and the `501` answer differ by node. In my opinion the docs should require identical
  configuration across nodes.
- **The TCB under isolation:** F1. The rest of the boundary is sound:
  - keys never reach the worker;
  - the verified mark is set only by the parent;
  - the runners' authority does not grow, because every setter is host-validated.
- **Cross-extension:** F2 and F3.
- **Abuse economics:** F15.

**F18 — Q2: the critical path, and what to cut.**

- **Realism.**
  - The path T1 → T5 → T6 → T8 → T15 → T16 is realistic for `verb-http-handler` alone.
  - Both tokens in 8 to 12 days is tight (975-plan.md:763-764).
  - The real long pole is approvals: item 1, the schema, and the PR #90 sentences of F4 to F7. The
    plan counts these only as "review latency".
- **What to cut first:** `webhook-verification`, the pre-agreed fallback. That removes T17, T19 to
  T22, T25 and the urgency of item 5.
- **What to cut next:** draft SHOULDs and informative items only:
  - D16's `handle()` sugar;
  - the OpenAPI per-status listing (draft:660-661);
  - the bridge enhancements of T23. The client already stops at a 3xx.
- **Never cut a draft MUST without a PR #90 change.** That covers the `listed-origins` grant,
  accessors and the facet.

**F19 — Q3: the sentences for PR #90.**

From plan §7:
- **Item 1** (D7), as a fixed v1 rule (F4).
- **Item 2** (events): "publishes no event the frame published".
- **Item 3** (the `Location` origin).
- **Item 4** (preconditions when the status is not 200).
- **Item 5** (D19), as a MUST that replaces draft:914-916 (F5).
- **Item 6** (concurrency follows the cost account), as a SHOULD.
- **Item 7** (an unbounded owner account), only together with the security-consideration rewrite
  (F6).
- **Item 8** (scheme fields are read whatever the ceiling holds), as a MUST.
- **Item 9** (a narrowed ceiling keeps the listing).
- **Item 12** (D22), as a MUST (F6).
- **Item 13** (a default name on the deny).
- **Item 14** (what `rate-limited` promises).

Item 10 becomes an informative note. Item 11 is issue text, not draft text.

Add everything listed in F7.

## Research questions

1. Do wit-component and cargo-component, at the versions this repo pins (wit-bindgen 0.63), drop a
   world's imported interface when the core module never calls any of its functions? If they do, a
   guest built against a superset world imports only what it uses, and per-combination worlds are not
   needed for authoring (F10).
2. Do GitHub, Stripe, Slack and Svix (Standard Webhooks) retry a delivery automatically after a `503`,
   a `409` or a timeout, and on what schedule? Is GitHub's redelivery manual only? The answer decides
   whether `guard-full`, `in-flight` and waits on the MAC semaphore lose deliveries (F15).
3. For values that match the draft's form-1 `Location` grammar, exactly which bytes does the WHATWG
   serialization (the `url` crate 2.x) change, against base `https://origin.invalid`? For example
   `'` in the query, `%2e` and `%2E` segments, and the case of percent-encodings. The answer is needed
   to write the F8 draft sentence and conformance vectors that compare serialized forms.
4. Do existing webhook receivers or gateways (the Standard Webhooks reference libraries, Svix,
   Hookdeck) keep replay identities across a restart, and do they add a skew margin beyond the
   5-minute tolerance? This calibrates PR #90 item 5 and D21's 60 seconds against practice.

## Proposed amendments

- **A-restact-1 (ADR D13; plan T8).**
  - `WireRequest` carries the parent's resolved `HttpDecl`, or the record revision.
  - The worker checks the response against it before it commits. For request headers it intersects
    with its own record, as now.
  - A breach the parent then finds is logged as a worker-integrity failure.
  - Residual risk: "a compromised worker can commit writes and still be answered 500".
  - T8 test: a redeploy that narrows `http_produces` between parent and worker never yields persisted
    writes together with a `500`.
- **A-restact-2 (ADR D9; plan T6).** Add a decision:
  - in an HTTP frame, `set-at-if` fails without writing (`unsupported-consistency`), with a detail
    naming the HTTP frame, not the level;
  - a deployment with `http=true` whose `requires` names `object-cas` is refused `400`;
  - D9 names `remove-at` beside `set-at`;
  - T6 tests both;
  - PR #90 gains a sentence: "In an HTTP verb's frame a server refuses the `object-cas`
    compare-and-swap as the Objects draft requires at `atomic-invocation`, unless it commits it
    atomically with the frame's write set."
- **A-restact-3 (ADR D10; plan T6).**
  - The in-process buffer captures the bus high-water `S0` at frame start.
  - Before publishing each buffered event, it applies ADR-0158's shared floor predicate: drop the
    event, with a seq-0 `gap`, when the topic's floor has reached `S0`.
  - Add a T6 test.
  - Cite ADR-0158.
- **A-restact-4 (ADR D21; plan T17).**
  - The PostgreSQL `webhook_replay` row gains `lapse_at`, set at claim time as the database's
    `now()` plus the claiming node's lapse.
  - The lapse test compares `now()` with that column, never with this node's configuration.
  - A PostgreSQL leg runs two nodes configured with different timeouts.
- **A-restact-5 (ADR D14).**
  - "A verify-gated route ignores `Idempotency-Key`; the replay guard is its deduplication."
  - Add a test.
  - Add a PR #90 sentence.
- **A-restact-6 (plan §0; ADR "Approvals").** A new gate: PR #90 carries the sentences that make D7,
  D19, D20, D22, F8's `Location` and A-restact-2 conformant.
  - Those for `verb-http-handler` block T16's switch-on.
  - Those for `webhook-verification` block T22's.
  - ADR-0161 is accepted before T16.
- **A-restact-7 (plan §7).**
  - Reclassify item 1 (F4), item 5 (F5) and item 12 (F6) as fixed rules (MUST), not MAYs.
  - Tie item 7 to the rewrite of the Released deliveries and Cost considerations.
  - Add F7's missing items, with T18's readings as test vectors in `registries/webhook-schemes.md`.
- **A-restact-8 (plan T1).**
  - Change the test to `403 disallowed-import` (core:1006).
  - Gate: T1 merges to main only with a go decision that `verb-http-handler` switches on before the
    public release (F11).
- **A-restact-9 (plan T11; item 1).**
  - T11 derives world names for `llm` as well as `http` (discovery.rs:624-638).
  - Item 1 is restated to the maintainer with the corrected facts of F10, and the answer to research
    question 1.
- **A-restact-10 (plan T16).**
  - T5's `http-probe` ships as a Wasm conformance fixture, with JavaScript probes optional.
  - Conformance asserts only draft text; host-specific narrowings go in `scripts/*-test.sh`.
- **A-restact-11 (ADR D4).** Before the first release, either:
  - add `requires: Vec<token>` to `DeploymentRecord`, where a token the binary does not implement
    gives `501` before the verb runs; or
  - file it as a release-blocking issue.
- **A-restact-12 (ADR frontmatter).**
  - Add 57, 61, 127, 144, 145 and 158 to `amends`, or to References where nothing changes.
  - Note that ADR-0153 is proposed.
- **A-restact-13 (ADR Channel reach).** Add a "Downstream" line listing what a stackumi bump past
  PR 5 and PR 6 changes (F16).
- **A-restact-14 (ADR D20).** Either:
  - give webhook accounts a finite default bound when no quota is configured; or
  - make D20 depend on PR #90 adopting item 7 together with the security-consideration rewrite (F6).

## Provisional votes

- **M1:** approve-with-conditions. A-restact-9: T11 fixes the world derivation, and item 1 is
  restated with the corrected facts. A-restact-8: T1 does not merge to main without a go decision on
  switching `verb-http-handler` on before the release.
- **M2:** approve-with-conditions. The PR #90 sentence is a fixed v1 refusal: `400 invalid-call-graph`
  at deploy and a named code at run time, relaxed later by a token. If it is a MAY, `service.httpVerbs`
  gains a member saying whether action calls are admitted. Either way it lands before T16 switches
  the token on.
- **M3:** approve-with-conditions. A-restact-2 (`set-at-if` and `remove-at` in HTTP frames),
  A-restact-3 (the ADR-0158 floor for buffered events) and A-restact-5 (`Idempotency-Key` on
  verify-gated routes).
- **M4:** approve-with-conditions. A-restact-1: the worker commits on the same response verdict the
  parent will serve, and the compromised-worker residual is stated.
- **M5:** approve-with-conditions. A-restact-14, and PR #90 carries D19 (a MUST replacing
  draft:914-916) and D22 (a MUST) before T22 switches the token on. F5's wording is fine as written.
- **M6:** approve-with-conditions. A-restact-4 (`lapse_at` on PostgreSQL), keep item 5 as a MUST, and
  correct the informative appendix's retention sentence.
- **M7:** approve.
- **M8:** approve-with-conditions. F8's sent serialization and D12's default name on the deny go on the
  PR #90 list, and conformance compares `Location` values after WHATWG serialization, never as echoed
  text.
- **M9:** approve. I weighed the build mechanics (`debug_assertions`) lightly. The downstream note
  goes in A-restact-13.
- **M10:** approve-with-conditions. A-restact-6, A-restact-7, A-restact-8 and A-restact-10. I weighed
  the sizing and the calendar lightly; they belong to the Engineering Expert.
- **M11:** approve.
- **M-final:** approve-with-conditions. F1, F2 and F3 are resolved in ADR-0161 (A-restact-1 to
  A-restact-3) before it is accepted, and the PR #90 sentence set of A-restact-6 gates each token's
  switch-on.
