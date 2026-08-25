# ADR-0096 — A cursorless SSE subscribe: say what the server may do

- Status: accepted
- Date: 2026-08-24
- Amends: [ADR-0039](0039-lifecycle-hooks-and-events.md)
- Feature token: `event-subscriptions` (unchanged — no new token; this clarifies an existing
  feature's wording, it does not add behavior)
- Env flag: none
- Implementation delta: **none.** The reference host already behaves as this ADR permits, and its
  existing test already pins that arm. This is a draft-text clarification only.

## Context

§"Delivering events to clients (SSE)" ({{event-sse}}) says, in full, on the subject of replay:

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

This was surfaced by the downstream consumer `cognitivegears/tabularasa`, where it was carried for
a day as a suspected **host conformance defect** before investigation cleared the host and found
that the draft simply cannot answer the question. That consumer absorbs the burst safely today only
because its own ADR-0006 went and measured the host's actual behavior and designed a
debounce-then-signature-dedup path around it — a step the draft never told anyone to take. Its
behavior matrix records the residue as an accepted cost of one redundant fetch per page open. An
implementer starting from the draft alone would meet the same surprise with no such warning; the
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
   one keeps the standard out of client architecture. The consumer's own answer — a short debounce
   into at most one refetch, then a document-signature comparison that suppresses an identical
   repaint — is one workable design among several, not something this standard should require.

## Consequences

- **No implementation changes.** The reference host is already conformant under both the old text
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
  quo, and the status quo already produced one false conformance-defect report in a downstream
  consumer. Per-server documentation does not help an author writing one client against many
  servers.
