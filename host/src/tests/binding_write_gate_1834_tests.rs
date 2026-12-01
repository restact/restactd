//! Under a coupled object-binding mode a verb definition on an existing object needs write
//! authority over that object, not only ownership of it (Objects draft, coupled modes): the
//! object's own effective `$policy.write` governs, for every way a verb is defined, replaced or
//! removed. Ownership and write authority part when the owner's own `$policy` leaves the owner out
//! of `write`, which the data plane honours (the owner cannot PUT the object either).
//!
//! The reduced-credential cells (a path-scoped sub-token, a read-only delegation) pin refusals the
//! edge already makes; the gate itself must not rely on them, so a gate-level cell holds a confined
//! principal too.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::auth::{Principal, SubScope};
use crate::policy::ObjectBinding;
use crate::store::{MemStore, Store};
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{call, create, token, uniq, Resp, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const MODES: [ObjectBinding; 2] = [ObjectBinding::Strict, ObjectBinding::AutoCreate];

fn state(binding: ObjectBinding) -> Arc<AppState> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("executor");
    crate::tests::http_tests::mk_state_bound(Arc::new(exec), Some(SECRET.to_vec()), Default::default(), binding)
}

fn wasm() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

/// A raw request through the router that also serves the token routes.
async fn req(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ct: Option<&str>, body: Vec<u8>) -> Resp {
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let resp = crate::grants::test_router(st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

async fn put_obj(st: &Arc<AppState>, obj: &str, tok: &str, body: Value) -> Resp {
    req(st, "PUT", &format!("/v1/{obj}"), tok, Some("application/json"), body.to_string().into_bytes()).await
}

async fn deploy(st: &Arc<AppState>, obj: &str, tok: &str) -> Resp {
    req(st, "POST", &format!("/v1/modules?verb={obj}:v&kind=action"), tok, Some("application/wasm"), wasm()).await
}

/// The verb's meta document, the observable "nothing changed" witness (404 when absent).
async fn meta(st: &Arc<AppState>, obj: &str, tok: &str) -> Resp {
    req(st, "GET", &format!("/v1/{obj}:v/meta"), tok, None, Vec::new()).await
}

/// Every route that defines, replaces or removes the verb `obj:v`, with a label.
async fn mutate_every_way(st: &Arc<AppState>, obj: &str, tok: &str) -> Vec<(&'static str, Resp)> {
    let u = format!("/v1/{obj}:v");
    vec![
        ("POST /v1/modules (replace)", deploy(st, obj, tok).await),
        ("PUT :v/code", req(st, "PUT", &format!("{u}/code"), tok, Some("application/wasm"), wasm()).await),
        ("PUT :v/policy", req(st, "PUT", &format!("{u}/policy"), tok, Some("application/json"), br#"{"read":"public"}"#.to_vec()).await),
        ("PUT :v/props", req(st, "PUT", &format!("{u}/props"), tok, Some("application/json"), br#"{"dataProperties":[]}"#.to_vec()).await),
        ("DELETE :v/code", req(st, "DELETE", &format!("{u}/code"), tok, None, Vec::new()).await),
    ]
}

/// An owner-refused answer: `403 forbidden` that names neither principal.
fn refused_to_owner(label: &str, r: &Resp, secrets: &[&str]) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{label}: want 403, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], json!("forbidden"), "{label}: {}", r.text);
    for s in secrets {
        assert!(!r.text.contains(s), "{label}: the refusal names '{s}': {}", r.text);
    }
}

/// The scenario: alice owns `obj` with a deployed verb, then narrows the object's `$policy.write` to a
/// role she does not hold.
async fn owner_left_out(st: &Arc<AppState>, alice: &str) -> String {
    let obj = uniq("lo");
    assert_eq!(put_obj(st, &obj, alice, json!({"k": "v"})).await.status, StatusCode::CREATED);
    let d = deploy(st, &obj, alice).await;
    assert_eq!(d.status, StatusCode::CREATED, "setup deploy: {}", d.text);
    let p = put_obj(st, &obj, alice, json!({"$policy": {"write": ["role:editor"]}})).await;
    assert!(p.status.is_success(), "setup policy: {} {}", p.status, p.text);
    // The data plane agrees the owner may no longer write the object.
    let w = put_obj(st, &obj, alice, json!({"k": "v2"})).await;
    assert_eq!(w.status, StatusCode::FORBIDDEN, "premise: the owner may not PUT the object: {}", w.text);
    obj
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_left_out_of_the_object_write_policy_may_not_define_or_change_its_verbs() {
    for mode in MODES {
        let st = state(mode);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (tok, _) = (token(&alice), token(&bob));
        let obj = owner_left_out(&st, &tok).await;
        let before = meta(&st, &obj, &tok).await;
        assert_eq!(before.status, StatusCode::OK, "{mode:?}: meta readable: {}", before.text);
        for (label, r) in mutate_every_way(&st, &obj, &tok).await {
            refused_to_owner(&format!("{mode:?} {label}"), &r, &[&bob]);
        }
        let after = meta(&st, &obj, &tok).await;
        assert_eq!(after.text, before.text, "{mode:?}: a refused write changed the verb");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_verb_on_an_object_the_owner_may_not_write_is_refused() {
    for mode in MODES {
        let st = state(mode);
        let tok = token(&uniq("alice"));
        let obj = uniq("fresh");
        assert_eq!(put_obj(&st, &obj, &tok, json!({"k": "v", "$policy": {"write": ["role:editor"]}})).await.status, StatusCode::CREATED);
        let d = deploy(&st, &obj, &tok).await;
        refused_to_owner(&format!("{mode:?} first verb on a write-closed object"), &d, &[]);
        assert_eq!(meta(&st, &obj, &tok).await.status, StatusCode::NOT_FOUND, "{mode:?}: nothing was deployed");
    }
}

/// Controls: the owner whose object policy admits her (default, or listed) still defines verbs, so
/// the refusals above are not a blanket one.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_the_object_write_policy_admits_still_manages_its_verbs() {
    for mode in MODES {
        let st = state(mode);
        let tok = token(&uniq("alice"));
        for policy in [None, Some(json!({"write": ["owner", "role:editor"]}))] {
            let obj = uniq("ok");
            let mut body = json!({"k": "v"});
            if let Some(p) = &policy {
                body["$policy"] = p.clone();
            }
            assert_eq!(put_obj(&st, &obj, &tok, body).await.status, StatusCode::CREATED);
            assert_eq!(deploy(&st, &obj, &tok).await.status, StatusCode::CREATED, "{mode:?} {policy:?} deploy");
            let r = req(&st, "PUT", &format!("/v1/{obj}:v/code"), &tok, Some("application/wasm"), wasm()).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "{mode:?} {policy:?} replace: {}", r.text);
            let r = req(&st, "DELETE", &format!("/v1/{obj}:v/code"), &tok, None, Vec::new()).await;
            assert!(r.status.is_success(), "{mode:?} {policy:?} remove: {} {}", r.status, r.text);
        }
    }
}

/// A non-owner stays refused even when the object's policy lets them write the object's data:
/// the draft refuses a definition on an object another principal owns.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_owner_with_object_write_may_not_define_a_verb_on_it() {
    for mode in MODES {
        let st = state(mode);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (a, b) = (token(&alice), crate::auth::mint_hs256(
            &json!({"sub": bob, "roles": ["editor"], "exp": crate::store::now_unix() + 3600}),
            SECRET,
        ));
        let obj = uniq("shared");
        assert_eq!(put_obj(&st, &obj, &a, json!({"k": "v", "$policy": {"read": ["public"], "write": ["owner", "role:editor"]}})).await.status, StatusCode::CREATED);
        assert_eq!(deploy(&st, &obj, &a).await.status, StatusCode::CREATED);
        // Control: bob really may write the object's data.
        assert!(put_obj(&st, &obj, &b, json!({"k": "bob"})).await.status.is_success(), "premise: bob may write the object");
        let before = meta(&st, &obj, &a).await;
        for (label, r) in mutate_every_way(&st, &obj, &b).await {
            assert!(
                matches!(r.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::CONFLICT),
                "{mode:?} {label}: a non-owner got {}: {}",
                r.status,
                r.text
            );
            assert!(!r.text.contains(&alice), "{mode:?} {label}: the refusal names the owner: {}", r.text);
        }
        assert_eq!(meta(&st, &obj, &a).await.text, before.text, "{mode:?}: a refused write changed the verb");
    }
}

/// A delegated credential is the grant subject's principal, so it meets the same object-level
/// write decision: alice's write grant does not widen what her object policy allows her.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_delegation_for_an_owner_left_out_is_refused_and_one_for_an_admitted_owner_proceeds() {
    for mode in MODES {
        let st = state(mode);
        let (alice, actor) = (uniq("alice"), uniq("actor"));
        let a = token(&alice);
        let g = create(&st, &a, &actor, json!({"read_only": false})).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let dt = ok(xchg(&st, &id, &token(&actor), ACCESS_TYPE).await).json["access_token"].as_str().expect("access_token").to_string();

        let closed = owner_left_out(&st, &a).await;
        let before = meta(&st, &closed, &a).await;
        for (label, r) in mutate_every_way(&st, &closed, &dt).await {
            refused_to_owner(&format!("{mode:?} delegated {label}"), &r, &[&actor]);
        }
        assert_eq!(meta(&st, &closed, &a).await.text, before.text, "{mode:?}: a refused delegated write changed the verb");

        // Control: the same token on an object whose policy admits alice.
        let open = uniq("open");
        assert_eq!(put_obj(&st, &open, &a, json!({"k": "v"})).await.status, StatusCode::CREATED);
        assert_eq!(deploy(&st, &open, &a).await.status, StatusCode::CREATED);
        let r = req(&st, "PUT", &format!("/v1/{open}:v/code"), &dt, Some("application/wasm"), wasm()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{mode:?}: a write delegation on an admitted owner's object: {}", r.text);
    }
}

/// Reduced credentials the edge already confines: a path-scoped sub-token and a read-only
/// delegation never define a verb, even on an object their subject owns and may write.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_scoped_sub_token_and_a_read_only_delegation_define_no_verb() {
    for mode in MODES {
        let st = state(mode);
        let (alice, actor) = (uniq("alice"), uniq("actor"));
        let a = token(&alice);
        let obj = uniq("conf");
        assert_eq!(put_obj(&st, &obj, &a, json!({"k": "v"})).await.status, StatusCode::CREATED);
        assert_eq!(deploy(&st, &obj, &a).await.status, StatusCode::CREATED);
        let m = call(&st, "POST", "/v1/tokens/sub", Some(&a), Some(json!({"prefix": obj}))).await;
        assert_eq!(m.status, StatusCode::OK, "mint sub-token: {}", m.text);
        let sub = m.json["token"].as_str().expect("sub-token").to_string();
        let g = create(&st, &a, &actor, json!({"read_only": true})).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let ro = ok(xchg(&st, &id, &token(&actor), ACCESS_TYPE).await).json["access_token"].as_str().expect("access_token").to_string();
        // Control: the sub-token reads in its prefix, so a 403 below is the write refusal.
        assert_eq!(req(&st, "GET", &format!("/v1/{obj}"), &sub, None, Vec::new()).await.status, StatusCode::OK);
        let before = meta(&st, &obj, &a).await;
        for (who, tok) in [("sub-token", &sub), ("read-only delegation", &ro)] {
            for (label, r) in mutate_every_way(&st, &obj, tok).await {
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{mode:?} {who} {label}: {}", r.text);
            }
        }
        assert_eq!(meta(&st, &obj, &a).await.text, before.text, "{mode:?}: a confined credential changed the verb");
    }
}

/// The gate decides on the principal it is handed, so a confined principal for the owner's
/// subject must not pass it: ownership alone does not authorize.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_refuses_a_path_confined_principal_even_for_the_owner() {
    use crate::management::{object_binding_gate, GateDecision};
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let alice = Principal { subject: Some("alice".to_string()), ..Default::default() };
    exec.object_put("gate/one", &alice, Default::default(), None).expect("object_put");
    let confined = Principal {
        subject: Some("alice".to_string()),
        sub_scope: Some(SubScope { prefix: "gate/".to_string(), read_only: true }),
        ..Default::default()
    };
    for mode in MODES {
        // Control: the unconfined owner proceeds.
        assert!(matches!(object_binding_gate(mode, &exec, &alice, "gate/one:v", true), GateDecision::Proceed));
        match object_binding_gate(mode, &exec, &confined, "gate/one:v", true) {
            GateDecision::Reject { status, code, detail } => {
                assert_eq!((status, code), (StatusCode::FORBIDDEN, "forbidden"), "{mode:?}");
                assert!(!detail.contains("alice"), "{mode:?}: the refusal names the owner: {detail}");
            }
            other => panic!("{mode:?}: a confined principal passed the gate: {other:?}"),
        }
    }
}

/// The gate-level form of the owner-left-out case, including the rollback exemption: rollback
/// keeps its behaviour (it can only rebind recorded code), the real definitions do not.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_refuses_an_owner_left_out_of_write_but_rollback_stays_exempt() {
    use crate::management::{object_binding_gate, GateDecision};
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let alice = Principal { subject: Some("alice".to_string()), ..Default::default() };
    let mut attrs = crate::store::Attrs::new();
    attrs.insert("$policy".to_string(), json!(r#"{"write":["role:editor"]}"#));
    exec.object_put("gate/closed", &alice, attrs, None).expect("object_put");
    for mode in MODES {
        match object_binding_gate(mode, &exec, &alice, "gate/closed:v", true) {
            GateDecision::Reject { status, code, detail } => {
                assert_eq!((status, code), (StatusCode::FORBIDDEN, "forbidden"), "{mode:?}");
                assert!(!detail.contains("alice"), "{mode:?}: the refusal names the owner: {detail}");
            }
            other => panic!("{mode:?}: an owner outside $policy.write passed the gate: {other:?}"),
        }
        assert!(
            matches!(object_binding_gate(mode, &exec, &alice, "gate/closed:v", false), GateDecision::Proceed),
            "{mode:?}: rollback keeps its exemption"
        );
    }
}

/// The object's write decision is the EFFECTIVE one (policy inheritance): an owner whose own object
/// carries no `$policy`, under an anchor that leaves her out of `write`, is refused like the data plane.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_refuses_an_owner_the_governing_anchor_leaves_out_of_write() {
    use crate::management::{object_binding_gate, GateDecision};
    let store = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("exec");
    exec.set_policy_inheritance(true);
    let carol = Principal { subject: Some("carol".to_string()), ..Default::default() };
    let alice = Principal { subject: Some("alice".to_string()), ..Default::default() };
    let mut anchor = crate::store::Attrs::new();
    anchor.insert(
        "$policy".to_string(),
        json!(r#"{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}"#),
    );
    // The child exists first; the anchor is then put over it, as an operator narrowing a subtree would.
    exec.object_put("ws/p1", &alice, Default::default(), None).expect("child");
    exec.object_put("ws", &carol, anchor, None).expect("anchor");
    for mode in MODES {
        match object_binding_gate(mode, &exec, &alice, "ws/p1:v", true) {
            GateDecision::Reject { status, code, detail } => {
                assert_eq!((status, code), (StatusCode::FORBIDDEN, "forbidden"), "{mode:?}");
                assert!(!detail.contains("carol"), "{mode:?}: the refusal names the anchor's owner: {detail}");
            }
            other => panic!("{mode:?}: an owner the governing anchor leaves out of write passed the gate: {other:?}"),
        }
        assert!(
            matches!(object_binding_gate(mode, &exec, &alice, "ws/p1:v", false), GateDecision::Proceed),
            "{mode:?}: rollback keeps its exemption"
        );
    }
}
