//! restact#486, T9: which token `restact mcp` takes from the environment and the selected context,
//! config trust, plaintext rules, URL validation, configuration errors, and log sanitization.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::kill_on_drop::SpawnOwned as _;
use crate::ports::free_port;
use restact::testing::{bounded, json_reply, mock_router, MockHost};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const STORED: &str = "stored-context-token";
const ENV_TOKEN: &str = "restact-token-from-env";
const EXPLICIT: &str = "explicit-mcp-bearer";
const OFF_BOX: &str = "http://192.0.2.1:9";
const BIND_ERR: &str = "binding RESTACT_MCP_LISTEN address";
const BIND_ATTEMPTS: u32 = 5;
const SIGNALED: i32 = -1;
const HOSTILE: &str = "\u{1b}[31m\nrestact mcp: FORGED";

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

fn add_context(work: &Work, url: &str) {
    add_context_with(work, url, &[]);
}

fn add_context_with(work: &Work, url: &str, extra: &[&str]) {
    let mut args = vec!["context", "add", "c", "--url", url, "--token-stdin", "--use"];
    args.extend_from_slice(extra);
    let mut child = base_cmd(&args, &work.config())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn_owned()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{STORED}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "context add: {}", String::from_utf8_lossy(&out.stderr));
    for f in ["config.toml", "credentials.toml"] {
        let p = work.0.join(f);
        if p.exists() {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

fn untrusted(work: &Work) {
    std::fs::set_permissions(work.config(), std::fs::Permissions::from_mode(0o664)).unwrap();
}

fn run_stdio(work: &Work, envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut cmd = base_cmd(&["mcp"], &work.config());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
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
            (200, "content-type: application/json\r\n".into(), DISCOVERY.as_bytes().to_vec())
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await
}

async fn post(port: u16, body: &str, sid: Option<&str>) -> std::io::Result<(String, String)> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(sid) = sid {
        req.push_str(&format!("mcp-session-id: {sid}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        match tokio::time::timeout(Duration::from_secs(2), s.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok(match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h.into(), b.into()),
        None => (text, String::new()),
    })
}

/// The session id `child`'s bridge answers `initialize` with, or how the child ended. An accepted connection
/// alone does not show that the bridge is the one listening.
async fn bridge_session(port: u16, child: &mut Child, stderr_of: &dyn Fn() -> String) -> Result<String, ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let answer = post(port, r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#, None).await;
        if let Some(status) = child.try_wait().unwrap() {
            return Err(status);
        }
        if let Ok((head, body)) = &answer {
            let sid = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("mcp-session-id:").map(|v| v.trim().to_string()));
            if let Some(sid) = sid {
                return Ok(sid);
            }
            assert!(head.is_empty(), "initialize missing sid; head={head:?} body={body:?}; stderr: {}", stderr_of());
        }
        assert!(
            Instant::now() < deadline,
            "no session from the bridge; last answer: {answer:?}; stderr: {}",
            stderr_of()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn listen_run(
    work: &Work,
    extra_args: &[&str],
    envs: &[(&str, &str)],
    host: &MockHost,
) -> Vec<restact::testing::CapturedRequest> {
    let mut args = vec!["mcp"];
    args.extend_from_slice(extra_args);
    let mut attempts = 0;
    let (mut child, port, sid, err_path) = loop {
        attempts += 1;
        let port = free_port();
        let err_path = work.0.join(format!("listen-{attempts}.stderr"));
        let mut cmd = base_cmd(&args, &work.config());
        cmd.env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&err_path).unwrap())
            .spawn_owned()
            .unwrap();
        let stderr_of = || std::fs::read_to_string(&err_path).unwrap_or_default();
        match bridge_session(port, &mut child, &stderr_of).await {
            Ok(sid) => break (child, port, sid, err_path),
            Err(status) => {
                let stderr = stderr_of();
                assert!(
                    stderr.contains(BIND_ERR) && attempts < BIND_ATTEMPTS,
                    "bridge exited ({status}); stderr: {stderr}"
                );
            }
        }
    };
    for body in [
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
    ] {
        if let Err(e) = post(port, body, Some(&sid)).await {
            let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
            panic!("{body}: {e}; the bridge's exit: {:?}; stderr: {stderr}", child.try_wait());
        }
    }
    child.kill().unwrap();
    let status = child.wait().unwrap();
    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
    assert_eq!(status.signal(), Some(9), "the bridge ended by itself ({status}); stderr: {stderr}");
    host.requests()
}

#[tokio::test]
async fn a_leftover_listener_is_not_taken_for_the_bridge() {
    let port = free_port();
    let leftover = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let mut bridge = Command::new("sleep").arg("30").spawn_owned().unwrap();
    let served = std::thread::spawn(move || {
        use std::io::Read;
        drop(leftover.accept().unwrap());
        drop(leftover);
        std::thread::sleep(Duration::from_millis(300));
        // A process another test is starting can still hold a copy of the leftover.
        let listener = loop {
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => break l,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let (mut s, _) = listener.accept().unwrap();
        // The whole request is read first: closing with unread bytes resets the connection.
        let mut request = Vec::new();
        while !request.ends_with(b"}}}") {
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "the request ended early");
            request.extend_from_slice(&chunk[..n]);
        }
        s.write_all(b"HTTP/1.1 200 OK\r\nMcp-Session-Id: s1\r\nContent-Length: 0\r\n\r\n").unwrap();
    });
    let session = bounded(bridge_session(port, &mut bridge, &String::new)).await;
    assert_eq!(session.unwrap(), "s1");
    served.join().unwrap();
    let _ = bridge.kill();
    let _ = bridge.wait();
}

#[tokio::test]
async fn a_bridge_that_ended_is_reported_with_its_exit() {
    let mut bridge = Command::new("sh").args(["-c", "exit 3"]).spawn_owned().unwrap();
    let ended = bounded(bridge_session(free_port(), &mut bridge, &String::new)).await;
    assert_eq!(ended.unwrap_err().code(), Some(3));
}

fn answers_initialize(port: u16) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let body = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
    let req = format!("POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_ascii_lowercase().contains("mcp-session-id:")
}

fn run_listening(work: &Work) -> (Option<i32>, String) {
    for attempt in 1..=BIND_ATTEMPTS {
        let port = free_port();
        let mut child = base_cmd(&["mcp"], &work.config())
            .env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn_owned()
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
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if attempt < BIND_ATTEMPTS && err.contains(BIND_ERR) {
            continue;
        }
        return (code.flatten(), err);
    }
    unreachable!()
}

fn probe(envs: &[(&str, &str)], listen: bool) -> (Option<i32>, String, String) {
    for attempt in 1..=BIND_ATTEMPTS {
        let work = Work::new(&format!("640-env-{}", free_port()));
        let mut cmd = base_cmd(&["mcp"], &work.config());
        if listen {
            cmd.env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{}", free_port()));
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().unwrap();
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
        let r = (
            code.map(|c| c.unwrap_or(SIGNALED)),
            read(child.stdout.as_mut().map(|p| p as &mut dyn std::io::Read)),
            read(child.stderr.as_mut().map(|p| p as &mut dyn std::io::Read)),
        );
        if listen && attempt < BIND_ATTEMPTS && r.2.contains(BIND_ERR) {
            continue;
        }
        return r;
    }
    unreachable!()
}

/// `what` for a failed test's message, without the fixture credentials.
fn shown(what: impl std::fmt::Debug) -> String {
    format!("{what:?}").replace(EXPLICIT, "***").replace("pw-secret", "***")
}

fn assert_refused(label: &str, r: &(Option<i32>, String, String)) {
    assert!(r.0 == Some(2) && r.2.contains("chmod") && r.1.is_empty(), "{label}: {}", shown(r));
}

fn assert_plaintext_refused(label: &str, r: &(Option<i32>, String, String), host: &str) {
    assert!(
        r.0 == Some(2)
            && r.1.is_empty()
            && r.2.contains("plain http")
            && r.2.contains(host)
            && r.2.contains("RESTACT_MCP_ALLOW_PLAINTEXT")
            && !r.2.contains(EXPLICIT),
        "{label}: {}",
        shown(r)
    );
}

fn assert_started(label: &str, r: &(Option<i32>, String, String)) {
    assert!(
        r.0 != Some(2)
            && r.0 != Some(SIGNALED)
            && !r.2.contains("plain http")
            && !r.2.contains("RESTACT_MCP_ALLOW_PLAINTEXT")
            && (r.0.is_none() || r.2.contains("bridging [")),
        "{label}: {}",
        shown(r)
    );
}

fn assert_url_refused(label: &str, r: &(Option<i32>, String, String), names: &str, secret: &str) {
    assert!(
        r.0 == Some(2)
            && r.1.is_empty()
            && r.2.contains(names)
            && r.2.contains("invalid server URL")
            && !r.2.contains("plain http"),
        "{label}: {}",
        shown(r)
    );
    if !secret.is_empty() {
        assert!(!r.2.contains(secret), "{label}: echoed the credential: {}", shown(r));
    }
}

fn assert_clean(label: &str, stderr: &str) {
    assert!(
        !stderr.contains('\u{1b}') && !stderr.lines().any(|l| l.starts_with("restact mcp: FORGED")),
        "{label}: {stderr:?}"
    );
}

fn assert_snippet_free(label: &str, stderr: &str) {
    assert_clean(label, stderr);
    for l in stderr.lines() {
        let t = l.trim_start();
        let numbered = t.split_once(" | ").is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        assert!(!t.starts_with("--> <input>") && !numbered, "{label}: snippet line {l:?}");
    }
}

#[test]
fn config_trust_and_json_startup_usage_errors() {
    let work = Work::new("b2-n1");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    assert_refused("RESTACT_TOKEN", &run_stdio(&work, &[("RESTACT_TOKEN", ENV_TOKEN)]));
    assert_refused("stored token", &run_stdio(&work, &[]));
    assert_refused("RESTACT_MCP_BEARER", &run_stdio(&work, &[("RESTACT_MCP_BEARER", EXPLICIT)]));
    let port = free_port().to_string();
    assert_refused("LISTEN + context url", &run_stdio(&work, &[("RESTACT_MCP_LISTEN", &format!("127.0.0.1:{port}"))]));

    // Ad hoc --url does not read config trust.
    let o = base_cmd(&["mcp", "--url", "http://127.0.0.1:1"], &work.config())
        .env("RESTACT_TOKEN", ENV_TOKEN)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_ne!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));

    // --json startup usage errors stay off stdout for `restact mcp`, stay on stdout for `get`.
    let w6 = Work::new("m6");
    let run = |args: &[&str], envs: &[(&str, &str)]| {
        let mut cmd = base_cmd(args, &w6.config());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null()).output().unwrap()
    };
    let o1 = run(&["--json", "mcp", "--url", "http://127.0.0.1:1"], &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1")]);
    assert!(o1.status.code() == Some(2) && o1.stdout.is_empty() && !o1.stderr.is_empty());
    let o2 = run(&["--json", "mcp", "--bogus-flag"], &[]);
    assert!(o2.status.code() == Some(2) && o2.stdout.is_empty());
    let o3 = run(&["--json", "get", "--bogus-flag"], &[]);
    assert!(o3.status.code() == Some(2) && !o3.stdout.is_empty());
}

#[test]
fn listen_with_an_ad_hoc_url_does_not_read_the_config_trust() {
    let work = Work::new("n1-adhoc");
    add_context(&work, "http://127.0.0.1:1");
    untrusted(&work);
    for attempt in 1..=BIND_ATTEMPTS {
        let port = free_port();
        let err_path = work.0.join(format!("adhoc-{attempt}.stderr"));
        let mut child = base_cmd(&["mcp", "--url", "http://127.0.0.1:1"], &work.config())
            .env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&err_path).unwrap())
            .spawn_owned()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let exited = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if answers_initialize(port) {
                return;
            }
            assert!(Instant::now() < deadline, "never answered initialize on {port}");
            std::thread::sleep(Duration::from_millis(100));
        };
        let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
        assert!(stderr.contains(BIND_ERR) && attempt < BIND_ATTEMPTS, "exited {exited:?}: {stderr}");
    }
}

#[tokio::test]
async fn listen_token_lending_stored_env_and_explicit() {
    let auth = |reqs: &[restact::testing::CapturedRequest]| {
        reqs.iter().filter_map(|r| r.header("authorization").map(str::to_string)).collect::<Vec<_>>()
    };

    // Stored context token not lent.
    let h1 = host().await;
    let w1 = Work::new("b3-stored");
    add_context(&w1, &h1.url);
    let r1 = bounded(listen_run(&w1, &[], &[], &h1)).await;
    assert!(!r1.is_empty() && auth(&r1).is_empty());

    // RESTACT_TOKEN not lent.
    let h2 = host().await;
    let w2 = Work::new("b3-env");
    let r2 = bounded(listen_run(&w2, &["--url", &h2.url], &[("RESTACT_TOKEN", ENV_TOKEN)], &h2)).await;
    assert!(!r2.is_empty() && auth(&r2).is_empty());

    // Explicit RESTACT_MCP_BEARER is lent.
    let h3 = host().await;
    let w3 = Work::new("b3-explicit");
    add_context(&w3, &h3.url);
    let r3 = bounded(listen_run(
        &w3,
        &[],
        &[("RESTACT_MCP_BEARER", EXPLICIT), ("RESTACT_MCP_ALLOW_SHARED_LISTENER", "1")],
        &h3,
    ))
    .await;
    let seen = auth(&r3);
    assert!(!r3.is_empty() && !seen.is_empty() && seen.iter().all(|a| a == &format!("Bearer {EXPLICIT}")));
}

#[test]
fn listen_plaintext_context_and_ad_hoc_hints() {
    // Refused without allow-plaintext.
    let w1 = Work::new("m1");
    add_context(&w1, OFF_BOX);
    let (code, stderr) = run_listening(&w1);
    assert!(code == Some(2) && stderr.contains("plain http"), "{stderr}");

    // Ad hoc --url under LISTEN & under `get` get ad-hoc hint; context target keeps context hint.
    let w_adhoc = Work::new("640-hints");
    let o1 = base_cmd(&["mcp", "--url", OFF_BOX], &w_adhoc.config())
        .env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{}", free_port()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let e1 = String::from_utf8_lossy(&o1.stderr);
    assert!(
        o1.status.code() == Some(2)
            && o1.stdout.is_empty()
            && e1.contains("plain http://")
            && e1.contains("add a context with `--allow-plaintext`")
            && !e1.contains("on the context"),
        "{e1}"
    );

    let o2 = base_cmd(&["get", "--url", OFF_BOX, "x"], &w_adhoc.config())
        .env("RESTACT_TOKEN", ENV_TOKEN)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let e2 = String::from_utf8_lossy(&o2.stderr);
    assert!(
        o2.status.code() == Some(2)
            && e2.contains("add a context with `--allow-plaintext`")
            && !e2.contains("on the context"),
        "{e2}"
    );

    let o3 = base_cmd(&["get", "x"], &w1.config()).stdin(Stdio::null()).output().unwrap();
    let e3 = String::from_utf8_lossy(&o3.stderr);
    assert!(o3.status.code() == Some(2) && e3.contains("allow-plaintext") && e3.contains("context"), "{e3}");

    // Starts with --allow-plaintext and on loopback http.
    let w2 = Work::new("m1-allow");
    add_context_with(&w2, OFF_BOX, &["--allow-plaintext"]);
    assert_eq!(run_listening(&w2).0, None);
    let w3 = Work::new("m1-loop");
    add_context(&w3, "http://127.0.0.1:1");
    assert_eq!(run_listening(&w3).0, None);
}

#[test]
fn plaintext_env_refusals_host_url_hosts_and_switches() {
    let r = probe(&[("RESTACT_MCP_HOST_URL", OFF_BOX), ("RESTACT_MCP_BEARER", EXPLICIT)], false);
    assert_plaintext_refused("HOST_URL + BEARER", &r, "192.0.2.1");

    let r = probe(&[("RESTACT_MCP_HOST_URL", OFF_BOX)], true);
    assert_plaintext_refused("HOST_URL + LISTEN", &r, "192.0.2.1");

    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9"),
            ("RESTACT_MCP_BEARER_BETAHOST", EXPLICIT),
        ],
        false,
    );
    assert_plaintext_refused("HOSTS entry + its bearer", &r, "192.0.2.1");
    assert!(r.2.contains("betahost") && !r.2.contains("alphahost"));

    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9"),
            ("RESTACT_MCP_BEARER", EXPLICIT),
            ("RESTACT_MCP_SHARED_BEARER", "1"),
        ],
        false,
    );
    assert_plaintext_refused("HOSTS entry + global bearer", &r, "192.0.2.1");
    assert!(r.2.contains("betahost"));

    let r = probe(&[("RESTACT_MCP_HOSTS", "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9")], true);
    assert_plaintext_refused("HOSTS + LISTEN", &r, "192.0.2.1");
    assert!(r.2.contains("betahost"));

    for bad in ["maybe", "2", "enabled"] {
        let r = probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1"), ("RESTACT_MCP_ALLOW_PLAINTEXT", bad)], false);
        assert!(r.0 == Some(2) && r.1.is_empty() && r.2.contains("RESTACT_MCP_ALLOW_PLAINTEXT"), "{bad}");
    }
    for no in ["0", "false", "off", "no"] {
        let r = probe(
            &[("RESTACT_MCP_HOST_URL", OFF_BOX), ("RESTACT_MCP_BEARER", EXPLICIT), ("RESTACT_MCP_ALLOW_PLAINTEXT", no)],
            false,
        );
        assert_plaintext_refused(no, &r, "192.0.2.1");
    }
}

#[test]
fn plaintext_env_allowed_starts_single_host() {
    for yes in ["1", "true", "on", "yes"] {
        assert_started(
            yes,
            &probe(
                &[
                    ("RESTACT_MCP_HOST_URL", OFF_BOX),
                    ("RESTACT_MCP_BEARER", EXPLICIT),
                    ("RESTACT_MCP_ALLOW_PLAINTEXT", yes),
                ],
                false,
            ),
        );
    }
    assert_started(
        "loopback http",
        &probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:1"), ("RESTACT_MCP_BEARER", EXPLICIT)], false),
    );
    assert_started(
        "remote https",
        &probe(&[("RESTACT_MCP_HOST_URL", "https://192.0.2.1:9"), ("RESTACT_MCP_BEARER", EXPLICIT)], false),
    );
    assert_started("HOST_URL no token", &probe(&[("RESTACT_MCP_HOST_URL", OFF_BOX)], false));
    assert_started(
        "HOST_URL + LISTEN + opt-out",
        &probe(&[("RESTACT_MCP_HOST_URL", OFF_BOX), ("RESTACT_MCP_ALLOW_PLAINTEXT", "1")], true),
    );
}

#[test]
fn plaintext_env_allowed_starts_multi_host() {
    assert_started(
        "HOSTS loopback bearer only",
        &probe(
            &[
                ("RESTACT_MCP_HOSTS", "alphahost=http://127.0.0.1:1,betahost=http://192.0.2.1:9"),
                ("RESTACT_MCP_BEARER_ALPHAHOST", EXPLICIT),
            ],
            false,
        ),
    );
    assert_started("HOSTS no bearer", &probe(&[("RESTACT_MCP_HOSTS", "betahost=http://192.0.2.1:9")], false));
    assert_started(
        "HOSTS + bearer + opt-out",
        &probe(
            &[
                ("RESTACT_MCP_HOSTS", "betahost=http://192.0.2.1:9"),
                ("RESTACT_MCP_BEARER_BETAHOST", EXPLICIT),
                ("RESTACT_MCP_ALLOW_PLAINTEXT", "1"),
            ],
            false,
        ),
    );
}

#[test]
fn invalid_and_malformed_target_urls_and_config_errors() {
    assert_url_refused(
        "http:// + BEARER",
        &probe(&[("RESTACT_MCP_HOST_URL", "http://"), ("RESTACT_MCP_BEARER", EXPLICIT)], false),
        "RESTACT_MCP_HOST_URL",
        EXPLICIT,
    );
    assert_url_refused("http:///", &probe(&[("RESTACT_MCP_HOST_URL", "http:///")], false), "RESTACT_MCP_HOST_URL", "");
    assert_url_refused(
        "HOSTS beta",
        &probe(&[("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1,beta=http://")], false),
        "beta",
        "",
    );
    assert_url_refused(
        "userinfo",
        &probe(&[("RESTACT_MCP_HOST_URL", "https://u:pw-secret@192.0.2.1:9")], false),
        "RESTACT_MCP_HOST_URL",
        "pw-secret",
    );
    assert_url_refused(
        "userinfo HOSTS",
        &probe(&[("RESTACT_MCP_HOSTS", "gamma=http://u:pw-secret@127.0.0.1:9")], false),
        "gamma",
        "pw-secret",
    );

    for raw in ["https://u:pw-secret@x.example", "=https://u:pw-secret@x.example", "https://u:pw-secret@x.example/?a=b"]
    {
        let r = probe(&[("RESTACT_MCP_HOSTS", raw)], false);
        assert!(
            r.0 == Some(2) && r.1.is_empty() && r.2.contains("RESTACT_MCP_HOSTS") && !r.2.contains("pw-secret"),
            "{}: {}",
            shown(raw),
            shown(&r)
        );
    }
    let r = probe(&[("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1,https://u:pw-secret@x.example")], false);
    assert!(r.0 == Some(2) && r.2.contains("entry 2") && !r.2.contains("pw-secret"));

    for (var, value) in [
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
    ] {
        let r = probe(&[(var, value)], false);
        assert!(r.0 == Some(2) && r.1.is_empty() && r.2.contains(var), "{var}={value}: {r:?}");
    }
    for (value, wanted) in
        [("not-an-addr", "must be a host:port socket address"), ("0.0.0.0:9379", "RESTACT_MCP_ALLOW_NONLOOPBACK")]
    {
        let r = probe(&[("RESTACT_MCP_LISTEN", value)], false);
        assert!(r.0 == Some(2) && r.2.contains(wanted) && !r.2.contains("needs a chosen host"), "{value}: {}", r.2);
    }
}

#[test]
fn openapi_local_files_and_credentialed_error_redaction() {
    let work = Work::new("650-openapi");
    let bad = work.0.join("bad.json");
    std::fs::write(&bad, "{garbage").unwrap();
    for path in ["/nonexistent-650/openapi.json".to_string(), bad.display().to_string()] {
        let r = probe(&[("RESTACT_MCP_OPENAPI", &path)], false);
        assert!(r.0 == Some(2) && r.1.is_empty() && r.2.contains("OpenAPI"), "{path}: {r:?}");
    }
    let r = probe(&[("RESTACT_MCP_OPENAPI", "ftp://u:pw-secret@127.0.0.1:1/openapi.json")], false);
    assert!(r.0 == Some(2) && !r.2.contains("pw-secret"));

    for value in
        ["//u:pw-secret@127.0.0.1:1/x", "u:pw-secret@127.0.0.1:1/x", "file://u:pw-secret@h/x", "file://u:pw-secret@h"]
    {
        let r = probe(&[("RESTACT_MCP_OPENAPI", value)], false);
        assert!(
            r.0 == Some(2)
                && !r.2.contains("pw-secret")
                && r.2.contains("the OpenAPI file named by RESTACT_MCP_OPENAPI"),
            "{}: {}",
            shown(value),
            shown(&r)
        );
    }

    let r = probe(&[("RESTACT_MCP_OPENAPI", "http://pw-secret@[::1")], false);
    assert!(!r.2.contains("pw-secret"));
    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1"),
            ("RESTACT_MCP_OPENAPI_ALPHA", "http://u:pw-secret@127.0.0.1:1/openapi.json"),
        ],
        false,
    );
    assert!(r.2.contains("fetching/parsing OpenAPI document") && !r.2.contains("pw-secret"));

    let r1 = probe(
        &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", "http://pw-secret@[::1")],
        true,
    );
    assert!(r1.2.contains("RESTACT_MCP_OPENAPI") && !r1.2.contains("pw-secret"));
    let r2 = probe(
        &[("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1"), ("RESTACT_MCP_OPENAPI_ALPHA", "http://pw-secret@[::1")],
        true,
    );
    assert!(r2.2.contains("RESTACT_MCP_OPENAPI_ALPHA") && !r2.2.contains("pw-secret"));
}

#[test]
fn openapi_credentialed_url_classification_and_redaction() {
    let r = probe(
        &[
            ("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"),
            ("RESTACT_MCP_OPENAPI", "http://u:pw-secret@127.0.0.1:1/openapi.json?k=pw-secret"),
        ],
        true,
    );
    assert!(
        r.0.is_none()
            && r.2.contains("bridging [")
            && r.2.contains("fetching/parsing OpenAPI document")
            && r.2.contains("OpenAPI document source")
            && !r.2.contains("pw-secret")
            && !r.1.contains("pw-secret")
    );

    for value in [
        "HTTPS://u:pw-secret@127.0.0.1:1/openapi.json",
        "Http://u:pw-secret@127.0.0.1:1/openapi.json",
        " http://u:pw-secret@127.0.0.1:1/openapi.json",
        "\thttp://u:pw-secret@127.0.0.1:1/openapi.json",
        "https:/u:pw-secret@127.0.0.1:1/openapi.json",
    ] {
        let r = probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", value)], true);
        assert!(
            r.0.is_none()
                && r.2.contains("fetching/parsing OpenAPI document")
                && !r.2.contains("OpenAPI file")
                && !r.2.contains("pw-secret")
                && !r.1.contains("pw-secret"),
            "{}: {}",
            shown(value),
            shown(&r)
        );
    }
    let r = probe(
        &[
            ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1"),
            ("RESTACT_MCP_OPENAPI_ALPHA", "HTTPS://u:pw-secret@127.0.0.1:1/openapi.json"),
        ],
        true,
    );
    assert!(r.2.contains("fetching/parsing OpenAPI document") && !r.2.contains("pw-secret"));
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_openapi_and_collision_log_sanitization() {
    let work = Work::new("650-hostile");
    let doc1 = work.0.join("hostile1.json");
    std::fs::write(
        &doc1,
        r#"{"paths":{"/ws/{id}:a\u001b[31m\nrestact mcp: FORGED":{"get":{"x-restact-verb":{"kind":"action"}}}}}"#,
    )
    .unwrap();
    let r1 = tokio::task::spawn_blocking(move || {
        probe(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", doc1.to_str().unwrap())],
            true,
        )
    })
    .await
    .unwrap();
    assert!(r1.2.contains("x-restact-verb declares"));
    assert_clean("hostile method mismatch", &r1.2);

    let doc2 = work.0.join("hostile2.json");
    let key = |tag: &str| format!("/ws/{{id}}:{tag}{HOSTILE} {tag}");
    let dangling = serde_json::json!({"$ref": "#/components/schemas/Nope"});
    let body = serde_json::json!({"paths": {
        key("a"): {"get": {"x-restact-verb": {}, "requestBody": {"content": {"application/json": {"schema": dangling}}}}},
        key("b"): {"get": {"x-restact-verb": {}, "requestBody": {"content": {"application/json": {"schema": {"type": "string"}}}}}},
        key("c"): {"get": {"x-restact-verb": {}, "responses": {"200": {"content": {"application/json": {"schema": dangling}}}}}},
    }}).to_string();
    std::fs::write(&doc2, body).unwrap();
    let r2 = tokio::task::spawn_blocking(move || {
        probe(
            &[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", doc2.to_str().unwrap())],
            true,
        )
    })
    .await
    .unwrap();
    assert!(r2.2.contains("unresolvable") && r2.2.contains("not a JSON object"));
    assert_clean("document warnings", &r2.2);

    // Hostile duplicated route collision warning.
    let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
    let mut verb = doc["verbs"][0].clone();
    verb["route"] = serde_json::Value::String(format!("x:y{HOSTILE} ROUTE"));
    doc["verbs"] = serde_json::json!([verb.clone(), verb]);
    let h = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await;
    let w_col = Work::new("650-i5");
    let url = h.url.clone();
    bounded(listen_run(&w_col, &[], &[("RESTACT_MCP_HOST_URL", url.as_str())], &h)).await;
    let mut stderr = String::new();
    for entry in std::fs::read_dir(&w_col.0).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "stderr") {
            stderr.push_str(&std::fs::read_to_string(p).unwrap_or_default());
        }
    }
    assert!(stderr.contains("tool name collision"), "{stderr:?}");
    assert_clean("collision", &stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_advertised_openapi_redaction_and_line_splitting() {
    for advertised in ["http://u:pw-secret@127.0.0.1:{port}/loop?k=pw-secret", "http://pw-secret@[bad"] {
        let template = advertised.to_string();
        let h = mock_router(move |req| {
            if req.path.starts_with("/.well-known/restact") {
                let port =
                    req.header("host").and_then(|h| h.rsplit(':').next().map(str::to_string)).unwrap_or_default();
                let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
                doc["service"]["openapi"] = serde_json::Value::String(template.replace("{port}", &port));
                json_reply(200, &doc)
            } else if req.path.starts_with("/loop") {
                (302, "location: /loop?k=pw-secret\r\n".into(), Vec::new())
            } else {
                json_reply(404, &serde_json::json!({}))
            }
        })
        .await;
        let url = h.url.clone();
        let r =
            tokio::task::spawn_blocking(move || probe(&[("RESTACT_MCP_HOST_URL", url.as_str())], true)).await.unwrap();
        assert!(r.2.contains("discovery-advertised OpenAPI") && !r.2.contains("pw-secret"), "{advertised}: {}", r.2);
    }

    let body = format!("a: 1\nb: {HOSTILE}\n  c: [unclosed\nd: 2\n");
    let h = mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
            doc["service"]["openapi"] = serde_json::Value::String("/oa".into());
            json_reply(200, &doc)
        } else if req.path.starts_with("/oa") {
            (200, "content-type: application/yaml\r\n".into(), body.clone().into_bytes())
        } else {
            json_reply(404, &serde_json::json!({}))
        }
    })
    .await;
    let base = h.url.clone();
    let adv = tokio::task::spawn_blocking({
        let base = base.clone();
        move || probe(&[("RESTACT_MCP_HOST_URL", base.as_str())], true)
    })
    .await
    .unwrap();
    let line = adv.2.lines().find(|l| l.contains("fetching discovery-advertised OpenAPI document")).unwrap();
    assert!(line.contains("falling back to conventional probing"));
    assert_snippet_free("advertised", &adv.2);

    let env_url = format!("{base}/oa");
    let named = tokio::task::spawn_blocking(move || {
        probe(&[("RESTACT_MCP_HOST_URL", "http://127.0.0.1:8080"), ("RESTACT_MCP_OPENAPI", env_url.as_str())], true)
    })
    .await
    .unwrap();
    let line = named.2.lines().find(|l| l.contains("fetching/parsing OpenAPI document")).unwrap();
    assert!(line.contains("continuing without derived schemas"));
    assert_snippet_free("env url", &named.2);
}
