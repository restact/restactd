//! The API root is `/act` and nothing else (restact/restactd#2251): the old root `/v1` is an
//! unrouted path, so every method and shape under it answers what any other unrouted path answers,
//! while `GET /act` answers.
//!
//! Run with `cargo test -p restactd --test protocol_misc -- old_api_root_2251::`.

use crate::bound_port;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bound_port::wait_for_bound_port;

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn drain(mut stream: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

struct HostProc {
    child: KillOnDrop,
    base: String,
    _data: tempfile::TempDir,
}

impl HostProc {
    /// A default host: no authentication, a fresh data dir, nothing seeded.
    fn start() -> Self {
        let data = private_tempdir::private_tempdir();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data.path())
            .env_remove("RESTACT_JWT_SECRET")
            .env_remove("RESTACT_SEED_DIRS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let out = drain(child.stdout.take().expect("piped stdout"));
        let log = drain(child.stderr.take().expect("piped stderr"));
        let port = wait_for_bound_port(&mut child, &out, &log, Duration::from_secs(45));
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + Duration::from_secs(45);
        while http().get(&format!("{base}/healthz")).call().is_err() {
            assert!(Instant::now() < deadline, "restactd did not become healthy in time");
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, base, _data: data }
    }

    fn send(&self, method: &str, path: &str) -> (u16, Option<String>, String) {
        let req = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .body(())
            .expect("request");
        let resp = http().run(req).unwrap_or_else(|e| panic!("{method} {path} failed: {e}"));
        let status = resp.status().as_u16();
        let ctype = resp.headers().get("content-type").map(|v| v.to_str().unwrap().to_string());
        (status, ctype, resp.into_body().read_to_string().unwrap_or_default())
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Each old-root request answers exactly what the same method answers on a sibling path that was
/// never a root: same status, same content type, same body once the echoed path is normalised.
fn the_old_root_answers_like_any_unrouted_path() {
    let host = HostProc::start();

    // Control: the new root is served, so the 404s below are not a dead host.
    let (status, _, body) = host.send("GET", "/act");
    assert_eq!(status, 200, "GET /act answers; body: {body}");

    let cases = [
        ("GET", ""),
        ("GET", "/modules"),
        ("GET", "/anything"),
        ("POST", "/x:y"),
        ("GET", "/schedules"),
        ("GET", "/subscriptions"),
        ("POST", "/tokens/sub"),
        ("PUT", "/some/object"),
        ("DELETE", "/some/object"),
        ("HEAD", "/some/object"),
        ("OPTIONS", "/some/object"),
        ("OPTIONS", ""),
    ];
    for (method, rest) in cases {
        let old = format!("/v1{rest}");
        let ctl = format!("/nope{rest}");
        let (cs, cct, cbody) = host.send(method, &ctl);
        assert_eq!(cs, 404, "control: {method} {ctl} is unrouted; body: {cbody}");
        if method != "HEAD" {
            assert!(cbody.contains(&ctl), "control: the 404 names the path it was asked for: {cbody}");
        }
        let (s, ct, body) = host.send(method, &old);
        assert_eq!(s, 404, "{method} {old} must be the ordinary 404 of an unrouted path; body: {body}");
        assert_eq!(ct, cct, "{method} {old}: content type matches an unrouted path");
        assert_eq!(
            body.replace(&old, "<path>"),
            cbody.replace(&ctl, "<path>"),
            "{method} {old}: body shape matches an unrouted path"
        );
    }
}

#[test]
fn old_api_root_2251_batch_01() {
    batch!(the_old_root_answers_like_any_unrouted_path,);
}
