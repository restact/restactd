# ADR-0106 — The built-in static site is off by default: `HostBuilder::with_builtin_site()` and `RESTACT_BUILTIN_SITE` turn it on

- Status: Accepted (2026-09-28) — implemented in the same-dated PR: `HostBuilder::with_builtin_site()`,
  `RESTACT_BUILTIN_SITE`, `build_router_with`'s D7 split, and the migration list's opt-in/doc sites
- Date: 2026-09-28

## Context

- **The reference host's router carries a demo website.** Beside the protocol surface,
  `build_router` (`host/src/lib.rs:1514`) registers the Phase-6 static site: 20 fixed `GET` routes
  (`lib.rs:1522-1605`) served by `site::site_asset`/`site::use_case_page` from `RESTACT_SITE_DIR`
  (default `site`). Its `.fallback` (`lib.rs:1689`) is `site::repo_doc` (`host/src/site.rs:58`),
  which serves six top-level directories of the **process's working directory** (`spec/`,
  `openapi/`, `examples/`, `conformance/`, `wit/`, `docs/`), unauthenticated and with HTML
  directory listings. Its own comment gives its only purpose: "so the static site's `../spec/…`,
  `../openapi/`, etc. links resolve same-origin" (`lib.rs:1680-1683`).
- **Every host gets it, and no embedder can remove it.** `HostBuilder` (`lib.rs:595-670`,
  ADR-0052) can only *add* native verbs and routes. Custom routes are merged into the same router
  after the built-ins (`lib.rs:1696-1698`), and one whose (path, method) pair duplicates a built-in
  panics at build time with axum's `Overlapping method route`. That panic is deliberate
  (`lib.rs:1693-1695`, `docs/building-applications.md:182-183`).
- **The consumer's ask.** `cognitivegears/tabularasa` embeds `restact-host` and serves its
  single-page app under `/app`. It wants the SPA at the site root (`GET /`, `/ws/{*rest}`,
  `/app.js`, `/app.css`, `/config`), but `register_route("GET", "/")` panics at boot. Its operator
  runbook separately calls the fallback a disclosure trap: run the binary from a checkout and
  `GET /docs/` lists and serves the consumer's own plans and notes (tabularasa `docs/deploy.md`,
  "Working directory: this one bites"). The only mitigations today are operator discipline: a
  safe working directory and a path-filtering proxy.
- **The owner's ruling.** The first draft of this ADR (commit `9e8a7e9`) kept the site on and
  added a subtraction, `without_builtin_site()`. Chris, owner of both repositories, ruled on
  2026-09-28: "Make the restact host built-in demo website off by default, with the setting to
  enable it." This revision inverts the default and approves the rest of the draft as written.
- **The stock binary already has a stock-only switch.** `run_default()` is `run(configure_host())`
  (`lib.rs:894-896`). `configure_host()` (`lib.rs:685`) reads one environment variable,
  `RESTACT_DEMO_NATIVE`, via `env_bool` (`lib.rs:1899-1906`: `1` or `true`, trimmed,
  case-insensitive, otherwise off), and registers its demo surfaces only when it is set. No
  embedder calls `configure_host()`, so that variable reaches the stock binary and nothing else.
- **This is an embedding-API question, not a protocol one.** The draft
  (`spec/draft-byrd-restact-protocol-00.md`) names only these path roots: the well-known discovery
  URI `/.well-known/restact` (§Discovery `:1606-1607`, IANA `:1708`); the API root `/v1` (`:324`,
  `:1137`), which catalog clients resolve as "discovery base + `/v1/` + path"
  (`spec/presentation-verbs.md:86`); `/operations/` for async operations (`:1358`); and
  `/openapi.json`, as the conventional target of `service.openapi` (`:1625`). Neither document
  mentions `/`, an HTML page or repository documents. The site is reference-host furniture, and a
  host without it is exactly as conformant.

## Decision

### D1 — Off by default; one builder method turns it on

```rust
// Illustrative only — the implementer owns the real code.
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
  `false`, which is now the correct default, so `HostBuilder` keeps its derived `Default` and
  `Clone` with no hand-written impl. The first draft named the field negatively
  (`omit_builtin_site`) only so that the derive would keep the site on. Under the ruling, the
  field's name, its derived default and the documented default all agree. That agreement is what
  keeps it hard to break: a later field addition cannot silently flip the default the way a
  forgotten line in a hand-written `impl Default` could.
- **Why this name.** "builtin" separates the host's pages from an embedder's own site (tabularasa's
  SPA is a site too). "site" is the code's own word for exactly this surface (`site.rs`,
  `RESTACT_SITE_DIR`, `site/`, the "Static site (Phase 6)" comment), and the fallback belongs to
  it by its own comment. `with_` is the usual Rust builder prefix for switching on an optional
  bundle. `register_` would not fit, because on this builder it means one item at one path.
  Rejected: `with_demo_site` ("demo" already means `RESTACT_DEMO_NATIVE`, `demo/` and `DEMO.md`);
  `builtin_site(bool)` (an opaque `bool` at the call site, and the `false` arm is the default);
  `enable_builtin_site` (same meaning, but not the conventional builder prefix).
- **The first draft's `without_builtin_site()` is withdrawn.** It was never implemented or
  released, so no compatibility no-op is kept.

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
  boot as soon as an operator set the variable. That is the split between two owners that the
  first draft rejected as an env gate, and reading the variable only in `configure_host()` makes
  it impossible. `RESTACT_DEMO_NATIVE` already works this way, and an embedder that wants an env
  switch can wire its own in one line.
- **Why this name.** It pairs one-to-one with the method and the field (`with_builtin_site` /
  `builtin_site` / `RESTACT_BUILTIN_SITE`), so one search finds all three. The house booleans
  name the feature, not the verb: `RESTACT_DEMO_NATIVE`, `RESTACT_MCP`, `RESTACT_ACCESS_LOG`.
  Rejected: `RESTACT_SITE` (reads like a path, next to `RESTACT_SITE_DIR`); `RESTACT_DEMO_SITE`
  (the "demo" clash in D1); `RESTACT_ENABLE_SITE` (no house `ENABLE_` prefix; the one
  verb-prefixed boolean, `RESTACT_DISABLE_EVENTS`, is a kill switch).
- **`RESTACT_SITE_DIR` alone does not turn the site on.** There are four reasons:
  - The ruling asks for an explicit setting.
  - The variable has a second consumer that has nothing to do with HTTP. The startup bootstrap
    pre-deploys `RESTACT_SITE_DIR/examples` as example verbs (`bootstrap.rs:399-401`) in every
    host, whether or not the site is on. An operator who moves the example verbs would otherwise
    publish twenty HTTP routes without meaning to.
  - The repo-doc half never reads `RESTACT_SITE_DIR`; it serves the working directory. An implied
    switch would open a working-directory disclosure through a variable that names a different
    directory.
  - A surface switch implied by a path is invisible in a deployment diff.

  `RESTACT_SITE_DIR` keeps its meaning: where the site's files are read from when the site is on,
  and where the bootstrap finds example verbs in every host.
- **No CLI flag.** The binary has no argument parser (`host/src/main.rs` calls `run_default()`),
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
byte-for-byte what `repo_doc` already returns for any path outside its safelist (`site.rs:63-70`,
e.g. `GET /src/main.rs`), so a client cannot tell "site off" from "no such resource". The
implementation should lift that closure into one named `site::not_found(uri)`, shared by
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
- the `/mcp` facet when `RESTACT_MCP` enables it (`lib.rs:1703`);
- the embedder's custom routes;
- every layer: the `http.server` span, the body limit and CORS.

The example-verb bootstrap is also unchanged. It still reads `RESTACT_SITE_DIR/examples`
(`bootstrap.rs:399-401`) in both modes, because those are seeded verbs, not HTTP surface. The
stock binary's only change is D2's one variable.

### D6 — Determinism

The switch is builder state. An embedder fixes it in code. The stock binary derives it from the
environment in `configure_host()`, which ADR-0052 allows; `RESTACT_DEMO_NATIVE` already does the
same. A `RESTACT_WORKER` re-exec inherits the environment and re-runs the same `configure_host()`,
but the switch has no effect there anyway: `run` branches to `run_worker` (`lib.rs:968-971`), which
only calls `builder.apply(&exec)` for native verbs (`lib.rs:2241`). The router is built only in
`serve` (`lib.rs:1404`). ADR-0052's "construct the builder identically" rule therefore costs
nothing, and `Clone` carries the field.

### D7 — Observability, and the shape of the diff

**Spans.** The site-less fallback sits where `.fallback(repo_doc)` sits, before the router-wide
`http_server_span_middleware` layer (`lib.rs:1705-1718`); axum applies `Router::layer` to the
routes and fallback added before it. An unmatched path therefore still gets exactly one
`http.server` span with no `http.route` (ADR-0100 D4, pinned at `spans_tests.rs:323`), and an
embedder route at `/` records `http.route="/"`. No new span, event, target, metric or
route-template cardinality. Neither mode adds a boot-log line or field, because ADR-0100 pins the
boot line's fields and stage C is editing it.

**Diff shape.** ADR-0100 stage C (C.8 traceparent, C.9 metrics) is editing the same function, so
this diff must stay small and easy to rebase:

- **How the switch reaches the router.** `build_router(state, custom_routes)` keeps its signature
  for its nine test call sites (`http_tests` ×6, `spans_tests` ×2, `mcp_facet` ×1). It becomes a
  wrapper over a new internal `build_router_with(state, custom_routes, builtin_site)` that passes
  **`false`**, so those tests exercise the production default. Only `serve` passes the builder's
  field, read through a one-line accessor that the tests share. The field does not travel
  through `AppState`: nothing reads it at runtime, and that struct's four literals are the
  likeliest thing C.9 extends.
- **Where the site routes go.** The 20 routes move, as one contiguous block, into a `site.rs`
  helper that returns a `Router<Arc<AppState>>`. `build_router_with` merges it only when the site
  is on, before the custom-route loop, so collisions on a site-on builder still panic at the same
  point. The same field chooses the fallback. The span layer, custom-route loop and MCP mount are
  not edited. The async site handlers stay as they are.

## Migration: every dependant of the site, and what it does

Found with `rg -n '"/(index|playground|why|concepts|demos|docs|use-cases|history|reference)\.html"|"/examples/|"/uses/|repo_doc|RESTACT_SITE_DIR' --glob '!target'`,
plus searches for requests to `/`, to site pages and to repo-doc paths in `scripts/`, `mcp/scripts/`,
`conformance/`, `host/tests/`, `.github/`, the `Makefile` and the docs. Each item below either
opts in, calls the method, or changes its text or expectation, or is checked and needs no change.

**Opts in (sets `RESTACT_BUILTIN_SITE=1`):**

1. **Stock binary.** `configure_host()` (`lib.rs:685`) gains the D2 read. Its doc comment
   (`lib.rs:672-684`) and `run_default`'s (`lib.rs:891-893`) name the new switch.
2. **`scripts/demo.sh`.** The launch line (`:55`) becomes
   `RESTACT_BUILTIN_SITE=1 RESTACT_DEMO_NATIVE=1 …`. The script opens `$BASE/demos.html` and
   prints the site and playground URLs (`:85`, `:94`).
3. **`Makefile` `run` and `run-release`** (`:62-67`). Both prefix `RESTACT_BUILTIN_SITE=1`. These
   are the documented "try it" targets (`docs/getting-started.md:38`), and the playground is the
   repo's build-and-test loop. A bare `cargo run -p restact-host` follows the default and has no
   site.
4. **`Makefile` `docker-run` and `docker-run-d`** (`:329-334`). Both pass
   `-e RESTACT_BUILTIN_SITE=1`, for parity with `make run`, which getting-started says "does the
   same".

**Follows the new default (text or comment change only):**

5. **`Dockerfile`.** The image does not bake the variable: it follows the binary's default, which
   is what the ruling asks for. The header comment (`:5-9`), the COPY comment (`:128-129`) and the
   WORKDIR comment (`:160`) say the site and repo docs are served only with
   `docker run -e RESTACT_BUILTIN_SITE=1`. The COPYs stay: `site/examples` and `docs/` feed the
   bootstrap in both modes, and the rest exist for the opt-in site.
6. **`scripts/seed-docs.sh:46`.** The hint names `$B/docs.html`, so it adds "(with
   `RESTACT_BUILTIN_SITE=1`)". `/v1/docs/architecture` works in both modes.
7. **Docs (not lock-pinned).**
   - `README.md`: `:63` (quick-start comment), `:120` (the `site/` row) and `:144` (the
     `/docs.html` link).
   - `CLAUDE.md`: `:77` (command comment) and the environment list near `:179` (add the variable).
   - `docs/getting-started.md:35` and `docs/development.md:61`: "serves the site + API" becomes
     "serves the API; `make run` adds the site".
   - `host/README.md`: `:8`, `:14`, and the `:29` table, which gains a row.
   - `site/README.md:15-21`: the "View it" recipe sets the variable.
   - `examples/README.md:31`: `/docs.html` needs the site.
   - `docs/architecture.md`: `:23`, and `:34` in the diagram, where "static site, in-repo docs"
     is marked opt-in.
8. **Docs (lock-pinned in `plugins/tools/sources.lock`).**
   - `docs/http-api.md:7-8` and `:413-414`: the site and in-repo-docs rows are marked opt-in.
   - `docs/configuration.md`: the `:14` `RESTACT_SITE_DIR` row gets D2's two meanings, and a new
     `RESTACT_BUILTIN_SITE` row is added, marked "stock `restact-host` binary only; an embedding
     binary uses `HostBuilder::with_builtin_site()`".
   - `docs/building-applications.md` §`HostBuilder`: it documents the method, amends "embedding
     only *adds* native verbs and routes" (`:78`), and says "(path, method)" in the collision
     sentence (`:182-183`), adding that the site's paths are free unless the site is on.

   Their vendored copies change in the same change:
   - `plugins/restact-builder/skills/restact-embed-host`: `SKILL.md:54` and `:107`, and
     `references/hostbuilder.md` §"Custom routes".
   - `plugins/restact-builder/skills/restact-host-config-deploy/references/config-cheatsheet.md`:
     `:15`, plus a new row beside `:109`.
   - `…/references/docker-postgres.md:17`: "repo docs resolve" applies only with the site on.

   The same change then re-blesses the lock with `./plugins/tools/sync-vendored.sh --update-lock`,
   or `make plugins-check` fails.

**Checked, no change:**

9. **Unit and router tests.** The nine `build_router` call sites get the site-off default. None
   requests `/`, a page, `/uses/*`, `/examples/*` or a repo-doc path. The only unmatched-path
   request, `spans_tests.rs`'s `/totally-bogus-unregistered-path-xyz`, gets a 404 in both modes.
   `site.rs`'s handler tests call `site_asset`, `use_case_page` and `repo_doc` directly, not
   through the router.
10. **`host/tests/*` integration tests.** They spawn the stock binary and never request a site
    path. They set or scrub `RESTACT_SITE_DIR` for the example bootstrap, which is independent of
    the switch: `adr0100_b6_c7a_secrets_bootstrap.rs` ×6, and the env-scrub lists in
    `adr0100_b6_c7b_final_sites.rs:231` and `adr0100_b6_sec_log_hygiene.rs:184`.
11. **Other test surfaces.** None of these requests a site or repo-doc path: the black-box
    `scripts/*-test.sh` legs, `scripts/spike-smoke.sh`, `mcp/scripts/*`, the conformance suite
    (`conformance/`), `scripts/plugins-e2e.sh`, `site/play.test.mjs` (which reads files from disk),
    and the `.github/workflows/` jobs (`ci.yml`, `docker.yml`, `release.yml`).
12. **The MCP facet.** `/mcp` (`mcp_facet::mount`) is mounted independently of the switch.
13. **The verbsmith bridge (`mcp/`).** It speaks to `/v1`, `/.well-known/restact` and
    `/openapi.json` only. Its OpenAPI resource comes from `VERBSMITH_OPENAPI`, not from a repo-doc
    path.
14. **The example-verb bootstrap.** `bootstrap.rs:399-401` reads the directory, not the router
    (D5).
15. **`demo/tabularasa`.** This in-repo embedder calls `HostBuilder::new()` and registers only
    `/app` and `/app/{*rest}`. It never used the site. `/` becomes a 404, and its README never
    points there.
16. **`DEMO.md`.** Every command is a `curl` against `/healthz`, discovery, `/openapi.json` or
    `/v1`.
17. **`docker-compose.postgres.yml` and `docker-compose.openbao.yml`.** Their healthcheck is
    `/healthz`, and "hit node A on :8080" means API use. They stay site-off and unedited, so the
    lock is untouched for the postgres file.

**Outside restact:**

18. **`cognitivegears/tabularasa`** embeds via `restact_host::run(build_host_builder())`. It needs
    no call, because the default is the site-off state it asked for, and `RESTACT_BUILTIN_SITE`
    has no effect on its binary (D2). At its pin bump it:
    - retires `docs/deploy.md` §"Working directory: this one bites" (`:197-215`) and the
      `RESTACT_SITE_DIR` row's rationale (`:327`), since its binary no longer serves the working
      directory;
    - keeps its `check-deploy` guard on `RESTACT_SITE_DIR`, which the example bootstrap still
      reads;
    - may now register `GET /`, as separate work;
    - records the bump in its own `docs/host-changes.md`.
19. **`stackcraft`** is not an embedder. Its only `restact-host` mentions are CI-runner notes
    (`infra/arc/README.md`, `infra/arc/values-restact.yaml`).
20. **Hosted deployments: none found.** The repository is private, GitHub Pages is not enabled
    (the Pages API returns 404), and there is no fly, render, netlify, Pages or Kubernetes config
    in the tree. The only distributed artifact is the private GHCR image published on version tags
    (`.github/workflows/docker.yml`). After this change it serves no site unless run with
    `-e RESTACT_BUILTIN_SITE=1`. Any out-of-tree instance of the stock binary or image that relies
    on the site must set the variable; none is known.

## Alternatives rejected

- **Keep the site on by default and add `without_builtin_site()`.** This was the first draft,
  overruled on 2026-09-28. It left the working-directory disclosure on for every embedder that did
  not know to opt out, and the safe state needed a call. It did avoid changing any existing
  caller's behaviour, and this decision gives up that benefit (see Consequences).
- **Off in the library, on in the stock binary** (`configure_host()` enables the site unless
  `RESTACT_BUILTIN_SITE=0`). This would have kept the first-run experience of
  `cargo run -p restact-host` unchanged. But the ruling names the restact host, and the stock
  binary is the form operators run. The binary and its image would keep the disclosure on by
  default, which is exactly what the ruling turns off.
- **Honour `RESTACT_BUILTIN_SITE` in `run()` for every embedder.** Rejected in D2: it lets an
  operator re-open an embedder's working directory, and it makes an embedder's `GET /` panic at
  boot.
- **Let `RESTACT_SITE_DIR` imply the site.** Rejected in D2.
- **Move the site out of the library into `configure_host()` via `register_route`.** This would
  leave the library with no demo website code at all. But `register_route` cannot express a
  fallback, so `repo_doc` would need a new hook. The async site handlers would have to be rewritten
  into the synchronous `RouteHandler` shape, and the diff in the file stage C is editing would be
  much larger. This decision keeps the site code in the library behind the switch: the handlers
  stay as they are, and the switch only chooses whether the site block and the `repo_doc` fallback
  are merged. The cost is that the library still ships the site handlers and a working-directory
  file server, unmounted by default.
- **Let `register_route` override a built-in.** The panic is deliberate: a silent override lets a
  typo or a dependency shadow `/.well-known/restact` or `/openapi.json` unnoticed. It would also
  leave the other 19 pages and the repo-doc disclosure in place.
- **A general `register_fallback(handler)` hook.** No consumer needs one. tabularasa registers
  exact routes plus its own `/ws/{*rest}` wildcard, and wants unknown paths to 404. A hook would
  also have to settle, with nothing to test against, whether it replaces `repo_doc` on a site-on
  host, how it meets `/v1/{*path}`, and what its span looks like. It stays possible later as an
  addition that composes with this switch.
- **Two switches (pages vs repo docs)** (D3), and **a rewriting proxy in front**. With a proxy, the
  port would still serve repo docs to anyone who reaches it directly. A proxy is good defence in
  depth, not the fix.

## Test plan (TDD step — tests first)

Step 0 is a characterization pin, written and green on the unchanged tree **before** the flip.
Every other step is a failing test until the change lands. Router-level tests go next to the
existing `register_route` test (`http_tests.rs:5581`). They use the working directory at the repo
root, set the same way as `site.rs`'s `repo_doc` test (same value, so the two cannot disagree).

0. **The opt-in restores today exactly.** A fixed request list, sent to today's router:
   - `GET` `/`, `/playground.html`, `/uses/mud.html`, `/style.css`, `/examples/hello.js`;
   - `HEAD /`;
   - `GET /wit/world.wit` and the `/openapi` listing;
   - `GET /src/main.rs` (refused);
   - `POST /index.html` (405).

   It records status, `Content-Type` and a body digest. The flip then points the same test at
   `with_builtin_site()` without editing its expectations.
1. **Default has no site.** For `HostBuilder::new()` and `HostBuilder::default()`, with the switch
   read through the accessor `serve` uses: `GET /` is `404` with detail `no resource at /`.
2. **Every site path 404s by default.** Table-driven over D3's exact 20 paths, with a concrete
   `/uses/{name}`: each returns `404` with detail `no resource at <path>`. As a paired control,
   under `with_builtin_site()` each is answered by the site handler (`200`, or that handler's own
   `site asset …`/`no page …` detail, never `no resource at`). This proves the table names real
   routes.
3. **No repo-doc disclosure by default.** For each safelisted directory, one file and the listing:
   the default router returns `404` without the file's content. The site-on router returns `200`
   (positive control: the fixture can disclose).
4. **`GET /` is free by default.** `register_route("GET", "/")` on a default builder builds
   without a panic and serves the embedder's body. As a paired control, the same registration
   with `with_builtin_site()` panics with `Overlapping method route` (`#[should_panic]`), proving
   the test reaches the collision.
5. **404 shape identity.** Default `GET /nope` equals site-on `GET /src/main.rs` in status,
   `Content-Type` and body bytes. The test compares the two responses; it does not hand-copy JSON.
6. **Protocol routes unchanged.** A fixed request list over D5's routes, sent to a default router
   and a site-on router: status and `Content-Type` match pairwise, so no status is hard-coded.
7. **Span.** `spans_tests.rs`'s unmatched-path pin, parameterized over both modes: one
   `http.server` span, no `http.route`, status 404. An embedder `GET /` records `http.route="/"`.
8. **Methods.** On a default router with no embedder `/`, `POST /` is 404. With an embedder
   `GET /`, `POST /` is 405. Step 0 covers site-on `POST /index.html` returning 405.
9. **Stock-binary wiring.** A new black-box test, `host/tests/adr0106_builtin_site_env.rs`, spawns
   `CARGO_BIN_EXE_restact-host`, following the spawn pattern of `support/c7a_host.rs` and
   `adr0100_logbridge_credential_leak.rs`. Each child runs in a temporary working directory that
   holds a `docs/probe.md` fixture. It gets a temporary `RESTACT_SITE_DIR` holding `index.html`,
   and `RESTACT_BUILTIN_SITE` is scrubbed unless the case sets it. The cases:
   - unset: `GET /` → `no resource at /`, and `GET /docs/probe.md` → 404;
   - `=1` and `=true`: both → `200` with the fixture bodies (the positive control);
   - `=0` and `=yes`: off, which pins the fail-closed parse;
   - `RESTACT_SITE_DIR` set with the switch unset: off, which pins D2's "does not imply".

   A process spawn is used because `configure_host()` reads process environment, and an in-process
   test would race with parallel tests and with the developer's shell. The test needs no runner
   wasm, so `cargo test --workspace` (`ci.yml:86`) picks it up with no CI wiring. The rule that no embedder
   honours the variable holds by construction: only `configure_host()` reads it, and `run()` never
   calls it. Review checks that, not a test.

No conformance-suite change is needed, because the protocol is untouched. No new
`scripts/native-test.sh` leg is needed either: test 9 covers the binary's switch.

## Consequences

- **Gains.** The working-directory disclosure is off in every host unless someone asks for it,
  whether that host is an embedder, the stock binary or the image. An embedder owns `/` and every
  site path with no call at all, which is exactly what tabularasa asked for. One variable and one
  method turn the site back on, byte-identical to today.
- **Costs.**
  - **It changes the default for everyone.** An embedder or operator that relied on the site gets
    `404`s at `/` and on repo-doc paths after upgrading. Nothing warns at boot (D7), and restact
    has no CHANGELOG, so the index row, the docs and each consumer's pin-bump record carry it.
    This is acceptable on the churnable `0.x` surface, and no such dependant is known (Migration
    18-20).
  - **The first run changes.** A bare `cargo run -p restact-host` or `docker run` now shows no
    playground, so the quick-start docs have to say how to turn it on.
  - **Methods.** On a default host, a wrong-method request to a site path gets `404` where it used
    to get `405`.
  - **Surface.** `HostBuilder` gains a third method, and there is one more router mode to test.
  - **Diff.** A block of about 85 lines moves out of `build_router`, which rebases against stage C
    as a move rather than an edit.
  - **Still one switch.** An embedder cannot keep the pages without the repo docs, or the reverse.
  - **Leftover code.** The library still ships the site handlers, unmounted by default.
- **Not decided here.**
  - `register_route` panics only on an exact (path, method) duplicate. A *static* embedder path
    under `/v1/` (e.g. `/v1/x`) does not collide with `/v1/{*path}` and silently shadows object
    `x`, as `/v1/modules` does by design. This is older than this ADR, unchanged by it, and worth
    its own record.
  - Whether the image should stop copying `spec/`, `openapi/`, `wit/` and `conformance/`, which
    are now used only by the opt-in site. That is an image-size question.
- **Docs, in the same change as the code.** Migration items 5-8. Three of the edited docs are
  lock-pinned sources, so the same change re-runs `./plugins/tools/sync-vendored.sh --update-lock`.
  restact keeps no CHANGELOG; the index row and these docs are the record, and the consumer records
  the pin bump in its own `docs/host-changes.md`.
- **Relation to other records.**
  - Amends ADR-0052: its Phase-2 hook list gains a method; the default builder's router no longer
    includes the Phase-6 site; and `configure_host()` gains a second stock-only variable beside
    `RESTACT_DEMO_NATIVE`.
  - ADR-0022 decision 7 (SEC-H4, the `repo_doc` documentation allowlist) still governs `repo_doc`
    whenever the site is on.
  - ADR-0054 already calls `repo_doc` a "dev-mode" fallback; that is now literally true.
  - No WIT, OpenAPI, discovery, feature-token or draft change.

## Provenance

Filed 2026-09-28 at the request of the downstream consumer (`cognitivegears/tabularasa`), whose SPA
needs the site root. The first draft (commit `9e8a7e9`) proposed `without_builtin_site()` with the
site on by default. Ruling from Chris, 2026-09-28: off by default, with a setting to enable it.
The ruling also approved the rest of the draft as written. This revision applies the ruling; the
enabling surface (`with_builtin_site()`, `RESTACT_BUILTIN_SITE` read in `configure_host()`) and
the migration list are this revision's own.
