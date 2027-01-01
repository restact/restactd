---
name: restact-schedules-events
description: Automate a REST:ACT (restact) server — async operations, timers, and event-driven verbs. Use for 202 Accepted responses and /operations/{id} polling, Idempotency-Key retry-safe actions, registering schedules (POST /act/schedules with intervalSeconds), or event subscriptions (POST /act/subscriptions) that fire a verb when an object publishes.
---

# Async, schedules & subscriptions

> **Prefer the bundled MCP tools when available** for the target verbs
> themselves. This plugin ships the `restact` MCP server (the `restact mcp`
> bridge, launched via `.mcp.json`) — its `tools/call` maps onto the same
> `GET`/`POST /act/<obj>:<verb>` invocation these mechanisms fire into.
> Registering and inspecting the mechanisms has dedicated MCP tools, which
> send your configured bearer for you: `create_schedule` (needs the
> `schedules` feature), `create_subscription` (needs `verb-subscriptions`),
> `list_registrations`, `delete_registration` (requires `kind`:
> `"schedule"` or `"subscription"`) and `get_operation` (takes `name`,
> `operations/<id>`; needs `async-operations`). The three writes are listed only when the bridge runs
> with `--allow-registrations`; a tool whose feature the host does not
> advertise is absent. The HTTP workflow below is the same wire contract, for
> clients without MCP.

> **Iron rule: discover first.** `GET <base>/.well-known/restact` — gate on
> `async-operations` / `operations-listing` (operations), `schedules`
> (timers), `verb-subscriptions` (event-driven verbs), `event-subscriptions`
> (SSE streams). A host may omit any; registration against a disabled feature
> is `501`.

> **The URL you are given is a base URL** and may carry a path. Append paths to
> it as text, follow `Location` and other URI references by resolving them
> against the request URL, and never try the origin's root
> (`restact-http-basics` has the rule).

> **Then read the OpenAPI document before wiring a target verb in.**
> `service.openapi` → `GET /openapi.json` (over MCP, a resource) — the verb a
> schedule or subscription is about to fire names its `x-restact-verb`
> descriptor there (kind, capabilities, call graph), so you can confirm it's
> the action you think it is before registering. Probe by hand only for
> whatever the document doesn't answer.

## Async operations (a `202` came back)

The `Location` header is your handle. It is a reference: on a server with a path prefix it
reads `/restact/operations/<id>`, and the script resolves it against the base URL (a bare
id works too). The token goes only to a URL under the base URL (its origin and path prefix).

```sh
scripts/watch-operation.sh <base-url> <Location-as-received> --token "$TOKEN"
```

Polls until `done: true`, prints the final `{result}` or `{error}`, exits
nonzero on error/timeout. **Operations are owner-scoped** — poll with the same
identity that invoked, or you'll see `404`. For actions you might retry, always
send an `Idempotency-Key` (same key → same result, no double execution after a lost answer; a synchronous run that ended in an error keeps no result, so a repeat runs it again, unless a declared property's `acl` or `final` refused its write: that refusal is kept and repeated, so use a new key).
Full semantics + the retry pattern: `references/async-operations.md`.

## Schedules (periodic server-side work)

```sh
curl -gsS -X POST -H 'Content-Type: application/json' -H "Authorization: Bearer $TOKEN" \
  --data-binary '{"target":"npc:tick","intervalSeconds":60}' "$BASE/act/schedules"
```

The target must be a deployed **action** you may execute; it fires under
*your* authority and quota. Servers enforce an interval floor and per-tenant
registration caps. List/read/delete under `/act/schedules[/{id}]` (you see only
yours). Details: `references/schedules-subscriptions.md`.

## Subscriptions (react to object events)

```sh
curl -gsS -X POST -H 'Content-Type: application/json' -H "Authorization: Bearer $TOKEN" \
  --data-binary '{"topic":"rooms/lobby","target":"npc:react"}' "$BASE/act/subscriptions"
```

Fires your action with the event as input when `rooms/lobby` publishes
(optionally filtered by `"event"`). Anti-loop: a minimum gap between firings of
one subscription; a server may drop an event inside it, so read current state and do not count events. The topic object must already exist and be readable by you (else `404`; a
topic readable only through a role/group matcher is `403`), and every delivery re-checks your
read access (feature `verb-subscriptions-read-gate`). Details: `references/schedules-subscriptions.md`.

## Picking the right reactive mechanism

| You want | Reach for |
|---|---|
| a client UI updating live | SSE stream — `restact-data-plane` skill |
| a verb to run when an object changes | subscription (`topic` + `target`) |
| a verb to run every N seconds | schedule (`target` + `intervalSeconds`) |
| synchronous logic on data-plane writes | lifecycle hook verb (`onCreate`/`onChange`/`onDelete`) — deploy via `restact-publish-verbs` |

## Cleanup discipline

Registrations persist and keep firing (and consuming your quota) until
deleted. When an experiment ends: call `list_registrations`, then
`delete_registration` (with its `kind`) for each id you registered. Without
MCP: `GET /act/schedules` + `GET /act/subscriptions` with your token, `DELETE`
each id you registered.

## Related skills

- `restact-http-basics` — invocation basics, the `202` contract, error triage
- `restact-auth-tokens` — registrations are mutations: token required under auth
- `restact-publish-verbs` — deploying the target actions these mechanisms fire
- `restact-data-plane` — the SSE client-side alternative
