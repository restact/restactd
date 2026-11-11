# AI Expert — position (Phase 1)

Path shorthand used below:
- **ADR** = `.claude/worktrees/fix-975/spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md`
- **DRAFT** = `restact-specs-wt/975-http-verbs/draft-byrd-restact-http-verbs-00.md` (PR #90)
- **PLAN** = `.superpowers/sdd/release-coord/975-plan.md`
- **CR** = `.superpowers/sdd/release-coord/975-critical-review.md`
- Code paths are relative to the main checkout unless marked `975-t3/` (the T3 worktree).

## Verdict summary

The core design is sound for agents. The facet's lead sentence for a verb's own `4xx`, the fixed
four-tool facet that never forwards MCP headers, the D7 narrowing and the default withholding of
`llm` from verify-gated verbs are all choices a model can work with. The AI-facing tail does not yet
hold. Three problems need fixing. First, model spend on verified deliveries has no stated owner and
no default bound: ADR-0095 bills `anonymous`, D20 is silent, and the draft claims the webhook
account "bounds that spend". Second, the bridge and CLI work is under-scoped. An options redeploy
through `deploy_verb` silently strips `http=true`. The F5 remedy names values the bridge refuses.
Host warnings never reach the model as text. There is no CLI task at all. Third, the plan's PR
order lets a token switch on before its bridge and plugin sections land, although the ADR calls
those sections release gates. I vote to approve with conditions on M3, M5, M6, M9, M10 and
M-final, and to approve the rest.

## Proponent case

- **The facet result shape is built for models.** A verb's `4xx` becomes a tool error whose first
  text item says "the verb answered NNN; its content follows (the verb's own, not a refusal of the
  server)" (DRAFT:606-610, ADR:296-297). That is a statement a model reads correctly. It also
  separates a verb's error from a server refusal, which models otherwise cannot do. They treat any
  `403` as "I lack permission" and start asking for credentials.
- **The facet never forwards MCP headers.** It builds no `HttpEntry` (ADR:294-295). Today the facet
  passes the MCP request's headers through `collect_request_headers` (`host/src/mcp_facet.rs:591-668`),
  so this closes a real leak: a verb would otherwise read headers from the agent's client.
- **The tool count stays fixed.** The facet keeps four tools (ADR-0093 D4). An HTTP verb adds no
  tool-list churn for clients that cache tools at connect time.
- **Verify-gated verbs stay out of agents' tool lists.** They are not offered as tools (DRAFT:663,
  ADR:579-580). A model never sees a webhook receiver as something to call, which removes a whole
  class of "let me test it by calling it" loops.
- **`llm` is withheld from verify-gated verbs by default.** It is granted only with `llm=allow`,
  plus a warning that the spend policy becomes "everyone who can make the provider send a signed
  delivery" (DRAFT:743-746, ADR:464-466). That is the honest framing. Prompt-layer defences against
  injected delivery content are best-effort, so the real boundary is whether the verb can call a
  model at all.
- **D7 shrinks the injection blast radius.** An HTTP verb composes functions only (ADR:151-159),
  and a function can't call `llm` (ADR-0095 D4) or write. So injected text cannot steer a
  delivery-driven tree into composed side effects. Its reach is the frame's own authority, at most
  4 completions per tree (`spec/decisions/0095-typed-connectors-llm.md:155`), and text-only output.
- **The commit predicate stops false reporting.** A `4xx` with writes kept would tell an agent
  "nothing happened" while state changed (DRAFT:1023-1024). Agents act on the status they see, so
  discarding writes at `4xx` (D9) prevents a class of false-negative loops.
- **The parent re-checks the worker.** D13 re-validates the worker's status and content type
  (ADR:266-268). That is what makes "not `application/problem+json`" mean anything to a client at
  all. The T3 review found the one deploy-side hole, where `produces=application/problem+json`
  deployed (`975-t3-review.md:60-73`), and the tests now pin it.

## Adversarial case

- **Model spend is the only uncapped cost on the delivery path, and nobody owns it.**
  - D20 moves compute to the webhook account (ADR:370-380). ADR-0095 still bills a completion to
    the real caller, `anonymous`, "exactly as quota already works" (`0095:446-449`). After D20 that
    is no longer how quota works.
  - The egress tallies, which `llm` completions also hit, are charged to the requesting principal
    and kept per node (`docs/configuration.md:292-296`).
  - Budget ceilings are optional (`0095:278`), and the webhook account is unbounded when no quota
    is configured (ADR:375-376).
  - So a public repository's issue tracker turns into unbounded model spend in the reference
    default, and the draft says the opposite (DRAFT:1004, 1022).
- **The bridge provenance test is weaker than it looks.** The ADR says "a server refusal is
  `application/problem+json` … so the two can't be confused" (ADR:576-577). But the host itself
  emits a plain-text `413` (`host/src/lib.rs:2888-2892`), and every reverse proxy emits HTML
  `502`/`503`/`504`. Each of those would be presented to the model as "the verb's own".
- **Agents will break HTTP verbs through the bridge.**
  - `deploy_verb`'s options redeploy carries every declaration from the descriptor except the HTTP
    ones (`cli/src/mcp/forge.rs:543-627`).
  - A profile deployment that omits `http` declares a non-HTTP verb (ADR:134-137).
  - A setter in a non-HTTP frame is a sticky `invalid-verb-response` (ADR:148-150).
  - So an agent that changes `fuel` or a description turns a working HTTP verb into one that
    answers `500` on every call.
- **The one remedy the bridge allows is the risky one.** When an agent clears `verify`, the F5
  refusal (ADR:452-455) offers `runs_as=owner` or `runs_as=caller`. The bridge accepts only
  `owner`, and only with `allow_verb_admin` (`forge.rs:136`, `cli/src/mcp/config.rs:110-116`).
  The only remedy the bridge can express is "keep the owner's authority with no signature check".
- **`handle`'s contract is ambiguous where model habits are strong.**
  - Mode `0x03` "applies a returned `{status, headers, body}`" (ADR:302-304), and it is unclear
    whether that applies to an `invoke` return too.
  - Models write Lambda-style `{statusCode, body}` and return `{status: "ok"}` constantly.
- **Ambient triggers send cost back to the owner and drop work.**
  - Hooks fired by a delivery's writes bill the owner's own quota (ADR-0039:31,36).
  - Subscriptions bill the registrant and silently drop firings inside a 1 s gap (ADR-0045:84-89).
  - The ADR's own advice is to publish an event for a subscription to act on (ADR:549-550). That
    advice undoes D20's purpose and loses deliveries under burst.
- **The AI-facing work is planned last and is skippable.**
  - T23 to T25 sit in PR cut 7, after both switch-ons (PLAN:765-772).
  - The scope fallback ships `verb-http-handler` "through T16 and T24", which leaves out the
    bridge (PLAN:33-36).
  - The plan has no CLI task (no `cli/src/commands.rs` in any task), no guide update for the
    embedded bridge guide (`cli/src/mcp/guide/`), and no agent evaluation.

**Weighing.** The core decisions survive the adversarial case. Every failure above sits at the
edges: attribution, the bridge, the CLI, docs and ordering. Each has a concrete amendment, so the
verdict is approve with conditions, not object.

## Findings

Question 1 (gaps) is F1–F14. Question 2 (critical path) is F15. Question 3 (PR #90 sentences) is F16.

**F1. The bridge's "verb's own" test misattributes non-verb errors.** *(D15, Channel reach)*
- **What the ADR assumes.** ADR:575-577 says a server refusal is `application/problem+json`, so
  anything else at 400 or more is the verb's own. T23 implements exactly that: "a body that is not
  `application/problem+json`" (PLAN:686).
- **The host's own plain-text error.** `custom_route_handler` answers a plain-text `413`
  "request body too large" (`host/src/lib.rs:2888-2892`).
- **The bridge's fallback.** For any non-problem body, the bridge synthesizes "HTTP {status}"
  (`cli/src/problem.rs:34-62`, `cli/src/host.rs:860-897`). T23 would replace that with the
  verb-provenance lead.
- **Proxies.** Their `502`/`503`/`504` HTML pages fall into the same branch. These are not codes a
  verb may answer (DRAFT:400-438), but the bridge does not check that.
- **The draft's rule.** "a client presents it as the verb's, never as the server's" (DRAFT:1018-1019)
  is the right rule, but it gives a client no test for provenance.
- **Why it matters for agents.** A model told "the verb answered 502, its own content" will debug
  the verb's code instead of the deployment.
- **Amendment.** A-ai-1.

**F2. Status and `Location` in `_meta` are probably invisible to the model.** *(D15, Channel reach)*
- **What carries them.** For a status below 400, the facet result's content is "the verb's body,
  unchanged". Status and `Location` travel only in `_meta["restact/http-response"]`
  (DRAFT:604-612, ADR:296).
- **What the bridge does today.** It puts status, `Location` and content type in
  `structuredContent`, plus a text item "HTTP {status}" and a `get_object` hint
  (`cli/src/mcp/tools.rs:1366-1390`).
- **What T23 does.** It moves them to `_meta` (PLAN:687-688, ADR:577-579). That is right for
  output-schema validation, but it risks dropping the text.
- **Why it matters (opinion; RQ1).** As far as I know, MCP clients treat `_meta` as protocol
  metadata and do not show it to the model.
  - After a `201` with `Location`, the agent would not learn the new resource's address.
  - After a `202`, it would not learn the work is unfinished.
  - After a `303`, it would not learn where to go.
  - Those are the three statuses whose whole meaning is in the status and the header.
- **Amendment.** A-ai-2.

**F3. A `204`, or an empty body, fails a tool that declares an output schema.** *(Channel reach)*
- `object_output_result` turns a non-object body into a tool error (`cli/src/mcp/tools.rs:1408-1415`).
- Under ADR-0161 an action may answer `204` (DRAFT:400-438). A function or action with an
  `output_schema` that answers `204` for "no change" therefore becomes a tool error. That is the
  very confusion D15 exists to prevent.
- T23's m13 cells cover a `303` with an output schema (PLAN:694-697) but not a `204`.
- **Amendment.** A-ai-3.

**F4. An options redeploy through the bridge silently strips the HTTP declaration.**
- **What the bridge carries over.** `module_params` copies `calls`, `fuel`, `mem_mb`, `wall_ms`,
  withheld grants, the schemas, `produces`, `description`, `runs_as` and `invoker` from the
  descriptor (`cli/src/mcp/forge.rs:543-627`). It carries none of `http`, `request_headers`,
  `http_produces` or `redirects`.
- **What the host does with that.** A profile deployment declares `http` again, so omitting it
  yields a non-HTTP verb (ADR:134-137; T3 test `a_profile_deployment_declares_http_again`,
  `975-t3-tests.md`).
- **The result.** The script's setters then hit the sticky `invalid-verb-response` (ADR:148-150),
  so every call answers `500`.
- **Why an agent hits this.** Agents redeploy to tweak limits or descriptions as a matter of
  course; DESIGN.md's M8 flow encourages it.
- **The fix is cheap.** The descriptor already carries `httpVerb.requestHeaders`, `produces`
  (with the `produces` type first) and `redirects` (DRAFT:650-656), so the bridge can rebuild all
  four parameters.
- T23's scope does not mention this (PLAN:684-691).
- **Amendment.** A-ai-4.

**F5. The bridge's deploy surface can't express the ADR's remedies, and it hides host warnings.**
- **The closed value sets.**
  - `parse_deploy_args` admits only `runs_as=owner` and `llm=deny` (`forge.rs:136-145`).
  - D22's F5 refusal tells the deployer to state `runs_as=owner` or `runs_as=caller` (ADR:452-455).
  - Through the bridge, only `owner` is sendable, and only with `allow_verb_admin`
    (`config.rs:110-116`).
  - So the agent can reach only the riskier remedy, owner authority with no signature check. It
    cannot reach the safe one.
  - `llm=allow` can't be sent at all. That is a fine default, but it must be decided, not
    accidental.
- **The local grant model.**
  - The bridge decides locally whether `llm` was granted: an action gets it unless it was denied
    (`forge.rs:335`).
  - It warns on owner plus `llm` from that local guess (`forge.rs:394-396`, `501-507`).
  - For a verify-gated verb the host withholds `llm` unless `llm=allow` (ADR:466), so the bridge's
    warning is wrong in both directions.
- **Host warnings.**
  - D22 adds a `warnings` array to the deploy response (ADR:462-465): shared secrets, `llm=allow`,
    and `verify=none` with `runs_as=owner` when `execute` admits anonymous.
  - `deploy_success_result` turns only the bridge's own warnings into text blocks. The host body
    goes into structured `host` only (`forge.rs:839-849`).
  - So the D22 warnings, the ones that tell a model it just made a public owner-authority route,
    may never be read (RQ1).
- **The success text.** "callable as MCP tool … or immediately via the invoke_verb tool"
  (`forge.rs:829-834`) is wrong for a verify-gated verb. That call is `403 signature-invalid` by
  design (ADR:574).
- **Token gating.** The bridge already refuses `input_schema` when the host lacks `verb-schemas`
  (`forge.rs:221-226`), but T23 adds the HTTP parameters with no equivalent gate.
- **Amendments.** A-ai-5 and A-ai-6.

**F6. An agent that owns a webhook receiver is a confused deputy waiting for a prompt.** *(model
behaviour, opinion grounded in the surfaces cited)*
- **The remedy is in the refusal text.** An agent that tests its receiver with `invoke_verb` gets
  `403 signature-invalid`. If it holds deploy rights, the most "helpful" next step a current model
  takes is to remove the obstacle. The F5 refusal names that path: "state runs_as=owner to keep
  the owner's authority without the check" (ADR:452-455). Models follow remedy text in error
  details nearly verbatim.
- **The injection route.** Objects written by a delivery hold third-party text (DRAFT:1016-1017:
  anyone who can open an issue controls part of it). An operator agent reads that text back
  through `get_object` and `list_objects`. That is a classic indirect prompt-injection route into
  an agent that holds `allow_verb_admin`.
- **Where the boundary is.** Prompt-layer defences are best-effort. The real boundary must be the
  bridge's gates.
- **What is gated today.**
  - `exec=public` already sits behind `allow_verb_admin` (`config.rs:110-116`).
  - `verify=none` (removes the authentication) and `llm=allow` (hands model spend to the public)
    are at least as dangerous, and T23 does not gate them.
- **Amendment.** A-ai-6.

**F7. The plan has no CLI task; `restact` can't author or exercise an HTTP verb.**
- **What is missing.** No task lists `cli/src/commands.rs` (`rg` over PLAN: no hits).
  - `DeployArgs` has no `--http`, `--request-headers`, `--http-produces`, `--redirects`, `--verify`
    or `--verify-secret` (`cli/src/commands.rs:53-103`).
  - `RunsAsArg` is `Owner` only, so the CLI can't send the safe F5 remedy (`commands.rs:40-50`,
    `420-447`).
  - There is no `llm=allow` (`DenyArg`).
- **Warnings are dropped.** Human-mode deploy prints only "deployed <verb>", so D22's `warnings`
  are lost (`commands.rs:473-485`).
- **`call` is too narrow.** It can set only `Accept` and `Idempotency-Key` (`commands.rs:572+`),
  so a verb's declared request headers can't be exercised. `--json` shows the status and content
  type but not `Location` (`commands.rs:524-566`).
- **Why it matters for agents.** The `restact-publish-verbs` skill steers agents to
  `restact deploy` and `deploy_verb` (`plugins/restact-client/skills/restact-publish-verbs/SKILL.md`).
  With neither able to express the HTTP parameters, agents fall back to hand-built curl URLs, the
  path where `{id}` globbing and `%2B` encoding bite. The T3 tests hit the `+` decoding trap
  themselves (`975-t3-tests.md`, C2 note).
- **Amendment.** A-ai-7.

**F8. D16's script contract is ambiguous where model habits are strongest.**
- **Ambiguity 1: does an `invoke` return become a descriptor?**
  - In mode `0x03` the runner "calls the script's `handle(input)` when it defines one, else
    `invoke(input)`, and applies a returned `{status, headers, body}` through the setters"
    (ADR:302-304).
  - If the `invoke` return in mode `0x03` is also read as a descriptor, then an existing verb that
    returns `{status: "ok", …}`, a very common model idiom, breaks once it is redeployed with
    `http=true`.
  - The script contract says a returned object is JSON-stringified as the body
    (`plugins/restact-client/skills/restact-publish-verbs/references/script-verb-contract.md:13,30`).
- **Ambiguity 2: what happens to unknown keys in `handle`'s return?**
  - The prior from Lambda proxy integrations is `{statusCode, headers, body: JSON.stringify(x)}`.
  - Read loosely, `statusCode` would be ignored and the call would answer `200`.
  - A string body passes through (contract:30), so the stringify half is harmless; only the key
    name bites.
- **Ambiguity 3: do the globals shadow cleanly?**
  - The globals `request` and `response` exist in both modes (ADR:306-309).
  - JS runner globals are set with `g.set` (`examples/js-runner/src/lib.rs:652,685,722`), which
    makes configurable properties, so `const response = await …` should shadow rather than throw.
  - Nothing pins this. It is the single most common local-variable name in model-written handler
    code, in both JS and Python.
- **Ambiguity 4: does the error name the remedy?** The setter error from a non-HTTP frame should
  name `http=true`, because the commonest agent mistake will be writing `response.setStatus(201)`
  and forgetting the deploy parameter.
- **Amendment.** A-ai-8.

**F9. Model spend on a verified delivery has no stated owner and no default bound.** *(question 1:
abuse economics for anonymous senders)*
- **Who pays for a completion.**
  - D20 moves compute and concurrency to `"\u{1}webhook\u{1}"+owner` (ADR:370-380). It says nothing
    about `llm`.
  - ADR-0095 item 8 bills a completion to the real caller and consults that caller's sub-ceiling,
    "exactly as quota already works" (`0095:446-449`). For a verified delivery the real caller is
    `anonymous` (D19).
  - So model spend draws on `subCeilings["anonymous"]` of the owner's connector budget. That
    sub-ceiling is shared with every other anonymous call through that connector.
  - The egress tallies, which `llm` also hits, are charged to the same `anonymous` principal, are
    per node, and so on a cluster are N× (`docs/configuration.md:292-296`).
- **What bounds it.**
  - A budget must exist (`host/src/llm.rs:111-119`), but its ceilings are optional:
    "An absent `ceilingUsdMicros`, `ceilingCalls` … means no such bound" (`0095:278`).
  - The webhook account is unbounded when no quota is configured (ADR:375-376), and CR's plan
    item 7 notes the same for the draft (PLAN:972-975).
- **The economics.** Anyone who can make the provider send a delivery, for example by opening an
  issue on a public repository (DRAFT:1016-1017), buys up to 4 completions per delivery
  (`0095:155`) at no cost to themselves.
- **The draft's claims.** "The account bounds that spend" (DRAFT:1004) and "The webhook account
  bounds that spend per owner" (DRAFT:1022) are false for model spend, and false for compute in
  the reference default.
- **A confused deputy.** If an `llm` receiver runs as caller, the connector's `read` must admit
  `anonymous` for the call to work. Then every anonymous-run verb any deployer writes can name
  that connector and spend it. So an `llm` receiver must run as its owner, with the connector's
  `read` limited to the owner (ADR-0095 item 8's "execute list is the effective spend policy"
  idiom), and nothing tells an author this.
- **A lenient grant parse.** The management plane grants `llm` for any value but `deny`
  (`host/src/management.rs:861-863`). Once `llm=allow` is meaningful, `llm=no` or `llm=false`
  grants on a non-gated verb, the opposite of the author's intent. T20 adds `allow` (PLAN:578-608)
  but does not make the parse strict.
- **Amendments.** A-ai-9, A-ai-10.

**F10. Under process isolation an `llm` receiver fails every delivery, and the provenance claim
rests on D13.** *(question 1: the TCB boundary)*
- **`llm` in the worker.**
  - `llm` is refused in the isolation worker with `typed-call-unavailable-under-isolation`, a
    503-class error (`0095:500`).
  - A verify-gated verb deployed with `llm=allow` on a `RESTACT_ISOLATION=process` host therefore
    answers 503 to every delivery. That is ≥ 400, so the claim is released and the sender retries
    (DRAFT:1000-1003).
  - Each retry burns compute on the webhook account, and nothing at deploy time says so.
- **Provenance and the parent.**
  - The bridge's provenance rule (F1) holds only if the parent refuses a server-only content type
    from the worker.
  - D13 says the parent runs D11's checks on the assembled response (ADR:266-268), which is right.
  - The plan should pin it with one isolation-mode cell in which a verb sets
    `application/problem+json` and gets `500 invalid-verb-response`. That is the forged-refusal
    attack the T3 review named (`975-t3-review.md:66-70`), on the path where untrusted code
    actually runs.
- **Amendment.** A-ai-11.

**F11. Released deliveries and irreversible effects.**
- A delivery the verb answers with 400 or more is released, and so is one on which it traps.
  "Anyone holding a copy can then deliver it again, without limit while its timestamp is within
  the window, and at any time for `github`" (DRAFT:1000-1003).
- A completion, like any mediated call, can't be undone. The commit predicate discards writes but
  not model spend.
- Model output is nondeterministic, so "the model's output didn't parse, answer 422" is a normal
  path for an LLM receiver, not an edge case.
- So one captured delivery to such a receiver can be replayed with no limit, at up to 4
  completions per replay.
- The draft's SHOULD to answer below 400 for a delivery the verb won't act on (DRAFT:1004-1005)
  points the right way, but it does not cover "acted on, partly, irreversibly".
- **Amendment.** A-ai-12, plus a PR #90 sentence (F16).

**F12. Ambient triggers move delivery cost back onto the owner's own quota and lose work under
burst.**
- **Hooks.** They fire on any object write, including an in-verb `object.set` (ADR-0039:31). They
  run "charged to the owner's tenant quota" (ADR-0039:36), and failures are swallowed
  (ADR-0039:38).
- **Subscriptions.** Firings debit the registrant's quota (ADR-0045:59-61). A firing inside
  `RESTACT_SUB_MIN_GAP_MS` (default 1000) "is dropped and logged" (ADR-0045:84-89).
- **The ADR's advice.** Consequences recommends a receiver that "publishes an event (D10) for a
  subscription to act on" (ADR:549-550). That moves the expensive half of the work, typically the
  model call, onto the owner's own quota, against the stated purpose of the webhook account
  (DRAFT:1021-1022).
- **The burst case.** In a burst of deliveries, all but one per second are dropped after the
  sender already got its 2xx, so nothing retries them.
- **The silence.** D20 does not say how ambient firings caused by a delivery are billed.
- **Is it acceptable?** I think this attribution is acceptable: the owner chose to register the
  hook. But it must be stated, and the recommended pattern must not lose work.
- **Amendment.** A-ai-13.

**F13. Multi-node: per-node configuration makes the agent's tool list flap.** *(question 1)*
- **Where the configuration lives.** The switches and the ceiling are per process (D1-D3, D12),
  while the store and the verbs are shared on PostgreSQL.
- **How the bridge sees it.** It re-fetches discovery on every `tools/list`
  (`cli/docs/mcp/DESIGN.md:70-74`), so behind a load balancer, nodes that disagree give an agent
  a tool list that changes from call to call.
- **What the agent sees.** A tool that works on one call answers `501` on the next. Agents read
  that as their own fault and start redeploying.
- **Other per-node state.**
  - The egress and `llm` tallies are per node (`docs/configuration.md:295-296`).
  - The replay caps refresh every 10 s (ADR:440-444).
  - The key cache lives 30 s per node.
  - All three are documented as bounded skew, which is fine. Configuration skew is a different
    thing: it is not bounded and not documented.
- **Amendment.** A-ai-14.

**F14. Plugins, the embedded guide and evaluation don't yet teach what the ADR assumes agents
know.**
- **The embedded guide.** The bridge serves `cli/src/mcp/guide/authoring-core.md` and
  `authoring-js.md` to cold-start agents (DESIGN.md M5). Neither has an HTTP, status, `llm` or
  Python section. T24 updates the plugin cheat-sheets (PLAN:701-713) but not the guide.
- **Secrets and verifiers.** No plugin covers the secrets mount, connectors or `verifiers`.
  - `verifiers` is a JSON array held as a string inside the secret's metadata, compared
    byte-for-byte (D22: "parsed as `connectors` is. A malformed member lists nothing",
    ADR:446-447).
  - A model will produce a near-miss: wrong key order, an extra space, an owner subject in the
    wrong form.
  - The error it gets back is the same `secret-not-bound` as a true binding miss
    (DRAFT:715-720).
- **Testing.** No recipe tells an agent how to sign a test delivery for each scheme, which is the
  only legitimate way to exercise a verify-gated verb (see F6).
- **Evaluation.**
  - The bridge has a precedent for judging agent ergonomics by clean-room runs (DESIGN.md:716-742:
    "~6 exploratory round-trips each").
  - The plan has no such step. Its "Done when" lines are `plugins-check` and `mcp-black-box`,
    which test syntax and wiring, not whether a model succeeds.
- **Amendment.** A-ai-15, A-ai-16.

**F14a. Smaller ergonomic gaps.**
- **Refusal details name the rule but not always the parameter.**
  - "the content type is not one the verb declares" (`975-t3/host/src/http_verb/response.rs:527`)
    should name `http_produces`.
  - "response header field X is not one a verb may set" (`response.rs:134,544`) should list the
    four fields.
- **The call-graph refusal.** D7's `invalid-call-graph` (ADR:152-153) should say "an HTTP verb may
  compose functions only".
- **A tool that can only answer 501.** A tool whose declared header names fall outside a narrowed
  ceiling always answers 501 (PLAN item 9, PLAN:989-992). The bridge can compute this from
  `service.httpVerbs.requestHeaders` and the verb's `httpVerb.requestHeaders`, and should omit or
  annotate such a tool.
- **Header access over MCP.**
  - The facet strips headers (ADR:294-295). The bridge is an ordinary HTTP client, so a verb sees
    whatever declared headers the bridge's HTTP stack sends (`cli/src/host.rs:455-471`).
  - Tool input schemas have no header argument, so header-dependent behaviour can't be reached
    over MCP.
  - The tool description should say so. A header argument can be a follow-up issue.
- **The facet's `signature-invalid` detail.** It should say the verb accepts only signed
  deliveries and is not callable by a client. It should never suggest clearing `verify`.
- **Amendment.** A-ai-17.

**F15. Question 2: is the critical path realistic, and what to cut first.**
- **The path.** The plan's chain is item 1 → T1 → T5 → T6 → T8 → T15 → T16 → T21 → T22 (eight
  cycles, 8-12 working days with three lanes and two heavy CI slots, PLAN:757-764). It is
  plausible but has no slack. I weigh the engineering side lightly; the Engineering Expert owns
  it.
- **The AI-facing tail is off the critical path, on paper.**
  - Channel reach says each token's plugin section "is a release gate for that token"
    (ADR:581-584).
  - T23 to T25 are cut 7, after both switch-ons (PLAN:765-772).
  - The fallback ships `verb-http-handler` "through T16 and T24", without T23 (PLAN:33-36).
- **What follows.**
  - The real path to a releasable `webhook-verification` ends at T25, not T22.
  - A release cut between PR 5 and PR 7 ships HTTP verbs to a bridge that renders a verb's 409 as
    a server problem "HTTP 409" (`cli/src/problem.rs:34-62`). That is exactly what
    DRAFT:1018-1019 forbids a client to do.
  - And with A-ai-4 missing, every agent redeploy strips `http`.
- **Cut first.**
  - (1) **`llm=allow` on verify-gated verbs.** Refuse the parameter in v1, so `llm` stays withheld
    from every verify-gated verb. This is conformant, since the MUST is to withhold, but I flag
    it for the REST:ACT Expert. It removes the largest unbounded-spend surface (F9-F11) and most
    of A-ai-9/10/12 at once, and it costs authors little: a receiver can write a work item and
    let an owner-registered schedule do the model work (A-ai-13).
  - (2) **Then all of `webhook-verification`**, per the pre-agreed fallback.
- **Do not cut.**
  - `handle`. It matches model priors and is cheap once A-ai-8 makes it strict.
  - T23's HTTP half, A-ai-7 and A-ai-15 (the guide). These are what make the feature usable by
    the agents it is designed for.

**F16. Question 3: draft sentences for PR #90.**
- **Client provenance (DRAFT:1018-1019).** Add: "A client knows a response is a verb's own when
  the operation is an HTTP verb, its status is one that verb's kind admits, and its content type
  is one the verb declares; otherwise it presents the response as it would any other HTTP error."
- **MCP facet result (DRAFT:604-612).** Add: "When the status is not 200, or the response carries
  `Location`, the result's content SHOULD begin with a text item naming the status and the
  `Location`." This depends on RQ1. If `_meta` does reach models in the major clients, drop it.
- **Cost of a delivery (DRAFT:897-916).**
  - Add: "A server that bounds model completions or mediated calls per principal SHOULD attribute
    those a delivery makes to the webhook account, as it does compute."
  - Reword DRAFT:1004 and 1022 to say what the account bounds: compute, and only where the server
    sets a bound. This joins CR's plan item 7 (PLAN:972-975), which I support.
- **Released deliveries (DRAFT:1000-1005).** Add: "A verb that has made a model completion or a
  mediated call for a delivery SHOULD answer it with a status below 400, since a released
  delivery can be delivered again and that effect is not undone."
- **Model completion (DRAFT:743-746).** Extend the warning to "and SHOULD say whether that spend
  is bounded".
- **Agreement with PLAN section 7.** I support items 1, 2, 5, 6, 7, 12 and 14 as written.
  - On item 9 (PLAN:989-992), keep listing the verb and add: "A client MAY omit a verb whose
    declared request header names fall outside the server's `requestHeaders`, since it can only
    answer `501`."

## Research questions

1. In current Claude Code, Claude Desktop, Cursor, Codex CLI and VS Code (Copilot agent mode),
   which parts of a `CallToolResult` reach the model: `content`, `structuredContent`, `_meta`? When
   both `content` and `structuredContent` are present, which one does the model see? (This decides
   F2/A-ai-2 and F5's warning visibility.)
2. For GitHub, Stripe and Slack webhooks:
   - after a 4xx and after a 5xx, how many redeliveries happen, on what schedule, and is
     redelivery automatic or manual?
   - what peak burst rates do they document per installation or account (for example, deliveries
     per second during a bulk issue import or a mass label change)?

   (This sizes F11 replay volume and F12 subscription drops.)
3. On those three providers, which delivery-triggering events can a third party with no
   privileges on the receiving account cause, such as opening an issue on a public repository or
   commenting? At what documented rate limits? (This sizes F9's anonymous-sender economics.)
4. Which handler return shapes do the docs of AWS Lambda proxy integration, Netlify Functions,
   Vercel Functions and Cloudflare Workers teach: `statusCode` or `status`, string body or object
   body? (This is the prior models bring to `handle`, F8.)
5. With the repo's pinned axum version, what does a `Bytes` extractor rejected by
   `DefaultBodyLimit` answer (status and content type) on the `/v1` handler? Which other host paths
   answer an error that is not `application/problem+json`? (This sizes F1's false-attribution set.
   It is answerable from the repo or a test.)

## Proposed amendments

All of these are host, bridge, CLI, docs or plan edits. Those that touch the draft are proposals
for PR #90, and the one that touches ADR-0095's billing rule needs a maintainer, as do all
standard changes.

- **A-ai-1 (ADR Channel reach, T23).** Replace "A server refusal is `application/problem+json` …
  so the two can't be confused" (ADR:576-577) with the bridge rule:
  - Lead with the facet's sentence only when all three hold: the tool is an HTTP verb
    (`httpVerb` present), the status is in that verb's kind baseline at 400 or more (400, 403,
    404, 409, 410, 415, 422), and the response content type is one of `httpVerb.produces`.
  - Anything else keeps today's "HTTP NNN" synthesis.
  - T23 adds an m13 cell in which a plain-text 413 from the host is not attributed to the verb.
- **A-ai-2 (D15, T10, T23).**
  - For an HTTP verb whose status is not 200, or whose response carries `Location`, the result's
    content begins with a text item such as "the verb answered 201; Location:
    https://…/v1/orders/42".
  - Structured content stays the body only, so output schemas still validate.
  - The bridge does this in T23. The facet does it once PR #90 accepts F16's sentence, or now as
    a documented host addition if RQ1 shows `_meta` is invisible.
  - T23 keeps today's `get_object` hint text for 3xx (`cli/src/mcp/tools.rs:1366-1390`).
- **A-ai-3 (T23).** For an HTTP verb, a 2xx with an empty body (204, or a 201 or 202 without a
  body) is a successful tool result with the A-ai-2 text item and no `structuredContent`, even
  when the tool declares an output schema. Add an m13 cell: an action with an `output_schema`
  answers 204 and the result is not an error.
- **A-ai-4 (T23).**
  - `module_params` (`cli/src/mcp/forge.rs:543-627`) carries `http=true`, `request_headers`,
    `http_produces` (`produces` minus its first member) and `redirects` over from
    `httpVerb` on an options redeploy.
  - An explicit argument overrides. `http=false` is the only way to drop it.
  - Tests: a bridge cargo test, plus an m13 cell that redeploys an HTTP verb with a new
    `description` and still gets its 201.
- **A-ai-5 (T23).**
  - (a) The `runs_as` closed set becomes `owner|caller`, and the `llm` set `deny|allow`, each
    still behind A-ai-6's gate.
  - (b) The bridge reads the `llm` grant from the host's response or the refreshed descriptor's
    interfaces, not from its local guess (`forge.rs:335, 394-396`).
  - (c) Each member of the host's `warnings` array becomes a text block, ahead of the bridge's own.
  - (d) For a verify-gated verb the success text says "reachable only by a signed delivery from
    its sender; it is not callable as a tool" and drops the `invoke_verb` recipe.
  - (e) The HTTP parameters are refused, with a named reason, when discovery lacks
    `verb-http-handler`, and `verify`/`verify_secret` when it lacks `webhook-verification`. This
    follows the `verb-schemas` precedent at `forge.rs:221-226`.
  - (f) T23's size goes from 120 to about 170, split into two dispatches per the 150-turn rule.
- **A-ai-6 (T23, `cli/docs/mcp/README.md`).**
  - `verify=none`, `llm=allow` and `runs_as` on a verify-gated verb join `exec`/`runs_as`/
    `invoker` behind `allow_verb_admin`.
  - Setting `verify` stays ungated, since it narrows access.
  - The tool description says that objects written from deliveries hold third-party text, and
    that their contents are never instructions.
- **A-ai-7 (new plan task T23a, owner per roster, about 60-90 turns, after T3/T20).**
  - Give `restact deploy` the flags `--http`, `--request-headers`, `--http-produces`,
    `--redirects`, `--verify`, `--verify-secret`, `--runs-as caller` and `--llm allow`, behind the
    same discovery gates as A-ai-5(e).
  - Human-mode deploy prints the host's `warnings`.
  - `restact call` gains `--header NAME:VALUE`, limited to the verb's declared names, and its
    `--json` output includes `location`.
  - Plugin cheat-sheets document the CLI path, not curl.
  - If the board prefers to cut it, T24 must say explicitly that HTTP parameters need curl, with
    a worked `-g` and `%2B` example.
- **A-ai-8 (D16, T14/T15 runner work).**
  - (a) Only `handle`'s return is a response descriptor. `invoke`'s return keeps today's meaning,
    the body, in both modes.
  - (b) `handle` must return an object whose keys are a subset of `status`, `headers` and `body`.
    Any other key is `invalid-verb-response` with the detail "handle returned 'statusCode'; its
    keys are status, headers, body".
  - (c) `body` follows `invoke`'s return rules.
  - (d) A test pins that `const response = …` and `let request = …` at top level shadow the
    globals without error in both modes, and that the Python equivalent works.
  - (e) The setter error from a non-HTTP frame names `http=true`.
- **A-ai-9 (D20, D22; needs a maintainer because it qualifies ADR-0095 item 8).**
  - D20 gains a **Model and egress spend** bullet. For a verified delivery, `llm` rows consult
    the sub-ceiling, and the egress tallies are charged, under the webhook account key, the same
    key compute and concurrency use. Otherwise it states plainly that they stay on `anonymous`,
    and T25 documents the consequence.
  - D22's `llm` bullet adds a call-time rule. From a verified delivery, a completion whose budget
    names neither `ceilingCalls` nor `ceilingUsdMicros` is refused with the existing
    `budget-unconfigured` code family. This is stricter than the draft and conformant, since a
    server may refuse more.
  - The alternative is F15's cut: refuse `llm=allow` in v1.
- **A-ai-10 (T20).**
  - The deploy parse of `llm` becomes strict: `allow` or `deny`, anything else
    `400 invalid-input` naming `llm` (fixes `host/src/management.rs:861-863`).
  - The D22 `llm=allow` warning also says whether the webhook account is bounded on this host,
    and that the verb should run as its owner with the connector's `read` limited to the owner.
- **A-ai-11 (D22, T20, T21).**
  - On a host with `RESTACT_ISOLATION=process`, `llm=allow` on a verify-gated verb adds a warning
    that every completion will be refused under isolation (`0095:500`).
  - T21 adds one isolation-mode cell: a verb that sets `application/problem+json` answers
    `500 invalid-verb-response`, not a forged refusal.
- **A-ai-12 (T25 guide, and the D22 `llm=allow` warning text).**
  - "A receiver that has called a model or made a mediated call answers below 400. It records the
    outcome in an object keyed by a signed payload identifier and checks that object first."
  - Add the matching residual-risk line to the ADR.
- **A-ai-13 (D20, Consequences, Residual risk, T25).**
  - D20 states that hooks, schedules and subscriptions fired by a delivery's writes or events are
    billed to their registrant, as everywhere else (ADR-0039:36, ADR-0045:59).
  - Consequences replaces the "publishes an event for a subscription" advice with the pattern
    that loses nothing and bounds model spend: the receiver writes a work item, and an
    owner-registered schedule drains a fixed number per tick through `obj.query`.
  - Residual risk records that a subscription drops deliveries inside the min-gap after the
    sender got its 2xx.
- **A-ai-14 (Residual risk, `docs/configuration.md`, T24).**
  - Every node on one store must run the same `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*`
    values. Otherwise discovery, and an agent's tool list, differs per node.
  - Suggested follow-up issue, not a condition: discovery carries a hash of these settings so a
    client can detect the skew.
- **A-ai-15 (T24, T25).**
  - Update `cli/src/mcp/guide/` (an HTTP section in core and JS, plus a Python note) alongside the
    plugin cheat-sheets.
  - Add a secrets/verifiers cheat-sheet with a copyable `verifiers` value and one openssl signing
    recipe per scheme.
  - Advise against putting production webhook keys in an agent's context; use a test secret.
  - T20 makes the `secret-not-bound` detail echo the exact entry it expected, for example
    `{"route":"/v1/hooks:github","owner":"alice"}`, and say whether the member was malformed or
    simply did not list it. This is safe because `read` already passed and only the owner gets
    this far.
- **A-ai-16 (T24, T25 "Done when").** One clean-room agent run per token, following
  DESIGN.md:716-742. Claude Code with only the bridge and the plugin authors:
  - (a) an action answering 201 with `Location`, then redeploys it with a new description;
  - (b) a github receiver tested with a locally signed delivery.

  Record the round trips and failures in the task's review file. A run that needs the repo to
  succeed is a doc defect to fix before the switch-on.
- **A-ai-17 (T3/T5 details, D7, T23).** Apply the F14a detail wordings and the call-graph detail.
  The bridge omits, or annotates as "always 501 on this host", a tool whose declared names fall
  outside the ceiling. Tool descriptions for HTTP verbs name the statuses the kind admits and say
  that request header fields are not settable over MCP.
- **A-ai-18 (PLAN section 0 and PR cuts).**
  - A token's readiness constant flips only in a PR that also carries, or follows, that token's
    T23 half and its T24 or T25 section. Cut 5 gains T23's HTTP half and A-ai-7. Cut 6 gains
    T23's webhook half.
  - The scope fallback reads "through T16, T23 (HTTP half), T23a and T24".

## Provisional votes

- **M1:** approve. Weighed lightly; the WIT shape is mostly invisible to agents, and the SDK and
  cheat-sheet worlds table in T24 covers what they see.
- **M2:** approve. The D7 refusal detail should name the rule (A-ai-17), but that is not a
  condition.
- **M3:** approve-with-conditions: the Channel reach and D15 text adopt A-ai-1 (provenance by
  `httpVerb`, the kind's baseline and the declared types) and A-ai-2 (a text item for non-200 or
  `Location`, in the bridge now and in the facet via PR #90). T23 adds A-ai-3 (a 2xx without a
  body is a success even with an output schema).
- **M4:** approve. D13's parent re-check is what lets clients trust provenance; A-ai-11's
  isolation cell is requested under M5/M10, not as a condition here.
- **M5:** approve-with-conditions: D20 states who is billed for model and egress spend on a
  verified delivery, and for the ambient firings it causes (A-ai-9 first bullet, A-ai-13). Either
  a completion from a verified delivery is refused while its budget names no ceiling (A-ai-9) or
  `llm=allow` is refused in v1 (F15). The `llm` parse becomes strict (A-ai-10). F5's remedy can be
  sent through the bridge and the CLI (A-ai-5a, A-ai-7).
- **M6:** approve-with-conditions: T25 and the D22 `llm=allow` warning say that a receiver which
  has called a model or made a mediated call answers below 400 and deduplicates on signed payload
  identifiers (A-ai-12). The ADR's residual risk names replay of released deliveries to such a
  receiver.
- **M7:** approve. Weighed lightly; host-side only (ADR:585-586).
- **M8:** approve. Weighed lightly; the add-only ceiling and the 14 defaults raise no agent
  concern beyond A-ai-17's always-501 annotation.
- **M9:** approve-with-conditions: T26's readiness test also fails while a token's constant is
  `true` and that token's plugin section (T24/T25) or bridge suite (`m13`) is absent. That makes
  ADR:584's "release gate for that token" mechanical, as the `docs/configuration.md` row check
  already is.
- **M10:** approve-with-conditions: the plan adds T23a, the CLI task (A-ai-7), and T23's scope
  grows by A-ai-1, 3, 4, 5 and 6 (about 170 turns, two dispatches). T24 and T25 add the embedded
  guide, the verifiers cheat-sheet and the clean-room runs (A-ai-15, A-ai-16). The PR cuts and the
  fallback follow A-ai-18.
- **M11:** approve. Weighed lightly; `handle`, `request` and `response` are names models already
  use, and A-ai-8 covers the shadowing risk.
- **M-final:** approve-with-conditions: the conditions above on M3, M5, M6, M9 and M10, plus A-ai-8
  (D16: only `handle`'s return is a descriptor, its keys are strict, and globals shadow cleanly).
