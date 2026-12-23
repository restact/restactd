//! The two store calls a page is built from: `page_keys` gives the rows of an order without their records, and
//! `load_rows` reads records until their estimates pass a byte limit. Together they answer what `query` answers.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::store::{Attrs, Cursor, Query, QueryRow, Store};
use crate::tests::grants_tests::{backends, uniq};

fn root() -> String {
    let u: String = uniq("ps").chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{}/", u.to_lowercase())
}

fn put(store: &Arc<dyn Store>, path: &str, members: &[(&str, Value)]) {
    let mut a = Attrs::new();
    for (k, v) in members {
        a.insert((*k).to_string(), v.clone());
    }
    store.put_attrs(path, &a).expect("seed");
}

fn query(prefix: &str, order: Option<&str>, descending: bool, limit: usize, cursor: Option<Cursor>) -> Query {
    Query {
        prefix: prefix.to_string(),
        order_by: order.map(str::to_string),
        descending,
        predicate: None,
        limit,
        cursor,
        deadline: None,
    }
}

fn after(order: Option<&str>, row: &QueryRow) -> Cursor {
    let (rank, order_value, path) = Cursor::key_of(order, &row.path, &row.attrs);
    Cursor { order_value, path, rank }
}

/// The rows of one order, `n` keys at a time, their records loaded by path.
fn walk(store: &Arc<dyn Store>, q: &Query, n: usize) -> Vec<QueryRow> {
    let mut cursor = q.cursor.clone();
    let mut rows = Vec::new();
    for _ in 0..200 {
        let q = Query { cursor, limit: n, ..q.clone() };
        let (keys, next) = store.page_keys(&q).expect("keys");
        let paths: Vec<String> = keys.iter().map(|k| k.path.clone()).collect();
        let loaded = store.load_rows(&paths, usize::MAX, None).expect("load");
        assert_eq!(loaded.len(), paths.len(), "no limit, every row");
        rows.extend(loaded);
        cursor = next;
        if cursor.is_none() {
            return rows;
        }
    }
    panic!("the walk did not end");
}

fn shown(rows: &[QueryRow]) -> Vec<(String, Attrs)> {
    rows.iter().map(|r| (r.path.clone(), r.attrs.clone())).collect()
}

#[test]
fn keys_then_rows_equal_the_whole_query() {
    for b in backends() {
        let p = root();
        let values = [
            Some(json!("b")),
            Some(json!("a")),
            Some(json!("a")),
            Some(json!(10)),
            Some(json!(2)),
            Some(json!(true)),
            Some(json!(false)),
            Some(json!([2])),
            Some(json!([1])),
            Some(json!({"z": 1})),
            None,
            None,
        ];
        for (i, v) in values.iter().enumerate() {
            let kind = json!(if i % 2 == 0 { "even" } else { "odd" });
            let mut members = vec![("kind", kind)];
            if let Some(v) = v {
                members.push(("k", v.clone()));
            }
            put(&b.store, &format!("{p}r{i:02}"), &members);
        }
        for order in [None, Some("k")] {
            for descending in [false, true] {
                for predicate in [None, Some(("kind".to_string(), "even".to_string()))] {
                    let at = format!("{} order={order:?} desc={descending} {predicate:?}", b.name);
                    let mut q = query(&p, order, descending, 0, None);
                    q.predicate = predicate;
                    let whole = b.store.query(&q).expect("query").0;
                    assert!(!whole.is_empty(), "{at}");
                    for n in [1, 3, 0] {
                        assert_eq!(shown(&walk(&b.store, &q, n)), shown(&whole), "{at}: {n} keys at a time");
                    }
                    for (i, row) in whole.iter().enumerate() {
                        let from = Query { cursor: Some(after(order, row)), ..q.clone() };
                        assert_eq!(shown(&walk(&b.store, &from, 4)), shown(&whole[i + 1..]), "{at}: after row {i}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_load_stops_after_the_record_that_crosses_its_limit() {
    for b in backends() {
        let p = root();
        let paths: Vec<String> = (0..8).map(|i| format!("{p}r{i}")).collect();
        for path in &paths {
            put(&b.store, path, &[("body", json!("b".repeat(100 * 1024)))]);
        }
        let load = |paths: &[String], max: usize| -> Vec<String> {
            b.store.load_rows(paths, max, None).expect("load").into_iter().map(|r| r.path).collect()
        };
        assert_eq!(load(&paths, 0), paths[..1], "{}: at least one record", b.name);
        assert_eq!(load(&paths, 1), paths[..1], "{}: at least one record", b.name);
        assert_eq!(load(&paths, 250 * 1024), paths[..3], "{}: the record that crosses is the last", b.name);
        assert_eq!(load(&paths[3..], 250 * 1024), paths[3..6], "{}: the next load goes on", b.name);
        let backwards: Vec<String> = paths.iter().rev().cloned().collect();
        assert_eq!(load(&backwards, usize::MAX), backwards, "{}: in the order asked", b.name);
    }
}

/// A key holds the first 1,024 bytes of a string; the order is still by all of them.
#[test]
fn long_sort_keys_order_by_all_their_bytes() {
    for b in backends() {
        let p = root();
        let s = |n: usize| "s".repeat(n);
        let values = [
            format!("{}b", s(1024)),
            format!("{}a", s(1024)),
            s(1024),
            s(1023),
            format!("{}\u{e9}b", s(1023)),
            format!("{}\u{e9}a", s(1023)),
            format!("{}t", s(1023)),
            format!("{}a", s(3000)),
            format!("{}a", s(3000)),
        ];
        for (i, v) in values.iter().enumerate() {
            put(&b.store, &format!("{p}r{i}"), &[("k", json!(v))]);
        }
        for descending in [false, true] {
            let at = format!("{} desc={descending}", b.name);
            let q = query(&p, Some("k"), descending, 0, None);
            let whole = b.store.query(&q).expect("query").0;
            for n in [1, 2, 4, 0] {
                assert_eq!(shown(&walk(&b.store, &q, n)), shown(&whole), "{at}: {n} keys at a time");
            }
            let (keys, next) = b.store.page_keys(&Query { limit: 3, ..q.clone() }).expect("keys");
            assert_eq!(keys.len(), 3, "{at}");
            let next = next.expect("more rows");
            assert_eq!(next.order_value, after(Some("k"), &whole[2]).order_value, "{at}: the whole key goes on");
        }
    }
}

/// A load that stops at its limit leaves the pooled connection ready for the next statement.
#[cfg(feature = "postgres")]
#[test]
fn the_pool_is_usable_after_a_load_that_stopped_early() {
    let Ok(url) = std::env::var("RESTACT_DATABASE_URL") else {
        eprintln!("SKIP: RESTACT_DATABASE_URL is not set");
        return;
    };
    let store =
        crate::pg::test_support::connect_with_env(&url, &[("RESTACT_PG_POOL_SIZE", "1")]).expect("connect").store;
    let p = root();
    let paths: Vec<String> = (0..300).map(|i| format!("{p}r{i:03}")).collect();
    for path in &paths {
        put(&store, path, &[("body", json!("b".repeat(4096)))]);
    }
    for max in [1, 40_000, 600_000] {
        let first = store.load_rows(&paths, max, None).expect("load");
        assert!(!first.is_empty() && first.len() < paths.len(), "the load stopped early");
        let started = std::time::Instant::now();
        let rest = store.load_rows(&paths[first.len()..], usize::MAX, None).expect("the next load");
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "the next statement waited");
        let got: Vec<&String> = first.iter().chain(&rest).map(|r| &r.path).collect();
        assert_eq!(got, paths.iter().collect::<Vec<_>>(), "no row left over and none lost");
    }
}

/// A load is several statements: 64 paths, then twice as many. After a load that stopped early, the next one
/// starts at twice what that load used.
#[cfg(feature = "postgres")]
#[test]
fn a_load_statement_is_sized_by_what_the_last_load_used() {
    use crate::pg::take_statement_sizes;

    let Ok(url) = std::env::var("RESTACT_DATABASE_URL") else {
        eprintln!("SKIP: RESTACT_DATABASE_URL is not set");
        return;
    };
    let store = crate::pg::test_support::connect_with_env(&url, &[]).expect("connect").store;
    let p = root();
    let paths: Vec<String> = (0..300).map(|i| format!("{p}r{i:03}")).collect();
    for path in &paths {
        put(&store, path, &[("body", json!("b".repeat(4096)))]);
    }
    let load = |max: usize| {
        let n = store.load_rows(&paths, max, None).expect("load").len();
        (n, take_statement_sizes())
    };
    load(usize::MAX);
    assert_eq!(load(usize::MAX), (300, vec![64, 128, 108]));
    let (used, sizes) = load(40_000);
    assert!(used > 1 && used < 32, "stopped in the first statement: {used}");
    assert_eq!(sizes, vec![64]);
    assert_eq!(load(40_000).1, vec![2 * used], "about twice what the last load used");
    assert_eq!(load(usize::MAX).1[0], 2 * used);
    assert_eq!(load(usize::MAX).1[0], 64, "no early stop, the usual start");
}
