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

fn bob() -> Principal {
    Principal { subject: Some("bob".into()), ..Default::default() }
}

fn executor(store: Arc<dyn Store>, inheritance: bool) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_policy_inheritance(inheritance);
    exec
}

fn put(exec: &WasmtimeExecutor, path: &str, members: &[(&str, Value)]) {
    let record: Attrs = members.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    exec.ctx.store.put_attrs(path, &record).expect("seed");
}

fn large_folder(exec: &WasmtimeExecutor, path: &str, rule: Option<&Value>) {
    let mut record: Attrs = (0..FOLDER_MEMBERS).map(|i| (format!("m{i}"), json!(i))).collect();
    record.insert("$owner".into(), json!("alice"));
    record.insert("team".into(), json!(["bob"]));
    if let Some(rule) = rule {
        record.insert("$policy".into(), json!(rule.to_string()));
    }
    exec.ctx.store.put_attrs(path, &record).expect("seed the folder");
}

fn object(exec: &WasmtimeExecutor, path: &str) {
    put(exec, path, &[("$owner", json!("anonymous")), ("title", json!("t")), ("parent", json!("f")), ("n", json!(1))]);
}

/// The rules a large folder can hold with bob still a reader of what is below it.
fn rules() -> Vec<Option<Value>> {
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
                    assert_eq!(trips(&path, &bob()), 2, "depth {depth}, inheritance {inheritance}, {rule:?}");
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
