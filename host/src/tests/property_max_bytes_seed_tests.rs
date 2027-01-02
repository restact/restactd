//! Seeding against a stored limit: a required entry refuses the apply, an optional one warns (ADR-0238 D3).

use serde_json::json;

use super::*;

/// A rig whose stored declaration limits `title` to four bytes below `mb`.
fn limited() -> Rig {
    let r = rig(ObjectBinding::Implicit);
    deploy_as(&r, "mb/{id}:keep", &wat_unique(2912), None);
    let body = json!({ "dataProperties": [{ "name": "title", "maxBytes": 4, "acl": { "write": ["public"] } }] });
    let res = tokio::runtime::Runtime::new().expect("runtime").block_on(crate::tests::grants_tests::send(
        crate::grants::test_router(&r.st),
        "PUT",
        "/act/mb/%7Bid%7D:keep/props",
        None,
        Some(body),
    ));
    assert_eq!(res.status, axum::http::StatusCode::NO_CONTENT, "the declaration is accepted: {}", res.text);
    r
}

fn entry(path: &str, value: &str, optional: bool) -> serde_json::Value {
    json!({ "object": path, "members": { "title": value }, "optional": optional })
}

#[test]
fn a_required_seed_entry_over_a_stored_limit_refuses_the_apply() {
    let r = limited();
    let d = bundle(vec![entry("mb/o", "abcde", false)], &[]);
    let e = apply(&r, &plan_for(&r, &d)).expect_err("over the limit");
    assert!(e.contains("mb/o") && e.contains("title"), "{e}");
    assert!(r.store.get_attrs("mb/o").unwrap().is_empty(), "nothing is stored");
}

#[test]
fn an_optional_seed_entry_over_a_stored_limit_warns() {
    let r = limited();
    let d = bundle(vec![entry("mb/o", "abcde", true), entry("mb/p", "abcd", false)], &[]);
    let plan = plan_for(&r, &d);
    let (layer, guard) = capture();
    apply(&r, &plan).expect("an optional entry does not refuse the apply");
    drop(guard);
    assert!(lines(&layer, TARGET_BOOT).iter().any(|l| l.contains("mb/o")), "warned: {:?}", lines(&layer, TARGET_BOOT));
    assert!(r.store.get_attrs("mb/o").unwrap().is_empty(), "nothing is stored");
    assert_eq!(r.store.get_attrs("mb/p").unwrap().get("title"), Some(&json!("abcd")), "the rest apply");
}
