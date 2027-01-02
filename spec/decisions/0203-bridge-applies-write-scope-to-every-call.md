---
status: accepted
amends: [190]
summary: >-
  RESTACT_MCP_WRITE_SCOPE (none, or 1 to 16 path prefixes) makes the restact mcp bridge send Restact-Write-Scope
  where the host takes it, send reads on other routes without it, and refuse a request the host cannot bound. A host
  without invocation-write-scope is refused. The host then refuses entry into another owner's runs_as=owner frame.
---
# ADR-0203 — A write scope the `restact mcp` bridge applies to every call (restactd#2187)

**Status.** Accepted 2026-12-16. Approved by a maintainer, 2026-12-16 · **Date:** 2026-12-16 ·
**Amends:** ADR-0190 (adds a second, operator-chosen scope beside the `none` of D2, and its composition rule) ·
**Feature token:** none of its own; it reads `invocation-write-scope` (ADR-0187) · **Driven by:** restactd#2187 ·
**Relates to:** ADR-0187 (D1, D2, D7, D11, R2), ADR-0190, ADR-0175. No host, `wit/`, x-restact schema or draft change.

## Context

ADR-0190 scopes a call to `none` only for another principal's stateful action, and an operator who must run
`RESTACT_MCP_FOREIGN_ACTIONS=allow` gets no scope at all. That leaves a relay open. An application keeps its
harness-only writers as `runs_as=owner` verbs whose execute list admits an agent. Another principal, owning any object
on the host, deploys a relay verb with a `*:<verb>` call edge to such a writer and an execute list admitting the agent.
The model, acting as the agent through an `allow` bridge, invokes the relay, and the writer runs unless it asks
`invoker()` ([ADR-0241](0241-whose-code-may-speak-for-the-person-who-started-a-call.md)). Whatever else the relay does as the agent runs too. The host already refuses that composed
entry when the request carries a write scope (ADR-0187 R2: a scoped tree may not enter another owner's `runs_as=owner`
frame, at any depth). An `allow` bridge sends none. The host cannot supply the field, since it cannot tell that the
caller means to bound the call. The bridge holds the credential and sits in front of the model, so the operator can
choose the bound there.

## Decisions

### D1. The setting

`RESTACT_MCP_WRITE_SCOPE` is unset by default, and then nothing changes. When set it is `none` or a list of one to 16
object path prefixes, in the header's own syntax and under the host's per-member rules (ADR-0187 D1: an RFC 9651 list of
Strings with no parameters, each a client-addressable path, matched by segment boundary). It is parsed at startup: an
empty value, a malformed list, no members or more than 16, an invalid prefix, or `none` mixed with prefixes exits 2 with
a message naming the variable. The bridge sends the value in one canonical serialisation. One scope applies to every
host a multi-host bridge serves, on both transports. It is read once, not per call, and the model cannot choose or widen it.

### D2. Three classes of request

One table in the bridge assigns every built-in tool to a class, and a test fails when a tool has none, so a new one must
be classified. A discovered verb's tool is Send. The resource handlers use the same classes: a resource read of an
object or invocation path is Send; a `:verb/<property>` read and `resources/list` (`GET /act`) are Plain. The client
core refuses any request that is neither scoped nor marked a plain read.

A resource uri is model-chosen text. One whose path holds a dot segment, a backslash or a control character is refused
before anything is sent, and the class of a resource read is decided on the path as it will be sent (after URL
normalisation and one percent-decode), defaulting to Send. Classifying the raw text let a dot segment move the request
onto an invocation route unscoped.

- **Send.** A request on a route the host reads the field on (ADR-0187 D2): a verb invocation, including the request that
  starts a `respond-async` call, and a request on an object's data, a blob or an object facet. These carry the scope.
- **Plain.** A safe read on a route that takes no scope: verb reads and history, schedule and subscription lists,
  operation polls and reads, listings, discovery and the route probe. The host answers `400` to the field on such a
  route (ADR-0187 D2: refused, not ignored), so it is left off. A safe read cannot write, and an async call keeps the scope
  it started under (D7), so a poll needs none.
- **Refuse.** An unsafe request on a route the host cannot bound: deploy, rollback, delete and the `:verb` management
  writes, schedule and subscription create and delete, operation cancel. The bridge refuses it with nothing sent, the
  error naming the variable and saying the host cannot bound that request. The host takes no scope on those routes and
  refuses the field with `400` rather than accept a bound it has no rule for (ADR-0187 D2), so the request would change
  state outside the scope; the bridge refuses it instead of sending it unbounded. A deploy can also register a lifecycle
  hook, which runs under its registrant (ADR-0187 D11), and a schedule or subscription fires later with no request and so
  no request scope.

Exempt by design, because they are reads the bridge makes for itself or handle a credential and write no object: its
discovery reads, its `OPTIONS` route probe, its OpenAPI fetches, and the grant-token exchange
(`POST /act/tokens/exchange`, which the host takes no scope on).

### D3. A host without the feature is refused

When the addressed host's fresh discovery does not advertise `invocation-write-scope`, every tool call and every resource request
(`resources/read`, `resources/list`) to it is refused, plain reads included, except `host_features`, the bridge's local tool that only reads discovery, naming the variable and the feature. Nothing is sent beyond discovery. A host that ignores the
field would give the operator a bound that does not exist (ADR-0187 D9: a client gates on the token), so the bridge fails
closed, as ADR-0190 does for a foreign action on such a host.

### D4. Composition with `RESTACT_MCP_FOREIGN_ACTIONS`

The narrower scope wins. A call ADR-0190 sends with `none` still goes with `none`; a call it refuses is still refused;
every other call (the caller's own actions, every call under `allow`, anonymous runs) goes with the configured scope.
A configured `none` is `none` everywhere. The ADR-0190 gate keeps its own rules (a function or an anonymous call is not
gated by it); the configured scope applies to those as well, since an anonymous call is bounded by the operator's choice,
not by ownership. A function is no exception to the host's refusal in D5 (ADR-0187, "R2 applies to functions").

### D5. What the scope buys

The bridge only supplies the field. The property is the host's: under a scope the host refuses a write outside it and any
entry into another owner's `runs_as=owner` frame, at any depth (ADR-0187 D3, R2), which closes the relay of the Context.
The writer is not run and nothing is written. The host's own refusals reach the MCP client unchanged, with the host's
status and code. On every call that sent a scope the bridge checks the host's `Restact-Write-Scope` echo (ADR-0187 D9)
and, when it does not match what was sent, adds the warning ADR-0190 uses for a missing `none` echo;
there is one mechanism. It is a warning, not a refusal, because the write has already committed. The defence is the
discovery gate of D3.

A function is bound too: the host refuses entry into another owner's `runs_as=owner` frame in a scoped tree whether the
verb is a function or an action (ADR-0187, "R2 applies to functions"), so under the variable a `GET` of another owner's
owner-run function answers `403 forbidden`. An operator who relies on such functions leaves the variable unset.

## Alternatives considered

- **Send the field on every route and pass the host's `400` through.** Every plain read and every listing would fail on
  a host that is working, and a tool such as deploy would fail only after the call was made. Refusing locally says why.
- **Walk call graphs client-side to find the relay.** The bridge cannot see another owner's call edges reliably, a graph
  changes between the read and the call (ADR-0190's race), and the host already decides at the entry.
- **A scope chosen per call by the model.** The bound would be the model's to widen; ADR-0190 rejected the same.
- **Ignore the variable on a host without the feature.** A silent unbounded call under a configured bound.

## Consequences

- Under a scope a `GET` of another owner's `runs_as=owner` function is refused `403` by the host (D5).
- Under a scope the bridge cannot deploy, delete or roll back a verb, change a verb's policy or properties, or create or
  delete a schedule or subscription. An operator who needs those runs a second bridge without the variable.
- The bridge cannot start an async call; it only polls one, and a poll is plain (D2).
- A `none` scope makes the bridge read-only for data and verbs. A prefix list lets the data tools write there only.
- An operator who sets the variable on a host that predates `invocation-write-scope` finds every tool refused until the
  host is upgraded or the variable removed.

## Channel reach

- **The `restact mcp` bridge:** the whole change, both transports and every configured host.
- **HTTP API and host:** unchanged; the field and its refusals are ADR-0187's.
- **The `/mcp` facet:** unaffected; its harness sets the header itself (ADR-0187 R6).
- **`restact` CLI:** unaffected; its `--write-scope` flag already sets the field per command.
- **`plugins/` skills and cheat-sheets:** `restact-client`'s README and the `restact-data-plane` skill describe the variable.

## Residual risk

- A lifecycle hook fired by a write inside the scope runs under its registrant, not the caller, and is not bound
  (ADR-0187 D11).
- The scope bounds writes, not reads, and not what a verb returns or sends through a connector the caller owns
  (ADR-0187 D12, D4a).
- Inside a prefix there is no bound; the operator's choice of prefixes is the policy.
- The classification table is only as current as its test: a route the bridge adds without a class fails the build, not
  the call.

## References

restactd#2187, restactd#1844; ADR-0175, ADR-0187, ADR-0190; `cli/docs/mcp/DESIGN.md` (the bridge's design record).
