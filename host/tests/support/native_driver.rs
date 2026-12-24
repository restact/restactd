//! The driver half of a native-verb black-box target (`harness = false`), shared by `#[path]`.
//!
//! A native verb needs an embedder `HostBuilder`, and an isolation worker is a re-exec of the same binary, so such
//! a target has its own `main`: run as the host under any host re-exec marker (`HOST_MARKERS`), as the driver that
//! spawns itself once per cell only when cargo or nextest started it, and otherwise refuse. The driver speaks
//! enough of libtest's command line for nextest: `--list` names the cells, `<name> --exact` runs one.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use restactd::HostBuilder;

// The including target declares `private_tempdir` and `bound_port` at its crate root, where `bound_port` expects them.
use crate::{bound_port, private_tempdir};

/// The markers under which a binary is a re-exec of a host besides its own driver child: every child a host starts
/// from `current_exe()` (isolation worker, confinement boot probe, compile child). Together with the driver's
/// child marker it must cover every marker `restactd::run` dispatches.
const HOST_MARKERS: [&str; 3] = ["RESTACT_WORKER", "RESTACT_CONFINE_PROBE_CHILD", "RESTACT_COMPILE_CHILD"];

/// Cargo and nextest set this for the test binary they run. Every host a target starts, and every child a host
/// starts, gets a cleared environment without it, so a re-exec missing from `HOST_MARKERS` cannot become a second
/// driver and spawn more hosts.
const DRIVER_ENV: &str = "CARGO_MANIFEST_DIR";

/// Flags of libtest's command line that take a value in the next argument, so that value is not a cell filter.
const VALUE_FLAGS: [&str; 7] = ["--test-threads", "--format", "--skip", "--color", "--logfile", "--shuffle-seed", "-Z"];

/// Run the target: as a host (`builder()`) under a re-exec marker, else as the driver that runs `run(cell)` for each
/// selected cell name. `child` is the marker the driver's own host child carries.
pub fn drive(
    label: &str,
    child: &'static str,
    cells: &[&'static str],
    builder: fn() -> HostBuilder,
    run: &dyn Fn(&'static str),
) -> std::process::ExitCode {
    if std::env::var_os(child).is_some() || HOST_MARKERS.iter().any(|m| std::env::var_os(m).is_some()) {
        return match restactd::run(builder()) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(_) => std::process::ExitCode::FAILURE,
        };
    }
    if std::env::var_os(DRIVER_ENV).is_none() {
        eprintln!("{label}: no host marker and not started by cargo or nextest; refusing to drive");
        return std::process::ExitCode::from(3);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    if flag("--list") {
        // nextest lists with `--list --format terse` and again with `--ignored`, where no cell is ignored.
        if !flag("--ignored") {
            for name in cells {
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
    let selected = |name: &str| {
        filters.is_empty()
            || filters.iter().any(|f| if flag("--exact") { f.as_str() == name } else { name.contains(f.as_str()) })
    };
    let mut failed = 0;
    for name in cells.iter().copied().filter(|n| selected(n)) {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(name))) {
            Ok(()) => println!("test {name} ... ok"),
            Err(e) => {
                failed += 1;
                let why = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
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

pub struct Host {
    child: KillOnDrop,
    pub port: u16,
    _dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the host as a child of this binary, marked `child`, with `env` added to its cleared environment.
pub fn start(child_marker: &str, isolated: bool, env: &[(&str, &str)]) -> Host {
    let dir = private_tempdir::private_tempdir();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()))
        .env(child_marker, "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir.path().join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.path().join("cc"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    if isolated {
        cmd.env("RESTACT_ISOLATION", "process").env("RESTACT_WORKER_CONFINEMENT", "best-effort");
    }
    let mut child = cmd.spawn_owned().expect("spawn the embedding host");
    let (out, _t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let (err, _t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
    let port = bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    Host { child, port, _dir: dir }
}

/// Status, `Retry-After` and the body of one POST.
pub fn post(port: u16, path: &str) -> (u16, Option<String>, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(s, "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let retry =
        head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("retry-after:").map(|v| v.trim().to_string()));
    (status, retry, body.to_string())
}
