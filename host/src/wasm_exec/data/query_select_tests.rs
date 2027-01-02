//! The selected-properties form of the verb-tier query (feature `verb-object-query-select`, ADR-0071): the
//! selection says what a row carries, never which rows a page can hold, only how many fit.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Value};

use super::super::rest_act::plugin::object::{Host as _, PropertyValue, QueryCursor, QueryPage};
use super::super::store_read_fault_tests::frame;
use super::*;
use crate::policy::{PropAcl, Subject};
use crate::store::{Attrs, QueryObject, Store};
use crate::tests::grants_tests::{backends, uniq};

const KIB: usize = 1024;
const WIDE: usize = 64 << 20;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn root(tail: char) -> String {
    let u: String = uniq("qs").chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{}{tail}", u.to_lowercase())
}

fn executor(store: Arc<dyn Store>) -> Arc<WasmtimeExecutor> {
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_policy_inheritance(true);
    Arc::new(exec)
}

/// A record anyone reads, so a cell is about the property rules and not the object's.
fn put(exec: &WasmtimeExecutor, path: &str, owner: &str, members: &[(&str, &str)]) {
    let mut a = Attrs::new();
    a.insert("$owner".into(), json!(owner));
    a.insert("$policy".into(), json!(PUBLIC_READ));
    for (k, v) in members {
        a.insert((*k).to_string(), json!(v));
    }
    exec.ctx.store.put_attrs(path, &a).expect("seed");
}

fn declare(exec: &WasmtimeExecutor, root: &str, name: &str, read: Subject, inherit: bool, default: Option<Value>) {
    let prop = PropertyDef {
        name: name.to_string(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        max_bytes: None,
        inherit,
        default,
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    };
    let dv = DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        http: None,
        sha256: "deadbeef".into(),
        kind: VerbKind::Function,
        limits: Limits::default(),
        imports: vec![],
        allowed_calls: Default::default(),
        action_calls: Default::default(),
        policy: Policy::default_for("alice"),
        granted_compose: false,
        granted_data: true,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: vec![prop.into()],
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    };
    exec.ctx.registry.insert(&format!("{root}/"), &format!("decl-{name}"), dv);
}

fn sel(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

/// A row as a page carries it, its path relative to the root.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    path: String,
    properties: BTreeMap<String, Value>,
    order_value: String,
    order_rank: String,
}

fn row(root: &str, o: &QueryObject) -> Row {
    Row {
        path: o.path[root.len()..].to_string(),
        properties: o.readable.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        // In path order the order value is the path, root and all.
        order_value: o.order_value.strip_prefix(root).unwrap_or(&o.order_value).to_string(),
        order_rank: format!("{:?}", o.order_rank),
    }
}

/// The row as the selected form must return it.
fn only(mut r: Row, names: &BTreeSet<String>) -> Row {
    r.properties.retain(|k, _| names.contains(k));
    r
}

#[derive(Clone, Copy)]
struct Ask {
    order: Option<&'static str>,
    descending: bool,
    predicate: Option<(&'static str, &'static str)>,
    limit: u32,
    who: &'static str,
    page_bytes: usize,
}

const ASK: Ask = Ask { order: None, descending: false, predicate: None, limit: 50, who: "bob", page_bytes: WIDE };

/// One page of `query` (no selection) or of `query-select`.
fn page(
    exec: &WasmtimeExecutor,
    root: &str,
    a: Ask,
    select: Option<&BTreeSet<String>>,
    token: Option<&str>,
) -> (Vec<Row>, Option<String>) {
    let prefix = format!("{root}/");
    let (p, who) = (a.predicate, who(a.who));
    let (rows, next) = match select {
        None => exec.ctx.verb_query(&prefix, a.order, a.descending, p, a.limit, token, &who, None, a.page_bytes),
        Some(s) => {
            exec.ctx.verb_query_select(&prefix, a.order, a.descending, p, a.limit, token, &who, None, a.page_bytes, s)
        }
    }
    .expect("page");
    (rows.iter().map(|o| row(root, o)).collect(), next)
}

fn walk(exec: &WasmtimeExecutor, root: &str, a: Ask, select: Option<&BTreeSet<String>>) -> Vec<Vec<Row>> {
    let mut pages = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..100 {
        let (rows, next) = page(exec, root, a, select, token.as_deref());
        pages.push(rows);
        token = next;
        if token.is_none() {
            return pages;
        }
    }
    panic!("the walk did not end");
}

fn flat(w: &[Vec<Row>]) -> Vec<Row> {
    w.iter().flatten().cloned().collect()
}

fn sizes(w: &[Vec<Row>]) -> Vec<usize> {
    w.iter().map(Vec::len).collect()
}

/// Nine rows of bob's. `k` orders them unlike their paths and `flag` is "y" on the five even ones. A `k` read by
/// its owner only is the column whose ordering goes through the placed page loop.
fn seed_nine(exec: &WasmtimeExecutor, tail: char, k_read: Subject) -> String {
    let r = root(tail);
    declare(exec, &r, "k", k_read, false, None);
    for i in 0..9 {
        let (k, v) = (format!("{}", (i * 4) % 9), format!("v{i}"));
        let flag = if i % 2 == 0 { "y" } else { "n" };
        put(exec, &format!("{r}/r{i:02}"), "bob", &[("k", &k), ("flag", flag), ("v", &v)]);
    }
    r
}

/// The three page-loop cases: path order, a property order, and a placed property order.
fn columns() -> [(&'static str, Option<&'static str>, Subject); 3] {
    [("path", None, Subject::Public), ("plain", Some("k"), Subject::Public), ("placed", Some("k"), Subject::Owner)]
}

#[test]
fn a_selection_changes_no_row_order_or_page_end() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, order, read) in columns() {
            let r = seed_nine(&exec, 's', read);
            for descending in [false, true] {
                for predicate in [None, Some(("flag", "y"))] {
                    let ask = Ask { order, descending, predicate, limit: 2, ..ASK };
                    let whole = walk(&exec, &r, ask, None);
                    assert!(whole.len() > 1, "control: more than one page: {whole:?}");
                    assert!(whole[0][0].properties.contains_key("v"), "control: query carries the values");
                    for names in [sel(&[]), sel(&["v"]), sel(&["flag", "k", "v"]), sel(&["nope"])] {
                        let want: Vec<Vec<Row>> =
                            whole.iter().map(|p| p.iter().map(|o| only(o.clone(), &names)).collect()).collect();
                        let at = format!("{} {column} desc={descending} {predicate:?} {names:?}", b.name);
                        assert_eq!(walk(&exec, &r, ask, Some(&names)), want, "{at}");
                    }
                }
            }
        }
    }
}

#[test]
fn order_by_and_predicate_work_on_names_that_are_not_selected() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, order, read) in columns() {
            let r = seed_nine(&exec, 'u', read);
            for descending in [false, true] {
                let at = format!("{} {column} desc={descending}", b.name);
                let ask = Ask { order, descending, predicate: Some(("flag", "y")), limit: 2, ..ASK };
                let got = flat(&walk(&exec, &r, ask, Some(&sel(&["v"]))));
                // `k` is (i * 4) % 9: 0, 8, 7, 6, 5 on the even rows.
                let mut want = match order {
                    None => vec!["/r00", "/r02", "/r04", "/r06", "/r08"],
                    Some(_) => vec!["/r00", "/r08", "/r06", "/r04", "/r02"],
                };
                if descending {
                    want.reverse();
                }
                assert_eq!(got.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(), want, "{at}");
                for o in &got {
                    assert_eq!(o.properties.keys().collect::<Vec<_>>(), ["v"], "{at}: {o:?}");
                }
                if order.is_some() {
                    let mut values: Vec<&str> = got.iter().map(|o| o.order_value.as_str()).collect();
                    if descending {
                        values.reverse();
                    }
                    assert_eq!(values, ["0", "5", "6", "7", "8"], "{at}: the unselected order value is returned");
                }
            }
        }
    }
}

/// Two one-row trees that differ only in whether `sec`, which only the owner reads, is set.
#[test]
fn an_unreadable_name_and_an_unset_one_give_equal_rows() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let (set, unset) = (root('h'), root('n'));
        for r in [&set, &unset] {
            declare(&exec, r, "sec", Subject::Owner, false, None);
        }
        put(&exec, &format!("{set}/x"), "alice", &[("v", "1"), ("sec", "s3")]);
        put(&exec, &format!("{unset}/x"), "alice", &[("v", "1")]);
        let names = sel(&["sec", "v"]);
        let as_owner = page(&exec, &set, Ask { who: "alice", ..ASK }, Some(&names), None).0;
        assert_eq!(as_owner[0].properties.get("sec"), Some(&json!("s3")), "control: the owner reads it");
        let (with, without) =
            (page(&exec, &set, ASK, Some(&names), None), page(&exec, &unset, ASK, Some(&names), None));
        assert_eq!(format!("{:?}", with.0), format!("{:?}", without.0), "{}", b.name);
        assert_eq!(with.0[0].properties.keys().collect::<Vec<_>>(), ["v"], "{}", b.name);
        // A hidden order name orders as it does in `query`.
        for descending in [false, true] {
            let ask = Ask { order: Some("sec"), descending, ..ASK };
            let whole = flat(&walk(&exec, &set, ask, None));
            let got = flat(&walk(&exec, &set, ask, Some(&names)));
            let want: Vec<Row> = whole.into_iter().map(|o| only(o, &names)).collect();
            assert_eq!(got, want, "{} desc={descending}", b.name);
            assert!(!format!("{got:?}").contains("s3"), "{}: the hidden value left the host: {got:?}", b.name);
        }
    }
}

#[test]
fn a_reserved_name_is_left_out() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('d');
        put(&exec, &format!("{r}/x"), "alice", &[("v", "1")]);
        for who in ["bob", "alice"] {
            let got = page(&exec, &r, Ask { who, ..ASK }, Some(&sel(&["$owner", "$policy", "v"])), None).0;
            assert_eq!(got.len(), 1, "{} {who}", b.name);
            assert_eq!(got[0].properties.keys().collect::<Vec<_>>(), ["v"], "{} {who}", b.name);
        }
    }
}

#[test]
fn an_empty_selection_gives_paths_and_order_values_only() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, order, read) in columns() {
            let r = seed_nine(&exec, 'e', read);
            let got = flat(&walk(&exec, &r, Ask { order, limit: 4, ..ASK }, Some(&sel(&[]))));
            assert_eq!(got.len(), 9, "{} {column}", b.name);
            for o in &got {
                assert!(o.properties.is_empty(), "{} {column}: {o:?}", b.name);
                assert!(!o.order_value.is_empty(), "{} {column}: {o:?}", b.name);
            }
        }
    }
}

#[test]
fn an_inherited_and_a_default_value_are_returned_only_when_selected() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('i');
        declare(&exec, &r, "up", Subject::Public, true, None);
        declare(&exec, &r, "def", Subject::Public, true, Some(json!("dflt")));
        put(&exec, &format!("{r}/p"), "alice", &[("up", "from-parent")]);
        put(&exec, &format!("{r}/p/x"), "alice", &[("v", "1")]);
        let under = format!("{r}/p");
        let carried = |names: Option<&BTreeSet<String>>| page(&exec, &under, ASK, names, None).0[0].properties.clone();
        let whole = carried(None);
        assert_eq!(
            (whole.get("up"), whole.get("def")),
            (Some(&json!("from-parent")), Some(&json!("dflt"))),
            "{}: control: query carries both",
            b.name
        );
        let both = carried(Some(&sel(&["up", "def"])));
        assert_eq!(
            both.into_iter().collect::<Vec<_>>(),
            [("def".to_string(), json!("dflt")), ("up".to_string(), json!("from-parent"))],
            "{}",
            b.name
        );
        assert_eq!(carried(Some(&sel(&["v"]))).keys().collect::<Vec<_>>(), ["v"], "{}", b.name);
    }
}

#[test]
fn a_cursor_is_not_bound_to_the_selection() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, order, read) in columns() {
            let r = seed_nine(&exec, 'c', read);
            for descending in [false, true] {
                let at = format!("{} {column} desc={descending}", b.name);
                let ask = Ask { order, descending, limit: 2, ..ASK };
                let whole = walk(&exec, &r, ask, None);
                let (v, flag) = (sel(&["v"]), sel(&["flag"]));
                for (from, to) in [(Some(&v), Some(&flag)), (None, Some(&flag)), (Some(&v), None)] {
                    let token = page(&exec, &r, ask, from, None).1.expect("a second page");
                    let got = page(&exec, &r, ask, to, Some(&token)).0;
                    let want: Vec<Row> = match to {
                        Some(names) => whole[1].iter().map(|o| only(o.clone(), names)).collect(),
                        None => whole[1].clone(),
                    };
                    assert_eq!(got, want, "{at} {from:?} then {to:?}");
                }
            }
        }
    }
}

/// Eight rows of bob's. `s` is small, `big` is 10 KiB and `o` is a 10 KiB value that orders them.
fn seed_heavy(exec: &WasmtimeExecutor, tail: char, o_read: Subject) -> String {
    let r = root(tail);
    declare(exec, &r, "o", o_read, false, None);
    let big = "b".repeat(10 * KIB);
    for i in 0..8 {
        let o = format!("{i:02}{big}");
        put(exec, &format!("{r}/r{i:02}"), "bob", &[("s", "x"), ("big", &big), ("o", &o)]);
    }
    r
}

#[test]
fn the_page_limit_weighs_what_the_row_carries() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, o_read) in [("plain", Subject::Public), ("placed", Subject::Owner)] {
            let r = seed_heavy(&exec, 'w', o_read);
            let tight = Ask { page_bytes: 25 * KIB, ..ASK };
            for descending in [false, true] {
                let at = format!("{} {column} desc={descending}", b.name);
                let by_path = Ask { descending, ..tight };
                assert!(walk(&exec, &r, by_path, None).len() >= 4, "{at}: control: whole rows fill pages");
                assert_eq!(sizes(&walk(&exec, &r, by_path, Some(&sel(&["s"])))), [8], "{at}: unselected values");
                assert_eq!(sizes(&walk(&exec, &r, by_path, Some(&sel(&["big"])))), [2; 4], "{at}: selected");
                // The row carries its order value, selected or not.
                let by_o = Ask { order: Some("o"), ..by_path };
                assert_eq!(sizes(&walk(&exec, &r, by_o, Some(&sel(&["s"])))), [2; 4], "{at}: order value");
            }
        }
    }
}

#[test]
fn an_unselected_oversized_value_does_not_end_a_page() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, order, read) in columns() {
            let r = seed_nine(&exec, 'o', read);
            put(&exec, &format!("{r}/r03"), "bob", &[("k", "3"), ("v", "v3"), ("big", &"b".repeat(100 * KIB))]);
            let ask = Ask { order, page_bytes: 8 * KIB, ..ASK };
            assert!(walk(&exec, &r, ask, None).len() > 1, "{} {column}: control: the whole row ends a page", b.name);
            assert_eq!(sizes(&walk(&exec, &r, ask, Some(&sel(&["v"])))), [9], "{} {column}", b.name);
        }
    }
}

/// The page limit of `page_limit_tests`, for an array or object order value that is not selected: it is measured
/// before the row drops it.
#[test]
fn an_unselected_array_or_object_order_value_counts_toward_the_page_end() {
    let object = (0..200).map(|i| (format!("m{i:03}"), json!([]))).collect::<serde_json::Map<_, _>>();
    for b in backends() {
        let exec = executor(b.store.clone());
        for value in [Value::Array(vec![json!([]); 1024]), Value::Object(object.clone())] {
            for (column, read) in [("plain", Subject::Public), ("placed", Subject::Owner)] {
                let r = root('a');
                declare(&exec, &r, "k", read, false, None);
                for i in 0..8 {
                    let mut a = Attrs::new();
                    a.insert("$owner".into(), json!("bob"));
                    a.insert("k".into(), value.clone());
                    a.insert("v".into(), json!("x"));
                    exec.ctx.store.put_attrs(&format!("{r}/r{i:02}"), &a).expect("seed");
                }
                let v = sel(&["v"]);
                let prefix = format!("{r}/");
                let first = exec
                    .ctx
                    .verb_query_select(&prefix, Some("k"), false, None, 1, None, &who("bob"), None, WIDE, &v)
                    .expect("page")
                    .0;
                let map: serde_json::Map<String, Value> =
                    first[0].readable.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                assert_eq!(map.keys().collect::<Vec<_>>(), ["v"], "control: the order value is not carried");
                let order: Value = serde_json::from_str(&first[0].order_value).expect("a JSON order value");
                let weight = crate::strict_json::parsed_size(&Value::Object(map))
                    + first[0].path.len()
                    + crate::strict_json::parsed_size(&order);
                for descending in [false, true] {
                    let at = format!("{} {column} desc={descending} object={}", b.name, value.is_object());
                    // Exactly two rows fit; without the order value's weight all eight would.
                    let ask = Ask { order: Some("k"), descending, page_bytes: 2 * weight, ..ASK };
                    assert_eq!(sizes(&walk(&exec, &r, ask, Some(&v))), [2; 4], "{at}");
                }
            }
        }
    }
}

#[test]
fn a_predicate_on_an_unreadable_name_matches_no_row() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('p');
        declare(&exec, &r, "sec", Subject::Owner, false, None);
        for name in ["x", "y"] {
            put(&exec, &format!("{r}/{name}"), "alice", &[("v", "1"), ("sec", "s3")]);
        }
        for names in [sel(&["sec", "v"]), sel(&["v"])] {
            let ask = Ask { predicate: Some(("sec", "s3")), limit: 1, ..ASK };
            let (rows, next) = page(&exec, &r, ask, Some(&names), None);
            assert_eq!((rows, next), (Vec::new(), None), "{} {names:?}", b.name);
            let (rows, _) = page(&exec, &r, Ask { predicate: None, ..ask }, Some(&names), None);
            assert_eq!(rows.len(), 1, "{} {names:?}: control: the rows are readable without it", b.name);
            let (rows, _) = page(&exec, &r, Ask { who: "alice", ..ask }, Some(&names), None);
            assert_eq!(rows.len(), 1, "{} {names:?}: control: the owner's predicate matches", b.name);
        }
    }
}

/// A placed column over rows of two owners: `bob` sees the order value of his own only.
#[test]
fn readable_and_hidden_order_values_page_as_in_query() {
    for b in backends() {
        let exec = executor(b.store.clone());
        let r = root('m');
        declare(&exec, &r, "k", Subject::Owner, false, None);
        for i in 0..9 {
            let owner = if i % 3 == 0 { "alice" } else { "bob" };
            put(&exec, &format!("{r}/r{i:02}"), owner, &[("k", &format!("{}", (i * 4) % 9)), ("v", "1")]);
        }
        for descending in [false, true] {
            let ask = Ask { order: Some("k"), descending, limit: 2, ..ASK };
            let whole = walk(&exec, &r, ask, None);
            let hidden = flat(&whole).iter().filter(|o| o.order_value.is_empty()).count();
            assert_eq!((hidden, flat(&whole).len()), (3, 9), "{} desc={descending}: control", b.name);
            let names = sel(&["v"]);
            let want: Vec<Vec<Row>> =
                whole.iter().map(|p| p.iter().map(|o| only(o.clone(), &names)).collect()).collect();
            assert_eq!(walk(&exec, &r, ask, Some(&names)), want, "{} desc={descending}", b.name);
        }
    }
}

#[test]
fn one_name_as_filter_and_order_is_carried_only_when_selected() {
    for b in backends() {
        let exec = executor(b.store.clone());
        for (column, read) in [("plain", Subject::Public), ("placed", Subject::Owner)] {
            let r = root('f');
            declare(&exec, &r, "k", read, false, None);
            for i in 0..9 {
                put(&exec, &format!("{r}/r{i:02}"), "bob", &[("k", &format!("{}", i % 3)), ("v", "1")]);
            }
            for descending in [false, true] {
                let ask = Ask { order: Some("k"), descending, predicate: Some(("k", "1")), limit: 2, ..ASK };
                let whole = walk(&exec, &r, ask, None);
                assert_eq!((whole.len(), flat(&whole).len()), (2, 3), "{} {column}: control", b.name);
                for names in [sel(&["v"]), sel(&["k", "v"])] {
                    let at = format!("{} {column} desc={descending} {names:?}", b.name);
                    let want: Vec<Vec<Row>> =
                        whole.iter().map(|p| p.iter().map(|o| only(o.clone(), &names)).collect()).collect();
                    assert_eq!(walk(&exec, &r, ask, Some(&names)), want, "{at}");
                }
            }
        }
    }
}

// ---- the binding ----

fn select(
    st: &mut super::super::HostState,
    prefix: &str,
    cursor: Option<QueryCursor>,
    names: Vec<String>,
) -> wasmtime::Result<QueryPage> {
    st.query_select(prefix.to_string(), None, false, None, 2, cursor, names)
}

/// Each row's path and properties.
fn carried(p: &QueryPage) -> Vec<(String, Vec<String>)> {
    p.objects.iter().map(|o| (o.path.clone(), o.properties.iter().map(|(k, _)| k.clone()).collect())).collect()
}

/// The code of the failure that ends the invocation.
fn ends_with(r: wasmtime::Result<QueryPage>) -> String {
    let e = r.map(|p| carried(&p)).expect_err("the call must end the invocation");
    crate::http_util::invoke_error_parts(super::super::classify_trap_inner(false, e)).1
}

fn bound_fixture() -> (Arc<WasmtimeExecutor>, String) {
    let exec = executor(Arc::new(crate::store::MemStore::new()));
    let r = root('b');
    for i in 0..3 {
        put(&exec, &format!("{r}/r{i}"), "bob", &[("v", "1"), ("w", "2")]);
    }
    (exec, format!("{r}/"))
}

#[test]
fn the_binding_returns_the_selected_names_and_resumes_under_another_selection() {
    let (exec, prefix) = bound_fixture();
    let mut st = frame(&exec, "bob");
    let first = select(&mut st, &format!("/{prefix}"), None, vec!["w".into(), "w".into()]).expect("page");
    let paths = |i: &[usize], name: &str| -> Vec<(String, Vec<String>)> {
        i.iter().map(|i| (format!("{prefix}r{i}"), vec![name.to_string()])).collect()
    };
    assert_eq!(carried(&first), paths(&[0, 1], "w"));
    assert!(matches!(&first.objects[0].order_value, PropertyValue::Text(t) if *t == format!("{prefix}r0")));
    let cursor = first.cursor.expect("a second page");
    assert_eq!(cursor.path, "", "the wire cursor carries no path");
    let second = select(&mut st, &prefix, Some(cursor), vec!["v".into()]).expect("page");
    assert_eq!(carried(&second), paths(&[2], "v"));
    assert!(second.cursor.is_none());
}

#[test]
fn the_binding_leaves_a_reserved_name_out() {
    let exec = executor(Arc::new(crate::store::MemStore::new()));
    let r = root('z');
    put(&exec, &format!("{r}/x"), "bob", &[("$create_time", "2000-01-01T00:00:00Z"), ("v", "1")]);
    let mut st = frame(&exec, "bob");
    let prefix = format!("{r}/");
    let row = |names: &[&str]| vec![(format!("{prefix}x"), names.iter().map(|n| n.to_string()).collect::<Vec<_>>())];
    let whole = st.query(prefix.clone(), None, false, None, 2, None).expect("control");
    assert_eq!(carried(&whole), row(&["$create_time", "v"]), "control: `query` returns it");
    let names = vec!["$create_time".to_string(), "v".to_string()];
    let got = select(&mut st, &prefix, None, names).expect("page");
    assert_eq!(carried(&got), row(&["v"]));
    // A predicate on the reserved name still finds the row and leaves the value out.
    let predicate = Some(("$create_time".to_string(), "2000-01-01T00:00:00Z".to_string()));
    let names = vec!["$create_time".to_string(), "v".to_string()];
    let got = st.query_select(prefix.clone(), None, false, predicate, 2, None, names).expect("page");
    assert_eq!(carried(&got), row(&["v"]));
}

#[test]
fn the_binding_takes_1024_names_and_no_more() {
    let (exec, prefix) = bound_fixture();
    let mut st = frame(&exec, "bob");
    let distinct =
        |n: usize| -> Vec<String> { std::iter::once("v".to_string()).chain((1..n).map(|i| format!("n{i}"))).collect() };
    let full = select(&mut st, &prefix, None, distinct(1024)).expect("1024 names");
    assert_eq!(carried(&full)[0].1, ["v"]);
    let repeated = select(&mut st, &prefix, None, vec!["v".into(); 1024]).expect("1024 repeats");
    assert_eq!(carried(&repeated)[0].1, ["v"]);
    for names in [distinct(1025), vec!["v".into(); 1025]] {
        assert_eq!(ends_with(select(&mut st, &prefix, None, names)), "invalid-input");
    }
}

/// The grant is checked first: without it no argument is judged.
#[test]
fn the_binding_without_the_object_grant_returns_an_empty_page() {
    let (exec, prefix) = bound_fixture();
    let mut st = frame(&exec, "bob");
    assert_eq!(select(&mut st, &prefix, None, vec!["v".into()]).expect("control").objects.len(), 2);
    st.effective.data = false;
    for (prefix, names) in [(prefix.as_str(), 1), (prefix.as_str(), 1025), ("no-trailing-slash", 1)] {
        let got = select(&mut st, prefix, None, vec!["v".into(); names]).expect("an empty page, not a failure");
        assert!(got.objects.is_empty() && got.cursor.is_none(), "{prefix} {names}");
    }
}

#[test]
fn the_binding_refuses_a_prefix_as_query_does() {
    let (exec, prefix) = bound_fixture();
    let mut st = frame(&exec, "bob");
    let bad = prefix.trim_end_matches('/');
    let why = crate::object_list::prefix_refusal(bad).expect("the listing refuses it");
    for r in [st.query(bad.to_string(), None, false, None, 2, None), select(&mut st, bad, None, vec!["v".into()])] {
        let e = r.map(|p| carried(&p)).expect_err("refused");
        match super::super::classify_trap_inner(false, e) {
            InvokeError::Refused { code, detail } => {
                assert_eq!((code.as_str(), detail.as_str()), ("invalid-input", why))
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}
