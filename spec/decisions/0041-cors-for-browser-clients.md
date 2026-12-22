---
status: accepted
summary: >-
  CORS is off by default and enabled by one env var, RESTACT_CORS_ALLOW_ORIGIN (an origin, a comma-separated list, or *), via a tower_http CorsLayer with a fixed method and header allowlist. Credentials are never allowed (auth is bearer-token). Deployment config: not advertised in discovery.
---
# ADR-0041 — Env-gated CORS for browser clients on another origin


## Context

REST:ACT verbs and object data are addressed over plain HTTP, so the most natural client for a
verb is a browser: a single-page app authors, deploys, and invokes verbs and reads/writes object
data. The bundled site + playground (`site/`, served by the host) called the API **same-origin**, so
they needed no CORS, so CORS is off by default (no `Access-Control-*` headers: a strict
same-origin-only posture). The host now serves no website; the playground is a static page on
another origin that needs the CORS opt-in below ([ADR-0194](0194-no-builtin-site.md)).

That posture breaks the moment a browser client is served from a **different origin** than the API.
Two deployment shapes matter:

1. **Local reverse-proxy** — the SPA and the REST:ACT API are reverse-proxied under one origin
   (`/` → static client, `/v1` → host). Same-origin; no CORS needed. Simple to run locally.
2. **Direct cross-origin** — the SPA is hosted on its own origin (a static-site host, a different
   port) and talks to the REST:ACT host directly. The browser's same-origin policy then **blocks the
   verb calls** unless the host returns CORS headers (and answers the preflight `OPTIONS`).

Mode (2) is the realistic production shape for a decoupled front end, and the only way to support it
is for the host to opt into CORS. But CORS must stay **off by default** so the existing same-origin
deployments (and the bundled playground) keep their tighter posture, and so a fresh host never
silently relaxes its cross-origin stance.

## Decision

Add an **environment-gated** `tower_http::cors::CorsLayer`, controlled by a single variable
`RESTACT_CORS_ALLOW_ORIGIN`, applied in `run()` between `build_router` and the outer hardening
layers (request timeout / concurrency cap):

- **Unset or empty → CORS off** (no layer, no `Access-Control-*` headers).
- **`*` → allow any origin** (`AllowOrigin::any()`).
- **A specific origin** (e.g. `http://localhost:8090`), or a comma-separated list, → allow those
  origins (each parsed to a `HeaderValue`). A path-scoped sub-token's `Origin: null` is additionally
  admitted ([ADR-0092](0092-path-scoped-sub-tokens.md) D6).

Fixed allowlists cover the REST:ACT surface and live in `cors_layer()`; later ADRs extend them
(`last-event-id` as a request header, the read-set headers of
[ADR-0083](0083-targeted-live-view-invalidation.md) as exposed headers). At the outset:

- **Methods:** `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`.
- **Request headers:** `authorization`, `content-type`, `idempotency-key`, `if-match`,
  `if-none-match`, `prefer`.
- **Exposed response headers:** `etag`, `location`.

The lists are now the header field registry's, and `HEAD` is an allowed method ([ADR-0213](0213-cors-field-registry.md)).

`allow_credentials` is **intentionally never set**. `tower_http`'s `CorsLayer` auto-handles the
preflight `OPTIONS` request, so no per-route work is needed.

This is purely host/deployment configuration: it is **not** advertised in the discovery document and
is **not** a conformance feature (like the auth-mode env vars, it changes the transport posture, not
the protocol).

## Threat-model rationale

The host's threat model is **untrusted, possibly malicious uploads from day one**
([ADR-0003](0003-untrusted-upload-trust-model.md)), and authorization is **bearer-token, runs-as-caller**
([ADR-0008](0008-execution-identity-runs-as-caller.md) / [ADR-0017](0017-auth-depth-reference-host.md)) —
there are **no ambient cookies or session credentials**. That is what makes CORS safe to enable here:

- **CORS grants no new authority.** The same-origin policy only governs whether a *browser* lets a
  page **read** a cross-origin response; it never was a server-side access control. Any non-browser
  client (curl, a server, the conformance suite) could already make these requests. Enabling CORS
  only lets a browser page on the configured origin read the response — it does not bypass the policy
  engine, ownership, ACLs, or quotas, which still gate every request by the caller's bearer identity.
- **No credentials are reflected.** We never set `allow_credentials`, so the browser never sends
  cookies on a cross-origin request whose response it can read, and the host never reflects
  credentials. That alone does not rule out cross-site request forgery: a simple cross-site request (a
  form, a `text/plain` POST) needs no CORS at all, and behind a cookie-session proxy that sets
  `RESTACT_TRUSTED_IDENTITY_HEADER`, or on an anonymous-open host, it acts with the victim's
  authority. [ADR-0117](0117-host-allowlist-and-cross-origin-checks.md) D3 refuses those requests,
  using the same origin list as CORS.
- **`*` is acceptable.** The CORS spec forbids `*` together with credentials; since we never use
  credentials, `*` stays legal and means exactly "any origin may read a response to a request it was
  already able to make as an anonymous/bearer caller."

The operator still controls exposure with the existing knobs (`RESTACT_BIND`, `RESTACT_JWT_SECRET`,
quotas): CORS does not change who may *call* the API, only whether a browser on another origin may
*read* the result.

## Consequences

- A decoupled front end on its own origin can call a REST:ACT host directly by setting one env var;
  the local reverse-proxy shape remains the zero-config default (CORS off).
- The default posture is same-origin only: the bundled playground emits no CORS headers.
- The allowlists are fixed to the REST:ACT surface; a new request/response header used by a future
  feature must be added to `cors_layer()` to be reachable from a cross-origin browser client.
- Because it is deployment config (not advertised, not a conformance feature), there is no discovery
  or schema change, and the frozen WIT world is untouched.

## Alternatives considered

- **Always-on CORS with `*`:** rejected — it would silently relax every existing host's posture on
  upgrade, including localhost spikes; opt-in is safer and matches how the auth modes are gated.
- **Reflect-any-origin only (no explicit allowlist):** rejected — an operator should be able to pin a
  single front-end origin; the variable supports both an exact origin (or list) and the `*` wildcard.
- **Per-route CORS config:** rejected as needless — the policy is uniform across the API surface, so
  one global layer is simpler and `tower_http` handles preflight centrally.
