# Configuration

Set these environment variables before starting `restactd`. For a first run, see
[Install](start/install.md). The [command line reference](cli.md#environment-variables)
lists the separate settings for the `restact` client.

| I want to | Where to look |
|---|---|
| Change the port, allow a browser origin or persist data | [Core settings](#core) and [storage options](operate/storage.md) |
| Load examples or enable JavaScript and Python | [Seeding and runners](#seeding-and-runners) |
| Identify callers and control access | [Authentication and authorization](#authentication--authorization), [identity key](#identity-key) and [who may deploy](#who-may-define-a-verb-where) |
| Limit untrusted code | [Isolation](#isolation) and [quotas and rate limiting](#quotas--rate-limiting) |
| Configure events or external calls | [Events, hooks and objects](#eventing-lifecycle--object-features) and [mediated egress](#mediated-egress) |
| Run a shared host | [Production checklist](#production-checklist), [observability](#observability) and [admin routes](#admin) |
| See complete settings together | [Examples](#examples) and [container configuration](#container) |

## Environment variables

### Core

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_BIND` | `127.0.0.1:8080` | Bind address. Set `0.0.0.0:8080` to expose beyond localhost — **only with auth enabled** (see [Security](#security)). A non-loopback address also needs `RESTACT_ALLOWED_HOSTS`, and authentication or `RESTACT_ALLOW_UNAUTHENTICATED_BIND`, or the host refuses to start. Use an IP literal (`127.0.0.1:8080`, `[::1]:8080`): a host name that resolves to more than one address, such as `localhost` on a dual-stack machine, is refused at boot. `restactd healthcheck` reads this variable to find the host to probe. |
| `RESTACT_ALLOWED_HOSTS` | *(unset)* | Host names the server answers to, beyond the built-in `localhost`, `127.0.0.1` and `[::1]`, which are always accepted. A comma-separated list of DNS names or IP literals (IPv6 in brackets), matched case-insensitively against the request's `Host` on any port. Any other `Host` gets `403 forbidden`, on every route and on `/mcp`, a CORS preflight included, except `/healthz` and `/readyz`. This is the DNS-rebinding defense, not access control: a client writes its own `Host`, so a remote caller that sends `Host: localhost` passes, and a host reachable from another machine needs authentication. An entry with a port, scheme, path, leading dot or wildcard is a boot error. `*` alone accepts any `Host` and prints a boot warning; use it only when a proxy in front pins `Host`. **Required when `RESTACT_BIND` is not a loopback address**: without it the host refuses to start. The container image sets `localhost`. A host behind a reverse proxy that forwards the public `Host` must list the public name. Deployment config, not advertised in discovery. |
| `RESTACT_ALLOW_UNAUTHENTICATED_BIND` | *(off)* | Set `1`/`true` to let a host with no authentication configured (no `RESTACT_JWT_SECRET`, no `RESTACT_OIDC_*` set, no `RESTACT_TRUSTED_IDENTITY_HEADER`) bind a non-loopback address. Without it such a host refuses to start, because anyone who can reach the port can read and write. With it the host starts and prints a boot warning. It does not change a loopback bind or a host with authentication configured. The container image does not set it. `make docker-run` passes it while it publishes on loopback only, the compose demos pass it, and any other image run with no authentication must pass it too. A value that is not a boolean is a boot error. |
| `RESTACT_CORS_ALLOW_ORIGIN` | *(unset)* | Cross-origin access for browser clients. **Absent/empty → CORS off** (same-origin only; a page served from another origin, such as `examples/playground/`, needs its origin listed). Set to an exact origin (e.g. `http://localhost:8090`, or a comma-separated list) or `*` to emit `Access-Control-*` headers + answer preflight `OPTIONS`, so a browser client on another origin can call the API. A preflight (an `OPTIONS` with `Origin` and `Access-Control-Request-Method`) whose `Host` is permitted (`RESTACT_ALLOWED_HOSTS`) is answered on every path, before authentication and without a request slot, whether or not anything is there; one with any other `Host` gets that check's `403` or `400`, like any request. Any other `OPTIONS` is the ordinary `Allow` answer. Allowed methods `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`. The header lists follow the REST:ACT CORS Header Fields registry: a field tied to a feature is listed only while discovery advertises the feature. Allowed request headers: `authorization`, `content-type`, `if-match`, `if-none-match`, `idempotency-key`, `prefer`, `restact-write-scope` (`invocation-write-scope`), `last-event-id` (`event-subscriptions`), and `mcp-protocol-version`, `mcp-method` and `mcp-name` (`mcp-facet`). Exposed response headers: `etag`, `location`, `retry-after`, `link`, `allow`, `www-authenticate`, `restact-warning`, `restact-write-scope` (`invocation-write-scope`), `restact-read-set` and `restact-read-set-coarse` (`targeted-invalidation`), `content-disposition` (on every host, since downloads carry it) and `restact-webhook-replay` (`webhook-verification`). Every response to an admitted origin carries them, refusals such as `408`, `429`, `503` and `504` included; only the bare `414` or `431` the connection layer writes for an oversized request head carries none. The request headers a verb deployment declares are not allowed cross-origin. A configured origin list also admits `Origin: null` for a path-scoped sub-token's cross-origin read. **No credentials reflected** (bearer-token auth, not cookies) — so `*` is legal and CORS grants no new authority. The same list drives the cross-origin check on `POST`/`PUT`/`PATCH`/`DELETE` and on every `/mcp` request while `RESTACT_MCP` mounts the facet (with it unset, `/mcp` is an ordinary absent path, and only unsafe methods are checked): a browser request from another origin is refused with `403` unless its origin is listed here, or this is `*` and the request needed a CORS preflight (a JSON body or another non-simple `Content-Type`, or a method other than `POST`; an `Authorization` header does not count, since a browser or proxy can attach one without a preflight). A cross-site form or `text/plain` POST is refused even under `*`. Clients that send no `Origin` (curl, SDKs, servers) are unaffected. Deployment config, not advertised in discovery. |
| `RESTACT_MCP` | *(off)* | Set `1`/`true` to mount the remote MCP facet at `/mcp` and advertise the `mcp-facet` discovery feature; unset, `/mcp` does not exist. Streamable HTTP, stateless (`GET /mcp` returns `405`). Every `POST /mcp`, whatever message it carries (`initialize`, `tools/list` and notifications included), authenticates through the ordinary identity chain before the message is read. A credential that fails verification is an HTTP `401` with `WWW-Authenticate: Bearer`, never a tool error, and a chain that cannot decide is an HTTP `503` or `500`. A request without a credential is anonymous, so an anonymous-open host serves the facet anonymous-open too; an anonymous caller that a policy refuses gets a tool error. A refusal that carries `structuredContent` also carries one text item that serializes the same problem object. A path-scoped sub-token passes authentication and `tools/call` refuses it with a `403` tool error, and a delegated token is admitted while delegation is on (`RESTACT_DELEGATION`; discovery then also lists `mcp-delegated-tokens`) and bound as over HTTP: `call_action` of an action under a read-only grant is a tool error `403` `delegation-bound`, and once its grant is revoked the next `POST` is an HTTP `401`. The tool set is fixed: `call_function`, `call_action`, `get_operation`, `list_verbs`, `list_objects`, `get_object` (no raw writes, no deploy); all but `call_action` are marked read-only. No tool reaches [`/secrets`](http-api.md#secrets). Each tool runs through the same dispatch, policy and quota path as the equivalent HTTP request. A `POST` body is also charged an estimate of its parsed size beyond the bytes already charged to `RESTACT_MAX_INFLIGHT_BODY_BYTES`, before the request is parsed: `413` when that charge could never fit, else `429` `quota` past the share or `503` `unavailable` past the node budget, both with `Retry-After: 1`. A body over the document ceiling (1,048,576 values or 65,536 non-empty objects) is refused like a repeated member name. A success body comes back exactly as the verb produced it. An HTTP verb's own response is the exception, and the classification below does not apply to it: its `structuredContent` is always `{status, location?, body?}` (`body` is the JSON value for a JSON type, else the text, and the exact text when a member name repeats or the document is over the value or object ceiling), a status of `400` or more is a tool error, `content[0]` is the host's lead "the verb answered NNN[; Location: v]" (a status of `400` or more adds "; its content follows (the verb's own, not a refusal of the server)") with the body as a second text block, and `_meta["restact/http-response"]` carries `{status, location?, contentType?}` (no `contentType` when the verb declared none). A verb that declares no media type is never read as JSON: a UTF-8 body is text only and any other a blob, with no `structuredContent`. A wasm component or a native verb that returns JSON declares `produces=application/json`; a script verb has that type by default. A declared type is classified by its `Content-Type`, as follows. A declared JSON type (`application/json`, `text/json`, `+json`) carries `structuredContent` when the body is an object, or on MCP `2026-07-28` any JSON value (repeated keys, the reserved raw-value member name or a document over the value or object ceiling disqualify it; U+0000 does not), plus the text block. Any other UTF-8 body of a textual or absent type is text only. Everything else (a non-textual type, or bytes that are not UTF-8) is base64: an `image` or `audio` block for those types, otherwise a blob resource whose `uri` is the percent-encoded URL of the equivalent HTTP request, on the origin `RESTACT_PUBLIC_ORIGIN` names (else `http://` and the request's `Host`). `/mcp` enforces `RESTACT_ALLOWED_HOSTS` and refuses a cross-origin `Origin` on every method, as described under `RESTACT_CORS_ALLOW_ORIGIN`. Implemented in `host/src/mcp_facet.rs`. |
| `RESTACT_PUBLIC_ORIGIN` | *(unset)* | The origin clients reach this host at, such as `https://api.example.com`: the origin of the `uri` the `/mcp` facet writes into a blob resource. Unset, the uri is `http://` and the request's `Host`, which is wrong behind a proxy that terminates TLS or renames the host. Only a scheme and an authority: `http` or `https`, lower case, no default port (`:443` on `https`, `:80` on `http`), no userinfo, path, query, fragment or trailing `/`, no `*`, empty label or port `0`, written as a browser writes an `Origin`. A host name may end in one dot, and surrounding whitespace is not trimmed. Any other value, an empty one included, refuses boot (exit 1), naming the variable; unset it instead. It is read only from this variable, never from `Forwarded` or `X-Forwarded-*`, which stay ignored. It is a label: it does not add a name to `RESTACT_ALLOWED_HOSTS` and it is not same-origin for the cross-origin check, so list the name in `RESTACT_ALLOWED_HOSTS` (and a browser page's origin in `RESTACT_CORS_ALLOW_ORIGIN`) as before. Same as restact-js's `publicOrigin`. |
| `RESTACT_DATA_DIR` | *(unset)* | Enables the durable content-addressed `FsStore` at this path; the store's files live in `<data-dir>/store/`, and the host's own files (the lock, snapshots) sit beside it. **Absent → in-memory, ephemeral** (everything is lost on restart). **Set, but opening the store or loading its `page-token.key` fails for any reason** (an unwritable directory, or a corrupt `store/deployments.json`/`store/registrations.json`/`store/format.json`) **is a FATAL boot refusal**  — matching a bad `RESTACT_DATABASE_URL` below; it never silently (or loudly) falls back to an ephemeral store, which would lose every write at the next restart. **One server per directory:** the host takes an exclusive lock on `<data-dir>/locks/data-dir.lock` before opening the store and holds it until it exits (isolation workers hold no handle on it; on Linux each is killed when the host dies). A second host on the same directory refuses to start, exit 1, naming the holder. A filesystem that cannot lock (some network filesystems) logs one warning and the host serves unlocked, except under `RESTACT_ISOLATION=process`, where the host refuses to start. A directory holding `RESTORE-IN-PROGRESS.json` also refuses to start, and so does one whose top level holds the older layout's store files (nothing migrates it; see [Troubleshooting](operate/troubleshooting.md#the-data-directory-has-the-old-layout)). |
| `RESTACT_DATABASE_URL` | *(unset)* | Enables the optional **PostgreSQL active-active backend** — N stateless nodes behind a load balancer sharing one Postgres. Takes precedence over `RESTACT_DATA_DIR`. **Requires the `postgres` Cargo feature** (a binary built without it refuses to start). A bad URL is fatal. See [Clustering](#clustering--horizontal-scaling-postgresql) for the full `RESTACT_PG_*` knobs. |
| `RESTACT_OPENAPI_SPEC` | *(unset)* | Path to an operator-authored OpenAPI 3.1 **base document** that `GET /openapi.json` merges with the live generated parts on every request: `info."x-restact"` and each verb's `x-restact-verb` always stay live, a path/method the base already documents keeps the operator's own operation object (only its descriptor is refreshed), and everything else — notably the data plane, which the generator never documents on its own — passes through untouched. `.yaml`/`.yml` parses as YAML, anything else as JSON. An integer outside 64 bits that fits in 128 is an error; quote it to keep it as text. **Absent → the fully generated document.** A missing file or a syntax error is fatal at startup. See `openapi/examples/library.openapi.yaml` for a worked example. |

### Clustering / horizontal scaling (PostgreSQL)

By default, a single node manages shared state locally and uses the filesystem or in-memory store.
To run several nodes against the same PostgreSQL database, set `RESTACT_DATABASE_URL` on each
node. Use a binary built with the `postgres` feature (`cargo build -p restactd --features postgres`).

PostgreSQL coordinates writes across nodes. Advisory locks serialize object writes to prevent
lost updates. Schedules fire once across the cluster, with failover. Nodes also share idempotency
keys, async operations, quotas and SSE events. Discovery does **not** advertise the storage backend.

**Connection security is fail-safe (no silent plaintext).** The DB connection defaults to
`sslmode=require`; the downgradeable modes (`disable`/`allow`/`prefer`) are **refused**
unless `RESTACT_PG_ALLOW_PLAINTEXT=1` (the loopback/dev opt-out — a throwaway `postgres:16`
has no TLS). Use `sslmode=verify-full` (with a CA) for MITM protection in production.

The host sets `READ COMMITTED` on every connection, overriding database and role defaults.
The per-owner limits on operations, schedules and subscriptions depend on this isolation level.

**Clocks.** Use NTP to keep each node within 60 seconds of the database clock. Each node checks
a delivery's timestamp against its own clock. The webhook replay guard uses the database clock
for retention, claim expiry and pruning.

**Database errors.** The idempotency claim and webhook replay guard **fail closed**. The host
returns `503` `unavailable` with `Retry-After: 1` and nothing runs.

Use the same timeouts on every node so they agree on how long a request can hold a pending
idempotency key. The host adds the webhook lease (about 95 s), the request timeout
(`RESTACT_REQUEST_TIMEOUT_MS`, rounded up to whole seconds, or 60 s if set to `0`) and a 30 s margin.
If the key is older than that limit (185 s by default, measured on the database clock), a retry returns
`409` `conflict`.

A cross-node quota read **fails open** on a database error. The host logs
`restact.pg.quota read_failed fail_open=true`. On each pruning tick, `pg_try_advisory_lock`
selects one node to run the cleanup.

The released `-full` image includes the PostgreSQL backend. To build an image from source,
use `WITH_PG=true` (`make docker-build-pg`). Run `scripts/postgres-test.sh` to verify the backend.

PostgreSQL uses different limits from the in-memory store. Each insert enforces both the byte
and row limits on `event_log`. **Set the same event log limits on every node.** The background
pruning job limits the size of the idempotency and operations tables. Use the `RESTACT_PG_*`
settings below to tune those limits, pruning and the connection pools.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_PG_ALLOW_PLAINTEXT` | *(unset)* | Boolean. `1`/`true`/`on`/`yes` (trimmed, case-insensitive) permit a plaintext/downgradeable DB link (`sslmode=disable`/`allow`/`prefer`); unset or `0`/`false`/`off`/`no` refuse it; any other value, including an empty one, **refuses boot** naming the variable. The loopback/dev/CI opt-out; never set it for a DB reached over an untrusted network. |
| `RESTACT_PG_POOL_SIZE` | `16` | Query connection pool size (per node). |
| `RESTACT_PG_LOCK_POOL_SIZE` | `16` | Advisory-lock-holder pool size — the **per-node concurrent-object-write ceiling** (each object write and each verb-management write holds one lock connection for its critical section). Raise it for write-heavy clusters. |
| `RESTACT_PG_RUNTIME_THREADS` | `4` | Worker threads on the backend's dedicated Tokio runtime. |
| `RESTACT_PG_RESYNC_INTERVAL_SECS` | `60` | Whole seconds, 1 to 86400. How often a node reconciles its verb registry with the stored deployments and policies, whatever its LISTEN connection did; it bounds how long a node can serve a stale verb or policy after a lost notification. A tick reads the deployments table once, plus one single-row read per in-memory verb the table lacks, plus the code of a verb whose code changed. A second timer on the same interval reloads the schedule and subscription registrations from the database, holding the live registration table's write lock across the read so a registration created while it runs is kept. A node also reconciles whenever its LISTEN connection is re-established, registrations included. Before each schedule or subscription firing a PostgreSQL node reads that registration's row by primary key (one indexed read per firing, not per sweep), so a registration deleted on a peer node does not fire once the delete has returned 204. Any other value, `0` included, **refuses boot** naming the variable; there is no off switch. |
| `RESTACT_PG_STATEMENT_TIMEOUT_MS` | `30000` | Server `statement_timeout` — bounds a stuck write body OR an advisory-lock wait. A write takes its locks in one pass, or in two where the first finds more to lock. Each pass is one statement, so this bounds the whole pass, not each lock. `0` disables the server-side bound (the `with_locks` calling thread is still bounded by `RESTACT_PG_OP_TIMEOUT_MS`, but a contended lock can then tie up a lock-pool connection until it drops — **not recommended**). |
| `RESTACT_PG_ACQUIRE_TIMEOUT_MS` | `10000` | Pool-acquire timeout (the Nth concurrent writer past the lock pool fails fast instead of parking). |
| `RESTACT_PG_OP_TIMEOUT_MS` | *(stmt timeout + 5000)* | Hard ceiling on how long a sync store call parks the calling thread waiting on the dedicated runtime/DB. Also backstops the `with_locks` advisory-lock acquire (the one PG path that doesn't flow through the generic sync bridge). |
| `RESTACT_PG_CONNECT_ATTEMPTS` | `5` | Bounded retry on a **transient** startup connect (a slow/restarting/failing-over DB), so a node doesn't crash-loop. A bad URL / disallowed TLS mode is still fatal immediately. |
| `RESTACT_PG_CONNECT_TIMEOUT_SECS` | `180` | Overall connect budget across the retry schedule. |
| `RESTACT_PG_PRUNE_INTERVAL_SECS` | `300` | How often the leader node prunes idempotency keys, settled operations and expired blob pins, and clears the stored read set of old `onDelete` events (see `RESTACT_PG_RETENTION_SECS`). The event log's rows are not pruned here; they are bounded on insert, and subscription claim state is one row per subscription, so it needs no pruning. |
| `RESTACT_PG_RETENTION_SECS` | `3600` | Age after which idempotency keys and settled async operations are pruned. A key with no recorded outcome is kept until it is also older than any request could hold it (about three minutes at the default settings; see [Idempotency](http-api.md#idempotency)), so a short value does not shorten that. Also the age after which an `onDelete` event's stored read set is cleared (the event stays in the log; a node that reads it later withholds it, so keep nodes from falling this far behind), and the age after which a blob pin expires: a pin left by a node that died mid-write is dropped by the leader's prune, and the binary value it kept is deleted if nothing references it. A binary write whose pin expired before it committed answers `503`, and so does a `get-bytes` of a value the same invocation staged with `set-bytes` after its pin expired. Keep this well above the longest invocation tree's wall time (the root verb's wall time, at most `RESTACT_MAX_VERB_WALL_MS`, bounds the whole tree): a lower value makes binary commits in long trees answer `503`. A pin's age is its writer's clock against the leader's, so keep node clocks within a small fraction of the retention. Creating an operation also deletes the owner's settled operations past its newest 1024, whatever their age. The prune and that deletion skip rows the other holds. |
| `RESTACT_PG_EVENT_LOG_MAX_BYTES` | `67108864` (64 MiB) | Most bytes the shared `event_log` holds, counted as `RESTACT_EVENT_RING_MAX_BYTES` counts, plus the length of an `onDelete`'s stored read set. Every publish deletes the oldest events until the new one fits, so the log never exceeds the larger of this value and the newest event. A positive whole number of bytes no larger than `i64::MAX` and no smaller than the largest event a verb can publish; any other value refuses to start, naming the variable. Not `RESTACT_EVENT_TOTAL_MAX_BYTES`, which sizes each node's memory. |
| `RESTACT_PG_EVENT_LOG_CAP` | `10000` | Most `event_log` rows kept for SSE replay, a **global** window across all topics: a hard cap checked at every insert alongside the byte bound, whichever binds first (a high-volume topic can evict a quiet topic's backlog, which the quiet topic's next resume reports as a `gap`). It also caps the per-topic bookkeeping that tells a resume what was trimmed. A positive whole number no larger than `i64::MAX`; `0`, junk or a larger value refuses to start, naming the variable. |

> **Process isolation composes with PostgreSQL.** `RESTACT_ISOLATION=process` needs
> no data dir under PG: the worker subprocess inherits `RESTACT_DATABASE_URL` and shares
> the same database (a single lazy connection), so its `object.set`/`set-at` commits
> serialize cluster-wide through the same advisory locks; the parent owns the prune loop, the event transport and the
> quota debit. Size `max_connections` accordingly
> (see the checklist).

### Authentication & authorization

Enable one or more methods from [Add authentication](guides/authentication.md).
The host checks a trusted proxy header first, then OIDC/JWKS, then an HS256 bearer token.
It skips unconfigured methods. **OIDC and trusted headers work without `RESTACT_JWT_SECRET`.**
A request without credentials is anonymous. An invalid credential can cause a `401` even on a public route.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_TRUSTED_IDENTITY_HEADER` | *(unset)* | **Enable switch** for trusted forwarded identity (no signature check). Name of the request header carrying the subject (an email or user id) → `Principal.subject`. Trusted **at face value**; see the caveat below. Absent → feature off; set but blank or not valid Unicode refuses boot. |
| `RESTACT_TRUSTED_ROLES_HEADER` | *(unset)* | Optional. Header with comma/whitespace-separated roles → `Principal.roles`. Needs `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_TRUSTED_SCOPES_HEADER` | *(unset)* | Optional. Header with whitespace-separated scopes → `Principal.scopes`. Needs `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_TRUSTED_GROUPS_HEADER` | *(unset)* | Optional. Header with comma/whitespace-separated groups → `Principal.groups` (for the `group:` policy matcher). Needs `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_RESERVED_SUBJECT_PREFIXES` | *(unset)* | Comma-separated subject prefixes (entries trimmed, empty ones ignored), for example `agent:`. A subject from OIDC or the trusted identity header that starts with one is refused `401`; an HS256 bearer or sub-token may use it, which is how your own services authenticate inside the namespace. Combined with prefixes an embedder reserves through `HostBuilder::reserve_subject_prefix`; neither source can remove the other's, and `RESTACT_EXTERNAL_SUBJECT_ALLOW` cannot lower them. End each prefix with its separator (`agent:`, not `agent`). An entry holding whitespace or a control character refuses boot (`fatal:`). |
| `RESTACT_EXTERNAL_SUBJECT_ALLOW` | *(unset)* | Comma-separated tokens from `colon` and `whitespace` that relax the default character rules for subjects from OIDC and the trusted identity header. By default such a subject is refused `401` when it contains `:` (or the fullwidth colon U+FF1A), whitespace, or a Unicode format character. `colon` lifts the `:` rule (set it when your IdP issues colon subjects: GitHub Actions, GitLab CI or Kubernetes workload tokens, SPIFFE, Tailscale tsidp, Keycloak federation without import); `whitespace` lifts the whitespace rule. Control characters and format characters are always refused, and reserved prefixes still apply. An unknown token refuses boot. The boot log states the rules in force and each refusal logs its mechanism and rule class (never the subject). |
| `RESTACT_IDENTITY_DISCLOSE_REAL` | *(off)* | Set `1`/`true` to let verbs see the real caller identity. Off, the ambient `identity` capability returns a **pairwise** subject (a keyed hash of the verb's owner and the caller: stable for that owner, different for every other), `claim()` returns none except for the names in `RESTACT_IDENTITY_CLAIMS`, and `subject-kind()` says `pairwise`. On, verbs see the real subject and every claim, `subject-kind()` says `real`, discovery advertises `identity-real`, and boot logs a `warning:` naming the setting. Roles, scopes and groups are returned either way, and the host's own authorization always uses the real subject. A value that is not a boolean refuses boot. Decide it before verbs store data: switching later changes every identifier they hold. The store records the mode its data was written under: a boot over data whose recorded mode differs from this setting refuses, naming both, and `restactd identity-key mode <pairwise|real>` switches the record offline. A store that already holds data but has no identity key refuses to boot unless this is on or you run `restactd identity-key create` ([Identity key](#identity-key)). Server-wide: there is no per-verb or per-owner override. |
| `RESTACT_IDENTITY_CLAIMS` | *(unset)* | Comma-separated claim names a verb's `claim(name)` may still read while pairwise identity is on (no effect when `RESTACT_IDENTITY_DISCLOSE_REAL` is on). Choose claims that do not identify one person across owners. Refuses boot when it names `sub`, `act`, `grant` or the `RESTACT_OIDC_SUBJECT_CLAIM` claim, or holds an empty or padded entry. |
| `RESTACT_OIDC_ISSUER` | *(unset)* | Expected `iss` claim. One of the three variables that enable OIDC/JWKS verification (`RESTACT_OIDC_ISSUER`, `RESTACT_OIDC_JWKS_URL`, `RESTACT_OIDC_AUDIENCE`); all three are required. Setting any `RESTACT_OIDC_*` variable, even to an empty value, without all three of issuer, JWKS URL and audience non-blank refuses boot and names the missing variables, so a host never starts with OIDC silently off. Confirm the boot line `auth: OIDC/JWKS verification enabled …`. |
| `RESTACT_OIDC_JWKS_URL` | *(unset)* | URL of the issuer's JWKS (signing keys). It must be `https://`: a remote plaintext URL refuses boot, because the JWKS is the trust root and a plaintext fetch can be tampered with. Plain `http://` is accepted only to a loopback host (`localhost`, any `127.0.0.0/8` address, or `::1`) for dev and test, and a URL that does not parse refuses boot. Redirects are not followed, so this must be the final URL. The key set is fetched with a size cap and cached (TTL plus a throttled refetch on an unknown `kid`). A failed fetch rejects a token whose `kid` is not held; a held key keeps verifying past its TTL until a fetch succeeds. |
| `RESTACT_OIDC_AUDIENCE` | *(unset)* | Expected `aud` claim. **Audience validation is mandatory** — there is no way to disable it. |
| `RESTACT_OIDC_JWT_HEADER` | `Authorization` | Optional. Request header carrying the token (a leading `Bearer ` is stripped). An invalid header name refuses boot. Custom headers (e.g. a proxy-forwarded `X-Id-Token`) carry the raw JWT. |
| `RESTACT_OIDC_SUBJECT_CLAIM` | `sub` | Optional. Claim mapped to `Principal.subject`. |
| `RESTACT_OIDC_ROLES_CLAIM` | `roles` | Optional. The one claim that holds the caller's roles: the name of a top-level claim (`https://example.com/roles`), or a JSON Pointer that starts with `/` (`/realm_access/roles`). It replaces `roles`. A dot is part of a name, so `realm_access.roles` does not reach into `realm_access`. The claim must be a list of strings. Anything else gives no roles and logs a warning with the JSON type. A blank value, a malformed pointer or a claim with its own meaning (`sub`, `scope` and the like) refuses boot. Name only a claim that your identity provider fills and users cannot edit. |
| `RESTACT_OIDC_GROUPS_CLAIM` | `groups` | Optional. The same for the caller's groups. |
| `RESTACT_OIDC_JWKS_TTL_SECS` | `3600` | Optional. JWKS cache TTL in seconds. A value that is not a whole number (empty included) refuses boot. |
| `RESTACT_JWT_SECRET` | *(unset)* | Enables HS256 bearer tokens. A missing secret leaves HS256 off. Tokens without `exp` get `401` (see `RESTACT_JWT_MAX_TTL_SECS`). An empty or blank value, invalid Unicode, fewer than 32 bytes or the well-known example `replace-with-at-least-32-random-bytes` prevents startup. Generate a secret with `openssl rand -base64 48`. Once ANY auth is configured (this, the `RESTACT_OIDC_*` set or `RESTACT_TRUSTED_IDENTITY_HEADER`), an anonymous caller may not mutate — deploy, `:verb` management writes and data-plane `PUT`/`PATCH`/`DELETE` answer `401` (so an unauthenticated caller cannot match the `owner` matcher of an anonymously-owned or seeded resource and seize it); reads and execute-policy-gated action invocation stay open. **The subject `anonymous` is reserved**: an absent `$owner` resolves to `anonymous`, so a credential carrying that exact, case-sensitive subject (an HS256 bearer or sub-token, an OIDC token, the trusted identity header, the remote MCP facet, an exchange `actor_token`) would own every ownerless object and pass the anonymous-mutation rule above; it is refused `401` on every path (and a stored delegation grant whose subject is `anonymous` never yields a delegated principal), whether or not delegation is on. The bearer and OIDC refusals carry the same body as an invalid credential on that path; the trusted-header refusal carries its own plain "credential is not accepted" detail. Near-misses such as `Anonymous` stay ordinary subjects. A subject containing a control character (NUL, newline, tab, DEL, C1) is refused `401` on every ordinary path, HS256 included, so that every store treats a subject alike. Anonymous callers share one label, so an anonymous `Idempotency-Key` is ignored on every host (an invalid one is refused `400`). With auth configured an anonymous caller also owns no async operations, schedules or subscriptions: `Prefer: respond-async` is ignored (the action runs synchronously), it lists none, gets `404` on `GET /operations/{id}` and on a registration item, and `401` on `DELETE /operations/{id}`. On a host with no auth configured anonymous operations still work. Every operation id carries an unguessable random suffix. `restactd token mint` reads it too, with the same checks, to sign tokens. |
| `RESTACT_JWT_MAX_TTL_SECS` | `604800` (7 days) | The longest an HS256 token may live, in seconds. A token is refused `401` when `exp` is more than this plus 60 seconds ahead of the host's clock, so lifetime is measured from the moment of the request, not from `iat`. `off` or `0` removes the cap; `exp` is still required. A whole number of at least `3600` is the cap; `1` to `3599`, an empty value or anything that is not a whole number (`7d`, `-1`) refuses boot, even with no `RESTACT_JWT_SECRET` set. With `off` and a secret set, the host logs a boot warning. Every node of a cluster must set the same value, or nodes disagree about which tokens they accept. `restactd token mint` reads it too and refuses a `--ttl` over the cap. It configures no authentication, so setting it does not satisfy the unauthenticated-bind check. OIDC token lifetime is left to the identity provider. |

> **OIDC/JWKS verification** cryptographically verifies a forwarded RS256/ES256
> JWT against the issuer's published keys — the production alternative to trusting a header
> (you switch from a demo to real verification by configuration alone). The verification algorithm is **pinned
> from the JWK** (`RSA`→RS256, `EC P-256`→ES256), never from the token header, so an alg-confusion
> or `alg:none` token is rejected; `iss`/`aud`/`exp`/`nbf`/`iat` are all validated, fail-closed
> (including a zero/unavailable wall clock). When both OIDC and HS256 are configured on the same
> header, OIDC wins on success. Only a token that is not an OIDC token (not a JWT, or no `kid`)
> falls through to HS256, so HS256 service tokens still authenticate; a token that fails OIDC
> verification (bad signature, unknown `kid`, expired, wrong `aud`) gets `401`. A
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
> - **Request classification.** Under authentication the host also checks an OIDC token against the keys it holds before it takes a request slot, to decide whether the caller counts against the anonymous shares. That check never fetches the JWKS: an unknown `kid` starts one background refresh, and the request that triggered it counts as anonymous until the key arrives. During an issuer outage past the TTL, OIDC callers count as anonymous for the shares while their tokens still verify with the held key.
> - **Blocking pool.** Signature checks run briefly on the blocking pool. A request whose token names a key
>   the host does not hold waits for the fetch already running without holding a pool thread, for at most the
>   fetch's 8 s timeout, and stops waiting when its client goes away. At most 256 requests wait on one fetch;
>   past that a request gets `503 unavailable` with `Retry-After: 1`.
> - **JWKS access.** Allow outbound HTTPS to the host and port in `RESTACT_OIDC_JWKS_URL`
>   (port 443 by default). The signing keys can be on a different host from `RESTACT_OIDC_ISSUER`.
>   If a fetch fails, the host can still verify tokens with cached keys, even past the cache TTL.
>   Tokens whose keys are missing get `401`. The binary includes Mozilla CA roots
>   (`webpki-roots`) and needs no OS CA store.
> - **One identity source per subject namespace.** Principals from OIDC and HS256 share a flat
>   subject namespace (no issuer prefix), so an HS256 token with `sub:"alice"` and an OIDC token for
>   `alice` are the same principal for ownership/ACLs. If you enable both, ensure their subject
>   namespaces don't overlap (or rely on one source); a leaked HS256 secret could otherwise
>   impersonate an OIDC subject. To keep a namespace for subjects you mint yourself over HS256, list
>   its prefix in `RESTACT_RESERVED_SUBJECT_PREFIXES`: OIDC and the trusted header can then never
>   produce it. Independently, a subject from those two sources may not contain `:`, whitespace or a
>   format character unless `RESTACT_EXTERNAL_SUBJECT_ALLOW` relaxes the first two. Issuers that put a
>   colon in `sub` on purpose (GitHub Actions, GitLab CI, Kubernetes service accounts, SPIFFE, tsidp)
>   need `RESTACT_EXTERNAL_SUBJECT_ALLOW=colon`. Plain overlapping names such as `alice` still rely on
>   the one-source rule. Do not give a local identity a subject that begins with `https://` or `did:` (an HS256 `sub`, `restactd token mint --sub`, a `colon`-relaxed header subject) unless the mechanism verified that the identity controls that identifier; each of those can produce one.

> [!WARNING]
> **Trusted-header mode trusts the header at face value — only enable it when restact is
> *exclusively* reachable through a trusted proxy that removes the client's copy of every header restact
> trusts and then sets its own.** That is this header and any `RESTACT_TRUSTED_ROLES_HEADER`,
> `RESTACT_TRUSTED_GROUPS_HEADER` or `RESTACT_TRUSTED_SCOPES_HEADER` you configure, including one the proxy
> does not set itself. Appending a value is not enough: restact reads the first copy of a header and
> splits a roles, groups or scopes value into a list, so the client's entries survive whether the proxy
> adds a second copy or joins its value onto the client's. With `RESTACT_TRUSTED_ROLES_HEADER=X-Forwarded-Roles`,
> a signed-in user who adds `X-Forwarded-Roles: admin` to a request gets the `admin` role. With the mode
> on, restact performs **no** signature check (OIDC/JWKS verification does that): if a client can reach
> restact directly, it can spoof any identity by sending the header. The proxy authenticates the user
> (Cloudflare Access, oauth2-proxy, Authelia, Keycloak, Tailscale Serve, Traefik forward-auth, …) and
> forwards the result; restact stays vendor-neutral. When both a trusted header and a bearer token are
> present, **the trusted header wins** (precedence above); an absent/empty header falls through to the
> bearer path, so service tokens still authenticate there. On startup the host logs which header is
> trusted (`auth: trusted identity header '<name>' enabled …`) so the mode is never a silent surprise.
>
> An operator plugs in whatever header their proxy emits, e.g. `Cf-Access-Authenticated-User-Email`
> (Cloudflare Access), `X-Auth-Request-Email` (oauth2-proxy), or `Remote-User` (Authelia).

> **Verb policy matchers.** A verb's policy (`GET`/`PUT /act/<obj>:<verb>/policy`) gates
> `read`/`execute`/`write`, each an OR-list of canonical matchers — `public`, `owner`, `sub:<id>`,
> `role:<r>`, `group:<g>`, `scope:<s>`, `claim:<k>=<v>` (the same vocabulary as per-property ACLs and
> object `$policy`). In a verb policy a single matcher may be written/read as a bare string; a list is a JSON array. An object `$policy` and a property ACL take arrays only.
> A verb uploaded through `POST /act/modules` starts owner-only for every action (see [Deploy a verb](http-api.md#deploy-a-verb)); `exec=public` opens `execute`.

### Isolation

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ISOLATION` | *(unset)* | Set to `process` for per-request worker-process isolation; only an unset variable runs in-process, and any other value, an empty one included, refuses to start (exit 1) naming the variable. Needs `RESTACT_DATA_DIR` _or_ `RESTACT_DATABASE_URL` (the worker re-opens whichever durable backend the parent uses); without one the host refuses to start (exit 1). The [site checks](building-applications.md#site-checks) of an embedding application work under it: their hooks run in the server process, and a worker waits there for each verdict. Under process isolation discovery omits `targeted-invalidation`, because a worker's reads never reach the parent. Under process isolation on a filesystem store, `store/locks/stripe.key` in the data directory must be a 32-byte regular file owned by the server's user with an owner-only mode (no group or other bits); a bad one refuses boot (exit 1) and a worker without one fails every request. Fix the mode or owner, or delete the file while the server and all its workers are stopped. A worker starts from an empty environment, not the host's, and receives only: the store (`RESTACT_DATA_DIR`, or on PostgreSQL the URL, the libpq `PG*` variables and the `RESTACT_PG_*` settings); the logging settings (`RESTACT_LOG`, `RESTACT_LOG_FORMAT`, `RUST_LOG`, `RUST_BACKTRACE`, `TZ`) and a trace parent; the engine switches and limits it reads (such as `RESTACT_CONSISTENCY`, `RESTACT_MAX_BLOB_BYTES` and `RESTACT_GUEST_LOG_*`); `RESTACT_DEMO_NATIVE`; and the values the host resolves for it (quotas, WASI caps, delegation, the connector prefix and, when `RESTACT_PARENT_DUMPABLE` is on, a flag that keeps the worker dumpable too). Nothing else reaches it: credentials, authentication, OIDC, secrets-backend and egress settings stay in the host. |
| `RESTACT_WORKER_CONFINEMENT` | `required` under `RESTACT_ISOLATION=process`, `off` otherwise | Confines each isolation worker with Landlock and a seccomp filter on sockets, exec and new processes. Under `RESTACT_ISOLATION=process` it sets the mode for every worker and for the compile child the server spawns. With no isolation there is no worker, and the variable sets only the compile child's own Landlock domain (no file access, no TCP on ABI 4 and newer), which is best-effort unless the value is `off`; the `compile ceiling` boot line names it. A junk value refuses to start either way. `required` refuses to start when the kernel offers no Landlock, when the socket filter cannot be installed, and on every non-Linux host. `best-effort` confines as far as it can and warns about the rest: no Landlock means unconfined workers, a missing seccomp filter means Landlock without it (a worker can then start a process and run a program from memory). `off` skips all of it. Any other value refuses to start (exit 1) naming the variable. A confined worker keeps the store directory (`<data-dir>/store`); the `/usr/lib*` and `/lib*` trees, read only; the loader's library cache; its own `/proc/self`, read only (the `/proc/net` socket tables stay readable through it; no other process's `/proc/<pid>` is); `/dev/urandom`; and, on PostgreSQL, the files the connection names (its unix socket, TLS files and password file) and its port, with `~/.pgpass` only when no password is configured and `PGPASSFILE` is unset or empty (the worker is handed that path as `PGPASSFILE`, since it holds no `HOME`). No rule grants execute, so no program file can be run by path, and the filter refuses `execve`, `execveat`, `ptrace` and every new process (threads still start), so a worker cannot run a program from memory either. It is granted neither this binary (unless it is installed under a system library directory) nor the compile cache, which only the server reads and writes. The worker inherits `PGUSER` and `PGHOST` when the host has them; where neither the URL nor those variables name a user or host, it falls back to the passwd user name and the default socket directories, which a confined worker may not reach, so name the host and the user in the URL or in those variables. A filesystem worker can create no socket at all. A PostgreSQL worker can open TCP to the database port and UDP; the residuals are UDP to any address, the database port on any address, and all TCP below Landlock ABI 4. MPTCP, SCTP and io_uring are refused. Not confined: pathname unix sockets below ABI 9, signals and abstract unix sockets below ABI 6. On a non-Linux host nothing is confined, and a worker does not die with the server. Under `required` and `best-effort`, boot also refuses when a secret file (`RESTACT_SECRETS_TOKEN_FILE`, a `file:` `RESTACT_SECRETS_URL`, an explicit `RESTACT_COMPILE_CACHE_KEY_FILE`, the host identity key) or the compile cache directory (`RESTACT_COMPILE_CACHE_DIR`) overlaps a path a worker is granted (one lies beneath the other: the cache directory under a grant, or a grant such as the store or a TLS or password file inside it). The boot log's `worker confinement` line names the Landlock ABI, the enabled rights, what stays open and the socket filter. |
| `RESTACT_PARENT_DUMPABLE` | *(unset)* | Boolean switch (`1`/`true`/`on`/`yes` or `0`/`false`/`off`/`no`); any other value, an empty one included, refuses to start (exit 1) naming the variable, in either executor. On Linux under `RESTACT_ISOLATION=process` the serving process marks itself non-dumpable at boot, before any worker or compile child exists, so a worker that escapes its sandbox cannot read the parent's `/proc/<pid>/environ` (the signing key, the database URL) or its memory. Every worker also marks itself non-dumpable before it reads its request, so a sibling worker cannot open its descriptors 0 and 1 to read another caller's request or forge its reply; a short window between a worker's start and that call remains. Unset or false keeps both. `1` leaves the parent and its workers dumpable and logs a boot warning that names this variable. In-process hosts are unaffected, and other platforms ignore it. A non-dumpable process cannot be attached by gdb or perf, writes no core dump, and is invisible to `lsof`, `ss -p` and `fuser`: stop it by the pid you started or with `make kill` (see [Troubleshooting](operate/troubleshooting.md#address-already-in-use)). |
| `RESTACT_WORKER_TIMEOUT_MS` | `30000` | Kill deadline for a process-isolation worker. A worker that is writing a granted batch of object writes is killed later: up to 5 s past the request for the write, and never more than 10 s past this value. The worker itself stops running wasm a little earlier (5% of the value, between 100 ms and 1 s, never more than half of it), so a run cut off at its time limit is still metered and charged to its caller; once that moment has passed no further verb, composed call or hook starts. A cold component's wait for a compile slot is also measured from the time a call has left, so a higher value lets such a call wait longer (`RESTACT_COMPILE_CPU_SECONDS`). A worker killed after it wrote its whole response is metered from that response; one killed before that reports no usage, so hook compute from that run is lost and the caller is charged the verb's whole fuel limit plus the forfeits its trapped frames had already reported (a worker reports each as it happens, and the sum saturates). |
| `RESTACT_WORKER_PHASE_TIMING` | unset (off) | `1` or `true` makes the parent and each isolation worker log one `restact-phase` line per phase (spawn, request read, confinement, store open, engine init, registry restore, restore blob reads, component ask and open, invoke, invoke-time code-check reads, reply, exit wait, reap, settle), with the worker's pid, a unix-microsecond start and a microsecond duration. Each line is an `INFO` event on the `restact.phase` target: the default `RESTACT_LOG` prints it, a narrower filter needs `restact.phase=info`, and in the JSON log format the line is the event's `message`. It exists for `scripts/bench-isolation.sh` and adds a few microseconds and a line per phase to every isolated call, so leave it off in service. Stdout is never touched. Any other value is off. |
| `RESTACT_COMPILE_CACHE_DIR` | `$XDG_CACHE_HOME/restactd` (when that is an absolute path), else `$HOME/.cache/restactd` | Where compiled verb components are cached between runs. Under `RESTACT_ISOLATION=process` only the server reads and writes it: a worker asks the server for each component and gets the entry re-sealed under a key made at boot, so it holds neither the cache key nor the directory. Each entry is sealed with an HMAC and checked before it is loaded; an entry that fails the check is recompiled, never loaded. `off` (any letter case) disables the disk cache, and then a component not already in memory is compiled again each time it is loaded. The directory must be owned by the server's user and not group- or world-writable, or the cache is disabled with a warning. A root that is a symbolic link turns the cache off with a warning. With none of the directory variable, an absolute `XDG_CACHE_HOME` and `HOME` set, the cache is off and the host logs a boot warning. With `RESTACT_ISOLATION=process` the cache cannot be off, because the server serves every component a worker asks for from the cache, compiling it on a miss: `off`, or no usable root, refuses boot. Boot also refuses a directory under the data directory's store, under any other path a worker may read, or holding one (the store, a TLS or password file), since a worker could then read the key or the entries (skipped when `RESTACT_WORKER_CONFINEMENT=off`). The directory must support `flock`, so use a local filesystem, shared only by hosts on one machine. Each engine configuration's directory holds a small `bound` file and an `inflight` directory. If the lock cannot be taken (some network and FUSE mounts), an in-process host warns at boot and uses the cache read-only: nothing new is cached, so each new verb compiles on every load from disk. Under `RESTACT_ISOLATION=process` such a root (unwritable, or without working `flock`) refuses boot, because the host's compile slot files live in it; a `bound` or `inflight` entry the server's user does not own still only makes the cache read-only. wasmtime's own `~/.cache/wasmtime` and `~/.config/wasmtime/config.toml` are not used. |
| `RESTACT_COMPILE_CACHE_KEY_FILE` | `<cache dir>/key` (generated, mode 0600) | The HMAC key for cache entries: a file of 32 to 4096 bytes, used as-is. Point it at a read-only secret on a different filesystem from the cache, so that someone who can write the cache cannot forge entries. A set but missing, unreadable or wrongly sized file refuses boot. |
| `RESTACT_COMPILE_CACHE_MAX_BYTES` | `2147483648` (2 GiB) | Size cap for the running engine's cache entries, kept while the host runs. Before a write would pass it, the least recently used entries are deleted, down to three quarters of the cap. An entry counts as used when it is loaded from the cache, when the host hands a worker the copy it keeps in memory or when a call uses the component already loaded, recorded in the entry's modification time to within 10 seconds. Writes in progress may hold at most a quarter of the cap together; a write past that is not cached. The runners' entries (the registered ones, and any a stored verb runs on) count toward the cap and are never deleted; if they alone exceed it, the host warns and caches nothing else. An entry that cannot be cached is skipped and the call still runs. Each entry counts as its size rounded up to 4 KiB, and as at least 1/16,384 of the cap, so the directory holds at most 16,384 entries; the byte figure in the boot line is this counted total, which can be well above the disk used. Every host using the directory keeps the bound through a lock file in it, so hosts that share a directory should run the same version and set the same value. At boot, the directories of other engine configurations whose newest entry is over 30 days old are removed. A value that is not a number falls back to the default, with a boot warning. |
| `RESTACT_LOADED_COMPONENTS_MAX_BYTES` | `536870912` (512 MiB) | Bound on the compiled components the host keeps loaded in memory, counted per component as its compiled image plus the structures the engine builds when it loads it (always a multiple of 64 KiB). Past the bound components are dropped by fair share between callers, oldest first, and reload from the compile cache on their next call. A component is also dropped when the last route that runs it is deleted or replaced. The registered script runners (JavaScript, Python) are pinned: never dropped for space and not counted. The boot line `loaded components: up to N bytes per process; runners pinned: M bytes` prints the bound in force. Under `RESTACT_ISOLATION=process` each worker is handed the host's bound in its request and never reads the variable, and the host keeps loaded only the pinned runners and the lifecycle hooks (with their callees) that data-plane writes fire; a deploy keeps nothing loaded there. A whole number of bytes of at least 134217728 (128 MiB, twice the largest compiled component the host accepts); set but empty, `0`, a sign, a fraction, text or below that floor is a fatal boot refusal naming the variable (exit 1). |
| `RESTACT_COMPILE_MAX_MEMORY_MB` | `1024` | Memory ceiling, in MiB, for one component compile; not enforced on macOS. A compile runs in a child process whose data segment is limited to this; a compile that needs more is refused `400 invalid-component` naming the limit. An integer from 128 to 65536; set but empty, out of range or not an integer is a fatal boot refusal (exit 1). |
| `RESTACT_COMPILE_CPU_SECONDS` | `30` | CPU-time limit, in seconds, for one component compile (the compile child's `RLIMIT_CPU`). A compile that runs past it is refused `400 invalid-component` naming the limit. The host also stops the child at a wall-clock limit of `2 * RESTACT_COMPILE_CPU_SECONDS + 1` seconds (61 s at the default). The trusted JavaScript and Python runners compile under both limits at boot: a runner that runs past either leaves its tier off (on a source build with no runner pin, a stored runner keeps serving), and the boot line names this variable. In one measurement on one machine, a release build's Python runner compile used about 8 to 9 s of CPU and took about 31 to 38 s of wall time with a quarter of a CPU, against the 30 s CPU limit and the 61 s wall-clock limit; that is not a guarantee, and a host with less CPU than that should raise the variable. It also sets how long a compile waits for a slot. A deploy waits only until its deadline less this limit. A stored component's first use, or a reload, waits that long or for half of the time it has left, whichever is longer, so a deadline shorter than the limit still waits. A first use or a reload never waits longer than the wall-clock limit, and with no deadline waits for this limit. An integer from 1 to 600; a bad value is a fatal boot refusal (exit 1). |
| `RESTACT_COMPILE_CONCURRENCY` | `1` | How many compile children run at once. Deploys queue for a slot per principal: a caller with more than eight compiles waiting is refused `429`, and a deploy that gets no slot in time is answered `503` with `Retry-After`. A stored component's first use goes ahead of queued deploys and waits for a slot by the rule under `RESTACT_COMPILE_CPU_SECONDS`; at most 64 first uses wait, not counting calls that share another call's compile, and the next is answered `503` at once. Raise this when calls to stored components answer that `503` and the host has the memory. Each slot adds up to `RESTACT_COMPILE_MAX_MEMORY_MB` to the host's worst-case memory. Under `RESTACT_ISOLATION=process` the pool is the host's alone: a worker never compiles, and when it asks for a component whose cache entry is gone the host compiles it in a slot. The pool is per host: two hosts that share a cache directory do not share slots, so size each host's memory for its own pool. An integer from 1 to 64; a bad value is a fatal boot refusal (exit 1). |
| `RESTACT_COMPILE_ALLOW_UNENFORCED` | *(off)* | Boot even though the boot probe finds the compile memory ceiling not enforced or the child unable to commit memory, with a loud warning that one compile can then use all of the host's memory. It never covers a fingerprint mismatch, a probe child that gives no answer or a broken probe (an allocation the probe made did not grow the child's memory, its second thread never started, or the child could not read its own memory use). Accepts `1`/`true`/`on`/`yes` and `0`/`false`/`off`/`no` (trimmed, case-insensitive); anything else, an empty value included, is a fatal boot refusal naming the variable. |

### Quotas & rate limiting

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_QUOTA_FUEL` | *(unset)* | Per-tenant cumulative **compute** (fuel) cap. Enforced on **both** backends — fuel is debited under process isolation too. A verb that returns, even an error of its own, is charged what it burned. One stopped by a trap or by its wall leaves the fuel it burned unknown, so it is charged what was measured plus a ceiling of 120 fuel per nanosecond (120 billion per second) of its own run time, never more than its grant: a trap in its first millisecond costs at most about 120 million fuel. A callee's run time counts for the callee, not for its caller. At the default 2 s wall the ceiling is 240 billion, past the 100 billion per-verb fuel ceiling, so in practice a wall stop is charged its whole grant, and the cap mainly bounds instant and early traps. Every deploy-time validation is charged to the caller, whatever the outcome: a deploy, a code replace, a rollback, or a policy write that re-validates the stored code is debited the flat deploy cost, or the fuel the validation consumed when that is more, whether it succeeds or is refused (bad component, source that does not compile, a validation timeout, a failed precondition or a write refusal decided after the upload was checked). A request refused before any validation runs costs nothing: no credential (`401`), over quota (`429`), a malformed request or precondition header (`400`), an unsupported language (`415`), a bad verb name, accessor kind or call graph, a source over the size cap, a body over the module limit (`413`). A refusal decided after the upload was validated (`403` on a verb the caller may not write, `412` on a failed precondition) is charged. While webhook verification is on, each owner's webhook account is also capped, at `65536` calls and `13107200000000` fuel per window (65536 default grants) for any dimension left unset, over `RESTACT_QUOTA_WINDOW_SECS` or else `86400` s. Setting this variable or `RESTACT_QUOTA_CALLS` applies it to principals and webhook accounts alike, so raising the account's cap means setting it high for principals too. A `429` for a delivery names the owner's webhook account, and the boot line names the default. The fuel default is not a count of calls at one grant each: a call whose composed children trap can be charged more than one grant, by at most the ceiling above times its wall. See [what a delivery costs](guides/webhooks.md#what-a-delivery-costs). |
| `RESTACT_QUOTA_CALLS` | *(unset)* | Per-tenant cumulative invocation cap. While webhook verification is on, an owner's webhook account takes `65536` calls per window when this is unset; see `RESTACT_QUOTA_FUEL` and [what a delivery costs](guides/webhooks.md#what-a-delivery-costs). |
| `RESTACT_QUOTA_WINDOW_SECS` | *(unset)* | Accounting **window** for the fuel/calls quotas: a tenant's tally expires this many seconds after its window opened, turning the lifetime circuit breaker into a per-window budget. `86400` gives each tenant a **rolling daily budget measured from its first debit** (each tenant rolls over independently — not a global midnight reset), and a full-budget burst at a window boundary can briefly reach ~2× the cap (the soft-cap overshoot semantics). Unset/`0` → lifetime cumulative (a tripped tenant stays tripped until a restart or admin reset). The reset is **lazy** (an expired tally reads as zero; the next debit restarts the window) — no sweeper. On PostgreSQL the rollover is judged by the **DB clock**, so all nodes agree. **Storage is not windowed** — stored bytes are a level, not a rate. The webhook account's default window is `86400` s when this is unset (see `RESTACT_QUOTA_FUEL`). A windowed 429 carries an honest `Retry-After` (the tenant's actual remaining window) and a `detail` naming the tripped dimension; startup echoes the resolved posture and **warns if the value doesn't parse** (whole seconds only — `1h` is not accepted) instead of silently falling back to lifetime. |
| `RESTACT_QUOTA_STORAGE_BYTES` | *(unset)* | Bytes of binary object values one **owner** may hold, counted cluster-wide and durably (per row, from the host-written `$blob-size`), not a per-window meter. A `PUT` that would leave the owner over the cap gets `429` `quota` naming storage, with no `Retry-After`. An overwrite, a delete and a blob reclaim give the bytes back, so a write that keeps or lowers the owner's bytes is never refused. Every row that references a blob is charged in full, so identical content stored twice counts twice. JSON values are not counted. `0` is a real cap (no binary values at all); `off` or an empty value means unset. A value that is not a non-negative integer, `off` or empty refuses to start and names the variable. A verb's writes are checked at the call, and the verb sees the guest error code `quota`. A lifecycle hook's write also counts the bytes that the call which fired it has staged for the same owner and not yet stored. Under `RESTACT_ISOLATION=process` the parent resolves the value once and hands it to every worker; a worker started without it refuses to start. Storage takes no webhook default: a webhook account is capped on storage only when this is set. `RESTACT_MAX_BLOB_BYTES` separately bounds a single blob. The tally lives beside the object count: in `object-counts.json` on the filesystem (rebuilt at start if missing or in an old format) and in the `bytes` column of `object_counts` on PostgreSQL. |
| `RESTACT_QUOTA_OBJECTS` | *(unset)* | Per-owner cap on stored objects. Unset, empty or `off` means no cap; a whole number is the cap, and `0` is a cap of zero. Any other value refuses boot, naming the variable. Isolation workers receive it from the parent. It counts the objects each owner (`$owner`) holds, across the whole cluster on PostgreSQL; a filesystem host rebuilds the counts at every boot, so a restore that leaves a stale counts file is corrected on the next start. A creation over the cap answers `429` with code `quota` and no `Retry-After`, because the count frees only when the owner deletes. A verb's creation also counts the objects its call is about to create for the same owner, those of the verbs that composed it and of the calls whose write fired the lifecycle hook it runs in included, and is refused `quota` at the call. Updates and deletes are never refused, and an owner change (reown) moves the count and is never refused. With no authentication configured every caller is anonymous and shares one count, so the cap is deployment-wide and one caller can use it up for everyone; per-user caps need authentication. The boot summary ends its quota line with `objects=off` or the cap. |
| `RESTACT_QUOTA_VERBS` | *(unset)* | Per-owner cap on deployed verbs. Unset, empty or `off` means no cap; a whole number is the cap, and `0` is a cap of zero. Any other value refuses boot, naming the variable. It counts the stored deployment records each owner holds, wasm and script verbs together. A write that would create a new record for an owner already at the cap answers `429` with code `quota` and no `Retry-After`, because the count frees only when the owner deletes a verb, and stores nothing. That covers `POST /act/modules` for a route with no stored record (including one that shadows a native verb registered with `Shadow::Allow`, a fresh verb owned by its uploader) and a `PUT :verb/code` where the verb is only inherited, which creates a record owned by the caller, so the caller's count decides. A policy write creates nothing. A replace, a rollback, a policy or props write on an existing record, and a delete are never refused. Seeded verbs (`RESTACT_SEED_DIRS`) and native verbs are never refused either, but seeded verbs are owned by `anonymous` and count toward that owner's total. The cap is soft: the count is read at the write rather than reserved, so one owner's concurrent creates can overshoot it by about their own number. Each creating write reads every deployment record, so the cost grows with the number of deployed verbs. A count that cannot be read answers `503` `unavailable`, not `quota`. Isolation workers need nothing, since deploys run in the parent. With no authentication configured every caller is anonymous and shares one count, seeded verbs included. |
| `RESTACT_REQUEST_TIMEOUT_MS` | `60000` | Outer HTTP request timeout (`504` on elapse). `0` disables both this timeout and the body deadline below. On PostgreSQL it also sets how long a pending `Idempotency-Key` reads as still running (the default stands in for `0`). `POST /admin/checkpoint` is exempt too, so a long copy answers with its snapshot instead of a `504`, and so is `POST /admin/reset`, which waits at most one compile backstop for a compile slot and then reseeds; its request body keeps the body deadline. The SSE subscribe path (a bare-object `GET` with `Accept: text/event-stream`) is exempt and is bounded instead by `RESTACT_SSE_MAX_SECS`; it is exempt only while eventing is on (with `RESTACT_DISABLE_EVENTS` set it is an ordinary request). The exemption is scoped to the real subscribe path, so a verb invocation that spoofs the `Accept` header cannot bypass the deadline. The same value is also a hard deadline on the whole request-BODY transfer on every route, the SSE subscribe shape included (`408` `timeout` problem when it elapses mid-body), so a client that declares a large `Content-Length` and trickles bytes cannot hold a `RESTACT_MAX_INFLIGHT` permit past it. With `0`, a client that stalls mid-body keeps its share of `RESTACT_MAX_INFLIGHT_BODY_BYTES` until it disconnects, and a request whose response does not fit `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` waits without a bound (the boot log warns). A stopping host waits up to this long plus 5 seconds (65 seconds by default; the default stands in for `0`) for requests in progress and for the asynchronous operations it answered with `202`, then closes the connections still open. Give the supervisor a longer grace period than that: `docker stop` kills after 10 seconds and Kubernetes after 30 unless told otherwise. See [Stop a host](operate/docker.md#stop-a-host). A value that is not a whole number refuses to start. |
| `RESTACT_MAX_INFLIGHT` | `256` | Global in-flight request cap. `0` disables; the request count is then unbounded, but buffered body bytes stay bounded by `RESTACT_MAX_INFLIGHT_BODY_BYTES`, and held response bytes by `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`; an unsafe request waiting for response room is then bounded only by the request deadline. A value that is not a whole number, or is above `2305843009213693951`, refuses to start. Under authentication, anonymous requests may hold only `RESTACT_MAX_INFLIGHT_ANONYMOUS` of the permits. Requests waiting for a permit are queued, and the queue is bounded by `RESTACT_MAX_CONNECTIONS`: at most that many connections, minus the requests in handlers, can wait. |
| `RESTACT_MAX_INFLIGHT_ANONYMOUS` | half of `RESTACT_MAX_INFLIGHT`, at least `1` | The part of the request cap that requests without a verified identity may hold, counted from the moment the request arrives until its response head; a caller with a verified identity is never counted against it, except a sub-token, which counts as anonymous. It applies only when authentication is configured and `RESTACT_MAX_INFLIGHT` is not `0`. An anonymous request takes a slot without waiting; when none is free it is refused at once `429` `quota` with `Retry-After: 1`, takes no permit and does nothing. Authenticated requests are not refused by it, and keep at least the other half of the permits. A request whose credential does not verify, a bad bearer token included, counts as anonymous and can get this `429` before its `401`. `/healthz` and `/readyz` take neither a slot nor a permit, and with CORS configured a preflight with a permitted `Host` takes neither. `0` or `off` removes the share; a whole number sets it; anything else refuses to start, even when the share would be inactive. Webhook deliveries are anonymous until their signature verifies, so they count against it. The boot log's `restact.boot` line shows the effective value.
| `RESTACT_MAX_CONNECTIONS` | `1024` | Cap on open connections to the main listener: every connection counts, whether it is idle, streaming events, queued behind `RESTACT_MAX_INFLIGHT` or running a request. A connection over the cap is reset at once, before any byte is read or written, so a client sees a connection error rather than a status and a proxy retries another upstream. The first refusal logs a warning on `restact.connections`, then at most one line every 10 seconds. `off` or `0` removes the cap (the boot log warns). On unix the host raises the soft open-file limit to the cap plus a margin for its own files, up to the hard limit, and logs it; when the hard limit is too low the cap is clamped to fit and boot warns, naming the hard limit to raise (`LimitNOFILE=`, `docker run --ulimit nofile=`). A cap below `RESTACT_MAX_INFLIGHT` plus `RESTACT_MAX_SSE_STREAMS` also warns. Size it at least as large as those two plus the idle connections a proxy keeps open. A value that is not a whole number refuses to start. Per node, whatever the store. |
| `RESTACT_MAX_CONNECTIONS_PER_SOURCE` | unset (off) | The most open connections one source may hold on the main listener, so one client cannot take the whole of `RESTACT_MAX_CONNECTIONS`; set it well below that cap, since a share equal to the cap limits nothing. A source is an IPv4 address, an IPv4-mapped IPv6 address counted as that IPv4 address, or an IPv6 `/64`. The share is checked at accept, before the global cap, so a source over it never holds a slot the others could use: the connection is reset at once, like one over the global cap, and counted. The first refusal logs a warning on `restact.connections` naming the variable, then at most one line every 10 seconds; it never names the address. `off`, `0` or unset leaves it off. A whole number from 1 up to `RESTACT_MAX_CONNECTIONS` (any whole number when that cap is `off`) turns it on; anything else, or a value above the global cap, refuses to start. Use it on a host that clients reach directly. Behind a proxy every connection has the proxy's address, so leave it off and limit connections per client at the proxy. Clients behind one NAT share one source, and a client holding many IPv6 `/64`s, or many hosts together, can still fill the global cap. The probe listener is not affected. Per node, whatever the store. |
| `RESTACT_HEADER_READ_TIMEOUT_MS` | `75000` | How long a connection may take to send a request head, counted from when the host starts waiting for one: on a new connection, and again after each response. The same timer closes an idle keep-alive connection, so set it above the idle timeout of anything that pools connections in front of the host (an AWS load balancer and nginx upstreams keep 60 seconds; Google Cloud's keeps 600). The `restact` CLI and the `restact mcp` bridge keep idle connections 50 seconds, so a value at or below about 60 seconds brings back the race where a client reuses a connection as the host closes it. Trickled bytes do not extend it. It does not run while a body is read, a handler runs or a response streams, so event streams and `/mcp` are unaffected. The connection is closed without a response. `off` or `0` removes it (the boot log warns). A whole number of milliseconds from `1000` to `86400000`; anything else refuses to start. |
| `RESTACT_SEND_TIMEOUT_MS` | `60000` | How long a response write may make no progress before the connection is reset: a client that stopped reading. A slow handler or a long stream to a client that keeps reading never trips it. A client that reads a little each period is not cut. `off` or `0` removes it (the boot log warns). Same range and refusals as `RESTACT_HEADER_READ_TIMEOUT_MS`. |
| `RESTACT_SEND_BUFFER_BYTES` | `65536` (64 KiB) | The `SO_SNDBUF` the host sets on every accepted socket (the main listener and the probe listener), so the kernel's send queue for a client that has stopped reading is bounded: Linux doubles the value, so a connection holds about 128 KiB, and about 129 MiB for the 1024 connections plus the probe listener's 8. It is set on each socket, and a connection whose call fails is reset. Boot sets and reads it back on a test socket, logs the kernel's value, warns naming `net.core.wmem_max` when the kernel reports less than the request should give (twice it on Linux), and refuses to start when the call fails. A fixed buffer turns autotuning off for the connection, which caps a client's throughput at about the queued payload per round trip (about 9 MiB/s at 10 ms, 0.9 MiB/s at 100 ms): behind a proxy on the same host or network the cost vanishes, and a client far from a directly exposed node reads large bodies more slowly. It also means a reader must take about 43 KiB per `RESTACT_SEND_TIMEOUT_MS` to keep its connection. `off` or `0` skips the call, leaves the kernel to autotune (up to `net.ipv4.tcp_wmem`, 4 MiB by default) and warns. A whole number of bytes from `4096` to `1073741824`; anything else refuses to start. |
| `RESTACT_PROBE_BIND` | unset (off); the image sets `127.0.0.1:8081` | A second listener for `/healthz` and `/readyz` only, on a literal loopback IP and a nonzero port (`127.0.0.1:8081`, `[::1]:8081`). It has its own 8 connections and 5 s deadlines, outside `RESTACT_MAX_CONNECTIONS` and `RESTACT_MAX_INFLIGHT`, so a flood on the main port cannot fail the health check. `restactd healthcheck` probes it when set. `off` (or unset) disables it. A non-loopback address, a host name, port 0, junk, or the port of `RESTACT_BIND` refuses boot, and so does a bind failure. |
| `RESTACT_MAX_INFLIGHT_BODY_BYTES` | `268435456` (256 MiB) | Per-node budget for buffered request bodies. Each body's bytes are charged as they arrive and returned when the response head is ready; an asynchronous operation's input stays charged until the operation ends. A body that does not fit is refused `503` `unavailable` with `Retry-After: 1` and nothing is done, so a client retries (an anonymous caller under authentication is held to `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` first, below); a `POST /mcp` body is also charged an estimate of its parsed size (see `RESTACT_MCP`), and one whose estimate is larger than the budget (or than the anonymous share, for a caller held to it) is refused `413`, so a small budget limits `/mcp` request size; a declared `Content-Length` that cannot fit is refused before the body is read. Bodiless requests, and streams after their response head, hold nothing. The value must be at least `12582912`, the largest request body the host accepts. `off` or `0` removes the budget (the boot log warns). Anything else refuses to start. Held in memory per node, whatever the store. |
| `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` | half of `RESTACT_MAX_INFLIGHT_BODY_BYTES`, at least `12582912` | The part of the body budget that requests without a verified identity may hold, counted from their first byte until the response head; a caller with a verified identity is never counted against it, except a sub-token, which counts as anonymous. It applies only when authentication is configured, since on an open host everyone is anonymous. A body that does not fit the share is refused `429` `quota` with `Retry-After: 1` and nothing is done; one the share has room for but the node budget does not is still `503`. A request whose credential does not verify, including a bad bearer token, counts as anonymous; with room in the share the handler still answers it `401`. `0` or `off` disables the share; the value must otherwise be a whole number of bytes of at least `12582912`, and anything else refuses to start, even when the budget is `off`. |
| `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` | `268435456` (256 MiB) | Per-node budget for response bodies the node holds while a client reads. A body over 64 KiB is charged whole when its head is ready and returned when the connection has written its last byte, so a slow or abandoned reader holds its share until it reads or disconnects. A `GET` or `OPTIONS` whose body does not fit is refused `503` `unavailable` with `Retry-After: 1`; any other method waits for room, inside `RESTACT_MAX_INFLIGHT` and the request deadline, because its effect has already happened (a wait past the deadline is a `504`). A `HEAD`, a `304`, a body of 64 KiB or less and every refusal are never charged. An event-stream replay is charged when the subscribe starts and refused `503` when it does not fit; live frames are not charged. A response larger than the whole budget runs alone. The value must be at least `12582912`, the largest value a client can store in one request. `off` or `0` removes the budget (the boot log warns). Anything else refuses to start. Held in memory per node, whatever the store; the node's total is this value plus `RESTACT_MAX_INFLIGHT_BODY_BYTES` plus the connection buffers. |
| `RESTACT_MAX_BLOCKING_READS` | `64` | Per-node limit on store reads running at once on the blocking pool, for the surfaces that read the store without holding a wasm permit: the `GET`/`HEAD /act` listing, `?meta`, `GET`/`HEAD` on `/act/<obj>:<verb>/<property>`, a `PUT …/props` that may open a closed rule, `/.well-known/restact`, `/openapi.json`, an event subscribe, a webhook delivery's reads before its signature is checked, the schedule and subscription list and item reads, a schedule or subscription create's execute and topic checks, a poll, listing or cancel of a failed asynchronous operation whose reader may be shown `restact_failure`, and the `/mcp` facet's `list_objects` and `list_verbs`. A read waits up to 1 s for a permit, then is refused `503` `unavailable` with `Retry-After: 1`. A permit stays with its read even when the request is dropped, so a client that disconnects cannot start reads faster than they finish. A subscribe holds its permit only through its gate, snapshot, replay-floor and (with `?scope=subtree`) subtree head reads, not for the life of the stream. Each of an open stream's per-event read gates (object topic and `?scope=subtree`) takes a permit of its own and runs on the blocking pool; a stream is never refused mid-body, so it waits for the permit, falls behind, and gets a `gap` frame it repairs with `Last-Event-ID` when the node stays saturated. An event that needs no store read (a host topic, an `onDelete`) takes none, unless a [site check](building-applications.md#site-checks) judges it. An event that a site check judges keeps its permit until the check ends, and such events hold at most half of the permits, at least one, so slow checks leave the rest for the other reads. A host-topic (`@host/...`) subscribe takes one after its authentication check. A webhook delivery takes one permit for its execute check and the read of its secret's record, anonymous share included (a sender is anonymous until its signature verifies), and is refused `503` (or `429` for a full share) before either read when none frees; that refusal writes no `webhook-audit:` line. A subscription delivery takes one permit for its read gates and waits for it like a stream's per-event gate; a schedule or subscription firing takes none. A data-plane `GET` of one object and the facet's `get_object` keep their wasm permit instead. A whole number of reads; `off` or any number of zeros removes the limit (the boot log warns). Anything else refuses to start. Held in memory per node, whatever the store. |
| `RESTACT_MAX_BLOCKING_READS_ANONYMOUS` | half of `RESTACT_MAX_BLOCKING_READS`, at least `1` | The part of the read limit that anonymous callers may hold; a webhook delivery counts against it too, since its sender is anonymous until the signature verifies. It applies only when authentication is configured, since on an open host everyone is anonymous. Events that a site check judges hold at most half of this share for anonymous subscribers, at least one. A read that finds the share full is refused `429` `quota` with `Retry-After: 1` at once, without waiting. A whole number of reads; `off` or any number of zeros removes the share, and it is off whenever `RESTACT_MAX_BLOCKING_READS` is `off`. Anything else refuses to start, even when the limit is `off`. |
| Claim limiter | n/a (no variable) | A separate bound from the blocking-read limit: it covers the store calls that claim an `Idempotency-Key` (a keyed action, a keyed HTTP-verb call), every `respond-async` start whether or not it carries a key (its quota check and operation create), and a verified webhook delivery's replay identity, plus the releases made outside a run, so none of them runs on a runtime worker. Its size is `RESTACT_PG_POOL_SIZE` on PostgreSQL and `16` on the other stores. A request waits up to 1 s in total for its caller's slot and then a permit for each store step it starts, and is refused `503` `unavailable` with `Retry-After: 1` if the permit does not come. One caller may start at most a quarter of the size at once (at least 1); a request past that waits up to the same 1 s for the caller's own earlier ones, then is refused `429` `quota` with `Retry-After: 1`. A verified webhook delivery counts against its owner's webhook account instead. A release is never refused, and a permit stays with its call when the request is dropped. A test that fires many keyed calls or `respond-async` starts at once, most of them from one caller, sees the `429` past a quarter of the size. Held in memory per node, whatever the store. |
| `RESTACT_MAX_WASM_INFLIGHT` | `256` | Global cap on concurrently-EXECUTING wasm invocations, held until the wasm finishes (independent of the HTTP request). `0` disables, and then `POST /admin/reset` refuses with `503` because it cannot quiesce running verbs; a cap above `4294967295` does the same. A value that is not a whole number, or is above `2305843009213693951`, refuses to start. Schedule and subscription firings use at most 4 of these permits at once, and never more than half of them. The server also sizes its instance pool from it at start: room for this many calls (at least 256, at most 1024) that each compose to the depth limit of 8. That is about 8 TiB of address space at the default and 32 TiB at 1024 or `0`, reserved and not resident. The room is counted for ordinary verbs, with one memory and two tables each. One account can hold at most a quarter of it, and anonymous callers together half when authentication is configured, or as much as their own call caps need if those are set higher; a call past that gets `429` `quota`. If the room runs out all the same, calls get `503` `unavailable`. Both carry `Retry-After: 1`. A per-principal or anonymous cap that is off leaves those callers uncounted here too. Under `RESTACT_ISOLATION=process` a called verb runs in a worker, which has no such room and counts nothing. |
| `RESTACT_MAX_VERB_FUEL` | `100000000000` | Server **ceiling** an uploader-requested per-verb `?fuel=` is clamped to, so a malicious upload can't self-grant unbounded compute. High by default — the wall-clock ceiling is the real CPU-time bound. The JS runner's built-in loop bound sits above this default, so the ceiling stays authoritative; raise the variable far past its default and the runner's bound can fire first, with the same `cpu-budget`/`429`. |
| `RESTACT_MAX_VERB_MEMORY_MB` | `512` | Server ceiling each uploader-requested per-verb `?mem_mb=` is clamped to (a verb's `mem_mb` bounds the total across all its linear memories); an overflowing `mem_mb` is rejected `400`. Also sets how much of its slot in the instance pool a memory may use, so every grant the clamp approves is one the pool can back. A slot reserves 4 GiB of address space, not memory, whatever this value is; a ceiling above `4096` does not fit the pool, and the server falls back to the on-demand allocator with a startup warning. So does a server under an address-space limit (`ulimit -v`), or one with strict overcommit (`vm.overcommit_memory=2`) and less than about 5.4 GB left of its commit limit at the defaults (3.3 GB for the pool's tables and 2.1 GB for its stacks). Every limit on a verb holds on either allocator. An isolation worker always uses the on-demand one. A verb stored under a higher ceiling is held to the current one. |
| `RESTACT_MAX_VERB_WALL_MS` | `30000` | Server ceiling each uploader-requested per-verb `?wall_ms=` is clamped to — the real CPU-time bound; the root verb's clamped limit bounds its whole call tree. Time a verb spends sleeping or waiting on a WASI clock counts against this limit. The limit starts when the root verb begins to run, after its compile and snapshot load, so it does not count those; under `RESTACT_ISOLATION=process` that point is inside the worker, so worker start-up is not counted either, nor is the load of the filesystem store's object index. The parent kills a worker that runs past `RESTACT_WORKER_TIMEOUT_MS`, counted from when the worker has its request. A stopping host starts no waiting asynchronous operation later than this long before the end of its wait, so a value of 65 seconds or more, with the default `RESTACT_REQUEST_TIMEOUT_MS`, means none starts after the signal. See [Stop a host](operate/docker.md#stop-a-host). |
| `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` | a quarter of `RESTACT_MAX_WASM_INFLIGHT`, at least 1 (`64`; computed from 256 when that cap is `0`) | Concurrent wasm invocations one authenticated principal may hold on this node (on a host without PostgreSQL, one principal's in-flight `Idempotency-Key` requests are also capped at 256, a quarter of the idempotency table; that cap binds only when this one is above 256 or off). Over it, a request is refused at once with `429` `quota` and `Retry-After: 1`. Covers invocations, asynchronous starts, data-plane object reads and writes (`GET`, `HEAD`, `PUT`, `DELETE` of `/act/<obj>`) and the `/mcp` facet's `get_object`, source validation, module upload, and embedder routes' `invoke` and object writes; compose children, schedule firings and subscription deliveries take no slot. `0` or `off` disables; any other non-number refuses to start. |
| `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS` | half of `RESTACT_MAX_WASM_INFLIGHT`, at least 1 (`128`; computed from 256 when that cap is `0`) | The same cap, over the same operations, for all anonymous callers together, applied only when authentication is configured (an open host does not cap them). `0` or `off` disables; any other non-number refuses to start. |
| `RESTACT_VERB_HTTP_HANDLERS` | `on` | Offers `verb-http-handler`: a verb deployed with `http=true` reads the request through the `request` interface and shapes its whole response (status, headers, `Location`, content type) through `response`. Boolean: `1`/`on`/`true`/`yes` or `0`/`off`/`false`/`no`; anything else refuses to start. Off, the host is as it was without the feature: discovery omits the token, `service.httpVerbs` and the two tokens offered with it (`verb-http-query`, `verb-relative-location`), a deployment parameter the token covers is `400` (`request_query` too, though the core refusal of an undeclared query name on a verb call or an object path stays on), a component importing `request` or `response` is `403` `disallowed-import`, and a stored HTTP verb answers `501` `unsupported-feature` naming the token without running. `RESTACT_VERB_HTTP_REQUEST_HEADERS`, `RESTACT_VERB_HTTP_REDIRECT_ORIGINS` and an explicit `RESTACT_WEBHOOK_VERIFICATION` have no effect while it is off; a set value logs `warning: <variable> has no effect while RESTACT_VERB_HTTP_HANDLERS is off`. |
| `RESTACT_VERB_HTTP_REQUEST_HEADERS` | none (the 14 default names) | Request header fields an HTTP verb may declare in `request_headers`, beyond the defaults: `accept`, `accept-language`, `content-type`, `x-hub-signature-256`, `x-github-event`, `x-github-delivery`, `x-github-hook-id`, `stripe-signature`, `x-slack-signature`, `x-slack-request-timestamp`, `x-slack-retry-num`, `webhook-id`, `webhook-timestamp` and `webhook-signature`. The variable only adds; it cannot remove a default. A comma-separated list of exact field names (no pattern, no empty name), matched case-insensitively. A name no deployment may read (credentials, proxy assertions and connection fields) refuses to start, and so does a malformed list, whatever the handlers switch says. A default name that a configured identity header takes (`RESTACT_TRUSTED_IDENTITY_HEADER`, `RESTACT_TRUSTED_ROLES_HEADER`, `RESTACT_TRUSTED_GROUPS_HEADER`, `RESTACT_TRUSTED_SCOPES_HEADER`, `RESTACT_OIDC_JWT_HEADER`) leaves the ceiling at boot with a `warning:` line naming the variable: a deployment that declares it is refused, and a stored verb that declares it answers `501`. Listed in discovery as `service.httpVerbs.requestHeaders`. |
| `RESTACT_VERB_HTTP_REDIRECT_ORIGINS` | none | The `https` origins a verb deployed with `redirects=listed-origins` may send in an absolute `Location`. A comma-separated list of origins (scheme and host, optional port, no path, query, credentials or `*`); anything else refuses to start. Empty or unset, no origin is listed and `listed-origins` allows none. |
| `RESTACT_WEBHOOK_VERIFICATION` | `on` | Boolean switch for webhook verification ([guide](guides/webhooks.md)): a verb deployed with `verify` answers only deliveries whose signature checks out, and discovery advertises `webhook-verification` and lists `service.httpVerbs.webhookSchemes`. It takes effect only with `RESTACT_VERB_HTTP_HANDLERS` on and `RESTACT_SECRETS_URL` set (or an embedding program's [own lookup](building-applications.md#secrets-from-your-own-store)), and then needs a durable store (`RESTACT_DATA_DIR` or PostgreSQL) so accepted deliveries stay replays across a restart. On the in-memory store, with the variable unset the host boots without the `webhook-verification` token and logs `warning: webhook verification needs a durable store, so it is not offered: ...`; set to `on` it refuses to start, naming `RESTACT_WEBHOOK_VERIFICATION=off` and the durable stores. `0`/`false`/`off`/`no` turn it off; any other non-boolean value refuses to start. |
| `RESTACT_WEBHOOK_MAX_BODY_BYTES` | `12582912` (12 MiB) | Most bytes of verified content a webhook delivery may carry. It bounds the content the signature covers, not the memory buffered while the body arrives, which `RESTACT_MAX_INFLIGHT_BODY_BYTES` bounds. A delivery over it is `413`; see [Receive signed webhooks](guides/webhooks.md#what-a-sender-sees). A whole number from `1` to `12582912`, so it can only be lowered; anything else refuses to start. Same inert warning as `RESTACT_WEBHOOK_MAX_REPLAY_IDS`. |
| `RESTACT_WEBHOOK_MAX_REPLAY_IDS` | `262144` | Most delivery identities the webhook replay guard holds at once on this host (one set per store: the data directory, or the database cluster-wide). An identity counts from its claim until its retention ends, and no unexpired identity is ever evicted: over the cap a new delivery is refused. On PostgreSQL the check uses counts up to 10 seconds old plus this node's own claims, so a cluster can briefly pass the cap. Must be a whole number of at least 1, else the host refuses to start. The value is always validated; while webhook verification is off it logs `warning: RESTACT_WEBHOOK_MAX_REPLAY_IDS has no effect while webhook verification is off`. |
| `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` | a quarter of `RESTACT_WEBHOOK_MAX_REPLAY_IDS`, at least 1 | Most identities one webhook account may hold, so a single sender cannot fill the guard (see [replay protection](guides/webhooks.md#replay-protection-not-deduplication)). `0` or `off` disables it. A value above `RESTACT_WEBHOOK_MAX_REPLAY_IDS`, or anything that is not a whole number, refuses to start. Same inert warning as `RESTACT_WEBHOOK_MAX_REPLAY_IDS`. At the defaults the `github` scheme, whose identities are kept 72 hours, allows about 910 deliveries an hour per owner. A full owner cap refuses all of that owner's verify-gated routes for up to 72 hours, and GitHub never retries a refused delivery. Run a `github` receiver for a public repository under an owner principal of its own. |
| Webhook verification on several nodes | n/a | Every node takes identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` values. The in-flight slot and the MAC permits are per node, so a cluster holds N times the cap. On PostgreSQL the per-owner identity count can overshoot its cap between its 10-second refreshes. Nodes need NTP (see [Clustering](#clustering--horizontal-scaling-postgresql)). A receiver under `RESTACT_ISOLATION=process` with `RESTACT_QUOTA_STORAGE_BYTES` set has its binary writes refused. |
| `RESTACT_SOURCE_VALIDATE_WALL_MS` | `5000` | Operator-only wall window for the compile-only syntax check of an uploaded JS/Python source (never uploader-set). Valid range `100` to the effective `RESTACT_MAX_VERB_WALL_MS`; the unset default is clamped to that max. A bad value refuses boot. A check that hits the window is `503` `unavailable` with `Retry-After` and stores nothing, not `422`. The check's fuel is fixed at 5500 per byte of the 256 KiB source cap. Validation (upload, `PUT :verb/code`, `PUT :verb/policy` on a source verb, rollback) also holds a `RESTACT_MAX_WASM_INFLIGHT` permit. The window does not apply to scripts seeded from `RESTACT_SEED_DIRS` at boot and on reset: they are operator files and are checked under a fixed 60 s backstop. |

### Eventing, lifecycle & object features

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_EVENT_PUBLISH_DEFAULT` | `owner,code:owner` | Who may publish to an object's topic where its governing `$policy` has no `publish` list. A comma list of subject tokens and `code:` tokens, or a JSON array in the form of `publish`, 1 to 64 entries; see [Who may publish to a topic](http-api.md#who-may-publish-to-a-topic). A value that does not parse, an empty one included, refuses to start, with eventing disabled too. A verb may still change a list of names that only this default names with `prop:`; put the entry in the object's own `$policy` where no verb may. Under `RESTACT_ISOLATION=process` workers take the parent's value. |
| `RESTACT_DISABLE_EVENTS` | *(off)* | Set `1`/`true`/`on`/`yes` (trimmed, case-insensitive; `0`/`false`/`off`/`no` leave eventing on) to turn eventing OFF; any other value refuses to start. One parse serves discovery, the event bus and lifecycle auto-publish — the complete kill-switch: the discovery `event-subscriptions`, `event-publish-policy`, `verb-subscriptions` and `targeted-invalidation` tokens are omitted, host auto-publish and the guest `event.publish` capability publish nothing (its input checks still apply), except that a delete still records its `onDelete` boundary when history persists (`RESTACT_DURABLE_EVENTS` or PostgreSQL) and is refused `503` if it cannot, so the earlier object's history never replays after re-enabling, and the subscription-delivery loop goes inert (subscription registration answers `501`), and the SSE endpoint falls through to the data-plane representation, which refuses `after` and `scope` as unknown query parameters. |
| `RESTACT_DURABLE_EVENTS` | *(off)* | Set `1`/`true` to persist a bounded global event log to the durable store (needs `RESTACT_DATA_DIR`), so the SSE replay ring survives a restart; absent → in-memory only. An object whose latest policy or owner change was made before the log began, or before it was last lost, gets no replay of the events retained before a restart until its next such change (the authorization floor). A DELETE whose `onDelete` boundary cannot be written to this log is refused `503` and deletes nothing. **Ignored under `RESTACT_DATABASE_URL`** — the PostgreSQL `event_log` is the cross-node transport, so durability is always-on. |
| `RESTACT_EVENT_MAX_DATA_BYTES` | `65536` (64 KiB) | Cap on one published event's data, counted as stored, so the `$publisher` stamp the host adds is included. `event.publish` (from any verb tier or a native verb) refuses a larger event with `413` `payload-too-large`; nothing is stored or broadcast. A positive whole number of bytes; zero, negative, fractional, empty or non-numeric refuses to start. |
| `RESTACT_EVENT_RING_MAX_BYTES` | `4194304` (4 MiB) | Byte budget of each topic's replay ring, alongside the 256-event count cap; the oldest events go first. The durable log (`RESTACT_DURABLE_EVENTS`) obeys the same bound, as one global log rather than per topic. The budget counts each event's data, name and topic plus a small fixed charge. It is also the most one invocation (its whole call tree, lifecycle hooks its writes fire included, on either executor backend) may publish in total: the publish that would pass it answers `413` `payload-too-large` and is not stored. A subscriber resuming with a `Last-Event-ID` older than the oldest retained event receives a `gap` event, which carries no count of what was lost, before the replay, on every backend (on PostgreSQL the replay itself reads at most the newest 256 events within this budget). A host that restarts without the durable log has no memory of what it dropped and sends none. On PostgreSQL the shared log is bounded by `RESTACT_PG_EVENT_LOG_MAX_BYTES` and `RESTACT_PG_EVENT_LOG_CAP`. A positive whole number of bytes; any other value refuses to start. |
| `RESTACT_EVENT_TOTAL_MAX_BYTES` | `67108864` (64 MiB) | Byte budget across every topic's replay ring, counted as for `RESTACT_EVENT_RING_MAX_BYTES`. Each topic entry also costs the budget a fixed amount. Past the budget the globally oldest events are evicted, and a topic left empty with no subscriber is dropped, so neither the retained bytes nor the number of topics can grow the host's memory without bound. The events held for live subscribers are bounded separately, to the larger of this value and `RESTACT_EVENT_RING_MAX_BYTES`, whatever the readers do; a subscriber that falls further behind than that gets a `gap` frame. A topic's broadcast channels are created on subscribe and released when its last subscriber leaves; their slots (about 21 MiB at the defaults) are not part of this budget (evicting rings would not free them) and are bounded instead by `RESTACT_MAX_SSE_STREAMS`, so leave that cap set. A verb may publish to a topic of at most 1024 bytes. A positive whole number of bytes; any other value refuses to start. Under `RESTACT_ISOLATION=process` it also sets how many bytes of lifecycle events the server republishes from one worker's reply (past that, a delete is announced as a `gap` to those who could read the object), and the reply's size limit grows with it. A reply that would pass its limit leaves out event content first: every deletion is still recorded, but one whose readers were left out is announced to nobody. Only a run whose deletions do not fit even without that content ends in a `500` with none of them recorded. The shared PostgreSQL log has its own bound, `RESTACT_PG_EVENT_LOG_MAX_BYTES`. |
| `RESTACT_DISABLE_SCHEDULES` | *(off)* | Kills the schedule timer: schedule registration answers `501` and the `schedules` discovery token is omitted. Set `1`/`true`/`on`/`yes` (trimmed, case-insensitive). Topic subscriptions are switched off by `RESTACT_DISABLE_EVENTS`, not by this. |
| `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` | `10` | Registration floor for a schedule's `intervalSeconds`. A value that does not parse as a whole number falls back to the default. |
| `RESTACT_MAX_SCHEDULES` | `32` | Per-tenant cap on live schedule registrations. A registration past it answers `429` `quota`. Nodes sharing one PostgreSQL database share the cap. |
| `RESTACT_MAX_SUBSCRIPTIONS` | `32` | Per-tenant cap on live topic-subscription registrations. A registration past it answers `429` `quota`. Nodes sharing one PostgreSQL database share the cap. |
| `RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL` | `4` | Schedule and subscription creates and deletes (`POST` and `DELETE` on `/act/schedules` and `/act/subscriptions`) one authenticated principal may have running at once on this node. Over it, a request is refused at once with `429` `quota` and `Retry-After: 1`, and a refused `DELETE` removes nothing. Firings take no slot, and listing and reading are not counted. `0` or `off` disables; any other non-number refuses to start. |
| `RESTACT_REGISTRATION_ALLOW` | *(unset: every authenticated caller)* | Who may create a schedule or a subscription, in the form of `RESTACT_CREATION_ALLOW`. Any other caller gets `403`. It is asked at the create only: a registration that exists keeps firing, and its owner can list, read and delete it. |
| `RESTACT_SUB_MIN_GAP_MS` | `1000` | Minimum gap between two firings of ONE subscription — the bound on a publish→fire→publish loop. |
| `RESTACT_CONSISTENCY` | `conditional` | Advertised and enforced consistency level. `conditional` is per-key last-writer-wins, and at both levels a write of a `shared` property is refused `409` when a `shared` value the call read has changed. `atomic-invocation` buffers a verb invocation's WHOLE write set (bound instance, bound shared, and foreign `set-at` targets) and commits it together under sorted per-key locks at frame success. Except for a `shared` property, it does not check that the values the verb read are still current, so two overlapping calls that read and write the same property can both succeed and one update is lost ([a pattern that prevents it](guides/object-data.md#make-an-invocation-atomic)). A trap or any commit-time refusal discards the whole write set, and a store failure at commit (a reload or a lock) stores nothing and answers `503` `unavailable`; a batch write that fails is rolled back whole on the filesystem store and is one transaction on PostgreSQL, so it stores nothing unless the store could not put rows back or the host crashed mid-commit, and composed frames commit per frame (see Store failures at commit in `docs/http-api.md`). `conditional` stores the bound object and its shared values together and answers the same `503` when that write fails. Any other value falls back to `conditional`. Reaches the isolation worker through the environment, so both backends commit identically. Crash atomicity (an `FsStore` journal) is not implemented. The filesystem store's rollback hard-links each row it replaces, so the data directory must support hard links (the host refuses to boot without them). At `atomic-invocation` the host refuses `set-at-if` and `update-at-if` (`unsupported-consistency`, no compare, no write) and withdraws the `object-cas` discovery token, because a synchronous CAS commit cannot join a buffered frame. An HTTP verb (`http=true`) commits atomically at every level, discards its writes, hooks and events on a status of 400 or more, and always refuses `set-at-if` and `update-at-if`; `object-cas` stays advertised. |
| `RESTACT_MAX_SSE_STREAMS` | `256` | Cap on concurrent SSE subscriptions; past the cap a new subscribe is refused (`503` with `Retry-After: 1`). `0` → unbounded; anything but a whole number refuses to start. Each stream's retained-event replay is also charged to `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` while it is sent. Live events are not charged there: they are held once for all streams (a stream whose gate read waits for a permit also holds its own copy of that one event, up to the event size cap), bounded by the larger of `RESTACT_EVENT_TOTAL_MAX_BYTES` and `RESTACT_EVENT_RING_MAX_BYTES`, and a stream that falls behind gets a `gap`. This cap also bounds the channel slots (two channels of 256 slots per stream, about 21 MiB at the defaults); `0` leaves them bounded only by the connection cap. |
| `RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL` | a quarter of `RESTACT_MAX_SSE_STREAMS`, at least 1 (`64`; computed from 256 when that cap is `0`) | Event streams one authenticated principal may hold open on this node. Over it, a subscribe is refused at once with `429` `quota` and `Retry-After: 1`. Streams on an object, on a `@host/` topic and with `?scope=subtree` count one each, until the stream ends. A client that vanishes without closing keeps its place until the connection fails or `RESTACT_SSE_MAX_SECS` passes. Raise it for a gateway that holds many users' streams under one account. `0` or `off` disables; any other non-number refuses to start. |
| `RESTACT_MAX_SSE_STREAMS_ANONYMOUS` | half of `RESTACT_MAX_SSE_STREAMS`, at least 1 (`128`; computed from 256 when that cap is `0`) | The same cap for all anonymous callers together, applied only when authentication is configured (an open host does not cap them). `0` or `off` disables; any other non-number refuses to start. |
| `RESTACT_SSE_MAX_SECS` | `3600` | Max lifetime of one SSE stream before it ends and the client reconnects with `Last-Event-ID`. A stopping host ends every stream at once. |
| `RESTACT_LIFECYCLE_HOOKS` | *(on)* | Set `off`/`0`/`false`/`no` to make a deployed `onCreate`/`onChange`/`onDelete` hook inert (suppresses server-initiated invocation). `PUT` (JSON or binary) fires `onCreate` (new object) or `onChange` (existing), `DELETE` fires `onDelete`; hooks fire on a data-plane write and on an in-verb `object.set`/`set-at`/`set-at-if`/`update-at`/`update-at-if`/`set-bytes`/`set-bytes-at`. Reserved hook names must be **actions**, resolved up the ancestry/`{id}` chain, and run under **registrant authority**: as the hook's OWNER, charged to the owner's quota on either executor backend, including a hook cut off at its time limit or whose code is removed mid-run (an over-quota owner's hook does not run, and under process isolation an owner who reaches the cap partway through an invocation gets no further hook runs in it), with the owner's identity and `object` capabilities rather than the triggering caller's (the triggering subject rides in the payload as information only). Invocation goes through the normal path (limits, owner quota, execute policy), is synchronous and best-effort (a hook error is logged and the mutation kept), and a hook→write→hook chain is bounded at depth 4 (`MAX_HOOK_DEPTH`). Advertised as `service.lifecycleHooks` and the `lifecycle-hooks` feature. |
| `RESTACT_OBJECT_BINDING` | `strict` when authentication is configured (`RESTACT_JWT_SECRET`, the `RESTACT_OIDC_*` set or `RESTACT_TRUSTED_IDENTITY_HEADER`), otherwise `implicit` | Object↔verb coupling: `implicit` (independent planes) or `strict` (deploying on a missing object is `409`). `auto-create` is no longer a mode: a host that sets it refuses to start with `RESTACT_OBJECT_BINDING=auto-create was removed; use strict (create the object, then deploy) or implicit`, and so does `restactd audit ancestry`. **`strict` is also what authorizes *defining* a verb on a multi-tenant host** — see [Who may define a verb where](#who-may-define-a-verb-where); under `implicit` any authenticated caller may define a verb at any not-yet-registered route, including under another principal's object paths. An authenticated host that sets `implicit` explicitly boots with a `warning:` naming this (and noting that the ancestor-creation guard then does not check verb definitions); any other unrecognized value on an authenticated host falls back to `strict` (and to `implicit` otherwise), with a boot warning that lists `implicit|strict`. Under `strict`, deploying a verb on an *existing* object requires owning it (verb owner ⊆ object owner) and being allowed to write it, as a data-plane write of that object would be (anonymous-open is transparent), and `DELETE /act/<obj>` cascades to every definition anchored at the object (its bound verbs, and the `{id}` patterns beneath it) and to their shared state. The delete needs for each the authority of a direct verb delete, and is refused `409` `object-binding` while it would remove a verb that runs as its owner or has the invoker grant, or, with objects stored below, one with a data property that is `shared` or not readable by `public` (see [HTTP API](http-api.md#data-plane-the-noun)). Advertised in discovery as `service.objectBinding`. On a PostgreSQL cluster every node must run the same value (the verb critical section, the held refresh and reown's anchor lock assume it), and the same native verbs; see [storage](operate/storage.md#postgresql-active-active). |
| `RESTACT_SUB_TOKENS` | *(on)* | Operator switch for minting path-scoped sub-tokens. Unset, `on`, `1`, `true` or `yes` mounts `POST /act/tokens/sub`, and advertises `path-scoped-tokens` only when `RESTACT_JWT_SECRET` is also set; `off`, `0`, `false` or `no` leaves the route unmounted (every method on `/act/tokens/sub` answers `404`) and withholds the feature token. Minting needs `RESTACT_JWT_SECRET`: without it an authenticated OIDC or trusted-header caller gets `501` `unsupported-feature`. The switch gates minting only: a sub-token issued earlier still verifies and stays confined to its prefix until it expires. Any other value refuses boot, naming the variable. |
| `RESTACT_DELEGATION` | *(on)* | Delegated tokens. Unset or `on` (trimmed, case-insensitive) leaves delegated tokens enabled; `off` disables them AND revokes every stored grant before the first request (booting `on` again revives none). Any other value (`0`, `false`, `no`, ...) **refuses boot** naming the variable. With the switch on and `RESTACT_JWT_SECRET` set, the host advertises `delegated-tokens` and `delegated-client-actors` (with `serviceConfig.delegation`), mounts the grants API, `POST /act/tokens/exchange` and `POST /act/tokens/grants/redeem`, and recognises delegated tokens; with the switch `off`, or with no signing secret, all of these are off together (the routes answer 404 and a delegated token is a 401). While `delegated-client-actors` is advertised, an ordinary credential (bearer, sub-token, trusted identity header, OIDC token) whose subject begins `client:` is refused 401, so a principal cannot pose as a client actor. The exchange and redeem rate limits key on the TCP peer: a router served without connect info (in-crate construction only; the stock host always supplies it) rate-limits every caller as one source. On a multi-node deployment a node running `off` also treats every grant as not live, even one another node created after it booted: mixed settings fail closed. A node with no signing secret is paused, not revoked: with the switch unset it advertises and mounts nothing, and it also treats every grant as not live, so stamped actions, hooks and registration firings stop running on it (`403 delegation-bound` for a stamped request); grants are left untouched and run again when the node boots with a secret. One computed value (switch not `off` AND a signing secret) feeds all of these, and a `RESTACT_ISOLATION=process` worker is told it explicitly (the parent sets `RESTACT_DELEGATION=on|off` on the spawn, since the worker never sees the secret). |
| `RESTACT_MAX_ROUTE_BYTES` | `1024` | Ceiling, in UTF-8 bytes, on a verb route (the longer of the decoded route and its stored `{id}` form) and on each decoded `calls` entry: a longer route at `POST /act/modules?verb=`, `PUT :verb/code` or `PUT :verb/policy` is refused `400 invalid-input` (`route exceeds N bytes (got M)`), as is a longer `calls` entry at `POST /act/modules` (`calls entry exceeds N bytes (got M)`), before any side effect; stored verbs, reads and `DELETE` are not checked against it. Whatever the value, a route whose object part is over 1024 bytes (the object-path cap) is refused `400 invalid-input` at those same places. A route travels in the request target, which the host's HTTP parser caps at 64 KiB (`414` above it), so above about 21 KiB a route may not deploy at worst-case encoding, and none above about 64 KiB can be called. A positive integer; set but empty, `0` or not an integer is a fatal boot refusal (exit 1). |
| `RESTACT_MAX_COMPONENT_FUNCTIONS` | `50000` | Ceiling on what compiling an uploaded component builds, counted over the whole binary at every nesting level before anything is compiled: the defined functions of every core module, every function type in a core type section or a component type declaration (one trampoline each, used or not), and for each canonical lift or lower two functions plus an eighth of its function type's size (small signatures weigh 2; the size counts the type's nodes and fields once each, capped per signature). Core modules compile once however often they are instantiated, so they count once; component-level work (the canonical entries) counts once per instance after the component graph is flattened, so a component instantiated twice counts twice (one never instantiated counts once). Imported functions are not counted. A component-typed import and an instance-export alias of a component are refused outright. Separately, a fixed host limit of 2048 flattened component instances (the root counting one) applies whatever this value is; nested instantiation multiplies compile memory roughly with the square of the instance count. A component over either limit, or using either construct, is refused `400 invalid-component` naming which limit and the numbers (or the construct), at `POST /act/modules`, `PUT :verb/code` and when a script runner file is registered at boot; stored modules are not re-checked at boot. The count refuses some costly shapes early; it is not the memory bound, which is `RESTACT_COMPILE_MAX_MEMORY_MB`. The largest bundled component, the Python runner, counts about 8,900. An integer from 1 to 1000000; set but empty, `0`, a sign, padding or not an integer is a fatal boot refusal (exit 1). |
| `RESTACT_WASI_MAX_RANDOM_BYTES` | `65536` | Most bytes one `wasi:random` `get-random-bytes` or `get-insecure-random-bytes` call returns; a larger request traps before anything is allocated. An integer of at least 256 (the JS tier draws 56 bytes per runtime and 8 per context for its keyed hash and `Math.random`, and at most 256 per `crypto` draw; the Python tier seeds `random` through `get-random-u64`, which the cap does not bound); set but empty, below 256 or not an integer is a fatal boot refusal (exit 1). An isolation worker is handed the resolved value. |
| `RESTACT_WASI_MAX_HANDLES` | `10000` | Most live component handles (WASI resources and the like, the runtime's own included) one verb store holds; the call that would pass it traps. An integer of at least 2; otherwise a fatal boot refusal. |
| `RESTACT_WASI_MAX_POLL_LIST` | `10000` | Longest pollable list one `wasi:io/poll` `poll` call accepts, checked before the list is lifted; a longer one traps. Each pollable in the list also counts against `RESTACT_WASI_MAX_HANDLES` while the call runs, along with the handles already live, so a list can trap below this length. An integer of at least 1; otherwise a fatal boot refusal. |
| `RESTACT_WASI_MAX_STREAM_WRITE_BYTES` | `65536` | Most bytes one `output-stream.write` carries; a larger write traps before the bytes are copied. An integer from 1 to 65536 (the permit `check-write` advertises); otherwise a fatal boot refusal. |
| `RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES` | `4096` | Most bytes one `blocking-write-and-flush` carries. An integer from 1 to 4096 (the WASI-specified limit); otherwise a fatal boot refusal. |
| `RESTACT_WASM_MAX_TABLE_ELEMENTS` | `100000` | Table elements all of one verb store's guest tables may hold together; growth past it fails and the call ends `507`. Also sizes each pooling-allocator table slot, so a component whose tables are already bigger fails to instantiate, and a value below what a script runner needs (measured: about 770 for the JavaScript runner and 1,020 for the Python runner) fails every call in that tier. An integer of at least 1; otherwise a fatal boot refusal. |
| `RESTACT_MAX_BLOB_BYTES` | `8388608` (8 MiB) | Per-blob size ceiling for **binary object values**: a non-JSON `PUT /act/<obj>` stores the body as a content-addressed blob (a `$blob` reference in the object's attrs); a `GET` serves the bytes with the stored Content-Type + an opaque ETag (not the content hash). An upload over the cap is `413`. It also bounds a read: a stored value larger than the cap (a value written under a higher cap, or a file put into the store from outside) is not read; a request that needs its bytes answers `500` as a damaged value, and its size is logged. Lowering the cap makes values stored above it unreadable until the cap is raised again; nothing is deleted. The bytes live in the blob store, independent of the per-object attribute-map cap; advertised as the `binary-values` feature. |
| `RESTACT_ACCESSOR_DISPATCH` | *(on)* | Set `off`/`0`/`false`/`no` so a bare-object CRUD request always serves stored data instead of dispatching to a defined accessor verb. Candidates are tried in preference order and the first deployed one wins: `GET`→`:get` then `:list` (collection enumeration), `PUT`→`:update`, `PATCH`→`:set` (partial write) then `:update`, `POST`→`:create`, `DELETE`→`:delete`. When on but no accessor resolves, CRUD serves stored data unchanged. With it off, `?input=` on a `GET`, `HEAD`, `PUT` or `DELETE` of a bare object path is `400`. Advertised as `service.accessorDispatch` and the `active-properties`, `bare-path-accessor-dispatch` and `set-list-accessors` features. Also an owner-settable object `$policy` (`{read,write,delete,publish}`, canonical matchers; `read` must be named and `write` and `delete` default to the owner; an object without one is its owner's alone, and public-read when `anonymous` owns it; feature `object-policy`) gates CRUD and, through [`publish`](http-api.md#who-may-publish-to-a-topic), who publishes to the object's topic, and a per-property `inherit` flag opts a property into value inheritance up the object ancestry (feature `property-inheritance`). |
| `RESTACT_POLICY_INHERITANCE` | *(off)* | Set `1`/`true` to enable prefix-inherited object policy: an object lacking its own `$policy` resolves its effective policy from the nearest ancestor `$policy` marked `inherit:true`, and a first write under such an anchor is admission-gated. The nearest such anchor's owner alone sets a governed object's `$policy`, a nested anchor's included. Deleting a marked anchor needs that same authority and is refused `409` `governing-anchor` while a stored object below it still takes its policy, or the readers `inherited` stands for, from it. A creation with no `$policy` below an anchor, and removing a `$policy`, starting to use `inherited` in a `read` list or un-marking a nested anchor there, hold the anchor's lock, so each runs before or after that delete, and is refused `409` `conflict` if the anchor changed first (with governed creation on and no anchor left, a creation or a `$policy` removal gets that rule's `403` instead). With authentication configured, a creation also holds its missing parent paths, so it and the creation of such a parent run one after the other; it can get `409` `conflict` when a parent changed during the write. Creations below one anchor or missing parent take turns on the filesystem and in-memory stores, and past 4 segments creations share one key per 4-segment prefix. On PostgreSQL, see the lock-table sizing under [PostgreSQL active-active](operate/storage.md#postgresql-active-active). Unset → a written `"inherit": true` is refused `400` `invalid-input`, a stored one governs nothing, and the `object-policy-inheritance` feature token is not advertised. `"inherit": ["read"]` needs no setting. The same variable reaches the isolation worker, so both backends resolve identically. |
| `RESTACT_GOVERNED_CREATION` | *(off)* | Set `1` or `true` (trimmed) to require that a creating write outside any governed anchor establishes an explicit `$policy`; a create that does not is refused `403`. Requires `RESTACT_POLICY_INHERITANCE=1`, or the host refuses to start. Advertised as the `governed-creation` feature. On a host shared by several tenants, pair it with anchors and seeded top-level containers; see [Who owns a new object](concepts/identity-and-authority.md#who-owns-a-new-object). |
| `RESTACT_CREATION_ALLOW` | *(unset: no limit)* | Who may create an object where no governing anchor reaches the path: a comma-separated list of `sub:`, `role:`, `group:`, `scope:`, `claim:` or `public`. Any other caller gets `403`. Below an anchor its `write` policy decides instead. With `RESTACT_POLICY_INHERITANCE` off the list decides every creation. `runs_as=owner` verbs, hooks and firings are admitted only by `sub:` or `public`. Startup seeds are exempt. A malformed or empty value, or any value without authentication, refuses to start. |
| `RESTACT_TRUSTED_AUTHORS` | *(unset: every author)* | Whose code may run with the authority of a signed-in caller other than its author: a comma-separated list of `sub:<id>` and `seeded` (verbs that `anonymous` owns and no named account has rewritten, such as seeds), or `none` alone. A verb that holds `object`, `compose`, `event` or `llm` and does not run as its owner is otherwise refused `403`, and discovery leaves it out for that caller. Its owner must have saved its current code with their own full credential. An accessor it trusts also runs on an [operator's object write](http-api.md#an-operators-object-write-and-accessor-verbs) without the operator being asked. Set the same value on every node. A malformed or empty value, or any value without authentication, refuses to start. See [Trusted authors](concepts/identity-and-authority.md#trusted-authors). |
| `RESTACT_ACCESS_LOG` | *(off)* | Set `1`/`true` to log access to stderr (method, path, subject, status; never object values). **What it covers**, precisely: the object data plane (`GET`/`PUT`/`DELETE` and accessor dispatch), the `GET /act` collection listing, SSE subscribe (logged with the synthetic method `GET-SSE`), registration create (`POST /act/{noun}`) and delete, the sub-token mint (logged at `/tokens/sub`, without the `/act` prefix the other lines carry), the delegated-grant endpoints and token exchange (`/act/tokens/grants`, `/act/tokens/grants/redeem`, `/act/tokens/exchange`), and an MCP `tools/call` (logged with the synthetic method `MCP`, `path` the tool name, and `status` **always `200`**, fixed at dispatch time before the tool call runs, so it never reflects the tool's outcome). `path` and `subject` are escaped — every ASCII control byte (tab included), the space, and the backslash become a `\xNN` escape — so one event is exactly one line and each field is exactly one token: a value contains none of those bytes, so a parser may split the line on single ASCII spaces and read each field at its first occurrence and get the right answer. Non-ASCII whitespace (U+00A0, U+2028, U+3000) is not escaped and passes through a value verbatim, so a parser must split on the ASCII space specifically — a Unicode-aware tokenizer (`str.split()`, `/\s+/`, `split_whitespace`) can still be shadowed by one of those. `path` is the once-decoded matched route parameter and never the raw URI, which is why the line carries no query string. Verb invocations are **not** logged unless `RESTACT_ACCESS_LOG_INVOCATIONS` is also set. With the body budget on, a request from a verified caller whose body was not read to its end (refused by the budget, cut by the body deadline, or dropped by the client) leaves one `access body-incomplete method=… path=… subject=… held=…` line, with `actor=…` before `held` for a delegated token (the client, where the subject is the grantor) and `held` the bytes it had been charged; `path` carries no query. Anonymous callers leave no such line. |
| `RESTACT_ACCESS_LOG_INVOCATIONS` | *(off)* | With `RESTACT_ACCESS_LOG` on, extends the same `access …` line to verb invocations (one line per invocation, same grammar, `path` including the `:verb` suffix). Inert unless `RESTACT_ACCESS_LOG` is set. This is the unsampled per-route record of last resort: metric route labels fold into an overflow series past their cardinality limit, and this line does not. |
| `RESTACT_LOG` | `warn,restactd=info,restact.=info` | `tracing`'s `EnvFilter` directive (`info`, `debug`, `restact.egress=debug`, …). It filters stderr only; OpenTelemetry export has its own fixed `INFO` ceiling (see [Observability](#observability)). The default applies when the variable is unset, empty or whitespace-only. It admits the host's own targets at `info` (`restactd=info` for module-path targets and `restact.=info` for the dotted custom targets such as `restact.access` and `restact.worker`) and everything else at `warn`, so third-party `WARN` and `ERROR` events still reach stderr. An explicit value is taken verbatim, except that `rmcp`'s `trace` lines are never printed. See [Filter pitfalls](#filter-pitfalls) before narrowing it. |
| `RESTACT_LOG_FORMAT` | *(unset — text)* | `json` switches stderr to one JSON object per line with the top-level keys `ts`, `level`, `target`, `trace_id`, `span_id`, `message` and `fields`. `span_id` is the current span's id (empty outside a span); `trace_id` is the OpenTelemetry trace id of the current span when the host was built with `--features otel` and is exporting (see [Observability](#observability)), and an empty string otherwise. The event's own fields nest under `fields` and cannot shadow a canonical key. Every host diagnostic is a `tracing` event and is JSON-wrapped, except the lines printed before logging starts (the `telemetry: …` boot line, `fatal: telemetry initialization failed: …` and two early route-registration warnings) and the few lines written to stdout, which this stderr-only variable never touches. Unset, each line is exactly the event's message plus a newline. |
| `RESTACT_GUEST_LOG_CEILING_PER_SEC` | `200` | Process-wide ceiling on verb `host.log` lines reaching stderr. |
| `RESTACT_GUEST_LOG_RATE_PER_SEC` | `20` | Per-tenant sustained rate inside that ceiling, keyed on the invoking (root) principal — never on an elevated verb's switched owner. |
| `RESTACT_GUEST_LOG_BURST` | `50` | Per-tenant burst. |
| `RESTACT_GUEST_LOG_MAX_BYTES` | `4096` | Per-line cap, measured on the **whole escaped line** (the `[guest <route> log <level>] ` prefix included, not just the message). An over-cap line is dropped whole, never truncated. |

The host counts each dropped guest log line once for its **(tenant, route, reason)**. For each tenant
and route, the host can write up to four markers to stderr per window. Each `reason`
(`rate`/`size`) has a separate count. Look for this line on stderr.

`telemetry: guest log dropped route=… n=… reason=rate|size window=…s`

The `route` field contains the deployed route pattern the host resolved. The host escapes it
like `path`/`subject` above because a pattern can contain misleading `n=` or `reason=` text
even without control bytes. The marker contains no subject, principal ID or guest bytes.
The dropped line never reaches stderr.

The window is fixed at **60 seconds**. None of the four settings above changes it. Each window
produces at most two markers for each combination of tenant, route and reason.

- At the end of the invocation that first dropped a line, the host reports the count so far.
- If more lines drop in that window, the host keeps the remaining count. After the window
  expires, the next flush by **any** tenant reports it in a closing marker.

#### Filter pitfalls

- `EnvFilter` reads an unrecognised value as a target directive, not a level. `RESTACT_LOG=inf` (a
  typo for `info`) enables only a target literally named `inf` and leaves no global default, so the
  `access` line disappears with no diagnostic while the host looks healthy. A genuinely invalid
  directive (for example `=debug`) refuses to boot with `fatal: telemetry initialization failed:
  invalid RESTACT_LOG filter: …` and exit code 1.
- A directive that turns a target off also silences the boot refusals that log on it. The egress
  interlock refusal is on `restact.egress`; the database URL, lock-establishment and governed-creation
  refusals are on `restact.boot`; the secrets-backend refusals are on `restact.secrets`. For example
  `RESTACT_LOG=off` or `info,restact.egress=off` makes the process exit `1` with no reason on stderr.
  The default filter never does this. The plaintext-OpenBao `warning:` is a `WARN` event on
  `restact.secrets`, so `RESTACT_LOG=error` hides it while the `ERROR`-level refusals keep printing.
- Target directives are prefix matches. `RESTACT_LOG=info,restact.guest=off`, the natural way to quiet
  the verb log, also drops every `restact.guest.audit.*` line (the egress, `llm` and secrets audit
  lines), every `restact.guest.wasm` line (host diagnostics that can carry a caller-chosen object
  path) and every `restact.guest.boot` line. To keep them, add the sub-targets back:
  `…,restact.guest=off,restact.guest.audit=info,restact.guest.wasm=warn,restact.guest.boot=warn`.
- `restact.invoke`, `restact.worker` and `restact.auth` each name both an event target and a span.
  A directive selects the event target only, so `RESTACT_LOG=restact.invoke=debug` does not affect the
  span, and `RESTACT_LOG=restact.auth=off` silences the OIDC-rejection event but not the span.
- The server never writes `rmcp`'s `trace` lines, even under `RESTACT_LOG=trace`. They print each `/mcp` message
  whole, tool answers included, which can hold a failed verb's runtime text.
- An explicit `RESTACT_LOG=info` also admits third-party session logs such as `rmcp`'s, and the level
  gates the `restact.sse` event (`debug`) and the `restact.worker` event (`warn`) as well as the
  `access` line.

### Mediated egress

The mediated outbound call (feature
`mediated-egress`) is an embedder-facing `RouteContext::mediated_call` that splices a stored
credential into a request to an allowlisted destination.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_EGRESS_ALLOW` | *(unset — feature absent)* | Operator destination allowlist: a comma-separated list of `host[:port]` entries, where `host` is a DNS name, a `*.`-prefixed suffix, or an address literal. **Unset → the feature does not exist**: no `mediated-egress` discovery token, and `mediated_call` returns `None` (an embedder's route answers `404 not-found`, as for any route the host does not serve, and a stored `llm` verb answers `501 unsupported-feature`), and the host behaves as if the feature did not exist. The boot interlock is asymmetric: set WITHOUT `RESTACT_SECRETS_URL` (or an embedding program's [own lookup](building-applications.md#secrets-from-your-own-store)), or without `RESTACT_EGRESS_CONNECTOR_PREFIX`, the process **refuses to start** with an `error:` line naming the missing variable; `RESTACT_SECRETS_URL` without the allowlist boots unchanged. |
| `RESTACT_EGRESS_CONNECTOR_PREFIX` | *(unset)* | **Required when `RESTACT_EGRESS_ALLOW` is set.** The positional prefix connector objects live under, e.g. `ws/{ws}/connectors` (`*` and `{seg}` each match one segment). It is a rule about where connectors are **born**, not a call-time allowlist: a data-plane write that CREATES an object under it must carry its own `$policy` with `write` and `delete` each exactly `["owner"]`, else the write is refused `422 connector-birth-ungoverned`. A direct update of an existing object by its owner is an ordinary write. A verb may not create, change or delete an object under the prefix (`422 connector-birth-ungoverned`). Connectors outside the prefix stay callable, governed at call time (`egress-connector-ungoverned`). The host learns one prefix and nothing about any individual connector. |
| `RESTACT_EGRESS_ALLOW_LOOPBACK` | *(unset)* | Boolean acknowledgement (`1`/`true`/`on`/`yes`; unset or `0`/`false`/`off`/`no` is off; any other value refuses boot) for **deterministic test harnesses only**: a `127.0.0.1`/`::1`/`localhost` allowlist entry is honored only under it, and is a FATAL boot error without it (never silently dropped). Boot prints one `warning:` line naming the override. |
| `RESTACT_EGRESS_MAX_INFLIGHT` | `8` | Process-wide concurrent mediated calls. Exhaustion refuses `503` `unavailable` rather than queueing. |
| `RESTACT_EGRESS_MAX_REQUEST_HEADERS` | `64` | Host constant a connector's `limits` cannot raise: the most request headers this host will frame. Over it → `egress-bounds-exceeded`, before a socket exists. |
| `RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES` | `16384` | Same, for the total request-header bytes. |
| `RESTACT_EGRESS_MAX_REQUEST_BYTES` | `1048576` (1 MiB) | Host ceiling a connector's own request-body `limits` is clamped to, never raised past. |
| `RESTACT_EGRESS_MAX_RESPONSE_BYTES` | `2097152` (2 MiB) | Host ceiling for the response-body limit. |
| `RESTACT_EGRESS_MAX_WALL_MS` | `30000` | Host ceiling for a call's wall-clock limit. |
| `RESTACT_QUOTA_EGRESS_CALLS` | *(unset)* | Per-principal cap on mediated calls, checked before a call runs with the call itself counted. Unset → the dimension is metered but never gates. Subject to `RESTACT_QUOTA_WINDOW_SECS`. |
| `RESTACT_QUOTA_EGRESS_BYTES` | *(unset)* | Per-principal cap on mediated-call bytes; a principal at or over it is refused. Unset → metered, never gating. |
| `RESTACT_QUOTA_EGRESS_WALL_MS` | *(unset)* | Per-principal cap on cumulative mediated-call wall-clock milliseconds. Unset → metered, never gating. |
| `RESTACT_SECRETS_URL` | *(unset)* | Where the values of [secrets](#secrets) are kept. Setting it turns `/secrets` on and advertises `secrets-management`. `file:<path>` (or `file://<path>`) opens a local secrets file; `http://` or `https://` selects OpenBao, which needs a build with the `openbao` Cargo feature. An unknown scheme, an OpenBao URL without that feature, or an OpenBao path with an empty, `.` or `..` segment, a control character or any of `?#%` is a fatal boot error. So is setting it in a program that embeds the server and registers its [own lookup](building-applications.md#secrets-from-your-own-store). |
| `RESTACT_SECRETS_MOUNT` | *(removed)* | An earlier release turned object paths into secrets with it. Setting it is a fatal boot error, so that those paths do not silently become ordinary objects. See [Upgrade from a secrets mount](operate/storage.md#upgrade-from-a-secrets-mount). |
| `RESTACT_SECRETS_TOKEN_FILE` | *(unset)* | Path to a file holding the OpenBao token. Required when `RESTACT_SECRETS_URL` selects OpenBao; the token is never read from an inline variable. |

The numeric variables fall back to their default when the value does not parse. The three
`RESTACT_QUOTA_EGRESS_*` tallies are charged to the principal who made the request (for a
lifecycle hook, schedule or subscription, its registrant), also when an `llm` completion runs in a
verb deployed with `runs_as=owner`. They reset together when `RESTACT_QUOTA_WINDOW_SECS` expires
and are kept in-process per node (never in PostgreSQL), so on a cluster each cap is effectively N×.

#### Secrets

Callers write, read and delete secrets at [`/secrets`](http-api.md#secrets). Who may use one is in the secret itself: its policy, and the
connectors and verbs it lists.

**Without authentication** every caller is the same anonymous owner, so anyone who can reach the host can replace, delete and
use every secret. The host logs a `warning:` at start-up. [Configure authentication](#authentication--authorization) before you store a
real secret.

**The secrets file** must be mode `0600` in a directory that is not group- or world-writable. It is for one
node: with a file for each node, a secret stored through one has no value on the others. Several nodes need OpenBao. A host with a
secrets file and `RESTACT_DATABASE_URL` starts with a `warning:`. Servers that share one file on one machine lose no change, because
each change locks `<file>.lock` beside it, but do not put the file on a network filesystem. A file that an earlier release wrote is
refused at start: see [Upgrade from a secrets mount](operate/storage.md#upgrade-from-a-secrets-mount).

**OpenBao** keeps every value as an entry of its own at `<name>/<version>` below the KV v2 mount that the URL names. For
`https://bao.example.com:8200/secret` the token needs this policy:

```hcl
path "secret/data/*"     { capabilities = ["create", "update", "read"] }
path "secret/metadata/*" { capabilities = ["delete"] }
```

At start the host also reads `auth/token/lookup-self`, which OpenBao's `default` policy allows. For a token without that policy, add
`path "auth/token/lookup-self" { capabilities = ["read"] }`, or the host does not start.

A token that cannot delete leaves old values behind, and a `DELETE` of a secret then answers `503`.

With either backend, change a value only at `/secrets/<name>`: the host never uses one that was changed directly in the backend. A value is
at most 32,768 bytes of UTF-8.

### Observability

**Export is off unless the host is built with `--features otel` and an endpoint is configured.**
Without an endpoint, the host builds no exporter and opens no export socket. If you set an
endpoint on a build without `otel`, the host never exports. Its first startup line reads
`telemetry: off (otel feature not compiled)`.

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
  every per-signal variable.

<!-- site:omit -->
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
span that every authenticating route opens (each `POST /mcp` included), and carried forward to the
request span it closes under, precisely so it still reaches the access-log event that fires after
`restact.auth` has already closed. **Exported log records carry no message text**, with
one narrow, audited exception: a short allowlist of targets (`restact.sse` and
`restact.lifecycle`) whose messages are known to contain no request-supplied path or caller-chosen
text — only those carry a body, equal to the message. **`restact.sse` is on this body allowlist, but
its only event (the subscribe marker) is DEBUG-level — below the fixed `INFO` export ceiling
 — so it is never exported at any `RESTACT_LOG` setting; the allowlist entry therefore has no effect.** The full message always stays on stderr; run
with `RESTACT_LOG_FORMAT=json` to join the two by `trace_id`. A reserved guest-facing namespace —
exactly `restact.guest` itself, and any target starting `restact.guest.` or `restact.guest_` (so,
for example, `restact.guestbook` would NOT be excluded) — is excluded from export unconditionally,
on both the trace and the log layer, never exported regardless of `RESTACT_LOG`. This is a
`tracing`-target exclusion (`export_filter`) and does not reach the metrics signal by the same
mechanism — metrics use the OTel Metrics API directly, outside `tracing`'s filter chain, so a metric
instrument can be named under the `restact.guest.` prefix without being excluded: the
`restact.guest.log.dropped` counter is exactly this case. It is the host's own
count of dropped guest-log lines, never guest-authored content, so it is deliberately exported.
<!-- /site:omit -->

**`RESTACT_LOG` controls stderr only.** The OpenTelemetry trace and log exporters filter
independently of `RESTACT_LOG`. They use an allowlist of the host's own targets and a **fixed
`INFO` level ceiling**. You can see the difference at these `RESTACT_LOG` settings.

- With `RESTACT_LOG=warn`, the INFO `http.server`/`restact.auth` request spans still export.
  Exported log records keep the same trace and span IDs and attributes as with the default
  filter, including the raw `enduser.id` by default (`enduser=raw`).
- With `RESTACT_LOG=debug`, DEBUG events on allowed targets appear on stderr. The exporter
  still skips them, including the `restact.sse` subscribe marker.

The only ways to stop export for an allowed target are `OTEL_SDK_DISABLED=true`,
`RESTACT_WORKER` or removing the endpoint. No `RESTACT_LOG` setting disables export.

**The sampling decision is always local.** `OTEL_TRACES_SAMPLER` accepts exactly `always_on`, `always_off`, `traceidratio`, or unset
(equivalent to `always_on`, ratio 1.0) — any other value (`parentbased_*`, `jaeger_remote`, `xray`,
or an unrecognized string) is a `fatal:` boot refusal naming the variable, but **only when an
exporter would be built**; with no endpoint, `OTEL_SDK_DISABLED=true`, or inside a
`RESTACT_WORKER` child, a bad value is never refused (the same shape as the headers refusal
above). `OTEL_TRACES_SAMPLER_ARG` (used only by `traceidratio`) must parse as a finite number in
`[0, 1]`, or unset (default `1.0`) — anything else (out of range, `NaN`/`inf`, or unparseable) is a
`fatal:` boot refusal naming that variable, under the same exporting-only condition. The ratio is
never applied to an INBOUND trace id, by construction — an unauthenticated caller therefore holds
no amplification primitive over a host running at a low ratio.

<!-- site:omit -->
**An inbound `traceparent` is adopted, never echoed.** At the four deciding
`authenticate_request` call sites (the custom-route adapter, `GET /act`, the data plane, and the
verb/management arm — never management's own routes, sub-token minting, MCP, or any other
authenticating call site, which ignore inbound context entirely): a **non-anonymous** principal's
`traceparent` is adopted as the exported root's PARENT — the whole request's trace exports under
the inbound trace id, and `restact.trace.parent_source=remote` is recorded on the root. Every other
case (anonymous, or a per-root buffer overflow
downgrading an attempted grant) is a LINK only — the root keeps its own local trace id, links to
the inbound context, and `restact.trace.parent_source=local`. A malformed `traceparent` (wrong
version, non-hex, wrong length, an all-zero id, or trailing data) is ignored entirely — neither a
parent nor a link, never an error. A request whose credential fails verification is refused `401`
before any of this (on a custom route as on `/act`) and neither parents nor links. `tracestate` and `baggage` are never read. A `202` kickoff's
`http.server` ends at the response; its background continuation is a NEW trace that links
(`follows_from`, never a parent) back to the kickoff. `OTEL_TRACES_SAMPLER_ARG`'s ratio applies to
the host's own generated id in every case — except that a span carrying a LOCAL (not remote)
sampled link at creation is always sampled, which is what keeps a kickoff and its continuation
captured together below ratio 1. A `RESTACT_WORKER` child's `TRACEPARENT` environment variable
carries the same graft-aware id for stderr correlation only — the child builds no exporter and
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

**Trace-adoption buffer memory is bounded.** Per request-root
(`http.server`), at most **256 buffered items — spans AND log records counted together**; across every pending root at once, at most **65,536**
items; at most **4,096** concurrently-pending roots. Crossing the per-root or global figure
degrades that root to an unmodified flush of everything buffered so far, plus a link fallback in
place of any desired adoption (`restact.trace.parent_source=local`) — memory never grows past the
bound, and overflow is not exposed as a metric. Crossing the
concurrent-root figure means a new root is not tracked: its request is exported without adoption (no link, no `parent_source`). A root whose `http.server` span has not
ended within **300 s** (a slow upload with no body timeout is the realistic case — not a long-lived
SSE stream, whose `http.server` ends when the handler returns the stream) is swept the same way:
its buffer flushes unmodified and a desired grant downgrades to a link fallback; its shard entry is
kept (not removed) so that when its span DOES eventually end, that end still gets the link fallback
rather than exporting with no parent, no link and no `parent_source` at all — but its
CONCURRENT-ROOT budget slot is freed immediately at the sweep, not held until the span actually
ends, so a root whose `http.server` never closes cannot hold that slot forever. An async
continuation's link-back to its kickoff is evicted by this same age rule if the kickoff itself
never finalizes.
<!-- /site:omit -->

The `metrics` signal uses `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` or the base URL, just like
traces and logs.

The instruments, with their types, units and labels, are listed in
[Observability](operate/observability.md#metrics) and, as a machine-readable file, in
[`metrics.json`](operate/metrics.json).

- HTTP metrics follow the OpenTelemetry semantic conventions.
- `restact.schedule.fired` counts schedule **ticks** only. It excludes subscription deliveries.
- Egress and model metrics omit connector IDs and model names because callers can supply an
  unlimited number of distinct values.
- `restact.auth.decisions` excludes anonymous requests. `restact.policy.decisions` counts each
  authorization decision, including those on the data plane.

The three instruments that carry a verb route label are invocation duration, invocation
fuel and `restact.verb.lifecycle`. Each instrument has a **cardinality limit of 500 attribute *sets***.
Each distinct combination of route and other labels counts toward those 500 sets. If one route
has several combinations, you can reach the limit with fewer than 500 routes.

Once an instrument reaches the limit, the SDK groups further sets into a single point with
`otel.metric.overflow=true` and no route. This lasts until restart. Use the **access log** with invocation
logging enabled to keep per-route records.

Use metrics for rates. If you derive rates from spans with the collector's `spanmetrics`
connector and an explicit `dimensions` allowlist, a sampling ratio below 1.0 reduces the counts
in proportion to the ratio. No metric includes `enduser.id` or a concrete object path.

<!-- site:omit -->
**Histogram units and buckets:** `http.server.request.duration` is `s` with the semconv boundaries (0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10); `restact.invoke.duration`, `restact.worker.spawn.duration` and `restact.egress.duration` are `s` with boundaries 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60; `restact.store.op.duration` is `s` with 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60; `restact.invoke.fuel` is `{fuel}` with 1e3, 1e4, 1e5, 3e5, 1e6, 3e6, 1e7, 3e7, 1e8, 1e9, 1e10, 1e11. `restact.llm.calls` and `restact.llm.tokens` carry the `outcome` label, the registered `provider` (absent on a call refused before a provider resolved), and, on tokens, `direction`; never the model. Transport is `http/json`: an `http://` endpoint is **plaintext**, so point it at a collector on your own network, never across the internet, and an `https://` endpoint is TLS (rustls on `ring`), the collector's certificate verified against the system CA store (`SSL_CERT_FILE`/`SSL_CERT_DIR` REPLACE that store rather than add to it, so a collector with a public-CA certificate then fails unless its roots are in the file you point at; `OTEL_EXPORTER_OTLP_CERTIFICATE`, `…_CLIENT_CERTIFICATE` and `…_CLIENT_KEY` (and their per-signal forms) are not supported and refuse to boot when set; there is no skip-verify option; an `https://` endpoint with no CA store refuses to boot, so a slim container image needs `ca-certificates` for `https://` only, an `http://` endpoint needs no CA store at all; an export failure logs `network error` for a certificate failure too, so when `https://` export fails check the trust store and the collector's hostname); the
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
<!-- /site:omit -->

The startup line lists every signal the host will export. This example uses one base URL for
traces, metrics and logs.

`telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=ok`

If you set only `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT`, the line reads
`telemetry: otlp http://collector:4318 logs …`. A logs-only host never prints `none`.

**The startup line cannot tell you whether the collector is reachable.** The `export=` field
always reads `ok` because the host flushes an empty queue at startup. It sends nothing to the
collector during that flush and starts serving even if the collector is unreachable.

See [Observability](operate/observability.md).

### Admin

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ADMIN_RESET` | *(unset — endpoint OFF)* | Enables the operator clean-reset, `POST /admin/reset`: a comma-separated OR-list of the canonical subject matchers (`role:admin`, `sub:ops-1`, `group:…`, `scope:…`, `claim:k=v`, `public`) admitted to trigger it. Unset → the route answers `404` and discovery omits `admin-reset`. `owner`/`prop:`/unparseable tokens, and a `sub:` entry with an empty id, disable the feature (fail-closed, with a startup warning). `public` suits the intentionally-open localhost host; with ANY auth configured, anonymous is still denied. A reset wipes ALL tenant state and registers the script runners again and re-applies `RESTACT_SEED_DIRS` — equivalent to a restart over a fresh data dir, except that a required script tier (`RESTACT_REQUIRE_SCRIPT_TIERS`) is not checked; it also drops every loaded component except the registered script runners (the compile cache on disk is kept), so a verb is loaded again at its next call; the event `seq` survives, so SSE cursors stay valid. The reset first holds the whole `RESTACT_MAX_WASM_INFLIGHT` budget, and answers `503` having changed nothing if running verbs do not finish within 10 s; a cap of `0`, or above `4294967295`, makes it always refuse. **Name a dedicated operator subject** here: the gate matches the caller's subject, so any full bearer minted under it (for example a plugin's minted user bearer) carries the same power; only delegated and path-scoped tokens are refused. The same holds for `RESTACT_ADMIN_REOWN`. On a host with auth configured, the `sub:<id>` entries of this list (never `sub:anonymous`) are the **root-scope operators**: the only callers who may deploy a verb at the service root or on a leading-wildcard route. Any other matcher in the list (`role:`, `group:`, `scope:`, `claim:`, `public`) admits `POST /admin/reset` and confers nothing at root scope. With authentication configured, startup logs, at info level, how many root-scope operators the list yields. |
| `RESTACT_ADMIN_CHECKPOINT` | *(unset — endpoint OFF)* | Enables `POST /admin/checkpoint` with the same matchers and fail-closed parsing as `RESTACT_ADMIN_RESET`. Each successful checkpoint writes a `checkpoint-<ts>-<seq>` directory. The host publishes `checkpoint-started`/`checkpoint-finished` on the reserved `@host/checkpoint` topic (subscribable, never guest-publishable). **Not supported on the PostgreSQL backend** — use the database's own tooling (`pg_dump`, WAL archiving, managed snapshots); discovery omits `admin-checkpoint` under PG even if this is set. `restactd checkpoint` calls this endpoint when a server holds the data directory, and needs this variable set on the server (and, under auth, a bearer on stdin: `restactd token mint --sub ops --ttl 5m \| restactd checkpoint --token-stdin`). The live path sends the request to one address, so `RESTACT_BIND` must be an IP literal (`127.0.0.1:PORT` or `[::1]:PORT`; an unspecified address maps to its loopback); a host name is exit 2. It is taken only while the lock file reads `server`. With the server stopped, `restactd checkpoint` copies the store itself and needs no variable. |
| `RESTACT_ADMIN_REOWN` | *(unset — endpoint OFF)* | Enables the operator ownership recovery, `POST /admin/reown`: a comma-separated list of **`sub:<id>` matchers only**. The route is on only when the value is non-empty, every token is a `sub:` matcher, none is `sub:anonymous`, and authentication is configured; anything else (`public`, `role:`, `group:`, `scope:`, `claim:`, `owner`, `prop:`, an unparseable token, or an open host) leaves it off and prints a boot `warning:` line. On, the boot prints `admin reown: on for [sub:…] (POST /admin/reown; X-Restact-Operator-Exempt for direct creates and accessor writes)`; off, `admin reown: off (…)`. Off → the route answers `404` and discovery omits `admin-reown`. Name a **dedicated operator subject**: a full bearer minted under that subject (for example a plugin's minted user bearer) carries the same power; only delegated and path-scoped tokens are refused. The same subjects may send `X-Restact-Operator-Exempt` on a direct request (next row). Without the route, or with the server stopped, `restactd reown` is the offline fallback and needs none of this ([Move ownership offline](operate/storage.md#move-ownership-offline)). |
| `X-Restact-Operator-Exempt` (request header) | *(none)* | A comma-separated list that one of the `RESTACT_ADMIN_REOWN` subjects sends with a request of their own. `ancestor-claim` lets them create an object above another principal's object or verb definition. `run-accessor` and `skip-accessor` answer the [accessor question on an operator's object write](http-api.md#an-operators-object-write-and-accessor-verbs) and give no such exemption. Other entries are ignored. A caller who is not a listed subject gets no exemption. The exemption is honoured only on a direct request: a delegated token, a path-scoped sub-token and the bridge's tool calls get no exemption, even when they send the header, and a write made by a verb, an accessor or a lifecycle hook is never exempt, whoever triggered it. The boot prints `operator exemption: [sub:…] (RESTACT_ADMIN_REOWN)` or `none (RESTACT_ADMIN_REOWN unset)`. An exempt write is logged. An orphan definition still refuses: one whose anchor object is absent or owned by someone other than the definition's owner. |
| `RESTACT_ANCESTRY_GUARD` | *(internal)* | The host passes `off`, `objects` or `coupled` to isolation workers. Leave this variable unset. Authentication activates the guard and advertises `ancestor-creation-guard`. The host checks descendants for objects owned by other principals. Under `strict` binding it also checks uploaded verb definitions anchored at or below the proposed path. A conflict or an inconclusive check at the 10,000-entry limit blocks creation with `409 ancestor-claim`. The startup log reports `ancestor-creation guard: on (…)` or `off (…)`. See the operator exemption above. |
| `RESTACT_OBJECT_BINDING` (worker) | *(internal)* | Set by the host on isolation workers to the resolved value of `RESTACT_OBJECT_BINDING`; the operator's value is not passed through, and a worker without a valid value refuses to start. |
| `RESTACT_WORKER_DUMPABLE` | *(internal)* | Set to `1` by the host on its isolation workers only when `RESTACT_PARENT_DUMPABLE` is set to a true value, so the debugging opt-out covers them; the host removes any inherited value. Never set it by hand. |
| `RESTACT_CHECKPOINT_DIR` | `<data-dir>/snapshots` for filesystem stores, `<system-temp>/restact-snapshots` for in-memory stores | An in-memory checkpoint writes a diagnostic `memstore.json` dump that cannot be restored. A snapshot of a filesystem store has the data directory's shape, the store under `store/` and `webhook-replay.log` beside it (`restactd restore --from <snapshot>` replaces a stopped host's store with one). A destination inside the store directory is refused. Survives `POST /admin/reset`. `restactd checkpoint` reads it with the same default, and without `--out` writes there with the same naming and `RESTACT_CHECKPOINT_KEEP` retention. A copy is written into `.partial-<name>` and renamed once it is stamped and flushed, so a `checkpoint-*` directory is always whole; a filesystem-store server removes leftover `.partial-*` directories at boot, and the offline command at its next run. Give each host a separate directory so retention on one host cannot prune another host’s snapshots. |
| `RESTACT_CHECKPOINT_INTERVAL_SECS` | *(unset — no loop)* | A positive whole number enables automatic checkpoints, with a minimum interval of 30 seconds. Zero or an invalid value disables the timer. The timer works independently of `POST /admin/checkpoint` and advertises `admin-checkpoint` even if the endpoint is off. PostgreSQL does not support checkpoints and never advertises the token. On shutdown the host waits for any copy in progress to finish. |
| `RESTACT_CHECKPOINT_KEEP` | `8` | Retention: keep the newest N `checkpoint-*` snapshots, pruning older ones after each run. `0` = keep everything. |

### Seeding and runners

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_SEED_DIRS` | *(unset)* | A `PATH`-style list (`:`) of directories to seed at startup, each holding a `restact-seed.json` manifest that names verbs (`.wasm`, `.js` or `.py` modules) and objects (members and text files) to write as the anonymous owner. Unset or empty seeds nothing, in every layout. An empty element, a missing or non-directory element, a duplicate directory (after canonicalisation), a directory with no manifest and any entry that fails the HTTP plane's own checks refuse boot (exit 1), naming the directory and the entry, before anything is written. Files are read through the directory only: a path with `..` or a symlink that leaves it is refused, and the host never writes there. A relative path resolves against the working directory each time the list is read: at boot, at every `POST /admin/reset` and in `restactd audit`. An `optional` entry skips only a file that is missing; a file that exists but cannot be read refuses boot. The serving process and `restactd audit` read it; isolation workers never do. See [Seed content at startup](seeding.md). |
| `RESTACT_DEMO_NATIVE` | *(off)* | Set `1`/`true` to register demo **native verbs**: `sys:objects`, a function listing the caller's readable object paths via the native `query` capability (run-as-caller), negotiating `application/activity+json` vs `application/json` on `Accept`; `sys:query`, a native query verb; the accessor `notes/{id}:get`; the action `ctr/{id}:bump`; and the action pair `late/{id}:act` and `late/{id}:mark`, whose handler can sleep past its 500 ms wall before one effect, to exercise the wall. For exercising the native-verb path end-to-end (incl. under process isolation, which the worker inherits); the stock host registers no native verbs. The same switch also registers two demo custom routes, neither present on a default host: `GET /.well-known/demo-webfinger` and `POST /demo/egress`, which — unlike the inert read routes — performs a **credentialed** outbound call on the caller's own principal (see [Mediated egress](#mediated-egress)). |
| `RESTACT_JS_RUNNER_WASM` | installed: `<share>/runners/js_runner.wasm`; checkout: `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm` | The shared QuickJS runner component for the `text/javascript` tier. Unset or empty uses the layout's default: an installed layout (the executable's directory has a sibling `share/restactd/`) looks only under that share directory and never in the working directory, and a checkout looks under the working directory. `off` (any case) turns the tier off. Any other value is that path only, with no fallback, and an explicit path that cannot be registered (missing, unreadable, not a valid component, or failing the sha256 pin) logs a warning naming this variable and withdraws the tier, even if an earlier boot stored a runner. With the tier off or withdrawn, or no runner found, a host that does not require the tier (`RESTACT_REQUIRE_SCRIPT_TIERS`) starts **without** the JavaScript tier (discovery omits it; an upload with `?lang=text/javascript` returns `415`); verbs already deployed keep running. The boot prints `layout: installed (share …)` or `layout: checkout (cwd …)`, then `javascript: <path> sha256 <12 hex>…`, `javascript: off (<reason>)` when the tier is gone, or `javascript: stored runner kept (<reason>)` when the default-path runner is absent or cannot be registered, no pin is set, and the runner stored with an earlier verb still serves the tier. Built by `scripts/build-js-runner.sh`. The runner's own `RESTACT_JS_MAX_TICKS` (an interrupt-tick cap for embedders without wasm fuel) is not a host variable: restactd gives every guest an empty environment, so setting it on the host changes nothing; tune `RESTACT_MAX_VERB_FUEL` instead. |
| `RESTACT_JS_RUNNER_SHA` | *(unset)* | Optional sha256 **pin** for the JavaScript runner (the untrusted-JS TCB). If set, the runner's content hash must match or the host refuses to register it, and the JavaScript tier is withdrawn: discovery drops `text/javascript`, a new deploy or redeploy of it answers `415`, and verbs already deployed keep their runner and still run; unset → register whatever is at the path and print its sha to pin. A release build bakes in the hash of the runners it ships with (`RESTACT_BUILD_{JS,PY}_RUNNER_SHA`); that hash applies to whichever file is chosen unless this variable names another, so a swapped runner leaves the tier off (the warning says which two variables run a different runner). |
| `RESTACT_PY_RUNNER_WASM` | installed: `<share>/runners/py_runner.wasm`; checkout: `examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm` | The shared monty runner component for the `text/x-python` tier, looked up like `RESTACT_JS_RUNNER_WASM` (layout default, `off`, or an explicit path with no fallback; an explicit path that cannot be registered withdraws the tier). With the tier off or withdrawn, or no runner found, a host that does not require the tier (`RESTACT_REQUIRE_SCRIPT_TIERS`) starts **without** the Python tier (discovery omits it; an upload with `?lang=text/x-python` returns `415`); verbs already deployed keep running. The boot line is `python: <path> sha256 <12 hex>…`, `python: off (<reason>)` when the tier is gone, or `python: stored runner kept (<reason>)` as for JavaScript. Built by `scripts/build-py-runner.sh`. |
| `RESTACT_PY_RUNNER_SHA` | *(unset)* | Optional sha256 **pin** for the Python runner (the untrusted-Python TCB). If set, the runner's content hash must match or the host refuses to register it, and the Python tier is withdrawn: discovery drops `text/x-python`, a new deploy or redeploy of it answers `415`, and verbs already deployed keep their runner and still run; unset → register whatever is at the path and print its sha to pin. A release build bakes in the hash of the runners it ships with (`RESTACT_BUILD_{JS,PY}_RUNNER_SHA`); that hash applies to whichever file is chosen unless this variable names another, so a swapped runner leaves the tier off (the warning says which two variables run a different runner). |
| `RESTACT_REQUIRE_SCRIPT_TIERS` | *(unset: none required)* | The script tiers this server must not start without: a comma-separated list of `js` and `python`. Spaces around a name and repeats are fine; any other name, or an empty entry, refuses boot. Unset or blank requires nothing. When a listed tier's runner does not register from its file at this boot, the server exits with status 1 and a `fatal:` line that gives the reason: the tier is `off`, the file is missing or unreadable, its hash is not the pinned one, it is not a valid component, or it did not compile within the limit. A runner kept from an earlier boot (`stored runner kept`) does not count. The check runs after both runners were tried and before any seed is written. It runs only at boot: a runner that cannot be registered during `POST /admin/reset` stays a warning, and the server keeps running. A program that embeds restactd can require a tier with `HostBuilder::require_script_tier`; the server then requires what either one names. |

> [!NOTE]
> Verbs are authored in `text/javascript` (interpreted by the shared QuickJS runner located by
> `RESTACT_JS_RUNNER_WASM`, built with `scripts/build-js-runner.sh`), `text/x-python`, or as
> `application/wasm`. An upload with `?lang=text/x-assemblyscript` returns `415`
> (`unsupported-language`).

## Build-time variables

These are read by the build, never by the running server.

| Variable | Effect |
|---|---|
| `RESTACT_BUILD_COMMIT` | The commit `restactd --version` and the first boot line report. 7 to 40 lowercase hex digits, optionally followed by `-dirty`; the build keeps the first 12 digits and fails on any other value. Set it when building where git history is not available, such as the Docker build (`make docker-build` passes it; by hand, `--build-arg RESTACT_BUILD_COMMIT=$(git rev-parse --short=12 HEAD)`). Unset, the build reads the commit from the crate's packaging data (`.cargo_vcs_info.json`, as in a build from crates.io), then from git in any profile; with neither it reports `commit=unknown`. |
| `RESTACT_RELEASE_VERSION` | The version `restactd --version` and the first boot line report. Unset or empty, the version is `dev`, except in a crate built from crates.io (it has `.cargo_vcs_info.json`), which reports its crate version. A release build sets it to the tag without its `v` (`0.1.0`, `0.1.0-rc.1`); the build fails unless it is `MAJOR.MINOR.PATCH` with an optional `-prerelease` and equals the workspace version in the root `Cargo.toml`, so a tag cannot ship a binary that reports another version. The Docker build takes it as `--build-arg RESTACT_RELEASE_VERSION=<version>`; the release workflow (`.github/workflows/release.yml`) sets it from the tag for the binaries it builds. |
| `RESTACT_BUILD_JS_RUNNER_SHA` | The sha256 of the JavaScript runner a release build trusts. 64 lowercase hex digits; the build fails on any other value, and unless `RESTACT_BUILD_PY_RUNNER_SHA` is set too. Unset or empty, the build has no baked pin (source builds, `cargo install`). A stamped build adds `js-runner=<hash>` to the `--version` line and checks every JavaScript runner it loads against it, unless `RESTACT_JS_RUNNER_SHA` names a different hash. |
| `RESTACT_BUILD_PY_RUNNER_SHA` | The same for the Python runner: 64 lowercase hex digits, set together with `RESTACT_BUILD_JS_RUNNER_SHA` or not at all. A stamped build adds `py-runner=<hash>` to the `--version` line. |

## Security

> [!WARNING]
> **Without authentication, everyone shares one identity.**
>
> If you configure none of HS256, OIDC or a trusted identity header, every caller is
> `anonymous`. Anyone who can reach the host can deploy verbs and replace, change the policy of
> or delete verbs owned by `anonymous`. Use this mode only for local development on loopback.
> Before exposing the host, [configure authentication](#authentication--authorization).

The threat model is **untrusted, possibly malicious uploads from day one**. The defenses, layered:

- **Sandbox.** WASI 0.2 components with no ambient authority; a verb reaches only what its WIT
  world imports. No world offers `wasi:sockets`, and `wasi:filesystem` is linked with no directories. Disallowed imports are rejected at
  upload (`403`).
- **The host serves no website.** Every path it does not route answers the one `404`, and it serves no file. Runner components and relative seed directories are loaded from the working directory.
- **Resource limits.** Epoch (wall-clock → `504`), fuel (CPU → `429`), memory (`507`) on every
  invocation, on both executor backends. The wall is checked at epoch ticks (10 ms) while guest code runs, so a
  verb can run one tick plus scheduling delay past it, and past that for as long as a host call already running at
  the wall takes (an `llm.complete` is cut to the frame's time left, but not its DNS lookup). A host call the verb
  starts after the wall is refused and takes no effect, and the request still ends `504`. Under
  `RESTACT_ISOLATION=process` the worker stops guest code at the wall the same way, but the parent kills it only
  at `RESTACT_WORKER_TIMEOUT_MS` (30 s by default), and a commit request the worker has made moves that kill
  later (5 s each, 10 s in total). A worker stuck in a host call can therefore run to the worker timeout plus up to
  10 s.
- **Host and origin checks.** Every request's `Host` must be a loopback name or listed in
  `RESTACT_ALLOWED_HOSTS`, which stops DNS-rebinding pages from reaching a local host; a non-loopback
  bind without that list refuses to start. So does a non-loopback bind with no authentication
  configured, unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set. A browser `POST`/`PUT`/`PATCH`/`DELETE`, and any `/mcp`
  request, from another origin is refused unless `RESTACT_CORS_ALLOW_ORIGIN` admits it, which stops
  cross-site request forgery through a cookie-session proxy or against an open host.
- **Authorization.** By default a verb acts as its caller. For a verb deployed with
  `runs_as=owner`, the host checks the caller's execute permission first, then uses the owner's
  subject alone for access checks. Review which operations that exposes before sharing the verb.
  See [Identity and authority](concepts/identity-and-authority.md#running-as-the-owner).
- **Anonymous mutation.** Once ANY auth is configured (`RESTACT_JWT_SECRET`, the
  `RESTACT_OIDC_*` set or `RESTACT_TRUSTED_IDENTITY_HEADER`), an anonymous caller may not mutate:
  deploy, `:verb` management writes and data-plane `PUT`/`PATCH`/`DELETE` answer `401`. Reads and
  execute-policy-gated action invocation stay open. With no auth configured the deployment is
  intentionally open.
- **Quotas.** Per-tenant fuel/call caps, fail-closed — lifetime cumulative, or a per-window
  budget with `RESTACT_QUOTA_WINDOW_SECS`. `RESTACT_QUOTA_OBJECTS` caps the objects each owner
  holds and `RESTACT_QUOTA_VERBS` the verbs each owner has deployed; with no auth configured all
  callers share one anonymous count.
- **Composition safety.** Declared call graph, single shared budget, depth/fan-out/cycle bounds,
  attenuation.
- **Process isolation.** `RESTACT_ISOLATION=process` runs each request in a worker subprocess for
  cross-tenant memory isolation.
- **Admin surface is deny-by-default.** The operator clean-reset (`POST /admin/reset`)
  does not exist until `RESTACT_ADMIN_RESET` names who may trigger it; configuring `public` on an
  exposed host hands every visitor a wipe-the-world button — gate it on a role/subject in any
  multi-tenant deployment.
- **Log hygiene.** Every caller-, guest- and deployer-chosen value the host writes into a log line
  is escaped first, so a route, object path, principal label or a guest's own error text cannot
  forge a second line on stderr. Operator-configured URLs have credentials removed before they
  appear in a log line or error. See [Log hygiene](#log-hygiene) below.
- **OpenBao settings.** `RESTACT_SECRETS_URL` (feature `openbao`) must be the final
  address. Redirects are not followed, because every request carries the backend token in the
  `X-Vault-Token` header and a followed redirect would resend it to a host the configuration never
  named. Each call refuses any status outside its allowlist as a secrets-backend error: `resolve`
  and `ping` accept `200` only, `delete` and `put` accept `200` or `204`. A `404` means "not
  found" for `resolve` and "already purged" for `delete`. This is the same posture as
  `RESTACT_OIDC_JWKS_URL`. A plaintext `http://` `RESTACT_SECRETS_URL` to a non-loopback host boots with one
  `warning:` line naming the variable, the scheme and the host (never the query string or mount
  path). Userinfo (`user:password@`) in the URL is refused at boot, because the credential always
  comes from `RESTACT_SECRETS_TOKEN_FILE`. A query string or fragment is refused at boot too; both
  checks run on the raw string before it is parsed, so a value that does not parse cannot skip them.
  Every remaining error, warning and boot line that mentions the URL redacts a query string or
  fragment as well.

> [!WARNING]
> **A new object is private to its first writer.** Name its readers in `$policy.read` to share it, or
> let a folder share what is below it with `"inherit": ["read"]`. Undeclared properties follow the effective object policy. Declared properties may
> add ACL and `final` restrictions. Without authentication, everyone shares ownership of
> objects created by `anonymous` and everyone can read them. The host reserves the `@` and `$` namespaces, and
> shared properties aren't writable via the data plane; per-object size + `RESTACT_QUOTA_CALLS` bound
> growth. Verbs that emit `text/html` (e.g. `render-html`) render
> attacker-controlled data. Every verb response carries `nosniff` + a strict CSP, and a
> script-capable non-HTML type (`image/svg+xml`, `application/xhtml+xml`, any XML type) is also served
> as an attachment; still, don't serve such output same-origin with privileged cookies.

### Identity key

Pairwise caller identity derives each identifier from one 32-byte secret per store, shared by every node and worker over it. The host never prints it, and no HTTP path, log line or discovery field reaches it.

| Store | Key | Key id (not secret) |
|---|---|---|
| Filesystem | `<RESTACT_DATA_DIR>/identity.key`, beside `store/`, mode `0600`, owned by the server's user, exactly 32 bytes | `store/identity.key-id` |
| PostgreSQL | the `host_keys` row `identity` | the `host_keys` row `identity-id` |
| In memory | held in the process | held in the process |

The store also records the identity mode (`pairwise` or `real`) its data was written under: `store/identity.mode` beside the key id on the filesystem, a one-row table on PostgreSQL. A checkpoint carries it and `POST /admin/reset` keeps it.

The key id records which key the stored data was written under. A checkpoint carries the key id but **not the key**, so back the key up on its own, as you do `page-token.key` and the JWT secret; a PostgreSQL dump holds both rows. A boot over an empty store creates the key itself; `restactd identity-key create` makes one offline for a store that predates the feature ([The identity key](operate/storage.md#the-identity-key), [boot refusals](operate/troubleshooting.md#refuses-to-start-over-the-identity-key)). **Losing the key changes every pairwise identifier**: data a verb keyed by its caller's identifier stops matching its owner. `POST /admin/reset` keeps the key.

### Log hygiene

Escaping applies to every value a caller, a guest or a deployer can choose and the host writes into a
log line: routes, object paths, principal labels and a guest's own thrown error text. The escapers
cover ASCII control and newline bytes, the C1 control range (U+0080 to U+009F) and the Unicode line
breaks U+0085, U+2028 and U+2029, so one event is always one line. Unicode format characters (category
Cf: bidi controls, zero-width characters, the soft hyphen) are escaped too, because they reorder or hide
text in a log viewer. So are the other characters that are drawn as nothing or as a blank (the Hangul
fillers, the combining grapheme joiner, the Braille blank U+2800), because two values that look the same
in the log could otherwise differ. A variation selector is escaped unless it stands directly after a
visible non-ASCII character or is part of a keycap emoji. Non-ASCII white space such as U+00A0 and U+3000
passes through. Ordinary non-ASCII, other combining marks and
single-code-point emoji pass through unchanged; a ZWJ emoji sequence is split at each joiner, and a tag-sequence flag and a ZWNJ are escaped,
since all three are Cf. When an error embeds more than one
caller-controlled value (a governed-tree denial that names both the caller's path and an ancestor),
the whole rendered text is escaped as one unit. Secret and stored content is never quoted back.

Operator-configured URLs (`RESTACT_OIDC_JWKS_URL`, `RESTACT_SECRETS_URL`) have `user:password@` or
`user@` userinfo stripped before they appear in a boot line, an error or an OpenBao status message.
A value with no `@` prints unchanged. A value that fails to parse, or whose `@` does not introduce
real userinfo, prints as the fixed literal `<unparseable url>`, never any byte of the input. Otherwise
the userinfo is cut from the operator's own spelling and the result is checked against the parsed
URL, falling back to the same placeholder on any mismatch.

Two limits follow from this. An ordinary `@` outside the authority (`https://host/a@b`,
`?tenant=a@b`) looks like misplaced userinfo and also prints as `<unparseable url>`. And a credential
placed in the query string of `RESTACT_OIDC_JWKS_URL` prints unchanged, so keep credentials out of it.
`RESTACT_SECRETS_URL` is stricter: a query string or fragment is refused at boot and redacted
wherever the URL is printed.

Other diagnostics follow the same rule. A JWK's key material is never logged, only its kind
(`oct`, `OKP` or unrecognized). A corrupted on-disk object is reported by line and column, never by
quoting the record. A PostgreSQL row with the wrong shape reports one fixed message naming the row's
kind, for example `invalid deployments/object/registration record (schema mismatch)`.

A present but unparseable filesystem `deployments.json` or `registrations.json` is never read as
empty, because the next write would serialize an empty map over the file and destroy every earlier
record. `FsStore::open` refuses to load such a file and reports its path, the parse error category and
the line and column, with the remediation (restore from backup, or move the file aside to start with
no deployments or registrations). Each later deployment or registration write re-reads the manifest
first and refuses, leaving the file untouched, if it no longer parses. A missing file still means no
records. At boot, any failure to open `RESTACT_DATA_DIR` (an unwritable directory, a corrupt
`store/format.json`, a corrupt manifest, a `store/page-token.key` that is not a 32-byte regular file owned
by the server's user and readable and writable by the owner only, or, under `RESTACT_ISOLATION=process`, a `store/locks/stripe.key` that fails the same test) is a fatal refusal: one `fatal:`
line on stderr and exit `1`, never a fallback to an ephemeral store. The page-token key file is
hard-linked into place, so a data directory on a filesystem without hard links also refuses boot. A refused write on a running host answers `503` `unavailable`. For a bad `stripe.key` the `fatal:` line names the file; correct its mode or owner, or delete it while no restactd process on the directory is running, and the next boot creates a new one.

### Who may define a verb where

For a verb bound to an object, check the binding mode first. In `strict` mode, the
object must exist, you must own it and its effective `$policy.write` must admit you.
This applies both when you **create a verb** and when you **replace its code**.
The effective policy may come from a governing ancestor under `RESTACT_POLICY_INHERITANCE`.
A path-scoped credential cannot authorize the write.

| `RESTACT_OBJECT_BINDING` | Fresh route on an object you own | On someone else's object | On an object that doesn't exist |
|---|---|---|---|
| `implicit` (default without authentication) | allowed | allowed | allowed |
| `strict` (default with authentication) | allowed with object write permission, otherwise `403` | `403` if readable, otherwise `409 object-binding` | `409 object-binding` |

In both modes, the first deployer owns the verb. A replacement through `POST /act/modules`
at an existing exact route, or `PUT …/code` on a definition stored there, also requires the verb's `write` permission. Where the verb is only inherited, `PUT …/code` [creates the caller's own definition](http-api.md#overriding-an-inherited-verb).
When a non-owner replaces code, the owner and policy stay the same. For that caller,
passing `exec` returns `400` and requesting `runs_as=owner` returns `403`. Only the verb owner can replace code
for a `runs_as=owner` verb, a lifecycle hook, a webhook with verification or a verb with
the `invoker` grant. Changing the policy or deleting the verb normally requires the verb
owner's `manage` authority. The operator exception for root routes is described below.

Strict binding also checks object ownership and write permission on changes to a verb's
policy or property declarations and on deletion. A rollback to the route's own history
skips just these two object checks. The object must still exist and the same verb permissions
apply as for replacing code; a caller they refuse who may not read the object gets the
`409` `object-binding` of an absent object. If the host cannot read a required record or resolve a required
policy, it returns `503`.

**Wildcard routes are covered too.** Under strict binding, the host checks the deepest **concrete
ancestor**, the literal prefix up to the first wildcard. Both `ws/{id}:pageView` and
`ws/{id}/pages/{id}/blocks/{id}:cellView` require ownership of `ws` and permission to write it. A route with a *leading*
wildcard (`{id}:v`) owns no object at all and is refused (`409`) under `strict`; a truly
unbound service-root verb (`:bulkPing`) binds to root, so the ownership gate does not apply to it.
Root scope has its own rule, below.

**With authentication enabled, only operators can deploy at root scope.** Root scope is the unbound service root (`:bulkPing`, `:get`) or a leading-wildcard route
(`{id}:get`). A verb bound there is reachable from every object on the host. A reserved
representation accessor (`get`, `list`, `create`, `update`, `set`, `delete`) bound there answers every
bare data-plane request that has no more specific accessor, and by default runs with the *caller's* authority,
so any principal able to plant one could read, or rewrite as another user, every object on the host.
Whenever auth is configured, in **every** binding mode (`implicit` included), `POST /act/modules`,
`PUT :verb/code` and `POST :verb/rollback` on a root-scope route answer `403` unless the caller
is a subject named by a `sub:<id>` entry of `RESTACT_ADMIN_RESET` (the operator; a path-scoped sub-token never qualifies, and a `role:`, `group:`, `scope:`, `claim:` or `public` entry never makes a caller the operator: those admit `/admin/reset` only). The rule
covers any verb name, the lifecycle hooks (`onCreate`, `onChange`, `onDelete`) included: a root hook
sees every creation's path and creator. With no `sub:` entry in the list nobody may deploy one. A verb
bound to an object the caller owns is unaffected, as is an anonymous-open host (no auth). The `403` is decided from the route and the credential alone, so it is the same whether or not a verb is already defined there.

Three companion rules close the same hole. (1) **Root scope is the registry's own parse**: an object
path must be canonical on `POST /act/modules` and on every `:verb/<prop>` route, so a path with an
empty segment or a leading or trailing `/` (`/:get`, `//:get`, `/{id}:get`, `%2F:get`, `a//b:zap`) is
`400 invalid-input` for every caller, the operator included; those spellings would otherwise alias root scope
and dodge the gate under `implicit` binding. `/a/:x` is not such a path: it is rewritten to `/a:x` first, and a
leading `:verb` or one after an empty segment (`/:get`, `//:get`) is never joined, so those stay refused. (2) **`PUT :verb/props` at root scope is operator-only**
(`403` for everyone else on an auth-on host): a declared property's ACL is resolved registry-wide, so a
declaration on a root-scope verb would reshape every object's reads and writes: a property ACL only narrows an object's own policy, but it can still hide a member, wedge it `final` or inject a default everywhere.
(3) **The operator may remove any root-scope verb**: on an auth-on host `DELETE /act/:get/code` (and
likewise any other root-scope route) by a `sub:` operator of `RESTACT_ADMIN_RESET` succeeds even when the
operator does not own the verb; everyone else is unchanged. This is the clean-up for a registration
planted earlier; `/admin/reset` wipes the whole host and is not the remedy. The specification permits this removal:
a server may let an operator subject remove a verb at root scope without that verb's `write` authority,
because removal introduces no code. **A delegated request is never the operator**, even when its grant's subject is a root-scope operator: it is an ordinary caller at the four operator paths (deploy via `POST /act/modules`, `PUT :verb/code` and rollback, root `PUT :verb/props`, and the operator root `DELETE`). To find a planted root-scope verb,
read the verbs listed in discovery (`GET …/meta` answers `403` to the operator on a verb it does not
own, so it cannot be used for this). Deployments are stored under their canonical route (an empty segment
is dropped and every `{name}` is spelled `{id}`). A server that finds a record stored under a non-canonical spelling, with or without a row already under the canonical
spelling, refuses to boot, names the route and leaves the store untouched. To switch a planted registration off while you remove it,
`RESTACT_ACCESSOR_DISPATCH=off` disables accessor dispatch entirely and `RESTACT_LIFECYCLE_HOOKS=off`
disables lifecycle hooks (`RESTACT_ACCESSOR_DISPATCH=off` does not stop hooks).

Seed your collection roots (`ws` for `ws/{id}:…`) with an operator credential before users can reach the port. The first writer owns a root that does not exist yet, and the owner of a root may define verbs that resolve on every entity beneath it.

Three consequences to plan for before switching a live deployment to `strict`:

1. `strict` refuses a deploy onto an object that does not exist yet — **create the object first** (a separate `PUT`; no deploy creates one).
2. The host checks both `$owner` and the effective `$policy.write`. Sharing write access
   with another principal leaves the ownership requirement in place.
3. Creating an object under an existing collection root accepts that root owner's verbs, accessors and
   hooks for it. A create that would sit above objects or verb definitions owned by someone else is
   refused `409` (`ancestor-claim`) unless one of the `RESTACT_ADMIN_REOWN` subjects makes it directly
   with `X-Restact-Operator-Exempt: ancestor-claim`.

An object's owner may deploy a more specific verb that takes precedence over an inherited one on that
object. By default verbs run as the caller, so a visitor who invokes a verb on someone else's object runs code that
object's owner chose, with the visitor's authority. Deploying the inherited verb with `?runs_as=owner`
does not change this, because the owner's verb is a separate definition. Treat verb output as untrusted
at the client. A visitor who only needs to read can use a short-lived read-only
[path-scoped token](http-api.md#schedules-subscriptions-and-tokens) where the host offers one: it reads
the stored representation and never runs a verb or an accessor.

## Production checklist

Before exposing a host beyond localhost:

- [ ] **Caller identity setting decided before verbs store data.** Leave `RESTACT_IDENTITY_DISCLOSE_REAL` off (verbs see pairwise identifiers) or turn it on deliberately; changing it later changes every identifier verbs have stored. The [identity key](#identity-key) is backed up apart from checkpoints, and `RESTACT_IDENTITY_CLAIMS` lists only claims that do not identify a person across owners.
- [ ] At least one [authentication method](#authentication--authorization) enabled and tested with a valid credential and an anonymous request.
- [ ] If using `RESTACT_TRUSTED_IDENTITY_HEADER`: restact is reachable *only* through the trusted
      proxy, and that proxy **removes the client's copy of every trusted header (identity, roles,
      groups, scopes) before setting its own** (otherwise a client can forge any of them; appending
      is not enough). Prefer `RESTACT_OIDC_*` for a cryptographically-verified
      forwarded token where you can — it needs no such reachability assumption.
- [ ] If using OIDC, set `RESTACT_OIDC_ISSUER`, `RESTACT_OIDC_JWKS_URL` and `RESTACT_OIDC_AUDIENCE`.
      Match the audience your provider issues for restactd. Allow outbound HTTPS to the host and
      port in `RESTACT_OIDC_JWKS_URL`. Confirm the startup message
      `auth: OIDC/JWKS verification enabled …` and test a token.
- [ ] Every `$policy` with `"inherit": ["read"]` names only people who may read everything below it, and the top-level
      folders belong to the operator. Verify access as
      a second principal. Set `RESTACT_QUOTA_CALLS` to bound data-plane writes.
- [ ] `RESTACT_OBJECT_BINDING` left at its authenticated-host default `strict` on any host where more than one
      principal deploys verbs — do not override it with `implicit`, which lets any authenticated caller
      define a verb at any not-yet-registered route, including under another principal's object
      paths ([Who may define a verb where](#who-may-define-a-verb-where)). With it set: every
      **collection root** a wildcard-rooted verb binds to (`ws` for `ws/{id}:…`) is created,
      credentialed, **before** the host is reachable by users — roots are first-writer-owns.
- [ ] `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL` set (a durable store; process isolation needs one of them).
- [ ] `RESTACT_ISOLATION=process` for cross-tenant memory isolation.
- [ ] `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` set (denial-of-wallet defense), plus
      `RESTACT_QUOTA_WINDOW_SECS` on any long-running host — without it the caps are lifetime
      cumulative and every active tenant eventually trips permanently.
- [ ] `RESTACT_QUOTA_OBJECTS` set (for example `10000`) when the deployment accepts writes from
      untrusted principals. It needs authentication to be per-user; without it all callers share one count.
- [ ] `RESTACT_QUOTA_VERBS` set (for example `200`) when untrusted principals or agents can deploy verbs.
- [ ] `RESTACT_REQUEST_TIMEOUT_MS` / `RESTACT_MAX_INFLIGHT` / `RESTACT_MAX_INFLIGHT_BODY_BYTES` /
      `RESTACT_WORKER_TIMEOUT_MS` reviewed for your load (the body budget bounds buffered upload memory), and the two `_ANONYMOUS` shares if most of your traffic is unauthenticated.
- [ ] `RESTACT_MAX_CONNECTIONS` at least `RESTACT_MAX_SSE_STREAMS` + `RESTACT_MAX_INFLIGHT` + the idle connections your proxy keeps
      open, and `RESTACT_HEADER_READ_TIMEOUT_MS` above the idle timeout of any proxy or load balancer in front.
- [ ] `RESTACT_BIND` set deliberately, behind TLS termination.
- [ ] `RESTACT_ALLOWED_HOSTS` lists exactly the names clients use (the public name behind a
      proxy, plus any in-cluster service name). Avoid `*` unless the proxy in front pins `Host`.
- [ ] With `RESTACT_MCP` behind a TLS proxy, `RESTACT_PUBLIC_ORIGIN` names the origin clients use (`https://restact.example.com`),
      so a blob resource uri is not written as `http://<internal Host>`.
- [ ] The management plane is reachable only by trusted principals (policy review).
- [ ] **If running active-active (`RESTACT_DATABASE_URL`):** the DB link is encrypted
      (`sslmode=verify-full` with a CA, **not** `RESTACT_PG_ALLOW_PLAINTEXT`); `/readyz` is wired
      as the orchestrator **readiness** probe (it does a `SELECT 1`, so a node whose DB link is down
      is drained) and the static `/healthz` as **liveness**; Postgres `max_connections` ≥ N ×
      (`RESTACT_PG_POOL_SIZE` + `RESTACT_PG_LOCK_POOL_SIZE` + a few LISTEN conns + one for the list of refused subjects), plus up to
      `RESTACT_MAX_WASM_INFLIGHT` worker conns under process isolation; a large cluster is fronted by
      PgBouncer in **session** mode (transaction mode breaks the session advisory locks).

## Examples

```sh
# Local demo (default): open, ephemeral, localhost only.
cargo run -p restactd

# Durable + authenticated, still localhost.
SECRET=$(openssl rand -base64 48)   # keep it: restactd token mint needs the same value
RESTACT_DATA_DIR=./data RESTACT_JWT_SECRET="$SECRET" cargo run -p restactd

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
# reachable solely through that proxy, and the proxy removes the client's copies of
# both headers below before setting its own (appending is not enough).
# The proxy forwards the public Host, so list it.
RESTACT_BIND=127.0.0.1:8080 \
RESTACT_ALLOWED_HOSTS=restact.example.com \
RESTACT_TRUSTED_IDENTITY_HEADER=X-Auth-Request-Email \
RESTACT_TRUSTED_ROLES_HEADER=X-Auth-Request-Groups \
RESTACT_DATA_DIR=/var/lib/restact \
  cargo run -p restactd --release

# Cryptographically verified OIDC tokens (vendor-neutral).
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

# Active-active: N nodes behind a load balancer sharing one PostgreSQL.
# Needs a binary built with the `postgres` feature. Wire /readyz as the readiness probe.
RESTACT_BIND=0.0.0.0:8080 \
RESTACT_ALLOWED_HOSTS=restact.example.com,restact.internal \
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_DATABASE_URL="postgres://user:pass@db.internal:5432/restact?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem" \
RESTACT_ISOLATION=process \
RESTACT_QUOTA_FUEL=1000000000 RESTACT_QUOTA_CALLS=10000 RESTACT_QUOTA_WINDOW_SECS=86400 \
  cargo run -p restactd --release --features postgres
```

To try a two-node cluster locally, use [`docker-compose.postgres.yml`](../docker-compose.postgres.yml).
Run `docker compose -f docker-compose.postgres.yml up --build`. Node A listens on `:8080` and
node B on `:8081`. Both use the same PostgreSQL database.

### Container

The [`Dockerfile`](../Dockerfile) image already sets `RESTACT_BIND=0.0.0.0:8080`,
`RESTACT_DATA_DIR=/data` and `RESTACT_ALLOWED_HOSTS=localhost`, so it answers at
`http://localhost:8080` and refuses any other `Host` until you set the names clients use. It sets
no authentication, so it refuses to start until you [enable authentication](#authentication--authorization) or pass
`RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` to try it on your own machine. Pass any
other variable with `-e` and persist `/data` with a volume. Pull a
[released image](operate/docker.md#released-images) or build one from a checkout
(`make docker-build IMAGE=restactd`; see [Development → Docker](development.md#docker)).

```sh
# Durable + authenticated + process isolation, mapped to host port 8080.
docker run -d -p 8080:8080 \
  -e RESTACT_ALLOWED_HOSTS=restact.example.com \
  -e RESTACT_JWT_SECRET="$SECRET" \
  -e RESTACT_ISOLATION=process \
  -e RESTACT_QUOTA_FUEL=1000000000 -e RESTACT_QUOTA_CALLS=10000 -e RESTACT_QUOTA_WINDOW_SECS=86400 \
  -v restact-data:/data \
  restactd:dev
```

> A **bind-mounted** data dir (`-v ./data:/data`), or a named volume that already holds files owned by
> another uid, must be writable by the image's non-root user (uid 65532), or the container **refuses to boot** (an
> unwritable `RESTACT_DATA_DIR` is a fatal error, never a silent fallback to in-memory). A
> fresh, empty **named volume** (`-v restact-data:/data`, as above) gets the right ownership automatically.
> Fix the others as in [Run with Docker](operate/docker.md#run-it).
