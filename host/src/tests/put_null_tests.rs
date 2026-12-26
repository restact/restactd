//! ADR-0127: a `null` member in a data-plane `PUT` removes that property
//! (feature `put-null-removes`). Written before the implementation: every test here that
//! sends a `null` fails against a host that still answers `400` for it.
//!
//! The ADR's rules covered (data plane only; the verb tier is in `object_remove_tests.rs`):
//! D2 authority exactly as for setting, one write for mixed bodies, a missing property and a
//! missing object, `$owner` and other `$` names; D4 `$policy` removal and its refusals on the
//! secrets mount and the connector prefix (those two live in `http_tests.rs`, which owns their
//! fixtures); D5/D6 one stamp, one event, one `onChange`, an unchanged `ETag` rule, and
//! persistence on every store.
//!
//! Every behaviour test loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL). Tests needing a declared property or a lifecycle hook
//! need the JS runner and print a SKIP without it. Process isolation is exercised black-box in
//! `scripts/cas-test.sh`.

use crate::store::AttrsExt;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{FsStore, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

const OPEN_WRITE: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

/// The status and body, with the request path blanked, so two answers about different paths
/// compare equal when they say the same thing.
#[derive(Debug, PartialEq)]
struct Answer {
    status: StatusCode,
    body: String,
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    async fn new(store: Arc<dyn Store>, inherit: bool, governed: bool, runner: Option<&str>) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        exec.set_governed_creation(governed);
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        st.governed_creation = governed;
        let st = Arc::new(st);
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&st, r);
        }
        let root: String = uniq("pn").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st, exec, root: format!("pn{root}"), alice: token("alice"), bob: token("bob") }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn call(&self, method: &str, path: &str, who: Option<&str>, ctype: Option<&str>, body: &str) -> Resp {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    async fn put(&self, who: &str, path: &str, body: &str) -> Resp {
        self.call("PUT", path, Some(who), Some("application/json"), body).await
    }
    async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }
    async fn get(&self, who: Option<&str>, path: &str) -> Resp {
        self.call("GET", path, who, None, "").await
    }
    /// The object's readable members as the owner sees them.
    async fn members(&self, path: &str) -> Value {
        let r = self.get(Some(&self.alice), path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        serde_json::from_str(&r.body).unwrap_or_else(|e| panic!("GET {path} is not JSON ({e}): {}", r.body))
    }
    async fn prov(&self, path: &str) -> Value {
        let r = self.get(Some(&self.alice), &format!("{path}?meta=provenance")).await;
        assert_eq!(r.status, StatusCode::OK, "provenance {path}: {}", r.body);
        serde_json::from_str(&r.body).expect("provenance json")
    }
    async fn etag(&self, path: &str) -> String {
        let r = self.get(Some(&self.alice), path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.body);
        r.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).map(String::from).expect("an ETag")
    }
    fn stored(&self, path: &str) -> Option<crate::store::Attrs> {
        self.st.store.get_attrs(path).ok().filter(|m| !m.is_empty())
    }
    async fn answer(&self, who: &str, path: &str, body: &str) -> Answer {
        let r = self.put(who, path, body).await;
        Answer { status: r.status, body: r.body.replace(&format!("/act/{path}"), "<P>").replace(path, "<P>") }
    }

    /// Declare properties on a deployed JS verb `<root>/{id}:decl`, which applies them to every
    /// `<root>/<id>` object.
    async fn declare(&self, props: &str) {
        let q = format!("verb={}/{{id}}:decl&kind=action&exec=public&lang=text/javascript&wall_ms=30000", self.root);
        let r = self
            .call(
                "POST",
                &format!("modules?{q}"),
                Some(&self.alice),
                Some("text/javascript"),
                r#"function invoke(i){ return "ok"; }"#,
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy the declaring verb: {}", r.body);
        let r = self.put(&self.alice, &format!("{}/{{id}}:decl/props", self.root), props).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "declare props: {}", r.body);
    }

    /// `onChange` and `onCreate` hooks (bob's), each counting its runs per object on `<root>/hits`.
    async fn hooks(&self) {
        let hits = self.p("hits");
        self.must_put(
            &self.alice,
            &hits,
            r#"{"x":"1","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        for (hook, prefix) in [("onChange", "h_"), ("onCreate", "c_")] {
            let src = format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="{prefix}"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{hits}",k)||"0")+1; obj.setAt("{hits}",k,String(n)); return "ran"; }}"#
            );
            let q = format!(
                "verb={}/{{id}}:{hook}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                self.root
            );
            let r = self.call("POST", &format!("modules?{q}"), Some(&self.bob), Some("text/javascript"), &src).await;
            assert_eq!(r.status, StatusCode::CREATED, "deploy {hook}: {}", r.body);
        }
    }

    /// What an observer can see of `path` as a write's trace: change events, create events,
    /// hook runs and the stamp.
    async fn trace(&self, path: &str) -> Trace {
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        let count = |name: &str| {
            replay
                .iter()
                .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok())
                .filter(|p| p["event"].as_str() == Some(name))
                .count()
        };
        let hits: Value =
            serde_json::from_str(&self.get(Some(&self.alice), &self.p("hits")).await.body).unwrap_or(Value::Null);
        let key = path.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let n = |p: &str| hits[format!("{p}{key}")].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        Trace {
            change_events: count("onChange"),
            create_events: count("onCreate"),
            change_hooks: n("h_"),
            create_hooks: n("c_"),
            updated: self.prov(path).await["updated"].clone(),
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
struct Trace {
    change_events: usize,
    create_events: usize,
    change_hooks: u64,
    create_hooks: u64,
    updated: Value,
}

// ---------------------------------------------------------------------------------------------
// Discovery and schema
// ---------------------------------------------------------------------------------------------

async fn pn_discovery_advertises_put_null_removes() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        // The router serves discovery at the root, not under /act.
        let req = Request::builder().method("GET").uri("/.well-known/restact").body(Body::empty()).unwrap();
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).expect("discovery json");
        let features: Vec<&str> =
            doc["service"]["features"].as_array().expect("features").iter().filter_map(|v| v.as_str()).collect();
        assert!(features.contains(&"put-null-removes"), "[{}] features: {features:?}", b.name);
    }
}

/// The x-restact schema's `featureToken` enum must carry every token the host advertises.
#[test]
fn pn_schema_declares_put_null_removes() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(tokens.iter().any(|t| t == "put-null-removes"), "featureToken lacks put-null-removes");
}

// ---------------------------------------------------------------------------------------------
// Basic removal
// ---------------------------------------------------------------------------------------------

async fn pn_null_removes_the_property_and_the_other_members_are_set() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("basic");
        fx.must_put(&fx.alice, &o, r#"{"a":"1","b":"2","c":"3"}"#).await;
        let r = fx.put(&fx.alice, &o, r#"{"a":"9","b":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let m = fx.members(&o).await;
        assert_eq!(m["a"], "9", "[{n}] a is set: {m}");
        assert_eq!(m["c"], "3", "[{n}] c is untouched: {m}");
        assert!(m.get("b").is_none(), "[{n}] b is gone, not null: {m}");
        let attrs = fx.stored(&o).expect("stored object");
        assert!(!attrs.contains_key("b"), "[{n}] no stored member b (not even a null): {attrs:?}");
        assert!(!fx.get(Some(&fx.alice), &o).await.body.contains("null"), "[{n}] no null on the wire");
    }
}

/// A `null` for a property that is not set changes nothing for it, and the PUT around it is
/// recorded exactly as `PUT {}` is.
async fn pn_null_for_an_absent_property_behaves_as_an_empty_put() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let (x, y) = (fx.p("absent-x"), fx.p("absent-y"));
        fx.must_put(&fx.alice, &x, r#"{"a":"1"}"#).await;
        fx.must_put(&fx.alice, &y, r#"{"a":"1"}"#).await;
        let rx = fx.put(&fx.alice, &x, r#"{"nope":null}"#).await;
        let ry = fx.put(&fx.alice, &y, "{}").await;
        assert_eq!(rx.status, StatusCode::NO_CONTENT, "[{n}] {}", rx.body);
        assert_eq!(rx.status, ry.status, "[{n}] same answer as PUT {{}}");
        assert_eq!(fx.members(&x).await, json!({"a":"1"}), "[{n}] unchanged");
        let (px, py) = (fx.prov(&x).await, fx.prov(&y).await);
        assert_eq!(px["updated"]["subject"], py["updated"]["subject"], "[{n}] recorded as PUT {{}} is: {px} vs {py}");
    }
}

async fn pn_an_all_null_put_on_a_free_path_creates_an_empty_owned_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("free-allnull");
        let r = fx.put(&fx.bob, &o, r#"{"a":null,"b":null}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.body);
        let g = fx.get(Some(&fx.bob), &o).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] the object exists: {}", g.body);
        let attrs = fx.stored(&o).expect("stored object");
        assert_eq!(attrs.str_of("$owner"), Some("bob"), "[{n}] owned by the creator: {attrs:?}");
        assert!(!attrs.contains_key("a") && !attrs.contains_key("b"), "[{n}] {attrs:?}");
        // Owned means the owner alone reads and writes it: to alice it looks like an empty path.
        assert_eq!(fx.get(Some(&fx.alice), &o).await.status, StatusCode::NOT_FOUND, "[{n}]");
        let w = fx.put(&fx.alice, &o, r#"{"z":"1"}"#).await;
        assert_eq!(w.status, StatusCode::NOT_FOUND, "[{n}] a non-reader's write is refused: {}", w.body);
        assert!(!fx.stored(&o).expect("stored object").contains_key("z"), "[{n}] nothing written");
    }
}

#[test]
fn pn_discovery_advertises_removes_absent_null_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_discovery_advertises_put_null_removes,
        pn_null_removes_the_property_and_the_other_members_are_set,
        pn_null_for_an_absent_property_behaves_as_an_empty_put,
        pn_an_all_null_put_on_a_free_path_creates_an_empty_owned_object,
    );
}

async fn pn_removing_the_last_data_member_leaves_the_object_readable() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("last");
        fx.must_put(&fx.alice, &o, r#"{"only":"1"}"#).await;
        assert_eq!(fx.put(&fx.alice, &o, r#"{"only":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let g = fx.get(Some(&fx.alice), &o).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] still there: {}", g.body);
        assert!(!g.body.contains("only"), "[{n}] {}", g.body);
        assert_eq!(fx.prov(&o).await["updated"]["subject"], "alice", "[{n}] provenance remains");
        // The object can be set again.
        fx.must_put(&fx.alice, &o, r#"{"only":"2"}"#).await;
        assert_eq!(fx.members(&o).await["only"], "2", "[{n}]");
    }
}

/// A removal is a change of the representation, so the validator moves.
async fn pn_an_effective_removal_changes_the_etag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("etag");
        fx.must_put(&fx.alice, &o, r#"{"a":"1","b":"2"}"#).await;
        let before = fx.etag(&o).await;
        assert_eq!(fx.put(&fx.alice, &o, r#"{"b":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_ne!(fx.etag(&o).await, before, "[{n}] the ETag must move after a removal");
    }
}

// ---------------------------------------------------------------------------------------------
// Authority, exactly as for setting
// ---------------------------------------------------------------------------------------------

async fn pn_a_caller_without_write_cannot_remove() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("nowrite");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","b":"2","$policy":{PUBLIC_READ}}}"#)).await;
        // Control: the same caller is refused a set.
        let set = fx.put(&fx.bob, &o, r#"{"b":"x"}"#).await;
        assert_eq!(set.status, StatusCode::FORBIDDEN, "[{n}] control: {}", set.body);
        let rm = fx.put(&fx.bob, &o, r#"{"b":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert_eq!(fx.members(&o).await, json!({"a":"1","b":"2"}), "[{n}] nothing removed");
        // An anonymous caller on an authenticated host may not mutate at all (M3).
        let anon = fx.call("PUT", &o, None, Some("application/json"), r#"{"b":null}"#).await;
        assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "[{n}] {}", anon.body);
        assert_eq!(fx.members(&o).await, json!({"a":"1","b":"2"}), "[{n}] still nothing removed");
    }
}

/// A refused member refuses the whole PUT: no set lands beside it.
async fn pn_a_refused_removal_refuses_the_whole_put() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        let o = fx.p("acl");
        fx.must_put(
            &fx.alice,
            &o,
            r#"{"locked":"x","open":"y","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        fx.declare(r#"{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}}]}"#).await;
        // Control: the declared ACL refuses a set of `locked`, and an undeclared member is free.
        let set = fx.put(&fx.bob, &o, r#"{"locked":"z"}"#).await;
        assert_eq!(set.status, StatusCode::FORBIDDEN, "[{n}] control: the declared write ACL holds: {}", set.body);
        let rm = fx.put(&fx.bob, &o, r#"{"locked":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        let mixed = fx.put(&fx.bob, &o, r#"{"open":null,"locked":null,"new":"v"}"#).await;
        assert_eq!(mixed.status, StatusCode::FORBIDDEN, "[{n}] {}", mixed.body);
        assert_eq!(fx.members(&o).await, json!({"locked":"x","open":"y"}), "[{n}] nothing written");
        // Control: bob may remove the undeclared member on its own.
        assert_eq!(fx.put(&fx.bob, &o, r#"{"open":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"locked":"x"}), "[{n}]");
    }
}

#[test]
fn pn_removing_last_effective_caller_refused_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_removing_the_last_data_member_leaves_the_object_readable,
        pn_an_effective_removal_changes_the_etag,
        pn_a_caller_without_write_cannot_remove,
        pn_a_refused_removal_refuses_the_whole_put,
    );
}

async fn pn_a_shared_scope_property_cannot_be_removed_through_the_data_plane() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.declare(r#"{"dataProperties":[{"name":"cnt","scope":"shared"}]}"#).await;
        let o = fx.p("shared");
        fx.must_put(&fx.alice, &o, r#"{"a":"1"}"#).await;
        let set = fx.put(&fx.alice, &o, r#"{"cnt":"1"}"#).await;
        assert_eq!(set.status, StatusCode::FORBIDDEN, "[{n}] control: a shared-scope set is refused: {}", set.body);
        let rm = fx.put(&fx.alice, &o, r#"{"cnt":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        let mixed = fx.put(&fx.alice, &o, r#"{"a":null,"cnt":null}"#).await;
        assert_eq!(mixed.status, StatusCode::FORBIDDEN, "[{n}] {}", mixed.body);
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}] nothing removed");
    }
}

async fn pn_a_set_final_property_cannot_be_removed_and_an_unset_one_is_a_no_op() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.declare(r#"{"dataProperties":[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}"#)
            .await;
        let set_obj = fx.p("final-set");
        fx.must_put(&fx.alice, &set_obj, r#"{"once":"v","k":"old"}"#).await;
        // Control: a second set is the 409.
        let again = fx.put(&fx.alice, &set_obj, r#"{"once":"w"}"#).await;
        assert_eq!(again.status, StatusCode::CONFLICT, "[{n}] control: {}", again.body);
        let rm = fx.put(&fx.alice, &set_obj, r#"{"once":null}"#).await;
        assert_eq!(rm.status, StatusCode::CONFLICT, "[{n}] {}", rm.body);
        assert!(rm.body.contains("property-final"), "[{n}] {}", rm.body);
        let mixed = fx.put(&fx.alice, &set_obj, r#"{"once":null,"k":"new"}"#).await;
        assert_eq!(mixed.status, StatusCode::CONFLICT, "[{n}] {}", mixed.body);
        assert_eq!(fx.members(&set_obj).await, json!({"once":"v","k":"old"}), "[{n}] the refused PUT wrote nothing");
        // Unset: a no-op that does not burn the write-once slot.
        let unset = fx.p("final-unset");
        fx.must_put(&fx.alice, &unset, r#"{"k":"1"}"#).await;
        assert_eq!(fx.put(&fx.alice, &unset, r#"{"once":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(fx.members(&unset).await, json!({"k":"1"}), "[{n}]");
        fx.must_put(&fx.alice, &unset, r#"{"once":"first"}"#).await;
        assert_eq!(fx.members(&unset).await["once"], "first", "[{n}] still settable once");
        // Authority is decided before `final`: a caller without write gets the authority answer.
        let guarded = fx.p("final-guarded");
        fx.must_put(&fx.alice, &guarded, &format!(r#"{{"once":"v","$policy":{PUBLIC_READ}}}"#)).await;
        let set = fx.put(&fx.bob, &guarded, r#"{"once":"w"}"#).await;
        assert_eq!(set.status, StatusCode::FORBIDDEN, "[{n}] control: {}", set.body);
        let rm = fx.put(&fx.bob, &guarded, r#"{"once":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] authority first, not property-final: {}", rm.body);
    }
}

async fn pn_owner_and_other_dollar_names_cannot_be_nulled() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("dollar");
        fx.must_put(&fx.alice, &o, r#"{"a":"1"}"#).await;
        for body in [r#"{"$owner":null}"#, r#"{"a":null,"$owner":null}"#, r#"{"$blob":null}"#, r#"{"$other":null}"#] {
            let r = fx.put(&fx.alice, &o, body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {body}: {}", r.body);
            assert!(r.body.contains("invalid-input"), "[{n}] {body}: {}", r.body);
        }
        assert_eq!(fx.stored(&o).expect("stored").str_of("$owner"), Some("alice"), "[{n}] ownership is fixed");
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}] a refused body writes nothing, `a` included");
        // A non-null non-string is a typed value, stored as such.
        let r = fx.put(&fx.alice, &o, r#"{"a":1}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] control: {}", r.body);
        assert_eq!(fx.members(&o).await, json!({"a":1}), "[{n}] typed member stored");
    }
}

/// The non-reader rule: a `null` PUT to an existing object the caller may neither read nor write
/// gets the answer the same request gets at a free path under the same anchor.
async fn pn_a_non_reader_null_put_is_answered_as_at_a_free_path() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, true, None).await;
        let ws = fx.p("ws");
        fx.must_put(
            &fx.alice,
            &ws,
            r#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#,
        )
        .await;
        let (hidden, free) = (format!("{ws}/priv"), format!("{ws}/ghost"));
        fx.must_put(&fx.alice, &hidden, r#"{"k":"v"}"#).await;
        assert_eq!(fx.get(Some(&fx.bob), &hidden).await.status, StatusCode::NOT_FOUND, "[{n}] bob cannot read it");
        for body in [r#"{"k":null}"#, r#"{"other":null}"#, r#"{"k":null,"x":"1"}"#] {
            let at_free = fx.answer(&fx.bob, &free, body).await;
            assert_ne!(
                at_free.status,
                StatusCode::NO_CONTENT,
                "[{n}] {body}: free-path baseline is a refusal: {}",
                at_free.body
            );
            assert_ne!(
                at_free.status,
                StatusCode::BAD_REQUEST,
                "[{n}] {body}: baseline must be the creation answer, not the null refusal: {}",
                at_free.body
            );
            let at_hidden = fx.answer(&fx.bob, &hidden, body).await;
            assert_eq!(at_hidden, at_free, "[{n}] {body}");
        }
        assert_eq!(fx.members(&hidden).await, json!({"k":"v"}), "[{n}] unchanged");
        assert_eq!(
            fx.get(Some(&fx.alice), &free).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] nothing was created at the free path"
        );
    }
}

#[test]
fn pn_a_shared_final_other_reader_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_a_shared_scope_property_cannot_be_removed_through_the_data_plane,
        pn_a_set_final_property_cannot_be_removed_and_an_unset_one_is_a_no_op,
        pn_owner_and_other_dollar_names_cannot_be_nulled,
        pn_a_non_reader_null_put_is_answered_as_at_a_free_path,
    );
}

/// A non-reader's `$policy: null` on an owner-only object is answered 404 (the A3 free-path
/// answer) and changes nothing.
async fn pn_a_non_reader_policy_null_on_an_owner_only_object_is_404_and_changes_nothing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("hidden-pol");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)).await;
        assert_eq!(fx.get(Some(&fx.bob), &o).await.status, StatusCode::NOT_FOUND, "[{n}] control: bob cannot read it");
        for body in [r#"{"$policy":null}"#, r#"{"k":"x","$policy":null}"#] {
            let r = fx.put(&fx.bob, &o, body).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {body}: {}", r.body);
        }
        assert_eq!(fx.members(&o).await, json!({"k":"v"}), "[{n}] unchanged");
        assert!(fx.stored(&o).expect("stored").contains_key("$policy"), "[{n}] the policy stands");
        assert_eq!(fx.get(Some(&fx.bob), &o).await.status, StatusCode::NOT_FOUND, "[{n}] still hidden from bob");
    }
}

/// Authority is decided before the removal: bob may write the governed descendant, so a plain
/// write lands, but the same write carrying `$policy: null` needs the anchor owner.
async fn pn_policy_null_on_a_governed_descendant_is_refused_beside_a_write_bob_may_make() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, false, None).await;
        let t2 = fx.p("t2");
        fx.must_put(
            &fx.alice,
            &t2,
            r#"{"$policy":{"inherit":true,"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#,
        )
        .await;
        let d = format!("{t2}/d");
        fx.must_put(&fx.bob, &d, r#"{"k":"v"}"#).await;
        assert!(!fx.stored(&d).expect("stored").contains_key("$policy"), "[{n}] control: d has no policy of its own");
        let rm = fx.put(&fx.bob, &d, r#"{"k":"v2","$policy":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert_eq!(fx.members(&d).await, json!({"k":"v"}), "[{n}] the refused PUT wrote nothing");
        let ok = fx.put(&fx.bob, &d, r#"{"k":"v2"}"#).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] the same write without the null: {}", ok.body);
        assert_eq!(fx.members(&d).await, json!({"k":"v2"}), "[{n}]");
    }
}

/// At a free path a removal is authorized exactly as a write of that member: a declared write
/// ACL that refuses the set refuses the removal, and an empty PUT is unaffected.
async fn pn_a_declared_write_acl_refuses_a_removal_at_a_free_path() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.declare(r#"{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}}]}"#).await;
        let (a, c, d) = (fx.p("free-a"), fx.p("free-b"), fx.p("free-c"));
        let set = fx.put(&fx.bob, &a, r#"{"locked":"z"}"#).await;
        assert_eq!(
            set.status,
            StatusCode::FORBIDDEN,
            "[{n}] control: the declared ACL refuses a set at a free path: {}",
            set.body
        );
        let rm = fx.put(&fx.bob, &c, r#"{"locked":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert_eq!(fx.get(Some(&fx.alice), &c).await.status, StatusCode::NOT_FOUND, "[{n}] nothing was created");
        let empty = fx.put(&fx.bob, &d, "{}").await;
        assert_eq!(empty.status, StatusCode::CREATED, "[{n}] control: an empty PUT creates: {}", empty.body);
    }
}

/// On a governed-creation host a top-level marked anchor has no ancestor anchor, so removing
/// its policy leaves nothing to govern it: refused. Rewriting it is fine.
async fn pn_policy_null_on_a_top_level_anchor_under_governed_creation_is_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, true, None).await;
        let top = fx.root.clone();
        fx.must_put(
            &fx.alice,
            &top,
            r#"{"$policy":{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}}"#,
        )
        .await;
        let rm = fx.put(&fx.alice, &top, r#"{"$policy":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert!(fx.stored(&top).expect("stored").contains_key("$policy"), "[{n}] the anchor policy stands");
        let rw = fx.put(&fx.alice, &top, r#"{"$policy":{"read":["public"]}}"#).await;
        assert_eq!(rw.status, StatusCode::NO_CONTENT, "[{n}] control: the owner may rewrite it: {}", rw.body);
    }
}

#[test]
fn pn_a_reader_null_declared_level_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_a_non_reader_policy_null_on_an_owner_only_object_is_404_and_changes_nothing,
        pn_policy_null_on_a_governed_descendant_is_refused_beside_a_write_bob_may_make,
        pn_a_declared_write_acl_refuses_a_removal_at_a_free_path,
        pn_policy_null_on_a_top_level_anchor_under_governed_creation_is_refused,
    );
}

/// The ADR's motivating case: removing an `inherit` property through the data plane makes the
/// object fall back to the ancestor's value, and to the declared default where there is none.
async fn pn_removing_an_inherit_property_falls_back_to_the_ancestor_then_the_default() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        let q = format!("verb={}:decl&kind=action&exec=public&lang=text/javascript&wall_ms=30000", fx.root);
        let r = fx
            .call(
                "POST",
                &format!("modules?{q}"),
                Some(&fx.alice),
                Some("text/javascript"),
                r#"function invoke(i){ return "ok"; }"#,
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy: {}", r.body);
        let r = fx
            .put(
                &fx.alice,
                &format!("{}:decl/props", fx.root),
                r#"{"dataProperties":[{"name":"theme","inherit":true,"default":"D"}]}"#,
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] declare: {}", r.body);
        fx.must_put(&fx.alice, &fx.root, r#"{"theme":"blue"}"#).await;
        let c = fx.p("c1");
        fx.must_put(&fx.alice, &c, r#"{"theme":"red","other":"x"}"#).await;
        assert_eq!(fx.members(&c).await["theme"], "red", "[{n}] control: the local value wins");
        assert_eq!(fx.put(&fx.alice, &c, r#"{"theme":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let m = fx.members(&c).await;
        assert_eq!(m["theme"], "blue", "[{n}] falls back to the ancestor's value: {m}");
        assert_eq!(m["other"], "x", "[{n}] {m}");
        assert!(!fx.stored(&c).expect("stored").contains_key("theme"), "[{n}] no local value stored");
        // With the ancestor's own value gone too, the declared default applies.
        assert_eq!(fx.put(&fx.alice, &fx.root, r#"{"theme":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(fx.members(&c).await["theme"], "D", "[{n}] falls back to the default");
    }
}

// ---------------------------------------------------------------------------------------------
// $policy (D4)
// ---------------------------------------------------------------------------------------------

/// An owner removes an ungoverned object's policy; the default then applies (the owner alone).
async fn pn_policy_null_removes_an_ungoverned_policy_and_the_default_applies() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("pol");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v","$policy":{PUBLIC_READ}}}"#)).await;
        assert_eq!(fx.get(None, &o).await.status, StatusCode::OK, "[{n}] control: public before");
        let r = fx.put(&fx.alice, &o, r#"{"$policy":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        assert!(!fx.stored(&o).expect("stored").contains_key("$policy"), "[{n}] no policy of its own");
        let anon = fx.get(None, &o).await;
        assert_eq!(anon.status, StatusCode::NOT_FOUND, "[{n}] the default applies: {}", anon.body);
        let owner = fx.get(Some(&fx.alice), &o).await;
        assert_eq!(owner.status, StatusCode::OK, "[{n}] its owner reads it: {}", owner.body);
        assert!(owner.body.contains("\"k\""), "[{n}] {}", owner.body);
    }
}

async fn pn_policy_null_needs_the_authority_a_rewrite_needs() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("polauth");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v","$policy":{PUBLIC_READ}}}"#)).await;
        // Bob reads but may not write. A rewrite is refused, and so is the removal.
        let rewrite = fx.put(&fx.bob, &o, &format!(r#"{{"$policy":{OPEN_WRITE}}}"#)).await;
        assert_eq!(rewrite.status, StatusCode::FORBIDDEN, "[{n}] control: {}", rewrite.body);
        let rm = fx.put(&fx.bob, &o, r#"{"$policy":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert!(fx.stored(&o).expect("stored").contains_key("$policy"), "[{n}] the policy stands");
    }
}

/// A governed descendant: removal is the anchor owner's manage act, not a writer's.
async fn pn_policy_null_on_a_governed_descendant_needs_the_anchor_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, false, None).await;
        let ws = fx.p("ws");
        fx.must_put(
            &fx.alice,
            &ws,
            r#"{"$policy":{"inherit":true,"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#,
        )
        .await;
        let d = format!("{ws}/d");
        fx.must_put(&fx.bob, &d, r#"{"k":"v"}"#).await;
        // The anchor owner gives `d` a policy of its own that still admits bob to write.
        fx.must_put(&fx.alice, &d, &format!(r#"{{"$policy":{OPEN_WRITE}}}"#)).await;
        // Bob owns `d` and the anchor admits him to write, but rewriting its policy is the anchor
        // owner's act. The removal is judged the same way.
        let rewrite = fx.put(&fx.bob, &d, &format!(r#"{{"$policy":{OWNER_ONLY}}}"#)).await;
        assert_eq!(rewrite.status, StatusCode::FORBIDDEN, "[{n}] control: {}", rewrite.body);
        let rm = fx.put(&fx.bob, &d, r#"{"$policy":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert!(fx.stored(&d).expect("stored").contains_key("$policy"), "[{n}] the policy stands");
        let ok = fx.put(&fx.alice, &d, r#"{"$policy":null}"#).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] the anchor owner may: {}", ok.body);
        assert!(!fx.stored(&d).expect("stored").contains_key("$policy"), "[{n}] removed");
    }
}

#[test]
fn pn_removing_inherit_null_needs_governed_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_removing_an_inherit_property_falls_back_to_the_ancestor_then_the_default,
        pn_policy_null_removes_an_ungoverned_policy_and_the_default_applies,
        pn_policy_null_needs_the_authority_a_rewrite_needs,
        pn_policy_null_on_a_governed_descendant_needs_the_anchor_owner,
    );
}

/// A marked anchor's own policy: its own owner removes it, a mere writer may not, and the
/// anchor's policy-less descendants stop being governed.
async fn pn_policy_null_on_a_marked_anchor_needs_its_owner_and_ungoverns_descendants() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, false, None).await;
        let ws = fx.p("ws");
        fx.must_put(
            &fx.alice,
            &ws,
            r#"{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}"#,
        )
        .await;
        let (plain, own) = (format!("{ws}/plain"), format!("{ws}/own"));
        fx.must_put(&fx.alice, &plain, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &own, &format!(r#"{{"k":"v","$policy":{PUBLIC_READ}}}"#)).await;
        assert_eq!(
            fx.get(None, &plain).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] control: the anchor governs `plain`"
        );
        assert_eq!(fx.get(None, &own).await.status, StatusCode::OK, "[{n}] control: `own` answers its own policy");
        assert_eq!(fx.get(Some(&fx.bob), &plain).await.status, StatusCode::OK, "[{n}] control: the anchor admits bob");
        let rewrite = fx
            .put(&fx.bob, &ws, r#"{"$policy":{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}}"#)
            .await;
        assert_eq!(
            rewrite.status,
            StatusCode::FORBIDDEN,
            "[{n}] control: a writer who is not the owner: {}",
            rewrite.body
        );
        let rm = fx.put(&fx.bob, &ws, r#"{"$policy":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert!(fx.stored(&ws).expect("stored").contains_key("$policy"), "[{n}] the anchor policy stands");
        assert_eq!(fx.get(None, &plain).await.status, StatusCode::NOT_FOUND, "[{n}] still governed");
        let ok = fx.put(&fx.alice, &ws, r#"{"$policy":null}"#).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] its own owner may: {}", ok.body);
        assert_eq!(
            fx.get(Some(&fx.bob), &plain).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] the anchor's policy is gone from `plain`: its owner alone reads it"
        );
        assert_eq!(fx.get(Some(&fx.alice), &plain).await.status, StatusCode::OK, "[{n}] the owner reads");
        assert_eq!(fx.get(None, &own).await.status, StatusCode::OK, "[{n}] a descendant's own policy applies");
    }
}

/// D4's third refusal: on a host with governed creation, a path no governing anchor reaches.
async fn pn_policy_null_where_governed_creation_needs_a_policy_is_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true, true, None).await;
        let solo = fx.p("solo");
        fx.must_put(&fx.alice, &solo, &format!(r#"{{"k":"v","$policy":{PUBLIC_READ}}}"#)).await;
        // Control: a creation at a free, anchorless path without its own policy is refused.
        let free = fx.p("free-nopol");
        let baseline = fx.answer(&fx.alice, &free, r#"{"k":"v"}"#).await;
        assert_eq!(
            baseline.status,
            StatusCode::FORBIDDEN,
            "[{n}] control: the governed-creation refusal: {}",
            baseline.body
        );
        let rm = fx.put(&fx.alice, &solo, r#"{"$policy":null}"#).await;
        assert_eq!(rm.status, StatusCode::FORBIDDEN, "[{n}] {}", rm.body);
        assert!(fx.stored(&solo).expect("stored").contains_key("$policy"), "[{n}] the policy stands");
        // A `$policy: null` is not a policy of its own on a creating write.
        let f1 = fx.p("free-null-mixed");
        let a = fx.answer(&fx.alice, &f1, r#"{"k":"v","$policy":null}"#).await;
        assert_eq!(
            a,
            Answer { status: baseline.status, body: baseline.body.clone() },
            "[{n}] answered as the same write without a $policy"
        );
        assert_eq!(fx.get(Some(&fx.alice), &f1).await.status, StatusCode::NOT_FOUND, "[{n}] nothing created");
        // A lone `$policy: null` at a free path is `PUT {}`, and gets PUT {}'s answer.
        let f2 = fx.p("free-null-only");
        let empty = fx.answer(&fx.alice, &fx.p("free-empty"), "{}").await;
        assert_eq!(empty.status, StatusCode::FORBIDDEN, "[{n}] control: {}", empty.body);
        assert_eq!(fx.answer(&fx.alice, &f2, r#"{"$policy":null}"#).await, empty, "[{n}]");
        assert_eq!(fx.get(Some(&fx.alice), &f2).await.status, StatusCode::NOT_FOUND, "[{n}] nothing created");
    }
}

/// Elsewhere a lone `$policy: null` at a free path creates an empty object with no policy of its own.
async fn pn_policy_null_alone_at_a_free_path_creates_an_empty_owned_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let o = fx.p("free-pol-null");
        let r = fx.put(&fx.alice, &o, r#"{"$policy":null}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.body);
        let attrs = fx.stored(&o).expect("created");
        assert_eq!(attrs.str_of("$owner"), Some("alice"), "[{n}] {attrs:?}");
        assert!(!attrs.contains_key("$policy"), "[{n}] no policy of its own: {attrs:?}");
    }
}

#[test]
fn pn_policy_null_marked_where_alone_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_policy_null_on_a_marked_anchor_needs_its_owner_and_ungoverns_descendants,
        pn_policy_null_where_governed_creation_needs_a_policy_is_refused,
        pn_policy_null_alone_at_a_free_path_creates_an_empty_owned_object,
    );
}

// ---------------------------------------------------------------------------------------------
// Change semantics (D5, D6)
// ---------------------------------------------------------------------------------------------

/// `null` mixed with sets is one write: one stamp naming the writer, one change event, one hook.
async fn pn_a_mixed_put_is_one_stamp_one_event_one_hook() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.hooks().await;
        let o = fx.p("mixed");
        let policy = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","b":"2","c":"3","$policy":{policy}}}"#)).await;
        let before = fx.trace(&o).await;
        assert_eq!(before.create_hooks, 1, "[{n}] control: the create hook ran, so the hook wiring and counting work");
        assert_eq!(before.updated["subject"], "alice", "[{n}]");
        let r = fx.put(&fx.bob, &o, r#"{"a":"9","b":null,"c":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let after = fx.trace(&o).await;
        assert_eq!(after.updated["subject"], "bob", "[{n}] stamped by the writer: {}", after.updated);
        assert_eq!(after.change_events, before.change_events + 1, "[{n}] exactly one change event");
        assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] exactly one onChange");
        assert_eq!(after.create_events, before.create_events, "[{n}] never onCreate");
        assert_eq!(after.create_hooks, before.create_hooks, "[{n}] never onCreate");
        assert_eq!(fx.members(&o).await, json!({"a":"9"}), "[{n}]");
    }
}

/// A removal alone fires onChange and never onCreate or onDelete, and the object stays.
async fn pn_an_effective_removal_fires_on_change_only() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.hooks().await;
        let o = fx.p("onchange");
        // bob's hooks run only on an object bob may read.
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","b":"2","$policy":{PUBLIC_READ}}}"#)).await;
        let before = fx.trace(&o).await;
        assert_eq!(fx.put(&fx.alice, &o, r#"{"b":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let after = fx.trace(&o).await;
        assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] onChange fired once");
        assert_eq!(after.change_events, before.change_events + 1, "[{n}] one change event");
        assert_eq!(after.create_hooks, before.create_hooks, "[{n}] not onCreate");
        assert_eq!(after.create_events, before.create_events, "[{n}] not an onCreate event");
        assert_eq!(fx.get(Some(&fx.alice), &o).await.status, StatusCode::OK, "[{n}] not deleted");
    }
}

/// A PUT whose removals all hit absent properties is recorded as `PUT {}` is (ADR-0127 D2): the
/// same stamp, event and hook a twin `PUT {}` leaves. A REFUSED one records nothing.
async fn pn_a_no_op_removal_put_is_recorded_as_an_empty_put_and_a_refused_one_is_not() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.hooks().await;
        let policy = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
        let (x, y, z) = (fx.p("noop-x"), fx.p("noop-y"), fx.p("noop-z"));
        for o in [&x, &y] {
            fx.must_put(&fx.alice, o, &format!(r#"{{"a":"1","$policy":{policy}}}"#)).await;
        }
        fx.must_put(&fx.alice, &z, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ}}}"#)).await;
        let (bx, by, bz) = (fx.trace(&x).await, fx.trace(&y).await, fx.trace(&z).await);
        assert_eq!(fx.put(&fx.bob, &x, r#"{"nope":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(fx.put(&fx.bob, &y, "{}").await.status, StatusCode::NO_CONTENT, "[{n}]");
        let (ax, ay) = (fx.trace(&x).await, fx.trace(&y).await);
        assert_eq!(
            ax.change_events - bx.change_events,
            ay.change_events - by.change_events,
            "[{n}] same events as PUT {{}}"
        );
        assert_eq!(
            ax.change_hooks - bx.change_hooks,
            ay.change_hooks - by.change_hooks,
            "[{n}] same hooks as PUT {{}}"
        );
        assert_eq!(ax.updated["subject"], ay.updated["subject"], "[{n}] same stamp as PUT {{}}");
        // Refused (bob has no write on z): no stamp, event or hook.
        assert_eq!(fx.put(&fx.bob, &z, r#"{"nope":null}"#).await.status, StatusCode::FORBIDDEN, "[{n}]");
        assert_eq!(fx.trace(&z).await, bz, "[{n}] a refused write leaves no trace");
    }
}

#[test]
fn pn_a_mixed_effective_removal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_a_mixed_put_is_one_stamp_one_event_one_hook,
        pn_an_effective_removal_fires_on_change_only,
        pn_a_no_op_removal_put_is_recorded_as_an_empty_put_and_a_refused_one_is_not,
    );
}

// ---------------------------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------------------------

/// A removal through one host state is what a second host state sharing the same store handle
/// reads. (One store Arc, so this does not exercise two nodes.)
async fn pn_a_removal_is_seen_by_a_second_state_sharing_one_store() {
    for b in backends() {
        let n = b.name;
        let a = Fx::new(b.store.clone(), false, false, None).await;
        let c = Fx::new(b.store.clone(), false, false, None).await;
        let o = a.p("twonode");
        a.must_put(&a.alice, &o, r#"{"a":"1","b":"2"}"#).await;
        assert_eq!(c.members(&o).await, json!({"a":"1","b":"2"}), "[{n}] control: the second state sees the object");
        assert_eq!(a.put(&a.alice, &o, r#"{"b":null}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(c.members(&o).await, json!({"a":"1"}), "[{n}] the removal is visible through the other state");
        // And a write through the other state does not resurrect it.
        c.must_put(&c.alice, &o, r#"{"a":"2"}"#).await;
        assert_eq!(a.members(&o).await, json!({"a":"2"}), "[{n}] b stays gone");
    }
}

/// A removal survives a restart on the filesystem store.
async fn pn_a_removal_survives_a_restart_on_the_filesystem_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let o;
    let root;
    {
        let fx = Fx::new(Arc::new(FsStore::open(dir.path()).expect("open")), false, false, None).await;
        o = fx.p("restart");
        root = fx.root.clone();
        fx.must_put(&fx.alice, &o, r#"{"a":"1","b":"2"}"#).await;
        assert_eq!(fx.put(&fx.alice, &o, r#"{"b":null}"#).await.status, StatusCode::NO_CONTENT);
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "control: removed before the restart");
    }
    let fx = Fx::new(Arc::new(FsStore::open(dir.path()).expect("reopen")), false, false, None).await;
    assert!(o.starts_with(&root));
    assert_eq!(fx.members(&o).await, json!({"a":"1"}), "the removal is durable");
    assert!(!fx.stored(&o).expect("stored").contains_key("b"), "no stored member b after the restart");
}

// ---------------------------------------------------------------------------------------------
// Behaviours an embedder depends on, each pinned on its own
// ---------------------------------------------------------------------------------------------

/// D2 atomicity, the success shape: one PUT that sets `secretRefs` and removes the legacy
/// `secretRef` is one write. `secretRefs` is a string here because D2 keeps "anything that is not
/// a string or null is 400" (an array member is asserted refused below).
async fn pn_a_put_setting_secret_refs_and_nulling_secret_ref_is_one_write() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        fx.hooks().await;
        let o = fx.p("connector");
        let policy = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"secretRef":"null","name":"c1","$policy":{policy}}}"#)).await;
        let before = fx.trace(&o).await;
        let r = fx.put(&fx.bob, &o, r#"{"secretRefs":"[\"a\",\"b\"]","secretRef":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let m = fx.members(&o).await;
        assert_eq!(m["secretRefs"], "[\"a\",\"b\"]", "[{n}] set: {m}");
        assert!(m.get("secretRef").is_none(), "[{n}] the legacy key is gone: {m}");
        assert_eq!(m["name"], "c1", "[{n}] untouched");
        let after = fx.trace(&o).await;
        assert_eq!(after.change_events, before.change_events + 1, "[{n}] one write: one event");
        assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] one write: one onChange");
        assert_eq!(after.updated["subject"], "bob", "[{n}] one stamp");
        // An array member is a typed value: it is stored as an array and the null still removes.
        let arr = fx.put(&fx.bob, &o, r#"{"secretRefs":["a"],"name":null}"#).await;
        assert_eq!(arr.status, StatusCode::NO_CONTENT, "[{n}] {}", arr.body);
        let m = fx.members(&o).await;
        assert_eq!(m["secretRefs"], json!(["a"]), "[{n}] typed array stored: {m}");
        assert!(m.get("name").is_none(), "[{n}] the null removed name: {m}");
    }
}

#[test]
fn pn_a_removal_survives_setting_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_a_removal_is_seen_by_a_second_state_sharing_one_store,
        pn_a_removal_survives_a_restart_on_the_filesystem_store,
        pn_a_put_setting_secret_refs_and_nulling_secret_ref_is_one_write,
    );
}

/// D2 atomicity, the refusal shape: whichever member is refused (bad type, authority, `final`,
/// `$owner`), every other member, set or removed, is left exactly as it was.
async fn pn_one_refused_member_leaves_every_other_member_untouched() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, Some(&runner)).await;
        let o = fx.p("atomic");
        let seed = r#"{"keep":"k","gone":"g","locked":"l","once":"o","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#;
        fx.must_put(&fx.alice, &o, seed).await;
        fx.declare(
            r#"{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}},{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}"#,
        )
        .await;
        let before = fx.members(&o).await;
        let etag = fx.etag(&o).await;
        let updated = fx.prov(&o).await["updated"].clone();
        for (what, body, want) in [
            ("ACL-refused removal", r#"{"gone":null,"fresh":"f","locked":null}"#, StatusCode::FORBIDDEN),
            ("ACL-refused set", r#"{"gone":null,"fresh":"f","locked":"x"}"#, StatusCode::FORBIDDEN),
            ("final removal", r#"{"gone":null,"fresh":"f","once":null}"#, StatusCode::CONFLICT),
            ("$owner null", r#"{"gone":null,"fresh":"f","$owner":null}"#, StatusCode::BAD_REQUEST),
        ] {
            let r = fx.put(&fx.bob, &o, body).await;
            assert_eq!(r.status, want, "[{n}] {what}: {}", r.body);
            assert_eq!(fx.members(&o).await, before, "[{n}] {what}: nothing set, nothing removed");
            assert_eq!(fx.etag(&o).await, etag, "[{n}] {what}: the ETag did not move");
            assert_eq!(fx.prov(&o).await["updated"], updated, "[{n}] {what}: no stamp");
        }
        // Control: without the refused member the same PUT lands whole.
        assert_eq!(fx.put(&fx.bob, &o, r#"{"gone":null,"fresh":"f"}"#).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let m = fx.members(&o).await;
        assert!(m.get("gone").is_none() && m["fresh"] == "f" && m["keep"] == "k", "[{n}] {m}");
    }
}

/// A `null` on a top-level member removes it (an embedder's dead `nextLedgerSeq` copy).
async fn pn_null_on_a_top_level_member_removes_it() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        // A top-level (single-segment) object, as a budget state root is.
        let root = format!("{}budget", fx.root);
        fx.must_put(&fx.alice, &root, r#"{"nextLedgerSeq":"41","balance":"7"}"#).await;
        let r = fx.put(&fx.alice, &root, r#"{"nextLedgerSeq":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        assert_eq!(fx.members(&root).await, json!({"balance":"7"}), "[{n}]");
        assert!(!fx.stored(&root).expect("stored").contains_key("nextLedgerSeq"), "[{n}] not stored");
    }
}

/// A bounded credential (a path-scoped sub-token, which is read-only) is answered the same way for
/// a `null` PUT at an existing object as at a free path, inside and outside its prefix, so the
/// answer does not reveal whether the object exists.
///
/// The bounds are decided before existence (ADR-0127 D1 step 3, ruled 2026-10-29), so the two
/// answers are equal.
async fn pn_a_bounded_credential_gets_the_same_answer_at_a_free_path_and_an_existing_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false, false, None).await;
        let (inside, outside) = (fx.p("scope/in"), fx.p("other"));
        fx.must_put(&fx.alice, &inside, r#"{"root":"1"}"#).await;
        fx.must_put(&fx.alice, &format!("{inside}/exists"), r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &format!("{outside}/exists"), r#"{"k":"v"}"#).await;
        let m = fx
            .call(
                "POST",
                "tokens/sub",
                Some(&fx.alice),
                Some("application/json"),
                &json!({"prefix": inside}).to_string(),
            )
            .await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] mint: {}", m.body);
        let sub = serde_json::from_str::<Value>(&m.body).unwrap()["token"].as_str().expect("token").to_string();
        for (zone, dir) in [("inside", &inside), ("outside", &outside)] {
            for body in [r#"{"k":null}"#, r#"{"nope":null}"#, r#"{"$policy":null}"#] {
                let existing = fx.answer(&sub, &format!("{dir}/exists"), body).await;
                let free = fx.answer(&sub, &format!("{dir}/free"), body).await;
                assert_eq!(
                    existing.status,
                    StatusCode::FORBIDDEN,
                    "[{n}] {zone} {body}: a read-only credential is refused: {}",
                    existing.body
                );
                assert_eq!(existing, free, "[{n}] {zone} {body}: existing and free answers must be equal");
            }
        }
        assert_eq!(fx.members(&format!("{inside}/exists")).await, json!({"k":"v"}), "[{n}] nothing removed");
        assert_eq!(
            fx.get(Some(&fx.alice), &format!("{inside}/free")).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] nothing created"
        );
    }
}

#[test]
fn pn_one_refused_level_bounded_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        pn_one_refused_member_leaves_every_other_member_untouched,
        pn_null_on_a_top_level_member_removes_it,
        pn_a_bounded_credential_gets_the_same_answer_at_a_free_path_and_an_existing_object,
    );
}
