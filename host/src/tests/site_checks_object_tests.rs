//! Site checks on plain reads of stored objects: `GET`, `HEAD` and MCP `get_object`, judged as kind `Object` at
//! `<path>:get` (ADR-0221).
//!
//! cargo test -p restactd --lib site_checks_object
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;
use zeroize::Zeroizing;

use crate::compile_cache::sched::RequestDeadline;
use crate::policy::Subject;
use crate::principal_inflight::PrincipalInflight;
use crate::secrets::{SecretMeta, SecretsBackend};
use crate::site_checks::registry::{Served, SiteRegistry};
use crate::site_checks::{Hook, Scope, SiteKind, SiteResult, Skip};
use crate::store::{MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{VerbKind, WasmtimeExecutor};
use crate::{HostBuilder, Principal, PropAcl, PropScope, PropertyDef};

const MARKER: &str = "kumquat";
const OBJ: &str = "pets/fido";
const BARE: &str = r#"{"legs":4,"name":"plover"}"#;

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

fn refuse_marker(s: &Seen) -> bool {
    !s.holds(MARKER)
}

fn who(sub: &str) -> Principal {
    Principal { subject: Some(sub.into()), ..Default::default() }
}

fn members() -> Value {
    json!({"name": MARKER, "legs": 4})
}

fn attrs(members: Value, read: &str) -> crate::store::Attrs {
    let mut attrs: crate::store::Attrs = serde_json::from_value(members).expect("members");
    attrs.insert("$policy".into(), json!(json!({"read": [read], "write": ["owner"]}).to_string()));
    attrs
}

/// An object of alice's, read by `read`.
fn put_as(site: &Site, path: &str, read: &str, members: Value) {
    site.exec.object_put(path, &who("alice"), attrs(members, read), None).expect("put");
}

fn put(site: &Site, path: &str, members: Value) {
    put_as(site, path, "public", members);
}

/// Hosts on stores keyed alike give one object one entity tag, so their answers can be compared.
fn keyed() -> Arc<MemStore> {
    let store = Arc::new(MemStore::new());
    store.page_token_key(&[7; 32]).expect("page-token key");
    store
}

fn seeded(b: HostBuilder) -> Site {
    let site = host_on(b, keyed());
    put(&site, OBJ, members());
    site
}

/// One check over everything, asked about stored objects, on a host that holds [`OBJ`].
fn checked(log: &Log, accept: impl Fn(&Seen) -> bool + Send + Sync + 'static) -> Site {
    seeded(check_objects(HostBuilder::new(), Scope::under("/"), log, accept))
}

fn unchecked() -> Site {
    seeded(HostBuilder::new())
}

async fn read(site: &Site, path: &str, fields: &[(&str, &str)]) -> Resp {
    req(site, "GET", &format!("/act/{path}"), fields, None).await
}

async fn head(site: &Site, path: &str, fields: &[(&str, &str)]) -> Resp {
    req(site, "HEAD", &format!("/act/{path}"), fields, None).await
}

fn field(r: &Resp, name: header::HeaderName) -> Option<&str> {
    r.headers.get(name).and_then(|v| v.to_str().ok())
}

/// Whether a cache shared between callers may not keep the response.
fn private(r: &Resp) -> bool {
    r.headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .flat_map(|v| v.to_str().unwrap().split(','))
        .any(|d| matches!(d.trim(), "private" | "no-store"))
}

/// The header fields a check may not change.
fn rest(h: &HeaderMap) -> String {
    let mut h = h.clone();
    h.remove(header::CACHE_CONTROL);
    h.remove(header::VARY);
    format!("{h:?}")
}

#[track_caller]
fn assert_private(r: &Resp) {
    assert!(private(r), "{} may be kept by a shared cache: {:?}", r.status, r.headers);
}

#[track_caller]
fn assert_refused_read(r: &Resp) {
    assert_refused(r);
    assert_absent(r, MARKER);
    assert_eq!(field(r, header::ETAG), None, "a refused read has no entity tag");
    assert_private(r);
}

#[tokio::test]
async fn get_and_head_send_the_bytes_and_tag_of_an_unchecked_server_marked_private() {
    let log = Log::default();
    let (site, plain) = (checked(&log, accept), unchecked());
    let (got, want) = (read(&site, OBJ, &[]).await, read(&plain, OBJ, &[]).await);
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert!(field(&want, header::ETAG).is_some(), "the control has a tag");
    assert_eq!((&got.text, rest(&got.headers)), (&want.text, rest(&want.headers)));
    assert_private(&got);
    let (got, want) = (head(&site, OBJ, &[]).await, head(&plain, OBJ, &[]).await);
    assert_eq!((got.status, got.text.as_str(), rest(&got.headers)), (want.status, "", rest(&want.headers)));
    assert_private(&got);
    assert_eq!(log.count(), 2, "each read was judged");
}

#[tokio::test]
async fn the_hook_is_given_one_result_for_the_read() {
    let log = Log::default();
    let site = checked(&log, accept);
    let r = read(&site, OBJ, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let s = log.only();
    assert_eq!(s.kind, SiteKind::Object);
    assert_eq!(s.route, "pets/fido:get");
    assert_eq!(s.media_type, "application/json");
    assert_eq!(s.value, Some(members()));
    assert_eq!(s.bytes, r.text.as_bytes(), "the judged bytes are the sent bytes");
    assert_eq!(s.strings, Some(["legs", "name", MARKER].map(String::from).to_vec()));
    assert_eq!((s.code, s.message), (None, None));
    assert_eq!(s.caller.subject.as_deref(), Some("alice"));
    assert_eq!(head(&site, OBJ, &[]).await.status, StatusCode::OK);
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_refused_get_is_422_and_private() {
    let log = Log::default();
    let site = checked(&log, refuse);
    assert_refused_read(&read(&site, OBJ, &[]).await);
    assert_eq!(log.count(), 1);
    // The policy is metadata, which is no result.
    let r = read(&site, "pets/fido?meta=policy", &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_private(&r);
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn head_is_refused_without_a_body() {
    let log = Log::default();
    let site = checked(&log, refuse);
    let r = head(&site, OBJ, &[]).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, ""));
    assert_eq!(field(&r, header::CONTENT_TYPE), Some("application/problem+json"));
    assert_eq!(field(&r, header::ETAG), None);
    assert_private(&r);
    assert_absent(&r, MARKER);
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn a_refusal_comes_before_any_precondition_an_accepted_read_keeps_them() {
    let log = Log::default();
    let ok = Arc::new(AtomicBool::new(true));
    let now = ok.clone();
    let site = checked(&log, move |_| now.load(Ordering::SeqCst));
    let first = read(&site, OBJ, &[]).await;
    let tag = field(&first, header::ETAG).expect("a tag").to_string();
    let cases: [(&str, &str, u16); 3] =
        [("if-none-match", &tag, 304), ("if-none-match", "*", 304), ("if-match", "\"nope\"", 412)];
    ok.store(false, Ordering::SeqCst);
    for (name, value, _) in cases {
        assert_refused_read(&read(&site, OBJ, &[(name, value)]).await);
    }
    ok.store(true, Ordering::SeqCst);
    for (name, value, status) in cases {
        let r = read(&site, OBJ, &[(name, value)]).await;
        assert_eq!(r.status.as_u16(), status, "{name}: {value}: {}", r.text);
        assert_private(&r);
    }
    assert_eq!(log.count(), 7, "every read was judged");
}

/// The answer to `path` as `sub` is that of a host with no check, and no hook runs. A readable object is then
/// judged, so the check is known to be live.
async fn usual_answer(path: &str, sub: &str, status: StatusCode) {
    let build = |b: HostBuilder| {
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let site = host_on(b, store.clone());
        put(&site, OBJ, members());
        put_as(&site, "pets/hidden", "owner", members());
        let mut bad = attrs(members(), "public");
        bad.insert("$owner".into(), json!("alice"));
        bad.insert("$policy".into(), json!(r#"{"read":[42]}"#));
        store.put_attrs("pets/bad", &bad).expect("seed");
        store.fail_get_attrs("pets/broken");
        site
    };
    let log = Log::default();
    let site = build(check_objects(HostBuilder::new(), Scope::under("/"), &log, refuse));
    let plain = build(HostBuilder::new());
    let (uri, tok) = (format!("/act/{path}"), token(sub));
    let got = stock(&site.st, "GET", &uri, Some(&tok), &[], None).await;
    let want = stock(&plain.st, "GET", &uri, Some(&tok), &[], None).await;
    assert_eq!(got.status, status, "{}", got.text);
    assert_eq!((got.status, &got.text), (want.status, &want.text));
    assert_absent(&got, MARKER);
    assert_eq!(log.count(), 0);
    assert_refused_read(&read(&site, OBJ, &[]).await);
    assert_eq!(log.count(), 1, "the control: a readable object is judged");
}

#[tokio::test]
async fn no_object_is_404_and_the_check_is_not_called() {
    usual_answer("pets/none", "alice", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn a_caller_who_may_not_read_is_404_and_the_check_is_not_called() {
    usual_answer("pets/hidden", "bob", StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn a_store_that_fails_is_503_and_the_check_is_not_called() {
    usual_answer("pets/broken", "alice", StatusCode::SERVICE_UNAVAILABLE).await;
}

#[tokio::test]
async fn a_policy_that_cannot_be_parsed_keeps_its_answer_and_the_check_is_not_called() {
    usual_answer("pets/bad", "alice", StatusCode::SERVICE_UNAVAILABLE).await;
}

fn declared(name: &str, scope: PropScope, inherit: bool, read: Subject) -> PropertyDef {
    PropertyDef {
        name: name.into(),
        scope,
        final_: false,
        ty: None,
        default: None,
        inherit,
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    }
}

/// Alice's and bob's reads of `pets/fido`, under the declaration `diary` on `def`: the hook is given what each
/// would get, and no more.
async fn sees_what_the_caller_gets(def: &str, diary: PropertyDef, inherited: bool, alice: Value, bob: Value) {
    let log = Log::default();
    let build = |b: HostBuilder| {
        let mut decl = spec(VerbKind::Function);
        decl.data_properties = vec![diary.clone()];
        let store = Arc::new(MemStore::new());
        let site = host_on(b.register_native_verb(def, decl, answers("{}")), store.clone());
        // Seeded beside the declaration, where no write of the server's need put it.
        let mut parent = attrs(json!({"diary": MARKER}), "public");
        parent.insert("$owner".into(), json!("alice"));
        store.put_attrs("pets", &parent).expect("seed");
        let own = if inherited { json!({"name": "fido"}) } else { json!({"name": "fido", "diary": MARKER}) };
        let mut own = attrs(own, "public");
        own.insert("$owner".into(), json!("alice"));
        store.put_attrs(OBJ, &own).expect("seed");
        site
    };
    let site = build(check_objects(HostBuilder::new(), Scope::under("/"), &log, refuse_marker));
    let plain = build(HostBuilder::new());
    for (sub, want) in [("alice", alice), ("bob", bob)] {
        let (uri, tok) = (format!("/act/{OBJ}"), token(sub));
        let control = stock(&plain.st, "GET", &uri, Some(&tok), &[], None).await;
        assert_eq!(control.json, want, "the control: {sub}");
        let got = stock(&site.st, "GET", &uri, Some(&tok), &[], None).await;
        assert!(log.count() > 0, "{sub}: the read was not judged");
        let last = log.last();
        assert_eq!((&last.value, last.bytes.as_slice()), (&Some(want), control.text.as_bytes()), "{sub}");
        if control.text.contains(MARKER) {
            assert_refused_read(&got);
        } else {
            assert_eq!((got.status, &got.text), (StatusCode::OK, &control.text), "{sub}");
        }
    }
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_member_only_the_owner_may_read() {
    let diary = declared("diary", PropScope::Instance, false, Subject::Owner);
    let (alice, bob) = (json!({"name": "fido", "diary": MARKER}), json!({"name": "fido"}));
    sees_what_the_caller_gets("pets/fido:decl", diary, false, alice, bob).await;
}

#[tokio::test]
async fn a_member_inherited_from_an_ancestor_that_only_the_owner_may_read() {
    let diary = declared("diary", PropScope::Instance, true, Subject::Owner);
    let (alice, bob) = (json!({"name": "fido", "diary": MARKER}), json!({"name": "fido"}));
    sees_what_the_caller_gets("pets:decl", diary, true, alice, bob).await;
}

#[tokio::test]
async fn a_shared_member() {
    let diary = declared("diary", PropScope::Shared, false, Subject::Public);
    let none = json!({"name": "fido"});
    sees_what_the_caller_gets("pets/fido:decl", diary, false, none.clone(), none).await;
}

/// Returns `Err` or panics, with text no caller may see.
fn failing(log: &Log, panics: bool) -> Hook {
    let log = log.clone();
    Hook::new(move |r: &SiteResult<'_>| -> Result<bool, String> {
        log.record(r);
        assert!(!panics, "boom-kingfisher");
        Err("boom-kingfisher".to_string())
    })
    .skip(JUDGES_OBJECTS)
}

#[tokio::test]
async fn a_check_that_fails_is_500_internal_with_one_log_line() {
    for panics in [false, true] {
        let log = Log::default();
        let b = HostBuilder::new().register_site_check(Scope::under("pets"), REV, failing(&log, panics));
        let site = seeded(b);
        let capture = CaptureLayer::default();
        let r = {
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
            read(&site, OBJ, &[]).await
        };
        assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
        assert_absent(&r, "boom-kingfisher");
        assert_absent(&r, MARKER);
        assert_eq!(field(&r, header::ETAG), None);
        assert_private(&r);
        assert_eq!(log.count(), 1);
        let lines: Vec<String> =
            capture.events().iter().map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" ")).collect();
        let ours: Vec<&String> = lines.iter().filter(|l| l.contains(REV)).collect();
        assert_eq!(ours.len(), 1, "panics={panics}: {lines:?}");
        assert!(ours[0].contains("under") && ours[0].contains("failed"), "{}", ours[0]);
        assert!(!ours[0].contains(MARKER), "{}", ours[0]);
    }
}

/// A check that records, and answers only after its deadline while `late` is set.
fn lagging(log: &Log, late: Arc<AtomicBool>) -> Hook {
    log.object_hook(move |s| {
        if late.load(Ordering::SeqCst) {
            outwait(s.deadline);
        }
        true
    })
}

/// A request that ends `within` from now, as the server's timeout layer marks it.
async fn read_within(site: &Site, within: Duration) -> Resp {
    let mut request = Request::builder()
        .uri(format!("/act/{OBJ}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(RequestDeadline(Instant::now() + within));
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), request).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

#[track_caller]
fn assert_late(r: &Resp) {
    assert_problem(r, StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
    assert_absent(r, MARKER);
    assert_eq!(field(r, header::ETAG), None);
    assert_private(r);
}

#[tokio::test]
async fn a_check_that_hangs_is_504_at_2000_ms() {
    let (log, late) = (Log::default(), Arc::new(AtomicBool::new(false)));
    let site = seeded(HostBuilder::new().register_site_check(Scope::under("/"), REV, lagging(&log, late.clone())));
    assert_eq!(read(&site, OBJ, &[]).await.status, StatusCode::OK, "in time");
    let left = log.only().time_left;
    assert!(left > Duration::from_millis(1500) && left <= Duration::from_millis(2000), "{left:?}");
    late.store(true, Ordering::SeqCst);
    assert_late(&read(&site, OBJ, &[]).await);
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_check_that_hangs_is_504_at_the_request_deadline() {
    let (log, late) = (Log::default(), Arc::new(AtomicBool::new(false)));
    let site = seeded(HostBuilder::new().register_site_check(Scope::under("/"), REV, lagging(&log, late.clone())));
    let within = Duration::from_millis(1000);
    assert_eq!(read_within(&site, within).await.status, StatusCode::OK, "in time");
    let left = log.only().time_left;
    assert!(left <= within, "{left:?}");
    late.store(true, Ordering::SeqCst);
    assert_late(&read_within(&site, within).await);
    assert_eq!(log.count(), 2);
}

/// The hook ran once, on the object, and refused the read.
async fn covers(scope: Scope) {
    let log = Log::default();
    let site = seeded(check_objects(HostBuilder::new(), scope, &log, refuse));
    assert_refused_read(&read(&site, OBJ, &[]).await);
    let s = log.only();
    assert_eq!((s.kind, s.route.as_str()), (SiteKind::Object, "pets/fido:get"));
}

#[tokio::test]
async fn which_scopes_cover_a_read() {
    for scope in [
        Scope::under("/"),
        Scope::under("pets"),
        Scope::under("pets/fido"),
        Scope::route("pets:get"),
        Scope::route("pets/fido:get"),
        Scope::route(":get"),
    ] {
        covers(scope).await;
    }
}

#[tokio::test]
async fn which_scopes_do_not_cover_a_read() {
    for (scope, control) in [(Scope::route("pets:pick"), "pets:pick"), (Scope::under("pet"), "pet:pick")] {
        let log = Log::default();
        let b = check_objects(HostBuilder::new(), scope, &log, refuse).register_native_verb(
            control,
            spec(VerbKind::Function),
            answers("1"),
        );
        let site = seeded(b);
        let r = read(&site, OBJ, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{control}: {}", r.text);
        let plain = read(&unchecked(), OBJ, &[]).await;
        assert_eq!(rest(&r.headers), rest(&plain.headers));
        assert_eq!(field(&r, header::CACHE_CONTROL), field(&plain, header::CACHE_CONTROL), "{control}");
        assert_eq!(log.count(), 0, "{control}");
        assert_refused(&get(&site, control).await);
        assert_eq!(log.count(), 1, "{control}: the control");
    }
}

async fn deploy_js(site: &Site, route: &str) {
    js(site, route, "kind=function", r#"function invoke(i){ return "1"; }"#).await;
}

#[tokio::test]
async fn a_list_route_does_not_cover_a_read_that_storage_answers() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = seeded(check_objects(HostBuilder::new(), Scope::route("pets:list"), &log, refuse));
    let r = read(&site, OBJ, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // The address is still a covered one, so what `Cache-Control` says is not this test's.
    assert_eq!(log.count(), 0);
    deploy_js(&site, "pets/fido:list").await;
    assert_refused(&read(&site, OBJ, &[]).await);
    assert_eq!(log.count(), 1, "the control");
}

fn skipping_objects(log: &Log) -> Hook {
    let log = log.clone();
    Hook::new(move |r: &SiteResult<'_>| {
        log.record(r);
        false
    })
    .skip(UNSERVED)
}

#[tokio::test]
async fn alone_the_object_is_not_judged_and_the_answer_is_still_private() {
    let log = Log::default();
    let b = HostBuilder::new()
        .register_site_check(Scope::under("/"), REV, skipping_objects(&log))
        .register_native_verb("pets/fido:pick", spec(VerbKind::Function), answers("1"));
    let site = host(b);
    put(&site, OBJ, json!({"name": "plover", "legs": 4}));
    let r = read(&site, OBJ, &[]).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, BARE));
    assert_eq!(log.count(), 0);
    assert_private(&r);
    assert_refused(&get(&site, "pets/fido:pick").await);
    assert_eq!(log.count(), 1, "the control");
}

#[tokio::test]
async fn beside_a_check_that_does_not_skip_it_that_one_judges() {
    let (skipped, judged) = (Log::default(), Log::default());
    let b = HostBuilder::new().register_site_check(Scope::under("/"), REV, skipping_objects(&skipped));
    let site = seeded(check_objects(b, Scope::under("pets"), &judged, refuse));
    assert_refused_read(&read(&site, OBJ, &[]).await);
    assert_eq!((skipped.count(), judged.count()), (0, 1));
}

fn kinds(log: &Log) -> Vec<(SiteKind, String)> {
    log.all().into_iter().map(|s| (s.kind, s.route)).collect()
}

#[tokio::test]
async fn the_same_read_is_judged_as_an_object_or_as_the_accessors_answer_while_one_is_stored() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = checked(&log, accept);
    let route = || "pets/fido:get".to_string();
    let mut want = vec![(SiteKind::Object, route())];
    assert_eq!(read(&site, OBJ, &[]).await.status, StatusCode::OK);
    assert_eq!(kinds(&log), want);

    deploy_js(&site, "pets/fido:get").await;
    assert_eq!(read(&site, OBJ, &[]).await.text, "1");
    want.push((SiteKind::Function, route()));
    assert_eq!(kinds(&log), want);

    let r = req(&site, "DELETE", "/act/pets/fido:get/code", &[], None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
    assert_eq!(read(&site, OBJ, &[]).await.status, StatusCode::OK);
    want.push((SiteKind::Object, route()));
    assert_eq!(kinds(&log), want);
}

#[tokio::test]
async fn an_accessors_own_cache_control_stays_as_it_was() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let (site, plain) = (checked(&log, accept), unchecked());
    let src = "function handle(i){ response.setHeader('Cache-Control', 'no-store'); return {body: 'x'}; }";
    for s in [&site, &plain] {
        js(s, "pets/fido:get", "kind=function&http=true&redirects=none", src).await;
    }
    let (got, want) = (read(&site, OBJ, &[]).await, read(&plain, OBJ, &[]).await);
    assert_eq!((got.status, got.text.as_str()), (StatusCode::OK, "x"), "{}", got.text);
    let cache = field(&want, header::CACHE_CONTROL).expect("the control sets one");
    assert!(cache.contains("no-store"), "{cache}");
    assert_eq!(field(&got, header::CACHE_CONTROL), Some(cache));
}

#[tokio::test]
async fn a_list_accessor_that_answers_a_bare_read_is_judged_once_under_a_get_route() {
    let log = Log::default();
    let b = check_objects(HostBuilder::new(), Scope::route("pets:get"), &log, accept).register_native_verb(
        "pets/fido:list",
        spec(VerbKind::Function),
        answers("1"),
    );
    let site = seeded(b);
    let r = read(&site, OBJ, &[]).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "1"));
    assert_eq!(kinds(&log), [(SiteKind::Function, "pets/fido:list".to_string())]);
}

/// The `result` of a `get_object` call, on a request that ends `within` from now if that is given.
pub(super) async fn tool(site: &Site, within: Option<Duration>) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "get_object", "arguments": {"path": OBJ}}});
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(within) = within {
        request.extensions_mut().insert(RequestDeadline(Instant::now() + within));
    }
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let message: Value = serde_json::from_slice(&bytes).expect("a JSON-RPC answer");
    message["result"].clone()
}

#[tokio::test]
async fn an_accepted_object_is_the_tool_answer_of_an_unchecked_server() {
    let log = Log::default();
    let (site, plain) = (checked(&log, accept), unchecked());
    let got = tool(&site, None).await;
    assert_eq!(got["isError"], false, "{got}");
    assert_eq!(got, tool(&plain, None).await);
    assert_eq!(log.only().kind, SiteKind::Object);
}

#[track_caller]
fn assert_tool_error(out: &Value, status: u16, code: &str, detail: &str) {
    assert_eq!(out["isError"], true, "{out}");
    assert!(!out.to_string().contains(MARKER), "{out}");
    let p = &out["structuredContent"];
    assert_eq!(
        (&p["status"], &p["restact_code"], &p["detail"]),
        (&json!(status), &json!(code), &json!(detail)),
        "{out}"
    );
}

#[tokio::test]
async fn a_refused_object_is_a_tool_error() {
    let log = Log::default();
    let site = checked(&log, refuse);
    assert_tool_error(&tool(&site, None).await, 422, "result-refused", REFUSED);
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn a_late_check_is_a_tool_error_with_timeout() {
    let (log, late) = (Log::default(), Arc::new(AtomicBool::new(true)));
    let site = seeded(HostBuilder::new().register_site_check(Scope::under("/"), REV, lagging(&log, late)));
    assert_tool_error(&tool(&site, None).await, 504, "timeout", TIMED_OUT);
    let left = log.only().time_left;
    assert!(left > Duration::from_millis(1500) && left <= Duration::from_millis(2000), "{left:?}");
}

#[tokio::test]
async fn the_tool_read_ends_with_the_requests_deadline() {
    let (log, late) = (Log::default(), Arc::new(AtomicBool::new(true)));
    let site = seeded(HostBuilder::new().register_site_check(Scope::under("/"), REV, lagging(&log, late)));
    let within = Duration::from_millis(1000);
    assert_tool_error(&tool(&site, Some(within)).await, 504, "timeout", TIMED_OUT);
    let left = log.only().time_left;
    assert!(left <= within, "{left:?}");
}

const SEALED: &str = "sealed-wagtail-fixture";

#[derive(Default)]
struct Vault(Mutex<HashMap<String, Vec<u8>>>);

impl Vault {
    fn meta_now() -> SecretMeta {
        SecretMeta { version: 1, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 }
    }
}

impl SecretsBackend for Vault {
    fn put(&self, key: &str, value: &[u8]) -> io::Result<SecretMeta> {
        self.0.lock().unwrap().insert(key.to_string(), value.to_vec());
        Ok(Self::meta_now())
    }
    fn meta(&self, key: &str) -> io::Result<Option<SecretMeta>> {
        Ok(self.0.lock().unwrap().contains_key(key).then(Self::meta_now))
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
    fn resolve(&self, key: &str, _version: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(self.0.lock().unwrap().get(key).map(|v| Zeroizing::new(v.clone())))
    }
    fn ping(&self) -> io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "vault (site check tests)"
    }
}

const MOUNT: &str = "vault/{id}";

fn with_vault(b: HostBuilder, store: Arc<MemStore>) -> (Site, Arc<Vault>) {
    let vault = Arc::new(Vault::default());
    let (engine, state) = (vault.clone(), vault.clone());
    let site = host_tuned(
        b,
        store,
        |e: &mut WasmtimeExecutor| {
            e.set_secrets_mount_pattern(Some(MOUNT.into()));
            e.set_secrets_backend(engine);
        },
        |st| {
            st.secrets_mount = Some(MOUNT.into());
            st.secrets_backend = Some(state);
        },
    );
    (site, vault)
}

/// No message here prints what the hook saw: it would print the secret a failure had leaked.
#[tokio::test]
async fn an_object_under_a_secrets_mount_is_judged_and_the_secret_is_in_nothing_the_hook_is_given() {
    let log = Log::default();
    let ok = Arc::new(AtomicBool::new(true));
    let now = ok.clone();
    let store = Arc::new(MemStore::new());
    let b = check_objects(HostBuilder::new(), Scope::under("/"), &log, move |_| now.load(Ordering::SeqCst));
    let (site, vault) = with_vault(b, store.clone());
    let r = req(&site, "PUT", "/act/vault/db", &[], Some(json!({"note": "n"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let (status, text) =
        crate::tests::test_support::put_secret(&site.st, Some(&token("alice")), "vault/db", SEALED).await;
    assert!(status.is_success(), "seal: {status}");
    assert!(!text.to_string().contains(SEALED), "the seal answer holds the secret");
    assert!(vault.0.lock().unwrap().values().any(|v| v == SEALED.as_bytes()), "the secret is stored");
    // A value stored on the record itself is hidden too.
    let mut old = attrs(json!({"value": SEALED, "version": "v1"}), "public");
    old.insert("$owner".into(), json!("alice"));
    store.put_attrs("vault/old", &old).expect("seed");
    for (n, path) in ["vault/db", "vault/old"].into_iter().enumerate() {
        ok.store(true, Ordering::SeqCst);
        let r = read(&site, path, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.status);
        assert_eq!(log.count(), 2 * n + 1, "{path}: judged once");
        let seen = log.last();
        assert_eq!(seen.kind, SiteKind::Object, "{path}");
        let strings = seen.strings.clone().unwrap_or_default();
        assert!(strings.iter().any(|s| s == "version"), "{path}: the other members are judged");
        assert!(!seen.holds(SEALED), "{path}: the judged bytes hold the secret");
        assert!(!format!("{:?}{strings:?}{:?}", seen.value, seen.caller).contains(SEALED), "{path}: the hook saw it");
        ok.store(false, Ordering::SeqCst);
        let r = read(&site, path, &[]).await;
        assert!(!r.text.contains(SEALED), "{path}: the refusal holds the secret");
        assert_refused(&r);
    }
}

/// Holds the first call until it is released. Later calls pass.
fn gated(log: &Log) -> (Hook, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, entries) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let gate = Mutex::new(Some((entered, released)));
    let hook = log.object_hook(move |_| {
        let first = gate.lock().unwrap().take();
        if let Some((entered, released)) = first {
            entered.send(()).expect("the test is waiting");
            // Ended by the release, or by the test's end.
            let _ = released.recv_timeout(Duration::from_secs(30));
        }
        true
    });
    (hook, entries, release)
}

/// Waits until the held read is inside its check, and fails if it answered without one.
async fn entered(entries: &mpsc::Receiver<()>, read: &tokio::task::JoinHandle<Resp>) {
    let end = Instant::now() + Duration::from_secs(20);
    while entries.try_recv().is_err() {
        assert!(!read.is_finished(), "the read answered without calling the check");
        assert!(Instant::now() < end, "the check was never called");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn spawn_read(site: &Site) -> tokio::task::JoinHandle<Resp> {
    let (st, tok) = (site.st.clone(), token("alice"));
    tokio::spawn(async move { stock(&st, "GET", &format!("/act/{OBJ}"), Some(&tok), &[], None).await })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_judged_bytes_are_sent_when_the_object_changes_while_a_check_runs() {
    let log = Log::default();
    let (hook, entries, release) = gated(&log);
    let site = seeded(HostBuilder::new().register_site_check(Scope::under("/"), REV, hook));
    let held = spawn_read(&site);
    entered(&entries, &held).await;
    put(&site, OBJ, json!({"name": "wren", "legs": 2}));
    release.send(()).expect("the check is held");
    let old = held.await.unwrap();
    assert_eq!(old.status, StatusCode::OK, "{}", old.text);
    assert_eq!(old.json, members(), "the object as judged");
    assert_eq!(log.only().bytes, old.text.as_bytes());
    let new = read(&site, OBJ, &[]).await;
    assert_eq!(new.json, json!({"name": "wren", "legs": 2}), "the control: the object did change");
    assert_ne!(field(&old, header::ETAG), field(&new, header::ETAG));
    // The old body keeps the old tag, so a client cannot take it for the new one.
    assert_eq!(field(&old, header::ETAG), field(&read(&unchecked(), OBJ, &[]).await, header::ETAG));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_judged_read_holds_and_returns_its_slot() {
    let log = Log::default();
    let (hook, entries, release) = gated(&log);
    let b = HostBuilder::new().register_site_check(Scope::under("/"), REV, hook);
    let site = host_tuned(
        b,
        Arc::new(MemStore::new()),
        |_| {},
        |st| {
            st.principal_inflight = Arc::new(PrincipalInflight::new(Some(1), Some(1)));
        },
    );
    put(&site, OBJ, members());
    let held = spawn_read(&site);
    entered(&entries, &held).await;
    let second = read(&site, OBJ, &[]).await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS, "{}", second.text);
    assert_eq!(second.json["restact_code"], "quota", "{}", second.text);
    assert_eq!(log.count(), 1, "a refused caller reaches no hook");
    release.send(()).expect("the check is held");
    assert_eq!(held.await.unwrap().status, StatusCode::OK);
    assert_eq!(read(&site, OBJ, &[]).await.status, StatusCode::OK, "the slot came back");
}

#[tokio::test]
async fn an_object_over_a_functions_cap_is_judged_and_sent() {
    let log = Log::default();
    let store = Arc::new(MemStore::new());
    let b = check_objects(HostBuilder::new(), Scope::under("/"), &log, accept);
    let site = host_on(b, store.clone());
    // No write of the server's stores more than 1 MiB of members; the store itself takes this.
    let big = "x".repeat(crate::MAX_REQUEST_BODY_BYTES + 1);
    let mut stored = attrs(json!({ "big": big }), "public");
    stored.insert("$owner".into(), json!("alice"));
    store.put_attrs(OBJ, &stored).expect("seed");
    let r = read(&site, OBJ, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json["detail"]);
    assert_eq!(r.text.len(), big.len() + r#"{"big":""}"#.len());
    assert_eq!(log.count(), 1);
    assert_eq!(log.last().bytes.len(), r.text.len());
}

fn nested(levels: usize) -> Value {
    (0..levels).fold(json!(1), |v, _| json!([v]))
}

#[tokio::test]
async fn a_member_of_64_levels_is_refused_without_calling_the_check() {
    let log = Log::default();
    let site = host(check_objects(HostBuilder::new(), Scope::under("/"), &log, accept));
    // The object is one level, so 64 more make 65.
    put(&site, OBJ, json!({ "m": nested(64) }));
    assert_refused_read(&read(&site, OBJ, &[]).await);
    assert_eq!(log.count(), 0);
    put(&site, "pets/rex", json!({ "m": nested(63) }));
    assert_eq!(read(&site, "pets/rex", &[]).await.status, StatusCode::OK);
    assert_eq!(log.count(), 1, "the control");
}

/// No stored member can hold one, so no read has one to judge.
#[tokio::test]
async fn an_unpaired_surrogate_cannot_be_stored_by_put() {
    let site = host(HostBuilder::new());
    let body = r#"{"m":"~ud800"}"#.replace('~', "\\");
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/act/{OBJ}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let problem: Value = serde_json::from_slice(&bytes).expect("a problem body");
    assert_eq!(problem["restact_code"], "invalid-input", "{problem}");
    assert_eq!(read(&site, OBJ, &[]).await.status, StatusCode::NOT_FOUND, "nothing was stored");
}

#[tokio::test]
async fn an_integer_past_2_53_is_accepted_and_sent_unchanged() {
    const BIG: u64 = 9_007_199_254_740_993;
    let log = Log::default();
    let build = |b: HostBuilder| {
        let store = Arc::new(MemStore::new());
        let site = host_on(b, store.clone());
        // A `PUT` refuses the number, so only the store can hold it.
        let mut stored = attrs(json!({ "n": BIG }), "public");
        stored.insert("$owner".into(), json!("alice"));
        store.put_attrs(OBJ, &stored).expect("seed");
        site
    };
    let site = build(check_objects(HostBuilder::new(), Scope::under("/"), &log, accept));
    let got = read(&site, OBJ, &[]).await;
    let want = read(&build(HostBuilder::new()), OBJ, &[]).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(got.text, want.text);
    assert!(got.text.contains(&BIG.to_string()), "{}", got.text);
    assert_eq!(log.only().value, Some(json!({ "n": BIG })));
}

#[tokio::test]
async fn a_function_that_reads_an_object_is_judged_on_its_own_answer() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let ok = Arc::new(AtomicBool::new(true));
    let now = ok.clone();
    let site = checked(&log, move |s| s.kind == SiteKind::Function && now.load(Ordering::SeqCst));
    js(
        &site,
        "z:v",
        "kind=function",
        r#"function invoke(i){ return JSON.stringify(obj.getAt("pets/fido", "name")); }"#,
    )
    .await;
    let r = get(&site, "z:v").await;
    assert_eq!(r.status, StatusCode::OK, "{}: the hook saw {:?}", r.text, kinds(&log));
    assert!(r.text.contains(MARKER), "the read succeeded: {}", r.text);
    assert_eq!(kinds(&log), [(SiteKind::Function, "z:v".to_string())]);
    ok.store(false, Ordering::SeqCst);
    assert_refused(&get(&site, "z:v").await);
}

#[test]
fn the_host_starts_when_no_check_names_objects() {
    let served = Served { process_isolation: false };
    for scope in [Scope::under("/"), Scope::route("pets:get")] {
        let hook =
            Hook::new(|_: &SiteResult<'_>| true).skip([Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events]);
        let b = HostBuilder::new().register_site_check(scope, REV, hook);
        assert!(matches!(SiteRegistry::build(&b.site_checks, served), Ok(Some(_))));
    }
}

#[tokio::test]
async fn an_uncovered_stored_read_is_header_for_header_that_of_an_unchecked_server() {
    let log = Log::default();
    let (site, plain) = (seeded(check_objects(HostBuilder::new(), Scope::under("toys"), &log, refuse)), unchecked());
    let tag = field(&read(&plain, OBJ, &[]).await, header::ETAG).expect("a tag").to_string();
    for (method, fields) in [
        ("GET", vec![]),
        ("HEAD", vec![]),
        ("GET", vec![("if-none-match", tag.as_str())]),
        ("GET", vec![("if-match", "\"nope\"")]),
    ] {
        let uri = format!("/act/{OBJ}");
        let a = req(&site, method, &uri, &fields, None).await;
        let b = req(&plain, method, &uri, &fields, None).await;
        assert_eq!((a.status, &a.text), (b.status, &b.text), "{method} {fields:?}");
        assert_eq!(format!("{:?}", a.headers), format!("{:?}", b.headers), "{method} {fields:?}");
    }
    assert_eq!(log.count(), 0);
}

/// The write is acknowledged and nothing of the object is sent.
#[track_caller]
fn assert_bare(r: &Resp, status: StatusCode) {
    assert_eq!((r.status, r.text.as_str()), (status, ""));
    assert_eq!(field(r, header::CONTENT_TYPE), None);
    assert_eq!(field(r, header::ETAG), None);
    assert_absent(r, MARKER);
    assert_private(r);
}

async fn write_to(site: &Site, path: &str, fields: &[(&str, &str)], body: Value) -> Resp {
    req(site, "PUT", &format!("/act/{path}"), fields, Some(body)).await
}

#[tokio::test]
async fn a_put_calls_no_hook_and_sends_no_representation() {
    let log = Log::default();
    let site = checked(&log, refuse);
    let new = "pets/rex";
    assert_bare(&write_to(&site, new, &[], json!({"name": MARKER})).await, StatusCode::CREATED);
    assert_bare(&write_to(&site, new, &[], json!({"legs": 3})).await, StatusCode::NO_CONTENT);
    let policy = json!({"$policy": {"read": ["public"]}});
    assert_bare(&write_to(&site, new, &[], policy).await, StatusCode::NO_CONTENT);
    let r = write_to(&site, new, &[("if-match", "\"nope\"")], json!({"legs": 2})).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    assert_private(&r);
    assert_eq!(log.count(), 0, "no write is judged");
    assert_refused_read(&read(&site, new, &[]).await);
    assert_eq!(log.count(), 1, "the control");
}

#[tokio::test]
async fn a_conditional_put_compares_the_stored_tag_and_calls_no_hook() {
    let log = Log::default();
    let ok = Arc::new(AtomicBool::new(true));
    let now = ok.clone();
    let site = checked(&log, move |_| now.load(Ordering::SeqCst));
    let tag = field(&read(&site, OBJ, &[]).await, header::ETAG).expect("a tag").to_string();
    ok.store(false, Ordering::SeqCst);
    assert_bare(&write_to(&site, OBJ, &[("if-match", &tag)], json!({"legs": 3})).await, StatusCode::NO_CONTENT);
    let r = write_to(&site, OBJ, &[("if-match", "\"nope\"")], json!({"legs": 2})).await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.text);
    assert_eq!(log.count(), 1, "only the read was judged");
    assert_refused_read(&read(&site, OBJ, &[]).await);
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn seal_and_delete_call_no_hook() {
    let log = Log::default();
    let b = check_objects(HostBuilder::new(), Scope::under("/"), &log, refuse);
    let (site, _) = with_vault(b, Arc::new(MemStore::new()));
    put(&site, OBJ, members());
    assert_eq!(write_to(&site, "vault/db", &[], json!({"note": "n"})).await.status, StatusCode::CREATED);
    let (status, _) = crate::tests::test_support::put_secret(&site.st, Some(&token("alice")), "vault/db", SEALED).await;
    assert!(status.is_success(), "seal: {status}");
    let r = req(&site, "DELETE", &format!("/act/{OBJ}"), &[], None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
    assert_absent(&r, MARKER);
    assert_eq!(log.count(), 0);
    assert_refused(&read(&site, "vault/db", &[]).await);
    assert_eq!(log.count(), 1, "the control");
}

/// An accepted object is read with its body and tag; the write itself answers none.
#[tokio::test]
async fn an_accepted_object_is_written_and_read_with_its_body_and_tag() {
    let log = Log::default();
    let site = host(check_objects(HostBuilder::new(), Scope::under("notes"), &log, refuse_marker));
    assert_bare(&write_to(&site, "notes/one", &[], json!({"text": "a heron"})).await, StatusCode::CREATED);
    let got = read(&site, "notes/one", &[]).await;
    assert_eq!((got.status, got.text.as_str()), (StatusCode::OK, r#"{"text":"a heron"}"#));
    let tag = field(&got, header::ETAG).expect("a tag").to_string();
    assert_private(&got);
    let h = head(&site, "notes/one", &[]).await;
    assert_eq!((h.status, field(&h, header::ETAG)), (StatusCode::OK, Some(tag.as_str())));
    let same = read(&site, "notes/one", &[("if-none-match", &tag)]).await;
    assert_eq!(same.status, StatusCode::NOT_MODIFIED, "{}", same.text);
    assert_private(&same);
    assert_bare(&write_to(&site, "notes/one", &[], json!({"text": "a wren"})).await, StatusCode::NO_CONTENT);
    assert_eq!(read(&site, "notes/one", &[]).await.text, r#"{"text":"a wren"}"#);
    assert_eq!(log.count(), 4, "every read was judged, and no write");
}

#[tokio::test]
async fn a_refused_object_is_stored_answered_with_nothing_and_refused_to_a_reader() {
    let log = Log::default();
    let site = host(check_objects(HostBuilder::new(), Scope::under("notes"), &log, refuse_marker));
    for status in [StatusCode::CREATED, StatusCode::NO_CONTENT] {
        assert_bare(&write_to(&site, "notes/two", &[], json!({"text": MARKER})).await, status);
    }
    assert_refused_read(&read(&site, "notes/two", &[]).await);
    let r = head(&site, "notes/two", &[]).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, ""));
    assert_eq!(field(&r, header::ETAG), None);
    assert_refused_read(&read(&site, "notes/two", &[("if-none-match", "*")]).await);
    assert_eq!(log.count(), 3);
}

pub(super) async fn put_bytes(site: &Site, path: &str, media: &str, bytes: &[u8]) {
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/act/{path}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, media)
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), request).await.unwrap();
    assert!(resp.status().is_success(), "put {path}: {}", resp.status());
}

#[tokio::test]
async fn a_covered_binary_read_is_judged_with_its_stored_type() {
    let cells: [(&str, &str, &[u8]); 2] =
        [("pets/png", "image/png", b"\x89PNG\r\n\x1a\n\xff"), ("pets/txt", "text/plain", br#"{"a":1}"#)];
    for (path, media, bytes) in cells {
        let log = Log::default();
        let ok = Arc::new(AtomicBool::new(true));
        let now = ok.clone();
        let site =
            host(check_objects(HostBuilder::new(), Scope::under("pets"), &log, move |_| now.load(Ordering::SeqCst)));
        put_bytes(&site, path, media, bytes).await;
        let r = read(&site, path, &[]).await;
        assert_eq!((r.status, field(&r, header::CONTENT_TYPE)), (StatusCode::OK, Some(media)), "{path}");
        let tag = field(&r, header::ETAG).expect("a tag").to_string();
        let s = log.only();
        assert_eq!(s.kind, SiteKind::Object, "{path}");
        assert_eq!(s.route, format!("{path}:get"));
        assert_eq!((s.bytes.as_slice(), s.media_type.as_str()), (bytes, media));
        assert_eq!(s.value, None, "{path}: not a JSON type");
        ok.store(false, Ordering::SeqCst);
        let r = read(&site, path, &[("if-none-match", &tag)]).await;
        assert_refused(&r);
        assert_eq!(field(&r, header::ETAG), None, "{path}");
        assert_eq!(field(&r, header::CONTENT_DISPOSITION), None, "{path}");
        assert_private(&r);
    }
}

#[tokio::test]
async fn a_covered_binary_read_is_revalidated() {
    let log = Log::default();
    let site = host(check_objects(HostBuilder::new(), Scope::under("pets"), &log, accept));
    put_bytes(&site, "pets/png", "image/png", b"png").await;
    put_bytes(&site, "toys/png", "image/png", b"png").await;
    let covered = read(&site, "pets/png", &[]).await;
    assert_eq!(field(&covered, header::CACHE_CONTROL), Some("private, no-cache"));
    let tag = field(&covered, header::ETAG).expect("a tag").to_string();
    let again = read(&site, "pets/png", &[("if-none-match", &tag)]).await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert_eq!(field(&again, header::CACHE_CONTROL), Some("private, no-cache"));
    let plain = read(&site, "toys/png", &[]).await;
    assert_eq!(field(&plain, header::CACHE_CONTROL), Some("private, max-age=3600"), "an uncovered one is as before");
    assert_eq!(log.count(), 2, "both covered reads were judged");
}

/// What decides is whether a rule covers `<path>:get`, not whether a check judged the read.
#[tokio::test]
async fn an_unjudged_binary_read_is_revalidated_only_where_get_is_covered() {
    let log = Log::default();
    let skipped = HostBuilder::new().register_site_check(Scope::under("pets"), REV, skipping_objects(&log));
    let listed = check_objects(HostBuilder::new(), Scope::route("pets:list"), &log, refuse);
    for (b, cache) in [(skipped, "private, no-cache"), (listed, "private, max-age=3600")] {
        let site = host(b);
        put_bytes(&site, "pets/png", "image/png", b"png").await;
        let r = read(&site, "pets/png", &[]).await;
        assert_eq!((r.status, field(&r, header::CACHE_CONTROL)), (StatusCode::OK, Some(cache)));
    }
    assert_eq!(log.count(), 0);
}

#[tokio::test]
async fn with_accessors_off_the_stored_object_is_judged_and_not_the_accessors_answer() {
    for (on, kind) in [(true, SiteKind::Function), (false, SiteKind::Object)] {
        let log = Log::default();
        let b = check_objects(HostBuilder::new(), Scope::under("/"), &log, accept).register_native_verb(
            "pets/fido:get",
            spec(VerbKind::Function),
            answers("1"),
        );
        let site = host_tuned(b, Arc::new(MemStore::new()), |_| {}, |st| st.accessor_dispatch = on);
        put(&site, OBJ, members());
        let r = read(&site, OBJ, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.json, if on { json!(1) } else { members() }, "accessors on: {on}");
        assert_eq!(kinds(&log), [(kind, "pets/fido:get".to_string())]);
    }
}
