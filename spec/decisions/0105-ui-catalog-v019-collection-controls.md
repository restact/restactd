# ADR-0105 — UI catalog v0.19: collection controls (`gridColumn.sortToggle`, `dataGrid.addRow`, `link.current`) and read-only collection controls

- Status: proposed
- Date: 2026-09-26

## Context

The registering consumer (`cognitivegears/tabularasa`) redesigned its table surface around
integrated controls. A reader clicks a column header to sort, adds a row from the grid's last row,
and switches views from a strip of tabs that marks the current one. The consumer checked every
interaction against catalog v0.18. Almost all of them fit. Three do not, and in each the gap forces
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

A fourth gap comes from the consumer's owner's ruling of 2026-09-26: an embedded view is a window
onto a shared view, and **an embed never changes the shared view's sort or filter.** `readonly`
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
- Every other `action` on that surface still renders unchanged. The exception names four slots and
  nothing else.
- `boardColumn.add` was already reached by the word `add` in the v0.16 facet list. This settles
  that the list applies to it, although its entries are `action` nodes. The consumer's client
  already reads it that way.

D4 changes an existing client obligation and nothing on the wire. A server cannot observe it, and a
pre-v0.19 client stays a conforming client of its own version. The precedents for amending an
obligation in place are ADR-0074 and ADR-0101 D4. This is the third such amendment.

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
  remains deferred ([`presentation-verbs.md`](../presentation-verbs.md) §7).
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

## Registry text (`spec/registries/ui-catalog-nodes.md`)

Line numbers are at the commit this ADR is drafted against. "Old" quotes the current text exactly,
with line wraps ignored. "New" is the replacement text.

**E1 — ADR list (`:29-30`).**
Old:
```
[ADR-0101](../decisions/0101-ui-catalog-v017-new-surfaces.md), and
[ADR-0103](../decisions/0103-ui-catalog-v018-text-markdown.md).
```
New:
```
[ADR-0101](../decisions/0101-ui-catalog-v017-new-surfaces.md),
[ADR-0103](../decisions/0103-ui-catalog-v018-text-markdown.md), and
[ADR-0105](../decisions/0105-ui-catalog-v019-collection-controls.md).
```

**E2 — Typed-entry rule (`:67-73`).** Appended after `…and every other `node`[] field admits every
registered node.`:

> **Since v0.19, two single-node slots** — `gridColumn.sortToggle` and `dataGrid.addRow` — admit
> exactly `action`. A value that is not an object whose `type` is exactly `"action"` is
> **ignored**: the slot's affordance is absent, as for any malformed optional field
> (malformed-input rule), because a slot has no position of its own in which a placeholder could
> stand. It is never re-interpreted as the node it names.

**E3 — Notification rule (`:168-175`).** Appended after `…servers SHOULD supply problem-detail text
that clients SHOULD display.`:

> **The two single-node action slots deviate the same way (Since v0.19):** a successful invocation
> through `gridColumn.sortToggle` or `dataGrid.addRow` surfaces **no** `ok` notification — the
> re-rendered grid is the success signal — and the `err` half applies unchanged.

**E4 — `link` (`:754-761`).** A new row after the `move` / `remove` row (`:759`):

> | `current` | boolean | no (default `false`) | Since v0.19. Marks this link as leading to the view the reader is on — the current tab of a view switcher, the current entry of a navigation group. Consumed iff the value is exactly `true`; any other value, including a truthy non-boolean, is not current. When consumed, the client renders its own current treatment and exposes the state to assistive technology (for example as `aria-current`). **Presentational only:** the route, its validation, and activation are unchanged — a current link stays a link — and it is never an authorization or security signal. Currentness is the verb's statement: a client MUST NOT infer it from `label` or by comparing `view` with its own location, and renders every `link` that carries it as marked (the registry sets no cap and does not rank them). The field travels with the `link` node wherever it appears. A pre-v0.19 client ignores it (unknown-field rule) and renders the link unmarked. |

The Since line (`:761`).
Old: `` Since: v0 (`edit`, `move`, `remove`: v0.8 amendment, 2026-07-30). Status: provisional. ``
New: `` Since: v0 (`edit`, `move`, `remove`: v0.8 amendment, 2026-07-30; `current`: v0.19). Status: provisional. ``

**E5 — `action`, the carriers sentence (`:792-795`).**
Old: `The fields travel with the `action` node wherever it appears — a `card.actions` entry, a
`toolbar` item, a `menu` entry — because those carriers add no behavior of their own`
New: `The fields travel with the `action` node wherever it appears — a `card.actions` entry, a
`toolbar` item, a `menu` entry, the `gridColumn.sortToggle` and `dataGrid.addRow` slots (Since
v0.19) — because those carriers add no behavior of their own`

**E6 — `dataGrid` preamble (`:1124-1127`).**
Old: `Cell and column editing ride the shared `edit` facet contract (v0.5 kinds included); sorting,
filtering, hiding, and view management need **no fields here** — they are ordinary
`action`/`form`/`link` nodes the verb emits elsewhere in the page, writing server-held view config.`
New:

> Cell and column editing ride the shared `edit` facet contract (v0.5 kinds included); filtering,
> hiding, and view management need **no fields here** — they are ordinary `action`/`form`/`link`
> nodes the verb emits elsewhere in the page, writing server-held view config. Sorting and adding
> a row may be emitted elsewhere too, and since v0.19 each also has one optional slot on the grid
> that places an ordinary verb-authored `action` where a reader looks for it — `gridColumn.sortToggle`
> and `addRow` (see **Collection controls** below).

**E7 — `dataGrid` field table (`:1134`).** A new row after the `pager` row:

> | `addRow` | `action` | no | Since v0.19. The grid's add-row control: one `action` node, per the **`action`** entry, rendered as a trailing row (see **Collection controls** below). A value that is not an object whose `type` is exactly `"action"` is **ignored**, and so is an `action` its own contract renders inert (a route failing the route rule, a missing or empty `label`): no trailing row renders (typed-entry rule, single-node slots). |

**E8 — a new paragraph between "Positional cells" (ends `:1139`) and the `gridColumn` shape
(`:1141`).**

> **Collection controls (Since v0.19, normative).** `gridColumn.sortToggle` and `addRow` each hold
> one ordinary `action` node that the verb authors, and each keeps the whole **`action`** contract
> — the route rule before any handler is wired, `input` as the payload, the two-step `confirm`,
> synchronous disabling while the invocation is in flight, re-rendering the current view on
> success, and re-enabling with an `err` notification on failure — except that a successful
> invocation surfaces **no** `ok` notification (notification rule). The slots add placement, never
> behavior: the client MUST NOT derive a request from `sort`, `menu`, `columns`, `rows`, or
> anything else in the document, and on activation MUST NOT do anything beyond invoking the
> carried `action`.
>
> - **`sortToggle`.** The column's header label becomes the control, and it MUST be activatable by
>   keyboard as well as by pointer. Its visible text stays `gridColumn.label`, which also stays its
>   accessible name, so every cell's column header still reads as the column; the carried
>   `action`'s `label` SHOULD be exposed to assistive technology as the control's description, and
>   serves as its accessible name when the column's label renders empty. `sort` goes on presenting
>   the column's current state, visually and to assistive technology. The sort cycle belongs to the
>   verb: each document carries the step that follows the state it displays, and the re-render after
>   success delivers the next one. The client MUST NOT reorder rows, compute a next step, or present
>   a state the document did not deliver. When the column also consumes `edit` (the header rename),
>   the client MUST present the two as **distinct affordances**: no single activation both invokes
>   `sortToggle` and opens the rename editor, and each stays reachable without the other; how the
>   rename affordance is reached is non-normative. `menu` is unaffected.
> - **`addRow`.** The client renders the control as a trailing row after the last delivered row —
>   the only body row when `rows` is empty or absent — spanning the grid's columns, and places it
>   after that row in focus order as well as visually, so keyboard traversal reaches it directly
>   after the last cell. The control creates nothing itself: on activation the client MUST NOT
>   insert, synthesize, or optimistically render a row; a new row appears only in the re-rendered
>   document, wherever the server placed it.
> - Both slots render as though absent on a read-only nested surface (see `viewEmbed`, **Read-only
>   embeds**). Neither is an authorization control: the server's policy governs every invocation
>   (advisory-validation rule).
>
> *Authoring guidance (non-normative).* A cycle of unsorted → ascending → descending → unsorted,
> with each `action`'s `label` naming the step it performs ("Sort ascending", "Sort descending",
> "Clear sort"), matches what readers expect from spreadsheet and table products. Where view
> config is shared, one activation rewrites it for every reader. On a windowed grid, an author
> either omits `addRow` from windows other than the last or accepts that the new row can land
> outside the displayed window; post-success navigation is app-level and non-normative.

**E9 — the `gridColumn` shape (`:1147-1148`).** Three edits:
- The `sort` row (`:1147`). Old: `It is **not** a control — the client MUST NOT sort on it; sorting
  is driven by `menu` `action` nodes that write view config server-side (unlike `table.sortable`'s
  client-side sort).` New: `It is **not** a control — the client MUST NOT sort on it, and MUST NOT
  derive a request from it; sorting is driven by `action` nodes the verb emits — `sortToggle`
  (Since v0.19) or `menu` entries — that write view config server-side (unlike `table.sortable`'s
  client-side sort).`
- A new row after `sort`:

  > | `sortToggle` | `action` | no | Since v0.19. The column's sort control: one `action` node, per the **`action`** entry, whose invocation moves the view's sort one step (see **Collection controls** above). A value that is not an object whose `type` is exactly `"action"` is **ignored**, and so is an `action` its own contract renders inert (a route failing the route rule, a missing or empty `label`): the header then renders exactly as it would without the field (typed-entry rule, single-node slots). |

- The `edit` row (`:1148`). Appended after `` `value` defaults to `label`. ``: `When `sortToggle` is
  also consumed, the rename and the sort control are distinct affordances (**Collection controls**
  above).`

**E10 — `dataGrid` old-client degradation (`:1207-1217`).** Appended after `…the same valve.`:

> A pre-v0.19 client ignores `gridColumn.sortToggle` and `addRow` (unknown-field rule): its headers
> stay labels and its grid has no trailing add-row control, so on it sorting and adding a row are
> reachable only through nodes the author emits elsewhere — `menu` sort entries, an add-row
> `action` in the page — which a v0.19 client renders as well. The registering consumer ships
> client and server in lockstep and emits each control once.

**E11 — `dataGrid` Since (`:1219-1221`).**
Old: `` the `multiselect` column type: v0.17). Status: provisional. ``
New: `` the `multiselect` column type: v0.17; `gridColumn.sortToggle`, `addRow`, and the Collection controls paragraph: v0.19). Status: provisional. ``

**E12 — `viewEmbed`, "Read-only embeds" (`:1387-1390`).**
Old: `Invoking nodes (`action`, `form`, `upload`) and navigation (`link`, `externalLink`, `pageTree`'s
navigation) are **content, not chrome**, and render unchanged — an author who wants them out of an
embed omits them from the view; `sandboxIframe` renders unchanged.`
New:

> Invoking nodes (`action`, `form`, `upload`) and navigation (`link`, `externalLink`, `pageTree`'s
> navigation) are **content, not chrome**, and render unchanged — an author who wants them out of
> an embed omits them from the view; `sandboxIframe` renders unchanged. **The one exception is the
> collection controls (Since v0.19):** `gridColumn.sortToggle`, `gridColumn.menu`,
> `dataGrid.addRow`, and `boardColumn.add` render as though absent on that nested surface. Their
> `action` entries reshape or grow the collection the embed displays — its sort, its columns, its
> rows or cards — rather than being content of it, and the embedded verb cannot omit them because
> it cannot tell that it is being embedded. The exception names these four slots and nothing else;
> an `action` anywhere else on the surface renders unchanged. (`add` in the list above already
> reached `boardColumn.add`; this sentence settles that it applies although that field's entries
> are `action` nodes.)

**E13 — `viewEmbed` old-client degradation (`:1395-1403`).** Appended after `…because `readonly` is
not a superset there.`:

> The v0.19 collection-control exception is a client obligation only: a v0.16–v0.18 client that
> renders `gridColumn.menu` (and, on its reading of the facet list, `boardColumn.add`) on a
> read-only surface stays a conforming client of its own version, and nothing on the wire differs.

**E14 — `viewEmbed` Since (`:1405-1406`).**
Old: `` `chrome: "readonly"`: v0.16). Status: provisional. ``
New: `` `chrome: "readonly"`: v0.16; the read-only collection-control exception: v0.19). Status: provisional. ``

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
- **Header click opens the column menu.** This needs no registry change, and the consumer uses it
  as its interim. It costs two activations for the most common act on a table, and it still does
  not say which entry sorts.
- **`addRow` as a `compose`-shaped facet.** A facet would have been dropped by `readonly` with no
  amendment. But `compose` commits `{type, after?}` against a list of types, and a row has no type
  to choose. A facet also carries no `input` (the consumer's create verb needs the table id) and no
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
- **D4 is not additive in wording.** It is the third in-place change to an existing client
  obligation, after ADR-0074 and ADR-0101 D4. Nothing changes on the wire, and a pre-v0.19 client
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

## Provenance

Chris ruled on 2026-09-26, for the registering consumer (`cognitivegears/tabularasa`):
- that v0.19 be drafted with `gridColumn.sortToggle`, `dataGrid.addRow` and `link.current`;
- that embeds off a table's own page default to the window posture;
- that an embed never change the shared view's sort or filter.

Chris approved the wording of every normative change listed above on 2026-09-26. The
consumer's design and fit/gap analysis is in its tables program
(`docs/plans/proposal-catalog-v019-collection-controls.md` in `cognitivegears/tabularasa`, filed
from this draft at approval).
