---
status: accepted
amends: [161, 165]
summary: >-
  Under authentication, anonymous callers may hold at most a share of the request slots
  (RESTACT_MAX_INFLIGHT_ANONYMOUS) and of the body budget (RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS), half
  of each by default. A classifier that grants no authority decides the class before a slot is taken. A full
  share answers 429 quota; a full node still answers 503.
---
# ADR-0170 — Anonymous shares of the request-body budget and the in-flight cap (restactd#1387)

**Status.** Accepted 2026-11-12 by Chris Byrd. The scope (anonymous shares, no per-principal share) follows the maintainers'
pre-release rule of 2026-11-12: fix the flaw with the smallest change that closes it. The slot share was added on the
design's review, because the same anonymous callers could hold every `RESTACT_MAX_INFLIGHT` permit. **Amends:** ADR-0165
(its alternative "A per-principal or anonymous share", and its first residual bullet) and ADR-0161 (D17's body-cap note:
a delivery holds the anonymous shares). **Amended** 2026-11-17 (restactd#1539), accepted by Chris Byrd the same day: D3's chain
wait, the fixed 256-waiter limit and two residual bullets. **Feature token:** none; this is host capacity, like `RESTACT_MAX_INFLIGHT`.
**Driven by:** a pre-release finding that a caller with no credential can fill ADR-0165's budget, or hold every request
slot, and so stall every authenticated request on the node. **Depends on:** ADR-0165. **No draft, `wit/`, x-restact
schema, registry or discovery change.** `quota` and `unavailable` are registered codes with these meanings.

## Context

Two limits bound a node's request work. `RESTACT_MAX_INFLIGHT` (256 by default) is a pool of permits taken by the
outermost layer in `server/serve.rs`, before anything looks at the request. A request waits for one in arrival order,
with no deadline on the wait, and holds it until its response head. ADR-0165's `RESTACT_MAX_INFLIGHT_BODY_BYTES`
(256 MiB by default) is charged per frame by the innermost router layer. Every `/v1` handler takes its body as an axum
`Bytes` extractor and authenticates after the read, so both limits are spent before anyone knows who the caller is.

One pool each means an anonymous client can stall a node in two ways. It can trickle about 22 maximum-size bodies
(about 4.3 MiB/s held over the 60 s body deadline) and fill the budget, so every body-bearing request gets `503`. Or
it can open about 256 connections that each trickle a few bytes and hold every permit, so every request on the node,
reads included, waits in a queue with no deadline.

ADR-0165 left a share for later because it needs the credential verified before the body is read. A test on the
presence of an `Authorization` header is no answer: `Authorization: Bearer x` is free to send.

Three places could verify early. Every handler could authenticate and then read its body, which touches every write
path, moves the authoritative check to the head of the request and does nothing for the permit. The front could
authenticate once and hand the result to the handler, which also moves the authoritative check and caches authority,
so a grant revoked during an upload would still authorize it and ADR-0109's revocation latency of 0 would no longer
hold. Or the front can classify the caller for capacity alone while the handler authenticates exactly as today. This
ADR takes the third.

The identity chain (`edge_auth::authenticate_request_inner`) tries, in order: the trusted identity header; OIDC, on
the blocking pool, fetching the JWKS when its cache is cold or the `kid` is unknown (8 s at most, once per 60 s at most); a delegated HS256
token, checked against the grant store on every request; an HS256 bearer, including the read-only sub-token; else
anonymous.

## Decisions

1. **Two anonymous shares inside the existing limits.** When authentication is configured (an HS256 secret, OIDC or a
   trusted identity header), every anonymous request in flight holds one of the slot share's slots as well as a
   permit, and every anonymous body byte counts against the body share as well as the node budget. One counter each,
   because no trusted client address exists to split anonymous callers (ADR-0144). Authenticated requests, a
   delegate's included, use the permits and the budget as before. There is no per-principal share.
2. **The class is decided once, before the permit.** When the slot share is active, a middleware that replaces the
   outermost permit layer classifies every request, bodiless ones included, before any permit is taken. It runs the
   classifier under the same delegation predicate the router uses (`grants::delegation_live`) and attaches the result
   to the request for the body layer. When the slot share is inactive, the body layer classifies a body-bearing
   request itself, after the bypass for a body known to be empty and before the declared-length fast-fail. Either way
   no body byte is charged and no `100 Continue` is sent before the class is known. Neither runs when both shares are
   inactive.
3. **The classifier.** It follows the chain's order and its rules, and returns a subject only when the chain, on the
   same headers at the same moment, would authenticate that non-anonymous principal with no sub-token scope:
   - a trusted identity header whose subject passes the subject rules, unless a bearer names the delegated audience;
   - an OIDC token that verifies **against the keys held now** and whose subject passes the rules; a benign OIDC failure
     (no `kid`, not a JWT) falls through to the HS256 rows, any other failure is anonymous. The classifier never
     fetches the JWKS and never waits on a fetch. A miss (an unknown or stale `kid`) starts one detached refresh, one
     at a time, with the source's 60 s throttle bounding the fetches; the request that missed stays anonymous and the
     next one finds the key. The identity chain waits on an in-flight fetch only for a `kid` it does not hold (cold,
     rotated or bogus), for up to the fetch (8 s), on the async side (see the 2026-11-17 amendment); a held key, stale included, is served at once. When no
     fetch is running and the window is open, the chain's own lookup still fetches;
   - when the router recognises delegation, a delegated HS256 token whose signature, expiry and audience verify and
     whose subject is not `anonymous`, **without reading the grant store**, with `act.sub` kept as the actor;
   - an HS256 token that verifies, has a subject and no sub-token scope, and passes the subject rules.

   Everything else is anonymous: no credential, junk, an expired or forged token, a refused subject, a sub-token, a
   failed blocking task. A mechanism added to the chain later and not here is anonymous until it is added. The one
   divergence from the chain is the delegated row: a token whose grant was revoked keeps its subject until it expires
   (at most 900 s) and is then refused `401` by the handler, as before. The classifier records no span field, no
   `restact.auth.decisions` count and no log line, reads no store, and never calls `authenticate_request`.
4. **Authority is unchanged.** The class reaches only the slot step, the body layer and decision 10's line. The handler
   authenticates exactly as before, and every `401`, the M3 rule, ADR-0109's revocation latency of 0, ADR-0161 D19 and
   sub-token confinement are untouched. Neither the slot step nor the body layer answers `401`. While a share is full,
   a request with a bad credential gets `429` before the handler can answer `401`.
5. **Charging body bytes.** An anonymous charge takes each frame from the body share and then from the node, each
   all-or-nothing; if the node refuses after the share took, the share is given back. A refusal records which limit
   refused, and dropping the charge returns its bytes to both. ADR-0165's handling of async inputs is unchanged. An
   anonymous caller under authentication cannot use respond-async, so the share holds an async input only for an
   authenticated caller the classifier missed (a throttled first JWKS fetch, a failed blocking task), and that input
   is still bounded by the share.
6. **The slot step.** An anonymous request takes a slot without waiting, then waits for a permit in arrival order, as
   today. If no slot is free it is answered at once and takes no permit, so at most the slot share's count of
   anonymous requests wait or run. Authenticated requests, and every request on an open host, wait for one permit as
   before. An immediate answer, not a queue, because anonymous waiters would hold connections with no deadline.
   - **Release.** The slot and the permit are owned guards held by the request's future. They are returned at the
     response head, and also when the future is dropped first (a client disconnect) or unwound by a panic, so no
     request can leak either.
   - **Health probes.** `/healthz` and `/readyz` (exact paths) skip the share and the permit. An orchestrator's probe
     carries no credential, so counting it would let a flood of the share fail the liveness probe and get a healthy
     node restarted. On PostgreSQL `/readyz` waits up to 10 s for the query pool, so a probe that took a permit could
     hold one behind a saturated pool. Concurrent `/readyz` calls share one in-flight store ping, so a probe flood uses
     at most one pool connection.
   - **Preflights.** When CORS is configured, an `OPTIONS` request skips the share. A preflight never carries
     credentials, so it would be classed anonymous, and while the share was full every authenticated cross-origin
     client's preflight would fail. The CORS layer answers every `OPTIONS` itself, without the router, so the request
     takes its permit only for that answer. With CORS off, `OPTIONS` reaches the router and stays classified.
     [ADR-0213](0213-cors-field-registry.md) replaces this branch: the CORS layer sits outside the slot step, so a
     preflight takes no permit and the step does not look at `OPTIONS`.
7. **Answers.** A request refused by a share gets `429` with `restact_code` `quota` and `Retry-After: 1`. The slot
   share's detail is "too many requests from unauthenticated callers are in progress; retry later"; the body share's,
   by declared length or part-way, is "the server's buffer for request bodies from unauthenticated callers is full;
   retry later". A body the node cannot hold gets ADR-0165's `503 unavailable`. The body layer's rewrite of a refused
   request's `4xx`, `/mcp`'s `413` included, picks the answer by the limit that refused. A refused request changed
   nothing. `429`, not `503`, because many proxies count `5xx` toward outlier ejection: a `503` would let an anonymous
   flood get a node that is healthy for its authenticated callers pulled from rotation. It also matches ADR-0144's
   anonymous bucket.
8. **Defaults and floors.** Unset, each share is half its parent and follows it: half the permits, at least 1 (128 at
   the default); half the budget, clamped to at least 12,582,912 bytes (the largest request body) and at most the
   budget (128 MiB at the default). A body share below 12,582,912 refuses boot, so a body the ceiling admits always
   fits an empty share and `429` means "busy now". The two bind together at a 1 MiB average body; at typical sizes
   the slot share binds first. Webhook deliveries (ADR-0161) are anonymous until their signature verifies and hold
   the anonymous shares until their response head. Every owner's deliveries on a node share them: one owner has at
   most 64 in flight (its in-flight cap), so one owner's full burst fits beside 64 other anonymous requests, and a
   second owner's burst at the same moment takes slots from the same 128.
9. **Configuration.** `RESTACT_MAX_INFLIGHT_ANONYMOUS` and `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` are parsed in
   the server boot, whatever else is set: unset is the default; `off` or any number of zeros removes the share; a
   whole number is the share (requests up to tokio's permit ceiling; bytes at or above the floor); anything else
   refuses boot with a line that names the variable and the escaped value, in ADR-0165 decision 6's and ADR-0144's
   forms. The slot share has its own variable, rather than a fixed half, so that an operator with mostly anonymous
   traffic can turn it off without turning off the permit cap. One boot line on `restact.boot` gives each share's
   effective value against its parent, `off`, or `inactive (no authentication configured)`. Nothing is advertised in
   discovery.
10. **Naming the authenticated holder.** With `RESTACT_ACCESS_LOG` on, a body-bearing request that the classifier
    verified as a principal, and whose body was not read to its end (refused by the budget, cut by the body deadline, or
    abandoned by its client), leaves one `access body-incomplete` line with its method, its escaped path without the
    query, its escaped subject, for a delegated token its escaped actor (the client, where the subject is the grantor),
    and the bytes it held. The line needs the body budget on. Anonymous and unverified callers leave no line. A request
    that reaches its handler is logged as any request is. So a principal that holds a node's bytes or permits by
    stalling bodies is named on the same terms as any other caller, and its credential can be revoked.
11. **The open host and the off switches.** With no authentication configured there is no share, no classifier and
    no new line; the permits and the budget are single pools. Every caller there is anonymous, and ADR-0117 already
    makes an exposed open host the operator's explicit choice. `RESTACT_MAX_INFLIGHT=0` leaves no slot share and a
    budget `off` leaves no body share. Both shares `off` is exactly ADR-0165 and the old permit layer.
12. **Executors and stores.** The slot step, the body layer and the classifier run in the parent, above the
    `Executor` seam; a worker never sees HTTP or the variables. The classifier reads no store and the shares are
    per-node memory, so the in-process and process-isolation executors and the Mem, Fs and PostgreSQL stores behave
    alike.

## Alternatives considered

- **A header-presence heuristic.** Bypassed with a junk `Authorization` header.
- **Every handler authenticates, then reads.** The largest change, through every write path, with hand mapping of
  three read failures; it moves the authoritative check to the head of the request and does nothing for the permit.
- **Authenticate once at the front and reuse the result.** One verification instead of two, but a revoked grant would
  still authorize an upload in progress, and a request-scoped authentication cache is new authority state.
- **Take the permit first, then classify and take a slot in the router.** No change to the permit layer, and
  classification stays inside the deadlines. But an anonymous request would hold a permit while it is classified, for
  a time an attacker can stretch (OIDC checks on a busy blocking pool, a cold JWKS fetch), so "at most half the
  permits" would hold only on average.
- **Count health probes in the slot share.** No exemption, but a flood of the share would fail an orchestrator's
  probes and get a healthy node restarted.
- **Exempt only `/healthz`.** A full share would then fail readiness probes and drain a healthy node from rotation.
- **Probes skip the share but take a permit.** On PostgreSQL a `/readyz` flood behind a saturated pool would hold the
  authenticated half's permits for up to 10 s each.
- **Move the CORS layer outside the slot step.** Would also give the non-preflight `429` its CORS headers, but
  reorders a layer every response passes, for a case that fails closed. Left for after release.
- **Classify only body-bearing requests for the slot share.** Cheaper for reads, but slow anonymous bodiless requests
  (public function verbs, up to ADR-0144's anonymous cap) plus trickled bodies would still take every permit.
- **Derive the slot share with no variable.** One fewer variable, but no way to turn it off short of the whole cap.
- **A queue for anonymous slots.** Legitimate bursts would wait instead of being refused, but the waiters hold
  connections with no deadline.
- **Per-principal shares as well.** They would close ADR-0165's other residual with the same classifier and a keyed
  map, but #1387 does not need them, and decision 10 names an authenticated holder. Left for after release.
- **The classifier fetches or waits on the JWKS itself.** Exact on a cold cache, but a flooder naming new `kid`s would
  hold anonymous slots and blocking threads for the length of a fetch, before any permit, which is the starvation this
  ADR closes. The detached refresh costs one anonymous request per rotation.
- **Read the grant in the classifier.** Exact for delegated tokens, at the cost of a store read before every
  delegated request, before the permit.
- **Move a verified webhook delivery out of the shares.** Needs a transfer between pools that can fail mid-request;
  the shares are sized for a burst instead.
- **A per-owner webhook share.** Needs the route and the deployment record resolved before the body, duplicating
  dispatch at the front and adding a store read per anonymous action. Left for after release.
- **Per-address anonymous shares.** Behind a proxy every address is the proxy's, and attackers rotate addresses.
- **Refusing M3 mutations before the read.** Copies M3's routing into the front; the shares already bound those
  requests.
- **`503` for a full share.** One rule with ADR-0165, but invites outlier ejection of a healthy node.
- **Record the holder on the `http.server` span.** Reaches only OTLP users; the access log already carries subjects,
  escaped.
- **Boot warnings for a share at or above its parent, or set where it has no effect.** Hygiene, not the fix; the boot
  line shows each share's effective value. Left for after release.
- **A share that works with its parent off, or a waiting body share.** The first makes `off` mean two things; the
  second brings back the hold-and-wait ADR-0165 rejected.

## Consequences

- With authentication configured, anonymous callers can hold at most half the node's request slots and half of the
  body budget by default, and authenticated callers keep at least the other half of each whatever anonymous traffic
  does.
- Anonymous requests, webhook deliveries among them, get `429` while a share is full, where they used to wait or get
  `503`. A legitimate anonymous load above half the permits needs the slot share raised or `off`. A request with a
  bad credential can get that `429` instead of its `401`.
- Every request with a credential is verified twice, once by the classifier and once by the handler: microseconds for
  HS256, one more signature check for OIDC. The first check runs before the permit and outside the request deadlines,
  bounded by the open connections (`RESTACT_MAX_CONNECTIONS`, ADR-0166) and the JWKS fetch's own
  timeout.
- The slot step's `429` is produced outside the CORS layer and the `http.server` span: a cross-origin browser sees a
  network error, and no server span records it.
- The health probes take no permit while the slot share is active, so liveness no longer waits behind slow verbs,
  and a `/readyz` flood runs one store ping at a time.
- Two variables, two boot refusals, two `429` causes and one access-log line to document.

## Channel reach

The HTTP API gains the two `429`s; the `restact` CLI prints them as any `429`. The `restact mcp` bridge needs no
change: under authentication it calls with the operator's token, so it is never anonymous and never meets the shares,
and a `429` an invoke tool meets passes through as a tool error. The `/mcp` facet's anonymous requests hold anonymous
slots like any other, and an anonymous POST the body share cannot hold gets an HTTP `429` problem before rmcp. A
webhook sender gets `429` while a share is full; senders that retry on failure retry. The configuration, operations
and error-code docs and the `plugins/` cheat-sheets carry the variables, the `429`s and the access-log line.

## Residual risk

- One authenticated principal, or a few, can still fill a node's budget or hold every permit, as ADR-0165 records for
  bytes. Decision 10 names it in the access log. On an OIDC deployment whose identity provider lets anyone sign up,
  an identity is cheap, and this ADR protects little there.
- An anonymous flood still refuses anonymous requests on the node, legitimate webhook deliveries included. A sender
  that does not retry, or stops retrying before the flood ends, loses those deliveries: GitHub does not redeliver a failed
  delivery automatically, and Slack retries a failed Events API delivery up to three times, the last after a
  five-minute wait (both providers' documentation, checked 2026-11-12).
- **IdP outage or slow fetch past the TTL.** The classifier classes every OIDC caller anonymous until a fetch
  succeeds, while the chain keeps authenticating them with the held key. They compete for the anonymous shares and can
  get `429`. Every TTL rollover does the same for one fetch's latency.
- **Chain waits.** See the 2026-11-17 amendment: a chain request for a `kid` it does not hold holds its permit,
  anonymous slot and body charge, and no blocking thread, until the fetch ends or its client leaves.
- A delegated token whose grant was revoked is classed authenticated for at most its remaining life (900 s at most),
  so its holder can skip the shares for that long; the handler still refuses it `401`.
- A cross-origin browser's anonymous request refused by the slot share sees a network error rather than a `429`
  (preflights skip the share). This fails closed and leaks nothing.
- A `/readyz` probe can answer from a store ping that started before it arrived, at most one pool timeout old.
- A trusted identity header that clients can reach directly lets anyone claim a subject and skip the shares; that
  misconfiguration already allows impersonation.
- With the access log off, nothing in restactd names an authenticated holder, as for every other request.
- A connection flood past ADR-0166's cap denies everyone; the shares do not change that. On an open host nothing here applies.

## Amendment (2026-11-17, restactd#1539): the chain's key wait holds no blocking thread

Accepted 2026-11-17 by Chris Byrd, including the fixed 256-waiter limit.

D3's chain sentence now reads: the identity chain waits on an in-flight fetch only for a `kid` it does not hold (cold,
rotated or bogus), and it waits on the async side, holding no blocking thread. The wait ends when the fetch ends, at
the fetch's own 8 s timeout, or when the request is gone (its client disconnects or the request deadline passes),
whichever is first. The fetch runs detached on the blocking pool and fills the cache whether or not anyone still waits.
At most 256 requests wait on one fetch; a request past that gets `503` `unavailable` with `Retry-After: 1` and never
reaches the HS256 rows. A held key, stale included, is served at once. The classifier's detached refresh takes a
blocking thread only to fetch, never to wait.

A blocking task cannot be cancelled, so the old wait outlived its request: the slot share returned the slot on a
disconnect while the thread kept waiting, and a client that sent unknown-`kid` tokens during a fetch and hung up could
hold every blocking thread, queueing the data plane, verb execution, grant reads and `/readyz` behind them. The wait
ends at the fetch's own timeout, not at a second constant, so the two cannot drift; the 10 s ceiling is gone. 256 is
fixed: a request whose `kid` the host lacks is classed anonymous, so with the defaults the slot share answers `429`
first, and the cap binds only where an operator lifted the share or the permit cap. `503` rather than `429` because the
host cannot decide the token yet, as with ADR-0165's full budget, which anonymous traffic also meets once the shares are
off.

Residual risk, replacing the "Chain waits" bullet: a chain request for a `kid` the host does not hold, arriving during
a fetch, holds its permit, anonymous slot and body charge until the fetch ends (8 s at most) or its client leaves, and
no blocking thread. While 256 wait, further such requests get `503` for the rest of that fetch; with the defaults the
share's `429` comes first. The "`RESTACT_MAX_INFLIGHT=0`" bullet is removed: waiters no longer occupy the blocking pool.

## References

ADR-0165 (the budget), ADR-0144 (the per-principal and anonymous wasm caps), ADR-0161 (D17, D19, D20), ADR-0109
(revocation latency), ADR-0100 (D10, the access log), ADR-0092 (sub-tokens), ADR-0026 and ADR-0117 (identity and
transport guards), ADR-0166 (connection cap), restactd#1417 (held response bytes),
restactd#1419 (no deadline on the permit wait); the core draft's Errors table (`quota`, `unavailable`).
