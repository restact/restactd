---
slug: http-surface
name: >-
  HTTP surface: router, invocation, management, data plane, registrations,
  egress
sources:
  - path: host/src/lib.rs
  - path: host/src/boot_error.rs
  - path: host/src/server
  - path: host/src/edge_auth.rs
  - path: host/src/sse.rs
  - path: host/src/custom_routes.rs
  - path: host/src/app_state.rs
  - path: host/src/invoke.rs
  - path: host/src/management.rs
  - path: host/src/data_plane.rs
  - path: host/src/object_list.rs
  - path: host/src/cron.rs
  - path: host/src/registrations.rs
  - path: host/src/egress.rs
  - path: host/src/events.rs
  - path: host/src/replay_floor.rs
  - path: host/src/http_util.rs
  - path: host/src/principal_inflight.rs
  - path: host/src/read_limiter.rs
  - path: host/src/claim_limiter.rs
  - path: host/src/body_budget.rs
  - path: host/src/response_budget.rs
  - path: host/src/unread_body.rs
  - path: host/src/write_scope.rs
  - path: docs/http-api.md
  - path: spec/decisions/0001-url-verb-convention.md
  - path: spec/decisions/0094-mediated-outbound-call.md
---

# HTTP surface

`host/src/lib.rs` is the library root and the embedding boundary: `run` / `run_default` (an
embedder builds a `HostBuilder` with native verbs and custom routes, then calls `run`). Both return
`Result<(), BootError>` (`host/src/boot_error.rs`): every refusal or failure is logged once where it
happens and the library never exits the process, so the caller maps the error to an exit status
(`e.into()`, 1).
`host/src/server/router.rs` holds `build_router` (the route table), `host/src/custom_routes.rs` the
`custom_route_handler` (adapts embedder routes and resolves the request's principal ONCE, before the
handler runs — ADR-0094 amendment A1), and `host/src/server/dispatch.rs` `handle_v1`, the
`/v1/...` dispatcher. `host/src/edge_auth.rs` walks the identity chain per request, and does the same for each `/mcp` `tools/call`, in a `restact.auth` span and inside the delegation recognition scope, so the facet admits a delegated token exactly when the router recognises delegation. Inside the Host and cross-origin guards, a router-wide layer refuses any request whose URL path
contains `%00` with `400 invalid-input`, on every method and route, embedder routes included,
before authentication. Just inside the unread-body layer, `server/inflight.rs` takes the request permit; under authentication it first classifies the caller (`edge_auth::budget_class`) and takes an anonymous request a slot of its share without waiting (ADR-0170). The innermost router-wide layer, `body_budget.rs`, charges each request body to a
per-node byte budget as the bytes arrive (ADR-0165, with the anonymous share of ADR-0170); the guards above it never read a body. Handlers are split per concern over the shared `AppState`
(`host/src/app_state.rs`):

- `unread_body.rs` — outside the concurrency cap, the timeouts, CORS and every guard (and on the probe router), and inside only the write-scope echo layer: an HTTP/1.x response whose request body was not read to the end, including the host's own `408` and `504`, carries `Connection: close` (ADR-0165 D11). Nothing is drained.
- `write_scope.rs` — the invocation write scope (ADR-0187): the `Restact-Write-Scope` request field bounds what one request may write. Two router-wide layers carry it. `echo_layer` is the outermost layer of the router and again of the server stack, outside `unread_body.rs` (the outer one makes the slot): it stamps the applied scope on the response (and a `Vary` on a cacheable read) from a slot the dispatcher fills when a route that reads the field starts, so a `504` built after dispatch still echoes and a refusal before dispatch does not. `gate_layer` sits inside the restore, NUL-path, origin and Host guards (they keep precedence) and outside the budgets, so its own `400` for a malformed field, or one on a route with no rule for it (everything but `/v1/{*path}` and `/mcp`, and a `:verb/<property>` tail), answers before authentication and charges no budget; `/mcp` is passed through for the facet to judge per message: `mcp_facet.rs` reads the field on a `tools/call` of `invoke_verb` only, hands the parsed scope to the same invoke paths as `/v1`, and fills the request's echo slot (rmcp passes the request's extensions through) so the HTTP response of an applied call carries it, a refused write included; a malformed value, or the field on any other tool, is a `400 invalid-input` tool error that runs nothing and echoes nothing, decided before authentication. Any other `/mcp` message that carries the field (an initialize, a notification, a list, a ping, a batch, a `GET` or `DELETE`) is an HTTP `400 invalid-input` from the facet's body-reading layer. `dispatch.rs` classifies the tail once (`v1_shape`) and refuses the request's own `PUT`/`PATCH`/`DELETE` of a path outside the scope from the path alone, after authentication and before any stored state is read. A result replayed for an `Idempotency-Key` carries the scope its original ran under, not the replaying request's: `invoke.rs` stores a scoped result in a wrapper that names the scope, `replay_response` puts it on the response as a `ReplayedScope` extension (`None` for an unscoped original), and `echo_layer` sends it, or removes the field, whether or not the replaying request carried one. The scope is carried by the request, never by a `Principal` or a guest.
- `server/inflight.rs` — the request cap (`RESTACT_MAX_INFLIGHT`) with its anonymous share (`RESTACT_MAX_INFLIGHT_ANONYMOUS`, ADR-0170). The slot step classifies every request before any permit, using the router's delegation predicate, and attaches the class for the body layer. An anonymous request takes a slot without waiting and answers `429` `quota` at once when none is free; the slot and the permit are owned guards, returned at the response head, on a client disconnect and on a panic. `/healthz` and `/readyz` skip both, and with CORS configured an `OPTIONS` skips the share. The classifier in `edge_auth.rs` grants nothing: it names a principal only when the identity chain would, from the same headers, authenticate one with no sub-token scope, reads no store (a delegated token counts by signature and expiry, so a revoked grant keeps its class until it expires) and records nothing. For OIDC it verifies against the keys held and never fetches or waits: a miss starts one detached, single-flight JWKS refresh (`OidcVerifier::refresh_detached`), and the request that missed stays anonymous. The identity chain waits on an in-flight fetch only for a `kid` it does not hold, on the async side: it holds no blocking thread, ends with its fetch, its client or the fetch's 8 s deadline, and at most 256 wait.
- `body_budget.rs` — the per-node byte budget for buffered request bodies (`RESTACT_MAX_INFLIGHT_BODY_BYTES`): a counting body charges each frame before the reader sees it, a bodiless request bypasses it, and a body that does not fit is refused `503` `unavailable` with `Retry-After: 1` before any handler acts. The charge is returned when the response head is produced; an async operation's continuation keeps it until the verb ends. Under authentication an anonymous charge also counts against the anonymous share (`RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS`), taken before the node budget and given back if the node refuses; a full share answers `429` `quota`. A verified caller's body that does not reach its end leaves an `access body-incomplete` line when `RESTACT_ACCESS_LOG` is on. The `/mcp` facet takes a second charge from the same budget, an estimate of its parsed request (`mcp_facet.rs`, ADR-0165 amendment 2026-12-08; `413` when it could never fit), using the value and object counts `strict_json.rs` reaches while it validates; `strict_json.rs` also bounds those counts per document (ADR-0136 amendment 2026-12-08).
- `response_budget.rs` — the per-node byte budget for response bodies held for clients that have not read them (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`): a router-wide layer outside `body_budget`'s charges a body over 64 KiB whole at the head, and each frame carries its share inside its own bytes, so the share returns when hyper drops the written buffer. A `GET` or `OPTIONS` that does not fit is refused `503` `unavailable`; any other method waits first in first out. `HEAD`, `304` and small bodies are never charged. The SSE replay is charged at subscribe and formatted lazily.
- `server/listen.rs` — the owned accept loop (ADR-0166), built on hyper's HTTP/1 connection because axum's own loop reaches none of its options. A permit is taken after each accept; over the cap (`RESTACT_MAX_CONNECTIONS`) the socket is reset before any byte moves. With `RESTACT_MAX_CONNECTIONS_PER_SOURCE` set, a per-source count (keyed by IPv4 address or IPv6 /64, released with the connection's task) is checked before the global permit and a source over its share is reset the same way. Each connection gets a header-read deadline (`RESTACT_HEADER_READ_TIMEOUT_MS`, which is also the keep-alive idle close), a send-stall guard on its IO (`RESTACT_SEND_TIMEOUT_MS`, which counts only the time a write is blocked) and a 128 KiB request-head limit (a bare `431`). The boot plan raises the open-file limit to the cap plus headroom, or clamps the cap. `serve_listeners` runs the loops under one shutdown: the signal runs the stop side effects once, every loop stops accepting and drains, and a loop that returns early is a fault that fails `run`. HTTP/2 stays uncompiled. With `RESTACT_PROBE_BIND` a second loop serves only `/healthz` and `/readyz` (`build_probe_router`) under the same shutdown, outside the cap. It also sets `SO_SNDBUF` on every accepted socket (`RESTACT_SEND_BUFFER_BYTES`, default 64 KiB), resets a connection whose call fails, and turns on vectored writes so hyper does not copy the frames the response budget charges (ADR-0169).
- `principal_inflight.rs` — the per-principal cap on concurrent wasm invocations: a slot taken before the global permit at each site that holds a wasm permit for a caller and held until the wasm finishes; over the cap the request is refused with `429` `quota`. A second instance, owned by `RegState`, caps one principal's schedule and subscription creates and deletes (`RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`); its slot moves into the blocking store write, so a dropped request keeps it until the write ends. A third instance, owned by the claim limiter, also has a waiting acquire: past the cap a request waits for one of its own slots, served first in, first out per key, until its 1 s deadline.
- `claim_limiter.rs` — the per-node bound on the blocking hops of the idempotency and webhook-replay claims and of the asynchronous start: `invoke.rs` claims a key in a blocking hop that holds a permit (the PostgreSQL query pool size, else 16) and builds the claim guard inside the hop, so a request dropped mid-claim still leaves its guard an owner. A `respond-async` start, keyed or not, then runs its quota check, per-principal wasm slot and operation create in a second hop that spawns the continuation and commits the key itself, so a dropped request strands neither; the run settles the operation on its own blocking thread. A request first takes its principal's share slot (a quarter of the size) and waits for one of its own slots and then a permit for each starting hop within one 1 s deadline: `429` `quota` still waiting on the share, `503` `unavailable` holding the share but no permit. A release is a finishing hop that waits for a permit with no deadline: awaited when a refusal follows the claim, detached from the guard's `Drop` on cancellation, inline only with no runtime.
- `read_limiter.rs` — the per-node bound on concurrent blocking store reads (`RESTACT_MAX_BLOCKING_READS`, with the anonymous share `RESTACT_MAX_BLOCKING_READS_ANONYMOUS`, ADR-0175): a listing, `?meta`, discovery, `/openapi.json`, a `:verb` property read, an SSE subscribe (its gate, snapshot, floor and subtree head reads, and each live event's gate read, which waits for a permit with no deadline since a stream cannot be refused mid-body), a webhook delivery's pre-signature reads, the registration list and item reads, a schedule or subscription create's reads, a subscription delivery's gate (which waits like a stream's per-event gate) and the facet's list tools take a permit in async context, wait at most 1 s (`503`, or `429` for a full anonymous share), and hand it to the blocking task, so a dropped request leaves it with the running read. A dropped `POST /mcp` cancels the facet call's token: `tools/call` checks it before dispatching, and the read-permit waits of `list_objects` and `list_verbs` and the wasm-permit wait of `get_object` end on it, while a permit already taken runs its read to the end and `invoke_verb` is never raced.
- `invoke.rs` — `GET /v1/obj:fn` (function) and `POST /v1/obj:action`, idempotency, async
  operations, per-verb `produces` (the definition that ran, recorded on the request context; a stored idempotent result carries it, and the write scope its original ran under, ADR-0187; an asynchronous operation keeps the scope it started under for its whole run) + nosniff/strict-CSP hardening on every output type (script-capable non-HTML as attachment).
- `management.rs` — `POST /v1/modules` upload and the `:verb/{code,policy,meta,props}` plane; a `GET …/code` carries the same nosniff and strict-CSP headers verb output does. A `get`/`list` accessor deploy or policy write carries a `Restact-Warning` advisory when its `execute` is narrower than the read it fronts (ADR-0149); the check is `Executor::accessor_read_advisory`.
- `data_plane.rs` — the bare-object noun `GET`/`PUT`/`PATCH`/`DELETE /v1/<obj>`, accessor-verb
  dispatch, lifecycle hooks under registrant authority (an `onDelete` hook's read check decides on the read set captured under the delete lock and carried with the event, never a later walk of the anchors, ADR-0159). A binary `PUT` runs the same lifecycle reaction as a JSON `PUT` (ADR-0157). Member values are typed JSON (feature `typed-values`, ADR-0136; `canonical_json.rs` normalizes), `filter=` matches strings byte-for-byte or non-strings by canonical form.
- `object_list.rs` — `GET /v1`, ACL-filtered (listing ⊆ readable), paginated, with an optional `prefix` ending in `/`.
- `cron.rs` — parses five-field UTC cron expressions and computes the next fire time (not yet used by schedules).
- `registrations.rs` — `/v1/schedules` and `/v1/subscriptions` plus their firing loops, which claim a firing and hand it to a shared pool (one in flight per owner, four host-wide, round-robin between owners). Every registration store write (create, delete, a schedule's claim, a firing's outcome, and a subscription's claim on PostgreSQL) and every registration read (a create's execute and topic checks, the list and item `GET` reads, a delivery's read gate, a firing's grant and quota reads) runs on the blocking pool, not on a runtime worker; the covered reads hold a read permit (ADR-0175). A create records the owner of its target's definition (`target_owner`, never in the representation) so a firing's lent authority reaches only that owner and the registrant (ADR-0197). A create or delete first takes a per-principal write slot (`principal_inflight.rs`) and is refused `429` at once when the caller is at its cap; firings and claims take none. The live registry is a published snapshot: the loops, the list and item reads, a delete's lookup and a firing's presence check clone it under a lock held only for the clone and read without one, and every writer holds one node-local writer mutex from before its store I/O until it publishes the next map, so no runtime worker waits on a registry write.
- `egress.rs` — the mediated outbound call (`RouteContext::mediated_call`, ADR-0094), one of the three
  callers of `SecretsBackend::resolve()`; the others are the deploy-time verify check (`http_verb/verify_deploy.rs`, ADR-0161 D22) and the webhook key cache (`http_verb/webhook/keys.rs`, ADR-0161 D17).

- `events.rs` + `replay_floor.rs` — the event bus behind SSE (`sse_subscribe` in `sse.rs`) and the authorization floor
  of replay (ADR-0158). Live delivery holds each event once in a bus-wide window bounded by the larger of the two event budgets; the channels carry weak references, and `LiveReceiver` turns an expired one into a coalesced lag, which the SSE streams send as a `gap`; no `gap` in the surface, a resume's replay gap included, carries a count (ADR-0169). Each change of an object's `$policy` or `$owner` records `$replay-floor`, the bus's `(epoch,
  high-water)`, in the same write, as does a committed change to a property the object's own `$policy.read` names with
  `prop:` (`ReadProps` compares the values around the write). An isolation worker stores `pending:<parent epoch>` and
  reports the paths; `mark_seq` reads that mark as above every event, or as the boot's history when it is of another
  epoch. The parent swaps it for a real mark after the run, by compare-and-set under the object's lock; a subscribe
  replays only events after the cursor and after the highest floor on the object and the ancestors its governance walk
  reads (`Executor::replay_floor`, which shares `nearest_marked_anchor`'s walk and its fail-closed rules). Deleting a
  marked anchor writes a tombstone key (`@replay-floor/<path>`) in the delete's critical section; the floor also reads
  the tombstone at every path the walk crosses, and `replay_floor::spawn_sweeper` removes a tombstone once no retained
  event at or under its path is one it withholds, in the rings, the durable `@events/log` record whatever its epoch, or
  the PostgreSQL event log (`EventTransport::retains_under`; at boot, then hourly, on every serving parent). The one
  `replay_start` function takes every floor as a term. Live delivery asks one function, `EventBus::live_floor_refusal`,
  from the exact and subtree SSE streams and the subscription loop: it drops an event below the topic's deletion floor
  (ADR-0156), and, on PostgreSQL, one the stream's own replay snapshot already covered. Every event with a seq, except an
  `onDelete`, is then held to the topic's floor in `event_read_gate`, which each gate reads itself after its read
  check, and a withheld one reaches an exact stream as a floor `gap` only if the subscriber can read the topic
  (ADR-0158 D7).

Errors are RFC 9457 problem documents via `host/src/http_util.rs`. The practical surface is
documented in `docs/http-api.md`; when it changes, the vendored cheat-sheets under
`plugins/**/references/*.md` change in the same PR.
