# `render-html` — markdown → HTML, reading object data

A pure **function** verb that renders the bound object's stored `document`
(Markdown) to a complete styled HTML page. It is the reference consumer of the
**object-data capability** ([ADR-0023](../../spec/decisions/0023-object-data-capability.md)):

- It targets the **`plugin-object`** world, so it imports the gated `object`
  interface and reads `this`'s `document` property via `object::get("document")`
  — it does **not** receive the markdown as invocation input. (A `title`
  property, if present, sets the page title.)
- It is deployed on the `docs` collection (`docs:renderHTML`) and resolves to
  every child (`docs/architecture:renderHTML`, …) through the inheritance walk.
- It declares its output media type at deploy (`?produces=text/html`), so the
  invocation response carries `Content-Type: text/html`.

```sh
# build (WASI 0.2 component)
cargo component build --release        # -> target/wasm32-wasip1/release/render_html.wasm
```

Deploy + drive it over the API (or just run the host with `RESTACT_SEED_DIRS=examples:docs`, whose
manifests do this at boot):

```sh
curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip1/release/render_html.wasm \
  'localhost:8080/act/modules?verb=docs:renderHTML&kind=function&produces=text/html&exec=public'
curl -X PUT  -H 'Content-Type: application/json' \
  --data-binary '{"document":"# Hi\n\n**bold**"}' localhost:8080/act/docs/page
curl localhost:8080/act/docs/page:renderHTML        # -> text/html
```

## Notes

- Uses [`pulldown-cmark`](https://github.com/raphlinus/pulldown-cmark) (CommonMark
  + GFM tables, task lists, strikethrough, footnotes). **Raw HTML in a document
  is escaped, never passed through**, and **link/image URL schemes are
  allow-listed** (`http`/`https`/`mailto`/`tel` and relative/anchor; a
  `javascript:`/`data:`/`vbscript:` destination becomes `#`) — the verb is
  sandboxed, but its *output* is injected into a page, so an uploaded document
  must not be able to inject markup, scripts, or script-bearing URLs. The host
  additionally sends `X-Content-Type-Options: nosniff` and a strict
  `Content-Security-Policy` on `text/html` responses (defense in depth; ADR-0023).
- The component imports only `rest-act:plugin/{host,object,types}` (+ the
  authority-free WASI adapter interfaces); it has no filesystem or network
  access. A verb that did not import `object` could not read any object data.
