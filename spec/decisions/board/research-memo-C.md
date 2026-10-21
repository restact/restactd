# Research memo C: stackumi impact, agent clients, timing (ADR-0118 board)

Researcher (non-voting), 2026-10-17. This memo answers Section C of `research-questions.md`
(C1–C7). It takes no position on the motions.

**Conventions**
- Local citations are `path:line`. `stackumi/` means `/home/chris/code/stackumi` at `bf2dfdad`
  (2026-10-17).
- `restact/` means this worktree, `/home/chris/code/restact/.claude/worktrees/sec-binding-adr`.
- "Inference" marks a conclusion I drew rather than read.
- "Vendor" marks a source written by a party selling the product or service it describes.

---

## C1. Stackumi: who creates collection roots, how `ws/<wsid>` is born, and late ancestor creation

> (a) Which principal creates the collection roots (`ws`, `ws/<id>`, …), and when, relative to
> user writes beneath them? (b) Is `ws/<wsid>` created by a data-plane PUT or by a verb's bound
> `object.set`, and is `wsid` unpredictable? (c) Does any flow, seed or migration create an
> intermediate (`ws/<id>/pages`, `ws/<id>/tables`) or a root AFTER other principals' descendants
> may exist? Those would start returning 409.

### (a) Who creates the roots, and when

**Literal roots are created by the seed script, running as the operator ("steward") identity,
before the port is exposed.**
- `stackumi/scripts/seed-workspace.sh` runs credentialed when `STACKUMI_SEED_BEARER` is set
  (header, lines 116–131).
- It creates:
  - `ws`, the engine parent:
    `put "ws" '{"kind":"wsEngineRoot","$policy":{"read":["public"],"write":["owner"]}}'` (`:236`).
    This root is deliberately left unmarked, so it does not govern `ws/{id}` (`:58-77`).
  - the `apps` index, create-if-absent with `read:public` (`:266`);
  - `agent-setup`, create-if-absent (about `:337`);
  - `members`, credentialed only (`:1377`);
  - `templates` and `templates/{personal,work,school}` (`:1519-1560`).
- It also deploys the `ws/{id}:*` engine verbs, whose anchor is `ws` (`:402-500`).
- Every seed write is a merge-PUT, so a re-run updates objects rather than creating them.

**The runbook orders seeding before exposure because of a land-grab window.**
- `stackumi/docs/deploy.md:251-266`, "Seed before you expose the port", says the first
  authenticated write to a literal root becomes its owner.
- `stackumi/docs/deploy.md:810` says to re-run `seed-workspace.sh` after every roster change. This
  is a re-run, not a first creation.

**Whose identity is "the steward"?** On Skylab it is `chris`'s everyday account
(`stackumi/docs/deploy.md:826`). A dedicated steward is tracked as stackumi #603.

**Below the roots, other principals create objects:**
- **The workspace root `ws/<w>`** is created by the user who creates the workspace (see (b)).
- **The agent anchor `ws/<w>/agents/<slug>`** is created by the agent itself, using its own minted
  bearer (`stackumi/agent/src/workspaceWatch.ts:159-192`).
- **The ledger objects under that anchor** are created by the workspace owner
  (`stackumi/client/src/builderSetup.ts:391-430`). See (c)1.

### (b) How `ws/<wsid>` is created, and whether the id is predictable

**It is a data-plane PUT made by the creating user, not a verb's bound `object.set`.**
`stackumi/client/src/apps.ts:848-1000` (`createWorkspace`) runs six steps:
1. Check for a duplicate against the public `apps` index.
2. `PUT /v1/ws/<name>` with body `{kind:"workspaceRoot", id, name, $policy}` (about `:900-912`).
3. `PUT apps/<name>`.
4. `POST apps:register`.
5. `applyTemplate`.
6. `ensureBuilderSetup`.

A non-2xx response at step 2 throws `WorkspaceCreateError`.

The plugin agent's recipe follows the same order, with step 2 as a `put_object` on `ws/<name>`
(`stackumi/agent/plugin-dist/workspace-skill-head.md:35-75`).

**The `wsid` is predictable.**
- It is a human-chosen name matching `APP_NAME_RE = /^[a-z0-9-]{1,32}$/`
  (`stackumi/client/src/apps.ts:114`).
- Every existing name is listed in the public-read `apps` index (`seed-workspace.sh:266`).
- A not-yet-used name is therefore guessable. Existing names are enumerable.

### (c) Writes that create an ancestor after other principals' descendants may exist

Under D1, each of the following would meet a foreign descendant. The scope check is satisfied:
stackumi runs with auth on, strict binding and `RESTACT_POLICY_INHERITANCE=1`
(`stackumi/deploy/compose.yaml:42-87`), so D2's scope applies.

**1. Born-with-agent: the agent's anchor is created after the owner has created its children.
This is the clearest break.**
- **What the owner does.** `client/src/agentLedgerPlan.ts:103-205` plans:
  - `ws/<w>/budget/state` and `ws/<w>/budget/ledger`;
  - then `${anchor}/counters`, `wakes-dropped`, `requests`, `runs`, `tasks`, `consents`, `outbox`
    and `outbox-dropped` (`:187-202`);
  - and the anchor itself last (`:205`).
- **What happens when the anchor is absent.** `client/src/builderSetup.ts:391-430` writes every
  plan entry except the anchor, then returns `{status:"waiting"}` (`:423`). The owner has now
  created all eight children of an anchor that does not exist yet.
- **The test pins this behaviour.** `client/tests/builderSetup.test.ts:151-159`: "anchor not
  created yet: creates every object but the anchor, in plan order, and reports waiting".
- **What the agent does.** Its watcher (`agent/src/workspaceWatch.ts:159-192`) GETs the anchor and,
  on 404, PUTs it with the agent's bearer.
  - It treats any non-2xx as unconfirmed, logs "PUT answered <status>" and retries on the next tick.
  - The default poll interval is 30,000 ms (`:26`, `AGENT_ENROLL_POLL_MS`).
- **What the docs promise.** The plan's state table defines "joining | pattern, grant present,
  anchor absent" (`docs/plans/2026-10-12-born-with-agent-plan.md:396`). `docs/deploy.md` describes
  the rail moving from joining to ready in about 40 s.
- **Inference.** Under D1 the agent's anchor PUT is a creating write above eight owner-owned
  descendants, so it returns 409 `ancestor-claim` on every tick. The rail stays "joining"
  indefinitely, and the owner's finisher never promotes the anchor.
- **Why the tests miss it.** No existing test exercises this ordering:
  - The M15 smoke creates the anchor before its children (`scripts/smoke-m15-agents.sh:2184-2225`,
    §Q: `p_anchor` before `p_planner`).
  - `scripts/seed-m22-rail.sh` and the Skylab recipe also create the anchor first, using a minted
    agent token.
  - `scripts/seed-agent-ledger.sh` refuses to create the anchor and requires it to exist (about
    `:342`, `:413`).

**2. `ws/{id}:threadPost` creates the thread root after claiming the message.**
- **Order of writes.** `verbs/ws_threadPost.js:213-300`:
  - first claims `ws/<w>/threads/<tid>/m/<n>` through `setAtIf`;
  - then creates the root with `obj.setAtIf(threadRootPath,"anchor",anchor,undefined)`.
  - It swallows only `precondition-failed`. Any other error propagates.
- **Authority.** The verb is deployed with no `runs_as`, as "the ONE human-write caller-authority
  action verb" (`scripts/seed-workspace.sh:1197-1204`). Each poster therefore writes as itself.
- **Inference: a single poster is unaffected.** It owns both the message and the root.
- **Inference: concurrent first posts can fail permanently.**
  - Two principals post at the same time into a new thread. The second root creation sees the
    first poster's message and is refused.
  - Under `RESTACT_CONSISTENCY=conditional`, the stackumi default, the earlier message claim has
    already committed (`restact/docs/configuration.md:181`).
  - Once messages from two principals exist, every later root creation by either of them meets a
    foreign descendant. The root could then be created only by the operator, if one exists.

**3. Delete, then re-create.**
- restact DELETE removes only the object's own data, plus, under coupled binding, the verbs bound
  exactly at that path. Descendants survive (`restact/host/src/data_plane.rs:470-496`).
- Stackumi exposes a generic object delete (`client/src/tools/objectsScreen.ts:546`).
- **Inference.** A user who deletes an object with foreign descendants, for example an agent anchor
  after the owner created its ledger, cannot re-create it. The M15 smoke's delete-and-recreate of
  the anchor (`scripts/smoke-m15-agents.sh:1947-1961`, S1.4–S1.6) has no descendants at the time,
  so it would still pass.

**4. A late seed.**
- **Inference.** If the runbook order in `deploy.md:251-266` is not followed, a seed root such as
  `members` or `agent-setup` may be created after users have written beneath it. That creation
  would be refused unless the seed runs as the operator.
- Seed roots are created create-if-absent, so a re-run on a seeded host does not create them again.

**5. Steward apply verbs.**
- `verbs/ws_applyProposal.js:217-487` runs `runs_as=owner` (`seed-workspace.sh:641`). Its
  `setAt(opTarget,…)` targets any path under the workspace prefix.
- **Inference.** Applying a proposal whose target is absent creates it. If that target has
  descendants owned by someone other than the verb owner, the guard refuses it. Such a refusal
  lands in the verb's documented "post-CAS failure window" (`:99-107`).
- I found no proposal template that creates an intermediate collection object, so this is a
  possibility, not an observed path.

**6. A squatter can deny a workspace name.**
- **Inference.** An attacker who PUTs `ws/<name>/x` before the victim creates `ws/<name>` makes the
  victim's step 2 return 409, and `createWorkspace` fails.
- **When this is possible.** Only where the attacker can create `ws/<name>/x` at all:
  - `ws` is unmarked and does not govern `ws/{id}` (`seed-workspace.sh:58-77`);
  - strict binding governs creation under bound patterns.
- **What I did not check.** Whether stackumi's strict mode lets an arbitrary authenticated user
  create `ws/<name>/x` under an absent `ws/<name>`. This relates to the out-of-scope M12.

**Not affected (checked):**
- `scripts/migrate-budget-m24b.sh` creates the ledger collection, then its rows, then
  `budget/state`. These are siblings, not ancestors.
- `scripts/migrate-connectors-m24b.sh` only updates objects. It never deletes or re-creates.
- Collection segments such as `/pages`, `/tables`, `/proposals`, `/presence`, `/agents`,
  `/threads/<tid>/m` and `/blocks` are synthetic. No object is stored at them, and the verbs walk
  them with `shapeAt`.
  - Pages live at `ws/<w>/pages/<pid>` and tables at `ws/<w>/tables/<tid>`.
  - The client creates no `ws/<w>/connectors` collection object (`client/src/connectors.ts:1692`).
    Only the opt-in M11 fixture seed creates one (`seed-workspace.sh:1623/1641`).
- `ws/m18demo` is created unconditionally by the seed (`:1783`) as the seed's own fixture,
  before users exist.

---

## C2. Admin variables in stackumi and infra deploy configs

> Do any stackumi or infra deploy configs (stackumi repo, helm chart, `~/code/stackumi-infra` if
> present) set `RESTACT_ADMIN_RESET` to `public`/`role:`/`group:`? Do they set
> `RESTACT_ADMIN_REOWN`? Does any seed run as either subject?

**Neither variable is set in any checked-in config.**

**Search.** `rg` for `ADMIN_RESET|ADMIN_REOWN` across `stackumi/`, hidden files included, hits only
documentation and logs:
- `docs/deploy.md:332`: "`RESTACT_ADMIN_RESET` | unset (off) | … **Leave it unset.**" There is no
  REOWN row.
- `docs/spec-changes.md:92` and `docs/host-changes.md:24` describe the feature.
- Benchmark logs
  `docs/benchmarks/appbench/runs/2026-09-17-remeasure/evidence/n8-discriminator/host-stderr-run{1,2,3}.log:9`
  each read "admin reset: off (RESTACT_ADMIN_RESET unset)".

**Per deploy target:**

| Target | What it sets | Could an operator add either variable without editing a checked-in file? |
|---|---|---|
| Compose | The `environment:` block names only BIND, `ACCESSOR_DISPATCH=off`, JWT_SECRET, `POLICY_INHERITANCE`, `GOVERNED_CREATION`, `CONSISTENCY` and `ACCESS_LOG`. Line 86 notes that `RESTACT_OBJECT_BINDING` is deliberately not set (`deploy/compose.yaml:42-87`). | No |
| Helm | Env is hard-coded (`deploy/helm/stackumi/templates/deployment-host.yaml:204-287`). No template has `envFrom` or `extraEnv`, and `values.yaml:181` states there is no passthrough. | No |
| k3d | Hard-coded env plus `envFrom: secretRef stackumi-host-env`, a Secret the operator creates (`deploy/k3d/host.yaml:70-110`). The example `deploy/k3d/secrets.example.yaml` holds only `RESTACT_JWT_SECRET`, `STACKUMI_DEMO_USERS` and `STACKUMI_ALLOW_DEMO_LOGIN_OFFBOX`. | Yes, through that Secret |
| All-in-one | Exports `RESTACT_ACCESSOR_DISPATCH=off` and no admin variables (`deploy/allinone/entrypoint.sh:40`). | Yes, through `docker run -e` |

- No checked-in file sets either variable, so none sets a `public`/`role:`/`group:` RESET matcher.

**`~/code/stackumi-infra`** (HEAD `078f5f8`) contains only `arc/` and a README. `arc/` holds the
GitHub Actions runner Dockerfile and the values files for the arc-light, restact and stackumi scale
sets. It has no `RESTACT_*` assignments.

**Seeds.**
- **No checked-in config makes a seed run as a RESET or REOWN subject**, because neither variable
  is configured anywhere.
- **Who the seed runs as.** It runs as whoever holds `STACKUMI_SEED_BEARER`. On Skylab that is
  `chris`'s everyday account (`docs/deploy.md:826`).
- **What I could not check.** Skylab's live environment is not in either checkout. Whether an
  operator has added either variable there out of band is unknown from these sources.
- **A check that does not exist.** `docs/host-changes.md:24` item (g) records that
  `check-deploy.sh`'s never-baked list names `RESTACT_DELEGATION` but not `RESTACT_ADMIN_REOWN`.
  It does not name `RESTACT_ADMIN_RESET` either: `rg ADMIN scripts/check-deploy.sh` has no hits.
  So no automated check would catch either variable being baked into an image.

**Bearing on ADR-0118 D7.** As checked in, stackumi has no operator under D1's exemption, because
`RESTACT_ADMIN_RESET` is unset. D7 itself says: "only the descendants' owner can create above them."
The C1(c) cases therefore have no in-band recovery on a stock stackumi deploy.

---

## C3. What the model receives for `isError: true` with both `content` text and `structuredContent`

> When an MCP tool result has `isError: true` with both `content` text and `structuredContent`,
> what does the model receive in Claude Code, Claude Desktop, Cursor, VS Code Copilot agent mode
> and the OpenAI Agents SDK?

**What the bridge sends.**
- restact-mcp's `into_tool_error` builds `CallToolResult::structured_error(raw)`, then inserts a
  human-readable first line at `content[0]` (`restact/mcp/src/problem.rs:104-131`).
- rmcp 3.4.1's `structured_error` already puts the serialized JSON in a text block and sets
  `structured_content` and `is_error: true`
  (`~/.cargo/registry/src/index.crates.io-*/rmcp-3.4.1/src/model.rs:4078-4086`).
- The bridge's result is therefore:
  - `content = ["REST:ACT problem: <code> (HTTP <status>): <detail>", "<raw problem JSON>"]`;
  - `structuredContent = <raw problem JSON>`;
  - `isError = true`.
- `summary()` puts the Problem `detail` into that first line (`problem.rs:93-102`).

**What the spec says** (current revision 2026-07-28, which `modelcontextprotocol.io/specification/latest`
resolves to):
- "For backwards compatibility, a tool that returns structured content SHOULD also return the
  serialized JSON in a TextContent block." (`docs/specification/2026-07-28/server/tools.mdx:500`)
- The Error Handling section (`:738-785`) shows only `content` text in its `isError` example.
- It says "Clients **SHOULD** provide tool execution errors to language models to enable
  self-correction."
- It does not say which field the model must see on the error path. An open spec issue asks
  exactly this: modelcontextprotocol/modelcontextprotocol#3003 (opened 2026-07-02).

| Client | What the model receives on `isError` with both fields | Source and strength |
|---|---|---|
| **Claude Code** | The `content` text blocks and `is_error: true`. `structuredContent` is dropped. | anthropics/claude-code#86032 (opened 2026-08-12, open, labelled `reproduced`). Anthropic staff reproduced it on v2.1.233 on 2026-08-15: "the error path … only stringifies the text and resource-link blocks from `content` and drops `structuredContent` entirely". A user re-confirmed it on 2.1.260 on 2026-09-04 with a control table. Vendor-staff statement in a public tracker. |
| **Claude Desktop** | **No source found.** | Closed source. No issue, doc or survey covers its error path. One Cursor-forum reporter claims, as a user observation, that the Claude desktop app forwards `structuredContent` in the structured-only success case (forum.cursor.com/t/…/167346, 2026-08-03). That says nothing about errors. |
| **Cursor** | Effectively the `content` text. This is a general statement; the error path is not separately documented. | Cursor staff (Mohit Jain, 2026-08-04) said Cursor "effectively uses the text content channel for the model" and that results containing only `structuredContent` reach the model empty (forum.cursor.com/t/…/167346). A separate thread (forum.cursor.com/t/…/160503, 2026-05-13, Cursor 3.3.30) reports a known bug where Cursor validates an `isError` result's `structuredContent` against `outputSchema` and fails the call with -32602. Staff confirmed it, and the only workaround given was to omit `structuredContent` on errors. No fix was confirmed as of the last reply on 2026-07-24. Vendor-staff forum statements; no source code. |
| **VS Code (Copilot agent mode)** | When `structuredContent` is present, only `JSON.stringify(structuredContent)`. The text blocks are dropped whatever `isError` says. | Source: `src/vs/workbench/contrib/mcp/common/mcpLanguageModelToolContribution.ts`, last commit `63ba2ff` (2026-06-24). It pushes model-visible text only when `!callResult.structuredContent` (`:330-339`) and pushes the structured JSON for the Assistant audience (`:389-391`). `isError` sets only `toolResultDetails.isError`, a UI detail (`:280`). I did not trace whether the flag also reaches the model. |
| **OpenAI Agents SDK (Python)** | The `content` items only. `structuredContent` is used only when `use_structured_content` is on and the result is not an error. | `src/agents/mcp/util.py:790-818` at `75813f8` (2026-10-13), release v0.24.0 (2026-10-15). The code comment says error results "keep their content instead, because that is where the actionable failure text lives". `use_structured_content` defaults to False (`server.py:567`). The SDK adds no separate error flag to the tool output. |
| **OpenAI Agents SDK (JS)** | Same policy as Python. | `packages/agents-core/src/mcp.ts:1286-1296`. |

**Consequence for the bridge (inference from the rows above).**
- Neither channel alone reaches all four clients with known behaviour:
  - VS Code drops the first text line;
  - Claude Code, Cursor and both OpenAI SDKs drop `structuredContent` on errors.
- Text that sits in both channels does reach all four. The Problem `detail` does this: it appears
  in the first text line and inside the problem JSON.
- Claude Desktop is unknown.

**Related tracker history.** In Claude Code's success path, `structuredContent` has been reported
to replace the text. See #45575 (opened 2026-04-09, auto-closed for inactivity 2026-05-28) and
#55677 (closed 2026-05-06 as a duplicate). Some reporters disagree about whether the model or only
the UI loses the text. That success-path behaviour is not the error path above.

---

## C4. MCP spec and security guidance on tool-definition integrity; precedent for pinning

> What do the MCP spec and its security best-practices documents (current revision) say about
> tool-definition integrity (rug pull, tool poisoning, a call reaching different code than the
> client approved)? Is there precedent for a client pinning the identity of the code a call
> reaches (a definition hash or an `If-Match`-style precondition)?

### What the spec (2026-07-28) says

**The normative text has no integrity mechanism.**
- `server/tools.mdx:305-306`: "clients **MUST** consider tool annotations to be untrusted unless
  they come from trusted servers."
- The spec index's Tool Safety principle says "descriptions of tool behavior such as annotations
  should be considered untrusted, unless obtained from a trusted server" and "Hosts must obtain
  explicit user consent before invoking any tool" (`modelcontextprotocol.io/specification/latest`).
- The Security Considerations (`tools.mdx`, after `:785`) list input validation, access control,
  rate limiting, output sanitization, user confirmation and showing inputs. They say nothing on
  definition integrity.
- `notifications/tools/list_changed` exists (`tools.mdx:238-274`). Since 2026-07-28 it is opt-in
  through `subscriptions/listen` (changelog item 4, SEP-2575).
- The changelog adds `ttlMs` and `cacheScope` to `tools/list` (SEP-2549), a caching hint, not an
  integrity one.

**The Security Best Practices document has no rug-pull or poisoning entry.**
`docs/docs/2026-07-28/tutorials/security/security_best_practices.mdx` covers:
- Confused Deputy;
- Token Passthrough;
- SSRF;
- State Handle Hijacking;
- Local MCP Server Compromise;
- OAuth URL validation;
- stdio proxy;
- Mix-Up;
- Localhost Redirect;
- CIMD;
- Scope Minimization.

It contains no "rug pull", "tool poisoning" or "integrity" text (grep of the file).

**The Local Server Security guide is the only official document that names both.** It is a
tutorial, not normative: `docs/docs/2026-07-28/tutorials/security/local-server-security.mdx`,
added 2026-07-29 and last revised 2026-10-05.
- `:93-100`: "A server can hide directives in them … without the poisoned tool ever being invoked
  (often called tool poisoning, or tool shadowing when it targets another server's tools).
  Definitions are not fixed at install time either: a server can quietly change them after you
  approved it (a rug pull), so a one-time consent dialog and package pinning do not cover this
  surface."
- `:111-116`: "no check proves what a server will do."
- `:204-207`: "**Prefer clients that pin tool definitions.** Some clients record tool definitions
  when you first approve a server and ask again when they change. The protocol does not require
  this." The guide names no client.

**No integrity proposal has been accepted.** Searches of modelcontextprotocol/modelcontextprotocol
found these proposals:

| Proposal | What it adds | Status |
|---|---|---|
| ETDI (PR #649) | Signed, immutable, versioned tool definitions (paper arXiv:2506.01333, Bhatt, Narajala and Habler, 2025-06-02) | Closed 2025-09-24. A maintainer said a change of that size needs an SEP. |
| SEP-2636 "Tool Manifests" | An RFC 8785-canonical `digest` per tool definition | Closed 2026-09-22 |
| SEP-3140 "Signed Capability Declarations" | Content hash plus version, a JWS manifest, and re-gating on `list_changed` | Closed 2026-09-22. Maintainers now route every new SEP through a Working Group. |
| SEP-2809 "Attested Tool-Server Admission" | Server-level admission | Open (2026-05-28) |
| docs PR #2924 | A rug-pull test corpus | Closed 2026-06-16 |

None of these pins the code a `tools/call` reaches. All concern the definition the client lists.

### Precedent for pinning

**MCP clients and tooling**

| Precedent | What it pins | Source and caveats |
|---|---|---|
| mcp-scan (Invariant Labs, now Snyk) | "Tool Pinning … verifying the integrity of installed tools by tracking changes via tool hashing" | Vendor blog, Beurer-Kellner and Fischer, 2025-04-11 (invariantlabs.ai/blog/introducing-mcp-scan). It is an out-of-band scanner, not a per-call precondition, and the post gives no hash details. |
| Cursor, CVE-2025-54136 "MCPoison" | Trust in an MCP *config* entry, keyed by name. Since Cursor 1.3 (2025-07-29) any config change forces re-approval. | Check Point Research, a vendor (research.checkpoint.com/2025/cursor-vulnerability-mcpoison/, 2025-08-05). It concerns the launch config, not tool definitions or call targets. |
| Pinning RFCs in third-party clients | Fingerprint tool definitions and hold changed tools until the user accepts them | DeepSeek-Reasonix issue #12356; Kiln issue #64. Both are proposals, not shipped behaviour. |

- I found no documentation showing that Claude Code, Claude Desktop, Cursor, VS Code or Codex
  re-prompts when a tool's definition changes.

**Outside MCP: pinning the code a call reaches**

| Precedent | What it pins | Source |
|---|---|---|
| AWS Lambda qualified ARNs | "After you publish a function version, its code, runtime, … are immutable", and a qualified ARN (`…:function:helloworld:42`) invokes exactly that version. An unqualified ARN invokes `$LATEST`. | docs.aws.amazon.com/lambda/latest/dg/configuration-versions.html (vendor doc, primary for its own behaviour) |
| Ethereum EIP-1052 `EXTCODEHASH` | A contract can read another contract's code hash before calling it: "Many contracts need to perform checks on a contract's bytecode, but do not necessarily need the bytecode itself." | Status Final; Johnson and Bylica; created 2018-05-02 |
| HTTP `If-Match` | Preconditions on the target *representation* | RFC 9110 §13.1.1. This is the generic analogue. I found no precedent that applies `If-Match` to the identity of the *code* serving a request. |

**restact itself.**
- `If-Match` is evaluated on data-plane object writes (`restact/host/src/discovery.rs:53`, `:160`;
  ADR-0061, ADR-0108).
- `rg` found no verb-definition digest in the x-restact schema and no `If-Match` on verb
  invocation. Inference: S5 would be new surface.

---

## C5. Documented incidents or non-vendor research on injected agents writing into shared namespaces

> Are there documented, non-vendor incidents or research on prompt-injected agents with write
> tools creating or modifying resources in a namespace shared with other tenants (e.g. the 2025
> "toxic agent flow" reports against the GitHub MCP server)?

**Short answer.**
- I found no independent study or incident of an injected agent *squatting* or pre-creating names
  in a namespace shared with other tenants, which is what H2 describes.
- The documented cases show an injected agent *writing into an attacker-readable shared space in
  order to exfiltrate*. They are mostly vendor demonstrations, not in-the-wild compromises.
- The academic benchmarks measure injected write actions in general, not shared namespaces.

**Demonstrations (vendor-authored)**

1. **GitHub MCP "toxic agent flow".** Invariant Labs, Milanta and Beurer-Kellner, 2025-05-26
   (invariantlabs.ai/blog/mcp-github-vulnerability). Vendor.
   - A malicious issue in a public repo made Claude 4 Opus in Claude Desktop read the user's
     private repos.
   - The agent then **created a pull request on the public repo** containing private data.
   - The authors define a toxic agent flow as one where "an agent is manipulated into performing
     unintended actions, such as leaking data or executing malicious code".
   - It used the authors' own demo repos and test account. They claim no real victims.
2. **Supabase MCP.** General Analysis, 2025-07-08 (generalanalysis.com/blog/supabase-mcp-blog), a
   security vendor.
   - A support ticket carried the injection.
   - Cursor, running with `service_role`, read private tables and **wrote the data into the
     customer-visible ticket thread**, a table shared with the attacker.
   - It ran on a fresh project with dummy data.
   - Independent commentary: Simon Willison, "lethal trifecta" (simonwillison.net/2025/Jul/6/).
   - Supabase published its own response (supabase.com/blog/defense-in-depth-mcp).

**A cross-tenant MCP incident unrelated to injection.** The Asana MCP server (June 2025) exposed
data across organizations through a tenant-isolation flaw. Roughly 1,000 organizations were
reported affected, and the feature was disabled for 12 days. I saw only secondary write-ups, not a
primary Asana notice. It was a logic bug, not an injected agent.

**Independent academic research (injected agents with write tools in general)**

| Paper | What it measures | Notes |
|---|---|---|
| InjecAgent (Zhan et al., ACL 2024 Findings, arXiv:2403.02691) | 1,054 cases, attacker intents "direct harm" (write actions) and exfiltration | ReAct GPT-4 vulnerable 24% of the time; roughly doubled with a reinforced prompt |
| AgentDojo (Debenedetti et al., NeurIPS 2024 D&B, arXiv:2406.13352) | 97 tasks and 629 security cases: email, banking, travel | Co-authored by ETH Zurich and an Invariant Labs author, so mixed academic and vendor |
| Agent Security Bench (Zhang et al., ICLR 2025, arXiv:2410.02644) | Attacks across 13 backbones | Highest average attack success 84.30% |
| Morris II (Cohen, Bitton and Nassi, arXiv:2403.02817) | Self-replicating prompts that make GenAI email assistants **write** to other users' inboxes, a shared namespace | Demonstrates propagation through writes |
| Greshake et al. (AISec 2023, arXiv:2302.12173) | Indirect prompt injection against real LLM-integrated apps | Foundational |

**Caveat.** These rates come from 2024-era models and harnesses. They do not measure squatting, and
they should not be read as current rates.

**Bearing on H2 (inference).**
- The evidence establishes that injected agents perform attacker-chosen writes, including into
  attacker-visible shared spaces.
- No evidence was found on how often those writes take the form of name or ancestor squatting.
- Any frequency estimate for agent-driven squatting would be extrapolation.

---

## C6. Signalling retryable versus non-retryable tool errors; measurements of 409 versus 403 loops

> What guidance exists on signalling retryable versus non-retryable tool errors to a model? Are
> there independent measurements of agents retry-looping on 409 versus 403? Discount vendor
> benchmarks.

### Standards and specifications (non-vendor)

**MCP 2026-07-28** (`server/tools.mdx:738-785`)
- It separates protocol errors ("models are less likely to be able to fix") from tool-execution
  errors.
- Tool-execution errors "contain actionable feedback that language models can use to self-correct
  and retry with adjusted parameters".
- It has **no field that marks an error as retryable or not.**

**Open drafts that would add such a field**
- `io.modelcontextprotocol/toolFailure` (PR #3312, 2026-08-27, a discussion prototype, not an
  SEP) proposes `class`, `code`, `retryable`/`retryNotBefore` and `agentGuidance`.
- SEP-2643 "Structured Authorization Denials" (open, 2026-04-24) proposes a denial envelope with
  "a remediation posture" and retry correlation.
- Neither is accepted.

**RFC 9110 (HTTP semantics)**
- §15.5.4, 403: "The client SHOULD NOT automatically repeat the request with the same credentials.
  The client MAY repeat the request with new or different credentials. However, a request might be
  forbidden for reasons unrelated to the credentials."
- §15.5.10, 409: "used in situations where the user might be able to resolve the conflict and
  resubmit the request. The server SHOULD generate content that includes enough information for a
  user to recognize the source of the conflict."

**Google `google/rpc/code.proto`** (googleapis, primary)
- "(a) Use `UNAVAILABLE` if the client can retry just the failing call. (b) Use `ABORTED` if the
  client should retry at a higher level … (c) Use `FAILED_PRECONDITION` if the client should not
  retry until the system state has been explicitly fixed. For example, if an 'rmdir' fails because
  the directory is non-empty, `FAILED_PRECONDITION` should be returned."
- Its HTTP mappings are `FAILED_PRECONDITION` to 400, and `ABORTED` and `ALREADY_EXISTS` to 409.
- Inference: the rmdir-non-empty example is structurally close to an ancestor-claim refusal. In
  this taxonomy it is the "do not retry until state is fixed" class, which Google maps to 400, not
  409.

### Model and SDK vendors' guidance (vendor)

**Anthropic, Handle tool calls** (platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls)
- "Write instructive error messages. Instead of generic errors like `"failed"`, include what went
  wrong and what Claude should try next (for example, `"Rate limit exceeded. Retry after 60
  seconds."`)."
- "If a tool request is invalid or missing parameters, Claude will retry 2-3 times with
  corrections before apologizing to the user." That covers invalid calls, not refusals.

**Anthropic, "Writing effective tools for agents"** (Ken Aizawa, 2025-09-11)
- Error responses should "clearly communicate specific and actionable improvements, rather than
  opaque error codes or tracebacks".
- It does not discuss retryable versus non-retryable errors.

**OpenAI Agents SDK (Python)**
- The default `failure_error_function` returns exactly "An error occurred while running the tool.
  Please try again." (`src/agents/tool.py:1997-2002`, main, 2026-10).
- MCP protocol-level errors (`MCPError`) go through that function (`mcp/util.py:754-772`).
- An `isError: true` *result* is passed through as content instead (C3).
- Fact: on the SDK's default path, a JSON-RPC-level MCP failure reaches the model as a generic
  "Please try again", whatever the cause. The exception is a deployment that configures a
  `failure_error_function` on the server or agent, or a `run_config.tool_error_formatter`
  (`mcp/server.py:877-883`; `tool.py:2094-2124`).

### Independent measurements

**I found no independent measurement comparing agent retry behaviour on HTTP 409 with 403 in tool
results.** The nearest independent work:

| Paper | Finding | Limits |
|---|---|---|
| ToolMaze (Zhu et al., arXiv:2606.05806, 2026-06-04) | A 2×2 explicit/implicit × transient/permanent taxonomy. Perturbation recovery rate is 81.44% on explicit-transient faults and 38.12% on explicit-permanent faults under a failure-aware prompt. It says "complex topologies trap agents in futile trial-and-error loops". | Its explicit faults use HTTP 404 (also cites 429 and timeouts). It does not mention 403, 409, permission or conflict errors. |
| CRITICTOOL (Huang et al., arXiv:2506.13977, 2025-06-11) | Reports models "trapped in repetitive retry loops" on unstable tool errors | |
| Infinite Agentic Loops (Hou et al., arXiv:2607.01641, 2026-07-02) | Static analysis of loop failures in agent projects | |
| Chen et al. (arXiv:2607.15684, 2026-07-17) | 255 agent bug reports, including retry-until-iteration-limit cases | |

None isolates the status code as a variable.

---

## C7. Can a remote attacker resolve the probe's walk time over HTTPS?

> Can a remote attacker resolve the timing of walking 10^2 to 10^4 extra btree rows (plus heap
> fetches) or Fs attr reads over HTTPS in a practical number of trials? Start from Crosby, Wallach
> and Riedi, "Opportunities and Limits of Remote Timing Attacks", and later work.

### The literature

**Crosby, Wallach and Riedi**, ACM TISSEC 12(3), Article 17, January 2009 (Rice PDF,
cs.rice.edu/~dwallach/pub/crosby-timing2009.pdf)
- Abstract: filters allow "an attacker to measure events with 15-100µs accuracy across the
  Internet, and as good as 100ns over a local network."
- Body: their simulated attacker "was able to reliably distinguish a processing time differences as
  low as 200ns and 30µs with 1,000 measurements on the LAN and WAN respectively".
- "With as few as 2000 measurements … distinguish a 100ns processing-time difference on a LAN" at
  under 5% false positives and negatives.
- Apache under load added "only 1µs of jitter" at 1,000 samples.

**Van Goethem, Pöpper, Joosen and Vanhoef, "Timeless Timing Attacks"**, USENIX Security 2020
(usenix.org/system/files/sec20-van_goethem.pdf)
- HTTP/2 request coalescing removes network jitter: "a timing difference as small as 100ns can be
  accurately inferred from the response order of approximately 40,000 request-pairs."
- Table 1 gives the requests needed for 95% accuracy. A dash means more than 100k or not achieved.

| Server-side timing difference | 1 µs | 5 µs | 10 µs | 20 µs | 50 µs |
|---|---|---|---|---|---|
| HTTP/2 concurrency attack (Internet) | 466 pairs | 52 | 11 | 6 | 6 |
| Sequential, Europe to Europe | – | – | 23,220 | 2,926 | 333 |
| Sequential, Europe to East US | – | – | – | 16,820 | 4,492 |
| Sequential, Europe to South-East Asia | – | – | – | – | 7,386 |

- The paper cites Bortz and Boneh (WWW 2007) for timing that reveals "how many items the user has
  in their shopping basket", a count-revealing channel of the same shape as F4.

**Kettle, "Listen to the whispers: web timing attacks that actually work"** (PortSwigger, a vendor;
2024-08-07, updated 2024-11-18)
- Using HTTP/2 single-packet techniques, the smallest exploited gap fell from 30,000 µs to 200 µs.
- Claims to "reliably detect a sub-millisecond differential" in about ten seconds, using up to 50
  request pairs per probe.

### Measured cost of the walk (this researcher, local, rough)

**PostgreSQL 17**
- Setup:
  - a scratch container with an `object_attrs` table and `text_pattern_ops` index matching
    `restact/host/src/pg/migrations/0001_init.sql:27-30` and `0003_query_indexes.sql`;
  - 200k unrelated rows;
  - N own rows with about 200-byte `attrs`, then one foreign row sorting after them.
- Query: the D3 probe, using `~>=~`/`~<~`, with the planner forced to the index.
- Median server-side execution time over 15 runs (min to max):

| Own rows walked (N) | Median | Min to max |
|---|---|---|
| 0 | 0.106 ms | 0.087–0.96 |
| 100 | 0.150 ms | 0.136–4.1 |
| 1,000 | 1.19 ms | 0.56–10.9 |
| 10,000 | 6.4 ms | 4.2–33.9 |

- That is about 0.4–0.6 µs per walked row with small attrs. The extra time over N=0 is about
  45 µs at 10^2, 1 ms at 10^3 and 6 ms at 10^4.
- **Attrs size matters.** With about 6.4 KB attrs per own row, which are TOASTed, N=1,000 took a
  median of 13.1 ms (8.9–76.9): about 9–13 µs per row, roughly 20 times the small-attrs cost. The
  attacker sizes its own objects.
- **Caveats.**
  - The host's load average was about 190 during the runs, so absolute numbers are inflated and
    noisy.
  - The generic plan for a prepared statement chose a sequential scan on this en_US.utf8 database
    (about 50 ms regardless of N). Plan choice belongs to memo A.

**Fs**
- The probe reads and parses each visited object's state file.
- `get_attrs` does `fs::read(self.state_path(…))` and then a `serde_json` parse
  (`restact/host/src/store.rs:2360-2396`). `state_path` is `<state_dir>/<sha256(path)>.json`
  (`:2087-2089`). Its size grows with the object's attribute map, which `put_attrs` rewrites on
  every property write (`:2397-2400`).
- A Python stand-in (open, read and parse of a 200-byte JSON file on tmpfs, same load) took about
  20–28 µs per file: 2.7 ms for 10^2, 23 ms for 10^3 and 281 ms for 10^4.
- Python overhead makes this an upper bound. Inference: a Rust `fs::read` plus `serde_json` would
  be several times faster, still at least a few µs per file, or 10^2 files at around 0.3 ms or more.

### Feasibility (inference, from the numbers above)

**Size of the signal compared with the literature.**
- The smallest case, 10^2 small rows on PG, gives about 45 µs.
- That is at the 50 µs column of Van Goethem's Table 1, where a sequential Internet attacker needed
  333 to 7,386 requests depending on distance.
- 10^3 to 10^4 rows (0.5–6 ms on PG; more on Fs or with large attrs) is 10 to 100 times above the
  largest difference in that table.
- It is also above Kettle's 200 µs practical floor and Crosby's 15–100 µs WAN resolution. At those
  sizes, tens to hundreds of sequential samples per decision would plausibly suffice.

**Concurrency attacks need HTTP/2 at the edge, and restactd does not serve it.**
- restactd's axum build enables `http1` and not `http2` (`cargo tree -e features -i axum`: default,
  form, http1, json, …). A direct connection is therefore HTTP/1.1 only.
- In deployment, HTTPS terminates at a proxy (for example Traefik or nginx), which may speak HTTP/2
  to clients.
- Whether coalesced HTTP/2 requests keep their ordering signal through a proxy that fans them out
  over HTTP/1.1 upstream is not addressed by the sources I read.
- The sequential-attack numbers apply either way.

**Costs on the attacker's side.**
- Each binary-search step needs the attacker to add or remove its own objects, which are writes,
  and then take repeated refused creates.
- Security position F4 notes that refused creates consume no quota.
- Rate limits and per-request jitter from auth, JSON parsing and logging raise the sample count but,
  per Crosby's Apache result, add only microseconds of jitter at 1,000 samples. That figure comes
  from 2009 Apache. I did not measure restactd's own jitter.

**Overall (inference).** The literature and the measured walk costs do not support treating the
channel as infeasible at 10^2 rows or more. At 10^3 rows or more the per-step difference is in the
range that published remote attacks resolve with a modest number of requests. The main uncertainty
is restactd's own request-path jitter, which nobody has measured.

---

## Adjacent facts the board did not ask about

1. **Accessor dispatch is off on stackumi.** Stackumi runs `RESTACT_ACCESSOR_DISPATCH=off` (the
   restact#279 stopgap; `deploy/compose.yaml`, `deploy/allinone/entrypoint.sh:40`). Any D6
   premise that depends on accessor dispatch does not hold on stackumi as deployed.
2. **Born-with-agent has no fallback.** Its failure mode under D1 is a silent permanent "joining".
   The agent logs "PUT answered 409" every 30 s and the owner sees "waiting". No code path falls
   back to letting the owner create the anchor (C1(c)1).
3. **DELETE leaves descendants**, and stackumi's default consistency is `conditional`, so
   multi-step verb writes are not atomic. Together these widen the set of states in which a later
   creation meets a foreign descendant (C1(c)2–3).
4. **The seed's `ws` root is deliberately unmarked**, so it does not govern `ws/{id}`
   (`seed-workspace.sh:58-77`). Workspace names are public and guessable (C1(b)). Whether a
   stranger can pre-plant `ws/<name>/x` to deny a name is the open question in C1(c)6.
5. **No automated check catches the admin variables.** `check-deploy.sh`'s never-baked list omits
   both `RESTACT_ADMIN_REOWN` and `RESTACT_ADMIN_RESET` (C2).
6. **The Skylab steward is `chris`'s everyday account** (`docs/deploy.md:826`). If an operator ever
   sets `RESTACT_ADMIN_RESET=sub:<that account>` to get D1's exemption, that account's ordinary
   browser and agent sessions would also be exempt on direct requests.
7. **The repo was renamed.** restact's GitHub repo is now `stackumi/restactd`
   (`stackumi/docs/host-changes.md`, 2026-10-16 row). Links the board writes should use the new
   name.
8. **The MCP spec has moved on.** The current revision is 2026-07-28, not 2025-11-25:
   - It removed protocol sessions.
   - It made `list_changed` opt-in.
   - It requires a `resultType` on every result. rmcp 3.4.1 already sets
     `result_type: COMPLETE` (`model.rs:4080`).
   - The bridge's docs may cite the older revision.
9. **Cursor can fail a restact-mcp error result before the model sees it.** Its open validation bug
   (C3) bites if restact-mcp emits error `structuredContent` that does not match a tool's declared
   `outputSchema`. The bridge sets `output_schema` from route schemas
   (`restact/mcp/src/tools.rs:558`), and Problem Details JSON will not match a success schema.
