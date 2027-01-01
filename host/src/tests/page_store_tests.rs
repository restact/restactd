//! The two store calls a page is built from: `page_keys` gives the rows of an order without their records, and
//! `load_rows` reads records until their estimates pass a byte limit. Together they answer what `query` answers,
//! but for the host's own records, which a page of the whole store leaves out.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::store::{sha256_hex, Attrs, Cursor, FsStore, MemStore, Query, QueryRow, Store, Want};
use crate::tests::fault_store_tests::FaultStore;
#[cfg(feature = "postgres")]
use crate::tests::grants_tests::backends_exclusive_with_spare;
use crate::tests::grants_tests::{backends, backends_own_db, uniq, Backend, Scratch};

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

type Repair = Box<dyn FnOnce()>;
/// Makes the record at a path unreadable.
pub(crate) type Spoil = Arc<dyn Fn(&str) -> Repair + Send + Sync>;

/// A store with a way to make one record unreadable.
pub(crate) struct Breakable {
    pub(crate) name: &'static str,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) spoil: Spoil,
    /// Dropped last, in this order: the rows under the tag, then the database they are in.
    _held: Option<(Scratch, Backend)>,
}

impl Breakable {
    /// Makes the record at `path` unreadable; calling what comes back restores it.
    pub(crate) fn spoil(&self, path: &str) -> Repair {
        (self.spoil)(path)
    }
}

/// Every store, for rows under `tag`: an injected read fault in memory, a damaged record elsewhere.
pub(crate) fn breakable(tag: &str) -> Vec<Breakable> {
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let injected = fault.clone();
    let mem = Breakable {
        name: "mem",
        store: fault,
        spoil: Arc::new(move |path| {
            injected.fail_get_attrs(path);
            let injected = injected.clone();
            Box::new(move || injected.heal())
        }),
        _held: None,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(FsStore::open(dir.path()).expect("open FsStore"));
    let fs = Breakable {
        name: "fs",
        store,
        spoil: Arc::new(move |path| {
            let file = dir.path().join("state").join(format!("{}.json", sha256_hex(path.as_bytes())));
            let was = std::fs::read(&file).expect("the record's file");
            std::fs::write(&file, b"{").expect("damage");
            Box::new(move || std::fs::write(file, was).expect("restore"))
        }),
        _held: None,
    };
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut all = vec![mem, fs];
    #[cfg(feature = "postgres")]
    all.extend(breakable_pg(tag));
    let _ = tag;
    all
}

/// The shared database is held exclusively: a listing of all of it would meet the damaged record.
#[cfg(feature = "postgres")]
fn breakable_pg(tag: &str) -> Option<Breakable> {
    use crate::pg::test_support::{connect_in, node_of};

    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty())?;
    let (all, spare) = backends_exclusive_with_spare(1);
    let backend = all.into_iter().find(|b| b.name == "postgres")?;
    let node = node_of(&connect_in(spare.expect("units for a node"), &url).expect("connect"));
    let set = move |node: &crate::pg::PgBackend, path: String, attrs: String| {
        let pool = node.pool();
        node.block(async move {
            let q = sqlx::query_scalar::<_, String>(
                "UPDATE object_attrs a SET attrs = $2::jsonb FROM object_attrs was \
                 WHERE a.object_path = $1 AND was.object_path = $1 RETURNING was.attrs::text",
            );
            q.bind(path).bind(attrs).fetch_one(&pool).await.map_err(std::io::Error::other)
        })
        .expect("rewrite the record")
    };
    Some(Breakable {
        name: "postgres",
        store: backend.store.clone(),
        spoil: Arc::new(move |path| {
            let was = set(&node, path.to_string(), "\"not an object\"".to_string());
            let (node, path) = (node.clone(), path.to_string());
            Box::new(move || {
                set(&node, path, was);
            })
        }),
        _held: Some((backend.scratch(tag), backend)),
    })
}

/// The rows of one order, `n` keys at a time, their records loaded by path.
fn walk(store: &Arc<dyn Store>, q: &Query, n: usize) -> Vec<QueryRow> {
    let mut cursor = q.cursor.clone();
    let mut rows = Vec::new();
    for _ in 0..200 {
        let q = Query { cursor, limit: n, ..q.clone() };
        let (keys, next) = store.page_keys(&q).expect("keys");
        let paths: Vec<String> = keys.iter().map(|k| k.path.clone()).collect();
        let loaded = store.load_rows(&paths, Want::All, usize::MAX, None).expect("load").0;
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
    rows.iter().map(|r| (r.path.clone(), Attrs::clone(&r.attrs))).collect()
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
            b.store.load_rows(paths, Want::All, max, None).expect("load").0.into_iter().map(|r| r.path).collect()
        };
        assert_eq!(load(&paths, 0), paths[..1], "{}: at least one record", b.name);
        assert_eq!(load(&paths, 1), paths[..1], "{}: at least one record", b.name);
        assert_eq!(load(&paths, 250 * 1024), paths[..3], "{}: the record that crosses is the last", b.name);
        assert_eq!(load(&paths[3..], 250 * 1024), paths[3..6], "{}: the next load goes on", b.name);
        let backwards: Vec<String> = paths.iter().rev().cloned().collect();
        assert_eq!(load(&backwards, usize::MAX), backwards, "{}: in the order asked", b.name);
    }
}

#[test]
fn a_load_ends_before_a_record_it_cannot_read() {
    let tag = root();
    for b in breakable(&tag) {
        // Past one PostgreSQL statement, and on its second statement's first path.
        let paths: Vec<String> = (0..70).map(|i| format!("{tag}r{i:02}")).collect();
        for path in &paths {
            put(&b.store, path, &[("body", json!("b"))]);
        }
        let load = |paths: &[String]| {
            let (rows, covered) = b.store.load_rows(paths, Want::All, usize::MAX, None)?;
            Ok::<_, std::io::Error>((rows.into_iter().map(|r| r.path).collect::<Vec<_>>(), covered))
        };
        for bad in [2, 64, 66] {
            let repair = b.spoil(&paths[bad]);
            let at = format!("{} bad={bad}", b.name);
            assert_eq!(load(&paths).expect("load"), (paths[..bad].to_vec(), bad), "{at}");
            assert!(load(&paths[bad..]).is_err(), "{at}: met first");
            let after_none = [format!("{tag}none"), paths[bad].clone()];
            assert_eq!(load(&after_none).expect("load"), (vec![], 1), "{at}: a path with no record counts");
            let past = b.store.load_rows(&paths, Want::All, usize::MAX, Some(std::time::Instant::now()));
            assert_eq!(past.expect_err("past the deadline").kind(), std::io::ErrorKind::TimedOut, "{at}");
            repair();
            assert_eq!(load(&paths).expect("load"), (paths.clone(), 70), "{at}: repaired");
        }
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

/// A verb's page ends where its bytes do, and an array order value counts, so ordering by it halves the page.
#[test]
fn a_verb_page_ends_at_the_same_row_on_every_store() {
    for b in backends() {
        let p = root();
        let value = Value::Array(vec![json!([]); 1024]);
        for i in 0..10 {
            put(&b.store, &format!("{p}r{i:02}"), &[("$owner", json!("alice")), ("k", value.clone())]);
        }
        let exec = crate::wasm_exec::WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let alice = crate::auth::Principal { subject: Some("alice".into()), ..Default::default() };
        for (order, want) in [(None, vec![2; 5]), (Some("k"), vec![1; 10])] {
            let (mut token, mut sizes) = (None::<String>, Vec::new());
            for _ in 0..20 {
                let (rows, next) = exec
                    .ctx()
                    .verb_query(&p, order, false, None, 100, token.as_deref(), &alice, None, 80 * 1024)
                    .expect("page");
                sizes.push(rows.len());
                token = next;
                if token.is_none() {
                    break;
                }
            }
            assert_eq!(sizes, want, "{} order={order:?}: rows per page", b.name);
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
        let first = store.load_rows(&paths, Want::All, max, None).expect("load").0;
        assert!(!first.is_empty() && first.len() < paths.len(), "the load stopped early");
        let started = std::time::Instant::now();
        let rest = store.load_rows(&paths[first.len()..], Want::All, usize::MAX, None).expect("the next load").0;
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "the next statement waited");
        let got: Vec<&String> = first.iter().chain(&rest).map(|r| &r.path).collect();
        assert_eq!(got, paths.iter().collect::<Vec<_>>(), "no row left over and none lost");
    }
}

/// A load is several statements, 64 paths and then twice as many, and keeps nothing for the next load.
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
        let n = store.load_rows(&paths, Want::All, max, None).expect("load").0.len();
        (n, take_statement_sizes())
    };
    assert_eq!(load(usize::MAX), (300, vec![64, 128, 108]));
    let (used, sizes) = load(40_000);
    assert!(used > 1 && used < 32, "stopped in the first statement: {used}");
    assert_eq!(sizes, vec![64]);
    assert_eq!(load(40_000).1, vec![64], "an early stop shortens no later load");
    assert_eq!(load(usize::MAX).1, vec![64, 128, 108]);
}

/// The host's own records, whose paths start with `@`, lie between these objects in path order.
const AROUND: [&str; 7] = ["1/a", "?/a", "?/b", "A", "A/a", "a/a", "z/a"];

fn seed_around(store: &Arc<dyn Store>, hidden: usize) {
    for (i, path) in AROUND.iter().enumerate() {
        put(store, path, &[("$owner", json!("alice")), ("k", json!(i % 3))]);
    }
    for i in 0..hidden {
        put(store, &format!("@replay-floor/gone/{i:04}"), &[("$replay-floor", json!("e:1")), ("k", json!(1))]);
    }
    put(store, "@", &[("k", json!(1))]);
    put(store, "@shared/a", &[("k", json!(1))]);
}

/// The keys of the whole store are its objects', in every order and from every place in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_the_whole_store_holds_no_internal_key() {
    for b in backends_own_db().await {
        seed_around(&b.store, 10);
        for order in [None, Some("k")] {
            for descending in [false, true] {
                let at = format!("{} order={order:?} desc={descending}", b.name);
                let q = query("", order, descending, 0, None);
                let every = b.store.query(&q).expect("query").0;
                assert_eq!(every.len(), AROUND.len() + 12, "{at}: the whole query has them");
                let shows = |rows: &[QueryRow]| -> Vec<String> {
                    rows.iter().map(|r| r.path.clone()).filter(|p| !p.starts_with('@')).collect()
                };
                for n in [1, 2, 3, 6, 7, 0] {
                    let got: Vec<String> = walk(&b.store, &q, n).into_iter().map(|r| r.path).collect();
                    assert_eq!(got, shows(&every), "{at}: {n} keys at a time");
                }
                let ones = Query { predicate: Some(("k".into(), "1".into())), ..q.clone() };
                assert_eq!(walk(&b.store, &ones, 1).len(), 2, "{at}: filtered");
                for (i, row) in every.iter().enumerate() {
                    let from = Query { cursor: Some(after(order, row)), ..q.clone() };
                    let got: Vec<String> = walk(&b.store, &from, 2).into_iter().map(|r| r.path).collect();
                    assert_eq!(got, shows(&every[i + 1..]), "{at}: after {}", row.path);
                }
            }
        }
        let inside = query("@replay-floor/", None, false, 4, None);
        assert_eq!(walk(&b.store, &inside, 4).len(), 10, "{}: the host still pages its own", b.name);
    }
}

/// What was deleted costs a listing nothing: the page is full, and no token tells of records that are not objects.
#[tokio::test(flavor = "multi_thread")]
async fn internal_records_spend_no_part_of_a_listing() {
    for b in backends_own_db().await {
        seed_around(&b.store, 40);
        let exec = crate::wasm_exec::WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let alice = crate::auth::Principal { subject: Some("alice".into()), ..Default::default() };
        let bob = crate::auth::Principal { subject: Some("bob".into()), ..Default::default() };
        for order in [None, Some("k")] {
            for descending in [false, true] {
                let at = format!("{} order={order:?} desc={descending}", b.name);
                let page = |who, filter| {
                    exec.query_objects_capped("", order, descending, filter, 50, None, who, AROUND.len())
                        .expect("a page")
                };
                let (rows, next) = page(&alice, None);
                assert_eq!((rows.len(), next), (AROUND.len(), None), "{at}");
                let (rows, next) = page(&alice, Some(("k", "2")));
                assert_eq!((rows.len(), next), (2, None), "{at}: filtered");
                let (rows, next) = page(&bob, None);
                assert_eq!((rows.len(), next), (0, None), "{at}: a caller who may read none");
            }
        }
    }
}
