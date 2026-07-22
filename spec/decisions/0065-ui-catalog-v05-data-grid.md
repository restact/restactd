# ADR-0065 — UI catalog v0.5: the editable data grid (`dataGrid` + grid shapes, `editFacet` kinds)

- Status: accepted
- Date: 2026-07-21

## Context

The catalog through v0.4 ([ADR-0063]) gave the generic client catalog-native inline editing: one
shared `edit` facet vocabulary, activate-to-edit, server-authoritative over ordinary verb
invocation. That batch was designed with the *next* milestone in view — its `kind` whitelist
(`line` | `multiline` | `check`) is strict precisely so that **unknown-`kind` ⇒ the facet is
ignored (read-only render)** could be the forward-compatibility valve by which later versions add
kinds "such as `select`/`number`/`date`" (ADR-0063, decision 1's `kind` row, verbatim) without
breaking a v0.4 client.

The driving consumer (`cognitivegears/tabularasa`, its **M9 "Databases I"** milestone; plan
`docs/plans/m9-databases.md` in that repo, decided and approved by the consumer's owner, Chris, on
2026-07-21) now needs that growth. M9 is user-defined tables interpreted by a generic verb engine —
schema as data — rendered as an **editable, column-typed grid**: create a table, add/rename/retype
columns (text, number, select, date, checkbox, url), add rows, edit any cell inline, sort/filter,
save named views, and share the table like any workspace content, all with **zero client domain
knowledge**. Cell editing must ride the *same* v0.4 facet runtime — the load-bearing reuse ADR-0063
was shaped for — extended only with the cell kinds it anticipated. Sort/filter/view management need
**no new catalog machinery at all**: view config is server state and every config change is an
ordinary verb commit, so the existing `action` (with baked `input`), `form`, and `link` nodes
already express the whole control surface (the consumer's plan §1.5). This keeps the batch honestly
minimal.

This is the same shape as every catalog batch since v0.2 ([ADR-0058]): one additive batch,
co-designed with the exercising application, zero-exerciser items cut, **docs-only** — the commit
path is ordinary verb invocation, already universal, so no host code, no WIT, no OpenAPI, and no
js-runner change, and therefore nothing to rebuild or resync (as [ADR-0059]/[ADR-0063], unlike
[ADR-0061]'s runner resync).

Two contested points were ruled by the consumer's owner (Chris) on 2026-07-21 before this change
was carried upstream:

1. **D-1 — a new `dataGrid` node, not an extension of `table`.** Extending `table` would overload
   its `rows` (today `string[][]` — plain scalar leaf cells in the shipped applications) into a
   union of scalars and facet-bearing cell objects, and would entangle `table`'s **client-side**
   `sortable`/`pageSize` semantics with the grid's **verb-side** view config — two sorting
   authorities on one node. A sibling node keeps `table` a cheap read-only display primitive
   (unchanged in every consumer that ships it) and gives the editable surface a clean contract.
   The name `grid` is already the v0 layout node, so the spreadsheet-looking `dataGrid` cannot
   collide. Cost: one more node type (29 → 30).

2. **D-2 — url-typed cells are clickable external links behind a strict `^https?://` scheme
   allowlist, not text-only.** A url-column cell whose value matches `^https?://` renders as an
   external anchor (`rel="noopener noreferrer"`, `target="_blank"`); anything else — every other
   scheme, relative or malformed input — renders as inert plain text. This is the client's **first
   external-href crossing**: through v0.4 both the route rule and the path rule state that external
   URLs are unrepresentable by design (ADR-0058's path rule closed exfiltration/tracking-pixel
   vectors), and ADR-0063 ruling 4 kept even `link`-marked runs internal-route-only, deferring "a
   scheme-checked external form … until a milestone exercises it." M9's url column is that
   milestone. The allowlist admits only `http`/`https` **by construction**, excluding
   `javascript:`, `data:`, and every other scheme; the value reaches the DOM as an `href` **only**
   when it passes the allowlist and as a text node otherwise. Text-only was the conservative
   alternative (zero new crossing) at the cost of a "url" type that cannot be followed; ruled in
   favor of clickability with the allowlist and a `spec/trust-boundary.md` row in the consumer as
   the record.

## Decision

**1. Registry ([`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md)): one new
node `dataGrid`, three embedded shapes, and an additive extension to the `edit` facet — Since v0.5,
additive-only as always.**

**`dataGrid`** (new node) — an editable, column-typed data grid:

- `columns` — `gridColumn[]` (**required**): column order and per-column presentation.
- `rows` — `gridRow[]`: the data rows.
- `addColumn` — a `compose` facet (see decision 3): the trailing "+" header affordance.

**`rows[].cells` are positional against `columns`** (the normative rule): a row with fewer cells
than columns pads the tail with empty read-only cells; a row with extra cells drops them. A
`dataGrid` with no valid `columns` renders as an inert placeholder (the standing unknown/degraded
rule). Per-cell/per-column `edit` facets follow the `edit` facet contract unchanged — including the
silent-`ok` commit deviation, pending/error semantics, and unknown-`kind` ⇒ read-only.

**Embedded shapes** (described inline in the `dataGrid` entry, as the registry describes
`form.fields[]`, `slideshow.images[]`, and `barChart.bars[]` — they are not `type`-bearing nodes
and do not enter the node-types table):

- **`gridColumn`** — `{label*, type?, sort?, edit?, menu?}`:
  - `label` (string, **required**): the header text, as text (text rule).
  - `type` (enum `text` | `number` | `select` | `date` | `checkbox` | `url`, fallback `text`): a
    **presentation hint** driving cell display (alignment, chip, checkbox glyph, url handling per
    D-2) — **never a validation contract**. Validation is the server's (the advisory-validation
    rule); an unrecognized value falls back to `text` and the raw value never reaches a class name
    or attribute.
  - `sort` (enum `asc` | `desc`): a pure **display indicator** of the active view's sort on this
    column (the verb knows the view's sort state); absent means unsorted. Never a control — sorting
    is driven by the column's `menu` `action` nodes writing view config server-side.
  - `edit` (`edit` facet): the header-**rename** facet; `kind` is `"line"`.
  - `menu` (`node[]`, entries expected to be `action` nodes): per-column controls (sort ↑/↓, hide,
    change-type, delete-column) rendered behind a per-column disclosure affordance. Each entry is
    an ordinary node validated independently (an invalid entry is dropped individually, the
    standing rule); a non-`action` entry renders under the node-position/unknown-type rules.
- **`gridRow`** — `{cells*, remove?}`:
  - `cells` (`gridCell[]`, **required**): the row's cells, positional against `columns`.
  - `remove` (`remove` facet, `{verb, target}`): a row-level delete affordance, the existing
    `remove` contract.
- **`gridCell`** — `{value?, edit?}`:
  - `value` (string): the cell's display string (absent ⇒ empty cell), as text. Its presentation
    is driven by the **column's** `type`: text/url plain; number right-aligned; date verbatim
    (`YYYY-MM-DD`); checkbox as a checkbox (facet-wired when `edit` with `kind:"check"` is consumed,
    read-only glyph otherwise); select as a chip token; **url per D-2** (external anchor iff the
    value matches `^https?://`, else inert text).
  - `edit` (`edit` facet): the cell editor, its `kind` matching the column's type
    (`line`/`number`/`date`/`url`/`select`/`check`).

**2. `edit` facet extension — four new `kind`s and an optional `options` member.** The `edit`
facet's `kind` whitelist grows from `line` | `multiline` | `check` to add **`select`, `date`,
`number`, `url`**, and the facet gains an optional **`options`** member (`string[]`):

- `number` — a native number input; the committed value is the control's dot-decimal string
  (locale-independent).
- `date` — a native date input; the committed value is `YYYY-MM-DD`.
- `url` — a `type="url"` input, line commit semantics.
- `select` — a native **text input backed by a suggestion list (datalist)** built from `options`
  (non-string entries dropped individually); commit posts the typed-or-chosen string. Deliberately
  **not** a closed control (see the rejected alternative below).
- `options` is consumed **only** when `kind` is `select`; present-but-unconsumed elsewhere is
  ignored (unknown-field/standing rule). Everything else in the `edit` contract — commit triggers,
  one-in-flight-per-`(target, field)` queueing, Escape, pending, revert-on-error, unchanged-value
  elision, the silent-`ok` deviation, and the repaint-must-not-lose-input rule — is **exactly the
  v0.4 contract, unchanged**. The commit payload is still `{target, field, value}`, all strings
  (`check` still commits `"true"`/`"false"`).

**3. `addColumn` — the `compose` facet reused on-label with column-insertion semantics.**
`dataGrid.addColumn` carries the existing `compose` contract (`{verb, types: [{type, label}]}`)
under a second field name. This is the **on-label registration of a second use** of the compose
contract — distinct from the *off-label* `page.compose` reuse ADR-0063 rejected for page creation:
here the second use is explicitly defined in the registry. The client renders a trailing "+" header
affordance whose menu lists `types[]` and commits `{type}` to `addColumn.verb`; **`after` is never
sent** (columns append at the tail — there is no positional insertion in this batch). Identity
(which table) lives in the verb route, per the v0.4 `page.compose` / `blockInsert` convention.

**4. url cells are the catalog's first sanctioned external-href surface (D-2).** The registry
states the D-2 rule normatively as a scoped external-link rule: a `gridCell` in a `url`-typed
`gridColumn` whose `value` matches `^https?://` renders as an external anchor with
`rel="noopener noreferrer"` and `target="_blank"`; any other value renders as inert text. The
allowlist is `http`/`https` only, by construction — it is a scheme allowlist, not an author regex
(the advisory-validation rule's "no author-supplied regex anywhere in the catalog" is preserved;
the pattern is client-fixed, never verb-supplied). This is the single, named exception to the
route/path rules' "external URLs are unrepresentable"; it applies to no other node or field.

**5. No discovery token, deliberately.** As in v0.4: the new kinds and the grid describe *client*
capability; the commit path is ordinary verb invocation, available on every conformant server.
There is no optional server feature to gate on — gating would invert the established pattern
(`upload`/`binary-values`, `page.subscribe`/`event-subscriptions`). Degradation is the v0.4 design
paying off exactly as intended: a **v0.4-era client** renders every new-`kind` facet as read-only
content (unknown-`kind` ⇒ ignored) and the `dataGrid` node as an inert placeholder (unknown type) —
additive growth by construction. New client + older document = byte-identical behavior.

*Rejected alternatives:*

- **Extending `table`** (D-1) — overloads `table.rows` into a scalar/object union, entangles two
  sorting authorities (client-side `table.sortable` vs. verb-side view config) on one node, and
  makes a read-only display primitive editable for every shipped consumer. A clean sibling node
  wins; the cost is one registry entry.
- **A closed `<select>` control for the `select` kind** — rejected. The server remains the
  validator (advisory-validation rule), and a closed set without an option-management UI would
  deadlock a freshly-added, option-less select column (no way to create the first option). The
  combobox-over-datalist form (create-option-on-type, an Airtable parity behavior) needs zero extra
  catalog machinery and keeps the "server validates" posture; option-management UI is deferred to
  the consumer's later milestone.
- **Kanban / calendar / gallery view kinds and their nodes now** — deferred to catalog v0.6 (the
  consumer's M11). `view.kind` lives in the consumer's data model already, so a later batch adds
  view-kind *nodes*, not schema; this batch ships only the grid.
- **Text-only url cells** (D-2's conservative alternative) — rejected in favor of clickability
  behind the scheme allowlist; text-only would leave a "url" type that cannot be followed.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync (as [ADR-0059]/[ADR-0063]). The registry grows **29 → 30 nodes** (`dataGrid`),
  plus three inline embedded shapes (`gridColumn`/`gridRow`/`gridCell`) and the `edit`-facet
  extension; the facet-contracts section's carrier framing extends to the grid shapes.
- **The trust boundary gains exactly one genuinely new *kind* of surface** — the external href
  (D-2), the first in the catalog's history. Every other new crossing is already-patterned: the new
  `edit` kinds reach the DOM only as control values, `options` reaches only a datalist as text, chip
  and alignment presentation key off a **client-fixed** enum (`gridColumn.type` under the text
  rule's whitelist discipline), `menu` entries are ordinary route-rule-validated `action` nodes,
  and cell/label values are text nodes. The external href is pinned normatively: `http`/`https`
  only, `rel="noopener noreferrer"` + `target="_blank"`, everything else inert text — the consumer
  records it as its own `spec/trust-boundary.md` row.
- **The v0.4 forward-compat valve paid off as designed.** Unknown-`kind` ⇒ facet-ignored (ADR-0063,
  decision 1) is precisely what lets these four kinds land additively against a v0.4 client; the
  batch is the anticipated one that decision named.
- **Sort/filter/view management add no catalog vocabulary.** They ride existing `action`/`form`/
  `link` nodes over server-held view config — the batch stays minimal, and the client never learns
  what "sort" or "filter" means.
- **The conformance reference implementation owes an implementation.** The tabularasa client
  transcribes v0.5 into its `nodes.json` (bumping `source.rev`), extends its `edit`/render/keyboard
  runtime, and records the engine architecture in its own ADR (its M9 ADR), after this merges, per
  its spec-change process.
- Registry permanence applies as always: these contracts cannot be un-shipped, only superseded —
  the reason both contested points were ruled before this change was carried upstream.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0059]: 0059-ui-catalog-v0.3-subscribe.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
