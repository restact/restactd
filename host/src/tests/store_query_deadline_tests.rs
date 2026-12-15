//! `Store::query` honours `Query::deadline` on the in-memory and filesystem stores: a deadline
//! already past makes the call return `TimedOut` before it reads one object, for every shape of
//! query, because the whole-prefix scans (property order, a descending first page) are a single
//! store call the executor's per-batch check never sees into. PostgreSQL ignores the field, as its
//! LIMIT and statement timeout bound it. A missing or far deadline changes nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::store::{Attrs, Cursor, FsStore, MemStore, Query, Store};
use crate::tests::grants_tests::backends;

const ROWS: usize = 30;

/// A store with its own `get_attrs` counter, so "read nothing" is observed, not inferred.
struct Counted {
    name: &'static str,
    store: Arc<dyn Store>,
    reads: Box<dyn Fn() -> usize>,
    _dir: Option<tempfile::TempDir>,
}

fn row(i: usize) -> String {
    format!("s/r{i:02}")
}

fn seed(store: &Arc<dyn Store>) {
    let rows: Vec<(String, Attrs)> = (0..ROWS)
        .map(|i| {
            let mut a = Attrs::new();
            a.insert("$owner".into(), json!("alice"));
            a.insert("v".into(), json!(format!("{:02}", ROWS - i)));
            (row(i), a)
        })
        .collect();
    store.put_attrs_batch(&rows).expect("seed");
}

fn counted() -> Vec<Counted> {
    let mem = Arc::new(MemStore::new());
    let m = mem.clone();
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    let f = fs.clone();
    let out = vec![
        Counted { name: "mem", store: mem, reads: Box::new(move || m.read_calls()), _dir: None },
        Counted { name: "fs", store: fs, reads: Box::new(move || f.read_calls()), _dir: Some(dir) },
    ];
    for c in &out {
        seed(&c.store);
    }
    out
}

fn shapes() -> Vec<(&'static str, Query)> {
    let base = || Query { prefix: "s/".to_string(), limit: 10, ..Default::default() };
    let at = |i: usize| Some(Cursor::with_rank(row(i), row(i), 1));
    vec![
        ("property-ordered", Query { order_by: Some("v".into()), ..base() }),
        ("descending, no cursor", Query { descending: true, ..base() }),
        ("ascending resume", Query { cursor: at(5), ..base() }),
        ("ascending, no cursor", base()),
        ("descending resume", Query { descending: true, cursor: at(20), ..base() }),
    ]
}

#[test]
fn store_query_deadline_past_returns_timed_out_before_any_read() {
    for c in counted() {
        for (shape, q) in shapes() {
            let reads = (c.reads)();
            let r = c.store.query(&Query { deadline: Some(Instant::now()), ..q });
            let kind = r.as_ref().err().map(std::io::Error::kind);
            assert_eq!(
                kind,
                Some(ErrorKind::TimedOut),
                "{} / {shape}: want a TimedOut error, got {:?}",
                c.name,
                r.as_ref().map(|p| p.0.len())
            );
            assert_eq!((c.reads)(), reads, "{} / {shape}: an object was read after the deadline passed", c.name);
        }
    }
}

/// No deadline, or one far out, gives the page it always gave, and does read objects (so the cell
/// above is not satisfied by a store that never reads).
#[test]
fn store_query_deadline_none_or_far_changes_nothing() {
    for c in counted() {
        for (shape, q) in shapes() {
            for deadline in [None, Some(Instant::now() + Duration::from_secs(60))] {
                let reads = (c.reads)();
                let (rows, _) = c
                    .store
                    .query(&Query { deadline, ..q.clone() })
                    .unwrap_or_else(|e| panic!("{} / {shape}: {e}", c.name));
                assert!(!rows.is_empty(), "{} / {shape}: an empty page", c.name);
                assert!(
                    (c.reads)() > reads,
                    "{} / {shape}: no object was read, so the cell above proves nothing",
                    c.name
                );
            }
        }
    }
}

/// PostgreSQL ignores the deadline and returns the page.
#[test]
fn store_query_deadline_postgres_ignores_it() {
    for b in backends() {
        if b.name != "postgres" {
            continue;
        }
        let prefix = crate::tests::grants_tests::uniq("sqd");
        let rows: Vec<(String, Attrs)> = (0..5)
            .map(|i| {
                let mut a = Attrs::new();
                a.insert("$owner".into(), json!("alice"));
                (format!("{prefix}/r{i}"), a)
            })
            .collect();
        b.store.put_attrs_batch(&rows).expect("seed");
        let q = Query { prefix: format!("{prefix}/"), limit: 10, deadline: Some(Instant::now()), ..Default::default() };
        let (page, _) = b.store.query(&q).expect("postgres ignores the deadline");
        assert_eq!(page.len(), 5, "postgres returned a short page for a passed deadline");
    }
}
