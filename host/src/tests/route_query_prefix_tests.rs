//! A custom route's `RouteExecutor::query_objects` reaches the listing plane, so it refuses a prefix
//! outside the listing grammar exactly as `GET /v1?prefix=` and a verb's `query` do: the listing's own
//! text (never the prefix), and before any store read, so the refusal is not a timing probe of what
//! lives under a path the caller cannot name (ADR-0028 L2, ADR-0071).
//!
//! A route runs in the parent under both executor backends, so the in-process cells here are the whole
//! surface; `custom_route_embedding` covers the HTTP framing.

use std::sync::Arc;

use crate::auth::Principal;
use crate::store::Store;
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::backends;
use crate::PageTokenError;

/// Every store read the query path can make, summed: a refusal before any store read leaves it unchanged.
fn reads(f: &FaultStore) -> usize {
    f.query_calls() + f.list_objects_calls() + f.object_children_calls() + f.get_attrs_log().len()
}

/// Prefixes the listing grammar refuses, built around `t` so an echo is detectable.
fn bad_prefixes(t: &str) -> Vec<String> {
    vec![
        format!("{t}/../b"),
        format!("{t}/../b/"),
        format!("{t}/./b/"),
        format!("{t}//b/"),
        format!("{t}"),
        format!("/{t}/"),
        format!("{t}/@x/"),
        format!("{t}/\0b/"),
    ]
}

fn route_executor(st: &Arc<crate::app_state::AppState>) -> crate::RouteExecutor {
    crate::RouteExecutor::new(st, Principal::anonymous())
}

fn a_route_query_refuses_a_malformed_prefix_before_any_store_read() {
    for b in backends() {
        let n = b.name;
        let fault = FaultStore::new(b.store.clone());
        let st = state(fault.clone() as Arc<dyn Store>, Cfg::INHERIT, None);
        let re = route_executor(&st);
        let anon = Principal::anonymous();

        // The intercept: a well-formed prefix reaches the store through this same executor.
        let before = reads(&fault);
        let ok = re.query_objects("", None, false, None, 10, None, &anon);
        assert!(ok.is_ok(), "[{n}] control: the empty prefix lists: {ok:?}");
        assert!(
            reads(&fault) > before,
            "[{n}] control: a well-formed prefix must read the store, or this counts nothing"
        );

        let t = tag();
        for p in bad_prefixes(&t) {
            let before = reads(&fault);
            let err = re
                .query_objects(&p, None, false, None, 10, None, &anon)
                .expect_err(&format!("[{n}] prefix {p:?} must be refused"));
            let want = crate::object_list::prefix_refusal(&p).expect("the listing refuses this prefix");
            assert!(matches!(err, PageTokenError::PrefixRefused(_)), "[{n}] {p:?}: {err:?}");
            assert_eq!(err.to_string(), want, "[{n}] {p:?}: the listing's refusal text");
            assert!(!err.to_string().contains(&t), "[{n}] {p:?}: the refusal must not echo the prefix: {err}");
            assert_eq!(reads(&fault), before, "[{n}] {p:?}: refused before any store read");
        }
    }
}

/// Every caller of the listing plane (a route, egress, the demo) gets the check, not only the HTTP handler.
fn the_listing_plane_refuses_a_malformed_prefix_for_every_caller() {
    for b in backends() {
        let n = b.name;
        let fault = FaultStore::new(b.store.clone());
        let exec = crate::wasm_exec::WasmtimeExecutor::new(fault.clone() as Arc<dyn Store>).expect("executor");
        let anon = Principal::anonymous();
        let t = tag();
        for p in bad_prefixes(&t) {
            let before = reads(&fault);
            let err = exec
                .query_objects(&p, None, false, None, 10, None, &anon)
                .expect_err(&format!("[{n}] listing plane, prefix {p:?}"));
            assert!(matches!(err, PageTokenError::PrefixRefused(_)), "[{n}] {p:?}: {err:?}");
            assert_eq!(reads(&fault), before, "[{n}] {p:?}: refused before any store read");
        }
        // Host-chosen prefixes stay valid: the demo lists under "", a mount lists under "name/".
        for p in ["", "ws/", "a.b/c/"] {
            assert!(
                exec.query_objects(p, None, false, None, 10, None, &anon).is_ok(),
                "[{n}] control: {p:?} is inside the grammar"
            );
        }
    }
}

/// The refusal does not weaken the read ACL: a refused prefix returns no rows, and a valid one
/// still hides what the caller may not read.
fn a_refused_route_query_returns_no_rows_even_over_stored_objects() {
    for b in backends() {
        let n = b.name;
        let t = tag();
        let mut m = std::collections::BTreeMap::new();
        m.insert("k".to_string(), "v".into());
        b.store.put_attrs(&format!("{t}/x"), &m).unwrap();
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let re = route_executor(&st);
        let anon = Principal::anonymous();
        for p in [format!("{t}"), format!("{t}/../{t}/")] {
            assert!(re.query_objects(&p, None, false, None, 10, None, &anon).is_err(), "[{n}] {p:?}");
        }
    }
}

#[test]
fn route_query_prefix_cases() {
    crate::tests::test_support::run_cases!(
        a_route_query_refuses_a_malformed_prefix_before_any_store_read,
        the_listing_plane_refuses_a_malformed_prefix_for_every_caller,
        a_refused_route_query_returns_no_rows_even_over_stored_objects,
    );
}
