//! restact/restact#314, restactd#2241 (ADR-0199): deleting a governing anchor.
//!
//! A `DELETE` of an object whose stored `$policy` is marked `inherit` needs the authority a
//! `$policy` write needs there, beside the `delete` list, and is refused `409`
//! (`governing-anchor`), removing nothing, while a stored descendant takes its policy from it.
//!
//! Every behaviour test loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

/// Private to the owner; bob is on the `delete` list and may read.
const ANCHOR_BOB_DELETES: &str =
    r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner","sub:bob"]}"#;
/// As above, but bob may not read.
const ANCHOR_BOB_DELETES_BLIND: &str =
    r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner","sub:bob"]}"#;
const ANCHOR: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    root: String,
    alice: String,
    bob: String,
}

struct Resp {
    status: StatusCode,
    body: String,
}

impl Fx {
    fn new(store: Arc<dyn Store>, inherit: bool) -> Fx {
        Fx::bound(store, inherit, ObjectBinding::Implicit)
    }

    fn bound(store: Arc<dyn Store>, inherit: bool, binding: ObjectBinding) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        // The onDelete boundary is observed on the bus, so it must be published.
        exec.set_events_enabled(true);
        let exec = Arc::new(exec);
        let st =
            crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        let st = Arc::new(st);
        let root: String = uniq("ad").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st, exec, root: format!("ad{root}"), alice: token("alice"), bob: token("bob") }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn call(&self, method: &str, path: &str, who: Option<&str>, if_match: Option<&str>, body: &str) -> Resp {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if !body.is_empty() {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        if let Some(m) = if_match {
            b = b.header(header::IF_MATCH, m);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.call("PUT", path, Some(who), None, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }
    async fn anchor(&self, name: &str, policy: &str) -> String {
        let a = self.p(name);
        if self.st.policy_inheritance {
            self.must_put(&self.alice, &a, &format!(r#"{{"k":"v","$policy":{policy}}}"#)).await;
        } else {
            // A host without folder rules refuses the marker on a write, so it is stored as one that had them
            // left it.
            let attrs = [("k", "v"), ("$owner", "alice"), ("$policy", policy)];
            let attrs = attrs.into_iter().map(|(k, v)| (k.to_string(), v.into())).collect();
            self.st.store.put_attrs(&a, &attrs).expect("seed the marker");
        }
        a
    }
    async fn delete(&self, who: &str, path: &str) -> Resp {
        self.call("DELETE", path, Some(who), None, "").await
    }
    async fn status(&self, who: Option<&str>, path: &str) -> StatusCode {
        self.call("GET", path, who, None, "").await.status
    }
    /// Deploy a JavaScript action at the concrete route `route`.
    async fn deploy(&self, who: &str, route: &str) -> Resp {
        let b = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?verb={route}&kind=action&lang=text/javascript&wall_ms=30000&exec=public"))
            .header(header::AUTHORIZATION, format!("Bearer {who}"))
            .header(header::CONTENT_TYPE, "text/javascript");
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(r#"function invoke(i){ return "ran"; }"#)).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, body: String::from_utf8_lossy(&bytes).to_string() }
    }
    /// Status, content type and body, for comparing two refusals whole.
    async fn call_full(&self, method: &str, path: &str, who: &str) -> (StatusCode, Option<String>, String) {
        let b = Request::builder()
            .method(method)
            .uri(format!("/act/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {who}"));
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let ctype = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, ctype, String::from_utf8_lossy(&bytes).to_string())
    }
    fn exists(&self, path: &str) -> bool {
        self.st.store.get_attrs(path).is_ok_and(|m| !m.is_empty())
    }
}

/// The `409` names its code, says it is not retryable, and names no descendant.
fn assert_anchor_refusal(n: &str, r: &Resp, descendant: &str) {
    assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] {}", r.body);
    assert!(r.body.contains("governing-anchor"), "[{n}] the code: {}", r.body);
    assert!(r.body.contains("not retryable"), "[{n}] {}", r.body);
    assert!(!r.body.contains(descendant), "[{n}] the refusal names a descendant: {}", r.body);
}

/// The hole of #314: a principal on the anchor's `delete` list who is not its owner.
async fn ad_a_non_owner_on_the_delete_list_cannot_delete_an_anchor() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        // With a governed descendant, and with none: the answer is the same, so it says nothing
        // about what lies below.
        let mut bodies = Vec::new();
        for (name, with_child) in [("full", true), ("bare", false)] {
            let a = fx.anchor(name, ANCHOR_BOB_DELETES).await;
            let kid = format!("{a}/kid");
            if with_child {
                fx.must_put(&fx.alice, &kid, r#"{"secret":"s"}"#).await;
            }
            let r = fx.delete(&fx.bob, &a).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}/{name}] {}", r.body);
            assert!(!r.body.contains("kid"), "[{n}/{name}] {}", r.body);
            assert!(fx.exists(&a), "[{n}/{name}] the anchor stands");
            if with_child {
                assert_eq!(fx.status(None, &kid).await, StatusCode::NOT_FOUND, "[{n}] the descendant stays private");
            }
            bodies.push(r.body.replace(&a, "<P>"));
        }
        assert_eq!(bodies[0], bodies[1], "[{n}] the 403 differs with a descendant below");
        // Control: the same list on an unmarked object does admit bob.
        let plain = fx.p("plain");
        fx.must_put(
            &fx.alice,
            &plain,
            r#"{"k":"v","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner","sub:bob"]}}"#,
        )
        .await;
        assert_eq!(fx.delete(&fx.bob, &plain).await.status, StatusCode::NO_CONTENT, "[{n}] control");
    }
}

/// A non-owner who may not read the anchor gets the answer an absent object gets.
async fn ad_a_non_owner_who_may_not_read_is_answered_as_absent() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("blind", ANCHOR_BOB_DELETES_BLIND).await;
        fx.must_put(&fx.alice, &format!("{a}/kid"), r#"{"secret":"s"}"#).await;
        let there = fx.delete(&fx.bob, &a).await;
        let absent = fx.delete(&fx.bob, &fx.p("nothing-here")).await;
        assert_eq!(there.status, StatusCode::NOT_FOUND, "[{n}] {}", there.body);
        assert_eq!(
            there.body.replace(&a, "<P>"),
            absent.body.replace(&fx.p("nothing-here"), "<P>"),
            "[{n}] the two answers differ"
        );
        assert!(fx.exists(&a), "[{n}] the anchor stands");
    }
}

/// The owner: refused while a governed descendant exists, allowed once none does.
async fn ad_the_owner_is_refused_while_a_governed_descendant_exists() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("ws", ANCHOR).await;
        let kid = format!("{a}/sub/kid");
        fx.must_put(&fx.alice, &kid, r#"{"secret":"s"}"#).await;
        let r = fx.delete(&fx.alice, &a).await;
        assert_anchor_refusal(n, &r, "kid");
        assert!(fx.exists(&a) && fx.exists(&kid), "[{n}] nothing was removed");
        assert_eq!(fx.status(None, &kid).await, StatusCode::NOT_FOUND, "[{n}] the descendant stays private");
        assert_eq!(fx.delete(&fx.alice, &kid).await.status, StatusCode::NO_CONTENT, "[{n}] delete the descendant");
        let ok = fx.delete(&fx.alice, &a).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] {}", ok.body);
        assert!(!fx.exists(&a), "[{n}] the anchor is gone");
    }
}

/// A descendant with its own `$policy`, and one a nearer anchor governs, do not block. One below
/// an unmarked policy does: an unmarked policy governs only its own object.
async fn ad_only_descendants_the_anchor_governs_block() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("ws", ANCHOR).await;
        let own = format!("{a}/own");
        fx.must_put(&fx.alice, &own, &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)).await;
        let inner = format!("{a}/inner");
        fx.must_put(&fx.alice, &inner, &format!(r#"{{"k":"v","$policy":{ANCHOR}}}"#)).await;
        // Sorts between `inner` and `inner/kid` in byte order, and is governed by itself.
        fx.must_put(&fx.alice, &format!("{a}/inner-x"), &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)).await;
        fx.must_put(&fx.alice, &format!("{inner}/kid"), r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &format!("{inner}/deep/kid"), r#"{"k":"v"}"#).await;
        // Below the unmarked policy: governed by `ws`.
        let under_own = format!("{own}/kid");
        fx.must_put(&fx.alice, &under_own, r#"{"k":"v"}"#).await;
        let r = fx.delete(&fx.alice, &a).await;
        assert_anchor_refusal(n, &r, "kid");
        assert_eq!(fx.delete(&fx.alice, &under_own).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let ok = fx.delete(&fx.alice, &a).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] nothing left that `ws` governs: {}", ok.body);
        // What stood on its own still does.
        assert_eq!(fx.status(None, &own).await, StatusCode::NOT_FOUND, "[{n}] own policy kept");
        assert_eq!(fx.status(None, &format!("{inner}/kid")).await, StatusCode::NOT_FOUND, "[{n}] inner anchor governs");
    }
}

#[test]
fn ad_authority_and_descendant_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ad_a_non_owner_on_the_delete_list_cannot_delete_an_anchor,
        ad_a_non_owner_who_may_not_read_is_answered_as_absent,
        ad_the_owner_is_refused_while_a_governed_descendant_exists,
        ad_only_descendants_the_anchor_governs_block,
    );
}

/// The `409` is the last refusal: a failed precondition comes first, and a caller without the
/// authority never reaches either.
async fn ad_the_refusal_order_is_authority_then_precondition_then_the_anchor_rule() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("ws", ANCHOR_BOB_DELETES).await;
        fx.must_put(&fx.alice, &format!("{a}/kid"), r#"{"k":"v"}"#).await;
        let stale = Some("\"stale\"");
        let bob = fx.call("DELETE", &a, Some(&fx.bob), stale, "").await;
        assert_eq!(bob.status, StatusCode::FORBIDDEN, "[{n}] authority first: {}", bob.body);
        let alice = fx.call("DELETE", &a, Some(&fx.alice), stale, "").await;
        assert_eq!(alice.status, StatusCode::PRECONDITION_FAILED, "[{n}] then the precondition: {}", alice.body);
        let alice = fx.call("DELETE", &a, Some(&fx.alice), Some("*"), "").await;
        assert_anchor_refusal(n, &alice, "kid");
    }
}

/// The owner's other ways out: un-mark the anchor, or give the descendant a policy.
async fn ad_unmarking_or_a_descendant_policy_lifts_the_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("unmark", ANCHOR).await;
        fx.must_put(&fx.alice, &format!("{a}/kid"), r#"{"k":"v"}"#).await;
        assert_eq!(fx.delete(&fx.alice, &a).await.status, StatusCode::CONFLICT, "[{n}] control");
        fx.must_put(&fx.alice, &a, &format!(r#"{{"$policy":{OWNER_ONLY}}}"#)).await;
        assert_eq!(fx.delete(&fx.alice, &a).await.status, StatusCode::NO_CONTENT, "[{n}] no longer an anchor");

        let a = fx.anchor("give", ANCHOR).await;
        let kid = format!("{a}/kid");
        fx.must_put(&fx.alice, &kid, r#"{"k":"v"}"#).await;
        assert_eq!(fx.delete(&fx.alice, &a).await.status, StatusCode::CONFLICT, "[{n}] control");
        fx.must_put(&fx.alice, &kid, &format!(r#"{{"$policy":{OWNER_ONLY}}}"#)).await;
        assert_eq!(fx.delete(&fx.alice, &a).await.status, StatusCode::NO_CONTENT, "[{n}] the kid governs itself");
        assert_eq!(fx.status(None, &kid).await, StatusCode::NOT_FOUND, "[{n}] and stays private");
    }
}

/// With inheritance off the `inherit` member is ignored, so there is no anchor and no rule.
async fn ad_without_policy_inheritance_the_delete_list_alone_decides() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), false);
        let a = fx.anchor("ws", ANCHOR_BOB_DELETES).await;
        fx.must_put(&fx.alice, &format!("{a}/kid"), r#"{"k":"v"}"#).await;
        assert_eq!(fx.delete(&fx.bob, &a).await.status, StatusCode::NO_CONTENT, "[{n}]");
    }
}

/// The walk fails closed at its bound: descendants that all govern themselves, more of them than
/// the bound, refuse the delete as a governed one would.
async fn ad_the_check_fails_closed_at_its_bound() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("ws", ANCHOR).await;
        for i in 0..4 {
            fx.must_put(&fx.alice, &format!("{a}/o{i}"), &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)).await;
        }
        let alice =
            crate::auth::Principal { subject: Some("alice".to_string()), ..crate::auth::Principal::anonymous() };
        let within = |bound| fx.exec.anchor_delete_refusal_within(&a, &alice, bound);
        assert!(within(4).is_ok(), "[{n}] four self-governed descendants, bound four");
        let at = within(3).expect_err("the bound is reached");
        let over = within(1).expect_err("the bound is reached");
        for e in [at, over] {
            assert!(
                matches!(&e, crate::wasm_exec::InvokeError::Refused { code, .. } if code == "governing-anchor"),
                "[{n}] {e:?}"
            );
        }
    }
}

#[test]
fn ad_order_exits_and_bound_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ad_the_refusal_order_is_authority_then_precondition_then_the_anchor_rule,
        ad_unmarking_or_a_descendant_policy_lifts_the_refusal,
        ad_without_policy_inheritance_the_delete_list_alone_decides,
        ad_the_check_fails_closed_at_its_bound,
    );
}

/// ws (alice, marked) admits bob to create below it.
const OUTER_ADMITS_BOB: &str =
    r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
/// The nested anchor ws/agent, owned by bob: bob and alice may read and delete it; carol may delete
/// but not read.
const NESTED: &str =
    r#"{"inherit":true,"read":["owner","sub:alice"],"write":["owner"],"delete":["owner","sub:alice","sub:carol"]}"#;

/// A nested anchor's delete needs the authority its `$policy` write needs there (ADR-0200): the
/// owner of the anchor above alone, not its own owner, though both are on its `delete` list.
async fn ad_a_nested_anchor_is_deleted_by_the_owner_of_the_anchor_above() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let carol = token("carol");
        for (name, with_child) in [("full", true), ("bare", false)] {
            let ws = fx.anchor(name, OUTER_ADMITS_BOB).await;
            let agent = format!("{ws}/agent");
            fx.must_put(&fx.bob, &agent, r#"{"k":"v"}"#).await;
            fx.must_put(&fx.alice, &agent, &format!(r#"{{"k":"v","$policy":{NESTED}}}"#)).await;
            let kid = format!("{agent}/kid");
            if with_child {
                fx.must_put(&fx.bob, &kid, r#"{"secret":"s"}"#).await;
            }
            // Its own owner, who reads it and is on its delete list: the same 403 either way.
            let r = fx.delete(&fx.bob, &agent).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}/{name}] its own owner: {}", r.body);
            assert!(!r.body.contains("kid"), "[{n}/{name}] {}", r.body);
            assert!(fx.exists(&agent), "[{n}/{name}] the nested anchor stands");
            // A third party on the delete list who may not read it: answered as absent.
            let there = fx.call("DELETE", &agent, Some(&carol), None, "").await;
            let absent = fx.call("DELETE", &fx.p("nothing-here"), Some(&carol), None, "").await;
            assert_eq!(there.status, StatusCode::NOT_FOUND, "[{n}/{name}] a non-reader: {}", there.body);
            assert_eq!(
                there.body.replace(&agent, "<P>"),
                absent.body.replace(&fx.p("nothing-here"), "<P>"),
                "[{n}/{name}] the two answers differ"
            );
            assert!(fx.exists(&agent), "[{n}/{name}] the nested anchor stands");
            // The outer owner: refused only while the nested anchor governs a descendant.
            let r = fx.delete(&fx.alice, &agent).await;
            if with_child {
                assert_anchor_refusal(n, &r, "kid");
                assert!(fx.exists(&agent) && fx.exists(&kid), "[{n}/{name}] nothing was removed");
            } else {
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}/{name}] the outer owner: {}", r.body);
                assert!(!fx.exists(&agent), "[{n}/{name}] the nested anchor is gone");
            }
        }
    }
}

#[test]
fn ad_nested_anchor_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ad_a_nested_anchor_is_deleted_by_the_owner_of_the_anchor_above,
    );
}

/// The authority a strict-binding (cascading) delete needs over the anchor's bound verbs comes
/// before the anchor rule, and a refused delete removes no verb.
async fn ad_a_cascading_delete_checks_verb_authority_first_and_removes_nothing_when_refused() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::bound(b.store.clone(), true, ObjectBinding::Strict);
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let deployed = |route: &str| fx.st.store.deployment(route).expect("deployment read").is_some();

        // bob binds a verb to his own object, which then passes to alice as a marked anchor (as an
        // operator's reown leaves it): strict binding lets no one bind a verb to another's object.
        let a = fx.p("foreign");
        fx.must_put(&fx.bob, &a, r#"{"k":"v"}"#).await;
        let bobs = format!("{a}:bobs");
        let d = fx.deploy(&fx.bob, &bobs).await;
        assert_eq!(d.status, StatusCode::CREATED, "[{n}] setup: bob binds a verb: {}", d.body);
        let mut attrs = fx.st.store.get_attrs(&a).expect("read the object");
        attrs.insert("$owner".to_string(), serde_json::Value::from("alice"));
        attrs.insert("$policy".to_string(), serde_json::Value::from(ANCHOR));
        fx.st.store.put_attrs(&a, &attrs).expect("hand the object to alice");
        let kid = format!("{a}/kid");
        fx.must_put(&fx.alice, &kid, r#"{"k":"v"}"#).await;
        assert_eq!(fx.status(None, &kid).await, StatusCode::NOT_FOUND, "[{n}] setup: the anchor governs kid");
        let r = fx.delete(&fx.alice, &a).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] another's bound verb refuses first: {}", r.body);
        assert!(!r.body.contains("governing-anchor"), "[{n}] {}", r.body);
        assert!(fx.exists(&a) && fx.exists(&kid) && deployed(&bobs), "[{n}] nothing was removed");

        // Only her own verb is bound: the anchor rule decides, and the verb survives the refusal.
        let a = fx.anchor("own", ANCHOR).await;
        let kid = format!("{a}/kid");
        fx.must_put(&fx.alice, &kid, r#"{"k":"v"}"#).await;
        let mine = format!("{a}:mine");
        let d = fx.deploy(&fx.alice, &mine).await;
        assert_eq!(d.status, StatusCode::CREATED, "[{n}] setup: alice binds a verb: {}", d.body);
        let r = fx.delete(&fx.alice, &a).await;
        assert_anchor_refusal(n, &r, "kid");
        assert!(fx.exists(&a) && fx.exists(&kid), "[{n}] the objects stand");
        assert!(deployed(&mine), "[{n}] the refused delete removed the bound verb");
        let invoked = fx.call("POST", &mine, Some(&fx.alice), None, "").await;
        assert_eq!(invoked.status, StatusCode::OK, "[{n}] the verb still dispatches: {}", invoked.body);

        // With nothing governed the delete cascades.
        assert_eq!(fx.delete(&fx.alice, &kid).await.status, StatusCode::NO_CONTENT, "[{n}] delete the descendant");
        let ok = fx.delete(&fx.alice, &a).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] {}", ok.body);
        assert!(!fx.exists(&a), "[{n}] the anchor is gone");
        assert!(!deployed(&mine), "[{n}] and its bound verb with it");
    }
}

#[test]
fn ad_strict_binding_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ad_a_cascading_delete_checks_verb_authority_first_and_removes_nothing_when_refused,
    );
}

/// A store fault or a passed deadline in the walk fails the delete closed: the fault's own answer,
/// never a removal.
async fn ad_the_walk_fails_closed_on_a_store_fault_or_deadline() {
    for b in backends() {
        let n = b.name;
        let fault = crate::tests::fault_store_tests::FaultStore::new(b.store.clone());
        let fx = Fx::new(fault.clone(), true);
        for (case, want, code) in [
            ("fault", StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            ("deadline", StatusCode::GATEWAY_TIMEOUT, "timeout"),
        ] {
            // Self-governed only: a walk that silently read nothing would admit the delete.
            let a = fx.anchor(case, ANCHOR).await;
            fx.must_put(&fx.alice, &format!("{a}/own"), &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)).await;
            let before = fault.injected();
            match case {
                "fault" => fault.fail_query(),
                _ => fault.time_out_queries(),
            }
            let r = fx.delete(&fx.alice, &a).await;
            fault.heal();
            assert!(fault.injected() > before, "[{n}/{case}] the walk never reached the store");
            assert_eq!(r.status, want, "[{n}/{case}] {}", r.body);
            assert!(r.body.contains(code), "[{n}/{case}] the code: {}", r.body);
            assert!(fx.exists(&a), "[{n}/{case}] the anchor stands");
            let ok = fx.delete(&fx.alice, &a).await;
            assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}/{case}] control, healed: {}", ok.body);
        }
    }
}

/// The walk pages through the store: a nearer anchor at the end of one page still covers its child
/// at the start of the next, and a governed row past the boundary is still found.
async fn ad_the_walk_carries_nearer_anchors_across_pages() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let a = fx.anchor("paged", ANCHOR).await;
        // 499 self-governed rows, then the nearer anchor `q` closes the first 500-row page.
        let own = serde_json::Value::from(OWNER_ONLY);
        for i in 0..499 {
            let mut m = crate::store::Attrs::new();
            m.insert("k".to_string(), serde_json::Value::from("v"));
            m.insert("$policy".to_string(), own.clone());
            fx.st.store.put_attrs(&format!("{a}/p{i:03}"), &m).expect("seed a self-governed row");
        }
        let q = format!("{a}/q");
        fx.must_put(&fx.alice, &q, &format!(r#"{{"k":"v","$policy":{ANCHOR}}}"#)).await;
        fx.must_put(&fx.alice, &format!("{q}/kid"), r#"{"k":"v"}"#).await;
        let r_row = format!("{a}/r");
        fx.must_put(&fx.alice, &r_row, r#"{"k":"v"}"#).await;
        let r = fx.delete(&fx.alice, &a).await;
        assert_anchor_refusal(n, &r, "/r");
        assert_eq!(fx.delete(&fx.alice, &r_row).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let ok = fx.delete(&fx.alice, &a).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] only q's child is left, which q governs: {}", ok.body);
    }
}

/// The walk loads a page's records a few megabytes at a time and goes on where a load ended. Sixteen
/// self-governed rows of 1 MiB fill four loads, each asking for no more than twice what the last one used, and a
/// governed row behind them is still found.
async fn ad_the_walk_loads_large_records_in_parts() {
    for b in backends() {
        let n = b.name;
        let fault = crate::tests::fault_store_tests::FaultStore::new(b.store.clone());
        let alice =
            crate::auth::Principal { subject: Some("alice".to_string()), ..crate::auth::Principal::anonymous() };
        // Once through the counting store, then on the backend's own loader.
        for (name, store) in [("counted", fault.clone() as Arc<dyn Store>), ("own", b.store.clone())] {
            let fx = Fx::new(store, true);
            let a = fx.anchor(name, ANCHOR).await;
            for i in 0..16 {
                let mut m = crate::store::Attrs::new();
                m.insert("k".to_string(), serde_json::Value::from("v".repeat(1 << 20)));
                m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY));
                b.store.put_attrs(&format!("{a}/p{i:02}"), &m).expect("seed a large row");
            }
            let check = || fx.exec.anchor_delete_refusal_within(&a, &alice, 1_000);
            let before = fault.load_log().len();
            assert!(check().is_ok(), "[{n}/{name}] every row governs itself");
            if name == "counted" {
                assert_eq!(fault.load_log()[before..], [16, 8, 8, 4], "[{n}] the paths each load was asked for");
            }
            fx.must_put(&fx.alice, &format!("{a}/q"), r#"{"k":"v"}"#).await;
            assert!(
                matches!(check(), Err(crate::wasm_exec::InvokeError::Refused { code, .. }) if code == "governing-anchor"),
                "[{n}/{name}] the governed row behind them"
            );
        }
    }
}

/// A record that cannot be read ends the check, wherever it lies in the page, and so does a passed deadline. A
/// listed path whose record is gone is governed: a batch that took it away may still put it back.
async fn ad_the_walk_judges_each_listed_record_by_its_load() {
    for b in backends() {
        let n = b.name;
        let fault = crate::tests::fault_store_tests::FaultStore::new(b.store.clone());
        let fx = Fx::new(fault.clone(), true);
        let a = fx.anchor("ws", ANCHOR).await;
        for i in 0..3 {
            fx.must_put(&fx.alice, &format!("{a}/o{i}"), &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#)).await;
        }
        let last = format!("{a}/o2");
        fault.fail_get_attrs(&last);
        let r = fx.delete(&fx.alice, &a).await;
        fault.heal();
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] an unreadable last row: {}", r.body);
        assert!(fx.exists(&a), "[{n}] the anchor stands");

        fault.time_out_loads();
        let r = fx.delete(&fx.alice, &a).await;
        fault.heal();
        assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "[{n}] a deadline in the load: {}", r.body);
        assert!(fx.exists(&a), "[{n}] the anchor stands");

        let kid = format!("{a}/kid");
        fx.must_put(&fx.alice, &kid, r#"{"k":"v"}"#).await;
        let (store, gone) = (b.store.clone(), kid.clone());
        fault.after_page_keys(Box::new(move || {
            store.delete_attrs(&gone).expect("delete the listed row");
        }));
        let r = fx.delete(&fx.alice, &a).await;
        assert!(!fx.exists(&kid), "[{n}] control: the row was deleted in between");
        assert_eq!(r.status, StatusCode::CONFLICT, "[{n}] a listed path with no record: {}", r.body);
        assert!(fx.exists(&a), "[{n}] the anchor stands");

        // The same below a nearer anchor, which governs it.
        let near = format!("{a}/near");
        fx.must_put(&fx.alice, &near, &format!(r#"{{"k":"v","$policy":{ANCHOR}}}"#)).await;
        fx.must_put(&fx.alice, &format!("{near}/kid"), r#"{"k":"v"}"#).await;
        let (store, gone) = (b.store.clone(), format!("{near}/kid"));
        fault.after_page_keys(Box::new(move || {
            store.delete_attrs(&gone).expect("delete the listed row");
        }));
        let ok = fx.delete(&fx.alice, &a).await;
        assert!(!fx.exists(&format!("{near}/kid")), "[{n}] control: the row was deleted in between");
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] nothing the anchor governs is listed: {}", ok.body);
    }
}

/// A delete refused at the bound answers exactly as one refused over a governed descendant: status,
/// content type and body. Mem only: the bound is ten thousand rows, and the store does not decide it.
async fn ad_the_bound_refusal_is_the_governed_refusal() {
    let fx = Fx::new(Arc::new(crate::store::MemStore::new()), true);
    let bound = fx.anchor("bound", ANCHOR).await;
    let own = serde_json::Value::from(OWNER_ONLY);
    // One past the host's bound (10 000 rows visited); a larger bound would admit this delete and fail below.
    for i in 0..=10_000 {
        let mut m = crate::store::Attrs::new();
        m.insert("k".to_string(), serde_json::Value::from("v"));
        m.insert("$policy".to_string(), own.clone());
        fx.st.store.put_attrs(&format!("{bound}/o{i:05}"), &m).expect("seed a self-governed row");
    }
    let found = fx.anchor("found", ANCHOR).await;
    fx.must_put(&fx.alice, &format!("{found}/kid"), r#"{"k":"v"}"#).await;
    let at_bound = fx.call_full("DELETE", &bound, &fx.alice).await;
    let governed = fx.call_full("DELETE", &found, &fx.alice).await;
    assert_eq!(at_bound.0, StatusCode::CONFLICT, "the bound refuses: {}", at_bound.2);
    assert_eq!((at_bound.0, &at_bound.1), (governed.0, &governed.1), "status and content type");
    assert_eq!(at_bound.2.replace(&bound, "<P>"), governed.2.replace(&found, "<P>"), "the bodies differ");
}

/// A refused delete publishes no onDelete; the allowed one that follows does.
async fn ad_a_refused_delete_publishes_no_on_delete() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), true);
        let on_delete = |topic: &str| {
            let (events, _live) = fx.exec.event_bus().subscribe(topic, 0);
            events.iter().filter(|e| e.name == "onDelete").count()
        };
        let a = fx.anchor("ev", ANCHOR_BOB_DELETES).await;
        let kid = format!("{a}/kid");
        fx.must_put(&fx.alice, &kid, r#"{"k":"v"}"#).await;
        assert_eq!(fx.delete(&fx.bob, &a).await.status, StatusCode::FORBIDDEN, "[{n}] the authority refusal");
        assert_anchor_refusal(n, &fx.delete(&fx.alice, &a).await, "kid");
        assert_eq!(on_delete(&a), 0, "[{n}] a refused delete published an onDelete");
        assert_eq!(fx.delete(&fx.alice, &kid).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(fx.delete(&fx.alice, &a).await.status, StatusCode::NO_CONTENT, "[{n}]");
        assert_eq!(on_delete(&a), 1, "[{n}] control: the allowed delete publishes one");
    }
}

#[test]
fn ad_walk_fault_paging_bound_and_event_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        ad_the_walk_fails_closed_on_a_store_fault_or_deadline,
        ad_the_walk_carries_nearer_anchors_across_pages,
        ad_the_walk_loads_large_records_in_parts,
        ad_the_walk_judges_each_listed_record_by_its_load,
        ad_the_bound_refusal_is_the_governed_refusal,
        ad_a_refused_delete_publishes_no_on_delete,
    );
}
