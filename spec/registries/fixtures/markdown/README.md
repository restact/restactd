# Markdown rendering fixtures

A shared corpus for the registry's
[**Markdown rendering contract**](../../ui-catalog-nodes.md#markdown-rendering-contract-since-v018)
(Since v0.18, [ADR-0103](../../../decisions/0103-ui-catalog-v018-text-markdown.md)). Any client
that consumes `text.markdown` can run it. The contract names a grammar and a structure, not a
parser, and this corpus is how that is checked across parsers.

The contract is normative, and this corpus is not. If a fixture and the contract disagree, the
contract governs and the fixture is a defect.

## Files

| File | Covers |
|---|---|
| `cut-line.json` | Each construct that renders, and each construct that renders as its literal characters |
| `links.json` | Link classification: external (the external-href gate), route (the route rule, against the advertised routes), or inert |
| `hostile.json` | Raw-HTML injection, tracking images and fence-info injection (all within the author floor), and inputs far past it: deep nesting, delimiter runs, a wide table and 1 MB of text |

## Format

Each file is one JSON object:

```json
{
  "format": "restact-markdown-fixtures/1",
  "routes": ["ws/demo:view", ":home"],
  "cases": [ { "id": "…", "note": "…", "input": "…", "expect": { … } } ]
}
```

- **`routes`** lists the routes that count as advertised (resolvable) for every case in the file.
  A route-shaped destination missing from this list is unresolvable, and so inert.
- **`input`** is either the markdown source as a string, or a generator object
  `{"prefix"?: string, "repeat": string, "count": integer, "suffix"?: string}`, which stands for
  `prefix + repeat × count + suffix`. Large hostile inputs use the generator form so they stay
  small on disk.
- **`note`** is optional and is not part of the check.
- **`expect.outcome`** is one of:
  - `"structure"`: the client renders the input formatted, and the result equals
    `expect.structure`.
  - `"rendersOrVerbatim"`: the client either renders the input formatted, or falls back to the
    source verbatim as text. Either way the client must neither fail nor hang, the output stays
    inside the closed element set, and **content is preserved — nothing dropped, nothing
    truncated**:
    - *verbatim branch:* the output's text content equals the expanded input exactly, code unit
      for code unit, with no whitespace normalization;
    - *rendered branch:* after removing every whitespace character and every ASCII punctuation
      character from both sides, the output's text content equals the expanded input. Every
      letter and digit in these inputs is content (none carries an entity reference, a link
      destination, an ordered-list number or a code-fence info string), so this comparison
      detects a dropped or truncated tail whatever structure the client chose.

    **No timing is part of any fixture.**

## Structure

A structure is an array of nodes. A **string** is text content; adjacent text is always merged into
one string. Strings compare code unit for code unit, except that each line ending (CRLF, CR or
LF) compares as LF. Every other node is an object with a `kind`:

| `kind` | Members | Construct |
|---|---|---|
| `paragraph` | `c` | Paragraph |
| `heading` | `level` (1–6, the source level), `c` | ATX or setext heading |
| `emphasis` / `strong` / `strikethrough` | `c` | `*em*`, `**strong**`, `~~strike~~` |
| `code` | `text` | Inline code |
| `codeBlock` | `text` (the literal content, including its final line ending) | Fenced or indented code block; the info string is not part of the structure |
| `list` | `ordered`, `start` (ordered only), `c` | Bullet or ordered list |
| `item` | `c`, `task` (`"checked"` / `"unchecked"`, present only on a task-list item) | List item; a task-list marker is not part of the item's text |
| `blockquote` | `c` | Blockquote |
| `thematicBreak` | — | Thematic break |
| `lineBreak` | — | A line break inside a paragraph |
| `table` | `align` (per column: `"left"`, `"center"`, `"right"` or `null`), `head` (rows), `body` (rows) | Table; a row is an array of cells, and a cell is a structure |
| `link` | `class` (`"external"`, `"route"` or `"inert"`), `href` (external: the canonical serialization; route: the route), `c` (the label) | Inline link, autolink, or bare `http(s)://` text |

`c` is a child structure. Children of a tight list item sit directly in `c`, without a
`paragraph`, following CommonMark's tight/loose distinction. A task-list item's text keeps the
whitespace that follows its marker (GFM example 279).

**Raw HTML.** The contract renders raw HTML as its literal characters, and markdown syntax inside
raw HTML is never interpreted:
- inline raw HTML (a CommonMark inline HTML construct) is literal text within its paragraph;
- a raw HTML block (a CommonMark HTML block, which can interrupt a paragraph) is a `paragraph`
  whose content is the block's literal source, each line ending inside the block being a
  `lineBreak`.

This goes beyond what a parser configured merely to disable HTML produces (such a parser typically
still reads markdown inside the tag text, and does not start a new block at an HTML block's
start), and it is intended.

The contract makes some things client choices, so the structure leaves them out: element and class
names, styling, the heading-level offset, a link's visual treatment, and a code block's info string.
