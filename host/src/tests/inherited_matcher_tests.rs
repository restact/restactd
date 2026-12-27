//! ADR-0062, the matcher `inherited` in an object's own `read` list: it stands for the readers the object would have
//! from above if it stored no `$policy`, and for nobody where nothing above names any.
//!
//! Situations are planted through the store, so a case does not depend on what the write path accepts.

use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::policy::{Subject, Subject::Never};
use crate::store::Attrs;
use crate::tests::anchor_create_race_tests::{nodes, report, spawn, tag, Cfg, Ev, Fx, Out, CFG};
use crate::tests::grants_tests::token;
use crate::tests::handed_down_delete_tests::readers;

const STEP: Duration = Duration::from_secs(30);
const MARK: &str = "seen-marker";

const INHERITED: &str = r#"{"read":["inherited"]}"#;
const INHERITED_CAROL: &str = r#"{"read":["inherited","sub:carol"]}"#;
const CLOSED: &str = r#"{"read":["owner"]}"#;
const DOWN_BOB: &str = r#"{"read":["owner","sub:{bob}"],"inherit":["read"]}"#;
const DOWN_CAROL: &str = r#"{"read":["sub:carol"],"inherit":["read"]}"#;
const DOWN_PROP: &str = r#"{"read":["prop:reader"],"inherit":["read"]}"#;
const DOWN_PUBLIC: &str = r#"{"read":["public"],"inherit":["read"]}"#;
const DOWN_INHERITED: &str = r#"{"read":["inherited"],"inherit":["read"]}"#;
const DOWN_INHERITED_CAROL: &str = r#"{"read":["inherited","sub:carol"],"inherit":["read"]}"#;
const MARKED_BOB: &str = r#"{"read":["sub:{bob}"],"inherit":true}"#;
const MARKED_INHERITED: &str = r#"{"read":["inherited"],"inherit":true}"#;
const MARKED_INHERITED_CAROL: &str = r#"{"read":["inherited","sub:carol"],"inherit":true}"#;
const MALFORMED: &str = "{not json";

/// A record at `root/<case>/<path>`: its owner ("alice" is the fixture's owner), `$policy` and `reader` property.
type Record = (&'static str, &'static str, Option<&'static str>, &'static str);

/// The object asked about is the last record. `on` and `off`: whether carol, bob, a visitor and alice read it with
/// folder rules on and off.
struct Case {
    name: &'static str,
    records: &'static [Record],
    on: [bool; 4],
    off: [bool; 4],
}

const NOBODY: [bool; 4] = [false; 4];
const CAROL: [bool; 4] = [true, false, false, false];
const BOB: [bool; 4] = [false, true, false, false];
const ALICE: [bool; 4] = [false, false, false, true];
const BOB_ALICE: [bool; 4] = [false, true, false, true];
const CAROL_BOB: [bool; 4] = [true, true, false, false];
const CAROL_BOB_ALICE: [bool; 4] = [true, true, false, true];
const EVERYONE: [bool; 4] = [true; 4];

const fn same(name: &'static str, records: &'static [Record], who: [bool; 4]) -> Case {
    Case { name, records, on: who, off: who }
}

const CASES: &[Case] = &[
    same("nothing above", &[("x", "alice", Some(INHERITED), "")], NOBODY),
    same("nothing above, anonymous owner", &[("x", "anonymous", Some(INHERITED), "")], NOBODY),
    same("nothing above, and the owner", &[("x", "alice", Some(r#"{"read":["inherited","owner"]}"#), "")], ALICE),
    same("a folder hands down", &[("", "alice", Some(DOWN_BOB), ""), ("x", "carol", Some(INHERITED), "")], BOB_ALICE),
    same(
        "a folder hands down, two levels up",
        &[("", "alice", Some(DOWN_BOB), ""), ("a", "alice", None, ""), ("a/x", "carol", Some(INHERITED), "")],
        BOB_ALICE,
    ),
    same(
        "a folder hands down, and carol",
        &[("", "alice", Some(DOWN_BOB), ""), ("x", "alice", Some(INHERITED_CAROL), "")],
        CAROL_BOB_ALICE,
    ),
    same(
        "a folder hands down to everyone",
        &[("", "alice", Some(DOWN_PUBLIC), ""), ("x", "carol", Some(INHERITED), "")],
        EVERYONE,
    ),
    same(
        "a nearer folder hands nothing down",
        &[("", "alice", Some(DOWN_BOB), ""), ("a", "alice", Some(CLOSED), ""), ("a/x", "carol", Some(INHERITED), "")],
        NOBODY,
    ),
    same(
        "a nearer folder that says inherited hands nothing down",
        &[
            ("", "alice", Some(DOWN_BOB), ""),
            ("a", "alice", Some(INHERITED), ""),
            ("a/x", "carol", Some(INHERITED), ""),
        ],
        NOBODY,
    ),
    same(
        "a property names the reader on the folder",
        &[("", "alice", Some(DOWN_PROP), "bob"), ("x", "alice", Some(INHERITED), "carol")],
        BOB,
    ),
    same(
        "the folder that hands down says inherited too",
        &[
            ("", "alice", Some(DOWN_BOB), ""),
            ("a", "alice", Some(DOWN_INHERITED_CAROL), ""),
            ("a/x", "alice", Some(INHERITED), ""),
        ],
        CAROL_BOB_ALICE,
    ),
    same(
        "three in a row",
        &[
            ("", "alice", Some(DOWN_BOB), ""),
            ("a", "alice", Some(DOWN_INHERITED), ""),
            ("a/b", "alice", Some(DOWN_INHERITED_CAROL), ""),
            ("a/b/x", "alice", Some(INHERITED), ""),
        ],
        CAROL_BOB_ALICE,
    ),
    same(
        "an object with no rule below a folder that says inherited",
        &[("", "alice", Some(DOWN_BOB), ""), ("a", "alice", Some(DOWN_INHERITED), ""), ("a/x", "carol", None, "")],
        CAROL_BOB_ALICE,
    ),
    Case {
        name: "a marked anchor",
        records: &[("", "alice", Some(MARKED_BOB), ""), ("x", "alice", Some(INHERITED), "")],
        on: BOB,
        off: NOBODY,
    },
    Case {
        name: "a marked anchor above a handing folder",
        records: &[
            ("", "alice", Some(MARKED_BOB), ""),
            ("a", "alice", Some(DOWN_CAROL), ""),
            ("a/x", "alice", Some(INHERITED), ""),
        ],
        on: BOB,
        off: CAROL,
    },
    Case {
        name: "the object is an anchor itself",
        records: &[("", "alice", Some(MARKED_BOB), ""), ("x", "alice", Some(MARKED_INHERITED), "")],
        on: BOB,
        off: NOBODY,
    },
    Case {
        name: "the nearer anchor says inherited",
        records: &[
            ("", "alice", Some(MARKED_BOB), ""),
            ("a", "alice", Some(MARKED_INHERITED_CAROL), ""),
            ("a/x", "alice", Some(INHERITED), ""),
        ],
        on: CAROL_BOB,
        off: NOBODY,
    },
    Case {
        name: "an object with no rule below an anchor that says inherited",
        records: &[
            ("", "alice", Some(MARKED_BOB), ""),
            ("a", "alice", Some(MARKED_INHERITED_CAROL), ""),
            ("a/x", "alice", None, ""),
        ],
        on: CAROL_BOB,
        off: ALICE,
    },
    Case {
        name: "an anchor that says inherited, a handing folder above it",
        records: &[
            ("", "alice", Some(DOWN_BOB), ""),
            ("a", "alice", Some(MARKED_INHERITED_CAROL), ""),
            ("a/x", "alice", Some(INHERITED), ""),
        ],
        on: CAROL_BOB_ALICE,
        off: NOBODY,
    },
];

fn plant(fx: &Fx, path: &str, owner: &str, policy: Option<&str>, reader: &str) {
    let bob = format!("bo{}", fx.root);
    let mut m = Attrs::new();
    m.insert("k".to_string(), Value::from(MARK));
    let owner = if owner == "alice" { fx.owner() } else { owner.to_string() };
    m.insert("$owner".to_string(), Value::from(owner));
    if let Some(p) = policy {
        m.insert("$policy".to_string(), Value::from(p.replace("{bob}", &bob)));
    }
    if !reader.is_empty() {
        let reader = if reader == "bob" { bob } else { reader.to_string() };
        m.insert("reader".to_string(), Value::from(reader));
    }
    fx.st.store.put_attrs(path, &m).expect("plant");
}

/// Plants `records` below `base` and returns the path of the last one.
fn plant_all(fx: &Fx, base: &str, records: &[Record]) -> String {
    let mut last = String::new();
    for (rel, owner, policy, reader) in records {
        last = if rel.is_empty() { base.to_string() } else { format!("{base}/{rel}") };
        plant(fx, &last, owner, *policy, reader);
    }
    last
}

fn ask(fx: &Fx, uri: &str, who: Option<&str>) -> (StatusCode, String) {
    let mut b = Request::builder().uri(uri);
    if let Some(t) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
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

/// Whether carol, bob, a visitor and alice find `path` in a listing of `prefix`.
fn listed(fx: &Fx, prefix: &str, path: &str) -> [bool; 4] {
    let carol = token("carol");
    [Some(carol.as_str()), Some(fx.bob.as_str()), None, Some(fx.alice.as_str())].map(|who| {
        let (status, body) = ask(fx, &format!("/act?prefix={prefix}/&pageSize=100"), who);
        assert_eq!(status, StatusCode::OK, "listing {prefix}: {body}");
        body.contains(&format!("\"{path}\"")) || body.contains(&format!("/act/{path}\""))
    })
}

/// The set an `onDelete` of `path` would carry, asked for the same four.
fn read_set(fx: &Fx, path: &str) -> [bool; 4] {
    let attrs = fx.st.store.get_attrs(path).expect("read");
    let set = fx.exec.ctx().effective_object_policy(path, &attrs).pre_delete_read();
    let named = |s: String| crate::auth::Principal { subject: Some(s), ..Default::default() };
    [named("carol".to_string()), named(format!("bo{}", fx.root)), crate::auth::Principal::default(), named(fx.owner())]
        .map(|p| set.admits(&p))
}

#[test]
fn inherited_stands_for_the_readers_from_above() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            for (i, c) in CASES.iter().enumerate() {
                let base = fx.p(&format!("c{i}"));
                let leaf = plant_all(&fx, &base, c.records);
                let want = if inherit { c.on } else { c.off };
                let got = [readers(&fx, &leaf), listed(&fx, &fx.root, &leaf), read_set(&fx, &leaf)];
                if got != [want; 3] {
                    failures.push(format!(
                        "[{}/rules {inherit}] {}: wanted {want:?}, read, listed and pre-delete set: {got:?}",
                        node.name, c.name
                    ));
                }
            }
        }
    }
    report(failures);
}

/// A record the search meets that cannot be judged answers everyone `503`, whoever else the list names.
#[test]
fn a_record_above_that_cannot_be_read_answers_503() {
    let tag = tag();
    let mut failures = Vec::new();
    let everyone = r#"{"read":["inherited","public","owner"],"write":["owner"]}"#;
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            // `top` is met by the object's own search, or only by the one that goes on above `mid`.
            for (name, mid) in [("near", None), ("far", Some(DOWN_INHERITED))] {
                for broken in ["malformed", "store"] {
                    let top = fx.p(&format!("{name}{broken}"));
                    let policy = if broken == "malformed" { MALFORMED } else { DOWN_BOB };
                    plant(&fx, &top, "alice", Some(policy), "");
                    if let Some(p) = mid {
                        plant(&fx, &format!("{top}/m"), "alice", Some(p), "");
                    }
                    let x = format!("{top}/m/x");
                    plant(&fx, &x, "alice", Some(everyone), "");
                    if broken == "store" {
                        fx.fault.fail_get_attrs(&top);
                    }
                    let who = [None, Some(fx.bob.as_str()), Some(fx.alice.as_str())];
                    let read = who.map(|w| fx.http("GET", &x, w, "", "").0.as_u16());
                    let wrote = fx.http("PUT", &x, Some(&fx.alice), "application/json", r#"{"k":"w"}"#).0.as_u16();
                    fx.fault.heal();
                    if read != [503; 3] || wrote != 503 {
                        failures.push(format!(
                            "[{}/rules {inherit}/{name}/{broken}] read {read:?}, write {wrote}",
                            node.name
                        ));
                    }
                }
            }
        }
    }
    report(failures);
}

/// Only a `read` list takes it. It is stored and shown as written, and the object stays its own.
#[test]
fn only_a_read_list_takes_inherited() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for inherit in [false, true] {
            let fx = Fx::new(&node, Cfg { inherit, ..CFG }, &tag);
            let at = format!("[{}/rules {inherit}]", node.name);
            for list in ["write", "delete"] {
                let x = fx.p(&format!("no-{list}"));
                let body = format!(r#"{{"$policy":{{"read":["owner"],"{list}":["owner","inherited"]}}}}"#);
                let (status, text) = fx.http("PUT", &x, Some(&fx.alice), "application/json", &body);
                if status != StatusCode::BAD_REQUEST || !text.contains(list) || fx.exists(&x) {
                    failures.push(format!("{at} {list}: {status} {text}"));
                }
            }
            let x = fx.p("yes");
            let body = r#"{"k":"v","$policy":{"read":["inherited","owner"]}}"#;
            let out = fx.put(&x, body);
            let (status, text) = fx.http("GET", &format!("{x}?meta=policy"), Some(&fx.alice), "", "");
            let shown: Value = serde_json::from_str(&text).unwrap_or_default();
            let read = shown.pointer("/policy/read").or_else(|| shown.pointer("/read")).cloned();
            if out != Out::Stored
                || status != StatusCode::OK
                || read != Some(serde_json::json!(["inherited", "owner"]))
                // Folder rules are what make a policy's source worth showing.
                || text.contains(r#""source":"self""#) != inherit
            {
                failures.push(format!("{at} read: {out:?}; {status} {text}"));
            }
        }
    }
    report(failures);
    // A verb policy and a property list use the same words as before.
    assert_eq!(Subject::parse_verb("inherited"), Never("inherited".to_string()));
    assert!(!Subject::accepted_in_list("inherited"));
}

/// Stored in a list that does not take it, the word matches nobody.
#[test]
fn inherited_in_another_list_admits_nobody() {
    let tag = tag();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, CFG, &tag);
        let top = fx.p("t");
        plant(&fx, &top, "alice", Some(r#"{"read":["sub:{bob}"],"write":["sub:{bob}"],"inherit":true}"#), "");
        let x = format!("{top}/x");
        plant(&fx, &x, "alice", Some(r#"{"read":["public"],"write":["inherited"],"delete":["inherited"]}"#), "");
        let put = fx.http("PUT", &x, Some(&fx.bob), "application/json", r#"{"k":"w"}"#).0;
        let del = fx.http("DELETE", &x, Some(&fx.bob), "", "").0;
        assert_eq!((put, del), (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN), "{}", node.name);
    }
}

/// A marked anchor stays while an object below reads through it, and only then.
#[test]
fn an_anchor_an_object_reads_through_is_not_deleted() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, CFG, &tag);
        for (name, records, refused) in [
            ("own list", &[("m/x", "alice", Some(INHERITED), "")][..], true),
            (
                "own list below a handing folder",
                &[("m", "alice", Some(DOWN_CAROL), ""), ("m/x", "alice", Some(INHERITED), "")],
                true,
            ),
            (
                "a nearer anchor that says inherited",
                &[("m", "alice", Some(MARKED_INHERITED), ""), ("m/x", "alice", None, "")],
                true,
            ),
            (
                "shielded by a nearer anchor",
                &[("m", "alice", Some(MARKED_BOB), ""), ("m/x", "alice", Some(INHERITED), "")],
                false,
            ),
            ("no inherited", &[("m/x", "alice", Some(CLOSED), "")], false),
        ] {
            let top = fx.p(&name.replace(' ', "-"));
            plant(&fx, &top, "alice", Some(MARKED_BOB), "");
            plant_all(&fx, &top, records);
            let out = fx.delete(&top);
            if (out.code() == "governing-anchor") != refused || fx.exists(&top) != refused {
                failures.push(format!("[{}] {name}: {out:?}", node.name));
            }
        }
    }
    report(failures);
}

/// A write that leaves an object reading through the anchor holds it, so the anchor's delete waits and is refused.
#[test]
fn a_write_that_starts_to_read_through_an_anchor_holds_it() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for (how, before) in [("created", None), ("had its own list", Some(CLOSED))] {
            let fx = Fx::new(&node, CFG, &tag);
            let (top, x) = (fx.p("t"), fx.p("t/x"));
            plant(&fx, &top, "alice", Some(MARKED_BOB), "");
            if before.is_some() {
                plant(&fx, &x, "alice", before, "");
            }
            let park = fx.fault.park_next_put_attrs(&x);
            let target = x.clone();
            let writing = spawn("write", &fx, move |fx| fx.put(&target, &format!(r#"{{"$policy":{INHERITED}}}"#)));
            assert!(park.wait_reached(STEP), "{how}: the write never reached the store");
            let held = fx.tap.holds(&top);
            fx.chan.drain();
            let anchor = top.clone();
            let deleting = spawn("delete", &fx, move |fx| fx.delete(&anchor));
            fx.chan.until("the delete's lock request, or its end", |e| match e {
                Ev::Asked(k) => held && k.contains(&top),
                Ev::Done(who) => *who == "delete",
            });
            park.release();
            let (wrote, deleted) = (writing.join().expect("writer"), deleting.join().expect("deleter"));
            if !held || wrote != Out::Stored || deleted.code() != "governing-anchor" {
                failures.push(format!("[{}/{how}] held {held}, write {wrote:?}, delete {deleted:?}", node.name));
            }
            // An update that changes nothing about who is above takes no lock but its own.
            fx.tap.clear();
            let again = fx.put(&x, r#"{"k":"again"}"#);
            let asked = fx.tap.asked();
            if again != Out::Stored || asked != vec![vec![x.clone()]] {
                failures.push(format!("[{}/{how}] an update: {again:?}, locks {asked:?}", node.name));
            }
        }
    }
    report(failures);
}

/// The use of a connector or secret is decided on the record that was read: a policy narrowed while the folder above
/// is looked up is not used through what it said before.
#[test]
fn a_use_is_decided_on_the_record_that_was_read() {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for (own, used) in [(INHERITED, false), (r#"{"read":["inherited","sub:{bob}"]}"#, true)] {
            let fx = Fx::new(&node, CFG, &tag);
            let (top, x) = (fx.p("t"), fx.p("t/x"));
            plant(&fx, &top, "alice", Some(DOWN_BOB), "");
            plant(&fx, &x, "alice", Some(own), "");
            let park = fx.fault.park_next_get_attrs(&top);
            let path = x.clone();
            let using = spawn("use", &fx, move |fx| {
                let bob = crate::auth::Principal { subject: Some(format!("bo{}", fx.root)), ..Default::default() };
                match fx.exec.ctx().read_object_for_use(&path, &bob).expect("no fault") {
                    Some(_) => Out::Stored,
                    None => Out::Refused { code: "unread".to_string(), detail: String::new() },
                }
            });
            assert!(park.wait_reached(STEP), "the look-up never reached the folder");
            plant(&fx, &x, "alice", Some(CLOSED), "");
            park.release();
            let got = using.join().expect("reader");
            if (got == Out::Stored) != used {
                failures.push(format!("[{}] {own}: {got:?}", node.name));
            }
        }
    }
    report(failures);
}

/// A caller whom the anchor's `inherited` admits is told that the anchor refuses them, and which one it is; a
/// stranger is told neither.
#[test]
fn a_refusal_below_an_anchor_that_says_inherited_is_told_to_its_readers() {
    let tag = tag();
    let mut failures = Vec::new();
    let carol = token("carol");
    for node in nodes(&tag) {
        let fx = Fx::new(&node, CFG, &tag);
        let (top, near) = (fx.p("t"), fx.p("t/m"));
        plant(&fx, &top, "alice", Some(MARKED_BOB), "");
        plant(&fx, &near, "alice", Some(MARKED_INHERITED), "");
        for (who, reader) in [(&fx.bob, true), (&carol, false)] {
            let new = fx.p("t/m/new");
            let (status, _) = fx.http("PUT", &new, Some(who), "application/json", r#"{"k":"v"}"#);
            let want = if reader { StatusCode::FORBIDDEN } else { StatusCode::NOT_FOUND };
            // `public` on the object itself, so that both may read it and only the anchor differs.
            let x = fx.p(if reader { "t/m/x" } else { "t/m/y" });
            plant(&fx, &x, "alice", Some(r#"{"read":["public"]}"#), "");
            let body = r#"{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;
            let (set, text) = fx.http("PUT", &x, Some(who), "application/json", body);
            let named = text.contains(&format!("'{near}'"));
            if status != want || fx.exists(&new) || set != StatusCode::FORBIDDEN || named != reader {
                failures.push(format!("[{}] reader {reader}: create {status}, policy write {set} {text}", node.name));
            }
        }
    }
    report(failures);
}
