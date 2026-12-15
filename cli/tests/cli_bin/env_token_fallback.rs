//! restact#713: an environment token goes only to a host someone chose. When no host is chosen
//! (no `--url`, `RESTACT_URL`, context) the CLI falls back to `http://127.0.0.1:8080`, and
//! another local process may be listening there. `RESTACT_TOKEN` must not reach it, one hint
//! line on stderr (never stdout) names the held-back variable and `RESTACT_URL`, and the command
//! otherwise runs anonymously.
//!
//! The fallback address is fixed, so the red rows share one recording sink on 127.0.0.1:8080,
//! bound once per test binary and never re-bound: a child forked by a concurrent test holds a
//! copy of every open fd until it execs, so a dropped listener can stay in LISTEN and fail the
//! next bind with EADDRINUSE. Each row resets the sink's served body and recorded heads. When something else holds the port they print a skip line and pass without
//! asserting; run on a machine where 8080 is free (the same test also covers the control rows,
//! which use a free port and always run). With `CI` set a held port is a failure, never a skip.
//!
//! The `restact mcp` bridge shares the rule, and a bridge that would forward each HTTP client's
//! own bearer (`RESTACT_MCP_LISTEN`) refuses to start with no host chosen.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

const ENV_TOKEN: &str = "env-token-713-do-not-leak";
const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

/// Rows share one fixed port, so they run one at a time.
static PORT_8080: Mutex<()> = Mutex::new(());

/// A recording sink: keeps the raw head of every request, answers 404 `{}`.
struct Sink {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
    discovery: Arc<Mutex<Option<&'static str>>>,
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
        let discovery = Arc::new(Mutex::new(discovery));
        let (h, s, d) = (heads.clone(), stop.clone(), discovery.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        sock.set_nonblocking(false).unwrap();
                        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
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
                        let served = *d.lock().unwrap();
                        let (status, body): (&str, &[u8]) = match (served, is_discovery) {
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
        Some(Sink { port, heads, discovery, stop, thread: Some(thread) })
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
    static FALLBACK: OnceLock<Option<Sink>> = OnceLock::new();
    match FALLBACK.get_or_init(|| Sink::bind_with("127.0.0.1:8080", None)) {
        Some(sink) => {
            *sink.discovery.lock().unwrap() = discovery;
            sink.heads.lock().unwrap().clear();
            f(sink)
        }
        None if std::env::var("CI").is_ok_and(|v| !v.is_empty()) => {
            panic!("127.0.0.1:8080 is held by another process; in CI the fallback must be observable")
        }
        None => eprintln!("SKIP: 127.0.0.1:8080 is held by another process; cannot observe the fallback"),
    }
}

#[test]
fn cli_fallback_holds_back_env_token_with_stderr_hint_and_allows_chosen_hosts() {
    // 1. Control: chosen RESTACT_URL on free port delivers token with no hint.
    {
        let sink = Sink::bind("127.0.0.1:0").expect("bind a free port");
        let url = format!("http://127.0.0.1:{}", sink.port);
        let (_o, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN), ("RESTACT_URL", &url)]);
        let heads = sink.heads();
        assert!(!heads.is_empty(), "chosen sink was never contacted (stderr: {stderr})");
        assert!(
            heads.iter().any(|h| h.contains(&format!("uthorization: Bearer {ENV_TOKEN}"))),
            "RESTACT_URL is a chosen host and must receive RESTACT_TOKEN: {heads:?}"
        );
        assert!(!stderr.contains("not sent"), "no hint for a chosen host: {stderr}");
    }

    // 2. Fallback with RESTACT_TOKEN, without env token, and with spelled-out 8080 URL.
    with_fallback_sink(|sink| {
        // With RESTACT_TOKEN: held back, stderr hint naming RESTACT_TOKEN & RESTACT_URL, not stdout, no leak.
        let (stdout, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN)]);
        let heads = sink.heads();
        assert!(!heads.is_empty(), "fallback sink never contacted (stderr: {stderr})");
        assert!(!has_authorization(&heads), "RESTACT_TOKEN reached the built-in fallback: {heads:?}");
        assert!(!stdout.contains(ENV_TOKEN) && !stderr.contains(ENV_TOKEN), "token value must never be printed");
        assert!(
            stderr.contains("RESTACT_TOKEN") && stderr.contains("RESTACT_URL"),
            "stderr must say RESTACT_TOKEN was not sent and to set RESTACT_URL: {stderr}"
        );
        assert!(!stdout.contains("RESTACT_URL"), "the hint belongs on stderr, not stdout: {stdout}");

        // Without env token: no hint.
        let before = sink.heads().len();
        let (_stdout, stderr) = discover(&[]);
        assert!(sink.heads().len() > before, "fallback sink not contacted without token");
        assert!(!stderr.contains("RESTACT_URL"), "nothing was held back, so no hint: {stderr}");

        // Spelled-out 127.0.0.1:8080 URL: chosen host gets the token.
        let before = sink.heads().len();
        let (_o, stderr) = discover(&[("RESTACT_TOKEN", ENV_TOKEN), ("RESTACT_URL", "http://127.0.0.1:8080")]);
        let heads = sink.heads();
        assert!(heads.len() > before, "spelled-out 8080 sink not contacted (stderr: {stderr})");
        assert!(
            heads[before..].iter().any(|h| h.contains(&format!("uthorization: Bearer {ENV_TOKEN}"))),
            "spelled-out 8080 is a chosen host and gets the token: {:?}",
            &heads[before..]
        );
    });

    // 3. Fallback with real discovery: hint starts with `restact: ` and command succeeds (exit 0).
    with_fallback_sink_discovery(Some(DISCOVERY), |sink| {
        let (code, _stdout, stderr) = discover_full(&[("RESTACT_TOKEN", ENV_TOKEN)]);
        assert!(!sink.heads().is_empty(), "fallback discovery sink never contacted (stderr: {stderr})");
        let hint = stderr
            .lines()
            .find(|l| l.contains("RESTACT_URL"))
            .unwrap_or_else(|| panic!("no hint naming RESTACT_URL: {stderr}"));
        assert!(hint.starts_with("restact: "), "CLI hint prefix: {hint}");
        assert_eq!(code, Some(0), "a held-back token is a warning, not a refusal (stderr: {stderr})");
    });
}

// ---- the bridge over stdio ----------------------------------------------------------------------

#[cfg(feature = "mcp")]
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

#[cfg(feature = "mcp")]
#[test]
fn bridge_fallback_holds_back_env_tokens_and_allows_chosen_host() {
    // 1. Positive control: chosen host receives RESTACT_MCP_BEARER.
    {
        let sink = Sink::bind_with("127.0.0.1:0", Some(DISCOVERY)).expect("bind a free port");
        let url = format!("http://127.0.0.1:{}", sink.port);
        let (_lines, stderr) = run_bridge(&[("RESTACT_MCP_HOST_URL", &url), ("RESTACT_MCP_BEARER", ENV_TOKEN)]);
        assert!(!sink.heads().is_empty(), "chosen bridge sink never contacted (stderr: {stderr})");
        assert!(
            has_authorization(&sink.heads()),
            "a chosen host must receive RESTACT_MCP_BEARER, else the bridge rows prove nothing: {:?}",
            sink.heads()
        );
    }

    // 2. Fallback holds back both RESTACT_TOKEN and RESTACT_MCP_BEARER with `restact mcp: ` hint.
    with_fallback_sink(|sink| {
        for var in ["RESTACT_TOKEN", "RESTACT_MCP_BEARER"] {
            let before = sink.heads().len();
            let (lines, stderr) = run_bridge(&[(var, ENV_TOKEN)]);
            let heads = sink.heads();
            assert!(
                heads.len() > before,
                "{var}: the fallback sink was not contacted (stderr: {stderr})"
            );
            assert!(!has_authorization(&heads[before..]), "{var} reached the fallback: {:?}", &heads[before..]);
            assert!(!stderr.contains(ENV_TOKEN), "{var}: the token value must never be printed: {stderr}");
            let hint = stderr
                .lines()
                .find(|l| l.contains(var) && l.contains("RESTACT_URL"))
                .unwrap_or_else(|| panic!("{var}: no stderr hint naming {var} and RESTACT_URL: {stderr}"));
            assert!(hint.starts_with("restact mcp: "), "{var}: bridge hint prefix: {hint}");
            let first = lines.first().unwrap_or_else(|| panic!("{var}: no stdout line (stderr: {stderr})"));
            let v: serde_json::Value =
                serde_json::from_str(first).unwrap_or_else(|e| panic!("{var}: stdout not JSON ({e}): {first}"));
            assert_eq!(v["jsonrpc"], "2.0", "{var}: first stdout line: {first}");
            assert!(v.get("result").is_some(), "{var}: initialize must succeed anonymously: {first}");
        }
    });
}

// ---- RESTACT_MCP_LISTEN with no host chosen ---------------------------------------------------

#[cfg(feature = "mcp")]
const BIND_ERR: &str = "binding RESTACT_MCP_LISTEN address";
#[cfg(feature = "mcp")]
const BIND_ATTEMPTS: u32 = 5;

#[cfg(feature = "mcp")]
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[cfg(feature = "mcp")]
fn run_listening(args: &[&str], envs: &[(&str, &str)], setup: impl Fn(&std::path::Path)) -> (Option<i32>, String, String) {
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

#[cfg(feature = "mcp")]
fn run_listening_once(
    args: &[&str],
    envs: &[(&str, &str)],
    setup: &impl Fn(&std::path::Path),
) -> (Option<i32>, String, String) {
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

#[cfg(feature = "mcp")]
#[test]
fn listen_without_chosen_host_is_refused() {
    // No bearer.
    let (code, stdout, stderr) = run_listening(&[], &[], |_| {});
    assert_eq!(code, Some(2), "no bearer: wanted exit 2; stderr: {stderr}");
    assert!(stdout.is_empty(), "no bearer: nothing may reach stdout: {stdout}");
    assert!(
        stderr.lines().any(|l| l.starts_with("restact mcp: ")
            && (l.contains("RESTACT_URL") || l.contains("RESTACT_MCP_HOST_URL"))),
        "no bearer: a `restact mcp:` refusal naming RESTACT_URL: {stderr}"
    );

    // With RESTACT_TOKEN and RESTACT_MCP_BEARER.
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
        assert!(
            !stderr.contains("was not sent") && !stderr.contains("was used"),
            "{var}: no held-back hint before a refusal: {stderr}"
        );
    }
}

#[cfg(feature = "mcp")]
fn assert_started(label: &str, r: &(Option<i32>, String, String)) {
    assert_eq!(r.0, None, "{label}: the bridge must start and keep running; exit {:?}, stderr: {}", r.0, r.2);
    assert!(!r.2.contains("refus"), "{label}: unexpected refusal: {}", r.2);
}

#[cfg(feature = "mcp")]
#[test]
fn listen_with_chosen_host_or_context_starts() {
    let url = "http://127.0.0.1:1";
    std::thread::scope(|s| {
        let j1 = s.spawn(|| ("RESTACT_MCP_HOST_URL", run_listening(&[], &[("RESTACT_MCP_HOST_URL", url)], |_| {})));
        let j2 = s.spawn(|| ("--url", run_listening(&["--url", url], &[], |_| {})));
        let j3 = s.spawn(|| ("RESTACT_URL", run_listening(&[], &[("RESTACT_URL", url)], |_| {})));
        let j4 = s.spawn(|| {
            ("RESTACT_MCP_HOSTS", run_listening(&[], &[("RESTACT_MCP_HOSTS", "a=http://127.0.0.1:1")], |_| {}))
        });
        let j5 = s.spawn(|| {
            (
                "current context",
                run_listening(&[], &[], |work| {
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
                }),
            )
        });
        for j in [j1, j2, j3, j4, j5] {
            let (label, r) = j.join().unwrap();
            assert_started(label, &r);
        }
    });
}
