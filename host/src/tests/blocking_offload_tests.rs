//! Store reads made while answering `/mcp` `list_objects`, `get_object` and `list_verbs`,
//! `GET /.well-known/restact` and `GET /openapi.json` must run on the blocking pool, never on a
//! Tokio runtime worker: on PostgreSQL every store call parks its calling thread, so a few
//! concurrent anonymous requests would otherwise stall every route on the listener.
//!
//! Each test runs on a `current_thread` runtime, so the test thread is the only runtime worker.
//! A recording store notes the thread of every read; each cell asserts the reads happened (so a
//! later route or name change breaks it loudly) and that none ran on the runtime thread.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;
use std::thread::ThreadId;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::wasm_exec::{registrant_principal, DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const PROTOCOL: &str = "2025-11-25";

/// A host whose store records read threads. A deployed verb is executable only through
/// `readers:acl`, so deciding whether an anonymous caller may see it reads the store.
fn state() -> (Arc<AppState>, Arc<FaultStore>) {
    let store = FaultStore::new(Arc::new(MemStore::new()) as Arc<dyn Store>);
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let alice = registrant_principal("alice");
    exec.object_put("acl", &alice, std::collections::BTreeMap::from([("k".to_string(), Value::from("v"))]), None)
        .expect("seed acl object");
    let doc = std::collections::BTreeMap::from([
        ("k".to_string(), Value::from("v")),
        ("$policy".to_string(), Value::from(r#"{"read":["public"]}"#)),
    ]);
    exec.object_put("doc", &alice, doc, None).expect("seed doc object");
    let policy = Policy {
        owner: "alice".into(),
        read: vec![Subject::parse_verb("owner")],
        execute: vec![Subject::parse_verb("readers:acl")],
        write: vec![Subject::parse_verb("owner")],
    };
    let opts = DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy,
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    };
    exec.deploy("gate:run", &crate::tests::link_at_deploy_tests::verb_component(""), opts).expect("deploy gate:run");
    let state = crate::tests::http_tests::with_mcp_enabled(crate::tests::http_tests::mk_state(
        Arc::new(exec),
        None,
        Default::default(),
    ));
    (state, store)
}

async fn send(state: &Arc<AppState>, req: Request<Body>) -> (StatusCode, Value) {
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn tool(state: &Arc<AppState>, name: &str, arguments: Value) -> Value {
    let body =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", PROTOCOL)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let (status, v) = send(state, req).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["error"].is_null(), "{v}");
    v
}

async fn get(state: &Arc<AppState>, uri: &str) -> Value {
    let req = Request::builder().method("GET").uri(uri).header(header::HOST, "localhost").body(Body::empty()).unwrap();
    let (status, v) = send(state, req).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v
}

/// Assert at least one recorded read matches `wanted` (the intercept fired) and none ran on `rt`.
fn assert_off_runtime(store: &FaultStore, rt: ThreadId, what: &str, wanted: impl Fn(&str, &str) -> bool) {
    let reads = store.recorded_reads();
    assert!(
        reads.iter().any(|(op, path, _)| wanted(op, path)),
        "{what}: expected a matching store read to be recorded, got {reads:?}"
    );
    let on_rt: Vec<_> = reads.iter().filter(|(_, _, t)| *t == rt).map(|(op, p, _)| format!("{op}({p})")).collect();
    assert!(on_rt.is_empty(), "{what}: store reads ran on the runtime thread: {on_rt:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_list_objects_reads_the_store_off_the_runtime_thread() {
    let (state, store) = state();
    store.record_reads();
    let v = tool(&state, "list_objects", json!({})).await;
    assert!(v["result"]["structuredContent"]["objects"].is_array(), "{v}");
    assert_off_runtime(&store, std::thread::current().id(), "list_objects", |op, _| op == "query");
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_get_object_reads_the_store_off_the_runtime_thread() {
    let (state, store) = state();
    store.record_reads();
    let v = tool(&state, "get_object", json!({"path": "doc"})).await;
    assert!(v["result"]["isError"].as_bool() != Some(true), "{v}");
    assert_off_runtime(&store, std::thread::current().id(), "get_object", |op, p| op == "get_attrs" && p == "doc");
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_list_verbs_reads_the_store_off_the_runtime_thread() {
    let (state, store) = state();
    store.record_reads();
    let v = tool(&state, "list_verbs", json!({})).await;
    assert!(v["result"]["structuredContent"]["verbs"].is_array(), "{v}");
    assert_off_runtime(&store, std::thread::current().id(), "list_verbs", |op, p| op == "get_attrs" && p == "acl");
}

#[tokio::test(flavor = "current_thread")]
async fn discovery_reads_the_store_off_the_runtime_thread() {
    let (state, store) = state();
    store.record_reads();
    let v = get(&state, "/.well-known/restact").await;
    assert!(v["verbs"].is_array(), "{v}");
    assert_off_runtime(&store, std::thread::current().id(), "discovery", |op, p| op == "get_attrs" && p == "acl");
}

#[tokio::test(flavor = "current_thread")]
async fn openapi_reads_the_store_off_the_runtime_thread() {
    let (state, store) = state();
    store.record_reads();
    let v = get(&state, "/openapi.json").await;
    assert!(v["paths"].is_object(), "{v}");
    assert_off_runtime(&store, std::thread::current().id(), "openapi", |op, p| op == "get_attrs" && p == "acl");
}

/// A secrets backend that holds nothing: the pipeline refuses before it needs a key.
pub(super) struct NoSecrets;

impl crate::secrets::SecretsBackend for NoSecrets {
    fn put(&self, _: &str, _: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Err(std::io::Error::other("read-only"))
    }
    fn meta(&self, _: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn resolve(&self, _: &str, _version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "empty (blocking offload tests)"
    }
}

/// The webhook pipeline's execute check runs before the signature check, so an anonymous unsigned
/// POST reaches it; a `readers:` matcher there must read the store off the runtime thread.
#[tokio::test(flavor = "current_thread")]
async fn webhook_execute_policy_reads_the_store_off_the_runtime_thread() {
    let store = FaultStore::new(Arc::new(MemStore::new()) as Arc<dyn Store>);
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let alice = registrant_principal("alice");
    exec.object_put("acl", &alice, std::collections::BTreeMap::from([("k".to_string(), Value::from("v"))]), None)
        .expect("seed acl object");
    let opts = DeployOptions {
        http: Some(crate::http_verb::HttpDecl {
            verify: Some(crate::http_verb::VerifyDecl {
                scheme: "github".into(),
                secret: "ws/1/secrets/k".into(),
                accepted_by: "alice".into(),
            }),
            ..Default::default()
        }),
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy {
            owner: "alice".into(),
            read: vec![Subject::parse_verb("owner")],
            // Deploy demands `public`; `readers:acl` listed first is evaluated before it admits the caller.
            execute: vec![Subject::parse_verb("readers:acl"), Subject::parse_verb("public")],
            write: vec![Subject::parse_verb("owner")],
        },
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    };
    exec.deploy("hook:recv", &crate::tests::link_at_deploy_tests::verb_component(""), opts).expect("deploy hook:recv");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], true));
    st.webhook_keys =
        Some(crate::http_verb::webhook::keys::KeyCache::new(Arc::new(NoSecrets), Arc::new(crate::quota::InstantClock)));
    let st = Arc::new(st);
    assert!(matches!(crate::invoke::verify_gate(&st, "hook:recv"), Ok(Some(_))), "setup: the verb is verify-gated");

    store.record_reads();
    let req = Request::builder()
        .method("POST")
        .uri("/act/hook:recv")
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let (status, v) = send(&st, req).await;
    assert!(!status.is_server_error(), "{status} {v}");
    assert_off_runtime(&store, std::thread::current().id(), "webhook execute policy", |op, p| {
        op == "get_attrs" && p == "acl"
    });
}
