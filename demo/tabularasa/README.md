# tabularasa — presentation verbs for REST:ACT

A **generic** REST:ACT client that renders **server-authored UI**. tabularasa knows nothing about
books — or any domain. It discovers *view verbs* from the discovery document and renders whatever
UI documents they return, against a fixed **component catalog** it implements. This is the reference
implementation of **presentation verbs** ([ADR-0056](../../spec/decisions/0056-presentation-verbs.md),
[`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md)).

## The idea

REST:ACT already lets an untrusted client or agent change an application's **functionality**: upload
a sandboxed verb and a new function exists over HTTP. It had no answer for the **presentation** layer.
A **presentation verb** closes that gap with *no protocol change*:

- it is an ordinary `kind=function` verb deployed with `?produces=application/vnd.restact.ui+json`;
- it returns a **UI document** — a JSON tree of components from a fixed catalog (`page`, `grid`,
  `card`, `field`, `fieldList`, `table`, `form`, `action`, `link`, …);
- the **catalog is the trust boundary**: the trusted client renders each component, escaping every
  string and refusing unknown node types, so an untrusted verb can shape the UI but can never inject
  markup, script, or navigation the client didn't sanction.

Because tabularasa builds its navigation **from discovery**, deploying a new view verb — or adding a
field to an existing one — makes it appear with **zero changes to the client**. That is the whole
point: an agent can change both the *functioning* and the *presentation* of an app purely by
`POST /v1/modules`.

## Run it

```sh
# 1. Build the JS runner (the presentation/data verbs are untrusted JavaScript) + run the demo host.
make tabularasa            # = build-js-runner + `cargo run -p tabularasa`  (serves /app on :8080)

# 2. In another shell: seed the book library + its presentation verbs (all over the REST:ACT API).
make tabularasa-seed       # = scripts/seed-library.sh

# 3. Open the generic client.
open http://localhost:8080/app
```

You'll see a **Home** grid of book cards and an **Add Book** form — both rendered from view verbs the
client discovered, not from anything hard-coded. Click a book for its detail view.

### The payoff — change the app from the API layer, no client change

The demo is a **selectable** set of independent, reversible *changes* — apply or revert each and the
open client picks it up on its own (no reload). Each is made with nothing but the REST:ACT deploy +
data surface:

```sh
make tabularasa-demo                        # interactive menu — toggle changes by name
# or drive it directly:
scripts/tabularasa-demo.sh list             # show each change + on/off
scripts/tabularasa-demo.sh apply  ratings dashboard
scripts/tabularasa-demo.sh revert home-banner
scripts/tabularasa-demo.sh apply  all       # / revert all
```

| Change | What it does | How |
|---|---|---|
| `by-series` | a **By Series** table — a new nav tab | deploy a new view verb |
| `dashboard` | the **Library dashboard** — a new nav tab | deploy a new view verb |
| `dash-decades` | add the "titles by decade" chart to the dashboard | data flag |
| `dash-authors` | add the by-author table to the dashboard | data flag |
| `home-banner` | show a banner callout on Home | data |
| `pages` | show a **Pages** field in book detail | data flag |
| `ratings` | **data model + capability**: book ratings — a per-book `:rate` **action verb**, a Rating field + Rate buttons in detail, ★ badges on Home, and a "Top rated" dashboard chart | new verb + data |

The views are **config-driven**: `detailView`/`dashboardView`/`homeView` read flags and data off the
`library` object (`showPages`, `dashDecades`, `capRatings`, …), so most changes are pure *data* edits
the stable verbs react to — and `ratings` additionally deploys a brand-new capability (`:rate`). None
touch the client, and you don't reload. `scripts/tabularasa-test.sh` (`make tabularasa-test`) asserts
apply-all, the `:rate` capability, and full revert-all reversibility as a black-box smoke.

### Live updates (no reload)

The client polls: every ~2.5s it re-checks discovery (so a newly deployed view verb shows up as a new
tab — a control-plane change, not a data-plane event) and re-invokes the current view (so data or
verb-output changes appear), re-rendering only when something actually changed and never while you're
typing in a form. It also refreshes the instant the tab regains focus. This needs no host changes; the
green dot in the top-right indicates it's live.

## How it fits together

| Piece | What |
|---|---|
| `src/main.rs`, `src/ui.rs` | A thin embedding binary (`restactd::run`, ADR-0052) that serves the no-build SPA at `/app`. That's the only Rust — everything else is standard REST:ACT over HTTP. |
| `ui/app.js` | The generic client: discovery-driven nav + the **catalog renderer** (`renderNode`) — the authoritative component catalog and the trust boundary. |
| `verbs/*.js` | The verbs, authored as untrusted JavaScript. Seeded: `homeView`/`detailView`/`addBookView` (presentation) + `addBook` (action) — all **config-driven** (they read flags/data off `library`). Deployed live by the demo: `dashboardView`, `bySeriesView`, and `rate` (the ratings capability action). |

### The component catalog (v0.1)

`page`, `section`, `grid`, `list`, `card`, `field`, `fieldList`, `table`, `text`, `badge`, `link`,
`action`, `form`, and the dashboard set: `stat`, `barChart`, `columns`, `divider`, `callout`. The
catalog is defined by the client renderer (`ui/app.js` `renderNode`) and documented in
[`presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md); a verb composes from it and can never
emit markup. The **bar chart** ("collection shape") is the dashboard's signature.
| `scripts/seed-library.sh` | Seeds book objects + deploys the verbs over `PUT /v1/<obj>` and `POST /v1/modules`. Idempotent. |
| `scripts/tabularasa-demo.sh` | The live add-a-view / add-a-field payoff. |

## Data model

- `library` — a collection object: `{ title, books }` where `books` is a JSON **string** (all object
  property values are strings) holding the denormalized index the collection views read.
- `library/book/<id>` — each book as a real REST:ACT noun (`{ title, author, series, year, pages }`),
  so drill-down / `detailView` reads its own properties and `DELETE`/policy work per object.

`addBook` writes both (the child noun via `object.set-at` and the `library.books` index) so the demo
stays a single source of truth for the list while keeping per-book objects.

## Security & scope notes

- **Anonymous-open by default.** The MVP runs without `RESTACT_JWT_SECRET`, so seeding, deploying, and
  the add-book action are open — the point of the demo is the *presentation* story. Layer auth by
  setting `RESTACT_JWT_SECRET` (then a bearer is required to mutate, M3); run-as-caller scoping of what
  a view may read is already enforced by the host. A demo login/mint route is intentionally left out.
- **The trust boundary is the catalog**, enforced in `ui/app.js`: strings are rendered as text, verb
  routes are pattern-checked before any fetch, and unknown component types render an inert placeholder.
- **Out of scope:** `Accept`-negotiated representation from *uploaded* verbs (native-only today) and
  reshaping *fixed* third-party clients (e.g. stock Mastodon apps — no extension point). See
  [`DEFERRED.md`](../../DEFERRED.md).

## Dev loop

Set `TABULARASA_UI_DIR=demo/tabularasa/ui` to serve the SPA live from disk (edit `ui/*`, reload — no
rebuild), mirroring the host's own site-dir override.
