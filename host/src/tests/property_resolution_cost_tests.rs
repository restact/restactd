//! What resolving data-property declarations costs on a registry holding many other verbs: a work count on
//! a data-plane read, and an ignored timing run. Counts and times, never access decisions.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::executors::ObjectRepr;
use crate::policy::{ObjectBinding, Policy, PropAcl, PropScope, PropertyDef, Subject};
use crate::registry::work;
use crate::store::{Attrs, MemStore, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

const FIELDS: usize = 20;
const OTHERS: usize = 1000;
const DECLARING: [&str; 2] = ["ws/{id}:decl", "ws/o1:decl2"];
const OWN: &str = "cost-owner";
const OBJECT: &str = "ws/o1";

fn field(i: usize) -> String {
    format!("f{i:02}")
}

fn values(v: &str) -> Attrs {
    (0..FIELDS).map(|i| (field(i), Value::from(v))).collect()
}

fn register(exec: &WasmtimeExecutor, route: &str, names: usize) {
    let mut spec = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous"));
    spec.data_properties = (0..names)
        .map(|i| PropertyDef {
            name: field(i),
            scope: PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        })
        .collect();
    exec.register_native_verb(route, spec, Arc::new(|_| Ok(Vec::new())));
}

/// `others` verbs that declare nothing, and `declarations` verbs that each declare every field at the
/// object's own level. The object holds every field.
fn world(others: usize, declarations: usize) -> (Arc<dyn Store>, Arc<WasmtimeExecutor>) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    for i in 0..others {
        register(&exec, &format!("other{i}/{{id}}:v"), 0);
    }
    for route in DECLARING.into_iter().take(declarations) {
        register(&exec, route, FIELDS);
    }
    let mut attrs = values("v");
    attrs.insert("$owner".to_string(), Value::from(OWN));
    store.put_attrs(OBJECT, &attrs).expect("seed");
    (store, exec)
}

#[test]
fn a_read_of_many_declared_fields_visits_the_declaring_verb_alone() {
    let (_store, exec) = world(OTHERS, 1);
    let entries = (OTHERS + 1) as u64;
    assert_eq!(exec.descriptors().len() as u64, entries, "control: the entry count");

    // The read the data plane's GET makes, on this thread, where the counter is.
    work::reset();
    let repr = exec.object_get_repr(OBJECT, &crate::wasm_exec::registrant_principal(OWN), None);
    let visits = work::entry_visit();

    let ObjectRepr::Json(members, _) = repr else { panic!("control: the object was not read as JSON") };
    let read = (0..FIELDS).filter(|i| members.contains_key(&field(*i))).count();
    assert_eq!(read, FIELDS, "control: every stored field is read");
    assert!(visits >= 1, "control: the visits are counted");
    assert!(
        visits <= 2,
        "one GET of {FIELDS} stored declared fields made {visits} visits, with one verb that declares"
    );
}

const READ_WRITE: &str = r#"function invoke(i) {
  for (let k = 0; k < 20; k++) {
    const n = "f" + String(k).padStart(2, "0");
    obj.set(n, obj.get(n));
  }
  return "{}";
}"#;

const WARMUP: usize = 30;
const RUNS: usize = 301;

async fn send(st: &Arc<AppState>, method: &str, uri: &str, ct: &str, body: String) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(OWN)))
        .body(Body::from(body))
        .expect("request");
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn timed(st: &Arc<AppState>, label: &str, method: &str, uri: &str, ct: &str, body: &str) {
    let mut times: Vec<Duration> = Vec::with_capacity(RUNS);
    for n in 0..WARMUP + RUNS {
        let started = Instant::now();
        let (status, text) = send(st, method, uri, ct, body.to_string()).await;
        let took = started.elapsed();
        assert!(status.is_success(), "{label}: {status} {text}");
        if n >= WARMUP {
            times.push(took);
        }
    }
    times.sort();
    let us = |q: usize| times[(times.len() - 1) * q / 100].as_secs_f64() * 1e6;
    eprintln!(
        "BENCH {label:<36} median {:>9.1} us  p10 {:>9.1}  p90 {:>9.1}  min {:>9.1}",
        us(50),
        us(10),
        us(90),
        us(0)
    );
}

/// Run in a release build with `--ignored --nocapture`; it prints times and asserts nothing about them.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing: run in a release build and read the printed table"]
async fn property_resolution_bench() {
    let runner = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    assert!(runner.exists(), "no js-runner at {}", runner.display());
    for (others, declarations) in [0, 100, OTHERS].into_iter().flat_map(|o| (0..=DECLARING.len()).map(move |d| (o, d)))
    {
        let (store, exec) = world(others, declarations);
        let st = crate::tests::http_tests::mk_state_bound(
            exec,
            Some(SECRET.to_vec()),
            Default::default(),
            ObjectBinding::Implicit,
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner.to_str().expect("utf-8 path"));
        let uri = "/act/modules?verb=ws/o1:rw&kind=action&exec=public&object=allow&event=deny&lang=text/javascript";
        let (status, text) = send(&st, "POST", uri, "text/javascript", READ_WRITE.to_string()).await;
        assert_eq!(status, StatusCode::CREATED, "deploy: {text}");

        let put = json!(values("v")).to_string();
        let object = format!("/act/{OBJECT}");
        let n = format!("others={others} declarations={declarations}");
        timed(&st, &format!("{n} GET"), "GET", &object, "application/json", "").await;
        timed(&st, &format!("{n} PUT"), "PUT", &object, "application/json", &put).await;
        timed(&st, &format!("{n} verb"), "POST", &format!("{object}:rw"), "application/json", "{}").await;
    }
}
