//! The edges of judging: refused commits, preparations, scripts' limits, the refusal record, hook deadlines and
//! caps (ADR-0221 D5, D7, D9, D10).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{header, StatusCode};
use serde_json::json;

use crate::ancestry_guard::AncestryGuard;
use crate::site_checks::{Preparation, PrepareCall, SiteKind};
use crate::store::MemStore;
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::{HostBuilder, Principal};

const WORD: &str = "kumquat";

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

/// An object owned by `alice`, open to read and write, that `delete` may delete.
fn put(exec: &WasmtimeExecutor, path: &str, delete: &str) {
    let owner = Principal { subject: Some("alice".into()), ..Default::default() };
    let policy = json!({"write": ["public"], "read": ["public"], "delete": [delete]}).to_string();
    let attrs = serde_json::from_value(json!({ "$policy": policy })).unwrap();
    exec.object_put(path, &owner, attrs, None).expect("owner write");
}

/// A native can reach the engine it runs on only once the host is built.
type Engine = Arc<Mutex<Option<Arc<WasmtimeExecutor>>>>;

/// Closes the delete of `zz/zebra` to everyone but its owner.
fn close(engine: &Engine) {
    put(engine.lock().unwrap().as_ref().expect("engine"), "zz/zebra", "owner");
}

fn bound(mut spec: NativeVerbSpec) -> NativeVerbSpec {
    spec.granted_data = true;
    spec
}

async fn bob_posts(site: &Site, route: &str) -> Resp {
    let bob = token("bob");
    stock(&site.st, "POST", &format!("/act/{route}"), Some(&bob), &[], Some(json!({}))).await
}

/// The record keeps eight details of a code, so the commit's own refusal is one too many for it.
#[tokio::test]
async fn a_natives_refused_commit_is_answered_in_the_words_the_check_saw() {
    let log = Log::default();
    let engine = Engine::default();
    let inside = engine.clone();
    // Eight refused creations above another principal's objects, each quoting its own path.
    let fills: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        for i in 0..8 {
            let path = format!("yy/{WORD}{i}");
            let e = ctx.set_value_at(&path, "k", &json!("v")).expect_err("claimed below");
            assert_eq!(e.code, "ancestor-claim", "{}", e.message);
        }
        Ok(Vec::new())
    });
    let writes: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ctx.compose("yy:fill", Vec::new())?;
        ctx.set("k", "v")?;
        // Another principal's object appears below before the commit.
        put(inside.lock().unwrap().as_ref().expect("engine"), "zz/new/kid", "owner");
        Ok(b"{}".to_vec())
    });
    let b = under("zz", &log, |s| !s.message.as_deref().unwrap_or_default().contains(WORD))
        .register_native_verb("yy:fill", bound(spec(VerbKind::Action)), fills)
        .register_native_verb("zz/{id}:go", bound(composing(VerbKind::Action, &["yy:fill"])), writes);
    let site = host_with(b, Arc::new(MemStore::new()), |e| e.set_ancestry_guard(AncestryGuard::Objects));
    *engine.lock().unwrap() = Some(site.exec.clone());
    for i in 0..8 {
        put(&site.exec, &format!("yy/{WORD}{i}/kid"), "owner");
    }
    let r = bob_posts(&site, "zz/new:go").await;
    let s = log.only();
    let own = s.message.as_deref().expect("message");
    assert!(own.starts_with("cannot create 'zz/new'"), "the check saw the commit's own refusal: {own}");
    assert_absent(&r, WORD);
    assert_problem(&r, StatusCode::CONFLICT, "ancestor-claim", own);
}

#[tokio::test]
async fn an_accepted_native_commit_refusal_is_judged_once() {
    let log = Log::default();
    let engine = Engine::default();
    let inside = engine.clone();
    let deletes: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ctx.delete()?;
        close(&inside);
        Ok(b"{}".to_vec())
    });
    let site =
        host(under("zz", &log, accept).register_native_verb("zz/{id}:go", bound(spec(VerbKind::Action)), deletes));
    *engine.lock().unwrap() = Some(site.exec.clone());
    put(&site.exec, "zz/zebra", "public");
    let r = bob_posts(&site, "zz/zebra:go").await;
    assert_problem(&r, StatusCode::FORBIDDEN, "forbidden", "may not delete object 'zz/zebra'");
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn a_scripts_refused_commit_is_judged_and_nothing_is_deleted() {
    if js_runner().is_none() {
        return;
    }
    for atomic in [false, true] {
        let log = Log::default();
        let engine = Engine::default();
        let inside = engine.clone();
        // The script's delete waits for the commit; this closes it in between.
        let closes: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
            close(&inside);
            Ok(Vec::new())
        });
        let b = under("zz", &log, |s| s.code.as_deref() != Some("forbidden")).register_native_verb(
            "yy:close",
            spec(VerbKind::Action),
            closes,
        );
        let site = host_with(b, Arc::new(MemStore::new()), |e| e.set_atomic_invocation(atomic));
        *engine.lock().unwrap() = Some(site.exec.clone());
        let src = r#"function invoke(i){ obj.delete(); compose("yy:close"); return {}; }"#;
        js_action(&site, "zz/{id}:go", "&calls=yy:close", src).await;
        put(&site.exec, "zz/zebra", "public");
        let r = bob_posts(&site, "zz/zebra:go").await;
        assert_refused(&r);
        let s = log.only();
        assert_eq!((s.kind, s.code.as_deref()), (SiteKind::Error, Some("forbidden")), "atomic={atomic}");
        assert_eq!(s.message.as_deref(), Some("may not delete object 'zz/zebra'"), "atomic={atomic}");
        let left = get(&site, "zz/zebra").await;
        assert_eq!(left.status, StatusCode::OK, "atomic={atomic}: the object is still there: {}", left.text);
    }
}

#[tokio::test]
async fn a_preparation_runs_by_route_at_a_deeper_address_and_through_a_parent() {
    if js_runner().is_none() {
        return;
    }
    let ran = Witness::default();
    let prepared = Arc::new(Mutex::new(Vec::new()));
    let routes = prepared.clone();
    let b = HostBuilder::new().register_site_prepare("club:pick", REV, move |c: &mut PrepareCall<'_>| {
        routes.lock().unwrap().push(c.route().to_string());
        Some(Preparation::accept(|_| true))
    });
    let site = host(ran.on(b));
    js(&site, "club:pick", ECHOES, JS_ECHO).await;
    let parent = r#"function invoke(i){ return compose("club:pick"); }"#;
    js(&site, "zz:parent", "kind=function&calls=club:pick", parent).await;
    for (n, (route, at)) in
        [("club:pick", "club:pick"), ("club/x:pick", "club/x:pick"), ("zz:parent", "club:pick")].into_iter().enumerate()
    {
        let r = get(&site, route).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "[]"), "{route}");
        assert_eq!(prepared.lock().unwrap().last().map(String::as_str), Some(at), "{route}");
        assert_eq!(prepared.lock().unwrap().len(), n + 1, "{route}: prepared once");
        assert_eq!(ran.ran(), n + 1, "{route}: the guest ran");
    }
}

/// A runner's own end is not the script's choice of a reserved code, so a covered address keeps it.
#[tokio::test]
async fn a_runners_own_refusal_keeps_its_code_at_a_covered_address() {
    if js_runner().is_none() {
        return;
    }
    let call = |b: HostBuilder| async move {
        let site = host(b);
        let src = r#"function handle(i){ return "not a response"; }"#;
        js(&site, "club:http", "kind=action&http=true&redirects=none", src).await;
        post(&site, "club:http").await
    };
    let plain = call(HostBuilder::new()).await;
    assert_eq!(plain.json["restact_code"], "invalid-verb-response", "control: {}", plain.text);
    let detail = plain.json["detail"].as_str().expect("detail").to_string();
    let log = Log::default();
    let r = call(under("club", &log, accept)).await;
    let s = log.only();
    assert_eq!((s.kind, s.code.as_deref()), (SiteKind::Error, Some("invalid-verb-response")));
    assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "invalid-verb-response", &detail);
}

#[tokio::test]
async fn a_script_that_passes_on_a_childs_limit_is_judged() {
    if js_runner().is_none() {
        return;
    }
    let cells = [
        ("function invoke(i){ for(;;){} }", StatusCode::TOO_MANY_REQUESTS, "cpu-budget"),
        (
            "function invoke(i){ const a = []; for(;;) a.push(new Uint8Array(16 << 20)); }",
            StatusCode::INSUFFICIENT_STORAGE,
            "memory-limit",
        ),
    ];
    for (child, status, code) in cells {
        let log = Log::default();
        let site = host(under("club", &log, |s| !s.route.ends_with(":no")));
        // The child has less than the tree, so it runs out and the parent does not.
        js_action(&site, "zz:child", "&fuel=100000000", child).await;
        let pass = r#"function invoke(i){ return compose("zz:child"); }"#;
        js_action(&site, "club:yes", "&calls=zz:child&fuel=4000000000", pass).await;
        js_action(&site, "club:no", "&calls=zz:child&fuel=4000000000", pass).await;
        let r = post(&site, "club:yes").await;
        assert_eq!((r.status, &r.json["restact_code"]), (status, &json!(code)), "{}", r.text);
        let s = log.only();
        assert_eq!((s.kind, s.route.as_str(), s.code.as_deref()), (SiteKind::Error, "club:yes", Some(code)));
        assert_refused(&post(&site, "club:no").await);
        assert_eq!(log.count(), 2);
    }
}

/// Only what the covered frame added is taken back from the record.
#[tokio::test]
async fn an_outer_frames_refusal_survives_a_covered_child() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site =
        host(under("club", &log, accept).register_native_verb("club:child", spec(VerbKind::Function), answers("{}")));
    let src = r#"function invoke(i){ let kept;
        try { compose("zz/undeclared:x"); } catch (e) { kept = e; }
        compose("club:child");
        throw kept; }"#;
    js_action(&site, "zz:parent", "&calls=club:child", src).await;
    let r = post(&site, "zz:parent").await;
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::FORBIDDEN, &json!("not-declared")), "{}", r.text);
    assert_eq!(log.only().route, "club:child", "the covered child ran in between");
}

#[tokio::test]
async fn a_hooks_deadline_is_no_later_than_the_childs_own_wall() {
    let log = Log::default();
    let entered = Arc::new(Mutex::new(None));
    let seen = entered.clone();
    let child: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
        *seen.lock().unwrap() = Some(Instant::now());
        Ok(b"{}".to_vec())
    });
    let (mut root, mut own) = (composing(VerbKind::Function, &["club:child"]), spec(VerbKind::Function));
    root.limits.wall_clock_ms = 60_000;
    own.limits.wall_clock_ms = 10_000;
    let b = under("club", &log, accept)
        .register_native_verb("zz:root", root, passes_on("club:child"))
        .register_native_verb("club:child", own, child);
    assert_eq!(get(&host(b), "zz:root").await.status, StatusCode::OK);
    let start = entered.lock().unwrap().expect("the child ran");
    assert!(log.only().deadline <= start + Duration::from_secs(10), "the child's ten seconds, not the root's sixty");
}

#[tokio::test]
async fn a_hooks_deadline_is_no_later_than_a_middle_parents_wall() {
    let log = Log::default();
    let entered = Arc::new(Mutex::new(None));
    let seen = entered.clone();
    let parent: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        *seen.lock().unwrap() = Some(Instant::now());
        ctx.compose("club:child", Vec::new())
    });
    let mut root = composing(VerbKind::Function, &["zz:parent"]);
    let mut middle = composing(VerbKind::Function, &["club:child"]);
    let mut child = spec(VerbKind::Function);
    // Wide apart, so a loaded machine cannot confuse one wall with another.
    root.limits.wall_clock_ms = 60_000;
    middle.limits.wall_clock_ms = 10_000;
    child.limits.wall_clock_ms = 30_000;
    let b = under("club", &log, accept)
        .register_native_verb("zz:root", root, passes_on("zz:parent"))
        .register_native_verb("zz:parent", middle, parent)
        .register_native_verb("club:child", child, answers("{}"));
    assert_eq!(get(&host(b), "zz:root").await.status, StatusCode::OK);
    let start = entered.lock().unwrap().expect("the parent ran");
    let late = log.only().deadline.saturating_duration_since(start + Duration::from_secs(10));
    assert!(late.is_zero(), "the hook may run {late:?} past the end of the parent's wall");
}

/// A child of 30 s that notes when it starts: its caller's 10 s began before that.
fn slow_child(
    entered: &Arc<Mutex<Option<Instant>>>,
    kind: VerbKind,
    end: NativeHandler,
) -> (NativeVerbSpec, NativeHandler) {
    let seen = entered.clone();
    let mut child = spec(kind);
    child.limits.wall_clock_ms = 30_000;
    let run: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        *seen.lock().unwrap() = Some(Instant::now());
        end(ctx)
    });
    (child, run)
}

#[tokio::test]
async fn a_hooks_deadline_is_no_later_than_a_middle_scripts_wall() {
    if js_runner().is_none() {
        return;
    }
    let (log, entered) = (Log::default(), Arc::new(Mutex::new(None)));
    let mut root = composing(VerbKind::Function, &["zz:parent"]);
    root.limits.wall_clock_ms = 60_000;
    let (child, run) = slow_child(&entered, VerbKind::Function, answers("{}"));
    let b = under("club", &log, accept)
        .register_native_verb("zz:root", root, passes_on("zz:parent"))
        .register_native_verb("club:child", child, run);
    let site = host(b);
    let parent = r#"function invoke(i){ return compose("club:child"); }"#;
    js(&site, "zz:parent", "kind=function&calls=club:child&wall_ms=10000", parent).await;
    let r = get(&site, "zz:root").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let start = entered.lock().unwrap().expect("the child ran");
    assert!(log.only().deadline <= start + Duration::from_secs(10), "the script's ten seconds");
}

#[test]
fn a_lifecycle_hook_verbs_check_ends_with_the_frame_that_fired_it() {
    let (log, entered) = (Log::default(), Arc::new(Mutex::new(None)));
    let writes: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_value_at("club/x", "k", &json!("v"))?;
        Ok(Vec::new())
    });
    let (mut root, mut writer) = (bound(composing(VerbKind::Action, &["zz:write"])), bound(spec(VerbKind::Action)));
    root.limits.wall_clock_ms = 60_000;
    writer.limits.wall_clock_ms = 10_000;
    let (fired, run) = slow_child(&entered, VerbKind::Action, raises("sold-out", "none left"));
    let b = under("club", &log, accept)
        .register_native_verb("zz:root", root, passes_on("zz:write"))
        .register_native_verb("zz:write", writer, writes)
        .register_native_verb("club/{id}:onCreate", fired, run);
    invoke(&host(b), "zz:root", "").expect("the write stands");
    let start = entered.lock().unwrap().expect("the hook verb ran");
    let s = log.only();
    assert_eq!(s.route, "club/x:onCreate");
    assert!(s.deadline <= start + Duration::from_secs(10), "the writer's ten seconds, not the hook verb's thirty");
}

/// A full object count does not pass with time, so the answer names no retry, checked or not.
#[tokio::test]
async fn an_accepted_quota_refusal_at_commit_answers_as_without_a_check() {
    let log = Log::default();
    let mut answers = Vec::new();
    for b in [under("club", &log, accept), HostBuilder::new()] {
        let writes: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            ctx.set("k", "v")?;
            Ok(Vec::new())
        });
        let b = b.register_native_verb("club/{id}:go", bound(spec(VerbKind::Action)), writes);
        let site = host_on(b, Arc::new(MemStore::with_object_cap(Some(1))));
        put(&site.exec, "zz/first", "public");
        let r = post(&site, "club/new:go").await;
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("quota")), "{}", r.text);
        assert!(r.headers.get(header::RETRY_AFTER).is_none(), "{:?}", r.headers);
        answers.push(r.text);
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(log.only().code.as_deref(), Some("quota"));
}

/// Depth first, each name before its value. The members are given sorted, so this holds whether or not the
/// parser keeps the order as written.
#[tokio::test]
async fn strings_are_in_document_order() {
    for (body, want) in [
        (
            r#"{"a":["one","two"],"b":{"c":"three"},"d":"four"}"#,
            &["a", "one", "two", "b", "c", "three", "d", "four"][..],
        ),
        (r#"[["z","y"],{"a":["x",{"b":"w"}],"c":1},"v"]"#, &["z", "y", "a", "x", "b", "w", "c", "v"][..]),
    ] {
        let log = Log::default();
        let b = under("club", &log, accept).register_native_verb(
            "club:pick",
            produces(VerbKind::Function, "application/json"),
            answers(body),
        );
        let r = get(&host(b), "club:pick").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(log.only().strings.expect("strings"), want, "{body}");
    }
}

#[tokio::test]
async fn an_error_message_over_the_host_cap_is_500_with_no_hook() {
    let log = Log::default();
    let long = "a".repeat(crate::MAX_REQUEST_BODY_BYTES + 1);
    let site = host(under("club", &log, accept).register_native_verb(
        "club:raise",
        spec(VerbKind::Function),
        raises("sold-out", &long),
    ));
    let r = get(&site, "club:raise").await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{} bytes", r.text.len());
    assert_eq!((&r.json["restact_code"], &r.json["detail"]), (&json!("internal"), &json!(CHECK_FAILED)));
    assert_eq!(log.count(), 0);
}

#[tokio::test]
async fn a_covered_head_answer_is_private() {
    let log = Log::default();
    let site = host(under("club", &log, refuse));
    let r = req(&site, "PUT", "/act/club/obj", &[], Some(json!({"n": 1}))).await;
    assert!(r.status.is_success(), "{}", r.text);
    // A stored object carries no cache field of its own.
    let r = req(&site, "HEAD", "/act/club/obj", &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    let cache: Vec<_> = r.headers.get_all(header::CACHE_CONTROL).iter().collect();
    assert_eq!(cache, ["private, no-cache"]);
}

/// A script that declares no type answers JSON (ADR-0198), so bare text is not what it says it is.
#[tokio::test]
async fn a_scripts_bare_text_without_a_declared_type_is_refused_unseen() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = host(under("club", &log, accept));
    let src = format!("function invoke(i){{ return \"{WORD}\"; }}");
    js(&site, "club:pick", "kind=function", &src).await;
    let r = get(&site, "club:pick").await;
    assert_refused(&r);
    assert_absent(&r, WORD);
    assert_eq!(log.count(), 0, "no hook is shown what a reader would take for JSON");
}
