---
status: accepted
amends: [39]
summary: >-
  A cursorless SSE subscribe is permitted either to replay the topic's retained events or to begin at the live tail (MAY on both arms). A client that needs only new events MUST be prepared for retained ones and SHOULD coalesce or discard them. Clarifies the draft's SSE section; no new token, no env flag.
---
# ADR-0096 — A cursorless SSE subscribe: say what the server may do

Amended by [ADR-0143](0143-sse-replay-stops-at-deletion.md): a replay never crosses an object deletion.
Amended by [ADR-0158](0158-sse-replay-authorization-floor.md) (proposed): a cursorless replay starts after the object's last authorization change.

- Feature token: `event-subscriptions` (unchanged; a wording clarification, not new behavior)

## Context

Events draft §"Delivering events to clients (SSE)" ({{event-sse}}) says, in full, on the subject of replay:

> Each of the topic's OWN events carries a monotonic id; a client MAY request **replay** of the
> topic's own retained events it missed by sending `Last-Event-ID` (or an equivalent query
> parameter), and the server resumes after that id. Retention is bounded and server-defined; a
> server MAY drop the oldest events and SHOULD signal a gap to a lagging subscriber.

That sentence governs exactly one case: the client **sends** a cursor. It is silent on the case
that dominates in practice — a subscriber connecting with **no** cursor at all. That is not an
exotic case: a browser `EventSource` sends `Last-Event-ID` only on an automatic *reconnect*, so
every fresh page load, in every client, is a cursorless connect. The draft has nothing to say about
the commonest subscribe there is.

Two conformant servers may therefore reasonably do opposite things on that connect, and a client
author reading the text as written would reasonably build for "no cursor, no replay".

The reference host replays **the whole retained ring**, deliberately: `last_event_id()`
(`host/src/lib.rs`) reads the header or an `?after=` fallback and documents its own default as
"0 (replay all retained) if absent or unparsable"; `EventBus::subscribe` (`host/src/events.rs`)
selects `ring.iter().filter(|e| e.seq > after)`, so `after = 0` matches every retained event and
flushes it ahead of the live tail. `sse_delivers_replay_and_honors_last_event_id`
(`host/src/http_tests.rs`) asserts exactly that with **no header sent** — the behavior is pinned by
test, not incidental.

A client built from the draft alone therefore mistook replay-on-connect for a host defect, and the
plausible naive outcome is a visible repaint on every page open.

## Decision

Add one sentence to §{{event-sse}}, immediately after "…and the server resumes after that id.":

> A subscriber that sends no cursor is making no claim about what it has already seen: a server MAY
> begin the stream with the topic's retained events, and MAY instead begin at the live tail. A
> client that requires only new events MUST therefore be prepared to receive retained ones it has
> already observed, and SHOULD coalesce or discard them rather than treating each as a distinct
> change.

Three choices in that wording, each deliberate:

1. **`MAY` on both arms, not a mandate.** Servers already differ, both readings were available
   under the current silence, and there is no interoperability argument for forcing one. The
   argument is only that a client must not be *surprised*. Mandating replay would burden a server
   with no ring; forbidding it would break the reference host and its pinned test for no benefit.
2. **The obligation lands on the client.** The client is the only party that can resolve the
   ambiguity safely, because it is the only one that knows what it has already rendered. A client
   written to the old text can break against a replaying server; a client written to this text
   works against either. This is the same division of labor the section already uses for the `gap`
   signal.
3. **`SHOULD coalesce or discard`, mechanism unspecified.** Naming the remedy without prescribing
   one keeps the standard out of client architecture. An example — a short debounce
   into at most one refetch, then a document-signature comparison that suppresses an identical
   repaint — is one workable design among several, not something this standard should require.

## Consequences

- **No implementation change.** The reference host is already conformant under both the old text
  (which did not address this) and the new (which permits what it does).
  `sse_delivers_replay_and_honors_last_event_id` continues to pin the replaying arm; a server that
  chose the live-tail arm would also be conformant.
- **No new feature token and no env flag.** This sits inside `event-subscriptions`, the same shape
  as ADR-0066.
- **Retention, gap signaling, and `Last-Event-ID` resume semantics are untouched.** A lagging
  subscriber still gets `gap`; retention stays bounded and server-defined; a cursor still resumes
  after that id.
- **Client authors gain the warning the draft was missing**, which is the entire point: the failure
  this prevents is not a server bug but a client built on a reasonable misreading.
- A client that ignores the `SHOULD` is not non-conformant, merely likely to repaint more than it
  needs to. That is the correct strength — the cost is efficiency and flicker, never correctness or
  data loss.

## Alternatives considered

- **Mandate replay-from-zero on a cursorless connect.** Rejected: it would burden a server that
  retains nothing, and it converts an efficiency question into a conformance one.
- **Forbid replay without a cursor.** Rejected: it would make the reference host non-conformant
  overnight, break a pinned test, and remove a genuinely useful behavior — a fresh subscriber
  catching up on recent state is often exactly what a client wants.
- **Leave the silence and let each server document its own behavior.** Rejected: that is the status
  quo, and the status quo has already produced a false defect report. Per-server documentation does not help an author writing one client against many
  servers.
