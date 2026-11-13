//! restact#508 / ADR-0125 D1: an embedder (`restactd::run(HostBuilder)`) that keeps
//! `RESTACT_DATA_DIR` set locks the directory like the binary does. Same re-exec shape as
//! `custom_route_embedding.rs`: the test runs itself as the embedding host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use restactd::HostBuilder;

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

/// The child half: not a test unless `EMBED_LOCK_CHILD=1`.
#[test]
fn host_child() {
    if std::env::var("EMBED_LOCK_CHILD").as_deref() != Ok("1") {
        return;
    }
    // The mapping the docs give an embedder: the library already logged the refusal, so the
    // child prints nothing more and exits 1.
    if let Err(e) = restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd"))) {
        let _code: std::process::ExitCode = e.into();
        std::process::exit(1);
    }
}

type Log = Arc<Mutex<Vec<u8>>>;
fn drain(mut s: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            l2.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    log
}

struct Embedded {
    child: Child,
    out: Log,
    err: Log,
}
impl Drop for Embedded {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn txt(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

fn spawn_child(dir: &std::path::Path) -> Embedded {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "host_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("EMBED_LOCK_CHILD", "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir)
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn embedded host");
    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    Embedded { child, out, err }
}

#[test]
fn embedder_with_a_data_dir_takes_the_lock_and_a_second_instance_is_refused() {
    if std::env::var("EMBED_LOCK_CHILD").as_deref() == Ok("1") {
        return;
    }
    let d = private_tempdir::private_tempdir();
    let mut a = spawn_child(d.path());
    let deadline = Instant::now() + Duration::from_secs(90);
    while !txt(&a.out).contains("REST:ACT host on http://") {
        assert!(
            a.child.try_wait().unwrap().is_none(),
            "first embedder exited:\n{}",
            txt(&a.err)
        );
        assert!(Instant::now() < deadline, "first embedder never booted");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut b = spawn_child(d.path());
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(s) = b.child.try_wait().unwrap() {
            break s;
        }
        assert!(
            !txt(&b.out).contains("REST:ACT host on http://"),
            "a second embedder BOOTED on the same data directory; expected exit 1 with a busy line"
        );
        assert!(
            Instant::now() < deadline,
            "second embedder neither booted nor exited"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    std::thread::sleep(Duration::from_millis(100));
    let err = txt(&b.err);
    assert_eq!(
        status.code(),
        Some(1),
        "second embedder: expected exit 1; stderr:\n{err}"
    );
    assert!(err.contains("is in use"), "busy line expected: {err}");
    assert!(
        err.contains(&a.child.id().to_string()),
        "busy line names pid {}: {err}",
        a.child.id()
    );
}
