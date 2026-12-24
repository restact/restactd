//! The bridge's configured write scope (RESTACT_MCP_WRITE_SCOPE, ADR-0187): every host request a tool
//! call causes carries the scope, a host that cannot honour it is refused before anything is sent, and
//! the scope composes with RESTACT_MCP_FOREIGN_ACTIONS with the narrower one winning.
//! Black-box: the real binary against a recording stub host, on stdio and Streamable HTTP.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const VAR: &str = "RESTACT_MCP_WRITE_SCOPE";
const FEATURE: &str = "invocation-write-scope";
const SCOPE_FIELD: &str = "restact-write-scope";
const OBJECT: &str = "rest-act:plugin/object@0.1.0";

/// What the operator writes, and the one serialisation the bridge sends for it: members as the host
/// echoes them, joined by a comma and one space.
const RAW_LIST: &str = r#"  "agent/notes" ,"agent/logs"  "#;
const CANON_LIST: &str = r#""agent/notes", "agent/logs""#;
const ONE: &str = r#""agent/notes""#;

const FEATURES: &[&str] = &[
    "data-plane",
    FEATURE,
    "verb-owned-by-caller",
    "schedules",
    "verb-subscriptions",
    "object-provenance",
    "object-access-read",
    "object-policy-read",
    "binary-values",
    "async-operations",
    "verb-conditional-requests",
];

// ---------------------------------------------------------------- the stub host

/// One request the stub saw.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    scope: Option<String>,
}

impl Seen {
    fn is_discovery(&self) -> bool {
        self.method == "GET" && (self.path.starts_with("/.well-known/restact") || self.path.starts_with("/openapi."))
    }

    /// A request a tool call put on the host: neither the bridge's own discovery read nor its
    /// unauthenticated route probe.
    fn is_call(&self) -> bool {
        !self.is_discovery() && self.method != "OPTIONS"
    }
}

/// How the stub treats the scope field on the way back.
#[derive(Clone)]
enum Echo {
    Same,
    Missing,
    Fixed(String),
}

#[derive(Clone)]
struct Cfg {
    features: Vec<String>,
    verbs: Value,
    echo: Echo,
    /// (path prefix, status, problem detail): every request under the prefix is answered with that problem.
    problems: Vec<(String, u16, String)>,
}

struct Stub {
    url: String,
    log: Arc<Mutex<Vec<Seen>>>,
}

impl Stub {
    fn start(features: &[&str], verbs: Value) -> Stub {
        Stub::start_with(Cfg {
            features: features.iter().map(|s| (*s).to_string()).collect(),
            verbs,
            echo: Echo::Same,
            problems: vec![],
        })
    }

    fn start_with(cfg: Cfg) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let sink = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (sink, cfg) = (sink.clone(), cfg.clone());
                std::thread::spawn(move || serve_one(stream, &sink, &cfg));
            }
        });
        Stub { url, log }
    }

    fn all(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<Seen> {
        self.all().into_iter().filter(Seen::is_call).collect()
    }

    fn discoveries(&self) -> Vec<Seen> {
        self.all().into_iter().filter(Seen::is_discovery).collect()
    }

    fn mark(&self) -> usize {
        self.all().len()
    }

    fn calls_since(&self, mark: usize) -> Vec<Seen> {
        self.all().into_iter().skip(mark).filter(Seen::is_call).collect()
    }
}

fn serve_one(mut stream: TcpStream, log: &Arc<Mutex<Vec<Seen>>>, cfg: &Cfg) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut scope = None;
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
            if k == SCOPE_FIELD {
                scope = Some(v);
            } else if k == "content-length" {
                length = v.parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; length];
    let _ = reader.read_exact(&mut body);
    let seen = Seen { method: method.clone(), path: path.clone(), scope: scope.clone() };
    log.lock().unwrap().push(seen.clone());

    let (status, ctype, payload, echo_header) = if seen.is_discovery() && path.starts_with("/.well-known/restact") {
        let doc = json!({"service": {"features": cfg.features}, "verbs": cfg.verbs});
        (200, "application/json", doc.to_string(), None)
    } else if seen.is_discovery() {
        (404, "application/json", "{}".to_string(), None)
    } else if method == "OPTIONS" {
        (204, "application/json", String::new(), None)
    } else {
        let echo = scope.as_ref().and_then(|s| match &cfg.echo {
            Echo::Same => Some(s.clone()),
            Echo::Missing => None,
            Echo::Fixed(v) => Some(v.clone()),
        });
        match cfg.problems.iter().find(|(prefix, _, _)| path.starts_with(prefix.as_str())) {
            Some((_, status, detail)) => {
                let p = json!({"type": "about:blank", "title": "refused", "status": status, "detail": detail,
                               "restact_code": if *status == 403 { "forbidden" } else { "invalid-input" }});
                (*status, "application/problem+json", p.to_string(), echo)
            }
            None if method == "GET" && (path == "/act" || path.starts_with("/act?")) => {
                (200, "application/json", r#"{"objects":[{"path":"listed/obj","properties":1}]}"#.to_string(), echo)
            }
            None => (200, "application/json", r#"{"ok":true}"#.to_string(), echo),
        }
    };
    let mut head = format!(
        "HTTP/1.1 {status} x\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n",
        payload.len()
    );
    if method == "OPTIONS" {
        head.push_str("allow: POST, OPTIONS\r\n");
    }
    if let Some(v) = echo_header {
        head.push_str(&format!("{SCOPE_FIELD}: {v}\r\n"));
    }
    let _ = write!(stream, "{head}\r\n{payload}");
}

/// A listed verb, as a discovery document carries it.
fn verb(route: &str, kind: &str, owned: bool, runs_as_owner: bool) -> Value {
    let name = route.rsplit(':').next().unwrap_or(route);
    let mut v = json!({"name": name, "kind": kind, "capabilities": {"interfaces": [OBJECT]}});
    if runs_as_owner {
        v["runsAs"] = json!("owner");
    }
    json!({"route": route, "verb": v, "ownedByCaller": owned})
}

fn plain_verbs() -> Value {
    json!([verb("demo:act", "action", true, false), verb("demo:fn", "function", true, false)])
}

// ---------------------------------------------------------------- the bridge, on stdio

struct Session {
    child: Child,
    stdin: std::process::ChildStdin,
    rx: Receiver<Value>,
    next: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bridge_command(envs: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    cmd.arg("mcp").env_clear().env("PATH", std::env::var("PATH").unwrap_or_default()).envs(envs.iter().copied());
    cmd
}

impl Session {
    fn start(envs: &[(&str, &str)]) -> Session {
        let mut child = bridge_command(envs)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn restact mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        let mut s = Session { child, stdin, rx, next: 0 };
        s.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "scope", "version": "0"}}),
        );
        writeln!(s.stdin, r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#).unwrap();
        s.stdin.flush().unwrap();
        s
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
        self.stdin.flush().unwrap();
        loop {
            let v = self.rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("no answer to {method}"));
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
        }
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        self.rpc("tools/call", json!({"name": tool, "arguments": args}))
    }
}

/// Everything a tools/call answer said, as one string.
fn said(r: &Value) -> String {
    let err = r["error"]["message"].as_str().unwrap_or("");
    let texts: Vec<&str> = r["result"]["content"]
        .as_array()
        .map(|c| c.iter().filter_map(|b| b["text"].as_str()).collect())
        .unwrap_or_default();
    format!("{err} {}", texts.join(" "))
}

fn refused(r: &Value) -> bool {
    r.get("error").is_some() || r["result"]["isError"] == json!(true)
}

fn env_with<'a>(stub: &'a Stub, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut e = vec![("RESTACT_MCP_HOST_URL", stub.url.as_str()), ("RESTACT_MCP_BEARER", "agent-tok")];
    e.extend_from_slice(extra);
    e
}

/// Parallel bridges and stubs race for ephemeral ports, so the tests run one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------- one call per tool family

/// (label, tool, arguments): the tools whose host requests the scope must ride, one per kind of
/// route the bridge reaches. The file-root tools are added by the caller (they need a directory).
fn family_calls() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        ("a verb action by its route", "call_action", json!({"route": "demo:act", "input": {}})),
        ("a verb function by its route", "call_function", json!({"route": "demo:fn"})),
        ("a discovered action tool", "demo__act", json!({})),
        ("a discovered function tool", "demo__fn", json!({})),
        ("a data-plane write", "put_object", json!({"path": "agent/notes/a", "value": {"k": 1}})),
        ("a data-plane delete", "delete_object", json!({"path": "agent/notes/a"})),
        ("a data-plane read", "get_object", json!({"path": "agent/notes/a"})),
        ("a listing", "list_objects", json!({})),
        ("a provenance read", "get_provenance", json!({"path": "agent/notes/a"})),
        ("an access read", "get_access", json!({"path": "agent/notes/a"})),
        ("a policy read", "get_policy", json!({"path": "agent/notes/a"})),
        ("a verb read", "get_verb", json!({"object": "demo", "verb": "act"})),
        ("a verb history read", "verb_history", json!({"object": "demo", "verb": "act"})),
        (
            "a deploy",
            "deploy_verb",
            json!({"object": "demo", "verb": "fresh", "kind": "function", "source": "function invoke(i){ return 1; }"}),
        ),
        ("a verb delete", "delete_verb", json!({"object": "demo", "verb": "act"})),
        (
            "a rollback",
            "rollback_verb",
            json!({"object": "demo", "verb": "act", "sha256": "0000000000000000000000000000000000000000000000000000000000000000"}),
        ),
        (
            "a verb policy write",
            "set_verb_policy",
            json!({"object": "demo", "verb": "act", "policy": {"execute": ["owner"]}}),
        ),
        (
            "a verb props write",
            "set_verb_props",
            json!({"object": "demo", "verb": "act", "dataProperties": [{"name": "a", "type": "string"}]}),
        ),
        ("a schedule create", "create_schedule", json!({"target": "demo:act", "intervalSeconds": 60})),
        ("a subscription create", "create_subscription", json!({"topic": "t", "target": "demo:act"})),
        ("a registration list", "list_registrations", json!({})),
        ("a registration delete", "delete_registration", json!({"id": "r1", "kind": "schedule"})),
        ("an operation poll", "get_operation", json!({"name": "operations/op1"})),
    ]
}

fn blob_calls() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            "a blob upload",
            "put_blob",
            json!({"path": "agent/notes/b", "file": "up.bin", "content_type": "application/octet-stream"}),
        ),
        ("a blob download", "get_blob", json!({"path": "agent/notes/b", "file": "down.bin"})),
    ]
}

/// A file root under the system temp directory (TMPDIR is honoured), removed when it goes out of scope.
pub(crate) struct TempRoot(std::path::PathBuf);

impl std::ops::Deref for TempRoot {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn temp_root(tag: &str) -> TempRoot {
    let root = std::env::temp_dir().join(format!("restact-scope-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("up.bin"), b"payload").unwrap();
    TempRoot(root)
}

const ADMIN_ENV: &[(&str, &str)] = &[
    ("RESTACT_MCP_FOREIGN_ACTIONS", "allow"),
    ("RESTACT_MCP_ALLOW_VERB_ADMIN", "1"),
    ("RESTACT_MCP_ALLOW_REGISTRATIONS", "1"),
];

/// How the bridge treats a tool's host request under a configured scope, by what the host's classifier
/// (write_scope.rs, Route::Act vs Route::Other) does with the field on that route and method.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    /// The host takes the field there (object, invocation and blob routes): sent.
    Send,
    /// A safe read on a route the host refuses the field on: sent without it, and it works.
    Plain,
    /// An unsafe request on such a route: refused by the bridge, nothing sent.
    Refuse,
    /// Reads discovery only.
    Local,
}

/// tool -> class. The bridge's own table must classify the same set; a built-in tool missing here fails the guard
/// test below, so a new tool is classified in both places.
const BUILTIN_CLASSES: &[(&str, Class)] = &[
    ("call_function", Class::Send),
    ("call_action", Class::Send),
    ("put_object", Class::Send),
    ("delete_object", Class::Send),
    ("get_object", Class::Send),
    ("get_provenance", Class::Send),
    ("get_access", Class::Send),
    ("get_policy", Class::Send),
    ("put_blob", Class::Send),
    ("get_blob", Class::Send),
    ("list_objects", Class::Plain),
    ("get_verb", Class::Plain),
    ("verb_history", Class::Plain),
    ("list_registrations", Class::Plain),
    ("get_operation", Class::Plain),
    ("deploy_verb", Class::Refuse),
    ("delete_verb", Class::Refuse),
    ("rollback_verb", Class::Refuse),
    ("set_verb_policy", Class::Refuse),
    ("set_verb_props", Class::Refuse),
    ("create_schedule", Class::Refuse),
    ("create_subscription", Class::Refuse),
    ("delete_registration", Class::Refuse),
    ("host_features", Class::Local),
];

fn class_of_tool(tool: &str) -> Class {
    if tool.contains("__") {
        return Class::Send; // a discovered verb: GET or POST /act/<obj>:<verb>
    }
    BUILTIN_CLASSES
        .iter()
        .find(|(n, _)| *n == tool)
        .map(|(_, c)| *c)
        .unwrap_or_else(|| panic!("unclassified tool {tool}"))
}

struct Run {
    what: String,
    class: Class,
    refused: bool,
    text: String,
    calls: Vec<Seen>,
}

/// Runs every family against a stub, one call each.
fn run_families(scope: Option<&str>) -> (Stub, Vec<Run>) {
    let stub = Stub::start(&[FEATURES, &["data-plane"]].concat(), plain_verbs());
    let root = temp_root(if scope.is_some() { "set" } else { "unset" });
    let root_s = root.to_string_lossy().to_string();
    let mut envs = env_with(&stub, ADMIN_ENV);
    envs.push(("RESTACT_MCP_FILE_ROOT", root_s.as_str()));
    if let Some(s) = scope {
        envs.push((VAR, s));
    }
    let mut session = Session::start(&envs);
    let mut out = Vec::new();
    for (label, tool, args) in family_calls().into_iter().chain(blob_calls()) {
        let mark = stub.mark();
        let r = session.call(tool, args);
        let text = said(&r);
        out.push(Run {
            what: format!("{label} ({tool}): {}", text.chars().take(120).collect::<String>()),
            class: class_of_tool(tool),
            refused: refused(&r),
            text,
            calls: stub.calls_since(mark),
        });
    }
    (stub, out)
}

#[test]
fn without_the_variable_no_tool_call_carries_a_scope() {
    let _g = serial();
    let (stub, runs) = run_families(None);
    for run in &runs {
        assert!(!run.calls.is_empty(), "the call reached the host, so the control is not vacuous: {}", run.what);
        assert!(run.calls.iter().all(|c| c.scope.is_none()), "{}: {:?}", run.what, run.calls);
    }
    assert!(!stub.discoveries().is_empty(), "the bridge read discovery");
}

/// The three classes under one configured scope: Send carries exactly the canonical value, Plain carries none and is
/// answered normally, Refuse is refused naming the variable with nothing sent.
fn check_classes(scope: &str, canon: &str) {
    let (stub, runs) = run_families(Some(scope));
    let mut wrong = Vec::new();
    for run in &runs {
        match run.class {
            Class::Send => {
                if run.calls.is_empty() {
                    wrong.push(format!("Send: no host request at all: {}", run.what));
                }
                for c in &run.calls {
                    if c.scope.as_deref() != Some(canon) {
                        wrong.push(format!("Send: {} {} sent {:?}: {}", c.method, c.path, c.scope, run.what));
                    }
                }
            }
            Class::Plain => {
                if run.calls.is_empty() || run.refused {
                    wrong.push(format!("Plain: a safe read is served (calls {:?}): {}", run.calls, run.what));
                }
                for c in run.calls.iter().filter(|c| c.scope.is_some()) {
                    wrong.push(format!("Plain: {} {} must carry no header, sent {:?}", c.method, c.path, c.scope));
                }
            }
            Class::Refuse => {
                let lower = run.text.to_lowercase();
                if !run.refused || !run.text.contains(VAR) || !lower.contains("cannot bound") || !run.calls.is_empty() {
                    wrong.push(format!(
                        "Refuse: want a refusal naming {VAR} and saying the host cannot bound it, nothing sent (sent {:?}): {}",
                        run.calls, run.what
                    ));
                }
            }
            Class::Local => {}
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let disc = stub.discoveries();
    assert!(!disc.is_empty(), "the bridge read discovery, so the exemption below is exercised");
    assert!(disc.iter().all(|d| d.scope.is_none()), "discovery reads carry no scope: {disc:?}");
}

#[test]
fn every_tool_class_behaves_by_route_on_stdio() {
    let _g = serial();
    check_classes(RAW_LIST, CANON_LIST);
}

#[test]
fn none_follows_the_same_classes_as_a_list() {
    let _g = serial();
    check_classes(" none ", "none");
}

#[test]
fn every_listed_builtin_tool_has_a_class() {
    let _g = serial();
    let stub = Stub::start(&[FEATURES, &["data-plane"]].concat(), json!([]));
    let root = temp_root("guard");
    let root_s = root.to_string_lossy().to_string();
    let mut envs = env_with(&stub, ADMIN_ENV);
    envs.push(("RESTACT_MCP_FILE_ROOT", root_s.as_str()));
    envs.push((VAR, ONE));
    let mut s = Session::start(&envs);
    let listed: Vec<String> = s.rpc("tools/list", json!({}))["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    let unclassified: Vec<_> = listed.iter().filter(|n| !BUILTIN_CLASSES.iter().any(|(b, _)| b == n)).collect();
    assert!(
        unclassified.is_empty(),
        "a listed built-in tool has no class in this table or the bridge's: {unclassified:?}"
    );
    let stale: Vec<_> = BUILTIN_CLASSES.iter().map(|(n, _)| *n).filter(|n| !listed.iter().any(|l| l == n)).collect();
    assert!(stale.is_empty(), "classified but no longer listed: {stale:?}");
}

#[test]
fn an_operation_poll_carries_no_header_and_succeeds_under_the_scope() {
    let _g = serial();
    let stub = Stub::start(FEATURES, plain_verbs());
    let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), (VAR, ONE)]));
    let r = s.call("get_operation", json!({"name": "operations/op1"}));
    let calls = stub.calls();
    assert!(!refused(&r), "{}", said(&r));
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].path.starts_with("/operations/op1") && calls[0].scope.is_none(), "{calls:?}");
}

#[test]
fn an_anonymous_call_carries_the_configured_scope_too() {
    let _g = serial();
    let stub = Stub::start(FEATURES, plain_verbs());
    let mut s = Session::start(&[
        ("RESTACT_MCP_HOST_URL", stub.url.as_str()),
        ("RESTACT_MCP_FOREIGN_ACTIONS", "read-only"),
        (VAR, ONE),
    ]);
    let mark = stub.mark();
    s.call("call_action", json!({"route": "demo:act", "input": {}}));
    let calls = stub.calls_since(mark);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].scope.as_deref(), Some(ONE), "no bearer is no reason to drop the scope");
}

// ---------------------------------------------------------------- Streamable HTTP and several hosts

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Listening {
    child: Child,
    port: u16,
    sid: String,
    next: u64,
}

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn post(port: u16, token: &str, sid: Option<&str>, body: &Value) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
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
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(payload.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).to_string();
    let (h, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (h.to_string(), b.to_string())
}

impl Listening {
    fn start(envs: &[(&str, &str)]) -> Listening {
        let port = free_port();
        let listen = format!("127.0.0.1:{port}");
        let mut all = envs.to_vec();
        all.push(("RESTACT_MCP_LISTEN", listen.as_str()));
        let child =
            bridge_command(&all).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let mut l = Listening { child, port, sid: String::new(), next: 1 };
        let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"scope","version":"0"}}});
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                let (head, _) = post(port, "agent-tok", None, &init);
                if let Some(sid) = head.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("mcp-session-id").then(|| v.trim().to_string())
                }) {
                    l.sid = sid;
                    break;
                }
            }
            assert!(Instant::now() < deadline, "the listening bridge never answered initialize");
            std::thread::sleep(Duration::from_millis(50));
        }
        post(port, "agent-tok", Some(&l.sid), &json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        l
    }

    fn call(&mut self, tool: &str, args: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let body = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}});
        let (_, text) = post(self.port, "agent-tok", Some(&self.sid), &body);
        let json_text = if text.trim_start().starts_with('{') {
            text.clone()
        } else {
            text.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .rfind(|d| d.starts_with('{'))
                .unwrap_or("")
                .to_string()
        };
        serde_json::from_str(&json_text).unwrap_or_else(|_| panic!("{tool}: no JSON in {text:?}"))
    }
}

#[test]
fn the_streamable_http_transport_carries_the_scope() {
    let _g = serial();
    let stub = Stub::start(FEATURES, plain_verbs());
    let mut l = Listening::start(&[
        ("RESTACT_MCP_HOST_URL", stub.url.as_str()),
        ("RESTACT_MCP_FOREIGN_ACTIONS", "allow"),
        (VAR, RAW_LIST),
    ]);
    let mut wrong = Vec::new();
    for (tool, args) in [
        ("call_action", json!({"route": "demo:act", "input": {}})),
        ("call_function", json!({"route": "demo:fn"})),
        ("put_object", json!({"path": "agent/notes/a", "value": {"k": 1}})),
        ("get_object", json!({"path": "agent/notes/a"})),
    ] {
        let mark = stub.mark();
        l.call(tool, args.clone());
        let calls = stub.calls_since(mark);
        if calls.is_empty() {
            wrong.push(format!("{tool} {args}: no host request"));
        }
        wrong.extend(
            calls
                .iter()
                .filter(|c| c.scope.as_deref() != Some(CANON_LIST))
                .map(|c| format!("{tool}: sent {:?}", c.scope)),
        );
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn one_scope_covers_every_host_of_a_multi_host_bridge() {
    let _g = serial();
    let (a, b) = (Stub::start(FEATURES, plain_verbs()), Stub::start(FEATURES, plain_verbs()));
    let hosts = format!("a={},b={}", a.url, b.url);
    let mut s = Session::start(&[
        ("RESTACT_MCP_HOSTS", hosts.as_str()),
        ("RESTACT_MCP_BEARER_A", "tok-a"),
        ("RESTACT_MCP_BEARER_B", "tok-b"),
        ("RESTACT_MCP_FOREIGN_ACTIONS", "allow"),
        (VAR, RAW_LIST),
    ]);
    s.call("put_object", json!({"host": "a", "path": "agent/notes/a", "value": {"k": 1}}));
    s.call("put_object", json!({"host": "b", "path": "agent/notes/a", "value": {"k": 1}}));
    for (name, stub) in [("a", &a), ("b", &b)] {
        let calls = stub.calls();
        assert_eq!(calls.len(), 1, "host {name}: {calls:?}");
        assert_eq!(calls[0].scope.as_deref(), Some(CANON_LIST), "host {name}");
    }
}

// ---------------------------------------------------------------- a host that cannot honour it

#[test]
fn a_host_without_the_feature_is_refused_and_receives_nothing_beyond_discovery() {
    let _g = serial();
    let without: Vec<&str> = FEATURES.iter().copied().filter(|f| *f != FEATURE).collect();
    for scope in [RAW_LIST, "none"] {
        let stub = Stub::start(&without, plain_verbs());
        let root = temp_root("nofeature");
        let root_s = root.to_string_lossy().to_string();
        let mut envs = env_with(&stub, ADMIN_ENV);
        envs.push(("RESTACT_MCP_FILE_ROOT", root_s.as_str()));
        envs.push((VAR, scope));
        let mut s = Session::start(&envs);
        let mut wrong = Vec::new();
        for (label, tool, args) in family_calls().into_iter().chain(blob_calls()) {
            let r = s.call(tool, args);
            let text = said(&r);
            if !refused(&r) || !text.contains(VAR) || !text.contains(FEATURE) {
                wrong.push(format!("{label} ({tool}) was not refused naming {VAR} and {FEATURE}: {text}"));
            }
        }
        assert!(wrong.is_empty(), "scope {scope:?}:\n{}", wrong.join("\n"));
        assert!(!stub.discoveries().is_empty(), "the refusal came from a discovery read, not a missing route");
        assert!(stub.calls().is_empty(), "nothing beyond discovery reached the host: {:?}", stub.calls());
    }
}

#[test]
fn without_the_variable_the_same_host_is_served_as_before() {
    let _g = serial();
    let without: Vec<&str> = FEATURES.iter().copied().filter(|f| *f != FEATURE).collect();
    let stub = Stub::start(&without, plain_verbs());
    let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow")]));
    let r = s.call("call_action", json!({"route": "demo:act", "input": {}}));
    assert!(!refused(&r), "{}", said(&r));
    let calls = stub.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].scope.is_none());
}

#[test]
fn in_multi_host_mode_only_the_host_without_the_feature_is_refused() {
    let _g = serial();
    let without: Vec<&str> = FEATURES.iter().copied().filter(|f| *f != FEATURE).collect();
    let (a, b) = (Stub::start(FEATURES, plain_verbs()), Stub::start(&without, plain_verbs()));
    let hosts = format!("a={},b={}", a.url, b.url);
    let mut s = Session::start(&[
        ("RESTACT_MCP_HOSTS", hosts.as_str()),
        ("RESTACT_MCP_BEARER_A", "tok-a"),
        ("RESTACT_MCP_BEARER_B", "tok-b"),
        ("RESTACT_MCP_FOREIGN_ACTIONS", "allow"),
        (VAR, ONE),
    ]);
    let ra = s.call("put_object", json!({"host": "a", "path": "agent/notes/a", "value": {"k": 1}}));
    assert!(!refused(&ra), "host a advertises the feature: {}", said(&ra));
    assert_eq!(a.calls().len(), 1);
    assert_eq!(a.calls()[0].scope.as_deref(), Some(ONE));
    let rb = s.call("put_object", json!({"host": "b", "path": "agent/notes/a", "value": {"k": 1}}));
    let text = said(&rb);
    assert!(refused(&rb) && text.contains(VAR) && text.contains(FEATURE), "{text}");
    let rb = s.call("call_action", json!({"host": "b", "route": "demo:act", "input": {}}));
    assert!(refused(&rb) && said(&rb).contains(VAR), "{}", said(&rb));
    assert!(b.calls().is_empty(), "host b received nothing beyond discovery: {:?}", b.calls());
    assert!(!b.discoveries().is_empty(), "host b was asked for discovery, so the refusal is a decision");
}

// ---------------------------------------------------------------- composition with RESTACT_MCP_FOREIGN_ACTIONS

/// What a call must do: go with this scope, or be refused before anything is sent.
#[derive(Debug, PartialEq, Clone)]
enum Outcome {
    Sent(Option<&'static str>),
    Refused,
}

fn tool_for(route: &str) -> &'static str {
    if route == "demo:fn" {
        "call_function"
    } else {
        "call_action"
    }
}

fn table_verbs() -> Value {
    json!([
        verb("demo:own", "action", true, false),
        verb("demo:foreign", "action", false, false),
        verb("demo:lent", "action", false, true),
        verb("demo:fn", "function", false, false),
    ])
}

/// The narrower of ADR-0190's scope and the configured one. A list is never narrower than none.
fn expected(mode: &str, route: &str, configured: &'static str) -> Outcome {
    match (route, mode) {
        ("demo:foreign", "refuse") | ("demo:lent", "refuse") | ("demo:lent", "read-only") => Outcome::Refused,
        ("demo:foreign", "read-only") => Outcome::Sent(Some("none")),
        _ => Outcome::Sent(Some(configured)),
    }
}

#[test]
fn the_narrower_of_foreign_actions_and_the_write_scope_wins() {
    let _g = serial();
    let mut wrong = Vec::new();
    for (raw, canon) in [(RAW_LIST, CANON_LIST), ("none", "none")] {
        for mode in ["refuse", "read-only", "allow"] {
            let stub = Stub::start(FEATURES, table_verbs());
            let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", mode), (VAR, raw)]));
            for route in ["demo:own", "demo:foreign", "demo:lent", "demo:fn"] {
                let mark = stub.mark();
                let r = s.call(tool_for(route), json!({"route": route, "input": {}}));
                let calls = stub.calls_since(mark);
                let got = match (refused(&r), calls.as_slice()) {
                    (true, []) => Outcome::Refused,
                    (false, [one]) => Outcome::Sent(match one.scope.as_deref() {
                        Some(v) if v == canon => Some(if canon == "none" { "none" } else { CANON_LIST }),
                        Some("none") => Some("none"),
                        Some(_) => Some("other"),
                        None => None,
                    }),
                    _ => Outcome::Sent(Some("unexpected shape")),
                };
                let want = expected(mode, route, if canon == "none" { "none" } else { CANON_LIST });
                if got != want {
                    wrong.push(format!(
                        "scope {raw:?} mode {mode} {route}: got {got:?}, want {want:?} ({calls:?}; {})",
                        said(&r)
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn without_the_variable_foreign_actions_answers_are_unchanged() {
    let _g = serial();
    for (mode, route, want) in [
        ("refuse", "demo:own", Outcome::Sent(None)),
        ("refuse", "demo:foreign", Outcome::Refused),
        ("read-only", "demo:own", Outcome::Sent(None)),
        ("read-only", "demo:foreign", Outcome::Sent(Some("none"))),
        ("read-only", "demo:lent", Outcome::Refused),
        ("read-only", "demo:fn", Outcome::Sent(None)),
        ("allow", "demo:foreign", Outcome::Sent(None)),
        ("allow", "demo:lent", Outcome::Sent(None)),
    ] {
        let stub = Stub::start(FEATURES, table_verbs());
        let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", mode)]));
        let r = s.call(tool_for(route), json!({"route": route, "input": {}}));
        let calls = stub.calls();
        let got = match (refused(&r), calls.as_slice()) {
            (true, []) => Outcome::Refused,
            (false, [one]) => Outcome::Sent(match one.scope.as_deref() {
                Some("none") => Some("none"),
                Some(_) => Some("other"),
                None => None,
            }),
            _ => Outcome::Sent(Some("unexpected shape")),
        };
        assert_eq!(got, want, "{mode} {route}: {calls:?} {}", said(&r));
    }
}

#[test]
fn a_data_write_never_goes_with_a_scope_wider_than_the_configured_one() {
    let _g = serial();
    // Under read-only the bridge bounds a data write to its own path. Under the variable that bound
    // must not admit a path the configured scope does not: the host refuses it only if it is sent.
    for mode in ["refuse", "read-only", "allow"] {
        let stub = Stub::start(FEATURES, plain_verbs());
        let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", mode), (VAR, ONE)]));
        let r = s.call("put_object", json!({"path": "agent/other/x", "value": {"k": 1}}));
        let calls = stub.calls();
        let sent: Vec<_> = calls.iter().map(|c| c.scope.clone()).collect();
        assert!(!calls.is_empty() || refused(&r), "{mode}: the write was neither sent nor refused");
        assert!(
            sent.iter().all(|s| s.as_deref() == Some(ONE)),
            "{mode}: a write outside the configured prefix must carry exactly the configured scope, got {sent:?}"
        );
        let mark = stub.mark();
        s.call("put_object", json!({"path": "agent/notes/x", "value": {"k": 1}}));
        let inside = stub.calls_since(mark);
        assert!(
            inside.iter().all(|c| matches!(c.scope.as_deref(), Some(v) if v == ONE || v == r#""agent/notes/x""#)),
            "{mode}: a write inside the prefix carries the configured scope or a narrower one: {inside:?}"
        );
    }
}

// ---------------------------------------------------------------- what outlives the request, and the host's own answers

#[test]
fn creates_and_deploys_are_refused_by_the_bridge_with_nothing_sent() {
    let _g = serial();
    // A schedule, a subscription or a deployed hook fires later as the caller, outside the scope, so the bridge refuses
    // the unsafe request itself, in every foreign-actions mode.
    for mode in ["refuse", "read-only", "allow"] {
        let stub = Stub::start(FEATURES, plain_verbs());
        let mut s = Session::start(&env_with(
            &stub,
            &[("RESTACT_MCP_FOREIGN_ACTIONS", mode), ("RESTACT_MCP_ALLOW_REGISTRATIONS", "1"), (VAR, ONE)],
        ));
        for (tool, args) in [
            ("create_schedule", json!({"target": "demo:act", "intervalSeconds": 60})),
            ("create_subscription", json!({"topic": "t", "target": "demo:act"})),
            ("delete_registration", json!({"id": "r1", "kind": "schedule"})),
            (
                "deploy_verb",
                json!({"object": "demo", "verb": "h", "kind": "action", "source": "function invoke(i){ return 1; }"}),
            ),
            ("delete_verb", json!({"object": "demo", "verb": "act"})),
            (
                "rollback_verb",
                json!({"object": "demo", "verb": "act", "sha256": "0000000000000000000000000000000000000000000000000000000000000000"}),
            ),
        ] {
            let r = s.call(tool, args);
            let text = said(&r);
            assert!(
                refused(&r) && text.contains(VAR) && text.to_lowercase().contains("cannot bound"),
                "{mode} {tool}: {text}"
            );
        }
        assert!(stub.calls().is_empty(), "{mode}: nothing beyond discovery was sent: {:?}", stub.calls());
        assert!(!stub.discoveries().is_empty() || mode == "allow", "{mode}: the refusal is the bridge's decision");
    }
}

#[test]
fn the_hosts_refusal_under_the_scope_reaches_the_client_unchanged() {
    let _g = serial();
    for detail in [
        "outside this request's write scope",
        "a scoped request does not enter a verb that runs with another owner's authority",
    ] {
        let stub = Stub::start_with(Cfg {
            features: FEATURES.iter().map(|s| (*s).to_string()).collect(),
            verbs: plain_verbs(),
            echo: Echo::Same,
            problems: vec![("/act/".into(), 403, detail.into())],
        });
        let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), (VAR, ONE)]));
        for (tool, args) in [
            ("call_action", json!({"route": "demo:act", "input": {}})),
            ("demo__act", json!({})),
            ("put_object", json!({"path": "agent/other/x", "value": {"k": 1}})),
        ] {
            let r = s.call(tool, args);
            let text = said(&r);
            assert!(refused(&r), "{tool}: {text}");
            assert_eq!(r["result"]["structuredContent"]["status"], json!(403), "{tool}: {r}");
            assert_eq!(r["result"]["structuredContent"]["restact_code"], json!("forbidden"), "{tool}: {r}");
            assert!(text.contains(detail), "{tool}: the host's wording is kept: {text}");
            assert!(
                !text.contains("ran with Restact-Write-Scope: none") && !text.contains("RESTACT_MCP_FOREIGN_ACTIONS"),
                "{tool}: the note about a foreign action's none scope is wrong for a configured scope: {text}"
            );
        }
    }
}

// ---------------------------------------------------------------- the echo

fn echo_run(echo: Echo, mode: &str, scope: Option<&str>) -> (String, bool) {
    let stub = Stub::start_with(Cfg {
        features: FEATURES.iter().map(|s| (*s).to_string()).collect(),
        verbs: table_verbs(),
        echo,
        problems: vec![],
    });
    let mut envs = env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", mode)]);
    if let Some(s) = scope {
        envs.push((VAR, s));
    }
    let mut s = Session::start(&envs);
    let r = s.call("call_action", json!({"route": "demo:foreign", "input": {}}));
    assert!(!stub.calls().is_empty(), "the call reached the host");
    (said(&r), refused(&r))
}

#[test]
fn an_answer_that_does_not_echo_the_configured_scope_carries_the_bridges_warning() {
    let _g = serial();
    for (what, echo) in [
        ("no echo", Echo::Missing),
        ("another scope", Echo::Fixed(r#""agent/other""#.to_string())),
        ("none", Echo::Fixed("none".to_string())),
    ] {
        let (text, _) = echo_run(echo, "allow", Some(RAW_LIST));
        assert!(text.contains("Warning") && text.contains("does not confirm the write scope"), "{what}: {text}");
    }
    let (text, _) = echo_run(Echo::Missing, "allow", Some("none"));
    assert!(text.contains("does not confirm the write scope"), "a configured none the host did not echo: {text}");
    let (text, _) = echo_run(Echo::Fixed(r#""agent/other""#.to_string()), "read-only", Some("none"));
    assert!(text.contains("does not confirm the write scope"), "an echo that is not none for a none: {text}");
}

#[test]
fn a_matching_echo_carries_no_warning() {
    let _g = serial();
    for (mode, scope) in [("allow", Some(RAW_LIST)), ("allow", Some("none")), ("read-only", Some(RAW_LIST))] {
        let (text, bad) = echo_run(Echo::Same, mode, scope);
        assert!(!bad, "{mode} {scope:?}: {text}");
        assert!(!text.contains("does not confirm"), "{mode} {scope:?}: {text}");
    }
    // Controls without the variable: the foreign action's own warning stays, and a call that sent no scope has none.
    let (text, _) = echo_run(Echo::Missing, "read-only", None);
    assert!(text.contains("does not confirm the write scope"), "control: {text}");
    let (control, _) = echo_run(Echo::Missing, "allow", None);
    assert!(!control.contains("does not confirm"), "no scope was sent, so nothing to confirm: {control}");
}

// ---------------------------------------------------------------- refusing to start

fn start_outcome(value: Option<&str>) -> (Option<i32>, String, String) {
    let stub = Stub::start(FEATURES, plain_verbs());
    let mut envs = vec![("RESTACT_MCP_HOST_URL", stub.url.as_str())];
    if let Some(v) = value {
        envs.push((VAR, v));
    }
    let out = bridge_command(&envs).stdin(Stdio::null()).output().expect("run restact mcp");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn a_bad_scope_refuses_to_start_naming_the_variable() {
    let _g = serial();
    let seventeen = (0..17).map(|i| format!("\"p{i}\"")).collect::<Vec<_>>().join(", ");
    let bad = [
        "",
        "   ",
        "agent/notes",
        r#""agent/notes"#,
        r#""a", "#,
        r#"none, "a""#,
        r#""a", none"#,
        "None",
        "NONE",
        "none;x=1",
        r#""a";x=1"#,
        r#"("a" "b")"#,
        r#""a" "b""#,
        r#""""#,
        r#""a/""#,
        r#""/a""#,
        r#""a//b""#,
        r#""a/../b""#,
        r#""a/@b""#,
        r#""demo:act""#,
        r#""a/*""#,
        r#""a/{id}""#,
        seventeen.as_str(),
    ];
    let mut wrong = Vec::new();
    for v in bad {
        let (code, stdout, stderr) = start_outcome(Some(v));
        if code != Some(2) || !stderr.contains(VAR) || !stdout.is_empty() {
            wrong.push(format!("{v:?}: exit {code:?}, stdout {stdout:?}, stderr {stderr:?}"));
        }
    }
    assert!(wrong.is_empty(), "each must exit 2 naming {VAR} with nothing on stdout:\n{}", wrong.join("\n"));
}

#[test]
fn a_good_scope_starts() {
    let _g = serial();
    let sixteen = (0..16).map(|i| format!("\"p{i}\"")).collect::<Vec<_>>().join(", ");
    for v in [None, Some("none"), Some(" none "), Some(ONE), Some(RAW_LIST), Some(sixteen.as_str())] {
        let (code, _, stderr) = start_outcome(v);
        // A closed stdin ends a started bridge with exit 1 after it says it is serving; a refused start never says it.
        assert!(
            stderr.contains("serving MCP over stdio") && !stderr.contains(VAR),
            "{v:?}: the bridge starts (exit {code:?}): {stderr}"
        );
    }
}

// ---------------------------------------------------------------- resource reads

fn read_resource(s: &mut Session, uri: &str) -> Value {
    s.rpc("resources/read", json!({"uri": uri}))
}

#[test]
fn a_resource_read_carries_the_scope_by_the_shape_of_its_route() {
    let _g = serial();
    let stub = Stub::start(&[FEATURES, &["object-listing"]].concat(), plain_verbs());
    let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), (VAR, RAW_LIST)]));
    let mut wrong = Vec::new();
    // (uri path, whether the host takes the field on that route)
    for (path, takes) in [
        ("agent/notes/a", true),
        ("agent/notes/a?meta=provenance", true),
        ("demo:fn", true),
        ("demo:act/code", false),
        ("demo:act/policy", false),
    ] {
        let mark = stub.mark();
        let r = read_resource(&mut s, &format!("{}/act/{path}", stub.url));
        let calls = stub.calls_since(mark);
        if calls.len() != 1 || r.get("error").is_some() {
            wrong.push(format!("{path}: want one served request, got {calls:?} / {r}"));
            continue;
        }
        let want = takes.then_some(CANON_LIST);
        if calls[0].scope.as_deref() != want {
            wrong.push(format!("{path}: sent {:?}, want {want:?}", calls[0].scope));
        }
    }
    let mark = stub.mark();
    let _ = s.rpc("resources/list", json!({}));
    let calls = stub.calls_since(mark);
    if calls.is_empty() || calls.iter().any(|c| c.scope.is_some()) {
        wrong.push(format!("resources/list must be a plain read: {calls:?}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_resource_read_on_a_host_without_the_feature_is_refused_and_sends_nothing() {
    let _g = serial();
    let without: Vec<&str> = FEATURES.iter().copied().filter(|f| *f != FEATURE).collect();
    let stub = Stub::start(&without, plain_verbs());
    let mut s = Session::start(&env_with(&stub, &[(VAR, ONE)]));
    for path in ["agent/notes/a", "demo:fn", "demo:act/code"] {
        let r = read_resource(&mut s, &format!("{}/act/{path}", stub.url));
        let text = r.to_string();
        assert!(r.get("error").is_some() && text.contains(VAR) && text.contains(FEATURE), "{path}: {text}");
    }
    assert!(stub.calls().is_empty(), "nothing beyond discovery: {:?}", stub.calls());
}

// ---------------------------------------------------------------- the echo on data tools

const WARNING: &str = "does not confirm the write scope";

fn echo_stub(echo: Echo) -> Stub {
    Stub::start_with(Cfg {
        features: FEATURES.iter().map(|s| (*s).to_string()).collect(),
        verbs: plain_verbs(),
        echo,
        problems: vec![],
    })
}

#[test]
fn a_data_result_whose_echo_does_not_confirm_the_scope_carries_the_warning() {
    let _g = serial();
    let data = [
        ("put_object", json!({"path": "agent/notes/a", "value": {"k": 1}})),
        ("delete_object", json!({"path": "agent/notes/a"})),
        ("get_object", json!({"path": "agent/notes/a"})),
        ("get_provenance", json!({"path": "agent/notes/a"})),
        ("get_access", json!({"path": "agent/notes/a"})),
        ("get_policy", json!({"path": "agent/notes/a"})),
    ];
    for (what, echo, warned) in [
        ("missing", Echo::Missing, true),
        ("another scope", Echo::Fixed(r#""agent/other""#.to_string()), true),
        ("a different case", Echo::Fixed(r#""Agent/notes", "agent/logs""#.to_string()), true),
        ("matching", Echo::Same, false),
    ] {
        let stub = echo_stub(echo);
        let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), (VAR, RAW_LIST)]));
        for (tool, args) in data.clone() {
            let text = said(&s.call(tool, args));
            assert_eq!(text.contains(WARNING), warned, "{what} {tool}: {text}");
        }
    }
}

#[test]
fn a_blob_result_and_a_resource_read_carry_the_echo_warning_too() {
    let _g = serial();
    let root = temp_root("echo");
    let root_s = root.to_string_lossy().to_string();
    let stub = echo_stub(Echo::Missing);
    let mut envs =
        env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), ("RESTACT_MCP_FILE_ROOT", root_s.as_str())]);
    envs.push((VAR, ONE));
    let mut s = Session::start(&envs);
    for (tool, args) in [
        ("put_blob", json!({"path": "agent/notes/b", "file": "up.bin", "content_type": "application/octet-stream"})),
        ("get_blob", json!({"path": "agent/notes/b", "file": "down.bin"})),
    ] {
        let text = said(&s.call(tool, args));
        assert!(text.contains(WARNING), "{tool}: {text}");
    }
    let r = read_resource(&mut s, &format!("{}/act/agent/notes/a", stub.url));
    assert!(r.to_string().contains(WARNING), "{r}");
}

#[test]
fn an_own_path_scope_on_a_data_write_is_confirmed_by_its_own_echo() {
    let _g = serial();
    let stub = echo_stub(Echo::Same);
    let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "read-only"), (VAR, ONE)]));
    let text = said(&s.call("put_object", json!({"path": "agent/notes/x", "value": {"k": 1}})));
    assert!(!text.contains(WARNING), "{text}");
}

/// Every resource uri below reaches the host as an object or invocation route after the URL layer folds it, or
/// is refused before anything is sent: none may go out without the scope.
#[test]
fn an_adversarial_resource_uri_is_refused_or_sent_with_the_scope() {
    let _g = serial();
    let stub = Stub::start(FEATURES, plain_verbs());
    let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), (VAR, RAW_LIST)]));
    let mut wrong = Vec::new();
    for path in [
        "a:b/../c:d",
        "a:b/%2e%2e/c",
        "a:b/%2E%2E/c:d",
        "a:b/..\\c:d",
        "a:b/./c:d",
        "a/b:c/.. ",
        "a%2Fb:c/%2e%2e/d:e",
        "a:b:c",
        "a%3Ab/c",
        "demo:fn/",
        "demo:act/code/extra",
        "demo:act//code",
        "a/:fn",
        "agent/notes/a?x=:/y",
        "agent/notes/a#frag",
        "demo:fn?x=a/b",
        "demo:fn#a/b",
        "agent/notes/a%09b",
    ] {
        let mark = stub.mark();
        let r = read_resource(&mut s, &format!("{}/act/{path}", stub.url));
        let calls = stub.calls_since(mark);
        let refused = r.get("error").is_some();
        let ok = if refused {
            calls.is_empty()
        } else {
            !calls.is_empty() && calls.iter().all(|c| c.scope.as_deref() == Some(CANON_LIST))
        };
        if !ok {
            wrong.push(format!("{path}: refused {refused}, sent {calls:?}"));
        }
    }
    // The hazards are refused up front, with or without the variable, with nothing sent.
    let plain = Stub::start(FEATURES, plain_verbs());
    let mut p = Session::start(&env_with(&plain, &[]));
    for path in ["a:b/../c:d", "a:b/%2e%2e/c", "a:b/..\\c:d", "a:b/%2E%2E/c:d"] {
        let r = read_resource(&mut p, &format!("{}/act/{path}", plain.url));
        if r.get("error").is_none() || !plain.calls().is_empty() {
            wrong.push(format!("{path}: without the variable it must be refused too: {r} {:?}", plain.calls()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn resources_list_on_a_host_without_the_feature_is_refused_and_sends_nothing() {
    let _g = serial();
    let without: Vec<&str> = FEATURES.iter().copied().filter(|f| *f != FEATURE).collect();
    let stub = Stub::start(&[&without[..], &["object-listing"]].concat(), plain_verbs());
    let mut s = Session::start(&env_with(&stub, &[(VAR, ONE)]));
    let r = s.rpc("resources/list", json!({}));
    let text = r.to_string();
    assert!(r.get("error").is_some() && text.contains(VAR) && text.contains(FEATURE), "{text}");
    assert!(stub.calls().is_empty(), "{:?}", stub.calls());
}

#[test]
fn a_host_refusal_carries_no_echo_warning() {
    let _g = serial();
    let stub = Stub::start_with(Cfg {
        features: FEATURES.iter().map(|s| (*s).to_string()).collect(),
        verbs: plain_verbs(),
        echo: Echo::Missing,
        problems: vec![("/act/".into(), 403, "outside this request's write scope".into())],
    });
    let mut s = Session::start(&env_with(&stub, &[("RESTACT_MCP_FOREIGN_ACTIONS", "allow"), (VAR, ONE)]));
    for (tool, args) in [
        ("put_object", json!({"path": "agent/other/x", "value": {"k": 1}})),
        ("get_object", json!({"path": "agent/other/x"})),
        ("get_provenance", json!({"path": "agent/other/x"})),
    ] {
        let r = s.call(tool, args);
        let text = said(&r);
        assert!(refused(&r) && !text.contains(WARNING), "{tool}: {text}");
    }
}

#[test]
fn in_multi_host_mode_resources_list_leaves_out_a_host_without_the_feature() {
    let _g = serial();
    let without: Vec<&str> = FEATURES.iter().copied().filter(|f| *f != FEATURE).collect();
    fn with_listing<'a>(f: &[&'a str]) -> Vec<&'a str> {
        let mut v = f.to_vec();
        v.push("object-listing");
        v
    }
    let (a, b) =
        (Stub::start(&with_listing(FEATURES), plain_verbs()), Stub::start(&with_listing(&without), plain_verbs()));
    let hosts = format!("a={},b={}", a.url, b.url);
    let mut s = Session::start(&[
        ("RESTACT_MCP_HOSTS", hosts.as_str()),
        ("RESTACT_MCP_BEARER_A", "tok-a"),
        ("RESTACT_MCP_BEARER_B", "tok-b"),
        ("RESTACT_MCP_FOREIGN_ACTIONS", "allow"),
        (VAR, ONE),
    ]);
    let text = s.rpc("resources/list", json!({})).to_string();
    assert!(text.contains(&format!("{}/act/listed/obj", a.url)), "{text}");
    assert!(!text.contains(&b.url), "host b is left out: {text}");
    assert!(b.calls().is_empty(), "host b received nothing beyond discovery: {:?}", b.calls());
    assert_eq!(a.calls().len(), 1);
    assert!(a.calls()[0].scope.is_none(), "the list is a plain read");
}
