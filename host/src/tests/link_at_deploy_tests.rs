//! restact#625: a component is accepted at deploy (`POST /act/modules`, `PUT <verb>/code`) and at
//! script-runner registration only if it links against the host's world. A component importing
//! something the host does not provide is refused with `403 disallowed-import` naming the import; a
//! component that links but lacks the world's `invoke` export is refused with `400
//! invalid-component` naming the export. Nothing is stored and nothing is indexed.
//!
//! Every import fixture names only interfaces under an allowed prefix, so it passes the prefix
//! allow-list (`check_imports`); the refusal has to come from linking.
//! Each rule runs on both executor backends (in-process, and the process-isolation executor that
//! wraps it) and, over HTTP, on the Mem and Fs stores (PostgreSQL too under `--features postgres`).
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd link_at_deploy -- --test-threads=2`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::tests::BlobUnbounded;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{DeployError, DeployOptions, Limits, VerbKind, WasmtimeExecutor, HOST_INTERFACES};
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
const WELL_FORMED_BASE: &str = r#"(component (import "rest-act:plugin/host@0.1.0" (instance))"#;
const WELL_FORMED_PLUGIN_OBJECT: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance))
  (import "rest-act:plugin/object@0.1.0" (instance))
  (import "rest-act:plugin/identity@0.1.0" (instance))"#;
const WELL_FORMED_PLUGIN_OBJECT_COMPOSE: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance))
  (import "rest-act:plugin/compose@0.1.0" (instance))
  (import "rest-act:plugin/object@0.1.0" (instance))
  (import "rest-act:plugin/identity@0.1.0" (instance))"#;

/// A fixture opened with `(component ...` and closed here, with the `invoke` export added.
fn with_invoke(open: &str) -> Vec<u8> {
    wasm(&format!("{open}{INVOKE_EXPORT})"))
}

/// A valid verb component: `extra` (imports, a core module) plus the world's `invoke` export.
/// The fixture for any test that needs a deploy to succeed.
pub(crate) fn verb_component(extra: &str) -> Vec<u8> {
    wasm(&format!("(component {extra}{INVOKE_EXPORT})"))
}

/// A component that links (it imports a real host interface) but exports nothing.
const NO_EXPORT: &str = r#"(component (import "rest-act:plugin/host@0.1.0" (instance)))"#;
/// Exports a function, but not the world's `invoke`.
const WRONG_EXPORT_NAME: &str = r#"(component
  (core module $m (func (export "run")))
  (core instance $i (instantiate $m))
  (func (export "run") (canon lift (core func $i "run"))))"#;
/// Exports `invoke` with the wrong signature.
const WRONG_EXPORT_TYPE: &str = r#"(component
  (core module $m (func (export "invoke")))
  (core instance $i (instantiate $m))
  (func (export "invoke") (canon lift (core func $i "invoke"))))"#;

/// (fixture, token that must appear in the refusal naming the missing export)
fn missing_export() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    vec![
        ("exports nothing", wasm(NO_EXPORT), "invoke"),
        ("exports another function", wasm(WRONG_EXPORT_NAME), "invoke"),
        ("exports invoke with the wrong signature", wasm(WRONG_EXPORT_TYPE), "invoke"),
    ]
}

/// Two plugin imports, only the second of which the host fails to provide.
const SECOND_IMPORT_UNPROVIDED: &str = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance))
  (import "rest-act:plugin/identity@0.1.0" (instance (export "no-such-fn" (func)))))"#;

fn the_refusal_names_the_import_the_linker_rejected_not_an_earlier_one() {
    let bytes = wasm(SECOND_IMPORT_UNPROVIDED);
    for (backend, exec, _keep) in executors(Arc::new(MemStore::new())) {
        match exec.deploy("link:second", &bytes, opts(VerbKind::Function, false, false)) {
            Err(DeployError::DisallowedImport(m)) => {
                assert!(m.contains("rest-act:plugin/identity"), "{backend}: {m}");
                assert!(!m.contains("rest-act:plugin/host"), "{backend}: named the wrong interface: {m}");
                assert!(m.contains("no-such-fn"), "{backend}: names the function: {m}");
            }
            Err(other) => panic!("{backend}: expected DisallowedImport, got {other:?}"),
            Ok(_) => panic!("{backend}: must be refused"),
        }
    }
}

/// A short alphanumeric tag, unique per call: object names carry it so concurrent tests that
/// share one PostgreSQL database never see each other's routes.
fn tag() -> String {
    uniq("lk").chars().filter(char::is_ascii_alphanumeric).collect()
}

/// The world's `invoke` export, lifted from a trivial core module.
pub(crate) const INVOKE_EXPORT: &str = r#"
  (core module $m
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))"#;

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
        (
            "unknown function in an allowed interface",
            wasm(UNKNOWN_FUNCTION_IN_ALLOWED_INTERFACE),
            "rest-act:plugin/host",
        ),
        ("wrong signature", wasm(WRONG_SIGNATURE), "rest-act:plugin/host"),
        (
            "unknown interface under an allowed prefix",
            wasm(UNKNOWN_INTERFACE_UNDER_ALLOWED_PREFIX),
            "rest-act:plugin/no-such-interface",
        ),
    ]
}

pub(crate) fn opts(kind: VerbKind, grant_compose: bool, grant_data: bool) -> DeployOptions {
    DeployOptions {
        http: None,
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
        requires: Vec::new(),
        schemas: Default::default(),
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
    pe.set_confinement(None);
    // The worker opens the data directory as its own store, which needs the server's key.
    FsStore::open(crate::store::fs_store_root(dir.path()))
        .expect("worker store")
        .page_token_key(&[7u8; 32])
        .expect("page-token key");
    // An unknown route is answered by a worker, which must be the real host binary, not the libtest harness.
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    let process: Arc<dyn Executor> = Arc::new(pe);
    vec![("in-process", inproc, None), ("process-isolation", process, Some(dir))]
}

/// The import fixtures all fail the same way on every surface.
fn assert_import_refusal<T>(r: &Result<T, DeployError>, names: &str, ctx: &str) {
    match r {
        Err(DeployError::DisallowedImport(m)) => assert_names(m, names, ctx),
        Err(other) => panic!("{ctx}: expected DisallowedImport naming the import, got {other:?}"),
        Ok(_) => panic!("{ctx}: a component importing what the host does not provide must be refused"),
    }
}

fn assert_export_refusal<T>(r: &Result<T, DeployError>, names: &str, ctx: &str) {
    match r {
        Err(DeployError::InvalidComponent(m)) => assert_names(m, names, ctx),
        Err(other) => panic!("{ctx}: expected InvalidComponent naming the export, got {other:?}"),
        Ok(_) => panic!("{ctx}: a component without the world export must be refused"),
    }
}

fn assert_names(detail: &str, needle: &str, ctx: &str) {
    assert!(detail.contains(needle), "{ctx}: the refusal must name the unresolved import `{needle}`, got: {detail}");
}

// ---- executor level, both backends ----------------------------------------------------------

fn deploy_refuses_a_component_that_does_not_link_and_stores_and_indexes_nothing() {
    for (case, bytes, names) in unlinkable() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{case}");
            let route = "link:probe";
            assert_import_refusal(&exec.deploy(route, &bytes, opts(VerbKind::Function, false, false)), names, &ctx);
            assert!(store.deployments().unwrap().is_empty(), "{ctx}: no deployment record may be stored");
            assert!(exec.resolve_kind(route).is_none(), "{ctx}: the verb must not be indexed");
            assert!(exec.descriptors().iter().all(|d| !d.route.contains("link:probe")), "{ctx}: absent from discovery");
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.blob_unbounded(&sha).unwrap().is_none(), "{ctx}: the component bytes must not be stored");
        }
    }
}

fn deploy_refuses_a_component_without_the_world_export_and_stores_and_indexes_nothing() {
    for (case, bytes, names) in missing_export() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{case}");
            let route = "link:probe";
            assert_export_refusal(&exec.deploy(route, &bytes, opts(VerbKind::Function, false, false)), names, &ctx);
            assert!(store.deployments().unwrap().is_empty(), "{ctx}: no deployment record may be stored");
            assert!(exec.resolve_kind(route).is_none(), "{ctx}: the verb must not be indexed");
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.blob_unbounded(&sha).unwrap().is_none(), "{ctx}: the component bytes must not be stored");
        }
    }
}

fn deploy_accepts_well_formed_components_of_every_world() {
    for (world, open, grant_compose, grant_data) in [
        ("plugin", WELL_FORMED_BASE, false, false),
        ("plugin-object", WELL_FORMED_PLUGIN_OBJECT, false, true),
        ("plugin-object-compose", WELL_FORMED_PLUGIN_OBJECT_COMPOSE, true, true),
    ] {
        let bytes = with_invoke(open);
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
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn runner_registration_refuses_a_component_that_does_not_link() {
    for (case, bytes, names) in unlinkable() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{case}");
            assert_import_refusal(
                &exec.register_script_runtime("text/javascript", &bytes).map_err(|e| e.error),
                names,
                &ctx,
            );
            assert!(
                !exec.script_languages().iter().any(|l| l == "text/javascript"),
                "{ctx}: the language must not be advertised"
            );
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.blob_unbounded(&sha).unwrap().is_none(), "{ctx}: the runner bytes must not be stored");
        }
    }
}

fn runner_registration_refuses_a_component_without_the_world_export() {
    for (case, bytes, names) in missing_export() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        for (backend, exec, _keep) in executors(store.clone()) {
            let ctx = format!("{backend}/{case}");
            assert_export_refusal(
                &exec.register_script_runtime("text/javascript", &bytes).map_err(|e| e.error),
                names,
                &ctx,
            );
            assert!(!exec.script_languages().iter().any(|l| l == "text/javascript"), "{ctx}: not advertised");
        }
    }
}

fn runner_registration_still_accepts_the_real_js_runner() {
    let path = js_runner_path();
    if !path.exists() {
        assert_ne!(
            std::env::var("RESTACT_REQUIRE_JS").as_deref(),
            Ok("1"),
            "RESTACT_REQUIRE_JS=1 but js-runner.wasm unavailable"
        );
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

/// `HOST_INTERFACES` is the set of interfaces the host defines under `rest-act:plugin/`; it must
/// be exactly the interfaces the WIT package declares.
fn host_interfaces_match_the_wit_package() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("wit");
    let mut declared: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("wit") {
            continue;
        }
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            if let Some(rest) = line.strip_prefix("interface ") {
                declared.push(rest.trim_end_matches(|c: char| c == '{' || c.is_whitespace()).to_string());
            }
        }
    }
    declared.sort();
    let mut pinned: Vec<String> = HOST_INTERFACES.iter().map(|s| s.to_string()).collect();
    pinned.sort();
    assert!(!declared.is_empty(), "no interfaces found under wit/");
    assert_eq!(pinned, declared, "HOST_INTERFACES must list exactly the interfaces declared in wit/*.wit");
}

// ---- HTTP level, both executors x each store ------------------------------------------------

fn state_with(store: Arc<dyn Store>, exec: Arc<dyn Executor>) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

async fn req(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    body: Option<&[u8]>,
) -> (StatusCode, Value, String) {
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

/// Every (store backend, executor backend) pair as a ready state. The PostgreSQL database is
/// shared with other tests, so nothing here empties it: each test names its own routes.
type StateCell = (String, Arc<AppState>, Arc<dyn Store>, Vec<Box<dyn std::any::Any>>);

fn states() -> Vec<StateCell> {
    let mut out = Vec::new();
    for be in backends() {
        for (name, exec, keep) in executors(be.store.clone()) {
            let st = state_with(be.store.clone(), exec);
            out.push((
                format!("{}/{name}", be.name),
                st,
                be.store.clone(),
                vec![Box::new(keep) as Box<dyn std::any::Any>],
            ));
        }
        // The backend (its tempdir, and the shared hold on a PostgreSQL database) lives as long
        // as the last of its states.
        if let Some(last) = out.last_mut() {
            last.3.push(Box::new(be));
        }
    }
    out
}

fn recorded(store: &Arc<dyn Store>, route: &str) -> Vec<crate::store::DeploymentRecord> {
    store.deployments().unwrap().into_iter().filter(|r| r.route == route).collect()
}

async fn http_deploy_refuses_a_component_that_does_not_link_with_disallowed_import() {
    let alice = token("alice");
    for (ctx0, st, store, _keep) in states() {
        for (case, bytes, names) in unlinkable() {
            let ctx = format!("{ctx0}/{case}");
            let route = format!("{}:probe", tag());
            let (s, body, text) = req(
                &st,
                "POST",
                &format!("/act/modules?verb={route}&kind=function&wall_ms=30000"),
                Some(&alice),
                Some(&bytes),
            )
            .await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "disallowed-import", "{ctx}: {text}");
            assert_names(&text, names, &ctx);

            assert!(recorded(&store, &route).is_empty(), "{ctx}: nothing stored");
            let sha = crate::store::sha256_hex(&bytes);
            assert!(store.blob_unbounded(&sha).unwrap().is_none(), "{ctx}: the bytes are not stored");

            let (s, _, text) = req(&st, "GET", &format!("/act/{route}"), Some(&alice), None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{ctx}: the refused verb must not resolve: {text}");
            let (s, _, disc) = req(&st, "GET", "/.well-known/restact", None, None).await;
            assert_eq!(s, StatusCode::OK, "{ctx}");
            assert!(!disc.contains(&route), "{ctx}: absent from discovery");
        }
    }
}

async fn http_deploy_refuses_a_component_without_the_world_export_with_invalid_component() {
    let alice = token("alice");
    for (ctx0, st, store, _keep) in states() {
        for (case, bytes, names) in missing_export() {
            let ctx = format!("{ctx0}/{case}");
            let route = format!("{}:probe", tag());
            let (s, body, text) = req(
                &st,
                "POST",
                &format!("/act/modules?verb={route}&kind=function&wall_ms=30000"),
                Some(&alice),
                Some(&bytes),
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "invalid-component", "{ctx}: {text}");
            assert_names(&text, names, &ctx);
            assert!(recorded(&store, &route).is_empty(), "{ctx}: nothing stored");
            assert!(
                store.blob_unbounded(&crate::store::sha256_hex(&bytes)).unwrap().is_none(),
                "{ctx}: the bytes are not stored"
            );
            let (s, _, text) = req(&st, "GET", &format!("/act/{route}"), Some(&alice), None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{ctx}: the refused verb must not resolve: {text}");
        }
    }
}

async fn http_code_replace_refuses_a_component_that_does_not_link_and_keeps_the_deployed_code() {
    let alice = token("alice");
    let good = with_invoke(WELL_FORMED_BASE);
    let good_sha = crate::store::sha256_hex(&good);
    for (ctx0, st, store, _keep) in states() {
        let route = format!("{}:keep", tag());
        let (s, _, text) = req(
            &st,
            "POST",
            &format!("/act/modules?verb={route}&kind=function&wall_ms=30000"),
            Some(&alice),
            Some(&good),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{ctx0}: {text}");
        let refused = unlinkable()
            .into_iter()
            .map(|c| (c, StatusCode::FORBIDDEN, "disallowed-import"))
            .chain(missing_export().into_iter().map(|c| (c, StatusCode::BAD_REQUEST, "invalid-component")));
        for ((case, bytes, names), status, code) in refused {
            let ctx = format!("{ctx0}/{case}");
            let (s, body, text) = req(&st, "PUT", &format!("/act/{route}/code"), Some(&alice), Some(&bytes)).await;
            assert_eq!(s, status, "{ctx}: {text}");
            assert_eq!(body["restact_code"], code, "{ctx}: {text}");
            assert_names(&text, names, &ctx);
            let recs = recorded(&store, &route);
            assert_eq!(recs.len(), 1, "{ctx}");
            assert_eq!(recs[0].sha256, good_sha, "{ctx}: the previously deployed code is untouched");
            assert!(
                store.blob_unbounded(&crate::store::sha256_hex(&bytes)).unwrap().is_none(),
                "{ctx}: refused bytes not stored"
            );
        }
    }
}

/// An import name holding an escape sequence, a bidi override and a newline around a visible word. No extern
/// name form admits these characters, so the parse refuses it and its text quotes the name.
const HOSTILE_IMPORT: &str = r#"(component (import "url=<\1b[31m\u{202e}EVIL\0a>" (instance)))"#;

/// The refusal detail, as a client sees it after JSON decoding, carries no character that can
/// repaint, reorder or split the text of whatever prints it.
fn assert_detail_is_clean(body: &Value, ctx: &str) {
    let detail = body["detail"].as_str().unwrap_or_else(|| panic!("{ctx}: no detail in {body}"));
    for c in detail.chars() {
        let cp = c as u32;
        let bad = c.is_control()
            || crate::invisible::is_format_char(c)
            || matches!(cp, 0x2060..=0x206F | 0xE0000..=0xE007F | 0x2028 | 0x2029);
        assert!(!bad, "{ctx}: U+{cp:04X} survived in {detail:?}");
    }
    assert!(detail.contains("EVIL"), "{ctx}: the import name stays readable: {detail:?}");
}

async fn http_deploy_refusal_of_a_hostile_import_name_is_clean_text() {
    let alice = token("alice");
    let bytes = wasm(HOSTILE_IMPORT);
    for (ctx, st, _store, _keep) in states() {
        let route = format!("{}:probe", tag());
        let (s, body, text) = req(
            &st,
            "POST",
            &format!("/act/modules?verb={route}&kind=function&wall_ms=30000"),
            Some(&alice),
            Some(&bytes),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{ctx}: {text}");
        assert_eq!(body["restact_code"], "invalid-component", "{ctx}: {text}");
        assert_detail_is_clean(&body, &ctx);
    }
}

async fn http_code_replace_refusal_of_a_hostile_import_name_is_clean_text() {
    let alice = token("alice");
    let good = with_invoke(WELL_FORMED_BASE);
    let bytes = wasm(HOSTILE_IMPORT);
    for (ctx, st, _store, _keep) in states() {
        let route = format!("{}:keep", tag());
        let (s, _, text) = req(
            &st,
            "POST",
            &format!("/act/modules?verb={route}&kind=function&wall_ms=30000"),
            Some(&alice),
            Some(&good),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{ctx}: {text}");
        let (s, body, text) = req(&st, "PUT", &format!("/act/{route}/code"), Some(&alice), Some(&bytes)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{ctx}: {text}");
        assert_eq!(body["restact_code"], "invalid-component", "{ctx}: {text}");
        assert_detail_is_clean(&body, &ctx);
    }
}

async fn http_deploy_still_accepts_well_formed_components_of_every_world() {
    let alice = token("alice");
    for (ctx0, st, _store, _keep) in states() {
        let obj = tag();
        for (world, open) in [
            ("plugin", WELL_FORMED_BASE),
            ("plugin-object", WELL_FORMED_PLUGIN_OBJECT),
            ("plugin-object-compose", WELL_FORMED_PLUGIN_OBJECT_COMPOSE),
        ] {
            let (s, _, text) = req(
                &st,
                "POST",
                &format!("/act/modules?verb={obj}:{}&kind=action&wall_ms=30000", verb_name(world)),
                Some(&alice),
                Some(&with_invoke(open)),
            )
            .await;
            assert_eq!(s, StatusCode::CREATED, "{ctx0}/{world}: {text}");
        }
    }
}

// ---- a function the host's world lacks, inside an interface it does define --------------------
// The refusal text a host without a component parser can reproduce from the function list: the import as
// declared (with its `@version`), then the first function of that instance type the host does not provide.

const MISSING_ONE: &str =
    r#"(component (import "rest-act:plugin/object@0.1.0" (instance (export "no-such-fn" (func)))))"#;
/// Two missing functions; the instance type declares `zz-late` before `aa-early`.
const MISSING_TWO_LATE_FIRST: &str = r#"(component (import "rest-act:plugin/object@0.1.0" (instance (export "zz-late" (func)) (export "aa-early" (func)))))"#;
/// The same two, declared the other way round.
const MISSING_TWO_EARLY_FIRST: &str = r#"(component (import "rest-act:plugin/object@0.1.0" (instance (export "aa-early" (func)) (export "zz-late" (func)))))"#;

/// Two imports, each missing a function. `object` is declared first and sorts after `compose`, so only
/// declaration order names it.
const OBJECT_DECLARED_BEFORE_COMPOSE: &str = r#"(component
  (import "rest-act:plugin/object@0.1.0" (instance (export "no-such-fn" (func))))
  (import "rest-act:plugin/compose@0.1.0" (instance (export "no-such-fn" (func)))))"#;
const COMPOSE_DECLARED_BEFORE_OBJECT: &str = r#"(component
  (import "rest-act:plugin/compose@0.1.0" (instance (export "no-such-fn" (func))))
  (import "rest-act:plugin/object@0.1.0" (instance (export "no-such-fn" (func)))))"#;

/// (fixture name, bytes, the `DeployError::DisallowedImport` text, the HTTP `detail`)
fn missing_function_cases() -> Vec<(&'static str, Vec<u8>, &'static str, &'static str)> {
    vec![
        (
            "one missing function",
            wasm(MISSING_ONE),
            "rest-act:plugin/object@0.1.0 (function 'no-such-fn')",
            "module imports forbidden interface 'rest-act:plugin/object@0.1.0 (function 'no-such-fn')'",
        ),
        (
            "two missing, the later-sorted declared first",
            wasm(MISSING_TWO_LATE_FIRST),
            "rest-act:plugin/object@0.1.0 (function 'zz-late')",
            "module imports forbidden interface 'rest-act:plugin/object@0.1.0 (function 'zz-late')'",
        ),
        (
            "two missing, the earlier-sorted declared first",
            wasm(MISSING_TWO_EARLY_FIRST),
            "rest-act:plugin/object@0.1.0 (function 'aa-early')",
            "module imports forbidden interface 'rest-act:plugin/object@0.1.0 (function 'aa-early')'",
        ),
        (
            "two imports each missing a function, object declared first",
            wasm(OBJECT_DECLARED_BEFORE_COMPOSE),
            "rest-act:plugin/object@0.1.0 (function 'no-such-fn')",
            "module imports forbidden interface 'rest-act:plugin/object@0.1.0 (function 'no-such-fn')'",
        ),
        (
            "two imports each missing a function, compose declared first",
            wasm(COMPOSE_DECLARED_BEFORE_OBJECT),
            "rest-act:plugin/compose@0.1.0 (function 'no-such-fn')",
            "module imports forbidden interface 'rest-act:plugin/compose@0.1.0 (function 'no-such-fn')'",
        ),
    ]
}

fn a_missing_function_is_named_with_its_import_and_the_first_one_declared_wins() {
    for (backend, exec, _keep) in executors(Arc::new(MemStore::new())) {
        for (case, bytes, want, _) in missing_function_cases() {
            match exec.deploy("link:fn", &bytes, opts(VerbKind::Function, false, false)) {
                Err(DeployError::DisallowedImport(m)) => assert_eq!(m, want, "{backend}/{case}"),
                Err(other) => panic!("{backend}/{case}: expected DisallowedImport, got {other:?}"),
                Ok(_) => panic!("{backend}/{case}: must be refused"),
            }
        }
    }
}

async fn http_deploy_of_a_missing_function_answers_403_disallowed_import_with_the_function_form() {
    let alice = token("alice");
    for (ctx0, st, store, _keep) in states() {
        for (case, bytes, _, detail) in missing_function_cases() {
            let ctx = format!("{ctx0}/{case}");
            let route = format!("{}:probe", tag());
            let (s, body, text) = req(
                &st,
                "POST",
                &format!("/act/modules?verb={route}&kind=function&wall_ms=30000"),
                Some(&alice),
                Some(&bytes),
            )
            .await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "disallowed-import", "{ctx}: {text}");
            assert_eq!(body["detail"], detail, "{ctx}: {text}");
            assert!(recorded(&store, &route).is_empty(), "{ctx}: nothing stored");
        }
    }
}

/// `api-root` is a function of `host`: a component that imports it from `request` is refused like any missing function.
/// The HTTP switch is on, else the `request` import itself would be refused and the case would prove nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_component_importing_request_api_root_is_403_disallowed_import_naming_it() {
    let importing = |func: &str| {
        verb_component(&format!(
            r#"(import "rest-act:plugin/request@0.1.0" (instance (export "{func}" (func (result string)))))"#
        ))
    };
    let alice = token("alice");
    for (ctx, st, store, _keep) in states() {
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&["x-a"], &[], false));
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        let deploy = |route: &str| format!("/act/modules?verb={route}&kind=function&http=true&wall_ms=30000");

        let control = format!("{}:probe", tag());
        let (s, _, text) = req(&st, "POST", &deploy(&control), Some(&alice), Some(&importing("method"))).await;
        assert_eq!(s, StatusCode::CREATED, "{ctx}: control, `request.method` still links: {text}");

        let route = format!("{}:probe", tag());
        let (s, body, text) = req(&st, "POST", &deploy(&route), Some(&alice), Some(&importing("api-root"))).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{ctx}: {text}");
        assert_eq!(body["restact_code"], "disallowed-import", "{ctx}: {text}");
        assert_names(&text, "rest-act:plugin/request@0.1.0 (function 'api-root')", &ctx);
        assert!(recorded(&store, &route).is_empty(), "{ctx}: nothing stored");
    }
}

#[test]
fn link_at_deploy_unit_and_runner_registration_cases() {
    crate::tests::test_support::run_cases!(
        the_refusal_names_the_import_the_linker_rejected_not_an_earlier_one,
        deploy_refuses_a_component_that_does_not_link_and_stores_and_indexes_nothing,
        deploy_refuses_a_component_without_the_world_export_and_stores_and_indexes_nothing,
        deploy_accepts_well_formed_components_of_every_world,
        runner_registration_refuses_a_component_that_does_not_link,
        runner_registration_refuses_a_component_without_the_world_export,
        runner_registration_still_accepts_the_real_js_runner,
        host_interfaces_match_the_wit_package,
        a_missing_function_is_named_with_its_import_and_the_first_one_declared_wins,
    );
}

#[test]
fn link_at_deploy_http_deploy_and_code_replace_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        http_deploy_refuses_a_component_that_does_not_link_with_disallowed_import,
        http_deploy_refuses_a_component_without_the_world_export_with_invalid_component,
        http_code_replace_refuses_a_component_that_does_not_link_and_keeps_the_deployed_code,
        http_deploy_refusal_of_a_hostile_import_name_is_clean_text,
        http_code_replace_refusal_of_a_hostile_import_name_is_clean_text,
        http_deploy_still_accepts_well_formed_components_of_every_world,
        http_deploy_of_a_missing_function_answers_403_disallowed_import_with_the_function_form,
    );
}
