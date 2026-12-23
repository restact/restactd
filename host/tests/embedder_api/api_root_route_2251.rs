//! The API root is `/act` (restact/restactd#2251): `register_route` refuses a path at or under
//! `/act`, and `/v1` is an ordinary path an embedder may mount for itself.
//!
//! Like `custom_route_embedding`, the test re-executes itself as the embedding host: the child
//! registers one route (`ROOT_ROUTE_CHILD=<path>`) and runs `restactd::run`; the parent reads the
//! `Err` it returns or drives the served route over HTTP.

use crate::kill_on_drop::SpawnOwned;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restactd::{HostBuilder, RouteContext, RouteHandler, RouteResponse};

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

const MARKER: &str = "RUN_RETURNED_ERR:";

/// The child half: not a test unless `ROOT_ROUTE_CHILD` names the path to register.
#[test]
fn root_route_child() {
    let Ok(path) = std::env::var("ROOT_ROUTE_CHILD") else { return };
    let ok: RouteHandler = Arc::new(|ctx: RouteContext| {
        Ok(RouteResponse::ok("text/plain; charset=utf-8", format!("embedder {}", ctx.path).into_bytes()))
    });
    let b = HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_route("GET", &path, ok);
    match restactd::run(b) {
        Err(e) => println!("{MARKER}{e}"),
        Ok(()) => println!("RUN_RETURNED_OK"),
    }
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

fn child_cmd(route: &str) -> Command {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "api_root_route_2251::root_route_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("ROOT_ROUTE_CHILD", route)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// A route at or under the root would shadow the object plane: `run` returns an `Err` naming it.
fn a_route_at_or_under_act_is_refused() {
    for route in ["/act", "/act/x"] {
        let mut child = child_cmd(route).spawn_owned().expect("spawn child host");
        let (out, t1) = drain(child.stdout.take().unwrap());
        let (err, t2) = drain(child.stderr.take().unwrap());
        // A host that accepted the route never exits, so bound the wait and fail instead of hanging.
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let exited = child.try_wait().unwrap().is_some();
        let _ = child.kill();
        let _ = child.wait();
        let _ = t1.join();
        let _ = t2.join();
        let stdout = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        let line = stdout.lines().find(|l| l.starts_with(MARKER)).unwrap_or_else(|| {
            panic!(
                "register_route({route}) must make run() return an Err (child exited: {exited})\nstdout: {stdout}\nstderr: {}",
                String::from_utf8_lossy(&err.lock().unwrap())
            )
        });
        assert!(
            line.contains(&format!("register_route: {route} is at or under")),
            "the refusal names {route} as the refused route: {line}"
        );
        assert!(!stdout.contains("RUN_RETURNED_OK"), "{route}: the host must not have started: {stdout}");
    }
}

/// The old root is nobody's: an embedder's own `/v1` routes boot and serve, and so do routes that
/// only look like the new root (`/actx` is a sibling, not a child, of `/act`).
fn a_route_off_the_api_root_is_the_embedders_own() {
    for route in ["/v1", "/v1/x", "/actx", "/actbeta/x"] {
        let mut cmd = child_cmd(route);
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn child host");
        let (out, t1) = drain(child.stdout.take().unwrap());
        let (err, t2) = drain(child.stderr.take().unwrap());
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
        warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));

        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(s, "GET {route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        let mut raw = String::new();
        let _ = s.read_to_string(&mut raw);

        let _ = child.kill();
        let _ = child.wait();
        let _ = t1.join();
        let _ = t2.join();

        let status: u16 = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        assert_eq!(status, 200, "the embedder's {route} route is served: {raw}");
        assert_eq!(body, format!("embedder {route}"), "the handler sees the matched path");
    }
}

#[test]
fn api_root_route_2251_batch_01() {
    batch!(a_route_at_or_under_act_is_refused, a_route_off_the_api_root_is_the_embedders_own,);
}
