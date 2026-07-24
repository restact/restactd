# ADR-0068 — UI catalog v0.7: multi-kind views, relations, and embeds (`board` + `calendar` + `viewEmbed`, relation editing)

- Status: accepted
- Date: 2026-07-23

## Context

The catalog through v0.6 gives the generic client documents ([ADR-0063]'s block editing), one
database view — the editable grid ([ADR-0065]) — and the workspace shell ([ADR-0067]'s page
tree). The driving consumer (`cognitivegears/tabularasa`, its **M11 "Databases II"** milestone;
plan `docs/plans/m11-databases-ii.md` Part 2 in that repo, decided and approved by the consumer's
owner, Chris, on 2026-07-23; consumer-side decision record: that repo's **ADR-0014**) now needs
the second database tier: **kanban and calendar views** over the same schema, **relations and
rollups** across tables, and **database views embedded as live blocks inside document pages** —
four views over one schema with zero client domain knowledge.

Three of those needs are genuine vocabulary gaps; everything else on the milestone's surface
needs **no vocabulary at all**, keeping the batch honestly minimal (the shape of every catalog
batch since v0.2, [ADR-0058]):

- **Kanban** has semantics no existing node carries — a group-move commit contract (drag a card
  from "Todo" to "Doing" = write `"Doing"` into the row's group field). The load-bearing
  observation: **a kanban card move is a cell write** — the commit payload is exactly the `edit`
  facet's `{target, field, value}`, so kanban ships with **zero new mutation machinery**; the
  gap is purely descriptive (columns of cards + the move contract).
- **Calendar** has semantics no existing node carries — date placement with an honest undated
  section. Which month the user is looking at is per-session presentation state, so the split is
  the tree-disclosure precedent: the **verb emits items and stored dates only** (it never reads
  a clock — the consumer's CI-replay determinism rule); the **client** owns month layout,
  navigation, and the today marker, client-local and never round-tripped.
- **Embeds** need one node carrying a view route the client renders on a nested surface (D-2
  below).
- **Relation editing** needs an honest id-round-tripping editor: one `edit`-facet kind, one
  column field, one embedded shape (D-3/D-4 below).
- **Gallery needs nothing** — it is a `grid` of `card`s, pure composition of v0 vocabulary. The
  kanban *mutation* path needs nothing (the shipped cell-write verb + existing `action` nodes),
  and view management/config forms need nothing (existing `form`/`action`/`link`) — the batch
  staying honest about minimality.

**Docs-only**, as v0.4–v0.6: the commit path is ordinary verb invocation, already universal, so
no host code, no WIT, no OpenAPI, and no js-runner change — nothing to rebuild or resync (unlike
[ADR-0061]'s runner resync).

Four contested points were ruled by the consumer's owner (Chris) on 2026-07-23, each as
recommended, before this change was carried upstream:

1. **D-1 — mint `board` + `calendar`; compose gallery from `grid`+`card`; do not parameterize
   `dataGrid`.** Kanban and calendar have semantics no existing node carries — composing them
   from `columns`/`grid` would push board/calendar meaning into client heuristics keyed on
   placement, the exact fork [ADR-0067]'s D-1 rejected for trees. Gallery, by contrast, *is* a
   grid of cards — minting a `galleryCard` would duplicate `card` for a display-only scope.
   Parameterizing `dataGrid` (a `mode` enum) was rejected: the three documents share almost no
   field shape with the grid (columns-of-cells vs. columns-of-cards vs. dated items), so a mode
   flag would union three contracts into one node — the `table`-overload mistake [ADR-0065]'s
   D-1 already refused. Cost: +3 nodes with D-2, +5 embedded shapes, registry **31 → 34**.
2. **D-2 — mint `viewEmbed` + a client nested render surface, not verb-side inlining.** The
   consumer's roadmap letter (written pre-M10) said "start with verb-side inlining"; two facts
   postdate it. First, its M10 built exactly the needed machinery — an independent second render
   surface (validated route → fetched catalog doc → the identical renderer and validator gates →
   its own subscribe/poll lifecycle, container-scoped repaints proven not to disturb an active
   editor). Second, inlining now has a named drift hazard: verbs cannot invoke verbs, so
   inlining means the grid-interpreter logic exists twice (hand-duplicated — the
   maintain-N-copies drift class the consumer's tooling was built to kill) or a verb build step
   is invented. Ruled for the node; the deviation from the roadmap's letter is recorded as
   authority in the consumer's ADR-0014 (its established precedent for such deviations). Also
   material: independent per-embed SSE topics vs. the consumer's 4-topic page budget, and
   per-surface repaint vs. page-level repaint under an active editor.
3. **D-3 — relation editing is `editFacet.kind: "relation"` + column-level `choices`, not
   label-resolving `select` reuse.** Ids round-trip; labels don't — label collisions make writes
   ambiguous, and renames silently break the mapping. The picker's candidates are emitted **once
   per column, never per cell** (`gridColumn.choices`): the consumer's measured payload lesson —
   per-cell facet repetition already dominates grid payload; per-cell choice lists would
   multiply it by row count. Cost: one enum member, one field, one shape. The select-reuse
   alternative is zero vocabulary but writes-by-display-string — rejected.
4. **D-4 — relations are multi-valued (a JSON-encoded id array) from day one; a single-link
   constraint is deferred.** One stored shape from the start: single is a later *restriction*
   flag, whereas multi-after-single is a stored-format migration. (Storage semantics live in the
   consumer; what enters the registry is the committed value shape — the JSON-encoded id
   array — in the `relation` kind's contract.)

## Decision

**1. Registry ([`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md)): three
new nodes `board`, `calendar`, `viewEmbed`, five embedded shapes, and two additive growths on
existing shapes — Since v0.7, additive-only as always.**

**`board`** (new node) — a grouped card board, the kanban surface:

- `columns` — `boardColumn[]` (**required**): the columns, in order (column order is emission
  order); no valid columns ⇒ the whole node is an inert placeholder (the standing
  unknown/degraded rule).
- `move` — the **`cardMove`** embedded shape `{verb*, field*}`: the board-level card-move commit
  contract. `verb` under the route rule, `field` a non-empty string (the group-field id, sent
  verbatim, never displayed); missing or invalid ⇒ cards render without move affordances.

**Card moves are cell writes.** When `move` validates **and** a card's `target` passes the path
rule, the client offers per-card move affordances (menu/keyboard **required**, drag optional
polish through the same contract or not at all — the [ADR-0067] posture) committing
**`{target, field: move.field, value: <destination column's value>}`** to `move.verb` — the
`edit` facet's commit payload, deliberately. A card with an invalid/missing `target` renders
without move affordances (move-independent — the `treeItem` independent-gates precedent).
`boardColumn.value` is an **opaque token, never interpreted** by the client; the empty string
`""` is valid — the ungrouped column. Structural, non-optimistic commit discipline; impossible
moves are the server's to reject.

**Embedded shapes** (described inline in the node entries, as the registry describes
`form.fields[]`, the v0.5 grid shapes, and `treeItem` — not `type`-bearing nodes; they do not
enter the node-types table):

- **`boardColumn`** — `{label*, value*, cards?, add?}`: `label` the header text (text rule);
  `value` the group-field value (opaque, verbatim commit data, `""` = ungrouped; a non-string ⇒
  not a move destination); `cards` (`boardCard[]`, an empty column still renders — a valid
  destination); `add` (`node[]`, entries expected to be `action` nodes, each validated
  independently — the `gridColumn.menu` precedent).
- **`boardCard`** — `{label*, target?, edit?, fields?}`: `label` the visible text; `target` the
  card's underlying row under the path rule — its move identity, never fetched, travels only as
  commit input; `edit` the inline title editor (the `edit` facet contract, `value` defaults to
  `label`); `fields` display-only field/badge nodes.
- **`cardMove`** — `{verb*, field*}` as above.

**`calendar`** (new node) — a date-placed item collection:

- `items` — `calendarItem[]` (**required**): the items. A `calendar` with no valid items renders
  as an **honest empty month, not a placeholder** — an empty collection is valid data
  (deliberately unlike `dataGrid`/`pageTree`/`board`, whose empty required member leaves nothing
  to lay out; the month grid is client presentation and renders meaningfully at zero items).

The **client** owns month-grid layout, month navigation, and the today marker — presentation
state, client-local like tree disclosure, never round-tripped ("today" comes from the client's
own clock: presentation, not data); the server emits items and their stored dates only, and the
emitting verb never reads a clock.

- **`calendarItem`** — `{date?, label*, target?, edit?}`: `date` consumed iff a string matching
  `^\d{4}-\d{2}-\d{2}$` (a client-fixed pattern, not an author regex — the advisory-validation
  rule preserved); an item whose `date` is absent or non-conforming renders in an explicit
  **"No date" section — never hidden** (data honesty over false blanks). `label` the visible
  text; `edit` the inline label editor (`value` defaults to `label`); `target` the item's
  underlying row under the path rule — **consumed by no `calendar` contract in this version**,
  registered so the shape matches `boardCard` and a later contract (the consumer's deferred
  click-through / date-move tier) can consume it without a shape change.

**`viewEmbed`** (new node, D-2) — an inline live embed of another view's document:

- `view` — string (**required**): a verb route under the **full route gate** — the route rule's
  grammar **plus discovery resolvability** — validated before any fetch; missing/invalid ⇒ the
  node renders inert (no fetch, no subscription).
- `label` — string: the embed's caption, as text.

The client renders the fetched catalog document on a **nested render surface** with its own
subscribe/refresh lifecycle, through the same generic renderer and validation gates; facets
inside the embedded document behave exactly as on a first-class surface. **Recursion is capped
structurally**: nested surfaces mount only from the main content surface — a `viewEmbed`
encountered inside another embed's document or a sidebar/nav surface renders as a validated
`link` instead (navigable, never recursed).

**2. `edit` facet extension — the `relation` kind (D-3/D-4).** The `kind` whitelist grows to add
**`relation`**: the current value is a **JSON-encoded array of opaque id tokens**, rendered as
removable chips plus a picker fed by the **column's** `choices`; commit posts the JSON-encoded
id array as `value` through the unchanged commit contract (triggers, one-in-flight queueing,
pending/revert, silent-`ok` — all exactly the v0.4 contract). Unknown-`kind` degradation is
unchanged and is the point: a pre-v0.7 client renders relation cells read-only — the
[ADR-0063]/[ADR-0065] forward-compatibility valve paying off a second time.

**3. `gridColumn` growth — `relation`/`rollup` types and column-level `choices` (D-3).**
`gridColumn.type` grows **`relation`** (cells display the verb-emitted display string as text;
editing via the `relation` kind) and **`rollup`** (a display hint only — right-aligned,
read-only posture; rollup cells carry no `edit` facet by construction). `gridColumn` gains
optional **`choices`** (`relationChoice[]`, the shape `{id*, label*}` — `id` an opaque,
never-displayed commit token, the `compose` `types[].type` posture; `label` the picker text):
the relation editor's candidate list, emitted **once per column, never per cell** (the payload
rule the field exists for); consumed only when `type` is `"relation"`, present-but-unconsumed
otherwise (the standing `edit.options` posture). Both type values fall back to `text` on a
pre-v0.7 client (the strict-whitelist fallback), with `choices` ignored (unknown-field rule).

**4. No discovery token, deliberately.** As in v0.4–v0.6: the new nodes and kinds describe
*client* capability; the commit path is ordinary verb invocation, available on every conformant
server. There is no optional server feature to gate on — gating would invert the established
pattern (`upload`/`binary-values`, `page.subscribe`/`event-subscriptions`). Old client + v0.7
document = the three nodes render as inert placeholders (unknown type), relation cells render
read-only, `relation`/`rollup` columns fall back to `text` — additive growth by construction;
new client + older document = byte-identical behavior.

*Rejected alternatives:*

- **Parameterizing `dataGrid` with a `mode` enum** (D-1) — the three documents share almost no
  field shape with the grid; a mode flag would union three contracts into one node, the
  `table`-overload mistake [ADR-0065] refused. Sibling nodes win.
- **Minting a `galleryCard`** (D-1) — gallery is a `grid` of `card`s; a dedicated node would
  duplicate `card` for a display-only scope. Zero-exerciser vocabulary is cut, as in every batch.
- **Verb-side inlining of embedded views** (D-2, the consumer roadmap's letter) — interpreter
  duplication (verbs cannot invoke verbs) or an invented verb build step; the page doc's
  subscribe list would carry the embedded tables' anchors (colliding with the consumer's 4-topic
  cap at two embeds); page-level repaint on every table edit fights active-editor preservation;
  page payload grows by the full grid. The nested-surface machinery already exists in the
  consuming client.
- **Label-resolving `select` reuse for relation editing** (D-3) — zero new vocabulary, but
  writes-by-display-string: label collisions make writes ambiguous, renames silently break the
  mapping, and the committed value would not round-trip.
- **Per-cell relation choice lists** (D-3) — multiplies the measured dominant payload term by
  row count; `choices` is per-column by design.
- **Single-valued relations first** (D-4) — forces a stored-format migration to reach multi;
  the multi shape admits a later single-link *restriction* flag instead.
- **A board-move contract distinct from the cell-write payload** — a card move *is* a
  select-field write; a second commit shape would duplicate the `edit` contract for no
  expressive gain.
- **Round-tripped calendar month state** (a server-held current-month field) — per-session
  presentation state; round-tripping it would make one user's month click repaint another's
  calendar. Client-local, the tree-disclosure precedent.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync (as [ADR-0059]/[ADR-0063]/[ADR-0065]/[ADR-0067]). The registry grows
  **31 → 34 nodes** (`board`, `calendar`, `viewEmbed`), plus five inline embedded shapes
  (`boardColumn`/`boardCard`/`cardMove`/`calendarItem`/`relationChoice`) and the
  `editFacet`/`gridColumn` growths; the route rule's enumeration gains the board move `verb` and
  `viewEmbed.view`, the path rule's gains the board card's and calendar item's `target`, and the
  facet-contracts intro's carrier framing extends to the board/calendar shapes.
- **The trust boundary gains no new *kind* of surface.** Every crossing is already-patterned:
  the embed route under the full route gate on a nested surface (the consuming client's shipped
  second-surface machinery), board/calendar targets under the path rule as verbatim commit
  input, `boardColumn.value` and `relationChoice.id` as opaque never-displayed commit tokens
  (the `compose.types[].type` posture), the `date` pattern a client-fixed constant (no author
  regex), labels as text nodes, and the one recursion hazard closed structurally
  (embed-in-embed ⇒ validated `link`, never recursed).
- **Kanban mutation adds no vocabulary and no verbs.** The move contract names an existing
  cell-write verb and the `edit`-facet payload; add-card affordances are ordinary `action`
  nodes. The client never learns what "kanban" means beyond the board document.
- **The forward-compat valves paid off again.** Unknown type ⇒ inert placeholder (three new
  nodes), unknown `kind` ⇒ read-only (relation cells), enum fallback ⇒ `text`
  (`relation`/`rollup` columns), unknown field ⇒ ignored (`choices`) — all additive against a
  v0.6 client with zero breakage.
- **The conformance reference implementation owes an implementation.** The tabularasa client
  transcribes v0.7 into its `nodes.json` (bumping `source.rev`), implements the board, calendar,
  and nested-embed renderers, the relation chips/picker editor, and the rollup display posture,
  and records the engine architecture and the D-2 roadmap deviation in its **ADR-0014** (the
  consumer-side record of this batch), after this merges, per its spec-change process.
- Registry permanence applies as always: these contracts cannot be un-shipped, only superseded —
  the reason all four contested points were ruled before this change was carried upstream.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0059]: 0059-ui-catalog-v0.3-subscribe.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
[ADR-0067]: 0067-ui-catalog-v06-page-tree.md
