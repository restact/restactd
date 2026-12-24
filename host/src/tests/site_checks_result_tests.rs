//! Site checks on what a function returns (ADR-0220 D3 to D5, D7, D10), and the two entries only the engine sees:
//! a lifecycle hook and a custom route.
//!
//! cargo test -p restactd --lib site_checks
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;
use tracing_subscriber::layer::SubscriberExt;

use crate::site_checks::{Hook, Scope, SiteKind, SiteResult};
use crate::store::RegistrationRecord;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::failure_detail_tests::{example, js_runner};
use crate::tests::grants_tests::{token_with, Resp};
use crate::tests::http_verb_py_tests::py_runner;
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, VerbKind};
use crate::{HostBuilder, InvocationError, Principal, RouteContext, RouteResponse};

const SECRET_WORD: &str = "kumquat";

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

fn refuse_secret(s: &Seen) -> bool {
    !s.holds(SECRET_WORD)
}

/// A host answering `bytes` as `media` at `club/rules:pick`, with one check on `club`.
fn one(media: &str, bytes: &[u8], log: &Log, accept: fn(&Seen) -> bool) -> Site {
    let b = under("club", log, accept).register_native_verb(
        "club/rules:pick",
        produces(VerbKind::Function, media),
        answers(bytes.to_vec()),
    );
    host(b)
}

#[tokio::test]
async fn an_accepted_answer_is_passed_on_byte_for_byte_and_judged_each_time() {
    let body = "{ \"b\" : 1,\n  \"a\": [ 2 ] }";
    let log = Log::default();
    let site = one("application/json", body.as_bytes(), &log, accept);
    for n in 1..=2 {
        let r = get(&site, "club/rules:pick").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, body));
        assert_eq!(log.count(), n, "every call is judged, none from a cached approval");
        assert_eq!(log.last().bytes, body.as_bytes());
    }
}

#[tokio::test]
async fn a_refused_answer_is_422_result_refused_with_fixed_text() {
    let log = Log::default();
    let b = check(HostBuilder::new(), Scope::route("club/rules:pick"), &log, refuse_secret).register_native_verb(
        "club/rules:pick",
        spec(VerbKind::Function),
        answers(format!("\"{SECRET_WORD}\"")),
    );
    let site = host(b);
    // Below the scope, so that the scope's own text is in no part of the request.
    let r = get(&site, "club/rules/deeper:pick").await;
    assert_refused(&r);
    assert_absent(&r, SECRET_WORD);
    assert!(!r.text.contains("club/rules:pick"), "the scope is not named: {}", r.text);
    assert_eq!(log.only().route, "club/rules/deeper:pick");
}

#[tokio::test]
async fn a_result_shows_the_contracts_fields() {
    let log = Log::default();
    let body = r#"{"n":1}"#;
    let b = under("club", &log, accept).register_native_verb(
        "club/rules:pick",
        produces(VerbKind::Function, "application/json"),
        answers(body),
    );
    let site = host(b);
    let who = token_with("carol", json!({"roles": ["staff"], "groups": ["cooks"], "desk": "7"}));
    let r = stock(&site.st, "GET", "/act/club/rules:pick", Some(&who), &[], None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let s = log.only();
    assert_eq!(s.kind, SiteKind::Function);
    assert_eq!(s.route, "club/rules:pick");
    assert_eq!(s.bytes, body.as_bytes());
    assert_eq!(s.media_type, "application/json");
    assert_eq!(s.value, Some(json!({"n": 1})));
    assert_eq!(s.strings, Some(vec!["n".to_string()]));
    assert_eq!((s.code, s.message), (None, None));
    assert_eq!(s.caller.subject.as_deref(), Some("carol"));
    assert_eq!(s.caller.roles, ["staff"]);
    assert_eq!(s.caller.groups, ["cooks"]);
    assert_eq!(s.caller.claims.get("desk").map(String::as_str), Some("7"));
    // The verb is deployed with the default wall of two seconds.
    assert!(s.time_left > Duration::ZERO && s.time_left <= Duration::from_secs(2), "{:?}", s.time_left);
}

#[tokio::test]
async fn malformed_json_is_refused_without_running_a_hook() {
    let log = Log::default();
    let body = Arc::new(Mutex::new(Vec::new()));
    let now = body.clone();
    let handler: NativeHandler = Arc::new(move |_: &mut NativeCtx| Ok(now.lock().unwrap().clone()));
    let b = under("club", &log, accept).register_native_verb(
        "club/rules:pick",
        produces(VerbKind::Function, "application/json"),
        handler,
    );
    let site = host(b);
    let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n)).into_bytes();
    let surrogate = |json: &str| json.replace('~', "\\").into_bytes();
    let bad: Vec<(&str, Vec<u8>)> = vec![
        ("byte order mark", "\u{feff}{}".as_bytes().to_vec()),
        ("bad UTF-8", b"\"\xff\"".to_vec()),
        ("repeated name", br#"{"a":1,"a":2}"#.to_vec()),
        ("repeated name, one escaped", surrogate(r#"{"a":1,"~u0061":2}"#)),
        ("lone surrogate in a value", surrogate(r#""~ud800""#)),
        ("lone surrogate in a name", surrogate(r#"{"~ud800":1}"#)),
        ("past binary64", b"1e400".to_vec()),
        ("65 levels", nested(65)),
        ("empty", Vec::new()),
        ("two values", b"1 2".to_vec()),
    ];
    let mut failed = Vec::new();
    for (what, bytes) in bad {
        *body.lock().unwrap() = bytes;
        let r = get(&site, "club/rules:pick").await;
        if r.status != StatusCode::UNPROCESSABLE_ENTITY || r.json["restact_code"] != "result-refused" {
            failed.push(format!("{what}: {} {}", r.status, r.text));
        } else {
            assert_refused(&r);
        }
    }
    assert!(failed.is_empty(), "not refused: {failed:#?}");
    assert_eq!(log.count(), 0, "a malformed answer reaches no hook");
    for (what, bytes) in [("64 levels", nested(64)), ("an integer past 2^53", b"9007199254740993".to_vec())] {
        *body.lock().unwrap() = bytes.clone();
        let r = get(&site, "club/rules:pick").await;
        assert_eq!((r.status, r.text.as_bytes()), (StatusCode::OK, bytes.as_slice()), "{what}");
        assert_eq!(log.last().bytes, bytes, "{what}");
    }
    assert_eq!(log.count(), 2);
    assert_eq!(log.last().value, Some(json!(9_007_199_254_740_993_u64)), "integers stay exact");
}

#[tokio::test]
async fn json_types_are_recognized() {
    let json_types = [
        "application/json",
        "text/json",
        "application/x+json",
        "Application/JSON",
        "application/vnd.a+JSON; v=1",
        "application/json; charset=utf-8",
    ];
    let others = ["text/plain", "application/json-seq", "application/jsonl", "text/javascript"];
    for (media, is_json) in json_types.iter().map(|m| (*m, true)).chain(others.iter().map(|m| (*m, false))) {
        let log = Log::default();
        let site = one(media, br#"{"a":1}"#, &log, accept);
        let r = get(&site, "club/rules:pick").await;
        assert_eq!(r.status, StatusCode::OK, "{media}: {}", r.text);
        let s = log.only();
        assert_eq!(s.value, is_json.then(|| json!({"a": 1})), "{media}");
        assert_eq!(s.media_type, media, "the type the server sends");
    }
}

#[tokio::test]
async fn strings_are_decoded_or_absent() {
    async fn seen(media: &str, bytes: &[u8]) -> Seen {
        let log = Log::default();
        let site = one(media, bytes, &log, accept);
        // Through the executor: some of these bodies are not text.
        let out = invoke(&site, "club/rules:pick", "");
        assert_eq!(out.expect(media), bytes, "{media}");
        log.only()
    }
    let escaped = r#"{"k~u0065y":["b~u0061d",{"m":"x~ny"}],"n":7}"#.replace('~', "\\");
    let mut got = seen("application/json", escaped.as_bytes()).await.strings.expect("decoded strings");
    got.sort();
    assert_eq!(got, ["bad", "key", "m", "n", "x\ny"], "names and strings, decoded; numbers left out");

    for media in ["text/plain", "text/plain; charset=UTF-8"] {
        assert_eq!(seen(media, escaped.as_bytes()).await.strings, Some(vec![escaped.clone()]), "{media}");
    }
    let utf16: Vec<u8> = "hi".encode_utf16().flat_map(u16::to_be_bytes).collect();
    for (media, bytes) in [
        ("text/plain; charset=utf-16", utf16.as_slice()),
        ("text/plain; charset=iso-8859-1", b"plain".as_slice()),
        ("application/json; charset=iso-8859-1", b"\"plain\"".as_slice()),
        ("application/octet-stream", [0xff, 0x00, 0xfe].as_slice()),
    ] {
        assert_eq!(seen(media, bytes).await.strings, None, "{media}");
    }
}

/// No declared type is not JSON, whatever the bytes look like (restact#375).
#[tokio::test]
async fn an_undeclared_type_is_not_json() {
    for bytes in [r#"{"a":"b~u0061d"}"#.replace('~', "\\"), "1e400".to_string(), "plain".to_string()] {
        let log = Log::default();
        let b = under("club", &log, accept).register_native_verb(
            "club/rules:pick",
            spec(VerbKind::Function),
            answers(bytes.clone()),
        );
        let site = host(b);
        let r = get(&site, "club/rules:pick").await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, bytes.as_str()));
        let s = log.only();
        assert_eq!(s.media_type, "application/octet-stream");
        assert_eq!(s.value, None, "{bytes}");
        assert_eq!(s.strings, Some(vec![bytes.clone()]), "the text as written, no decoded strings");
    }
    let log = Log::default();
    let b = under("club", &log, accept).register_native_verb(
        "club/rules:pick",
        spec(VerbKind::Function),
        answers(vec![0xff, 0xfe]),
    );
    let site = host(b);
    assert_eq!(invoke(&site, "club/rules:pick", "").expect("accepted"), [0xff, 0xfe]);
    let s = log.only();
    assert_eq!((s.value, s.strings), (None, None));
}

#[tokio::test]
async fn an_illegal_type_is_octet_stream() {
    let log = Log::default();
    let site = one("bad\u{1}type", b"{}", &log, accept);
    let r = get(&site, "club/rules:pick").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let s = log.only();
    assert_eq!((s.media_type.as_str(), s.value), ("application/octet-stream", None));
}

#[tokio::test]
async fn a_negotiated_type_is_what_the_hook_sees() {
    let log = Log::default();
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        if ctx.accept() == Some("text/plain") {
            ctx.set_content_type("text/plain");
        }
        Ok(b"{}".to_vec())
    });
    let b = under("club", &log, accept).register_native_verb(
        "club/rules:pick",
        produces(VerbKind::Function, "application/json"),
        handler,
    );
    let site = host(b);
    for (ask, media, value) in [("text/plain", "text/plain", None), ("*/*", "application/json", Some(json!({})))] {
        let r = req(&site, "GET", "/act/club/rules:pick", &[("accept", ask)], None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let s = log.last();
        assert_eq!((s.media_type.as_str(), s.value), (media, value), "accept: {ask}");
    }
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_component_answer_is_judged() {
    let Some(wc) = example("word-count", "word_count") else { return };
    let log = Log::default();
    let site = host(under("docs", &log, refuse));
    upload(&site, "docs:wordCount", "application/wasm", "kind=function", wc).await;
    assert_refused(&get(&site, "docs:wordCount").await);
    assert_eq!(log.only().bytes, b"0");
}

#[tokio::test]
async fn a_javascript_answer_is_judged() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = host(under("club", &log, refuse_secret));
    let src = format!("function invoke(i){{ return \"{SECRET_WORD}\"; }}");
    js(&site, "club:pick", "kind=function&produces=text/plain", &src).await;
    let r = get(&site, "club:pick").await;
    assert_refused(&r);
    assert_absent(&r, SECRET_WORD);
    assert!(log.only().holds(SECRET_WORD));
}

#[tokio::test]
async fn a_python_answer_is_judged() {
    if py_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = host(under("club", &log, refuse_secret));
    let src = format!("def invoke(input):\n    return '{SECRET_WORD}'\n");
    upload(&site, "club:pick", "text/x-python", "kind=function&produces=text/plain", src.into_bytes()).await;
    let r = get(&site, "club:pick").await;
    assert_refused(&r);
    assert_absent(&r, SECRET_WORD);
    assert!(log.only().holds(SECRET_WORD));
}

#[tokio::test]
async fn the_first_refusal_stops_the_rest() {
    for first_accepts in [true, false] {
        let (first, second) = (Log::default(), Log::default());
        let decide = if first_accepts { accept } else { refuse };
        let b = check(HostBuilder::new(), Scope::under("club"), &second, accept);
        let b = check(b, Scope::route("club:pick"), &first, decide).register_native_verb(
            "club:pick",
            spec(VerbKind::Function),
            answers("{}"),
        );
        let r = get(&host(b), "club:pick").await;
        assert_eq!(r.status.is_success(), first_accepts, "{}", r.text);
        assert_eq!(first.count(), 1, "the route check goes first");
        assert_eq!(second.count(), usize::from(first_accepts));
    }
}

/// Coverage follows the called address, whatever definition answers there.
#[tokio::test]
async fn an_inherited_an_overridden_and_an_unstored_address_are_covered() {
    if js_runner().is_none() {
        return;
    }
    let returns = |v: &str| format!("function invoke(i){{ return \"{v}\"; }}");
    let text = "kind=function&produces=text/plain";
    let log = Log::default();
    let site = host(under("zq/rules", &log, refuse_secret));
    js(&site, "zq:pick", text, &returns(SECRET_WORD)).await;
    assert_eq!(get(&site, "zq:pick").await.status, StatusCode::OK, "the parent address is outside the scope");
    assert_eq!(log.count(), 0);
    // Inherited, at an address with no stored object.
    for route in ["zq/rules:pick", "zq/rules/nothing/here:pick"] {
        assert_refused(&get(&site, route).await);
        assert_eq!(log.last().route, route, "the called address, not the definition's");
    }
    js(&site, "zq/rules:pick", text, &returns(&format!("{SECRET_WORD}-2"))).await;
    assert_refused(&get(&site, "zq/rules:pick").await);
    let r = req(&site, "DELETE", "/act/zq/rules:pick/code", &[], None).await;
    assert!(r.status.is_success(), "delete the override: {} {}", r.status, r.text);
    assert_refused(&get(&site, "zq/rules:pick").await);
    js(&site, "zq/rules:pick", text, &returns("fine")).await;
    let r = get(&site, "zq/rules:pick").await;
    assert_eq!(r.status, StatusCode::OK, "the redeployed code is judged afresh: {}", r.text);
    assert!(log.last().holds("fine"));
    assert_eq!(log.count(), 5);
}

/// A host with the refused child `club/rules:child`, checked, and a parent at `zz:parent` outside the scope.
fn family(log: &Log, parent: NativeHandler) -> Site {
    let b = under("club", log, refuse_secret)
        .register_native_verb("club/rules:child", spec(VerbKind::Function), answers(format!("\"{SECRET_WORD}\"")))
        .register_native_verb("zz:parent", composing(VerbKind::Function, &["club/rules:child"]), parent);
    host(b)
}

#[tokio::test]
async fn a_native_parent_gets_the_refusal_and_can_catch_it() {
    let log = Log::default();
    let catches: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        Ok(match ctx.compose("club/rules:child", Vec::new()) {
            Ok(_) => b"accepted".to_vec(),
            Err(e) => format!("{}|{}", e.code, e.message).into_bytes(),
        })
    });
    let r = get(&family(&log, catches), "zz:parent").await;
    assert_eq!((r.status, r.text), (StatusCode::OK, format!("result-refused|{REFUSED}")));
    assert_eq!(log.only().route, "club/rules:child");

    let r = get(&family(&log, passes_on("club/rules:child")), "zz:parent").await;
    assert_refused(&r);
    assert_absent(&r, SECRET_WORD);
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_javascript_parent_gets_the_refusal_and_can_catch_it() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = family(&log, answers(""));
    let catches = r#"function invoke(i){ try { compose("club/rules:child"); return "accepted"; }
        catch (e) { return "caught:" + String(e.message).split("\u{1}").slice(2).join("|"); } }"#;
    let calls = "kind=function&calls=club/rules:child";
    js(&site, "zz:catches", calls, catches).await;
    js(&site, "zz:passes", calls, r#"function invoke(i){ return compose("club/rules:child"); }"#).await;
    let r = get(&site, "zz:catches").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.text.contains(&format!("caught:result-refused|{REFUSED}")), "{}", r.text);
    let r = get(&site, "zz:passes").await;
    assert_refused(&r);
    assert_absent(&r, SECRET_WORD);
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_python_parent_gets_the_refusal_and_can_catch_it() {
    if py_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = family(&log, answers(""));
    let catches = "def invoke(input):\n    try:\n        compose('club/rules:child', '')\n        return 'accepted'\n    except Exception as e:\n        return 'caught:' + str(e).replace(chr(1), '|')\n";
    let passes = "def invoke(input):\n    return compose('club/rules:child', '')\n";
    let calls = "kind=function&calls=club/rules:child";
    upload(&site, "zz:catches", "text/x-python", calls, catches.into()).await;
    upload(&site, "zz:passes", "text/x-python", calls, passes.into()).await;
    let r = get(&site, "zz:catches").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.text.contains("result-refused") && r.text.contains(REFUSED), "{}", r.text);
    let r = get(&site, "zz:passes").await;
    assert_refused(&r);
    assert_absent(&r, SECRET_WORD);
    assert_eq!(log.count(), 2);
}

#[tokio::test]
async fn a_component_parent_is_given_the_refusal() {
    let (Some(wc), Some(sum)) = (example("word-count", "word_count"), example("summarize", "summarize")) else {
        return;
    };
    let log = Log::default();
    let site = host(under("docs", &log, refuse));
    upload(&site, "docs:wordCount", "application/wasm", "kind=function", wc).await;
    upload(&site, "docs:summarize", "application/wasm", "kind=action&calls=docs:wordCount", sum).await;
    let r = post(&site, "docs:summarize").await;
    assert_refused(&r);
    // The parent stops at the child's refusal, and the error it passes on is judged at its own address.
    let judged: Vec<_> = log.all().into_iter().map(|s| (s.route, s.kind, s.code)).collect();
    assert_eq!(judged.len(), 2, "{judged:?}");
    assert_eq!(judged[0].0, "docs:wordCount");
    assert_eq!(judged[1], ("docs:summarize".into(), SiteKind::Error, Some("result-refused".into())));
}

#[tokio::test]
async fn the_caller_is_the_original_principal_below_an_owner_running_parent() {
    let log = Log::default();
    let mut owned = composing(VerbKind::Function, &["club:child"]);
    owned.policy = crate::policy::Policy::default_for("bob");
    owned.runs_as_owner = true;
    let child: NativeHandler = Arc::new(|ctx: &mut NativeCtx| Ok(ctx.real_subject().unwrap_or_default().into_bytes()));
    let b = under("club", &log, accept)
        .register_native_verb("zz:parent", owned, passes_on("club:child"))
        .register_native_verb("club:child", spec(VerbKind::Function), child);
    let site = host(b);
    let who = token_with("carol", json!({"roles": ["staff"], "desk": "7"}));
    let r = stock(&site.st, "GET", "/act/zz:parent", Some(&who), &[], None).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "bob"), "the child ran as the parent's owner");
    let seen = log.only().caller;
    assert_eq!(seen.subject.as_deref(), Some("carol"));
    assert_eq!(seen.roles, ["staff"]);
    assert_eq!(seen.claims.get("desk").map(String::as_str), Some("7"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_shows_its_registrant() {
    let log = Log::default();
    let b = under("club", &log, accept).register_native_verb(
        "club:tick",
        spec(VerbKind::Action),
        raises("sold-out", "none left"),
    );
    let site = host(b);
    let v = json!({"id": "sch-site1", "kind": "schedule", "owner": "alice", "target": "club:tick",
        "interval_seconds": 10, "created_at_unix": 0, "last_fired_unix": 0});
    let rec: RegistrationRecord = serde_json::from_value(v).expect("record");
    site.st.regs.store.put_registration(&rec).expect("persist");
    site.st.regs.test_insert(rec);
    assert_eq!(crate::registrations::fire_due_schedules(&site.st, 1000).await, 1, "the schedule fired");
    site.st.regs.firings_idle().await;
    let Principal { subject, roles, groups, scopes, claims, .. } = log.only().caller;
    assert_eq!(subject.as_deref(), Some("alice"));
    assert!(roles.is_empty() && groups.is_empty() && scopes.is_empty() && claims.is_empty());
}

/// An object named `:y` must not slip past `under` through the alias join.
#[tokio::test]
async fn a_lifecycle_hook_of_an_object_named_like_a_verb_is_judged() {
    let log = Log::default();
    let ran = Arc::new(Mutex::new(Vec::new()));
    let hooked = ran.clone();
    let on_create: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        hooked.lock().unwrap().push(ctx.object_path().to_string());
        Err(InvocationError { code: "sold-out".into(), message: "none left".into() })
    });
    let writer: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let path = String::from_utf8_lossy(ctx.input()).into_owned();
        ctx.set_value_at(&path, "k", &json!("v"))?;
        Ok(Vec::new())
    });
    let mut writes = spec(VerbKind::Action);
    writes.granted_data = true;
    let b = under("club/rules", &log, refuse)
        .register_native_verb("club/rules/{id}:onCreate", spec(VerbKind::Action), on_create)
        .register_native_verb("zz:write", writes, writer);
    let site = host(b);
    let paths = ["club/rules/y", "club/rules/:y"];
    for path in paths {
        invoke(&site, "zz:write", path).expect("the write stands");
    }
    assert_eq!(*ran.lock().unwrap(), paths, "the hook verb ran for both");
    let judged: Vec<String> = log.all().into_iter().map(|s| s.route).collect();
    assert_eq!(judged, paths.map(|p| format!("{p}:onCreate")), "the check judged each hook verb's error");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_route_that_invokes_an_object_named_like_a_verb_is_judged() {
    let log = Log::default();
    let mut b = under("club/rules", &log, refuse)
        .register_native_verb("club/rules:pick", spec(VerbKind::Function), answers("\"kumquat\""))
        .register_route(
            "GET",
            "/x/pick",
            Arc::new(|rc: RouteContext| {
                let out = rc.exec.invoke("club/rules/:x:pick", None, rc.caller(), Vec::new());
                let said = match out {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Err(e) => format!("{}|{}", e.code, e.message),
                };
                Ok(RouteResponse::json(said.into_bytes()))
            }),
        );
    let routes = b.take_routes();
    let site = host(b);
    let router = crate::build_router(site.st.clone(), routes);
    let r: Resp = crate::tests::grants_tests::send(router, "GET", "/x/pick", None, None).await;
    assert_eq!(r.text, format!("result-refused|{REFUSED}"));
    assert_eq!(log.only().route, "club/rules/:x:pick");
}

/// A check that returns the outcome `outcome` names, from the call's own thread.
fn failing(log: &Log, how: Arc<Mutex<&'static str>>) -> Hook {
    let log = log.clone();
    Hook::new(move |r: &SiteResult<'_>| -> Result<bool, String> {
        log.record(r);
        // Copied out, so a panic does not poison the lock.
        let mode = *how.lock().unwrap();
        match mode {
            "err" => Err("boom\nforged".to_string()),
            "panic" => panic!("boom\nforged"),
            _ => Ok(true),
        }
    })
    .skip(UNSERVED)
}

#[test]
fn a_hook_that_fails_is_500_and_logged() {
    let log = Log::default();
    let how = Arc::new(Mutex::new(""));
    let b = HostBuilder::new()
        .register_site_check(Scope::under("zq-scope"), REV, failing(&log, how.clone()))
        .register_native_verb("zq-scope:pick", spec(VerbKind::Function), answers("\"kumquat\""));
    let site = host(b);
    for (n, mode) in ["err", "panic"].into_iter().enumerate() {
        *how.lock().unwrap() = mode;
        let capture = CaptureLayer::default();
        let out = {
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
            invoke(&site, "zq-scope:pick", "")
        };
        assert!(matches!(&out, Err(InvokeError::Internal(m)) if m == CHECK_FAILED), "{mode}: {out:?}");
        assert_eq!(log.count(), 2 * n + 1);
        let lines: Vec<String> =
            capture.events().iter().map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" ")).collect();
        let line = lines.iter().find(|l| l.contains("boom")).unwrap_or_else(|| panic!("{mode}: {lines:?}"));
        assert!(!line.contains("boom\nforged"), "{mode}: the text is escaped: {line:?}");
        assert!(line.contains(REV) && line.contains("zq-scope"), "{mode}: names the registration: {line}");
        *how.lock().unwrap() = "";
        assert_eq!(invoke(&site, "zq-scope:pick", "").expect("the next call works"), b"\"kumquat\"");
    }
}

#[tokio::test]
async fn a_hook_that_fails_answers_500_with_fixed_text() {
    for mode in ["err", "panic"] {
        let log = Log::default();
        let b = HostBuilder::new()
            .register_site_check(Scope::under("club"), REV, failing(&log, Arc::new(Mutex::new(mode))))
            .register_native_verb("club:pick", spec(VerbKind::Function), answers("\"kumquat\""));
        let r = get(&host(b), "club:pick").await;
        assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
        assert_absent(&r, "boom");
        assert_absent(&r, SECRET_WORD);
        assert_eq!(log.count(), 1);
    }
}

/// Returns after the deadline it was given, and never waits longer than 20 s.
fn outwait(deadline: Instant) {
    let cap = Instant::now() + Duration::from_secs(20);
    while Instant::now() <= deadline && Instant::now() < cap {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A check that, while `late` is set, answers `verdict` after its deadline.
fn lagging(log: &Log, late: Arc<AtomicBool>, verdict: Result<bool, &'static str>) -> Hook {
    let log = log.clone();
    Hook::new(move |r: &SiteResult<'_>| -> Result<bool, &'static str> {
        log.record(r);
        if !late.load(Ordering::SeqCst) {
            return Ok(true);
        }
        outwait(r.deadline());
        verdict
    })
    .skip(UNSERVED)
}

#[tokio::test]
async fn a_late_hook_is_504_whatever_it_answered() {
    for verdict in [Ok(true), Ok(false), Err("boom")] {
        let (log, late) = (Log::default(), Arc::new(AtomicBool::new(false)));
        let b = HostBuilder::new()
            .register_site_check(Scope::under("club"), REV, lagging(&log, late.clone(), verdict))
            .register_native_verb("club:pick", spec(VerbKind::Function), answers("{}"));
        let site = host(b);
        assert_eq!(get(&site, "club:pick").await.status, StatusCode::OK, "in time");
        late.store(true, Ordering::SeqCst);
        let r = get(&site, "club:pick").await;
        assert_problem(&r, StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
        assert_eq!(log.count(), 2);
    }
}

#[tokio::test]
async fn a_hooks_time_ends_with_the_parents_wall() {
    let (log, late) = (Log::default(), Arc::new(AtomicBool::new(false)));
    let mut child = spec(VerbKind::Function);
    child.limits.wall_clock_ms = 15_000;
    let b = HostBuilder::new()
        .register_site_check(Scope::under("club"), REV, lagging(&log, late.clone(), Ok(true)))
        .register_native_verb("club:child", child, answers("{}"))
        .register_native_verb("zz:parent", composing(VerbKind::Function, &["club:child"]), passes_on("club:child"));
    let site = host(b);
    assert_eq!(get(&site, "zz:parent").await.status, StatusCode::OK, "in time");
    assert!(log.last().time_left <= Duration::from_secs(2), "the parent's two seconds, not the child's fifteen");
    late.store(true, Ordering::SeqCst);
    let r = get(&site, "zz:parent").await;
    // The detail says which of the parent's two clocks noticed first, so only status and code are fixed.
    assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::GATEWAY_TIMEOUT, &json!("timeout")), "{}", r.text);
    assert_eq!(log.count(), 2);
    assert!(log.last().deadline < Instant::now());
}

#[tokio::test]
async fn an_answer_over_the_host_cap_is_500() {
    let cap = crate::MAX_REQUEST_BODY_BYTES;
    for (len, status, calls) in [(cap, StatusCode::OK, 1), (cap + 1, StatusCode::INTERNAL_SERVER_ERROR, 0)] {
        let log = Log::default();
        let site = one("text/plain", &vec![b'a'; len], &log, accept);
        let r = get(&site, "club/rules:pick").await;
        assert_eq!(r.status, status, "{len} bytes");
        if status == StatusCode::OK {
            assert_eq!(r.text.len(), len);
        } else {
            assert_problem(&r, status, "internal", CHECK_FAILED);
        }
        assert_eq!(log.count(), calls, "{len} bytes: the cap comes before any hook");
    }
}

/// The same bytes, tag and header fields as on a host with no registration.
#[tokio::test]
async fn an_uncovered_address_is_unchanged() {
    let answer = |log: Option<&Log>| {
        let b = match log {
            Some(log) => under("club", log, refuse),
            None => HostBuilder::new(),
        };
        let spec = produces(VerbKind::Function, "application/json");
        host(b.register_native_verb("clubhouse:pick", spec.clone(), answers(r#"{"a":1}"#)).register_native_verb(
            "club:pick",
            spec,
            answers(r#"{"a":1}"#),
        ))
    };
    let log = Log::default();
    let (with, without) = (answer(Some(&log)), answer(None));
    let (a, b) = (get(&with, "clubhouse:pick").await, get(&without, "clubhouse:pick").await);
    assert_eq!((a.status, &a.text), (b.status, &b.text));
    assert_eq!(format!("{:?}", a.headers), format!("{:?}", b.headers));
    assert_eq!(log.count(), 0);
    assert_refused(&get(&with, "club:pick").await);
    assert_eq!(log.count(), 1, "the registration is live");
}
