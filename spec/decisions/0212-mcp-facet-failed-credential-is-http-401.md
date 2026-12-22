---
status: accepted
amends: [93, 100, 188]
summary: >-
  Every POST to the MCP facet is authenticated once, in a layer before the MCP service reads the message. A
  credential that fails verification gets the chain's own HTTP response, a 401 with WWW-Authenticate, never a tool
  error; a refusal by policy stays a tool error. The verified identity reaches the tool in the request's extensions.
---
# ADR-0212 — A credential that fails verification at `/mcp` is an HTTP `401` (restactd#2254)

**Status.** Accepted 2026-12-22. The two rules come from the ruling on restact/restact#306 (Nathan Byrd, maintainer,
2026-12-17, with an addendum of 2026-12-18) and are the text of the MCP facet draft (`draft-byrd-restact-mcp-00`,
"Requests" and "Parity"). Christopher Byrd (maintainer) approved the amendments to ADR-0093, ADR-0188 and ADR-0100
listed here on 2026-12-22. · **Date:** 2026-12-22 · **Amends:** ADR-0093 (D3: every `POST /mcp` is authenticated before its message
is read; D6 item 3: a refusal of the `/mcp` request itself is an HTTP response, not a tool error), ADR-0188 (D1: the
mount no longer carries recognition; D2: authentication is per request, not per tool call; D8: `restact.auth` is a
child of `http.server`; D11 item 3: a revoked grant is an HTTP `401` only), ADR-0100 (D4: the same change to the
parent of `restact.auth`) · **Feature token:** none; `mcp-facet` and `mcp-delegated-tokens` are unchanged · **Driven
by:** restactd#2254 · No `wit/`, x-restact schema or registry change.

## Context

The facet authenticated inside each tool call, so a bad or expired token came back as a tool error in an HTTP `200`.
An MCP client renews its credential when it sees an HTTP `401`. A tool error goes to the model instead, which can do
nothing about it. By the time a tool runs the status may no longer be open to change: over an event stream the
response head has already been sent.

The draft now requires the HTTP `401`, and keeps the other kind of `401`, the one a policy gives an anonymous
caller, as a tool error. It also requires one text item beside structured content: the response's bytes on success,
a JSON serialization of the problem object on a refusal.

ADR-0093 D3 already said that every `POST /mcp` is authenticated. Only `tools/call` was.

## Decisions

**D1. One layer on the facet's router.** A middleware on the facet's own sub-router, outside the strict-JSON and 4
MiB check, runs the ordinary identity chain once for each `POST`, through `authenticate_in_span`. When the chain
refuses, its response is the response. When it succeeds, the principal and the delegation go into the request's
extensions as one type private to the facet, replacing any value already there. The MCP library hands each message
the head of its own request, extensions included, and the tool reads the identity from there, as it already reads
the request deadline and the write-scope echo slot.

A tool that finds no identity answers an internal error. It neither treats the caller as anonymous nor authenticates
again. The identity belongs to one request: nothing is kept by connection, session or token.

The layer runs in the request's own task, where the router's delegation recognition is visible, so the facet no
longer receives that flag when it is mounted.

**D2. Every `POST`, whatever it carries.** `initialize`, `tools/list`, `ping` and notifications are checked like
`tools/call`, so a client with a dead credential learns it while connecting. A request without a credential is
anonymous and passes. A path-scoped sub-token verifies, so it passes the layer and is refused by `tools/call` with a
`403` tool error, as before. `GET` and `DELETE` are not authenticated and answer `405`.

**D3. The order.** The `Host` and `Origin` checks and the body budget's refusals on a declared length come first, as
on every route. Then the credential. Then the 4 MiB limit, strict JSON, the placement of `Restact-Write-Scope`, the
MCP library's own checks, and the tool. A request with both a bad credential and a malformed `Restact-Write-Scope`
gets the HTTP `401`, and its response has no `Restact-Write-Scope` field, because the server did not read it.

**D4. Every refusal of the chain is returned as it is.** Each `401` the chain can return is "a credential that fails
verification":

- a token that is malformed, badly signed, expired, without `exp` or valid for too long, for the wrong issuer or
  audience, or of a kind the host has no key for;
- a reserved or otherwise refused subject, from the trusted header or a token;
- a delegated token that the host does not recognise, that lacks a claim, or whose grant is missing, revoked,
  expired or for another pair;
- a delegated token sent beside a trusted identity header.

The chain's `503` (the identity provider's keys or the grant store cannot be read now) and its `500` (a task failed)
leave as HTTP responses too. They say that the server could not decide. The chain returns no `403`.

What policy or a tool refuses stays a tool error: the `401` of an anonymous caller, the sub-token's `403`, and the
`403` `delegation-bound` of an action under a read-only grant.

**D5. `WWW-Authenticate: Bearer`, as on `/act`.** The facet adds no parameter and names no OAuth metadata. ADR-0093
D3 leaves that for later.

**D6. Spans.** `restact.auth` is a child of `http.server` and has ended when `restact.mcp.call_tool` starts beside
it. The subject, the actor and the grant id reach the request's root span and its log records as before. There is
one `restact.auth` span for each `POST`. As on `/act`, a refused credential writes no access line; the
`restact.auth.decisions` metric counts it.

**D7. The text item needs no change here.** Every result with structured content already has it. On success it is
the response's bytes; on a refusal it is a serialization equal to the structured content. Two successes have no HTTP
response to compare bytes with: `list_verbs`, whose value is the discovery document's `verbs` array in an object,
and a `list_objects` prefix that does not end in `/`, which `GET /act` refuses. Their text is equal as a JSON value.
An HTTP-shaped verb's response keeps the form ADR-0161 D15 gives it.

**D8. The `restact mcp` bridge is outside both rules,** also when it listens over HTTP. It advertises no feature
token, is not under a server's base URL and verifies no credential: it forwards the client's token to the host a
tool call goes to, and one of several hosts refusing it says nothing about the `/mcp` request.

## Alternatives considered

- **Authenticate in the layer and again in the tool.** Rejected: two verifications and two grant reads, and a revoke
  between them gives the tool error back.
- **Use the body budget's classifier (ADR-0170) as the check.** Rejected: it does not see a revoked grant.
- **Keep the check in the tool and replace the response on its way out.** Rejected: it works only while the library
  buffers a JSON response; over an event stream the head is gone.
- **Check after the body is read.** Rejected: this is closer to `/act`, but a bad credential would cost a buffer and
  a parse, and a malformed body would hide the `401`.
- **`tools/call` only.** Rejected: allowed by the draft, but a client would connect with a dead credential and learn
  it at the first tool call, and the check would have to wait for the parsed body.
- **`GET` and `DELETE` too.** Rejected: their `405` says nothing about the caller.
- **Return only the `401`s as HTTP and keep the `503` and `500` as tool errors.** Rejected: it differs from `/act`,
  and the draft names `503` among the refusals of the request itself.
- **Add `error="invalid_token"`.** Rejected here: it would have to come to every route at once to keep the facet
  equal to `/act`.
- **Turn a host's `401` into an HTTP `401` at the listening bridge.** Rejected: the bridge learns of it inside the
  tool call, and with several hosts it would be wrong.

## Consequences

- An MCP client that renews on an HTTP `401` now can. A client that looked for the `401` in a tool result must read
  the HTTP status instead.
- A client that sends a token the host cannot verify can no longer connect. That includes any bearer token sent to a
  host with no authentication configured, which `/act` refuses in the same way.
- `initialize`, `tools/list` and notifications cost a verification, and a grant read for a delegated token, and can
  answer `503`. The authentication metric and the number of `restact.auth` spans rise accordingly.
- A bad credential costs the host less: its body is neither buffered nor parsed.
- Conformance gains `AUTHZ/MCP-BADTOKEN-401`, `AUTHZ/MCP-ANON-TOOL-ERROR` and `OPT/MCP-RESULT-TEXT`, and
  `AUTHZ/DELEG-MCP-REVOKE` accepts only an HTTP `401`. None of them checks what a server does with a bad credential
  on `initialize` or `tools/list`, which the draft leaves open.
- Both executor backends and all stores behave the same: the layer runs in the server process, before an executor is
  chosen.

## Channel reach

The host's MCP facet only. HTTP routes, discovery, `/openapi.json`, the `restact` command line and the `restact mcp`
bridge do not change. The plugin cheat-sheets that describe `/mcp` and the `401` change text. There is no new
switch: with `RESTACT_MCP` off there is no route and no layer.

## Residual risk

- **The decision is made when the request head arrives.** A client that sends its body slowly acts on a decision as
  old as the body deadline allows (`RESTACT_REQUEST_TIMEOUT_MS`, 60 s by default), so a grant revoked in that time
  still completes the request. ADR-0109 already lets a request in flight complete. On `/act` the body is read first,
  so the window there is shorter.
- **A client can miss the `401` when its body is large.** The refusal comes before the body is read, and the connection
  is then closed without draining it (ADR-0165 D11). A client that sends its whole body before it reads can get a
  connection error instead. Measured over loopback: Python's `http.client` got every `401` with bodies up to 60 KB
  and none from 200 KB; Node's `fetch` missed one in 60 over 200 KB to 3 MB. `initialize` is small, so a client that
  connects with a dead credential still sees the `401`.
- **A client that only knows OAuth discovery cannot renew by itself,** because the host publishes no
  protected-resource metadata.
- **Uploaded code cannot use this answer.** The `401` is decided before any verb runs, and a verb's own `401` stays
  a tool error, so a verb cannot make a client drop or renew its credential. No header sets the identity extension,
  and the principal is the one `/act` would use, so no caller gains authority.
- **A token that expires at a client of the listening bridge** still reaches the model as a tool error.

## References

- `draft-byrd-restact-mcp-00`, "Requests" and "Parity"; restact/restact#306 (ruling and addendum)
- ADR-0093 (the facet), ADR-0188 (delegated tokens at the facet), ADR-0211 (the six tools)
- ADR-0100 (spans), ADR-0109 (delegation), ADR-0117 (`Host` and `Origin`), ADR-0161 (HTTP-shaped verbs), ADR-0165
  and ADR-0170 (body budget and anonymous shares), ADR-0187 (write scope)
- RFC 9110, sections 11.6.1 and 15.5.2
