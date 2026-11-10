---
status: accepted
summary: >-
  A GET function may receive its input from the input query parameter when the request body is
  empty, so browsers can supply function input. Advertised as the query-input feature token.
---
# ADR-0021 — Query-string function input (`?input=`)

## Context

A function is invoked with `GET /v1/<obj>:<fn>` and reads its input through the component
`invoke(input)` argument ([ADR-0001](0001-url-verb-convention.md) taxonomy). The reference host
sources that input from the **request body** — which works for `curl -X GET --data …` but is
unreachable from the one client that matters most for adoption: the browser. The Fetch standard
forbids a body on a `GET`/`HEAD` request (`fetch()` throws *"Request with GET/HEAD method cannot
have body"*), and `XMLHttpRequest` silently drops it. So from a browser a function could only ever
be called with **empty** input.

Switching the call to `POST` is not a fix: the host enforces the kind taxonomy strictly, so
`POST`-ing a function returns `405`. A function is, by definition, safe and cacheable; it must stay
a `GET`. The question is **how a `GET` function receives input** when the body channel is closed.

## Decision

A function MAY receive its input from the **`input` query parameter**: `GET /v1/<obj>:<fn>?input=<v>`
delivers the URL-decoded value of `v` to the verb as its input bytes, exactly as a body would.

- **One input channel.** A request carrying both an `input` parameter (whatever its value) and a
  non-empty body is refused `400 invalid-input` before the verb runs: a body-derived response would
  otherwise sit under a URL whose cache key is the `input` value. Either channel alone is served unchanged,
  so the query stays a superset of the body for a browser GET.
- **Cacheability.** Because the input lives in the URL, it is part of the cache key — which is
  precisely correct for a safe, cacheable function: two different inputs are two different cache
  entries, and an intermediary can cache them independently. A GET body would not be (proxies
  ignore it for keying).
- **Scope.** Query-string input applies to the **function (GET) invocation** path, including a
  bare-path `:get` accessor dispatch ([ADR-0012](0012-active-properties-accessor-verbs.md)).
  Actions carry their input in the body (a `POST` body is fully supported and is part of the request
  the idempotency key replays); they do not consult the query. The management plane
  (`:verb/{code,policy,meta,props}`) is unchanged.
- **Optional + advertised.** The capability is gated behind the discovery feature token `query-input`
  (`service.features`), so a minimal server that only reads the body can omit it and a client or
  conformance run can detect it. The reference host advertises it.

`input` is a single opaque value, mirroring the body.

## Rationale

- **Browsers are first-class clients.** REST:ACT pitches "invoke a verb over plain HTTP"; a function
  that can't take input from a browser breaks that promise. The query string is the only input
  channel a browser can attach to a `GET`.
- **No contract change.** The frozen WIT world is untouched — *how the host sources the `input`
  bytes* is a host-layer concern, invisible to the guest.
- **Right cache semantics for free.** Encoding input in the URL aligns the function's cacheability
  claim ([ADR-0001](0001-url-verb-convention.md)) with HTTP's actual cache-keying.
- **Backward-compatible.** Body-sourced input alone is unchanged; adding a query parameter to a
  server that ignores it simply yields empty input.

## Consequences

- Feature token `query-input` is in the `x-restact` schema's `featureToken` enum; covered by
  `scripts/spike-smoke.sh` and a token-gated conformance check, on both executor backends (sourcing
  happens in the protocol layer, ahead of the `Executor` seam).

## Amendment (2026-11-05, stackumi/restact#64): query input is required

The "Optional + advertised" rule above is superseded. The core draft's "Verb invocation (the bare
verb)" now makes `?input=` a MUST: a server accepts a function's input there, MAY also accept it in
the body, and a request carrying both is refused `400 invalid-input` before the verb runs.
`query-input` stays registered and is one of the core tokens every conformant server advertises
(the feature-token registry's "Core tokens" table), so a client can still check for it. [ADR-0141](0141-core-query-input-upload-and-wall-clock-bound.md)
records the change. The reference host refuses the pair.
