# Website

A dependency-free static site (hand-written HTML/CSS/JS — no build step). The reference host serves
it **same-origin**, so the live playground talks to the API with no CORS setup.

| File | What |
|---|---|
| `index.html` | Landing page: the verb concept (`GET` function / `POST` action), why, how it works, status. |
| `playground.html` + `play.js` | **Live playground** — view the discovery document, deploy a `.wasm` verb, invoke it, and watch the sandbox enforce its limits (`507`/`429`) in real time. |
| `style.css` | The design system (the function/action duality is carried in the palette). |

## View it

```sh
RESTACT_BUILTIN_SITE=1 cargo run -p restactd   # serves the site + API on :8080 (ADR-0106; off by default)
open http://localhost:8080/                        # landing page → "Open the playground →"
```

The host serves only the four fixed assets above (`RESTACT_SITE_DIR`, default `site/`) — no path
traversal. The in-repo doc links (`../spec`, `../openapi`, …) resolve when the site is browsed from
the repository (or via any static server rooted there).

## Next

- Embed the [specification](https://github.com/stackumi/restact-specs/blob/main/draft-byrd-restact-protocol-00.md) and the `x-restact`
  extension reference.
- A "write your first verb in Rust" tutorial built from [`sdk/`](../sdk/) + [`examples/`](../examples/).
- The flagship **profile-interaction** narrative (depends on the deferred events/triggers feature).
- Build tooling / a reserved domain, if the project goes public.
