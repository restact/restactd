//! The one read a preparation makes (ADR-0221 D6): with the caller's own permissions, of the stored member of an
//! object the named subject owns, and deciding the call when it fails.
//!
//! cargo test -p restactd --lib site_checks_read
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::http::{header, StatusCode};
use serde_json::{json, Value};

use crate::policy::{Policy, PropAcl, PropScope, PropertyDef, Subject};
use crate::site_checks::{Preparation, PrepareCall};
use crate::store::{MemStore, Store};
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
use crate::{HostBuilder, Principal};

const PLAN: &str = "club:plan";
/// Where the record of the secret `sec/key` is stored.
const SECRET_RECORD: &str = "@secrets/sec/key";

/// What the hook does after its first read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Then {
    /// Gives the value to the guest, or returns the refusal.
    #[default]
    Pass,
    Accepts,
    None,
    Err,
    Panic,
    ReadsAgain,
}

#[derive(Clone, Default)]
struct Ask {
    path: String,
    member: String,
    owner: String,
    then: Then,
}

fn ask(path: &str, member: &str, owner: &str) -> Ask {
    Ask { path: path.into(), member: member.into(), owner: owner.into(), then: Then::Pass }
}

fn games() -> Ask {
    ask("club/catalog", "games", "admin")
}

type Asked = Arc<Mutex<Ask>>;

fn reading(asked: &Asked) -> HostBuilder {
    let asked = asked.clone();
    HostBuilder::new().register_site_prepare(PLAN, REV, move |c: &mut PrepareCall<'_>| -> Result<_, String> {
        let a = asked.lock().unwrap().clone();
        let read = c.read(&a.path, &a.member, &a.owner);
        let accept = || Some(Preparation::accept(|_| true));
        match a.then {
            Then::Pass => match read {
                Ok(v) => Ok(Some(Preparation::accept(|_| true).input(v))),
                Err(e) => Err(e.to_string()),
            },
            Then::Accepts => Ok(accept()),
            Then::None => Ok(None),
            Then::Err => Err("boom".into()),
            Then::Panic => panic!("boom"),
            Then::ReadsAgain => {
                let _ = c.read("club/catalog", "games", "admin");
                Ok(accept())
            }
        }
    })
}

fn declared(name: &str, scope: PropScope, default: Option<Value>, inherit: bool, read: Subject) -> PropertyDef {
    PropertyDef {
        name: name.into(),
        scope,
        final_: false,
        ty: None,
        default,
        max_bytes: None,
        inherit,
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    }
}

/// The members of the `club` objects that have a declaration.
fn declaring() -> NativeVerbSpec {
    let mut s = spec(VerbKind::Function);
    s.data_properties = vec![
        declared("forAlice", PropScope::Instance, None, false, Subject::Sub("alice".into())),
        declared("forOwner", PropScope::Instance, None, false, Subject::Owner),
        declared("tally", PropScope::Shared, None, false, Subject::Public),
        declared("house", PropScope::Instance, None, true, Subject::Public),
        declared("seats", PropScope::Instance, Some(json!(5)), false, Subject::Public),
    ];
    s
}

fn admin() -> Principal {
    Principal { subject: Some("admin".into()), ..Default::default() }
}

/// An object of `owner`'s that `read` may read.
fn put(site: &Site, path: &str, owner: &Principal, read: &str, members: Value) {
    let mut attrs: crate::store::Attrs = serde_json::from_value(members).expect("members");
    let policy = json!({"read": [read], "write": ["owner"]}).to_string();
    attrs.insert("$policy".into(), json!(policy));
    site.exec.object_put(path, owner, attrs, None).expect("put");
}

struct Catalog {
    site: Site,
    store: Arc<FaultStore>,
    ran: Witness,
    asked: Asked,
}

async fn catalog() -> Catalog {
    let (ran, asked) = (Witness::default(), Asked::default());
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let b = reading(&asked).register_native_verb("club/{id}:decl", declaring(), answers("{}"));
    let site = host_with(ran.on(b), store.clone(), |e| {
        e.set_policy_inheritance(true);
    });
    let owner = admin();
    let listed = json!(["ada", "bel"]);
    put(&site, "club", &owner, "public", json!({"house": "kumquat"}));
    put(&site, "club/catalog", &owner, "public", json!({"games": listed, "forAlice": "a", "forOwner": "kumquat"}));
    put(&site, "club/closed", &owner, "owner", json!({"games": ["kumquat"]}));
    // Stored beside the declaration, where no write of the server's would put it.
    let mut attrs = store.get_attrs("club/catalog").expect("catalog");
    attrs.insert("tally".into(), json!("kumquat"));
    store.put_attrs("club/catalog", &attrs).expect("seed");
    let secret =
        [("$owner", "admin"), ("$policy", r#"{"read":["public"]}"#), ("value", "kumquat"), ("note", "kumquat")];
    let secret = secret.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
    store.put_attrs(SECRET_RECORD, &secret).expect("seed");
    // Only alice reads under `team`; the catalog below states no policy of its own.
    let team = [("$owner", json!("admin")), ("$policy", json!(r#"{"inherit":true,"read":["sub:alice"]}"#))];
    store.put_attrs("team", &team.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).expect("seed");
    let below = [("$owner", json!("admin")), ("games", json!(["cay"]))];
    store.put_attrs("team/catalog", &below.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).expect("seed");
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    Catalog { site, store, ran, asked }
}

impl Catalog {
    async fn read(&self, ask: Ask, who: &str) -> Resp {
        *self.asked.lock().unwrap() = ask;
        stock(&self.site.st, "GET", "/act/club:plan", Some(&token(who)), &[], None).await
    }
}

/// What a caller can tell of a response.
fn face(r: &Resp) -> (StatusCode, Option<header::HeaderValue>, String) {
    (r.status, r.headers.get(header::CONTENT_TYPE).cloned(), r.text.clone())
}

#[tokio::test]
async fn a_readable_member_is_returned() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    for (member, want) in [("games", r#"[["ada","bel"]]"#), ("forAlice", r#"["a"]"#)] {
        let before = c.ran.ran();
        let r = c.read(ask("club/catalog", member, "admin"), "alice").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, want), "{member}");
        assert_eq!(c.ran.ran(), before + 1, "{member}");
    }
}

#[tokio::test]
async fn every_failed_read_looks_the_same() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    let cells = [
        ("no object", ask("club/absent", "games", "admin"), "alice"),
        ("no member", ask("club/catalog", "absent", "admin"), "alice"),
        ("object denied", ask("club/closed", "games", "admin"), "alice"),
        ("denied by an ancestor", ask("team/catalog", "games", "admin"), "bob"),
        ("member denied to the caller", ask("club/catalog", "forAlice", "admin"), "bob"),
        ("member for its owner", ask("club/catalog", "forOwner", "admin"), "alice"),
        ("another owner", ask("club/catalog", "games", "carol"), "alice"),
        ("the caller named as owner", ask("club/catalog", "games", "alice"), "alice"),
        ("$owner", ask("club/catalog", "$owner", "admin"), "alice"),
        ("$policy", ask("club/catalog", "$policy", "admin"), "alice"),
        ("a secret's value", ask(SECRET_RECORD, "value", "admin"), "alice"),
        ("a secret's other member", ask(SECRET_RECORD, "note", "admin"), "alice"),
        ("shared", ask("club/catalog", "tally", "admin"), "alice"),
        ("inherited", ask("club/catalog", "house", "admin"), "alice"),
        ("a declared default", ask("club/catalog", "seats", "admin"), "alice"),
        ("no path", ask("", "games", "admin"), "alice"),
        ("a reserved key", ask("@shared/club/{id}", "tally", "admin"), "alice"),
        ("a path that is no address", ask("club/../club/catalog", "games", "admin"), "alice"),
    ];
    let mut first: Option<(StatusCode, Option<header::HeaderValue>, String)> = None;
    for (row, ask, who) in cells {
        let r = c.read(ask, who).await;
        assert_refused(&r);
        assert_absent(&r, "kumquat");
        let got = face(&r);
        assert_eq!(first.get_or_insert_with(|| got.clone()), &got, "{row} can be told apart");
    }
    assert_eq!(c.ran.ran(), 0, "no guest ran");
    let r = c.read(games(), "bob").await;
    assert_eq!(r.status, StatusCode::OK, "the control: {}", r.text);
    let r = c.read(ask("team/catalog", "games", "admin"), "alice").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"[["cay"]]"#), "whom the ancestor allows");
    assert_eq!(c.ran.ran(), 2);
}

#[tokio::test]
async fn a_failed_read_decides_whatever_the_hook_does() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    for then in [Then::Pass, Then::Accepts, Then::None, Then::Err, Then::Panic, Then::ReadsAgain] {
        let r = c.read(Ask { then, ..ask("club/closed", "games", "admin") }, "alice").await;
        assert_refused(&r);
        assert_absent(&r, "boom");
        assert_eq!(c.ran.ran(), 0, "{then:?}");
    }
    let r = c.read(Ask { then: Then::Accepts, ..games() }, "alice").await;
    assert_eq!(r.status, StatusCode::OK, "the control: {}", r.text);
}

#[tokio::test]
async fn a_second_read_is_a_hook_failure() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    let r = c.read(Ask { then: Then::ReadsAgain, ..games() }, "alice").await;
    assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
    assert_eq!(c.ran.ran(), 0);
    // The one read is per call, not per host.
    for _ in 0..2 {
        let r = c.read(games(), "alice").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
}

#[tokio::test]
async fn a_store_fault_is_503_even_if_the_hook_accepts() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    for then in [Then::Pass, Then::Accepts, Then::None] {
        c.store.fail_get_attrs("club/catalog");
        let before = c.store.injected();
        let r = c.read(Ask { then, ..games() }, "alice").await;
        assert!(c.store.injected() > before, "{then:?}: the fault fired: {}", r.text);
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::SERVICE_UNAVAILABLE, &json!("unavailable")));
        assert_eq!(c.ran.ran(), 0, "{then:?}");
        c.store.heal();
    }
    let r = c.read(games(), "alice").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

#[tokio::test]
async fn an_ancestor_that_cannot_be_read_is_503() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    c.store.fail_get_attrs("team");
    let r = c.read(Ask { then: Then::Accepts, ..ask("team/catalog", "games", "admin") }, "alice").await;
    assert!(c.store.injected() > 0, "the fault fired: {}", r.text);
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::SERVICE_UNAVAILABLE, &json!("unavailable")));
    assert_eq!(c.ran.ran(), 0);
}

#[tokio::test]
async fn a_revoked_grant_applies_to_the_next_call() {
    if js_runner().is_none() {
        return;
    }
    let c = catalog().await;
    let r = c.read(games(), "alice").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    put(&c.site, "club/catalog", &admin(), "owner", json!({"games": ["ada"]}));
    assert_refused(&c.read(games(), "alice").await);
    assert_eq!(c.ran.ran(), 1);
}

#[tokio::test]
async fn an_owner_running_parent_does_not_widen_the_read() {
    if js_runner().is_none() {
        return;
    }
    let (ran, asked) = (Witness::default(), Asked::default());
    let mut parent = composing(VerbKind::Function, &[PLAN]);
    parent.runs_as_owner = true;
    parent.policy = Policy::default_for("alice");
    let b = reading(&asked).register_native_verb("zz:parent", parent, passes_on(PLAN));
    let site = host(ran.on(b));
    // Alice's catalog, which only she reads; the parent and the function it lends to are hers.
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    put(&site, "club/catalog", &alice, "owner", json!({"games": ["ada"]}));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    *asked.lock().unwrap() = ask("club/catalog", "games", "alice");
    let r = stock(&site.st, "GET", "/act/zz:parent", Some(&token("bob")), &[], None).await;
    assert_refused(&r);
    assert_eq!(ran.ran(), 0);
    let r = get(&site, "zz:parent").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"[["ada"]]"#), "the owner");
}

/// A preparation reads the store, not the writes a tree still holds.
#[tokio::test]
async fn a_write_the_tree_still_holds_is_not_read() {
    if js_runner().is_none() {
        return;
    }
    let (ran, asked) = (Witness::default(), Asked::default());
    let writes: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_value_at("club/catalog", "games", &json!(["held"]))?;
        ctx.compose(PLAN, Vec::new())
    });
    let mut s = composing(VerbKind::Action, &[PLAN]);
    s.granted_data = true;
    let b = reading(&asked).register_native_verb("zz/{id}:go", s, writes);
    let site = host_with(ran.on(b), Arc::new(MemStore::new()), |e| e.set_atomic_invocation(true));
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    put(&site, "club/catalog", &alice, "public", json!({"games": ["stored"]}));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    *asked.lock().unwrap() = ask("club/catalog", "games", "alice");
    let r = post(&site, "zz/x:go").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"[["stored"]]"#));
}

/// The read is the site's own: with the input left alone, the field names what the view read and not the catalog.
#[tokio::test]
async fn a_preparations_read_is_in_no_read_set() {
    if js_runner().is_none() {
        return;
    }
    let ran = Witness::default();
    let b = HostBuilder::new().register_site_prepare(PLAN, REV, |c: &mut PrepareCall<'_>| {
        c.read("club/catalog", "games", "alice").map(|_| Some(Preparation::accept(|_| true)))
    });
    let view: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.get_at("pub/1", "k")?;
        ctx.compose(PLAN, Vec::new())?;
        Ok(b"{}".to_vec())
    });
    let mut s = composing(VerbKind::Function, &[PLAN]);
    s.granted_data = true;
    s.produces = Some(crate::discovery::PRESENTATION_MEDIA_TYPE.to_string());
    let site = host(ran.on(b.register_native_verb("zz:view", s, view)));
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    put(&site, "pub/1", &alice, "public", json!({"k": "v"}));
    put(&site, "club/catalog", &alice, "public", json!({"games": ["ada"]}));
    js(&site, PLAN, ECHOES, JS_ECHO).await;
    let r = get(&site, "zz:view").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(ran.ran(), 1);
    assert_eq!(r.headers.get("restact-read-set").and_then(|v| v.to_str().ok()), Some("pub/1"));
}
