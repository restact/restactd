//! A `prop:` rule reads a reference on the holder of an inherited value: a change to the reference's declaration
//! during a read is answered like any other (ADR-0080).
//!
//! The holder `ws` stores the member and a reference naming bob; the rule of the objects below it admits whoever
//! the reference names, if they may read the reference. Every held case stops the reader with the holder loaded and
//! not yet judged.

use std::collections::BTreeSet;

use serde_json::json;

use crate::tests::grants_tests::backends;
use crate::tests::plain_read_rules_tests::{got, stop, Got, OWNER, PUBLIC};
use crate::tests::plain_read_rules_turns_tests::{get, held};
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, set_props, OTHER};
use crate::tests::running_read_rules_change_tests::prop;
use crate::tests::running_read_rules_tests::{open_rules, principal, register_recording, Cfg, Fx, MEMBER, NONE, VALUE};
use crate::wasm_exec::inherit_test_hooks::{self as hooks, Point};
use crate::wasm_exec::VerbKind;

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
    s.fx.put(&s.ws, json!({ "x": "1", MEMBER: VALUE })).await;
    match change {
        Change::Opened => set_props(&s.fx, &s.above, vec![prop(REFERENCE, "instance", PUBLIC, OWNER)]),
        Change::Removed => {
            open_rules(&s.fx.exec, &s.above);
            let (status, _) = s.fx.send("DELETE", &format!("{}/code", s.above), "application/json", "").await;
            assert_eq!(status.as_u16(), 204, "setup: remove the declaring verb");
        }
    }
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
