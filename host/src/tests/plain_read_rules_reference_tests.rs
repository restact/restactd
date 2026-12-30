//! A `prop:` rule reads a reference on the holder of an inherited value: a change to the reference's declaration
//! during a read is answered like any other (ADR-0080).
//!
//! The holder `ws` stores the member and a reference naming bob; the rule of the objects below it admits whoever
//! the reference names, if they may read the reference. A case stops the reader with the holder loaded and not yet
//! judged, unless it says otherwise.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::site_checks::registry::{Served, SiteRegistry};
use crate::site_checks::{Hook, Scope, SiteResult};

use crate::tests::grants_tests::backends;
use crate::tests::plain_read_rules_tests::reads;
use crate::tests::plain_read_rules_tests::{got, stop, Got, OWNER, PUBLIC};
use crate::tests::plain_read_rules_turns_tests::{get, held};
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, set_props, OTHER};
use crate::tests::running_read_rules_change_tests::prop;
use crate::tests::running_read_rules_tests::{open_rules, principal, register_recording, Cfg, Fx, MEMBER, NONE, VALUE};
use crate::tests::site_checks_support::{JUDGES_STORED, REV};
use crate::wasm_exec::inherit_test_hooks::{self as hooks, Point};
use crate::wasm_exec::{InvokeError, VerbKind};
use crate::HostBuilder;

const REFERENCE: &str = "reader";

#[derive(Clone, Copy, Debug)]
enum Read {
    SingleGet,
    SecondRow(bool),
    SecondShapeChild,
    GetAt,
    OwnGet,
    /// `get-at` below a holder the call has written to, so the call holds a copy of it.
    BufferedHolder,
}

const READS: [Read; 7] = [
    Read::SingleGet,
    Read::SecondRow(false),
    Read::SecondRow(true),
    Read::SecondShapeChild,
    Read::GetAt,
    Read::OwnGet,
    Read::BufferedHolder,
];

#[derive(Clone, Copy, Debug)]
enum Change {
    Opened,
    Removed,
}

struct Set {
    fx: Fx,
    ws: String,
    /// The declaring verb of the reference, at the holder.
    above: String,
}

async fn set_up(fx: Fx, read: Read, reference: &[&str]) -> Set {
    let ws = format!("{}/ws", fx.root);
    let above = format!("{ws}:keepx");
    declare(&fx, &format!("{ws}/{{id}}:keep"), "instance", true, &["prop:reader"], OWNER);
    deploy_declarer(&fx, &above);
    set_props(&fx, &above, vec![prop(REFERENCE, "instance", reference, OWNER)]);
    fx.put(&ws, json!({ "x": "1", REFERENCE: "bob", MEMBER: VALUE })).await;
    match read {
        // The first child stores the member itself; the second takes it from the holder.
        Read::SecondRow(_) | Read::SecondShapeChild => {
            fx.put(&format!("{ws}/a"), json!({ "x": "1", MEMBER: OTHER })).await;
            let below = if matches!(read, Read::SecondShapeChild) { json!({}) } else { json!({ "x": "1" }) };
            fx.put(&format!("{ws}/b"), below).await;
        }
        _ => {
            fx.put(&format!("{ws}/o"), json!({ "x": "1" })).await;
            register_recording(&fx.exec, &format!("{ws}/{{id}}:run"));
        }
    }
    Set { fx, ws, above }
}

/// What bob gets of the holder's member, read on the thread that calls it.
fn reader(s: &Set, read: Read) -> Box<dyn FnOnce() -> Got + Send> {
    let (exec, st, ws) = (s.fx.exec.clone(), s.fx.st.clone(), s.ws.clone());
    let root = s.fx.root.clone();
    Box::new(move || {
        let bob = principal("bob");
        let ran = |route: String, ops: String| match exec.invoke(&route, Some(VerbKind::Action), &bob, ops.into_bytes())
        {
            Ok(out) => match String::from_utf8_lossy(&out).lines().last() {
                Some(VALUE) => Got::Value,
                Some(NONE) => Got::Nothing,
                _ => Got::Other,
            },
            Err(_) => Got::Other,
        };
        match read {
            Read::SingleGet => {
                let (status, _, member) = get(st, format!("{ws}/o"))();
                if status.is_success() {
                    member
                } else {
                    Got::Other
                }
            }
            Read::SecondRow(listing) => {
                let mask: BTreeSet<String> = [MEMBER.to_string()].into();
                let (ctx, prefix) = (exec.ctx(), format!("{ws}/"));
                let row = format!("{ws}/b");
                let found = if listing {
                    ctx.list_page(&prefix, None, &mask, 10, None, &bob, None)
                        .ok()
                        .and_then(|(r, _)| r.iter().find(|r| r.path == row).map(|r| got(r.values.get(MEMBER))))
                } else {
                    ctx.query_selected(&prefix, None, false, None, 10, None, &bob, None)
                        .ok()
                        .and_then(|(r, _)| r.iter().find(|r| r.path == row).map(|r| got(r.readable.get(MEMBER))))
                };
                found.unwrap_or(Got::Other)
            }
            // The child has nothing of its own, so it is listed only for the inherited value.
            Read::SecondShapeChild => match exec.ctx().object_shape_checked(&ws, &bob) {
                Ok(shape) if shape.children.contains(&format!("{ws}/b")) => Got::Value,
                Ok(_) => Got::Nothing,
                Err(_) => Got::Other,
            },
            Read::GetAt => ran(format!("{root}/h:run"), format!("getat {ws}/o {MEMBER}")),
            Read::OwnGet => ran(format!("{ws}/o:run"), format!("get {MEMBER}")),
            Read::BufferedHolder => ran(format!("{root}/h:run"), format!("setat {ws} note n\ngetat {ws}/o {MEMBER}")),
        }
    })
}

fn cfg(read: Read) -> Cfg {
    Cfg { atomic: matches!(read, Read::BufferedHolder), ..Cfg::default() }
}

/// The holder loses the reference, then its declaration opens or goes.
async fn apply(s: &Set, change: Change) {
    s.fx.put(&s.ws, json!({ "x": "1", REFERENCE: null, MEMBER: VALUE })).await;
    match change {
        Change::Opened => set_props(&s.fx, &s.above, vec![prop(REFERENCE, "instance", PUBLIC, OWNER)]),
        Change::Removed => remove(s).await,
    }
}

/// Removes the declaring verb of the reference.
async fn remove(s: &Set) {
    open_rules(&s.fx.exec, &s.above);
    let (status, _) = s.fx.send("DELETE", &format!("{}/code", s.above), "application/json", "").await;
    assert_eq!(status.as_u16(), 204, "setup: remove the declaring verb");
}

/// The controls of the cases below: an open reference gives the value, a closed one does not.
#[tokio::test]
async fn a_reference_admits_only_where_it_can_be_read() {
    let mut wrong = Vec::new();
    for b in backends() {
        for read in READS {
            for (reference, want) in [(PUBLIC, Got::Value), (OWNER, Got::Nothing)] {
                let fx = Fx::new(b.store.clone(), cfg(read)).await;
                let s = set_up(fx, read, reference).await;
                let out = std::thread::spawn(reader(&s, read)).join().expect("reader thread");
                if out != want {
                    wrong.push(format!("[{}] {read:?}: {out:?}, want {want:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_change_to_a_holders_reference_during_a_read_does_not_admit() {
    let mut wrong = Vec::new();
    for b in backends() {
        for read in READS {
            for change in [Change::Removed, Change::Opened] {
                let fx = Fx::new(b.store.clone(), cfg(read)).await;
                let s = set_up(fx, read, OWNER).await;
                let (reached, go, hook) = stop();
                hooks::once_at(Point::HolderVerdict, &s.ws, MEMBER, hook);
                let thread = std::thread::spawn(reader(&s, read));
                assert!(held(&reached, &thread), "[{}] {read:?}: the hold did not fire", b.name);
                apply(&s, change).await;
                let _ = go.send(());
                let out = thread.join().expect("reader thread");
                if out != Got::Nothing {
                    wrong.push(format!("[{}] {read:?} {change:?}: {out:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The change comes after the call wrote to the holder and before it reads below it.
#[tokio::test]
async fn a_copy_of_a_holder_older_than_a_change_to_its_reference_does_not_admit() {
    let mut wrong = Vec::new();
    for b in backends() {
        for change in [Change::Removed, Change::Opened] {
            let fx = Fx::new(b.store.clone(), cfg(Read::BufferedHolder)).await;
            let s = set_up(fx, Read::BufferedHolder, OWNER).await;
            let ops = format!("setat {ws} note n\n{}\ngetat {ws}/o {MEMBER}", s.fx.hold(), ws = s.ws);
            let route = format!("{}/h:run", s.fx.root);
            let out = s.fx.held_at("bob", &route, &ops, || apply(&s, change)).await;
            if out.last().map(String::as_str) != Some(NONE) {
                wrong.push(format!("[{}] {change:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// As above, with the reference among what the call wrote: that is its value, not who may read it.
#[tokio::test]
async fn a_reference_the_call_wrote_does_not_admit_from_an_older_copy() {
    const WRITERS: &[&str] = &["owner", "sub:bob"];
    let mut wrong = Vec::new();
    for b in backends() {
        for change in [None, Some(Change::Removed), Some(Change::Opened)] {
            let fx = Fx::new(b.store.clone(), cfg(Read::BufferedHolder)).await;
            let s = set_up(fx, Read::BufferedHolder, OWNER).await;
            set_props(&s.fx, &s.above, vec![prop(REFERENCE, "instance", OWNER, WRITERS)]);
            let ops = format!("setat {ws} {REFERENCE} bob\n{}\ngetat {ws}/o {MEMBER}", s.fx.hold(), ws = s.ws);
            let route = format!("{}/h:rec", s.fx.root);
            let seen = register_recording(&s.fx.exec, &route);
            let out =
                s.fx.held_result("bob", &route, &ops, || async {
                    let Some(change) = change else { return };
                    s.fx.put(&s.ws, json!({ "x": "1", MEMBER: null })).await;
                    match change {
                        Change::Opened => {
                            set_props(&s.fx, &s.above, vec![prop(REFERENCE, "instance", PUBLIC, WRITERS)]);
                        }
                        Change::Removed => remove(&s).await,
                    }
                })
                .await;
            // The written reference has no declaration left, so the commit refuses the call.
            let refused = matches!(out, Err(InvokeError::Busy { .. }));
            if refused != matches!(change, Some(Change::Removed)) || (out.is_err() && !refused) {
                wrong.push(format!("[{}] {change:?}: refused {refused}", b.name));
            }
            let seen = seen.lock().expect("answers");
            assert_eq!(seen.first().map(String::as_str), Some("ok"), "[{}] {change:?}: the write was refused", b.name);
            if seen.last().map(String::as_str) != Some(NONE) {
                wrong.push(format!("[{}] {change:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The rule of the member is replaced while the names of a read are asked: what the rule before it took by `prop:`
/// still counts.
#[tokio::test]
async fn a_rule_replaced_while_its_names_are_asked_is_a_change() {
    let fx = Fx::new(backends()[0].store.clone(), Cfg::default()).await;
    let s = set_up(fx, Read::GetAt, OWNER).await;
    let (registry, below) = (s.fx.exec.registry().clone(), format!("{}/o", s.ws));
    let noted = registry.declaration_mark();
    let changed = registry.any_read_name(&below, MEMBER, noted, |n| registry.declaration_changed(&below, n, noted));
    assert!(!changed, "control: nothing changed yet");
    set_props(&s.fx, &s.above, vec![prop(REFERENCE, "instance", PUBLIC, OWNER)]);
    let mut replaced = false;
    let changed = registry.any_read_name(&below, MEMBER, noted, |n| {
        let changed = registry.declaration_changed(&below, n, noted);
        if !std::mem::replace(&mut replaced, true) {
            declare(&s.fx, &format!("{}/{{id}}:keep", s.ws), "instance", true, PUBLIC, OWNER);
        }
        changed
    });
    assert!(replaced && changed, "the reference of the replaced rule was not asked");
}

type Armed = Arc<Mutex<Option<(String, Box<dyn FnOnce() + Send>)>>>;

/// A site check for listed rows that runs the armed hook once, when it is shown that row.
fn row_check(armed: &Armed) -> Arc<SiteRegistry> {
    let armed = armed.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        let due = armed.lock().expect("armed").take_if(|(route, _)| route == r.route().trim_start_matches('/'));
        if let Some((_, run)) = due {
            run();
        }
        true
    })
    .skip(JUDGES_STORED);
    let b = HostBuilder::new().site_check_time_ms(30_000).register_site_check(Scope::under("/"), REV, hook);
    let served = Served { process_isolation: false };
    let built = SiteRegistry::build_timed(&b.site_checks, served, b.site_check_time_ms).expect("a valid list");
    built.expect("one registration")
}

/// The change comes after the first row is judged and before the second is, both loaded in one batch and the holder
/// loaded for the first. Only a listing has a step between two rows; the second row's answer is the assertion.
#[tokio::test]
async fn a_change_between_two_listed_rows_does_not_admit_the_second() {
    let mut wrong = Vec::new();
    for b in backends() {
        for change in [Change::Removed, Change::Opened] {
            let armed = Armed::default();
            let checks = row_check(&armed);
            let fx = Fx::new_with(b.store.clone(), Cfg::default(), |exec| exec.set_site_checks(Some(checks))).await;
            let s = set_up(fx, Read::SecondRow(true), OWNER).await;
            let (first, second) = (format!("{}/a", s.ws), format!("{}/b", s.ws));
            // The first row takes the member from the holder too.
            s.fx.put(&first, json!({ "x": "1" })).await;
            let before = reads(&s.fx, &second);
            let (reached, go, hook) = stop();
            *armed.lock().expect("armed") = Some((format!("{first}:get"), hook));
            let (exec, prefix, row) = (s.fx.exec.clone(), format!("{}/", s.ws), second.clone());
            let thread = std::thread::spawn(move || {
                let mask: BTreeSet<String> = [MEMBER.to_string()].into();
                let page = exec.ctx().list_page(&prefix, None, &mask, 10, None, &principal("bob"), None);
                page.ok().and_then(|(r, _)| r.iter().find(|r| r.path == row).map(|r| got(r.values.get(MEMBER))))
            });
            let at = format!("[{}] {change:?}", b.name);
            assert!(held(&reached, &thread), "{at}: the hold did not fire");
            assert!(reads(&s.fx, &second) - before == 1, "{at}: the second row was not loaded with the first");
            apply(&s, change).await;
            let _ = go.send(());
            let out = thread.join().expect("reader thread");
            if out != Some(Got::Nothing) {
                wrong.push(format!("{at}: {out:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
