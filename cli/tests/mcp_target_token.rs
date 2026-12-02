//! restact#486, T9 review round 1: which token `restact mcp` takes from the environment and the
//! selected context.
//!
//! - B2: a token sent to a URL that came from the config file needs a trusted config file, whatever
//!   the token's source (`RESTACT_TOKEN` as much as the stored one), as `restact get` does.
//! - B3: with `RESTACT_MCP_LISTEN` set the context default supplies the URL only. Neither the stored
//!   context token nor `RESTACT_TOKEN` becomes the fallback identity of header-less HTTP clients;
//!   an explicit `RESTACT_MCP_BEARER` still does, as before.
//!
//! Drives the real binary: the target resolution is process-global (environment and config file).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{bounded, json_reply, mock_router, MockHost};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DISCOVERY: &str = include_str!("fixtures/discovery-real.json");
const STORED: &str = "stored-context-token";
const ENV_TOKEN: &str = "restact-token-from-env";
const EXPLICIT: &str = "explicit-mcp-bearer";

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-t9r1-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Work(dir)
    }
    fn config(&self) -> PathBuf {
        self.0.join("config.toml")
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn base_cmd(args: &[&str], config: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", config.parent().unwrap())
        .env("RESTACT_CONFIG", config);
    cmd
}

/// A context `c` at `url` with a stored token, selected as current.
fn add_context(work: &Work, url: &str) {
    add_context_with(work, url, &[]);
}

fn add_context_with(work: &Work, url: &str, extra: &[&str]) {
    let mut args = vec![
        "context",
        "add",
        "c",
        "--url",
        url,
        "--token-stdin",
        "--use",
    ];
    args.extend_from_slice(extra);
    let mut child = base_cmd(&args, &work.config())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{STORED}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "context add: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    for f in ["config.toml", "credentials.toml"] {
        let p = work.0.join(f);
        if p.exists() {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

/// Run `restact mcp` with stdin closed; returns (exit code, stdout, stderr). A bridge that starts
/// serving stdio exits on EOF, so a refusal is told apart by its code.
fn run_stdio(work: &Work, envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut cmd = base_cmd(&["mcp"], &work.config());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

async fn host() -> MockHost {
    mock_router(|req| {
        if req.path.starts_with("/.well-known/restact") {
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY.as_bytes().to_vec(),
            )
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await
}

// ---- B2 ------------------------------------------------------------------------------------

fn untrusted(work: &Work) {
    std::fs::set_permissions(work.config(), std::fs::Permissions::from_mode(0o664)).unwrap();
}

fn assert_refused(label: &str, r: &(Option<i32>, String, String)) {
    assert_eq!(r.0, Some(2), "{label}: wanted exit 2; stderr: {}", r.2);
    assert!(
        r.2.contains("chmod"),
        "{label}: the refusal must name the fix: {}",
        r.2
    );
    assert!(
        r.1.is_empty(),
        "{label}: nothing may reach stdout (the MCP wire): {}",
        r.1
    );
}

// The CLI's own rule (`connect()`): any token sent to a URL that came from the config needs a
// trusted config file. RESTACT_TOKEN is such a token.
#[test]
fn restact_token_to_a_context_url_needs_a_trusted_config() {
    let work = Work::new("b2-env");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    assert_refused(
        "RESTACT_TOKEN",
        &run_stdio(&work, &[("RESTACT_TOKEN", ENV_TOKEN)]),
    );
}

// Siblings that already refuse (so the red row above is told apart from a blanket refusal).
#[test]
fn the_stored_token_and_an_explicit_bearer_to_a_context_url_need_a_trusted_config() {
    let work = Work::new("b2-sib");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    assert_refused("stored token", &run_stdio(&work, &[]));
    assert_refused(
        "RESTACT_MCP_BEARER",
        &run_stdio(&work, &[("RESTACT_MCP_BEARER", EXPLICIT)]),
    );
}

// No config-derived URL, no refusal: an ad hoc --url carries RESTACT_TOKEN from an untrusted config.
#[test]
fn restact_token_to_an_ad_hoc_url_does_not_read_the_config_trust() {
    let work = Work::new("b2-adhoc");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    let mut cmd = base_cmd(&["mcp", "--url", "http://127.0.0.1:1"], &work.config());
    let out = cmd
        .env("RESTACT_TOKEN", ENV_TOKEN)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_ne!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---- B3 ------------------------------------------------------------------------------------

/// Kills and reaps the child on every exit path, panics included: an orphaned `restact mcp`
/// would keep the test run's file descriptors (and a shared cargo lock) open.
struct KillOnDrop(std::process::Child);

impl std::ops::Deref for KillOnDrop {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The bridge's stderr when another process took the LISTEN port between `free_port` and the bind,
/// and how many fresh ports a test tries before treating it as a real failure.
const BIND_ERR: &str = "binding RESTACT_MCP_LISTEN address";
const BIND_ATTEMPTS: u32 = 5;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// POST one JSON-RPC message; returns (response head, response body). Reads until EOF or a quiet
/// second, since a Streamable HTTP reply is an event stream.
async fn post(port: u16, body: &str, sid: Option<&str>) -> (String, String) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap_or_else(|e| panic!("post: connect to :{port}: {e}"));
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(sid) = sid {
        req.push_str(&format!("mcp-session-id: {sid}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes())
        .await
        .unwrap_or_else(|e| panic!("post: writing the head to :{port}: {e}"));
    s.write_all(body.as_bytes())
        .await
        .unwrap_or_else(|e| panic!("post: writing the body to :{port}: {e}"));
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        match tokio::time::timeout(Duration::from_secs(2), s.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h.to_string(), b.to_string()),
        None => (text, String::new()),
    }
}

/// Start `restact mcp` listening, drive a header-less initialize + tools/list, stop it. Returns the
/// requests the mock host saw.
async fn listen_run(
    work: &Work,
    extra_args: &[&str],
    envs: &[(&str, &str)],
    host: &MockHost,
) -> Vec<restact::testing::CapturedRequest> {
    let mut args = vec!["mcp"];
    args.extend_from_slice(extra_args);
    // The port comes from `free_port` (bind, read, drop), so another process can take it before
    // the bridge binds. A connect that succeeds then proves only that SOMETHING listens, not that
    // it is this bridge. So the bridge counts as up only once it has answered an MCP initialize
    // with a session id. The one failure that starts the run over on a fresh port is a bridge that
    // exited with its bind error on stderr. Any other exit, before or after a connect, is a real
    // bridge failure and panics with the exit status and what it wrote to stderr.
    //
    // Each attempt waits at most 8 s for readiness, under `testing::bounded`'s 15 s on the whole
    // run, so a stuck listener fails with the message here rather than as the generic timeout.
    let mut attempts = 0;
    let (mut child, port, sid) = loop {
        attempts += 1;
        let port = free_port();
        let err_path = work.0.join(format!("listen-{attempts}.stderr"));
        let mut cmd = base_cmd(&args, &work.config());
        cmd.env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = KillOnDrop(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&err_path).unwrap())
                .spawn()
                .unwrap(),
        );
        let stderr_of = || std::fs::read_to_string(&err_path).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut exited = None;
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < deadline,
                "the listener never came up; stderr: {}",
                stderr_of()
            );
            if let Some(status) = child.try_wait().unwrap() {
                exited = Some(status);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if exited.is_none() {
            let (head, body) = post(
                port,
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
                None,
            )
            .await;
            let sid = head.lines().find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("mcp-session-id:")
                    .map(|v| v.trim().to_string())
            });
            exited = child.try_wait().unwrap();
            match (sid, exited) {
                (Some(sid), None) => break (child, port, sid),
                (None, None) => panic!(
                    "initialize must return an mcp-session-id; the bridge is alive on {port}, \
                     head={head:?} body={body:?}"
                ),
                _ => {}
            }
        }
        let status = exited.expect("the bridge is still running here");
        let stderr = stderr_of();
        assert!(
            stderr.contains(BIND_ERR) && attempts < BIND_ATTEMPTS,
            "the bridge exited ({status}) after {attempts} attempt(s); stderr: {stderr}"
        );
    };
    post(
        port,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        Some(&sid),
    )
    .await;
    post(
        port,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
        Some(&sid),
    )
    .await;
    let _ = child.kill();
    let _ = child.wait();
    host.requests()
}

fn auth(reqs: &[restact::testing::CapturedRequest]) -> Vec<String> {
    reqs.iter()
        .filter_map(|r| r.header("authorization").map(str::to_string))
        .collect()
}

// The stored context token must not become the fallback identity of header-less HTTP clients.
#[tokio::test]
async fn listen_with_a_stored_context_token_lends_no_token_to_header_less_clients() {
    let host = host().await;
    let work = Work::new("b3-stored");
    add_context(&work, &host.url);
    let reqs = bounded(listen_run(&work, &[], &[], &host)).await;
    assert!(
        !reqs.is_empty(),
        "the intercept must fire: the bridge never reached the context's host"
    );
    assert_eq!(
        auth(&reqs),
        Vec::<String>::new(),
        "the stored token was lent to an unauthenticated client"
    );
}

#[tokio::test]
async fn listen_with_restact_token_lends_no_token_to_header_less_clients() {
    let host = host().await;
    let work = Work::new("b3-env");
    let reqs = bounded(listen_run(
        &work,
        &["--url", &host.url],
        &[("RESTACT_TOKEN", ENV_TOKEN)],
        &host,
    ))
    .await;
    assert!(
        !reqs.is_empty(),
        "the intercept must fire: the bridge never reached the --url host"
    );
    assert_eq!(
        auth(&reqs),
        Vec::<String>::new(),
        "RESTACT_TOKEN was lent to an unauthenticated client"
    );
}

// Companion: an explicit RESTACT_MCP_BEARER is the fallback identity exactly as before, and the
// stored token stays out of it.
#[tokio::test]
async fn listen_with_an_explicit_bearer_still_lends_it_to_header_less_clients() {
    let host = host().await;
    let work = Work::new("b3-explicit");
    add_context(&work, &host.url);
    let reqs = bounded(listen_run(
        &work,
        &[],
        &[
            ("RESTACT_MCP_BEARER", EXPLICIT),
            ("RESTACT_MCP_ALLOW_SHARED_LISTENER", "1"),
        ],
        &host,
    ))
    .await;
    assert!(!reqs.is_empty(), "the intercept must fire");
    let seen = auth(&reqs);
    assert!(!seen.is_empty(), "the explicit bearer must reach the host");
    assert!(
        seen.iter().all(|a| a == &format!("Bearer {EXPLICIT}")),
        "only the explicit bearer may be sent, got {seen:?}"
    );
}

// ---- N1 (round 2) --------------------------------------------------------------------------

// Under RESTACT_MCP_LISTEN every HTTP client's own bearer is forwarded to the context's URL, so a
// context URL needs a trusted config file whatever the token source.
#[test]
fn listen_with_a_context_url_needs_a_trusted_config() {
    let work = Work::new("n1");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    let port = free_port().to_string();
    assert_refused(
        "LISTEN + context url",
        &run_stdio(
            &work,
            &[("RESTACT_MCP_LISTEN", &format!("127.0.0.1:{port}"))],
        ),
    );
}

// Control: an ad hoc --url under LISTEN reads no config trust and still starts.
#[test]
fn listen_with_an_ad_hoc_url_does_not_read_the_config_trust() {
    let work = Work::new("n1-adhoc");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    // A connect alone could be another process's listener on a port the bridge lost the race for,
    // so the bridge counts as started only when it answers an MCP initialize with a session id.
    for attempt in 1..=BIND_ATTEMPTS {
        let port = free_port();
        let err_path = work.0.join(format!("adhoc-{attempt}.stderr"));
        let mut child = KillOnDrop(
            base_cmd(&["mcp", "--url", "http://127.0.0.1:1"], &work.config())
                .env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&err_path).unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let exited = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if answers_initialize(port) {
                return;
            }
            assert!(Instant::now() < deadline, "the bridge never answered initialize on {port}");
            std::thread::sleep(Duration::from_millis(100));
        };
        let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
        assert!(
            stderr.contains(BIND_ERR) && attempt < BIND_ATTEMPTS,
            "the bridge exited early with {exited:?}; stderr: {stderr}"
        );
    }
}

/// True when something on `port` answers an MCP initialize with a session id.
fn answers_initialize(port: u16) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let body = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_ascii_lowercase().contains("mcp-session-id:")
}

// ---- minor 6 -------------------------------------------------------------------------------

// Stdout of `restact mcp` is the MCP wire: `--json` must not put a startup usage error there.
// (Other subcommands keep the one-envelope-on-stdout contract; the control proves it.)
#[test]
fn json_mcp_startup_usage_errors_stay_off_stdout() {
    let work = Work::new("m6");
    let run = |args: &[&str], envs: &[(&str, &str)]| {
        let mut cmd = base_cmd(args, &work.config());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null()).output().unwrap()
    };
    let o = run(
        &["--json", "mcp", "--url", "http://127.0.0.1:1"],
        &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1")],
    );
    assert_eq!(o.status.code(), Some(2));
    assert!(
        o.stdout.is_empty(),
        "runtime usage error on stdout: {}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert!(!o.stderr.is_empty(), "the message must be on stderr");
    let o = run(&["--json", "mcp", "--bogus-flag"], &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(
        o.stdout.is_empty(),
        "parse error on stdout: {}",
        String::from_utf8_lossy(&o.stdout)
    );
    let o = run(&["--json", "get", "--bogus-flag"], &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(
        !o.stdout.is_empty(),
        "control: other subcommands keep the --json envelope on stdout"
    );
}

// ---- M1 (round 3) --------------------------------------------------------------------------

// Reserved TEST-NET-1 address (RFC 5737): never routable, so nothing leaves the box. The rule is
// decided before any connection, so a refusal needs no network at all.
const OFF_BOX: &str = "http://192.0.2.1:9";

/// Run `restact mcp` listening on a free loopback port with nothing in the environment but
/// LISTEN. Gives it a short window: a refusal exits at once; a bridge that starts is killed at the
/// deadline. Returns (exit code if it exited on its own, stderr).
fn run_listening(work: &Work) -> (Option<i32>, String) {
    // free_port() releases the port before the bridge binds it; retry on a fresh port when
    // another process took it, so "still running" is never a lost race.
    let mut attempts = 1;
    loop {
        let r = run_listening_once(work);
        if attempts < BIND_ATTEMPTS && r.1.contains(BIND_ERR) {
            attempts += 1;
            continue;
        }
        return r;
    }
}

fn run_listening_once(work: &Work) -> (Option<i32>, String) {
    let port = free_port();
    let mut child = base_cmd(&["mcp"], &work.config())
        .env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut code = None;
    while Instant::now() < deadline {
        if let Some(st) = child.try_wait().unwrap() {
            code = Some(st.code());
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if code.is_none() {
        let _ = child.kill();
    }
    let out = child.wait_with_output().unwrap();
    (
        code.flatten(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// Under LISTEN every HTTP client's own bearer is forwarded to the context's URL, so a non-loopback
// http:// URL leaks those bearers unless the context opted in.
#[test]
fn listen_with_a_plaintext_context_url_is_refused_without_allow_plaintext() {
    let work = Work::new("m1");
    add_context(&work, OFF_BOX);
    let (code, stderr) = run_listening(&work);
    assert_eq!(code, Some(2), "wanted exit 2; stderr: {stderr}");
    assert!(
        stderr.contains("plain http"),
        "the refusal must name plaintext: {stderr}"
    );
}

// Control: the operator accepted the risk on the context.
#[test]
fn listen_with_a_plaintext_context_url_starts_with_allow_plaintext() {
    let work = Work::new("m1-allow");
    add_context_with(&work, OFF_BOX, &["--allow-plaintext"]);
    let (code, stderr) = run_listening(&work);
    assert_eq!(code, None, "must still be running; stderr: {stderr}");
}

// Control: loopback http:// is not a plaintext exposure.
#[test]
fn listen_with_a_loopback_http_context_url_starts() {
    let work = Work::new("m1-loop");
    add_context(&work, "http://127.0.0.1:1");
    let (code, stderr) = run_listening(&work);
    assert_eq!(code, None, "must still be running; stderr: {stderr}");
}

// ---- restact#640 items 1 and 2 -------------------------------------------------------------

// An ad hoc --url has no context, so the plaintext refusal must not tell the user to set
// `allow-plaintext` "on the context". Under LISTEN the link carries every client's bearer, so the
// refusal fires even though the bridge holds no token of its own.
#[test]
fn listen_with_a_plaintext_remote_ad_hoc_url_is_refused_with_an_ad_hoc_hint() {
    let work = Work::new("640-listen");
    let port = free_port().to_string();
    let (code, out, err) = {
        let mut cmd = base_cmd(&["mcp", "--url", "http://192.0.2.1:9"], &work.config());
        cmd.env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"));
        let o = cmd.stdin(Stdio::null()).output().unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    assert_eq!(code, Some(2), "wanted exit 2; stderr: {err}");
    assert!(
        out.is_empty(),
        "nothing may reach stdout (the MCP wire): {out}"
    );
    assert!(
        err.contains("plain http://"),
        "the refusal must be the plaintext one: {err}"
    );
    assert!(
        err.contains("add a context with `--allow-plaintext`"),
        "an ad hoc target has no context: the hint must say to add one: {err}"
    );
    assert!(
        !err.contains("on the context"),
        "an ad hoc target has no context to set it on: {err}"
    );
}

// The same message serves `restact get --url http://… ` with RESTACT_TOKEN.
#[test]
fn get_with_a_plaintext_remote_ad_hoc_url_and_a_token_gets_the_ad_hoc_hint() {
    let work = Work::new("640-get");
    let o = base_cmd(&["get", "--url", "http://192.0.2.1:9", "x"], &work.config())
        .env("RESTACT_TOKEN", ENV_TOKEN)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "stderr: {err}");
    assert!(
        err.contains("add a context with `--allow-plaintext`") && !err.contains("on the context"),
        "{err}"
    );
}

// Control: with a context the hint still names the context setting.
#[test]
fn a_context_target_keeps_the_context_hint() {
    let work = Work::new("640-ctx");
    add_context(&work, "http://192.0.2.1:9");
    let o = base_cmd(&["get", "x"], &work.config())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "stderr: {err}");
    assert!(
        err.contains("allow-plaintext") && err.contains("context"),
        "{err}"
    );
}

// ---- restact#640 item 3: the plaintext rule for RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS ---------

/// `probe`'s code for a bridge that died by a signal.
const SIGNALED: i32 = -1;

/// Run `restact mcp` with exactly `envs` (plus a loopback LISTEN when `listen`), no config, no
/// stdin. A refusal exits at once; a bridge that starts is killed at the deadline. Returns
/// (exit code if it exited on its own, stdout, stderr).
fn probe(envs: &[(&str, &str)], listen: bool) -> (Option<i32>, String, String) {
    // free_port() releases the port before the bridge binds it, so another process can take it
    // first; retry on a fresh port, as listen_run does. Only that bind error is retried.
    let mut attempts = 1;
    loop {
        let r = probe_once(envs, listen);
        if listen && attempts < BIND_ATTEMPTS && r.2.contains(BIND_ERR) {
            attempts += 1;
            continue;
        }
        return r;
    }
}

fn probe_once(envs: &[(&str, &str)], listen: bool) -> (Option<i32>, String, String) {
    let work = Work::new(&format!("640-env-{}", free_port()));
    let mut cmd = base_cmd(&["mcp"], &work.config());
    if listen {
        cmd.env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{}", free_port()));
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = KillOnDrop(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut code = None;
    while Instant::now() < deadline {
        if let Some(st) = child.try_wait().unwrap() {
            code = Some(st.code());
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let read = |pipe: Option<&mut dyn std::io::Read>| {
        let mut text = String::new();
        if let Some(p) = pipe {
            let _ = p.read_to_string(&mut text);
        }
        text
    };
    let stdout = read(child.stdout.as_mut().map(|p| p as &mut dyn std::io::Read));
    let stderr = read(child.stderr.as_mut().map(|p| p as &mut dyn std::io::Read));
    // A signal death has no exit code; report it as `SIGNALED`, apart from `None` (still running).
    (code.map(|c| c.unwrap_or(SIGNALED)), stdout, stderr)
}

/// The plaintext refusal: exit 2, nothing on the MCP wire, names the exposed host and the
/// opt-out, and never echoes the token.
fn assert_plaintext_refused(label: &str, r: &(Option<i32>, String, String), host: &str) {
    assert_eq!(r.0, Some(2), "{label}: wanted exit 2; stderr: {}", r.2);
    assert!(r.1.is_empty(), "{label}: nothing may reach stdout: {}", r.1);
    assert!(
        r.2.contains("plain http"),
        "{label}: must name plaintext: {}",
        r.2
    );
    assert!(
        r.2.contains(host),
        "{label}: must name the host {host}: {}",
        r.2
    );
    assert!(
        r.2.contains("RESTACT_MCP_ALLOW_PLAINTEXT"),
        "{label}: must name the opt-out: {}",
        r.2
    );
    assert!(
        !r.2.contains(EXPLICIT),
        "{label}: the token leaked into the message: {}",
        r.2
    );
}

/// The bridge got past target validation: it neither refused (exit 2) nor printed the plaintext
/// message, and wrote nothing to stdout before any client spoke.
fn assert_started(label: &str, r: &(Option<i32>, String, String)) {
    assert_ne!(r.0, Some(2), "{label}: refused; stderr: {}", r.2);
    assert_ne!(r.0, Some(SIGNALED), "{label}: killed by a signal: {}", r.2);
    assert!(!r.2.contains("plain http"), "{label}: {}", r.2);
    assert!(
        !r.2.contains("RESTACT_MCP_ALLOW_PLAINTEXT"),
        "{label}: {}",
        r.2
    );
    // Still running at the deadline (probing an unroutable address), or it reported itself up
    // before stdin closed. An early exit by any other code is a failure, not a start.
    assert!(
        r.0.is_none() || r.2.contains("bridging ["),
        "{label}: the bridge exited {:?} without reporting it was up: {}",
        r.0,
        r.2
    );
}

#[test]
fn host_url_with_a_bearer_on_remote_http_is_refused() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOST_URL", OFF_BOX),
            ("RESTACT_MCP_BEARER", EXPLICIT),
        ],
        false,
    );
    assert_plaintext_refused("HOST_URL + BEARER", &r, "192.0.2.1");
}

#[test]
fn host_url_with_a_bearer_on_remote_http_starts_with_the_opt_out() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOST_URL", OFF_BOX),
            ("RESTACT_MCP_BEARER", EXPLICIT),
            ("RESTACT_MCP_ALLOW_PLAINTEXT", "1"),
        ],
        false,
    );
    assert_started("HOST_URL + BEARER + opt-out", &r);
}

#[test]
fn host_url_with_a_bearer_on_loopback_http_or_remote_https_starts() {
    for (label, url) in [
        ("loopback http", "http://127.0.0.1:1"),
        ("remote https", "https://192.0.2.1:9"),
    ] {
        let r = probe(
            &[
                ("RESTACT_MCP_HOST_URL", url),
                ("RESTACT_MCP_BEARER", EXPLICIT),
            ],
            false,
        );
        assert_started(label, &r);
    }
}

// No token goes to the target, so there is nothing to protect.
#[test]
fn host_url_on_remote_http_without_a_bearer_or_listen_starts() {
    let r = probe(&[("RESTACT_MCP_HOST_URL", OFF_BOX)], false);
    assert_started("HOST_URL, no token", &r);
}

// Under LISTEN every HTTP client's own bearer is forwarded to the target.
#[test]
fn host_url_on_remote_http_under_listen_is_refused() {
    let r = probe(&[("RESTACT_MCP_HOST_URL", OFF_BOX)], true);
    assert_plaintext_refused("HOST_URL + LISTEN", &r, "192.0.2.1");
}

#[test]
fn host_url_on_remote_http_under_listen_starts_with_the_opt_out() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOST_URL", OFF_BOX),
            ("RESTACT_MCP_ALLOW_PLAINTEXT", "1"),
        ],
        true,
    );
    assert_started("HOST_URL + LISTEN + opt-out", &r);
}

#[test]
fn a_hosts_entry_on_remote_http_with_its_own_bearer_is_refused_and_named() {
    let r = probe(
        &[
            (
                "RESTACT_MCP_HOSTS",
                "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9",
            ),
            ("RESTACT_MCP_BEARER_BETAHOST", EXPLICIT),
        ],
        false,
    );
    assert_plaintext_refused("HOSTS entry + its bearer", &r, "192.0.2.1");
    assert!(
        r.2.contains("betahost"),
        "the refusal must name the entry: {}",
        r.2
    );
    assert!(
        !r.2.contains("alphahost"),
        "the loopback entry is not the offender: {}",
        r.2
    );
}

// The global RESTACT_MCP_BEARER applies to every entry without its own override once
// RESTACT_MCP_SHARED_BEARER acknowledges sharing it.
#[test]
fn a_hosts_entry_on_remote_http_takes_the_global_bearer_and_is_refused() {
    let r = probe(
        &[
            (
                "RESTACT_MCP_HOSTS",
                "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9",
            ),
            ("RESTACT_MCP_BEARER", EXPLICIT),
            ("RESTACT_MCP_SHARED_BEARER", "1"),
        ],
        false,
    );
    assert_plaintext_refused("HOSTS entry + global bearer", &r, "192.0.2.1");
    assert!(r.2.contains("betahost"), "{}", r.2);
}

// Each entry is checked on its own: the bearer belongs to the loopback entry only.
#[test]
fn a_remote_http_hosts_entry_without_a_bearer_and_without_listen_starts() {
    let r = probe(
        &[
            (
                "RESTACT_MCP_HOSTS",
                "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9",
            ),
            ("RESTACT_MCP_BEARER_ALPHAHOST", EXPLICIT),
        ],
        false,
    );
    assert_started("HOSTS: bearer on the loopback entry only", &r);
    let r = probe(
        &[("RESTACT_MCP_HOSTS", "betahost=http://192.0.2.1:9")],
        false,
    );
    assert_started("HOSTS: no bearer at all", &r);
}

#[test]
fn a_remote_http_hosts_entry_under_listen_is_refused_and_named() {
    let r = probe(
        &[(
            "RESTACT_MCP_HOSTS",
            "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9",
        )],
        true,
    );
    assert_plaintext_refused("HOSTS + LISTEN", &r, "192.0.2.1");
    assert!(r.2.contains("betahost"), "{}", r.2);
}

#[test]
fn a_hosts_entry_with_a_bearer_on_remote_http_starts_with_the_opt_out() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "betahost=http://192.0.2.1:9"),
            ("RESTACT_MCP_BEARER_BETAHOST", EXPLICIT),
            ("RESTACT_MCP_ALLOW_PLAINTEXT", "1"),
        ],
        false,
    );
    assert_started("HOSTS + bearer + opt-out", &r);
}

// Parsed as the host parses RESTACT_PG_ALLOW_PLAINTEXT: a switch, not "any value".
#[test]
fn the_opt_out_is_a_switch_a_garbage_value_is_refused_not_ignored() {
    for bad in ["maybe", "2", "enabled"] {
        // Even a target that needs no opt-out: a bad value is a config error, not a no-op.
        let r = probe(
            &[
                ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1"),
                ("RESTACT_MCP_ALLOW_PLAINTEXT", bad),
            ],
            false,
        );
        assert_eq!(
            r.0,
            Some(2),
            "value {bad:?}: wanted exit 2; stderr: {}",
            r.2
        );
        assert!(r.1.is_empty(), "value {bad:?}: stdout: {}", r.1);
        assert!(
            r.2.contains("RESTACT_MCP_ALLOW_PLAINTEXT"),
            "value {bad:?}: must name the variable: {}",
            r.2
        );
    }
}

#[test]
fn the_opt_out_accepts_the_hosts_truthy_spellings_and_false_keeps_the_rule() {
    for yes in ["true", "on", "yes"] {
        let r = probe(
            &[
                ("RESTACT_MCP_HOST_URL", OFF_BOX),
                ("RESTACT_MCP_BEARER", EXPLICIT),
                ("RESTACT_MCP_ALLOW_PLAINTEXT", yes),
            ],
            false,
        );
        assert_started(yes, &r);
    }
    for no in ["0", "false", "off", "no"] {
        let r = probe(
            &[
                ("RESTACT_MCP_HOST_URL", OFF_BOX),
                ("RESTACT_MCP_BEARER", EXPLICIT),
                ("RESTACT_MCP_ALLOW_PLAINTEXT", no),
            ],
            false,
        );
        assert_plaintext_refused(no, &r, "192.0.2.1");
    }
}

// ---- review round 1, I1: an unusable target URL fails closed, token or not -----------------------

/// A rejected target URL: exit 2, nothing on stdout, names the variable (or the HOSTS entry), says
/// the URL is invalid, and never echoes `secret`.
fn assert_url_refused(label: &str, r: &(Option<i32>, String, String), names: &str, secret: &str) {
    assert_eq!(r.0, Some(2), "{label}: wanted exit 2; stderr: {}", r.2);
    assert!(r.1.is_empty(), "{label}: nothing may reach stdout: {}", r.1);
    assert!(r.2.contains(names), "{label}: must name {names}: {}", r.2);
    assert!(
        r.2.contains("invalid server URL"),
        "{label}: must say the URL is invalid: {}",
        r.2
    );
    assert!(
        !r.2.contains("plain http"),
        "{label}: wrong message: {}",
        r.2
    );
    if !secret.is_empty() {
        assert!(!r.2.contains(secret), "{label}: echoed the value: {}", r.2);
    }
}

#[test]
fn host_url_without_a_host_and_with_a_bearer_is_refused() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOST_URL", "http://"),
            ("RESTACT_MCP_BEARER", EXPLICIT),
        ],
        false,
    );
    assert_url_refused("http:// + BEARER", &r, "RESTACT_MCP_HOST_URL", EXPLICIT);
}

#[test]
fn host_url_without_a_host_and_no_token_is_refused() {
    let r = probe(&[("RESTACT_MCP_HOST_URL", "http:///")], false);
    assert_url_refused("http:///", &r, "RESTACT_MCP_HOST_URL", "");
}

#[test]
fn a_hosts_entry_without_a_host_is_refused_by_name() {
    let r = probe(
        &[("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1,beta=http://")],
        false,
    );
    assert_url_refused("HOSTS beta", &r, "beta", "");
}

#[test]
fn credentials_in_an_https_target_get_the_url_message_and_are_not_echoed() {
    let r = probe(
        &[("RESTACT_MCP_HOST_URL", "https://u:pw-secret@192.0.2.1:9")],
        false,
    );
    assert_url_refused("userinfo", &r, "RESTACT_MCP_HOST_URL", "pw-secret");
    let r = probe(
        &[("RESTACT_MCP_HOSTS", "gamma=http://u:pw-secret@127.0.0.1:9")],
        false,
    );
    assert_url_refused("userinfo HOSTS", &r, "gamma", "pw-secret");
}

// ---- review round 2, I3: a malformed RESTACT_MCP_HOSTS entry never echoes its text ---------------

#[test]
fn a_malformed_hosts_entry_exits_2_and_never_echoes_its_text() {
    for raw in [
        "https://u:pw-secret@x.example",
        "=https://u:pw-secret@x.example",
        "https://u:pw-secret@x.example/?a=b",
    ] {
        let r = probe(&[("RESTACT_MCP_HOSTS", raw)], false);
        assert_eq!(r.0, Some(2), "{raw}: wanted exit 2; stderr: {}", r.2);
        assert!(r.1.is_empty(), "{raw}: nothing may reach stdout: {}", r.1);
        assert!(
            r.2.contains("RESTACT_MCP_HOSTS"),
            "{raw}: must name the variable: {}",
            r.2
        );
        assert!(!r.2.contains("pw-secret"), "{raw}: echoed: {}", r.2);
    }
}

#[test]
fn a_malformed_second_hosts_entry_is_named_by_position() {
    let r = probe(
        &[(
            "RESTACT_MCP_HOSTS",
            "alpha=http://127.0.0.1:1,https://u:pw-secret@x.example",
        )],
        false,
    );
    assert_eq!(r.0, Some(2), "stderr: {}", r.2);
    assert!(r.2.contains("entry 2"), "must name the position: {}", r.2);
    assert!(!r.2.contains("pw-secret"), "echoed: {}", r.2);
}

// ---- restact#650: every configuration error of `restact mcp` exits 2 -------------------------------

#[test]
fn every_bridge_configuration_error_exits_2_with_nothing_on_stdout() {
    let cases: &[(&str, &str)] = &[
        ("RESTACT_MCP_LISTEN", "not-a-socket-addr"),
        ("RESTACT_MCP_LISTEN", "0.0.0.0:9"),
        ("RESTACT_MCP_REQUEST_TIMEOUT_SECS", "0"),
        ("RESTACT_MCP_REQUEST_TIMEOUT_SECS", "soon"),
        ("RESTACT_MCP_MAX_SOURCE_BYTES", "0"),
        ("RESTACT_MCP_MAX_SOURCE_BYTES", "big"),
        ("RESTACT_MCP_MAX_BLOB_BYTES", "0"),
        ("RESTACT_MCP_MAX_BLOB_BYTES", "big"),
        ("RESTACT_MCP_PAGE_SIZE", "0"),
        ("RESTACT_MCP_PAGE_SIZE", "many"),
    ];
    for (var, value) in cases {
        let r = probe(&[(var, value)], false);
        assert_eq!(r.0, Some(2), "{var}={value}: wanted exit 2; stderr: {}", r.2);
        assert!(r.1.is_empty(), "{var}={value}: stdout: {}", r.1);
        assert!(r.2.contains(var), "{var}={value}: must name the variable: {}", r.2);
    }
}

// The bad-LISTEN rows with no host chosen must fail on their own error, not on the no-host refusal.
#[test]
fn bad_listen_values_report_their_own_error_not_the_no_host_refusal() {
    let cases: &[(&str, &str)] = &[
        ("not-an-addr", "must be a host:port socket address"),
        ("0.0.0.0:9379", "RESTACT_MCP_ALLOW_NONLOOPBACK"),
    ];
    for (value, wanted) in cases {
        let r = probe(&[("RESTACT_MCP_LISTEN", value)], false);
        assert_eq!(r.0, Some(2), "{value}: stderr: {}", r.2);
        assert!(r.2.contains(wanted), "{value}: wanted {wanted:?}: {}", r.2);
        assert!(!r.2.contains("needs a chosen host"), "{value}: wrong refusal: {}", r.2);
    }
}

// ---- restact#650 review: RESTACT_MCP_OPENAPI errors ---------------------------------------------------

#[test]
fn a_credentialed_openapi_url_is_never_printed() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_OPENAPI", "http://u:pw-secret@127.0.0.1:1/openapi.json?k=pw-secret"),
        ],
        true,
    );
    // Listen mode keeps the bridge up, so a URL failure is told from a startup refusal.
    assert_eq!(r.0, None, "the bridge must keep running: {}", r.2);
    assert!(r.2.contains("bridging ["), "{}", r.2);
    assert!(
        r.2.contains("fetching/parsing OpenAPI document"),
        "the fetch failure must be reported: {}",
        r.2
    );
    assert!(
        r.2.contains("OpenAPI document source"),
        "the source line must be printed: {}",
        r.2
    );
    assert!(!r.2.contains("pw-secret"), "stderr echoed the secret: {}", r.2);
    assert!(!r.1.contains("pw-secret"), "stdout echoed the secret: {}", r.1);
}

#[test]
fn a_credentialed_per_host_openapi_url_is_never_printed() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1"),
            (
                "RESTACT_MCP_OPENAPI_ALPHA",
                "http://u:pw-secret@127.0.0.1:1/openapi.json",
            ),
        ],
        false,
    );
    assert!(r.2.contains("fetching/parsing OpenAPI document"), "{}", r.2);
    assert!(!r.2.contains("pw-secret"), "stderr echoed the secret: {}", r.2);
}

#[test]
fn an_openapi_url_that_does_not_parse_is_not_printed() {
    let r = probe(&[("RESTACT_MCP_OPENAPI", "http://pw-secret@[::1")], false);
    assert!(!r.2.contains("pw-secret"), "stderr echoed the value: {}", r.2);
}

#[test]
fn a_missing_or_unparsable_local_openapi_file_exits_2() {
    let work = Work::new("650-openapi");
    let bad = work.0.join("bad.json");
    std::fs::write(&bad, "{garbage").unwrap();
    for path in [
        "/nonexistent-650/openapi.json".to_string(),
        bad.display().to_string(),
    ] {
        let r = probe(&[("RESTACT_MCP_OPENAPI", &path)], false);
        assert_eq!(r.0, Some(2), "{path}: wanted exit 2; stderr: {}", r.2);
        assert!(r.1.is_empty(), "{path}: stdout: {}", r.1);
        assert!(r.2.contains("OpenAPI"), "{path}: {}", r.2);
    }
}

// ---- review round 1: URL classification, host-supplied text, discovery-advertised fetches ---------

#[test]
fn an_openapi_url_the_parser_accepts_is_a_url_whatever_its_spelling() {
    for value in [
        "HTTPS://u:pw-secret@127.0.0.1:1/openapi.json",
        "Http://u:pw-secret@127.0.0.1:1/openapi.json",
        " http://u:pw-secret@127.0.0.1:1/openapi.json",
        "\thttp://u:pw-secret@127.0.0.1:1/openapi.json",
        "https:/u:pw-secret@127.0.0.1:1/openapi.json",
    ] {
        let r = probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", value)], true);
        assert_eq!(r.0, None, "{value:?}: the bridge must keep running: {}", r.2);
        assert!(
            r.2.contains("fetching/parsing OpenAPI document"),
            "{value:?}: must be fetched as a URL, not opened as a file: {}",
            r.2
        );
        assert!(!r.2.contains("OpenAPI file"), "{value:?}: {}", r.2);
        assert!(!r.2.contains("pw-secret"), "{value:?}: stderr echoed the secret: {}", r.2);
        assert!(!r.1.contains("pw-secret"), "{value:?}: stdout: {}", r.1);
    }
    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1"),
            (
                "RESTACT_MCP_OPENAPI_ALPHA",
                "HTTPS://u:pw-secret@127.0.0.1:1/openapi.json",
            ),
        ],
        true,
    );
    assert!(r.2.contains("fetching/parsing OpenAPI document"), "{}", r.2);
    assert!(!r.2.contains("pw-secret"), "per-host: {}", r.2);
}

#[test]
fn a_credentialed_non_http_url_is_not_echoed_by_the_file_branch() {
    let r = probe(
        &[("RESTACT_MCP_OPENAPI", "ftp://u:pw-secret@127.0.0.1:1/openapi.json")],
        false,
    );
    assert_eq!(r.0, Some(2), "{}", r.2);
    assert!(!r.2.contains("pw-secret"), "stderr echoed the secret: {}", r.2);
}

#[test]
fn host_supplied_openapi_text_cannot_inject_escapes_or_forged_lines() {
    let work = Work::new("650-s1");
    let doc = work.0.join("hostile.json");
    std::fs::write(
        &doc,
        r#"{"paths":{"/ws/{id}:a\u001b[31m\nrestact mcp: FORGED":{"get":{"x-restact-verb":{"kind":"action"}}}}}"#,
    )
    .unwrap();
    let r = probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", doc.to_str().unwrap())], true);
    assert!(r.2.contains("x-restact-verb declares"), "the warning must fire: {}", r.2);
    assert!(!r.2.contains('\u{1b}'), "an ESC byte reached stderr: {:?}", r.2);
    assert!(
        !r.2.lines().any(|l| l.starts_with("restact mcp: FORGED")),
        "a forged line reached stderr: {:?}",
        r.2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_credentialed_discovery_advertised_openapi_url_is_never_printed() {
    for advertised in [
        // The host is the stub itself, so the port is filled in below.
        "http://u:pw-secret@127.0.0.1:{port}/loop?k=pw-secret",
        "http://pw-secret@[bad",
    ] {
        let template = advertised.to_string();
        let host = mock_router(move |req| {
            if req.path.starts_with("/.well-known/restact") {
                let port = req
                    .header("host")
                    .and_then(|h| h.rsplit(':').next().map(str::to_string))
                    .unwrap_or_default();
                let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
                doc["service"]["openapi"] =
                    serde_json::Value::String(template.replace("{port}", &port));
                json_reply(200, &doc)
            } else if req.path.starts_with("/loop") {
                (302, "location: /loop?k=pw-secret\r\n".to_string(), Vec::new())
            } else {
                json_reply(404, &serde_json::json!({}))
            }
        })
        .await;
        let url = host.url.clone();
        let r = tokio::task::spawn_blocking(move || {
            probe(&[("RESTACT_MCP_HOST_URL", url.as_str())], true)
        })
        .await
        .unwrap();
        assert!(
            r.2.contains("discovery-advertised OpenAPI"),
            "{advertised}: the failure must be reported: {}",
            r.2
        );
        assert!(!r.2.contains("pw-secret"), "{advertised}: echoed: {}", r.2);
    }
}

#[test]
fn the_unparsable_openapi_url_message_names_its_variable() {
    let r = probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", "http://pw-secret@[::1")], true);
    assert!(r.2.contains("RESTACT_MCP_OPENAPI"), "{}", r.2);
    assert!(!r.2.contains("pw-secret"), "{}", r.2);
    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1"),
            ("RESTACT_MCP_OPENAPI_ALPHA", "http://pw-secret@[::1"),
        ],
        true,
    );
    assert!(r.2.contains("RESTACT_MCP_OPENAPI_ALPHA"), "{}", r.2);
}

// ---- review round 2 ---------------------------------------------------------------------------------

/// Everything the listening bridge wrote to stderr in `work`, across its attempts.
fn listen_stderr(work: &Work) -> String {
    let mut all = String::new();
    for entry in std::fs::read_dir(&work.0).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "stderr") {
            all.push_str(&std::fs::read_to_string(path).unwrap_or_default());
        }
    }
    all
}

fn assert_clean(label: &str, stderr: &str) {
    assert!(!stderr.contains('\u{1b}'), "{label}: an ESC byte reached stderr: {stderr:?}");
    assert!(
        !stderr.lines().any(|l| l.starts_with("restact mcp: FORGED")),
        "{label}: a forged line reached stderr: {stderr:?}"
    );
}

const HOSTILE: &str = "\u{1b}[31m\nrestact mcp: FORGED";

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_duplicated_route_cannot_inject_into_the_collision_warning() {
    let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
    let mut verb = doc["verbs"][0].clone();
    verb["route"] = serde_json::Value::String(format!("x:y{HOSTILE} ROUTE"));
    doc["verbs"] = serde_json::json!([verb.clone(), verb]);
    let host = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await;
    let work = Work::new("650-i5");
    let url = host.url.clone();
    bounded(listen_run(&work, &[], &[("RESTACT_MCP_HOST_URL", url.as_str())], &host)).await;
    let stderr = listen_stderr(&work);
    assert!(stderr.contains("tool name collision"), "the warning must fire: {stderr:?}");
    assert_clean("collision", &stderr);
}

#[test]
fn every_openapi_document_warning_cleans_a_hostile_path_key() {
    let work = Work::new("650-n13");
    let doc = work.0.join("hostile.json");
    let key = |tag: &str| format!("/ws/{{id}}:{tag}{HOSTILE} {tag}");
    let dangling = serde_json::json!({"$ref": "#/components/schemas/Nope"});
    let body = serde_json::json!({"paths": {
        key("a"): {"get": {"x-restact-verb": {},
            "requestBody": {"content": {"application/json": {"schema": dangling}}}}},
        key("b"): {"get": {"x-restact-verb": {},
            "requestBody": {"content": {"application/json": {"schema": {"type": "string"}}}}}},
        key("c"): {"get": {"x-restact-verb": {},
            "responses": {"200": {"content": {"application/json": {"schema": dangling}}}}}},
    }})
    .to_string();
    std::fs::write(&doc, body).unwrap();
    let r = probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", doc.to_str().unwrap())], true);
    assert!(r.2.contains("unresolvable"), "{}", r.2);
    assert!(r.2.contains("not a JSON object"), "{}", r.2);
    assert_clean("document warnings", &r.2);
}

// A parse error quotes the document as a multi-line snippet. Each warning must stay on one line.
fn assert_snippet_free(label: &str, stderr: &str) {
    assert_clean(label, stderr);
    for l in stderr.lines() {
        let t = l.trim_start();
        let numbered = t.split_once(" | ").is_some_and(|(n, _)| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        });
        assert!(
            !t.starts_with("--> <input>") && !numbered,
            "{label}: a snippet line leaked onto its own line: {l:?} in {stderr:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_openapi_body_cannot_split_the_error_warning_across_lines() {
    let body = format!("a: 1\nb: {HOSTILE}\n  c: [unclosed\nd: 2\n");
    let host = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
            doc["service"]["openapi"] = serde_json::Value::String("/oa".to_string());
            json_reply(200, &doc)
        } else if req.path.starts_with("/oa") {
            (200, "content-type: application/yaml\r\n".to_string(), body.clone().into_bytes())
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await;
    let base = host.url.clone();
    let advertised = tokio::task::spawn_blocking({
        let base = base.clone();
        move || probe(&[("RESTACT_MCP_HOST_URL", base.as_str())], true)
    })
    .await
    .unwrap();
    let line = advertised
        .2
        .lines()
        .find(|l| l.contains("fetching discovery-advertised OpenAPI document"))
        .unwrap_or_else(|| panic!("the warning must fire: {:?}", advertised.2));
    assert!(line.contains("falling back to conventional probing"), "split: {line:?}");
    assert_snippet_free("advertised", &advertised.2);

    let env_url = format!("{base}/oa");
    let named = tokio::task::spawn_blocking(move || {
        probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", env_url.as_str())], true)
    })
    .await
    .unwrap();
    let line = named
        .2
        .lines()
        .find(|l| l.contains("fetching/parsing OpenAPI document"))
        .unwrap_or_else(|| panic!("the warning must fire: {:?}", named.2));
    assert!(line.contains("continuing without derived schemas"), "split: {line:?}");
    assert_snippet_free("env url", &named.2);
}

#[test]
fn an_openapi_value_with_userinfo_but_no_scheme_is_not_echoed() {
    for value in [
        "//u:pw-secret@127.0.0.1:1/x",
        "u:pw-secret@127.0.0.1:1/x",
        "file://u:pw-secret@h/x",
        "file://u:pw-secret@h",
    ] {
        let r = probe(&[("RESTACT_MCP_OPENAPI", value)], false);
        assert_eq!(r.0, Some(2), "{value}: {}", r.2);
        assert!(!r.2.contains("pw-secret"), "{value}: echoed: {}", r.2);
        assert!(
            r.2.contains("the OpenAPI file named by RESTACT_MCP_OPENAPI"),
            "{value}: must name the variable: {}",
            r.2
        );
    }
}
