//! A client's own `Authorization: Bearer` reaches only the host its call addresses, and a
//! multi-host stdio bridge refuses to hand one global token to a host with none of its own.
//! Black-box: the real binary against recording stub hosts, over Streamable HTTP and stdio.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const CLIENT: &str = "client-tok";

/// One recorded request: its path and its `Authorization` header, if any.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct Stub {
    url: String,
    seen: Seen,
}

impl Stub {
    fn start() -> Stub {
        let listener = bind_unused();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::default();
        let sink = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let sink = sink.clone();
                std::thread::spawn(move || serve_one(stream, &sink));
            }
        });
        Stub { url, seen }
    }

    fn clear(&self) {
        self.seen.lock().unwrap().clear();
    }

    fn requests(&self) -> Vec<(String, Option<String>)> {
        self.seen.lock().unwrap().clone()
    }

    fn auths(&self) -> Vec<Option<String>> {
        self.requests().into_iter().map(|(_, a)| a).collect()
    }

    fn saw_client_token(&self) -> bool {
        self.auths().iter().flatten().any(|a| a.contains(CLIENT))
    }
}

fn serve_one(mut stream: TcpStream, seen: &Seen) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut auth = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            }
        }
    }
    seen.lock().unwrap().push((path.clone(), auth));
    let body = if path.starts_with("/.well-known/restact") {
        DISCOVERY.to_string()
    } else if path == "/v1" || path.starts_with("/v1?") {
        r#"{"objects":[]}"#.to_string()
    } else {
        r#"{"ok":true}"#.to_string()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// A running bridge process, killed on drop.
struct Bridge {
    child: Child,
    stderr: Arc<Mutex<Vec<String>>>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Bridge {
    fn spawn(envs: &[(&str, &str)], stdin: Stdio) -> Bridge {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
        cmd.arg("mcp")
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .envs(envs.iter().copied())
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn restact mcp");
        let mut err = child.stderr.take().unwrap();
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = lines.clone();
        std::thread::spawn(move || {
            let mut text = String::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                text.push_str(&String::from_utf8_lossy(&buf[..n]));
                *sink.lock().unwrap() = text.lines().map(str::to_string).collect();
            }
        });
        Bridge { child, stderr: lines }
    }

    fn stderr_lines(&self) -> Vec<String> {
        self.stderr.lock().unwrap().clone()
    }

    fn wait_for_stderr(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if self.stderr_lines().iter().any(|l| l.contains(needle)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("never saw {needle:?} on stderr: {:?}", self.stderr_lines());
    }

    fn exits_nonzero_within(&mut self, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return !status.success();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

/// Ports this process has handed out. The OS may re-issue a just-closed port to a parallel test
/// before its bridge binds it, so every stub and bridge port is drawn through `bind_unused`.
static HANDED_OUT: Mutex<Vec<u16>> = Mutex::new(Vec::new());

fn bind_unused() -> TcpListener {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut used = HANDED_OUT.lock().unwrap();
        if !used.contains(&port) {
            used.push(port);
            return listener;
        }
    }
}

/// Parallel bridges and stubs race for the same ephemeral ports even with `bind_unused`, so the
/// tests run one at a time; the whole file takes about a second.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The bridge's stderr when another process took the LISTEN port between `free_port` and the bind,
/// and how many fresh ports a test tries before treating it as a real failure.
const BIND_ERR: &str = "binding RESTACT_MCP_LISTEN address";
const BIND_ATTEMPTS: u32 = 5;

/// Start a listening bridge on a free port, retrying on a fresh one when another process takes it
/// first. It counts as up only once it answers an initialize, so a stray listener never passes.
fn spawn_listening(envs: &[(&str, &str)]) -> (Bridge, u16) {
    for attempt in 1..=BIND_ATTEMPTS {
        let port = free_port();
        let listen = format!("127.0.0.1:{port}");
        let mut all = envs.to_vec();
        all.push(("RESTACT_MCP_LISTEN", listen.as_str()));
        let mut bridge = Bridge::spawn(&all, Stdio::null());
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if bridge.child.try_wait().unwrap().is_some() {
                break;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() && answers_initialize(port) {
                return (bridge, port);
            }
            assert!(Instant::now() < deadline, "bridge never answered initialize on {port}");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(200));
        let err = bridge.stderr_lines().join("\n");
        assert!(
            err.contains(BIND_ERR) && attempt < BIND_ATTEMPTS,
            "the bridge exited after {attempt} attempt(s); stderr: {err}"
        );
    }
    unreachable!("the last attempt either returns or fails the assert")
}

fn answers_initialize(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let body = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\ncontent-type: application/json\r\n\
         accept: application/json, text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_ascii_lowercase().contains("mcp-session-id:")
}

fn free_port() -> u16 {
    bind_unused().local_addr().unwrap().port()
}

/// A Streamable HTTP MCP client that sends `Authorization: Bearer <token>` on every request.
struct Client {
    port: u16,
    token: String,
    sid: String,
    next: u64,
}

impl Client {
    fn post(&self, body: &Value, with_sid: bool) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let payload = body.to_string();
        let mut head = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\ncontent-type: application/json\r\n\
             accept: application/json, text/event-stream\r\nauthorization: Bearer {}\r\n\
             content-length: {}\r\nconnection: close\r\n",
            self.port,
            self.token,
            payload.len()
        );
        if with_sid {
            head.push_str(&format!("mcp-session-id: {}\r\n", self.sid));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(payload.as_bytes()).unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).to_string();
        let (h, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        (h.to_string(), b.to_string())
    }

    fn connect(port: u16, token: &str) -> Client {
        let mut c = Client { port, token: token.to_string(), sid: String::new(), next: 1 };
        let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"bearer-test","version":"0"}}});
        let (head, _) = c.post(&init, false);
        c.sid = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_string())
            })
            .unwrap_or_else(|| panic!("no session id in {head}"));
        c.post(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}), true);
        c
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let (_, body) = self.post(
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            true,
        );
        let json_text = if body.trim_start().starts_with('{') {
            body.clone()
        } else {
            body.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .rfind(|d| d.starts_with('{'))
                .unwrap_or("")
                .to_string()
        };
        serde_json::from_str(&json_text).unwrap_or_else(|_| panic!("{method}: no JSON in {body:?}"))
    }
}

fn tool_named(list: &Value, host: &str) -> String {
    list["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {list}"))
        .iter()
        .filter_map(|t| t["name"].as_str())
        .find(|n| n.starts_with(&format!("{host}--")) && n.contains("demo__greet"))
        .unwrap_or_else(|| panic!("no {host}-- demo greet tool in {list}"))
        .to_string()
}

/// Two hosts behind a listening bridge: `a` with `tok-a`, `b` with `b_token` (or none).
fn two_host_listener(b_token: Option<&str>) -> (Stub, Stub, Bridge, u16) {
    let (a, b) = (Stub::start(), Stub::start());
    let hosts = format!("a={},b={}", a.url, b.url);
    let mut envs = vec![
        ("RESTACT_MCP_HOSTS", hosts.as_str()),
        ("RESTACT_MCP_BEARER_A", "tok-a"),
        ("RESTACT_MCP_ALLOW_SHARED_LISTENER", "1"),
    ];
    if let Some(t) = b_token {
        envs.push(("RESTACT_MCP_BEARER_B", t));
    }
    let (bridge, port) = spawn_listening(&envs);
    (a, b, bridge, port)
}

fn assert_b_got_only_its_own(b: &Stub, b_token: Option<&str>) {
    for auth in b.auths() {
        match (&auth, b_token) {
            (None, _) => {}
            (Some(a), Some(t)) => assert_eq!(a, &format!("Bearer {t}"), "host b saw {a}"),
            (Some(a), None) => panic!("host b has no token yet saw {a}"),
        }
    }
}

fn listing_never_carries_the_client_token(b_token: Option<&str>) {
    let (a, b, _bridge, port) = two_host_listener(b_token);
    let mut c = Client::connect(port, CLIENT);
    a.clear();
    b.clear();

    let tools = c.rpc("tools/list", json!({}));
    assert!(tools["result"]["tools"].is_array(), "{tools}");
    c.rpc("resources/list", json!({}));
    c.rpc("resources/templates/list", json!({}));
    c.rpc("resources/read", json!({"uri": "restact-mcp:guide/authoring"}));

    // The intercept: both hosts were actually asked for discovery, so the absence below is not vacuous.
    for (name, stub) in [("a", &a), ("b", &b)] {
        assert!(
            stub.requests().iter().any(|(p, _)| p.starts_with("/.well-known/restact")),
            "host {name} never saw a discovery request: {:?}",
            stub.requests()
        );
    }
    assert!(!a.saw_client_token(), "host a received the client's token: {:?}", a.requests());
    assert!(!b.saw_client_token(), "host b received the client's token: {:?}", b.requests());
    for auth in a.auths() {
        assert_eq!(auth.as_deref(), Some("Bearer tok-a"), "host a must see only its own token");
    }
    assert_b_got_only_its_own(&b, b_token);
}

#[test]
fn listing_with_a_tokenless_second_host_never_carries_the_client_token() {
    let _serial = serial();
    listing_never_carries_the_client_token(None);
}

#[test]
fn listing_with_a_token_for_each_host_sends_each_host_its_own_and_not_the_clients() {
    let _serial = serial();
    listing_never_carries_the_client_token(Some("tok-b"));
}

#[test]
fn a_tool_call_addressing_one_host_sends_the_client_token_to_that_host_only() {
    let _serial = serial();
    let (a, b, _bridge, port) = two_host_listener(Some("tok-b"));
    let mut c = Client::connect(port, CLIENT);
    let list = c.rpc("tools/list", json!({}));
    let tool = tool_named(&list, "a");
    a.clear();
    b.clear();

    let reply = c.rpc("tools/call", json!({"name": tool, "arguments": {}}));
    assert!(reply.get("result").is_some(), "{reply}");

    let invoked = a
        .requests()
        .into_iter()
        .find(|(p, _)| p.contains("greet"))
        .unwrap_or_else(|| panic!("host a never saw the call: {:?}", a.requests()));
    assert_eq!(invoked.1.as_deref(), Some(&*format!("Bearer {CLIENT}")), "the call must carry the client's token to its host");
    assert!(!b.saw_client_token(), "host b received the client's token on a call to a: {:?}", b.requests());
    assert_b_got_only_its_own(&b, Some("tok-b"));
}

#[test]
fn a_resource_read_of_one_hosts_uri_sends_the_client_token_to_that_host_only() {
    let _serial = serial();
    let (a, b, _bridge, port) = two_host_listener(None);
    let mut c = Client::connect(port, CLIENT);
    a.clear();
    b.clear();

    let uri = format!("{}/v1/things/1", a.url);
    let reply = c.rpc("resources/read", json!({"uri": uri}));
    assert!(reply.get("result").is_some(), "{reply}");

    let read = a
        .requests()
        .into_iter()
        .find(|(p, _)| p.starts_with("/v1/things/1"))
        .unwrap_or_else(|| panic!("host a never saw the read: {:?}", a.requests()));
    assert_eq!(read.1.as_deref(), Some(&*format!("Bearer {CLIENT}")));
    assert!(!b.saw_client_token(), "host b received the client's token on a read of a's URI: {:?}", b.requests());
    assert_b_got_only_its_own(&b, None);
}

#[test]
fn one_host_still_forwards_the_client_token_on_listing_and_calls() {
    let _serial = serial();
    let a = Stub::start();
    let named = format!("a={}", a.url);
    // The single host is named by either form; a single named entry is still one host.
    forwards_the_client_token_for_one_host(&a, ("RESTACT_MCP_HOST_URL", a.url.as_str()));
    forwards_the_client_token_for_one_host(&a, ("RESTACT_MCP_HOSTS", named.as_str()));
}

fn forwards_the_client_token_for_one_host(a: &Stub, target: (&str, &str)) {
    let (_bridge, port) = spawn_listening(&[target]);
    let mut c = Client::connect(port, CLIENT);
    a.clear();

    let list = c.rpc("tools/list", json!({}));
    let tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .find(|n| n.contains("demo__greet"))
        .unwrap()
        .to_string();
    assert!(
        a.auths().iter().any(|x| x.as_deref() == Some(&*format!("Bearer {CLIENT}"))),
        "single-host listing must carry the client's token: {:?}",
        a.requests()
    );
    a.clear();
    c.rpc("tools/call", json!({"name": tool, "arguments": {}}));
    assert!(
        a.requests().iter().any(|(p, x)| p.contains("greet") && x.as_deref() == Some(&*format!("Bearer {CLIENT}"))),
        "{:?}",
        a.requests()
    );
}

// --- startup: refusal and the per-host token-source line ------------------------------------

#[test]
fn a_stdio_bridge_with_a_global_token_and_a_tokenless_host_refuses_to_start() {
    let _serial = serial();
    let mut bridge = Bridge::spawn(
        &[
            ("RESTACT_MCP_HOSTS", "a=http://127.0.0.1:1,b=http://127.0.0.1:1"),
            ("RESTACT_MCP_BEARER", "global-secret"),
            ("RESTACT_MCP_BEARER_A", "tok-a"),
        ],
        Stdio::piped(),
    );
    assert!(bridge.exits_nonzero_within(20), "must exit non-zero: {:?}", bridge.stderr_lines());
    std::thread::sleep(Duration::from_millis(200));
    let all = bridge.stderr_lines().join("\n");
    assert!(all.contains("RESTACT_MCP_BEARER_B") && all.contains("RESTACT_MCP_SHARED_BEARER"), "{all}");
    assert!(!all.contains("global-secret") && !all.contains("tok-a"), "no token value: {all}");
}

/// The startup line about one host's token: names the host, says where its token comes from.
fn token_line<'a>(lines: &'a [String], host: &str) -> Option<&'a String> {
    lines.iter().find(|l| {
        let low = l.to_ascii_lowercase();
        !low.contains("bridging") && low.contains("token") && low.contains(host)
    })
}

#[test]
fn startup_says_which_source_each_hosts_token_comes_from_and_never_a_value() {
    let _serial = serial();
    let hosts = "alpha=http://127.0.0.1:1,beta=http://127.0.0.1:1";
    for (extra, alpha_src, beta_src) in [
        (vec![("RESTACT_MCP_BEARER", "global-secret"), ("RESTACT_MCP_SHARED_BEARER", "1")], "own", "shared"),
        (vec![], "own", "none"),
    ] {
        let mut envs = vec![
            ("RESTACT_MCP_HOSTS", hosts),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-secret"),
        ];
        envs.extend(extra);
        let bridge = Bridge::spawn(&envs, Stdio::piped());
        bridge.wait_for_stderr("serving MCP over stdio");
        let lines = bridge.stderr_lines();
        let alpha = token_line(&lines, "alpha").unwrap_or_else(|| panic!("no alpha token line: {lines:?}"));
        let beta = token_line(&lines, "beta").unwrap_or_else(|| panic!("no beta token line: {lines:?}"));
        assert!(alpha.to_ascii_lowercase().contains(alpha_src), "{alpha}");
        assert!(beta.to_ascii_lowercase().contains(beta_src), "{beta}");
        let all = lines.join("\n");
        assert!(!all.contains("alpha-secret") && !all.contains("global-secret"), "token value on stderr: {all}");
    }
}

#[test]
fn token_source_lines_print_before_startup_discovery_can_fail() {
    let _serial = serial();
    let mut bridge = Bridge::spawn(
        &[
            ("RESTACT_MCP_HOSTS", "alpha=http://127.0.0.1:1,beta=http://127.0.0.1:1"),
            ("RESTACT_MCP_BEARER_ALPHA", "alpha-secret"),
            ("RESTACT_MCP_OPENAPI_ALPHA", "/nonexistent/x.json"),
        ],
        Stdio::piped(),
    );
    assert!(bridge.exits_nonzero_within(20), "{:?}", bridge.stderr_lines());
    std::thread::sleep(Duration::from_millis(200));
    let lines = bridge.stderr_lines();
    assert!(token_line(&lines, "alpha").is_some_and(|l| l.contains("own")), "{lines:?}");
    assert!(token_line(&lines, "beta").is_some_and(|l| l.contains("none")), "{lines:?}");
}
