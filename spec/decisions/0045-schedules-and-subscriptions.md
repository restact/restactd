# ADR-0045 — Schedules and topic subscriptions as registered resources

- Status: accepted
- Date: 2026-06-11
- Amended by: [ADR-0110](0110-verb-subscriptions-read-gate.md) (2026-10-05, proposed) — a
  subscription's topic is read-gated against the registrant: registration refuses a topic the
  requester cannot read with `404 not-found` (`403 forbidden` when only the subject-only registrant
  is refused), and every delivery is re-checked before the min gap, with a refused delivery
  skipped, logged and final (it takes the per-event claim), never retried. Feature token `verb-subscriptions-read-gate`.

## Context

[ADR-0014] fixed the model for server-initiated invocation and reserved the resource shapes
"specified later": **subscriptions and schedules are ordinary registered resources binding a topic
(or a recurrence) to a target verb**, run with the **registrant's attenuated authority** captured
at registration, billed to the registrant, each firing a distinct invocation under the usual
limits. [ADR-0039] shipped the convention-based half (lifecycle hooks + SSE); the *registered
resource* half stayed deferred (DEFERRED.md), so ambient autonomous activity still needed an
external process — the MOO demo's `bot.mjs` tails SSE and POSTs verbs from outside
(HOST-REQUESTS.md (a)). This ADR specifies and ships the remainder. Recurrence is **interval-only**
(no cron) to keep the core small; cron can layer on additively later.

## Decision

### Resource shape

Owner-scoped top-level collections, following the async-operations precedent (NOT object-scoped —
a registration binds to a *verb route*; object-scoping adds router complexity for nothing):

- `POST /v1/schedules` `{"target":"npc:tick","intervalSeconds":60}` → `201` + id
- `POST /v1/subscriptions` `{"topic":"rooms/tavern","target":"rooms/tavern:onSay","event":"say"?}`
  (the optional `event` filters by event name; absent → every event on the topic)
- `GET /v1/schedules` / `GET /v1/subscriptions` — the **caller's own** registrations only
- `GET`/`DELETE /v1/{schedules,subscriptions}/{id}` — owner-scoped; anyone else (and a missing id)
  gets `404` (absent-indistinguishable). Ids are counter + 128-bit-random (the operation-id rule).

Static routes, so they shadow objects literally named `schedules`/`subscriptions` (the `modules`
precedent). One persisted record type (`RegistrationRecord`, `registrations.json` beside
`deployments.json`, both stores) keeps the `Store` surface small.

### Registration validation (fail fast)

- The target must resolve to a deployed **action** (firings are side-effecting; the hook rule).
- The execute policy of the target is checked **against the synthesized registrant principal**
  (subject-only, `registrant_principal` — the same attenuation every firing will actually run
  with), not the registration request's full token — so registration accurately predicts firing:
  a role-gated target is refused `403` *now* rather than silently never firing.
- `intervalSeconds` ≥ `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` (default 10) — the per-schedule
  denial-of-wallet floor. A subscription topic must be an addressable object path.
- Per-tenant caps: `RESTACT_MAX_SCHEDULES` / `RESTACT_MAX_SUBSCRIPTIONS` (default 32) → `429`.
- M3: registration is a mutation — anonymous is refused `401` once any auth is configured.

### Firing

Both kinds fire **through the `Executor` seam** (`exec.invoke`, on the blocking pool under the
`wasm_limiter` permit like any HTTP invocation) — the load-bearing choice: authorization re-check,
limits, **quota debit to the registrant** (the principal `invoke` meters), and **process isolation**
(`RESTACT_ISOLATION=process` workers, captured-event republish) all apply with zero special-casing.
Pre-gated on the registrant's quota; errors logged + swallowed (the hook precedent). The payload is
host-constructed JSON (`{"event","schedule"/"subscription","target",…}` / the event's
topic/name/data/seq) — informational, granting nothing.

- **Schedules:** a ~1s sweep loop (`fire_due_schedules`, spawned once at startup). Due rule:
  `last_fired + interval <= now` → fire once and set `last_fired = now` — persisted per firing, so
  a restart resumes the cadence with **at most one catch-up firing, never a burst** of missed
  intervals. The first firing is one interval after registration (registering is not itself an
  invocation). Firings are serialized within a sweep (a slow target delays later schedules by at
  most its wall ceiling — acceptable at reference scale).
- **Subscriptions:** the event bus gains a **global tap** (a broadcast over every non-captured
  publish; worker-captured events reach it on parent republish, so isolation works for free). The
  delivery loop matches **exact topic** (+ the optional event-name filter; no ancestor-prefix
  matching in v1) and fires. Delivery is **live-only** — no replay of the ring on registration —
  and best-effort (a lagged tap logs how many events were skipped, like SSE).

### Loop bound (publish→fire→publish)

A subscription's target may itself publish (or trigger lifecycle auto-publish), re-entering the
tap. Rather than threading a hook-style depth counter through `WireRequest` and the captured-event
tuples (too invasive), each subscription has a **min-gap rate limit** (`RESTACT_SUB_MIN_GAP_MS`,
default 1000): a firing inside the gap is dropped and logged. Residual (recorded per ADR-0014's
security note): with no quota configured, a self-triggering subscription fires at ~1/gap forever —
bounded amplification, owner-billed, kill-switchable; the registrant quota is the cumulative bound.

### Kill switches & discovery

- `RESTACT_DISABLE_SCHEDULES` → no timer, registration `501`, `schedules` token omitted.
- The existing `RESTACT_DISABLE_EVENTS` already stops every publish; it also suppresses the
  delivery loop, refuses subscription registration `501`, and omits the `verb-subscriptions` token
  (named to avoid colliding with the SSE `event-subscriptions` token).
- Feature tokens: **`schedules`**, **`verb-subscriptions`**.

## Consequences

- The MOO demo's ambient NPC routines need no external process: `POST /v1/schedules
  {"target":"cockatoo:wander","intervalSeconds":300}` replaces `bot.mjs`'s timer half, and a
  subscription on the room topic replaces its SSE-tailing half.
- The registrant-authority synthesis is the shared `registrant_principal` (lifecycle hooks,
  runs-as-owner ADR-0044, and now registrations).
- `last_fired` persistence writes `registrations.json` once per firing — fine at reference scale
  (noted; a per-record store layout would amortize it if registration counts grow).
- Known divergence inherited from MOD-C2: under process isolation the firing itself meters
  correctly (the parent debits), but a hook fired *inside* the worker by the target's capability
  writes is under-counted, as for any invocation.
- Coverage: `schedules_and_subscriptions_register_and_fire` (in-crate: validation matrix,
  owner-scoping, deterministic firing via the `fire_due_schedules`/`deliver_event` test seams,
  event filter, min-gap, delete-stops-firing), `scripts/schedule-test.sh` (black-box: live timer
  firing, burst-free restart resume, subscription delivery via auto-publish, kill switch, M3 +
  owner scoping, full process-isolation parity), conformance `REG/SCHEDULE-CRUD` +
  `REG/SUBSCRIPTION-FIRES` gated on the tokens, and the discovery tokens in `spike-smoke.sh`.

[ADR-0014]: 0014-events-triggers-scheduling.md
[ADR-0039]: 0039-lifecycle-hooks-and-events.md
