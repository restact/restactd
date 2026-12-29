//! The webhook account over the stored probe (ADR-0161 D20), on both backends: what a delivery's writes bill.
//! Blob bytes stay with the object's `$owner` (ADR-0152); a reaction its writes fire bills its registrant, so a
//! hook the owner registered bills the owner's own account and a third party's bills the third party.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::Quotas;

fn tuned(be: Be, storage_cap: Option<u64>) -> Rig {
    let quotas = Arc::new(Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1000")])));
    Rig::tuned(be, "conditional", &Tune { quotas: Some(quotas), storage_cap, ..Tune::default() })
}

/// An object `alice` owns that any principal may read (so a third party's hook may be registered on it),
/// and the HTTP action `<tag>/main:run` that writes it.
fn bound(r: &Rig) -> (String, String, String) {
    let t = format!("wa{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let (route, object) = (format!("{t}/main:run"), format!("{t}/main"));
    let mut a = Attrs::new();
    a.insert("value".into(), json!("v0"));
    a.insert("$policy".into(), json!(r#"{"read":["public"],"write":["owner"]}"#));
    r.exec.object_put(&object, &who("alice"), a, None).unwrap_or_else(|e| panic!("seed {object}: {e:?}"));
    r.put(&route, "action", Some(&decl()), &[]);
    (route, object, format!("{t}/mk"))
}

fn deliver(r: &Rig, route: &str, ops: &[Value]) -> Result<HttpOutcome, InvokeError> {
    r.exec.invoke_http(
        route,
        None,
        &who("alice"),
        serde_json::to_vec(ops).unwrap(),
        entry("POST").with_account(CostAccount::webhook("alice")),
    )
}

fn webhook() -> CostAccount {
    CostAccount::webhook("alice")
}

fn principal(label: &str) -> CostAccount {
    CostAccount::principal(label)
}

/// An `onChange` hook on `object` registered by `owner`, which records that it fired on `marker`.
fn hook_by(r: &Rig, object: &str, owner: &str, marker: &str) {
    let bytes = crate::wasm_exec::http_commit_tests::hook_guest(marker);
    r.put_hook_as(object, &bytes, &["rest-act:plugin/object@0.1.0"], owner);
}

/// A hook registered by a third party, fired by a delivery's write, bills that registrant, and the account
/// pays only for the delivery's own tree. Negative: the account and the owner's own usage are not charged for it.
#[test]
fn a_hook_a_third_party_registered_bills_that_registrant_not_the_account() {
    for be in backends() {
        let r = tuned(be, None);
        let (route, object, marker) = bound(&r);
        hook_by(&r, &object, "carol", &marker);
        let o = deliver(&r, &route, &[set("v1")]).unwrap_or_else(|e| panic!("[{be:?}] the delivery runs: {e:?}"));
        assert_eq!(o.status, 200, "[{be:?}]");
        assert_eq!(r.value(&object).as_deref(), Some("v1"), "[{be:?}] the write committed");
        assert!(r.fired(&marker), "[{be:?}] control: the write fired the hook");
        assert_eq!(r.quotas.account_usage(&principal("carol")).1, 1, "[{be:?}] the registrant pays for the hook");
        assert_eq!(r.quotas.account_usage(&webhook()).1, 1, "[{be:?}] the account pays for the delivery only");
        assert_eq!(r.quotas.account_usage(&principal("alice")), (0, 0), "[{be:?}] the owner's own usage is untouched");
        assert_eq!(r.quotas.account_usage(&principal("anonymous")), (0, 0), "[{be:?}]");
    }
}

/// A hook the owner registered bills the owner's own account (their label), not the webhook account: the
/// draft's promise that deliveries cannot exhaust the owner's quota covers the delivery's own call tree.
#[test]
fn a_hook_the_owner_registered_bills_the_owners_own_account() {
    for be in backends() {
        let r = tuned(be, None);
        let (route, object, marker) = bound(&r);
        hook_by(&r, &object, "alice", &marker);
        deliver(&r, &route, &[set("v1")]).unwrap_or_else(|e| panic!("[{be:?}] the delivery runs: {e:?}"));
        assert!(r.fired(&marker), "[{be:?}] control: the write fired the hook");
        assert_eq!(
            r.quotas.account_usage(&principal("alice")).1,
            1,
            "[{be:?}] the owner's own account pays for the owner's hook"
        );
        assert_eq!(r.quotas.account_usage(&webhook()).1, 1, "[{be:?}] the webhook account pays for the delivery only");
        assert_eq!(r.quotas.account_usage(&principal("carol")), (0, 0), "[{be:?}]");
    }
}

/// With a storage cap set, a blob a delivery writes is held against the object's `$owner` (ADR-0152), as
/// the object count is: the webhook account holds no storage.
#[test]
fn a_blob_a_delivery_writes_is_held_by_the_objects_owner_not_the_account() {
    for be in backends() {
        let r = tuned(be, Some(10_000));
        let (route, object, _) = bound(&r);
        let data = "x".repeat(40);
        let write =
            json!({"op": "set-bytes-at", "path": object, "content_type": "application/octet-stream", "data": data});
        let o = deliver(&r, &route, &[write]).unwrap_or_else(|e| panic!("[{be:?}] the delivery runs: {e:?}"));
        assert_eq!(o.status, 200, "[{be:?}]");
        let stored = r.store.get_attrs(&object).unwrap_or_default();
        assert!(stored.contains_key("$blob"), "[{be:?}] control: the blob was stored: {stored:?}");
        let held = |owner: &str| r.store.owner_stored_bytes(owner).unwrap_or_else(|e| panic!("[{be:?}] {owner}: {e}"));
        assert_eq!(held("alice"), 40, "[{be:?}] the object's owner holds the bytes");
        assert_eq!(held(&webhook().quota_key()), 0, "[{be:?}] the webhook account holds no storage");
        assert_eq!(held("anonymous"), 0, "[{be:?}] anonymous holds none of it");
    }
}
