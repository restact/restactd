---
status: accepted
amends: [52]
summary: >-
  The built-in static site (20 fixed GET routes plus the `repo_doc` working-directory fallback) is off by default. `HostBuilder::with_builtin_site()` turns it on for an embedder, and the stock binary reads `RESTACT_BUILTIN_SITE` in `configure_host()` only. With it off, unmatched paths get the host's ordinary 404.
---
# ADR-0106 — The built-in static site is off by default: `HostBuilder::with_builtin_site()` and `RESTACT_BUILTIN_SITE` turn it on

## Context

- **The reference host's router carries a demo website.** Beside the protocol surface, `build_router` registers the Phase-6 static site: 20 fixed `GET` routes served by `site::site_asset`/`site::use_case_page` from `RESTACT_SITE_DIR` (default `site`). Its `.fallback` is `site::repo_doc`, which serves six top-level directories of the **process's working directory** (`spec/`, `openapi/`, `examples/`, `conformance/`, `wit/`, `docs/`), unauthenticated and with HTML directory listings. Its only purpose is so the static site's `../spec/…`, `../openapi/` links resolve same-origin.
- **Every host gets it, and no embedder can remove it.** `HostBuilder` (ADR-0052) can only *add* native verbs and routes. Custom routes are merged into the same router after the built-ins, and one whose (path, method) pair duplicates a built-in panics at build time with axum's `Overlapping method route`. That panic is deliberate (`docs/building-applications.md`).
- **An embedder needs the site root, and the fallback discloses the working directory.** An embedder serving its own single-page app wants `GET /` and a wildcard like `/ws/{*rest}`, but `register_route("GET", "/")` panics at boot. Separately, running the binary from a checkout makes `GET /docs/` list and serve whatever the working directory holds. The only mitigations without this ADR are operator discipline: a safe working directory and a path-filtering proxy.
- **The stock binary already has a stock-only switch.** `run_default()` is `run(configure_host())`. `configure_host()` reads one environment variable, `RESTACT_DEMO_NATIVE`, via `env_bool` (`1` or `true`, trimmed, case-insensitive, otherwise off), and registers its demo surfaces only when it is set. No embedder calls `configure_host()`, so that variable reaches the stock binary and nothing else.
- **This is an embedding-API question, not a protocol one.** The draft names only these path roots: the well-known discovery URI `/.well-known/restact`; the API root `/v1`; `/operations/` for async operations; and `/openapi.json`, as the conventional target of `service.openapi`. It does not mention `/`, an HTML page or repository documents. The site is reference-host furniture, and a host without it is exactly as conformant.

## Decision

### D1 — Off by default; one builder method turns it on

```rust
// Shape of the builder state (see host/src/lib.rs for the real code).
#[derive(Default, Clone)]
pub struct HostBuilder {
    // … native_verbs, routes, as today …
    builtin_site: bool, // #[derive(Default)] → false: no site
}
impl HostBuilder {
    /// Mount the reference host's built-in static site AND its repo-doc fallback (ADR-0106).
    pub fn with_builtin_site(mut self) -> Self { self.builtin_site = true; self }
}
```

- **Default.** `HostBuilder::new()` and `HostBuilder::default()` build a router with no built-in
  site: none of D3's 20 routes and no `repo_doc` fallback. Unmatched paths get the host's existing
  `not-found` 404 (D4).
- **Shape.** Chainable, consuming and returning `Self` like `register_native_verb` and
  `register_route`. Idempotent, with no argument. Conditional use is
  `if … { b = b.with_builtin_site() }`, which is exactly the form `configure_host()` uses (D2).
  There is no disabling counterpart, because off is the default and nothing needs to turn the
  site off again.
- **The field is named positively (`builtin_site: bool`).** `#[derive(Default)]` gives it
  `false`, which is the correct default, so `HostBuilder` keeps its derived `Default` and
  `Clone` with no hand-written impl. The field's name, its derived default and the documented
  default all agree. That agreement is what
  keeps it hard to break: a later field addition cannot silently flip the default the way a
  forgotten line in a hand-written `impl Default` could.
- **Why this name.** "builtin" separates the host's pages from an embedder's own site (an embedder's
  SPA is a site too). "site" is the code's own word for exactly this surface (`site.rs`,
  `RESTACT_SITE_DIR`, `site/`, the "Static site (Phase 6)" comment), and the fallback belongs to
  it by its own comment. `with_` is the usual Rust builder prefix for switching on an optional
  bundle. `register_` would not fit, because on this builder it means one item at one path.
  Rejected: `with_demo_site` ("demo" already means `RESTACT_DEMO_NATIVE`, `demo/` and `DEMO.md`);
  `builtin_site(bool)` (an opaque `bool` at the call site, and the `false` arm is the default);
  `enable_builtin_site` (same meaning, but not the conventional builder prefix).

### D2 — The stock binary's setting: `RESTACT_BUILTIN_SITE`

- **Where it is read.** `configure_host()` reads `env_bool("RESTACT_BUILTIN_SITE")`. When the
  variable is on, it calls `b = b.with_builtin_site()`. That check sits outside the
  `RESTACT_DEMO_NATIVE` block and does not depend on it; `scripts/demo.sh` simply sets both.
  `run()`, `serve()` and `build_router` never read the variable, so the library stays env-free
  for this switch.
- **Parsing.** The same `env_bool` as `RESTACT_DEMO_NATIVE`: `1` or `true`, trimmed and
  case-insensitive, turns it on. Anything else leaves it off, including `yes`, `on` and a typo, so
  a mistake fails closed.
- **Why `configure_host()` and not `run()`.** An embedder decides its surface in code. If `run()`
  honoured the variable, an operator of an embedding binary could turn back on a working-directory
  disclosure the embedder never asked for. An embedder that registers `GET /` would also panic at
  boot as soon as an operator set the variable. That is a split between two owners, and reading
  the variable only in `configure_host()` makes it impossible. `RESTACT_DEMO_NATIVE` already works this way, and an embedder that wants an env
  switch can wire its own in one line.
- **Why this name.** It pairs one-to-one with the method and the field (`with_builtin_site` /
  `builtin_site` / `RESTACT_BUILTIN_SITE`), so one search finds all three. The house booleans
  name the feature, not the verb: `RESTACT_DEMO_NATIVE`, `RESTACT_MCP`, `RESTACT_ACCESS_LOG`.
  Rejected: `RESTACT_SITE` (reads like a path, next to `RESTACT_SITE_DIR`); `RESTACT_DEMO_SITE`
  (the "demo" clash in D1); `RESTACT_ENABLE_SITE` (no house `ENABLE_` prefix; the one
  verb-prefixed boolean, `RESTACT_DISABLE_EVENTS`, is a kill switch).
- **`RESTACT_SITE_DIR` alone does not turn the site on.** There are four reasons:
  - The setting must be explicit.
  - The variable has a second consumer that has nothing to do with HTTP. The startup bootstrap
    pre-deploys `RESTACT_SITE_DIR/examples` as example verbs in every
    host, whether or not the site is on. An operator who moves the example verbs would otherwise
    publish twenty HTTP routes without meaning to.
  - The repo-doc half never reads `RESTACT_SITE_DIR`; it serves the working directory. An implied
    switch would open a working-directory disclosure through a variable that names a different
    directory.
  - A surface switch implied by a path is invisible in a deployment diff.

  `RESTACT_SITE_DIR` keeps its meaning: where the site's files are read from when the site is on,
  and where the bootstrap finds example verbs in every host.
- **No CLI flag.** The binary has no argument parser (`main.rs` calls `run_default()`),
  and every operator setting is an environment variable.

### D3 — What the switch governs: exactly the site

When the switch is off (the default), the router registers none of these 20 `GET` routes (axum's
`get` also answers `HEAD` on each). With `with_builtin_site()` it registers exactly these routes,
exactly as today:

| Kind | Paths |
|---|---|
| pages | `/`, `/index.html`, `/playground.html`, `/why.html`, `/concepts.html`, `/demos.html`, `/docs.html`, `/use-cases.html`, `/history.html`, `/reference.html` |
| use-case pages | `/uses/{name}` |
| assets | `/style.css`, `/play.js`, `/reference.js` |
| example sources | `/examples/hello.js`, `/examples/whoami.js`, `/examples/counter.js`, `/examples/hello.py`, `/examples/whoami.py`, `/examples/counter.py` |

The same switch decides whether `repo_doc` is installed as the fallback (D4). With the switch on,
the router is byte-identical to today's. One switch governs both halves because they are one
feature: repo docs exist only to resolve the site's links, and the disclosure half is the more
dangerous one. Two switches would add two meaningless states: a site with broken links, or no site
with disclosed docs. By default the freed paths are ordinary custom-route territory, so
`register_route("GET", "/")` does not collide. With the site on, registering a site path still
panics, and the collision panic still applies to every route in D5.

### D4 — Unmatched paths get the host's existing 404

With the site off, the fallback answers `404` with `Content-Type: application/problem+json` and the
body from `problem(NOT_FOUND, "not-found", "no resource at {path}", path)`:
`{"type":"about:blank","title":"Not Found","status":404,"detail":"no resource at /x","restact_code":"not-found","restact_verb":""}`
(`colon_verb` makes `restact_verb` non-empty only for a colon-bearing path, as today). This is
byte-for-byte what `repo_doc` already returns for any path outside its safelist (e.g. `GET /src/main.rs`), so a client cannot tell "site off" from "no such resource". The
implementation lifts that closure into one named `site::not_found(uri)`, shared by
`repo_doc`'s refusals and the site-less fallback, so the two cannot drift. Like `repo_doc`, the
fallback accepts any method.

One status changes on a default host: a site path requested with the wrong method
(`POST /index.html`) gets `404` instead of `405`, because no route matches the path any more. If
an embedder registers `GET /`, then `POST /` is `405`, as for any custom route. With the site on,
`POST /index.html` is still `405`.

### D5 — What stays, regardless

Everything else `build_router` mounts is unchanged in both modes:

- the probes `/healthz` (in `site.rs`, but an operations probe) and `/readyz`;
- `/.well-known/restact` and `/openapi.json`;
- `/v1` (GET, OPTIONS), `/v1/modules`, `/v1/tokens/sub`, and `/v1/{*path}` with all seven methods
  (object data, invocation, the management plane, SSE subscribe);
- `/v1/schedules[/{id}]`, `/v1/subscriptions[/{id}]` and `/operations[/{id}]`;
- `/admin/reset` and `/admin/checkpoint`, which still 404 when unconfigured;
- the `/mcp` facet when `RESTACT_MCP` enables it;
- the embedder's custom routes;
- every layer: the `http.server` span, the body limit and CORS.

The example-verb bootstrap is also unchanged. It still reads `RESTACT_SITE_DIR/examples`
in both modes, because those are seeded verbs, not HTTP surface. The
stock binary's only change is D2's one variable.

### D6 — Determinism

The switch is builder state. An embedder fixes it in code. The stock binary derives it from the
environment in `configure_host()`, which ADR-0052 allows; `RESTACT_DEMO_NATIVE` already does the
same. A `RESTACT_WORKER` re-exec inherits the environment and re-runs the same `configure_host()`,
but the switch has no effect there anyway: `run` branches to `run_worker`, which
only applies native verbs. The router is built only in `serve`. ADR-0052's "construct the builder identically" rule therefore costs
nothing, and `Clone` carries the field.

### D7 — Observability, and where the switch lives

**Spans.** The site-less fallback sits where `.fallback(repo_doc)` sits, before the router-wide `http_server_span_middleware` layer. An unmatched path therefore still gets exactly one `http.server` span with no `http.route` (ADR-0100 D4), and an embedder route at `/` records `http.route="/"`. No new span, event, target, metric or route-template cardinality. Neither mode adds a boot-log line or field, because ADR-0100 pins the boot line's fields.

**How the switch reaches the router.** `build_router(state, custom_routes)` keeps its signature for its test call sites. It is a wrapper over `build_router_with(state, custom_routes, builtin_site)` that passes **`false`**, so tests exercise the production default. Only `serve` passes the builder's field. The field does not travel through `AppState`: nothing reads it at runtime. The 20 routes live in `site::site_routes()`, merged only when the site is on, before the custom-route loop, so collisions on a site-on builder still panic at the same point. The same field chooses the fallback.

## Dependants

- **Opt-in.** `make run`, `make run-release`, `make docker-run` and `scripts/demo.sh` set `RESTACT_BUILTIN_SITE=1`.
- **Follows the default.** The `Dockerfile` does not bake the variable, so the published image serves no site unless run with `-e RESTACT_BUILTIN_SITE=1`. The docs that describe the site (`README.md`, `docs/`, the lock-pinned cheat-sheets) say how to turn it on.
- **Needs no change.** Router and integration tests, the MCP facet (mounted independently of the switch), the verbsmith bridge, the example-verb bootstrap, and the compose healthchecks request no site or repo-doc path.

## Alternatives rejected

- **Keep the site on by default and add `without_builtin_site()`.** It left the working-directory disclosure on for every embedder that did
  not know to opt out, and the safe state needed a call. It did avoid changing any existing
  caller's behaviour, and this decision gives up that benefit (see Consequences).
- **Off in the library, on in the stock binary** (`configure_host()` enables the site unless
  `RESTACT_BUILTIN_SITE=0`). This would have kept the first-run experience of
  `cargo run -p restact-host` unchanged. But the stock binary is the form operators run. The binary and its image would keep the disclosure on by
  default, which is exactly what this decision turns off.
- **Honour `RESTACT_BUILTIN_SITE` in `run()` for every embedder.** Rejected in D2: it lets an
  operator re-open an embedder's working directory, and it makes an embedder's `GET /` panic at
  boot.
- **Let `RESTACT_SITE_DIR` imply the site.** Rejected in D2.
- **Move the site out of the library into `configure_host()` via `register_route`.** This would
  leave the library with no demo website code at all. But `register_route` cannot express a
  fallback, so `repo_doc` would need a new hook. The async site handlers would have to be rewritten
  into the synchronous `RouteHandler` shape. This decision keeps the site code in the library behind the switch: the handlers
  stay as they are, and the switch only chooses whether the site block and the `repo_doc` fallback
  are merged. The cost is that the library still ships the site handlers and a working-directory
  file server, unmounted by default.
- **Let `register_route` override a built-in.** The panic is deliberate: a silent override lets a
  typo or a dependency shadow `/.well-known/restact` or `/openapi.json` unnoticed. It would also
  leave the other 19 pages and the repo-doc disclosure in place.
- **A general `register_fallback(handler)` hook.** No consumer needs one. A known embedder registers
  exact routes plus its own wildcard, and wants unknown paths to 404. A hook would
  also have to settle, with nothing to test against, whether it replaces `repo_doc` on a site-on
  host, how it meets `/v1/{*path}`, and what its span looks like. It stays possible later as an
  addition that composes with this switch.
- **Two switches (pages vs repo docs)** (D3), and **a rewriting proxy in front**. With a proxy, the
  port would still serve repo docs to anyone who reaches it directly. A proxy is good defence in
  depth, not the fix.

## Tests

Pinned by `host/tests/adr0106_builtin_site_env.rs` and the router tests beside `register_route`.

## Consequences

- **Gains.** The working-directory disclosure is off in every host unless someone asks for it,
  whether that host is an embedder, the stock binary or the image. An embedder owns `/` and every
  site path with no call at all. One variable and one
  method turn the site back on, byte-identical to today.
- **Costs.**
  - **It changes the default for everyone.** An embedder or operator that relied on the site gets
    `404`s at `/` and on repo-doc paths after upgrading. Nothing warns at boot (D7). This is
    acceptable on the churnable `0.x` surface.
  - **The first run changes.** A bare `cargo run -p restact-host` or `docker run` now shows no
    playground, so the quick-start docs have to say how to turn it on.
  - **Methods.** On a default host, a wrong-method request to a site path gets `404` where it used
    to get `405`.
  - **Surface.** `HostBuilder` gains a third method, and there is one more router mode to test.
  - **Still one switch.** An embedder cannot keep the pages without the repo docs, or the reverse.
  - **Leftover code.** The library still ships the site handlers, unmounted by default.
- **Not decided here.**
  - `register_route` panics only on an exact (path, method) duplicate. A *static* embedder path
    under `/v1/` (e.g. `/v1/x`) does not collide with `/v1/{*path}` and silently shadows object
    `x`, as `/v1/modules` does by design. This is older than this ADR and unchanged by it
    (restact#199).
- **Relation to other records.**
  - Amends ADR-0052 (frontmatter): its Phase-2 hook list gains a method; the default builder's router no longer
    includes the Phase-6 site; and `configure_host()` gains a second stock-only variable beside
    `RESTACT_DEMO_NATIVE`.
  - ADR-0022 decision 7 (SEC-H4, the `repo_doc` documentation allowlist) still governs `repo_doc`
    whenever the site is on.
  - ADR-0054 already calls `repo_doc` a "dev-mode" fallback; that is now literally true.
  - No WIT, OpenAPI, discovery, feature-token or draft change.
