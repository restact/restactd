//! Nothing is written below a secrets mount path: the data plane, accessor dispatch, `Allow`, `?meta=access`, and
//! verbs whose writes are buffered. The verb write functions are in `wasm_exec/below_slot_site_tests.rs`.
//! A "slot" matches the mount; a path is "below" it when a proper prefix of it does (restactd#2531).
//!
//! One filter selects both files: cargo test -p restactd --lib below_slot
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::http::{header, StatusCode};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::store::{Attrs, FsStore, MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::grants_tests::{backends, uniq};
use crate::tests::secret_seal_tests::{
    delegated, public_policy, put_req, rig, rig_with, seal_value, sealed, send, sub_token, Opts, Req, Rig, CANARY, SLOT,
};
use crate::wasm_exec::{InvocationError, NativeCtx, NativeVerbSpec, VerbKind};

pub(crate) const BELOW_TEXT: &str =
    "an object cannot be written below a secrets mount path; a secret's name has no '/', \
     and its value is sent to the 'seal' verb";

/// Below `SLOT`.
const BELOW: &str = "ws/secrets/stripe/deep";

fn seed(r: &Rig, path: &str, policy: Option<&str>) {
    let mut a = Attrs::new();
    a.insert("$owner".into(), "alice".into());
    a.insert("k".into(), "v".into());
    if let Some(p) = policy {
        a.insert("$policy".into(), p.into());
    }
    r.store.put_attrs(path, &a).expect("seed");
}

const ALICE_ONLY: &str = r#"{"read":["sub:alice"],"write":["sub:alice"],"delete":["sub:alice"]}"#;

/// The bodies of one `PUT`, each a (label, content type, body). None carries a member name that another check owns.
fn bodies() -> Vec<(&'static str, Option<&'static str>, Vec<u8>)> {
    let j = Some("application/json");
    vec![
        ("value", j, json!({"value": CANARY}).to_string().into_bytes()),
        ("another member", j, json!({"token": CANARY}).to_string().into_bytes()),
        ("version", j, json!({"version": "1"}).to_string().into_bytes()),
        ("empty object", j, b"{}".to_vec()),
        ("$policy", j, json!({"$policy": {"read": ["public"]}}).to_string().into_bytes()),
        ("binary", Some("application/octet-stream"), CANARY.as_bytes().to_vec()),
        ("invalid JSON", j, format!("{{\"token\":\"{CANARY}").into_bytes()),
        ("not an object", j, json!([CANARY]).to_string().into_bytes()),
        ("repeated member", j, format!(r#"{{"token":"{CANARY}","token":"b"}}"#).into_bytes()),
        ("no content type", None, CANARY.as_bytes().to_vec()),
        ("empty body", j, Vec::new()),
    ]
}

fn put_raw(path: &str, content_type: Option<&str>, body: &[u8]) -> Req {
    let mut q = Req::new("PUT", &format!("/act/{path}")).by("alice");
    q.body = body.to_vec();
    if let Some(c) = content_type {
        q = q.header("content-type", c);
    }
    q
}

/// What is wrong with an answer that should be the refusal, if anything.
fn not_the_refusal(status: StatusCode, code: &str, detail: &str) -> Option<String> {
    (status != StatusCode::BAD_REQUEST || code != "invalid-input" || detail != BELOW_TEXT)
        .then(|| format!("{status} {code:?} {detail:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_put_below_a_slot_is_refused_alike_whatever_is_there() {
    // One verdict over every backend, so a failure on the first does not hide the others.
    let mut failed = Vec::new();
    for backend in backends() {
        let r = rig_with(Opts { store: Some(backend.store.clone()), ..Default::default() }, |_| {});
        let tag = uniq("below");
        let _scratch = backend.scratch(&tag);
        let slot = format!("{tag}/secrets/s");
        let states: [(&str, String, Option<Option<&str>>); 3] = [
            ("existing", format!("{slot}/here"), Some(None)),
            ("absent", format!("{slot}/gone"), None),
            ("unreadable", format!("{slot}/hide"), Some(Some(ALICE_ONLY))),
        ];
        let mut wrong = Vec::new();
        let mut texts = std::collections::BTreeSet::new();
        for (state, path, stored) in &states {
            if let Some(policy) = stored {
                seed(&r, path, *policy);
            }
            // The unreadable object is written to by one who may neither read nor write it.
            let by = if *state == "unreadable" { "bob" } else { "alice" };
            for (label, ct, body) in bodies() {
                let before = backend.store.get_attrs(path).expect("attrs");
                let res = send(&r, put_raw(path, ct, &body).by(by)).await;
                if let Some(got) = not_the_refusal(res.status, res.code(), res.detail()) {
                    wrong.push(format!("{state} {label}: {got}"));
                }
                if backend.store.get_attrs(path).expect("attrs") != before {
                    wrong.push(format!("{state} {label}: the store changed"));
                    // Put the state back for the next body.
                    match stored {
                        Some(_) => backend.store.put_attrs(path, &before).expect("restore"),
                        None => {
                            backend.store.delete_attrs(path).expect("restore");
                        }
                    }
                }
                texts.insert(res.text.replace(path.as_str(), "P"));
            }
        }
        if texts.len() != 1 {
            wrong.push(format!("not one answer: {texts:?}"));
        }
        if r.backend.len() != 0 {
            wrong.push("something reached the secrets backend".to_string());
        }
        failed.extend(wrong.into_iter().map(|w| format!("[{}] {w}", backend.name)));
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encoded_slash_a_deeper_path_and_a_precondition_change_nothing() {
    let r = rig();
    let mut wrong = Vec::new();
    for (label, q) in [
        ("%2F in the name", put_req("ws/secrets/stripe%2Fdeep", json!({"value": CANARY}))),
        ("two below", put_req("ws/secrets/stripe/a/b", json!({"value": CANARY}))),
        ("If-Match", put_req(BELOW, json!({"k": "v"})).header("if-match", "*")),
        ("If-None-Match", put_req(BELOW, json!({"k": "v"})).header("if-none-match", "*")),
    ] {
        let res = send(&r, q).await;
        if let Some(got) = not_the_refusal(res.status, res.code(), res.detail()) {
            wrong.push(format!("{label}: {got}"));
        }
    }
    for path in [BELOW, "ws/secrets/stripe/a/b"] {
        if !r.store.get_attrs(path).expect("attrs").is_empty() {
            wrong.push(format!("{path}: stored"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_with_no_write_right_and_a_delegated_caller_get_the_same_refusal() {
    let r = rig();
    seed(&r, BELOW, Some(ALICE_ONLY));
    let bob_for_alice = delegated(&r, json!({"read_only": false})).await;
    let body = json!({"value": CANARY});
    let mut wrong = Vec::new();
    for (who, q) in [
        ("owner", put_req(BELOW, body.clone())),
        ("stranger", put_req(BELOW, body.clone()).by("bob")),
        ("delegated", put_req(BELOW, body.clone()).with_token(&bob_for_alice)),
    ] {
        let res = send(&r, q).await;
        if let Some(got) = not_the_refusal(res.status, res.code(), res.detail()) {
            wrong.push(format!("{who}: {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn earlier_refusals_still_answer_first() {
    let r = rig();
    let read_only = delegated(&r, json!({})).await;
    let body = json!({"value": CANARY});
    let put = || put_req(BELOW, body.clone());
    let mut query = put();
    query.query = "?x=1";
    for (label, q, status) in [
        ("anonymous", Req { token: None, ..put() }, StatusCode::UNAUTHORIZED),
        ("read-only grant", put().with_token(&read_only), StatusCode::FORBIDDEN),
        ("path-scoped token", put().with_token(&sub_token("ws/")), StatusCode::FORBIDDEN),
        ("write scope", put().header("restact-write-scope", "none"), StatusCode::FORBIDDEN),
        ("a query", query, StatusCode::BAD_REQUEST),
    ] {
        let res = send(&r, q).await;
        assert_eq!(res.status, status, "{label}: {}", res.text);
        assert_ne!(res.detail(), BELOW_TEXT, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_refusal_comes_before_the_write_quota() {
    let r = rig_with(Opts { quota_fuel: Some(1), ..Default::default() }, |_| {});
    r.st.exec.quota_debit("alice", 1_000_000);
    let spent = send(&r, put_req("ws/plain", json!({"k": "v"}))).await;
    assert_eq!(spent.status, StatusCode::TOO_MANY_REQUESTS, "setup, the quota is spent: {}", spent.text);
    let res = send(&r, put_req(BELOW, json!({"k": "v"}))).await;
    assert_eq!(not_the_refusal(res.status, res.code(), res.detail()), None);
}

fn files_holding(dir: &std::path::Path, needle: &str, found: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read_dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            files_holding(&p, needle, found);
        } else if std::fs::read(&p).expect("read").windows(needle.len()).any(|w| w == needle.as_bytes()) {
            found.push(p);
        }
    }
}

// A current-thread runtime, so the thread-local subscriber sees the request's events.
#[tokio::test]
async fn a_value_sent_below_a_slot_is_in_no_store_file_and_no_log_field() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).expect("open FsStore"));
    let r = rig_with(Opts { store: Some(store), ..Default::default() }, |_| {});
    let logs = CaptureLayer::new();
    use tracing_subscriber::layer::SubscriberExt;
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    for (_, ct, body) in bodies() {
        send(&r, put_raw(BELOW, ct, &body)).await;
    }
    let mut found = Vec::new();
    files_holding(dir.path(), CANARY, &mut found);
    assert!(found.is_empty(), "the value is in {} store files", found.len());
    let logged = logs.events().iter().filter(|e| e.fields.values().any(|v| v.contains(CANARY))).count();
    assert_eq!(logged, 0, "log events hold the value");
    // The same search finds a value that is stored.
    seed(&r, "ws/plain", None);
    let mut a = r.store.get_attrs("ws/plain").expect("attrs");
    a.insert("k".into(), CANARY.into());
    r.store.put_attrs("ws/plain", &a).expect("seed");
    files_holding(dir.path(), CANARY, &mut found);
    assert!(!found.is_empty(), "control: the search sees stored values");
}

type Runs = Arc<Mutex<Vec<String>>>;

/// A rig with native accessors at an ancestor of the slot and at the depth of `BELOW`, each recording its runs.
fn accessor_rig() -> (Rig, Runs) {
    let runs = Runs::default();
    let seen = runs.clone();
    let r = rig_with(Opts::default(), move |e| {
        for object in ["{t}", "{t}/secrets/{n}/{x}"] {
            for (name, kind) in [
                ("update", VerbKind::Action),
                ("set", VerbKind::Action),
                ("create", VerbKind::Action),
                ("delete", VerbKind::Action),
                ("get", VerbKind::Function),
            ] {
                let seen = seen.clone();
                let ran = format!("{object}:{name}");
                e.register_native_verb(
                    &format!("{object}:{name}"),
                    NativeVerbSpec::new(kind, public_policy("alice")),
                    Arc::new(move |_: &mut NativeCtx| {
                        seen.lock().unwrap().push(ran.clone());
                        Ok(b"accessor".to_vec())
                    }),
                );
            }
        }
    });
    (r, runs)
}

/// An accessor only the ancestor declares, so the ancestor walk is what reaches it.
fn ancestor_only_rig() -> (Rig, Runs) {
    let runs = Runs::default();
    let seen = runs.clone();
    let r = rig_with(Opts::default(), move |e| {
        for name in ["update", "set", "create"] {
            let seen = seen.clone();
            e.register_native_verb(
                &format!("{{t}}:{name}"),
                NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
                Arc::new(move |_: &mut NativeCtx| {
                    seen.lock().unwrap().push(name.to_string());
                    Ok(Vec::new())
                }),
            );
        }
    });
    (r, runs)
}

#[tokio::test(flavor = "multi_thread")]
async fn no_write_accessor_receives_a_body_sent_below_a_slot() {
    let mut wrong = Vec::new();
    for (where_, (r, runs)) in [("own depth", accessor_rig()), ("ancestor", ancestor_only_rig())] {
        for method in ["PUT", "PATCH", "POST"] {
            // The accessor is reachable: the same method at a path that is not below a slot runs it.
            let control = Req::new(method, "/act/ws/plain").by("alice").json(r#"{"k":"v"}"#);
            let res = send(&r, control).await;
            assert!(res.status.is_success(), "{where_} {method} control: {}", res.text);
            assert_eq!(std::mem::take(&mut *runs.lock().unwrap()).len(), 1, "{where_} {method} control ran");

            let q = Req::new(method, &format!("/act/{BELOW}")).by("alice").json(json!({"value": CANARY}).to_string());
            let res = send(&r, q).await;
            let ran = std::mem::take(&mut *runs.lock().unwrap());
            if !ran.is_empty() {
                wrong.push(format!("{where_} {method}: ran {ran:?}"));
            }
            if method == "PUT" {
                if let Some(got) = not_the_refusal(res.status, res.code(), res.detail()) {
                    wrong.push(format!("{where_} {method}: {got}"));
                }
            } else if res.status != StatusCode::METHOD_NOT_ALLOWED {
                wrong.push(format!("{where_} {method}: {} instead of 405", res.status));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_and_delete_accessors_still_run_below_a_slot() {
    let (r, runs) = accessor_rig();
    for method in ["GET", "DELETE"] {
        let res = send(&r, Req::new(method, &format!("/act/{BELOW}")).by("alice")).await;
        assert!(res.status.is_success(), "{method}: {} {}", res.status, res.text);
        assert_eq!(std::mem::take(&mut *runs.lock().unwrap()).len(), 1, "{method} ran its accessor");
    }
}

async fn allow(r: &Rig, path: &str) -> String {
    let res = send(r, Req::new("OPTIONS", &format!("/act/{path}")).by("alice")).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "OPTIONS {path}: {}", res.text);
    res.headers[header::ALLOW].to_str().expect("ascii").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_drops_patch_and_post_below_a_slot_only() {
    let (r, _) = accessor_rig();
    let base = "GET, HEAD, PUT, DELETE, OPTIONS";
    assert_eq!(allow(&r, SLOT).await, base, "at the slot");
    for above in ["ws", "ws/secrets", "ws/plain"] {
        assert_eq!(allow(&r, above).await, "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS", "{above}");
    }
    assert_eq!(allow(&r, BELOW).await, base, "below the slot");
}

async fn access(r: &Rig, path: &str, by: &'static str) -> Value {
    let mut q = Req::new("GET", &format!("/act/{path}")).by(by);
    q.query = "?meta=access";
    let res = send(r, q).await;
    assert_eq!(res.status, StatusCode::OK, "?meta=access {path}: {}", res.text);
    res.json
}

#[tokio::test(flavor = "multi_thread")]
async fn meta_access_reports_no_write_below_a_slot_only() {
    let r = rig();
    for path in ["ws", "ws/secrets", SLOT, BELOW] {
        seed(&r, path, None);
    }
    for path in ["ws", "ws/secrets", SLOT] {
        assert_eq!(
            access(&r, path, "alice").await,
            json!({"read": true, "write": true, "delete": true, "manage": true}),
            "{path}"
        );
    }
    assert_eq!(
        access(&r, BELOW, "alice").await,
        json!({"read": true, "write": false, "delete": true, "manage": false})
    );

    // A write grant opens nothing below a slot either.
    const BOB_WRITES: &str = r#"{"read":["owner","sub:bob"],"write":["owner","sub:bob"]}"#;
    for (path, write) in [(SLOT, true), (BELOW, false)] {
        seed(&r, path, Some(BOB_WRITES));
        let want = json!({"read": true, "write": write, "delete": false, "manage": false});
        assert_eq!(access(&r, path, "bob").await, want, "{path} as bob");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_at_and_above_a_slot_are_unchanged() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "seal at the slot").await;
    for body in [
        json!({"connectors": r#"["ws/connectors/llm"]"#}),
        json!({"verifiers": r#"["sub:alice"]"#}),
        json!({"label": "x"}),
        json!({"$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}}),
    ] {
        let res = send(&r, put_req(SLOT, body.clone())).await;
        assert_eq!(res.status, StatusCode::NO_CONTENT, "slot {body}: {}", res.text);
    }
    for (path, body) in [
        ("ws/secrets", json!({"label": "x"})),
        ("ws", json!({"$policy": {"read": ["public"], "write": ["owner"]}})),
        ("ws/secret/stripe/deep", json!({"label": "a misspelt literal"})),
        ("ws/Secrets/stripe/deep", json!({"label": "another case"})),
    ] {
        let res = send(&r, put_req(path, body)).await;
        assert!(res.status.is_success(), "{path}: {}", res.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_with_no_mount_writes_below_that_shape() {
    let mut r = rig();
    let exec = crate::wasm_exec::WasmtimeExecutor::new(r.store.clone()).expect("executor");
    let st = Arc::get_mut(&mut r.st).expect("sole owner");
    st.exec = Arc::new(exec);
    st.secrets_mount = None;
    st.secrets_backend = None;
    let res = send(&r, put_req(BELOW, json!({"value": "plain"}))).await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text);
}

/// A mount configured over a store that already holds such objects: they are still read, listed and deleted.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_already_below_a_slot_is_read_listed_and_deleted() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut a = Attrs::new();
    a.insert("$owner".into(), "alice".into());
    a.insert("k".into(), "v".into());
    store.put_attrs(BELOW, &a).expect("seed before the mount");
    let r = rig_with(Opts { store: Some(store), ..Default::default() }, |_| {});
    let url = format!("/act/{BELOW}");
    let ask = |method: &'static str, path: &str, query: &'static str| {
        let mut q = Req::new(method, path).by("alice");
        q.query = query;
        q
    };
    let get = send(&r, ask("GET", &url, "")).await;
    assert_eq!((get.status, get.json["k"].as_str()), (StatusCode::OK, Some("v")), "{}", get.text);
    assert_eq!(send(&r, ask("HEAD", &url, "")).await.status, StatusCode::OK);
    for facet in ["?meta=policy", "?meta=provenance"] {
        let res = send(&r, ask("GET", &url, facet)).await;
        assert_eq!(res.status, StatusCode::OK, "{facet}: {}", res.text);
    }
    let list = send(&r, ask("GET", "/act", "?prefix=ws/secrets/stripe/")).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text);
    assert!(list.text.contains("deep"), "listed: {}", list.text);
    let gone = send(&r, ask("DELETE", &url, "")).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{}", gone.text);
    assert!(r.store.get_attrs(BELOW).expect("attrs").is_empty());
    let (events, _live) = r.exec.event_bus().subscribe(BELOW, 0);
    assert_eq!(events.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["onDelete"]);
}

// ---- native verbs whose writes are buffered ----------------------------------------------------------------------

type Outcome = Arc<Mutex<Vec<(&'static str, String)>>>;

fn outcome_of(out: &Outcome, label: &'static str, r: Result<(), InvocationError>) {
    let got = match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.code, e.message),
    };
    out.lock().unwrap().push((label, got));
}

fn writer(out: &Outcome, label: &'static str) -> crate::wasm_exec::NativeHandler {
    let out = out.clone();
    Arc::new(move |ctx: &mut NativeCtx| {
        outcome_of(&out, label, ctx.set_at(BELOW, "k", "w"));
        Ok(Vec::new())
    })
}

fn granted(owner: &str) -> NativeVerbSpec {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, public_policy(owner));
    spec.granted_data = true;
    spec
}

async fn check_buffered(r: &Rig, out: &Outcome, label: &'static str) {
    let got = out.lock().unwrap().clone();
    assert_eq!(got, [(label, format!("invalid-input: {BELOW_TEXT}"))], "{label}");
    assert!(r.store.get_attrs(BELOW).expect("attrs").is_empty(), "{label}: nothing stored");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hooks_write_below_a_slot_is_refused_at_the_call() {
    for atomic in [false, true] {
        let out = Outcome::default();
        let o = out.clone();
        let r = rig_with(Opts { atomic, ..Default::default() }, move |e| {
            e.register_native_verb("hk/{id}:onCreate", granted("alice"), writer(&o, "hook"));
        });
        let res = send(&r, put_req("hk/1", json!({"k": "v"}))).await;
        assert_eq!(res.status, StatusCode::CREATED, "{}", res.text);
        check_buffered(&r, &out, "hook").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_composed_verbs_write_below_a_slot_is_refused_at_the_call() {
    for atomic in [false, true] {
        let out = Outcome::default();
        let o = out.clone();
        let r = rig_with(Opts { atomic, ..Default::default() }, move |e| {
            e.register_native_verb("cp/{id}:child", granted("alice"), writer(&o, "composed"));
            let mut parent = granted("alice");
            parent.granted_compose = true;
            parent.allowed_calls.insert("*:child".to_string());
            e.register_native_verb(
                "cp/{id}:go",
                parent,
                Arc::new(|ctx: &mut NativeCtx| {
                    ctx.compose("cp/1:child", Vec::new()).map(|_| ()).expect("the child runs");
                    Ok(Vec::new())
                }),
            );
        });
        let q = Req::new("POST", "/act/cp/1:go").by("alice").json("{}");
        let res = send(&r, q).await;
        assert!(res.status.is_success(), "{}", res.text);
        check_buffered(&r, &out, "composed").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_verbs_write_below_a_slot_is_refused_at_the_call() {
    for atomic in [false, true] {
        let out = Outcome::default();
        let o = out.clone();
        let r = rig_with(Opts { atomic, ..Default::default() }, move |e| {
            e.register_native_verb("sc/{id}:tick", granted("alice"), writer(&o, "schedule"));
        });
        let q = Req::new("POST", "/act/schedules").by("alice").json(r#"{"target":"sc/1:tick","intervalSeconds":10}"#);
        let res = send(&r, q).await;
        assert_eq!(res.status, StatusCode::CREATED, "{}", res.text);
        fire(&r.st).await;
        check_buffered(&r, &out, "schedule").await;
    }
}

async fn fire(st: &Arc<AppState>) {
    let fired = crate::registrations::fire_due_schedules(st, crate::store::now_unix() + 60).await;
    assert_eq!(fired, 1, "setup: the schedule fired");
    st.regs.firings_idle().await;
}
