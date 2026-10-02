# ADR-0107 — UI catalog v0.20: `cell`, a runnable code cell as one node, and the authoring-material rule

- Status: proposed (amended 2026-10-02: see "Amendment 2026-10-02")
- Date: 2026-10-02

## Context

The registering consumer (stackumi, `stackumi/stackumi`, formerly `cognitivegears/tabularasa`) has
notebook pages. A runnable cell reaches its client as four loose pieces:
- a `code` node carrying the source and its editor;
- a `toolbar` holding the Run `action`, a Live-mode `action` and a status `badge`;
- the output nodes, as siblings.

Only the emitting verb's id convention (`bid`, `bid/1`, `bid/2`) ties them together. A generic
client cannot tell a cell from a snippet, or a cell's Live switch from its Run button.

The consumer then added a view/edit presentation to its pages. In view mode it wanted to drop a
cell's editing controls, and nothing in the catalog marks which parts of a document are for
authoring. A flag (`authoring: true`) was drafted and Chris rejected it on 2026-09-23: a cell is
told from a snippet by its **type**, not by a flag on `code`.

Run executes the cell's code with the authority of whoever activates it. The consumer's notebook
decision record (its own ADR-0020, concern C3) names social engineering as the residual risk on Run
and the source shown at the click site as the mitigation: "the visible source is the honest consent
surface".

Chris ruled on the drafts on 2026-09-23:
- **The source is not authoring material.** "Displaying the code is the point (Jupyter notebook
  style)." Only the editing controls are authoring material, so in a viewing presentation the source
  shows read-only and Run stays one click. An earlier draft that hid the source and revealed it
  before running was withdrawn.
- Settings are a generic `action` list, not a named Live slot.
- The output rule (no facet wired within `output`) is a client MUST.
- A viewing presentation MAY also decline to wire any facet.

He approved the wording on the same day. It was drafted against catalog v0.18 (`9f0f8ee`) as
**v0.19 / ADR-0105**.

**The v0.19 collision.** On 2026-09-26/28 this repository merged catalog v0.19, *collection
controls* (ADR-0105, PR #151), before the cell text was filed. That took the version and the ADR
number. It also changed three pieces of text the approved wording builds on:
- the typed-entry rule gained a clause for **single-node slots** (`gridColumn.sortToggle`,
  `dataGrid.addRow`), whose wrong-typed value is **ignored**. The approved `run` row instead
  rendered a wrong-typed value as the unknown-type placeholder;
- a `chrome: "readonly"` surface now also drops four collection controls. The approved `output`
  row said only that invoking nodes and navigation render unchanged "as in a `chrome: "readonly"`
  embed", and since v0.19 that analogy says two different things;
- the `action` entry's carrier sentence gained the two slots.

Chris ruled on 2026-10-02:
- **(1)** renumber to **v0.20** and the next free ADR number, re-anchor the edits to the
  post-v0.19 text, and add `cell.run`/`cell.settings` to the `action` carrier sentence. This is
  mechanical: nothing changes in meaning;
- **(2)** `cell.run` aligns with v0.19's single-node slots. A non-`action` or inert value is
  **ignored**, so no run control renders. A valid `run` keeps the full `action` contract,
  including the `ok` notification;
- **(3)** `output` renders as a `chrome: "readonly"` surface does, **including** the v0.19
  collection-control exception;
- **(4)** no change to how `cell.settings` renders inside a `chrome: "readonly"` embed (D5).

The text filed here is the approved text with exactly those changes.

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
  `run` is (Chris's 2026-09-23 ruling). This keeps the consent surface beside Run in every mode, by
  the standard rather than by one client's choice.
- [`presentation-verbs.md`](../presentation-verbs.md) §4's conformance requirements gain the
  matching MAY bullet.

### D3 — `output` is a read-only surface

- A client MUST NOT wire any facet the Facet contracts section defines, under whatever field name,
  on any node at any depth within `output`.
- Everything else renders as on a `chrome: "readonly"` surface. Invoking nodes and navigation
  render unchanged. The collection controls (`gridColumn.sortToggle`, `gridColumn.menu`,
  `dataGrid.addRow`, `boardColumn.add`) render as though absent (Chris's 2026-10-02 ruling 3).
- The suppression stops at a nested surface: a `viewEmbed` within `output` renders its fetched
  document under that document's own rules.
- Why: `output` is what editor- or agent-authored code produced. A facet inside it chooses the verb
  and target that a viewer's commit goes to. A collection control inside it writes view config
  that the output itself names. An output is a snapshot of a run, so re-sorting it or adding rows
  to it from inside has no meaning a reader could rely on.
- Before this, only the consumer's server guarded output, by stripping the block facets (`edit`,
  `move`, `remove`) on its own side. The rule now protects every notebook server's readers, for
  every facet family, and the consumer keeps its server-side gate as a second layer.
- [`presentation-verbs.md`](../presentation-verbs.md) §4's security model gains the matching
  bullet: the client never evaluates a cell's source, a cell runs only through `run`, and `output`
  wires no facet.

### D4 — Typed slots, and `status` by reference to `badge`

- **`cell.settings` joins the typed entry lists** (`action` only). A wrong-typed entry renders the
  inert unknown-type placeholder in its position, as in the four existing lists.
- **`cell.run` joins the single-node slots** (Chris's 2026-10-02 ruling 2). A value that is not an
  object whose `type` is exactly `"action"` is ignored. So is an `action` that its own contract
  renders inert. In either case no run control renders.
  - This disposition matches `sortToggle`/`addRow`, so the registry keeps one single-node
    disposition, not two.
- **A valid `run` keeps the whole `action` contract, including the `ok` notification on success**
  (ruling 2). The notification rule's single-node-slot deviation names its two v0.19 slots,
  `gridColumn.sortToggle` and `dataGrid.addRow`, and does not reach `cell.run`. Only the typed-entry
  disposition aligns with v0.19.
- **The `action` carrier sentence** names the `cell.run` slot and the `cell.settings` entries
  among the places where `emphasis` and `tone` travel with the node (ruling 1).
- **`status` is not a node.** Its `label` and `tone` follow the `badge` entry's `label` and `tone`
  rows by reference: `label` is text, and `tone` is a strict whitelist that is presentational only.
  The client never derives a status.

### D5 — A v0.20 mint, docs-only upstream

- **Why a version.** v0.20 mints one node type and one registry-wide rule. An author deciding
  whether to emit `cell` needs a name for the clients that predate it.
- **No discovery token.** A cell needs no server feature: it is client capability over ordinary
  rendering, the standing posture since v0.10. A `catalogVersion` discovery field remains deferred
  ([`presentation-verbs.md`](../presentation-verbs.md) §7).
- **No WIT, OpenAPI, host code or js-runner change.** The node count goes **40 → 41**.

**Not changed:**
- the route rule, the path rule, the text rule and the external-link rule;
- the `code` node's contract (only a non-normative paragraph is added);
- the notification rule's text;
- the `chrome: "readonly"` paragraph and its four-slot exception;
- every existing default and fallback sentence.

**Deliberately not in v0.20** (each is a candidate for a later version, and none is ruled):
- **suppressing `cell.settings` inside a `chrome: "readonly"` embed** (ruling 4). `settings` are
  `action` entries, so a read-only embed of a page that holds a cell still shows them. v0.19's
  reasoning ("the embedded verb cannot omit them") fits them as well, but widening the exception
  would be new standard text;
- syntax highlighting of `source`. The `code` entry keeps it outside the contract, and `cell`
  inherits that.

### D6 — The degradation is accepted, and the loose composition stays valid

A pre-v0.20 client renders the whole node as the inert unknown-type placeholder, so the source, run
control, status and output are all absent there. No field can soften that: such a client ignores
every field of the node, and [`presentation-verbs.md`](../presentation-verbs.md) §4 forbids it to
skip an unknown node and reparent its children. That rules out a `fallback` child.

There is no catalog-version negotiation, so the server cannot choose a shape per client. An author
who must reach pre-v0.20 clients keeps emitting the composition this node replaces (a `code` node, a
`toolbar` of `action`s and a `badge`, and the output nodes as siblings), which remains valid
catalog. The registering consumer ships client and server in lockstep, so for it the degradation
carries no weight.

## Registry text

The exact text lands in the same change as this ADR:
- [`spec/registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md):
  - the header's ADR list;
  - the typed-entry rule's appended `**Since v0.20**` sentence (D4);
  - the new **Authoring-material rule (Since v0.20)** bullet after the notification rule (D2);
  - `cell` in both Facet contracts carrier sets (D1);
  - the `edit` facet's `value` row (D1);
  - the Registered node types row;
  - the `code` entry's non-normative paragraph (D1);
  - the `action` entry's carrier sentence (D4);
  - the new **`cell`** entry after `sandboxIframe` (D1–D4, D6).
- [`spec/presentation-verbs.md`](../presentation-verbs.md) §4: the conformance bullet (D2) and the
  security-model bullet (D3).
- [`spec/registries/fixtures/cell/`](../registries/fixtures/cell/): a non-normative corpus and its
  format. Its 20 cases cover rendering order, the typed slots, the read-only output, including the
  collection controls, and the viewing presentation's omission set.

## Alternatives rejected

- **An `authoring: true` flag on `code`.** Rejected by Chris (2026-09-23). Snippet and cell would
  stay one type, told apart by a flag.
- **Extending `code` with `run`/`status`/`output` fields.** An older client would show the source
  but still lose Run and output. It redefines a display node as an executable one, and a cell is
  again told from a snippet by which fields are present: the flag in disguise. The consumer's own
  notebook record had already rejected this shape.
- **A `cell` container of ordinary child nodes, with roles by position.** It degrades identically,
  because an unknown container cannot be reparented. Positional roles are the `bid/1` id-convention
  problem again.
- **The server omitting the source when the client sends a mode input.** It invents protocol,
  refetches on every toggle, and puts a presentation decision in untrusted code.
- **A `fallback` child.** An older client never reads it (D6).
- **Leaving output facets to the server.** Any other notebook server would reopen the hole, so the
  rule belongs in the standard.
- **The source as authoring material, revealed before running.** Withdrawn after Chris ruled that
  displaying the code is the point.
- **A named `live: action` slot.** It writes one application's evaluation-mode concept into the
  standard, and every further setting would need its own amendment.
- **Keeping the placeholder for a wrong-typed `run`** (the approved wording before the v0.19
  collision). It is defensible: `run` has a position inside the control group, and a placeholder
  is a visible authoring signal. It lost because it costs a second single-node disposition in the
  registry, and a second path in every client, for a debugging signal only.
- **Keeping the collection controls live in `output`.** That would need a client to track a second
  suppression flag beside its read-only one. It also leaves untrusted output able to drive
  view-config writes.
- **Filing as approved under v0.19.** Impossible: the version and the ADR number were taken.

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

## Provenance

Chris's ruling of 2026-09-23, for the registering consumer, created the node. He approved the
wording of every normative change listed above on the same date, in its revision-2 form (source as
content). His rulings of 2026-10-02 renumbered it to v0.20 and ADR-0107 and re-anchored it to the
v0.19 text. On the same date he settled the two semantic collisions with v0.19, `cell.run`'s
disposition and the `output` surface's collection controls, as recorded in D3 and D4. The consumer
records the change, proposed and approved, in its `docs/spec-changes.md` (`stackumi/stackumi`),
filed with its adoption of v0.20.

## Amendment 2026-10-02 — `cell.settings` is absent on a `chrome: "readonly"` surface

Chris approved this on 2026-10-02, the day v0.20 merged (restact PR #166), after the registering
consumer's adoption work found that a page holding a cell, embedded `readonly`, still showed the
cell's settings. It reverses ruling 4 above and the first "deliberately not in v0.20" item in D5.

- **The rule.** A `cell` rendered on a `chrome: "readonly"` surface (a `viewEmbed` with that chrome,
  or a `cell`'s own `output`, which D3 makes a readonly surface) renders its `settings` entries as
  though absent. It is the fifth control the read-only exception names, beside
  `gridColumn.sortToggle`, `gridColumn.menu`, `dataGrid.addRow` and `boardColumn.add`, and for the
  reason v0.19 gave: the embedded verb cannot omit them, because it cannot tell it is being embedded.
- **`cell.run` is unaffected.** An invoking `action` is content and renders unchanged.
- **Nothing else changes.** No field, default, fallback or other rule moves.
- **No new version.** This is an in-place amendment of a client obligation, as ADR-0105 D4 amended
  the v0.16 `readonly` paragraph (precedents ADR-0074 and ADR-0101 D4). Nothing on the wire
  differs, v0.20 merged the same day, and the registering consumer is its only consumer and ships
  client and server in lockstep, so no client exists that implements the old reading. The node
  count stays 41.
- **Edited text:** the `readonly` paragraph's exception and `Since` line, the `cell` entry's
  `settings` and `output` rows, and the fixture corpus (`cell/cases.json`, case
  `readonly-surface-settings`, with the new `surface` case member).
