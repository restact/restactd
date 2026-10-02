# `cell` fixtures

A shared corpus for the registry's [**`cell`**](../../ui-catalog-nodes.md#cell) entry and the
registry-wide authoring-material rule (Since v0.20,
[ADR-0107](../../../decisions/0107-ui-catalog-v020-cell.md)). Any client that renders `cell` can run
it. It pins the parts a second client is most likely to get wrong:
- the rendering order;
- the typed `run` slot and `settings` list;
- the read-only `output` surface, collection controls included;
- a cell on a `chrome: "readonly"` surface, whose `settings` render as absent while `run` renders;
- what a viewing presentation may omit. It omits `edit` and `settings`, and never the source.

The contract is normative, and this corpus is not. If a fixture and the contract disagree, the
contract governs and the fixture is a defect.

## Files

| File | Covers |
|---|---|
| `cases.json` | Rendering order; hostile `source`, `language` and `status.tone`; `edit` seeding; the `run` slot; the `settings` list; the read-only `output`; the viewing presentation |

## Format

The file is one JSON object:

```json
{
  "format": "restact-cell-fixtures/1",
  "routes": ["ws/demo:runCell", ":go"],
  "cases": [ { "id": "…", "note": "…", "presentation": "full", "input": { "type": "cell" }, "expect": { … } } ]
}
```

- **`routes`** lists the routes that count as advertised (resolvable) for every case. Every valid
  route in the corpus is on this list. The one invalid route (`run-bad-route`) fails the route
  rule's grammar, so the `action` contract renders it inert and the `run` slot ignores it, whether
  or not a client also checks resolvability.
- **`input`** is one `cell` node. The client renders it at a block position of a `page`.
- **`variants`** replaces `input` and `expect` where one case probes several inputs. It is an array
  of `{note?, input, expect}`, and each entry is checked as a case of its own, with the case's
  `presentation`.
- **`note`** is optional and is not part of the check.
- **`presentation`** is one of:
  - `"full"`: any presentation that is not a viewing presentation. A client that offers no viewing
    presentation runs only these cases.
  - `"viewing"`: the client's viewing presentation (the authoring-material rule), for a client that
    omits all authoring material there, that is, the cell's `edit` and `settings`. Both omissions
    are a MAY. A client that omits less keeps those parts in their `full` state. The rule allows no
    other omission, so no viewing case lets `source`, `language`, `run`, `status` or `output` be
    `omitted`. A client MAY also decline to wire any facet in a viewing presentation, so viewing
    cases do not check the cell's `move` and `remove`.
- **`surface`** (optional) is `"readonly"`: the cell is rendered on a `chrome: "readonly"` surface,
  for example inside a `viewEmbed` with that chrome. Absent means an ordinary surface. On a
  readonly surface the cell's `settings` are `absent` in every presentation (v0.20 amendment,
  2026-10-02, a MUST and not the MAY of the viewing presentation), and `run` is unaffected.
- **`steps`** (optional) is a list of actions taken after rendering. There is one step kind,
  `"activate:run"`: activate the run control once, by pointer or keyboard.

## Expectations

**`expect.parts`** (required) is an array of `{part, state}`.

A `part` names one piece of the cell:
- `source`, `language`, `run`, `status`;
- `settings[i]` or `output[i]`, one entry by its index in the input array;
- `settings` or `output` alone, meaning the whole list: no entry renders.

A `state` is one of:

| `state` | Meaning |
|---|---|
| `text` | Rendered as content, with nothing interactive wired on it: no control, editor or facet |
| `editable` | Rendered, with the `edit` facet's editing affordance wired |
| `wired` | An invoking control (an `action`), rendered and wired: activating it invokes |
| `inert` | Rendered per the `action` contract's inert form; the invocation is unreachable |
| `placeholder` | The inert unknown-type placeholder, in the entry's position |
| `absent` | Not rendered, because the input is absent, malformed or ignored |
| `omitted` | Not rendered, because the viewing presentation omits authoring material |

No case uses `inert` in this version. It is kept for a case that names an entry the `action`
contract renders inert in a list position, such as a `settings` entry with a failing route.

**Order.** The parts in a rendered state (`text`, `editable`, `wired`, `inert`, `placeholder`)
appear in the order listed. `absent` and `omitted` parts take no position. The order follows the entry's
**Rendering** paragraph: the source unit, then one control group (`run`, the `settings` entries,
`status`), then the `output` entries. The language label sits "on the source", so the relative order
of `source` and `language` is a layout choice and is not checked. A part not listed is not rendered.

Every other member of `expect` is optional:

| Member | Check |
|---|---|
| `texts` | `{part: string}`. The part's text content equals the string exactly, code unit for code unit |
| `accessibleName` | The cell's accessible name equals the string (from `label`) |
| `editorSeed` | A string: the source editor, once activated, holds exactly this text. `null`: no source editor is wired |
| `statusTone` | The status's tone treatment: a whitelisted `badge.tone` value, or `null` for the untoned treatment |
| `cellFacets` | `{move?, remove?}`. The state (`wired` or `absent`) of the cell's own block facets |
| `wiredFacets` | The number of facet affordances (`edit`, `compose`, `move`, `remove`, under any field name) wired anywhere within `output` |
| `outputControls` | `{slot: state}`. The state of each named collection-control slot (for example `dataGrid.addRow`) within `output` |
| `notInAttributes` | No attribute value of any element the cell renders, class names included, contains any of these strings |
| `forbiddenElements` | No element with any of these names occurs within the rendered cell |
| `invocations` | After `steps`, the invocations issued, in order, each `{verb, input}`. Its length is the invocation count |

`notInAttributes` and `forbiddenElements` are stated for a web client. A client on another
platform checks the equivalent: no hostile string reaches styling or an attribute, and none
becomes a UI element.

**No timing is part of any fixture.**
