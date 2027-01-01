//! More cases of a running verb answering a read by the declaration in force (ADR-0080): which declaration changes
//! during the run, which verb reads, and what the call wrote itself.
//!
//! Every held case parks the invocation on a read of a gate object, so no case depends on timing. Each table runs
//! on every store and reports all its wrong answers at once, without printing what a read returned.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::{AclRecord, PropertyDefRecord};
use crate::tests::grants_tests::{backends, token};
use crate::tests::running_read_rules_tests::{
    assert_still_parked, open_rules, principal, register_recording, script, Cfg, Fx, MEMBER, NONE, VALUE,
};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec, VerbKind};

pub(super) const OTHER: &str = "fixture-other-8";
const OWN: &str = "fixture-own-9";

/// A declaring verb, by where its route sits: the object pattern, the object itself, or the parent.
#[derive(Clone, Copy)]
pub(super) enum At {
    Pattern,
    Literal,
    Wide,
}

pub(super) fn route(fx: &Fx, at: At) -> String {
    match at {
        At::Pattern => format!("{}/{{id}}:keep", fx.root),
        At::Literal => format!("{}/o:keep2", fx.root),
        At::Wide => format!("{}:wide", fx.root),
    }
}

/// Declares MEMBER at `route`, deploying a verb of alice's there first when there is none.
pub(super) fn declare(fx: &Fx, route: &str, scope: &str, inherit: bool, read: &[&str], write: &[&str]) {
    if fx.st.store.deployment(route).expect("deployment read").is_none() {
        deploy_declarer(fx, route);
    }
    let strings = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let prop = PropertyDefRecord {
        name: MEMBER.to_string(),
        scope: scope.to_string(),
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit,
        acl: AclRecord { read: strings(read), write: strings(write) },
    };
    set_props(fx, route, vec![prop]);
}

pub(super) fn deploy_declarer(fx: &Fx, route: &str) {
    let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
    o.policy = crate::policy::Policy::default_for("alice");
    o.deployed_by = Some("alice".to_string());
    fx.exec
        .deploy(route, &crate::tests::link_at_deploy_tests::verb_component(""), o)
        .expect("deploy the declaring verb");
}

pub(super) fn set_props(fx: &Fx, route: &str, props: Vec<PropertyDefRecord>) {
    let wrote = fx.exec.set_properties(route, props, Some("alice".to_string()), None);
    assert!(matches!(wrote, Some(Ok(crate::executors::PropsWrite::Saved(_)))), "setup: declare the member");
}

#[derive(Clone, Copy)]
enum Step {
    /// Alice removes the value from the object.
    Erase,
    /// Alice replaces the object with `reader` and a value.
    Store {
        reader: &'static str,
        value: &'static str,
    },
    Declare(At, &'static [&'static str]),
    DeclareShared(&'static [&'static str]),
    Remove(At),
    /// The declaring verb at the pattern moves from alice to bob.
    Reown,
    /// Alice runs the script verb with these commands.
    AsAlice(&'static str),
}

async fn apply(fx: &Fx, steps: &[Step]) {
    for step in steps {
        match *step {
            Step::Erase => fx.put(&fx.o(), json!({ "x": "1", MEMBER: null })).await,
            Step::Store { reader, value } => {
                fx.put(&fx.o(), json!({ "x": "1", "reader": reader, MEMBER: value })).await
            }
            Step::Declare(at, read) => declare(fx, &route(fx, at), "instance", false, read, &["owner"]),
            Step::DeclareShared(read) => declare(fx, &route(fx, At::Pattern), "shared", false, read, &["owner"]),
            Step::Remove(at) => {
                let r = route(fx, at);
                open_rules(&fx.exec, &r);
                let (status, body) = fx.send("DELETE", &format!("{r}/code"), "application/json", "").await;
                assert_eq!(status, StatusCode::NO_CONTENT, "remove a declaring verb: {body}");
            }
            Step::Reown => {
                let moved = fx.exec.reown(&route(fx, At::Pattern), "alice", "bob");
                assert!(matches!(moved, Some(Ok(_))), "setup: move the declaring verb");
            }
            Step::AsAlice(ops) => {
                let out = fx.run("alice", "run", ops);
                assert!(out.iter().all(|l| l == "ok"), "setup: alice's commands");
            }
        }
    }
}

struct Case {
    name: &'static str,
    setup: &'static [Step],
    during: &'static [Step],
    want: &'static str,
}

/// Runs each case as bob: `get` of the member after the hold.
async fn check(cases: &[Case]) {
    let mut wrong = Vec::new();
    for b in backends() {
        for c in cases {
            for atomic in [false, true] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                apply(&fx, c.setup).await;
                let ops = format!("{}\nget {MEMBER}", fx.hold());
                let out = fx.held("bob", "run", &ops, || apply(&fx, c.during)).await;
                if out[1] != c.want {
                    wrong.push(format!("[{}] {} atomic={atomic}", b.name, c.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

const OWNER: &[&str] = &["owner"];
const PUBLIC: &[&str] = &["public"];
const BOB: &[&str] = &["sub:bob"];
const PROP: &[&str] = &["prop:reader"];
const SEEDED: Step = Step::Store { reader: "bob", value: VALUE };
const DECLARED: Step = Step::Declare(At::Pattern, OWNER);

#[tokio::test]
async fn a_running_verb_answers_from_the_store_after_the_rule_changes() {
    check(&[
        Case {
            name: "looser redeploy",
            setup: &[DECLARED, SEEDED],
            during: &[Step::Erase, Step::Declare(At::Pattern, PUBLIC)],
            want: NONE,
        },
        Case {
            name: "a wider rule takes over",
            setup: &[DECLARED, Step::Declare(At::Wide, PUBLIC), SEEDED],
            during: &[Step::Erase, Step::Remove(At::Pattern)],
            want: NONE,
        },
        Case {
            name: "a narrower rule that admits the caller takes over",
            setup: &[DECLARED, SEEDED],
            during: &[Step::Erase, Step::Declare(At::Literal, BOB), Step::Remove(At::Pattern)],
            want: NONE,
        },
        Case {
            name: "control: a narrower rule that refuses the caller takes over",
            setup: &[DECLARED, SEEDED],
            during: &[Step::Erase, Step::Declare(At::Literal, OWNER), Step::Remove(At::Pattern)],
            want: NONE,
        },
        Case {
            name: "delete and redeploy on the same route, looser",
            setup: &[DECLARED, SEEDED],
            during: &[Step::Erase, Step::Remove(At::Pattern), Step::Declare(At::Pattern, PUBLIC)],
            want: NONE,
        },
        Case {
            name: "control: delete and redeploy on the same route, same rule",
            setup: &[DECLARED, SEEDED],
            during: &[Step::Erase, Step::Remove(At::Pattern), DECLARED],
            want: NONE,
        },
    ])
    .await;
}

#[tokio::test]
async fn a_running_verb_follows_the_removal_of_one_of_two_rules() {
    const BOTH: &[Step] = &[DECLARED, Step::Declare(At::Literal, PUBLIC), SEEDED];
    check(&[
        Case { name: "value erased", setup: BOTH, during: &[Step::Erase, Step::Remove(At::Pattern)], want: NONE },
        Case { name: "control: value stored", setup: BOTH, during: &[Step::Remove(At::Pattern)], want: VALUE },
    ])
    .await;
}

#[tokio::test]
async fn a_running_verb_follows_a_change_to_the_rule_of_its_shared_state() {
    const SHARED: &[Step] = &[Step::DeclareShared(OWNER), Step::AsAlice("set closed fixture-value-7")];
    const ERASE: Step = Step::AsAlice("remove closed");
    check(&[
        Case {
            name: "erased, then a looser rule",
            setup: SHARED,
            during: &[ERASE, Step::DeclareShared(PUBLIC)],
            want: NONE,
        },
        Case {
            name: "control: stored, a looser rule",
            setup: SHARED,
            during: &[Step::DeclareShared(PUBLIC)],
            want: VALUE,
        },
        Case { name: "erased, then a new verb owner", setup: SHARED, during: &[ERASE, Step::Reown], want: NONE },
        Case { name: "control: stored, a new verb owner", setup: SHARED, during: &[Step::Reown], want: VALUE },
        Case { name: "control: no change", setup: SHARED, during: &[], want: NONE },
    ])
    .await;
}

#[tokio::test]
async fn a_running_verb_judges_a_prop_matcher_on_the_stored_object() {
    const TO_PROP: Step = Step::Declare(At::Pattern, PROP);
    check(&[
        Case {
            name: "the stored object no longer names the caller",
            setup: &[DECLARED, SEEDED],
            during: &[Step::Store { reader: "carol", value: VALUE }, TO_PROP],
            want: NONE,
        },
        Case {
            name: "the stored object now names the caller",
            setup: &[DECLARED, Step::Store { reader: "carol", value: VALUE }],
            during: &[SEEDED, TO_PROP],
            want: VALUE,
        },
        Case {
            name: "control: it named the caller all along",
            setup: &[DECLARED, SEEDED],
            during: &[TO_PROP],
            want: VALUE,
        },
        Case {
            name: "control: it never named the caller",
            setup: &[DECLARED, Step::Store { reader: "carol", value: VALUE }],
            during: &[TO_PROP],
            want: NONE,
        },
    ])
    .await;
}

/// At the atomic level a verb that wrote to another object reads that object from the copy it took then.
#[tokio::test]
async fn a_held_object_answers_from_the_store_after_the_rule_is_opened() {
    let mut wrong = Vec::new();
    for b in backends() {
        for erase in [true, false] {
            let fx = Fx::new(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
            let keep = fx.seeded(OWNER).await;
            let (home, o) = (format!("{}/home", fx.root), fx.o());
            fx.put(&home, json!({ "x": "1" })).await;
            let ops = format!("setat {o} note n\n{}\ngetat {o} {MEMBER}", fx.hold());
            let out = fx
                .held_at("bob", &format!("{home}:run"), &ops, || async {
                    if erase {
                        fx.put(&o, json!({ "x": "1", MEMBER: null })).await;
                    }
                    declare(&fx, &keep, "instance", false, PUBLIC, &["owner"]);
                })
                .await;
            assert!(out[0] == "ok", "[{}] the write took its copy", b.name);
            let want = if erase { NONE } else { VALUE };
            if out[2] != want {
                wrong.push(format!("[{}] erase={erase}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The value sits on a parent the call holds a write to, under two rules of the child that let it be inherited.
#[tokio::test]
async fn a_held_ancestor_answers_from_the_store_after_the_rule_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for erase in [true, false] {
            for from_bound in [true, false] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
                let (ws, o) = (format!("{}/ws", fx.root), format!("{}/ws/o", fx.root));
                let keep = format!("{}/ws/{{id}}:keep", fx.root);
                let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
                spec.granted_data = true;
                spec.limits.wall_clock_ms = 60_000;
                fx.exec.register_native_verb(&format!("{}/ws/{{id}}:run", fx.root), spec, script());
                declare(&fx, &keep, "instance", true, OWNER, &["owner"]);
                fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
                fx.put(&o, json!({ "x": "1" })).await;
                let home = if from_bound { o.clone() } else { format!("{}/home", fx.root) };
                if !from_bound {
                    fx.put(&home, json!({ "x": "1" })).await;
                }
                let read = if from_bound {
                    format!("get {MEMBER}\ngetat {o} {MEMBER}")
                } else {
                    format!("getat {o} {MEMBER}")
                };
                let ops = format!("setat {ws} note n\n{}\n{read}", fx.hold());
                let out = fx
                    .held_at("bob", &format!("{home}:run"), &ops, || async {
                        if erase {
                            fx.put(&ws, json!({ "x": "1", MEMBER: null })).await;
                        }
                        declare(&fx, &keep, "instance", true, PUBLIC, &["owner"]);
                    })
                    .await;
                assert!(out[0] == "ok", "[{}] the write took its copy of the parent", b.name);
                let want = if erase { NONE } else { VALUE };
                for (i, line) in out[2..].iter().enumerate() {
                    if line != want {
                        wrong.push(format!("[{}] erase={erase} bound={from_bound} read {i}", b.name));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The frame already holds a parent's value, from its load or from an earlier `get`: once the declaration of its
/// name changes, it is read from the store again.
#[tokio::test]
async fn a_held_inherited_value_is_read_again_after_the_rule_changes() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (erase, at_load, atomic) in [true, false]
            .into_iter()
            .flat_map(|e| [(e, true, false), (e, false, false), (e, true, true), (e, false, true)])
        {
            let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let (ws, o) = (format!("{}/ws", fx.root), format!("{}/ws/o", fx.root));
            // The run verb's own declaration holds the name on the pattern, so the other one sits on
            // the object's own path (ADR-0220).
            let keep = match at_load {
                true => format!("{o}:keep"),
                false => format!("{}/ws/{{id}}:keep", fx.root),
            };
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            spec.limits.wall_clock_ms = 60_000;
            // A member the running verb declares itself is taken at load.
            if at_load {
                spec.data_properties = vec![crate::policy::PropertyDef {
                    name: MEMBER.to_string(),
                    scope: crate::policy::PropScope::Instance,
                    final_: false,
                    ty: None,
                    default: None,
                    max_bytes: None,
                    inherit: true,
                    acl: crate::policy::PropAcl::default_acl(),
                }];
            }
            fx.exec.register_native_verb(&format!("{}/ws/{{id}}:run", fx.root), spec, script());
            declare(&fx, &keep, "instance", true, PUBLIC, &["owner"]);
            fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
            fx.put(&o, json!({ "x": "1" })).await;
            let hold = fx.hold();
            let ops =
                if at_load { format!("{hold}\nget {MEMBER}") } else { format!("get {MEMBER}\n{hold}\nget {MEMBER}") };
            let out = fx
                .held_at("bob", &format!("{o}:run"), &ops, || async {
                    if erase {
                        fx.put(&ws, json!({ "x": "1", MEMBER: null })).await;
                    }
                    declare(&fx, &keep, "instance", true, &["public", "owner"], &["owner"]);
                })
                .await;
            assert!(at_load || out[0] == VALUE, "[{}] the first read admits the parent's value", b.name);
            let want = if erase { NONE } else { VALUE };
            if out.last().map(String::as_str) != Some(want) {
                wrong.push(format!("[{}] erase={erase} at_load={at_load} atomic={atomic}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[derive(Clone, Copy, Debug)]
enum Change {
    None,
    Removed,
    Opened,
}

/// An HTTP-shaped verb holds a foreign write at either consistency level.
#[tokio::test]
async fn an_http_verb_reads_a_held_object_under_the_rule_in_force() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (who, change, want) in [
                ("alice", Change::None, VALUE),
                ("bob", Change::None, NONE),
                ("bob", Change::Removed, NONE),
                ("bob", Change::Opened, NONE),
            ] {
                let fx = Fx::new(b.store.clone(), Cfg { atomic, http: true, ..Cfg::default() }).await;
                crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
                crate::discovery::refresh_advertised_features(&fx.st);
                let keep = fx.seeded(OWNER).await;
                let (home, o, gate) = (format!("{}/home", fx.root), fx.o(), fx.gate());
                fx.put(&home, json!({ "x": "1" })).await;
                let source = format!(
                    r#"function handle(i){{ obj.setAt("{o}","note","n"); obj.getAt("{gate}","x");
                        var v=obj.getAt("{o}","{MEMBER}");
                        return {{status:200, body:(v===null||v===undefined)?"{NONE}":String(v)}}; }}"#
                );
                let query = format!(
                    "modules?verb={}/{{id}}:peek&kind=action&exec=public&object=allow&http=true&lang=text/javascript&wall_ms=30000",
                    fx.root
                );
                let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
                assert_eq!(status, StatusCode::CREATED, "deploy the HTTP verb: {body}");

                let park = fx.fault.park_next_get_attrs(&gate);
                let (st, uri) = (fx.st.clone(), format!("/act/{home}:peek"));
                let th = std::thread::spawn(move || {
                    let rt = tokio::runtime::Runtime::new().expect("runtime");
                    rt.block_on(async move {
                        let req = Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from("{}"))
                            .expect("request");
                        let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                        let status = resp.status();
                        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                        (status, String::from_utf8_lossy(&bytes).to_string())
                    })
                });
                assert!(
                    park.wait_reached(std::time::Duration::from_secs(60)),
                    "the verb never reached its gate read, so the case would be vacuous"
                );
                let parked = Instant::now();
                match change {
                    Change::None => {}
                    Change::Removed => fx.erase_and_remove(&keep).await,
                    Change::Opened => {
                        fx.put(&o, json!({ "x": "1", MEMBER: null })).await;
                        declare(&fx, &keep, "instance", false, PUBLIC, &["owner"]);
                    }
                }
                assert_still_parked(parked);
                park.release();
                let (status, body) = th.join().expect("request thread");
                assert_eq!(status, StatusCode::OK, "[{}] the HTTP verb answers", b.name);
                if body != want {
                    wrong.push(format!("[{}] atomic={atomic} who={who} change={change:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A `:get` accessor is dispatched by a plain GET; it reads a structured value here.
#[tokio::test]
async fn an_accessor_verb_reads_under_the_rule_in_force() {
    let mut wrong = Vec::new();
    for b in backends() {
        for (who, change, gets) in [("alice", false, true), ("bob", false, false), ("bob", true, false)] {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let mut spec = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            spec.limits.wall_clock_ms = 60_000;
            let gate = fx.gate();
            fx.exec.register_native_verb(
                &format!("{}/{{id}}:get", fx.root),
                spec,
                Arc::new(move |ctx: &mut NativeCtx| {
                    ctx.get_at(&gate, "x")?;
                    let v = ctx.get_value(MEMBER)?;
                    Ok(v.map_or_else(|| NONE.to_string(), |v| v.to_string()).into_bytes())
                }),
            );
            let keep = route(&fx, At::Pattern);
            declare(&fx, &keep, "instance", false, OWNER, &["owner"]);
            fx.put(&fx.o(), json!({ "x": "1", MEMBER: { "n": VALUE } })).await;

            let park = fx.fault.park_next_get_attrs(&fx.gate());
            let (st, uri) = (fx.st.clone(), format!("/act/{}", fx.o()));
            let th = std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().expect("runtime");
                rt.block_on(async move {
                    let req = Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
                        .body(Body::empty())
                        .expect("request");
                    let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                    let status = resp.status();
                    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                    (status, String::from_utf8_lossy(&bytes).to_string())
                })
            });
            assert!(
                park.wait_reached(std::time::Duration::from_secs(60)),
                "the accessor never reached its gate read, so the case would be vacuous"
            );
            let parked = Instant::now();
            if change {
                fx.erase_and_remove(&keep).await;
            }
            assert_still_parked(parked);
            park.release();
            let (status, body) = th.join().expect("request thread");
            assert_eq!(status, StatusCode::OK, "[{}] the accessor answers", b.name);
            if body.contains(VALUE) != gets || (!gets && body != NONE) {
                wrong.push(format!("[{}] who={who} change={change}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The store now holds another value under an open rule; the call still reads what it did itself.
#[tokio::test]
async fn a_running_verb_reads_its_own_set_and_removal_after_the_rule_changes() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        let keep = route(&fx, At::Pattern);
        for (first, want) in [(format!("set {MEMBER} {OWN}"), OWN), (format!("remove {MEMBER}"), NONE)] {
            declare(&fx, &keep, "instance", false, OWNER, &["owner"]);
            fx.put(&fx.o(), json!({ "x": "1", MEMBER: VALUE })).await;
            let ops = format!("{first}\n{}\nget {MEMBER}", fx.hold());
            let out = fx
                .held("alice", "run", &ops, || async {
                    fx.put(&fx.o(), json!({ "x": "1", MEMBER: OTHER })).await;
                    declare(&fx, &keep, "instance", false, PUBLIC, &["owner"]);
                })
                .await;
            assert!(out[0] == "ok" && out[2] == want, "[{}] the call reads its own write", b.name);
        }
    }
}

#[tokio::test]
async fn a_script_verb_reads_its_own_swap_after_the_rule_changes() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let keep = route(&fx, At::Pattern);
        declare(&fx, &keep, "instance", false, OWNER, &["owner"]);
        fx.put(&fx.o(), json!({ "x": "1" })).await;
        let (o, gate) = (fx.o(), fx.gate());
        let source = format!(
            r#"function invoke(i){{ obj.setAtIf("{o}","{MEMBER}","{OWN}"); obj.getAt("{gate}","x");
                return String(obj.get("{MEMBER}")); }}"#
        );
        let query = format!(
            "modules?verb={}/{{id}}:swap&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
            fx.root
        );
        let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
        assert_eq!(status, StatusCode::CREATED, "deploy the script verb: {body}");
        let out = fx
            .held("alice", "swap", "", || async {
                let stored = fx.st.store.get_attrs(&fx.o()).expect("read");
                assert!(stored.get(MEMBER) == Some(&Value::from(OWN)), "the swap is committed before the change");
                fx.put(&fx.o(), json!({ "x": "1", MEMBER: OTHER })).await;
                declare(&fx, &keep, "instance", false, PUBLIC, &["owner"]);
            })
            .await;
        assert!(out[0].contains(OWN) && !out[0].contains(OTHER), "[{}] the call reads its own swap", b.name);
    }
}

/// A name whose scope changes during the call: what the call wrote under one scope is not its own write under the
/// other, so the other is read from the store.
#[tokio::test]
async fn a_write_in_one_scope_is_not_the_calls_write_in_the_other() {
    const WRITERS: &[&str] = &["owner", "sub:bob"];
    let mut wrong = Vec::new();
    for b in backends() {
        for (first, other) in [("instance", "shared"), ("shared", "instance")] {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let keep = route(&fx, At::Pattern);
            declare(&fx, &keep, first, false, OWNER, WRITERS);
            fx.put(&fx.o(), json!({ "x": "1" })).await;
            let stored = fx.run("alice", "run", &format!("set {MEMBER} {VALUE}"));
            assert!(stored == ["ok"], "[{}] {first}: setup stores the value", b.name);

            let second = format!("{}h", fx.root);
            fx.put(&second, json!({ "x": "1" })).await;
            let seen = register_recording(&fx.exec, &format!("{}/{{id}}:rec", fx.root));
            let input = format!("{}\nset {MEMBER} {OWN}\nhold {second}\nget {MEMBER}", fx.hold());
            let first_park = fx.fault.park_next_get_attrs(&fx.gate());
            let exec = fx.exec.clone();
            let call = format!("{}:rec", fx.o());
            let th = std::thread::spawn(move || {
                exec.invoke(&call, Some(VerbKind::Action), &principal("bob"), input.into_bytes()).map(|_| ())
            });
            assert!(first_park.wait_reached(Duration::from_secs(60)), "the first hold did not fire");
            let parked = Instant::now();
            assert!(fx.run("alice", "run", &format!("remove {MEMBER}")) == ["ok"], "setup: remove the value");
            declare(&fx, &keep, other, false, OWNER, WRITERS);
            let second_park = fx.fault.park_next_get_attrs(&second);
            assert_still_parked(parked);
            first_park.release();
            assert!(second_park.wait_reached(Duration::from_secs(60)), "the second hold did not fire");
            let parked = Instant::now();
            declare(&fx, &keep, first, false, PUBLIC, WRITERS);
            assert_still_parked(parked);
            second_park.release();
            let _commit = th.join().expect("invocation thread");
            let out = seen.lock().expect("answers").clone();
            assert!(out.len() == 4 && out[1] == "ok", "[{}] {first}: the call wrote the {other} scope", b.name);
            if out[3] != NONE {
                wrong.push(format!("[{}] loaded as {first}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
