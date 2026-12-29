//! A `$policy` written on an object somebody else owns names `read`, `write` and `delete` (ADR-0031).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::executors::Executor;
use crate::store::{Attrs, Store};
use crate::tests::anchor_create_race_tests::{self as race, Ev, Out, CFG};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, create, token};
use crate::tests::replay_floor_tests::{Fx, Resp};
use crate::wasm_exec::WasmtimeExecutor;

/// The other person. The name is long enough that a detail cannot hold it by chance.
const BOB: &str = "bobq7xowner";

fn fx_on(store: Arc<dyn Store>, inherit: bool) -> Fx {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_policy_inheritance(inherit);
    exec.set_events_enabled(true);
    let bus = exec.event_bus();
    let exec: Arc<dyn Executor> = Arc::new(exec);
    let mut fx = Fx::over(store, exec, bus, inherit);
    fx.bob = token(BOB);
    fx
}

/// A marked folder that Bob may create in.
fn folder_rule() -> Value {
    let both = json!(["owner", format!("sub:{BOB}")]);
    json!({ "$policy": { "inherit": true, "read": both, "write": both, "delete": ["owner"] } })
}

fn only_alice() -> Value {
    json!(["sub:alice"])
}

/// Every incomplete rule, with the lists its refusal names.
fn incomplete() -> [(&'static str, Value, &'static [&'static str]); 3] {
    [
        ("without write", json!({ "read": only_alice(), "delete": only_alice() }), &["write"]),
        ("without delete", json!({ "read": only_alice(), "write": only_alice() }), &["delete"]),
        ("read alone", json!({ "read": only_alice() }), &["write", "delete"]),
    ]
}

fn complete() -> Value {
    json!({ "read": only_alice(), "write": only_alice(), "delete": only_alice() })
}

fn policy_body(rule: &Value) -> String {
    json!({ "$policy": rule }).to_string()
}

fn body_of(r: &Resp) -> Value {
    serde_json::from_slice(&r.body).unwrap_or(Value::Null)
}

/// `None` when `r` is the refusal of a rule that left out `lists`, and only those, on an object of `owner`'s.
fn not_the_refusal(r: &Resp, lists: &[&str], owner: &str) -> Option<String> {
    let v = body_of(r);
    let detail = v["detail"].as_str().unwrap_or_default();
    let ok = r.status == StatusCode::BAD_REQUEST
        && v["restact_code"] == "invalid-input"
        && ["read", "write", "delete"].iter().all(|l| detail.contains(&format!("'{l}'")) == lists.contains(l))
        && detail.contains("owner")
        && !detail.contains(owner);
    (!ok).then(|| {
        format!("wanted 400 invalid-input naming only {lists:?} and not the owner, got {} {}", r.status, r.text())
    })
}

fn written(r: &Resp) -> bool {
    matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT)
}

/// The stored `$policy` record, parsed.
fn rule_of(attrs: &Attrs) -> Value {
    attrs.get("$policy").and_then(Value::as_str).and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)
}

async fn put_with(fx: &Fx, who: &str, path: &str, cond: (header::HeaderName, &str), body: &str) -> StatusCode {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/act/{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(cond.0, cond.1)
        .body(Body::from(body.to_string()))
        .unwrap();
    crate::grants::test_router(&fx.st).oneshot(req).await.expect("response").status()
}

async fn etag(fx: &Fx, path: &str) -> String {
    let r = fx.get(&fx.alice, &format!("/act/{path}")).await;
    r.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}

fn events(fx: &Fx, path: &str) -> usize {
    fx.st.event_bus.subscribe(path, 0).0.len()
}

fn none_failed(failed: Vec<String>) {
    assert!(failed.is_empty(), "{} case(s) failed:\n{}", failed.len(), failed.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_incomplete_rule_on_anothers_object_is_400_and_stores_nothing() {
    let mut failed = Vec::new();
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        for (i, (case, rule, lists)) in incomplete().into_iter().enumerate() {
            for (j, old_rule) in [false, true].into_iter().enumerate() {
                let at = format!("[{}] {case}, old rule {old_rule}", b.name);
                let item = format!("{folder}/i{i}{j}");
                fx.must_put(&fx.bob, &item, r#"{"k":"v"}"#).await;
                if old_rule {
                    // The writer may write the properties too, so the request is refused for its rule alone.
                    let old = json!({ "read": ["public"], "write": ["owner", "sub:alice"], "delete": ["owner"] });
                    fx.must_put(&fx.alice, &item, &policy_body(&old)).await;
                }
                let (before, tag, sent) = (fx.stored(&item), etag(&fx, &item).await, events(&fx, &item));
                assert!(!tag.is_empty() && sent > 0, "{at}: control: the object has a tag and has sent events");
                let r = fx.put(&fx.alice, &item, &json!({ "note": "n", "$policy": rule }).to_string()).await;
                if let Some(f) = not_the_refusal(&r, lists, BOB) {
                    failed.push(format!("{at}: {f}"));
                }
                if fx.stored(&item) != before {
                    failed.push(format!("{at}: the stored object changed"));
                } else if etag(&fx, &item).await != tag {
                    failed.push(format!("{at}: the ETag changed"));
                }
                if events(&fx, &item) != sent {
                    failed.push(format!("{at}: an event was sent"));
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_naming_all_three_lists_is_stored_and_owner_admits_the_owner() {
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let item = format!("{folder}/i");
        fx.must_put(&fx.bob, &item, r#"{"k":"v"}"#).await;
        let rule = json!({ "read": only_alice(), "write": ["owner"], "delete": only_alice() });
        let r = fx.put(&fx.alice, &item, &policy_body(&rule)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", b.name, r.text());
        assert_eq!(rule_of(&fx.stored(&item))["write"], json!(["owner"]), "[{}]", b.name);
        let r = fx.put(&fx.bob, &item, r#"{"k":"bob"}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] owner admits the object's owner: {}", b.name, r.text());
        let r = fx.put(&fx.carol(), &item, r#"{"k":"carol"}"#).await;
        assert!(!written(&r), "[{}] control: a stranger may not write: {}", b.name, r.status);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_of_anonymous_or_of_no_recorded_owner_counts_as_somebody_elses() {
    let mut failed = Vec::new();
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        for (owner, name) in [(Some("anonymous"), "anon"), (None, "unowned")] {
            for (i, (case, rule, lists)) in incomplete().into_iter().enumerate() {
                let at = format!("[{}] {name}, {case}", b.name);
                let item = format!("{folder}/{name}{i}");
                let mut attrs = Attrs::from([("k".to_string(), json!("v"))]);
                if let Some(o) = owner {
                    attrs.insert("$owner".to_string(), json!(o));
                }
                fx.st.store.put_attrs(&item, &attrs).expect("plant");
                let r = fx.put(&fx.alice, &item, &policy_body(&rule)).await;
                // No subject of its owner's to keep out of the detail.
                if let Some(f) = not_the_refusal(&r, lists, BOB) {
                    failed.push(format!("{at}: {f}"));
                }
                if fx.stored(&item) != attrs {
                    failed.push(format!("{at}: the stored object changed"));
                }
                let r = fx.put(&fx.alice, &item, &policy_body(&complete())).await;
                if r.status != StatusCode::NO_CONTENT {
                    failed.push(format!("{at}: the complete rule: {} {}", r.status, r.text()));
                }
                if fx.stored(&item).get("$owner") != owner.map(|o| json!(o)).as_ref() {
                    failed.push(format!("{at}: the accepted rule changed the recorded owner"));
                }
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_does_not_stand_in_for_the_lists() {
    let mut failed = Vec::new();
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let (bobs, own) = (format!("{folder}/bobs"), format!("{folder}/own"));
        fx.must_put(&fx.bob, &bobs, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &own, r#"{"k":"v"}"#).await;
        let marked = json!({ "inherit": true, "read": only_alice() });
        let before = fx.stored(&bobs);
        let r = fx.put(&fx.alice, &bobs, &policy_body(&marked)).await;
        if let Some(f) = not_the_refusal(&r, &["write", "delete"], BOB) {
            failed.push(format!("[{}] another's object: {f}", b.name));
        }
        if fx.stored(&bobs) != before {
            failed.push(format!("[{}] another's object: the stored object changed", b.name));
        }
        let r = fx.put(&fx.alice, &own, &policy_body(&marked)).await;
        if r.status != StatusCode::NO_CONTENT {
            failed.push(format!("[{}] the writer's own object: {} {}", b.name, r.status, r.text()));
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_inside_a_folder_follows_the_same_rule() {
    let mut failed = Vec::new();
    for b in backends() {
        let at = format!("[{}]", b.name);
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let sub = format!("{folder}/sub");
        fx.must_put(&fx.bob, &sub, r#"{"k":"v"}"#).await;
        let all = json!(["owner", "sub:alice", format!("sub:{BOB}")]);
        let marked = json!({ "inherit": true, "read": all, "write": all, "delete": ["owner"] });
        let short = json!({ "inherit": true, "read": all });

        // Bob's folder inside Alice's: Alice manages its rule, before and after it is marked.
        for state in ["unmarked", "marked"] {
            let r = fx.put(&fx.alice, &sub, &policy_body(&short)).await;
            if let Some(f) = not_the_refusal(&r, &["write", "delete"], BOB) {
                failed.push(format!("{at} {state} folder of another's: {f}"));
            }
            let r = fx.put(&fx.alice, &sub, &policy_body(&marked)).await;
            if r.status != StatusCode::NO_CONTENT {
                failed.push(format!("{at} {state} folder, the complete rule: {} {}", r.status, r.text()));
            }
        }

        // Alice's object inside Bob's marked folder: Bob manages its rule.
        let item = format!("{sub}/i");
        fx.must_put(&fx.alice, &item, r#"{"k":"v"}"#).await;
        let before = fx.stored(&item);
        let r = fx.put(&fx.bob, &item, &policy_body(&json!({ "read": ["public"] }))).await;
        if let Some(f) = not_the_refusal(&r, &["write", "delete"], "alice") {
            failed.push(format!("{at} inside another's folder: {f}"));
        }
        if fx.stored(&item) != before {
            failed.push(format!("{at} inside another's folder: the stored object changed"));
        }
        let rule = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
        let r = fx.put(&fx.bob, &item, &policy_body(&rule)).await;
        if r.status != StatusCode::NO_CONTENT {
            failed.push(format!("{at} inside another's folder, the complete rule: {} {}", r.status, r.text()));
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_alone_still_does_for_the_writers_own_object() {
    let read_alone = json!({ "read": ["sub:alice"] });
    for b in backends() {
        let n = b.name;
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;

        let own = format!("{folder}/own");
        fx.must_put(&fx.alice, &own, r#"{"k":"v"}"#).await;
        let born = format!("{folder}/born");
        let outside = fx.p("outside");
        for (case, path) in [("existing", &own), ("creating", &born), ("outside every folder", &outside)] {
            let r = fx.put(&fx.alice, path, &policy_body(&read_alone)).await;
            assert!(written(&r), "[{n}] {case}: {} {}", r.status, r.text());
        }
        assert_eq!(fx.stored(&born).get("$owner"), Some(&json!("alice")), "[{n}] the creator owns it");

        let off = fx_on(b.store.clone(), false);
        let _scratch = b.scratch(&off.root);
        let folder = off.p("folder");
        // A host with folder rules off refuses the mark on a write, so it is stored through the one with them on.
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let bobs = format!("{folder}/bobs");
        off.must_put(&off.bob, &bobs, r#"{"k":"v"}"#).await;
        let r = off.put(&off.bob, &bobs, &policy_body(&json!({ "read": ["public"] }))).await;
        assert!(written(&r), "[{n}] rules off, its owner: {} {}", r.status, r.text());
        let born = format!("{folder}/born");
        let r = off.put(&off.alice, &born, &policy_body(&read_alone)).await;
        assert!(written(&r), "[{n}] rules off, creating: {} {}", r.status, r.text());
        let short = off.put(&off.alice, &bobs, &policy_body(&read_alone)).await;
        let full = off.put(&off.alice, &bobs, &policy_body(&complete())).await;
        assert!(!written(&short), "[{n}] rules off, not its owner: {}", short.status);
        assert_eq!((short.status, short.text()), (full.status, full.text()), "[{n}] rules off, not its owner");
    }
}

/// A delegate is judged as the principal it acts for, not as itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegate_follows_the_rule_of_whom_it_acts_for() {
    let mut failed = Vec::new();
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let (bobs, own) = (format!("{folder}/bobs"), format!("{folder}/own"));
        fx.must_put(&fx.bob, &bobs, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &own, r#"{"k":"v"}"#).await;
        // Bob acts for Alice, so the object that is his own is somebody else's here.
        let grant = create(&fx.st, &fx.alice, BOB, json!({ "read_only": false })).await;
        let answer = ok(xchg(&fx.st, grant["id"].as_str().expect("grant id"), &fx.bob, ACCESS_TYPE).await);
        let delegate = answer.json["access_token"].as_str().expect("access_token").to_string();

        let before = fx.stored(&bobs);
        for (case, rule, lists) in incomplete() {
            let r = fx.put(&delegate, &bobs, &policy_body(&rule)).await;
            if let Some(f) = not_the_refusal(&r, lists, BOB) {
                failed.push(format!("[{}] another's object, {case}: {f}", b.name));
            }
        }
        if fx.stored(&bobs) != before {
            failed.push(format!("[{}] another's object: the stored object changed", b.name));
        }
        let short = policy_body(&json!({ "read": only_alice() }));
        for (case, path, body) in
            [("another's object, the complete rule", &bobs, policy_body(&complete())), ("her own object", &own, short)]
        {
            let r = fx.put(&delegate, path, &body).await;
            if r.status != StatusCode::NO_CONTENT {
                failed.push(format!("[{}] {case}: {} {}", b.name, r.status, r.text()));
            }
        }
    }
    none_failed(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_may_not_set_the_rule_gets_the_same_answer_whatever_lists_it_has() {
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let item = format!("{folder}/i");
        fx.must_put(&fx.bob, &item, r#"{"k":"v"}"#).await;
        let before = fx.stored(&item);
        let carol = fx.carol();
        let absent = format!("{folder}/absent");
        let cases = [
            ("the object's owner", &fx.bob, &item, Some(StatusCode::FORBIDDEN)),
            ("a stranger", &carol, &item, Some(StatusCode::NOT_FOUND)),
            ("a stranger, creating", &carol, &absent, None),
            ("a writer of the folder, creating", &fx.bob, &absent, None),
        ];
        for (case, who, path, want) in cases {
            let at = format!("[{}] {case}", b.name);
            let full = fx.put(who, path, &policy_body(&complete())).await;
            assert!(!written(&full), "{at}: {}", full.status);
            if let Some(w) = want {
                assert_eq!(full.status, w, "{at}: {}", full.text());
            }
            for (rule_case, rule, _) in incomplete() {
                let short = fx.put(who, path, &policy_body(&rule)).await;
                assert_eq!((short.status, short.text()), (full.status, full.text()), "{at}, {rule_case}");
            }
        }
        assert_eq!(fx.stored(&item), before, "[{}] nothing stored", b.name);
        assert!(fx.stored(&absent).is_empty(), "[{}] nothing created", b.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_precondition_is_answered_before_the_missing_list() {
    let mut failed = Vec::new();
    for b in backends() {
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let item = format!("{folder}/i");
        fx.must_put(&fx.bob, &item, r#"{"k":"v"}"#).await;
        let body = policy_body(&json!({ "read": only_alice() }));
        let before = fx.stored(&item);
        let tag = etag(&fx, &item).await;
        for (case, cond, want) in [
            ("an old If-Match", (header::IF_MATCH, "\"stale\""), StatusCode::PRECONDITION_FAILED),
            ("If-None-Match: *", (header::IF_NONE_MATCH, "*"), StatusCode::PRECONDITION_FAILED),
            ("control: the current If-Match", (header::IF_MATCH, tag.as_str()), StatusCode::BAD_REQUEST),
        ] {
            let got = put_with(&fx, &fx.alice, &item, cond, &body).await;
            if got != want {
                failed.push(format!("[{}] {case}: wanted {want}, got {got}", b.name));
            }
        }
        if fx.stored(&item) != before {
            failed.push(format!("[{}] the stored object changed", b.name));
        }
    }
    none_failed(failed);
}

#[test]
fn a_creation_race_never_leaves_the_folder_owners_short_rule_on_anothers_object() {
    let tag = race::tag();
    let mut failed = Vec::new();
    for node in race::nodes(&tag) {
        for alice_first in [false, true] {
            let fx = race::Fx::new(&node, CFG, &tag);
            let at = format!("[{}] alice first {alice_first}", node.name);
            let (folder, item) = (fx.p("o"), fx.p("o/x"));
            let bob = format!("bo{}", fx.root);
            let both = json!(["owner", format!("sub:{bob}")]);
            let rule = json!({ "inherit": true, "read": both, "write": both, "delete": ["owner"] });
            fx.must_put(&folder, &policy_body(&rule));
            let short = policy_body(&json!({ "read": [format!("sub:{}", fx.owner())] }));

            let path = item.clone();
            let alice_write =
                move |f: &race::Fx| f.answer(f.http("PUT", &path, Some(&f.alice), "application/json", &short));
            let path = item.clone();
            let bob_write =
                move |f: &race::Fx| f.answer(f.http("PUT", &path, Some(&f.bob), "application/json", r#"{"k":"b"}"#));

            // The first writer is parked at its store write, then the second starts.
            let park = fx.fault.park_next_put_attrs(&item);
            fx.chan.drain();
            let first = if alice_first {
                race::spawn("first", &fx, alice_write.clone())
            } else {
                race::spawn("first", &fx, bob_write.clone())
            };
            assert!(park.wait_reached(std::time::Duration::from_secs(30)), "{at}: no store write");
            fx.chan.drain();
            let second = if alice_first {
                race::spawn("second", &fx, bob_write)
            } else {
                race::spawn("second", &fx, alice_write)
            };
            fx.chan.until("the second write's request for the object, or its end", |e| match e {
                Ev::Asked(k) => k.contains(&item),
                Ev::Done(who) => *who == "second",
            });
            park.release();
            let (first, second) = (first.join().expect("first"), second.join().expect("second"));
            let (alice, bobs) = if alice_first { (first, second) } else { (second, first) };

            let attrs = fx.st.store.get_attrs(&item).expect("store read");
            let owner = attrs.get("$owner").and_then(Value::as_str).unwrap_or_default();
            let ok = if alice_first {
                alice == Out::Stored && bobs != Out::Stored && owner == fx.owner() && attrs.contains_key("$policy")
            } else {
                let refused = matches!(&alice, Out::Refused { code, detail }
                    if code == "invalid-input" && !detail.contains(&bob));
                refused && bobs == Out::Stored && owner == bob && !attrs.contains_key("$policy")
            };
            if !ok {
                failed.push(format!(
                    "{at}: alice {alice:?}, bob {bobs:?}, owner is bob {}, has a rule {}",
                    owner == bob,
                    attrs.contains_key("$policy")
                ));
            }
        }
    }
    race::report(failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_rule_and_a_change_of_owner_are_not_judged() {
    for b in backends() {
        let n = b.name;
        let fx = fx_on(b.store.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;

        let item = format!("{folder}/i");
        fx.must_put(&fx.bob, &item, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &item, &policy_body(&complete())).await;
        let r = fx.put(&fx.alice, &item, r#"{"$policy":null}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text());
        assert!(!fx.stored(&item).contains_key("$policy"), "[{n}] the rule is gone");

        let own = format!("{folder}/own");
        fx.must_put(&fx.alice, &own, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &own, &policy_body(&json!({ "read": ["public"] }))).await;
        let before = fx.stored(&own).get("$policy").cloned();
        fx.reown("alice", BOB, &own).await;
        assert_eq!(fx.stored(&own).get("$owner"), Some(&json!(BOB)), "[{n}] control: the owner changed");
        assert_eq!(fx.stored(&own).get("$policy"), before.as_ref(), "[{n}] the stored rule is left alone");
        let r = fx.put(&fx.bob, &own, r#"{"k":"bob"}"#).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] a member write under it: {}", r.text());
        assert_eq!(fx.stored(&own).get("$policy"), before.as_ref(), "[{n}]");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_fault_on_the_folder_is_503_and_never_400() {
    for b in backends() {
        let n = b.name;
        let fault = FaultStore::new(b.store.clone());
        let fx = fx_on(fault.clone(), true);
        let _scratch = b.scratch(&fx.root);
        let folder = fx.p("folder");
        fx.must_put(&fx.alice, &folder, &folder_rule().to_string()).await;
        let body = policy_body(&json!({ "read": only_alice() }));
        let mut fired = 0;
        for nth in 1..=12 {
            let item = format!("{folder}/i{nth}");
            fx.must_put(&fx.bob, &item, r#"{"k":"v"}"#).await;
            let before = fx.stored(&item);
            let injected = fault.injected();
            fault.fail_get_attrs_nth(&folder, nth);
            let r = fx.put(&fx.alice, &item, &body).await;
            fault.heal();
            if fault.injected() > injected {
                fired += 1;
                assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] read {nth} of the folder: {}", r.text());
                assert_eq!(fx.stored(&item), before, "[{n}] read {nth}: nothing stored");
            }
        }
        assert!(fired > 0, "[{n}] the fault on the folder was never met");
    }
}
