# `render-html` — markdown → HTML, reading object data

This **function** turns Markdown stored in an object's `document` property into a complete,
styled HTML page. It shows how a pure function can use the **object-data capability**
([ADR-0023](../../spec/decisions/0023-object-data-capability.md)) to read the object you call it on.

- The **`plugin-object`** world gives the component the gated `object` interface.
  The function reads `this` object's `document` property with `object::get("document")`.
  Store the Markdown on the object before calling the function. It ignores invocation input.
  You can set the page title with the optional `title` property.
- Deploy once on the `docs` collection (`docs:renderHTML`). Each child inherits the verb,
  so a call to `docs/architecture:renderHTML` renders the architecture document.
- It declares its output media type at deploy (`?produces=text/html`), so the
  invocation response carries `Content-Type: text/html`.

Run the build and the requests below from this example directory. The build requires Rust and cargo-component.

```sh
# build (WASI 0.2 component)
cargo component build --release        # -> target/wasm32-wasip1/release/render_html.wasm
```

The requests assume a local host on port 8080 with authentication off and implicit object binding.
They deploy the function, store a sample page, then fetch the rendered HTML.

To render the repository docs instead, start the host from the repository root with
`RESTACT_SEED_DIRS=examples:docs` after building the component. The manifests load the verb and
documents at startup. To try the sample page on that host, skip the deployment and run the last two requests.

```sh
curl -X POST -H 'Content-Type: application/wasm' --data-binary @target/wasm32-wasip1/release/render_html.wasm \
  'localhost:8080/act/modules?verb=docs:renderHTML&kind=function&produces=text/html&exec=public'
curl -X PUT  -H 'Content-Type: application/json' \
  --data-binary '{"document":"# Hi\n\n**bold**"}' localhost:8080/act/docs/page
curl localhost:8080/act/docs/page:renderHTML        # -> text/html
```

## Notes

- The renderer uses [`pulldown-cmark`](https://github.com/raphlinus/pulldown-cmark) for
  CommonMark plus GFM tables, task lists, strikethrough and footnotes.
- A browser displays the output outside the verb's sandbox. To prevent uploaded documents
  from injecting markup or scripts, the renderer **escapes raw HTML** and **checks link and
  image URLs**. It allows `http`/`https`/`mailto`/`tel`, relative URLs and anchors. It replaces
  a `javascript:`/`data:`/`vbscript:` destination with `#`. The host also sends
  `X-Content-Type-Options: nosniff` and a strict `Content-Security-Policy` on `text/html`
  responses (ADR-0023).
- The component imports only `rest-act:plugin/{host,object,types}` (+ the
  authority-free WASI adapter interfaces); it has no filesystem or network
  access. A verb that did not import `object` could not read any object data.
