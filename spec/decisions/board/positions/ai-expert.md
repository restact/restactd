# AI Expert — position (Phase 1)

## Verdict summary

I support ADR-0118. The guard is a structural, host-enforced seam, which is the only kind of
defence that holds once agents are the clients: it does not depend on a model noticing anything,
and it closes a cross-tenant pivot that a prompt-injected agent with an ordinary write bearer can
run today. My conditions are on the seams agents actually touch. First, the operator exemption as
written would cover an agent holding the operator's delegated write grant, because `is_operator`
does not look at delegation (the restact#285 gap, which is live because delegation is on by default).
Second, the new `409` arrives in a context where the host's own error text and every cheat-sheet
tell an agent to do exactly the thing that now fails. Third, D9's stated visitor mitigation
(sub-tokens) does not exist on the reference host. S5, the one H5 mitigation that needs neither model
vigilance nor class-owner action, should be tracked rather than left as "later".

## Proponent case

- **It is a boundary, not a prompt.** Agents create objects freely, at paths derived from
  convention, and restact-mcp exposes `put_object` and `deploy_verb` by default (ADR-0093 line 136;
  `mcp/CLAUDE.md` configuration surface). Before this ADR, an agent steered by injected content and
  holding alice's ordinary write bearer can `PUT ws` above bob's `ws/2`, deploy `ws:get`
  `exec=public`, and from then on bob's reads of his own object return attacker text. The strict
  gate only asks whether the caller owns `ws` (`host/src/management.rs:368`). D1 turns that into a
  `409` no matter how the model was steered. Prompt-layer defences cannot do this.
- **It shuts an injection channel into the highest-trust content an agent reads.** Accessor
  dispatch serves verb output as the object's representation, with no marker
  (`host/src/lib.rs:3640-3690`). An agent's `get_object` on its own user's object therefore cannot
  tell stored data from an ancestor owner's code. For existing objects the guard makes "my user's
  own object" mean what the agent assumes it means.
- **It also shuts a spend vector.** The `llm` use-grant is evaluated under the runs-as-caller
  principal (ADR-0095 lines 70-73), so a squatter's inherited `update`/`set`/`delete` accessor
  (actions) can spend from any connector the descendant's owner can read, on that owner's own
  writes. The guard removes this for existing objects.
- **No kill switch suits agent operators.** Agents are routinely given host-configuration work (the
  `restact-host-config-deploy` skill teaches the env surface). A goal-driven agent that hits a `409`
  while seeding reaches for whatever knob makes it go away. With D7, the only such knob is
  `RESTACT_OBJECT_BINDING=implicit`, and that already warns at boot (ADR-0113). This is opinion, but
  it is also an argument against Q6's `RESTACT_ANCESTOR_CREATORS`.
- **D8 helps evaluation.** Today the same tool call can run different code in-process and under
  process isolation, or before and after a restart (`registry.rs:611` `max_by_key` over `Vec`
  order; restact#370). With a total, specified order, behaviour seen in an evaluation is the
  behaviour seen in production, and a client can compute the winner from discovery.
- **Consent at creation (D6) is the only consent an agent can actually give.** An agent could not
  act on a per-dispatch consent check either. Bounding what can sit above an object is worth more
  than asking the client.

## Adversarial case

- **The exemption is defined by request shape, not by who is acting.** "Direct request" cannot tell
  a human operator from a model the operator configured. restact-mcp forwards whatever bearer it has
  ("its whole authority is the bearer token it forwards", `mcp/CLAUDE.md`). On dev and self-hosted
  hosts, the auth skill teaches minting any subject or role from the shared secret
  (`plugins/restact-client/skills/restact-auth-tokens/SKILL.md`, "Minting an HS256 token"). The
  delegated token, which is ADR-0109's agent credential, passes `is_operator` unchanged
  (`management.rs:190-193`; the delegation record is deliberately not a `Principal` field,
  `delegation.rs:4-7`). An injected agent working for an operator is the one actor D1's carve-out
  lets squat above anyone.
- **Agents will hit the new 409 from inside a loop the docs created.** The strict-binding `409` detail
  says "create it (PUT /v1/{obj})" (`management.rs:385`). Every cheat-sheet repeats it
  (`error-codes.md:19`, `restact-publish-verbs/SKILL.md:98`, `publish-options.md:50`,
  `seeding-playbook.md:110`). The forge loop tells the agent to deploy whenever no tool answers
  (`mcp/src/bridge.rs` instructions, step 5). Following that advice now produces
  `409 ancestor-claim`, whose specified detail offers no next step (D4). The cheat-sheet remedies for
  a `409` are "new key" (retry) or "create the object first" (what the agent just did). The ADR
  makes the bridge hint conditional ("if the bridge maps codes to hints"). It does, for
  `delegation-bound` and `invalid-source` (`problem.rs:110-126`, `forge.rs:374-381`).
- **The shadow problem (H5) is worst for agents, and the stated mitigation is wrong.** restact-mcp
  builds one tool per discovered pattern, carrying that pattern's description (`tools.rs:27-38`,
  `:177`), and forwards the concrete `__path` for the host to resolve (`tools.rs:313-358`). An agent
  that picks `ws_{id}__pageView` on the class's description, with `__path: ws/1`, runs alice's
  shadow with the agent's full authority, and it can also spend (above). D9 and the proposed draft
  bullet send the visitor to path-scoped sub-tokens. On the reference host a sub-token cannot invoke
  any verb (`sub_tokens.rs:11-35`, the v1 amendment). The reduced-authority invocation that does
  exist is a read-only delegated grant (ADR-0109 D5), and the ADR does not mention it.
- **D5 assumes client behaviour agents will not show.** "That client pre-creates its roots and
  verifies ancestor ownership before trusting dispatch." `$owner` is not in the representation, and
  `?meta=policy` is manage-gated (draft §Representations, the `$owner`/`$policy` rows). The only
  path is `?meta=provenance` on each ancestor, which is optional and read-gated (draft
  §provenance-facet). No skill teaches it, and no agent will do it unprompted.
- **H2 remains, and agents are its natural vector.** Predictable paths, children created before
  containers, and no inspection of intermediate ancestors are how agents behave by default. D8 then
  gives a planted container's owner precedence (`ws/1/pages/{id}` beats `ws/1/{id}/{id}`).

## Findings

**F1 — The guard closes the injected-agent cross-tenant pivot structurally (supports M1, M2).**
Evidence: the #292 repro; the strict gate admits on ancestor ownership alone (`management.rs:368`);
restact-mcp's write and deploy tools are default-open (ADR-0093 line 136, `mcp/CLAUDE.md`). Under D1
the pivot becomes a `409` that model behaviour cannot route around. The alternative evasion routes
are already closed: a leading wildcard is refused `409`, and root scope is operator-only
(`management.rs:214-245`).

**F2 — The Context table omits two consumers that matter for agents.** (a) Injection: accessor
output is served as the object's representation with no marker (`lib.rs:3640-3690`). The draft's
only "defining object" signal is the SHOULD header on `GET …:verb/code` (draft §resolution, line 491;
the host's `Content-Location` at `management.rs:1361-1370`), and nothing marks an invocation or a
dispatched CRUD. (b) Spend: the `llm` use-grant is principal-scoped, not verb-scoped (ADR-0095 lines
70-73, item 3), so any action running as the caller, whether inherited, shadowed or hijacked, can
spend from the caller's readable connectors. Functions cannot, because `llm.complete` is effectful
(ADR-0095 D4; ADR-0109 lines 225-229). Both strengthen the High rating and change no decision.

**F3 — D1's operator citation does not match the code, and the gap is live today (M6).**
`is_operator` checks only `sub_scope` (`management.rs:190-193`). The delegation record lives beside
the principal, never inside it (`delegation.rs:4-7`). Delegation is on by default whenever a JWT
secret is set (`docs/configuration.md:186`). The upload path refuses only read-only grants
(`deny_change`, `management.rs:610`) before `root_scope_decision` (`:974`) consults `is_operator`
(`:228`). So a write-grant delegated token whose subject is the operator passes the root-scope gate
now. restact#285 says "blocked until delegation is enabled", and delegation is enabled. I found this
by reading and have not reproduced it. If D1 reuses `is_operator` as cited, the guard exempts an
operator's agent. The board input's test plan has a "delegated operators are refused" cell, but D1's
text implies the existing function already does this.

**F4 — An agent with the operator's ordinary credential is the operator for D1 (M6, H6).** restact-mcp
holds no authority of its own and forwards the configured bearer (`mcp/CLAUDE.md`). The bridge's
header set is closed: `Authorization`, `Content-Type`, `If-Match`, `If-None-Match` and
`Idempotency-Key` (`mcp/src/host.rs:560-568`). H6 calls operator acts "trusted, audited", but an
injected agent's `put_object` is neither, and D1 does not say whether an exempted create is logged.

**F5 — The new 409 lands in a loop the host's text and the skills create (M4).** Evidence is in the
Adversarial case. In addition, the in-band guide an agent reads before forging lists no binding
failure at all (`mcp/src/guide/authoring-core.md:93-100`). The house precedent for an actionable
refusal already exists: the root-scope detail ends "(bind it to an object you own instead)"
(`management.rs:236-240`). The refusal detail should be non-identifying, say plainly that the error
is not retryable, and name the next step.

**F6 — Channel reach misses two agent-facing sources.** `docs/http-api.md:456` lists `409` only as
"idempotency conflict" (already stale for `object-binding`). That file is a `sources.lock` canonical
(`plugins/tools/sources.lock`, line 1), so editing it trips `make plugins-check` and forces the
distilled cheat-sheets to be re-blessed: the existing mechanism that keeps agent docs in step. The
other missing source is `mcp/src/guide/authoring-core.md`, the guide the bridge serves.

**F7 — D9 and the draft bullet name a mitigation that does not exist (M9).** A sub-token cannot invoke
a verb, function or action, on the reference host (`sub_tokens.rs:11-35`). In the draft it may not
write (draft §path-scoped-tokens, rule 2, line 1462). So "invokes with reduced authority
({{path-scoped-tokens}})" (ADR lines 347-348) is false for the reference host. The real option for an
agent visitor is a read-only delegated grant: `GET` function invocations only, actions refused
(ADR-0109 D5, lines 219-223), and no spend (F2b). It bounds a shadow to lying, meaning its output is
injected text, and stops it writing or spending.

**F8 — Shadows break the link between a tool's description and the code it runs (H5).** The
evidence is the bridge mechanics in the Adversarial case. The remote facet's template-aware
`invoke_verb` has the same property (ADR-0093 lines 47, 157-160: "Prompt-injection defense is the
client's obligation"). S5 (ADR lines 264-266) is the one H5 mitigation that needs neither the
model's vigilance nor a class owner's seal. The bridge knows which pattern each dynamic tool came
from, so it can pin every call automatically, and a `412` would turn a hidden substitution into an
explicit choice of tool. The ADR leaves it as "a good fit for restact-mcp later" with no issue.

**F9 — D5's client fallback is an unsupported claim about agent behaviour (M5).** See the Adversarial
case. The bridge's instructions are static and not derived from the host (`bridge.rs:1129-1131`), but
`host_features` is a live discovery read that is always listed (`mcp/DESIGN.md` M9 D22), so the
bridge can surface the token's absence cheaply.

**F10 — D8 helps agent reliability; adopt it (M8).** Nondeterministic dispatch
(`registry.rs:601-611`) undermines both evaluation and incident replay. A total order also lets the
bridge's `kind_for_route` pick the host's winner instead of refusing when same-shape templates
disagree on kind (`tools.rs:219-237`). That is a follow-up, not a condition.

**F11 — Sealing under delegation needs a stamp (M10, phase 2).** A seal takes the override right
away from other principals and outlives the grant that set it. ADR-0109 D6(c) stamps only writes
that leave a verb running as its owner, and hook writes. A steered agent with a write grant could
replace a class definition and seal it, removing instance owners' only defence (D9 shadowing), and
the seal would persist after revocation. `409 verb-sealed` needs the same bridge and cheat-sheet
treatment as F5.

**F12 — H2 is the residual most exposed to agents (M12).** This is opinion from usage patterns,
supported by the guide's own warning that intermediate segments are usually not objects
(`authoring-core.md:35-44`). The interim mitigation the seeding playbook already teaches for apps,
containers before children (`seeding-playbook.md:42-45`), is absent from the client-side
data-plane guidance an agent uses ad hoc.

**F13 — Observability: the test plan has no bridge-level check, and the verb-tier error surfaces
differ.** `buffer_foreign_set` refuses while the guest is running, so the guest sees the code. The
bound `object.set` commit and `persist_atomic` refuse after the guest returns (D2). An uncaught
refusal inside a JS verb is likely to reach the caller as `script-error` rather than
`ancestor-claim` (`error-codes.md`, "Script-tier runtime errors"). What an agent sees should be
pinned per site.

## Research questions

1. When a tool result has `isError: true` with both `content` text and `structuredContent`, which
   does the model actually receive in Claude Code, Claude Desktop, Cursor, VS Code (Copilot agent
   mode) and the OpenAI Agents SDK? This decides whether the bridge's first text line is the only
   reliable channel for the `ancestor-claim` guidance (A-ai-expert-4).
2. What do the MCP specification and its security best-practices documents (current revision)
   say about tool-definition integrity: "rug pull", tool poisoning, or a call reaching different
   code than the definition the client approved? Is there precedent for a client pinning the
   identity of the code a call reaches (a definition hash or `If-Match`-style precondition)? This
   bears on S5 and A-ai-expert-7.
3. Are there documented incidents or independent (non-vendor) research where a prompt-injected agent
   with write tools created or modified resources in a namespace shared with other tenants (for
   example the 2025 "toxic agent flow" reports against the GitHub MCP server)? The aim is to size
   agent-driven squatting (H2), and so the priority of the parent-authority follow-up.
4. What guidance exists, from the MCP spec or from model vendors' tool-design guides, on signalling
   retryable versus non-retryable tool errors to a model? Are there independent measurements of
   agents retry-looping on HTTP `409` compared with `403` in tool results? Discount vendor
   benchmarks.
5. Is there prior art for explicit, per-request "break-glass" admin bypasses that need both a
   privileged principal and an explicit request signal (for example S3 Object Lock's
   `x-amz-bypass-governance-retention` header with the `s3:BypassGovernanceRetention` permission, or
   Kubernetes impersonation headers)? How are they audited? This bears on A-ai-expert-3.

## Proposed amendments

- **A-ai-expert-1 (M6, D1).** Replace the parenthetical "`management::is_operator` … never a
  sub-scoped or delegated principal" with: "a principal `is_operator` matches **and** whose request
  carries no ADR-0109 delegation record; `is_operator` alone does not check delegation
  (restact#285), so the guard's predicate must." Fix restact#285 in the same change or before it.
  Add delegated-operator refusal cells for data-plane `PUT` and the `auto-create` deploy.
- **A-ai-expert-2 (M6, H6).** H6 gains: "An agent configured with the operator's ordinary credential
  is the operator for D1. Give agents a delegated grant (ADR-0109) or a non-operator principal." Add
  the same sentence to `plugins/restact-client/skills/restact-auth-tokens/SKILL.md` and
  `plugins/README.md`. D1 states that each exempted create is written to the operator log with its
  path and subject.
- **A-ai-expert-3 (M6, recommended, not a condition).** The reference host applies the exemption only
  to a direct request that carries an explicit override signal (a header, name provisional), and the
  draft's MAY clause gains "that explicitly request the exemption". The bridge's closed header set
  (`host.rs:560-568`) means an agent cannot exercise the exemption through restact-mcp even with an
  operator bearer. An operator who forgets the signal gets the `409` as a warning. This is honest
  about its limits: it is not a boundary against an agent that has a shell and the operator bearer.
- **A-ai-expert-4 (M4, D4).** The refusal detail becomes non-identifying and actionable: "objects
  owned by another principal exist below '<X>'; this is not retryable — create the object at a path
  you control, or ask the host operator". It names X, which the caller chose, and never the
  descendants. `Problem::into_tool_error` renders `ancestor-claim` with that guidance (the precedent
  is `delegation-bound`, `problem.rs:110-123`), and so does `deploy_verb` under `auto-create`. The
  strict `object-binding` detail (`management.rs:385`) adds that creating the object may itself be
  refused `ancestor-claim`.
- **A-ai-expert-5 (M4, Channel reach).** Add `docs/http-api.md` (the error table, line 456) and
  `mcp/src/guide/authoring-core.md`: rows for `object-binding` and `ancestor-claim` in "What fails
  when", plus "bind a forged verb to an object you own" in the forge workflow. Split
  `error-codes.md`'s `409` row by `restact_code` (`idempotency`, `object-binding`, `ancestor-claim`,
  `conflict`), with `ancestor-claim` marked not retryable, and make the same edit in
  `restact-publish-verbs/SKILL.md:98`, `publish-options.md:50` and `seeding-playbook.md:110`. Add one
  black-box assertion in `mcp/scripts/m7-data-tools.sh`: `put_object` above a foreign object yields a
  tool error whose first text line names `ancestor-claim`.
- **A-ai-expert-6 (M9, D9/H5/draft).** Replace "invokes with reduced authority
  ({{path-scoped-tokens}})" and D9's sub-token sentence with: "invokes under a read-only delegated
  grant ({{delegated-tokens}}), which admits only function invocations, which can neither change
  state nor spend; a path-scoped sub-token ({{path-scoped-tokens}}) reads stored representations
  without running any accessor."
- **A-ai-expert-7 (M9, H5).** File S5 (the client definition pin) as a tracked follow-up issue that
  names the restact-mcp dynamic tools and the facet's `invoke_verb` as its first consumers, and cite it
  in H5. Note in the issue that the draft's defining-object header on `:verb/code` (draft line 491)
  is the read-side precedent.
- **A-ai-expert-8 (Context, H5).** Add a Context row: "Typed connectors (`llm`, ADR-0095): an
  inherited action runs as the caller, so it may spend from any connector the caller may read." H5
  gains "a shadow action can spend a visitor's model budget; a read-only delegated grant prevents
  it."
- **A-ai-expert-9 (M5, D5).** Rewrite the client-fallback sentence as non-normative and accurate:
  such a client can check each ancestor's creator through `?meta=provenance`, where offered. The
  bridge flags a host that advertises `object-binding` or `object-policy-inheritance` without
  `ancestor-creation-guard`, in `host_features`'s result and as a startup warning line.
- **A-ai-expert-10 (M10, D10 phase-2 text).** Setting or clearing `sealed` under delegation is a
  stamping write (ADR-0109 D6(c)), and a stamped seal is ignored while its grant is not live.
  `verb-sealed` gets the A-4/A-5 treatment.
- **A-ai-expert-11 (M12).** Before adoption, file the parent-authority follow-up as an issue with a
  named trigger. H2's interim mitigations add agent-facing guidance in `restact-data-plane`: create
  container objects before their children, and prefer server-unique ids for children.

## Provisional votes

- M1: approve
- M2: approve (weighed lightly; the scope is security and architecture, and I find no agent-specific objection)
- M3: approve (weighed lightly; store cost and correctness are outside my lens)
- M4: approve-with-conditions: A-ai-expert-4 and A-ai-expert-5 (an actionable, non-identifying detail; the bridge renders the code; 409 cheat-sheet rows split by `restact_code`; the guide and `http-api.md` rows; one m7 assertion)
- M5: approve-with-conditions: A-ai-expert-9 (D5's client claim made accurate; the bridge surfaces the token's absence)
- M6: approve-with-conditions: A-ai-expert-1 and A-ai-expert-2 (the exemption excludes delegated principals explicitly, with #285 fixed with it or first; H6 names the agent-holding-the-operator-credential residual; exempted creates are logged). A-ai-expert-3 is recommended, not required
- M7: approve
- M8: approve
- M9: approve-with-conditions: A-ai-expert-6 and A-ai-expert-7 (correct the reduced-authority mitigation; track S5 as an issue cited in H5)
- M10: approve-with-conditions: A-ai-expert-10 (a seal set under delegation is a stamping write)
- M11: approve (weighed lightly; operator tooling, outside my lens)
- M12: approve-with-conditions: A-ai-expert-11 (follow-up issue with a trigger; agent-facing interim guidance)
- M-final: approve-with-conditions: the M4, M6 and M9 conditions above are met (A-ai-expert-1, 2, 4, 5, 6, 7); A-ai-expert-8 is folded into Context
