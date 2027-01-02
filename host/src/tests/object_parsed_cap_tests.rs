//! The parsed size of one object is capped when it is written (restactd#2360, ADR-0136): every write path refuses a
//! write whose object would pass 24 MiB parsed with `413` `object-too-large`, and stores nothing of it.
//!
//! Names start `object_parsed_cap_`. Every cell runs on [backends] (Mem, Fs and, with the `postgres` feature and
//! `RESTACT_DATABASE_URL`, PostgreSQL). Sizes are chosen far from the limit; the edge itself is in
//! `object_parsed_limit_tests`.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::Store;
use crate::tests::grants_tests::{backends, state_on, token, uniq};
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

/// Records well over the cap, though well under the stored byte and object-count ceilings.
pub(super) const OVER: usize = 50_000;
/// Records well under the cap.
pub(super) const UNDER: usize = 18_000;
/// Records under the cap alone and over it twice.
pub(super) const HALF: usize = 22_000;
/// A string that no refusal may echo.
const MARKER: &str = "q7marker";

/// An array of `n` small records.
pub(super) fn records(n: usize) -> Value {
    Value::Array((0..n).map(|_| json!({"x": 1, "y": 2})).collect())
}

fn body_of(members: &[(&str, usize)]) -> Vec<u8> {
    let m: serde_json::Map<String, Value> = members.iter().map(|(k, n)| (k.to_string(), records(*n))).collect();
    let mut m = Value::Object(m);
    m["tag"] = json!(MARKER);
    serde_json::to_vec(&m).expect("body")
}

pub(super) fn assert_cap_detail(detail: &str, what: &str) {
    assert!(
        detail.contains("25165824") || detail.contains("24 MiB"),
        "{what}: the refusal names the limit, got {detail:?}"
    );
    assert!(!detail.contains(MARKER) && detail.len() < 300, "{what}: the refusal never carries content: {detail:?}");
}

pub(super) fn tag() -> String {
    uniq("pc").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

pub(super) struct R {
    pub(super) status: StatusCode,
    json: Value,
    pub(super) text: String,
    pub(super) text_full: String,
}

pub(super) async fn rq(st: &Arc<crate::app_state::AppState>, method: &str, uri: &str, tok: &str, body: Vec<u8>) -> R {
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request");
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let text_full = String::from_utf8_lossy(&bytes).into_owned();
    let text = text_full.chars().take(400).collect();
    R { status, json, text, text_full }
}

fn assert_413(r: &R, what: &str) {
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "object-too-large", "{what}: {}", r.text);
    assert_cap_detail(r.json["detail"].as_str().unwrap_or(""), what);
}

fn empty(store: &Arc<dyn Store>, path: &str) -> bool {
    store.get_attrs(path).map(|m| m.is_empty()).unwrap_or(true)
}

// ---- data plane ------------------------------------------------------------------------------------------------

async fn object_parsed_cap_put_over_it_is_413_and_stores_nothing() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        // Control first: a write under the cap is stored, so the route is live.
        let r = rq(&st, "PUT", &format!("/act/{t}/under"), &alice, body_of(&[("k", UNDER)])).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] under the cap: {}", r.text);

        let over = format!("{t}/over");
        let r = rq(&st, "PUT", &format!("/act/{over}"), &alice, body_of(&[("k", OVER)])).await;
        assert_413(&r, &format!("[{n}] PUT create"));
        assert!(empty(&b.store, &over), "[{n}] a refused PUT stored something");

        // A second PUT merges, so the merged object is what is held to the cap.
        let path = format!("{t}/merge");
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, body_of(&[("a", HALF)])).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] first half: {}", r.text);
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, body_of(&[("b", HALF)])).await;
        assert_413(&r, &format!("[{n}] second half"));
        let stored = b.store.get_attrs(&path).expect("attrs");
        assert!(
            stored.contains_key("a") && !stored.contains_key("b"),
            "[{n}] the refused PUT changed the object: {:?}",
            stored.keys().collect::<Vec<_>>()
        );
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, br#"{"small":"1"}"#.to_vec()).await;
        assert!(r.status.is_success(), "[{n}] a small write beside it: {} {}", r.status, r.text);
    }
}

/// Control: a list of small records of numeric fields is ordinary data and stays admitted.
async fn object_parsed_cap_control_six_field_records_are_admitted() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let one = json!({"a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6});
        let body = serde_json::to_vec(&json!({ "k": vec![one; 16_500] })).expect("body");
        let r = rq(&st, "PUT", &format!("/act/{}/recs", tag()), &alice, body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    }
}

/// Control: a full stored-size array of numbers is ordinary data and stays admitted.
async fn object_parsed_cap_control_a_full_array_of_numbers_is_admitted() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let body = serde_json::to_vec(&json!({ "k": vec![0u8; 500_000] })).expect("body");
        let r = rq(&st, "PUT", &format!("/act/{}/nums", tag()), &alice, body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    }
}

/// An object stored over the cap by an older build is readable, refuses writes that leave it over, and accepts one
/// that brings it under.
async fn object_parsed_cap_an_object_already_over_it_reads_and_can_only_shrink() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let path = format!("{}/old", tag());
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, br#"{"a":"1"}"#.to_vec()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let mut attrs = b.store.get_attrs(&path).expect("attrs");
        attrs.insert("big".into(), records(OVER));
        b.store.put_attrs(&path, &attrs).expect("write past the cap");

        let r = rq(&st, "GET", &format!("/act/{path}"), &alice, vec![]).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] an over-cap object reads: {}", r.text);
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, br#"{"a":"2"}"#.to_vec()).await;
        assert_413(&r, &format!("[{n}] PUT leaving it over"));
        assert_eq!(b.store.get_attrs(&path).expect("attrs").get("a"), Some(&json!("1")), "[{n}] nothing written");
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, br#"{"big":"small now"}"#.to_vec()).await;
        assert!(r.status.is_success(), "[{n}] the shrinking write: {} {}", r.status, r.text);
    }
}

// ---- verbs, embedders ------------------------------------------------------------------------------------------

fn line_of(r: Result<(), crate::InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// One command per line: `set n count`, `setat p n count`, and `grow p n count`, which writes past every check the
/// way a concurrent writer's commit does.
fn interpreter(store: Arc<dyn Store>) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out: Vec<String> = Vec::new();
        for line in input.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = line.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let count = |i: usize| a(i).parse::<usize>().unwrap_or(0);
            out.push(match w[0] {
                "set" => line_of(ctx.set_value(a(1), &records(count(2)))),
                "setat" => line_of(ctx.set_value_at(a(1), a(2), &records(count(3)))),
                "grow" | "growtext" => {
                    let mut attrs = store.get_attrs(a(1)).unwrap_or_default();
                    let v = if w[0] == "grow" { records(count(3)) } else { json!("x".repeat(count(3))) };
                    attrs.insert(a(2).to_string(), v);
                    store.put_attrs(a(1), &attrs).expect("grow");
                    "grown".to_string()
                }
                other => format!("ERR:invalid-input:unknown command {other}"),
            });
        }
        Ok(out.join("\n").into_bytes())
    })
}

struct Fx {
    exec: Arc<WasmtimeExecutor>,
    store: Arc<dyn Store>,
    root: String,
}

fn alice() -> crate::auth::Principal {
    crate::tests::nul_refusal_tests::principal("alice")
}

impl Fx {
    fn new(store: Arc<dyn Store>, atomic: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        let root = tag();
        let mut s = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
        s.granted_data = true;
        s.limits.wall_clock_ms = 60_000;
        s.data_properties = ["sa", "sb"]
            .into_iter()
            .map(|name| PropertyDef {
                name: name.into(),
                scope: PropScope::Shared,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
            })
            .collect();
        exec.register_native_verb(&format!("{root}/{{id}}:run"), s, interpreter(store.clone()));
        Fx { exec: Arc::new(exec), store, root }
    }

    fn path(&self, leaf: &str) -> String {
        format!("{}/{leaf}", self.root)
    }

    fn put_small(&self, leaf: &str) {
        self.exec
            .object_put(&self.path(leaf), &alice(), [("x".to_string(), json!("1"))].into_iter().collect(), None)
            .expect("seed object");
    }

    fn invoke(&self, leaf: &str, script: &str) -> Result<Vec<String>, InvokeError> {
        self.exec
            .invoke(&format!("{}:run", self.path(leaf)), Some(VerbKind::Action), &alice(), script.as_bytes().to_vec())
            .map(|o| String::from_utf8_lossy(&o).lines().map(String::from).collect())
    }

    fn has(&self, leaf: &str, name: &str) -> bool {
        self.store.get_attrs(&self.path(leaf)).unwrap_or_default().contains_key(name)
    }
}

fn assert_cap_line(line: &str, what: &str) {
    let detail = line
        .strip_prefix("ERR:object-too-large:")
        .unwrap_or_else(|| panic!("{what}: expected object-too-large, got {:.200}", line));
    assert_cap_detail(detail, what);
}

async fn object_parsed_cap_native_set_and_set_at_over_it_fail_the_call_and_store_nothing() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            f.put_small("o1");
            f.put_small("o2");
            let other = f.path("o2");

            let out = f.invoke("o1", &format!("set ok {UNDER}\nsetat {other} ok {UNDER}")).expect("control");
            assert_eq!(out, ["ok", "ok"], "[{n}] writes under the cap");

            // Fresh objects, so the object-count ceiling is not what refuses.
            f.put_small("o4");
            f.put_small("o5");
            let fresh = f.path("o5");
            let out = f.invoke("o4", &format!("set big {OVER}\nsetat {fresh} big {OVER}")).expect("invocation");
            assert_eq!(out.len(), 2, "[{n}] {out:?}");
            assert_cap_line(&out[0], &format!("[{n}] set"));
            assert_cap_line(&out[1], &format!("[{n}] set-at"));
            assert!(!f.has("o4", "big") && !f.has("o5", "big"), "[{n}] a refused write stored its value");

            // Two values under the cap each, over it together, in one call.
            f.put_small("o3");
            let out = f.invoke("o3", &format!("set a {HALF}\nset b {HALF}")).expect("invocation");
            assert_eq!(out[0], "ok", "[{n}] the first half fits");
            assert_cap_line(&out[1], &format!("[{n}] the second half"));
            assert!(!f.has("o3", "b"), "[{n}] the refused half was stored");
        }
    }
}

async fn object_parsed_cap_shared_properties_are_held_to_it() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            f.put_small("o1");
            let out = f.invoke("o1", &format!("set sa {HALF}")).expect("first");
            assert_eq!(out, ["ok"], "[{n}] control: a shared value under the cap");
            let out = f.invoke("o1", &format!("set sb {HALF}")).expect("second");
            assert_cap_line(&out[0], &format!("[{n}] shared properties together"));
            let out = f.invoke("o1", "set sb 0").expect("control: the record stays writable");
            assert_eq!(out, ["ok"], "[{n}]");
        }
    }
}

/// Other writes grow the object between the call and the commit: the over-cap write is not stored and the call
/// answers as it does for the stored byte cap (`ctl`); under atomic invocation the whole set is discarded (ADR-0046).
async fn object_parsed_cap_growth_between_call_and_commit_is_not_stored() {
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            let shared = format!("@shared/{}/{{id}}", f.root);
            // (object the write goes to, its stored key, the command writing `k` into it)
            let targets = [
                ("bound", f.path("bound"), "set k".to_string()),
                ("foreign", f.path("foreign"), format!("setat {} k", f.path("foreign"))),
                ("shared", shared, "set sa".to_string()),
            ];
            for leaf in ["ctl", "ctlside", "bound", "boundside", "foreign", "foreignside", "shared", "sharedside"] {
                f.put_small(leaf);
            }
            let script =
                |write: &str, side: &str, grow: String| format!("{write} {HALF}\nsetat {} s 1\n{grow}", f.path(side));
            let ctl = f.invoke("ctl", &script("set k", "ctlside", format!("growtext {} g 1100000", f.path("ctl"))));
            assert!(f.has("ctl", "g") && !f.has("ctl", "k"), "[{n}] control: the commit sees the grown row");
            assert!(!atomic || !f.has("ctlside", "s"), "[{n}] control: an atomic set is discarded whole");

            for (name, key, write) in &targets {
                let side = format!("{name}side");
                let got = f.invoke(name, &script(write, &side, format!("grow {key} g {HALF}")));
                assert_eq!(format!("{got:?}"), format!("{ctl:?}"), "[{n}] {name}: the answer");
                let stored = f.store.get_attrs(key).unwrap_or_default();
                assert_eq!(stored.get("g"), Some(&records(HALF)), "[{n}] {name}: the other writer's value");
                assert!(!stored.contains_key("k") && !stored.contains_key("sa"), "[{n}] {name}: over the cap, stored");
                assert!(!atomic || !f.has(&side, "s"), "[{n}] {name}: an atomic set is discarded whole");
            }
        }
    }
}

async fn object_parsed_cap_an_embedder_put_over_it_is_refused() {
    for b in backends() {
        let n = b.name;
        let f = Fx::new(b.store.clone(), false);
        let attrs = |c| [("k".to_string(), records(c))].into_iter().collect::<crate::store::Attrs>();
        f.exec.object_put(&f.path("under"), &alice(), attrs(UNDER), None).expect("control: under the cap");
        match f.exec.object_put(&f.path("over"), &alice(), attrs(OVER), None) {
            Err(InvokeError::TooLarge(m)) => assert_cap_detail(&m, &format!("[{n}] object_put")),
            other => panic!("[{n}] expected object-too-large, got {other:?}"),
        }
        assert!(empty(&f.store, &f.path("over")), "[{n}] a refused put stored something");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn object_parsed_cap_write_paths() {
    crate::tests::test_support::run_async_cases!(
        object_parsed_cap_put_over_it_is_413_and_stores_nothing,
        object_parsed_cap_control_a_full_array_of_numbers_is_admitted,
        object_parsed_cap_control_six_field_records_are_admitted,
        object_parsed_cap_an_object_already_over_it_reads_and_can_only_shrink,
        object_parsed_cap_native_set_and_set_at_over_it_fail_the_call_and_store_nothing,
        object_parsed_cap_shared_properties_are_held_to_it,
        object_parsed_cap_growth_between_call_and_commit_is_not_stored,
        object_parsed_cap_an_embedder_put_over_it_is_refused,
    );
}
