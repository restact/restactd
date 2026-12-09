//! A native verb's `NativeCtx::block_on` returns its future's output on the default in-process backend and
//! under process isolation (ADR-0052; restactd#2059): a plain value and a timer, over HTTP on a real host.
//!
//! A native verb needs an embedder `HostBuilder`, and an isolation worker is a re-exec of the same binary, so
//! this target has its own `main` (`harness = false`): run as the host under any host re-exec marker
//! (`HOST_MARKERS`), as the driver that spawns itself once per backend only when cargo or nextest started it,
//! and otherwise refuse. The driver speaks
//! enough of libtest's command line for nextest: `--list` names the cells, `<name> --exact` runs one.
//!
//! Run with `cargo test -p restactd --test native_block_on_2059`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/bound_port.rs"]
mod bound_port;

const CHILD: &str = "NATIVE_BLOCK_ON_CHILD";

const CELLS: [(&str, bool); 2] = [
    ("a_native_block_on_runs_its_future_on_the_in_process_backend", false),
    ("a_native_block_on_runs_its_future_under_process_isolation", true),
];

fn builder() -> HostBuilder {
    let spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_native_verb(
        "natblock:probe",
        spec,
        Arc::new(|ctx: &mut NativeCtx| {
            // A bare value, and one that needs the runtime's timer driver, so a runtime built without it fails too.
            let plain = ctx.block_on(async { 42 });
            let timed = ctx.block_on(async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                7
            });
            Ok(serde_json::to_vec(&serde_json::json!({ "plain": plain, "timed": timed })).unwrap_or_default())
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
        eprintln!("native_block_on_2059: no host marker and not started by cargo or nextest; refusing to drive");
        return std::process::ExitCode::from(3);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    if flag("--list") {
        // nextest lists with `--list --format terse` and again with `--ignored`, where no cell is ignored.
        if !flag("--ignored") {
            for (name, _) in CELLS {
                println!("{name}: test");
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
    for (name, isolated) in CELLS.iter().filter(|(n, _)| selected(n)) {
        match std::panic::catch_unwind(|| probe(*isolated)) {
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

fn post(port: u16, path: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(s, "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

/// The verb answers 200, and both futures ran: the bound is on the answer the handler read back, not the status.
fn probe(isolated: bool) {
    let host = start(isolated);
    let (status, body) = post(host.port, "/v1/natblock:probe");
    assert_eq!(status, 200, "the native verb answers: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("a JSON body ({e}): {body}"));
    assert_eq!(v["plain"], 42, "block_on(async {{ 42 }}) returned Some(42) (backend isolated={isolated}): {body}");
    assert_eq!(v["timed"], 7, "block_on drove a timer (backend isolated={isolated}): {body}");
}
