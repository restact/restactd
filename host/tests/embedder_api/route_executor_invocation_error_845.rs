//! #845: every fallible `RouteExecutor` method returns the public, nameable
//! `restactd::InvocationError` (fields `code`, `message`), so an embedder can match on a
//! refused or failing call without ever naming the crate-private `InvokeError`.
//!
//! Same re-exec pattern as `custom_route_embedding.rs`: the child runs `restactd::run` with a
//! route whose handler calls the `RouteExecutor`, and the parent reads the outcome off the wire.

use crate::kill_on_drop::SpawnOwned;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restactd::{HostBuilder, InvocationError, Principal, RouteContext, RouteExecutor, RouteHandler, RouteResponse};

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

/// Compile-time pin: each fallible method's error type is exactly `InvocationError`.
#[allow(dead_code)]
fn signatures(e: &RouteExecutor, p: &Principal) {
    let _: Result<Option<_>, InvocationError> = e.object_get("/a", p);
    let _: Result<bool, InvocationError> = e.object_put("/a", p, Default::default());
    let _: Result<bool, InvocationError> = e.object_put_blob("/a", p, "text/plain", Vec::new());
    let _: Result<Vec<u8>, InvocationError> = e.invoke("/a:f", None, p, Vec::new());
    let _: Result<Option<(String, Vec<u8>)>, InvocationError> = e.object_get_blob("/a", p);
}

fn handler() -> RouteHandler {
    Arc::new(|ctx: RouteContext| {
        let p = Principal::anonymous();
        // A refused write: an invalid media type.
        let refused = match ctx.exec.object_put_blob("embed845/blob", &p, "a/b, c/d", b"x".to_vec()) {
            Err(InvocationError { code, message }) => format!("{code}|{}", !message.is_empty()),
            Ok(_) => "ok".to_string(),
        };
        // A failing call: no such verb.
        let failing = match ctx.exec.invoke("embed845/nope:missing", None, &p, Vec::new()) {
            Err(e) => format!("{}|{}", e.code, !e.message.is_empty()),
            Ok(_) => "ok".to_string(),
        };
        // A path no client can address: the data plane's `invalid-input`.
        let slash = match ctx.exec.object_put("/x", &p, Default::default()) {
            Err(e) => e.code,
            Ok(_) => "ok".to_string(),
        };
        let slash_blob = match ctx.exec.object_put_blob("/x", &p, "text/plain", Vec::new()) {
            Err(e) => e.code,
            Ok(_) => "ok".to_string(),
        };
        Ok(RouteResponse::ok(
            "text/plain",
            format!("refused={refused};failing={failing};slash={slash};slash_blob={slash_blob}").into_bytes(),
        ))
    })
}

#[test]
fn host_child_845() {
    if std::env::var("ROUTE_EMBED_845_CHILD").as_deref() != Ok("1") {
        return;
    }
    restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_route(
        "GET",
        "/embed845/probe",
        handler(),
    ))
    .expect("host run");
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

fn route_executor_errors_are_matchable_invocation_errors() {
    if std::env::var("ROUTE_EMBED_845_CHILD").as_deref() == Ok("1") {
        return;
    }
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "route_executor_invocation_error_845::host_child_845", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("ROUTE_EMBED_845_CHILD", "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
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

    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(s, "GET /embed845/probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let _ = child.kill();
    let _ = child.wait();
    let _ = t1.join();
    let _ = t2.join();

    let body = raw.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    assert!(raw.starts_with("HTTP/1.1 200"), "probe route served: {raw}");
    assert!(body.contains("refused=invalid-input|true"), "bad media type is refused invalid-input: {body}");
    assert!(body.contains("failing=verb-not-deployed|true"), "unknown verb is verb-not-deployed: {body}");
    assert!(body.contains("slash=invalid-input;"), "a leading-slash object_put is invalid-input: {body}");
    assert!(body.contains("slash_blob=invalid-input"), "a leading-slash object_put_blob is invalid-input: {body}");
}

#[test]
fn route_executor_invocation_error_845_batch_01() {
    batch!(route_executor_errors_are_matchable_invocation_errors,);
}
