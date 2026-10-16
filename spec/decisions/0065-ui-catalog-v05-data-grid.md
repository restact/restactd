---
status: accepted
summary: >-
  UI catalog v0.5 adds a dataGrid node (sibling of table, not an extension) with gridColumn/
  gridRow/gridCell shapes, four new edit kinds (select, date, number, url) with options, and
  addColumn via the compose facet. url cells are clickable external links, under the external-href
  gate of ADR-0076.
---
# ADR-0065 — UI catalog v0.5: the editable data grid (`dataGrid` + grid shapes, `editFacet` kinds)

Normative rules live in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md);
this record keeps the design choices. The url-cell external-link rule (D-2) is **superseded in its
mechanism by ADR-0076's shared external-href gate**: the original `^https?://` prefix check and the
claim that url cells are the single external-href surface no longer hold (url cells, `externalLink`
and `text.markdown` links share one gate, with WHATWG parsing, canonical serialization, no
credentials and a length cap; `https://u:p@h` passed the old prefix check and fails the gate). The
grid's `multiselect` kind came with ADR-0101 and the relation/rollup column types with ADR-0068.

## Context

The v0.4 batch ([ADR-0063]) gave the generic client catalog-native inline editing: one shared
`edit` facet vocabulary, server-authoritative over ordinary verb invocation. Its `kind` whitelist
(`line` | `multiline` | `check`) is strict precisely so that **unknown `kind` makes the facet
ignored (read-only render)** can be the forward-compatibility valve by which later versions add
kinds such as `select`/`number`/`date` without breaking a v0.4 client.

User-defined tables interpreted by a generic verb engine (schema as data) need an **editable,
column-typed grid**: create a table, add/rename/retype columns (text, number, select, date,
checkbox, url), add rows, edit any cell inline, sort/filter, save named views, all with zero client
domain knowledge. Cell editing rides the same v0.4 facet runtime, extended only with the cell kinds
it anticipated. Sort/filter/view management need **no new catalog machinery**: view config is
server state and every change is an ordinary verb commit, so `action` (with baked `input`), `form`
and `link` already express the control surface.

The shape is that of every batch since v0.2 ([ADR-0058]): one additive batch, co-designed with the
exercising application, **docs-only** (no host code, WIT, OpenAPI or js-runner change).

Two contested points were decided:

1. **D-1: a new `dataGrid` node, not an extension of `table`.** Extending `table` would overload its
   `rows` (`string[][]`, plain scalar leaf cells) into a union of scalars and facet-bearing cell
   objects, and entangle `table`'s **client-side** `sortable`/`pageSize` with the grid's
   **verb-side** view config: two sorting authorities on one node. A sibling keeps `table` a cheap
   read-only display primitive and gives the editable surface a clean contract. (`grid` is already
   the v0 layout node, so the name is `dataGrid`.)
2. **D-2: url-typed cells are clickable external links behind a scheme gate, not text-only.**
   Through v0.4 the route and path rules state that external URLs are unrepresentable by design
   (ADR-0058's path rule closed exfiltration and tracking-pixel vectors), and ADR-0063 kept even
   `link` runs internal-only, deferring a scheme-checked external form. A url column is the case
   that exercises it. Text-only was the conservative alternative (zero new crossing) at the cost
   of a "url" type that cannot be followed; clickability behind the gate won. The value reaches the
   DOM as an `href` only when it passes the gate, and as a text node otherwise.

## Decision

**1. One new node `dataGrid`, three embedded shapes, and an additive `edit`-facet extension.**

- **`dataGrid`**: `columns` (`gridColumn[]`, required), `rows` (`gridRow[]`), and `addColumn` (a
  `compose` facet). **`rows[].cells` are positional against `columns`**: a short row pads the tail
  with empty read-only cells, extra cells are dropped. A `dataGrid` with no valid `columns` is an
  inert placeholder. Per-cell/per-column `edit` facets follow the `edit` contract unchanged.
- **`gridColumn`** `{label*, type?, sort?, edit?, menu?}`: `type` (`text` | `number` | `select` |
  `date` | `checkbox` | `url`, fallback `text`) is a **presentation hint, never a validation
  contract** (validation is the server's, per the advisory-validation rule; the raw value never
  reaches a class name or attribute). `sort` is a pure **display indicator** of the active view's
  sort, never a control (sorting is `menu` `action` nodes writing view config server-side). `edit`
  is the header rename facet (`kind:"line"`). `menu` entries (expected `action` nodes) are ordinary
  nodes validated individually.
- **`gridRow`** `{cells*, remove?}` with the existing `remove` facet.
- **`gridCell`** `{value?, edit?}`; presentation is driven by the **column's** `type`.

**2. `edit` extension: four new kinds and an optional `options` member.** `kind` gains `select`,
`date`, `number`, `url`; `options` (`string[]`) is consumed only for `select`. `select` is a native
text input backed by a datalist built from `options`, deliberately not a closed control (below).
Everything else in the `edit` contract (commit triggers, one-in-flight, pending, revert-on-error,
the silent-`ok` deviation, repaint-must-not-lose-input) is unchanged, and the payload is still
`{target, field, value}` with string values.

**3. `addColumn` reuses the `compose` facet** (`{verb, types: [{type, label}]}`) under a second
field name, an **on-label** second use defined in the registry (unlike the off-label `page.compose`
reuse ADR-0063 rejected). The client renders a trailing "+" header affordance and commits `{type}`;
`after` is never sent (columns append at the tail). Identity lives in the verb route.

**4. url cells are an external-href surface, governed by the shared external-href gate** (ADR-0076;
see the header note). The gate is client-fixed, never verb-supplied, so the advisory-validation
rule's "no author-supplied regex" is preserved.

**5. No discovery token, deliberately.** As in v0.4, the kinds and the grid describe *client*
capability; the commit path is ordinary verb invocation. A v0.4 client renders every new-`kind`
facet read-only and `dataGrid` as an inert placeholder.

## Alternatives considered

- **Extending `table`** (D-1): the overload and the two sorting authorities above.
- **A closed `<select>`**: the server remains the validator, and a closed set without an
  option-management UI deadlocks a fresh option-less select column. Combobox-over-datalist
  (create-option-on-type) needs no extra machinery.
- **Kanban, calendar and gallery view kinds in this batch**: left to a later batch (they shipped as
  catalog v0.7, ADR-0068); `view.kind` is already in the data model, so a later batch adds view-kind
  *nodes*, not schema.
- **Text-only url cells** (D-2): a "url" type that cannot be followed.

## Consequences

- Docs-only and additive; the registry gains `dataGrid`, three inline shapes and the `edit`
  extension.
- The trust boundary gains one genuinely new kind of surface, the external href (D-2); every other
  crossing is already patterned (control values, datalist text, a client-fixed `type` enum,
  route-rule-validated `menu` actions, text nodes).
- The v0.4 forward-compat valve works as designed. Sort/filter/view management add no vocabulary.
- Registry permanence applies: contracts can be superseded, not un-shipped.

## Channel reach

Presentation documents on any channel that renders the catalog.

## Residual risk

External hrefs are the one new outbound navigation surface; its safety is the gate of ADR-0076.

## References

ADR-0058, ADR-0059, ADR-0063, ADR-0068, ADR-0076, ADR-0101.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
