//! restactd#2329: a creation below a path that is not stored yet holds that path, so it and the
//! path's own creation run one after the other. One at a time, the second of the two is refused.
//!
//! The harness and its two-thread interleavings are those of `anchor_create_race_tests`; nothing
//! sleeps. Every case loops the in-memory and filesystem stores and, under `--features postgres`
//! with `RESTACT_DATABASE_URL`, PostgreSQL.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::Duration;

use crate::ancestry_guard::{AncestryGuard, CreateOrigin};
use crate::coordinator::{Coordinator, FileLockCoordinator};
use crate::policy::Policy;
use crate::store::{FsStore, Store};
use crate::tests::anchor_create_race_tests::{
    isolated_pair, nodes, on_separate_stripes, report, spawn, tag, warm, Cfg, Chan, Ev, Fx, Kind, Node, Out, ATOMIC,
    CFG, KINDS,
};
use crate::tests::grants_tests::token;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec};
use crate::{InvokeError, VerbKind};

const STEP: Duration = Duration::from_secs(30);
/// Segments added to the root and one child in the deep cases: the rows have as many segments as a new
/// object may.
const DEEP: usize = crate::wasm_exec::MAX_NEW_OBJECT_SEGMENTS - 2;
/// A missing parent deeper than this many segments is held as the path's prefix of this length.
const FOLD: usize = 4;

/// Coupled binding with inheritance on: the guard the server runs with both.
const GUARDED: Cfg = Cfg { guard: AncestryGuard::ObjectsAndDefinitions, ..CFG };
/// Coupled binding with inheritance off: only the ancestor claim stands.
const CLAIM_ONLY: Cfg = Cfg { inherit: false, ..GUARDED };

fn cfg_for(kind: Kind, base: Cfg) -> Cfg {
    Cfg { atomic: kind.cfg().atomic, ..base }
}

/// The private, marked policy of the parent that is being created.
const PRIVATE: &str = r#"{"k":"v","$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;

fn bob(fx: &Fx) -> String {
    format!("bo{}", fx.root)
}

/// How bob creates the child.
#[derive(Clone, Copy, Debug)]
enum By {
    Verb(Kind),
    /// An atomic write set: the child, and an object beside the contested parent.
    Set(Kind),
    /// A `PUT` carrying its own `$policy`, marked or not.
    Own {
        marked: bool,
    },
    /// `secret_seal` on the secrets mount.
    Seal,
    /// An atomic write set that deletes the parent and creates the child.
    Swap,
}

impl By {
    fn of(kind: Kind) -> Self {
        match kind {
            Kind::AtomicSetAt | Kind::AtomicBound => By::Set(kind),
            _ => By::Verb(kind),
        }
    }

    /// The write commits after the verb has returned, where a refusal is dropped and the call
    /// still answers success.
    fn commits_after_answering(self) -> bool {
        matches!(self, By::Set(_) | By::Swap | By::Verb(Kind::Bound | Kind::AtomicSetAt | Kind::AtomicBound))
    }

    /// Whether anything the creation writes beside the child is stored.
    fn stored_beside(self, fx: &Fx) -> bool {
        matches!(self, By::Set(_)) && fx.exists(&fx.p("beside"))
    }

    fn create(self, fx: &Fx, path: &str) -> Out {
        match self {
            By::Verb(kind) => bob_creates(fx, kind, path),
            By::Set(kind) => {
                let beside = fx.p("beside");
                let (at, first) = match kind {
                    Kind::AtomicBound => (path.to_string(), "set k v".to_string()),
                    _ => (fx.p("drv"), format!("setat {path} k v")),
                };
                invoke_as(fx, &bob(fx), &at, &format!("{first}\nsetat {beside} k v"))
            }
            By::Own { marked } => {
                let body = format!(
                    r#"{{"k":"v","$policy":{{"inherit":{marked},"read":["owner"],"write":["owner"],"delete":["owner"]}}}}"#
                );
                fx.answer(fx.http("PUT", path, Some(&token(&bob(fx))), "application/json", &body))
            }
            By::Swap => {
                let parent = path.rsplit_once('/').expect("a parent").0;
                invoke_as(fx, &bob(fx), &fx.p("drv"), &format!("delat {parent}\nsetat {path} k v"))
            }
            By::Seal => {
                let r = fx.exec.secret_seal(
                    path,
                    &principal(&bob(fx)),
                    zeroize::Zeroizing::new(b"v".to_vec()),
                    None,
                    CreateOrigin::REQUEST,
                );
                match r {
                    Ok(_) => Out::Stored,
                    Err(InvokeError::NotFound) => refused("not-found"),
                    Err(InvokeError::Refused { code, detail }) => Out::Refused { code: code.to_string(), detail },
                    Err(e) => refused(&format!("{e:?}")),
                }
            }
        }
    }
}

fn refused(code: &str) -> Out {
    Out::Refused { code: code.into(), detail: String::new() }
}

fn principal(subject: &str) -> crate::auth::Principal {
    crate::auth::Principal {
        subject: Some(subject.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
    }
}

/// `kind`'s creation of `path` by bob, who creates below alice's paths.
fn bob_creates(fx: &Fx, kind: Kind, path: &str) -> Out {
    let who = token(&bob(fx));
    match kind {
        Kind::Json => fx.answer(fx.http("PUT", path, Some(&who), "application/json", r#"{"k":"v"}"#)),
        Kind::Binary => fx.answer(fx.http("PUT", path, Some(&who), "application/octet-stream", "bytes")),
        Kind::SetAt | Kind::AtomicSetAt => invoke_as(fx, &bob(fx), &fx.p("drv"), &format!("setat {path} k v")),
        Kind::Bound | Kind::AtomicBound => invoke_as(fx, &bob(fx), path, "set k v"),
    }
}

fn invoke_as(fx: &Fx, subject: &str, path: &str, ops: &str) -> Out {
    invoke_at(fx, subject, &format!("{path}:run"), ops)
}

fn invoke_at(fx: &Fx, subject: &str, route: &str, ops: &str) -> Out {
    let who = principal(subject);
    match fx.exec.invoke(route, Some(VerbKind::Action), &who, ops.as_bytes().to_vec()) {
        Ok(out) => {
            String::from_utf8_lossy(&out).lines().find_map(|l| l.strip_prefix("ERR:")).map_or(Out::Stored, |e| {
                let (code, detail) = e.split_once(':').unwrap_or((e, ""));
                Out::Refused { code: code.into(), detail: detail.into() }
            })
        }
        Err(InvokeError::Refused { code, detail }) => Out::Refused { code: code.to_string(), detail },
        Err(InvokeError::Guest { code, message }) => Out::Refused { code, detail: message },
        Err(InvokeError::Unavailable(d)) => Out::Refused { code: "unavailable".into(), detail: d },
        Err(e) => Out::Refused { code: format!("{e:?}"), detail: String::new() },
    }
}

fn alice_takes(fx: &Fx, path: &str) -> Out {
    // A host without folder rules refuses the marker.
    let body = if fx.st.policy_inheritance { PRIVATE.to_string() } else { PRIVATE.replace(r#""inherit":true,"#, "") };
    fx.put(path, &body)
}

struct Raced {
    parent: Out,
    child: Out,
    /// Whether the first writer held the contested path while it was storing.
    held: bool,
}

/// The key on which a creation below `x` and `x`'s own creation meet.
fn contested(x: &str) -> String {
    x.split('/').take(FOLD).collect::<Vec<_>>().join("/")
}

/// Whether the parked writer holds `key` so that the other side must wait. Where locks are shared, a
/// shared holder makes another shared request wait for nothing.
fn keeps_out(parked: &Fx, key: &str) -> bool {
    parked.tap.holds(key) && (parked.tap.exclusive_asked(key) || !parked.tap.spans_nodes())
}

/// The child is parked at its store write; then alice's creation of `x` starts.
fn child_first(cf: &Arc<Fx>, pf: &Arc<Fx>, x: &str, row: &str, by: By) -> Raced {
    child_first_meeting(cf, pf, &contested(x), x, row, by)
}

/// As `child_first`, naming the key the two writes meet on.
fn child_first_meeting(cf: &Arc<Fx>, pf: &Arc<Fx>, key: &str, x: &str, row: &str, by: By) -> Raced {
    cf.tap.clear();
    pf.tap.clear();
    let park = cf.fault.park_next_put_attrs(row);
    let target = row.to_string();
    let c = spawn("child", cf, move |fx| by.create(fx, &target));
    assert!(park.wait_reached(STEP), "the creation of {row} never reached the store");
    let held = cf.tap.holds(key);
    cf.chan.drain();
    let target = x.to_string();
    let p = spawn("parent", pf, move |fx| alice_takes(fx, &target));
    // Without the lock nothing holds the parent back: let it finish, so the end state is stable.
    let what = format!("the creation of {x} on {} to ask for {key}, or to end", pf.st.store.backend_tag());
    pf.chan.until(&what, |e| match e {
        Ev::Asked(k) => held && k.iter().any(|k| k == key) && (pf.tap.exclusive_asked(key) || !pf.tap.spans_nodes()),
        Ev::Done(who) => *who == "parent",
    });
    park.release();
    Raced { child: c.join().expect("child"), parent: p.join().expect("parent"), held }
}

/// Alice's creation of `x` is parked at its store write; then the child's starts.
fn parent_first(cf: &Arc<Fx>, pf: &Arc<Fx>, x: &str, row: &str, by: By) -> Raced {
    let key = contested(x);
    cf.tap.clear();
    pf.tap.clear();
    let park = pf.fault.park_next_put_attrs(x);
    let target = x.to_string();
    let p = spawn("parent", pf, move |fx| alice_takes(fx, &target));
    assert!(park.wait_reached(STEP), "the creation of {x} never reached the store");
    let held = keeps_out(pf, &key);
    cf.chan.drain();
    let target = row.to_string();
    let c = spawn("child", cf, move |fx| by.create(fx, &target));
    let what = format!("the {by:?} creation of {row} on {} to ask for {key}, or to end", cf.st.store.backend_tag());
    let e = cf.chan.until(&what, |e| match e {
        Ev::Asked(k) => held && k.contains(&key),
        Ev::Done(who) => *who == "child",
    });
    let held = held && matches!(e, Ev::Asked(_));
    park.release();
    Raced { child: c.join().expect("child"), parent: p.join().expect("parent"), held }
}

fn state(cf: &Fx, x: &str, row: &str, r: &Raced) -> String {
    format!(
        "parent: {}; child: {}; parent stored: {}; child stored: {}; the parent's path was held: {}",
        r.parent.code(),
        r.child.code(),
        cf.exists(x),
        cf.exists(row),
        r.held
    )
}

/// Child first, then parent: the parent's creation is the one that is refused.
fn check_child_first(fx: &Fx, x: &str, row: &str, r: &Raced) -> Result<(), String> {
    if r.child == Out::Stored && r.parent.code() == "ancestor-claim" && !fx.exists(x) && fx.exists(row) {
        return Ok(());
    }
    Err(state(fx, x, row, r))
}

/// Parent first, then child: the child's creation is the one that is refused, and nothing of it is
/// stored. A write that commits after answering says success, once it has waited for the parent.
fn check_parent_first(fx: &Fx, x: &str, row: &str, by: By, r: &Raced) -> Result<(), String> {
    let dropped = by.commits_after_answering() && r.child == Out::Stored && r.held;
    let refused = matches!(r.child.code(), "not-found" | "conflict") || dropped;
    if r.parent == Out::Stored && refused && fx.exists(x) && !fx.exists(row) && !by.stored_beside(fx) {
        return Ok(());
    }
    Err(state(fx, x, row, r))
}

/// Where the contested parent and the child sit.
#[derive(Clone, Copy, Debug)]
struct Shape {
    /// The contested parent is below a marked anchor that admits bob.
    outer: bool,
    /// More than one parent of the child is missing.
    deep: bool,
}

const SHAPES: [Shape; 4] = [
    Shape { outer: false, deep: false },
    Shape { outer: false, deep: true },
    Shape { outer: true, deep: false },
    Shape { outer: true, deep: true },
];

/// `(the contested parent, bob's row below it)`, with the outer anchor stored when asked for.
fn lay_out(fx: &Fx, shape: Shape) -> (String, String) {
    if shape.outer {
        let who = bob(fx);
        fx.must_put(
            &fx.p("o"),
            &format!(
                r#"{{"$policy":{{"inherit":true,"read":["owner","sub:{who}"],"write":["owner","sub:{who}"],"delete":["owner"]}}}}"#
            ),
        );
    }
    let x = fx.p(if shape.outer { "o/x" } else { "x" });
    let row = if shape.deep { format!("{x}/b/d") } else { format!("{x}/d") };
    (x, row)
}

/// Every backend, creating write path and tree shape, each on a fresh tree.
fn race_matrix(base: Cfg, shapes: &[Shape], parent_leads: bool) {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for &shape in shapes {
            for kind in KINDS {
                let fx = Fx::new(&node, cfg_for(kind, base), &tag);
                let (x, row) = lay_out(&fx, shape);
                let res = if parent_leads {
                    let by = By::of(kind);
                    let r = parent_first(&fx, &fx, &x, &row, by);
                    check_parent_first(&fx, &x, &row, by, &r)
                } else {
                    let r = child_first(&fx, &fx, &x, &row, By::Verb(kind));
                    check_child_first(&fx, &x, &row, &r)
                };
                if let Err(e) = res {
                    failures.push(format!("[{}/{shape:?}/{kind:?}] {e}", node.name));
                }
            }
        }
    }
    report(failures);
}

#[test]
fn a_child_being_created_refuses_the_private_parent() {
    race_matrix(GUARDED, &SHAPES, false);
}

#[test]
fn a_private_parent_being_created_refuses_the_child() {
    race_matrix(GUARDED, &SHAPES, true);
}

/// Guard: with inheritance off there is no parent lock. The parent's policy never governs the child,
/// so "parent, then child" stores both and both outcomes for the parent are allowed.
#[test]
fn control_with_inheritance_off_a_child_takes_only_its_own_key() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let fx = Fx::new(&node, cfg_for(kind, CLAIM_ONLY), &tag);
            let (x, row) = lay_out(&fx, Shape { outer: false, deep: false });
            fx.tap.clear();
            let park = fx.fault.park_next_put_attrs(&row);
            let target = row.clone();
            let c = spawn("child", &fx, move |fx| bob_creates(fx, kind, &target));
            assert!(park.wait_reached(STEP), "the creation of {row} never reached the store");
            let asked = fx.tap.asked();
            let target = x.clone();
            let p = spawn("parent", &fx, move |fx| alice_takes(fx, &target));
            fx.chan.until("the parent's end", |e| matches!(e, Ev::Done("parent")));
            park.release();
            let (child, parent) = (c.join().expect("child"), p.join().expect("parent"));
            let parent_ok = match parent.code() {
                "stored" => fx.exists(&x),
                "ancestor-claim" => !fx.exists(&x),
                _ => false,
            };
            if child != Out::Stored || !fx.exists(&row) || !parent_ok || asked != vec![vec![row.clone()]] {
                failures.push(format!(
                    "[{}/{kind:?}] child {child:?}; parent {parent:?}; the child's lock requests: {asked:?}",
                    node.name
                ));
            }
        }
    }
    report(failures);
}

/// An isolating parent and its worker: two stores and file locks over one directory.
#[test]
fn a_workers_child_and_the_parents_private_parent_take_turns() {
    let mut failures = Vec::new();
    for kind in [Kind::SetAt, Kind::Bound] {
        for parent_leads in [false, true] {
            let pair = isolated_pair(GUARDED);
            warm(&pair);
            let (x, row) = lay_out(&pair.parent, Shape { outer: false, deep: false });
            let (w, p) = (&pair.worker, &pair.parent);
            let res = if parent_leads {
                let r = parent_first(w, p, &x, &row, By::Verb(kind));
                check_parent_first(p, &x, &row, By::Verb(kind), &r)
            } else {
                let r = child_first(w, p, &x, &row, By::Verb(kind));
                check_child_first(p, &x, &row, &r)
            };
            if let Err(e) = res {
                failures.push(format!("[isolation/{kind:?}/parent first {parent_leads}] {e}"));
            }
        }
    }
    report(failures);
}

// ---- a child with its own policy, and the seal ------------------------------

#[test]
fn a_child_carrying_its_own_policy_and_the_private_parent_take_turns() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for marked in [false, true] {
            for (deep, parent_leads) in [(false, false), (false, true), (true, false), (true, true)] {
                let fx = Fx::new(&node, GUARDED, &tag);
                let (x, row) = lay_out(&fx, Shape { outer: false, deep });
                let by = By::Own { marked };
                let res = if parent_leads {
                    let r = parent_first(&fx, &fx, &x, &row, by);
                    check_parent_first(&fx, &x, &row, by, &r)
                } else {
                    let r = child_first(&fx, &fx, &x, &row, by);
                    check_child_first(&fx, &x, &row, &r)
                };
                if let Err(e) = res {
                    failures
                        .push(format!("[{}/marked {marked}/deep {deep}/parent first {parent_leads}] {e}", node.name));
                }
            }
        }
    }
    report(failures);
}

/// The value reaches the backend once when the seal is stored, and never when it is refused.
#[test]
fn a_seal_and_the_private_parent_take_turns() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for parent_leads in [false, true] {
            let fx = Fx::new(&node, GUARDED, &tag);
            let (x, row) = (fx.p("x"), fx.p("x/secrets/s"));
            let res = if parent_leads {
                let r = parent_first(&fx, &fx, &x, &row, By::Seal);
                check_parent_first(&fx, &x, &row, By::Seal, &r)
            } else {
                let r = child_first(&fx, &fx, &x, &row, By::Seal);
                check_child_first(&fx, &x, &row, &r)
            };
            let puts = fx.seals.puts.load(Ordering::SeqCst);
            let want = usize::from(!parent_leads);
            if res.is_err() || puts != want {
                failures.push(format!(
                    "[{}/parent first {parent_leads}] {}; backend writes: {puts}, wanted {want}",
                    node.name,
                    res.err().unwrap_or_default()
                ));
            }
        }
    }
    report(failures);
}

// ---- what happens between the two passes ------------------------------------

/// Create `row` as bob, running `hook` when the write asks for `row` and `parent` together, on a
/// thread that holds nothing. Answers what the write answered and whether the hook ran.
fn create_with_between(
    fx: &Arc<Fx>,
    by: By,
    row: &str,
    parent: &str,
    hook: impl FnOnce(&Fx) + Send + 'static,
) -> (Out, bool) {
    let ran = Arc::new(AtomicBool::new(false));
    let (other, flag) = (fx.clone(), ran.clone());
    fx.tap.between(
        &[row, parent],
        Box::new(move || {
            std::thread::spawn(move || hook(&other)).join().expect("the between hook");
            flag.store(true, Ordering::SeqCst);
        }),
    );
    let out = by.create(fx, row);
    fx.tap.forget_between();
    (out, ran.load(Ordering::SeqCst))
}

#[test]
fn a_parent_deleted_between_the_passes_is_a_conflict_and_nothing_is_stored() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let fx = Fx::new(&node, cfg_for(kind, GUARDED), &tag);
            // `x` is stored on the first pass and `x/m` is not, so the write runs again.
            let (x, row) = (fx.p("x"), fx.p("x/m/d"));
            fx.must_put(&x, r#"{"k":"v"}"#);
            let target = x.clone();
            let (out, ran) = create_with_between(&fx, By::Verb(kind), &row, &fx.p("x/m"), move |fx| {
                assert_eq!(fx.delete(&target), Out::Stored, "delete the parent");
            });
            if !ran || out.code() != "conflict" || fx.exists(&row) {
                failures.push(format!(
                    "[{}/{kind:?}] hook ran: {ran}; {out:?}; child stored: {}",
                    node.name,
                    fx.exists(&row)
                ));
            }
        }
    }
    report(failures);
}

#[test]
fn a_parent_marked_between_the_passes_that_admits_the_child_is_stored_below() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let fx = Fx::new(&node, cfg_for(kind, GUARDED), &tag);
            let (x, row) = lay_out(&fx, Shape { outer: false, deep: false });
            let (out, ran) = create_below_a_parent_marked_between(&fx, By::Verb(kind), &row, &x);
            if !ran || out != Out::Stored || !fx.exists(&row) {
                failures.push(format!("[{}/{kind:?}] hook ran: {ran}; {out:?}", node.name));
            }
        }
    }
    report(failures);
}

/// Create `row` as bob while, between its passes, alice creates `x` marked and admitting him.
fn create_below_a_parent_marked_between(fx: &Arc<Fx>, by: By, row: &str, x: &str) -> (Out, bool) {
    let (target, who) = (x.to_string(), bob(fx));
    create_with_between(fx, by, row, &contested(x), move |fx| {
        fx.must_put(
            &target,
            &format!(
                r#"{{"$policy":{{"inherit":true,"read":["owner","sub:{who}"],"write":["owner","sub:{who}"],"delete":["owner"]}}}}"#
            ),
        );
    })
}

/// Up to four segments the new parent is a key the write holds, so it stores below it. Deeper, only
/// the prefix is held, and nothing would order the write against a delete of the parent: it conflicts.
#[test]
fn a_parent_marked_between_the_passes_conflicts_only_when_deeper_than_four_segments() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            for segments in [3, 4, 5, 6] {
                let fx = Fx::new(&node, cfg_for(kind, GUARDED), &tag);
                let x = fx.p(&format!("{}x", "s/".repeat(segments - 2)));
                let row = format!("{x}/d");
                let by = By::of(kind);
                let (out, ran) = create_below_a_parent_marked_between(&fx, by, &row, &x);
                let at = format!("[{}/{kind:?}/{segments} segments] hook ran: {ran}; {out:?}", node.name);
                if segments <= FOLD {
                    if !ran || out != Out::Stored || !fx.exists(&row) {
                        failures.push(at);
                    }
                    continue;
                }
                // A lost race is answered even by a write that commits after the verb returns.
                if !ran || out.code() != "conflict" || fx.exists(&row) || by.stored_beside(&fx) {
                    failures.push(format!("{at}; child stored: {}", fx.exists(&row)));
                    continue;
                }
                let retry = by.create(&fx, &row);
                if retry != Out::Stored || !fx.exists(&row) {
                    failures.push(format!("{at}; retry: {retry:?}"));
                }
            }
        }
    }
    report(failures);
}

/// Guard: a parent the atomic set creates is already held, so it causes no second pass.
#[test]
fn control_an_atomic_set_that_creates_the_parent_takes_one_pass() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, Cfg { guard: GUARDED.guard, ..ATOMIC }, &tag);
        fx.must_put(&fx.root, r#"{"k":"v"}"#);
        let (x, row) = lay_out(&fx, Shape { outer: false, deep: false });
        let ops = format!("setat {row} k v\nsetat {x} k v");
        let drv = fx.p("drv");
        fx.tap.clear();
        let out = invoke_as(&fx, &bob(&fx), &drv, &ops);
        let asked = fx.tap.asked();
        if out != Out::Stored || !fx.exists(&x) || !fx.exists(&row) || asked.len() != 1 {
            failures.push(format!("[{}] {out:?}; lock requests: {asked:?}", node.name));
        }
    }
    report(failures);
}

/// Guard: with the ancestor-creation guard off, a creation below missing parents with no anchor above
/// holds none of them and takes one pass.
#[test]
fn control_a_creation_with_no_anchor_above_takes_one_pass() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let fx = Fx::new(&node, cfg_for(kind, Cfg { guard: AncestryGuard::Off, ..GUARDED }), &tag);
            let row = fx.p("m1/m2/d");
            fx.tap.clear();
            let out = bob_creates(&fx, kind, &row);
            let asked = fx.tap.asked();
            if out != Out::Stored || asked != vec![vec![row.clone()]] {
                failures.push(format!("[{}/{kind:?}] {out:?}; lock requests: {asked:?}", node.name));
            }
        }
    }
    report(failures);
}

// ---- which paths a creation holds ------------------------------------------

/// While its row is being stored, a creation holds each parent that is not stored, shared.
#[test]
fn a_creation_holds_its_missing_parents_shared_while_it_stores() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let fx = Fx::new(&node, cfg_for(kind, GUARDED), &tag);
            let row = fx.p("m1/m2/d");
            let missing = [fx.root.clone(), fx.p("m1"), fx.p("m1/m2")];
            let park = fx.fault.park_next_put_attrs(&row);
            fx.tap.clear();
            let target = row.clone();
            let w = spawn("write", &fx, move |fx| bob_creates(fx, kind, &target));
            assert!(park.wait_reached(STEP), "the creation never reached the store");
            let not_held: Vec<&String> = missing.iter().filter(|m| !fx.tap.holds(m)).collect();
            let shared = fx.tap.shared_asked().pop().unwrap_or_default();
            let not_shared: Vec<&String> = missing.iter().filter(|m| !shared.contains(m)).collect();
            park.release();
            let out = w.join().expect("writer");
            let depth = fx.tap.max_depth.load(Ordering::SeqCst);
            if out != Out::Stored || !not_held.is_empty() || !not_shared.is_empty() || depth > 1 {
                failures.push(format!(
                    "[{}/{kind:?}] {out:?}; not held: {not_held:?}; not asked shared: {not_shared:?}; nesting {depth}",
                    node.name
                ));
            }
        }
    }
    report(failures);
}

/// Guard: with every parent stored and no anchor, a creation asks once, for its own path, and reads the
/// object and its parents no more often than a host that takes no parent lock (the guard off).
#[test]
fn control_a_creation_with_every_parent_stored_takes_its_own_key_once() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let mut reads = Vec::new();
            for guard in [AncestryGuard::Off, GUARDED.guard] {
                let fx = Fx::new(&node, cfg_for(kind, Cfg { guard, ..GUARDED }), &tag);
                let parents = [fx.root.clone(), fx.p("g"), fx.p("g/h")];
                for p in &parents {
                    fx.must_put(p, r#"{"k":"v"}"#);
                }
                // Bob writes below alice's rows: they carry no policy, so nothing governs them.
                let row = fx.p("g/h/d");
                fx.tap.clear();
                let before = fx.fault.get_attrs_log().len();
                let out = bob_creates(&fx, kind, &row);
                let log = fx.fault.get_attrs_log().split_off(before);
                let count = |p: &String| log.iter().filter(|l| *l == p).count();
                reads.push(parents.iter().chain([&row]).map(count).collect::<Vec<_>>());
                let asked = fx.tap.asked();
                if out != Out::Stored || asked != vec![vec![row.clone()]] {
                    failures.push(format!("[{}/{kind:?}] {out:?}; lock requests: {asked:?}", node.name));
                }
            }
            if reads[1].iter().zip(&reads[0]).any(|(with, without)| with > without) {
                failures.push(format!(
                    "[{}/{kind:?}] reads of root, g, g/h, row: {:?} with the guard, {:?} without",
                    node.name, reads[1], reads[0]
                ));
            }
        }
    }
    report(failures);
}

/// Guard: an update takes no lock for parents, stored or not.
#[test]
fn control_an_update_below_missing_parents_takes_its_own_key_once() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, GUARDED, &tag);
        let row = fx.p("m1/m2/d");
        fx.must_put(&row, r#"{"k":"v"}"#);
        fx.tap.clear();
        let out = fx.put(&row, r#"{"k":"w"}"#);
        let asked = fx.tap.asked();
        if out != Out::Stored || asked != vec![vec![row.clone()]] {
            failures.push(format!("[{}] {out:?}; lock requests: {asked:?}", node.name));
        }
    }
    report(failures);
}

// ---- deep paths --------------------------------------------------------------

fn deep_path(fx: &Fx, below: &str) -> String {
    format!("{}{}", fx.p(below), "/s".repeat(DEEP))
}

/// A fixture whose root keeps every prefix of `rels` on its own lock stripe, so a parked side never
/// holds up a key it does not ask for.
fn fx_over(node: &Node, cfg: Cfg, tag: &str, n: usize, rels: &[String]) -> Arc<Fx> {
    let mut paths = BTreeSet::new();
    for rel in rels {
        paths.extend(rel.match_indices('/').map(|(end, _)| &rel[..end]));
        paths.insert(rel);
    }
    fx_apart(node, cfg, tag, n, &paths)
}

/// A fixture whose root keeps itself, the harness's own paths and `rels` on separate lock stripes.
fn fx_apart(node: &Node, cfg: Cfg, tag: &str, n: usize, rels: &BTreeSet<&str>) -> Arc<Fx> {
    let mut paths = BTreeSet::from(["beside", "drv", "keep"]);
    paths.extend(rels);
    let root = (0..2_000)
        .map(|i| format!("{tag}y{n}r{i}"))
        .find(|root| on_separate_stripes(node.coord.as_ref(), root, paths.iter().copied()))
        .expect("a root with the paths on separate stripes");
    Fx::on(node.store.clone(), node.coord.clone(), cfg, root, Chan::new(), true)
}

/// Where a private parent at some depth and the other creation below it sit.
#[derive(Clone, Copy, Debug)]
struct Depth {
    /// Segments of the private parent's path, the root counted.
    parent: usize,
    /// Levels from the parent down to the child.
    below: usize,
    /// The parent's own parents are stored.
    stored: bool,
    parent_leads: bool,
}

fn depths(parents: [usize; 2]) -> Vec<Depth> {
    let mut all = Vec::new();
    for parent in parents {
        for below in [1, 3] {
            for stored in [false, true] {
                for parent_leads in [false, true] {
                    all.push(Depth { parent, below, stored, parent_leads });
                }
            }
        }
    }
    all
}

impl Depth {
    /// `(the parent, the child)` below the root.
    fn rels(self) -> [String; 2] {
        let x = format!("{}x", "s/".repeat(self.parent - 2));
        let row = format!("{x}/{}d", "b/".repeat(self.below - 1));
        [x, row]
    }

    /// Store what the case needs, run the two creations, and judge what is stored.
    fn run(self, cf: &Arc<Fx>, pf: &Arc<Fx>, by: By) -> Result<(), String> {
        let [x, row] = self.rels().map(|r| pf.p(&r));
        if self.stored {
            let mut p = String::new();
            for segment in x.rsplit_once('/').expect("a parent").0.split('/') {
                p = if p.is_empty() { segment.to_string() } else { format!("{p}/{segment}") };
                pf.must_put(&p, r#"{"k":"v"}"#);
            }
        }
        if self.parent_leads {
            let r = parent_first(cf, pf, &x, &row, by);
            let dropped = by.commits_after_answering() && r.child == Out::Stored && r.held;
            let refused = matches!(r.child.code(), "not-found" | "forbidden") || dropped;
            if r.parent == Out::Stored && refused && pf.exists(&x) && !pf.exists(&row) && !by.stored_beside(pf) {
                return Ok(());
            }
            Err(state(pf, &x, &row, &r))
        } else {
            let r = child_first(cf, pf, &x, &row, by);
            check_child_first(pf, &x, &row, &r)
        }
    }
}

fn depth_matrix(parents: [usize; 2]) {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for (i, kind) in [Kind::Json, Kind::SetAt, Kind::AtomicSetAt].into_iter().enumerate() {
            for (j, depth) in depths(parents).into_iter().enumerate() {
                let fx = fx_over(&node, cfg_for(kind, GUARDED), &tag, 100 * i + j, &depth.rels());
                let by = if depth.parent_leads { By::of(kind) } else { By::Verb(kind) };
                if let Err(e) = depth.run(&fx, &fx, by) {
                    failures.push(format!("[{}/{kind:?}/{depth:?}] {e}", node.name));
                }
            }
        }
    }
    report(failures);
}

#[test]
fn a_private_parent_of_up_to_four_segments_and_a_child_take_turns() {
    depth_matrix([3, 4]);
}

/// Holding only the parents of up to four segments is not enough here: the private parent is deeper.
#[test]
fn a_private_parent_deeper_than_four_segments_and_a_child_take_turns() {
    depth_matrix([5, 6]);
}

/// A marked creation deeper than four segments holds its prefix exclusively while it stores, on a
/// second pass, whether its parents are stored or not.
#[test]
fn a_deep_private_creation_holds_its_prefix_exclusively() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for (i, depth) in depths([5, 6]).into_iter().filter(|d| d.below == 1 && !d.parent_leads).enumerate() {
            let fx = fx_over(&node, GUARDED, &tag, i, &depth.rels());
            let x = fx.p(&depth.rels()[0]);
            if depth.stored {
                let mut p = String::new();
                for segment in x.rsplit_once('/').expect("a parent").0.split('/') {
                    p = if p.is_empty() { segment.to_string() } else { format!("{p}/{segment}") };
                    fx.must_put(&p, r#"{"k":"v"}"#);
                }
            }
            let prefix = contested(&x);
            fx.tap.clear();
            let park = fx.fault.park_next_put_attrs(&x);
            let target = x.clone();
            let w = spawn("write", &fx, move |fx| alice_takes(fx, &target));
            assert!(park.wait_reached(STEP), "the creation never reached the store");
            let exclusive = fx.tap.holds(&prefix) && fx.tap.exclusive_asked(&prefix);
            let passes = fx.tap.asked().len();
            park.release();
            let out = w.join().expect("writer");
            if out != Out::Stored || !exclusive || passes != 2 {
                failures.push(format!(
                    "[{}/{depth:?}] {out:?}; prefix held exclusively: {exclusive}; passes: {passes}",
                    node.name
                ));
            }
        }
    }
    report(failures);
}

/// Guard: an unmarked creation deeper than four segments with every parent stored asks once.
#[test]
fn control_a_deep_unmarked_creation_with_every_parent_stored_takes_its_own_key_once() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for (i, depth) in depths([5, 6]).into_iter().filter(|d| d.stored && d.below == 1 && !d.parent_leads).enumerate()
        {
            for by in [By::Verb(Kind::Json), By::Own { marked: false }] {
                let fx = fx_over(&node, GUARDED, &tag, 10 * i, &depth.rels());
                let x = fx.p(&depth.rels()[0]);
                let mut p = String::new();
                for segment in x.rsplit_once('/').expect("a parent").0.split('/') {
                    p = if p.is_empty() { segment.to_string() } else { format!("{p}/{segment}") };
                    if !fx.exists(&p) {
                        fx.must_put(&p, r#"{"k":"v"}"#);
                    }
                }
                let row = format!("{x}{}", if matches!(by, By::Own { .. }) { "own" } else { "plain" });
                fx.tap.clear();
                let out = by.create(&fx, &row);
                let asked = fx.tap.asked();
                if out != Out::Stored || asked != vec![vec![row.clone()]] {
                    failures.push(format!("[{}/{depth:?}/{by:?}] {out:?}; lock requests: {asked:?}", node.name));
                }
            }
        }
    }
    report(failures);
}

// ---- the most keys -------------------------------------------------------------

/// The keys a creation with every parent missing asks for: its own, three short parents and the prefix.
const CREATION_KEYS: usize = 5;
/// The same for the most an atomic invocation writes: 33 objects under 33 prefixes, and `@shared`.
const INVOCATION_KEYS: usize = 33 * CREATION_KEYS + 1;

fn most_distinct_keys(fx: &Fx) -> usize {
    fx.tap.asked().iter().map(|k| k.iter().collect::<HashSet<_>>().len()).max().unwrap_or(0)
}

#[test]
fn a_creation_names_at_most_five_keys_however_deep() {
    assert_eq!(CREATION_KEYS, 5);
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in [Kind::Json, Kind::Binary, Kind::SetAt] {
            let fx = Fx::new(&node, cfg_for(kind, GUARDED), &tag);
            let row = deep_path(&fx, "x");
            fx.tap.clear();
            let out = bob_creates(&fx, kind, &row);
            let most = most_distinct_keys(&fx);
            let depth = fx.tap.max_depth.load(Ordering::SeqCst);
            if out != Out::Stored || most != CREATION_KEYS || depth > 1 {
                failures.push(format!("[{}/{kind:?}] {}; most keys: {most}; nesting {depth}", node.name, out.code()));
            }
        }
    }
    report(failures);
}

#[test]
fn an_atomic_invocation_names_at_most_166_keys() {
    assert_eq!(INVOCATION_KEYS, 166);
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, Cfg { guard: GUARDED.guard, ..ATOMIC }, &tag);
        // The bound object, and 32 foreign ones under prefixes nothing shares.
        let bound = fx.p("a/b/c/o");
        let foreign: Vec<String> = (0..32).map(|i| format!("{}f{i}/a/b/c/o", fx.root)).collect();
        // `s` is the shared property, `k` an instance one, so both records are written.
        let mut ops = vec!["set s v".to_string(), "set k v".to_string()];
        ops.extend(foreign.iter().map(|p| format!("setat {p} k v")));
        fx.tap.clear();
        let principal = principal(&bob(&fx));
        let route = format!("{bound}:wide");
        let out = fx.exec.invoke(&route, Some(VerbKind::Action), &principal, ops.join("\n").into_bytes());
        let out = out.map(|b| String::from_utf8_lossy(&b).to_string());
        let ok = out.as_ref().is_ok_and(|b| b.lines().all(|l| l == "ok"));
        let stored = foreign.iter().filter(|p| fx.exists(p)).count();
        let most = most_distinct_keys(&fx);
        if !ok || stored != foreign.len() || most != INVOCATION_KEYS {
            failures.push(format!("[{}] {out:?}; stored {stored}; most keys: {most}", node.name));
        }
    }
    report(failures);
}

/// The contested parent is the outermost or the innermost missing one of a deep path.
#[test]
fn a_deep_child_being_created_refuses_a_private_parent_at_either_end() {
    let tag = tag();
    let mut failures = Vec::new();
    // The child's five keys and the deep parent's own; the other levels are never locked.
    let deep = format!("x{}", "/s".repeat(DEEP));
    let inner = deep.rsplit_once('/').expect("a parent").0;
    let locked = BTreeSet::from(["x", "x/s", "x/s/s", inner, deep.as_str()]);
    for node in nodes(&tag) {
        for (i, innermost) in [false, true].into_iter().enumerate() {
            let fx = fx_apart(&node, GUARDED, &tag, i, &locked);
            let row = fx.p(&deep);
            let x = fx.p(if innermost { inner } else { "x" });
            let r = child_first(&fx, &fx, &x, &row, By::Verb(Kind::Json));
            if let Err(e) = check_child_first(&fx, &x, &row, &r) {
                failures.push(format!("[{}/innermost {innermost}] {e}", node.name));
            }
        }
    }
    report(failures);
}

// ---- a set that deletes the parent it creates below ------------------------

/// Segments of the contested parent, the root counted: a key of its own, and past the folded prefix.
const SWAP_SEGMENTS: [usize; 2] = [2, 5];

#[derive(Clone, Copy, Debug)]
enum Swapped {
    /// The set is storing when alice's creation starts.
    SetFirst,
    /// Alice writes the parent before the set takes its locks, while it is still bob's.
    AliceEarly,
    /// The parent is deleted and alice creates it before the set takes its locks.
    AliceCreates,
}

const SWAPPED: [Swapped; 3] = [Swapped::SetFirst, Swapped::AliceEarly, Swapped::AliceCreates];

/// Bob owns an unmarked parent; his set replaces it with a child while alice takes it, marked.
fn swap_case(cf: &Arc<Fx>, pf: &Arc<Fx>, segments: usize, order: Swapped) -> Result<(), String> {
    let x = pf.p(&format!("{}x", "s/".repeat(segments - 2)));
    let row = format!("{x}/d");
    let owner = token(&bob(pf));
    assert_eq!(pf.answer(pf.http("PUT", &x, Some(&owner), "application/json", r#"{"k":"v"}"#)), Out::Stored);
    if let Swapped::SetFirst = order {
        // Alice finds the parent stored, so she meets the set on the parent itself at any depth.
        let r = child_first_meeting(cf, pf, &x, &x, &row, By::Swap);
        // Alice's refusal must come from the child, so she waited for the set to land.
        return match r.held {
            true => check_child_first(pf, &x, &row, &r),
            false => Err(state(pf, &x, &row, &r)),
        };
    }
    let freed = matches!(order, Swapped::AliceCreates);
    let alice = Arc::new(std::sync::Mutex::new(None));
    let (other, answer, target) = (pf.clone(), alice.clone(), x.clone());
    cf.tap.between(
        &[&row, &x],
        Box::new(move || {
            std::thread::spawn(move || {
                if freed {
                    let gone = other.answer(other.http("DELETE", &target, Some(&owner), "application/json", ""));
                    assert_eq!(gone, Out::Stored, "delete the parent");
                }
                *answer.lock().unwrap() = Some(alice_takes(&other, &target));
            })
            .join()
            .expect("the between hook");
        }),
    );
    let child = By::Swap.create(cf, &row);
    cf.tap.forget_between();
    let parent = alice.lock().unwrap().take().ok_or("the between hook did not run")?;
    let seen = format!(
        "parent: {parent:?}; child: {child:?}; parent stored: {}; child stored: {}",
        pf.exists(&x),
        pf.exists(&row)
    );
    let legal = if freed {
        // A discarded set that held a delete answers 409; alice's parent stays and nothing is below it.
        let marked = pf.anon(&x) == axum::http::StatusCode::NOT_FOUND;
        parent == Out::Stored && child.code() == "conflict" && pf.exists(&x) && marked && !pf.exists(&row)
    } else {
        matches!(parent.code(), "forbidden" | "not-found") && child == Out::Stored && !pf.exists(&x) && pf.exists(&row)
    };
    legal.then_some(()).ok_or(seen)
}

#[test]
fn a_set_deleting_the_parent_it_creates_below_and_the_private_parent_take_turns() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for segments in SWAP_SEGMENTS {
            for order in SWAPPED {
                let fx = Fx::new(&node, Cfg { guard: GUARDED.guard, ..ATOMIC }, &tag);
                if let Err(e) = swap_case(&fx, &fx, segments, order) {
                    failures.push(format!("[{}/{segments} segments/{order:?}] {e}", node.name));
                }
            }
        }
    }
    report(failures);
}

// ---- no deadlock ---------------------------------------------------------------

/// Guard: creations over crossing paths by several principals, and atomic write sets naming them in
/// opposite orders, all finish, and no thread nests one acquisition in another.
#[test]
fn control_crossing_creations_finish() {
    const ROUNDS: usize = 8;
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for base in [GUARDED, Cfg { guard: GUARDED.guard, ..ATOMIC }] {
            let fx = Fx::new(&node, base, &tag);
            let who = [fx.alice.clone(), fx.bob.clone(), token(&format!("ca{}", fx.root))];
            for round in 0..ROUNDS {
                let at = |rest: &str| fx.p(&format!("r{round}/{rest}"));
                let paths = [at("a/b/c"), at("a/b"), at("a"), at("a/b/c/d"), at("z/y/x")];
                let (tx, rx) = std::sync::mpsc::channel();
                let mut n = 0;
                for (i, path) in paths.iter().enumerate() {
                    for (j, t) in who.iter().enumerate() {
                        n += 1;
                        let (fx, tx, t, path) = (fx.clone(), tx.clone(), t.clone(), path.clone());
                        let (a, b) = (paths[(i + j) % paths.len()].clone(), paths[(i + j + 2) % paths.len()].clone());
                        std::thread::spawn(move || {
                            let out = if base.atomic {
                                let ops = if j % 2 == 0 {
                                    format!("setat {a} k{j} v\nsetat {b} k{j} v")
                                } else {
                                    format!("setat {b} k{j} v\nsetat {a} k{j} v")
                                };
                                invoke_as(&fx, &format!("ca{}", fx.root), &fx.p("drv"), &ops)
                            } else {
                                fx.answer(fx.http("PUT", &path, Some(&t), "application/json", r#"{"k":"v"}"#))
                            };
                            let _ = tx.send(out);
                        });
                    }
                }
                for _ in 0..n {
                    let out = rx
                        .recv_timeout(STEP)
                        .unwrap_or_else(|_| panic!("[{}] a creation did not finish: deadlock?", node.name));
                    let ok = matches!(out.code(), "stored" | "ancestor-claim" | "forbidden" | "not-found" | "conflict");
                    if !ok {
                        failures.push(format!("[{}/atomic {}] {out:?}", node.name, base.atomic));
                    }
                }
            }
            let depth = fx.tap.max_depth.load(Ordering::SeqCst);
            if depth > 1 {
                failures.push(format!("[{}] a thread held {depth} acquisitions at once", node.name));
            }
        }
    }
    failures.truncate(20);
    report(failures);
}

// ---- two keys of one operation on one lock slot --------------------------------
//
// Slot locks are not re-entrant, so each case searches for a root that puts two keys on one slot.
// On PostgreSQL the cases run without a collision: they do not search its 64-bit hash for one.

/// One backend: the node that runs the operation, and the one that runs what follows it.
struct Slots {
    name: &'static str,
    writer: (Arc<dyn Store>, Arc<dyn Coordinator>),
    after: (Arc<dyn Store>, Arc<dyn Coordinator>),
}

/// Every backend of `nodes`, and a server and worker file lock over one directory.
fn with_slot_backends(tag: &str, mut case: impl FnMut(&Slots)) {
    let nodes = nodes(tag);
    for node in &nodes {
        let one = (node.store.clone(), node.coord.clone());
        case(&Slots { name: node.name, writer: one.clone(), after: one });
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("open FsStore"));
    let (server, worker) = (open(), open());
    let server_locks = Arc::new(FileLockCoordinator::open_server(dir.path(), server.clone()).expect("server locks"));
    let worker_locks = Arc::new(FileLockCoordinator::open_worker(dir.path(), worker.clone()).expect("worker locks"));
    case(&Slots { name: "file locks", writer: (worker, worker_locks), after: (server, server_locks) });
}

impl Slots {
    fn forced(&self) -> bool {
        !self.writer.1.spans_nodes()
    }

    /// Fixtures over a root under which `meet` share a slot and every path of `apart` is off it.
    fn fixtures(&self, cfg: Cfg, tag: &str, meet: [&str; 2], apart: &[&str]) -> (Arc<Fx>, Arc<Fx>) {
        let coord = &self.writer.1;
        let n: String = crate::tests::grants_tests::uniq("s").chars().filter(char::is_ascii_alphanumeric).collect();
        let slot = |root: &str, rel: &str| coord.stripe_of(&format!("{root}/{rel}"));
        let root = (0..200_000)
            .map(|i| format!("{tag}{}r{i}", n.to_lowercase()))
            .find(|root| {
                let at = slot(root, meet[0]);
                !self.forced() || (slot(root, meet[1]) == at && apart.iter().all(|p| slot(root, p) != at))
            })
            .expect("a root that puts the two keys on one slot");
        if self.forced() {
            assert_eq!(slot(&root, meet[0]), slot(&root, meet[1]), "fixture: {meet:?} share a slot");
        }
        let chan = Chan::new();
        let on = |node: &(Arc<dyn Store>, Arc<dyn Coordinator>), seed| {
            Fx::on(node.0.clone(), node.1.clone(), cfg, root.clone(), chan.clone(), seed)
        };
        (on(&self.writer, true), on(&self.after, false))
    }
}

/// Run one operation on its own thread, failing rather than hanging when it never returns.
fn returns(what: &str, fx: &Arc<Fx>, op: impl FnOnce(&Fx) -> Out + Send + 'static) -> Out {
    let (tx, rx) = std::sync::mpsc::channel();
    let fx = fx.clone();
    std::thread::spawn(move || tx.send(op(&fx)));
    match rx.recv_timeout(STEP) {
        Ok(out) => out,
        Err(RecvTimeoutError::Timeout) => panic!("{what}: the operation did not return, it waits on its own lock"),
        Err(RecvTimeoutError::Disconnected) => panic!("{what}: the operation panicked"),
    }
}

/// Whether one acquisition named both keys.
fn locked_together(fx: &Fx, keys: [&str; 2]) -> bool {
    fx.tap.asked().iter().any(|a| keys.iter().all(|k| a.contains(&fx.p(k))))
}

/// `kind`'s creation of `path` by the root's owner.
fn owner_creates(fx: &Fx, kind: Kind, path: &str) -> Out {
    let owner = Some(fx.alice.as_str());
    match kind {
        Kind::Json => fx.answer(fx.http("PUT", path, owner, "application/json", r#"{"k":"v"}"#)),
        Kind::Binary => fx.answer(fx.http("PUT", path, owner, "application/octet-stream", "bytes")),
        Kind::SetAt | Kind::AtomicSetAt => invoke_as(fx, &fx.owner(), &fx.p("drv"), &format!("setat {path} k v")),
        Kind::Bound | Kind::AtomicBound => invoke_as(fx, &fx.owner(), path, "set k v"),
    }
}

/// Run `op`, then the same again and a creation of `sibling`, which asks for the same parents.
/// Every one returns and stores, and no thread takes a lock while it holds one.
fn check_returns(
    what: &str,
    (fx, after): (&Arc<Fx>, &Arc<Fx>),
    op: impl Fn(&Fx) -> Out + Clone + Send + 'static,
    stored: &[&str],
    sibling: &str,
) -> Result<(), String> {
    let first = returns(what, fx, op.clone());
    let kept = stored.iter().all(|p| fx.exists(&fx.p(p)));
    let again = returns(&format!("{what}, again"), after, op);
    let path = after.p(sibling);
    let next = returns(&format!("{what}, then a sibling"), after, move |fx| owner_creates(fx, Kind::Json, &path));
    let depth = fx.tap.max_depth.load(Ordering::SeqCst).max(after.tap.max_depth.load(Ordering::SeqCst));
    if first == Out::Stored && kept && again == Out::Stored && next == Out::Stored && depth <= 1 {
        return Ok(());
    }
    Err(format!("{what}: {first:?}, stored {kept}; again {again:?}; sibling {next:?}; locks held at once {depth}"))
}

/// A creation whose lock pass names `meet`, two keys on one slot.
fn one_creation_over_one_slot(meet: [&'static str; 2], apart: &[&str]) {
    const ROW: &str = "m1/m2/d";
    let tag = tag();
    let mut failures = Vec::new();
    with_slot_backends(&tag, |slots| {
        for kind in KINDS {
            let (fx, after) = slots.fixtures(cfg_for(kind, GUARDED), &tag, meet, apart);
            let what = format!("[{}/{kind:?}] {meet:?}", slots.name);
            let row = fx.p(ROW);
            let op = move |fx: &Fx| owner_creates(fx, kind, &row);
            let res = check_returns(&what, (&fx, &after), op, &[ROW], "m1/m2/e");
            failures.extend(res.err());
            if !locked_together(&fx, meet) {
                failures.push(format!("{what}: no acquisition named both: {:?}", fx.tap.asked()));
            }
        }
    });
    report(failures);
}

#[test]
fn two_missing_parents_on_one_slot_do_not_block_their_creation() {
    one_creation_over_one_slot(["m1", "m1/m2"], &["m1/m2/d"]);
}

#[test]
fn a_created_object_and_its_missing_parent_on_one_slot_do_not_block_it() {
    one_creation_over_one_slot(["m1/m2/d", "m1"], &[]);
}

#[test]
fn a_write_set_with_one_object_on_the_slot_of_anothers_parent_does_not_block() {
    let tag = tag();
    let mut failures = Vec::new();
    with_slot_backends(&tag, |slots| {
        for kind in [Kind::AtomicSetAt, Kind::AtomicBound] {
            let meet = ["one", "m"];
            let (fx, after) = slots.fixtures(cfg_for(kind, GUARDED), &tag, meet, &["m/d"]);
            let what = format!("[{}/{kind:?}] write set", slots.name);
            let (one, row) = (fx.p("one"), fx.p("m/d"));
            let op = move |fx: &Fx| match kind {
                Kind::AtomicBound => invoke_as(fx, &fx.owner(), &row, &format!("set k v\nsetat {one} k v")),
                _ => invoke_as(fx, &fx.owner(), &fx.p("drv"), &format!("setat {one} k v\nsetat {row} k v")),
            };
            let res = check_returns(&what, (&fx, &after), op, &["one", "m/d"], "m/e");
            failures.extend(res.err());
            if !locked_together(&fx, meet) {
                failures.push(format!("{what}: no acquisition named both: {:?}", fx.tap.asked()));
            }
        }
    });
    report(failures);
}

/// A verb bound to `host` that writes it and composes the route on its input's first line with the
/// remaining lines.
fn register_nesting(fx: &Fx, child: &str) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(&fx.owner()));
    spec.granted_data = true;
    spec.granted_compose = true;
    spec.limits.wall_clock_ms = 60_000;
    spec.allowed_calls.insert(child.to_string());
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let (child, ops) = input.split_once('\n').expect("a route and its operations");
        let own = match ctx.set("k", "v") {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("ERR:{}:{}", e.code, e.message),
        };
        let answer = match ctx.compose(child, ops.as_bytes().to_vec()) {
            Ok(out) => String::from_utf8_lossy(&out).to_string(),
            Err(e) => format!("ERR:{}:{}", e.code, e.message),
        };
        Ok(format!("{own}\n{answer}").into_bytes())
    });
    fx.exec.register_native_verb(&format!("{}:nest", fx.p("host")), spec, handler);
}

/// The composed verb's key, or its missing parent, on the slot of the composing verb's own object.
#[test]
fn a_composed_creation_on_the_slot_of_the_composing_object_does_not_block() {
    let tag = tag();
    let mut failures = Vec::new();
    with_slot_backends(&tag, |slots| {
        for kind in [Kind::SetAt, Kind::Bound, Kind::AtomicSetAt, Kind::AtomicBound] {
            for other in ["m/d", "m"] {
                let meet = ["host", other];
                let apart: &[&str] = if other == "m" { &["m/d"] } else { &["m"] };
                let (fx, after) = slots.fixtures(cfg_for(kind, GUARDED), &tag, meet, apart);
                let what = format!("[{}/{kind:?}] composed, host and {other}", slots.name);
                let row = fx.p("m/d");
                let (child, ops) = match kind {
                    Kind::SetAt | Kind::AtomicSetAt => (format!("{}:run", fx.p("drv")), format!("setat {row} k v")),
                    _ => (format!("{row}:run"), "set k v".to_string()),
                };
                register_nesting(&fx, &child);
                register_nesting(&after, &child);
                let input = format!("{child}\n{ops}");
                let op = move |fx: &Fx| invoke_at(fx, &fx.owner(), &format!("{}:nest", fx.p("host")), &input);
                let res = check_returns(&what, (&fx, &after), op, &["host", "m/d"], "m/e");
                failures.extend(res.err());
                // Each frame commits on its own, so the two keys meet only if one is held across the other.
                if !meet.iter().all(|k| locked_together(&fx, [k, k])) {
                    failures.push(format!("{what}: a key of {meet:?} was never locked: {:?}", fx.tap.asked()));
                }
            }
        }
    });
    report(failures);
}

// ---- two PostgreSQL nodes ----------------------------------------------------

#[cfg(feature = "postgres")]
mod two_nodes {
    use super::*;
    use crate::pg::test_support as ts;
    use axum::http::StatusCode;

    /// Two nodes on one database, under `case` with a fresh root; `None` without one.
    fn on_two_nodes(case: impl FnMut(&Arc<Fx>, &Arc<Fx>, usize) -> Result<(), String>, cases: usize) {
        on_two_nodes_under(GUARDED, case, cases);
    }

    fn on_two_nodes_under(
        cfg: Cfg,
        mut case: impl FnMut(&Arc<Fx>, &Arc<Fx>, usize) -> Result<(), String>,
        cases: usize,
    ) {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP the two-node case: RESTACT_DATABASE_URL unset");
            return;
        };
        let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
        let one = ts::connect_in(budget.split(ts::POOLS_WEIGHT), &url).expect("node one");
        let two = ts::connect_in(budget, &url).expect("node two");
        let prefix = tag();
        let mut failures = Vec::new();
        for i in 0..cases {
            let (chan, root) = (Chan::new(), format!("{prefix}x{i}"));
            let first = Fx::on(one.store.clone(), one.coordinator.clone(), cfg, root.clone(), chan.clone(), true);
            let second = Fx::on(two.store.clone(), two.coordinator.clone(), cfg, root, chan, false);
            if let Err(e) = case(&first, &second, i) {
                failures.push(format!("[two nodes/{i}] {e}"));
            }
        }
        let (_, left) = ts::remove_tagged(&ts::node_of(&one), &prefix, &[]).expect("remove the test's rows");
        assert_eq!(left, 0, "rows under {prefix:?} outlive the test");
        report(failures);
    }

    #[test]
    fn a_child_on_one_node_and_its_private_parent_on_another_take_turns() {
        let kinds = [Kind::Json, Kind::SetAt, Kind::Bound];
        on_two_nodes(
            |child, parent, i| {
                let (kind, parent_leads) = (kinds[i / 2], i % 2 == 1);
                let (x, row) = lay_out(parent, Shape { outer: false, deep: false });
                let res = if parent_leads {
                    let r = parent_first(child, parent, &x, &row, By::Verb(kind));
                    check_parent_first(parent, &x, &row, By::Verb(kind), &r)
                } else {
                    let r = child_first(child, parent, &x, &row, By::Verb(kind));
                    check_child_first(parent, &x, &row, &r)
                };
                res.map_err(|e| format!("{kind:?}, parent first {parent_leads}: {e}"))
            },
            2 * kinds.len(),
        );
    }

    #[test]
    fn a_private_parent_at_any_depth_on_one_node_and_a_child_on_another_take_turns() {
        let cases: Vec<Depth> = depths([3, 4]).into_iter().chain(depths([5, 6])).collect();
        on_two_nodes(
            |child, parent, i| {
                cases[i].run(child, parent, By::Verb(Kind::Json)).map_err(|e| format!("{:?}: {e}", cases[i]))
            },
            cases.len(),
        );
    }

    #[test]
    fn a_set_on_one_node_deleting_the_parent_it_creates_below_and_a_private_parent_on_another_take_turns() {
        let cases: Vec<(usize, Swapped)> = SWAP_SEGMENTS.into_iter().flat_map(|s| SWAPPED.map(|o| (s, o))).collect();
        on_two_nodes_under(
            Cfg { guard: GUARDED.guard, ..ATOMIC },
            |set, alice, i| {
                let (segments, order) = cases[i];
                swap_case(set, alice, segments, order).map_err(|e| format!("{segments} segments, {order:?}: {e}"))
            },
            cases.len(),
        );
    }

    /// The two passes never need a second lock connection: with one, every write path still finishes, its
    /// missing parents held shared.
    #[test]
    fn a_creation_below_missing_parents_finishes_with_one_lock_connection() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP the one-connection case: RESTACT_DATABASE_URL unset");
            return;
        };
        let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        let _budget = ts::reserve(ts::POOLS_WEIGHT);
        let one = ts::connect_with_env(&url, &[("RESTACT_PG_LOCK_POOL_SIZE", "1")]).expect("a node");
        let prefix = tag();
        let mut failures = Vec::new();
        for (i, kind) in KINDS.into_iter().enumerate() {
            let root = format!("{prefix}p{i}");
            let fx =
                Fx::on(one.store.clone(), one.coordinator.clone(), cfg_for(kind, GUARDED), root, Chan::new(), true);
            let row = fx.p("m1/m2/d");
            fx.tap.clear();
            let out = bob_creates(&fx, kind, &row);
            let shared = fx.tap.shared_asked().pop().unwrap_or_default();
            if out != Out::Stored || !shared.contains(&fx.p("m1/m2")) {
                failures.push(format!("[{kind:?}] {out:?}; asked shared: {shared:?}"));
            }
        }
        let (_, left) = ts::remove_tagged(&ts::node_of(&one), &prefix, &[]).expect("remove the test's rows");
        assert_eq!(left, 0, "rows under {prefix:?} outlive the test");
        report(failures);
    }

    /// Guard: parents are held shared, so siblings below one missing parent do not wait.
    #[test]
    fn control_siblings_below_a_missing_parent_do_not_wait_for_each_other() {
        on_two_nodes(
            |one, two, _| {
                let (first, second) = (one.p("m/one"), one.p("m/two"));
                let park = one.fault.park_next_put_attrs(&first);
                let target = first.clone();
                let a = spawn("first", one, move |fx| bob_creates(fx, Kind::Json, &target));
                assert!(park.wait_reached(STEP), "the first sibling never reached the store");
                let target = second.clone();
                let b = spawn("second", two, move |fx| bob_creates(fx, Kind::Json, &target));
                two.chan.until("the second sibling, while the first is parked", |e| matches!(e, Ev::Done("second")));
                park.release();
                let (a, b) = (a.join().expect("first"), b.join().expect("second"));
                let read = one.http("GET", &second, Some(&token(&bob(one))), "", "").0;
                if (a.code(), b.code(), read) != ("stored", "stored", StatusCode::OK) {
                    return Err(format!("{a:?}, {b:?}, its owner's GET {read}"));
                }
                Ok(())
            },
            1,
        );
    }
}
