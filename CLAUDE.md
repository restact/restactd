# CLAUDE.md

Guidance for working in this repo. See [`README.md`](README.md) for the pitch and
[`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md) for the conceptual model.
The specification (the core draft, four extension drafts (Objects, Events, Delegation, Connectors), the
Presentation draft, concepts, registries) is the separate repo restact/restact. Its checkout sits beside the
main checkout, so from any worktree it is
`$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/../restact`; the
agent files write it as `restact/<file>`.

## What this is

**REST:ACT** — a protocol (and Rust reference implementation) that extends REST so clients invoke
sandboxed WebAssembly **verbs** over HTTP: `GET /act/obj:fn` (function, safe/cacheable) and
`POST /act/obj:action` (side-effecting). Verbs are capability-confined, metered (fuel/epoch/memory),
compose under one shared budget, run-as-caller, and — via the gated `object` capability (ADR-0023,
extended by ADR-0033 with `set-at`/`shape`/`shape-at`, ADR-0061 with `set-at-if`, ADR-0230 with `update-at`/`update-at-if`, ADR-0071 with
`query`/`query-select`, ADR-0080 with `path`, ADR-0127 with `remove`/`remove-at`, feature `object-remove`, and ADR-0208 with `delete`/`delete-at`, feature `object-delete`, plus `remove-bytes`/`remove-bytes-at` under `object-binary-write`) —
**act on the server-side data of the object they're bound to** (`get`/`set`/`get-at`/`set-at`/`shape`, ACL- and
scope-aware) and **read a whole ACL-filtered, cursor-paginated PAGE of objects under a path prefix**
(`query`, feature `verb-object-query` — the same page loop `GET /act` uses,
with a host-clamped per-call page cap) and **learn the CONCRETE path of the object they are bound
to** (`path`, feature `object-self-path` — the invoked object, never the deployed `{id}` route
pattern, so a verb can address itself without a stored self-reference; ADR-0080); that data is also
a plain noun (`GET`/`PUT /act/<obj>`). They can also **read their
runs-as-caller** via the *ambient* `identity` capability (ADR-0027: `subject`/`subject-kind`/`is-anonymous`/
`roles`/`scopes`/`groups`/`claim` — ungated, like `log`; `groups` is feature `caller-groups`). The subject a verb
reads is **pairwise** by default (ADR-0173: a keyed HMAC over the verb owner and the caller, never the real
subject; `claim()` withheld; `RESTACT_IDENTITY_DISCLOSE_REAL` restores the real one), and `set-subject`/`set-subject-at`
under the `object` capability store the real subject for `prop:` matchers. A caller can bound every write of one call tree with the `Restact-Write-Scope` request field (deny-only, ADR-0187; `docs/http-api.md`). A verb deployed with `http=true` can also **shape its own HTTP
response** (status, a few header fields, `Location`, content type) and read declared request header fields and query parameters (`request.query`/`query-all`, feature `verb-http-query`, ADR-0207; every verb call and object-path request refuses an undeclared query name `400`, and a verb property refuses any, ADR-0216), through
the gated `request`/`response` interfaces (feature `verb-http-handler`, ADR-0161; `docs/authoring-verbs.md`). Every verb is a wasip2
component; a JavaScript tier (ADR-0024) is *interpreted* server-side by a shared embedded-QuickJS
runner component, and a Python tier (ADR-0025) likewise by a shared embedded-**monty** runner (both
no per-upload compilation). The threat model is **untrusted, possibly malicious uploads** from day
one.

## Toolchain gotchas (read first)

- **Rust is pinned to an exact version, not `stable`.** `mise.toml`'s `rust` entry is the source of
  truth; `rust-toolchain.toml`'s `channel` mirrors it for rustup-only callers and CI, and the
  workspace `rust-version` in `Cargo.toml` is its major.minor (the code is promised only on that
  version and newer). `make check-toolchain-pin` (CI's `static` job) fails on any disagreement.
  **Bumping Rust = edit all four together** (the fourth is the `rust:` tag and digest of the Dockerfile's builder and runners stages), fix whatever the new clippy reports, and re-run
  `make clippy clippy-features clippy-guests`. CI installs the pin through
  `.github/actions/rust-toolchain` (reads `rust-toolchain.toml`); never reintroduce
  `dtolnay/rust-toolchain@stable` — Rust 1.99.0 deprecated `AtomicU64::fetch_update` and turned
  every unpinned `-D warnings` clippy run red the day it shipped (2026-10-01).
- **The host binds `127.0.0.1:8080`.** Only one instance at a time; restart by killing whatever is
  *listening on that port* — `lsof -tiTCP:8080 -sTCP:LISTEN | xargs -r kill` (not an isolating host; see below) — **never**
  `pkill -f target/debug/restactd`: that regex matches by binary path, not port, so it kills
  every restactd on the machine, including other sessions' hosts on unrelated ports (`make
  kill` kills by port: `RESTACT_BIND`'s, default 8080). Run it in the background when you need it
  to persist across steps. Concurrent sessions each need a free port: run a
  local host on `RESTACT_BIND=127.0.0.1:9180` (the `run-host` skill). The black-box suites
  (`scripts/*.sh`, `cli/scripts/mcp/m*.sh`) honour `RESTACT_TEST_PORT=<free port>` (default 8080; use
  9181+ so they don't reap a `run-host` host on 9180); their cleanup is port-scoped, never
  `pkill -f`, and they exit 2 if a non-restact process holds the port (restact#300).
- **Guests build with `cargo-component`** (target `wasm32-wasip2`); `examples/` and `sdk/` are
  **excluded from the Cargo workspace** (the workspace is `host` + `host/cwasm` (the two reviewed `unsafe` sites, ADR-0119) + `conformance` +
  `cli` (the `restact` client core, the command line, and the `restact mcp` bridge in `cli/src/mcp/`, see
  `cli/CLAUDE.md`)).
- **The `restact-sdk` crate** (`sdk/rust/`, ADR-0036) is the ergonomic alternative to hand-managing a
  `bindings` module: a verb is a `cdylib` depending on `restact-sdk`, implementing the `Verb` trait +
  one `export_verb!` line, with the world chosen by Cargo feature (`compose`/`object`). SDK-authored
  verbs build with **plain `cargo build --target wasm32-wasip2`** (the SDK carries the wit-bindgen
  export — no cargo-component); their artifacts land under `wasm32-wasip2/release/`, not the cargo-
  component examples' `wasm32-wasip1/`. The bindings are generated in the
  SDK's `build.rs` (`wit-bindgen-rust` 0.64 as a build dependency, `generate_to_out_dir`) and
  included from `OUT_DIR`.
- **The JavaScript tier** (ADR-0024) is *interpreted*, not compiled: the trusted QuickJS runner
  component (`examples/js-runner/`) is built once with `scripts/build-js-runner.sh`
  (needs `cargo-component`; the `rquickjs` build fetches a WASI SDK + compiles QuickJS from C). A
  fresh checkout that skips it just starts without the JS tier (discovery omits it; `PUT
  text/javascript` → 415).
- **The Python tier** (ADR-0025) is the same shape: the trusted **monty** runner component
  (`examples/py-runner/`) is built once with `scripts/build-py-runner.sh` (needs `cargo-component`;
  pure Rust — no WASI SDK / C — but fetches the pinned `monty` crate). monty comes from crates.io, pinned
  to an exact version (`=1.4.0` in `examples/py-runner/Cargo.toml`, with `monty-types`,
  `monty-alloc` and `monty-macros` at the same version, + committed `Cargo.lock`). A fresh checkout that skips it just starts without the Python tier (`PUT text/x-python` →
  415). The runner has no Python preamble — `log`/`api_root`/`compose`/`compose_limited`/`publish` are monty external functions and `obj`
  (the `object` capability) and `caller` (the ambient `identity` capability, ADR-0027:
  `caller.subject()`/`subject_kind()`/`is_anonymous()`/`roles()`/`scopes()`/`groups()`/`claim()`) are host dataclasses whose
  methods bridge to the matching WIT import. (The JS runner exposes the same identity as a `caller`
  global, camelCased: `caller.subject()`/`subjectKind()`/`isAnonymous()`/`roles()`/`scopes()`/`groups()`/`claim()`.)
- **`curl` + bound-verb routes:** `{id}` must be passed with `-g` (globoff) or URL-encoded as
  `%7Bid%7D`, else curl's glob expansion mangles it. `restact` (docs/cli.md) sends it as written.
- **Scripts give `mktemp` a template under `${TMPDIR:-/tmp}`** (`mktemp -d "${TMPDIR:-/tmp}/<name>.XXXXXX"`).
  Bare `mktemp` ignores `TMPDIR` on macOS and uses the per-user Darwin temp folder, which a sandboxed
  session cannot write (`mkdtemp failed ... Operation not permitted`); `TMPDIR` is the only place it can (restact#823).

## Build / run / test

A top-level **`Makefile`** wraps everything below — `make help` prints the grouped target list.
Handy aggregates: `make build-all` (host + example verbs + both runners), `make ci` (the full CI
gate set), `make suites` (the CI `suites-host` and `suites-lanes` jobs), `make docker-build` / `make docker-run`. The raw
commands still work:

```sh
cargo build -p restactd && cargo build -p restact   # make build; restact is the client CLI (docs/cli.md, ADR-0128)
RESTACT_SEED_DIRS=examples:docs RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160 cargo run -p restactd   # serves :8080 (API + example content; no website, `make playground` serves the static playground, ADR-0194) — make run
python3 openapi/scripts/validate.py                      # x-restact schema + examples + docs

./scripts/spike-smoke.sh        # ~290 black-box assertions; builds+starts its own host
./scripts/conformance-test.sh   # full conformance suite, run twice (in-process + process-isolation)
./scripts/auth-test.sh ./scripts/quota-test.sh ./scripts/isolation-test.sh
./scripts/checkpoint-test.sh  # durable store: restart persistence (ADR-0016), checkpoints (ADR-0048) and clean-reset (ADR-0047), both backends
./scripts/object-delete-test.sh # verb-side object delete and binary-value removal (restactd#2234): delete/delete-at, remove-bytes, strict-binding refusal, governing anchor, trap-after-delete per consistency level, one onDelete event and hook, in-process and under isolation, both binding modes
./scripts/cas-test.sh         # object plane, both backends: If-Match + obj.setAtIf CAS (ADR-0061), obj.path() self-path (ADR-0080), atomic-invocation (ADR-0046), property removal (ADR-0127), object-capability parity, policy inheritance (ADR-0062), governed creation (ADR-0085), refusal-detail identity scrub (restactd#1495)
./scripts/verb-contract-test.sh # verb boundary, both backends (needs both runners): attested host codes (ADR-0147), invocation write scope (`Restact-Write-Scope`, ADR-0187), the http switch off after a restart (ADR-0161), fenced records under isolation, the 1024-byte object path cap, queued JS promise work, the playground CORS preset (ADR-0194), the caller's own access to a verb (`GET :verb/access`, ADR-0201)
./scripts/http-verbs-test.sh  # HTTP-shaped verbs (ADR-0161): request-header ceiling, declared query parameters and the undeclared-name refusal (ADR-0207), composition/registrations/accessors, the SDK world, Idempotency-Key claim fate, both backends (needs the py runner)
./scripts/publish-policy-test.sh # who may publish to a topic (ADR-0223): the `publish` list of `$policy`, `code:` entries and the host default, in-process and under isolation, filesystem store (needs both runners)
./scripts/oidc-test.sh          # generic OIDC/JWKS RS256/ES256 verification over a live local JWKS server (ADR-0026 Phase 2; needs node)
./scripts/object-binding-test.sh # object-binding modes (implicit/strict) + DELETE cascade, both backends (ADR-0030)
./scripts/accessor-test.sh      # object policy ($policy) + property inheritance (inherit) + accessor-verb dispatch (:get/:list/:update/:set/:create/:delete), both backends (ADR-0031, ADR-0037)
./scripts/native-test.sh        # native (host-implemented) verbs over HTTP (RESTACT_DEMO_NATIVE=1): discovery, GET dispatch, native query + accessor dispatch, native ACTION writes (incl. isolation worker→shared-store persistence), Accept negotiation, + run-as-caller scoping under HS256 auth (alice vs bob), both backends (ADR-0052/0053)
./scripts/binary-test.sh        # binary/blob object values: a non-JSON PUT stores a content-addressed blob ($blob ref), GET serves bytes + Content-Type + ETag, conditional 304 + overwrite + RESTACT_MAX_BLOB_BYTES cap (413), both backends (ADR-0053); also the events leg: a binary write (data plane or verb `set-bytes`) publishes onCreate/onChange, in-process, atomic-invocation and process isolation (ADR-0157)
./scripts/lifecycle-test.sh     # lifecycle hooks (onCreate/onChange/onDelete) fire on data-plane PUT/DELETE under registrant authority; deploy gate + best-effort + RESTACT_LIFECYCLE_HOOKS=off, both backends (ADR-0035 + ADR-0039)
./scripts/schedule-test.sh      # schedules + topic subscriptions as registered resources (/act/schedules, /act/subscriptions): live timer firing, burst-free restart resume, subscription delivery off the event-bus tap, kill switch, M3 + owner scoping, both backends (ADR-0045); on PostgreSQL when RESTACT_DATABASE_URL is set
./scripts/access-recipes-test.sh # the requests of docs/concepts/access-control.md, run as the page prints them (share with one person, a group somebody else looks after, block a sender), both backends (needs the JS runner)
./scripts/query-test.sh         # verb-tier object query (obj.query, feature verb-object-query): order/predicate pushdown, keyset pagination, the host-clamped per-call limit cap, ACL parity with get-at under HS256 auth, both backends (ADR-0071)
./scripts/pairwise-identity-test.sh # pairwise caller identity (ADR-0173): a verb's subject() is the same keyed name for every verb of one owner and differs across owners, claim() withheld, set-subject* writes the real subject for prop: matchers, the boot refusal and `restactd identity-key create`, DISCLOSE_REAL, in-process and under isolation, both backends
./scripts/replay-floor-test.sh # event replay stops at an authorization change (ADR-0158): a policy narrow-and-restore, a change to a property a `prop:` read matcher names (data plane, verb commits, isolation `pending`), an ancestor policy created/changed/removed or deleted (tombstone), online and offline reown, durable restart; a cursor resume gets one gap without missed, a fresh subscribe none, both backends
./scripts/lent-authority-test.sh # lent authority (ADR-0196): below a `runs_as=owner` switch, a hook's root and in a schedule or subscription firing, a composed verb runs only code its owner wrote with full authority (503 `unavailable` for another writer, 403 `delegation-bound` for a delegated one), the owner's own code write ends it, natives exempt, in-process and under isolation
./scripts/refuse-subject-test.sh # refused subjects (`restactd subject refuse`/`allow`): every sign-in path, delegation, firings, hooks, `runs_as=owner` verbs, open event streams, calls already running and list faults, in-process and under isolation (needs the JS runner; the PostgreSQL cells run from postgres-test.sh)
./scripts/py-parity-test.sh    # Python-tier parity (needs the py runner): obj.path()/obj.query()/obj.set_at_if(), caller.actor()/caller.invoker(), ACL parity under HS256 auth; the object cells run on both backends, the cap and HS256 legs in-process only
./scripts/egress-test.sh        # mediated outbound call (RouteContext::mediated_call, feature mediated-egress): the D8 boot interlock's fatal cells + asymmetry, the creating-write rule, a credentialed round trip, the D7 scrub/floor planes live (origin received the value; the caller's response, stdout+stderr and every stored object did not), both backends (ADR-0094)
./scripts/llm-test.sh           # the `llm` capability against a stub provider on loopback (needs both runners), in-process only: dropped content, joined text and the stop reason from a JS and a Python verb, and the 403 without `llm=allow`
./scripts/transport-test.sh     # Host allowlist (forged Host refused, /healthz exempt), cross-origin (CSRF) refusal incl. /mcp and the identity-header case, non-loopback bind interlock; both backends (ADR-0117)
./scripts/body-budget-test.sh   # per-node request-body byte budget (RESTACT_MAX_INFLIGHT_BODY_BYTES) and the anonymous shares of it and of the request slots (429): 503 + Retry-After when full, bodiless exempt, async inputs stay charged, `off`, boot refusal of malformed limit variables, both backends (ADR-0165, ADR-0170)
./scripts/response-budget-test.sh # per-node response byte budget and send buffer (ADR-0169): safe-method 503 vs write wait, replay charge, live-window gaps, SO_SNDBUF queue bound, boot refusals, both backends
./scripts/connection-limit-test.sh # connection bounds (ADR-0166): the cap resets at accept, the header deadline and keep-alive idle close, the send-stall deadline, the 128 KiB head limit (`414`/`431`), the open-file raise, the probe listener, the bounded stop on SIGTERM (streams end, unstarted requests `503`, the drain deadline, a second signal), boot refusals; both backends
./scripts/body-deadline-test.sh  # total request-body deadline: a trickled body is cut with 408 (SSE-shaped GET and POST), a verb that outlives the outer request deadline answers 504, permits return, a bodyless SSE subscribe stays exempt; both backends (restact#215)
./scripts/plugins-e2e.sh        # `restact`, `restactd token mint` and the remaining plugin scripts driven end-to-end against a local host (auth + strict binding; needs the JS runner) — `make plugins-e2e`
./scripts/build-examples.sh     # build the Rust example verbs (render-html, obj-probe, …) via cargo-component, + the restact-sdk examples (word-count-sdk/summarize-sdk) via plain `cargo build --target wasm32-wasip2` (ADR-0036)
./scripts/build-js-runner.sh    # build the trusted QuickJS runner component for the JS tier (cargo-component; fetches a WASI SDK)
./scripts/build-py-runner.sh    # build the trusted monty runner component for the Python tier (cargo-component; pure Rust, fetches the pinned monty crate)
./scripts/seed-test.sh          # startup seeding (RESTACT_SEED_DIRS, ADR-0193): records, restart, tenant protection, plan errors, optional skips, reset, the repository bundles, both backends
make mcp-black-box              # the `restact mcp` bridge's six black-box suites (cli/scripts/mcp/m0-core, m4-transport, m7-data-blobs, m9-admin-reg, m10-auth-delegation, m14-http-verbs; named sections, exact row counts); needs the JS runner
```

**Container:** the self-contained multi-stage `Dockerfile` builds the host + example verbs + both
runners into a slim non-root image that binds `0.0.0.0:8080` and persists to a `/data` volume
(`make docker-build && make docker-run`). The scripting tiers are on by default
(`make docker-build-core` omits them). `.github/workflows/docker.yml` is a `workflow_dispatch`-only build and
structure/boot check on a GitHub-hosted runner; it never pushes. `.github/workflows/release.yml` builds and publishes the
release images to `ghcr.io/restact/restactd` on `v*` tags.

Every host `RESTACT_*` environment variable (defaults, units, refusal behavior, ADR links) is
tabulated in [`docs/configuration.md`](docs/configuration.md); read it by heading. The bridge's
`RESTACT_MCP_*` variables are in [`cli/docs/mcp/README.md`](cli/docs/mcp/README.md). The postures
below are the ones a session can break by not knowing them:

- **Delegated-aud posture.** A verified token whose `aud` names `restact-delegated` is never an ordinary
  bearer. HS256 refuses it `401` unless delegation is live and the host recognises it; an OIDC token naming it
  is refused `401` unconditionally (delegated tokens are HS256-only), and is not a fall-through to HS256.
- **HS256 tokens must expire (ADR-0176).** An HS256 token with no `exp` is refused `401` (no switch turns
  that off), and `RESTACT_JWT_MAX_TTL_SECS` (7 days by default; `off` or `0` removes the cap, the floor is 1 h, a
  malformed value refuses boot) refuses one whose `exp` is further ahead, plus 60 s of leeway, so a fixture minted with `exp: 9999999999` gets `401` on a default host. Mint test
  tokens with `exp = now + N`, N within the cap.
- **Consent before `set-subject` (ADR-0181).** On a pairwise-subject host, `set-subject`/`set-subject-at` from a frame not on its verb owner's chain needs the `identity:disclose` scope (never a delegated credential), so a fixture minted without it gets `403`. The owner's chain is a root frame whose principal owns the verb, a `runs_as=owner` frame, or a composed child of such a frame whose principal owns its own verb; it is exempt, delegated or not.
- **Lent authority runs only owner-written code (ADR-0196, ADR-0197).** Below a `runs_as=owner` verb, below a hook's root and in a schedule or subscription firing, a non-native verb that does not switch itself runs only if its owner wrote its current code with their own full credential: another principal's, an agent's or a seeded verb's code gets `503` `unavailable` (a firing records an `error`), the owner's delegated write `403` `delegation-bound` (a firing records `skipped`). A fixture that fires, hooks or composes under `runs_as=owner` a verb written by another principal, an agent or a seed gets those answers, so deploy the child with its owner's own bearer. The child must also be owned by the lender, or by the owner the caller recorded for that exact `calls` edge when it was saved (a firing: when the registration was created); a `*:` pattern or a shadowing definition of another owner gets `503` (ADR-0197).
- **Trusted authors (ADR-0227).** With `RESTACT_TRUSTED_AUTHORS` set (`sub:<id>`, `seeded`, or `none`; off by default), a verb that holds `object`, `compose`, `event` or `llm` and does not run as its owner answers a signed-in caller `403` `forbidden`, and is not listed to them, unless they or a listed author own it and saved its current code. A fixture that sets it lists the account that deploys its verbs, and `seeded` for seeds.
- **Who may read `invoker()` (ADR-0241).** Below another account's verb, caller-run or owner-run, `invoker()` ends the verb `403` unless the verb it calls lists that account in `invokerVia`, and every verb on the way, one of the reader's own owner included, runs code its owner saved with their own full credential (an agent's save counts only on the originator's own verb; seeded code needs `sub:anonymous`). A fixture that composes across accounts and reads the name sets the list and deploys with the owner's bearer.
- **Grant flags (ADR-0205).** A verb holds `event`, `llm` or `webhook` only when deployed with `event=allow`, `llm=allow` or `webhook=allow`; `object` and `compose` are granted unless denied. A fixture whose verb publishes or calls a model without the flag gets `403` `forbidden` at the call, and every script action deployed without an `event` flag carries an `event is withheld` string in the `201` `warnings`, so a test that counts warnings sends the flag or `event=deny`. `webhook=allow`, and `llm=allow` on a host without `llm-connector`, are `400`. A redeploy that omits a flag keeps the stored grant.
- **Publishing needs a stored topic and an admitted publisher (ADR-0223).** An object's `$policy.publish`, else `RESTACT_EVENT_PUBLISH_DEFAULT` (`owner,code:owner`), decides who publishes to its topic. A fixture that publishes to an object stores it first and publishes as a principal or code the list admits; at a path with nothing stored and no anchor, `owner` and `code:owner` match nobody, so the verb gets `403` `forbidden`. A verb redeployed with a delegated token no longer matches `code:`.
- **A new object is private (ADR-0226).** An object without a `$policy` is read, written and deleted by its owner only (public-read when `anonymous` owns it or nobody does); `$policy.read` or `inherit: ["read"]` on a folder above shares it. A fixture where another principal reads an object, or its events, or a hook's owner does, needs one of the two.
- **M3 posture.** Once ANY auth is configured (HS256, OIDC or a trusted identity header), an anonymous caller may not
  mutate (deploy, `:verb` management writes, data-plane PUT/PATCH/DELETE return `401`); reads and
  public action invocation stay open (but `?meta=policy` is `404` to it, since it may set no `$policy`). With no auth configured the deployment is intentionally
  open. The subject `anonymous` is reserved: a credential naming it is refused `401`, and a
  stored grant whose subject is `anonymous` never yields a delegated principal. An anonymous
  caller also owns no async operations, schedules or subscriptions (respond-async ignored,
  lists empty, item `404`).
- **Closed data properties are kept (ADR-0222).** With objects stored that the rule may cover, a `props` write that leaves out a property that is `shared` or not readable by `public`, and a `DELETE` of the verb's `code`, get `409` `conflict`; a strict object `DELETE` gets `409` `object-binding`. A fixture deletes those objects first or declares the property open.
- **One server per data directory (ADR-0125 D1).** A filesystem host holds an exclusive `flock` on
  `<data-dir>/locks/data-dir.lock` for its whole life. A second host on a held directory exits 1
  with an "is in use" line, so a restart helper must wait for the old pid to exit, not only for
  the port to free.
- **PostgreSQL is fail-safe on TLS.** `RESTACT_DATABASE_URL` defaults to `sslmode=require`; the
  downgradeable modes (`disable`/`allow`/`prefer`) are refused unless
  `RESTACT_PG_ALLOW_PLAINTEXT=1`, a loopback/dev opt-out. `RESTACT_DATABASE_URL` on a binary built
  without the `postgres` feature refuses to start.
- **Seeding is operator-only and strict (ADR-0193).** A bad seed entry, or an `optional` entry whose file exists but is unreadable, refuses boot (exit 1); only a missing file is skipped. `scripts/lib/test-host.sh` exports `RESTACT_SEED_DIRS` empty; a suite that needs the example and doc bundles calls `test_host_seed_default` after sourcing it, which never overwrites a value the caller set (even empty). With authentication on, `owner` in a seeded object's `write` or `delete` list admits no caller who is not signed in, so a fixture whose public verb changes one for such a caller seeds it with `public`.
- **Identity key and mode boot refusals (ADR-0173).** A store that holds data but has no identity key refuses to boot until `restactd identity-key create` is run or `RESTACT_IDENTITY_DISCLOSE_REAL=1` is set; data written under an identity mode that differs from the one `RESTACT_IDENTITY_DISCLOSE_REAL` asks for refuses until the setting matches or `restactd identity-key mode <pairwise|real>` runs; stored real subjects compared against `subject()` no longer match.
- **The bridge scopes other principals' actions (ADR-0190).** With a bearer, `restact mcp`'s default `RESTACT_MCP_FOREIGN_ACTIONS=read-only` sends another principal's actions with `Restact-Write-Scope: none`, and refuses them on a host that lacks `invocation-write-scope` or the ownership marker. A fixture that tests the host's own answers through the bridge sets `allow`.
- **Egress boot interlock (ADR-0094).** `RESTACT_EGRESS_ALLOW` without `RESTACT_SECRETS_URL`
  (or an embedder's `HostBuilder::secret_lookup`), or without `RESTACT_EGRESS_CONNECTOR_PREFIX`, refuses to start; a loopback allowlist
  entry is fatal without `RESTACT_EGRESS_ALLOW_LOOPBACK`. A verb's write under the prefix is `422` `connector-birth-ungoverned`, whoever it runs as, so a fixture creates and changes a connector with a direct `PUT`.
- **External subjects are restricted.** A subject from OIDC or the trusted identity header is
  refused `401` when it starts with a `RESTACT_RESERVED_SUBJECT_PREFIXES` / `reserve_subject_prefix`
  entry or contains `:`, whitespace or a format character (`RESTACT_EXTERNAL_SUBJECT_ALLOW=colon,whitespace`
  relaxes the last two for IdPs that need them). HS256 is exempt; a control character is refused on
  every path.
- **Worker confinement is required by default (ADR-0177).** `RESTACT_WORKER_CONFINEMENT` defaults to `required` under `RESTACT_ISOLATION=process`, so an isolating host refuses to start on macOS and on a kernel or container without Landlock (no `landlock_*` syscalls); `best-effort` or `off` is the escape hatch, and `scripts/lib/test-host.sh` defaults it to `off` on Darwin only. Workers carry a Landlock domain and a seccomp filter on sockets, exec, ptrace and new processes, so a new path or socket a worker must use has to be added to the plan in `confine.rs`, code on the worker path can start threads but no process or program, and `ProcessExecutor::new` starts `Undecided`: a test or embedder that builds one calls `set_confinement`.
- **Worker environment is an allowlist.** Under `RESTACT_ISOLATION=process` a worker gets only the variables `worker_command` lists. A new env read on the worker path (the engine, `configure_host`, a `HostBuilder`) must be allowlisted or handed over resolved, or the two backends split; the guard test in `process_exec.rs` fails on an unclassified literal.
- **An isolating host is invisible to `lsof` (ADR-0178).** Under `RESTACT_ISOLATION=process` the parent and every worker are non-dumpable on Linux (`RESTACT_PARENT_DUMPABLE=1` opts out of both), so `lsof`, `ss -p` and `fuser` cannot map the parent's port to its pid, and gdb, perf and core dumps do not work on it. A suite, script or session kills the pid it started (`HOST=$!`; `test_host_adopt PID PORT` records it for `test_host_kill_port`). `make kill` with `RESTACT_DATA_DIR` set reads the pid from the data-dir lock and signals it only when `/proc/locks` shows that pid holding the flock; `scripts/ci/lanes.sh` reaps a leaked host by process group. Nothing guesses a hidden host from its parentage.
- **Request-body budget is on by default (ADR-0165, ADR-0170).** `RESTACT_MAX_INFLIGHT_BODY_BYTES` (256 MiB per node, floor 12 MiB): concurrent large uploads past it get `503` + `Retry-After: 1`, so a test that sends many at once needs it raised or `off`; `POST /mcp` is charged an estimate of its parsed request as well, so many large `/mcp` bodies need it raised or `off` too. Under authentication, anonymous requests also have shares: past half of `RESTACT_MAX_INFLIGHT` slots, or half the budget, they get `429` `quota`, so a test that sends many anonymous requests at once needs `RESTACT_MAX_INFLIGHT_ANONYMOUS` / `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` raised or `off`.
- **Blocking-read limit is on by default (ADR-0175).** `RESTACT_MAX_BLOCKING_READS` (64 per node): a listing, `?meta`, `:verb` property read, a `PUT :verb/props` that may open a closed property, discovery, `/openapi.json`, an SSE subscribe (object or host topic; an open stream's per-event gate reads take a permit each and wait for it), an `/mcp` list tool, a schedule or subscription list or item read, a schedule or subscription create's reads, a read of a failed operation that may carry `restact_failure`, a subscription delivery's read gate (it waits, never refused, like a stream's per-event gate) or a webhook delivery's reads before its signature check waits up to 1 s for a permit, then gets `503` + `Retry-After: 1`. Under authentication anonymous callers (a webhook sender included) hold at most half (`RESTACT_MAX_BLOCKING_READS_ANONYMOUS`) and get `429` `quota` past it, so a test that fires many concurrent listings, discovery calls, subscribes or webhook deliveries needs the limit raised or `off`.
- **Claim limiter is on by default (ADR-0183).** The store calls that claim a key or a webhook replay identity (a keyed action, a keyed HTTP-verb call, a verified webhook delivery) and the bookkeeping of every `respond-async` start, keyed or not (an unkeyed start claims nothing; its quota check and operation create take permits), run in blocking hops bounded per node by a limiter of `RESTACT_PG_POOL_SIZE` permits on PostgreSQL and 16 in-process (no variable). A request waits up to 1 s for a permit, then gets `503` `unavailable` + `Retry-After: 1`. One principal may start at most a quarter of the limiter at once (a verified webhook delivery counts against its owner's account): a call past that waits up to the same 1 s for its own earlier ones, then gets `429` `quota` + `Retry-After: 1`. A test that fires many keyed calls or `respond-async` starts at once as one principal (more than 4 per node at the defaults) can see the `429`, so it re-sends after `Retry-After` or spreads the load across principals.
- **Response budget and send buffer are on by default (ADR-0169).** `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` (256 MiB per node, floor 12 MiB) charges response bodies over 64 KiB until written: a `GET` that does not fit gets `503` + `Retry-After: 1`, a write waits (`504` past the deadline). `RESTACT_SEND_BUFFER_BYTES` (64 KiB) sets `SO_SNDBUF` per socket, so a test that reads many large bodies slowly may need either raised or `off`.
- **Connection cap is on by default (ADR-0166).** `RESTACT_MAX_CONNECTIONS` (1024): a connection over it is reset at accept, main-port health probes included, so a test that opens many connections needs it raised or `off`. `RESTACT_HEADER_READ_TIMEOUT_MS` (75 s) is also the keep-alive idle close, so a test that idles a connection past it sees it closed. `RESTACT_SEND_TIMEOUT_MS` (60 s) resets a client that stopped reading. The image sets `RESTACT_PROBE_BIND=127.0.0.1:8081`, a loopback listener for `/healthz` and `/readyz` outside the cap; the binary leaves it off.
- **Per-principal wasm cap is on by default.** One principal may run at most a quarter of `RESTACT_MAX_WASM_INFLIGHT` verbs at once (anonymous callers, only under auth: half); the rest get an immediate `429` `quota`, not a queue. It covers data-plane object reads (`GET`/`HEAD`) and the facet's `get_object` too, so a test that sends many concurrent object `GET`s as one principal may need the cap raised. With a small global cap, one principal's concurrent calls are refused. `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` / `_ANONYMOUS` tune or disable it. Schedule and subscription creates and deletes have their own per-principal cap (`RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`, 4): the same immediate `429` `quota` with `Retry-After: 1`, firings exempt. Open event streams have theirs too: a quarter of `RESTACT_MAX_SSE_STREAMS` per account (`RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL`), half for anonymous callers under auth (`_ANONYMOUS`).
- **The trusted identity headers are unsigned.** `RESTACT_TRUSTED_IDENTITY_HEADER` (and any
  configured `RESTACT_TRUSTED_ROLES_HEADER`, `_GROUPS_HEADER` or `_SCOPES_HEADER`) is safe only when
  restactd is reachable solely through a proxy that removes the client's copy of every one of those
  headers, including ones it never sets itself.
- **Host allowlist and cross-origin checks (ADR-0117).** Every request's `Host` must be
  `localhost`, `127.0.0.1`, `[::1]` or in `RESTACT_ALLOWED_HOSTS` (else `403`); a non-loopback
  `RESTACT_BIND` without that variable refuses to start, and so does one with no authentication
  unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set. Unsafe methods and all of `/mcp` refuse a
  browser cross-origin request unless its origin is in `RESTACT_CORS_ALLOW_ORIGIN`.
- **`RESTACT_BIND` defaults to loopback** (`127.0.0.1:8080`); set `0.0.0.0:8080` to expose.

The reference host also unconditionally serves `GET /openapi.json` — a generated OpenAPI 3.1
document of its LIVE surface (strong `ETag`, `If-None-Match` 304), built from the same descriptor
renderer discovery uses, and filtered to the caller's verbs like discovery (ADR-0139), so it never reveals more than discovery shows that caller;
advertised as `service.openapi` + feature `openapi-document` (ADR-0054; `openapi_doc.rs`) — the one
surface with no on/off env var. `RESTACT_OPENAPI_SPEC` (path to an operator-authored OpenAPI 3.1
base document, ADR-0055) has that endpoint MERGE the base with the same live generated parts instead
of serving them bare: `x-restact` + each verb's descriptor always stay live, a documented-and-deployed
verb keeps the operator's own operation object (only its descriptor refreshes), and the base is the
ONLY source of data-plane documentation (no automated inference); absent → unchanged; a bad file is
fatal at startup, `.yaml`/`.yml` parses as YAML else JSON (`openapi/examples/library.openapi.yaml` is
a worked example).

## Architecture

See [`host/CLAUDE.md`](host/CLAUDE.md): module map, executor engine, capability invariants
(C1/C2), and the egress principal rule. It loads when a session works under `host/`.

**`conformance/`** is a black-box suite that gates each check on the discovery document's advertised
features and runs against any compliant server.

## Conventions & constraints

- **WIT package (ADR-0116).** `rest-act:plugin@0.1.0` is not frozen until outside adoption (the first
  public release, or earlier if a maintainer declares it). Until then a change to anything under `wit/`,
  comments included, is discouraged and needs a maintainer's approval; stop and escalate. A breaking change
  (any edit to an existing declaration) lands as one coordinated change set across the host bindings,
  SDK and its vendored copy, `host/wit` (the packaged copy, kept identical to `wit/` by
  `make check-host-wit`), both runners, the examples, conformance, docs and cheat-sheets, plus a
  restact/restact PR; main never holds a half-migrated state. Additions stay additive (a new function,
  interface or world behind its own feature token; e.g. `wit/object.wit`, ADR-0023). After adoption a
  breaking change needs a new package version and `wit/world.wit` is not edited at all. The host
  binds the superset world.
- **x-restact schema** (`openapi/x-restact-extension.schema.json`) is strict (`additionalProperties:
  false`); extend via new `$defs`, then `python3 openapi/scripts/validate.py`.
- **Decisions** live in `spec/decisions/` (frontmatter + a generated index in its README, `make adr-check`); deferred work is a GitHub issue (`gh issue create`: one type label, an `area:*` label, the Project's Program field; never a markdown row or a `D-` id; close with `Closes #n`). When you
  make a non-obvious design decision, add/extend an ADR.
- **Comments say why, briefly.** A line or two, an ADR link when one holds the reasoning; no history words, no
  stage/round/finding labels, one line per manifest dependency; a security rationale is shortened, never dropped.
  Full rules: `docs/project/contributing.md#comments`.
- **Worker stdout is sacred:** in the `RESTACT_WORKER` subprocess path, stdout carries only frames (the worker's
  artifact queries, commit requests, forfeit reports, mark frames and its final reply, `frames.rs`); all diagnostics use `eprintln!` (stderr). Don't `println!` on that path.
- **Optional features are discovery-gated** and advertised in `service.features`; a verb may require a
  feature and the host returns `501` if unsupported. Keep new features optional + advertised.
- Tests are the source of truth: extend `scripts/spike-smoke.sh` (fast, local) and the conformance
  suite when you change observable behavior; both must stay green on **both** executor backends.
- **`plugins/` ships the AI-agent skills** (Claude Code marketplace at `.claude-plugin/marketplace.json`
  + Codex/Cursor via `plugins/install-skills.sh`). Skills are self-contained per plugin (Claude caches a
  plugin dir wholesale), so schema/template copies are VENDORED — never hand-edit them; edit the
  canonical source and run `make plugins-sync`. `make plugins-check` (in `make ci`) lints skills and
  fails when a change edits a canonical doc behind a distilled cheat-sheet (the list is `plugins/tools/distilled-sources.map`) without editing one of its sheets or carrying a `Plugins-Reviewed:` commit trailer; `make plugins-e2e` drives the
  project's `restact` and `restactd token mint` commands, plus the plugins' `verify-discovery.sh`, preflight and installer scripts, against a live local host, plus (M5) an MCP phase that builds `restact` and
  drives `restact-client`'s bundled bridge (`plugins/restact-client/mcp/restact-bootstrap.sh mcp`) as an
  MCP client over stdio. That bootstrap script `exec`s a resolved `restact` binary (a
  `RESTACT_MCP_BOOTSTRAP_BIN` override, else a pinned-release download, else a `cargo install --locked --git`
  fallback at the pinned commit); the pinned release tag, commit and shas live in `restact-pins.env`, updated per the release ritual
  in `plugins/README.md` via `plugins/tools/update-restact-pins.sh <tag>`. If you change the HTTP surface,
  update the affected `plugins/**/references/*.md` cheat-sheets in the same PR.
- **A dependency bump may need `make notices`.** `make notices-fingerprint-check` (CI `supply-chain`) names the crate whose
  licence expression or licence text changed; regenerate `release/notices/`, never hand-edit it
  (`docs/project/releasing.md#third-party-notices`).
- **Secrets never reach a commit.** `.githooks/pre-commit` runs gitleaks (pinned in `mise.toml`,
  rules in `.gitleaks.toml`) over the staged changes; `make bootstrap` sets `core.hooksPath`, or
  run `git config core.hooksPath .githooks`. `make secrets-scan` (in `make ci`, and CI's
  `supply-chain` job) scans the whole history; the reviewed test-fixture findings are
  fingerprinted in `.gitleaksignore` (restact#301). Never `--no-verify` past a finding: a real
  secret is unstaged and rotated; a false positive gets an inline `gitleaks:allow` or a
  `.gitleaksignore` fingerprint, with a maintainer's OK.

## Orchestration

- **Maintainers:** Chris Byrd (`cbyrd01`, repo owner) and Nathan Byrd (`cognitivegears`). Either
  one's approval meets every rule here that needs a maintainer's approval or ruling; a dated
  "(Chris, …)" note records a past ruling that stays in force. The person driving a session can be
  either: tell them apart by `git config user.name`, never assume.
- The main session is the **orchestrator**: it plans, briefs specialists, reviews their work and integrates it.
  Dispatch a specialist for a sizeable piece of work that stands on its own (a feature slice, a wide
  multi-file investigation), and run independent pieces at the same time. Do directly what takes a handful of
  tool calls: a few file reads, a small edit, a simple search, reading a test result. Don't split one modest
  job across agents. Each specialist gets one self-contained brief, never the conversation history; don't
  redo its work or re-derive its findings. Work done directly still follows the test-first and review rules below.
- **TDD by dispatch order:** test-engineer writes the failing tests before an implementer is
  dispatched, and the implementer makes them pass without weakening them. **code-reviewer**
  reviews every task's diff before it is done; findings are fixed and re-reviewed. docs-keeper
  updates docs as part of every program close, not after.
- **Model tiers:** implementers run on sonnet (`host-engineer` at `effort: high`); design, review and
  board work (architect, code-reviewer, the voting `board-*` experts) runs on Opus at `effort: xhigh`;
  `board-researcher` runs on sonnet (Chris, 2026-11-17). **No agent runs on Fable** (Chris,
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
- **Draft PRs, ready when green.** Open PRs with `gh pr create --draft`; a draft runs the
  light CI jobs and, for a code change, the 3-minute compile gate (CI runs on GitHub-hosted runners). Iterate on the local tiers, then `gh pr ready` starts the
  authoritative run. Merge on that run's checks, not the draft's, and never re-run an old run to
  pick up CI changes (`verify-green` §Merge check; Chris, 2026-10-19).
- **Outside contributors' PRs are never built on a maintainer workstation** (Chris, 2026-11-04,
  restactd#981). A PR whose commits come from anyone but the maintainers gets the text conflict
  check only (`git merge-tree --write-tree --name-only origin/main <branch>`). Never check it out,
  build, test or run its scripts locally: its `build.rs`, proc-macros and Makefile would run beside
  the maintainer's `gh` token, SSH agent and cluster credentials. GitHub-hosted CI compiles it
  instead. The maintainers' own PRs keep the local compile gate.
- **Issues and PRs are kept managed** (Chris, 2026-10-08). Every fix has an issue and every PR
  names the issues it touches (`Closes #N` full fix / `Part of #N` partial or stacked / `Refs #N`
  related). A follow-up found in review becomes an issue. A stacked PR, whose base is a feature
  branch, closes nothing. After every merge, confirm the linked issues closed. Keep labels, the
  Program field and the Project column current. Sign every body and comment "Posted by Claude (AI
  assistant) on behalf of <name>", where `<name>` is the maintainer driving the session
  (`git config user.name`).
- **Standard changes escalate.** A change to the draft or a registry (a PR to
  restact/restact), to `wit/`, or to the x-restact schema needs a maintainer's approval, and so
  does contradicting an accepted ADR. An agent that needs one stops and escalates to the orchestrator; it never works around the standard. Send a major
  proposal through the `expert-board` skill when a maintainer asks for a board review.
- **Docs move with the code.** A change that alters behaviour, a configuration surface, or an architectural seam
  updates the docs that describe it in the same change, not later: `docs/`, the README, the plugin
  cheat-sheets, and the hand-written architecture notes in `docs/architecture/subsystems/` (their
  `sources:` lists name the code each note covers; when that code moves or changes shape, revise the
  note). `make check-c4` fails when a note's `sources:` path no longer exists. docs-keeper still
  sweeps at program close. (Chris, 2026-10-28)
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
| `mcp-engineer` | `cli/src/mcp/` (the `restact mcp` bridge). | Any bridge change. |
| `test-engineer` | Failing tests first: cargo, `scripts/*-test.sh`, spike-smoke, conformance, `cli/scripts/mcp/m*`. | Before every implementer dispatch. |
| `code-reviewer` | Diff vs invariants, the standard, the brief and test quality. | After every implementation, before done. |
| `docs-keeper` | README, CLAUDE.md, `docs/`, ADRs, plugin cheat-sheets. | Every program close; after non-obvious decisions. |
| `board-*` (6 experts + researcher) | The expert board. | Only via the `expert-board` skill. |

Skills: `verify-green` (which gate to run, flake triage), `run-host` (a local host on :9180),
`expert-board`.

# Compact instructions

When compacting, preserve verbatim: the maintainers' rulings in force; every open PR number with its CI
state; every active agent's name, brief path and last reported state; the SDD ledger path under
`.superpowers/sdd/`; and the "Next" line of this session's handoff. Drop tool output, file
contents and exploration before dropping any of these.
