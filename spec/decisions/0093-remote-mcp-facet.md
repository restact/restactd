# ADR-0093 — Remote MCP facet (feature `mcp-facet`)

- Status: accepted 2026-08-21 — implemented on branch `adr-0093-remote-mcp-facet-impl`, [PR #82](https://github.com/cognitivegears/restact/pull/82): RESTACT_MCP-gated /mcp via rmcp 3.1 StreamableHttpService, stateless, four coarse tools, identity-chain auth, sub-tokens centrally refused.
- Date: 2026-08-21
- Feature token: `mcp-facet` (new; Specification Required registry addition)

## Context

This is an incoming ask from the downstream consumer (`cognitivegears/tabularasa`, its
agent-integration program). File:line cites below are at rev `607b170` (the downstream pin,
2026-08-18).

A REST/ACT server today speaks exactly one machine protocol: its own HTTP plane. An agent
that wants to drive one has two options, both mediated:

1. **The verbsmith stdio bridge** (`mcp/`) — a *client-side* MCP server: a local child
   process spawned by the agent harness (stdio transport), holding the host base URL and
   bearer in its own environment, translating MCP `tools/call` into HTTP. It works — the
   downstream consumer's entire live-agent loop runs through it — but it is structurally
   local: it requires a checkout and a Rust build next to the agent (`make verbsmith`
   downstream), it cannot serve a *remote* MCP client at all (stdio has no network story),
   and each agent deployment carries its own bridge binary and configuration.
2. **Raw HTTP** — every REST/ACT route is plain HTTP, so any agent could be taught the
   protocol by prompt. In practice this means re-teaching discovery, verb kinds,
   `problem+json`, and route validation to every harness separately; MCP exists precisely so
   that this per-harness teaching is not the integration surface.

Meanwhile the MCP ecosystem standardized the remote case. The **2026-07-28 revision of the
MCP specification** made the Streamable HTTP transport the sole non-stdio transport (the
older HTTP+SSE transport, introduced 2024-11-05, is deprecated), first-classed **stateless
operation** (a server MAY operate without retained per-session state; clients must not
assume server-side session affinity), and **prohibits per-connection tool lists** — the
tool surface a server advertises must not be fabricated per connection. Remote MCP clients
(hosted agent platforms, other vendors' harnesses, MCP-capable IDEs) connect to an HTTPS
URL and expect exactly this shape.

The missing piece is therefore a small one: a REST/ACT server that can *itself* answer MCP
over its existing HTTP listener would be directly usable by any remote MCP client, with no
sidecar process, no second port, no second credential story — the same bearer, the same
authorization evaluation, the same discovery document as ground truth.

Two pieces of downstream evidence shape the tool-surface decision (D4):

- **Dynamic per-route tools measurably collapse model tool choice.** The downstream
  consumer's 2026-08-18 credentialed eval (run
  `eval-2026-08-18T05-46-12-766Z-ccc37ac0…`, recorded in its `agent/evals/results/` and
  `DEFERRED.md`) scored **1/6 on its capability floor versus an 11/11 baseline** when
  OpenAPI-enriched dynamic per-route tools were present-but-miswired: the model's tool
  choice flipped almost entirely onto the enriched per-route tools (a raw-SDK census
  counted **zero** `invoke_verb` calls) and away from the generic tools that worked. The
  follow-up run at pin `607b170` (12/12, floor 6/6) recovered with a healthy mix — but the
  episode demonstrates that a large, generated, per-route tool surface *dominates* model
  attention and is a reliability liability, not a convenience.
- **The generic-tool surface is proven.** The verbsmith bridge's small built-in set —
  `invoke_verb` (route + input, template-aware since PR #79/#80), `list_objects`,
  `get_object` (`mcp/src/tools.rs:108-149`) — carried the downstream consumer's entire
  11/11 baseline before any dynamic tool was callable at all.

## Decision

**D1 — an optional, env-gated MCP facet mounted at `/mcp` on the host's own router.** When
enabled, `restact_host::run` mounts an MCP server endpoint at `/mcp` on the same axum
router (axum 0.8, `host/Cargo.toml:43`) and the same listener as the rest of the host —
no second port, no second process. Implementation vehicle: the official Rust MCP SDK,
**rmcp 3.1.x**, whose `StreamableHttpService` (feature `transport-streamable-http-server`)
is a `tower::Service` mountable directly via `Router::nest_service("/mcp", …)`. The facet
is **off by default** and enabled by a single env gate (working name `RESTACT_MCP=1`; the
implementing PR owns the exact spelling). Rationale for opt-in: this is a brand-new ingress
onto an existing authority surface; an operator should turn a new door on deliberately, and
the downstream deployment doctrine (acknowledged off-box postures) composes better with an
explicit switch. This mirrors the events plane's env posture (`RESTACT_DISABLE_EVENTS`)
in mechanism, inverted in default because events ship mature and this ships new.

**D2 — Streamable HTTP transport only, stateless.** The facet speaks the MCP
**Streamable HTTP** transport exclusively — the deprecated HTTP+SSE transport
(2024-11-05 vintage) is never offered, and no `/sse` endpoint exists. Operation is
**stateless** per the 2026-07-28 revision: the server retains no per-session state, issues
no session affinity requirement, and every request is self-contained (rmcp:
`StreamableHttpServerConfig { stateful_mode: false, … }`). Protocol version negotiation is
SDK-managed, accepting clients down to protocol version **2025-06-18**. `GET /mcp` (the
optional server-initiated event stream) returns `405 Method Not Allowed`, which the
transport spec permits for servers that never initiate messages — v1 has no
server-initiated flow at all (D7). Statelessness is not incidental: the reference host's
process-isolation mode re-execs workers per invocation, and a stateless facet composes
with that execution model with zero shared-session machinery.

**D3 — authentication is the host's existing bearer model, applied per-request at the
facet.** Every `POST /mcp` is authenticated by the same identity chain the HTTP plane uses
(trusted headers → OIDC/JWKS → HS256 bearer, `host/src/auth.rs`), resolving to the same
`Principal` — the facet confers **no capability beyond the presented bearer**, and an
unauthenticated caller resolves to the anonymous principal exactly as it would on
`GET /v1/...`. Consequences, stated explicitly:

- On an anonymous-open host, the facet is anonymous-open too — the same posture, one more
  door. Operators gate the facet with the same perimeter they gate the HTTP plane with.
- **Path-scoped sub-tokens ([ADR-0092], v1-narrowed) are refused at the facet.** A
  sub-token's entire v1 authority is exactly one operation — a direct `GET`/`HEAD` read of
  an in-scope stored representation — and the amendment's central deny gate already refuses
  sub-tokens on embedder-registered routes precisely because downstream surfaces cannot be
  trusted to re-derive confinement. The facet is the same class of surface: sub-tokens are
  refused centrally, before any MCP dispatch.
- **OAuth 2.1 / Protected Resource Metadata (RFC 9728) is a future additive, not v1.** The
  MCP authorization spec's OAuth discovery flow matters for *public* remote servers whose
  clients arrive credential-less. This facet's v1 consumers are configured clients that
  already hold a bearer. Adding PRM later is purely additive (a metadata document plus an
  issuer delegation) and changes nothing about D3's enforcement path.
- Per the MCP transport spec's DNS-rebinding guidance, the facet validates `Origin` when
  one is present: a browser-origin request is refused unless the deployment's existing CORS
  configuration ([ADR-0041]) admits that origin. Non-browser MCP clients send no `Origin`
  and are unaffected.

**D4 — the tool surface is coarse, stable, and derived from discovery — never per-route.**
`tools/list` returns a **fixed, small set**, identical for every caller and every
connection (the 2026-07-28 prohibition on per-connection tool lists makes anything else
non-conformant; the downstream eval evidence above makes anything else unwise). v1 set,
mirroring the verbsmith bridge's proven built-ins (`mcp/src/tools.rs:108-149`) by name
where a counterpart exists:

- **`invoke_verb`** — invoke any verb by its **concrete** route (`route`, `input`):
  function → GET, action → POST. Kind resolution is template-aware exactly as the bridge's
  `Catalog::kind_for_route` (PR #79): the caller supplies the concrete instantiation
  (`ws/w1:rowCreate`), never a template spelling, and the facet resolves it against the
  discovery document's advertised routes — an unknown route refuses without touching the
  data plane.
- **`list_verbs`** — the discovery document's verb inventory (route templates, kinds,
  descriptions) as data, so an MCP-only client can learn what `invoke_verb` can address
  without a second protocol. This is the facet's replacement for the bridge's dynamic
  catalog: discovery stays the single source of truth; it is *served through* a stable
  tool rather than *compiled into* per-route tools.
- **`list_objects`** — the collection listing (`GET /v1`), prefix/page parameters as the
  bridge's tool of the same name.
- **`get_object`** — one object's stored representation (`GET /v1/<path>`).

All four are thin translations onto the host's **existing internal dispatch** — the same
code paths, the same policy evaluation, the same quota metering as the equivalent HTTP
request from the same principal. The facet must never grow a privileged shortcut around
them.

Deliberately **absent** from v1: raw data-plane writes (`put_object`/`delete_object`) and
deploy-class tools (`deploy_verb`/`delete_verb`). Mutation in a well-formed REST/ACT
application flows through action verbs, which `invoke_verb` fully reaches under the
caller's own execute grants; the raw write and deploy planes are the sharpest capabilities
the host has, and the bridge itself only exposes them behind explicit client-side gates
(`VERBSMITH_ALLOW_DATA_WRITES`, `VERBSMITH_ALLOW_DEPLOY`, `mcp/src/tools.rs:104-120`). A
later version MAY add them behind a server-side opt-in; starting without them keeps the new
ingress's v1 blast radius at "what the caller's verbs already permit."

**D5 — the feature token `mcp-facet`.** Advertised in `service.features` **only when the
facet is enabled** (the conditional-advertising precedent of `path-scoped-tokens`, which
gates on `RESTACT_JWT_SECRET`). A client MUST gate on it; when it is absent, `/mcp` does
not exist (404, indistinguishable from any unregistered route). One token names the whole
independently-observable behavior: the endpoint, the transport contract, and the v1 tool
set. A future widening that changes the contract incompatibly takes a NEW token per the
registry's permanence rule; additive tools under the same contract do not.

**D6 — trust boundary: the facet is a new ingress, not a new authority.** Stated as
normative obligations on the implementation:

1. **Same authorization, same evaluation, no second policy layer.** Every tool call
   resolves to the identical internal operation the HTTP plane would perform for the same
   principal — 401/403/422 outcomes included. The facet must not cache authorization
   decisions across requests (stateless, D2) and must not carry its own allow/deny logic
   that could drift from `policy.rs`.
2. **Tool results are data.** Verb output returned through `tools/call` is untrusted
   content crossing to the MCP client; the facet transcribes it (as MCP `content` items
   and `structuredContent`) and never interprets, executes, or rewrites it. Prompt-injection
   defense is the *client's* obligation (as it already is for the bridge); the facet's
   obligation is to never launder verb output into anything that looks server-authored.
3. **Errors are honest.** Host refusals surface as MCP tool errors carrying the
   `problem+json` machinery's information (status, `restact_code`, detail), never as
   fabricated success or silent empties.
4. **Metering is the caller's.** Invocation budgets, quotas, and rate limits land on the
   authenticated principal exactly as on the HTTP plane; the facet adds no unmetered path.

**D7 — explicit v1 non-goals.** No sampling, no elicitation, and no server-initiated flow
of any kind (`GET /mcp` is 405, D2); no MCP resources or resource subscriptions; no
prompts; no `tools/list_changed` notifications (the list is static while the process
runs); no OAuth 2.1/PRM (D3); no tasks extension; no dynamic per-route tools (D4, ever —
this one is a contract, not a deferral). Each absent item is either additive later under
this token or contract-changing under a new one, per D5.

## Consequences

- Any remote MCP client can drive any REST/ACT server that advertises `mcp-facet`, with
  the same credential it would use for HTTP — no sidecar, no checkout, no build step.
- The host grows an optional dependency on rmcp 3.1.x behind the enable gate. Off by
  default, the facet contributes no listener behavior, no discovery token, and no attack
  surface.
- The tool surface is deliberately duller than the verbsmith bridge's (no dynamic tools,
  no forge, no data writes in v1). The bridge remains the right vehicle for a *local*,
  trusted agent that wants those extras behind its own gates; the facet is the right
  vehicle for a *remote* caller. They are complements in v1, not substitutes — a later
  thinning of the bridge into a shim over the facet is possible but out of scope here.
- Statelessness forgoes MCP's session-resumption and server-push affordances; if a future
  consumer needs server-initiated flows (elicitation, subscriptions), that lands as a
  deliberate stateful extension, likely under a new token.
- The feature-token registry row and the `x-restact-extension.schema.json` enum entry land
  with this proposal (the [ADR-0087] filing shape); draft §-text and the `/mcp` route
  documentation land with the implementing change (the [ADR-0084]/[ADR-0089] sequencing).
- Conformance: the facet is optional, so the minimal-core conformance surface
  ([ADR-0015]) is untouched; a facet-enabled host gains facet-specific conformance
  obligations (D2/D3/D4/D6) testable over plain HTTP.

## Alternatives considered

- **A standalone MCP bridge sidecar** (a separate deployable terminating MCP and
  forwarding HTTP — the verbsmith architecture, networked). Rejected: it duplicates the
  host's authentication reasoning in a second process (bearer pass-through or, worse, a
  bridge-held credential acting as confused deputy for many callers), adds a second port
  and TLS story to every deployment, and must poll or re-implement discovery. In-host, the
  identity chain, the discovery document, and the dispatch internals are simply *there*.
- **Evolving the verbsmith stdio bridge into the remote server.** Rejected: verbsmith is a
  client-side component by design — it holds *its* operator's credential and multi-host
  routing config in local env, and its write/deploy gates (`VERBSMITH_ALLOW_*`) are
  client-side policy, meaningful only when the bridge and its operator are the same trust
  domain. Networking it inverts that model into exactly the confused-deputy sidecar above.
  The bridge stays what it is; a later *thinning* of its transport internals onto the
  facet is noted as possible and deliberately unscheduled.
- **Dynamic per-route tools at the facet** (the bridge's catalog model). Rejected twice
  over: the 2026-07-28 revision prohibits per-connection tool lists, and per-*principal*
  route visibility would make any honest dynamic list per-connection in effect; and the
  downstream 2026-08-18 eval measured the failure mode (floor 1/6, tool choice captured by
  the generated tools). The generic surface is the proven one.
- **Do nothing** (stdio bridge suffices). Rejected: stdio structurally cannot serve a
  remote MCP client, and the class of consumers that motivated this ask (hosted agent
  platforms, MCP connectors) only speak remote transports.
- **Stateful Streamable HTTP with session management.** Rejected for v1: buys resumability
  and server-push that no v1 flow uses (D7), at the cost of session state that fights the
  process-isolation execution model. Additive later if a consumer materializes.

## Open questions for the upstream maintainer

1. **Env-gate spelling and polarity** — `RESTACT_MCP=1` opt-in is this draft's position
   (D1 states why); if the project prefers default-on with `RESTACT_DISABLE_MCP`, D5's
   conditional token advertising absorbs either choice.
2. **`list_verbs` vs. MCP resources** — v1 serves discovery through a tool because tool
   support is universal across MCP clients while resource support is not. If the project
   would rather also (or instead) expose the discovery document as an MCP resource, that
   is additive and this draft takes no position beyond "the tool must exist."
3. **Facet-specific rate limiting** — D6.4 inherits the principal's existing metering. Is
   a facet-level connection/request ceiling (independent of principal quotas) wanted as a
   DoS courtesy on the new parser surface, and if so, is the quota machinery the home (the
   [ADR-0092] mint-limit precedent)?
4. **Anonymous-host posture** — D3 permits the facet on an anonymous-open host (same
   posture as the HTTP plane, operator-gated at the perimeter). If the project would
   rather refuse to enable the facet without an authn mode configured, that is a stricter
   legal position; this draft prefers posture parity with the plane it fronts.

[ADR-0015]: 0015-conformance-minimal-core.md
[ADR-0041]: 0041-cors-for-browser-clients.md
[ADR-0084]: 0084-identity-invoker.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
[ADR-0089]: 0089-verb-deployment-history.md
[ADR-0092]: 0092-path-scoped-sub-tokens.md
