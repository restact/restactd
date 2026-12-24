---
status: accepted
amends: [41]
summary: >-
  Feature targeted-invalidation: a ui+json invocation returns a host-observed, requester-filtered
  Restact-Read-Set header (32 paths / 2 KiB, else a Restact-Read-Set-Coarse ancestor), and SSE
  subscribers may opt in with ?scope=subtree to receive descendants' lifecycle events, read-gated
  per object, without an id line. Gaps: PostgreSQL drops subtree onDelete; no read set under process isolation.
---
# ADR-0083 — Targeted live-view invalidation (feature `targeted-invalidation`)

Amended by [ADR-0221](0221-site-checks.md): a response carries no `Restact-Read-Set` once a site preparation replaced the input of a frame of the
request.

Amended by [ADR-0157](0157-binary-writes-fire-hooks-and-events.md): binary writes reach subtree subscribers. Amended by [ADR-0158](0158-sse-replay-authorization-floor.md): a subtree delivery decided after an authorization change that followed the event's publish is suppressed (Chris, 2026-11-18).
Amended by [ADR-0159](0159-ondelete-carries-its-pre-delete-read-set.md): an `onDelete` carries its pre-delete read set for the subtree gate, and the ring no longer keeps its attributes.

## Context

A client rendering a live view needs **block-scoped repaint**: when object X changes, repaint only
the blocks whose render depended on X, preserving cursor and selection in the focused block. Two
gaps prevent it over the existing SSE bus ([ADR-0039](0039-lifecycle-hooks-and-events.md)):

1. **Targeted events exist, on unreachable topics.** The host auto-publishes a lifecycle event on
   every committed write from both write paths (data-plane PUT/DELETE, and a verb's object
   capability) with payload `{event, object, subject}`, but to the **written object's own topic**,
   and topic matching is exact (`events.rs`). A rendering client caps its subscriptions per page
   (`page.subscribe` sanctions the cap, [ADR-0059](0059-ui-catalog-v0.3-subscribe.md)), so it holds
   one anchor subscription and cannot subscribe per block. The gap is **reachability**, not the
   absence of targeted events.
2. **The client cannot know what a view read.** A table-embed block reads the table and its rows; a
   relation column reads a second table. Even with a target it cannot map "X changed" to "these
   blocks are stale".

Spec versus host behavior diverge here. The draft makes auto-publish a **MAY**, scoped to data-plane
mutation, and fixes only the three event *names* (`onCreate`, `onChange`, `onDelete`) — **no payload
shape is specified**. The `{event, object, subject}` payload is real host behavior that no client
may rely on until it is normative. The fix is not a new event vocabulary: it is making the
already-targeted lifecycle events reachable from the one subscription a page holds, plus telling
the client what each view read. The normative wire contract now lives in the Events draft (§"The read set
of an invocation" and §Delivering events to clients (SSE)); this record keeps the decisions and the why.

## Decision

Two additive halves, both advertised by one discovery token, **`targeted-invalidation`** (omitted
when eventing is disabled, like `event-subscriptions`).

### 1. A host-computed read set, returned as response headers (half 1)

On any invocation whose response is `application/vnd.restact.ui+json`
([ADR-0056](0056-presentation-verbs.md)) the host emits `Restact-Read-Set: <path>[, <path>]*` — the
object paths the invocation **actually read** through the object capability (every accessor:
`get`, `get-at`, `get-bytes`(`-at`), `shape`(`-at`), and the `query` fast path of
[ADR-0071](0071-verb-object-query.md)). Mechanism: `observe_read` calls in `wasm_exec/data.rs` feed
the request context; `read_set_headers` in `invoke.rs` builds the headers.

- **Host-observed, not verb-declared.** A verb-declared set is forgeable-by-omission (one lazy
  declaration under-invalidates forever) and would need every view verb migrated. Observation is
  correct by construction, covers all deployed verbs, and needs no WIT change. A verb-side
  override was dropped: it reintroduces the forgeability.
- **A header, not a document field.** The catalog document is verb-authored, untrusted output
  (ADR-0056's trust boundary): the host never injects host-asserted metadata into it and the
  client never reads invalidation scoping out of it. Both headers are added to
  `Access-Control-Expose-Headers`.
- **Disclosure filter, applied first.** The emitted set contains only paths the **requesting
  principal** could read directly (the same existence plus object-level `$policy.read` gate the
  data plane's `GET` uses, `Executor::object_directly_readable`) — not the runtime principal of a
  `runs_as=owner` invocation ([ADR-0044](0044-runs-as-owner.md)). Otherwise the header would
  disclose the existence and path of objects the view read under the owner's authority. Cost: for
  such a caller the view under-invalidates and rides the coarse ladder (reconnect, `gap`, poll) —
  staleness, never a leak.
- **Bounds and overflow.** At most **32 paths and 2 KiB**, whichever binds first (reverse proxies'
  default header ceilings are 4-8 KiB). On overflow the host emits **instead**
  `Restact-Read-Set-Coarse: <path>`, the deepest common ancestor of the already-filtered set — a
  plain, grammar-valid object path meaning "any change under this path invalidates this view". The
  coarse/exact distinction lives in the header **name**, never in the value's grammar (a `<prefix>/*`
  form fails the path rule, so a validating client would drop it and silently not invalidate).
  The ancestor is computed over the **filtered** set only, so an unreadable subtree cannot surface
  via the prefix. Never a truncated list. If the filtered set spans disjoint roots (no common
  segment) the header is omitted.
- **Recording rules.** An empty read set emits no header (the grammar has no empty form). An
  idempotent action replay emits none (no invocation ran). `get-at` and `get-bytes` record
  regardless of the read's own outcome (the verb named that path); a `query` row is recorded only if
  it survives the query's ACL and predicate. An internal collector valve (`MAX_TRACKED_READS =
  4096`) flips a `capped` flag that drops **both** headers: a coarse ancestor over a known-partial
  set could be too narrow and silently under-invalidate.

### 2. Subtree-scoped delivery of the lifecycle events, opt-in per connection (half 2)

No new event name. Under the token:

- **Auto-publish is REQUIRED** on every committed object write and delete, through the data plane
  or a verb's object capability (the draft's MAY sentence would let a host skip verb writes).
- **The payload MUST be a JSON object carrying at least `object`** — the written path, the target
  identifier the feature turns on. `subject` stays a MAY (no new principal disclosure is mandated).
  The payload is unchanged on this host.
- A client opts in with `?scope=subtree` on the SSE subscribe request (the bare-object `GET` with
  `Accept: text/event-stream`). On an opted-in connection to topic `T`, a committed write to any
  path **under** `T` delivers that write's own lifecycle event (`object` = the target). An
  unrecognized scope value behaves as no scope. The three lifecycle names (plus `gap`) remain the
  only names, with semantics byte-untouched for non-opted-in connections; an opted-in subscriber
  tells "T itself" from "a descendant" by `object`.
- **Subtree-delivered frames MUST omit the SSE `id:` line.** Event ids are process-global
  (`events.rs`), so a descendant's frame typically carries a higher id than `T`'s own pending
  events; with an `id:` it would overwrite the browser's last-event-ID buffer and the next
  reconnect would replay `T`'s ring past `T`'s own undelivered events, silently, with no `gap`.
  Omitting `id:` (WHATWG: the buffer updates only when an `id` is present) keeps the cursor on `T`'s
  own stream. Consequence: subtree deliveries are **not replayable and never copied into
  ancestors' rings**; after a reconnect the client does one coarse refresh, then resumes targeted
  mode. The draft's "each event carries a monotonic id" and "retained events" sentences are scoped
  to the topic's **own** events accordingly.
- **Unreadable writes are SUPPRESSED, never coarsened.** The draft already mandates that a client
  that could not `GET` an object MUST NOT receive its events. A topic grant can be broader than
  per-object grants under it, so the host applies the read gate **per delivered object, against the
  subscribing principal**, checked against the *written* path and never the anchor; a suppressed
  event renders no frame. A coarsened stand-in would be a new channel leaking write timing and rate
  for unreadable objects.
- **The `onDelete` read-gate pin: the gate evaluates the PRE-DELETE policy state** (the gate a `GET` just before the
  delete would have faced): the object's own `$policy` if it carried one, else the nearest marked
  governing anchor ([ADR-0062](0062-prefix-inherited-object-policy.md)) as of that instant, else the
  global default. Post-delete evaluation would suppress the event toward a subscriber the object's
  own policy admitted yesterday (a ghost block); anchor fallback would leak the deletion to
  principals who could never read an object whose own policy was tighter than its anchor. For the
  inherited case the two candidates agree.

**Mechanism (the host's choice; the ADR constrains observable behavior only).** An ancestor walk at
publish time: `EventBus` keeps a per-topic `subtree_tx` broadcast channel, separate from the
exact-match `tx`, and a publish walks the written path's ancestors (`ancestors_of`, segment-bounded,
deepest first), forwarding the RAW event to any ancestor with a subtree subscriber. It costs one
hash miss per ancestor while nothing has opted in and has no silent-loss mode. The alternative, the
lossy bounded global `tap` of ADR-0045, was rejected: a lagging receiver silently misses events with
no gap signal, the exact staleness this feature removes. `EventBus` stays principal-agnostic; the
per-connection read gate runs in `sse_subscribe` (`sse.rs`) at render time:
`object_directly_readable` for `onCreate`/`onChange` and `object_readable_from_snapshot` for
`onDelete`. The pre-delete snapshot is captured by `object_delete` inside the delete's own per-key
lock and rides the internal `Event` as `delete_pre_attrs: Option<Arc<BTreeMap<..>>>`, which is
`#[serde(skip)]`: in memory only, never on the wire, the durable log or any ring. Frames render via
`event_to_sse_no_id`. An opted-in connection funnels a subtree's volume through one bounded
channel, so it hits `gap` more often than an exact-topic subscriber.

## Alternatives considered

- **A server-side per-client read-set registry:** most precise, but per-connection server state
  with lifetime/GC semantics and a registration handshake for a delta the prefix rule already
  captures at page scale.
- **A verb-declared read set:** forgeable by omission, needs N-verb migration, and puts
  host-interpreted scoping data inside untrusted documents.
- **Per-object topics with client fan-out:** blows the client topic cap by design.
- **A new `invalidate` event name:** adds to a vocabulary clients pin as fixed, drops the
  create/change/delete distinction, and misdescribes the gap (delivery scope plus payload
  normativity, not vocabulary).
- **Delivered-but-coarsened events for unreadable writes:** violates the draft's read-gate MUST NOT
  and discloses write timing.
- **Payload-bearing events** (the new value in `data`): out of scope.
- **Excluding all authority-switched reads from the read set:** strips targeted invalidation from
  every `runs_as` view for every caller, including fully entitled ones.

## Consequences

- Block-scoped repaint becomes possible from one anchor subscription per page; a client falls back
  to whole-view refresh when the token is absent. Non-opted-in clients, old verbs and old hosts see
  byte-identical behavior: zero change without the double opt-in (token probed plus parameter sent).
- The draft's eventing section carries the token-scoped pinning: auto-publish REQUIRED on both write
  paths, the `object` payload floor, `?scope=subtree`, the `id:`-omission MUST, the replay-sentence
  scoping and the two headers with their bounds.
- Tests are the source of truth (`events::tests` for the ancestor walk and `delete_pre_attrs`,
  `http_tests` for the headers, scope opt-in, suppression and the `onDelete` gate,
  `invoke::tests` for bounds and ordering, `scripts/lifecycle-test.sh`).

## Channel reach

HTTP only. The read-set headers and `?scope=subtree` exist on the HTTP/SSE surface; the MCP bridge
does not consume them.

## Residual risk

- **PostgreSQL drops every subtree `onDelete`.** `Event.delete_pre_attrs` is `#[serde(skip)]` and
  the PostgreSQL LISTEN loop rebuilds events from rows, so the pre-delete snapshot is lost and the
  gate fails closed: a subtree subscriber on PostgreSQL never receives a descendant's `onDelete`
  (ADR-0110 Residual 1; restact#219). The "admit yesterday's reader" guarantee holds on the
  in-memory and filesystem backends only, a store-parity gap.
- **No read set under `RESTACT_ISOLATION=process`.** A verb's object reads happen in the worker
  subprocess and never reach the parent's request context, so the read-set headers are always
  empty there while the token is still advertised. The draft's "omit when observation is
  incomplete" clause technically covers it, but it breaks backend parity. Process-isolated hosts
  get no targeted invalidation until the collector rides the worker IPC.
- Subtree deliveries are not replayable; a `runs_as` view whose visible output derives from
  objects the caller cannot read goes stale until the poll heartbeat or reconnect.

## References

- [ADR-0039](0039-lifecycle-hooks-and-events.md) — lifecycle auto-publish and the SSE surface;
  [ADR-0045](0045-schedules-and-subscriptions.md) — the global tap;
  [ADR-0056](0056-presentation-verbs.md) — the ui+json media type;
  [ADR-0059](0059-ui-catalog-v0.3-subscribe.md) — `page.subscribe` and the anchor-topic pattern;
  [ADR-0044](0044-runs-as-owner.md); [ADR-0062](0062-prefix-inherited-object-policy.md);
  [ADR-0071](0071-verb-object-query.md); ADR-0110 (Residual 1).
- Events draft §Publishing events, §Delivering events to clients (SSE) and
  §"The read set of an invocation".

## Amendment (2026-11-05, restact/restact#64): where the read-set requirement lives

The spec split moved the read-set requirements to the events draft, whose "The read set of an
invocation" defines `Restact-Read-Set` and `Restact-Read-Set-Coarse` for a server that advertises
`targeted-invalidation`. The core draft's "Extension specifications" section keeps the two names
reserved and says a server MUST NOT emit either unless it advertises that token, which binds even a
server that implements the feature without advertising it. The reference host emitted the headers with
eventing off, when it withholds the token; restactd#1100 gates the emission on the same predicate as
the advertisement.
