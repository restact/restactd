# How REST:ACT servers authenticate (and how to tell which mode you face)

A REST:ACT server resolves the caller through an **ordered chain**; the first
source yielding a non-anonymous principal wins:

1. **Trusted forwarded-identity header** — a perimeter proxy (oauth2-proxy,
   Cloudflare Access, Authelia, …) authenticates the user and forwards
   subject/roles/scopes/groups headers. The server trusts them at face value, so
   the proxy must remove the client's copies of all of them; appending is not
   enough.
2. **OIDC/JWKS bearer JWT** — a cryptographically verified RS256/ES256 token
   from a real IdP (issuer + audience validated, fail-closed). Roles and groups come
   from the claims the operator names (`roles` and `groups` by default). Falls through to
   HS256 on failure.
3. **HS256 bearer JWT** — a shared-secret token (`Authorization: Bearer <jwt>`),
   claims: `sub`, `exp` (required, and at most 7d ahead unless the server raises `RESTACT_JWT_MAX_TTL_SECS`), `roles` (array), `groups` (array), `scope`
   (space-separated string), plus scalar claims for `claim:<k>=<v>` matchers.
4. **Anonymous** — no credentials. On a server with NO auth configured,
   anonymous may do everything (dev default). Once ANY auth is configured,
   anonymous may **read and invoke public actions but not mutate** (deploys,
   `:verb` writes, data-plane PUT/PATCH/DELETE → `401`).

Auth mode is **deployment config, not advertised in discovery** — you probe it.

## Client-side detection probes

| Probe | Result | Conclusion |
|---|---|---|
| `PUT /act/__probe` (tiny JSON body, no token) | `2xx` | no auth configured — anonymous-open (dev server); everything works untokened |
| same | `401` | auth IS configured; you need a credential for any mutation |
| request with your bearer token | still `401` | token invalid for this server: wrong secret, expired, wrong issuer/audience, the server only trusts a proxy header, or the operator refuses this subject |
| request with token | `403` | token accepted — the *policy* denies this subject (see policy-matchers.md) |

Clean up a successful probe object (`DELETE /act/__probe`) or use an object you
were going to write anyway.

## Getting a credential, by mode

- **Your own / dev server (HS256)**: mint one yourself — you know the secret:
  `RESTACT_JWT_SECRET=<the-secret> restactd token mint --sub alice --role admin`
  (or export `RESTACT_JWT_SECRET`). The secret must match the server's
  `RESTACT_JWT_SECRET` **exactly** or every token is silently rejected (`401`).
- **OIDC server**: you cannot mint. Obtain a token from the IdP (client
  credentials / device flow / whatever the operator supports) with the audience
  the server expects, and send it as `Authorization: Bearer <jwt>`.
- **Trusted-header server**: authentication happens at the proxy — log in
  through the proxy's flow; direct requests to the origin either fail or are
  anonymous. Application layers on top often expose their own
  `/auth/login` returning a ready-to-use HS256 token — check the app's docs.

## Operational gotchas

- Tokens are bearer credentials — don't log them, don't put them in URLs.
- `exp` is required on an HS256 token and capped by the server (default 7d); mint with a sane `--ttl` (default 1h).
- Idempotency-key replay and async-operation ownership are only honored for
  authenticated callers (all anonymous callers share one identity). On a server
  with auth configured, an anonymous `Prefer: respond-async` runs synchronously.
- Subjects are a flat namespace across HS256 and OIDC on the same server —
  `sub: alice` is the same principal either way.
