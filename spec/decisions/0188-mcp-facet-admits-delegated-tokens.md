---
status: accepted
amends: [93, 100, 109, 139, 175]
summary: >-
  The MCP facet admits a delegated token while delegation is on (feature mcp-delegated-tokens). Every tool reaches
  its work through the HTTP plane's operations; the call tools gain the one missing check, refusing an action under a
  read-only grant once the route resolves and before policy. Listings show the subject's view. Sub-tokens stay refused.
---
# ADR-0188 — The MCP facet admits delegated tokens (restactd#1848)

See also [ADR-0211](0211-mcp-facet-six-tools.md) (the facet's six tools) and [ADR-0212](0212-mcp-facet-failed-credential-is-http-401.md) (a credential that fails verification is an HTTP `401`).

**Status.** Accepted 2026-12-01, approved by Christopher Byrd (maintainer), including the Standard text in D10, which changes the MCP draft, the Delegation draft, the feature-token registry and the x-restact schema's token list. **Amends:** ADR-0093 (D3: a delegated token is admitted at the facet where this
token is advertised), ADR-0100 (D4: a facet request has a `restact.auth` span; D8 here), ADR-0109 (D5: at the
facet the read-only refusal of an action is decided once the route resolves, still before policy; D7: the facet
leaves the refused surfaces on such a server), ADR-0139 (D6: only sub-tokens are refused before `list_verbs`),
ADR-0175 (decision 2: delegation is not among the facet's refusals before a read permit). **Feature token:**
`mcp-delegated-tokens`. **Driven by:** restactd#1848 and restact/restact#215. **Relates to:** ADR-0092
(sub-tokens), ADR-0181 (consent), ADR-0187 (the write scope at the facet), ADR-0192 (the `restact` client obtains
a delegated token).

## Context

ADR-0093 mounts a stateless MCP endpoint at `/mcp` with a fixed list of tools (ADR-0211). A delegated grant is the
one supported way to give an agent less than its user's authority, and `/mcp` is where a remote agent arrives. If
the facet refused every delegated token, an agent there could only hold its user's full authority, while the
`restact mcp` bridge, which forwards whichever bearer it holds to the HTTP plane, would accept the same token.

A path-scoped sub-token is a different case. Its whole authority is one direct read of a stored representation, and
a surface that dispatches on its own cannot be trusted to re-derive that confinement.

### How HTTP binds a delegated request

Paths with no directory are under `host/src/`.

1. **Edge.** `edge_auth.rs` treats a bearer as delegated only while the router recognises delegation. It reads the
   grant from the store on every request, checks that it is live and exchanged and that its subject and actor match
   the token, and builds the principal from the grant's snapshot with no sub-scope. The delegation record
   `{actor, grant, read_only}` rides beside the principal, never on it. A trusted identity header beside a
   bearer whose `aud` names `restact-delegated` is `401` (ADR-0109), and so is an OIDC token that names it.
2. **The read-only refusal.** `delegation::deny_change` refuses every method but `GET`/`HEAD` under a read-only
   grant. The HTTP handlers call it before policy and existence, on the object arm and the verb arm. It is a handler
   check, not a frame check: nothing below the handler repeats it.
3. **Into the frame.** The invocation operations (`invoke.rs`) take the actor and hand it to the root frame. From
   there the frame-level rules apply with no help from the edge: the stamp check at a `runs_as=owner` switch
   (ADR-0109 D6 c), the consent rule of ADR-0181, `identity.actor()` (D11), the provenance actor (D10), the event
   actor (D9) and the bounds an asynchronous operation captures (D6 a).
4. **Data-plane writes** run under `with_request_actor` and pass `delegated` to `data_plane_op`, which reads it only
   to refuse a secret-value `PUT` (D13).
5. **Native verbs** get the request's header fields through `collect_request_headers`, which withholds
   `Authorization` under delegation.
6. **Reads ignore the delegation.** Discovery and `GET /act` take the principal only. A v1 grant carries no prefixes
   (`delegated-prefixes` is reserved and never advertised), so a grant reads what its subject reads.

### What each facet tool calls

| Tool | Operation it calls | The HTTP equivalent | What delegation needs |
|---|---|---|---|
| `call_function` | `invoke_op`, or `invoke_http_function` for an HTTP verb | the same operations | the actor reaches the root frame, `Authorization` is withheld |
| `call_action` | `invoke_action`, or `invoke_http_action` | the same operations | the same, and the read-only refusal, which HTTP makes in a handler the facet does not run (D3) |
| `get_operation` | the operation route's own code | `GET /operations/<id>` | the principal and the delegation, passed on |
| `list_verbs` | `discovery::visible_descriptors` | the same filter, behind `/.well-known/restact` and `/openapi.json` | nothing: a read with the same view |
| `list_objects` | `list_objects_op` | `GET /act` | nothing: a read with the same view |
| `get_object` | `data_plane_op(GET)` | a `GET` served from storage; an HTTP `GET` may run a `:get` accessor, `get_object` never does | the data-plane arguments (D6) |

The facet has no write, deploy, blob, registration, subscription or admin tool, and `GET /mcp` is `405`, so no
response outlives the call that produced it. No tool reaches the grants API, the exchange, the sub-token mint, an
administrative route, an SSE stream or an embedder route, the surfaces ADR-0109 D7 keeps refused.

So the one bound that would be lost is the read-only refusal of an action. Admitting delegated tokens without it
would let a read-only grant run actions.

## Decisions

### D1 — One token, one predicate, no new switch

- **The token.** `mcp-delegated-tokens`, advertised exactly when `mcp-facet` and `delegated-tokens` both are. It
  adds no member to the discovery document.
- **Admission follows the advertisement.** The facet admits a delegated principal exactly when its router
  recognises delegation. Advertisement, recognition and admission come from one predicate, as ADR-0109 D12 arranges
  for the grants routes, so they cannot disagree.
- **No variable of its own.** The operator's switches are `RESTACT_MCP` (no facet) and `RESTACT_DELEGATION=off` (no
  delegation anywhere, and every grant revoked). A switch that refused delegated tokens at the facet alone would
  narrow nothing a token holder can do, since the same token keeps working on `/act` and through the bridge.

What a delegated token and a sub-token get at `/mcp`:

| Host | Delegated token | Path-scoped sub-token |
|---|---|---|
| Facet off | `/mcp` is a path the server does not serve | the same |
| Facet on, delegation off (`RESTACT_DELEGATION=off`, or no HS256 key) | HTTP `401`: not recognised, and the ordinary HS256 path refuses the delegated audience | `403` `forbidden` where sub-tokens exist |
| Facet on, delegation on (token advertised) | admitted and bound as D3 to D6 say | `403` `forbidden` |
| Another server with `mcp-facet` and `delegated-tokens` but not this token | `403` `delegation-bound` (the MCP draft's MUST) | `403` |

The last row's `403` `delegation-bound` never occurs on the reference host, because recognition and admission are
one predicate. So the facet makes no `deny_surface` call.

### D2 — The edge

- Each `POST /mcp` is authenticated once, before its message is read, and a credential that fails verification is an
  HTTP `401` (ADR-0212). The sub-token refusal (D7), the access line and the tool dispatch follow in
  `call_tool_core`.
- The grant is read from the store on every request, so a `DELETE` or `PATCH` of the grant takes effect on the next
  one, and a call already running completes (ADR-0109 D4). No decision is carried from one request to the next.
  `GET /mcp` is `405` and a `POST` answers with its one result, so nothing streams past a revocation; that is
  ADR-0109 D7's reason for refusing SSE, and it does not apply here.

### D3 — `call_action` refuses an action under a read-only grant

- After the route resolves and a verb of the wrong kind has got its `405` (ADR-0211), and before any policy or
  invocation, `call_action` calls `delegation::deny_change(&deleg, &Method::POST, &route)` and returns the refusal as
  a tool error that carries the problem `POST /act/<route>` gets with the same token. An HTTP action is refused in
  the same way. `call_function` proceeds as `GET` would.
- **After resolution, because the equivalent request exists only then.** A tool call names a route, not a method,
  and a call of the wrong kind or of an absent route is refused for every caller alike. ADR-0109 D5 decides the
  refusal before policy or existence; at the facet it is decided once the route resolves and still before policy, and
  the Delegation draft says so. Resolution reads the registry and no policy, so a private action of another principal
  answers `delegation-bound`, never `forbidden`. A route that resolves to no verb answers `404`
  `verb-not-deployed`, and one that cannot be addressed answers `404`, `400` or `501` as ADR-0138 D7 gives them,
  before the grant is looked at, while the same token's HTTP `POST` to that route answers `delegation-bound`. The
  difference tells the caller nothing new: `OPTIONS` answers without a credential and confirms a route and its kind by
  name (ADR-0139 D8, point 4).
- **A redeploy cannot slip an action past the refusal.** The executor enforces the kind it is asked to run, so a
  function redeployed as an action between resolution and execution fails the kind check instead of running.
- **A write grant** runs the action as over HTTP: the actor reaches the root frame, `Authorization` is withheld from
  a native verb, and the frame-level bounds of the Context's step 3 apply.
- **Not offered at the facet:** `Prefer: respond-async`, `Idempotency-Key` and preconditions. ADR-0109 D6 a's
  asynchronous capture is therefore not reachable from the facet. A verb that verifies webhook signatures is refused
  at the facet for every caller (`HttpEntry::facet`).
- **With the write scope of ADR-0187**, both bounds apply, as ADR-0187 says for HTTP.

### D4 — `list_verbs` shows what discovery shows the same token

`list_verbs` returns the `verbs` of the discovery document that `GET /.well-known/restact` returns for the same
credential, without a secrets mount's `seal` (ADR-0211): the subject's view, filtered by the subject's read and
execute rights (ADR-0139), with the actions a read-only grant cannot run still listed. Discovery ignores the
delegation, so this shows nothing the token cannot already fetch. Filtering the list by grant would make the facet
the only surface that does so, and the agent learns of the bound from the first refused call, whose error says the
delegation refused it.

### D5 — `list_objects` shows what `GET /act` shows the same token

The facet calls `list_objects_op` with the same principal as the HTTP listing. A v1 grant has no prefixes, so its
read reach is the subject's. A later `delegated-prefixes` must narrow `list_objects_op` itself, which bounds both
surfaces at once, and not only the HTTP handler.

### D6 — `get_object` makes the HTTP arm's call

`get_object` passes `deleg.is_some()` as `data_plane_op`'s `delegated` argument and runs the call under
`with_request_actor`, as the HTTP object arm does. Neither is read on the `GET` path, but the two call sites pass the
same delegation arguments, so a later data-plane change that reads either one cannot miss the facet. The facet
passes `CreateOrigin::REQUEST`, which only a write reads and which is what a delegated caller gets over HTTP.
`get_object` runs no accessor verb, for any caller; that is not a delegation matter.

### D7 — Path-scoped sub-tokens stay refused

The check is central and comes before any tool runs, for the reason in the Context. A delegated principal never
carries a sub-scope.

### D8 — Telemetry records a facet call's delegation

- **Auth has its own span.** The facet authenticates through `authenticate_in_span`, so a `POST /mcp` has one
  `restact.auth` span, a child of `http.server` beside `restact.mcp.call_tool` (ADR-0212 D6), recording
  `enduser.id`, `restact.auth.mechanism`, `restact.caller.kind = delegated`, `restact.auth.actor` and
  `restact.auth.grant_id`, as a `/act` request does. `restact.mcp.call_tool` declares no field.
- **The log records follow.** The appender copies `enduser.id`, the actor and the grant id from `restact.auth` onto
  the request root `http.server`, and a tool call runs under that root. So the facet's access record and every other
  log record in the call's trace carry those three attributes in their OTLP export, as a `/act` record does. The
  access line's text names no actor, for `/act` as well.
- **A structural pin** in `tests/spans_tests.rs` fails on a direct `authenticate_request` call outside
  `authenticate_in_span` and its listed wrappers, the facet included.

### D9 — Every facet tool is classified

Each tool name is classified as a read (`get_operation`, `list_verbs`, `list_objects`, `get_object`) or an
invocation (`call_function`, `call_action`). A tool with no class is refused, and a guard test fails on a catalog
tool without one. A tool added later under its own token (a write or deploy tool) is admitted under delegation only
if it calls `deny_change` with its equivalent method before policy and reaches state only through the HTTP plane's
operation with the actor: `with_request_actor`, `data_plane_op`'s `delegated` for ADR-0109 D13, the actor argument of
the invocation operations. Otherwise it refuses a delegated principal with `deny_surface`.

### D10 — Where the Standard says it

- The MCP draft's "Requests" lets a server admit a narrowed credential only under a feature token whose defining
  text says how each tool is confined, and its "Delegated tokens" section is that text for `mcp-delegated-tokens`.
- The Delegation draft's "The bounds" states when the read-only refusal is decided at the facet, and "Never-delegable
  acts, and refused surfaces" lists the facet unless the server advertises such a token. Neither sentence names this
  token, so a later one needs no change there. Both drafts carry the rule because neither extension can relax the
  other's MUST.
- The token has a row in `registries/feature-tokens.md` and a value in the x-restact schema's feature list.

### D11 — Conformance

The cells are gated on their tokens and run on both executor backends. With a JavaScript tier
required, `scripts/conformance-test.sh` requires `mcp-delegated-tokens` too, so they cannot pass by skipping.

1. **`AUTHZ/DELEG-MCP-READONLY`**: with a read-only delegated token, `get_object`, `list_objects`, `list_verbs` and
   `call_function` answer what the equivalent HTTP request answers. An undeployed route answers the same `404` tool
   error the subject's own token gets there. `call_action` is a tool error whose structured content is the problem the same
   token's `POST` receives, and the object the action would write is unchanged. An action the subject may not execute
   also answers `delegation-bound`.
2. **`AUTHZ/DELEG-MCP-WRITE`**: with a write grant, `call_action` succeeds, and the provenance actor, `caller.actor()`
   and the event's actor are those of the same action over HTTP.
3. **`AUTHZ/DELEG-MCP-REVOKE`**: after the subject deletes the grant, the token's next request is refused with an HTTP
   `401`.
4. **`AUTHZ/MCP-SUBTOKEN-REFUSED`** (`mcp-facet` and `path-scoped-tokens`): a sub-token gets a `403` `forbidden` tool
   error from each tool, and the same sub-token reads the object over HTTP.
5. **`AUTHZ/DELEG-REFUSED-SURFACES`**: its `/mcp` step runs only where `mcp-facet` is advertised and
   `mcp-delegated-tokens` is not, and expects `403` `delegation-bound`. It binds servers other than restactd.

## Alternatives considered

- **Keep the refusal, with the bridge as the way in.** Rejected: `/mcp` is where
  a remote agent arrives, the bridge needs a local process, and the two would keep disagreeing about one token.
- **Refuse both call tools under a read-only grant**, admitting only the reads. It would keep the refusal ahead of
  resolution, as over HTTP. It lost on parity: over HTTP a read-only grant runs functions, and ADR-0109 D5 admits them on purpose.
- **Also answer `delegation-bound` for a route that does not resolve**, under a read-only grant. The facet would then
  match an HTTP `POST` to an undeployed route, but a deployed function still answers differently from an undeployed
  route, so existence is still consulted. It adds a second
  answer for an undeployed route that only read-only delegated callers get, and hides nothing `OPTIONS` does not
  already show.
- **Filter `list_verbs` to what the grant may invoke** (drop actions under a read-only grant). The facet would be
  the only surface filtering by grant, out of step with discovery and `/openapi.json` for the same token, and the
  filter would be a second copy of D5's rule to keep in step. A member marking the actions a grant refuses could be
  added later as an additive change; nothing here needs it.
- **Filter `list_objects` to the grant.** A no-op in v1, since a grant has no prefixes. D5 says where the filter goes
  when `delegated-prefixes` arrives.
- **Opt-in, default off.** It protects nothing,
  since the facet admits nothing the same token lacks over HTTP.
- **A facet-only switch** (`RESTACT_MCP_DELEGATION=on|off`, default on, parsed fail-closed like
  `RESTACT_DELEGATION`). It would let the reference host show the absent `403` branch black-box and give an operator a
  lever that revokes nothing. It costs a variable, its docs, boot-refusal tests and a second predicate to keep in
  step, and it narrows nothing an attacker holding the token can do. 
- **The defining text in the Delegation draft** rather than the MCP draft. The Delegation draft owns the bounds, but
  the tools and their equivalent requests are defined in the MCP draft.
- **Declaring the auth fields on `restact.mcp.call_tool`.** It would record the same values, but on a span that
  queries and alerts written for `/act` do not read, and leave the facet the one authenticating site exempt from the
  structural pin and from `record_auth_success`'s span assertion.

## Consequences

- An agent at `/mcp` can hold less than its user's authority. A read-only grant lets it read and run functions; an
  action is refused with a tool error saying the delegation refused it.
- The facet and the bridge agree about a delegated token.
- A read-only grant bounds changes, not reads. An agent holding one reads everything its subject reads, including
  text other principals wrote that may be aimed at a model. The Delegation draft states that rule ("Read-only blocks
  changes only").
- `list_verbs` lists actions a read-only grant cannot run; the agent learns of the bound from the first refusal.
- A read-only delegated `call_action` of an undeployed route answers `404`, where the same token's HTTP `POST` answers
  `delegation-bound`. A route's existence and kind are public (D3).
- The read-only rule for an invocation is checked in two places in the reference host, the HTTP verb arm and the
  facet, instead of one shared function. D9's guard and conformance cell 1 keep them in step.
- A facet request under delegation costs one grant read, as an HTTP request does.
- The absent-token `403` branch has no instance on the reference host (D1). Only other servers exercise it; the
  reference host's absent state is `401` with delegation off, which a host test pins.

## Channel reach (consumer ADR-0052)

- **HTTP API:** only the token in `service.features`.
- **The host's `/mcp` facet:** delegated callers, bound as over HTTP.
- **The `restact mcp` bridge:** forwards a delegated bearer to the HTTP plane, and obtains one from a grant
  (ADR-0192).
- **`plugins/` skills:** cheat-sheet rows only.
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

## References

- restactd#1848; restact/restact#215 and #224.
- ADR-0092, ADR-0093, ADR-0100 (D4), ADR-0109 (D4 to D7, D9 to D13), ADR-0138 (D7), ADR-0139 (D6, D8), ADR-0175
  (decision 2), ADR-0181, ADR-0187, ADR-0192, ADR-0211, ADR-0212.
- `draft-byrd-restact-mcp-00`: "Requests", "Tools", "Parity", "Delegated tokens", "Security Considerations".
  `draft-byrd-restact-delegation-00`: "The bounds", "Never-delegable acts, and refused surfaces".
  `registries/feature-tokens.md`.
- Code: `host/src/mcp_facet.rs`, `delegation.rs`, `edge_auth.rs`, `server/dispatch.rs`, `invoke.rs`, `discovery.rs`,
  `object_list.rs`, `data_plane.rs`, `telemetry.rs`, `telemetry/facade.rs`; `conformance/src/main.rs`.
