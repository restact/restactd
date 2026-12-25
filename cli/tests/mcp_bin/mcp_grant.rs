//! `restact mcp` on a grant context: the bridge exchanges for its own short-lived token, on demand,
//! and every host call it makes carries it. Drives the real binary over stdio (and the listening
//! transport) against the grant mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::grant_support::*;
use crate::ports::free_port;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ENDED: &str = "the grant for context agent has ended; run \u{60}restact grant create agent\u{60} again";
const FIXTURE: &str = include_str!("../fixtures/discovery-real.json");
const STORED: &str = "stored-context-token";

/// A host with delegation on and the ordinary data-plane features, so tools and resources exist.
async fn bridge_host(expires_in: u64) -> GrantHost {
    let h = grant_host(expires_in).await;
    let mut features: Vec<String> = serde_json::from_str::<Value>(FIXTURE).unwrap()["service"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap().to_string())
        .collect();
    features.push("delegated-tokens".into());
    features.push("delegated-client-actors".into());
    h.with(|s| s.features = features);
    h
}

/// A running bridge process on stdio, killed on drop.
struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Receiver<String>,
    err: Arc<Mutex<String>>,
    next: u64,
    /// Every stdout line that was not JSON: the MCP wire carries only JSON-RPC.
    stray: Vec<String>,
    /// Responses read while waiting for another id.
    parked: Vec<Value>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(d: &Dir, args: &[&str], env: &[(&str, &str)]) -> Bridge {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &d.0)
        .env("RESTACT_CONFIG", d.config())
        // A Mac test run never reaches the login Keychain.
        .env("RESTACT_TEST_GRANT_STORE", "file")
        .envs(env.iter().copied())
        .args(args)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn restact mcp");
    let stdin = child.stdin.take();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, out) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let err: Arc<Mutex<String>> = Arc::default();
    let sink = err.clone();
    let mut stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    Bridge { child, stdin, out, err, next: 1, stray: Vec::new(), parked: Vec::new() }
}

impl Bridge {
    fn write(&mut self, v: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn wait(&mut self, id: u64) -> Value {
        if let Some(i) = self.parked.iter().position(|v| v["id"] == id) {
            return self.parked.remove(i);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .out
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no answer to id {id}; stderr: {}", self.stderr()));
            match serde_json::from_str::<Value>(&line) {
                Ok(v) if v["id"] == id => return v,
                Ok(v) if v.get("id").is_some() => self.parked.push(v),
                Ok(_) => {}
                Err(_) => self.stray.push(line),
            }
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.wait(id)
    }

    fn start(d: &Dir, env: &[(&str, &str)]) -> Bridge {
        let mut b = spawn(d, &["--context", "agent"], env);
        b.handshake();
        b
    }

    fn handshake(&mut self) {
        let r = self.rpc(
            "initialize",
            json!({"protocolVersion": "2025-03-26", "capabilities": {},
                   "clientInfo": {"name": "grant-test", "version": "0"}}),
        );
        assert!(r.get("result").is_some(), "initialize: {r}; stderr: {}", self.stderr());
        self.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn call(&mut self, route: &str) -> Value {
        self.rpc("tools/call", json!({"name": "call_function", "arguments": {"route": route}}))
    }

    fn stderr(&self) -> String {
        self.err.lock().unwrap().clone()
    }

    fn close_and_collect(mut self) -> (String, Vec<String>) {
        drop(self.stdin.take());
        std::thread::sleep(Duration::from_millis(300));
        let _ = self.child.kill();
        let _ = self.child.wait();
        while let Ok(line) = self.out.try_recv() {
            if serde_json::from_str::<Value>(&line).is_err() {
                self.stray.push(line);
            }
        }
        (self.stderr(), std::mem::take(&mut self.stray))
    }
}

fn refused(v: &Value) -> bool {
    v.get("error").is_some() || v["result"]["isError"] == true
}

fn assert_ok(v: &Value, what: &str) {
    assert!(!refused(v), "{what}: {v}");
}

fn n_of(auth: &str) -> u32 {
    auth.strip_prefix("Bearer access-token-")
        .and_then(|r| r.split('-').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("not a grant access token: {auth}"))
}

fn greets(h: &GrantHost) -> Vec<String> {
    h.to("GET", "/act/demo:greet").iter().map(|r| r.header("authorization").unwrap_or("-").to_string()).collect()
}

fn no_secret(text: &str, what: &str) {
    for leak in ["grant-secret-", "access-token-", SECRET0] {
        assert!(!text.contains(leak), "{what} carries {leak}:\n{text}");
    }
}

fn setup(h: &GrantHost) -> Dir {
    let d = Dir::new("mcpgrant");
    write_grant_context(&d, "agent", &h.url(), SECRET0);
    d
}

// ---- every host call carries the grant's bearer -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn no_host_call_goes_out_without_the_grants_bearer() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.rpc("tools/list", json!({})), "tools/list");
    assert_ok(&b.call("demo:greet"), "call_function");
    assert_ok(&b.rpc("resources/list", json!({})), "resources/list");
    assert_ok(&b.rpc("resources/templates/list", json!({})), "resources/templates/list");
    let uri = format!("{}/act/demo", h.url());
    assert_ok(&b.rpc("resources/read", json!({"uri": uri})), "resources/read of an object");
    assert_ok(&b.rpc("resources/read", json!({"uri": "restact-mcp:guide/authoring"})), "resources/read of the guide");
    let (err, stray) = b.close_and_collect();
    assert!(stray.is_empty(), "stdout carries only JSON-RPC: {stray:?}");
    no_secret(&err, "stderr");

    let reqs = h.requests();
    // The intercept fired: discovery, the verb call, the object read and the exchange all happened.
    assert!(!h.to("GET", "/.well-known/restact").is_empty(), "{reqs:?}");
    assert_eq!(greets(&h).len(), 1, "{reqs:?}");
    assert!(!h.to("GET", "/act/demo").is_empty(), "the object read never reached the host: {reqs:?}");
    assert!(!h.exchange_requests().is_empty());
    for r in &reqs {
        if r.path == "/act/tokens/exchange" {
            assert_eq!(r.header("authorization"), None);
            continue;
        }
        let a = r.header("authorization").unwrap_or_else(|| panic!("{} {} went out with no bearer", r.method, r.path));
        n_of(a);
    }
    assert_eq!(h.errors(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_context_enriches_tool_schemas_from_the_hosts_own_document_fetched_with_the_grants_bearer() {
    let h = bridge_host(900).await;
    h.with(|s| {
        s.openapi = Some(json!({"openapi": "3.1.0", "paths": {"/act/demo:greet": {"get": {
            "x-restact-verb": {},
            "requestBody": {"content": {"application/json": {"schema": {
                "type": "object", "properties": {"grant_doc_marker": {"type": "string"}}}}}}}}}}))
    });
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    let listed = b.rpc("tools/list", json!({}));
    assert_ok(&listed, "tools/list");
    assert!(listed.to_string().contains("grant_doc_marker"), "tools/list carries no schema from the host's document");
    let (err, _) = b.close_and_collect();
    no_secret(&err, "stderr");
    let docs = h.to("GET", "/openapi.json");
    assert!(!docs.is_empty(), "the document was never fetched: {:?}", h.requests());
    for r in &docs {
        n_of(r.header("authorization").expect("the document fetch carried no bearer"));
    }
    assert_eq!(h.errors(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_context_can_come_from_the_environment() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    let mut b = spawn(&d, &[], &[("RESTACT_CONTEXT", "agent")]);
    b.handshake();
    assert_ok(&b.call("demo:greet"), "call_function");
    assert!(greets(&h).iter().all(|a| a.starts_with("Bearer access-token-")), "{:?}", greets(&h));
    assert_eq!(h.exchange_requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_secret_reaches_the_bridges_output_at_trace_level() {
    // Short-lived tokens, so the listing and the call below each exchange and the scripted refusal is reached.
    let h = bridge_host(2).await;
    let d = setup(&h);
    let mut b = spawn(&d, &["--context", "agent"], &[("RUST_LOG", "trace")]);
    b.handshake();
    assert_ok(&b.rpc("tools/list", json!({})), "tools/list");
    let call = b.call("demo:greet");
    assert_ok(&call, "call_function");
    no_secret(&call.to_string(), "a tool result");
    // An ended grant too: its error text must not name the secret either.
    h.with(|s| s.expires_in = 2);
    let _ = b.rpc("tools/list", json!({}));
    h.with(|s| s.script.push_back(Script::Reply(401, json!({"error": "invalid_grant", "status": 401}))));
    let ended = b.call("demo:greet");
    assert!(refused(&ended), "{ended}");
    no_secret(&ended.to_string(), "the ended error");
    let (err, stray) = b.close_and_collect();
    assert!(stray.is_empty(), "stdout carries only JSON-RPC: {stray:?}");
    no_secret(&err, "stderr");
    let file = std::fs::read_to_string(d.grant_file("agent")).unwrap();
    assert!(!file.contains("access-token-"), "no bearer is ever written to disk");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_tool_calls_share_one_exchange() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    let ids: Vec<u64> = (0..8)
        .map(|_| b.send("tools/call", json!({"name": "call_function", "arguments": {"route": "demo:greet"}})))
        .collect();
    for id in ids {
        assert_ok(&b.wait(id), "a concurrent call");
    }
    assert_eq!(h.exchange_requests().len(), 1, "one exchange per token life, not one per call");
    let seen = greets(&h);
    assert_eq!(seen.len(), 8, "{seen:?}");
    assert!(seen.iter().all(|a| n_of(a) == 1), "{seen:?}");
}

// ---- refresh --------------------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_token_near_expiry_is_exchanged_again_before_the_next_call() {
    let h = bridge_host(2).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.rpc("tools/list", json!({})), "tools/list");
    let before = h.exchange_requests().len() as u32;
    assert!(before >= 1, "the start reads need a token");
    assert_ok(&b.call("demo:greet"), "call_function");
    assert!(h.exchange_requests().len() as u32 > before, "a token with 2 s left must be exchanged again");
    let used = n_of(&greets(&h)[0]);
    assert!(used > before, "the call used token {used}, minted before the call (exchanges before it: {before})");
    assert!(!h.with(|s| s.revoked));
    assert_eq!(h.errors(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_on_short_lived_tokens_never_present_a_retired_secret() {
    let h = bridge_host(2).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    let ids: Vec<u64> = (0..6)
        .map(|_| b.send("tools/call", json!({"name": "call_function", "arguments": {"route": "demo:greet"}})))
        .collect();
    for id in ids {
        assert_ok(&b.wait(id), "a concurrent call");
    }
    assert!(!h.with(|s| s.revoked), "two exchanges of one secret revoke the grant");
    assert_eq!(greets(&h).len(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_rotated_by_another_process_is_picked_up_and_the_bridge_keeps_working() {
    let h = bridge_host(2).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.call("demo:greet"), "the first call");
    // A parallel CLI exchange rotates the secret the bridge last saved.
    let o = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("HOME", &d.0)
        .env("RESTACT_CONFIG", d.config())
        .env("RESTACT_TEST_GRANT_STORE", "file")
        .args(["--context", "agent", "get", "x"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(h.to("GET", "/act/x").len(), 1, "the CLI's own exchange and call must have happened");
    // The token has 2 s left, so the next call exchanges: with the secret the CLI left on disk.
    assert_ok(&b.call("demo:greet"), "the call after the other process rotated");
    assert_ok(&b.call("demo:greet"), "and the one after");
    assert!(!h.with(|s| s.revoked), "the bridge presented a secret another process had retired");
    assert_eq!(h.errors(), Vec::<String>::new());
}

// ---- an ended grant -------------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_ended_grant_is_a_tool_error_the_bridge_stays_up_and_later_calls_send_nothing() {
    let h = bridge_host(2).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.call("demo:greet"), "before the grant ends");
    h.with(|s| s.script.push_back(Script::Reply(401, json!({"error": "invalid_grant", "status": 401}))));
    let r = b.call("demo:greet");
    assert!(refused(&r), "{r}");
    assert!(r.to_string().contains(ENDED), "the error must name the context and the command: {r}");
    assert!(std::fs::read_to_string(d.grant_file("agent")).unwrap().contains("ended = true"));
    // Still up: the bridge answers a ping.
    assert!(b.rpc("ping", json!({})).get("result").is_some());
    let n = h.requests().len();
    for _ in 0..2 {
        let r = b.call("demo:greet");
        assert!(refused(&r), "{r}");
        assert!(r.to_string().contains(ENDED), "{r}");
    }
    let r = b.rpc("tools/list", json!({}));
    assert!(refused(&r), "a listing needs a token too: {r}");
    assert_eq!(h.requests().len(), n, "an ended grant must not reach the host again: {:?}", &h.requests()[n..]);
    assert!(b.rpc("ping", json!({})).get("result").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_has_revoked_the_grant_ends_it_at_the_next_exchange() {
    let h = bridge_host(2).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.call("demo:greet"), "before the revoke");
    h.with(|s| s.revoked = true);
    let r = b.call("demo:greet");
    assert!(refused(&r), "{r}");
    assert!(r.to_string().contains(ENDED), "{r}");
}

// ---- a 401 on an ordinary call --------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_401_on_an_ordinary_call_exchanges_once_more_and_retries_once() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.rpc("tools/list", json!({})), "tools/list");
    let before = h.exchange_requests().len();
    h.with(|s| s.data_script.push_back(401));
    assert_ok(&b.call("demo:greet"), "the call that was 401 once");
    assert_eq!(h.exchange_requests().len(), before + 1);
    let seen = greets(&h);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(n_of(&seen[1]) > n_of(&seen[0]), "the retry must carry the new token: {seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_401_is_final_and_there_is_no_third_exchange() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    let mut b = Bridge::start(&d, &[]);
    assert_ok(&b.rpc("tools/list", json!({})), "tools/list");
    let before = h.exchange_requests().len();
    h.with(|s| {
        s.data_script.push_back(401);
        s.data_script.push_back(401);
    });
    let r = b.call("demo:greet");
    assert!(refused(&r), "{r}");
    assert_eq!(h.exchange_requests().len(), before + 1, "one re-exchange, not a loop");
    assert_eq!(greets(&h).len(), 2);
    assert!(b.rpc("ping", json!({})).get("result").is_some());
    no_secret(&r.to_string(), "the refusal");
}

// ---- listening and multi-host modes use no grant --------------------------------------------------------------------

fn http_post(port: u16, token: &str, sid: Option<&str>, body: &Value) -> (String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let payload = body.to_string();
    let mut head = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\ncontent-type: application/json\r\n\
         accept: application/json, text/event-stream\r\nauthorization: Bearer {token}\r\n\
         content-length: {}\r\nconnection: close\r\n",
        payload.len()
    );
    if let Some(sid) = sid {
        head.push_str(&format!("mcp-session-id: {sid}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(payload.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).to_string();
    let (h, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (h.to_string(), b.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listening_bridge_takes_the_url_only_and_never_exchanges() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let b = spawn(&d, &["--context", "agent"], &[("RESTACT_MCP_LISTEN", listen.as_str())]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    let sid = loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            let (head, _) = http_post(port, "client-tok", None, &init);
            if let Some(sid) = head.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_string())
            }) {
                break sid;
            }
        }
        assert!(Instant::now() < deadline, "the listening bridge never came up; stderr: {}", b.stderr());
        std::thread::sleep(Duration::from_millis(100));
    };
    http_post(port, "client-tok", Some(&sid), &json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let (_, body) =
        http_post(port, "client-tok", Some(&sid), &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}));
    assert!(body.contains("call_function"), "{body}");

    let said: Vec<String> = b.stderr().lines().filter(|l| l.contains("grant")).map(str::to_string).collect();
    assert_eq!(said.len(), 1, "exactly one stderr line about the grant: {said:?}");
    assert!(said[0].contains("not used"), "{said:?}");
    assert!(h.exchange_requests().is_empty(), "a listening bridge never exchanges");
    let disco = h.to("GET", "/.well-known/restact");
    assert!(!disco.is_empty(), "the listing never reached the host");
    // The start-up document probe is anonymous (the listener holds no token); every credential that
    // goes out is the HTTP client's own.
    let sent: Vec<_> = disco.iter().filter(|r| r.header("authorization").is_some()).collect();
    assert!(!sent.is_empty(), "the client's listing carried no bearer: {disco:?}");
    for r in sent {
        assert_eq!(
            r.header("authorization"),
            Some("Bearer client-tok"),
            "only the HTTP client's own bearer goes to the host"
        );
    }
    assert!(std::fs::read_to_string(d.grant_file("agent")).unwrap().contains(SECRET0), "the secret must be untouched");
}

/// Gives context `agent` a stored token beside its grant.
fn store_token(d: &Dir) {
    use std::os::unix::fs::PermissionsExt;
    let p = d.0.join("credentials.toml");
    std::fs::write(&p, format!("[contexts.agent]\ntoken = \"{STORED}\"\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_context_with_a_grant_and_a_stored_token_is_refused_and_sends_nothing() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    store_token(&d);
    let listen = format!("127.0.0.1:{}", free_port());
    for env in [&[][..], &[("RESTACT_MCP_LISTEN", listen.as_str())][..]] {
        let mut b = spawn(&d, &["--context", "agent"], env);
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(s) = b.child.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < deadline, "{env:?}: the bridge started; stderr: {}", b.stderr());
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(status.code(), Some(2), "{env:?}: {}", b.stderr());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !b.stderr().contains("restact context rm agent") {
            assert!(Instant::now() < deadline, "{env:?}: {}", b.stderr());
            std::thread::sleep(Duration::from_millis(20));
        }
        let err = b.stderr();
        assert!(err.contains("context agent has a grant and a stored token"), "{env:?}: {err}");
        assert!(!err.contains(STORED), "{env:?}: the message shows the token");
        no_secret(&err, "stderr");
    }
    let get = Command::new(env!("CARGO_BIN_EXE_restact"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &d.0)
        .env("RESTACT_CONFIG", d.config())
        .env("RESTACT_TEST_GRANT_STORE", "file")
        .args(["--context", "agent", "get", "x"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&get.stderr);
    assert_eq!(get.status.code(), Some(2), "get: {err}");
    assert!(err.contains("context agent has a grant and a stored token"), "get: {err}");
    assert!(!err.contains(STORED), "get: the message shows the token");
    assert!(h.requests().is_empty(), "a refused command sent a request: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_host_mode_does_not_read_contexts_and_never_exchanges() {
    let h = bridge_host(900).await;
    let d = setup(&h);
    // The grant context is current, so a bridge that read contexts here would pick it up.
    let cfg = std::fs::read_to_string(d.config()).unwrap();
    std::fs::write(d.config(), format!("current-context = \"agent\"\n{cfg}")).unwrap();
    let hosts = format!("a={}", h.url());
    let mut b = spawn(&d, &[], &[("RESTACT_MCP_HOSTS", hosts.as_str())]);
    b.handshake();
    assert_ok(&b.rpc("tools/list", json!({})), "tools/list");
    assert!(h.exchange_requests().is_empty(), "multi-host mode never exchanges");
    let disco = h.to("GET", "/.well-known/restact");
    assert!(!disco.is_empty(), "the listing never reached the host");
    for r in h.requests() {
        assert_eq!(r.header("authorization"), None, "{} {}: no grant bearer in multi-host mode", r.method, r.path);
    }
    assert!(std::fs::read_to_string(d.grant_file("agent")).unwrap().contains(SECRET0));
}
