//! The parsed size of one verb's declarations is capped when they are written (restactd#2360).

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::store::Store;
use crate::strict_json::{parsed_size, MAX_DECLARATION_PARSED_BYTES};
use crate::tests::grants_tests::{backends, state_on, token, uniq};
use crate::tests::object_parsed_cap_tests::{rq, tag};
use crate::wasm_exec::Limits;

/// Elements in one list default, well under the per-default byte bound.
const LIST: usize = 30_000;

fn decl(i: usize, default: Value) -> Value {
    json!({ "name": format!("p{i}"), "default": default, "acl": { "read": ["public"], "write": ["public"] } })
}

/// Declarations whose list defaults hold `elements` numbers in all.
fn list_decls(elements: usize) -> Vec<Value> {
    (0..elements.div_ceil(LIST)).map(|i| decl(i, json!(vec![0u8; LIST.min(elements - i * LIST)]))).collect()
}

/// Declarations with no defaults and long ACL lists.
fn acl_decls(count: usize) -> Vec<Value> {
    let subjects: Vec<String> = (0..64).map(|i| format!("sub:{i:0>60}")).collect();
    (0..count).map(|i| json!({ "name": format!("p{i}"), "acl": { "read": subjects, "write": subjects } })).collect()
}

fn body(decls: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({ "dataProperties": decls })).expect("body")
}

/// Write a verb owned by `owner` straight into `store`, holding `decls` whatever their size.
fn store_verb(store: &dyn Store, route: &str, owner: &str, decls: &[Value]) {
    let wasm = crate::tests::link_at_deploy_tests::verb_component("");
    let sha = crate::store::sha256_hex(&wasm);
    store.put_blob(&sha, &wasm).expect("blob");
    let lim = Limits::default();
    let rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
        "route": route, "kind": "action", "sha256": sha, "fuel": lim.fuel,
        "memory_bytes": lim.memory_bytes, "wall_clock_ms": lim.wall_clock_ms,
        "owner": owner, "data_properties": decls,
    }))
    .expect("record");
    store.put_deployment(&rec).expect("deployment");
}

struct Verb {
    st: Arc<crate::app_state::AppState>,
    token: String,
    object: String,
}

impl Verb {
    /// A state over a store that already holds one verb with `decls`.
    fn new(store: Arc<dyn Store>, decls: &[Value]) -> Verb {
        let owner = uniq("alice");
        let object = tag();
        store_verb(&*store, &format!("{object}/{{id}}:v"), &owner, decls);
        Verb { st: state_on(store), token: token(&owner), object }
    }

    fn props_uri(&self) -> String {
        format!("/act/{}/%7Bid%7D:v/props", self.object)
    }

    async fn declared(&self) -> String {
        let r = rq(&self.st, "GET", &self.props_uri(), &self.token, vec![]).await;
        assert_eq!(r.status, StatusCode::OK, "GET props: {:.300}", r.text_full);
        r.text_full
    }
}

async fn refused(v: &Verb, decls: &[Value], what: &str) {
    let r = rq(&v.st, "PUT", &v.props_uri(), &v.token, body(decls)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: {:.300}", r.text);
    assert!(r.text.contains("invalid-input"), "{what}: {:.300}", r.text);
    assert!(
        r.text.contains("2097152") || r.text.contains("2 MiB"),
        "{what}: the detail names the limit: {:.300}",
        r.text
    );
    assert!(r.text_full.len() < 400, "{what}: the detail repeats content");
    assert!(v.declared().await.contains("\"kept\""), "{what}: the old declarations are gone");
}

async fn declaration_cap_over_it_is_400_and_keeps_the_old_declarations() {
    for b in backends() {
        let n = b.name;
        let v = Verb::new(b.store.clone(), &[json!({ "name": "kept" })]);
        // Control: large declarations under the cap are accepted.
        let r = rq(&v.st, "PUT", &v.props_uri(), &v.token, body(&[decl(0, json!(vec![0u8; LIST]))])).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] under the cap: {:.300}", r.text);
        let r = rq(&v.st, "PUT", &v.props_uri(), &v.token, body(&[json!({ "name": "kept" })])).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {:.300}", r.text);

        refused(&v, &list_decls(4 * LIST), &format!("[{n}] defaults together")).await;
        refused(&v, &acl_decls(200), &format!("[{n}] ACL lists alone")).await;
    }
}

async fn declaration_cap_control_a_stored_record_over_it_loads_and_serves() {
    for b in backends() {
        let n = b.name;
        let v = Verb::new(b.store.clone(), &list_decls(4 * LIST));
        assert!(v.declared().await.contains("\"p3\""), "[{n}] the stored declarations are indexed");
        let uri = format!("/act/{}/one", v.object);
        let r = rq(&v.st, "PUT", &uri, &v.token, br#"{"x":"1"}"#.to_vec()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {:.300}", r.text);
        let r = rq(&v.st, "GET", &uri, &v.token, vec![]).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {:.300}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn declaration_cap_writes() {
    crate::tests::test_support::run_async_cases![
        declaration_cap_over_it_is_400_and_keeps_the_old_declarations,
        declaration_cap_control_a_stored_record_over_it_loads_and_serves,
    ];
}

#[test]
fn declaration_cap_limit_is_the_stated_one() {
    assert_eq!(MAX_DECLARATION_PARSED_BYTES, 2 << 20);
}

#[tokio::test(flavor = "multi_thread")]
async fn declaration_cap_admits_at_the_limit_and_refuses_just_over() {
    const SLACK: usize = 64 * 1024;
    let size = |elements| parsed_size(&Value::Array(list_decls(elements)));
    let most_within = |limit: usize| {
        let (mut lo, mut hi) = (0usize, 16 * LIST);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if size(mid) <= limit {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    };
    let v = Verb::new(backends().remove(0).store, &[json!({ "name": "kept" })]);
    let fits = list_decls(most_within(MAX_DECLARATION_PARSED_BYTES - SLACK));
    let r = rq(&v.st, "PUT", &v.props_uri(), &v.token, body(&fits)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "just under: {:.300}", r.text);
    let over = list_decls(most_within(MAX_DECLARATION_PARSED_BYTES + SLACK) + 1);
    let r = rq(&v.st, "PUT", &v.props_uri(), &v.token, body(&over)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "just over: {:.300}", r.text);
}
