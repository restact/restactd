---
status: accepted
amends: [41, 93]
summary: >-
  Every request's Host must be localhost, 127.0.0.1, [::1] or a name in RESTACT_ALLOWED_HOSTS; a
  non-loopback bind refuses to start without that variable, or with no authentication unless
  RESTACT_ALLOW_UNAUTHENTICATED_BIND is set. Unsafe methods and /mcp refuse a browser cross-origin
  request unless RESTACT_CORS_ALLOW_ORIGIN lists its origin, or CORS is * and it needed a preflight.
---
# ADR-0117 — Host allowlist and cross-origin request checks

Driven by restact#324 (DNS rebinding, including `/mcp`) and restact#215 part (b) (cross-site request
forgery). Two separate controls that share one configuration source. Amends ADR-0041 (its "no
CSRF-style risk" rationale) and ADR-0093 D3 (the `/mcp` Origin check and its known gap). No feature
token, no discovery change and no new `restact_code`: like CORS, both are deployment hardening, and
refusals reuse `forbidden` (403) and `invalid-input` (400) from the draft's error table.

## Context

**DNS rebinding.** A page on `attacker.example` re-resolves its own name to `127.0.0.1`. The browser
now treats requests to the local restactd as same-origin with `attacker.example`: no preflight, no
CORS check, and the page reads every response. The one thing the server sees that gives it away is
the `Host` header, `attacker.example:8080`. restactd checked neither `Host` nor `Origin` on the REST
plane, and `mcp_facet::mount` turned rmcp's own Host check off (`disable_allowed_hosts()`), citing
an "off-box binds are acknowledged or refused" invariant that is a downstream embedder's, not
restact's. The default posture (loopback, no auth, anonymous-open) was therefore fully drivable by
any web page the developer visited: deploy a verb, read every object.

**Cross-site request forgery.** ADR-0041 argued there is no CSRF risk because authentication is a
bearer token the page must attach. That holds for HS256 and OIDC bearers. It does not hold for
`RESTACT_TRUSTED_IDENTITY_HEADER` behind a cookie-session proxy (oauth2-proxy, Cloudflare Access,
Authelia): a cross-site form POST carries the proxy's cookie, the proxy adds the identity header, and
restactd acts as the victim. An anonymous-open host is exposed too: any page can send a simple
cross-site POST (a form, a `text/plain` fetch) to `http://localhost:8080`. That is not rebinding (the
`Host` is `localhost`), and the page cannot read the answer, but the side effect happens. The draft's
grants section also requires a server that accepts cookie-borne sessions to apply a CSRF defense.

**Shipped postures this must keep working.** The container image binds `0.0.0.0:8080` (port
publishing needs it), `make docker-run` publishes it on `127.0.0.1`, and the image `HEALTHCHECK`
curls `http://127.0.0.1:8080/healthz`. Kubernetes probes address the pod by IP. The black-box suites,
the conformance runner, the restact-mcp bridge and the plugin scripts reach the host as `localhost` and
send no `Origin`.

## Decisions

**D1 — Host allowlist, on by default.**

- The effective allowlist is `localhost`, `127.0.0.1` and `[::1]`, always, plus the names in
  `RESTACT_ALLOWED_HOSTS`.
- Grammar: comma-separated; each entry trimmed and lowercased; empty entries ignored; unset or blank
  adds nothing. An entry is a DNS name or an IP literal, IPv6 in brackets. A boot error naming the entry
  for: a port (`example.com:443` would never match, since browsers omit default ports), a scheme, a
  path, userinfo, a leading dot, or any `*` other than a lone `*`. Suffix forms (`.example.com`) are
  reserved for later.
- A lone `*` turns the whole Host guard off, the `400` cases below included, and prints a boot
  `warning:` line. `*` next to a name is a boot error.
- Matching uses the host part only; the port is ignored. Normalization: lowercase, IPv6 compared in
  brackets, no trailing-dot stripping (`localhost.` is refused). An IP literal is a name like any other:
  `Host: 192.168.1.5:8080` is refused unless `192.168.1.5` is listed.
- The guard checks every authority the request carries: the `Host` header and, when present, the
  request-target authority (HTTP/2 `:authority`, or an absolute-form HTTP/1.1 target). All must match.
  More than one `Host` header, a non-UTF-8 value, an unparseable authority or one with userinfo gets
  `400 invalid-input`. A request with no `Host` and no authority passes: no browser sends one.
  `X-Forwarded-Host` is never read.
- `/healthz` and `/readyz` (exact paths) are exempt, so probes addressed by IP keep working. They
  disclose nothing.
- A refusal is `403` problem+json, `restact_code` `forbidden`, with a detail that names
  `RESTACT_ALLOWED_HOSTS` and this ADR and never echoes the `Host` value. The host logs one `warn` per
  distinct refused value per process (a bounded set of 64; on reaching the cap it logs one line saying further refused values are not logged), so an operator who forgot
  a name finds it in the log.

**D2 — A non-loopback bind needs an explicit allowlist.**

- When the listener's address is not loopback (`0.0.0.0`, `::`, any routable address) and
  `RESTACT_ALLOWED_HOSTS` is unset, the server refuses to start:
  `fatal: RESTACT_BIND=<value> is not a loopback address; set RESTACT_ALLOWED_HOSTS to the host names
  clients use (comma-separated), or * to accept any Host (ADR-0117)`.
- Checked twice. Early, before bootstrap, when `RESTACT_BIND` parses as a socket address (the default
  and `0.0.0.0:8080` both do), so the operator does not wait through a cold compile to learn it.
  Then, authoritatively, on `TcpListener::local_addr()` right after the bind, which also covers a name
  such as `localhost:8080`. Loopback means `IpAddr::is_loopback()` after `to_canonical()`, so
  `::ffff:127.0.0.1` counts.
- Server process only. The `RESTACT_WORKER` path never binds and never checks.
- The image sets `ENV RESTACT_ALLOWED_HOSTS=localhost`: it binds `0.0.0.0` inside the container and
  answers to loopback names only. `make docker-run`, the image `HEALTHCHECK` and the compose files
  keep working unchanged: the compose files and the documented unauthenticated `docker run` publish on `127.0.0.1`
  (restactd#978), since a bare `-p 8080:8080` publishes on every interface. Reaching the container by
  any other name gets the D1 `403` until the operator sets the names clients use. That `403` is not
  access control: a remote caller that sends `Host: localhost` passes, so an unauthenticated container
  must be published on loopback.
- This makes the invariant `mcp_facet.rs` cited true for restactd itself.
- Amended by restactd#998: a non-loopback bind with no authentication configured (no
  `RESTACT_JWT_SECRET`, no OIDC set, no `RESTACT_TRUSTED_IDENTITY_HEADER`) also refuses to start,
  unless the operator sets `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1`. The allowlist does not make such a
  host safe: a non-browser caller writes any `Host` it likes, and the allowlist only stops a page
  from rebinding a victim's browser to it. The refusal names the three ways to turn authentication
  on and the switch. It runs at the same two points as the allowlist check: early, when
  `RESTACT_BIND` parses, by whether the authentication variables are set; then authoritatively after
  the bind, on the authentication the host parsed. Starting on the switch prints a boot warning. A
  switch value that is not a boolean is a boot error.
- The image does not set the switch, so an image run with no authentication refuses to start until
  the operator sets `RESTACT_JWT_SECRET` or passes the switch. The compose demos, which run
  anonymous-open by design, pass it explicitly. `make docker-run` and `make docker-run-d` pass it
  only while `PORT` publishes on loopback, so `PORT=0.0.0.0:8080` is refused rather than exposed.

**D3 — One cross-origin check for unsafe methods and `/mcp`.**

- Scope: every request whose method is not `GET`, `HEAD` or `OPTIONS`, on every route (data plane,
  management, deploy, actions, grants, admin, routes an embedder registers through `HostBuilder`), and
  every request to `/mcp` or under it while the facet is mounted (ADR-0093 D5), whatever the method (the MCP transport spec requires Origin
  validation on all incoming connections).
- Classification, the algorithm of Go's `CrossOriginProtection` and tower-http's `CsrfLayer`:
  1. An `Origin` byte-equal to an entry of the `RESTACT_CORS_ALLOW_ORIGIN` list: allowed. The opaque origin `null` is never listed, even if the operator writes it (every sandbox shares it); the host logs a boot warning for it.
  2. `Sec-Fetch-Site` present: `same-origin` or `none` is same-origin; any other value (`same-site`,
     `cross-site`, anything unknown) is cross-origin.
  3. No `Sec-Fetch-Site`: no `Origin` is allowed (a non-browser client, or a browser too old to send
     either). An `Origin` whose `host[:port]` equals the request's authority (the request-target
     authority when present, else `Host`) byte for byte is same-origin. Anything else, including
     `Origin: null` and an unparseable value, is cross-origin.
- A cross-origin request passes only when CORS is `*` and a browser could have sent it only after a
  successful preflight: its method is not `GET`, `HEAD` or `POST`; or it carries exactly one `Content-Type` whose essence (text before `;`, trimmed, lowercased) is not
  `application/x-www-form-urlencoded`, `multipart/form-data` or `text/plain`. Anything in doubt counts as
  a simple request. `Authorization` is not proof: a browser's HTTP-auth cache or a front proxy can attach it to a simple request with no preflight. The cost: under `*`, a cross-origin browser bearer POST with no body or a simple content type must send `Content-Type: application/json`, or the operator lists the origin. A cross-origin `GET` to `/mcp` under `*` also passes, as it would under CORS.
- Every other cross-origin request is refused: `403 forbidden`, with a detail naming
  `RESTACT_CORS_ALLOW_ORIGIN` and this ADR.
- Why `*` admits preflighted requests: restactd never sends `Access-Control-Allow-Credentials`, so a
  browser never attaches cookies or HTTP authentication to a cross-origin request whose response it
  could read, and with `*` the operator has said any origin may call the API with an explicit bearer.
  The class that rides ambient credentials without a preflight is the simple request (forms,
  `text/plain` fetch, `sendBeacon`); it is refused even under `*`. With CORS off, every cross-origin
  unsafe request is refused.
- There is no global off-switch. Listing an origin in `RESTACT_CORS_ALLOW_ORIGIN` is the scoped
  exception. Non-browser clients send neither header and are never affected.
- Path-scoped sub-token reads with `Origin: null` (ADR-0092 D6) are `GET`/`HEAD` and out of scope.

**D4 — `/mcp` reuses rmcp's Host check and drops its Origin list.**

- `mcp_facet::mount` passes the D1 list to `StreamableHttpServerConfig::with_allowed_hosts` (rmcp
  lowercases, strips IPv6 brackets and treats a portless entry as any port, matching D1) and calls
  `disable_allowed_hosts()` only for `*`. The router guard runs first; rmcp's check only matters if the
  two ever disagree, and then it refuses.
- rmcp's `allowed_origins` stays empty and its Origin validation is not enforced;
  `mcp_allowed_origins()` is removed. D3 covers `/mcp` with more expressive rules (same-origin by
  authority, `*` with a preflight) on every method.
- A same-origin browser call to `/mcp` on a host with a CORS list used to be refused (its own origin
  was not listed). It now passes.

**D5 — Placement and layer order.**

- Both guards are router-wide middleware in `build_router_assembled`, so they cover every route,
  `/mcp` and embedder routes, and the router-level tests exercise them. They sit inside the
  `http.server` span (a refusal is traced) in the order span, Host guard, cross-origin guard, handlers.
  Host goes first: a rebound request is refused as a Host problem even when it also looks cross-origin.
- Neither guard reads or buffers the body.
- Whole-stack order, outermost first: `GlobalConcurrencyLimitLayer`; the request timeout and the
  body-transfer deadline of restact#215 part (a); `CorsLayer`; then the router's `DefaultBodyLimit`,
  delegation scope, span, Host guard, cross-origin guard and handlers. `CorsLayer` answers a preflight
  `OPTIONS` before the guards see it. That is acceptable: a rebinding attack is same-origin to the
  browser and sends no preflight, and a preflight response carries no data.
  Amended by [ADR-0213](0213-cors-field-registry.md): `CorsLayer` now sits outside the request timeout and the slot
  step, and answers only a preflight whose `Host` the guard permits. A refused one gets the guard's `403` or `400`
  (Chris Byrd ruled, 2026-12-21).
- Configuration is resolved once, before `AppState` is built. `AppState` gains the Host allowlist
  (off, or a list) and the parsed CORS origins (off, any, or a list); `cors_layer` and both guards read
  the same parse.

## Alternatives considered

- **Non-loopback default: permissive when unset** (check Hosts only when the list is set). Leaves the
  shipped container and any off-box development host open to rebinding, which is the #324 hole on the
  posture most likely to be reached from a browser on another machine. Jupyter refuses non-local binds
  without explicit configuration for the same reason.
- **Non-loopback default: loopback names only, no boot check.** Every off-box deployment boots healthy
  and then answers every request `403`, a failure found per request instead of at boot. Django's
  `ALLOWED_HOSTS` behaves this way, and it is a common support question.
- **Admit any IP-literal Host** (rebinding needs a DNS name). Sound in principle, but rmcp's list cannot
  express it, so `/mcp` would lose its second check, and the guard would have to parse every IP
  spelling (decimal, octal, IPv4-mapped) exactly as browsers do. Listing the address is one word of
  configuration.
- **Built-in `*.localhost`.** Browsers resolve it to loopback, but not every client resolver does, and
  its one known user (an embedder's end-to-end test) can list the name.
- **Port-qualified entries.** A browser omits default ports, so `example.com:443` never matches
  `Host: example.com`. Refusing the form at boot avoids a silent miss.
- **tower-http 0.7 `CsrfLayer`.** Same algorithm, but its bypass closure sees only the method and URI,
  not the `Content-Type` the `*` rule needs; its trusted origins cannot express `*`;
  and `/mcp`'s every-method rule would need a second instance. One predicate shared by both scopes is
  easier to keep in step with `cors_layer`.
- **`Origin` only, no `Sec-Fetch-Site`.** Refuses same-origin requests through a proxy that rewrites
  `Host`. `Sec-Fetch-Site` is the better signal in current browsers.
- **Token CSRF (synchronizer or double-submit cookie).** Needs server state or a cookie restactd never
  issues, plus a client change. The header check needs neither.
- **A global CSRF off-switch.** One typo would reopen #215(b); the CORS list already scopes exceptions.
- **One combined guard.** Kept separate by ruling, and they answer different attacks: rebinding is
  same-origin to the browser, so only `Host` catches it; CSRF arrives with a legitimate `Host`, so only
  `Origin` and `Sec-Fetch-Site` catch it.

## Consequences

Operator-visible changes, all intentional:

- A loopback host behind a reverse proxy that forwards the public `Host` (oauth2-proxy's
  `pass_host_header`, nginx `proxy_set_header Host $host`) answers `403` until the public name is in
  `RESTACT_ALLOWED_HOSTS`.
- A host that binds a non-loopback address without `RESTACT_ALLOWED_HOSTS` refuses to start. This
  includes embedders that start through restactd's serve path.
- A host that binds a non-loopback address with no authentication refuses to start unless
  `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set (restactd#998). This includes `docker run` of the image
  with no authentication variable, and an embedder's anonymous mode.
- The image answers `403` to any `Host` but `localhost`, `127.0.0.1` and `[::1]` until
  `RESTACT_ALLOWED_HOSTS` is overridden.
- A cross-origin form or `text/plain` POST is refused, under CORS `*` too. A cross-origin JSON or bearer
  request under `*`, or any request from a listed origin, is unaffected.
- `/mcp` refuses a present `Origin` that is neither same-origin nor listed. With CORS off it used to
  check nothing.
- Unchanged: curl, the SDKs, the restact-mcp bridge, the conformance runner, the plugin scripts and the
  black-box suites (no `Origin`, no `Sec-Fetch-Site`, `Host: localhost`).

Record changes:

- ADR-0041's "no CSRF-style risk" held only for bearer callers. CORS still grants no new authority; D3
  refuses the requests CORS never governed.
- ADR-0093 D3's known gap closes: `/mcp` checks `Host` (D1, D4) and `Origin` (D3) on every deployment.
- No discovery, schema, WIT or draft change.

## Channel reach

- **HTTP API:** both guards apply to every route. Same-origin browser clients (the bundled site and
  playground, a web UI served from the host's origin) are unaffected. Cross-origin browser clients need
  a listed origin, or a preflighted request under `*`.
- **restact-mcp bridge (`mcp/`):** a non-browser client; it sends no `Origin`. A host it reaches by a
  non-loopback name must list that name, the same name its browser users need.
- **`plugins/` skills:** the client scripts use curl against `RESTACT_URL`, so the same applies. The
  cheat-sheets that list error responses or environment variables gain the `403` and
  `RESTACT_ALLOWED_HOSTS`.
- **Remote `/mcp` clients:** D4.
- **Embedders:** an embedder served on a non-loopback name must set `RESTACT_ALLOWED_HOSTS` in its
  deployment (its public names and any internal service name its own components use) and in any
  end-to-end launcher. Its own POST routes pass D3 when they are same-origin or server-to-server.

## Residual risk

- `RESTACT_ALLOWED_HOSTS=*` turns D1 off (warned at boot). Such a deployment relies on its proxy to pin
  `Host`.
- A proxy that rewrites `Host` to a listed name hides the browser's original `Host`; the proxy then owns
  rebinding protection.
- Under CORS `*`, any web page can drive the API from a visitor's network position with a preflighted
  request. Bearer authentication is the boundary there; an anonymous-open intranet host with `*` is
  callable from anywhere by design.
- A same-origin POST through a proxy that rewrites `Host`, from a browser that sends no
  `Sec-Fetch-Site`, is refused. Listing the public origin in `RESTACT_CORS_ALLOW_ORIGIN` admits it.
- An embedder route that must accept a cross-site POST (an OIDC `form_post` callback) has no exception
  yet.
- Refusals reuse `forbidden`, so a client tells a Host or cross-origin refusal from a policy denial by
  the detail only. A distinct code needs a registry entry in the draft.

## References

restact#324, restact#215; ADR-0041, ADR-0092 (D6), ADR-0093 (D3); the draft's Security Considerations
and grants section; the MCP Streamable HTTP transport's DNS-rebinding guidance; Go `net/http`
`CrossOriginProtection`; tower-http 0.7 `csrf`; rmcp `StreamableHttpServerConfig`.
