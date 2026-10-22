---
status: accepted
amends: [68]
summary: >-
  Catalog v0.17 adds the `multiselect` edit kind and column type (a JSON array of self-describing tags), a board move's opaque `from` member with per-placement tracking, and link semantics for linked cards, images and table rows (`role="link"` on an element inside the row, never on the `<tr>`). No discovery token is added.
---
# ADR-0101 — UI catalog v0.17: new surfaces (the `multiselect` edit kind and column type, a board move's `from`, and link semantics for linked surfaces)

## Context

[ADR-0098](0098-ui-catalog-v016-slot-fixes.md) (v0.16) fixed slots that already existed. Its D11 kept "new surfaces" for the next version, and named one of them: **a navigation role for linked `table` rows**. Building a book tracker (a table, views, a board and a dashboard) through an in-app agent exposed three gaps the catalog cannot express, plus the queued role problem.

1. **No set-valued field.** The book tracker's tags could only be stored as free text. The catalog has single-valued `select` (one token per cell) and `relation` (a set of *opaque ids*, picked from a column's `choices` and displayed through a verb-emitted string). It has no field whose value is a *set of user-typed tokens that are their own display text*. That is the ordinary "tags" field, and a user needs to add a tag nobody has used before (create-on-type).
2. **No way for a board to group by a set.** A `board` places each card in exactly one column today: a move commits `{target, field, value}`, and `value` is the whole new field value (the board's "Card moves" paragraph in [`ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md)). A card grouped by a set-valued field belongs in *every* column its set names. Once a card sits in several columns, `value` alone cannot say *which* placement moved, so the commit needs one more member.
3. **The `board` row names a `cardMove` shape the registry never tabulated.** The `board` row says "per the **`cardMove` shape** below", but the registry carried no such table. The shape was registered only in [ADR-0068](0068-ui-catalog-v07-views-relations-embeds.md) (`{verb*, field*}`). v0.17 touches this contract, so it tabulates the shape.
4. **Linked surfaces are announced as buttons.**
   - `card.link` names `role="button"` for a surface whose activation *navigates* (the `card` node's `link` row).
   - `image.link` behaves "identically to `card.link`" (the `image` node's `link` row).
   - `rowLinks` behaves "exactly as `card.link`" (the `table` node's `rowLinks` row), so a conforming client puts `role="button"` on a `<tr>`. That both misnames a navigation and gives a table row a role that ARIA in HTML does not allow a row of an exposed table to carry.

   The registry's own text governs, so the fix belongs in the registry, not in a client.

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

The full text is the **`multiselect` editing rules** paragraph in the registry. `edit.options` stays `string[]`; only its "consumed only when" clause widens.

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

### D4 — Linked cards, images and table rows carry link semantics (ADR-0098 D11's "navigation role for linked `table` rows")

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

**Why these four.** Multiselect's three registrations plus the queued role fix. Items 1–3 depend on one another: a tags column is only useful on a board if a card can sit in each tag's column.

**Deliberately not in v0.17.** Each item below is a candidate for a later version:
- a declared nav label and suppressible tab per view;
- compact row tiers and sticky composers;
- `table.rowActions` and column hints;
- a download affordance for stored files;
- `page.filter` / a view that takes input;
- a nav-tab count badge;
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


## Registry text

The normative text lives in [`spec/registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md):
- the `edit` facet's `kind` and `options` rows, "Editing behavior", the `multiselect` editing rules paragraph, and "Commit contract";
- the `gridColumn` `type` row, the `gridCell` `edit` row, and `dataGrid` old-client degradation and Since;
- the `cardMove` shape table (editorial, no new member), "Card moves", the `boardColumn` `value` and `boardCard` `target` rows, and `board` old-client degradation and Since;
- the `card` `link`, `table` `rowLinks` and `image` `link` rows, with each node's Since.

The registered-node index is unchanged, because no node is added.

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
- **Residual: a v0.17 client against a pre-v0.17 server.** If that server's move verb refuses unknown input keys, every move fails with `err`.
- **D4 is not additive in wording.** It is an in-place change to an existing client obligation, as ADR-0074's narrowing was. Nothing changes on the wire, a server cannot observe it, and a pre-v0.17 client stays a conforming v0.16 client.
- **The in-repo demo client was left as is.** It kept `role="button"`: a v0-era demonstration that predated every version since v0.2 and was not a conformance reference. It was removed from the tree on 2026-10-20 (restact#495).
- **Servers take on one cost.** A server that groups a board by a set-valued field takes on an atomic read-modify-write per move (the SHOULD in D3).
- **Clients take on two costs.** A chips editor with create-on-type, and per-placement pending state on boards.
- **Payload.** `multiselect` repeats `options` per cell, as `select` does today.
