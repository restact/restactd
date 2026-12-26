//! The `publish` list of an object's `$policy` as a record (ADR-0223 D1 to D5, D10): which entries are taken, how they
//! are stored, and what `?meta=policy` answers. Whether a publish is admitted is not tested here.
//!
//! The record cases run on every store of `grants_tests::backends()`, in process and through `ProcessExecutor`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{Attrs, FsStore, MemStore, Store};
use crate::tests::compile_deploy_tests::wat_unique;
use crate::tests::grants_tests::{backends, token, uniq, Backend, Scratch, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const PROBE_REL: &str = "../examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm";
const JSON: &str = "application/json";

// ---- rig --------------------------------------------------------------------------------------------

struct Out {
    status: StatusCode,
    text: String,
    json: Value,
}

impl Out {
    fn code(&self) -> &str {
        self.json["restact_code"].as_str().unwrap_or("")
    }
    fn detail(&self) -> &str {
        self.json["detail"].as_str().unwrap_or("")
    }
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, bearer: &str, ctype: &str, body: Vec<u8>) -> Out {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body))
        .expect("request");
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Out { status, text, json }
}

#[derive(Clone, Copy)]
struct Cfg {
    inherit: bool,
    events: bool,
    /// The operator default; `None` is the built-in one.
    default: Option<&'static str>,
}

const PLAIN: Cfg = Cfg { inherit: false, events: true, default: None };

/// One store behind one executor backend. alice owns what the cases create.
struct Rig {
    name: String,
    tag: String,
    st: Arc<AppState>,
    store: Arc<dyn Store>,
    alice: String,
    bob: String,
    _scratch: Scratch,
}

/// Every store, in process and through `ProcessExecutor`. The backends are returned to be kept alive.
fn rigs(cfg: Cfg) -> (Vec<Backend>, Vec<Rig>) {
    let stores = backends();
    let mut out = Vec::new();
    for b in &stores {
        for process in [false, true] {
            let tag = uniq("pl");
            let mut inner = WasmtimeExecutor::new(b.store.clone()).expect("executor");
            inner.set_policy_inheritance(cfg.inherit);
            inner.set_events_enabled(cfg.events);
            if let Some(text) = cfg.default {
                inner.set_publish_default(text).expect("publish default");
            }
            let exec: Arc<dyn Executor> = if process {
                let mut pe = ProcessExecutor::new(inner, None).expect("process executor");
                pe.set_confinement(None);
                Arc::new(pe)
            } else {
                Arc::new(inner)
            };
            let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = b.store.clone();
            st.policy_inheritance = cfg.inherit;
            st.events_enabled = cfg.events;
            out.push(Rig {
                name: format!("{} process={process}", b.name),
                _scratch: b.scratch(&tag),
                tag,
                st: Arc::new(st),
                store: b.store.clone(),
                alice: token("alice"),
                bob: token("bob"),
            });
        }
    }
    (stores, out)
}

impl Rig {
    fn path(&self, rest: &str) -> String {
        format!("{}/{rest}", self.tag)
    }

    async fn put_text(&self, who: &str, rest: &str, body: String) -> Out {
        send(&self.st, "PUT", &format!("/act/{}", self.path(rest)), who, JSON, body.into_bytes()).await
    }

    /// alice writes `rest` with this `$policy`.
    async fn put_policy(&self, rest: &str, policy: &Value) -> Out {
        self.put_text(&self.alice, rest, json!({"k": "v", "$policy": policy}).to_string()).await
    }

    /// A write the case depends on and which is accepted without the `publish` member.
    async fn must_put(&self, rest: &str, body: Value) {
        let r = self.put_text(&self.alice, rest, body.to_string()).await;
        assert!(r.status.is_success(), "[{}] control: PUT {rest}: {} {}", self.name, r.status, r.text);
    }

    async fn meta(&self, rest: &str, raw: bool) -> Value {
        let uri = format!("/act/{}?meta=policy{}", self.path(rest), if raw { "&raw=1" } else { "" });
        let r = send(&self.st, "GET", &uri, &self.alice, JSON, Vec::new()).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] control: GET {uri}: {}", self.name, r.text);
        r.json
    }

    /// The stored `$policy` text, or `None` where the object has none or is absent.
    fn stored(&self, rest: &str) -> Option<String> {
        let attrs = self.store.get_attrs(&self.path(rest)).expect("store read");
        attrs.get("$policy").and_then(Value::as_str).map(str::to_string)
    }

    fn absent(&self, rest: &str) -> bool {
        self.store.get_attrs(&self.path(rest)).expect("store read").is_empty()
    }
}

/// Fails once with every line collected.
fn report(failures: Vec<String>) {
    assert!(failures.is_empty(), "{} failed:\n  {}", failures.len(), failures.join("\n  "));
}

fn with_publish(publish: &Value) -> Value {
    json!({"read": ["public"], "publish": publish})
}

fn built_in_default() -> Value {
    json!(["owner", "code:owner"])
}

fn subs(n: usize) -> Value {
    (0..n).map(|i| format!("sub:u{i}")).collect::<Vec<_>>().into()
}

/// `head`, then `a` up to `len` bytes in all, then `tail`.
fn sized(head: &str, len: usize, tail: &str) -> String {
    format!("{head}{}{tail}", "a".repeat(len - head.len() - tail.len()))
}

// ---- the lists --------------------------------------------------------------------------------------

/// Lists that are taken and come back exactly as written.
fn accepted() -> Vec<(&'static str, Value)> {
    vec![
        ("public", json!(["public"])),
        ("owner", json!(["owner"])),
        ("sub:", json!(["sub:ops"])),
        ("role:", json!(["role:editor"])),
        ("group:", json!(["group:team"])),
        ("scope:", json!(["scope:rooms"])),
        ("claim:", json!(["claim:team=red"])),
        ("prop:", json!(["prop:speaker"])),
        ("code:owner", json!(["code:owner"])),
        ("code:sub:", json!(["code:sub:ops"])),
        ("code with a verb", json!([{"code": "owner", "verb": "rooms/{id}:say"}])),
        ("code with a concrete verb", json!([{"code": "sub:ops", "verb": "rooms/42:say"}])),
        ("code with a principal", json!([{"code": "sub:ops", "principal": "group:team"}])),
        (
            "code, verb and principal",
            json!([{"code": "sub:ops", "verb": "rooms/{id}:say", "principal": "prop:speaker"}]),
        ),
        ("several forms in order", json!(["code:sub:ops", {"code": "owner", "verb": "rooms/{id}:say"}, "owner"])),
        ("64 entries", subs(64)),
        ("a string of 512 bytes", json!([sized("sub:", 512, "")])),
        ("a code of 512 bytes", json!([{"code": sized("sub:", 512, ""), "principal": "owner"}])),
        ("a verb of 512 bytes", json!([{"code": "owner", "verb": sized("rooms/", 512, ":say")}])),
        ("a principal of 512 bytes", json!([{"code": "owner", "principal": sized("sub:", 512, "")}])),
    ]
}

fn refused() -> Vec<(&'static str, Value)> {
    let route = "rooms/{id}:say";
    vec![
        ("an empty list", json!([])),
        ("65 entries", subs(65)),
        ("a string of 513 bytes", json!([sized("sub:", 513, "")])),
        ("a code: string of 513 bytes", json!([sized("code:sub:", 513, "")])),
        ("a code of 513 bytes", json!([{"code": sized("sub:", 513, ""), "principal": "owner"}])),
        ("a verb of 513 bytes", json!([{"code": "owner", "verb": sized("rooms/", 513, ":say")}])),
        ("a principal of 513 bytes", json!([{"code": "owner", "principal": sized("sub:", 513, "")}])),
        ("sub: with a blank name", json!(["sub: "])),
        ("code sub: with a blank name", json!(["code:sub: "])),
        ("a code with a blank id", json!([{"code": "sub: ", "principal": "owner"}])),
        ("a principal with a blank name", json!([{"code": "owner", "principal": "role: "}])),
        ("claim: with a blank name", json!(["claim: =red"])),
        ("an unknown matcher", json!(["everybody"])),
        ("an unknown matcher after a good one", json!(["owner", "everybody"])),
        ("an empty string", json!([""])),
        ("sub: without a name", json!(["sub:"])),
        ("role: without a name", json!(["role:"])),
        ("group: without a name", json!(["group:"])),
        ("scope: without a name", json!(["scope:"])),
        ("claim: without a name", json!(["claim:"])),
        ("claim: with an empty name", json!(["claim:=red"])),
        ("prop: without a name", json!(["prop:"])),
        ("code: without an author", json!(["code:"])),
        ("code:sub: without a name", json!(["code:sub:"])),
        ("code: with another matcher", json!(["code:public"])),
        ("a bare route", json!([route])),
        ("an unknown member in an entry", json!([{"code": "owner", "verb": route, "note": "x"}])),
        ("an empty entry object", json!([{}])),
        ("a verb without code", json!([{"verb": route}])),
        ("a principal without code", json!([{"principal": "owner"}])),
        ("code alone", json!([{"code": "owner"}])),
        ("an empty code", json!([{"code": "", "verb": route}])),
        ("an empty verb", json!([{"code": "owner", "verb": ""}])),
        ("an empty principal", json!([{"code": "owner", "principal": ""}])),
        ("a null verb beside a principal", json!([{"code": "owner", "verb": null, "principal": "owner"}])),
        ("a verb that is no string", json!([{"code": "owner", "verb": 7}])),
        ("a verb without a verb name", json!([{"code": "owner", "verb": "rooms/{id}"}])),
        ("a verb with an empty verb name", json!([{"code": "owner", "verb": "rooms/{id}:"}])),
        ("a route with a wildcard segment", json!([{"code": "owner", "verb": "rooms/*:say"}])),
        ("a route with a wildcard object", json!([{"code": "owner", "verb": "*:say"}])),
        ("code public", json!([{"code": "public", "verb": route}])),
        ("code role:", json!([{"code": "role:editor", "verb": route}])),
        ("code with the code: prefix", json!([{"code": "code:owner", "verb": route}])),
        ("code sub: without a name", json!([{"code": "sub:", "verb": route}])),
        ("a principal with a code: entry", json!([{"code": "owner", "principal": "code:owner"}])),
        ("a principal with an unknown matcher", json!([{"code": "owner", "principal": "everybody"}])),
        ("a principal without a name", json!([{"code": "owner", "principal": "sub:"}])),
        ("a principal list", json!([{"code": "owner", "principal": ["owner"]}])),
        ("a number entry", json!([5])),
        ("a boolean entry", json!([true])),
        ("a null entry", json!([null])),
        ("a list entry", json!([["owner"]])),
        ("a string for the list", json!("owner")),
        ("an entry object for the list", json!({"code": "owner", "verb": route})),
        ("a number for the list", json!(7)),
        ("null for the list", json!(null)),
    ]
}

// ---- the record -------------------------------------------------------------------------------------

#[tokio::test]
async fn every_publish_entry_form_is_stored_and_comes_back_as_written() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("replaced", json!({"k": "v", "$policy": {"read": ["public"]}})).await;
        for (i, (case, publish)) in accepted().into_iter().enumerate() {
            let created = format!("created{i}");
            for (rest, want) in [(created.as_str(), StatusCode::CREATED), ("replaced", StatusCode::NO_CONTENT)] {
                let at = format!("[{}] {case} at {rest}", r.name);
                let w = r.put_policy(rest, &with_publish(&publish)).await;
                if w.status != want {
                    failures.push(format!("{at}: PUT answered {} {}", w.status, w.detail()));
                    continue;
                }
                for raw in [true, false] {
                    let got = r.meta(rest, raw).await;
                    if got["publish"] != publish {
                        failures.push(format!("{at}: raw={raw} reads back {}", got["publish"]));
                    }
                }
            }
        }
    }
    report(failures);
}

#[tokio::test]
async fn a_malformed_publish_list_is_invalid_input_and_stores_nothing() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("kept", json!({"k": "v", "$policy": {"read": ["public"]}})).await;
        let before = r.stored("kept");
        assert!(before.is_some(), "[{}] control: the existing object has a policy", r.name);
        for (case, publish) in refused() {
            for rest in ["fresh", "kept"] {
                let at = format!("[{}] {case} at {rest}", r.name);
                let w = r.put_policy(rest, &with_publish(&publish)).await;
                if (w.status, w.code()) != (StatusCode::BAD_REQUEST, "invalid-input") {
                    failures.push(format!("{at}: answered {} {}", w.status, w.text));
                } else if !w.detail().contains("publish") || w.detail().contains("unknown member 'publish'") {
                    // A host that does not know the list refuses the member itself, which is not this rule.
                    failures.push(format!("{at}: the refusal is not about the list: {}", w.detail()));
                }
            }
            if !r.absent("fresh") {
                failures.push(format!("[{}] {case}: a refused PUT created the object", r.name));
            }
            if r.stored("kept") != before {
                failures.push(format!("[{}] {case}: a refused PUT changed the stored policy", r.name));
            }
        }
    }
    report(failures);
}

/// Two spellings of one list store one text, so the entity tag and the policy-change check see no difference.
#[tokio::test]
async fn a_publish_list_is_stored_in_one_canonical_spelling() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("control", json!({"k": "v"})).await;
        let spellings = [
            r#"{"read":["public"],"publish":["owner",{"code":"owner","verb":"rooms/{id}:say","principal":"group:team"}]}"#,
            r#"{ "publish": [ "owner", { "principal": "group:team", "verb": "rooms/{room}:say", "code": "owner" } ], "read": ["public"] }"#,
        ];
        let mut texts = Vec::new();
        for (i, policy) in spellings.iter().enumerate() {
            let rest = format!("canon{i}");
            let w = r.put_text(&r.alice, &rest, format!(r#"{{"k":"v","$policy":{policy}}}"#)).await;
            if !w.status.is_success() {
                failures.push(format!("[{}] spelling {i}: PUT answered {} {}", r.name, w.status, w.detail()));
            }
            texts.push(r.stored(&rest));
        }
        if texts[0] != texts[1] {
            failures.push(format!("[{}] the spellings store different texts: {texts:?}", r.name));
        }
    }
    report(failures);
}

/// The list goes with the rest of `$policy`: a policy without it, and a removed policy, leave none behind.
#[tokio::test]
async fn a_publish_list_is_replaced_and_removed_with_the_policy() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("room", json!({"k": "v"})).await;
        for (case, next) in [("a policy without the list", json!({"read": ["public"]})), ("a null policy", json!(null))]
        {
            let at = format!("[{}] {case}", r.name);
            let w = r.put_policy("room", &with_publish(&json!(["code:sub:ops"]))).await;
            if !w.status.is_success() {
                failures.push(format!("{at}: setting the list answered {} {}", w.status, w.detail()));
                continue;
            }
            r.must_put("room", json!({"$policy": next})).await;
            let (raw, effective) = (r.meta("room", true).await, r.meta("room", false).await);
            if raw.get("publish").is_some() {
                failures.push(format!("{at}: the raw view still shows {}", raw["publish"]));
            }
            if effective["publish"] != built_in_default() {
                failures.push(format!("{at}: the effective view shows {}", effective["publish"]));
            }
        }
    }
    report(failures);
}

/// A `write` grant on the object is not leave to decide who publishes to it.
#[tokio::test]
async fn a_writer_who_is_not_the_owner_cannot_set_the_publish_list() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        let policy = json!({"read": ["public"], "write": ["owner", "sub:bob"]});
        r.must_put("room", json!({"k": "v", "$policy": policy})).await;
        let before = r.stored("room");
        let w = r.put_text(&r.bob, "room", json!({"k": "w"}).to_string()).await;
        assert!(w.status.is_success(), "[{}] control: bob may write: {} {}", r.name, w.status, w.text);
        let body = json!({"k": "x", "$policy": with_publish(&json!(["public"]))});
        let w = r.put_text(&r.bob, "room", body.to_string()).await;
        if (w.status, w.code()) != (StatusCode::FORBIDDEN, "forbidden") {
            failures.push(format!("[{}] bob's list answered {} {}", r.name, w.status, w.text));
        }
        if r.stored("room") != before {
            failures.push(format!("[{}] bob's list changed the stored policy", r.name));
        }
    }
    report(failures);
}

// ---- where the code entries are refused -------------------------------------------------------------

/// The entries only `publish` takes.
fn publish_only() -> Vec<(&'static str, Value)> {
    vec![
        ("code:owner", json!("code:owner")),
        ("code:sub:", json!("code:sub:ops")),
        ("an entry object", json!({"code": "owner", "verb": "rooms/{id}:say"})),
    ]
}

#[tokio::test]
async fn a_code_entry_is_refused_in_the_read_write_and_delete_lists() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put(
            "control",
            json!({"k": "v", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}}),
        )
        .await;
        for (case, entry) in publish_only() {
            for list in ["read", "write", "delete"] {
                let mut policy = json!({"read": ["public"]});
                policy[list] = json!(["owner", entry]);
                let w = r.put_policy("fresh", &policy).await;
                if (w.status, w.code()) != (StatusCode::BAD_REQUEST, "invalid-input") {
                    failures.push(format!("[{}] {case} in {list}: answered {} {}", r.name, w.status, w.text));
                }
                if !r.absent("fresh") {
                    failures.push(format!("[{}] {case} in {list}: the object was created", r.name));
                }
            }
        }
    }
    report(failures);
}

/// A host with one deployed verb of alice's: its state, her bearer and the verb's route.
async fn one_verb() -> (Arc<AppState>, String, String) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    let (alice, route) = (token("alice"), "rooms/lobby:say".to_string());
    let uri = format!("/act/modules?verb={route}&kind=action");
    let r = send(&st, "POST", &uri, &alice, "application/wasm", wat_unique(2670)).await;
    assert_eq!(r.status, StatusCode::CREATED, "control: deploy: {}", r.text);
    (st, alice, route)
}

#[tokio::test]
async fn a_code_entry_is_refused_in_a_verb_policy() {
    let (st, alice, route) = one_verb().await;
    let uri = format!("/act/{route}/policy");
    let set = send(&st, "PUT", &uri, &alice, JSON, json!({"execute": ["owner", "sub:bob"]}).to_string().into()).await;
    assert!(set.status.is_success(), "control: a known matcher is accepted: {} {}", set.status, set.text);
    let before = send(&st, "GET", &uri, &alice, JSON, Vec::new()).await.text;
    let mut failures = Vec::new();
    for (case, entry) in publish_only() {
        for list in ["read", "execute", "write"] {
            let body = json!({list: ["owner", entry]}).to_string().into_bytes();
            let r = send(&st, "PUT", &uri, &alice, JSON, body).await;
            if (r.status, r.code()) != (StatusCode::BAD_REQUEST, "invalid-input") {
                failures.push(format!("{case} in {list}: answered {} {}", r.status, r.text));
            }
        }
    }
    let after = send(&st, "GET", &uri, &alice, JSON, Vec::new()).await.text;
    if after != before {
        failures.push(format!("the verb policy changed from {before} to {after}"));
    }
    report(failures);
}

#[tokio::test]
async fn a_code_entry_is_refused_in_a_property_acl() {
    let (st, alice, route) = one_verb().await;
    let uri = format!("/act/{route}/props");
    let body = |list: &str, entry: &Value| {
        let mut acl = json!({"read": ["public"], "write": ["owner"]});
        acl[list] = json!(["owner", entry]);
        json!({"dataProperties": [{"name": "topic", "acl": acl}]}).to_string().into_bytes()
    };
    let set = send(&st, "PUT", &uri, &alice, JSON, body("read", &json!("sub:bob"))).await;
    assert!(set.status.is_success(), "control: a known matcher is accepted: {} {}", set.status, set.text);
    let before = send(&st, "GET", &uri, &alice, JSON, Vec::new()).await.text;
    let mut failures = Vec::new();
    for (case, entry) in publish_only() {
        for list in ["read", "write"] {
            let r = send(&st, "PUT", &uri, &alice, JSON, body(list, &entry)).await;
            if (r.status, r.code()) != (StatusCode::BAD_REQUEST, "invalid-input") {
                failures.push(format!("{case} in {list}: answered {} {}", r.status, r.text));
            }
            if send(&st, "GET", &uri, &alice, JSON, Vec::new()).await.text != before {
                failures.push(format!("{case} in {list}: the declarations changed"));
            }
        }
    }
    report(failures);
}

// ---- a verb and the list ----------------------------------------------------------------------------

/// alice's host with her `obj-probe-sdk` verb, whose route is returned. `None` without a built artifact.
async fn probe_host(process: bool) -> Option<(Arc<AppState>, Arc<dyn Store>, String, Option<tempfile::TempDir>)> {
    use crate::tests::require_artifact::{missing, Artifact};
    let wasm = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL)).ok();
    let Some(wasm) = wasm else {
        missing(Artifact::Demo, "obj_probe_sdk.wasm");
        return None;
    };
    let dir = process.then(|| tempfile::tempdir().expect("tempdir"));
    let store: Arc<dyn Store> = match &dir {
        Some(d) => Arc::new(FsStore::open(crate::store::fs_store_root(d.path())).expect("FsStore")),
        None => Arc::new(MemStore::new()),
    };
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let exec: Arc<dyn Executor> = match &dir {
        Some(d) => {
            let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
                missing(Artifact::Demo, "the restactd binary");
                return None;
            };
            let data = d.path().to_str().expect("utf8").to_string();
            let mut pe = ProcessExecutor::new(inner, Some(data)).expect("process executor");
            pe.with_test_compile_child();
            pe.set_exe(host);
            pe.set_confinement(None);
            Arc::new(pe)
        }
        None => Arc::new(inner),
    };
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    let st = Arc::new(st);
    let route = "tools:probe".to_string();
    let uri = format!("/act/modules?verb={route}&kind=action&object=allow&wall_ms=30000");
    let r = send(&st, "POST", &uri, &token("alice"), "application/wasm", wasm).await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "deploy obj-probe-sdk: rebuild it with scripts/build-examples.sh ({})",
        r.text
    );
    Some((st, store, route, dir))
}

/// The verb runs as the owner of the object and is the owner's own code, so only the reserved name stops it.
#[tokio::test]
async fn a_verb_cannot_write_the_publish_list() {
    let mut failures = Vec::new();
    for process in [false, true] {
        let Some((st, store, route, _dir)) = probe_host(process).await else { return };
        let alice = token("alice");
        let body = json!({"k": "v", "$policy": {"read": ["public"]}}).to_string().into_bytes();
        let r = send(&st, "PUT", "/act/rooms/lobby", &alice, JSON, body).await;
        assert_eq!(r.status, StatusCode::CREATED, "process={process} control: {}", r.text);
        let before = store.get_attrs("rooms/lobby").expect("store read").get("$policy").cloned();
        let uri = format!("/act/{route}");
        let r = send(&st, "POST", &uri, &alice, "text/plain", b"setat rooms/lobby k written".to_vec()).await;
        assert_eq!(r.status, StatusCode::OK, "process={process} control: the verb writes the object: {}", r.text);
        let list = r#"setat rooms/lobby $policy {"read":["public"],"publish":["public"]}"#;
        let r = send(&st, "POST", &uri, &alice, "text/plain", list.as_bytes().to_vec()).await;
        if r.status.is_success() {
            failures.push(format!("process={process}: the verb's write of $policy answered {}", r.status));
        }
        let after = store.get_attrs("rooms/lobby").expect("store read");
        assert_eq!(
            after.get("k").and_then(Value::as_str),
            Some("written"),
            "process={process} control: the store is read"
        );
        if after.get("$policy").cloned() != before {
            failures.push(format!("process={process}: the verb changed the stored policy"));
        }
    }
    report(failures);
}

// ---- reading it back --------------------------------------------------------------------------------

#[tokio::test]
async fn an_object_without_a_publish_list_shows_the_default_in_the_effective_view_only() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("bare", json!({"k": "v"})).await;
        r.must_put("own", json!({"k": "v", "$policy": {"read": ["owner"]}})).await;
        for rest in ["bare", "own"] {
            let (raw, effective) = (r.meta(rest, true).await, r.meta(rest, false).await);
            if effective["publish"] != built_in_default() {
                failures.push(format!("[{}] {rest}: the effective view shows {}", r.name, effective["publish"]));
            }
            if raw.get("publish").is_some() {
                failures.push(format!("[{}] {rest}: the raw view shows {}", r.name, raw["publish"]));
            }
        }
    }
    report(failures);
}

/// `owner` and `source` describe the record and are not members of `$policy`.
fn as_policy(raw: &Value) -> Value {
    let mut policy = raw.clone();
    if let Some(o) = policy.as_object_mut() {
        o.remove("owner");
        o.remove("source");
    }
    policy
}

#[tokio::test]
async fn the_raw_policy_sent_back_is_accepted_and_changes_nothing() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("bare", json!({"k": "v", "$policy": {"read": ["public"]}})).await;
        let list =
            json!(["owner", "code:sub:ops", {"code": "owner", "verb": "rooms/{id}:say", "principal": "role:member"}]);
        let w = r.put_policy("listed", &with_publish(&list)).await;
        if !w.status.is_success() {
            failures.push(format!("[{}] setting the list answered {} {}", r.name, w.status, w.detail()));
        }
        for rest in ["bare", "listed"] {
            if r.absent(rest) {
                continue;
            }
            let (before, raw) = (r.stored(rest), r.meta(rest, true).await);
            let w = r.put_policy(rest, &as_policy(&raw)).await;
            if w.status != StatusCode::NO_CONTENT {
                failures.push(format!("[{}] {rest}: the raw record answered {} {}", r.name, w.status, w.detail()));
            }
            if r.stored(rest) != before {
                failures.push(format!("[{}] {rest}: the raw record sent back changed the stored policy", r.name));
            }
        }
        if r.absent("listed") {
            continue;
        }
        let mut edited = as_policy(&r.meta("listed", true).await);
        if let Some(entries) = edited["publish"].as_array_mut() {
            entries.push(json!("sub:bob"));
        }
        let w = r.put_policy("listed", &edited).await;
        let got = r.meta("listed", true).await;
        if w.status != StatusCode::NO_CONTENT || got["publish"] != edited["publish"] || got["publish"][3] != "sub:bob" {
            failures.push(format!("[{}] an edited record answered {} and reads {}", r.name, w.status, got["publish"]));
        }
    }
    report(failures);
}

#[tokio::test]
async fn a_publish_route_comes_back_in_the_spelling_discovery_uses() {
    let (_keep, rigs) = rigs(PLAIN);
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("control", json!({"k": "v"})).await;
        for (i, (written, shown)) in [
            ("rooms/{room}:say", "rooms/{id}:say"),
            ("rooms/{room}/members/{member}:add", "rooms/{id}/members/{id}:add"),
            ("rooms/42:say", "rooms/42:say"),
        ]
        .into_iter()
        .enumerate()
        {
            let rest = format!("route{i}");
            let w = r.put_policy(&rest, &with_publish(&json!([{"code": "sub:ops", "verb": written}]))).await;
            if !w.status.is_success() {
                failures.push(format!("[{}] {written}: PUT answered {} {}", r.name, w.status, w.detail()));
                continue;
            }
            for raw in [true, false] {
                let got = r.meta(&rest, raw).await;
                if got["publish"] != json!([{"code": "sub:ops", "verb": shown}]) {
                    failures.push(format!("[{}] {written}: raw={raw} shows {}", r.name, got["publish"]));
                }
            }
        }
    }
    report(failures);
}

#[tokio::test]
async fn with_eventing_disabled_only_the_raw_view_shows_the_publish_list() {
    let (_keep, rigs) = rigs(Cfg { events: false, ..PLAIN });
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("bare", json!({"k": "v"})).await;
        let list = json!(["code:owner"]);
        let w = r.put_policy("listed", &with_publish(&list)).await;
        if w.status.is_success() {
            let raw = r.meta("listed", true).await;
            if raw["publish"] != list {
                failures.push(format!("[{}] the raw view shows {}", r.name, raw["publish"]));
            }
        } else {
            failures.push(format!("[{}] the list is stored when eventing is off: {} {}", r.name, w.status, w.detail()));
        }
        for rest in ["bare", "listed"] {
            if r.absent(rest) {
                continue;
            }
            let effective = r.meta(rest, false).await;
            if effective.get("publish").is_some() {
                failures.push(format!("[{}] {rest}: the effective view shows {}", r.name, effective["publish"]));
            }
        }
    }
    report(failures);
}

#[tokio::test]
async fn below_an_anchor_the_effective_view_shows_the_anchors_publish_list_or_the_default() {
    let (_keep, rigs) = rigs(Cfg { inherit: true, ..PLAIN });
    let mut failures = Vec::new();
    for r in &rigs {
        let list = json!(["code:sub:ops", {"code": "owner", "verb": "rooms/{id}:say"}]);
        let anchors = [
            ("plain", json!({"read": ["public"], "inherit": true}), built_in_default()),
            ("listed", json!({"read": ["public"], "inherit": true, "publish": list}), list.clone()),
        ];
        for (anchor, policy, want) in anchors {
            let at = format!("[{}] below the {anchor} anchor", r.name);
            let w = r.put_policy(anchor, &policy).await;
            if !w.status.is_success() {
                failures.push(format!("{at}: PUT of the anchor answered {} {}", w.status, w.detail()));
                continue;
            }
            let (child, own) = (format!("{anchor}/child"), format!("{anchor}/own"));
            r.must_put(&child, json!({"k": "v"})).await;
            r.must_put(&own, json!({"k": "v", "$policy": {"read": ["public"]}})).await;
            let effective = r.meta(&child, false).await;
            assert_eq!(effective["source"], json!(r.path(anchor)), "{at} control: the anchor governs the child");
            if effective["publish"] != want {
                failures.push(format!("{at}: the child shows {}", effective["publish"]));
            }
            // An own policy counts whole: it takes nothing from the anchor.
            let effective = r.meta(&own, false).await;
            if effective["publish"] != built_in_default() {
                failures.push(format!("{at}: an object with its own policy shows {}", effective["publish"]));
            }
            for rest in [&child, &own] {
                let raw = r.meta(rest, true).await;
                if raw.get("publish").is_some() {
                    failures.push(format!("{at}: the raw view of {rest} shows {}", raw["publish"]));
                }
            }
        }
    }
    report(failures);
}

#[tokio::test]
async fn another_operator_default_shows_in_the_effective_view_only() {
    let (_keep, rigs) = rigs(Cfg { default: Some("public"), ..PLAIN });
    let mut failures = Vec::new();
    for r in &rigs {
        r.must_put("bare", json!({"k": "v"})).await;
        let effective = r.meta("bare", false).await;
        if effective["publish"] != json!(["public"]) {
            failures.push(format!("[{}] the effective view shows {}", r.name, effective["publish"]));
        }
        let raw = r.meta("bare", true).await;
        if raw.get("publish").is_some() {
            failures.push(format!("[{}] the raw view shows {}", r.name, raw["publish"]));
        }
    }
    report(failures);
}

#[tokio::test]
async fn a_bad_operator_default_is_refused() {
    let mut exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let once = r#"[{"code":"owner","verb":"rooms/{id}:say"}]"#;
    assert_eq!(exec.set_publish_default(once), Ok(()), "control");
    let twice = r#"[{"code":"owner","verb":"rooms/{id}:say","verb":"rooms/{id}:add"}]"#;
    for bad in ["everybody", "[]", "sub: ", twice] {
        assert!(exec.set_publish_default(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_stored_publish_list_that_cannot_be_read_is_refused_never_the_default() {
    let (_keep, rigs) = rigs(Cfg { inherit: true, default: Some("public"), ..PLAIN });
    // The first member makes the control: a record that is unreadable for another reason.
    let members = [("bogus", json!([])), ("publish", json!([])), ("publish", Value::Null)];
    let mut failures = Vec::new();
    for r in &rigs {
        for anchored in [false, true] {
            let mut control = Vec::new();
            for (i, (member, value)) in members.iter().enumerate() {
                let holder = format!("unreadable-{anchored}-{i}");
                let target = if anchored { format!("{holder}/child") } else { holder.clone() };
                let mut policy = json!({"read": ["public"], "inherit": anchored});
                policy[*member] = value.clone();
                let mut attrs = Attrs::new();
                attrs.insert("$owner".into(), "alice".into());
                attrs.insert("k".into(), "v".into());
                if anchored {
                    r.must_put(&target, json!({"k": "v"})).await;
                }
                attrs.insert("$policy".into(), policy.to_string().into());
                r.store.put_attrs(&r.path(&holder), &attrs).expect("store write");

                let mut answers = Vec::new();
                for query in ["", "?meta=policy", "?meta=policy&raw=1"] {
                    let uri = format!("/act/{}{query}", r.path(&target));
                    let got = send(&r.st, "GET", &uri, &r.alice, JSON, Vec::new()).await;
                    answers.push((got.status, got.code().to_string()));
                }
                let at = format!("[{}] anchored={anchored} {member}={value}", r.name);
                if i == 0 {
                    if answers.iter().any(|(status, _)| status.is_success()) {
                        failures.push(format!("{at}: the control was answered {answers:?}"));
                    }
                    control = answers;
                } else if answers != control {
                    failures.push(format!("{at}: answered {answers:?}, an unreadable policy {control:?}"));
                }
            }
        }
    }
    report(failures);
}
