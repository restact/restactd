//! Site checks on what a verb raises or passes on, what stays outside them, and the reserved code (ADR-0221 D4, D7 to D9).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::failure::SCRIPT_ERROR_DETAIL;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::site_checks::{Scope, SiteKind, Skip};
use crate::store::{MemStore, Store};
use crate::tests::failure_detail_tests::{js_runner, trapping_wasm};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, VerbKind, WasmtimeExecutor};
use crate::{HostBuilder, Principal};

const WORD: &str = "kumquat";
const UNPROCESSABLE: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

fn refuse_word(s: &Seen) -> bool {
    !s.message.as_deref().unwrap_or_default().contains(WORD) && !s.route.starts_with("club/bad")
}

/// The check was shown the error as the caller would get it.
#[track_caller]
fn assert_error(s: &Seen, route: &str, code: &str, message: &str) {
    assert_eq!(s.kind, SiteKind::Error);
    assert_eq!(s.route, route);
    assert_eq!((s.code.as_deref(), s.message.as_deref()), (Some(code), Some(message)));
    assert_eq!(s.media_type, "text/plain; charset=utf-8");
    assert_eq!(s.bytes, message.as_bytes());
    assert_eq!(s.value, None);
    let mut got = s.strings.clone().expect("strings");
    got.sort();
    let mut want = vec![code.to_string(), message.to_string()];
    want.sort();
    assert_eq!(got, want);
}

#[tokio::test]
async fn a_raised_error_is_judged_by_code_and_message() {
    let log = Log::default();
    let b = under("club", &log, refuse_word)
        .register_native_verb("club/ok:f", spec(VerbKind::Function), raises("sold-out", "none left"))
        .register_native_verb("club/ok:a", spec(VerbKind::Action), raises("sold-out", "none left"))
        .register_native_verb("club/word:f", spec(VerbKind::Function), raises("sold-out", "kumquat left"));
    let site = host(b);
    for (route, is_action) in [("club/ok:f", false), ("club/ok:a", true)] {
        let r = if is_action { post(&site, route).await } else { get(&site, route).await };
        assert_problem(&r, UNPROCESSABLE, "sold-out", "none left");
        assert_error(&log.last(), route, "sold-out", "none left");
    }
    let r = get(&site, "club/word:f").await;
    assert_refused(&r);
    assert_absent(&r, WORD);
    assert_error(&log.last(), "club/word:f", "sold-out", "kumquat left");
    assert_eq!(log.count(), 3);
}

#[tokio::test]
async fn a_scripts_raised_error_and_exception_are_judged() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = host(under("club", &log, refuse_word));
    let code = |message: &str| format!("function invoke(i){{ {} }}", js_raise("sold-out", message));
    let throws = format!("function invoke(i){{ throw new Error(\"{WORD}\"); }}");
    js(&site, "club/ok:f", "kind=function", &code("none left")).await;
    js(&site, "club/word:a", "kind=action", &code("kumquat left")).await;
    js(&site, "club/ok:s", "kind=action", &throws).await;
    js(&site, "club/bad:s", "kind=function", &throws).await;

    assert_problem(&get(&site, "club/ok:f").await, UNPROCESSABLE, "sold-out", "none left");
    assert_error(&log.last(), "club/ok:f", "sold-out", "none left");
    let r = post(&site, "club/word:a").await;
    assert_refused(&r);
    assert_absent(&r, WORD);
    assert_error(&log.last(), "club/word:a", "sold-out", "kumquat left");
    // An exception shows the check the fixed sentence, never the runtime's text.
    let r = post(&site, "club/ok:s").await;
    assert_eq!((r.status, &r.json["detail"]), (UNPROCESSABLE, &json!(SCRIPT_ERROR_DETAIL)), "{}", r.text);
    assert_error(&log.last(), "club/ok:s", "script-error", SCRIPT_ERROR_DETAIL);
    assert_refused(&get(&site, "club/bad:s").await);
    assert_error(&log.last(), "club/bad:s", "script-error", SCRIPT_ERROR_DETAIL);
    assert_eq!(log.count(), 4);
}

#[tokio::test]
async fn skip_errors_leaves_them_alone() {
    let (skipping, judging) = (Log::default(), Log::default());
    let b = HostBuilder::new().register_site_check(Scope::under("a"), REV, skipping.hook(refuse).skip([Skip::Errors]));
    let b = check(b, Scope::under("b"), &judging, refuse)
        .register_native_verb("a:raise", spec(VerbKind::Function), raises("sold-out", "none left"))
        .register_native_verb("a:answer", spec(VerbKind::Function), answers("{}"))
        .register_native_verb("b:raise", spec(VerbKind::Function), raises("sold-out", "none left"));
    let site = host(b);
    assert_problem(&get(&site, "a:raise").await, UNPROCESSABLE, "sold-out", "none left");
    assert_eq!(skipping.count(), 0);
    assert_refused(&get(&site, "a:answer").await);
    assert_eq!(skipping.count(), 1, "the same check is live for answers");
    assert_refused(&get(&site, "b:raise").await);
    assert_eq!(judging.count(), 1);
}

/// The natives of the host-ended cells, on a host with or without a check.
fn ended(b: HostBuilder) -> Site {
    let mut slow = spec(VerbKind::Function);
    slow.limits.wall_clock_ms = 100;
    let wait: NativeHandler = Arc::new(|_: &mut NativeCtx| {
        std::thread::sleep(Duration::from_millis(400));
        Ok(Vec::new())
    });
    let mut private = spec(VerbKind::Function);
    private.policy.execute = crate::policy::Policy::default_for("alice").write;
    host(
        b.register_native_verb("zz:slow", slow, wait)
            .register_native_verb("zz:private", private, answers("{}"))
            .register_native_verb("zz:raise", spec(VerbKind::Function), raises("sold-out", "none left")),
    )
}

async fn end_cells(site: &Site) -> Vec<Resp> {
    if let Some(_js) = js_runner() {
        js(site, "zz:spin", "kind=function", "function invoke(i){ for(;;){} }").await;
        let hog = "function invoke(i){ const a = []; for(;;) a.push(new Uint8Array(16 << 20)); }";
        js(site, "zz:hog", "kind=function", hog).await;
    }
    upload(site, "zz:trap", "application/wasm", "kind=action", trapping_wasm("t", "unreachable")).await;
    let bob = token("bob");
    let mut out = vec![
        post(site, "zz:trap").await,
        get(site, "zz:slow").await,
        stock(&site.st, "GET", "/act/zz:private", Some(&bob), &[], None).await,
        get(site, "zz:nothing").await,
    ];
    if js_runner().is_some() {
        out.push(get(site, "zz:spin").await);
        out.push(get(site, "zz:hog").await);
    }
    out
}

#[tokio::test]
async fn the_hosts_own_end_of_a_call_skips_the_hooks() {
    let log = Log::default();
    let (checked, plain) = (ended(under("/", &log, refuse)), ended(HostBuilder::new()));
    let (a, b) = (end_cells(&checked).await, end_cells(&plain).await);
    let mut want = vec!["trap", "timeout", "forbidden", "verb-not-deployed"];
    if js_runner().is_some() {
        want.extend(["cpu-budget", "memory-limit"]);
    }
    assert_eq!(b.iter().map(|r| r.json["restact_code"].as_str().unwrap_or("")).collect::<Vec<_>>(), want);
    for (a, b) in a.iter().zip(&b) {
        assert_eq!((a.status, &a.text), (b.status, &b.text), "as without the check");
    }
    assert_eq!(log.count(), 0, "no hook ran for a call the host ended");
    assert_refused(&get(&checked, "zz:raise").await);
    assert_eq!(log.count(), 1, "the check is live");
}

#[tokio::test]
async fn a_store_fault_skips_the_hooks() {
    let log = Log::default();
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    let mut bound = spec(VerbKind::Action);
    bound.granted_data = true;
    let b = under("/", &log, refuse).register_native_verb("zz/{id}:go", bound, answers("{}")).register_native_verb(
        "zz:raise",
        spec(VerbKind::Function),
        raises("sold-out", "none left"),
    );
    let site = host_on(b, store);
    fault.fail_get_attrs("zz/a");
    let r = post(&site, "zz/a:go").await;
    assert_eq!(
        (r.status, &r.json["restact_code"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("unavailable")),
        "{}",
        r.text
    );
    assert_eq!(log.count(), 0);
    assert_refused(&get(&site, "zz:raise").await);
    assert_eq!(log.count(), 1, "the check is live");
}

#[tokio::test]
async fn a_failure_passed_on_is_judged_at_the_parents_address() {
    let mut cells = vec![
        ("zz:trap", StatusCode::INTERNAL_SERVER_ERROR, "trap"),
        ("zz:slow", StatusCode::GATEWAY_TIMEOUT, "timeout"),
    ];
    if js_runner().is_some() {
        cells.push(("zz:spin", StatusCode::TOO_MANY_REQUESTS, "cpu-budget"));
    }
    for (child, status, code) in cells {
        let log = Log::default();
        let mut slow = spec(VerbKind::Function);
        slow.limits.wall_clock_ms = 100;
        let wait: NativeHandler = Arc::new(|_: &mut NativeCtx| {
            std::thread::sleep(Duration::from_millis(400));
            Ok(Vec::new())
        });
        let mut parent = composing(VerbKind::Action, &[child]);
        parent.limits.wall_clock_ms = 30_000;
        let pass: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| ctx.compose(child, Vec::new()));
        let b = check(HostBuilder::new(), Scope::under("club"), &log, |s| !s.route.ends_with(":no"))
            .register_native_verb("zz:slow", slow, wait)
            .register_native_verb("club:yes", parent.clone(), pass.clone())
            .register_native_verb("club:no", parent, pass);
        let site = host(b);
        match child {
            "zz:trap" => {
                upload(&site, child, "application/wasm", "kind=function", trapping_wasm("t", "unreachable")).await
            }
            "zz:spin" => js(&site, child, "kind=function", "function invoke(i){ for(;;){} }").await,
            _ => {}
        }
        let r = post(&site, "club:yes").await;
        assert_eq!((r.status, &r.json["restact_code"]), (status, &json!(code)), "{}", r.text);
        let s = log.only();
        assert_eq!((s.kind, s.route.as_str(), s.code.as_deref()), (SiteKind::Error, "club:yes", Some(code)));
        assert_eq!(s.message.as_deref(), r.json["detail"].as_str(), "what the caller gets");
        assert_refused(&post(&site, "club:no").await);
        assert_eq!(log.count(), 2);
    }
}

/// `restact_failure` of a refused exception is what it was: for who may replace the code, and no one else.
#[tokio::test]
async fn a_refused_error_keeps_restact_failure_for_its_writer_only() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = host(under("club", &log, refuse));
    js_action(&site, "club:boom", "", &format!("function invoke(i){{ throw new Error(\"{WORD}\"); }}")).await;
    let pass = r#"function invoke(i){ return compose("club:boom"); }"#;
    js_action(&site, "zz:pass", "&calls=club:boom", pass).await;
    #[track_caller]
    fn writers(what: &str, error: &Value) {
        assert_eq!(
            (&error["restact_code"], &error["detail"]),
            (&json!("result-refused"), &json!(REFUSED)),
            "{what}: {error}"
        );
        assert!(error["restact_failure"]["message"].as_str().is_some_and(|m| m.contains(WORD)), "{what}: {error}");
    }
    for route in ["club:boom", "zz:pass"] {
        let mine = post(&site, route).await;
        assert_eq!(mine.status, UNPROCESSABLE, "{route}: {}", mine.text);
        writers(route, &mine.json);
        let bob = token("bob");
        let other = stock(&site.st, "POST", &format!("/act/{route}"), Some(&bob), &[], Some(json!({}))).await;
        assert_refused(&other);
        assert!(other.json.get("restact_failure").is_none(), "{}", other.text);
        assert_absent(&other, WORD);
    }
    for (who, is_writer) in [("alice", true), ("bob", false)] {
        let tok = token(who);
        let started =
            stock(&site.st, "POST", "/act/club:boom", Some(&tok), &[("prefer", "respond-async")], Some(json!({})))
                .await;
        assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.text);
        let name = started.json["name"].as_str().expect("name").to_string();
        let mut done = Value::Null;
        for _ in 0..6000 {
            done = stock(&site.st, "GET", &format!("/{name}"), Some(&tok), &[], None).await.json;
            if done["done"] == true {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if is_writer {
            writers("stored", &done["error"]);
        } else {
            assert_eq!(done["error"]["restact_code"], "result-refused", "{done}");
            assert!(!done.to_string().contains(WORD), "{done}");
        }
    }
    assert!(log.all().iter().all(|s| s.code.as_deref() == Some("script-error")), "{:?}", log.all());
}

#[tokio::test]
async fn verb_not_deployed_is_still_not_found() {
    for refused in [false, true] {
        let log = Log::default();
        let decide = if refused { refuse } else { accept };
        let b = under("club", &log, decide).register_native_verb(
            "club:f",
            spec(VerbKind::Function),
            raises("verb-not-deployed", "nothing here"),
        );
        let r = get(&host(b), "club:f").await;
        let s = log.only();
        assert_eq!(s.code.as_deref(), Some("not-found"), "the check sees what the caller would");
        if refused {
            assert_refused(&r);
        } else {
            assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::NOT_FOUND, &json!("not-found")), "{}", r.text);
            assert_eq!(s.message.as_deref(), r.json["detail"].as_str());
        }
    }
}

/// A compiled function that returns the error `code` with the message "my words".
fn compiled_raise(code: &str) -> Vec<u8> {
    let message = "my words";
    let text: String = format!("{code}{message}")
        .bytes()
        .enumerate()
        .map(|(n, b)| format!("(i32.store8 (i32.const {}) (i32.const {b}))", 4096 + n))
        .collect();
    let (len, at) = (code.len(), 4096 + code.len());
    trapping_wasm(
        "raises",
        &format!(
            "{text}
             (i32.store (i32.const 2048) (i32.const 1))
             (i32.store (i32.const 2052) (i32.const 4096))
             (i32.store (i32.const 2056) (i32.const {len}))
             (i32.store (i32.const 2060) (i32.const {at}))
             (i32.store (i32.const 2064) (i32.const {}))
             (i32.const 2048)",
            message.len()
        ),
    )
}

/// The host trusts these from a script runner only; one a compiled verb makes up is a forgery, covered or not.
#[tokio::test]
async fn a_compiled_verbs_runner_code_is_a_forgery_at_a_covered_address() {
    let log = Log::default();
    let site = host(under("club", &log, accept));
    let codes = ["cpu-budget", "memory-limit", "internal", "invalid-verb-response"];
    for (n, code) in codes.into_iter().enumerate() {
        let detail = format!("the verb raised '{code}', a code only the host may raise: my words");
        for (route, judged) in [(format!("zz/{code}:f"), n), (format!("club/{code}:f"), n + 1)] {
            upload(&site, &route, "application/wasm", "kind=function", compiled_raise(code)).await;
            assert_problem(&get(&site, &route).await, UNPROCESSABLE, "invalid-input", &detail);
            assert_eq!(log.count(), judged, "{route}");
        }
        assert_error(&log.last(), &format!("club/{code}:f"), "invalid-input", &detail);
    }
}

#[tokio::test]
async fn result_refused_is_reserved_only_with_a_registration() {
    let build = |b: HostBuilder| {
        host(
            b.register_native_verb("club:mine", spec(VerbKind::Function), raises("result-refused", "my words"))
                .register_native_verb("zz:mine", spec(VerbKind::Function), raises("result-refused", "my words")),
        )
    };
    let script = format!("function invoke(i){{ {} }}", js_raise("result-refused", "my words"));
    let gated = "the verb raised 'result-refused', a code only the host may raise: my words";
    let plain = build(HostBuilder::new());
    let log = Log::default();
    let checked = build(under("club", &log, accept));
    let mut routes = vec!["club:mine", "zz:mine"];
    if js_runner().is_some() {
        for site in [&plain, &checked] {
            js(site, "club:script", "kind=function", &script).await;
            js(site, "zz:script", "kind=function", &script).await;
        }
        routes.extend(["club:script", "zz:script"]);
    }
    for route in &routes {
        assert_problem(&get(&plain, route).await, UNPROCESSABLE, "result-refused", "my words");
    }
    for route in &routes {
        let r = get(&checked, route).await;
        assert_eq!(
            (r.status, &r.json["restact_code"]),
            (UNPROCESSABLE, &json!("invalid-input")),
            "{route}: {}",
            r.text
        );
        if route.ends_with("script") {
            assert_eq!(r.json["detail"], gated, "{route}");
        } else {
            assert!(r.json["detail"].as_str().is_some_and(|d| d.contains("result-refused")), "{route}: {}", r.text);
        }
    }
    assert_eq!(log.count(), routes.len() / 2, "the covered routes were judged");
    assert!(log.all().iter().all(|s| s.code.as_deref() == Some("invalid-input")), "{:?}", log.all());
}

#[tokio::test]
async fn a_parent_passes_on_a_real_refusal_but_not_one_its_child_caught() {
    let log = Log::default();
    let catches: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        assert_eq!(ctx.compose("club/g:f", Vec::new()).expect_err("refused").code, "result-refused");
        Ok(b"{}".to_vec())
    });
    let then_raises: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.compose("club/c:f", Vec::new())?;
        Err(crate::InvocationError { code: "result-refused".into(), message: REFUSED.into() })
    });
    let b = under("club", &log, |s| !s.holds(WORD))
        .register_native_verb("club/g:f", spec(VerbKind::Function), answers(WORD))
        .register_native_verb("club/c:f", composing(VerbKind::Function, &["club/g:f"]), catches)
        .register_native_verb("zz:own", composing(VerbKind::Function, &["club/c:f"]), then_raises)
        .register_native_verb("zz:real", composing(VerbKind::Function, &["club/g:f"]), passes_on("club/g:f"));
    let site = host(b);
    assert_refused(&get(&site, "zz:real").await);
    let r = get(&site, "zz:own").await;
    assert_eq!((r.status, &r.json["restact_code"]), (UNPROCESSABLE, &json!("invalid-input")), "{}", r.text);
    assert_eq!(log.count(), 3);
}

/// A script that calls `club/rules:child`, ignores what happens, then raises `not-declared` in its own words.
async fn recorder_parent(site: &Site) -> Resp {
    let src = format!(
        "function invoke(i){{ try {{ compose(\"club/rules:child\"); }} catch (e) {{}} {} }}",
        js_raise("not-declared", "mine")
    );
    js_action(site, "zz:parent", "&calls=club/rules:child", &src).await;
    post(site, "zz:parent").await
}

#[tokio::test]
async fn a_covered_verb_cannot_leave_text_in_the_refusal_record() {
    if js_runner().is_none() {
        return;
    }
    let child = |b: HostBuilder| {
        let quotes: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
            // The host's refusal of this call quotes the route, which holds the verb's text.
            let e = ctx.compose(&format!("zz/{WORD}:x"), Vec::new()).expect_err("undeclared");
            assert_eq!(e.code, "not-declared");
            Ok(b"\"fine\"".to_vec())
        });
        host(b.register_native_verb("club/rules:child", composing(VerbKind::Function, &[]), quotes))
    };
    let r = recorder_parent(&child(HostBuilder::new())).await;
    assert!(r.text.contains(WORD), "the control: without a check the record carries the text: {}", r.text);
    let log = Log::default();
    let r = recorder_parent(&child(under("club", &log, |s| !s.holds(WORD)))).await;
    assert_absent(&r, WORD);
    assert_eq!((r.status, &r.json["restact_code"]), (UNPROCESSABLE, &json!("invalid-input")), "{}", r.text);
    assert_eq!(log.only().route, "club/rules:child", "the child's answer was accepted");
}

#[tokio::test]
async fn a_natives_refused_code_is_not_recorded() {
    if js_runner().is_none() {
        return;
    }
    let child = |b: HostBuilder| {
        host(b.register_native_verb("club/rules:child", spec(VerbKind::Function), raises("not-declared", WORD)))
    };
    let r = recorder_parent(&child(HostBuilder::new())).await;
    assert!(r.text.contains(WORD), "the control: without a check the record carries the text: {}", r.text);
    let log = Log::default();
    let r = recorder_parent(&child(under("club", &log, refuse_word))).await;
    assert_absent(&r, WORD);
    assert_eq!((r.status, &r.json["restact_code"]), (UNPROCESSABLE, &json!("invalid-input")), "{}", r.text);
    assert_eq!(log.only().message.as_deref(), Some(WORD));
}

/// An error return commits nothing whenever it is judged, so this says nothing about the order of the two.
#[tokio::test]
async fn an_actions_refused_error_leaves_its_write_unstored() {
    let log = Log::default();
    let writes_then_raises: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "v")?;
        Err(crate::InvocationError { code: "sold-out".into(), message: "none left".into() })
    });
    let mut bound = spec(VerbKind::Action);
    bound.granted_data = true;
    let b = under("zz", &log, refuse).register_native_verb("zz/{id}:go", bound, writes_then_raises);
    let site = host(b);
    assert_refused(&post(&site, "zz/a:go").await);
    assert_eq!(log.count(), 1);
    let r = get(&site, "zz/a").await;
    assert!(r.json.get("k").is_none(), "not stored: {} {}", r.status, r.text);
}

/// The verb returns normally, and the commit refuses its delete in words that quote the object's path.
#[tokio::test]
async fn a_commit_refusal_is_judged() {
    let put = |exec: &WasmtimeExecutor, delete: &str| {
        let owner = Principal { subject: Some("alice".into()), ..Default::default() };
        let policy = json!({"write": ["public"], "read": ["public"], "delete": [delete]}).to_string();
        let attrs = serde_json::from_value(json!({ "$policy": policy })).unwrap();
        exec.object_put("zz/zebra", &owner, attrs, None).expect("owner write");
    };
    let call = move |b: HostBuilder| async move {
        let engine: Arc<Mutex<Option<Arc<WasmtimeExecutor>>>> = Arc::default();
        let inside = engine.clone();
        let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
            ctx.delete()?;
            // The delete closes to this caller between the call and the commit.
            put(inside.lock().unwrap().as_ref().expect("engine"), "owner");
            Ok(b"{}".to_vec())
        });
        let mut bound = spec(VerbKind::Action);
        bound.granted_data = true;
        let site = host(b.register_native_verb("zz/{id}:go", bound, handler));
        *engine.lock().unwrap() = Some(site.exec.clone());
        put(&site.exec, "public");
        let bob = token("bob");
        stock(&site.st, "POST", "/act/zz/zebra:go", Some(&bob), &[], Some(json!({}))).await
    };
    let r = call(HostBuilder::new()).await;
    assert_eq!(
        (r.status, &r.json["restact_code"]),
        (StatusCode::FORBIDDEN, &json!("forbidden")),
        "control: {}",
        r.text
    );
    let detail = r.json["detail"].as_str().expect("detail").to_string();
    let log = Log::default();
    let r = call(under("zz", &log, |s| s.code.as_deref() != Some("forbidden"))).await;
    assert_refused(&r);
    assert_error(&log.only(), "zz/zebra:go", "forbidden", &detail);
}

/// `zz/{id}` verbs that swallow the refusal of their write under a declared property and return normally, and a
/// parent outside `zz` that passes a child's error on. Counts the native's runs.
async fn swallowing(b: HostBuilder) -> (Site, Arc<AtomicUsize>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let count = runs.clone();
    let swallows: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        count.fetch_add(1, Ordering::SeqCst);
        let _ = ctx.set("locked", "\"v\"");
        Ok(b"{}".to_vec())
    });
    let mut bound = spec(VerbKind::Action);
    bound.granted_data = true;
    bound.data_properties = vec![PropertyDef {
        name: "locked".into(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Sub("nobody".into())] },
    }];
    let mut parent = composing(VerbKind::Action, &["zz/a:native"]);
    // A child holds only the capabilities its parent has.
    parent.granted_data = true;
    let site = host(b.register_native_verb("zz/{id}:native", bound, swallows).register_native_verb(
        "yy:parent",
        parent,
        passes_on("zz/a:native"),
    ));
    if js_runner().is_some() {
        let src = r#"function invoke(i){ try { obj.set("locked", "v"); } catch (e) {} return "{}"; }"#;
        js(&site, "zz/{id}:js", "kind=action&object=allow", src).await;
        let src = r#"function handle(i){ try { obj.set("locked", "v"); } catch (e) {} return {body: "{}"}; }"#;
        js(&site, "zz/{id}:http", "kind=action&object=allow&http=true&redirects=none", src).await;
    }
    (site, runs)
}

#[tokio::test]
async fn a_property_refusal_that_ended_the_frame_is_judged() {
    // The route called and the one the check is shown.
    let mut routes = vec![("zz/a:native", "zz/a:native"), ("yy:parent", "zz/a:native")];
    if js_runner().is_some() {
        routes.extend([("zz/a:js", "zz/a:js"), ("zz/a:http", "zz/a:http")]);
    }
    let detail = "may not write property 'locked'";
    for (route, judged) in routes {
        let (site, _) = swallowing(HostBuilder::new()).await;
        let r = post(&site, route).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "control {route}: {}", r.text);
        assert_problem(&r, StatusCode::FORBIDDEN, "forbidden", detail);

        let log = Log::default();
        let (site, _) = swallowing(under("zz", &log, accept)).await;
        assert_problem(&post(&site, route).await, StatusCode::FORBIDDEN, "forbidden", detail);
        assert_eq!(log.count(), 1, "{route}: shown to the check once");
        assert_error(&log.only(), judged, "forbidden", detail);

        let (site, _) = swallowing(under("zz", &Log::default(), refuse)).await;
        let r = post(&site, route).await;
        assert_refused(&r);
        assert_absent(&r, "locked");
    }
}

/// The stored result of a keyed call is the property's refusal, never the answer a check put in its place.
#[tokio::test]
async fn a_replaced_property_refusal_is_not_stored_for_the_key() {
    let key = [("Idempotency-Key", "k-1")];
    let (site, runs) = swallowing(under("zz", &Log::default(), accept)).await;
    for _ in 0..2 {
        let r = req(&site, "POST", "/act/zz/a:native", &key, Some(json!({}))).await;
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::FORBIDDEN, &json!("forbidden")), "{}", r.text);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "control: an accepted refusal is replayed");

    let (site, runs) = swallowing(under("zz", &Log::default(), refuse)).await;
    for _ in 0..2 {
        assert_refused(&req(&site, "POST", "/act/zz/a:native", &key, Some(json!({}))).await);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the key was released");
}

#[tokio::test]
async fn a_response_the_host_refused_is_judged() {
    if js_runner().is_none() {
        return;
    }
    let call = |b: HostBuilder| async move {
        let src = "function handle(i){ response.setStatus(401); return {body: 'unreached'}; }";
        let site = host(b);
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
    assert_eq!(s.message.as_deref(), Some(detail.as_str()));
    assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "invalid-verb-response", &detail);

    let log = Log::default();
    assert_refused(&call(under("club", &log, refuse)).await);
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn a_composed_http_status_is_judged() {
    if js_runner().is_none() {
        return;
    }
    for refused in [false, true] {
        let log = Log::default();
        let decide = if refused { refuse } else { accept };
        let site = host(under_responses("club", &log, decide));
        let child = "function handle(i){ response.setStatus(404); return {body: '\"kumquat\"'}; }";
        js(&site, "club:http", "kind=function&http=true&redirects=none", child).await;
        let parent = r#"function invoke(i){ try { compose("club:http"); return "accepted"; }
            catch (e) { return String(e.message).split("\u{1}")[2]; } }"#;
        js(&site, "zz:parent", "kind=function&calls=club:http", parent).await;
        let r = get(&site, "zz:parent").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let s = log.only();
        assert_eq!((s.kind, s.route.as_str(), s.status), (SiteKind::Response, "club:http", Some(404)));
        if refused {
            assert!(r.text.contains("result-refused"), "{}", r.text);
        } else {
            assert!(r.text.contains("not-found"), "{}", r.text);
        }
    }
}
