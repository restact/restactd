---
status: accepted
amends: [41, 117, 170, 194]
summary: >-
  The CORS allow and expose lists are one table of the REST:ACT CORS Header Fields registry rows, each listed
  while discovery advertises its feature, Allow included. The CORS layer sits outside the request-deadline and
  slot layers, so their refusals carry the fields and a preflight takes no slot.
---
# ADR-0213 — CORS lists come from the header field registry (restactd#2236)

**Status.** Accepted 2026-12-21. Chris Byrd ruled that CORS exposes `Allow`, to match the specification. **Amends:**
ADR-0041 (the method and header lists), ADR-0117 D5 (the stack order), ADR-0170 D6 (the preflight branch of the slot
step) and ADR-0194 D7 (`Allow`). **Feature token:** none. **Driven by:** restactd#2236. No `wit/`, x-restact schema,
draft or registry change.

## Context

The draft's "Cross-origin scripts" section asks a server that lets another origin's script call it to allow and expose
the fields of the CORS Header Fields registry. restactd kept two hand-written lists that had fallen behind it, so a
page could not read `Retry-After`, `Link`, `Allow` or `WWW-Authenticate`, `HEAD` was not an allowed method, and the
slot `429`, the `503` and the `504` reached a page as a network error.

## Decisions

- **D1. One table.** `CORS_FIELDS` in `host/src/server/middleware.rs` holds each field, which list it is in and the
  feature it binds under, and names the registry as its source. Both lists are built from it. `Restact-Warning` is this
  host's own field, which the registry lets a server add.
- **D2. A bound row follows discovery.** The layer takes the set `discovery::advertised_features` returns, the one
  `service.features` is rendered from. The tokens the rows name are fixed by boot configuration, so the set is read
  once.
- **D3. `Allow` is exposed.** It is a registry row that every host binds. Discovery already tells any caller the same
  methods.
- **D4. The CORS layer is outside the deadline and slot layers,** and still inside the unread-body and write-scope echo
  layers. A preflight is answered before the slot step, so the step no longer special-cases `OPTIONS`, and the `408`
  no longer copies the fields onto itself.
- **D5. Only a preflight is answered by CORS.** tower-http treats every `OPTIONS` as one, which left discovery's
  `Allow` answer unreachable with CORS on. An `OPTIONS` without `Origin` and `Access-Control-Request-Method` crosses the
  layer under a marker and reaches the router unchanged.

## Alternatives considered

- **Keep two lists and add the missing names.** The next registry row would be missed the same way.
- **Copy the fields onto each refusal that is produced outside the layer.** One copy per refusal path, and the next
  path forgets it.
- **A hand-written CORS layer.** More code to hold the origin rules of ADR-0092 and ADR-0117 than the request mapping
  of D5.

## Consequences

- A preflight takes no request slot and is not under the request deadline. It does no work past the origin check: a
  header write, and for `Origin: null` one HMAC over the sub-token in the query (ADR-0092 D6). The connection cap and
  the header read deadline of ADR-0166 still bound it.
- A host embedding restactd through `HostBuilder` gets the lists with no work: `run` serves, and the crate exposes no
  function that returns a router, so there is no second CORS configuration to keep.

## Residual risk

- The bare `414` or `431` the connection layer writes for an oversized request head is produced before the request
  exists, so it carries no CORS field and a page sees a network error.
- A preflight is still answered before the `Host` guard (ADR-0117 D5). The draft says a server refuses a preflight
  whose `Host` it does not recognize; this decision does not change that.
