//! ADR-0100 B.6 cluster 6 (`host/src/lib.rs`'s boot/auth/lifecycle
//! diagnostics) -- the `eprintln!` -> `tracing` conversion pins, per
//! `.superpowers/sdd/observability-2026-09/brief-B6-conversion.md`'s
//! "Per-cluster pins"/"Conversion rules" and
//! `.superpowers/sdd/observability-2026-09/brief-B6-c6-pins.md`'s
//! orchestrator rulings (P/S/Levels/Targets). Tests only -- production code
//! is UNCHANGED at HEAD, so every "driven" and structural pin below is RED
//! today for the expected reason (the site is still a raw `eprintln!`, or
//! `facade.rs` mints no `TARGET_BOOT`/`TARGET_LIFECYCLE`/`TARGET_AUTH`
//! constant yet).
//!
//! ## Re-inventory (rg-confirmed, `#[cfg(test)]`/comments excluded): 19 sites
//!
//! ## PRE-INIT-REACHABLE FINDINGS -- listed FIRST per the brief's own
//! instruction ("record ... for me to rule on"; these two rows are NOT
//! pinned as converted, ruling P):
//!
//! | Site | Pre-init reachable | Path |
//! |---|---|---|
//! | `lib.rs:612` `"restact: register_route ignored -- invalid HTTP method {method:?}"` | **YES** | `HostBuilder::register_route` executes its body IMMEDIATELY when an embedder calls it while building the `HostBuilder` value -- e.g. tabularasa's own `main.rs::build_host_builder()` chains `.register_route(...)` calls BEFORE ever calling `restact_host::run(builder)`. `run()` is the ONLY place `telemetry::init` is called (`lib.rs:916`). So an embedder that passes an unparseable HTTP method string to `.register_route` before calling `run` hits this `eprintln!` with NO subscriber installed -- converting it to a `tracing` event would SILENTLY LOSE the diagnostic (a regression from today's always-printed `eprintln!`), exactly the failure mode ruling P warns about. |
//! | `lib.rs:620` `"restact: register_route ignored -- unsupported method {parsed} (use GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS)"` | **YES** | Same call site (`HostBuilder::register_route`), the sibling branch (`axum::routing::MethodFilter::try_from` fails). Identical pre-init reachability argument as `:612`. |
//!
//! **Recommendation applied by this pin file (pending the orchestrator's
//! explicit confirmation):** both sites extend ruling P's own rationale --
//! "the pre-subscriber boot path ... stays `eprintln!` by design" --
//! because they are reachable BEFORE `run()`/`telemetry::init` for exactly
//! the same structural reason as the P line itself (`lib.rs:917`), not
//! merely a case of "init itself reporting failure". The structural
//! eprintln!-count pin below (`b6c6_eprintln_allowlist_is_exactly_p_and_
//! register_route`) therefore expects THREE surviving `eprintln!` lines --
//! `:917` (P) plus `:612`/`:620` -- not the brief's literal "the only
//! `eprintln!` ... is the one allowlisted P line" (which this file's
//! header table shows is not achievable without the regression rule P
//! itself exists to prevent). **This is the finding the orchestrator must
//! rule on before the implementer runs**; if the ruling differs (e.g. an
//! embedder-facing API change makes `register_route` lazy, or the
//! subscriber is installed even earlier), this pin file's structural test
//! needs a matching edit in the SAME change as that ruling.
//!
//! ## Verdict table -- every other site (16 sites; the P line, `:917`,
//! stays `eprintln!` by design and is not itself converted or pinned here
//! beyond the structural allowlist)
//!
//! Level rulings applied: a `fatal:`-prefixed line that `exit`s is ERROR; an
//! `error:`-prefixed line that reports a failed operation (even one that
//! does not `exit`, e.g. the two OIDC config refusals) is ERROR per the
//! general "a line reporting a failure ... is error" rule
//! (`brief-B6-conversion.md` rule 2); `warning:`/`auth: WARNING` lines are
//! WARN; `shutdown signal received ...` is an INFO lifecycle notice; the
//! `coordinator: cross-process advisory locks ...` line reports a
//! successful, non-degraded outcome ("everything else") so it is INFO;
//! `{LOG_READYZ} store_unreachable` has no existing pins anywhere in the
//! tree (`rg -n 'LOG_READYZ|restact.readyz' host/tests` -- no hits), so its
//! level is WARN per the ruling's own default; `auth: OIDC rejected token:
//! {e}` reports a per-request 401 (a routine, non-paging, degraded/handled
//! outcome, not a host malfunction) so it is WARN, matching the "warning:"
//! family's semantics rather than the boot `fatal:`/`error:` family's.
//!
//! | Site | Level | Target | Why |
//! |---|---|---|---|
//! | `lib.rs:257` `"fatal: cannot connect to RESTACT_DATABASE_URL: {e}"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; `{e}` is `sqlx`'s own connection-error Display (host/library text -- no caller/guest bytes ever reach `open_backends`, which runs only from `serve` (post-init, parent-only: `run_worker` returns before `serve` is ever called, `lib.rs:923-925`)). `#[cfg(feature = "postgres")]`-gated in production, but the site_pin structural check is TEXTUAL (reads the file as text, feature-flag-independent), so it is pinned unconditionally; the PROCESS-LEVEL byte pin below is feature-gated (`#[cfg(feature = "postgres")]`) since the branch is only compiled with that feature. |
//! | `lib.rs:264` `"warning: RESTACT_DATABASE_URL is set but this binary was built without the \`postgres\` feature; falling back to the filesystem/in-memory store"` | WARN | `TARGET_BOOT` | Degraded (falls back), not a failure; no interpolation at all -- fully static host text. `#[cfg(not(feature = "postgres"))]`-gated; this is the branch a DEFAULT (no `--features postgres`) build actually compiles, so the process-level byte pin below drives THIS site when the postgres feature is absent. |
//! | `lib.rs:281` `"warning: cannot open RESTACT_DATA_DIR={dir}: {e}; using in-memory"` | WARN | `TARGET_BOOT` | Degraded fallback, not a failure; `{dir}` is the OPERATOR's own `RESTACT_DATA_DIR` env value, `{e}` is `FsStore::open`'s `io::Result` error (host/library text -- `fs::create_dir_all`'s own `io::Error`, never guest-influenced). Pin brief item 2's named "RESTACT_DATA_DIR unwritable dir" process-level byte pin. |
//! | `lib.rs:333-336` `"coordinator: cross-process advisory locks at {dir}/locks (process isolation over a filesystem store; ADR-0072)"` | INFO | `TARGET_BOOT` | Reports a SUCCESSFUL outcome (locks established) -- "everything else" (rule 2); `{dir}` is the operator's `RESTACT_DATA_DIR`. **Worker-reachable**: `select_fs_coordinator` (which this line lives inside) is called from BOTH `open_backends` (parent, `serve`, post-init) AND `build_worker_executor` (`lib.rs:2105`, called from `run_worker` -- the `RESTACT_WORKER` re-exec path, ALSO post-init since `run()` calls `telemetry::init` before branching to `run_worker` at `:923-924`). Since the writer is `.with_writer(std::io::stderr)` (unconditionally, matching every other converted site in this tree), this is NOT a worker-stdout violation -- but per pin brief item 7 ("no new pin is needed UNLESS a site is reachable from `run_worker`" -- this one is), a new pin IS added: `b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_stdout` below drives an actual worker spawn and asserts the parent's own stdout stays clean. |
//! | `lib.rs:340` `"fatal: cannot establish cross-process object-write locks: {e}"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; `{e}` is `FileLockCoordinator::open`'s own `io::Error`, host/library text. Same worker-reachability note as `:333` (same enclosing function), but this branch (lock ESTABLISHMENT FAILURE) is not driven live here -- fault-injecting a lock-acquisition failure needs a second concurrent holder or a permissions trick on an already-open lock file, the same "expensive to fault-inject" class review B6-c34.md/B6-c5.md both name for their own undriven sites; pinned structurally only. |
//! | `lib.rs:341-349` (the long `RESTACT_ISOLATION=process ...` explanation, a SECOND `eprintln!` call immediately after `:340`) | ERROR | `TARGET_BOOT` | Same call site/failure as `:340` (the "fatal line, then refuse" precedent `review-B6-c34.md`'s m-1 names for `secrets.rs`) but a DISTINCT `eprintln!` call -> a DISTINCT `tracing::error!` event (rule 1 is per-literal, and c34's own `management.rs`/`:663`-style precedent never merges two separate `eprintln!` calls into one event). No interpolation; fully static host text (mentions `$policy`/`RESTACT_ISOLATION` by name, never a caller/guest value). |
//! | `lib.rs:951-956` `"fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 (ADR-0085) -- without it every create would be judged \"ungoverned\" and, since verbs can never write $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset RESTACT_GOVERNED_CREATION"` | ERROR | `TARGET_BOOT` | `fatal:` + `exit(1)`; fully static (no interpolation at all -- the format string has no `{}`). Reachable ONLY from `serve` (parent-only, post-init, per its own doc comment: "never on the `RESTACT_WORKER` re-exec path"). This is the ERROR-level line this pin file drives for the filter-pair test (pin item 4): cheap, deterministic, needs no postgres feature. |
//! | `lib.rs:1054-1057` `"warning: RESTACT_ISOLATION=process needs RESTACT_DATA_DIR or RESTACT_DATABASE_URL; using in-process"` | WARN | `TARGET_BOOT` | Degraded fallback (falls back to in-process execution), not a failure; fully static. |
//! | `lib.rs:1110-1114` `"auth: WARNING -- RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the host is reachable solely via the proxy that sets/strips that header."` | WARN | `TARGET_BOOT` | `auth: WARNING` per the Levels ruling; fully static; an auth/OIDC CONFIGURATION warning evaluated once at boot (the "auth/OIDC configuration warnings" bucket the Targets ruling names for `restact.boot`), distinct from the PER-REQUEST `:2322` site below. Pin brief item 2's named "trusted-header-plus-OIDC" process-level byte pin -- driven below (a syntactically valid but never-fetched OIDC config, so no live JWKS network call is needed). |
//! | `lib.rs:1135-1138` `"warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit\|auto-create\|strict); using implicit"` | WARN | `TARGET_BOOT` | Degraded fallback (falls back to `implicit`), not a failure; `{raw}` is the operator's own `RESTACT_OBJECT_BINDING` env value. Pin brief item 2's named "object-binding warning" process-level byte pin. |
//! | `lib.rs:1419` `"{} store_unreachable err={e}"` (args: `telemetry::facade::LOG_READYZ`) | WARN | `LOG_READYZ` (existing facade constant, REUSED per the Targets ruling's own worked example -- `"restact.readyz"`; no existing pin anywhere names a level for it, so WARN is this ruling's own default) | Per-request (`GET /readyz`), reachable only after `build_router`/`serve` (post-init); `{e}` is `Store::ping`'s own error (host/library text -- `sqlx`/filesystem I/O, never guest-influenced). Not driven live here (needs the durable store to fail AFTER a successful boot, which is not cheap to fault-inject without a live postgres or a mid-life permissions trick on an already-open FS store); pinned structurally only. |
//! | `lib.rs:1985-1989` `"error: RESTACT_OIDC_JWKS_URL must be https:// (or http://localhost for dev/test) -- a plaintext JWKS fetch is MITM-able and would substitute the crypto trust root; OIDC verification stays OFF (got '{jwks_url}')"` | ERROR | `TARGET_BOOT` | `error:`-prefixed refusal (rule 2's general "error:" -> ERROR, even though this call site does not itself `exit` -- OIDC just stays off); an auth/OIDC configuration warning-class line (Targets ruling's bucket), evaluated once at boot inside `build_oidc_config` (called only from `serve`, post-init); `{jwks_url}` is the OPERATOR's own `RESTACT_OIDC_JWKS_URL` env value, never guest-influenced. |
//! | `lib.rs:1997-1999` `"error: RESTACT_OIDC_JWT_HEADER '{header}' is not a valid HTTP header name; OIDC verification stays OFF"` | ERROR | `TARGET_BOOT` | Same shape as `:1985`; `{header}` is the operator's `RESTACT_OIDC_JWT_HEADER` env value. |
//! | `lib.rs:2014-2016` `"warning: OIDC partially configured (need RESTACT_OIDC_ISSUER + RESTACT_OIDC_JWKS_URL + RESTACT_OIDC_AUDIENCE); OIDC verification stays OFF"` | WARN | `TARGET_BOOT` | Degraded fallback (`warning:`), not a failure; fully static. |
//! | `lib.rs:2072` `"shutdown signal received; draining in-flight requests"` | INFO | `TARGET_LIFECYCLE` (new) | A lifecycle notice per the Levels ruling; fully static; reachable only via `shutdown_signal()`, awaited by `axum::serve(...).with_graceful_shutdown(...)` inside `serve` (parent-only, post-init). Pin brief item 2's named "shutdown notice" process-level byte pin -- driven via a real `kill -TERM <pid>` below, never `pkill`. |
//! | `lib.rs:2322` `"auth: OIDC rejected token: {e}"` | WARN | `TARGET_AUTH` (new) | Per-request 401 (routine, handled, non-paging) rather than a host malfunction, so WARN rather than ERROR, matching the "warning:"-family semantics. Rule 8 trace for `{e}` (`auth::OidcError`'s `Display`, `oidc.rs:129-142`): `Malformed`/`MissingKid` never reach this line (the `is_benign_fallthrough` guard filters them out before this call). Of the remaining variants -- `UnknownKid`/`MissingSubject` are fixed strings; `UnsupportedKey(m)`/`Jwks(m)`/`Verify(m)`/`Time(m)` all wrap `jsonwebtoken` 11's OWN `Error` (or a fixed host string) -- and `jsonwebtoken::errors::Error`'s `Display` (`jsonwebtoken-11.0.0/src/errors.rs:122-149`) either prints a FIXED `{:?}` tag for every validation variant (`InvalidAudience`, `InvalidIssuer`, `ExpiredSignature`, ...), a CLAIM NAME (never a claim VALUE: `MissingRequiredClaim(c)`/`InvalidClaimFormat(c)`, where `c` is a fixed field name like `"aud"`, not the token's own `aud` value), or a library/codec error description (`Base64`/`Utf8`/`Json`/`Signing`/`Provider`) -- NONE of these echo the token's raw claims/`iss`/`aud`/`kid` bytes. So `{e}` is host/library text, never guest- or caller-supplied bytes, and this site does NOT ride `restact.guest.auth` -- it stays on the new host-only `TARGET_AUTH`. Not driven live here (constructing a real rejected-but-not-benign-fallthrough OIDC token needs a live JWKS fixture, out of this cluster's cheap-to-drive scope); pinned structurally only, plus the new `export_filter_rejects_a_restact_guest_auth_target_but_admits_its_cluster_6_host_sibling` probe in `spans_tests.rs` re-confirms the general `restact.guest.` exclusion for the counterfactual target this trace rules OUT. |
//!
//! ## Worker stdout (pin brief item 7)
//!
//! `run_worker`/`build_worker_executor` themselves contain NO `eprintln!`
//! call (confirmed: `rg -n 'eprintln!' lib.rs` shows no hit inside either
//! function's body, `lib.rs:2091-2201`). But `build_worker_executor` CALLS
//! `select_fs_coordinator` (`:2105`), whose body -- `:333`/`:340`/`:341` --
//! IS therefore reachable from the `RESTACT_WORKER` re-exec path, so this is
//! NOT the "confirm zero reachability, no new pin needed" case the brief's
//! Pin 7 describes for a cluster with no worker-reachable sites. The writer
//! is unconditionally `std::io::stderr` (matching every prior cluster), so
//! there is no PRODUCTION defect, but rule 6/7 demands the pin, not just the
//! claim -- `b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_
//! stdout` below drives a real worker spawn (one invocation under
//! `RESTACT_ISOLATION=process`) and asserts the parent's OWN stdout carries
//! none of this diagnostic's text, while stderr carries it TWICE (once at
//! parent boot via `open_backends`, once more per worker spawn via
//! `build_worker_executor` -- proving the worker path was genuinely
//! exercised, not merely that the parent's own boot-time emission was
//! captured).
//!
//! ## Drive-ability
//!
//! Six sites are driven end-to-end against the REAL binary: the RESTACT_DATA_DIR
//! unwritable-dir warning (`:281`), the object-binding warning (`:1135`), the
//! trusted-header-plus-OIDC auth WARNING (`:1110`), the
//! RESTACT_DATABASE_URL fatal-or-fallback pair (`:257`/`:264`, feature-gated),
//! the shutdown notice (`:2072`, via a real SIGTERM), and the
//! RESTACT_GOVERNED_CREATION fatal interlock (`:951`, reused as this file's
//! ERROR-level filter-pair fixture). The coordinator INFO line (`:333`) is
//! driven separately for the worker-stdout pin above. The other nine sites
//! (`:333`'s own byte-identical text is covered above, `:340`, `:341`,
//! `:1054`, `:1419`, `:1985`, `:1997`, `:2014`, `:2322`) are pinned
//! STRUCTURALLY only (message text + level/target/args via `SITE_TABLE`) --
//! each would need either a live postgres/JWKS fixture, a mid-life store
//! fault, or a concurrent-holder lock race, all out of this cluster's
//! cheap-to-drive scope (the same class of undriven site every prior
//! cluster's own pin file names).
//!
//! Review B6-c34.md's B-1/B-2/R2-B1 lessons are applied FROM THE START:
//! `SITE_TABLE` pins the WHOLE message literal (never a fragment shorter
//! than it -- `site_pin::locate_and_extract`'s R2-B1(a) edge assertion
//! already enforces this), every process-level byte pin uses FULL-LINE
//! equality (masking ONLY the two genuinely OS/environment-dependent digit
//! runs: the `(os error N)` code in the RESTACT_DATA_DIR pin, and NOTHING
//! else -- every other driven line is fully deterministic, including every
//! `{}`-interpolated value, so it needs no masking at all), and every
//! absence assertion (the filter-pair tests) carries a same-payload
//! presence control (a second host differing ONLY in `RESTACT_LOG`, review
//! B6-c5.md's m-1 pattern).
//!
//! Run with `cd host && umask 022 && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c6_lib_boot -- --test-threads=4` (no js-runner is required for
//! any test in this file -- none of these sites need a deployed verb except
//! the worker-stdout pin, which drives a trivial `text/javascript` action
//! through the SAME js-runner artifact every sibling cluster's own harness
//! uses).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "common/site_pin.rs"]
mod site_pin;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
    l.local_addr().expect("local_addr").port()
}

/// Every ADR-0100 knob this file exercises, explicitly unset on the
/// baseline `Command` so one test's env never leaks into another's
/// expectations by inheritance from the shell (same rationale as every
/// sibling suite's `strip_telemetry_env`).
fn strip_telemetry_env(cmd: &mut Command) {
    cmd.env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_SDK_DISABLED")
        .env_remove("RESTACT_LOG")
        .env_remove("RESTACT_LOG_FORMAT")
        .env_remove("RESTACT_ACCESS_LOG")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_GOVERNED_CREATION")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_OBJECT_BINDING")
        .env_remove("RESTACT_TRUSTED_IDENTITY_HEADER")
        .env_remove("RESTACT_OIDC_ISSUER")
        .env_remove("RESTACT_OIDC_JWKS_URL")
        .env_remove("RESTACT_OIDC_AUDIENCE")
        .env_remove("RESTACT_JWT_SECRET");
}

// ── Harness: spawn the real restact-host binary, capture its stderr/stdout ─

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// Start the real `restact-host` binary with a fresh data dir on its own
    /// ephemeral port, and wait for `/healthz` -- mirrors every sibling
    /// cluster's own `HostProc::start`. `extra_env` entries are applied
    /// AFTER the default `RESTACT_DATA_DIR`, so a caller can override it
    /// (e.g. to point at a pre-made unwritable directory).
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let stderr = child.stderr.take().expect("piped stderr");
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        std::thread::spawn(move || {
            let mut stderr = stderr;
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if ureq::get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if Instant::now() > deadline {
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restact-host did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, base, log, _data: data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Poll until the captured buffer stops growing, instead of guessing a
    /// fixed sleep (identical rationale to every sibling suite's `settle`).
    fn settle(&self) {
        let mut last = self.stderr_len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while stable < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            let now = self.stderr_len();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn the real binary, wait for it to EXIT (never binds a listener a
/// fatal boot refusal is checked against), and return `(exit_code, stderr)`
/// -- mirrors `adr0100_b6_c34_mgmt_invoke_egress_llm.rs`'s own
/// `run_to_exit`, including M-5's fix (join the reader thread rather than
/// sleeping a fixed 50ms, which can truncate the captured stderr under gate
/// load).
fn run_to_exit(extra_env: &[(&str, &str)], deadline: Duration) -> (Option<i32>, String) {
    let data = tempfile::tempdir().expect("tempdir");
    let bin = env!("CARGO_BIN_EXE_restact-host");
    let port = free_port();
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    strip_telemetry_env(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn restact-host");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stderr_pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    let end = Instant::now() + deadline;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
            panic!("restact-host did not exit within {deadline:?}; stderr so far:\n{so_far}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    reader.join().expect("reader thread panicked");
    let text = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
    (status.code(), text)
}

/// Mask ONLY the OS-dependent digit run inside `(os error N)` -- everything
/// else in the RESTACT_DATA_DIR-unwritable line (including the tempdir
/// PATH, which the test already knows exactly) stays byte-identical. A
/// blanket digit-mask would also strip digits from the tempdir path itself
/// (`tempfile` suffixes are alphanumeric), so this is deliberately
/// NARROWER than a whole-line digit mask -- "mask digits only" (pin brief
/// item 2) is satisfied without inventing a mismatch the test doesn't need.
fn mask_os_error_code(s: &str) -> String {
    const NEEDLE: &str = "(os error ";
    if let Some(i) = s.find(NEEDLE) {
        let after = &s[i + NEEDLE.len()..];
        if let Some(j) = after.find(')') {
            let mut out = String::new();
            out.push_str(&s[..i + NEEDLE.len()]);
            out.push('#');
            out.push_str(&after[j..]);
            return out;
        }
    }
    s.to_string()
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 -- byte-identical stderr, GREEN TODAY (today's plain `eprintln!`
// obviously prints this text; the implementer must keep it identical once
// converted to a `tracing` event). Pin brief item 2's five named process-
// level byte pins, plus the governed-creation fatal line reused for the
// filter-pair tests (Pin 3 below).
// ═════════════════════════════════════════════════════════════════════════

/// Pin brief item 2, site 1: "warning: cannot open RESTACT_DATA_DIR (an
/// unwritable dir)" (`lib.rs:281`).
#[test]
fn b6c6_data_dir_unwritable_warning_byte_pinned_os_error_masked() {
    let parent = tempfile::tempdir().expect("tempdir");
    let locked = parent.path().join("locked");
    std::fs::create_dir(&locked).expect("create locked dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 0 the locked dir");
    }
    let locked_str = locked.display().to_string();
    let host = HostProc::start(&[("RESTACT_DATA_DIR", locked_str.as_str())]);
    let stderr = host.stderr_text();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
            .expect("restore permissions so the tempdir guard can clean up");
    }

    let expected_prefix = format!("warning: cannot open RESTACT_DATA_DIR={locked_str}: ");
    let line = stderr.lines().find(|l| l.starts_with(&expected_prefix)).unwrap_or_else(|| {
        panic!("expected a line starting with {expected_prefix:?}; full stderr:\n{stderr}")
    });
    let masked = mask_os_error_code(line);
    let expected = format!("{expected_prefix}Permission denied (os error #); using in-memory");
    assert_eq!(
        masked, expected,
        "the RESTACT_DATA_DIR-unwritable warning must be byte-identical apart from the OS \
         error's own numeric code; raw line: {line:?}; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 2: "the object-binding warning (bad
/// RESTACT_OBJECT_BINDING)" (`lib.rs:1135`). Fully deterministic -- no
/// masking needed.
#[test]
fn b6c6_object_binding_bad_value_warning_byte_identical() {
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    let stderr = host.stderr_text();
    let expected = "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
                     implicit|auto-create|strict); using implicit";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 3: "the trusted-header-plus-OIDC `auth: WARNING`"
/// (`lib.rs:1110`) -- a syntactically valid but never-network-fetched OIDC
/// config (the JWKS is only fetched lazily, at first VERIFY, never at boot),
/// so this is cheap and deterministic, no live JWKS server needed. Fully
/// static text -- no masking needed.
#[test]
fn b6c6_trusted_header_plus_oidc_auth_warning_byte_identical() {
    let host = HostProc::start(&[
        ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Test-Subject"),
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
    ]);
    let stderr = host.stderr_text();
    let expected = "auth: WARNING \u{2014} RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE \
                     OIDC and wins; the unsigned trusted header overrides the verified OIDC \
                     token. Only safe if the host is reachable solely via the proxy that \
                     sets/strips that header.";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 4: "fatal: cannot connect to RESTACT_DATABASE_URL
/// (a bogus URL; this is a no-Postgres box, so an unreachable URL is fine,
/// but check that the build has the postgres feature or skip with a named
/// reason)" -- `#[cfg(feature = "postgres")]` gates test COMPILATION (not a
/// runtime skip) to the SAME feature `open_backends`'s own postgres branch
/// (`lib.rs:236`) is gated on, so exactly one of this test and its
/// `#[cfg(not(feature = "postgres"))]` sibling below compiles and runs for
/// any given `cargo test` invocation -- a named reason, not a silent skip.
/// `127.0.0.1:1` is loopback with nothing listening, so the OS refuses the
/// TCP connect immediately (no live postgres needed, no hang).
#[cfg(feature = "postgres")]
#[test]
fn b6c6_database_url_bogus_fatal_with_postgres_feature() {
    let (code, stderr) = run_to_exit(
        &[("RESTACT_DATABASE_URL", "postgres://baduser:badpass@127.0.0.1:1/nosuchdb")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "a bad RESTACT_DATABASE_URL must be a fatal boot refusal; stderr:\n{stderr}");
    let expected_prefix = "fatal: cannot connect to RESTACT_DATABASE_URL: ";
    assert!(
        stderr.lines().any(|l| l.starts_with(expected_prefix) && l.len() > expected_prefix.len()),
        "expected a line starting with {expected_prefix:?} (the connection error's own text is \
         sqlx/OS-dependent and is not pinned further); full stderr:\n{stderr}"
    );
}

/// The `#[cfg(not(feature = "postgres"))]` sibling of the test above --
/// exactly ONE of these two compiles for any given `cargo test` invocation.
/// Without the `postgres` feature, `open_backends`'s postgres branch does
/// not exist at all (`#[cfg(feature = "postgres")] if let Some(url) = ...`),
/// so `lib.rs:264`'s fallback warning fires instead, and the host still
/// boots successfully (never fatal) on the filesystem/in-memory store.
#[cfg(not(feature = "postgres"))]
#[test]
fn b6c6_database_url_set_without_postgres_feature_warning_byte_identical() {
    let host = HostProc::start(&[("RESTACT_DATABASE_URL", "postgres://baduser:badpass@127.0.0.1:1/nosuchdb")]);
    let stderr = host.stderr_text();
    let expected = "warning: RESTACT_DATABASE_URL is set but this binary was built without the \
                     `postgres` feature; falling back to the filesystem/in-memory store";
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

/// Pin brief item 2, site 5: "the shutdown notice (send SIGTERM to the
/// host's PID; never pkill)" (`lib.rs:2072`) -- `kill -TERM <pid>`, the
/// house idiom (CLAUDE.md "Key constraints" #3): kill by PID, never by
/// binary-path pattern.
#[test]
fn b6c6_shutdown_signal_notice_byte_identical_on_real_sigterm() {
    let host = HostProc::start(&[]);
    let pid = host.pid();
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .expect("run `kill -TERM <pid>`");
    assert!(status.success(), "`kill -TERM {pid}` itself must succeed");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = host.stderr_text();
        if stderr.lines().any(|l| l == "shutdown signal received; draining in-flight requests") {
            break;
        }
        if Instant::now() > deadline {
            panic!(
                "expected the byte-identical shutdown line within 10s after SIGTERM; stderr so \
                 far:\n{stderr}"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The ERROR-level fixture this file's filter-pair tests (Pin 3 below)
/// reuse: `lib.rs:951`'s `RESTACT_GOVERNED_CREATION=1` interlock. Cheap,
/// deterministic, needs no postgres feature, and is fully static text (no
/// masking needed).
fn governed_creation_fatal_line() -> &'static str {
    "fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 (ADR-0085) \u{2014} \
     without it every create would be judged \"ungoverned\" and, since verbs can never write \
     $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset \
     RESTACT_GOVERNED_CREATION"
}

#[test]
fn b6c6_governed_creation_fatal_byte_identical_and_exits_nonzero() {
    let (code, stderr) = run_to_exit(&[("RESTACT_GOVERNED_CREATION", "1")], Duration::from_secs(30));
    assert_eq!(code, Some(1), "the interlock must be a fatal boot refusal; stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == governed_creation_fatal_line()),
        "expected the byte-identical fatal line; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin brief item 7 / rule 6 (worker stdout is sacred): `lib.rs:333`'s
// coordinator INFO line is reachable from BOTH the parent (`open_backends`)
// and the `RESTACT_WORKER` re-exec path (`build_worker_executor`, called
// from `run_worker`) -- see this file's header "Worker stdout" section.
// ═════════════════════════════════════════════════════════════════════════

struct PipedHostProc {
    child: Child,
    base: String,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl PipedHostProc {
    fn start(extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", format!("127.0.0.1:{port}"))
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        for (mut pipe, buf) in [
            (Box::new(stdout) as Box<dyn Read + Send>, stdout_buf.clone()),
            (Box::new(stderr) as Box<dyn Read + Send>, stderr_buf.clone()),
        ] {
            std::thread::spawn(move || {
                let mut b = [0u8; 8192];
                loop {
                    match pipe.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.lock().expect("log mutex").extend_from_slice(&b[..n]),
                    }
                }
            });
        }
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if ureq::get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if Instant::now() > deadline {
                let so_far = String::from_utf8_lossy(&stderr_buf.lock().expect("log mutex")).into_owned();
                panic!("restact-host did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, base, stdout_buf, stderr_buf, _data: data }
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout_buf.lock().expect("log mutex")).into_owned()
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buf.lock().expect("log mutex")).into_owned()
    }

    fn settle(&self) {
        let mut last = self.stderr_buf.lock().expect("log mutex").len();
        let mut stable = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while stable < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(40));
            let now = self.stderr_buf.lock().expect("log mutex").len();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
    }

    fn deploy_js(&self, route: &str, kind: &str, src: &str) -> u16 {
        let url = format!("{}/v1/modules", self.base);
        let req = ureq::post(&url)
            .set("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript");
        status_of(req.send_string(src))
    }

    fn post_route_body(&self, route: &str, body: &str) -> (u16, String) {
        let url = format!("{}/v1/{route}", self.base);
        match ureq::post(&url).send_string(body) {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.into_string().unwrap_or_default();
                (status, text)
            }
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
            Err(e) => panic!("request failed to even get a status: {e}"),
        }
    }
}

fn status_of(r: Result<ureq::Response, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status(),
        Err(ureq::Error::Status(code, _)) => code,
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

impl Drop for PipedHostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Drives ONE real worker spawn (`RESTACT_ISOLATION=process` + a real
/// `RESTACT_DATA_DIR`, so `wants_cross_process_locks` is true for BOTH the
/// parent's own boot -- which fires `:333` immediately in `open_backends`
/// -- and the worker `build_worker_executor` spawns per invocation) and
/// asserts (a) the parent's OWN stdout never carries the diagnostic text
/// (rule 6), and (b) stderr carries it exactly TWICE -- once from the
/// parent's boot, once more from the ONE worker spawn this test's single
/// invocation triggers -- which is live proof the worker path was actually
/// exercised, not merely that the parent's own boot-time emission was
/// captured.
#[test]
fn b6c6_coordinator_locks_worker_reachable_never_leaks_to_parent_stdout() {
    let runner_path = {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let default =
            manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
            let pb = PathBuf::from(p);
            if pb.exists() {
                Some(pb)
            } else {
                None
            }
        } else if default.exists() {
            Some(default)
        } else {
            None
        }
    };
    let Some(runner) = runner_path else {
        let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is missing -- \
                    set RESTACT_JS_RUNNER_WASM or run `scripts/build-js-runner.sh` before this \
                    test.";
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but {msg}");
        }
        eprintln!("SKIP: {msg}");
        return;
    };

    let host = PipedHostProc::start(&[
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_JS_RUNNER_WASM", runner.to_str().expect("utf8 path")),
    ]);
    assert_eq!(
        host.deploy_js("c6worker:go", "action", r#"function invoke(i){ return "ok"; }"#),
        201,
        "deploy of the trivial fixture verb should succeed"
    );
    let (status, body) = host.post_route_body("c6worker:go", "");
    assert_eq!(status, 200, "the invocation (which spawns an isolation worker) should succeed");
    assert_eq!(body, "ok", "the invocation's response must be intact, not corrupted");
    host.settle();

    let stdout = host.stdout_text();
    assert!(
        !stdout.contains("coordinator: cross-process advisory locks"),
        "worker stdout is sacred (rule 6): the coordinator diagnostic must NEVER reach the \
         parent's own stdout, whether emitted by the parent or by a worker; captured \
         stdout:\n{stdout:?}"
    );

    let stderr = host.stderr_text();
    let occurrences = stderr.matches("coordinator: cross-process advisory locks at").count();
    assert_eq!(
        occurrences, 2,
        "expected exactly two occurrences -- one from the parent's own boot (open_backends), \
         one more from the ONE worker this test's single invocation spawns \
         (build_worker_executor) -- proving the worker path was genuinely exercised; got \
         {occurrences}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 -- RESTACT_LOG_FORMAT=json: each driven line's level, target, and
// `message` equal the text-mode line (pin brief item 3). One representative
// line per level this cluster mints (WARN/ERROR/INFO) plus both new
// targets (TARGET_BOOT, TARGET_LIFECYCLE) -- TARGET_AUTH's own site
// (`:2322`) is not driven live (see the header table), so it is not
// JSON-pinned here either, only structurally via SITE_TABLE.
// ═════════════════════════════════════════════════════════════════════════

fn assert_json_line(stderr: &str, expected_message: &str, expected_target: &str, expected_level: &str) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry: off") || line.starts_with("warning: could not bootstrap demo") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("message").and_then(|m| m.as_str()) == Some(expected_message) {
            found = Some(v);
            break;
        }
    }
    let v = found.unwrap_or_else(|| {
        panic!("RESTACT_LOG_FORMAT=json: no JSON line had message == {expected_message:?}; full stderr:\n{stderr}")
    });
    assert_eq!(v["target"], expected_target, "wrong target for {expected_message:?}: {v}");
    assert_eq!(v["level"], expected_level, "wrong level for {expected_message:?}: {v}");
}

#[test]
fn b6c6_json_format_object_binding_warning_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus"), ("RESTACT_LOG_FORMAT", "json")]);
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
         implicit|auto-create|strict); using implicit",
        "restact.boot",
        "WARN",
    );
}

#[test]
fn b6c6_json_format_trusted_header_oidc_warning_is_a_warn_event_on_restact_boot() {
    let host = HostProc::start(&[
        ("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Test-Subject"),
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
        ("RESTACT_LOG_FORMAT", "json"),
    ]);
    let stderr = host.stderr_text();
    assert_json_line(
        &stderr,
        "auth: WARNING \u{2014} RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and \
         wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the \
         host is reachable solely via the proxy that sets/strips that header.",
        "restact.boot",
        "WARN",
    );
}

#[test]
fn b6c6_json_format_governed_creation_fatal_is_an_error_event_on_restact_boot() {
    let (code, stderr) = run_to_exit(
        &[("RESTACT_GOVERNED_CREATION", "1"), ("RESTACT_LOG_FORMAT", "json")],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line(&stderr, governed_creation_fatal_line(), "restact.boot", "ERROR");
}

#[test]
fn b6c6_json_format_shutdown_notice_is_an_info_event_on_restact_lifecycle() {
    let host = HostProc::start(&[("RESTACT_LOG_FORMAT", "json")]);
    let pid = host.pid();
    let status = Command::new("kill").arg("-TERM").arg(pid.to_string()).status().expect("kill -TERM");
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = host.stderr_text();
        if stderr.lines().any(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
                == Some("shutdown signal received; draining in-flight requests".to_string())
        }) {
            assert_json_line(
                &stderr,
                "shutdown signal received; draining in-flight requests",
                "restact.lifecycle",
                "INFO",
            );
            return;
        }
        if Instant::now() > deadline {
            panic!("expected the shutdown JSON line within 10s after SIGTERM; stderr so far:\n{stderr}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 -- filter: RESTACT_LOG=error hides a WARN boot line but not a
// `fatal:` ERROR line (pin brief item 4, first half); a `restact.boot=off`
// spelling hides the boot warnings (second half). Every absence assertion
// carries a SAME-PAYLOAD presence control -- a second host differing from
// the first ONLY in RESTACT_LOG (review B6-c5.md's m-1 pattern) -- so a
// mutation that stops the line being emitted for an unrelated reason (the
// env knob never read, the warning branch never taken) cannot leave the
// absence assertion vacuously green.
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c6_restact_log_error_hides_the_warn_object_binding_line_but_not_the_governed_creation_fatal() {
    // Half 1: RESTACT_LOG=error hides the WARN object-binding line.
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus"), ("RESTACT_LOG", "error")]);
    let stderr = host.stderr_text();
    assert!(
        !stderr.lines().any(|l| l.starts_with("warning: RESTACT_OBJECT_BINDING='bogus'")),
        "RESTACT_LOG=error must hide the WARN-level object-binding line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
    // Presence control: a second host, differing ONLY in RESTACT_LOG (unset), must print the
    // byte-identical line -- proving the absence above is the filter's doing.
    let host2 = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    let stderr2 = host2.stderr_text();
    assert!(
        stderr2.lines().any(|l| {
            l == "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
                  implicit|auto-create|strict); using implicit"
        }),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the byte-identical object-binding warning MUST print; full stderr:\n{stderr2}"
    );

    // Half 2: RESTACT_LOG=error must NOT hide a `fatal:` ERROR-level line -- this is a presence
    // assertion, so it needs no separate control (there is no vacuous-pass risk in asserting a
    // line IS present).
    let (code, stderr3) =
        run_to_exit(&[("RESTACT_GOVERNED_CREATION", "1"), ("RESTACT_LOG", "error")], Duration::from_secs(30));
    assert_eq!(code, Some(1), "stderr:\n{stderr3}");
    assert!(
        stderr3.lines().any(|l| l == governed_creation_fatal_line()),
        "RESTACT_LOG=error must NOT hide an ERROR-level fatal line; full stderr:\n{stderr3}"
    );
}

#[test]
fn b6c6_restact_boot_off_hides_the_boot_warnings() {
    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus"), ("RESTACT_LOG", "restact.boot=off")]);
    let stderr = host.stderr_text();
    assert!(
        !stderr.lines().any(|l| l.starts_with("warning: RESTACT_OBJECT_BINDING='bogus'")),
        "RESTACT_LOG=restact.boot=off must hide the object-binding warning; full stderr:\n{stderr}"
    );
    let host2 = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    let stderr2 = host2.stderr_text();
    assert!(
        stderr2.lines().any(|l| {
            l == "warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected \
                  implicit|auto-create|strict); using implicit"
        }),
        "presence control: with RESTACT_LOG unset (the ONLY difference from the host above), \
         the byte-identical object-binding warning MUST print; full stderr:\n{stderr2}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9 (brief-B6-conversion.md): EVERY converted site's level, target and
// args, via the shared `site_pin` helper. RED today -- every fragment below
// still lives inside a plain `eprintln!(...)` call, not a
// `tracing::<level>!(target: ..., ...)` one, so `locate_and_extract` cannot
// find an enclosing `tracing::` call at all.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "fatal: cannot connect to RESTACT_DATABASE_URL: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "warning: RESTACT_DATABASE_URL is set but this binary was built without the `postgres` feature; falling back to the filesystem/in-memory store",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "warning: cannot open RESTACT_DATA_DIR={dir}: {e}; using in-memory",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "coordinator: cross-process advisory locks at {dir}/locks (process isolation over a filesystem store; ADR-0072)",
        level: "info",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "fatal: cannot establish cross-process object-write locks: {e}",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "       RESTACT_ISOLATION=process runs each verb in a separate process, so object-write atomicity — including the advertised `atomic-conditional` / `object-cas` guarantees and the integrity of `$policy`, which degrades OPEN when its state file is torn — depends on these locks. Refusing to start rather than corrupt object state; unset RESTACT_ISOLATION, or use RESTACT_DATABASE_URL, to run without them.",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 (ADR-0085) — without it every create would be judged \"ungoverned\" and, since verbs can never write $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset RESTACT_GOVERNED_CREATION",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "warning: RESTACT_ISOLATION=process needs RESTACT_DATA_DIR or RESTACT_DATABASE_URL; using in-process",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "auth: WARNING — RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the host is reachable solely via the proxy that sets/strips that header.",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|auto-create|strict); using implicit",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        // Reuses the pre-existing `LOG_READYZ` facade constant (Targets
        // ruling's own worked example) -- both AS the target AND still
        // interpolated positionally inside the message (rule 1: byte
        // identity), so the trailing arg stays.
        fragment: "{} store_unreachable err={e}",
        level: "warn",
        target: "LOG_READYZ",
        args: "telemetry::facade::LOG_READYZ",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "error: RESTACT_OIDC_JWKS_URL must be https:// (or http://localhost for dev/test) — a plaintext JWKS fetch is MITM-able and would substitute the crypto trust root; OIDC verification stays OFF (got '{jwks_url}')",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "error: RESTACT_OIDC_JWT_HEADER '{header}' is not a valid HTTP header name; OIDC verification stays OFF",
        level: "error",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "warning: OIDC partially configured (need RESTACT_OIDC_ISSUER + RESTACT_OIDC_JWKS_URL + RESTACT_OIDC_AUDIENCE); OIDC verification stays OFF",
        level: "warn",
        target: "TARGET_BOOT",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "shutdown signal received; draining in-flight requests",
        level: "info",
        target: "TARGET_LIFECYCLE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/lib.rs",
        fragment: "auth: OIDC rejected token: {e}",
        level: "warn",
        target: "TARGET_AUTH",
        args: "",
    },
];

#[test]
fn b6c6_every_site_has_pinned_level_target_and_args() {
    assert_eq!(
        SITE_TABLE.len(),
        16,
        "the pin file's own header table names 16 converted sites for cluster 6 (19 raw \
         `eprintln!` occurrences minus the P allowlist line minus the two pre-init-reachable \
         register_route findings)"
    );
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9: every converted site's level, target and args must match -- \
         mismatches:\n{failures:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Facade constants -- a source-text check, no compile dependency. RED until
// `facade.rs` mints all three. `LOG_READYZ` already exists (pre-dates B.6)
// and is not re-asserted here.
// ═════════════════════════════════════════════════════════════════════════

#[test]
fn b6c6_facade_mints_the_new_target_constants() {
    let facade =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/telemetry/facade.rs"))
            .expect("read src/telemetry/facade.rs");
    let expected = [
        ("TARGET_BOOT", "restact.boot"),
        ("TARGET_LIFECYCLE", "restact.lifecycle"),
        ("TARGET_AUTH", "restact.auth"),
    ];
    let mut missing = Vec::new();
    for (name, value) in expected {
        let needle = format!("pub(crate) const {name}: &str = \"{value}\";");
        if !facade.contains(&needle) {
            missing.push(needle);
        }
    }
    assert!(
        missing.is_empty(),
        "ADR-0100 B.6 cluster 6: src/telemetry/facade.rs must mint every one of these \
         `pub(crate) const` target definitions (SITE_TABLE above resolves target names against \
         exactly this file); missing:\n{missing:#?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Structural: the eprintln! allowlist. See this file's header
// "PRE-INIT-REACHABLE FINDINGS" section for why this expects THREE
// surviving lines (the P allowlist plus the two pre-init-reachable
// `register_route` sites), not the brief's literal "only the one
// allowlisted P line" -- excludes `#[cfg(test)] mod tests { ... }` blocks
// and comment-only lines merely mentioning the word `eprintln!`, same
// recognition rule every sibling cluster's own structural pin uses.
// ═════════════════════════════════════════════════════════════════════════

fn count_production_eprintln(rel: &str) -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
    let lines: Vec<&str> = text.lines().collect();
    let mut in_test_mod = false;
    let mut offenders = Vec::new();
    for (lineno, line) in lines.iter().enumerate() {
        if in_test_mod {
            if line.starts_with('}') {
                in_test_mod = false;
            }
            continue;
        }
        let next_is_inline_mod = lines
            .get(lineno + 1)
            .is_some_and(|n| n.starts_with("mod ") && n.trim_end().ends_with('{'));
        if *line == "#[cfg(test)]" && next_is_inline_mod {
            in_test_mod = true;
            continue;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        if line.contains("eprintln!") {
            offenders.push(format!("{rel}:{}: {}", lineno + 1, line.trim()));
        }
    }
    offenders
}

#[test]
fn b6c6_eprintln_allowlist_is_exactly_p_and_register_route() {
    let offenders = count_production_eprintln("src/lib.rs");
    let allowlisted_substrings = [
        "fatal: telemetry initialization failed: {e}",
        "restact: register_route ignored — invalid HTTP method {method:?}",
        "restact: register_route ignored — unsupported method {parsed}",
    ];
    let unexpected: Vec<&String> = offenders
        .iter()
        .filter(|line| !allowlisted_substrings.iter().any(|a| line.contains(a)))
        .collect();
    assert!(
        unexpected.is_empty(),
        "ADR-0100 B.6 cluster 6: every `eprintln!` in src/lib.rs production code EXCEPT the P \
         allowlist line (`:917`, `run`'s own pre-subscriber telemetry-init failure) and the two \
         pre-init-reachable `register_route` findings (`:612`/`:620` -- see this file's header \
         table; a finding for the orchestrator to rule on, NOT pinned as converted) must convert \
         to a `tracing` event (conversion rule 7); unexpected remaining eprintln! \
         sites:\n{unexpected:#?}"
    );
    assert_eq!(
        offenders.len(),
        3,
        "expected EXACTLY three surviving `eprintln!` lines (P + the two register_route \
         findings) once this cluster's other 16 sites are converted; found {}:\n{offenders:#?}",
        offenders.len()
    );
}
