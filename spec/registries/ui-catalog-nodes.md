# REST/ACT UI Catalog Node Types registry

A *catalog node* is one entry in the closed component vocabulary of the
`application/vnd.restact.ui+json` media type: a JSON object whose `type` field names a registered
node type and whose remaining fields are that type's properties, as returned by a presentation
verb and rendered by a trusted, generic client. The normative description of presentation verbs,
the media type, and the document model is [`../presentation-verbs.md`](../presentation-verbs.md);
the vocabulary is tracked by [ADR-0056](../decisions/0056-presentation-verbs.md),
[ADR-0057](../decisions/0057-presentation-verbs-normative.md),
[ADR-0058](../decisions/0058-ui-catalog-v0.2.md), and
[ADR-0059](../decisions/0059-ui-catalog-v0.3-subscribe.md).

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
- **Route rule.** A route-bearing field (`link.view`, `card.link.view`, `image.link.view`,
  `action.verb`, `form.submit.verb`, `upload.then.verb`, and each entry of `table.rowLinks`) is a
  **string** whose **entire value** matches the route grammar
  `[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*` (anchored at both ends — a substring match does not
  satisfy this rule). A non-string value MUST fail validation without
  coercion. Validation MUST happen **before any fetch or navigation is issued** — for rendered
  controls, at render time before any handler is wired; for `form.submit.verb`, at submit time
  before invocation. A control whose route is missing or fails validation renders inert
  (non-interactive text; a linked card renders as a plain card), and the navigation/invocation
  callback MUST be unreachable.
- **Path rule (object paths).** An object-path field (`image.src`, `upload.pathPrefix`,
  `slideshow.images[].src`, and each entry of `page.subscribe`) is a **string** whose **entire
  value** matches the path grammar
  `[A-Za-z0-9_.\-]+(/[A-Za-z0-9_.\-]+)*` (anchored at both ends — a substring match does not
  satisfy this rule), whose length is at most 1024 characters, and **no segment of which is `.` or
  `..`**. A non-string value MUST fail validation without coercion. By construction a valid path
  is colon-free (no scheme — it cannot be confused with a verb route) and has no leading `/`, no
  empty segment (`//`), no traversal, no whitespace, and no `%`, `?`, or `#`. The client resolves
  a valid path against **its own data plane only**: the fetch URL is the same-origin discovery
  base + `/v1/` + path. Validation MUST happen **before any fetch is issued**. A control whose
  path is missing or fails validation renders inert per its entry (for `image`: an inert
  placeholder carrying the `alt` text, with no fetch). External URLs and `data:` URIs are
  unrepresentable by design — this closes exfiltration and tracking-pixel vectors.
- **Advisory-validation rule.** Declared client-side affordances — the field constraints
  (`required`, `min`, `max`, `step`, `minLength`, `maxLength`) and the confirm prompts
  (`action.confirm`, `form.submit.confirm`) — are **advisory UX, never a security control**. The
  client SHOULD surface constraint failures as inline text near the field and MAY decline to
  submit while a constraint fails, but MUST NOT treat any of this as enforcement: the server MUST
  validate all input, and the 422 flow is unchanged. There is **no author-supplied regex anywhere
  in the catalog**: typed formats are validated only by the browser's native input-type machinery,
  so no author-controlled pattern ever reaches a regex engine.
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
| `tabs` | v0.2 | provisional |
| `accordion` | v0.2 | provisional |
| `progress` | v0.2 | provisional |
| `meter` | v0.2 | provisional |
| `image` | v0.2 | provisional |
| `upload` | v0.2 | provisional |
| `slideshow` | v0.2 | provisional |

## Node contracts

### `page`

The view root: a titled container of blocks.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the page heading, as text; heading omitted when absent (presence rule). |
| `blocks` | node[] | no | Each entry rendered in order (node-position rule); non-array → `[]` (malformed-input rule). |
| `refresh` | number | no | Consumed iff a finite number > 0: the client re-invokes the current view every `max(refresh, 5)` seconds — the ≥ 5 s clamp is normative — while the document is visible, and MUST pause the timer while the document is hidden, resuming on visibility. Re-render SHOULD preserve scroll position and focus. Absent or invalid → no auto-refresh. Each rendered document's own `refresh` governs the timer: a re-invocation that returns a document without a valid `refresh` stops the timer. A failed re-invocation (4xx/5xx/network) leaves the prior render in place and does **not** stop the timer — the next tick retries. |
| `subscribe` | string[] | no | Consumed iff discovery `service.features` contains `event-subscriptions`; when the token is absent the field is ignored entirely. Each entry is an object path validated against the path rule **before any stream is opened**; an entry that fails validation is dropped individually; a non-array value is treated as absent (malformed-input rule). For each honored entry the client subscribes to the topic's event stream (`GET /v1/<path>` with `Accept: text/event-stream`) and, on any data-plane lifecycle event (`onCreate`/`onChange`/`onDelete`) or a gap signal (`gap`), re-invokes the current view. The stream is strictly an invalidation signal: the client MUST NOT interpret or render event names or payloads beyond treating those names as the invalidation set. A client MAY cap the number of honored entries but MUST honor at least the first valid one. Each rendered document's own `subscribe` governs the page's subscriptions, exactly as `refresh` governs its timer. `subscribe` is independent of `refresh`: both may be declared, and neither disables the other. |

`refresh` and `subscribe` are complementary, not alternatives: `subscribe` is the push mechanism —
the SSE-driven re-invalidation ([ADR-0039](../decisions/0039-lifecycle-hooks-and-events.md)) that
`refresh` stood in for — and `refresh` is the time-based one, the verb's declared staleness budget
and the working fallback on servers that do not advertise `event-subscriptions`. A view whose
freshness matters everywhere declares both.

Since: v0 (`refresh`: v0.2; `subscribe`: v0.3). Status: provisional.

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
| `sortable` | boolean | no | Consumed iff exactly `true`: column headers become sort controls, operable by pointer **and** by keyboard. Sorting is purely client-side over the delivered rows; it MUST NOT issue any request. The first activation of a header sorts ascending by that column; activating the same header again reverses; a different header restarts ascending. Initial render is document order. Every sort is computed from document order — stability is relative to document order, not to the currently displayed order — so the ascending sort MUST be stable (equal cells keep their document order) and MUST use the comparison rule below; descending is the stable sort under the mirrored comparator. |
| `pageSize` | integer | no | Consumed iff a finite integer ≥ 1: rows render in client-side pages of `pageSize` with previous/next controls and a position indicator; else ignored (all rows shown). When both apply, sorting applies to the full row set **before** pagination, and activating a sort resets the view to the first page. Paging MUST NOT issue any request. |
| `rowLinks` | (string \| null)[] | no | Parallel to `rows` by original index; the pairing is established once at render and survives sorting and pagination. An entry is consumed iff it passes the route rule; then the whole row becomes the activation target with pointer **and** keyboard activation and link affordance, exactly as `card.link`. A `null`, missing, non-string, or invalid entry renders a plain row. `rowLinks` entries with no corresponding row (an array longer than `rows`) are ignored. Non-array → no row links (malformed-input rule). Routes are validated before any fetch (route rule). |

**Comparison rule (normative).** Let `norm(c)` be the cell stringified per the malformed-input
rule (nullish → `""`), then trimmed of ASCII whitespace. A cell is **numeric** iff, after removing
one leading `$` and then all `,` characters, the remainder matches `^-?[0-9]+(\.[0-9]+)?$`; its
numeric value is that remainder parsed as a decimal number. For cells `a`, `b` in the sort column,
ascending order is: both numeric → by numeric value; exactly one numeric → the numeric cell first;
neither → compare `norm(a).toLowerCase()` against `norm(b).toLowerCase()` by UTF-16 code units,
ties broken by comparing `norm(a)` against `norm(b)` by code units. Code units are used instead of
locale collation because locale collation is environment-dependent — two conforming clients could
disagree; code-unit comparison is exactly reproducible in a test. ISO dates (`YYYY-MM-DD`) and
times (`HH:MM`) order correctly as text under this rule; `$`-prefixed amounts and comma-grouped
numbers order numerically; other currency symbols order as text (authors format sortable columns
accordingly).

Since: v0 (`sortable`, `pageSize`, `rowLinks`: v0.2). Status: provisional.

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
| `confirm` | string | no | Present (presence rule) and non-empty after stringification → activation becomes a two-step inline confirm: the first activation transforms the control in place into a confirm state that displays the confirm text **as text** with explicit confirm and cancel affordances; only the confirming activation invokes the verb; cancel restores the control. The client MUST NOT use `window.confirm` or any blocking dialog. Advisory UX, never a security control (advisory-validation rule) — the server enforces preconditions regardless. Absent, nullish, or empty → single-step activation. |

On activation the client disables the control synchronously, then invokes the verb. On success it
surfaces an `ok` notification and re-renders the current view so the action's effect is visible;
on failure it re-enables the control and surfaces an `err` notification (notification rule; copy
non-normative). Inside a linked `card`, activation MUST NOT also activate the card's link (see
`card`).

Since: v0 (`confirm`: v0.2). Status: provisional.

### `form`

A form; submit invokes an action verb with the field values as input.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `title` | string | no | Rendered as the form's heading, as text, **inside** the form block; omitted when absent (presence rule). A form is a composable block and MUST NOT claim page-level chrome (no page wrapper, no page-title heading). |
| `fields` | entry[] | no | One input row per entry, in order; each entry is `{name, label?, placeholder?, value?, type?, options?, suggestions?, required?, min?, max?, step?, minLength?, maxLength?}` per the rows below; non-array → no rows (malformed-input rule). A `null` entry MUST render as a skipped/inert row — the renderer MUST NOT throw. |
| `fields[].name` | string | no | The input's name and its key in the submit payload; nullish → empty string. |
| `fields[].label` | string | no | The row's label, as text; nullish → falls back to `name` (an empty string stays empty — presence rule). |
| `fields[].placeholder` | string | no | The input's placeholder; nullish → empty (presence rule: falsy non-null values render stringified). |
| `fields[].value` | string | no | The input's initial value; nullish → empty (presence rule: falsy non-null values render stringified). For `type` `checkbox` and `select`, see the encoding pins below. |
| `fields[].type` | `"text"` \| `"textarea"` \| `"select"` \| `"checkbox"` \| `"number"` \| `"date"` \| `"time"` \| `"email"` \| `"tel"` | no (default `text`) | Strict whitelist: absent, non-string, or unrecognized → `text`; the raw value MUST never reach a class name, attribute, or markup (text rule). Each value maps to the corresponding native input control (a `textarea` element for `textarea`; a `select` for `select`). |
| `fields[].options` | string[] | no | Consumed only when `type` is `select`: one option per entry, rendered as text, submitted verbatim (value = label). A nullish entry is skipped. When `type` is `select` and `options` is absent, non-array, or empty after skipping, the field degrades to a `text` input. When `value` (prefill) equals an option string, that option is preselected; otherwise the first option is. Ignored for other types. |
| `fields[].suggestions` | string[] | no | For the free-text types (`text`, `email`, `tel`): rendered as a datalist of autocomplete hints, as text; nullish entries skipped; non-array → ignored. Ignored for other types. Suggestions never constrain the submitted value. |
| `fields[].required` | boolean | no | Advisory (advisory-validation rule). Consumed iff exactly `true`; any other value ignored. Marks the input required for native constraint validation and visible affordance. |
| `fields[].min` / `fields[].max` | number \| string | no | Advisory (advisory-validation rule). For `type` `number`: consumed iff a finite number. For `type` `date`: consumed iff a string matching the `YYYY-MM-DD` **shape** (`^\d{4}-\d{2}-\d{2}$`); calendar validity (e.g. rejecting `2026-02-31`) is the native date input's concern, not this shape check. For `type` `time`: consumed iff a string matching the `HH:MM` shape (`^\d{2}:\d{2}$`), 24-hour validity likewise deferred to the native input. Otherwise ignored. Applied via the native input's min/max. |
| `fields[].step` | number | no | Advisory (advisory-validation rule). Consumed iff `type` is `number` and the value is a finite positive number; else ignored. |
| `fields[].minLength` / `fields[].maxLength` | integer | no | Advisory (advisory-validation rule). Consumed for `type` `text`, `textarea`, `email`, `tel` iff a non-negative integer; else ignored. |
| `submit` | `{label?, verb, extra?, confirm?}` | no | Absent → the form renders but is inert: it never invokes anything. |
| `submit.label` | string | no | The submit button's text; nullish → the default label `"Submit"` (an empty string stays empty — presence rule). |
| `submit.verb` | string (verb route) | yes (to submit) | Validated per the route rule **at submit time, before invocation**. Missing, non-string, or invalid → an `err` notification and the verb is never invoked; the form still renders. |
| `submit.extra` | object | no | Merged into the submit payload alongside the fields' live values. On a key collision between a field `name` and an `extra` key, **`extra` wins** — server-pinned context is not user-overridable. |
| `submit.confirm` | string | no | Identical contract to `action.confirm`: present and non-empty → submission becomes a two-step inline confirm (confirm text rendered as text; no `window.confirm` or blocking dialog), and only the confirming activation invokes `submit.verb`. Advisory UX, never a security control (advisory-validation rule). |

**Submit-payload encoding (normative).** All submitted values are strings, keyed by `name`, as
today. A `checkbox` field submits `"true"` when checked and is **omitted from the payload
entirely** when unchecked; its prefill is checked iff `value === "true"`. A `select` field submits
the selected option string verbatim. `number`, `date`, and `time` fields submit the native input's
own value string — never a reformatted or reparsed value: `number` submits the raw numeric string
the control holds (which may be `""` when empty), `date` submits `YYYY-MM-DD`, and `time` submits
`HH:MM` (24-hour). The server parses and validates these strings (advisory-validation rule).

Submission never navigates the browser (default submit is prevented). In flight, the submit
button is disabled; on failure it re-enables with an `err` notification; on success an `ok`
notification is surfaced (notification rule; copy non-normative). Post-success navigation is
app-level and non-normative.

Since: v0 (`fields[].type`/`options`/`suggestions`/`required`/`min`/`max`/`step`/`minLength`/
`maxLength` and `submit.confirm`: v0.2). Status: provisional.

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

### `tabs`

Client-side tabbed panels; switching never fetches.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `items` | `{label, blocks}`[] | no | One tab per entry, in order; non-array → `[]` (malformed-input rule); a nullish or malformed entry renders as a tab with an empty label and an empty panel — never skipped. `label`: string, rendered as the tab's text; nullish → empty text. `blocks`: node[], the panel's content per the node-position rule. Exactly one panel is visible at a time; switching is client-side only and MUST NOT issue any request. Tabs MUST be operable by keyboard. |
| `initial` | number | no | The initially selected tab's index; consumed iff a finite integer within `0..items.length-1`; else `0`. |

Author guidance: content inside a `tabs` node is invisible to pre-v0.2 clients (the node degrades
to an inert placeholder — children are never reparented); do not put content old clients need
inside one.

Since: v0.2. Status: provisional.

### `accordion`

A disclosure list — `<details>`/`<summary>` semantics.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `items` | `{label, blocks, open?}`[] | no | One disclosure row per entry, in order; non-array → `[]` (malformed-input rule); a nullish or malformed entry renders as a closed row with an empty summary. `label`: string, the summary text; nullish → empty text. `blocks`: node[] per the node-position rule. `open`: consumed iff exactly `true` → initially expanded; any other value → closed. Toggling is client-side only and MUST NOT issue any request. |

Since: v0.2. Status: provisional.

### `progress`

Determinate progress toward a known total (task completion, seats booked).

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `label` | string | no | Rendered as text with the track; omitted when absent (presence rule). |
| `value` | number (coerced) | no | Consumed iff a finite number after coercion; else zero fill. Fill proportion = `clamp(value, 0, max) / max`; a negative value is likewise zero fill. |
| `max` | number | no | Consumed iff a finite number > 0; absent or invalid → `100`. |

The control MUST expose value/max to assistive technology as a progress semantic. The fill
mechanism is non-normative.

Since: v0.2. Status: provisional.

### `meter`

A measurement against thresholds (e.g. budget consumed) — HTML-`<meter>`-shaped.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `label` | string | no | As `progress.label`. |
| `value` | number (coerced) | no | As `progress.value`. |
| `max` | number | no | As `progress.max` (default `100`). |
| `warnAt` / `dangerAt` | number | no | **Absolute values on the same scale as `max`** (never fractions). Each is consumed independently iff a finite number; a non-numeric threshold is simply absent. The tier comparison uses the **raw coerced `value`, not the clamped fill value** — thresholds are unclamped, and an over-target `value` greater than `max` is real (e.g. an over-budget expense), so it MUST reach the `danger` tier. Tier: `danger` iff `dangerAt` is present and (raw) `value ≥ dangerAt`; else `warn` iff `warnAt` is present and (raw) `value ≥ warnAt`; else `ok`. A non-finite `value` (zero fill) is `ok`. The tier selects presentation only and MUST NOT be conveyed by color alone (fill position carries the same information). |

Since: v0.2. Status: provisional.

### `image`

An image whose bytes live on the data plane, with declarative, non-destructive edit rendering.
The bytes are served by the data plane's binary object values
([ADR-0053](../decisions/0053-data-plane-enablers-query-negotiation-binary.md)): `GET /v1/{path}`
returns them with the stored `Content-Type`.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `src` | string (object path) | yes | MUST pass the **path rule** before any fetch; fetched same-origin from the data plane (`/v1/` + path), exactly one attempt per render. Missing or invalid → the node renders as an inert placeholder carrying the `alt` text, with no fetch. A failed fetch (4xx/5xx/network) degrades to the same alt-text placeholder. In either degraded case, `caption`, if present, still renders below the placeholder (it does not depend on the image bytes). |
| `alt` | string | no | The image's alternative text; nullish → empty (a decorative image). |
| `caption` | string | no | Rendered as text below the image; omitted when absent (presence rule). |
| `rotate` | number | no | Consumed iff exactly one of `0`, `90`, `180`, `270`; any other value → `0`. Rendered as a quarter-turn transform; `90`/`270` MUST swap the layout box's aspect so the rotated image is fully contained. |
| `crop` | `"original"` \| `"square"` \| `"wide"` | no (default `original`) | Strict whitelist; any other value → `original`; the raw value MUST never reach a class name, attribute, or style (text rule). `square` renders a 1:1 viewport, `wide` a 16:9 viewport, both via aspect-ratio + cover-fit; `original` renders the intrinsic aspect. |
| `filters` | object | no | Whitelisted keys only: `grayscale`, `sepia` (each clamped to `[0, 1]`), `saturate`, `brightness`, `contrast` (each clamped to `[0.25, 2]`). A key is consumed iff its value is a finite number, then clamped to its range; non-finite/non-numeric values and unknown keys are ignored; non-object → no filters. The client serializes the CSS filter list itself from the clamped numbers — **no author-supplied string or unclamped number ever reaches a style property**, so untrusted values cannot produce hostile CSS. |
| `link` | `{view: string}` | no | The image becomes the activation target **iff** `link.view` passes the route rule, identically to `card.link`: the clickable affordance (styling, `role="button"`, focusability) and the activation handlers are applied together, activation MUST work by pointer **and** by keyboard (Enter/Space), and the route is validated before any fetch (route rule). An absent, non-string, or invalid `link.view` renders a plain, non-interactive image. The `alt` text SHOULD serve as the accessible name of the activation target. |

Since: v0.2. Status: provisional.

### `upload`

Single-file binary upload to the data plane, followed by a registering verb invocation.
**Discovery-gated**: when `service.features` lacks `binary-values`, the node renders **inert with
a visible notice** (copy non-normative) — not an unknown-type placeholder; the node is known but
the capability is absent.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `label` | string | yes | The control's visible label, as text. A label that is missing (nullish), non-string, or empty after stringification is malformed input: the control renders inert (as `action.label`). |
| `pathPrefix` | string (object path) | yes | MUST pass the **path rule** (note: no trailing slash). The client forms the destination path as `pathPrefix + "/" + segment`, where `segment` is a client-generated unique token matching `[A-Za-z0-9_-]+`; the full path MUST itself satisfy the path rule — including its ≤ 1024-character limit, so a `pathPrefix` long enough that the generated path exceeds 1024 characters renders the control inert. Missing or invalid → the control renders inert. |
| `accept` | string | no | Split on `,`, trimmed; an entry is consumed iff it matches `^(image\|audio\|video\|text\|application)/([A-Za-z0-9.+\-]+\|\*)$` or `^\.[A-Za-z0-9]+$`; other entries are dropped. Surviving entries feed the file picker's filter; none surviving or absent → no filter. Advisory only — the picker filter is UX, not a control. |
| `then` | `{verb, label?}` | yes | `then.verb` MUST pass the route rule **at render time**; missing or invalid → the whole control renders inert. `then.label`: the submit affordance's text; nullish → a default label (copy non-normative). |

Behavior: activation with no file selected is a no-op (no `PUT`, no notification, control stays
enabled). On activation with a file selected, the client `PUT`s the raw bytes to `/v1/{path}`
(same-origin) with `Content-Type` = the file's reported MIME type when it is a well-formed media
type matching `^(image|audio|video|text|application)/[A-Za-z0-9.+\-]+$`, else
`application/octet-stream`; on 2xx it invokes `then.verb` with input `{path}` (the string path,
no leading `/v1/`), then follows the notification rule (`ok` + re-render / `err` + re-enable). A
non-2xx `PUT` (including the host's size-cap 413) surfaces `err` and re-enables. In flight, the
control is disabled. Exactly one file per activation.

Since: v0.2. Status: provisional.

### `slideshow`

A sequential viewer for a set of images. Entries reuse the `image` node's field contract,
including the declarative edit fields.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `images` | entry[] | no | Each entry is `{src, alt?, caption?, rotate?, crop?, filters?}`, every field under the **`image` node's field contract** (path rule on `src`; whitelists and clamps on `rotate`/`crop`/`filters`; `caption` as text). An entry with a missing or invalid `src` renders as an inert alt-text slide — never skipped. Non-array or empty → the node renders an inert empty frame with no controls (malformed-input rule). With ≥ 2 slides, previous/next controls MUST always be rendered, and navigation wraps: advancing past the last slide returns to the first, and going back before the first goes to the last (autoplay wraps the same way). |
| `interval` | number | no | Consumed iff a finite number > 0 → autoplay advances every `max(interval, 3)` seconds (the ≥ 3 s clamp is normative). Absent or invalid → no autoplay (manual only). Autoplay MUST NOT run under `prefers-reduced-motion` and MUST pause while the document is hidden; manual controls always work. |

Since: v0.2. Status: provisional.
