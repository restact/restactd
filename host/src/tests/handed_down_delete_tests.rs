//! ADR-0226 D5 to D7: a delete gives no object new readers, and replay stops where the readers change.
//!
//! Deletes are asked over HTTP and through both verb delete functions; who may read is asked, never derived.
//! Situations are planted through the store, so a case does not depend on what the write path accepts.
//! Interleavings are forced as for ADR-0209: one side's store write is parked until the other has asked
//! the coordinator for the folder or has finished.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::Principal;
use crate::coordinator::InProcessCoordinator;
use crate::policy::Policy;
use crate::registrations::{deliver_event, RegState};
use crate::store::{Attrs, MemStore, RegistrationRecord, Store};
use crate::telemetry::facade::TARGET_ANCESTRY;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::anchor_create_race_tests::{
    isolated_pair, nodes, report, spawn, tag, warm, Cfg, Chan, Ev, Fx, Out, ATOMIC, CFG,
};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token};
use crate::tests::replay_floor_tests::{Cur, Fx as ReplayFx, Stream};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec};
use crate::{InvocationError, InvokeError, NativeHandler, VerbKind};

const STEP: Duration = Duration::from_secs(30);
const MARK: &str = "seen-marker";

// ---- policies ({bob} is replaced by the fixture's second user) ------------------------------------

const CLOSED: &str = r#"{"read":["owner"]}"#;
const FLAT_PUBLIC: &str = r#"{"read":["public"]}"#;
const DOWN_OWNER: &str = r#"{"read":["owner"],"inherit":["read"]}"#;
const DOWN_BOB: &str = r#"{"read":["owner","sub:{bob}"],"inherit":["read"]}"#;
const DOWN_CAROL: &str = r#"{"read":["owner","sub:carol"],"inherit":["read"]}"#;
const DOWN_PUBLIC: &str = r#"{"read":["public"],"inherit":["read"]}"#;
const DOWN_PUBLIC_TOO: &str = r#"{"read":["owner","public"],"inherit":["read"]}"#;
const LIST_BOB: &str = r#"{"read":["owner"],"list":["owner","sub:{bob}"],"inherit":["list"]}"#;
const LIST_CAROL: &str = r#"{"read":["owner"],"list":["owner","sub:carol"],"inherit":["list"]}"#;
const LIST_PUBLIC: &str = r#"{"read":["owner"],"list":["public"],"inherit":["list"]}"#;
const FLAT_LIST_PUBLIC: &str = r#"{"read":["owner"],"list":["public"]}"#;
const BOTH_CAROL: &str = r#"{"read":["owner","sub:carol"],"list":["sub:carol"],"inherit":["read","list"]}"#;
const BOTH_READ_PUBLIC: &str = r#"{"read":["public"],"list":["owner"],"inherit":["read","list"]}"#;
const INHERITED: &str = r#"{"read":["inherited"]}"#;
const INHERITED_BOB: &str = r#"{"read":["inherited","sub:{bob}"]}"#;
const DOWN_BOB_DELETES: &str = r#"{"read":["owner","sub:{bob}"],"delete":["owner","sub:{bob}"],"inherit":["read"]}"#;
const MARKED_OWNER: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

// ---- the delete table -----------------------------------------------------------------------------

/// `top` is stored at the case's root, `far` at `root/a`, `s` at `root/a/n` (the object deleted), `mid` at
/// `root/a/n/m`. The child lies below `mid` where there is one, else below `s`.
#[derive(Clone, Copy)]
struct Row {
    name: &'static str,
    top: Option<&'static str>,
    far: Option<&'static str>,
    s: Option<&'static str>,
    mid: Option<&'static str>,
    /// "alice" is the folders' owner; `None` records no owner.
    owner: Option<&'static str>,
    kid: Option<&'static str>,
    refused: bool,
}

const fn row(
    name: &'static str,
    far: Option<&'static str>,
    s: Option<&'static str>,
    owner: Option<&'static str>,
    refused: bool,
) -> Row {
    Row { name, top: None, far, s, mid: None, owner, kid: None, refused }
}

impl Row {
    fn kid(mut self, p: &'static str) -> Row {
        self.kid = Some(p);
        self
    }
    fn mid(mut self, p: &'static str) -> Row {
        self.mid = Some(p);
        self
    }
    fn top(mut self, p: &'static str) -> Row {
        self.top = Some(p);
        self
    }
}

#[rustfmt::skip]
fn rows() -> Vec<Row> {
    let (c, anon) = (Some("carol"), Some("anonymous"));
    let (down_bob, closed) = (Some(DOWN_BOB), Some(CLOSED));
    vec![
        // Read by everyone once the handing folder is gone.
        row("handed down, anonymous child", None, down_bob, anon, true),
        row("handed down, ownerless child", None, down_bob, None, true),
        row("owner-only list handed down, anonymous child", None, Some(DOWN_OWNER), anon, true),
        row("handed down below a plain public folder, anonymous child",
            Some(FLAT_PUBLIC), Some(DOWN_CAROL), anon, true),
        // Read under the list of a folder farther up.
        row("closed folder below a handing one", down_bob, closed, c, true),
        row("closed folder below a public hand-down", Some(DOWN_PUBLIC), closed, c, true),
        row("closed folder below a handing one, anonymous child", down_bob, closed, anon, true),
        row("closed folder below a handing one, ownerless child", down_bob, closed, None, true),
        row("hand-down to carol below one to bob", down_bob, Some(DOWN_CAROL), c, true),
        row("hand-down to bob below a public one", Some(DOWN_PUBLIC), down_bob, c, true),
        row("the same list above and below", down_bob, down_bob, c, true),
        row("plain public folder below a handing one", down_bob, Some(FLAT_PUBLIC), c, true),
        row("the handing folder is two up", None, closed, c, true).top(DOWN_BOB),
        row("child says inherited, closed below handing", down_bob, closed, c, true).kid(INHERITED),
        row("child says inherited and bob, carol farther up", Some(DOWN_CAROL), down_bob, c, true).kid(INHERITED_BOB),
        // Nothing new is opened.
        row("the deleted object has no policy", down_bob, None, c, false),
        row("no policy anywhere, anonymous child", None, None, anon, false),
        row("closed folder, nothing above, signed-in child", None, closed, c, false),
        row("closed folder, nothing above, anonymous child", None, closed, anon, false),
        row("closed folder below a plain public one, anonymous child", Some(FLAT_PUBLIC), closed, anon, false),
        row("private afterwards to a signed-in owner", None, down_bob, c, false),
        row("private afterwards, plain public folder above", Some(FLAT_PUBLIC), down_bob, c, false),
        row("exempt: public handed down, list above", down_bob, Some(DOWN_PUBLIC), c, false),
        row("exempt: a list that holds public", down_bob, Some(DOWN_PUBLIC_TOO), anon, false),
        row("exempt: public handed down, nothing above", None, Some(DOWN_PUBLIC), anon, false),
        row("child has its own policy", down_bob, down_bob, c, false).kid(CLOSED),
        row("child has its own policy, anonymous", None, down_bob, anon, false).kid(CLOSED),
        row("child has its own public policy", Some(DOWN_PUBLIC), closed, c, false).kid(FLAT_PUBLIC),
        row("child says inherited, nothing handed down above", None, down_bob, anon, false).kid(INHERITED),
        row("a nearer closed folder shields", None, down_bob, anon, false).mid(CLOSED),
        row("a nearer handing folder shields", Some(DOWN_PUBLIC), closed, c, false).mid(DOWN_BOB),
        row("a nearer folder without inherit stops the search", Some(FLAT_PUBLIC), closed, c, false).top(DOWN_BOB),
    ]
}

/// Below a marked anchor the anchor decides before and after. Folder rules on only.
fn anchored_rows() -> Vec<Row> {
    vec![
        row("under an anchor, anonymous child", None, Some(DOWN_BOB), Some("anonymous"), false).top(MARKED_OWNER),
        row("under an anchor, closed below handing", Some(DOWN_BOB), Some(CLOSED), Some("carol"), false)
            .top(MARKED_OWNER),
    ]
}

fn bob(fx: &Fx) -> String {
    format!("bo{}", fx.root)
}

fn plant_at(fx: &Fx, path: &str, owner: Option<&str>, policy: Option<&str>) {
    let mut m = Attrs::new();
    m.insert("k".to_string(), Value::from(MARK));
    if let Some(o) = owner {
        let o = if o == "alice" { fx.owner() } else { o.to_string() };
        m.insert("$owner".to_string(), Value::from(o));
    }
    if let Some(p) = policy {
        m.insert("$policy".to_string(), Value::from(p.replace("{bob}", &bob(fx))));
    }
    fx.st.store.put_attrs(path, &m).expect("plant");
}

struct Tree {
    f: String,
    s: String,
    mid: String,
    kid: String,
}

fn tree(base: &str, r: &Row, deep: bool) -> Tree {
    let f = format!("{base}/a");
    let s = format!("{f}/n");
    let mid = format!("{s}/m");
    let under = if r.mid.is_some() { &mid } else { &s };
    let kid = if deep { format!("{under}/p/q/kid") } else { format!("{under}/kid") };
    Tree { f, s, mid, kid }
}

fn plant_tree(fx: &Fx, base: &str, r: &Row, deep: bool) -> Tree {
    let t = tree(base, r, deep);
    for (path, policy) in [(base, r.top), (t.f.as_str(), r.far), (t.mid.as_str(), r.mid)] {
        if policy.is_some() {
            plant_at(fx, path, Some("alice"), policy);
        }
    }
    plant_at(fx, &t.s, Some("alice"), r.s);
    plant_at(fx, &t.kid, r.owner, r.kid);
    t
}

/// Whether carol, bob, a visitor and the folders' owner read `path`, asked over HTTP.
pub(crate) fn readers(fx: &Fx, path: &str) -> [bool; 4] {
    let carol = token("carol");
    [Some(carol.as_str()), Some(fx.bob.as_str()), None, Some(fx.alice.as_str())].map(|who| {
        let (s, b) = fx.http("GET", path, who, "", "");
        s == StatusCode::OK && b.contains(MARK)
    })
}

fn stored(fx: &Fx, path: &str) -> Attrs {
    fx.st.store.get_attrs(path).expect("read")
}

fn check_refusal(fx: &Fx, status: StatusCode, body: &str, name: &str) -> Result<(), String> {
    let ok = status == StatusCode::CONFLICT
        && body.contains("governing-anchor")
        && body.contains("not retryable")
        && !body.contains("/kid");
    ok.then_some(())
        .ok_or_else(|| format!("{name} under {}: wanted 409 governing-anchor, got {status} {body}", fx.root))
}

fn run_row(fx: &Fx, base: &str, r: &Row, deep: bool) -> Result<(), String> {
    let t = plant_tree(fx, base, r, deep);
    let all = [base, t.f.as_str(), t.s.as_str(), t.mid.as_str(), t.kid.as_str()];
    let attrs: Vec<Attrs> = all.iter().map(|p| stored(fx, p)).collect();
    let before = readers(fx, &t.kid);
    let (status, body) = fx.http("DELETE", &t.s, Some(&fx.alice), "", "");
    let after = readers(fx, &t.kid);
    if r.refused {
        check_refusal(fx, status, &body, r.name).map_err(|e| format!("{e}; readers {before:?} -> {after:?}"))?;
        let now: Vec<Attrs> = all.iter().map(|p| stored(fx, p)).collect();
        if now != attrs || before != after {
            return Err(format!("a refused delete changed something: readers {before:?} -> {after:?}"));
        }
    } else {
        if status != StatusCode::NO_CONTENT {
            return Err(format!("wanted 204, got {status} {body}"));
        }
        if !stored(fx, &t.s).is_empty() || stored(fx, &t.kid) != attrs[4] {
            return Err("the object is not exactly gone, or the child changed".to_string());
        }
        if before.iter().zip(after).any(|(b, a)| !b && a) {
            return Err(format!("new readers [carol, bob, visitor, owner]: {before:?} -> {after:?}"));
        }
    }
    Ok(())
}

/// Whether carol, bob, a visitor and the folders' owner find `path` in a listing of `base`.
fn finders(fx: &Fx, base: &str, path: &str) -> [bool; 4] {
    let carol = token("carol");
    [Some(carol.as_str()), Some(fx.bob.as_str()), None, Some(fx.alice.as_str())].map(|who| {
        let mut b = Request::builder().uri(format!("/act?prefix={base}/&pageSize=100"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let (s, body) = answer(fx, b.body(Body::empty()).expect("request"));
        assert_eq!(s, StatusCode::OK, "listing {base}: {body}");
        body.contains(&format!("\"{path}\""))
    })
}

/// A public object every caller reads, so a later "no" is a decision and not a broken route.
fn control_reads(fx: &Fx) -> Result<(), String> {
    let p = fx.p("open");
    plant_at(fx, &p, Some("alice"), Some(FLAT_PUBLIC));
    match readers(fx, &p) {
        [true, true, true, true] => Ok(()),
        other => Err(format!("control: a public object is read by {other:?}")),
    }
}

#[test]
fn a_delete_is_refused_exactly_when_it_would_give_an_object_new_readers() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            control_reads(&fx).expect("control");
            let mut cases = rows();
            if inherit {
                cases.extend(anchored_rows());
            }
            for (i, r) in cases.iter().enumerate() {
                for deep in [false, true] {
                    let base = fx.p(&format!("r{i}d{}", u8::from(deep)));
                    if let Err(e) = run_row(&fx, &base, r, deep) {
                        failures.push(format!("[{}/rules {inherit}/deep {deep}] {}: {e}", node.name, r.name));
                    }
                }
            }
        }
    }
    report(failures);
}

#[rustfmt::skip]
fn list_rows() -> Vec<Row> {
    let (c, anon) = (Some("carol"), Some("anonymous"));
    let (list_bob, closed) = (Some(LIST_BOB), Some(CLOSED));
    vec![
        // Found under the list of a folder farther up.
        row("closed folder below one that hands its list down", list_bob, closed, c, true),
        row("a narrow list below a wide one", Some(LIST_PUBLIC), list_bob, c, true),
        row("a list to carol below one to bob", list_bob, Some(LIST_CAROL), c, true),
        row("readers and finders to carol below a list to bob", list_bob, Some(BOTH_CAROL), c, true),
        row("public readers, a narrow list, below a wider list", Some(LIST_PUBLIC), Some(BOTH_READ_PUBLIC), c, true),
        row("readers handed down below a list to bob", list_bob, Some(DOWN_CAROL), c, true),
        row("a public list below readers handed down", Some(DOWN_BOB), Some(LIST_PUBLIC), c, true),
        row("the folder that hands its list down is two up", None, closed, c, true).top(LIST_BOB),
        // Found by everyone once the folder is gone.
        row("a list handed down, anonymous child", None, list_bob, anon, true),
        row("a list handed down, ownerless child", None, list_bob, None, true),
        // Nobody new.
        row("a list handed down, nothing above, signed-in child", None, list_bob, c, false),
        row("a public list below another list", list_bob, Some(LIST_PUBLIC), c, false),
        row("a public list handed down, anonymous child", None, Some(LIST_PUBLIC), anon, false),
        row("closed folder below one that keeps its list", Some(FLAT_LIST_PUBLIC), closed, c, false),
        row("child has its own policy, a list above", list_bob, closed, c, false).kid(CLOSED),
        row("a nearer closed folder shields from a list", list_bob, closed, c, false).mid(CLOSED),
    ]
}

/// The refusal of a folder's delete counts who could newly find an object, as it counts new readers.
#[test]
fn a_delete_is_refused_exactly_when_it_would_give_an_object_new_finders() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            for (i, r) in list_rows().iter().enumerate() {
                let base = fx.p(&format!("l{i}"));
                let at = format!("[{}/rules {inherit}] {}", node.name, r.name);
                let kid = tree(&base, r, false).kid;
                plant_tree(&fx, &base, r, false);
                let before = finders(&fx, &base, &kid);
                if let Err(e) = run_row(&fx, &base, r, false) {
                    failures.push(format!("{at}: {e}"));
                }
                let after = finders(&fx, &base, &kid);
                if before.iter().zip(after).any(|(b, a)| !b && a) {
                    failures.push(format!("{at}: new finders [carol, bob, visitor, owner]: {before:?} -> {after:?}"));
                }
            }
        }
    }
    report(failures);
}

/// Nothing below, or only a sibling whose name starts like the folder's: the delete goes through.
#[test]
fn control_a_folder_with_nothing_below_is_deleted() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            for (name, far, s) in [("a", Some(DOWN_BOB), Some(CLOSED)), ("b", None, Some(DOWN_BOB))] {
                let base = fx.p(name);
                let (f, x) = (format!("{base}/a"), format!("{base}/a/n"));
                plant_at(&fx, &f, Some("alice"), far);
                plant_at(&fx, &x, Some("alice"), s);
                plant_at(&fx, &format!("{x}-beside"), Some("anonymous"), None);
                let out = fx.delete(&x);
                if out != Out::Stored {
                    failures.push(format!("[{}/rules {inherit}/{name}] {out:?}", node.name));
                }
            }
        }
    }
    report(failures);
}

fn raw(fx: &Fx, path: &str, who: &str, if_match: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method("DELETE")
        .uri(format!("/act/{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {who}"));
    if let Some(m) = if_match {
        b = b.header(header::IF_MATCH, m);
    }
    answer(fx, b.body(Body::empty()).expect("request"))
}

fn answer(fx: &Fx, req: Request<Body>) -> (StatusCode, String) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// `root/<name>` with policy `s`, with or without an anonymous object below it.
fn folder(fx: &Fx, name: &str, s: &str, child: bool) -> String {
    let x = fx.p(name);
    plant_at(fx, &x, Some("alice"), Some(s));
    if child {
        plant_at(fx, &format!("{x}/kid"), Some("anonymous"), None);
    }
    x
}

/// Somebody without `delete` gets the same answer as with nothing below; the `delete` list is all the authority
/// asked; a failed precondition comes before the refusal.
#[test]
fn who_may_delete_is_asked_before_what_lies_below() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            let at = format!("[{}/rules {inherit}]", node.name);
            let carol = token("carol");
            // bob reads it and may not delete it; carol may not read it.
            for (who, token, want) in
                [("bob", &fx.bob, StatusCode::FORBIDDEN), ("carol", &carol, StatusCode::NOT_FOUND)]
            {
                let full = folder(&fx, &format!("{who}-full"), DOWN_BOB, true);
                let bare = folder(&fx, &format!("{who}-bare"), DOWN_BOB, false);
                let (a, b) = (raw(&fx, &full, token, None), raw(&fx, &bare, token, None));
                if a.0 != want || b.0 != want || a.1.replace(&full, "<P>") != b.1.replace(&bare, "<P>") {
                    failures.push(format!("{at} {who}: with a child {a:?}, without {b:?}"));
                }
            }
            let full = folder(&fx, "listed-full", DOWN_BOB_DELETES, true);
            let (s, b) = raw(&fx, &full, &fx.bob, None);
            if let Err(e) = check_refusal(&fx, s, &b, "bob, on the delete list") {
                failures.push(format!("{at} {e}"));
            }
            let bare = folder(&fx, "listed-bare", DOWN_BOB_DELETES, false);
            let (s, b) = raw(&fx, &bare, &fx.bob, None);
            if s != StatusCode::NO_CONTENT {
                failures.push(format!("{at} control: bob on the delete list, nothing below: {s} {b}"));
            }
            let ordered = folder(&fx, "ordered", DOWN_BOB, true);
            let (s, b) = raw(&fx, &ordered, &fx.alice, Some("\"stale\""));
            if s != StatusCode::PRECONDITION_FAILED {
                failures.push(format!("{at} a stale If-Match comes first: {s} {b}"));
            }
            let (s, b) = raw(&fx, &ordered, &fx.alice, Some("*"));
            if let Err(e) = check_refusal(&fx, s, &b, "If-Match *") {
                failures.push(format!("{at} {e}"));
            }
        }
    }
    report(failures);
}

/// The refusal reads as the marked anchor's does: same status and body but for the path.
#[test]
fn the_refusal_is_worded_as_the_anchor_rules_is() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, CFG, &tag);
        let anchor = folder(&fx, "anchor", MARKED_OWNER, true);
        let handing = folder(&fx, "handing", DOWN_BOB, true);
        let (a, h) = (raw(&fx, &anchor, &fx.alice, None), raw(&fx, &handing, &fx.alice, None));
        assert_eq!(a.0, StatusCode::CONFLICT, "control: {}", a.1);
        if a.0 != h.0 || a.1.replace(&anchor, "<P>") != h.1.replace(&handing, "<P>") {
            failures.push(format!("[{}] anchor: {a:?}\nhanding: {h:?}", node.name));
        }
    }
    report(failures);
}

#[test]
fn the_check_fails_closed_on_a_store_fault() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, Cfg { inherit: false, ..CFG }, &tag);
        let x = fx.p("faulted");
        plant_at(&fx, &x, Some("alice"), Some(DOWN_BOB));
        // Its own policy, so a walk that silently read nothing would admit the delete.
        plant_at(&fx, &format!("{x}/kid"), Some("anonymous"), Some(CLOSED));
        let before = fx.fault.injected();
        fx.fault.fail_query();
        let (s, b) = raw(&fx, &x, &fx.alice, None);
        fx.fault.heal();
        if fx.fault.injected() == before || s != StatusCode::SERVICE_UNAVAILABLE || !fx.exists(&x) {
            failures.push(format!("[{}] the walk below was to fail: {s} {b}, stored: {}", node.name, fx.exists(&x)));
            continue;
        }
        let (s, b) = raw(&fx, &x, &fx.alice, None);
        if s != StatusCode::NO_CONTENT {
            failures.push(format!("[{}] control, healed: {s} {b}", node.name));
        }
    }
    report(failures);
}

/// The bound is the anchor rule's ten thousand objects. Mem only: the store does not decide it.
#[test]
fn past_the_bound_the_delete_is_refused() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let coord = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let fx = Fx::on(store, coord, CFG, tag(), Chan::new(), true);
    let x = fx.p("bound");
    plant_at(&fx, &x, Some("alice"), Some(DOWN_BOB));
    for i in 0..=10_000 {
        plant_at(&fx, &format!("{x}/o{i:05}"), Some("alice"), Some(CLOSED));
    }
    let (s, b) = raw(&fx, &x, &fx.alice, None);
    check_refusal(&fx, s, &b, "past the bound").unwrap();
    assert!(fx.exists(&x), "the folder stands");
}

// ---- the verb door ----------------------------------------------------------------------------------

/// Register a native action with the data capability at `root/<pattern>`.
fn register(fx: &Fx, pattern: &str, handler: NativeHandler) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(&fx.owner()));
    spec.granted_data = true;
    spec.limits.wall_clock_ms = 60_000;
    fx.exec.register_native_verb(&format!("{}/{pattern}", fx.root), spec, handler);
}

/// A verb on a folder that calls the bound `delete`; the fixture's script has `delete-at`.
fn register_gone(fx: &Fx) {
    for pattern in ["{a}/{b}:gone", "{a}/{b}/{c}:gone"] {
        let gone: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            Ok(match ctx.delete() {
                Ok(()) => b"ok".to_vec(),
                Err(e) => format!("ERR:{}:{}", e.code, e.message).into_bytes(),
            })
        });
        register(fx, pattern, gone);
    }
}

/// The fixture's script for `setat` and `delat`, except that a refused line ends the invocation.
fn register_strict(fx: &Fx) {
    let strict: NativeHandler = Arc::new(|ctx: &mut NativeCtx| -> Result<Vec<u8>, InvocationError> {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        for line in input.lines() {
            let w: Vec<&str> = line.split(' ').collect();
            match w[0] {
                "delat" => ctx.delete_at(w[1])?,
                _ => ctx.set_at(w[1], w[2], w[3])?,
            }
        }
        Ok(Vec::new())
    });
    register(fx, "{a}:strict", strict);
}

fn subject(sub: Option<String>) -> Principal {
    match sub {
        Some(s) => Principal { subject: Some(s), ..Principal::anonymous() },
        None => Principal::anonymous(),
    }
}

/// Run the native verb at `route`; the first refused line, or the invocation's own error, is the answer.
fn invoke(fx: &Fx, route: &str, who: &Principal, ops: &str) -> Out {
    let refused = |code: &str, detail: &str| Out::Refused { code: code.into(), detail: detail.into() };
    match fx.exec.invoke(route, Some(VerbKind::Action), who, ops.as_bytes().to_vec()) {
        Ok(out) => {
            String::from_utf8_lossy(&out).lines().find_map(|l| l.strip_prefix("ERR:")).map_or(Out::Stored, |e| {
                let (code, detail) = e.split_once(':').unwrap_or((e, ""));
                refused(code, detail)
            })
        }
        Err(InvokeError::Refused { code, detail }) => refused(&code, &detail),
        Err(InvokeError::Guest { code, message }) => refused(&code, &message),
        Err(e) => refused(&format!("{e:?}"), ""),
    }
}

fn run_as_owner(fx: &Fx, ops: &str) -> Out {
    invoke(fx, &format!("{}:run", fx.p("drv")), &subject(Some(fx.owner())), ops)
}

fn run_strict(fx: &Fx, ops: &str) -> Out {
    invoke(fx, &format!("{}:strict", fx.p("drv")), &subject(Some(fx.owner())), ops)
}

#[test]
fn a_verbs_delete_and_delete_at_meet_the_same_rule() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for cfg in [CFG, ATOMIC, Cfg { inherit: false, ..CFG }, Cfg { inherit: false, ..ATOMIC }] {
            let fx = Fx::new(&node, cfg, &tag);
            register_gone(&fx);
            // The owner, and somebody who is only on the folder's `delete` list.
            let callers = [("o", fx.owner(), DOWN_BOB), ("l", bob(&fx), DOWN_BOB_DELETES)];
            for (key, who, policy) in callers {
                let who = subject(Some(who));
                for bound in [false, true] {
                    let at = format!("[{}/atomic {}/rules {}/{key}/bound {bound}]", node.name, cfg.atomic, cfg.inherit);
                    for (case, child) in [("refused", true), ("allowed", false)] {
                        let x = fx.p(&format!("v{key}{}/{case}", u8::from(bound)));
                        plant_at(&fx, &x, Some("alice"), Some(policy));
                        if child {
                            plant_at(&fx, &format!("{x}/kid"), Some("anonymous"), None);
                        }
                        let out = if bound {
                            invoke(&fx, &format!("{x}:gone"), &who, "")
                        } else {
                            invoke(&fx, &format!("{}:run", fx.p("drv")), &who, &format!("delat {x}"))
                        };
                        let want = if child { "governing-anchor" } else { "stored" };
                        if out.code() != want || fx.exists(&x) != child {
                            failures.push(format!("{at} {case}: {out:?}, stored: {}", fx.exists(&x)));
                        }
                    }
                }
            }
        }
    }
    report(failures);
}

/// One atomic invocation: what it deletes too no longer counts, and what it creates does.
#[test]
fn an_atomic_set_is_judged_by_what_it_leaves_behind() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..ATOMIC }, &tag);
            register_strict(&fx);
            let at = format!("[{}/rules {inherit}]", node.name);
            // The child is the folder owner's own, so he may delete both.
            let x = fx.p("both");
            plant_at(&fx, &x, Some("alice"), Some(DOWN_OWNER));
            plant_at(&fx, &format!("{x}/kid"), Some("alice"), None);
            let out = run_as_owner(&fx, &format!("delat {x}/kid\ndelat {x}"));
            if out != Out::Stored || fx.exists(&x) {
                failures.push(format!("{at} child and folder together: {out:?}"));
            }
            // Below a closed folder under a handing one, so the new child would be read by bob.
            let (f, s) = (fx.p("a"), fx.p("a/n"));
            plant_at(&fx, &f, Some("alice"), Some(DOWN_BOB));
            plant_at(&fx, &s, Some("alice"), Some(CLOSED));
            let ops = format!("setat {s}/kid k v\ndelat {s}");
            let out = run_strict(&fx, &ops);
            if out.code() != "governing-anchor" || !fx.exists(&s) || fx.exists(&format!("{s}/kid")) {
                failures.push(format!("{at} create and delete the folder: {out:?}, folder: {}", fx.exists(&s)));
            }
            // A script that carries on: the delete is refused at the call, while the creation is only buffered,
            // and the rest of the frame commits.
            let out = run_as_owner(&fx, &ops);
            if out.code() != "governing-anchor" || !fx.exists(&s) || !fx.exists(&format!("{s}/kid")) {
                failures.push(format!("{at} delete over a buffered creation: {out:?}, folder: {}", fx.exists(&s)));
            }
            // Two folders that only together open the child, deleted in one set in either order: judged by what
            // both leave behind.
            for (i, child) in [(0, true), (1, false)] {
                for inner_first in [true, false] {
                    let g = fx.p(&format!("two{i}{}", u8::from(inner_first)));
                    let (f, n) = (format!("{g}/f"), format!("{g}/f/n"));
                    for (path, policy) in [(&g, DOWN_BOB), (&f, CLOSED), (&n, CLOSED)] {
                        plant_at(&fx, path, Some("alice"), Some(policy));
                    }
                    if child {
                        plant_at(&fx, &format!("{n}/kid"), Some("carol"), None);
                    }
                    let (one, two) = if inner_first { (&n, &f) } else { (&f, &n) };
                    let out = run_strict(&fx, &format!("delat {one}\ndelat {two}"));
                    let want = if child { "governing-anchor" } else { "stored" };
                    if out.code() != want || fx.exists(&f) != child || fx.exists(&n) != child {
                        failures.push(format!("{at} both folders, child {child}, inner first {inner_first}: {out:?}"));
                    }
                }
            }
        }
    }
    report(failures);
}

// ---- a creation against the delete ------------------------------------------------------------------

/// The writes that leave a new object for the folder's delete to count.
#[derive(Clone, Copy, Debug)]
enum Write {
    Json,
    Binary,
    SetAt,
    /// An object that drops its own `$policy`.
    Clear,
    /// An object created with a list that takes the readers from above.
    Inherited,
    /// An object whose own list starts to take them.
    Joins,
    /// A visitor's verb creates below a folder with nothing farther up.
    Visitor,
    /// The folder farther up hands down its `list` alone.
    Listed,
}

const WRITES: [Write; 8] = [
    Write::Json,
    Write::Binary,
    Write::SetAt,
    Write::Clear,
    Write::Inherited,
    Write::Joins,
    Write::Visitor,
    Write::Listed,
];

/// Plants the folders of a race; returns the folder to delete and the object the write leaves.
fn setup_race(fx: &Fx, w: Write) -> (String, String) {
    let (f, s) = (fx.p("a"), fx.p("a/n"));
    let kid = format!("{s}/kid");
    if matches!(w, Write::Visitor) {
        plant_at(fx, &s, Some("alice"), Some(DOWN_BOB));
    } else {
        let above = if matches!(w, Write::Listed) { LIST_BOB } else { DOWN_BOB };
        plant_at(fx, &f, Some("alice"), Some(above));
        plant_at(fx, &s, Some("alice"), Some(CLOSED));
    }
    if matches!(w, Write::Clear | Write::Joins) {
        plant_at(fx, &kid, Some("alice"), Some(CLOSED));
    }
    (s, kid)
}

fn write(fx: &Fx, w: Write, kid: &str) -> Out {
    match w {
        Write::Json | Write::Listed => fx.put(kid, r#"{"k":"v"}"#),
        Write::Binary => fx.answer(fx.http("PUT", kid, Some(&fx.alice), "application/octet-stream", "bytes")),
        Write::SetAt => run_as_owner(fx, &format!("setat {kid} k v")),
        Write::Clear => fx.put(kid, r#"{"$policy":null}"#),
        Write::Inherited | Write::Joins => fx.put(kid, &format!(r#"{{"k":"v","$policy":{INHERITED}}}"#)),
        Write::Visitor => invoke(fx, &format!("{}:run", fx.p("drv")), &subject(None), &format!("setat {kid} k v")),
    }
}

/// Whether the caller the rule farther up names reads or finds `kid`.
fn outsider_reads(fx: &Fx, w: Write, kid: &str) -> bool {
    let who = if matches!(w, Write::Visitor) { None } else { Some(fx.bob.as_str()) };
    // Who may list the object and not read it is told so with a 403.
    matches!(fx.http("GET", kid, who, "", "").0, StatusCode::OK | StatusCode::FORBIDDEN)
}

/// The write is parked at its store write; then the folder's delete starts.
fn write_first(writer: &Arc<Fx>, deleter: &Arc<Fx>, w: Write) -> Result<(), String> {
    let (s, kid) = setup_race(writer, w);
    let park = writer.fault.park_next_put_attrs(&kid);
    writer.chan.drain();
    let target = kid.clone();
    let writing = spawn("write", writer, move |fx| write(fx, w, &target));
    assert!(park.wait_reached(STEP), "{w:?}: the write of {kid} never reached the store");
    let held = writer.tap.holds(&s);
    // The writer is parked, so what follows on the channel is the delete's.
    writer.chan.drain();
    let folder = s.clone();
    let deleting = spawn("delete", deleter, move |fx| fx.delete(&folder));
    if held {
        deleter.chan.until("the delete's lock request", |e| match e {
            Ev::Asked(k) => k.contains(&s),
            Ev::Done(who) => *who == "delete",
        });
    } else {
        deleter.chan.until("the delete", |e| matches!(e, Ev::Done("delete")));
    }
    park.release();
    let (wrote, deleted) = (writing.join().expect("writer"), deleting.join().expect("deleter"));
    let opened = outsider_reads(deleter, w, &kid);
    if held && wrote == Out::Stored && deleted.code() == "governing-anchor" && deleter.exists(&s) && !opened {
        return Ok(());
    }
    Err(format!("held: {held}; write: {wrote:?}; delete: {}; opened to another: {opened}", deleted.code()))
}

/// The folder's delete is parked at its removal; then the write starts.
fn delete_first(writer: &Arc<Fx>, deleter: &Arc<Fx>, w: Write) -> Result<(), String> {
    let (s, kid) = setup_race(writer, w);
    let before = writer.st.store.get_attrs(&kid).expect("read");
    let park = deleter.fault.park_next_delete_attrs(&s);
    let folder = s.clone();
    let deleting = spawn("delete", deleter, move |fx| fx.delete(&folder));
    assert!(park.wait_reached(STEP), "{w:?}: the delete of {s} never reached the store");
    writer.chan.drain();
    let target = kid.clone();
    let writing = spawn("write", writer, move |fx| write(fx, w, &target));
    writer.chan.until("the write's request for the folder, or its end", |e| match e {
        Ev::Asked(k) => k.contains(&s),
        Ev::Done(who) => *who == "write",
    });
    park.release();
    let (wrote, deleted) = (writing.join().expect("writer"), deleting.join().expect("deleter"));
    if deleted != Out::Stored {
        return Err(format!("the delete: {deleted:?}"));
    }
    let after = writer.st.store.get_attrs(&kid).expect("read");
    match &wrote {
        Out::Refused { code, detail } if code == "conflict" && !detail.contains(&writer.root) && after == before => {
            Ok(())
        }
        other => Err(format!(
            "wanted a conflict and nothing stored, got {other:?}; opened to another: {}",
            outsider_reads(writer, w, &kid)
        )),
    }
}

fn race_cfgs(w: Write) -> Vec<Cfg> {
    let mut cfgs = vec![CFG, Cfg { inherit: false, ..CFG }];
    if matches!(w, Write::SetAt | Write::Visitor) {
        cfgs.extend([ATOMIC, Cfg { inherit: false, ..ATOMIC }]);
    }
    cfgs
}

type RaceCase = fn(&Arc<Fx>, &Arc<Fx>, Write) -> Result<(), String>;

fn race_matrix(case: RaceCase) {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for w in WRITES {
            for cfg in race_cfgs(w) {
                let fx = Fx::new(&node, cfg, &tag);
                if let Err(e) = case(&fx, &fx, w) {
                    failures.push(format!("[{}/{w:?}/atomic {}/rules {}] {e}", node.name, cfg.atomic, cfg.inherit));
                }
            }
        }
    }
    report(failures);
}

#[test]
fn a_creation_in_progress_refuses_the_folders_delete() {
    race_matrix(write_first);
}

#[test]
fn a_creation_behind_the_folders_delete_stores_nothing() {
    race_matrix(delete_first);
}

#[test]
fn control_an_ordinary_creation_takes_no_extra_lock() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            for (name, far, s) in [
                ("exempt", Some(DOWN_BOB), Some(DOWN_PUBLIC)),
                ("private", None, Some(DOWN_BOB)),
                ("closed", None, Some(CLOSED)),
                ("plain", Some(DOWN_BOB), None),
            ] {
                let base = fx.p(name);
                let x = format!("{base}/a/n");
                plant_at(&fx, &format!("{base}/a"), Some("alice"), far);
                plant_at(&fx, &x, Some("alice"), s);
                let kid = format!("{x}/kid");
                fx.tap.clear();
                let out = fx.put(&kid, r#"{"k":"v"}"#);
                let asked = fx.tap.asked();
                if out != Out::Stored || asked != vec![vec![kid.clone()]] {
                    failures.push(format!("[{}/rules {inherit}/{name}] {out:?}, locks: {asked:?}", node.name));
                }
            }
        }
    }
    report(failures);
}

#[test]
fn control_a_delete_of_an_object_without_a_policy_takes_no_extra_lock() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            let f = fx.p("a");
            let x = format!("{f}/n");
            plant_at(&fx, &f, Some("alice"), Some(DOWN_BOB));
            plant_at(&fx, &x, Some("alice"), None);
            fx.tap.clear();
            let out = fx.delete(&x);
            let asked = fx.tap.asked();
            if out != Out::Stored || asked.len() != 1 || asked[0].contains(&f) {
                failures.push(format!("[{}/rules {inherit}] {out:?}, locks: {asked:?}", node.name));
            }
        }
    }
    report(failures);
}

// ---- two deletes at once ----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Door {
    Http,
    /// A verb's `delete-at`.
    DeleteAt,
    /// A verb's `delete` of its own object.
    Bound,
}

fn delete_by(fx: &Fx, door: Door, path: &str) -> Out {
    match door {
        Door::Http => fx.delete(path),
        Door::DeleteAt => run_as_owner(fx, &format!("delat {path}")),
        Door::Bound => invoke(fx, &format!("{path}:gone"), &subject(Some(fx.owner())), ""),
    }
}

/// One delete is parked at its removal; then the other starts.
fn two_deletes(fx: &Arc<Fx>, door: Door, inner_first: bool) -> Result<(), String> {
    let (g, f, n) = (fx.p("a"), fx.p("a/f"), fx.p("a/f/n"));
    let kid = format!("{n}/kid");
    for (path, policy) in [(&g, DOWN_BOB), (&f, CLOSED), (&n, CLOSED)] {
        plant_at(fx, path, Some("alice"), Some(policy));
    }
    plant_at(fx, &kid, Some("carol"), None);
    let (one, two) = if inner_first { (n, f.clone()) } else { (f.clone(), n) };
    let park = fx.fault.park_next_delete_attrs(&one);
    let path = one.clone();
    let first = spawn("first", fx, move |fx| delete_by(fx, door, &path));
    assert!(park.wait_reached(STEP), "{door:?}: the delete of {one} never reached the store");
    let held = fx.tap.holds(&f);
    fx.chan.drain();
    let path = two.clone();
    let second = spawn("second", fx, move |fx| delete_by(fx, door, &path));
    // An atomic `delete-at` or `delete` of the folder waits at its snapshot lock, before it asks for any other.
    let snapshot = format!("snapshot {f}");
    fx.chan.until_noted(
        "the second delete's request for the folder, or its end",
        held.then_some(snapshot.as_str()),
        |e| match e {
            Ev::Asked(k) => held && k.contains(&f),
            Ev::Done(who) => *who == "second",
        },
    );
    park.release();
    let (first, second) = (first.join().expect("first"), second.join().expect("second"));
    let opened = fx.http("GET", &kid, Some(&fx.bob), "", "").0 == StatusCode::OK;
    if held && first == Out::Stored && second.code() == "governing-anchor" && fx.exists(&two) && !opened {
        return Ok(());
    }
    Err(format!("held: {held}; first: {first:?}; second: {second:?}; opened to bob: {opened}"))
}

/// Deleting `n` alone or `f` alone gives nobody new access; both together put `kid` under the list above them.
/// So the two run one after the other, and the second is refused.
#[test]
fn two_deletes_that_only_together_open_an_object_take_turns() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for door in [Door::Http, Door::DeleteAt, Door::Bound] {
            let mut cfgs = vec![CFG, Cfg { inherit: false, ..CFG }];
            if !matches!(door, Door::Http) {
                cfgs.extend([ATOMIC, Cfg { inherit: false, ..ATOMIC }]);
            }
            for cfg in cfgs {
                for inner_first in [true, false] {
                    let fx = Fx::new(&node, cfg, &tag);
                    register_gone(&fx);
                    if let Err(e) = two_deletes(&fx, door, inner_first) {
                        failures.push(format!(
                            "[{}/{door:?}/atomic {}/rules {}/inner first {inner_first}] {e}",
                            node.name, cfg.atomic, cfg.inherit
                        ));
                    }
                }
            }
        }
    }
    report(failures);
}

// ---- the log ----------------------------------------------------------------------------------------

#[test]
fn a_refused_delete_says_in_the_log_who_asked_and_what_lay_below() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let tag = tag();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, CFG, &tag);
        let x = folder(&fx, "v", DOWN_BOB, true);
        let layer = CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        tracing::callsite::rebuild_interest_cache();
        let out = run_as_owner(&fx, &format!("delat {x}"));
        assert_eq!(out.code(), "governing-anchor", "[{}]", node.name);
        let want =
            format!("governing-anchor: refused delete of '{x}' by {}: first governed object '{x}/kid'", fx.owner());
        let lines: Vec<String> = layer
            .events()
            .into_iter()
            .filter(|e| e.target == TARGET_ANCESTRY && e.level == "WARN")
            .filter_map(|e| e.fields.get("message").cloned())
            .collect();
        assert!(lines.contains(&want), "[{}] {lines:?}", node.name);
    }
}

// ---- process isolation ------------------------------------------------------------------------------

/// A worker cannot read the event counter: the tombstone it writes withholds all until the parent dates it.
#[test]
fn a_workers_folder_delete_leaves_a_tombstone_the_parent_dates() {
    use crate::executors::Executor as _;
    let pair = isolated_pair(CFG);
    let s = pair.parent.p("a");
    plant_at(&pair.parent, &s, Some("alice"), Some(DOWN_BOB));
    let below = format!("{s}/kid");
    let parent_bus = pair.parent.exec.event_bus();
    let published = parent_bus.publish(&below, "onChange", "{}").seq;
    let worker_bus = pair.worker.exec.event_bus();
    worker_bus.start_capture();
    worker_bus.set_parent_epoch(parent_bus.replay_mark().map(|(epoch, _)| epoch));
    assert_eq!(run_as_owner(&pair.worker, &format!("delat {s}")), Out::Stored);
    assert!(worker_bus.take_pending().contains(&s), "the worker reports the tombstone");
    assert_eq!(pair.parent.exec.replay_floor(&below).expect("floor"), u64::MAX, "pending withholds all");
    assert!(pair.parent.exec.replace_pending_replay_floor(&s));
    let floor = pair.parent.exec.replay_floor(&below).expect("floor");
    assert!((published..u64::MAX).contains(&floor), "dated: {floor}, published: {published}");
}

/// Two executors over one data directory: the parent's cached index does not show the worker's object.
#[test]
fn the_parents_delete_sees_an_object_a_worker_created() {
    let mut failures = Vec::new();
    for cfg in [CFG, Cfg { inherit: false, ..CFG }] {
        let pair = isolated_pair(cfg);
        let (s, kid) = setup_race(&pair.parent, Write::SetAt);
        warm(&pair);
        assert_eq!(write(&pair.worker, Write::SetAt, &kid), Out::Stored, "the worker's creation");
        let out = pair.parent.delete(&s);
        if out.code() != "governing-anchor" || !pair.parent.exists(&s) {
            failures.push(format!("[rules {}] {out:?}, folder stored: {}", cfg.inherit, pair.parent.exists(&s)));
        }
    }
    report(failures);
}

#[test]
fn a_workers_creation_and_the_parents_delete_take_turns() {
    let mut failures = Vec::new();
    type Case = fn(&Arc<Fx>, &Arc<Fx>, Write) -> Result<(), String>;
    for (name, case) in [("creation first", write_first as Case), ("delete first", delete_first)] {
        for cfg in [CFG, Cfg { inherit: false, ..CFG }] {
            let pair = isolated_pair(cfg);
            warm(&pair);
            if let Err(e) = case(&pair.worker, &pair.parent, Write::SetAt) {
                failures.push(format!("[{name}/rules {}] {e}", cfg.inherit));
            }
        }
    }
    report(failures);
}

// ---- the replay floor -------------------------------------------------------------------------------

/// A change that makes bob a reader of `x`. Paths: `f` the folder, `g` below it, `x` below `g`.
#[derive(Clone, Copy, Debug)]
enum Change {
    FolderList,
    FolderStartsHandingDown,
    FolderOwner,
    NamedProperty,
    NearerFolderAdded,
    NearerFolderRemoved,
    /// The nearer, closing folder is deleted although `x` lies below: the walk below is blinded.
    NearerFolderDeleted,
    DeletedAndRecreated,
}

const CHANGES: [Change; 8] = [
    Change::FolderList,
    Change::FolderStartsHandingDown,
    Change::FolderOwner,
    Change::NamedProperty,
    Change::NearerFolderAdded,
    Change::NearerFolderRemoved,
    Change::NearerFolderDeleted,
    Change::DeletedAndRecreated,
];

fn down(read: &[&str]) -> String {
    json!({"read": read, "inherit": ["read"]}).to_string()
}

fn put_raw(fx: &ReplayFx, path: &str, owner: &str, policy: Option<String>, reader: Option<&str>) {
    let mut m = Attrs::new();
    m.insert("$owner".to_string(), Value::from(owner));
    m.insert("k".to_string(), Value::from("v"));
    if let Some(p) = policy {
        m.insert("$policy".to_string(), Value::from(p));
    }
    if let Some(r) = reader {
        m.insert("reader".to_string(), Value::from(r));
    }
    fx.st.store.put_attrs(path, &m).expect("plant");
}

fn plant_floor(fx: &ReplayFx, c: Change, f: &str, g: &str) {
    let owner_only = down(&["owner"]);
    let to_bob = down(&["owner", "sub:bob"]);
    let (fp, gp): (String, Option<String>) = match c {
        Change::FolderList | Change::FolderOwner | Change::NearerFolderAdded => (owner_only, None),
        Change::FolderStartsHandingDown => (json!({"read": ["owner", "sub:bob"]}).to_string(), None),
        Change::NamedProperty => (down(&["owner", "prop:reader"]), None),
        Change::NearerFolderRemoved | Change::NearerFolderDeleted | Change::DeletedAndRecreated => {
            (to_bob, Some(CLOSED.to_string()))
        }
    };
    let reader = matches!(c, Change::NamedProperty).then_some("carol");
    put_raw(fx, f, "alice", Some(fp), reader);
    put_raw(fx, g, "alice", gp, None);
}

async fn change(fx: &ReplayFx, raced: &FaultStore, c: Change, f: &str, g: &str) {
    let to_bob = format!(r#"{{"$policy":{}}}"#, down(&["owner", "sub:bob"]));
    match c {
        Change::FolderList | Change::FolderStartsHandingDown => fx.must_put(&fx.alice, f, &to_bob).await,
        Change::FolderOwner => {
            let body = json!({"from": "alice", "to": "bob", "path": f, "subtree": false, "dryRun": false});
            let r =
                fx.call("POST", "/admin/reown", &fx.op, Some("application/json"), body.to_string().as_bytes()).await;
            assert_eq!(r.status, StatusCode::OK, "reown {f}: {}", r.text());
            assert!(r.text().contains("\"objects\":1"), "the reown moved {f}: {}", r.text());
        }
        Change::NamedProperty => fx.must_put(&fx.alice, f, r#"{"reader":"bob"}"#).await,
        Change::NearerFolderAdded => fx.must_put(&fx.alice, g, &to_bob).await,
        Change::NearerFolderRemoved => fx.must_put(&fx.alice, g, r#"{"$policy":null}"#).await,
        Change::NearerFolderDeleted | Change::DeletedAndRecreated => {
            raced.empty_queries(true);
            let r = fx.call("DELETE", &format!("/act/{g}"), &fx.alice, None, b"").await;
            raced.empty_queries(false);
            assert!(r.status.is_success(), "setup DELETE {g}: {} {}", r.status, r.text());
            if matches!(c, Change::DeletedAndRecreated) {
                fx.must_put(&fx.alice, g, r#"{"k":"again"}"#).await;
            }
        }
    }
}

/// What a cursor resume must show: the later event, one gap without a count ahead of it, nothing earlier.
fn withheld(s: &Stream, secrets: &[&str]) -> Result<(), String> {
    let gaps = s.gaps();
    let ok = s.status == StatusCode::OK
        && s.has("E-after")
        && secrets.iter().all(|m| !s.has(m))
        && gaps.len() == 1
        && s.frames.first().is_some_and(|f| f.event == "gap")
        && !gaps[0].data.contains("missed");
    ok.then_some(()).ok_or_else(|| format!("{} {}", s.status, s.text))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_reader_gets_no_event_from_before_he_could_read() {
    let mut failures = Vec::new();
    for b in backends() {
        for inherit in [false, true] {
            for c in CHANGES {
                for (deep, own) in [(false, None), (true, None), (false, Some(INHERITED)), (true, Some(INHERITED))] {
                    let raced = FaultStore::new(b.store.clone());
                    let fx = ReplayFx::on(raced.clone(), inherit);
                    let at = format!("[{}/rules {inherit}/{c:?}/deep {deep}/own {own:?}]", b.name);
                    let f = fx.p("f");
                    let g = format!("{f}/g");
                    let x = if deep { format!("{g}/p/q/x") } else { format!("{g}/x") };
                    plant_floor(&fx, c, &f, &g);
                    put_raw(&fx, &x, "carol", own.map(str::to_string), None);
                    let e0 = fx.publish(&x, "E-zero");
                    fx.publish(&x, "E-secret");
                    let early = fx.sse(&fx.bob, &x, Cur::Fresh, "").await;
                    assert_ne!(early.status, StatusCode::OK, "{at} control: bob reads before the change");
                    change(&fx, &raced, c, &f, &g).await;
                    fx.publish(&x, "E-after");
                    for (how, cur) in [("header", Cur::Header(e0)), ("after", Cur::After(e0))] {
                        let s = fx.sse(&fx.bob, &x, cur, "E-after").await;
                        if let Err(e) = withheld(&s, &["E-zero", "E-secret"]) {
                            failures.push(format!("{at} {how}: {e}"));
                        }
                    }
                    let s = fx.sse(&fx.bob, &x, Cur::Fresh, "E-after").await;
                    if !s.has("E-after") || s.has("E-secret") || !s.gaps().is_empty() {
                        failures.push(format!("{at} fresh: {} {}", s.status, s.text));
                    }
                }
            }
        }
    }
    report(failures);
}

/// An object that takes readers from a marked anchor through `inherited` is held to the anchor's changes, also past
/// an anchor whose own list says `inherited`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_reader_through_an_anchor_gets_no_earlier_event() {
    let mut failures = Vec::new();
    for b in backends() {
        for nested in [false, true] {
            let fx = ReplayFx::on(b.store.clone(), true);
            let at = format!("[{}/nested {nested}]", b.name);
            let f = fx.p("f");
            let (g, x) = (format!("{f}/g"), format!("{f}/g/x"));
            let marked = |read: &[&str]| json!({"read": read, "inherit": true}).to_string();
            put_raw(&fx, &f, "alice", Some(marked(&["owner"])), None);
            put_raw(&fx, &g, "alice", nested.then(|| marked(&["inherited"])), None);
            put_raw(&fx, &x, "carol", Some(INHERITED.to_string()), None);
            let e0 = fx.publish(&x, "E-zero");
            fx.publish(&x, "E-secret");
            let early = fx.sse(&fx.bob, &x, Cur::Fresh, "").await;
            assert_ne!(early.status, StatusCode::OK, "{at} control: bob reads before the change");
            fx.must_put(&fx.alice, &f, &format!(r#"{{"$policy":{}}}"#, marked(&["owner", "sub:bob"]))).await;
            fx.publish(&x, "E-after");
            let s = fx.sse(&fx.bob, &x, Cur::After(e0), "E-after").await;
            if let Err(e) = withheld(&s, &["E-zero", "E-secret"]) {
                failures.push(format!("{at} {e}"));
            }
        }
    }
    report(failures);
}

const UNHANDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

/// Alice's object `g`, which hands nothing down and stands below no folder that does, with the mark `own`; and
/// the tombstone `held` already standing at its path.
fn plant_marked(fx: &ReplayFx, g: &str, own: &str, held: Option<&str>) {
    let mut m = Attrs::new();
    m.insert("$owner".to_string(), Value::from("alice"));
    m.insert("$policy".to_string(), Value::from(UNHANDING));
    m.insert(crate::replay_floor::ATTR.to_string(), Value::from(own));
    fx.st.store.put_attrs(g, &m).expect("plant");
    if let Some(held) = held {
        let t = Attrs::from([(crate::replay_floor::ATTR.to_string(), Value::from(held))]);
        fx.st.store.put_attrs(&crate::replay_floor::tombstone_key(g), &t).expect("plant");
    }
}

/// Where a deletion changes nobody's authority it leaves the mark that stands, the one withholding more when a
/// tombstone is already there. Marks without an order that holds at every boot, and marks that cannot be read,
/// give a mark of the moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_that_changes_nobodys_authority_leaves_the_mark_that_stands() {
    let mut failures = Vec::new();
    for b in backends() {
        let fx = ReplayFx::on(b.store.clone(), false);
        let (epoch, _) = fx.st.event_bus.floor_basis().expect("an epoch");
        let now = |seq: u64| format!("{epoch}:{seq}");
        let high = (0..20).map(|_| fx.publish(&fx.p("elsewhere"), "x")).max().expect("published");
        // (name, the object's mark, a standing tombstone's, the tombstone left; `None` is a mark of the moment)
        let cases: [(&str, String, Option<String>, Option<String>); 7] = [
            ("another-epoch", "gone:7".into(), None, Some("gone:7".into())),
            ("higher-own", now(9), Some(now(3)), Some(now(9))),
            ("higher-held", now(3), Some(now(9)), Some(now(9))),
            ("epochs-differ", now(3), Some("gone:9".into()), None),
            ("unreadable-own", "x".into(), None, None),
            ("unreadable-held", now(3), Some("x".into()), None),
            ("pending-held", now(3), Some("pending".into()), None),
        ];
        for (name, own, held, want) in cases {
            let at = format!("[{}/{name}]", b.name);
            let g = fx.p(name);
            plant_marked(&fx, &g, &own, held.as_deref());
            let r = fx.call("DELETE", &format!("/act/{g}"), &fx.alice, None, b"").await;
            assert!(r.status.is_success(), "{at} DELETE: {} {}", r.status, r.text());
            let tomb = fx.stored(&crate::replay_floor::tombstone_key(&g));
            let got = tomb.get(crate::replay_floor::ATTR).and_then(Value::as_str).unwrap_or_default();
            let ok = match &want {
                Some(want) => got == want,
                None => got
                    .rsplit_once(':')
                    .is_some_and(|(e, seq)| e == epoch && seq.parse::<u64>().is_ok_and(|s| s >= high)),
            };
            if !ok {
                failures.push(format!("{at} tombstone {got:?}, want {want:?}"));
            }
        }
    }
    report(failures);
}

/// What the mark withheld before the deletion stays withheld after it, and what it let through still comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_withheld_before_a_deletion_stays_withheld_after_it() {
    let mut failures = Vec::new();
    for b in backends() {
        let fx = ReplayFx::on(b.store.clone(), false);
        let (epoch, _) = fx.st.event_bus.floor_basis().expect("an epoch");
        let g = fx.p("g");
        let x = format!("{g}/x");
        put_raw(&fx, &x, "bob", None, None);
        let secret = fx.publish(&x, "E-secret");
        // A tombstone of an earlier object at this path, below the object's own mark.
        plant_marked(&fx, &g, &format!("{epoch}:{secret}"), Some(&format!("{epoch}:0")));
        fx.publish(&x, "E-seen");
        for (when, delete) in [("before", false), ("after", true)] {
            if delete {
                let r = fx.call("DELETE", &format!("/act/{g}"), &fx.alice, None, b"").await;
                assert!(r.status.is_success(), "[{}] DELETE: {} {}", b.name, r.status, r.text());
            }
            let s = fx.sse(&fx.bob, &x, Cur::After(0), "E-seen").await;
            if !s.has("E-seen") || s.has("E-secret") {
                failures.push(format!("[{}] {when}: {} {}", b.name, s.status, s.text));
            }
        }
    }
    report(failures);
}

/// A folder stops closing what lies below it, then is deleted: the mark that change left goes into a tombstone,
/// although the object by then stores no `$policy`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_object_keeps_its_replay_mark() {
    let mut failures = Vec::new();
    for b in backends() {
        for inherit in [false, true] {
            let raced = FaultStore::new(b.store.clone());
            let fx = ReplayFx::on(raced.clone(), inherit);
            let at = format!("[{}/rules {inherit}]", b.name);
            let f = fx.p("f");
            let (g, x) = (format!("{f}/g"), format!("{f}/g/x"));
            plant_floor(&fx, Change::NearerFolderRemoved, &f, &g);
            put_raw(&fx, &x, "carol", None, None);
            let e0 = fx.publish(&x, "E-zero");
            fx.publish(&x, "E-secret");
            change(&fx, &raced, Change::NearerFolderRemoved, &f, &g).await;
            let r = fx.call("DELETE", &format!("/act/{g}"), &fx.alice, None, b"").await;
            assert!(r.status.is_success(), "{at} setup DELETE {g}: {} {}", r.status, r.text());
            fx.publish(&x, "E-after");
            let s = fx.sse(&fx.bob, &x, Cur::After(e0), "E-after").await;
            if let Err(e) = withheld(&s, &["E-zero", "E-secret"]) {
                failures.push(format!("{at} {e}"));
            }
        }
    }
    report(failures);
}

/// A folder stops handing reading down, by losing its `$policy` or only its `inherit`, and is then deleted: the
/// mark that change left stays at its path. It withholds what it did before the delete, and nothing published since
/// the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_former_folder_leaves_its_own_mark() {
    let mut failures = Vec::new();
    for b in backends() {
        for inherit in [false, true] {
            for (how, body) in [
                ("no $policy", r#"{"$policy":null}"#.to_string()),
                ("no inherit", format!(r#"{{"$policy":{CLOSED}}}"#)),
            ] {
                let fx = ReplayFx::on(b.store.clone(), inherit);
                let at = format!("[{}/rules {inherit}/{how}]", b.name);
                let f = fx.p("f");
                let x = format!("{f}/x");
                put_raw(&fx, &f, "alice", Some(DOWN_OWNER.to_string()), None);
                put_raw(&fx, &x, "anonymous", None, None);
                let e0 = fx.publish(&x, "E-zero");
                fx.publish(&x, "E-secret");
                let early = fx.sse(&fx.bob, &x, Cur::Fresh, "").await;
                assert_ne!(early.status, StatusCode::OK, "{at} control: bob reads before the change");
                fx.must_put(&fx.alice, &f, &body).await;
                fx.publish(&x, "E-between");
                let r = fx.call("DELETE", &format!("/act/{f}"), &fx.alice, None, b"").await;
                assert!(r.status.is_success(), "{at} setup DELETE {f}: {} {}", r.status, r.text());
                fx.publish(&x, "E-after");
                let s = fx.sse(&fx.bob, &x, Cur::After(e0), "E-after").await;
                if let Err(e) = withheld(&s, &["E-zero", "E-secret"]) {
                    failures.push(format!("{at} {e}"));
                }
                if !s.has("E-between") {
                    failures.push(format!("{at} withheld an event published since the change: {}", s.text));
                }
            }
        }
    }
    report(failures);
}

/// Give `fx` one subscription of bob's to `topic`. `fx` must have served no request yet.
fn subscribe_bob(fx: ReplayFx, store: Arc<dyn Store>, topic: &str) -> ReplayFx {
    let regs = Arc::new(RegState::new(store, true, 1, 1000, 1000, 0));
    regs.test_insert(RegistrationRecord {
        target_owner: None,
        id: format!("hd-{}", fx.root),
        kind: "subscription".into(),
        owner: "bob".into(),
        target: "root:act".into(),
        interval_seconds: None,
        topic: Some(topic.to_string()),
        event: None,
        created_at_unix: 1_700_000_000,
        last_fired_unix: 0,
        grant: None,
        outcome: Default::default(),
    });
    let mut st = Arc::try_unwrap(fx.st).unwrap_or_else(|_| panic!("state already shared"));
    st.regs = regs;
    ReplayFx { st: Arc::new(st), ..fx }
}

/// A subscription delivery is held to the same floor as a resumed stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_skips_an_event_from_before_its_owner_could_read() {
    let mut failures = Vec::new();
    for b in backends() {
        for inherit in [false, true] {
            for c in CHANGES {
                let raced = FaultStore::new(b.store.clone());
                let fx = ReplayFx::on(raced.clone(), inherit);
                let f = fx.p("f");
                let (g, x) = (format!("{f}/g"), format!("{f}/g/x"));
                let fx = subscribe_bob(fx, b.store.clone(), &x);
                let at = format!("[{}/rules {inherit}/{c:?}]", b.name);
                plant_floor(&fx, c, &f, &g);
                put_raw(&fx, &x, "carol", None, None);
                let secret = fx.st.event_bus.publish(&x, "note", r#"{"m":"E-secret"}"#);
                change(&fx, &raced, c, &f, &g).await;
                let after = fx.st.event_bus.publish(&x, "note", r#"{"m":"E-after"}"#);
                let sent = (deliver_event(&fx.st, &secret).await, deliver_event(&fx.st, &after).await);
                if sent != (0, 1) {
                    failures.push(format!("{at} delivered (before the change, after it): {sent:?}"));
                }
                fx.st.regs.firings_idle().await;
            }
        }
    }
    report(failures);
}
