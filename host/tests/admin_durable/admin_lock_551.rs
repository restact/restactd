//! restact#551 / ADR-0125 D5: `POST /admin/reset` and a checkpoint never run at the same time.
//! Black-box: the real `restactd`, on both executor backends.
//!
//! TEST HOOK (in the `FsStore` live copy only, never the offline `checkpoint`/`restore` copies,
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
//! The same file pins the other D5 properties: the request timeout does not cut a checkpoint, the
//! copy outlives a client that gave up, a reset whose client went away still reseeds before the lock
//! frees, and an anonymous caller is refused 401 even while a reset holds the lock.
//!
//! Run with `cargo test -p restactd --test admin_durable -- admin_lock_551::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    child: KillOnDrop,
    base: String,
    stdout: Log,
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
    send_h(base, method, path, ctype, body, &[])
}

fn send_h(base: &str, method: &str, path: &str, ctype: &str, body: &[u8], headers: &[(&str, &str)]) -> (u16, String) {
    let mut b =
        ureq::http::Request::builder().method(method).uri(format!("{base}{path}")).header("Content-Type", ctype);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let r = b.body(body.to_vec()).unwrap();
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
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn");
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
            return Host { child, base, stdout, stderr };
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

/// Seeds `/act/blobby`. A host booted with a short request timeout can refuse the PUT with 504, or
/// 408 for a cut body, on a loaded machine; the PUT is idempotent, so either is retried for up to 30 s.
fn seed_blob(h: &Host) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let (st, body) = send(&h.base, "PUT", "/act/blobby", "application/octet-stream", &vec![7u8; 4096]);
        if (200..300).contains(&st) {
            return;
        }
        assert!(st == 408 || st == 504, "seeding a binary object: {st} {body}");
        assert!(Instant::now() < end, "seeding a binary object: still 408/504 after retrying for 30 s: {body}");
        std::thread::sleep(Duration::from_millis(100));
    }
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
    assert!(
        reset_body.to_lowercase().contains("checkpoint"),
        "the detail names the operation in progress: {reset_body}"
    );

    assert_eq!(cp_status, 200, "the checkpoint finishes: {cp_body}");
    let snap = only_snapshot(ckpt.path());
    let (code, err) = restore_into_fresh_dir(&snap);
    assert_eq!(code, 0, "the snapshot must verify (a reset must not strip blobs its index names): {err}");

    // The refused reset changed nothing: the object is still there.
    let (st, _) = send(&h.base, "GET", "/act/blobby", "application/json", b"");
    assert_eq!(st, 200, "a refused reset leaves the data in place");
}

fn reset_during_a_checkpoint_is_refused_and_the_snapshot_verifies_inprocess() {
    reset_during_checkpoint(INPROC);
}

fn reset_during_a_checkpoint_is_refused_and_the_snapshot_verifies_process_isolation() {
    reset_during_checkpoint(PROCESS);
}

/// Control (green now, must stay green): a checkpoint with no reset, parked and released,
/// produces a snapshot that restores. Proves the harness and the verification step work.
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

fn checkpoint_during_a_reset_is_refused_inprocess() {
    checkpoint_during_reset(INPROC);
}

fn checkpoint_during_a_reset_is_refused_process_isolation() {
    checkpoint_during_reset(PROCESS);
}

fn wait_for(file: &Path, h: &Host, what: &str) {
    let end = Instant::now() + Duration::from_secs(30);
    while !file.exists() {
        assert!(Instant::now() < end, "{what}\n{}", text(&h.stderr));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Snapshots named `checkpoint-*` in `ckpt`, waiting up to 30 s for at least one.
fn wait_for_snapshot(ckpt: &Path) -> PathBuf {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let snaps: Vec<PathBuf> = std::fs::read_dir(ckpt)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("checkpoint-"))
            .collect();
        if let Some(s) = snaps.first() {
            return s.clone();
        }
        assert!(Instant::now() < end, "no checkpoint-* directory appeared in {}", ckpt.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Poll `POST /admin/checkpoint` until it stops answering that a reset or checkpoint runs; returns that status.
fn checkpoint_until_not_busy(base: &str) -> u16 {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let (st, body) = send(base, "POST", "/admin/checkpoint", "application/json", b"{}");
        // Every route but the reset's own answers 503 from the clear until the wipe ends (ADR-0047).
        let wiping = st == 503 && body.contains("the host is being reset");
        if st != 409 && !wiping {
            return st;
        }
        assert!(wiping || body.contains("conflict"));
        assert!(Instant::now() < end, "the admin lock never freed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// D5: the request timeout does not apply to `POST /admin/checkpoint`: a copy parked past the
/// deadline still answers 200 with a snapshot that verifies.
fn checkpoint_outlives_request_timeout(backend: &[(&str, &str)]) {
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    let mut env: Vec<(&str, &str)> = backend.to_vec();
    env.push(("RESTACT_REQUEST_TIMEOUT_MS", "1000"));
    let h = boot(data.path(), ckpt.path(), pause.path(), &env);
    // The seed runs under the same 1 s deadline and retries a 408 or 504; only the checkpoint below is
    // meant to outlast the timeout.
    seed_blob(&h);
    let base = h.base.clone();
    let cp = std::thread::spawn(move || send(&base, "POST", "/admin/checkpoint", "application/json", b"{}"));
    wait_for(&pause.path().join("reached"), &h, "the checkpoint never reached the test pause");
    std::thread::sleep(Duration::from_millis(2200));
    std::fs::write(pause.path().join("release"), b"").unwrap();
    let (st, body) = cp.join().unwrap();
    assert_eq!(st, 200, "a checkpoint parked 2 s under a 1 s request timeout: {body}");
    let (code, err) = restore_into_fresh_dir(&only_snapshot(ckpt.path()));
    assert_eq!(code, 0, "{err}");
}

fn checkpoint_is_exempt_from_the_request_timeout_inprocess() {
    checkpoint_outlives_request_timeout(INPROC);
}

fn checkpoint_is_exempt_from_the_request_timeout_process_isolation() {
    checkpoint_outlives_request_timeout(PROCESS);
}

/// D5: the copy runs in a detached task that owns the lock. A client that gives up at 1 s does not
/// cancel it: a reset is still refused, the snapshot completes and verifies, and the lock frees.
fn checkpoint_survives_a_client_that_gave_up(backend: &[(&str, &str)]) {
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    let h = boot(data.path(), ckpt.path(), pause.path(), backend);
    seed_blob(&h);
    let base = h.base.clone();
    let cp = std::thread::spawn(move || {
        let short: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(1)))
            .http_status_as_error(false)
            .build()
            .into();
        let r = ureq::http::Request::builder()
            .method("POST")
            .uri(format!("{base}/admin/checkpoint"))
            .header("Content-Type", "application/json")
            .body(b"{}".to_vec())
            .unwrap();
        short.run(r).is_err()
    });
    wait_for(&pause.path().join("reached"), &h, "the checkpoint never reached the test pause");
    assert!(cp.join().unwrap(), "the client should have timed out while the copy was parked");
    let (st, body) = send(&h.base, "POST", "/admin/reset", "application/json", b"{}");
    assert_eq!(st, 409, "the abandoned checkpoint still holds the lock: {body}");
    assert!(body.to_lowercase().contains("checkpoint"), "{body}");
    std::fs::write(pause.path().join("release"), b"").unwrap();
    let snap = wait_for_snapshot(ckpt.path());
    let (code, err) = restore_into_fresh_dir(&snap);
    assert_eq!(code, 0, "the detached copy must finish a whole snapshot: {err}");
    assert_eq!(checkpoint_until_not_busy(&h.base), 200, "the lock frees once the copy is done");
}

fn checkpoint_survives_a_client_that_gave_up_inprocess() {
    checkpoint_survives_a_client_that_gave_up(INPROC);
}

fn checkpoint_survives_a_client_that_gave_up_process_isolation() {
    checkpoint_survives_a_client_that_gave_up(PROCESS);
}

/// How many times the host has run its seeding: one summary line on stdout per directory per run (ADR-0193 D12).
fn seed_runs(h: &Host) -> usize {
    text(&h.stdout).lines().filter(|l| l.starts_with("seed: ")).count()
}

/// D5: the reset is one task that owns the lock and the quiesce permits. A client that disconnects
/// while the wipe is parked does not strand a wiped store: the reseed runs, and the lock frees
/// only after it.
fn reset_whose_client_left_still_reseeds(backend: &[(&str, &str)]) {
    use std::io::Write;
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    let rpause = private_tempdir::private_tempdir();
    std::fs::write(pause.path().join("release"), b"").unwrap();
    let rp = rpause.path().to_str().unwrap().to_string();
    let mut env: Vec<(&str, &str)> = backend.to_vec();
    env.push(("RESTACT_TEST_RESET_PAUSE_DIR", &rp));
    // A bundle that needs no artifact: its summary line is the marker of each seeding run.
    let bundle = private_tempdir::private_tempdir();
    std::fs::write(
        bundle.path().join("restact-seed.json"),
        r#"{"restact_seed":1,"entries":[{"object":"marker/x","members":{"k":"v"},"optional":true}]}"#,
    )
    .unwrap();
    let dirs = bundle.path().to_str().unwrap().to_string();
    env.push(("RESTACT_SEED_DIRS", &dirs));
    let h = boot(data.path(), ckpt.path(), pause.path(), &env);
    // The summary line is written before the boot line, but the stdout reader is a separate thread: wait for it.
    let end = Instant::now() + Duration::from_secs(30);
    while seed_runs(&h) == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let boot_runs = seed_runs(&h);
    assert!(boot_runs >= 1, "the boot seeding leaves its summary line on stdout:\n{}", text(&h.stdout));

    let addr = h.base.trim_start_matches("http://").to_string();
    let mut s = std::net::TcpStream::connect(&addr).unwrap();
    s.write_all(b"POST /admin/reset HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}").unwrap();
    wait_for(&rpause.path().join("reached"), &h, "the reset never reached its pause");
    drop(s);
    std::thread::sleep(Duration::from_millis(500));

    let (st, body) = send(&h.base, "POST", "/admin/checkpoint", "application/json", b"{}");
    assert_eq!(st, 409, "the reset still holds the lock after its client left: {body}");
    std::fs::write(rpause.path().join("release"), b"").unwrap();
    let after = checkpoint_until_not_busy(&h.base);
    assert_eq!(after, 200);
    // The post-reset summary line is written by the host, but the stdout reader is a separate thread: wait for it.
    let end = Instant::now() + Duration::from_secs(30);
    while seed_runs(&h) <= boot_runs && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        seed_runs(&h),
        boot_runs + 1,
        "the lock freed before the post-reset seeding ran (a wiped, unseeded store):\n{}",
        text(&h.stdout)
    );
}

fn reset_whose_client_left_still_reseeds_inprocess() {
    reset_whose_client_left_still_reseeds(INPROC);
}

fn reset_whose_client_left_still_reseeds_process_isolation() {
    reset_whose_client_left_still_reseeds(PROCESS);
}

/// N8: auth runs before the lock, so an anonymous checkpoint is refused 401, not 409, while a
/// reset holds the lock.
fn anonymous_checkpoint_during_a_reset_is_401_not_409() {
    let data = private_tempdir::private_tempdir();
    let ckpt = private_tempdir::private_tempdir();
    let pause = private_tempdir::private_tempdir();
    let rpause = private_tempdir::private_tempdir();
    std::fs::write(pause.path().join("release"), b"").unwrap();
    let rp = rpause.path().to_str().unwrap().to_string();
    let env: Vec<(&str, &str)> =
        vec![("RESTACT_TEST_RESET_PAUSE_DIR", &rp), ("RESTACT_TRUSTED_IDENTITY_HEADER", "x-test-user")];
    let h = boot(data.path(), ckpt.path(), pause.path(), &env);
    let base = h.base.clone();
    let reset = std::thread::spawn(move || {
        send_h(&base, "POST", "/admin/reset", "application/json", b"{}", &[("x-test-user", "alice")])
    });
    wait_for(&rpause.path().join("reached"), &h, "the reset never reached its pause");
    let (st, body) = send(&h.base, "POST", "/admin/checkpoint", "application/json", b"{}");
    let (st_authed, body_authed) =
        send_h(&h.base, "POST", "/admin/checkpoint", "application/json", b"{}", &[("x-test-user", "alice")]);
    std::fs::write(rpause.path().join("release"), b"").unwrap();
    let (rst, rbody) = reset.join().unwrap();
    assert_eq!(st, 401, "anonymous checkpoint under auth while a reset runs: {body}");
    assert_eq!(st_authed, 409, "the authenticated caller sees the lock: {body_authed}");
    assert_eq!(rst, 200, "{rbody}");
}

#[test]
fn admin_lock_551_batch_01() {
    batch!(
        reset_during_a_checkpoint_is_refused_and_the_snapshot_verifies_inprocess,
        reset_during_a_checkpoint_is_refused_and_the_snapshot_verifies_process_isolation,
        control_parked_checkpoint_without_a_reset_verifies,
        checkpoint_during_a_reset_is_refused_inprocess,
    );
}

#[test]
fn admin_lock_551_batch_02() {
    batch!(
        checkpoint_during_a_reset_is_refused_process_isolation,
        checkpoint_is_exempt_from_the_request_timeout_inprocess,
        checkpoint_is_exempt_from_the_request_timeout_process_isolation,
        checkpoint_survives_a_client_that_gave_up_inprocess,
    );
}

#[test]
fn admin_lock_551_batch_03() {
    batch!(
        checkpoint_survives_a_client_that_gave_up_process_isolation,
        reset_whose_client_left_still_reseeds_inprocess,
        reset_whose_client_left_still_reseeds_process_isolation,
        anonymous_checkpoint_during_a_reset_is_401_not_409,
    );
}
