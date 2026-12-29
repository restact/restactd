//! The same answers for `update-at`, `set-at-if`, shared values a call read, native declarations, a removal made on
//! another node, a swap compared with an inherited value, and the store reads a commit makes.

use std::time::{Duration, Instant};

use serde_json::json;

use super::shared::{worlds, Node};
use super::{
    action_spec, answers, declare, delete_code_at, deploy_declarer, fixture, forget, held, keep, native_prop,
    open_rules, record, refused_at_call, refused_at_commit, register_writer, remove_for, row, set_props, shared_key,
    writer, How, Seen, LEVELS, NEW,
};
use crate::policy::PropScope;
use crate::store::PropertyDefRecord;
use crate::tests::grants_tests::backends;
use crate::tests::running_read_rules_tests::{assert_still_parked, principal, Cfg, Fx, MEMBER, VALUE};
use crate::wasm_exec::InvokeError;

const OTHER: &str = "fixture-other-8";

fn is_conflict(r: &Result<(), InvokeError>) -> bool {
    matches!(r, Err(InvokeError::Refused { code, .. } | InvokeError::Guest { code, .. }) if code == "conflict")
}

fn is_forbidden(r: &Result<(), InvokeError>) -> bool {
    match r {
        Err(InvokeError::Forbidden(_) | InvokeError::PropertyForbidden(_)) => true,
        Err(InvokeError::Refused { code, .. } | InvokeError::Guest { code, .. }) => code == "forbidden",
        _ => false,
    }
}

// ---- update-at ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_update_after_the_declaration_went_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let (o, p) = (fx.o(), format!("{}/p", fx.root));
            fx.put(&p, json!({ "x": "1" })).await;
            let hold = fx.hold();

            declare(&fx, &keep(&fx), "instance");
            let ops = format!("{hold}\nupdate {o} {MEMBER} {NEW}\nset other kept");
            let out = held(&fx, &ops, || delete_code_at(&fx)).await;
            let lines = answers(&seen);
            if out.is_err() || !refused_at_call(&lines[1]) || lines[2] != "ok" || row(&fx, &o).contains_key(MEMBER) {
                wrong.push(format!("{n}: the bound object, after the removal"));
            }

            declare(&fx, &keep(&fx), "instance");
            let ops = format!("update {o} {MEMBER} {NEW}\n{hold}");
            let out = held(&fx, &ops, || delete_code_at(&fx)).await;
            assert_eq!(answers(&seen), ["ok", "ok"], "{n}: updated before the removal");
            if !refused_at_commit(&out) || row(&fx, &o).contains_key(MEMBER) {
                wrong.push(format!("{n}: the bound object, before the removal"));
            }

            // Another object is loaded by the first update. Its writes are held only at the atomic level.
            declare(&fx, &keep(&fx), "instance");
            let ops = format!("update {p} note n\n{hold}\nupdate {p} {MEMBER} {NEW}");
            let out = held(&fx, &ops, || delete_code_at(&fx)).await;
            let lines = answers(&seen);
            let stored = row(&fx, &p).contains_key(MEMBER);
            let ok =
                out.is_ok() && if atomic { refused_at_call(&lines[2]) && !stored } else { lines[2] == "ok" && stored };
            if !ok {
                wrong.push(format!("{n}: another object, after the removal"));
            }

            if atomic {
                declare(&fx, &keep(&fx), "instance");
                forget(&fx, &p, &["note", MEMBER]);
                let ops = format!("update {p} {MEMBER} {NEW}\n{hold}");
                let out = held(&fx, &ops, || delete_code_at(&fx)).await;
                assert_eq!(answers(&seen), ["ok", "ok"], "{n}: updated before the removal");
                if !refused_at_commit(&out) || row(&fx, &p).contains_key(MEMBER) {
                    wrong.push(format!("{n}: another object, before the removal"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn an_update_of_a_deleted_object_is_a_conflict() {
    let mut wrong = Vec::new();
    for b in backends() {
        // (level, whether the update is of another object, which is held only at the atomic level)
        for (atomic, other) in [(false, false), (true, false), (true, true)] {
            for removed in [false, true] {
                let n = format!("[{}] atomic={atomic} other={other} removed={removed}", b.name);
                let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let path = if other { format!("{}/p", fx.root) } else { fx.o() };
                fx.put(&path, json!({ "x": "1" })).await;
                declare(&fx, &keep(&fx), "instance");
                let ops = format!("update {path} {MEMBER} {NEW}\n{}", fx.hold());
                let out = held(&fx, &ops, || async {
                    if removed {
                        delete_code_at(&fx).await;
                    }
                    let (status, body) = fx.send("DELETE", &path, "application/json", "").await;
                    assert!(status.is_success(), "{n}: delete: {status} {body}");
                })
                .await;
                assert_eq!(answers(&seen)[0], "ok", "{n}: the update was made");
                if !is_conflict(&out) || !row(&fx, &path).is_empty() {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

// ---- set-at-if ------------------------------------------------------------------------------------------------

/// A swap commits at the call: the bound object is judged by its load, another object by the rules found then.
#[tokio::test]
async fn a_set_at_if_after_the_declaration_went() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let (o, p, gate) = (fx.o(), format!("{}/p", fx.root), fx.gate());
        fx.put(&o, json!({ "x": "1" })).await;
        fx.put(&p, json!({ "x": "1" })).await;
        declare(&fx, &keep(&fx), "instance");
        let source = format!(
            r#"function invoke(i){{ obj.getAt("{gate}","x");
                return ["{o}","{p}"].map(function(at) {{
                    try {{ obj.setAtIf(at,"{MEMBER}","{NEW}"); return "ok"; }}
                    catch(e) {{ return String(e && e.message); }} }}).join(" | "); }}"#
        );
        let query = format!(
            "modules?verb={}/{{id}}:js&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
            fx.root
        );
        let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "[{n}] deploy the script verb: {body}");
        let out = fx.held("alice", "js", "", || delete_code_at(&fx)).await;
        let joined = out.join("\n");
        let told = joined.split(" | ").next().is_some_and(|l| l.contains("unavailable"));
        if !told || row(&fx, &o).contains_key(MEMBER) {
            wrong.push(format!("[{n}] the bound object"));
        }
        if !joined.contains("| ok") || !row(&fx, &p).contains_key(MEMBER) {
            wrong.push(format!("[{n}] another object"));
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

// ---- a shared value the call read -----------------------------------------------------------------------------

#[tokio::test]
async fn a_changed_shared_value_without_a_definition_is_unavailable() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            // With no removal the changed value is a conflict.
            for removal in [None, Some(How::CodeDelete), Some(How::PropsWrite)] {
                let n = format!("[{}] atomic={atomic} {removal:?}", b.name);
                let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                declare(&fx, &keep(&fx), "shared");
                let shared = |v: &str| {
                    let attrs = std::iter::once((MEMBER.to_string(), json!(v))).collect();
                    fx.st.store.put_attrs(&shared_key(&fx), &attrs).expect("the shared record");
                };
                shared(VALUE);
                let ops = format!("get {MEMBER}\nset {MEMBER} {NEW}\n{}", fx.hold());
                let out = held(&fx, &ops, || async {
                    shared(OTHER);
                    if let Some(how) = removal {
                        remove_for(&fx, how).await;
                    }
                })
                .await;
                assert_eq!(answers(&seen), ["ok", "ok", "ok"], "{n}: read and written before the change");
                let told = match removal {
                    None => is_conflict(&out),
                    Some(_) => refused_at_commit(&out),
                };
                if !told || row(&fx, &shared_key(&fx)).get(MEMBER) == Some(&json!(NEW)) {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The rule that covers the name now answers a caller it refuses.
#[tokio::test]
async fn a_shared_write_the_rule_in_force_refuses_is_forbidden() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            declare(&fx, &keep(&fx), "shared");
            let ops = format!("set {MEMBER} {NEW}\n{}", fx.hold());
            let out = held(&fx, &ops, || async {
                open_rules(&fx.exec, &keep(&fx));
                set_props(&fx.exec, &keep(&fx), vec![record("instance", &["public"], &["sub:nobody"])]);
            })
            .await;
            assert_eq!(answers(&seen), ["ok", "ok"], "{n}: written before the change");
            if !is_forbidden(&out) || row(&fx, &shared_key(&fx)).contains_key(MEMBER) {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

// ---- native declarations --------------------------------------------------------------------------------------

#[tokio::test]
async fn a_shared_name_only_a_native_declares_counts_until_it_is_removed() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for remove in [false, true] {
                let n = format!("[{}] atomic={atomic} remove={remove}", b.name);
                let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                fx.exec.register_native_verb(
                    &keep(&fx),
                    action_spec(vec![native_prop(PropScope::Shared)]),
                    writer(Seen::default()),
                );
                let ops = format!("set {MEMBER} {NEW}\n{}", fx.hold());
                let at = format!("{}/{{id}}", fx.root);
                let out = held(&fx, &ops, || async {
                    if remove {
                        assert!(fx.exec.registry().remove_native(&at, "keep"), "{n}: the native was there");
                    }
                })
                .await;
                assert_eq!(answers(&seen), ["ok", "ok"], "{n}: written before the removal");
                let stored = row(&fx, &shared_key(&fx)).contains_key(MEMBER);
                let ok = if remove { refused_at_commit(&out) && !stored } else { out.is_ok() && stored };
                if !ok {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Objects `{root}`, `{root}/o` and a writer of the pattern on node `a`. The root is the anchor strict binding asks
/// for.
fn seeded(a: &Node, root: &str) -> Seen {
    a.put(root);
    a.put(&format!("{root}/o"));
    register_writer(&a.exec, &format!("{root}/{{id}}:w"))
}

/// A prefix of this run, since a database is shared.
fn tag(prefix: &str) -> String {
    let unique = crate::tests::grants_tests::uniq(prefix);
    unique.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase()
}

#[tokio::test(flavor = "multi_thread")]
// Held across awaits: it only keeps the tests that reset the database out.
#[allow(clippy::await_holding_lock)]
async fn a_native_declaration_counts_on_a_host_with_several_nodes() {
    #[cfg(feature = "postgres")]
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let mut wrong = Vec::new();
    for atomic in LEVELS {
        for remove in [false, true] {
            for (name, _pools, a, _b) in worlds(atomic) {
                let n = format!("[{name}] atomic={atomic} remove={remove}");
                let root = tag("nv");
                let seen = seeded(&a, &root);
                let (keep, gate) = (format!("{root}/{{id}}:keep"), format!("{root}g"));
                a.exec.register_native_verb(
                    &keep,
                    action_spec(vec![native_prop(PropScope::Shared)]),
                    writer(Seen::default()),
                );
                let ops = format!("set {MEMBER} {NEW}\nhold {gate}");
                let at = format!("{root}/{{id}}");
                let out = a
                    .held(&gate, &format!("{root}/o:w"), &ops, || {
                        if remove {
                            assert!(a.exec.registry().remove_native(&at, "keep"), "{n}: the native was there");
                        }
                    })
                    .await;
                assert_eq!(answers(&seen)[0], "ok", "{n}: the write was made");
                let row = a.st.store.get_attrs(&format!("@shared/{at}")).expect("read");
                let stored = row.contains_key(MEMBER);
                let ok = if remove { refused_at_commit(&out) && !stored } else { out.is_ok() && stored };
                if !ok {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

// ---- a removal made on another node ---------------------------------------------------------------------------

/// An instance name is judged by what this node has loaded; a shared name by the declarations in the store.
#[tokio::test(flavor = "multi_thread")]
// Held across awaits: it only keeps the tests that reset the database out.
#[allow(clippy::await_holding_lock)]
async fn a_removal_on_another_node_before_and_after_this_node_loads_it() {
    #[cfg(feature = "postgres")]
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let mut wrong = Vec::new();
    for atomic in LEVELS {
        for scope in ["instance", "shared"] {
            for loaded in [false, true] {
                for (name, _pools, a, b) in worlds(atomic) {
                    let n = format!("[{name}] atomic={atomic} {scope} loaded={loaded}");
                    let root = tag("rn");
                    let seen = seeded(&a, &root);
                    let (keep, gate) = (format!("{root}/{{id}}:keep"), format!("{root}g"));
                    deploy_declarer(&a.exec, &keep);
                    set_props(&a.exec, &keep, vec![record(scope, &["owner"], &["public"])]);
                    let ops = format!("set {MEMBER} {NEW}\nhold {gate}");
                    let out = a
                        .held(&gate, &format!("{root}/o:w"), &ops, || {
                            b.exec.refresh_held(&keep).expect("load on the other node");
                            open_rules(&b.exec, &keep);
                            let (status, body) = b.request("DELETE", &format!("{root}/%7Bid%7D:keep/code"), "");
                            assert_eq!(status, axum::http::StatusCode::NO_CONTENT, "{n}: remove there: {body}");
                            if loaded {
                                a.exec.refresh_held(&keep).expect("load on this node");
                            }
                        })
                        .await;
                    assert_eq!(answers(&seen)[0], "ok", "{n}: the write was made");
                    let key = match scope {
                        "shared" => format!("@shared/{root}/{{id}}"),
                        _ => format!("{root}/o"),
                    };
                    let stored = a.st.store.get_attrs(&key).expect("read").contains_key(MEMBER);
                    let ok = if loaded || scope == "shared" {
                        refused_at_commit(&out) && !stored
                    } else {
                        out.is_ok() && stored
                    };
                    if !ok {
                        wrong.push(n);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

// ---- a swap compared with an inherited value ------------------------------------------------------------------

/// The declaration changes while the compare reads the holder, in a way a second compare would accept.
#[tokio::test]
async fn a_swap_compared_with_an_inherited_value_is_not_repeated() {
    let mut wrong = Vec::new();
    for b in backends() {
        for change in [false, true] {
            let n = format!("[{}] change={change}", b.name);
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let parent = format!("{}/ws", fx.root);
            let child = format!("{parent}/o");
            fx.put(&parent, json!({ "x": "1", MEMBER: VALUE })).await;
            fx.put(&child, json!({ "x": "1" })).await;
            let keep = format!("{child}:keep");
            deploy_declarer(&fx.exec, &keep);
            let rule = |write: &[&str]| PropertyDefRecord { inherit: true, ..record("instance", &["public"], write) };
            set_props(&fx.exec, &keep, vec![rule(&["public"])]);
            let (reached_tx, reached) = std::sync::mpsc::channel();
            let (release, held_read) = std::sync::mpsc::channel::<()>();
            fx.fault.after_next_get_attrs(
                &parent,
                Box::new(move || {
                    let _ = reached_tx.send(());
                    let _ = held_read.recv_timeout(Duration::from_secs(30));
                }),
            );
            let (exec, at) = (fx.exec.clone(), child.clone());
            let th = std::thread::spawn(move || {
                exec.object_set_at_if(&at, MEMBER, json!(NEW), Some(json!(VALUE)), &principal("alice"))
            });
            assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "{n}: the holder was never read");
            let since = Instant::now();
            if change {
                set_props(&fx.exec, &keep, vec![rule(&["public", "owner"])]);
            }
            assert_still_parked(since);
            release.send(()).expect("the read is still held");
            let out = th.join().expect("swap thread");
            let stored = row(&fx, &child).contains_key(MEMBER);
            let ok = if change { refused_at_commit(&out) && !stored } else { out.is_ok() && stored };
            if !ok {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

// ---- the store reads of an unchanged commit -------------------------------------------------------------------

/// Declaration reads a call makes with the write `op`.
async fn declaration_reads(a: &Node, gate: &str, route: &str, op: &str) -> usize {
    let count = || a.fault.route_scans() + a.fault.deployment_reads() + a.fault.declaration_visits();
    let before = count();
    let ops = format!("{op}\nhold {gate}");
    let out = a.held(gate, route, &ops, || {}).await;
    assert!(out.is_ok(), "the call commits: {out:?}");
    count() - before
}

/// With nothing changed a commit reads no declaration from the store, except for a shared value on a host with
/// several nodes.
#[tokio::test(flavor = "multi_thread")]
// Held across awaits: it only keeps the tests that reset the database out.
#[allow(clippy::await_holding_lock)]
async fn an_unchanged_commit_adds_no_declaration_read() {
    #[cfg(feature = "postgres")]
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, _seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            declare(&fx, &keep(&fx), "shared");
            deploy_declarer(&fx.exec, &format!("{}/{{id}}:keepn", fx.root));
            let instance =
                PropertyDefRecord { name: "beside".to_string(), ..record("instance", &["owner"], &["public"]) };
            set_props(&fx.exec, &format!("{}/{{id}}:keepn", fx.root), vec![instance]);
            let count = || fx.fault.route_scans() + fx.fault.deployment_reads() + fx.fault.declaration_visits();
            let mut reads = Vec::new();
            for op in ["get x".to_string(), format!("set beside {NEW}"), format!("set {MEMBER} {NEW}")] {
                let before = count();
                let out = held(&fx, &format!("{op}\n{}", fx.hold()), || async {}).await;
                assert!(out.is_ok(), "{n}: the call commits: {out:?}");
                reads.push(count() - before);
            }
            assert_eq!(reads[1], reads[0], "{n}: an instance write");
            assert_eq!(reads[2], reads[0], "{n}: a shared write on one node");
        }
    }
    for atomic in LEVELS {
        for (name, _pools, a, _b) in worlds(atomic) {
            let n = format!("[{name}] atomic={atomic}");
            let root = tag("rc");
            let _seen = seeded(&a, &root);
            let keep = format!("{root}/{{id}}:keep");
            deploy_declarer(&a.exec, &keep);
            set_props(&a.exec, &keep, vec![record("instance", &["owner"], &["public"])]);
            let (gate, route) = (format!("{root}g"), format!("{root}/o:w"));
            let apart = PropertyDefRecord { name: "apart".to_string(), ..record("shared", &["owner"], &["public"]) };
            let keepn = format!("{root}/{{id}}:keepn");
            deploy_declarer(&a.exec, &keepn);
            set_props(&a.exec, &keepn, vec![apart]);
            let none = declaration_reads(&a, &gate, &route, "get x").await;
            let shared = declaration_reads(&a, &gate, &route, &format!("set apart {NEW}")).await;
            assert!(shared > none, "{n}: control: a shared write reads the declarations: {shared} and {none}");
            let instance = declaration_reads(&a, &gate, &route, &format!("set {MEMBER} {NEW}")).await;
            assert_eq!(instance, none, "{n}: an instance write on several nodes");
        }
    }
}
