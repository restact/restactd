# Async operations (feature `async-operations`)

A long-running invocation returns **`202 Accepted`** with
`Location: /operations/{id}` and the operation resource in its first state as the body
(`{"name":"operations/{id}","done":false}`). Under a server's path prefix the `Location` value carries it,
`/restact/operations/{id}`; resolve it, don't join it to the base. The operation resource is AIP-151-shaped:

```sh
curl -gsS "$BASE/operations/$ID"
# → {"name":"operations/…","done":false,"metadata":{…}}
# → {"done":true,"result":…}            on success
# → {"done":true,"error":{…}}           on failure
```

| Op | Request | Notes |
|---|---|---|
| Poll | `GET /operations/{id}` | until `done: true` — `scripts/watch-operation.sh` loops this with a timeout |
| List own | `GET /operations` | feature `operations-listing`; oldest first, unpaginated (bounded + owner-filtered), always complete; `503` `unavailable` if the store is down, or while the retention prune holds an at-cap owner's old rows (until it commits; after a failed prune, until the next accepted create or prune tick); retry |
| Cancel | `DELETE /operations/{id}` | best-effort; a cancelled op is `done` with `error.restact_code` `cancelled` (`status` 200) |

A failed operation's `error` can also carry `restact_failure` (the runtime's message and position).
Each poll, list and cancel decides again from the reading credential: it needs one that may replace
the failed verb's code. A read that could carry it can get `503` `unavailable` + `Retry-After: 1`
when the node's blocking-read limit is full.

**Owner-scoped**: another tenant's operations are invisible — `404` on the item
route, absent from the listing. Poll with the SAME identity that made the
original request. With auth configured an anonymous caller has no operations:
`Prefer: respond-async` is ignored (the action runs sync), the list is empty,
`GET` is `404` and `DELETE` is `401`. On an auth-less host anonymous
"ownership" is shared. Every op id carries an unguessable random suffix.

## Idempotency (retry-safe actions)

Send `Idempotency-Key: <your-key>` on any action you may retry:

```sh
curl -gsS -X POST --data-binary 'input' -H "Idempotency-Key: pay-42" \
  -H "Authorization: Bearer $TOKEN" "$BASE/act/billing:charge"
```

- The key is at most **255 bytes** of printable ASCII, sent once; any other one is `400`
  `invalid-input` and nothing runs.
- A replay with the same key returns the **original** result — safe against
  network flakes and duplicated agents. A synchronous run that ended in an error
  normally keeps no result, so a repeat after a `500`, `503` or `504` runs the
  action again. A write refused by a declared property's `acl` or `final`
  (`403` `forbidden`, `409` `property-final`) is the exception: that refusal
  replays, so use a new key after you fixed the cause.
- A repeat while the first request is still running → `409` `request-in-flight`
  with `Retry-After: 1` (repeat with the same key, no sooner than that); once it has
  finished, a repeat replays its result whatever the body. A request whose
  client timed out or disconnected keeps its key until its verb ends:
  `request-in-flight` meanwhile, then a replay. Under process isolation a worker lost without a reply leaves its key at `409` `conflict` ("lost before it answered"), and so does a store fault at the commit when the host can't tell what was written: read back the state the call would have changed, and send a new key only if the write is missing. On a PostgreSQL host a key whose first request recorded no outcome does the same after a few minutes. On a `409` `conflict` for a key, do not simply repeat: find out what happened first.
- `503` `unavailable` while the whole server's table of in-flight keys is full;
  `429` `quota` (`Retry-After: 1`) while one caller holds its share of it.
  Retry with backoff.
- A node bounds how many keyed calls and async starts it begins at once: past a caller's own
  share (a quarter of the node's claim capacity) a call waits up to 1 s, then
  `429` `quota` + `Retry-After: 1`; with the whole node full for 1 s, `503`
  `unavailable` + `Retry-After: 1`. Nothing was claimed, so retry with the same key.
- Keys are honored **only for authenticated callers** (all anonymous callers
  share one identity, so their valid keys are ignored).
- The key is shared by sync and `Prefer: respond-async` requests. A repeat of an
  async start replays the original `202` (same `Location`) and starts no second
  operation, even if that operation failed: use a new key to retry a failed
  operation. An operation the host could not start before it stopped is the
  exception: it ends as failed with `503` `unavailable` and frees the key, so a
  repeat with the same key runs the action.

## Recommended retry pattern

1. Generate a stable key per logical intent (not per attempt).
2. `POST` with the key; on `202`, `watch-operation.sh <base> <Location>`.
3. On timeout/disconnect: re-`POST` with the same key — you get the same
   operation back, then resume polling.
