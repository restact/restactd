# ADR-0067 — UI catalog v0.6: the workspace page tree (`pageTree` + `treeItem`)

- Status: accepted
- Date: 2026-07-22
- Amended 2026-07-22: `after: ""` (empty string) registered as the head sentinel — a move to the
  **first position** among the destination's children, symmetric with the `parent: ""` root token
  (same-day clarification from the driving consumer's M10 work; the original text had no
  head-of-list encoding).
- Amended 2026-07-23: `pageTree` gains an optional `remove` facet — the **tree form** of the
  registered `remove` contract, closing the v0.6 asymmetry that shipped tree `move` without tree
  `remove` (every other move-capable carrier registers the pair). Same `{verb, target}` member
  shape and validation rules; with the facet consumed, a per-item delete affordance
  (menu/keyboard) on every item bearing its own valid `target`; activation `POST`s `{target}`
  where `target` is the **removed item's** own — the facet's `target` names the tree's root
  object and does not travel in commits, exactly as tree move. Structural, non-optimistic,
  silent-`ok`; rejects are server truth. Removal is **structural un-listing** from the tree,
  never an object-lifecycle delete — whether the underlying object persists (the driving
  consumer un-lists restorably and re-homes children) is application semantics, delivered by
  the re-invoked view. Raw HTTP `DELETE` on the item's object was considered and rejected: that
  is the protocol's object-**data** lifecycle operation — `delete`-right gated and destructive —
  reserved for a future trash/hard-delete feature; structural graph mutations stay
  verb-mediated. (Driven by the consumer's M10 tree-removal journey; approved by Chris
  2026-07-23.)
- Amended 2026-07-23 (second amendment of the day): `pageTree` gains an optional `compose`
  facet — the **tree form** of the registered `compose` contract, its third on-label use after
  `page.compose` and `dataGrid.addColumn`. Same `{verb, types}` member shape and validation
  rules; with the facet consumed, per-item add affordances (menu/keyboard, the tree-facet
  posture) on every item bearing its own valid `id`, plus one tree-level root affordance;
  selecting a `types[]` entry `POST`s **`{type, parent, after}`** with `parent`/`after` per the
  tree-move identity rules — items' own already-consumed `id`s or the fixed `""` root/head
  tokens, `after` omitted for tail, never synthesized. This narrows the original Context/
  Consequences claim that tree-*creation* controls ride plain `form`/`action` nodes: root-level
  creation still can, but the driving consumer's per-item "add a page/table **here**" affordance
  has no whole-control expression — placement needs the tree's identity tokens, which only the
  facet contract carries. (Driven by the consumer's M10 UI-refinement round; approved by Chris
  2026-07-23.)

## Context

The catalog through v0.5 gives the generic client documents ([ADR-0063]'s block editing) and
databases ([ADR-0065]'s editable grid), each crossing the trust boundary as a catalog document
over ordinary verb invocation. The driving consumer (`cognitivegears/tabularasa`, its **M10
"Workspace shell"** milestone; plan `docs/plans/m10-workspace-shell.md` Part 2 in that repo,
decided and approved by the consumer's owner, Chris, on 2026-07-22) now composes those two
engines into **workspaces**: user-created containers where pages and tables nest arbitrarily
under a persistent **sidebar page tree** — the Notion-shaped navigation surface.

The tree is the milestone's one genuine vocabulary gap. Its data lives in engine objects
(per-node parent refs, per-parent order lists), and the consumer's generic-client invariant
forbids the client walking engine objects — the tree must cross the trust boundary **as a
catalog document**, rendered by the same generic renderer, validator gates, and subscribe/poll
loop as every other surface. And reordering or re-parenting a node from that tree needs a
**catalog-honest commit contract**: v0.4's block `move` commits `{target, dir}` —
one-dimensional, sibling-order-only — and cannot express "make X a child of Y, positioned after
Z."

Everything else on the milestone's shell surface needs **no vocabulary at all**: breadcrumbs,
title search, favorites, recents, the template picker, and every tree-*mutation* control ride
client shell chrome and existing `form`/`action` nodes (title search in particular is a
client-side filter over the delivered tree — the document already carries every title live). The
batch stays honestly minimal, the same shape as every catalog batch since v0.2 ([ADR-0058]): one
additive batch, co-designed with the exercising application, zero-exerciser items cut,
**docs-only** — the commit path is ordinary verb invocation, already universal, so no host code,
no WIT, no OpenAPI, and no js-runner change, and therefore nothing to rebuild or resync (as
[ADR-0059]/[ADR-0063]/[ADR-0065], unlike [ADR-0061]'s runner resync).

One contested point was ruled by the consumer's owner (Chris) on 2026-07-22 before this change
was carried upstream:

1. **D-1 — mint `pageTree`/`treeItem`, not nested-`list` composition.** A nested tree is
   expressible today (`list.items` is `node[]`, and lists nest), but the composed form gives no
   collapse contract, no active-trail derivation, no kind icons, and — decisive — **no move
   contract**: tree reorder/re-parent would have no catalog-honest commit path, and teaching a
   renderer to treat "sidebar lists" specially would fork `list`'s meaning by placement. Cost of
   minting: one node plus one inline embedded shape (registry 30 → 31), and the consumer's
   forecast "v0.6 = its M11 batch" renumbers to v0.7 (catalog versions are sequential per batch —
   the forecast was not an allocation). The nested-list form survives as the **degradation
   story**: a verb MAY emit the same structure as nested `list`s of `link`s for pre-v0.6 clients,
   losing collapse, kind icons, and move, but staying navigable.

## Decision

**1. Registry ([`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md)): one new
node `pageTree` and one inline embedded shape `treeItem` — Since v0.6, additive-only as always.**

**`pageTree`** (new node) — a navigable, nestable tree of links, the workspace-sidebar surface
(distinct from `list`, which stays a flat generic container with no disclosure, trail, or move
semantics):

- `items` — `treeItem[]` (**required**): the top-level items, in order. Non-object entries are
  dropped individually; a missing, non-array, or empty-after-dropping `items` renders the whole
  node as an **inert placeholder** (the standing unknown/degraded rule).
- `move` — the `move` facet member shape `{verb, target}` (see decision 3): the tree's
  reorder/re-parent commit contract. Missing or invalid → the tree renders navigable but
  immutable.

The client renders a collapsible tree. **Disclosure state is client-local and never
round-tripped**: expanding/collapsing MUST NOT issue any request, and no field carries or commits
disclosure state (initial state and persistence are client choice, non-normative). Each item
navigates exactly like a `link` node; a client MAY derive an active-trail affordance (the current
item and its ancestors) from its own current route (non-normative presentation).

**`treeItem`** (embedded shape, described inline in the `pageTree` entry as the registry
describes `form.fields[]` and the v0.5 grid shapes — not a `type`-bearing node; it does not enter
the node-types table) — `{id*, label*, view*, target?, kind?, children?}`:

- `id` (string, **required**): the item's identity within the tree's move contract — an
  application-defined **opaque token**, consumed iff a non-empty string. It is data, never
  displayed: it is sent verbatim as the `parent`/`after` value of tree-move commits and MUST
  never reach a class name, attribute, or markup (the `compose` `types[].type` posture). An item
  without a valid `id` still renders and navigates but cannot be named as a move destination or
  preceding sibling.
- `label` (string, **required**): the item's visible text, as text (text rule). Missing,
  non-string, or empty after stringification → the item renders inert with an empty label (the
  `link.label` posture — the client MUST NOT substitute the route text); its `children` still
  render.
- `view` (string, **required**): a verb route under the **full route rule**, validated before
  any handler is wired. Valid → the item is an activation target exactly like a `link` node
  (pointer **and** keyboard). Missing or invalid → the item renders **label-only inert** (its
  label as text, no navigation, no move affordance) — and its `children` still render: an
  invalid item never censors its subtree (the standing drop-individually rule).
- `target` (string, optional): an object path under the **path rule**; invalid → treated as
  absent. When present it is the item's **move-commit target** — the value the tree-move
  commit's `target` member carries, sent verbatim and never fetched (the standing facet-target
  posture). An item without a valid `target` receives no move affordance; it still renders,
  navigates, and may be referenced as a `parent`/`after` destination by `id`.
- `kind` (enum `page` | `table`, fallback `page`): a **presentation hint** (icon/affordance
  selection), **never a validation contract** (the advisory-validation rule). Strict whitelist;
  the raw value never reaches a class name or attribute (text rule).
- `children` (`treeItem[]`, optional): child items, recursively; non-array → no children.

**2. The depth cap is normative, and degradation never censors a subtree.** The client renders
nesting to a **maximum depth of 16** (matching the consumer engine's own cap); items nested
beyond the cap still render — **flattened at the cap's level, in document order** — and MUST NOT
be dropped; a client MUST NOT recurse unboundedly. A cyclic or absurdly deep document therefore
degrades to a bounded render, never a hang or a lost item. Per-item failure is individual
(label-only inert, children rendered), per the standing drop-individually rule.

**3. The `move` facet reused on-label with tree re-parent/reorder semantics.** `pageTree.move`
carries the existing `move`/`remove` member shape `{verb, target}` under the same validation
rules (route rule on `verb`, path rule on `target`, before any affordance is wired; missing or
invalid required member → facet ignored). What changes is the commit form — this is the
catalog's second **on-label** facet reuse, the `dataGrid.addColumn` precedent applied to `move`:

- With the facet consumed, the client offers per-item reorder/re-parent affordances — operable
  by **menu/keyboard (required)**; drag is optional polish that MUST commit through this same
  contract or not at all (the block-move posture) — on every item bearing its own valid
  `target`.
- A commit `POST`s to `verb` with **`{target, parent, after}`** (`after` omitted for tail):
  `target` is the **moved item's** own `target` (never the facet's — the facet's `target` names
  the tree's root object and does not travel in tree-move commits); `parent` is the destination
  item's `id`, or the **empty string `""`** — the client-authored root token — for a move to top
  level; `after` is the preceding sibling's `id`, or the **empty string `""`** — the
  client-authored head token, symmetric with `parent`'s root token — for a move to the **first
  position** among the destination's children. **`dir` is never sent.**
- `parent`/`after` values are taken **only** from items' own already-consumed `id`s or the fixed
  `""` root/head tokens — the client never synthesizes identities (the `compose` `after` posture).
- Structural and non-optimistic, exactly as block move: pending + await the re-invoked view;
  silent `ok`; `err` on failure. Impossible moves (a cycle, the depth cap) are the server's to
  reject — order and placement are server truth.

**4. No discovery token, deliberately.** As in v0.4/v0.5: the tree describes *client*
capability; the commit path is ordinary verb invocation, available on every conformant server.
There is no optional server feature to gate on — gating would invert the established pattern
(`upload`/`binary-values`, `page.subscribe`/`event-subscriptions`). Old client + v0.6 document =
the `pageTree` node renders as an inert placeholder (unknown type) — additive growth by
construction; new client + older document = byte-identical behavior.

*Rejected alternatives:*

- **Nested-`list` composition as the primary form** (D-1) — no collapse/active-trail/move
  contract, and special-casing sidebar lists would fork `list`'s meaning by placement; kept as
  the degradation story instead.
- **The client walking engine objects to build the tree** — breaks the driving consumer's
  generic-client invariant (engine content is verb territory and must cross as a catalog
  document); rejected in the consumer's plan before this batch was drafted.
- **Search / favorites / recents / breadcrumb vocabulary** — zero-exerciser items: all are shell
  chrome or client-side derivations over the delivered tree document (search is a title filter
  over data the doc already carries; breadcrumbs derive from walking the tree to the active
  item). The batch ships only what has no other honest expression.
- **Round-tripped disclosure state** (a server-held expanded/collapsed field) — disclosure is
  per-client presentation; round-tripping it would add commit traffic and a per-user state
  channel the catalog does not have. Client-local, non-normative.
- **Growing block `move`'s `dir` enum instead** (e.g. `"in"`/`"out"` indent/outdent) — a
  one-dimensional direction cannot express an arbitrary re-parent-with-position in one commit;
  indent/outdent UX maps onto `{parent, after}` client-side, so the general form subsumes it.
- **A required drag contract** — drag is optional polish; menu/keyboard is the required,
  accessible baseline, and any drag implementation commits through the same contract (the
  standing block-move rule).

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync (as [ADR-0059]/[ADR-0063]/[ADR-0065]). The registry grows **30 → 31 nodes**
  (`pageTree`), plus one inline embedded shape (`treeItem`); the route rule's enumeration gains
  the tree item's `view`, the path rule's gains the tree item's `target`, and the
  facet-contracts section gains the tree form of `move`.
- **The trust boundary gains no new *kind* of surface.** Every crossing is already-patterned:
  item routes under the route rule, targets under the path rule, `id` as verbatim,
  never-displayed commit data (the `compose.types[].type` posture), `kind` a closed client-fixed
  enum under the text rule's whitelist discipline, and labels as text nodes. The one new hazard
  class — recursion over untrusted structure — is pinned by the normative depth cap:
  flatten-at-cap, never unbounded, never dropped.
- **Tree mutation adds no vocabulary.** Create-page/create-table/remove/template controls ride
  existing `form`/`action` nodes; only the reorder/re-parent commit — which has no whole-control
  expression — entered the registry.
- **The conformance reference implementation owes an implementation.** The tabularasa client
  transcribes v0.6 into its `nodes.json` (bumping `source.rev`), implements the `pageTree`
  renderer and tree interaction (collapse, active trail, keyboard/menu move, depth cap), and
  records the workspace-shell architecture in its own ADR (its M10 ADR), after this merges, per
  its spec-change process.
- Registry permanence applies as always: these contracts cannot be un-shipped, only superseded —
  the reason the contested point was ruled before this change was carried upstream.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0059]: 0059-ui-catalog-v0.3-subscribe.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
