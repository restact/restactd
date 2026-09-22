# ADR-0101 — UI catalog v0.17: new surfaces (the `multiselect` edit kind and column type, a board move's `from`, and link semantics for linked surfaces)

- Status: proposed
- Date: 2026-09-22

## Context

[ADR-0098](0098-ui-catalog-v016-slot-fixes.md) (v0.16) fixed slots that already existed. Its D11 kept "new surfaces" for the next version, and named one of them: **a navigation role for linked `table` rows**. The registering consumer (`cognitivegears/tabularasa`) has since built an application end to end through its in-app agent: a book tracker, with a table, views, a board and a dashboard. That build found three gaps the catalog cannot express today, plus the queued role problem.

1. **No set-valued field.** The book tracker's tags could only be stored as free text. The catalog has single-valued `select` (one token per cell) and `relation` (a set of *opaque ids*, picked from a column's `choices` and displayed through a verb-emitted string). It has no field whose value is a *set of user-typed tokens that are their own display text*. That is the ordinary "tags" field, and a user needs to add a tag nobody has used before (create-on-type).
2. **No way for a board to group by a set.** A `board` places each card in exactly one column today: a move commits `{target, field, value}`, and `value` is the whole new field value ([`ui-catalog-nodes.md:1206-1215`](../registries/ui-catalog-nodes.md)). A card grouped by a set-valued field belongs in *every* column its set names. Once a card sits in several columns, `value` alone cannot say *which* placement moved, so the commit needs one more member.
3. **The `board` row names a `cardMove` shape the registry never tabulated.** `ui-catalog-nodes.md:1204` says "per the **`cardMove` shape** below", but no such table exists. The shape is registered only in [ADR-0068](0068-ui-catalog-v07-views-relations-embeds.md) (`{verb*, field*}`, ADR-0068:92, :119). v0.17 touches this contract, so it tabulates the shape.
4. **Linked surfaces are announced as buttons.**
   - `card.link` names `role="button"` for a surface whose activation *navigates* (`:579`).
   - `image.link` behaves "identically to `card.link`" (`:929`).
   - `rowLinks` behaves "exactly as `card.link`" (`:626`), so a conforming client puts `role="button"` on a `<tr>`. That both misnames a navigation and gives a table row a role that ARIA in HTML does not allow a row of an exposed table to carry.

   The consumer's review found this on 2026-09-08. Its ruling was that the registry's own text governs, so the fix belongs in the registry, not in a client (its deferred row D-681).

A version is warranted: ADR-0073's test — "version bumps have always minted vocabulary (node types, shapes, `kind` values)" — is met by a new `kind` value and a new column type.

## Decision

### D1 — `edit.kind` gains `"multiselect"`

A cell holds a **set of tags**. The stored value is a **JSON-encoded array of tag strings**, and each tag is its own display text. Unlike `relation`'s opaque ids, a tag is never resolved through a candidate list.

**The editor**
- Tags show as removable chips, one per entry, in array order.
- An entry field offers typeahead over the **facet's own `options`**. These are per-field, as for `select`, and never a column's `choices`.
- **Create-on-type is part of the contract.** A typed token that is absent from `options` is legal, and the client MUST offer to add it.
- An empty or absent `options` never disables the control. This deliberately differs from `relation`, whose picker has nothing to offer without `choices`.

**Commits**
- A commit posts the JSON-encoded array of the chips, in chip order, as `value` through the unchanged commit contract.
- `"[]"` clears. The editor never commits `""`.

**Seed rule (normative).**
- The client parses the seed with its JSON parser and never evaluates it.
- A seed that is empty after trimming is the empty set.
- Any other seed that does not parse to an array of strings makes the facet **ignored** (read-only).

The reason: an editor that cannot show the stored tags would overwrite them, on its first commit, with whatever it did show.

**Token rules**
- Tokens are trimmed. An empty token is never added.
- An exact duplicate of an existing chip is not added.
- Case is not folded; the server owns normalisation (advisory-validation rule).
- A token is added only by an explicit act. Leaving the field, or pasting text that contains a separator, never adds or splits tokens. Tags may contain commas.

The full text is the **`multiselect` editing rules** paragraph in the registry text below. `edit.options` stays `string[]`; only its "consumed only when" clause widens.

### D2 — `gridColumn.type` gains `"multiselect"`

**Display**
- A `multiselect` column's cell `value` is **the JSON-encoded tag array itself**, not a display string.
- The client parses it with its JSON parser. An array renders **one chip per entry, in array order**, with the chip treatment the client gives a `select` cell. Non-string entries are dropped individually. Nothing is deduplicated, because display is lossless.
- Anything else — unparseable text, a non-array — renders verbatim as text. This is the plain-text fallback.
- A joined display string is rejected: it breaks on a tag that contains the separator.

**Editing**
- Editing goes through the `multiselect` edit kind.
- The typeahead candidates come from the **cell facet's `edit.options`**, as for `select` columns, and never from `choices`, which stays relation-only.

**Old clients.** A pre-v0.17 client falls back to `text` (the type whitelist) and shows the raw JSON text. It ignores the unknown edit `kind`, so its cells are read-only.

### D3 — A board move commit carries `from`; one card may have several placements

**The `from` member**
- A move commits `{target, field: move.field, value: <destination column's value>, from: <source column's value>}`.
- `from` is the `value` of the column the card is moved **out of**, and `""` from the ungrouped column.
- It is an **opaque token, never interpreted**, and is sent verbatim exactly as `value` is.
- The client sends it on **every** move path (menu, keyboard, drag) whenever the source column's `value` is a string, and never otherwise.
- It is uniform because the client cannot know the group field's type: a `board` carries no field types, and this ADR does not add them.

**The server computes the swap.**
- For a single-valued group field, `from` carries no information and a server ignores it.
- For a set-valued field, the expected result is the card's set with `from` replaced by `value`. A move to `""` removes `from` only.
- The registry fixes what the client sends; the arithmetic is the server's.
- `from` is an additive input key, as the v0.16 `then` input's `contentType`/`bytes` are (ADR-0098 D4). A server that does not consume it ignores it, and pre-v0.17 clients omit it.

**Placements**
- A server MAY place the same `target` in several columns.
- Each appearance is a **placement**, identified by the card's `target` together with its column.
- The client MUST render every placement and MUST NOT merge or deduplicate cards across columns.
- The client MUST track pending state **per placement**. A pending move disables that placement's affordances only.
- Moves of two placements of one `target` MAY be in flight together. Each names its own `from`, and the server applies each to the value that is current when it arrives. So a server with set-valued group fields SHOULD make that read-modify-write atomic (a conditional write, [ADR-0061](0061-atomic-conditional-writes-and-cas.md)), and the edit facet's supersede-queue does not apply to moves: every move is its own commit.
- A client MAY omit, from a placement's destinations, any column that already holds a placement of the same `target`.

**Pre-v0.17 commits on a set-valued field**
- A commit without `from` is either a pre-v0.17 client's move or a whole-value write.
- A server SHOULD refuse such a commit when its `value` is not in the field's own edit grammar.
- In particular, it SHOULD NOT read a bare `""` as a clear. That is exactly what a pre-v0.17 client sends for a move to the ungrouped column.

`cardMove`'s members are unchanged. `from` belongs to the commit payload, not to `cardMove`.

### D4 — Linked cards, images and table rows carry link semantics (consumer row D-681; ADR-0098 D11's "navigation role for linked `table` rows")

**`card.link` and `image.link`**
- The activation target carries **link semantics** (`role="link"`) in place of `role="button"`.
- Enter MUST activate it. Space MAY, so that existing clients that honour both keys stay conforming.
- A linked card's accessible name SHOULD be its `title` when one is rendered. Link semantics name from content, and would otherwise read the whole card.

**`rowLinks`**
- The row stays a table row. A row of a table MUST NOT be given another role.
- Pointer activation anywhere on the row activates the link exactly once, and the row shows the link affordance.
- For keyboard and assistive technology, exactly **one** element **inside** the row carries link semantics, focusability and keyboard activation. That element wraps the content of the first cell, in column order, whose rendered text is non-empty after trimming. Its accessible name is that text.
- A row whose cells are all empty renders plain. A link with no accessible name is not offered.

D4 changes an existing client obligation (the role token) and changes nothing on the wire. A server cannot observe the difference, and a pre-v0.17 client remains a conforming v0.16 client. The precedent for amending an obligation in place is [ADR-0074](0074-route-rule-dot-segments.md).

### D5 — A v0.17 mint; deliberate scope

**Why a version.** v0.17 mints one `kind` value, one column type, one commit-payload member, a placement rule, and one tabulated shape. The shape adds no member. Pre-v0.17 behaviour needs a name, because authors reason about "a pre-v0.17 client" when they decide whether a `multiselect` column is safe to emit.

**Why these four.** The consumer's ruling (2026-09-22) scoped the batch to multiselect's three registrations plus the queued role fix. Their order of need is multiselect, then board grouping, then D-681. Items 1–3 depend on one another: a tags column is only useful on a board if a card can sit in each tag's column.

**Deliberately not in v0.17.** Each item below is a candidate for a later version and is unruled:
- a declared nav label and suppressible tab per view (backlog 4.2);
- compact row tiers and sticky composers (4.3);
- `table.rowActions` and column hints (4.7);
- a download affordance for stored files (4.9);
- `page.filter` / a view that takes input (4.10), which ADR-0098 D11 had placed "last in v0.17";
- a nav-tab count badge (4.11);
- the registration of the action-outcome channel (`message`/`tone` on an action's 2xx body);
- a declared submit emphasis on `form`.

**Not changed**
- The route rule's list: `from` is an opaque token, not a route.
- The path rule: `from` is not a path.
- The external-link rule and the text rule.
- The commit contract's one-in-flight rule for edit facets.
- `cardMove`'s members.
- `card.badges` and `badge`: a tag shown on a card is one `badges` entry or one `badge` node per tag, which v0.16 already admits.
- Every default and every existing fallback sentence.

No discovery token is added: everything here is client capability over ordinary rendering, the standing v0.10–v0.16 posture.

## Registry text (`spec/registries/ui-catalog-nodes.md`)

Line numbers are at the commit this ADR is drafted against. "Old" quotes the current text exactly, with line wraps ignored. "New" is the replacement text.

**E1 — ADR list (`:27-28`).**
Old:
```
[ADR-0097](../decisions/0097-ui-catalog-v015-semantic-tone.md), and
[ADR-0098](../decisions/0098-ui-catalog-v016-slot-fixes.md).
```
New:
```
[ADR-0097](../decisions/0097-ui-catalog-v015-semantic-tone.md),
[ADR-0098](../decisions/0098-ui-catalog-v016-slot-fixes.md), and
[ADR-0101](../decisions/0101-ui-catalog-v017-new-surfaces.md).
```

**E2 — the `edit` facet's `kind` row (`:238`).** Four edits to the one row:
- Type cell. Old: `` `"line"` \| `"multiline"` \| `"check"` \| `"select"` \| `"date"` \| `"number"` \| `"url"` \| `"relation"` ``. New: the same list followed by `` \| `"multiselect"` ``.
- Old: `(`select`/`date`/`number`/`url` added Since v0.5; `relation` Since v0.7)`. New: `(`select`/`date`/`number`/`url` added Since v0.5; `relation` Since v0.7; `multiselect` Since v0.17)`.
- Old: `(a pre-v0.5 client renders the four new kinds read-only by exactly this rule, and a pre-v0.7 client renders `relation` cells read-only the same way — additive growth as designed)`. New: `(a pre-v0.5 client renders the four new kinds read-only by exactly this rule, a pre-v0.7 client renders `relation` cells read-only the same way, and a pre-v0.17 client renders `multiselect` cells read-only the same way — additive growth as designed)`.
- Appended at the end of the cell, after `…through the unchanged commit contract.`:

  > `multiselect` (Since v0.17): the current value is a **JSON-encoded array of tag strings** — each tag is its own display text, never an id resolved through a candidate list; the client renders the tags as removable chips, **one chip per entry, in array order**, plus an entry field with typeahead over the **facet's own** `options` (per field, as for `select` — never a column's `choices`). **Create-on-type is part of the contract:** a typed token absent from `options` is legal and the client MUST offer to add it; an empty or absent `options` never disables the control. Commit posts the JSON-encoded array of the chips, in chip order, as `value` through the unchanged commit contract; `"[]"` clears. Seed, token and commit details are the **`multiselect` editing rules** below.

**E3 — the `edit` facet's `options` row (`:240`).** Two edits:
- Old: `Consumed **only** when `kind` is `"select"`: the suggestion list (datalist) for the combobox, each entry rendered as text`. New: `Consumed **only** when `kind` is `"select"` or (Since v0.17) `"multiselect"`: for `select`, the suggestion list (datalist) for the combobox; for `multiselect`, the entry field's typeahead candidates (the **`multiselect` editing rules** below) — each entry rendered as text`.
- After `(a closed set without an option-management UI would deadlock an option-less column).` insert: `For `multiselect` the openness is normative: an empty or absent `options` never disables the control, and create-on-type is required.`

**E4 — "Editing behavior" (`:243-255`).**
Old: `and (Since v0.7) `"relation"` a removable-chips control paired with a picker over the column's `choices` (the committed value is the JSON-encoded id array, not display text).`
New: `(Since v0.7) `"relation"` a removable-chips control paired with a picker over the column's `choices` (the committed value is the JSON-encoded id array, not display text), and (Since v0.17) `"multiselect"` a removable-chips control paired with an entry field offering typeahead over the facet's own `options` plus create-on-type (the committed value is the JSON-encoded tag array, never a joined string; the **`multiselect` editing rules** below).`

**E5 — a new paragraph between "Editing behavior" (ends `:255`) and "Commit contract" (`:257`).**

> **`multiselect` editing rules (Since v0.17).** *Seed.* The seed (per `value`) is parsed with the client's JSON parser, never evaluated. A seed empty after trimming ASCII whitespace is the empty set; otherwise the facet is consumed **iff** the seed parses to an array every entry of which is a string, and any other seed — a non-array, an array holding a non-string, unparseable text — makes **the facet ignored** (read-only render): an editor that cannot show the stored tags would, on its first commit, overwrite them with whatever it did show. *Chips.* One removable chip per seed entry, in array order, duplicates included; chip text is the entry, as text (text rule). Removing a chip MUST be operable by pointer **and** by keyboard. *Entry and typeahead.* The entry field suggests the consumed `options` entries; which entries match the typed text is the client's choice (non-normative); suggestions never constrain the committed value (advisory-validation rule — the `select` posture). *Create-on-type.* Whenever the typed text, trimmed of ASCII whitespace, is non-empty, the client MUST offer to add it as a token whether or not it matches an `options` entry; choosing a suggestion, or confirming the typed text (Enter in the entry field), adds one chip and clears the entry field. Enter in the entry field adds a token and is never a commit trigger. A trimmed-empty text adds nothing; a token equal by code units, after trimming, to an existing chip is not added a second time; case is not folded. A token is added **only by an explicit act** — never on loss of focus (uncommitted typed text is discarded, since a blur is not a decision), and pasted text is never split on a separator (a pasted `a, b` is the single token `a, b`; tags may contain commas). *Commit.* `value` is the JSON-encoded array of the current chips' texts in chip order — `"[]"` when none remain, **never `""`**. Commit trigger: focus leaving the control (entry field and chips together — the `relation` posture); the client MAY additionally commit after each chip added or removed. The one-in-flight, echo, pending, revert and repaint rules below apply unchanged.

**E6 — "Commit contract" (`:257-260`).** Two edits:
- Old: `all three strings, `value` the control's current text (for `"check"`: `"true"` or `"false"`)`. New: `all three strings, `value` the control's current text (for `"check"`: `"true"` or `"false"`; for `"multiselect"`: the JSON-encoded tag array)`.
- Old: `activation for `"check"`.` New: `activation for `"check"`; for `"multiselect"`, focus leaving the control (its editing rules — Enter in its entry field adds a token and never commits).`

**E7 — the `gridColumn` shape's `type` row (`:1082`).** Three edits:
- Type cell. Old: `` `"text"` \| `"number"` \| `"select"` \| `"date"` \| `"checkbox"` \| `"url"` \| `"relation"` \| `"rollup"` ``. New: the same list followed by `` \| `"multiselect"` ``.
- Old: `Strict whitelist (`relation`/`rollup` added Since v0.7)`. New: `Strict whitelist (`relation`/`rollup` added Since v0.7; `multiselect` Since v0.17)`.
- Appended after `(rollup cells carry no `edit` facet by construction).`:

  > `multiselect` (Since v0.17) renders each cell's `value` — the **JSON-encoded tag array itself**, not a display string — as **one chip per entry, in array order**: the client parses it with its JSON parser (never evaluated); when the result is an array, each string entry becomes a chip whose text is the entry, as text (text rule), with the chip treatment the client gives a `select` cell's value, and a non-string entry is dropped individually (display is lossless: no deduplication, no joining — a joined string would mis-split a tag containing the separator); when the value does not parse, or parses to a non-array, it renders verbatim as text (the plain-text fallback). Editing is via the `multiselect` edit kind, whose candidates are the cell facet's own `edit.options`.

**E8 — the `gridCell` shape's `edit` row (`:1100`).**
Old: `` `kind` matches the column's type (`line`/`number`/`date`/`url`/`select`/`check`/`relation`). For a `select` column, `edit.options` supplies the combobox datalist; ``
New: `` `kind` matches the column's type (`line`/`number`/`date`/`url`/`select`/`check`/`relation`/`multiselect`). For a `select` column, `edit.options` supplies the combobox datalist, and for a `multiselect` column (Since v0.17) the entry field's typeahead candidates — per facet, as for `select`, never the column's `choices`; ``

**E9 — `dataGrid` old-client degradation (`:1143-1150`).** Append after `…the document stays fully rendered.`:
> A pre-v0.17 client renders a `multiselect` column as `text` (the `type` whitelist fallback) — each cell shows its raw JSON-encoded array as text — with its cells read-only (unknown edit `kind` ⇒ facet ignored): the same valve.

**E10 — `dataGrid` Since (`:1152-1154`).**
Old: `` `gridColumn.menu`'s typed-entry sentence: v0.16). ``
New: `` `gridColumn.menu`'s typed-entry sentence: v0.16; the `multiselect` column type: v0.17). ``

**E11 — tabulate the `cardMove` shape the `move` row already names (`:1204`).** This edit is editorial only and adds no member. The row itself is unchanged. Insert the following after the `boardCard` shape table, which ends `:1233`:

> **`cardMove` shape** — the board's move commit contract (registered by ADR-0068, v0.7; tabulated by ADR-0101 with its members unchanged):
>
> | Field | Type | Required | Client obligation |
> |---|---|---|---|
> | `verb` | string (verb route) | yes | MUST pass the route rule before any move affordance is wired; the verb every move commits to (see **Card moves**). |
> | `field` | string | yes | Consumed iff a non-empty string; sent verbatim as the commit's `field`; MUST never reach a class name, attribute, or markup (it is data and is never displayed). |

**E12 — "Card moves" (`:1206-1215`).** The paragraph is replaced whole, and a new paragraph follows it:

> **Card moves.** When `move` validates **and** a card's own `target` passes the path rule, the client offers per-card move affordances — operable by **menu/keyboard (required)**; drag between columns is optional polish that MUST commit through this same contract or not at all (the `pageTree` posture) — committing `POST` to `move.verb` with **`{target, field: move.field, value: <the destination column's value>, from: <the source column's value>}`** — the `edit` facet's commit payload plus one member, deliberately: a board move *is* a cell write, validated server-side like any other. `from` (Since v0.17) is the `value` of the column the card is moved **out of** — `""` from the ungrouped column — an **opaque token, never interpreted**, sent verbatim exactly as `value` is; the client includes it on every move path whenever the source column's `value` is a string, and never otherwise. It exists because one card can sit in several columns (next paragraph): `value` names where the card goes, `from` names which of its placements moves. **The server computes the result**: for a single-valued group field `from` carries no information and is ignored; for a set-valued one the expected result is the card's set with `from` replaced by `value` (a move to `""` removes `from` only) — the registry fixes what the client sends, not the arithmetic. A server that does not consume `from` ignores it: like the v0.16 `then` input's `contentType`/`bytes`, it is an additive input key, and a pre-v0.17 client omits it. A card with an invalid or missing `target` renders without move affordances but renders fully otherwise (move-independent — the `treeItem` independent-gates precedent). The commit is structural and non-optimistic (pending + await the re-invoked view; silent `ok`; `err` on failure); an impossible or rejected move is the server's to reject — placement is server truth.
>
> **Several placements of one card (Since v0.17).** A server MAY place the same `target` in several columns — a card grouped by a field that holds several values per row appears once in each matching column. Each appearance is a **placement**, identified by the card's `target` together with its column. The client MUST render every placement (never merging or deduplicating cards across columns) and MUST track pending state **per placement**: a pending move disables that placement's move affordances only. Moves of two placements of one `target` MAY be in flight together — each carries its own `from` and the server applies each to the value current when it arrives — so the `edit` facet's supersede queue does not apply to moves (every move is its own commit), and a server with set-valued group fields SHOULD perform that read-modify-write atomically (a conditional write, ADR-0061) so concurrent moves do not lose each other. A client MAY omit, from a placement's destinations, the columns that already hold a placement of the same `target`. On a set-valued group field a commit **without** `from` is a pre-v0.17 client's move or a whole-value write: a server SHOULD refuse any such commit whose `value` is not in that field's own edit grammar, and in particular SHOULD NOT read a bare `""` as a clear — that is exactly what a pre-v0.17 client sends for a move to the ungrouped column.

**E13 — the `boardColumn` shape's `value` row (`:1222`).** Two edits:
- Old: `The column's group-field value — the string a move to this column commits as the move's `value`.` New: `The column's group-field value — the string a move to this column commits as the move's `value`, and (Since v0.17) a move out of this column commits as the move's `from`.`
- Old: `a non-string `value` → the column renders (label + cards) but is not offered as a move destination.` New: `a non-string `value` → the column renders (label + cards) but is not offered as a move destination, and a move out of it carries no `from`.`

**E14 — the `boardCard` shape's `target` row (`:1231`).** The obligation cell is replaced whole:
> MUST pass the path rule; invalid → treated as absent. The card's underlying row: the value a board-move commit's `target` member carries, sent verbatim and never fetched (the standing facet-target posture). Since v0.17 one `target` may appear on cards in several columns; a card's **move identity** is its `target` together with its column — a *placement* (the **Several placements of one card** paragraph). A card without a valid `target` renders without move affordances; everything else about it renders unchanged.

**E15 — `board` old-client degradation (`:1235-1237`) and Since (`:1239`).**
- Append after `…where the degradation carries no weight.`:
  > A pre-v0.17 client omits `from` and renders each placement of a multiply-placed `target` as an independent card whose moves carry no `from` — which a server with set-valued group fields refuses (the placements paragraph), so the failure is an `err`, never a silent rewrite. A v0.17 client against a pre-v0.17 server whose move verb refuses unknown input keys sees every move fail with `err` — loud, never silent.
- Old: `Since: v0.7 (`boardColumn.add`'s typed-entry sentence: v0.16). Status: provisional.` New: `Since: v0.7 (`boardColumn.add`'s typed-entry sentence: v0.16; the move commit's `from` and several placements per card: v0.17). Status: provisional.`

**E16 — `card.badges` (`:577`): no change.** A tag on a card is one `badges` entry, which is a string or, Since v0.16, `{label, tone}`. A `board` card's `fields` holds one `badge` node per tag. Neither carrier needs a new member.

**E17 — the `card` node's `link` row (`:579`).**
Old: `the clickable affordance (styling, `role="button"`, focusability) and the activation handlers are applied together, and activation MUST work by pointer **and** by keyboard (Enter/Space).`
New: `the clickable affordance (styling, **link semantics** — `role="link"` — and focusability) and the activation handlers are applied together, and activation MUST work by pointer **and** by keyboard (Enter MUST activate; Space MAY). The activation target's accessible name SHOULD be the card's `title` when one is rendered (link semantics would otherwise name it by the whole card's text). Since v0.17 — through v0.16 this sentence named `role="button"`, which announces a navigation as a command.`

**E18 — `card` Since (`:585-587`).**
Old: `` `badges` widened to admit `{label, tone}` entries, `link.label`, and the `actions` typed-entry sentence: v0.16). ``
New: `` `badges` widened to admit `{label, tone}` entries, `link.label`, and the `actions` typed-entry sentence: v0.16; `link`'s link semantics: v0.17). ``

**E19 — the `table` node's `rowLinks` row (`:626`).**
Old: `then the whole row becomes the activation target with pointer **and** keyboard activation and link affordance, exactly as `card.link`.`
New: `then the row navigates to that route. **Pointer:** activation anywhere on the row activates it, exactly once, and the row shows the link affordance. **Keyboard and assistive technology** (Since v0.17): the row keeps its table-row semantics — a row of a table MUST NOT be given another role — and exactly **one** element inside the row carries link semantics (`role="link"`), focusability and keyboard activation (Enter MUST activate; Space MAY): an element wrapping the content of the first cell, in column order, whose rendered text is non-empty after trimming ASCII whitespace (never the cell or row element itself), with that cell's rendered text as its accessible name. A row whose every cell is empty after trimming renders plain — a link with no accessible name is not offered. Through v0.16 this entry said the whole row activated "exactly as `card.link`", which put `role="button"` on a table row.`

**E20 — `table` Since (`:643-644`).**
Old: `` `columnFormats`: v0.16). ``
New: `` `columnFormats`: v0.16; `rowLinks`' in-row link element: v0.17). ``

**E21 — the `image` node's `link` row (`:929`).**
Old: `the clickable affordance (styling, `role="button"`, focusability) and the activation handlers are applied together, activation MUST work by pointer **and** by keyboard (Enter/Space),`
New: `the clickable affordance (styling, link semantics — `role="link"`, Since v0.17 — and focusability) and the activation handlers are applied together, activation MUST work by pointer **and** by keyboard (Enter MUST activate; Space MAY),`

**E22 — `image` Since (`:932`).**
Old: `Since: v0.2 (`move`, `remove`: v0.4). Status: provisional.`
New: `Since: v0.2 (`move`, `remove`: v0.4; `link`'s link semantics: v0.17). Status: provisional.`

**E23 — `spec/decisions/README.md`.** One index row after 0100:
> | [0101](0101-ui-catalog-v017-new-surfaces.md) | UI catalog v0.17: **new surfaces** — `multiselect` as an edit kind and a grid column type (a JSON-encoded tag array; chips, typeahead over the facet's `options`, create-on-type), a board move's opaque `from` with several placements per card (the server computes the swap), link semantics for linked cards, images and table rows; node count unchanged (40). | proposed |

The registered-node index table (`:464-507`) is unchanged, because no node is added.

## Alternatives rejected

- **Client-computed swap.** In this design the client sends the card's whole new set. The board does not carry that set: a card shows only the tags that have columns, while off-column tags are invisible on the board. The client would drop them, would race every concurrent edit of the cell, and would need field-type knowledge the catalog deliberately keeps server-side. `from` is one opaque token, and the server owns the arithmetic.
- **Per-(card, column) payloads.** Here each placement carries its own move input, for example a `boardCard.move` holding the set the server wants written. Payload grows with every placement. Server state travels through the client and comes back as a write. And a second commit channel sits beside `cardMove`. The client already knows a placement's identity (its `target` and its column), so one member is enough.
- **A new node type** (a tag board, or a `tags` node). This duplicates the whole `board` contract for a difference of one input member, and forks every client's board code. A pre-v0.17 client would also lose the whole board to an inert placeholder instead of degrading it card by card.
- **Reusing `relation` for tags.** A relation's candidates are a column's `(id, label)` `choices`. Its cell `value` is a verb-emitted display string, and its picker has nothing to offer without `choices`. Tags are their own display text, must be created by typing, and must work with no options at all. Stretching `relation` would change what its registered members mean.
- **A `multiple: true` flag on `select`.** A pre-v0.17 client ignores the flag and edits through a single-value combobox, committing a bare string over the stored set. The unknown-kind valve exists so that the wrong control shape never commits (`kind` row).
- **A joined display string in `gridCell.value`, with the array only in `edit.value`.** A tag containing the separator mis-splits, and the client would have to parse the display string to draw chips anyway.
- **Column-level candidates for `multiselect` (the `choices` payload rule).** `select`'s `options` are per facet today. Keeping `multiselect` identical means a select→multiselect retype changes one token. The per-cell repetition is a cost `select` already carries, and a later version can move both together.
- **A server opt-in for `from` (`cardMove.from: true`).** It prevents only one failure: a v0.17 client against a pre-v0.17 server that refuses unknown keys, which fails loudly. Its own failure mode is worse. A server that forgets the flag on a set-valued board receives whole-value writes and silently loses placements.
- **Keeping `role="button"`.** Every conforming client would go on announcing a navigation as a command, and would go on putting a role on a `<tr>` that a row of an exposed table may not carry.
- **`role="link"` on the `<tr>`.** This hits the same table-row restriction, and a row of an exposed table carries only the row role.
- **The role as a SHOULD.** Two conforming clients would announce the same surface differently, and no conformance test could pin either.
- **Mandating a real `<a href>`.** A route is a verb route the client resolves. The registry defines no URL mapping for routes, so it cannot mandate an `href`.

## Consequences

- **Docs-only upstream.** There is no WIT, OpenAPI, host code or js-runner change, and no discovery token. The node count is unchanged at 40.
- **D1–D3 are additive.** A pre-v0.17 client:
  - shows a `multiselect` column as raw JSON text, read-only;
  - renders every placement of a multiply-placed card as its own card;
  - sends moves without `from`. A server with set-valued group fields refuses those moves, so the result is an `err`, never a silent rewrite.
- **Residual: a v0.17 client against a pre-v0.17 server.** If that server's move verb refuses unknown input keys, every move fails with `err`. The registering consumer ships client and server in lockstep, and its move verb ignores unknown keys.
- **D4 is not additive in wording.** It is the registry's second in-place change to an existing client obligation, after ADR-0074's narrowing. Nothing changes on the wire, a server cannot observe it, and a pre-v0.17 client stays a conforming v0.16 client.
- **The in-repo demo client is left as is.** `demo/tabularasa/ui/app.js:264` keeps `role="button"`. It is a v0-era demonstration that predates every version since v0.2, and it is not a conformance reference.
- **Servers take on one cost.** A server that groups a board by a set-valued field takes on an atomic read-modify-write per move (the SHOULD in D3).
- **Clients take on two costs.** A chips editor with create-on-type, and per-placement pending state on boards.
- **Payload.** `multiselect` repeats `options` per cell, as `select` does today.

## Provenance

The consumer's rulings of 2026-09-22 drive this ADR:
- a new catalog kind with full tagging (chips, typeahead, create-on-type);
- a board grouped by multiselect places a card in **every** tag's column;
- v0.17 is this batch.

D-681 was opened on 2026-09-08 by the consumer's first-execution-batch review. That review's ruling was that REST/ACT compliance is mandatory and the registry's text governs, so the role change had to be a registry change. ADR-0098 D11 assigned the table-row half to v0.17. The design and its verification are in the consumer's plan (`docs/plans/proposal-catalog-v017-multiselect.md` in `cognitivegears/tabularasa`).
