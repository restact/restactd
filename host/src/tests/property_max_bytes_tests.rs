//! A declaration's `maxBytes` limits the size of every value written to the property (ADR-0238).
//!
//! Every case declares over `PUT …:verb/props` and asserts that answer first.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::{Attrs, PropertyDefRecord};
use crate::tests::grants_tests::{backends, token};
use crate::tests::running_read_rules_tests::{principal, Cfg, Fx, MEMBER};
use crate::tests::running_write_rules_tests::{action_spec, deploy_declarer};
use crate::wasm_exec::{NativeCtx, NativeHandler};

#[path = "property_max_bytes_declare_tests.rs"]
mod declaring;

const LEVELS: [bool; 2] = [false, true];
const JSON: &str = "application/json";
const PATCH: &str = "application/merge-patch+json";

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

impl R {
    fn code(&self) -> &str {
        self.json["restact_code"].as_str().unwrap_or("")
    }
    fn too_large(&self) -> bool {
        self.status == StatusCode::PAYLOAD_TOO_LARGE && self.code() == "object-too-large"
    }
    fn brief(&self) -> String {
        format!("{} {}", self.status.as_u16(), self.code())
    }
    fn lines(&self) -> Vec<&str> {
        self.text.lines().collect()
    }
}

async fn req(fx: &Fx, who: &str, method: &str, path: &str, ctype: &str, body: &str) -> R {
    let uri = path.replace('{', "%7B").replace('}', "%7D");
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body.to_string()))
        .expect("request");
    let resp = crate::grants::test_router(&fx.st).oneshot(request).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

async fn put(fx: &Fx, who: &str, path: &str, body: Value) -> R {
    req(fx, who, "PUT", &format!("/act/{path}"), JSON, &body.to_string()).await
}

async fn patch(fx: &Fx, who: &str, path: &str, body: Value) -> R {
    req(fx, who, "PATCH", &format!("/act/{path}"), PATCH, &body.to_string()).await
}

/// The script verb of `path` (`running_read_rules_tests::script`).
async fn run(fx: &Fx, who: &str, path: &str, ops: &str) -> R {
    req(fx, who, "POST", &format!("/act/{path}:run"), "text/plain", ops).await
}

fn keep(fx: &Fx) -> String {
    format!("{}/{{id}}:keep", fx.root)
}

/// MEMBER, readable and writable by all, with `maxBytes` when `limit` is given.
fn decl(limit: Option<u64>) -> Value {
    let mut d = json!({ "name": MEMBER, "acl": { "read": ["public"], "write": ["public"] } });
    if let Some(n) = limit {
        d["maxBytes"] = json!(n);
    }
    d
}

fn with(mut d: Value, member: &str, v: Value) -> Value {
    d[member] = v;
    d
}

async fn props(fx: &Fx, route: &str, decls: Value) -> R {
    if fx.st.store.deployment(route).expect("deployment read").is_none() {
        deploy_declarer(&fx.exec, route);
    }
    put(fx, "alice", &format!("{route}/props"), json!({ "dataProperties": decls })).await
}

async fn declare_at(fx: &Fx, route: &str, decls: Value) {
    let r = props(fx, route, decls).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "the declaration is accepted: {}", r.text);
}

async fn declare(fx: &Fx, decls: Value) {
    declare_at(fx, &keep(fx), decls).await;
}

fn row(fx: &Fx, path: &str) -> Attrs {
    fx.st.store.get_attrs(path).expect("read")
}

fn held(fx: &Fx, path: &str) -> Option<Value> {
    row(fx, path).get(MEMBER).cloned()
}

fn shared_row(fx: &Fx) -> Attrs {
    row(fx, &format!("@shared/{}/{{id}}", fx.root))
}

/// Writes members past the data plane, as a value stored before a limit.
fn store(fx: &Fx, path: &str, members: Value) {
    let mut attrs = row(fx, path);
    for (k, v) in members.as_object().expect("members") {
        attrs.insert(k.clone(), v.clone());
    }
    fx.st.store.put_attrs(path, &attrs).expect("seed");
}

async fn set_at_if(fx: &Fx, who: &str, path: &str, value: Value, expected: Option<Value>) -> (String, String) {
    match fx.exec.object_set_at_if(path, MEMBER, value, expected, &principal(who)) {
        Ok(_) => ("ok".to_string(), String::new()),
        Err(e) => {
            let e = crate::wasm_exec::invoke_error_to_ie(e);
            (e.code, e.message)
        }
    }
}

fn clean(wrong: Vec<String>) {
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A bare `PATCH` runs a `:set` accessor (ADR-0037): this one merges the body into the object.
fn merge_accessor(fx: &Fx) {
    let merge: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let body: serde_json::Map<String, Value> = serde_json::from_slice(ctx.input()).expect("patch body");
        for (name, value) in body {
            match value {
                Value::Null => ctx.remove(&name)?,
                value => ctx.set_value(&name, &value)?,
            }
        }
        Ok(Vec::new())
    });
    fx.exec.register_native_verb(&format!("{}/{{id}}:set", fx.root), action_spec(Vec::new()), merge);
}

/// A fixture with `{root}/o` holding `{"x":"1"}`.
async fn fixture(store: Arc<dyn crate::store::Store>, atomic: bool) -> Fx {
    let fx = Fx::new(store, Cfg { atomic, ..Cfg::default() }).await;
    merge_accessor(&fx);
    fx.put(&fx.o(), json!({ "x": "1" })).await;
    fx
}

// ---- the measure --------------------------------------------------------------------------------------

#[tokio::test]
async fn a_string_is_measured_in_utf8_bytes() {
    // (value, fits a limit of 6)
    let cases =
        [("abcdef", true), ("abcdefg", false), ("ééé", true), ("éééa", false), ("😀ab", true), ("😀abc", false)];
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(6))])).await;
            let o = fx.o();
            for (i, (value, fits)) in cases.iter().enumerate() {
                for how in ["put", "patch", "set"] {
                    let n = format!("[{} atomic={atomic}] case {i} {how}", b.name);
                    store(&fx, &o, json!({ MEMBER: "old" }));
                    let (ok, refused, said) = match how {
                        "set" => {
                            let r = run(&fx, "alice", &o, &format!("set {MEMBER} {value}")).await;
                            let l = r.lines().first().map(|s| s.to_string()).unwrap_or_default();
                            (l == "ok", l == "ERR:object-too-large", l)
                        }
                        _ => {
                            let body = json!({ MEMBER: value });
                            let r = match how {
                                "put" => put(&fx, "alice", &o, body).await,
                                _ => patch(&fx, "alice", &o, body).await,
                            };
                            (r.status.is_success(), r.too_large(), r.brief())
                        }
                    };
                    let want = if *fits { json!(value) } else { json!("old") };
                    if (if *fits { !ok } else { !refused }) || held(&fx, &o) != Some(want) {
                        wrong.push(format!("{n}: {said}"));
                    }
                }
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn another_value_is_measured_in_its_canonical_form() {
    // (request body text, canonical bytes of the member)
    let cases = [
        (format!("{{\"{MEMBER}\":123456}}"), 6),
        (format!("{{\"{MEMBER}\":  100.0 }}"), 3),
        (format!("{{\"{MEMBER}\": [ \"a\" ,   \"b\" ]  }}"), 9),
        (format!("{{\"{MEMBER}\": {{ \"b\" : 1 , \"a\" : 2 }} }}"), 13),
        (format!("{{\"{MEMBER}\": true}}"), 4),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for (i, (body, size)) in cases.iter().enumerate() {
                for fits in [true, false] {
                    let fx = fixture(b.store.clone(), atomic).await;
                    declare(&fx, json!([decl(Some(if fits { *size } else { size - 1 }))])).await;
                    let o = fx.o();
                    for (method, ctype) in [("PUT", JSON), ("PATCH", PATCH)] {
                        let n = format!("[{} atomic={atomic}] case {i} {method} fits={fits}", b.name);
                        store(&fx, &o, json!({ MEMBER: "o" }));
                        let r = req(&fx, "alice", method, &format!("/act/{o}"), ctype, body).await;
                        let stored_old = held(&fx, &o) == Some(json!("o"));
                        let ok = if fits { r.status.is_success() && !stored_old } else { r.too_large() && stored_old };
                        if !ok {
                            wrong.push(format!("{n}: {}", r.brief()));
                        }
                    }
                    if atomic {
                        continue;
                    }
                    let value: Value = serde_json::from_str(body).expect("body");
                    store(&fx, &o, json!({ MEMBER: "o" }));
                    let (code, _) = set_at_if(&fx, "alice", &o, value[MEMBER].clone(), Some(json!("o"))).await;
                    if code != if fits { "ok" } else { "object-too-large" } {
                        wrong.push(format!("[{}] case {i} set-at-if fits={fits}: {code}", b.name));
                    }
                }
            }
        }
    }
    clean(wrong);
}

// ---- every write path ---------------------------------------------------------------------------------

#[tokio::test]
async fn every_write_of_a_larger_value_is_refused_and_stores_nothing() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            // "alice", the subject that set-subject stores, is five bytes.
            declare(&fx, json!([decl(Some(4))])).await;
            let (o, p, new) = (fx.o(), format!("{}/p", fx.root), format!("{}/new", fx.root));
            fx.put(&p, json!({ "x": "1" })).await;
            let reset = || {
                for path in [&o, &p] {
                    store(&fx, path, json!({ MEMBER: "old" }));
                }
            };
            let mut ops = vec![
                ("set", format!("set {MEMBER} abcde")),
                ("update-at, bound", format!("updateat {o} {MEMBER} abcde")),
                ("set-at, bound", format!("setat {o} {MEMBER} abcde")),
                ("set-at", format!("setat {p} {MEMBER} abcde")),
                ("update-at", format!("updateat {p} {MEMBER} abcde")),
                ("set-subject", format!("subject {MEMBER}")),
                ("set-subject-at, bound", format!("subjectat {o} {MEMBER}")),
                ("set-subject-at", format!("subjectat {p} {MEMBER}")),
            ];
            if !atomic {
                ops.push(("update-at-if, bound", format!("swap {o} {MEMBER} abcde old")));
                ops.push(("update-at-if", format!("swap {p} {MEMBER} abcde old")));
            }
            let unchanged = || held(&fx, &o) == Some(json!("old")) && held(&fx, &p) == Some(json!("old"));
            for (how, op) in &ops {
                reset();
                let r = run(&fx, "alice", &o, op).await;
                if r.lines() != ["ERR:object-too-large"] || !unchanged() {
                    wrong.push(format!("[{} atomic={atomic}] {how}: {} {:?}", b.name, r.status, r.lines()));
                }
            }
            if !atomic {
                for path in [&o, &p] {
                    reset();
                    let (code, _) = set_at_if(&fx, "alice", path, json!("abcde"), Some(json!("old"))).await;
                    if code != "object-too-large" || !unchanged() {
                        wrong.push(format!("[{}] set-at-if: {code}", b.name));
                    }
                }
            }
            if atomic {
                // Not admitted at this level, so no size is judged.
                for path in [&o, &p] {
                    reset();
                    let r = run(&fx, "alice", &o, &format!("swap {path} {MEMBER} abcde old")).await;
                    if r.lines() != ["ERR:unsupported-consistency"] || !unchanged() {
                        wrong.push(format!("[{} atomic] update-at-if: {} {:?}", b.name, r.status, r.lines()));
                    }
                }
            }
            reset();
            for (how, r) in [
                ("PUT", put(&fx, "alice", &o, json!({ MEMBER: "abcde" })).await),
                ("PATCH", patch(&fx, "alice", &o, json!({ MEMBER: "abcde" })).await),
                ("creating PUT", put(&fx, "alice", &new, json!({ MEMBER: "abcde" })).await),
            ] {
                if !r.too_large() || !unchanged() || !row(&fx, &new).is_empty() {
                    wrong.push(format!("[{} atomic={atomic}] {how}: {}", b.name, r.brief()));
                }
            }
        }
    }
    clean(wrong);
}

type Said = Arc<Mutex<Vec<String>>>;

/// Writes a five-byte value to MEMBER and records the answer, which it also raises.
fn over_writer(said: Said) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        let out = ctx.set(MEMBER, "abcde");
        said.lock().expect("answers").push(out.as_ref().err().map_or_else(|| "ok".into(), |e| e.code.clone()));
        out.map(|()| Vec::new())
    })
}

#[tokio::test]
async fn an_accessor_write_of_a_larger_value_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(4))])).await;
            let said = Said::default();
            fx.exec.register_native_verb(
                &format!("{}/{{id}}:set", fx.root),
                action_spec(Vec::new()),
                over_writer(said.clone()),
            );
            store(&fx, &fx.o(), json!({ MEMBER: "old" }));
            let r = patch(&fx, "alice", &fx.o(), json!({ "note": "n" })).await;
            assert_eq!(*said.lock().expect("answers"), ["object-too-large"], "the accessor ran and was refused");
            if !r.too_large() || held(&fx, &fx.o()) != Some(json!("old")) {
                wrong.push(format!("[{} atomic={atomic}] {}", b.name, r.brief()));
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn a_hook_and_a_firing_cannot_store_a_larger_value() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}]", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(4))])).await;
            store(&fx, &fx.o(), json!({ MEMBER: "old" }));

            let hook = Said::default();
            fx.exec.register_native_verb(
                &format!("{}/{{id}}:onChange", fx.root),
                action_spec(Vec::new()),
                over_writer(hook.clone()),
            );
            let r = patch(&fx, "alice", &fx.o(), json!({ "note": "n" })).await;
            assert!(r.status.is_success(), "{n} the triggering write: {}", r.text);
            assert_eq!(*hook.lock().expect("answers"), ["object-too-large"], "{n} hook");
            assert_eq!(held(&fx, &fx.o()), Some(json!("old")), "{n} hook");

            let fired = Said::default();
            let target = format!("{}:fire", fx.o());
            fx.exec.register_native_verb(
                &format!("{}/{{id}}:fire", fx.root),
                action_spec(Vec::new()),
                over_writer(fired.clone()),
            );
            let body = json!({ "target": target, "intervalSeconds": 60 });
            let r = req(&fx, "alice", "POST", "/act/schedules", JSON, &body.to_string()).await;
            assert_eq!(r.status, StatusCode::CREATED, "{n} setup schedule: {}", r.text);
            let now = crate::store::now_unix();
            assert_eq!(crate::registrations::fire_due_schedules(&fx.st, now + 3600).await, 1, "{n} it fired");
            fx.st.regs.firings_idle().await;
            assert_eq!(*fired.lock().expect("answers"), ["object-too-large"], "{n} firing");
            assert_eq!(held(&fx, &fx.o()), Some(json!("old")), "{n} firing");
        }
    }
}

#[tokio::test]
async fn one_large_member_of_a_put_stores_nothing_of_it() {
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(4))])).await;
            let before = row(&fx, &fx.o());
            let r = put(&fx, "alice", &fx.o(), json!({ "a": "1", MEMBER: "abcde", "c": "3" })).await;
            assert!(r.too_large(), "[{} atomic={atomic}] {}", b.name, r.brief());
            assert_eq!(row(&fx, &fx.o()), before, "[{} atomic={atomic}] nothing is stored", b.name);
        }
    }
}

#[tokio::test]
async fn a_removal_passes_where_the_stored_value_is_over_the_limit() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            let (o, p) = (fx.o(), format!("{}/p", fx.root));
            fx.put(&p, json!({ "x": "1" })).await;
            declare(&fx, json!([decl(Some(2))])).await;
            let long = || {
                store(&fx, &o, json!({ MEMBER: "long-value" }));
                store(&fx, &p, json!({ MEMBER: "long-value" }));
            };
            for (how, target, op) in [
                ("remove", &o, format!("remove {MEMBER}")),
                ("remove-at, bound", &o, format!("removeat {o} {MEMBER}")),
                ("remove-at", &p, format!("removeat {p} {MEMBER}")),
            ] {
                long();
                let r = run(&fx, "alice", &o, &op).await;
                if r.lines() != ["ok"] || held(&fx, target).is_some() {
                    wrong.push(format!("[{} atomic={atomic}] {how}: {} {:?}", b.name, r.status, r.lines()));
                }
            }
            for how in ["PATCH null", "PUT null", "PUT without it"] {
                long();
                let r = match how {
                    "PATCH null" => patch(&fx, "alice", &o, json!({ MEMBER: null })).await,
                    "PUT null" => put(&fx, "alice", &o, json!({ MEMBER: null })).await,
                    _ => put(&fx, "alice", &o, json!({ "x": "2" })).await,
                };
                if how == "PUT without it" && row(&fx, &o).get("x") != Some(&json!("2")) {
                    wrong.push(format!("[{} atomic={atomic}] {how}: the other member is not stored", b.name));
                }
                // A PUT keeps a member its body leaves out, so the long value stays and does not refuse the write.
                let want = (how == "PUT without it").then(|| json!("long-value"));
                if !r.status.is_success() || held(&fx, &o) != want {
                    wrong.push(format!("[{} atomic={atomic}] {how}: {}", b.name, r.brief()));
                }
            }
        }
    }
    clean(wrong);
}

/// `remove-at-if` where the removed or the compared value is over the limit: a match removes it, and no match leaves
/// it. The `atomic-invocation` level has no such call.
#[tokio::test]
async fn a_conditional_removal_passes_where_the_stored_value_is_over_the_limit() {
    // (removed name, expected value, compared name, removed)
    let cases = [
        (MEMBER, "long-value", None, true),
        (MEMBER, "other", None, false),
        (MEMBER, "1", Some("x"), true),
        (MEMBER, "2", Some("x"), false),
        ("x", "long-value", Some(MEMBER), true),
        ("x", "other", Some(MEMBER), false),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        let fx = fixture(b.store.clone(), false).await;
        let (o, p) = (fx.o(), format!("{}/p", fx.root));
        fx.put(&p, json!({ "x": "1" })).await;
        declare(&fx, json!([decl(Some(2))])).await;
        let drop: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
            let s = |k: &str| a[k].as_str();
            let path = s("path").expect("path");
            let out = ctx.remove_at_if(path, s("name").expect("name"), s("expected"), s("compare"));
            Ok(out.err().map_or_else(|| "ok".to_string(), |e| e.code).into_bytes())
        });
        fx.exec.register_native_verb(&format!("{}/{{id}}:drop", fx.root), action_spec(Vec::new()), drop);
        for path in [&o, &p] {
            for (name, expected, compare, removed) in cases {
                let stored = json!({ "x": "1", MEMBER: "long-value" });
                store(&fx, path, stored.clone());
                let body = json!({ "path": path, "name": name, "expected": expected, "compare": compare });
                let r = req(&fx, "alice", "POST", &format!("/act/{o}:drop"), JSON, &body.to_string()).await;
                let after = row(&fx, path);
                let kept = |n: &str| after.get(n) == stored.get(n);
                let other = if name == "x" { MEMBER } else { "x" };
                let as_told = if removed { !after.contains_key(name) } else { kept(name) };
                let want = if removed { "ok" } else { "precondition-failed" };
                if r.text != want || !as_told || !kept(other) {
                    let bound = path == &o;
                    wrong.push(format!(
                        "[{}] bound={bound} {name} {expected} {compare:?}: {} {}",
                        b.name, r.status, r.text
                    ));
                }
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn a_binary_value_is_not_limited() {
    for b in backends() {
        let fx = fixture(b.store.clone(), false).await;
        declare(&fx, json!([decl(Some(4))])).await;
        let path = format!("/act/{}/blob", fx.root);
        let body = "0123456789".repeat(5);
        let r = req(&fx, "alice", "PUT", &path, "text/plain", &body).await;
        assert!(r.status.is_success(), "[{}] {}", b.name, r.brief());
        let r = req(&fx, "alice", "GET", &path, JSON, "").await;
        assert_eq!(r.text, body, "[{}] the bytes are served", b.name);
    }
}

#[tokio::test]
async fn a_shared_value_is_limited() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([with(decl(Some(4)), "scope", json!("shared"))])).await;
            let o = fx.o();
            let stored = || shared_row(&fx).get(MEMBER).cloned();
            let r = run(&fx, "alice", &o, &format!("set {MEMBER} abcd")).await;
            assert_eq!(r.lines(), ["ok"], "[{} atomic={atomic}] a value that fits", b.name);
            assert_eq!(stored(), Some(json!("abcd")), "[{} atomic={atomic}] is shared state", b.name);
            for (how, op) in [
                ("set", format!("set {MEMBER} abcde")),
                ("update-at", format!("updateat {o} {MEMBER} abcde")),
                ("set-subject", format!("subject {MEMBER}")),
            ] {
                let r = run(&fx, "alice", &o, &op).await;
                if r.lines() != ["ERR:object-too-large"] || stored() != Some(json!("abcd")) {
                    wrong.push(format!("[{} atomic={atomic}] {how}: {} {:?}", b.name, r.status, r.lines()));
                }
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn a_verb_that_catches_the_refusal_goes_on() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}]", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(4))])).await;
            let (o, p) = (fx.o(), format!("{}/p", fx.root));
            fx.put(&p, json!({ "x": "1" })).await;
            let ops = format!("set {MEMBER} abcde\nset {MEMBER} abc\nsetat {p} {MEMBER} abcde\nsetat {p} {MEMBER} ab");
            let r = run(&fx, "alice", &o, &ops).await;
            assert_eq!(r.status, StatusCode::OK, "{n} {}", r.text);
            assert_eq!(r.lines(), ["ERR:object-too-large", "ok", "ERR:object-too-large", "ok"], "{n}");
            assert_eq!(held(&fx, &o), Some(json!("abc")), "{n}");
            assert_eq!(held(&fx, &p), Some(json!("ab")), "{n}");
        }
    }
}

#[tokio::test]
async fn an_uncaught_refusal_is_the_answer_of_the_call() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}]", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(4))])).await;
            fx.exec.register_native_verb(
                &format!("{}/{{id}}:strict", fx.root),
                action_spec(Vec::new()),
                Arc::new(|ctx: &mut NativeCtx| {
                    ctx.set("note", "n")?;
                    ctx.set(MEMBER, "abcde")?;
                    Ok(Vec::new())
                }),
            );
            let before = row(&fx, &fx.o());
            let r = req(&fx, "alice", "POST", &format!("/act/{}:strict", fx.o()), "text/plain", "").await;
            assert!(r.too_large(), "{n} {}", r.brief());
            assert_eq!(row(&fx, &fx.o()), before, "{n} nothing is stored");
        }
    }
}

// ---- order --------------------------------------------------------------------------------------------

/// A value over the limit of 4 meets each earlier refusal; with no limit the answers are the same.
async fn earlier_refusals(limit: Option<u64>) {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(limit)])).await;
            let o = fx.o();
            let mut expect = |n: &str, got: String, want: &str| {
                if got != want {
                    wrong.push(format!("[{} atomic={atomic}] {n}: {got}", b.name));
                }
            };

            // No grant on the object.
            let closed = format!("{}/closed-object", fx.root);
            let policy = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
            let r = put(&fx, "alice", &closed, json!({ MEMBER: "old", "$policy": policy })).await;
            assert!(r.status.is_success(), "setup: {}", r.text);
            let r = patch(&fx, "bob", &closed, json!({ MEMBER: "abcde" })).await;
            expect("no grant, PATCH", r.brief(), "403 forbidden");
            let r = run(&fx, "bob", &o, &format!("setat {closed} {MEMBER} abcde")).await;
            expect("no grant, set-at", r.lines().join(","), "ERR:forbidden");

            // A member list that the object's policy names.
            let listed = format!("{}/listed", fx.root);
            fx.put(&listed, json!({ "x": "1" })).await;
            let policy =
                json!({ "read": ["public", format!("prop:{MEMBER}")], "write": ["owner"], "delete": ["owner"] });
            store(&fx, &listed, json!({ MEMBER: ["x"], "$policy": policy.to_string() }));
            for (from, op) in [(&listed, "set".to_string()), (&o, format!("setat {listed}"))] {
                let r = run(&fx, "alice", from, &format!("{op} {MEMBER} abcde")).await;
                expect(&format!("member list, {op}"), r.lines().join(","), "ERR:forbidden");
            }

            // No write list.
            declare(&fx, json!([with(decl(limit), "acl", json!({ "read": ["public"], "write": ["owner"] }))])).await;
            let r = patch(&fx, "bob", &o, json!({ MEMBER: "abcde" })).await;
            expect("no write list, PATCH", r.brief(), "403 forbidden");
            let r = run(&fx, "bob", &o, &format!("set {MEMBER} abcde")).await;
            expect("no write list, set", r.brief(), "403 forbidden");

            // Final and set.
            declare(&fx, json!([with(decl(limit), "final", json!(true))])).await;
            store(&fx, &o, json!({ MEMBER: "old" }));
            let r = put(&fx, "alice", &o, json!({ MEMBER: "abcde" })).await;
            expect("final, PUT", r.brief(), "409 property-final");
            let r = patch(&fx, "alice", &o, json!({ MEMBER: "abcde" })).await;
            expect("final, PATCH", r.brief(), "409 property-final");
            let r = run(&fx, "alice", &o, &format!("set {MEMBER} abcde")).await;
            expect("final, set", r.brief(), "409 property-final");
            assert_eq!(held(&fx, &o), Some(json!("old")), "nothing is stored");

            // Final and set by this call, in its own object and in another.
            for (path, op) in [("first", "set".to_string()), ("second", format!("setat {}/second", fx.root))] {
                fx.put(&format!("{}/{path}", fx.root), json!({ "x": "1" })).await;
                let from = if path == "first" { format!("{}/first", fx.root) } else { fx.o() };
                let r = run(&fx, "alice", &from, &format!("{op} {MEMBER} ab\n{op} {MEMBER} abcde")).await;
                expect(&format!("final and held, {path}"), r.brief(), "409 property-final");
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn an_earlier_refusal_comes_before_the_size() {
    earlier_refusals(Some(4)).await;
}

#[tokio::test]
async fn control_the_earlier_refusals_stand_without_a_limit() {
    earlier_refusals(None).await;
}

/// bob may write MEMBER and not read it: a swap of a large value answers alike whether the member is set.
async fn swaps_of_a_non_reader(limit: Option<u64>) {
    let mut wrong = Vec::new();
    for b in backends() {
        for is_final in [true, false] {
            let fx = fixture(b.store.clone(), false).await;
            let acl = json!({ "read": ["owner"], "write": ["public"] });
            declare(&fx, json!([with(with(decl(limit), "acl", acl), "final", json!(is_final))])).await;
            let (o, absent) = (fx.o(), format!("{}/unset", fx.root));
            fx.put(&absent, json!({ "x": "1" })).await;
            store(&fx, &o, json!({ MEMBER: "old" }));
            for (how, expected) in [("none", None), ("equal", Some("old")), ("other", Some("oth"))] {
                for op in ["set-at-if", "update-at-if"] {
                    // A script swap always names an expected value.
                    let Some(expected) = expected.map(Some).or((op == "set-at-if").then_some(None)) else {
                        continue;
                    };
                    let mut answers = Vec::new();
                    // Where no object is stored, a swap that expects nothing creates one, and no update does.
                    let nothing = format!("{}/nothing", fx.root);
                    let free = (op == "set-at-if" && expected.is_some()).then_some(&nothing);
                    for path in [&o, &absent].into_iter().chain(free) {
                        let before = row(&fx, path);
                        let answer = match op {
                            "set-at-if" => {
                                let (code, message) =
                                    set_at_if(&fx, "bob", path, json!("abcde"), expected.map(|e| json!(e))).await;
                                format!("{code} {}", message.replace(path.as_str(), "PATH"))
                            }
                            _ => {
                                let ops = format!("swap {path} {MEMBER} abcde {}", expected.expect("expected"));
                                run(&fx, "bob", &o, &ops).await.text.replace(path.as_str(), "PATH")
                            }
                        };
                        assert_eq!(row(&fx, path), before, "{how} {op}: nothing is stored");
                        answers.push(answer);
                    }
                    let n = format!("[{}] final={is_final} {op} expected={how}", b.name);
                    if answers.iter().any(|a| *a != answers[0]) {
                        wrong.push(format!("{n}: set, unset and free answer {answers:?}"));
                    }
                    if !answers.iter().all(|a| a.contains("precondition-failed")) {
                        wrong.push(format!("{n}: {answers:?}"));
                    }
                }
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn a_swap_by_a_non_reader_says_nothing_about_a_stored_value() {
    swaps_of_a_non_reader(Some(4)).await;
}

#[tokio::test]
async fn control_a_swap_by_a_non_reader_without_a_limit() {
    swaps_of_a_non_reader(None).await;
}

/// bob may not write: a large value is answered as a small one is.
async fn writes_of_a_non_writer(limit: Option<u64>) {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let cfg = Cfg { atomic, strict: true, folder_rules: true, http: false };
            // Governed creation, so that a path with no object is closed to bob too.
            let fx = Fx::new_with(b.store.clone(), cfg, |e| e.set_governed_creation(true)).await;
            merge_accessor(&fx);
            // Strict binding: the pattern's parent is an object before a verb is deployed on it.
            let policy = json!({ "read": ["owner"], "write": ["owner"], "delete": ["owner"] });
            let r = put(&fx, "alice", &fx.root, json!({ "$policy": policy })).await;
            assert!(r.status.is_success(), "setup: {}", r.text);
            let home = fx.o();
            fx.put(&home, json!({ "x": "1" })).await;
            let folder = format!("{}/folder", fx.root);
            let policy = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
            let r = put(&fx, "alice", &folder, json!({ "$policy": policy })).await;
            assert!(r.status.is_success(), "setup: {}", r.text);
            declare(&fx, json!([decl(limit)])).await;
            let readable = format!("{}/readable", fx.root);
            let hidden = format!("{}/hidden", fx.root);
            for (path, read) in [(&readable, "public"), (&hidden, "owner")] {
                let policy = json!({ "read": [read], "write": ["owner"], "delete": ["owner"] });
                let r = put(&fx, "alice", path, json!({ MEMBER: "old", "$policy": policy })).await;
                assert!(r.status.is_success(), "setup: {}", r.text);
            }
            let absent = format!("{folder}/absent");
            for path in [&readable, &hidden, &absent] {
                let before = row(&fx, path);
                let mut answers = Vec::new();
                for value in ["abc", "abcde"] {
                    let body = json!({ MEMBER: value });
                    let p = patch(&fx, "bob", path, body.clone()).await;
                    let w = put(&fx, "bob", path, body).await;
                    let v = run(&fx, "bob", &home, &format!("setat {path} {MEMBER} {value}")).await;
                    answers.push([p, w, v].map(|r| (r.status, r.text)));
                }
                let n = format!("[{} atomic={atomic}] {}", b.name, path.rsplit('/').next().unwrap_or_default());
                if answers[0] != answers[1] {
                    wrong.push(format!("{n}: small {:?}, large {:?}", answers[0], answers[1]));
                }
                let refused = |(s, t): &(StatusCode, String)| !s.is_success() || t.starts_with("ERR:");
                assert!(answers[0].iter().all(refused), "{n}: setup: bob may not write: {:?}", answers[0]);
                assert_eq!(row(&fx, path), before, "{n}: nothing is stored");
            }
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn a_caller_who_may_not_write_learns_nothing_from_the_size() {
    writes_of_a_non_writer(Some(4)).await;
}

#[tokio::test]
async fn control_a_caller_who_may_not_write_without_a_limit() {
    writes_of_a_non_writer(None).await;
}

/// bob may create an object at a free path. At one he may not read, a large value gets the free path's answer.
#[tokio::test]
async fn a_large_value_does_not_tell_a_hidden_object_from_a_free_path() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([decl(Some(4))])).await;
            let [hidden, listed, free] = ["hidden", "listed", "free"].map(|n| format!("{}/{n}", fx.root));
            for path in [&hidden, &listed] {
                fx.put(path, json!({ "x": "1" })).await;
            }
            let policy = |read: Value| json!({ "read": read, "write": ["owner"], "delete": ["owner"] }).to_string();
            store(&fx, &hidden, json!({ MEMBER: "old", "$policy": policy(json!(["owner"])) }));
            let read = json!(["owner", format!("prop:{MEMBER}")]);
            store(&fx, &listed, json!({ MEMBER: ["x"], "$policy": policy(read) }));
            let (mut answers, mut swaps) = (Vec::new(), Vec::new());
            for path in [&free, &hidden, &listed] {
                let before = row(&fx, path);
                let body = json!({ MEMBER: "abcde" });
                let p = patch(&fx, "bob", path, body.clone()).await;
                let w = put(&fx, "bob", path, body).await;
                let s = run(&fx, "bob", path, &format!("set {MEMBER} abcde")).await;
                let a = run(&fx, "bob", &fx.o(), &format!("setat {path} {MEMBER} abcde")).await;
                answers.push([p, w, s, a].map(|r| format!("{} {}", r.status, r.text.replace(path.as_str(), "PATH"))));
                let mut swapped = Vec::new();
                let large = [None, Some("old"), Some("oth")].map(|e| ("abcde", e));
                let small = [Some("old"), Some("oth")].map(|e| ("abc", e));
                for (value, expected) in large.into_iter().chain(small) {
                    let (code, message) = set_at_if(&fx, "bob", path, json!(value), expected.map(|e| json!(e))).await;
                    swapped.push(format!("{code} {}", message.replace(path.as_str(), "PATH")));
                }
                // An update never creates, so it finds no object at any of the three.
                let want = if atomic { "ERR:unsupported-consistency" } else { "ERR:not-found" };
                for (from, expected) in [(&fx.o(), "old"), (&fx.o(), "oth"), (path, "old"), (path, "oth")] {
                    for value in ["abc", "abcde"] {
                        let r = run(&fx, "bob", from, &format!("swap {path} {MEMBER} {value} {expected}")).await;
                        if r.lines() != [want] {
                            wrong.push(format!("[{} atomic={atomic}] update-at-if {value}: {}", b.name, r.text));
                        }
                        swapped.push(format!("{} {}", r.status, r.text.replace(path.as_str(), "PATH")));
                    }
                }
                swaps.push(swapped);
                assert_eq!(row(&fx, path), before, "{path}: nothing is stored");
            }
            for (n, a) in ["hidden", "listed"].into_iter().zip(&swaps[1..]) {
                if *a != swaps[0] {
                    wrong.push(format!("[{} atomic={atomic}] swaps: free {:?}, {n} {a:?}", b.name, swaps[0]));
                }
            }
            // A swap that expects nothing holds at a free path, so its size is refused. The others fail first.
            let failed = ["precondition-failed"; 4];
            let codes = ["object-too-large"].into_iter().chain(failed);
            if !swaps[0].iter().zip(codes).all(|(a, code)| a.starts_with(code)) {
                wrong.push(format!("[{} atomic={atomic}] swaps: free {:?}", b.name, swaps[0]));
            }
            for (n, a) in ["hidden", "listed"].into_iter().zip(&answers[1..]) {
                if *a != answers[0] {
                    wrong.push(format!("[{} atomic={atomic}] free {:?}, {n} {a:?}", b.name, answers[0]));
                }
            }
            if !answers[0].iter().all(|a| a.contains("object-too-large")) {
                wrong.push(format!("[{} atomic={atomic}] free {:?}", b.name, answers[0]));
            }
        }
    }
    clean(wrong);
}

/// Below a folder whose `create` list names bob and not carol: a hidden object answers each of them as a free path,
/// and carol is refused before the size counts.
#[tokio::test]
async fn a_large_value_below_a_folder_with_a_create_list() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for reads in ["public", "owner"] {
                let cfg = Cfg { atomic, folder_rules: true, ..Cfg::default() };
                let fx = Fx::new(b.store.clone(), cfg).await;
                merge_accessor(&fx);
                fx.put(&fx.o(), json!({ "x": "1" })).await;
                declare(&fx, json!([decl(Some(4))])).await;
                let folder = json!({
                    "inherit": true, "read": [reads], "create": ["sub:bob"], "write": ["owner"], "delete": ["owner"]
                });
                let [free, hidden] = ["free", "hidden"].map(|n| format!("{}/{n}", fx.root));
                let mut body = json!({ MEMBER: "old" });
                if reads == "public" {
                    body["$policy"] = json!({ "read": ["owner"], "write": ["owner"], "delete": ["owner"] });
                }
                let r = put(&fx, "alice", &hidden, body).await;
                assert!(r.status.is_success(), "setup: {}", r.text);
                // After the object: the list does not name alice either.
                let r = put(&fx, "alice", &fx.root, json!({ "$policy": folder })).await;
                assert!(r.status.is_success(), "setup: {}", r.text);
                for who in ["bob", "carol"] {
                    let n = format!("[{} atomic={atomic}] read={reads} {who}", b.name);
                    let mut told = Vec::new();
                    for path in [&free, &hidden] {
                        let before = row(&fx, path);
                        let mut by_value = Vec::new();
                        // A small value from bob creates the object at the free path, so he sends the large one alone.
                        for value in if who == "bob" { &["abcde"][..] } else { &["abcde", "abc"][..] } {
                            let body = json!({ MEMBER: value });
                            let p = patch(&fx, who, path, body.clone()).await;
                            let w = put(&fx, who, path, body).await;
                            let s = run(&fx, who, path, &format!("set {MEMBER} {value}")).await;
                            let a = run(&fx, who, &fx.o(), &format!("setat {path} {MEMBER} {value}")).await;
                            let mut answers: Vec<String> = [p, w, s, a]
                                .map(|r| format!("{} {}", r.status, r.text.replace(path.as_str(), "PATH")))
                                .into();
                            let (code, m) = set_at_if(&fx, who, path, json!(value), None).await;
                            answers.push(format!("{code} {}", m.replace(path.as_str(), "PATH")));
                            by_value.push(answers);
                        }
                        let mut failed = Vec::new();
                        for (value, expected) in [("abc", "old"), ("abc", "oth"), ("abcde", "old"), ("abcde", "oth")] {
                            let (code, m) = set_at_if(&fx, who, path, json!(value), Some(json!(expected))).await;
                            failed.push(format!("{code} {}", m.replace(path.as_str(), "PATH")));
                        }
                        assert_eq!(row(&fx, path), before, "{n} {path}: nothing is stored");
                        told.push((by_value, failed));
                    }
                    if told[0] != told[1] {
                        wrong.push(format!("{n}: free {:?}, hidden {:?}", told[0], told[1]));
                    }
                    let (by_value, failed) = &told[0];
                    let sized = by_value[0].iter().filter(|a| a.contains("object-too-large")).count();
                    if sized != if who == "bob" { 5 } else { 0 } || by_value.iter().any(|v| *v != by_value[0]) {
                        wrong.push(format!("{n}: {by_value:?}"));
                    }
                    if failed.iter().any(|a| *a != failed[0]) || failed[0].starts_with("precondition") != (who == "bob")
                    {
                        wrong.push(format!("{n}: swaps {failed:?}"));
                    }
                }
            }
        }
    }
    clean(wrong);
}

// ---- several declarations -----------------------------------------------------------------------------

#[tokio::test]
async fn the_smallest_limit_of_one_level_applies() {
    for b in backends() {
        for atomic in LEVELS {
            for (wide, spec) in [(4, 10), (10, 4)] {
                let n = format!("[{} atomic={atomic}] wide={wide} spec={spec}", b.name);
                let fx = fixture(b.store.clone(), atomic).await;
                declare(&fx, json!([decl(Some(wide))])).await;
                declare_at(&fx, &format!("{}:spec", fx.o()), json!([decl(Some(spec))])).await;
                let r = patch(&fx, "alice", &fx.o(), json!({ MEMBER: "abcd" })).await;
                assert!(r.status.is_success(), "{n} fits both: {}", r.brief());
                let r = patch(&fx, "alice", &fx.o(), json!({ MEMBER: "abcde" })).await;
                assert!(r.too_large(), "{n} over the smaller: {}", r.brief());
                assert_eq!(held(&fx, &fx.o()), Some(json!("abcd")), "{n}");
            }
        }
    }
}

// Another verb cannot save a second shared declaration of a name (management.rs, ADR-0220's 409), so two exist
// only within one verb, or where a native registers beside a saved one.

fn shared_decl(limit: Option<u64>) -> Value {
    with(decl(limit), "scope", json!("shared"))
}

#[tokio::test]
async fn control_another_verb_cannot_save_a_second_shared_declaration() {
    for b in backends() {
        let fx = fixture(b.store.clone(), false).await;
        declare(&fx, json!([shared_decl(None)])).await;
        let r = props(&fx, &format!("{}/{{id}}:second", fx.root), json!([shared_decl(None)])).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "[{}] {}", b.name, r.text);
    }
}

/// One verb declaring MEMBER twice, then the refusals of a value over the smaller limit.
async fn one_verb_declaring_a_shared_name_twice(first: Option<u64>, second: Option<u64>) {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}] first={first:?} second={second:?}", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([shared_decl(first), shared_decl(second)])).await;
            let stored = || shared_row(&fx).get(MEMBER).cloned();
            let r = run(&fx, "alice", &fx.o(), &format!("set {MEMBER} abcd")).await;
            assert_eq!(r.lines(), ["ok"], "{n} fits");
            let r = run(&fx, "alice", &fx.o(), &format!("set {MEMBER} abcde")).await;
            let want = if first.or(second).is_some() { "ERR:object-too-large" } else { "ok" };
            assert_eq!(r.lines(), [want], "{n} over");
            let held = if want == "ok" { "abcde" } else { "abcd" };
            assert_eq!(stored(), Some(json!(held)), "{n}");
        }
    }
}

#[tokio::test]
async fn control_one_verb_may_declare_a_shared_name_twice() {
    one_verb_declaring_a_shared_name_twice(None, None).await;
}

#[tokio::test]
async fn the_smallest_limit_of_a_twice_declared_shared_name_applies() {
    one_verb_declaring_a_shared_name_twice(Some(4), Some(10)).await;
    one_verb_declaring_a_shared_name_twice(Some(10), Some(4)).await;
}

#[tokio::test]
async fn a_limit_of_one_shared_declaration_applies_beside_another() {
    one_verb_declaring_a_shared_name_twice(Some(4), None).await;
    one_verb_declaring_a_shared_name_twice(None, Some(4)).await;
}

/// A native registered beside a saved shared declaration: its write list and the saved limit both apply.
async fn a_native_beside_a_shared_declaration(limit: Option<u64>) {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}] limit={limit:?}", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            declare(&fx, json!([shared_decl(limit)])).await;
            let alice_only = json!({ "read": ["public"], "write": ["sub:alice"] });
            let record: PropertyDefRecord =
                serde_json::from_value(with(shared_decl(None), "acl", alice_only)).expect("record");
            let mut spec = action_spec(Vec::new());
            spec.data_properties = vec![record.to_def()];
            let idle: NativeHandler = Arc::new(|_| Ok(Vec::new()));
            fx.exec.register_native_verb(&format!("{}/{{id}}:nat", fx.root), spec, idle);

            let o = fx.o();
            let r = run(&fx, "bob", &o, &format!("set {MEMBER} ab")).await;
            assert_eq!(r.brief(), "403 forbidden", "{n} the native's declaration is in force");
            let r = run(&fx, "alice", &o, &format!("set {MEMBER} abcde")).await;
            let want = if limit.is_some() { "ERR:object-too-large" } else { "ok" };
            assert_eq!(r.lines(), [want], "{n}");
        }
    }
}

#[tokio::test]
async fn control_a_native_can_share_a_name_with_a_saved_declaration() {
    a_native_beside_a_shared_declaration(None).await;
}

#[tokio::test]
async fn a_saved_shared_limit_applies_beside_a_natives_declaration() {
    a_native_beside_a_shared_declaration(Some(4)).await;
}

/// The atomic level's answer to a swap, which the over-limit rows expect too.
#[tokio::test]
async fn control_update_at_if_is_not_admitted_under_atomic_invocation() {
    for b in backends() {
        let fx = fixture(b.store.clone(), true).await;
        let o = fx.o();
        store(&fx, &o, json!({ MEMBER: "old" }));
        let r = run(&fx, "alice", &o, &format!("swap {o} {MEMBER} ab old")).await;
        assert_eq!(r.lines(), ["ERR:unsupported-consistency"], "[{}] {}", b.name, r.status);
        assert_eq!(held(&fx, &o), Some(json!("old")), "[{}]", b.name);
    }
}

/// An inherited rule at `{root}` refuses, and the nearer one at `{root}/{id}` replaces it.
async fn a_nearer_level(far: Value, near: Value, refused: &str) {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}]", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            declare_at(&fx, &format!("{}:far", fx.root), json!([with(far.clone(), "inherit", json!(true))])).await;
            let r = patch(&fx, "alice", &fx.o(), json!({ MEMBER: "abcde" })).await;
            assert_eq!(r.brief(), refused, "{n} the further rule applies");
            declare(&fx, json!([near.clone()])).await;
            let r = patch(&fx, "alice", &fx.o(), json!({ MEMBER: "abcde" })).await;
            assert!(r.status.is_success(), "{n} the nearer rule replaces it: {}", r.brief());
        }
    }
}

#[tokio::test]
async fn a_nearer_limit_replaces_a_further_one() {
    a_nearer_level(decl(Some(4)), decl(Some(10)), "413 object-too-large").await;
}

#[tokio::test]
async fn control_a_nearer_rule_replaces_a_further_one() {
    let closed = with(decl(None), "acl", json!({ "read": ["public"], "write": ["sub:nobody"] }));
    a_nearer_level(closed, decl(None), "403 forbidden").await;
}

// ---- stored values ------------------------------------------------------------------------------------

#[tokio::test]
async fn a_value_stored_before_the_limit_is_read_and_not_written_again() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{} atomic={atomic}]", b.name);
            let fx = fixture(b.store.clone(), atomic).await;
            let o = fx.o();
            store(&fx, &o, json!({ MEMBER: "long-value" }));
            declare(&fx, json!([decl(Some(4))])).await;

            let r = req(&fx, "alice", "GET", &format!("/act/{o}"), JSON, "").await;
            assert_eq!(r.json[MEMBER], "long-value", "{n} read");
            let prefix = format!("/act?prefix={}/", fx.root);
            let r = req(&fx, "alice", "GET", &format!("{prefix}&readMask={MEMBER}"), JSON, "").await;
            assert!(r.text.contains("long-value"), "{n} listed: {}", r.text);
            let r = req(&fx, "alice", "GET", &format!("{prefix}&filter={MEMBER}%3Dlong-value"), JSON, "").await;
            assert!(r.text.contains(&o), "{n} queried: {}", r.text);

            let r = patch(&fx, "alice", &o, json!({ MEMBER: "long-value" })).await;
            assert!(r.too_large(), "{n} the same value again: {}", r.brief());
            let r = put(&fx, "alice", &o, json!({ "x": "1", MEMBER: "long-value" })).await;
            assert!(r.too_large(), "{n} the whole object again: {}", r.brief());
            let r = patch(&fx, "alice", &o, json!({ "x": "2" })).await;
            assert!(r.status.is_success(), "{n} another property: {}", r.brief());
            let r = run(&fx, "alice", &o, "set note n").await;
            assert_eq!(r.lines(), ["ok"], "{n} another property from a verb");
            assert_eq!(held(&fx, &o), Some(json!("long-value")), "{n} stays");
        }
    }
}

#[tokio::test]
async fn an_inherited_value_over_the_limit_is_read() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false).await;
        let parent = format!("{}/ws", fx.root);
        let child = format!("{parent}/o");
        fx.put(&parent, json!({ MEMBER: "long-value" })).await;
        fx.put(&child, json!({ "x": "1" })).await;
        declare_at(&fx, &format!("{child}:keep"), json!([with(decl(Some(4)), "inherit", json!(true))])).await;
        let r = req(&fx, "alice", "GET", &format!("/act/{child}"), JSON, "").await;
        assert_eq!(r.json[MEMBER], "long-value", "[{n}] inherited: {}", r.text);
    }
}
