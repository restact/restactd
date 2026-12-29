//! `object.update-at` and `object.update-at-if` (feature `object-update`): a write that needs an object
//! to be stored and never creates one.
//!
//! The fixture is the one of `object_remove_tests`, with its native verbs replaced by an interpreter
//! that also knows the two writes. Script lines, one result line each:
//! `upd path name value`, `updif path name value expected compare` (`-` is none), `big|setbig path name`,
//! `set name value`, `setat path name value`, `get name`, `getat path name`, `rm name`, `rmat path name`, `del`,
//! `delat path`, `fail`.
//! The `vrw_` tests deploy `examples/obj-remove-probe` for the WIT imports.
//! Every behaviour test loops `backends`. Process isolation is covered black-box.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::object_remove_tests::{
    code, declared, have_probe, have_runner, line_of, pdef, principal, Fx, OPEN, OWNER_ONLY, PUBLIC_READ,
};
use super::secret_seal_tests::{rig_with, Opts};
use crate::policy::{PropScope, PropertyDef, Subject};
use crate::store::{Attrs, Store};
use crate::tests::grants_tests::backends;
use crate::wasm_exec::{invoke_error_to_ie, InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
use crate::write_scope::{with_invoke_write_scope, WriteScope, REFUSAL};

fn interpreter() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let mut out: Vec<String> = Vec::new();
        for line in input.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = line.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let opt = |i: usize| Some(a(i)).filter(|v| !v.is_empty() && *v != "-");
            let huge = || "x".repeat(crate::wasm_exec::MAX_OBJECT_BYTES + 1);
            let res = match w[0] {
                "upd" => line_of(ctx.update_at(a(1), a(2), a(3))),
                "updif" => line_of(ctx.update_at_if(a(1), a(2), a(3), opt(4), opt(5))),
                "big" => line_of(ctx.update_at(a(1), a(2), &huge())),
                "setbig" => line_of(ctx.set_at(a(1), a(2), &huge())),
                "set" => line_of(ctx.set(a(1), a(2))),
                "setat" => line_of(ctx.set_at(a(1), a(2), a(3))),
                "get" => ctx.get(a(1)).unwrap().unwrap_or_else(|| "<none>".into()),
                "getat" => ctx.get_at(a(1), a(2)).unwrap().unwrap_or_else(|| "<none>".into()),
                "rm" => line_of(ctx.remove(a(1))),
                "rmat" => line_of(ctx.remove_at(a(1), a(2))),
                "del" => line_of(ctx.delete()),
                "delat" => line_of(ctx.delete_at(a(1))),
                "fail" => return Err(crate::InvocationError { code: "probe-failed".into(), message: "asked".into() }),
                other => format!("ERR:invalid-input:unknown command {other}"),
            };
            out.push(res);
        }
        Ok(out.join("\n").into_bytes())
    })
}

/// `secret` and `sealed` are writable by anyone and readable by alice alone; `sealed` is `final`.
fn props(child: bool) -> Vec<PropertyDef> {
    let mut v = declared(child);
    for (name, final_) in [("secret", false), ("sealed", true)] {
        let mut p = pdef(name, PropScope::Instance, final_, false, None, Subject::Public);
        p.acl.read = vec![Subject::Sub("alice".into())];
        v.push(p);
    }
    let mut shut = pdef("shut", PropScope::Instance, true, false, None, Subject::Sub("nobody".into()));
    shut.acl.read = vec![Subject::Sub("alice".into())];
    v.push(shut);
    v
}

fn install(fx: Fx) -> Fx {
    for (pattern, child) in [(format!("{}/{{id}}", fx.root), false), (format!("{}/{{p}}/{{c}}", fx.root), true)] {
        for (verb, kind, data, owner) in [
            ("run", VerbKind::Action, true, false),
            ("frun", VerbKind::Function, true, false),
            ("nogrant", VerbKind::Action, false, false),
            ("orun", VerbKind::Action, true, true),
        ] {
            let mut s = NativeVerbSpec::new(kind, crate::policy::Policy::default_for("alice"));
            s.granted_data = data;
            s.runs_as_owner = owner;
            s.limits.wall_clock_ms = 60_000;
            s.data_properties = props(child);
            fx.exec.register_native_verb(&format!("{pattern}:{verb}"), s, interpreter());
        }
    }
    fx
}

async fn fixture(store: Arc<dyn Store>, atomic: bool, runner: Option<&str>) -> Fx {
    install(Fx::new(store, atomic, runner).await)
}

fn norm(line: &str, path: &str) -> String {
    line.replace(path, "<P>")
}

fn codes(out: &[String]) -> Vec<&str> {
    out.iter().map(|l| if l.starts_with("ERR:") { code(l) } else { l.as_str() }).collect()
}

async fn assert_no_object(fx: &Fx, path: &str, n: &str) {
    assert!(fx.stored(path).is_none(), "[{n}] {path} has no stored record");
    let r = fx.get(Some(&fx.alice), path).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {path} was not created: {}", r.body);
}

async fn delete(fx: &Fx, path: &str) {
    let r = fx.call("DELETE", path, Some(&fx.alice), None, "").await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "DELETE {path}: {}", r.body);
}

// ---------------------------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------------------------

async fn discovery_advertises_object_update_at_both_levels() {
    for atomic in [false, true] {
        for b in backends() {
            let fx = fixture(b.store.clone(), atomic, None).await;
            let req = Request::builder().method("GET").uri("/.well-known/restact").body(Body::empty()).unwrap();
            let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let doc: Value = serde_json::from_slice(&bytes).expect("discovery json");
            let features: Vec<&str> =
                doc["service"]["features"].as_array().expect("features").iter().filter_map(|v| v.as_str()).collect();
            assert!(features.contains(&"object-remove"), "[{}] fixture sanity: {features:?}", b.name);
            assert!(features.contains(&"object-update"), "[{} atomic={atomic}] {features:?}", b.name);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// What the call answers
// ---------------------------------------------------------------------------------------------

async fn an_absent_object_is_not_found_and_nothing_is_created() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (here, there) = (fx.p("abs-own"), fx.p("abs-far"));
            let out = fx.run("bob", "run", &here, &format!("upd {here} a 1\nupd {there} a 1"));
            assert_eq!(codes(&out), ["not-found", "not-found"], "[{n}] {out:?}");
            let out = fx.run(
                "bob",
                "run",
                &here,
                &format!("updif {here} a 1 - -\nupdif {there} a 1 - -\nupdif {there} a 1 x -"),
            );
            let want = if atomic { "unsupported-consistency" } else { "not-found" };
            assert_eq!(codes(&out), [want, want, want], "[{n}] {out:?}");
            for p in [&here, &there] {
                assert_no_object(&fx, p, &n).await;
                let t = fx.trace(p).await;
                assert_eq!((t.change_events, t.create_events), (0, 0), "[{n}] no event: {t:?}");
            }
        }
    }
}

/// A reader who may not write is told so; one who may not read gets the whole answer of an absent path,
/// also for an object with no `$policy`, which its owner alone reads.
async fn a_refused_write_answers_forbidden_to_a_reader_and_as_absent_to_anyone_else() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (home, readable, hidden, bare, free) =
                (fx.p("rw-home"), fx.p("rw-seen"), fx.p("rw-hidn"), fx.p("rw-bare"), fx.p("rw-free"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed_with_policy(&readable, json!({"a":"1"}), PUBLIC_READ).await;
            fx.seed_with_policy(&hidden, json!({"a":"1"}), OWNER_ONLY).await;
            fx.must_put(&fx.alice, &bare, r#"{"a":"1"}"#).await;
            let mut ops = vec!["upd {p} a 9"];
            if !atomic {
                ops.extend(["updif {p} a 9 1 -", "updif {p} a 9 2 -", "updif {p} a 9 - -"]);
            }
            for op in ops {
                // Each target once from another object and once as the verb's own.
                for own in [false, true] {
                    let ask = |p: &str| {
                        let at = if own { p } else { home.as_str() };
                        fx.run("bob", "run", at, &op.replace("{p}", p)).remove(0)
                    };
                    let absent = ask(&free);
                    assert_eq!(code(&absent), "not-found", "[{n}] own={own} {op}: absent: {absent}");
                    assert_eq!(code(&ask(&readable)), "forbidden", "[{n}] own={own} {op}: a reader");
                    for p in [&hidden, &bare] {
                        assert_eq!(p.len(), free.len(), "fixture: the paths have one length");
                        assert_eq!(norm(&ask(p), p), norm(&absent, &free), "[{n}] own={own} {op}: as an absent path");
                    }
                }
            }
            for p in [&readable, &hidden, &bare] {
                assert_eq!(fx.members(p).await, json!({"a":"1"}), "[{n}] {p} is unchanged");
            }
            assert_no_object(&fx, &free, &n).await;
        }
    }
}

async fn an_existing_object_takes_the_write_also_as_the_first_value_of_a_property() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("ex-home"), fx.p("ex-obj"));
        for p in [&home, &o] {
            fx.seed(p, json!({"a":"1"})).await;
        }
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!("upd {o} a 2\nupd {o} b 3\nupdif {o} a 4 2 -\nupdif {o} c 5 - -\nupd {home} d 6"),
        );
        assert_eq!(out, ["ok", "ok", "ok", "ok", "ok"], "[{n}]");
        assert_eq!(fx.members(&o).await, json!({"a":"4","b":"3","c":"5"}), "[{n}]");
        assert_eq!(fx.members(&home).await, json!({"a":"1","d":"6"}), "[{n}]");
    }
}

async fn a_value_that_differs_is_precondition_failed_and_nothing_is_written() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("df-home"), fx.p("df-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"a":"1"})).await;
        for at in [&home, &o] {
            let out = fx.run("bob", "run", at, &format!("updif {o} a 9 other -\nupdif {o} a 9 - -\nupdif {o} b 9 x -"));
            assert_eq!(codes(&out), ["precondition-failed"; 3], "[{n}] {out:?}");
        }
        assert_eq!(fx.members(&o).await, json!({"a":"1"}), "[{n}]");
    }
}

async fn compare_names_the_tested_property_and_is_not_written() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (home, o) = (fx.p("cm-home"), fx.p("cm-obj"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"state":"open","title":"t"})).await;
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!("updif {o} title x closed state\nupdif {o} title new open state\nupdif {o} title newer new -"),
        );
        assert_eq!(codes(&out), ["precondition-failed", "ok", "ok"], "[{n}] {out:?}");
        assert_eq!(fx.members(&o).await, json!({"state":"open","title":"newer"}), "[{n}]");
    }
}

/// The read check is made on the compared property: without it nothing is compared, the true value included.
async fn a_compared_property_the_caller_may_not_read_is_never_compared() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (home, o, sink) = (fx.p("cp-home"), fx.p("cp-obj"), fx.p("cp-sink"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"secret":"s","name":"n"})).await;
        let out = fx.run("bob", "run", &home, &format!("getat {o} secret\ngetat {o} name"));
        assert_eq!(out, ["<none>", "n"], "[{n}] control: bob reads name and not secret");
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!(
                "updif {o} name x s secret\nupdif {o} name x wrong secret\nupdif {o} name x - secret\n\
                 updif {o} secret x s -\nupdif {o} secret t n name\nupd {o} secret u"
            ),
        );
        assert_eq!(
            codes(&out),
            ["precondition-failed", "precondition-failed", "precondition-failed", "precondition-failed", "ok", "ok"],
            "[{n}] {out:?}"
        );
        assert_eq!(fx.members(&o).await, json!({"secret":"u","name":"n"}), "[{n}]");
        assert_eq!(fx.run("alice", "run", &home, &format!("updif {o} name m u secret")), ["ok"], "[{n}] control");
        // The same rule when the whole object is closed to reading.
        fx.seed_with_policy(&sink, json!({"a":"1"}), r#"{"read":["owner"],"write":["owner","sub:bob"]}"#).await;
        let out = fx.run("bob", "run", &home, &format!("upd {sink} a 2\nupdif {sink} a 3 2 -"));
        assert_eq!(codes(&out), ["ok", "precondition-failed"], "[{n}] {out:?}");
        assert_eq!(fx.members(&sink).await, json!({"a":"2"}), "[{n}]");
    }
}

async fn an_object_created_earlier_and_still_held_exists_for_update_at_only() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let o = fx.p("nw-own");
        let out = fx.run("bob", "run", &o, &format!("set a 1\nupdif {o} b 2 - -\nupd {o} b 2\nget b"));
        assert_eq!(codes(&out), ["ok", "not-found", "ok", "2"], "[{n}] {out:?}");
        assert_eq!(fx.members(&o).await, json!({"a":"1","b":"2"}), "[{n}]");

        let fx = fixture(b.store.clone(), true, None).await;
        let (home, far) = (fx.p("nw-home"), fx.p("nw-far"));
        fx.seed(&home, json!({"a":"1"})).await;
        let out = fx.run("bob", "run", &home, &format!("setat {far} a 1\nupd {far} b 2"));
        assert_eq!(out, ["ok", "ok"], "[{n}] atomic, another path");
        assert_eq!(fx.members(&far).await, json!({"a":"1","b":"2"}), "[{n}]");
    }
}

async fn an_object_deleted_earlier_in_the_call_is_not_found() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (home, own, far) = (fx.p("gn-home"), fx.p("gn-own"), fx.p("gn-far"));
            for p in [&home, &own, &far] {
                fx.seed(p, json!({"a":"1"})).await;
            }
            let second = if atomic { "unsupported-consistency" } else { "not-found" };
            let out = fx.run("alice", "run", &own, &format!("del\nupd {own} a 2\nupdif {own} a 2 - -"));
            assert_eq!(codes(&out), ["ok", "not-found", second], "[{n}] own: {out:?}");
            let out = fx.run("alice", "run", &home, &format!("delat {far}\nupd {far} a 2\nupdif {far} a 2 - -"));
            assert_eq!(codes(&out), ["ok", "not-found", second], "[{n}] another: {out:?}");
            assert_no_object(&fx, &own, &n).await;
            assert_no_object(&fx, &far, &n).await;
        }
    }
}

#[test]
fn existence_authority_and_comparison_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        discovery_advertises_object_update_at_both_levels,
        an_absent_object_is_not_found_and_nothing_is_created,
        a_refused_write_answers_forbidden_to_a_reader_and_as_absent_to_anyone_else,
        an_existing_object_takes_the_write_also_as_the_first_value_of_a_property,
        a_value_that_differs_is_precondition_failed_and_nothing_is_written,
        compare_names_the_tested_property_and_is_not_written,
        a_compared_property_the_caller_may_not_read_is_never_compared,
        an_object_created_earlier_and_still_held_exists_for_update_at_only,
        an_object_deleted_earlier_in_the_call_is_not_found,
    );
}

// ---------------------------------------------------------------------------------------------
// The refusals of a set-at
// ---------------------------------------------------------------------------------------------

async fn a_function_and_a_verb_without_the_grant_are_refused() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (o, far) = (fx.p("gr-own"), fx.p("gr-far"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        let ops = format!("upd {o} a 9\nupd {far} a 9\nupdif {o} a 9 1 -\nupdif {far} a 9 1 -");
        let out = fx.run("bob", "frun", &o, &ops);
        assert_eq!(codes(&out), ["forbidden-side-effect"; 4], "[{n}] {out:?}");
        let out = fx.run("bob", "nogrant", &o, &ops);
        assert_eq!(codes(&out), ["forbidden"; 4], "[{n}] {out:?}");
        for p in [&o, &far] {
            assert_eq!(fx.members(p).await, json!({"a":"1"}), "[{n}]");
        }
    }
}

async fn reserved_and_shared_names_and_bad_paths_are_refused() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (o, far) = (fx.p("rv-own"), fx.p("rv-far"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        for target in [&o, &far] {
            for name in ["$policy", "$owner", "$anything", "@x"] {
                let out = fx.run(
                    "alice",
                    "run",
                    &o,
                    &format!("upd {target} {name} v\nupdif {target} {name} v - -\nupdif {target} a v - {name}"),
                );
                assert_eq!(codes(&out), ["forbidden"; 3], "[{n}] {target} {name}: {out:?}");
            }
            let out = fx.run("alice", "run", &o, &format!("updif {target} cnt 1 - -\nupdif {target} a 2 - cnt"));
            assert_eq!(codes(&out), ["forbidden"; 2], "[{n}] {target}: a shared name is never compared: {out:?}");
        }
        assert_eq!(codes(&fx.run("alice", "run", &o, &format!("upd {far} cnt 1"))), ["forbidden"], "[{n}]");
        for bad in ["../x", "//", "a/../b", &format!("{}/{}", fx.root, "a".repeat(1100))] {
            let out = fx.run("alice", "run", &o, &format!("setat {bad} a v\nupd {bad} a v\nupdif {bad} a v - -"));
            assert!(out[0].starts_with("ERR:"), "[{n}] control: set-at refuses {bad:?}: {out:?}");
            assert_eq!(codes(&out[1..]), [code(&out[0]); 2], "[{n}] {bad:?} is refused as set-at refuses it: {out:?}");
        }
        assert_eq!(fx.members(&far).await, json!({"a":"1"}), "[{n}]");
        assert_eq!(fx.stored(&o).expect("stored")["$owner"], "alice", "[{n}]");
    }
}

/// Shared state belongs to the declaration, so the own path takes it with no object stored.
async fn a_shared_name_of_the_own_path_is_written_without_an_object() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (free, stored) = (fx.p("sh-free"), fx.p("sh-stored"));
            fx.seed(&stored, json!({"a":"1"})).await;
            let out = fx.run("bob", "run", &free, &format!("upd {free} cnt 5\nget cnt"));
            assert_eq!(out, ["ok", "5"], "[{n}]");
            assert_no_object(&fx, &free, &n).await;
            assert_eq!(fx.run("bob", "run", &stored, "get cnt"), ["5"], "[{n}] the shared state was stored");
        }
    }
}

async fn a_declared_write_acl_final_and_the_size_cap_hold() {
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (home, o) = (fx.p("pr-home"), fx.p("pr-obj"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed_raw_policy(&o, json!({"locked":"x","once":"v","a":"1"}), OPEN);
            let mut ops = vec![("upd {p} locked z", "forbidden"), ("upd {p} once z", "property-final")];
            if !atomic {
                ops.extend([("updif {p} locked z x -", "forbidden"), ("updif {p} once z v -", "property-final")]);
            }
            for (op, want) in ops {
                for target in [&home, &o] {
                    let status = if want == "forbidden" { StatusCode::FORBIDDEN } else { StatusCode::CONFLICT };
                    // A declared refusal ends the call, from another object and from the own one.
                    fx.refused(target, &op.replace("{p}", &o), status, want).await;
                }
            }
            let out = fx.run("bob", "run", &home, &format!("setbig {o} a\nbig {o} a"));
            assert!(out[0].starts_with("ERR:"), "[{n}] control: set-at is over the cap: {}", code(&out[0]));
            assert_eq!(code(&out[1]), code(&out[0]), "[{n}] the size cap");
            assert_eq!(fx.members(&o).await, json!({"locked":"x","once":"v","a":"1"}), "[{n}]");
        }
    }
}

async fn a_write_scope_refuses_both_outside_it() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (o, far, free) = (fx.p("sc-own"), fx.p("sc-far"), fx.p("sc-nil"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        let scope = |t: &str| Some(Arc::new(WriteScope::parse_value(t).expect("a valid scope")));
        let out = with_invoke_write_scope(scope(&format!("\"{o}\"")), || {
            fx.run(
                "bob",
                "run",
                &o,
                &format!("upd {o} a 2\nupd {far} a 2\nupd {free} a 2\nupdif {far} a 2 1 -\nupdif {free} a 2 1 -"),
            )
        });
        assert_eq!(out[0], "ok", "[{n}] control: inside the scope: {out:?}");
        for line in &out[1..] {
            assert_eq!(code(line), "forbidden", "[{n}] {out:?}");
            assert!(line.contains(REFUSAL), "[{n}] the scope's sentence: {out:?}");
        }
        assert_eq!(norm(&out[1], &far), norm(&out[2], &free), "[{n}] existing and free answer alike");
        assert_eq!(fx.members(&far).await, json!({"a":"1"}), "[{n}]");
        assert_no_object(&fx, &free, n).await;
    }
}

async fn runs_as_owner_writes_with_the_owners_authority() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (home, mine) = (fx.p("ow-home"), fx.p("ow-mine"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed_with_policy(&mine, json!({"a":"1"}), OWNER_ONLY).await;
        let ops = format!("upd {mine} a 2\nupdif {mine} a 3 2 -");
        assert_eq!(codes(&fx.run("bob", "run", &home, &ops)), ["not-found"; 2], "[{n}] control: as the caller");
        assert_eq!(fx.run("bob", "orun", &home, &ops), ["ok", "ok"], "[{n}]");
        assert_eq!(fx.members(&mine).await, json!({"a":"3"}), "[{n}]");
    }
}

/// Authority first, then `final`: a writer who may not read the object is told a final property is set, on the
/// own and another path, at the call and where the write is held. One who may neither write nor read is not.
async fn a_set_final_property_is_named_to_a_writer_who_may_not_read() {
    const DROP_BOX: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (own, other, unset, closed) = (fx.p("fw-own"), fx.p("fw-other"), fx.p("fw-unset"), fx.p("fw-closed"));
            fx.seed_with_policy(&own, json!({"once":"v","a":"1"}), DROP_BOX).await;
            fx.seed_with_policy(&other, json!({"once":"v"}), DROP_BOX).await;
            fx.seed_with_policy(&unset, json!({"a":"1"}), DROP_BOX).await;
            fx.seed_with_policy(&closed, json!({"once":"v"}), OWNER_ONLY).await;
            for p in [&own, &other] {
                for op in ["upd {p} once w", "setat {p} once w"] {
                    fx.refused(&own, &op.replace("{p}", p), StatusCode::CONFLICT, "property-final").await;
                }
            }
            fx.refused(&own, "set once w", StatusCode::CONFLICT, "property-final").await;
            assert_eq!(fx.members(&own).await, json!({"once":"v","a":"1"}), "[{n}] nothing written");
            assert_eq!(fx.members(&other).await, json!({"once":"v"}), "[{n}] nothing written");
            for (at, op) in [
                (&closed, "upd {p} once w"),
                (&own, "upd {p} once w"),
                (&closed, "setat {p} once w"),
                (&own, "setat {p} once w"),
                (&closed, "set once w"),
            ] {
                let out = fx.run("bob", "run", at, &op.replace("{p}", &closed));
                assert_eq!(codes(&out), ["not-found"], "[{n}] neither write nor read, {op}: {out:?}");
            }
            assert_eq!(fx.members(&closed).await, json!({"once":"v"}), "[{n}] nothing written");
            assert_eq!(fx.run("bob", "run", &own, &format!("upd {unset} once first")), ["ok"], "[{n}]");
            assert_eq!(fx.members(&unset).await, json!({"once":"first","a":"1"}), "[{n}] never written: written");
        }
    }
}

/// The property's ACL is part of the authority: a set `final` property it closes is not named to a non-reader.
async fn a_property_acl_refuses_before_final_for_a_caller_who_may_not_read() {
    const DROP_BOX: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (own, other) = (fx.p("ac-own"), fx.p("ac-other"));
            fx.seed_raw_policy(&own, json!({"shut":"v"}), DROP_BOX);
            fx.seed_raw_policy(&other, json!({"shut":"v"}), DROP_BOX);
            for op in ["upd {p} shut w", "rmat {p} shut"] {
                for p in [&own, &other] {
                    let out = fx.run("bob", "run", &own, &op.replace("{p}", p));
                    assert_eq!(codes(&out), ["not-found"], "[{n}] {op} on {p}: {out:?}");
                }
            }
            let out = fx.run("bob", "run", &own, "rm shut");
            assert_eq!(codes(&out), ["not-found"], "[{n}] rm: {out:?}");
            for p in [&own, &other] {
                assert_eq!(fx.members(p).await, json!({"shut":"v"}), "[{n}] {p}: nothing written");
            }
        }
    }
}

/// A `final` property somebody else set while the write was held is named at the commit to a writer who may
/// not read.
async fn a_final_property_set_before_the_commit_is_named_to_a_writer_who_may_not_read() {
    const DROP_BOX: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
    for (atomic, own) in HELD {
        for b in backends() {
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (bound, far) = (fx.p("lf-bound"), fx.p("lf-far"));
            let target = if own { &bound } else { &far };
            let ops = if own {
                ["upd {p} once w", "set once w", "rm once"].as_slice()
            } else {
                ["upd {p} once w", "setat {p} once w", "rmat {p} once"].as_slice()
            };
            for (i, op) in ops.iter().enumerate() {
                let n = format!("{} atomic={atomic} own={own} {op}", b.name);
                for p in [&bound, &far] {
                    if fx.stored(p).is_some() {
                        delete(&fx, p).await;
                    }
                    fx.seed_with_policy(p, json!({"a":"1"}), DROP_BOX).await;
                }
                let res = parked(&fx, &bound, &op.replace("{p}", target), || {
                    fx.must_put(&fx.alice, target, r#"{"once":"x"}"#)
                })
                .await;
                let e = invoke_error_to_ie(res.expect_err(&format!("[{n}] case {i} must fail")));
                assert_eq!(e.code, "property-final", "[{n}] {}", e.message);
                assert_eq!(fx.members(target).await, json!({"a":"1","once":"x"}), "[{n}] nothing written");
            }
        }
    }
}

/// The withheld comparison comes between authority and `final`: unreadable, the compared property is never
/// compared; readable, a set `final` property is named although the written one may not be read.
async fn update_at_if_withholds_the_comparison_before_final() {
    const DROP_BOX: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (home, hidden, seen) = (fx.p("uf-home"), fx.p("uf-hidn"), fx.p("uf-seen"));
        let members = json!({"once":"v","sealed":"v","k":"1"});
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed_with_policy(&hidden, members.clone(), DROP_BOX).await;
        fx.seed_with_policy(&seen, members.clone(), OPEN).await;
        let unmet = [
            (&hidden, "updif {p} once w v -"),
            (&hidden, "updif {p} once w - -"),
            (&hidden, "updif {p} once w 1 k"),
            (&seen, "updif {p} sealed w v -"),
        ];
        let named =
            [(&seen, "updif {p} once w v -"), (&seen, "updif {p} once w 1 k"), (&seen, "updif {p} sealed w 1 k")];
        for (p, op) in unmet {
            for at in [p, &home] {
                let out = fx.run("bob", "run", at, &op.replace("{p}", p));
                assert_eq!(codes(&out), ["precondition-failed"], "[{n}] at {at}, {op}: {out:?}");
            }
        }
        for (p, op) in named {
            for at in [p, &home] {
                fx.refused(at, &op.replace("{p}", p), StatusCode::CONFLICT, "property-final").await;
            }
        }
        for p in [&hidden, &seen] {
            assert_eq!(fx.members(p).await, members, "[{n}] {p}: nothing written");
        }
    }
}

#[test]
fn set_at_refusal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_function_and_a_verb_without_the_grant_are_refused,
        reserved_and_shared_names_and_bad_paths_are_refused,
        a_shared_name_of_the_own_path_is_written_without_an_object,
        a_declared_write_acl_final_and_the_size_cap_hold,
        a_write_scope_refuses_both_outside_it,
        runs_as_owner_writes_with_the_owners_authority,
        a_set_final_property_is_named_to_a_writer_who_may_not_read,
        update_at_if_withholds_the_comparison_before_final,
        a_property_acl_refuses_before_final_for_a_caller_who_may_not_read,
    );
}

// ---------------------------------------------------------------------------------------------
// When the write commits
// ---------------------------------------------------------------------------------------------

async fn update_at_commits_where_set_at_does_and_update_at_if_at_the_call() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let (o, far) = (fx.p("wh-own"), fx.p("wh-far"));
        fx.seed(&o, json!({"a":"1","b":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        assert_eq!(fx.run("bob", "run", &o, &format!("upd {o} a 2\nget a")), ["ok", "2"], "[{n}] control");
        let err = fx.try_run("bob", "run", &o, &format!("upd {o} a 3\nupdif {o} b 3 1 -\nupd {far} a 3\nfail"));
        assert!(err.is_err(), "[{n}] {err:?}");
        assert_eq!(
            fx.members(&o).await,
            json!({"a":"2","b":"3"}),
            "[{n}] the own update-at is held and discarded; update-at-if is stored"
        );
        assert_eq!(fx.members(&far).await, json!({"a":"3"}), "[{n}] another object is written at the call");

        let fx = fixture(b.store.clone(), true, None).await;
        let (home, far) = (fx.p("wh-ahome"), fx.p("wh-afar"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        assert!(fx.try_run("bob", "run", &home, &format!("upd {far} a 3\nfail")).is_err(), "[{n}]");
        assert_eq!(fx.members(&far).await, json!({"a":"1"}), "[{n}] atomic: held and discarded");
        assert_eq!(fx.run("bob", "run", &home, &format!("upd {far} a 4")), ["ok"], "[{n}]");
        assert_eq!(fx.members(&far).await, json!({"a":"4"}), "[{n}]");
    }
}

async fn update_at_if_is_unsupported_where_writes_commit_together() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), true, None).await;
        let (o, far) = (fx.p("un-own"), fx.p("un-far"));
        fx.seed(&o, json!({"a":"1"})).await;
        fx.seed(&far, json!({"a":"1"})).await;
        let out = fx.run("bob", "run", &o, &format!("updif {o} a 2 1 -\nupdif {far} a 2 1 -\nupdif {far} a 2 9 -"));
        assert_eq!(codes(&out), ["unsupported-consistency"; 3], "[{n}] atomic: {out:?}");
    }
}

async fn an_update_publishes_on_change_once_and_never_on_create() {
    let runner = have_runner();
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fixture(b.store.clone(), atomic, runner.as_deref()).await;
            if runner.is_some() {
                fx.hooks().await;
            }
            let (home, far) = (fx.p("ev-home"), fx.p("ev-far"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&far, json!({"a":"1"})).await;
            for target in [&home, &far] {
                let mut ops = vec![format!("upd {target} a 2")];
                if !atomic {
                    ops.push(format!("updif {target} a 3 2 -"));
                }
                for op in ops {
                    let before = fx.trace(target).await;
                    assert_eq!(fx.run("bob", "run", &home, &op), ["ok"], "[{n}]");
                    let after = fx.trace(target).await;
                    assert_eq!(after.change_events, before.change_events + 1, "[{n}] {op}");
                    assert_eq!(after.create_events, before.create_events, "[{n}] {op}");
                    assert_eq!(after.create_hooks, before.create_hooks, "[{n}] {op}");
                    if runner.is_some() {
                        assert_eq!(after.change_hooks, before.change_hooks + 1, "[{n}] {op}");
                    }
                    assert_eq!(after.updated["subject"], "bob", "[{n}] {op}: {:?}", after.updated);
                }
            }
            // Held writes to one object are one commit: one stamp, one event.
            let target = if atomic { &far } else { &home };
            let before = fx.trace(target).await;
            assert_eq!(fx.run("bob", "run", &home, &format!("upd {target} b 1\nupd {target} c 1")), ["ok", "ok"]);
            let after = fx.trace(target).await;
            assert_eq!(after.change_events, before.change_events + 1, "[{n}] two held updates, one event");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The object is gone before the commit
// ---------------------------------------------------------------------------------------------

/// Runs `ops` as bob on `path`, parked at its closing gate read while `during` runs.
async fn parked<F, Fut>(fx: &Fx, path: &str, ops: &str, during: F) -> Result<Vec<String>, InvokeError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let ops = format!("{ops}\n{}", fx.gate_line());
    fx.held("bob", path, &ops, during).await.0
}

/// The held cases as `(atomic, own)`: the verb's own object at the default level, then its own and another
/// object where every write is held.
const HELD: [(bool, bool); 3] = [(false, true), (true, true), (true, false)];

async fn an_object_gone_before_the_commit_is_a_conflict_and_nothing_held_is_stored() {
    let runner = have_runner();
    for (atomic, own) in HELD {
        for b in backends() {
            let n = format!("{} atomic={atomic} own={own}", b.name);
            let fx = fixture(b.store.clone(), atomic, runner.as_deref()).await;
            if runner.is_some() {
                fx.hooks().await;
            }
            let (bound, far, extra) = (fx.p("go-bound"), fx.p("go-far"), fx.p("go-extra"));
            for p in [&bound, &far, &extra] {
                fx.seed(p, json!({"a":"1"})).await;
            }
            let target = if own { &bound } else { &far };
            // Another property of the object, and (where held) a write to another path.
            let mut ops = format!("upd {target} a 2\n");
            ops += &if own { "set b 2".to_string() } else { format!("setat {target} b 2\nset b 2") };
            if atomic {
                ops += &format!("\nsetat {extra} b 2");
            }

            let ok = parked(&fx, &bound, &ops, || async {}).await.expect("control: nothing is deleted");
            assert_eq!(ok[0], "ok", "[{n}] control: {ok:?}");
            assert_eq!(fx.members(target).await["a"], "2", "[{n}] control: stored");
            // A PUT merges, so the control's writes go only with the objects.
            for p in [&bound, &far, &extra] {
                delete(&fx, p).await;
                fx.seed(p, json!({"a":"1"})).await;
            }

            let before = std::sync::Mutex::new(None);
            let res = parked(&fx, &bound, &ops, || async {
                delete(&fx, target).await;
                *before.lock().unwrap() = Some(fx.trace(target).await);
            })
            .await;
            let e = invoke_error_to_ie(res.expect_err(&format!("[{n}] the call must fail")));
            assert_eq!(e.code, "conflict", "[{n}] {}", e.message);
            assert_no_object(&fx, target, &n).await;
            assert_eq!(fx.members(&extra).await, json!({"a":"1"}), "[{n}] the other path's write is not stored");
            if !own {
                assert_eq!(fx.members(&bound).await, json!({"a":"1"}), "[{n}] nor the bound object's");
            }
            let before = before.into_inner().unwrap().expect("the hold ran");
            let after = fx.trace(target).await;
            assert_eq!(
                (after.create_events, after.create_hooks, after.change_events, after.change_hooks),
                (before.create_events, before.create_hooks, before.change_events, before.change_hooks),
                "[{n}] no event and no hook"
            );
        }
    }
}

/// The swap commits at the call and takes the held value of the same name with it; the update still relied on the
/// object.
async fn a_held_update_the_calls_swap_took_over_still_conflicts_when_the_object_is_gone() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let o = fx.p("sw-own");
        fx.seed(&o, json!({"a":"1"})).await;
        let ops = format!("upd {o} a 2\nupdif {o} a 3 1 -");
        let ok = parked(&fx, &o, &ops, || async {}).await.expect("control: nothing is deleted");
        assert_eq!(&ok[..2], ["ok", "ok"], "[{n}] control");
        assert_eq!(fx.members(&o).await["a"], "3", "[{n}] control: the swapped value");
        delete(&fx, &o).await;
        fx.seed(&o, json!({"a":"1"})).await;

        let res = parked(&fx, &o, &ops, || delete(&fx, &o)).await;
        let e = invoke_error_to_ie(res.expect_err(&format!("[{n}] the call must fail")));
        assert_eq!(e.code, "conflict", "[{n}] {}", e.message);
        assert_no_object(&fx, &o, n).await;
    }
}

/// A later removal or delete of the frame's own does not take back what a held update relied on.
async fn a_held_update_then_the_frames_own_removal_still_conflicts_when_the_object_is_gone() {
    const BOB_DELETES: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner","sub:bob"]}"#;
    for (atomic, own) in HELD {
        for b in backends() {
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (bound, far) = (fx.p("or-bound"), fx.p("or-far"));
            let target = if own { &bound } else { &far };
            let (rm, del) = if own {
                ("rm a".to_string(), "del".to_string())
            } else {
                (format!("rmat {target} a"), format!("delat {target}"))
            };
            let upd = format!("upd {target} a 2");
            for ops in [format!("{upd}\n{rm}"), format!("{rm}\n{upd}"), format!("{upd}\n{del}")] {
                let n = format!("{} atomic={atomic} own={own} {ops:?}", b.name);
                for p in [&bound, &far] {
                    fx.seed_with_policy(p, json!({"a":"1"}), BOB_DELETES).await;
                }
                let ok = parked(&fx, &bound, &ops, || async {}).await.unwrap_or_else(|e| panic!("[{n}] {e:?}"));
                assert_eq!(&ok[..2], ["ok", "ok"], "[{n}] control");
                for p in [&bound, &far] {
                    if fx.stored(p).is_some() {
                        delete(&fx, p).await;
                    }
                    fx.seed_with_policy(p, json!({"a":"1"}), BOB_DELETES).await;
                }

                let res = parked(&fx, &bound, &ops, || delete(&fx, target)).await;
                let e = invoke_error_to_ie(res.expect_err(&format!("[{n}] the call must fail")));
                assert_eq!(e.code, "conflict", "[{n}] {}", e.message);
                assert_no_object(&fx, target, &n).await;
                for p in [&bound, &far] {
                    if fx.stored(p).is_some() {
                        delete(&fx, p).await;
                    }
                }
            }
        }
    }
}

/// Over HTTP the conflict of a held update at the default level is `409`.
async fn a_gone_object_answers_409_over_http() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let o = fx.p("st-own");
        fx.seed(&o, json!({"a":"1"})).await;
        let park = fx.fault.park_next_get_attrs(&fx.gate());
        let (st, uri) = (fx.st.clone(), format!("/act/{o}:run"));
        let (bearer, ops) = (format!("Bearer {}", fx.bob), format!("upd {o} a 2\n{}", fx.gate_line()));
        let call = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            rt.block_on(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, bearer)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from(ops))
                    .expect("request");
                let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            })
        });
        assert!(park.wait_reached(Duration::from_secs(60)), "[{n}] the hold did not fire");
        delete(&fx, &o).await;
        park.release();
        let (status, problem) = call.join().expect("call thread");
        assert_eq!(
            (status, problem["restact_code"].as_str()),
            (StatusCode::CONFLICT, Some("conflict")),
            "[{n}] {problem}"
        );
        assert_no_object(&fx, &o, n).await;
    }
}

async fn an_object_deleted_and_created_again_takes_the_held_write() {
    for (atomic, own) in HELD {
        for b in backends() {
            let n = format!("{} atomic={atomic} own={own}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (bound, far) = (fx.p("re-bound"), fx.p("re-far"));
            fx.seed(&bound, json!({"a":"1"})).await;
            fx.seed(&far, json!({"a":"1"})).await;
            let target = if own { &bound } else { &far };
            let out = parked(&fx, &bound, &format!("upd {target} a 2"), || async {
                delete(&fx, target).await;
                fx.seed(target, json!({"c":"3"})).await;
            })
            .await
            .unwrap_or_else(|e| panic!("[{n}] {e:?}"));
            assert_eq!(out[0], "ok", "[{n}] {out:?}");
            assert_eq!(fx.members(target).await, json!({"a":"2","c":"3"}), "[{n}]");
        }
    }
}

async fn the_conflict_after_the_read_right_was_taken_away_names_nothing() {
    for (atomic, own) in HELD {
        for b in backends() {
            let n = format!("{} atomic={atomic} own={own}", b.name);
            let fx = fixture(b.store.clone(), atomic, None).await;
            let (bound, far) = (fx.p("nm-bound"), fx.p("nm-far"));
            fx.seed(&bound, json!({"a":"1"})).await;
            fx.seed(&far, json!({"a":"1"})).await;
            let target = if own { &bound } else { &far };
            let res = parked(&fx, &bound, &format!("upd {target} zebra 2"), || async {
                fx.seed_with_policy(target, json!({"a":"1"}), OWNER_ONLY).await;
                delete(&fx, target).await;
            })
            .await;
            let e = invoke_error_to_ie(res.expect_err(&format!("[{n}] the call must fail")));
            assert_eq!(e.code, "conflict", "[{n}] {}", e.message);
            for word in [target.as_str(), fx.root.as_str(), "nm-", "zebra"] {
                assert!(!e.message.contains(word), "[{n}] the text names {word:?}: {}", e.message);
            }
            assert_no_object(&fx, target, &n).await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// A delete racing the write
// ---------------------------------------------------------------------------------------------

/// What bob's `op` on another object answers, on its own thread.
fn update_on_a_thread(fx: &Fx, home: &str, op: &str) -> std::thread::JoinHandle<String> {
    let (exec, route, ops) = (fx.exec.clone(), format!("{home}:run"), op.as_bytes().to_vec());
    std::thread::spawn(move || {
        let out = exec.invoke(&route, Some(VerbKind::Action), &principal("bob"), ops).expect("invoke");
        String::from_utf8_lossy(&out).into_owned()
    })
}

const RACED: [&str; 2] = ["upd {p} only 2", "updif {p} only 2 - -"];

/// How long the second of two calls gets to run into the lock the first one holds. No verdict needs it: a call that
/// starts later still comes second.
const OVERLAP: Duration = Duration::from_millis(50);

/// The update is held at its store write, so the delete comes second.
async fn a_delete_during_the_updates_write_waits_and_removes_the_object() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let home = fx.p("wf-home");
        fx.seed(&home, json!({"a":"1"})).await;
        for (i, op) in RACED.into_iter().enumerate() {
            let o = fx.p(&format!("wf-{i}"));
            fx.seed(&o, json!({"keep":"1"})).await;
            let park = fx.fault.park_next_put_attrs(&o);
            let update = update_on_a_thread(&fx, &home, &op.replace("{p}", &o));
            assert!(park.wait_reached(Duration::from_secs(60)), "[{n}] {op}: the update never reached its write");
            let deleted = Arc::new(AtomicBool::new(false));
            let seen = deleted.clone();
            let release = std::thread::spawn(move || {
                std::thread::sleep(OVERLAP);
                let early = seen.load(SeqCst);
                park.release();
                early
            });
            delete(&fx, &o).await;
            deleted.store(true, SeqCst);
            assert!(!release.join().expect("release thread"), "[{n}] {op}: the delete ended during the write");
            assert_eq!(update.join().expect("update thread"), "ok", "[{n}] {op}");
            assert_no_object(&fx, &o, n).await;
        }
    }
}

/// The delete is held before it removes the row, so the update comes second.
async fn an_update_during_a_delete_waits_and_finds_no_object() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let home = fx.p("df-home");
        fx.seed(&home, json!({"a":"1"})).await;
        for (i, op) in RACED.into_iter().enumerate() {
            let o = fx.p(&format!("df-{i}"));
            fx.seed(&o, json!({"keep":"1"})).await;
            let park = fx.fault.park_next_delete_attrs(&o);
            let out = std::thread::scope(|s| {
                let second = s.spawn(|| {
                    let reached = park.wait_reached(Duration::from_secs(60));
                    let update = update_on_a_thread(&fx, &home, &op.replace("{p}", &o));
                    std::thread::sleep(OVERLAP);
                    let early = update.is_finished();
                    park.release();
                    (reached, early, update.join().expect("update thread"))
                });
                // The scope blocks this thread, so the delete runs on a runtime of its own.
                s.spawn(|| {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
                    rt.block_on(delete(&fx, &o));
                });
                second.join().expect("second call")
            });
            let (reached, early, answer) = out;
            assert!(reached, "[{n}] {op}: the delete never reached the store");
            assert!(!early, "[{n}] {op}: the update ended during the delete: {answer}");
            assert_eq!(code(&answer), "not-found", "[{n}] {op}: {answer}");
            assert_no_object(&fx, &o, n).await;
        }
    }
}

/// Both at once, in whichever order they come: the two orders are certain in the cases above.
async fn a_racing_delete_never_leaves_an_object_made_by_the_update() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone(), false, None).await;
        let home = fx.p("race-home");
        fx.seed(&home, json!({"a":"1"})).await;
        for (k, op) in RACED.into_iter().enumerate() {
            for i in 0..40 {
                let o = fx.p(&format!("race-{k}-{i}"));
                fx.seed(&o, json!({"keep":"1"})).await;
                let update = update_on_a_thread(&fx, &home, &op.replace("{p}", &o));
                delete(&fx, &o).await;
                let out = update.join().expect("update thread");
                assert!(out == "ok" || code(&out) == "not-found", "[{n}] {op} round {i}: {out}");
                assert!(fx.stored(&o).is_none(), "[{n}] {op} round {i}: the update left an object behind");
            }
        }
    }
}

#[test]
fn commit_and_event_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        update_at_commits_where_set_at_does_and_update_at_if_at_the_call,
        update_at_if_is_unsupported_where_writes_commit_together,
        an_update_publishes_on_change_once_and_never_on_create,
    );
}

#[test]
fn gone_before_the_commit_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        an_object_gone_before_the_commit_is_a_conflict_and_nothing_held_is_stored,
        a_held_update_the_calls_swap_took_over_still_conflicts_when_the_object_is_gone,
        a_held_update_then_the_frames_own_removal_still_conflicts_when_the_object_is_gone,
        a_gone_object_answers_409_over_http,
        a_final_property_set_before_the_commit_is_named_to_a_writer_who_may_not_read,
        an_object_deleted_and_created_again_takes_the_held_write,
        the_conflict_after_the_read_right_was_taken_away_names_nothing,
        a_delete_during_the_updates_write_waits_and_removes_the_object,
        an_update_during_a_delete_waits_and_finds_no_object,
        a_racing_delete_never_leaves_an_object_made_by_the_update,
    );
}

// ---------------------------------------------------------------------------------------------
// The WIT surface: a wasm component importing `update-at` and `update-at-if`
// ---------------------------------------------------------------------------------------------

/// `deploy_probe` asserts the upload is admitted by `POST /act/modules`.
async fn vrw_a_wasm_verb_updates_through_the_wit_imports() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::for_probe(b.store.clone(), false).await;
        fx.deploy_probe(&wasm, "wrun", "action", None).await;
        let (home, o, free) = (fx.p("wu-home"), fx.p("wu-obj"), fx.p("wu-free"));
        fx.seed(&home, json!({"a":"1"})).await;
        fx.seed(&o, json!({"a":"1","state":"open","title":"t"})).await;
        let ops = format!(
            "updat {o} a 2\nupdat {home} a 3\nupdat {free} a 1\nupdatif {free} a 1 -\nupdatif {o} a 9 nope\n\
             updatif {o} a 4 2\nupdatif {o} b 5 -\nupdatif {o} title x closed state\nupdatif {o} title t2 open state"
        );
        let out = fx.probe("bob", "wrun", VerbKind::Action, &home, &ops).expect("invoke");
        assert_eq!(
            codes(&out),
            ["ok", "ok", "not-found", "not-found", "precondition-failed", "ok", "ok", "precondition-failed", "ok"],
            "[{n}] {out:?}"
        );
        assert_eq!(fx.members(&o).await, json!({"a":"4","b":"5","state":"open","title":"t2"}), "[{n}]");
        assert_eq!(fx.members(&home).await, json!({"a":"3"}), "[{n}]");
        assert_no_object(&fx, &free, n).await;
    }
}

async fn vrw_a_wasm_verb_commits_updates_per_level() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::for_probe(b.store.clone(), atomic).await;
            fx.deploy_probe(&wasm, "wrun", "action", None).await;
            let (home, far) = (fx.p("wl-home"), fx.p("wl-far"));
            fx.seed(&home, json!({"a":"1"})).await;
            fx.seed(&far, json!({"a":"1"})).await;
            let err =
                fx.probe("bob", "wrun", VerbKind::Action, &home, &format!("updat {home} a 2\nupdat {far} a 2\nfail"));
            assert!(err.is_err(), "[{n}] the component ends in an error");
            assert_eq!(fx.members(&home).await, json!({"a":"1"}), "[{n}] the bound update is discarded");
            let want = if atomic { "1" } else { "2" };
            assert_eq!(fx.members(&far).await, json!({"a": want}), "[{n}] the foreign update");
            if atomic {
                let out =
                    fx.probe("bob", "wrun", VerbKind::Action, &home, &format!("updatif {far} a 3 1")).expect("invoke");
                assert_eq!(codes(&out), ["unsupported-consistency"], "[{n}] {out:?}");
            }
        }
    }
}

#[test]
fn vrw_wit_update_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        vrw_a_wasm_verb_updates_through_the_wit_imports,
        vrw_a_wasm_verb_commits_updates_per_level,
    );
}

// ---------------------------------------------------------------------------------------------
// Names reserved on the secrets mount
// ---------------------------------------------------------------------------------------------

/// `value` and `version` are the server's under the mount: neither written nor compared by a verb.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_reserved_on_the_secrets_mount_is_neither_written_nor_compared() {
    for b in crate::tests::grants_tests::backends() {
        let n = b.name;
        let tag = crate::tests::grants_tests::uniq("upd-mount");
        let _scratch = b.scratch(&tag);
        let opts = Opts { store: Some(b.store.clone()), ..Default::default() };
        let r = rig_with(opts, |e| {
            for pattern in ["secrets", "plain"] {
                let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
                spec.granted_data = true;
                e.register_native_verb(&format!("{tag}/{pattern}/{{id}}:run"), spec, interpreter());
            }
        });
        let (slot, plain) = (format!("{tag}/secrets/s1"), format!("{tag}/plain/p1"));
        let seeded: Attrs = [("$owner", "alice"), ("note", "n0"), ("value", "v0"), ("version", "1")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect();
        for p in [&slot, &plain] {
            r.store.put_attrs(p, &seeded).expect("seed");
        }
        let run = |on: &str, ops: &str| -> Vec<String> {
            let out = r
                .exec
                .invoke(&format!("{on}:run"), Some(VerbKind::Action), &principal("alice"), ops.as_bytes().to_vec())
                .expect("invoke");
            String::from_utf8_lossy(&out).lines().map(String::from).collect()
        };
        for on in [&slot, &plain] {
            for (name, held) in [("value", "v0"), ("version", "1")] {
                let ops =
                    format!("upd {slot} {name} x\nupdif {slot} {name} x {held} -\nupdif {slot} note x {held} {name}");
                let out = run(on, &ops);
                assert_eq!(codes(&out), ["forbidden"; 3], "[{n}] from {on}, {name}: {out:?}");
            }
        }
        assert_eq!(r.store.get_attrs(&slot).expect("slot"), seeded, "[{n}] the slot is unchanged");
        // Controls: another name under the mount, and the same names off it.
        assert_eq!(run(&plain, &format!("upd {slot} note n1")), ["ok"], "[{n}]");
        let out = run(&slot, &format!("upd {plain} value v1\nupdif {plain} note n2 v1 value"));
        assert_eq!(out, ["ok", "ok"], "[{n}] off the mount");
    }
}
