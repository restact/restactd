---
status: accepted
amends: [98]
summary: >-
  Catalog v0.19 adds `gridColumn.sortToggle` and `dataGrid.addRow` (verb-authored `action` slots), `link.current` (the verb marks the current view), and extends the v0.16 `chrome: "readonly"` posture to suppress the collection controls so an embed never changes the shared view. No discovery token is added.
---
# ADR-0105 — UI catalog v0.19: collection controls (`gridColumn.sortToggle`, `dataGrid.addRow`, `link.current`) and read-only collection controls

## Context

A table surface built around integrated controls has a reader click a column header to sort, add a
row from the grid's last row, and switch views from a strip of tabs that marks the current one.
Checked against catalog v0.18, almost all of those interactions fit. Three do not, and in each the gap forces
the same wrong move: **the client would have to recognize a control by its label**.

- **Sorting.** `gridColumn.sort` is a display indicator. Its row says "sorting is driven by `menu`
  `action` nodes". A header that sorts on click would have to choose one of those menu entries,
  and only its label ("Sort ↑") tells them apart.
- **Adding a row.** The add-row control is an ordinary `action` among the page's other actions. A
  grid that offers it as its trailing row would have to find it by its label.
- **The current view.** A view switcher is a group of `link`s. Nothing marks the one the reader is
  on, except that its label equals the switcher `menu`'s label.

A client of this catalog has no knowledge of the application. Label matching is application
knowledge wearing a disguise, and it breaks on the first translated or renamed label.

A fourth gap follows from a principle: an embedded view is a window onto a shared view, and
**an embed never changes the shared view's sort or filter.** `readonly`
(v0.16) already drops the embed's facets and its top-level toolbars. It still renders every
`gridColumn.menu`, whose entries sort, hide, retype and delete columns of the shared view. The
embedded verb cannot omit them, because it cannot tell that it is being embedded (ADR-0078's
premise).

## Decision

### D1 — `gridColumn` gains an optional `sortToggle` (an `action`, Since v0.19)

- One `action` node, authored by the verb, whose invocation moves the view's sort **one step**.
  The verb authors the step. The client never computes it.
- When consumed, the column's header label becomes a control:
  - pointer and keyboard can both activate it;
  - its visible text and accessible name stay `gridColumn.label`;
  - the action's `label` SHOULD be exposed as the control's description.
- The slot keeps the whole `action` contract, except that a successful invocation surfaces no `ok`
  notification (D5).
- The client MUST NOT:
  - reorder rows;
  - compute the next step;
  - derive a request from `sort`, `menu` or anything else.
- The header rename (`gridColumn.edit`) and the sort control MUST be **distinct affordances**:
  - no single activation does both;
  - each stays reachable without the other;
  - how the rename is reached is non-normative.
- `sort` goes on presenting the current state. Its row's "sorting is driven by `menu` `action`
  nodes" is amended to name both drivers, and the `dataGrid` preamble is amended to match.

### D2 — `dataGrid` gains an optional `addRow` (an `action`, Since v0.19)

- One `action` node, rendered as a **trailing row** after the last delivered row, spanning the
  columns. It comes after that row in focus order as well as visually, and it is the only body row
  when `rows` is empty or absent.
- The same `action` contract applies, with the same notification deviation (D5).
- The client MUST NOT insert, synthesize or optimistically render a row. A new row appears only in
  the re-rendered document, wherever the server placed it.

### D3 — `link` gains an optional `current` (boolean, Since v0.19)

- It is consumed iff its value is exactly `true`. The client renders its own current treatment and
  exposes the state to assistive technology.
- It is **presentational only**: the route, its validation and activation are unchanged.
- Currentness is the verb's statement. A client MUST NOT infer it from `label`, or by comparing
  `view` with its own location. On a nested surface that location is the embedding page's, not the
  embedded view's, so a route comparison gives the wrong answer there.
- Several marked links are each rendered as marked.
- The field travels with the `link` node wherever the node appears.

### D4 — A read-only embed also suppresses the collection controls (in-place amendment of the v0.16 `readonly` paragraph)

- On a `chrome: "readonly"` nested surface, the client renders four slots as though absent:
  `gridColumn.sortToggle`, `gridColumn.menu`, `dataGrid.addRow` and `boardColumn.add`.
- Their `action` entries reshape or grow the collection the embed displays: its sort, its columns,
  its rows or cards. They are not content of it.
- Every other `action` on that surface still renders unchanged. The exception names these four
  slots — extended by ADR-0107 with a fifth, `cell.settings`.
- `boardColumn.add` was already reached by the word `add` in the v0.16 facet list. This settles
  that the list applies to it, although its entries are `action` nodes.

D4 changes an existing client obligation and nothing on the wire. A server cannot observe it, and a
pre-v0.19 client stays a conforming client of its own version. The precedents for amending an
obligation in place are ADR-0074 and ADR-0101 D4.

### D5 — Rules shared by the two single-node slots

- **Typed-entry rule, single-node clause.** `gridColumn.sortToggle` and `dataGrid.addRow` admit
  exactly `action`. A value that is not an object whose `type` is exactly `"action"` is
  **ignored**, and so is an `action` that its own contract renders inert. The slot's affordance is
  then absent, as with any malformed optional field.
  - The list rule's disposition (an inert placeholder "in its position") does not transfer, because
    a slot has no position of its own in which a placeholder could stand.
  - Ignoring interprets nothing, so it is not the skip-and-interpret hazard that the list rule
    exists to close.
- **Notification rule.** A successful invocation through either slot surfaces no `ok`
  notification, exactly as a facet commit does: the re-rendered grid is the success signal. The
  `err` half is unchanged.
- **Route rule.** Unchanged. `action.verb` is already a route-bearing field wherever an `action`
  appears.

### D6 — A v0.19 mint; deliberate scope

- **Why a version.** v0.19 mints three optional fields and one amended obligation. Pre-v0.19
  behaviour needs a name, because an author decides whether a header-only sort control is safe to
  emit by asking whether "a pre-v0.19 client" will be reading it.
- **No discovery token.** Everything here is client capability over ordinary rendering, the
  standing posture since v0.10 (ADR-0063 D4's reasoning). A `catalogVersion` discovery field
  remains deferred ([`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §7).
- **No `presentation-verbs.md` change, no WIT, OpenAPI, host code or js-runner change.** The node
  count is unchanged at 40.

**Not changed:**
- the route rule's list, the path rule, the text rule and the external-link rule;
- `gridColumn.menu`'s contents and typed-entry sentence, the `menu` interaction contract, and the
  `toolbar` rules;
- the `chrome: "none"` posture;
- every default and every existing fallback sentence.

**Deliberately not in v0.19** (each is a candidate for a later version, and none is ruled):
- a chip or removable-badge treatment for actions;
- submenus, or dividers inside `menu`;
- multi-sort priority on `gridColumn`;
- `gridRow.menu`;
- a `form` inside `menu`;
- a repeatable form field group;
- a `chrome` value that keeps cell editing but drops the collection controls.

## Registry text

The normative text lives in [`spec/registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md):
- the header's ADR list; the typed-entry rule (single-node clause) and the notification rule;
- the `link` node's `current` row, and the `action` node's carriers sentence;
- the `dataGrid` preamble and field table (`addRow`), the paragraph on the two single-node slots, the `gridColumn` shape (`sortToggle`, and the amended `sort` row), and `dataGrid` old-client degradation and Since;
- `viewEmbed` "Read-only embeds" (the four collection-control slots), its old-client degradation and Since.

## Alternatives rejected

- **Match labels in the client.** The client would pick "Sort ↑" from `menu`, find "Add row" in a
  `toolbar`, and treat the link whose label equals `menu.label` as current. This is application
  knowledge in the client, and it breaks on the first translated or renamed label.
- **`gridColumn.sortable: true` with the client building the request.** The client would have to
  know the application's view-config verb and its payload shape. That is a client-synthesized
  request, which the catalog never admits.
- **Three slots per column (`sortAsc`, `sortDesc`, `sortClear`) with a client state machine.** The
  client would compute the next step. The cycle is also the application's policy: some omit the
  unsorted step, and some add a secondary sort. It triples the payload as well.
- **Header click opens the column menu.** This needs no registry change, and it costs two activations for the most common act on a table, and it still does
  not say which entry sorts.
- **`addRow` as a `compose`-shaped facet.** A facet would have been dropped by `readonly` with no
  amendment. But `compose` commits `{type, after?}` against a list of types, and a row has no type
  to choose. A facet also carries no `input` (a create verb needs the table id) and no
  `confirm`.
- **Current state by index (`menu.current: n`, `toolbar.current: n`).** An index into `items`
  shifts when an entry degrades, or when trailing entries move behind an overflow disclosure. The
  link knows itself.
- **Current state by route comparison in the client.** It is wrong on a nested surface, where the
  reader's location is the embedding page and not the embedded view. The verb knows which view it
  rendered.
- **D4 as a new `chrome` value (`"window"`), leaving `readonly` as it is.** This is purely
  additive, and the `chrome` whitelist's ignore-on-unknown valve exists for growth. It was rejected
  for three reasons:
  - it mints a second, near-identical read posture that additive-only can never merge back;
  - `readonly`'s own purpose sentence ("stops showing affordances … a dashboard does not want")
    already describes these controls;
  - a pre-v0.19 client ignores `"window"` and renders **full** chrome, which degrades worse than
    `readonly` does.
- **D4 limited to the two new slots.** Nothing would change in place, but every `gridColumn.menu`
  (sort, hide, retype, delete column) would stay live on every dashboard embed.
- **Let the author omit them.** The embedded verb cannot tell that it is embedded. ADR-0078 rests
  on exactly that premise.

## Consequences

- **Docs-only upstream.** There is no WIT, OpenAPI, host code or js-runner change, and no discovery
  token. The node count is unchanged at 40.
- **D1–D3 are additive.** A pre-v0.19 client:
  - renders labels as labels;
  - shows no trailing add-row control;
  - shows no current marker.
  An author who needs sorting and row creation on such a client also emits them elsewhere.
- **D4 is not additive in wording.** It is an in-place change to an existing client
  obligation, as ADR-0074 and ADR-0101 D4 were. Nothing changes on the wire, and a pre-v0.19 client
  stays a conforming v0.18 client.
- **Clients take on:**
  - a header sort control kept distinct from the header rename;
  - a trailing row that sits in focus order;
  - a current treatment;
  - four more slots to suppress under `readonly`.
- **Authors take on:**
  - authoring the sort cycle;
  - deciding on `addRow` for non-final windows.
- **Payload.** One `action` per column, typically well under 200 bytes.
