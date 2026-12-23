//! A set-but-unusable `RESTACT_MAX_COMPONENT_FUNCTIONS` refuses boot and names the variable; a usable
//! value boots. Spawns the REAL `restactd` binary, so the check is on the process, not on a parser.
//!
//! Run with `cargo test -p restactd --test boot_config -- component_function_cap_boot_1354::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::bound_port;
use bound_port::wait_for_bound_port;

use drained::Log;

const VAR: &str = "RESTACT_MAX_COMPONENT_FUNCTIONS";
const VARS: [&str; 1] = [VAR];

fn spawn(data: &std::path::Path, env: &[(&str, &str)]) -> KillOnDrop {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in VARS.iter().chain(["RESTACT_JWT_SECRET", "RESTACT_DATABASE_URL"].iter()) {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data);
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd")
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

/// Boot with `var=value`; assert it exits non-zero by itself and names `var` on stderr.
fn assert_refuses_boot(var: &str, value: &str) {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), &[(var, value)]);
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    let e = text(&err);
    let status = status.unwrap_or_else(|| panic!("{var}={value:?} must refuse boot, not serve; stderr:\n{e}"));
    assert_eq!(status.code(), Some(1), "{var}={value:?} must exit 1; stderr:\n{e}");
    assert!(e.contains(&format!("fatal: {var}")), "stderr must carry one `fatal: {var}` line; stderr:\n{e}");
}

fn an_unusable_function_cap_refuses_boot_and_names_the_variable() {
    // Empty, zero, non-integer, signed or padded, and above wasmparser's 1,000,000 per-module bound.
    for bad in
        ["", "0", "abc", "-1", "+5", " 5", "5 ", "1.5", "1e4", "10k", "0x10", "1000001", "99999999999999999999999999"]
    {
        assert_refuses_boot(VAR, bad);
    }
}

fn usable_function_caps_boot() {
    for ok in ["1", "100", "1000000"] {
        let data = private_tempdir::private_tempdir();
        let mut child = spawn(data.path(), &[(VAR, ok)]);
        let (out, _out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
        let (err, _err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
        let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn unset_boots_on_the_default() {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), &[]);
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, _err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn component_function_cap_boot_1354_batch_01() {
    batch!(
        an_unusable_function_cap_refuses_boot_and_names_the_variable,
        usable_function_caps_boot,
        unset_boots_on_the_default,
    );
}
