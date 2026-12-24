---
status: accepted
summary: >-
  Listings, ?meta, discovery, /openapi.json, :verb property reads, event subscribes (an open stream's gate reads
  wait), a webhook's pre-signature reads, registration reads (create, list, item, a delivery's gate, which waits)
  and the /mcp list tools take a read permit first. RESTACT_MAX_BLOCKING_READS, 64 per node; 1 s wait, then 503.
  Anonymous callers share half under authentication, 429 when full.
---
# ADR-0175 — A bound on concurrent blocking store reads

Amended by the registration reads change (restactd#1704, 2026-11-19): a schedule or subscription create, the registration list and item reads and a subscription delivery's read gate are covered reads, and a firing's grant and quota reads are a hop that holds no read permit.

Amended by [ADR-0158](0158-sse-replay-authorization-floor.md) (Chris, 2026-11-18): an open stream's per-event gate also reads the authorization floor of an event its read check admits, under the same permit.

**Status.** Accepted 2026-11-17. **Feature token:** none; this is host capacity, like `RESTACT_MAX_WASM_INFLIGHT`.
**Driven by:** a pre-release finding that a caller with no credential can start store reads faster than they finish,
by sending read requests and closing the connection. **Depends on:** ADR-0170 (anonymous shares) and ADR-0144 (the
anonymous class at the call site). **No draft, `wit/`, x-restact schema, registry or discovery change.** `unavailable`
and `quota` are registered codes with these meanings.

**Defaults.** A maintainer accepted each as proposed on 2026-11-17.

1. The names `RESTACT_MAX_BLOCKING_READS` and `RESTACT_MAX_BLOCKING_READS_ANONYMOUS` (decision 6; the family name
   `RESTACT_MAX_READ_INFLIGHT` is under Alternatives).
2. 64 read permits per node (decision 5).
3. A 1 s wait before `503` (decision 3).
4. On by default.
5. The anonymous share: half the permits, its own variable, refused at once with `429` (decision 4).
6. Covering the `:verb/<property>` reads as well as the other five surfaces (decision 2).
7. Covering a webhook delivery's pre-signature reads like any other read: a node permit and, under authentication, the
   anonymous share, since a sender is anonymous until its signature verifies (decision 2).

## Context

Several handlers read the store on Tokio's blocking pool: the `GET /v1` collection listing, `GET /v1/<obj>?meta=<facet>`,
discovery, `GET /openapi.json`, the reads of the `:verb/<property>` management plane, and the `/mcp` facet's
`list_objects` and `list_verbs` tools. Each hops with `spawn_blocking` and holds no permit while the read runs. The
request slot (`RESTACT_MAX_INFLIGHT`) and its anonymous share (ADR-0170) belong to the request's future, so they are
returned the moment the client disconnects. A blocking task cannot be cancelled once it has started, so the read runs
on.

A client can therefore keep sending reads and closing its connections. Each costs it one request and leaves a
blocking thread busy for the length of a read. Some of the most expensive reads are open to an anonymous caller: a
listing that resolves many `readers:` matchers on PostgreSQL, where every store call parks its thread on the query
pool (16 connections by default, a 10 s acquire timeout and a 30 s statement timeout), or one that walks deep ancestor
chains. The host builds its runtime with Tokio's default of 512 blocking threads. Once the backlog fills them, every
other blocking hop queues behind it: data-plane operations, verb execution, OIDC verification, grant reads and the
`/readyz` store ping. Requests answer `504`, `/readyz` fails while `/healthz` passes, and the backlog outlives the
flood by as long as it takes to drain.

The facet has one more path. rmcp runs each `tools/call` in its own task and cancels the call's token when the client
disconnects before the reply, but the facet does not read the token, so a call runs to completion for nobody.

Verb execution has the kind of bound these reads lack. `RESTACT_MAX_WASM_INFLIGHT` (256) permits are taken in async
context and moved into the blocking task, so a dropped request cannot release one early. Its wait has no deadline,
and data-plane object reads share it. Making one read cheaper (moving it off the runtime thread, ending a listing
early after too many ancestor reads) does not limit how many reads run at once.

## Decisions

1. **A read limiter.** Each node has a pool of read permits, separate from the wasm permits. A covered read takes a
   permit before it hops to the blocking pool, and the blocking task holds it until the read returns, the way an
   invocation holds its wasm permit. A request dropped while it waits takes nothing. A request dropped after the hop
   leaves its permit with the running read. The pool bounds the reads that are running, not the requests that wait.
2. **Covered reads.** The permit is taken by:
   - `GET` and `HEAD /v1`, the collection listing;
   - `GET /v1/<obj>?meta=<facet>`;
   - `GET /.well-known/restact`;
   - `GET /openapi.json`;
   - `GET` and `HEAD` on `/v1/<obj>:<verb>/<property>` for `code`, `policy`, `meta`, `props` and `history`. These have
     the same shape as the others, and `code` returns a whole module, often to anyone with read access to the verb;
   - the facet's `list_objects` and `list_verbs`;
   - an SSE subscribe (`GET /v1/<obj>` with `Accept: text/event-stream`). The gate's read, the live subscription,
     the replay-floor read and, with `?scope=subtree`, the subtree stream's head read are held under one permit, taken
     once before the gate and released when the last of them returns, not when the stream ends. A host topic
     (`@host/...`) has no object to gate, but its head and floor reads hit the same shared log, so it takes a permit
     too, after its authentication check, so an unauthenticated caller learns nothing of how busy the node is. An open
     stream's per-event gate reads (a `get_attrs` per delivered event and the ancestor walk under inheritance, then, for
     an event the read admits, the authorization floor: the object again, the same walk and a tombstone read per walked
     ancestor; for the object topic and for `?scope=subtree`) each run on the blocking pool under their own permit. A stream cannot
     be refused mid-body, so it waits for its permit (and an anonymous stream for its share slot) with no deadline, one event at a time, and the wait holds no
     thread. An event that needs no store read (a host topic, a trim gap, an `onDelete`, which is decided from the read
     set it carries, an event the deletion floor (ADR-0156) drops, and a lag signal) takes no permit, and neither
     does the replay's `onDelete` re-gate. The deletion floor is tested again after the gate's read, since the
     read judges the event against the object as it is by then, which a re-creator may own after a delete; the
     deletion boundary is recorded before a delete removes anything, so a read that saw the object gone or re-created
     finds the floor already raised. A gate read that fails withholds its event and the stream gets a `gap`;
   - a webhook delivery's reads before its signature is verified: the execute check (its `readers:` matchers read the
     store) and the secret-reference read. Both run under one permit, held across the two hops and released before
     the signature check and the run. A delivery is anonymous until its signature verifies, and any sender can start
     these reads before it proves anything, so the permit takes the anonymous share like any anonymous read
     (decision 4). Without it, about 128 junk-signature posts could fill the node permits and starve authenticated
     listings. A full limiter answers the delivery `503` `unavailable` with `Retry-After: 1`, a full share `429`
     `quota`, both before either read. A flood of anonymous listings can therefore refuse a delivery, but
     deliveries already share ADR-0170's anonymous request slots with that flood, so the share adds no new
     starvation. The refusal is not a webhook verification refusal: it writes no `webhook-audit:` line and does not
     count in `restact.webhook.deliveries`; the invocation access log and tracing show it when enabled;
   - the registration surface's reads. A schedule or subscription create takes its permit after the refusals that
     need no store read (authentication, the anonymous `401`, a disabled surface, a sub-token, a delegation, the
     body's shape, and a target that does not resolve to a deployed action, which the in-memory registry decides)
     and before any read: the target's execute check, whose `readers:` matchers read the store, and a
     subscription's two topic checks (the requester's, then the registrant's) run in one hop under that one permit.
     A full limiter answers `503` `unavailable` before any read. An anonymous caller under authentication never
     reaches the permit, since it is refused `401` first, or sees an empty list or an item `404`. `GET` and `HEAD` on
     the schedule and subscription collections and items take a permit for their registry read. A subscription
     delivery's read gate (every matching subscription's gate, in one hop per event) takes one permit and, like an
     open stream's per-event gate, waits for it with no deadline, since a delivery cannot be refused; an event that
     needs no store read (a host topic, or an `onDelete`, decided from its carried read set) takes no permit;

   It is taken after authentication and after the refusals that need no store read (a sub-token on the unscoped
   listing, sub-tokens at the facet), immediately before the hop. *Amended 2026-12-01 ([ADR-0188](0188-mcp-facet-admits-delegated-tokens.md)): the
   facet no longer refuses a delegated token, so an admitted delegated call takes its permit as the subject's own
   call does.* The data-plane `GET` of one object
   and the facet's `get_object` keep their wasm permit. An open event stream holds no permit between its events.
   Invocations keep theirs. The management writes keep what they
   have: a wasm permit for the three that validate a source (ADR-0123), none for the rest, and all of them are refused
   to an anonymous caller once authentication is configured. The `/readyz` ping takes no permit, since one ping at a
   time serves every concurrent probe.
3. **Waiting.** A read waits at most 1 s for a permit, in arrival order. Past that it gets `503` with `restact_code`
   `unavailable`, `Retry-After: 1` and a detail that names no number. One second absorbs a burst of healthy reads: at
   64 permits and 5 ms a read, about 12,800 reads a second clear. It is also short enough that a caller learns quickly
   that the node is saturated. The validating management writes wait 5 s and then answer `503` the same way; a read
   is cheaper to retry, so its wait is shorter. The wait is a constant, not a variable. An open
   stream's per-event gate is the exception (decision 2): it waits without a deadline.
4. **The anonymous share.** When authentication is configured, an anonymous read also takes a slot from an anonymous
   share, without waiting (an open stream's per-event gate waits for its slot, decision 2), before it waits for a
   permit. A full share answers `429` `quota` with `Retry-After: 1`, as
   ADR-0170's shares do, so a proxy that ejects a node on `5xx` keeps it. The slot goes into the blocking task with the
   permit, so a dropped anonymous request cannot free its slot while its read runs. The class comes from the principal
   the handler has already authenticated, by the rule ADR-0144 uses: anonymous on a host with authentication
   configured. No classifier is needed, because the read happens after the identity chain. Anonymous callers hold at
   most the share's permits, so authenticated readers always have the rest. On an open host every caller is anonymous
   and there is no share.
5. **Defaults.** 64 permits per node. The anonymous share is half, at least 1 (32 at the default). The reasons:
   - 256 wasm permits plus 64 read permits is 320 of the pool's 512 threads. That leaves 192 for the hops neither
     pool covers: OIDC verification, grant reads, the `/readyz` ping, compile hand-offs, webhook claims, management
     writes and the store's background work.
   - 64 is four times the default PostgreSQL query pool. More concurrent reads only queue on the pool while holding
     threads; far fewer would leave connections idle while a few slow reads hold every permit.
   - It is well above the core count of a likely node, and a covered read is short on a healthy store, so ordinary
     traffic does not meet the limit.
   - It is a fixed number, not a fraction of `RESTACT_MAX_INFLIGHT`. A request slot is held for a whole request and a
     read permit only for the store part of one, and `RESTACT_MAX_INFLIGHT=0` would leave nothing to derive from.
     ADR-0165 chose a fixed budget for the same reasons.
   - Half follows ADR-0170 and ADR-0144. It keeps 32 permits for authenticated readers whatever anonymous traffic
     does, and leaves 32 for a legitimate anonymous load such as a public site's listings.
6. **Configuration.** `RESTACT_MAX_BLOCKING_READS` and `RESTACT_MAX_BLOCKING_READS_ANONYMOUS` are parsed in the
   server boot, whatever else is set. Unset is the default. `off` or any number of zeros removes the limit or the
   share. A whole number up to Tokio's permit ceiling is that many reads. Anything else (empty, a sign, a unit, other
   text, overflow) refuses boot with a line that names the variable and the escaped value, in ADR-0165 decision 6's
   form. With the limit off the share is off too, whatever its variable says, and the variable is still checked. One
   boot line on `restact.boot` gives the limit and the share against it, `off`, or the share as
   `inactive (no authentication configured)`. A warning is logged when the limit is off, and when the wasm cap (or no
   wasm cap) plus the read limit reaches the 512 blocking threads. Nothing is advertised in discovery. The isolation
   worker reads neither variable.
7. **The facet honours cancellation.** `tools/call` checks the call's cancellation token before it dispatches any
   tool. `list_objects`, `list_verbs` and `get_object` race their permit wait, read or wasm, against the token. A call
   cancelled before it holds a permit returns without one and starts no read; its result goes nowhere. A permit once
   taken runs its read to the end, like any other. `invoke_verb` is never raced: once entered, an invocation runs and
   finishes its own bookkeeping (idempotency records, operation state, the response mapping), as it does over HTTP.
8. **Answers on each channel.** Over HTTP both refusals are ordinary problem responses produced inside the handler,
   so the CORS headers, the server span and the access log treat them as any other refusal, and discovery adds its
   identity headers as on its other errors. Through the facet the problem object becomes a structured tool error that
   carries `status` and `restact_code`; MCP has no `Retry-After` header.
9. **Executors and stores.** The limiter is per-node memory in the parent process, above the `Executor` seam, and a
   worker never sees it. The in-process and process-isolation executors serve the covered reads through the same
   handlers, and the Mem, Fs and PostgreSQL stores answer the same reads, so every combination behaves alike. With
   several nodes the limit is per node, as every request limit is.

## Alternatives considered

- **Reuse the wasm limiter.** One pool and nothing to configure. It lost because its wait has no deadline, so
  discovery latency would follow verb load, and a read flood would hold verb permits.
- **A larger blocking pool.** Raising `max_blocking_threads` moves the cliff without removing it. Every thread costs a
  stack, and the backlog still outlives the flood.
- **A dedicated thread pool for reads.** It isolates reads completely, but it is a second pool to size and run, and the
  reads still need an admission bound. A semaphore over the shared pool gives the bound for much less.
- **Cooperative cancellation inside reads.** A flag checked between store calls would end a dropped listing early. It
  complements a bound and does not replace one: a single slow store call cannot be interrupted, and every read path
  would need the checks.
- **A fraction of `RESTACT_MAX_INFLIGHT`.** Rejected for the reasons in decision 5.
- **No anonymous share.** Simpler, with one variable. It lost because anonymous reads could then hold all 64 permits
  and stall every authenticated listing and discovery request while a flood lasts.
- **A fixed half with no variable.** One setting fewer. It lost for ADR-0170's reason: an operator whose traffic is
  mostly anonymous must be able to turn the share off without turning off the limit.
- **A waiting anonymous share.** Anonymous waiters would queue for the share's slots, and the queue would grow with
  the flood. Refusing at once limits a refused request's cost to authentication.
- **`429` when the node is full.** A full node is not the caller's doing. `503` is the registered answer for a server
  at capacity, as for the wasm cap and the body budget.
- **A limiter per route.** Finer control, so that discovery could never crowd out listings. It costs more variables
  and more numbers to choose, for a distinction nothing here needs.
- **Data-plane `GET` under the read limiter.** It would move anonymous object reads off the wasm permits. It also
  changes the busiest read path's wait from unbounded to 1 s, and closing this finding does not need it. See Residual
  risk.
- **The name `RESTACT_MAX_READ_INFLIGHT`**, after `RESTACT_MAX_WASM_INFLIGHT`. It reads as a bound on every read, and
  data-plane `GET` is not covered. `BLOCKING_READS` says what the limit counts.
- **A variable for the wait.** Not needed until an operator needs another value.

## Consequences

- At most 64 covered reads run on a node at once, however many requests were dropped. The blocking pool keeps at least
  192 threads for everything else at the defaults, and when a flood stops at most 64 reads are left to finish.
- Under load the covered surfaces answer `503` after 1 s instead of queueing without a bound. A client that honours
  `Retry-After` comes back a second later.
- On a host with authentication, anonymous covered reads get `429` while their share is full. An anonymous load above
  32 concurrent covered reads needs the share raised or turned off.
- On PostgreSQL the read permits can still occupy the query pool, so `/readyz` and verbs that read can wait on the pool
  during a flood. They wait behind at most 64 reads, each bounded by the statement timeout, not behind an unbounded
  backlog.
- A dropped request's read holds its permit for the read's whole length. The limit bounds the reads that run; it does
  not promise throughput.
- A cancelled facet call that holds no permit costs nothing. One that holds a permit runs its read for nobody, as a
  dropped HTTP request does.
- Two variables, one boot line, two warnings and two refusal answers to document.

## Channel reach

The HTTP API gains the `503` and, under authentication, the anonymous `429` on the covered routes; the `restact` CLI
prints them as it prints any problem. The `restact mcp` bridge reads discovery and lists objects through the HTTP API
with the operator's token, so under authentication it is never anonymous and meets only the node limit, and a `503`
reaches its agent as a tool error. The `/mcp` facet returns both refusals as structured tool errors and stops a
cancelled read tool before it takes capacity. A subscribe is a covered read at its gate, so it gets the same two
answers before the stream opens (its later per-event gates wait instead), and a webhook delivery gets the same two before its signature is checked. The configuration, operations and error-code docs and the `plugins/`
cheat-sheets for host configuration and error codes carry the variables and the two answers.

## Residual risk

- Authenticated callers can still fill a node's read permits. Where an identity is cheap (an identity provider with
  open sign-up) this protects little more than it does against anonymous callers. With the access log on, the
  listing, `?meta`, subscribe and facet reads name their caller; discovery, `/openapi.json` and the `:verb/<property>` reads
  leave no access line.
- A subscribe holds its permit through the gate, the live subscription, the replay-floor read and a subtree head
  read only. Once the stream is open the permit is back, so the number of open streams is bounded by the subscription
  caps, not by this limiter; each event's gate read then takes a permit of its own for the length of that read.
- A stream that waits for a permit falls behind the event bus, so under saturation its events arrive late, and an event whose object's authorization changed after its publish is withheld with a `gap` (ADR-0158 D7), or the
  bus's bounded queue overflows and the stream gets a `gap` that the client repairs by resuming with `Last-Event-ID`.
  Waiting gates hold no thread, but they queue for permits in arrival order beside request reads. One publish costs
  one gate read per open stream on that topic, up to two waiting gates per open stream (a `?scope=subtree` stream
  has a second gate), so on a slow store a publish can put every open stream's gate ahead of the next request reads,
  and those answer `503` when their 1 s wait ends first. The queue is bounded by the number of open streams, which
  `RESTACT_MAX_SSE_STREAMS` and the connection cap bound. An anonymous stream takes its share slot before it queues
  for a node permit and keeps it while it waits, so under node saturation the share can fill with waiting streams
  and anonymous request reads answer `429` at once.
- A read cannot be stopped once it has started. A flood of slow reads keeps the limit full for up to one read's length
  after it stops (the statement timeout on PostgreSQL), and the covered surfaces answer `503` for that long. Other
  routes are not affected.
- Data-plane `GET` and the facet's `get_object` hold wasm permits, not read permits. ADR-0144's per-principal slot and
  anonymous share bound them, so an anonymous flood of slow object reads holds at most the anonymous share of the wasm
  permits, and verbs keep the rest.
- Other blocking hops hold no read permit: OIDC verification, grant reads (verified HS256 delegated tokens only),
  a schedule or subscription firing's grant and quota reads (bounded by the firing pool: one in flight per owner, four
  host-wide), sub-token checks, webhook claims and the verification steps after a delivery's signature check, the owner-gated
  management writes, an embedder's custom routes and the admin
  operations. An anonymous caller reaches two of these. OIDC verification: a token whose key the host does not hold
  waits on the blocking pool for an in-flight key fetch, up to the fetch's 10 s ceiling, and keeps waiting after its
  request is dropped. A webhook delivery's claim and key resolution after the signature check: only a sender that
  holds the secret gets that far.
- A store read made on a runtime worker rather than the blocking pool is outside this limiter. The reads of a
  request still in flight are bounded by its slot, but park a runtime worker while they run.
- A legitimate webhook delivery gets `503` or `429` while the node's reads are saturated or the anonymous share is full,
  before its signature is checked. A sender that does not retry loses the delivery until it is redelivered.
- A cancelled facet call that has entered `invoke_verb` still waits for its wasm permit and runs, bounded by the wasm
  cap and ADR-0144's caps.

## References

ADR-0170 (anonymous shares of request capacity), ADR-0165 (the body budget and the strict parse of request limits),
ADR-0144 (per-principal and anonymous wasm caps), ADR-0123 (the management plane's bounded permit wait), ADR-0093 (the
remote MCP facet), ADR-0028 (the collection listing), ADR-0031 (the `?meta` channel), ADR-0054 (the OpenAPI document),
ADR-0139 (policy-filtered verb listing), ADR-0166 (connection cap), ADR-0169 (response budget); the core draft's Errors
table (`unavailable`, `quota`).
