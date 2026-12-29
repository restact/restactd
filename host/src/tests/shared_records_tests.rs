//! The memory store hands out its records shared: a listing copies no value it does not return, and no write
//! changes a record that a listing holds.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::auth::Principal;
use crate::page_token::TokenPlane;
use crate::store::{row_parsed_walks, Attrs, FsStore, MemStore, Query, Record, Store};
use crate::wasm_exec::{WasmtimeExecutor, MEMBERS_COPIED};

fn record(n: u64) -> Attrs {
    Attrs::from([
        ("$owner".to_string(), json!("alice")),
        ("body".to_string(), json!([[n, 2, 3], {"k": "v"}])),
        ("title".to_string(), json!(format!("t{n}"))),
    ])
}

fn filled(n: u64) -> (MemStore, Vec<String>) {
    let store = MemStore::new();
    let paths: Vec<String> = (0..n).map(|i| format!("p/{i:02}")).collect();
    for (i, path) in paths.iter().enumerate() {
        store.put_attrs(path, &record(i as u64)).expect("put");
    }
    (store, paths)
}

fn body(row: &crate::store::QueryRow) -> *const Value {
    row.attrs.get("body").expect("body")
}

#[test]
fn two_loads_and_a_query_hand_out_the_same_record() {
    let (store, paths) = filled(3);
    let first = store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load").0;
    let second = store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load").0;
    let queried = store.query(&Query { prefix: "p/".into(), ..Query::default() }).expect("query").0;
    assert_eq!(first.len(), 3);
    for ((a, b), c) in first.iter().zip(&second).zip(&queried) {
        assert_eq!(body(a), body(b), "{}: the second load copied the record", a.path);
        assert_eq!(body(a), body(c), "{}: the query copied the record", a.path);
    }
}

#[test]
fn no_scan_copies_a_record() {
    let (store, paths) = filled(5);
    let before = store.records_copied();
    for order_by in [None, Some("title".to_string()), Some("body".to_string())] {
        for predicate in [None, Some(("title".to_string(), "t1".to_string()))] {
            let q = Query { prefix: "p/".into(), order_by: order_by.clone(), predicate, limit: 2, ..Query::default() };
            store.page_keys(&q).expect("keys");
            store.query(&q).expect("query");
        }
    }
    store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load");
    store.probe_foreign_descendant("p", Some("alice"), 100).expect("probe");
    assert_eq!(store.records_copied() - before, 0, "a scan copied a whole record");
    store.get_attrs(&paths[0]).expect("get");
    assert_eq!(store.records_copied() - before, 1, "the counter counts nothing");
}

#[test]
fn a_record_is_measured_once_until_it_is_written() {
    let (store, paths) = filled(4);
    let start = row_parsed_walks();
    store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load");
    store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load");
    assert_eq!(row_parsed_walks() - start, 4, "a record nobody wrote was measured again");
    // A longer value moves the estimate, so a stale one would let this load go on.
    let long = Attrs::from([("body".to_string(), json!("x".repeat(100_000)))]);
    store.put_attrs(&paths[0], &long).expect("put");
    assert_eq!(
        store.load_rows(&paths, crate::store::Want::All, 50_000, None).expect("load").1,
        1,
        "the old size bounds the new record"
    );
}

#[test]
fn a_loaded_record_is_the_one_that_was_read() {
    let (store, paths) = filled(3);
    let held = store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load").0;
    store.put_attrs(&paths[0], &record(90)).expect("put");
    store.put_attrs_batch(&[(paths[1].clone(), record(91))]).expect("batch");
    store.delete_attrs(&paths[2]).expect("delete");
    for (i, row) in held.iter().enumerate() {
        assert_eq!(row.attrs.get("title"), Some(&json!(format!("t{i}"))), "a write changed a record in use");
    }
    let now = store.load_rows(&paths, crate::store::Want::All, usize::MAX, None).expect("load").0;
    let titles: Vec<_> = now.iter().map(|r| r.attrs.get("title").cloned()).collect();
    assert_eq!(titles, [Some(json!("t90")), Some(json!("t91"))]);
}

#[test]
fn editing_what_get_attrs_returned_leaves_the_store_alone() {
    let (store, paths) = filled(1);
    let mut mine = store.get_attrs(&paths[0]).expect("get");
    mine.clear();
    assert_eq!(store.get_attrs(&paths[0]).expect("get"), record(0));
}

#[test]
fn only_the_sole_holder_of_a_record_moves_it_out() {
    let mut sole = Record::from(record(1));
    let mut shared = Record::from(record(2));
    let other = shared.clone();
    assert!(matches!(shared.take_or_borrow(), Cow::Borrowed(a) if *a == record(2)));
    assert_eq!(*other, record(2), "a record in use was emptied");
    assert!(matches!(sole.take_or_borrow(), Cow::Owned(a) if a == record(1)));
}

/// What `call` made `read_members` copy: (whole records, single values).
fn copied<T>(call: impl FnOnce() -> T) -> ((usize, usize), T) {
    MEMBERS_COPIED.set((0, 0));
    let answer = call();
    (MEMBERS_COPIED.get(), answer)
}

#[test]
fn a_listing_copies_only_the_values_it_keeps() {
    let dir = tempfile::tempdir().expect("dir");
    let stores: [(Arc<dyn Store>, bool); 2] =
        [(Arc::new(filled(4).0), true), (Arc::new(FsStore::open(dir.path()).expect("fs")), false)];
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    for (store, shares) in stores {
        for i in 0..4 {
            store.put_attrs(&format!("p/{i:02}"), &record(i)).expect("put");
        }
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let of = |shared: (usize, usize)| if shares { shared } else { (4, 0) };
        let list = |mask: &[&str], filter| {
            let mask: BTreeSet<String> = mask.iter().map(|m| (*m).to_string()).collect();
            let (cost, page) = copied(|| exec.ctx().list_page("p/", filter, &mask, 10, None, &alice, None));
            (cost, page.unwrap_or_else(|_| panic!("a page")).0)
        };

        let (cost, rows) = list(&[], None);
        assert_eq!((cost, rows.len(), rows[0].members), (of((0, 0)), 4, Some(2)), "names alone");
        let (cost, rows) = list(&["title"], None);
        assert_eq!(cost, of((0, 4)), "one short value of each");
        assert_eq!(rows[3].values, Attrs::from([("title".to_string(), json!("t3"))]));
        let (cost, rows) = list(&[], Some(("title", "t2")));
        assert_eq!((cost, rows.len()), (of((0, 4)), 1), "the filter's value of each");

        let (cost, shape) = copied(|| exec.ctx().object_shape_checked("p", &alice).expect("shape"));
        assert_eq!((cost, shape.children.len()), (of((0, 0)), 4), "shape");

        let (cost, page) =
            copied(|| exec.ctx().query_objects(TokenPlane::Query, "p/", None, false, None, 10, None, &alice));
        assert_eq!(cost, of((0, 8)), "every readable value of each");
        assert_eq!(page.unwrap_or_else(|_| panic!("a page")).0.len(), 4);
        for i in 0..4 {
            assert_eq!(store.get_attrs(&format!("p/{i:02}")).expect("get"), record(i), "a listing changed a record");
        }
    }
}
