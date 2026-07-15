# ADR-0059 — UI catalog v0.3: `page.subscribe` — SSE-driven view invalidation

- Status: accepted
- Date: 2026-07-15

## Context

The v0.2 registry entry for `page.refresh` ([ADR-0058](0058-ui-catalog-v0.2.md)) called itself "a
stand-in for the deferred SSE-driven re-invalidation ([ADR-0039](0039-lifecycle-hooks-and-events.md));
a later push transport is an additive upgrade, not a redesign." The driving consumer has now
designed that upgrade: the tabularasa client (`cognitivegears/tabularasa`, ADR-0006
`spec/decisions/0006-sse-live-updates.md`, approved 2026-07-15) wants live views without the
steady-state cost of full-view polling.

The server facility is already complete — this change is **docs-only**: content-negotiated SSE on
the data-plane `GET` with a replay ring and gap signal (ADR-0039), the gated `event.publish`
capability, registered topic subscriptions delivered off the event-bus tap
([ADR-0045](0045-schedules-and-subscriptions.md)), and the `event-subscriptions` feature token.
Three facts shape the contract:

1. **Topics are exact-match object paths** — no wildcard or prefix fan-out, so a collection view
   cannot hear member writes directly.
2. **Every event is a named SSE event**, and verb-published names are arbitrary, so a generic
   client cannot enumerate them; it can only key on a fixed name set.
3. **The auto-published system event names were host behavior, not spec text.** The draft said a
   server "MAY auto-publish a system event" without naming it; a client keying on
   `onCreate`/`onChange`/`onDelete` would have relied on an undocumented quirk.

## Decision

1. **Registry (`../registries/ui-catalog-nodes.md`): `page` gains `subscribe` (Since v0.3,
   provisional), additive-only as always.** An optional `string[]` of object paths, consumed iff
   discovery advertises `event-subscriptions` (ignored entirely when absent); each entry validated
   against the registry-wide path rule **before any stream is opened** (invalid entries dropped
   individually; non-array treated as absent); strictly an invalidation signal — the client
   subscribes to `GET /v1/<path>` with `Accept: text/event-stream` and re-invokes the current view
   on any data-plane lifecycle event or `gap`, and MUST NOT interpret or render event names or
   payloads beyond treating those names as the invalidation set; clients MAY cap honored entries
   but MUST honor at least the first valid one; page-scoped (each rendered document's own
   `subscribe` governs); independent of `refresh` — both may be declared, neither disables the
   other. The path rule's field enumeration extends to `page.subscribe` entries. The "deliberately
   coarse polling stand-in" placeholder is replaced: `refresh` is now the **time-based** mechanism
   and the working fallback on non-eventing servers; `subscribe` is the **push** mechanism.
2. **`../presentation-verbs.md`:** the §4 object-path conformance requirement extends to
   `page.subscribe` entries (validated before any event stream is opened), and the §6 Events/SSE
   clause is reworked around the push/fallback split, with authoring guidance: the
   **anchor-topic pattern** (a seeded anchor object per collection; action verbs granted
   `event.publish` publish an event named `onChange` to the anchor after mutating any member — an
   ordinary use of the arbitrary-name publish capability), and the recommendation to declare
   `refresh` alongside `subscribe` when staleness matters on servers without the token.
3. **Protocol draft, {#event-publish}:** one sentence pinning the auto-published system event
   names to the corresponding lifecycle hook names (`onCreate`/`onChange`/`onDelete`). The
   auto-publish itself stays MAY; only the naming, when it happens, is pinned. This documents
   existing host behavior (`host/src/wasm_exec.rs`) and changes no behavior anywhere; without it,
   the registry's client obligation would key on an undocumented quirk.

One correction was made against the driving proposal's draft language during review: it claimed
"published events do not trigger hooks or subscriptions." Only the hooks half is true — lifecycle
hooks fire on data-plane mutation, never from the event bus — while a published event **is**
delivered to any registered topic subscription bound to its topic (the draft's Triggers section;
`host/src/registrations.rs` `deliver_event`, which deliberately rate-bounds the
publish→fire→publish loop). The authoring guidance states the accurate form; the tabularasa ADR
carries a matching erratum.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code. Old clients ignore the unknown
  field; a non-eventing server remains conformant unchanged, with `refresh` as the documented
  fallback — the v0.2 promise ("an additive upgrade, not a redesign") is honored literally.
- **The trust boundary gains no new surface.** No event data reaches the DOM, and subscribe paths
  join the existing pre-fetch path-validation regime (fourth entry in the path rule's
  enumeration).
- **Exact-match topics push modeling work onto application authors**: collection views need a
  seeded anchor object that receives lifecycle-named publishes; forgetting the pattern degrades
  silently to `refresh`-cadence freshness rather than failing loudly. Accepted; documented as
  authoring guidance rather than papered over with a wildcard-subscribe protocol change.
- **Custom-named verb events are invisible to a conforming client's fixed listener set.** If a
  real need for arbitrary-name or payload-bearing subscriptions emerges, the additive path is a
  richer entry form in a later registry rev — deferred, not designed now.
- **The conformance reference implementation owes an implementation:** the tabularasa client
  (`client/src/render.ts` and siblings) implements `subscribe` next; the single-file demo does
  not track v0.3.
