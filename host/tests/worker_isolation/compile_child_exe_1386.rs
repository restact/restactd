//! `HostBuilder::compile_child_exe` (ADR-0164 D1): the binary re-executed for the compile child is the one the
//! builder names, for the boot probe and every compile alike. A binary that never answers the probe refuses boot;
//! the stock `restactd` boots. The test re-executes itself as the embedding host, which cannot be its own child.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restactd::HostBuilder;

use crate::bound_port;
use bound_port::wait_for_bound_port;

/// The child half: not a test unless `CHILD_EXE_PICK` is set.
#[test]
fn host_child() {
    let exe = match std::env::var("CHILD_EXE_PICK").as_deref() {
        Ok("stock") => env!("CARGO_BIN_EXE_restactd"),
        Ok("mute") => "/bin/true",
        Ok("missing") => "/nonexistent/restactd",
        Ok("relative") => "no-such-restactd",
        _ => return,
    };
    if let Err(e) = restactd::run(HostBuilder::new().compile_child_exe(exe)) {
        let _code: std::process::ExitCode = e.into();
        std::process::exit(1);
    }
}

type Log = Arc<Mutex<Vec<u8>>>;
fn drain(mut s: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            l2.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    (log, h)
}

fn spawn(pick: &str) -> KillOnDrop {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "compile_child_exe_1386::host_child", "--nocapture", "--test-threads=1"])
        .env("CHILD_EXE_PICK", pick)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_WORKER")
        .env_remove("RESTACT_COMPILE_CHILD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .expect("spawn the embedding host")
}

fn a_named_binary_that_never_answers_the_probe_refuses_boot() {
    if std::env::var("CHILD_EXE_PICK").is_ok() {
        return;
    }
    let out = spawn("mute").wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "refused, exit 1; stderr: {err}");
    assert!(err.contains("compile child probe failed (no answer)"), "the probe's own refusal; stderr: {err}");
}

fn the_stock_binary_named_as_the_compile_child_boots() {
    if std::env::var("CHILD_EXE_PICK").is_ok() {
        return;
    }
    let mut child = spawn("stock");
    let (out, t1) = drain(child.stdout.take().unwrap());
    let (err, t2) = drain(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    let _ = child.kill();
    let _ = child.wait();
    let _ = t1.join();
    let _ = t2.join();
    let log = String::from_utf8_lossy(&err.lock().unwrap()).into_owned();
    assert!(port > 0, "bound a port; stderr: {log}");
    assert!(log.contains("compile ceiling: memory="), "the probe passed and the ceiling line followed; stderr: {log}");
}

fn a_missing_or_relative_unresolvable_path_refuses_boot_naming_it() {
    if std::env::var("CHILD_EXE_PICK").is_ok() {
        return;
    }
    for (pick, named) in [("missing", "/nonexistent/restactd"), ("relative", "no-such-restactd")] {
        let out = spawn(pick).wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "[{pick}] refused, exit 1; stderr: {err}");
        assert!(
            err.contains("fatal:") && err.contains(named),
            "[{pick}] one fatal line naming the path; stderr: {err}"
        );
    }
}

#[test]
fn compile_child_exe_1386_batch_01() {
    batch!(a_named_binary_that_never_answers_the_probe_refuses_boot, the_stock_binary_named_as_the_compile_child_boots,);
}

#[test]
fn compile_child_exe_1386_batch_02() {
    batch!(a_missing_or_relative_unresolvable_path_refuses_boot_naming_it,);
}
