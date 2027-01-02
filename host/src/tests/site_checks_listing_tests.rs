//! Site checks on the values `GET /act` returns or filters on, and preparations on `:get` (ADR-0221).
//!
//! Each test lists on an unchecked host first, so a fixture that is wrong fails before any check is involved.
//!
//! cargo test -p restactd --lib site_checks_listing
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

use crate::compile_cache::sched::RequestDeadline;
use crate::policy::Subject;
use crate::site_checks::{Hook, Preparation, PrepareCall, Scope, SiteKind, SiteResult, Skip};
use crate::store::{MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_object_tests::{put_bytes, tool};
use crate::tests::site_checks_support::*;
use crate::wasm_exec::VerbKind;
use crate::{HostBuilder, Principal, PropAcl, PropScope, PropertyDef};

/// Held by `pets/bel` alone.
const MARKER: &str = "kumquat";
const PATHS: [&str; 3] = ["pets/ada", "pets/bel", "pets/cal"];

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

fn refuse_marker(s: &Seen) -> bool {
    !s.holds(MARKER)
}

/// Stores `members` at `path`, owned by alice and read by `read`, written by anyone `write` names.
fn put_as(site: &Site, path: &str, read: &str, write: &str, members: Value) {
    let mut attrs: crate::store::Attrs = serde_json::from_value(members).expect("members");
    attrs.insert("$policy".into(), json!(json!({"read": [read], "write": [write]}).to_string()));
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    site.exec.object_put(path, &alice, attrs, None).expect("put");
}

fn put(site: &Site, path: &str, members: Value) {
    put_as(site, path, "public", "owner", members);
}

fn pet(name: &str) -> Value {
    json!({"name": name, "colour": "red"})
}

/// Three pets, the middle one holding [`MARKER`].
fn world(b: HostBuilder) -> Site {
    let site = host(b);
    for (path, name) in PATHS.into_iter().zip(["ada", MARKER, "cal"]) {
        put(&site, path, pet(name));
    }
    site
}

async fn list(site: &Site, query: &str) -> Resp {
    let r = stock(&site.st, "GET", &format!("/act?{query}"), Some(&token("bob")), &[], None).await;
    assert_eq!(r.status, StatusCode::OK, "{query}: {}", r.text);
    r
}

/// Each listed path and its `values`, `Null` where the entry has none.
fn rows(r: &Resp) -> Vec<(String, Value)> {
    let entries = r.json["objects"].as_array().expect("objects");
    entries.iter().map(|e| (e["path"].as_str().expect("a path").to_string(), e["values"].clone())).collect()
}

fn row(path: &str, values: Value) -> (String, Value) {
    (path.to_string(), values)
}

/// The names of the three pets, as `readMask=name` gives them.
fn all_names() -> Vec<(String, Value)> {
    vec![
        row("pets/ada", json!({"name": "ada"})),
        row("pets/bel", json!({"name": MARKER})),
        row("pets/cal", json!({"name": "cal"})),
    ]
}

/// The same, with the values of `pets/bel` withheld.
fn bel_withheld() -> Vec<(String, Value)> {
    let mut want = all_names();
    want[1].1 = json!({});
    want
}

/// Every page of `query`, following the tokens to the end.
async fn pages(site: &Site, query: &str) -> Vec<Vec<(String, Value)>> {
    let mut out = Vec::new();
    let mut token = String::new();
    loop {
        let r = list(site, &format!("{query}{token}")).await;
        out.push(rows(&r));
        let Some(next) = r.json["nextPageToken"].as_str() else { return out };
        token = format!("&pageToken={next}");
        assert!(out.len() < 8, "the tokens do not end: {out:?}");
    }
}

fn routes(log: &Log) -> Vec<String> {
    log.all().into_iter().map(|s| s.route).collect()
}

fn get_routes(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| format!("{p}:get")).collect()
}

/// `diary`, which only the owner of `pets/fido` may read.
fn with_diary(b: HostBuilder) -> Site {
    let diary = PropertyDef {
        name: "diary".into(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Owner], write: vec![Subject::Owner] },
    };
    let mut decl = spec(VerbKind::Function);
    decl.data_properties = vec![diary];
    let site = host(b.register_native_verb("pets/fido:decl", decl, answers("{}")));
    put(&site, "pets/fido", json!({"name": "fido", "legs": "4", "diary": MARKER}));
    site
}

#[tokio::test]
async fn a_masked_row_is_judged_on_every_readable_member() {
    let plain = with_diary(HostBuilder::new());
    let want = vec![row("pets/fido", json!({"name": "fido"}))];
    assert_eq!(rows(&list(&plain, "readMask=name").await), want, "the control");
    let whole = stock(&plain.st, "GET", "/act/pets/fido", Some(&token("bob")), &[], None).await;

    let log = Log::default();
    let site = with_diary(check_stored(HostBuilder::new(), Scope::under("/"), &log, refuse_marker));
    for query in ["readMask=name", "readMask=name&filter=legs=4", "filter=name=fido&readMask=name"] {
        let before = log.count();
        assert_eq!(rows(&list(&site, query).await), want, "{query}");
        assert_eq!(log.count(), before + 1, "{query}: one call a row");
        let s = log.last();
        assert_eq!((s.kind, s.route.as_str()), (SiteKind::Object, "pets/fido:get"), "{query}");
        assert_eq!(s.media_type, "application/json", "{query}");
        assert_eq!(s.value.as_ref(), Some(&json!({"name": "fido", "legs": "4"})), "{query}");
        assert_eq!(s.bytes, whole.text.as_bytes(), "{query}: what a plain read would send");
        assert_eq!(s.caller.subject.as_deref(), Some("bob"), "{query}");
    }
}

/// The owner reads `diary` and the check refuses it; another caller's row does not hold it.
#[tokio::test]
async fn the_hook_never_sees_a_member_the_caller_may_not_read() {
    let plain = with_diary(HostBuilder::new());
    assert_eq!(rows(&list(&plain, "readMask=diary").await), [row("pets/fido", json!({}))], "the control");
    let log = Log::default();
    let site = with_diary(check_stored(HostBuilder::new(), Scope::under("/"), &log, refuse_marker));
    let r = list(&site, "readMask=name").await;
    assert_eq!(rows(&r), [row("pets/fido", json!({"name": "fido"}))]);
    assert!(!log.only().holds(MARKER), "bob's row holds the owner's member");
    let owner = stock(&site.st, "GET", "/act?readMask=name", Some(&token("alice")), &[], None).await;
    assert_eq!(rows(&owner), [row("pets/fido", json!({}))], "alice's own diary is refused");
    assert!(log.last().holds(MARKER));
}

/// `pets/fido` inherits `diary` from `pets`; anyone may read both.
fn with_inherited(b: HostBuilder, value: &str) -> Site {
    let diary = PropertyDef {
        name: "diary".into(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: true,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Owner] },
    };
    let mut decl = spec(VerbKind::Function);
    decl.data_properties = vec![diary];
    let store = Arc::new(MemStore::new());
    let site = host_on(b.register_native_verb("pets:decl", decl, answers("{}")), store.clone());
    // Seeded, since no write of the server's takes a value this large.
    for (path, members) in [("pets", json!({"diary": value})), ("pets/fido", json!({"name": "fido"}))] {
        let mut attrs: crate::store::Attrs = serde_json::from_value(members).expect("members");
        attrs.insert("$owner".into(), json!("alice"));
        attrs.insert("$policy".into(), json!(json!({"read": ["public"], "write": ["owner"]}).to_string()));
        store.put_attrs(path, &attrs).expect("seed");
    }
    site
}

/// The entries of `r` for `pets/fido`.
fn fido(r: &Resp) -> Vec<(String, Value)> {
    rows(r).into_iter().filter(|(path, _)| path == "pets/fido").collect()
}

#[tokio::test]
async fn a_judged_row_with_an_inherited_member_shows_the_hook_what_a_plain_read_sends() {
    let plain = with_inherited(HostBuilder::new(), "walnut");
    let whole = stock(&plain.st, "GET", "/act/pets/fido", Some(&token("bob")), &[], None).await;
    assert_eq!(whole.json, json!({"name": "fido", "diary": "walnut"}), "the control");

    let log = Log::default();
    let b = check_stored(HostBuilder::new(), Scope::under("pets/fido"), &log, accept);
    let site = with_inherited(b, "walnut");
    assert_eq!(fido(&list(&site, "readMask=name").await), [row("pets/fido", json!({"name": "fido"}))]);
    assert_eq!(log.only().bytes, whole.text.as_bytes());
}

/// Past the bound of a plain read on inherited values.
#[tokio::test]
async fn a_row_too_large_for_a_plain_read_is_withheld_without_a_hook() {
    let large = "x".repeat(33 << 20);
    let plain = with_inherited(HostBuilder::new(), &large);
    let whole = stock(&plain.st, "GET", "/act/pets/fido", Some(&token("bob")), &[], None).await;
    assert_eq!(whole.json["restact_code"], "memory-limit", "the control");
    let named = [row("pets/fido", json!({"name": "fido"}))];
    for query in ["readMask=name", "filter=name=fido&readMask=name"] {
        assert_eq!(fido(&list(&plain, query).await), named, "{query}: the control");
    }

    let log = Log::default();
    let b = check_stored(HostBuilder::new(), Scope::under("pets/fido"), &log, accept);
    let site = with_inherited(b, &large);
    assert_eq!(fido(&list(&site, "readMask=name").await), [row("pets/fido", json!({}))]);
    assert_eq!(fido(&list(&site, "filter=name=fido&readMask=name").await), []);
    assert_eq!(log.count(), 0);
}

#[tokio::test]
async fn a_refused_row_is_named_without_values() {
    let plain = world(HostBuilder::new());
    let control = list(&plain, "readMask=name").await;
    assert_eq!(rows(&control), all_names(), "the control");

    let log = Log::default();
    let site = world(check_stored(HostBuilder::new(), Scope::under("pets"), &log, refuse_marker));
    let r = list(&site, "readMask=name").await;
    assert_eq!(rows(&r), bel_withheld());
    assert_eq!(r.json["objects"][1]["properties"], control.json["objects"][1]["properties"]);
    assert_absent(&r, MARKER);
    assert_eq!(routes(&log), get_routes(&PATHS));
    // The refusal is for the whole row, not for the member that was refused.
    let r = list(&site, "readMask=colour").await;
    assert_eq!(rows(&r)[1], row("pets/bel", json!({})));
    assert_eq!(rows(&r)[0], row("pets/ada", json!({"colour": "red"})));
}

#[tokio::test]
async fn a_filter_never_matches_a_refused_row() {
    let plain = world(HostBuilder::new());
    let by_name = format!("filter=name={MARKER}");
    assert_eq!(rows(&list(&plain, &by_name).await), [row("pets/bel", Value::Null)], "the control");

    let log = Log::default();
    let site = world(check_stored(HostBuilder::new(), Scope::under("pets"), &log, refuse_marker));
    let want = [row("pets/ada", Value::Null), row("pets/cal", Value::Null)];
    assert_eq!(rows(&list(&site, "filter=colour=red").await), want);
    let masked = [row("pets/ada", json!({"name": "ada"})), row("pets/cal", json!({"name": "cal"}))];
    assert_eq!(rows(&list(&site, "filter=colour=red&readMask=name").await), masked);

    let before = log.count();
    let refused = list(&site, &by_name).await;
    assert_eq!(routes(&log)[before..], get_routes(&["pets/bel"]), "a row the filter passes over is not judged");
    let absent = list(&site, "filter=name=nobody").await;
    assert_eq!(refused.text, absent.text, "a refused match reads as no match");
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    Error,
    Panic,
    Late,
}

/// Fails on the row holding [`MARKER`] and accepts the rest.
fn faulty(log: &Log, fault: Fault) -> HostBuilder {
    let log = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| -> Result<bool, String> {
        let s = log.record(r);
        if !s.holds(MARKER) {
            return Ok(true);
        }
        match fault {
            Fault::Error => Err("boom-kingfisher".to_string()),
            Fault::Panic => panic!("boom-kingfisher"),
            Fault::Late => {
                outwait(s.deadline);
                Ok(true)
            }
        }
    })
    .skip(JUDGES_STORED);
    HostBuilder::new().register_site_check(Scope::under("pets"), REV, hook)
}

#[tokio::test]
async fn a_failed_or_late_hook_withholds_one_row_and_lists_the_rest() {
    assert_eq!(rows(&list(&world(HostBuilder::new()), "readMask=name").await), all_names(), "the control");
    for fault in [Fault::Error, Fault::Panic, Fault::Late] {
        let log = Log::default();
        let site = world(faulty(&log, fault));
        // A page may end at its hook budget, so the rest is what the tokens reach.
        let masked: Vec<_> = pages(&site, "readMask=name").await.concat();
        assert_eq!(masked, bel_withheld(), "{fault:?}");
        // The late row ends its page and is judged again as the first of the next one.
        let judged: &[&str] = match fault {
            Fault::Late => &["pets/ada", "pets/bel", "pets/bel", "pets/cal"],
            Fault::Error | Fault::Panic => &PATHS,
        };
        assert_eq!(routes(&log), get_routes(judged), "{fault:?}");
        let filtered: Vec<_> = pages(&site, "filter=colour=red").await.concat();
        assert_eq!(filtered, [row("pets/ada", Value::Null), row("pets/cal", Value::Null)], "{fault:?}");
        let r = list(&site, "readMask=name").await;
        assert_absent(&r, "boom-kingfisher");
        assert_absent(&r, MARKER);
    }
}

#[tokio::test]
async fn a_listing_without_filter_or_mask_calls_no_hook() {
    let plain = world(HostBuilder::new());
    let log = Log::default();
    let prepared = Arc::new(AtomicUsize::new(0));
    let b = check_stored(HostBuilder::new(), Scope::under("/"), &log, refuse);
    let site = world(preparing(b, "pets/ada:get", &prepared, None));
    for query in ["", "prefix=pets/"] {
        assert_eq!(list(&site, query).await.text, list(&plain, query).await.text, "{query:?}");
    }
    let paged: Vec<_> = pages(&site, "pageSize=1").await.concat();
    assert_eq!(paged, PATHS.map(|p| row(p, Value::Null)));
    assert_eq!((log.count(), prepared.load(Ordering::SeqCst)), (0, 0));
    list(&site, "readMask=name").await;
    assert_eq!(log.count(), 2, "the control: a mask is judged");
}

/// Records, and outlasts its deadline on every row whose path `slow` names.
fn hanging(log: &Log, slow: &'static [&'static str]) -> HostBuilder {
    check_stored(HostBuilder::new(), Scope::under("pets"), log, move |s| {
        if slow.iter().any(|p| s.route == format!("{p}:get")) {
            outwait(s.deadline);
        }
        true
    })
}

#[tokio::test]
async fn a_hook_budget_ends_the_page_with_a_token() {
    let control = list(&world(HostBuilder::new()), "readMask=name").await;
    assert_eq!((rows(&control), control.json.get("nextPageToken")), (all_names(), None), "the control");

    let log = Log::default();
    let site = world(hanging(&log, &["pets/bel"]));
    let got = pages(&site, "readMask=name").await;
    assert_eq!(got, bel_withheld().into_iter().map(|r| vec![r]).collect::<Vec<_>>());
    let seen = log.all();
    let judged = get_routes(&["pets/ada", "pets/bel", "pets/bel", "pets/cal"]);
    assert_eq!(routes(&log), judged, "only the first row of a page is withheld as late");
    let budget = seen[0].time_left;
    assert!(budget > Duration::from_millis(1500) && budget <= Duration::from_millis(2000), "{budget:?}");
    assert!(seen[1].deadline <= seen[0].deadline, "one budget for the page");
    assert!(seen[2].deadline > seen[0].deadline, "a new one for the next page");
}

/// The page's time runs out on `pets/bel` once; given a page of its own the row is accepted.
#[tokio::test]
async fn a_row_the_page_had_no_time_for_is_on_the_next_page() {
    let names = PATHS.map(|p| row(p, Value::Null)).to_vec();
    for (query, want) in [("readMask=name", all_names()), ("filter=colour=red", names)] {
        assert_eq!(pages(&world(HostBuilder::new()), query).await, std::slice::from_ref(&want), "{query}: the control");
        let (log, late) = (Log::default(), AtomicUsize::new(0));
        let b = check_stored(HostBuilder::new(), Scope::under("pets"), &log, move |s| {
            if s.route == "pets/bel:get" && late.fetch_add(1, Ordering::SeqCst) == 0 {
                outwait(s.deadline);
            }
            true
        });
        let got = pages(&world(b), query).await;
        assert_eq!(got.concat(), want, "{query}");
        assert_eq!(got.len(), 2, "{query}: {got:?}");
    }
}

/// A token after the last row the caller may read would say that a hidden object follows.
#[tokio::test]
async fn a_spent_budget_gives_no_token_for_an_object_the_caller_may_not_read() {
    for (read, token) in [("public", true), ("owner", false)] {
        for query in ["readMask=name", "filter=colour=red"] {
            let log = Log::default();
            let site = host(hanging(&log, &["pets/ada"]));
            put(&site, "pets/ada", pet("ada"));
            put_as(&site, "pets/zed", read, "owner", pet("zed"));
            let r = list(&site, query).await;
            assert_eq!(routes(&log), get_routes(&["pets/ada"]), "{read} {query}");
            assert_eq!(r.json["nextPageToken"].is_string(), token, "{read} {query}: {}", r.text);
        }
    }
}

#[tokio::test]
async fn the_row_past_a_full_page_is_judged_only_for_a_filter_and_a_refused_one_gives_no_token() {
    let log = Log::default();
    let site = world(check_stored(HostBuilder::new(), Scope::under("pets"), &log, refuse_marker));
    let r = list(&site, "pageSize=1&readMask=name").await;
    assert_eq!(rows(&r), all_names()[..1]);
    assert!(r.json["nextPageToken"].is_string(), "{}", r.text);
    assert_eq!(routes(&log), get_routes(&["pets/ada"]), "a mask alone needs no verdict on the next row");
    let want = [vec![row("pets/ada", Value::Null)], vec![row("pets/cal", Value::Null)]];
    assert_eq!(pages(&site, "pageSize=1&filter=colour=red").await, want);

    let site = host(check_stored(HostBuilder::new(), Scope::under("pets"), &Log::default(), refuse_marker));
    put(&site, "pets/ada", pet("ada"));
    put(&site, "pets/bel", pet(MARKER));
    let r = list(&site, "pageSize=1&filter=colour=red").await;
    assert_eq!(rows(&r), [row("pets/ada", Value::Null)]);
    assert!(r.json.get("nextPageToken").is_none(), "the refused row shows as a token: {}", r.text);
}

/// A full page has no row to get past, so a late one past it is judged again. It is the last match: any later one
/// would give the token by itself.
#[tokio::test]
async fn a_late_row_past_a_full_page_is_on_the_next_page() {
    let (log, late) = (Log::default(), AtomicUsize::new(0));
    let b = check_stored(HostBuilder::new(), Scope::under("pets/bel"), &log, move |s| {
        if late.fetch_add(1, Ordering::SeqCst) == 0 {
            outwait(s.deadline);
        }
        true
    });
    let site = host(b);
    put(&site, "pets/ada", pet("ada"));
    put(&site, "pets/bel", pet("bel"));
    let got = pages(&site, "pageSize=1&filter=colour=red").await;
    assert_eq!(got, ["pets/ada", "pets/bel"].map(|p| vec![row(p, Value::Null)]));
}

#[tokio::test]
async fn paging_past_a_hanging_hook_ends() {
    let plain = world(HostBuilder::new());
    assert_eq!(rows(&list(&plain, "readMask=name").await), all_names(), "the control");
    for (query, want) in [("readMask=name", PATHS.map(|p| row(p, json!({}))).to_vec()), ("filter=colour=red", vec![])] {
        let log = Log::default();
        let site = world(hanging(&log, &PATHS));
        let got = pages(&site, query).await;
        assert!(got.len() >= PATHS.len(), "{query}: a late row ends its page: {got:?}");
        assert_eq!(got.concat(), want, "{query}");
        assert_eq!(routes(&log), get_routes(&PATHS), "{query}: each row is judged once");
    }
}

/// The status, text and JSON of a listing on a request that ends `within` from now.
async fn list_within(site: &Site, query: &str, within: Duration) -> (StatusCode, String) {
    let mut request = Request::builder()
        .uri(format!("/act?{query}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("bob")))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(RequestDeadline(Instant::now() + within));
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), request).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn the_page_budget_never_passes_the_request_deadline() {
    let plain = world(HostBuilder::new());
    let within = Duration::from_millis(1500);
    let (status, text) = list_within(&plain, "readMask=name", within).await;
    assert_eq!(status, StatusCode::OK, "the control: {text}");
    let log = Log::default();
    let site = world(check_stored(HostBuilder::new(), Scope::under("pets"), &log, accept));
    let (status, text) = list_within(&site, "readMask=name", within).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let seen = log.all();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|s| s.time_left <= within), "{:?}", seen.iter().map(|s| s.time_left).collect::<Vec<_>>());
}

/// A check that refuses everything it is asked about and names `skips`.
fn refusing(log: &Log, skips: &[Skip]) -> HostBuilder {
    let log = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        log.record(r);
        false
    })
    .skip(skips.iter().copied());
    HostBuilder::new().register_site_check(Scope::under("pets"), REV, hook)
}

#[tokio::test]
async fn skip_listings_and_skip_objects_are_separate() {
    let plain = world(HostBuilder::new());
    assert_eq!(rows(&list(&plain, "readMask=name").await), all_names(), "the control");

    let log = Log::default();
    let site = world(refusing(&log, &[Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events]));
    let r = list(&site, "readMask=name").await;
    assert_eq!(rows(&r), all_names());
    assert!(directives(&r).iter().any(|d| d == "private"), "a skipped listing of covered values is private too");
    assert_eq!(rows(&list(&site, "filter=colour=red").await).len(), 3);
    assert_eq!(log.count(), 0, "the listing is skipped");
    assert_refused(&get(&site, "pets/bel").await);
    assert_eq!(log.count(), 1);

    let log = Log::default();
    let site = world(refusing(&log, &[Skip::Objects, Skip::Responses, Skip::Actions, Skip::Events]));
    let r = get(&site, "pets/bel").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(log.count(), 0, "the plain read is skipped");
    assert_eq!(rows(&list(&site, "readMask=name").await), PATHS.map(|p| row(p, json!({}))));
    assert_eq!(rows(&list(&site, "filter=colour=red").await), []);
    assert_eq!(log.count(), 6);
}

#[tokio::test]
async fn a_verb_query_is_not_judged() {
    if js_runner().is_none() {
        return;
    }
    let src = r#"function invoke(i){ return JSON.stringify(obj.query({prefix:"pets/", limit:10})); }"#;
    let log = Log::default();
    let site = world(check_stored(HostBuilder::new(), Scope::under("pets"), &log, refuse));
    js(&site, "tools/pets:query", "kind=function", src).await;
    let r = get(&site, "tools/pets:query").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(PATHS.iter().all(|p| r.text.contains(p)) && r.text.contains(MARKER), "{}", r.text);
    assert_eq!(log.count(), 0);
    list(&site, "readMask=name").await;
    assert_eq!(log.count(), 3, "the control: a listing of the same objects is judged");
}

const PHOTO: &str = "pets/photo";
const PIXELS: &[u8] = b"\x89PNG\r\n\x1a\n quetzal";

/// One object with JSON members and binary bytes.
async fn with_photo(b: HostBuilder, title: &str) -> Site {
    let site = host(b);
    put(&site, PHOTO, json!({"title": title}));
    put_bytes(&site, PHOTO, "image/png", PIXELS).await;
    let r = get(&site, PHOTO).await;
    let kept = r.status != StatusCode::OK || r.headers[header::CONTENT_TYPE] == "image/png";
    assert!(kept, "fixture: a plain read gives the bytes: {}", r.text);
    site
}

#[tokio::test]
async fn a_binary_object_is_judged_on_its_members() {
    let plain = with_photo(HostBuilder::new(), MARKER).await;
    let shown = [row(PHOTO, json!({"title": MARKER}))];
    assert_eq!(rows(&list(&plain, "readMask=title").await), shown, "the control");

    let log = Log::default();
    let site = with_photo(check_stored(HostBuilder::new(), Scope::under("pets"), &log, refuse_marker), MARKER).await;
    let before = log.count();
    assert_eq!(rows(&list(&site, "readMask=title").await), [row(PHOTO, json!({}))]);
    assert_eq!(log.count(), before + 1);
    let s = log.last();
    assert_eq!((s.kind, s.route.as_str()), (SiteKind::Object, "pets/photo:get"));
    assert_eq!((s.media_type.as_str(), s.value.as_ref()), ("application/json", Some(&json!({"title": MARKER}))));
}

#[tokio::test]
async fn a_hook_that_refuses_the_bytes_blocks_the_plain_read_and_the_listing_still_shows_the_title() {
    let shown = [row(PHOTO, json!({"title": "sunset"}))];
    let plain = with_photo(HostBuilder::new(), "sunset").await;
    assert_eq!(rows(&list(&plain, "readMask=title").await), shown, "the control");

    let log = Log::default();
    let b = check_stored(HostBuilder::new(), Scope::under("pets"), &log, |s| !s.holds("quetzal"));
    let site = with_photo(b, "sunset").await;
    assert_refused(&get(&site, PHOTO).await);
    assert_eq!(rows(&list(&site, "readMask=title").await), shown);
    assert_eq!(rows(&list(&site, "filter=title=sunset&readMask=title").await), shown);
}

/// The `Cache-Control` directives of `r`.
fn directives(r: &Resp) -> Vec<String> {
    let fields = r.headers.get_all(header::CACHE_CONTROL).iter();
    fields.flat_map(|v| v.to_str().unwrap().split(',')).map(|d| d.trim().to_string()).collect()
}

#[tokio::test]
async fn a_listing_with_covered_values_is_private() {
    let plain = world(HostBuilder::new());
    assert!(directives(&list(&plain, "readMask=name").await).is_empty(), "the control sends no such field");
    let cells = [
        (Scope::under("/"), "readMask=name"),
        (Scope::under("pets"), "readMask=name&prefix=pets/"),
        (Scope::under("pets"), "filter=colour=red"),
        (Scope::under("pets"), "filter=name=nobody&prefix=pets/"),
        (Scope::route("pets/bel:get"), "readMask=name"),
        (Scope::route("pets:get"), "filter=colour=red"),
    ];
    for (scope, query) in cells {
        for accept in [accept, refuse] {
            let log = Log::default();
            let site = world(check_stored(HostBuilder::new(), scope.clone(), &log, accept));
            let got = directives(&list(&site, query).await);
            let both = ["private", "no-cache"].iter().all(|d| got.iter().any(|g| g == d));
            assert!(both, "{query} under {scope:?}: {got:?}");
        }
    }
}

#[tokio::test]
async fn a_listing_that_touches_no_covered_value_is_header_for_header_that_of_an_unchecked_server() {
    let cells = [
        (Scope::under("toys"), "readMask=name&prefix=pets/"),
        (Scope::under("toys"), "filter=colour=red&prefix=pets/"),
        (Scope::under("pets"), ""),
        (Scope::under("pets"), "prefix=pets/"),
    ];
    let plain = world(HostBuilder::new());
    for (scope, query) in cells {
        let want = list(&plain, query).await;
        let log = Log::default();
        let site = world(check_stored(HostBuilder::new(), scope.clone(), &log, refuse));
        let got = list(&site, query).await;
        let what = format!("{query:?} under {scope:?}");
        assert_eq!((format!("{:?}", got.headers), &got.text), (format!("{:?}", want.headers), &want.text), "{what}");
        assert_eq!(log.count(), 0, "{what}");
    }
}

// ---- preparations on `:get` -------------------------------------------------

/// A preparation that counts its calls, accepts any answer and replaces the input with `input`.
fn preparing(b: HostBuilder, route: &str, calls: &Arc<AtomicUsize>, input: Option<Value>) -> HostBuilder {
    let calls = calls.clone();
    b.register_site_prepare(route, REV, move |_: &mut PrepareCall<'_>| {
        calls.fetch_add(1, Ordering::SeqCst);
        let made = Preparation::accept(|_| true);
        Some(match input.clone() {
            Some(v) => made.input(v),
            None => made,
        })
    })
}

#[tokio::test]
async fn a_prepared_get_withholds_listing_values() {
    assert_eq!(rows(&list(&world(HostBuilder::new()), "readMask=name").await), all_names(), "the control");
    let (log, calls) = (Log::default(), Arc::new(AtomicUsize::new(0)));
    let b = check_stored(HostBuilder::new(), Scope::under("/"), &log, accept);
    let site = world(preparing(b, "pets/bel:get", &calls, None));
    let r = list(&site, "readMask=name").await;
    assert_eq!(rows(&r), bel_withheld());
    assert_absent(&r, MARKER);
    let want = [row("pets/ada", Value::Null), row("pets/cal", Value::Null)];
    assert_eq!(rows(&list(&site, "filter=colour=red").await), want);
    assert_eq!(rows(&list(&site, &format!("filter=name={MARKER}&readMask=name")).await), []);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "a listing prepares nothing");
    let unprepared = get_routes(&["pets/ada", "pets/cal"]);
    assert_eq!(routes(&log), [unprepared.clone(), unprepared].concat(), "no hook sees a prepared row");

    // A preparation is not a check, so it needs no skip and no check beside it.
    let site = world(preparing(HostBuilder::new(), "pets:get", &calls, None));
    let r = list(&site, "readMask=name").await;
    assert_eq!(rows(&r), PATHS.map(|p| row(p, json!({}))));
    let got = directives(&r);
    assert!(got.iter().any(|d| d == "private"), "{got:?}");
}

const OBJ: &str = "pets/fido";

/// `pets/fido` and `pets/hidden`, which only its owner reads, with a preparation on `pets:get`.
fn prepared_world(b: HostBuilder, calls: &Arc<AtomicUsize>) -> Site {
    let site = host(preparing(b, "pets:get", calls, None));
    put(&site, OBJ, pet(MARKER));
    put_as(&site, "pets/hidden", "owner", "owner", pet(MARKER));
    site
}

#[track_caller]
fn assert_refused_read(r: &Resp) {
    assert_refused(r);
    assert_absent(r, MARKER);
    assert!(!r.headers.contains_key(header::ETAG), "a refused read has no entity tag");
}

#[tokio::test]
async fn a_read_that_storage_would_answer_is_refused_and_the_hook_is_not_called() {
    let calls = Arc::new(AtomicUsize::new(0));
    let site = prepared_world(HostBuilder::new(), &calls);
    assert_refused_read(&get(&site, OBJ).await);
    let head = req(&site, "HEAD", "/act/pets/fido", &[], None).await;
    assert_eq!((head.status, head.text.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, ""));
    assert!(!head.headers.contains_key(header::ETAG));
    assert_absent(&head, MARKER);
    let out = tool(&site, None).await;
    assert_eq!(out["isError"], true, "{out}");
    assert_eq!(out["structuredContent"]["restact_code"], "result-refused", "{out}");
    assert_eq!(out["structuredContent"]["detail"], REFUSED, "{out}");
    assert!(!out.to_string().contains(MARKER), "{out}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_missing_or_unreadable_object_is_still_404() {
    let calls = Arc::new(AtomicUsize::new(0));
    let site = prepared_world(HostBuilder::new(), &calls);
    for (path, sub) in [("pets/none", "alice"), ("pets/hidden", "bob")] {
        let r = stock(&site.st, "GET", &format!("/act/{path}"), Some(&token(sub)), &[], None).await;
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::NOT_FOUND, &json!("not-found")), "{}", r.text);
        assert_absent(&r, MARKER);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_refused_read(&get(&site, OBJ).await);
}

const JSON_ECHO: &str = "kind=function&calls=zz:ran&produces=application%2Fjson";

#[tokio::test]
async fn an_eligible_get_is_prepared_and_deleting_it_does_not_open_the_storage_read() {
    if js_runner().is_none() {
        return;
    }
    let (calls, ran) = (Arc::new(AtomicUsize::new(0)), Witness::default());
    let site = prepared_world(ran.on(HostBuilder::new()), &calls);
    js(&site, "pets/fido:get", JSON_ECHO, JS_ECHO).await;
    let r = get(&site, OBJ).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((calls.load(Ordering::SeqCst), ran.ran()), (1, 1));
    let r = req(&site, "DELETE", "/act/pets/fido:get/code", &[], None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
    assert_refused_read(&get(&site, OBJ).await);
    assert_eq!((calls.load(Ordering::SeqCst), ran.ran()), (1, 1));
}

#[tokio::test]
async fn a_text_plain_get_is_refused_before_it_runs() {
    if js_runner().is_none() {
        return;
    }
    let (calls, ran) = (Arc::new(AtomicUsize::new(0)), Witness::default());
    let site = prepared_world(ran.on(HostBuilder::new()), &calls);
    js(&site, "pets/fido:get", "kind=function&calls=zz:ran&produces=text%2Fplain", JS_ECHO).await;
    assert_refused_read(&get(&site, OBJ).await);
    assert_eq!((calls.load(Ordering::SeqCst), ran.ran()), (0, 0));
}

#[tokio::test]
async fn an_eligible_list_that_answers_a_bare_read_is_prepared() {
    if js_runner().is_none() {
        return;
    }
    let (calls, ran) = (Arc::new(AtomicUsize::new(0)), Witness::default());
    let site = prepared_world(ran.on(HostBuilder::new()), &calls);
    js(&site, "pets/fido:list", JSON_ECHO, JS_ECHO).await;
    let r = get(&site, OBJ).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!((calls.load(Ordering::SeqCst), ran.ran()), (1, 1));
}

#[tokio::test]
async fn a_prepare_on_a_get_function_replaces_the_input() {
    if js_runner().is_none() {
        return;
    }
    let (calls, ran) = (Arc::new(AtomicUsize::new(0)), Witness::default());
    let b = preparing(ran.on(HostBuilder::new()), "pets/fido:get", &calls, Some(json!(["ada"])));
    let site = host(b);
    js(&site, "pets/fido:get", JSON_ECHO, JS_ECHO).await;
    let r = get(&site, "pets/fido:get").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"[["ada"]]"#));
    assert_eq!((calls.load(Ordering::SeqCst), ran.ran()), (1, 1));
}

#[tokio::test]
async fn a_write_lands_and_sends_no_representation_and_the_hook_is_not_called() {
    let calls = Arc::new(AtomicUsize::new(0));
    let site = prepared_world(HostBuilder::new(), &calls);
    put_as(&site, "pets/box", "owner", "public", json!({}));
    let capture = CaptureLayer::default();
    let writes = [
        ("pets/rex", "alice", json!({"name": MARKER}), StatusCode::CREATED),
        (OBJ, "alice", json!({"legs": 3}), StatusCode::NO_CONTENT),
        ("pets/box", "bob", json!({"note": MARKER}), StatusCode::NO_CONTENT),
    ];
    {
        let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        for (path, sub, body, status) in &writes {
            let uri = format!("/act/{path}");
            let r = stock(&site.st, "PUT", &uri, Some(&token(sub)), &[], Some(body.clone())).await;
            assert_eq!((r.status, r.text.as_str()), (*status, ""), "{path}");
            assert!(!r.headers.contains_key(header::CONTENT_TYPE) && !r.headers.contains_key(header::ETAG), "{path}");
            assert_absent(&r, MARKER);
        }
    }
    for (path, _, body, _) in writes {
        let alice = Principal { subject: Some("alice".into()), ..Default::default() };
        let stored = site.exec.object_get(path, &alice).expect("the write landed");
        for (name, value) in body.as_object().expect("members") {
            assert_eq!(stored.get(name), Some(value), "{path}: {name}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let logged = capture.events().iter().any(|e| e.fields.values().any(|v| v.contains(REV)));
    assert!(!logged, "the site is set up this way, so no write logs it");
    assert_refused_read(&get(&site, OBJ).await);
}
