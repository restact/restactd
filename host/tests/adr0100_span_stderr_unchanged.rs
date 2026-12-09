//! ADR-0100 B.5 — the byte-identical-stderr GATE.
//!
//! Per the brief's "Deliverables" list, this pin is expected to be GREEN
//! TODAY, by construction: no span instrumentation exists yet anywhere in
//! this worktree, so there is nothing that could print into stderr. It
//! stays here, run every time, as the regression gate B.5's implementer
//! must keep green while wiring the span tree: D3/RA6 requires that
//! `tracing` spans carry NO text-mode stderr representation at all (the
//! hand-written `StderrFormat` in `telemetry.rs` never reads `ctx`, i.e. the
//! span context) — a request that produces the WHOLE tree (auth, policy,
//! invoke, a composed sub-invocation, and a process-isolation worker hop)
//! must still yield exactly the SAME stderr grammar as B.4's own baseline
//! (`adr0100_telemetry_boot.rs`'s T2/T3), never a `restact.*`-looking line,
//! never a span-context prefix on an existing grammar line.
//!
//! Harness: copied (not imported — each `tests/*.rs` file compiles as its
//! own binary crate) from `adr0100_telemetry_boot.rs`, which documents the
//! same convention relative to `adr0100_guestlog_accesslog.rs`.
//!
//! Run with `cd host && cargo test --test
//! adr0100_span_stderr_unchanged -- --test-threads=1` (each test spawns its
//! own host on its own ephemeral port, so parallel threads would also be
//! safe, but this file pins `--test-threads=1` to match its B.4 sibling).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

const LOG_PASSTHROUGH: &str = r#"function invoke(i){ log(i); return "ok"; }"#;
const COMPOSED_OUTER: &str = r#"function invoke(i){ return "outer:" + compose("stderr:inner", i); }"#;
const COMPOSED_INNER: &str = r#"function invoke(i){ return "inner:" + i; }"#;

fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let default =
        manifest.join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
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

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;
use bound_port::wait_for_bound_port;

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
        // CI raises it above the request timeout, which adds a boot line the allowlist rejects.
        .env_remove("RESTACT_COMPILE_CPU_SECONDS");
}

struct HostProc {
    child: Child,
    base: String,
    log: Arc<Mutex<Vec<u8>>>,
    _data: tempfile::TempDir,
}

impl HostProc {
    fn start(runner: &PathBuf, extra_env: &[(&str, &str)]) -> Self {
        let data = private_tempdir::private_tempdir();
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
        let mut child = cmd.spawn().expect("spawn restactd");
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
            if http().get(&format!("{base}/healthz")).call().is_ok() {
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
        Self { child, base, log, _data: data }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().expect("log mutex")).into_owned()
    }

    fn stderr_len(&self) -> usize {
        self.log.lock().expect("log mutex").len()
    }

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

    fn deploy_js(&self, route: &str, kind: &str, calls: Option<&str>, src: &str) -> u16 {
        let url = format!("{}/v1/modules", self.base);
        let mut req = http().post(&url)
            .header("Content-Type", "text/javascript")
            .query("verb", route)
            .query("kind", kind)
            .query("lang", "text/javascript")
            // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
            .query("wall_ms", "30000");
        if let Some(c) = calls {
            req = req.query("calls", c);
        }
        status_of(req.send(src))
    }

    fn post_route(&self, route: &str, body: &str) -> u16 {
        let url = format!("{}/v1/{route}", self.base);
        status_of(http().post(&url).send(body))
    }
}

fn status_of(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("request failed to even get a status: {e}"),
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn lines_starting_with<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.starts_with(prefix)).collect()
}

/// The gate: a composed call (depth 0 + depth 1 — the full in-process
/// `restact.invoke`/`restact.auth`/`restact.policy`/`http.server` shape)
/// plus a guest `log(...)` call (the `restact.invoke` tree's sibling guest-
/// log grammar) must leave stderr looking EXACTLY as B.4 left it: one
/// `telemetry:` boot line, ordinary `[guest …]` lines, and — the property
/// this file exists to pin — NO line anywhere containing `restact.` (the
/// facade's own attribute-key prefix; a leaked span print would introduce
/// exactly that substring, since every span/field name this program mints
/// is `restact.`-prefixed per D4's table).
#[test]
fn adr0100_b5_whole_tree_request_stderr_matches_the_known_line_prefix_allowlist_and_never_leaks_restact_dot() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]);

    assert_eq!(host.deploy_js("stderr:inner", "action", None, COMPOSED_INNER), 201);
    assert_eq!(
        host.deploy_js("stderr:outer", "action", Some("stderr:inner"), COMPOSED_OUTER),
        201
    );
    assert_eq!(host.post_route("stderr:outer", "hi"), 200);

    assert_eq!(host.deploy_js("stderr:logger", "action", None, LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("stderr:logger", "hello from B.5's stderr gate"), 200);

    host.settle();
    let stderr = host.stderr_text();

    // The B.4 baseline shape: exactly one boot line, at least the one guest
    // log line the `stderr:logger` invocation produced.
    let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
    assert_eq!(
        telemetry_lines.len(),
        1,
        "exactly one telemetry: boot line expected; full stderr:\n{stderr}"
    );
    // ADR-0119: exactly one compile-cache root line, of the boot shape. A request-path line such
    // as `compile cache: could not serialize a component: ..` must not pass for it.
    // ADR-0172 D8: with the cache on, the boot pass adds its one info line beside it.
    let all_cache_lines = lines_starting_with(&stderr, "compile cache: ");
    let (pass_lines, cache_lines): (Vec<&str>, Vec<&str>) =
        all_cache_lines.iter().copied().partition(|l| l.contains(" entries, ") && l.contains(" bytes of a "));
    assert_eq!(
        cache_lines.len(),
        1,
        "exactly one compile cache: boot line expected; full stderr:\n{stderr}"
    );
    let rest = cache_lines[0].strip_prefix("compile cache: ").unwrap_or_default();
    assert!(
        rest.starts_with("off") || (rest.starts_with('/') && !rest.contains(": ")),
        "the compile cache line must be `compile cache: <absolute dir>` or `compile cache: off..`; \
         got {:?}\nfull stderr:\n{stderr}",
        cache_lines[0]
    );
    if rest.starts_with("off") {
        assert!(pass_lines.is_empty(), "no boot pass line with the cache off: {pass_lines:?}");
    } else {
        assert_eq!(pass_lines.len(), 1, "exactly one boot pass line expected; full stderr:\n{stderr}");
        let shape = pass_lines[0].strip_prefix("compile cache: ").unwrap_or_default();
        let ok = shape.split_once(" entries, ").is_some_and(|(n, r)| {
            n.parse::<u64>().is_ok()
                && r.split_once(" bytes of a ").is_some_and(|(b, r)| {
                    b.parse::<u64>().is_ok()
                        && r.split_once("-byte cap (").is_some_and(|(c, r)| {
                            c.parse::<u64>().is_ok() && r.strip_suffix(" bytes pinned)").is_some_and(|p| p.parse::<u64>().is_ok())
                        })
                })
        });
        assert!(ok, "the boot pass line is `N entries, B bytes of a C-byte cap (P bytes pinned)`: {:?}", pass_lines[0]);
    }
    let guest_lines = lines_starting_with(&stderr, "[guest stderr:logger log");
    assert_eq!(
        guest_lines.len(),
        1,
        "exactly one guest-log line for stderr:logger expected; full stderr:\n{stderr}"
    );
    assert_eq!(
        guest_lines[0], "[guest stderr:logger log info] hello from B.5's stderr gate",
        "the guest-log grammar must be byte-identical to B.4's; full stderr:\n{stderr}"
    );

    // The gate itself: nothing else printed, and in particular nothing
    // resembling a span (every span/field name this program will ever mint
    // is `restact.`-prefixed, D4) leaked into text-mode stderr.
    let unexpected: Vec<&str> = stderr
        .lines()
        .filter(|l| {
            !l.starts_with("telemetry:")
                && !l.starts_with("REST:ACT host")
                // ADR-0119: the compile cache's one boot line ("compile cache: <root>"),
                // printed once by the parent at boot (workers get the root by hand-off).
                && !l.starts_with("compile cache: ")
                // ADR-0144: the per-principal and anonymous in-flight caps, one boot line.
                && !l.starts_with("wasm in-flight caps: ")
                // The per-principal registration-write cap, one boot line.
                && !l.starts_with("registration writes in flight per principal: ")
                // ADR-0164: the compile ceiling's one boot line, printed by the parent at boot.
                && !l.starts_with("compile ceiling: ")
                // ADR-0168: the loaded-component bound's one boot line.
                && !l.starts_with("loaded components: ")
                // ADR-0165: the per-node request-body budget, one boot line.
                && !l.starts_with("request-body budget: ")
                // ADR-0169: the per-node response budget, one boot line.
                && !l.starts_with("response budget: ")
                // ADR-0169: the send buffer's boot line.
                && !l.starts_with("send buffer: ")
                && !l.starts_with("anonymous shares: ")
                // ADR-0173 D3: the one line of a boot that has just created the identity key.
                && !l.starts_with("identity key: ")
                // ADR-0175: the blocking-read limit, one boot line.
                && !l.starts_with("blocking reads: ")
                // ADR-0166: the connection limits boot line and the open-file raise line.
                && !l.starts_with("connection limits: ")
                && !l.starts_with("open-file limit raised ")
                // ADR-0161 D12: the HTTP-verb request-header ceiling, one boot line now that the switch defaults on.
                && !l.starts_with("HTTP verbs: ")
                && !l.starts_with("[guest ")
                // A fixed, environment-fact boot warning: this worktree has no
                // built wasm DEMO artifact (confirmed before writing this
                // suite), so `bootstrap_all`'s best-effort demo seeding warns
                // on every boot regardless of this test's own scenario —
                // unrelated to span instrumentation, present in the B.4
                // baseline too, and not something this gate exists to police.
                && !l.starts_with("warning: could not bootstrap demo")
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "an unexpected stderr line appeared — the whole-tree request must print NOTHING beyond \
         B.4's known grammars; unexpected lines: {unexpected:?}\nfull stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("restact."),
        "no line may contain the facade's own attribute-key prefix `restact.` — a leaked span \
         print would introduce exactly this substring; full stderr:\n{stderr}"
    );
}

/// The same gate, under `RESTACT_ISOLATION=process` — the worker hop
/// (`restact.worker`) must be equally silent in text mode, on BOTH the
/// parent's stderr and the child's (inherited, per D9). Minor 9:
/// renamed — the prior name claimed "byte-identical
/// to the B.4 baseline", but the assertions below only check the exactly-
/// one-`telemetry:`-line count and the absence of `restact.` anywhere, not
/// an actual byte-for-byte comparison against a captured B.4 baseline.
#[test]
fn adr0100_b5_process_isolation_request_prints_exactly_one_telemetry_line_and_never_leaks_restact_dot(
) {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_ISOLATION", "process")]);

    assert_eq!(host.deploy_js("stderrp:v", "action", None, LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("stderrp:v", "hello via a worker"), 200);
    host.settle();
    let stderr = host.stderr_text();

    let telemetry_lines = lines_starting_with(&stderr, "telemetry:");
    assert_eq!(
        telemetry_lines.len(),
        1,
        "exactly ONE telemetry: line — the parent's, never the worker's (D9, T2's own pin); \
         full stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("restact."),
        "no line (parent OR inherited worker stderr) may contain `restact.`; full stderr:\n{stderr}"
    );
}

/// I2: neither test above ever sets `RESTACT_ACCESS_LOG=1`,
/// so the access-log formatter (`lib.rs`'s `access_log`, target
/// `telemetry::facade::TARGET_ACCESS`) is never actually exercised in THIS
/// file — the reviewer's mutation "the formatter prints the span name
/// before the message" would pass every pin above undetected. This test
/// turns the access log on AND drives a guest `log(...)` call in the SAME
/// run, so both stderr grammars go through the live formatter together, and
/// pins each line byte-exact and line-anchored (not a substring check).
#[test]
fn adr0100_b5b_access_log_and_guest_log_lines_stay_byte_exact_under_a_live_span_tree() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[("RESTACT_ACCESS_LOG", "1")]);

    assert_eq!(host.deploy_js("stderr:accesslogger", "action", None, LOG_PASSTHROUGH), 201);
    assert_eq!(host.post_route("stderr:accesslogger", "byte-exact check"), 200);
    // The OTHER access_log call site (`list_objects_handler`'s `GET /v1`),
    // in the same run, so the formatter sees both an access line and a
    // guest-log line interleaved.
    let status = match http().get(&format!("{}/v1", host.base)).call() {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => panic!("GET /v1 failed to even get a status: {e}"),
    };
    assert_eq!(status, 200);

    host.settle();
    let stderr = host.stderr_text();

    let guest_lines = lines_starting_with(&stderr, "[guest stderr:accesslogger log");
    assert_eq!(guest_lines.len(), 1, "full stderr:\n{stderr}");
    assert_eq!(
        guest_lines[0],
        "[guest stderr:accesslogger log info] byte-exact check",
        "the guest-log grammar must stay byte-identical even with the access log ALSO active; \
         full stderr:\n{stderr}"
    );

    let access_lines = lines_starting_with(&stderr, "access method=GET path=/v1 subject=");
    assert_eq!(
        access_lines.len(),
        1,
        "expected exactly one GET /v1 access line; full stderr:\n{stderr}"
    );
    assert_eq!(
        access_lines[0], "access method=GET path=/v1 subject=anonymous status=200",
        "the access-log grammar must be byte-identical to B.4's pre-span-tree baseline — no span \
         name, span id, or other prefix may appear on this line; full stderr:\n{stderr}"
    );
}

/// B-2: the SSE-subscribe event (`lib.rs`'s
/// `sse_subscribe`, target `telemetry::facade::TARGET_SSE`) fires at
/// `tracing::info!`, so on the DEFAULT posture (no `RESTACT_LOG`, i.e. the
/// `info` floor) it prints a bare `sse subscribe` line with no recognisable
/// prefix — a D3 "stderr stays byte-identical" violation neither gate above
/// can see, because neither ever opens an SSE subscription. RED today: the
/// fix is to move the event to `debug!`, which the default `info` floor
/// drops (D3 residual (b): diagnostic-only, since the access log's own
/// GET-SSE line already records the subscription at info).
#[test]
fn adr0100_b5_sse_subscribe_on_the_default_posture_adds_no_stderr_line() {
    let runner = require_js_runner!();
    let host = HostProc::start(&runner, &[]);
    host.settle();
    let before = host.stderr_text();

    // `@host/checkpoint` (ADR-0048) needs no backing object and admits an
    // anonymous caller on this auth-unconfigured host (`RESTACT_JWT_SECRET`
    // is stripped by `strip_telemetry_env`).
    let url = format!("{}/v1/@host/checkpoint", host.base);
    let resp = http().get(&url).header("Accept", "text/event-stream").call();
    assert!(resp.is_ok(), "SSE subscribe request failed: {resp:?}");
    drop(resp);

    host.settle();
    let after = host.stderr_text();
    let new_text = after.strip_prefix(before.as_str()).unwrap_or(&after);
    let unexpected: Vec<&str> = new_text.lines().filter(|l| !l.is_empty()).collect();
    assert!(
        unexpected.is_empty(),
        "B-2: a live SSE subscribe on the DEFAULT posture must add NO stderr line beyond what \
         already existed (D3: the access log's GET-SSE line already records the subscription at \
         info; the `sse subscribe` event must move to debug!) — new lines: {unexpected:?}; \
         before:\n{before}\nafter:\n{after}"
    );
}
