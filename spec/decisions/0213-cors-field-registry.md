---
status: accepted
amends: [41, 117, 170, 194]
summary: >-
  The CORS allow and expose lists are one table of the REST:ACT CORS Header Fields registry rows, each listed
  while discovery advertises its feature, Allow included. The CORS layer sits outside the request-deadline and
  slot layers, so their refusals carry the fields. A preflight with a permitted Host takes no slot; one the Host
  guard refuses gets that guard's answer.
---
# ADR-0213 — CORS lists come from the header field registry (restactd#2236)

**Status.** Accepted 2026-12-21. Chris Byrd ruled on 2026-12-21 that CORS exposes `Allow`, to match the
specification, and that a preflight with an unrecognized `Host` gets `403` (D6). **Amends:** ADR-0041 (the method and
header lists), ADR-0117 D5 (the stack order, and which preflights the CORS layer answers), ADR-0170 D6 (the preflight
branch of the slot step) and ADR-0194 D7 (`Allow`). **Feature token:** none. **Driven by:** restactd#2236. No `wit/`,
x-restact schema, draft or registry change.

## Context

The draft's "Cross-origin scripts" section asks a server that lets another origin's script call it to allow and expose
the fields of the CORS Header Fields registry. restactd kept two hand-written lists that had fallen behind it, so a
page could not read `Retry-After`, `Link`, `Allow` or `WWW-Authenticate`, `HEAD` was not an allowed method, and the
slot `429`, the request-deadline `504` and a `408` sent after that deadline had also passed reached a page as a
network error.

## Decisions

- **D1. One table.** `CORS_FIELDS` in `host/src/server/middleware.rs` holds each field, which list it is in and the
  feature it binds under, and names the registry as its source. Both lists are built from it. `Restact-Warning` is this
  host's own field, which the registry lets a server add. It also lets this host add `Mcp-Method` and `Mcp-Name`,
  under `mcp-facet`: MCP revision `2026-07-28` requires them, and a browser client cannot send them unless the
  preflight allows them.
- **D2. A bound row follows discovery.** The layer takes the set `discovery::advertised_features` returns, the one
  `service.features` is rendered from. The tokens the rows name are fixed by boot configuration, so the set is read
  once. `Content-Disposition` is the exception, listed on every host: the registry binds it to `verb-http-handler`, but
  this host sends it on script-capable blobs and verb output without that feature, and a server may expose further
  fields. No other bound row has a field the host sends or reads with its feature off.
- **D3. `Allow` is exposed.** It is a registry row that every host binds. Discovery already tells any caller the same
  methods.
- **D4. The CORS layer is outside the deadline and slot layers,** and still inside the unread-body and write-scope echo
  layers. A preflight the layer answers never reaches the slot step, so the step no longer special-cases `OPTIONS`, and the `408`
  no longer copies the fields onto itself.
- **D5. Only a preflight is answered by CORS.** tower-http treats every `OPTIONS` as one, which left discovery's
  `Allow` answer unreachable with CORS on. An `OPTIONS` without `Origin` and `Access-Control-Request-Method` crosses the
  layer under a marker and reaches the router unchanged.
- **D6. A preflight the `Host` guard refuses is not answered by CORS.** The draft has a server refuse a preflight whose
  `Host` it does not recognize. `host_guard` and the CORS stack call one decision, `HostAllowlist::refusal`; a refused
  preflight crosses the layer under D5's marker and gets the guard's `403`, or `400` for a malformed or repeated
  `Host`. `/healthz`, `/readyz` and a `*` list are exempt, as for any request.

## Alternatives considered

- **Keep two lists and add the missing names.** The next registry row would be missed the same way.
- **Copy the fields onto each refusal that is produced outside the layer.** One copy per refusal path, and the next
  path forgets it.
- **A hand-written CORS layer.** More code to hold the origin rules of ADR-0092 and ADR-0117 than the request mapping
  of D5.

## Consequences

- A preflight the layer answers takes no request slot and is not under the request deadline. It does no work past the
  `Host` and origin checks and a header write. The connection cap and the header read deadline of ADR-0166 still bound
  it.
- Under a configured origin list, a `GET` or `HEAD` with `Origin: null` has the sub-token in its `Authorization` field
  verified by the CORS layer (ADR-0092 D6), one HMAC that now runs before the slot step. The step already verifies
  tokens there to classify the caller (ADR-0170 D6). Its preflight verifies nothing.
- An `Origin: null` request is admitted by its credential, not by its origin, so "every response to an admitted origin"
  does not reach one whose sub-token has expired: under a configured list it gets a `401` without
  `Access-Control-Allow-Origin`. This decision does not change that.
- A refused preflight goes through the slot step and the request deadline like any request, and reaches no handler. A
  browser's preflight carries no credential, so under authentication it counts against the anonymous share and can get
  that share's `429` instead. A permitted preflight stays outside the step, so refused ones cannot hold it back.
- A host embedding restactd through `HostBuilder` gets the lists with no work: `run` serves, and the crate exposes no
  function that returns a router, so there is no second CORS configuration to keep.

## Residual risk

- The bare `414` or `431` the connection layer writes for an oversized request head is produced before the request
  exists, so it carries no CORS field and a page sees a network error.
