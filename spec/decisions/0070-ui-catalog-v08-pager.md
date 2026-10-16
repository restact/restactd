---
status: accepted
summary: >-
  UI catalog v0.8 adds the pager and pagerNav embedded shapes (dataGrid.pager, page.pager) so a
  verb emits one window of a large collection plus input-carrying navigation routes. Window state
  is client-session state; the js-runner's fixed 24 MiB heap makes windowing a correctness
  requirement at scale.
---
# ADR-0070 — UI catalog v0.8: windowed emission — the `pager`/`pagerNav` affordances

Normative rules live in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md);
this record keeps the design choices.

## Context

Through v0.7 every collection surface (the grid [ADR-0065], documents [ADR-0063], the page tree
[ADR-0067], boards and calendars [ADR-0068]) is emitted **whole**: the presentation verb reads its
collection and emits one document containing every row, block or item. At scale that is a
**correctness** problem, not a latency one.

- **A full-table grid render is structurally impossible at large row counts.** The js-runner's
  fixed 24 MiB QuickJS heap (`examples/js-runner/src/lib.rs`), deliberately below the host's 32 MiB
  default per-verb wasm limit (`host/src/wasm_exec/types.rs`) so a runaway script faults
  catchably, is exhausted *building the emitted document* and returns `422 script-error`,
  independent of every raisable knob (`fuel`, `wall_ms`, per-deploy `mem_mb`). The driver is the
  emitted object graph, not byte count, and the failure threshold is not stable, so no fixed "safe
  table size" can be promised without windowed emission.
- Long documents have the same shape: full emission costs first paint, payload and repaint margin
  against the poll interval, and need the identical mechanism by block ranges.

The inbound half already works on the existing protocol: a client carries query pairs in its
session state, passes them as the view verb's input, and re-sends the current `{route, input}` on
every poll/SSE re-render, so window state is pure client-session state. What is missing is
**catalog vocabulary only**: a verb has no honest way to *emit* a navigation affordance that
carries verb input (`link.view` is a bare route), so it cannot hand the client the "next window"
link. This batch registers exactly that and nothing else.

## Decision

**1. Two embedded shapes and two optional attachment fields, Since v0.8. No new node types** (the
shapes are described inline in the `dataGrid` entry; the node-types table is unchanged).

- **`pagerNav`**: one navigation affordance carrying verb input. `label` (required, text; missing
  renders inert, never substituting the route text), `view` (required, a verb route under the
  **full route gate**, validated before wiring; invalid renders inert), `input` (optional object,
  an ordinary `object` as `action.input`). **Client-enforced caps (normative):** string values only
  (a finite number may be coerced to its decimal string), key charset `^[a-zA-Z][A-Za-z0-9_]{0,31}$`,
  at most 8 pairs, values at most 256 characters; **any violation renders the whole affordance
  inert, never truncated-and-used**. Pairs are verb-authored data, never interpreted or rendered,
  always encoded into any serialization.
- **`pager`**: `status` (plain text, never interpreted), `prev`/`next`/`first`/`last` (each an
  optional `pagerNav`, validated independently; a verb omits `prev` on the first window and `next`
  on the last), and `jump` (`pagerNav[]`, the client MAY cap the rendered count).

**2. Attachment: `dataGrid.pager` and `page.pager`.** `dataGrid` is the primary, heap-driven
consumer; long documents window by **block ranges** through the identical mechanism, deliberately
not a separate vocabulary (`page.pager` consumes the shapes by reference). **Nothing on
`pageTree`**: its DOM cost is attacked by collapse-by-default rendering (client-side) and windowing
a tree would fragment the sidebar's model for no measured gain.

**3. The pager is presentation, not protocol.** A verb accepting window input pairs (names
verb-chosen; absent or unknown input falls back to the **first window**) emits that window plus a
`pager` whose entries are ordinary validated routes carrying exactly the pairs that reproduce each
neighboring window. The verb stays stateless per request; window state lives in the client
session's navigation state, so one session's page 2 never repaints another viewer's, and the pairs
re-travel on every poll/`refresh`/`subscribe` re-invocation. `table.pageSize` (client-side slicing
of an already-delivered payload) remains for small read-only tables and is not this mechanism: a
`pager` entry always re-invokes the verb.

**4. No discovery token, deliberately.** This is *client* capability over ordinary verb invocation
with input. An older client ignores the `pager` field (unknown-field rule) and renders the delivered
window fully, without pager affordances.

## Alternatives considered

- **Per-page view objects:** object churn scaling with collection size.
- **Server-stored page state:** one viewer's page 2 would repaint every other viewer of the shared
  view.
- **Client-side pagination of the full payload:** leaves read cost, payload and the heap wall
  untouched; impossible above a few thousand grid rows. `table.pageSize` is retained for small
  tables.
- **Declarative window metadata** (`{start, len, total, paramNames}` with the client computing
  inputs): bakes pagination policy into the generic client; verb-emitted links-with-input keep it
  a dumb renderer.
- **Extending `link`/`cardLink` with `input`:** viable and more general, but touches two widely
  used shapes before any second consumer exists. Kept as the generalization path.

## Consequences

- Docs-only and additive; the node count is unchanged and the route rule's enumeration gains
  `pagerNav.view`.
- The trust boundary gains one tightly capped crossing: verb-authored `input` pairs re-enter a verb
  as invocation input via the client's navigation state, the channel hash-borne query pairs already
  use. The pairs are data end to end (caps enforced before wiring, never interpreted or rendered).
- Per-invocation emission heap is O(window) regardless of collection size, so the heap ceiling
  stops binding on emission. Read-side cost (a sorted or filtered view still visits every row) is
  separate; the verb-tier query that addresses it is ADR-0071.
- Registry permanence applies.

## Channel reach

Presentation documents on any channel that renders the catalog.

## Residual risk

Verb-authored input pairs are untrusted data re-entering a verb; the verb must validate them like
any input.

## References

ADR-0063, ADR-0065, ADR-0067, ADR-0068, ADR-0071.

[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
[ADR-0067]: 0067-ui-catalog-v06-page-tree.md
[ADR-0068]: 0068-ui-catalog-v07-views-relations-embeds.md
