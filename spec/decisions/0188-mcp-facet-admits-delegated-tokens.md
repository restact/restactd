---
status: accepted
amends: [93, 100, 109, 139, 175]
summary: >-
  The MCP facet admits a delegated token while delegation is on (feature mcp-delegated-tokens). Every tool reaches
  its work through the HTTP plane's operations; the call tools gain the one missing check, refusing an action under a
  read-only grant once the route resolves and before policy. Listings show the subject's view. Sub-tokens stay refused.
---
# ADR-0188 — The MCP facet admits delegated tokens (restactd#1848)

Amended by [ADR-0211](0211-mcp-facet-six-tools.md): `invoke_verb` is replaced by `call_function` and `call_action`, so D3's read-only refusal is made by `call_action`, after the answer for a call of the wrong kind (amended 2026-12-21).

Amended by [ADR-0212](0212-mcp-facet-failed-credential-is-http-401.md): the mount no longer carries delegation recognition (D1); authentication is once per `POST`, not per tool call (D2); `restact.auth` is a child of `http.server`, not of `restact.mcp.call_tool` (D8); and `AUTHZ/DELEG-MCP-REVOKE` accepts only an HTTP `401` (D11 item 3) (amended 2026-12-22).

**Status.** Accepted 2026-12-01, approved by Christopher Byrd (maintainer), including the Standard text in D10, which changes the MCP draft, the Delegation draft, the feature-token registry and the x-restact schema's token list. **Amends:** ADR-0093 (D3: a delegated token is admitted at the facet where this
token is advertised), ADR-0100 (D4: `restact.mcp.call_tool` gains a `restact.auth` child, so D4's "no dedicated
`restact.auth` seam" at `0100:218-220` and the `restact.auth.mechanism` row's "MCP under `restact.mcp.call_tool`"
at `0100:238` no longer hold; D8 here), ADR-0109 (D5: at the facet the read-only refusal of an action is decided
once the route resolves, still before policy; D7: the facet leaves the refused surfaces on such a server; "Not
decided here" no longer lists the facet), ADR-0139 (D6: only sub-tokens are refused before `list_verbs`), ADR-0175
(decision 2: delegation is no longer among the facet's refusals before a read permit, `0175:110-111`). **Feature
token:**
`mcp-delegated-tokens` (new). **Driven by:** restactd#1848 and
restact/restact#215, ruled pre-release work by Nathan Byrd on 2026-11-29. **Relates to:** ADR-0092 (sub-tokens),
ADR-0181 (consent), ADR-0187 and restactd#1847 (the write scope at the facet: the same code and the same draft
section), restactd#1845 (the `restact` CLI obtains a delegated token).

Line references are to origin/main at 4a0212a49. Paths with no directory are under `host/src/`.

## Context

### The facet refuses every delegated token

ADR-0093 mounts a stateless MCP endpoint at `/mcp` with four fixed tools: `invoke_verb`, `list_verbs`,
`list_objects` and `get_object`. Each `tools/call` authenticates on its own through the identity chain `/act` uses.
`call_tool_core` (`mcp_facet.rs:624-698`) then refuses two kinds of credential for every tool, before any dispatch:

1. A delegated principal, `403` `delegation-bound`, whatever the grant (`deny_surface` at `mcp_facet.rs:653-655`).
   ADR-0109 D7 lists the facet among the surfaces where "the bounds cannot be shown to hold" and names the
   `restact mcp` bridge over HTTP as the alternative. ADR-0093 refuses delegated tokens "too" and argues only for
   sub-tokens.
2. A path-scoped sub-token, `403` `forbidden` (`mcp_facet.rs:660-668`). ADR-0093's reason: a sub-token's whole
   authority is one direct read of a stored representation, and a surface that dispatches on its own cannot be
   trusted to re-derive that confinement.

The facet already recognises delegated tokens. `mount` receives the router's delegation predicate
(`server/router.rs:104`, `:369`) and re-scopes it on rmcp's task (`mcp_facet.rs:640-643`,
`server/middleware.rs:42-47`), because the router's task-local does not reach the task rmcp runs the tool on. That
is why the refusal is `403` and not `401`.

### The bridge and the facet disagree

Over HTTP a delegated token works within its grant. The `restact mcp` bridge forwards whichever bearer it holds to
the HTTP plane and maps a `delegation-bound` refusal to a neutral tool error (`cli/src/mcp/problem.rs`). It never
obtains a token itself; restactd#1845 adds that to the CLI. So a delegated token already works through the bridge
and is refused at the facet. This answers the "Not verified" note in #215: the bridge runs under delegation when it
is given a delegated token, as ADR-0109 D7 intended, and the README's "this session's delegated grant" is accurate.
A delegated grant is the one supported way to give an agent less than its user's authority, and `/mcp` is where a
remote agent arrives, so today an agent there can only hold its user's full authority.

### How HTTP binds a delegated request

1. **Edge.** `authenticate_request_inner` (`edge_auth.rs:115-217`) treats a bearer as delegated only while the
   router recognises delegation (`delegation_recognised()`, `server/middleware.rs:36`). `delegated_principal`
   (`edge_auth.rs:281-338`) reads the grant from the store on every request, checks that it is live and exchanged
   and that its subject and actor match the token, and builds the principal from the grant's snapshot with no
   sub-scope. The delegation record `{actor, grant, read_only}` (`delegation.rs:25-30`) rides beside the principal,
   never on it. The delegated-aud posture is untouched by this ADR: a trusted identity header with a delegated
   bearer is `401` (`edge_auth.rs:128-135`), and so is an OIDC token naming the audience.
2. **The read-only refusal.** `delegation::deny_change` (`delegation.rs:56-69`) refuses every method but
   `GET`/`HEAD` under a read-only grant. The HTTP handlers call it before policy and existence, on the object arm
   (`server/dispatch.rs:230`) and the verb arm (`server/dispatch.rs:540`). It is a handler check, not a frame
   check: nothing below the handler repeats it.
3. **Into the frame.** `invoke_op`, `invoke_action`, `invoke_http_function` and `invoke_http_action`
   (`invoke.rs:211`, `:573`, `:996`, `:1018`) take the actor. `invoke_op` enters `with_invoke_delegated` and
   `with_invoke_actor` (`invoke.rs:248-249`; `delegation.rs:191`, `:223`), the one hand-off to the root frame. From
   there the frame-level rules apply with no help from the edge: the stamp check at a `runs_as=owner` switch
   (`wasm_exec.rs:5666-5690`, ADR-0109 D6 c), the consent rule of ADR-0181 (a frame with an actor never consents,
   `wasm_exec.rs:2929-2942`), `identity.actor()` (D11), the provenance actor (D10), the event actor (D9) and the
   bounds an asynchronous operation captures (`invoke.rs:1356-1368`, D6 a).
4. **Data-plane writes** run under `with_request_actor` (`delegation.rs:170`) and pass `delegated` to
   `data_plane_op`, which reads it only to refuse a secret-value `PUT` (`data_plane.rs:361-364`, D13).
5. **Native verbs** get the request's header fields through `collect_request_headers(&headers, &deleg)`, which
   withholds `Authorization` under delegation (`server/dispatch.rs:776-785`).
6. **Reads ignore the delegation.** Discovery (`discovery.rs:18-55`) and `GET /act` (`server/dispatch.rs:27-89`)
   take the principal only. A v1 grant carries no prefixes (`delegated-prefixes` is reserved and never
   advertised), so a grant reads what its subject reads.

### What each facet tool calls

| Tool | Facet code | Operation it calls | The HTTP equivalent | Delegation reaches the work? | Missing |
|---|---|---|---|---|---|
| `invoke_verb`, function | `mcp_facet.rs:773-785` (`:769` for an HTTP verb) | `invoke_op(Function)`, or `invoke_http_function` with `HttpEntry::facet("GET")`; actor; `collect_request_headers(&headers, &deleg)` | the same operations, `server/dispatch.rs:672-676` | yes: actor to the root frame, `Authorization` withheld | nothing |
| `invoke_verb`, action | `mcp_facet.rs:786-787` (`:771`) | `invoke_action`, or `invoke_http_action` with `HttpEntry::facet("POST")`; actor | the same, `server/dispatch.rs:680-733` | yes | the read-only refusal (`server/dispatch.rs:540` has no facet counterpart) |
| `list_verbs` | `mcp_facet.rs:792-827` | `discovery::visible_descriptors` (`discovery.rs:85-96`) | the same filter, behind `/.well-known/restact` and `/openapi.json` | not needed: a read with the same view | nothing |
| `list_objects` | `mcp_facet.rs:829-884` | `list_objects_op` (`object_list.rs:68`) | the same, `server/dispatch.rs:27-89` | not needed: a read with the same view | nothing |
| `get_object` | `mcp_facet.rs:886-931` | `data_plane_op(GET)` | a `GET` served from storage, `server/dispatch.rs:419-475` (an HTTP `GET` may run a `:get` accessor; `get_object` never does, per the MCP draft's "Tools") | not needed for a `GET`; the facet passes `delegated = false` and no request actor, neither read on this path | alignment only (D6) |
| `initialize`, `tools/list` | `mcp_facet.rs:571-584` | none: a fixed catalog, not authenticated | none | none | nothing |

There is no other tool. The facet has no write, deploy, blob, registration, subscription or admin tool, and
`GET /mcp` is `405`, so no response outlives the call that produced it. No tool reaches the grants API, the
exchange, the sub-token mint, an administrative route, an SSE stream or an embedder route, the surfaces ADR-0109 D7
keeps refused.

So the delegation record reaches the frame through every facet tool by the path it takes over HTTP. The one bound
that would be lost is the read-only refusal of an action, because HTTP makes it in a handler the facet does not run.
Lifting the central refusal without adding it would let a read-only grant run actions. One more gap is in what is
recorded: `restact.mcp.call_tool` declares only `enduser.id` (`telemetry/facade.rs:921-923`), so the actor, grant
id and caller kind that `record_auth_success` (`telemetry/facade.rs:515-565`) records for `/act` would be dropped for
a facet call.

## Decisions

### D1 — One token, one predicate, no new switch

- **The token.** `mcp-delegated-tokens`, advertised exactly when `mcp-facet` and `delegated-tokens` both are. On
  the reference host that is `state.mcp_enabled && grants::delegation_live(state)`, next to the two existing
  pushes (`discovery.rs:481-499`). It adds no member to the discovery document.
- **Admission follows the advertisement.** The facet admits a delegated principal exactly when its router
  recognises delegation, which is the boolean `mount` already receives. Advertisement, recognition and admission
  come from one predicate, as ADR-0109 D12 arranges for the grants routes, so they cannot disagree.
- **No new variable (ruling 2).** The operator's switches are the existing ones: `RESTACT_MCP` (no facet) and
  `RESTACT_DELEGATION=off` (no delegation anywhere, and every grant revoked). A switch that refused delegated
  tokens at the facet alone would narrow nothing a token holder can do, since the same token keeps working on `/act`
  and through the bridge. 

What a delegated token and a sub-token get at `/mcp`:

| Host | Delegated token | Path-scoped sub-token |
|---|---|---|
| Facet off | `/mcp` is a path the server does not serve | the same |
| Facet on, delegation off (`RESTACT_DELEGATION=off`, or no HS256 key) | `401`: not recognised, and the ordinary HS256 path refuses the delegated audience | `403` `forbidden` where sub-tokens exist |
| Facet on, delegation on (token advertised) | admitted and bound as D3 to D6 say | `403` `forbidden` |
| Another server with `mcp-facet` and `delegated-tokens` but not this token | `403` `delegation-bound` (the MCP draft's MUST, unchanged) | `403` |

The last row's `403` `delegation-bound` never occurs on the reference host, because recognition and admission are
one predicate. The facet's `deny_surface` call is therefore removed rather than left unreachable.

### D2 — The edge

- `call_tool_core` no longer calls `deny_surface`. The rest of the edge is unchanged: per-call authentication, the
  sub-token refusal (D7), the access line and the tool dispatch.
- The grant is read from the store on every call (`edge_auth.rs:281-338`), so a `DELETE` or `PATCH` of the grant
  takes effect on the next call, and a call already running completes (ADR-0109 D4). No decision is carried from
  one call to the next. `GET /mcp` is `405` and a `POST` answers with its one result, so nothing streams past a
  revocation; that was D7's reason for refusing SSE, and it does not apply here.
- `deny_surface` keeps its other callers. Its doc comment (`delegation.rs:42-44`) drops the facet, and the comments
  at `mcp_facet.rs:650-652` and `:761-763` are rewritten.

### D3 — `invoke_verb` refuses an action under a read-only grant

- After the route resolves and before any invocation, when the kind is an action (an HTTP action included), the
  facet calls `delegation::deny_change(&deleg, &Method::POST, &route)` and returns the refusal through
  `response_to_tool_result`. The tool error then carries the problem that `POST /act/<route>` gets with the same
  token. A function proceeds as `GET` would.
- **After resolution, because the tool carries no method.** The MCP draft's "Tools" invokes a function as `GET` and
  an action as `POST` would, so the equivalent request exists only once the route has resolved. ADR-0109 D5 and the
  Delegation draft ("The bounds") decide the read-only refusal "before policy or existence is consulted". At the
  facet it is decided once the route resolves and still before policy. **This amends ADR-0109 D5 for the facet**, and
  D10 d amends the Delegation draft's sentence to match; without that the two drafts would contradict each other.
  Resolution reads the registry and no policy, so a private action of another principal answers `delegation-bound`,
  never `forbidden`. A route that resolves to no verb answers `404` `verb-not-deployed`, and one that cannot be
  addressed answers `404`, `400` or `501` as ADR-0138 D7 gives them, before the grant is looked at, as it does for every facet caller
  (`mcp_facet.rs:735-744`), while the same token's HTTP `POST` to that route answers `delegation-bound`. The
  difference tells the caller nothing new: `OPTIONS` answers without a credential and confirms a route by name
  (ADR-0139 D8, point 4), and a `GET` of an action route over HTTP answers `405`, so the kind is public too.
- **A redeploy cannot slip an action past the refusal.** The executor enforces the kind it is asked to run
  (`invoke_op` passes `Some(required)`, `invoke.rs:233`, `:250`; `run_http_verb` takes the kind), so a function
  redeployed as an action between resolution and execution fails the kind check instead of running.
- **A write grant** runs the action as over HTTP: the actor reaches the root frame, `Authorization` is withheld from
  a native verb, and the frame-level bounds of the Context's step 3 apply.
- **Not offered at the facet, unchanged:** `Prefer: respond-async`, `Idempotency-Key` and preconditions. ADR-0109 D6
  a's asynchronous capture is therefore not reachable from the facet; over HTTP nothing changes. A verb that
  verifies webhook signatures is refused at the facet for every caller (`HttpEntry::facet`).
- **With the write scope of ADR-0187** (restactd#1847), both bounds apply, as ADR-0187 says for HTTP. Whichever of
  the two changes lands second keeps the HTTP verb arm's order between the read-only refusal and the header checks.

### D4 — `list_verbs` shows what discovery shows the same token

`list_verbs` returns the `verbs` of the discovery document that `GET /.well-known/restact` returns for the same
credential: the subject's view, filtered by the subject's read and execute rights (ADR-0139), with the actions a
read-only grant cannot run still listed. Discovery ignores the delegation, so this shows nothing the token cannot
already fetch. Filtering the list by grant would make the facet the only surface that does so, and the agent learns
of the bound from the first refused call, whose error says the delegation refused it (ruling 3).

### D5 — `list_objects` shows what `GET /act` shows the same token

The facet already calls `list_objects_op` with the same principal as the HTTP listing. A v1 grant has no prefixes,
so its read reach is the subject's. When an amendment advertises `delegated-prefixes`, it narrows `list_objects_op`
itself, which bounds both surfaces at once. It must not narrow only the HTTP handler.

### D6 — `get_object` makes the HTTP arm's call

`get_object` passes `deleg.is_some()` as `data_plane_op`'s `delegated` argument and runs the call under
`with_request_actor`, as the HTTP object arm does (`server/dispatch.rs:419-475`). Neither is read on the `GET` path
today, so nothing observable changes. The two call sites then pass the same delegation arguments, and a later
data-plane change that reads either one cannot miss the facet. They still differ in the rest of what they pass:
the content type and preconditions a `GET` carries, and the create origin. The facet passes
`CreateOrigin::REQUEST`; the HTTP arm passes `operator_origin(..)` (`server/dispatch.rs:421`), which returns
`CreateOrigin::REQUEST` for a delegated caller (`ancestry_guard.rs:94-95`), and only a write reads the origin
(`data_plane.rs:300`, `:412`, `:539`). So the facet's origin is never more privileged than HTTP's for a delegated
caller. `get_object` runs no accessor verb, for any caller (the MCP draft's "Tools"); that is not a delegation
matter.

### D7 — Path-scoped sub-tokens stay refused

ADR-0093's reason stands. The check stays central and comes before any tool runs. A delegated principal never
carries a sub-scope (`delegated_principal` builds it with none), so its place relative to the removed delegation
check does not matter.

### D8 — Telemetry records a facet call's delegation

- **Auth gets its own span.** `call_tool_core` authenticates through `authenticate_in_span`
  (`edge_auth.rs:95-104`), inside the recognition scope, as discovery does. A facet call then has one
  `restact.auth` span, a child of `restact.mcp.call_tool`, recording `enduser.id`, `restact.auth.mechanism`,
  `restact.caller.kind = delegated`, `restact.auth.actor` and `restact.auth.grant_id`, as a `/act` request does.
- **The log records follow with no new code.** The appender copies `enduser.id`, the actor and the grant id from
  `restact.auth` onto the request root `http.server` (`telemetry.rs:3591-3631`, `find_request_root` at
  `:3443-3451`), and a tool call runs under that root: rmcp 3.9.0 instruments the handler task with the current span
  (`service.rs:1606-1630`), and `spans_tests.rs`'s `mcp_call_tool_span_is_a_child_of_http_server_only` pins
  `http.server` as the parent of `restact.mcp.call_tool`. So the facet's access record (`mcp_facet.rs:678`) and
  every other log record in the call's trace carry those three attributes in their OTLP export
  (`telemetry.rs:3687-3724`), as a `/act` record does. The access line's text (`server/access_log.rs:53-60`) names
  no actor, for `/act` as well, and does not change.
- **The span-local `enduser.id` path is removed.** Once auth has its own span nothing records onto
  `restact.mcp.call_tool`, so three pieces become dead code and go: the span's `enduser.id` field
  (`telemetry/facade.rs:914-923`; the span keeps its name and carries no field), the appender's arm that reads it
  (`telemetry.rs:3633-3653`), and the `SPAN_MCP_CALL_TOOL` arm of `record_auth_success`'s span assertion
  (`telemetry/facade.rs:557`). Without that arm, a later direct authentication under the facet's span fails the
  assertion in a debug build. A debug assertion inside rmcp's spawned task shows as a hang rather than a failure
  (`telemetry/facade.rs:539-544`), so the structural pin below is the check that reports it.
- **The structural pin tightens.** `call_tool_core` leaves `ALLOWED_FNS` (`tests/spans_tests.rs:1774-1783`), so
  a later direct `authenticate_request` call in it fails
  `no_authenticate_request_call_outside_the_helper_the_ad_hoc_wrappers_and_mcp`. The test drops `_and_mcp` from
  its name and the MCP exemption from its doc comment and message (`:1764-1767`, `:1813-1815`).
- **Comments rewritten** to say the facet authenticates in a `restact.auth` span: `edge_auth.rs:26-36` and `:82-93`,
  `telemetry.rs:3434-3442` and `:3568-3590`, `telemetry/facade.rs:128-130` (the `SPAN_MCP_CALL_TOOL` constant's doc),
  `:521-550` and `:914-920`, `mcp_facet.rs:637-639` and `:671-677`, the doc comment of
  `mcp_call_tool_span_is_a_child_of_http_server_only` (`tests/spans_tests.rs:3303-3307`), and the module doc of
  `host/tests/adr0100_c8_mcp_enduser.rs` (`:1-26`).

### D9 — Every facet tool is classified

Each tool name is classified as a read (`list_verbs`, `list_objects`, `get_object`) or an invocation
(`invoke_verb`), and a guard test fails on a tool name with no class, as the worker-environment guard in
`process_exec.rs` does for an unclassified variable. A tool added later under its own token (a write or deploy tool)
is admitted under delegation only if it calls `deny_change` with its equivalent method before policy and reaches
state only through the HTTP plane's operation with the actor: `with_request_actor`, `data_plane_op`'s `delegated`
for ADR-0109 D13, the actor argument of the invocation operations. Otherwise it refuses a delegated principal with
`deny_surface`.

### D10 — The Standard text (a standard change, approved 2026-12-01)

One restact/restact PR covers #215 and #224 (ruling 5): #224 edits the next paragraph of the same section and the same Security Considerations.

**(a) MCP draft, "Requests".** The current sentence:

> It MUST refuse, for every tool, a credential that carries less than its principal's full authority, such as the
> path-scoped and delegated tokens of {{RESTACT-DELEGATION}}, with a tool error carrying a `403` problem.

New text:

> It MUST refuse, for every tool, a credential that carries less than its principal's full authority, such as the
> path-scoped and delegated tokens of {{RESTACT-DELEGATION}}, with a tool error carrying a `403` problem, unless
> it advertises a feature token whose defining text admits that kind of credential at `/mcp` and states how each
> tool is confined. This document defines one such token, for delegated tokens ({{mcp-delegated}}).

**(b) MCP draft, a new subsection at the end of the facet section: the token's defining text.** The drafts anchor
only headings, so it is a subsection headed "Delegated tokens (OPTIONAL, feature `mcp-delegated-tokens`)" with the
anchor `{#mcp-delegated}`.

> A server that advertises `mcp-facet` and
> `delegated-tokens` ({{RESTACT-DELEGATION}}) MAY admit a delegated token at `/mcp`, and then advertises
> `mcp-delegated-tokens`. A server that advertises `mcp-delegated-tokens` MUST also advertise `mcp-facet` and
> `delegated-tokens`. It authenticates the token on
> each call as it does on an HTTP request. Each tool's outcome is that of the equivalent HTTP request the "Tools"
> paragraph defines, made with the same token, the delegation's bounds included: for `invoke_verb` the `GET` or
> `POST` that the kind of the resolved route selects, for `list_verbs` the caller's discovery document, for
> `list_objects` the `GET /act` listing, and for `get_object` a `GET` of the path served from storage, which runs
> no verb. A route that resolves to no verb is refused as it is for any caller. Under a read-only grant a server
> MUST refuse an action with a tool error carrying the `403` (`delegation-bound`) problem the `POST` would
> receive, decided once the route resolves and before any policy is consulted, and it invokes a function as `GET`
> would. The work a call causes carries the delegation as the work of the equivalent HTTP request does (the
> "Delegated tokens (OPTIONAL, feature `delegated-tokens`)" section of {{RESTACT-DELEGATION}}). A path-scoped sub-token is refused as the "Requests"
> paragraph says, whether or not the server advertises this token.

**(c) MCP draft, "Security Considerations"**, a new paragraph, merged with the one restact/restact#224 asks for:

> A facet client holds the whole authority of its credential; only the credential itself or a field of the request
> narrows it. A full credential gives it its principal's full authority, and `invoke_verb` runs actions that other
> principals deployed, whose descriptions reach the model through `list_verbs`. A client can hold a narrower
> credential, where the server admits one, and the program that runs the model can set a write scope (the "Write
> scope" paragraph of {{mcp-facet}}) on the calls it sends, on a server that advertises `invocation-write-scope`. A
> delegated token admitted under `mcp-delegated-tokens` reaches nothing at `/mcp` that it does not reach over
> HTTP: each tool has the outcome of an equivalent HTTP request, and the work a call causes carries the delegation.
> A read-only grant bounds changes only. An agent holding one can still read whatever its subject can read,
> including verb output and object values that other principals wrote, and `list_verbs` lists actions the grant
> refuses.

"IANA Considerations" then requests two registrations, `mcp-facet` and `mcp-delegated-tokens`. The relationship
section says the draft binds a server that advertises either token, and the decision-records line cites ADR-0188.

**(d) Delegation draft, two sentences.** Both are worded like (a): they name no token, so a later token that admits
delegated tokens at the facet needs no further change here.

1. "The bounds". The current sentence:

   > A `read_only` grant additionally admits ONLY `GET` and `HEAD` of stored representations and facets, and `GET`
   > invocations of functions; it refuses every other method with `403` `delegation-bound`, decided from the
   > request and the grant alone, before policy or existence is consulted, so the refusal is no existence oracle.

   New text, one sentence added:

   > ... so the refusal is no existence oracle. At the MCP facet ({{RESTACT-MCP}}), where a tool call names no
   > method, it is decided once the route resolves and still before policy.

2. "Never-delegable acts, and refused surfaces". The current sentence:

   > A server MUST also refuse a delegated principal, `403` `delegation-bound`, on the surfaces whose bounds cannot
   > be shown to hold: SSE subscriptions, the MCP facet ({{RESTACT-MCP}}), embedder custom routes, and the
   > administrative routes.

   Proposed:

   > A server MUST also refuse a delegated principal, `403` `delegation-bound`, on the surfaces whose bounds cannot
   > be shown to hold: SSE subscriptions, embedder custom routes, the administrative routes, and the MCP facet
   > ({{RESTACT-MCP}}) unless the server advertises a feature token whose defining text admits delegated tokens
   > there.

The first change keeps the drafts consistent: without it the Delegation draft's "before policy or existence" and
(b)'s "once the route resolves" contradict each other. Both drafts change because neither extension can relax the
other's MUST. That is #215's own argument: the core gives one extension no way to relax another extension's
requirement. The MCP draft holds the defining text, where the ruling's work item 2 puts it, because the tools and
their equivalent requests are defined there.

**(e) Registry, `registries/feature-tokens.md`.** A new row:

| Token | Description | Status | Reference |
|---|---|---|---|
| `mcp-delegated-tokens` | The MCP facet admits a delegated token of `delegated-tokens`. Each tool has the outcome of the equivalent HTTP request made with the same token, the grant's bounds included: under a read-only grant, `invoke_verb` of an action is a tool error carrying `403` `delegation-bound`, decided once the route resolves and before policy, and the work a call causes carries the actor as over HTTP. A path-scoped sub-token is still refused. Requires `mcp-facet` and `delegated-tokens`. | reserved | draft-byrd-restact-mcp-00 §Delegated tokens; ADR-0188 |

The row is `reserved` (held by a draft, not yet in service on the reference host;
`registries/feature-tokens.md:25-28`), as `invocation-write-scope` is while restactd#1847 is open, because B0 may
merge before B2. B5 flips it to `provisional` once B2 is on main.

The `mcp-facet` row's "refusing narrowed credentials and cross-origin calls" becomes "refusing narrowed
credentials (a delegated token is admitted under `mcp-delegated-tokens`) and cross-origin calls".

**(f) x-restact schema.** The feature list in `openapi/x-restact-extension.schema.json` gains
`mcp-delegated-tokens` beside `mcp-facet` (line 121). `make plugins-sync` re-vendors the schema's copies.

### D11 — Conformance

The new cells are gated on their tokens and run on both executor backends: the `inproc` and `iso` legs of
`scripts/conformance-test.sh` boot with `RESTACT_MCP=1` and HS256. Those legs add `mcp-delegated-tokens` to
`RESTACT_CONFORMANCE_REQUIRE_FEATURES` beside the delegation tokens when the facet is on, so the cells cannot pass
by skipping. No store code changes; the grant read is the existing one, so Mem, Fs and PostgreSQL stay in step with
no new work.

1. **`AUTHZ/DELEG-MCP-READONLY`** (`mcp-delegated-tokens`; needs a JS tier, as `AUTHZ/DELEG-READONLY` does). With a
   read-only delegated token at `/mcp`: `get_object` of an object with no `:get` accessor returns what `GET` of its
   path returns with the same token (with no accessor that `GET` is served from storage, the "Tools" paragraph's
   equivalent); `list_objects` lists what `GET /act?prefix=` lists; `list_verbs` holds the routes discovery holds for
   that token; `invoke_verb` of a function returns what `GET` returns. `invoke_verb` of an action is a tool error
   whose structured content is the problem the same token's `POST` receives, `403` `delegation-bound`, and the
   object the action would write is unchanged. An action the subject may not execute also answers
   `delegation-bound`, since the refusal precedes policy. An undeployed route answers the same `404` tool error the
   subject's own token gets there.
2. **`AUTHZ/DELEG-MCP-WRITE`** (`mcp-delegated-tokens`). With a write grant, `invoke_verb` of an action succeeds.
   Gated steps compare it with the same action invoked over HTTP with the same token: the provenance actor
   (`object-provenance`), the value a probe verb reads from `caller.actor()` (`identity-actor`), and the event's
   actor, read as `AUTHZ/DELEG-EVENT-ACTOR-FRAMES` reads it.
3. **`AUTHZ/DELEG-MCP-REVOKE`** (`mcp-delegated-tokens`). After the subject deletes the grant, the token's next
   call is refused with `401`, as a tool error or an HTTP `401`.
4. **`AUTHZ/MCP-SUBTOKEN-REFUSED`** (`mcp-facet` and `path-scoped-tokens`, whatever the new token). A sub-token gets
   a `403` `forbidden` tool error from each of the four tools, and the same sub-token reads the object over HTTP.
5. **`AUTHZ/DELEG-REFUSED-SURFACES`, changed** (`conformance/src/main.rs:9386-9439`). Its `/mcp` step
   (`:9398-9425`) runs only when `mcp-facet` is advertised and `mcp-delegated-tokens` is not, and still expects
   `403` `delegation-bound`. On restactd that step no longer runs; it binds other servers. With cell 4 it is the
   issue's "a server without the token still refuses both".

The new ids are registered in `conformance/src/checkdocs.rs` and `conformance/src/profile_tests.rs`.

## Alternatives considered

- **Keep the refusal, with the bridge as the way in** (ADR-0109 D7 as written). Lost to the ruling: `/mcp` is where
  a remote agent arrives, the bridge needs a local process, and the two would keep disagreeing about one token.
- **Refuse `invoke_verb` outright under a read-only grant**, admitting only the three reads. It is the one option
  that keeps ADR-0109 D5's "before policy or existence" at the facet with no amendment, and the resolution question
  disappears. It lost on parity: over HTTP a read-only grant runs functions, and ADR-0109 D5 admits them on purpose.
- **Also answer `delegation-bound` for a route that does not resolve**, under a read-only grant. The facet would then
  match an HTTP `POST` to an undeployed route, but a deployed function still answers differently from an undeployed
  route, so existence is still consulted and the Delegation draft still needs D10 d's first clause. It adds a second
  answer for an undeployed route that only read-only delegated callers get, and hides nothing `OPTIONS` does not
  already show.
- **Filter `list_verbs` to what the grant may invoke** (drop actions under a read-only grant). The facet would be
  the only surface filtering by grant, out of step with discovery and `/openapi.json` for the same token, and the
  filter would be a second copy of D5's rule to keep in step. A member marking the actions a grant refuses could be
  added later as an additive change; nothing here needs it.
- **Filter `list_objects` to the grant.** A no-op in v1, since a grant has no prefixes. D5 says where the filter goes
  when `delegated-prefixes` arrives.
- **Opt-in, default off.** It contradicts the ruling's "restactd advertises the token", and it protects nothing,
  since the facet admits nothing the same token lacks over HTTP.
- **A facet-only switch** (`RESTACT_MCP_DELEGATION=on|off`, default on (ruling 2), parsed fail-closed like
  `RESTACT_DELEGATION`). It would let the reference host show the absent `403` branch black-box and give an operator a
  lever that revokes nothing. It costs a variable, its docs, boot-refusal tests and a second predicate to keep in
  step, and it narrows nothing an attacker holding the token can do. 
- **The defining text in the Delegation draft** rather than the MCP draft. The Delegation draft owns the bounds, but
  the tools and their equivalent requests are defined in the MCP draft, and the ruling's work item 2 puts the text
  there. The Delegation draft gets the two clauses of D10 d.
- **Declaring the auth fields on `restact.mcp.call_tool`**, keeping its direct `authenticate_request` call. It
  records the same values and is the one option that leaves ADR-0100 D4 as written, but on a span that queries and
  alerts written for `/act` do not read. It also keeps the
  facet the one authenticating site exempt from the structural pin and from `record_auth_success`'s span assertion,
  and keeps the span-local `enduser.id` path that D8 removes.

## Consequences

- An agent at `/mcp` can hold less than its user's authority. A read-only grant lets it read and run functions; an
  action is refused with a tool error saying the delegation refused it.
- The facet and the bridge agree about a delegated token. The bridge's code does not change.
- A read-only grant bounds changes, not reads. An agent holding one reads everything its subject reads, including
  text other principals wrote that may be aimed at a model. That is the Delegation draft's rule ("Read-only blocks
  changes only"), restated in D10 c.
- `list_verbs` lists actions a read-only grant cannot run; the agent learns of the bound from the first refusal.
- ADR-0109 D5's "before existence" no longer holds at the facet: a read-only delegated `invoke_verb` of an undeployed
  route answers `404`, where the same token's HTTP `POST` answers `delegation-bound`. Both drafts say so (D10 b and
  d). A route's existence and kind were already public (D3).
- The facet's telemetry takes the `/act` shape (D8): `restact.mcp.call_tool` loses its `enduser.id` field and gains a
  `restact.auth` child. A query that read `enduser.id` off `restact.mcp.call_tool` reads it off `restact.auth` or
  the log records instead.
- The read-only rule for an invocation is checked in two places in the reference host, the HTTP verb arm and the
  facet, instead of one shared function. D9's guard and conformance cell 1 are what keep them in step.
- A facet call under delegation costs one grant read, as an HTTP request does.
- The absent-token `403` branch has no instance on the reference host (D1). Only other servers exercise it; the
  reference host's absent state is `401` with delegation off, which a host test pins.
- ADR-0175 decision 2 lists "delegation and sub-tokens at the facet" among the refusals made before a read permit
  (`0175:110-111`). On this host only the sub-token refusal remains there, so B4 amends that list; the permit order
  itself does not change, since an admitted delegated call takes its permit as the subject's own call does.
- restact-js advertises `mcp-facet` but not `delegated-tokens`, and its bearer handling treats a delegated token as
  no credential (`packages/core/src/bearer.ts`), so its facet answers `401` and it never advertises the new token.
  The ruling's work item 4 reduces to confirming that, until restact-js adopts delegation.

## Channel reach (consumer ADR-0052)

- **HTTP API:** unchanged, apart from the new token in `service.features`.
- **The host's `/mcp` facet:** gains delegated callers, bound as over HTTP.
- **The `restact mcp` bridge:** no code change. It already forwards a delegated bearer to the HTTP plane, and
  restactd#1845 adds a way to obtain one. Its README gains a sentence saying the host's own facet admits the same
  token where `mcp-delegated-tokens` is advertised.
- **`plugins/` skills:** cheat-sheet rows only (the `RESTACT_MCP` row, the `delegation-bound` row, the feature
  row). No skill changes behaviour.
- **Web UI:** none in restactd.

## Residual risk

- **A later facet tool that writes.** Admitting delegated tokens makes every tool a delegated surface. A write tool
  added without `deny_change` would let a read-only grant write. D9's guard fails on an unclassified tool, but a
  reviewer still has to check that a classification is honest.
- **The two read-only sites can drift.** If the HTTP verb arm's refusal changes, the facet does not follow by itself.
  Conformance cell 1 pins the facet's outcome against the HTTP one for each kind.
- **Reads are the subject's.** A read-only grant is no confidentiality bound. That is ADR-0109's v1 decision, and
  `delegated-prefixes` is the named place to narrow it.
- **Telemetry carries the grant id** for a facet call, as it does for `/act`. Telemetry is operator data; the grant id
  still never appears in `meta`, provenance or any response.

## Rulings

Christopher Byrd (maintainer) ruled on 2026-12-01:

1. **The token's name:** `mcp-delegated-tokens`. It sorts with `mcp-facet` and names the credential as
   `delegated-tokens` does.
2. **A facet-only switch:** none. `RESTACT_MCP` and `RESTACT_DELEGATION` are the switches, because a facet-only one
   would narrow nothing a token holder can do (D1).
3. **`list_verbs` under a read-only grant:** the subject's full view, the same as discovery shows (D4), so the
   facet filters by no more than the other surfaces do.
4. **Telemetry (D8):** in this change. It is small, and the audit trail is part of "provenance is recorded".
5. **The spec change:** one restact/restact PR covering #215 and #224, since they edit neighbouring paragraphs of
   "Requests" and the same Security Considerations (D10).

## Implementation plan

B0 can run beside B1 and B2; B2 merges only after B0's text is approved. B0
merges with the registry row `reserved` and B5 flips it to `provisional` after B2 merges. Holding B0 until B2 merges
would save B5 but keep the approved text off the drafts while the host work runs. Each brief stands alone.

- **B0 (orchestrator or docs-keeper; restact/restact): the Standard text.** One PR covering #215 and #224: apply D10 a to e to the MCP draft, the Delegation draft (both sentences of D10 d) and `registries/feature-tokens.md` (the row `reserved`), plus the two #224 items (the write scope header at `/mcp`, and the Security Considerations merged with D10 c). Approved 2026-12-01.
- **B1 (test-engineer): failing tests first.** In `host/src/mcp_facet.rs`'s tests and `host/src/tests/`:
  - a read-only delegated token at `/mcp`: the three reads and a function succeed; an action and an HTTP action
    answer `403` `delegation-bound` with the problem the HTTP `POST` gets, compared as JSON; a private action of
    another principal answers `delegation-bound`, not `forbidden`; an undeployed route answers the same `404` tool
    error the subject's own token gets;
  - a write grant: the action runs, and the provenance actor matches the HTTP call's;
  - delegation off: a delegated-aud bearer at `/mcp` answers `401`, never `403` and never admitted. Two existing
    tests already pin this and stay as they are: `m8_mcp_facet_follows_its_routers_recognition`
    (`host/src/tests/delegation_edge_tests.rs:863`) and `c1092_mcp_refuses_a_delegated_bearer_when_delegation_is_off`
    (`host/src/tests/core_rules_1092_tests.rs:334`);
  - `d7_mcp_facet_is_refused` (`host/src/tests/delegation_edge_tests.rs:819-854`) asserts that `list_verbs` is
    refused `delegation-bound` under both a read-only and a write grant. It pins the refusal this ADR removes, so B1
    rewrites it on purpose (say so in the commit): renamed for what it now checks, both grants get a normal
    `list_verbs` result equal to the subject's own, on both backends, and its control case (the subject's own
    bearer) stays. Its doc comment's stale `mcp_facet.rs:416` reference goes;
  - the sub-token refusal on all four tools (extend `sub_token_is_refused_centrally_at_the_facet`);
  - the advertisement in `delegation_advert_tests.rs`: the token is present exactly when `RESTACT_MCP` and delegation
    are both on (four cases), and the schema enum check accepts it;
  - telemetry in `host/tests/adr0100_c8_mcp_enduser.rs` (an `otel` test): a delegated facet call's trace has one
    `restact.auth` span, a child of `restact.mcp.call_tool`, carrying `enduser.id`, `restact.caller.kind =
    delegated`, `restact.auth.actor` and `restact.auth.grant_id`; with `RESTACT_ACCESS_LOG=1` the facet's access
    record carries `enduser.id`, `restact.auth.actor` and `restact.auth.grant_id`, as the same token's `/act` access
    record does; the existing subject and anonymous cases stay as they are, and the module doc is rewritten (D8);
  - in `host/src/tests/spans_tests.rs`: `mcp_call_tool_span_is_a_child_of_http_server_only` keeps its parent
    assertion and replaces its "no `restact.auth` span on the MCP path" assertion (`:3348-3353`) with "exactly one,
    a child of `restact.mcp.call_tool`". That test pins today's shape, so B1 changes it on purpose and says so in
    the commit; it pins the new shape no less strictly. `call_tool_core` leaves the structural pin's `ALLOWED_FNS`
    (`:1782`) and the test is renamed without `_and_mcp`;
  - the D9 guard over the tool names;
  - a test that pins the executor's kind check for a function request on an action route, if none exists.

  Plus the cells of D11, their `checkdocs.rs` and `profile_tests.rs` entries, and the REQUIRE list in
  `scripts/conformance-test.sh`. Expected red on main: the admitted cases, the rewritten `d7_mcp_facet_is_refused`,
  the advertisement, telemetry, both `spans_tests` changes, the guard, and cells 1 to 3 (FAIL through the REQUIRE
  list). Expected green on main: delegation off, including the two existing controls above, the sub-token cases and
  cell 4. Run `cargo test -p restactd --lib mcp_facet`,
  `cargo test -p restactd --lib delegation`, `RESTACT_REQUIRE_JS=1 cargo test -p restactd --lib spans_tests` (JS
  runner built), `cargo test -p restactd --features otel --test adr0100_c8_mcp_enduser` (without `--features otel`
  the file compiles to nothing and passes vacuously) and `cargo test -p restact-conformance`.
- **B2 (host-engineer): make B1 pass.** D1 (the advertisement), D2 (remove the facet's `deny_surface` call; the
  comments), D3 (`deny_change` in `invoke_verb`), D6 (`get_object`'s arguments), D8 (the auth span), D9 (the
  classification), and D10 f (the schema enum, after approval). Gates:
  `cargo clippy -p restactd --lib --bins --tests -- -D warnings`, `make clippy-otel`, the B1 commands,
  `python3 openapi/scripts/validate.py`, `make plugins-check`, and `RESTACT_REQUIRE_JS=1 ./scripts/conformance-test.sh`
  (both legs; build the JS runner first). If restactd#1847 (PR #1853) is open, coordinate: both edit
  `call_tool_core` and `invoke_verb`.
- **B3 (code-reviewer):** the diff against this ADR and ADR-0109 D5 and D7, and the tests' strength: each refusal
  is compared with the HTTP problem, not only its status, and the changed `spans_tests` assertion pins the new span
  shape rather than dropping the check.
- **B4 (docs-keeper):** `docs/configuration.md` (the `RESTACT_MCP` row), `docs/http-api.md` (the MCP facet paragraph
  and the `/mcp` row), `docs/guides/ai-agents.md` (give an agent at `/mcp` a delegated token, not the user's own),
  `docs/architecture/security-model.md`, `docs/reference/features.md`, `docs/reference/conformance.md`,
  `cli/docs/mcp/README.md`, the plugin cheat-sheets (`config-cheatsheet.md`, `error-codes.md`, `discovery.md`) with
  `make plugins-sync` and the lock re-bless, the amendment notes in ADR-0093 (D3), ADR-0100, ADR-0109, ADR-0139 (D6)
  and ADR-0175, `make adr-check`, and the changelog. ADR-0100's notes: D4's "no dedicated `restact.auth` seam"
  (`0100:218-220`) and the `restact.auth.mechanism` row's "MCP under `restact.mcp.call_tool`" (`0100:238`): the
  facet now authenticates through `authenticate_in_span`, and `restact.mcp.call_tool` stays a child of
  `http.server` only. ADR-0175's note: decision 2's "delegation and sub-tokens at the facet" (`0175:110-111`)
  becomes "sub-tokens at the facet". ADR-0109's notes: D5, that at the facet the read-only refusal of an action is
  decided once the route resolves and still before policy (D3 here, the Delegation draft's sentence of D10 d); D7's
  refused-surface entry for the facet (`0109:378-379`), that it applies only where `mcp-delegated-tokens` is not
  advertised; and "Not decided here" (`0109:804`), whose bullet drops "delegated use of the MCP facet".
- **B5 (orchestrator; restact/restact), after B2 merges:** flip the `mcp-delegated-tokens` registry row from
  `reserved` to `provisional`.

## References

- restactd#1848; restact/restact#215 (the ruling of 2026-11-29) and #224; restactd#1845 and #1847.
- ADR-0052, ADR-0092, ADR-0093, ADR-0100 (D4 and its `restact.auth.mechanism` row), ADR-0109 (D4, D5, D6, D7, D10,
  D11, D12, D13, "Not decided here"), ADR-0139 (D6, D8), ADR-0175 (decision 2), ADR-0181, ADR-0187 (open PRs #1846
  and #1849; host work restactd#1847, PR #1853).
- `draft-byrd-restact-mcp-00`: "Relationship to REST:ACT", "Requests", "Write scope", "Tools", "Parity", "Security
  Considerations". `draft-byrd-restact-delegation-00`: "The bounds", "Reach of the bounds", "Never-delegable acts,
  and refused surfaces". `registries/feature-tokens.md`.
- Code at 4a0212a49: `host/src/mcp_facet.rs`, `delegation.rs`, `edge_auth.rs`, `server/dispatch.rs`,
  `server/router.rs`, `server/middleware.rs`, `server/access_log.rs`, `invoke.rs`, `discovery.rs`,
  `object_list.rs`, `data_plane.rs`, `ancestry_guard.rs`, `wasm_exec.rs`, `telemetry.rs`, `telemetry/facade.rs`,
  `tests/spans_tests.rs`, `tests/delegation_edge_tests.rs`, `tests/core_rules_1092_tests.rs`;
  `host/tests/adr0100_c8_mcp_enduser.rs`; `conformance/src/main.rs:9386-9439` (`AUTHZ/DELEG-REFUSED-SURFACES`);
  `scripts/conformance-test.sh`; `cli/src/mcp/`. rmcp 3.9.0 `src/service.rs`.
