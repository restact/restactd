//! A plain read answers by the declaration in force: a row loaded before a declaration change is not judged by the
//! rule that came after it (ADR-0080).
//!
//! Every held case stops the reader right after it loaded the row, so no case depends on timing. Each table runs on
//! every store and reports all its wrong answers at once, without printing what a read returned.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use serde_json::{json, Value};

use crate::executors::ObjectRepr;
use crate::store::{AclRecord, PropertyDefRecord};
use crate::tests::grants_tests::{backends, uniq};
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, route, set_props, At, OTHER};
use crate::tests::running_read_rules_tests::{open_rules, principal, Cfg, Fx, MEMBER, VALUE};
use crate::wasm_exec::{InvokeError, VerbKind};

pub(super) const OWNER: &[&str] = &["owner"];
pub(super) const PUBLIC: &[&str] = &["public"];

/// What a read gave for the member, or for the name it stands for. It never holds a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Got {
    /// The fixture's value, or the name or child that stands for it.
    Value,
    /// The other fixture value.
    Kept,
    Nothing,
    /// Refused `unavailable`.
    Unavailable,
    Other,
}

pub(super) fn got(v: Option<&Value>) -> Got {
    match v.and_then(Value::as_str) {
        Some(VALUE) => Got::Value,
        Some(OTHER) => Got::Kept,
        Some(_) => Got::Other,
        None if v.is_none() => Got::Nothing,
        None => Got::Other,
    }
}

fn refusal(e: &InvokeError) -> Got {
    match e {
        InvokeError::Busy { retry_after_secs: 1, .. } => Got::Unavailable,
        _ => Got::Other,
    }
}

/// The read the case makes, as bob.
#[derive(Clone, Copy, Debug)]
pub(super) enum Place {
    Checked,
    Withheld,
    ForUse,
    Repr,
    /// `get-at` by a verb bound to another object.
    GetAt,
    /// A value the object does not store, taken from the parent's stored record.
    Ancestor,
    SiteRead,
    /// The member names `shape` reports.
    ShapeName,
    /// The children `shape` reports.
    ShapeChild,
}

const PLACES: [Place; 9] = [
    Place::Checked,
    Place::Withheld,
    Place::ForUse,
    Place::Repr,
    Place::GetAt,
    Place::Ancestor,
    Place::SiteRead,
    Place::ShapeName,
    Place::ShapeChild,
];

/// The objects and the declaring verb of one place.
pub(super) struct Set {
    pub(super) fx: Fx,
    place: Place,
    /// The declaring verb whose rule the cases change.
    pub(super) keep: String,
    /// The object that stores the value, whose row the reader is stopped after.
    pub(super) row: String,
    /// The object the reader names.
    pub(super) asked: String,
}

pub(super) async fn set_up(fx: Fx, place: Place, read: &[&str]) -> Set {
    let (mut row, mut asked) = (fx.o(), fx.o());
    let keep = match place {
        Place::Ancestor => {
            let above = route(&fx, At::Pattern);
            let ws = format!("{}/ws", fx.root);
            declare(&fx, &above, "instance", false, read, OWNER);
            declare(&fx, &format!("{ws}/{{id}}:keep"), "instance", true, PUBLIC, OWNER);
            fx.put(&ws, json!({ "x": "1", MEMBER: VALUE })).await;
            fx.put(&format!("{ws}/o"), json!({ "x": "1" })).await;
            (row, asked) = (ws.clone(), format!("{ws}/o"));
            above
        }
        Place::ShapeChild => {
            let keep = format!("{}/o/{{id}}:keep", fx.root);
            declare(&fx, &keep, "instance", false, read, OWNER);
            row = format!("{}/c2", fx.o());
            fx.put(&fx.o(), json!({ "x": "1" })).await;
            fx.put(&row, json!({ MEMBER: VALUE })).await;
            keep
        }
        _ => {
            let keep = route(&fx, At::Pattern);
            declare(&fx, &keep, "instance", false, read, OWNER);
            fx.put(&fx.o(), json!({ "x": "1", MEMBER: VALUE })).await;
            keep
        }
    };
    fx.put(&format!("{}/h", fx.root), json!({ "x": "1" })).await;
    Set { fx, place, keep, row, asked }
}

/// The read, run on the thread that calls it.
pub(super) fn reader(s: &Set) -> Box<dyn FnOnce() -> Got + Send> {
    let (exec, place, asked, row) = (s.fx.exec.clone(), s.place, s.asked.clone(), s.row.clone());
    let verb = format!("{}/h:run", s.fx.root);
    Box::new(move || {
        let bob = principal("bob");
        let ctx = exec.ctx();
        match place {
            Place::Checked | Place::Ancestor => match ctx.read_object_checked(&asked, &bob) {
                Ok(found) => got(found.as_ref().and_then(|a| a.get(MEMBER))),
                Err(e) => refusal(&e),
            },
            Place::Withheld => match ctx.read_object_withheld(&asked, &bob) {
                Ok(found) => got(found.as_ref().and_then(|(a, _)| a.get(MEMBER))),
                Err(e) => refusal(&e),
            },
            Place::ForUse => match ctx.read_object_for_use(&asked, &bob) {
                Ok(found) => got(found.as_ref().and_then(|(a, _)| a.get(MEMBER))),
                Err(e) => refusal(&e),
            },
            Place::Repr => match ctx.object_get_repr(&asked, &bob, None) {
                ObjectRepr::Json(a, _) => got(a.get(MEMBER)),
                ObjectRepr::Absent => Got::Nothing,
                ObjectRepr::Fault => Got::Other,
                ObjectRepr::Refused(e) => refusal(&e),
                _ => Got::Other,
            },
            Place::GetAt => {
                let input = format!("getat {asked} {MEMBER}").into_bytes();
                match exec.invoke(&verb, Some(VerbKind::Action), &bob, input) {
                    Ok(out) => match String::from_utf8_lossy(&out).trim_end() {
                        VALUE => Got::Value,
                        OTHER => Got::Kept,
                        "<none>" => Got::Nothing,
                        "ERR:unavailable" => Got::Unavailable,
                        _ => Got::Other,
                    },
                    Err(_) => Got::Other,
                }
            }
            Place::SiteRead => match ctx.site_read(&asked, MEMBER, "alice", &bob) {
                Ok(v) => got(Some(&v)),
                Err(e @ (InvokeError::Busy { .. } | InvokeError::Unavailable(_))) => refusal(&e),
                Err(_) => Got::Nothing,
            },
            Place::ShapeName => match ctx.object_shape_checked(&asked, &bob) {
                Ok(shape) if shape.properties.iter().any(|p| p == MEMBER) => Got::Value,
                Ok(_) => Got::Nothing,
                Err(e) => refusal(&e),
            },
            Place::ShapeChild => match ctx.object_shape_checked(&asked, &bob) {
                Ok(shape) if shape.children.contains(&row) => Got::Value,
                Ok(_) => Got::Nothing,
                Err(e) => refusal(&e),
            },
        }
    })
}

/// One stop of a reader: `reached` answers when it got there, and it goes on at `go` (30 s at most).
pub(super) fn stop() -> (Receiver<()>, Sender<()>, Box<dyn FnOnce() + Send>) {
    let (reached_tx, reached) = channel();
    let (go, go_rx) = channel();
    let hook = Box::new(move || {
        let _ = reached_tx.send(());
        let _ = go_rx.recv_timeout(Duration::from_secs(30));
    });
    (reached, go, hook)
}

/// Stops the next load of the row: a batch load where the place loads its rows in batches.
fn arm(s: &Set, hook: Box<dyn FnOnce() + Send>) {
    match s.place {
        Place::ShapeChild => s.fx.fault.after_next_load(hook),
        _ => s.fx.fault.after_next_get_attrs(&s.row, hook),
    }
}

/// How many times the row was read from the store.
pub(super) fn reads(fx: &Fx, row: &str) -> usize {
    fx.fault.get_attrs_log().iter().filter(|p| *p == row).count()
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Change {
    ErasedThenOpened,
    ErasedThenRemoved,
    /// The value stays.
    Opened,
    Narrowed,
    /// A declaration of another name in the same object tree.
    OtherName,
    /// A declaration of the same name in another object tree.
    OtherTree,
}

async fn apply(s: &Set, change: Change) {
    let fx = &s.fx;
    let kept = match s.place {
        Place::ShapeChild => json!({ MEMBER: null }),
        _ => json!({ "x": "1", MEMBER: null }),
    };
    match change {
        Change::ErasedThenOpened => {
            fx.put(&s.row, kept).await;
            declare(fx, &s.keep, "instance", false, PUBLIC, OWNER);
        }
        Change::ErasedThenRemoved => {
            fx.put(&s.row, kept).await;
            open_rules(&fx.exec, &s.keep);
            let (status, _) = fx.send("DELETE", &format!("{}/code", s.keep), "application/json", "").await;
            assert_eq!(status.as_u16(), 204, "setup: remove the declaring verb");
        }
        Change::Opened => declare(fx, &s.keep, "instance", false, PUBLIC, OWNER),
        Change::Narrowed => declare(fx, &s.keep, "instance", false, OWNER, OWNER),
        Change::OtherName => {
            let literal = route(fx, At::Literal);
            deploy_declarer(fx, &literal);
            let prop = PropertyDefRecord {
                name: "unrelated".to_string(),
                scope: "instance".to_string(),
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: AclRecord { read: vec!["owner".to_string()], write: vec!["owner".to_string()] },
            };
            set_props(fx, &literal, vec![prop]);
        }
        Change::OtherTree => {
            let tag: String = uniq("pr").chars().filter(char::is_ascii_alphanumeric).collect();
            let elsewhere = format!("{}{}/{{id}}:keep", fx.root, tag.to_lowercase());
            declare(fx, &elsewhere, "instance", false, OWNER, OWNER);
        }
    }
}

struct Case {
    change: Change,
    /// The read list before the change.
    read: &'static [&'static str],
    want: Got,
    /// Whether the change can apply to the row, so a further read of it is allowed.
    applies: bool,
}

const fn case(change: Change, read: &'static [&'static str], want: Got) -> Case {
    Case { change, read, want, applies: !matches!(change, Change::OtherName | Change::OtherTree) }
}

async fn check(cases: &[Case]) {
    let mut wrong = Vec::new();
    for b in backends() {
        for place in PLACES {
            for c in cases {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let s = set_up(fx, place, c.read).await;
                let (reached, go, hook) = stop();
                arm(&s, hook);
                let thread = std::thread::spawn(reader(&s));
                assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "{place:?}: the hold did not fire");
                apply(&s, c.change).await;
                let held = reads(&s.fx, &s.row);
                let _ = go.send(());
                let out = thread.join().expect("reader thread");
                if out != c.want {
                    wrong.push(format!("[{}] {place:?} {:?}: {out:?}, want {:?}", b.name, c.change, c.want));
                }
                if !c.applies && reads(&s.fx, &s.row) != held {
                    wrong.push(format!("[{}] {place:?} {:?}: the row was read again", b.name, c.change));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn an_erased_value_is_not_read_under_a_later_rule() {
    check(&[case(Change::ErasedThenOpened, OWNER, Got::Nothing), case(Change::ErasedThenRemoved, OWNER, Got::Nothing)])
        .await;
}

#[tokio::test]
async fn a_held_read_follows_the_rule_in_force() {
    check(&[case(Change::Opened, OWNER, Got::Value), case(Change::Narrowed, PUBLIC, Got::Nothing)]).await;
}

#[tokio::test]
async fn a_change_that_cannot_apply_leaves_the_answer_and_the_reads() {
    check(&[case(Change::OtherName, PUBLIC, Got::Value), case(Change::OtherTree, PUBLIC, Got::Value)]).await;
}

/// The object's policy stops admitting the caller, and the declaration changes, while the reference is being loaded.
#[tokio::test]
async fn a_reference_whose_use_rule_closed_meanwhile_is_not_used() {
    let mut wrong = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        let s = set_up(fx, Place::ForUse, PUBLIC).await;
        let (reached, go, hook) = stop();
        arm(&s, hook);
        let thread = std::thread::spawn(reader(&s));
        assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "the hold did not fire");
        let closed = json!({ "x": "1", MEMBER: VALUE,
            "$policy": { "read": ["owner"], "write": ["owner"], "delete": ["owner"] } });
        let (status, _) = s.fx.send("PUT", &s.row, "application/json", &closed.to_string()).await;
        assert!(status.is_success(), "setup: close the object");
        declare(&s.fx, &s.keep, "instance", false, &["public", "owner"], OWNER);
        let _ = go.send(());
        let out = thread.join().expect("reader thread");
        if out != Got::Nothing {
            wrong.push(format!("[{}] {out:?}", b.name));
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// With no declaration change the row is read as often as before: once, for each place.
#[tokio::test]
async fn a_read_with_no_declaration_change_reads_the_row_once() {
    let mut wrong = Vec::new();
    for b in backends() {
        for place in PLACES {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let s = set_up(fx, place, PUBLIC).await;
            let (before, asked) = (reads(&s.fx, &s.row), reads(&s.fx, &s.asked));
            let read = reader(&s);
            let out = std::thread::spawn(read).join().expect("reader thread");
            assert_eq!(out, Got::Value, "[{}] {place:?}: control", b.name);
            let made = reads(&s.fx, &s.row) - before;
            if made != 1 {
                wrong.push(format!("[{}] {place:?}: {made} reads of the row", b.name));
            }
            if s.asked != s.row && !matches!(place, Place::ShapeChild) && reads(&s.fx, &s.asked) - asked != 1 {
                wrong.push(format!("[{}] {place:?}: the object asked for was not read once", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
