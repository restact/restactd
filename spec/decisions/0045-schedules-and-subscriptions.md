---
status: accepted
summary: >-
  Schedules (interval-only) and topic subscriptions are owner-scoped registered resources (/act/schedules, /act/subscriptions) that fire a deployed action through the Executor under the registrant's subject-only authority and quota. Subscription topics are read-gated against the registrant (ADR-0110). RESTACT_REGISTRATION_ALLOW limits who may create them. Features schedules, verb-subscriptions.
---
# ADR-0045 — Schedules and topic subscriptions as registered resources

See also [ADR-0196](0196-lent-authority-runs-only-owner-written-code.md): a firing's target and what it composes run only code their owners wrote with full authority.
See also [ADR-0197](0197-lent-authority-reaches-only-owners-its-lender-chose.md): a registration records its target's owner at create, and a firing runs a target or composed verb only if its owner is the registrant or a recorded one.

See also [ADR-0156](0156-deletion-floor-beyond-replay.md): with `RESTACT_DISABLE_EVENTS` set, a delete still records its onDelete boundary when the filesystem durable log or PostgreSQL keeps the event history.

## Context

[ADR-0014] fixed the model for server-initiated invocation and reserved the resource shapes
"specified later": **subscriptions and schedules are ordinary registered resources binding a topic
(or a recurrence) to a target verb**, run with the **registrant's attenuated authority** captured
at registration, billed to the registrant, each firing a distinct invocation under the usual
limits. [ADR-0039] is the convention-based half (lifecycle hooks + SSE); this ADR is the *registered
resource* half, so ambient autonomous activity needs no external process. Recurrence is
**interval-only** (no cron) to keep the core small; cron can layer on additively.

## Decision

### Resource shape

Owner-scoped top-level collections, following the async-operations precedent (NOT object-scoped —
a registration binds to a *verb route*; object-scoping adds router complexity for nothing):

- `POST /act/schedules` `{"target":"npc:tick","intervalSeconds":60}` → `201` + id
- `POST /act/subscriptions` `{"topic":"rooms/tavern","target":"rooms/tavern:onSay","event":"say"?}`
  (the optional `event` filters by event name; absent → every event on the topic)
- `GET /act/schedules` / `GET /act/subscriptions` — the **caller's own** registrations only
- `GET`/`DELETE /act/{schedules,subscriptions}/{id}` — owner-scoped; anyone else (and a missing id)
  gets `404` (absent-indistinguishable). Ids are counter + 128-bit-random (the operation-id rule).

Static routes, so they shadow objects literally named `schedules`/`subscriptions` (the `modules`
precedent). One persisted record type (`RegistrationRecord`, `registrations.json` beside
`deployments.json` on the Mem/Fs stores, a `registrations` table on PostgreSQL per
[ADR-0050](0050-postgres-active-active-backend.md)) keeps the `Store` surface small.

### Registration validation (fail fast)

- The target must resolve to a deployed **action** (firings are side-effecting; the hook rule).
- The execute policy of the target is checked **against the synthesized registrant principal**
  (subject-only, `registrant_principal` — the same attenuation every firing will actually run
  with), not the registration request's full token — so registration accurately predicts firing:
  a role-gated target is refused `403` *now* rather than silently never firing.
- `intervalSeconds` ≥ `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` (default 10) — the per-schedule
  denial-of-wallet floor. A subscription topic must be an addressable object path (or an `@host/…`
  topic, [ADR-0048](0048-durable-checkpoints-and-host-events.md)).
- Per-tenant caps: `RESTACT_MAX_SCHEDULES` / `RESTACT_MAX_SUBSCRIPTIONS` (default 32) → `429`.
- Per-principal write cap: at most `RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL` (default 4; `0`/`off`
  disables; junk refuses boot) creates and deletes in flight per authenticated principal on a node; over it `429`
  `quota` with `Retry-After: 1`, nothing done. Firings take no slot.
- M3: registration is a mutation — anonymous is refused `401` once any auth is configured.
  On an auth-configured host an anonymous caller also owns no registrations (the
  list is empty and an item `GET` is `404`, neither reading the registry).
- **Who may register:** `RESTACT_REGISTRATION_ALLOW` is one list for schedules and subscriptions, with the
  matchers and the boot refusals of `RESTACT_CREATION_ALLOW`
  ([ADR-0085](0085-governed-creation-gate.md) D8). When it is set, a create by a principal it does not
  admit is `403` `forbidden`, `registering schedules and subscriptions is limited to the accounts the
  operator allows (RESTACT_REGISTRATION_ALLOW)`, before the members of the body are checked and before a
  write slot is taken. It is matched against the full principal of the request, so a role or group entry works. Unset,
  every authenticated principal may register. An owner may always list, read and delete their own. There
  is no feature token: the list changes who is admitted and not how a request is made.
- **Topic read gate** ([ADR-0110](0110-verb-subscriptions-read-gate.md), feature
  `verb-subscriptions-read-gate`): registration refuses a topic the requester cannot read with
  `404 not-found` (`403 forbidden` when only the subject-only registrant is refused).

### Firing

Both kinds fire **through the `Executor` seam** (`exec.invoke`, on the blocking pool under the
`wasm_limiter` permit like any HTTP invocation) — the load-bearing choice: authorization re-check,
limits, **quota debit to the registrant** (the principal `invoke` meters), and **process isolation**
(`RESTACT_ISOLATION=process` workers, captured-event republish) all apply with zero special-casing.
Pre-gated on the registrant's quota; errors logged + swallowed (the hook precedent). A firing whose registrant the
operator refuses ([ADR-0225](0225-an-operator-can-refuse-a-subject.md)) does not start: it is recorded as an `error` with
the code `unavailable`, and the registration stays. The payload is
host-constructed JSON (`{"event","schedule"/"subscription","target",…}` / the event's
topic/name/data/seq) — informational, granting nothing. Under
[ADR-0120](0120-event-and-hook-integrity.md) the delivered `data` carries the host's
`$publisher` member, which can be trusted only when the target's execute policy keeps other callers
from invoking it directly.

`RESTACT_REGISTRATION_ALLOW` is not asked at a firing. A stored registration whose owner the list does
not admit keeps firing until it is deleted. A firing carries a subject and no roles, groups, scopes or
claims, so asking there would stop the registrations of everybody whom such an entry admits.

- **Schedules:** a ~1s sweep loop (`fire_due_schedules`, spawned once at startup). Due rule:
  `last_fired + interval <= now` → fire once and set `last_fired = now` — persisted per firing, so
  a restart resumes the cadence with **at most one catch-up firing, never a burst** of missed
  intervals. The first firing is one interval after registration (registering is not itself an
  invocation). Firings run in a bounded pool that is fair across owners (see the pool
  section below).
- **Subscriptions:** the event bus gains a **global tap** (a broadcast over every non-captured
  publish; worker-captured events reach it on parent republish, so isolation works for free). The
  delivery loop matches **exact topic** (+ the optional event-name filter; no ancestor-prefix
  matching in v1) and fires. Delivery is **live-only** — no replay of the ring on registration —
  and best-effort (a lagged tap logs how many events were skipped, like SSE). Every delivery is
  re-checked against the topic read gate before the min gap; a refused delivery is skipped, logged
  and final (it takes the per-event claim), never retried.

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

- The registrant-authority synthesis is the shared `registrant_principal` (lifecycle hooks,
  runs-as-owner ADR-0044, and now registrations).
- `last_fired` persistence writes `registrations.json` once per firing — fine at reference scale
  (noted; a per-record store layout would amortize it if registration counts grow).
- Under process isolation the firing meters in the parent, and a hook fired inside the worker by the
  target's capability writes is charged to its registrant when the worker's response returns.
- Coverage: `scripts/schedule-test.sh` (black-box, both backends) and conformance
  `REG/SCHEDULE-CRUD` + `REG/SUBSCRIPTION-FIRES` gated on the tokens.

## Firings run in a bounded per-owner-fair pool

A serial sweep lets one owner's target that runs to its wall limit delay
every other owner's firings and stall the subscription loop, so the event tap lags. The rule:

- The loops reserve room, then claim synchronously (the schedule `last_fired` advance, and for a
  subscription the read gate at match time, the min gap, `claim_subscription_fire` and the min-gap
  record), so the cluster-wide single-fire guarantee is unchanged. They then hand the firing to a
  pool and return without awaiting it.
- The pool is keyed by the registrant's principal label. All of one owner's schedules and
  subscriptions share one lane. On a host with no authentication every registration is
  `anonymous` and shares one lane, so firings run one at a time.
- An owner has at most one firing in flight, run in FIFO order, so one subscription's deliveries
  stay in event order. At most four firings are in flight host-wide, and when a slot frees the next
  owner with queued work is served round-robin. A small `RESTACT_MAX_WASM_INFLIGHT` lowers the four
  to half its permits, never below one, so firings cannot hold every permit a direct invocation
  needs. The numbers are constants, not settings, until an operator needs more.
- A schedule with a firing queued or in flight is not claimed again. It stays due and fires once
  when that firing ends, so the "at most one catch-up, never a burst" rule holds.
- Waiting firings are bounded at 64 per owner and 1024 host-wide. Room is reserved before the claim:
  a firing that finds none is skipped with a warning and spends no claim. A skipped schedule stays
  due, and a skipped subscription event records no min gap and takes no claim, so a peer with room
  can still take it.
- A firing that is queued but has not started is lost on a crash or restart, as a firing in
  progress is.
- A firing re-checks that its registration still exists when it runs, so one deleted while queued
  does not run.

[ADR-0014]: 0014-events-triggers-scheduling.md
[ADR-0039]: 0039-lifecycle-hooks-and-events.md
