# ADR-0086 — UI catalog v0.11: the registry-wide node identity rule (optional `id`)

- Status: accepted
- Date: 2026-08-08

## Context

A catalog client that re-invokes a view — on a `refresh` tick, a `subscribe` invalidation, or an
[ADR-0083](0083-targeted-live-view-invalidation.md) read-set hit — receives a whole new document
and must decide how much of the rendered surface to rebuild. Rebuilding everything is always
correct, but it is also the mechanism by which one user's live update destroys another user's
in-progress interaction: a caret, a focused field, scroll position, an open disclosure. Scoping
the repaint to what changed requires matching a node in the new document against "the same" node
in the previously rendered one — and the catalog has no vocabulary for that. This is the
HTML-element-id / virtual-DOM-key family of concern, and it is generic to any client doing
incremental re-render of a polled or SSE-refreshed document, not a quirk of one consumer.

The registering consumer (`cognitivegears/tabularasa`, its M16 concurrent-editing milestone) hit
it concretely: its block-scoped repaint machinery keys on a per-entry identity on the page's
block list, and no block-emitting node may legally carry one — the only `id`s in the registry
live on the `treeItem` and `relationChoice` **embedded shapes**, where they are *required commit
inputs* (move/compose destinations, relation commit tokens), a different concept entirely.

The client-side alternative — deriving identity from each node's facet `target` fields — was
evaluated and is the runner-up, not the strawman. It works wherever a node carries a facet, which
is nearly everything a user edits. It fails exactly on the nodes that **have no facet target**: a
code cell's toolbar and output nodes, an embed picker's action fan-out, an image block's upload
fallback. Those degrade to sticky/positional synthetic keys — positional matching in disguise,
which under a same-length reorder can leave a busy element showing another node's stale content
beside its fresh copy. And it bakes in a silent-degradation class: any future node kind emitted
without a facet quietly loses targeted repaint, invisibly. The fan-out cases are also the
conceptual demonstration: a toolbar or an output node has an *identity* but no *address*, so
render identity is not addressing and needs its own field.

Two standing registry properties make the additive fix safe by construction: the Unknown-field
rule ("Unrecognized fields on a known node type are ignored") means every currently conforming
client already tolerates the new field, and the additive-only policy names "new optional fields"
as a sanctioned evolution path.

## Decision

**A v0.11 batch minting one registry-wide rule and no node types.** The "Registry-wide client
obligations" section gains the **Identity rule (Since v0.11)**, placed between the Unknown-field
rule and the Text rule:

> Any node MAY carry an optional `id`: a **string** chosen by the emitting verb, opaque to the
> client. It is a *rendering-stability key*: a client MAY use it solely to decide whether a node
> in one document is "the same" node as one in a previously rendered document of the same view —
> e.g. to scope a repaint to changed nodes, or to preserve focus and transient UI state across a
> refresh of unchanged content. Within one `node`[] collection, values SHOULD be pairwise
> distinct; a client MUST tolerate duplicate, missing, or non-string values (a non-string is
> treated as absent) by falling back to re-rendering the collection wholesale. The value is data,
> never displayed: it MUST NOT reach a class name, attribute, or markup, MUST NOT be used to
> build a selector, and MUST NOT be used to construct or influence any route, path, fetch, or
> invocation. It MUST NOT change *what* renders — only whether unchanged content is re-rendered.
> This field is unrelated to `treeItem.id` and `relationChoice.id`, which are required commit
> inputs on embedded shapes, not node fields, and are unchanged by this rule.

**Why a version mint and not a dated amendment.** [ADR-0078](0078-viewembed-chrome-none.md)
recorded the amendment shape for a new optional field *on one node* ("no version bump, since no
node type or embedded shape is minted"). This rule is not that shape: it changes the admissible
field set of **every** node in the registry at once — registry-wide vocabulary, the
[ADR-0075](0075-ui-catalog-v09-toolbar-menu.md) mints-vocabulary reasoning, and the
[ADR-0070](0070-ui-catalog-v08-pager.md) precedent that a version bump does not require a new
node type (v0.8 minted embedded shapes and fields with the node count unchanged). A version also
gives clients and the conformance reference a nameable capability tier ("a pre-v0.11 client"),
exactly as the registry's other registry-wide rules carry Since tags (the External-link rule,
Since v0.5 / generalized v0.10).

**Deliberate scope:**

- **Embedded shapes are excluded.** `treeItem`, `relationChoice`, `gridColumn`/`gridRow`/
  `gridCell`, `boardCard`, `calendarItem`, `pagerNav`/`pager`, `cardMove` are not nodes; their
  existing `id`s keep their commit-input semantics untouched. The unrelatedness sentence is in
  the rule text itself because the name collision is otherwise a standing misreading hazard.
- **No node-table change.** No node is minted (count stays 37); the rule carries its own Since,
  the External-link-rule posture.
- **No discovery token.** This is client capability over ordinary rendering — nothing
  server-side to negotiate (the unchanged v0.10 posture). A verb emits `id` unconditionally; a
  client that does not consume it ignores it under the Unknown-field rule.
- **No new field kinds, no grammar.** The value is an opaque string matched by equality only;
  it is never grammar-validated, because it never participates in a route, path, or fetch.

**Duplicate tolerance is the hostile-emitter ceiling.** A malicious or buggy verb choosing
adversarial `id`s (duplicates, churning values, colliding values smuggled through passthrough
content) can at worst force the wholesale re-render fallback or cause redundant repaints of
identical content — the pre-v0.11 behavior. It can never *hide* a change (identity only gates
re-rendering of content the client has verified unchanged), and the value can never reach the
DOM, a selector, or the network under the rule's MUST NOTs.

*Rejected alternatives:* client-side identity derivation from facet `target`s (the runner-up
above — fails on address-less fan-out nodes, positional matching in disguise there, and a silent
degradation class for future facetless kinds); positional matching with no ids (unguarded
busy-element content-swap hazard under same-length reorder); guaranteeing a facet on every node
so derivation always fires (`action`/`toolbar` model no facets, and a picker's hint text must not
carry a fake edit facet — unreachable without inventing vocabulary anyway); a per-node field
minted only on the kinds one consumer emits today (invites the node-38-lacks-id drift the
registry-wide statement forecloses).

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to rebuild or
  resync. Verified at merge time: the host touches `application/vnd.restact.ui+json` only as an
  opaque media-type constant (discovery advertisement; the ADR-0083 read-set header trigger),
  and no conformance fixture, spike script, or plugin reads any node's field set.
- **Backward-compatible on the wire by construction:** every conforming client already ignores
  the field (Unknown-field rule); every existing document is already valid v0.11 (the field is
  optional everywhere). Old-client degradation is the weakest possible — identical rendering,
  minus repaint scoping the old client never had.
- The trust boundary gains **no rendering crossing**: the value is data used as an opaque
  equality key and is barred from the DOM, selectors, and the network by the rule's MUST NOTs.
- The conformance reference (tabularasa) transcribes the rule into its `nodes.json`
  (`catalogVersion` 0.11), skill table, and validator per its spec-change process; its emitting
  verbs choose the actual `id` scheme, which is deliberately unconstrained here beyond
  string-ness and the SHOULD on distinctness.
- Registry permanence applies as always: the rule's wording was approved verbatim by the
  registering consumer's owner (2026-08-08) before being carried upstream.

[ADR-0070]: 0070-ui-catalog-v08-pager.md
[ADR-0075]: 0075-ui-catalog-v09-toolbar-menu.md
[ADR-0078]: 0078-viewembed-chrome-none.md
[ADR-0083]: 0083-targeted-live-view-invalidation.md
