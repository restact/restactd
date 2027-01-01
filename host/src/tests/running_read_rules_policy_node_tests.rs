//! What a running call's comparing read costs (ADR-0080), and the same answers under process isolation and across
//! two servers.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::store::Attrs;
use crate::tests::grants_tests::backends;
use crate::tests::running_read_rules_case_tests::declare;
use crate::tests::running_read_rules_change_tests::window_log;
#[cfg(feature = "postgres")]
use crate::tests::running_read_rules_policy_tests::WAYS;
use crate::tests::running_read_rules_policy_tests::{above, put, Rule};
use crate::tests::running_read_rules_tests::{register_recording, Cfg, Fx, MEMBER, NONE, VALUE};
use crate::tests::set_subject_tests as guest;

/// What the object is, for one row of the count.
#[derive(Clone, Copy)]
enum Object {
    /// No `$policy` of its own, below a folder that lets anyone read.
    Plain,
    /// A `$policy` that takes readers in with `inherited`.
    TakesIn,
    /// A `$policy` of its own without `inherited`.
    Own,
    /// A path of one segment.
    Root,
    /// Not stored until the call writes it.
    New,
}

struct Count {
    name: &'static str,
    object: Object,
    who: &'static str,
    /// Folder rules this row runs with.
    folder_rules: &'static [bool],
    /// Read by `get-at` from another object while the call holds a write to it.
    held: bool,
    /// Commands before the counted ones.
    first: &'static [&'static str],
    /// Reads of the object's row the counted `get`s make in all.
    once: usize,
    /// Store reads each later `get` makes, where the row states it.
    later: Option<usize>,
}

const BOTH: &[bool] = &[false, true];

const fn count(name: &'static str, object: Object, once: usize, later: Option<usize>) -> Count {
    Count { name, object, who: "bob", folder_rules: BOTH, held: false, first: &[], once, later }
}

/// The object's row is read once more at the first allowed `get` and never at the later ones. Where nothing above has a
/// say in who reads a stored object, it is not read until the call writes the object.
#[tokio::test]
async fn the_objects_row_is_read_once_more_at_the_first_allowed_get() {
    use Object::{New, Own, Plain, Root, TakesIn};
    let rows = [
        count("no policy of its own", Plain, 1, Some(1)),
        count("takes readers in", TakesIn, 1, Some(1)),
        Count { held: true, folder_rules: &[true], ..count("held object", Plain, 1, None) },
        count("own policy without inherited", Own, 0, Some(0)),
        Count { who: "alice", ..count("one segment", Root, 0, None) },
        Count { who: "alice", folder_rules: &[false], ..count("signed-in owner, folder rules off", Plain, 0, None) },
        Count { first: &["set note n"], ..count("own policy, after a write", Own, 1, None) },
        Count { first: &["remove x"], ..count("own policy, after a removal", Own, 1, None) },
        Count { who: "alice", first: &["set note n"], ..count("one segment, after a write", Root, 1, None) },
        Count {
            who: "alice",
            folder_rules: &[false],
            first: &["set note n"],
            ..count("signed-in owner, after a write", Plain, 1, None)
        },
        Count { who: "alice", first: &["set closed mine"], ..count("a name the call wrote", Plain, 0, None) },
        Count {
            held: true,
            folder_rules: &[true],
            first: &["setat {o} closed mine"],
            ..count("a name the call wrote there", Plain, 0, None)
        },
        Count { who: "alice", ..count("absent at the start", New, 1, None) },
        Count { who: "alice", first: &["set x 2"], ..count("absent, after a write", New, 1, None) },
        Count { who: "alice", held: true, folder_rules: &[true], ..count("held, absent", New, 1, None) },
        Count { who: "alice", first: &["delete"], ..count("a deleted object", Plain, 0, None) },
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        for row in &rows {
            for &folder_rules in row.folder_rules {
                let fx = Fx::new(b.store.clone(), Cfg { atomic: row.held, folder_rules, ..Cfg::default() }).await;
                let home = format!("{}/home", fx.root);
                let o = match row.object {
                    Object::Root => format!("{}one", fx.root),
                    _ => fx.o(),
                };
                if let Object::Plain = row.object {
                    // Only the anchor lets bob write, which holding the object needs.
                    let rule = if row.held { Rule::Anchor } else { Rule::HandDown };
                    put(&fx, &fx.root, json!({"x":"1","$policy":above(rule, "public")})).await;
                }
                match row.object {
                    Object::New => {}
                    Object::Plain | Object::Root => put(&fx, &o, json!({"x":"1", MEMBER: VALUE})).await,
                    Object::Own => fx.put(&o, json!({"x":"1", MEMBER: VALUE})).await,
                    Object::TakesIn => {
                        put(&fx, &fx.root, json!({"x":"1","$policy":above(Rule::HandDown, "public")})).await;
                        let policy = json!({"read":["inherited"],"write":["owner"],"delete":["owner"]});
                        put(&fx, &o, json!({"x":"1", MEMBER: VALUE, "$policy":policy})).await;
                    }
                }
                if let Object::Root = row.object {
                    register_recording(&fx.exec, &format!("{o}:run"));
                }
                let (verb, op, mut first) = match row.held {
                    true => {
                        put(&fx, &home, json!({"x":"1"})).await;
                        (format!("{home}:run"), format!("getat {o} {MEMBER}"), vec![format!("setat {o} note n")])
                    }
                    false => (format!("{o}:run"), format!("get {MEMBER}"), Vec::new()),
                };
                first.extend(row.first.iter().map(|l| l.replace("{o}", &o)));
                // Creation and deletion leave nothing under the member; a write leaves what it wrote.
                let answer = match (row.first.first().copied(), row.object) {
                    (Some("set closed mine" | "setat {o} closed mine"), _) => "mine",
                    (Some("set note n" | "remove x"), _) => VALUE,
                    (Some(_), _) | (None, Object::New) => NONE,
                    _ => VALUE,
                };
                let case = format!("[{}] {} folder_rules={folder_rules}", b.name, row.name);
                let mut totals = Vec::new();
                for n in [1, 99, 100] {
                    let once_only = !row.held || matches!(row.object, Object::New);
                    if n != 1 && row.later.is_none() && !first.is_empty() && once_only {
                        continue;
                    }
                    // A call that deletes or creates needs the object as the first run found it.
                    let ops = vec![op.clone(); n];
                    let (reads, loads, out) = window_log(&fx, &verb, row.who, &first, &ops, || {});
                    assert!(out.iter().all(|l| l == answer), "{case} x{n}: the reads answer");
                    let made = reads.iter().filter(|p| **p == o).count();
                    if made != row.once {
                        wrong.push(format!("{case} x{n}: {made} reads of the row, want {}", row.once));
                    }
                    totals.push(reads.len() + loads);
                }
                if let (Some(later), [_, before, last]) = (row.later, totals.as_slice()) {
                    if *last != before + later {
                        wrong.push(format!("{case}: {before} reads for 99 gets, {last} for 100, want {later} more"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

#[tokio::test]
async fn a_held_record_that_gives_no_value_is_read_a_bounded_number_of_times() {
    const PUBLIC: &[&str] = &["public"];
    const OWNER: &[&str] = &["owner"];
    let mut wrong = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg { atomic: true, folder_rules: true, ..Cfg::default() }).await;
        let (home, other) = (format!("{}/home", fx.root), format!("{}/other", fx.root));
        let (ws, ruled) = (format!("{}/ws", fx.root), format!("{}/ruled", fx.root));
        let child = format!("{ws}/o");
        put(&fx, &fx.root, json!({"x":"1","$policy":above(Rule::Anchor, "public")})).await;
        declare(&fx, &format!("{ws}/{{id}}:keep"), "instance", true, PUBLIC, OWNER);
        declare(&fx, &format!("{}/{{id}}:keep", fx.root), "shared", false, &["prop:editor"], OWNER);
        for path in [&home, &other, &ws, &child] {
            put(&fx, path, json!({"x":"1"})).await;
        }
        put(&fx, &ruled, json!({"x":"1","editor":"alice"})).await;
        let verb = format!("{home}:run");
        // The reads of `row` while bob gets the member of `target` `n` times, holding a write to `held`.
        let reads_of = |row: &str, target: &str, held: &str, n: usize| {
            let first = vec![format!("setat {held} note n")];
            let ops = vec![format!("getat {target} {MEMBER}"); n];
            let (reads, _, out) = window_log(&fx, &verb, "bob", &first, &ops, || {});
            assert!(out.iter().all(|l| l == NONE), "[{}] x{n}: no value", b.name);
            reads.iter().filter(|p| *p == row).count()
        };
        for n in [1, 99, 100] {
            // A parent's record may be the one the walk has read already, so this is a ceiling.
            let (held, unheld) = (reads_of(&ws, &child, &ws, n), reads_of(&ws, &child, &other, n));
            if held < unheld || held > unheld + 1 {
                wrong.push(format!("[{}] held parent x{n}: {held} reads, {unheld} when not held", b.name));
            }
            // A refused read settles nothing, so each one may read the row again.
            let made = reads_of(&ruled, &ruled, &ruled, n);
            if !(1..=n).contains(&made) {
                wrong.push(format!("[{}] held, the rule refuses x{n}: {made} reads of the row", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

#[tokio::test]
async fn an_object_stored_by_another_is_read_twice_at_each_later_get() {
    let mut wrong = Vec::new();
    for b in backends() {
        for &folder_rules in BOTH {
            let fx = Fx::new(b.store.clone(), Cfg { folder_rules, ..Cfg::default() }).await;
            let (o, verb) = (fx.o(), format!("{}:run", fx.o()));
            for n in [1, 99, 100] {
                fx.st.store.delete_attrs(&o).expect("delete");
                assert!(fx.st.store.get_attrs(&o).expect("read").is_empty(), "setup: the object is absent");
                let mut record = Attrs::new();
                record.insert("$owner".to_string(), Value::from("alice"));
                record.insert(MEMBER.to_string(), Value::from(VALUE));
                let ops = vec![format!("get {MEMBER}"); n];
                let store_it = || fx.st.store.put_attrs(&o, &record).expect("write");
                let (reads, _, out) = window_log(&fx, &verb, "alice", &[], &ops, store_it);
                assert!(out.iter().all(|l| l == VALUE), "[{}] x{n}: the reads answer", b.name);
                let made = reads.iter().filter(|p| **p == o).count();
                if made != 2 * n + 1 {
                    wrong.push(format!("[{}] folder_rules={folder_rules} x{n}: {made} reads of the row", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong counts: {wrong:#?}");
}

/// Says on the flag object named by the input that the call got here, waits for the test to let it go on, and
/// answers the bound object's member.
const MEET: &str = r#"
function invoke(i) {
  compose(i + ":run", "multi\nset started 1");
  while (String(obj.getAt(i, "go") || "") !== "1") {}
  var v = obj.get("closed");
  return (v === null || v === undefined) ? "<none>" : String(v);
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolated_worker_answers_the_value_as_stored() {
    let (Some(probe), Some(runner)) = (guest::have_probe(), guest::have_runner()) else { return };
    // A worker inherits the database URL and would open the database in place of the fixture's store.
    if std::env::var_os("RESTACT_DATABASE_URL").is_some() {
        crate::tests::require_artifact::skip("process isolation with RESTACT_DATABASE_URL set");
        return;
    }
    let lanes = guest::lanes(&probe, &runner, true, guest::Cfg::default()).await;
    assert!(!lanes.is_empty(), "the host binary that runs as the worker was not built");
    let mut wrong = Vec::new();
    for (name, fx) in lanes {
        let q = format!(
            "modules?verb={}/in/{{id}}:meet&kind=action&exec=public&object=allow&calls=*:run&lang=text/javascript&wall_ms=30000&fuel=50000000000",
            fx.root
        );
        let r = fx.call("POST", &q, Some(&fx.alice), Some("text/javascript"), MEET.as_bytes().to_vec()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{name}] deploy meet: {}", r.text);
        let flag_policy = json!({"read":["public"],"write":["owner", format!("sub:{}", fx.bob_s)]}).to_string();
        let open = above(Rule::HandDown, "public");
        // The folder the changes are made to sits in one that lets anyone read.
        let folder = fx.p("in");
        fx.put_json(&fx.root, &json!({"x":"1","$policy":open.clone()}).to_string()).await;
        // Whether the object is there when the call begins, and after the change.
        for (i, (cell, before, after, change, want)) in [
            ("opened, value removed", true, false, Some(&open), NONE),
            ("control: opened", true, true, Some(&open), VALUE),
            ("policy removed, value removed", true, false, None, NONE),
            ("control: policy removed", true, true, None, VALUE),
            ("opened, object stored", false, true, Some(&open), VALUE),
            ("opened, object still absent", false, false, Some(&open), NONE),
        ]
        .into_iter()
        .enumerate()
        {
            let (o, flag) = (fx.p(&format!("in/m{i}")), fx.p(&format!("flag{i}")));
            let closed = json!({"x":"1","$policy":above(Rule::HandDown, "owner")}).to_string();
            fx.put_json(&folder, &closed).await;
            if before {
                fx.put_json(&o, &json!({ MEMBER: VALUE }).to_string()).await;
            }
            fx.seed(&flag, &flag_policy, json!({"x":"1"})).await;
            let path = format!("{o}:meet");
            let call = fx.call("POST", &path, Some(&fx.bob), Some("text/plain"), flag.clone().into_bytes());
            let during = async {
                let limit = Instant::now() + Duration::from_secs(25);
                while !fx.attrs(&flag).contains_key("started") {
                    assert!(Instant::now() < limit, "[{name}] {cell}: the call never got to the flag");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if before != after {
                    let value = after.then_some(VALUE);
                    fx.put_json(&o, &json!({ MEMBER: value }).to_string()).await;
                    assert!(fx.attrs(&o).contains_key(MEMBER) == after, "[{name}] {cell}: changed");
                }
                fx.put_json(&folder, &json!({ "$policy": change }).to_string()).await;
                fx.seed(&flag, &flag_policy, json!({"go":"1"})).await;
            };
            let (r, ()) = tokio::join!(call, during);
            assert_eq!(r.status, StatusCode::OK, "[{name}] {cell}: {}", r.text);
            let got = [NONE, VALUE].into_iter().find(|v| r.text.contains(v));
            if got != Some(want) {
                wrong.push(format!("[{name}] {cell}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[cfg(feature = "postgres")]
mod pg {
    use super::*;
    use crate::pg::test_support as ts;
    use crate::tests::grants_tests::PG_SHARED;
    use crate::tests::running_read_rules_policy_tests::{Step, World};
    use std::sync::Arc;

    /// The call runs on one server while the changes are made through another over the same database.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn pg_sf_a_change_made_on_another_server_is_answered_as_stored() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_sf_a_change_made_on_another_server: RESTACT_DATABASE_URL unset");
            return;
        };
        let _shared = PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
        let mut store = || -> Arc<dyn crate::store::Store> {
            ts::connect_in(budget.split(ts::POOLS_WEIGHT), &url).expect("connect postgres").store
        };
        let (one, other) = (store(), store());
        let mut wrong = Vec::new();
        for (name, during, want) in [
            ("opened, value removed", &[Step::Erase(MEMBER), Step::Open][..], NONE),
            ("control: opened", &[Step::Open][..], VALUE),
            ("object deleted", &[Step::Delete, Step::Open][..], NONE),
        ] {
            let mut w = World::new(one.clone(), WAYS[0], false).await;
            w.writer = Some(Fx::new(other.clone(), Cfg { folder_rules: true, ..Cfg::default() }).await);
            let out = w.on_object("bob", &[format!("get {MEMBER}")], &[(0, during)]).await;
            if out[0] != want {
                wrong.push(name);
            }
        }
        assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
    }
}
