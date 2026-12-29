---
status: accepted
summary: >-
  restactd serves HTTP/1 through its own accept loop. At most RESTACT_MAX_CONNECTIONS (1024) connections
  are open; one over the cap is reset at accept. A request head must arrive within 75 s (also the idle
  close) and fit in 128 KiB with at most 100 header fields; a send with no progress for 60 s is cut. A
  loopback probe listener serves liveness outside the cap.
---
# ADR-0166 — Connection cap and client deadlines (restactd#1388)

**Status.** Accepted 2026-11-12. Chris Byrd accepted the design with these rulings: the 75 s header
deadline, the reset at accept, the automatic open-file raise, the send-stall deadline, the probe listener
on `RESTACT_PROBE_BIND`, and a clamp with a loud warning when the open-file limit is short. The three
variable names, the 128 KiB head limit and keeping the 1024 cap were settled in the pre-release review. **Amends:**
none; ADR-0165's residual on per-connection buffers gains a pointer here.
**Feature token:** none; this is host capacity, like `RESTACT_MAX_INFLIGHT`. **Driven by:**
restactd#1388, a pre-release finding that nothing bounded open connections, slow request heads, idle
keep-alive time or clients that stop reading. **Depends on:** ADR-0165 (its boot parsers are reused).
**No draft, `wit/`, x-restact schema, registry or discovery change.**

A per-source share of the cap is available, off by default (decision 12, restactd#1415).

[ADR-0169](0169-response-byte-budget.md): the slow-reader residual below is bounded in bytes by the response budget, and
the accept loop sets `SO_SNDBUF` on every accepted socket.

## Context

restactd bounded requests in handlers (`RESTACT_MAX_INFLIGHT`), request bodies (time:
`RESTACT_REQUEST_TIMEOUT_MS`; bytes: ADR-0165) and handler time, but not connections. axum's `serve`
used hyper-util's auto builder with no timer, so hyper's header-read deadline was off, and the
builder's HTTP/2 preface sniff waits for bytes with no timeout at all. A client that connected and sent
nothing held a socket, a task and up to about 400 KiB of read buffer (hyper's default, which can
allocate twice that) for as long as it liked. So did an idle keep-alive connection, and a client that
stopped reading a response held the whole response body with it.

Nothing bounded the number of such connections but the process's open-file limit. Docker and systemd
start services with a soft limit of 1024. At that limit `accept` fails with `EMFILE`, the accept loop
sleeps a second at a time, and every file the host itself opens fails too: store reads and writes, blob
files, the wasm cache, worker pipes under process isolation.

Requests queued behind `RESTACT_MAX_INFLIGHT` were unbounded in number, and their wait has no deadline:
the concurrency limit wraps the request timeout from outside, so a request's clock starts only once it
holds a permit.

The image's `HEALTHCHECK` runs `restactd healthcheck`, an HTTP probe on the main port, every 30 s with
three retries.

axum offers no way to set a timer, a header deadline or a buffer size on the builder it uses, and no
hook to take a permit per connection.

## Decisions

1. **An owned accept loop.** restactd serves through its own loop over hyper's HTTP/1 connection
   builder, with a tokio timer, keep-alive on, and otherwise hyper's defaults, which are the ones the
   auto builder used: pipelining, HTTP/1.0 keep-alive and `Expect: 100-continue` behave as before.
   Each connection gets the same axum service as before, with `ConnectInfo<SocketAddr>` inserted, so
   the per-source rate limit sees the peer as it did. HTTP upgrades are not served; no route used
   them. Graceful shutdown keeps its order: on the shutdown signal its side effects (stopping the
   checkpoint loop, marking the host stopping) run once, then every listener stops accepting, event
   streams end, idle connections close, and requests in progress finish and deliver their responses.
   The host waits for them for `RESTACT_REQUEST_TIMEOUT_MS` plus 5 s from the signal (60 s stands in
   for `0`), then closes the connections still open. A second signal closes them at once. Either way
   the host then waits for admin work. Up to the same deadline the host also waits for the asynchronous
   operations it answered `202`. It goes on starting them until the wall-clock ceiling of a verb
   (`RESTACT_MAX_VERB_WALL_MS`) before that deadline, so one that starts can end within it. After
   that, or at a second signal, an operation that has not started does not run: it is settled as
   failed with `unavailable`, its `Idempotency-Key` is released, and one log line gives the count.
   One that is running completes.
   A connection whose request bytes the host has not read yet closes at once, like an idle one, as it
   did before; a first request whose partial head the host has read is waited for up to the header
   deadline or the end of the wait for connections, whichever comes first. The signal is watched beside the
   loops, and no loop is dropped before its drain completes: connection tasks run on their own, and
   the runtime would cut them mid-response if the host returned first. `hyper` and `hyper-util`
   become direct dependencies; no crate is added to the lock.

2. **A cap on open connections, taken after accept.** At most `RESTACT_MAX_CONNECTIONS` connections are
   open at once. The permit is taken when `accept` returns and released when the connection's task
   ends, however it ends. A connection over the cap is reset at once (`SO_LINGER` zero, then close),
   before any byte is read or written. Every connection to the main listener counts: SSE
   subscriptions, idle keep-alive connections, requests queued behind `RESTACT_MAX_INFLIGHT`, `/mcp`
   requests. The cap therefore also bounds the length of the `RESTACT_MAX_INFLIGHT` queue, and with
   the handler deadline, the wait in it: with the defaults, about three request timeouts.

3. **`RESTACT_MAX_CONNECTIONS`, default 1024.** With decision 6 a busy connection's read buffer (up to
   about twice the head limit), state and task stay under about 300 KiB, so 1024 connections stay
   under about 300 MiB of user-space memory, the same order as the request-body budget (ADR-0165); an
   idle connection costs about 24 KiB. 1024 is four times the default `RESTACT_MAX_INFLIGHT`: room for
   256 SSE streams, 256 requests in handlers and 512 idle connections. Unset is 1024; `off` or `0`
   removes the cap with a boot warning; a whole number from 1 to tokio's permit ceiling is the cap;
   anything else refuses to start, naming the variable and showing the value escaped (ADR-0165's
   parser). Boot warns when the effective cap is below `RESTACT_MAX_INFLIGHT` +
   `RESTACT_MAX_SSE_STREAMS`.

4. **A header-read deadline, `RESTACT_HEADER_READ_TIMEOUT_MS`, default 75 s.** hyper's
   `header_read_timeout` runs from the moment the host waits for a request head (connection start, and
   each time a keep-alive connection goes idle) until the head is complete. Trickled bytes do not
   extend it. On expiry the connection closes without a response. It is therefore also the keep-alive
   idle timeout, and it is 75 s rather than hyper's 30 s so that it exceeds the 60 s idle pools of
   common proxies and load balancers, which would otherwise reuse a connection as the host closes it.
   It does not run while a body is read, a handler runs or a response streams. `off` or `0` disables
   it with a boot warning, and the host then sets hyper's deadline to none explicitly, because hyper
   applies 30 s by default once a timer is set. A value from 1000 to 86,400,000 is milliseconds; below
   1000 refuses (a units mistake), above 24 hours refuses (an `Instant` overflow), and anything else
   refuses.

5. **A send-stall deadline, `RESTACT_SEND_TIMEOUT_MS`, default 60 s.** When a write to the client
   makes no progress for this long, the host resets the connection, so the kernel drops the queued
   data. It measures time without progress while bytes are pending, not total time: a long download
   or an SSE stream to a client that keeps reading is never cut, and neither is a slow handler. It
   bounds clients that stop reading. It does not bound clients that read slowly: the kernel reports a
   full socket writable again once about a third of its send buffer drains, so a client that reads
   that much per deadline (tens of KiB a minute on a small receive window, about 1.3 MiB a minute on
   a fast link) keeps its connection and its response indefinitely. Same parse as decision 4.

6. **A 128 KiB request head, derived from the largest servable head.** hyper's read buffer is capped
   at 128 KiB. A head still incomplete once that much is buffered is answered `431` with no body,
   and the connection closes. Two limits are fixed in hyper and were there before: a request target
   (path and query) over 65,534 bytes is answered `414` with no body, whatever the buffer size, and
   a head with more than 100 header fields is answered `431` with no body, whatever its size.

   Every head under 128 KiB with at most 100 header fields is served, subject to the target limit.
   Above 128 KiB the refusal is
   approximate: hyper checks the limit between reads and each read takes everything available, so a
   client that stalls just under the limit and then sends the rest at once can have a head up to
   about twice the limit served. At or above about 256 KiB a head is always refused. Decision 3
   counts the twice.

   The largest servable head is the largest servable request line, at most 65,534 bytes of target
   plus about 20 bytes of method and version, and the largest legitimate header block on any route,
   budgeted at 36 KiB: a 16 KiB bearer token, 8 KiB of identity headers a trusted proxy adds, 8 KiB
   of cookies a browser sends for the host name, and 4 KiB for everything else. That is about
   100 KiB. A test fails once this sum passes seven eighths of the limit, and another checks hyper's
   target limit on the wire, so an upgrade that moves it fails a test, not a request.

   The target limit bounds every query string, and none of that changes here. A function's
   `?input=` is limited to about 64 KiB encoded, and larger input goes in the body, as the restact
   clients already send it. A deploy carries its metadata in the query string, so a declaration
   whose fields are each within their own limit can still pass 64 KiB once encoded (two schemas at
   their limit can take 48 KiB) and be refused with `414`. That gap predates this decision and is
   recorded under Residual risk. The limit is not configurable: it is a parser ceiling, and
   decision 3 depends on it.

7. **The open-file limit follows the cap.** On unix, when the cap is on and the soft `RLIMIT_NOFILE` is
   below the cap plus 1024 (plus four per wasm permit under process isolation, plus the probe
   listener's connections), the host raises the soft limit to that number or the hard limit,
   whichever is lower, passes the hard limit back unchanged, and logs it. It never lowers a limit and
   never raises past what the cap needs. If the soft limit is still short, the effective cap is
   lowered to fit it (at most the soft limit less the headroom, at least half the soft limit), and
   boot warns, naming the configured and effective caps and both limits. The arithmetic saturates.
   The cap is meant to bind before `EMFILE` does; when the half-the-soft-limit floor decides, it may
   not, and the warning says so.

8. **A loopback probe listener, `RESTACT_PROBE_BIND`.** When set to a loopback address and port, the
   host serves `/healthz` and `/readyz` there, with the same handlers, outside the connection cap and
   outside `RESTACT_MAX_INFLIGHT`, with fixed small limits of its own (8 connections, 5 s deadlines).
   A non-loopback address, a hostname, port 0, or the main listener's port refuses to start. `off`
   or unset means no probe listener, the binary's default (two local hosts would collide on it); the
   image sets `127.0.0.1:8081`, so its `HEALTHCHECK` uses it unchanged, and an image user can set
   `off`. `restactd healthcheck` probes it when it is set. Both listeners stop on the one shutdown
   signal, and the host returns only after both have drained. Either one ending before that signal
   is a fault: the host shuts down as on a signal (the other listener still drains, admin work
   finishes) and `run` then returns an error, so the binary exits non-zero and liveness cannot stay
   green with no main listener; the library never ends the process itself. Liveness belongs on this
   listener (the image check, or a Kubernetes `exec` probe running `restactd healthcheck`);
   readiness stays on the main port, where failing under saturation sheds load.

9. **HTTP/2 stays off.** It is not compiled, and the loop builds HTTP/1 connections only, so enabling a
   library feature cannot turn it on. Serving h2 would first need, per connection: a
   `max_concurrent_streams` bound, the Rapid Reset limits (`max_pending_accept_reset_streams`,
   `max_local_error_reset_streams`), a header-list limit matching decision 6, keep-alive pings with a
   timeout, a deadline for the client preface and first SETTINGS, and the send-stall guard.

10. **Observability.** A refusal logs a WARN on `restact.connections`: the first at once, then at most
    one line per 10 s with the refusals since the last line and the open count. No peer address is
    logged. Header timeouts, send stalls and client resets log at debug on the same target. Boot logs
    the effective cap, both deadlines, the head limit, the open-file limits and the probe listener.

11. **Scope.** The loops are the parent process's HTTP front: workers never serve HTTP, both executor
    backends behave the same, and no store is touched. This is host capacity like
    `RESTACT_MAX_INFLIGHT`, so there is no feature token and no conformance check.

12. **A per-source share, `RESTACT_MAX_CONNECTIONS_PER_SOURCE` .** Off by default;
    unset, `off` or `0` is off, a whole number from 1 turns it on, and any other value, or one above
    `RESTACT_MAX_CONNECTIONS` when that cap is on, refuses to start naming the variable. A source is the
    peer's IPv4 address, an IPv4-mapped IPv6 address counted as that IPv4 address, or any other IPv6
    address by its /64. The count is checked at accept before the global permit, so a source over its
    share never holds a global slot; the connection is reset and counted exactly like one over the cap.
    The count is released with the connection's task on every exit path, and an entry at 0 is removed,
    so the map never holds more entries than there are open connections. The first refusal logs a WARN
    on `restact.connections` naming the variable and its value, then at most one line per 10 s, kept
    apart from the global cap's line; it never names the address. Boot logs the share when on. The probe
    listener is unaffected. It is for a host that clients reach directly: behind a proxy every connection
    has the proxy's address, so the operator leaves it off and limits per client at the proxy.

## Alternatives considered

- **Keep `axum::serve` and wrap the listener** so each stream holds a permit. It bounds the count but
  cannot set a timer, a header deadline or a buffer size, and the untimed preface sniff still holds a
  silent connection forever.
- **Leave over-cap connections in the listen backlog** (take the permit before accept). Clients hang
  until their own timeout instead of failing fast, a load balancer cannot tell a full node from a dead
  one, and the kernel holds the queued handshakes.
- **Accept, write `503`, close.** The client's request may already be in the host's receive buffer;
  closing then sends a reset that can make the client's kernel discard the 503. Delivering it reliably
  needs a lingering close, which holds a socket and a task per refusal while the node has none to spare.
- **A read deadline on the IO instead of hyper's timer.** It cannot see where the head ends, and hyper
  already does this correctly.
- **hyper's 30 s header deadline.** It closes idle connections before 60 s proxy pools do and causes
  502s. Against a flood the two values are alike: holding 1024 connections costs about 14 new
  connections a second at 75 s and 34 at 30 s.
- **A 64 KiB head.** It equals hyper's target limit, so a maximal servable request line leaves no
  room for headers.
- **A 160 KiB head.** It was sized for an 85 KiB deploy request line that hyper refuses with `414`
  before the buffer matters, so the extra room could hold only larger headers, at about 60 MiB more
  worst-case memory at the default cap.
- **A 256 KiB head or larger.** It raises the per-connection ceiling to about 550 KiB, and the extra
  room is reachable only by headers.
- **Raise hyper's target limit.** It is a constant in hyper and in the `http` crate, not a setting.
- **Tighten the deploy field limits, or move deploy metadata into the body.** Either is a change to
  the deploy request that this decision does not need; the target gap is restactd#1409.
- **Watch the shutdown signal in a branch that owns the listener loops, or end the process when a
  loop fails.** The first drops the loops when the signal arrives and cuts every response in
  flight; the second skips the drain and admin work, and a library must not end its embedder's
  process.
- **A configurable head size**, **a default cap derived from cgroup memory or the open-file limit**:
  one is a parser ceiling, the other differs on every machine and depends on the limit being raised.
- **Warn, without clamping, when the open-file limit is short.** `EMFILE` would stay the real limit
  on hosts whose hard limit is short. Refusing to start would break hosts whose operator cannot raise
  it.
- **A TCP liveness probe on the main port.** It passes while the cap is full, but also on a wedged
  host, because the kernel completes handshakes into the backlog whether or not the host accepts.
- **A reserved permit for probes at accept.** A probe cannot be told from the flood before its head is
  read, and a short reserve is itself filled by a few connections a second.
- **A probe listener on all interfaces** (for Kubernetes `httpGet` probes). The attackers who reach the
  main port reach it too. `exec` probes reach a loopback listener.
- **A detached probe loop.** It would keep answering after the main loop died.
- **A per-source-address cap on by default.** Behind a proxy every connection has the proxy's address, so
  a default share would cut every client at once. Decision 12 offers it as an operator choice for direct
  exposure; per-client limits behind a proxy belong at the proxy.
- **A total write timeout** (Go's `WriteTimeout`). It cuts long SSE streams and large downloads to
  clients that are reading.
- **A minimum send rate.** It would close the slow-reader gap but misjudges clients on poor links. The
  gap is closed by bounding bytes instead, separately.

## Consequences

- Connection count, per-connection buffers and the length of the in-flight queue are bounded per node,
  and the host's own file I/O keeps its descriptors under a connection flood.
- Over the cap, a new connection is reset: clients see "connection reset", not a status. Proxies retry
  another upstream for idempotent requests.
- HTTP probes on the main port are reset while the cap is full. Readiness failing there is load
  shedding. Liveness through the probe listener stays green, so a flood cannot make an orchestrator
  that acts on `HEALTHCHECK` (Docker Swarm, ECS, Nomad) restart the node. Without the probe listener
  it can: a flood lasting the probe interval times its retries.
- Idle keep-alive connections close after 75 s; a deployment behind a balancer with a longer idle pool
  must raise `RESTACT_HEADER_READ_TIMEOUT_MS` above it.
- A client that stops reading for 60 s loses its connection mid-response. An SSE subscriber that stops
  reading is cut 60 s after its socket buffers fill; one that reads slowly keeps its slot until
  `RESTACT_SSE_MAX_SECS`, as before.
- Request heads over 128 KiB may get 431 (about 408 KiB before). Because the target is limited to
  64 KiB, only a header block above about 64 KiB is affected: a very large cookie jar or bearer
  token. No restact client sends one. A head with more than 100 header fields got 431 before and
  still does.
- The request-target limit is unchanged: `?input=` stays within about 64 KiB, and a route above
  about 21 KiB may not deploy at worst-case encoding, whatever `RESTACT_MAX_ROUTE_BYTES` allows. The
  docs now state both.
- The process's soft open-file limit may be raised at boot, and the cap may be lowered to fit it.
- The image listens on a second loopback port (8081) for probes.
- Deployments with many SSE subscribers or large proxy pools size the cap as SSE streams + in-flight
  requests + idle connections.

## Channel reach

Consumer ADR-0052.

- **HTTP API.** The reset at accept, the 75 s idle close, the send-stall reset and the 128 KiB head
  limit are transport behaviour; response bodies and problem documents do not change. The docs state
  both limits (64 KiB request target, `414`; a 128 KiB head with at most 100 header fields, `431`),
  that a deploy whose query passes 64 KiB is refused, that a proxy in front may refuse earlier, and
  that large function input goes in the body.
- **`restact` CLI and the `restact mcp` bridge.** No change in what they send; they already send
  function input in the body. Their shared HTTP client keeps idle pooled connections 50 s (the library
  default is 90 s), below the host's 75 s idle close and an AWS ALB's 60 s, so a reused connection is
  never one the other side is closing. A reset at connect surfaces as a transport error, as a refused
  connection does today. A bare `414` and a bare `431` each get a one-line explanation that is true
  whichever hop answered, since the client cannot tell restactd's bare status from a proxy's: the
  request target (on a deploy, the query with the schemas, description and `calls`) or the request line
  and headers are longer than the server or a proxy in front of it accepts, with restactd's figures (64
  KiB; 128 KiB and 100 header fields) as one data point. A pre-check that refuses an oversized deploy
  before sending is restactd#1409's, not this decision's; the two stay distinct messages.
- **`/mcp` facet.** Stateless JSON requests on counted connections; no long-lived stream.
- **`plugins/` skills.** Configuration and error cheat-sheet rows only; no script changes.
- **Embedders.** `restactd::run` serves through the same loops, with the same variables and defaults.
  The open-file raise applies to the whole embedding process.

## Residual risk

- A client can fill the cap and deny new connections to one node's main port while it keeps it full.
  The cap contains a flood; it does not stop one. Per-client fairness is the proxy's job, or, for a host
  reached directly, the per-source share of decision 12.
- **The per-source share is coarse.** Clients behind one NAT, carrier-grade NAT included, share one
  source and so one share. A holder of many IPv6 /64s, and a botnet of many addresses, each hold up to
  the share and together can still fill the global cap.
- **Slow readers.** A client that stops reading is cut after 60 s. A client that reads about a third of
  its socket's send buffer per minute holds its connection and its response indefinitely: up to about
  1024 × the largest response (an 8 MiB blob) in user space, plus each socket's send queue (up to
  4 MiB by default) in kernel memory, which a container's memory limit also counts. ADR-0169 bounds the
  held responses and the send queue.
- Kernel socket buffers (unread requests, unsent responses) are charged to the container's memory limit
  on cgroup v2 and are not part of decision 3's figures; the sizing docs give the measured total.
- On a host whose hard open-file limit is below about twice the headroom, the clamped cap may still
  meet `EMFILE` first.
- A request at the back of a full in-flight queue can still wait minutes for a permit.
- A slow client that completes requests can still hold a connection for the request timeout per
  request.
- One client that sends a partial request head, reads a response slowly or has asynchronous operations
  waiting can make a stop take `RESTACT_REQUEST_TIMEOUT_MS` plus 5 s. A container grace period shorter than that kills the host
  first. A request that has not started when the stop begins, because it waits for a
  `RESTACT_MAX_INFLIGHT` permit or its head is still arriving, is refused with `503` and does not
  start.
- The probe listener proves the runtime answers and the main loop has not exited, not that the main
  loop is accepting.
- **Deploys over the request-target limit.** Deploy metadata travels in the query string, so a
  declaration whose fields are each within their own limit can pass hyper's 64 KiB target limit
  once encoded. The CLI and the bridge measure the encoded target before sending and refuse
  locally, naming the limit and the largest field; a deploy through any other client, or one a
  proxy in front refuses earlier (nginx 8 KiB by default, an AWS ALB 16 KiB, fixed), still gets a
  bare `414`, which the CLI and the bridge explain. Moving the metadata into the body would remove
  the limit for every client.
- With the cap `off`, the open-file limit is the bound again; with a deadline `off`, idle or stalled
  clients hold connections until the cap.

## References

- restactd#1388; #1303 and ADR-0165 (request-body byte budget); restact#215 (request-body deadline);
  ADR-0144 (per-principal in-flight cap); ADR-0117 (transport checks); ADR-0161 (HTTP-shaped verbs and
  their deploy parameters); ADR-0052 (consumer channels).
- hyper 1.x `server::conn::http1::Builder` (`timer`, `header_read_timeout`, `max_buf_size`) and its
  request-target limit (`MAX_URI_LEN`, `proto/h1/role.rs`); hyper-util
  `server::graceful`; nginx `keepalive_timeout`, `send_timeout`, `large_client_header_buffers`;
  CVE-2023-44487.
