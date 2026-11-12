# RESTACT_* configuration cheatsheet

Every environment variable, grouped by concern, with its default and one-line effect. Compressed
faithfully from `docs/configuration.md`. All config is via env vars; an embedded host reads the
same set.

## Core / storage

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_BIND` | `127.0.0.1:8080` | Bind address. `0.0.0.0:8080` to expose — **only with auth on**. A non-loopback bind also needs `RESTACT_ALLOWED_HOSTS`, and auth or `RESTACT_ALLOW_UNAUTHENTICATED_BIND`, or boot is refused (ADR-0117). Use an IP literal; a name that resolves to several addresses (`localhost` on dual-stack) is refused. |
| `RESTACT_ALLOWED_HOSTS` | *(unset)* | `Host` names served beyond the always-allowed `localhost`/`127.0.0.1`/`[::1]` (comma list of names or IP literals, IPv6 bracketed, any port). Any other `Host` → `403 forbidden` on every route and `/mcp` (not `/healthz`/`/readyz`); the DNS-rebinding defense. Entries with a port/scheme/path/wildcard are a boot error; `*` alone disables the check (boot warning). **Required** when `RESTACT_BIND` is non-loopback. The image sets `localhost`. Behind a proxy that forwards the public `Host`, list that name. |
| `RESTACT_ALLOW_UNAUTHENTICATED_BIND` | off | `1`/`true` lets a host with **no auth** configured (no JWT secret, OIDC set or trusted header) bind non-loopback; boots with a warning. Without it that boot is refused. No effect on loopback or with auth on. The image does **not** set it; `make docker-run` passes it only for a loopback `PORT`, and the compose demos pass it. Never set it in production. |
| `RESTACT_DATA_DIR` | *(unset)* | Durable content-addressed FsStore at this path. Absent → in-memory, ephemeral (lost on restart). Set but unopenable/corrupt (unwritable dir, a corrupt manifest, or a `page-token.key` that is not a 32-byte owner-only regular file owned by the server user) → **fatal boot refusal, exit 1** — never a silent fallback. The key file is hard-linked into place, so a data dir on a filesystem without hard links also refuses boot. One server per directory: an exclusive lock on `<data-dir>/locks/data-dir.lock`; a second host on it is a fatal boot refusal (exit 1), and a filesystem that cannot lock only warns (under `RESTACT_ISOLATION=process` it refuses boot). A `RESTORE-IN-PROGRESS.json` in the directory also refuses boot. |
| `RESTACT_DATABASE_URL` | *(unset)* | PostgreSQL active-active backend. Precedence over `RESTACT_DATA_DIR`. Needs `--features postgres` (a binary without it refuses to start). Bad URL is fatal. Every connection runs at `READ COMMITTED`, whatever the database or role default. |
| `RESTACT_OPENAPI_SPEC` | *(unset)* | Path to an operator-authored OpenAPI 3.1 base document (ADR-0055) that `GET /openapi.json` merges with the live generated parts — `x-restact` + each verb's descriptor always stay live, the base is the only source of data-plane documentation. `.yaml`/`.yml` parses as YAML, else JSON. Bad file is fatal. |
| `RESTACT_SITE_DIR` | `site` | Directory the static site + playground read from when on; the example-verb bootstrap also reads `RESTACT_SITE_DIR/examples` in every mode. |
| `RESTACT_BUILTIN_SITE` | *(unset)* | Stock binary only. `1`/`true` → mount the built-in site + `repo_doc` in-repo-docs fallback (ADR-0106). **Off by default** (repo_doc is a working-directory disclosure). No effect on an embedding binary — use `HostBuilder::with_builtin_site()` there instead. |
| `RESTACT_CORS_ALLOW_ORIGIN` | *(unset)* | Unset/empty → CORS off (same-origin). An exact origin / comma list / `*` → emit `Access-Control-*` + answer preflight. Methods GET/POST/PUT/PATCH/DELETE/OPTIONS; request headers `authorization`/`content-type`/`idempotency-key`/`if-match`/`if-none-match`/`prefer`/`last-event-id`; exposes `etag`/`location`/`restact-read-set`/`restact-read-set-coarse`/`restact-warning`. A configured origin list also admits `Origin: null` for a path-scoped sub-token's cross-origin read. No credentials reflected (bearer auth, not cookies), so `*` is legal. The same list gates browser cross-origin `POST`/`PUT`/`PATCH`/`DELETE` and, while `RESTACT_MCP` mounts the facet, every `/mcp` request (ADR-0117 D3): refused (`403`) unless the origin is listed, or this is `*` and the request needed a preflight (a non-simple `Content-Type` such as JSON, or a non-POST method; an `Authorization` header does not count); a cross-site form/`text/plain` POST is refused even under `*`. Clients sending no `Origin` are unaffected. |

## Authentication (ordered chain: trusted header → OIDC → HS256 → anonymous)

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_JWT_SECRET` | *(unset)* | Enable HS256 bearer auth. **Absent → anonymous-only (open); set but empty, non-Unicode or shorter than 32 bytes refuses boot.** The subject `anonymous` is reserved: a credential carrying it is 401 on every path. |
| `RESTACT_TRUSTED_IDENTITY_HEADER` | *(unset)* | Enable trusted forwarded-identity (no signature). Header → `Principal.subject`. **Only safe when restact is reachable solely via a proxy that removes the client's copies of every trusted header (identity, roles, groups, scopes) and sets its own; appending is not enough.** |
| `RESTACT_TRUSTED_ROLES_HEADER` / `_SCOPES_HEADER` / `_GROUPS_HEADER` | *(unset)* | Optional: forwarded roles / scopes / groups. Need `RESTACT_TRUSTED_IDENTITY_HEADER`; set without it, boot is refused. |
| `RESTACT_RESERVED_SUBJECT_PREFIXES` | *(unset)* | Comma-separated subject prefixes (e.g. `agent:`) that OIDC and the trusted header may never produce (`401`); HS256 bearers may use them. End each with its separator. A bad entry refuses boot. |
| `RESTACT_EXTERNAL_SUBJECT_ALLOW` | *(unset)* | `colon` and/or `whitespace`: relax the default refusal of `:` and whitespace in OIDC / trusted-header subjects (set `colon` for workload issuers such as GitHub Actions, Kubernetes, SPIFFE). Control and format characters are always refused; reserved prefixes still apply. Unknown token refuses boot. |
| `RESTACT_OIDC_ISSUER` / `_JWKS_URL` / `_AUDIENCE` | *(unset)* | Enable OIDC/JWKS RS256/ES256 verification — **all three required together** (any `RESTACT_OIDC_*` set, even empty, without all three non-blank refuses boot). JWKS must be HTTPS (plaintext `http://` only to loopback; otherwise boot is refused) and must be the **final address** — redirects are never followed and any non-200 fails closed; audience mandatory; alg pinned from the JWK; iss/aud/exp/nbf/iat fail-closed. Falls through to HS256 on failure. |
| `RESTACT_OIDC_JWT_HEADER` | `Authorization` | Header carrying the JWT (`Bearer ` stripped). |
| `RESTACT_OIDC_SUBJECT_CLAIM` | `sub` | Claim → `Principal.subject`. |
| `RESTACT_OIDC_JWKS_TTL_SECS` | `3600` | JWKS cache TTL; a non-numeric value refuses boot. Keep below the issuer's key-rotation cadence. |

**M3 posture:** once ANY auth is configured, an anonymous caller may not MUTATE (deploy,
management writes, data-plane PUT/PATCH/DELETE → `401`); reads + public action invocation stay open.
An anonymous caller then also owns no async operations, schedules or subscriptions (`respond-async`
ignored, lists empty, item `404`).
OIDC requires **outbound HTTPS to the JWKS host on 443** (a blocked fetch fails closed → all OIDC
tokens `401`).

## Isolation

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ISOLATION` | *(unset)* | `process` = per-request worker isolation. **Requires `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`**; without one the host exits 1 at boot. On a filesystem store, `locks/stripe.key` must be a 32-byte owner-only regular file owned by the server user or boot is refused; fix the mode or owner, or delete it while the server and its workers are stopped. |
| `RESTACT_WORKER_TIMEOUT_MS` | `30000` | Worker kill deadline. |
| `RESTACT_COMPILE_CACHE_DIR` | `$XDG_CACHE_HOME/restactd` (when absolute), else `$HOME/.cache/restactd`, else off with a warning; `off` (any case) disables | Verified compile cache shared with isolation workers (ADR-0119); entries are HMAC-sealed, a bad one is recompiled. Must be owned by the server user and not group/world-writable, else the cache is off with a warning. With `RESTACT_ISOLATION=process` the cache must stay on: `off` or no usable root refuses boot. |
| `RESTACT_COMPILE_CACHE_KEY_FILE` | `<cache dir>/key` (generated, 0600) | Operator HMAC key, 32 to 4096 bytes; keep it off the cache's filesystem. A bad file refuses boot. |
| `RESTACT_COMPILE_CACHE_MAX_BYTES` | `2147483648` | Boot-time size cap; the oldest entries go down to 3/4 of it. |
| `RESTACT_COMPILE_MAX_MEMORY_MB` | `1024` | Memory ceiling (not enforced on macOS) for one component compile (a child process; over it = `400 invalid-component`). Integer 128-65536; bad value = fatal boot. |
| `RESTACT_COMPILE_CPU_SECONDS` | `30` | CPU limit for one compile (over it = `400 invalid-component`). Integer 1-600; bad value = fatal boot. |
| `RESTACT_COMPILE_CONCURRENCY` | `1` | Compile children at once. Deploys queue per principal: over eight waiting = `429`, no slot in time = `503` + `Retry-After`. The boot logs a `compile ceiling:` line. Integer 1-64; bad value = fatal boot. |
| `RESTACT_COMPILE_ALLOW_UNENFORCED` | off | Boot though the boot probe finds the compile memory ceiling unenforced (loud warning). Never covers a fingerprint mismatch or no probe answer. 1/true/on/yes or 0/false/off/no. |

## Quotas & limits (denial-of-wallet / DoS defense)

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` | *(unset)* | Per-tenant compute (fuel) / invocation caps. Enforced on both backends. Every deploy-time validation is charged, success or refusal, for the fuel it consumed (flat floor); a request refused before validation runs is free. Lifetime cumulative unless windowed (below). |
| `RESTACT_QUOTA_WINDOW_SECS` | *(unset)* | Accounting window for fuel/calls (ADR-0057): the tally expires N seconds after each tenant's window opened (rolling, per tenant — not a global reset). Unset/`0` → lifetime. The 429 then carries a window-aware `Retry-After` + the tripped dimension. Storage and object caps are never windowed. |
| `RESTACT_QUOTA_STORAGE_BYTES` | *(unset)* | Binary bytes one owner may hold, durable and cluster-wide (`429` over cap; overwrite/delete free bytes; `0` = no binary values; bad value refuses boot). |
| `RESTACT_QUOTA_OBJECTS` | *(unset)* | Per-owner cap on stored objects. Unset/empty/`off` → no cap; a whole number is the cap (`0` caps at zero); anything else refuses boot. Counted per `$owner`, cluster-wide on PG. An over-cap creation → `429` `quota`, no `Retry-After`; updates, deletes and reowns are never refused. With no auth every caller is anonymous and shares one count. |
| `RESTACT_QUOTA_VERBS` | *(unset)* | Per-owner cap on deployed verbs (stored deployment records, wasm and script together). Unset/empty/`off` → no cap; a whole number is the cap (`0` caps at zero); anything else refuses boot. A write that creates a new record for an owner at the cap (`POST /v1/modules` on a route with no stored record, `:code`/`:policy` at a new `{id}` instance path, charged to the definition's owner) → `429` `quota`, no `Retry-After`, nothing stored; replace, rollback, policy/props on an existing record and delete are never refused. Boot deploys and native verbs are never refused but boot verbs count toward `anonymous` (so do the example verbs with `RESTACT_EXAMPLES=1`). Soft cap: concurrent creates can overshoot. With no auth every caller is anonymous and shares one count. |
| `RESTACT_REQUEST_TIMEOUT_MS` | `60000` | Outer HTTP request timeout (`504`). `0` disables. Also a hard deadline on the request-body transfer (`408`). The SSE stream and `POST /admin/checkpoint` are exempt, their request bodies are not. |
| `RESTACT_MAX_ROUTE_BYTES` | `1024` | Max verb route length (decoded bytes) on deploy and `PUT :code`/`:policy`, and max length of each `calls` entry on deploy; `400` over either. Bad value = fatal boot. |
| `RESTACT_MAX_COMPONENT_FUNCTIONS` | `50000` | Ceiling on what compiling an uploaded component builds: defined functions, function types and per canonical entry two plus an eighth of its signature's size (once per instance of its component), nested components included, plus a fixed 2048 flattened-instance limit; a component-typed import or instance-export component alias is refused; `400 invalid-component` over it (naming total and limit), before compiling. Integer 1-1000000; bad value = fatal boot. |
| `RESTACT_WASI_MAX_RANDOM_BYTES` | `65536` | Max bytes one `wasi:random` call returns; larger traps. Integer >= 1; bad value = fatal boot. |
| `RESTACT_WASI_MAX_HANDLES` | `10000` | Max live component handles per verb store; past it the call traps. Integer >= 2; bad value = fatal boot. |
| `RESTACT_WASI_MAX_POLL_LIST` | `10000` | Max pollables in one `poll` call (independent of the handle cap). Integer >= 1; bad value = fatal boot. |
| `RESTACT_WASI_MAX_STREAM_WRITE_BYTES` | `65536` | Max bytes one `output-stream.write` carries. 1..=65536; bad value = fatal boot. |
| `RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES` | `4096` | Max bytes one `blocking-write-and-flush` carries. 1..=4096; bad value = fatal boot. |
| `RESTACT_WASM_MAX_TABLE_ELEMENTS` | `100000` | Table elements one verb store's tables hold in total (also sizes the pool's table slots). Below ~770 (JS runner) or ~1020 (Python runner) every call in that tier fails. Integer >= 1; bad value = fatal boot. |
| `RESTACT_MAX_INFLIGHT` | `256` | Global in-flight request cap. `0` disables. |
| `RESTACT_MAX_WASM_INFLIGHT` | `256` | Global cap on concurrently-executing wasm invocations. `0` unbounded. |
| `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` | `64` | Per-principal share of that cap (a quarter, min 1); over it `429` `quota`. `0`/`off` disables. |
| `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS` | `128` | Same for all anonymous callers together, only when auth is configured. `0`/`off` disables. |
| `RESTACT_MAX_VERB_FUEL` | `100000000000` | Ceiling each `?fuel=` is clamped to (M1). |
| `RESTACT_MAX_VERB_MEMORY_MB` | `512` | Ceiling each `?mem_mb=` is clamped to (`mem_mb` bounds the total across a verb's linear memories); overflow → `400`. Also sizes the memory pool's per-slot reservation (virtual, not resident); an unreservable ceiling falls back to on-demand allocation with a warning. |
| `RESTACT_MAX_VERB_WALL_MS` | `30000` | Ceiling each `?wall_ms=` is clamped to — the real CPU bound; the root verb's limit bounds its whole call tree. |
| `RESTACT_MAX_BLOB_BYTES` | `8388608` (8 MiB) | Per-blob ceiling for binary object values; over → `413`. |

## Eventing, lifecycle & object features

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_DISABLE_EVENTS` | off | `1`/`true`/`on`/`yes` = complete eventing kill-switch (SSE + subscriptions inert; `event.publish` publishes nothing, its input checks still apply), except a delete still records its `onDelete` boundary when history persists (`RESTACT_DURABLE_EVENTS` or Postgres) and is refused `503` if it cannot (ADR-0156); `0`/`false`/`off`/`no` leave it on, anything else refuses to start. |
| `RESTACT_DURABLE_EVENTS` | off | Persist the SSE replay ring to `RESTACT_DATA_DIR`; an object last marked outside the log gets no pre-restart replay until its next policy or owner change. Ignored under Postgres (always durable). A delete whose `onDelete` cannot be recorded is refused `503`. |
| `RESTACT_EVENT_MAX_DATA_BYTES` | `65536` | Cap on one event's data including the `$publisher` stamp; over → `413` `payload-too-large`. Zero or non-numeric refuses boot. |
| `RESTACT_EVENT_RING_MAX_BYTES` | `4194304` | Per-topic replay-ring (and global durable-log) byte budget, oldest first; also the most one invocation, hooks it fires included, may publish in total (`413`). A resume behind it (or behind a dropped topic or pruned PostgreSQL rows) gets a `gap` event with `missed` on every backend (never counting events at or before the topic's last delete). |
| `RESTACT_EVENT_TOTAL_MAX_BYTES` | `67108864` | Byte budget across all topics' rings; the globally oldest events go first. Each topic entry also costs a fixed amount; subscriber channel memory is bounded by `RESTACT_MAX_SSE_STREAMS`, not by this. Zero or non-numeric refuses boot. |
| `RESTACT_MAX_SSE_STREAMS` | `256` | Concurrent SSE cap (past → `503`). `0` unbounded. |
| `RESTACT_SSE_MAX_SECS` | `3600` | Max SSE stream lifetime; client reconnects with `Last-Event-ID`. |
| `RESTACT_DISABLE_SCHEDULES` | *(on)* | Kill the schedule timer (registration → `501`). |
| `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` | `10` | Registration floor for `intervalSeconds`. |
| `RESTACT_MAX_SCHEDULES` / `RESTACT_MAX_SUBSCRIPTIONS` | `32` each | Per-tenant live-registration caps; past one, `429` `quota`. |
| `RESTACT_SUB_MIN_GAP_MS` | `1000` | Min gap between two firings of one subscription. |
| `RESTACT_LIFECYCLE_HOOKS` | on | `off`/`0`/`false` makes deployed onCreate/onChange/onDelete hooks inert. A JSON or binary PUT fires onCreate (new) or onChange (existing). |
| `RESTACT_OBJECT_BINDING` | `strict` if auth is configured (JWT secret / OIDC / trusted header), else `implicit` | `implicit` (independent planes) / `auto-create` (create missing object, caller-owned) / `strict` (`409`). **Also the deploy-time authorization on a multi-tenant host:** only the coupled modes require you to OWN the object a verb binds to, so under `implicit` (an explicit choice on an auth host, which warns at boot) any authenticated caller may define a verb at any not-yet-registered route, including under another principal's object paths. A `{id}` route is gated on its deepest **concrete ancestor** (`ws/{id}:pageView` → `ws`); a *leading* wildcard (`{id}:v`) is refused `409`; a truly unbound `:v` is exempt. |
| `RESTACT_SUB_TOKENS` | on | `off`/`0`/`false` leaves `POST /v1/tokens/sub` unmounted (404) and drops `path-scoped-tokens` from discovery; sub-tokens already issued still verify and stay confined. Any value that is not a boolean refuses boot. Parsed at boot only. |
| `RESTACT_DELEGATION` | on | `off` disables delegated tokens AND revokes every stored grant at boot (`on` later revives none). Any other value (`0`, `false`, ...) refuses boot. Parsed at boot only. On (with `RESTACT_JWT_SECRET` set) the host advertises `delegated-tokens`, mounts the grants, exchange and redeem endpoints and recognises delegated tokens; off, or with no signing secret, all of that is off together (404 on the routes, 401 on a delegated token). While on, an ordinary credential whose subject begins `client:` is refused 401. |
| `RESTACT_ACCESSOR_DISPATCH` | on | `off`/`0`/`false` → bare-object CRUD always serves stored data (no accessor dispatch). |
| `RESTACT_CONSISTENCY` | `conditional` | `atomic-invocation` = an invocation's whole write set commits together / discards on trap. |
| `RESTACT_POLICY_INHERITANCE` | off | `1`/`true` → prefix-inherited object policy (ADR-0062): an object with no own `$policy` resolves its effective policy from the nearest ancestor `$policy` marked `inherit:true`, and a first write under such an anchor is admission-gated. Unset → the resolver never walks ancestors and behavior/discovery are byte-identical to a host without it; the `object-policy-inheritance` feature token is advertised only when on. Reaches the isolation worker too. |
| `RESTACT_ACCESS_LOG` | off | `1`/`true` → one `access method=… path=… subject=… status=…` line (stderr, never object values) per: data-plane read/write (incl. accessor dispatch), `?meta` read, `GET /v1` listing, SSE subscribe (method `GET-SSE`), registration create/delete, sub-token mint (`/tokens/sub`), delegated-grant endpoints and token exchange (`/v1/tokens/grants`, `/v1/tokens/grants/redeem`, `/v1/tokens/exchange`), and an MCP `tools/call` (method `MCP`, `path`=tool name, `status` ALWAYS `200` — fixed before the tool runs, never the real outcome). Fields are escaped so one event is one line and one field is one token. Verb invocations are NOT logged without the switch below (ADR-0100 D10). |
| `RESTACT_ACCESS_LOG_INVOCATIONS` | off | With `RESTACT_ACCESS_LOG` on, adds the same line for every verb invocation (`path=` carries the `:verb` suffix). Inert on its own. |
| `RESTACT_LOG` | `warn,restactd=info,restact.=info` | `tracing`'s `EnvFilter` directive (`info`, `debug`, `restactd::egress=debug`, …; ADR-0100 D1/D3). Gates **stderr only** — OTel export has its own fixed INFO ceiling (see OTel below). Default (unset/empty/whitespace-only) admits this crate's own targets at info via TWO entries — `restactd=info` (its `::`-separated module paths, incl. every facade span) and `restact.=info` (its `.`-separated custom targets: `restact.access`, `restact.sse`, `restact.worker`) — everything else at warn; an explicit value is taken verbatim. Third-party `tracing` WARN/ERROR still reach stderr on the default; `log`-crate records never do. The level also gates `restact.sse` (debug) and `restact.worker` (warn), not only the `access …` line. Hazard: an unrecognised value is a *target* directive, not a level — `RESTACT_LOG=inf` silently enables only a target named `inf` and silences everything else, no diagnostic. An invalid directive refuses to boot (`fatal: telemetry initialization failed: …`, exit 1). The same silencing reaches boot refusals emitted as events: the egress interlock's `error:` (`restact.egress`), the three `fatal:` refusals in `boot.rs` and `server/serve.rs` on `restact.boot` (bad `RESTACT_DATABASE_URL`, lock-establishment failure, `RESTACT_GOVERNED_CREATION` interlock), and `secrets.rs`'s `fatal:` refusals on `restact.secrets` (bad/missing/partial `RESTACT_SECRETS_URL`/`_MOUNT`, unrecognized scheme, OpenBao selected but not compiled, OpenBao token-file/open/boot-check, userinfo, query-or-fragment). Disabling that target (e.g. `off`, `info,restact.egress=off`) leaves exit 1 with no reason on stderr; the default filter never does. Target directives are prefix matches: `restact.guest=off` also drops `restact.guest.audit.*` (`egress-audit:`/`llm-audit:`/`secrets-audit:`), `restact.guest.wasm` and `restact.guest.boot`; keep them with `…,restact.guest=off,restact.guest.audit=info` (admits every `restact.guest.audit.*`), `…,restact.guest=off,restact.guest.wasm=warn`, `…,restact.guest=off,restact.guest.boot=warn` (combinable). `restact.invoke`/`restact.worker`/`restact.auth` each name both an event target and a span name — a directive selects the event target only. |
| `RESTACT_LOG_FORMAT` | *(unset — text)* | `json` → one JSON object per line with top-level `ts`, `level`, `target`, `trace_id`, `span_id`, `message`, `fields` — event fields nest under `fields` and can never shadow a canonical key. `trace_id` is the exported OTel trace id of the current span on an exporting `--features otel` host, else empty. Every host diagnostic is JSON-wrapped except four that print outside the subscriber: the raw `telemetry: …` boot line, `fatal: telemetry initialization failed: …`, the pre-init `restact: register_route ignored — …` warnings, and the stdout residual. Unset → exactly the message plus a newline, unchanged even inside an entered `tracing` span with its own fields (D3). |
| `RESTACT_GUEST_LOG_CEILING_PER_SEC` | 200 | Process-wide ceiling on verb `host.log` lines reaching stderr (ADR-0100 D6). |
| `RESTACT_GUEST_LOG_RATE_PER_SEC` | 20 | Per-tenant sustained `host.log` rate inside that ceiling, keyed on the invoking root principal. |
| `RESTACT_GUEST_LOG_BURST` | 50 | Per-tenant `host.log` burst. |
| `RESTACT_GUEST_LOG_MAX_BYTES` | 4096 | Per-line cap on the whole escaped `[guest …]` line; over-cap lines are dropped whole. Drops are announced as `telemetry: guest log dropped route=… n=… reason=rate\|size window=60s`. Bad or zero values warn and fall back to the default. |

## OTLP export (`--features otel`; ADR-0100)

Off unless the binary is built with `--features otel` AND an endpoint is set; no endpoint → no exporter, no socket.

| Var | Default | Notes |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | unset (off) | Base URL of an `http/json` collector; the host appends `/v1/traces` / `/v1/metrics` / `/v1/logs` as a path segment, to every signal it enables (base path kept, trailing `/` trimmed). |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `…_METRICS_ENDPOINT` / `…_LOGS_ENDPOINT` | unset | Per-signal URL, used verbatim; `…_LOGS_ENDPOINT` configures the log signal, same as the other two. |
| `OTEL_SDK_DISABLED` | unset | `true` → no exporter, whatever else is set. |
| `OTEL_SERVICE_NAME` / `OTEL_RESOURCE_ATTRIBUTES` | SDK defaults | The exported resource. |
| `OTEL_TRACES_SAMPLER` | unset (= `always_on`, ratio 1.0) | Local sampling only, on the host's OWN generated trace id, never an inbound one. Accepts `always_on`/`always_off`/`traceidratio`(+`OTEL_TRACES_SAMPLER_ARG`, a float in `[0,1]`, empty = unset = 1.0, ignored for `always_on`/`always_off`); any other value (`parentbased_*`, `jaeger_remote`, `xray`, unknown) is `fatal:` naming the var — but ONLY when an exporter would be built (no endpoint/`OTEL_SDK_DISABLED`/a worker → never refused). Boot line prints the ratio as Rust `f64` `{:?}` (`sampler=1.0`). |

Boot refusals (exporter would be built): any `OTEL_EXPORTER_OTLP_*HEADERS` set, or userinfo, a query string, a fragment or a scheme other than `http://`/`https://` in any endpoint URL → `fatal:` naming the variable (never its value), exit ≠ 0 — backend credentials belong on the collector. **`RESTACT_LOG` does NOT gate export** (ADR-0100 C10-dec-1): the trace/log layers carry their OWN fixed `export_filter()` — the same crate-owned-target allowlist, plus a fixed `INFO` level ceiling — wholly independent of `RESTACT_LOG` in EITHER direction. `RESTACT_LOG=warn` still exports the INFO request spans and an admitted log record's trace/span ids and attributes exactly as at the default filter; `RESTACT_LOG=debug` shows a DEBUG-level admitted-target event on stderr but that event still does NOT export. The only way to stop export of an admitted target is `OTEL_SDK_DISABLED=true`, `RESTACT_WORKER`, or removing the endpoint. `metrics` export (ADR-0100 D5): HTTP/invoke/store/events/
schedule/lifecycle/egress/LLM/auth/policy/guest-log-drop instruments; three of them (invoke
duration+fuel, verb lifecycle) carry a route label bounded by a 500-attribute-**set** cardinality
limit (not 500 routes — a legitimate host can fold well under that in ordinary traffic), folding
past-limit points into one `otel.metric.overflow=true` series with no route, permanent until
restart. No metric carries `enduser.id`, a concrete object path, a connector id, or a model name. Histogram units/buckets: `http.server.request.duration` `s`, 0.005 to 10; `restact.invoke.duration`/`restact.worker.spawn.duration`/`restact.egress.duration` `s`, 0.001 to 60; `restact.store.op.duration` `s`, 0.0001 to 60; `restact.invoke.fuel` `{fuel}`, 1e3 to 1e11. Span-derived rates (collector `spanmetrics`) undercount by the sampling ratio below 1.0 — use the metrics for rates.
**Inbound `traceparent` adoption** (D7/D8): at the four deciding auth sites (custom-route, `GET /v1`, data plane, verb/management — never management routes, sub-tokens, or MCP), a non-anonymous caller's `traceparent` is adopted as the exported root's PARENT (`restact.trace.parent_source=remote`); every other case (anonymous, an auth error, or a buffer-overflow/age downgrade) is a LINK only (`parent_source=local`). A malformed header is silently ignored. **Bounded per-request buffer**: 256 items (spans+logs together, on BOTH sides) per root, 65,536 globally, 4,096 concurrent roots; crossing either flushes that root unmodified plus a link fallback (counted); a root whose span hasn't ended within 300s is swept the same way — its shard entry is kept (so its eventual real end still gets the link fallback), but its concurrent-root budget slot is freed immediately, not held until it actually ends. The stderr correlation line fires at AUTH TIME and describes the DECISION, never the export shape: a fresh grant reads "granted adoption … (falls back to a link if the budget overflows)", never "adopted"; a downgraded/untracked root says so accurately (linked and why — budget or age — or not grafted at all).
Proxy vars (`HTTP(S)_PROXY`/`ALL_PROXY`/`NO_PROXY`) are honoured on the export connection. `http://` is plaintext (in-network collector only); `https://` is TLS verified against the system CA store (`SSL_CERT_FILE`/`SSL_CERT_DIR` REPLACE the store, they do not add to it; `OTEL_EXPORTER_OTLP_CERTIFICATE`/`…_CLIENT_CERTIFICATE`/`…_CLIENT_KEY` refuse to boot; no skip-verify; a slim image needs `ca-certificates` for `https://` only; a certificate failure logs as `network error`). 10 s export timeout; the log signal's batch queue follows the standard `OTEL_BLRP_*` vars for queue size (2048-record default cap), schedule delay and max batch size — **not** `OTEL_BLRP_EXPORT_TIMEOUT`, which this SDK's thread-based processor parses but never applies to the blocking export call; shutdown flush bounded at 2 s total across all signals, each on its own plain host-spawned thread (never a tokio worker). Only the host's own spans and its own log records leave the process — never a third-party span or log line. **A log record never copies event fields**: it carries level/target/its own timestamp/trace+span-id plus only `http.route`/`restact.verb.route`/`enduser.id`, read from the nearest ancestor span (this also covers an MCP `tools/call`, declared directly on `restact.mcp.call_tool` since it has no dedicated `restact.auth` child to carry the field from, and an async continuation's new root, seeded with a COPY of its kickoff's route/subject at creation since it is never that kickoff's descendant); it carries **no message body** except for a short audited allowlist of path-free targets (currently `restact.sse`, `restact.lifecycle`) — the full message always stays on stderr (join by `trace_id` via `RESTACT_LOG_FORMAT=json`). `restact.sse` is on this allowlist but its only event is DEBUG-level, below the fixed `INFO` export ceiling — it is a correct but presently dead allowlist entry, never actually exported at any `RESTACT_LOG` setting. A reserved guest namespace — exactly `restact.guest`, plus anything starting `restact.guest.` or `restact.guest_` — is excluded from both the trace and log layers unconditionally (D6); note this is narrower than "every `restact.guest*` target" reads — `restact.guestbook` would NOT match. Workers never export. Boot line names every exporting signal, e.g. `telemetry: otlp <endpoint> traces,metrics,logs sampler=1.0 enduser=raw export=ok|failed(…)` — a logs-only host prints `logs`, never `none` (`export=` is always `ok` — the boot flush has nothing queued, so it proves nothing about reachability).

## Admin

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ADMIN_RESET` | *(unset → 404)* | Comma-list of matchers admitted to `POST /admin/reset` (wipes ALL tenant state + re-bootstraps). `public` on an exposed host = wipe-the-world button. `owner`/unparseable → fail-closed (off). |
| `RESTACT_ADMIN_REOWN` | *(unset → 404)* | Comma-list of `sub:<id>` matchers only, admitted to `POST /admin/reown` (operator ownership recovery; ownership is otherwise fixed). Anything else, or an open host, leaves it off. The same subjects may send `X-Restact-Operator-Exempt: ancestor-claim` on a direct create to be exempt from the ancestor-creation guard; delegated and path-scoped tokens get no exemption even with the header, and verb, accessor and hook writes are never exempt. `restactd audit ancestry` (read-only, no lock, runs beside a live server) lists the claimed ancestors, changed same-level pattern pairs and orphan definitions a store holds (run it with the server's environment and working directory: claims and orphans are in scope only when the guard is on there, and the host's own bootstrap state shows as `host-bootstrap` and is not counted); the remedy is `POST /admin/reown`, or `restactd reown` when the server is stopped. |
| `RESTACT_ADMIN_CHECKPOINT` | *(unset → 404)* | Matchers admitted to `POST /admin/checkpoint`. Not supported on Postgres. `restactd checkpoint` calls it when a server runs, sending to one IP-literal `RESTACT_BIND` address (bearer on stdin: `restactd token mint ... \| restactd checkpoint --token-stdin`). |
| `RESTACT_CHECKPOINT_DIR` | `<data-dir>/snapshots` | Where checkpoints land (a snapshot is a valid store root; `restactd restore --from <snapshot>` restores one into a stopped host). |
| `RESTACT_CHECKPOINT_INTERVAL_SECS` | *(unset)* | Interval checkpoints, floored 30s. |
| `RESTACT_CHECKPOINT_KEEP` | `8` | Retain newest N snapshots (`0` = all). |

## Bootstrap / scripting tiers / examples

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_DEMO_NATIVE` | off | `1` → register the demo native verbs `sys:objects`, `sys:query`, `notes/{id}:get` and `ctr/{id}:bump` (exercise the native path). |
| `RESTACT_BUILTIN_SITE` | off | `1`/`true` → mount the built-in static site + `repo_doc` fallback (ADR-0106; see Core/storage above). |
| `RESTACT_EXAMPLES` | off | `1`/`true` → seed the example content at startup and on reset: demo verbs, JS/Python example verbs, `docs/<page>` objects, renderers. Runners register regardless (ADR-0132). |
| `RESTACT_DEMO_WASM` | `examples/demo/target/wasm32-wasip1/release/demo.wasm` | Demo component seeded with `RESTACT_EXAMPLES=1`; skipped if absent. |
| `RESTACT_MCP` | off | `1`/`true` → mount the remote MCP facet at `/mcp` (ADR-0093) and advertise `mcp-facet`; Streamable HTTP, stateless, fixed tools `invoke_verb`/`list_verbs`/`list_objects`/`get_object`. Checks `Host` (`RESTACT_ALLOWED_HOSTS`) and refuses a cross-origin `Origin` on every method (ADR-0117). A success body is returned as the verb produced it: an undeclared media type is classified by content, a declared one by media type. A JSON type gives `structuredContent` (an object, or any value on MCP `2026-07-28`; not with repeated keys) plus the text; other textual UTF-8 is text only; a non-textual type or non-UTF-8 bytes are base64 (`image`/`audio` block, else a blob resource). |
| `RESTACT_JS_RUNNER_WASM` | installed: `<share>/runners/js_runner.wasm`; checkout: the built path | QuickJS runner for `text/javascript`. Installed (the binary has a sibling `share/restactd/`) never looks in the cwd. `off` or an explicit path that can't be registered → JS tier withdrawn (its MIME → `415`, deployed verbs keep running). |
| `RESTACT_PY_RUNNER_WASM` | installed: `<share>/runners/py_runner.wasm`; checkout: the built path | monty runner for `text/x-python`; same rules (`off`, explicit path with no fallback → `415` when it can't be registered). |
| `RESTACT_JS_RUNNER_SHA` / `RESTACT_PY_RUNNER_SHA` | *(unset)* | Optional sha256 pin for the untrusted-script TCB; mismatch → refuse to register; the tier is withdrawn from discovery and new deploys (`415`), deployed verbs keep running. A release build bakes in the hashes of its shipped runners, so the variable overrides that pin; boot prints `javascript:`/`python:` `off (<reason>)` or `stored runner kept (<reason>)`. |
| `RESTACT_DOCS_DIR` | `docs` | Only the listed docs pages (`README`, `architecture`, `authoring-verbs`, `building-applications`, `cli`, `configuration`, `development`, `http-api`) are seeded as object data with `RESTACT_EXAMPLES=1`. |
| `RESTACT_RENDER_WASM` | checkout: `examples/render-html/target/wasm32-wasip1/release/render_html.wasm`; installed: none | Markdown renderer for `docs:renderHTML` with `RESTACT_EXAMPLES=1`; absent → docs seeding skipped; an installed layout needs it set explicitly. |

## PostgreSQL cluster tunables (`--features postgres`)

Set the same value on every node for `RESTACT_OBJECT_BINDING` (a mixed cluster takes different locks for one write) and register the same native verbs on every node.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_PG_ALLOW_PLAINTEXT` | *(unset)* | Boolean (`1`/`true`/`on`/`yes` allow; `0`/`false`/`off`/`no` or unset refuse; anything else refuses boot). Permits a plaintext/downgradeable DB link (`sslmode=disable`/`allow`/`prefer`). **Loopback/dev only.** |
| `RESTACT_PG_POOL_SIZE` | `16` | Query pool size per node. |
| `RESTACT_PG_LOCK_POOL_SIZE` | `16` | Advisory-lock holders = per-node ceiling on concurrent object writes and verb-management writes. |
| `RESTACT_PG_RUNTIME_THREADS` | `4` | Backend Tokio runtime threads. |
| `RESTACT_PG_STATEMENT_TIMEOUT_MS` | `30000` | Server statement timeout (stuck write / hot-key lock wait). `0` disables (not recommended). |
| `RESTACT_PG_ACQUIRE_TIMEOUT_MS` | `10000` | Pool-acquire timeout. |
| `RESTACT_PG_OP_TIMEOUT_MS` | *(stmt+5000)* | Sync-call park deadline; backstops `with_locks`. |
| `RESTACT_PG_CONNECT_ATTEMPTS` / `_CONNECT_TIMEOUT_SECS` | `5` / `180` | Transient-connect retry / overall connect budget. |
| `RESTACT_PG_PRUNE_INTERVAL_SECS` / `_RETENTION_SECS` | `300` / `3600` | Leader-elected prune cadence (idempotency, operations) / settled-row age; also the age at which an `onDelete` event's stored read set is cleared, and a blob pin's expiry, so keep it above the longest invocation wall time. |
| `RESTACT_PG_RESYNC_INTERVAL_SECS` | `60` | Node reconciles its verb registry with the store this often (1 to 86400; `0` refuses boot). Bounds a stale verb/policy after a lost NOTIFY. Schedules and subscriptions reload on the same interval and on every LISTEN reconnect, and each firing re-reads its registration row, so one deleted on a peer node never fires after the `204`. |
| `RESTACT_PG_EVENT_LOG_MAX_BYTES` | `67108864` | Most bytes the event_log holds; every insert trims the oldest. Refused at boot below the largest verb event, or if junk, `0` or above `i64::MAX`. Same value on every node. |
| `RESTACT_PG_EVENT_LOG_CAP` | `10000` | Hard global most-recent-N event_log row cap for SSE replay, enforced on every insert; same refusals. |

## Secrets (ADR-0087; OpenBao needs `--features openbao`)

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_SECRETS_URL` / `_MOUNT` | *(unset)* | Enable the secrets backend — **both required together**. `file:<path>` → file backend; `http(s)://<host>/<mount>` → OpenBao KV v2. Userinfo (`user:password@`) in the URL is **refused at boot** (`fatal:`, names the var, never the value) — the OpenBao credential is always `RESTACT_SECRETS_TOKEN_FILE`, never inline in the URL. **A query string or fragment (`?`/`#`) anywhere in the URL is ALSO refused at boot** the same way (a credential-in-URL guard) — an OpenBao KV v2 mount path is a plain URL. Plaintext `http://` to a **non-loopback** OpenBao host boots with one `warning:` stderr line (scheme + host only, never a query/mount) rather than refusing — same loopback definition as the JWKS gate. Defense in depth (A3): every remaining error/warning/fatal path that touches this URL (boot-check failure, adapter parse/dial errors, the success banner, a runtime 503 detail) redacts userinfo AND any query/fragment via `redact_secrets_url`/`redact_secrets_url_in`, never the general `redact_url` used for `RESTACT_OIDC_JWKS_URL`. An OpenBao mount path with an empty, `.` or `..` segment, a control character or any of `?#%` is also a fatal boot error. A `PUT` to a slot whose concrete path is not printable ASCII, contains a space or any of `:?#%\`, or has a `.` or `..` segment answers `400` (`invalid-input`) before anything is stored. |
| `RESTACT_SECRETS_TOKEN_FILE` | *(unset)* | OpenBao auth token, read from this file (never inline env), same 0600-or-refuse posture as the secrets file. Required whenever `RESTACT_SECRETS_URL` selects OpenBao. |

## Production checklist

- [ ] `RESTACT_JWT_SECRET` (or OIDC / trusted-header) set — auth on.
- [ ] Trusted-header mode: restact reachable *only* via the proxy; proxy removes client copies of every trusted header (identity, roles, groups, scopes). Prefer OIDC.
- [ ] A filtering proxy that inspects request bodies reads them as restactd does: a data-plane write body carries a media type (`415` otherwise), JSON escapes are decoded, repeated member names get `400` (see `docs/operate/production.md`, "Running behind a filtering proxy").
- [ ] OIDC: all three vars set, JWKS is HTTPS, audience matches, egress to the issuer on 443 allowed.
- [ ] Object-data ACLs declared on anything not world-readable/writable. `RESTACT_QUOTA_CALLS` set.
- [ ] `RESTACT_OBJECT_BINDING` at its authenticated-host default `strict` (or `auto-create`) wherever more than one principal deploys
      verbs — do not override it with `implicit`, which does not gate verb definition on object ownership. With it set,
      every **collection root** a `{id}` route binds to (`ws` for `ws/{id}:…`) is created,
      credentialed, *before* users can reach the host — roots are first-writer-owns.
- [ ] A verb at the service root (`:name`, or a leading wildcard `{id}:name`) is deployable only by the operator (`RESTACT_ADMIN_RESET`) when auth is on; everyone else binds verbs to objects they own.
- [ ] `RESTACT_DATA_DIR` set (durable; required for isolation).
- [ ] `RESTACT_ISOLATION=process`.
- [ ] `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` set, plus `RESTACT_QUOTA_WINDOW_SECS` on a
      long-running host (lifetime caps eventually trip every active tenant permanently).
- [ ] `RESTACT_QUOTA_OBJECTS` (for example `10000`) when untrusted principals can write; needs auth to be per-user.
- [ ] `RESTACT_QUOTA_VERBS` (for example `200`) when untrusted principals or agents can deploy verbs.
- [ ] `RESTACT_REQUEST_TIMEOUT_MS` / `RESTACT_MAX_INFLIGHT` / `RESTACT_WORKER_TIMEOUT_MS` reviewed.
- [ ] `RESTACT_BIND` deliberate, behind TLS termination.
- [ ] Management plane reachable only by trusted principals.
- [ ] Postgres: `sslmode=verify-full` (not `RESTACT_PG_ALLOW_PLAINTEXT`); `/readyz` readiness +
      `/healthz` liveness; `max_connections` ≥ N × (`PG_POOL_SIZE` + `PG_LOCK_POOL_SIZE` + a few
      LISTEN) + up to `RESTACT_MAX_WASM_INFLIGHT` worker conns under isolation; PgBouncer in
      **session** mode for a large cluster.
