//! The custom-route embedding API (ADR-0052 Phase 2), compiled and driven from OUTSIDE the
//! crate: `HostBuilder::register_route`, `RouteHandler`, `RouteContext::path`,
//! `RouteResponse::ok(..).with_header(..)` and `RouteError::new`.
//!
//! A route needs an embedder `HostBuilder`, so this test re-executes ITSELF as the
//! embedding host (the `adr0109_actor_native.rs` pattern): the parent spawns
//! `current_exe() --exact host_child` with `ROUTE_EMBED_CHILD=1`; the child runs
//! `restactd::run(builder)` on `127.0.0.1:0` and the parent drives it over HTTP.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restactd::{HostBuilder, RouteContext, RouteError, RouteHandler, RouteResponse};

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;
#[path = "support/bound_port.rs"]
mod bound_port;
use bound_port::wait_for_bound_port;

fn builder() -> HostBuilder {
    let ok: RouteHandler = Arc::new(|ctx: RouteContext| {
        Ok(RouteResponse::ok("text/plain; charset=utf-8", format!("hello from {}", ctx.path).into_bytes())
            .with_header("x-embed-probe", "yes"))
    });
    let fail: RouteHandler = Arc::new(|_ctx: RouteContext| Err(RouteError::new(418, "short and stout")));
    HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd"))
        .register_route("GET", "/embed/ok", ok)
        .register_route("GET", "/embed/fail", fail)
}

/// The child half: not a test unless `ROUTE_EMBED_CHILD=1`.
#[test]
fn host_child() {
    if std::env::var("ROUTE_EMBED_CHILD").as_deref() != Ok("1") {
        return;
    }
    restactd::run(builder()).expect("host run");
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

/// GET returning (status, lowercased header block, body).
fn get(port: u16, path: &str) -> (u16, String, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    (status, head.to_ascii_lowercase(), body.to_string())
}

#[test]
fn registered_routes_serve_a_response_with_header_and_an_rfc9457_error() {
    if std::env::var("ROUTE_EMBED_CHILD").as_deref() == Ok("1") {
        return;
    }
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "host_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("ROUTE_EMBED_CHILD", "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn().expect("spawn child host");
    let (out, t1) = drain(child.stdout.take().unwrap());
    let (err, t2) = drain(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));

    let (s, head, body) = get(port, "/embed/ok");
    let (fs, fhead, fbody) = get(port, "/embed/fail");
    let (ms, _, _) = get(port, "/embed/missing");

    let _ = child.kill();
    let _ = child.wait();
    let _ = t1.join();
    let _ = t2.join();

    assert_eq!(s, 200, "ok route: {head}\n{body}");
    assert_eq!(body, "hello from /embed/ok", "the handler sees the matched path");
    assert!(head.contains("content-type: text/plain; charset=utf-8"), "{head}");
    assert!(head.contains("x-embed-probe: yes"), "with_header reaches the wire: {head}");

    assert_eq!(fs, 418, "RouteError status: {fhead}\n{fbody}");
    assert!(fhead.contains("application/problem+json"), "RouteError is RFC 9457: {fhead}");
    assert!(fbody.contains("short and stout"), "problem carries the detail: {fbody}");

    assert_ne!(ms, 200, "an unregistered path under the same prefix is not served by a route");
}
