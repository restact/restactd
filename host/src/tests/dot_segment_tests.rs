//! restact#750: an object path with a `.` or `..` segment, literal or percent-encoded, is refused
//! `400 invalid-input` wherever an object path is accepted: the data plane (GET/PUT/PATCH/DELETE/
//! OPTIONS), `:verb` invocation, the `GET /v1?prefix=` listing prefix, the verb tier
//! (`set-at`/`set-at-if`/`get-at`/`shape-at`/`get-bytes-at`/`query`), the native `NativeCtx`
//! equivalents, and the admin re-own path grammar. Names that merely CONTAIN dots (`a.b`, `...`,
//! `.hidden`, `x..y`) stay valid; every refusal below has a control with such a name.
//!
//! The router tests drive `tower::oneshot`, which does not normalise the URI, so a literal `/../`
//! reaches the handler exactly as `curl --path-as-is` delivers it (`scripts/spike-smoke.sh` has the
//! live-socket cell). axum decodes the path once, so `%2e%2e` reaches the validator as `..`.
//!
//! The verb-tier tests need the js-runner artifact: they skip with a note when it is absent and
//! panic under `RESTACT_REQUIRE_JS=1`.

use crate::store::AttrsExt;
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::store::{MemStore, Store};
use crate::tests::ancestry_guard_tests::{exists, state, tag, Cfg};
use crate::tests::anchored_definitions_tests::{have_runner, raw};
use crate::tests::grants_tests::{backends, token};
use crate::wasm_exec::{
    is_addressable_object_path, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor,
};

/// Paths with a dot segment, in the decoded form the validators see.
const BAD_PATHS: [&str; 13] =
    [".", "..", "a/./b", "a/../b", "./a", "../a", "a/.", "a/..", "ws/../x", "a/b/../../c", "a/./.", "../..", "a/b/.."];

/// Paths that merely contain dots (and so stay valid).
const GOOD_PATHS: [&str; 10] =
    ["a.b", "...", ".hidden", "x..y", "a/.../b", "a/..b", "a/b..", "a/.b/c.d", "....", "a/..../b"];

fn the_addressable_path_validator_refuses_dot_segments() {
    for p in BAD_PATHS {
        assert!(!is_addressable_object_path(p), "{p:?} has a dot segment and must be refused");
    }
    for p in GOOD_PATHS {
        assert!(is_addressable_object_path(p), "{p:?} only contains dots and must stay valid");
    }
    // Control: the pre-existing rules are unchanged.
    assert!(is_addressable_object_path("things/1"));
    assert!(!is_addressable_object_path(""));
    assert!(!is_addressable_object_path("a//b"));
    assert!(!is_addressable_object_path("a/@b"));
}

fn the_other_object_path_validators_agree() {
    // Admin re-own grammar (ADR-0111 D3): a `.` or `..` segment is refused like every other object path.
    for p in BAD_PATHS {
        assert!(!crate::reown::is_object_path(p), "reown::is_object_path({p:?}) must refuse a dot segment");
    }
    for p in GOOD_PATHS {
        assert!(crate::reown::is_object_path(p), "reown::is_object_path({p:?}) must stay valid");
    }
    // Egress connector paths already refuse both (control: guards against a regression there).
    for p in BAD_PATHS {
        assert!(!crate::egress::valid_object_path(p), "egress::valid_object_path({p:?})");
    }
    for p in GOOD_PATHS {
        assert!(crate::egress::valid_object_path(p), "egress::valid_object_path({p:?})");
    }
}

// ---- the router ------------------------------------------------------------------------------

/// URI tails (after `/v1/`) with a dot segment, as a client may send them. `{t}` is the test tag.
const BAD_TAILS: [&str; 14] = [
    "{t}/../x",
    "{t}/./x",
    "{t}/%2e%2e/x",
    "{t}/%2E%2E/x",
    "{t}/%2e%2E/x",
    "{t}/%2E%2e/x",
    "{t}/%2e/x",
    "{t}/%2E/x",
    "{t}/x/..",
    "{t}/x/.",
    "{t}/x/%2e%2e",
    "{t}/x/%2E",
    "{t}/..",
    "{t}/%2e%2E",
];

/// What the handler sees after axum's single percent-decode.
fn decoded(tail: &str) -> String {
    tail.replace("%2e", ".").replace("%2E", ".")
}

fn tails(t: &str) -> Vec<String> {
    BAD_TAILS.iter().map(|s| s.replace("{t}", t)).collect()
}

fn seed(st: &Arc<AppState>, path: &str) {
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), "secretval".into());
    m.insert("$owner".to_string(), "alice".into());
    st.store.put_attrs(path, &m).expect("seed");
}

/// The shared assertions: `400`, `invalid-input`, and the body does not echo the attacker's path.
fn assert_refused(n: &str, what: &str, r: &crate::tests::anchored_definitions_tests::R, t: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "[{n}] {what}: {}", r.text);
    assert!(!r.text.contains(t), "[{n}] {what}: the refusal must not echo the path: {}", r.text);
    assert!(!r.text.contains("secretval"), "[{n}] {what}: leaked stored data: {}", r.text);
}

async fn a_dot_segment_on_the_data_plane_is_refused_for_every_method() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let tok = token("alice");
        for tail in tails(&t) {
            let path = decoded(&tail);
            let uri = format!("/v1/{tail}");
            // GET / DELETE act on a pre-existing object at the literal path, so a pass-through shows.
            seed(&st, &path);
            for (method, ctype, body) in [
                ("GET", None, ""),
                ("PUT", Some("application/json"), r#"{"k":"new"}"#),
                ("PATCH", Some("application/json"), r#"{"k":"new"}"#),
                ("DELETE", None, ""),
                ("OPTIONS", None, ""),
            ] {
                let r = raw(&st, method, &uri, Some(&tok), ctype, body).await;
                assert_refused(n, &format!("{method} {tail}"), &r, &t);
            }
            let attrs = st.store.get_attrs(&path).expect("attrs");
            assert_eq!(attrs.str_of("k"), Some("secretval"), "[{n}] {tail}: the seeded object is untouched");
            st.store.delete_attrs(&path).ok();
            // PUT on a fresh path stores nothing.
            let r = raw(&st, "PUT", &uri, Some(&tok), Some("application/json"), r#"{"k":"new"}"#).await;
            assert_refused(n, &format!("fresh PUT {tail}"), &r, &t);
            assert!(!exists(&st, &path), "[{n}] {tail}: nothing stored at {path}");
        }
    }
}

async fn dotted_names_on_the_data_plane_stay_valid() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let tok = token("alice");
        for name in ["a.b", "...", ".hidden", "x..y", "x..", "..x"] {
            let uri = format!("/v1/{t}/{name}");
            let r = raw(&st, "PUT", &uri, Some(&tok), Some("application/json"), r#"{"k":"v"}"#).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] control PUT {name}: {}", r.text);
            let r = raw(&st, "GET", &uri, Some(&tok), None, "").await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] control GET {name}: {}", r.text);
            assert!(exists(&st, &format!("{t}/{name}")), "[{n}] control: {name} stored");
        }
    }
}

async fn a_dot_segment_in_the_listing_prefix_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let tok = token("alice");
        seed(&st, &format!("{t}/x"));
        for prefix in [
            format!("{t}/../"),
            format!("{t}/./"),
            format!("{t}/%2e%2e/"),
            format!("{t}/%2E%2E/"),
            format!("{t}/%2e/"),
            format!("{t}/%2E%2e/"),
            "../".to_string(),
            "./".to_string(),
            "%2e%2e/".to_string(),
            format!("{t}/x/../"),
        ] {
            let r = raw(&st, "GET", &format!("/v1?prefix={prefix}"), Some(&tok), None, "").await;
            assert_refused(n, &format!("prefix={prefix}"), &r, &t);
        }
        // Controls: dotted names and the plain prefix list.
        for prefix in
            [format!("{t}/"), format!("{t}/a.b/"), format!("{t}/.../"), format!("{t}/.hidden/"), format!("{t}/x..y/")]
        {
            let r = raw(&st, "GET", &format!("/v1?prefix={prefix}"), Some(&tok), None, "").await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] control prefix={prefix}: {}", r.text);
        }
    }
}

/// Deploy `<t>/{id}:go` (an action returning "ok") as alice.
async fn deploy_go(st: &Arc<AppState>, t: &str) {
    let q = format!("verb={t}/{{id}}:go&kind=action&exec=public&lang=text/javascript&wall_ms=30000");
    let r = raw(
        st,
        "POST",
        &format!("/v1/modules?{q}"),
        Some(&token("alice")),
        Some("text/javascript"),
        r#"function invoke(i){ return "ok"; }"#,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy: {}", r.text);
}

async fn a_dot_segment_on_an_invoke_route_is_refused() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        let tok = token("alice");
        deploy_go(&st, &t).await;
        // Control: an ordinary id and dotted ids run the verb, so the refusals are the rule.
        for id in ["1", "a.b", "...", ".hidden", "x..y"] {
            let r = raw(&st, "POST", &format!("/v1/{t}/{id}:go"), Some(&tok), None, "").await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] control {id}: {}", r.text);
            assert_eq!(r.text, "ok", "[{n}] control {id}");
        }
        for tail in tails(&t) {
            let r = raw(&st, "POST", &format!("/v1/{tail}:go"), Some(&tok), None, "").await;
            assert_refused(n, &format!("POST {tail}:go"), &r, &t);
        }
    }
}

// ---- the verb tier ---------------------------------------------------------------------------

/// One probe verb: `{"op": ..., "p": <path>}`. The refusals surface uncaught, so the original
/// code maps to the HTTP status.
const PROBE: &str = r#"function invoke(i){
  var a = JSON.parse(i), p = a.p;
  if (a.op === "set")    { obj.setAt(p, "k", "v"); return "wrote"; }
  if (a.op === "setif")  { obj.setAtIf(p, "k", "v", null); return "wrote"; }
  if (a.op === "query")  { return "n=" + obj.query({prefix: p}).objects.length; }
  if (a.op === "get")    { return JSON.stringify(obj.getAt(p, "k")); }
  if (a.op === "shape")  { return JSON.stringify(obj.shapeAt(p)); }
  if (a.op === "bytes")  { return JSON.stringify(obj.getBytesAt(p)); }
  return "noop";
}"#;

async fn probe_state(runner: &str, store: Arc<dyn Store>, t: &str) -> Arc<AppState> {
    let st = state(store, Cfg::INHERIT, Some(runner));
    let q = format!("verb={t}/{{id}}:probe&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000");
    let r = raw(&st, "POST", &format!("/v1/modules?{q}"), Some(&token("alice")), Some("text/javascript"), PROBE).await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy probe: {}", r.text);
    st
}

async fn call_probe(st: &Arc<AppState>, t: &str, op: &str, p: &str) -> crate::tests::anchored_definitions_tests::R {
    let body = json!({"op": op, "p": p}).to_string();
    raw(st, "POST", &format!("/v1/{t}/1:probe"), Some(&token("alice")), Some("application/json"), &body).await
}

/// Verb-tier write/query paths with a LITERAL dot segment get the SAME refusal the verb tier
/// already gives a path it cannot address (probed with an `@` segment, not hard-coded), and the
/// read paths see nothing even when an object exists at the literal key.
async fn the_verb_tier_refuses_literal_dot_segments() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = probe_state(&runner, b.store.clone(), &t).await;
        // The reference refusal for an unaddressable path, per op.
        let mut want: BTreeMap<&str, (StatusCode, Value, String)> = BTreeMap::new();
        for (op, p) in [("set", format!("{t}/@x")), ("setif", format!("{t}/@x")), ("query", format!("{t}/@x/"))] {
            let r = call_probe(&st, &t, op, &p).await;
            if op != "query" {
                assert_ne!(r.status, StatusCode::OK, "[{n}] reference {op} on an @ path must be refused: {}", r.text);
            }
            want.insert(op, (r.status, r.json["restact_code"].clone(), r.text.clone()));
        }
        for dotted in [format!("{t}/../x"), format!("{t}/./x"), format!("{t}/x/..")] {
            seed(&st, &dotted);
            seed(&st, &format!("{dotted}/c"));
            for (op, p) in [("set", dotted.clone()), ("setif", dotted.clone()), ("query", format!("{dotted}/"))] {
                let r = call_probe(&st, &t, op, &p).await;
                let (status, code, text) = &want[op];
                assert_eq!(&r.status, status, "[{n}] {op} {p}: {}", r.text);
                assert_eq!(&r.json["restact_code"], code, "[{n}] {op} {p}: {}", r.text);
                if op == "query" {
                    // The tier does not error on an unaddressable prefix; it returns nothing.
                    assert_eq!(&r.text, text, "[{n}] query {p} must see no objects, as an @ prefix does");
                }
            }
            // The get-at / shape-at / get-bytes-at WIT signatures return option/empty, not an error:
            // a refusal is "no such object", never the stored data.
            for op in ["get", "shape", "bytes"] {
                let r = call_probe(&st, &t, op, &dotted).await;
                assert!(!r.text.contains("secretval"), "[{n}] {op} {dotted} read through: {}", r.text);
            }
            let attrs = st.store.get_attrs(&dotted).expect("attrs");
            assert_eq!(attrs.str_of("k"), Some("secretval"), "[{n}] {dotted}: write refused");
        }
        // Controls: dotted names run through the same calls.
        let ctl = format!("{t}/a.b");
        seed(&st, &ctl);
        let r = call_probe(&st, &t, "set", &ctl).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control set: {}", r.text);
        let r = call_probe(&st, &t, "get", &ctl).await;
        assert_eq!(r.text, "\"v\"", "[{n}] control get: {}", r.text);
        let r = call_probe(&st, &t, "query", &format!("{t}/.../")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control query: {}", r.text);
    }
}

/// A verb path is never percent-decoded, so `%2e%2e` there is an ordinary name: the verb writes
/// and reads it back, and it is the same object an HTTP client reaches as `%252e%252e`.
async fn a_percent_encoded_dot_name_in_a_verb_path_is_an_ordinary_name() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = probe_state(&runner, b.store.clone(), &t).await;
        let name = format!("{t}/%2e%2e/x");
        let r = call_probe(&st, &t, "set", &name).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] verb write: {}", r.text);
        let r = call_probe(&st, &t, "get", &name).await;
        assert_eq!(r.text, "\"v\"", "[{n}] verb read-back: {}", r.text);
        let r = raw(&st, "GET", &format!("/v1/{t}/%252e%252e/x"), Some(&token("alice")), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] data-plane GET of the same object: {}", r.text);
        assert_eq!(r.json["k"], "v", "[{n}] {}", r.text);
    }
}

// ---- native verbs ----------------------------------------------------------------------------

/// `{"op","p"}` -> the outcome: the refusal code, `none`/`seen` for a read, or `ok`.
fn register_native_probe(exec: &WasmtimeExecutor, route: &str) {
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        let p = a["p"].as_str().unwrap().to_string();
        let out = match a["op"].as_str().unwrap() {
            "set" => ctx.set_at(&p, "k", "v").err().map(|e| e.code).unwrap_or_else(|| "ok".into()),
            "get" => ctx.get_at(&p, "k").unwrap().map(|_| "seen".to_string()).unwrap_or_else(|| "none".into()),
            "query" => match ctx.query(&p, None, false, None, 10, None) {
                Ok((objs, _)) => format!("n={}", objs.len()),
                Err(e) => e.code,
            },
            other => panic!("op {other}"),
        };
        Ok(out.into_bytes())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_data = true;
    exec.register_native_verb(route, spec, handler);
}

fn native(exec: &WasmtimeExecutor, op: &str, p: &str) -> String {
    let input = json!({"op": op, "p": p}).to_string().into_bytes();
    let out = exec
        .invoke("natdot/{id}:go", Some(VerbKind::Action), &crate::auth::Principal::anonymous(), input)
        .expect("the native verb itself runs");
    String::from_utf8(out).unwrap()
}

fn native_ctx_refuses_dot_segments() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    register_native_probe(&exec, "natdot/{id}:go");
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), "secretval".into());
    for p in ["ws/../x", "ws/./x", "ws/x/..", "ws/../x/c", "ws/./x/c", "ws/x/../c"] {
        store.put_attrs(p, &m).unwrap();
    }
    store.put_attrs("ws/a.b", &m).unwrap();
    // Controls: a dotted name reads and writes, so the refusals below are the rule.
    assert_eq!(native(&exec, "get", "ws/a.b"), "seen", "control get");
    assert_eq!(native(&exec, "set", "ws/a.b"), "ok", "control set");
    assert!(native(&exec, "query", "ws/.../").starts_with("n="), "control query");
    // The reference refusal is whatever the tier already gives an unaddressable (`@`) path.
    let want_set = native(&exec, "set", "ws/@x");
    let want_query = native(&exec, "query", "ws/@x/");
    assert_ne!(want_set, "ok", "reference: an @ path is refused by set_at");
    for p in ["ws/../x", "ws/./x", "ws/x/.."] {
        assert_eq!(native(&exec, "set", p), want_set, "set_at {p}");
        assert_eq!(native(&exec, "get", p), "none", "get_at {p} reads through");
        assert_eq!(native(&exec, "query", &format!("{p}/")), want_query, "query {p}/");
        assert_eq!(store.get_attrs(p).unwrap().str_of("k"), Some("secretval"), "{p}: write refused");
    }
}

// ---- round 2: deploy, management plane, compose, registrations, `@`, pre-auth -----------------

type Rsp = crate::tests::anchored_definitions_tests::R;

async fn deploy_js(st: &Arc<AppState>, route: &str, src: &str, extra: &str) -> Rsp {
    let q = format!("verb={route}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000{extra}");
    raw(st, "POST", &format!("/v1/modules?{q}"), Some(&token("alice")), Some("text/javascript"), src).await
}

fn assert_400(n: &str, what: &str, r: &Rsp) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "[{n}] {what}: {}", r.text);
}

const SET_K: &str = r#"function invoke(i){ obj.set("k","v"); return "ran"; }"#;

/// A deploy whose route names a dot-segment object is refused and nothing is deployed.
async fn deploying_a_verb_at_a_dot_segment_route_is_refused() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        for route in [
            format!("{t}/..:go"),
            format!("{t}/.:go"),
            format!("{t}/../{{id}}:go"),
            format!("{t}/./{{id}}:go"),
            "..:go".to_string(),
        ] {
            let r = deploy_js(&st, &route, SET_K, "").await;
            assert_400(n, &format!("deploy {route}"), &r);
            assert!(st.exec.resolve_kind(&route).is_none(), "[{n}] {route}: nothing deployed");
        }
        // Controls: a dotted name and a plain route deploy.
        for route in [format!("{t}/a.b/{{id}}:go"), format!("{t}/{{id}}:go"), format!("{t}/.../{{id}}:go")] {
            let r = deploy_js(&st, &route, SET_K, "").await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] control deploy {route}: {}", r.text);
        }
    }
}

/// The `:verb/<prop>` management routes judge the object part too, ahead of auth and 404.
async fn the_management_plane_refuses_a_dot_segment_verb_route() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let tok = token("alice");
        for obj in [format!("{t}/.."), format!("{t}/.")] {
            for prop in ["code", "props", "policy", "meta"] {
                for method in ["GET", "PUT", "DELETE", "OPTIONS"] {
                    let r =
                        raw(&st, method, &format!("/v1/{obj}:go/{prop}"), Some(&tok), Some("application/json"), "{}")
                            .await;
                    assert_400(n, &format!("{method} {obj}:go/{prop}"), &r);
                }
            }
        }
    }
}

/// Compose to a target that names a dot-segment (or `@`) object gets the error compose already
/// gives a target that does not resolve, and the target verb never runs.
async fn compose_refuses_dot_and_at_segment_targets_like_an_unresolved_one() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        // Targets whose patterns match the dot / `@` forms by segment count.
        for route in [format!("{t}/{{a}}/{{b}}:put"), format!("{t}/{{a}}:put")] {
            let r = deploy_js(&st, &route, SET_K, "").await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy target {route}: {}", r.text);
        }
        let caller = format!("{t}c/{{id}}:go");
        let r = deploy_js(&st, &caller, r#"function invoke(i){ return compose(i, ""); }"#, "&calls=*:put").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy caller: {}", r.text);
        let go = |target: String| {
            let st = st.clone();
            let url = format!("/v1/{t}c/1:go");
            async move { raw(&st, "POST", &url, Some(&token("alice")), Some("text/plain"), &target).await }
        };
        // Control: an ordinary target runs, so the refusals are the rule.
        let r = go(format!("{t}/ok/1:put")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control compose: {}", r.text);
        assert!(exists(&st, &format!("{t}/ok/1")), "[{n}] control: the target ran");
        let r = go(format!("{t}/a.b/1:put")).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control dotted compose: {}", r.text);
        // Reference: a target that matches no deployed route.
        let reference = go(format!("nomatch{t}/x:put")).await;
        assert_ne!(reference.status, StatusCode::OK, "[{n}] reference unresolved target: {}", reference.text);
        for target in [format!("{t}/../x:put"), format!("{t}/./x:put"), format!("{t}/@x:put")] {
            let r = go(target.clone()).await;
            assert_eq!(r.status, reference.status, "[{n}] compose {target}: {}", r.text);
            assert_eq!(r.json["restact_code"], reference.json["restact_code"], "[{n}] compose {target}: {}", r.text);
            let obj = target.trim_end_matches(":put");
            assert!(!exists(&st, obj), "[{n}] compose {target}: nothing stored at {obj}");
        }
    }
}

fn register_native_composer(exec: &WasmtimeExecutor) {
    for route in ["natc/{a}/{b}:put", "natc/{a}:put"] {
        let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            ctx.set("k", "v")?;
            Ok(b"ran".to_vec())
        });
        let mut policy = crate::policy::Policy::default_for("anonymous");
        policy.write = vec![crate::policy::Subject::Public];
        let mut spec = NativeVerbSpec::new(VerbKind::Action, policy);
        spec.granted_data = true;
        spec.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
        exec.register_native_verb(route, spec, handler);
    }
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let target = String::from_utf8(ctx.input().to_vec()).unwrap();
        Ok(match ctx.compose(&target, Vec::new()) {
            Ok(_) => "ok".to_string(),
            Err(e) => e.code,
        }
        .into_bytes())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_compose = true;
    spec.granted_data = true;
    spec.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
    spec.allowed_calls.insert("*:put".to_string());
    exec.register_native_verb("natcomp/{id}:go", spec, handler);
}

fn native_compose_refuses_dot_and_at_segment_targets_as_not_found() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    register_native_composer(&exec);
    let go = |target: &str| {
        let out = exec
            .invoke(
                "natcomp/1:go",
                Some(VerbKind::Action),
                &crate::auth::Principal::anonymous(),
                target.as_bytes().to_vec(),
            )
            .expect("the native verb itself runs");
        String::from_utf8(out).unwrap()
    };
    assert_eq!(go("natc/ok/1:put"), "ok", "control: an ordinary target composes");
    assert!(!store.get_attrs("natc/ok/1").unwrap().is_empty(), "control: the target ran");
    assert_eq!(go("nomatch/x:put"), "verb-not-deployed", "reference: a well-formed target that resolves to no verb");
    // ADR-0138 C4: an unaddressable target is `not-found`, never "nothing is deployed there".
    for target in ["natc/../x:put", "natc/./x:put", "natc/@x:put"] {
        assert_eq!(go(target), "not-found", "compose {target}");
        let obj = target.trim_end_matches(":put");
        assert!(store.get_attrs(obj).unwrap().is_empty(), "nothing stored at {obj}");
    }
}

/// A schedule or subscription target naming a dot-segment object is refused and not registered,
/// even when a deployed pattern would match it by segment count.
async fn schedule_and_subscription_targets_with_a_dot_segment_are_refused() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let r = deploy_js(&st, &format!("{t}/{{a}}/{{b}}:put"), SET_K, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy target: {}", r.text);
        seed(&st, &format!("{t}/topic"));
        let tok = token("alice");
        let post = |path: &'static str, body: Value| {
            let st = st.clone();
            let tok = tok.clone();
            async move { raw(&st, "POST", path, Some(&tok), Some("application/json"), &body.to_string()).await }
        };
        // Controls: a plain target registers (the harness supports both resources).
        let ok_target = format!("{t}/1/2:put");
        let r = post("/v1/schedules", json!({"target": ok_target, "intervalSeconds": 60})).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control schedule: {}", r.text);
        let r = post("/v1/subscriptions", json!({"target": ok_target, "topic": format!("{t}/topic")})).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control subscription: {}", r.text);
        for target in [format!("{t}/../y:put"), format!("{t}/./y:put"), format!("{t}/1/..:put")] {
            let r = post("/v1/schedules", json!({"target": target, "intervalSeconds": 60})).await;
            assert_400(n, &format!("schedule {target}"), &r);
            assert!(
                r.text.contains("not addressable") && !r.text.contains(&t),
                "[{n}] schedule {target}: the addressability refusal, no echo: {}",
                r.text
            );
            let r = post("/v1/subscriptions", json!({"target": target, "topic": format!("{t}/topic")})).await;
            assert_400(n, &format!("subscription {target}"), &r);
            assert!(
                r.text.contains("not addressable") && !r.text.contains(&t),
                "[{n}] subscription {target}: the addressability refusal, no echo: {}",
                r.text
            );
        }
        for list in ["/v1/schedules", "/v1/subscriptions"] {
            let r = raw(&st, "GET", list, Some(&tok), None, "").await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {list}: {}", r.text);
            assert!(
                !r.text.contains("/../") && !r.text.contains("/./") && !r.text.contains("/1/.."),
                "[{n}] {list}: nothing registered: {}",
                r.text
            );
        }
    }
}

/// restact#766: an `@` segment on the binding / invoke path is refused 400, never run or stored.
async fn an_at_segment_on_the_binding_path_is_refused() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let tok = token("alice");
        let r = deploy_js(&st, &format!("{t}/{{id}}:put"), SET_K, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy: {}", r.text);
        let r = deploy_js(&st, &format!("{t}ping:go"), r#"function invoke(i){ return "pong"; }"#, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy root verb: {}", r.text);
        // Controls: a normal path and an object-less root verb still work.
        let r = raw(&st, "POST", &format!("/v1/{t}/1:put"), Some(&tok), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control normal path: {}", r.text);
        assert!(exists(&st, &format!("{t}/1")), "[{n}] control stored");
        let r = raw(&st, "POST", &format!("/v1/{t}ping:go"), Some(&tok), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control root verb: {}", r.text);
        assert_eq!(r.text, "pong");
        // The refusals.
        let r = raw(&st, "POST", &format!("/v1/{t}/@x:put"), Some(&tok), None, "").await;
        assert_400(n, "POST <t>/@x:put", &r);
        assert!(!exists(&st, &format!("{t}/@x")), "[{n}] nothing stored at <t>/@x");
        let r = raw(&st, "POST", &format!("/v1/@shared/{t}/%7Bid%7D:put"), Some(&tok), None, "").await;
        assert_400(n, "POST @shared/<t>/{id}:put", &r);
        for route in ["@shared:put".to_string(), format!("@shared/{t}/{{id}}:put"), format!("{t}/@x:put")] {
            let r = deploy_js(&st, &route, SET_K, "").await;
            assert_400(n, &format!("deploy {route}"), &r);
            assert!(st.exec.resolve_kind(&route).is_none(), "[{n}] {route}: nothing deployed");
        }
    }
}

/// The dot-segment refusal precedes authentication: an anonymous or bad-token request is a 400,
/// not a 401 (and never reveals whether the path exists).
async fn a_dot_segment_is_refused_before_authentication() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        // Control: auth is on, so a plain anonymous write is a 401 and a bad token is a 401.
        let r = raw(&st, "PUT", &format!("/v1/{t}/ok"), None, Some("application/json"), r#"{"k":"v"}"#).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] control anonymous: {}", r.text);
        let r = raw(&st, "PUT", &format!("/v1/{t}/ok"), Some("not.a.token"), Some("application/json"), r#"{"k":"v"}"#)
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] control bad token: {}", r.text);
        for tok in [None, Some("not.a.token")] {
            for tail in [format!("{t}/../x"), format!("{t}/%2e%2e/x"), format!("{t}/./x")] {
                for method in ["GET", "PUT", "PATCH", "DELETE", "OPTIONS"] {
                    let r =
                        raw(&st, method, &format!("/v1/{tail}"), tok, Some("application/json"), r#"{"k":"v"}"#).await;
                    assert_400(n, &format!("{method} {tail} tok={tok:?}"), &r);
                }
                for suffix in [":go", ":go/code"] {
                    let r = raw(&st, "POST", &format!("/v1/{tail}{suffix}"), tok, None, "").await;
                    assert_400(n, &format!("POST {tail}{suffix} tok={tok:?}"), &r);
                }
            }
        }
    }
}

/// The listing refusal names the rule (a `.` or `..` segment) without echoing the prefix.
async fn the_listing_prefix_refusal_names_the_dot_segment_rule() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for prefix in [format!("{t}/../"), format!("{t}/./"), format!("{t}/%2e%2e/")] {
            let r = raw(&st, "GET", &format!("/v1?prefix={prefix}"), Some(&token("alice")), None, "").await;
            assert_400(n, &format!("prefix={prefix}"), &r);
            let detail = r.json["detail"].as_str().unwrap_or_default();
            assert!(detail.contains("'.' or '..'"), "[{n}] prefix={prefix}: the detail names the rule: {detail}");
            assert!(!detail.contains(&t), "[{n}] the detail must not echo the prefix: {detail}");
        }
    }
}

#[test]
fn dot_segment_validators_and_native_ctx_cases() {
    crate::tests::test_support::run_cases!(
        the_addressable_path_validator_refuses_dot_segments,
        the_other_object_path_validators_agree,
        native_ctx_refuses_dot_segments,
        native_compose_refuses_dot_and_at_segment_targets_as_not_found,
    );
}

#[test]
fn dot_segment_data_plane_invoke_and_verb_tier_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_dot_segment_on_the_data_plane_is_refused_for_every_method,
        dotted_names_on_the_data_plane_stay_valid,
        a_dot_segment_in_the_listing_prefix_is_refused,
        a_dot_segment_on_an_invoke_route_is_refused,
        the_verb_tier_refuses_literal_dot_segments,
        a_percent_encoded_dot_name_in_a_verb_path_is_an_ordinary_name,
    );
}

#[test]
fn dot_segment_deploy_management_compose_and_auth_order_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        deploying_a_verb_at_a_dot_segment_route_is_refused,
        the_management_plane_refuses_a_dot_segment_verb_route,
        compose_refuses_dot_and_at_segment_targets_like_an_unresolved_one,
        schedule_and_subscription_targets_with_a_dot_segment_are_refused,
        an_at_segment_on_the_binding_path_is_refused,
        a_dot_segment_is_refused_before_authentication,
        the_listing_prefix_refusal_names_the_dot_segment_rule,
    );
}
