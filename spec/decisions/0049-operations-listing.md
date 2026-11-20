---
status: accepted
summary: >-
  GET /operations lists the caller's own async operations, owner-scoped like GET /operations/{id} (another tenant's are invisible, never 403), oldest-first, as {"operations":[...]}, unpaginated because the table is bounded. Advertised unconditionally as feature operations-listing.
---
# ADR-0049 — Async-operation listing (`GET /operations`, feature `operations-listing`)

## Context

Async invocations (`Prefer: respond-async`, AIP-151) return a `Location` of the form
`/operations/{id}` — an item route the host has emitted since the feature shipped — but there was
no collection route beside it. A caller that lost the `Location` (a refreshed browser tab, an agent
that restarted) had no way to rediscover its in-flight work; the id's deliberate unguessability
(M3) makes "just reconstruct it" impossible by design. A task-manager client needs exactly this
(LambdaMOO's `queued_tasks()`/`kill_task()`): schedules and subscriptions are already listable
resources (ADR-0045), async operations were the one standing-work kind that wasn't.

## Decision

Add **`GET /operations`**: the caller's own async operations, **owner-scoped** by the same rule as
`GET /operations/{id}` (another tenant's operations are invisible — never 403, no existence
oracle), rendered with the same `operation_json` shape as the item route, **oldest-first**
(insertion order in-process; on PostgreSQL `ORDER BY created_at, id`, each owner bounded at create time to `MAX_OPERATIONS` in flight with its settled operations past the newest `MAX_OPERATIONS` evicted, so at most twice the bound, [ADR-0050](0050-postgres-active-active-backend.md)), wrapped as `{"operations":[…]}` — mirroring the
`{"schedules":[…]}`/`{"subscriptions":[…]}` listing shape of ADR-0045.

Auth matches the item route: a malformed bearer token is 401; an anonymous caller is a valid
principal that simply owns nothing (an empty list on an auth-configured host). (2026-11-04: on an auth-configured host an anonymous caller owns no operations at all: its `Prefer: respond-async` is ignored and the action runs synchronously, `GET /operations/{id}` is `404` and `DELETE /operations/{id}` is `401`, none consulting the store.)

**No pagination, deliberately.** The table is bounded (`MAX_OPERATIONS` = 1024, evicting from the largest holder, so
it cannot grow without bound) and owner-filtered, so a full listing is at most a few hundred small rows; AIP-158 page
tokens would add a cursor protocol to a table that cannot grow. If the bound ever rises
materially, pagination is the recorded follow-up.

**Discovery**: the feature token **`operations-listing`**, advertised unconditionally — the
operations table always exists, there is nothing to configure.

## Consequences

- A client can always re-enumerate its standing work: schedules + subscriptions (ADR-0045) +
  async operations (this ADR); cancellation is `DELETE /operations/{id}`.
- Evicted operations (evicted past the cap from the largest holder, settled operations only) disappear from the listing
  exactly as they already disappeared from the item route — the listing introduces no new
  retention promise.
- Feature-token gating keeps older hosts honest: a client probes `operations-listing` and
  degrades.
- Coverage: conformance `OPT/OPS-LIST-01` and an in-crate HTTP test.
