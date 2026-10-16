---
status: accepted
summary: >-
  UI catalog v0.7 adds board (kanban; card moves are cell writes), calendar (client-owned month
  layout, "No date" section) and viewEmbed (nested render surface, structurally recursion-capped)
  nodes, the relation edit kind with per-column choices, and relation/rollup column types.
---
# ADR-0068 — UI catalog v0.7: multi-kind views, relations, and embeds (`board` + `calendar` + `viewEmbed`, relation editing)

Normative rules live in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md);
this record keeps the design choices. `viewEmbed` was later amended by ADR-0069 (block `move`/
`remove` facets) and ADR-0078 (embed chrome); see the registry for the current node entry.

## Context

The catalog through v0.6 gives the generic client documents ([ADR-0063]), one database view, the
editable grid ([ADR-0065]), and the workspace shell ([ADR-0067]). The second database tier needs
**kanban and calendar views** over the same schema, **relations and rollups** across tables, and
**database views embedded as live blocks inside document pages**: four views over one schema with
zero client domain knowledge.

Three needs are genuine vocabulary gaps; everything else needs none, keeping the batch minimal
([ADR-0058]):

- **Kanban** has a group-move commit contract (drag a card from "Todo" to "Doing" writes `"Doing"`
  into the row's group field). The load-bearing observation: **a card move is a cell write**, whose
  payload is exactly the `edit` facet's `{target, field, value}`, so kanban ships with zero new
  mutation machinery; the gap is purely descriptive.
- **Calendar** has date placement with an honest undated section. Which month is shown is
  per-session presentation state, so the split follows the tree-disclosure precedent: the **verb
  emits items and stored dates only** (it never reads a clock); the **client** owns month layout,
  navigation and the today marker, client-local and never round-tripped.
- **Embeds** need one node carrying a view route rendered on a nested surface (D-2).
- **Relation editing** needs an id-round-tripping editor (D-3, D-4).
- **Gallery needs nothing**: it is a `grid` of `card`s. Kanban mutation, view management and config
  forms ride existing `action`/`form`/`link` nodes.

Docs-only, as v0.4-v0.6: no host, WIT, OpenAPI or js-runner change.

Four contested points were decided:

1. **D-1: mint `board` + `calendar`; compose gallery from `grid`+`card`; do not parameterize
   `dataGrid`.** Composing kanban and calendar from `columns`/`grid` would push their meaning into
   client heuristics keyed on placement, the fork ADR-0067's D-1 rejected for trees. Gallery *is* a
   grid of cards, so a `galleryCard` would duplicate `card`. A `dataGrid` `mode` enum was rejected:
   the three documents share almost no field shape with the grid, so a flag would union three
   contracts into one node, the `table`-overload mistake ADR-0065's D-1 refused.
2. **D-2: mint `viewEmbed` + a client nested render surface, not verb-side inlining.** The client
   already has an independent second render surface (validated route, fetched catalog document, the
   identical renderer and validator gates, its own subscribe/poll lifecycle, container-scoped
   repaints that do not disturb an active editor). Inlining has a drift hazard: verbs cannot invoke
   verbs, so the grid-interpreter logic would exist twice or a verb build step would be invented.
   Material too: independent per-embed SSE topics versus a page's subscription budget, and
   per-surface versus page-level repaint under an active editor.
3. **D-3: relation editing is `edit.kind: "relation"` + column-level `choices`, not label-resolving
   `select` reuse.** Ids round-trip; labels do not: label collisions make writes ambiguous and
   renames silently break the mapping. Candidates are emitted **once per column, never per cell**,
   because per-cell facet repetition already dominates grid payload.
4. **D-4: relations are multi-valued (a JSON-encoded id array) from day one.** Single is a later
   *restriction* flag, whereas multi-after-single is a stored-format migration. The registry holds
   only the committed value shape.

## Decision

**1. Three new nodes, five embedded shapes, two additive growths, Since v0.7.**

**`board`**: `columns` (`boardColumn[]`, required; no valid columns is an inert placeholder) and
`move` (the `cardMove` shape `{verb*, field*}`: `verb` under the route rule, `field` the group-field
id, sent verbatim, never displayed; missing or invalid means no move affordances). When `move`
validates and a card's `target` passes the path rule, the client offers per-card move affordances
(menu/keyboard required; drag optional through the same contract, the ADR-0067 posture) committing
**`{target, field: move.field, value: <destination column's value>}`**. A card without a valid
`target` has no move affordance. `boardColumn.value` is an **opaque token never interpreted**; `""`
is valid (the ungrouped column). Commits are structural and non-optimistic; impossible moves are
the server's to reject.

- `boardColumn` `{label*, value*, cards?, add?}`: an empty column still renders (a valid
  destination); `add` entries are `action` nodes validated individually (the `gridColumn.menu`
  precedent).
- `boardCard` `{label*, target?, edit?, fields?}`: `target` is the card's row (move identity, never
  fetched); `edit` is the inline title editor; `fields` are display-only nodes.

**`calendar`**: `items` (`calendarItem[]`, required). A calendar with no valid items renders as an
**honest empty month, not a placeholder** (an empty collection is valid data and the month grid is
client presentation). The client owns layout, navigation and the today marker (its own clock).
`calendarItem` `{date?, label*, target?, edit?}`: `date` is consumed iff it matches
`^\d{4}-\d{2}-\d{2}$` (a client-fixed pattern, not an author regex); an item with an absent or
non-conforming date renders in an explicit **"No date" section, never hidden**. `target` is
registered for shape parity with `boardCard` and consumed by no calendar contract in this version.

**`viewEmbed`**: `view` (required, a verb route under the **full route gate**, grammar plus
discovery resolvability, validated before any fetch; invalid renders inert with no fetch or
subscription) and `label` (caption). The client renders the fetched document on a nested surface
through the same renderer and gates; facets inside behave as on a first-class surface. **Recursion
is capped structurally**: nested surfaces mount only from the main content surface, and a
`viewEmbed` inside another embed's document or a sidebar/nav surface renders as a validated `link`.

**2. `edit` kind `relation`.** The value is a **JSON-encoded array of opaque id tokens**, rendered
as removable chips plus a picker fed by the column's `choices`; commit posts the JSON-encoded array
as `value` through the unchanged commit contract. A pre-v0.7 client renders relation cells
read-only (the unknown-`kind` valve).

**3. `gridColumn` growth.** `type` gains `relation` (display string as text; edit via the `relation`
kind) and `rollup` (a display hint, read-only by construction; no `edit`). `gridColumn` gains
optional `choices` (`relationChoice[]` `{id*, label*}`; `id` an opaque never-displayed token),
consumed only when `type` is `relation`. Both types fall back to `text` on an older client, with
`choices` ignored.

**4. No discovery token, deliberately.** As in v0.4-v0.6, these are *client* capability and the
commit path is ordinary verb invocation. Old client plus a v0.7 document renders the three nodes as
inert placeholders; a new client on an older document is byte-identical.

## Alternatives considered

- **`dataGrid` `mode` enum** and **`galleryCard`** (D-1): above.
- **Verb-side inlining of embeds** (D-2): interpreter duplication or an invented build step; the
  page document's subscribe list would carry the embedded tables' anchors, exhausting a page's
  subscription budget at a couple of embeds; page-level repaint on every table edit fights
  active-editor preservation; page payload grows by the full grid.
- **Label-resolving `select` reuse for relations** (D-3): writes by display string.
- **Per-cell relation choice lists** (D-3): multiplies the dominant payload term by row count.
- **Single-valued relations first** (D-4): forces a stored-format migration.
- **A board-move contract distinct from the cell-write payload:** a second commit shape duplicating
  `edit` for no gain.
- **Round-tripped calendar month state:** one user's month click would repaint another's calendar.

## Consequences

- Docs-only and additive; the registry gains the three nodes, five shapes (`boardColumn`/
  `boardCard`/`cardMove`/`calendarItem`/`relationChoice`) and the `edit`/`gridColumn` growths, and
  the route and path rules' enumerations gain the board `verb`, `viewEmbed.view` and the card and
  item `target`s.
- The trust boundary gains no new *kind* of surface: the embed route under the full route gate,
  targets under the path rule as verbatim commit input, `boardColumn.value` and `relationChoice.id`
  as opaque never-displayed tokens, a client-fixed `date` pattern, labels as text, and the one
  recursion hazard closed structurally.
- Kanban mutation adds no vocabulary and no verbs; the client never learns what "kanban" means
  beyond the board document.
- The forward-compat valves apply again: unknown type is an inert placeholder, unknown `kind` is
  read-only, enum fallback is `text`, unknown field is ignored.
- Registry permanence applies.

## Channel reach

Presentation documents on any channel that renders the catalog.

## Residual risk

Each embed opens its own SSE stream, so a page with many embeds spends the server's stream budget
(`RESTACT_MAX_SSE_STREAMS`), which is the server's to bound; embeds do not consume the page's own
subscribe list.

## References

ADR-0058, ADR-0063, ADR-0065, ADR-0067, ADR-0069, ADR-0078.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
[ADR-0067]: 0067-ui-catalog-v06-page-tree.md
