//! The `seal` request on a secrets mount, its core with `ifVersion`, and the refusal of `value` in a PUT
//! (ADR-0087). Who may seal and the refusal order are in `secret_seal_authz_tests`; the pin and the registry in
//! `secret_seal_registry_tests`.
//!
//! One filter selects the file: cargo test -p restactd --lib secret_seal_tests (and secret_seal_authz_tests).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use zeroize::Zeroizing;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::{Policy, Subject};
use crate::secrets::{SecretMeta, SecretsBackend};
use crate::shared_state::IdemOutcome;
use crate::store::{Attrs, MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::test_support::seal_core;
use crate::wasm_exec::{InvokeError, NativeVerbSpec, VerbKind, WasmtimeExecutor};

pub(crate) const MOUNT: &str = "{t}/secrets/{n}";
pub(crate) const SLOT: &str = "ws/secrets/stripe";
pub(crate) const OTHER: &str = "ws/secrets/other";
pub(crate) const CANARY: &str = "sk-canary-7Q2mZ";
/// The one detail both `ifVersion` refusals share: it never states the current version.
pub(crate) const MISMATCH: &str = "the reference's version is not the one 'ifVersion' names, or you may not read it";

/// An in-memory backend that records every write it is asked for.
#[derive(Default)]
pub(crate) struct Recorder {
    live: Mutex<HashMap<String, u64>>,
    puts: Mutex<Vec<(String, Vec<u8>)>>,
    down: AtomicBool,
}

impl Recorder {
    pub(crate) fn puts(&self) -> Vec<(String, Vec<u8>)> {
        self.puts.lock().unwrap().clone()
    }
    pub(crate) fn len(&self) -> usize {
        self.puts.lock().unwrap().len()
    }
}

impl SecretsBackend for Recorder {
    fn put(&self, key: &str, value: &[u8]) -> std::io::Result<SecretMeta> {
        if self.down.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("backend down"));
        }
        self.puts.lock().unwrap().push((key.to_string(), value.to_vec()));
        let mut live = self.live.lock().unwrap();
        let v = live.entry(key.to_string()).or_insert(0);
        *v += 1;
        Ok(SecretMeta { version: *v, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 + *v })
    }
    fn meta(&self, key: &str) -> std::io::Result<Option<SecretMeta>> {
        Ok(self.live.lock().unwrap().get(key).map(|&v| SecretMeta {
            version: v,
            created_at_unix: 1_700_000_000,
            updated_at_unix: 1_700_000_000 + v,
        }))
    }
    fn delete(&self, key: &str) -> std::io::Result<()> {
        self.live.lock().unwrap().remove(key);
        Ok(())
    }
    fn resolve(&self, _key: &str, _version: &str) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "recorder (test)"
    }
}

#[derive(Default)]
pub(crate) struct Opts {
    /// Policy inheritance and governed creation (ADR-0085).
    pub(crate) governed: bool,
    pub(crate) quota_fuel: Option<u64>,
    pub(crate) store: Option<Arc<dyn Store>>,
    /// The `atomic-invocation` consistency level.
    pub(crate) atomic: bool,
    /// No secrets mount at all.
    pub(crate) no_mount: bool,
    /// Leave the pin to the test, so it can store verbs first.
    pub(crate) late_pin: bool,
    pub(crate) verb_cap: Option<u64>,
}

pub(crate) struct Rig {
    pub(crate) st: Arc<AppState>,
    pub(crate) exec: Arc<WasmtimeExecutor>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) backend: Arc<Recorder>,
}

pub(crate) fn rig_with(opts: Opts, setup: impl FnOnce(&WasmtimeExecutor)) -> Rig {
    let store: Arc<dyn Store> = opts.store.unwrap_or_else(|| Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let backend = Arc::new(Recorder::default());
    if !opts.no_mount {
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        exec.set_secrets_backend(backend.clone());
    }
    exec.set_policy_inheritance(opts.governed);
    exec.set_governed_creation(opts.governed);
    if let Some(fuel) = opts.quota_fuel {
        exec.set_quotas(Some(fuel), None);
    }
    exec.set_atomic_invocation(opts.atomic);
    exec.set_verb_cap(opts.verb_cap);
    setup(&exec);
    if !opts.no_mount && !opts.late_pin {
        exec.pin_secret_seal(MOUNT);
    }
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    st.event_bus = exec.event_bus();
    st.policy_inheritance = opts.governed;
    st.governed_creation = opts.governed;
    if !opts.no_mount {
        st.secrets_mount = Some(MOUNT.to_string());
        st.secrets_backend = Some(backend.clone());
    }
    if opts.no_mount || opts.late_pin {
        // Root-scope routes are operator-only.
        st.reset_policy = Some(vec![Subject::Sub("alice".to_string())]);
    }
    Rig { st: Arc::new(st), exec, store, backend }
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

/// `POST /act/<path>:seal` as alice, with no token when `token` is cleared by the caller.
pub(crate) fn seal_req(path: &str, body: Value) -> Req {
    Req::new("POST", &format!("/act/{path}:seal")).by("alice").json(body.to_string())
}

pub(crate) fn seal_value(path: &str) -> Req {
    seal_req(path, json!({"value": CANARY}))
}

pub(crate) fn put_req(path: &str, body: Value) -> Req {
    Req::new("PUT", &format!("/act/{path}")).by("alice").json(body.to_string())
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

pub(crate) fn attrs(r: &Rig, path: &str) -> Attrs {
    r.store.get_attrs(path).expect("attrs")
}

/// What a refusal must leave as it was: the backend's writes and the slot's stored record.
pub(crate) fn state_of(r: &Rig, path: &str) -> (Vec<(String, Vec<u8>)>, Attrs) {
    (r.backend.puts(), attrs(r, path))
}

pub(crate) async fn refused(r: &Rig, q: Req, status: StatusCode, code: &str, what: &str) -> R {
    let before = state_of(r, SLOT);
    let res = send(r, q).await;
    assert_eq!((res.status, res.code()), (status, code), "{what}: {}", res.text);
    assert!(!res.text.contains(CANARY), "{what}: the answer repeats the value: {}", res.text);
    assert!(!format!("{:?}", res.headers).contains(CANARY), "{what}: a header repeats the value");
    assert_eq!(state_of(r, SLOT), before, "{what}: nothing reaches the backend and nothing is stored");
    res
}

pub(crate) async fn sealed(r: &Rig, q: Req, version: &str, what: &str) -> R {
    let res = send(r, q).await;
    assert_eq!(res.status, StatusCode::OK, "{what}: {}", res.text);
    assert_eq!(res.json, json!({"version": version}), "{what}: {}", res.text);
    res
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

/// Sets the slot's `$policy` by the ordinary metadata PUT, so bob's rights are exactly the named ones.
pub(crate) async fn set_policy(r: &Rig, path: &str, policy: Value) {
    let res = send(r, put_req(path, json!({"$policy": policy}))).await;
    assert!(res.status.is_success(), "set $policy: {}", res.text);
}

// ---- 1: create and rotate ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn seal_creates_then_rotates() {
    let r = rig();
    for version in ["1", "2"] {
        let res = sealed(&r, seal_value(SLOT), version, "seal").await;
        assert_eq!(res.headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(res.headers["x-content-type-options"], "nosniff");
        for absent in [header::ETAG, header::LOCATION] {
            assert!(!res.headers.contains_key(&absent), "no {absent} on {version}: {:?}", res.headers);
        }
        let stored = attrs(&r, SLOT);
        assert_eq!(stored.get("version").and_then(Value::as_str), Some(version), "{stored:?}");
        assert!(stored.contains_key("$policy"), "the slot is born owner-only: {stored:?}");
        assert!(!format!("{stored:?}").contains(CANARY), "the reference holds no value: {stored:?}");
    }
    assert_eq!(r.backend.len(), 2);
    let get = send(&r, Req::new("GET", &format!("/act/{SLOT}")).by("alice")).await;
    assert_eq!(get.status, StatusCode::OK, "{}", get.text);
    assert!(!get.text.contains(CANARY) && get.json.get("value").is_none(), "GET shows no value: {}", get.text);
    let bob = send(&r, Req::new("GET", &format!("/act/{SLOT}")).by("bob")).await;
    assert_eq!(bob.status, StatusCode::NOT_FOUND, "owner-only: {}", bob.text);
    let meta = send(&r, put_req(SLOT, json!({"label": "x"}))).await;
    assert_eq!(meta.status, StatusCode::NO_CONTENT, "a sealed slot takes metadata by PUT: {}", meta.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn seal_reads_no_content_type() {
    let r = rig();
    let mut q = seal_value(SLOT);
    q.headers.clear();
    sealed(&r, q, "1", "no Content-Type").await;
}

// ---- 2: hooks and events -------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn seal_fires_on_create_then_on_change_with_one_event_each() {
    let fired: Arc<Mutex<Vec<(&'static str, String)>>> = Default::default();
    let r = rig_with(Opts::default(), |e| {
        for hook in ["onCreate", "onChange"] {
            let fired = fired.clone();
            e.register_native_verb(
                &format!("{MOUNT}:{hook}"),
                NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
                Arc::new(move |ctx| {
                    fired.lock().unwrap().push((hook, String::from_utf8_lossy(ctx.input()).into_owned()));
                    Ok(Vec::new())
                }),
            );
        }
    });
    for version in ["1", "2"] {
        sealed(&r, seal_value(SLOT), version, "seal").await;
    }
    let fired = fired.lock().unwrap().clone();
    assert_eq!(fired.iter().map(|f| f.0).collect::<Vec<_>>(), ["onCreate", "onChange"], "{fired:?}");
    assert!(!format!("{fired:?}").contains(CANARY), "no hook input holds the value: {fired:?}");
    let (events, _live) = r.exec.event_bus().subscribe(SLOT, 0);
    let names: Vec<&str> = events.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["onCreate", "onChange"], "one event per seal");
    for e in &events {
        assert!(!e.data.contains(CANARY), "no event holds the value: {}", e.data);
    }
}

// ---- 3: ifVersion --------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Slot {
    Absent,
    Unversioned,
    Version3,
}

/// A rig whose slot is in the named state, set up through the executor so no case depends on the edge.
fn in_state(state: Slot) -> Rig {
    let r = rig();
    match state {
        Slot::Absent => {}
        Slot::Unversioned => {
            let mut a = Attrs::new();
            a.insert("$owner".into(), "alice".into());
            a.insert("$policy".into(), r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#.into());
            r.store.put_attrs(SLOT, &a).expect("seed");
        }
        Slot::Version3 => {
            for _ in 0..3 {
                seal_core(&*r.exec, &who("alice"), SLOT, b"v").expect("seed");
            }
        }
    }
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn if_version_table() {
    // (ifVersion, absent, object without a version, object at "3"): Some = sealed at that version, None = 412.
    type Cell = Option<&'static str>;
    let table: [(Cell, Cell, Cell, Cell); 6] = [
        (None, Some("1"), Some("1"), Some("4")),
        (Some("0"), Some("1"), Some("1"), None),
        (Some("3"), None, None, Some("4")),
        (Some("4"), None, None, None),
        (Some("03"), None, None, None),
        (Some("abc"), None, None, None),
    ];
    for (if_version, absent, unversioned, v3) in table {
        for (state, want) in [(Slot::Absent, absent), (Slot::Unversioned, unversioned), (Slot::Version3, v3)] {
            let r = in_state(state);
            let mut body = json!({"value": CANARY});
            if let Some(v) = if_version {
                body["ifVersion"] = v.into();
            }
            let what = format!("ifVersion {if_version:?} on {state:?}");
            match want {
                Some(version) => {
                    sealed(&r, seal_req(SLOT, body), version, &what).await;
                }
                None => {
                    let res = refused(
                        &r,
                        seal_req(SLOT, body),
                        StatusCode::PRECONDITION_FAILED,
                        "precondition-failed",
                        &what,
                    )
                    .await;
                    assert_eq!(res.detail(), MISMATCH, "{what}");
                }
            }
        }
    }
}

// ---- 4: racing seals -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn if_version_race() {
    for backend in backends() {
        let r = Arc::new(rig_with(Opts { store: Some(backend.store.clone()), ..Default::default() }, |_| {}));
        let tag = uniq("race");
        let _scratch = backend.scratch(&tag);
        for round in 0..50 {
            // Even rounds race a rotation, odd rounds a creation.
            let path = format!("{tag}-{round}/secrets/k");
            let expect = if round % 2 == 0 {
                seal_core(&*r.exec, &who("alice"), &path, b"v0").expect("seed");
                "1"
            } else {
                "0"
            };
            let start = Arc::new(tokio::sync::Barrier::new(2));
            let racers: Vec<_> = (0..2)
                .map(|i| {
                    let (r, start, path) = (r.clone(), start.clone(), path.clone());
                    tokio::spawn(async move {
                        let q = seal_req(&path, json!({"value": format!("{CANARY}-{i}"), "ifVersion": expect}));
                        start.wait().await;
                        send(&r, q).await.status.as_u16()
                    })
                })
                .collect();
            let mut got = Vec::new();
            for t in racers {
                got.push(t.await.expect("racer"));
            }
            got.sort_unstable();
            assert_eq!(got, [200, 412], "{} round {round}", backend.name);
        }
    }
}

// ---- 8: refused requests store nothing -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn refused_requests_store_nothing() {
    let r = rig_with(Opts::default(), |e| {
        let ran = Arc::new(|_: &mut crate::wasm_exec::NativeCtx| Ok(Vec::new()));
        e.register_native_verb("k:poke", NativeVerbSpec::new(VerbKind::Action, public_policy("alice")), ran);
    });
    let claim = |route: &str, key: &str| r.st.shared.idem_claim(&format!("alice\0{route}\0{key}"));
    let ops = || Req::new("GET", "/operations").by("alice");
    let before = (send(&r, ops()).await.text, r.store.list_objects().expect("list"));
    let asynchronous = seal_value(SLOT).header("prefer", "respond-async");
    refused(&r, asynchronous, StatusCode::BAD_REQUEST, "invalid-input", "respond-async").await;
    for key in ["\"k1\"", "", "not a key \u{7f}"] {
        let Ok(value) = axum::http::HeaderValue::from_str(key) else { continue };
        let q = seal_value(SLOT).header("idempotency-key", value.to_str().expect("ascii"));
        refused(&r, q, StatusCode::BAD_REQUEST, "invalid-input", "Idempotency-Key").await;
    }
    let both = seal_value(SLOT).header("idempotency-key", "\"k2\"").header("prefer", "respond-async, wait=1");
    refused(&r, both, StatusCode::BAD_REQUEST, "invalid-input", "both").await;
    assert_eq!((send(&r, ops()).await.text, r.store.list_objects().expect("list")), before);
    // Control: an ordinary keyed action leaves a record under this same key shape.
    let res =
        send(&r, Req::new("POST", "/act/k:poke").by("alice").header("idempotency-key", "\"k1\"").json("{}")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text);
    assert!(matches!(claim("k:poke", "\"k1\""), IdemOutcome::Replay(_)), "control: the keyed action left a record");
    // A probe claim succeeds only where the refused seal left nothing.
    for key in ["\"k1\"", "\"k2\""] {
        assert!(matches!(claim(&format!("{SLOT}:seal"), key), IdemOutcome::Claimed), "a record for {key}");
    }
    sealed(&r, seal_value(SLOT), "1", "control").await;
}

// ---- 9: body shapes ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn body_shapes() {
    let c = CANARY;
    let name = format!(r#"{{"value":"v","{c}":1}}"#);
    let bodies: Vec<(&str, String)> = vec![
        ("an array", format!(r#"["{c}"]"#)),
        ("a string", format!(r#""{c}""#)),
        ("empty", String::new()),
        ("not JSON", c.to_string()),
        ("truncated", format!(r#"{{"value":"{c}""#)),
        ("trailing bytes", format!(r#"{{"value":"v"}} {c}"#)),
        ("repeated value", format!(r#"{{"value":"{c}","value":"{c}"}}"#)),
        ("repeated ifVersion", format!(r#"{{"value":"{c}","ifVersion":"0","ifVersion":"0"}}"#)),
        ("no value", r#"{"ifVersion":"0"}"#.to_string()),
        ("empty object", "{}".to_string()),
        ("value null", r#"{"value":null}"#.to_string()),
        ("value a number", r#"{"value":7}"#.to_string()),
        ("value an object", format!(r#"{{"value":{{"k":"{c}"}}}}"#)),
        ("ifVersion a number", format!(r#"{{"value":"{c}","ifVersion":0}}"#)),
        ("ifVersion null", format!(r#"{{"value":"{c}","ifVersion":null}}"#)),
        ("an extra member", format!(r#"{{"value":"{c}","label":"x"}}"#)),
        ("a $ member", format!(r#"{{"value":"{c}","$policy":{{"read":["public"]}}}}"#)),
        ("an @ member", format!(r#"{{"value":"{c}","@x":"y"}}"#)),
        ("a member named as the value", name),
        ("a member beside no value", format!(r#"{{"{c}":"v"}}"#)),
    ];
    let r = rig();
    for (what, body) in bodies {
        let mut q = seal_value(SLOT);
        q.body = body.into_bytes();
        refused(&r, q, StatusCode::BAD_REQUEST, "invalid-input", what).await;
    }
    sealed(&r, seal_value(SLOT), "1", "control").await;
}

// ---- 10: the bytes that reach the backend --------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn value_bytes_reach_the_backend_exactly() {
    let r = rig();
    let values = ["a\u{0}b", "", "clé-\u{1F511}-\n\"\\", " padded "];
    for (i, v) in values.iter().enumerate() {
        sealed(&r, seal_req(SLOT, json!({"value": v})), &(i + 1).to_string(), v).await;
    }
    let got: Vec<Vec<u8>> = r.backend.puts().into_iter().map(|p| p.1).collect();
    assert_eq!(got, values.map(|v| v.as_bytes().to_vec()));
}

// ---- 11: other methods ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn other_methods_are_405() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "control").await;
    for method in ["GET", "HEAD", "PUT", "PATCH", "DELETE"] {
        let mut q = seal_value(SLOT);
        q.method = method;
        if method == "GET" {
            q.query = "?input=sk-canary-7Q2mZ";
        }
        let before = state_of(&r, SLOT);
        let res = send(&r, q).await;
        assert_eq!(res.status, StatusCode::METHOD_NOT_ALLOWED, "{method}: {}", res.text);
        assert_eq!(res.headers[header::ALLOW], "POST, OPTIONS", "{method}");
        assert!(!res.text.contains(CANARY), "{method}: {}", res.text);
        assert_eq!(state_of(&r, SLOT), before, "{method}");
    }
    let options = send(&r, Req::new("OPTIONS", &format!("/act/{SLOT}:seal")).by("alice")).await;
    assert!(options.status.is_success(), "OPTIONS: {} {}", options.status, options.text);
}

// ---- 12 and 13: PUT of a value is refused, PUT of metadata is not ---------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn put_value_is_refused() {
    let r = rig();
    let t = delegated(&r, json!({"read_only": false})).await;
    let c = CANARY;
    // A read-only grant writes nothing, so its own refusal answers before the body is read.
    let read_only = delegated(&r, json!({"read_only": true})).await;
    let q = put_req(SLOT, json!({"value": c})).with_token(&read_only);
    refused(&r, q, StatusCode::FORBIDDEN, "delegation-bound", "a read-only grant").await;
    let bodies = [
        json!({"value": c}),
        json!({"value": null}),
        json!({"value": 7}),
        json!({"value": {"k": c}}),
        json!({"value": c, "label": "x"}),
        json!({"value": c, "$policy": {"read": ["public"]}}),
        json!({"value": c, "$policy": null}),
        json!({"value": c, "@x": "y"}),
        json!({"value": c, "version": null}),
    ];
    for existing in [false, true] {
        if existing {
            seal_core(&*r.exec, &who("alice"), SLOT, b"v0").expect("seed");
        }
        for body in &bodies {
            for q in [put_req(SLOT, body.clone()), put_req(SLOT, body.clone()).with_token(&t)] {
                let what = format!("existing={existing} {body}");
                let res = send_refused_put(&r, q, &what).await;
                // A body naming the host's own `version` is refused for that, before the value.
                if body.get("version").is_none() {
                    assert!(res.detail().contains(":seal"), "{what}: {}", res.text);
                }
            }
        }
        let if_match = put_req(SLOT, json!({"value": c})).header("if-none-match", "*");
        send_refused_put(&r, if_match, "If-None-Match").await;
    }
    // Metadata is still an ordinary write.
    for body in [
        json!({"label": "x"}),
        json!({"$policy": {"read": ["owner"], "write": ["owner"]}}),
        json!({"label": "y", "verifiers": "v"}),
    ] {
        let res = send(&r, put_req(SLOT, body.clone())).await;
        assert_eq!(res.status, StatusCode::NO_CONTENT, "{body}: {}", res.text);
    }
    assert_eq!(attrs(&r, SLOT).get("label").and_then(Value::as_str), Some("y"));
    let born = send(&r, put_req(OTHER, json!({"label": "x"}))).await;
    assert_eq!(born.status, StatusCode::CREATED, "a metadata PUT births a slot: {}", born.text);
    let null = send(&r, put_req(SLOT, json!({"$policy": null}))).await;
    assert_eq!(null.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", null.text);
    assert_eq!(r.backend.len(), 1, "no PUT reaches the backend");
}

async fn send_refused_put(r: &Rig, q: Req, what: &str) -> R {
    refused(r, q, StatusCode::BAD_REQUEST, "invalid-input", what).await
}

#[tokio::test(flavor = "multi_thread")]
async fn put_of_a_null_version_alone_is_refused() {
    let r = rig();
    for existing in [false, true] {
        if existing {
            sealed(&r, seal_value(SLOT), "1", "create").await;
        }
        let q = put_req(SLOT, json!({"version": null}));
        let res = refused(&r, q, StatusCode::BAD_REQUEST, "invalid-input", &format!("existing={existing}")).await;
        assert!(res.detail().contains("'version'"), "{}", res.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_keeps_every_other_member_of_the_reference() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "create").await;
    let members = json!({
        "label": "billing",
        "verifiers": {"kind": "hmac", "ids": [1, 2]},
        "$policy": {"read": ["owner", "sub:bob"], "write": ["owner"], "delete": ["owner"]},
    });
    let res = send(&r, put_req(SLOT, members)).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.text);
    let mut before = attrs(&r, SLOT);
    for name in ["label", "verifiers", "$policy"] {
        assert!(before.contains_key(name), "control: {name} is stored: {before:?}");
    }
    sealed(&r, seal_value(SLOT), "2", "rotate").await;
    let mut after = attrs(&r, SLOT);
    let versions = (before.remove("version"), after.remove("version"));
    assert_eq!(versions, (Some("1".into()), Some("2".into())));
    // The host restamps these on every write.
    for name in ["$update_time", "$provenance"] {
        before.remove(name);
        after.remove(name);
    }
    assert_eq!(after, before);
}

// ---- 14: backend and store failures --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn backend_unreachable_503_leaves_the_reference() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "control").await;
    r.backend.down.store(true, Ordering::SeqCst);
    refused(&r, seal_value(SLOT), StatusCode::SERVICE_UNAVAILABLE, "unavailable", "rotation").await;
    let res = send(&r, seal_value(OTHER)).await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{}", res.text);
    assert!(!res.text.contains(CANARY), "{}", res.text);
    assert!(attrs(&r, OTHER).is_empty(), "no reference is left for a creation");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_metadata_write_purges_a_creation_and_keeps_a_rotation() {
    let fs = FaultStore::new(Arc::new(MemStore::new()));
    let r = rig_with(Opts { store: Some(fs.clone()), ..Default::default() }, |_| {});
    fs.fail_put_attrs(SLOT);
    let res = send(&r, seal_value(SLOT)).await;
    assert!(fs.injected() >= 1, "the injected fault must have fired: {}", res.text);
    assert!(res.status.is_server_error(), "{}", res.text);
    assert!(!res.text.contains(CANARY), "{}", res.text);
    assert_eq!(r.backend.len(), 1, "forward, then record");
    assert!(r.backend.live.lock().unwrap().is_empty(), "the creation's backend value is purged");
    fs.heal();
    sealed(&r, seal_value(SLOT), "1", "healed").await;
    fs.fail_put_attrs(SLOT);
    let res = send(&r, seal_value(SLOT)).await;
    assert!(res.status.is_server_error(), "{}", res.text);
    assert_eq!(r.backend.live.lock().unwrap().len(), 1, "a rotation keeps the slot");
}

// ---- 15: the deadline ----------------------------------------------------------------------------

#[test]
fn expired_deadline_forwards_nothing() {
    let r = rig();
    seal_core(&*r.exec, &who("alice"), SLOT, b"v1").expect("control");
    let past = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1)).expect("instant");
    for path in [SLOT, OTHER] {
        let before = state_of(&r, path);
        let got =
            crate::wasm_exec::with_request_deadline(Some(past), || seal_core(&*r.exec, &who("alice"), path, b"v2"));
        assert!(matches!(got, Err(InvokeError::Timeout)), "{path}: {got:?}");
        assert_eq!(state_of(&r, path), before, "{path}: nothing forwarded, nothing stored");
    }
}

// ---- replay marks (ADR-0158) ---------------------------------------------------------------------

fn mark(r: &Rig, path: &str) -> Option<Value> {
    attrs(r, path).get("$replay-floor").cloned()
}

/// A seal that sets a slot's `$policy` records the replay mark with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_seal_that_sets_the_policy_carries_the_replay_mark() {
    let r = rig();
    let mut legacy = Attrs::new();
    legacy.insert("$owner".into(), "alice".into());
    r.store.put_attrs(SLOT, &legacy).expect("seed");
    let before = r.exec.event_bus().publish(SLOT, "note", "{}").seq;
    sealed(&r, seal_value(SLOT), "1", "fill the legacy slot").await;
    assert!(r.exec.replay_floor(SLOT).expect("floor") >= before, "a resume must not replay what predates it");
    sealed(&r, seal_value(OTHER), "1", "create").await;
    assert!(mark(&r, OTHER).is_some(), "a creation is marked too");
    let marked = mark(&r, SLOT);
    r.exec.event_bus().publish(SLOT, "note", "{}");
    sealed(&r, seal_value(SLOT), "2", "rotate").await;
    assert_eq!(mark(&r, SLOT), marked, "a rotation changes no policy and adds no mark");
}

/// A rotation that changes the version a `prop:` read matcher names records the mark.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_that_changes_a_matched_member_carries_the_replay_mark() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "create").await;
    let mut stored = attrs(&r, SLOT);
    stored.insert("$policy".into(), r#"{"read":["owner","prop:version"],"write":["owner"],"delete":["owner"]}"#.into());
    r.store.put_attrs(SLOT, &stored).expect("a stored record can name matchers");
    let before = mark(&r, SLOT);
    r.exec.event_bus().publish(SLOT, "note", "{}");
    sealed(&r, seal_value(SLOT), "2", "rotate").await;
    assert_ne!(mark(&r, SLOT), before, "a changed version moves the mark");
}

// ---- the door reaches no other verb --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_seal_reaches_no_accessor_at_the_slot() {
    let ran: Arc<Mutex<Vec<&'static str>>> = Default::default();
    let r = rig_with(Opts::default(), |e| {
        for verb in ["update", "set", "create"] {
            let ran = ran.clone();
            e.register_native_verb(
                &format!("{MOUNT}:{verb}"),
                NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
                Arc::new(move |_| {
                    ran.lock().unwrap().push(verb);
                    Ok(Vec::new())
                }),
            );
        }
    });
    sealed(&r, seal_value(SLOT), "1", "create").await;
    sealed(&r, seal_value(SLOT), "2", "rotate").await;
    assert!(ran.lock().unwrap().is_empty(), "{:?}", ran.lock().unwrap());
    assert_eq!(r.backend.len(), 2);
}

// ---- shared state of a bound verb on the mount ----------------------------------------------------

/// `put` and `drop` write the verb's own shared member; `note` writes an instance member of the bound object.
fn shared_member_rig(atomic: bool) -> Rig {
    use crate::policy::{PropAcl, PropScope, PropertyDef};
    rig_with(Opts { atomic, ..Default::default() }, |e| {
        type Body = fn(&mut crate::wasm_exec::NativeCtx) -> Result<(), crate::InvocationError>;
        let verbs: [(&str, Body); 3] =
            [("put", |c| c.set("cnt", "1")), ("drop", |c| c.remove("cnt")), ("note", |c| c.set("note", "x"))];
        for (verb, body) in verbs {
            let mut spec = NativeVerbSpec::new(VerbKind::Action, public_policy("alice"));
            spec.granted_data = true;
            spec.data_properties = vec![PropertyDef {
                name: "cnt".into(),
                scope: PropScope::Shared,
                final_: false,
                ty: None,
                default: None,
                inherit: false,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
            }];
            e.register_native_verb(
                &format!("ws/secrets/{{id}}:{verb}"),
                spec,
                Arc::new(move |c: &mut crate::wasm_exec::NativeCtx| {
                    body(c)?;
                    Ok(format!("cnt={:?}", c.get("cnt")?).into_bytes())
                }),
            );
        }
    })
}

/// Shared state is stored outside the mount object, so the mount's mediated-write rule does not reach it: a
/// free slot answers as an owned one, and none is created.
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_member_is_set_and_removed_alike_at_a_free_and_an_owned_slot() {
    const FREE: &str = "ws/secrets/free";
    for atomic in [false, true] {
        let r = shared_member_rig(atomic);
        sealed(&r, seal_value(SLOT), "1", "setup: the owned slot").await;
        let owned = attrs(&r, SLOT);
        let shared = || attrs(&r, "@shared/ws/secrets/{id}").get("cnt").cloned();
        let call = |slot: &str, verb: &str| Req::new("POST", &format!("/act/{slot}:{verb}")).by("alice").json("{}");

        let mut answers = Vec::new();
        for (case, slot) in [("free", FREE), ("owned", SLOT)] {
            let set = send(&r, call(slot, "put")).await;
            assert_eq!(set.status, StatusCode::OK, "atomic={atomic} {case}: set: {}", set.text);
            assert_eq!(shared(), Some(json!("1")), "atomic={atomic} {case}: the value is stored");
            let removed = send(&r, call(slot, "drop")).await;
            assert_eq!(removed.status, StatusCode::OK, "atomic={atomic} {case}: remove: {}", removed.text);
            assert_eq!(shared(), None, "atomic={atomic} {case}: the value is removed");
            answers.push([(set.status, set.text), (removed.status, removed.text)]);
        }
        assert_eq!(answers[0], answers[1], "atomic={atomic}: the free slot answers as the owned one");
        assert!(attrs(&r, FREE).is_empty(), "atomic={atomic}: no slot was created");
        assert_eq!(attrs(&r, SLOT), owned, "atomic={atomic}: the owned slot is unchanged");

        let refused = send(&r, call(FREE, "note")).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "atomic={atomic}: control: {}", refused.text);
        assert!(refused.text.contains("is born only through"), "atomic={atomic}: control: {}", refused.text);
        assert!(attrs(&r, FREE).is_empty(), "atomic={atomic}: the control created nothing");
    }
}
