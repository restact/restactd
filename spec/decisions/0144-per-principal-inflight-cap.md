---
status: accepted
amends: [123]
summary: >-
  One principal holds at most RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL (default a quarter of the global
  wasm cap) concurrent wasm invocations per node; anonymous callers on an authenticated host share
  RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS (default half). Over the cap: 429 quota, Retry-After 1.
  Compose, schedules and subscriptions are exempt. Open event streams have their own pair of caps under the
  same rules. No feature token, WIT or standard change.
---
# ADR-0144 - Per-principal in-flight wasm cap (restactd#1026)

Accepted 2026-11-04 by Chris Byrd. Amends ADR-0123 (validation takes a slot). No feature token. **No `wit/` change.**

## Context

`RESTACT_MAX_WASM_INFLIGHT` bounds concurrently executing wasm for the whole host. A verb that parks
in a WASI sleep or poll holds its permit for its whole wall window while burning no fuel, so the
fuel quota never sees it. One caller could therefore start enough sleepers to hold every permit and
make every other caller wait or get 503.

## Decision

1. **Key.** The requesting principal's label, the key the tenant quota uses. A `runs_as=owner` verb is
   keyed on the requester, not the owner (authority switches, cost does not). A delegated token
   shares its subject's bucket. A lifecycle hook runs inside the writing request's slot. A verified webhook delivery
   takes its slot under the owner's webhook account ([ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md)).
2. **Authenticated principals:** `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`, default
   max(1, global/4), which is 64 at the default global cap of 256. When the global cap is `0`
   (unbounded) the default is computed from 256.
3. **Anonymous callers:** their own setting, `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS`, default
   max(1, global/2), which is 128. It applies only when authentication is configured; they share
   one bucket because no trusted client address exists to split them. On an open host they are not
   capped: everyone is anonymous there, so a cap would only lower the global cap. The default is
   higher than the per-principal one so a public site behind authentication does not refuse its
   anonymous visitors at 64 while 192 slots sit idle.
4. **Both settings:** `0` or `off` disables; an empty, negative or non-numeric value refuses boot,
   naming the variable. A per-principal value at or above a nonzero global cap prints a warning.
5. **At the cap** the request is refused at once, without waiting: `429`, `restact_code` `quota`,
   `Retry-After: 1`. The slot is taken before the global permit and held until the wasm finishes, so
   a dropped HTTP future does not free it. Sites: invocation (including the idempotent path, after
   the replay check), asynchronous start (before the operation exists), data-plane PUT and DELETE, data-plane `GET`
   and `HEAD` of
   one object and the facet's `get_object` (below), source validation, module upload, and the `RouteExecutor` methods
   that run guest code (`invoke`,
   `object_put`, `object_put_blob`; the request's own principal is billed, never the identity the
   route runs as). The embedder seam waits up to 5 s for the global permit, as source validation
   does, and then answers `unavailable` (503); the slot refusal is `quota` (429).
6. **Exempt.** Compose children and process-isolation workers run inside the root invocation and
   take no slot. Schedule and subscription firings are exempt too: the firing loops bound their own
   concurrency, so registrations hold at most a fixed number of global permits (four today,
   `FIRING_SLOTS` in the shared firing pool, never more than half of `RESTACT_MAX_WASM_INFLIGHT`),
   and a refusal would silently skip a firing rather than tell a caller to retry. Whoever changes
   how many firings run at once updates that number here. Any other site that runs guest code concurrently must take a slot keyed by its
   billed principal.
7. **Scope.** The cap is per node. Both stores and both executor backends behave the same, since the
   gate sits above the executor.

## Alternative rejected: charging wait time

Meter time parked in WASI clock imports and debit it to the invoker's quota. It does nothing unless
a fuel or call quota is configured (off by default), never bounds concurrency (a large quota still
lets one caller fill every permit until it trips, again each window), misses other waits (egress,
LLM calls, slow storage), and needs a rate knob plus changes to the executor and the worker relay.

## Residual

- Anonymous callers on an authenticated host share their fate.
- One credential plus the anonymous bucket reaches 64 + 128 = 192 of 256 slots at the defaults, so
  two credentials plus anonymous traffic can fill the host. The cap bounds one identity, not a
  coordinated set of them.
- A delegate holds its grantor's bucket, so it can exhaust the grantor's slots; a delegate with
  grants from k subjects gets k times the cap.
- An open host is unprotected by design.

## Object reads

A data-plane `GET` or `HEAD` of one object and the facet's `get_object` hold a global wasm permit while
the store read runs. Without a slot, a flood of slow anonymous reads (large values on PostgreSQL,
deep ancestor walks) could hold every `RESTACT_MAX_WASM_INFLIGHT` permit and make invocations wait out
their deadline with `504`. So they take the same slot as `PUT` and `DELETE`, keyed by the billed
principal: an anonymous caller on an authenticated host is held to the anonymous share, an authenticated
principal to its cap, and a read over either is `429` `quota` with `Retry-After: 1` (a structured tool
error on the facet). The slot moves into the blocking closure, so a client that disconnects keeps it
until the read ends. Reads stay under the wasm permit rather than moving to a separate read limiter:
one limiter, one cap, one rule for every data-plane method. The facet's read runs on the blocking pool,
like the data plane's.

## Event streams

An open event stream holds one of the `RESTACT_MAX_SSE_STREAMS` places until it ends, so one account could hold them all. A second instance of the limiter bounds that, with the same keys, defaults and parsing: `RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL` and `RESTACT_MAX_SSE_STREAMS_ANONYMOUS`. The slot is taken after the read gate, so a caller who may not read the topic still gets `404`, and before the node's place. Object topics, `@host/` topics and subtree streams count one each. A client that vanishes without closing keeps its slot until the connection fails or `RESTACT_SSE_MAX_SECS` passes.
