//! A native verb's `NativeCtx::block_on` runs its future on the default in-process backend, not only inside an
//! isolation worker (ADR-0052; restactd#2059).
//!
//! In-process verbs run on a `spawn_blocking` thread, where tokio sets the runtime handle, so a guard that
//! refuses whenever a handle exists never runs the future there. A plain test thread has no handle and hides it,
//! so these cells drive a native over HTTP on a real host, once per backend.
//!
//! A native verb needs an embedder `HostBuilder`, and an isolation worker is a re-exec of the same binary, so
//! this target has its own `main` (`harness = false`): run as the host when `NATIVE_BLOCK_ON_CHILD` or
//! `RESTACT_WORKER` is set, otherwise as the driver that spawns itself once per backend.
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

fn main() -> std::process::ExitCode {
    if std::env::var(CHILD).is_ok() || std::env::var("RESTACT_WORKER").is_ok() {
        return match restactd::run(builder()) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(_) => std::process::ExitCode::FAILURE,
        };
    }
    let mut failed = 0;
    for (name, isolated) in [
        ("a_native_block_on_runs_its_future_on_the_in_process_backend", false),
        ("a_native_block_on_runs_its_future_under_process_isolation", true),
    ] {
        match std::panic::catch_unwind(|| probe(isolated)) {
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
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env(CHILD, "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir.path().join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.path().join("cc"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if isolated {
        cmd.env("RESTACT_ISOLATION", "process").env("RESTACT_WORKER_CONFINEMENT", "off");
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
