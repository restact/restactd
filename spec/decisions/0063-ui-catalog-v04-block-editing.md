---
status: accepted
summary: >-
  UI catalog v0.4 adds one shared, optional facet vocabulary (edit, compose, move, remove) that
  registered nodes carry for inline block editing, text.runs rich text as data never markup, and
  heading/todo/quote/code nodes. No discovery token; commits are ordinary verb invocations.
---
# ADR-0063 — UI catalog v0.4: block editing (edit/compose/move/remove facets, runs, block nodes)

Normative rules live in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md)
(facet contracts, node entries); this record keeps the design choices and their rationale. Later
amendments: carrier sets widened by ADR-0069 and ADR-0073; the rejected "client-side markdown
rendering" alternative is reversed for *display only* by ADR-0103 (editing capture and shorthand
serialization stay as decided here).

## Context

The catalog through v0.3 is read-and-invoke: a view verb shapes presentation, and mutation flows
only through whole-control nodes (`action`, `form`, `upload`). A generic client needs direct
manipulation **inline editing**: click into a block of a document page and edit in place,
insert/reorder/delete blocks, with all state server-authoritative over ordinary verb invocations,
and the *same* mechanism must later drive database grid-cell editing. The load-bearing choice:
**one generic, optional facet vocabulary** registered nodes may carry, rather than bespoke
`editableText`-style node types per block kind, so one client capability serves every surface.

This is the largest registry change since v0.2 (ADR-0058) and has the same shape: one additive
batch co-designed with the exercising application, zero-exerciser items cut. Like ADR-0059 it is
**docs-only**: the commit path is ordinary verb invocation, so no host code, WIT, OpenAPI or
js-runner change and nothing to rebuild.

Four contested points were decided:

1. **Headings are a dedicated `heading` node**, not `text.style` enum growth. The style route
   degrades better (a `heading` node renders as an inert placeholder on pre-v0.4 clients, so its
   text vanishes), but the registering consumer ships client and server in lockstep, so
   degradation was weighed at zero; with it moot, semantic cleanliness wins (a heading has a
   level; `style` stays a pure presentation enum).
2. **The `remove` facet is included**: Backspace-merge deletes only text blocks; `image`/
   `divider`/`callout` blocks have no editor to backspace in and would be undeletable.
3. **`edit.split`/`edit.merge` are included**: Enter-split/Backspace-merge is core to the editing
   model and there is no non-catalog way for a client to learn the verbs.
4. **Link marks are internal-only**: a `link`-marked run activates a verb route under the route
   rule; external URLs stay unrepresentable (the `image.src` posture). A separate
   `externalLink` node (not link marks) carries external hrefs under its own gate (ADR-0076).

## Decision

**1. Four shared facet contracts, Since v0.4, additive-only.**

- **`edit`** `{verb, target, field, kind, value?, split?, merge?}` on edit-capable nodes.
  Activate-to-edit swaps in a plain-text control per `kind` (`line` | `multiline` | `check`,
  strict whitelist). An unknown `kind` makes the facet **ignored** (read-only render): that
  ignore-on-unknown is the forward-compatibility valve by which later versions add kinds without
  breaking v0.4 clients. Commit is `POST {target, field, value}` (strings) on blur/Enter/optional
  idle debounce, never per keystroke, at most one in flight per `(target, field)`. A repaint MUST
  NOT discard an active editor's uncommitted content. `split` and `merge` are optional,
  structural (non-optimistic).
- **`compose`** `{verb, types: [{type, label}, ...]}` on `page`: a server-declared insertion menu.
  Selection posts `{type}` or `{type, after}`, `after` sourced only from a sibling's
  already-validated facet `target`; `type` is an app-defined token, submitted verbatim.
- **`move` / `remove`** `{verb, target}` on block-capable nodes. Move posts `{target, dir}`
  (`up`/`down`, the adjacent form) or the positional form `{target, after}`, where `after` is the
  destination's preceding sibling's own declared facet `target` (never synthesized by the client)
  or the `""` head token (ADR-0067's sentinel) for the first position; exactly one of `dir`/`after`
  travels per commit. Without a `parent` member a tail move names the last sibling. The adjacent
  form is not deprecated (menu/keyboard affordances use it); the positional form exists so a drag
  an arbitrary distance away commits **once**. Client-side decomposition of a drop into N
  sequential `dir` commits is rejected: N round-trips with a partial-failure window. `remove`
  posts `{target}`.

Facet routes join the route rule's enumeration; facet `target`s join the path rule's (never
fetched, only commit input). A facet with a missing or invalid required member is ignored: the
node renders read-only, never inert. Facet-commit success is silent (the pending affordance
clears); the `err` half of the notification rule is unchanged. The carrier sets (which nodes are
block-capable or edit-capable) are in the registry. A component carrier has no canonical display
string, so an `edit` with an absent `value` is ignored there (ADR-0073).

**2. Inline rich text: `text.runs` is data, never markup.** `text` (and by reference `heading`,
`quote`) gains `runs: [{text, marks?, view?}]`, superseding `value` for display when present and
valid. `marks` is a closed whitelist (`b` | `i` | `code` | `link`), unknown tokens ignored
individually; `view` is consumed only with a `link` mark and under the full route rule. Run text
is never parsed (`**` or `<b>` renders literally). Editing pairs with a **server-side** shorthand:
the verb parses author shorthand into `runs` and supplies the stored source as `edit.value`; the
client never parses or serializes markup (conformance requirement in
`../presentation-verbs.md` §4; no `contentEditable` markup path). Authors emit `value` as the
plain-text flattening alongside `runs` so older clients keep the words.

**3. Four new nodes:** `heading` (`level` 1-3, `edit.kind` MUST be `line`), `todo` (an `edit` for
the label plus a `toggle` edit consumed iff `kind:"check"`; no `runs`, deliberately), `quote`, and
`code` (monospace, **no syntax highlighting**: a tokenizer over untrusted content is outside the
contract; `language` is a text label that MUST never reach a class name). Existing nodes change
additively only (`page` + `compose`/`titleEdit`, `list` + `style`, `text` + `runs`/facets,
`image`/`callout`/`divider` + `move`/`remove`).

**4. No discovery token, deliberately.** The facets describe *client* capability, and the commit
path is ordinary verb invocation available on every conformant server; gating would invert the
established pattern (`upload`/`binary-values`, where the *server* capability is optional). Old
client plus v0.4 document is a read-only view; new client plus older document is byte-identical
behavior.

## Alternatives considered

Per-block-kind editable node types (a parallel vocabulary re-minted for grids); `contentEditable`
capture (paste/IME inject elements; interception puts a parser at the trust boundary); client-side
markdown rendering or parsing (moves interpretation across the trust boundary; display-only
reversal by ADR-0103); `text.style` heading growth (point 1); external-URL link marks (point 4); a
discovery token (above); kanban/drag payloads, nested blocks, comments, history and multi-write
batches (split/merge and tree ops stay verb-side-ordered and non-atomic).

## Consequences

- Docs-only and additive; the registry gains the facet-contracts section and four nodes.
- The trust boundary gains no new *kind* of surface: routes under the route rule, targets under the
  path rule, closed enums under the whitelist discipline, user text reaching the DOM only as control
  values or text nodes. Two sharp edges are pinned: run text is never markup, and shorthand parsing
  is server-side only.
- Editing is commit-granular by design (blur/Enter/debounce round trips, not keystroke sync): the
  honest price of server-authoritative state with no client doc model.
- Registry permanence applies: these contracts can be superseded, not un-shipped.

## Channel reach

Presentation documents over any channel that renders the catalog; no host or MCP change.

## Residual risk

Pre-v0.4 clients render `heading` as an inert placeholder (point 1).

## References

ADR-0058, ADR-0059, ADR-0067, ADR-0069, ADR-0073, ADR-0076, ADR-0103; `../presentation-verbs.md`.
