# Presentation verbs and the `application/vnd.restact.ui+json` media type

*Companion sketch to the REST/ACT protocol. Status: draft, tracked by
[ADR-0056](decisions/0056-presentation-verbs.md). Non-normative where marked; the reference
implementation is [`demo/tabularasa`](../demo/tabularasa).*

## 1. Problem

REST/ACT lets an untrusted client change an application's **functionality** by uploading a sandboxed
verb. It has no equivalent for **presentation**: a verb can transform the data a client displays, but
cannot add a field, add a view, or reshape a layout — the client owns rendering. Presentation verbs
close that gap **without a protocol change**: a verb returns a *declarative UI document* drawn from a
fixed **component catalog** that a trusted, generic client renders. Because the catalog is closed and
the client escapes everything, an untrusted verb can shape presentation without the client trusting it.

## 2. A presentation verb

A **presentation verb** (informally a *view verb*) is an ordinary REST/ACT verb with three properties:

1. **`kind=function`** — GET-safe, cacheable, side-effect-free (it is invoked with `GET /v1/<obj>:<verb>`).
2. **`produces=application/vnd.restact.ui+json`** — declared at deploy (`POST /v1/modules?…&produces=…`).
3. Its body returns a **UI document** (§4): a JSON tree of catalog nodes. It typically reads the bound
   object's data via the gated `object` capability ([ADR-0023](decisions/0023-object-data-capability.md)),
   exactly like [`examples/render-html`](../examples/render-html).

Nothing else is special. A view verb links against only the already-frozen `object` (+ `log`)
interfaces; `wit/world.wit` is unchanged. It runs under the same sandbox, fuel/epoch/memory limits,
and run-as-caller identity as any verb, so a view sees only what the caller may read.

Naming convention (non-normative but used by the reference client):

- A **top-level view** binds a collection object and has no `{id}` template: `library:homeView`,
  `library:bySeriesView`. It becomes a navigation entry.
- A **per-object view** is templated: `library/book/{id}:detailView`. It renders one object and is
  reached by drill-down. Via inheritance it resolves for every child (`library/book/9780…:detailView`).
- A view named after a reserved accessor (`:get`/`:list`) additionally participates in bare-object
  dispatch ([ADR-0031](decisions/0031-object-policy-inheritance-accessors.md)): `GET /v1/<obj>` returns
  the UI document. This is optional; a distinctly named view is the simpler default.

## 3. The media type

`application/vnd.restact.ui+json` is a `+json` structured-syntax type: the payload is JSON. A view
verb declares it via `produces`; the host stamps it as the response `Content-Type` and adds
`x-content-type-options: nosniff` (as for any verb output). It is **not** `text/html`, so the host's
HTML-only Content-Security-Policy and `Content-Disposition: attachment` hardening do **not** apply —
the browser never renders the payload; the trusted client fetches and interprets it.

## 4. The component catalog (the trust boundary)

A UI document is a tree of **nodes**. Every node is a JSON object with a `type` field naming a catalog
component; the remaining fields are that component's properties. **All string fields are plain text**
(the client escapes them at render). There is **no node that carries raw HTML or script.** A client
MUST render an unknown `type` as an inert placeholder (or omit it) — never as markup.

The root node MUST be a `page`. This is the MVP catalog (v0); it is intentionally small and additive.

| `type` | Fields | Renders as |
|---|---|---|
| `page` | `title` (string), `blocks` (node[]) | The view root: a titled container of blocks. |
| `section` | `title?` (string), `blocks` (node[]) | A titled vertical grouping. |
| `grid` | `items` (node[]) | A responsive grid, typically of `card`s. |
| `list` | `items` (node[]) | A vertical list, typically of `card`s/`text`. |
| `card` | `title` (string), `subtitle?`, `badges?` (string[]), `fields?` (`field`[]), `link?` (`link`), `actions?` (`action`[]) | A summary tile; whole card activates `link` if present. |
| `field` | `label` (string), `value` (string) | A labeled value (a `<dt>/<dd>` pair). |
| `fieldList` | `fields` (`field`[]) | A definition list — the usual detail body. |
| `table` | `columns` (string[]), `rows` (string[][]) | A data table (an alternate layout of a collection). |
| `text` | `value` (string), `style?` (`"body"`\|`"muted"`\|`"heading"`) | A text block. |
| `badge` | `label` (string) | A chip. |
| `link` | `label` (string), `view` (string) | Client-side navigation to another view route. |
| `action` | `label` (string), `verb` (string), `method` (`"POST"`), `input?` (object) | Invokes an **action** verb, then re-renders. |
| `form` | `title?`, `fields` (`{name,label,placeholder?}`[]), `submit` (`{label,verb,method,extra?}`) | A form; submit invokes an action verb with the field values as input. |
| `stat` | `label` (string), `value` (string), `hint?` (string) | A single metric tile. |
| `barChart` | `title?` (string), `unit?` (string), `bars` (`{label,value}`[]) | A horizontal bar chart; `bars` are **leaf data** (not nodes), auto-scaled to the max. |
| `columns` | `of` (node[][]) | A responsive multi-column layout; each inner array is one column of nodes. |
| `divider` | `label?` (string) | A hairline rule, optionally labeled. |
| `callout` | `style?` (`"info"`\|`"hero"`\|`"ok"`\|`"warn"`), `title?` (string), `value` (string) | An accented note; `hero` carries a page thesis. |

The `stat`/`barChart`/`columns`/`divider`/`callout` components (catalog v0.1) compose into richer
views such as a dashboard; see `library:dashboardView` in the reference demo. `barChart.bars` is the
one place a container field holds **leaf data** rather than child nodes — a client renders it directly.

`link.view` and `action.verb`/`form.submit.verb` are **verb routes** the client resolves against the
discovery document / data plane; a client SHOULD ignore a reference to a verb it cannot resolve. The
`field` node is the unit of "add a field to the UI": a view that adds one `field` to a `fieldList`
surfaces a new datum with no client change.

### Security model

The catalog is closed and the client is trusted; therefore:

- An untrusted verb composes **only** from the catalog. It cannot emit `<script>`, inline event
  handlers, `javascript:` URLs, or arbitrary tags — there is no node for them.
- The client **escapes every string** and **scheme-checks every URL** (`link`/image sources restricted
  to safe schemes), exactly as [`render-html`](../examples/render-html) sanitizes its output.
- Unknown node types are inert. A newer verb targeting a richer catalog degrades safely on an older
  client.
- A view runs **run-as-caller**, so it can place in the document only data the caller may read; the
  document cannot become a data-exfiltration channel past the object ACLs.

The authoritative catalog implementation is the reference client renderer
([`demo/tabularasa/ui/app.js`](../demo/tabularasa/ui/app.js)); this table documents what a conforming
client agrees to render.

## 5. Discovery

A host advertises support additively (frozen contract preserved):

- `service.features` includes **`presentation-verbs`**.
- A verb descriptor carries **`role: "view"`** when its `produces` is `application/vnd.restact.ui+json`
  and its name is not a reserved accessor/lifecycle name. (`produces` itself already appears in the
  descriptor, so a client can key on either signal.)

A client builds its UI **from discovery**: fetch `GET /.well-known/restact`, take every `role == "view"`
verb, treat the untemplated ones as navigation and the templated ones as per-object views, and render
each by invoking it and interpreting the returned document. The client needs **no built-in knowledge
of the application's domain** — which is what lets a newly deployed view verb appear with no client
edit.

## 6. Relationship to other REST/ACT features

- **`render-html` ([ADR-0023](decisions/0023-object-data-capability.md))** is the precedent: a pure
  function reading object data and returning a typed body. A presentation verb differs only in
  returning a *structured UI tree* a generic client composes, instead of a finished HTML page a
  browser renders — moving the trust boundary from "sanitize the verb's HTML" to "the verb never emits
  HTML."
- **Accessor verbs ([ADR-0031](decisions/0031-object-policy-inheritance-accessors.md))**: a view may be
  named `:get`/`:list` to serve the UI document from the bare-object path.
- **Events/SSE ([ADR-0039](decisions/0039-lifecycle-hooks-and-events.md))**: a catalog-aware client can
  subscribe to an object over SSE and re-invoke the affected views to live-update.
- **Native verbs + embedding ([ADR-0052](decisions/0052-native-verbs-and-embedding-api.md))**: the
  reference client is served by an embedding binary; the demo's book data and views are seeded over the
  ordinary HTTP surface, so the whole demo is standard REST/ACT.

## 7. Out of scope (this draft)

- `Accept`-negotiated representation from *uploaded* verbs (native-only today,
  [ADR-0053](decisions/0053-data-plane-enablers-query-negotiation-binary.md)); a gated `request` WIT
  interface is deferred.
- A versioned, host-extensible catalog registry and a `catalogVersion` in discovery.
- Structurally reshaping fixed third-party clients (e.g. stock Mastodon apps) — impossible without a
  client extension point; views target catalog-aware clients.
