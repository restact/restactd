//! The custom-route embedding API (ADR-0052 Phase 2), compiled and driven from OUTSIDE the
//! crate: `HostBuilder::register_route`, `RouteHandler`, `RouteContext::path`,
//! `RouteResponse::ok(..).with_header(..)`, `RouteError::new` and `RouteError::with_code`.
//!
//! A route needs an embedder `HostBuilder`, so this test re-executes ITSELF as the
//! embedding host (the `adr0109_actor_native.rs` pattern): the parent spawns
//! `current_exe() --exact host_child` with `ROUTE_EMBED_CHILD=1`; the child runs
//! `restactd::run(builder)` on `127.0.0.1:0` and the parent drives it over HTTP.

use crate::kill_on_drop::SpawnOwned;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restactd::{HostBuilder, RouteContext, RouteError, RouteHandler, RouteResponse};

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

fn builder() -> HostBuilder {
    let ok: RouteHandler = Arc::new(|ctx: RouteContext| {
        Ok(RouteResponse::ok("text/plain; charset=utf-8", format!("hello from {}", ctx.path).into_bytes())
            .with_header("x-embed-probe", "yes"))
    });
    let fail: RouteHandler = Arc::new(|_ctx: RouteContext| Err(RouteError::new(418, "short and stout")));
    let coded: RouteHandler =
        Arc::new(|_ctx: RouteContext| Err(RouteError::new(404, "no such account").with_code("not-found")));
    let unregistered: RouteHandler =
        Arc::new(|_ctx: RouteContext| Err(RouteError::new(409, "taken").with_code("account-taken")));
    let reserved: RouteHandler =
        Arc::new(|_ctx: RouteContext| Err(RouteError::new(409, "busy").with_code("request-in-flight")));
    // Forwards the client's `?prefix=` to the listing plane and maps a refusal to 400, as an embedder would.
    let list: RouteHandler = Arc::new(|ctx: RouteContext| {
        let prefix = ctx.query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).unwrap_or("").to_string();
        match ctx.exec.query_objects(&prefix, None, false, None, 10, None, ctx.caller()) {
            Ok((rows, _)) => {
                Ok(RouteResponse::ok("text/plain; charset=utf-8", format!("rows={}", rows.len()).into_bytes()))
            }
            Err(restactd::PageTokenError::PrefixRefused(why)) => Err(RouteError::new(400, why)),
            Err(e) => Err(RouteError::new(500, e.to_string())),
        }
    });
    HostBuilder::new()
        .compile_child_exe(env!("CARGO_BIN_EXE_restactd"))
        .register_route("GET", "/embed/list", list)
        .register_route("GET", "/embed/ok", ok)
        .register_route("GET", "/embed/fail", fail)
        .register_route("GET", "/embed/coded", coded)
        .register_route("GET", "/embed/unregistered", unregistered)
        .register_route("GET", "/embed/reserved", reserved)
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

fn registered_routes_serve_a_response_with_header_and_an_rfc9457_error() {
    if std::env::var("ROUTE_EMBED_CHILD").as_deref() == Ok("1") {
        return;
    }
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "custom_route_embedding::host_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("ROUTE_EMBED_CHILD", "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_LOG")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn child host");
    let (out, t1) = drain(child.stdout.take().unwrap());
    let (err, t2) = drain(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));

    let (s, head, body) = get(port, "/embed/ok");
    let (fs, fhead, fbody) = get(port, "/embed/fail");
    let (ms, _, _) = get(port, "/embed/missing");
    let coded = get(port, "/embed/coded");
    let unregistered = get(port, "/embed/unregistered");
    let reserved = get(port, "/embed/reserved");
    let (ls, _, lbody) = get(port, "/embed/list?prefix=");
    let (bs, bhead, bbody) = get(port, "/embed/list?prefix=zq7marker");
    let (ds, dhead, dbody) = get(port, "/embed/list?prefix=zq7marker/../x/");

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
    assert!(fbody.contains(r#""restact_code":"route-error""#), "the code when the handler names none: {fbody}");

    for (what, (st, head, body), status, code, detail) in [
        ("a registered code is sent", &coded, 404, "not-found", "no such account"),
        ("an unregistered name is route-error", &unregistered, 409, "route-error", "taken"),
        ("a code only the host can state is route-error", &reserved, 409, "route-error", "busy"),
    ] {
        assert_eq!(*st, status, "{what}, with the handler's status: {head}\n{body}");
        assert!(body.contains(&format!(r#""restact_code":"{code}""#)), "{what}: {body}");
        assert!(body.contains(detail), "{what}, with the detail: {body}");
        assert!(!body.contains("account-taken"), "{what}: an unregistered name is never sent: {body}");
    }

    let log = String::from_utf8_lossy(&err.lock().unwrap()).into_owned();
    for (route, code) in [("unregistered", "account-taken"), ("reserved", "request-in-flight")] {
        assert!(
            log.lines().any(|l| l.contains(&format!("custom route GET /embed/{route} ")) && l.contains(code)),
            "the log names the route whose code was replaced ({route}): {log}"
        );
    }

    assert_eq!((ls, lbody.as_str()), (200, "rows=0"), "control: the empty prefix lists");
    for (st, head, body) in [(bs, &bhead, &bbody), (ds, &dhead, &dbody)] {
        assert_eq!(st, 400, "a forwarded malformed prefix is refused: {head}\n{body}");
        assert!(
            body.contains("prefix must be empty or end in '/'") || body.contains("cannot begin any object path"),
            "the listing's text: {body}"
        );
        assert!(!body.contains("zq7marker"), "the refusal never echoes the prefix: {body}");
    }

    assert_ne!(ms, 200, "an unregistered path under the same prefix is not served by a route");
}

#[test]
fn custom_route_embedding_batch_01() {
    batch!(registered_routes_serve_a_response_with_header_and_an_rfc9457_error,);
}
