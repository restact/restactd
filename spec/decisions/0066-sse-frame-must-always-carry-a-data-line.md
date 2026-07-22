# ADR-0066 — SSE frames MUST always carry a `data:` line

- Status: accepted
- Date: 2026-07-22
- Amends: [ADR-0039](0039-lifecycle-hooks-and-events.md), [ADR-0059](0059-ui-catalog-v0.3-subscribe.md)
- Feature token: `event-subscriptions` (unchanged — no new token; this is a wire-encoding defect
  fix within the existing feature)
- Env flag: none (unconditional — the bug reproduces whenever eventing is on, the default when
  `RESTACT_DISABLE_EVENTS` is unset)

## Context

ADR-0039 added the gated `event.publish(topic, name, data)` capability and SSE delivery on the
topic path; ADR-0059 pinned the client contract on top of it — a subscriber MUST re-fetch on any
of the four fixed event names (`onCreate`/`onChange`/`onDelete`/`gap`) and MUST NOT interpret or
render the event name or payload. Every downstream consumer of `event-subscriptions` observed so
far (the MOO demo's room presence, and tabularasa's anchor-topic pattern, ADR-0006 in
`cognitivegears/tabularasa`) follows that contract by publishing with an **empty payload** —
`event.publish(topic, "onChange", "")` — since the payload is never read; only the event's
occurrence matters.

A wire-level investigation of a stalled SSE journey in tabularasa (M9, its docs app's live-update
leg) traced the defect to `event_to_sse` (`host/src/lib.rs`, at the time of the reproduction
~1908-1916): it builds the frame with axum's `sse::Event::default().id(..).event(..).data(ev.data)`.
axum's own `Event::data` doc comment says plainly: "Note that events with an empty data field will
be ignored by the browser" — and its implementation (`EventDataWriter::write_buf`,
`axum-0.8.9/src/response/sse.rs`) makes that literal: for an empty `&str` it returns immediately
without ever writing the `"data: "` prefix, so the finalized frame has **no `data:` field at all**,
not merely an empty one. Confirmed byte-for-byte: an explicit empty-data publish serialized as
`id: N\nevent: onChange\n\n` — three lines, no `data:` — reproduced against a real Chromium
`EventSource` alongside an otherwise-identical non-empty publish (`data: {"who":"a"}`) that
dispatched in 22ms; the empty-data frames (ids 19/21/23 in the captured session) never fired on
any listener, ever.

This is not a lagging-subscriber or gap-signal bug — a prior investigation of the same symptom
correctly ruled out `gap`-on-lag (that path already works, nothing is dropped there). It is a
distinct defect in frame construction: per the WHATWG HTML Standard's EventSource
[message event dispatch algorithm](https://html.spec.whatwg.org/multipage/server-sent-events.html#dispatchMessage),
step 1 of `interpret` reads "If the data buffer's last character is a U+000A LINE FEED (LF)
character, then remove the last character from the data buffer" and, ultimately, "If the data
buffer is an empty string, set the last event ID string of the event source to the value of the
last event ID buffer... and abort these steps" — a data-less frame is not a frame with an empty
message, it is a frame that never reaches `dispatchEvent` at all. There is no way for *any*
listener, on *any* named event or the default `message`, to observe such a frame. This is a
protocol-conformance defect in the reference host, not a client bug: `event-subscriptions` is
advertised as delivering "an event" per publish, and a publish that is silently unobservable by
construction does not deliver one.

The auto-publish path (`host/src/wasm_exec.rs`'s `on_object_write`/`on_object_delete`, lines
~373-394) was never affected: it always serializes a JSON envelope —
`{"event":kind,"object":object_path,"subject":subject}` — before calling `event_bus.publish`, so
`ev.data` is never empty there. Only the **explicit** `event.publish` capability, when a verb
supplies (or omits into) an empty string, hits the defect.

## Decision

`event_to_sse` (the sole place a bus `Event` becomes a wire frame, host/src/lib.rs) MUST guarantee
a `data:` line on every frame it emits, unconditionally. Per the §Publishing events clause
({{event-publish}}) the capability's `data` argument is an **opaque payload** — the host must
carry it through unchanged, not reinterpret or restructure it. That rules out unifying every
explicit-publish frame with the auto-publish JSON envelope shape (which would silently alter what
a non-empty payload looks like on the wire for any consumer that does, in fact, read it — outside
tabularasa's own don't-look contract, nothing in the spec licenses a host to assume every consumer
follows that convention). The fix is narrower and preserves the opaque-payload contract exactly:

- **Non-empty `data`**: unchanged — carried byte-for-byte, exactly as before this ADR.
- **Empty `data`** (`""`): substituted with the JSON literal `{}` before axum's `Event::data` is
  called. `{}` is chosen over, say, a single space or a placeholder string because it is valid
  JSON (consistent with the auto-publish envelope's own convention of JSON-shaped data, even
  though this ADR does not unify the two shapes), self-describingly "no payload was provided",
  and — per ADR-0059's client contract — never interpreted by a conforming subscriber anyway, so
  its exact content is a free choice constrained only by "must produce a non-empty `data:` line."

This closes the WHATWG dispatch-drop unconditionally: no `event.publish` call, and no auto-publish
(which was already unaffected), can ever produce a frame lacking `data:`.

### Rejected alternatives

- **Unify all explicit-publish frames with the auto-publish JSON envelope** (the shape the initial
  investigation suggested as one option). Rejected: would change the wire payload for every
  *non-empty* explicit publish too (e.g. the MOO's `say` event, whose `data` is chat text, would
  become `{"event":"say","object":"rooms/1",...}` instead of the literal text) — a breaking change
  to the opaque-payload contract for a class of consumer (anything reading explicit-publish data
  literally) the fix doesn't need to touch. The defect is specifically the *empty* case; fixing
  only that case is the minimal correct change.
- **Emit a comment line (`:` prefix) instead of a `data:` line for the empty case.** Rejected: SSE
  comments are, per the same WHATWG algorithm, processed as keep-alive noise and never surface to
  `EventSource` listeners either — this would just move the undeliverable frame from "field
  missing" to "field ignored," not fix it.
- **Reject/refuse an empty-data `event.publish` call at the capability boundary** (§`400
  invalid-input`). Rejected: this is exactly the anchor-topic idiom every known downstream consumer
  already uses and the pattern ADR-0059's own guidance implies (a client MUST NOT interpret
  payload, so publishing one is pure overhead for the common case). Refusing it would force every
  such verb to invent a meaningless placeholder payload just to satisfy the host, moving the
  workaround from the host (where it belongs, since only the host encodes the SSE wire format) to
  every verb author.
- **Leave `id`/`event` present but drop the frame from the ring/broadcast entirely when data is
  empty.** Rejected: silently dropping a caller's explicit publish is a worse defect than the one
  being fixed — the topic ring and `Last-Event-ID` cursor accounting must stay consistent with
  what was actually published, and a dropped-but-acknowledged publish would violate that (a
  subscriber's replay would skip an event the publisher believes succeeded).

## Compatibility

- **Non-empty explicit publishes**: byte-identical wire output to before this ADR.
- **Auto-publish** (`onCreate`/`onChange`/`onDelete` from data-plane writes): unaffected — `ev.data`
  was never empty on this path.
- **Empty explicit publishes**: the ONLY behavior change. Before: a frame with no `data:` field,
  silently undeliverable to every listener, forever. After: a frame with `data: {}`, deliverable
  per the WHATWG algorithm. Any consumer that was previously (somehow) tolerating the missing-data
  frame — none is known; ADR-0059's own guidance is "do not interpret the payload," which `{}`
  trivially satisfies — sees no behavior it depended on removed, only a frame it can now actually
  receive. `gap` events (which always carry `n`, never empty) are unaffected either way.
- **Downstream**: tabularasa's M9 journey-10 SSE stall traces to exactly this defect (its docs app
  publishes `onChange` with an empty payload, the anchor-topic idiom); tabularasa's other SSE
  fixtures that happen to publish non-empty payloads (e.g. the M6 `livedemo` CAS fixture) were
  never affected and see no change.

## Implementation

- `host/src/lib.rs`, `event_to_sse`: substitute `"{}"` for an empty `ev.data` before calling
  `.data(..)`. No change to `crate::events::Event`, `EventBus::publish`, or any other consumer of
  the raw `Event` struct (`registrations.rs`'s subscription-delivery envelope already wraps
  `ev.data` in its own JSON shape and is unaffected either way; `events.rs`'s own unit tests assert
  on `Event.data`, the pre-encoding value, not the wire frame, and are unaffected).
- No WIT change (`event.wit`'s `publish(topic, name, data)` signature is untouched — the fix is
  purely in how the host encodes a bus `Event` onto the wire, not in the capability's input
  contract), no discovery token change, no new feature flag.

## Test plan

`host/src/lib.rs`, `event_to_sse_frame_tests::empty_data_publish_still_carries_a_data_line`:
renders `event_to_sse`'s output through axum's real `Sse`/body encoder (not a hand-rolled
assertion on the builder API) and asserts the finalized wire bytes contain a `data:` line for an
`Event` with `data: String::new()`, plus that `id`/`event` are unaffected. Red before the fix
(observed frame: `"id: 7\nevent: onChange\n\n"`, no `data:` anywhere); green after (frame contains
`data: {}`).

## Consequences

- The `event-subscriptions` feature now actually delivers every publish it accepts, closing a
  silent-drop defect that has been live since ADR-0039 shipped SSE (2026-06-05) — any downstream
  consumer following the documented anchor-topic idiom (empty-payload `onChange`) has been
  publishing frames no browser could ever dispatch, invisibly, this entire time.
- No wire-format change for any payload a verb author actually populates; the opaque-payload
  contract ({{event-publish}}) is preserved exactly.
- Downstream fix-up is a dependency bump only (no application-level change needed) precisely
  because no consumer was ever relying on being able to distinguish "no frame" from "a frame,"
  since the former was never observable to begin with.

[ADR-0039]: 0039-lifecycle-hooks-and-events.md
[ADR-0059]: 0059-ui-catalog-v0.3-subscribe.md
