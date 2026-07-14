# REST/ACT UI Catalog Node Types registry

A *catalog node* is one entry in the closed component vocabulary of the
`application/vnd.restact.ui+json` media type: a JSON object whose `type` field names a registered
node type and whose remaining fields are that type's properties, as returned by a presentation
verb and rendered by a trusted, generic client. The normative description of presentation verbs,
the media type, and the document model is [`../presentation-verbs.md`](../presentation-verbs.md);
the vocabulary is tracked by [ADR-0056](../decisions/0056-presentation-verbs.md) and
[ADR-0057](../decisions/0057-presentation-verbs-normative.md).

- Registration policy: **Specification Required** (see [`README.md`](README.md)).
- Registry-specific rule: **additive-only** — a registered node type is never removed or
  redefined. A client MUST render an unregistered/unknown `type` as an inert placeholder (see the
  unknown-type rule below), never as markup and never silently skipped; this inert degradation is
  the catalog's versioning mechanism. New capability enters the catalog only as new node types or
  new optional fields.

Each entry below states the fields a conforming client consumes and the client's obligation for
each — including the behavior when a field is absent or mistyped. Fields not listed for a node are
ignored (see the unknown-field rule).

## Registry-wide client obligations

These rules apply to every node type; per-node entries reference them rather than restating them.

- **Presence rule (optional fields).** An optional field is *present* iff its value is
  non-nullish (neither `null` nor `undefined`); authors signal absence by omitting the field or
  setting it to `null`. A present-but-falsy value (`""`, `0`, `false`) still renders its element,
  stringified. An element documented as "omitted when absent" is omitted exactly when the field is
  absent under this rule.
- **Malformed-input rule.** A renderer MUST NOT throw on any input; a malformed field degrades,
  it never fails the view. A field whose value has the wrong type is treated as empty: where an
  array is expected, any non-array value (including array-likes such as strings) is treated as
  `[]`, with no coercion; where a text value is expected, a nullish value renders as empty text —
  never the literal `"null"` or `"undefined"` — and any other value is stringified. A required
  field that is missing or malformed degrades per its entry (typically: the control renders
  inert).
- **Node-position rule.** Wherever a child node is expected: a nullish entry renders nothing; a
  bare string renders as a `text` node of style `body`; a bare array renders each entry in order;
  any other non-object value renders the unknown-type placeholder.
- **Unknown-type rule.** A node whose `type` is not registered renders as an inert, text-only
  placeholder that names the unsupported type. It MUST NOT be skipped-and-interpreted, and its
  content MUST NOT be treated as markup. The placeholder's exact copy is non-normative.
- **Unknown-field rule.** Unrecognized fields on a known node type are ignored.
- **Text rule (escaping).** Every string field is plain text and MUST reach the DOM only as text
  content (text nodes) — there is no raw-HTML path for verb-supplied strings. Enumerated fields
  (`text.style`, `callout.style`) are strictly whitelisted: any value outside the whitelist falls
  back to the documented default, and the raw value MUST never reach a class name, attribute, or
  markup.
- **Route rule.** A route-bearing field (`link.view`, `card.link.view`, `action.verb`,
  `form.submit.verb`) is a **string** whose **entire value** matches the route grammar
  `[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*` (anchored at both ends — a substring match does not
  satisfy this rule). A non-string value MUST fail validation without
  coercion. Validation MUST happen **before any fetch or navigation is issued** — for rendered
  controls, at render time before any handler is wired; for `form.submit.verb`, at submit time
  before invocation. A control whose route is missing or fails validation renders inert
  (non-interactive text; a linked card renders as a plain card), and the navigation/invocation
  callback MUST be unreachable.
- **Notification rule.** For invoking nodes (`action`, `form`): a successful invocation surfaces
  a notification of kind `ok`; a failed invocation surfaces a notification of kind `err` and
  re-enables the control; an invalid route never invokes (route rule). Notification copy is
  non-normative. Post-success navigation is app-level and non-normative.

The document root MUST be a `page` ([`../presentation-verbs.md`](../presentation-verbs.md) §4).

## Registered node types

| Node | Since | Status |
|---|---|---|
| `page` | v0 | provisional |
| `section` | v0 | provisional |
| `grid` | v0 | provisional |
| `list` | v0 | provisional |
| `card` | v0 | provisional |
| `field` | v0 | provisional |
| `fieldList` | v0 | provisional |
| `table` | v0 | provisional |
| `text` | v0 | provisional |
| `badge` | v0 | provisional |
| `link` | v0 | provisional |
| `action` | v0 | provisional |
| `form` | v0 | provisional |
| `stat` | v0.1 | provisional |
| `barChart` | v0.1 | provisional |
| `columns` | v0.1 | provisional |
| `divider` | v0.1 | provisional |
| `callout` | v0.1 | provisional |

## Node contracts

### `page`

The view root: a titled container of blocks.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the page heading, as text; heading omitted when absent (presence rule). |
| `blocks` | node[] | no | Each entry rendered in order (node-position rule); non-array → `[]` (malformed-input rule). |

Since: v0. Status: provisional.

### `section`

A titled vertical grouping of blocks.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the section heading, as text; omitted when absent (presence rule). |
| `blocks` | node[] | no | Each entry rendered in order (node-position rule); non-array → `[]` (malformed-input rule). |

Since: v0. Status: provisional.

### `grid`

A responsive grid, typically of `card`s.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `items` | node[] | no | Each entry rendered in order as a grid item (node-position rule); non-array → `[]` (malformed-input rule). |

A non-empty grid whose items are all `stat` nodes may receive a denser stat layout; this is a
presentation detail, not contract.

Since: v0. Status: provisional.

### `list`

A vertical list, typically of `card`s or `text`.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `items` | node[] | no | Each entry rendered in order (node-position rule); non-array → `[]` (malformed-input rule). |

Since: v0. Status: provisional.

### `card`

A summary tile; if `link` is present the whole card activates it.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the card heading, as text; heading omitted when absent (presence rule). |
| `subtitle` | string | no | Rendered under the title, as text; omitted entirely when absent (presence rule). |
| `badges` | string[] | no | Each entry rendered as a chip, as text; a nullish entry renders as an empty chip, never the literal `"null"`; non-array → no badges (malformed-input rule). |
| `fields` | `field`[] | no | Rendered as a label/value list; a nullish or malformed entry renders as an empty label/value pair; non-array → omitted (malformed-input rule). |
| `link` | `{view: string}` | no | The card becomes the activation target **iff** `link.view` passes the route rule, and only then: the clickable affordance (styling, `role="button"`, focusability) and the activation handlers are applied together, and activation MUST work by pointer **and** by keyboard (Enter/Space). An absent, non-string, or invalid `link.view` renders a plain, non-interactive card with none of the above. The route is validated before any fetch (route rule). |
| `actions` | `action`[] | no | Each rendered as a button within the card; omitted when empty or non-array (malformed-input rule). Activating an inline action MUST NOT also activate the card's `link` (the action's events do not propagate to the card). |

Since: v0. Status: provisional.

### `field`

A single labeled value (one label/value pair).

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `label` | string | no | Rendered as the pair's label, as text; nullish → empty text (malformed-input rule). |
| `value` | string | no | Rendered as the pair's value, as text; nullish → empty text (malformed-input rule). |

Since: v0. Status: provisional.

### `fieldList`

A definition list of label/value pairs — the usual detail body.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `fields` | `{label, value}`[] | no | One label/value pair per entry, in input order; a nullish or malformed entry renders as an empty pair; a nullish `label`/`value` renders as empty text. Any non-array value — **including array-likes such as strings** — is treated as `[]`, with no per-character or per-element coercion (malformed-input rule). |

Since: v0. Status: provisional.

### `table`

A data table (an alternate layout of a collection).

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `columns` | string[] | no | One header cell per entry, as text; a nullish entry renders as an empty cell, never the literal `"null"`; non-array → no header cells (malformed-input rule). |
| `rows` | string[][] | no | One row per entry, one cell per row entry, as text; a nullish cell renders as empty text; a non-array row entry renders as an empty row; non-array → no rows (malformed-input rule). |

Since: v0. Status: provisional.

### `text`

A block of body text.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `value` | string | no | Rendered as text; nullish → empty text (malformed-input rule). |
| `style` | `"body"` \| `"muted"` \| `"heading"` | no (default `body`) | Strict whitelist: any other value — absent, non-string, or unrecognized (including multi-token strings) — MUST fall back to `body`, and the raw value MUST never reach a class name or attribute (text rule). |

Since: v0. Status: provisional.

### `badge`

A chip.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `label` | string | no | Rendered as the chip's text; nullish → empty text (malformed-input rule). |

Since: v0. Status: provisional.

### `link`

Client-side navigation to another view route.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `view` | string (verb route) | yes | MUST pass the route rule (string, grammar-valid) before any handler is wired; validated before any fetch. Missing, non-string, or invalid → the control renders inert (non-interactive text) and navigation is unreachable. |
| `label` | string | yes | Rendered as the link's text. A label that is missing (nullish), non-string, or empty after stringification is malformed input: the control renders inert (malformed-input rule). The client MUST NOT substitute the route text for a missing label. |

Since: v0. Status: provisional.

### `action`

A button that invokes an action verb, then refreshes the view.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `verb` | string (verb route) | yes | MUST pass the route rule (string, grammar-valid) before any handler is wired; validated before any fetch. Missing, non-string, or invalid → the control renders inert (non-interactive text) and the invocation is unreachable. |
| `label` | string | yes | Rendered as the button's text. A label that is missing (nullish), non-string, or empty after stringification is malformed input: the control renders inert (malformed-input rule). The client MUST NOT substitute the route text for a missing label. |
| `input` | object | no | Passed as the invocation payload; absent → `{}`. |

On activation the client disables the control synchronously, then invokes the verb. On success it
surfaces an `ok` notification and re-renders the current view so the action's effect is visible;
on failure it re-enables the control and surfaces an `err` notification (notification rule; copy
non-normative). Inside a linked `card`, activation MUST NOT also activate the card's link (see
`card`).

Since: v0. Status: provisional.

### `form`

A form; submit invokes an action verb with the field values as input.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the form's heading, as text, **inside** the form block; omitted when absent (presence rule). A form is a composable block and MUST NOT claim page-level chrome (no page wrapper, no page-title heading). |
| `fields` | `{name, label?, placeholder?, value?}`[] | no | One input row per entry, in order; non-array → no rows (malformed-input rule). A `null` entry MUST render as a skipped/inert row — the renderer MUST NOT throw. |
| `fields[].name` | string | no | The input's name and its key in the submit payload; nullish → empty string. |
| `fields[].label` | string | no | The row's label, as text; nullish → falls back to `name` (an empty string stays empty — presence rule). |
| `fields[].placeholder` | string | no | The input's placeholder; nullish → empty (presence rule: falsy non-null values render stringified). |
| `fields[].value` | string | no | The input's initial value; nullish → empty (presence rule: falsy non-null values render stringified). |
| `submit` | `{label?, verb, extra?}` | no | Absent → the form renders but is inert: it never invokes anything. |
| `submit.label` | string | no | The submit button's text; nullish → the default label `"Submit"` (an empty string stays empty — presence rule). |
| `submit.verb` | string (verb route) | yes (to submit) | Validated per the route rule **at submit time, before invocation**. Missing, non-string, or invalid → an `err` notification and the verb is never invoked; the form still renders. |
| `submit.extra` | object | no | Merged into the submit payload alongside the fields' live values. On a key collision between a field `name` and an `extra` key, **`extra` wins** — server-pinned context is not user-overridable. |

Submission never navigates the browser (default submit is prevented). In flight, the submit
button is disabled; on failure it re-enables with an `err` notification; on success an `ok`
notification is surfaced (notification rule; copy non-normative). Post-success navigation is
app-level and non-normative.

Since: v0. Status: provisional.

### `stat`

A single metric tile.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `value` | string \| number | no | Rendered as the metric, as text; nullish → an em dash (`—`) placeholder; an empty string stays empty. |
| `label` | string | no | Always rendered under the value, as text; nullish → empty text (malformed-input rule). |
| `hint` | string | no | Rendered as a hint line; omitted when absent (presence rule). |

Since: v0.1. Status: provisional.

### `barChart`

A horizontal bar chart; `bars` are **leaf data** (not nodes), auto-scaled to the max.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the block title, as text; omitted when absent (presence rule). |
| `unit` | string | no | Appended after each bar's value, space-separated, when present and its stringified form is non-empty; nullish or `""` → no suffix. |
| `bars` | `{label, value}`[] | no | One bar row per entry, in order; non-array → no rows (malformed-input rule). A nullish entry MUST render as an empty-label row — the renderer MUST NOT throw. |
| `bars[].label` | string (leaf) | no | Rendered as the bar's label, as text; nullish → empty text. Leaf data: never interpreted as a child node, even when node-shaped. |
| `bars[].value` | number (leaf, coerced) | no | Rendered as the bar's value text, with a fill proportional to the largest **finite** positive value among the bars. A value that is zero, negative, or non-numeric MUST show exactly zero fill; a positive value whose proportion rounds to zero MAY be floored to a minimally visible fill. The fill mechanism (attribute, inline style, animation timing) is non-normative; only this observable contract is. |

Behavior for non-finite values (`Infinity`, `NaN` after coercion) is unspecified beyond the
malformed-input rule's no-throw, text-only degradation.

Since: v0.1. Status: provisional.

### `columns`

A responsive multi-column layout; each inner array is one column of nodes.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `of` | node[][] | no | One column per entry, each column's nodes rendered in order (node-position rule); non-array → no columns (malformed-input rule). A non-array entry in `of` renders as an **empty column** — it is not coerced into a one-node column. |

Since: v0.1. Status: provisional.

### `divider`

A hairline rule, optionally labeled.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `label` | string | no | Present (presence rule) → a labeled rule carrying the label as text; absent → a bare rule with no label element. |

Since: v0.1. Status: provisional.

### `callout`

An accented note; `hero` carries a page thesis.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `style` | `"info"` \| `"hero"` \| `"ok"` \| `"warn"` | no (default `info`) | Strict whitelist: any other value — absent, non-string, or unrecognized — MUST fall back to `info`, and the raw value MUST never reach a class name or attribute (text rule). |
| `title` | string | no | Rendered as the callout's title, as text; omitted when absent (presence rule). |
| `value` | string | no | The callout's body, always rendered, as text; nullish → empty text (malformed-input rule). |

Since: v0.1. Status: provisional.
