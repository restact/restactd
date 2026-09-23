# ADR-0063 — UI catalog v0.4: block editing (edit/compose/move/remove facets, runs, block nodes)

- Status: accepted
- Date: 2026-07-21
- Amended 2026-07-23: the block `move` contract gains a **positional** commit form (Since v0.6)
  alongside the adjacent `{target, dir}` form: a client MAY commit **`{target, after}`**, where
  `after` is the destination's preceding sibling's own declared facet `target` (the `compose`
  `after` posture — an already-path-validated, server-authored value, never synthesized by the
  client) or the `""` head token ([ADR-0067](0067-ui-catalog-v06-page-tree.md)'s sentinel) for a
  move to the first position. Exactly one of `dir`/`after` travels per commit — the member
  present discriminates the forms; with no `parent` member, omitted-`after` cannot mark a tail
  as it does in tree move, so a tail move names the last sibling. The adjacent form is not
  deprecated (menu/keyboard affordances keep it); the positional form exists so a drag that
  drops a block an arbitrary distance away commits **once** — the drag-through-the-contract
  rule is unchanged. Client-side decomposition of a drop into N sequential `dir` commits was
  considered and rejected: N round-trips with a partial-failure window mid-sequence, and an
  inconsistency with the tree's positional contract. (Driven by the consumer's M10
  UI-refinement round; approved by Chris 2026-07-23.)
- Amended 2026-07-30: the two facet **carrier sets widen to the component nodes** — thirteen
  component node types (`stat`, `barChart`, `table`, `card`, `columns`, `tabs`, `accordion`,
  `progress`, `meter`, `badge`, `link`, `fieldList`, `form`) join **block-capable** (may carry
  `move`/`remove`, adjacent and positional commit forms unchanged), and the same thirteen
  together with `callout` (block-capable since v0.4) join **edit-capable** (may carry `edit`) —
  with one carrier-specific rule: a component carrier has no canonical display string, so an
  `edit` whose `value` is absent is **ignored** (read-only render), never seeded from an empty
  string (a blur against an unseeded control would otherwise commit an empty value over the
  block's entire configuration). No new nodes, shapes, `kind` values, contracts, or discovery
  token — a dated v0.8 amendment, no version bump, the
  [ADR-0069](0069-viewembed-block-facets.md) carrier-membership precedent, recorded in
  [ADR-0073](0073-component-facet-carriers.md). (Driven by the consumer's M13 "universal page"
  work; exact wording approved verbatim by Chris 2026-07-30.)
- Amended 2026-09-23: The rejected alternative "client-side markdown rendering" is superseded for
  *display* by [ADR-0103](0103-ui-catalog-v018-text-markdown.md); editing capture and shorthand
  serialization remain as ruled. (Catalog v0.18, `text.markdown`; approved by Chris 2026-09-23.)

## Context

The catalog through v0.3 is read-and-invoke: a view verb shapes presentation, and mutation flows
only through whole-control nodes (`action`, `form`, `upload`). The driving consumer
(`cognitivegears/tabularasa`, its M7 "Documents" milestone; proposal
`docs/plans/m7-catalog-v04-proposal.md` in that repo, decided and approved 2026-07-21) needs
direct-manipulation **inline editing** on the generic client — click into a block of a document
page and edit it in place, insert/reorder/delete blocks, with all state server-authoritative over
ordinary verb invocations — and, one milestone later, the *same* mechanism must drive database
grid-cell editing. The load-bearing design choice, made there and registered here: **one generic,
optional facet vocabulary** that registered nodes may carry, rather than bespoke
`editableText`-style node types per block kind — one client capability, every surface inherits it.

This is the largest registry change since v0.2 (ADR-0058) and follows the same shape: one
additive batch, co-designed with the exercising application, zero-exerciser items cut. Like
ADR-0059 it is **docs-only**: the commit path is ordinary verb invocation, already universal — no
host code, no WIT, no OpenAPI, no js-runner change, and therefore no rebuild/resync of anything.

Four contested points were ruled by the consumer's owner (Chris) on 2026-07-21 before this
change was carried upstream:

1. **Headings are a dedicated `heading` node**, not `text.style` enum growth (ruled *against* the
   drafting architect's recommendation): the degradation argument for the style route — a
   `heading` node renders as an inert placeholder on pre-v0.4 clients, so heading text would
   vanish, where a style member degrades to visible body text — was weighed at zero because the
   registering consumer ships client and server in lockstep with nothing deployed; with
   degradation moot, semantic cleanliness wins (a heading is a construct with a level; `style`
   stays a pure presentation enum).
2. **The `remove` facet is included**: Backspace-merge deletes only text blocks; `image`/
   `divider`/`callout` blocks have no editor to backspace in and would be undeletable.
3. **`edit.split`/`edit.merge` are included** in the batch: Enter-split/Backspace-merge is core
   to the editing model and there is no non-catalog mechanism for a client to learn the verbs.
4. **Link marks are internal-only**: a `link`-marked run activates a verb route under the
   existing route rule; external URLs remain unrepresentable (the `image.src` posture). A
   scheme-checked external form is deferred until a milestone exercises it.

## Decision

**1. Registry (`../registries/ui-catalog-nodes.md`): four shared facet contracts, Since v0.4,
additive-only as always.**

- **`edit`** — `{verb, target, field, kind, value?, split?, merge?}` on the edit-capable nodes
  (`text`, `heading`, `todo`, `quote`, `code`, plus `page.titleEdit`). Activate-to-edit swaps in
  a plain-text form control per `kind` (`line` | `multiline` | `check`, strict whitelist —
  unknown kind ⇒ the facet is **ignored**, read-only render; that ignore-on-unknown is the
  forward-compatibility mechanism by which later versions add kinds such as `select`/`number`/
  `date` without breaking v0.4 clients). Commit = `POST {target, field, value}` (all strings;
  `check` commits `"true"`/`"false"`) on blur/Enter/optional idle debounce — never per
  keystroke, at most one in flight per `(target, field)`. Optimistic echo SHOULD (text nodes
  only), pending state MUST, error ⇒ revert + `err`. A repaint MUST NOT discard an active
  editor's uncommitted content (preserve the control across the repaint or defer the repaint;
  losing input is non-conforming). `split` (Enter ⇒ `{target, field, before, after}`) and
  `merge` (Backspace at offset 0 ⇒ `{target, field, value}`) are optional, independently
  consumed, structural (non-optimistic).
- **`compose`** — `{verb, types: [{type, label}, ...]}` on `page`: a server-declared insertion
  menu ("+" affordance; slash menu optional UX). Selection posts `{type}` or `{type, after}`,
  `after` sourced only from a sibling's already-validated facet `target`. `type` is an
  app-defined token, submitted verbatim, never displayed.
- **`move` / `remove`** — `{verb, target}` on the block-capable nodes (`text`, `heading`,
  `todo`, `quote`, `code`, `image`, `callout`, `divider`). Move-up/move-down (posts
  `{target, dir}`, `dir` ∈ `"up"`/`"down"`; future drag commits through the same contract) and a
  delete affordance (posts `{target}`).

Facet routes join the route rule's enumeration (validated, grammar + resolvability, before any
affordance is wired); facet `target`s join the path rule's (validated identically, never fetched
— they travel only as commit input). A facet with a missing/invalid required member is ignored —
the node renders read-only, never inert. The **notification rule gains a facet deviation**:
facet-commit success is silent (the clearing pending affordance is the signal); the `err` half
is unchanged, with problem-detail text SHOULD-supplied and SHOULD-displayed.

**2. Inline rich text: `text.runs` — data, never markup.** `text` (and by reference `heading`,
`quote`) gains `runs: [{text, marks?, view?}]`, superseding `value` for display when present and
valid. `marks` is a **closed whitelist** — `b` | `i` | `code` | `link` — unknown tokens ignored
individually and never reaching class/attribute/markup; `view` is consumed only with a `link`
mark and under the full route rule. Run text is never parsed — `**` or `<b>` in a run renders
literally. Editing pairs with a **server-side** shorthand: the verb parses author shorthand into
`runs` and supplies the stored source as `edit.value`; the client never parses or serializes
markup (conformance requirement in `../presentation-verbs.md` §4 — no `contentEditable`-style
markup path exists). Authoring note: emit `value` as the plain-text flattening alongside `runs`
so pre-v0.4 clients keep the words.

**3. Four new nodes, Since v0.4 / provisional:** `heading` (`value`*, `level` ∈ 1|2|3 default 1,
`runs`, `edit` [`kind` MUST be `line`], `move`/`remove`; per ruling 1 its old-client degradation
— heading text lost to an inert placeholder — is stated honestly in the entry), `todo` (`label`*,
`checked`, `edit` for the label, `toggle` — a second edit facet, consumed iff `kind:"check"`,
for the checkbox; no `runs`, deliberately), `quote` (`value`*, `runs`, facets), `code` (`value`*,
monospace, **no syntax highlighting** — a tokenizer over untrusted content is deliberately
outside the contract; `language` is a text label that MUST never reach a class name — the
`class="language-x"` idiom is exactly what that forbids). Existing nodes change additively only:
`page` + `compose`/`titleEdit`, `list` + `style` (`plain`|`bullet`|`number` — a document list is
a `list` of ordinary faceted nodes; no list-item node exists), `text` + `runs`/facets, and
`image`/`callout`/`divider` + `move`/`remove`.

**4. No discovery token, deliberately.** The facets describe *client* capability; the commit
path is ordinary verb invocation, available on every conformant server. There is no optional
server feature to gate on — gating would invert the established pattern (`upload`/
`binary-values`, `page.subscribe`/`event-subscriptions`, where the *server* capability is
optional). Old client + v0.4 document = a read-only view (facets ignored; the four new nodes
inert). New client + older document = byte-identical behavior. A `catalogVersion` discovery
field stays deferred (`../presentation-verbs.md` §7).

*Rejected alternatives:* per-block-kind editable node types (`editableText` etc. — a parallel
vocabulary that would be re-minted for grids); `contentEditable` capture (paste/IME inject
elements; interception puts a parser at the trust boundary); client-side markdown/shorthand
rendering or parsing (moves interpretation across the trust boundary); `text.style` heading
growth (ruling 1); external-URL link marks (ruling 4); a discovery feature token (above);
kanban/drag payloads, nested blocks, comments, history, and multi-write batch/transactions (the
consumer's split/merge and tree ops stay verb-side-ordered, non-atomic; a batch-write ask
returns only with evidence of need).

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync (as ADR-0059; unlike ADR-0061's runner resync). The registry grows 25 → 29
  nodes plus the facet-contracts section.
- **The trust boundary gains no new *kind* of surface.** Every new crossing is an
  already-patterned one: routes under the route rule, targets under the path rule, closed enums
  (`kind`, `marks`, `level`, `list.style`, `dir`) under the text rule's whitelist discipline,
  and user-edited text reaching the DOM only as control values or text nodes. The two sharpest
  edges are pinned normatively: run text is never markup, and shorthand parsing is server-side
  only.
- **The editing feel is commit-granular by design** — blur/Enter/debounce round-trips, not
  keystroke sync. That is the architecture's honest price for server-authoritative state with no
  client doc model; the registry text pins the floor (no per-keystroke commits) rather than
  hiding it.
- **Unknown-`kind` ignore is the versioning valve**: the anticipated v0.5 grid batch (new kinds,
  new carriers, an `options` member for `select`) is additive against this contract by
  construction.
- **The conformance reference implementation owes an implementation:** the tabularasa client
  implements the facet runtime next (its ADR-0010 records the architecture); the single-file
  demo does not track v0.4.
- Registry permanence applies as always: these contracts cannot be un-shipped, only superseded —
  the reason the four contested points were ruled before this change was carried upstream.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0059]: 0059-ui-catalog-v0.3-subscribe.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
