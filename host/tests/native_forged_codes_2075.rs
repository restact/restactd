//! A native verb that returns `quota` or `timeout` the host did not raise is answered `422 invalid-input` naming
//! the code, with no `Retry-After`, on the default in-process backend and under process isolation (ADR-0052,
//! ADR-0147): the worker runs the same gate at its root. A `timeout` the host's own wall clock raises keeps `504`,
//! and another code a native returns keeps its status, so the gate does not swallow the host's word.
//!
//! A native verb needs an embedder `HostBuilder`, and an isolation worker is a re-exec of the same binary, so
//! this target has its own `main` (`harness = false`): run as the host under any host re-exec marker
//! (`HOST_MARKERS`), as the driver that spawns itself once per backend only when cargo or nextest started it,
//! and otherwise refuse. The driver speaks
//! enough of libtest's command line for nextest: `--list` names the cells, `<name> --exact` runs one.
//!
//! Run with `cargo test -p restactd --test native_forged_codes_2075`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use restactd::{HostBuilder, InvocationError, Limits, NativeCtx, NativeVerbSpec, Policy, VerbKind};

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/bound_port.rs"]
mod bound_port;

const CHILD: &str = "NATIVE_FORGED_CODES_CHILD";

/// What the caller is told: status, the problem's code and a fragment of its detail.
struct Want {
    status: u16,
    code: &'static str,
    detail_has: &'static str,
}

struct Cell {
    name: &'static str,
    isolated: bool,
    route: &'static str,
    want: Want,
}

const FORGED_QUOTA: Want = Want { status: 422, code: "invalid-input", detail_has: "quota" };
const FORGED_TIMEOUT: Want = Want { status: 422, code: "invalid-input", detail_has: "timeout" };
const HOST_TIMEOUT: Want = Want { status: 504, code: "timeout", detail_has: "" };
const FORBIDDEN: Want = Want { status: 403, code: "forbidden", detail_has: "handler says forbidden" };

const CELLS: [Cell; 8] = [
    Cell { name: "a_forged_quota_is_invalid_input_in_process", isolated: false, route: "/v1/natforge:quota", want: FORGED_QUOTA },
    Cell { name: "a_forged_quota_is_invalid_input_under_process_isolation", isolated: true, route: "/v1/natforge:quota", want: FORGED_QUOTA },
    Cell { name: "a_forged_timeout_is_invalid_input_in_process", isolated: false, route: "/v1/natforge:timeout", want: FORGED_TIMEOUT },
    Cell { name: "a_forged_timeout_is_invalid_input_under_process_isolation", isolated: true, route: "/v1/natforge:timeout", want: FORGED_TIMEOUT },
    Cell { name: "a_wall_expiry_the_host_raised_keeps_504_in_process", isolated: false, route: "/v1/natforge:slow", want: HOST_TIMEOUT },
    Cell { name: "a_wall_expiry_the_host_raised_keeps_504_under_process_isolation", isolated: true, route: "/v1/natforge:slow", want: HOST_TIMEOUT },
    Cell { name: "another_reserved_code_keeps_its_status_in_process", isolated: false, route: "/v1/natforge:forbidden", want: FORBIDDEN },
    Cell { name: "another_reserved_code_keeps_its_status_under_process_isolation", isolated: true, route: "/v1/natforge:forbidden", want: FORBIDDEN },
];

fn spec() -> NativeVerbSpec {
    NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"))
}

/// A native that returns `code` with no host machinery behind it.
fn returning(code: &'static str) -> restactd::NativeHandler {
    Arc::new(move |_ctx: &mut NativeCtx| Err(InvocationError { code: code.to_string(), message: format!("handler says {code}") }))
}

fn builder() -> HostBuilder {
    // The wall limit is far under the sleep, so the host's own deadline check is what raises the timeout.
    let mut slow = spec();
    slow.limits = Limits { wall_clock_ms: 50, ..slow.limits };
    HostBuilder::new()
        .compile_child_exe(env!("CARGO_BIN_EXE_restactd"))
        .register_native_verb("natforge:quota", spec(), returning("quota"))
        .register_native_verb("natforge:timeout", spec(), returning("timeout"))
        .register_native_verb("natforge:forbidden", spec(), returning("forbidden"))
        .register_native_verb(
            "natforge:slow",
            slow,
            Arc::new(|_ctx: &mut NativeCtx| {
                std::thread::sleep(Duration::from_millis(600));
                Ok(b"late".to_vec())
            }),
        )
}

/// The markers under which this binary is a re-exec of a host: the driver's own child, and every child a host
/// starts from `current_exe()` (isolation worker, confinement boot probe, compile child). It must cover every
/// marker `restactd::run` dispatches.
const HOST_MARKERS: [&str; 4] = [CHILD, "RESTACT_WORKER", "RESTACT_CONFINE_PROBE_CHILD", "RESTACT_COMPILE_CHILD"];

/// Cargo and nextest set this for the test binary they run. Every host this file starts, and every child a host
/// starts, gets a cleared environment without it, so a re-exec missing from `HOST_MARKERS` cannot become a second
/// driver and spawn more hosts.
const DRIVER_ENV: &str = "CARGO_MANIFEST_DIR";

/// Flags of libtest's command line that take a value in the next argument, so that value is not a cell filter.
const VALUE_FLAGS: [&str; 7] = ["--test-threads", "--format", "--skip", "--color", "--logfile", "--shuffle-seed", "-Z"];

fn main() -> std::process::ExitCode {
    if HOST_MARKERS.iter().any(|m| std::env::var_os(m).is_some()) {
        return match restactd::run(builder()) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(_) => std::process::ExitCode::FAILURE,
        };
    }
    if std::env::var_os(DRIVER_ENV).is_none() {
        eprintln!("native_forged_codes_2075: no host marker and not started by cargo or nextest; refusing to drive");
        return std::process::ExitCode::from(3);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    if flag("--list") {
        // nextest lists with `--list --format terse` and again with `--ignored`, where no cell is ignored.
        if !flag("--ignored") {
            for c in &CELLS {
                println!("{}: test", c.name);
            }
        }
        return std::process::ExitCode::SUCCESS;
    }
    // A cell name is a filter; with `--exact` it must match whole. Other flags are ignored.
    let filters: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| !a.starts_with('-') && !(*i > 0 && VALUE_FLAGS.contains(&args[i - 1].as_str())))
        .map(|(_, a)| a)
        .collect();
    let selected = |name: &str| filters.is_empty() || filters.iter().any(|f| if flag("--exact") { f.as_str() == name } else { name.contains(f.as_str()) });
    let mut failed = 0;
    for c in CELLS.iter().filter(|c| selected(c.name)) {
        let name = c.name;
        match std::panic::catch_unwind(|| probe(c)) {
            Ok(()) => println!("test {name} ... ok"),
            Err(e) => {
                failed += 1;
                let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                println!("test {name} ... FAILED\n{why}");
            }
        }
    }
    if failed == 0 {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

struct Host {
    child: std::process::Child,
    port: u16,
    _dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(isolated: bool) -> Host {
    let dir = private_tempdir::private_tempdir();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()))
        .env(CHILD, "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir.path().join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.path().join("cc"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if isolated {
        cmd.env("RESTACT_ISOLATION", "process").env("RESTACT_WORKER_CONFINEMENT", "best-effort");
    }
    let mut child = cmd.spawn().expect("spawn the embedding host");
    let (out, _t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let (err, _t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
    let port = bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    Host { child, port, _dir: dir }
}

/// Status, `Retry-After` and the body of one POST.
fn post(port: u16, path: &str) -> (u16, Option<String>, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(s, "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let retry = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("retry-after:").map(|v| v.trim().to_string()));
    (status, retry, body.to_string())
}

fn probe(c: &Cell) {
    let host = start(c.isolated);
    let (status, retry, body) = post(host.port, c.route);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("a problem body ({e}), status {status}: {body}"));
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let code = if v.get("restact_code").is_some() { field("restact_code") } else { field("code") };
    let detail = field("detail");
    let ctx = format!("{} (isolated={}): {body}", c.route, c.isolated);
    assert_eq!(status, c.want.status, "status of {ctx}");
    assert_eq!(code, c.want.code, "code of {ctx}");
    assert!(detail.contains(c.want.detail_has), "the detail names {:?}: {ctx}", c.want.detail_has);
    if c.want.status == 422 {
        assert_eq!(retry, None, "a refused forgery carries no Retry-After: {ctx}");
    }
}
