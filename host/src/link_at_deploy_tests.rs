//! restact#625: a component is accepted at deploy (`POST /v1/modules`, `PUT <verb>/code`) and at
//! script-runner registration only if it links against the host's world. A component that does not
//! is refused with `400 invalid-component` whose detail names the unresolved import; nothing is
//! stored and nothing is indexed.
//!
//! Every fixture imports only names under an allowed prefix, so it passes the prefix allow-list
//! (`check_imports`) today and is stored with a `201`; the refusal has to come from linking.
//! Each rule runs on both executor backends (in-process, and the process-isolation executor that
//! wraps it) and, over HTTP, on the Mem and Fs stores (PostgreSQL too under `--features postgres`).
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd link_at_deploy -- --test-threads=2`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::executors::Executor;
use crate::grants_tests::{backends_exclusive, token, SECRET};
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store};
use crate::wasm_exec::{DeployError, DeployOptions, Limits, VerbKind, WasmtimeExecutor};
use crate::AppState;

// ---- fixtures (all built from WAT, like the other deploy tests) ----------------------------

/// An allowed interface, with a function the host does not define.
const UNKNOWN_FUNCTION_IN_ALLOWED_INTERFACE: &str =
    r#"(component (import "rest-act:plugin/host@0.1.0" (instance (export "no-such-fn" (func)))))"#;

/// The host's real `log`, imported with a signature the host's `log` does not have.
const WRONG_SIGNATURE: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance (export "log" (func (param "x" u32))))))"#;

/// An interface under the allowed prefix that the host does not provide at all.
const UNKNOWN_INTERFACE_UNDER_ALLOWED_PREFIX: &str =
    r#"(component (import "rest-act:plugin/no-such-interface@0.1.0" (instance)))"#;

/// Imports the host does provide (empty instance types are satisfied by any definition), across
/// the base world and the object/compose supersets. Must still deploy.
const WELL_FORMED_BASE: &str = r#"(component (import "rest-act:plugin/host@0.1.0" (instance)))"#;
const WELL_FORMED_PLUGIN_OBJECT: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance))
  (import "rest-act:plugin/object@0.1.0" (instance))
  (import "rest-act:plugin/identity@0.1.0" (instance)))"#;
const WELL_FORMED_PLUGIN_OBJECT_COMPOSE: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance))
  (import "rest-act:plugin/compose@0.1.0" (instance))
  (import "rest-act:plugin/object@0.1.0" (instance))
  (import "rest-act:plugin/identity@0.1.0" (instance)))"#;

/// A camelCase verb name per world (verb names must be camelCase identifiers).
fn verb_name(world: &str) -> &'static str {
    match world {
        "plugin" => "okBase",
        "plugin-object" => "okObject",
        _ => "okObjectCompose",
    }
}

fn wasm(wat_src: &str) -> Vec<u8> {
    wat::parse_str(wat_src).expect("fixture is valid WAT")
}

/// (fixture, token that must appear in the refusal naming the unresolved import)
fn unlinkable() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    vec![
        ("unknown function in an allowed interface", wasm(UNKNOWN_FUNCTION_IN_ALLOWED_INTERFACE), "rest-act:plugin/host"),
        ("wrong signature", wasm(WRONG_SIGNATURE), "rest-act:plugin/host"),
        ("unknown interface under an allowed prefix", wasm(UNKNOWN_INTERFACE_UNDER_ALLOWED_PREFIX), "rest-act:plugin/no-such-interface"),
    ]
}

fn opts(kind: VerbKind, grant_compose: bool, grant_data: bool) -> DeployOptions {
    DeployOptions {
        kind,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose,
        grant_data,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

/// Both executor backends over `store`: (name, executor, keep-alive tempdir).
fn executors(store: Arc<dyn Store>) -> Vec<(&'static str, Arc<dyn Executor>, Option<tempfile::TempDir>)> {
    let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let dir = tempfile::tempdir().expect("tempdir");
    let inner = WasmtimeExecutor::new(store).expect("executor");
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
    // The worker opens the data directory as its own store, which needs the server's key.
    FsStore::open(dir.path()).expect("worker store").page_token_key(&[7u8; 32]).expect("page-token key");
    // A worker spawn must run the real host binary, not the libtest harness.
    pe.set_exe(crate::delegation_stamp_tests::host_binary().expect("restactd binary"));
    let process: Arc<dyn Executor> = Arc::new(pe);
    vec![("in-process", inproc, None), ("process-isolation", process, Some(dir))]
}

fn assert_names(detail: &str, needle: &str, ctx: &str) {
    assert!(detail.contains(needle), "{ctx}: the refusal must name the unresolved import `{needle}`, got: {detail}");
}

// ---- executor level, both backends ----------------------------------------------------------

#[test]
fn deploy_refuses_a_component_that_does_not_link_and_stores_and_indexes_nothing() {
    for (case, bytes, names) in unlinkable() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{case}");
            let route = "link:probe";
            match exec.deploy(route, &bytes, opts(VerbKind::Function, false, false)) {
                Err(DeployError::InvalidComponent(m)) => assert_names(&m, names, &ctx),
                Err(other) => panic!("{ctx}: expected InvalidComponent naming the import, got {other:?}"),
                Ok(_) => panic!("{ctx}: a component that does not link must be refused at deploy"),
            }
            assert!(store.deployments().unwrap().is_empty(), "{ctx}: no deployment record may be stored");
            assert!(exec.resolve_kind(route).is_none(), "{ctx}: the verb must not be indexed");
            assert!(exec.descriptors().iter().all(|d| !d.route.contains("link:probe")), "{ctx}: absent from discovery");
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.get_blob(&sha).unwrap().is_none(), "{ctx}: the component bytes must not be stored");
        }
    }
}

#[test]
fn deploy_accepts_well_formed_components_of_every_world() {
    for (world, src, grant_compose, grant_data) in [
        ("plugin", WELL_FORMED_BASE, false, false),
        ("plugin-object", WELL_FORMED_PLUGIN_OBJECT, false, true),
        ("plugin-object-compose", WELL_FORMED_PLUGIN_OBJECT_COMPOSE, true, true),
    ] {
        let bytes = wasm(src);
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{world}");
            let route = format!("link:{}", verb_name(world));
            if let Err(e) = exec.deploy(&route, &bytes, opts(VerbKind::Action, grant_compose, grant_data)) {
                panic!("{ctx}: a well-formed component must still deploy, got {e:?}");
            }
            assert!(exec.resolve_kind(&route).is_some(), "{ctx}: indexed");
        }
    }
}

fn js_runner_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

#[test]
fn runner_registration_refuses_a_component_that_does_not_link() {
    for (case, bytes, names) in unlinkable() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{case}");
            match exec.register_script_runtime("text/javascript", &bytes) {
                Err(DeployError::InvalidComponent(m)) => assert_names(&m, names, &ctx),
                Err(other) => panic!("{ctx}: expected InvalidComponent naming the import, got {other:?}"),
                Ok(sha) => panic!("{ctx}: a runner that does not link must be refused, registered as {sha}"),
            }
            assert!(
                !exec.script_languages().iter().any(|l| l == "text/javascript"),
                "{ctx}: the language must not be advertised"
            );
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.get_blob(&sha).unwrap().is_none(), "{ctx}: the runner bytes must not be stored");
        }
    }
}

#[test]
fn runner_registration_still_accepts_the_real_js_runner() {
    let path = js_runner_path();
    if !path.exists() {
        assert_ne!(std::env::var("RESTACT_REQUIRE_JS").as_deref(), Ok("1"), "RESTACT_REQUIRE_JS=1 but js-runner.wasm unavailable");
        eprintln!("  (skip) js-runner.wasm unavailable");
        return;
    }
    let bytes = std::fs::read(path).unwrap();
    for (backend, exec, _keep) in executors(Arc::new(MemStore::new())) {
        exec.register_script_runtime("text/javascript", &bytes)
            .unwrap_or_else(|e| panic!("{backend}: the shipped runner links and must register: {e:?}"));
        assert!(exec.script_languages().iter().any(|l| l == "text/javascript"), "{backend}");
    }
}

// ---- HTTP level, both executors x each store ------------------------------------------------

fn state_with(store: Arc<dyn Store>, exec: Arc<dyn Executor>) -> Arc<AppState> {
    let st = crate::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

async fn req(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, body: Option<&[u8]>) -> (StatusCode, Value, String) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if body.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/wasm");
    }
    let r = b.body(Body::from(body.map(<[u8]>::to_vec).unwrap_or_default())).unwrap();
    let resp = crate::grants::test_router(st).oneshot(r).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

/// Every (store backend, executor backend) pair as a ready state.
type StateCell = (String, Arc<AppState>, Arc<dyn Store>, Vec<Box<dyn std::any::Any>>);

fn states() -> Vec<StateCell> {
    let mut out = Vec::new();
    for be in backends_exclusive() {
        be.store.wipe_all().expect("a shared PostgreSQL database starts empty");
        for (name, exec, keep) in executors(be.store.clone()) {
            let st = state_with(be.store.clone(), exec);
            out.push((format!("{}/{name}", be.name), st, be.store.clone(), vec![Box::new(keep) as Box<dyn std::any::Any>]));
        }
        // The backend (its tempdir, and the exclusive hold on a shared PostgreSQL database) lives
        // as long as the last of its states.
        if let Some(last) = out.last_mut() {
            last.3.push(Box::new(be));
        }
    }
    out
}

#[tokio::test]
async fn http_deploy_refuses_a_component_that_does_not_link_with_invalid_component() {
    let alice = token("alice");
    for (ctx0, st, store, _keep) in states() {
        for (case, bytes, names) in unlinkable() {
            let ctx = format!("{ctx0}/{case}");
            let (s, body, text) =
                req(&st, "POST", "/v1/modules?verb=link:probe&kind=function&wall_ms=30000", Some(&alice), Some(&bytes)).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "invalid-component", "{ctx}: {text}");
            assert_names(&text, names, &ctx);

            assert!(store.deployments().unwrap().is_empty(), "{ctx}: nothing stored");
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.get_blob(&sha).unwrap().is_none(), "{ctx}: the bytes are not stored");

            let (s, _, text) = req(&st, "GET", "/v1/link:probe", Some(&alice), None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{ctx}: the refused verb must not resolve: {text}");
            let (s, _, disc) = req(&st, "GET", "/.well-known/restact", None, None).await;
            assert_eq!(s, StatusCode::OK, "{ctx}");
            assert!(!disc.contains("link:probe"), "{ctx}: absent from discovery");
        }
    }
}

#[tokio::test]
async fn http_code_replace_refuses_a_component_that_does_not_link_and_keeps_the_deployed_code() {
    let alice = token("alice");
    let good = wasm("(component)");
    let good_sha = crate::store::sha256_hex(&good);
    for (ctx0, st, store, _keep) in states() {
        let (s, _, text) = req(&st, "POST", "/v1/modules?verb=link:keep&kind=function&wall_ms=30000", Some(&alice), Some(&good)).await;
        assert_eq!(s, StatusCode::CREATED, "{ctx0}: {text}");
        for (case, bytes, names) in unlinkable() {
            let ctx = format!("{ctx0}/{case}");
            let (s, body, text) = req(&st, "PUT", "/v1/link:keep/code", Some(&alice), Some(&bytes)).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "invalid-component", "{ctx}: {text}");
            assert_names(&text, names, &ctx);
            let recs = store.deployments().unwrap();
            assert_eq!(recs.len(), 1, "{ctx}");
            assert_eq!(recs[0].sha256, good_sha, "{ctx}: the previously deployed code is untouched");
            assert!(store.get_blob(&crate::store::sha256_hex(&bytes)).unwrap().is_none(), "{ctx}: refused bytes not stored");
        }
    }
}

#[tokio::test]
async fn http_deploy_still_accepts_well_formed_components_of_every_world() {
    let alice = token("alice");
    for (ctx0, st, _store, _keep) in states() {
        for (world, src, q) in [
            ("plugin", WELL_FORMED_BASE, ""),
            ("plugin-object", WELL_FORMED_PLUGIN_OBJECT, ""),
            ("plugin-object-compose", WELL_FORMED_PLUGIN_OBJECT_COMPOSE, ""),
        ] {
            let (s, _, text) = req(
                &st,
                "POST",
                &format!("/v1/modules?verb=link:{}&kind=action&wall_ms=30000{q}", verb_name(world)),
                Some(&alice),
                Some(&wasm(src)),
            )
            .await;
            assert_eq!(s, StatusCode::CREATED, "{ctx0}/{world}: {text}");
        }
    }
}
