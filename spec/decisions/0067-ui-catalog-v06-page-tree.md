---
status: accepted
summary: >-
  UI catalog v0.6 adds a pageTree node with a treeItem shape for the workspace sidebar, with
  client-local disclosure, a normative depth cap of 16 that flattens rather than drops, and tree
  forms of the move, remove and compose facets that commit {target, parent, after} tokens.
---
# ADR-0067 — UI catalog v0.6: the workspace page tree (`pageTree` + `treeItem`)

Normative rules live in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md);
this record keeps the design choices.

## Context

The catalog through v0.5 gives the generic client documents ([ADR-0063]) and databases
([ADR-0065]), each crossing the trust boundary as a catalog document over ordinary verb
invocation. Composing them into **workspaces**, user-created containers where pages and tables nest
under a persistent **sidebar page tree**, leaves one vocabulary gap: the tree. Its data lives in
engine objects (per-node parent refs, per-parent order lists), and a generic client must not walk
engine objects, so the tree must cross the trust boundary **as a catalog document**, rendered by
the same renderer, validator gates and subscribe/poll loop as every other surface. Reordering or
re-parenting needs a **catalog-honest commit contract**: v0.4's block `move` commits
`{target, dir}`, one-dimensional and sibling-order-only, and cannot express "make X a child of Y,
positioned after Z."

Breadcrumbs, title search, favorites, recents and the template picker need **no vocabulary**: they
are client shell chrome or client-side derivations over the delivered tree. The batch is the usual
shape ([ADR-0058]): one additive, docs-only batch, zero-exerciser items cut.

One contested point was decided:

1. **D-1: mint `pageTree`/`treeItem`, not nested-`list` composition.** A nested tree is expressible
   today (`list.items` is `node[]`), but the composed form gives no collapse contract, no
   active-trail derivation, no kind icons and, decisively, **no move contract**; teaching a renderer
   to treat "sidebar lists" specially would fork `list`'s meaning by placement. The nested-list form
   survives as the **degradation story**: a verb MAY emit the same structure as nested `list`s of
   `link`s for pre-v0.6 clients, losing collapse, icons and move but staying navigable. (Catalog
   versions are sequential per batch, so the next batch is v0.7.)

## Decision

**1. One new node `pageTree` and one inline shape `treeItem`.** `pageTree` is a navigable,
nestable tree of links: `items` (`treeItem[]`, required; an empty or invalid `items` renders an
inert placeholder) plus the `move`, `remove` and `compose` facets (point 3). **Disclosure state is
client-local and never round-tripped**: expanding or collapsing MUST NOT issue a request. A client
MAY derive an active trail from its own route. `treeItem` is `{id*, label*, view*, target?, kind?,
children?}`:

- `id`: an opaque, never-displayed token naming the item in move commits (the `compose`
  `types[].type` posture); it never reaches a class name, attribute or markup. An item without a
  valid `id` still renders and navigates but cannot be a move destination or preceding sibling.
- `label`: visible text (the `link.label` posture on failure: inert, empty, `children` still render).
- `view`: a verb route under the full route rule; invalid renders the item **label-only inert**, and
  its `children` still render, so an invalid item never censors its subtree.
- `target`: an object path under the path rule, the item's **move-commit target**, sent verbatim and
  never fetched. No valid `target` means no move affordance.
- `kind` (`page` | `table`, fallback `page`): a presentation hint, never a validation contract.
- `children`: `treeItem[]`, recursively.

**2. The depth cap is normative, and degradation never censors a subtree.** The client renders to a
**maximum depth of 16**; items nested beyond the cap are **flattened at the cap's level in document
order** and MUST NOT be dropped; a client MUST NOT recurse unboundedly. A cyclic or absurdly deep
document degrades to a bounded render, never a hang or a lost item.

**3. Facets reused on-label with tree semantics** (the `dataGrid.addColumn` precedent). Each takes
the existing member shape under the same validation (route rule on `verb`, path rule on `target`;
a missing or invalid member means the facet is ignored). The facet's own `target` names the tree's
root object and does not travel in commits. Menu/keyboard operation is required; drag is optional
polish and MUST commit through the same contract.

- **`move`** commits **`{target, parent, after}`**: `target` is the moved item's own `target`;
  `parent` is the destination item's `id` or `""` (the client-authored root token); `after` is the
  preceding sibling's `id`, omitted for tail, or `""` (the head token, symmetric with the root
  token) for the **first position**. `dir` is never sent. `parent`/`after` come only from items'
  own consumed `id`s or the fixed `""` tokens; the client never synthesizes identities. Structural
  and non-optimistic: pending, await the re-invoked view, silent `ok`, `err` on failure. Impossible
  moves (a cycle, the depth cap) are the server's to reject.
- **`remove`** (tree form) puts a delete affordance on every item with its own valid `target` and
  `POST`s `{target}` of the **removed item**. It is structural **un-listing**, never an
  object-lifecycle delete: whether the underlying object persists (e.g. un-listed restorably, with
  children re-homed) is application semantics delivered by the re-invoked view. Raw HTTP `DELETE`
  on the item's object was rejected: it is the object-**data** lifecycle operation, `delete`-right
  gated and destructive, reserved for a trash/hard-delete feature; structural graph mutation stays
  verb-mediated. Registered because every other move-capable carrier registers the pair.
- **`compose`** (tree form, the third on-label use after `page.compose` and `dataGrid.addColumn`)
  gives per-item add affordances on every item with a valid `id` plus one tree-level root
  affordance; selecting a `types[]` entry `POST`s **`{type, parent, after}`** with the tree-move
  identity rules. This is why tree creation controls are not left to plain `form`/`action` nodes:
  root-level creation could be, but a per-item "add a page here" needs the tree's identity tokens,
  which only the facet carries.

**4. No discovery token, deliberately.** As in v0.4/v0.5, the tree is *client* capability and the
commit path is ordinary verb invocation. An old client renders `pageTree` as an inert placeholder;
a new client on an older document behaves byte-identically.

## Alternatives considered

- **Nested-`list` composition as the primary form** (D-1): kept as the degradation story.
- **The client walking engine objects**: breaks the generic-client invariant.
- **Search, favorites, recents and breadcrumb vocabulary**: shell chrome or client-side derivations
  over data the document already carries.
- **Round-tripped disclosure state**: per-client presentation; it would add commit traffic and a
  per-user state channel the catalog does not have.
- **Growing block `move`'s `dir` enum** (`in`/`out`): a one-dimensional direction cannot express an
  arbitrary re-parent with position; indent/outdent maps onto `{parent, after}` client-side.
- **A required drag contract**: menu/keyboard is the accessible baseline.

## Consequences

- Docs-only and additive; the registry gains `pageTree`, the inline `treeItem` shape and the tree
  forms of `move`, `remove` and `compose`. The route and path rules' enumerations gain the item's
  `view` and `target`.
- The trust boundary gains no new *kind* of surface: routes under the route rule, targets under the
  path rule, `id` as verbatim never-displayed data, `kind` a closed enum, labels as text. The one new
  hazard, recursion over untrusted structure, is pinned by the depth cap.
- Tree mutation is mostly vocabulary-free: only controls that need the tree's identity tokens
  (move, remove, compose placement) entered the registry; template and favorites controls ride
  existing `form`/`action` nodes.
- Registry permanence applies.

## Channel reach

Presentation documents on any channel that renders the catalog.

## Residual risk

Deep or cyclic documents are bounded by the depth cap; correctness of moves is the server's.

## References

ADR-0058, ADR-0059, ADR-0063, ADR-0065, ADR-0069.

[ADR-0058]: 0058-ui-catalog-v0.2.md
[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
