---
status: accepted
summary: >-
  The event of a write goes to everyone who may read the object, also to those who may not read the property that was
  written. It names no property, and the provenance record follows the same rule. A property's read list hides its
  value. It does not hide that the object was written, when, or by whom. Where that must stay private too, the data
  belongs in an object of its own.
---
# ADR-0236: A change event is about the object, not about its properties

**Status.** Accepted. · **Amends:** none · **Feature token:** none · **Driven by:** the question of what a property's
read list covers · **Relates to:** ADR-0020, ADR-0039, ADR-0083, ADR-0109, ADR-0120, ADR-0127, ADR-0148, ADR-0149,
ADR-0157, ADR-0158, ADR-0220, ADR-0226, ADR-0228. No code, `wit/`, x-restact schema or registry change.

## Context

More people can be allowed to read an object than to read one of its properties. For a caller whom the property's read
list leaves out, a `GET` answers as if the property were absent, and the entity tag that caller gets does not change
when only that property does.

A write of the property still publishes `onChange`, and the event names the object and the writer. So a reader of the
object learns that it was written, when, and by whom, although a `GET` shows that reader nothing new.

## Decisions

- **D1. The object's `read` decides who gets the event.** The read list of a declared property is not asked, on a
  live stream, in a replay, for a verb subscription or for a lifecycle hook. A subtree stream asks the object's `list`
  as well (ADR-0228).
- **D2. The event names no property.** It does not say that something is hidden from the reader. A write that
  restates a value publishes the same event, so an event with nothing new to read does not prove that a hidden
  property changed.
- **D3. The provenance record has the same rule.** `?meta=provenance` shows the last writer and the time to everyone
  who may read the object (ADR-0109).
- **D4. Data whose every change is private is an object of its own.** The policy that applies to it then decides who gets its
  events and its provenance record, as it decides who reads it.

## Alternatives considered

- **Deliver the event only to those who may read a property that changed.** The same caller reads the same fact from
  the provenance record, so both would have to change, and the record would need a last writer for each property. The
  server would have to keep the names of the changed properties beside each event for as long as it keeps the event,
  and a name can be private too. An accessor can answer from a property its caller may not read. Its callers would keep
  an old answer and get no sign of it, which `targeted-invalidation` exists to prevent. A read list that is opened
  later would also let out the events from before, unless the replay floor (ADR-0158) followed declarations.
- **Leave the writer out for those readers.** It needs the same stored names, and a payload made for each listener,
  while the Events draft asks for the same subject for every recipient. A missing subject says that something hidden
  changed, and the provenance record still gives the name.
- **A mark on the declaration that keeps its writes quiet.** Those who may read the property would lose the event too.
- **A warning when a read list is declared.** Most authors want the value hidden and nothing else. They would learn to
  ignore it.

## Consequences

- The check at a delivery stays one about the object, and a change event stores nothing more for it.
- The event can tell a reader of the object that something changed which this reader cannot see. It does not say what.
- The time of a write can be private in itself. D4 is the answer there.

## Channel reach (consumer ADR-0052)

Every channel, with no work in any of them. The HTTP API and `restact events tail` show the events. `restact mcp`
forwards no object events, and its `get_provenance` tool shows the record. The data-plane skill states the rule.

## Residual risk

- An author can take a read list for more than it is. The Objects and Events drafts and the docs say what it covers.
- Whoever may read the object can learn how often it is written and by whom. They get no value and no property name,
  and nothing they could not ask for with their own `read`.

## References

ADR-0020, ADR-0039, ADR-0083, ADR-0109, ADR-0120, ADR-0127, ADR-0148, ADR-0149, ADR-0157, ADR-0158, ADR-0220, ADR-0226,
ADR-0228; the "Delivering events to clients (SSE)" and "Security Considerations" sections of the Events draft; the
"Declared Data Properties" section of the Objects draft; the "The provenance facet" section of the Delegation draft.
