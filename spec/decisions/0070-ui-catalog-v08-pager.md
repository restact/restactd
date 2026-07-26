# ADR-0070 — UI catalog v0.8: windowed emission — the `pager`/`pagerNav` affordances

- Status: accepted
- Date: 2026-07-26

## Context

Through v0.7 every collection surface in the catalog — the editable grid ([ADR-0065]), documents
([ADR-0063]), the page tree ([ADR-0067]), boards and calendars ([ADR-0068]) — is emitted **whole**:
the presentation verb reads its collection and emits one document containing every row, block, or
item. The driving consumer (`cognitivegears/tabularasa`, its **M12 "Hardening"** milestone)
measured what that costs at scale — 100/1k/5k/10k-unit fixtures through both the verb plane and
the real client (its `docs/notes/m12-performance.md`, the T12.5/T12.6/T12.7 measurement record,
2026-07-25; design draft `docs/plans/m12-upstream-proposals.md`; batch approved by the consumer's
owner, Chris, on 2026-07-26) — and the headline is not a latency number but a **correctness**
finding:

- **The plain full-table grid render is structurally impossible at 5k and 10k rows.** The
  reference js-runner's hardcoded 24 MiB QuickJS heap (deliberately below the host's default
  32 MiB per-verb wasm limit so a runaway script faults catchably) is exhausted *building the
  emitted document*, returning `422 script-error` independent of every raisable knob (`fuel`,
  `wall_ms`, per-deploy `mem_mb` up to the 512 MiB ceiling — all tried, none help; the heap cap
  is inside the runner). The driver is the emitted **object graph**, not the byte count — the
  10k document (4.7 MB serialized) renders while the 5k grid (~4.4 MB) fails on its ~5-nodes-
  per-row cell/facet apparatus — and the observed failure threshold is not even stable (422 at
  5k in one recorded condition set, ~9.3k in another), so **no fixed "safe table size" can be
  promised without windowed emission**. Windowing is a correctness fix at ≥5k grid rows, not an
  optimization.
- The document surface misses its budgets by margin, not by wall: first paint 1.9 s at 10k
  blocks against a 1 s budget, 4.7 MB payload per render/poll, repaint 2.4 s against the
  consumer's 2.5 s poll interval with no headroom. Long documents need the identical window
  mechanism, by block ranges.
- The grid's 10k repaint (5.6 s trigger→visible) exceeds the poll interval outright; the
  decomposition shows it is dominated by re-invoking the full-view verb. Shrinking the
  re-emitted view is the fix that reaches both ends of that number at once.

The consumer's channel spike confirmed the **inbound half already works end-to-end** on the
existing protocol: its client carries query pairs in its session hash, passes them as the view
verb's input on invocation, and re-sends the current `{route, input}` on every poll/SSE
re-render — window state as pure client-session state, no server involvement. What is missing is
**catalog vocabulary only**: a verb has no honest way to *emit* a navigation affordance that
carries verb input (`link.view`/`card.link.view` are bare routes), so it cannot hand the client
the "next window" link that reproduces the neighboring window. This batch registers exactly that
affordance and nothing else.

## Decision

**1. Registry ([`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md)): two new
embedded shapes and two optional attachment fields — Since v0.8, additive-only as always. No new
node types** (the shapes are described inline in the `dataGrid` entry, as the registry describes
`form.fields[]`, the v0.5 grid shapes, `treeItem`, and the v0.7 shapes — not `type`-bearing
nodes; they do not enter the node-types table, which stays at 34).

**`pagerNav`** (embedded shape) — one windowed-navigation affordance, a navigation entry that
carries verb input:

- `label` — string (**required**): the visible text, as text; missing/empty ⇒ the affordance
  renders inert, never substituting the route text (the `link.label` posture).
- `view` — string (**required**): a verb route under the **full route gate** — the route rule's
  grammar **plus discovery resolvability**, the `viewEmbed.view` posture — validated before any
  wiring; missing/invalid ⇒ inert.
- `input` — object (optional): the verb input the affordance carries — string-valued pairs the
  client encodes into its own session navigation state so activation invokes `view` with exactly
  these pairs as verb input. **Client-enforced caps (normative):** string values only (a finite
  number may be coerced to its decimal string), key charset `^[a-zA-Z][A-Za-z0-9_]{0,31}$`, at
  most 8 pairs, values at most 256 characters; **any violation renders the whole affordance
  inert — never truncated-and-used**. The pairs are verb-authored data, never interpreted or
  rendered, always encoded (never spliced raw) into any serialization. **No new field kind**: an
  ordinary `object`, the `action.input` precedent.

**`pager`** (embedded shape) — the affordance group a windowed surface emits:

- `status` — string (optional): the verb-authored window description (e.g. "Rows 201–400 of
  10,000"), plain text, never interpreted.
- `prev` / `next` / `first` / `last` — each an optional embedded `pagerNav`, validated
  independently (a failing entry is inert without affecting siblings); a verb omits `prev` on
  the first window and `next` on the last.
- `jump` — optional `pagerNav[]`: direct window entries; the client MAY cap the rendered count
  (e.g. at 9), non-normative.

**2. Attachment points: `dataGrid` and `page` each gain an optional `pager` field.** `dataGrid`
is the primary, heap-wall-driven consumer; `page` is justified by the document surface's own
numbers (first paint, payload, repaint margin above) — long documents window by **block ranges**
through the identical mechanism, deliberately not a separate "page-window" vocabulary (the
shapes are documented once, on `dataGrid`; `page.pager` consumes them by reference, the
`text.runs` posture). **Nothing on `pageTree`, deliberately:** the tree's measured DOM cost is
attacked by collapse-by-default rendering (client-side, no vocabulary) and its verb cost by
read-side levers; windowing a *tree* would fragment the sidebar's mental model for no measured
gain.

**3. The windowed-emission contract: the pager is presentation, not protocol.** A verb that
accepts window input pairs (names verb-chosen, e.g. `winStart`/`winLen`; unknown or absent input
falls back to the **first window** — the standing verb-input posture) emits the corresponding
window plus a `pager` whose entries are ordinary validated routes carrying exactly the input
pairs that reproduce each neighboring window. The verb stays stateless per request; window state
lives in the client session's own navigation state, so one session's page-2 never repaints
another viewer's, and the current pairs re-travel on every poll/`refresh`/`subscribe`
re-invocation — a window survives repaints with no server state. `table.pageSize` (client-side
slicing of an already-delivered full payload) remains registered for small, read-only tables and
is explicitly **not** this mechanism: `pageSize` never issues a request; a `pager` entry always
re-invokes the verb for a new window.

**4. No discovery token, deliberately.** As in v0.4–v0.7: the affordances describe *client*
capability over ordinary verb invocation with input — already universal on every conformant
server. There is no optional server feature to gate on. Old client + v0.8 document = the `pager`
field is ignored (unknown-field rule) and the delivered window renders fully, just without pager
affordances; new client + older document = byte-identical behavior.

*Rejected alternatives* (from the consumer's approved draft):

- **Per-page view objects** (a stored view object per window) — absurd object churn scaling
  with collection size × window size; rejected.
- **Server-stored page state** (the verb remembers which window a viewer is on) — one user's
  page-2 click repaints every other viewer of the shared view (the consumer's multi-user
  views-as-objects reasoning); rejected.
- **Client-side pagination of the full payload** — leaves read cost, payload, and the heap wall
  untouched; the wall makes this not merely inferior but *impossible* above ~5k grid rows.
  Rejected as the mechanism; `table.pageSize` is retained for small read-only tables.
- **Declarative window metadata** (`{start, len, total, paramNames}`, the client computing
  prev/next inputs itself) — bakes pagination *policy* into the generic client, whereas
  verb-emitted affordances keep the client a dumb renderer of links-with-input, the house
  posture; rejected.
- **Extending `link`/`cardLink` with `input` instead of a dedicated `pagerNav`** — viable and
  more general, but it touches two existing widely-used shapes and invites input-carrying links
  everywhere before any second consumer exists. **Kept as the noted generalization path** if a
  second consumer materializes and upstream prefers it then.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync (as [ADR-0059]/[ADR-0063]/[ADR-0065]/[ADR-0067]/[ADR-0068]). The registry's
  node count is **unchanged (34)** — two inline embedded shapes (`pagerNav`, `pager`) and two
  optional fields (`dataGrid.pager`, `page.pager`); the route rule's enumeration gains
  `pagerNav.view`.
- **The trust boundary gains one new crossing, tightly capped.** Verb-authored `input` pairs
  re-enter a verb as invocation input via the client's own navigation state — the same channel
  the client's hash-borne query pairs already travel (the consumer's standing trust-boundary
  crossing for verb input), now emittable from a document. The pairs are data end to end: caps
  enforced before wiring (charset/count/length, violation ⇒ inert, never truncated-and-used),
  never interpreted, never rendered, always encoded into any serialization; `pagerNav.view`
  passes the full route gate before any wiring. No new interpretation surface exists anywhere in
  the path.
- **Correctness at scale becomes promisable.** With windowed emission, per-invocation emission
  heap is O(window) regardless of collection size — the 24 MiB runner ceiling stops binding on
  emission, and the unstable full-render threshold stops mattering. (Read-side cost — a
  sorted/filtered view still visits every row — is deliberately **not** this batch's concern; it
  is a separate, orthogonal ask tracked in the consumer's decision package.)
- **The forward-compat valves pay off again.** Unknown field ⇒ ignored: a pre-v0.8 client
  renders a windowed document fully, minus pager affordances — additive against a v0.7 client
  with zero breakage; there is nothing to version-negotiate.
- **The conformance reference implementation owes an implementation.** After this merges, the
  tabularasa client transcribes v0.8 into its `nodes.json` (bumping `source.rev`), implements
  pager rendering and navigate-with-input (its named client gap: `targetHash`/`go`/`renderLink`
  carrying input pairs), its engine verbs adopt windowed emission, and its ADR-0015 records the
  consumer-side decisions (its T12.8–T12.10).
- Registry permanence applies as always: these contracts cannot be un-shipped, only superseded —
  the reason the batch was approved by the consumer's owner before being carried upstream.

[ADR-0059]: 0059-ui-catalog-v0.3-subscribe.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
[ADR-0067]: 0067-ui-catalog-v06-page-tree.md
[ADR-0068]: 0068-ui-catalog-v07-views-relations-embeds.md
