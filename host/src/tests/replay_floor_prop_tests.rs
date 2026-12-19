//! ADR-0158 D11: a committed write that changes the value of a property a `prop:` matcher names in an
//! object's own `$policy.read` is an authorization change and records a replay-floor mark, exactly like a
//! `$policy` write. Under policy inheritance the governing anchor's own members are what its matchers read,
//! so a change to the anchor's property cuts every descendant it governs.
//!
//! Layers, every one over [`backends`] (Mem, Fs, and PostgreSQL under `--features postgres` with
//! `RESTACT_DATABASE_URL`):
//!   * the data plane (PUT and a null member; the object data plane has no PATCH);
//!   * the in-process verb commits (`set`, `set-at`, `set-at-if`, `remove`, `remove-at`) at both consistency
//!     levels;
//!   * the isolation worker: its commit stores `$replay-floor = "pending"`, the floor treats `pending` as above
//!     every retained event, and the parent replaces it with a real mark after the run.
//!
//! The verb cells need the JS runner and skip without it (`RESTACT_REQUIRE_JS=1` makes that a failure).

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::store::Store;
use crate::tests::grants_tests::backends;
use crate::tests::replay_floor_tests::{assert_resume_withholds, parse_mark, Cur, Fx, Stream, FLOOR};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn have_runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

/// An object whose read gate names `team`: the caller whose subject equals the stored `team` may read.
fn team_obj(team: &str) -> String {
    json!({"team": team, "note": "n0", "$policy": {"read": ["owner", "prop:team"], "write": ["owner"], "delete": ["owner"]}}).to_string()
}

/// An anchor (governs its subtree under inheritance) whose read gate names `team`.
fn team_anchor(team: &str) -> String {
    json!({"team": team, "$policy": {"inherit": true, "read": ["owner", "prop:team"], "write": ["owner"], "delete": ["owner"]}}).to_string()
}

fn raw_mark(fx: &Fx, path: &str) -> Option<String> {
    fx.stored(path).get(FLOOR).map(|v| v.as_str().unwrap_or_else(|| panic!("{FLOOR} is a string, got {v}")).to_string())
}

fn epoch_of(fx: &Fx) -> String {
    fx.st.event_bus.replay_mark().expect("an in-process bus has a mark").0
}

/// What a resumed stream holds when the floor is above every retained event: nothing replayed, one gap
/// without `missed`.
fn assert_all_withheld(n: &str, s: &Stream, markers: &[&str]) {
    assert_eq!(s.status, StatusCode::OK, "[{n}] the reader subscribes: {}", s.text);
    for m in markers {
        assert!(
            !s.has(m),
            "[{n}] ADR-0158 D11: {m} was published before the authorization change and must not replay: {}",
            s.text
        );
    }
    let gaps = s.gaps();
    assert_eq!(gaps.len(), 1, "[{n}] one gap frame for a cursor resume the floor cut: {}", s.text);
    let v: Value = serde_json::from_str(&gaps[0].data).expect("gap data is JSON");
    assert!(v.get("missed").is_none(), "[{n}] the gap names no count: {}", gaps[0].data);
}

// ---- the data plane ------------------------------------------------------------------------------

/// A PUT and a null member each change what the matcher reads, so each moves the mark to the bus
/// high-water at the write (read before the write's own events), in the same epoch.
#[tokio::test]
async fn a_data_plane_write_that_changes_the_named_property_records_a_mark() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("d1");
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        let (epoch, created) = fx.mark(&o).expect("creating an object with a `$policy` records a mark");

        let head = fx.publish(&fx.p("noise"), "p0");
        assert!(head > created, "[{n}] the noise event is after the creation mark");
        fx.must_put(&fx.alice, &o, r#"{"team":"carol"}"#).await;
        assert_eq!(
            fx.mark(&o),
            Some((epoch.clone(), head)),
            "[{n}] a PUT that changes `team` moves the mark to the bus high-water"
        );

        let head = fx.publish(&fx.p("noise"), "p1");
        fx.must_put(&fx.alice, &o, r#"{"team":"bob","note":"n1"}"#).await;
        assert_eq!(
            fx.mark(&o),
            Some((epoch.clone(), head)),
            "[{n}] a PUT that changes `team` among other members moves the mark"
        );

        let head = fx.publish(&fx.p("noise"), "p2");
        fx.must_put(&fx.alice, &o, r#"{"team":null}"#).await;
        assert_eq!(
            fx.mark(&o),
            Some((epoch.clone(), head)),
            "[{n}] removing `team` with a null member is a change: the mark moves"
        );

        let head = fx.publish(&fx.p("noise"), "p3");
        fx.must_put(&fx.alice, &o, r#"{"team":"bob"}"#).await;
        assert_eq!(fx.mark(&o), Some((epoch, head)), "[{n}] creating the property again is a change too");
    }
}

/// A reader who is excluded and then re-admitted, through a property: bob reads while `team` is bob, is out while it is carol, and is back.
/// Nothing published while he was out replays, and the resume is told with a gap that names no count.
#[tokio::test]
async fn a_resume_never_replays_what_was_published_while_the_property_excluded_the_reader() {
    for b in backends() {
        {
            let n = b.name.to_string();
            let fx = Fx::on(b.store.clone(), false);
            let o = fx.p("d2");
            fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
            let e0 = fx.publish(&o, "E0");
            fx.publish(&o, "E1-before");
            fx.must_put(&fx.alice, &o, r#"{"team":"carol"}"#).await;
            let hidden = fx.publish(&o, "E2-hidden-while-out");
            fx.must_put(&fx.alice, &o, r#"{"team":"bob"}"#).await;
            fx.publish(&o, "E2b-after-restore");
            fx.publish(&o, "E3-after");
            // The floor is the restoring write's mark: everything published before that write is cut.
            let s = fx.sse(&fx.bob, &o, Cur::Header(e0), "E3-after").await;
            assert_resume_withholds(&n, &s, &["E1-before", "E2-hidden-while-out"], "E3-after", hidden);
            let s = fx.sse(&fx.bob, &o, Cur::After(e0), "E3-after").await;
            assert_resume_withholds(&n, &s, &["E1-before", "E2-hidden-while-out"], "E3-after", hidden);
            assert!(
                s.has("E2b-after-restore"),
                "[{n}] what was published after the restoring write replays: {}",
                s.text
            );
            let s = fx.sse(&fx.bob, &o, Cur::Fresh, "E3-after").await;
            assert!(s.has("E3-after"), "[{n}] a fresh subscribe gets the live tail: {}", s.text);
            assert!(
                !s.has("E1-before") && !s.has("E2-hidden-while-out"),
                "[{n}] a fresh subscribe replays nothing from before the change: {}",
                s.text
            );
            assert!(s.gaps().is_empty(), "[{n}] a cursorless subscribe gets no gap: {}", s.text);
        }
    }
}

/// A write that leaves the value as it was is not an authorization change: no mark, and a resume from
/// before it keeps every event, with no gap.
#[tokio::test]
async fn a_write_that_leaves_the_named_property_unchanged_records_no_mark() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("d3");
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        let before = fx.mark(&o);
        let e0 = fx.publish(&o, "K0");
        fx.publish(&o, "K1-kept");
        fx.must_put(&fx.alice, &o, r#"{"team":"bob"}"#).await;
        fx.must_put(&fx.alice, &o, r#"{"team":"bob","note":"n1"}"#).await;
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        assert_eq!(
            fx.mark(&o),
            before,
            "[{n}] restating `team` (alone, with another member, the whole body) leaves the mark where it was"
        );
        fx.publish(&o, "K2");
        let s = fx.sse(&fx.alice, &o, Cur::Header(e0), "K2").await;
        assert!(s.has("K1-kept"), "[{n}] the earlier event still replays: {}", s.text);
        assert!(s.gaps().is_empty(), "[{n}] no gap: {}", s.text);
    }
}

/// A property no matcher names, a matcher in `write` or `delete` only, and an object with no `$policy` at
/// all each leave the floor alone: only a property read decides who may read.
#[tokio::test]
async fn a_write_to_a_property_no_read_matcher_names_records_no_mark() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("d4");
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        let before = fx.mark(&o);
        fx.publish(&fx.p("noise"), "u0");
        fx.must_put(&fx.alice, &o, r#"{"note":"n1"}"#).await;
        fx.must_put(&fx.alice, &o, r#"{"note":null,"other":"x"}"#).await;
        assert_eq!(fx.mark(&o), before, "[{n}] a property no matcher names (set, changed, removed) records no mark");

        let w = fx.p("d4w");
        let body = json!({"editor": "alice", "$policy": {"read": ["public"], "write": ["owner", "prop:editor"], "delete": ["owner", "prop:editor"]}}).to_string();
        fx.must_put(&fx.alice, &w, &body).await;
        let before = fx.mark(&w);
        fx.publish(&fx.p("noise"), "u1");
        fx.must_put(&fx.alice, &w, r#"{"editor":"carol"}"#).await;
        assert_eq!(
            fx.mark(&w),
            before,
            "[{n}] a matcher in `write`/`delete` only decides who writes, not who reads: no mark"
        );

        let plain = fx.p("d4p");
        fx.must_put(&fx.alice, &plain, r#"{"team":"bob"}"#).await;
        fx.must_put(&fx.alice, &plain, r#"{"team":"carol"}"#).await;
        assert!(fx.mark(&plain).is_none(), "[{n}] an object with no `$policy` has no matcher to read: no mark");
    }
}

// ---- policy inheritance ----------------------------------------------------------------------------

/// The governing anchor's own member is what its `prop:` matcher reads for every object it governs, so
/// changing it cuts a descendant's earlier events (also through an unmarked intermediate path), while a
/// descendant that has its own `$policy` is not governed and keeps its history.
#[tokio::test]
async fn an_anchor_property_change_withholds_a_descendants_earlier_events() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, x, mx, own) = (fx.p("a"), fx.p("a/x"), fx.p("a/m/x"), fx.p("a/own"));
        fx.must_put(&fx.alice, &a, &team_anchor("bob")).await;
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &mx, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &own, &team_obj("alice")).await;
        let (x0, mx0, own0) = (fx.publish(&x, "I0"), fx.publish(&mx, "M0"), fx.publish(&own, "O0"));
        fx.publish(&x, "I1-secret");
        let last = fx.publish(&mx, "M1-secret");
        fx.publish(&own, "O1-kept");

        let before = fx.mark(&a);
        fx.must_put(&fx.alice, &a, r#"{"team":"carol"}"#).await;
        assert_ne!(fx.mark(&a), before, "[{n}] changing the anchor's `team` records a mark on the anchor");
        assert!(
            fx.mark(&x).is_none() && fx.mark(&mx).is_none(),
            "[{n}] the descendants carry none: the anchor's mark is what their floor reads"
        );
        fx.must_put(&fx.alice, &a, r#"{"team":"bob"}"#).await;
        fx.publish(&x, "I3-after");
        fx.publish(&mx, "M3-after");
        fx.publish(&own, "O3");

        let s = fx.sse(&fx.bob, &x, Cur::Header(x0), "I3-after").await;
        assert_resume_withholds(n, &s, &["I1-secret"], "I3-after", last);
        let s = fx.sse(&fx.bob, &mx, Cur::Header(mx0), "M3-after").await;
        assert_resume_withholds(n, &s, &["M1-secret"], "M3-after", last);
        let s = fx.sse(&fx.alice, &own, Cur::Header(own0), "O3").await;
        assert!(s.has("O1-kept"), "[{n}] an object with its own policy is not governed by the anchor: {}", s.text);
        assert!(s.gaps().is_empty(), "[{n}] ...and gets no gap: {}", s.text);
    }
}

/// An inherited value is never a `prop:` source (ADR-0042, ADR-0112 A3): writing `team` on a descendant
/// changes nothing the anchor's matcher reads, so neither the descendant nor the anchor moves.
#[tokio::test]
async fn a_descendants_same_named_property_is_not_what_the_anchors_matcher_reads() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &a, &team_anchor("bob")).await;
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let before = fx.mark(&a);
        let x0 = fx.publish(&x, "N0");
        fx.publish(&x, "N1-kept");
        fx.must_put(&fx.alice, &x, r#"{"team":"carol"}"#).await;
        fx.must_put(&fx.alice, &x, r#"{"team":"dave"}"#).await;
        fx.publish(&x, "N2");
        assert_eq!(fx.mark(&a), before, "[{n}] the anchor's mark is untouched");
        assert!(fx.mark(&x).is_none(), "[{n}] the descendant records no mark");
        let s = fx.sse(&fx.alice, &x, Cur::Header(x0), "N2").await;
        assert!(
            s.has("N1-kept") && s.gaps().is_empty(),
            "[{n}] the descendant's history replays with no gap: {}",
            s.text
        );
    }
}

// ---- in-process verb commits ----------------------------------------------------------------------

struct Op {
    verb: &'static str,
    src: &'static str,
    /// Run on the object itself (`false`: on the `inv` object, naming the target by path).
    bound: bool,
    /// The request body writing `k`; `exp` is the value a compare-and-set expects.
    body: fn(&str, &str, &str, &str) -> String,
}

fn ops() -> Vec<Op> {
    vec![
        Op {
            verb: "set",
            src: r#"function invoke(i){ var p=JSON.parse(i); obj.set(p.k, p.v); return "ok"; }"#,
            bound: true,
            body: |_, k, v, _| json!({"k": k, "v": v}).to_string(),
        },
        Op {
            verb: "setat",
            src: r#"function invoke(i){ var p=JSON.parse(i); obj.setAt(p.path, p.k, p.v); return "ok"; }"#,
            bound: false,
            body: |path, k, v, _| json!({"path": path, "k": k, "v": v}).to_string(),
        },
        Op {
            verb: "setatif",
            src: r#"function invoke(i){ var p=JSON.parse(i); obj.setAtIf(p.path, p.k, p.v, p.exp); return "ok"; }"#,
            bound: false,
            body: |path, k, v, exp| json!({"path": path, "k": k, "v": v, "exp": exp}).to_string(),
        },
        Op {
            verb: "rm",
            src: r#"function invoke(i){ var p=JSON.parse(i); obj.remove(p.k); return "ok"; }"#,
            bound: true,
            body: |_, k, _, _| json!({"k": k}).to_string(),
        },
        Op {
            verb: "rmat",
            src: r#"function invoke(i){ var p=JSON.parse(i); obj.removeAt(p.path, p.k); return "ok"; }"#,
            bound: false,
            body: |path, k, _, _| json!({"path": path, "k": k}).to_string(),
        },
    ]
}

/// Deploy the five verbs as alice on `{deploy.root}/{id}:<verb>`; `exec` is the executor fixture that runs them.
async fn deploy_ops(deploy: &Fx, root: &str) {
    for op in ops() {
        let q = format!(
            "verb={root}/{{id}}:{}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
            op.verb
        );
        let r = deploy
            .call("POST", &format!("/act/modules?{q}"), &deploy.alice, Some("text/javascript"), op.src.as_bytes())
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {}: {}", op.verb, r.text());
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(fx: &Fx, who: &str, op: &Op, o: &str, inv: &str, k: &str, v: &str, exp: &str) -> StatusCode {
    let on = if op.bound { o } else { inv };
    let body = (op.body)(o, k, v, exp);
    fx.call("POST", &format!("/act/{on}:{}", op.verb), who, Some("application/json"), body.as_bytes()).await.status
}

/// Every verb-tier write path (bound `set`/`remove`, foreign `set-at`/`set-at-if`/`remove-at`) that changes
/// the named property records the mark at the high-water, in both consistency levels. Controls in the same
/// cell: a caller the write ACL refuses, a write that restates the value (or removes an absent property),
/// and a write to a property no matcher names all leave the mark alone. The resume at the end proves the
/// mark cuts replay as a data-plane write's does, with the events after the change intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_in_process_verb_commit_that_changes_the_named_property_records_a_mark() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for atomic in [false, true] {
            for op in ops() {
                let n = format!("{} atomic={atomic} verb={}", b.name, op.verb);
                let fx = Fx::on_cfg(b.store.clone(), false, atomic, false);
                crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
                deploy_ops(&fx, &fx.root).await;
                let (o, inv) = (fx.p("o1"), fx.p("inv"));
                fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
                fx.must_put(&fx.alice, &inv, r#"{"k":"v"}"#).await;
                let (epoch, created) = fx.mark(&o).expect("the creation mark");

                // `set-at-if` is refused outright at the atomic-invocation level (ADR-0046 amendment): no compare,
                // no write, so no mark.
                if atomic && op.verb == "setatif" {
                    let st = run(&fx, &fx.alice, &op, &o, &inv, "team", "carol", "bob").await;
                    assert_eq!(st, StatusCode::NOT_IMPLEMENTED, "[{n}] the unsupported-consistency refusal");
                    assert_eq!(fx.mark(&o), Some((epoch, created)), "[{n}] the refused call records no mark");
                    assert_eq!(fx.stored(&o).get("team"), Some(&json!("bob")), "[{n}] ...and changes nothing");
                    continue;
                }

                let e0 = fx.publish(&o, "V0");
                let e1 = fx.publish(&o, "V1-before");

                // Refused: bob may not write alice's object, so nothing changes and no mark is recorded.
                let _ = run(&fx, &fx.bob, &op, &o, &inv, "team", "carol", "bob").await;
                assert_eq!(fx.mark(&o), Some((epoch.clone(), created)), "[{n}] a refused write records no mark");
                assert_eq!(fx.stored(&o).get("team"), Some(&json!("bob")), "[{n}] ...and changes nothing");

                let st = run(&fx, &fx.alice, &op, &o, &inv, "team", "carol", "bob").await;
                assert_eq!(st, StatusCode::OK, "[{n}] the changing run");
                let (ep, seq) = fx.mark(&o).unwrap_or_else(|| panic!("[{n}] lost the mark"));
                assert_eq!(ep, epoch, "[{n}] same epoch");
                assert_eq!(seq, e1, "[{n}] ADR-0158 D11: the verb commit that changes `team` records the mark at the bus high-water (it is {seq}, the creation mark was {created})");

                fx.publish(&o, "V2-after");
                let moved = fx.mark(&o);
                assert_eq!(
                    run(&fx, &fx.alice, &op, &o, &inv, "team", "carol", "carol").await,
                    StatusCode::OK,
                    "[{n}] the restating run"
                );
                assert_eq!(
                    fx.mark(&o),
                    moved,
                    "[{n}] restating the value (or removing what is absent) records no mark"
                );
                assert_eq!(
                    run(&fx, &fx.alice, &op, &o, &inv, "note", "n1", "n0").await,
                    StatusCode::OK,
                    "[{n}] the unrelated run"
                );
                assert_eq!(fx.mark(&o), moved, "[{n}] a property no matcher names records no mark");
                fx.publish(&o, "V3-after");

                let s = fx.sse(&fx.alice, &o, Cur::Header(e0), "V3-after").await;
                assert_resume_withholds(&n, &s, &["V1-before"], "V3-after", e1);
                assert!(s.has("V2-after"), "[{n}] what was published after the change still replays: {}", s.text);
            }
        }
    }
}

/// The ancestor case through a verb: a verb that changes the anchor's property (`set-at`) cuts a
/// descendant's earlier events.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_verb_changing_an_anchors_property_withholds_a_descendants_earlier_events() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::on_cfg(b.store.clone(), true, atomic, false);
            crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
            deploy_ops(&fx, &fx.root).await;
            let (a, x, inv) = (fx.p("a"), fx.p("a/x"), fx.p("inv"));
            fx.must_put(&fx.alice, &a, &team_anchor("bob")).await;
            fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
            fx.must_put(&fx.alice, &inv, r#"{"k":"v"}"#).await;
            let x0 = fx.publish(&x, "I0");
            let e1 = fx.publish(&x, "I1-secret");
            let setat = &ops()[1];
            assert_eq!(
                run(&fx, &fx.alice, setat, &a, &inv, "team", "carol", "bob").await,
                StatusCode::OK,
                "[{n}] the verb changes the anchor's team"
            );
            fx.publish(&x, "I3-after");
            let s = fx.sse(&fx.alice, &x, Cur::Header(x0), "I3-after").await;
            assert_resume_withholds(&n, &s, &["I1-secret"], "I3-after", e1);
        }
    }
}

// ---- process isolation: the pending mark ---------------------------------------------------------

/// The worker's commit cannot read the parent's counter, so it stores `$replay-floor = "pending"` when it
/// changes the named property, and nothing when it does not. Run here as a worker is: an executor whose bus
/// captures.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workers_commit_that_changes_the_named_property_stores_pending() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for atomic in [false, true] {
            for op in ops() {
                let n = format!("{} atomic={atomic} verb={}", b.name, op.verb);
                let parent = Fx::on(b.store.clone(), false);
                let worker = Fx::on_cfg(b.store.clone(), false, atomic, true);
                crate::bootstrap::bootstrap_js_runner(&worker.st, &runner);
                deploy_ops(&worker, &parent.root).await;
                let (o, inv) = (parent.p("o1"), parent.p("inv"));
                parent.must_put(&parent.alice, &o, &team_obj("bob")).await;
                parent.must_put(&parent.alice, &inv, r#"{"k":"v"}"#).await;
                let before = raw_mark(&parent, &o);
                assert!(before.as_deref().is_some_and(|m| m != "pending"), "[{n}] setup: the creation mark is real");

                if atomic && op.verb == "setatif" {
                    let st = run(&worker, &worker.alice, &op, &o, &inv, "team", "carol", "bob").await;
                    assert_eq!(st, StatusCode::NOT_IMPLEMENTED, "[{n}] the unsupported-consistency refusal");
                    assert_eq!(raw_mark(&parent, &o), before, "[{n}] the refused call stores no pending mark");
                    continue;
                }

                assert_eq!(
                    run(&worker, &worker.alice, &op, &o, &inv, "note", "n1", "n0").await,
                    StatusCode::OK,
                    "[{n}] unrelated run"
                );
                assert_eq!(
                    raw_mark(&parent, &o),
                    before,
                    "[{n}] a worker write to an unnamed property stores no pending mark"
                );
                if !matches!(op.verb, "rm" | "rmat") {
                    assert_eq!(
                        run(&worker, &worker.alice, &op, &o, &inv, "team", "bob", "bob").await,
                        StatusCode::OK,
                        "[{n}] restating run"
                    );
                    assert_eq!(raw_mark(&parent, &o), before, "[{n}] restating the value stores no pending mark");
                }
                let before = raw_mark(&parent, &o);
                assert_eq!(
                    run(&worker, &worker.alice, &op, &o, &inv, "team", "carol", "bob").await,
                    StatusCode::OK,
                    "[{n}] the changing run"
                );
                assert_eq!(
                    raw_mark(&parent, &o).as_deref(),
                    Some("pending"),
                    "[{n}] ADR-0158 D11: a worker's commit that changes the named property stores `pending` (it was {before:?})"
                );
            }
        }
    }
}

/// `pending` is above every retained event: it withholds what was published before it and what is retained
/// at the subscribe, on the object and under an anchor, and a cursorless subscribe replays nothing. A live
/// event published after the subscribe is still delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_mark_withholds_every_retained_event() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (o, a, x) = (fx.p("o"), fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        fx.must_put(&fx.alice, &a, &team_anchor("bob")).await;
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let (o0, x0) = (fx.publish(&o, "P0"), fx.publish(&x, "Q0"));
        fx.publish(&o, "P1-before");
        fx.publish(&x, "Q1-before");
        for path in [&o, &a] {
            let mut attrs = fx.stored(path);
            attrs.insert(FLOOR.to_string(), "pending".into());
            b.store.put_attrs(path, &attrs).expect("plant pending");
        }
        fx.publish(&o, "P2-retained-after-planting");
        fx.publish(&x, "Q2-retained-after-planting");

        for (topic, cur, markers) in [
            (&o, o0, ["P1-before", "P2-retained-after-planting"]),
            (&x, x0, ["Q1-before", "Q2-retained-after-planting"]),
        ] {
            let s = fx.sse(&fx.alice, topic, Cur::Header(cur), "").await;
            assert_all_withheld(&format!("{n} header {topic}"), &s, &markers);
            let s = fx.sse(&fx.alice, topic, Cur::After(cur), "").await;
            assert_all_withheld(&format!("{n} after {topic}"), &s, &markers);
            let s = fx.sse(&fx.alice, topic, Cur::Fresh, "").await;
            assert!(
                markers.iter().all(|m| !s.has(m)),
                "[{n}] a cursorless subscribe replays nothing under `pending`: {}",
                s.text
            );
            assert!(s.gaps().is_empty(), "[{n}] ...and gets no gap: {}", s.text);
        }

        // ADR-0158: the mark withholds live delivery too. An event published under `pending` is held back with
        // a gap; once a real change replaces the mark, later events arrive.
        let live = crate::tests::live_floor_tests::Live::open_reading(&fx, &fx.alice, &format!("/act/{o}")).await;
        fx.publish(&o, "LIVE-under-pending");
        live.quiet().await;
        fx.must_put(&fx.alice, &o, &json!({"team": "bob", "note": "n0", "$policy": {"read": ["owner", "prop:team", "sub:zed"], "write": ["owner"], "delete": ["owner"]}}).to_string()).await;
        fx.publish(&o, "LIVE-after-the-change");
        assert!(
            live.until("LIVE-after-the-change", std::time::Duration::from_secs(10)).await,
            "[{n}] control: an event after a real change replaces the mark arrives: {}",
            live.text()
        );
        let text = live.text();
        assert!(
            !text.contains("LIVE-under-pending"),
            "[{n}] a live event published under `pending` must be withheld: {text}"
        );
        assert_eq!(
            crate::tests::live_floor_tests::gap_frames(&text).len(),
            1,
            "[{n}] one gap for the withheld live event: {text}"
        );
    }
}

/// A crash between the worker's commit and the parent's replacement leaves `pending`, which fails closed:
/// the events published after the commit are withheld too, until the next authorization change replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_after_the_workers_commit_leaves_pending_and_fails_closed() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let parent = Fx::on(b.store.clone(), false);
        let worker = Fx::on_cfg(b.store.clone(), false, false, true);
        crate::bootstrap::bootstrap_js_runner(&worker.st, &runner);
        deploy_ops(&worker, &parent.root).await;
        let (o, inv) = (parent.p("o1"), parent.p("inv"));
        parent.must_put(&parent.alice, &o, &team_obj("bob")).await;
        parent.must_put(&parent.alice, &inv, r#"{"k":"v"}"#).await;
        let e0 = parent.publish(&o, "C0");
        parent.publish(&o, "C1-before");
        assert_eq!(
            run(&worker, &worker.alice, &ops()[0], &o, &inv, "team", "carol", "bob").await,
            StatusCode::OK,
            "[{n}] the worker's commit"
        );
        parent.publish(&o, "C2-after-the-commit");
        let s = parent.sse(&parent.alice, &o, Cur::Header(e0), "").await;
        assert_all_withheld(n, &s, &["C1-before", "C2-after-the-commit"]);

        // A real authorization change replaces it, and replay resumes after that change.
        parent.must_put(&parent.alice, &o, r#"{"team":"bob"}"#).await;
        parent.publish(&o, "C3-after-the-change");
        let s = parent.sse(&parent.alice, &o, Cur::Header(e0), "C3-after-the-change").await;
        assert!(s.has("C3-after-the-change"), "[{n}] a later change replaces `pending` with a real mark: {}", s.text);
        let (_, seq) = parse_mark(&raw_mark(&parent, &o).expect("the replaced mark"));
        assert!(seq > e0, "[{n}] the replacing mark is a real one");
    }
}

/// Under a real `ProcessExecutor` the parent replaces the worker's `pending` after the run with a mark of its
/// own bus (current epoch, at least the high-water before the run), for the objects the worker's captured
/// `onChange` events list: the bound object and a foreign `set-at` target alike. A resume from before the run
/// is cut with a gap that names no count, an event published after the run replays, and the runs that do not
/// change the named property leave the mark alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_parent_replaces_pending_with_a_real_mark_after_the_run() {
    let Some(runner) = have_runner() else { return };
    let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
        }
        eprintln!("  (skip) restactd binary not built");
        return;
    };
    for op in ops() {
        let n = format!("fs isolation verb={}", op.verb);
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        let inner = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
        let bus = inner.event_bus();
        let mut pe =
            crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
                .expect("process executor");
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host.clone());
        let fx = Fx::over(store.clone(), Arc::new(pe), bus, false);
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        deploy_ops(&fx, &fx.root).await;
        let (o, inv) = (fx.p("o1"), fx.p("inv"));
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        fx.must_put(&fx.alice, &inv, r#"{"k":"v"}"#).await;
        let created = raw_mark(&fx, &o);

        // Controls first: neither leaves a pending mark or moves the real one.
        assert_eq!(run(&fx, &fx.alice, &op, &o, &inv, "note", "n1", "n0").await, StatusCode::OK, "[{n}] unrelated run");
        assert_eq!(raw_mark(&fx, &o), created, "[{n}] a worker write to an unnamed property leaves the mark alone");

        let e0 = fx.publish(&o, "W0");
        let e1 = fx.publish(&o, "W1-before");
        assert_eq!(
            run(&fx, &fx.alice, &op, &o, &inv, "team", "carol", "bob").await,
            StatusCode::OK,
            "[{n}] the changing run"
        );
        let m = raw_mark(&fx, &o).unwrap_or_else(|| panic!("[{n}] no mark after the run"));
        assert_ne!(m, "pending", "[{n}] ADR-0158 D11: the parent replaces `pending` after the run");
        let (epoch, seq) = parse_mark(&m);
        assert_eq!(epoch, epoch_of(&fx), "[{n}] the replacing mark is of the parent's epoch");
        assert!(seq > e1, "[{n}] ...and above the high-water before the run, because it is taken after the run's own events are republished ({seq} <= {e1})");

        let after = raw_mark(&fx, &o);
        fx.publish(&o, "W2-after");
        assert_eq!(
            run(&fx, &fx.alice, &op, &o, &inv, "note", "n2", "n1").await,
            StatusCode::OK,
            "[{n}] a later unrelated run"
        );
        assert_eq!(raw_mark(&fx, &o), after, "[{n}] a run that changes nothing the matcher reads leaves the real mark");
        let s = fx.sse(&fx.alice, &o, Cur::Header(e0), "W2-after").await;
        assert_resume_withholds(&n, &s, &["W1-before"], "W2-after", e1);
    }
}
