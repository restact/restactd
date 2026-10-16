---
status: accepted
amends: [105]
summary: >-
  Catalog v0.20 adds `cell`, a runnable code cell as one node (source, `run`, `settings`, `status`, `output`), and the registry-wide authoring-material rule. `output` is a read-only surface, and `cell.settings` is the fifth control a `chrome: "readonly"` surface suppresses. The source always renders. No discovery token is added.
---
# ADR-0107 — UI catalog v0.20: `cell`, a runnable code cell as one node, and the authoring-material rule

## Context

The registering consumer has notebook pages. A runnable cell reaches its client as loose pieces:
- a `code` node carrying the source and its editor;
- a `toolbar` holding the Run `action`, a Live-mode `action` and a status `badge`;
- the output nodes, as siblings.

Only the emitting verb's id convention (`bid`, `bid/1`, `bid/2`) ties them together. A generic
client cannot tell a cell from a snippet, or a cell's Live switch from its Run button.

A view/edit presentation needs to drop a cell's editing controls in view mode, and nothing in the
catalog marks which parts of a document are for authoring. A flag (`authoring: true`) on `code`
would not do: a cell is told from a snippet by its **type**, not by a flag.

Run executes the cell's code with the authority of whoever activates it. Social engineering is the
residual risk on Run, and the source shown at the click site is the mitigation: the visible source
is the honest consent surface. So the source is not authoring material; only the editing controls
are. In a viewing presentation the source shows read-only and Run stays one click. Settings are a
generic `action` list, not a named Live slot. The output rule (no facet wired within `output`) is a
client MUST, and a viewing presentation MAY also decline to wire any facet.

## Decision

### D1 — The `cell` node (Since v0.20)

`cell` is a runnable code cell as one node: the code, the control that runs it, the state of its
last run, and what that run produced. Its fields are:
- `source` and `language`, rendered as `code.value` and `code.language` are;
- `edit`, governing `source` and seeded from it when `edit.value` is absent. With neither present,
  `edit` is ignored;
- `run`, one `action`;
- `settings`, `action` entries;
- `status`, `{label, tone?}`;
- `output`, nodes;
- `label`, the accessible name;
- `move`/`remove`, which act on the cell as one block.

The client never runs anything. A run belongs to the server: it is invoked through `run` like any
`action`, and its result arrives as `output` in a later document.

- **Rendering order is normative.** First the source with its language label. Then one control
  group holding `run`, the `settings` entries and `status`, in that order. Then `output`. Layout and
  styling are the client's choice.
- **Facets.** `cell` joins both carrier sets: it is edit-capable (its `edit` governs `source`) and
  block-capable. It is not a component carrier. The `edit` facet's `value` row names `cell.source`
  as the cell's seed.
- The `code` entry gains a non-normative pointer: code that runs is a `cell`, and `code` stays the
  display of code that does not run.

### D2 — The authoring-material rule (registry-wide, Since v0.20)

- A client MAY offer a **viewing presentation**: a way of rendering a document for using it rather
  than authoring it.
- In a viewing presentation it MAY omit the fields a node entry designates **authoring material**,
  and only those. It MAY also decline to wire any facet.
- A client that offers no viewing presentation renders authoring material like any other field.
- Omission is presentational only, never an authorization or confidentiality control. The omitted
  content is still in the document, and a server that must not disclose a field omits it.
- **`cell` designates `edit` and `settings`, and nothing else.** The source and its language label
  are content: they render in every presentation, read-only in a viewing presentation, wherever
  `run` is. This keeps the consent surface beside Run in every mode, by
  the standard rather than by one client's choice.
- [`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §4's conformance requirements gain the
  matching MAY bullet.

### D3 — `output` is a read-only surface

- A client MUST NOT wire any facet the Facet contracts section defines, under whatever field name,
  on any node at any depth within `output`.
- Everything else renders as on a `chrome: "readonly"` surface. Invoking nodes and navigation
  render unchanged. The collection controls (`gridColumn.sortToggle`, `gridColumn.menu`,
  `dataGrid.addRow`, `boardColumn.add`) and `cell.settings` render as though absent.
- The suppression stops at a nested surface: a `viewEmbed` within `output` renders its fetched
  document under that document's own rules.
- Why: `output` is what editor- or agent-authored code produced. A facet inside it chooses the verb
  and target that a viewer's commit goes to. A collection control inside it writes view config
  that the output itself names. An output is a snapshot of a run, so re-sorting it or adding rows
  to it from inside has no meaning a reader could rely on.
- A server-side strip of the block facets protects only that server's readers, so the rule belongs
  in the standard: it protects every notebook server's readers, for every facet family.
- **`cell.settings` on any readonly surface.** On a `chrome: "readonly"` surface (a `viewEmbed` with
  that chrome, or a `cell`'s own `output`), a `cell` renders its `settings` entries as though
  absent. It is the fifth control the read-only exception names, beside `gridColumn.sortToggle`,
  `gridColumn.menu`, `dataGrid.addRow` and `boardColumn.add` ([ADR-0105](0105-ui-catalog-v019-collection-controls.md)
  D4), for the same reason: the embedded verb cannot omit them, because it cannot tell it is being
  embedded. `cell.run` is unaffected: an invoking `action` is content and renders unchanged.
- This is an in-place amendment of a client obligation (precedents ADR-0074, ADR-0101 D4 and
  ADR-0105 D4); nothing on the wire differs.
- [`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §4's security model gains the matching
  bullet: the client never evaluates a cell's source, a cell runs only through `run`, and `output`
  wires no facet.

### D4 — Typed slots, and `status` by reference to `badge`

- **`cell.settings` joins the typed entry lists** (`action` only). A wrong-typed entry renders the
  inert unknown-type placeholder in its position, as in the four existing lists.
- **`cell.run` joins the single-node slots**. A value that is not an
  object whose `type` is exactly `"action"` is ignored. So is an `action` that its own contract
  renders inert. In either case no run control renders.
  - This disposition matches `sortToggle`/`addRow`, so the registry keeps one single-node
    disposition, not two.
- **A valid `run` keeps the whole `action` contract, including the `ok` notification on success.**
  The notification rule's single-node-slot deviation names its two v0.19 slots,
  `gridColumn.sortToggle` and `dataGrid.addRow`, and does not reach `cell.run`. Only the typed-entry
  disposition aligns with v0.19.
- **The `action` carrier sentence** names the `cell.run` slot and the `cell.settings` entries
  among the places where `emphasis` and `tone` travel with the node.
- **`status` is not a node.** Its `label` and `tone` follow the `badge` entry's `label` and `tone`
  rows by reference: `label` is text, and `tone` is a strict whitelist that is presentational only.
  The client never derives a status.

### D5 — A v0.20 mint, docs-only upstream

- **Why a version.** v0.20 mints one node type and one registry-wide rule. An author deciding
  whether to emit `cell` needs a name for the clients that predate it.
- **No discovery token.** A cell needs no server feature: it is client capability over ordinary
  rendering, the standing posture since v0.10. A `catalogVersion` discovery field remains deferred
  ([`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §7).
- **No WIT, OpenAPI, host code or js-runner change.** The node count goes **40 → 41**.

**Not changed:**
- the route rule, the path rule, the text rule and the external-link rule;
- the `code` node's contract (only a non-normative paragraph is added);
- the notification rule's text;
- the `chrome: "readonly"` paragraph, except that its exception gains `cell.settings` as a fifth suppressed slot (see D3);
- every existing default and fallback sentence.

**Deliberately not in v0.20:** syntax highlighting of `source`. The `code` entry keeps it outside the contract, and `cell` inherits that.

### D6 — The degradation is accepted, and the loose composition stays valid

A pre-v0.20 client renders the whole node as the inert unknown-type placeholder, so the source, run
control, status and output are all absent there. No field can soften that: such a client ignores
every field of the node, and [`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §4 forbids it to
skip an unknown node and reparent its children. That rules out a `fallback` child.

There is no catalog-version negotiation, so the server cannot choose a shape per client. An author
who must reach pre-v0.20 clients keeps emitting the composition this node replaces (a `code` node, a
`toolbar` of `action`s and a `badge`, and the output nodes as siblings), which remains valid
catalog.

## Registry text

The registry text lives in:
- [`spec/registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md):
  - the header's ADR list;
  - the typed-entry rule's appended `**Since v0.20**` sentence (D4);
  - the new **Authoring-material rule (Since v0.20)** bullet after the notification rule (D2);
  - `cell` in both Facet contracts carrier sets (D1);
  - the `edit` facet's `value` row (D1);
  - the Registered node types row;
  - the `code` entry's non-normative paragraph (D1);
  - the `action` entry's carrier sentence (D4);
  - the new **`cell`** entry after `sandboxIframe` (D1–D4, D6).
- [`spec/presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) §4: the conformance bullet (D2) and the
  security-model bullet (D3).
- [`spec/registries/fixtures/cell/`](https://github.com/stackumi/restact-specs/tree/main/registries/fixtures/cell/): a non-normative corpus and its
  format. Its 21 cases cover rendering order, the typed slots, the read-only output, including the
  collection controls, and the viewing presentation's omission set.

## Alternatives rejected

- **An `authoring: true` flag on `code`.** Snippet and cell would stay one type, told apart by a flag.
- **Extending `code` with `run`/`status`/`output` fields.** An older client would show the source
  but still lose Run and output. It redefines a display node as an executable one, and a cell is
  again told from a snippet by which fields are present: the flag in disguise.
- **A `cell` container of ordinary child nodes, with roles by position.** It degrades identically,
  because an unknown container cannot be reparented. Positional roles are the `bid/1` id-convention
  problem again.
- **The server omitting the source when the client sends a mode input.** It invents protocol,
  refetches on every toggle, and puts a presentation decision in untrusted code.
- **A `fallback` child.** An older client never reads it (D6).
- **Leaving output facets to the server.** Any other notebook server would reopen the hole, so the
  rule belongs in the standard.
- **The source as authoring material, revealed before running.** Displaying the code is the point,
  and hiding it removes the consent surface.
- **A named `live: action` slot.** It writes one application's evaluation-mode concept into the
  standard, and every further setting would need its own amendment.
- **Keeping the placeholder for a wrong-typed `run`**. It is defensible: `run` has a position inside the control group, and a placeholder
  is a visible authoring signal. It lost because it costs a second single-node disposition in the
  registry, and a second path in every client, for a debugging signal only.
- **Keeping the collection controls live in `output`.** That would need a client to track a second
  suppression flag beside its read-only one. It also leaves untrusted output able to drive
  view-config writes.

## Consequences

- **Docs-only upstream.** There is no WIT, OpenAPI, host code or js-runner change, and no discovery
  token. The node count goes 40 → 41.
- **Additive.** A pre-v0.20 client shows one inert placeholder where a cell would be, and the
  composition `cell` replaces stays valid catalog (D6).
- **A new registry-wide rule.** The authoring-material rule is the first time the registry marks
  fields that a presentation may omit. Only `cell` designates any in this version, so designating
  fields on another node needs a later version.
- **Clients take on:**
  - one new node and its rendering order;
  - one more single-node slot (`cell.run`) and one more typed entry list (`cell.settings`);
  - a read-only surface (`output`) that reuses the `chrome: "readonly"` suppression, collection
    controls included;
  - optionally, a viewing presentation that omits `edit` and `settings`.
- **Authors take on:**
  - emitting one `cell` instead of the four-piece composition, where every client is v0.20 or
    later;
  - putting display-only code in `code` or in a `text.markdown` fence.
- **The consent surface is standard.** No conforming client may drop a cell's source in any
  presentation. A reader who activates Run sees the code they are running.
