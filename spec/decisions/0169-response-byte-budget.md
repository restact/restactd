---
status: accepted
amends: [166, 159, 156, 50]
summary: >-
  A per-node byte budget for response bodies over 64 KiB, held until written to the socket: a safe request
  that does not fit gets 503 unavailable, any other method waits. SSE replay is charged lazily, live events
  are held once in a bounded window (a reader that falls behind gets a gap), and every accepted socket gets
  a 64 KiB send buffer, so held bytes are bounded whatever the read rates.
---

# ADR-0169 — A byte budget for responses held for slow readers

**Status.** Accepted 2026-11-12 by Chris Byrd.

- **Rulings.** The acceptance (a byte bound, not a time bound; no minimum read rate) is the maintainer's ruling in
  the ADR-0166 review. The scope (the smallest change that closes the flaw) is the maintainer's ruling of
  2026-11-12.
- **Amends ADR-0166.** D5 said readers that are slow but keep moving are bounded neither in time nor in bytes; they
  are now bounded in bytes. The accept loop also sets the send buffer of every accepted socket.
- **Amends ADR-0159, residual 2 only.** An `onDelete` read set held for live subscribers is now bounded by the
  live window (D5), not by the channel capacity. No ADR-0159 decision changes: the replay ring still never holds
  a read set.
- **Feature token:** none. This is host capacity, like `RESTACT_MAX_INFLIGHT`.
- **Driven by:** restactd#1417, found in the ADR-0166 review.
- **No `wit/`, x-restact schema, registry, draft or discovery change.** `unavailable` is a registered code with
  this meaning, and `gap` is the Events draft's own lag signal.

## Context

Every response body except an SSE stream is built whole before its head is sent: blobs on every store, verb
outputs, object JSON, listings, `/mcp` replies and custom-route bodies. hyper takes the body with the head, queues
it without a copy, and drops the body as soon as its last frame is queued. The queued bytes are freed only when
they have all been written to the socket. A response is therefore held whole until the client has read all but the
kernel's share of it, at the client's pace.

The kernel adds its own share. With no `SO_SNDBUF`, Linux autotunes each socket's send queue up to
`net.ipv4.tcp_wmem`'s maximum, 4 MiB by default. 4,115,456 bytes were measured queued for one client that never
read.

Live SSE events are held at the slowest reader's pace too. Each publish deep-copies the event into its topic's
broadcast channel, and again into the subtree channel of every ancestor that has a `?scope=subtree` receiver. A
channel keeps 256 events until every receiver has read them. The bus counts only the slot, not the event data. At
256 streams, with two channels each, that is up to about 8 GiB, and one publish to a deep path can fill up to 256
subtree channels at once.

ADR-0166 caps connections (1024 by default) and cuts a send that makes no progress for 60 s. A client that reads a
little at a time defeats that cut: Linux reports a full socket writable after about a third of its buffer drains.
At 1024 connections a node can then hold:

- 8 GiB of 8 MiB blobs;
- 32 GiB of verb outputs at the default 32 MiB verb memory, and more at the 512 MiB ceiling;
- about 8 GiB of formatted SSE replay across 256 subscribers;
- about 8 GiB of live SSE events in the channels;
- up to 4 GiB of kernel queues.

That costs the attacker a few hundred KiB per second of reading in total. ADR-0165's request budget does not apply:
its charge ends at the response head.

## Decisions

- **D1 — What counts.**
  - A response body over 64 KiB is charged whole at its head.
  - A body of at most 64 KiB is exempt. One response per connection is in flight, so the exemption is bounded by the
    connection cap without accounting, and problem documents, health checks and small JSON keep flowing when the
    budget is full.
  - `HEAD`, `304`, `204`, 1xx and empty bodies are never charged. A `HEAD` keeps the `GET`'s `Content-Length`.
  - The SSE replay is charged at subscribe. Live SSE events are held once, in the live window. SSE live frames are
    not charged (D5).
  - The only streamed response body is SSE. A source scan in the test suite fails on any new streamed response site
    until it is classified.
- **D2 — Where the charge lives.**
  - A tokio semaphore of KiB units, per node, in memory.
  - A router-wide layer sits directly outside ADR-0165's request-budget layer. The request charge is therefore
    returned before a response waits, and the transport guards' refusals are small problems the layer never sees.
  - The layer records the method before the handler runs. After the handler it charges an exact body size over
    64 KiB, then moves each data frame's share of the charge into the frame's own `Bytes`.
  - The charge returns when hyper drops the written buffer, when the connection drops its queue, or when the body is
    dropped unsent.
  - The exact size is forwarded, so `Content-Length` is unchanged.
  - This relies on hyper's vectored write queue, which queues frames without copying. The HTTP/1 builder pins that
    strategy with `writev(true)`, and a test through a real socket pins that the charge outlives a stalled read.
  - The SSE handler marks its response as charged by itself. An unknown-size body without that mark passes
    uncharged, but logs one error per process and fails a debug assertion, so the suites catch a stream that a
    dependency builds and the source scan cannot see.
- **D3 — A full budget.**
  - A safe request (`GET`, `OPTIONS`) whose response does not fit gets `503` `unavailable` with `Retry-After: 1` at
    once, and the body is dropped. Nothing was done, so retrying is safe.
  - Every other method waits, first in first out, inside its in-flight slot and the outer request deadline. That
    includes `POST`, `PUT`, `PATCH`, `DELETE`, `/mcp` and any method a custom route registers. `HEAD` is never
    charged. Their effect has happened, and a `503` would claim otherwise.
  - A wait cut by the deadline is the existing `504 timeout`, and a retry with the same `Idempotency-Key` gets the
    stored result.
  - A safe request cannot pass a waiting unsafe one.
  - A response larger than the whole budget is charged the whole budget and runs alone.
- **D4 — 256 MiB by default, per node, with a 12 MiB floor.**
  - 268,435,456 bytes fit every one of the 256 in-flight slots answering with a maximum-size object, or 32 blobs at
    the default 8 MiB cap, or 8 verb outputs at the default 32 MiB memory. Typical responses are under 64 KiB and
    never touch it.
  - The value matches ADR-0165's request budget, and is fixed for that ADR's reasons.
  - Below 12,582,912 bytes boot is refused, so every value a client can store in one request, and every object,
    fits an empty budget.
- **D5 — SSE.**
  - **The replay.**
    - The snapshot and its filters are unchanged.
    - The handler then charges the retained events' sizes, measured as the event ring measures them. A replay that
      does not fit gets the same `503` as a full SSE limiter, and the snapshot and receiver are dropped.
    - The replay is formatted one event per poll instead of all at once, and each event's charge returns when it is
      formatted.
  - **Live events: the live window.**
    - A publish wraps the event in one shared allocation and pushes it into a bus-wide live window: a first-in,
      first-out queue with a running byte total, kept under the lock the ring push already takes.
    - The topic's channel and every ancestor's subtree channel receive a weak reference to that one copy. The
      gap signals go through the window the same way. The global tap that feeds subscriptions is unchanged.
    - The window evicts its oldest events while its total exceeds W, keeping at least the newest. W is the larger of
      `RESTACT_EVENT_TOTAL_MAX_BYTES` and `RESTACT_EVENT_RING_MAX_BYTES`, 64 MiB at the defaults, so it is at least
      the per-topic budget, which is also the most one invocation may publish. No new variable is added.
    - The window measures an event as the ring does, plus a fixed 256-byte allowance for the allocation, plus sixteen
      times the encoded read set of any event that carries one (an `onDelete`'s). It keeps the read set, which the
      live gates need.
    - A subscriber's receiver upgrades each reference. A reference that no longer upgrades is reported as a lag:
      consecutive expired references, and any lag the channel itself reports, become one lag count. The stream
      turns it into a `gap` frame, as it turns a lag into one today. A lagging subscriber gets a gap, never a silent
      drop, and it affects no other subscriber.
    - After an expired reference the receiver drains without waiting. It reports the lag at the first live
      reference, when the channel is empty, or before the channel closes, and never waits while it owes a count. A
      subscriber on a quiet topic gets its gap at once, not at the topic's next publish.
    - The owed count and the look-ahead live in the receiver, not in a pending call, so a cancelled receive loses
      nothing. The look-ahead is kept as the weak reference, never as the event, so a subscriber that stops between
      calls pins no event data. If it has expired by the next call, it adds one to that call's count.
  - **Live frames** are not charged against the response budget. axum formats a frame before a wrapper could charge
    it, and charging would stall keep-alives and live delivery whenever large responses fill the budget. Each
    stream holds at most hyper's 128 KiB queue and one frame.
- **D6 — The kernel send buffer.**
  - The accept loop sets `SO_SNDBUF` to 64 KiB on every accepted socket, on the main and the probe listener. Linux
    doubles the value, and a connection that never reads queued about 90 KB in the black-box suite.
  - A failure on an accepted socket resets the connection, and a throttled warning counts the refusals.
  - Boot sets the value on an unconnected socket and reads it back. It logs `send buffer: requested N bytes, kernel
    reports M`, warns naming `net.core.wmem_max` when M is below what the request should give (on Linux twice the
    request, which the kernel first clamps to `INT_MAX / 2`), and refuses to start when the call fails.
  - The cost is throughput on long paths, since a fixed buffer turns autotuning off: about 0.9 MiB/s per connection
    at a 100 ms round trip, and none behind a nearby proxy.
- **D7 — Two budgets.** The response budget is separate from ADR-0165's.
  - A request body is held at most the 60 s body deadline. A response is held at the client's pace.
  - One shared budget would turn a slow-read attack into a denial of uploads.
  - The two sides answer differently: refuse versus wait.
- **D8 — The variables.**
  - **`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`** parses exactly like ADR-0165's variable.
    - Unset is the default.
    - `off` or `0` removes the budget: the layer is not installed and the replay is not charged.
    - A whole number from 12,582,912 to 4,398,046,510,080 is the budget. The top is `u32::MAX` KiB, so a charge of
      the whole budget always fits the semaphore.
    - Anything else, an empty value included, refuses to start with a line that names the variable and escapes the
      raw value.
  - **`RESTACT_SEND_BUFFER_BYTES`.**
    - Unset is 65,536.
    - `off` or `0` leaves the kernel to autotune.
    - A whole number from 4,096 to 1,073,741,824 is the requested value.
    - Anything else refuses to start.
  - **Boot** logs both values (`response budget: N bytes` or `off`, and the send-buffer line of D6). It warns when either is off, and when the budget is on while `RESTACT_MAX_INFLIGHT=0`
    or `RESTACT_REQUEST_TIMEOUT_MS=0` leaves an unsafe wait unbounded.
  - The isolation worker never reads them.
  - The live window has no switch of its own. Its worst case is far below today's channels. It holds up to W while
    events flow, whoever reads, where today's channels hold nothing once every reader has caught up.
- **D9 — Both executors, every store.**
  - The layer, the SSE path and the live window run in the parent.
  - A verb's output crosses the worker pipe and is charged there as in process. A worker's events are published
    again in the parent, through the same window.
  - No store changes. Mem, Fs and PostgreSQL all hand the layer a whole blob and behave identically, and
    PostgreSQL's notification loop feeds the same window.
  - The budget and the window are per node, so N PostgreSQL nodes hold N figures.

**The figure.** Symbols:

- C connections, S SSE streams (at most C), budget B, send buffer V;
- L, the largest encoded response;
- W, the live window, and E, the largest event by the window's measure.

A node holds at most:

| Term | Bound | At the defaults |
|---|---|---|
| charged bodies | max(B, L) | 256 MiB |
| exempt bodies and heads | C x (64 KiB + a response head) | 72 MiB |
| SSE live frames | S x (128 KiB + the largest SSE frame) | about 144 MiB |
| live events not yet read | W + E | about 65 MiB |
| channel slots | 2S x 256 x (the event struct + 72 B) | about 21 MiB |
| kernel send queues, on Linux | (C + 8) x 2V | about 129 MiB |
| **total** | | **about 687 MiB** |

- When L exceeds B the total is about 431 MiB + L. A verb that asks for the 512 MiB memory ceiling gives about
  943 MiB over plain HTTP. A `/mcp` reply can encode up to about six times the verb's output.
- A waiting unsafe response adds no term. It holds an in-flight slot for at most the deadline, where its verb's
  memory was a moment earlier.
- The replay rings, the momentary replay snapshot and the subscription tap are outside the figure. None of them
  holds bytes at a client's reading pace.
  - The rings hold up to `RESTACT_EVENT_TOTAL_MAX_BYTES`, 64 MiB by default.
  - The tap holds 256 events: about 16 MiB of ordinary events, and up to about 175 MiB with maximal `onDelete`
    read sets. A slow subscription verb keeps it full.

## Alternatives considered

**Budget shape and the answer at a full budget.**

- **One budget shared with ADR-0165.** Holding times differ by hours, and a slow-read attack would deny uploads.
- **A minimum read rate, or another time bound.** Out of scope by ruling. It misjudges clients on poor links, and a
  time bound does not bound bytes.
- **Evicting the slowest holder.** It needs per-connection rate tracking and a victim rule, and it cuts legitimate
  slow clients.
- **`503` for every response that does not fit.** After a committed write it tells the client nothing happened.
- **Waiting for every response.** It holds memory and in-flight slots for responses that can be rebuilt.
- **Over-committing unsafe responses.** Their slow readers could then hold C x L.

**Where the charge lives.**

- **Tying the charge to the body's life.** hyper drops the body when its last frame is queued, not written. A whole
  response would be uncharged while it waits for the reader.

**SSE.**

- **Charging SSE live frames.** It saves only the static queue term, and stalls keep-alives and live delivery under
  pressure.
- **One shared copy per publish, with lagging channels charged to the response budget.** A broadcast slot is shared
  by every receiver of its channel. A refused charge would turn every up-to-date subscriber's events on that topic
  into gaps, which is a new cross-subscriber denial. It also leaves part of the channels uncharged, and ties live
  delivery to large-response pressure.
- **Delivering live events from the replay ring by sequence number.** It rewrites live delivery, puts a ring lookup
  under the bus lock into every receiver, and makes a small ring budget gap every live reader.
- **Weak references into the ring itself.** The ring strips an `onDelete`'s read set, which the live gates need.
  Keeping it there would amend ADR-0159 D2.
- **One shared copy with a smaller channel capacity.** At any useful capacity the channels still hold 0.5-1 GiB, and
  a capacity below one invocation's burst gaps legitimate readers.

**Blobs and the kernel.**

- **Streaming Fs blobs in charged chunks.** It lowers refusals, not the bound. It is left for later: it has a weaker
  corruption signal (a cut connection instead of a `500`) and needs one descriptor per streaming connection.
- **`TCP_NOTSENT_LOWAT` instead of `SO_SNDBUF`.** It bounds only unsent bytes. Unacknowledged bytes stay bounded by
  a window the remote stack controls.
- **`SO_SNDBUF` on the listener only.** It relies on inheritance. Setting it per socket is explicit.

**Sizing.**

- **A default sized from the cgroup limit.** It differs per environment.
- **A fixed response-size ceiling.** It breaks legitimate large outputs, which run alone instead.

## Consequences

- The response bytes a node holds are bounded whatever its clients' read rates, in user space and in the kernel
  send queue.
- A large safe read can get a new `503` while the budget is full. A large write's response can wait, and past the
  deadline it gets the existing `504`.
- Small responses (refusals, health and SSE live delivery included) are unaffected while waiting writes leave
  in-flight slots free. Once waiters fill `RESTACT_MAX_INFLIGHT`, later requests on the main port queue behind them
  until a waiter's deadline frees a slot, as they already do behind slow request bodies. ADR-0166's probe listener
  stays exempt.
- A function verb whose output is refused does its work again on retry.
- A live SSE subscriber that falls further behind than the live window gets a `gap`. Today it could lag up to 256
  events of its own channel. A node-wide event flood can therefore cause gaps on any topic, as it already evicts
  the replay rings such a subscriber would resume from.
- An `onDelete`'s read set stays in memory until the live window lets it go, not until the last subscriber reads
  it.
- A client far from a directly exposed node downloads large bodies more slowly. Behind a nearby proxy nothing
  changes.
- A malformed value of either variable stops the host at boot with a line that names it.

## Channel reach

- **The HTTP API** gains the `503` on large safe reads and the wait on large writes. Both are described in the HTTP
  API, configuration, operations and error-code docs. SSE subscribers may see a `gap` sooner under an event flood;
  the frame and its meaning are unchanged.
- **The `restact` CLI** needs no change. It prints the problem as for any `503`.
- **The `restact mcp` bridge** needs no change.
  - Invoke tools pass the problem through.
  - An unsafe method never gets this `503`, so its deploy path's "nothing was stored" reading of a `503` stays
    true.
  - The `/mcp` facet's replies are charged like any `POST` response.
- **The `plugins/` cheat-sheets** carry the two variables and the `503`. The configuration sheet says that
  `RESTACT_EVENT_TOTAL_MAX_BYTES` also bounds the live window, and the SSE sheet says a `gap` also means the reader
  fell behind live delivery.

## Residual risk

- **One principal can deny large responses.** A client that reads slowly can fill one node's budget with B / L
  connections (32 slow readers of 8 MiB blobs) and deny large responses there. There is no per-caller share, and one
  principal can do it alone.
- **Responses above the budget.** They run alone, so the figure holds max(B, L). L follows the verb memory an
  uploader may ask for, up to `RESTACT_MAX_VERB_MEMORY_MB`, and a `/mcp` reply encodes it up to about six times.
- **The unsafe wait.** A waiting unsafe response holds an in-flight slot up to the request deadline, a second way to
  the hold a slow request body already has. With `RESTACT_MAX_INFLIGHT=0` or `RESTACT_REQUEST_TIMEOUT_MS=0` the
  wait is unbounded (boot warns).
- **Gaps from floods.** A publisher with enough event traffic can make a slow subscriber on another topic see a
  `gap`. It can never hide an event from a subscriber that keeps up. A lag gap carries no count (see "A lag gap
  carries no count").
- **Memory outside the count.**
  - Exempt bodies and heads, and live SSE frames, which grow with `RESTACT_EVENT_MAX_DATA_BYTES`.
  - The momentary SSE snapshot.
  - A response built before it is charged, bounded by the in-flight cap.
  - hyper's read buffers (ADR-0166).
  - The replay rings, and the subscription tap's 256 events.
- **hyper's queue.** The charge relies on hyper queueing frames without copying. The HTTP/1 builder pins the vectored
  strategy, and an upgrade that copied would return charges early, which the socket test catches.
- **The kernel.** It clamps the send buffer silently to `net.core.wmem_max` (boot warns), and doubles it on Linux
  only. Pipelined request bytes wait in the kernel's receive queue while a slow response drains, but the client
  sends every one of them, so there is no amplification.
- **Embedders.** An embedder's own streamed response route is outside the count, and fails the debug assertion
  unless it marks itself as charged.

## A lag gap carries no count

Accepted 2026-11-18 by Chris Byrd, including the trim gap.

**The leak.** A live stream's `gap` told the subscriber how many events the bus let go of for its receiver
(`RecvError::Lagged(n)`, or the count of rows the PostgreSQL log trimmed before this node read them). That count
includes events the stream would have withheld:

- On an exact topic, events published after the subscriber lost read. A subscriber narrowed out of a topic could stop
  polling and learn how many events were published there while it was shut out.
- On a subtree stream, every descendant's events, including objects the subscriber cannot read. It learned the write
  volume under the prefix.
- The PostgreSQL trim gap's count is bus-wide, covering every topic, and goes to every live stream on every topic, so
  any subscriber learned the node's whole publish volume.

**Decision.** A gap a live stream emits because it fell behind, or because the shared log was trimmed past this node's
cursor, carries only the host's stamp: no `missed`. This holds for the exact-topic and subtree lag gaps and for the
trim gap (`EventBus::signal_gap` no longer takes a count). The Events draft makes `missed` optional, so no standard
change. A client's response to any gap is unchanged: refetch, or reconnect with `Last-Event-ID`. The count still goes
to the operator: the dropped-events metric records it, and the PostgreSQL drain logs how many rows were trimmed.

**Extension: no gap carries a count, the open-time replay gap included.** *Awaiting the maintainer's ruling.*

A resume that finds events evicted from the ring or trimmed from the log was told how many. That figure is an upper
bound, not an exact count, and its terms reach events the authorization floor hid:

- The in-process ring adds every eviction since the topic's last deletion that it no longer tracks, wherever it sits
  relative to the cursor, and the distance from the cursor to the bus-wide drop watermark.
- The PostgreSQL log adds every row of the topic trimmed since its last deletion, and the distance to the cluster-wide
  marks floor.

A subscriber that resumes at the floor, or shortly after it, can read those terms as how many events were published
on the topic while it could not read it. The Events draft forbids counting an event the floor hides in a gap's
`missed`, and no cursor choice makes these terms exact. ADR-0158 already drops the count when the floor is above the
cursor, so only a cursor at or above the floor received the figure.

The extension sends every gap as the host's stamp alone: the exact-topic and subtree lag gaps, the trim gap, the floor
gap and the open-time replay gap. `missed` stays optional in the draft, which this host never sends. The bus and the
log transport now answer only whether a cursor lost events, since nothing else uses the number. What triggers a gap
and how many are sent for one run are unchanged. A client's response is the same for a gap with or without a count:
refetch, or reconnect with `Last-Event-ID`. The operator still sees counts, in the dropped-events metric and in the
PostgreSQL drain's log line.

If the maintainer rules against the extension, the replay gap returns to carrying `missed` only when the figure is
exact (no untracked eviction and no distance term in it), and every other gap stays count-less.

## References

- ADR-0165: the request budget, its parse and its fixed default.
- ADR-0166: connection cap, send stall, `max_buf_size`, accept loop.
- ADR-0117: guard order.
- ADR-0039, ADR-0156 and ADR-0158: event replay, gaps and replay floors.
- ADR-0159: read sets on live events (residual 2 restated).
- ADR-0151: blob reads.
- The core draft's Errors table (`unavailable`).
- The Events draft's SSE section (the `gap` a lagging subscriber is signalled).
