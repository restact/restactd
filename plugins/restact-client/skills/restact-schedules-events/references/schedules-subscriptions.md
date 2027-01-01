# Schedules & subscriptions (features `schedules`, `verb-subscriptions`)

Both are **registered resources**: you register a target action once, the
server fires it — on a timer (schedule) or on an event (subscription). The
target runs under **your** (the registrant's) authority and quota, through the
normal invoke path, exactly as if you had POSTed it.

## Schedules — `POST /act/schedules`

```sh
curl -gsS -X POST -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" \
  --data-binary '{"target":"npc:tick","intervalSeconds":60}' \
  "$BASE/act/schedules"
# → 201 {"id":"…","target":"npc:tick","intervalSeconds":60,…}
```

- `target` (required): a deployed **action** route — the registration is
  validated against the live registry and your execute rights
  (`400 invalid-input` if it doesn't resolve).
- `intervalSeconds`: positive integer; servers enforce a floor (`400` below it) and per-tenant
  caps on live registrations, shared by nodes on one PostgreSQL database (`429 quota`, no `Retry-After`: delete one to free a slot). A `429 quota`
  **with** `Retry-After: 1` on a create or delete is a different refusal: too many of your own
  registration writes are running at once. Nothing was done; retry after a second. A busy host can
  answer a create `503` + `Retry-After: 1`; nothing was registered, so retry. A create `503` **without**
  `Retry-After` leaves the outcome unknown: list your registrations before you repeat it. On a PostgreSQL host the
  list can lag (60 s by default), so wait that long before you trust an absence. A delete `503` +
  `Retry-After: 1` is safe to repeat.
- The body is strict: an unknown or mistyped member is `400`. `PUT`/`PATCH` on an item is `405`.
- An operator may limit who creates a schedule or subscription (`RESTACT_REGISTRATION_ALLOW`): any other
  caller gets `403` `forbidden`, `registering schedules and subscriptions is limited to the accounts the operator allows (RESTACT_REGISTRATION_ALLOW)`.
  Existing registrations keep firing, and their owners can still list, read and delete them.
- A firing's input is `{event:"schedule", schedule, target, firedAt, dueAt}`; `lastFiredAt` is absent
  until the first firing.
- Firing survives restarts (no burst catch-up). Fires once cluster-wide on
  multi-node servers.

## Subscriptions — `POST /act/subscriptions`

```sh
curl -gsS -X POST -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" \
  --data-binary '{"topic":"rooms/lobby","target":"npc:react","event":"onChange"}' \
  "$BASE/act/subscriptions"
```

- `topic` (required): an object path (the same streams SSE taps), or a
  reserved host topic like `@host/checkpoint` (consume-only).
- `target` (required): a deployed action, run with the event delivered as its
  input payload (JSON: topic, event name, subject, …).
- The delivered `data` carries the event's `$publisher` stamp, but anyone who may execute the target can
  call it with forged data, so it is only as trustworthy as the target's execute policy.
- `event` (optional): filter to one event name; omit for all. A data-plane
  write (JSON or binary) publishes `onCreate` or `onChange` and a delete publishes `onDelete`
  (the names a lifecycle hook verb uses); a name nothing publishes,
  such as `change`, registers fine and never fires.
- Read-gated (feature `verb-subscriptions-read-gate`, advertised with `verb-subscriptions`): the
  topic object must exist and you must be able to read it, else `404 not-found` (identical for
  absent and unreadable; create the object first). A topic you can read but your subject-only
  registrant cannot (readable only via a role/group/scope/claim matcher) is `403`. Every delivery
  re-checks read access; a refused delivery is skipped, never retried, and not visible to you.
  An `onDelete` is checked against the read policy the object had when it was deleted. Where that policy names a
  `prop:` list of more than about 1,000 names, nobody receives the `onDelete`.
  A busy host can answer the create `503` + `Retry-After: 1`; nothing was
  registered, so retry. Without `Retry-After` the outcome is unknown: list your subscriptions first, after the same wait.
- Servers enforce a minimum gap between two firings of one subscription — a
  publish→fire→publish loop won't spin. A server may drop an event inside the gap, and no outcome
  records the drop. Write a target that reads the object's current state instead of counting events. The last event of a
  burst can be the dropped one, so where the end state must be right, add a schedule that compares.

## Last firing outcome (both kinds)

A record shows how its last firing went; read it with `GET /act/schedules/$ID` or
`GET /act/subscriptions/$ID`. The members are host-written and read-only; a create body that names one is `400`.

- `lastOutcome`: `ok` | `error` | `skipped`; absent before the first recorded firing.
- `lastError`: `{code, at}` of the last `error` or `skipped` (`at` = the firing's start, unix
  seconds). `code` is a registered `restact_code` (`trap`, `script-error`, `timeout`, `forbidden`, …) as is;
  a code the target chose itself reads `application-error`; other host-side failures read
  `internal`. Never any message text. It stays after a later `ok`.
- `consecutiveFailures`: failed firings in a row; `ok` resets it, `skipped` leaves it.
- `nextFireAt`: schedules only, one interval after the last firing (or creation); computed on read.
- `skipped` = the host did not run the target: over quota (`quota`) or a dead or read-only
  delegation (`delegation-bound`), or a target (or a verb it composes) whose owner wrote the code under a delegation (`delegation-bound`). A full queue, a deleted registration, an event inside the minimum gap and a read-gate refusal
  record nothing. A target whose code another principal wrote records `error` with `lastError.code` `unavailable` and does not run until its owner saves the code again; so does a target another principal has shadowed since the registration was created (the create records the target's owner). To find the verb, look at the target and what it composes: `ownedByCaller` `false` in discovery on a verb you own and `deployedBy`/`deployedVia` in `GET <route>/history` are signs, neither complete (a verb reowned to its writer and an agent re-saving unchanged bytes show neither), so when in doubt save each verb you own that the firing reaches again with your own credential. Saving a verb records the owner of the verb each of its exact routes reaches now, so check who owns each one first: a verb another principal put at a more specific route is a shadow, and saving would lend it your authority. For a shadow, first find who owns the verb the route reaches: deleting the registration and creating it again records that owner and lends it your authority, so delete it and create one for a different route unless you chose that verb.

## Managing registrations (both kinds)

```sh
curl -gsS -H "Authorization: Bearer $TOKEN" "$BASE/act/schedules"        # list MINE
curl -gsS -H "Authorization: Bearer $TOKEN" "$BASE/act/schedules/$ID"    # read
curl -gsS -X DELETE -H "Authorization: Bearer $TOKEN" "$BASE/act/schedules/$ID"
# same shapes under /act/subscriptions
```

Owner-scoped: you list/read/delete only your own (with auth configured an anonymous caller owns none: empty list, `404` on an id). Registration with the
feature disabled server-side → `501`.

## Choosing the mechanism

| Need | Use |
|---|---|
| a client watching an object live | SSE stream (`restact-data-plane` skill) |
| server-side reaction to an object change | subscription → action |
| periodic server-side work (NPC tick, digest, cleanup) | schedule → action |
| react to a data-plane write on the SAME object, synchronously | lifecycle hook (`onCreate`/`onChange`/`onDelete` verb — deployed like any verb, `restact-publish-verbs` skill) |
