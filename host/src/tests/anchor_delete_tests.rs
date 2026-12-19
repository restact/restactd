//! restact/restact#314, restactd#2241 (ADR-0199): deleting a governing anchor.
//!
//! A `DELETE` of an object whose stored `$policy` is marked `inherit` needs the authority a
//! `$policy` write needs there, beside the `delete` list, and is refused `409`
//! (`governing-anchor`), removing nothing, while a stored descendant takes its policy from it.
//! Written before the implementation: against a host without the rule the non-owner's delete and
//! the owner's delete over a governed descendant both answer `204`.
//!
//! Every behaviour test loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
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
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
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
        self.must_put(&self.alice, &a, &format!(r#"{{"k":"v","$policy":{policy}}}"#)).await;
        a
    }
    async fn delete(&self, who: &str, path: &str) -> Resp {
        self.call("DELETE", path, Some(who), None, "").await
    }
    async fn status(&self, who: Option<&str>, path: &str) -> StatusCode {
        self.call("GET", path, who, None, "").await.status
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
        }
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
