//! ADR-0100 B.6 cluster 7b -- the LAST host `eprintln!` sites become
//! `tracing` events: `wasm_exec/lifecycle.rs`, `wasm_exec/data.rs`,
//! `wasm_exec/native.rs`, `quota.rs`, `policy.rs`. Pins per
//! the conversion brief (rules
//! 1-9) and the cluster 7b pins brief (A)/(C). The crate-wide structural pin
//! (brief (B)) is its own file, `adr0100_b6_c7b_print_allowlist.rs`.
//!
//! Tests only. Production is UNCONVERTED at authoring time: every
//! conversion pin below (JSON twins, filter pins, `SITE_TABLE`) is RED
//! today for exactly that reason; the byte pins and the worker-stdout pin
//! are GREEN today BY DESIGN (rule 1: the bytes must not move; rule 6: the
//! worker's stdout must stay clean) and must stay GREEN through conversion.
//!
//! ## (A) Re-inventory: 14 production `eprintln!` sites
//!
//! `rg -n 'eprintln!|eprint!|println!|print!\(' host/src`, then every hit
//! classified by the brace-depth test-region scanner in
//! `adr0100_b6_c7b_print_allowlist.rs` (test modules, `*_tests.rs` and
//! comments excluded). Every other `eprintln!` hit in the named files is
//! test code: `wasm_exec/deploy.rs:904` (inside `mod tests`, `:593`),
//! `wasm_exec/data.rs:2972-3168` (`mod tests`, `:2423`). `checkpoint.rs`
//! has NO `eprintln!` -- its one print is the stdout `println!` at `:75`
//! (D3 residual, listed below). Outside the named files, only the
//! allowlisted sites remain (`lib.rs` x3, `telemetry.rs` x1 -- see the
//! allowlist file); `process_exec.rs`, `secrets_openbao.rs` and `store.rs`
//! hits are all inside `#[cfg(test)] mod tests`.
//!
//! ## Rule P -- pre-init reachability: **NO for all 14 sites.**
//!
//! No site is reachable before `run()` has called `telemetry::init`:
//! - `WasmtimeExecutor` is NOT re-exported (`lib.rs:38` re-exports only
//!   `InvocationError, Limits, NativeCtx, NativeHandler, NativeVerbSpec,
//!   VerbKind`); `mod wasm_exec` is private. `with_backends` (-> the
//!   pooling fallback, `load_from_store`, `index_one`) is called only from
//!   `serve` (`lib.rs:1002`) and `build_worker_executor` (`lib.rs:2116`,
//!   `:2124`), which `run_worker` calls -- and `run()` calls
//!   `telemetry::init` (`lib.rs:927`) BEFORE branching to either.
//!   `WasmtimeExecutor::new` is `#[cfg(test)]`. `reload_route`/`reload_all`
//!   run only from the postgres deployment listener spawned inside `serve`.
//! - `data.rs`'s `query_objects_capped` is reached from `GET /act`'s
//!   `list_objects_op`, the verb-tier `object.query` capability,
//!   `NativeCtx::query`, and `RouteExecutor::query_objects` -- every one of
//!   them only during a request/invocation. `RouteExecutor` is constructed
//!   only at `lib.rs:1774` (inside the router), never by an embedder.
//! - `native.rs::run_off_reactor` is `pub(crate)`; its only production
//!   caller is `NativeCtx::block_on`, and a `NativeCtx` is constructed only by
//!   the host (`NativeCtx::new` is `pub(super)`) and handed to a native
//!   handler DURING an invocation.
//! - `Quotas::log_config` (`quota.rs:184`) is called once, `lib.rs:1001`,
//!   inside `serve`; `mod quota` is private and `Quotas` is not re-exported.
//! - `policy::parse_admin_matchers` is `pub(crate)`, called only at
//!   `lib.rs:1191`/`:1203`, inside `serve`.
//!
//! So nothing here joins the rule-P allowlist; the allowlist file PROPOSES
//! no addition.
//!
//! ## Targets -- no new constant proposed
//!
//! Every site reuses an existing facade constant:
//! - `TARGET_WASM` (`"restact.wasm"`) -- `wasm_exec/*`'s host-text lines.
//!   Its doc today says "`wasm_exec.rs`'s best-effort STORE-LAYER
//!   persist/reload diagnostics"; the implementer must widen that doc to name
//!   `lifecycle.rs`'s engine/rehydration lines and `native.rs`'s refusal.
//! - `TARGET_GUEST_WASM` (`"restact.guest.wasm"`) -- `wasm_exec/*` lines that
//!   carry a caller/deployer-chosen route or a guest-chosen query prefix
//!   (rule 8). Its doc must gain these sites too.
//! - `TARGET_BOOT` (`"restact.boot"`) -- `quota.rs`/`policy.rs`'s boot
//!   configuration diagnostics (operator env only, `serve()` only). Its doc
//!   today says "`lib.rs`'s boot-time configuration diagnostics"; widen it.
//!
//! ## Verdict table
//!
//! | Site | Level | Target | Pre-init | Rule-8 trace | Why |
//! |---|---|---|---|---|---|
//! | `lifecycle.rs:96` `"warning: pooling allocator unavailable ({e}); using on-demand"` | WARN | `TARGET_WASM` | NO | `{e}` is `wasmtime::Engine::new`'s own error text over the host's pool config, whose only variable input is the OPERATOR's `RESTACT_MAX_VERB_MEMORY_MB` (live: `maximum memory size of 0x5f5e10000000 bytes exceeds the configured memory reservation of 0x100000000 bytes`) -- host. | Degraded (falls back to on-demand), not a failure. **Worker-reachable** (every worker builds its own engine). |
//! | `lifecycle.rs:205` `"warning: could not read deployments from store: {e}"` | WARN | `TARGET_WASM` | NO | `{e}` is `Store::deployments()`'s error: `FsStore`/`MemStore` read an in-memory manifest and never fail; only the PG backend can. **Corrected 2026-09-24 (ADR-0100 D10, m-1):** this row previously said "(`sqlx` text)" as if that were the only shape -- FALSE. `pg/store.rs::deployments()` also surfaces a `serde_json` error over each row's stored JSON; a `Category::Data` mismatch Displayed the offending DEPLOYER-chosen scalar (`route`, `owner`, a policy subject, an `allowed_calls`/`imports` entry) verbatim -- a live leak on this HOST target. Fixed by `pg/store.rs::map_deployment_row_err` (the F-2/`secrets.rs::read_map` S-1 shape): a `Category::Data` error is now a fixed, position-FREE message (n-4, the review: it names no line/column -- `from_value` parses an already-decoded `Value`, which carries none -- unlike the JWKS/OpenBao "position-only" siblings; corrected from a prior "position-only" mischaracterization); `sqlx` text and `Category::Syntax`/`Eof` text are unchanged (neither ever quoted input). -- host (now, in every case). | Lost work: the verb index starts empty. Worker-reachable. |
//! | `lifecycle.rs:212` `"restored {loaded} verb(s) from {}"` (arg `self.store.label()`) | INFO | `TARGET_WASM` | NO | `{loaded}` a count; `label()` a `&'static str` (`"filesystem (durable)"`, …) -- host. | A success notice ("everything else"). **Worker-reachable -- fires on EVERY worker spawn once a verb exists** (the rule-6 pin below). |
//! | `lifecycle.rs:230` `"warning: registry reload of '{route}' failed to read store: {e}"` | WARN | `TARGET_GUEST_WASM` | NO | `{route}` is a PEER's `pg_notify` payload = the route a DEPLOYER chose on `POST /act/modules` -> caller-chosen (rule 8); `{e}` `sqlx` text. | Lost work (the route stays stale). postgres listener only. |
//! | `lifecycle.rs:256` `"warning: registry reconcile failed to read store: {e}"` | WARN | `TARGET_WASM` | NO | **Corrected 2026-09-24 (ADR-0100 D10, m-1):** this row previously said "`{e}` `sqlx` text only" -- FALSE, same defect as `:205` above: `pg/store.rs::deployment()` also surfaces a `serde_json` `Category::Data` error that Displayed a deployer-chosen record scalar verbatim. Fixed by the same `pg/store.rs::map_deployment_row_err` mapping. `{e}` is now always `sqlx` text, or a fixed, position-FREE message (n-4: it names no line/column) for `Category::Data`, or `Category::Syntax`/`Eof` text (never quoted) -- host. | Lost work. postgres listener only. |
//! | `lifecycle.rs:283` `"warning: skip '{}': {e:?}"` (arg `route_esc`, was `rec.route`) | WARN | `TARGET_GUEST_WASM` | NO | `rec.route` deployer-chosen (rule 8; F-1 fixed 2026-09-24, ADR-0100 D10 -- `index_one` now escapes it once, `route_esc`, shared by all three rows here); `{e:?}` is `index_record`'s `DeployError` Debug -- the fixed retired-core-module text, or `compile_code`'s wasmtime/`DisallowedImport(name)` text (a component author's own import name, the review m-6). | Lost work (verb not indexed). Worker-reachable. |
//! | `lifecycle.rs:288` `"warning: blob {} missing for '{}'"` (args `rec.sha256, route_esc`, was `rec.sha256, rec.route`) | WARN | `TARGET_GUEST_WASM` | NO | `rec.sha256` host-computed hex; `rec.route` deployer-chosen (rule 8), escaped. | Lost work. Worker-reachable. |
//! | `lifecycle.rs:292` `"warning: blob read failed for '{}': {e}"` (arg `route_esc`, was `rec.route`) | WARN | `TARGET_GUEST_WASM` | NO | `rec.route` deployer-chosen, escaped; `{e}` is `FsStore::get_blob`'s `io::Error` -- the content-address message (two host-computed hexes) or a filesystem error naming the blob's own path. | Lost work. Worker-reachable. |
//! | `data.rs:839` `"{} store_error plane={plane} err={e}"` (`plane` a fixed label; arg `crate::telemetry::facade::LOG_QUERY`) | ERROR | `TARGET_GUEST_WASM` | NO | (Superseded by ADR-0028 L6: the line now logs `plane=listing|query` and never the prefix; the rest of this cell is the earlier analysis.) `{prefix:?}` was GUEST-chosen on the verb tier (`obj.query({prefix})`, live-probed with a sentinel below) and `""` on `GET /act`; Debug-escaped, so no raw newline. `{e}` is the store's query error: `FsStore::get_attrs`'s `serde_json` error over a corrupt per-object state file (finding F-2: a `Category::Data` error quotes stored object content), or `sqlx` text. **n-2 (the review: recorded choice** -- `{:?}` closes the newline-forging vector (`Debug` for `&str` backslash-escapes a raw `\n`) but leaves a literal space unescaped, unlike `escape_field`'s stricter guarantee. Accepted here: `prefix` is this line's LAST field before `err={e}`, itself a free-form tail rather than another `key=value` a space-splitter must read positionally, so an embedded space in `prefix` cannot shadow a field to its right the way it would in the `access_log`/guest-route lines `escape_field` protects. | The store read FAILED (fail-closed short page); `error` by rule 2, matching cluster 2's `claim_failed fail_closed=true` precedent. **Level is a judgment -- flagged for ruling** (WARN is defensible as "lost work"). Worker-reachable. |
//! | `data.rs:918` `"{} scan_cap_hit plane={plane} reason={reason} scanned={scanned} returned={returned}"` (`plane` and `reason` fixed labels; arg `crate::telemetry::facade::LOG_QUERY`) | WARN | `TARGET_GUEST_WASM` | NO | (Superseded by ADR-0028 L6: `plane=listing|query`, no prefix.) `{prefix:?}` was guest-chosen (verb tier, live-probed) or `""`; the rest host counts. **n-2: same recorded Debug-quote choice as `:839` above** -- the `scanned=`/`returned=` fields that follow are host-computed numbers, not guest content a leading space in `prefix` could impersonate. | Degraded (a short page); **flagged for ruling** (INFO is defensible). Worker-reachable. |
//! | `native.rs:221` `"restact: NativeCtx::block_on called from an async context; refusing (would panic)"` | ERROR | `TARGET_WASM` | NO | Fully static. | The requested operation did not happen (refused) -- `error` by rule 2; **flagged** (WARN defensible: it degrades to `None` instead of panicking). Worker-reachable (native verbs run in the worker). |
//! | `quota.rs:186` `"warning: RESTACT_QUOTA_WINDOW_SECS='{raw}' is not a whole number of seconds in 1..={MAX_WINDOW_SECS}; quota window OFF — caps are lifetime cumulative"` | WARN | `TARGET_BOOT` | NO | `{raw}` the OPERATOR's env value; `MAX_WINDOW_SECS` a const -- host. | Degraded (window off). Parent-only (`serve`). **`\`-continued in source today; the pin's fragment is the FLATTENED literal (the c6/c7a convention) -- the implementer flattens it; the byte pin proves the runtime bytes do not move.** |
//! | `quota.rs:193` `"quota: fuel={} calls={} storage_bytes={} objects={} window={}{}"` | INFO | `TARGET_BOOT` | NO | numbers/`off`/`lifetime` from operator env -- host. | Posture notice. Parent-only. |
//! | `policy.rs:302` `"warning: {env_key}='{raw}' contains an empty/unsupported matcher (owner/prop:/an empty sub: id/unknown); the feature stays OFF"` | WARN | `TARGET_BOOT` | NO | `{env_key}` a hardcoded `"RESTACT_ADMIN_RESET"`/`"RESTACT_ADMIN_CHECKPOINT"`; `{raw}` operator env -- host. | Degraded (feature off). Parent-only. **`\`-continued today; fragment is flattened, as above.** |
//!
//! ## Worker stdout (rule 6)
//!
//! Every `wasm_exec/*` site above is worker-reachable (the `RESTACT_WORKER`
//! child builds its own executor via `build_worker_executor` ->
//! `with_backends`, and runs the verb -- and any `object.query` -- itself).
//! `b6c7b_worker_path_sites_never_reach_worker_stdout_*` below drives a
//! real worker under `RESTACT_ISOLATION=process` with the pooling fallback
//! forced, and proves (a) the worker's own lines reach STDERR (the
//! `restored` line prints only from the worker -- the parent booted with
//! no verbs -- and the pooling warning prints twice, parent + worker), and
//! (b) the worker's STDOUT stayed a clean response: the invocation returns
//! `200 "ok"`, which the parent can only produce by decoding the worker's
//! stdout as a `WireResponse`. GREEN today, must stay GREEN.
//!
//! ## D3 stdout residual (`println!` -- NOT converted, per the brief)
//!
//! 30 `println!` plus the worker's response writer, enumerated with reasons
//! in `adr0100_b6_c7b_print_allowlist.rs`'s `STDOUT_RESIDUAL_D3`:
//! `bootstrap.rs` x6 (`:100`, `:132`, `:165`, `:222`, `:276`, `:374`),
//! `checkpoint.rs:75`, `egress.rs:1210`, `secrets.rs` x2 (`:476`, `:540`),
//! `lib.rs` x20 (`:240`, `:279`, `:292`, `:1059`, `:1080`, `:1100`, `:1111`,
//! `:1132`, `:1152`, `:1164`, `:1182`, `:1193`, `:1197`, `:1211`, `:1216`,
//! `:1228`, `:1324`, `:1327`, `:1409`, `:1413`), and `lib.rs:2214`'s
//! `std::io::stdout()` (the worker response itself).
//!
//! ## Findings (pre-existing; recorded, not fixed -- rule 1)
//!
//! **F-1 -- a deployer can put a raw newline in a route, and FOUR
//! lifecycle lines echo the route unescaped.** Live: `POST
//! /act/modules?verb=c7b%0Afatal%20x:go&kind=action` answers `201`. `:230`/`:283`/`:288`/`:292`
//! print `'{route}'` verbatim, so in TEXT mode a blob fault (or a registry
//! reload, `:230`) on that verb prints a second, deployer-authored line
//! (`fatal x:go'`). The guest target keeps it off any exporter and JSON mode
//! escapes it; the forged line cannot open `fatal:` because `:` is the verb
//! separator. Same class as the review m-4 (fixed there with
//! `escape_field`). **Corrected 2026-09-24 (ADR-0100 D10, m-2):**
//! this row originally said "three" and named only `:283`/`:288`/`:292` --
//! FALSE, it omitted `:230`'s own `'{route}'` interpolation (the SAME
//! deployer-chosen `pg_notify` payload, on the registry-reload path).
//! **FIXED**, not merely recorded: all four now route their `route`/`rec.route`
//! value through `escape_field` (`:230` via a same-name shadow so the
//! `sec_p1_undriven_sites_route_their_value_through_escape_field` structural
//! pin's literal-fragment match on `"registry reload of '{route}'"` still
//! finds it; `:283`/`:288`/`:292` via `index_one`'s `route_esc`).
//!
//! **F-2 -- `data.rs:839`'s `{e}` can quote stored object content.**
//! `FsStore::get_attrs` maps any `serde_json` error verbatim; a
//! `Category::Data` error quotes the offending value (live: a state file
//! `{"k":5,…}` prints `err=invalid type: integer `5`, expected a string at
//! line 1 column 6`). Reaching it needs on-disk corruption (the host only
//! writes valid state), and the guest target keeps it off exporters, but
//! stderr would carry it. The S-1 shape, much lower
//! stakes: object data, not secrets. **FIXED 2026-09-24:**
//! `FsStore::get_attrs` now maps a `Category::Data` error to a fixed
//! position-only message (`secrets.rs::read_map`'s S-1 shape); `Category::
//! Syntax`/`Eof` keep serde's own text (`adr0100_b6_sec_log_hygiene.rs`'s
//! `sec_f2_*` pins).
//!
//! ## Drive-ability
//!
//! **11 of 14 sites are driven live below**, every one with a byte pin and
//! a JSON twin: `:96` (an absurd `RESTACT_MAX_VERB_MEMORY_MB` makes the
//! pool reservation fail), `:212` (restart over a store holding one verb),
//! `:283` (a hand-edited record pointing at a non-component blob with no
//! source binding -- the retired core-module refusal), `:288` (the blob file
//! deleted), `:292` (the blob file's bytes replaced), `data.rs:839` (a
//! pre-seeded state file that is not JSON; both `GET /act` and a JS verb's
//! `obj.query`), `data.rs:918` (a pre-seeded `objects.log` of 10,001 paths
//! with no state files, so every row is examined and none is readable;
//! both tiers), `quota.rs:186`/`:193` and `policy.rs:302` (env only).
//!
//! **Not driven (structural `SITE_TABLE` pin only):**
//! - `lifecycle.rs:205`/`:230`/`:256` -- `FsStore`/`MemStore`
//!   `deployments()` cannot fail (in-memory manifest), and `:230`/`:256` run
//!   only from the postgres deployment listener; each needs a live
//!   PostgreSQL that fails AFTER a successful connect.
//! - `native.rs:221` -- no native verb in the stock binary calls
//!   `NativeCtx::block_on` (`configure_host` registers only `sys:*` query
//!   verbs, behind `RESTACT_DEMO_NATIVE`); driving it needs an embedder
//!   binary. The in-crate unit test `run_off_reactor_refuses_inside_a_runtime`
//!   (`native.rs:326`) drives the branch but asserts only the return value.
//!
//! ## CI reach (carried from the review R2-n6)
//!
//! Every test here that needs the JS runner SKIPs (and passes) when the
//! artifact is absent and `RESTACT_REQUIRE_JS` is unset -- the state of
//! a `cargo test` run before any runner build. CI's `suites-host` job runs
//! `scripts/ci/host-tests.sh` (RESTACT_REQUIRE_JS=1, this binary pinned to
//! `--test-threads=4`) after its required js-runner build, so the rule-8
//! sentinel twins and the worker pin run for real in hosted CI.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c7b_final_sites -- --test-threads=4`.

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::site_pin;

use crate::private_tempdir;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ═════════════════════════════════════════════════════════════════════════
// Harness
// ═════════════════════════════════════════════════════════════════════════

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

/// Every knob this file (or an inherited shell) could set, explicitly unset
/// so one test's env never leaks into another's expectations.
fn strip_env(cmd: &mut Command) {
    for k in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_SDK_DISABLED",
        "RESTACT_LOG",
        "RESTACT_LOG_FORMAT",
        "RESTACT_ISOLATION",
        "RESTACT_DATABASE_URL",
        "RESTACT_MAX_VERB_MEMORY_MB",
        "RESTACT_QUOTA_FUEL",
        "RESTACT_QUOTA_CALLS",
        "RESTACT_QUOTA_STORAGE_BYTES",
        "RESTACT_QUOTA_OBJECTS",
        "RESTACT_QUOTA_WINDOW_SECS",
        "RESTACT_ADMIN_RESET",
        "RESTACT_ADMIN_CHECKPOINT",
        "RESTACT_JS_RUNNER_WASM",
        "RESTACT_JS_RUNNER_SHA",
        "RESTACT_PY_RUNNER_WASM",
        "RESTACT_SEED_DIRS",
        "RESTACT_DEMO_NATIVE",
    ] {
        cmd.env_remove(k);
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> Arc<Mutex<Vec<u8>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

/// The bound on [`HostProc::stderr_when`] / [`HostProc::wait_for_line`]'s
/// condition wait (m-8; the same bound as c7a's
/// `STDERR_WAIT`, 4b47a14).
const STDERR_WAIT: Duration = Duration::from_secs(30);

/// Exact-line presence, over COMPLETE lines only.
fn has_line(stderr: &str, expected: &str) -> bool {
    stderr.lines().any(|l| l == expected)
}

/// JSON-line presence: some complete line parses as JSON with this exact
/// `message` field.
fn has_json_message(stderr: &str, expected: &str) -> bool {
    json_lines(stderr).into_iter().any(|v| v.get("message").and_then(|m| m.as_str()) == Some(expected))
}

struct HostProc {
    child: KillOnDrop,
    base: String,
    err: Arc<Mutex<Vec<u8>>>,
    out: Arc<Mutex<Vec<u8>>>,
    _owned: Option<tempfile::TempDir>,
}

impl HostProc {
    /// Boot over a fresh, throwaway data dir.
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
        let path = data.path().to_path_buf();
        let mut h = Self::start_at(&path, extra_env);
        h._owned = Some(data);
        h
    }

    /// Boot over a caller-owned data dir (restart and pre-seeded-store pins).
    fn start_at(data_dir: &Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let err = spawn_reader(child.stderr.take().expect("piped stderr"));
        let out = spawn_reader(child.stdout.take().expect("piped stdout"));
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if http().get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if Instant::now() > deadline {
                // Kill and reap this child by its own pid before panicking, so a boot that
                // never turns healthy leaves no orphan behind (restact#544).
                let _ = child.kill();
                let _ = child.wait();
                let so_far = String::from_utf8_lossy(&err.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&out.lock().expect("log mutex")));
        Self { child, base, err, out, _owned: None }
    }

    /// Poll until BOTH captured streams stop growing. the review m-8:
    /// this is a STOP-GROWING heuristic, not a condition wait -- if the
    /// reader thread is starved for as little as 200ms while bytes sit in
    /// the pipe, it returns early and a presence assertion downstream reads
    /// a short buffer. Kept ONLY for genuine ABSENCE assertions (a line that
    /// must never appear regardless of how long we wait), each paired with
    /// a presence control in the same test; every PRESENCE assertion below
    /// uses [`Self::stderr_when`] / [`Self::wait_for_line`] instead, which
    /// wait on the EXACT condition the assertion reads (the review
    /// R2-n3's mechanism, commit 4b47a14).
    fn settle(&self) {
        let len = || self.err.lock().expect("log mutex").len() + self.out.lock().expect("log mutex").len();
        let mut last = len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(8);
        while stable < 4 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            let now = len();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }

    /// Review m-8 (the c7a R2-n3 / 4b47a14 mechanism): poll for
    /// `ready` over the captured stderr's COMPLETE LINES ONLY (a half-read
    /// event can neither satisfy nor falsify it), bounded by
    /// [`STDERR_WAIT`]. Returns the text either way, so a condition that
    /// NEVER holds fails the caller's own assertion after the deadline
    /// instead of hanging forever.
    fn stderr_when(&self, ready: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + STDERR_WAIT;
        loop {
            let text = {
                let b = self.err.lock().expect("log mutex");
                let end = b.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
                String::from_utf8_lossy(&b[..end]).into_owned()
            };
            if ready(&text) || Instant::now() > deadline {
                return text;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Convenience over [`Self::stderr_when`]: wait for one EXACT stderr
    /// line -- the shape most presence assertions in this file read.
    fn wait_for_line(&self, needle: &str) -> String {
        self.stderr_when(|s| has_line(s, needle))
    }

    fn stderr_text(&self) -> String {
        self.settle();
        String::from_utf8_lossy(&self.err.lock().expect("log mutex")).into_owned()
    }

    fn stdout_text(&self) -> String {
        self.settle();
        String::from_utf8_lossy(&self.out.lock().expect("log mutex")).into_owned()
    }

    fn deploy_js(&self, route: &str, src: &str) -> u16 {
        let url = format!("{}/act/modules", self.base);
        let req = http()
            .post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", "action")
            .query("lang", "text/javascript")
            .query("wall_ms", "20000");
        status_of(req.send(src))
    }

    fn post_route_body(&self, route: &str) -> (u16, String) {
        body_of(http().post(&format!("{}/act/{route}", self.base)).send(""))
    }

    fn get_body(&self, path_and_query: &str) -> (u16, String) {
        body_of(http().get(&format!("{}{path_and_query}", self.base)).call())
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

fn body_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(resp) => {
            let status = resp.status().as_u16();
            (status, resp.into_body().read_to_string().unwrap_or_default())
        }
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

/// Line-anchored byte pin: exactly `n` stderr lines are byte-equal to
/// `expected` (never a substring match -- the review n-4).
fn assert_line_count(stderr: &str, expected: &str, n: usize) {
    let hits = stderr.lines().filter(|l| *l == expected).count();
    assert_eq!(hits, n, "expected exactly {n} stderr line(s) byte-equal to {expected:?}; full stderr:\n{stderr}");
}

fn json_lines(stderr: &str) -> Vec<serde_json::Value> {
    stderr.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).collect()
}

/// JSON twin: some JSON line's `message` equals `expected_message`, and it
/// has exactly this target and level.
fn assert_json_line(stderr: &str, expected_message: &str, expected_target: &str, expected_level: &str) {
    let v = json_lines(stderr)
        .into_iter()
        .find(|v| v.get("message").and_then(|m| m.as_str()) == Some(expected_message))
        .unwrap_or_else(|| {
            panic!(
                "RESTACT_LOG_FORMAT=json: no JSON line had message == {expected_message:?}; \
                 full stderr:\n{stderr}"
            )
        });
    assert_eq!(v["target"], expected_target, "wrong target for {expected_message:?}: {v}");
    assert_eq!(v["level"], expected_level, "wrong level for {expected_message:?}: {v}");
    assert_eq!(v["fields"], serde_json::json!({}), "rule 4: no structured fields expected: {v}");
}

/// Rule-8 sentinel twin: `sentinel` appears on stderr (presence), every
/// stderr line carrying it is a JSON object (nothing leaked around the
/// formatter), and every such object rides a `restact.guest.` target.
fn assert_sentinel_only_on_guest_targets(stderr: &str, sentinel: &str) {
    let carrying: Vec<&str> = stderr.lines().filter(|l| l.contains(sentinel)).collect();
    assert!(!carrying.is_empty(), "presence control: {sentinel:?} must reach stderr; full stderr:\n{stderr}");
    for line in carrying {
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|_| {
            panic!("a stderr line carrying {sentinel:?} is not a JSON event (unconverted?): {line:?}")
        });
        let target = v["target"].as_str().unwrap_or("");
        assert!(
            target.starts_with("restact.guest."),
            "rule 8: a line carrying guest/caller-chosen bytes ({sentinel:?}) must ride a \
             `restact.guest.` target; got {target:?}: {v}"
        );
    }
}

/// `Some(path)` to the JS runner, or `None` to SKIP (only when
/// `RESTACT_REQUIRE_JS` is unset -- a required-but-missing runner panics).
fn js_runner() -> Option<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default = manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let runner =
        std::env::var("RESTACT_JS_RUNNER_WASM").ok().map(PathBuf::from).filter(|p| p.exists()).unwrap_or(default);
    if runner.exists() {
        return Some(runner);
    }
    let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- set \
               RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this test.";
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but {msg}");
    }
    eprintln!("SKIP: {msg}");
    None
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

// ═════════════════════════════════════════════════════════════════════════
// quota.rs + policy.rs -- env-driven boot diagnostics (TARGET_BOOT)
// ═════════════════════════════════════════════════════════════════════════

const QUOTA_WINDOW_WARNING: &str = "warning: RESTACT_QUOTA_WINDOW_SECS='1h' is not a whole number of seconds in 1..=3153600000; quota window OFF — caps are lifetime cumulative";

fn b6c7b_quota_window_warning_byte_identical() {
    let host = HostProc::start(&[("RESTACT_QUOTA_WINDOW_SECS", "1h")]);
    assert_line_count(&host.wait_for_line(QUOTA_WINDOW_WARNING), QUOTA_WINDOW_WARNING, 1);
}

fn b6c7b_json_format_quota_window_warning_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[("RESTACT_QUOTA_WINDOW_SECS", "1h"), ("RESTACT_LOG_FORMAT", "json")]);
    let stderr = host.stderr_when(|s| has_json_message(s, QUOTA_WINDOW_WARNING));
    assert_json_line(&stderr, QUOTA_WINDOW_WARNING, "restact.boot", "WARN");
}

const QUOTA_POSTURE_LINE: &str = "quota: fuel=1000 calls=off storage_bytes=off objects=off window=60s";

fn b6c7b_quota_posture_line_byte_identical() {
    let host = HostProc::start(&[("RESTACT_QUOTA_FUEL", "1000"), ("RESTACT_QUOTA_WINDOW_SECS", "60")]);
    assert_line_count(&host.wait_for_line(QUOTA_POSTURE_LINE), QUOTA_POSTURE_LINE, 1);
}

fn b6c7b_json_format_quota_posture_line_is_an_info_event_on_restact_boot() {
    let host = HostProc::start(&[
        ("RESTACT_QUOTA_FUEL", "1000"),
        ("RESTACT_QUOTA_WINDOW_SECS", "60"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let stderr = host.stderr_when(|s| has_json_message(s, QUOTA_POSTURE_LINE));
    assert_json_line(&stderr, QUOTA_POSTURE_LINE, "restact.boot", "INFO");
}

const ADMIN_RESET_WARNING: &str = "warning: RESTACT_ADMIN_RESET='owner' contains an empty/unsupported matcher (owner/prop:/an empty sub: id/unknown); the feature stays OFF";
const ADMIN_CHECKPOINT_WARNING: &str = "warning: RESTACT_ADMIN_CHECKPOINT='prop:x,role:ops' contains an empty/unsupported matcher (owner/prop:/an empty sub: id/unknown); the feature stays OFF";

fn b6c7b_admin_matcher_warning_byte_identical_for_both_env_keys() {
    let host = HostProc::start(&[("RESTACT_ADMIN_RESET", "owner"), ("RESTACT_ADMIN_CHECKPOINT", "prop:x,role:ops")]);
    let stderr = host.stderr_when(|s| has_line(s, ADMIN_RESET_WARNING) && has_line(s, ADMIN_CHECKPOINT_WARNING));
    assert_line_count(&stderr, ADMIN_RESET_WARNING, 1);
    assert_line_count(&stderr, ADMIN_CHECKPOINT_WARNING, 1);
}

fn b6c7b_json_format_admin_matcher_warning_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[
        ("RESTACT_ADMIN_RESET", "owner"),
        ("RESTACT_ADMIN_CHECKPOINT", "prop:x,role:ops"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let stderr =
        host.stderr_when(|s| has_json_message(s, ADMIN_RESET_WARNING) && has_json_message(s, ADMIN_CHECKPOINT_WARNING));
    assert_json_line(&stderr, ADMIN_RESET_WARNING, "restact.boot", "WARN");
    assert_json_line(&stderr, ADMIN_CHECKPOINT_WARNING, "restact.boot", "WARN");
}

// ═════════════════════════════════════════════════════════════════════════
// lifecycle.rs -- engine + rehydration (TARGET_WASM / TARGET_GUEST_WASM)
// ═════════════════════════════════════════════════════════════════════════

/// `RESTACT_MAX_VERB_MEMORY_MB` = 100,000,000 MiB per slot cannot be
/// reserved, so the pooling allocator refuses and the engine falls back.
/// The hex sizes are wasmtime's own rendering of that operator value and
/// its fixed 4 GiB reservation -- deterministic, so no mask is needed.
const POOL_ENV: (&str, &str) = ("RESTACT_MAX_VERB_MEMORY_MB", "100000000");
const POOL_WARNING: &str = "warning: pooling allocator unavailable (maximum memory size of 0x5f5e10000000 bytes exceeds the configured memory reservation of 0x100000000 bytes); using on-demand";

fn b6c7b_pooling_allocator_fallback_warning_byte_identical() {
    let host = HostProc::start(&[POOL_ENV]);
    assert_line_count(&host.wait_for_line(POOL_WARNING), POOL_WARNING, 1);
}

fn b6c7b_json_format_pooling_allocator_fallback_is_a_warn_event_on_restact_wasm() {
    let host = HostProc::start(&[POOL_ENV, ("RESTACT_LOG_FORMAT", "json")]);
    let stderr = host.stderr_when(|s| has_json_message(s, POOL_WARNING));
    assert_json_line(&stderr, POOL_WARNING, "restact.wasm", "WARN");
}

const TRIVIAL_JS: &str = r#"function invoke(i){ return "ok"; }"#;

/// First boot: deploy one JS verb at `route`, confirm it answers, stop.
/// Returns the store dir (caller-owned) and the record's `sha256`.
fn store_with_one_js_verb(runner: &Path, route: &str) -> (tempfile::TempDir, String) {
    let dir = private_tempdir::private_tempdir();
    {
        let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
        assert_eq!(host.deploy_js(route, TRIVIAL_JS), 201, "deploy {route}");
        assert_eq!(host.post_route_body(route), (200, "ok".to_string()), "presence control: {route} runs");
    }
    let sha = deployment_record(dir.path(), route)["sha256"].as_str().expect("sha256").to_string();
    (dir, sha)
}

fn deployment_record(dir: &Path, route: &str) -> serde_json::Value {
    let man: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.join("store").join("deployments.json")).expect("read deployments.json"),
    )
    .expect("deployments.json is JSON");
    man.as_array()
        .expect("deployments.json is an array of records")
        .iter()
        .find(|r| r["route"] == route)
        .cloned()
        .unwrap_or_else(|| panic!("no record for {route} in deployments.json: {man}"))
}

fn blob_file(dir: &Path, sha: &str) -> PathBuf {
    let p = dir.join("store").join("blobs").join(format!("{sha}.wasm"));
    assert!(p.exists(), "fixture premise: blob {} exists", p.display());
    p
}

const RESTORED_LINE: &str = "restored 1 verb(s) from filesystem (durable)";

fn b6c7b_restored_verbs_notice_byte_identical_on_restart() {
    let Some(runner) = js_runner() else { return };
    let (dir, _) = store_with_one_js_verb(&runner, "c7b-restore:go");
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_line_count(&host.wait_for_line(RESTORED_LINE), RESTORED_LINE, 1);
}

fn b6c7b_json_format_restored_verbs_notice_is_an_info_event_on_restact_wasm() {
    let Some(runner) = js_runner() else { return };
    let (dir, _) = store_with_one_js_verb(&runner, "c7b-restore-json:go");
    let host = HostProc::start_at(
        dir.path(),
        &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")), ("RESTACT_LOG_FORMAT", "json")],
    );
    let stderr = host.stderr_when(|s| has_json_message(s, RESTORED_LINE));
    assert_json_line(&stderr, RESTORED_LINE, "restact.wasm", "INFO");
}

fn b6c7b_blob_missing_warning_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let (dir, sha) = store_with_one_js_verb(&runner, "c7b-missing:go");
    std::fs::remove_file(blob_file(dir.path(), &sha)).expect("delete the blob");
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    let expected = format!("warning: blob {sha} missing for 'c7b-missing:go'");
    assert_line_count(&host.wait_for_line(&expected), &expected, 1);
}

/// JSON twin AND rule-8 sentinel twin: the route is the DEPLOYER's choice.
fn b6c7b_json_format_blob_missing_is_a_warn_event_on_restact_guest_wasm_and_the_route_never_rides_a_host_target() {
    let Some(runner) = js_runner() else { return };
    let route = "C7B-SENTINEL-ROUTE:go";
    let (dir, sha) = store_with_one_js_verb(&runner, route);
    std::fs::remove_file(blob_file(dir.path(), &sha)).expect("delete the blob");
    let host = HostProc::start_at(
        dir.path(),
        &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")), ("RESTACT_LOG_FORMAT", "json")],
    );
    let expected = format!("warning: blob {sha} missing for '{route}'");
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.guest.wasm", "WARN");
    assert_sentinel_only_on_guest_targets(&stderr, "C7B-SENTINEL-ROUTE");
}

const CORRUPT_BLOB_BYTES: &[u8] = b"c7b-corrupt";

fn blob_read_failed_line(route: &str, sha: &str) -> String {
    format!(
        "warning: blob read failed for '{route}': blob {sha} failed content-address verification (on-disk hash {})",
        sha256_hex(CORRUPT_BLOB_BYTES)
    )
}

fn b6c7b_blob_read_failed_warning_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let (dir, sha) = store_with_one_js_verb(&runner, "c7b-corrupt:go");
    std::fs::write(blob_file(dir.path(), &sha), CORRUPT_BLOB_BYTES).expect("corrupt the blob");
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    let expected = blob_read_failed_line("c7b-corrupt:go", &sha);
    assert_line_count(&host.wait_for_line(&expected), &expected, 1);
}

fn b6c7b_json_format_blob_read_failed_is_a_warn_event_on_restact_guest_wasm() {
    let Some(runner) = js_runner() else { return };
    let (dir, sha) = store_with_one_js_verb(&runner, "c7b-corrupt-json:go");
    std::fs::write(blob_file(dir.path(), &sha), CORRUPT_BLOB_BYTES).expect("corrupt the blob");
    let host = HostProc::start_at(
        dir.path(),
        &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")), ("RESTACT_LOG_FORMAT", "json")],
    );
    let expected = blob_read_failed_line("c7b-corrupt-json:go", &sha);
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.guest.wasm", "WARN");
}

/// Point the record at a content-addressed blob that is NOT a component and
/// drop its source binding: `index_record` refuses it as the retired
/// core-module path, with a fixed `DeployError` Debug text.
fn make_record_a_retired_core_module(dir: &Path, route: &str) {
    const NOT_A_COMPONENT: &[u8] = b"c7b-not-a-component";
    let h = sha256_hex(NOT_A_COMPONENT);
    std::fs::write(dir.join("store").join("blobs").join(format!("{h}.wasm")), NOT_A_COMPONENT).expect("write blob");
    let path = dir.join("store").join("deployments.json");
    let mut man: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read deployments.json")).expect("json");
    let rec = man.as_array_mut().expect("array").iter_mut().find(|r| r["route"] == route).expect("record for route");
    rec["sha256"] = serde_json::Value::String(h);
    rec["source_sha256"] = serde_json::Value::Null;
    std::fs::write(&path, serde_json::to_vec(&man).expect("serialize")).expect("write deployments.json");
}

fn skip_line(route: &str) -> String {
    format!(
        "warning: skip '{route}': InvalidComponent(\"uses the retired core-module execution path; re-deploy as wasm or text/javascript\")"
    )
}

fn b6c7b_index_record_skip_warning_byte_identical() {
    let Some(runner) = js_runner() else { return };
    let (dir, _) = store_with_one_js_verb(&runner, "c7b-skip:go");
    make_record_a_retired_core_module(dir.path(), "c7b-skip:go");
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    let expected = skip_line("c7b-skip:go");
    assert_line_count(&host.wait_for_line(&expected), &expected, 1);
}

fn b6c7b_json_format_index_record_skip_is_a_warn_event_on_restact_guest_wasm() {
    let Some(runner) = js_runner() else { return };
    let (dir, _) = store_with_one_js_verb(&runner, "c7b-skip-json:go");
    make_record_a_retired_core_module(dir.path(), "c7b-skip-json:go");
    let host = HostProc::start_at(
        dir.path(),
        &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")), ("RESTACT_LOG_FORMAT", "json")],
    );
    let expected = skip_line("c7b-skip-json:go");
    let stderr = host.stderr_when(|s| has_json_message(s, &expected));
    assert_json_line(&stderr, &expected, "restact.guest.wasm", "WARN");
}

// ═════════════════════════════════════════════════════════════════════════
// data.rs -- the object-query diagnostics (TARGET_GUEST_WASM), over a
// PRE-SEEDED filesystem store.
// ═════════════════════════════════════════════════════════════════════════

/// A store dir whose `objects.log` lists `paths`, stamped with the current
/// format (so no pre-stamp adoption notice), and whose `state/` holds a
/// NON-JSON file for each path in `corrupt` (every other path has no state
/// file at all, which the store reads as an empty object).
fn seeded_store(paths: &[String], corrupt: &[&str]) -> tempfile::TempDir {
    let dir = private_tempdir::private_tempdir();
    std::fs::create_dir_all(dir.path().join("store").join("state")).expect("mkdir state");
    std::fs::create_dir_all(dir.path().join("store").join("blobs")).expect("mkdir blobs");
    std::fs::write(dir.path().join("store").join("format.json"), br#"{"format":"restact-fsstore/3"}"#)
        .expect("format.json");
    std::fs::write(dir.path().join("store").join("objects.log"), crate::seed_log::object_log(paths))
        .expect("objects.log");
    for p in corrupt {
        std::fs::write(
            dir.path().join("store").join("state").join(format!("{}.json", sha256_hex(p.as_bytes()))),
            b"c7b-not-json",
        )
        .expect("corrupt state file");
    }
    // A store with data boots only with its identity key (ADR-0173 D3).
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join("identity.key"))
            .expect("identity.key");
        std::io::Write::write_all(&mut f, &[0x42u8; 32]).expect("write identity.key");
    }
    dir
}

const PFX_SENTINEL: &str = "C7B-SENTINEL-PFX/";
const STORE_ERROR_LISTING: &str = r#"restact.query store_error plane=listing err=expected value at line 1 column 1"#;

fn store_error_store() -> tempfile::TempDir {
    let bad = format!("{PFX_SENTINEL}bad");
    seeded_store(std::slice::from_ref(&bad), &[&bad])
}

fn query_verb_src(prefix: &str) -> String {
    format!(r#"function invoke(i){{ const p = obj.query({{prefix: "{prefix}"}}); return "n=" + p.objects.length; }}"#)
}

fn b6c7b_query_store_error_on_get_act_listing_byte_identical() {
    let dir = store_error_store();
    let host = HostProc::start_at(dir.path(), &[]);
    assert_eq!(host.get_body("/act").0, 503, "a store error fails the listing, not a short page");
    assert_line_count(&host.wait_for_line(STORE_ERROR_LISTING), STORE_ERROR_LISTING, 1);
}

fn b6c7b_json_format_query_store_error_is_an_error_event_on_restact_guest_wasm() {
    let dir = store_error_store();
    let host = HostProc::start_at(dir.path(), &[("RESTACT_LOG_FORMAT", "json")]);
    assert_eq!(host.get_body("/act").0, 503);
    let stderr = host.stderr_when(|s| has_json_message(s, STORE_ERROR_LISTING));
    assert_json_line(&stderr, STORE_ERROR_LISTING, "restact.guest.wasm", "ERROR");
}

/// The GUEST chooses the prefix on the verb tier (`obj.query`), so the
/// line carries guest bytes: byte pin in text mode, then the rule-8
/// sentinel twin in JSON mode.
fn b6c7b_query_store_error_on_the_verb_tier_logs_the_plane_not_the_prefix() {
    let Some(runner) = js_runner() else { return };
    let dir = store_error_store();
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("c7bq:go", &query_verb_src(PFX_SENTINEL)), 201);
    let (status, body) = host.post_route_body("c7bq:go");
    assert_eq!(status, 503, "a store error fails the verb's query as 503 `unavailable`: {body}");
    assert!(body.contains("unavailable"), "the problem document names the `unavailable` type: {body}");
    assert!(!body.contains("C7B-SENTINEL-PFX"), "the guest-chosen prefix leaked into the response: {body}");
    let expected = r#"restact.query store_error plane=query err=expected value at line 1 column 1"#.to_string();
    assert_line_count(&host.wait_for_line(&expected), &expected, 1);
}

fn b6c7b_json_format_query_store_error_never_carries_the_guest_prefix() {
    let Some(runner) = js_runner() else { return };
    let dir = store_error_store();
    let host = HostProc::start_at(
        dir.path(),
        &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")), ("RESTACT_LOG_FORMAT", "json")],
    );
    assert_eq!(host.deploy_js("c7bq:go", &query_verb_src(PFX_SENTINEL)), 201);
    let (status, body) = host.post_route_body("c7bq:go");
    assert_eq!(status, 503, "a store error fails the verb's query as 503 `unavailable`: {body}");
    assert!(!body.contains("C7B-SENTINEL-PFX"), "the guest-chosen prefix leaked into the response: {body}");
    let line = r#"restact.query store_error plane=query err=expected value at line 1 column 1"#;
    let stderr = host.stderr_when(|s| has_json_message(s, line));
    assert_json_line(&stderr, line, "restact.guest.wasm", "ERROR");
    assert!(!stderr.contains("C7B-SENTINEL-PFX"), "the guest-chosen prefix leaked into the log:\n{stderr}");
}

const CAP_SENTINEL: &str = "C7B-SENTINEL-CAP/";
const SCAN_CAP_LISTING: &str = r#"restact.query scan_cap_hit plane=listing reason=scan scanned=10000 returned=0"#;

/// 10,001 indexed paths with no state files: every row is examined, none
/// is readable (an empty object is listed only to its owner), so the
/// 10,000-row scan cap is hit.
fn scan_cap_store() -> tempfile::TempDir {
    let paths: Vec<String> = (0..10_001).map(|i| format!("{CAP_SENTINEL}o{i:05}")).collect();
    seeded_store(&paths, &[])
}

fn b6c7b_query_scan_cap_hit_on_get_act_listing_byte_identical() {
    let dir = scan_cap_store();
    let host = HostProc::start_at(dir.path(), &[]);
    let (status, body) = host.get_body("/act");
    assert_eq!(status, 200);
    assert!(body.contains("nextPageToken"), "presence control: a capped page carries a continuation: {body}");
    assert_line_count(&host.wait_for_line(SCAN_CAP_LISTING), SCAN_CAP_LISTING, 1);
}

fn b6c7b_json_format_query_scan_cap_hit_is_a_warn_event_on_restact_guest_wasm() {
    let dir = scan_cap_store();
    let host = HostProc::start_at(dir.path(), &[("RESTACT_LOG_FORMAT", "json")]);
    assert_eq!(host.get_body("/act").0, 200);
    let stderr = host.stderr_when(|s| has_json_message(s, SCAN_CAP_LISTING));
    assert_json_line(&stderr, SCAN_CAP_LISTING, "restact.guest.wasm", "WARN");
}

fn b6c7b_query_scan_cap_hit_on_the_verb_tier_logs_the_plane_not_the_prefix() {
    let Some(runner) = js_runner() else { return };
    let dir = scan_cap_store();
    let host = HostProc::start_at(dir.path(), &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8"))]);
    assert_eq!(host.deploy_js("c7bcap:go", &query_verb_src(CAP_SENTINEL)), 201);
    assert_eq!(host.post_route_body("c7bcap:go"), (200, "n=0".to_string()));
    let expected = r#"restact.query scan_cap_hit plane=query reason=scan scanned=10000 returned=0"#.to_string();
    assert_line_count(&host.wait_for_line(&expected), &expected, 1);
}

fn b6c7b_json_format_query_scan_cap_hit_never_carries_the_guest_prefix() {
    let Some(runner) = js_runner() else { return };
    let dir = scan_cap_store();
    let host = HostProc::start_at(
        dir.path(),
        &[("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")), ("RESTACT_LOG_FORMAT", "json")],
    );
    assert_eq!(host.deploy_js("c7bcap:go", &query_verb_src(CAP_SENTINEL)), 201);
    assert_eq!(host.post_route_body("c7bcap:go"), (200, "n=0".to_string()));
    let line = r#"restact.query scan_cap_hit plane=query reason=scan scanned=10000 returned=0"#;
    let stderr = host.stderr_when(|s| has_json_message(s, line));
    assert_json_line(&stderr, line, "restact.guest.wasm", "WARN");
    assert!(!stderr.contains("C7B-SENTINEL-CAP"), "the guest-chosen prefix leaked into the log:\n{stderr}");
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 6 -- the worker path: every wasm_exec site above also runs in the
// RESTACT_WORKER child; its diagnostics must reach STDERR and never its
// stdout (which carries only the response the parent decodes).
// ═════════════════════════════════════════════════════════════════════════

fn b6c7b_worker_path_sites_never_reach_worker_stdout_and_do_reach_stderr() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_ISOLATION", "process"),
        POOL_ENV,
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
    ]);
    // The parent booted over an EMPTY store: no `restored` line yet. A
    // structural absence (nothing to restore, ever, regardless of timing),
    // so `settle()`'s stop-growing heuristic is fine here; its presence
    // control is the wait immediately below, once a verb HAS been deployed.
    assert_line_count(&host.stderr_text(), RESTORED_LINE, 0);
    assert_eq!(host.deploy_js("c7bworker:go", TRIVIAL_JS), 201);
    // A 200 "ok" is only possible if the parent decoded the worker's
    // stdout as a clean WireResponse -- any diagnostic written to the
    // worker's stdout would corrupt it.
    assert_eq!(host.post_route_body("c7bworker:go"), (200, "ok".to_string()), "worker stdout must stay clean");
    let stderr =
        host.stderr_when(|s| has_line(s, RESTORED_LINE) && s.lines().filter(|l| *l == POOL_WARNING).count() >= 2);
    assert_line_count(&stderr, RESTORED_LINE, 1); // the worker's own rehydration
    assert_line_count(&stderr, POOL_WARNING, 2); // parent boot + the worker's engine
    let stdout = host.stdout_text();
    // n-7: THIS check sees only the PARENT's stdout --
    // `HostProc` never captures the worker child's own stdout stream
    // separately. The worker half of "no diagnostic may ever reach
    // stdout" is proven above instead: a `200 "ok"` is only reachable if
    // the parent decoded the worker's stdout as a clean `WireResponse`
    // with no diagnostic bytes mixed in (any would have corrupted the
    // decode into a 500, per Check 7 / mutation MB1).
    assert!(
        !stdout.contains("restored ") && !stdout.contains("pooling allocator"),
        "no diagnostic may ever reach the PARENT's stdout (the worker's stdout cleanliness is proven \
         separately, by the 200 \"ok\" decode above); stdout:\n{stdout}"
    );
}

fn b6c7b_json_format_worker_path_sites_are_events_on_restact_wasm() {
    let Some(runner) = js_runner() else { return };
    let host = HostProc::start(&[
        ("RESTACT_ISOLATION", "process"),
        POOL_ENV,
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8")),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    assert_eq!(host.deploy_js("c7bworker-json:go", TRIVIAL_JS), 201);
    assert_eq!(host.post_route_body("c7bworker-json:go"), (200, "ok".to_string()));
    let pool_event_count = |s: &str| {
        json_lines(s)
            .into_iter()
            .filter(|v| v["message"] == POOL_WARNING && v["target"] == "restact.wasm" && v["level"] == "WARN")
            .count()
    };
    let stderr = host.stderr_when(|s| has_json_message(s, RESTORED_LINE) && pool_event_count(s) >= 2);
    assert_json_line(&stderr, RESTORED_LINE, "restact.wasm", "INFO");
    let pool_events = pool_event_count(&stderr);
    assert_eq!(pool_events, 2, "both the parent's and the worker's pooling fallback are events; stderr:\n{stderr}");
}

// ═════════════════════════════════════════════════════════════════════════
// Filter pins -- each absence has a same-payload presence control, and each
// target-keyed absence has a second control silencing a DIFFERENT target
// (m-3).
// ═════════════════════════════════════════════════════════════════════════

/// Level: `RESTACT_LOG=warn` hides the INFO posture line but keeps the WARN
/// window warning (same boot, same payload).
fn b6c7b_restact_log_warn_hides_the_quota_posture_info_line_but_not_the_window_warning() {
    let env = [("RESTACT_QUOTA_FUEL", "1000"), ("RESTACT_QUOTA_WINDOW_SECS", "1h")];
    let posture = "quota: fuel=1000 calls=off storage_bytes=off objects=off window=lifetime";
    let mut quiet_env = env.to_vec();
    quiet_env.push(("RESTACT_LOG", "warn"));
    // Wait on the line this SAME boot still emits (the WARN window
    // warning) -- its arrival is the sync point proving the buffer already
    // holds everything the filtered-out posture line would have joined.
    let stderr = HostProc::start(&quiet_env).wait_for_line(QUOTA_WINDOW_WARNING);
    assert_line_count(&stderr, posture, 0);
    assert_line_count(&stderr, QUOTA_WINDOW_WARNING, 1);
    // Presence control: RESTACT_LOG unset -- the only difference.
    let stderr = HostProc::start(&env).wait_for_line(posture);
    assert_line_count(&stderr, posture, 1);
}

/// Target: `restact.boot=off` silences the quota/policy warnings; silencing
/// `restact.wasm` does not.
fn b6c7b_restact_boot_off_silences_the_quota_and_admin_warnings() {
    let env = [("RESTACT_QUOTA_WINDOW_SECS", "1h"), ("RESTACT_ADMIN_RESET", "owner")];
    for (log, expect) in [(None, 1), (Some("info,restact.boot=off"), 0), (Some("info,restact.wasm=off"), 1)] {
        let mut e = env.to_vec();
        if let Some(l) = log {
            e.push(("RESTACT_LOG", l));
        }
        let host = HostProc::start(&e);
        // Present cases wait on BOTH lines (same target, same boot phase);
        // the absent case (`restact.boot=off`) can wait on neither, so it
        // keeps the settle-based read -- its presence control is the OTHER
        // two iterations of this same loop.
        let stderr = if expect >= 1 {
            host.stderr_when(|s| has_line(s, QUOTA_WINDOW_WARNING) && has_line(s, ADMIN_RESET_WARNING))
        } else {
            host.stderr_text()
        };
        assert_line_count(&stderr, QUOTA_WINDOW_WARNING, expect);
        assert_line_count(&stderr, ADMIN_RESET_WARNING, expect);
    }
}

/// Target: `restact.wasm=off` silences the pooling fallback; silencing
/// `restact.boot` does not.
fn b6c7b_restact_wasm_off_silences_the_pooling_fallback_warning() {
    for (log, expect) in [(None, 1), (Some("info,restact.wasm=off"), 0), (Some("info,restact.boot=off"), 1)] {
        let mut e = vec![POOL_ENV];
        if let Some(l) = log {
            e.push(("RESTACT_LOG", l));
        }
        let host = HostProc::start(&e);
        let stderr = if expect >= 1 { host.wait_for_line(POOL_WARNING) } else { host.stderr_text() };
        assert_line_count(&stderr, POOL_WARNING, expect);
    }
}

/// Target: `restact.guest.wasm=off` silences the query store-error line;
/// silencing the HOST `restact.wasm` target does not (it is not a prefix of
/// `restact.guest.wasm`).
fn b6c7b_restact_guest_wasm_off_silences_the_query_store_error_line() {
    for (log, expect) in [(None, 1), (Some("info,restact.guest.wasm=off"), 0), (Some("info,restact.wasm=off"), 1)] {
        let dir = store_error_store();
        let e: Vec<(&str, &str)> = log.map(|l| ("RESTACT_LOG", l)).into_iter().collect();
        let host = HostProc::start_at(dir.path(), &e);
        assert_eq!(host.get_body("/act").0, 503, "the failing listing is the presence of the payload");
        let stderr = if expect >= 1 { host.wait_for_line(STORE_ERROR_LISTING) } else { host.stderr_text() };
        assert_line_count(&stderr, STORE_ERROR_LISTING, expect);
    }
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9: every site's level, target and args, via the shared helper --
// whole literal edge to edge, empty fields region, exact args.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    // -- wasm_exec/lifecycle.rs (8) --
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: pooling allocator unavailable ({e}); using on-demand",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: could not read deployments from store: {e}",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "restored {loaded} verb(s) from {}",
        level: "info",
        target: "TARGET_WASM",
        args: "self.store.label()",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: registry reload of '{route}' failed to read store: {e}",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: registry reconcile failed to read store: {e}",
        level: "warn",
        target: "TARGET_WASM",
        args: "",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: skip '{}': {e:?}",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        // ADR-0100 D10: was `rec.route` -- now the
        // ESCAPED copy `index_one` computes once at the top of the function
        // (`escape_field(&rec.route)`), shared by all three sites below.
        args: "route_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: blob {} missing for '{}'",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "rec.sha256, route_esc",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/lifecycle.rs",
        fragment: "warning: blob read failed for '{}': {e}",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "route_esc",
    },
    // -- wasm_exec/data.rs (2) --
    site_pin::SitePin {
        file: "src/wasm_exec/data.rs",
        fragment: "{} store_error plane={plane} err={e}",
        level: "error",
        target: "TARGET_GUEST_WASM",
        args: "crate::telemetry::facade::LOG_QUERY",
    },
    site_pin::SitePin {
        file: "src/wasm_exec/data.rs",
        fragment: "{} scan_cap_hit plane={plane} reason={reason} scanned={scanned} returned={returned}",
        level: "warn",
        target: "TARGET_GUEST_WASM",
        args: "crate::telemetry::facade::LOG_QUERY",
    },
    // -- wasm_exec/native.rs (1) --
    site_pin::SitePin {
        file: "src/wasm_exec/native.rs",
        fragment: "restact: NativeCtx::block_on called from an async context; refusing (would panic)",
        level: "error",
        target: "TARGET_WASM",
        args: "",
    },
    // -- quota.rs (2) -- the first is `\`-continued today; this fragment is
    // the FLATTENED literal (site_pin.rs layout constraint), so the
    // implementer flattens it; its byte pin proves the runtime bytes hold.
    site_pin::SitePin {
        file: "src/quota.rs",
        fragment: "warning: RESTACT_QUOTA_WINDOW_SECS='{raw}' is not a whole number of seconds in 1..={MAX_WINDOW_SECS}; quota window OFF — caps are lifetime cumulative",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/quota.rs",
        fragment: "quota: fuel={} calls={} storage_bytes={} objects={} window={}{}",
        level: "info",
        target: "TARGET_BOOT",
        args: r#"show(self.max_fuel), show(self.max_calls), show(storage_cap), show(object_cap), self.window.map_or("lifetime".to_string(), |w| format!("{}s", w.as_secs())), self.webhook_posture(webhook_account)"#,
    },
    // -- policy.rs (1) -- `\`-continued today; flattened fragment, as above.
    site_pin::SitePin {
        file: "src/policy.rs",
        fragment: "warning: {env_key}='{raw}' contains an empty/unsupported matcher (owner/prop:/an empty sub: id/unknown); the feature stays OFF",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
];

fn b6c7b_every_site_has_pinned_level_target_and_args() {
    assert_eq!(SITE_TABLE.len(), 14, "cluster 7b's re-inventory names 14 sites");
    // One site at a time, so an unconverted site's panic (no enclosing
    // `tracing::<level>!(` yet) is reported alongside every other failure
    // instead of hiding them.
    let mut failures = Vec::new();
    for pin in SITE_TABLE {
        let result = std::panic::catch_unwind(|| site_pin::check_sites(std::slice::from_ref(pin)));
        match result {
            Ok(f) => failures.extend(f),
            Err(p) => {
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                failures.push(format!("{}: {:?}: {}", pin.file, pin.fragment, msg.lines().next().unwrap_or("")));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9: every cluster-7b site's level, target and args must match -- {} \
         mismatch(es):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The reused constants still carry the values every JSON twin above spells
/// literally (the value-drift catch for an ADMITTED drift, e.g.
/// `restact.wasm` -> `restact.wasmx`, which no export-filter probe sees).
fn b6c7b_facade_still_mints_the_reused_target_constants() {
    let facade = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"))
        .expect("read src/telemetry/facade.rs");
    for (name, value) in [
        ("TARGET_WASM", "restact.wasm"),
        ("TARGET_GUEST_WASM", "restact.guest.wasm"),
        ("TARGET_BOOT", "restact.boot"),
        ("LOG_QUERY", "restact.query"),
    ] {
        let needle = format!("pub(crate) const {name}: &str = \"{value}\";");
        assert!(facade.contains(&needle), "facade.rs must still define `{needle}`");
    }
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_01() {
    batch!(
        b6c7b_quota_window_warning_byte_identical,
        b6c7b_json_format_quota_window_warning_is_a_warn_event_on_restact_boot,
        b6c7b_quota_posture_line_byte_identical,
        b6c7b_json_format_quota_posture_line_is_an_info_event_on_restact_boot,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_02() {
    batch!(
        b6c7b_admin_matcher_warning_byte_identical_for_both_env_keys,
        b6c7b_json_format_admin_matcher_warning_is_a_warn_event_on_restact_boot,
        b6c7b_pooling_allocator_fallback_warning_byte_identical,
        b6c7b_json_format_pooling_allocator_fallback_is_a_warn_event_on_restact_wasm,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_03() {
    batch!(
        b6c7b_restored_verbs_notice_byte_identical_on_restart,
        b6c7b_json_format_restored_verbs_notice_is_an_info_event_on_restact_wasm,
        b6c7b_blob_missing_warning_byte_identical,
        b6c7b_json_format_blob_missing_is_a_warn_event_on_restact_guest_wasm_and_the_route_never_rides_a_host_target,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_04() {
    batch!(
        b6c7b_blob_read_failed_warning_byte_identical,
        b6c7b_json_format_blob_read_failed_is_a_warn_event_on_restact_guest_wasm,
        b6c7b_index_record_skip_warning_byte_identical,
        b6c7b_json_format_index_record_skip_is_a_warn_event_on_restact_guest_wasm,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_05() {
    batch!(
        b6c7b_query_store_error_on_get_act_listing_byte_identical,
        b6c7b_json_format_query_store_error_is_an_error_event_on_restact_guest_wasm,
        b6c7b_query_store_error_on_the_verb_tier_logs_the_plane_not_the_prefix,
        b6c7b_json_format_query_store_error_never_carries_the_guest_prefix,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_06() {
    batch!(
        b6c7b_query_scan_cap_hit_on_get_act_listing_byte_identical,
        b6c7b_json_format_query_scan_cap_hit_is_a_warn_event_on_restact_guest_wasm,
        b6c7b_query_scan_cap_hit_on_the_verb_tier_logs_the_plane_not_the_prefix,
        b6c7b_json_format_query_scan_cap_hit_never_carries_the_guest_prefix,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_07() {
    batch!(
        b6c7b_worker_path_sites_never_reach_worker_stdout_and_do_reach_stderr,
        b6c7b_json_format_worker_path_sites_are_events_on_restact_wasm,
        b6c7b_restact_log_warn_hides_the_quota_posture_info_line_but_not_the_window_warning,
        b6c7b_restact_boot_off_silences_the_quota_and_admin_warnings,
    );
}

#[test]
fn adr0100_b6_c7b_final_sites_batch_08() {
    batch!(
        b6c7b_restact_wasm_off_silences_the_pooling_fallback_warning,
        b6c7b_restact_guest_wasm_off_silences_the_query_store_error_line,
        b6c7b_every_site_has_pinned_level_target_and_args,
        b6c7b_facade_still_mints_the_reused_target_constants,
    );
}
