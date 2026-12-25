//! The extra time a site gives its checks, `HostBuilder::site_check_time_ms` (ADR-0221).
//!
//! A hook sleeps at least 500 ms past the end it would have without the extra time, and the extra is far longer.
//!
//! cargo test -p restactd --lib site_checks_time
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

use crate::ancestry_guard::AncestryGuard;
use crate::compile_cache::sched::RequestDeadline;
use crate::site_checks::{Hook, Preparation, PrepareCall, Scope};
use crate::store::MemStore;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_detail_tests::{example, js_runner};
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
use crate::{HostBuilder, Principal};

const EXTRA_MS: u32 = 5_000;
const EXTRA: Duration = Duration::from_millis(EXTRA_MS as u64);
const WALL_MS: u64 = 1_500;
const WALL: Duration = Duration::from_millis(WALL_MS);
const PAST_WALL: Duration = Duration::from_millis(WALL_MS + 700);
/// What a stored read or a listing page has for its checks.
const STORED: Duration = Duration::from_millis(2_000);
const PAST_STORED: Duration = Duration::from_millis(2_600);
const HALF: Duration = Duration::from_millis(500);
/// The margin where a script's start or the router's build runs inside the time.
const SECOND: Duration = Duration::from_millis(1_000);

/// A builder giving `extra_ms` of extra time.
fn extra(extra_ms: u32) -> HostBuilder {
    HostBuilder::new().site_check_time_ms(extra_ms)
}

/// Records, stays `lasting`, then answers `verdict`.
fn slow(log: &Log, lasting: Duration, verdict: bool) -> Hook {
    log.hook(move |_| {
        std::thread::sleep(lasting);
        verdict
    })
}

/// [`slow`] that judges stored objects and listed rows.
fn slow_stored(b: HostBuilder, log: &Log, lasting: Duration) -> HostBuilder {
    check_stored(b, Scope::under("pets"), log, move |_| {
        std::thread::sleep(lasting);
        true
    })
}

/// `given` is what a hook had left when it was entered: all of `want`, but for what ran before it.
#[track_caller]
fn assert_left(given: Duration, want: Duration) {
    assert_left_by(given, want, HALF);
}

/// [`assert_left`] with the margin named.
#[track_caller]
fn assert_left_by(given: Duration, want: Duration, margin: Duration) {
    assert!(given > want - margin && given <= want, "the hook had {given:?} left of {want:?}");
}

#[track_caller]
fn assert_late(r: &Resp) {
    assert_problem(r, StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
}

fn walled(kind: VerbKind, wall_ms: u64) -> NativeVerbSpec {
    let mut s = spec(kind);
    s.limits.wall_clock_ms = wall_ms;
    s
}

fn put(site: &Site, path: &str, name: &str) {
    let policy = json!({"read": ["public"], "write": ["owner"]}).to_string();
    let attrs: crate::store::Attrs = serde_json::from_value(json!({"name": name, "$policy": policy})).expect("members");
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    site.exec.object_put(path, &alice, attrs, None).expect("put");
}

/// Two pets, judged on the read and in a listing.
fn pets(b: HostBuilder, log: &Log, lasting: Duration) -> Site {
    let site = host(slow_stored(b, log, lasting));
    put(&site, "pets/ada", "ada");
    put(&site, "pets/bel", "bel");
    site
}

async fn list(site: &Site) -> Resp {
    let r = stock(&site.st, "GET", "/act?readMask=name", Some(&token("bob")), &[], None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r
}

fn values(r: &Resp, path: &str) -> Value {
    let entries = r.json["objects"].as_array().expect("objects");
    entries.iter().find(|e| e["path"] == path).map(|e| e["values"].clone()).unwrap_or(Value::Null)
}

/// A request of alice's that ends `within` from now, as the server's timeout layer marks it.
async fn ending(site: &Site, uri: &str, within: Duration) -> (StatusCode, String) {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(RequestDeadline(Instant::now() + within));
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), request).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

// ---- stored reads and listing pages ----------------------------------------

#[tokio::test]
async fn at_zero_a_stored_read_has_two_seconds() {
    let log = Log::default();
    let site = pets(extra(0), &log, PAST_STORED);
    assert_late(&get(&site, "pets/ada").await);
    assert_left(log.only().time_left, STORED);
}

#[tokio::test]
async fn a_stored_read_has_the_extra_time_on_top_of_two_seconds() {
    let log = Log::default();
    let site = pets(extra(EXTRA_MS), &log, PAST_STORED);
    let r = get(&site, "pets/ada").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_left(log.only().time_left, STORED + EXTRA);
}

#[tokio::test]
async fn at_zero_a_listing_page_has_two_seconds() {
    let log = Log::default();
    let site = pets(extra(0), &log, PAST_STORED);
    let r = list(&site).await;
    assert_eq!(values(&r, "pets/ada"), json!({}), "{}", r.text);
    assert_left(log.all()[0].time_left, STORED);
}

#[tokio::test]
async fn a_listing_page_has_the_extra_time_once() {
    let log = Log::default();
    let site = pets(extra(EXTRA_MS), &log, PAST_STORED);
    let r = list(&site).await;
    assert_eq!(values(&r, "pets/ada"), json!({"name": "ada"}), "{}", r.text);
    let seen = log.all();
    assert_left(seen[0].time_left, STORED + EXTRA);
    assert_eq!(seen.len(), 2, "both rows fit the page's time: {seen:?}");
    assert!(seen[1].deadline <= seen[0].deadline, "one time for the page, not one for each row");
}

#[tokio::test]
async fn the_request_deadline_ends_the_extra_time_of_a_read_and_of_a_page() {
    let within = Duration::from_millis(3_000);
    for uri in ["/act/pets/ada", "/act?readMask=name"] {
        let log = Log::default();
        let site = pets(extra(30_000), &log, Duration::ZERO);
        let (status, text) = ending(&site, uri, within).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {text}");
        assert_left_by(log.all()[0].time_left, within, SECOND);
    }
}

// ---- calls -----------------------------------------------------------------

/// A function with a wall of [`WALL`], native or uploaded.
async fn walled_function(b: HostBuilder, native: bool) -> Site {
    if native {
        let s = walled(VerbKind::Function, WALL_MS);
        return host(b.register_native_verb("club:pick", s, answers("{}")));
    }
    let site = host(b);
    let extra = format!("kind=function&wall_ms={WALL_MS}");
    js(&site, "club:pick", &extra, r#"function invoke(i){ return "{}"; }"#).await;
    site
}

fn tiers() -> impl Iterator<Item = bool> {
    [true, false].into_iter().filter(|native| *native || js_runner().is_some())
}

#[tokio::test]
async fn at_zero_a_check_ends_with_the_functions_wall() {
    for native in tiers() {
        let log = Log::default();
        let b = extra(0).register_site_check(Scope::under("club"), REV, slow(&log, PAST_WALL, true));
        let site = walled_function(b, native).await;
        assert_late(&get(&site, "club:pick").await);
        assert_left_by(log.only().time_left, WALL, SECOND);
    }
}

#[tokio::test]
async fn a_check_may_run_the_extra_time_past_the_functions_wall() {
    for native in tiers() {
        let log = Log::default();
        let b = extra(EXTRA_MS).register_site_check(Scope::under("club"), REV, slow(&log, PAST_WALL, true));
        let site = walled_function(b, native).await;
        let r = get(&site, "club:pick").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "{}"), "native={native}");
        assert_left_by(log.only().time_left, WALL + EXTRA, SECOND);
    }
}

#[tokio::test]
async fn a_predicate_may_run_the_extra_time_past_the_functions_wall() {
    if js_runner().is_none() {
        return;
    }
    for (extra_ms, status) in [(0, StatusCode::GATEWAY_TIMEOUT), (EXTRA_MS, StatusCode::OK)] {
        let b = extra(extra_ms).register_site_prepare("club/rules:plan", REV, |_: &mut PrepareCall<'_>| {
            Some(Preparation::accept(|_| {
                std::thread::sleep(PAST_WALL);
                true
            }))
        });
        let site = host(b);
        let deploy = format!("kind=function&wall_ms={WALL_MS}");
        js(&site, "club/rules:plan", &deploy, r#"function invoke(i){ return "[]"; }"#).await;
        let r = get(&site, "club/rules:plan").await;
        assert_eq!(r.status, status, "extra={extra_ms}: {}", r.text);
    }
}

/// An action writes and then raises, and its check of that error outlasts the wall.
async fn refused_late_action(extra_ms: u32, verdict: bool) -> (Resp, Site) {
    let log = Log::default();
    let writes: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "v")?;
        raises("sold-out", "none left")(ctx)
    });
    let mut s = walled(VerbKind::Action, WALL_MS);
    s.granted_data = true;
    let b = extra(extra_ms)
        .register_site_check(Scope::under("club"), REV, slow(&log, PAST_WALL, verdict))
        .register_native_verb("club/{id}:go", s, writes);
    let site = host(b);
    let r = post(&site, "club/new:go").await;
    assert_eq!(log.count(), 1);
    (r, site)
}

#[tokio::test]
async fn at_zero_an_actions_late_check_is_504_and_nothing_is_written() {
    let (r, site) = refused_late_action(0, false).await;
    assert_late(&r);
    assert_eq!(get(&site, "club/new").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_action_judged_on_extra_time_is_refused_or_answers_its_own_error() {
    let (r, site) = refused_late_action(EXTRA_MS, false).await;
    assert_refused(&r);
    assert_eq!(get(&site, "club/new").await.status, StatusCode::NOT_FOUND, "a refused action writes nothing");
    let (r, _) = refused_late_action(EXTRA_MS, true).await;
    assert_eq!(r.json["restact_code"], "sold-out", "{}", r.text);
}

/// The extra time is the hooks' alone.
#[tokio::test]
async fn a_guest_past_its_wall_is_504_with_the_extra_time() {
    let log = Log::default();
    let sleeps: NativeHandler = Arc::new(|_: &mut NativeCtx| {
        std::thread::sleep(PAST_WALL);
        Ok(b"{}".to_vec())
    });
    let b = extra(EXTRA_MS)
        .register_site_check(Scope::under("club"), REV, slow(&log, Duration::ZERO, true))
        .register_native_verb("club:sleeps", walled(VerbKind::Function, WALL_MS), sleeps);
    let site = host(b);
    assert_late(&get(&site, "club:sleeps").await);
    if js_runner().is_some() {
        // Ends by itself inside the extra time, so only the guest's own wall can stop it.
        let loops = r#"function invoke(i){ var end = Date.now() + 3000; while (Date.now() < end) {} return "{}"; }"#;
        let deploy = format!("kind=function&wall_ms={WALL_MS}&fuel=100000000000");
        js(&site, "club:loops", &deploy, loops).await;
        let r = get(&site, "club:loops").await;
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::GATEWAY_TIMEOUT, &json!("timeout")), "{}", r.text);
    }
    assert_eq!(log.count(), 0, "no check saw a result");
}

#[tokio::test]
async fn a_preparation_gets_no_extra_time() {
    if js_runner().is_none() {
        return;
    }
    let shown = Arc::new(Mutex::new(None));
    let saw = shown.clone();
    let ran = Witness::default();
    let b = extra(EXTRA_MS).register_site_prepare("club/rules:plan", REV, move |c: &mut PrepareCall<'_>| {
        *saw.lock().unwrap() = Some(c.deadline().saturating_duration_since(Instant::now()));
        std::thread::sleep(PAST_WALL);
        Some(Preparation::accept(|_| true))
    });
    let site = host(ran.on(b));
    let deploy = format!("{ECHOES}&wall_ms={WALL_MS}");
    js(&site, "club/rules:plan", &deploy, JS_ECHO).await;
    assert_late(&get(&site, "club/rules:plan").await);
    let given = shown.lock().unwrap().expect("prepared");
    assert!(given <= WALL, "{given:?}");
    assert_eq!(ran.ran(), 0, "the guest never started");
}

/// The child has a wall of 1 s, its uncovered parent 3 s, and the site gives 10 s more.
async fn child_judged(lasting: Duration) -> (Resp, Instant, Seen) {
    let (log, entered) = (Log::default(), Arc::new(Mutex::new(None)));
    let saw = entered.clone();
    let parent: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        *saw.lock().unwrap() = Some(Instant::now());
        ctx.compose("zz:child", Vec::new())
    });
    let mut p = composing(VerbKind::Function, &["zz:child"]);
    p.limits.wall_clock_ms = 3_000;
    let b = extra(10_000)
        .register_site_check(Scope::route("zz:child"), REV, slow(&log, lasting, true))
        .register_native_verb("zz:parent", p, parent)
        .register_native_verb("zz:child", walled(VerbKind::Function, 1_000), answers("{}"));
    let r = get(&host(b), "zz:parent").await;
    let start = entered.lock().unwrap().expect("the parent ran");
    (r, start, log.only())
}

#[tokio::test]
async fn a_covered_child_gains_only_the_time_its_parent_has_left() {
    let parents = Duration::from_millis(3_000);
    let (r, start, seen) = child_judged(Duration::from_millis(1_700)).await;
    assert_eq!(r.status, StatusCode::OK, "past the child's wall, inside the parent's: {}", r.text);
    assert_left(seen.time_left, parents);
    assert!(seen.deadline <= start + parents, "no later than the parent's wall");
    let (r, start, seen) = child_judged(Duration::from_millis(3_600)).await;
    assert_late(&r);
    assert!(seen.deadline <= start + parents, "no later than the parent's wall");
}

/// A lifecycle hook is a tree of its own, inside the frame whose write fired it.
#[test]
fn a_lifecycle_hook_verbs_check_gains_only_the_time_its_writer_has_left() {
    let (log, entered) = (Log::default(), Arc::new(Mutex::new(None)));
    let saw = entered.clone();
    let writes: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        *saw.lock().unwrap() = Some(Instant::now());
        ctx.set_value_at("club/x", "k", &json!("v"))?;
        Ok(Vec::new())
    });
    let mut root = composing(VerbKind::Action, &["zz:write"]);
    let mut writer = spec(VerbKind::Action);
    (root.granted_data, writer.granted_data) = (true, true);
    root.limits.wall_clock_ms = 60_000;
    writer.limits.wall_clock_ms = 3_000;
    let b = check(extra(10_000), Scope::under("club"), &log, |_| true)
        .register_native_verb("zz:root", root, passes_on("zz:write"))
        .register_native_verb("zz:write", writer, writes)
        .register_native_verb("club/{id}:onCreate", walled(VerbKind::Action, 1_000), raises("sold-out", "none left"));
    invoke(&host(b), "zz:root", "").expect("the write stands");
    let start = entered.lock().unwrap().expect("the writer ran");
    let seen = log.only();
    assert_eq!(seen.route, "club/x:onCreate");
    let writers = Duration::from_millis(3_000);
    assert_left(seen.time_left, writers);
    assert!(seen.deadline <= start + writers, "no later than the writer's wall");
}

/// A host whose commit reads the clock: creating an object walks its ancestry, which a passed deadline refuses.
fn guarded(b: HostBuilder) -> Site {
    host_with(b, Arc::new(MemStore::new()), |e| e.set_ancestry_guard(AncestryGuard::Objects))
}

/// An HTTP action is judged before its commit, so the commit runs the extra time too.
#[tokio::test]
async fn an_http_action_accepted_past_its_wall_still_commits() {
    if js_runner().is_none() {
        return;
    }
    for extra_ms in [0, EXTRA_MS] {
        let log = Log::default();
        let b = under_responses("club", &log, |_| {
            std::thread::sleep(PAST_WALL);
            true
        });
        let site = guarded(b.site_check_time_ms(extra_ms));
        let deploy = format!("kind=action&http=true&redirects=none&wall_ms={WALL_MS}");
        let src = r#"function handle(i){ obj.set("k", "v"); return {body: "\"ok\""}; }"#;
        js(&site, "club/x:run", &deploy, src).await;
        let r = post(&site, "club/x:run").await;
        let stored = get(&site, "club/x").await;
        if extra_ms == 0 {
            assert_late(&r);
            assert_eq!(stored.status, StatusCode::NOT_FOUND, "{}", stored.text);
        } else {
            assert_eq!(r.status, StatusCode::OK, "{}", r.text);
            assert_eq!(stored.json["k"], "v", "{}", stored.text);
        }
        assert_eq!(log.count(), 1, "extra_ms={extra_ms}");
    }
}

/// A script lifecycle hook that shows it ran by composing the witness.
const SCRIPT_HOOK: &str = r#"function invoke(i){ compose("zz:ran"); return {}; }"#;

fn hook_lines(layer: &CaptureLayer) -> Vec<String> {
    layer.events().iter().filter_map(|e| e.fields.get("message").filter(|m| m.starts_with("[hook ")).cloned()).collect()
}

/// An HTTP action on a `club` object that does `writes`, with a wall of `wall_ms`.
async fn walled_writer(site: &Site, writes: &str, wall_ms: u64) {
    let deploy = format!("kind=action&http=true&redirects=none&wall_ms={wall_ms}");
    let src = format!(r#"function handle(i){{ {writes}; return {{body: "\"ok\""}}; }}"#);
    js(site, "club/{id}:run", &deploy, &src).await;
}

/// The commit runs in the extra time; a hook it fires has only the passed wall, so it never starts.
#[tokio::test]
async fn a_hook_fired_by_a_commit_in_the_extra_time_does_not_run_and_is_logged() {
    if js_runner().is_none() {
        return;
    }
    let Some(component) = example("lifecycle-hook", "lifecycle_hook") else { return };
    let cells = [
        ("onCreate", false, r#"obj.set("k", "v")"#, Some("v")),
        ("onChange", true, r#"obj.set("k", "v")"#, Some("v")),
        ("onDelete", true, "obj.delete()", None),
    ];
    for (hook, exists, writes, left) in cells {
        for (script, late) in [(true, true), (true, false), (false, true), (false, false)] {
            let what = format!("{hook}, script={script}, late={late}");
            let (log, ran) = (Log::default(), Witness::default());
            // The control has a wide wall, so a slow machine cannot make its hook late.
            let (lasting, wall_ms) = if late { (PAST_WALL, WALL_MS) } else { (Duration::ZERO, 30_000) };
            let b = under_responses("club", &log, move |_| {
                std::thread::sleep(lasting);
                true
            });
            let site = guarded(ran.on(b.site_check_time_ms(EXTRA_MS)));
            if exists {
                put(&site, "club/x", "x");
            }
            let route = format!("club/{{id}}:{hook}");
            if script {
                js(&site, &route, "kind=action&calls=zz:ran", SCRIPT_HOOK).await;
            } else {
                upload(&site, &route, "application/wasm", "kind=action", component.clone()).await;
            }
            walled_writer(&site, writes, wall_ms).await;

            let layer = CaptureLayer::new();
            let _capture = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            tracing::callsite::rebuild_interest_cache();
            let r = post(&site, "club/x:run").await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            let stored = get(&site, "club/x").await;
            match left {
                Some(v) => assert_eq!(stored.json["k"], v, "{what}: {}", stored.text),
                None => assert_eq!(stored.status, StatusCode::NOT_FOUND, "{what}: {}", stored.text),
            }
            // The component records its event on `hooklog`.
            let ran = if script {
                ran.ran()
            } else {
                usize::from(get(&site, "hooklog").await.status != StatusCode::NOT_FOUND)
            };
            assert_eq!(ran, usize::from(!late), "{what}: how often the hook ran");
            let line = format!("[hook club/x:{hook}] not fired: {TIMED_OUT}");
            let lines = if late { vec![line] } else { Vec::new() };
            assert_eq!(hook_lines(&layer), lines, "{what}");
            assert_eq!(log.count(), 1, "{what}");
        }
    }
}

/// A composed action commits inside its caller's tree, so a hook it fires ends by the caller's wall, not its own.
#[tokio::test]
async fn a_hook_fired_past_a_composed_actions_own_wall_runs_within_its_callers() {
    if js_runner().is_none() {
        return;
    }
    let (log, ran) = (Log::default(), Witness::default());
    let b = under_responses("club", &log, |_| {
        std::thread::sleep(PAST_WALL);
        true
    });
    let mut root = composing(VerbKind::Action, &["club/x:run"]);
    (root.granted_data, root.limits.wall_clock_ms) = (true, 30_000);
    let b = ran.on(b.site_check_time_ms(EXTRA_MS)).register_native_verb("zz:root", root, passes_on("club/x:run"));
    let site = guarded(b);
    js(&site, "club/{id}:onCreate", "kind=action&calls=zz:ran", SCRIPT_HOOK).await;
    walled_writer(&site, r#"obj.set("k", "v")"#, WALL_MS).await;

    let layer = CaptureLayer::new();
    let _capture = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let r = post(&site, "zz:root").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(get(&site, "club/x").await.json["k"], "v");
    assert_eq!(ran.ran(), 1, "the hook ran");
    assert_eq!(hook_lines(&layer), Vec::<String>::new());
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn the_request_deadline_ends_the_extra_time_of_a_call() {
    let within = Duration::from_millis(2_500);
    for (lasting, status) in
        [(Duration::ZERO, StatusCode::OK), (Duration::from_millis(3_100), StatusCode::GATEWAY_TIMEOUT)]
    {
        let log = Log::default();
        let b = extra(30_000).register_site_check(Scope::under("club"), REV, slow(&log, lasting, true));
        let site = walled_function(b, true).await;
        let (got, text) = ending(&site, "/act/club:pick", within).await;
        assert_eq!(got, status, "{text}");
        assert_left_by(log.only().time_left, within, SECOND);
    }
}
