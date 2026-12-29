//! The lists of an object `$policy`: what a write refuses, what the two read-backs show, and how a stored
//! record without `read` is enforced.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::executors::Executor;
use crate::store::{Attrs, Store};
use crate::tests::grants_tests::backends;
use crate::tests::live_floor_tests::Live;
use crate::tests::replay_floor_tests::{Fx, Resp};
use crate::wasm_exec::WasmtimeExecutor;

const LISTS: [&str; 3] = ["read", "write", "delete"];

/// A rule whose `list` is `entries`; `read` is public while another list is under test.
fn rule_with(list: &str, entries: Value) -> Value {
    let mut rule = json!({ "read": ["public"] });
    rule[list] = entries;
    rule
}

fn subjects(n: usize) -> Value {
    (0..n).map(|i| format!("sub:u{i}")).collect::<Vec<_>>().into()
}

fn entry_of(bytes: usize) -> String {
    format!("sub:{}", "a".repeat(bytes - "sub:".len()))
}

/// Every `$policy` a write refuses, with the list or member the detail names (empty: not asserted).
pub(crate) fn faults() -> Vec<(String, Value, &'static str)> {
    let mut out: Vec<(String, Value, &'static str)> = vec![
        ("an empty object".into(), json!({}), "read"),
        ("write alone".into(), json!({ "write": ["owner"] }), "read"),
        ("delete alone".into(), json!({ "delete": ["owner"] }), "read"),
        ("inherit alone".into(), json!({ "inherit": true }), "read"),
        ("an unknown matcher".into(), json!({ "read": ["nobody-such"] }), ""),
        ("an unknown member".into(), json!({ "read": ["public"], "deny": [] }), "deny"),
    ];
    for list in LISTS {
        let entries = [
            ("an empty list", json!([])),
            ("an empty entry", json!(["owner", ""])),
            ("a blank entry", json!(["owner", "  "])),
            ("sub: with no name", json!(["owner", "sub:"])),
            ("sub: with a blank name", json!(["owner", "sub:  "])),
            ("role: with no name", json!(["owner", "role:"])),
            ("group: with no name", json!(["owner", "group:"])),
            ("scope: with no name", json!(["owner", "scope:"])),
            ("claim: with no name", json!(["owner", "claim:=v"])),
            ("65 entries", subjects(65)),
            ("an entry of 513 bytes", json!([entry_of(513)])),
        ];
        for (case, value) in entries {
            out.push((format!("{list}: {case}"), rule_with(list, value), list));
        }
    }
    out
}

/// One executor over `store`; `process` selects the process-isolation backend's parent.
fn fx_on(store: Arc<dyn Store>, process: bool, inherit: bool) -> Fx {
    let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    inner.set_policy_inheritance(inherit);
    let bus = inner.event_bus();
    let exec: Arc<dyn Executor> = if process {
        let mut pe = crate::process_exec::ProcessExecutor::new(inner, None).expect("process executor");
        pe.set_confinement(None);
        Arc::new(pe)
    } else {
        Arc::new(inner)
    };
    Fx::over(store, exec, bus, inherit)
}

fn body_of(r: &Resp) -> Value {
    serde_json::from_slice(&r.body).unwrap_or(Value::Null)
}

fn none_failed(failed: Vec<String>) {
    assert!(failed.is_empty(), "{} case(s) failed:\n{}", failed.len(), failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_with_a_faulty_policy_is_400_and_stores_nothing_of_the_request() {
    let mut failed = Vec::new();
    for b in backends() {
        for process in [false, true] {
            let fx = fx_on(b.store.clone(), process, false);
            let _scratch = b.scratch(&fx.root);
            let existing = fx.p("kept");
            fx.must_put(&fx.alice, &existing, r#"{"k":"v","$policy":{"read":["public"]}}"#).await;
            let before = fx.stored(&existing);
            for (i, (case, rule, member)) in faults().into_iter().enumerate() {
                let at = format!("[{} process={process}] {case}", b.name);
                let fresh = fx.p(&format!("new{i}"));
                let writes = [
                    ("creating", &fresh, json!({ "note": "n", "$policy": rule })),
                    ("replacing", &existing, json!({ "k": "changed", "note": "n", "$policy": rule })),
                ];
                for (how, path, body) in writes {
                    let r = fx.put(&fx.alice, path, &body.to_string()).await;
                    let answer = body_of(&r);
                    if r.status != StatusCode::BAD_REQUEST
                        || answer["restact_code"] != "invalid-input"
                        || !answer["detail"].as_str().unwrap_or_default().contains(member)
                    {
                        failed.push(format!("{at}, {how}: {} {}", r.status, r.text()));
                    }
                }
                if !fx.stored(&fresh).is_empty() {
                    failed.push(format!("{at}: the new object was created"));
                }
                if fx.stored(&existing) != before {
                    failed.push(format!("{at}: the existing object changed"));
                    fx.st.store.put_attrs(&existing, &before).expect("restore");
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_at_the_limits_is_stored_as_sent() {
    let mut failed = Vec::new();
    for b in backends() {
        for process in [false, true] {
            let fx = fx_on(b.store.clone(), process, false);
            let _scratch = b.scratch(&fx.root);
            let mut n = 0;
            for list in LISTS {
                for (case, entries) in [
                    ("64 entries", subjects(64)),
                    ("an entry of 512 bytes", json!([entry_of(512)])),
                    ("claim:k= with an empty value", json!(["claim:k="])),
                ] {
                    n += 1;
                    let path = fx.p(&format!("limit{n}"));
                    let body = json!({ "note": "n", "$policy": rule_with(list, entries.clone()) });
                    let r = fx.put(&fx.alice, &path, &body.to_string()).await;
                    let rec: Value = fx
                        .stored(&path)
                        .get("$policy")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or(Value::Null);
                    if r.status != StatusCode::CREATED || rec[list] != entries {
                        failed.push(format!(
                            "[{} process={process}] {list}: {case}: {} {}",
                            b.name,
                            r.status,
                            r.text()
                        ));
                    }
                }
            }
        }
    }
    none_failed(failed);
}

/// The effective view, the raw view, and the raw answer sent back as `$policy`.
async fn views_round_trip(fx: &Fx, path: &str, set: &Value, at: &str, failed: &mut Vec<String>) {
    let effective = format!("/act/{path}?meta=policy");
    let raw = format!("/act/{path}?meta=policy&raw=1");
    let eff = fx.get(&fx.alice, &effective).await;
    let shown = body_of(&eff);
    for list in LISTS {
        let want = set.get(list).cloned().unwrap_or_else(|| json!(["owner"]));
        if shown[list] != want {
            failed.push(format!("{at}: effective {list}: {} {}", eff.status, eff.text()));
        }
    }
    let got = fx.get(&fx.alice, &raw).await;
    if got.status != StatusCode::OK || body_of(&got) != *set {
        failed.push(format!("{at}: raw is not the members set: {} {}", got.status, got.text()));
    }
    // Sent back as it came, whatever it holds.
    let back = fx.put(&fx.alice, path, &json!({ "$policy": body_of(&got) }).to_string()).await;
    if back.status != StatusCode::NO_CONTENT {
        failed.push(format!("{at}: the raw answer sent back: {} {}", back.status, back.text()));
    }
    for (view, uri, before) in [("effective", &effective, &eff), ("raw", &raw, &got)] {
        let after = fx.get(&fx.alice, uri).await;
        if body_of(&after) != body_of(before) {
            failed.push(format!("{at}: {view} changed after sending back: {}", after.text()));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_raw_view_holds_the_members_set_and_can_be_sent_back() {
    let mut failed = Vec::new();
    for b in backends() {
        for process in [false, true] {
            let fx = fx_on(b.store.clone(), process, false);
            let _scratch = b.scratch(&fx.root);
            let rules = [
                json!({ "read": ["sub:alice"] }),
                json!({ "read": ["public"], "write": ["owner", "sub:bob"] }),
                json!({ "read": ["public"], "delete": ["sub:bob"] }),
            ];
            for (i, rule) in rules.iter().enumerate() {
                let at = format!("[{} process={process}] {rule}", b.name);
                let path = fx.p(&format!("view{i}"));
                fx.must_put(&fx.alice, &path, &json!({ "k": "v", "$policy": rule }).to_string()).await;
                views_round_trip(&fx, &path, rule, &at, &mut failed).await;
            }
            let bare = fx.p("bare");
            fx.must_put(&fx.alice, &bare, r#"{"k":"v"}"#).await;
            let raw = fx.get(&fx.alice, &format!("/act/{bare}?meta=policy&raw=1")).await;
            if raw.status != StatusCode::OK || body_of(&raw) != json!({}) {
                failed.push(format!("[{} process={process}] no $policy, raw: {} {}", b.name, raw.status, raw.text()));
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn below_a_folder_that_hands_its_policy_down_the_raw_view_is_empty() {
    let mut failed = Vec::new();
    for b in backends() {
        for process in [false, true] {
            let at = format!("[{} process={process}]", b.name);
            let fx = fx_on(b.store.clone(), process, true);
            let _scratch = b.scratch(&fx.root);
            let folder = fx.p("folder");
            let rule = json!({ "inherit": true, "read": ["public"] });
            fx.must_put(&fx.alice, &folder, &json!({ "$policy": rule }).to_string()).await;
            let child = format!("{folder}/child");
            fx.must_put(&fx.alice, &child, r#"{"k":"v"}"#).await;
            let eff = fx.get(&fx.alice, &format!("/act/{child}?meta=policy")).await;
            assert_eq!(body_of(&eff)["source"], json!(folder), "{at} control: the folder governs: {}", eff.text());
            let raw = fx.get(&fx.alice, &format!("/act/{child}?meta=policy&raw=1")).await;
            if raw.status != StatusCode::OK || body_of(&raw) != json!({}) {
                failed.push(format!("{at} child raw: {} {}", raw.status, raw.text()));
            }
            views_round_trip(&fx, &folder, &rule, &format!("{at} folder"), &mut failed).await;
        }
    }
    none_failed(failed);
}

async fn subscribe_status(fx: &Fx, who: &str, path: &str) -> StatusCode {
    let req = Request::builder()
        .method("GET")
        .uri(format!("/act/{path}"))
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .body(Body::empty())
        .unwrap();
    crate::grants::test_router(&fx.st).oneshot(req).await.expect("response").status()
}

/// A record no write accepts may still be stored; it admits the owner alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_record_without_read_admits_only_the_owner() {
    const CLOSED: [(&str, &str); 3] = [
        ("rec-omitted", r#"{"write":["owner"]}"#),
        ("rec-emptylist", r#"{"read":[],"write":["owner"],"delete":["owner"]}"#),
        ("rec-nothing", "{}"),
    ];
    const OPEN: (&str, &str) = ("rec-public", r#"{"read":["public"]}"#);
    let mut failed = Vec::new();
    for b in backends() {
        for process in [false, true] {
            let at = format!("[{} process={process}]", b.name);
            let fx = fx_on(b.store.clone(), process, false);
            let _scratch = b.scratch(&fx.root);
            for (name, record) in CLOSED.iter().chain([&OPEN]) {
                let attrs = Attrs::from([
                    ("$owner".to_string(), json!("alice")),
                    ("$policy".to_string(), json!(record)),
                    ("k".to_string(), json!("v")),
                ]);
                fx.st.store.put_attrs(&fx.p(name), &attrs).expect("plant");
            }
            for (name, _) in CLOSED.iter().chain([&OPEN]) {
                let path = fx.p(name);
                let want = if *name == OPEN.0 { StatusCode::OK } else { StatusCode::NOT_FOUND };
                let own = fx.get(&fx.alice, &format!("/act/{path}")).await;
                assert_eq!(own.status, StatusCode::OK, "{at} {name}: control: the owner reads: {}", own.text());
                let other = fx.get(&fx.bob, &format!("/act/{path}")).await;
                if other.status != want {
                    failed.push(format!("{at} {name}: another person's GET: {}", other.status));
                }

                let stream = Live::open_reading(&fx, &fx.alice, &format!("/act/{path}")).await;
                let marker = format!("{name}-event");
                fx.publish(&path, &marker);
                assert!(
                    stream.until(&marker, std::time::Duration::from_secs(5)).await,
                    "{at} {name}: control: the owner's stream delivers"
                );
                let status = subscribe_status(&fx, &fx.bob, &path).await;
                if status != want {
                    failed.push(format!("{at} {name}: another person's event stream: {status}"));
                }
            }
            let list = format!("/act?prefix={}/", fx.root);
            let own = fx.get(&fx.alice, &list).await;
            let other = fx.get(&fx.bob, &list).await;
            for (name, _) in CLOSED {
                assert!(own.text().contains(name), "{at} {name}: control: the owner's listing: {}", own.text());
                if other.text().contains(name) {
                    failed.push(format!("{at} {name}: in another person's listing"));
                }
            }
            assert!(other.text().contains(OPEN.0), "{at} control: the public object is listed: {}", other.text());
        }
    }
    none_failed(failed);
}
