//! `RESTACT_REGISTRATION_ALLOW` (ADR-0045): who may create a schedule or a subscription. What a registration
//! that already exists does under a narrower list is in `scripts/schedule-test.sh`, across a real restart.
//!
//! Run with `cargo test -p restactd --lib registration_allow`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::registrations::RegState;
use crate::store::{Attrs, MemStore, Store};
use crate::tests::anchored_definitions_tests::{raw, R};
use crate::tests::grants_tests::{token, token_with, SECRET};
use crate::tests::path_depth_tests::{report, spec};
use crate::wasm_exec::{NativeHandler, WasmtimeExecutor};

const SAID: &str = "registering schedules and subscriptions is limited to the accounts the operator allows \
                    (RESTACT_REGISTRATION_ALLOW)";
const KINDS: [&str; 2] = ["schedules", "subscriptions"];

/// Gives the state the registration list read from `value`. Every case sets the list here.
fn with_registration_allow(mut st: Arc<AppState>, value: &str) -> Arc<AppState> {
    let app = Arc::get_mut(&mut st).expect("state not yet shared");
    let regs = Arc::get_mut(&mut app.regs).expect("registrations not yet shared");
    regs.allow = crate::policy::allow_list_or_nobody("RESTACT_REGISTRATION_ALLOW", Some(value.as_ref()));
    st
}

/// A state with a registrable action `tgt/{id}:ping` and a topic everybody reads, under the list `value`.
fn state(value: &str, setup: impl FnOnce(&mut AppState)) -> Arc<AppState> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let ping: NativeHandler = Arc::new(|_| Ok(Vec::new()));
    exec.register_native_verb("tgt/{id}:ping", spec("someone"), ping);
    let topic = Attrs::from([
        ("$owner".to_string(), Value::from("someone")),
        ("$policy".to_string(), Value::from(r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#)),
    ]);
    store.put_attrs("tgt/topic", &topic).expect("seed the topic");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    setup(&mut st);
    with_registration_allow(Arc::new(st), value)
}

fn valid(kind: &str) -> String {
    if kind == "schedules" {
        json!({"target": "tgt/x:ping", "intervalSeconds": 3600}).to_string()
    } else {
        json!({"target": "tgt/x:ping", "topic": "tgt/topic"}).to_string()
    }
}

async fn post(st: &Arc<AppState>, kind: &str, who: Option<&str>, body: &str) -> R {
    raw(st, "POST", &format!("/act/{kind}"), who, Some("application/json"), body).await
}

fn refused(r: &R) -> bool {
    r.status == StatusCode::FORBIDDEN && r.json["restact_code"] == "forbidden" && r.json["detail"] == SAID
}

fn brief(r: &R) -> String {
    format!("{} {}", r.status, r.text.chars().take(240).collect::<String>())
}

fn registered(st: &Arc<AppState>) -> usize {
    st.regs.store.registrations().expect("registrations").len()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlisted_caller_is_refused_before_the_members_of_the_body() {
    let st = state("sub:somebody", |_| {});
    let bob = token("bob");
    let mut failures = Vec::new();
    for kind in KINDS {
        let bodies = [
            ("a valid body", valid(kind)),
            ("an empty object", "{}".to_string()),
            ("an unknown member", r#"{"target":"tgt/x:ping","nope":1}"#.to_string()),
            ("a member of the wrong type", r#"{"target":1}"#.to_string()),
            ("an unknown target", valid(kind).replace("tgt/x:ping", "no:such")),
            ("not an object", "[1]".to_string()),
            ("not JSON", "{".to_string()),
        ];
        for (what, body) in bodies {
            let got = post(&st, kind, Some(&bob), &body).await;
            if !refused(&got) {
                failures.push(format!("{kind}, {what}: {}", brief(&got)));
            }
        }
    }
    if registered(&st) != 0 {
        failures.push(format!("{} registrations were stored", registered(&st)));
    }
    report(failures);
}

/// With no write slot to give, a listed caller is `429` and an unlisted one still gets the list's `403`.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlisted_caller_is_refused_before_a_write_slot_is_taken() {
    let st = state("sub:onlist", |st| {
        let regs = RegState::new(st.store.clone(), true, 10, 32, 32, 1000).with_write_cap(Some(0));
        st.regs = Arc::new(regs);
    });
    let mut failures = Vec::new();
    for kind in KINDS {
        let got = post(&st, kind, Some(&token("onlist")), &valid(kind)).await;
        assert_eq!(got.status, StatusCode::TOO_MANY_REQUESTS, "{kind} control: no slot: {}", brief(&got));
        let got = post(&st, kind, Some(&token("bob")), &valid(kind)).await;
        if !refused(&got) {
            failures.push(format!("{kind}: {}", brief(&got)));
        }
    }
    report(failures);
}

/// The answers that come first: anonymous, the surface switched off, a repeated member, a sub-token, a
/// read-only delegation.
#[tokio::test(flavor = "multi_thread")]
async fn the_earlier_refusals_keep_their_answers() {
    let on = state("sub:somebody", |_| {});
    let off = state("sub:somebody", |st| {
        st.regs = Arc::new(RegState::new(st.store.clone(), false, 10, 32, 32, 1000));
        st.events_enabled = false;
    });
    let bob = token("bob");
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_secs() + 600;
    let narrow = token_with("bob", json!({"aud": "restact-subtoken", "prefix": "tgt", "exp": exp}));
    let reader = crate::tests::failure_authority_tests::delegated(&on, "ra-owner", true).await;
    let mut failures = Vec::new();
    for kind in KINDS {
        let got = post(&on, kind, None, &valid(kind)).await;
        if got.status != StatusCode::UNAUTHORIZED {
            failures.push(format!("{kind}, anonymous: {}", brief(&got)));
        }
        let got = post(&off, kind, Some(&bob), &valid(kind)).await;
        if got.status != StatusCode::NOT_IMPLEMENTED {
            failures.push(format!("{kind}, switched off: {}", brief(&got)));
        }
        let got = post(&on, kind, Some(&bob), r#"{"target":"a","target":"b"}"#).await;
        if got.status != StatusCode::BAD_REQUEST {
            failures.push(format!("{kind}, repeated member: {}", brief(&got)));
        }
        let got = post(&on, kind, Some(&narrow), &valid(kind)).await;
        let detail = got.json["detail"].as_str().unwrap_or_default();
        if got.status != StatusCode::FORBIDDEN || !detail.contains("sub-token") {
            failures.push(format!("{kind}, sub-token: {}", brief(&got)));
        }
        let got = post(&on, kind, Some(&reader), &valid(kind)).await;
        if got.status != StatusCode::FORBIDDEN || got.json["restact_code"] != "delegation-bound" {
            failures.push(format!("{kind}, read-only delegation: {}", brief(&got)));
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_kind_of_matcher_admits_a_registrant() {
    let value = "sub:named, role:editor,group:eng,scope:make,claim:dept=eng";
    let admitted = [
        ("sub", token("named")),
        ("role", token_with("other", json!({"roles": ["editor"]}))),
        ("group", token_with("other", json!({"groups": ["eng"]}))),
        ("scope", token_with("other", json!({"scope": "make"}))),
        ("claim", token_with("other", json!({"dept": "eng"}))),
    ];
    let near = token_with("other", json!({"roles": ["eng"], "groups": ["editor"], "scope": "makes", "dept": "ops"}));
    let st = state(value, |_| {});
    let mut failures = Vec::new();
    for kind in KINDS {
        for (matcher, tok) in &admitted {
            let got = post(&st, kind, Some(tok), &valid(kind)).await;
            if got.status != StatusCode::CREATED {
                failures.push(format!("{kind}, {matcher}: {}", brief(&got)));
            }
        }
        let got = post(&st, kind, Some(&near), &valid(kind)).await;
        if !refused(&got) {
            failures.push(format!("{kind}, near misses: {}", brief(&got)));
        }
    }
    let st = state("public", |_| {});
    for kind in KINDS {
        let got = post(&st, kind, Some(&token("anybody")), &valid(kind)).await;
        if got.status != StatusCode::CREATED {
            failures.push(format!("{kind}, public: {}", brief(&got)));
        }
    }
    report(failures);
}
