---
status: accepted
amends: [161]
summary: >-
  A per-node byte budget for buffered request bodies, charged as bytes arrive and returned when the
  response head is produced or an async operation ends; a body that does not fit is refused 503
  unavailable with Retry-After. Malformed request-limit variables refuse boot. A response to an
  unread body announces Connection: close.
---
# ADR-0165 — A byte budget for buffered request bodies

**Status.** Accepted 2026-11-12 by Chris Byrd. Proposed 2026-11-11. The default, the floor, the off switch, the 503 answer and the refusal
of an empty value (D5 to D7) are the maintainer's rulings of that date. **Amends:** ADR-0161 (D17's
body-cap note, and the residual "The cost of a check": buffered bodies are now bounded by this budget,
not by `RESTACT_MAX_INFLIGHT` times 12 MiB). **Feature token:** none; this is host capacity, like
`RESTACT_MAX_INFLIGHT`. **Driven by:** a finding in the ADR-0161 review that nothing bounds the memory
of request bodies the host has buffered, and the silent fallback of three limit variables on a malformed
value. **No `wit/`, x-restact schema, registry, draft or discovery change.** `unavailable` is a
registered code with this meaning.

**Amended by ADR-0170 (2026-11-12).** The anonymous share this ADR left for later now exists: under
authentication, anonymous requests hold at most a share of the budget (half by default) and are refused `429`
`quota` past it. The alternative "A per-principal or anonymous share" below is split accordingly: the anonymous
half is ADR-0170, the per-principal half is still open, and the first residual bullet holds for authenticated
callers only.

## Context

Every `/v1` handler takes its body as an axum `Bytes` extractor, so the whole body is buffered before
the handler runs and before any authentication. The router-wide ceiling is 12,582,912 bytes (12 MiB,
`MAX_MODULE_BYTES` plus 2 MiB). Custom routes authenticate first and then read up to the same ceiling;
`/mcp` reads at most 4 MiB.

`RESTACT_MAX_INFLIGHT` (default 256) caps requests and `RESTACT_REQUEST_TIMEOUT_MS` (default 60 s) is
both the outer deadline and the request-body deadline. Together they bound buffered bodies at 256 x
12 MiB = 3 GiB, held up to 60 s each, and at nothing when either is `0`. The per-principal wasm caps
(ADR-0144) are taken after the body is buffered, so they bound execution, not buffering.

A second path escapes both. `Prefer: respond-async` copies the body into a spawned continuation that
waits without bound for a wasm permit, and the request's in-flight slot is released at the `202`. In
process the operations table allows 1024 of them host-wide, another 12 GiB of inputs; on PostgreSQL the
cap is per owner, so a node's async inputs are bounded only by principals x 64 slots x 12 MiB.

The three variables `RESTACT_MAX_INFLIGHT`, `RESTACT_REQUEST_TIMEOUT_MS` and `RESTACT_MAX_WASM_INFLIGHT`
were read with a parse that fell back to the default on a malformed value, so a typo in a limit left the
default in force without a word.

## Decisions

- **D1 — One per-node budget, charged as body bytes arrive.** A router-wide layer
  (`host/src/body_budget.rs`) wraps each request body in a counting body. Every data frame is charged
  before the reader sees it; a frame that does not fit fails the read. The bound never depends on a
  client-declared length, so `Content-Length` and chunked bodies take the same path. The counter is a
  plain atomic with checked arithmetic and an all-or-nothing `compare_exchange_weak` loop: nothing waits
  on it (D3), and a tokio `Semaphore` takes `u32` permits.
- **D2 — The declared length is a fast-fail hint only.** The layer reads it from the `Content-Length`
  header first and from the body's exact size hint only when there is no header, because a body wrapped
  by a layer that does not forward `size_hint` reports none. If it is at most the 12 MiB ceiling and
  more than the budget's free bytes at that moment, the request is refused without the body being
  polled. Hyper sends `100 Continue` only when the body is first polled, so an `Expect: 100-continue`
  client is refused before it uploads anything. Nothing is reserved; the check is advisory and racy in
  both directions, and D1 remains the bound. A declared length above the ceiling is not fast-failed: it
  is charged as it arrives and gets the existing `413`. A body known to be empty bypasses the layer: no
  charge, no refusal. That covers `/healthz`, `/readyz`, `HEAD`, a bodiless SSE subscribe, a blob `GET`,
  `DELETE` and every bodiless function `GET`.
- **D3 — A full budget answers `503 unavailable` with `Retry-After: 1`, and does not wait.** The
  problem's detail says the buffer for request bodies is full and names no number or other caller. A
  part-way refusal makes the counting body return an error and mark the request refused. Every body
  reader on this host refuses on a read error before it acts (the axum extractor with 400, custom routes
  and `/mcp` with 413, the token exchange with 400), so the layer replaces a 4xx response of a refused
  request with the 503, the same rule as the body-deadline rewrite. A non-4xx passes through, so a
  reader that swallowed the error and acted is not reported as refused. A refused request has done
  nothing and its charge is returned, so the retry is safe. The layer sits inside the CORS layer, so the
  503 carries CORS headers.
- **D4 — The charge is returned when the last holder drops it.** One shared handle is held by the layer
  until the handler returns its response head, by the counting body until it is dropped, and by an async
  operation's continuation. A streamed response (an SSE subscribe, a blob `GET`) holds nothing while it
  streams, because the handler has already returned its head. The layer runs the inner service in a
  task-local holding the handle; `start_async` moves a clone into the continuation, so an async input
  stays charged until the verb finishes, on every store. A queued async operation holds its share, so
  under wasm saturation new body-bearing requests are refused sooner; the memory is really held.
- **D5 — The default is 256 MiB, per node, with a 12 MiB floor.** 268,435,456 bytes fit 21 maximum-size
  bodies, 25 maximum-size modules or 32 maximum-size blobs at once, or all 256 in-flight slots at 1 MiB
  each. Typical JSON traffic (256 x 64 KiB = 16 MiB) never reaches it. The number is fixed: it does not
  move with `RESTACT_MAX_INFLIGHT` (a memory number should not follow a concurrency number, and `0`
  would need a fallback) and is not sized from the cgroup limit. A value below 12,582,912 refuses boot,
  so a request the ceiling admits always fits an empty budget and a 503 always means busy now, never
  never. The budget is in memory per node, never in a store, so Mem, Fs and PostgreSQL behave alike and
  N PostgreSQL nodes hold at most N times it.
- **D6 — `RESTACT_MAX_INFLIGHT_BODY_BYTES` and its parse.** Unset is the default; `off`, or `0` in any
  number of zeros after trimming, removes the budget and the layer is not installed; a whole number of
  bytes at or above the floor is the budget; anything else (empty, whitespace, a sign, `1e9`, `256MiB`,
  `0x...`, an overflow, a number below the floor) refuses to start through `BootError::refused`, naming
  the variable, escaping the raw value and ending "refusing to start". Boot logs `request-body budget: N
  bytes` or `request-body budget: off`, with a warning when it is off and a warning when it is on with
  `RESTACT_REQUEST_TIMEOUT_MS=0`. The value is parsed in the server boot only, so the isolation worker
  never reads it. It is not advertised in discovery: it is operational capacity, not a contract.
- **D7 — The two `0` cases.** `RESTACT_MAX_INFLIGHT=0` leaves the request count unbounded, and the
  budget still bounds the bytes. `RESTACT_REQUEST_TIMEOUT_MS=0` removes the body deadline: memory stays
  within the budget, but a client that stalls mid-body keeps its share until it disconnects, so stalled
  clients can keep the budget full. The operator chose it; the boot warning says so.
- **D8 — Placement.** The layer is the innermost router-wide layer, added immediately before the NUL-path
  guard, so it wraps every route, the fallback, custom routes and the `/mcp` facet. The NUL-path, Host
  and cross-origin guards refuse first without reading a body, and the `http.server` span records the
  503. It lives in the router so in-crate router tests and embedders get it; every router built from one
  `AppState` shares one budget. The body-deadline wrapper is applied first and the budget layer wraps it:
  a deadline error passes through the counting body unmarked and is still answered 408, and a budget
  refusal stops polling the inner body, so the deadline flag is never set for it.
- **D9 — `/mcp`.** `refuse_repeated_member` scans every `POST /mcp` body, whatever its `Accept` and
  `Content-Type` say, because rmcp matches those more loosely than a header test here could; a declared
  length over its 4 MiB read limit, and a body that outgrows it, are answered 413 before rmcp sees the
  body, so a read failure never reaches rmcp, which would turn it into a 500. A read that fails because
  the budget is full also answers 413 there, and the layer rewrites it to 503 like any other route.
- **D10 — Strict parsing of the three request-limit variables.** `RESTACT_MAX_INFLIGHT`,
  `RESTACT_REQUEST_TIMEOUT_MS` and `RESTACT_MAX_WASM_INFLIGHT` refuse boot on anything but a whole number
  (surrounding whitespace is trimmed), naming the variable and escaping the raw value. The two that size
  a semaphore also refuse a value above 2,305,843,009,213,693,951, the most permits tokio can hold, so a
  large value fails with a clean line instead of a panic. Each variable has one reader: the parsed
  `RESTACT_MAX_WASM_INFLIGHT` is handed to the schedule and subscription pool rather than parsed again.
  `0` keeps its meaning (off) on all three.
- **D11 — An unread request body ends the connection, and the response says so.** On an HTTP/1.x response
  whose request declared a body the handler did not read to the end, the host sets `Connection: close`
  (`host/src/unread_body.rs`, outermost in `serve()` and on the probe router, so the guards' refusals and
  the host's own `408` and `504` are covered). hyper closes such a connection after one drain read, and
  without the header a client that reused it lost its next request (RFC 9112 9.6). HTTP/2 and a bodiless
  request are untouched. Rejected: draining the body, which reads attacker bytes after a refusal and gives
  a refused write more hold time.

## Alternatives considered

- **Reserve the declared length before reading.** Exact admission and no part-way refusal, but a client
  that declares 12 MiB and sends nothing holds 12 MiB for free until the body deadline; at 256 MiB about
  22 idle connections deny every upload on the node for a minute.
- **Wait for room.** Waiting part-way is hold-and-wait, memory held while queued and convoys under a
  burst. Waiting at admission holds no memory but needs a release notification and still guarantees
  nothing, since nothing is reserved. A burst of large uploads above the budget sees 503 that a short
  queue might have absorbed, and clients must honour `Retry-After`.
- **Per-route lower limits.** A visible change that lowers the bound without closing it, and nothing
  bounds it at `RESTACT_MAX_INFLIGHT=0`.
- **Stream bodies to verbs.** A `wit/` change, both executors, the worker wire and both runners, and no
  help to readers that need the whole body (a webhook MAC, a JSON parse).
- **A tokio `Semaphore` counted in bytes.** Built for waiting, with `u32` permits.
- **A per-principal or anonymous share.** It needs the credential verified before the body is read; a
  credential-header heuristic is bypassed with a junk header. Left as a follow-up issue.
- **Release when the buffered `Bytes` drops.** Exact, but the layer would have to buffer every body
  itself before authentication, including on routes that authenticate first, and handler copies escape
  the count anyway.
- **A default derived from `RESTACT_MAX_INFLIGHT` or the cgroup limit.** Differs per environment and in
  tests, and `0` needs a fallback.
- **An early 413 for a declared length over the ceiling.** Separable, and not needed for the bound.
- **Placing the layer in `serve.rs`.** Misses router tests and gives the span nothing to record.

## Consequences

- Buffered request-body bytes per node are bounded whatever `RESTACT_MAX_INFLIGHT` and
  `RESTACT_REQUEST_TIMEOUT_MS` are, async inputs included.
- A body-bearing request can get a new `503` under saturation, and while the budget is full it can come
  before a 401, 404 or 405. A large upload can be refused part-way.
- More than 21 concurrent maximum-size bodies per node need a larger budget; queued async operations
  hold budget; the budget cannot be set below 12 MiB.
- A malformed limit variable now stops the host at boot with a line that names it.

## Channel reach

The `restact` CLI needs no change; it prints the problem as for any 503. The `restact mcp` bridge needs
none either: its deploy path already reports a 503 as busy with the `Retry-After` value, and invoke tools
pass the problem through. The `/mcp` facet charges its POST bodies and answers a full budget with an HTTP
503 problem before rmcp, like the other transport refusals. A webhook sender (ADR-0161) whose delivery is
refused gets a 503, which a sender that retries on 5xx retries. The HTTP API, configuration, operations
and error-code docs and the `plugins/` cheat-sheets carry the new variable and the 503.

## Residual risk

- A client that uploads real bytes can fill one node's budget (about 4.3 MiB/s held over the 60 s
  deadline) and deny body-bearing requests there. There is no per-caller fairness, and one principal's
  64 wasm slots at 12 MiB already exceed the budget.
- Memory outside the count: the transient copy when axum joins several frames (a body's peak is briefly
  about twice its charge), handler copies, worker and guest memory, and hyper's per-connection read
  buffers times a connection count (ADR-0166 caps the count and the head size).
- A synchronous verb that outlives its request, through the outer 504 or a client disconnect, returns
  its charge when the handler future drops, yet its `spawn_blocking` closure still holds a copy of the
  input. That memory is bounded by `RESTACT_MAX_WASM_INFLIGHT` and the per-principal caps, and in number
  by neither when both are off. It is the "handler copies" item above, stated here so that "memory
  beyond the budget: none" is not read more strongly than it holds.
- With `RESTACT_REQUEST_TIMEOUT_MS=0` a stalled client holds its share until it disconnects. With the
  budget `off` the bound is the earlier one. An embedder handler that keeps a body past its response is
  outside the count.

## References

ADR-0144, ADR-0049 and ADR-0050 (the operations bound), ADR-0161, ADR-0117 (guard order), ADR-0100
(span); the core draft's Errors table (`unavailable`).

## Amendment 2026-12-08: the `/mcp` parse charge

D9's `/mcp` body scan also counts the values and non-empty objects of the request (ADR-0136, amendment 2026-12-08). rmcp builds a `Value` from the body, so the facet charges an estimate of that `Value` to the request's body budget as well: twice the estimate (96 bytes per value plus 640 per non-empty object, plus the body's own bytes), minus the body bytes already charged, taken from the same share and budget as the body. A charge that could never fit, even with nothing else in flight, is `413` `payload-too-large` with no `Retry-After`, since a retry cannot help. One that fits only after other requests finish is refused `429` `quota` when the share cannot hold it and `503` `unavailable` when the node budget cannot, both with `Retry-After: 1`; each refusal happens before rmcp parses the request and leaves the `access body-incomplete` line a verified caller's other refusals leave. With the budget `off` nothing is charged. A body over the document ceiling is refused by the same scan as a repeated member name.
