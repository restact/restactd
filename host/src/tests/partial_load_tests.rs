//! The store contract of a load that names its members (`Want::Only`): each row holds the `$` members and the
//! named ones, says of every other member whether it names the caller, and counts the same size on every store.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use crate::auth::Principal;
use crate::store::{row_parsed_size, sha256_hex, Attrs, FsStore, MemStore, Query, QueryRow, Store, Want};
use crate::tests::grants_tests::{backends, uniq, Backend};
use crate::tests::page_store_tests::breakable;

fn root() -> String {
    let u: String = uniq("pa").chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{}/", u.to_lowercase())
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

fn record(members: &[(&str, Value)]) -> Attrs {
    members.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect()
}

fn load(store: &dyn Store, paths: &[String], names: &BTreeSet<String>, subject: Option<&str>) -> Vec<QueryRow> {
    store.load_rows(paths, Want::Only { names, subject }, usize::MAX, None).expect("load").0
}

/// The matcher rule of ADR-0042 over the whole value; no subject and `anonymous` name nobody.
fn names_caller(value: &Value, subject: Option<&str>) -> bool {
    let p = Principal { subject: subject.filter(|s| *s != "anonymous").map(String::from), ..Default::default() };
    let member = "m".to_string();
    !crate::policy::naming(&p, std::iter::once((&member, value))).is_empty()
}

/// What a row says of `name`: its answer where the value was left out, else the value's.
fn verdict(row: &QueryRow, name: &str, subject: Option<&str>) -> bool {
    match row.left_out.0.get(name) {
        Some(named) => *named,
        None => names_caller(row.attrs.get(name).expect("a name is kept or left out"), subject),
    }
}

/// Only the memory store may keep what nobody asked for.
fn leaves_out(b: &Backend) -> bool {
    b.name != "mem"
}

fn assert_split(at: &str, b: &Backend, row: &QueryRow, whole: &Attrs, asked: &BTreeSet<String>, subject: Option<&str>) {
    let kept: BTreeSet<&String> = row.attrs.keys().collect();
    let left: BTreeSet<&String> = row.left_out.0.keys().collect();
    assert!(kept.is_disjoint(&left), "{at}: a name is both kept and left out");
    assert_eq!(&kept | &left, whole.keys().collect(), "{at}: names");
    for (k, v) in row.attrs.iter() {
        assert_eq!(Some(v), whole.get(k), "{at}: the value of {k}");
    }
    let wanted: BTreeSet<&String> = whole.keys().filter(|k| k.starts_with('$') || asked.contains(*k)).collect();
    assert!(wanted.is_subset(&kept), "{at}: a wanted member is missing: {kept:?}");
    if leaves_out(b) {
        assert_eq!(kept, wanted, "{at}: members nobody asked for were built");
    }
    for (k, named) in &row.left_out.0 {
        assert_eq!(*named, names_caller(&whole[k], subject), "{at}: whether {k} names the caller");
    }
}

#[test]
fn a_load_of_named_members_holds_them_and_every_dollar_member_and_names_the_rest() {
    let whole = record(&[
        ("$owner", json!("alice")),
        ("$policy", json!(r#"{"read":["prop:readers"]}"#)),
        ("$other", json!({"a": [1]})),
        ("readers", json!(["x", "bob"])),
        ("title", json!("t")),
        ("count", json!(3)),
        ("flag", json!(false)),
        ("nothing", Value::Null),
        ("body", json!([[1, 2], {"k": "v"}, "s".repeat(2000)])),
        ("note", json!("bob")),
    ]);
    let all: Vec<&str> = whole.keys().map(String::as_str).collect();
    for b in backends() {
        let p = root();
        let _scratch = b.scratch(&p);
        let paths = [format!("{p}r")];
        b.store.put_attrs(&paths[0], &whole).expect("seed");
        for asked in [set(&[]), set(&["title"]), set(&["body", "nothing", "absent"]), set(&["readers"]), set(&all)] {
            for subject in [None, Some("bob")] {
                let at = format!("{} {asked:?} {subject:?}", b.name);
                let rows = load(&*b.store, &paths, &asked, subject);
                assert_eq!(rows.len(), 1, "{at}");
                assert_split(&at, &b, &rows[0], &whole, &asked, subject);
            }
        }
    }
}

/// `(subject, value, whether the value names it)`.
fn naming_cases() -> Vec<(Option<&'static str>, Value, bool)> {
    let mut many: Vec<Value> = (0..9_999).map(|i| json!(format!("n{i}"))).collect();
    many.push(json!("bob"));
    let bob = Some("bob");
    let accented = "zo\u{eb}-\u{65e5}\u{672c}";
    let escaped = "a\"b\\c\nd/e";
    let mut cases = vec![
        (bob, json!("bob"), true),
        (bob, json!(["x", "bob"]), true),
        (bob, json!(["bob", "bob"]), true),
        (bob, Value::Array(many), true),
        (bob, json!([["bob"]]), false),
        (bob, json!(["x", ["bob"], {"bob": "bob"}]), false),
        (bob, json!([{"bob": 1}]), false),
        (bob, json!({"bob": true}), false),
        (bob, json!({"a": "bob"}), false),
        (bob, json!("Bob"), false),
        (bob, json!("bob "), false),
        (bob, json!(["bobby", "bo"]), false),
        (bob, json!(12), false),
        (bob, json!(true), false),
        (bob, Value::Null, false),
        (bob, json!([null, true, 12]), false),
        (bob, json!([]), false),
        (bob, json!(""), false),
        (Some("5"), json!(5), false),
        (Some("5"), json!([5]), false),
        (Some("5"), json!("5"), true),
        (Some("5"), json!([4, "5"]), true),
        (Some("true"), json!(true), false),
        (Some("null"), Value::Null, false),
        (Some("group:team"), json!("group:team"), true),
        (Some("group:team"), json!(["group:team"]), true),
        (Some("group:team"), json!("team"), false),
        (Some(""), json!(""), true),
        (Some(""), json!(["a", ""]), true),
        (Some(""), json!([]), false),
        (Some(""), Value::Null, false),
        (Some("anonymous"), json!("anonymous"), false),
        (Some("anonymous"), json!(["anonymous"]), false),
        (Some(accented), json!([accented]), true),
        (Some(accented), json!("zoe\u{308}-\u{65e5}\u{672c}"), false),
        (Some(escaped), json!(escaped), true),
        (Some(escaped), json!([escaped]), true),
        (None, json!("bob"), false),
        (None, json!([""]), false),
        // No stored text holds U+0000, so the database must not be asked about it.
        (Some("a\u{0}b"), json!("ab"), false),
        (Some("a\u{0}b"), json!(["a"]), false),
    ];
    cases.sort_by_key(|c| c.0);
    cases
}

#[test]
fn a_left_out_value_says_whether_it_names_the_caller() {
    let cases = naming_cases();
    let whole: Attrs = cases.iter().enumerate().map(|(i, c)| (format!("k{i:02}"), c.1.clone())).collect();
    for b in backends() {
        let p = root();
        let _scratch = b.scratch(&p);
        let paths = [format!("{p}r")];
        b.store.put_attrs(&paths[0], &whole).expect("seed");
        let subjects: BTreeSet<Option<&str>> = cases.iter().map(|c| c.0).collect();
        let mut wrong = Vec::new();
        for subject in subjects {
            let rows = load(&*b.store, &paths, &set(&[]), subject);
            if leaves_out(&b) {
                assert!(rows[0].attrs.is_empty(), "{}: values were built that nobody asked for", b.name);
            }
            for (i, (s, value, want)) in cases.iter().enumerate().filter(|(_, c)| c.0 == subject) {
                let got = verdict(&rows[0], &format!("k{i:02}"), *s);
                if got != *want {
                    let shown: String = value.to_string().chars().take(60).collect();
                    wrong.push(format!("{s:?} in {shown}: {got}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}: {wrong:#?}", b.name);
    }
}

#[test]
fn text_written_with_escapes_in_a_state_file_is_decoded_first() {
    let dir = tempfile::tempdir().expect("dir");
    let store = FsStore::open(dir.path()).expect("open FsStore");
    let paths = ["e/r".to_string()];
    store.put_attrs(&paths[0], &record(&[("a", json!(1))])).expect("seed");
    let file = dir.path().join("state").join(format!("{}.json", sha256_hex(paths[0].as_bytes())));
    let raw = r#"{"\u0024owner":"al\u0069ce","title":"first","\u0074itle":"x","twice":"bob","tw\u0069ce":"eve","one":"\u0062\u006f\u0062",
        "list":["\u0078","b\u006fb"],"slash":["a\/b"],"literal":["b\\u006fb"]}"#;
    std::fs::write(&file, raw).expect("write the record");
    let rows = load(&store, &paths, &set(&["title"]), Some("bob"));
    assert_eq!(*rows[0].attrs, record(&[("$owner", json!("alice")), ("title", json!("x"))]));
    let named: Vec<(&str, bool)> = rows[0].left_out.0.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    assert_eq!(named, [("list", true), ("literal", false), ("one", true), ("slash", false), ("twice", false)]);
    let rows = load(&store, &paths, &set(&["title"]), Some("a/b"));
    assert_eq!(rows[0].left_out.0.get("slash"), Some(&true));
}

/// A store counts what was asked for, and a left-out name with a null value.
#[test]
fn every_store_counts_the_same_bytes_and_ends_a_load_at_the_same_row() {
    let whole = |i: usize| {
        record(&[
            ("$owner", json!("alice")),
            ("title", json!(format!("t{i}"))),
            ("body", Value::Array(vec![json!([1, 2, 3]); 300 + i])),
            ("text", json!("x".repeat(3_000))),
        ])
    };
    for asked in [set(&[]), set(&["title"]), set(&["text"])] {
        let sizes: Vec<usize> = (0..8)
            .map(|i| {
                let mut reduced = whole(i);
                for (k, v) in &mut reduced {
                    if !k.starts_with('$') && !asked.contains(k) {
                        *v = Value::Null;
                    }
                }
                row_parsed_size(&reduced)
            })
            .collect();
        let two = sizes[0] + sizes[1];
        for b in backends() {
            let p = root();
            let _scratch = b.scratch(&p);
            let paths: Vec<String> = (0..8).map(|i| format!("{p}r{i}")).collect();
            for (i, path) in paths.iter().enumerate() {
                b.store.put_attrs(path, &whole(i)).expect("seed");
            }
            for max in [0, two - 1, two, 5 * sizes[0], usize::MAX] {
                let mut held = 0usize;
                let want = sizes.iter().position(|s| {
                    held = held.saturating_add(*s);
                    held > max
                });
                let want = want.map_or(sizes.len(), |at| at + 1);
                let only = Want::Only { names: &asked, subject: Some("bob") };
                let (rows, covered) = b.store.load_rows(&paths, only, max, None).expect("load");
                let got: Vec<&String> = rows.iter().map(|r| &r.path).collect();
                assert_eq!(covered, want, "{} {asked:?} max={max}: covered", b.name);
                assert_eq!(got, paths[..want].iter().collect::<Vec<_>>(), "{} {asked:?} max={max}", b.name);
            }
        }
    }
}

#[test]
fn a_whole_load_and_a_query_leave_nothing_out() {
    for b in backends() {
        let p = root();
        let _scratch = b.scratch(&p);
        let paths = [format!("{p}r")];
        let whole = record(&[("$owner", json!("alice")), ("body", json!([1, [2]])), ("title", json!("t"))]);
        b.store.put_attrs(&paths[0], &whole).expect("seed");
        let loaded = b.store.load_rows(&paths, Want::All, usize::MAX, None).expect("load").0;
        let queried = b.store.query(&Query { prefix: p.clone(), ..Query::default() }).expect("query").0;
        for row in loaded.iter().chain(&queried) {
            assert_eq!(*row.attrs, whole, "{}", b.name);
            assert!(row.left_out.0.is_empty(), "{}", b.name);
        }
        assert_eq!((loaded.len(), queried.len()), (1, 1), "{}", b.name);
    }
}

#[test]
fn a_load_of_named_members_ends_before_a_record_it_cannot_read() {
    let tag = root();
    let asked = set(&["body"]);
    for b in breakable(&tag) {
        let paths: Vec<String> = (0..70).map(|i| format!("{tag}r{i:02}")).collect();
        for path in &paths {
            b.store.put_attrs(path, &record(&[("body", json!("b")), ("other", json!("o"))])).expect("seed");
        }
        for names in [&asked, &BTreeSet::new()] {
            let load = |paths: &[String]| {
                let only = Want::Only { names, subject: Some("bob") };
                let (rows, covered) = b.store.load_rows(paths, only, usize::MAX, None)?;
                Ok::<_, std::io::Error>((rows.len(), covered))
            };
            for bad in [2, 64, 66] {
                let repair = b.spoil(&paths[bad]);
                let at = format!("{} {names:?} bad={bad}", b.name);
                assert_eq!(load(&paths).expect("load"), (bad, bad), "{at}");
                assert!(load(&paths[bad..]).is_err(), "{at}: met first");
                repair();
                assert_eq!(load(&paths).expect("load"), (70, 70), "{at}: repaired");
            }
        }
    }
}

#[test]
fn no_error_of_a_load_holds_a_stored_byte() {
    let dir = tempfile::tempdir().expect("dir");
    let store = FsStore::open(dir.path()).expect("open FsStore");
    let paths = ["e/r".to_string()];
    store.put_attrs(&paths[0], &record(&[("a", json!(1))])).expect("seed");
    let file = dir.path().join("state").join(format!("{}.json", sha256_hex(paths[0].as_bytes())));
    let damaged = [
        r#""kumquat""#,
        r#"["kumquat"]"#,
        r#"{"a":1,"body":["kumquat",}"#,
        r#"{"a":1,"body":"kumquat"#,
        r#"{"body":"kumquat\q","a":1}"#,
        r#"{"a":1,"body":["kumquat"]} "kumquat""#,
    ];
    for raw in damaged {
        std::fs::write(&file, raw).expect("damage");
        for asked in [set(&[]), set(&["a"]), set(&["body"])] {
            let only = Want::Only { names: &asked, subject: Some("bob") };
            let err = store.load_rows(&paths, only, usize::MAX, None).expect_err(raw);
            assert!(!err.to_string().contains("kumquat"), "{raw}: {err}");
        }
    }
}

#[test]
fn the_memory_store_shares_its_record_with_a_load_of_named_members() {
    let store = MemStore::new();
    let paths = ["m/r".to_string()];
    store.put_attrs(&paths[0], &record(&[("body", json!([1])), ("title", json!("t"))])).expect("seed");
    let whole = store.load_rows(&paths, Want::All, usize::MAX, None).expect("load").0;
    let before = store.records_copied();
    let rows = load(&store, &paths, &set(&["title"]), Some("bob"));
    let body = |r: &QueryRow| r.attrs.get("body").map(std::ptr::from_ref::<Value>);
    assert_eq!(body(&rows[0]), body(&whole[0]), "the record was copied");
    assert_eq!(store.records_copied() - before, 0);
}

#[test]
fn keys_in_property_order_do_not_depend_on_the_other_members() {
    for b in backends() {
        let p = root();
        let _scratch = b.scratch(&p);
        for (i, k) in ["c", "a", "b", "d"].into_iter().enumerate() {
            let kind = if i == 3 { "other" } else { "row" };
            let r = record(&[("k", json!(k)), ("kind", json!(kind)), ("body", Value::Array(vec![json!([i]); 500]))]);
            b.store.put_attrs(&format!("{p}r{i}"), &r).expect("seed");
        }
        let q = Query {
            prefix: p.clone(),
            order_by: Some("k".into()),
            predicate: Some(("kind".into(), "row".into())),
            ..Query::default()
        };
        let (keys, next) = b.store.page_keys(&q).expect("keys");
        let got: Vec<(&str, &str)> = keys.iter().map(|k| (&k.path[p.len()..], k.value.as_str())).collect();
        assert_eq!((got, next), (vec![("r1", "a"), ("r2", "b"), ("r0", "c")], None), "{}", b.name);
    }
}

#[test]
fn keys_in_property_order_build_only_the_order_and_filter_members() {
    let rows = 4;
    let seed = |store: &dyn Store| {
        for i in 0..rows {
            let r = record(&[
                ("$owner", json!("alice")),
                ("k", json!(format!("{i}{}", "x".repeat(400)))),
                ("kind", json!("row")),
                ("body", json!([1, [2]])),
                ("other", json!("o")),
            ]);
            store.put_attrs(&format!("e/r{i}"), &r).expect("seed");
        }
    };
    let ordered = Query { prefix: "e/".into(), order_by: Some("k".into()), limit: rows - 1, ..Query::default() };
    let filtered = Query { predicate: Some(("kind".into(), "row".into())), ..ordered.clone() };

    let mem = MemStore::new();
    seed(&mem);
    let copied = mem.records_copied();
    assert_eq!(mem.page_keys(&filtered).expect("keys").0.len(), rows - 1);
    assert_eq!(mem.records_copied(), copied, "the memory store copied a record");

    let dir = tempfile::tempdir().expect("dir");
    let fs = FsStore::open(dir.path()).expect("open FsStore");
    seed(&fs);
    for (q, each) in [(ordered, 1), (filtered, 2)] {
        let (reads, built) = (fs.read_calls(), fs.values_built());
        assert_eq!(fs.page_keys(&q).expect("keys").0.len(), rows - 1);
        let reads = fs.read_calls() - reads;
        assert!(reads >= rows, "every record of the prefix is read");
        assert_eq!(fs.values_built() - built, reads * each, "filter {:?}", q.predicate);
    }
}
