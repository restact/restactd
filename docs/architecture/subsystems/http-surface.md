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
  - path: host/src/body_budget.rs
  - path: host/src/response_budget.rs
  - path: host/src/site.rs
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
`/v1/...` dispatcher. `host/src/edge_auth.rs` walks the identity chain per request. Inside the Host and cross-origin guards, a router-wide layer refuses any request whose URL path
contains `%00` with `400 invalid-input`, on every method and route, embedder routes included,
before authentication. The innermost router-wide layer, `body_budget.rs`, charges each request body to a
per-node byte budget as the bytes arrive (ADR-0165); the guards above it never read a body. Handlers are split per concern over the shared `AppState`
(`host/src/app_state.rs`):

- `body_budget.rs` — the per-node byte budget for buffered request bodies (`RESTACT_MAX_INFLIGHT_BODY_BYTES`): a counting body charges each frame before the reader sees it, a bodiless request bypasses it, and a body that does not fit is refused `503` `unavailable` with `Retry-After: 1` before any handler acts. The charge is returned when the response head is produced; an async operation's continuation keeps it until the verb ends.
- `response_budget.rs` — the per-node byte budget for response bodies held for clients that have not read them (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`): a router-wide layer outside `body_budget`'s charges a body over 64 KiB whole at the head, and each frame carries its share inside its own bytes, so the share returns when hyper drops the written buffer. A `GET` or `OPTIONS` that does not fit is refused `503` `unavailable`; any other method waits first in first out. `HEAD`, `304` and small bodies are never charged. The SSE replay is charged at subscribe and formatted lazily.
- `server/listen.rs` — the owned accept loop (ADR-0166), built on hyper's HTTP/1 connection because axum's own loop reaches none of its options. A permit is taken after each accept; over the cap (`RESTACT_MAX_CONNECTIONS`) the socket is reset before any byte moves. Each connection gets a header-read deadline (`RESTACT_HEADER_READ_TIMEOUT_MS`, which is also the keep-alive idle close), a send-stall guard on its IO (`RESTACT_SEND_TIMEOUT_MS`, which counts only the time a write is blocked) and a 128 KiB request-head limit (a bare `431`). The boot plan raises the open-file limit to the cap plus headroom, or clamps the cap. `serve_listeners` runs the loops under one shutdown: the signal runs the stop side effects once, every loop stops accepting and drains, and a loop that returns early is a fault that fails `run`. HTTP/2 stays uncompiled. With `RESTACT_PROBE_BIND` a second loop serves only `/healthz` and `/readyz` (`build_probe_router`) under the same shutdown, outside the cap. It also sets `SO_SNDBUF` on every accepted socket (`RESTACT_SEND_BUFFER_BYTES`, default 64 KiB), resets a connection whose call fails, and turns on vectored writes so hyper does not copy the frames the response budget charges (ADR-0169).
- `principal_inflight.rs` — the per-principal cap on concurrent wasm invocations: a non-waiting slot taken before the global permit at each site that can run guest code and held until the wasm finishes; over the cap the request is refused with `429` `quota`.
- `invoke.rs` — `GET /v1/obj:fn` (function) and `POST /v1/obj:action`, idempotency, async
  operations, per-verb `produces` (the definition that ran, recorded on the request context; a stored idempotent result carries it) + nosniff/strict-CSP hardening on every output type (script-capable non-HTML as attachment).
- `management.rs` — `POST /v1/modules` upload and the `:verb/{code,policy,meta,props}` plane; a `GET …/code` carries the same nosniff and strict-CSP headers verb output does. A `get`/`list` accessor deploy or policy write carries a `Restact-Warning` advisory when its `execute` is narrower than the read it fronts (ADR-0149); the check is `Executor::accessor_read_advisory`.
- `data_plane.rs` — the bare-object noun `GET`/`PUT`/`PATCH`/`DELETE /v1/<obj>`, accessor-verb
  dispatch, lifecycle hooks under registrant authority (an `onDelete` hook's read check decides on the read set captured under the delete lock and carried with the event, never a later walk of the anchors, ADR-0159). A binary `PUT` runs the same lifecycle reaction as a JSON `PUT` (ADR-0157). Member values are typed JSON (feature `typed-values`, ADR-0136; `canonical_json.rs` normalizes), `filter=` matches strings byte-for-byte or non-strings by canonical form.
- `object_list.rs` — `GET /v1`, ACL-filtered (listing ⊆ readable), paginated, with an optional `prefix` ending in `/`.
- `cron.rs` — parses five-field UTC cron expressions and computes the next fire time (not yet used by schedules).
- `registrations.rs` — `/v1/schedules` and `/v1/subscriptions` plus their firing loops, which claim a firing and hand it to a shared pool (one in flight per owner, four host-wide, round-robin between owners).
- `egress.rs` — the mediated outbound call (`RouteContext::mediated_call`, ADR-0094), the only
  caller of `SecretsBackend::resolve()`.

- `events.rs` + `replay_floor.rs` — the event bus behind SSE (`sse_subscribe` in `sse.rs`) and the authorization floor
  of replay (ADR-0158). Live delivery holds each event once in a bus-wide window bounded by the larger of the two event budgets; the channels carry weak references, and `LiveReceiver` turns an expired one into a coalesced lag, which the SSE streams send as a `gap` (ADR-0169). Each change of an object's `$policy` or `$owner` records `$replay-floor`, the bus's `(epoch,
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
  (ADR-0156), and, on PostgreSQL, one the stream's own replay snapshot already covered. A late event is then held
  to the floor in `event_read_gate`, after the read check, and a withheld one reaches an exact stream as a floor
  `gap` only if the subscriber can read the topic (ADR-0158 D7).

Errors are RFC 9457 problem documents via `host/src/http_util.rs`. The practical surface is
documented in `docs/http-api.md`; when it changes, the vendored cheat-sheets under
`plugins/**/references/*.md` change in the same PR.
