//! restact#551 / ADR-0125 D5: `POST /admin/reset` and a checkpoint never run at the same time.
//! Black-box: the real `restactd`, on both executor backends.
//!
//! TEST HOOK (the implementer builds exactly this, in `copy_store_root` / the `FsStore` live copy,
//! compiled only into debug or test builds): when `RESTACT_TEST_CHECKPOINT_PAUSE_DIR=<dir>` is set,
//! the live copy, after it has copied the index files and `state/` and BEFORE it copies `blobs/`,
//! (1) creates the file `<dir>/reached`, then (2) polls every 20 ms until `<dir>/release` exists
//! (giving up after 60 s and carrying on). Unset, nothing changes.
//!
//! The case: store a binary object (a blob), start a checkpoint that parks at the hook, fire
//! `POST /admin/reset` while it is parked, release the checkpoint. Without the lock the reset wipes
//! the blob after the index copy named it and the snapshot fails verification. With it the reset is
//! refused with 409 `conflict` (D5: refused, never queued) and the snapshot restores cleanly.
//!
//! "Restores cleanly" is checked with `restactd restore --from`, which runs `verify_store_root`
//! and refuses a snapshot that fails it.
//!
//! Run with `cargo test -p restactd --test admin_lock_551`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROCESS: &[(&str, &str)] = &[("RESTACT_ISOLATION", "process")];
const INPROC: &[(&str, &str)] = &[];

type Log = Arc<Mutex<Vec<u8>>>;

fn drain(mut s: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => l2.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Host {
    child: Child,
    base: String,
    stderr: Log,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn send(base: &str, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
    let r = ureq::http::Request::builder()
        .method(method)
        .uri(format!("{base}{path}"))
        .header("Content-Type", ctype)
        .body(body.to_vec())
        .unwrap();
    let mut resp = agent().run(r).expect("request");
    (resp.status().as_u16(), resp.body_mut().read_to_string().unwrap_or_default())
}

fn boot(data: &Path, ckpt: &Path, pause: &Path, backend: &[(&str, &str)]) -> Host {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in ["RESTACT_DATABASE_URL", "RESTACT_ISOLATION", "RESTACT_JWT_SECRET", "RESTACT_CHECKPOINT_INTERVAL_SECS"] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env("RESTACT_CHECKPOINT_DIR", ckpt)
        .env("RESTACT_ADMIN_CHECKPOINT", "public")
        .env("RESTACT_ADMIN_RESET", "public")
        .env("RESTACT_TEST_CHECKPOINT_PAUSE_DIR", pause);
    for (k, v) in backend {
        c.env(k, v);
    }
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn");
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(line) = text(&stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
            let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let h = Instant::now() + Duration::from_secs(30);
            while ureq::get(&format!("{base}/healthz")).call().is_err() {
                assert!(Instant::now() < h, "never healthy");
                std::thread::sleep(Duration::from_millis(30));
            }
            return Host { child, base, stderr };
        }
        assert!(child.try_wait().unwrap().is_none(), "host exited at boot:\n{}", text(&stderr));
        assert!(Instant::now() < end, "host never booted");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn restore_into_fresh_dir(snapshot: &Path) -> (i32, String) {
    let fresh = private_tempdir::private_tempdir();
    let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .args(["restore", "--from", snapshot.to_str().unwrap()])
        .env("RESTACT_DATA_DIR", fresh.path())
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_ISOLATION")
        .output()
        .expect("run restore");
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn only_snapshot(ckpt: &Path) -> PathBuf {
    let snaps: Vec<PathBuf> = std::fs::read_dir(ckpt)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("checkpoint-"))
        .collect();
    assert_eq!(snaps.len(), 1, "expected exactly one snapshot in {}: {snaps:?}", ckpt.display());
    snaps[0].clone()
}

fn seed_blob(h: &Host) {
    let (st, body) = send(&h.base, "PUT", "/v1/blobby", "application/octet-stream", &vec![7u8; 4096]);
    assert!((200..300).contains(&st), "seeding a binary object: {st} {body}");
}

fn reset_during_checkpoint(backend: &[(&str, &str)]) {
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    let h = boot(data.path(), ckpt.path(), pause.path(), backend);
    seed_blob(&h);

    let base = h.base.clone();
    let cp = std::thread::spawn(move || send(&base, "POST", "/admin/checkpoint", "application/json", b"{}"));

    // The intercept must have fired, or this is not testing the window it claims to.
    let reached = pause.path().join("reached");
    let end = Instant::now() + Duration::from_secs(30);
    while !reached.exists() {
        assert!(
            Instant::now() < end,
            "the checkpoint never reached the test pause (RESTACT_TEST_CHECKPOINT_PAUSE_DIR hook missing?)\n{}",
            text(&h.stderr)
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (reset_status, reset_body) = send(&h.base, "POST", "/admin/reset", "application/json", b"{}");

    std::fs::write(pause.path().join("release"), b"").unwrap();
    let (cp_status, cp_body) = cp.join().unwrap();

    // D5: a reset that finds a checkpoint running is refused, never queued.
    assert_eq!(reset_status, 409, "reset during a checkpoint: {reset_body}");
    assert!(reset_body.contains("conflict"), "problem type `conflict`: {reset_body}");
    assert!(reset_body.to_lowercase().contains("checkpoint"), "the detail names the operation in progress: {reset_body}");

    assert_eq!(cp_status, 200, "the checkpoint finishes: {cp_body}");
    let snap = only_snapshot(ckpt.path());
    let (code, err) = restore_into_fresh_dir(&snap);
    assert_eq!(code, 0, "the snapshot must verify (a reset must not strip blobs its index names): {err}");

    // The refused reset changed nothing: the object is still there.
    let (st, _) = send(&h.base, "GET", "/v1/blobby", "application/json", b"");
    assert_eq!(st, 200, "a refused reset leaves the data in place");
}

#[test]
fn reset_during_a_checkpoint_is_refused_and_the_snapshot_verifies_inprocess() {
    reset_during_checkpoint(INPROC);
}

#[test]
fn reset_during_a_checkpoint_is_refused_and_the_snapshot_verifies_process_isolation() {
    reset_during_checkpoint(PROCESS);
}

/// Control (green now, must stay green): a checkpoint with no reset, parked and released,
/// produces a snapshot that restores. Proves the harness and the verification step work.
#[test]
fn control_parked_checkpoint_without_a_reset_verifies() {
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    // Releasing up front makes the hook (once built) pass straight through; before it exists
    // nothing waits either.
    std::fs::write(pause.path().join("release"), b"").unwrap();
    let h = boot(data.path(), ckpt.path(), pause.path(), INPROC);
    seed_blob(&h);
    let (st, body) = send(&h.base, "POST", "/admin/checkpoint", "application/json", b"{}");
    assert_eq!(st, 200, "{body}");
    let (code, err) = restore_into_fresh_dir(&only_snapshot(ckpt.path()));
    assert_eq!(code, 0, "{err}");
}

/// D5, the other order: a checkpoint that finds a reset running is refused 409 `conflict` naming
/// the reset, and the reset still completes. `RESTACT_TEST_RESET_PAUSE_DIR` parks the reset after
/// it took the lock (same debug-only hook shape as the checkpoint one).
fn checkpoint_during_reset(backend: &[(&str, &str)]) {
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    let rpause = private_tempdir::private_tempdir();
    // Releasing the checkpoint hook up front: this test never parks a checkpoint.
    std::fs::write(pause.path().join("release"), b"").unwrap();
    let rp = rpause.path().to_str().unwrap().to_string();
    let mut env: Vec<(&str, &str)> = backend.to_vec();
    env.push(("RESTACT_TEST_RESET_PAUSE_DIR", &rp));
    let h = boot(data.path(), ckpt.path(), pause.path(), &env);
    seed_blob(&h);

    let base = h.base.clone();
    let reset = std::thread::spawn(move || send(&base, "POST", "/admin/reset", "application/json", b"{}"));
    let reached = rpause.path().join("reached");
    let end = Instant::now() + Duration::from_secs(30);
    while !reached.exists() {
        assert!(Instant::now() < end, "the reset never reached its pause\n{}", text(&h.stderr));
        std::thread::sleep(Duration::from_millis(20));
    }
    let (st, body) = send(&h.base, "POST", "/admin/checkpoint", "application/json", b"{}");
    std::fs::write(rpause.path().join("release"), b"").unwrap();
    let (rst, rbody) = reset.join().unwrap();

    assert_eq!(st, 409, "checkpoint during a reset: {body}");
    assert!(body.contains("conflict"), "{body}");
    assert!(body.to_lowercase().contains("reset"), "the detail names the reset: {body}");
    assert_eq!(rst, 200, "the reset finishes: {rbody}");
    let snaps = std::fs::read_dir(ckpt.path()).unwrap().flatten().count();
    assert_eq!(snaps, 0, "the refused checkpoint left nothing behind");
}

#[test]
fn checkpoint_during_a_reset_is_refused_inprocess() {
    checkpoint_during_reset(INPROC);
}

#[test]
fn checkpoint_during_a_reset_is_refused_process_isolation() {
    checkpoint_during_reset(PROCESS);
}
