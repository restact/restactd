//! restact#713: an environment token goes only to a host someone chose. When no host is chosen
//! (no `--url`, `RESTACT_URL`, context) the CLI falls back to `http://127.0.0.1:8080`, and
//! another local process may be listening there. `RESTACT_TOKEN` must not reach it, one hint
//! line on stderr (never stdout) names the held-back variable and `RESTACT_URL`, and the command
//! otherwise runs anonymously.
//!
//! The fallback address is fixed, so the red rows bind a recording sink on 127.0.0.1:8080
//! themselves. When something else holds the port they print a skip line and pass without
//! asserting; run on a machine where 8080 is free (the same test also covers the control rows,
//! which use a free port and always run).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const ENV_TOKEN: &str = "env-token-713-do-not-leak";

/// Rows share one fixed port, so they run one at a time.
static PORT_8080: Mutex<()> = Mutex::new(());

/// A recording sink: keeps the raw head of every request, answers 404 `{}`.
struct Sink {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sink {
    fn bind(addr: &str) -> Option<Sink> {
        let listener = TcpListener::bind(addr).ok()?;
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (h, s) = (heads.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        sock.set_nonblocking(false).unwrap();
                        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut buf = vec![0u8; 16384];
                        let n = sock.read(&mut buf).unwrap_or(0);
                        h.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).into_owned());
                        let body = b"{}";
                        let head = format!(
                            "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes());
                        let _ = sock.write_all(body);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Some(Sink { port, heads, stop, thread: Some(thread) })
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn has_authorization(heads: &[String]) -> bool {
    heads
        .iter()
        .any(|h| h.to_ascii_lowercase().contains("\r\nauthorization:") || h.contains(ENV_TOKEN))
}

/// `restact discover` with a clean environment plus `envs`; (stdout, stderr).
fn discover(envs: &[(&str, &str)]) -> (String, String) {
    let work = std::env::temp_dir().join(format!("restact-713-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("config.toml"))
        .envs(envs.iter().copied())
        .arg("discover")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn with_fallback_sink(f: impl FnOnce(&Sink)) {
    let _g = PORT_8080.lock().unwrap_or_else(|e| e.into_inner());
    match Sink::bind("127.0.0.1:8080") {
        Some(sink) => f(&sink),
        None => eprintln!("SKIP: 127.0.0.1:8080 is held by another process; cannot observe the fallback"),
    }
}

#[test]
fn restact_token_is_not_sent_to_the_built_in_fallback() {
    with_fallback_sink(|sink| {
        let (stdout, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN)]);
        assert!(
            !sink.heads().is_empty(),
            "the fallback sink was never contacted, so the check proves nothing (stderr: {stderr})"
        );
        assert!(
            !has_authorization(&sink.heads()),
            "RESTACT_TOKEN reached the built-in fallback: {:?}",
            sink.heads()
        );
        assert!(!stdout.contains(ENV_TOKEN) && !stderr.contains(ENV_TOKEN), "the token value must never be printed");
    });
}

#[test]
fn the_fallback_hint_is_on_stderr_and_names_the_variable_and_restact_url() {
    with_fallback_sink(|sink| {
        let (stdout, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN)]);
        assert!(!sink.heads().is_empty(), "the fallback sink was never contacted (stderr: {stderr})");
        assert!(
            stderr.contains("RESTACT_TOKEN") && stderr.contains("RESTACT_URL"),
            "stderr must say RESTACT_TOKEN was not sent and to set RESTACT_URL: {stderr}"
        );
        assert!(
            !stdout.contains("RESTACT_URL"),
            "the hint belongs on stderr, not stdout: {stdout}"
        );
    });
}

#[test]
fn no_hint_when_there_is_no_env_token() {
    with_fallback_sink(|sink| {
        let (_stdout, stderr) = discover(&[]);
        assert!(!sink.heads().is_empty(), "the fallback sink was never contacted");
        assert!(
            !stderr.contains("RESTACT_URL"),
            "nothing was held back, so there is nothing to hint: {stderr}"
        );
    });
}

// ---- controls: a chosen host still gets the token ----------------------------------------------

#[test]
fn control_restact_url_to_a_sink_delivers_the_token() {
    let sink = Sink::bind("127.0.0.1:0").expect("bind a free port");
    let url = format!("http://127.0.0.1:{}", sink.port);
    let (_o, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN), ("RESTACT_URL", &url)]);
    let heads = sink.heads();
    assert!(!heads.is_empty(), "the sink was never contacted (stderr: {stderr})");
    assert!(
        heads
            .iter()
            .any(|h| h.contains(&format!("uthorization: Bearer {ENV_TOKEN}"))),
        "RESTACT_URL is a chosen host and must receive RESTACT_TOKEN: {heads:?}"
    );
    assert!(!stderr.contains("not sent"), "no hint for a chosen host: {stderr}");
}

#[test]
fn control_a_spelled_out_8080_url_still_gets_the_token() {
    with_fallback_sink(|sink| {
        let (_o, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN), ("RESTACT_URL", "http://127.0.0.1:8080")]);
        let heads = sink.heads();
        assert!(!heads.is_empty(), "the sink was never contacted (stderr: {stderr})");
        assert!(
            heads
                .iter()
                .any(|h| h.contains(&format!("uthorization: Bearer {ENV_TOKEN}"))),
            "the user wrote the address out, so it is a chosen host and gets the token: {heads:?}"
        );
    });
}
