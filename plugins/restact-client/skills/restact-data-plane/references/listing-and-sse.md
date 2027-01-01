# Listing objects and live event streams

## The object collection — `GET /act` (feature `object-listing`)

```sh
curl -gsS "$BASE/act"                                   # first page
curl -gsS "$BASE/act?pageSize=50&pageToken=$NEXT"       # keyset pagination
curl -gsS "$BASE/act?prefix=library/book/"              # feature object-listing-prefix
curl -gsS "$BASE/act?filter=kind=note"                  # feature object-query
curl -gsS "$BASE/act?filter=kind=note&readMask=title,kind"
```

- The listing takes only `prefix`, `pageSize`, `pageToken`, `filter`, `readMask` and `read_mask`; any other name is `400`.
- `nextPageToken` is opaque and issued by the server, bound to the filter and the
  caller. Pass it back unchanged; never build one. A token the server did not issue
  for that listing answers `400 invalid-input`. An empty `pageToken` is the first page.
- A page may be shorter than `pageSize`, even empty, and still carry `nextPageToken`.
  Go on until there is none. A listing past the request's deadline is `504` `timeout`.
- Returns `{"objects":[{"path":…,"properties":N}, …], "nextPageToken":…}` —
  only objects **with stored data** that the caller may read, or may list by the object's
  `$policy.list` (feature `object-list-policy`), ordered by path in byte (code-point) order.
  An entry without `properties` is one the caller may list and not read: `GET` answers `403`.
- `prefix=<P>` keeps paths that begin with P. P is empty or ends in `/` (`ws/7/` lists
  below `ws/7`, not `ws/7` itself). A P without the trailing `/`, or one no path can
  begin with (two leading `/`, `a//`, a `.` or `..` segment, a segment starting `@`, NUL), is `400 invalid-input`.
  One leading `/` is read as if absent (`/ws/7/` is `ws/7/`, `/` is the empty prefix).
  Encode a literal `+` as `%2B`. The token is bound to its prefix: repeat the same
  `prefix` on every page. Send it only when discovery advertises
  `object-listing-prefix`; an older host may ignore it.
- `filter=<prop>=<value>` matches a readable property; `readMask=a,b` adds a
  `values` map of just those properties per entry.
- Different tokens see different lists — an "empty" listing may just mean your
  identity can't read anything.

## SSE event streams (feature `event-subscriptions`)

A bare-object `GET` content-negotiated to SSE returns a live stream of the
object's events instead of its representation:

```sh
curl -N -gsS -H 'Accept: text/event-stream' "$BASE/act/rooms/lobby"
```

- **Read-gated** exactly like a data-plane `GET`. The object's `$policy` decides, not a property's read ACL: an `onChange` also
  reaches a reader from whom the written property is hidden. It names the writer, never the property.
- A stream takes only `?after=`, `?scope=` and `?ephemeral=`; any other query name is `400`.
- Each stored event carries a monotonic `id`. Reconnect with `Last-Event-ID: <id>`
  (or `?after=<id>`) to replay what you missed (neither replay nor a live stream includes events from before the object was last deleted); a `gap` event means you fell
  behind the replay window, or behind the host's live delivery window (a node-wide event flood can do this on any topic) — its data is `{"$publisher":{"kind":"host"}}` and never carries a count; reconcile with a full `GET`, then resume.
- Replay also stops at an authorization change: events published before the latest edit of the object's
  `$policy`, a change to a property its own `$policy.read` names with `prop:`, a reown of it, any of these on
  an ancestor whose `$policy` governs it, or the deletion of such an ancestor are never
  replayed, even if you can read the
  object now. A resume the edit cut starts with a `gap`; refetch, then continue. A `gap`
  can also arrive mid-stream, when the stream reaches an event only after an edit that
  followed it (you paused reading, the server was busy, or it came through a multi-node log).
- An application that embeds the host can leave an event out of your stream with a site check. No `gap` marks it, so do not
  treat an unbroken stream as proof that nothing else happened.
- Every frame's `data` is a JSON object with a `$publisher` member: `{"kind":"host"}` for server events,
  `{"kind":"verb","verb":"<route pattern>"}` for a verb's. A frame without it, or whose `kind` you do not recognize, is unattested.
- Streams are capped in number (`503` past the server's cap, or when the server cannot read its event log; retry. `429` `quota`
  past your account's share: close a stream first) and in lifetime (the server
  ends them periodically; clients are expected to auto-reconnect —
  `EventSource` does, but not after a refused subscribe: it closes, and cannot see the status).
- With eventing disabled server-side, the same request just returns the normal
  representation — handle both.

### Browser caveat: same-origin or bust

`EventSource` cannot send an `Authorization` header cross-origin. Browser apps
against a REST:ACT API on another origin either (a) reverse-proxy `/act`,
`/operations`, and `/.well-known` through the app's own origin, or (b) rely on the server's CORS config
(`RESTACT_CORS_ALLOW_ORIGIN` on the reference host) for non-SSE calls and keep
SSE same-origin. curl/server-side clients are unaffected.

## Events from verbs

Verbs publish to their object's stream via the gated `event` capability, where the object's `publish` list admits
them (feature `event-publish-policy`; without a list, the owner and the owner's code; `403 forbidden`; a caller who may
not read the topic can get `404 not-found`). The host also auto-publishes data-plane changes. If you need a *verb invoked* on an
event instead of a client stream, that's a subscription — see the
`restact-schedules-events` skill.

### Events for open streams only (feature `ephemeral-events`)

A verb can publish with `event.publish-ephemeral` for signals such as "someone is typing". Grant, checks and error
codes are those of `publish`; `data` is at most 4096 bytes with `$publisher` counted (less if the server's event cap is
smaller). Add `?ephemeral=1` to the stream's URL to receive them.

- Only streams open on the topic itself get them, not a `?scope=subtree` stream on an ancestor.
- The frame has a name and data and no `id`. Nothing is stored, replayed or delivered to a subscription.
- A stream more than 32 such events behind misses the oldest, with no `gap`. Order against other events is undefined.
- The read check and both replay floors apply to each delivery; a refused event is dropped without a `gap`.
- A lost one is not reported, so the client must work without them.
