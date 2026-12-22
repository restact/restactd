---
status: accepted
summary: >-
  An optional MCP facet mounts at /mcp on the host's own router (RESTACT_MCP=1, off by default), speaking Streamable HTTP statelessly via rmcp. It authenticates through the ordinary identity chain, refuses sub-tokens centrally, and exposes a fixed six-tool set (ADR-0211), never per-route tools. Advertised as mcp-facet only when enabled.
---
# ADR-0093 — Remote MCP facet (feature `mcp-facet`)

Amended by [ADR-0211](0211-mcp-facet-six-tools.md): D4's list is six tools, with `call_function` and `call_action` in place of `invoke_verb` and with `get_operation` added (amended 2026-12-21).

Amended by [ADR-0212](0212-mcp-facet-failed-credential-is-http-401.md): under D3 every `POST /mcp` is authenticated before its message is read, and under D6 item 3 a refusal of the `/mcp` request itself is an HTTP response, not a tool error (amended 2026-12-22).

- Feature token: `mcp-facet` (Specification Required registry addition)

## Context

A REST:ACT server today speaks exactly one machine protocol: its own HTTP plane. An agent
that wants to drive one has two options, both mediated:

1. **The restact-mcp stdio bridge** (`mcp/`) — a *client-side* MCP server: a local child
   process spawned by the agent harness (stdio transport), holding the host base URL and
   bearer in its own environment, translating MCP `tools/call` into HTTP. It works — the
   consumer's entire live-agent loop runs through it — but it is structurally
   local: it requires a checkout and a Rust build next to the agent (a separate build step), it cannot serve a *remote* MCP client at all (stdio has no network story),
   and each agent deployment carries its own bridge binary and configuration.
2. **Raw HTTP** — every REST:ACT route is plain HTTP, so any agent could be taught the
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

The missing piece is therefore a small one: a REST:ACT server that can *itself* answer MCP
over its existing HTTP listener would be directly usable by any remote MCP client, with no
sidecar process, no second port, no second credential story — the same bearer, the same
authorization evaluation, the same discovery document as ground truth.

Two pieces of evidence shape the tool-surface decision (D4):

- **Dynamic per-route tools measurably collapse model tool choice.** A downstream agent
  evaluation found that present-but-miswired generated per-route tools captured model tool
  choice and collapsed task success, while the small generic set carried the baseline. A large,
  generated, per-route tool surface *dominates* model attention and is a reliability liability.
- **The generic-tool surface is proven.** The restact-mcp bridge's small built-in set —
  `invoke_verb` (route + input, template-aware), `list_objects`, `get_object` (`mcp/src/tools.rs`)
  — carried a full agent baseline before any dynamic tool was callable.

## Decision

**D1 — an optional, env-gated MCP facet mounted at `/mcp` on the host's own router.** When
enabled, `restactd::run` mounts an MCP server endpoint at `/mcp` on the same axum
router (axum 0.8) and the same listener as the rest of the host —
no second port, no second process. Implementation vehicle: the official Rust MCP SDK,
**rmcp 3.1.x**, whose `StreamableHttpService` (feature `transport-streamable-http-server`)
is a `tower::Service` mountable directly via `Router::nest_service("/mcp", …)`. The facet
is **off by default** and enabled by a single env gate, `RESTACT_MCP=1`. Rationale for opt-in:
this is a brand-new ingress onto an existing authority surface; an operator should turn a new
door on deliberately. This mirrors the events plane's env posture (`RESTACT_DISABLE_EVENTS`)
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
- **A delegated token is admitted while delegation is on, and bound as over HTTP; sub-tokens are refused, below.**
  *Amended 2026-12-01 ([ADR-0188](0188-mcp-facet-admits-delegated-tokens.md)): this bullet said the facet refused
  delegated tokens. Where `mcp-delegated-tokens` is advertised the facet authenticates one on each call and each
  tool has the outcome of the equivalent HTTP request made with it; with delegation off it is `401`, as over HTTP.*
- **Path-scoped sub-tokens ([ADR-0092], v1-narrowed) are refused at the facet.** A
  sub-token's entire v1 authority is exactly one operation — a direct `GET`/`HEAD` read of
  an in-scope stored representation — and the central deny gate already refuses
  sub-tokens on embedder-registered routes precisely because downstream surfaces cannot be
  trusted to re-derive confinement. The facet is the same class of surface: sub-tokens are
  refused centrally, before any MCP dispatch.
- **OAuth 2.1 / Protected Resource Metadata (RFC 9728) is a future additive, not v1.** The
  MCP authorization spec's OAuth discovery flow matters for *public* remote servers whose
  clients arrive credential-less. This facet's v1 consumers are configured clients that
  already hold a bearer. Adding PRM later is purely additive (a metadata document plus an
  issuer delegation) and changes nothing about D3's enforcement path.
- Per the MCP transport spec's DNS-rebinding guidance, `/mcp` checks `Host` and `Origin` on every
  request ([ADR-0117](0117-host-allowlist-and-cross-origin-checks.md)). The host allowlist is
  enforced by the router guard and again by rmcp's own `allowed_hosts` (ADR-0117 D1, D4). A present
  `Origin` must be same-origin or listed in `RESTACT_CORS_ALLOW_ORIGIN` ([ADR-0041]), or, under `*`,
  the request must be one that needed a preflight (ADR-0117 D3). Non-browser MCP clients send no
  `Origin`.

**D4 — the tool surface is coarse, stable, and derived from discovery — never per-route.**
`tools/list` returns a **fixed, small set**, identical for every caller and every
connection (the 2026-07-28 prohibition on per-connection tool lists makes anything else
non-conformant; the evaluation evidence above makes anything else unwise). v1 set,
mirroring the restact-mcp bridge's proven built-ins (`mcp/src/tools.rs`) by name
where a counterpart exists:

- **`invoke_verb`** — invoke any verb by its **concrete** route (`route`, `input`):
  function → GET, action → POST. Kind resolution is template-aware exactly as the bridge's
  `Catalog::kind_for_route`: the caller supplies the concrete instantiation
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
deploy-class tools (`deploy_verb`/`delete_verb`). Mutation in a well-formed REST:ACT
application flows through action verbs, which `invoke_verb` fully reaches under the
caller's own execute grants; the raw write and deploy planes are the sharpest capabilities
the host has, and the bridge itself exposes them behind client-side opt-out gates
(`RESTACT_MCP_ALLOW_DATA_WRITES`, `RESTACT_MCP_ALLOW_DEPLOY`, both default to allowed). The facet has no facet-level connection or request ceiling beyond the principal's
metering (D6.4), and an anonymous-open host gets the same posture as its HTTP plane
(operator-gated at the perimeter). A later version MAY add them behind a server-side opt-in; starting without them keeps the new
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

- Any remote MCP client can drive any REST:ACT server that advertises `mcp-facet`, with
  the same credential it would use for HTTP — no sidecar, no checkout, no build step.
- The host grows an optional dependency on rmcp 3.1.x behind the enable gate. Off by
  default, the facet contributes no listener behavior, no discovery token, and no attack
  surface.
- The tool surface is deliberately duller than the restact-mcp bridge's (no dynamic tools,
  no forge, no data writes in v1). The bridge remains the right vehicle for a *local*,
  trusted agent that wants those extras behind its own gates; the facet is the right
  vehicle for a *remote* caller. They are complements in v1, not substitutes — a later
  thinning of the bridge into a shim over the facet is possible but out of scope here.
- Statelessness forgoes MCP's session-resumption and server-push affordances; if a future
  consumer needs server-initiated flows (elicitation, subscriptions), that lands as a
  deliberate stateful extension, likely under a new token.
- The registry row for `mcp-facet` in `spec/registries/feature-tokens.md` is the normative token text.
- Conformance: the facet is optional, so the minimal-core conformance surface
  ([ADR-0015]) is untouched; a facet-enabled host gains facet-specific conformance
  obligations (D2/D3/D4/D6) testable over plain HTTP.

## Alternatives considered

- **A standalone MCP bridge sidecar** (a separate deployable terminating MCP and
  forwarding HTTP — the restact-mcp architecture, networked). Rejected: it duplicates the
  host's authentication reasoning in a second process (bearer pass-through or, worse, a
  bridge-held credential acting as confused deputy for many callers), adds a second port
  and TLS story to every deployment, and must poll or re-implement discovery. In-host, the
  identity chain, the discovery document, and the dispatch internals are simply *there*.
- **Evolving the restact-mcp stdio bridge into the remote server.** Rejected: restact-mcp is a
  client-side component by design — it holds *its* operator's credential and multi-host
  routing config in local env, and its write/deploy gates (`RESTACT_MCP_ALLOW_*`) are
  client-side policy, meaningful only when the bridge and its operator are the same trust
  domain. Networking it inverts that model into exactly the confused-deputy sidecar above.
  The bridge stays what it is; a later *thinning* of its transport internals onto the
  facet is noted as possible and deliberately unscheduled.
- **Dynamic per-route tools at the facet** (the bridge's catalog model). Rejected twice
  over: the 2026-07-28 revision prohibits per-connection tool lists, and per-*principal*
  route visibility would make any honest dynamic list per-connection in effect; and the
  evaluation evidence in Context shows the failure mode. The generic surface is the proven one.
- **Do nothing** (stdio bridge suffices). Rejected: stdio structurally cannot serve a
  remote MCP client, and the class of consumers that motivated this ask (hosted agent
  platforms, MCP connectors) only speak remote transports.
- **Stateful Streamable HTTP with session management.** Rejected for v1: buys resumability
  and server-push that no v1 flow uses (D7), at the cost of session state that fights the
  process-isolation execution model. Additive later if a consumer materializes.

[ADR-0015]: 0015-conformance-minimal-core.md
[ADR-0041]: 0041-cors-for-browser-clients.md
[ADR-0092]: 0092-path-scoped-sub-tokens.md
[ADR-0109]: 0109-delegated-tokens.md
