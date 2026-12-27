---
name: restact-host-config-deploy
description: Configure and deploy a REST:ACT host. Use when setting RESTACT_ environment variables, choosing a security posture, deploying restact via Docker, running the PostgreSQL active-active cluster, or working through the production checklist. Covers the config decision tree (local demo → durable+auth → hardened exposed → behind a reverse proxy → OIDC/JWKS → Postgres cluster), the critical anonymous-open default warning (no RESTACT_JWT_SECRET means anyone can upload/replace/delete any verb), storage and isolation and quota knobs, CORS, the ghcr.io/restact/restactd image, docker-compose.postgres.yml, and /readyz vs /healthz probes.
---

# Configuring and deploying a REST:ACT host

> If the restactd repo is checked out, prefer its canonical docs (`docs/`) — the references bundled here are self-contained distillations for when it is not.

The reference host is configured **entirely through environment variables**. Embedding a host
(restact-embed-host) changes nothing here — an embedded host *is* the stock host plus your
registrations, so every knob below applies unchanged.

## The one warning that matters first

> **The default configuration is OPEN — no access control.** With no `RESTACT_JWT_SECRET` set,
> every request is the `anonymous` principal, every uploaded verb is owned by `anonymous`, and any
> caller is therefore its owner. **Anyone can upload, replace the code of, re-policy, or delete any
> verb**, and treat undeclared object data as world-writable. This is intentional for the local
> `127.0.0.1` demo. **Never expose a host beyond localhost without `RESTACT_JWT_SECRET`.**

`restactd --version` prints the build (version, commit, features) and exits; `restactd --help` lists the options. Settings come only from `RESTACT_*` variables, never from arguments.

## The config decision tree

Six worked profiles, each a superset of the last. Pick the row that matches your exposure.

**1. Local demo** — open, ephemeral, localhost only. What you get out of the box.
```sh
cargo run -p restactd
```

**2. Durable + authenticated** (still localhost) — survives restart; auth on.
```sh
SECRET=$(openssl rand -base64 48)   # keep it: restactd token mint needs the same value
RESTACT_DATA_DIR=./data RESTACT_JWT_SECRET="$SECRET" cargo run -p restactd
```
The secret must be at least 32 bytes (`openssl rand -base64 48`); shorter is refused at boot, and so is the well-known example value `replace-with-at-least-32-random-bytes`.

**3. Hardened, exposed** — bind public, isolate per request, cap denial-of-wallet.
```sh
RESTACT_BIND=0.0.0.0:8080 RESTACT_ALLOWED_HOSTS=restact.example.com \
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_DATA_DIR=/var/lib/restact RESTACT_ISOLATION=process \
RESTACT_QUOTA_FUEL=1000000000 RESTACT_QUOTA_CALLS=10000 \
  cargo run -p restactd --release
```

**4. Behind an authenticating reverse proxy** — trust the identity the proxy forwards. **Only
safe when restact is reachable *solely* through that proxy and the proxy removes the client's
copies of every trusted header (identity, roles, groups, scopes) before setting its own** (no
signature check — a direct client could otherwise spoof any identity; appending is not enough,
since restact reads the first copy).
```sh
RESTACT_ALLOWED_HOSTS=restact.example.com \
RESTACT_TRUSTED_IDENTITY_HEADER=X-Auth-Request-Email \
RESTACT_TRUSTED_ROLES_HEADER=X-Auth-Request-Groups \
RESTACT_DATA_DIR=/var/lib/restact cargo run -p restactd --release
```

**5. Cryptographically verified OIDC/JWKS tokens** — vendor-neutral, no reachability assumption
(the production-grade successor to profile 4). All three vars required together; audience
validation is mandatory; the JWKS URL must be HTTPS; allow egress to the issuer on 443.
```sh
RESTACT_OIDC_ISSUER="https://tenant.example.com/" \
RESTACT_OIDC_JWKS_URL="https://tenant.example.com/.well-known/jwks.json" \
RESTACT_OIDC_AUDIENCE="restact-api" \
RESTACT_DATA_DIR=/var/lib/restact cargo run -p restactd --release
```

**6. Active-active PostgreSQL cluster** — N stateless nodes behind a load balancer sharing one
Postgres. Needs the `postgres` Cargo feature; use `sslmode=verify-full`; wire `/readyz`.
```sh
RESTACT_DATABASE_URL="postgres://u:p@db:5432/restact?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem" \
RESTACT_JWT_SECRET="$SECRET" RESTACT_ISOLATION=process \
  cargo run -p restactd --release --features postgres
```

## The knobs, by concern

Full table with defaults + effects in `references/config-cheatsheet.md`. The essentials:

- **Storage:** `RESTACT_DATA_DIR` (durable FsStore; absent → in-memory, lost on restart; set but
  unopenable/corrupt → fatal boot refusal, exit 1) ·
  `RESTACT_DATABASE_URL` (PostgreSQL, takes precedence, needs `--features postgres`).
- **Backup:** `restactd checkpoint` writes a verified snapshot of a filesystem store (offline, or through
  `POST /admin/checkpoint` when a server runs; a snapshot is a valid store root). `restactd restore --from DIR`
  replaces a stopped host's store with one and keeps the old store in `pre-restore-<time>`. Both refuse on
  PostgreSQL (use `pg_dump`/`pg_restore`). A snapshot carries grants and verb code, so restore only your own.
- **Audit:** `restactd audit ancestry` is read-only and takes no lock, so it runs beside a live server. It lists claimed
  ancestors, changed same-level precedence pairs and orphan definitions, then a `done (...)` line; exit 0 clean,
  3 findings, 1 cannot complete (half-restored store), 2 usage or not a store root. Run it with the server's environment
  and working directory: claims and orphans are listed only when the guard is on there, and what the host's own
  seeding wrote is shown as `host-bootstrap` and not counted. Remedy: `POST /admin/reown`, or `restactd reown` when the
  server is stopped.
- **Reown offline:** `restactd reown --from S --to S --path P [--subtree] [--dry-run] [--yes] [--json] [--no-secrets]` is the
  offline door to `POST /admin/reown`: same engine, no bearer, no `RESTACT_ADMIN_REOWN`. A real move takes the data-directory
  lock on a filesystem store (exit 6 while a server holds it; a dry run takes none) and runs as one more node on PostgreSQL.
  Set `RESTACT_SECRETS_URL`/`RESTACT_SECRETS_MOUNT` as the server has them, or pass `--no-secrets`; neither is exit 2.
- **Stop one person:** `restactd subject refuse <name> [--note TEXT]` (undo: `allow`; show: `list`) works beside a live server, on
  both stores. Within seconds every credential for the name is `401`, its streams end, and no schedule, subscription, hook or
  `runs_as=owner` verb starts as it (callers of those verbs get `503`). Nothing is deleted. It needs store access (a shell in the
  container as the store's user, or `RESTACT_DATABASE_URL`). Four zeros in its output can mean a misspelled name.
- **Auth (ordered chain):** trusted header → OIDC/JWKS → HS256 (`RESTACT_JWT_SECRET`) → anonymous.
- **Isolation:** `RESTACT_ISOLATION=process` (per-request worker; needs a durable backend). Workers are Landlock-confined by default, so the host refuses to start on a kernel or container without Landlock; `RESTACT_WORKER_CONFINEMENT=best-effort` or `off` runs them unconfined.
- **Denial-of-wallet:** `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` / `RESTACT_QUOTA_STORAGE_BYTES`;
  per-verb ceilings `RESTACT_MAX_VERB_FUEL` / `_MEMORY_MB` / `_WALL_MS`.
- **Exposure:** `RESTACT_BIND` (default `127.0.0.1:8080`; `0.0.0.0:8080` to expose) ·
  `RESTACT_ALLOWED_HOSTS` (the `Host` names served beyond `localhost`/`127.0.0.1`/`[::1]`; any other
  `Host` → `403`; **required** for a non-loopback bind or the host refuses to start; list the public
  name behind a proxy — ADR-0117) ·
  `RESTACT_CORS_ALLOW_ORIGIN` (unset → same-origin only; set an origin or `*` for browser clients —
  no credentials reflected, so `*` grants no new authority; the same list gates browser cross-origin
  `POST`/`PUT`/`PATCH`/`DELETE` and, while the facet is mounted, `/mcp`; a cross-site form or `text/plain` POST is refused
  even under `*`).
- **Feature switches:** `RESTACT_OBJECT_BINDING` (implicit/strict — also what authorizes
  *defining* a verb on a multi-tenant host: only `strict` requires owning the object the
  route binds to, and a `{id}` route is gated on its deepest concrete ancestor) ·
  `RESTACT_ACCESSOR_DISPATCH` · `RESTACT_LIFECYCLE_HOOKS` · `RESTACT_DISABLE_EVENTS` ·
  `RESTACT_DISABLE_SCHEDULES` · `RESTACT_CONSISTENCY` · `RESTACT_ADMIN_RESET` · `RESTACT_ADMIN_REOWN`. One feature has no
  switch at all: `openapi-document` (`service.openapi` / `GET /openapi.json`, ADR-0054) is generated
  and served unconditionally by the reference host — useful for a client (or the `restact mcp` MCP
  bridge) enriching tool/request schemas from your deployment's live surface. Point
  `RESTACT_OPENAPI_SPEC` at an OpenAPI 3.1 file (ADR-0055) to have that endpoint MERGE in your own
  base document — the only way to get the bare-object data plane documented there, since the
  generator only ever knows about deployed verbs; a bad file is fatal at startup.
- **Scripting tiers:** `RESTACT_JS_RUNNER_WASM` / `RESTACT_PY_RUNNER_WASM` (an installed binary finds them under
  `share/restactd/runners/`; `off` or an explicit path that can't be registered → that tier off, its MIME → `415`);
  optional `_SHA` pins for the untrusted-script TCB (a release build bakes its own).

## Production checklist (before exposing beyond localhost)

- [ ] `RESTACT_JWT_SECRET` set (or OIDC/trusted-header configured) — auth on.
- [ ] `$policy` checked on every object others can read: new objects are private to their owner, and `inherit:["read"]` on a folder opens what is below it.
- [ ] `RESTACT_DATA_DIR` set (durable; required for isolation).
- [ ] `RESTACT_ISOLATION=process` for cross-tenant memory isolation.
- [ ] `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` set.
- [ ] `RESTACT_REQUEST_TIMEOUT_MS` / `RESTACT_MAX_INFLIGHT` / `RESTACT_MAX_INFLIGHT_BODY_BYTES` / `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` / `RESTACT_MAX_BLOCKING_READS` / `RESTACT_SEND_BUFFER_BYTES` / `RESTACT_WORKER_TIMEOUT_MS` reviewed.
- [ ] `RESTACT_MAX_CONNECTIONS` sized for SSE streams + in-flight requests + idle proxy connections; `RESTACT_HEADER_READ_TIMEOUT_MS` above any fronting proxy's idle timeout; liveness through `RESTACT_PROBE_BIND`.
- [ ] `RESTACT_BIND` set deliberately, behind TLS termination.
- [ ] `RESTACT_ALLOWED_HOSTS` lists exactly the names clients use (avoid `*` unless the proxy pins `Host`).
- [ ] Management plane reachable only by trusted principals (policy review).
- [ ] A filtering proxy that inspects request bodies reads them as restactd does: a data-plane write body carries a media type (`415` otherwise), JSON escapes are decoded, repeated member names get `400` (see `docs/operate/production.md`, "Running behind a filtering proxy").
- [ ] If OIDC: all three vars set, JWKS is HTTPS, audience matches, egress to the issuer on 443 allowed.
- [ ] If Postgres: `sslmode=verify-full`, `/readyz` as readiness + `/healthz` as liveness,
      `max_connections` sized (see `references/docker-postgres.md`).

## Non-negotiable rules

- **Anonymous-open is localhost-only.** Setting `RESTACT_BIND=0.0.0.0` without auth publishes a
  wide-open control plane. The two go together. A non-loopback bind also needs
  `RESTACT_ALLOWED_HOSTS`, or the host refuses to start. With no auth configured it refuses a
  non-loopback bind too, unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set (never in production).
- **Trusted-header mode has a hard precondition** — restact reachable *only* via the proxy, which
  removes the client's copies of every trusted header (identity, roles, groups, scopes). Prefer
  OIDC where you can (no such assumption).
- **`RESTACT_ADMIN_RESET=public` on an exposed host is a wipe-the-world button** — gate it on a
  role/subject in any multi-tenant deployment.

## Related skills

- **restact-embed-host** (this plugin) — an embedded host inherits every knob here.
- **restact-build-application** (this plugin) — `RESTACT_OBJECT_BINDING` / `RESTACT_ADMIN_RESET`
  shape how a seed script behaves.
- **restact-conformance-validation** (this plugin) — a feature must be advertised (i.e. enabled
  here) to be tested.
