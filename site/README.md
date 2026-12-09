# Website

A dependency-free static site (hand-written HTML/CSS/JS — no build step). The reference host serves
it **same-origin**, so the live playground talks to the API with no CORS setup.

| File | What |
|---|---|
| `index.html` | Landing page: the verb concept (`GET` function / `POST` action), why, how it works, status. |
| `playground.html` + `play.js` | **Live playground** — view the discovery document, deploy a `.wasm` verb, invoke it, and watch the sandbox enforce its limits (`507`/`429`) in real time. |
| `concepts.html`, `why.html`, `use-cases.html`, `uses/`, `demos.html`, `docs.html`, `reference.html`, `history.html` | The other pages, with `reference.js` and `examples/` (the JavaScript and Python sample verbs). |
| `style.css` | The design system (the function/action duality is carried in the palette). |

## View it

```sh
make run                                    # the site + API on :8080 (RESTACT_BUILTIN_SITE=1 RESTACT_SEED_DIRS=examples:site/examples:docs)
open http://localhost:8080/                 # landing page → "Open the playground →"
```

The site is off by default (`RESTACT_BUILTIN_SITE`). The playground panels and the docs page also call the
example verbs and `docs/` objects, so they need the seed bundles (`RESTACT_SEED_DIRS`) and return 404 without them. Run
`make build-all` first for the JavaScript and Python tiers. `make js-test` (`node --test site/play.test.mjs site/reference.test.mjs`) checks the site.

The host serves only a fixed list of pages and assets from `RESTACT_SITE_DIR` (default `site/`), so
there is no path traversal. The in-repo links (`../openapi`, `../examples`, …) resolve when the site is browsed from
the repository (or via any static server rooted there).
