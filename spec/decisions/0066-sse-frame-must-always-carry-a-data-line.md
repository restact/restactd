---
status: accepted
amends: [39, 59]
summary: >-
  Every SSE frame the host emits carries a data: line: an empty event.publish payload is sent as
  the JSON literal {}, because a data-less frame is never dispatched by an EventSource. Non-empty
  payloads are carried byte-for-byte; the payload stays opaque.
---
# ADR-0066 — SSE frames MUST always carry a `data:` line

- Feature token: `event-subscriptions` (unchanged; a wire-encoding fix within the existing feature)
- Env flag: none

## Context

ADR-0039 added the gated `event.publish(topic, name, data)` capability and SSE delivery on the
topic path; ADR-0059 pinned the client contract on top of it: a subscriber MUST re-fetch on any of
the four fixed event names (`onCreate`/`onChange`/`onDelete`/`gap`) and MUST NOT interpret or
render the event name or payload. Consumers following that contract publish with an **empty
payload** (`event.publish(topic, "onChange", "")`), since only the event's occurrence matters (the
anchor-topic idiom).

The reference host builds the frame in `event_to_sse` with axum's
`sse::Event::default().id(..).event(..).data(ev.data)`. axum's `Event::data` documents that "events
with an empty data field will be ignored by the browser", and its writer (`EventDataWriter::
write_buf`) returns immediately for an empty string without writing the `data: ` prefix, so the
frame has **no `data:` field at all**: an empty publish serializes as `id: N\nevent: onChange\n\n`.

Per the WHATWG EventSource message dispatch algorithm, a frame whose data buffer is empty sets the
last event ID and aborts without dispatching. A data-less frame is not an empty message; it never
reaches `dispatchEvent`, so no listener on any event name can observe it. That is a
protocol-conformance defect in the reference host, not a client bug: `event-subscriptions`
advertises delivering an event per publish, and a publish that is unobservable by construction does
not deliver one. (It is distinct from the `gap`-on-lag path, which works.)

The auto-publish path (`on_object_write`/`on_object_delete`) was never affected: it always
serializes a JSON envelope `{"event":kind,"object":object_path,"subject":subject}`. Only the
explicit `event.publish` capability with an empty string hits the defect.

## Decision

`event_to_sse` (and `event_to_sse_no_id`, ADR-0083, which renders frames with the same
substitution) MUST guarantee a `data:` line on every frame it emits. The capability's `data`
argument is an **opaque payload** (Events draft §Publishing events) the host carries through unchanged, which
rules out unifying explicit publishes with the auto-publish envelope.

- **Non-empty `data`**: unchanged, byte-for-byte.
- **Empty `data`**: substituted with the JSON literal `{}` before `Event::data` is called. `{}` is
  valid JSON, self-describingly "no payload", and never interpreted by a conforming subscriber, so
  its content is a free choice constrained only by producing a non-empty `data:` line.

No WIT change (`publish(topic, name, data)` is untouched), no discovery token, no flag.

Wire note: an empty publish therefore arrives as `data: {}`. The draft's SSE text does not state
this; the "MUST" here is a reference-host rule until the draft says so.

## Alternatives considered

- **Unify all explicit-publish frames with the auto-publish envelope.** Would change the wire
  payload of every non-empty publish (e.g. chat text) and break the opaque-payload contract for
  consumers that read it literally; the defect is specifically the empty case.
- **Emit a comment line (`:`) for the empty case.** Comments are keep-alive noise to the same
  algorithm and never surface to listeners; this moves the undeliverable frame, it does not fix it.
- **Refuse an empty-data `event.publish` (`400 invalid-input`).** It is the idiom consumers already
  use and ADR-0059 implies; refusing it forces every verb author to invent a placeholder payload
  where only the host knows the wire format.
- **Drop the frame from the ring/broadcast when data is empty.** Silently dropping an accepted
  publish is worse: ring and `Last-Event-ID` accounting must match what was published.

## Consequences

- `event-subscriptions` delivers every publish it accepts. Non-empty payloads and auto-publish are
  byte-identical to before; empty explicit publishes now arrive as `data: {}`. `gap` events (always
  carrying `n`) are unaffected.
- Pinned by `event_to_sse_frame_tests::empty_data_publish_still_carries_a_data_line` in
  `host/src/sse.rs`, which renders through axum's real `Sse` body encoder rather than asserting on
  the builder.

## Channel reach

The SSE subscribe path (`Accept: text/event-stream` on a topic or object). Subscription delivery
(`registrations.rs`) wraps `ev.data` in its own envelope and is unaffected.

## Residual risk

A consumer that reads empty-payload frames literally would now see `{}`; none is known.

## References

ADR-0039, ADR-0059, ADR-0083; Events draft §Publishing events; WHATWG HTML §Server-sent events.
