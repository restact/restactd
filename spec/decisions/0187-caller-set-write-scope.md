---
status: accepted
summary: >-
  A caller may send Restact-Write-Scope, a list of object path prefixes, on a request that can run a verb. Every
  write made as that caller anywhere in the invocation tree must fall inside a prefix or is refused 403. It is
  deny-only, rides on the frame beside the invoker, and is advertised as invocation-write-scope. Reads are not scoped.
---
# ADR-0187 — A caller-set write scope for one invocation (feature `invocation-write-scope`)

Amended by [ADR-0211](0211-mcp-facet-six-tools.md): at `/mcp` the field is read on a call of `call_function` or `call_action`, which replace `invoke_verb` (amended 2026-12-21).

**Status.** Accepted 2026-11-29 by Nathan Byrd (maintainer), who also chose R1 to R6; see "Rulings". Amended
2026-11-29 to match the normative text (restact/restact#227): D1, D2, D4a, D9 and R1. Implemented
in restactd#1847 (see "Decided in the implementation"); the registry row flip is pending · **Feature token:**
`invocation-write-scope` (new) · **Relates to:** ADR-0008, ADR-0033, ADR-0044, ADR-0084, ADR-0092, ADR-0109,
ADR-0118, restactd#312, restactd#390. No `wit/` change.

## Context

A verb runs as its caller (ADR-0008). A `set-at` is authorized as a data-plane write by that caller would be
(ADR-0033), so a verb is never a confused deputy: it cannot write where its caller could not. A two-user check on
2026-11-29 against `main` (5241d9bbc) confirmed it. User B deployed `examples/obj-probe-sdk` as a public action and
user A invoked it with a path of A's choosing:

| Target | A's own authority | Through B's verb |
|---|---|---|
| A's object | read, write | 200 |
| B's object, default policy | read | 403 `forbidden` |
| B's private object | none | 404 `not-found` |
| B's object with `write: [public]` | write | 200 |
| `$policy` on A's object | owner | 403, reserved name |
| a path that held nothing | may create | 200, object created and owned by A |

The decision is `set_at_value` (`host/src/wasm_exec.rs`) into `object_set_at_mode` and `check_object_write`
(`host/src/wasm_exec/data.rs`), the core a data-plane `PUT` uses.

So the rule holds, and it is also the whole bound. Nothing a verb declares limits which paths it touches: the call
graph bounds composition only. One call to another principal's action lets that code change every data property the
caller may write, on any path, and create objects the caller then owns. It cannot change `$policy` or an owner,
deploy code or mint a credential.

The caller has no way to narrow that for one call:

- A path-scoped sub-token is read-only and runs no verb at all (ADR-0092 D4).
- A grant to oneself is refused, and a grant carries no path list (ADR-0109 D1; restactd#312 is not built).
- A read-only grant refuses every action. A write grant reaches everything the subject can.

The caller cannot always see that the code is another principal's. An object's owner may shadow an inherited verb
on their own object, and a visitor then runs the owner's code with the visitor's authority (ADR-0118 D9). An agent
on the MCP facet or the bridge holds a full bearer and reads verb descriptions other principals wrote.

**Why a scope has not been built before.** ADR-0092 first gated sub-tokens at the top-level handler. That leaked
through every path the handler does not see: guest bindings, composed frames, `runs_as=owner` frames. It was
fixed by taking verbs away from sub-tokens. `sub_scope` is not read anywhere in `wasm_exec.rs` today. ADR-0109 D4
recorded the second lesson: a bound stored on `Principal` is dropped silently when a switch or a hook builds a
fresh principal, so the delegation record rides on the frame instead.

## Decisions

- **D1. The field.** A request may carry the header `Restact-Write-Scope`: a list of object paths, each a prefix
  matched by segment boundary as ADR-0092 D4 matches (`ws/1` admits `ws/1` and `ws/1/a`, not `ws/10`). The
  wire syntax is a Structured Fields List (RFC 9651) of one to 16 Strings with no parameters (R1). The single
  Token `none`, with no parameters, admits no write: RFC 9651 sends an empty List by omitting the field, so an
  empty list could not be told from no scope. The limit of 16 is fixed by the protocol, not chosen by a host,
  and discovery carries no member for it. A value that does not parse, an empty value, a member that is not a
  client-addressable path, or more than 16 members is refused `400` `invalid-input` before anything runs: a
  scope is never partly applied.
- **D2. Where it is read.** On every request that can run a verb with the caller's authority: a verb invocation,
  and a request on an object's data (it may dispatch an accessor verb, and its own write is bounded the same
  way). On any other route, a verb-property route included, the header is refused `400` rather than ignored, so a
  client never believes a request was scoped when the route has no rule for it. An advertised extension may name
  further requests of its own that read the field, and the rule then applies to them unchanged. The MCP facet
  does so for a `tools/call` of `invoke_verb` (R6), and refuses the field on a call of any other tool with a tool
  error carrying a `400` `invalid-input` problem.
- **D3. What it bounds.** Every write made with the scoping caller's authority, whichever frame makes it:
  `set`, `set-at`, `set-at-if`, `remove`, `remove-at`, `set-bytes`, `set-bytes-at`, `set-subject` and
  `set-subject-at`; the creation of an object; a `set` of a `shared`-scoped property, whose target is the
  object that declares it; `event.publish`, whose target is the topic; and the request's own data-plane write.
  A target outside every prefix is refused.
- **D4. It is keyed to the caller's subject, not to a frame.** The scope records the subject of the request's
  principal. A frame is bound when its principal has that subject. A composed frame is therefore bound, and so is
  a `runs_as=owner` frame whose owner is the caller: without this, another principal's verb could compose the
  caller's own elevated verb with a path of its choosing and write outside the scope, the escape ADR-0092 D4
  names. A frame that runs with a different owner's authority is not the caller's write and is not bound by this
  rule. A scoped tree may not enter such a frame at all: the switch is refused (R2).
- **D4a. Connectors.** In a scoped tree a typed connector call (`llm.complete`, and a `webhook` call) is refused
  `forbidden` unless the connector's stored `$owner` is the scoping caller (R4), before anything is sent. The
  check reads only the connector record the call already reads.
- **D5. Deny-only.** The scope turns an allow into a deny and never the reverse. Every existing check still runs.
  Under a delegated token the scope and the grant's bounds both apply.
- **D6. Where it is decided.** At the step that depends on nothing stored, beside the reserved-path refusal in
  `write_stateless_refusal`, so the answer is the same whether or not an object exists and a caller who may not
  read learns nothing. That function already serves `set-at`, `set-at-if`, the atomic foreign buffer and its
  commit. The bound-object `set`, the blob writes and `publish` call the same helper. No site decides on its own.
- **D7. The carrier.** One host-computed value per tree, set at the root from the request and threaded unchanged
  through every frame, beside `invoker` (ADR-0084) and `actor` (ADR-0109). It is never a field of `Principal`.
  The isolation worker's wire format carries it, and the worker applies the same helper. An asynchronous
  operation keeps the scope it started with.
- **D8. The refusal.** The guest sees `forbidden`, with one fixed message that names no stored value. No new WIT
  error case. The edge answers `forbidden`, with no distinct `restact_code` (R3).
- **D9. The server says it applied the scope.** Every response to a scoped request other than the `400` of D1
  and D2 carries `Restact-Write-Scope` with the scope as applied, and no other response carries it. A server
  without the token ignores the request header, so a client MUST gate on `invocation-write-scope` in discovery
  and SHOULD treat a response without the header as unscoped. A response that carries the field and may be
  stored by a cache lists `Restact-Write-Scope` in `Vary`. A result replayed for an `Idempotency-Key` carries
  the scope the original request ran under.
- **D10. Functions.** A function cannot write. The header is accepted and echoed and changes nothing.
- **D11. Hooks.** A lifecycle hook fired by a write inside the scope runs under its registrant's authority, not the
  caller's, and is not bound. This is stated, not solved (Residual risk).
- **D12. Not scoped: reads.** `get-at`, `query`, `shape-at` and `get-bytes-at` are untouched. Value inheritance,
  verb resolution and policy anchors read ancestors on the caller's behalf and each needs its own rule. A read
  scope is a later ADR; the header name is reserved for writes only.

## Rulings

- **R1. Syntax.** A Structured Fields list of strings (RFC 9651) is the candidate. The alternative is a
  comma-separated list of percent-encoded paths, as a URL carries them. Also the bound on members (candidate: 16).
  **Chosen 2026-11-29 (Nathan Byrd):** the Structured Fields list, at most 16 members. The normative text
  (restact/restact#227) adds the token `none` for "no writes" and makes 16 a fixed limit (D1).
- **R2. Frames under another owner's authority.** A scoped tree that enters a `runs_as=owner` verb owned by
  someone other than the caller hands that owner's code the caller's input, and that code writes wherever its
  owner may. That is how readable data would leave: the caller's reads are unscoped (D12). Two options.
  (a) Refuse the switch in a scoped tree. Closes the path; breaks any verb that needs an elevated helper, and
  the caller must drop the scope to use it. (b) Allow it. Keeps such verbs working; the scope then protects
  what the caller's data becomes, not where it goes. Candidate: (a), because relaxing later is additive and
  tightening is not. **Chosen 2026-11-29 (Nathan Byrd):** (a).
- **R3. A distinct code.** `delegation-bound` exists so an agent can tell "the grant forbids this" from "the
  user may not". The same argument applies here. It costs a registry row and the propagation record ADR-0109 D5
  built for a guest that forges the code. Candidate: reuse `forbidden` and rely on D9's response header.
  **Chosen 2026-11-29 (Nathan Byrd):** reuse `forbidden`.
- **R4. Connectors.** Whether a typed connector call such as `llm.complete` is refused in a scoped tree. It
  sends the caller's data out. ADR-0094's raw outbound call is embedder-facing and no verb can make it, so only
  the typed interfaces of ADR-0095 are in question. There the call is authorized as the runs-as-caller principal
  against the connector's own `$policy.read` (ADR-0095 D1, D2), the destination and credential are the
  connector owner's, and the spend lands on a budget that owner holds (D2, D6). A stranger can therefore own a
  connector, grant it to everyone, and receive whatever a verb sends through it. The rule
  matches R2 (a): in a scoped tree a connector call is refused unless the connector's stored `$owner` is the
  caller. **Chosen 2026-11-29 (Nathan Byrd):** refuse in that case (D4a).
- **R5. Which draft.** The rule touches invocation (core), object writes (Objects) and publish (Events).
  **Chosen 2026-11-29 (Nathan Byrd):** the header, the token and the tree rule in the core draft beside the
  invocation rules, since a server with no objects can still run a scoped tree; one sentence each in Objects
  and Events naming the writes it bounds.
- **R6. The MCP facet.** The facet's tool schemas are fixed, so the scope cannot be a tool argument. A header on
  the `POST` to `/mcp` is set by the harness, not by the model, which is the property wanted. The MCP draft
  needs one sentence saying the facet honours it. **Chosen 2026-11-29 (Nathan Byrd):** the facet honours the header.

## Decided in the implementation

Recorded 2026-11-30 from restactd#1847. Each item settles a point D1 to D12 and R1 to R6 left open or read two ways.

- **No off switch.** There is no `RESTACT_WRITE_SCOPE` variable: the token is advertised whenever the host runs, so a
  client that sees it can rely on it.
- **R2 applies to functions.** The core text says a function writes nothing, so the field changes nothing for one, and
  also that a scoped tree must not enter a frame that runs with another principal's authority. The second wins: a scoped
  call of another owner's `runs_as=owner` function is `403 forbidden`. Relaxing it later is additive.
- **`/mcp` messages.** The literal reading holds: any message other than a `tools/call` that carries the field (an
  `initialize`, a notification, a list, a ping, a batch, a `GET` or `DELETE`) is HTTP `400 invalid-input`, and so is a
  `tools/call` with no `id`. A `tools/call` of an unknown tool, or of any tool but `invoke_verb`, is a `400` tool error.
- **Members.** A member is percent-decoded once and must then be concrete: no `:`, `*`, `{` or `}`, and no empty,
  `.`, `..` or `@` segment. The parser is hand-written for the one SF subset the field uses (no new dependency).
- **The request's own data-plane write** (`PUT`, `PATCH`, `DELETE`) is refused from the path alone, after
  authentication and before accessor dispatch, so an accessor verb never runs for it.
- **"Applied" begins at dispatch.** A response echoes the scope once the route that reads the field has started, so a
  `504` built after dispatch echoes it; a `408`, or any refusal before dispatch (the Host guard, a malformed field,
  the in-flight cap), carries no echo because nothing was applied.
- **Order of refusals.** `set-bytes` and `set-bytes-at` answer `403` before `413` or `415`; `event.publish` checks the
  scope before it validates the topic.
- **Anonymous root.** A scoped anonymous request is bound: the frames under it, which have no subject, are bounded like
  any other. It admits no owner for the `runs_as` switch or a connector call, since an anonymous caller owns nothing.
- **Idempotency records.** A scoped result is stored in a wrapper (`ENVELOPE_SCOPED = 4`) that names its scope; a
  replay answers with the original's scope, or none, whatever the replaying request sent. An older record reads as
  unscoped. A node of an older version in a mixed PostgreSQL cluster does not know the wrapper and answers `500` to a
  replay of a scoped record: safe, nothing re-runs.
- **Worker wire.** The worker re-parses the scope's canonical text. Text it cannot parse is an `internal` `500` and the
  verb never runs.
- **Connectors.** Under `RESTACT_ISOLATION=process` `llm` is refused for every caller (ADR-0095 D7), and that refusal
  comes before the scope gate, so the "owner may call" half is testable in process only. The webhook connector does not
  exist in the host yet; a future one must call the same owner gate as `llm`. The per-tree `llm_calls` counter counts a
  scope-refused attempt, since it caps attempts.

## Alternatives considered

- **A scope on the credential** (a write-capable sub-token, or restactd#312's prefix list on a grant). It needs
  the same threading and a mint round trip for every call. A grant also cannot name its own subject as actor. The
  carrier in D7 is what restactd#312 would reuse.
- **A scope the verb declares at deploy.** It can only be opt-in: making "the bound object only" the default would
  change every deployed verb. A declared reach tells a caller what to expect and is worth having; it does not let
  a caller bound a verb that declared nothing.
- **Checking at the request handler.** ADR-0092's first design, and the reason for D6 and D7.
- **A field on `Principal`.** Dropped at every switch (ADR-0109 D4).
- **A request body or query member.** The body is the verb's input and the query string is `?input=`; a header
  keeps the scope out of anything a verb reads.

## Consequences

- A caller can invoke another principal's action and bound what it changes. With no header, nothing changes: no
  deployed verb and no client is affected.
- Every write site in the host gains one call. The list in D3 is the audit list, and the conformance suite holds
  one cell per entry so a new write function cannot be added without one.
- restact-js needs the same rule to advertise the token.
- The bridge can send the header for a verb the caller does not own. That needs discovery to say which verbs
  those are, which is a separate change.

## Channel reach

- HTTP: a request header, a response header, a new `403` cause and a new `400` cause.
- `/mcp`: the same header (R6).
- `restact` and the `restact mcp` bridge: an option to set it; the bridge's default is a separate decision.
- Discovery: the token only. The member limit is fixed (D1), so `serviceConfig` has no member for it.

## Residual risk

- **Reads leave.** A verb in a scoped tree can still write what the caller may read into any place inside the
  scope that someone else can read, so the caller's choice of prefixes matters. With the switch of R2 and the
  connector call of R4 refused, what remains beyond that is a covert channel.
- **Inside the scope there is no bound.** A verb may overwrite or remove everything in a prefix the caller named.
- **Cost.** The verb still spends the caller's compute, and objects it creates inside the scope count against the
  caller's quota.
- **Hooks** (D11). A hook the caller registered, fired by a write in the tree, runs as the caller outside the
  scope. It is the caller's own code.
- **Shadowing** (ADR-0118 D9) is bounded by the scope like any other verb but is not made visible by it;
  restactd#390 stays the answer.
- **A missed site.** A write function added later without the helper is unscoped. The per-function conformance
  cells are the guard.

## Implementation plan

Each step starts with failing tests.

1. Conformance cells: the six rows above with a scope set; one cell per write function in D3; the `400` cells of
   D1 and D2; the same-owner switch and the refused switch of D4; the connector cells of D4a; both executor backends and the atomic level.
2. Parse and carry: the header, the frame value, the worker wire format, the response header.
3. Enforce: the helper, and its call sites.
4. Discovery, the registry row, the x-restact schema.
5. `/mcp`, the `restact` option, the bridge.
6. restact-js.

## References

`host/src/wasm_exec.rs` (`HostState`'s `principal`, `invoker`, `actor`; `set_at_value`; `publish`; the switch in
`invoke_core`), `host/src/wasm_exec/data.rs` (`write_stateless_refusal`, `check_object_write`, `object_set_at_mode`),
`host/src/delegation.rs`, `host/src/sub_tokens.rs`, `examples/obj-probe-sdk`. Objects draft, "Object Data Access";
core draft, "Execution identity".
