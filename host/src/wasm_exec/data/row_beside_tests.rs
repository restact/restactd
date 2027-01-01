//! The first `get` of a call reads the object's row again to compare its copy (ADR-0080). Where the store can, the row
//! comes in the request for the rules above the object, and never from before a rule or a value it is judged with.

use std::sync::Arc;

use serde_json::{json, Value};

use super::inherit_get_reads_tests::declaring_verb;
use super::inherit_test_hooks::{once_at, Point};
use super::rule_read_tests::{bob, executor, large_folder, object, put, rules};
use super::*;
use crate::policy::{PropAcl, Subject};
use crate::store::Store;
use crate::tests::grants_tests::{backends, uniq};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec};

const LOADED: &str = "t";
const CHANGED: &str = "fixture-value-8";
const NONE: &str = "<none>";

type Script = dyn Fn(&mut NativeCtx) -> Vec<String> + Send + Sync;

/// Bob's call of a verb bound to `path` that does `work` on it.
fn call(exec: &WasmtimeExecutor, path: &str, work: Arc<Script>) -> Vec<String> {
    let (parent, _) = path.rsplit_once('/').expect("below a folder");
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.granted_data = true;
    let verb = uniq("v").replace(|c: char| !c.is_ascii_alphanumeric(), "");
    let handler = Arc::new(move |ctx: &mut NativeCtx| Ok(work(ctx).join(",").into_bytes()));
    exec.register_native_verb(&format!("{parent}/{{id}}:{verb}"), spec, handler);
    let out = exec.invoke(&format!("{path}:{verb}"), Some(VerbKind::Action), &bob(), Vec::new()).expect("invoke");
    String::from_utf8(out).expect("text").split(',').map(String::from).collect()
}

fn shown(found: Result<Option<String>, crate::InvocationError>) -> String {
    match found {
        Ok(v) => v.unwrap_or_else(|| NONE.to_string()),
        Err(e) => format!("ERR:{}", e.code),
    }
}

/// What one `get` of `name` answers after `change`, which another makes once the call holds its copy.
fn get_after(exec: &WasmtimeExecutor, path: &str, name: &'static str, change: Change) -> String {
    let (store, at) = (exec.ctx.store.clone(), path.to_string());
    let out = call(
        exec,
        path,
        Arc::new(move |ctx| {
            change(&*store, &at);
            vec![shown(ctx.get(name))]
        }),
    );
    out.join(",")
}

type Change = fn(&dyn Store, &str);

fn rewrite(store: &dyn Store, path: &str, with: &[(&str, Value)]) {
    let mut record = store.get_attrs(path).expect("read");
    record.extend(with.iter().map(|(k, v)| (k.to_string(), v.clone())));
    store.put_attrs(path, &record).expect("write");
}

/// The object with a new value, closed to bob by a policy of its own.
fn close(store: &dyn Store, path: &str) {
    let closed = json!({"read": ["owner"]}).to_string();
    rewrite(store, path, &[("$owner", json!("alice")), ("$policy", json!(closed)), ("title", json!(CHANGED))]);
}

fn hands_down(read: &[&str]) -> Value {
    json!({"inherit": ["read"], "read": read})
}

/// The first `get` sends one request, and one more where a farther rule names a property, each with the object's row.
/// The later ones ask for the rules alone, refused or not.
#[cfg(feature = "postgres")]
#[test]
fn postgres_the_first_get_reads_the_row_in_the_request_for_the_rules() {
    let trips = |exec: &WasmtimeExecutor, path: &str, write: bool| {
        let work = move |ctx: &mut NativeCtx| {
            if write {
                ctx.set("n", "2").expect("a write");
            }
            let mut get = || {
                let before = [crate::pg::read_trips(), crate::pg::rows_beside()];
                let found = shown(ctx.get("title"));
                format!("{}+{} {found}", crate::pg::read_trips() - before[0], crate::pg::rows_beside() - before[1])
            };
            (0..3).map(|_| get()).collect()
        };
        call(exec, path, Arc::new(work)).join(",")
    };
    // Requests, and how many of them asked for the row.
    let with_the_first = |n: usize, found: &str| [n, 0, 0].map(|rows| format!("{n}+{rows} {found}"));
    let mut wrong = Vec::new();
    for b in backends().into_iter().filter(|b| b.name == "postgres") {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("beside");
            let mut check = |what: String, path: &str, write: bool, want: [String; 3]| {
                let found = trips(&exec, path, write);
                if found != want.join(",") {
                    wrong.push(format!("inheritance {inheritance}, {what}: {found}"));
                }
            };
            for (depth, below) in ["o", "a/o", "a/b/c/d/e/o"].iter().enumerate() {
                let path = format!("{top}/{below}");
                object(&exec, &path);
                for rule in rules() {
                    large_folder(&exec, &top, rule.as_ref());
                    let again = depth > 0 && rule.as_ref().is_some_and(|r| r.to_string().contains("prop:"));
                    let want = with_the_first(1 + usize::from(again), LOADED);
                    check(format!("depth {depth}, {rule:?}"), &path, false, want);
                }
            }
            let title = ("title", json!(LOADED));
            // The list the nearer folder takes in is a request of its own.
            large_folder(&exec, &top, Some(&hands_down(&["sub:bob"])));
            large_folder(&exec, &format!("{top}/in"), Some(&hands_down(&["inherited"])));
            let chained = format!("{top}/in/o");
            put(&exec, &chained, &[("$owner", json!("alice")), title.clone()]);
            check("inherited".into(), &chained, false, with_the_first(2, LOADED));

            large_folder(&exec, &format!("{top}/shut"), Some(&hands_down(&["sub:eve"])));
            let refused = format!("{top}/shut/o");
            put(&exec, &refused, &[("$owner", json!("alice")), title.clone()]);
            check("refused".into(), &refused, false, with_the_first(1, NONE));

            let own = format!("{top}/own");
            let policy = json!({"read": ["public"]}).to_string();
            put(&exec, &own, &[("$owner", json!("alice")), ("$policy", json!(policy)), title.clone()]);
            check("its own rule".into(), &own, false, with_the_first(0, LOADED));

            // A call that wrote to the object compares it with a read of its own.
            let wrote = format!("{top}/wrote");
            let policy = json!({"read": ["inherited"], "write": ["public"]}).to_string();
            put(&exec, &wrote, &[("$owner", json!("alice")), ("$policy", json!(policy)), title.clone()]);
            check("after a write".into(), &wrote, true, [2, 1, 1].map(|n| format!("{n}+0 {LOADED}")));
        }
    }
    assert!(wrong.is_empty(), "requests and answer of each get: {wrong:#?}");
}

/// Whatever another did to the object since the call loaded it, the first `get` answers as the store does.
#[test]
fn the_first_get_meets_every_change_since_the_load() {
    let cases: [(&str, bool, Change, &str); 7] = [
        ("nothing", true, |_, _| {}, LOADED),
        ("another value", true, |s, p| rewrite(s, p, &[("title", json!(CHANGED))]), CHANGED),
        ("another name", true, |s, p| rewrite(s, p, &[("n", json!(CHANGED))]), LOADED),
        ("closed", true, close, NONE),
        ("deleted", true, |s, p| s.delete_attrs(p).expect("delete"), NONE),
        ("stored open", false, |s, p| rewrite(s, p, &[("$owner", json!("alice")), ("title", json!(CHANGED))]), CHANGED),
        ("stored closed", false, close, NONE),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("beside");
            large_folder(&exec, &top, Some(&hands_down(&["sub:bob"])));
            for (i, (what, stored, change, want)) in cases.iter().enumerate() {
                let path = format!("{top}/a/o{i}");
                if *stored {
                    put(&exec, &path, &[("$owner", json!("alice")), ("title", json!(LOADED))]);
                }
                let found = get_after(&exec, &path, "title", *change);
                if found != *want {
                    wrong.push(format!("{} inheritance {inheritance}, {what}: {found}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Closes `path` when the walk asks for the folder `above`, and runs `and` with it.
fn close_when_asked(exec: &WasmtimeExecutor, above: &str, how: &str, path: &str, and: Change) {
    let (store, path, folder) = (exec.ctx.store.clone(), path.to_string(), above.to_string());
    let change = Box::new(move || {
        close(&*store, &path);
        and(&*store, &folder);
    });
    once_at(Point::AskAbove, above, how, change);
}

/// A rule asked for later brings the row again, so an object closed between the two requests is not read as it was.
#[test]
fn a_row_is_never_older_than_a_rule_it_is_judged_with() {
    let mut wrong = Vec::new();
    for b in backends() {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            for (what, near, far) in [
                ("a property named farther up", None, hands_down(&["prop:team"])),
                ("a list taken in", Some(hands_down(&["inherited"])), hands_down(&["sub:bob"])),
            ] {
                let top = uniq("beside");
                let path = format!("{top}/a/o");
                large_folder(&exec, &top, Some(&far));
                large_folder(&exec, &format!("{top}/a"), near.as_ref());
                put(&exec, &path, &[("$owner", json!("alice")), ("title", json!(LOADED))]);
                close_when_asked(&exec, &top, "", &path, |_, _| {});
                let found = get_after(&exec, &path, "title", |_, _| {});
                if found != NONE {
                    wrong.push(format!("{} inheritance {inheritance}, {what}: {found}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A value read from a folder after the rules is judged with a row read after it: one the folder got only once the
/// object was closed is not answered.
#[test]
fn a_row_is_never_older_than_an_inherited_value() {
    for b in backends() {
        for inheritance in [false, true] {
            let exec = executor(b.store.clone(), inheritance);
            let top = uniq("beside");
            let declared = PropertyDef {
                name: "p".to_string(),
                scope: PropScope::Instance,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: true,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Owner] },
            };
            exec.ctx.registry.insert(
                &format!("{top}/"),
                "decl",
                declaring_verb(declared, Policy::default_for("alice")),
            );
            let rule = json!(hands_down(&["sub:bob"]).to_string());
            put(&exec, &top, &[("$owner", json!("alice")), ("$policy", rule), ("p", json!(LOADED))]);
            let path = format!("{top}/o");
            put(&exec, &path, &[("$owner", json!("alice")), ("title", json!(LOADED))]);
            assert_eq!(get_after(&exec, &path, "p", |_, _| {}), LOADED, "control, {}", b.name);
            close_when_asked(&exec, &top, "whole", &path, |s, folder| rewrite(s, folder, &[("p", json!(CHANGED))]));
            let found = get_after(&exec, &path, "p", |_, _| {});
            assert_eq!(found, NONE, "{} inheritance {inheritance}", b.name);
        }
    }
}

/// A row that cannot be read is no fault of the rules it came with: a refused `get` answers as ever, and only one the
/// policy allows fails.
#[test]
fn a_damaged_row_is_met_only_by_a_caller_the_rules_let_read() {
    let top = uniq("beside");
    for b in crate::tests::page_store_tests::breakable(&top) {
        let exec = executor(b.store.clone(), false);
        for (reader, want) in [("sub:bob", "ERR:unavailable"), ("sub:eve", NONE)] {
            large_folder(&exec, &format!("{top}/f"), Some(&hands_down(&[reader])));
            let path = format!("{top}/f/a/o");
            put(&exec, &path, &[("$owner", json!("alice")), ("title", json!(LOADED))]);
            let (spoil, at) = (b.spoil.clone(), path.clone());
            let get_damaged = move |ctx: &mut NativeCtx| {
                let mend = spoil(&at);
                let found = shown(ctx.get("title"));
                mend();
                vec![found]
            };
            assert_eq!(call(&exec, &path, Arc::new(get_damaged)), [want], "{}, {reader}", b.name);
        }
    }
}

/// The rules are those of a request without the row, and a path where nothing is stored gives an empty row.
#[test]
fn the_rules_do_not_change_with_the_row() {
    for b in backends() {
        let exec = executor(b.store.clone(), false);
        let top = uniq("beside");
        let (near, path) = (format!("{top}/a"), format!("{top}/a/o"));
        for rule in rules() {
            large_folder(&exec, &top, rule.as_ref());
            large_folder(&exec, &near, rule.as_ref());
            for stored in [false, true] {
                if stored {
                    object(&exec, &path);
                }
                let above = || [near.clone(), top.clone()].into_iter();
                let store = &exec.ctx.store;
                let shown = |rules: BTreeMap<String, std::io::Result<crate::store::Attrs>>| {
                    rules.into_iter().map(|(p, r)| (p, r.expect("a rule"))).collect::<Vec<_>>()
                };
                let alone = shown(store.get_rules(&mut above()).expect("rules"));
                let (rules, row) = store.get_rules_beside(&mut above(), &path).expect("rules and row");
                assert_eq!(shown(rules), alone, "{}, {rule:?}", b.name);
                assert_eq!(row.is_some(), b.name == "postgres", "{}", b.name);
                if let Some(row) = row {
                    assert_eq!(row.expect("a row"), store.get_attrs(&path).expect("read"), "stored: {stored}");
                }
                let nothing = store.get_rules_beside(&mut std::iter::empty(), &path).expect("nothing asked");
                assert!(nothing.0.is_empty() && nothing.1.is_none(), "{}", b.name);
            }
            exec.ctx.store.delete_attrs(&path).expect("delete");
        }
    }
}
