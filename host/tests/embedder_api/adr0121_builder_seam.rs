//! The embedder seam of the reserved-subject rule: a subject prefix reserved through
//! `HostBuilder::reserve_subject_prefix` is enforced by the booted host, and a bad
//! builder entry stops the host at boot. The test re-executes itself as the embedding
//! host (the `adr0109_actor_native.rs` pattern): the child runs
//! `restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).reserve_subject_prefix(<env>))`.
//!
//! Run with `umask 022 && cargo test -p restactd --test embedder_api -- adr0121_builder_seam::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::drained;
use restactd::HostBuilder;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

const SECRET: &str = "adr0121-builder-seam-secret-padding-32bytes";

/// The child half: not a test unless `SEAM_CHILD=1`; the prefix comes from `SEAM_PREFIX`.
#[test]
fn host_child() {
    if std::env::var("SEAM_CHILD").as_deref() != Ok("1") {
        return;
    }
    let prefix = std::env::var("SEAM_PREFIX").unwrap_or_default();
    restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).reserve_subject_prefix(prefix))
        .expect("host run");
}

type Log = Arc<Mutex<Vec<u8>>>;

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

fn spawn_child(prefix: &str) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "adr0121_builder_seam::host_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("SEAM_CHILD", "1")
        .env("SEAM_PREFIX", prefix)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_JWT_SECRET", SECRET)
        .env("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Forwarded-User")
        .env("RESTACT_EXTERNAL_SUBJECT_ALLOW", "colon")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_RESERVED_SUBJECT_PREFIXES")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    (cmd.spawn_owned().expect("spawn child host"), warm)
}

fn put(port: u16, path: &str, subject: &str) -> u16 {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let body = r#"{"k":"v"}"#;
    write!(
        s,
        "PUT {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nX-Forwarded-User: {subject}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// A prefix reserved on the builder refuses that namespace from the trusted header even
/// with the colon rule relaxed, and leaves other colon subjects served.
fn a_builder_reserved_prefix_is_enforced_by_the_booted_host() {
    if std::env::var("SEAM_CHILD").as_deref() == Ok("1") {
        return;
    }
    let (mut child, warm) = spawn_child("agent:");
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&text(&out));
    let refused = put(port, "/act/seam/a", "agent:ws:slug");
    let served = put(port, "/act/seam/b", "repo:x");
    let _ = child.kill();
    let _ = child.wait();
    drained::finish(&mut err_reader, &err, "stderr");
    assert_eq!(refused, 401, "the builder-reserved prefix must be refused; stderr:\n{}", text(&err));
    assert_eq!(served, 201, "a colon subject outside the prefix is served; stderr:\n{}", text(&err));
}

/// An empty builder prefix would reserve every subject; it stops the host at boot with
/// a `fatal:` line that names the builder method.
fn an_empty_builder_prefix_is_a_boot_error() {
    if std::env::var("SEAM_CHILD").as_deref() == Ok("1") {
        return;
    }
    let (mut child, _first_compile) = spawn_child("");
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    let (o, e) = (text(&out), text(&err));
    let st = status.unwrap_or_else(|| panic!("the host booted instead of refusing; stdout:\n{o}\nstderr:\n{e}"));
    assert!(!st.success(), "exit status {st}; stderr:\n{e}");
    assert!(
        e.lines().any(|l| l.contains("fatal:") && l.contains("HostBuilder::reserve_subject_prefix")),
        "want a `fatal:` line naming HostBuilder::reserve_subject_prefix; stderr:\n{e}"
    );
}

/// A reservation variable that is not valid Unicode stops the host at boot, naming the
/// variable, rather than being read as unset (which would drop every prefix).
fn a_non_unicode_reservation_variable_is_a_boot_error() {
    use std::os::unix::ffi::OsStrExt;
    if std::env::var("SEAM_CHILD").as_deref() == Ok("1") {
        return;
    }
    for var in ["RESTACT_RESERVED_SUBJECT_PREFIXES", "RESTACT_EXTERNAL_SUBJECT_ALLOW"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_JWT_SECRET", SECRET)
            .env_remove("RESTACT_DATABASE_URL")
            .env_remove("RESTACT_DATA_DIR")
            .env(var, std::ffi::OsStr::from_bytes(b"agent:\xff"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let _first_compile = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn");
        let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
        let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut status = None;
        while Instant::now() < deadline {
            if let Ok(Some(st)) = child.try_wait() {
                status = Some(st);
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        if status.is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        drained::finish(&mut out_reader, &out, "stdout");
        drained::finish(&mut err_reader, &err, "stderr");
        let e = text(&err);
        let st = status.unwrap_or_else(|| panic!("{var}: the host booted instead of refusing; stderr:\n{e}"));
        assert!(!st.success(), "{var}: exit status {st}");
        assert!(
            e.lines().any(|l| l.contains("fatal:") && l.contains(var)),
            "{var}: want a fatal line naming it; stderr:\n{e}"
        );
    }
}

#[test]
fn adr0121_builder_seam_batch_01() {
    batch!(a_builder_reserved_prefix_is_enforced_by_the_booted_host, an_empty_builder_prefix_is_a_boot_error,);
}

#[test]
fn adr0121_builder_seam_batch_02() {
    batch!(a_non_unicode_reservation_variable_is_a_boot_error,);
}
