# ADR-0083 — Targeted live-view invalidation (feature `targeted-invalidation`)

- Status: proposed (half 1 implemented and verified 2026-08-07; half 2 — subtree-scoped event
  delivery — is NOT yet implemented, and the `targeted-invalidation` discovery token is gated on
  BOTH halves per this ADR's own text, so it is still withheld. Status stays `proposed` until half
  2 lands too; see the amendment at the end of this file for what half 1 shipped and where.)
- Date: 2026-08-07

## Context

This is item (c) on this repo's own deferred list (DEFERRED.md, the presentation-verbs/ADR-0056
row): *"targeted live-view invalidation — a view declaring the objects it reads so the host pushes
a scoped re-render over the existing SSE bus ([ADR-0039](0039-lifecycle-hooks-and-events.md))"*,
with the implementation sketch *"a read-set declaration threaded from invoke into the event tap."*
The downstream consumer (tabularasa) now needs it — its next milestone (M16, concurrent editing)
requires **block-scoped repaint**: when object X changes, repaint only the blocks whose render
depended on X, preserving cursor/selection in the focused block — and this ADR files the concrete
wire shape as a proposal. It builds on the row's framing but **departs from its wording in one
deliberate place** (host-observed, not verb-declared; argued below).

Precision about what is spec and what is host behavior matters here, because they diverge:

- The protocol draft makes auto-publish a **MAY**, scoped to data-plane mutation, and normatively
  fixes only the three event *names*: *"A server MAY additionally **auto-publish** a system event
  to an object's topic when that object is mutated through the data plane … A server that
  auto-publishes these system events MUST name them after the corresponding lifecycle hooks:
  `onCreate`, `onChange`, and `onDelete`"* (`spec/draft-byrd-restact-protocol-00.md`,
  §Publishing events). **No payload shape is specified anywhere** (verified across that section,
  [ADR-0039](0039-lifecycle-hooks-and-events.md), and `spec/concepts.md`).
- The reference host, meanwhile, auto-publishes on **every** committed write from **both** write
  paths — data-plane PUT/DELETE and a verb's object capability — with payload
  `{event, object, subject}` (`host/src/wasm_exec.rs`, `on_object_write`/`on_object_delete`), to
  the **written object's own topic**; topic matching is exact (*"a topic is an object path"* —
  `host/src/events.rs`; subscription is a `HashMap` lookup).

So the `{event, object, subject}` payload is real but *undocumented* — and the consumer's own
compliance rule forbids consuming an undocumented host quirk, which is exactly why this ask must
make the target field normative rather than merely "start reading it". What the ask does **not**
touch is *new* payload semantics — no object data, no diffs, no presence.

### The problem, concretely

The consumer's whole-view refetch-on-event is fine at current page scales; block-scoped repaint
exposes two gaps, stated against the host as it is at `f2c3eec`:

1. **Targeted events already exist — on unreachable topics.** The per-object auto-published
   events carry a target (`object`), but they land on each written object's own topic, and topic
   matching is exact. A rendering client caps its subscriptions per page (the consumer's client
   holds **one** anchor subscription per page — its ADR-0006; the registry's own `page.subscribe`
   sanctions the cap, [ADR-0059](0059-ui-catalog-v0.3-subscribe.md) "MAY cap, MUST honor the
   first valid entry"), so it cannot subscribe per-block. The events a page *can* reach —
   verb-published events on the anchor topic, the anchor-topic pattern that exists precisely
   because matching is exact — are the ones that carry no target. The gap is **reachability**,
   not the absence of targeted events.
2. The client cannot know which *other* objects a view's render depended on (a table-embed block
   reads the table object and rows; a relation column reads a second table) — so even with a
   target it cannot map "X changed" to "these blocks are stale".

The natural shape of the fix is therefore not a new event vocabulary — it is making the
already-targeted lifecycle events **reachable** from the one subscription a page holds, plus
telling the client what each view read.

## The ask

Two additive halves, both gated by one discovery feature token, **`targeted-invalidation`**.

### 1. A host-computed read-set, returned as a response header

On any invocation whose response is `application/vnd.restact.ui+json`
([ADR-0056](0056-presentation-verbs.md)), the host emits:

```
Restact-Read-Set: <path>[, <path>]*
```

— the object paths the invocation **actually read**, as observed by the host through the object
capability (including the `verb-object-query` fast path, [ADR-0071](0071-verb-object-query.md)).

**Disclosure filter, applied first.** The emitted set contains only paths the **requesting
principal** could read directly. This matters because of `runs_as=owner`
([ADR-0044](0044-runs-as-owner.md)) and registrant-authority frames
([ADR-0039](0039-lifecycle-hooks-and-events.md)/[ADR-0045](0045-schedules-and-subscriptions.md)):
a view may read objects under the *owner's* authority that the caller cannot — an unfiltered
read-set would hand the caller the existence and full path of every such object (concretely: the
consumer's roadmap stores secrets as tight-policy objects; a workspace editor rendering a page
whose verb consults one must not receive the secret's path in a header). The host already
evaluates per-object read policy on every access, so the filter re-uses the same check against
the requester's principal. Chosen over the blunter alternative — excluding **all**
authority-switched reads — because that would strip targeted invalidation from every `runs_as`
view for *every* caller, including ones fully entitled to the paths; per-requester filtering
prices the same (one policy evaluation per emitted path) and only degrades exactly the callers
who couldn't read the object anyway. Cost, stated honestly: for such a caller the view
under-invalidates on owner-read objects, and their repaint rides the coarse ladder
(reconnect/`gap`/poll) instead — staleness, never a leak.

**Bounds and overflow.** At most **32 paths and 2 KiB of header value, whichever binds first**
(realistic workspace paths run 40–60 bytes, so 32 paths ≈ 1.5–2 KiB; reverse proxies are the
documented downstream deployment shape and default header-size ceilings sit at 4–8 KiB, so the
read-set must never crowd that budget). On overflow the host emits, **instead**:

```
Restact-Read-Set-Coarse: <path>
```

— the deepest common ancestor of the (already-filtered) set: a plain, grammar-valid object path
meaning "any change under this path invalidates this view". The coarse/exact distinction lives in
the **header name**, never in the value's grammar: an earlier consumer draft spelled overflow as
`<prefix>/*`, which fails the registry's own path rule (no `*` in the path grammar) — a client
validating header values (as it must; both values are server-sent data) would drop it and
silently degrade to **no** invalidation, inverting the intent. Ordering is load-bearing: the
coarse ancestor is computed over the **filtered** set only, so an unreadable subtree can never
surface via the prefix either. Never a truncated list that silently under-invalidates.

**Host-observed, not verb-declared — the one place this ask departs from the deferred row's
wording, deliberately.** A verb-declared read-set (a document field, or a WIT call) is
forgeable-by-omission: one lazy or buggy declaration silently under-invalidates forever, and
every existing view verb needs migration before any client benefits. Host observation is correct
by construction, covers all deployed verbs on day one, and needs no WIT change. It still *is* the
row's "read-set threaded from invoke into the event tap" — the host does the declaring on the
verb's behalf. (A verb-side override was considered and dropped from v1: it reintroduces the
forgeability the host channel avoids; add later only if a real verb needs to widen its declared
set beyond what it reads, which no known consumer does.)

**A header, not a document field.** The catalog document is verb-authored, untrusted output
(ADR-0056's trust boundary); the host must never inject host-asserted metadata *into* it — and
the client must never trust invalidation scoping read *out* of it. Host-asserted metadata rides
host-owned channels; the response-header precedent is exactly PR #51's cache headers on binary
object GETs (host-only, response headers only).

### 2. Subtree-scoped delivery of the lifecycle events, opt-in per connection — with the target field made normative

No new event name. This half widens **where** the lifecycle events are delivered and pins **what**
they carry — because today's payload is host behavior, not spec. Under the
`targeted-invalidation` token:

- **Auto-publish becomes REQUIRED**: a host advertising the token MUST auto-publish the lifecycle
  event on every committed object write and delete — whether through the data plane (direct
  PUT/DELETE) or a verb's object capability (`object.set`/`set-at`). The narrower "data plane"
  phrasing of the draft's existing MAY sentence would let a compliant host skip verb writes
  entirely — and the driving consumer's workload is nothing *but* verb writes. (A host with
  eventing disabled simply omits the token — the existing `event-subscriptions` idiom.)
- **The `object` field becomes REQUIRED**: the auto-published payload MUST be a JSON object
  carrying at least `object` — the written path, the target identifier this whole feature turns
  on. The event name stays on the SSE `event:` line as today (a payload `event` field remains a
  host's own business). **`subject` stays a MAY**: forcing principal disclosure into the
  normative payload is a bigger decision than this ask needs, and no consumer of this ask reads
  it.
- **Zero new fields in this host's implementation**: `wasm_exec.rs` already emits
  `{event, object, subject}` — for the reference host the payload half of the ask is
  documentation catching up with shipped behavior, not code.
- A client opening an SSE subscription to topic `T` (the bare-object `GET` with
  `Accept: text/event-stream`, ADR-0039) may opt in with a query parameter (`?scope=subtree`) on
  the subscribe request.
- On an opted-in connection, when a write to any path **under** `T` commits — via a verb or a
  direct PUT, both already covered by auto-publish — the host delivers the write's own lifecycle
  event (`onCreate`/`onChange`/`onDelete`, `object` = the target) to that connection as well.
- The three lifecycle names (plus `gap`) remain the **only** names, with semantics byte-untouched
  for non-opted-in connections. An opted-in subscriber disambiguates "T itself" from "a
  descendant of T" by the payload's `object` field — no name-space growth.

**Subtree-delivered frames MUST omit the SSE `id:` line.** Not a nicety — a correctness
requirement, because the naive alternative silently corrupts replay: the host's event ids are
**process-global** (`host/src/events.rs` — one `fetch_add` counter across all topics; *"`seq` is
a process-global monotonic id used as the SSE event id and the replay cursor"*), every frame is
stamped with them (`host/src/lib.rs`, `.id(ev.seq.to_string())`), and reconnect replay filters
`T`'s own ring by `seq > after`. A descendant's frame therefore typically carries a **higher**
seq than `T`'s own pending events; per WHATWG EventSource semantics it would overwrite the
browser's last-event-ID buffer, and the next reconnect would replay `T`'s ring *past* `T`'s own
undelivered events — silently, with no `gap` frame. Omitting `id:` on subtree-delivered frames
closes this by the same WHATWG rule (the buffer updates **only** when an `id` field is present):
the cursor keeps tracking `T`'s own stream and replay stays exactly correct. Consequence, priced:
subtree deliveries are **not replayable** — real and bounded, not incidental — so after a
reconnect the client does one coarse refresh, then resumes targeted mode; that refresh becomes an
*optimization* of freshness, not a crutch replay correctness leans on. One draft sentence needs a
scoping clause — in **both** halves: *"Each event carries a monotonic id"* becomes "each of the
topic's **own** events …", and the replay half (*"a client MAY request **replay** of retained
events it missed"*) must scope "retained events" the same way, or an implementer will still
conclude subtree deliveries replay (they are never retained on the subscribed topic and never
replay). Called out here so this ADR prices it rather than an implementer discovering it.

**This is new matching machinery, priced as such — and the bus already has a relative.** The bus
resolves a publish to exactly one topic by exact `HashMap` lookup, but it also already carries a
**global tap** built for "observe every topic": `events.rs`'s `tap` broadcast channel +
`tap_subscribe`, fed on every publish, added for ADR-0045's subscription-delivery loop. Two
candidate mechanisms, trade stated:

- **Ride the tap**: a delivery loop reads `tap_subscribe()` and matches each event against
  opted-in connections. Publish path untouched (attractive to a maintainer), but the tap is a
  **lossy** bounded broadcast (`broadcast::channel(256)`) — a lagging receiver is overrun
  silently by design (tokio broadcast: the slow receiver observes `RecvError::Lagged` and the
  skipped events are gone; `send` itself only errors when no receiver exists at all, so the
  publish path never learns), and a burst turns into *missed invalidations with no gap signal* —
  the exact silent-staleness failure this feature exists to remove. Choosing it obligates
  converting receiver lag into a per-connection `gap`.
- **Ancestor-walk at publish time**: keep a map of opted-in topics; on each commit walk the
  written path's ancestor prefixes (bounded by path depth — single-digit for every real workspace
  path), O(depth) hash lookups per commit, zero per-connection scans, no drop path, zero cost
  while nothing has opted in.

**Recommendation: the ancestor-walk**, because it has no silent-loss mode and its cost is bounded
and off until used; the tap remains a legitimate implementation if its lag is made loud (`gap`,
not drop). Either way, **this ADR constrains observable behavior, not the host's internals.**
Honest per-connection cost under both: an opted-in connection funnels a whole subtree's event
volume through one bounded broadcast channel, so it will hit `gap` (and the coarse refresh) more
often than an exact-topic subscriber — inherent to concentrating N objects' traffic on one
stream.

**Disclosure: unreadable writes are SUPPRESSED — and the draft already mandates it.** The SSE
surface is *"read-gated by the same authorization as reading the object … a client that could not
`GET` the object's representation MUST NOT receive its events"*
(`spec/draft-byrd-restact-protocol-00.md`, §Delivering events to clients). Subtree delivery just
applies that existing MUST NOT per delivered object: a topic grant can be broader than per-object
grants under it (subscribe authority on an anchor does not imply read authority on every
descendant — the consumer's roadmap secrets are exactly such objects), and when the subscribing
principal cannot read the written path, the opted-in connection receives **nothing** for that
commit. An earlier consumer draft delivered a coarsened event instead, arguing it disclosed
nothing new — wrong twice over: against the bus semantics (under exact-match topics a subscriber
of `T` learns of a descendant write only when a verb *chooses* to publish to `T`, so an
unconditional coarsened tick would be a **new** channel disclosing write timing/rate for
unreadable objects, with a sharpening asymmetry — readable ⇒ exact path, unreadable ⇒ still a
tick), and against the MUST NOT above. Suppression's functional cost is small and largely
coherent with half 1: under the **exact** read-set header, the filter already removed unreadable
paths from the client's matching tables, so a delivered event for one could never have matched a
block anyway (under the **coarse** header the client matches anything below an ancestor, so a
suppressed event there *would* have matched — suppression still stands regardless, on the MUST
NOT, but the coherence argument carries only the exact case). The one real loss is a `runs_as`
view whose *visible output* derives from objects the caller cannot read — for that caller it goes
stale until the poll heartbeat/reconnect, the documented degradation ladder. Per-delivery cost:
one read-policy evaluation against the subscriber's principal, the same check the host runs on
every direct read.

**One edge this ADR must pin before implementation: the read-gate against a deleted object.**
`onDelete` is gated like the others, but by the time the gate runs the object is gone. Under
prefix-inherited policy ([ADR-0062](0062-prefix-inherited-object-policy.md)) the common case is
fine — the policy lives on the surviving anchor, so the gate resolves. But an object that carried
its **own explicit `$policy`** has taken its policy with it: a fail-closed gate then suppresses
the `onDelete` toward a subscriber who could legitimately read the object yesterday — they never
learn a readable block was deleted, and a targeted client renders a ghost until coarse refresh.
The ask: pin how the gate resolves for deletes (evaluate against the pre-delete record, or fall
back to the governing anchor) — either is workable; unpinned, hosts will diverge on exactly the
event most visible to users.

**Descendant deliveries are not persisted in the subscriber's topic ring.** The events remain
persisted where they always were — the **written object's own ring** — but they are not copied
into ancestors' rings. Copying them in would evict the entries old clients replay by
`Last-Event-ID`, manufacturing gaps for clients that never opted in; and the `id:`-omission rule
above already commits subtree deliveries to being non-replayable. `gap` semantics are unchanged.

### Backward compatibility

- **Old clients**: a client that never sends `?scope=subtree` gets byte-identical behavior — same
  events, same rings, same replay; nothing new is computed on its behalf. Response headers are
  ignored by clients that don't read them. Zero behavior change without double opt-in (token
  probed + parameter sent).
- **Old verbs**: none change; the read-set is host-observed, and the lifecycle events are
  host-emitted (already shipped in this host; made REQUIRED-under-token for any other host that
  wants to advertise the feature).
- **Old hosts**: the token is absent from discovery; clients keep today's whole-view refresh. A
  spec-compliant host that never implemented auto-publish (it is a MAY) simply never advertises
  the token — the pinning is scoped under the token, so no existing host becomes retroactively
  non-compliant.
- **No event-vocabulary change**: clients listening for the fixed lifecycle names keep working on
  both sides of the opt-in — the consumer's own fixed-event-names invariant survives without
  amendment, which a new `invalidate` name would not have allowed.

### What the consumer minimally needs

1. `Restact-Read-Set` on ui+json responses, block-granular (its per-block view responses each
   carry their own set).
2. Subtree-scoped delivery on the existing **page anchor** subscription (one topic per page — no
   new topic budget), with the target read from the **now-normative** `object` field — the
   normativity is itself a minimal need: without it, consuming the field is reliance on an
   undocumented host quirk, which the consumer's compliance rule forbids — firing for direct PUTs
   as well as verb writes (auto-publish covers both, and becomes REQUIRED under the token).
3. Discovery gating so its client falls back to current behavior when the token is absent — the
   consumer treats the feature as optional forever, per its compliance rule.
4. Nothing else: no new event names, no new topics, no ring format change, no client-declared
   subscriptions-to-objects — and no new payload field on this host (the normative pinning
   documents what it already emits). `subject` is not part of this ask's needs and stays a MAY —
   no *new* principal disclosure is proposed, since this host's auto-publish has carried it
   per-object since ADR-0039.

The consumer also records (its side, not this repo's): both header values and the payload's
`object` path are server-sent data its client will validate against its own path grammar before
any use — which is exactly why the coarse header carries a plain path, not a wildcard form the
grammar would reject.

## Alternatives considered

- **Server-side per-client read-set registry** (client registers a view instance; host matches
  every write against stored read-sets and pushes to exactly the affected clients). Most precise,
  but introduces per-connection server state with lifetime/GC semantics, a registration
  handshake, and a new resource class — a large surface for a delta the prefix rule already
  captures at page scale. Lost on surface-to-benefit.
- **Verb-declared read-set** (a document field or a WIT call — the deferred row's own wording).
  Lost as argued above: forgeable-by-omission, N-verb migration, and it puts host-interpreted
  scoping data inside untrusted documents.
- **Per-object topics + client fan-out.** Lost: blows the client topic cap by design, and the
  anchor-topic pattern (ADR-0059) exists because it lost once already.
- **A new `invalidate` event name** (the consumer's own earlier shape). Lost on three grounds: it
  adds a name to a vocabulary the consumer pins as fixed (its four-names invariant would need
  amending — a cost the lifecycle-event shape avoids entirely); it drops the
  create/change/delete distinction those names carry for free; and it misdescribes the ask — the
  missing piece is delivery scope plus payload normativity, not vocabulary. (An earlier revision
  also argued it "duplicated an existing payload schema" — overstated: that schema is host
  behavior, not spec, which is exactly why this ask pins the `object` field rather than citing
  it.)
- **Delivered-but-coarsened events for unreadable writes** (the consumer's own earlier disclosure
  treatment). Lost twice: its "discloses nothing new" justification was false against exact-match
  topic semantics, and it violates the draft's existing read-gate MUST NOT — see the suppression
  paragraph above for the full argument.
- **Payload-bearing events** (ship the new value in `data`). Explicitly out of scope by the
  consumer's own ruling — payload-bearing SSE is a documented seam for a future project, not this
  ask.

## Consequences if accepted

- The spec's eventing section gains, under the token: the auto-publish REQUIRED sentence (both
  write paths), the `object`-REQUIRED payload floor (`subject` stays MAY), the `?scope=subtree`
  parameter, the `id:`-omission MUST for subtree-delivered frames, the two replay-sentence
  scoping clauses, the read-gate applied per delivered object (suppression), and the pinned
  `onDelete` gate resolution. Plus the two response headers with their bounds (32 paths / 2 KiB,
  coarse = deepest common ancestor of the filtered set, never truncated, never a wildcard).
- For the reference host: the payload half is documentation catching up with shipped behavior;
  the new work is the read-set observation/filter/header and the subtree matching (recommended:
  ancestor-walk at publish time) with the per-object read-gate on delivery.
- The consumer schedules its dependent milestone (M16) on this landing; its client work is gated
  on the discovery token either way.
- Test surface: existing SSE replay/`gap`/ring tests must stay green byte-identical for
  non-opted-in connections; new tests cover the double opt-in, the id-omission rule under
  reconnect, suppression against an unreadable descendant, the coarse-header overflow path
  (filter-before-ancestor ordering), and the `onDelete` gate edge.

## Consequences if declined

Also fine, and worth stating so the record is honest: the consumer's whole-view refetch keeps
working at current scales, its concurrent-editing milestone ships with coarser repaint (cursor
preservation degrades to heuristics), and DEFERRED.md item (c) stays open with this ADR as the
recorded shape any future attempt should start from — or amend with reasons.

## References

- DEFERRED.md, the presentation-verbs row, item (c) — the origin of this ask.
- [ADR-0039](0039-lifecycle-hooks-and-events.md) — lifecycle auto-publish + the SSE surface;
  [ADR-0045](0045-schedules-and-subscriptions.md) — the global tap and the subscription-delivery
  loop; [ADR-0056](0056-presentation-verbs.md) — presentation verbs and the ui+json media type;
  [ADR-0059](0059-ui-catalog-v0.3-subscribe.md) — `page.subscribe`, the topic cap, and the
  anchor-topic pattern; [ADR-0044](0044-runs-as-owner.md) — the authority switch the disclosure
  filter exists for; [ADR-0062](0062-prefix-inherited-object-policy.md) — the anchor policy the
  `onDelete` gate edge turns on; [ADR-0071](0071-verb-object-query.md) — the query fast path the
  read-set observation must cover.
- `spec/draft-byrd-restact-protocol-00.md` §Publishing events (the auto-publish MAY + the three
  names) and §Delivering events to clients (the read-gate MUST NOT, the monotonic-id/replay
  sentence this ask scopes).
- `host/src/events.rs` (exact-match topics, the process-global `seq`, the bounded `tap`),
  `host/src/wasm_exec.rs` (`on_object_write`/`on_object_delete`, the `{event, object, subject}`
  payload), `host/src/lib.rs` (`.id(ev.seq.to_string())`, the `gap` frame, the
  `text/event-stream` content negotiation the opt-in parameter rides).
- PR #51 — the host-owned response-header precedent (cache headers on binary object GETs).
- Consumer records (tabularasa): `docs/notes/upstream-ask-targeted-invalidation.md` (the approved
  ask this ADR files), `docs/plans/next-phase-roadmap.md` (the M16 consumer milestone and the
  ruling that scopes this ask to delivery + normativity, never new payload semantics).

## Amendment (2026-08-07) — half 1 implemented and verified; status stays `proposed`

Half 1 ("A host-computed read-set, returned as a response header") is implemented on `main` and
verified against `host/` at this commit. Half 2 (subtree-scoped event delivery, the `object`-field
normativity, the `onDelete` gate pin) is **not** part of this change and remains open. This repo
has no precedent for a two-part ADR where one part lands and the other doesn't (checked: every
prior "amend the status" case — e.g. ADR-0060, ADR-0071 — closed the WHOLE ask in one amendment),
so this amendment follows the closest precedent's FORM (a dated amendment + a verification table)
without flipping `Status`: the ADR's own text gates the discovery token on *both* halves, and
tabularasa's client work is gated on that token, so `proposed` — not `accepted` — is the state that
matches what a consumer can actually rely on today.

| Decision | Enforcement point | Verified |
|---|---|---|
| Header only on `application/vnd.restact.ui+json` responses | `host/src/invoke.rs` `produced_response_with_read_set`'s `is_presentation` check | ✅ `http_tests::read_set_header_present_on_ui_json_and_absent_otherwise` (identical reads, only the ui+json verb gets a header) |
| Host-observed, not verb-declared, through the `object` capability | `host/src/wasm_exec/data.rs`'s `observe_read` calls in `buffered_prop_read` (bound `get`), `object_get_at_in` (`get-at`, incl. the atomic-invocation read-your-writes branch), `object_get_blob` (`get-bytes`/`get-bytes-at`), `object_shape` (`shape`/`shape-at`), and the `query_objects_capped` row loop | ✅ `wasm_exec::data::tests::object_capability_reads_are_observed_when_a_request_context_is_live` (drives each surface directly) |
| The `verb-object-query` fast path (ADR-0071) is covered | Same `query_objects_capped` loop — shared by `object.query` and the data-plane listing; a no-op for the latter since it never runs inside a request context | ✅ `http_tests::read_set_exact_list_under_the_verb_object_query_fast_path`, `read_set_overflow_coarsens_to_the_deepest_common_ancestor` |
| Disclosure filter applied FIRST, against the REQUESTING principal (not a `runs_as=owner` invocation's runtime principal) | `host/src/invoke.rs` `read_set_headers` filters via `Executor::object_directly_readable`; the requesting principal is cloned in `invoke_op`/`invoke_action` BEFORE it moves into the blocking closure | ✅ `http_tests::read_set_disclosure_filter_hides_a_runs_as_owner_read_from_a_non_owner_requester` (a non-owner sees only the public path; the owner, same verb, sees both) |
| Bounds: ≤ 32 paths AND ≤ 2 KiB, whichever binds first | `MAX_READ_SET_PATHS` / `MAX_READ_SET_BYTES` in `invoke.rs` | ✅ path-count overflow: `http_tests::read_set_overflow_coarsens_to_the_deepest_common_ancestor` (40 rows); byte-bound overflow under 32 paths: `invoke::tests::read_set_headers_byte_bound_overflow_coarsens_even_under_32_paths` |
| Overflow → the deepest common ancestor of the FILTERED set; filter-before-ancestor ordering is load-bearing | `read_set_headers` filters, THEN calls `common_ancestor` | ✅ `invoke::tests::read_set_headers_disclosure_filter_drops_unreadable_paths` (an unreadable path never reaches ancestor computation) |
| Coarse value is a plain, grammar-valid path — never a wildcard, never a truncated list | `common_ancestor` returns a `/`-joined segment prefix or `None`; the coarse branch never emits the raw list | ✅ `invoke::tests::common_ancestor_of_siblings_and_of_a_single_path` |
| A header, not a document field | No change to `wasm_exec.rs`'s document assembly; the header is inserted in `invoke.rs` after the catalog bytes are already fixed | ✅ by construction (no catalog-emission code touched) |

**Elaborations made within the ADR's letter (not gap-filling a wrong contract — flagged per the
task's escalation rule and none of them needed it):**

1. **Empty read-set → the header is ABSENT, not an empty value.** The grammar
   (`<path>[, <path>]*`) has no empty form; a verb granted `object` but never reading through it
   emits neither header. Verified: `http_tests::read_set_header_absent_when_nothing_was_read`.
2. **An idempotent action replay emits no read-set header.** `IdemOutcome::Replay` resends a PRIOR
   invocation's stored bytes; no invocation ran this request, so there is no fresh read-set to
   report (and none is synthesized from the original one).
3. **An internal collector safety valve, `MAX_TRACKED_READS = 4096`, distinct from the ADR's own
   32-path emission bound.** Above it, `RequestContext::record_read` stops tracking individual
   paths and flips a `capped` flag; `read_set_headers` treats `capped` as "drop BOTH headers," not
   "coarsen" — a coarse ancestor computed from a KNOWN-PARTIAL set could be narrower than the true
   common ancestor, silently under-invalidating, which is exactly the failure this ADR exists to
   prevent. Not expected to bite any current view (needs thousands of distinct object reads in one
   invocation); logged to stderr if it ever does. Verified:
   `invoke::tests::read_set_headers_capped_omits_both_headers`,
   `request::tests::record_read_caps_at_max_tracked_reads_and_flips_capped`.
4. **No-common-ancestor edge.** If the FILTERED overflow set spans disjoint top-level roots (no
   shared path segment at all), there is no grammar-valid single path meaning "any of these" — the
   header is omitted rather than emitting an invalid/misleading value. Not expected in practice (a
   verb's reads are almost always rooted under its own bound object's tree). Verified:
   `invoke::tests::read_set_headers_no_common_ancestor_after_filtering_omits_the_header`.
5. **Disclosure semantics: "could read `path` directly" = the same existence + object-level
   `$policy.read` gate the data plane's `GET` uses to decide `200` vs `404`** (`object_read_allowed`
   over freshly-loaded attrs), not per-property visibility. An object that exists and passes the
   object-level gate counts as disclosable even if the requester's per-property view of it would
   render `{}` — matching "could `GET` it" rather than "could see every field of it." New method:
   `ExecCtx`/`WasmtimeExecutor`/`Executor::object_directly_readable`.
6. **Read-set scope = every `object`-capability accessor**, not only `get`/`get-at` (the two the
   ADR's prose names explicitly): `get-bytes`/`get-bytes-at` and `shape`/`shape-at` are included on
   the same "reads through the object capability" reasoning, since skipping them would
   under-invalidate any view that renders off a blob or an object's shape.
7. **A deliberate asymmetry in WHEN a path is recorded.** `get-at`/`get-bytes`(`-at`) record
   regardless of the read's own ACL/existence outcome (the verb named that exact path — even "is X
   there?" is a real dependency); a `query` row is recorded ONLY if it survives the query's own
   ACL + predicate filtering (a denied row's path is never disclosed to the verb at all, so there
   is nothing for the verb to have "read"). Both are then re-filtered by the disclosure step
   against the REQUESTING principal regardless.
8. **Under `RESTACT_ISOLATION=process`, the read-set is always empty today.** A verb invocation's
   object reads happen in the WORKER subprocess (a separate OS process with its own thread-local),
   never observable to the parent's `crate::request::current()` — the parent only sees the
   worker's final output bytes. This is the same "in-process for now" limitation the pre-existing
   `RequestContext` module doc already recorded for Accept-negotiation (ADR-0052 Phase 4); ADR-0083
   half 1 inherits it rather than introducing something new. Consequence: process-isolated
   deployments get no targeted invalidation from half 1 until the collector rides the worker IPC —
   a documented gap, not a silent one. `process_exec::tests::worker_invocation_round_trips_through_real_host_binary`
   stays green (the invocation itself is unaffected; only the read-set is empty in that mode).
9. **`Access-Control-Expose-Headers` extended** with `restact-read-set`/`restact-read-set-coarse`
   (`host/src/lib.rs`'s `cors_layer`), mirroring the existing `ETag`/`Location` entries — custom
   headers are not CORS-safelisted, so a cross-origin client could not otherwise read them.

No wasm/WIT surface changed (the read-set is purely host-observed, per the ADR's own "zero new
fields" framing) and no discovery token is advertised (per the ADR's "both halves, one token" text
— checked for an incremental-advertisement carve-out in the ADR text; there is none, so T16.1b
still owns flipping it on). Full test suite: `cargo test --lib` — 434 passed, 0 failed (16 of them
new to this change). `cargo clippy --all-targets -- -D warnings` clean. `cargo fmt --check` is not
a gate in this repo (`.github/workflows/ci.yml`'s own header note explains why); not run.
