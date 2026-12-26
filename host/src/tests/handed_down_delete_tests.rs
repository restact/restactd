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
use crate::store::{Attrs, MemStore, Store};
use crate::tests::anchor_create_race_tests::{
    isolated_pair, nodes, report, spawn, tag, warm, Cfg, Chan, Ev, Fx, Out, ATOMIC, CFG,
};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token};
use crate::tests::replay_floor_tests::{Cur, Fx as ReplayFx, Stream};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec};
use crate::{InvokeError, VerbKind};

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
const INHERITED: &str = r#"{"read":["inherited"]}"#;
const INHERITED_BOB: &str = r#"{"read":["inherited","sub:{bob}"]}"#;
const DOWN_BOB_DELETES: &str = r#"{"read":["owner","sub:{bob}"],"delete":["owner","sub:{bob}"],"inherit":["read"]}"#;
const MARKED_OWNER: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

// ---- the delete table -----------------------------------------------------------------------------

/// \`top\` is stored at the case's root, \`far\` at \`root/a\`, \`s\` at \`root/a/n\` (the object deleted), \`mid\` at
/// \`root/a/n/m\`. The child lies below \`mid\` where there is one, else below \`s\`.
#[derive(Clone, Copy)]
struct Row {
    name: &'static str,
    top: Option<&'static str>,
    far: Option<&'static str>,
    s: Option<&'static str>,
    mid: Option<&'static str>,
    /// "alice" is the folders' owner; \`None\` records no owner.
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
        row("child says inherited, closed below handing", down_bob, closed, c, true).kid(INHERITED),
        row("child says inherited and bob, carol farther up", Some(DOWN_CAROL), down_bob, c, true).kid(INHERITED_BOB),
        row("the handing folder is two up", None, closed, c, true).top(DOWN_BOB),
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

/// Whether carol, bob, a visitor and the folders' owner read \`path\`, asked over HTTP.
fn readers(fx: &Fx, path: &str) -> [bool; 4] {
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
    let req = b.body(Body::empty()).expect("request");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// \`root/<name>\` with policy \`s\`, with or without an anonymous object below it.
fn folder(fx: &Fx, name: &str, s: &str, child: bool) -> String {
    let x = fx.p(name);
    plant_at(fx, &x, Some("alice"), Some(s));
    if child {
        plant_at(fx, &format!("{x}/kid"), Some("anonymous"), None);
    }
    x
}

/// Somebody without \`delete\` gets the same answer as with nothing below; the \`delete\` list is all the authority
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

/// A verb at \`root/{a}/{b}:gone\` that calls the bound \`delete\`; the fixture's script has \`delete-at\`.
fn register_gone(fx: &Fx) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(&fx.owner()));
    spec.granted_data = true;
    spec.limits.wall_clock_ms = 60_000;
    fx.exec.register_native_verb(
        &format!("{}/{{a}}/{{b}}:gone", fx.root),
        spec,
        Arc::new(|ctx: &mut NativeCtx| {
            Ok(match ctx.delete() {
                Ok(()) => b"ok".to_vec(),
                Err(e) => format!("ERR:{}:{}", e.code, e.message).into_bytes(),
            })
        }),
    );
}

fn subject(sub: Option<String>) -> Principal {
    match sub {
        Some(s) => Principal { subject: Some(s), ..Principal::anonymous() },
        None => Principal::anonymous(),
    }
}

/// Run the native verb at \`route\`; the first refused line, or the invocation's own error, is the answer.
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
        Err(e) => refused(&format!("{e:?}"), ""),
    }
}

fn run_as_owner(fx: &Fx, ops: &str) -> Out {
    invoke(fx, &format!("{}:run", fx.p("drv")), &subject(Some(fx.owner())), ops)
}

#[test]
fn a_verbs_delete_and_delete_at_meet_the_same_rule() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for cfg in [CFG, ATOMIC, Cfg { inherit: false, ..CFG }, Cfg { inherit: false, ..ATOMIC }] {
            let fx = Fx::new(&node, cfg, &tag);
            register_gone(&fx);
            let owner = subject(Some(fx.owner()));
            for bound in [false, true] {
                let at = format!("[{}/atomic {}/rules {}/bound {bound}]", node.name, cfg.atomic, cfg.inherit);
                for (case, child) in [("refused", true), ("allowed", false)] {
                    let x = fx.p(&format!("v{}/{case}", u8::from(bound)));
                    plant_at(&fx, &x, Some("alice"), Some(DOWN_BOB));
                    if child {
                        plant_at(&fx, &format!("{x}/kid"), Some("anonymous"), None);
                    }
                    let out = if bound {
                        invoke(&fx, &format!("{x}:gone"), &owner, "")
                    } else {
                        run_as_owner(&fx, &format!("delat {x}"))
                    };
                    let want = if child { "governing-anchor" } else { "stored" };
                    if out.code() != want || fx.exists(&x) != child {
                        failures.push(format!("{at} {case}: {out:?}, stored: {}", fx.exists(&x)));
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
            let out = run_as_owner(&fx, &format!("setat {s}/kid k v\ndelat {s}"));
            if out.code() != "governing-anchor" || !fx.exists(&s) || fx.exists(&format!("{s}/kid")) {
                failures.push(format!("{at} create and delete the folder: {out:?}, folder: {}", fx.exists(&s)));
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
    /// An object that drops its own \`$policy\`.
    Clear,
    /// A visitor's verb creates below a folder with nothing farther up.
    Visitor,
}

const WRITES: [Write; 5] = [Write::Json, Write::Binary, Write::SetAt, Write::Clear, Write::Visitor];

/// Plants the folders of a race; returns the folder to delete and the object the write leaves.
fn setup_race(fx: &Fx, w: Write) -> (String, String) {
    let (f, s) = (fx.p("a"), fx.p("a/n"));
    let kid = format!("{s}/kid");
    if matches!(w, Write::Visitor) {
        plant_at(fx, &s, Some("alice"), Some(DOWN_BOB));
    } else {
        plant_at(fx, &f, Some("alice"), Some(DOWN_BOB));
        plant_at(fx, &s, Some("alice"), Some(CLOSED));
    }
    if matches!(w, Write::Clear) {
        plant_at(fx, &kid, Some("alice"), Some(CLOSED));
    }
    (s, kid)
}

fn write(fx: &Fx, w: Write, kid: &str) -> Out {
    match w {
        Write::Json => fx.put(kid, r#"{"k":"v"}"#),
        Write::Binary => fx.answer(fx.http("PUT", kid, Some(&fx.alice), "application/octet-stream", "bytes")),
        Write::SetAt => run_as_owner(fx, &format!("setat {kid} k v")),
        Write::Clear => fx.put(kid, r#"{"$policy":null}"#),
        Write::Visitor => invoke(fx, &format!("{}:run", fx.p("drv")), &subject(None), &format!("setat {kid} k v")),
    }
}

fn outsider_reads(fx: &Fx, w: Write, kid: &str) -> bool {
    let who = if matches!(w, Write::Visitor) { None } else { Some(fx.bob.as_str()) };
    fx.http("GET", kid, who, "", "").0 == StatusCode::OK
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

fn race_matrix(case: fn(&Arc<Fx>, &Arc<Fx>, Write) -> Result<(), String>) {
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

// ---- process isolation ------------------------------------------------------------------------------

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

/// A change that makes bob a reader of \`x\`. Paths: \`f\` the folder, \`g\` below it, \`x\` below \`g\`.
#[derive(Clone, Copy, Debug)]
enum Change {
    FolderList,
    FolderStartsHandingDown,
    FolderOwner,
    NamedProperty,
    NearerFolderAdded,
    NearerFolderRemoved,
    /// The nearer, closing folder is deleted although \`x\` lies below: the walk below is blinded.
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
                for deep in [false, true] {
                    let raced = FaultStore::new(b.store.clone());
                    let fx = ReplayFx::on(raced.clone(), inherit);
                    let at = format!("[{}/rules {inherit}/{c:?}/deep {deep}]", b.name);
                    let f = fx.p("f");
                    let g = format!("{f}/g");
                    let x = if deep { format!("{g}/p/q/x") } else { format!("{g}/x") };
                    plant_floor(&fx, c, &f, &g);
                    put_raw(&fx, &x, "carol", None, None);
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
