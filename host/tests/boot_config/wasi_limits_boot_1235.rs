//! restact#1235: a set-but-unusable WASI allocation or table-element setting refuses boot and names the
//! variable. Spawns the REAL `restactd` binary.
//!
//! Run with `cargo test -p restactd --test boot_config -- wasi_limits_boot_1235::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

const VARS: [&str; 6] = [
    "RESTACT_WASI_MAX_RANDOM_BYTES",
    "RESTACT_WASI_MAX_HANDLES",
    "RESTACT_WASI_MAX_POLL_LIST",
    "RESTACT_WASI_MAX_STREAM_WRITE_BYTES",
    "RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES",
    "RESTACT_WASM_MAX_TABLE_ELEMENTS",
];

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
    assert!(!status.success(), "{var}={value:?} must exit non-zero; stderr:\n{e}");
    assert!(e.contains(var), "stderr must name {var}; stderr:\n{e}");
}

fn an_unusable_handle_cap_refuses_boot_and_names_the_variable() {
    for bad in ["0", "1", "-1", "abc", "10k", " 5"] {
        assert_refuses_boot("RESTACT_WASI_MAX_HANDLES", bad);
    }
}

/// The runner draws a 56-byte hash key from wasi:random, so a cap under 56 would trap every JS verb. The floor is
/// 256 (getentropy's chunk size, kept as margin), and boot refuses anything lower.
fn a_random_cap_below_256_refuses_boot() {
    for bad in ["255", "56", "1"] {
        assert_refuses_boot("RESTACT_WASI_MAX_RANDOM_BYTES", bad);
    }
}

fn a_random_cap_of_256_boots() {
    let data = private_tempdir::private_tempdir();
    let mut child = spawn(data.path(), &[("RESTACT_WASI_MAX_RANDOM_BYTES", "256")]);
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, _err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
}

fn zero_refuses_boot_for_every_setting() {
    for var in VARS {
        assert_refuses_boot(var, "0");
    }
}

fn a_write_cap_above_its_ceiling_refuses_boot() {
    assert_refuses_boot("RESTACT_WASI_MAX_STREAM_WRITE_BYTES", "65537");
    assert_refuses_boot("RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES", "4097");
}

fn usable_values_boot() {
    let data = private_tempdir::private_tempdir();
    let env: Vec<(&str, &str)> = vec![
        ("RESTACT_WASI_MAX_RANDOM_BYTES", "1024"),
        ("RESTACT_WASI_MAX_HANDLES", "2"),
        ("RESTACT_WASI_MAX_POLL_LIST", "1"),
        ("RESTACT_WASI_MAX_STREAM_WRITE_BYTES", "65536"),
        ("RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES", "4096"),
        ("RESTACT_WASM_MAX_TABLE_ELEMENTS", "5000"),
    ];
    let mut child = spawn(data.path(), &env);
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, _err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let _port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn wasi_limits_boot_1235_batch_01() {
    batch!(
        an_unusable_handle_cap_refuses_boot_and_names_the_variable,
        a_random_cap_below_256_refuses_boot,
        a_random_cap_of_256_boots,
        zero_refuses_boot_for_every_setting,
    );
}

#[test]
fn wasi_limits_boot_1235_batch_02() {
    batch!(a_write_cap_above_its_ceiling_refuses_boot, usable_values_boot,);
}
