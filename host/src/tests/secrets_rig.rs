//! What the tests of `/secrets` share (ADR-0087): a backend held in memory whose calls a test can watch, fail or hold,
//! a host over any store, and requests to it.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use zeroize::Zeroizing;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::policy::{Policy, Subject};
use crate::secrets::SecretsBackend;
use crate::store::{Attrs, AttrsExt, MemStore, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::secret_records::{record_key, SecretWrite, SecretWritten};
use crate::wasm_exec::{InvokeError, WasmtimeExecutor};

pub(crate) const CANARY: &str = "sk-canary-7Q2mZ";

/// What a hook has a call do.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Act {
    Go,
    /// Fail and change nothing.
    Fail,
    /// Do it and report a failure, as a lost answer looks.
    FailAfter,
}

type Hook = Arc<dyn Fn(&str, &str, &str) -> Act + Send + Sync>;

/// A backend in memory. The hook is asked before every `put`, `delete` and `resolve` with the call, the name and the version,
/// on the calling thread, so one that blocks holds the call open.
#[derive(Default)]
pub(crate) struct Vault {
    held: Mutex<Vec<(String, String, Vec<u8>)>>,
    calls: Mutex<Vec<(&'static str, String, String)>>,
    hook: Mutex<Option<Hook>>,
}

impl Vault {
    /// Holds each value as version `"1"`, for a test that plants the record too (see [`planted`]).
    pub(crate) fn holding(values: &[(&str, &str)]) -> Arc<Self> {
        let vault = Arc::new(Self::default());
        values.iter().for_each(|(name, value)| vault.hold(name, "1", value.as_bytes()));
        vault
    }
    /// Has `bytes`, UTF-8 or not, be the value kept as `version` of `name`. No call is counted.
    pub(crate) fn hold(&self, name: &str, version: &str, bytes: &[u8]) {
        let mut held = self.held.lock().unwrap();
        held.retain(|(n, v, _)| (n.as_str(), v.as_str()) != (name, version));
        held.push((name.into(), version.into(), bytes.to_vec()));
    }
    pub(crate) fn on(&self, hook: impl Fn(&str, &str, &str) -> Act + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Arc::new(hook));
    }
    /// Every call named `op` fails until [`heal`](Self::heal).
    pub(crate) fn fail(&self, op: &'static str) {
        self.on(move |called, _, _| if called == op { Act::Fail } else { Act::Go });
    }
    pub(crate) fn heal(&self) {
        *self.hook.lock().unwrap() = None;
    }
    /// The versions held for `name`, oldest first.
    pub(crate) fn versions(&self, name: &str) -> Vec<String> {
        self.held.lock().unwrap().iter().filter(|(n, _, _)| n == name).map(|(_, v, _)| v.clone()).collect()
    }
    pub(crate) fn value(&self, name: &str, version: &str) -> Option<Vec<u8>> {
        self.held.lock().unwrap().iter().find(|(n, v, _)| n == name && v == version).map(|(_, _, b)| b.clone())
    }
    /// How many calls named `op` were made, failed ones included.
    pub(crate) fn calls(&self, op: &str) -> usize {
        self.calls.lock().unwrap().iter().filter(|(called, _, _)| *called == op).count()
    }
    fn act(&self, op: &'static str, name: &str, version: &str, does: impl FnOnce()) -> std::io::Result<()> {
        self.calls.lock().unwrap().push((op, name.into(), version.into()));
        let hook = self.hook.lock().unwrap().clone();
        let act = hook.map_or(Act::Go, |hook| hook(op, name, version));
        if act != Act::Fail {
            does();
        }
        // The text names what it holds, as a real backend's can: none of it may reach an answer or a log.
        if act == Act::Go {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("{CANARY} is not available")))
        }
    }
}

impl SecretsBackend for Vault {
    fn put(&self, key: &str, version: &str, value: &[u8]) -> std::io::Result<()> {
        self.act("put", key, version, || {
            self.held.lock().unwrap().push((key.into(), version.into(), value.to_vec()));
        })
    }
    fn delete(&self, key: &str, version: &str) -> std::io::Result<()> {
        self.act("delete", key, version, || {
            self.held.lock().unwrap().retain(|(n, v, _)| (n.as_str(), v.as_str()) != (key, version));
        })
    }
    fn resolve(&self, key: &str, version: &str) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
        self.act("resolve", key, version, || {})?;
        Ok(self.value(key, version).map(Zeroizing::new))
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Opts {
    /// Policy inheritance and governed creation (ADR-0085).
    pub(crate) governed: bool,
    pub(crate) store: Option<Arc<dyn Store>>,
    /// The `atomic-invocation` consistency level.
    pub(crate) atomic: bool,
    /// A server without a secrets backend.
    pub(crate) no_secrets: bool,
}

pub(crate) struct Rig {
    pub(crate) st: Arc<AppState>,
    pub(crate) exec: Arc<WasmtimeExecutor>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) vault: Arc<Vault>,
}

pub(crate) fn rig_with(opts: Opts, setup: impl FnOnce(&WasmtimeExecutor)) -> Rig {
    let store: Arc<dyn Store> = opts.store.unwrap_or_else(|| Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let vault = Arc::new(Vault::default());
    if !opts.no_secrets {
        exec.set_secrets_backend(vault.clone());
    }
    exec.set_policy_inheritance(opts.governed);
    exec.set_governed_creation(opts.governed);
    exec.set_atomic_invocation(opts.atomic);
    setup(&exec);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    st.event_bus = exec.event_bus();
    st.policy_inheritance = opts.governed;
    st.governed_creation = opts.governed;
    if !opts.no_secrets {
        st.secrets_backend = Some(vault.clone());
    }
    // Root-scope routes are operator-only.
    st.reset_policy = Some(vec![Subject::Sub("alice".to_string())]);
    Rig { st: Arc::new(st), exec, store, vault }
}

pub(crate) fn rig() -> Rig {
    rig_with(Opts::default(), |_| {})
}

pub(crate) fn who(sub: &str) -> Principal {
    Principal { subject: Some(sub.into()), ..Default::default() }
}

/// A request, built up member by member so one fault can be added or removed at a time.
#[derive(Clone)]
pub(crate) struct Req {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) query: &'static str,
    pub(crate) token: Option<String>,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Vec<u8>,
}

impl Req {
    pub(crate) fn new(method: &'static str, path: &str) -> Self {
        Self { method, path: path.into(), query: "", token: None, headers: Vec::new(), body: Vec::new() }
    }
    pub(crate) fn by(mut self, sub: &str) -> Self {
        self.token = Some(token(sub));
        self
    }
    pub(crate) fn with_token(mut self, t: &str) -> Self {
        self.token = Some(t.to_string());
        self
    }
    pub(crate) fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }
    pub(crate) fn json(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self.header("content-type", "application/json")
    }
}

pub(crate) fn put_req(path: &str, body: Value) -> Req {
    Req::new("PUT", &format!("/act/{path}")).by("alice").json(body.to_string())
}

/// A `PUT` of the secret `name` as alice.
pub(crate) fn secret_req(name: &str, body: Value) -> Req {
    Req::new("PUT", &format!("/secrets/{name}")).by("alice").json(body.to_string())
}

#[derive(Debug)]
pub(crate) struct R {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
    pub(crate) json: Value,
}

impl R {
    pub(crate) fn code(&self) -> &str {
        self.json["restact_code"].as_str().unwrap_or("")
    }
    pub(crate) fn detail(&self) -> &str {
        self.json["detail"].as_str().unwrap_or("")
    }
}

pub(crate) async fn send(r: &Rig, q: Req) -> R {
    let mut b = Request::builder().method(q.method).uri(format!("{}{}", q.path, q.query));
    if let Some(t) = &q.token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (n, v) in &q.headers {
        b = b.header(*n, v);
    }
    let resp = crate::grants::test_router(&r.st)
        .oneshot(b.body(Body::from(q.body)).expect("request"))
        .await
        .expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, headers, text, json }
}

impl R {
    pub(crate) fn header(&self, name: &str) -> &str {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
    }
}

pub(crate) fn attrs(r: &Rig, path: &str) -> Attrs {
    r.store.get_attrs(path).expect("attrs")
}

pub(crate) fn record(r: &Rig, name: &str) -> Attrs {
    attrs(r, &record_key(name))
}

/// A secret's record as version `"1"`, owner-only, that `connectors` may use. A test that plants it puts it at
/// [`record_key`] and gives the vault the value ([`Vault::holding`]).
pub(crate) fn planted(owner: &str, connectors: &[&str]) -> Attrs {
    let own = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    [("$owner", json!(owner)), ("$policy", json!(own)), ("version", json!("1")), ("connectors", json!(connectors))]
        .into_iter()
        .map(|(name, v)| (name.to_string(), v))
        .collect()
}

/// The version in service, as the record names it.
pub(crate) fn version(r: &Rig, name: &str) -> String {
    record(r, name).str_of("version").unwrap_or_default().to_string()
}

/// Stores a secret by the engine, for a test whose subject is not the request.
pub(crate) fn store_secret(
    exec: &WasmtimeExecutor,
    owner: &str,
    name: &str,
    value: &str,
    connectors: &[&str],
) -> Result<SecretWritten, InvokeError> {
    let write = SecretWrite {
        value: Some(Zeroizing::new(value.as_bytes().to_vec())),
        connectors: (!connectors.is_empty()).then(|| json!(connectors)),
        ..Default::default()
    };
    let origin = crate::ancestry_guard::CreateOrigin::REQUEST;
    exec.secrets().secret_put(name, &who(owner), &write, &crate::Preconditions::default(), origin)
}

pub(crate) async fn delegated(r: &Rig, grant: Value) -> String {
    use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
    let g = crate::tests::grants_tests::create(&r.st, &token("alice"), "bob", grant).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let x = ok(xchg(&r.st, &id, &token("bob"), ACCESS_TYPE).await);
    x.json["access_token"].as_str().expect("access_token").to_string()
}

pub(crate) fn sub_token(prefix: &str) -> String {
    let now = crate::store::now_unix();
    crate::auth::mint_hs256(
        &json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": prefix, "iat": now, "exp": now + 600}),
        SECRET,
    )
}

pub(crate) fn public_policy(owner: &str) -> Policy {
    Policy {
        owner: owner.to_string(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    }
}

/// Sets an object's `$policy` by the ordinary metadata PUT.
pub(crate) async fn set_policy(r: &Rig, path: &str, policy: Value) {
    let res = send(r, put_req(path, json!({"$policy": policy}))).await;
    assert!(res.status.is_success(), "set $policy: {}", res.text);
}
