//! What the reads below a folder cost, and that a change of the folder's rule is met by the very next one.

use std::sync::Arc;

use serde_json::{json, Value};

use super::*;
use crate::page_token::TokenPlane;
use crate::store::{Attrs, FsStore, MemStore, Store};
use crate::tests::grants_tests::{backends, uniq};
use crate::tests::kill_on_drop::SpawnOwned as _;

const FOLDER_MEMBERS: usize = 500;
const OBJECTS: usize = 40;
const READS: [&str; 4] = ["title", "parent", "n", "gone"];

pub(super) fn bob() -> Principal {
    Principal { subject: Some("bob".into()), ..Default::default() }
}

pub(super) fn executor(store: Arc<dyn Store>, inheritance: bool) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_policy_inheritance(inheritance);
    exec
}

pub(super) fn put(exec: &WasmtimeExecutor, path: &str, members: &[(&str, Value)]) {
    let record: Attrs = members.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    exec.ctx.store.put_attrs(path, &record).expect("seed");
}

pub(super) fn large_folder(exec: &WasmtimeExecutor, path: &str, rule: Option<&Value>) {
    let mut record: Attrs = (0..FOLDER_MEMBERS).map(|i| (format!("m{i}"), json!(i))).collect();
    record.insert("$owner".into(), json!("alice"));
    record.insert("team".into(), json!(["bob"]));
    if let Some(rule) = rule {
        record.insert("$policy".into(), json!(rule.to_string()));
    }
    exec.ctx.store.put_attrs(path, &record).expect("seed the folder");
}

pub(super) fn object(exec: &WasmtimeExecutor, path: &str) {
    put(exec, path, &[("$owner", json!("anonymous")), ("title", json!("t")), ("parent", json!("f")), ("n", json!(1))]);
}

/// The rules a large folder can hold with bob still a reader of what is below it.
pub(super) fn rules() -> Vec<Option<Value>> {
    vec![
        None,
        Some(json!({"read": ["owner"]})),
        Some(json!({"inherit": ["read"], "read": ["prop:team"]})),
        Some(json!({"inherit": true, "read": ["prop:team"]})),
    ]
}

/// The members or records that `work` built in `count`, for each rule with inheritance on and off.
fn costs(store: Arc<dyn Store>, count: &dyn Fn() -> usize, work: &dyn Fn(&WasmtimeExecutor)) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for inheritance in [false, true] {
        let exec = executor(store.clone(), inheritance);
        for rule in rules() {
            large_folder(&exec, "f", rule.as_ref());
            let before = count();
            work(&exec);
            found.push((format!("inheritance {inheritance}, {rule:?}"), count() - before));
        }
    }
    found
}

/// Four reads of each object: they cost what the objects hold, and the folder's record once at most.
#[test]
fn reads_below_a_large_folder_do_not_each_read_its_record() {
    let work = |exec: &WasmtimeExecutor| {
        for i in 0..OBJECTS {
            for name in READS {
                let got = exec.ctx.object_get_at(&format!("f/o{i}"), name, &bob());
                assert_eq!(got.is_some(), name != "gone", "f/o{i} {name}");
            }
        }
    };
    let mem = Arc::new(MemStore::new());
    let exec = executor(mem.clone(), false);
    (0..OBJECTS).for_each(|i| object(&exec, &format!("f/o{i}")));
    for (what, copied) in costs(mem.clone(), &|| mem.records_copied(), &work) {
        assert_eq!(copied, OBJECTS * READS.len(), "memory, {what}: whole records copied");
    }

    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(dir.path()).unwrap());
    let exec = executor(fs.clone(), false);
    (0..OBJECTS).for_each(|i| object(&exec, &format!("f/o{i}")));
    for (what, built) in costs(fs.clone(), &|| fs.values_built(), &work) {
        let (own, folder) = (OBJECTS * READS.len() * 4, FOLDER_MEMBERS + 3);
        assert!(built <= own + folder, "files, {what}: {built} members built, the objects hold {own}");
    }
}

/// A row with a parent of its own has every folder above that asked again.
#[test]
fn a_listing_of_rows_with_a_parent_each_does_not_read_the_record_above_for_each() {
    let work = |exec: &WasmtimeExecutor| {
        let page = exec.ctx.query_objects(TokenPlane::Listing, "f/", None, false, None, 200, None, &bob());
        assert_eq!(page.expect("page").0.len(), OBJECTS);
    };
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(dir.path()).unwrap());
    let exec = executor(fs.clone(), false);
    (0..OBJECTS).for_each(|i| object(&exec, &format!("f/d{i}/o")));
    for (what, built) in costs(fs.clone(), &|| fs.values_built(), &work) {
        let (own, folder) = (OBJECTS * 4, FOLDER_MEMBERS + 3);
        assert!(built <= 2 * own + folder, "{what}: {built} members built, the rows hold {own}");
    }
}

/// Each change of the rule above an object decides the next read of it, on every backend.
#[test]
fn a_rule_changed_between_two_reads_decides_the_second() {
    // The folder's rule, and whether bob then reads with inheritance off and on.
    let steps: Vec<(Option<Value>, bool, bool)> = vec![
        (None, true, true),
        (Some(json!({"inherit": ["read"], "read": ["owner"]})), false, false),
        (Some(json!({"inherit": ["read"], "read": ["prop:team"]})), true, true),
        (Some(json!({"inherit": ["read"], "read": ["prop:none"]})), false, false),
        (Some(json!({"inherit": true, "read": ["owner"]})), true, false),
        (Some(json!({"inherit": true, "read": ["prop:team"]})), true, true),
        (Some(json!("no rule at all")), false, false),
        (None, true, true),
    ];
    for b in backends() {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let folder = uniq("rule");
            let path = format!("{folder}/d/o");
            object(&exec, &path);
            for (step, (rule, off, on)) in steps.iter().enumerate() {
                large_folder(&exec, &folder, rule.as_ref());
                let reads = if inheritance { *on } else { *off };
                for _ in 0..2 {
                    let what = format!("{} inheritance {inheritance} step {step}", b.name);
                    assert_eq!(exec.ctx.object_get_at(&path, "title", &bob()).is_some(), reads, "{what}: get-at");
                    let whole = exec.ctx.read_object_checked(&path, &bob()).ok().flatten();
                    assert_eq!(whole.is_some(), reads, "{what}: the object");
                    let page = exec.ctx.query_objects(
                        TokenPlane::Listing,
                        &format!("{folder}/"),
                        None,
                        false,
                        None,
                        10,
                        None,
                        &bob(),
                    );
                    assert_eq!(page.expect("page").0.len(), usize::from(reads), "{what}: a page");
                }
            }
            // The members its rule names change what it decides too.
            large_folder(&exec, &folder, Some(&json!({"inherit": ["read"], "read": ["prop:team"]})));
            assert!(exec.ctx.object_get_at(&path, "title", &bob()).is_some());
            let mut record = exec.ctx.store.get_attrs(&folder).unwrap();
            record.insert("team".into(), json!(["eve"]));
            exec.ctx.store.put_attrs(&folder, &record).unwrap();
            assert!(exec.ctx.object_get_at(&path, "title", &bob()).is_none(), "{} {inheritance}", b.name);
        }
    }
}

/// A read made again because a declaration changed asks for the folder's rule again, also under an open memo.
#[test]
fn a_rule_narrowed_before_a_read_is_made_again_refuses_it() {
    for b in backends() {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let folder = uniq("rule");
            let path = format!("{folder}/d/o");
            object(&exec, &path);
            large_folder(&exec, &folder, Some(&json!({"inherit": ["read"], "read": ["prop:team"]})));
            let _memo = AncestorMemoScope::open();
            let mut reads = Vec::new();
            settle::settle(&exec.ctx.registry, |turn| {
                reads.push(exec.ctx.object_get_at(&path, "title", &bob()).is_some());
                if reads.len() == 1 {
                    large_folder(&exec, &folder, Some(&json!({"inherit": ["read"], "read": ["owner"]})));
                    page_limit_tests::declare(&exec, &folder, "examine", "title", Subject::Public, false);
                }
                turn.check(&path, ["title"]);
            });
            assert_eq!(reads, [true, false], "{} inheritance {inheritance}", b.name);
        }
    }
}

/// A read sends one request for all the folders above, however many, and none where they do not decide.
#[cfg(feature = "postgres")]
#[test]
fn postgres_reads_all_the_folders_above_in_one_request() {
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("rule");
            let trips = |path: &str, who: &Principal| {
                let before = crate::pg::read_trips();
                assert!(exec.ctx.object_get_at(path, "title", who).is_some(), "{path}");
                crate::pg::read_trips() - before
            };
            for (depth, below) in ["o", "a/o", "a/b/c/d/e/o"].iter().enumerate() {
                let path = format!("{top}/{below}");
                object(&exec, &path);
                for rule in rules() {
                    large_folder(&exec, &top, rule.as_ref());
                    // A rule that names a property is not read before the walk is there.
                    let again = depth > 0 && rule.as_ref().is_some_and(|r| r.to_string().contains("prop:"));
                    let asked = 2 + usize::from(again);
                    assert_eq!(trips(&path, &bob()), asked, "depth {depth}, inheritance {inheritance}, {rule:?}");
                }
            }
            if !inheritance {
                let own = format!("{top}/a/b/own");
                let public = json!({"read": ["public"]}).to_string();
                put(&exec, &own, &[("$owner", json!("eve")), ("$policy", json!(public)), ("title", json!("t"))]);
                assert_eq!(trips(&own, &bob()), 1, "its own rule decides");
                let mine = format!("{top}/a/b/mine");
                put(&exec, &mine, &[("$owner", json!("bob")), ("title", json!("t"))]);
                assert_eq!(trips(&mine, &bob()), 1, "its signed-in owner reads");
            }
        }
    }
}

/// The read of a whole object asks for the nearest folder, then for the rest together. A listing's pass over inherited
/// values asks for no folder before it is there.
#[cfg(feature = "postgres")]
#[test]
fn postgres_a_whole_read_asks_for_the_folders_above_the_nearest_in_one_request() {
    let trips = |work: &dyn Fn()| {
        let before = crate::pg::read_trips();
        work();
        crate::pg::read_trips() - before
    };
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("rule");
            let whole = |path: &str| assert!(exec.ctx.read_object_checked(path, &bob()).expect("no fault").is_some());
            for (depth, below) in ["o", "a/o", "a/b/c/d/e/o"].iter().enumerate() {
                let path = format!("{top}/{below}");
                object(&exec, &path);
                for rule in rules() {
                    large_folder(&exec, &top, rule.as_ref());
                    // A rule that names a property is not read before the walk is there.
                    let again = depth > 1 && rule.as_ref().is_some_and(|r| r.to_string().contains("prop:"));
                    let asked = 2 + usize::from(depth > 0) + usize::from(again);
                    assert_eq!(trips(&|| whole(&path)), asked, "depth {depth}, inheritance {inheritance}, {rule:?}");
                }
            }

            let near = json!({"inherit": true, "read": ["public"]}).to_string();
            exec.ctx.store.put_attrs(&format!("{top}/a/b/c/d/e"), &ruled(Some(near))).unwrap();
            let before = crate::pg::rules_asked();
            whole(&format!("{top}/a/b/c/d/e/o"));
            assert_eq!(crate::pg::rules_asked() - before, 1, "the nearest decides, inheritance {inheritance}");

            let rows = uniq("rule");
            put(&exec, &rows, &[("$owner", json!("alice")), ("$policy", json!(hands_down("sub:bob")))]);
            (0..5).for_each(|i| object(&exec, &format!("{rows}/d{i}/e/o")));
            let listed = trips(&|| {
                let prefix = format!("{rows}/");
                let page = exec.ctx.query_objects(TokenPlane::Listing, &prefix, None, false, None, 10, None, &bob());
                assert_eq!(page.expect("page").0.len(), 5);
            });
            assert_eq!(listed, 15, "one for each folder above a row, inheritance {inheritance}");
        }
    }
}

/// The share of a page lasts over all its loads and windows.
#[test]
fn a_page_has_one_share_of_rules_asked_for_ahead() {
    let _memo = AncestorMemoScope::open();
    assert_eq!((0..=MAX_RULES_AHEAD).filter(|_| ancestor_memo_asks_ahead()).count(), MAX_RULES_AHEAD);
    ancestor_memo_clear();
    ancestor_memo_new_window();
    ancestor_memo_drop_held();
    assert!(!ancestor_memo_asks_ahead());
}

/// Every store gives the same page and the same count, whatever the bound. PostgreSQL asks for at most the bound beyond
/// the count.
#[test]
fn a_page_asks_for_a_bounded_number_of_rules_it_does_not_count() {
    for inheritance in [false, true] {
        let mut pages = Vec::new();
        for b in backends() {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("rule");
            let base = format!("{top}/a/b/c");
            for (folder, decides) in [("", false), ("/a", false), ("/a/b", true), ("/a/b/c", false)] {
                let rule = decides.then(|| hands_down("sub:bob"));
                exec.ctx.store.put_attrs(&format!("{top}{folder}"), &ruled(rule)).unwrap();
            }
            for i in 0..5 {
                object(&exec, &format!("{base}/t{i}/o"));
                exec.ctx.store.put_attrs(&format!("{base}/t{i}"), &ruled(Some(hands_down("inherited")))).unwrap();
            }
            for (plane, bound) in [TokenPlane::Listing, TokenPlane::Query].into_iter().flat_map(|p| [(p, 4), (p, 400)])
            {
                let _bound = inherit_test_hooks::RulesAheadOverride::set(bound);
                let _memo = AncestorMemoScope::open();
                #[cfg(feature = "postgres")]
                let before = crate::pg::rules_asked();
                let prefix = format!("{base}/");
                let page = exec.ctx.query_objects(plane, &prefix, None, false, None, 200, None, &bob()).expect("page");
                let paths: Vec<String> = page.0.iter().map(|o| o.path[base.len()..].to_string()).collect();
                let counted = ancestor_memo_misses();
                let what = format!("{} {plane:?}, inheritance {inheritance}, bound {bound}", b.name);
                assert_eq!(paths.len(), 5, "{what}");
                #[cfg(feature = "postgres")]
                if b.name == "postgres" {
                    let asked = crate::pg::rules_asked() - before;
                    assert!(asked <= counted + bound, "{what}: {asked} asked, {counted} counted");
                    // With folder rules on, a page uses all it asks for.
                    assert!(
                        inheritance || bound == 4 || asked > counted + 4,
                        "{what}: {asked} asked, {counted} counted"
                    );
                }
                pages.push((what, paths, counted));
            }
        }
        for (what, paths, counted) in &pages[1..] {
            assert_eq!((paths, counted), (&pages[0].1, &pages[0].2), "{what} and {}", pages[0].0);
        }
    }
}

/// While a value is looked for each record above is read whole, one at a time; the rest are asked for together.
#[cfg(feature = "postgres")]
#[test]
fn postgres_a_whole_read_asks_together_once_no_value_is_looked_for() {
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("rule");
            page_limit_tests::declare(&exec, &top, "examine", "kept", Subject::Public, true);
            let path = format!("{top}/a/b/c/o");
            object(&exec, &path);
            let trips = || {
                let before = crate::pg::read_trips();
                let read = exec.ctx.read_object_checked(&path, &bob()).expect("no fault").expect("readable");
                (crate::pg::read_trips() - before, read.get("kept").cloned())
            };
            assert_eq!(trips(), (5, None), "no folder holds it, inheritance {inheritance}");
            put(&exec, &format!("{top}/a/b/c"), &[("$owner", json!("anonymous")), ("kept", json!("v"))]);
            assert_eq!(trips(), (5, Some(json!("v"))), "a rule above may still refuse it, inheritance {inheritance}");
            let rule = hands_down("public");
            put(&exec, &format!("{top}/a/b/c"), &[("$policy", json!(rule)), ("kept", json!("v"))]);
            // With folder rules on, a farther one may still govern the object.
            let requests = if inheritance { 3 } else { 2 };
            assert_eq!(trips(), (requests, Some(json!("v"))), "the holder's own rule admits it, {inheritance}");
        }
    }
}

fn hands_down(reader: &str) -> String {
    json!({"inherit": ["read"], "read": [reader]}).to_string()
}

/// Runs `change` once, before the read of an object below asks for the record of `folder`.
fn before_asking(exec: &WasmtimeExecutor, folder: &str, change: impl FnOnce(&dyn Store) + Send + 'static) {
    let store = exec.ctx.store.clone();
    let hook = Box::new(move || change(&*store));
    inherit_test_hooks::once_at(inherit_test_hooks::Point::AskAncestor, folder, "", hook);
}

fn ruled(rule: Option<String>) -> Attrs {
    let mut record = Attrs::from([("$owner".to_string(), json!("alice"))]);
    record.extend(rule.map(|rule| ("$policy".to_string(), json!(rule))));
    record
}

/// PostgreSQL answers the rules above as of one moment, so a change made while a read walks up decides the next
/// read. The other stores are asked for each folder on its own.
#[test]
fn a_rule_changed_during_a_whole_read_decides_the_next_read_at_the_latest() {
    for b in backends() {
        for inheritance in [false, true] {
            for (first, then) in [("sub:bob", "sub:eve"), ("sub:eve", "sub:bob")] {
                let exec = executor(b.store.clone(), inheritance);
                let top = uniq("rule");
                let path = format!("{top}/a/b/c/o");
                object(&exec, &path);
                exec.ctx.store.put_attrs(&top, &ruled(Some(hands_down(first)))).unwrap();
                let (folder, rule) = (top.clone(), ruled(Some(hands_down(then))));
                before_asking(&exec, &format!("{top}/a"), move |s| s.put_attrs(&folder, &rule).unwrap());
                let read = || exec.ctx.read_object_checked(&path, &bob()).expect("no fault").is_some();
                let what = format!("{} inheritance {inheritance}, {first} to {then}", b.name);
                let decides = if b.name == "postgres" { first } else { then };
                assert_eq!(read(), decides == "sub:bob", "{what}: the read that was under way");
                assert_eq!(read(), then == "sub:bob", "{what}: the next");
            }
        }
    }
}

/// A rule that moves down between folders asked for together is not missed.
#[cfg(feature = "postgres")]
#[test]
fn postgres_a_rule_moved_down_during_a_whole_read_still_refuses_it() {
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("rule");
            let path = format!("{top}/a/b/c/o");
            object(&exec, &path);
            exec.ctx.store.put_attrs(&top, &ruled(Some(hands_down("sub:eve")))).unwrap();
            let moved = vec![(format!("{top}/a/b"), ruled(Some(hands_down("sub:eve")))), (top.clone(), ruled(None))];
            before_asking(&exec, &format!("{top}/a"), move |s| s.put_attrs_batch(&moved).unwrap());
            for read in ["under way", "next"] {
                let found = exec.ctx.read_object_checked(&path, &bob()).expect("no fault");
                assert!(found.is_none(), "inheritance {inheritance}, the read {read}");
            }
        }
    }
}

/// A list that takes in readers from above is judged by rules read after it, so the folders above are asked again.
#[test]
fn a_whole_read_goes_on_from_the_newest_rules_a_list_was_judged_by() {
    for b in backends() {
        let exec = executor(b.store.clone(), true);
        let top = uniq("rule");
        let path = format!("{top}/a/b/c/o");
        object(&exec, &path);
        exec.ctx.store.put_attrs(&format!("{top}/a/b"), &ruled(Some(hands_down("inherited")))).unwrap();
        exec.ctx.store.put_attrs(&format!("{top}/a"), &ruled(Some(hands_down("sub:bob")))).unwrap();
        let read = || exec.ctx.read_object_checked(&path, &bob()).expect("no fault").is_some();
        assert!(read(), "{}", b.name);
        let anchor = json!({"inherit": true, "read": ["sub:eve"]}).to_string();
        let (folder, rule) = (top.clone(), ruled(Some(anchor)));
        before_asking(&exec, &format!("{top}/a"), move |s| s.put_attrs(&folder, &rule).unwrap());
        assert!(!read(), "{}: the anchor set after the list was judged", b.name);
    }
}

/// Under a memo a walk (here by hand) that meets a newer record does not go back to the rules it was answered before it.
#[test]
fn a_walk_drops_the_rules_read_ahead_of_a_newer_record() {
    for b in backends() {
        let exec = executor(b.store.clone(), true);
        let top = uniq("rule");
        let [near, far] = [format!("{top}/a"), top.clone()];
        let set = |reader: &str| {
            for folder in [&near, &far] {
                exec.ctx.store.put_attrs(folder, &ruled(Some(hands_down(reader)))).unwrap();
            }
        };
        set("sub:bob");
        let _memo = AncestorMemoScope::open();
        let below = format!("{top}/a/b");
        let need = Need::Holder(&["$policy"]);
        let (mut floor, mut ahead) = (Floor::default(), Ahead::default());
        exec.ctx.ancestor_of(&below, &mut floor, need, &mut ahead, &|| vec![near.clone(), far.clone()]).unwrap();
        set("sub:eve");
        exec.ctx.ancestor(&near, &mut ancestor_memo_floor(&below), need).unwrap();
        for folder in [&near, &far] {
            let found = exec.ctx.ancestor_of(folder, &mut floor, need, &mut ahead, &Vec::new).unwrap();
            let rule = found.record.as_deref().and_then(|r| r.str_of("$policy").map(String::from));
            assert_eq!(rule, Some(hands_down("sub:eve")), "{} {folder}", b.name);
        }
    }
}

/// A farther folder that cannot be read fails the read of a whole object only where the walk gets to it.
#[test]
fn a_damaged_folder_refuses_a_whole_read_unless_a_nearer_rule_decides() {
    for inheritance in [false, true] {
        let top = uniq("rule");
        for b in crate::tests::page_store_tests::breakable(&top) {
            let exec = executor(b.store.clone(), inheritance);
            let (far, near) = (format!("{top}/f"), format!("{top}/f/n"));
            object(&exec, &format!("{near}/o"));
            exec.ctx.store.put_attrs(&far, &ruled(None)).unwrap();
            let anchor = json!({"inherit": true, "read": ["public"]}).to_string();
            for (rule, decides) in [(None, false), (Some(anchor), true)] {
                exec.ctx.store.put_attrs(&near, &ruled(rule)).unwrap();
                let mend = b.spoil(&far);
                let read = exec.ctx.read_object_checked(&format!("{near}/o"), &bob());
                mend();
                let what = format!("{} inheritance {inheritance}, a nearer rule: {decides}", b.name);
                if decides {
                    assert!(read.expect("no fault").is_some(), "{what}");
                } else {
                    assert!(matches!(read, Err(InvokeError::Unavailable(_))), "{what}");
                }
            }
        }
    }
}

/// A read takes no more whole records for their rules than one that asks for each record on its own.
#[cfg(feature = "postgres")]
#[test]
fn postgres_reads_no_folder_whole_before_the_walk_is_there() {
    let whole = |exec: &WasmtimeExecutor, path: &str| {
        let before = crate::pg::whole_rules();
        assert!(exec.ctx.object_get_at(path, "title", &bob()).is_some(), "{path}");
        crate::pg::whole_rules() - before
    };
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let near = uniq("rule");
            object(&exec, &format!("{near}/a/o"));
            large_folder(&exec, &near, Some(&json!({"read": ["prop:team"]})));
            large_folder(&exec, &format!("{near}/a"), Some(&json!({"inherit": true, "read": ["public"]})));
            // With inheritance off this rule hands nothing down, and the object is public.
            assert_eq!(whole(&exec, &format!("{near}/a/o")), 0, "a nearer rule decides, inheritance {inheritance}");

            let chain = uniq("rule");
            object(&exec, &format!("{chain}/a/b/c/o"));
            for folder in ["", "/a", "/a/b", "/a/b/c"] {
                let rule = json!({"inherit": ["read"], "read": ["inherited", "prop:none"]});
                large_folder(&exec, &format!("{chain}{folder}"), Some(&rule));
            }
            large_folder(&exec, &chain, Some(&json!({"inherit": ["read"], "read": ["prop:team"]})));
            let path = format!("{chain}/a/b/c/o");
            // This store has only the default `get_rules`, so each record above is one trip.
            let single = executor(crate::tests::fault_store_tests::FaultStore::new(b.store.clone()), inheritance);
            let before = crate::pg::read_trips();
            assert!(single.ctx.object_get_at(&path, "title", &bob()).is_some());
            let judged = crate::pg::read_trips() - before - 1;
            assert_eq!(whole(&exec, &path), judged, "a chain, inheritance {inheritance}");
            let _memo = AncestorMemoScope::open();
            assert_eq!(whole(&exec, &path), 4, "a chain under a memo, inheritance {inheritance}");
        }
    }
}

const READER_DIR: &str = "RESTACT_TEST_RULE_READER_DIR";

/// The second process of [`a_rule_narrowed_by_another_process_refuses_the_next_read`]: one read for each line it is sent.
#[test]
fn reader_child() {
    let Some(dir) = std::env::var_os(READER_DIR) else { return };
    let store: Arc<dyn Store> = Arc::new(FsStore::open(std::path::Path::new(&dir)).expect("open the store"));
    let execs = [false, true].map(|inheritance| executor(store.clone(), inheritance));
    for line in std::io::stdin().lines() {
        line.expect("a line");
        let reads = execs.each_ref().map(|e| e.ctx.object_get_at("f/d/o", "title", &bob()).is_some());
        println!("\nREAD {reads:?}");
    }
}

/// An isolation worker is such a second process: the server narrows a folder while the worker's call goes on.
#[test]
fn a_rule_narrowed_by_another_process_refuses_the_next_read() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let exec = executor(Arc::new(FsStore::open(dir.path()).unwrap()), false);
    object(&exec, "f/d/o");
    let wide = json!({"inherit": ["read"], "read": ["sub:bob"]});
    let narrow = json!({"inherit": ["read"], "read": ["sub:eve"]});
    large_folder(&exec, "f", Some(&wide));
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "wasm_exec::data::rule_read_tests::reader_child", "--nocapture", "--test-threads=1"])
        .env(READER_DIR, dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn_owned()
        .expect("spawn the reader");
    let mut asks = child.stdin.take().expect("stdin");
    let mut answers = std::io::BufReader::new(child.stdout.take().expect("stdout")).lines();
    for turn in 0..20 {
        let reads = turn % 2 == 0;
        large_folder(&exec, "f", Some(if reads { &wide } else { &narrow }));
        for _ in 0..2 {
            writeln!(asks, "read").expect("ask");
            let answer = answers.by_ref().map(|l| l.expect("a line")).find(|l| l.starts_with("READ "));
            assert_eq!(answer, Some(format!("READ {:?}", [reads; 2])), "turn {turn}");
        }
    }
    drop(asks);
    assert!(child.wait().expect("reap the reader").success());
}

/// On every store a folder whose record cannot be read refuses what is below it, unless a nearer rule decides.
#[test]
fn a_damaged_folder_refuses_unless_a_nearer_rule_decides() {
    for inheritance in [false, true] {
        let top = uniq("rule");
        for b in crate::tests::page_store_tests::breakable(&top) {
            let exec = executor(b.store.clone(), inheritance);
            let (far, near) = (format!("{top}/f"), format!("{top}/f/n"));
            object(&exec, &format!("{near}/o"));
            large_folder(&exec, &far, None);
            large_folder(&exec, &near, None);
            let read = || exec.ctx.object_get_at_checked(&format!("{near}/o"), "title", &bob(), Held::NOTHING);
            for damaged in [&near, &far] {
                let what = format!("{} inheritance {inheritance} {damaged}", b.name);
                assert!(read().expect("no fault").is_some(), "{what}");
                let mend = b.spoil(damaged);
                assert!(matches!(read(), Err(InvokeError::Unavailable(_))), "{what}");
                mend();
            }
            large_folder(&exec, &near, Some(&json!({"inherit": true, "read": ["prop:team"]})));
            let mend = b.spoil(&far);
            let answer = read();
            mend();
            // With inheritance off this rule hands nothing down, and the object is its anonymous owner's.
            assert!(answer.expect("no fault").is_some(), "{} a nearer rule decides, inheritance {inheritance}", b.name);
        }
    }
}

/// A folder whose record cannot be read refuses what is below it, whatever an earlier read found.
#[test]
fn a_damaged_folder_refuses_after_a_good_read() {
    for inheritance in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(FsStore::open(dir.path()).unwrap());
        let exec = executor(fs.clone(), inheritance);
        object(&exec, "f/o");
        large_folder(&exec, "f", None);
        let read = || exec.ctx.object_get_at_checked("f/o", "title", &bob(), Held::NOTHING);
        assert!(read().expect("no fault").is_some());
        // The damage is behind the members a rule needs.
        let good = serde_json::to_string(&fs.get_attrs("f").unwrap()).unwrap();
        fs.damage_state("f", good.replace("[\"bob\"]", "[\"bob\",]").as_bytes());
        for _ in 0..2 {
            assert!(matches!(read(), Err(InvokeError::Unavailable(_))), "inheritance {inheritance}: {:?}", read());
        }
        fs.damage_state("f", good.as_bytes());
        assert!(read().expect("no fault").is_some(), "mended");
    }
}
