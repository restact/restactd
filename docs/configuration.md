# Configuration

The reference host is configured entirely through **environment variables**. This document lists
every variable, explains the security posture, and gives a production checklist.

## Environment variables

### Core

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_BIND` | `127.0.0.1:8080` | Bind address. Set `0.0.0.0:8080` to expose beyond localhost — **only with auth enabled** (see [Security](#security)). A non-loopback address also needs `RESTACT_ALLOWED_HOSTS`, or the host refuses to start ([ADR-0117](../spec/decisions/0117-host-allowlist-and-cross-origin-checks.md) D2). |
| `RESTACT_ALLOWED_HOSTS` | *(unset)* | Host names the server answers to, beyond the built-in `localhost`, `127.0.0.1` and `[::1]`, which are always accepted ([ADR-0117](../spec/decisions/0117-host-allowlist-and-cross-origin-checks.md)). A comma-separated list of DNS names or IP literals (IPv6 in brackets), matched case-insensitively against the request's `Host` on any port. Any other `Host` gets `403 forbidden`, on every route and on `/mcp`, except `/healthz` and `/readyz`. This is the DNS-rebinding defense. An entry with a port, scheme, path, leading dot or wildcard is a boot error. `*` alone accepts any `Host` and prints a boot warning; use it only when a proxy in front pins `Host`. **Required when `RESTACT_BIND` is not a loopback address**: without it the host refuses to start. The container image sets `localhost`. A host behind a reverse proxy that forwards the public `Host` must list the public name. Deployment config, not advertised in discovery. |
| `RESTACT_CORS_ALLOW_ORIGIN` | *(unset)* | Cross-origin access for browser clients ([ADR-0041](../spec/decisions/0041-cors-for-browser-clients.md)). **Absent/empty → CORS off** (same-origin only — the bundled site/playground call same-origin and need nothing). Set to an exact origin (e.g. `http://localhost:8090`, or a comma-separated list) or `*` to emit `Access-Control-*` headers + answer preflight `OPTIONS`, so a browser client on another origin can call the API. Allowed methods GET/POST/PUT/PATCH/DELETE/OPTIONS; request headers `authorization`/`content-type`/`idempotency-key`/`if-match`/`if-none-match`/`prefer`/`last-event-id`; exposes `etag`/`location`/`restact-read-set`/`restact-read-set-coarse` ([ADR-0083](../spec/decisions/0083-targeted-live-view-invalidation.md)). A configured origin list also admits `Origin: null` for a path-scoped sub-token's cross-origin read ([ADR-0092](../spec/decisions/0092-path-scoped-sub-tokens.md) D6). **No credentials reflected** (bearer-token auth, not cookies) — so `*` is legal and CORS grants no new authority. The same list drives the cross-origin check on `POST`/`PUT`/`PATCH`/`DELETE` and on every `/mcp` request ([ADR-0117](../spec/decisions/0117-host-allowlist-and-cross-origin-checks.md) D3): a browser request from another origin is refused with `403` unless its origin is listed here, or this is `*` and the request needed a CORS preflight (a JSON body or another non-simple `Content-Type`, or a method other than `POST`; an `Authorization` header does not count, since a browser or proxy can attach one without a preflight). A cross-site form or `text/plain` POST is refused even under `*`. Clients that send no `Origin` (curl, SDKs, servers) are unaffected. Deployment config, not advertised in discovery. |
| `RESTACT_SITE_DIR` | `site` | Directory the static website + playground are read from when the site is on, and where the example-verb bootstrap finds `examples/` in every mode. |
| `RESTACT_BUILTIN_SITE` | *(unset)* | **Stock `restactd` binary only.** Set `1`/`true` (trimmed, case-insensitive; anything else, including a typo, stays off) to mount the built-in static website + playground and the `repo_doc` in-repo-docs fallback ([ADR-0106](../spec/decisions/0106-builtin-site-off-by-default.md)). **Off by default** — the reason is the same working-directory disclosure `repo_doc` serves (see [Security](#security)). Read only in `configure_host()`, never by `run()`/`serve()`, so it has **no effect on an embedding binary**, which uses `HostBuilder::with_builtin_site()` in code instead. |
| `RESTACT_MCP` | *(off)* | Set `1`/`true` to mount the remote MCP facet at `/mcp` ([ADR-0093](../spec/decisions/0093-remote-mcp-facet.md)) and advertise the `mcp-facet` discovery feature; unset, `/mcp` does not exist. Streamable HTTP, stateless (`GET /mcp` returns `405`). Every request authenticates through the ordinary identity chain, so an anonymous-open host serves the facet anonymous-open too; path-scoped sub-tokens and delegated tokens are refused. The tool set is fixed: `invoke_verb`, `list_verbs`, `list_objects`, `get_object` (no raw writes, no deploy). Each tool runs through the same dispatch, policy and quota path as the equivalent HTTP request. `/mcp` enforces `RESTACT_ALLOWED_HOSTS` and refuses a cross-origin `Origin` on every method, as described under `RESTACT_CORS_ALLOW_ORIGIN` ([ADR-0117](../spec/decisions/0117-host-allowlist-and-cross-origin-checks.md)). Implemented in `host/src/mcp_facet.rs`. |
| `RESTACT_DATA_DIR` | *(unset)* | Enables the durable content-addressed `FsStore` at this path. **Absent → in-memory, ephemeral** (everything is lost on restart) — that path is unchanged. **Set, but `FsStore::open` fails for any reason** (an unwritable directory, or a corrupt `deployments.json`/`registrations.json`/`format.json`) **is a FATAL boot refusal** (ADR-0100's F-2 amendment, 2026-09-24) — matching a bad `RESTACT_DATABASE_URL` below; it never silently (or loudly) falls back to an ephemeral store, which would lose every write at the next restart. |
| `RESTACT_DATABASE_URL` | *(unset)* | Enables the optional **PostgreSQL active-active backend** ([ADR-0050](../spec/decisions/0050-postgres-active-active-backend.md)) — N stateless nodes behind a load balancer sharing one Postgres. Takes precedence over `RESTACT_DATA_DIR`. **Requires the `postgres` Cargo feature** (else a warning + fallback to the filesystem/in-memory store). A bad URL is fatal. See [Clustering](#clustering--horizontal-scaling-postgresql) for the full `RESTACT_PG_*` knobs. |
| `RESTACT_OPENAPI_SPEC` | *(unset)* | Path to an operator-authored OpenAPI 3.1 **base document** ([ADR-0055](../spec/decisions/0055-operator-supplied-openapi-base.md)) that `GET /openapi.json` merges with the live generated parts on every request: `info."x-restact"` and each verb's `x-restact-verb` always stay live, a path/method the base already documents keeps the operator's own operation object (only its descriptor is refreshed), and everything else — notably the data plane, which the generator never documents on its own — passes through untouched. `.yaml`/`.yml` parses as YAML, anything else as JSON. **Absent → exactly today's fully-generated document.** A missing file or a syntax error is fatal at startup. See `openapi/examples/library.openapi.yaml` for a worked example. |

### Clustering / horizontal scaling (PostgreSQL)

The default host is single-node — all shared state lives in-process. Setting
`RESTACT_DATABASE_URL` (on a binary built with the `postgres` feature:
`cargo build -p restactd --features postgres`) points N equal nodes at one PostgreSQL
so object writes (advisory-lock-serialized — no lost updates), schedules (fire once
cluster-wide, with failover), idempotency + async operations, quota, and SSE/events all
span the cluster ([ADR-0050](../spec/decisions/0050-postgres-active-active-backend.md)).
When unset, or built without the feature, behavior is **byte-identical to today** — this is
a secondary backend, not a replacement. It is a storage/deployment choice and is **not**
advertised in discovery.

**Connection security is fail-safe (no silent plaintext).** The DB connection defaults to
`sslmode=require`; the downgradeable modes (`disable`/`allow`/`prefer`) are **refused**
unless `RESTACT_PG_ALLOW_PLAINTEXT=1` (the loopback/dev opt-out — a throwaway `postgres:16`
has no TLS). Use `sslmode=verify-full` (with a CA) for MITM protection in production.

**Degradation on a DB error.** The idempotency claim **fails closed** (`409`), and the cross-node
quota read **fails open** (logged as `restact.pg.quota read_failed fail_open=true`). The prune is
leader-elected: one node per tick, via `pg_try_advisory_lock`.

The container image has a `-pg` variant (`WITH_PG=true`), and `scripts/postgres-test.sh` verifies
the backend.

Postgres has no analogue of the in-memory FIFO caps, so a background prune (leader-elected —
one node per tick) bounds the idempotency / operations / event_log / subscription_fires
tables; the `RESTACT_PG_*` knobs below tune it and the connection pools.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_PG_ALLOW_PLAINTEXT` | *(unset)* | Boolean. `1`/`true`/`on`/`yes` (trimmed, case-insensitive) permit a plaintext/downgradeable DB link (`sslmode=disable`/`allow`/`prefer`); unset or `0`/`false`/`off`/`no` refuse it; any other value, including an empty one, **refuses boot** naming the variable. The loopback/dev/CI opt-out; never set it for a DB reached over an untrusted network. |
| `RESTACT_PG_POOL_SIZE` | `16` | Query connection pool size (per node). |
| `RESTACT_PG_LOCK_POOL_SIZE` | `16` | Advisory-lock-holder pool size — the **per-node concurrent-object-write ceiling** (each write holds one lock connection for its critical section). Raise it for write-heavy clusters. |
| `RESTACT_PG_RUNTIME_THREADS` | `4` | Worker threads on the backend's dedicated Tokio runtime. |
| `RESTACT_PG_STATEMENT_TIMEOUT_MS` | `30000` | Server `statement_timeout` — bounds a stuck write body OR a hot-key advisory-lock wait. `0` disables the server-side bound (the `with_locks` calling thread is still bounded by `RESTACT_PG_OP_TIMEOUT_MS`, but a contended lock can then tie up a lock-pool connection until it drops — **not recommended**). |
| `RESTACT_PG_ACQUIRE_TIMEOUT_MS` | `10000` | Pool-acquire timeout (the Nth concurrent writer past the lock pool fails fast instead of parking). |
| `RESTACT_PG_OP_TIMEOUT_MS` | *(stmt timeout + 5000)* | Hard ceiling on how long a sync store call parks the calling thread waiting on the dedicated runtime/DB. Also backstops the `with_locks` advisory-lock acquire (the one PG path that doesn't flow through the generic sync bridge). |
| `RESTACT_PG_CONNECT_ATTEMPTS` | `5` | Bounded retry on a **transient** startup connect (a slow/restarting/failing-over DB), so a node doesn't crash-loop. A bad URL / disallowed TLS mode is still fatal immediately. |
| `RESTACT_PG_CONNECT_TIMEOUT_SECS` | `180` | Overall connect budget across the retry schedule. |
| `RESTACT_PG_PRUNE_INTERVAL_SECS` | `300` | How often the leader node prunes the unbounded tables. |
| `RESTACT_PG_RETENTION_SECS` | `3600` | Age after which settled idempotency keys + async operations are pruned. |
| `RESTACT_PG_EVENT_LOG_CAP` | `10000` | Most-recent-N (by seq) `event_log` rows kept for SSE replay — a **global** window across all topics (coarser than the in-memory per-topic ring: a high-volume topic can evict a quiet topic's `Last-Event-ID` backlog). The `subscription_fires` dedup window tracks it. |

> **Process isolation composes with PostgreSQL.** `RESTACT_ISOLATION=process` needs
> no data dir under PG: the worker subprocess inherits `RESTACT_DATABASE_URL` and shares
> the same database (a single lazy connection), so its `object.set`/`set-at` commits
> serialize cluster-wide through the same advisory locks; the parent owns the prune loop, the event transport and the
> quota debit. Size `max_connections` accordingly
> (see the checklist).

### Authentication & authorization

restact resolves the caller's identity through an **ordered chain** (ADR-0026): a trusted
forwarded-identity header (if configured) is consulted first, then a cryptographically-verified
OIDC/JWKS bearer JWT (if configured), then an `Authorization: Bearer` HS256 token, then the
anonymous fallback. The first source that yields a non-anonymous principal wins.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_TRUSTED_IDENTITY_HEADER` | *(unset)* | **Enable switch** for trusted forwarded-identity (ADR-0026, Phase 1 — no signature check). Name of the request header carrying the subject (an email or user id) → `Principal.subject`. Trusted **at face value**; see the caveat below. Absent → feature off; set but blank or not valid Unicode **refuses boot**. |
| `RESTACT_TRUSTED_ROLES_HEADER` | *(unset)* | Optional. Header with comma/whitespace-separated roles → `Principal.roles`. Needs `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_TRUSTED_SCOPES_HEADER` | *(unset)* | Optional. Header with whitespace-separated scopes → `Principal.scopes`. Needs `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_TRUSTED_GROUPS_HEADER` | *(unset)* | Optional. Header with comma/whitespace-separated groups → `Principal.groups` (for the `group:` policy matcher; ADR-0032). Needs `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_OIDC_ISSUER` | *(unset)* | Expected `iss` claim. One of the three vars that **enable OIDC/JWKS verification** (ADR-0026, Phase 2); all three are required together. Setting any `RESTACT_OIDC_*` variable, even to an empty value, without all three of issuer, JWKS URL and audience non-blank **refuses boot**, naming the missing variables (never a host with OIDC silently off). |
| `RESTACT_OIDC_JWKS_URL` | *(unset)* | URL of the issuer's JWKS (signing keys). **Must be `https://`** (a remote plaintext URL **refuses boot** — the JWKS is the crypto trust root and a plaintext fetch is MITM-able; `http://` is allowed only to any **loopback** host — `localhost`, any `127.0.0.0/8` address, or `::1` — as parsed by the fetcher's own URL parser, for dev/test; a URL that fails to parse at all refuses boot). **Redirects are not followed** — the JWKS URL must be the final URL. Fetched size-capped, cached (TTL + throttled refetch on unknown `kid`), **fail-closed** on fetch failure. |
| `RESTACT_OIDC_AUDIENCE` | *(unset)* | Expected `aud` claim. **Audience validation is mandatory** — there is no way to disable it. |
| `RESTACT_OIDC_JWT_HEADER` | `Authorization` | Optional. Request header carrying the token (a leading `Bearer ` is stripped). An invalid header name refuses boot. Custom headers (e.g. a proxy-forwarded `X-Id-Token`) carry the raw JWT. |
| `RESTACT_OIDC_SUBJECT_CLAIM` | `sub` | Optional. Claim mapped to `Principal.subject`. |
| `RESTACT_OIDC_JWKS_TTL_SECS` | `3600` | Optional. JWKS cache TTL in seconds. A value that is not a whole number (empty included) refuses boot. |
| `RESTACT_JWT_SECRET` | *(unset)* | Enables HS256 bearer-token auth and the MOO owner/public policy. **Absent → anonymous-only** (see warning below); **set but empty, blank or not valid Unicode refuses boot**. Once ANY auth is configured (this, the `RESTACT_OIDC_*` set or `RESTACT_TRUSTED_IDENTITY_HEADER`), an anonymous caller may not mutate — deploy, `:verb` management writes and data-plane `PUT`/`PATCH`/`DELETE` answer `401` (so an unauthenticated caller cannot match the `owner` matcher of an anonymously-owned or bootstrapped resource and seize it); reads and execute-policy-gated action invocation stay open. **The subject `anonymous` is reserved** (restact#276): an absent `$owner` resolves to `anonymous`, so a credential carrying that exact, case-sensitive subject (an HS256 bearer or sub-token, an OIDC token, the trusted identity header, the remote MCP facet, an exchange `actor_token`) would own every ownerless object and pass the anonymous-mutation rule above; it is refused `401` on every path (and a stored delegation grant whose subject is `anonymous` never yields a delegated principal), whether or not delegation is on. The bearer and OIDC refusals carry the same body as an invalid credential on that path; the trusted-header refusal carries its own plain "credential is not accepted" detail. Near-misses such as `Anonymous` stay ordinary subjects. Idempotency replay and async-operation ownership are honored only for an authenticated caller: anonymous callers share one label, so an anonymous `Idempotency-Key` is ignored and its operation ids carry an unguessable random suffix. |

> **OIDC/JWKS verification (ADR-0026 Phase 2)** cryptographically verifies a forwarded RS256/ES256
> JWT against the issuer's published keys — the production-grade successor to Phase 1's header trust
> (switch from a demo to real verification by config alone). The verification algorithm is **pinned
> from the JWK** (`RSA`→RS256, `EC P-256`→ES256), never from the token header, so an alg-confusion
> or `alg:none` token is rejected; `iss`/`aud`/`exp`/`nbf`/`iat` are all validated, fail-closed
> (including a zero/unavailable wall clock). When both OIDC and HS256 are configured on the same
> header, OIDC wins on success. Only a token that is not an OIDC token (not a JWT, or no `kid`)
> falls through to HS256, so HS256 service tokens still authenticate; a token that fails OIDC
> verification (bad signature, unknown `kid`, expired, wrong `aud`, JWKS unreachable) is `401`. A
> present-but-invalid token never silently becomes anonymous. Like the other
> auth modes this is deployment config — it is **not** advertised in discovery and is not a
> conformance feature. Validate a deployment with `scripts/oidc-test.sh` (`make oidc-test`).
>
> **Operational notes.**
> - **Key rotation window.** A JWKS refetch (triggered by an unknown `kid`) is throttled to at most
>   once per ~60s to bound a bogus-`kid` flood. So for up to ~60s after the issuer rotates signing
>   keys, a token signed with the brand-new key may intermittently `401` until the cache refreshes —
>   it **fails closed and self-heals**. Keep `RESTACT_OIDC_JWKS_TTL_SECS` comfortably below your
>   issuer's key-rotation cadence.
> - **Blocking pool.** OIDC verification runs on the same blocking pool as verb execution; keep
>   `RESTACT_MAX_INFLIGHT` enabled (the default) — it bounds how many concurrent verifications (and
>   thus pool threads) an OIDC-header flood can consume.
> - **Outbound egress.** With OIDC enabled, restact makes **outbound HTTPS** to `RESTACT_OIDC_JWKS_URL`
>   (the IdP's JWKS endpoint) — a new egress requirement for a host that otherwise makes no outbound
>   calls. In egress-restricted deployments (k8s `NetworkPolicy`, locked-down containers, air-gapped),
>   **allow egress to the issuer host on 443**; a blocked JWKS fetch fails closed (all OIDC tokens →
>   `401`). The Mozilla CA roots are compiled into the binary (`webpki-roots`), so no OS CA store is
>   required.
> - **One identity source per subject namespace.** Principals from OIDC and HS256 share a flat
>   subject namespace (no issuer prefix), so an HS256 token with `sub:"alice"` and an OIDC token for
>   `alice` are the same principal for ownership/ACLs. If you enable both, ensure their subject
>   namespaces don't overlap (or rely on one source); a leaked HS256 secret could otherwise
>   impersonate an OIDC subject.

> ⚠️ **Trusted-header mode trusts the header at face value — only enable it when restact is
> *exclusively* reachable through a trusted proxy that sets this header and strips any client-supplied
> copy.** With it on, restact performs **no** signature check (that is Phase 2): if a client can reach
> restact directly, it can spoof any identity by sending the header. The proxy authenticates the user
> (Cloudflare Access, oauth2-proxy, Authelia, Keycloak, Tailscale Serve, Traefik forward-auth, …) and
> forwards the result; restact stays vendor-neutral. When both a trusted header and a bearer token are
> present, **the trusted header wins** (precedence above); an absent/empty header falls through to the
> bearer path, so service tokens still authenticate there. On startup the host logs which header is
> trusted (`auth: trusted identity header '<name>' enabled …`) so the mode is never a silent surprise.
>
> An operator plugs in whatever header their proxy emits, e.g. `Cf-Access-Authenticated-User-Email`
> (Cloudflare Access), `X-Auth-Request-Email` (oauth2-proxy), or `Remote-User` (Authelia).

> **Verb policy matchers (ADR-0032).** A verb's policy (`GET`/`PUT /v1/<obj>:<verb>/policy`) gates
> `read`/`execute`/`write`, each an OR-list of canonical matchers — `public`, `owner`, `sub:<id>`,
> `role:<r>`, `group:<g>`, `scope:<s>`, `claim:<k>=<v>` (the same vocabulary as per-property ACLs and
> object `$policy`). A single matcher may be written/read as a bare string; a list is a JSON array.
> `public`/`owner` remain the defaults. **Durable-store note:** a multi-matcher policy is persisted as
> a JSON array, so **once any verb uses one, downgrading restact to a pre-ADR-0032 build is unsupported**
> (the old build can't read the array and refuses that record — the safe direction); re-policy to a
> single matcher before downgrading, or roll forward.

### Isolation

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ISOLATION` | *(unset)* | Set to `process` for per-request worker-process isolation. **Requires `RESTACT_DATA_DIR` _or_ `RESTACT_DATABASE_URL`** (the worker re-opens whichever durable backend the parent uses; [ADR-0019](../spec/decisions/0019-process-isolation-backend.md) / [ADR-0050](../spec/decisions/0050-postgres-active-active-backend.md) Phase 8). |
| `RESTACT_WORKER_TIMEOUT_MS` | `30000` | Kill deadline for a process-isolation worker. |
| `RESTACT_COMPILE_CACHE_DIR` | `$XDG_CACHE_HOME/restactd`, else `$HOME/.cache/restactd` | Where compiled verb components are cached between runs and shared with process-isolation workers ([ADR-0119](../spec/decisions/0119-verified-compile-cache.md)). Each entry is sealed with an HMAC and checked before it is loaded; an entry that fails the check is recompiled, never loaded. `off` (any letter case) disables the disk cache, and then every worker compiles each component it loads. The directory must be owned by the server's user and not group- or world-writable, or the cache is disabled with a warning. A root that is a symbolic link turns the cache off with a warning. wasmtime's own `~/.cache/wasmtime` and `~/.config/wasmtime/config.toml` are not used. |
| `RESTACT_COMPILE_CACHE_KEY_FILE` | `<cache dir>/key` (generated, mode 0600) | The HMAC key for cache entries: a file of 32 to 4096 bytes, used as-is. Point it at a read-only secret on a different filesystem from the cache, so that someone who can write the cache cannot forge entries. A set but missing, unreadable or wrongly sized file refuses boot. |
| `RESTACT_COMPILE_CACHE_MAX_BYTES` | `2147483648` (2 GiB) | Size cap for the running engine's cache entries, enforced at boot by deleting the oldest entries down to three quarters of the cap. The same sweep removes the directories of other engine configurations whose newest entry is over 30 days old. A value that is not a number falls back to the default, with a boot warning. |

### Quotas & rate limiting

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_QUOTA_FUEL` | *(unset)* | Per-tenant cumulative **compute** (fuel) cap. Enforced on **both** backends — fuel is debited under process isolation too ([ADR-0022](../spec/decisions/0022-review-hardening-decisions.md)). |
| `RESTACT_QUOTA_CALLS` | *(unset)* | Per-tenant cumulative invocation cap. |
| `RESTACT_QUOTA_WINDOW_SECS` | *(unset)* | Accounting **window** for the fuel/calls quotas ([ADR-0057](../spec/decisions/0057-windowed-quota.md)): a tenant's tally expires this many seconds after its window opened, turning the lifetime circuit breaker into a per-window budget. `86400` gives each tenant a **rolling daily budget measured from its first debit** (each tenant rolls over independently — not a global midnight reset), and a full-budget burst at a window boundary can briefly reach ~2× the cap (the soft-cap overshoot semantics). Unset/`0` → lifetime cumulative (the prior behavior — a tripped tenant stays tripped until a restart or [admin reset](../spec/decisions/0047-admin-clean-reset.md)). The reset is **lazy** (an expired tally reads as zero; the next debit restarts the window) — no sweeper. On PostgreSQL the rollover is judged by the **DB clock**, so all nodes agree (enabling the window on an existing deployment starts every pre-existing tenant's window at migration time). **Storage is not windowed** — stored bytes are a level, not a rate. A windowed 429 carries an honest `Retry-After` (the tenant's actual remaining window) and a `detail` naming the tripped dimension; startup echoes the resolved posture and **warns if the value doesn't parse** (whole seconds only — `1h` is not accepted) instead of silently falling back to lifetime. |
| `RESTACT_QUOTA_STORAGE_BYTES` | *(unset)* | Per-tenant cumulative **storage** cap for binary object values ([ADR-0053](../spec/decisions/0053-data-plane-enablers-query-negotiation-binary.md)). A separate dimension from fuel/calls — blobs live off the size-capped attribute map, so without this a loop of media `PUT`s is unmetered storage (denial-of-wallet). Checked **before** a blob `PUT` writes (an over-cap `PUT` → `429`, not a rollback); `RESTACT_MAX_BLOB_BYTES` separately bounds a *single* blob. **Note:** the tally is in-process **per node**, so on a PostgreSQL cluster the effective cap is N× the configured value (like the documented best-effort fuel/calls degradation under a DB error); cross-node-exact storage accounting is a follow-up. |
| `RESTACT_REQUEST_TIMEOUT_MS` | `60000` | Outer HTTP request timeout (`408` on elapse). `0` disables both this timeout and the body deadline below. The SSE subscribe path (a bare-object `GET` with `Accept: text/event-stream`) is exempt and is bounded instead by `RESTACT_SSE_MAX_SECS`; it is exempt only while eventing is on (with `RESTACT_DISABLE_EVENTS` set it is an ordinary request). The exemption is scoped to the real subscribe path, so a verb invocation that spoofs the `Accept` header cannot bypass the deadline (M2). The same value is also a hard deadline on the whole request-BODY transfer on every route, the SSE subscribe shape included (`408` `timeout` problem when it elapses mid-body), so a client that declares a large `Content-Length` and trickles bytes cannot hold a `RESTACT_MAX_INFLIGHT` permit past it (restact#215). |
| `RESTACT_MAX_INFLIGHT` | `256` | Global in-flight request cap. `0` disables. |
| `RESTACT_MAX_WASM_INFLIGHT` | `256` | Global cap on concurrently-EXECUTING wasm invocations, held until the wasm finishes (independent of the HTTP request). `0` disables. |
| `RESTACT_MAX_VERB_FUEL` | `100000000000` | Server **ceiling** an uploader-requested per-verb `?fuel=` is clamped to, so a malicious upload can't self-grant unbounded compute (M1). High by default — the wall-clock ceiling is the real CPU-time bound. |
| `RESTACT_MAX_VERB_MEMORY_MB` | `512` | Server ceiling each uploader-requested per-verb `?mem_mb=` is clamped to (M1); an overflowing `mem_mb` is rejected `400`. Also sizes the pooling allocator's per-slot memory reservation (virtual address space, not resident memory), so every grant the clamp approves is one the pool can back; a ceiling too large for the pool to reserve falls back to the on-demand allocator with a startup warning. |
| `RESTACT_MAX_VERB_WALL_MS` | `30000` | Server ceiling each uploader-requested per-verb `?wall_ms=` is clamped to (M1) — the real per-frame CPU-time bound. |

### Eventing, lifecycle & object features

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_DISABLE_EVENTS` | *(off)* | Set `1`/`true` to turn eventing OFF — the complete kill-switch ([ADR-0039](../spec/decisions/0039-lifecycle-hooks-and-events.md)): the discovery `event-subscriptions` and `verb-subscriptions` tokens are omitted, host auto-publish, the guest `event.publish` capability and the subscription-delivery loop go inert (subscription registration answers `501`), and the SSE endpoint falls through to the data-plane representation. |
| `RESTACT_DURABLE_EVENTS` | *(off)* | Set `1`/`true` to persist a bounded global event log to the durable store (needs `RESTACT_DATA_DIR`), so the SSE replay ring survives a restart; absent → in-memory only. **Ignored under `RESTACT_DATABASE_URL`** — the PostgreSQL `event_log` is the cross-node transport, so durability is always-on. |
| `RESTACT_DISABLE_SCHEDULES` | *(off)* | Kills the schedule timer ([ADR-0045](../spec/decisions/0045-schedules-and-subscriptions.md)): schedule registration answers `501` and the `schedules` discovery token is omitted. Set `1`/`true`/`on`/`yes` (trimmed, case-insensitive). Topic subscriptions are switched off by `RESTACT_DISABLE_EVENTS`, not by this. |
| `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` | `10` | Registration floor for a schedule's `intervalSeconds`. A value that does not parse as a whole number falls back to the default. |
| `RESTACT_MAX_SCHEDULES` | `32` | Per-tenant cap on live schedule registrations. |
| `RESTACT_MAX_SUBSCRIPTIONS` | `32` | Per-tenant cap on live topic-subscription registrations. |
| `RESTACT_SUB_MIN_GAP_MS` | `1000` | Minimum gap between two firings of ONE subscription — the bound on a publish→fire→publish loop. |
| `RESTACT_CONSISTENCY` | `conditional` | Advertised and enforced consistency level ([ADR-0013](../spec/decisions/0013-consistency-and-transactions.md), [ADR-0046](../spec/decisions/0046-atomic-invocation-consistency.md)). `conditional` is per-key last-writer-wins. `atomic-invocation` buffers a verb invocation's WHOLE write set (bound instance, bound shared, and foreign `set-at` targets) and commits it together under sorted per-key locks at frame success; a trap or any commit-time refusal discards all of it. Any other value falls back to `conditional`. Reaches the isolation worker through the environment, so both backends commit identically. Crash atomicity (an `FsStore` journal) is not implemented. At `atomic-invocation` the host refuses `set-at-if` (`unsupported-consistency`, no compare, no write) and withdraws the `object-cas` discovery token, because a synchronous CAS commit cannot join a buffered frame. |
| `RESTACT_MAX_SSE_STREAMS` | `256` | Cap on concurrent SSE subscriptions; past the cap a new subscribe is refused (`503`). `0` → unbounded. |
| `RESTACT_SSE_MAX_SECS` | `3600` | Max lifetime of one SSE stream before it ends and the client reconnects with `Last-Event-ID`. |
| `RESTACT_LIFECYCLE_HOOKS` | *(on)* | Set `off`/`0`/`false` to make a deployed `onCreate`/`onChange`/`onDelete` hook inert (suppresses server-initiated invocation; [ADR-0035](../spec/decisions/0035-lifecycle-hooks-on-crud.md)/[ADR-0039](../spec/decisions/0039-lifecycle-hooks-and-events.md)). `PUT` fires `onCreate` (new object) or `onChange` (existing), `DELETE` fires `onDelete`; hooks fire on a data-plane write and on an in-verb `object.set`/`set-at`. Reserved hook names must be **actions**, resolved up the ancestry/`{id}` chain, and run under **registrant authority**: as the hook's OWNER, charged to the owner's quota, with the owner's identity and `object` capabilities rather than the triggering caller's (the triggering subject rides in the payload as information only). Invocation goes through the normal path (limits, owner quota, execute policy), is synchronous and best-effort (a hook error is logged and the mutation kept), and a hook→write→hook chain is bounded at depth 4 (`MAX_HOOK_DEPTH`). Under `RESTACT_ISOLATION=process`, a hook fired from a capability write runs in the worker, where its compute is not charged to the registrant's real quota — a bounded under-count, not a DoS. Advertised as `service.lifecycleHooks` and the `lifecycle-hooks` feature. |
| `RESTACT_OBJECT_BINDING` | `strict` when authentication is configured (`RESTACT_JWT_SECRET`, the `RESTACT_OIDC_*` set or `RESTACT_TRUSTED_IDENTITY_HEADER`), otherwise `implicit` | Object↔verb coupling ([ADR-0030](../spec/decisions/0030-object-binding-modes.md)): `implicit` (independent planes), `auto-create` (deploying on a missing object creates it, caller-owned), or `strict` (`409`). **The coupled modes are also what authorizes *defining* a verb on a multi-tenant host** — see [Who may define a verb where](#who-may-define-a-verb-where); under `implicit` any authenticated caller may define a verb at any not-yet-registered route, including under another principal's object paths. An authenticated host that sets `implicit` explicitly boots with a `warning:` naming this ([ADR-0113](../spec/decisions/0113-authenticated-host-defaults-to-strict-binding.md), restact#282); an unrecognized value on an authenticated host falls back to `strict`. In the coupled modes, deploying a verb on an *existing* object requires owning it (verb owner ⊆ object owner; anonymous-open is transparent), and `DELETE /v1/<obj>` cascades to the object's bound verbs and shared state. Advertised in discovery as `service.objectBinding`. |
| `RESTACT_DELEGATION` | *(on)* | ADR-0109 D12. Unset or `on` (trimmed, case-insensitive) leaves delegated tokens enabled; `off` disables them AND revokes every stored grant before the first request (booting `on` again revives none). Any other value (`0`, `false`, `no`, ...) **refuses boot** naming the variable. With the switch on and `RESTACT_JWT_SECRET` set, the host advertises `delegated-tokens` and `delegated-client-actors` (with `serviceConfig.delegation`), mounts the grants API, `POST /v1/tokens/exchange` and `POST /v1/tokens/grants/redeem`, and recognises delegated tokens; with the switch `off`, or with no signing secret, all of these are off together (the routes answer 404 and a delegated token is a 401). While `delegated-client-actors` is advertised, an ordinary credential (bearer, sub-token, trusted identity header, OIDC token) whose subject begins `client:` is refused 401 (ADR-0109 D8), so a principal cannot pose as a client actor. The exchange and redeem rate limits key on the TCP peer: a router served without connect info (in-crate construction only; the stock host always supplies it) rate-limits every caller as one source (ADR-0109 honest limit 22). On a multi-node deployment a node running `off` also treats every grant as not live, even one another node created after it booted: mixed settings fail closed (D12). A node with no signing secret is paused, not revoked: with the switch unset it advertises and mounts nothing, and it also treats every grant as not live, so stamped actions, hooks and registration firings stop running on it (`403 delegation-bound` for a stamped request); grants are left untouched and run again when the node boots with a secret. One computed value (switch not `off` AND a signing secret) feeds all of these, and a `RESTACT_ISOLATION=process` worker is told it explicitly (the parent sets `RESTACT_DELEGATION=on|off` on the spawn, since the worker never sees the secret). |
| `RESTACT_MAX_BLOB_BYTES` | `8388608` (8 MiB) | Per-blob size ceiling for **binary object values** ([ADR-0053](../spec/decisions/0053-data-plane-enablers-query-negotiation-binary.md)): a non-JSON `PUT /v1/<obj>` stores the body as a content-addressed blob (a `$blob` reference in the object's attrs); a `GET` serves the bytes with the stored Content-Type + a content-hash ETag. An upload over the cap is `413`. The bytes live in the blob store, independent of the per-object attribute-map cap; advertised as the `binary-values` feature. |
| `RESTACT_ACCESSOR_DISPATCH` | *(on)* | Set `off`/`0`/`false` so a bare-object CRUD request always serves stored data instead of dispatching to a defined accessor verb ([ADR-0031](../spec/decisions/0031-object-policy-inheritance-accessors.md), ADR-0037). Candidates are tried in preference order and the first deployed one wins: `GET`→`:get` then `:list` (collection enumeration), `PUT`→`:update`, `PATCH`→`:set` (partial write) then `:update`, `POST`→`:create`, `DELETE`→`:delete`. When on but no accessor resolves, CRUD serves stored data unchanged. Advertised as `service.accessorDispatch` and the `active-properties`, `bare-path-accessor-dispatch` and `set-list-accessors` features. Also ADR-0031: an owner-settable object `$policy` (`{read,write,delete}`, canonical matchers; default public-read, owner-write, owner-delete; feature `object-policy`) gates CRUD, and a per-property `inherit` flag opts a property into value inheritance up the object ancestry (feature `property-inheritance`). |
| `RESTACT_POLICY_INHERITANCE` | *(off)* | Set `1`/`true` to enable prefix-inherited object policy ([ADR-0062](../spec/decisions/0062-prefix-inherited-object-policy.md)): an object lacking its own `$policy` resolves its effective policy from the nearest ancestor `$policy` marked `inherit:true`, and a first write under such an anchor is admission-gated. Unset → the resolver never walks ancestors, and behavior and discovery are byte-identical to a host without it; the `object-policy-inheritance` feature token is advertised only when on. The same variable reaches the isolation worker, so both backends resolve identically. |
| `RESTACT_ACCESS_LOG` | *(off)* | Set `1`/`true` to log access to stderr (method, path, subject, status; never object values; [ADR-0028](../spec/decisions/0028-object-collection-listing.md)). **What it covers**, precisely: the object data plane (`GET`/`PUT`/`DELETE` and accessor dispatch), the `GET /v1` collection listing, SSE subscribe (logged with the synthetic method `GET-SSE`), registration create (`POST /v1/{noun}`) and delete, the sub-token mint (logged at `/tokens/sub`, without the `/v1` prefix the other lines carry), the delegated-grant endpoints and token exchange (`/v1/tokens/grants`, `/v1/tokens/grants/redeem`, `/v1/tokens/exchange`; ADR-0109), and (C.8) an MCP `tools/call` (logged with the synthetic method `MCP`, `path` the tool name, and `status` **always `200`** — fixed at dispatch time, before the tool call itself runs, so it never reflects the tool's actual outcome; ADR-0100's "at least one exported log record" requirement, never a real status code). `path` and `subject` are escaped — every ASCII control byte (tab included), the space, and the backslash become a `\xNN` escape — so one event is exactly one line and each field is exactly one token: a value contains none of those bytes, so a parser may split the line on single ASCII spaces and read each field at its first occurrence and get the right answer. Non-ASCII whitespace (U+00A0, U+2028, U+3000) is not escaped and passes through a value verbatim, so a parser must split on the ASCII space specifically — a Unicode-aware tokenizer (`str.split()`, `/\s+/`, `split_whitespace`) can still be shadowed by one of those. `path` is the once-decoded matched route parameter and never the raw URI, which is why the line carries no query string. Verb invocations are **not** logged unless `RESTACT_ACCESS_LOG_INVOCATIONS` is also set ([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) D10). |
| `RESTACT_ACCESS_LOG_INVOCATIONS` | *(off)* | With `RESTACT_ACCESS_LOG` on, extends the same `access …` line to verb invocations (one line per invocation, same grammar, `path` including the `:verb` suffix). Inert unless `RESTACT_ACCESS_LOG` is set. This is the unsampled per-route record of last resort: metric route labels fold into an overflow series past their cardinality limit, and this line does not. |
| `RESTACT_LOG` | `warn,restactd=info,restact.=info` | `tracing`'s `EnvFilter` directive (`info`, `debug`, `restactd::egress=debug`, …; [ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) D1/D3). The default (only when this var is unset, empty, or whitespace-only — the same rule `RESTACT_LOG_FORMAT` and the endpoint vars use) admits this crate's own targets at `info` via TWO entries, not one: `restactd=info` (every `::`-separated module path this crate mints, e.g. `restactd::telemetry::facade` — which is every facade span, including the router-wide `http.server` span, whose *target* is that module path, not the literal string `http.server`) and `restact.=info` (the trailing dot is significant: it admits only a target that itself starts with `restact.`, this crate's `.`-separated custom targets — `restact.access`, `restact.sse`, `restact.worker`, …). A target that merely starts with the letters `restact` but is neither of those two shapes — e.g. a hypothetical future `restact`-named third-party dependency — is deliberately NOT admitted; everything outside the two entries sits at `warn`. **Third-party WARN and ERROR events still reach stderr on the default**, from any dependency's own `tracing` instrumentation (`log`-crate records are never bridged into this subscriber, so they never reach stderr) — the default stderr is byte-identical to pre-B.4 only for INFO-and-below third-party events, not for WARN/ERROR. An explicit `RESTACT_LOG` is always taken verbatim, never narrowed by that allowlist — e.g. an explicit `RESTACT_LOG=info` also admits `rmcp`'s session-start log. This variable's level also gates the `restact.sse` event (emitted at `debug`) and the `restact.worker` event (emitted at `warn`) alongside the `access …` line — a level set here is not a single-line switch. **Hazard:** `EnvFilter` reads an unrecognised value as a *target* directive, not a level — `RESTACT_LOG=inf` (a typo for `info`) silently enables only a target literally named `inf` and leaves no global default, so the `access` line (and every future converted line) disappears with no diagnostic, while the `telemetry: …` boot line still prints and the host looks healthy. A genuinely invalid directive (e.g. `=debug`) is different: it refuses to boot — `fatal: telemetry initialization failed: invalid RESTACT_LOG filter: …`, exit code 1. This SAME silencing mechanism also reaches a boot refusal that has been converted to an event and so is not itself a log line an operator asked to keep — that now includes both the egress interlock's `error:` refusal (`restact.egress`, e.g. `RESTACT_EGRESS_ALLOW` set with no secrets mount in service) and, the three `lib.rs` `fatal:` boot refusals on target `restact.boot` (a bad `RESTACT_DATABASE_URL`, the cross-process lock-establishment failure, and the `RESTACT_GOVERNED_CREATION` interlock), and, `secrets.rs`'s ten `fatal:` secrets-backend-boot refusals on target `restact.secrets` (a missing/unopenable `RESTACT_SECRETS_URL` file, a failed secrets-file boot check, a partial `RESTACT_SECRETS_URL`/`RESTACT_SECRETS_MOUNT` config, an unrecognized scheme, the OpenBao-selected-but-not-compiled refusal (fires WITHOUT the `openbao` Cargo feature), feature `openbao`'s token-file-unset/open-failed/boot-check-failed refusals, and OpenBao userinfo (A2) and query-or-fragment (I-1) refusals). An explicit `RESTACT_LOG` that disables the `restact.egress` target (e.g. `off`, or `info,restact.egress=off`) silences that refusal too, so the process exits 1 with no reason on stderr — the default filter never does this; the same holds for an explicit `RESTACT_LOG` that disables `restact.boot` (e.g. `off`, or `info,restact.boot=off`) against the three `lib.rs` refusals above. The same holds for disabling `restact.secrets` (e.g. `off`, or `info,restact.secrets=off`) against `secrets.rs`'s `fatal:` refusals above — the documented D3(c) residual. The OpenBao plaintext-to-non-loopback `warning:` line is a WARN-level event on the SAME `restact.secrets` target, so disabling that target silences it too, and so does a level that admits ERROR but not WARN (e.g. `RESTACT_LOG=error`) — unlike the ten `fatal:` refusals above, which are ERROR-level and keep printing under `RESTACT_LOG=error`; only disabling `restact.secrets` outright (`off`) silences both. `EnvFilter` target directives are **prefix** matches, so `RESTACT_LOG=info,restact.guest=off` (the natural spelling for "quiet the verb log") also drops every `restact.guest.audit.*` line (`egress-audit:`/`llm-audit:` and, `secrets-audit:` on `restact.guest.audit.secrets` — whose `path`/`principal` are `escape_field`-escaped, `\xNN` for ASCII controls, the space and the backslash, unlike `egress-audit:`/`llm-audit:`'s `escape_for_audit`, which leaves the subject raw) and, every `restact.guest.wasm` line too — the host's own hook-failure/racing-write/atomic-commit-discard diagnostics (`wasm_exec.rs`), whose message can carry a caller- or guest-chosen concrete object path or an undeclared property name — and, `wasm_exec/lifecycle.rs`'s four route-echoing rehydration warnings (a registry-reload store-error, an `index_record` skip, a missing blob, and a blob-read failure — each names the deployer's own route) and `wasm_exec/data.rs`'s two `query_objects_capped` diagnostics (`store_error`, ERROR; `scan_cap_hit`, WARN), whose `prefix` is a GUEST-chosen value on the verb-tier `object.query` capability (or `""` on the plain `GET /v1` listing) — and, every `restact.guest.boot` line (`bootstrap.rs`'s two example-verb bootstrap-failure warnings, whose message can carry the JS/Python interpreter's own guest-authored parse-error text); the spelling that keeps the audit lines while quieting the guest log is `…,restact.guest=off,restact.guest.audit=info` (this one prefix directive admits every `restact.guest.audit.*` sub-target — egress, llm and secrets alike), `…,restact.guest=off,restact.guest.wasm=warn` keeps the `restact.guest.wasm` lines too, and `…,restact.guest=off,restact.guest.boot=warn` keeps the `restact.guest.boot` lines (all combinable: `…,restact.guest=off,restact.guest.audit=info,restact.guest.wasm=warn,restact.guest.boot=warn`). Separately, `restact.invoke`, `restact.worker` and, `restact.auth` each name both an event *target* and a `tracing` *span name* — a `RESTACT_LOG` directive selects the event target only, so `RESTACT_LOG=restact.invoke=debug` does not affect the identically-named span, whose own target is `restactd::telemetry::facade`; likewise `RESTACT_LOG=restact.auth=off` silences the per-request OIDC-rejection event but not the `restact.auth` span itself, so a rejected request still traces, just without the event naming why. `RESTACT_LOG` gates the stderr layer ONLY. OTel export has its own fixed `INFO` level ceiling ([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) D3), independent of this variable in either direction (see [Observability](#observability)). |
| `RESTACT_LOG_FORMAT` | *(unset — text)* | `json` switches stderr to one JSON object per line whose top-level keys are exactly `ts`, `level`, `target`, `trace_id`, `span_id`, `message` and `fields` (`span_id` is the current `tracing` span's id, empty outside a span; `trace_id` is the OTel trace id of the current span — the id that span is exported under — when the host was built with `--features otel` and is exporting (see [Observability](#observability) below), and an empty string otherwise); the event's own fields nest **under** `fields` and can never shadow a canonical key. Every host diagnostic is a `tracing` event and so is JSON-wrapped under `json`, with four exceptions this variable never touches, because each prints before or outside the `tracing` subscriber: the raw `telemetry: …` boot line, the `fatal: telemetry initialization failed: …` line (both `lib.rs`, pre-init), the two pre-init `restact: register_route ignored — …` warnings (`lib.rs`), and the stdout residual (the `println!` lines named in [ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) (d)) — stdout is untouched by this stderr-only variable regardless. The default (unset) format is unchanged from before this variable existed: exactly the event's message, plus a newline, even for an event recorded inside a `tracing` span carrying its own fields (D3). |
| `RESTACT_GUEST_LOG_CEILING_PER_SEC` | `200` | Process-wide ceiling on verb `host.log` lines reaching stderr ([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) D6). |
| `RESTACT_GUEST_LOG_RATE_PER_SEC` | `20` | Per-tenant sustained rate inside that ceiling, keyed on the invoking (root) principal — never on an elevated verb's switched owner. |
| `RESTACT_GUEST_LOG_BURST` | `50` | Per-tenant burst. |
| `RESTACT_GUEST_LOG_MAX_BYTES` | `4096` | Per-line cap, measured on the **whole escaped line** (the `[guest <route> log <level>] ` prefix included, not just the message). An over-cap line is dropped whole, never truncated. |

A dropped line is announced on stderr at most once per window **per (tenant, route, reason)** —
up to four lines per (tenant, route), since `reason` (`rate`/`size`) is part of the key — as
`telemetry: guest log dropped route=… n=… reason=rate|size window=…s`, where `route` is the
host-minted deployed route pattern, itself escaped the same way `path`/`subject` are above (a
deployed pattern needs no control byte to carry fake `n=`/`reason=` text) — the dropped line itself
never reaches stderr, so this marker is where the attribution lives. No subject, no principal id,
no guest bytes. The window is a fixed **60 seconds**, not one of the four knobs above: a window
yields at most two markers — one at the end of the invocation that first dropped (carrying the
drops so far) and, only if more drops followed inside the window, one closing marker once the
window has expired (carrying the carried remainder) — counts are carried forward, never discarded,
and are announced on the next flush of **any** tenant, not only the one that dropped.

### Mediated egress

The mediated outbound call ([ADR-0094](../spec/decisions/0094-mediated-outbound-call.md), feature
`mediated-egress`) is an embedder-facing `RouteContext::mediated_call` that splices a stored
credential into a request to an allowlisted destination.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_EGRESS_ALLOW` | *(unset — feature absent)* | Operator destination allowlist: a comma-separated list of `host[:port]` entries, where `host` is a DNS name, a `*.`-prefixed suffix, or an address literal. **Unset → the feature does not exist**: no `mediated-egress` discovery token, and `mediated_call` returns `None` (an embedder's route answers `404 mediated-egress-unavailable`), so the host is byte-identical to one built before the ADR. The boot interlock is asymmetric: set WITHOUT the ADR-0087 secrets mount in service, or without `RESTACT_EGRESS_CONNECTOR_PREFIX`, the process **refuses to start** with an `error:` line naming the missing variable; the mount without the allowlist boots unchanged. |
| `RESTACT_EGRESS_CONNECTOR_PREFIX` | *(unset)* | **Required when `RESTACT_EGRESS_ALLOW` is set.** The positional prefix connector objects live under, e.g. `ws/{ws}/connectors` (`*` and `{seg}` each match one segment). It is a rule about where connectors are **born**, not a call-time allowlist: a data-plane write that CREATES an object under it must carry its own `$policy` with `write` and `delete` each exactly `["owner"]`, else the write is refused `422 connector-birth-ungoverned`. Updates of existing objects are untouched, and connectors outside the prefix stay callable, governed at call time (`egress-connector-ungoverned`). The host learns one prefix and nothing about any individual connector. |
| `RESTACT_EGRESS_ALLOW_LOOPBACK` | *(unset)* | Boolean acknowledgement (`1`/`true`/`on`/`yes`; unset or `0`/`false`/`off`/`no` is off; any other value refuses boot) for **deterministic test harnesses only**: a `127.0.0.1`/`::1`/`localhost` allowlist entry is honored only under it, and is a FATAL boot error without it (never silently dropped). Boot prints one `warning:` line naming the override. |
| `RESTACT_EGRESS_MAX_INFLIGHT` | `8` | Process-wide concurrent mediated calls. Exhaustion refuses `egress-busy` rather than queueing. |
| `RESTACT_EGRESS_MAX_REQUEST_HEADERS` | `64` | Host constant a connector's `limits` cannot raise: the most request headers this host will frame. Over it → `egress-bounds-exceeded`, before a socket exists. |
| `RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES` | `16384` | Same, for the total request-header bytes. |
| `RESTACT_EGRESS_MAX_REQUEST_BYTES` | `1048576` (1 MiB) | Host ceiling a connector's own request-body `limits` is clamped to, never raised past. |
| `RESTACT_EGRESS_MAX_RESPONSE_BYTES` | `2097152` (2 MiB) | Host ceiling for the response-body limit. |
| `RESTACT_EGRESS_MAX_WALL_MS` | `30000` | Host ceiling for a call's wall-clock limit. |
| `RESTACT_QUOTA_EGRESS_CALLS` | *(unset)* | Per-principal cap on mediated calls (ADR-0094 D6), checked before a call runs with the call itself counted. Unset → the dimension is metered but never gates. Subject to `RESTACT_QUOTA_WINDOW_SECS`. |
| `RESTACT_QUOTA_EGRESS_BYTES` | *(unset)* | Per-principal cap on mediated-call bytes; a principal at or over it is refused. Unset → metered, never gating. |
| `RESTACT_QUOTA_EGRESS_WALL_MS` | *(unset)* | Per-principal cap on cumulative mediated-call wall-clock milliseconds. Unset → metered, never gating. |

The numeric variables fall back to their default when the value does not parse. The three
`RESTACT_QUOTA_EGRESS_*` tallies reset together when `RESTACT_QUOTA_WINDOW_SECS` expires, and they
are kept in-process per node (never in PostgreSQL), so on a cluster each cap is effectively N×.

### Observability

**Export is off unless the host is built with `--features otel` and an endpoint is configured**
([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) D1/D2/D12). With no endpoint
set, no exporter is built and no socket is opened; a build without the `otel` feature never
exports, and says so on its boot line (`telemetry: off (otel feature not compiled)`).

| Variable | Default | Effect |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | *(unset — export off)* | Base URL of an OTLP collector speaking `http/json`. The host appends the signal path itself, as a path segment, to EVERY signal it enables: `http://collector:4318` exports traces to `http://collector:4318/v1/traces`, metrics to `…/v1/metrics`, and logs to `…/v1/logs`; a trailing `/` is trimmed first (no `//v1/traces`) and a base path is kept (`http://collector:4318/base` → `…/base/v1/traces`). |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` / `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` | *(unset)* | A per-signal endpoint, used **verbatim** — no path is appended. Wins over the base URL for that signal; `…_LOGS_ENDPOINT` configures the log signal (below), same as the other two. |
| `OTEL_SDK_DISABLED` | *(unset)* | `true` builds no exporter, whatever else is set. |
| `OTEL_SERVICE_NAME` / `OTEL_RESOURCE_ATTRIBUTES` | *(SDK defaults)* | The exported resource. |

**Three boot refusals**, each checked before any exporter is built, each exiting non-zero with a
`fatal:` line that names the variable and never prints its value, and each applying only when an
exporter would be built (an endpoint set, `OTEL_SDK_DISABLED` not `true`):
- `OTEL_EXPORTER_OTLP_HEADERS`, or any of its per-signal spellings (`…_TRACES_HEADERS`,
  `…_METRICS_HEADERS`, `…_LOGS_HEADERS`), is set. The exporter library would send those headers
  on every request, so the host refuses rather than carry a backend credential — that belongs on
  the collector.
- An endpoint variable (the base URL or any per-signal one) carries URL userinfo
  (`http://user:password@…`), or a query string or fragment (`?…` / `#…`). An endpoint is a plain
  URL; no credential may ride anywhere in it.
- An endpoint variable's scheme is neither `http://` nor `https://`. Enforced on the base URL and
  every per-signal variable. (`https://` is accepted since the 2026-09-30 amendment; it was
  refused from 2026-09-29 to 2026-09-30, while the exporter had no TLS.)

What leaves the process: the host's own request/invoke/store/policy spans, plus its own log
records, exported through a hand-written appender (never `opentelemetry-appender-tracing`, whose
bridge would copy every event field and the message body verbatim with no removal knob). Never a
third-party crate's span or log line either way.

**The log signal never copies event fields.** A log record's target becomes its OTLP scope name
(`SdkLogRecord::set_target`); the record carries the level, target, its own timestamp, and the
trace/span ids of the enclosing span, plus up to three raw attributes — `http.route`,
`restact.verb.route`, `enduser.id` — read from the nearest ancestor span (never from the event's
own fields, so an `error`-typed field, a `%e`/`?e` display, or any other field on the event itself
never reaches the export). `enduser.id` in particular is recorded on the short-lived `restact.auth`
span minted by the `/v1/{*path}` dispatch path and by `upload_module`, and carried forward to the
request span it closes under, precisely so it still reaches the access-log event that fires after
`restact.auth` has already closed; an embedder's custom/native route that authenticates with no
dedicated `restact.auth` span (or an MCP tool call, which authenticates directly on its own
transport span) carries no `enduser.id` today. **Exported log records carry no message text**, with
one narrow, audited exception: a short allowlist of targets (currently `restact.sse` and
`restact.lifecycle`) whose messages are known to contain no request-supplied path or caller-chosen
text — only those carry a body, equal to the message. **`restact.sse` is on this body allowlist, but
its only event (the subscribe marker) is DEBUG-level — below the fixed `INFO` export ceiling
(C10-dec-1, below) — so it is never exported at any `RESTACT_LOG` setting; the allowlist entry is
correct but presently dead.** The full message always stays on stderr; run
with `RESTACT_LOG_FORMAT=json` to join the two by `trace_id`. A reserved guest-facing namespace —
exactly `restact.guest` itself, and any target starting `restact.guest.` or `restact.guest_` (so,
for example, `restact.guestbook` would NOT be excluded) — is excluded from export unconditionally,
on both the trace and the log layer, never exported regardless of `RESTACT_LOG`. This is a
`tracing`-target exclusion (`export_filter`) and does not reach the metrics signal by the same
mechanism — metrics use the OTel Metrics API directly, outside `tracing`'s filter chain, so a metric
INSTRUMENT can be named under the `restact.guest.` prefix without being excluded: D5's
`restact.guest.log.dropped` counter (exported since C.9) is exactly this case — it is the host's own
count of dropped guest-log lines, never guest-authored content, so it is deliberately exported.

**`RESTACT_LOG` does NOT gate export (ADR-0100 C.10, C10-dec-1).** `RESTACT_LOG` is attached to the
stderr layer ONLY. The OTel trace/log layers carry their OWN fixed filter: the target allowlist above
plus a **fixed `INFO` level ceiling**, independent of `RESTACT_LOG` in EITHER direction. (A bare
`EnvFilter` mixed into the same registry as the export layers' per-layer filters would act as a
GLOBAL gate on `tracing`'s callsite-interest cache, so the export layers must not share it.)
**Under `RESTACT_LOG=warn`**, the INFO `http.server`/`restact.auth` request spans still export, and an
admitted log record still carries its trace/span ids and attributes exactly as at the default filter
(`enduser.id` **raw**, since `enduser=raw` is the default); lowering stderr's verbosity narrows stderr
only. **Under `RESTACT_LOG=debug`**, a DEBUG-level event on an admitted target reaches stderr but does
NOT export (`restact.sse`'s subscribe marker is exactly this case, which is why it never exports);
raising stderr's verbosity widens stderr only. The only ways to stop export of an admitted target are
`OTEL_SDK_DISABLED=true`, `RESTACT_WORKER`, or removing the endpoint, never `RESTACT_LOG`.

**The sampling decision is always LOCAL** ([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md)
D8, C.8). `OTEL_TRACES_SAMPLER` accepts exactly `always_on`, `always_off`, `traceidratio`, or unset
(equivalent to `always_on`, ratio 1.0) — any other value (`parentbased_*`, `jaeger_remote`, `xray`,
or an unrecognized string) is a `fatal:` boot refusal naming the variable, but **only when an
exporter would be built**; with no endpoint, `OTEL_SDK_DISABLED=true`, or inside a
`RESTACT_WORKER` child, a bad value is never refused (the same shape as the headers refusal
above). `OTEL_TRACES_SAMPLER_ARG` (used only by `traceidratio`) must parse as a finite number in
`[0, 1]`, or unset (default `1.0`) — anything else (out of range, `NaN`/`inf`, or unparseable) is a
`fatal:` boot refusal naming that variable, under the same exporting-only condition. The ratio is
never applied to an INBOUND trace id, by construction — an unauthenticated caller therefore holds
no amplification primitive over a host running at a low ratio.

**An inbound `traceparent` is adopted, never echoed** (D7/D8). At the four deciding
`authenticate_request` call sites (the custom-route adapter, `GET /v1`, the data plane, and the
verb/management arm — never management's own routes, sub-token minting, MCP, or any other
authenticating call site, which ignore inbound context entirely): a **non-anonymous** principal's
`traceparent` is adopted as the exported root's PARENT — the whole request's trace exports under
the inbound trace id, and `restact.trace.parent_source=remote` is recorded on the root. Every other
case (anonymous, an authentication error swallowed to anonymous, or an R2 per-root buffer overflow
downgrading an attempted grant) is a LINK only — the root keeps its own local trace id, links to
the inbound context, and `restact.trace.parent_source=local`. A malformed `traceparent` (wrong
version, non-hex, wrong length, an all-zero id, or trailing data) is ignored entirely — neither a
parent nor a link, never an error. `tracestate` and `baggage` are never read. A `202` kickoff's
`http.server` ends at the response; its background continuation is a NEW trace that links
(`follows_from`, never a parent) back to the kickoff. `OTEL_TRACES_SAMPLER_ARG`'s ratio applies to
the host's own generated id in every case — except that a span carrying a LOCAL (not remote)
sampled link at creation is always sampled, which is what keeps a kickoff and its continuation
captured together below ratio 1. A `RESTACT_WORKER` child's `TRACEPARENT` environment variable
(D9) carries the same graft-aware id for stderr correlation only — the child builds no exporter and
joins no trace regardless. A stderr correlation line fires at AUTH TIME, when the decision is made
— never from inside the span's own `on_end` — so it describes the DECISION, never the eventual
export shape: for a granted parent it reads "trace *L* granted adoption under inbound trace *T*"
and names the later downgrade condition (a per-root/global buffer overflow, or the root aging out,
falls the export back to a link), because a grant made here can still be downgraded afterwards by
a write the request itself makes. Under `always_off`, a ratio-excluded root, an untracked root (the
concurrent-root budget was full), or a root that had ALREADY overflowed (by item budget or by age)
before this decision was even reachable, the line names the same two ids and says so accurately
(linked and why, or not grafted at all) instead — it never claims an adoption that did not apply at
decision time.

**Graft-table memory is bounded** (R2's per-request buffer, C.8/C.8a). Per request-root
(`http.server`), at most **256 buffered items — spans AND log records counted together** (the
ADR's "256 spans+logs", not spans alone); across every pending root at once, at most **65,536**
items; at most **4,096** concurrently-pending roots. Crossing the per-root or global figure
degrades that root to an unmodified flush of everything buffered so far, plus a link fallback in
place of any desired adoption (`restact.trace.parent_source=local`) — memory never grows past the
bound, and the overflow is counted (test-visible only today, no metric name is ruled). Crossing the
concurrent-root figure means a new root is simply never tracked: its request behaves exactly as it
did before C.8 (no graft, no link, no `parent_source`). A root whose `http.server` span has not
ended within **300 s** (a slow upload with no body timeout is the realistic case — not a long-lived
SSE stream, whose `http.server` ends when the handler returns the stream) is swept the same way:
its buffer flushes unmodified and a desired grant downgrades to a link fallback; its shard entry is
kept (not removed) so that when its span DOES eventually end, that end still gets the link fallback
rather than exporting with no parent, no link and no `parent_source` at all — but its
CONCURRENT-ROOT budget slot is freed immediately at the sweep, not held until the span actually
ends, so a root whose `http.server` never closes cannot hold that slot forever. An async
continuation's link-back to its kickoff is evicted by this same age rule if the kickoff itself
never finalizes.

**The `metrics` signal now exports** ([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md)
D5), on the same `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`/base-URL wiring as the other two signals.
The instruments: two semconv HTTP-layer ones (`http.server.request.duration`,
`http.server.active_requests`); the invoke path (`restact.invoke.duration`, `restact.invoke.fuel`,
`restact.invoke.inflight`); process-isolation spawn (`restact.worker.spawn.duration`); the store
(`restact.store.op.duration`); events (`restact.events.subscribers`, `.published`, `.dropped`);
schedules (`restact.schedule.fired`, counting a schedule **tick** only — never a subscription
delivery); verb lifecycle (`restact.verb.lifecycle`); egress and LLM calls
(`restact.egress.calls`/`.duration`/`.bytes`, `restact.llm.calls`/`.tokens` — never a connector id
or a model name, both unbounded caller-chosen values); auth (`restact.auth.decisions`, never
counting an anonymous request); policy (`restact.policy.decisions`, counted once at every
authorizing decision, data-plane included); and the guest-log limiter
(`restact.guest.log.dropped`, reason only, never a route). Three instruments — the two invoke ones
plus `restact.verb.lifecycle` — carry a verb route label bounded by an explicit
**cardinality limit of 500 attribute *sets*** (not 500 routes: a set is the route combined with
every other label on that instrument, so a legitimate host can fold well under 500 distinct routes
in ordinary traffic). Past the limit the SDK folds every further set into one synthetic point
carrying `otel.metric.overflow=true` and no route — permanent until restart, which is why the
**access log** (below) stays the record of last resort once that happens. Span-derived rates (the collector's `spanmetrics` connector, with an explicit `dimensions` allowlist) are sampling-dependent below ratio 1.0: they undercount by the sampling ratio, so use the metrics above for rates. No metric anywhere
carries `enduser.id` or a concrete object path. **Histogram units and buckets:** `http.server.request.duration` is `s` with the semconv boundaries (0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10); `restact.invoke.duration`, `restact.worker.spawn.duration` and `restact.egress.duration` are `s` with boundaries 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60; `restact.store.op.duration` is `s` with 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60; `restact.invoke.fuel` is `{fuel}` with 1e3, 1e4, 1e5, 3e5, 1e6, 3e6, 1e7, 3e7, 1e8, 1e9, 1e10, 1e11. One residual, not yet closed: `restact.llm.calls`/
`.tokens` omit a `provider` label — the validated connector kind is not yet threaded from
`dispatch` to the metering call site, so today those two instruments carry only `outcome`/
`direction`. Transport is `http/json`: an `http://` endpoint is **plaintext**, so point it at a collector on your own network, never across the internet, and an `https://` endpoint is TLS (rustls on `ring`), the collector's certificate verified against the system CA store (`SSL_CERT_FILE`/`SSL_CERT_DIR` REPLACE that store rather than add to it, so a collector with a public-CA certificate then fails unless its roots are in the file you point at; `OTEL_EXPORTER_OTLP_CERTIFICATE`, `…_CLIENT_CERTIFICATE` and `…_CLIENT_KEY` (and their per-signal forms) are not supported and refuse to boot when set; there is no skip-verify option; an `https://` endpoint with no CA store refuses to boot, so a slim container image needs `ca-certificates` for `https://` only, an `http://` endpoint needs no CA store at all; an export failure logs `network error` for a certificate failure too, so when `https://` export fails check the trust store and the collector's hostname); the
standard proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`) **are** honoured on
the export connection. Each export request times out after 10 s; the log signal's own batch queue
follows the OTel SDK's standard `OTEL_BLRP_*` environment variables for its **queue size**
(`OTEL_BLRP_MAX_QUEUE_SIZE`, 2048 by default), **schedule delay**
(`OTEL_BLRP_SCHEDULE_DELAY`) and **max batch size** (`OTEL_BLRP_MAX_EXPORT_BATCH_SIZE`) —
**not** `OTEL_BLRP_EXPORT_TIMEOUT`: this SDK's thread-based `BatchLogProcessor` parses that
variable into its config but never applies it to the blocking export call, which has no
timeout of its own beyond the 10 s exporter request timeout above. On
shutdown the host flushes pending spans, metrics and log records — each on its own plain,
host-spawned thread (never a tokio worker) — and waits at most 2 s total for the collector, so a
hung collector cannot hold the exit. Isolation-worker children never export.

The server prints one boot line naming every signal that actually exports, e.g.
`telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=ok`
for a base-URL endpoint (which drives every signal it enables at once), or, with only
`OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` set, `telemetry: otlp http://collector:4318 logs …` — a
logs-only host never prints `none`.
In this phase `export=` is **always `ok`**: the boot-time flush runs before anything has been
queued, so it sends nothing and says nothing about whether the collector is reachable
(`export=failed(…)` is reserved for a real reachability check, not yet implemented). The host
boots and serves either way.

### Admin

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ADMIN_RESET` | *(unset — endpoint OFF)* | Enables the operator clean-reset, `POST /admin/reset` ([ADR-0047](../spec/decisions/0047-admin-clean-reset.md)): a comma-separated OR-list of the canonical subject matchers (`role:admin`, `sub:ops-1`, `group:…`, `scope:…`, `claim:k=v`, `public`) admitted to trigger it. Unset → the route answers `404` and discovery omits `admin-reset`. `owner`/`prop:`/unparseable tokens disable the feature (fail-closed). `public` suits the intentionally-open localhost host; with ANY auth configured, anonymous is still denied (M3). A reset wipes ALL tenant state and re-runs the startup bootstrap — equivalent to a restart over a fresh data dir; the event `seq` survives, so SSE cursors stay valid. **Name a dedicated operator subject** here: the gate matches the caller's subject, so any full bearer minted under it (for example a plugin's minted user bearer) carries the same power; only delegated and path-scoped tokens are refused. The same holds for `RESTACT_ADMIN_REOWN`. |
| `RESTACT_ADMIN_CHECKPOINT` | *(unset — endpoint OFF)* | Enables the durable checkpoint, `POST /admin/checkpoint` ([ADR-0048](../spec/decisions/0048-durable-checkpoints-and-host-events.md)): the same matcher vocabulary and fail-closed parsing as `RESTACT_ADMIN_RESET`. Each checkpoint copies the durable store to a `checkpoint-<ts>-<seq>` snapshot directory and publishes `checkpoint-started`/`checkpoint-finished` on the reserved `@host/checkpoint` topic (subscribable, never guest-publishable). **Not supported on the PostgreSQL backend** — use the database's own tooling (`pg_dump`, WAL archiving, managed snapshots); discovery omits `admin-checkpoint` under PG even if this is set. |
| `RESTACT_ADMIN_REOWN` | *(unset — endpoint OFF)* | Enables the operator ownership recovery, `POST /admin/reown` ([ADR-0111](../spec/decisions/0111-ownership-is-fixed-admin-reown.md)): a comma-separated list of **`sub:<id>` matchers only**. The route is on only when the value is non-empty, every token is a `sub:` matcher, none is `sub:anonymous`, and authentication is configured; anything else (`public`, `role:`, `group:`, `scope:`, `claim:`, `owner`, `prop:`, an unparseable token, or an open host) leaves it off and prints a boot `warning:` line. On, the boot prints `admin reown: on for [sub:…] (POST /admin/reown, ADR-0111)`; off, `admin reown: off (…)`. Off → the route answers `404` and discovery omits `admin-reown`. Name a **dedicated operator subject**: a full bearer minted under that subject (for example a plugin's minted user bearer) carries the same power; only delegated and path-scoped tokens are refused. |
| `RESTACT_CHECKPOINT_DIR` | `<data-dir>/snapshots` | Where checkpoint snapshots land. Snapshots of a filesystem store are themselves valid store roots (restore = point `RESTACT_DATA_DIR` at one). Survives `POST /admin/reset`. |
| `RESTACT_CHECKPOINT_INTERVAL_SECS` | *(unset — no loop)* | Interval checkpoints (the LambdaMOO `$dump_interval` analogue), floored at 30 s. Runs even when `RESTACT_ADMIN_CHECKPOINT` is unset (operator config, not a caller-reachable mutation); configuring it advertises `admin-checkpoint` in discovery. |
| `RESTACT_CHECKPOINT_KEEP` | `8` | Retention: keep the newest N `checkpoint-*` snapshots, pruning older ones after each run. `0` = keep everything. |

### Bootstrap / examples

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_DEMO_WASM` | *(unset)* | Path to a demo component to bootstrap on startup. |
| `RESTACT_DEMO_NATIVE` | *(off)* | Set `1`/`true` to register a demo **native verb** `sys:objects` ([ADR-0052](../spec/decisions/0052-native-verbs-and-embedding-api.md)) — a function listing the caller's readable object paths via the native `query` capability (run-as-caller), negotiating `application/activity+json` vs `application/json` on `Accept`. For exercising the native-verb path end-to-end (incl. under process isolation, which the worker inherits); the stock host registers no native verbs. The same switch also registers two demo custom routes, neither present on a default host: `GET /.well-known/demo-webfinger` (ADR-0052) and `POST /demo/egress` ([ADR-0094](../spec/decisions/0094-mediated-outbound-call.md)), which — unlike the inert read routes — performs a **credentialed** outbound call on the caller's own principal (see [Mediated egress](#mediated-egress)). |
| `RESTACT_JS_RUNNER_WASM` | `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm` | The shared QuickJS runner component for the `text/javascript` tier ([ADR-0024](../spec/decisions/0024-js-scripting-embed-interpret.md)). If absent, the host starts **without** the JavaScript tier (discovery omits it; a `text/javascript` upload returns `415`). Built by `scripts/build-js-runner.sh`. |
| `RESTACT_JS_RUNNER_SHA` | *(unset)* | Optional sha256 **pin** for the JavaScript runner (the untrusted-JS TCB). If set, the runner's content hash must match or the host refuses to register it (JS tier stays off); unset → register whatever is at the path and print its sha to pin. |
| `RESTACT_PY_RUNNER_WASM` | `examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm` | The shared monty runner component for the `text/x-python` tier ([ADR-0025](../spec/decisions/0025-python-scripting-tier-monty.md)). If absent, the host starts **without** the Python tier (discovery omits it; a `text/x-python` upload returns `415`). Built by `scripts/build-py-runner.sh`. |
| `RESTACT_PY_RUNNER_SHA` | *(unset)* | Optional sha256 **pin** for the Python runner (the untrusted-Python TCB). If set, the runner's content hash must match or the host refuses to register it (Python tier stays off); unset → register whatever is at the path and print its sha to pin. |
| `RESTACT_DOCS_DIR` | `docs` | Directory of `*.md` seeded as object data at startup (ADR-0023). |
| `RESTACT_RENDER_WASM` | *(built `render-html` path)* | The markdown renderer deployed on `docs:renderHTML`; if absent, `bootstrap_docs` is skipped. |
| `RESTACT_RENDER_PDF_WASM` | *(built `render-pdf` path)* | Optional PDF renderer used by the docs bootstrap; if absent, the PDF rendering route is skipped. |

> **JavaScript tier, not AssemblyScript (ADR-0024).** Verbs are authored in `text/javascript`
> (interpreted by the shared QuickJS runner, located by `RESTACT_JS_RUNNER_WASM`, built with
> `scripts/build-js-runner.sh`) or `application/wasm`.
>
> - **`text/x-assemblyscript` uploads return `415`** (`unsupported-language`).
> - **Durable pre-ADR-0024 AssemblyScript verbs must be re-deployed.** With a `RESTACT_DATA_DIR`
>   store, a stale core-module deployment record (no source binding, not a component) is **skipped at
>   load** with a `warning: skip '<route>': …` line on stderr — it is not invokable (there is no core-module path). Re-deploy each such verb as `application/wasm` or `text/javascript`.

## Security

> ⚠️ **The default configuration is OPEN — no access control.**
>
> With **no `RESTACT_JWT_SECRET`** set, the host runs **anonymous-only**: every request is the
> `anonymous` principal, every anonymously-uploaded verb is owned by `anonymous`, and any caller
> is therefore its owner. That means **anyone can upload, replace the code of, re-policy, or
> delete any verb** via the management plane (`PUT`/`DELETE` on `:verb/code|policy|props`).
>
> This is intentional for the local spike/demo, which binds `127.0.0.1` only. **Do not expose a
> host beyond localhost without setting `RESTACT_JWT_SECRET`.**

The threat model is **untrusted, possibly malicious uploads from day one**
([ADR-0003](../spec/decisions/0003-untrusted-upload-trust-model.md)). The defenses, layered:

- **Sandbox.** WASI 0.2 components with no ambient authority; a verb reaches only what its WIT
  world imports. No `wasi:filesystem`, no `wasi:sockets`. Disallowed imports are rejected at
  upload (`403`).
- **The built-in site is opt-in.** `RESTACT_BUILTIN_SITE` (unset by default, see above) also
  gates the `repo_doc` fallback, which serves `spec/`, `docs/`, `openapi/`, `examples/`,
  `conformance/` and `wit/` from the process's own working directory — a working-directory
  disclosure surface that stays off unless the site is explicitly enabled
  ([ADR-0106](../spec/decisions/0106-builtin-site-off-by-default.md)).
- **Resource limits.** Epoch (wall-clock → `408`), fuel (CPU → `429`), memory (`507`) on every
  invocation, on both executor backends.
- **Host and origin checks.** Every request's `Host` must be a loopback name or listed in
  `RESTACT_ALLOWED_HOSTS`, which stops DNS-rebinding pages from reaching a local host; a non-loopback
  bind without that list refuses to start. A browser `POST`/`PUT`/`PATCH`/`DELETE`, and any `/mcp`
  request, from another origin is refused unless `RESTACT_CORS_ALLOW_ORIGIN` admits it, which stops
  cross-site request forgery through a cookie-session proxy or against an open host
  ([ADR-0117](../spec/decisions/0117-host-allowlist-and-cross-origin-checks.md)).
- **Authorization.** HS256 bearer auth + the MOO `owner`/`public` policy, runs-as-caller — a verb
  can never exceed the caller's authority ([ADR-0008](../spec/decisions/0008-execution-identity-runs-as-caller.md)).
- **Anonymous mutation (M3).** Once ANY auth is configured (`RESTACT_JWT_SECRET`, the
  `RESTACT_OIDC_*` set or `RESTACT_TRUSTED_IDENTITY_HEADER`), an anonymous caller may not mutate:
  deploy, `:verb` management writes and data-plane `PUT`/`PATCH`/`DELETE` answer `401`. Reads and
  execute-policy-gated action invocation stay open. With no auth configured the deployment is
  intentionally open.
- **Quotas.** Per-tenant fuel/call caps, fail-closed — lifetime cumulative, or a per-window
  budget with `RESTACT_QUOTA_WINDOW_SECS` ([ADR-0057](../spec/decisions/0057-windowed-quota.md)).
- **Composition safety.** Declared call graph, single shared budget, depth/fan-out/cycle bounds,
  attenuation.
- **Process isolation.** `RESTACT_ISOLATION=process` runs each request in a worker subprocess for
  cross-tenant memory isolation.
- **Admin surface is deny-by-default.** The operator clean-reset (`POST /admin/reset`, ADR-0047)
  does not exist until `RESTACT_ADMIN_RESET` names who may trigger it; configuring `public` on an
  exposed host hands every visitor a wipe-the-world button — gate it on a role/subject in any
  multi-tenant deployment.
- **Log hygiene.** Every caller-, guest- and deployer-chosen value the host interpolates into a
  log line is escaped before it reaches stderr (`escape_field`/`escape_for_audit`, ADR-0100
  ruling 9) — a route, object path, principal label, or a
  guest's own thrown error text can never forge a second stderr line (both escapers cover ASCII
  control/newline bytes, the full C1-control range (U+0080-U+009F, `escape_for_audit` and `escape_field` too), and the Unicode U+0085/U+2028/U+2029 line-break vector) or quote
  stored/secret content back out. When an underlying error's rendered text embeds more than one
  caller-controlled value (for example a governed-tree denial naming both the caller's path and
  an ancestor anchor), the whole rendered error text is escaped as one unit rather than a single
  value picked out of it. Operator-configured URLs (`RESTACT_OIDC_JWKS_URL`, `RESTACT_SECRETS_URL`)
  have any `user:password@`/`user@` userinfo stripped before appearing in a boot line, an error, or
  an OpenBao backend's status message. `redact_url` (`telemetry.rs`) is a fixed 3-step
  decision: a value with no `@` at all prints unchanged; otherwise, once `url::Url` either fails
  to parse it or parses it with no real userinfo despite the `@` (a missing/typo'd scheme, a raw
  `#`/`?`/`/` byte inside the userinfo, or any other shape where the `@` is unaccounted for), the
  WHOLE value is replaced with the fixed literal `<unparseable url>` — never any byte of the
  operator's input; otherwise (3) the userinfo span is cut from the operator's own spelling
  (case, path bytes, and any unresolved `..` segment all survive unchanged — the result is never
  re-serialized through `url::Url`), verified by re-parsing the spliced result and comparing it to
  the originally-parsed URL with credentials cleared — a mismatch (e.g. a raw backslash shifting
  where the real host is) falls back to the same `<unparseable url>` placeholder rather than risk
  a leak. **Two accepted-cost limits:** an ordinary `@` outside the authority — `https://host/a@b`,
  `?tenant=a@b`, `https://@host/jwks` — is syntactically indistinguishable from a misplaced
  userinfo, so it also prints as `<unparseable url>`, mangling a value that held no credential; and
  `redact_url` strips userinfo only — a credential an operator instead puts in the query string
  (`?token=SENTPW`) is not this function's business and prints unchanged. **This "prints unchanged"
  limit describes `RESTACT_OIDC_JWKS_URL` only.** `RESTACT_SECRETS_URL` takes a different, stricter
  path (`redact_secrets_url`, ADR-0100 hardening A3): it strips a query string or fragment
  too, and a query or fragment in
  `RESTACT_SECRETS_URL` is REFUSED outright at boot (see the OpenBao settings bullet below) — so a
  credential can never even reach a query string there in the first place. A JWK's own key material
  is never logged, named only by kind (`oct`/`OKP`/unrecognized). A corrupted on-disk object is
  reported by position (line/column), never by quoting the record's own content back to whoever
  triggered the read. A PostgreSQL-backed deployment/registration/attrs row's shape mismatch
  collapses to one fixed, position-free message naming that row's own kind — "invalid
  deployments/object/registration record (schema mismatch)" (`serde_json::from_value` parses an
  already-decoded value, which carries no line/column to report). An OpenBao response-body shape
  mismatch instead DOES name a position — "openbao: unexpected response shape at line {} column
  {}" — because it is parsed from raw bytes off the wire, not from an already-decoded value; only
  the OpenBao *timestamp* check (an RFC3339 parse) is position-free, naming just "not a valid
  RFC3339 UTC timestamp". A present-but-unparseable filesystem-stored
  `deployments.json`/`registrations.json` is never read as empty (ADR-0100's F-2 amendment): the
  next deploy or registration write would serialize that wrongly-empty map back over the file and
  destroy every pre-corruption record with no signal. `FsStore::open` REFUSES to load such a file: it returns an
  error naming the file's path, the serde error's category, and its line/column — never the
  record's own content, which may hold a deployer's route/policy/subject strings — plus the
  remediation (restore from backup, or move the file aside to start with no deployments/
  registrations). `put_deployment`/`delete_deployment`/`put_registration`/`delete_registration`
  re-read and parse the on-disk manifest before writing and refuse — leaving the file
  byte-for-byte untouched — if it no longer parses, rather than blindly overwriting a manifest
  corrupted since `open` (external edit, disk corruption, a concurrent process); a missing file is
  unchanged and still means "no records". **At boot, `FsStore::open`'s error is a FATAL boot
  refusal**: `open_backends` does not fall back
  to an ephemeral `MemStore` for ANY `RESTACT_DATA_DIR`-open failure (unwritable dir, corrupt
  `format.json`, or a corrupt manifest) — a `fatal:` pair on stderr naming the path and the
  failure, then `exit(1)`, matching the already-fatal bad-`RESTACT_DATABASE_URL` path; an operator
  who configured a data dir asked for durability, and a silent/warning-only fallback would lose
  every write at the next restart. An UNSET `RESTACT_DATA_DIR` is unchanged (ephemeral, no
  warning). A REFUSED MID-LIFE write (an already-running host, manifest corrupted under a live
  store) surfaces differently: it reaches the deploy/rollback HTTP surface as the same 500
  `store-error` any other store fault gives (`DeployError::Io`), matching the PostgreSQL backend's
  own shape-mismatch handling above.
- **OpenBao settings — redirects are not followed, and every call refuses an unexpected status.**
  `RESTACT_SECRETS_URL` (feature `openbao`, ADR-0087) **must be the final address** — every request the
  adapter makes (put, meta, resolve, delete, ping) carries the real backend token in the `X-Vault-Token`
  header, which ureq never strips on a followed redirect (unlike `Authorization`), so a followed redirect
  would resend the real token to a host never named in config. Each call refuses any status outside its
  own allowlist as a secrets-backend error, never silently accepted as success: `resolve`, `meta` and
  `ping` accept **200 only**; `delete` and `put` accept **200 or 204** (OpenBao's normal write/purge-success
  shape — a blanket "refuse anything but 200" would wrongly reject a legitimate 204). The pre-existing 404
  handling is unchanged (`resolve`/`meta` treat a 404 as "not found"; `delete` treats one as already-purged).
  This is the same posture, and the same reason, as `RESTACT_OIDC_JWKS_URL` above. **Hardening
  (ADR-0100 hardening A1/A2):** unlike the JWKS URL's outright refusal,
  `RESTACT_SECRETS_URL`'s loopback gate is a WARNING, not a refusal — a plaintext `http://` to a
  **non-loopback** host boots with exactly one `warning:` stderr line naming
  `RESTACT_SECRETS_URL`, the scheme and the parsed host (never a query string or the configured
  mount/path), reusing the SAME `url::Url`-parsed loopback definition the JWKS gate uses. Boot
  still proceeds: a legitimate in-cluster `http://` OpenBao deployment (no TLS termination inside
  the cluster network) is a real, if discouraged, shape, so this is an operator-visible signal, not
  a refusal. **Userinfo in `RESTACT_SECRETS_URL` (a `user:password@` authority) is REFUSED at
  boot** (A2), `fatal:`-named, before any parsing continues or a network call is attempted —
  there is no legitimate use for it (the OpenBao credential is always
  `RESTACT_SECRETS_TOKEN_FILE`, never inline in the URL), so unlike the plaintext-to-non-loopback
  case this has no operator-facing trade-off to preserve. **A query string or fragment (`?`/`#`)
  anywhere in `RESTACT_SECRETS_URL` is ALSO refused at boot** (hardening I-1), on the same `fatal:`-named, never-echoes-the-value shape as A2 — a query
  before the mount path sends the boot ping to `/`, and one appended after the mount mangles every
  KV request path, so this loses no legitimate configuration. Both the A2 and I-1 checks run on the
  RAW `RESTACT_SECRETS_URL` string, before any `url::Url::parse` attempt, so a value `url::Url`
  itself can't parse (e.g. an out-of-range port) can't skip either refusal. **A3: every remaining
  error/warning/fatal path that touches `RESTACT_SECRETS_URL` also redacts a query string or
  fragment**, via `redact_secrets_url`/`redact_secrets_url_in` (`telemetry.rs`) — the boot-check
  failure line, the OpenBao adapter's own parse/dial errors, the success banner, and an anonymous
  caller's runtime 503 `detail` alike — defense in depth alongside the A2/I-1 refusals above, not
  the sole mechanism.

> ⚠️ **Object data plane.** The data plane is **first-writer-owns**: the first writer of an object
> owns it (`$owner`) and only the owner may write its *undeclared* properties (ADR-0023). But under
> the anonymous-open default **every caller is `anonymous`**, so they all share ownership — treat an
> exposed, unauthenticated host's undeclared object data as world-writable, and **enable auth**.
> Declared properties follow their `acl`/`final`; the reserved `@`/`$` namespaces are unaddressable;
> shared properties aren't writable via the data plane; per-object size + `RESTACT_QUOTA_CALLS` bound
> growth. Verbs that emit `text/html` (e.g. `render-html`) render
> attacker-controlled data: the host sends `nosniff` + a strict CSP, but don't serve such output
> same-origin with privileged cookies.

### Who may define a verb where

Two different questions, with two different answers — conflating them is how a multi-tenant
deployment ends up with a hole ([ADR-0060](../spec/decisions/0060-verb-redeploy-write-acl.md),
[ADR-0079](../spec/decisions/0079-fresh-key-deploy-authorization.md)):

- **Replacing an existing verb** is governed by that verb's own `write` ACL, on every interface —
  `POST /v1/modules` at an already-registered **exact** route is the same operation `PUT :verb/code`
  performs, and both are gated. An authorized non-owner gets a *code* grant only: the owner and
  policy are preserved verbatim, `exec=` is refused (`400`), `runs_as=owner` is refused (`403`), and
  a runs-as-owner verb is replaceable by its owner alone. `PUT :verb/policy` and `DELETE :verb/code`
  are **owner-only** (`manage`).
- **Defining a verb at a route nothing is registered at yet** is *first-deployer-owns* — there is no
  prior registration whose ACL could be consulted. On a multi-tenant host the authority that answers
  "may this principal define a verb here?" is **object ownership**, and it is consulted only in the
  coupled binding modes:

| `RESTACT_OBJECT_BINDING` | Fresh route on an object you own | …on someone else's object | …on an object that doesn't exist |
|---|---|---|---|
| `implicit` (default only without authentication) | allowed | **allowed** — planes are decoupled | allowed |
| `auto-create` | allowed | `403` | allowed; the object is minted **caller-owned** |
| `strict` | allowed | `403` | `409 object-binding` |

**Wildcard routes are covered too.** A route with `{id}` segments is gated on its deepest **concrete
ancestor** — the literal prefix up to the first wildcard — so `ws/{id}:pageView` and
`ws/{id}/pages/{id}/blocks/{id}:cellView` both require ownership of `ws`. A route with a *leading*
wildcard (`{id}:v`) owns no object at all and is refused (`409`) in the coupled modes; a truly
unbound service-root verb (`:bulkPing`) binds to root and is exempt.

**Reserved accessors and lifecycle hooks at root scope are operator-only (restact#279).** Root scope
is the unbound service root (`:get`) or a leading-wildcard route (`{id}:get`). A reserved
representation accessor (`get`, `list`, `create`, `update`, `set`, `delete`) bound there answers every bare data-plane request that has no more specific accessor, and
runs with the *caller's* authority — so any principal able to plant one could read, or rewrite as
another user, every object on the host. Whenever auth is configured, in **every** binding mode
(`implicit` included), `POST /v1/modules`, `PUT :verb/code` and `POST :verb/rollback` on such a root-scope
route answer `403` unless the caller matches `RESTACT_ADMIN_RESET` (the operator; a path-scoped
sub-token never qualifies). The same rule covers the lifecycle hooks (`onCreate`, `onChange`,
`onDelete`) at root scope: a root hook sees every creation's path and creator. With no operator
configured nobody may bind one. A reserved accessor or hook
bound to an object the caller owns, and any other service-root verb name, are unaffected, as is an
anonymous-open host (no auth).

Three companion rules close the same hole. (1) **Root scope is the registry's own parse**: an object
path must be canonical on `POST /v1/modules` and on every `:verb/<prop>` route, so a path with an
empty segment or a leading or trailing `/` (`/:get`, `//:get`, `/{id}:get`, `%2F:get`, `a//b:zap`) is
`400 invalid-input` for every caller, the operator included; those spellings would otherwise alias root scope
and dodge the gate under `implicit` binding. (2) **`PUT :verb/props` at root scope is operator-only**
(`403` for everyone else on an auth-on host): a declared property's ACL is resolved registry-wide, so a
declaration on a root-scope verb would reshape every object's reads and writes: a property ACL only narrows an object's own policy ([ADR-0112](../spec/decisions/0112-property-acl-only-narrows.md), restact#284), but it can still hide a member, wedge it `final` or inject a default everywhere.
(3) **The operator may remove any root-scope verb**: on an auth-on host `DELETE /v1/:get/code` (and
likewise any other root-scope route) by a caller matching `RESTACT_ADMIN_RESET` succeeds even when the
operator does not own the verb; everyone else is unchanged. This is the clean-up for a registration
planted before these checks; `/admin/reset` wipes the whole host and is not the remedy. **A delegated request (ADR-0109) is never the operator**, even when its grant's subject matches `RESTACT_ADMIN_RESET`: it is an ordinary caller at the four operator paths (deploy via `POST /v1/modules`, `PUT :verb/code` and rollback, root `PUT :verb/props`, and the operator root `DELETE`) (restact#285). To find one,
read the verbs listed in discovery (`GET …/meta` answers `403` to the operator on a verb it does not
own, so it cannot be used for this). Deployments are stored under their canonical route (an empty segment
is dropped and every `{name}` is spelled `{id}`). A record stored under another spelling by an older host is
re-keyed to its canonical route when the server boots. When several stored spellings share one canonical
route, with or without a record already under the canonical spelling, the most recently deployed record (code or policy; a props write keeps the stamp) wins, ties going to the lexicographically smallest stored spelling,
and the others are deleted with a warning. `DELETE` by the canonical route removes every stored spelling. As a stopgap while one is still in force,
`RESTACT_ACCESSOR_DISPATCH=off` disables accessor dispatch entirely and `RESTACT_LIFECYCLE_HOOKS=off`
disables lifecycle hooks (the first does not stop hooks). The authenticated-host default of `strict` (ADR-0113, restact#282) closes the non-root case; it protects only ancestors that already exist, so create every collection root (`ws` for `ws/{id}:…`) before users reach the host.

Three consequences to plan for before switching a live deployment to a coupled mode:

1. `strict` refuses a deploy onto an object that does not exist yet — **create the object first**.
2. **Collection roots are land-grabbable.** The data plane is first-writer-owns, so on a fresh auth
   host any authenticated caller can `PUT /v1/ws` and own the root every entity hangs under — and
   that owner may then define wildcard verbs which resolve on *every* principal's entity (the
   MOO class/instance model). Seed your roots, credentialed, **before** users can reach the port.
3. The gate reads `$owner`, **not** the object's `$policy`: granting someone `write` on an object
   (directly or through a governed anchor) does not let them define verbs on it.

Still open in every mode: an entity's owner may deploy a more-specific verb that shadows an inherited
one *on their own object*. Because verbs are run-as-caller, on a **shared** object that substituted
code executes with each visitor's authority. Deploy engine verbs `?runs_as=owner`
([ADR-0044](../spec/decisions/0044-runs-as-owner.md)) where that matters, and treat verb output as
untrusted at the client.

## Production checklist

Before exposing a host beyond localhost:

- [ ] **`RESTACT_JWT_SECRET`** set (auth on; no longer anonymous-only).
- [ ] If using **`RESTACT_TRUSTED_IDENTITY_HEADER`**: restact is reachable *only* through the trusted
      proxy, and that proxy **sets the header and strips any client-supplied copy** (otherwise identity
      is spoofable — ADR-0026). Prefer **`RESTACT_OIDC_*`** (Phase 2) for a cryptographically-verified
      forwarded token where you can — it needs no such reachability assumption.
- [ ] If using **`RESTACT_OIDC_*`**: all three of `RESTACT_OIDC_ISSUER` / `_JWKS_URL` / `_AUDIENCE`
      are set (audience validation is mandatory), the JWKS URL is HTTPS, and `RESTACT_OIDC_AUDIENCE`
      matches the audience your IdP mints for restact. **Egress to the issuer's JWKS host on 443 is
      allowed** (a blocked fetch fails closed → all OIDC tokens `401`).
- [ ] **Object data ACLs** declared on any object whose data isn't meant to be world-readable/writable
      (undeclared = public; ADR-0023). `RESTACT_QUOTA_CALLS` set to bound data-plane writes.
- [ ] **`RESTACT_OBJECT_BINDING`** left at its authenticated-host default `strict` (or `auto-create`) on any host where more than one
      principal deploys verbs — do not override it with `implicit`, which lets any authenticated caller
      define a verb at any not-yet-registered route, including under another principal's object
      paths ([Who may define a verb where](#who-may-define-a-verb-where)). With it set: every
      **collection root** a wildcard-rooted verb binds to (`ws` for `ws/{id}:…`) is created,
      credentialed, **before** the host is reachable by users — roots are first-writer-owns.
- [ ] **`RESTACT_DATA_DIR`** set (durable store; required for process isolation).
- [ ] **`RESTACT_ISOLATION=process`** for cross-tenant memory isolation.
- [ ] **`RESTACT_QUOTA_FUEL`** / **`RESTACT_QUOTA_CALLS`** set (denial-of-wallet defense), plus
      **`RESTACT_QUOTA_WINDOW_SECS`** on any long-running host — without it the caps are lifetime
      cumulative and every active tenant eventually trips permanently (ADR-0057).
- [ ] **`RESTACT_REQUEST_TIMEOUT_MS`** / **`RESTACT_MAX_INFLIGHT`** / **`RESTACT_WORKER_TIMEOUT_MS`**
      reviewed for your load.
- [ ] **`RESTACT_BIND`** set deliberately, behind TLS termination.
- [ ] **`RESTACT_ALLOWED_HOSTS`** lists exactly the names clients use (the public name behind a
      proxy, plus any in-cluster service name). Avoid `*` unless the proxy in front pins `Host`.
- [ ] The management plane is reachable only by trusted principals (policy review).
- [ ] **If running active-active (`RESTACT_DATABASE_URL`):** the DB link is encrypted
      (`sslmode=verify-full` with a CA, **not** `RESTACT_PG_ALLOW_PLAINTEXT`); `/readyz` is wired
      as the orchestrator **readiness** probe (it does a `SELECT 1`, so a node whose DB link is down
      is drained) and the static `/healthz` as **liveness**; Postgres `max_connections` ≥ N ×
      (`RESTACT_PG_POOL_SIZE` + `RESTACT_PG_LOCK_POOL_SIZE` + a few LISTEN conns), plus up to
      `RESTACT_MAX_WASM_INFLIGHT` worker conns under process isolation; a large cluster is fronted by
      PgBouncer in **session** mode (transaction mode breaks the session advisory locks).

## Examples

```sh
# Local demo (default): open, ephemeral, localhost only.
cargo run -p restactd

# Durable + authenticated, still localhost.
RESTACT_DATA_DIR=./data RESTACT_JWT_SECRET=dev-secret cargo run -p restactd

# Hardened, exposed.
RESTACT_BIND=0.0.0.0:8080 \
RESTACT_ALLOWED_HOSTS=restact.example.com \
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_DATA_DIR=/var/lib/restact \
RESTACT_ISOLATION=process \
RESTACT_QUOTA_FUEL=1000000000 RESTACT_QUOTA_CALLS=10000 RESTACT_QUOTA_WINDOW_SECS=86400 \
  cargo run -p restactd --release

# Behind an authenticating reverse proxy (vendor-neutral): trust the identity the
# proxy forwards. Plug in whatever header your proxy emits — e.g.
# X-Auth-Request-Email (oauth2-proxy), Cf-Access-Authenticated-User-Email
# (Cloudflare Access), or Remote-User (Authelia). ONLY safe when restact is
# reachable solely through that proxy, and the proxy strips client-supplied copies.
# The proxy forwards the public Host, so list it.
RESTACT_BIND=127.0.0.1:8080 \
RESTACT_ALLOWED_HOSTS=restact.example.com \
RESTACT_TRUSTED_IDENTITY_HEADER=X-Auth-Request-Email \
RESTACT_TRUSTED_ROLES_HEADER=X-Auth-Request-Groups \
RESTACT_DATA_DIR=/var/lib/restact \
  cargo run -p restactd --release

# Cryptographically verified OIDC tokens (vendor-neutral; ADR-0026 Phase 2).
# Verifies a forwarded RS256/ES256 JWT against the issuer's JWKS — no
# reachability assumption. Point at any OIDC IdP (Auth0, Keycloak, Okta,
# Entra ID, Google, …); audience validation is mandatory.
RESTACT_BIND=0.0.0.0:8080 \
RESTACT_ALLOWED_HOSTS=restact.example.com \
RESTACT_OIDC_ISSUER="https://your-tenant.example.com/" \
RESTACT_OIDC_JWKS_URL="https://your-tenant.example.com/.well-known/jwks.json" \
RESTACT_OIDC_AUDIENCE="restact-api" \
RESTACT_DATA_DIR=/var/lib/restact \
  cargo run -p restactd --release

# Active-active: N nodes behind a load balancer sharing one PostgreSQL (ADR-0050).
# Needs a binary built with the `postgres` feature. Wire /readyz as the readiness probe.
RESTACT_BIND=0.0.0.0:8080 \
RESTACT_ALLOWED_HOSTS=restact.example.com,restact.internal \
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_DATABASE_URL="postgres://user:pass@db.internal:5432/restact?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem" \
RESTACT_ISOLATION=process \
RESTACT_QUOTA_FUEL=1000000000 RESTACT_QUOTA_CALLS=10000 RESTACT_QUOTA_WINDOW_SECS=86400 \
  cargo run -p restactd --release --features postgres
```

A two-node local demo lives in [`docker-compose.postgres.yml`](../docker-compose.postgres.yml)
(`docker compose -f docker-compose.postgres.yml up --build` → node A on `:8080`, node B on
`:8081`, sharing one Postgres).

### Container

The [`Dockerfile`](../Dockerfile) image already sets `RESTACT_BIND=0.0.0.0:8080`,
`RESTACT_DATA_DIR=/data` and `RESTACT_ALLOWED_HOSTS=localhost`, so it answers at
`http://localhost:8080` and refuses any other `Host` until you set the names clients use. Pass any
other variable with `-e` and persist `/data` with a volume. See
[Development → Docker](development.md#docker) for building the image.

```sh
# Durable + authenticated + process isolation, mapped to host port 8080.
docker run -d -p 8080:8080 \
  -e RESTACT_ALLOWED_HOSTS=restact.example.com \
  -e RESTACT_JWT_SECRET="$SECRET" \
  -e RESTACT_ISOLATION=process \
  -e RESTACT_QUOTA_FUEL=1000000000 -e RESTACT_QUOTA_CALLS=10000 -e RESTACT_QUOTA_WINDOW_SECS=86400 \
  -v restact-data:/data \
  ghcr.io/stackumi/restactd:latest
```

> A **bind-mounted** data dir (`-v ./data:/data`) must be writable by the image's non-root user
> (uid 10001), or the container **refuses to boot** (ADR-0100's F-2 amendment, 2026-09-24 — an
> unwritable `RESTACT_DATA_DIR` is a fatal error, never a silent fallback to in-memory). A
> **named volume** (`-v restact-data:/data`, as above) inherits the right ownership automatically.
