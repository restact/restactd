//! An embedder's own secret lookup at process level (ADR-0087, "A lookup an embedder supplies"): a host with no
//! secrets of its own serves connectors and verified webhooks through it, asks it at every use, and lets neither a value nor an
//! error text out; two sources of secrets stop the boot.
//!
//! The target has its own `main` (`harness = false`), see `support/native_driver.rs`.
//!
//! Run with `cargo test -p restactd --test secret_lookup_2776`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream, ToSocketAddrs as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use restactd::{
    HostBuilder, MediatedRequest, Principal, RouteContext, RouteError, RouteResponse, SecretLookup, SecretRefusal,
    SecretRequest, SecretUse, SecretValue,
};
use serde_json::{json, Value};

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/kill_on_drop.rs"]
mod kill_on_drop;
#[path = "support/native_driver.rs"]
mod native_driver;
#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;

use kill_on_drop::{KillOnDrop, SpawnOwned};

const CHILD: &str = "SECRET_LOOKUP_CHILD";
/// How many lookups the host child registers. Not on the worker's environment allowlist, and a worker never asks.
const LOOKUPS: &str = "SECRET_LOOKUP_COUNT";

const JWT_SECRET: &str = "secret-lookup-suite-secret-padding-to-32-bytes";
/// Planted: neither may leave the server process, but for the header the origin and the sender see.
const CREDENTIAL: &str = "planted-credential-4c1f9a7e2b6d";
const WEBHOOK_KEY: &str = "planted-webhook-key-8e3d5b0a91c7";
const ERROR_TEXT: &str = "planted-error-text-quoting-the-key-57aa";

const CONNECTOR: &str = "ws/1/connectors/api";
const CREDENTIAL_NAME: &str = "vault/stripe";
const KEY_NAME: &str = "vault/github";
const OTHER_KEY_NAME: &str = "vault/github-next";
const ROUTE: &str = "hooks/acme:recv";
const SLOW_ROUTE: &str = "hooks/slow:recv";
const NOBODYS_NAME: &str = "vault/nobodys";
/// A connector that names two secrets, the second one that nobody may use.
const PAIR: &str = "ws/1/connectors/pair";

type Cell = (&'static str, fn());
const CELLS: &[Cell] = &[
    ("a_lookup_serves_a_host_without_secrets_of_its_own", || serves(false)),
    ("a_lookup_serves_an_isolating_host", || serves(true)),
    ("a_lookup_can_be_tested_without_a_server", tested_alone),
    ("two_lookups_refuse_boot", || refuses_boot("2", &[])),
    ("a_lookup_beside_the_servers_own_secrets_refuses_boot", || {
        refuses_boot(
            "1",
            &[("RESTACT_SECRETS_URL", "file:/nonexistent/secrets.json"), ("RESTACT_SECRETS_MOUNT", "s/{n}")],
        );
    }),
    ("an_allowlist_without_any_lookup_refuses_boot", || {
        refuses_boot("0", &[("RESTACT_EGRESS_ALLOW", "a.example:443"), ("RESTACT_EGRESS_CONNECTOR_PREFIX", "c")]);
    }),
];

fn main() -> std::process::ExitCode {
    let names: Vec<&'static str> = CELLS.iter().map(|c| c.0).collect();
    native_driver::drive("secret_lookup_2776", CHILD, &names, builder, &|name| {
        CELLS.iter().find(|c| c.0 == name).unwrap().1();
    })
}

// ---- the embedder ------------------------------------------------------------------------------------

/// What the lookup does when asked, set over HTTP, and everything it was asked.
#[derive(Default)]
struct Vault {
    mode: Mutex<String>,
    asked: Mutex<Vec<Value>>,
}

struct Lookup(Arc<Vault>);

impl SecretLookup for Lookup {
    fn lookup(&self, request: &SecretRequest<'_>) -> Result<SecretValue, SecretRefusal> {
        let usage = match request.usage {
            SecretUse::Connector { path, .. } => json!({"connector": path}),
            SecretUse::Webhook { route, owner, .. } => json!({"route": route, "owner": owner}),
            _ => Value::Null,
        };
        let who = request.principal;
        self.0.asked.lock().unwrap().push(json!({
            "name": request.name,
            "subject": who.subject,
            "roles": who.roles,
            "usage": usage,
        }));
        // Out of the lock first: one arm panics.
        let mode = self.0.mode.lock().unwrap().clone();
        match mode.as_str() {
            "denied" => return Err(SecretRefusal::Denied),
            "not-bound" => return Err(SecretRefusal::NotBound),
            "no-value" => return Err(SecretRefusal::NoValue),
            "empty" => return Ok(String::new().into()),
            "failed" => Err(std::io::Error::other(ERROR_TEXT))?,
            "panics" => panic!("the lookup panicked"),
            "waits" if request.name == KEY_NAME => {
                let end = Instant::now() + Duration::from_secs(60);
                while *self.0.mode.lock().unwrap() == "waits" && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            _ => {}
        }
        // Both decisions: who may use it, and for what.
        let alice = who.subject.as_deref() == Some("alice");
        match (request.name, request.usage) {
            (CREDENTIAL_NAME, SecretUse::Connector { path: CONNECTOR | PAIR, .. }) if alice => {
                Ok(CREDENTIAL.to_string().into())
            }
            (KEY_NAME | OTHER_KEY_NAME, SecretUse::Webhook { route: ROUTE | SLOW_ROUTE, owner: "alice", .. })
                if alice =>
            {
                Ok(WEBHOOK_KEY.to_string().into())
            }
            (CREDENTIAL_NAME | KEY_NAME, _) if alice => Err(SecretRefusal::NotBound),
            _ => Err(SecretRefusal::Denied),
        }
    }
}

fn builder() -> HostBuilder {
    let vault = Arc::new(Vault::default());
    let mut b = HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd"));
    let lookups = std::env::var(LOOKUPS).ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    for _ in 0..lookups {
        b = b.secret_lookup(Lookup(vault.clone()));
    }
    let v = vault.clone();
    b = b.register_route(
        "POST",
        "/mode",
        Arc::new(move |rc: RouteContext| {
            *v.mode.lock().unwrap() = String::from_utf8_lossy(&rc.body).into_owned();
            Ok(RouteResponse::json(b"{}".to_vec()))
        }),
    );
    // What was asked since the last look.
    b = b.register_route(
        "GET",
        "/asked",
        Arc::new(move |_: RouteContext| {
            let asked = std::mem::take(&mut *vault.asked.lock().unwrap());
            Ok(RouteResponse::json(serde_json::to_vec(&asked).unwrap()))
        }),
    );
    b.register_route(
        "POST",
        "/call",
        Arc::new(|rc: RouteContext| {
            let connector = String::from_utf8_lossy(&rc.body).into_owned();
            let answer = match rc.mediated_call(MediatedRequest::new(connector, "GET", "/things")) {
                None => return Err(RouteError::new(404, "no egress here")),
                Some(Ok(r)) => json!({"status": r.status, "body": String::from_utf8_lossy(&r.body)}),
                Some(Err(e)) => json!({"code": e.code, "detail": e.detail}),
            };
            Ok(RouteResponse::json(serde_json::to_vec(&answer).unwrap()))
        }),
    )
}

// ---- the host child and its client ---------------------------------------------------------------------

struct Host {
    child: KillOnDrop,
    port: u16,
    printed: [Arc<Mutex<Vec<u8>>>; 2],
    /// Every byte that came back over the wire.
    answers: Mutex<Vec<u8>>,
}

struct Resp {
    status: u16,
    head: String,
    text: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    fn code(&self) -> String {
        self.json()["restact_code"].as_str().unwrap_or_default().to_string()
    }
}

fn command(dir: &Path, bind: &str, lookups: &str, isolated: bool, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()))
        .env(CHILD, "1")
        .env(LOOKUPS, lookups)
        .env("RESTACT_BIND", bind)
        .env("RESTACT_DATA_DIR", dir.join("data"))
        .env("RESTACT_JWT_SECRET", JWT_SECRET)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if isolated {
        cmd.env("RESTACT_ISOLATION", "process").env("RESTACT_WORKER_CONFINEMENT", "best-effort");
    }
    // What names the compile cache this host shares with the other suites'.
    for key in ["RESTACT_COMPILE_CACHE_DIR", "XDG_CACHE_HOME", "HOME"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.envs(env.iter().copied());
    cmd
}

fn bearer(sub: &str) -> String {
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let exp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3_600;
    let claims = json!({"sub": sub, "exp": exp, "roles": ["ops"]});
    let signed = format!("{}.{}", b64(br#"{"alg":"HS256","typ":"JWT"}"#), b64(claims.to_string().as_bytes()));
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, JWT_SECRET.as_bytes());
    format!("Bearer {signed}.{}", b64(ring::hmac::sign(&key, signed.as_bytes()).as_ref()))
}

impl Host {
    fn start(dir: &Path, isolated: bool, env: &[(&str, &str)]) -> Host {
        let mut cmd = command(dir, "127.0.0.1:0", "1", isolated, env);
        let runner = cmd.get_envs().find(|(k, _)| *k == "RESTACT_JS_RUNNER_WASM").and_then(|(_, v)| v);
        let runners: Vec<_> = runner.map(|p| ("javascript", p.into())).into_iter().collect();
        let warm = shared_compile_cache::first_compile_lock(&cmd, &runners);
        let mut child = cmd.spawn_owned().expect("spawn the host");
        let (out, _t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
        let (err, _t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
        let port = bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
        warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));
        Host { child, port, printed: [out, err], answers: Mutex::default() }
    }

    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(90))).unwrap();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        self.answers.lock().unwrap().extend_from_slice(&raw);
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, text) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        Resp { status, head: head.to_ascii_lowercase(), text: text.to_string() }
    }

    fn as_user(&self, sub: &str, method: &str, path: &str, content_type: &str, body: &str) -> Resp {
        let auth = bearer(sub);
        self.send(method, path, &[("Authorization", &auth), ("Content-Type", content_type)], body.as_bytes())
    }

    fn put(&self, sub: &str, path: &str, body: &Value) {
        let r = self.as_user(sub, "PUT", &format!("/act/{path}"), "application/json", &body.to_string());
        assert!(matches!(r.status, 200..=204), "put {path}: {} {}", r.status, r.text);
    }

    fn mode(&self, mode: &str) {
        assert_eq!(self.send("POST", "/mode", &[], mode.as_bytes()).status, 200);
    }

    fn asked(&self) -> Vec<Value> {
        self.send("GET", "/asked", &[], b"").json().as_array().cloned().expect("a list")
    }

    /// A mediated call: `Ok(the origin's body)` or the refusal's `Err((code, detail))`.
    fn call(&self, sub: &str, connector: &str) -> Result<String, (String, String)> {
        let r = self.as_user(sub, "POST", "/call", "text/plain", connector);
        assert_eq!(r.status, 200, "{}", r.text);
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let answer = r.json();
        match answer.get("code") {
            Some(code) => Err((text(code), text(&answer["detail"]))),
            None => Ok(text(&answer["body"])),
        }
    }

    /// Until the lookup was asked, and what for.
    fn until_asked(&self) -> Vec<Value> {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let asked = self.asked();
            if !asked.is_empty() {
                return asked;
            }
            assert!(Instant::now() < end, "the lookup was never asked");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn deploy_receiver(&self, sub: &str, route: &str, name: &str) -> Resp {
        self.deploy(sub, route, &format!("&verify=github&verify_secret={name}"))
    }

    fn deploy(&self, sub: &str, route: &str, verify: &str) -> Resp {
        let query = format!(
            "verb={route}&kind=action&exec=public&http=true&request_headers=x-github-event{verify}\
&runs_as=owner&event=deny&llm=deny&lang=text/javascript"
        );
        let source = r#"function handle(i){ obj.set("ran", String(Number(obj.get("ran") || "0") + 1)); return {status: 200, body: "ran"}; }"#;
        self.as_user(sub, "POST", &format!("/act/modules?{query}"), "text/javascript", source)
    }

    /// A delivery whose content is its own, so none is a replay.
    fn deliver(&self, content: &str, key: &str) -> Resp {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key.as_bytes());
        let mac = ring::hmac::sign(&key, content.as_bytes());
        let signature: String = mac.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        self.send(
            "POST",
            &format!("/act/{ROUTE}"),
            &[
                ("Content-Type", "application/json"),
                ("X-GitHub-Event", "push"),
                ("X-Hub-Signature-256", &format!("sha256={signature}")),
            ],
            content.as_bytes(),
        )
    }

    fn log(&self) -> String {
        self.printed.iter().map(|b| String::from_utf8_lossy(&b.lock().unwrap()).into_owned()).collect()
    }
}

/// An origin that answers with the `x-api-key` it was sent, and keeps what it saw.
fn origin() -> (u16, Arc<Mutex<Vec<String>>>) {
    // The host pins the first address its resolver offers, `::1` on many machines.
    let first = ("localhost", 0).to_socket_addrs().expect("resolve localhost").next().expect("an address");
    let listener = TcpListener::bind(first).expect("bind the origin");
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let keep = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            s.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && matches!(s.read(&mut byte), Ok(1)) {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let key = head.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("x-api-key").then(|| v.trim().to_string())
            });
            let key = key.unwrap_or_default();
            keep.lock().unwrap().push(key.clone());
            let body = format!("you sent [{key}]");
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, seen)
}

/// The JS runner, or `None` after printing why the webhook half skips.
fn js_runner() -> Option<String> {
    let path = std::env::var("RESTACT_JS_RUNNER_WASM").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm").into()
    });
    if Path::new(&path).exists() {
        return Some(path);
    }
    assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "the JS runner is not built");
    eprintln!("SKIP: the JS runner is not built (scripts/build-js-runner.sh)");
    None
}

// ---- the cells -------------------------------------------------------------------------------------------

fn serves(isolated: bool) {
    let dir = private_tempdir::private_tempdir();
    let (origin_port, seen) = origin();
    let runner = js_runner();
    let allow = format!("localhost:{origin_port}");
    let mut env = vec![
        ("RESTACT_EGRESS_ALLOW", allow.as_str()),
        ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1"),
        ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/{ws}/connectors"),
    ];
    env.extend(runner.as_deref().map(|r| ("RESTACT_JS_RUNNER_WASM", r)));
    let mut host = Host::start(dir.path(), isolated, &env);

    // What needs a lookup is offered, and the management of secrets, which this host has none of, is not.
    let doc = host.send("GET", "/.well-known/restact", &[], b"").json();
    let features: Vec<&str> = doc["service"]["features"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for wanted in ["mediated-egress", "webhook-verification"] {
        assert!(features.contains(&wanted), "{wanted} is not offered: {features:?}");
    }
    assert!(!features.contains(&"secrets-management"), "{features:?}");

    connector_calls(&host, origin_port, &seen);
    if runner.is_some() {
        webhook(&host);
        a_waiting_lookup_holds_no_lock(&host);
    }
    let _ = host.child.kill();
    let _ = host.child.wait();
    leaves_nothing(&host, dir.path());
}

fn connector_calls(host: &Host, origin_port: u16, seen: &Mutex<Vec<String>>) {
    let connector = |name: &str| {
        json!({
            "$policy": {"read": ["owner", "sub:bob"], "write": ["owner"], "delete": ["owner"]},
            "destination": json!({"host": "localhost", "port": origin_port.to_string(), "tls": "required"}).to_string(),
            "secretRefs": json!([name]).to_string(),
            "splice": json!({"headers": {"x-api-key": format!("${{secret:{name}}}")}}).to_string(),
        })
    };
    host.put("alice", CONNECTOR, &connector(CREDENTIAL_NAME));
    host.put("alice", "ws/1/connectors/other", &connector(CREDENTIAL_NAME));

    // The origin gets the value, and its echo comes back without it.
    let body = host.call("alice", CONNECTOR).expect("the call goes out");
    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), [CREDENTIAL]);
    assert!(body.starts_with("you sent [") && !body.contains(CREDENTIAL), "{body}");
    let asked = host.asked();
    assert_eq!(
        asked,
        [json!({"name": CREDENTIAL_NAME, "subject": "alice", "roles": ["ops"], "usage": {"connector": CONNECTOR}})]
    );

    // Asked again at the next call: nothing of the first is kept.
    host.call("alice", CONNECTOR).expect("the second call goes out");
    assert_eq!(host.asked().len(), 1);
    seen.lock().unwrap().clear();

    // The lookup's own decisions, then each way it can give no value.
    let refused = |sub: &str, connector: &str| host.call(sub, connector).expect_err("must be refused").0;
    assert_eq!(refused("bob", CONNECTOR), "secret-denied");
    assert_eq!(refused("alice", "ws/1/connectors/other"), "secret-not-bound");
    for (mode, code) in [
        ("denied", "secret-denied"),
        ("not-bound", "secret-not-bound"),
        ("no-value", "secret-unresolvable"),
        ("empty", "secret-unresolvable"),
        ("failed", "secret-unresolvable"),
        ("panics", "secret-unresolvable"),
    ] {
        host.mode(mode);
        assert_eq!(refused("alice", CONNECTOR), code, "{mode}");
    }
    assert!(seen.lock().unwrap().is_empty(), "a refused call sends nothing");
    host.mode("");
    host.call("alice", CONNECTOR).expect("and it recovers at once");
    host.asked();
    seen.lock().unwrap().clear();

    // One refusal among several secrets stops the call, whatever the others gave.
    let mut pair = connector(CREDENTIAL_NAME);
    pair["secretRefs"] = json!([CREDENTIAL_NAME, NOBODYS_NAME]).to_string().into();
    let slot = |name: &str| format!("${{secret:{name}}}");
    let headers = json!({"x-api-key": slot(CREDENTIAL_NAME), "x-second": slot(NOBODYS_NAME)});
    pair["splice"] = json!({ "headers": headers }).to_string().into();
    host.put("alice", PAIR, &pair);
    assert_eq!(refused("alice", PAIR), "secret-denied");
    let asked: Vec<Value> = host.asked().iter().map(|a| a["name"].clone()).collect();
    assert_eq!(asked, [CREDENTIAL_NAME, NOBODYS_NAME]);
    assert!(seen.lock().unwrap().is_empty(), "the first secret's value went nowhere");
}

/// A deployment whose lookup waits holds up no write, not even one to the object its verb hangs from; and an answer to a
/// question that has changed meanwhile deploys nothing.
fn a_waiting_lookup_holds_no_lock(host: &Host) {
    host.put("alice", "hooks/slow", &json!({}));
    host.asked();
    host.mode("waits");
    std::thread::scope(|s| {
        let waiting = s.spawn(|| host.deploy_receiver("alice", SLOW_ROUTE, KEY_NAME));
        host.until_asked();
        for path in ["hooks/slow", "hooks/other"] {
            host.put("alice", path, &json!({"written": "1"}));
        }
        assert!(!waiting.is_finished(), "the deployment still waits for its lookup");
        host.mode("");
        let r = waiting.join().unwrap();
        assert_eq!(r.status, 201, "{}", r.text);
    });

    host.asked();
    host.mode("waits");
    std::thread::scope(|s| {
        // It keeps the declaration it finds, whose secret another deployment replaces while it waits.
        let waiting = s.spawn(|| host.deploy("alice", SLOW_ROUTE, ""));
        assert_eq!(host.until_asked()[0]["name"], KEY_NAME);
        let r = host.deploy_receiver("alice", SLOW_ROUTE, OTHER_KEY_NAME);
        assert!(matches!(r.status, 200 | 201), "{} {}", r.status, r.text);
        host.mode("");
        let r = waiting.join().unwrap();
        assert_eq!((r.status, r.code().as_str()), (503, "unavailable"), "{}", r.text);
        assert!(r.head.contains("retry-after: 1"), "{}", r.head);
    });
    host.asked();
    let r = host.deploy("alice", SLOW_ROUTE, "");
    assert!(matches!(r.status, 200 | 201), "the repeat: {} {}", r.status, r.text);
    assert_eq!(host.asked()[0]["name"], OTHER_KEY_NAME, "the later deployment's secret stayed");
}

fn tested_alone() {
    let lookup = Lookup(Arc::default());
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    let ask = |usage| lookup.lookup(&SecretRequest::new(KEY_NAME, &alice, usage)).map(|_| ());
    assert_eq!(ask(SecretUse::webhook(ROUTE, "alice")), Ok(()));
    assert_eq!(ask(SecretUse::webhook(ROUTE, "bob")), Err(SecretRefusal::NotBound));
    assert_eq!(ask(SecretUse::connector(CONNECTOR)), Err(SecretRefusal::NotBound));
}

fn webhook(host: &Host) {
    host.put("alice", "hooks/acme", &json!({}));
    let stored = || host.as_user("alice", "GET", &format!("/act/{ROUTE}/code"), "application/json", "").status;

    // A refused or undecided lookup deploys nothing.
    for (mode, status, code) in [
        ("denied", 403, "secret-denied"),
        ("not-bound", 403, "secret-not-bound"),
        ("failed", 503, "unavailable"),
        ("panics", 503, "unavailable"),
    ] {
        host.mode(mode);
        let r = host.deploy_receiver("alice", ROUTE, KEY_NAME);
        assert_eq!((r.status, r.code().as_str()), (status, code), "{mode}: {}", r.text);
        assert_eq!(r.head.contains("retry-after: 1"), status == 503, "{mode}: {}", r.head);
        assert_eq!(stored(), 404, "{mode}: nothing is deployed");
    }
    // Permitted, with the value still to come.
    host.mode("no-value");
    let r = host.deploy_receiver("alice", ROUTE, KEY_NAME);
    assert_eq!(r.status, 201, "a secret without a value yet: {}", r.text);
    host.asked();

    host.mode("");
    // The name as written, but for one leading slash.
    let r = host.deploy_receiver("alice", ROUTE, &format!("/{KEY_NAME}"));
    assert!(matches!(r.status, 200 | 201), "{} {}", r.status, r.text);
    let usage = json!({"route": ROUTE, "owner": "alice"});
    let asked = host.asked();
    assert_eq!(asked, [json!({"name": KEY_NAME, "subject": "alice", "roles": ["ops"], "usage": usage})]);

    // At a delivery the verb's owner uses the secret, as a subject alone, and every delivery asks.
    for n in 0..2 {
        let r = host.deliver(&json!({"n": n}).to_string(), WEBHOOK_KEY);
        assert_eq!(r.status, 200, "{}", r.text);
        let asked = host.asked();
        assert_eq!(asked, [json!({"name": KEY_NAME, "subject": "alice", "roles": [], "usage": usage})]);
    }
    let r = host.deliver(r#"{"forged":1}"#, "another-key-0123456789abcdef");
    assert_eq!((r.status, r.code().as_str()), (403, "signature-invalid"), "{}", r.text);
    assert_eq!(host.asked().len(), 1, "a mismatch asks no second time");

    // Each refusal stops the next delivery, whatever was accepted before, and the sender sees one answer.
    let mut answers = BTreeMap::new();
    for (n, mode) in ["denied", "not-bound", "no-value", "empty", "failed", "panics"].into_iter().enumerate() {
        host.mode(mode);
        let r = host.deliver(&json!({"stopped": n}).to_string(), WEBHOOK_KEY);
        assert_eq!(r.status, 503, "{mode}: {}", r.text);
        answers.insert(r.text, mode);
    }
    assert_eq!(answers.len(), 1, "the answers differ: {answers:?}");
    host.mode("");
    let ran = host.as_user("alice", "GET", "/act/hooks/acme", "application/json", "").json()["ran"].clone();
    assert_eq!(ran, "2", "only the two verified deliveries ran");

    let log = host.log();
    for reason in ["secret-denied", "not-bound", "secret-unavailable"] {
        assert!(log.lines().any(|l| l.contains("webhook-audit:") && l.contains(reason)), "no {reason} line:\n{log}");
    }
}

/// Neither value nor the lookup's error text is in an answer, a log line or a stored file.
fn leaves_nothing(host: &Host, dir: &Path) {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let planted: Vec<String> =
        [CREDENTIAL, WEBHOOK_KEY, ERROR_TEXT].iter().flat_map(|p| [p.to_string(), b64(p)]).collect();
    let clean = |what: &str, bytes: &[u8]| {
        for p in &planted {
            assert!(!bytes.windows(p.len()).any(|w| w == p.as_bytes()), "{what} holds {p}");
        }
    };
    clean("an answer", &host.answers.lock().unwrap());
    let log = host.log();
    assert!(log.contains("egress-audit:"), "the log was captured:\n{log}");
    clean("the log", log.as_bytes());
    // The operator's only word on a broken lookup, with none of its text.
    for what in ["failed", "panicked"] {
        let line = format!("secret-lookup: the lookup {what}; secret={CREDENTIAL_NAME} connector={CONNECTOR}");
        assert!(log.contains(&line), "no line {line:?}:\n{log}");
    }
    let (mut files, mut folders) = (0, vec![dir.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                files += 1;
                clean(&path.display().to_string(), &std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    assert!(files > 0, "the data directory was read");
}

/// The host says why and exits before it binds: it is given a port this process holds.
fn refuses_boot(lookups: &str, env: &[(&str, &str)]) {
    let dir = private_tempdir::private_tempdir();
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let bind = held.local_addr().unwrap().to_string();
    let mut child = command(dir.path(), &bind, lookups, false, env).spawn_owned().expect("spawn the host");
    let (out, t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let (err, t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "the host neither served nor exited");
        std::thread::sleep(Duration::from_millis(20));
    };
    t1.join().unwrap();
    t2.join().unwrap();
    let text: String = [out, err].iter().map(|b| String::from_utf8_lossy(&b.lock().unwrap()).into_owned()).collect();
    assert_eq!(status.code(), Some(1), "{text}");
    assert!(text.to_lowercase().contains("secret"), "the refusal names the secrets: {text}");
    assert!(!text.contains("in use"), "it refuses before it binds: {text}");
}
