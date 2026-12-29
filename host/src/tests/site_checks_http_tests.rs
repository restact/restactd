//! Site checks as HTTP and MCP clients see them: validators, accessors, operations, retries and caching (ADR-0221
//! D7, D11).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, StatusCode};
use serde_json::{json, Value};

use crate::site_checks::{Hook, Scope};
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, VerbKind};
use crate::{HostBuilder, InvocationError};

const WORD: &str = "kumquat";

/// Accepts while `ok` is set.
fn switched(log: &Log, ok: Arc<AtomicBool>) -> Hook {
    log.hook(move |_| ok.load(Ordering::SeqCst))
}

fn refuse_word(s: &Seen) -> bool {
    !s.holds(WORD)
}

fn field(r: &Resp, name: header::HeaderName) -> Option<&str> {
    r.headers.get(name).map(|v| v.to_str().unwrap())
}

/// A host with one function at `club:pick` whose check the flag controls.
fn flipping() -> (Site, Log, Arc<AtomicBool>) {
    let (log, ok) = (Log::default(), Arc::new(AtomicBool::new(true)));
    let b = HostBuilder::new()
        .register_site_check(Scope::under("club"), REV, switched(&log, ok.clone()))
        .register_native_verb("club:pick", produces(VerbKind::Function, "application/json"), answers("{\"a\":1}"));
    (host(b), log, ok)
}

#[tokio::test]
async fn an_accepted_answer_keeps_its_tag_and_304() {
    let (site, log, _ok) = flipping();
    let first = get(&site, "club:pick").await;
    let tag = field(&first, header::ETAG).expect("a tag").to_string();
    let again = req(&site, "GET", "/act/club:pick", &[("if-none-match", &tag)], None).await;
    assert_eq!((again.status, again.text.as_str()), (StatusCode::NOT_MODIFIED, ""));
    assert_eq!(field(&again, header::ETAG), Some(tag.as_str()));
    assert_eq!(log.count(), 2, "the 304 was judged");
}

#[tokio::test]
async fn head_and_conditional_reads_see_the_verdict() {
    let (site, log, ok) = flipping();
    let first = get(&site, "club:pick").await;
    let tag = field(&first, header::ETAG).expect("a tag").to_string();
    let head = req(&site, "HEAD", "/act/club:pick", &[], None).await;
    assert_eq!((head.status, field(&head, header::ETAG)), (StatusCode::OK, Some(tag.as_str())));
    ok.store(false, Ordering::SeqCst);
    let cells: [(&str, &[(&str, &str)]); 5] = [
        ("GET", &[]),
        ("GET", &[("if-none-match", &tag)]),
        ("GET", &[("if-none-match", "*")]),
        ("GET", &[("if-match", &tag)]),
        ("HEAD", &[("if-none-match", &tag)]),
    ];
    for (method, fields) in cells {
        let r = req(&site, method, "/act/club:pick", fields, None).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{method} {fields:?}: {}", r.text);
        assert_eq!(field(&r, header::ETAG), None, "{method} {fields:?}: a refused answer has no tag");
        if method == "GET" {
            assert_refused(&r);
        }
    }
    assert_eq!(log.count(), 7);
}

async fn tool(site: &Site, route: &str) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "call_function", "arguments": {"route": route, "input": {}}}});
    let fields = [
        ("host", "localhost"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2025-11-25"),
    ];
    let r = req(site, "POST", "/mcp", &fields, Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.json["result"].clone()
}

#[tokio::test]
async fn mcp_gets_a_tool_error() {
    let (site, log, ok) = flipping();
    let r = tool(&site, "club:pick").await;
    assert_eq!((&r["isError"], &r["structuredContent"]), (&json!(false), &json!({"a": 1})), "{r}");
    assert_eq!(log.count(), 1);
    ok.store(false, Ordering::SeqCst);
    let r = tool(&site, "club:pick").await;
    assert_eq!(r["isError"], true, "{r}");
    let problem = &r["structuredContent"];
    assert_eq!((&problem["restact_code"], &problem["detail"]), (&json!("result-refused"), &json!(REFUSED)), "{r}");
    assert!(!r.to_string().contains(REV), "{r}");
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn an_accessor_is_judged_at_its_own_route() {
    let log = Log::default();
    let b = check(HostBuilder::new(), Scope::route("things:get"), &log, refuse_word).register_native_verb(
        "things/{id}:get",
        spec(VerbKind::Function),
        answers(WORD),
    );
    let b = check(b, Scope::route("shelves:get"), &log, refuse_word).register_native_verb(
        "shelves:list",
        spec(VerbKind::Function),
        answers(WORD),
    );
    let site = host(b);
    let put = req(&site, "PUT", "/act/things/a", &[], Some(json!({"n": 1}))).await;
    assert!(put.status.is_success(), "{}", put.text);
    for (method, uri, route) in [
        ("GET", "/act/things/a", "things/a:get"),
        ("HEAD", "/act/things/a", "things/a:get"),
        ("GET", "/act/things/a:get", "things/a:get"),
        ("GET", "/act/shelves", "shelves:list"),
    ] {
        let before = log.count();
        let r = req(&site, method, uri, &[], None).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{method} {uri}: {}", r.text);
        if method == "GET" {
            assert_refused(&r);
            assert_absent(&r, WORD);
        }
        assert_eq!(log.count(), before + 1, "{method} {uri}");
        assert_eq!(log.last().route, route);
    }
    // Asked for by name, `:list` is not the object's read.
    let r = get(&site, "shelves:list").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, WORD));
    assert_eq!(log.count(), 4);
}

/// The settled operation that `name` (`operations/<id>`) names.
async fn settled(site: &Site, name: &str) -> Value {
    for _ in 0..6000 {
        let r = req(site, "GET", &format!("/{name}"), &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        if r.json["done"] == true {
            return r.json;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{name} never settled");
}

#[tokio::test]
async fn an_async_operation_stores_the_verdict_of_what_it_composed() {
    let log = Log::default();
    let b = under("club", &log, refuse_word)
        .register_native_verb("club:child", spec(VerbKind::Function), answers(format!("\"{WORD}\"")))
        .register_native_verb("zz:start", composing(VerbKind::Action, &["club:child"]), passes_on("club:child"));
    let site = host(b);
    let started = req(&site, "POST", "/act/zz:start", &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.text);
    let name = started.json["name"].as_str().expect("name").to_string();
    let done = settled(&site, &name).await;
    let listed = req(&site, "GET", "/operations", &[], None).await;
    let entry = listed.json["operations"].as_array().and_then(|a| a.iter().find(|o| o["name"] == name.as_str()));
    for op in [&done, entry.expect("listed")] {
        assert_eq!(op["error"]["restact_code"], "result-refused", "{op}");
        assert_eq!(op["error"]["detail"], REFUSED, "{op}");
        assert!(!op.to_string().contains(WORD), "{op}");
    }
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn an_idempotent_retry_never_replays_refused_text() {
    let log = Log::default();
    let ran = Arc::new(AtomicUsize::new(0));
    let counted = ran.clone();
    let raises_word: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
        counted.fetch_add(1, Ordering::SeqCst);
        Err(InvocationError { code: "sold-out".into(), message: WORD.into() })
    });
    let b = under("club", &log, |s| !s.message.as_deref().unwrap_or_default().contains(WORD)).register_native_verb(
        "club:send",
        spec(VerbKind::Action),
        raises_word,
    );
    let site = host(b);
    for _ in 0..2 {
        let r = req(&site, "POST", "/act/club:send", &[("idempotency-key", "k-1")], Some(json!({}))).await;
        assert_refused(&r);
        assert_absent(&r, WORD);
    }
    // A failed action releases the key, so the retry runs the verb again and judges it again.
    assert_eq!((ran.load(Ordering::SeqCst), log.count()), (2, 2));
}

/// Whether a cache shared between callers may not keep the response.
fn private(r: &Resp) -> bool {
    r.headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .flat_map(|v| v.to_str().unwrap().split(','))
        .any(|d| matches!(d.trim(), "private" | "no-store"))
}

#[tokio::test]
async fn every_covered_response_is_private() {
    let log = Log::default();
    let build = |b: HostBuilder| {
        host(
            b.register_native_verb("p:fine", produces(VerbKind::Function, "application/json"), answers("{}"))
                .register_native_verb("p:bad", spec(VerbKind::Function), answers(WORD))
                .register_native_verb("p:act", spec(VerbKind::Action), answers("{}"))
                .register_native_verb("q:fine", produces(VerbKind::Function, "application/json"), answers("{}")),
        )
    };
    let site = build(check_objects(under("p", &log, refuse_word), Scope::under("o"), &log, refuse_word));
    let plain = build(HostBuilder::new());
    if js_runner().is_some() {
        let src = "function handle(i){ response.setHeader('Cache-Control', 'no-store'); return {body: 'x'}; }";
        js(&site, "p:http", "kind=function&http=true&redirects=none", src).await;
    }
    for s in [&site, &plain] {
        let r = req(s, "PUT", "/act/p/obj", &[], Some(json!({"n": 1}))).await;
        assert!(r.status.is_success(), "{}", r.text);
        let r = req(s, "PUT", "/act/o/obj", &[], Some(json!({ "n": WORD }))).await;
        assert!(r.status.is_success(), "{}", r.text);
    }
    let tag = field(&get(&site, "p:fine").await, header::ETAG).expect("tag").to_string();
    let tag = tag.as_str();
    type Read<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], u16);
    let cells: [Read<'_>; 9] = [
        ("GET", "p:fine", &[], 200),
        ("GET", "p:fine", &[("if-none-match", tag)], 304),
        ("GET", "p:nothing", &[], 404),
        ("POST", "p:fine", &[], 405),
        ("GET", "p:bad", &[], 422),
        ("POST", "p:act", &[], 200),
        ("GET", "p/obj", &[], 200),
        ("GET", "o/obj", &[], 422),
        ("HEAD", "o/obj", &[], 422),
    ];
    let mut shared = Vec::new();
    for (method, route, fields, status) in cells {
        let r = req(&site, method, &format!("/act/{route}"), fields, None).await;
        assert_eq!(r.status.as_u16(), status, "{method} {route}: {}", r.text);
        if !private(&r) {
            shared.push(format!("{method} {route} {status}: {:?}", field(&r, header::CACHE_CONTROL)));
        }
    }
    assert!(shared.is_empty(), "a shared cache may keep: {shared:#?}");
    if js_runner().is_some() {
        let r = get(&site, "p:http").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(field(&r, header::CACHE_CONTROL).is_some_and(|v| v.contains("no-store")), "{:?}", r.headers);
    }
    let bob = token("bob");
    let (a, b) = (
        crate::tests::sec_principal_tests::stock(&site.st, "GET", "/act/q:fine", Some(&bob), &[], None).await,
        crate::tests::sec_principal_tests::stock(&plain.st, "GET", "/act/q:fine", Some(&bob), &[], None).await,
    );
    assert_eq!(field(&a, header::CACHE_CONTROL), field(&b, header::CACHE_CONTROL), "uncovered: unchanged");
}
