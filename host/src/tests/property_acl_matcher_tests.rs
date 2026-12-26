//! The matchers of a property ACL over `PUT` and `GET <verb>/props`: what is refused, and what a stored
//! record reads back as. Each case runs over a filesystem store, in-process and under process isolation.
//! Run with `cargo test -p restactd --lib property_acl_matcher`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{DeploymentRecord, FsStore, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const VERB: &str = "propacl/a:run";
const KNOWN: [&str; 9] =
    ["public", "owner", "sub:a", "role:r", "group:g", "scope:s", "claim:k=v", "claim:k=", "prop:for"];

#[derive(Clone, Copy)]
enum Backend {
    InProcess,
    Isolation,
}

impl Backend {
    const ALL: [Backend; 2] = [Backend::InProcess, Backend::Isolation];

    fn name(self) -> &'static str {
        match self {
            Backend::InProcess => "in-process",
            Backend::Isolation => "isolation",
        }
    }
}

/// A host with HS256 auth over the filesystem store in `dir`; a second one on the same `dir` is a restart.
struct Fx {
    st: Arc<AppState>,
}

struct Reply {
    status: StatusCode,
    etag: Option<String>,
    text: String,
}

impl Fx {
    fn on(backend: Backend, dir: &Path) -> Fx {
        let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir)).expect("open FsStore"));
        let store: Arc<dyn Store> = open();
        let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        let exec: Arc<dyn Executor> = match backend {
            Backend::InProcess => Arc::new(inner),
            Backend::Isolation => {
                open().page_token_key(&[7u8; 32]).expect("page-token key");
                let data = dir.to_str().unwrap().to_string();
                let mut pe = ProcessExecutor::new(inner, Some(data)).expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
                pe.set_worker_timeout_ms(60_000);
                Arc::new(pe)
            }
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        Fx { st: Arc::new(st) }
    }

    async fn call(&self, method: &str, uri: &str, content_type: &str, body: Vec<u8>) -> Reply {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .expect("request");
        self.send(req).await
    }

    async fn send(&self, req: Request<Body>) -> Reply {
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(req).await.expect("response");
        let status = resp.status();
        let etag = resp.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Reply { status, etag, text: String::from_utf8_lossy(&bytes).into_owned() }
    }

    async fn deploy(&self) {
        let uri = format!("/act/modules?verb={VERB}&kind=action");
        let wasm = crate::tests::link_at_deploy_tests::verb_component("");
        let r = self.call("POST", &uri, "application/wasm", wasm).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy: {}", r.text);
    }

    async fn put(&self, body: &str) -> Reply {
        self.call("PUT", &format!("/act/{VERB}/props"), "application/json", body.as_bytes().to_vec()).await
    }

    async fn put_if(&self, tag: &str, body: &str) -> Reply {
        let req = Request::builder()
            .method("PUT")
            .uri(format!("/act/{VERB}/props"))
            .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::IF_MATCH, tag)
            .body(Body::from(body.to_string()))
            .expect("request");
        self.send(req).await
    }

    async fn get(&self) -> Reply {
        let r = self.call("GET", &format!("/act/{VERB}/props"), "application/json", Vec::new()).await;
        assert_eq!(r.status, StatusCode::OK, "GET props: {}", r.text);
        assert!(r.etag.is_some(), "GET props without an ETag");
        r
    }

    fn record(&self) -> DeploymentRecord {
        self.st.store.deployment(VERB).expect("store read").expect("stored verb")
    }

    /// The stored declarations, as JSON.
    fn stored(&self) -> Value {
        serde_json::to_value(self.record()).expect("record to json")["data_properties"].take()
    }

    /// Put `decls` in the stored record past the management checks.
    fn seed(&self, decls: Value) {
        let mut v = serde_json::to_value(self.record()).expect("record to json");
        v["data_properties"] = decls;
        let rec: DeploymentRecord = serde_json::from_value(v).expect("record from json");
        self.st.store.put_deployment(&rec).expect("seed the record");
    }
}

/// Deploy the verb, store `decls` directly, and restart so the host loads them.
async fn seeded(backend: Backend, dir: &Path, decls: Value) -> Fx {
    let first = Fx::on(backend, dir);
    first.deploy().await;
    first.seed(decls.clone());
    drop(first);
    let fx = Fx::on(backend, dir);
    let stored = fx.stored();
    assert_eq!(stored[0]["acl"], decls[0]["acl"], "[{}] the seed did not land", backend.name());
    fx
}

fn decl(name: &str, acl: Value) -> Value {
    json!({"name": name, "scope": "instance", "acl": acl})
}

/// The `acl` of the declaration `name` in a `GET …/props` body.
fn acl_of(body: &str, name: &str) -> Value {
    let v: Value = serde_json::from_str(body).expect("json");
    let decls = v["dataProperties"].as_array().expect("dataProperties");
    decls.iter().find(|d| d["name"] == name).unwrap_or_else(|| panic!("no {name}: {body}"))["acl"].clone()
}

fn none_failed(failed: Vec<String>) {
    assert!(failed.is_empty(), "{} failed:\n{}", failed.len(), failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_matcher_or_an_empty_list_is_refused_and_stores_nothing() {
    let cases: [(Value, &str); 9] = [
        (json!(["rol:admin"]), "rol:admin"),
        (json!(["public", "Owner"]), "Owner"),
        (json!(["claim:x"]), "claim:x"),
        (json!(["prop:$x"]), "prop:$x"),
        (json!(["sub:"]), "sub:"),
        (json!(["role:  "]), "role:"),
        (json!(["claim:=v"]), "claim:=v"),
        (json!(["rol\n:x"]), r"rol\n:x"),
        (json!([]), ""),
    ];
    let mut failed = Vec::new();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy().await;
        let base = json!({"dataProperties": [{"name": "p", "acl": {"read": ["sub:a"], "write": ["owner"]}}]});
        let base = base.to_string();
        for key in ["read", "write"] {
            for (list, named) in &cases {
                let r = fx.put(&base).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] setup: {}", r.text);
                let before = (fx.get().await, fx.stored());
                let mut acl = serde_json::Map::new();
                acl.insert(key.to_string(), list.clone());
                let body = json!({"dataProperties": [{"name": "fresh"}, {"name": "p", "acl": acl}]});
                let r = fx.put(&body.to_string()).await;
                let action = format!("acl.{key}");
                let case = format!("[{n}] {action} {list}");
                let detail = serde_json::from_str::<Value>(&r.text)
                    .ok()
                    .and_then(|v| v["detail"].as_str().map(str::to_string))
                    .unwrap_or_default();
                if r.status != StatusCode::BAD_REQUEST
                    || !r.text.contains("invalid-input")
                    || !detail.contains("'p'")
                    || !detail.contains(&action)
                    || !detail.contains(named)
                    || detail.contains(char::is_control)
                {
                    failed.push(format!("{case}: want 400 invalid-input, got {} {}", r.status, r.text));
                }
                let after = (fx.get().await, fx.stored());
                if (&after.0.text, &after.0.etag, &after.1) != (&before.0.text, &before.0.etag, &before.1) {
                    failed.push(format!("{case}: the declarations changed to {}", after.0.text));
                }
            }
        }
        // `readers:` keeps its own message.
        let before = fx.stored();
        for key in ["read", "write"] {
            let body = format!(r#"{{"dataProperties":[{{"name":"p","acl":{{"{key}":["readers:a/b"]}}}}]}}"#);
            let r = fx.put(&body).await;
            let want = "property 'p': readers: matchers apply only to verb policy, not property ACLs";
            assert!(r.status == StatusCode::BAD_REQUEST && r.text.contains(want), "[{n}] {key}: {}", r.text);
        }
        assert_eq!(fx.stored(), before, "[{n}] readers: stored something");
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_props_shows_a_stored_matcher_the_host_does_not_know() {
    let mut failed = Vec::new();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let decls = json!([
            decl("mixed", json!({"read": ["sub:a", "rol:admin"], "write": ["owner", "readers:a/b"]})),
            decl("only", json!({"read": ["rol:admin"], "write": ["claim:x"]})),
            decl("empty", json!({"read": [], "write": []})),
            {"name": "absent", "scope": "instance"},
        ]);
        let fx = seeded(backend, dir.path(), decls).await;
        let body = fx.get().await.text;
        let default = json!({"read": ["public"], "write": ["owner"]});
        for (name, want) in [
            ("mixed", json!({"read": ["sub:a", "rol:admin"], "write": ["owner", "readers:a/b"]})),
            ("only", json!({"read": ["rol:admin"], "write": ["claim:x"]})),
            ("empty", default.clone()),
            ("absent", default.clone()),
        ] {
            let got = acl_of(&body, name);
            if got != want {
                failed.push(format!("[{n}] {name}: want {want}, got {got}"));
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_valid_get_props_answer_sent_back_changes_nothing() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy().await;
        let body = json!({"dataProperties": [
            {"name": "all", "acl": {"read": KNOWN, "write": KNOWN}},
            {"name": "none"},
            {"name": "no-members", "acl": {}},
            {"name": "read-only", "acl": {"read": ["sub:a"]}},
            {"name": "write-only", "acl": {"write": ["sub:a"]}},
        ]});
        let r = fx.put(&body.to_string()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let first = fx.get().await;
        for (name, read, write) in [
            ("all", json!(KNOWN), json!(KNOWN)),
            ("none", json!(["public"]), json!(["owner"])),
            ("no-members", json!(["public"]), json!(["owner"])),
            ("read-only", json!(["sub:a"]), json!(["owner"])),
            ("write-only", json!(["public"]), json!(["sub:a"])),
        ] {
            assert_eq!(acl_of(&first.text, name), json!({"read": read, "write": write}), "[{n}] {name}");
        }
        let r = fx.put(&first.text).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] sent back: {}", r.text);
        let second = fx.get().await;
        assert_eq!(second.text, first.text, "[{n}] the body changed");
        assert_eq!(second.etag, first.etag, "[{n}] the ETag changed");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_get_props_answer_holding_an_unknown_matcher_is_refused_when_sent_back() {
    let mut failed = Vec::new();
    for backend in Backend::ALL {
        for (label, acl) in [
            ("unknown in read", json!({"read": ["rol:admin"], "write": ["owner"]})),
            ("unknown in write", json!({"read": ["public"], "write": ["owner", "rol:admin"]})),
            ("readers: in read", json!({"read": ["readers:a/b"], "write": ["owner"]})),
        ] {
            let case = format!("[{}] {label}", backend.name());
            let dir = tempfile::tempdir().unwrap();
            let fx = seeded(backend, dir.path(), json!([decl("p", acl)])).await;
            let before = fx.stored();
            let answer = fx.get().await;
            let r = fx.put(&answer.text).await;
            if r.status != StatusCode::BAD_REQUEST || !r.text.contains("invalid-input") {
                failed.push(format!("{case}: want 400 invalid-input, got {} {}", r.status, r.text));
            }
            let after = fx.stored();
            if after != before {
                failed.push(format!("{case}: the record changed, {before} -> {after}"));
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conditional_put_is_judged_on_the_tag_first_and_then_on_its_matchers() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx =
            seeded(backend, dir.path(), json!([decl("p", json!({"read": ["rol:admin"], "write": ["owner"]}))])).await;
        let shown = fx.get().await;
        let tag = shown.etag.clone().expect("a tag");
        let before = fx.stored();
        let r = fx.put_if(&tag, &shown.text).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] the current tag: {}", r.text);
        let r = fx.put_if("\"stale\"", &shown.text).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] a stale tag: {}", r.text);
        assert_eq!(fx.stored(), before, "[{n}] a refused write stored something");
        let good = json!({"dataProperties": [{"name": "p", "acl": {"read": ["role:admin"]}}]}).to_string();
        let r = fx.put_if(&tag, &good).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] the corrected declaration: {}", r.text);
        assert_eq!(r.etag, fx.get().await.etag, "[{n}] the write and the next read give one tag");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_declarations_of_a_verb_show_an_unknown_stored_matcher() {
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx =
            seeded(backend, dir.path(), json!([decl("p", json!({"read": ["rol:admin"], "write": ["owner"]}))])).await;
        assert!(fx.get().await.text.contains("rol:admin"), "[{n}] the control");
        for uri in [format!("/act/{VERB}/meta"), format!("/act/{VERB}/policy"), "/.well-known/restact".to_string()] {
            let r = fx.call("GET", &uri, "application/json", Vec::new()).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {uri}: {}", r.text);
            assert!(!r.text.contains("rol:admin"), "[{n}] {uri} shows the stored word");
        }
    }
}
