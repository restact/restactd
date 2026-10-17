# CLAUDE.md

Guidance for working in this repo. See [`README.md`](README.md) for the pitch and
[`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md) for the conceptual model.
The specification (draft, concepts, presentation verbs, registries) is the separate repo
stackumi/restact-specs. Its checkout sits beside the main checkout, so from any worktree it is
`$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/../restact-specs`; the
agent files write it as `restact-specs/<file>`.

## What this is

**REST:ACT** — a protocol (and Rust reference implementation) that extends REST so clients invoke
sandboxed WebAssembly **verbs** over HTTP: `GET /v1/obj:fn` (function, safe/cacheable) and
`POST /v1/obj:action` (side-effecting). Verbs are capability-confined, metered (fuel/epoch/memory),
compose under one shared budget, run-as-caller, and — via the gated `object` capability (ADR-0023,
extended by ADR-0033 with `set-at`/`shape`/`shape-at`, ADR-0061 with `set-at-if`, ADR-0071 with
`query`, and ADR-0080 with `path`) —
**act on the server-side data of the object they're bound to** (`get`/`set`/`get-at`/`set-at`/`shape`, ACL- and
scope-aware) and **read a whole ACL-filtered, cursor-paginated PAGE of objects under a path prefix**
(`query`, feature `verb-object-query` — the same `Executor::query_objects` primitive `GET /v1` uses,
with a host-clamped per-call page cap) and **learn the CONCRETE path of the object they are bound
to** (`path`, feature `object-self-path` — the invoked object, never the deployed `{id}` route
pattern, so a verb can address itself without a stored self-reference; ADR-0080); that data is also
a plain noun (`GET`/`PUT /v1/<obj>`). They can also **read their
runs-as-caller** via the *ambient* `identity` capability (ADR-0027: `subject`/`is-anonymous`/
`roles`/`scopes`/`groups`/`claim` — ungated, like `log`, since it grants no authority; `groups` is
the ADR-0027 addition, feature `caller-groups`). Every verb is a wasip2
component; a JavaScript tier (ADR-0024) is *interpreted* server-side by a shared embedded-QuickJS
runner component, and a Python tier (ADR-0025) likewise by a shared embedded-**monty** runner (both
no per-upload compilation). The threat model is **untrusted, possibly malicious uploads** from day
one.

## Toolchain gotchas (read first)

- **Rust is pinned to an exact version, not `stable`.** `mise.toml`'s `rust` entry is the source of
  truth; `rust-toolchain.toml`'s `channel` mirrors it for rustup-only callers and CI, and the
  workspace `rust-version` in `Cargo.toml` is its major.minor (the code is promised only on that
  version and newer). `make check-toolchain-pin` (CI's lint-test job) fails on any disagreement.
  **Bumping Rust = edit all three together**, fix whatever the new clippy reports, and re-run
  `make clippy clippy-otel` plus the postgres and openbao clippy legs. CI installs the pin through
  `.github/actions/rust-toolchain` (reads `rust-toolchain.toml`); never reintroduce
  `dtolnay/rust-toolchain@stable` — Rust 1.99.0 deprecated `AtomicU64::fetch_update` and turned
  every unpinned `-D warnings` clippy run red the day it shipped (2026-10-01).
- **The host binds `127.0.0.1:8080`.** Only one instance at a time; restart by killing whatever is
  *listening on that port* — `lsof -tiTCP:8080 -sTCP:LISTEN | xargs -r kill` — **never**
  `pkill -f target/debug/restactd`: that regex matches by binary path, not port, so it kills
  every restactd on the machine, including other sessions' hosts on unrelated ports (`make
  kill` kills by port: `RESTACT_BIND`'s, default 8080). Run it in the background when you need it
  to persist across steps. **On pathfinder the k3d `dev` load balancer owns `:8080`**, so run a
  local host on `RESTACT_BIND=127.0.0.1:9180` (the `run-host` skill). The black-box suites
  (`scripts/*.sh`, `mcp/scripts/m*.sh`) honour `RESTACT_TEST_PORT=<free port>` (default 8080; use
  9181+ so they don't reap a `run-host` host on 9180); their cleanup is port-scoped, never
  `pkill -f`, and they exit 2 if a non-restact process holds the port (restact#300).
- **Guests build with `cargo-component`** (target `wasm32-wasip2`); `examples/` and `sdk/` are
  **excluded from the Cargo workspace** (the workspace is `host` + `conformance` + `mcp` — the
  vendored verbsmith MCP bridge, see `mcp/CLAUDE.md` — + `demo/tabularasa`, the presentation-verbs demo, ADR-0056).
- **The `restact-sdk` crate** (`sdk/rust/`, ADR-0036) is the ergonomic alternative to hand-managing a
  `bindings` module: a verb is a `cdylib` depending on `restact-sdk`, implementing the `Verb` trait +
  one `export_verb!` line, with the world chosen by Cargo feature (`compose`/`object`). SDK-authored
  verbs build with **plain `cargo build --target wasm32-wasip2`** (the SDK carries the wit-bindgen
  export — no cargo-component); their artifacts land under `wasm32-wasip2/release/`, not the cargo-
  component examples' `wasm32-wasip1/`. The wit-bindgen 0.44 `pub_export_macro` snag is dodged by
  wrapping `generate!` in a `bindings` module.
- **The JavaScript tier** (ADR-0024) is *interpreted*, not compiled: the trusted QuickJS runner
  component (`examples/js-runner/`) is built once by the maintainer with `scripts/build-js-runner.sh`
  (needs `cargo-component`; the `rquickjs` build fetches a WASI SDK + compiles QuickJS from C). A
  fresh checkout that skips it just starts without the JS tier (discovery omits it; `PUT
  text/javascript` → 415).
- **The Python tier** (ADR-0025) is the same shape: the trusted **monty** runner component
  (`examples/py-runner/`) is built once with `scripts/build-py-runner.sh` (needs `cargo-component`;
  pure Rust — no WASI SDK / C — but fetches the pinned `monty` git dep). monty is **git-only** (pinned
  by exact `rev` in `examples/py-runner/Cargo.toml` + committed `Cargo.lock`; the crates.io `monty` is
  a stub). A fresh checkout that skips it just starts without the Python tier (`PUT text/x-python` →
  415). The runner has no Python preamble — `log`/`compose` are monty external functions and `obj`
  (the `object` capability) and `caller` (the ambient `identity` capability, ADR-0027:
  `caller.subject()`/`is_anonymous()`/`roles()`/`scopes()`/`groups()`/`claim()`) are host dataclasses whose
  methods bridge to the matching WIT import. (The JS runner exposes the same identity as a `caller`
  global, camelCased: `caller.subject()`/`isAnonymous()`/`roles()`/`scopes()`/`groups()`/`claim()`.)
- **`curl` + bound-verb routes:** `{id}` must be passed with `-g` (globoff) or URL-encoded as
  `%7Bid%7D`, else curl's glob expansion mangles it.

## Build / run / test

A top-level **`Makefile`** wraps everything below — `make help` prints the grouped target list.
Handy aggregates: `make build-all` (host + example verbs + both runners), `make ci` (the full CI
gate set), `make suites` (the CI `suites` job), `make docker-build` / `make docker-run`. The raw
commands still work:

```sh
cargo build -p restactd                              # make build
RESTACT_BUILTIN_SITE=1 cargo run -p restactd          # serves :8080 (site + API) — make run
python3 openapi/scripts/validate.py                      # x-restact schema + examples + docs

./scripts/spike-smoke.sh        # ~290 black-box assertions; builds+starts its own host
./scripts/conformance-test.sh   # full conformance suite, run twice (in-process + process-isolation)
./scripts/auth-test.sh ./scripts/persistence-test.sh ./scripts/quota-test.sh ./scripts/isolation-test.sh
./scripts/oidc-test.sh          # generic OIDC/JWKS RS256/ES256 verification over a live local JWKS server (ADR-0026 Phase 2; needs node)
./scripts/object-binding-test.sh # object-binding modes (implicit/auto-create/strict) + DELETE cascade, both backends (ADR-0030)
./scripts/accessor-test.sh      # object policy ($policy) + property inheritance (inherit) + accessor-verb dispatch (:get/:list/:update/:set/:create/:delete), both backends (ADR-0031, ADR-0037)
./scripts/native-test.sh        # native (host-implemented) verbs over HTTP (RESTACT_DEMO_NATIVE=1): discovery, GET dispatch, native query + accessor dispatch, native ACTION writes (incl. isolation worker→shared-store persistence), Accept negotiation, + run-as-caller scoping under HS256 auth (alice vs bob), both backends (ADR-0052/0053)
./scripts/binary-test.sh        # binary/blob object values: a non-JSON PUT stores a content-addressed blob ($blob ref), GET serves bytes + Content-Type + ETag, conditional 304 + overwrite + RESTACT_MAX_BLOB_BYTES cap (413), both backends (ADR-0053)
./scripts/lifecycle-test.sh     # lifecycle hooks (onCreate/onChange/onDelete) fire on data-plane PUT/DELETE under registrant authority; deploy gate + best-effort + RESTACT_LIFECYCLE_HOOKS=off, both backends (ADR-0035 + ADR-0039)
./scripts/schedule-test.sh      # schedules + topic subscriptions as registered resources (/v1/schedules, /v1/subscriptions): live timer firing, burst-free restart resume, subscription delivery off the event-bus tap, kill switch, M3 + owner scoping, both backends (ADR-0045)
./scripts/atomic-test.sh        # atomic-invocation consistency (RESTACT_CONSISTENCY): the whole per-invocation write set (bound + foreign set-at) commits on return / discards on trap, both backends (ADR-0046)
./scripts/query-test.sh         # verb-tier object query (obj.query, feature verb-object-query): order/predicate pushdown, keyset pagination, the host-clamped per-call limit cap, ACL parity with get-at under HS256 auth, both backends (ADR-0071)
./scripts/self-path-test.sh     # verb self-path (obj.path(), feature object-self-path): the CONCRETE invoked object not the route pattern, none for unbound/withheld-grant, per-frame under composition, unchanged by runs_as=owner, concrete under accessor dispatch + lifecycle hooks, both backends (ADR-0080)
./scripts/egress-test.sh        # mediated outbound call (RouteContext::mediated_call, feature mediated-egress): the D8 boot interlock's fatal cells + asymmetry, the creating-write rule, a credentialed round trip, the D7 scrub/floor planes live (origin received the value; the caller's response, stdout+stderr and every stored object did not), both backends (ADR-0094)
./scripts/plugins-e2e.sh        # agent-plugin helper scripts driven end-to-end against a local host (auth + strict binding; needs the JS runner) — `make plugins-e2e`
./scripts/build-examples.sh     # build the Rust example verbs (render-html, obj-probe, …) via cargo-component, + the restact-sdk examples (word-count-sdk/summarize-sdk) via plain `cargo build --target wasm32-wasip2` (ADR-0036)
./scripts/build-js-runner.sh    # build the trusted QuickJS runner component for the JS tier (cargo-component; fetches a WASI SDK)
./scripts/build-py-runner.sh    # build the trusted monty runner component for the Python tier (cargo-component; pure Rust, fetches the pinned monty git dep)
./scripts/seed-docs.sh          # over REST: PUT docs/*.md as object data + deploy docs:renderHTML
make mcp-black-box              # verbsmith MCP bridge's thirteen milestone black-box suites (mcp/scripts/m0..m10); needs the JS runner
```

**Container:** the self-contained multi-stage `Dockerfile` builds the host + example verbs + both
runners into a slim non-root image that binds `0.0.0.0:8080` and persists to a `/data` volume
(`make docker-build && make docker-run`). The scripting tiers are on by default
(`make docker-build-core` omits them). CI (`.github/workflows/docker.yml`) builds + publishes it to the private GHCR
package `ghcr.io/stackumi/restactd` on `v*` release tags only (`linux/amd64`; `latest` tracks
the latest release). `workflow_dispatch` runs a build-only validation without pushing.

Host **env vars**: `RESTACT_DATA_DIR` (durable `FsStore`; absent → in-memory, ephemeral),
`RESTACT_DATABASE_URL` (ADR-0050: the optional **PostgreSQL active-active backend** — N stateless
nodes behind a load balancer share ONE Postgres so object writes (advisory-lock-serialized — no
lost updates), schedules (fire once cluster-wide **and** fail over), idempotency + async ops, quota,
and SSE/events all span nodes. Needs the `postgres` Cargo feature (`cargo build -p restactd
--features postgres`; else it warns + falls back). Takes precedence over `RESTACT_DATA_DIR`; a bad
URL is fatal. **Fail-safe TLS:** defaults to `sslmode=require`; the downgradeable modes
(`disable`/`allow`/`prefer`) are REFUSED unless `RESTACT_PG_ALLOW_PLAINTEXT=1` (the loopback/dev
opt-out — the test harness + compose set it; a throwaway `postgres:16` has no TLS); use
`sslmode=verify-full` for MITM protection. **Degradation:** the idempotency claim **fails closed**
(→ 409) and the cross-node quota read **fails open** (`restact.pg.quota read_failed fail_open=true`)
on a DB error; the prune is **leader-elected** (one node/tick via `pg_try_advisory_lock`). **Composes
with `RESTACT_ISOLATION=process`**: the worker inherits the URL + shares the DB via ONE
lazy connection (no data dir needed; the parent owns the prune loop / event transport / quota debit).
**Ops:** wire `GET /readyz` (`SELECT 1`) as the k8s readiness probe + `/healthz` as liveness; size
`max_connections` ≈ N × (`PG_POOL_SIZE` + `PG_LOCK_POOL_SIZE` + a few LISTEN conns) + up to
`RESTACT_MAX_WASM_INFLIGHT` worker conns under isolation; front a large cluster with PgBouncer in
**session** mode. GHCR ships a `-pg` image variant (`WITH_PG=true`); verified by
`scripts/postgres-test.sh`; **full knob table + checklist in [`docs/configuration.md`](docs/configuration.md)**.
`RESTACT_PG_*` tunables (defaults): `RESTACT_PG_ALLOW_PLAINTEXT` (permit plaintext link — loopback/dev only) ·
`RESTACT_PG_POOL_SIZE` 16 (query pool) · `RESTACT_PG_LOCK_POOL_SIZE` 16 (advisory-lock holders = the
per-node concurrent-object-write ceiling) · `RESTACT_PG_RUNTIME_THREADS` 4 ·
`RESTACT_PG_STATEMENT_TIMEOUT_MS` 30000 (bounds a stuck write OR a hot-key lock wait; `0` disables the
server bound — a contended lock can then tie up a lock-pool connection, though the `with_locks`
calling thread is still bounded by `PG_OP_TIMEOUT_MS`) · `RESTACT_PG_ACQUIRE_TIMEOUT_MS` 10000 ·
`RESTACT_PG_OP_TIMEOUT_MS` stmt+5000 (sync-call park deadline; also backstops the `with_locks` acquire) ·
`RESTACT_PG_CONNECT_ATTEMPTS` 5 (transient-connect retry; bad URL still fatal) ·
`RESTACT_PG_CONNECT_TIMEOUT_SECS` 180 · `RESTACT_PG_PRUNE_INTERVAL_SECS` 300 ·
`RESTACT_PG_RETENTION_SECS` 3600 · `RESTACT_PG_EVENT_LOG_CAP` 10000 (GLOBAL most-recent-N SSE replay
window across topics) — the last three bound the otherwise-unbounded idempotency/operations/event_log/
subscription_fires tables),
`RESTACT_JWT_SECRET` (enable HS256 bearer auth; absent → anonymous-only). **M3 posture:** once ANY
auth is configured (HS256 or OIDC), an anonymous caller may not MUTATE — deploy, `:verb` management
writes, and data-plane PUT/PATCH/DELETE return `401` (so an unauthenticated attacker can't match the
`owner` matcher of anonymously-owned/bootstrapped resources and seize them); reads and public action
INVOCATION (execute-policy-gated) stay open. With no auth configured the deployment is intentionally
open and anonymous may write. Idempotency replay + async-op ownership are honored only for an
authenticated caller (anonymous shares one label, so its Idempotency-Key is ignored and its op ids
carry an unguessable random suffix).
`RESTACT_TRUSTED_IDENTITY_HEADER` (ADR-0026 Phase 1: trust a perimeter proxy's forwarded-identity
header as `Principal.subject`, consulted *before* the bearer path; no signature, so only safe when
restact is reachable solely via that proxy; absent → off) /
`RESTACT_TRUSTED_ROLES_HEADER` (optional → `Principal.roles`) /
`RESTACT_TRUSTED_SCOPES_HEADER` (optional → `Principal.scopes`) /
`RESTACT_TRUSTED_GROUPS_HEADER` (optional → `Principal.groups`, for the `group:` matcher; ADR-0032),
`RESTACT_OIDC_ISSUER` / `RESTACT_OIDC_JWKS_URL` / `RESTACT_OIDC_AUDIENCE` (ADR-0026 Phase 2: enable
generic OIDC/JWKS verification of a forwarded RS256/ES256 bearer JWT — all three required together or
OIDC stays off; consulted between the trusted header and HS256; alg pinned from the JWK, audience
mandatory, `iss`/`aud`/`exp`/`nbf`/`iat` validated fail-closed; a token that isn't an OIDC token (not a JWT, or
no `kid`) falls through to HS256, while a failed OIDC verification is `401`;
`oidc.rs`) / `RESTACT_OIDC_JWT_HEADER` (optional, default `Authorization`) /
`RESTACT_OIDC_SUBJECT_CLAIM` (optional, default `sub`) / `RESTACT_OIDC_JWKS_TTL_SECS` (optional,
default 3600), `RESTACT_ISOLATION=process`
(per-request worker isolation, requires `RESTACT_DATA_DIR` *or* `RESTACT_DATABASE_URL` — the worker
re-opens whichever the parent uses, ADR-0050), `RESTACT_DEMO_WASM` (demo bootstrap path),
`RESTACT_DEMO_NATIVE` (set `1` → register THREE demo surfaces, none present on a default host: the
native verb `sys:objects` (ADR-0052), the custom route `GET /.well-known/demo-webfinger`
(ADR-0052), and the custom route `POST /demo/egress` (ADR-0094) — the last performs a
CREDENTIALED outbound call on the caller's own principal, not an inert read like the other two),
`RESTACT_MCP` (ADR-0093: set `1`/`true` → mount the remote MCP facet at `/mcp` (Streamable HTTP, stateless, advertised as `mcp-facet`); off by default and absent from the router when off. Authenticates through the ordinary identity chain, refuses sub-tokens and delegated tokens, and exposes the fixed tools `invoke_verb`/`list_verbs`/`list_objects`/`get_object`; `host/src/mcp_facet.rs`),
`RESTACT_BUILTIN_SITE` (stock `restactd` binary only, read in `configure_host()`; set `1`/`true`
→ mount the built-in static site's 20 `GET` routes + the `repo_doc` working-directory-disclosure
fallback, OFF by default — ADR-0106; an embedding binary uses
`HostBuilder::with_builtin_site()` instead, and this variable has no effect on it),
`RESTACT_JS_RUNNER_WASM` (default `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`;
the shared QuickJS runner for the `text/javascript` tier — absent → no JS tier, ADR-0024),
`RESTACT_JS_RUNNER_SHA` (optional sha256 pin for that runner — the untrusted-JS TCB; mismatch →
refuse to register, JS tier stays off; unset → register + print the sha to pin),
`RESTACT_PY_RUNNER_WASM` (default `examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm`;
the shared monty runner for the `text/x-python` tier — absent → no Python tier, ADR-0024's twin ADR-0025)
/ `RESTACT_PY_RUNNER_SHA` (optional sha256 pin for that runner — the untrusted-Python TCB; same
refuse-on-mismatch behavior as the JS pin),
`RESTACT_DOCS_DIR` (default `docs`) / `RESTACT_RENDER_WASM` (default the built `render-html` path) —
`bootstrap_docs` seeds `docs/*.md` as object data and deploys `docs:renderHTML` if the renderer wasm
is present (ADR-0023), else skips,
`RESTACT_SITE_DIR` (default `site`), `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS` (per-tenant
cumulative caps; enforced on both backends — fuel is debited under isolation too, ADR-0022) /
`RESTACT_QUOTA_WINDOW_SECS` (ADR-0057: fuel/calls tallies expire this many seconds after their
window opened — a per-window budget instead of a lifetime breaker; lazy reset, DB-clock rollover
on PostgreSQL; unset/`0` → lifetime, and storage is never windowed),
`RESTACT_MAX_VERB_FUEL` / `RESTACT_MAX_VERB_MEMORY_MB` / `RESTACT_MAX_VERB_WALL_MS` (M1: server
ceiling each uploader-requested per-verb `?fuel=`/`?mem_mb=`/`?wall_ms=` is clamped to, so a malicious
upload can't self-grant unbounded resources; defaults 100G fuel / 512 MiB / 30000 ms — the wall
ceiling is the real CPU-time bound, so the fuel ceiling stays high; an overflowing
`mem_mb` is rejected `400`),
`RESTACT_BIND` (bind address, default `127.0.0.1:8080`; set `0.0.0.0:8080` to expose),
`RESTACT_CORS_ALLOW_ORIGIN` (ADR-0041: cross-origin access for browser clients — unset/empty → CORS
off (same-origin only, the default, fully backward compatible); set to an exact origin (e.g.
`http://localhost:8090`, or a comma-separated list) or `*` → emit `Access-Control-*` headers + answer
preflight so a browser client served from another origin can call the API. Methods GET/POST/PUT/PATCH/
DELETE/OPTIONS; request headers authorization/content-type/idempotency-key/if-match/if-none-match/prefer/
last-event-id; exposes etag/location/restact-read-set/restact-read-set-coarse (ADR-0083). A configured
origin list additionally admits `Origin: null` for a path-scoped sub-token's cross-origin read (ADR-0092 D6).
**No credentials are reflected** — auth is bearer-token, not cookies, so `*`
stays legal and CORS grants no new authority; deployment config, not advertised in discovery),
`RESTACT_REQUEST_TIMEOUT_MS` (outer HTTP request timeout, default 60000; 0 disables — the SSE
*subscribe* path (a bare-object `GET` with `Accept: text/event-stream`) is exempt, scoped so a verb
invocation can't bypass the deadline by spoofing the header, M2),
`RESTACT_MAX_INFLIGHT` (global in-flight request cap, default 256; 0 disables),
`RESTACT_MAX_WASM_INFLIGHT` (M2: global cap on concurrently-EXECUTING wasm invocations, held until the
wasm actually finishes — independent of the HTTP request, so a burst of slow invocations can't pin the
blocking pool even if their HTTP futures time out; default 256, 0 → unbounded),
`RESTACT_DISABLE_EVENTS` (set `1`/`true` to turn eventing OFF — the COMPLETE kill-switch (M5): the
discovery `event-subscriptions` + `verb-subscriptions` tokens are omitted, host auto-publish + the
guest `event.publish` capability + the subscription-delivery loop go inert (subscription
registration → 501), and the SSE endpoint falls through to the data-plane representation),
`RESTACT_DURABLE_EVENTS` (set `1`/`true` to persist the bounded global event log to `RESTACT_DATA_DIR`
so the SSE replay ring survives a restart; absent → in-memory only, ADR-0039),
`RESTACT_DISABLE_SCHEDULES` (ADR-0045: kill the schedule timer — registration → 501, the `schedules`
token omitted; absent → on) / `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` (registration floor for
`intervalSeconds`, default 10) / `RESTACT_MAX_SCHEDULES` + `RESTACT_MAX_SUBSCRIPTIONS` (per-tenant
caps on live registrations, default 32 each) / `RESTACT_SUB_MIN_GAP_MS` (min gap between two firings
of ONE subscription — the publish→fire→publish loop bound, default 1000),
`RESTACT_CONSISTENCY` (ADR-0013/ADR-0046: the advertised + enforced consistency level — unset/other →
`conditional` (today's per-key last-writer-wins); `atomic-invocation` → a verb invocation's WHOLE
write set (bound instance + bound shared + foreign `set-at` targets, which are then buffered instead
of committing mid-invocation) commits together under sorted per-key locks at frame success and is
discarded in full on a trap or any commit-time refusal; reaches the isolation worker via env, so both
backends commit identically; crash atomicity (an FsStore journal) is deferred. At `atomic-invocation`
the host REFUSES `set-at-if` (`unsupported-consistency`, no compare, no write) and withdraws the
`object-cas` discovery token — ADR-0046 (`set-at-if` at this level); a synchronous CAS commit cannot join
a buffered frame, and re-admission awaits the write-intent journal),
`RESTACT_ADMIN_RESET` (ADR-0047: enable the operator clean-reset `POST /admin/reset` for the
comma-separated subject matchers, e.g. `role:admin` or `public`; unset → the route 404s and the
`admin-reset` discovery token is omitted; a reset wipes ALL tenant state and re-runs the startup
bootstrap — restart-over-fresh-data-dir equivalence; the event `seq` survives for SSE cursors),
`RESTACT_MAX_SSE_STREAMS` (M5: cap on concurrent SSE subscriptions, default 256; 0 → unbounded) /
`RESTACT_SSE_MAX_SECS` (M5: max lifetime of one SSE stream before it ends and the client reconnects
with `Last-Event-ID`, default 3600),
`RESTACT_WORKER_TIMEOUT_MS` (process-isolation worker kill deadline, default 30000),
`RESTACT_ACCESS_LOG` (set `1`/`true` to log data-plane + `GET /v1` access to stderr — method, path,
subject, status; never object values; off by default, ADR-0028),
`RESTACT_MAX_BLOB_BYTES` (binary object-value blob cap, default 8 MiB → 413; a non-JSON `PUT /v1/<obj>`
stores the body as a content-addressed blob with a `$blob` reference — ADR-0053, feature `binary-values`),
`RESTACT_OBJECT_BINDING` (object↔verb coupling, ADR-0030: `implicit` (the default on a host with no authentication configured — verbs and object data
are independent planes; a host with authentication configured defaults to `strict`, ADR-0113, and an explicit `implicit` there boots with a `warning:`), `auto-create` (deploying a verb on a missing object creates
an empty caller-owned object), or `strict` (refuses with 409); in the coupled modes deploying a verb on
an *existing* object requires owning it (so verb-owner ⊆ object-owner; anonymous-open is transparent),
and `DELETE /v1/<obj>` cascades to the object's bound verbs + shared state; advertised in discovery as
`service.objectBinding`),
`RESTACT_ACCESSOR_DISPATCH` (ADR-0031 + ADR-0037: whether a bare-object CRUD request dispatches to a
defined representation **accessor verb**, trying candidates in preference order and dispatching to the
first deployed — `GET`→`:get` then `:list` (collection enumeration), `PUT`→`:update`, `PATCH`→`:set`
(partial/property write) then `:update`, `POST`→`:create`, `DELETE`→`:delete`; **on by default**, set
`off`/`0`/`false` to always serve stored data. When on but no accessor resolves, CRUD serves stored
data unchanged. Advertised as `service.accessorDispatch` + the `active-properties`/
`bare-path-accessor-dispatch`/`set-list-accessors` features. Also ADR-0031: an owner-settable baseline
object policy `$policy` (`{read,write,delete}`, canonical matchers — gates CRUD, default = public-read/
owner-write/owner-delete, feature `object-policy`), and a per-property `inherit` flag for opt-in value
inheritance up the object ancestry (feature `property-inheritance`)),
`RESTACT_LIFECYCLE_HOOKS` (ADR-0039: whether a data-plane mutation fires the bound object's
**lifecycle-hook** verb if deployed — `PUT`→`onCreate` (new object) / `onChange` (existing), `DELETE`→
`onDelete`; reserved hook names must be **actions**, resolved up the ancestry/`{id}` chain, run under
**registrant authority** (ADR-0039: as the hook's OWNER, charged to the owner's quota, with the owner's
identity/`object` capabilities — *not* the triggering caller's, so a hook can't act with the writer's
authority or exfiltrate the writer's identity/data; the triggering subject rides in the payload as
info only) through the normal invoke path (limits/owner-quota/execute-policy enforced), **synchronous +
best-effort** (a hook error is logged and the mutation is kept), and bounded against a
hook→write→hook chain by `MAX_HOOK_DEPTH` (hooks fire on a data-plane PUT/DELETE **and** on an
in-verb `object.set`/`set-at` capability write — both go through `on_object_write`/`on_object_delete`;
MOD-C2 caveat: a hook fired from a capability write under `RESTACT_ISOLATION=process` runs in the
worker, where its compute is **not** charged to the registrant's real quota — a bounded
denial-of-wallet under-count, not a DoS). **On by default**,
set `off`/`0`/`false` to make a deployed hook inert; advertised as `service.lifecycleHooks` + the
`lifecycle-hooks` feature)),
`RESTACT_EGRESS_ALLOW` (ADR-0094: the **mediated outbound call**'s operator destination allowlist —
a comma-separated list of `host[:port]` entries, `host` a DNS name, a `*.`-prefixed suffix, or an
address literal. **Unset → the feature does not exist**: no `mediated-egress` discovery token, and
`RouteContext::mediated_call` returns `None` (an embedder's route answers `404
mediated-egress-unavailable`), so a host that never sets it is byte-identical to one built before
the ADR. The interlock is deliberately ASYMMETRIC: set WITHOUT the ADR-0087 secrets mount in
service, or without `RESTACT_EGRESS_CONNECTOR_PREFIX`, the process **refuses to start** with an
`error:` line naming the missing variable; the mount without the allowlist boots unchanged) /
`RESTACT_EGRESS_CONNECTOR_PREFIX` (required when ALLOW is set: the POSITIONAL prefix connector
objects live under, e.g. `ws/{ws}/connectors` — `*` and `{seg}` both match one segment. It is a rule
about where connectors are **born**, not a call-time allowlist: a data-plane write that CREATES an
object under it must carry its own `$policy` with `write`/`delete` each exactly `["owner"]`, else
the write is refused `connector-birth-ungoverned` (422). Updates of existing objects are untouched,
and connectors outside the prefix stay callable — governed by D1 rules 1 and 3 at call time
(`egress-connector-ungoverned`). The host learns one prefix and nothing about any individual
connector) / `RESTACT_EGRESS_ALLOW_LOOPBACK` (presence-checked
acknowledgement, **deterministic test harnesses only**: a `127.0.0.1`/`::1`/`localhost` allowlist
entry is honored only under it and is a FATAL boot error without it — never silently dropped; boot
prints one `warning:` line naming the override) / `RESTACT_EGRESS_MAX_INFLIGHT` (process-wide
concurrent mediated calls, default 8; exhaustion REFUSES `egress-busy` rather than queueing) /
`RESTACT_EGRESS_MAX_REQUEST_HEADERS` (default 64) / `RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES`
(default 16384) — host constants a connector's `limits` cannot raise, bounding what this host will
FRAME; over either → `egress-bounds-exceeded`, before a socket exists /
`RESTACT_EGRESS_MAX_REQUEST_BYTES` (default 1 MiB) / `RESTACT_EGRESS_MAX_RESPONSE_BYTES` (default
2 MiB) / `RESTACT_EGRESS_MAX_WALL_MS` (default 30000) — the three host ceilings each connector's own
`limits` is CLAMPED to, never raised past.

The reference host also unconditionally serves `GET /openapi.json` — a generated OpenAPI 3.1
document of its LIVE surface (strong `ETag`, `If-None-Match` 304), built from the same descriptor
source discovery redacts from, so it never reveals more than unauthenticated discovery does;
advertised as `service.openapi` + feature `openapi-document` (ADR-0054; `openapi_doc.rs`) — the one
surface with no on/off env var. `RESTACT_OPENAPI_SPEC` (path to an operator-authored OpenAPI 3.1
base document, ADR-0055) has that endpoint MERGE the base with the same live generated parts instead
of serving them bare: `x-restact` + each verb's descriptor always stay live, a documented-and-deployed
verb keeps the operator's own operation object (only its descriptor refreshes), and the base is the
ONLY source of data-plane documentation (no automated inference); absent → unchanged; a bad file is
fatal at startup, `.yaml`/`.yml` parses as YAML else JSON (`openapi/examples/library.openapi.yaml` is
a worked example).

## Architecture (`host/src/`)

- **`lib.rs`** — the **library crate root** + server wiring: the `run`/`run_default` entry points
  (ADR-0052 §3 — the embedding boundary: a downstream crate depends on `restactd`, builds a
  `HostBuilder` with its own native verbs + custom routes via `register_native_verb`/`register_route`,
  and calls `restactd::run(builder)`), `run_worker`, the `build_router` route table, the
  `custom_route_handler` adapter, and the `handle_v1` dispatcher. **`main.rs`** is a thin binary that
  just calls `restactd::run_default()` (the stock extension set). The HTTP handlers are split into per-concern sibling modules over
  the shared **`app_state.rs`** (`AppState` / `BoundedMap` / `Operation`): **`discovery.rs`**
  (`/.well-known/restact` + verb descriptors), **`management.rs`** (`POST /v1/modules` upload + the
  `:verb/{code,policy,meta,props}` management plane), **`invoke.rs`** (function/action invocation,
  idempotency, async operations, per-verb `produces` + the nosniff/CSP hardening), and
  **`data_plane.rs`** (the bare-object **data plane** `GET`/`PUT`/`DELETE /v1/<obj>` — the noun,
  ADR-0023; `DELETE` + the coupled-mode verb cascade are ADR-0030; after a successful mutation the
  engine's `on_object_write`/`on_object_delete` → `fire_hook` (`wasm_exec.rs`) fire the bound object's
  `onCreate`/`onChange`/`onDelete` hook under registrant authority, ADR-0039), and
  **`object_list.rs`** (the **object collection** `GET /v1` — lists the caller's readable objects,
  ACL-filtered via `object_get` so listing ⊆ readable, paginated via `pageSize`/`pageToken`; feature
  `object-listing`, ADR-0028), and **`registrations.rs`** (ADR-0045: schedules + topic subscriptions
  as owner-scoped registered resources — `RegState` (live registry + `registrations.json`
  persistence + env bounds), the `/v1/schedules` + `/v1/subscriptions` handlers, and the firing
  loops: a ~1s schedule sweep (`fire_due_schedules`) and the event-bus-tap delivery loop
  (`deliver_event`), each firing through `Executor::invoke` under the registrant's
  `registrant_principal` authority so quota/limits/isolation apply as for an HTTP request).
  **`egress.rs`** is the mediated outbound call (ADR-0094, feature `mediated-egress`): the
  embedder-facing `RouteContext::mediated_call` surface, connector-record validation, the
  D4 destination affinity (two-sided binding, mount residency, the `read` gate on each reference)
  and the host-side splice — the first and only caller of `SecretsBackend::resolve()` (ADR-0087's
  reserved seam), whose values live in a `SecretValue` newtype that zeroizes on drop and whose
  `Debug` prints `[redacted:secret]`, never a value and never a length —
  born-governed/owner-only checks (at call time AND on the creating write —
  `connector_birth_refusal`, enforced by the ENGINE inside the object write lock, after the
  write-authorization gates, so it costs no extra store read and an unauthorized writer never learns
  whether the object existed), the D8 boot interlock, and D5's send discipline (operator allowlist on
  the DECLARED name; resolve once, verify EVERY resolved address against the blocked ranges, pin ONE
  — so there is no DNS-rebinding window; TLS verification on with SNI and `Host` the declared name;
  redirects refused, never followed) with D6's bounds, response-header allowlist, truncation flag,
  Tier-0 metering and the `egress-audit:` line. Its principal is **not** a parameter and is **never** re-derived from
  `RouteContext.headers` — that field is `pub` and the context is owned by the handler, so a handler
  could otherwise name any principal. `custom_route_handler` resolves it once from the request's own
  headers, before the handler runs, and carries it in a `pub(crate)` field (ADR-0094 A1: a native route that could name a principal could spend any principal's credential).
  RFC 9457 error mapping is in **`http_util.rs`**, the static site + curated docs in **`site.rs`**,
  and verb bootstrap (`bootstrap_demo` / `bootstrap_examples` / `bootstrap_docs`) in **`bootstrap.rs`**.
- **`wasm_exec.rs`** + **`wasm_exec/`** — `WasmtimeExecutor`. **One execution path:** every verb is a
  wasip2 **component** (`bindgen!` on the superset `plugin-object-compose-event-llm` WIT world). Fuel/epoch/memory
  limits, composition (shared budget, runs-as-caller — the `compose.invoke` import is wrapped manually
  in `build_linker` rather than via bindgen so the host can read the calling frame's live store fuel
  and **boundary-debit** the shared pool at each compose call (`HostState.sub_fuel`/`pre_debited`),
  bounding a call tree to ~one budget instead of ~depth× (C3, ADR-0022)), the gated `object` data
  capability (ADR-0023 +
  ADR-0033: `get`/`set`/`get-at`/`set-at`/`shape`/`shape-at`, deadlock-safe snapshot+merge; the read/write
  core lives on `ExecCtx` — `read_object`/`write_object_props`/`object_shape` — shared by the data plane
  and the capability; the write-authorization core is the factored `check_object_write`/
  `check_object_size` in `data.rs`, shared verbatim by the data plane, the buffered capability
  checks, and ADR-0046's atomic commit (`persist_atomic` in `wasm_exec.rs`: under
  `RESTACT_CONSISTENCY=atomic-invocation`, foreign `set-at` writes buffer into `ObjData.foreign`
  and the whole write set commits together under sorted per-key locks — all-or-nothing). **The capability never exceeds caller authority (C1):** the bound `get`/`set`
  resolve through `ExecCtx::buffered_prop_read`/`buffered_prop_write_check` and `get-at` through
  `object_get_at`, all of which apply the SAME whole-object `$policy` gate (`object_read_allowed` /
  `object_policy_from_attrs`) and resolve each property's ACL **registry-wide** against the OBJECT's
  `$owner` — identical to `read_object`/`write_object_props` — so a verb bound to a foreign object can
  read/write only what the runs-as-caller could. Values still come from the per-invocation buffer
  (read-your-writes, merged on success). **Function purity (C2):** each frame carries its verb
  `kind`; a `function` may not mutate observable state — `object.set`/`set-at` and `event.publish`
  return `403 forbidden-side-effect`, and `compose::invoke` refuses a function→action edge (so a
  `GET` root yields a side-effect-free, cacheable tree). Deploy additionally rejects a function that
  declares a call to a currently-deployed action (`400 invalid-call-graph`, `validate_function_call_edges`)
  so a function's advertised call graph stays function-only. The declared call list may include
  **`*:<verbName>` patterns** (ADR-0043, feature `compose-patterns`: dynamic dispatch to any object's
  verb of that name; actions only — a function with a wildcard is a deploy `400`; `call_allowed` in
  `types.rs`). A verb deployed `?runs_as=owner` (ADR-0044, feature `runs-as-owner`, descriptor
  `runsAs`) executes with its OWNER's subject-only authority (setuid-style; the switch is in
  `invoke_core` AFTER the execute check against the real caller, and billing stays the caller's —
  the synthesis is the shared `registrant_principal`, also used by lifecycle hooks). Then the
  ambient `identity` capability
  (ADR-0027: `subject`/`is-anonymous`/`roles`/`scopes`/`groups`/`claim` — a trivial `identity::Host`
  reading `HostState.principal`, ungated like `host.log`), and data-property enforcement
  (`prop_read`/`prop_write_check`: scope/`final`/ACL). The **JavaScript tier** (ADR-0024) registers a
  shared QuickJS runner component (`register_script_runtime`/`script_languages`): a `text/javascript`
  verb's source is stored, then framed with the request input into the runner's `invoke(payload)` and
  *interpreted* under the same limits/capabilities as any component (no per-upload compilation; the
  retired core-module `restact` byte ABI is gone). `wasm_exec.rs` itself retains the execution
  **engine** (the `bindgen!` world, `HostState` + its `Host` impls, `ExecCtx`, and
  `invoke_core`/`run_tree`); the inherent `impl WasmtimeExecutor` is split by concern across
  `wasm_exec/{lifecycle,deploy,manage,data,native}.rs` with the `Executor` trait impl in
  `wasm_exec/executor_impl.rs`, and the pure helpers in `wasm_exec/{types,frame,props}.rs`.
  **Native (host-implemented) verbs (ADR-0052)** are a `DeployedVerb` kind that `invoke_core`
  dispatches to a host fn (`invoke_native`) via `wasm_exec/native.rs`'s `NativeCtx` — the trusted
  analogue of `HostState` reusing the object/compose/event/identity capability logic + an ordered
  `query`, binary `get_bytes` (ADR-0053), and `Accept` negotiation via the `request.rs` root-frame
  thread-local. Registered through `HostBuilder`/`configure_host` (the embedding seam, `main.rs`) in
  both the parent and the isolation worker, so native verbs resolve identically everywhere.
- **`registry.rs`** — verb resolution: keyed on `(object-path-pattern, verb)` with an ancestor walk;
  `Binding` = Entity (`{id}`) / Collection / Unbound. A `DeployedVerb` carries the component content
  `hash` (the lazy-compile/store key; for a `text/javascript` verb this is the shared runner and
  `source_sha256` is the stored script — ADR-0024), `imports` (the capability manifest),
  `allowed_calls`, the `PropertyDef` declarations, and `granted_compose`/`granted_data` grants. A
  `native` handle (ADR-0052) marks a host-implemented verb — a DEFAULT an uploaded verb at the same key
  shadows (`most_specific` ranks `(specificity, is_uploaded)`; un-deploying re-exposes the native).
  `resolve_property` walks the ancestry to find a property's declaration + owner + def-path (for the
  data plane and `object.get-at`).
- **`store.rs`** — `Store` trait: `MemStore` (ephemeral) and durable `FsStore` (content-addressed
  `blobs/`, `deployments.json`, per-object attribute `state/`, and an `objects.json` path index
  backing `list_objects`/`GET /v1` since the `state/<sha256(path)>.json` filenames don't preserve the
  path — ADR-0028; `@shared/<def-path>` keys hold `shared`-scoped properties). The ordered
  `query(prefix/order_by/predicate/cursor)` primitive (ADR-0053) backs `GET /v1` (`query_objects` adds
  the ACL filter), the native `query` capability, and — since ADR-0071 — the UPLOADED-verb
  `object.query` binding (`ExecCtx::verb_query`, which is `query_objects` with the page size clamped
  to `MAX_VERB_QUERY_LIMIT`) — a default scan on Mem/Fs, an indexed SQL query on
  PostgreSQL. Binary **object values** reuse the blob store: a `$blob` attribute reference points at
  the content-addressed bytes (`object_put_blob`/`object_get_blob`, ADR-0053). The per-key write lock
  is a fixed striped array (`coordinator.rs`), not an unbounded map.
- **`policy.rs`** — verb policy and per-property ACLs share one **canonical subject matcher** vocabulary
  (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`, ADR-0007/ADR-0032, plus the
  per-instance `prop:<name>` of ADR-0042 — "the subject named by THIS object's `<name>` value",
  valid only in property ACLs + object `$policy` (where instance attrs exist, threaded via the
  `matches_ctx`/`allows_*_ctx` variants), rejected `400` in verb policy; feature `prop-matchers`):
  each verb-policy action (`read`/`execute`/`write`) is an OR-list of matchers (`Policy::allows`
  grants if any match), with `public`/`owner` the defaults; the stored record accepts a single
  string or an array (backward-compatible). `auth.rs` = the identity
  chain (trusted forwarded header + HS256 JWT) → `Principal`; **`oidc.rs`** = generic OIDC/JWKS
  RS256/ES256 verification (ADR-0026 Phase 2; `jsonwebtoken` 10 on its pure-Rust `rust_crypto` backend
  — so the JWT/JWKS path is C-free — + a `ureq` HTTPS JWKS fetch behind an
  injectable seam, run off-reactor via `spawn_blocking`).
  **Advisory watch:** `rust_crypto` pulls the `rsa` crate, which carries `RUSTSEC-2023-0071` (Marvin
  Attack, no fix released). It is **ignored in `deny.toml`** because it targets RSA *private-key
  decryption* timing and `oidc.rs` only does public-key *signature verification* (no private key) — so
  it does not apply. **Remove the `RUSTSEC-2023-0071` ignore from `deny.toml` once the `rsa` crate ships
  a fixed release** (track [RustCrypto/RSA#626](https://github.com/RustCrypto/RSA/issues/626)).
  `quota.rs` = per-tenant quotas.
  `executors.rs` = the `Executor` trait seam. `process_exec.rs` = the process-isolation backend
  (worker subprocess; carries the full principal).

**`conformance/`** is a black-box suite that gates each check on the discovery document's advertised
features and runs against any compliant server.

## Conventions & constraints

- **Frozen contract.** The WIT world `rest-act:plugin@0.1.0` (`wit/world.wit`) is frozen — don't
  break it. New capabilities are added **additively** in the same package (e.g. `wit/object.wit`'s
  `object` interface + `plugin-object`/`plugin-object-compose` worlds, ADR-0023) so existing
  components keep linking; `world.wit` itself stays byte-unchanged. The host binds the superset world.
- **x-restact schema** (`openapi/x-restact-extension.schema.json`) is strict (`additionalProperties:
  false`); extend via new `$defs`, then `python3 openapi/scripts/validate.py`.
- **Decisions** live in `spec/decisions/` (ADRs 0001–0114; frontmatter + a generated index, `make adr-check`); deferred work is a GitHub issue (`gh issue create`: one type label, an `area:*` label, the Project's Program field; never a markdown row or a `D-` id; close with `Closes #n`; see `DEFERRED.md`). When you
  make a non-obvious design decision, add/extend an ADR.
- **Worker stdout is sacred:** in the `RESTACT_WORKER` subprocess path, only the response goes to
  stdout — all diagnostics use `eprintln!` (stderr). Don't `println!` on that path.
- **Optional features are discovery-gated** and advertised in `service.features`; a verb may require a
  feature and the host returns `501` if unsupported. Keep new features optional + advertised.
- Tests are the source of truth: extend `scripts/spike-smoke.sh` (fast, local) and the conformance
  suite when you change observable behavior; both must stay green on **both** executor backends.
- **`plugins/` ships the AI-agent skills** (Claude Code marketplace at `.claude-plugin/marketplace.json`
  + Codex/Cursor via `plugins/install-skills.sh`). Skills are self-contained per plugin (Claude caches a
  plugin dir wholesale), so schema/template copies are VENDORED — never hand-edit them; edit the
  canonical source and run `make plugins-sync`. `make plugins-check` (in `make ci`) lints skills and
  fails when a canonical doc behind a distilled cheat-sheet changes (re-bless with
  `./plugins/tools/sync-vendored.sh --update-lock` after reviewing); `make plugins-e2e` drives the
  client-plugin scripts against a live local host, plus (M5) an MCP phase that builds `verbsmith` and
  drives `restact-client`'s bundled bridge (`plugins/restact-client/mcp/verbsmith-bootstrap.sh`) as an
  MCP client over stdio. That bootstrap script `exec`s a resolved `verbsmith` binary (a
  `VERBSMITH_BOOTSTRAP_BIN` override, else a pinned-release download, else a `cargo install --git`
  fallback); the pinned release tag/shas live in `verbsmith-pins.env`, updated per the release ritual
  in `plugins/README.md` via `plugins/tools/update-mcp-pins.sh <tag>`. If you change the HTTP surface,
  update the affected `plugins/**/references/*.md` cheat-sheets in the same PR.
- **Secrets never reach a commit.** `.githooks/pre-commit` runs gitleaks (pinned in `mise.toml`,
  rules in `.gitleaks.toml`) over the staged changes; `make bootstrap` sets `core.hooksPath`, or
  run `git config core.hooksPath .githooks`. `make secrets-scan` (in `make ci`, and CI's
  `supply-chain` job) scans the whole history; the 7 reviewed test-fixture findings are
  fingerprinted in `.gitleaksignore` (restact#301). Never `--no-verify` past a finding: a real
  secret is unstaged and rotated; a false positive gets an inline `gitleaks:allow` or a
  `.gitleaksignore` fingerprint, with Chris's OK.

## Orchestration

- The main session is the **orchestrator**: it brainstorms, plans, dispatches specialists,
  reviews their work and integrates it. It does not implement beyond trivial single-file fixes.
  Each specialist gets a self-contained brief, never the conversation history. Prefer subagents
  for research, exploration, test runs and verification, so only conclusions come back.
- **TDD by dispatch order:** test-engineer writes the failing tests before an implementer is
  dispatched, and the implementer makes them pass without weakening them. **code-reviewer**
  reviews every task's diff before it is done; findings are fixed and re-reviewed. docs-keeper
  updates docs as part of every program close, not after.
- **Model tiers:** implementers run on sonnet; design, review and board work (architect,
  code-reviewer, `board-*`) runs on Opus at `effort: xhigh`. **No agent runs on Fable** (Chris,
  2026-09-08: Fable is for the main session only). Each agent file pins its `model:`. A dispatch
  of a non-roster type (general-purpose, Explore, Plan) must set `model:` explicitly, or it
  inherits the main session's model.
- **Scope a dispatch to about 150 turns** (one implementer per file cluster or failing-test group).
  A larger task becomes two dispatches, with a state brief written by the agent that finishes the
  first (done, not done, `git diff --stat`, the exact next command). Split between invariant units,
  never inside one. `maxTurns: 400` is a runaway guard, not a budget.
- **Context hygiene, here and in every brief:** read logs with
  `grep -niE 'fail|error|panic|mismatch|EXIT=' LOG | tail -50`, never `cat`; search with `rg`,
  never `grep -r` from the root, which crawls `target/`, `examples/*/target/` and `.superpowers/`;
  read big docs (this file, the draft, `docs/configuration.md`) by heading. Each agent file
  carries the full block.
- **Issues and PRs are kept managed** (Chris, 2026-10-08). Every fix has an issue and every PR
  names the issues it touches (`Closes #N` full fix / `Part of #N` partial or stacked / `Refs #N`
  related). A follow-up found in review becomes an issue. A stacked PR, whose base is a feature
  branch, closes nothing. After every merge, confirm the linked issues closed. Keep labels, the
  Program field and the Project column current. Sign every body and comment "Posted by Claude (AI
  assistant) on behalf of Chris Byrd".
- **Standard changes escalate.** A change to the draft or a registry (a PR to
  stackumi/restact-specs), to `wit/`, or to the x-restact schema needs Chris's approval, and so
  does contradicting an accepted ADR. An agent that needs one stops and escalates to the orchestrator; it never works around the standard. Send a major
  proposal through the `expert-board` skill when Chris asks for a board review.
- **Graft first for code-structure questions** ("where is X / who calls Y") over
  `.rs`/`.js`/`.ts`/`.py`, before a broad `rg` sweep: `graft callers` / `graft ask` / `graft map`
  (the CLI, or the MCP server in `.mcp.json`) and `graft/INDEX.md`'s `## Concepts` nodes. `callers`
  is exact, while `ask` is keyword-ranked, so treat its hits as leads. Shell scripts, `spec/decisions/`,
  `docs/`, `wit/`, `openapi/` and the `Makefile` are unindexed, so "no hits" there means
  not-indexed. `graft/` is a gitignored local cache (Chris, 2026-10-14). Run `make graft-build`
  once per checkout, never bare `graft build`. The six hand-authored concept nodes are tracked
  in `docs/graft-concepts/`, and the build copies them in. When a seam one describes moves, edit
  it there in the same change.
- **Session continuity.** Each session keeps its own handoff file
  (`.claude/HANDOFF-<program>.md` or `.superpowers/sdd/<program>/HANDOFF*.md`). One of its first
  3 lines must say `session <first 8 hex of the session id>` (the id is in the scratchpad path).
  `.claude/HANDOFF.md` is only the shared pointer index. Rewrite the handoff (don't append) when
  a task or phase completes, when a subagent is dispatched or returns, after an unplanned
  decision, and before a long build. Auto-compaction is held until the handoff is less than
  30 minutes old (`.claude/hooks/pre-compact.sh`; it fails open after 15 minutes). Past ~200K
  tokens a PostToolUse reminder asks for the rewrite. After a reset, the SessionStart hook prints
  the handoff: resume from its "Next" line. `bash .claude/hooks/selftest.sh` pins all of this.

| Agent | Role | When to dispatch |
|---|---|---|
| `architect` | Design, plans, ADR drafts, trade-offs; never code. | Before implementation of anything cross-cutting or ADR-worthy. |
| `host-engineer` | `host/`, `conformance/`, `wit/` (additive), `sdk/`, `examples/` incl. the runner TCBs. | Any host, capability, store, auth or SDK change. |
| `mcp-engineer` | `mcp/` (verbsmith bridge). | Any bridge change. |
| `test-engineer` | Failing tests first: cargo, `scripts/*-test.sh`, spike-smoke, conformance, `mcp/scripts/m*`. | Before every implementer dispatch. |
| `code-reviewer` | Diff vs invariants, the standard, the brief and test quality. | After every implementation, before done. |
| `docs-keeper` | README, CLAUDE.md, `docs/`, ADRs, plugin cheat-sheets. | Every program close; after non-obvious decisions. |
| `board-*` (6 experts + researcher) | The expert board. | Only via the `expert-board` skill. |

Skills: `verify-green` (which gate to run, flake triage), `run-host` (a local host on :9180),
`expert-board`, `graft`.

# Compact instructions

When compacting, preserve verbatim: Chris's rulings in force; every open PR number with its CI
state; every active agent's name, brief path and last reported state; the SDD ledger path under
`.superpowers/sdd/`; and the "Next" line of this session's handoff. Drop tool output, file
contents and exploration before dropping any of these.
