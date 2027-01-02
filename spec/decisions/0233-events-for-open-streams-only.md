---
status: accepted
amends: [39, 50, 158, 207, 216]
summary: >-
  A verb can publish an event that only the streams open at that moment receive, if they asked with ?ephemeral=1, and
  that is never stored. Grant, checks and payload rules are those of publish, with a smaller data cap. It has no id,
  causes no gap, is not replayed and reaches no verb subscription. The read gate and both delivery floors judge every
  delivery. Token ephemeral-events.
---
# ADR-0233: Events for open streams only, never stored (restactd#1613)

**Status.** Accepted. · **Amends:** ADR-0039 (the `event` interface), ADR-0050 (a second notification channel),
ADR-0158 (the stored event counter), ADR-0207 and ADR-0216 (the query names of a stream) · **Feature token:** `ephemeral-events` · **Driven by:**
https://github.com/restact/restactd/issues/1613 · **Relates to:** ADR-0116, ADR-0120, ADR-0143, ADR-0161,
ADR-0187, ADR-0223.

## Context

The host keeps every published event for replay: the newest 256 of a topic in memory, and a log where it has one. A
signal such as "someone is typing" or "read the list again" is worthless a second later, but it takes a place there.
A few hundred of them push out the messages that a client needs when it reconnects.

## Decisions

- **D1. One function.** `event.publish-ephemeral(topic, name, data)`, beside `publish`. It needs the same grant
  (`event=allow`) and makes the same checks in the same order with the same codes: function purity, the write scope
  (ADR-0187), the topic, the name, the topic's publish list (ADR-0223) and the payload rules. The host adds
  `$publisher`. The host's own lifecycle events are never ephemeral.
- **D2. A stream asks for them.** `?ephemeral=1` on the `GET` that opens the stream; any other value is read as
  absent. It is a query parameter because a browser's `EventSource` cannot set a header.
- **D3. The frame** has the event's name and data and no `id`, so the client's replay cursor does not move.
- **D4. Open streams only.** A stream that is open on the topic itself receives the event. A stream with
  `?scope=subtree` on an ancestor does not. A stream that falls more than 32 ephemeral events behind misses the oldest
  of them, and no `gap` frame says so, since a gap asks the client to load its state again. The order between an
  ephemeral event and the topic's other events is not defined.
- **D5. Nothing is kept.** No replay ring, log or table row, no verb subscription and no hook. While no stream of a
  topic has asked, the host holds nothing for it. Events wait for slow streams in one shared copy per node, at most 32
  for each topic that a stream has asked for.
- **D6. Every delivery is judged as a published event's is:** the read gate for each stream and event, the deletion
  floor (ADR-0143) and the authorization floor (ADR-0158). So that a floor can be before or after it, the event takes a
  number of the host's event sequence, in one step with the check for a deletion and under the lock that a kept event
  takes. The number is never shown. An event that a check refuses is dropped and causes no gap. So is one for which the
  host cannot take a number or read a floor.
- **D7. Size.** At most 4096 bytes of data, counted as sent with `$publisher`, or `RESTACT_EVENT_MAX_DATA_BYTES` where
  that is smaller; else `payload-too-large`. The bytes count toward what one invocation may publish.
- **D8. PostgreSQL.** The notification carries the event to every node, on a channel of its own. PostgreSQL limits a
  notification to 8000 bytes, which is why D7 has its cap. The cap holds on every store, so a verb behaves the same on
  all of them. A node that is reconnecting misses the event.
- **D9. Executors and HTTP verbs.** Under process isolation the worker hands the event to the server with the run's
  other events, and the server repeats the checks that it repeats for those. In the call tree of an HTTP verb, and at
  `atomic-invocation`, the event waits for the commit and is dropped when the writes are (ADR-0161, ADR-0046).
- **D10. Tiers.** `publishEphemeral` in JavaScript, `publish_ephemeral` in Python, in `restact-sdk` and on
  `NativeCtx`.
- **D11. Switch.** `RESTACT_DISABLE_EVENTS` withdraws the token with the other event tokens. The function then checks
  its input and publishes nothing, as `publish` does, and `ephemeral` is an unknown query name (`400`). There is no
  switch for this feature alone.

## Alternatives considered

- **A flag on `publish`.** It changes an existing declaration, so every component built against it stops linking.
- **An interface and a grant of its own.** The function gives no authority that `publish` does not, so a second flag
  would only be one more thing to get wrong.
- **Delivery on the publishing node only.** Whether a signal arrives would depend on which node the client reached,
  and only on PostgreSQL.
- **A table row that the notification points to**, as for a kept event. It is storage, and it has to be cleaned up.
- **Every stream receives them.** A client that relies on ids would get frames it did not ask for, and every open
  stream would pay for the read gate.
- **Keeping the last value for a stream opened later.** That is storage with rules of its own. It can be added beside
  this.
- **A rate limit of its own.** What bounds `publish` bounds this, and a slow stream loses events instead of holding
  them.

## Consequences

- Signals take no room in the history of a topic.
- A verb cannot tell whether anyone received the event.
- A client has to get along without any of them: a lost one is not reported.
- On PostgreSQL a publish takes the lock of the event log for one short statement and reaches every node, also when no
  stream has asked.

## Channel reach

HTTP API: one query parameter on a stream. `restact mcp` and the server's `/mcp` open no object streams and do not
change. `restact events tail` shows kept events only. Plugins: the sheets for streams, discovery, the script contract
and the SDK.

## Residual risk

- A publisher that the topic's list admits can keep the topic's streams busy. Each event costs one read check for each
  stream that asked, as a kept event does, and a stream has at most one check running.
- A delivery that passed its checks just before the object is deleted or closed can still arrive, as for a kept event.
- The PostgreSQL server holds notifications until every listening connection has read them. A node that stops reading
  makes that queue grow until its connection ends.

## References

The Events draft, "Publishing events" and "Delivering events to clients (SSE)"; the core draft, "Query parameters";
`wit/event.wit`.
