//! ADR-0100 B.6 cluster 2 (`host/src/store.rs`'s `FsStore` + `host/src/pg/`)
//! — the `eprintln!` → `tracing` conversion pins, per
//! the conversion brief's
//! "Per-cluster pins" and "Conversion rules". Harness copied and adapted from
//! `adr0100_b6_c1_registrations_events.rs` (each `tests/*.rs` file compiles as
//! its own binary crate, so copying is the established convention rather than
//! sharing one).
//!
//! ## Site inventory (grep at cluster-2 dispatch HEAD, `48bc3d7` after cluster
//! 1 landed; line numbers may drift but the message text is what's pinned)
//!
//! `store.rs` (the `FsStore`/fs backend — 4 tracing sites, pinned in the site
//! table; the first bullet is `lib.rs`'s fatal server-open refusal, driven for
//! real, process-level, exactly like cluster 1):
//! - A damaged `objects.log` is no longer a warn-and-start-empty site. A
//!   server-role `FsStore::open` refuses (the index read returns an
//!   error naming the file), and `lib.rs`'s `fatal_cannot_open_data_dir`
//!   reports it as an ERROR on `restact.boot` (`"fatal: cannot open
//!   RESTACT_DATA_DIR={dir}: refusing to open the store: …"`) and exits 1.
//!   The process-level pins below drive that for a corrupt file and an
//!   unreadable one.
//! - A worker's load of the index (`Store::prepare_index`) tolerates the damage: `"warning:
//!   {e}; this worker starts with an empty object hint and refuses requests
//!   that need the index"` — WARN on `restact.store`, pinned in the site table.
//! - A worker that reads the index at its first use, unprepared: `"warning: a worker read the object index at
//!   its first use, …"` — WARN, pinned in the site table.
//! - `recount_owner_objects`'s unreadable-state-file branch: `"warning: state
//!   file {} is unreadable and is not counted"` — WARN, pinned in the site
//!   table.
//! - `FsStore::open`'s pre-stamp-adoption notice: `"restact: adopting
//!   pre-stamp state store at {} (writing format.json)"` — INFO (not a
//!   failure, not lost work — a one-time migration notice for an existing
//!   store that predates the format stamp).
//!
//! Target for every `store.rs` site: `restact.store` — the brief's OWN
//! example for this file (conversion rule 3: "one target per file cluster
//! otherwise (`restact.store`, `restact.mgmt`, …)").
//!
//! `pg/` (the optional `postgres`-feature backend, ADR-0050 — 33 production
//! sites across `coordinator.rs` (3), `events.rs` (12), `shared.rs` (13) and
//! `mod.rs` (5)): **there is no PostgreSQL on this box**, and the upstream
//! postgres test scripts must never be run here (they kill port 8080, which
//! k3d owns on this host) — so every `pg/` site is pinned STRUCTURALLY (its
//! format-string text, read straight out of the source file, must survive
//! the conversion verbatim; conversion rule 1) rather than process-driven.
//! **The hosted `postgres backend — active-active (ADR-0050)` CI job**
//! (`.github/workflows/ci.yml`, `unit tests (--features postgres)`) is what
//! actually exercises these sites end-to-end once converted; this file's
//! `pg/` pins are the RED-when-changed guard for a byte the implementer must
//! not drop, not a claim that this file itself drives a database.
//!
//! **Level determination for `pg/` (stated once, applied per-site in the big
//! table below):** an explicit `"warning:"`-opening text is WARN per rule 2's
//! own literal instruction. A site with NO `"warning:"` opening (several use
//! the pre-existing `LOG_PG_*`/`LOG_PG` facade-constant TEXT PREFIX
//! convention instead, e.g. `format!("{} notify_failed err={{e}}",
//! LOG_PG_REGISTRATIONS)`) is judged by MEANING: a background/best-effort
//! degradation that self-heals (a retry loop, a NOTIFY/replay/read that is
//! allowed to be lossy because a later reconcile or fail-open/fail-closed
//! default covers it) is WARN; an idempotency-ledger write
//! (claim/commit/release) that fails is ERROR — unlike the NOTIFY/prune/quota
//! sites, a failed idempotency write leaves the SPECIFIC caller-visible
//! request in a genuinely broken state (a fail-closed 409 that never clears,
//! or a claim never released), not a background tick silently skipped.
//!
//! Run with `cd host && RESTACT_REQUIRE_JS=1 cargo test --test
//! adr0100_b6_c2_store_pg -- --test-threads=4` (each test spawns its own host
//! on its own ephemeral port). `cargo check -p restactd --features
//! postgres --all-targets` must also succeed — this file imports no `sqlx`/pg
//! type, so it compiles identically with or without the feature.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::site_pin;

use crate::private_tempdir;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default = manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if default.exists() {
        Some(default)
    } else {
        None
    }
}

macro_rules! require_js_runner {
    () => {
        match js_runner_path() {
            Some(p) => p,
            None => {
                let msg = "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm is \
                     missing — set RESTACT_JS_RUNNER_WASM or run \
                     `scripts/build-js-runner.sh` before this test.";
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but {msg}");
                }
                eprintln!("SKIP: {msg}");
                return;
            }
        }
    };
}

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

/// Same as cluster 1's, PLUS `RESTACT_DATABASE_URL`: this cluster's `store.rs`
/// pins require the FS backend, and the hosted `postgres backend` CI job runs
/// `cargo test --features postgres` for the WHOLE workspace, so an ambient
/// `RESTACT_DATABASE_URL` in that job's own environment must never leak into
/// this file's spawned host — `lib.rs`'s backend selection takes the pg
/// branch and returns BEFORE ever looking at `RESTACT_DATA_DIR` when that var
/// is set, which would silently defeat every FS-backend pin below.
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
        .env_remove("RESTACT_ACCESS_LOG_INVOCATIONS")
        .env_remove("RESTACT_GOVERNED_CREATION")
        .env_remove("RESTACT_POLICY_INHERITANCE")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_QUOTA_CALLS")
        .env_remove("RESTACT_QUOTA_FUEL")
        .env_remove("RESTACT_SCHEDULE_MIN_INTERVAL_SECS")
        .env_remove("RESTACT_SUB_MIN_GAP_MS")
        .env_remove("RESTACT_DURABLE_EVENTS")
        .env_remove("RESTACT_DATABASE_URL");
}

struct HostProc {
    child: KillOnDrop,
    log: Arc<Mutex<Vec<u8>>>,
    #[allow(dead_code)]
    data: tempfile::TempDir,
}

impl HostProc {
    /// Spawn against a CALLER-PREPARED data dir — the store.rs pins below
    /// pre-populate `store/objects.log`/`store/format.json` before boot, since
    /// the index read and the pre-stamp-adoption check both run inside
    /// `FsStore::open`, which happens at process startup (`lib.rs`'s
    /// `data_dir` branch), not lazily.
    fn start_with_data(data: tempfile::TempDir, runner: &PathBuf, extra_env: &[(&str, &str)]) -> Self {
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env("RESTACT_JS_RUNNER_WASM", runner)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        strip_telemetry_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_log = Arc::new(Mutex::new(Vec::new()));
        let stdout_log2 = stdout_log.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stdout_log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
                }
            }
        });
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
        // I-4: read the OS-chosen port off the boot line instead of
        // reserve-and-dropping one before spawn.
        let port = wait_for_bound_port(&mut child, &stdout_log, &log, Duration::from_secs(30));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if ureq::get(&format!("{base}/healthz")).call().is_ok() {
                break;
            }
            if Instant::now() > deadline {
                // Kill and reap this child by its own pid before panicking, so a boot that
                // never turns healthy leaves no orphan behind (restact#544).
                let _ = child.kill();
                let _ = child.wait();
                let so_far = String::from_utf8_lossy(&log.lock().expect("log mutex")).into_owned();
                panic!("restactd did not become healthy in time; stderr so far:\n{so_far}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        warm.warmed(&String::from_utf8_lossy(&stdout_log.lock().expect("log mutex")));
        Self { child, log, data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

    /// Poll until `pred` matches the current stderr text, or `deadline`
    /// elapses.
    fn wait_for(&self, deadline: Duration, mut pred: impl FnMut(&str) -> bool) -> String {
        let end = Instant::now() + deadline;
        loop {
            let text = self.stderr_text();
            if pred(&text) {
                return text;
            }
            if Instant::now() > end {
                return text;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until stderr has stopped growing for a short stable window — used
    /// by the negative (absence) filter assertions, since a boot-time line's
    /// non-appearance can only be confirmed once boot has fully settled.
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

fn is_root() -> bool {
    std::env::var("USER").as_deref() == Ok("root")
}

/// A valid, current-format `format.json` stamp — pre-writing this before boot
/// skips `FsStore::open`'s pre-stamp-adoption branch entirely, isolating the
/// corrupt/unreadable-`objects.log` pins from the adoption-notice pin.
fn write_valid_format_stamp(dir: &std::path::Path) {
    let root = dir.join("store");
    std::fs::create_dir_all(&root).expect("mkdir store");
    std::fs::write(
        root.join("format.json"),
        serde_json::json!({ "format": "restact-fsstore/3", "createdAt": 0 }).to_string(),
    )
    .expect("write format.json");
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 1 — byte-identical stderr, GREEN TODAY (the conversion's regression
// gate: today's plain `eprintln!` obviously prints this text; the implementer
// must keep it identical once converted to a `tracing` event).
// ═════════════════════════════════════════════════════════════════════════

/// Run `restactd` against a prepared data dir that is expected to refuse
/// to start. Returns the exit code, stdout and stderr. `RESTACT_BIND` is a
/// literal `:0` that is never bound on this pre-bind refusal path.
fn run_to_exit(data: &std::path::Path, runner: &PathBuf, extra_env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let bin = env!("CARGO_BIN_EXE_restactd");
    let mut cmd = Command::new(bin);
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env("RESTACT_JS_RUNNER_WASM", runner)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    strip_telemetry_env(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let _first_compile = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });
    let end = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            let so_far = String::from_utf8_lossy(&err.join().expect("stderr reader")).into_owned();
            panic!("restactd did not exit within 30s on a damaged objects.log; stderr:\n{so_far}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let out = String::from_utf8_lossy(&out.join().expect("stdout reader")).into_owned();
    let err = String::from_utf8_lossy(&err.join().expect("stderr reader")).into_owned();
    (status.code(), out, err)
}

/// Seed a corrupt `objects.log`; returns the data dir and the file's path.
fn seed_corrupt_index() -> (tempfile::TempDir, PathBuf) {
    let data = private_tempdir::private_tempdir();
    write_valid_format_stamp(data.path());
    let objects_path = data.path().join("store").join("objects.log");
    std::fs::write(&objects_path, b"not json").expect("write corrupt objects.log");
    (data, objects_path)
}

/// Seed a valid `objects.log` and chmod it unreadable. The caller restores
/// the mode so the TempDir's Drop can remove the file.
fn seed_unreadable_index() -> (tempfile::TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let data = private_tempdir::private_tempdir();
    write_valid_format_stamp(data.path());
    let objects_path = data.path().join("store").join("objects.log");
    std::fs::write(&objects_path, crate::seed_log::object_log::<&str>(&[])).expect("write objects.log");
    std::fs::set_permissions(&objects_path, std::fs::Permissions::from_mode(0o000))
        .expect("chmod objects.log unreadable");
    (data, objects_path)
}

fn restore_index_mode(objects_path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(objects_path, std::fs::Permissions::from_mode(0o644));
}

const REFUSAL_REMEDY: &str =
    "Restore objects.log from a snapshot or repair it (see docs/operate/storage.md), then start the host again";

/// A server-role open on a corrupt `objects.log` is a fatal boot refusal
/// (`lib.rs`'s `fatal_cannot_open_data_dir`): exit 1, no boot line, an ERROR
/// line naming the file and the remedy, and the file left untouched. It
/// replaces the old warn-and-start-empty line, which listed no objects and
/// let the next write drop every other entry from the file. The `{e}` (a
/// `serde_json::Error`'s Display) is engine-version-dependent, so the pin
/// checks the fixed text around it.
fn b6c2_store_corrupt_objects_index_is_a_fatal_boot_refusal() {
    let runner = require_js_runner!();
    let (data, objects_path) = seed_corrupt_index();
    let dir = data.path().display().to_string();
    let (code, stdout, stderr) = run_to_exit(data.path(), &runner, &[]);
    assert_eq!(code, Some(1), "a corrupt objects.log must refuse the boot; stderr:\n{stderr}");
    assert!(
        !stdout.contains("REST:ACT host on"),
        "a refused boot must never print the bound-address line; stdout:\n{stdout}"
    );
    let expected_prefix = format!(
        "fatal: cannot open RESTACT_DATA_DIR={dir}: refusing to open the store: {} is damaged at byte 0;",
        objects_path.display()
    );
    let line = stderr
        .lines()
        .find(|l| l.starts_with(&expected_prefix))
        .unwrap_or_else(|| panic!("expected a line starting {expected_prefix:?}; full stderr:\n{stderr}"));
    assert!(
        line.contains("the object index cannot be read and the file was left untouched")
            && line.ends_with(REFUSAL_REMEDY),
        "the fatal line must say the file was left untouched and end with the remedy; got: {line:?}"
    );
    assert!(
        !stderr.contains("object listing starts empty"),
        "the old warn-and-start-empty text must be gone; full stderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read(&objects_path).expect("read objects.log after refused boot"),
        b"not json",
        "a refused boot must leave the damaged file byte-for-byte untouched"
    );
}

/// The same refusal for an `objects.log` that exists but cannot be read
/// (not `NotFound`). Skipped as root (permission bits are meaningless there).
fn b6c2_store_unreadable_objects_index_is_a_fatal_boot_refusal() {
    if is_root() {
        eprintln!("SKIP: chmod-based fault injection is meaningless as root");
        return;
    }
    let runner = require_js_runner!();
    let (data, objects_path) = seed_unreadable_index();
    let dir = data.path().display().to_string();
    let (code, stdout, stderr) = run_to_exit(data.path(), &runner, &[]);
    restore_index_mode(&objects_path);
    assert_eq!(code, Some(1), "an unreadable objects.log must refuse the boot; stderr:\n{stderr}");
    assert!(
        !stdout.contains("REST:ACT host on"),
        "a refused boot must never print the bound-address line; stdout:\n{stdout}"
    );
    let expected_prefix = format!(
        "fatal: cannot open RESTACT_DATA_DIR={dir}: refusing to open the store: {} cannot be read (",
        objects_path.display()
    );
    let line = stderr
        .lines()
        .find(|l| l.starts_with(&expected_prefix))
        .unwrap_or_else(|| panic!("expected a line starting {expected_prefix:?}; full stderr:\n{stderr}"));
    assert!(
        line.contains("); the file was left untouched. ") && line.ends_with(REFUSAL_REMEDY),
        "the fatal line must say the file was left untouched and end with the remedy; got: {line:?}"
    );
    assert!(
        !stderr.contains("object listing starts empty"),
        "the old warn-and-start-empty text must be gone; full stderr:\n{stderr}"
    );
}

/// `store.rs`'s `FsStore::open` pre-stamp-adoption notice — fully
/// deterministic (no interpolated error), so byte-identical equality, not a
/// prefix/suffix pin. Driven by pre-writing a valid, empty `objects.log`
/// with NO `format.json` — `open()`'s stamp-missing branch fires exactly
/// because `objects_path.is_file()` is true.
fn b6c2_store_adopting_prestamp_stderr_byte_identical() {
    let runner = require_js_runner!();
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    std::fs::write(data.path().join("store").join("objects.log"), crate::seed_log::object_log::<&str>(&[]))
        .expect("write objects.log");
    let root_display = data.path().join("store").display().to_string();
    let expected = format!("restact: adopting pre-stamp state store at {root_display} (writing format.json)");

    let host = HostProc::start_with_data(data, &runner, &[]);
    let stderr = host.wait_for(Duration::from_secs(10), |t| t.contains(&expected));
    assert!(
        stderr.lines().any(|l| l == expected),
        "expected the byte-identical line {expected:?}; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 2 — RESTACT_LOG_FORMAT=json: RED today (a plain `eprintln!` is not a
// `tracing` event, so it neither parses as JSON nor carries `target`/`level`).
// ═════════════════════════════════════════════════════════════════════════

/// Find the FIRST JSON line whose `message` field EQUALS `expected_message`.
fn assert_json_line(stderr: &str, expected_message: &str, expected_target: &str, expected_level: &str) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry:") {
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

/// Find the FIRST JSON line whose `message` field STARTS WITH
/// `expected_prefix` — for the two sites whose message embeds an `{e}` whose
/// Display text is engine/OS-dependent.
fn assert_json_line_prefix(stderr: &str, expected_prefix: &str, expected_target: &str, expected_level: &str) {
    let mut found = None;
    for line in stderr.lines() {
        if line.starts_with("telemetry:") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("message").and_then(|m| m.as_str()).is_some_and(|m| m.starts_with(expected_prefix)) {
            found = Some(v);
            break;
        }
    }
    let v = found.unwrap_or_else(|| {
        panic!(
            "RESTACT_LOG_FORMAT=json: no JSON line's message started with {expected_prefix:?}; \
             full stderr:\n{stderr}"
        )
    });
    assert_eq!(v["target"], expected_target, "wrong target for prefix {expected_prefix:?}: {v}");
    assert_eq!(v["level"], expected_level, "wrong level for prefix {expected_prefix:?}: {v}");
}

fn b6c2_json_format_corrupt_objects_index_is_an_error_event_on_restact_boot() {
    let runner = require_js_runner!();
    let (data, objects_path) = seed_corrupt_index();
    let dir = data.path().display().to_string();
    let expected_prefix = format!(
        "fatal: cannot open RESTACT_DATA_DIR={dir}: refusing to open the store: {} is damaged at byte 0;",
        objects_path.display()
    );
    let (code, _stdout, stderr) = run_to_exit(data.path(), &runner, &[("RESTACT_LOG_FORMAT", "json")]);
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line_prefix(&stderr, &expected_prefix, "restact.boot", "ERROR");
}

fn b6c2_json_format_unreadable_objects_index_is_an_error_event_on_restact_boot() {
    if is_root() {
        eprintln!("SKIP: chmod-based fault injection is meaningless as root");
        return;
    }
    let runner = require_js_runner!();
    let (data, objects_path) = seed_unreadable_index();
    let dir = data.path().display().to_string();
    let expected_prefix = format!(
        "fatal: cannot open RESTACT_DATA_DIR={dir}: refusing to open the store: {} cannot be read (",
        objects_path.display()
    );
    let (code, _stdout, stderr) = run_to_exit(data.path(), &runner, &[("RESTACT_LOG_FORMAT", "json")]);
    restore_index_mode(&objects_path);
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert_json_line_prefix(&stderr, &expected_prefix, "restact.boot", "ERROR");
}

fn b6c2_json_format_adopting_prestamp_is_an_info_event_on_restact_store() {
    let runner = require_js_runner!();
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    std::fs::write(data.path().join("store").join("objects.log"), crate::seed_log::object_log::<&str>(&[]))
        .expect("write objects.log");
    let root_display = data.path().join("store").display().to_string();
    let expected_msg = format!("restact: adopting pre-stamp state store at {root_display} (writing format.json)");

    let host = HostProc::start_with_data(data, &runner, &[("RESTACT_LOG_FORMAT", "json")]);
    let stderr = host.wait_for(Duration::from_secs(10), |t| t.contains(&expected_msg));
    assert_json_line(&stderr, &expected_msg, "restact.store", "INFO");
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 3 — RESTACT_LOG filter. The INFO adoption line is hidden by
// `RESTACT_LOG=warn`; the ERROR-level fatal refusal for a corrupt objects
// index is the positive control that proves the filter does not silence
// everything, so the negative test below is not vacuously true.
// ═════════════════════════════════════════════════════════════════════════

fn b6c2_restact_log_warn_hides_the_info_level_adopting_prestamp_line() {
    let runner = require_js_runner!();
    let data = private_tempdir::private_tempdir();
    std::fs::create_dir_all(data.path().join("store")).expect("mkdir store");
    std::fs::write(data.path().join("store").join("objects.log"), crate::seed_log::object_log::<&str>(&[]))
        .expect("write objects.log");
    let root_display = data.path().join("store").display().to_string();
    let expected = format!("restact: adopting pre-stamp state store at {root_display} (writing format.json)");

    let host = HostProc::start_with_data(data, &runner, &[("RESTACT_LOG", "warn")]);
    host.settle();
    let stderr = host.stderr_text();
    assert!(
        !stderr.contains(&expected),
        "RESTACT_LOG=warn must hide the INFO-level adopting-prestamp line via a live EnvFilter; \
         full stderr:\n{stderr}"
    );
}

/// The positive control: `RESTACT_LOG=warn` must NOT hide the ERROR-level
/// fatal refusal for a corrupt objects index — proving the negative test above
/// is not vacuously true because `RESTACT_LOG=warn` silences everything.
fn b6c2_restact_log_warn_does_not_hide_the_error_level_corrupt_objects_refusal() {
    let runner = require_js_runner!();
    let (data, objects_path) = seed_corrupt_index();
    let expected_prefix = format!("fatal: cannot open RESTACT_DATA_DIR={}: ", data.path().display());
    let (code, _stdout, stderr) = run_to_exit(data.path(), &runner, &[("RESTACT_LOG", "warn")]);
    assert_eq!(code, Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l.starts_with(&expected_prefix)
            && l.contains(&format!("{} is damaged at byte 0;", objects_path.display()))),
        "RESTACT_LOG=warn must NOT hide an ERROR-level line; full stderr:\n{stderr}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Pin 4 — structural: zero `eprintln!` left in this cluster's PRODUCTION
// code (`store.rs` + all four `pg/` files). The cluster has 37 sites: 4 in
// store.rs, 33 across pg/.
// ═════════════════════════════════════════════════════════════════════════

/// Counts `eprintln!` occurrences in `rel`'s source, skipping the body of a
/// column-0 `#[cfg(test)]` + `mod … {` block (the same recognition rule
/// cluster 1's structural pin and `spans_tests.rs`'s
/// `no_restact_dotted_literal_exists_outside_the_facade_file` pin use) — this
/// pin polices PRODUCTION code, not a file's own `#[cfg(test)] mod tests`.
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
        let next_is_inline_mod = lines.get(lineno + 1).is_some_and(|n| crate::site_pin::opens_inline_mod(n));
        if *line == "#[cfg(test)]" && next_is_inline_mod {
            in_test_mod = true;
            continue;
        }
        if line.contains("eprintln!") {
            offenders.push(format!("{rel}:{}: {}", lineno + 1, line.trim()));
        }
    }
    offenders
}

fn b6c2_zero_eprintln_remains_in_store_and_pg_production_code() {
    let mut offenders = count_production_eprintln("src/store.rs");
    for f in ["src/pg/coordinator.rs", "src/pg/events.rs", "src/pg/mod.rs", "src/pg/shared.rs"] {
        offenders.extend(count_production_eprintln(f));
    }
    assert!(
        offenders.is_empty(),
        "ADR-0100 B.6 cluster 2: every `eprintln!` in store.rs/pg/* production code must \
         convert to a `tracing` event (brief's conversion rule 7 — the boot-path-only \
         allowlist in main.rs/lib.rs's `init` does not apply to this cluster); remaining: \
         {offenders:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// The 33 `pg/` sites — no PostgreSQL on this box, so pinned STRUCTURALLY:
// each site's format-string TEXT (read straight out of the source file) must
// survive the conversion verbatim (conversion rule 1), wherever the
// implementer's `tracing::event!`/`tracing::warn!`/`tracing::error!` call
// ends up. The hosted `postgres backend — active-active (ADR-0050)` CI job
// is what actually exercises these once converted (constraint from this
// task's brief); this test only guards the byte-identical text.
// ═════════════════════════════════════════════════════════════════════════

/// (file, exact source substring to preserve, intended level per the header
/// doc comment's methodology — level is documentation for the implementer,
/// not independently verified here without a database).
const PG_SITES: &[(&str, &str, &str)] = &[
    // ---- pg/coordinator.rs (3) ----
    (
        "src/pg/coordinator.rs",
        "warning: subscription-fire claim failed for '{sub_id}': {e}",
        "WARN (explicit `warning:`; fail-closed best-effort, a missed delivery beats a double-fire)",
    ),
    (
        "src/pg/coordinator.rs",
        "warning: deployment NOTIFY for '{route}' failed: {e}",
        "WARN (explicit `warning:`; best-effort, peers reconverge on next reconnect)",
    ),
    (
        "src/pg/coordinator.rs",
        "notify_failed err={e}",
        "WARN by meaning (no `warning:` prefix, but same best-effort NOTIFY-loss reasoning as the site above)",
    ),
    // ---- pg/events.rs (13) ----
    (
        "src/pg/events.rs",
        "event listener connect failed: {e}; retrying",
        "WARN by meaning (a self-healing retry loop, not a permanent failure)",
    ),
    (
        "src/pg/events.rs",
        "event LISTEN failed: {e}; retrying",
        "WARN by meaning (self-healing retry loop)",
    ),
    (
        "src/pg/events.rs",
        "event LISTEN dropped: {e}; reconnecting",
        "WARN by meaning (reconnect + catch-up drain covers the gap)",
    ),
    (
        "src/pg/events.rs",
        "deployment listener connect failed: {e}; retrying",
        "WARN by meaning (self-healing retry loop)",
    ),
    (
        "src/pg/events.rs",
        "deployment LISTEN failed: {e}; retrying",
        "WARN by meaning (self-healing retry loop)",
    ),
    (
        "src/pg/events.rs",
        "deployment LISTEN dropped: {e}; reconnecting",
        "WARN by meaning (full reconcile on next (re)connect covers the gap)",
    ),
    (
        "src/pg/events.rs",
        "registration listener connect failed: {e}; retrying",
        "WARN by meaning (self-healing retry loop)",
    ),
    (
        "src/pg/events.rs",
        "registration LISTEN failed: {e}; retrying",
        "WARN by meaning (self-healing retry loop)",
    ),
    (
        "src/pg/events.rs",
        "registration LISTEN dropped: {e}; reconnecting",
        "WARN by meaning (full reconcile on next (re)connect covers the gap)",
    ),
    (
        "src/pg/events.rs",
        "event catch-up query failed: {e}",
        "WARN by meaning (this drain's own `last_seen` does not advance on failure, so a later successful drain still covers the missed range)",
    ),
    (
        "src/pg/events.rs",
        "event publish failed: {e}",
        "WARN by meaning (the doc comment's own \"best-effort (events are push notifications)\" framing — lost work, not a hard failure of the publish caller)",
    ),
    (
        "src/pg/events.rs",
        "worker event republish failed: {e}",
        "WARN by meaning (the republish append failed and the run's events on that topic are lost; the verb's response is unaffected)",
    ),
    (
        "src/pg/events.rs",
        "event replay failed: {e}",
        "WARN by meaning (degrades to an empty backlog for that one replay call; lost work, not a crash)",
    ),
    // ---- pg/shared.rs (14) ----
    (
        "src/pg/shared.rs",
        "claim_failed fail_closed=true err={e}",
        "ERROR (no `warning:` prefix; unlike the background/NOTIFY sites, a DB blip here fail-closes the SPECIFIC caller's request to a 409 — a real failure of that request, not a skipped tick)",
    ),
    (
        "src/pg/shared.rs",
        "commit_failed ck={ck_s} err={e}",
        "ERROR (leaves the idempotency row stuck `pending` forever — a genuinely broken state for that key, not a background degradation)",
    ),
    (
        "src/pg/shared.rs",
        "release_failed ck={ck_s} err={e}",
        "ERROR (leaves the pending claim un-released, permanently blocking retries under that key)",
    ),
    (
        "src/pg/shared.rs",
        "forget_failed ck={ck_s} err={e}",
        "ERROR (a retry under that key replays the 202 of an operation that never ran)",
    ),
    (
        "src/pg/shared.rs",
        "warning: async-op create failed ({e})",
        "WARN (explicit `warning:`; degrades to `Saturated`, a graceful caller-visible response)",
    ),
    (
        "src/pg/shared.rs",
        "warning: async-op get failed for '{id}': {e}",
        "WARN (explicit `warning:`; degrades to `None`/not-found)",
    ),
    (
        "src/pg/shared.rs",
        "warning: async-op settle failed for '{id}': {e}",
        "WARN (explicit `warning:`)",
    ),
    (
        "src/pg/shared.rs",
        "warning: async-op cancel failed for '{id}': {e}",
        "WARN (explicit `warning:`)",
    ),
    (
        "src/pg/shared.rs",
        "warning: async-op list failed: {e}",
        "WARN (explicit `warning:`; degrades to an empty list)",
    ),
    (
        "src/pg/shared.rs",
        "warning: shared-state reset failed: {e}",
        "WARN (explicit `warning:`)",
    ),
    (
        "src/pg/shared.rs",
        "read_failed fail_open=true tenant={tenant} err={e}",
        "WARN by meaning (the call's own `fail_open=true` field and doc comment: \"Fail open: a DB blip opens the breaker rather than blocking everyone\" — an explicitly degraded posture, not a failure)",
    ),
    (
        "src/pg/shared.rs",
        "read_failed fail_open=true n={n} err={e}",
        "WARN by meaning (the batched twin of the per-tenant read: the same explicit `fail_open=true` degraded posture)",
    ),
    (
        "src/pg/shared.rs",
        "warning: quota debit failed for '{tenant}': {e}",
        "WARN (explicit `warning:`)",
    ),
    (
        "src/pg/shared.rs",
        "warning: quota reset failed: {e}",
        "WARN (explicit `warning:`)",
    ),
    // ---- pg/mod.rs (5) ----
    (
        "src/pg/mod.rs",
        "acquire_failed err={e}",
        "WARN by meaning (a background prune tick skipped; the next tick, `RESTACT_PG_PRUNE_INTERVAL_SECS` later, retries)",
    ),
    (
        "src/pg/mod.rs",
        "lock_failed err={e}",
        "WARN by meaning (another node holds the advisory lock, or a blip acquiring it; the prune loop just skips this tick, same as above)",
    ),
    (
        "src/pg/mod.rs",
        "delete_failed sql={sql:?} err={e}",
        "WARN by meaning (one DELETE statement in the prune tick failed; the loop continues to the next statement/tick rather than aborting)",
    ),
    (
        "src/pg/mod.rs",
        "attempt {i}/{attempts} failed",
        "WARN by meaning (a bounded-retry connect loop; this line fires only on a non-final attempt, by construction — the final, terminal failure propagates as an `io::Error` to the caller, outside this cluster's own eprintln! sites)",
    ),
    (
        "src/pg/mod.rs",
        "warning: postgresql sslmode=require encrypts but does NOT verify the server",
        "WARN (explicit `warning:`; an operator-security-posture caution, not a failure)",
    ),
];

fn b6c2_pg_message_text_survives_conversion() {
    use std::collections::HashMap;
    let mut sources: HashMap<&str, String> = HashMap::new();
    for (file, _, _) in PG_SITES {
        sources.entry(file).or_insert_with(|| {
            std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(file))
                .unwrap_or_else(|e| panic!("read {file}: {e}"))
        });
    }
    let mut missing = Vec::new();
    for (file, snippet, level) in PG_SITES {
        let text = &sources[file];
        if !text.contains(snippet) {
            missing.push(format!("{file}: missing {snippet:?} (intended level: {level})"));
        }
    }
    assert!(
        missing.is_empty(),
        "ADR-0100 B.6 cluster 2: the following pg/ diagnostic message text must survive the \
         `tracing` conversion VERBATIM (conversion rule 1) — the implementer's `tracing` call \
         must still contain each of these exact format-string fragments as its message; \
         missing:\n{missing:#?}"
    );
}

fn b6c2_pg_sites_table_has_the_expected_count_per_file() {
    let counts: std::collections::HashMap<&str, usize> =
        PG_SITES.iter().fold(std::collections::HashMap::new(), |mut m, (f, _, _)| {
            *m.entry(*f).or_insert(0) += 1;
            m
        });
    assert_eq!(counts.get("src/pg/coordinator.rs").copied().unwrap_or(0), 3);
    assert_eq!(counts.get("src/pg/events.rs").copied().unwrap_or(0), 13);
    assert_eq!(counts.get("src/pg/shared.rs").copied().unwrap_or(0), 14);
    assert_eq!(counts.get("src/pg/mod.rs").copied().unwrap_or(0), 5);
    assert_eq!(PG_SITES.len(), 35);
}

// ═════════════════════════════════════════════════════════════════════════
// Rule 9 of the conversion brief + the review I-1, applied to cluster 2
// (the reviewer's own forward note: "Build the helper once and have both
// clusters use it" — `b6c2_pg_message_text_survives_conversion` above pins
// message TEXT only, and its own doc comment says outright "level is
// documentation … not independently verified"). `SITE_TABLE` below covers
// every one of this cluster's 37 sites (4 in `store.rs`, 33 in `pg/`) with
// the shared `site_pin` helper's level/target/args check, structurally, from
// source — the same mechanism cluster 1 uses, so a level dropped to
// `debug!`, an arg swapped, or a target retargeted is caught here exactly as
// it is there.
//
// Rule 8's guest-text-target question, applied to this cluster: every one of
// these 37 sites' `{e}`/`{sql:?}` interpolation is a `sqlx`/postgres error or
// a local `io::Error`/`serde_json::Error` — infrastructure-layer failures,
// never a verb's own output — so NONE of them carries guest-derived text and
// none needs a `restact.guest.*` target. All 37 keep their pre-existing
// targets.
// ═════════════════════════════════════════════════════════════════════════

const SITE_TABLE: &[site_pin::SitePin] = &[
    // ---- store.rs (4) ----
    site_pin::SitePin {
        file: "src/store.rs",
        fragment: "warning: a worker read the object index at its first use, so the time counts toward the verb's wall-clock limit",
        level: "warn",
        target: "TARGET_STORE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/store.rs",
        fragment: "warning: {e}; this worker starts with an empty object hint and refuses requests that need the index",
        level: "warn",
        target: "TARGET_STORE",
        args: "",
    },
    site_pin::SitePin {
        file: "src/store.rs",
        fragment: "warning: state file {} is unreadable and is not counted",
        level: "warn",
        target: "TARGET_STORE",
        args: r#"path.file_name().and_then(|n| n.to_str()).unwrap_or("?")"#,
    },
    site_pin::SitePin {
        file: "src/store.rs",
        fragment: "restact: adopting pre-stamp state store at {} (writing format.json)",
        level: "info",
        target: "TARGET_STORE",
        args: "root.display()",
    },
    // ---- pg/coordinator.rs (3) ----
    site_pin::SitePin {
        file: "src/pg/coordinator.rs",
        fragment: "warning: subscription-fire claim failed for '{sub_id}': {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/coordinator.rs",
        fragment: "warning: deployment NOTIFY for '{route}' failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/coordinator.rs",
        fragment: "{} notify_failed err={e}",
        level: "warn",
        // m-6 target-coherence ruling: shares `LOG_PG_REGISTRATIONS`'s
        // message prefix with registrations.rs's own postgres reload-failure
        // site (cluster 1), so it targets the same constant.
        target: "TARGET_REGISTRATIONS",
        args: "crate::telemetry::facade::LOG_PG_REGISTRATIONS",
    },
    // ---- pg/events.rs (13) ----
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "event listener connect failed: {e}; retrying",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "event LISTEN failed: {e}; retrying",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "event LISTEN dropped: {e}; reconnecting",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "deployment listener connect failed: {e}; retrying",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "deployment LISTEN failed: {e}; retrying",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "deployment LISTEN dropped: {e}; reconnecting",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "registration listener connect failed: {e}; retrying",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "registration LISTEN failed: {e}; retrying",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "registration LISTEN dropped: {e}; reconnecting",
        level: "warn",
        target: "TARGET_REGISTRATIONS",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "event catch-up query failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "event publish failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "worker event republish failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/events.rs",
        fragment: "event replay failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    // ---- pg/shared.rs (14) ----
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "{} claim_failed fail_closed=true err={e}",
        level: "error",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_IDEMPOTENCY",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "{} commit_failed ck={ck_s} err={e}",
        level: "error",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_IDEMPOTENCY",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "{} release_failed ck={ck_s} err={e}",
        level: "error",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_IDEMPOTENCY",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "{} forget_failed ck={ck_s} err={e}",
        level: "error",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_IDEMPOTENCY",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: async-op create failed ({e})",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: async-op get failed for '{id}': {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: async-op settle failed for '{id}': {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: async-op cancel failed for '{id}': {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: async-op list failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: shared-state reset failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "{} read_failed fail_open=true tenant={tenant} err={e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_QUOTA",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "{} read_failed fail_open=true n={n} err={e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_QUOTA",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: quota debit failed for '{tenant}': {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    site_pin::SitePin {
        file: "src/pg/shared.rs",
        fragment: "warning: quota reset failed: {e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
    // ---- pg/mod.rs (5) ----
    site_pin::SitePin {
        file: "src/pg/mod.rs",
        fragment: "{} acquire_failed err={e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_PRUNE",
    },
    site_pin::SitePin {
        file: "src/pg/mod.rs",
        fragment: "{} lock_failed err={e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_PRUNE",
    },
    site_pin::SitePin {
        file: "src/pg/mod.rs",
        fragment: "{} delete_failed sql={sql:?} err={e}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG_PRUNE",
    },
    site_pin::SitePin {
        file: "src/pg/mod.rs",
        fragment: "{} connect {label} attempt {i}/{attempts} failed ({last}); \\\n                         retrying in {delay:?}",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "crate::telemetry::facade::LOG_PG",
    },
    site_pin::SitePin {
        file: "src/pg/mod.rs",
        fragment: "warning: postgresql sslmode=require encrypts but does NOT verify the server \\\n             certificate; use sslmode=verify-full with a CA for MITM protection",
        level: "warn",
        target: "TARGET_STORE_PG",
        args: "",
    },
];

fn b6c2_every_converted_site_has_pinned_level_target_and_args() {
    assert_eq!(SITE_TABLE.len(), 38, "cluster 2 has 38 sites (3 + 35)");
    let failures = site_pin::check_sites(SITE_TABLE);
    assert!(
        failures.is_empty(),
        "ADR-0100 B.6 rule 9 (I-1, applied to cluster 2 per its forward note): \
         every converted site's level, target and args must match — mismatches:\n{failures:#?}"
    );
}

#[test]
fn adr0100_b6_c2_store_pg_batch_01() {
    batch!(
        b6c2_store_corrupt_objects_index_is_a_fatal_boot_refusal,
        b6c2_store_unreadable_objects_index_is_a_fatal_boot_refusal,
        b6c2_store_adopting_prestamp_stderr_byte_identical,
        b6c2_json_format_corrupt_objects_index_is_an_error_event_on_restact_boot,
    );
}

#[test]
fn adr0100_b6_c2_store_pg_batch_02() {
    batch!(
        b6c2_json_format_unreadable_objects_index_is_an_error_event_on_restact_boot,
        b6c2_json_format_adopting_prestamp_is_an_info_event_on_restact_store,
        b6c2_restact_log_warn_hides_the_info_level_adopting_prestamp_line,
        b6c2_restact_log_warn_does_not_hide_the_error_level_corrupt_objects_refusal,
    );
}

#[test]
fn adr0100_b6_c2_store_pg_batch_03() {
    batch!(
        b6c2_zero_eprintln_remains_in_store_and_pg_production_code,
        b6c2_pg_message_text_survives_conversion,
        b6c2_pg_sites_table_has_the_expected_count_per_file,
        b6c2_every_converted_site_has_pinned_level_target_and_args,
    );
}
