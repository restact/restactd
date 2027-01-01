//! Site checks on the answer of a plain action (ADR-0221): judged once as `action`, before the commit.
//!
//! cargo test -p restactd --lib site_checks_action
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

use crate::ancestry_guard::AncestryGuard;
use crate::site_checks::{Hook, Scope, SiteKind, SiteResult, Skip};
use crate::store::MemStore;
use crate::store::RegistrationRecord;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
use crate::{HostBuilder, RouteContext, RouteResponse};

const MARKER: &str = "kumquat";
const WORD: &str = "heron";
/// Conditional, then atomic-invocation.
const LEVELS: [bool; 2] = [false, true];
const MAX_JUDGED: usize = 12 * 1024 * 1024;
const EXTRA_MS: u32 = 5_000;
const WALL_MS: u64 = 1_500;
const PAST_WALL: Duration = Duration::from_millis(WALL_MS + 700);

/// A hook that names no kind an action could be.
fn judging(log: &Log, accept: impl Fn(&Seen) -> bool + Send + Sync + 'static) -> Hook {
    let log = log.clone();
    Hook::new(move |r: &SiteResult<'_>| accept(&log.record(r))).skip([Skip::Objects, Skip::Listings, Skip::Events])
}

fn judged(
    b: HostBuilder,
    scope: &str,
    log: &Log,
    accept: impl Fn(&Seen) -> bool + Send + Sync + 'static,
) -> HostBuilder {
    b.register_site_check(Scope::under(scope), REV, judging(log, accept))
}

fn club(log: &Log, accept: impl Fn(&Seen) -> bool + Send + Sync + 'static) -> HostBuilder {
    judged(HostBuilder::new(), "club", log, accept)
}

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

/// No string the check was shown holds [`MARKER`].
fn unmarked(s: &Seen) -> bool {
    !s.strings.as_ref().is_some_and(|all| all.iter().any(|t| t.contains(MARKER)))
}

fn level(atomic: bool, b: HostBuilder) -> Site {
    host_with(b, Arc::new(MemStore::new()), |e| e.set_atomic_invocation(atomic))
}

/// A JavaScript action whose body is `src`.
fn script(body: &str) -> String {
    format!("function invoke(i){{ {body} }}")
}

/// A statement returning `value` as JSON.
fn returns(value: &str) -> String {
    format!("return {};", serde_json::to_string(&json!(value).to_string()).unwrap())
}

fn writing(kind: VerbKind) -> NativeVerbSpec {
    let mut s = spec(kind);
    s.granted_data = true;
    s
}

fn walled(wall_ms: u64) -> NativeVerbSpec {
    let mut s = writing(VerbKind::Action);
    s.limits.wall_clock_ms = wall_ms;
    s
}

async fn seed(site: &Site, path: &str, members: Value) {
    let r = req(site, "PUT", &format!("/act/{path}"), &[], Some(members)).await;
    assert!(r.status.is_success(), "seed {path}: {} {}", r.status, r.text);
}

/// The stored members of `path`, `null` when nothing is there.
async fn members(site: &Site, path: &str) -> Value {
    let r = get(site, path).await;
    if r.status == StatusCode::NOT_FOUND {
        return Value::Null;
    }
    assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text);
    r.json
}

async fn declare(site: &Site, route: &str, properties: Value) {
    let uri = format!("/act/{}/props", route.replace('{', "%7B").replace('}', "%7D"));
    let r = req(site, "PUT", &uri, &[], Some(json!({ "dataProperties": properties }))).await;
    assert!(r.status.is_success(), "props {route}: {} {}", r.status, r.text);
}

fn content_type(r: &Resp) -> String {
    r.headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}

fn calls(log: &Log) -> Vec<(SiteKind, String)> {
    log.all().into_iter().map(|s| (s.kind, s.route)).collect()
}

fn action_of(route: &str) -> (SiteKind, String) {
    (SiteKind::Action, route.to_string())
}

/// Holds its first caller until released; later callers pass.
struct Gate {
    entered: Receiver<()>,
    release: Sender<()>,
}

fn gate() -> (Arc<dyn Fn() + Send + Sync>, Gate) {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(Some((entered_tx, release_rx)));
    let hold = Arc::new(move || {
        let first = held.lock().unwrap().take();
        if let Some((entered, release)) = first {
            entered.send(()).ok();
            release.recv_timeout(Duration::from_secs(30)).ok();
        }
    });
    (hold, Gate { entered, release })
}

impl Gate {
    async fn entered(&self) {
        for _ in 0..3000 {
            if self.entered.try_recv().is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("nothing reached the gate");
    }

    fn release(&self) {
        self.release.send(()).expect("still held");
    }
}

fn spawn_post(site: &Site, route: &str, key: Option<&'static str>) -> tokio::task::JoinHandle<Resp> {
    let (st, uri) = (site.st.clone(), format!("/act/{route}"));
    tokio::spawn(async move {
        let fields: Vec<(&str, &str)> = key.map(|k| ("idempotency-key", k)).into_iter().collect();
        stock(&st, "POST", &uri, Some(&token("alice")), &fields, Some(json!({}))).await
    })
}

async fn keyed(site: &Site, route: &str) -> Resp {
    req(site, "POST", &format!("/act/{route}"), &[("idempotency-key", "k-1")], Some(json!({}))).await
}

// ---- an accepted action ------------------------------------------------------------------------------

async fn assert_judged_as_the_unchecked_server(checked: &Site, plain: &Site, log: &Log, route: &str) {
    let want = post(plain, route).await;
    assert_eq!(want.status, StatusCode::OK, "control: {}", want.text);
    let r = post(checked, route).await;
    assert_eq!((r.status, &r.text, content_type(&r)), (want.status, &want.text, content_type(&want)));
    let cache = r.headers.get("cache-control").and_then(|v| v.to_str().ok()).unwrap_or_default();
    assert!(cache.contains("private"), "{cache}");
    let s = log.only();
    assert_eq!((s.kind, s.route.as_str(), s.media_type.as_str()), (SiteKind::Action, route, "application/json"));
    assert_eq!(s.bytes, want.text.as_bytes());
    assert_eq!(s.value, Some(json!(WORD)));
    assert_eq!((s.status, s.headers, s.code, s.message, s.name), (None, None, None, None, None));
}

#[tokio::test]
async fn uploaded_the_bytes_of_an_unchecked_server_private_judged_once_as_an_action() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let hooked = log.clone();
    // No `skip` at all.
    let hook = Hook::new(move |r: &SiteResult<'_>| unmarked(&hooked.record(r)));
    let checked = host(HostBuilder::new().register_site_check(Scope::under("club"), REV, hook));
    let plain = host(HostBuilder::new());
    for site in [&checked, &plain] {
        js(site, "club:go", "kind=action&produces=application/json", &script(&returns(WORD))).await;
    }
    assert_judged_as_the_unchecked_server(&checked, &plain, &log, "club:go").await;
}

#[tokio::test]
async fn native_the_same() {
    let log = Log::default();
    let verb = |b: HostBuilder| {
        let s = produces(VerbKind::Action, "application/json");
        b.register_native_verb("club:go", s, answers(json!(WORD).to_string()))
    };
    let (checked, plain) = (host(verb(club(&log, unmarked))), host(verb(HostBuilder::new())));
    assert_judged_as_the_unchecked_server(&checked, &plain, &log, "club:go").await;
}

// ---- what a refused, failed or late answer leaves ----------------------------------------------------

/// One action that makes each kind of write; `set-at-if` is refused at the call under atomic-invocation.
fn writes_all(word: &str) -> String {
    script(&format!(
        r#"obj.set("k", "own"); obj.set("count", "1"); obj.setAt("club/x", "k", "at");
        try {{ obj.setAtIf("club/w", "k", "new", "old"); }} catch (e) {{}}
        obj.removeAt("club/z", "gone"); obj.deleteAt("club/d"); publish("club/news", "ping", "{{}}");
        compose("kid:h"); {}"#,
        returns(word)
    ))
}

async fn writer(atomic: bool, b: HostBuilder, word: &str, extra: &str) -> Site {
    let site = level(atomic, b);
    for (path, m) in [
        ("club/a", json!({})),
        ("club/x", json!({})),
        ("club/w", json!({"k": "old"})),
        ("club/z", json!({"gone": 1})),
        ("club/d", json!({"k": 1})),
        ("club/news", json!({})),
        ("kid", json!({})),
    ] {
        seed(&site, path, m).await;
    }
    js(&site, "kid:h", "kind=action", &script(&format!(r#"obj.set("k", "child"); {}"#, returns("kid")))).await;
    let deploy = format!("kind=action&calls=kid:h&event=allow&produces=application/json{extra}");
    js(&site, "club/{id}:go", &deploy, &writes_all(word)).await;
    declare(&site, "club/{id}:go", json!([{"name": "count", "scope": "shared"}])).await;
    site
}

/// The shared property's value, which a read of no object shows.
fn shared_count(site: &Site) -> Value {
    let held = site.st.store.get_attrs("@shared/club/{id}").expect("read");
    serde_json::to_value(held).expect("json")["count"].clone()
}

async fn stored(site: &Site) -> Value {
    let mut all = serde_json::Map::new();
    for path in ["club/a", "club/x", "club/w", "club/z", "club/d", "kid"] {
        all.insert(path.to_string(), members(site, path).await);
    }
    all.insert("shared".to_string(), shared_count(site));
    Value::Object(all)
}

/// How many events the verb published; creating the topic's object published one of its own.
fn published(site: &Site) -> usize {
    site.exec.event_bus().subscribe("club/news", 0).0.iter().filter(|e| e.name == "ping").count()
}

fn all_written(atomic: bool) -> Value {
    json!({
        "club/a": {"k": "own"},
        "shared": "1",
        "club/x": {"k": "at"},
        "club/w": {"k": if atomic { "old" } else { "new" }},
        "club/z": {},
        "club/d": null,
        "kid": {"k": "child"},
    })
}

/// What a dropped action leaves: a finished child's write, and, outside atomic-invocation, what was written at
/// the call.
fn held_back(atomic: bool) -> Value {
    if !atomic {
        let mut left = all_written(false);
        left["club/a"] = json!({});
        left["shared"] = Value::Null;
        return left;
    }
    json!({
        "club/a": {},
        "shared": null,
        "club/x": {},
        "club/w": {"k": "old"},
        "club/z": {"gone": 1},
        "club/d": {"k": 1},
        "kid": {"k": "child"},
    })
}

#[tokio::test]
async fn control_accepted_every_write_lands() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let log = Log::default();
        let site = writer(atomic, club(&log, unmarked), WORD, "").await;
        let r = post(&site, "club/a:go").await;
        assert_eq!(r.status, StatusCode::OK, "atomic={atomic}: {}", r.text);
        assert_eq!(stored(&site).await, all_written(atomic), "atomic={atomic}");
        assert_eq!(published(&site), 1, "atomic={atomic}");
        assert_eq!(calls(&log), [action_of("club/a:go")], "atomic={atomic}");
    }
}

#[tokio::test]
async fn refused_its_own_object_and_the_shared_property_are_unchanged_the_rest_is_written() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let log = Log::default();
        let site = writer(atomic, club(&log, unmarked), MARKER, "").await;
        let r = post(&site, "club/a:go").await;
        assert_refused(&r);
        assert_absent(&r, MARKER);
        assert_eq!(stored(&site).await, held_back(atomic), "atomic={atomic}");
        // At this level the event waits for the commit, which a refused answer never reaches.
        assert_eq!(published(&site), usize::from(!atomic), "atomic={atomic}");
        assert_eq!(calls(&log), [action_of("club/a:go")], "atomic={atomic}");
    }
}

#[tokio::test]
async fn throws_500_and_the_same_store_as_a_refusal() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let site = writer(atomic, club(&Log::default(), |_| panic!("model down")), WORD, "").await;
        let r = post(&site, "club/a:go").await;
        assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
        assert_eq!(stored(&site).await, held_back(atomic), "atomic={atomic}");
        assert_eq!(published(&site), usize::from(!atomic), "atomic={atomic}");
    }
}

#[tokio::test]
async fn hangs_504_and_the_same_store() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let log = Log::default();
        let late = club(&log, |s| {
            outwait(s.deadline);
            true
        });
        let site = writer(atomic, late, WORD, "&wall_ms=4000").await;
        let r = post(&site, "club/a:go").await;
        assert_problem(&r, StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
        assert_eq!(log.count(), 1, "the check was reached, atomic={atomic}");
        assert_eq!(stored(&site).await, held_back(atomic), "atomic={atomic}");
        assert_eq!(published(&site), usize::from(!atomic), "atomic={atomic}");
    }
}

// ---- a native action ---------------------------------------------------------------------------------

async fn native_world(atomic: bool, word: &'static str) -> (Site, Arc<AtomicUsize>, Log) {
    let (saves, log) = (Arc::new(AtomicUsize::new(0)), Log::default());
    let host_side = saves.clone();
    let save: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ctx.set("n", "2")?;
        host_side.fetch_add(1, Ordering::SeqCst);
        Ok(json!(word).to_string().into_bytes())
    });
    let mut s = writing(VerbKind::Action);
    s.produces = Some("application/json".into());
    let b = club(&log, unmarked).register_native_verb("club/{id}:save", s, save);
    let site = level(atomic, b);
    seed(&site, "club/rules", json!({"n": "1"})).await;
    (site, saves, log)
}

#[tokio::test]
async fn native_control_accepted_the_object_and_the_hosts_variable_change() {
    for atomic in LEVELS {
        let (site, saves, log) = native_world(atomic, WORD).await;
        let r = post(&site, "club/rules:save").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(members(&site, "club/rules").await, json!({"n": "2"}), "atomic={atomic}");
        assert_eq!(saves.load(Ordering::SeqCst), 1);
        assert_eq!(calls(&log), [action_of("club/rules:save")]);
    }
}

#[tokio::test]
async fn native_refused_the_object_is_unchanged_the_hosts_variable_is_not() {
    for atomic in LEVELS {
        let (site, saves, _) = native_world(atomic, MARKER).await;
        let r = post(&site, "club/rules:save").await;
        assert_refused(&r);
        assert_absent(&r, MARKER);
        assert_eq!(members(&site, "club/rules").await, json!({"n": "1"}), "atomic={atomic}");
        assert_eq!(saves.load(Ordering::SeqCst), 1);
    }
}

// ---- an action that returns no bytes -----------------------------------------------------------------

fn assert_empty_judged(r: &Resp, log: &Log) -> Seen {
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, ""));
    let s = log.only();
    assert_eq!((s.kind, s.value.clone(), s.strings.clone()), (SiteKind::Action, None, Some(Vec::new())));
    s
}

#[tokio::test]
async fn an_empty_answer_is_judged_with_no_value_200_and_the_write_is_there() {
    if js_runner().is_none() {
        return;
    }
    let cells = [
        ("declared JSON", "&produces=application/json", Some("application/json")),
        ("declared text/plain", "&produces=text/plain", Some("text/plain")),
        ("with no produces", "", None),
    ];
    for atomic in LEVELS {
        for (what, declared, media) in cells {
            let log = Log::default();
            let site = level(atomic, club(&log, accept));
            seed(&site, "club/a", json!({})).await;
            let src = script(r#"obj.set("k", "own"); return "";"#);
            js(&site, "club/{id}:go", &format!("kind=action{declared}"), &src).await;
            let r = post(&site, "club/a:go").await;
            assert_eq!(members(&site, "club/a").await, json!({"k": "own"}), "{what}, atomic={atomic}");
            let s = assert_empty_judged(&r, &log);
            // Undeclared: what the answer is served as.
            let want = media.map_or_else(|| content_type(&r), str::to_string);
            assert!(!want.is_empty() && s.media_type.starts_with(&want), "{what}: {} / {want}", s.media_type);
        }
    }
}

#[tokio::test]
async fn a_native_empty_answer_declared_json_is_judged_with_no_value() {
    let log = Log::default();
    let mut s = writing(VerbKind::Action);
    s.produces = Some("application/json".into());
    let save: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "own")?;
        Ok(Vec::new())
    });
    let site = host(club(&log, accept).register_native_verb("club/{id}:go", s, save));
    let r = post(&site, "club/a:go").await;
    assert_eq!(members(&site, "club/a").await, json!({"k": "own"}));
    assert_empty_judged(&r, &log);
}

// ---- what an action may not answer -------------------------------------------------------------------

#[tokio::test]
async fn json_that_is_not_one_strict_value_is_refused_without_a_check() {
    if js_runner().is_none() {
        return;
    }
    let bodies = [format!(r#"["{MARKER}","#), format!(r#"{{"a":1,"a":"{MARKER}"}}"#)];
    for atomic in LEVELS {
        for body in &bodies {
            let log = Log::default();
            let site = level(atomic, club(&log, accept));
            seed(&site, "club/a", json!({})).await;
            let src = script(&format!(r#"obj.set("k", "own"); return {};"#, serde_json::to_string(body).unwrap()));
            js(&site, "club/{id}:go", "kind=action&produces=application/json", &src).await;
            let r = post(&site, "club/a:go").await;
            assert_refused(&r);
            assert_absent(&r, MARKER);
            assert_eq!(log.count(), 0, "{body}");
            assert_eq!(members(&site, "club/a").await, json!({}), "{body}, atomic={atomic}");
        }
    }
}

#[tokio::test]
async fn a_body_of_12_mib_plus_0_or_1_byte() {
    for atomic in LEVELS {
        for over in [0, 1] {
            let log = Log::default();
            let big: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
                ctx.set("k", "own")?;
                Ok(vec![b'a'; MAX_JUDGED + over])
            });
            let mut s = walled(60_000);
            s.produces = Some("text/plain".into());
            let site = level(atomic, club(&log, accept).register_native_verb("club/{id}:go", s, big));
            let r = post(&site, "club/a:go").await;
            let what = format!("over={over}, atomic={atomic}");
            if over == 0 {
                assert_eq!((r.status, r.text.len()), (StatusCode::OK, MAX_JUDGED), "{what}");
                assert_eq!(members(&site, "club/a").await, json!({"k": "own"}), "{what}");
            } else {
                assert_eq!(
                    (r.status, &r.json["restact_code"]),
                    (StatusCode::INTERNAL_SERVER_ERROR, &json!("internal"))
                );
                assert_eq!(members(&site, "club/a").await, Value::Null, "{what}");
            }
            assert_eq!(log.count(), 1 - over, "{what}");
        }
    }
}

// ---- an Idempotency-Key ------------------------------------------------------------------------------

#[tokio::test]
async fn a_refusal_releases_the_claim_the_accepted_answer_is_then_replayed_unjudged() {
    for native in [true, false] {
        if !native && js_runner().is_none() {
            continue;
        }
        let (log, ran, allow) = (Log::default(), Witness::default(), Arc::new(AtomicBool::new(false)));
        let rule = allow.clone();
        let mut b = ran.on(club(&log, move |_| rule.load(Ordering::SeqCst)));
        if native {
            let go: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
                ctx.compose(WITNESS, Vec::new())?;
                Ok(br#""done""#.to_vec())
            });
            b = b.register_native_verb("club:go", composing(VerbKind::Action, &[WITNESS]), go);
        }
        let site = host(b);
        if !native {
            let src = script(&format!(r#"compose("zz:ran"); {}"#, returns("done")));
            js(&site, "club:go", "kind=action&calls=zz:ran", &src).await;
        }
        assert_refused(&keyed(&site, "club:go").await);
        allow.store(true, Ordering::SeqCst);
        let second = keyed(&site, "club:go").await;
        assert_eq!(second.status, StatusCode::OK, "native={native}: {}", second.text);
        let third = keyed(&site, "club:go").await;
        assert_eq!((third.status, &third.text), (StatusCode::OK, &second.text), "native={native}");
        assert_eq!(ran.ran(), 2, "the repeat did not run, native={native}");
        assert_eq!(log.count(), 2, "the replay is not judged, native={native}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_request_while_the_check_is_pending_is_409() {
    let (log, ran) = (Log::default(), Witness::default());
    let (hold, held) = gate();
    let go: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.compose(WITNESS, Vec::new())?;
        Ok(b"{}".to_vec())
    });
    let b = ran.on(club(&log, move |_| {
        hold();
        true
    }));
    let site = host(b.register_native_verb("club:go", composing(VerbKind::Action, &[WITNESS]), go));
    let first = spawn_post(&site, "club:go", Some("k-1"));
    held.entered().await;
    let r = keyed(&site, "club:go").await;
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::CONFLICT, &json!("request-in-flight")), "{}", r.text);
    held.release();
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    assert_eq!(ran.ran(), 1);
}

#[tokio::test]
async fn a_core_with_a_stricter_rule_replays_the_answer_the_ledger_holds() {
    let runs = Arc::new(AtomicUsize::new(0));
    let verb = |b: HostBuilder| {
        let counted = runs.clone();
        let go: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(br#""done""#.to_vec())
        });
        b.register_native_verb("club:go", spec(VerbKind::Action), go)
    };
    let lax = host(verb(club(&Log::default(), accept)));
    let first = keyed(&lax, "club:go").await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let log = Log::default();
    let shared = lax.st.shared.clone();
    let strict = host_tuned(verb(club(&log, refuse)), Arc::new(MemStore::new()), |_| {}, |st| st.shared = shared);
    let replay = keyed(&strict, "club:go").await;
    assert_eq!((replay.status, &replay.text), (StatusCode::OK, &first.text));
    assert_eq!((runs.load(Ordering::SeqCst), log.count()), (1, 0), "neither ran nor judged");
    assert_refused(&post(&strict, "club:go").await);
}

// ---- a parent of a refused child action --------------------------------------------------------------

async fn family(atomic: bool, native: bool, passes: bool, word: &'static str) -> (Site, Log) {
    let log = Log::default();
    let mut b = club(&log, unmarked);
    if native {
        let kid: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
            ctx.set("k", "child")?;
            Ok(json!(word).to_string().into_bytes())
        });
        let parent: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
            ctx.set("k", "parent")?;
            match ctx.compose("club/kid:h", Vec::new()) {
                Err(e) if !passes => Ok(json!(e.code).to_string().into_bytes()),
                other => other,
            }
        });
        let mut s = composing(VerbKind::Action, &["club/kid:h"]);
        s.granted_data = true;
        b = b.register_native_verb("club/kid:h", writing(VerbKind::Action), kid);
        b = b.register_native_verb("club/top:h", s, parent);
    }
    let site = level(atomic, b);
    for path in ["club/top", "club/kid"] {
        seed(&site, path, json!({})).await;
    }
    if !native {
        let kid = script(&format!(r#"obj.set("k", "child"); {}"#, returns(word)));
        js(&site, "club/kid:h", "kind=action&produces=application/json", &kid).await;
        let call = if passes {
            r#"return compose("club/kid:h");"#
        } else {
            r#"try { return compose("club/kid:h"); } catch (e) { return JSON.stringify(String(e.message).split("\u{1}")[2]); }"#
        };
        let parent = script(&format!(r#"obj.set("k", "parent"); {call}"#));
        js(&site, "club/top:h", "kind=action&calls=club/kid:h&produces=application/json", &parent).await;
    }
    (site, log)
}

async fn pair(site: &Site) -> [Value; 2] {
    [members(site, "club/top").await, members(site, "club/kid").await]
}

/// The cells of a family: level, and which tier.
fn families() -> Vec<(bool, bool)> {
    let tiers: &[bool] = if js_runner().is_some() { &[true, false] } else { &[true] };
    LEVELS.into_iter().flat_map(|atomic| tiers.iter().map(move |native| (atomic, *native))).collect()
}

#[tokio::test]
async fn control_an_accepted_child_writes_and_so_does_its_parent() {
    for (atomic, native) in families() {
        for passes in [false, true] {
            let what = format!("atomic={atomic}, native={native}, passes={passes}");
            let (site, _) = family(atomic, native, passes, WORD).await;
            let r = post(&site, "club/top:h").await;
            assert_eq!((r.status, &r.json), (StatusCode::OK, &json!(WORD)), "{what}: {}", r.text);
            assert_eq!(pair(&site).await, [json!({"k": "parent"}), json!({"k": "child"})], "{what}");
        }
    }
}

#[tokio::test]
async fn catches_it_the_parents_answer_is_judged_and_its_write_commits_the_childs_is_gone() {
    for (atomic, native) in families() {
        let what = format!("atomic={atomic}, native={native}");
        let (site, log) = family(atomic, native, false, MARKER).await;
        let r = post(&site, "club/top:h").await;
        assert_eq!((r.status, &r.json), (StatusCode::OK, &json!("result-refused")), "{what}: {}", r.text);
        assert_eq!(pair(&site).await, [json!({"k": "parent"}), json!({})], "{what}");
        assert_eq!(calls(&log), [action_of("club/kid:h"), action_of("club/top:h")], "{what}");
    }
}

#[tokio::test]
async fn passes_it_on_422_result_refused_and_neither_writes() {
    for (atomic, native) in families() {
        let what = format!("atomic={atomic}, native={native}");
        let (site, _) = family(atomic, native, true, MARKER).await;
        let r = post(&site, "club/top:h").await;
        assert_refused(&r);
        assert_absent(&r, MARKER);
        assert_eq!(pair(&site).await, [json!({}), json!({})], "{what}");
    }
}

// ---- another writer while the check is pending -------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_object_both_writes_are_in_it() {
    for atomic in LEVELS {
        let (hold, held) = gate();
        let sets = |name: &'static str, value: &'static str| -> NativeHandler {
            Arc::new(move |ctx: &mut NativeCtx| {
                ctx.set(name, value)?;
                Ok(b"{}".to_vec())
            })
        };
        let b = club(&Log::default(), move |_| {
            hold();
            true
        })
        .register_native_verb("club/{id}:mine", writing(VerbKind::Action), sets("mine", "one"))
        .register_native_verb("club/{id}:theirs", writing(VerbKind::Action), sets("theirs", "two"));
        let site = level(atomic, b);
        seed(&site, "club/a", json!({})).await;
        let first = spawn_post(&site, "club/a:mine", None);
        held.entered().await;
        assert_eq!(members(&site, "club/a").await, json!({}), "held until the verdict, atomic={atomic}");
        assert_eq!(post(&site, "club/a:theirs").await.status, StatusCode::OK);
        held.release();
        assert_eq!(first.await.unwrap().status, StatusCode::OK, "atomic={atomic}");
        assert_eq!(members(&site, "club/a").await, json!({"mine": "one", "theirs": "two"}), "atomic={atomic}");
    }
}

/// Two actions set one shared property; the first is held after its write, in the check or in the verb itself,
/// while the second runs. Answers the first's status and the value left.
async fn shared_race(atomic: bool, checked: bool) -> (StatusCode, Value) {
    let (hold, held) = gate();
    let waits = hold.clone();
    let b = if checked {
        club(&Log::default(), move |_| {
            hold();
            true
        })
    } else {
        HostBuilder::new()
    };
    let wait: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
        if !checked {
            waits();
        }
        Ok(b"0".to_vec())
    });
    let site = level(atomic, b.register_native_verb("zz:hold", spec(VerbKind::Function), wait));
    seed(&site, "club/a", json!({})).await;
    for (route, n, then) in [("club/{id}:one", "1", r#"compose("zz:hold");"#), ("club/{id}:five", "5", "")] {
        let src = script(&format!(r#"obj.set("count", "{n}"); {then} return "{{}}";"#));
        js(&site, route, "kind=action&calls=zz:hold", &src).await;
    }
    declare(&site, "club/{id}:one", json!([{"name": "count", "scope": "shared"}])).await;
    let first = spawn_post(&site, "club/a:one", None);
    held.entered().await;
    let second = post(&site, "club/a:five").await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text);
    held.release();
    let first = first.await.unwrap();
    (first.status, shared_count(&site))
}

/// The last commit wins, with a check pending as without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_shared_property_the_check_changes_nothing_the_last_commit_wins() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        for checked in [false, true] {
            let left = shared_race(atomic, checked).await;
            assert_eq!(left, (StatusCode::OK, json!("1")), "atomic={atomic}, checked={checked}");
        }
    }
}

// ---- an action taken by accessor ---------------------------------------------------------------------

#[tokio::test]
async fn a_put_taken_by_the_update_accessor_is_judged_as_its_action() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        for (word, status, n) in [(WORD, StatusCode::OK, "2"), (MARKER, StatusCode::UNPROCESSABLE_ENTITY, "1")] {
            let log = Log::default();
            let site = level(atomic, club(&log, unmarked));
            seed(&site, "club/fido", json!({"n": "1"})).await;
            let src = script(&format!(r#"obj.set("n", "2"); {}"#, returns(word)));
            js(&site, "club/{id}:update", "kind=action&produces=application/json", &src).await;
            let r = req(&site, "PUT", "/act/club/fido", &[], Some(json!({"n": "9"}))).await;
            assert_eq!(r.status, status, "{}", r.text);
            if status == StatusCode::UNPROCESSABLE_ENTITY {
                assert_refused(&r);
                assert_absent(&r, MARKER);
                assert_eq!(r.json["restact_verb"], ":update", "as every problem of an accessor's answer");
            }
            assert_eq!(members(&site, "club/fido").await, json!({"n": n}), "atomic={atomic}");
            assert_eq!(calls(&log), [action_of("club/fido:update")], "atomic={atomic}");
        }
    }
}

// ---- the other doors to an action that runs as its owner ---------------------------------------------

/// An action of alice that runs as her, on a host with a custom route that invokes it.
async fn owned(atomic: bool) -> (Site, Log, axum::Router) {
    let log = Log::default();
    let mut b = club(&log, unmarked).register_route(
        "GET",
        "/x",
        Arc::new(|rc: RouteContext| {
            let said = match rc.exec.invoke("club/a:h", None, rc.caller(), Vec::new()) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => format!("{}|{}", e.code, e.message),
            };
            Ok(RouteResponse::json(said.into_bytes()))
        }),
    );
    let routes = b.take_routes();
    let site = level(atomic, b);
    // Only its owner may write `club/y`, so a write there shows the frame ran as alice.
    seed(&site, "club/a", json!({})).await;
    seed(&site, "club/y", json!({})).await;
    let src = script(&format!(r#"obj.set("k", "own"); obj.setAt("club/y", "k", "as alice"); {}"#, returns(MARKER)));
    js(&site, "club/a:h", "kind=action&runs_as=owner&produces=application/json", &src).await;
    let router = crate::build_router(site.st.clone(), routes);
    (site, log, router)
}

async fn assert_ran_as_the_owner(site: &Site, log: &Log, atomic: bool) {
    let y = if atomic { json!({}) } else { json!({"k": "as alice"}) };
    assert_eq!(members(site, "club/y").await, y, "atomic={atomic}");
    assert_eq!(members(site, "club/a").await, json!({}), "atomic={atomic}");
    let seen: Vec<_> = log.all().into_iter().map(|s| (s.kind, s.caller.subject)).collect();
    assert_eq!(seen, [(SiteKind::Action, Some("bob".to_string()))]);
}

#[tokio::test]
async fn over_http_an_action_run_as_its_owner_is_judged_for_its_caller() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let (site, log, _) = owned(atomic).await;
        let r = stock(&site.st, "POST", "/act/club/a:h", Some(&token("bob")), &[], Some(json!({}))).await;
        assert_refused(&r);
        assert_absent(&r, MARKER);
        assert_ran_as_the_owner(&site, &log, atomic).await;
    }
}

#[tokio::test]
async fn call_action_is_an_error_with_the_code() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let (site, log, _) = owned(atomic).await;
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "call_action", "arguments": {"route": "club/a:h", "input": {}}}});
        let fields = [
            ("host", "localhost"),
            ("accept", "application/json, text/event-stream"),
            ("mcp-protocol-version", "2025-11-25"),
        ];
        let r = stock(&site.st, "POST", "/mcp", Some(&token("bob")), &fields, Some(body)).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.json["result"]["isError"], true, "{}", r.text);
        assert_eq!(r.json["result"]["structuredContent"]["restact_code"], "result-refused", "{}", r.text);
        assert_absent(&r, MARKER);
        assert_ran_as_the_owner(&site, &log, atomic).await;
    }
}

#[tokio::test]
async fn an_invoke_from_a_custom_route_gets_result_refused() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        let (site, log, router) = owned(atomic).await;
        let r = crate::tests::grants_tests::send(router, "GET", "/x", Some(&token("bob")), None).await;
        assert_eq!(r.text, format!("result-refused|{REFUSED}"));
        assert_ran_as_the_owner(&site, &log, atomic).await;
    }
}

// ---- an HTTP action stays a response; a named skip ---------------------------------------------------

/// An HTTP action answering [`MARKER`] under a check that refuses everything and names `skips`.
async fn http_action(skips: &[Skip]) -> (Resp, Log) {
    let log = Log::default();
    let hooked = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        hooked.record(r);
        false
    })
    .skip(skips.iter().copied());
    let site = host(HostBuilder::new().register_site_check(Scope::under("club"), REV, hook));
    let src = format!(r#"function handle(i){{ return {{body: "\"{MARKER}\""}}; }}"#);
    js(&site, "club:h", "kind=action&http=true&redirects=none", &src).await;
    (post(&site, "club:h").await, log)
}

#[tokio::test]
async fn an_http_action_is_judged_once_as_a_response_whether_or_not_actions_are_skipped() {
    if js_runner().is_none() {
        return;
    }
    let skips: [&[Skip]; 2] = [&[], &[Skip::Actions]];
    for skips in skips {
        let (r, log) = http_action(skips).await;
        assert_refused(&r);
        assert_eq!(calls(&log), [(SiteKind::Response, "club:h".to_string())], "{skips:?}");
    }
}

#[tokio::test]
async fn an_http_action_is_not_judged_again_as_an_action_where_responses_are_skipped() {
    if js_runner().is_none() {
        return;
    }
    let (r, log) = http_action(&[Skip::Responses]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(log.count(), 0);
}

#[tokio::test]
async fn a_check_that_skips_actions_leaves_the_answer_unjudged() {
    let log = Log::default();
    let hooked = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        hooked.record(r);
        false
    })
    .skip([Skip::Actions]);
    let go: NativeHandler = answers(json!(MARKER).to_string());
    let b = HostBuilder::new().register_site_check(Scope::under("club"), REV, hook);
    let site = host(b.register_native_verb("club:go", spec(VerbKind::Action), go));
    let r = post(&site, "club:go").await;
    assert_eq!((r.status, r.json), (StatusCode::OK, json!(MARKER)));
    assert_eq!(log.count(), 0);
}

#[tokio::test]
async fn an_actions_answer_is_sent_when_accepted_and_refused_with_the_marker() {
    if js_runner().is_none() {
        return;
    }
    let site = host(club(&Log::default(), unmarked));
    let answer =
        |word: &str| script(&format!("return {};", serde_json::to_string(&json!([word]).to_string()).unwrap()));
    js(&site, "club:act", "kind=action&produces=application/json", &answer("a heron")).await;
    let r = post(&site, "club:act").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, r#"["a heron"]"#));
    js(&site, "club:act", "kind=action&produces=application/json", &answer(&format!("a {MARKER}"))).await;
    let r = post(&site, "club:act").await;
    assert_refused(&r);
    assert_absent(&r, MARKER);
}

// ---- operations, firings, lifecycle hooks and stored refusals ----------------------------------------

/// Starts `route` as an operation and answers it once done.
async fn operation(site: &Site, route: &str) -> (String, Value) {
    let uri = format!("/act/{route}");
    let started = req(site, "POST", &uri, &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.text);
    let name = started.json["name"].as_str().expect("name").to_string();
    for _ in 0..3000 {
        let r = req(site, "GET", &format!("/{name}"), &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        if r.json["done"] == true {
            return (name, r.json);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{name} never settled");
}

fn saver(b: HostBuilder, word: &str) -> HostBuilder {
    let body = json!(word).to_string();
    let save: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ctx.set("k", "v")?;
        Ok(body.clone().into_bytes())
    });
    b.register_native_verb("club/{id}:save", writing(VerbKind::Action), save)
}

#[tokio::test]
async fn a_refused_operation_stores_the_refusal() {
    for atomic in LEVELS {
        let log = Log::default();
        let site = level(atomic, saver(club(&log, unmarked), MARKER));
        let (_, done) = operation(&site, "club/a:save").await;
        assert_eq!(done["error"]["restact_code"], "result-refused", "{done}");
        assert_eq!(done["error"]["detail"], REFUSED, "{done}");
        assert!(!done.to_string().contains(MARKER), "{done}");
        assert_eq!(members(&site, "club/a").await, Value::Null, "atomic={atomic}");
        assert_eq!(calls(&log), [action_of("club/a:save")]);
    }
}

#[tokio::test]
async fn an_operation_poll_calls_no_hook() {
    for word in [WORD, MARKER] {
        let log = Log::default();
        let site = host(saver(club(&log, unmarked), word));
        let (name, done) = operation(&site, "club/a:save").await;
        assert_eq!(calls(&log), [action_of("club/a:save")], "judged when it ran: {done}");
        for uri in [format!("/{name}"), format!("/{name}"), "/operations".to_string()] {
            assert_eq!(req(&site, "GET", &uri, &[], None).await.status, StatusCode::OK);
        }
        assert_eq!(log.count(), 1, "{word}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_firing_records_application_error() {
    for (word, last, code) in [(WORD, "ok", None), (MARKER, "error", Some("application-error"))] {
        let log = Log::default();
        let go = answers(json!(word).to_string());
        let site = host(club(&log, unmarked).register_native_verb("club:tick", spec(VerbKind::Action), go));
        let v = json!({"id": "sch-act1", "kind": "schedule", "owner": "alice", "target": "club:tick",
            "interval_seconds": 10, "created_at_unix": 0, "last_fired_unix": 0});
        let rec: RegistrationRecord = serde_json::from_value(v).expect("record");
        site.st.regs.store.put_registration(&rec).expect("persist");
        site.st.regs.test_insert(rec);
        assert_eq!(crate::registrations::fire_due_schedules(&site.st, 1000).await, 1, "the schedule fired");
        site.st.regs.firings_idle().await;
        assert_eq!(calls(&log), [action_of("club:tick")]);
        let outcome = site.st.regs.snapshot()["sch-act1"].outcome.clone();
        assert_eq!((outcome.last.as_deref(), outcome.error_code.as_deref()), (Some(last), code), "{word}");
    }
}

#[tokio::test]
async fn a_refused_lifecycle_hook_verb_writes_nothing() {
    if js_runner().is_none() {
        return;
    }
    for atomic in LEVELS {
        for (word, seen) in [(WORD, json!("yes")), (MARKER, Value::Null)] {
            let log = Log::default();
            let site = level(atomic, club(&log, unmarked));
            seed(&site, "club/h1", json!({"n": "1"})).await;
            let src = script(&format!(r#"obj.set("seen", "yes"); {}"#, returns(word)));
            js(&site, "club/{id}:onChange", "kind=action&produces=application/json", &src).await;
            seed(&site, "club/h1", json!({"n": "2"})).await;
            let stored = members(&site, "club/h1").await;
            assert_eq!(stored["n"], "2", "the write that fired it stands");
            assert_eq!(stored["seen"], seen, "atomic={atomic}: {stored}");
            // An accepted write of the hook verb fires it again, to the depth limit; a refused one writes nothing.
            let firings = if word == WORD { 4 } else { 1 };
            assert_eq!(calls(&log), vec![action_of("club/h1:onChange"); firings], "every firing was judged");
        }
    }
}

/// The type the outer action chose is about its own answer, not about that of a lifecycle hook it fires.
#[tokio::test]
async fn a_lifecycle_hooks_answer_is_judged_under_its_own_type() {
    let cases = [
        ("application/json", "text/plain", "ok", None),
        ("text/html", "application/json", r#""ok""#, Some(json!("ok"))),
    ];
    for &native in tiers() {
        for (outer, own, answer, value) in cases.clone() {
            let what = format!("native={native}, {own} under {outer}");
            let log = Log::default();
            let go: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
                ctx.set_content_type(outer);
                ctx.set("k", "v")?;
                Ok(b"{}".to_vec())
            });
            let mut b = club(&log, accept).register_native_verb("club/{id}:run", walled(30_000), go);
            if native {
                let mut hook = writing(VerbKind::Action);
                hook.produces = Some(own.to_string());
                let run: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
                    ctx.set("seen", "yes")?;
                    Ok(answer.as_bytes().to_vec())
                });
                b = b.register_native_verb("club/{id}:onCreate", hook, run);
            }
            let site = host(b);
            if !native {
                let answer = serde_json::to_string(answer).unwrap();
                let src = script(&format!(r#"obj.set("seen", "yes"); return {answer};"#));
                js(&site, "club/{id}:onCreate", &format!("kind=action&produces={own}"), &src).await;
            }
            let r = post(&site, "club/h1:run").await;
            assert_eq!((r.status, content_type(&r).as_str()), (StatusCode::OK, outer), "{what}: {}", r.text);
            assert_eq!(calls(&log), [action_of("club/h1:run"), action_of("club/h1:onCreate")], "{what}");
            let hook = log.last();
            assert_eq!((hook.media_type.as_str(), hook.value), (own, value), "{what}");
            assert_eq!(members(&site, "club/h1").await, json!({"k": "v", "seen": "yes"}), "{what}");
        }
    }
}

/// The answer goes out under the type that was judged: a lifecycle hook that the commit fires cannot change it.
#[tokio::test]
async fn a_lifecycle_hook_does_not_change_the_type_of_the_answer_that_was_judged() {
    let log = Log::default();
    let mut run = walled(30_000);
    run.produces = Some("text/plain".to_string());
    let go: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "v")?;
        Ok(b"ok".to_vec())
    });
    let hook: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_content_type("text/html");
        Ok(b"{}".to_vec())
    });
    let site = host(club(&log, accept).register_native_verb("club/{id}:run", run, go).register_native_verb(
        "club/{id}:onCreate",
        writing(VerbKind::Action),
        hook,
    ));
    // The second answer is the stored replay.
    for _ in 0..2 {
        let r = keyed(&site, "club/h1:run").await;
        assert_eq!((r.status, content_type(&r).as_str()), (StatusCode::OK, "text/plain"), "{}", r.text);
    }
    assert_eq!(calls(&log), [action_of("club/h1:run"), action_of("club/h1:onCreate")], "the hook ran, once");
}

#[tokio::test]
async fn a_property_refusal_is_still_replayed_for_its_key() {
    if js_runner().is_none() {
        return;
    }
    let (log, ran) = (Log::default(), Witness::default());
    let site = host(ran.on(club(&log, accept)));
    let src = script(r#"compose("zz:ran"); try { obj.set("locked", "v"); } catch (e) {} return "{}";"#);
    js(&site, "club/{id}:go", "kind=action&calls=zz:ran", &src).await;
    declare(&site, "club/{id}:go", json!([{"name": "locked", "acl": {"write": ["sub:nobody"]}}])).await;
    for _ in 0..2 {
        let r = keyed(&site, "club/a:go").await;
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::FORBIDDEN, &json!("forbidden")), "{}", r.text);
    }
    assert_eq!(ran.ran(), 1, "the refusal was replayed");
    assert_eq!(calls(&log), [(SiteKind::Error, "club/a:go".to_string())], "judged once, as the error it is");
}

// ---- the extra time ----------------------------------------------------------------------------------

/// A commit under the ancestor guard reads the clock.
fn guarded(b: HostBuilder) -> Site {
    host_with(b, Arc::new(MemStore::new()), |e| e.set_ancestry_guard(AncestryGuard::Objects))
}

fn slow(log: &Log, extra_ms: u32, lasting: Duration) -> HostBuilder {
    let b = club(log, move |_| {
        std::thread::sleep(lasting);
        true
    });
    if extra_ms == 0 {
        b
    } else {
        b.site_check_time_ms(extra_ms)
    }
}

/// A host with the action `club/{id}:run`, which writes its own object and has `wall_ms` of wall.
async fn run_writer(native: bool, wall_ms: u64, b: HostBuilder) -> Site {
    if native {
        let go: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            ctx.set("k", "v")?;
            Ok(b"{}".to_vec())
        });
        return guarded(b.register_native_verb("club/{id}:run", walled(wall_ms), go));
    }
    let site = guarded(b);
    let src = script(r#"obj.set("k", "v"); return "{}";"#);
    js(&site, "club/{id}:run", &format!("kind=action&wall_ms={wall_ms}"), &src).await;
    site
}

fn tiers() -> &'static [bool] {
    if js_runner().is_some() {
        &[true, false]
    } else {
        &[true]
    }
}

#[tokio::test]
async fn an_action_accepted_past_its_wall_but_within_the_extra_time_is_200_and_stored() {
    for &native in tiers() {
        let log = Log::default();
        let site = run_writer(native, WALL_MS, slow(&log, EXTRA_MS, PAST_WALL)).await;
        let r = post(&site, "club/x:run").await;
        assert_eq!(r.status, StatusCode::OK, "native={native}: {}", r.text);
        assert_eq!(members(&site, "club/x").await, json!({"k": "v"}), "native={native}");
        assert_eq!(log.count(), 1);
    }
}

#[tokio::test]
async fn the_same_action_without_the_extra_time_is_504_and_nothing_is_stored() {
    for &native in tiers() {
        let log = Log::default();
        let site = run_writer(native, WALL_MS, slow(&log, 0, PAST_WALL)).await;
        let r = post(&site, "club/x:run").await;
        assert_problem(&r, StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
        assert_eq!(members(&site, "club/x").await, Value::Null, "native={native}");
        assert_eq!(log.count(), 1);
    }
}

/// The rule is tightened while the check is asked, so only the commit, past the wall, can refuse the write.
#[tokio::test]
async fn a_property_refusal_by_a_commit_in_the_extra_time_keeps_its_code_and_is_replayed() {
    if js_runner().is_none() {
        return;
    }
    for native in [true, false] {
        let (log, ran) = (Log::default(), Witness::default());
        let (hold, held) = gate();
        let checked = club(&log, move |s| {
            if s.kind == SiteKind::Action {
                hold();
                std::thread::sleep(PAST_WALL);
            }
            true
        });
        let mut b = ran.on(checked.site_check_time_ms(20_000));
        if native {
            let mut run = walled(WALL_MS);
            run.granted_compose = true;
            run.allowed_calls = [WITNESS.to_string()].into();
            let go: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
                ctx.compose(WITNESS, Vec::new())?;
                ctx.set("locked", "v")?;
                Ok(b"{}".to_vec())
            });
            b = b.register_native_verb("club/{id}:run", run, go);
        }
        let site = host(b);
        if !native {
            let src = script(r#"compose("zz:ran"); obj.set("locked", "v"); return "{}";"#);
            js(&site, "club/{id}:run", &format!("kind=action&calls=zz:ran&wall_ms={WALL_MS}"), &src).await;
        }
        js(&site, "club/{id}:rule", "kind=function", &script(r#"return "{}";"#)).await;

        let first = spawn_post(&site, "club/a:run", Some("k-1"));
        held.entered().await;
        declare(&site, "club/{id}:rule", json!([{"name": "locked", "acl": {"write": ["sub:nobody"]}}])).await;
        held.release();
        for r in [first.await.unwrap(), keyed(&site, "club/a:run").await] {
            let got = (r.status, &r.json["restact_code"]);
            assert_eq!(got, (StatusCode::FORBIDDEN, &json!("forbidden")), "native={native}: {}", r.text);
        }
        assert_eq!(ran.ran(), 1, "native={native}: the refusal was replayed");
        let judged = [action_of("club/a:run"), (SiteKind::Error, "club/a:run".to_string())];
        assert_eq!(calls(&log), judged, "native={native}");
        assert_eq!(members(&site, "club/a").await, Value::Null, "native={native}");
    }
}

fn hook_lines(layer: &CaptureLayer) -> Vec<String> {
    layer.events().iter().filter_map(|e| e.fields.get("message").filter(|m| m.starts_with("[hook ")).cloned()).collect()
}

#[tokio::test]
async fn a_hook_fired_by_an_actions_commit_in_the_extra_time_does_not_run_and_is_logged() {
    if js_runner().is_none() {
        return;
    }
    for &native in tiers() {
        for late in [true, false] {
            let what = format!("native={native}, late={late}");
            let (log, ran) = (Log::default(), Witness::default());
            // The control has a wide wall, so a slow machine cannot make its hook late.
            let (lasting, wall_ms) = if late { (PAST_WALL, WALL_MS) } else { (Duration::ZERO, 30_000) };
            let site = run_writer(native, wall_ms, ran.on(slow(&log, EXTRA_MS, lasting))).await;
            let hook = script(r#"compose("zz:ran"); return "{}";"#);
            js(&site, "club/{id}:onCreate", "kind=action&calls=zz:ran", &hook).await;

            let layer = CaptureLayer::new();
            let _capture = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            tracing::callsite::rebuild_interest_cache();
            let r = post(&site, "club/x:run").await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert_eq!(members(&site, "club/x").await, json!({"k": "v"}), "{what}");
            assert_eq!(ran.ran(), usize::from(!late), "{what}: how often the hook ran");
            let lines = if late { vec![format!("[hook club/x:onCreate] not fired: {TIMED_OUT}")] } else { Vec::new() };
            assert_eq!(hook_lines(&layer), lines, "{what}");
            assert_eq!(log.count(), if late { 1 } else { 2 }, "{what}: the hook's own answer is judged when it runs");
        }
    }
}

/// An action whose commit meets a store that stalls past the action's wall.
async fn stalled_commit(scope: &str, skips: &[Skip]) -> (Resp, Value, usize) {
    let log = Log::default();
    let hooked = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        hooked.record(r);
        true
    })
    .skip([Skip::Objects, Skip::Listings, Skip::Events].into_iter().chain(skips.iter().copied()));
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let armed = store.clone();
    let go: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ctx.set("k", "v")?;
        // Armed after the write's own probe, so only the commit's stalls.
        armed.delay_probe(PAST_WALL);
        Ok(b"{}".to_vec())
    });
    let b = HostBuilder::new()
        .register_site_check(Scope::under(scope), REV, hook)
        .site_check_time_ms(EXTRA_MS)
        .register_native_verb("club/{id}:run", walled(WALL_MS), go);
    let site = host_with(b, store.clone(), |e| e.set_ancestry_guard(AncestryGuard::Objects));
    let r = post(&site, "club/x:run").await;
    assert_eq!(store.probes(), 2, "the write's probe, then the commit's");
    (r, members(&site, "club/x").await, log.count())
}

#[tokio::test]
async fn an_unjudged_action_gets_no_extra_commit_time() {
    let (r, stored, asked) = stalled_commit("club", &[]).await;
    assert_eq!((r.status, asked), (StatusCode::OK, 1), "control, judged: {}", r.text);
    assert_eq!(stored, json!({"k": "v"}), "control");
    for (what, scope, skips) in [("skipped", "club", &[Skip::Actions][..]), ("outside the scope", "zz", &[][..])] {
        let (r, stored, asked) = stalled_commit(scope, skips).await;
        assert_eq!((r.status, asked), (StatusCode::GATEWAY_TIMEOUT, 0), "{what}: {}", r.text);
        assert_eq!(stored, Value::Null, "{what}");
    }
}
