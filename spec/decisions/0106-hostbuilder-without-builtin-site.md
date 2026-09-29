# ADR-0106 — `HostBuilder::without_builtin_site()`: an embedder may omit the static site and the repo-doc fallback

- Status: proposed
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
- **An embedder cannot remove it.** `HostBuilder` (`lib.rs:595-670`, ADR-0052) can only *add*
  native verbs and routes. Custom routes are merged into the same router after the built-ins
  (`lib.rs:1696-1698`), and one whose (path, method) pair duplicates a built-in panics at build
  time with axum's `Overlapping method route`. That panic is deliberate (`lib.rs:1693-1695`,
  `docs/building-applications.md:182-183`).
- **The consumer's ask.** `cognitivegears/tabularasa` embeds `restact-host` and serves its
  single-page app under `/app`. It wants the SPA at the site root (`GET /`, `/ws/{*rest}`,
  `/app.js`, `/app.css`, `/config`), but `register_route("GET", "/")` panics at boot. Its operator
  runbook separately calls the fallback a disclosure trap: run the binary from a checkout and
  `GET /docs/` lists and serves the consumer's own plans and notes (tabularasa `docs/deploy.md`,
  "Working directory: this one bites"). The only mitigations today are operator discipline: a
  safe working directory and a path-filtering proxy.
- **This is an embedding-API question, not a protocol one.** The draft
  (`spec/draft-byrd-restact-protocol-00.md`) names only these path roots: the well-known discovery
  URI `/.well-known/restact` (§Discovery `:1606-1607`, IANA `:1708`); the API root `/v1` (`:324`,
  `:1137`), which catalog clients resolve as "discovery base + `/v1/` + path"
  (`spec/presentation-verbs.md:86`); `/operations/` for async operations (`:1358`); and
  `/openapi.json`, as the conventional target of `service.openapi` (`:1625`). Neither document
  mentions `/`, an HTML page or repository documents. The site is reference-host furniture, and a
  host without it is exactly as conformant.

## Decision

### D1 — One builder method

```rust
// Illustrative only — the implementer owns the real code.
impl HostBuilder {
    /// Omit the built-in static site AND its repo-doc fallback (ADR-0106).
    pub fn without_builtin_site(mut self) -> Self { self.omit_builtin_site = true; self }
}
```

- **Shape.** Chainable, consuming and returning `Self` like `register_native_verb` and
  `register_route`. Idempotent, with no argument; conditional use is
  `if … { b = b.without_builtin_site() }`.
- **The field is named negatively (`omit_builtin_site: bool`)** so `#[derive(Default)]` keeps the
  site ON. A positively named `builtin_site: bool` would default to `false` and silently strip the
  site from every existing `HostBuilder::new()` caller. That is the implementation mistake this
  ADR most wants to prevent.
- **Why this name.** "builtin" separates the host's pages from an embedder's own site (tabularasa's
  SPA is a site too). "site" is the code's own word for exactly this surface (`site.rs`,
  `RESTACT_SITE_DIR`, `site/`, the "Static site (Phase 6)" comment), and the fallback belongs to
  it by its own comment. `without_` marks the one subtraction on a builder of `register_*`
  additions. Rejected: `without_demo_site` ("demo" already means `RESTACT_DEMO_NATIVE`, `demo/`
  and `DEMO.md`); `api_only` (overclaims, since embedder routes, `/healthz`, `/readyz` and `/mcp`
  remain); `builtin_site(bool)` (a re-enable path no consumer needs, and an opaque `bool` at the
  call site).

### D2 — What it removes: exactly the site

With the option set, the router registers none of these 20 `GET` routes (axum's `get` also answers
`HEAD` on each):

| Kind | Paths |
|---|---|
| pages | `/`, `/index.html`, `/playground.html`, `/why.html`, `/concepts.html`, `/demos.html`, `/docs.html`, `/use-cases.html`, `/history.html`, `/reference.html` |
| use-case pages | `/uses/{name}` |
| assets | `/style.css`, `/play.js`, `/reference.js` |
| example sources | `/examples/hello.js`, `/examples/whoami.js`, `/examples/counter.js`, `/examples/hello.py`, `/examples/whoami.py`, `/examples/counter.py` |

It also does **not** install `repo_doc` as the fallback (D3). One knob governs both halves because
they are one feature: repo docs exist only to resolve the site's links, and the disclosure half is
the more dangerous one. Two knobs would add two meaningless states (a site with broken links, or
no site but disclosed docs). The freed paths become ordinary custom-route territory, so
`register_route("GET", "/")` no longer collides; the collision panic still applies to every
remaining route (D4).

### D3 — Unmatched paths get the host's existing 404

The site-less fallback answers `404` with `Content-Type: application/problem+json` and the body
from `problem(NOT_FOUND, "not-found", "no resource at {path}", path)`:
`{"type":"about:blank","title":"Not Found","status":404,"detail":"no resource at /x","restact_code":"not-found","restact_verb":""}`
(`colon_verb` makes `restact_verb` non-empty only for a colon-bearing path, as today). This is
byte-for-byte what `repo_doc` already returns for any path outside its safelist (`site.rs:63-70`,
e.g. `GET /src/main.rs`), so a client cannot tell "site omitted" from "no such resource". The
implementation should lift that closure into one named `site::not_found(uri)`, shared by
`repo_doc`'s refusals and the site-less fallback, so the two cannot drift. Like `repo_doc`, the
fallback accepts any method.

One status changes: a removed path requested with the wrong method (`POST /index.html`) gets `404`
instead of `405`, because no route matches the path any more. If the embedder registers `GET /`,
then `POST /` is `405`, as for any custom route.

### D4 — What stays, regardless

Everything else `build_router` mounts is unchanged: `/healthz` (in `site.rs`, but an operations
probe) and `/readyz`; `/.well-known/restact`; `/openapi.json`; `/v1` (GET, OPTIONS);
`/v1/modules`; `/v1/tokens/sub`; `/v1/{*path}` with all seven methods (object data, invocation,
the management plane, SSE subscribe); `/v1/schedules[/{id}]`; `/v1/subscriptions[/{id}]`;
`/operations[/{id}]`; `/admin/reset` and `/admin/checkpoint` (still 404 when unconfigured); the
`/mcp` facet when `RESTACT_MCP` enables it (`lib.rs:1703`); the embedder's custom routes; and
every layer (the `http.server` span, the body limit, CORS). Also untouched: the stock binary
(`run_default` → `configure_host()` never calls the method) and the example-verb bootstrap, which
still reads `RESTACT_SITE_DIR/examples` (`bootstrap.rs:399-401`) because those are seeded verbs,
not HTTP surface.

### D5 — Determinism

The option is builder state, fixed in code. A `RESTACT_WORKER` re-exec never builds a router:
`run` branches to `run_worker` (`lib.rs:968-971`), which only calls `builder.apply(&exec)` for
native verbs (`lib.rs:2241`). The router is built only in `serve` (`lib.rs:1404`). The flag is
therefore inert in workers, ADR-0052's "construct the builder identically" rule costs nothing,
and `Clone` carries the flag.

### D6 — Observability, and the shape of the diff

**Spans.** The site-less fallback sits where `.fallback(repo_doc)` sits, before the router-wide
`http_server_span_middleware` layer (`lib.rs:1705-1718`); axum applies `Router::layer` to the
routes and fallback added before it. An unmatched path therefore still gets exactly one
`http.server` span with no `http.route` (ADR-0100 D4, pinned at `spans_tests.rs:323`), and an
embedder route at `/` records `http.route="/"`. No new span, event, target, metric or
route-template cardinality.

**Diff shape.** ADR-0100 stage C (C.8 traceparent, C.9 metrics) is editing the same function, so
this diff must stay minimal and rebase-friendly:

- **How the flag reaches the router.** `build_router(state, custom_routes)` keeps its signature
  for its nine test call sites (`http_tests` ×6, `spans_tests` ×2, `mcp_facet` ×1) and becomes a
  wrapper over a new internal `build_router_with(state, custom_routes, site)`; only `serve` calls
  the new function. The flag does not travel through `AppState`: nothing reads it at runtime, and
  that struct's four literals are the likeliest thing C.9 extends.
- **Where the site routes go.** The 20 routes move, as one contiguous block, into a `site.rs`
  helper returning a `Router<Arc<AppState>>`. `build_router_with` merges it only when the site is
  on, before the custom-route loop, so a default builder's collisions still panic at the same
  point. The same flag chooses the fallback. The span layer, custom-route loop and MCP mount are
  not edited.

## Alternatives rejected

- **Let `register_route` override a built-in.** The panic is deliberate: a silent override lets a
  typo or a dependency shadow `/.well-known/restact` or `/openapi.json` unnoticed. Limiting the
  override to site routes still needs the host to classify its routes (this ADR, made implicit),
  and leaves the other 19 pages and the repo-doc disclosure in place.
- **An environment variable (`RESTACT_DISABLE_SITE`, or an empty `RESTACT_SITE_DIR`).** No env
  value frees `/` today: the site routes are registered unconditionally, and `RESTACT_SITE_DIR`
  only chooses where their files are read from (unset means `site`; a missing file is a 404 from
  the site handler, which still owns `/`). A new gate would split one decision between two owners:
  the embedder registers `GET /` in code, the operator must remember the env, and forgetting it
  panics at boot. The switch belongs where the colliding route is declared. This is not a
  determinism objection (workers inherit env, and ADR-0052 allows env-derived registration), and
  an embedder can still wire its own env to the method.
- **A general `register_fallback(handler)` hook.** No consumer needs one. tabularasa registers
  exact routes plus its own `/ws/{*rest}` wildcard and wants unknown paths to 404. A hook would
  also have to settle, with nothing to test against, whether it replaces `repo_doc` on a host that
  keeps the site, how it meets `/v1/{*path}`, and what its span looks like. It stays possible
  later as an addition that composes with this option.
- **Default the site off, or move it into the stock binary's `configure_host()`.** The cleaner end
  state, since the library would ship no demo website. But it changes every existing embedder's
  default, cannot express the fallback through today's `register_route`, needs the async site
  handlers rewritten into the synchronous `RouteHandler` shape, and is a much larger diff in the
  file stage C is editing. If it happens later, `without_builtin_site()` becomes a harmless no-op.
- **Two knobs (pages vs repo docs)** (D2), and **a rewriting proxy in front**: the port would still
  serve repo docs to direct access. Good defence in depth, not the fix.

## Test plan (TDD step — failing tests first)

Router-level tests over `build_router_with`, next to the existing `register_route` test
(`http_tests.rs:5581`):

1. **Default unchanged.** `HostBuilder::new()`/`default()` keeps the site on: the site handler
   answers `GET /` (`200`, or its own `site asset 'index.html' not found` 404, never
   `no resource at /`). The existing suite passes untouched.
2. **`GET /` is free.** With the option, `register_route("GET", "/")` builds without panic and
   serves the embedder's body. Paired control: the same registration without the option panics
   with `Overlapping method route` (`#[should_panic]`), proving the test reaches the collision.
3. **Every suppressed path 404s.** Table-driven over D2's exact 20 paths (a concrete
   `/uses/{name}`): site-less, each returns `404` with detail `no resource at <path>`. A route the
   implementation missed answers with the site handler's own detail, so the table catches it.
4. **No repo-doc disclosure.** CWD set to the repo root, as `site.rs`'s existing `repo_doc` test
   does (same value, so they cannot disagree). For each safelisted directory, one file and the
   listing: the default router returns `200` (positive control: the fixture can disclose); the
   site-less router returns `404` without the file's content.
5. **404 shape identity.** Site-less `GET /nope` equals the default router's `GET /src/main.rs` in
   status, `Content-Type` and body bytes: a comparison, not a hand-copied JSON.
6. **Protocol routes unchanged.** A fixed request list over D4's routes, sent to a default and a
   site-less router: status and `Content-Type` match pairwise, so no status is hard-coded.
7. **Span.** `spans_tests.rs`'s unmatched-path pin, parameterized over both modes: one
   `http.server` span, no `http.route`, status 404. An embedder `GET /` records `http.route="/"`.
8. **Methods.** Site-less without an embedder `/`: `POST /` is 404. With an embedder `GET /`:
   `POST /` is 405.

No conformance-suite change, because the protocol is untouched. `scripts/native-test.sh` needs no
new leg: no binary calls the method, and the router tests cover the behaviour.

## Consequences

- **Gains.** An embedder can own `/` and every path the site used. The working-directory
  disclosure is removed by construction rather than by operator discipline. The stock host and
  every existing embedder are unaffected, because the default is today's behaviour.
- **Costs.** A third `HostBuilder` method on the churnable `0.x` surface, and one more router mode
  to test. A moved block of about 85 lines in `build_router`, which rebases against stage C as a
  move rather than an edit. A site-less host answers a wrong-method request on a removed path with
  `404` where the site answered `405`. An embedder cannot keep the pages without the repo docs, or
  the reverse.
- **Not decided here.** `register_route` panics only on an exact (path, method) duplicate. A
  *static* embedder path under `/v1/` (e.g. `/v1/x`) does not collide with `/v1/{*path}` and
  silently shadows object `x`, as `/v1/modules` does by design. Pre-existing, unchanged, and worth
  its own record.
- **Docs, in the same change as the code.** `docs/building-applications.md` §`HostBuilder` adds
  the method, amends "embedding only *adds* native verbs and routes", and says "(path, method)" in
  the collision sentence; `docs/http-api.md:7-8` and `docs/architecture.md` say the site can be
  omitted. The first two are pinned sources in `plugins/tools/sources.lock`, so the same change
  updates `plugins/restact-builder/skills/restact-embed-host` (`SKILL.md:107`,
  `references/hostbuilder.md`) and re-blesses with `./plugins/tools/sync-vendored.sh
  --update-lock`, or `make plugins-check` fails. `docs/configuration.md` is unchanged, because
  `RESTACT_SITE_DIR`'s meaning does not change. restact keeps no CHANGELOG; the index row and
  these docs are the record, and the consumer records the pin bump in its own
  `docs/host-changes.md`.
- **Relation to other records.** Amends ADR-0052 additively (its Phase-2 hook list gains a
  method). No WIT, OpenAPI, discovery, feature-token or draft change.

## Provenance

Filed 2026-09-28 at the request of the downstream consumer (`cognitivegears/tabularasa`), whose
SPA needs the site root. Proposed text; the consumer's owner has not yet ruled on it.
