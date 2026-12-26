//! Who may `seal`, what a caller learns from a refusal, and the order of the refusals (ADR-0087). The rig is
//! `secret_seal_tests`'.
//!
//! One filter selects the file: cargo test -p restactd --lib secret_seal_authz_tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use crate::tests::grants_tests::token;
use crate::tests::secret_seal_tests::{
    delegated, public_policy, put_req, refused, rig, rig_with, seal_req, seal_value, sealed, send, set_policy,
    state_of, sub_token, who, Opts, Req, Rig, CANARY, MISMATCH, MOUNT, SLOT,
};
use crate::tests::test_support::seal_core;
use crate::wasm_exec::{NativeVerbSpec, VerbKind};

// ---- 5: a writer who cannot read, and a hidden slot ----------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn if_version_by_a_writer_who_cannot_read() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "seed").await;
    set_policy(&r, SLOT, json!({"read": ["owner"], "write": ["owner", "sub:bob"]})).await;
    let mut bodies = Vec::new();
    for v in ["1", "9", "0"] {
        let q = seal_req(SLOT, json!({"value": CANARY, "ifVersion": v})).by("bob");
        let res = refused(&r, q, StatusCode::PRECONDITION_FAILED, "precondition-failed", v).await;
        assert_eq!(res.detail(), MISMATCH);
        bodies.push(res.text);
    }
    assert_eq!(bodies[0], bodies[1], "the right and the wrong version answer byte for byte alike");
    assert_eq!(bodies[0], bodies[2]);
    sealed(&r, seal_value(SLOT).by("bob"), "2", "bob may still write without the condition").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn if_version_on_a_hidden_slot_answers_as_an_absent_one() {
    for governed in [false, true] {
        let r = rig_with(Opts { governed, ..Default::default() }, |_| {});
        if governed {
            set_policy(&r, "ws", json!({"inherit": true, "read": ["public"], "write": ["owner"]})).await;
        }
        sealed(&r, seal_value(SLOT), "1", "seed").await;
        for if_version in ["1", "7", "0"] {
            // An ungoverned "0" on the absent sibling creates it, so each gets its own.
            let sibling = format!("ws/secrets/absent-{if_version}");
            if !governed && if_version == "0" {
                continue;
            }
            let ask = |path: &str| seal_req(path, json!({"value": CANARY, "ifVersion": if_version})).by("bob");
            let absent = send(&r, ask(&sibling)).await;
            let before = state_of(&r, SLOT);
            let hidden = send(&r, ask(SLOT)).await;
            if governed {
                assert!(absent.status.is_client_error(), "bob may not create: {}", absent.text);
                assert_ne!(absent.status, StatusCode::PRECONDITION_FAILED, "authority decides first: {}", absent.text);
            } else {
                assert_eq!(absent.status, StatusCode::PRECONDITION_FAILED, "{if_version}: {}", absent.text);
            }
            assert_eq!(
                (hidden.status, hidden.code(), hidden.detail().replace(SLOT, "")),
                (absent.status, absent.code(), absent.detail().replace(&sibling, "")),
                "governed={governed} {if_version}: {} / {}",
                hidden.text,
                absent.text
            );
            assert_eq!(state_of(&r, SLOT), before);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_query_parameter_name_is_cut_in_the_refusal() {
    let r = rig();
    let mut q = seal_value(SLOT);
    q.query = Box::leak(format!("?{}=1", "a".repeat(200)).into_boxed_str());
    let res = refused(&r, q, StatusCode::BAD_REQUEST, "invalid-input", "long name").await;
    let cut = "a".repeat(64);
    assert_eq!(res.json["errors"][0]["source"]["parameter"], cut.as_str(), "{}", res.text);
    assert!(!res.text.contains(&"a".repeat(65)), "{}", res.text);
}

// ---- 6: a seal admits exactly who a PUT admits ----------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Caller {
    Owner,
    Stranger,
    Anonymous,
    SubTokenInside,
    SubTokenOutside,
    ScopedToNothing,
}

#[derive(Clone, Copy, Debug)]
enum Setup {
    Absent,
    OwnerOnly,
    BobWrites,
    BobReads,
    /// bob may run a verb at the slot and may not write it.
    BobExecutes,
    GovernedAbsent,
    GovernedOwnerOnly,
}

async fn set_up(setup: Setup) -> Rig {
    let governed = matches!(setup, Setup::GovernedAbsent | Setup::GovernedOwnerOnly);
    let r = rig_with(Opts { governed, ..Default::default() }, |e| {
        if matches!(setup, Setup::BobExecutes) {
            e.register_native_verb(
                &format!("{MOUNT}:ping"),
                NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
                Arc::new(|_| Ok(Vec::new())),
            );
        }
    });
    if governed {
        set_policy(&r, "ws", json!({"inherit": true, "read": ["public"], "write": ["owner"]})).await;
    }
    if !matches!(setup, Setup::Absent | Setup::GovernedAbsent) {
        seal_core(&*r.exec, &who("alice"), SLOT, b"v0").expect("seed");
    }
    match setup {
        Setup::BobWrites => set_policy(&r, SLOT, json!({"read": ["public"], "write": ["owner", "sub:bob"]})).await,
        Setup::BobReads => set_policy(&r, SLOT, json!({"read": ["owner", "sub:bob"], "write": ["owner"]})).await,
        _ => {}
    }
    r
}

fn as_caller(q: Req, caller: Caller) -> Req {
    match caller {
        Caller::Owner => q,
        Caller::Stranger => q.by("bob"),
        Caller::Anonymous => Req { token: None, ..q },
        Caller::SubTokenInside => q.with_token(&sub_token("ws/")),
        Caller::SubTokenOutside => q.with_token(&sub_token("elsewhere/")),
        Caller::ScopedToNothing => q.header("restact-write-scope", "none"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn authorization_parity() {
    use Caller::*;
    use Setup::*;
    let mut admitted = 0;
    let mut refusals = 0;
    for setup in [Absent, OwnerOnly, BobWrites, BobReads, BobExecutes, GovernedAbsent, GovernedOwnerOnly] {
        for caller in [Owner, Stranger, Anonymous, SubTokenInside, SubTokenOutside, ScopedToNothing] {
            let what = format!("{caller:?} on {setup:?}");
            let p = set_up(setup).await;
            let put = send(&p, as_caller(put_req(SLOT, json!({"label": "x"})), caller)).await;
            let r = set_up(setup).await;
            let q = as_caller(seal_value(SLOT), caller);
            if put.status.is_success() {
                admitted += 1;
                let res = send(&r, q).await;
                assert_eq!(res.status, StatusCode::OK, "{what}: PUT is admitted, so seal is: {}", res.text);
            } else {
                refusals += 1;
                refused(&r, q, put.status, put.code(), &what).await;
            }
            if matches!((setup, caller), (BobExecutes | BobReads | OwnerOnly | GovernedAbsent, Stranger)) {
                assert!(!put.status.is_success(), "{what}: no write right: {}", put.text);
            }
        }
    }
    assert!(admitted > 5 && refusals > 5, "the table holds both answers: {admitted}/{refusals}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_token_may_not_seal() {
    let r = rig();
    sealed(&r, seal_value(SLOT), "1", "control").await;
    for grant in [json!({}), json!({"read_only": true})] {
        let t = delegated(&r, grant.clone()).await;
        let q = seal_value(SLOT).with_token(&t);
        let res = refused(&r, q, StatusCode::FORBIDDEN, "delegation-bound", &grant.to_string()).await;
        assert_eq!(res.detail(), "a delegated token may not write a secret value");
    }
}

// ---- 7: the refusal order ------------------------------------------------------------------------

/// The request carrying every fault from `first` (a row of the refusal order) to the last.
fn faulty(first: u8, delegated: &str) -> Req {
    let has = |n: u8| first <= n;
    let path = if has(1) {
        "ws/secrets/@b"
    } else if has(12) {
        "ws/secrets/a%23b"
    } else {
        SLOT
    };
    let mut q = seal_value(path);
    if has(13) {
        q.body = format!(r#"{{"value":"{CANARY}","extra":1}}"#).into_bytes();
    }
    q.token = match first {
        0..=2 => Some("not-a-token".into()),
        3 => Some(token("alice")),
        4 => None,
        5 => Some(sub_token("elsewhere/")),
        6 => Some(delegated.to_string()),
        _ => q.token,
    };
    if has(3) {
        q.method = "GET";
        q.body = Vec::new();
    }
    if has(7) {
        q = q.header("restact-write-scope", "none");
    }
    if has(8) {
        q.query = "?dryRun=1";
    }
    if has(9) {
        q = q.header("if-match", "*");
    }
    if has(10) {
        q = q.header("idempotency-key", "\"k1\"");
    }
    if has(11) {
        q = q.header("prefer", "wait=1").header("prefer", "Respond-Async");
    }
    q
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_order() {
    let mut r = rig_with(Opts { quota_fuel: Some(10), ..Default::default() }, |_| {});
    let t = delegated(&r, json!({})).await;
    r.st.exec.quota_debit("alice", 100);
    {
        let st = Arc::get_mut(&mut r.st).expect("state not shared");
        st.principal_inflight = Arc::new(crate::principal_inflight::PrincipalInflight::new(Some(1), None));
    }
    let held = r.st.principal_inflight.try_acquire(&r.st, &who("alice"), "x").expect("slot").expect("capped");

    use StatusCode as S;
    let order: [(u8, S, &str, &str); 14] = [
        (1, S::BAD_REQUEST, "invalid-input", ""),
        (2, S::UNAUTHORIZED, "unauthorized", ""),
        (3, S::METHOD_NOT_ALLOWED, "method-not-allowed", ""),
        (4, S::UNAUTHORIZED, "unauthorized", ""),
        (5, S::FORBIDDEN, "forbidden", ""),
        (6, S::FORBIDDEN, "delegation-bound", "a delegated token may not write a secret value"),
        (7, S::FORBIDDEN, "forbidden", ""),
        (8, S::BAD_REQUEST, "invalid-input", "dryRun"),
        (9, S::BAD_REQUEST, "invalid-input", "ifVersion"),
        (10, S::BAD_REQUEST, "invalid-input", "Idempotency-Key"),
        (11, S::BAD_REQUEST, "invalid-input", "respond-async"),
        (12, S::BAD_REQUEST, "invalid-input", ""),
        (13, S::BAD_REQUEST, "invalid-input", ""),
        (14, S::TOO_MANY_REQUESTS, "quota", ""),
    ];
    for (row, status, code, detail) in order {
        let what = format!("row {row}");
        let res = refused(&r, faulty(row, &t), status, code, &what).await;
        assert!(res.detail().to_lowercase().contains(&detail.to_lowercase()), "{what}: {}", res.text);
        if row == 8 {
            assert_eq!(res.json["errors"][0]["source"]["parameter"], "dryRun", "{what}: {}", res.text);
        }
    }
    // Row 15: the tenant is under its quota again, and its one in-flight slot is still held.
    let mut inflight = rig();
    {
        let st = Arc::get_mut(&mut inflight.st).expect("state not shared");
        st.principal_inflight = Arc::new(crate::principal_inflight::PrincipalInflight::new(Some(1), None));
    }
    let held2 =
        inflight.st.principal_inflight.try_acquire(&inflight.st, &who("alice"), "x").expect("slot").expect("capped");
    refused(&inflight, seal_value(SLOT), S::TOO_MANY_REQUESTS, "quota", "row 15").await;
    drop(held2);
    drop(held);
    sealed(&inflight, seal_value(SLOT), "1", "with no fault left").await;
}
