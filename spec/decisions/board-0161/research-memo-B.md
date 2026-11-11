# Research memo B: repository and crate questions (ADR-0161 board)

Researcher: board-researcher (non-voting). Date: 2026-11-10.

The answers are taken from **origin/main a4f01255** (fetched 2026-11-10; "Merge pull request #1298"). After the memo was written, origin/main moved to **7ed5ba4d** (#1299, the object-path cap). Citations stay at a4f01255. That merge shifts `host/src/lib.rs` lines after ~775 by 3 to 7. Its new refusals (an object path over 1024 bytes on `/v1`, at deploy and in the MCP facet) answer `400 invalid-input` as `application/problem+json`, so B1 is unchanged. It adds no migration, so B6 is unchanged. Every `path:line` without a prefix is at a4f01255. ADR-0161 references are to the `fix-975` worktree at 6ea50f59. Crate sources are the versions locked in `Cargo.lock` at a4f01255, read under `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`. The experiments ran in the scratchpad (`.../scratchpad/research-b/`), which has been deleted along with its build targets.

---

## B1. Body-limit rejection

**Question.** With the pinned axum, what does a `Bytes` extractor rejected by `DefaultBodyLimit` answer on `/v1` (status and content type)? Which other host paths answer an error that is not `application/problem+json`?

**Answer.**
- **On `/v1`.** On its own, axum 0.8.9 answers `413` `text/plain; charset=utf-8` with the body `Failed to buffer the request body: length limit exceeded`.
- **On main, that response never reaches the client.** A router-wide middleware rewrites every 413 that is not already a problem document into `413 application/problem+json`, with `code` `payload-too-large` and the detail "request body is over the size limit". The middleware was added on 2026-11-05.
- **Paths that still answer a non-problem error:**
  - axum's `Path` rejection: `400 text/plain`.
  - hyper's automatic parse-error responses: `400`, `414` or `431`, with no body.
  - The `/mcp` transport errors, which come from rmcp.
  - The facet's JSON-RPC `400`.
  - The embedder (custom) routes' panic and builder-failure `500`s.

**Evidence.**
- **The `Bytes` rejection itself:**
  - axum-core 0.5.6 `src/extract/rejection.rs:40-47`: `LengthLimitError` is `PAYLOAD_TOO_LARGE` with the body "Failed to buffer the request body".
  - axum-core `src/macros.rs:121-139`: it answers `(status, body_text)`, and Display appends `: ` and the inner error.
  - axum-core `src/response/into_response.rs:179-196`: a `String` body gets `text/plain; charset=utf-8`.
  - `/v1/{*path}` routes to `handle_v1` (`host/src/lib.rs:2738-2747`), which extracts `Bytes` (`host/src/lib.rs:4824-4831`).
  - The limit is `DefaultBodyLimit::max(MAX_MODULE_BYTES + 2 MiB)` (`host/src/lib.rs:2907-2910`).
- **The rewrite:**
  - `host/src/lib.rs:2913-2934` (`body_too_large_problem`, `body_limit_problem_middleware`) rewrites any 413 whose content type does not start with `application/problem+json`.
  - It is layered at `host/src/lib.rs:2862`.
  - Its comment says it is placed "before the embedder routes and the MCP facet exist, so their own 413 bodies are never rewritten".
  - It came in with commit 1004db73 (2026-11-05).
- **The problem builder.** `problem()` sets `application/problem+json`, adds `WWW-Authenticate: Bearer` on 401, and adds `Retry-After: 1` on 429 and 408 (`host/src/http_util.rs:305-327`).
- **Non-problem paths:**
  1. **axum `Path` rejection.** Invalid UTF-8 in a percent-decoded `{*path}` or `{id}` becomes `FailedToDeserializePathParams` (axum 0.8.9 `src/extract/path/mod.rs:165-176`). It answers `400` with "Invalid URL: Invalid UTF-8 in `path`" as text/plain (`:420-450`). The host rewrites only 413, so this passes through.
  2. **`Query<HashMap<String,String>>` rejection.** No source found that it is reachable: the decoding is lossy. This is an inference.
  3. **hyper h1 automatic responses.** `Server::on_error` sends a bodiless `400` for a bad method, header, URI or version, `431` for `TooLarge` and `414` for `UriTooLong` (hyper 1.12.0 `src/proto/h1/role.rs:493-511`). No handler or middleware runs.
  4. **`/mcp`.**
     - rmcp 3.9.0 answers 406 "Not Acceptable: Client must accept text/event-stream", plus 415, 405 and 403, as plain bodies with no content type (`src/transport/streamable_http_server/tower.rs` ~2001-2011).
     - It answers 413 "Payload Too Large: request body exceeds N bytes" with no content type, and 500 on a body error (`src/transport/common/server_side_http.rs:207-236`).
     - The facet's own repeated-member refusal is `400 application/json` with a JSON-RPC `-32700` body (`host/src/mcp_facet.rs:127-161`). The facet's body cap is 4 MiB (`host/src/mcp_facet.rs:118`).
  5. **Embedder routes.** A panicking handler yields `RouteResponse::status(500, "route handler panicked")` (`host/src/lib.rs:3194`), and `RouteResponse::status` is text/plain (`host/src/lib.rs:995-1008`). A response-builder failure yields a bare `StatusCode::INTERNAL_SERVER_ERROR.into_response()`, which has no body (`host/src/lib.rs:3207`). `Err(RouteError)` does answer a problem.
  6. **A panic in any other handler.** There is no `CatchPanicLayer` in `host/src` (only a test name matches). By inference, hyper drops the connection without a response. This was not tested.
  7. **Not errors, for completeness.** `/readyz` 200 is `ready\n` text (`host/src/lib.rs:2585-2600`). The nul-path guard, the 405 fallback, the timeout 504 and the body-deadline 408 are all problems (`host/src/lib.rs:2618-2634`, `2437-2447`; `host/src/grants.rs:99-104`).

**Confidence.** High for the 413 path and the rewrite (source plus the commit). High for items 1, 3, 4 and 5 (source). Medium for item 6 (inference, untested).

---

## B2. Release builds

**Question.** Does any CI leg, script, Makefile target or Dockerfile build restactd without `debug_assertions` and then set `RESTACT_VERB_HTTP_HANDLERS` or `RESTACT_WEBHOOK_VERIFICATION`? Does any profile override `debug-assertions`?

**Answer.** No and no.
- Neither variable appears anywhere on origin/main.
- On the 975 branches the variables exist only in host code, host tests and one architecture note. No script, workflow, Makefile or Dockerfile sets them.
- No Cargo profile, `.cargo/config`, `RUSTFLAGS` or `CARGO_PROFILE_*` setting touches `debug-assertions`.
- The release-mode legs that exist (listed below) set other `RESTACT_*` variables, but never these two.

**Evidence.**
- **The variable names.**
  - `git grep` on origin/main for both names finds nothing.
  - On `feat/975-t3` they are `host/src/http_verb/mod.rs:17-18` (`ENV_HANDLERS`, `ENV_WEBHOOK`) and `host/src/app_state.rs:280`, plus `host/src/http_verb_deploy_tests.rs` and `docs/architecture/subsystems/http-verbs.md`.
  - No script, CI file, Makefile or Dockerfile sets them in 975-t3 (now 20b3db6e), 975-t18 (858afd25) or fix-975 (6ea50f59).
- **Profiles.**
  - `Cargo.toml:30-85` holds only `[profile.dev.package.<cranelift/wasmtime…>]` opt-level and debug overrides, plus `[profile.dist] inherits = "release", lto = "thin", strip = "debuginfo"`. So `dist` has `debug_assertions` off.
  - No `debug-assertions` key appears in any `*.toml`. There is no `.cargo/` config on main, and `mise.toml` sets no cargo env.
  - The only `CARGO_PROFILE_*` setting is `.github/workflows/ci.yml:106` `CARGO_PROFILE_DEV_DEBUG: line-tables-only`.
  - `RUSTFLAGS` is set only by `scripts/check-rust-snippets.sh:24` (`-D warnings`) and by the coverage tooling's `show-env` (`scripts/coverage-functional.sh:32`).
  - `examples/js-runner` and `examples/py-runner` have `[profile.release]` blocks with only opt-level, strip, lto and codegen-units.
- **Legs that build restactd without `debug_assertions`** (none sets either switch):
  - `Makefile:41-43` `build-release`.
  - `Makefile:68-70` `run-release` (sets `RESTACT_EXAMPLES=1 RESTACT_BUILTIN_SITE=1`).
  - **The Dockerfile image.** `Dockerfile:119` builds `cargo build -p restactd --release`.
    - The image is built by `.github/workflows/docker.yml:34` (workflow_dispatch) and by the Makefile docker targets (`Makefile:585/589/593/620`).
    - It is booted by `scripts/ci/image-boot-smoke.sh` with `RESTACT_JWT_SECRET`, `RESTACT_EXAMPLES=1`, `RESTACT_ISOLATION=process` (line 166) and `RESTACT_DATABASE_URL` (line 197).
    - It is also booted by `scripts/release/stage-images.sh:121` (`--release`).
  - **The release binaries.**
    - `scripts/release/build-binaries.sh:29` builds `cargo build --profile dist --locked`.
    - It is called through `.github/actions/release-build`, `scripts/release/build-target.sh:67` and `.github/workflows/release.yml:135,174`.
    - `scripts/release/smoke.sh` unsets every `RESTACT_*` (line 37). It then sets `RESTACT_DATABASE_URL`, `RESTACT_OBJECT_BINDING=implicit`, and process isolation with `RESTACT_POLICY_INHERITANCE=1` (lines 197, 210).
  - `scripts/bench-invoke.sh:49` and `scripts/perf/stderr-overhead.sh:105` use `cargo build --release`.
- **Legs with assertions on.**
  - `scripts/ci/host-tests.sh:76` `cargo nextest run --profile ci` uses a *nextest* profile, so it builds dev/test with assertions on.
  - `scripts/check-unsafe.sh:120` `cargo rustc --profile check` covers `host/cwasm` only.
  - No `cargo test --release` or nextest `--cargo-profile` call exists.
- **Precedent for gating on assertions.** The host already compiles code out of release builds with `cfg(debug_assertions)`: the `test_pause` hook at `host/src/store.rs:4685-4696`.

**Confidence.** High. This is an exhaustive `git grep` over Makefile, scripts, `.github`, the Dockerfile and `*.toml`.

---

## B3. WIT tooling

**Question.** At the pinned versions (wit-bindgen 0.63, cargo-component, wit-component, and `restact-sdk`'s `build.rs` `generate_to_out_dir`):
- Is a world's imported interface dropped when the core module never calls it?
- Can a guest generate against a world that `include`s a published base world plus `import request; import response;` without that world being declared in the package?

**Answer.**
1. **Unused imports are dropped.** When the component is encoded, wit-component encodes an imported interface only if the core module imports at least one of its functions. An interface the code never calls is omitted from the component entirely, and "empty instance types" are skipped. This is true of every wit-component version in the toolchain. An experiment confirmed it: a world that imported `request`, `response`, `host`, `object` and `identity`, built from code that called only `response`, produced a component importing only `response` and `types`.
2. **A guest-declared world works, but restact-sdk's build.rs can't take one as written.**
   - **Through the `wit_bindgen::generate!` macro: yes, without declaring the world in any `.wit` file.** `inline:` plus `path:` lets the guest declare `world my-verb { include rest-act:plugin/plugin@0.1.0; import rest-act:plugin/request@0.1.0; import rest-act:plugin/response@0.1.0; }` inside the macro (experiment B). It needs `generate_all` or `with`, because the interfaces live in another package.
   - **Through `wit_bindgen_rust::Opts::generate_to_out_dir`: only if the world is declared in some package under the crate's own `wit/` directory.**
     - That can be the guest's own package, as in experiment A.
     - It can also be a dependency package named fully qualified.
     - It has no inline option.
     - It also needs `generate_all` or `with` when the interfaces are in another package. Without them, generation fails with "missing `with` mapping for the key `rest-act:plugin/request@0.1.0`".
   - **Through restact-sdk's own `build.rs`: no, as written.** It reads the SDK's own `wit/` and picks one of six fixed world names by Cargo feature. An author has no way to pass a world.
   - **Through cargo-component 0.21.1: yes, in the guest's own package** (`Target::Local` with dependencies; `generate_all` defaults to true). This answer is from source only; I ran no experiment.

**Evidence.**
- **Pruning.**
  - wit-component 0.262.0 `src/encoding/world.rs:252-356` (`process_imports`): the required set is built only from the core module's actual imports.
  - `:582-611` (`add_func`) adds lowerings only for required functions.
  - `src/encoding.rs:570-615` (`encode_interface_import`) skips functions with no lowering and says "Don't encode empty instance types".
  - wit-component 0.227.1 (cargo-component's) has the same logic (`encoding.rs:511`, `world.rs:422`).
  - wasm-component-ld 0.5.27, shipped with Rust 1.99.1 and used by `--target wasm32-wasip2`, embeds wit-component 0.254.0 (found with `strings`).
- **Experiment A** (`research-b/wit-a`):
  - The guest package was `scratch:guest`, declaring `world my-verb { include rest-act:plugin/plugin-object@0.1.0; import …/request; import …/response; }`.
  - `wit/deps/rest-act-plugin/` held origin/main's `wit/*.wit` plus a stub `http.wit`.
  - build.rs called `Opts{generate_all: true, ..}.generate_to_out_dir(Some("my-verb"))`, and the code called only `response::set_status`.
  - It was built with `cargo +1.99.1 build --release --target wasm32-wasip2`.
  - `wasm-tools component wit` (1.262.0) showed imports `response` and `types` only, and export `invoke`.
  - The first attempt, without `generate_all`, failed with the `with`-mapping error above.
- **Experiment B** (`research-b/wit-b`):
  - It used `wit_bindgen::generate!` with `path: "deps-only/rest-act-plugin"`, an `inline:` package declaring the world, `world: "scratch:inline/my-verb"` and `generate_all`. wit-bindgen was pinned at `=0.63.0`, and Cargo fetched wit-bindgen-rust-macro 0.63.0.
  - The code called `request::method()` and `response::set_status`.
  - The component imported `request`, `response` and `types`, and `host` was dropped. The build succeeded.
- **wit-bindgen-rust 0.63.0 `src/lib.rs`:**
  - `:381-398` `generate_to_out_dir` calls `resolve.push_path("wit")` (relative to the crate) and then `select_world(&[pkg], world)`.
  - `:1270-1281` generates imports from the world's own package by default.
  - `:505-516` (`name_interface`) fails with `MissingWith` for another package's interface unless `with` or `generate_all` is given (`:1296-1299`; fallback `:66-71`).
- **wit-parser 0.262.0 `src/resolve/mod.rs` (~1416) `select_world`.** A kebab name resolves in the main package, and a fully qualified `ns:pkg/world@ver` resolves in any loaded package.
- **The macro's inline handling.** wit-bindgen-rust-macro `parse_source` (`src/lib.rs:229-264`, read at 0.44.0) parses the path packages first, then the inline group. 0.63 behaves the same, as experiment B shows.
- **cargo-component 0.21.1.** `src/metadata.rs:80-200` has `Bindings` default `generate_all: true` and `Target::Local { path, world, dependencies }`. `src/bindings.rs:125-130, 258, 356` use them.
- **The SDK and the published worlds.**
  - `sdk/rust/build.rs` selects among `plugin`, `plugin-compose`, `plugin-object`, `plugin-object-compose`, `plugin-object-event` and `plugin-object-compose-event`, and calls `generate_to_out_dir(Some(world))`.
  - `sdk/rust/Cargo.toml` pins `wit-bindgen 0.63` and build-dep `wit-bindgen-rust 0.63`.
  - `wit/world.wit` defines `plugin` and `plugin-compose` (`include plugin; import compose`). Its comment says a host links `compose` only for components built against it.
  - `wit/object.wit:328` defines `plugin-object`.

**Confidence.**
- High for pruning (source plus experiment, across three wit-component versions).
- High for the macro and `generate_to_out_dir` behaviour (source plus experiments).
- Medium for cargo-component (source only).

---

## B4. Isolation window

**Question.** Under `RESTACT_ISOLATION=process`:
- How wide is the window between the parent's record resolution and the worker's?
- Does anything pin the record, beyond the code sha?
- Is a cold component compile in the worker, and the Fs or PostgreSQL commit, inside or outside the epoch wall-time limit?
- What is the maximum time between a claim and the end of the commit, counting the permit wait and the worker's 30 s kill timer?

**Answer.**
1. **Window width.**
   - **Typical.** Usually tens of milliseconds: a whole isolated call measured 16 ms (Rust) to 92 ms (Python) at the median on a loaded machine. These are project-authored measurements.
   - **Bound.** It is bounded only by the outer request timeout, `RESTACT_REQUEST_TIMEOUT_MS`, default 60 s, plus a tail that can't be cancelled. With the timeout set to `0` it is unbounded.
   - **Where the time goes.**
     - The parent resolves from its in-memory registry.
     - It then waits for a wasm permit with no limit of its own (the outer timeout is the only bound), queues on the blocking pool, spawns the worker and writes stdin.
     - The worker opens the store and takes a snapshot of *all* deployment records (`store.deployments()`), and only then resolves the route.
   - **Multi-node PostgreSQL.** The parent's registry is converged by LISTEN/NOTIFY, while the worker reads the database directly. So the two can disagree even when no time passes (inference from the mechanism).
2. **Pinning.**
   - Nothing pins the record, **not even the code sha**. `WireRequest` carries the route string, the input, the principal fields, the actor, the compile-cache root and key, the hook allowance, the wasm deadline, the advertised features and the blob scope. It carries no sha, definition digest, generation or `HttpDecl`.
   - **Reconciliation on the response side.** The worker reports `ran_produces` (the `produces` of the definition it actually ran), which the parent serves. Separately, ADR-0138 D7 maps a worker's `verb-not-deployed` to `404 not-found` when the parent had resolved the route.
   - **On the 975 branches.** None of them has changed `WireRequest` yet.
3. **The epoch wall-time limit.**
   - **Cold compile: outside.** It happens in `verb_pre`, before the epoch deadline is armed, and the tree's wall clock starts only when the root frame is armed. It is inside the worker's 30 s kill timer. A compile that ends after the worker's wasm deadline stops the frame from starting (`Timeout`).
   - **Commit: outside.** It runs after `instantiate_and_call` returns, and the epoch only interrupts wasm. It is inside the kill timer.
   - **Hooks fired by the commit** are new frames, so they are refused once the worker deadline has passed.
   - **SIGKILL mid-commit.**
     - PostgreSQL: one transaction, so it rolls back (inference: standard PostgreSQL behaviour on disconnect).
     - Fs: the code's own comment says a batch that fails part-way "can leave earlier keys written (no journal)". By inference, a kill mid-batch can leave a partial write set.
4. **Maximum time from claim to the end of the commit**, at defaults, using the existing `invoke_op` pattern (no `invoke_http` exists on any branch yet):
   - The bound is **T_req + W + ε**, about **90 s + ε**. Here T_req is the request timeout (60 s), W is the worker kill timeout (30 s), and ε is the blocking-pool queue, the parent's pre-spawn work, the spawn, the stdin write and up to 5 ms of polling.
   - D21's lapse is T_req + `RESTACT_MAX_VERB_WALL_MS` = 60 + 30 = **90 s**. So at defaults a commit can end ε after the lapse.
   - With `RESTACT_WORKER_TIMEOUT_MS` above `RESTACT_MAX_VERB_WALL_MS`, the overrun grows by the difference.
   - With `RESTACT_REQUEST_TIMEOUT_MS=0`, the permit wait is unbounded while the lapse is 2×30+60 = 120 s.

**Evidence.**
- **The parent's resolution.**
  - The ADR resolves the record in the `:verb` POST arm, before verification and the claim (ADR-0161 D13 lines 262-270, D17 lines 312-314).
  - On main, `ProcessExecutor::invoke` resolves again with `self.inner.verb_info(route)`, from the in-memory registry (`host/src/process_exec.rs:1301`). It then calls `quota_exceeded` (`:1350`), `known_unlinkable`, `run_in_worker` (`:1379`) and `quota_debit` (`:1395`).
- **The permit and the blocking task.**
  - `invoke_op` takes the per-principal slot with a non-blocking `try_acquire` (`host/src/invoke.rs:150-153`). It then calls `run_wasm_blocking`, which awaits `acquire_wasm_permit(limiter, None)`, a wait with no limit of its own (`host/src/invoke.rs:74-83`).
  - The permit is moved into the blocking task, which keeps running "even if the awaiting future is dropped (e.g. by the request timeout)" (`host/src/invoke.rs:27-34`).
  - The outer timeout is `tokio::time::timeout(dur, next.run(req))` with a default of 60 000 ms (`host/src/lib.rs:2390, 2437`). It wraps body reading too, so it starts before any claim.
  - The runtime is `tokio::runtime::Runtime::new()` (`host/src/lib.rs:1545`), whose blocking pool defaults to 512 threads (tokio 1.54.1 `src/runtime/builder.rs:324, 607`).
- **The worker's resolution.**
  - `run_worker` reads stdin, calls `set_worker_deadline` (`host/src/lib.rs:3746`) and then `build_worker_executor` (`:3751`; definition `:3630`), and runs `exec.invoke_metered(&req.root, …)` (`:3786`).
  - The executor constructor calls `load_from_store` (`host/src/wasm_exec/lifecycle.rs:347`), which reads `self.store.deployments()` (`:354-355`).
  - It reads every distinct deployed blob to classify it (`BlobMemo::get` → `store.get_blob`, `:908-930`). Indexing does not compile (`:735-737`; ADR-0019 Consequences).
- **The cross-node reload.** `reload_route` / `refresh_route` (`host/src/wasm_exec/lifecycle.rs:427, 453`) run on a peer's `pg_notify`.
- **What the wire request carries.**
  - `WireRequest` fields: `host/src/process_exec.rs:29-77`.
  - It is built at `:476-494`, with `deadline_unix_ms` computed *before* spawn (`:491`).
  - `WireResponse.ran_produces`: `:179-183`, used at `:807`.
  - The ADR-0138 D7 reconciliation: `:1381-1385`.
  - The 975 worktrees' `process_exec.rs` `WireRequest` still has none of `http_entry`, `cost_account` or a verified mark.
- **The kill timer.**
  - `DEFAULT_WORKER_TIMEOUT_MS = 30_000` (`:214`) and `WORKER_POLL_MS = 5` (`:216`).
  - The margin is `(t/20).clamp(100, 1000).min(t/2)`, which is 1 s at 30 s (`:189-194`).
  - Spawn is at `:522`. The kill clock `start = Instant::now()` is taken *after* spawn and the stdin write (`:605-606`), and the kill happens at `:627`.
  - A worker killed after writing its whole response is still used (`:675`).
- **Compile versus the epoch.**
  - `ctx.verb_pre(&route_pattern, &dv)` compiles or loads (`host/src/wasm_exec.rs:4551`).
  - At `:4628-4642` the comment reads: "The clamp is taken here, right before the epoch deadline is armed, after the component load and snapshot above".
  - `TreeDeadline` is "counted from when the root frame is armed (so a wasm root's compile and snapshot load don't spend it…)" (`:4679-4682`).
  - The worker-deadline gates are at `:4536` and `:4631`, and `clamp_to_worker_deadline` at `:4765`.
- **Commit versus the epoch.**
  - `persist_object_data_checked` runs after `instantiate_and_call` (`host/src/wasm_exec.rs:4644-4652`).
  - The atomic commit comment says "on PostgreSQL the batch is one transaction, but on FsStore a batch that fails part-way can leave earlier keys written (no journal…)" (`:1618-1630`).
  - The PG op timeout defaults to `RESTACT_PG_STATEMENT_TIMEOUT_MS` (30 s) + 5 s (`host/src/pg/mod.rs:94-96`), so W kills first.
- **Defaults.**
  - `RESTACT_MAX_VERB_WALL_MS` is 30 000 (`docs/configuration.md:193`), `RESTACT_WORKER_TIMEOUT_MS` 30 000 (`:173`) and `RESTACT_REQUEST_TIMEOUT_MS` 60 000, with `0` disabling it (`:188`).
  - The lapse rule is ADR-0161 D21 lines 415-416.
- **Measurements.** `docs/operate/performance.md:22-27` gives process-isolation p50 of 16 / 26 / 92 ms. They were measured at load averages of 13 to 23 (`:13`), so they are project-authored and not independent.

**Confidence.**
- High for pinning, the compile and commit placement, and the timer arithmetic (source).
- Medium for the typical window width (one project benchmark).
- The ε terms are unmeasured.

---

## B5. Reaction billing

**Question.** How do ADR-0035, ADR-0039 and ADR-0045 justify registrant billing for hooks and subscriptions triggered by another principal's write? Is there a precedent for billing a reaction to the triggering account?

**Answer.**
- **How the three ADRs justify it.**
  - None of them argues registrant billing as a separate decision. Billing follows the *execution identity*: a reaction "has no request caller", runs as the registrant, and so is charged to the registrant.
  - ADR-0039's stated reasons for registrant *authority* are about confused-deputy exfiltration, not cost.
  - ADR-0044 later wrote the billing reason down explicitly: "a hook has *no* requesting caller to bill".
  - The cost exposure is acknowledged, not argued away. ADR-0039 calls autonomous execution "a denial-of-wallet vector, bounded by the registrant's quota" (quotas are off unless configured).
- **A tension in the stated reason.** ADR-0039 also says a data-plane hook fires *inside* the triggering request, so for hooks a triggering principal does exist when the hook runs.
- **The precedent: yes, and it was superseded.**
  - **ADR-0035 as first accepted (2026-06-07).** It billed hooks to the mutating caller. "Charging the hook to the caller's quota + execute policy closes the denial-of-wallet and confused-deputy vectors".
  - **ADR-0039 replaced it three days later** for authority reasons: caller authority let a hook author exfiltrate the writer's identity.
  - **The closest live precedent is ADR-0044 (`runs_as=owner`).** Authority switches to the owner while billing stays with the triggering caller. The asymmetry is explicit: "billing the owner would let any caller drain the owner's quota by hammering a public runs-as-owner verb (denial-of-wallet). Authority switches; cost does not."
  - **ADR-0129 D1 goes the other way for object counts.** They follow `$owner` even under `runs_as=owner`, "the way hooks already charge their registrant". It records the residual "R4: … the triggers of a hook can fill the owner's count".

**Evidence.**
- **ADR-0014** (`spec/decisions/0014-events-triggers-scheduling.md:34-37`): "A server-initiated invocation has no request caller; it runs with the attenuated authority of the principal who registered … cost is charged to that principal." `:57-58` treats autonomous execution as a denial-of-wallet vector "bounded by the registrant's quota".
- **ADR-0039** (`spec/decisions/0039-lifecycle-hooks-and-events.md`):
  - `:38`: "A hook has no request caller of its own. It runs as the hook verb's owner … charged to the owner's tenant quota", and the confused-deputy rationale.
  - `:39`: the firing goes through `Executor::invoke`, "the owner's quota … apply".
  - `:40`: "Hooks fire inside the triggering request after the primary effect persisted."
  - `:46`: the denial-of-wallet posture, and under isolation "the parent debits it to the registrant's quota".
  - `:56`: the alternative rejected: "Caller-authority hooks (the ADR-0035 design) … let a hook author exfiltrate the writer's identity and act with the writer's authority."
- **ADR-0035.**
  - The current text (`spec/decisions/0035-lifecycle-hooks-on-crud.md:1-14`) is a superseded stub.
  - The original (commit 395ae6e2, 2026-06-07), `:39-43`, says "Run as the mutating caller … bound by … the per-tenant quota".
  - Its `:63-66` is the quote above, and `:140-146` says "Each fired hook is a second metered invocation … billed to the mutating caller's per-tenant quota".
  - It was reconciled to registrant authority by 09de3536 (2026-06-10), whose message reads "an unreconciled contradiction on an authorization/billing boundary".
- **ADR-0045** (`spec/decisions/0045-schedules-and-subscriptions.md:10-14`): "billed to the registrant", restating ADR-0014. `:88-89` says a self-triggering subscription is "bounded amplification, owner-billed, kill-switchable; the registrant quota is the cumulative bound". `:105-106` covers hooks fired inside a worker, which are charged to their registrant.
- **ADR-0044** (`spec/decisions/0044-runs-as-owner.md:40-47, 73-74`) and **ADR-0008** (`spec/decisions/0008-execution-identity-runs-as-caller.md:24-27`): "Cost is charged to the caller … billing stays the caller's."
- **ADR-0129** (`spec/decisions/0129-object-count-quota.md:70-78, 343-344`).
- **The specs repo** (stackumi/restact at c23ab84) carries the rule normatively.
  - `draft-byrd-restact-events-00.md:155-157`: "charged to that owner's quota … NOT as the caller who triggered it".
  - `:668-673` (Security Considerations): "an event storm … spends its registrant's resources".
  - `concepts.md:234-235`: "billed to the owner's tenant".

**Confidence.** High. These are direct quotes, and the precedent is confirmed from git history.

---

## B6. sqlx migrations

**Question.** For the sqlx in `Cargo.lock`:
- Does `Migrator::run` refuse a database holding an applied version absent from the binary?
- Does it apply a lower-numbered migration added after a higher one was applied?
- What is the next free number on origin/main?

**Answer.** sqlx 0.9.0, with sqlx-core, sqlx-postgres and sqlx-macros at 0.9.0.
1. **Applied version absent from the binary: yes, it refuses.** `run` returns `MigrateError::VersionMissing(v)` for any applied version the binary does not embed, because `ignore_missing` is `false` and the host never changes it. The server's boot maps this to an error (`map_err(to_io)?`). So an older binary refuses to boot against a database a newer binary migrated.
2. **Lower number added later: yes, it applies it, silently.**
   - `run` walks every embedded migration in version order. It applies any whose version is not in `_sqlx_migrations`, with no comparison against the highest applied version.
   - A `0013` merged after `0014` and `0015` were applied would run on the next boot, *after* them.
   - It is refused only if it is already applied with a different checksum (`VersionMismatch`) or a previous run left a dirty row (`Dirty`).
3. **Next free number.**
   - **Present on origin/main:** `0001`–`0012` and `0014_blob_refs.sql`.
   - **`0013` has never existed on main.** It is used only by the local branch `feat/1004-run-at` (`0013_schedule_run_at.sql`), which has no PR.
   - **One above the highest is 0015, but 0015 is already claimed twice.** Open draft PR #1255 (`0015_owner_bytes.sql`) and open draft PR #1307 (`0015_event_prune_mark_deletion.sql`) both use it.
   - **0016 and 0017 are claimed too:** 0016 by draft PR #1295 (`0016_event_log_pre_delete_read.sql`) and 0017 by ready PR #1286 (`0017_event_log_topic_prefix.sql`).
   - **The lowest number no branch I could see uses is 0018.** The engineer's "0015 today" is the next number above main's highest, but 0015 is already contested by two PRs.

**Evidence.**
- **The version.** `Cargo.lock` at a4f01255.
- **How the host wires the migrator.**
  - `host/src/pg/mod.rs:61-64` declares `static MIGRATOR: Migrator = sqlx::migrate!("src/pg/migrations")`.
  - `:216` runs `MIGRATOR.run(&pool).await.map_err(to_io)?` at server connect, and `:156` says workers skip migrations.
  - There is no `set_ignore_missing` or `set_locking` call in `host/src`.
- **The macro's defaults.** sqlx-macros-core 0.9.0 `src/migrate.rs:134-143` expands to `Migrator { …, ..Migrator::DEFAULT }`. sqlx-core 0.9.0 `src/migrate/migrator.rs:35-42` sets `ignore_missing: false, no_tx: false, locking: true`.
- **`run_direct`** (sqlx-core `src/migrate/migrator.rs:227-298`):
  - It takes the advisory lock (`:237`; `pg_advisory_lock` in sqlx-postgres `src/migrate.rs:186-198`), then checks for a dirty row (`:249-252`).
  - It calls `validate_applied_migrations` (`:254-255`, defined at `:365-380`), which returns `VersionMissing` unless `ignore_missing`.
  - The apply loop (`:262-287`) compares checksums only for applied versions and otherwise calls `conn.apply`. It has no ordering check.
  - Migrations are sorted by version when resolved (sqlx-core `src/migrate/source.rs:251`).
- **The reown check is stricter than `run`.** `restactd reown` uses its own `check_schema` (`host/src/pg/mod.rs:494-523`). It requires every applied version to be known with a matching checksum (`:513`) *and* every built version to be applied (`:514`).
- **The migration listing.** `git ls-tree origin/main host/src/pg/migrations/`. `git log --all -- 'host/src/pg/migrations/0013*'` shows only 96d45279 (2026-11-04) on `feat/1004-run-at`.
- **The PR claims.** Branch tree listings, plus `gh pr list --head <branch>` for `feat/183-residency-quota` (#1255 draft), `fix/1020-deletion-floor` (#1307 draft), `fix/219-pg-delete-snapshot` (#1295 draft) and `fix/1278-replay-floor` (#1286 ready).

**Confidence.** High (source plus the repo state on 2026-11-10). The claimed-number picture changes as branches move.

---

## B7. Drop on disconnect

**Question.** With the pinned hyper and axum:
- Does an HTTP/1.1 client disconnect drop the handler future while it awaits a `spawn_blocking` join?
- Does an HTTP/2 `RST_STREAM` drop it?
- Does the request timeout?

**Answer.**
1. **HTTP/1.1: yes**, once the client's FIN or close reaches the server and the read buffer holds no further bytes.
   - **What hyper does.** While a request is in flight, hyper's h1 dispatcher keeps reading the socket. On EOF in mid-message it raises an "incomplete" error, shuts the connection down and drops the in-flight service future.
   - **The blocking task keeps running.** Tokio cannot abort a running `spawn_blocking` task, and a dropped `JoinHandle` only detaches it. So restactd's worker, or its in-process wasm, runs to completion and commits, while the handler code after the `.await` never runs.
   - **Experiment** (axum 0.8.9, hyper 1.12.0, hyper-util 0.1.21, tokio 1.54.1; handler sleeps 3 s in `spawn_blocking`):

     | Client action | Result |
     |---|---|
     | Half-close (`shutdown(SHUT_WR)`) at 0.5 s | Handler future dropped at 0.50 s; blocking closure finished at 3.00 s; client got 0 bytes |
     | Full close at 0.5 s | Same |
     | FIN sent together with the request | Handler never started |
     | Pipelined second request, then half-close | **Not** detected; handler completed and the 200 was sent at 3.0 s |
     | Control (client stays connected) | 200 at 3.0 s |

   - **Exceptions.**
     - Bytes left in the read buffer (pipelining).
     - `half_close(true)`, which hyper defaults to false and axum never sets.
     - A peer that disappears without sending FIN or RST: nothing is detected until TCP gives up. The outer timeout still applies.
2. **HTTP/2: not applicable to restactd.** The host compiles no HTTP/2 server.
   - axum's `http2` feature is not in its defaults, and the host uses `axum = "0.8"` with default features.
   - `Cargo.lock` contains no `h2` package, and hyper's `http2` feature requires `dep:h2`.
   - For reference, if HTTP/2 were enabled, hyper's h2 server polls `poll_reset` while the response is pending and returns an error on `RST_STREAM`, which drops the service future.
   - Behind an HTTP/2-terminating proxy, the upstream connection is HTTP/1.1, and what happens on a client reset depends on the proxy (not researched).
3. **Request timeout: yes.** `tokio::time::timeout(dur, next.run(req))` drops the inner future on elapse and answers `504 problem`. The default is 60 s, `0` disables it, and SSE subscribe and `POST /admin/checkpoint` are exempt. The `spawn_blocking` task keeps running, with its wasm permit, as above.

**Evidence.**
- **hyper 1.12.0 `src/proto/h1/dispatch.rs`.**
  - `:166-223` `poll_loop` calls `poll_read` on every turn.
  - `:225-301` `poll_read` falls through to `conn.poll_read_keep_alive` when no head or body is due.
  - `:123-140` `poll_catch`: an error ends in `Dispatched::Shutdown`.
  - `:620-632` the server's `in_flight` holds the service future.
- **hyper `src/proto/h1/conn.rs`.**
  - `:437-447` `poll_read_keep_alive` calls `mid_message_detect_eof` when mid-message.
  - `:493-510`: "if self.state.allow_half_close || !self.io.read_buf().is_empty() { return Poll::Pending }", then a 0-byte read raises `Error::new_incomplete()`.
  - The half-close default is false (`src/server/conn/http1.rs:247`).
- **axum 0.8.9 `src/serve/mod.rs:388-411`.** The per-connection task `select!`s on the connection future, breaks on its result and drops it.
- **tokio 1.54.1 `src/runtime/task/join.rs`.**
  - `:18`: "A `JoinHandle` *detaches* the associated task when it is dropped".
  - `:189`: "tasks spawned using `spawn_blocking` cannot be aborted".
- **restactd.**
  - `host/src/invoke.rs:27-34` holds the permit in the blocking task "even if the awaiting future is dropped".
  - `host/src/lib.rs:1540-1542`: "a verb that outlived its request keeps writing on a blocking thread until the runtime is dropped".
  - The timeout middleware is at `host/src/lib.rs:2390-2447`.
- **HTTP/2 absence.**
  - axum-0.8.9 `Cargo.toml` `[features] default = [form, http1, json, matched-path, original-uri, query, tokio, tower-log, tracing]`.
  - `host/Cargo.toml:54` `axum = "0.8"`.
  - `rg '^name = "h2"'` on `Cargo.lock` at a4f01255 finds nothing (exit 1).
  - hyper-1.12.0 `Cargo.toml` defines `http2 = [… "dep:h2"]`.
  - The counterfactual h2 reset handling is hyper `src/proto/h2/server.rs:452-459`.
- **The experiment.** Scratch crate `research-b/drop-test` with a Python socket client, run as plain processes on loopback. The results are in the table above.
- **The ADR.** ADR-0161 at 6ea50f59 has no text on client disconnects or dropped handler futures (`rg -i 'disconnect|cancel|outlive'` finds nothing relevant).

**Confidence.** High (source plus experiment, at the exact pinned versions).

---

## B8. Same-uid secrets

**Question.** In the reference container image (non-root, default Docker seccomp), can a same-uid child read the parent's `/proc/<ppid>/environ` and a `0600` token file? What privilege separation do comparable re-exec sandboxes use?

**Answer.**
1. **Yes to both.**
   - **Why the reads succeed.**
     - `/proc/<pid>/environ` is gated by a `PTRACE_MODE_READ_FSCREDS` check. A child with the same uid, no extra capabilities and a dumpable parent passes it.
     - Yama's `ptrace_scope` restricts only ATTACH-mode checks.
     - Docker's default seccomp profile allows `openat` and `read`.
     - Docker's default AppArmor profile allows `ptrace (read, readby)` between peers in the same profile and has no rule denying reads of `/proc/<pid>/environ`.
     - Docker's masked paths don't include per-process files.
     - A `0600` file owned by the same uid is readable by plain DAC.
   - **What restactd does and doesn't do.**
     - restactd never calls `prctl(PR_SET_DUMPABLE, 0)` and uses no seccomp, landlock, namespaces, chroot or uid change for workers.
     - The worker's `env_remove` scrub changes only the worker's own environment. The parent's environment, including `RESTACT_JWT_SECRET`, stays readable through `/proc/<ppid>/environ`.
     - `/proc/<pid>/environ` shows the exec-time environment, so even an `unsetenv` in the parent would not clear it.
   - **Verified twice.**
     - On odyssey as plain processes (Yama `ptrace_scope=1`, no AppArmor).
     - In an unprivileged container (`--user 65532:65532`, `Seccomp: 2` meaning the default filter, `CapEff 0`).
   - **A mitigation that works for environ only.** Setting `PR_SET_DUMPABLE 0` in the parent blocks the environ read: the file becomes `root:root r--------` and the read fails with EACCES (tested on odyssey). It does nothing for `0600` files.
2. **Comparable sandboxes separate by uid, filesystem view, namespaces and syscall filters, not by an environment scrub.**
   - **OpenSSH.** Its network-facing `sshd-auth` sandboxes or chroots itself to `/var/empty` and drops to a dedicated unprivileged user (`sshd`), with privileged operations done "by RPC to the parent". `ssh-agent` and `sftp-server` call `platform_disable_tracing`, which sets `prctl(PR_SET_DUMPABLE, 0)`.
   - **Chromium (Linux).** Layer 1 uses user, PID and network namespaces (or a SUID sandbox with an optional chroot to an empty directory), and layer 2 uses seccomp-bpf.
   - **Firecracker jailer.** It sets up cgroups, a mount namespace and chroot, an optional PID namespace and a network namespace, then drops to a given uid and gid before exec. The production guide says "it is recommended that each runs with its unique `uid` and `gid`". Seccomp's "most restrictive filters" are on by default.
   - **restactd's own position.**
     - ADR-0119 states: "Threat bound: code execution as the restactd user already wins (ptrace, `/proc/<pid>/mem`, the environment, the configuration)".
     - ADR-0019 says isolation "still shares a kernel" and names a microVM as the stronger posture.

**Evidence.**
- **Linux semantics.**
  - proc_pid_environ(5): "Permission to access this file is governed by a ptrace access mode PTRACE_MODE_READ_FSCREDS check", and "If, after an execve(2), the process modifies its environment … this file will not reflect those changes" (https://man7.org/linux/man-pages/man5/proc_pid_environ.5.html, fetched 2026-11-10).
  - ptrace(2), "Ptrace access mode checking": access is allowed if the target's real, effective and saved uids match the caller's fsuid (and likewise the gids), or the caller has `CAP_SYS_PTRACE`. It is denied if the target is not dumpable and the caller lacks `CAP_SYS_PTRACE`.
  - The same page: Yama ptrace_scope 1 limits "an operation that requires a PTRACE_MODE_ATTACH check" to descendants (https://man7.org/linux/man-pages/man2/ptrace.2.html, fetched 2026-11-10).
  - Reading environ is a READ-mode check, so Yama does not apply.
- **Docker defaults** (vendor sources).
  - **AppArmor.** `moby/profiles` `apparmor/template.go` (last commit a21872828a, 2026-09-29), line 87: `ptrace (trace,tracedby,read,readby) peer={{.PeerName}},`. Its `@{PROC}` denies (lines 66-72) cover writes outside `/proc/<number>/**` and `/proc/sys/**`, `sysrq-trigger` and `kcore`. Nothing denies reading `/proc/<pid>/environ`.
  - **Masked paths.** `moby/moby` `daemon/pkg/oci/defaults.go:191-206` lists `/proc/acpi, asound, interrupts, kcore, keys, latency_stats, sched_debug, scsi, timer_list, timer_stats` and a powercap path, with no per-process paths. The read-only paths are `:110-116`.
  - **Seccomp.** `moby/profiles` `seccomp/default.json`: rule 0 allows `openat` and `read`, and `ptrace` and `process_vm_readv` are allowed from kernel 4.8 (rule 1).
- **The image.**
  - `Dockerfile:26` uses base `gcr.io/distroless/cc-debian13:nonroot`, and `Dockerfile:157-163` holds `/data` owned by 65532 and `USER 65532:65532`.
  - The comment at `Dockerfile:157-158` reads: "the process-isolation worker re-exec inherits the same uid".
  - `HOME=/home/nonroot` means the compile-cache default key `~/.cache/restactd/key` is created 0600 (`docs/configuration.md:175`).
- **The worker environment.**
  - `host/src/process_exec.rs:366-438`: the worker is the same binary with the same uid. It removes `RESTACT_JWT_SECRET`, the OTEL endpoint and header variables, the `RESTACT_COMPILE_CACHE_*` variables and others (`:378-421`).
  - It keeps `RESTACT_DATABASE_URL` on PostgreSQL (`:427-432`), and the secrets variables, including `RESTACT_SECRETS_TOKEN_FILE` (`host/src/secrets.rs:700-711`).
  - The OpenBao token comes only from a file (`docs/configuration.md:298`).
  - A search for `PR_SET_DUMPABLE|prctl|dumpable|seccomp|landlock|unshare|setuid` in `host/src`, `cli/src` and the Dockerfile at a4f01255 finds only comments and test-only `set_var` and `remove_var` calls.
- **Experiments** (dummy values only).
  1. **Plain processes on odyssey.** A parent holding `DUMMY_JWT` spawned a child without it. The child read `DUMMY_JWT=…` from `/proc/$PPID/environ` and read a `0600` file. After the parent's `unsetenv`, the read still showed the variable.
  2. **Container.** `docker run --rm --network none --user 65532:65532 postgres:17-alpine` (an unprivileged container with the default seccomp; AppArmor is not enabled on odyssey, whose LSM list is `lockdown,capability,landlock,yama,bpf,ima,evm`). The status showed `CapEff 0`, `NoNewPrivs 0` and `Seccomp 2`. The child read the parent's environ variable, a `0600` file, and `/proc/$PPID/maps`.
  3. **Non-dumpable parent.** After `prctl(PR_SET_DUMPABLE, 0)` in the parent, the child's read failed with "Permission denied", and `ls -ln` showed `-r-------- 0 0`.
- **Comparables.**
  - OpenSSH `README.privsep` (openssh-portable master, fetched 2026-11-10) and `platform-tracing.c:59-63`; callers include `ssh-agent.c` and `sftp-server.c`.
  - Chromium "Linux Sandboxing" (`docs/linux/sandboxing.md` at 47cd4f58): the layer definitions, "A SUID binary that will create a new network and PID namespace", "chroot() the process to an empty directory on request", and "certain processes run in their own PID namespace".
  - Firecracker `docs/jailer.md` and `docs/prod-host-setup.md` (main, fetched 2026-11-10).
  - All of these are vendor or project documentation for their own products.
- **restactd's ADRs.** ADR-0119 (`spec/decisions/0119-verified-compile-cache.md:33-35`) and ADR-0019 (`spec/decisions/0019-process-isolation-backend.md:48-49, 69-70`).

**Confidence.** High for the read answers (kernel documentation, two experiments, Docker's profile source). AppArmor was not exercised: odyssey has no AppArmor, so that part rests on the template text. High that the comparables' documentation says what is quoted. No claim is made that the list is exhaustive.

---

## Implications the board may want to check

These are facts only. Each item names the section it comes from.

1. **(B4, B7) A committed delivery can outlive its claim's lapse.** At defaults, a delivery's worker can commit up to about ε after the D21 lapse of 90 s, and further past it if `RESTACT_WORKER_TIMEOUT_MS` exceeds `RESTACT_MAX_VERB_WALL_MS`. After the 504 timeout or a client disconnect, the handler code that would call `webhook_accept` never runs, while the commit still happens on the blocking thread.
2. **(B7) The existing idempotency claim releases on drop.** `IdemClaim` (`host/src/invoke.rs:247-268`) releases its claim when the request future is dropped, "request timeout or client disconnect", even though the blocking task may still be running and may commit. The ADR's replay guard says nothing about the dropped-future case.
3. **(B4) The worker re-reads every record and blob on every request.** Each worker reads *all* deployment records and every distinct deployed blob at startup (`lifecycle.rs:354-378, 908-930`), so per-request worker cost grows with the number of deployments. It also means the worker's view is a whole-store snapshot taken after spawn.
4. **(B8) A subverted worker can plant native code the parent will load.** The worker receives the compile-cache HMAC key on stdin (`WireRequest.compile_cache_key_b64`, `process_exec.rs:29-77`; ADR-0119 D3 lines 85-87), and parent and workers both write cache entries (ADR-0119 line 105-106). That is a path to code the parent deserializes as native code. ADR-0119's threat bound declares same-uid compromise out of scope.
5. **(B8) Parent-only verification doesn't keep keys from a subverted worker.** Under D17, verification runs only in the parent and keys are cached there. With no uid separation, a wasm-escaped worker can still read the parent's environment and memory maps, and with Yama 0, attach to it. The verifier's isolation from the worker rests only on the wasm sandbox.
6. **(B6) Migration numbers already collide.** Two open PRs (#1255 and #1307) both add `0015_*`. Because `run` applies late lower numbers silently and refuses unknown applied versions, two different migrations with the same number would conflict in `_sqlx_migrations` (a checksum mismatch at boot on any database that ran the other one). By inference, a `0013` landing after `0014+` would apply out of order.
7. **(B2) Nothing exercises the release gate today.** No CI or release leg sets either switch, so T26's gate is exercised only by whatever test T26 adds. The release smoke (`scripts/release/smoke.sh`) and `image-boot-smoke.sh` boot release binaries with other variables only.
8. **(B3) Import pruning hides the author's world from the host.** A component's import list reflects calls, not the world it was built against. A guest whose world includes `request` but never calls it ships with no `request` import, so the host cannot tell from its imports which world the author used.
9. **(B1) Two different 413 bodies.** The webhook path's 12 MiB router limit answers the rewritten problem 413. `/mcp` answers rmcp's plain 413 at 4 MiB, and embedder routes keep their own bodies by design (`lib.rs:2859-2862` comment).
10. **(B4) No `invoke_http` exists yet.** None of the 975 branches has an `invoke_http`, a `webhook_claim` or an extended `WireRequest`, so B4's claim timeline assumes D17's placement plus the existing `invoke_op` permit pattern.
