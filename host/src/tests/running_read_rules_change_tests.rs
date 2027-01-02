//! What a change of declaration costs a running call and what it records (ADR-0080, ADR-0020): the store reads,
//! the shared values a commit compares, and a read that fails.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::store::{AclRecord, PropertyDefRecord};
use crate::tests::grants_tests::backends;
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, route, set_props, At};
use crate::tests::running_read_rules_tests::{
    assert_still_parked, principal, register_recording, script, Cfg, Fx, MEMBER, VALUE,
};
use crate::wasm_exec::{InvokeError, NativeVerbSpec, VerbKind};

const OWNER: &[&str] = &["owner"];
const PUBLIC: &[&str] = &["public"];
const POOL: &str = "pool";
const POOLED: &str = "fixture-pool-6";

pub(super) fn prop(name: &str, scope: &str, read: &[&str], write: &[&str]) -> PropertyDefRecord {
    let strings = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    PropertyDefRecord {
        name: name.to_string(),
        scope: scope.to_string(),
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: AclRecord { read: strings(read), write: strings(write) },
    }
}

#[derive(Clone, Copy)]
enum Quiet {
    Nothing,
    EqualDeclaration,
    EqualRedeploy,
    Reload,
    OtherNameOtherTree,
    SameNameOtherTree,
    OtherNameSameTree,
}

fn quiet_change(fx: &Fx, change: Quiet) {
    let keep = route(fx, At::Pattern);
    let elsewhere = format!("{}x/{{id}}:keep", fx.root);
    match change {
        Quiet::Nothing => {}
        Quiet::EqualDeclaration => declare(fx, &keep, "instance", false, PUBLIC, &["owner"]),
        Quiet::EqualRedeploy => {
            deploy_declarer(fx, &keep);
            let rec = fx.st.store.deployment(&keep).expect("deployment read").expect("deployed");
            assert!(rec.data_properties.len() == 1, "the redeploy keeps the declaration");
        }
        Quiet::Reload => fx.exec.reload_all(),
        Quiet::OtherNameOtherTree => {
            deploy_declarer(fx, &elsewhere);
            set_props(fx, &elsewhere, vec![prop("unrelated", "instance", &["owner"], &["owner"])]);
        }
        Quiet::SameNameOtherTree => declare(fx, &elsewhere, "instance", false, OWNER, &["owner"]),
        Quiet::OtherNameSameTree => {
            let literal = route(fx, At::Literal);
            deploy_declarer(fx, &literal);
            set_props(fx, &literal, vec![prop("unrelated", "instance", &["owner"], &["owner"])]);
        }
    }
}

/// Store reads made by `ops`, run by bob between two gate reads; `during` runs while the first is parked. The
/// count is the reads of the commands alone: the second gate's own read is taken off.
fn window(fx: &Fx, verb: &str, first: &[String], ops: &[String], during: impl FnOnce()) -> (usize, Vec<String>) {
    let (reads, loads, out) = window_log(fx, verb, "bob", first, ops, during);
    (reads.len() + loads, out)
}

/// As [`window`], run by `who`: the paths of the row reads, the number of page loads and the answers.
pub(super) fn window_log(
    fx: &Fx,
    verb: &str,
    who: &str,
    first: &[String],
    ops: &[String],
    during: impl FnOnce(),
) -> (Vec<String>, usize, Vec<String>) {
    let second = format!("hold {}", fx.gate2());
    let input: Vec<String> =
        first.iter().cloned().chain([fx.hold()]).chain(ops.iter().cloned()).chain([second]).collect();
    let one = fx.fault.park_next_get_attrs(&fx.gate());
    let exec = fx.exec.clone();
    let (verb, input, pr) = (verb.to_string(), input.join("\n").into_bytes(), principal(who));
    let th = std::thread::spawn(move || exec.invoke(&verb, Some(VerbKind::Action), &pr, input));
    assert!(one.wait_reached(Duration::from_secs(60)), "the first hold did not fire");
    let parked = Instant::now();
    during();
    let two = fx.fault.park_next_get_attrs(&fx.gate2());
    let (mark, loaded) = (fx.fault.get_attrs_log().len(), fx.fault.load_log().len());
    assert_still_parked(parked);
    one.release();
    assert!(two.wait_reached(Duration::from_secs(60)), "the second hold did not fire");
    let mut reads = fx.fault.get_attrs_log().split_off(mark);
    let gate = reads.iter().rposition(|p| *p == fx.gate2()).expect("the second gate's own read is logged");
    reads.remove(gate);
    let loads = fx.fault.load_log().len() - loaded;
    two.release();
    let out = th.join().expect("invocation thread").unwrap_or_else(|e| panic!("held invoke: {e:?}"));
    let out: Vec<String> = String::from_utf8_lossy(&out).lines().map(String::from).collect();
    let from = first.len() + 1;
    assert!(out[..first.len()].iter().all(|l| !l.starts_with("ERR:")), "setup: the first commands: {first:?}");
    (reads, loads, out[from..from + ops.len()].to_vec())
}

#[derive(Clone, Copy)]
enum Where {
    /// The call is bound to the object it reads, or reads an object it holds no write to.
    Plain,
    /// The call, bound elsewhere, holds a write to the object it reads.
    Held,
}

struct Count {
    name: &'static str,
    bound: String,
    place: Where,
    op: String,
    answer: &'static str,
    /// Store reads of the first such command beyond `each`.
    once: usize,
    /// Store reads of every such command.
    each: usize,
}

/// The numbers are the same with folder rules on: every object read here stores its own `$policy`, and so does the
/// parent that supplies the inherited value.
#[tokio::test]
async fn reads_with_no_changed_declaration_cost_the_same_store_reads() {
    let mut wrong = Vec::new();
    for b in backends() {
        for folder_rules in [false, true] {
            for atomic in [false, true] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, folder_rules, ..Cfg::default() }).await;
                let (o, u, home) = (fx.o(), format!("{}/u", fx.root), format!("{}/home", fx.root));
                let (ws, sub) = (format!("{}/ws", fx.root), format!("{}/ws/o", fx.root));
                let keep = route(&fx, At::Pattern);
                deploy_declarer(&fx, &keep);
                let props = vec![prop(MEMBER, "instance", PUBLIC, OWNER), prop(POOL, "shared", PUBLIC, OWNER)];
                set_props(&fx, &keep, props);
                let below = format!("{}/ws/{{id}}:keep", fx.root);
                deploy_declarer(&fx, &below);
                let mut inherited = prop(MEMBER, "instance", PUBLIC, OWNER);
                inherited.inherit = true;
                set_props(&fx, &below, vec![inherited]);
                let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
                spec.granted_data = true;
                spec.limits.wall_clock_ms = 60_000;
                fx.exec.register_native_verb(&format!("{}/ws/{{id}}:run", fx.root), spec, script());
                for path in [&o, &u] {
                    fx.put(path, json!({ "x": "1", MEMBER: VALUE })).await;
                }
                fx.put(&home, json!({ "x": "1" })).await;
                fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
                fx.put(&sub, json!({ "x": "1" })).await;
                assert!(fx.run("alice", "run", &format!("set {POOL} {POOLED}")) == ["ok"], "setup: shared value");

                let count = |name, bound: &str, place, op: String, answer, once, each| {
                    let bound = format!("{bound}:run");
                    Count { name, bound, place, op, answer, once, each }
                };
                use Where::{Held, Plain};
                let rows = [
                    count("get", &o, Plain, format!("get {MEMBER}"), VALUE, 0, 0),
                    count("get of a shared name", &o, Plain, format!("get {POOL}"), POOLED, 0, 0),
                    count("get of an undeclared name", &o, Plain, "get x".into(), "1", 0, 0),
                    count("get of an inherited value", &sub, Plain, format!("get {MEMBER}"), VALUE, 1, 0),
                    count("get-at of the bound object", &o, Plain, format!("getat {o} {MEMBER}"), VALUE, 0, 1),
                    count("get-at of a shared name", &o, Plain, format!("getat {o} {POOL}"), POOLED, 0, 2),
                    count("get-at of an unheld object", &home, Plain, format!("getat {u} {MEMBER}"), VALUE, 0, 1),
                    count("get-at of an inherited value", &home, Plain, format!("getat {sub} {MEMBER}"), VALUE, 0, 2),
                    count("get-at of a held object", &home, Held, format!("getat {o} {MEMBER}"), VALUE, 1, 0),
                ];
                for row in rows {
                    let first = match row.place {
                        Where::Plain => vec![],
                        // Only the atomic level holds a write to another object.
                        Where::Held if !atomic => continue,
                        Where::Held => vec![format!("setat {o} note n")],
                    };
                    for n in [1, 100] {
                        let ops = vec![row.op.clone(); n];
                        let (made, out) = window(&fx, &row.bound, &first, &ops, || {});
                        assert!(out.iter().all(|l| l == row.answer), "[{}] {}: the reads answer", b.name, row.name);
                        let want = row.once + n * row.each;
                        if made != want {
                            wrong.push(format!(
                                "[{}] {} x{n} folder_rules={folder_rules} atomic={atomic}: {made} reads, want {want}",
                                b.name, row.name
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong read counts: {wrong:#?}");
}

/// One `get` and one `get-at` of the bound object: the second reads the store once, the first never.
#[tokio::test]
async fn a_change_that_cannot_alter_the_rule_costs_no_store_read() {
    let cases = [
        ("no change", Quiet::Nothing, false),
        ("equal declaration write", Quiet::EqualDeclaration, false),
        ("equal redeploy", Quiet::EqualRedeploy, false),
        ("registry reload", Quiet::Reload, false),
        ("another name in the same tree", Quiet::OtherNameSameTree, false),
        ("another name in another tree", Quiet::OtherNameOtherTree, false),
        ("the same name in another tree", Quiet::SameNameOtherTree, false),
        ("equal redeploy beside a second declarer", Quiet::EqualRedeploy, true),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        for folder_rules in [false, true] {
            for (name, change, second) in cases {
                let fx = Fx::new(b.store.clone(), Cfg { folder_rules, ..Cfg::default() }).await;
                declare(&fx, &route(&fx, At::Pattern), "instance", false, PUBLIC, &["owner"]);
                if second {
                    declare(&fx, &route(&fx, At::Literal), "instance", false, PUBLIC, &["owner"]);
                }
                fx.put(&fx.o(), json!({ "x": "1", MEMBER: VALUE })).await;
                let ops = [format!("get {MEMBER}"), format!("getat {} {MEMBER}", fx.o())];
                let run = format!("{}:run", fx.o());
                let (made, out) = window(&fx, &run, &[], &ops, || quiet_change(&fx, change));
                assert!(out.iter().all(|l| l == VALUE), "[{}] {name}: the reads answer", b.name);
                if made != 1 {
                    wrong.push(format!("[{}] {name} folder_rules={folder_rules}: {made} reads, want 1", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong read counts: {wrong:#?}");
}

/// Runs the recording verb on `bound` as bob, parked at each gate while the matching step runs.
fn record(
    fx: &Fx,
    bound: &str,
    input: Vec<String>,
    gates: &[String],
    steps: Vec<Box<dyn FnOnce() + '_>>,
) -> (Result<(), String>, Vec<String>) {
    let verb = format!("{}/{{id}}:rec", fx.root);
    let seen: Arc<Mutex<Vec<String>>> = register_recording(&fx.exec, &verb);
    let mut park = fx.fault.park_next_get_attrs(&gates[0]);
    let exec = fx.exec.clone();
    let call = format!("{bound}:rec");
    let th = std::thread::spawn(move || {
        exec.invoke(&call, Some(VerbKind::Action), &principal("bob"), input.join("\n").into_bytes())
    });
    for (i, step) in steps.into_iter().enumerate() {
        assert!(park.wait_reached(Duration::from_secs(60)), "a hold did not fire");
        let parked = Instant::now();
        step();
        let next = gates.get(i + 1).map(|g| fx.fault.park_next_get_attrs(g));
        assert_still_parked(parked);
        park.release();
        park = next.unwrap_or(park);
    }
    let ended = match th.join().expect("invocation thread") {
        Ok(_) => Ok(()),
        // A native verb's commit refusal arrives as the guest's.
        Err(InvokeError::Refused { code, .. } | InvokeError::Guest { code, .. }) => Err(code),
        Err(other) => Err(format!("{other:?}")),
    };
    let out = seen.lock().expect("answers").clone();
    (ended, out)
}

#[derive(Clone, Copy, Debug)]
enum Shared {
    /// The value never changes.
    Still,
    /// It changes before the call reads it again, and not after.
    ChangedBefore,
    /// It changes before the call reads it again, and once more after.
    ChangedAfter,
}

/// The commit compares a shared name with what the call's fresh read of it saw.
#[tokio::test]
async fn a_shared_value_read_again_is_the_one_the_commit_compares() {
    const WRITERS: &[&str] = &["owner", "sub:bob"];
    const SECOND: &str = "fixture-second-5";
    const THIRD: &str = "fixture-third-4";
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for case in [Shared::Still, Shared::ChangedBefore, Shared::ChangedAfter] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let keep = route(&fx, At::Pattern);
                deploy_declarer(&fx, &keep);
                let props =
                    |read: &[&str]| vec![prop(MEMBER, "shared", read, OWNER), prop("other", "shared", PUBLIC, WRITERS)];
                set_props(&fx, &keep, props(PUBLIC));
                fx.put(&fx.o(), json!({ "x": "1" })).await;
                assert!(fx.run("alice", "run", &format!("set {MEMBER} {VALUE}")) == ["ok"], "setup: shared value");
                let set = |v: &str| assert!(fx.run("alice", "run", &format!("set {MEMBER} {v}")) == ["ok"], "setup");

                let gates = [fx.gate(), fx.gate2()];
                let input = vec![
                    format!("hold {}", gates[0]),
                    format!("get {MEMBER}"),
                    format!("hold {}", gates[1]),
                    "set other mine".to_string(),
                ];
                let first = || {
                    if !matches!(case, Shared::Still) {
                        set(SECOND);
                    }
                    set_props(&fx, &keep, props(&["public", "owner"]));
                };
                let second = || {
                    if matches!(case, Shared::ChangedAfter) {
                        set(THIRD);
                    }
                };
                let (ended, out) = record(&fx, &fx.o(), input, &gates, vec![Box::new(first), Box::new(second)]);
                assert!(out.len() == 4 && out[3] == "ok", "[{}] {case:?}: the call made its write", b.name);
                let stored = fx.st.store.get_attrs(&format!("@shared/{}/{{id}}", fx.root)).expect("read");
                assert!(stored.contains_key(MEMBER), "[{}] the shared record is the one looked at", b.name);
                let (read, commits) = match case {
                    Shared::Still => (VALUE, true),
                    Shared::ChangedBefore => (SECOND, true),
                    Shared::ChangedAfter => (SECOND, false),
                };
                let as_wanted = match commits {
                    true => ended == Ok(()) && stored.get("other") == Some(&Value::from("mine")),
                    false => ended == Err("conflict".to_string()) && !stored.contains_key("other"),
                };
                if out[1] != read {
                    wrong.push(format!("[{}] {case:?} atomic={atomic}: the read", b.name));
                }
                if !as_wanted {
                    wrong.push(format!("[{}] {case:?} atomic={atomic}: the commit", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The read the call makes again fails: the answer is the fault, never the value the frame loaded.
#[tokio::test]
async fn a_failed_read_after_a_rule_change_is_unavailable() {
    let mut wrong = Vec::new();
    for b in backends() {
        for held in [false, true] {
            let fx = Fx::new(b.store.clone(), Cfg { atomic: held, ..Cfg::default() }).await;
            let keep = fx.seeded(PUBLIC).await;
            let (home, o) = (format!("{}/home", fx.root), fx.o());
            fx.put(&home, json!({ "x": "1" })).await;
            let hold = fx.hold();
            let (bound, input) = if held {
                (home.clone(), vec![format!("setat {o} note n"), hold, format!("getat {o} {MEMBER}")])
            } else {
                (o.clone(), vec![hold, format!("get {MEMBER}")])
            };
            let before = fx.fault.injected();
            let change = || {
                declare(&fx, &keep, "instance", false, &["public", "owner"], OWNER);
                fx.fault.fail_get_attrs_nth(&o, 1);
            };
            // A held write may then fail the commit; the answer is what is looked at.
            let (_ended, out) = record(&fx, &bound, input, &[fx.gate()], vec![Box::new(change)]);
            if out.last().map(String::as_str) != Some("ERR:unavailable") {
                wrong.push(format!("[{}] held={held}: the answer", b.name));
            } else {
                assert!(fx.fault.injected() == before + 1, "[{}] held={held}: the fault fired", b.name);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
