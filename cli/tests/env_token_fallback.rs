//! restact#713: an environment token goes only to a host someone chose. When no host is chosen
//! (no `--url`, `RESTACT_URL`, context) the CLI falls back to `http://127.0.0.1:8080`, and
//! another local process may be listening there. `RESTACT_TOKEN` must not reach it, one hint
//! line on stderr (never stdout) names the held-back variable and `RESTACT_URL`, and the command
//! otherwise runs anonymously.
//!
//! The fallback address is fixed, so the red rows bind a recording sink on 127.0.0.1:8080
//! themselves. When something else holds the port they print a skip line and pass without
//! asserting; run on a machine where 8080 is free (the same test also covers the control rows,
//! which use a free port and always run). With `CI` set a held port is a failure, never a skip.
//!
//! The `restact mcp` bridge shares the rule (rows named `bridge_*`), and a bridge that would
//! forward each HTTP client's own bearer (`RESTACT_MCP_LISTEN`) refuses to start with no host chosen.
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
        Sink::bind_with(addr, None)
    }

    /// `discovery`: the body served with 200 for `/.well-known/restact`; everything else is 404.
    fn bind_with(addr: &str, discovery: Option<&'static str>) -> Option<Sink> {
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
                        // Read until the end of the request head (bounded), not one `read()`.
                        let mut buf: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 4096];
                        while buf.len() < 65536 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match sock.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let head_text = String::from_utf8_lossy(&buf).into_owned();
                        let is_discovery = head_text
                            .lines()
                            .next()
                            .is_some_and(|l| l.contains("/.well-known/restact"));
                        h.lock().unwrap().push(head_text);
                        let (status, body): (&str, &[u8]) = match (discovery, is_discovery) {
                            (Some(d), true) => ("200 OK", d.as_bytes()),
                            _ => ("404 Not Found", b"{}"),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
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
    let (_out, so, se) = discover_full(envs);
    (so, se)
}

/// Removes its directory on drop.
struct Work(std::path::PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("restact-713-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Work(dir)
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// (exit code, stdout, stderr).
fn discover_full(envs: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let guard = Work::new("cli");
    let work = guard.0.clone();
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
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn with_fallback_sink(f: impl FnOnce(&Sink)) {
    with_fallback_sink_discovery(None, f)
}

fn with_fallback_sink_discovery(discovery: Option<&'static str>, f: impl FnOnce(&Sink)) {
    let _g = PORT_8080.lock().unwrap_or_else(|e| e.into_inner());
    match Sink::bind_with("127.0.0.1:8080", discovery) {
        Some(sink) => f(&sink),
        None if std::env::var("CI").is_ok_and(|v| !v.is_empty()) => {
            panic!("127.0.0.1:8080 is held by another process; in CI the fallback must be observable")
        }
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
fn control_bridge_to_a_chosen_sink_delivers_the_bearer() {
    // Positive control for the bridge rows: the same harness does send the bearer to a chosen host.
    let sink = Sink::bind_with("127.0.0.1:0", Some(DISCOVERY)).expect("bind a free port");
    let url = format!("http://127.0.0.1:{}", sink.port);
    let (_lines, stderr) = run_bridge(&[("RESTACT_MCP_HOST_URL", &url), ("RESTACT_MCP_BEARER", ENV_TOKEN)]);
    assert!(!sink.heads().is_empty(), "the sink was never contacted (stderr: {stderr})");
    assert!(
        has_authorization(&sink.heads()),
        "a chosen host must receive RESTACT_MCP_BEARER, else the bridge rows prove nothing: {:?}",
        sink.heads()
    );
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

// ---- restact#713 review: line prefixes (docs/cli.md) ------------------------------------------
// A bridge log or warning line starts with `restact mcp: `; `restact: ` marks a CLI refusal, and
// the held-back hint is a warning, not a refusal (the command still succeeds).

#[test]
fn the_cli_hint_starts_with_restact_and_is_not_a_refusal() {
    with_fallback_sink_discovery(Some(DISCOVERY), |sink| {
        let (code, _stdout, stderr) = discover_full(&[("RESTACT_TOKEN", ENV_TOKEN)]);
        assert!(!sink.heads().is_empty(), "the fallback sink was never contacted (stderr: {stderr})");
        let hint = stderr
            .lines()
            .find(|l| l.contains("RESTACT_URL"))
            .unwrap_or_else(|| panic!("no hint naming RESTACT_URL: {stderr}"));
        assert!(hint.starts_with("restact: "), "CLI hint prefix: {hint}");
        assert_eq!(code, Some(0), "a held-back token is a warning, not a refusal (stderr: {stderr})");
    });
}

// ---- the bridge over stdio ----------------------------------------------------------------------

const DISCOVERY: &str = include_str!("fixtures/discovery-real.json");

/// `restact mcp` over stdio with a clean environment plus `envs`: sends initialize and tools/list,
/// then closes stdin. Returns (stdout lines, stderr).
fn run_bridge(envs: &[(&str, &str)]) -> (Vec<String>, String) {
    use std::io::{BufRead, BufReader};
    let guard = Work::new("mcp");
    let work = guard.0.clone();
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("config.toml"))
        .envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut stderr_pipe = child.stderr.take().unwrap();
    let err_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr_pipe.read_to_string(&mut text);
        text
    });
    let mut lines = Vec::new();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"t713","version":"0.0.0"}}}}}}"#
    )
    .unwrap();
    if let Ok(l) = rx.recv_timeout(Duration::from_secs(10)) {
        lines.push(l);
    }
    let _ = writeln!(stdin, r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#);
    let _ = writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}"#);
    if let Ok(l) = rx.recv_timeout(Duration::from_secs(10)) {
        lines.push(l);
    }
    drop(stdin);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    while let Ok(l) = rx.try_recv() {
        lines.push(l);
    }
    (lines, err_reader.join().unwrap())
}

fn bridge_holds_back(var: &str) {
    with_fallback_sink(|sink| {
        let (lines, stderr) = run_bridge(&[(var, ENV_TOKEN)]);
        assert!(
            !sink.heads().is_empty(),
            "the fallback sink was never contacted, so the check proves nothing (stderr: {stderr})"
        );
        assert!(!has_authorization(&sink.heads()), "{var} reached the fallback: {:?}", sink.heads());
        assert!(!stderr.contains(ENV_TOKEN), "the token value must never be printed: {stderr}");
        let hint = stderr
            .lines()
            .find(|l| l.contains(var) && l.contains("RESTACT_URL"))
            .unwrap_or_else(|| panic!("no stderr hint naming {var} and RESTACT_URL: {stderr}"));
        assert!(hint.starts_with("restact mcp: "), "{var}: bridge hint prefix: {hint}");
        let first = lines.first().unwrap_or_else(|| panic!("no stdout line (stderr: {stderr})"));
        let v: serde_json::Value = serde_json::from_str(first).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {first}"));
        assert_eq!(v["jsonrpc"], "2.0", "first stdout line: {first}");
        assert!(v.get("result").is_some(), "initialize must succeed anonymously: {first}");
    });
}

#[test]
fn bridge_hint_line_starts_with_restact_mcp() {
    with_fallback_sink(|sink| {
        for var in ["RESTACT_TOKEN", "RESTACT_MCP_BEARER"] {
            let before = sink.heads().len();
            let (_lines, stderr) = run_bridge(&[(var, ENV_TOKEN)]);
            assert!(
                sink.heads().len() > before,
                "{var}: the fallback sink was not contacted by this run (stderr: {stderr})"
            );
            let hint = stderr
                .lines()
                .find(|l| l.contains(var) && l.contains("RESTACT_URL"))
                .unwrap_or_else(|| panic!("{var}: no hint line: {stderr}"));
            assert!(hint.starts_with("restact mcp: "), "{var}: bridge hint prefix: {hint}");
        }
    });
}

#[test]
fn bridge_restact_token_is_not_sent_to_the_built_in_fallback() {
    bridge_holds_back("RESTACT_TOKEN");
}

#[test]
fn bridge_mcp_bearer_is_not_sent_to_the_built_in_fallback() {
    bridge_holds_back("RESTACT_MCP_BEARER");
}

// ---- RESTACT_MCP_LISTEN with no host chosen ---------------------------------------------------
// Under LISTEN each HTTP client's own Authorization is forwarded to the target. With no host
// chosen that target is the unchosen 127.0.0.1:8080, so the bridge refuses to start.

/// The bridge's stderr when another process took the LISTEN port between `free_port` and the bind,
/// and how many fresh ports a test tries before treating it as a real failure.
const BIND_ERR: &str = "binding RESTACT_MCP_LISTEN address";
const BIND_ATTEMPTS: u32 = 5;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// `restact mcp` (+ `args`) listening on a free loopback port. A refusal exits at once; a bridge
/// that starts is killed after a short window. Returns (exit code if it exited, stdout, stderr).
fn run_listening(args: &[&str], envs: &[(&str, &str)], setup: impl Fn(&std::path::Path)) -> (Option<i32>, String, String) {
    // free_port() releases the port before the bridge binds it; retry on a fresh port when another
    // process took it, so "still running" is never a lost race.
    let mut attempts = 1;
    loop {
        let r = run_listening_once(args, envs, &setup);
        if attempts < BIND_ATTEMPTS && r.2.contains(BIND_ERR) {
            attempts += 1;
            continue;
        }
        return r;
    }
}

fn run_listening_once(args: &[&str], envs: &[(&str, &str)], setup: &impl Fn(&std::path::Path)) -> (Option<i32>, String, String) {
    let guard = Work::new(&format!("listen-{}", free_port()));
    let work = guard.0.clone();
    setup(&work);
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("config.toml"))
        .env("RESTACT_MCP_LISTEN", format!("127.0.0.1:{}", free_port()))
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let mut code = None;
    while std::time::Instant::now() < deadline {
        if let Some(st) = child.try_wait().unwrap() {
            code = Some(st.code().unwrap_or(-1));
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    (
        code,
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn listen_with_no_host_chosen_is_refused() {
    let (code, stdout, stderr) = run_listening(&[], &[], |_| {});
    assert_eq!(code, Some(2), "wanted a refusal (exit 2); stderr: {stderr}");
    assert!(stdout.is_empty(), "nothing may reach stdout: {stdout}");
    assert!(
        stderr.lines().any(|l| l.starts_with("restact mcp: ")
            && (l.contains("RESTACT_URL") || l.contains("RESTACT_MCP_HOST_URL"))),
        "a `restact mcp:` refusal naming RESTACT_URL: {stderr}"
    );
}

#[test]
fn listen_with_no_host_chosen_is_refused_even_with_a_bearer_set() {
    for var in ["RESTACT_TOKEN", "RESTACT_MCP_BEARER"] {
        let (code, stdout, stderr) = run_listening(&[], &[(var, ENV_TOKEN)], |_| {});
        assert_eq!(code, Some(2), "{var}: wanted exit 2; stderr: {stderr}");
        assert!(stdout.is_empty(), "{var}: stdout: {stdout}");
        assert!(!stderr.contains(ENV_TOKEN), "{var}: the token must not be printed: {stderr}");
        assert!(
            stderr.lines().any(|l| l.starts_with("restact mcp: ")
                && l.contains("needs a chosen host")
                && (l.contains("RESTACT_URL") || l.contains("RESTACT_MCP_HOST_URL"))),
            "{var}: a `restact mcp:` refusal naming RESTACT_URL: {stderr}"
        );
        // The bridge exits 2, so a line saying the fallback "was used" would be false.
        assert!(
            !stderr.contains("was not sent") && !stderr.contains("was used"),
            "{var}: no held-back hint before a refusal: {stderr}"
        );
    }
}

fn assert_started(label: &str, r: &(Option<i32>, String, String)) {
    assert_eq!(r.0, None, "{label}: the bridge must start and keep running; exit {:?}, stderr: {}", r.0, r.2);
    assert!(!r.2.contains("refus"), "{label}: unexpected refusal: {}", r.2);
}

#[test]
fn control_listen_with_a_chosen_host_still_starts() {
    let url = "http://127.0.0.1:1";
    assert_started(
        "RESTACT_MCP_HOST_URL",
        &run_listening(&[], &[("RESTACT_MCP_HOST_URL", url)], |_| {}),
    );
    assert_started("--url", &run_listening(&["--url", url], &[], |_| {}));
    assert_started("RESTACT_URL", &run_listening(&[], &[("RESTACT_URL", url)], |_| {}));
    assert_started(
        "RESTACT_MCP_HOSTS",
        &run_listening(&[], &[("RESTACT_MCP_HOSTS", "a=http://127.0.0.1:1")], |_| {}),
    );
}

#[test]
fn control_listen_with_a_context_still_starts() {
    let r = run_listening(&[], &[], |work| {
        let out = Command::new(env!("CARGO_BIN_EXE_restact"))
            .args(["context", "add", "c", "--url", "http://127.0.0.1:1", "--use"])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", work)
            .env("RESTACT_CONFIG", work.join("config.toml"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "context add: {}", String::from_utf8_lossy(&out.stderr));
    });
    assert_started("current context", &r);
}
