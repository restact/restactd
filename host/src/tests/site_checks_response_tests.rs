//! Site checks on what an HTTP verb answers (ADR-0221): judged once as `response`, before the commit.
//!
//! cargo test -p restactd --lib site_checks_response
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::site_checks::registry::{Served, SiteRegistry};
use crate::site_checks::{Hook, Scope, SiteKind, SiteResult, Skip};
use crate::tests::failure_detail_tests::js_runner;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::site_checks_support::*;
use crate::tests::webhook_verify_tests::{deliver, gated, github, plain, send, Gated, Opts, Rig, KEY, R, WHO};
use crate::{HostBuilder, RouteContext, RouteResponse};

const MARKER: &str = "kumquat";
/// The header fields a refusal must not carry over from the verb.
const VERB_FIELDS: [&str; 3] = ["content-disposition", "content-language", "location"];

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

/// No string the check was shown holds `word`.
fn without(word: &'static str) -> impl Fn(&Seen) -> bool + Send + Sync + 'static {
    move |s| !s.strings.as_ref().is_some_and(|all| all.iter().any(|t| t.contains(word)))
}

fn club(log: &Log, decide: impl Fn(&Seen) -> bool + Send + Sync + 'static) -> Site {
    host(under_responses("club", log, decide))
}

/// A JavaScript string literal.
fn lit(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

/// An HTTP verb that sets `status`, then `fields` in order; `body` is an expression, empty for no body.
fn handle(status: u16, fields: &[(&str, &str)], body: &str) -> String {
    let sets: String = fields
        .iter()
        .map(|(n, v)| {
            if n.eq_ignore_ascii_case("content-type") {
                format!("response.setContentType({}); ", lit(v))
            } else {
                format!("response.setHeader({}, {}); ", lit(n), lit(v))
            }
        })
        .collect();
    let body = if body.is_empty() { String::new() } else { format!("body: {body}") };
    format!("function handle(i){{ response.setStatus({status}); {sets}return {{{body}}}; }}")
}

/// `extra` is added to the deploy query and starts with `&` when not empty.
async fn http(site: &Site, route: &str, kind: &str, extra: &str, src: &str) {
    let redirects = if extra.contains("redirects=") { "" } else { "&redirects=none" };
    js(site, route, &format!("kind={kind}&http=true{redirects}{extra}"), src).await;
}

/// An answer as it went out, `date` left out.
#[derive(Debug, PartialEq)]
struct Wire {
    status: StatusCode,
    fields: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn wire(site: &Site, kind: &str, route: &str) -> Wire {
    let (method, body) = if kind == "function" { ("GET", String::new()) } else { ("POST", "{}".to_string()) };
    let req = Request::builder()
        .method(method)
        .uri(format!("/act/{route}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let resp = crate::build_router(site.st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let mut fields: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(n, _)| **n != header::DATE)
        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    fields.sort();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
    Wire { status, fields, body }
}

fn field<'a>(r: &'a Resp, name: &str) -> Option<&'a str> {
    r.headers.get(name).map(|v| v.to_str().unwrap())
}

fn pairs(fields: &[(&str, &str)]) -> Vec<(String, String)> {
    fields.iter().map(|(n, v)| ((*n).to_string(), (*v).to_string())).collect()
}

fn strings(of: &[&str]) -> Option<Vec<String>> {
    Some(of.iter().map(|s| (*s).to_string()).collect())
}

#[track_caller]
fn none_of_the_verbs(r: &Resp) {
    for name in VERB_FIELDS {
        assert_eq!(field(r, name), None, "{name} is not sent: {}", r.text);
    }
}

#[track_caller]
fn refused_answer(r: &Resp, marker: &str) {
    assert_refused(r);
    none_of_the_verbs(r);
    assert_absent(r, marker);
}

// ---- what an accepted answer shows -------------------------------------------------------------------

#[tokio::test]
async fn an_http_verb_is_sent_as_without_the_option_and_judged_as_a_response() {
    if js_runner().is_none() {
        return;
    }
    let body = r#"{"a":"x","b":["y"]}"#;
    for kind in ["action", "function"] {
        let mut fields =
            vec![("content-language", "en, fr"), ("content-disposition", r#"attachment; filename="report.txt""#)];
        // Only a function may set Cache-Control.
        if kind == "function" {
            fields.push(("cache-control", "no-store"));
        }
        let src = handle(200, &fields, &lit(body));
        let log = Log::default();
        let checked = club(&log, accept);
        let plain = host(HostBuilder::new());
        for site in [&checked, &plain] {
            http(site, "club:http", kind, "", &src).await;
        }
        let want = wire(&plain, kind, "club:http").await;
        assert_eq!(want.status, StatusCode::OK, "{kind}: {want:?}");
        assert_eq!(wire(&checked, kind, "club:http").await, want, "{kind}");

        let s = log.only();
        assert_eq!((s.kind, s.route.as_str(), s.status), (SiteKind::Response, "club:http", Some(200)), "{kind}");
        assert_eq!(s.media_type, "application/json", "{kind}");
        assert_eq!(String::from_utf8_lossy(&s.bytes), body, "{kind}");
        assert_eq!(s.value, Some(json!({"a": "x", "b": ["y"]})), "{kind}");
        assert_eq!((s.code.as_deref(), s.message.as_deref()), (None, None), "{kind}");
        assert_eq!(s.headers, Some(pairs(&fields)), "{kind}");
        let mut expected = vec!["a", "x", "b", "y"];
        expected.extend(fields.iter().map(|(_, v)| *v));
        assert_eq!(s.strings, strings(&expected), "{kind}");
    }
}

#[tokio::test]
async fn the_decoded_name_of_an_encoded_filename_comes_after_every_header_value() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = club(&log, accept);
    let fields = [("content-disposition", "attachment; filename*=UTF-8''%C3%A9.txt"), ("content-language", "en, fr")];
    http(&site, "club:http", "action", "", &handle(200, &fields, &lit(r#""x""#))).await;
    let r = post(&site, "club:http").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let sent = field(&r, "content-disposition").expect("sent");
    let s = log.only();
    assert_eq!(s.headers, Some(pairs(&[("content-disposition", sent), ("content-language", "en, fr")])));
    assert_eq!(s.strings, strings(&["x", sent, "en, fr", "é.txt"]));
}

#[tokio::test]
async fn the_decoded_name_of_an_inline_filename_is_there_too() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = club(&log, accept);
    let fields = [("content-disposition", "inline; filename*=UTF-8''%C3%A9.txt")];
    http(&site, "club:http", "action", "", &handle(200, &fields, &lit(r#""x""#))).await;
    let r = post(&site, "club:http").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(log.only().strings.expect("strings").last().map(String::as_str), Some("é.txt"));
}

#[tokio::test]
async fn the_type_is_the_one_the_verb_set_not_the_one_it_was_deployed_with() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = club(&log, accept);
    let src = handle(200, &[("content-type", "text/html")], &lit("<p>x</p>"));
    http(&site, "club:http", "action", "&produces=text%2Fplain&http_produces=text%2Fhtml", &src).await;
    let r = post(&site, "club:http").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let sent = field(&r, "content-type").expect("sent");
    assert!(sent.starts_with("text/html"), "{sent}");
    let s = log.only();
    assert_eq!((s.media_type.as_str(), &s.value), (sent, &None));
}

#[tokio::test]
async fn a_forced_attachment_is_shown_as_sent() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = club(&log, accept);
    let src = handle(200, &[("content-disposition", r#"inline; filename="a.svg""#)], &lit("<svg/>"));
    http(&site, "club:http", "action", "&produces=image%2Fsvg%2Bxml", &src).await;
    let r = post(&site, "club:http").await;
    let sent = r#"attachment; filename="a.svg""#;
    assert_eq!(field(&r, "content-disposition"), Some(sent), "{}", r.text);
    let s = log.only();
    assert_eq!(s.headers, Some(pairs(&[("content-disposition", sent)])));
    assert!(s.strings.expect("strings").iter().any(|t| t == sent));
}

#[tokio::test]
async fn a_field_set_twice_is_judged_with_the_value_that_is_sent() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = club(&log, accept);
    let fields = [("Content-Language", "de"), ("content-language", "en")];
    http(&site, "club:http", "action", "", &handle(200, &fields, &lit(r#""x""#))).await;
    let r = post(&site, "club:http").await;
    assert_eq!(field(&r, "content-language"), Some("en"), "{}", r.text);
    let s = log.only();
    assert_eq!(s.headers, Some(pairs(&[("content-language", "en")])));
    assert_eq!(s.strings, strings(&["x", "en"]));
}

/// The error kind is judged whatever `responses` says, so this holds with the skip too.
#[tokio::test]
async fn a_filename_that_does_not_decode_is_an_error_the_host_raised_judged_as_one() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = club(&log, accept);
    let fields = [("content-disposition", "attachment; filename*=UTF-8''%FF")];
    http(&site, "club:http", "action", "", &handle(200, &fields, &lit(r#""x""#))).await;
    let r = post(&site, "club:http").await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-verb-response", "{}", r.text);
    let s = log.only();
    assert_eq!((s.kind, s.code.as_deref()), (SiteKind::Error, Some("invalid-verb-response")));
    assert_eq!((s.status, s.headers), (None, None), "an error is not a response");
}

// ---- the marker anywhere the verb chooses ------------------------------------------------------------

/// The answer with a harmless word is sent, the same with `marker` is refused and shows nothing of it.
async fn refused_with_the_marker(extra: &str, marker: &'static str, answer: impl Fn(&str) -> String) {
    let log = Log::default();
    let site = club(&log, without(marker));
    http(&site, "club:ok", "action", extra, &answer("heron")).await;
    http(&site, "club:bad", "action", extra, &answer(marker)).await;
    let control = post(&site, "club:ok").await;
    assert!(control.status.as_u16() < 400, "control: {}", control.text);
    assert_eq!(field(&control, "content-language"), Some("en, fr"), "control: sent");
    refused_answer(&post(&site, "club:bad").await, marker);
    assert_eq!(log.count(), 2);
}

const LANG: (&str, &str) = ("content-language", "en, fr");

#[tokio::test]
async fn the_marker_in_the_body_is_refused_with_none_of_the_verbs_headers() {
    if js_runner().is_none() {
        return;
    }
    refused_with_the_marker("", MARKER, |w| handle(200, &[LANG], &lit(&format!("\"{w}\"")))).await;
}

#[tokio::test]
async fn the_marker_in_filename_is_refused_with_none_of_the_verbs_headers() {
    if js_runner().is_none() {
        return;
    }
    refused_with_the_marker("", MARKER, |w| {
        let disposition = format!("attachment; filename=\"{w}\"");
        handle(200, &[LANG, ("content-disposition", &disposition)], &lit(r#""x""#))
    })
    .await;
}

/// The word is in no header as sent, only in the name the server decodes.
#[tokio::test]
async fn the_marker_in_an_encoded_filename_is_refused_with_none_of_the_verbs_headers() {
    if js_runner().is_none() {
        return;
    }
    refused_with_the_marker("", "plövér", |w| {
        let encoded: String = w
            .bytes()
            .map(|b| if b.is_ascii_alphabetic() { char::from(b).to_string() } else { format!("%{b:02X}") })
            .collect();
        let disposition = format!("attachment; filename*=UTF-8''{encoded}");
        handle(200, &[LANG, ("content-disposition", &disposition)], &lit(r#""x""#))
    })
    .await;
}

#[tokio::test]
async fn the_marker_in_location_with_303_is_refused_with_none_of_the_verbs_headers() {
    if js_runner().is_none() {
        return;
    }
    refused_with_the_marker("&redirects=same-origin", MARKER, |w| {
        handle(303, &[LANG, ("location", &format!("/{w}"))], "")
    })
    .await;
}

#[tokio::test]
async fn an_answer_of_400_or_more_is_judged() {
    if js_runner().is_none() {
        return;
    }
    for status in [404, 422] {
        let log = Log::default();
        let site = club(&log, without(MARKER));
        http(&site, "club:ok", "action", "", &handle(status, &[LANG], &lit(r#""gone""#))).await;
        http(&site, "club:bad", "action", "", &handle(status, &[LANG], &lit(r#""kumquat""#))).await;
        let r = post(&site, "club:ok").await;
        assert_eq!((r.status.as_u16(), r.text.as_str()), (status, r#""gone""#));
        assert_eq!(field(&r, "content-language"), Some("en, fr"), "{status}");
        let s = log.only();
        assert_eq!((s.kind, s.status), (SiteKind::Response, Some(status)));
        refused_answer(&post(&site, "club:bad").await, MARKER);
        assert_eq!(log.count(), 2, "{status}");
    }
}

#[tokio::test]
async fn an_http_actions_status_is_sent_when_accepted_and_refused_with_the_marker() {
    if js_runner().is_none() {
        return;
    }
    for (status, word) in [(200, "a heron"), (404, "a lost heron")] {
        let log = Log::default();
        let site = club(&log, without(MARKER));
        let good = json!([word]).to_string();
        let bad = json!([format!("{word} {MARKER}")]).to_string();
        http(&site, "club:ok", "action", "", &handle(status, &[("content-language", "en")], &lit(&good))).await;
        http(&site, "club:bad", "action", "", &handle(status, &[("content-language", "en")], &lit(&bad))).await;
        let r = post(&site, "club:ok").await;
        assert_eq!((r.status.as_u16(), r.text.as_str()), (status, good.as_str()));
        assert_eq!(field(&r, "content-language"), Some("en"), "{status}");
        refused_answer(&post(&site, "club:bad").await, MARKER);
    }
}

#[tokio::test]
async fn an_answer_without_a_body_is_judged_with_no_value_and_sent_as_set() {
    if js_runner().is_none() {
        return;
    }
    type Cell = (u16, &'static str, &'static [(&'static str, &'static str)]);
    let cells: [Cell; 4] = [
        (204, "", &[]),
        (202, "", &[LANG]),
        (303, "&redirects=same-origin", &[("location", "/heron")]),
        // A type that is not text.
        (204, "&produces=image%2Fpng", &[]),
    ];
    for (status, extra, fields) in cells {
        let what = format!("{status}{extra}");
        let src = handle(status, fields, "");
        let log = Log::default();
        let checked = club(&log, accept);
        let plain = host(HostBuilder::new());
        for site in [&checked, &plain] {
            http(site, "club:http", "action", extra, &src).await;
        }
        let want = wire(&plain, "action", "club:http").await;
        assert_eq!(want.status.as_u16(), status, "{what}: {want:?}");
        assert_eq!(wire(&checked, "action", "club:http").await, want, "{what}");
        let s = log.only();
        assert_eq!((s.kind, s.status), (SiteKind::Response, Some(status)), "{what}");
        assert_eq!((&s.value, s.bytes.len()), (&None, 0), "{what}");
        assert_eq!(s.headers, Some(pairs(fields)), "{what}");
        let values: Vec<&str> = fields.iter().map(|(_, v)| *v).collect();
        assert_eq!(s.strings, strings(&values), "{what}");
    }
}

#[tokio::test]
async fn a_body_that_is_not_utf_8_text_has_no_strings_and_its_file_name_is_in_headers() {
    if js_runner().is_none() {
        return;
    }
    let cells: [(&str, &[u8]); 2] =
        [("image%2Fpng", &[0x89, 0x50, 0x4e, 0x47, 0xff, 0x00]), ("text%2Fplain%3B%20charset%3Diso-8859-1", b"hi")];
    for (produces, body) in cells {
        let log = Log::default();
        let site = club(&log, |s| !s.headers.as_ref().is_some_and(|h| h.iter().any(|(_, v)| v.contains(MARKER))));
        let extra = format!("&produces={produces}");
        let bytes = format!("new Uint8Array({})", serde_json::to_string(body).unwrap());
        let heron = r#"attachment; filename="heron""#;
        let marked = r#"attachment; filename="kumquat""#;
        http(&site, "club:ok", "action", &extra, &handle(200, &[("content-disposition", heron)], &bytes)).await;
        http(&site, "club:bad", "action", &extra, &handle(200, &[("content-disposition", marked)], &bytes)).await;
        let r = wire(&site, "action", "club:ok").await;
        assert_eq!((r.status, r.body.as_slice()), (StatusCode::OK, body), "{produces}");
        let s = log.only();
        assert_eq!(s.strings, None, "{produces}");
        assert_eq!(s.headers, Some(pairs(&[("content-disposition", heron)])), "{produces}");
        refused_answer(&post(&site, "club:bad").await, MARKER);
        assert_eq!(log.last().strings, None, "{produces}");
    }
}

#[tokio::test]
async fn a_json_type_with_malformed_bytes_is_refused_without_a_check() {
    if js_runner().is_none() {
        return;
    }
    for status in [200, 422] {
        let log = Log::default();
        let site = club(&log, accept);
        http(&site, "club:ok", "action", "", &handle(status, &[LANG], &lit("0"))).await;
        let r = post(&site, "club:ok").await;
        assert_eq!(r.status.as_u16(), status, "control: {}", r.text);
        for (route, body) in [("club:cut", r#"["kumquat","#), ("club:twice", r#"{"a":1,"a":"kumquat"}"#)] {
            http(&site, route, "action", "", &handle(status, &[LANG], &lit(body))).await;
            refused_answer(&post(&site, route).await, MARKER);
        }
        assert_eq!(log.count(), 1, "{status}: only the control was checked");
    }
}

#[tokio::test]
async fn a_body_one_byte_over_the_cap_is_500_internal_without_a_check() {
    if js_runner().is_none() {
        return;
    }
    let cap = crate::MAX_REQUEST_BODY_BYTES;
    let extra = "&produces=text%2Fplain&mem_mb=128&fuel=4000000000";
    for status in [200, 404] {
        let log = Log::default();
        let site = club(&log, accept);
        let filled = |n: usize| format!("new Uint8Array({n}).fill(97)");
        http(&site, "club:at", "action", extra, &handle(status, &[], &filled(cap))).await;
        http(&site, "club:over", "action", extra, &handle(status, &[LANG], &filled(cap + 1))).await;
        let at = wire(&site, "action", "club:at").await;
        assert_eq!((at.status.as_u16(), at.body.len()), (status, cap), "control: the cap itself passes");
        assert_eq!(log.count(), 1);
        let over = post(&site, "club:over").await;
        assert_eq!(over.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", over.text.len());
        assert_eq!(over.json["restact_code"], "internal");
        none_of_the_verbs(&over);
        assert_eq!(log.count(), 1, "the check was not asked");
    }
}

// ---- the verb's writes follow the decision -----------------------------------------------------------

const WRITTEN: [&str; 3] = ["club/b", "shelf/y", "shelf/z"];
/// Writes its own object and two others before it answers.
const WRITER: &str = r#"function handle(i){ obj.set("k", "v"); obj.setAt("shelf/y", "k", "v");
    obj.setAt("shelf/z", "k", "v"); response.setHeader("content-language", "en"); return {body: "\"done\""}; }"#;

async fn writer(b: HostBuilder, extra: &str) -> Site {
    writer_of(b, extra, WRITER).await
}

async fn writer_of(b: HostBuilder, extra: &str, src: &str) -> Site {
    let site = host(b);
    for path in WRITTEN {
        let r = req(&site, "PUT", &format!("/act/{path}"), &[], Some(json!({"k": "0"}))).await;
        assert!(r.status.is_success(), "seed {path}: {}", r.text);
    }
    http(&site, "club/b:h", "action", extra, src).await;
    site
}

async fn assert_written(site: &Site, value: &str) {
    for path in WRITTEN {
        let r = req(site, "GET", &format!("/act/{path}"), &[], None).await;
        assert_eq!(r.json["k"], value, "{path}: {}", r.text);
    }
}

#[tokio::test]
async fn an_accepted_answer_has_all_its_writes() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = writer(under_responses("club", &log, accept), "").await;
    let r = post(&site, "club/b:h").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_written(&site, "v").await;
    assert_eq!(log.only().kind, SiteKind::Response);
}

#[tokio::test]
async fn a_refused_answer_writes_nothing() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let site = writer(under_responses("club", &log, refuse), "").await;
    refused_answer(&post(&site, "club/b:h").await, "done");
    assert_written(&site, "0").await;
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn an_accepted_status_of_400_or_more_is_sent_and_nothing_is_written() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let src = WRITER.replace("return {body", "return {status: 409, body");
    let site = writer_of(under_responses("club", &log, accept), "", &src).await;
    let r = post(&site, "club/b:h").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::CONFLICT, r#""done""#));
    assert_eq!(field(&r, "content-language"), Some("en"));
    assert_written(&site, "0").await;
    assert_eq!(log.only().status, Some(409));
}

/// A check that answers with `verdict`, after its deadline when `late`.
fn answering(log: &Log, late: bool, verdict: Result<bool, &'static str>) -> Hook {
    let log = log.clone();
    Hook::new(move |r: &SiteResult<'_>| -> Result<bool, &'static str> {
        log.record(r);
        if late {
            outwait(r.deadline());
        }
        verdict
    })
    .skip(JUDGES_RESPONSES)
}

#[tokio::test]
async fn a_check_that_fails_is_500_and_nothing_is_written() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let hook = answering(&log, false, Err("model down"));
    let site = writer(HostBuilder::new().register_site_check(Scope::under("club"), REV, hook), "").await;
    let r = post(&site, "club/b:h").await;
    assert_problem(&r, StatusCode::INTERNAL_SERVER_ERROR, "internal", CHECK_FAILED);
    none_of_the_verbs(&r);
    assert_written(&site, "0").await;
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn a_check_that_hangs_is_504_and_nothing_is_written() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let hook = answering(&log, true, Ok(true));
    let b = HostBuilder::new().register_site_check(Scope::under("club"), REV, hook);
    let site = writer(b, "&wall_ms=8000").await;
    let r = post(&site, "club/b:h").await;
    assert_problem(&r, StatusCode::GATEWAY_TIMEOUT, "timeout", TIMED_OUT);
    none_of_the_verbs(&r);
    assert_written(&site, "0").await;
    assert_eq!(log.count(), 1, "the check ran");
}

// ---- the tag of an HTTP function ---------------------------------------------------------------------

/// An accepted function answer's tag, on a host whose rule has since been tightened.
async fn tagged() -> (Site, Log, String) {
    let (log, allow) = (Log::default(), Arc::new(AtomicBool::new(true)));
    let rule = allow.clone();
    let site = club(&log, move |_| rule.load(Ordering::SeqCst));
    http(&site, "club:http", "function", "", &handle(200, &[LANG], &lit(r#""kumquat""#))).await;
    let first = get(&site, "club:http").await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let tag = field(&first, "etag").expect("an accepted answer has a tag").to_string();
    let again = req(&site, "GET", "/act/club:http", &[("if-none-match", &tag)], None).await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED, "control: the rule unchanged");
    allow.store(false, Ordering::SeqCst);
    (site, log, tag)
}

#[tokio::test]
async fn head_of_a_refused_answer_is_422_without_a_body() {
    if js_runner().is_none() {
        return;
    }
    let (site, log, _tag) = tagged().await;
    let head = req(&site, "HEAD", "/act/club:http", &[], None).await;
    assert_eq!((head.status, head.text.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, ""));
    assert_eq!(field(&head, "etag"), None);
    none_of_the_verbs(&head);
    assert_eq!(log.count(), 3, "the HEAD was judged");
}

#[tokio::test]
async fn the_old_tag_after_the_rule_tightened_is_refused_never_304() {
    if js_runner().is_none() {
        return;
    }
    let (site, log, tag) = tagged().await;
    for value in [tag.as_str(), "*"] {
        let r = req(&site, "GET", "/act/club:http", &[("if-none-match", value)], None).await;
        refused_answer(&r, MARKER);
        assert_eq!(field(&r, "etag"), None, "{value}");
    }
    assert_eq!(log.count(), 4);
}

// ---- composition and the other doors -----------------------------------------------------------------

/// Hands back the child's answer, or the code of its error.
const PARENT: &str = r#"function invoke(i){ try { return compose("kid:h"); } catch (e) { return String(e.message).split("\u{1}")[2]; } }"#;

#[tokio::test]
async fn a_child_that_answered_hands_the_parent_result_refused() {
    if js_runner().is_none() {
        return;
    }
    for (status, own) in [(200, "ok"), (404, "not-found")] {
        let (log, allow) = (Log::default(), Arc::new(AtomicBool::new(true)));
        let rule = allow.clone();
        let site = host(under_responses("kid", &log, move |_| rule.load(Ordering::SeqCst)));
        http(&site, "kid:h", "function", "", &handle(status, &[], &lit(r#""ok""#))).await;
        js(&site, "p:run", "kind=function&calls=kid:h", PARENT).await;
        let r = get(&site, "p:run").await;
        assert!(r.text.contains(own), "control {status}: {}", r.text);
        allow.store(false, Ordering::SeqCst);
        let r = get(&site, "p:run").await;
        assert!(r.text.contains("result-refused"), "{status}: {}", r.text);
        assert_eq!(log.count(), 2);
        let s = log.last();
        assert_eq!((s.kind, s.route.as_str(), s.status), (SiteKind::Response, "kid:h", Some(status)));
    }
}

#[tokio::test]
async fn an_accepted_child_status_becomes_the_parents_error_once() {
    if js_runner().is_none() {
        return;
    }
    let child = handle(404, &[], &lit(r#""kumquat""#));
    let parent = r#"function invoke(i){ return compose("kid:h"); }"#;
    let log = Log::default();
    let checked = host(under_responses("/", &log, accept));
    let plain = host(HostBuilder::new());
    for site in [&checked, &plain] {
        http(site, "kid:h", "function", "", &child).await;
        js(site, "p:run", "kind=function&calls=kid:h", parent).await;
    }
    let want = get(&plain, "p:run").await;
    let r = get(&checked, "p:run").await;
    assert_eq!((r.status, &r.json["restact_code"]), (want.status, &want.json["restact_code"]), "{}", r.text);
    let seen: Vec<_> = log.all().into_iter().map(|s| (s.kind, s.route, s.status)).collect();
    assert_eq!(
        seen,
        [(SiteKind::Response, "kid:h".to_string(), Some(404)), (SiteKind::Error, "p:run".to_string(), None),]
    );
}

#[tokio::test]
async fn an_http_verb_over_mcp_is_a_tool_error_with_the_code() {
    if js_runner().is_none() {
        return;
    }
    for (kind, tool) in [("function", "call_function"), ("action", "call_action")] {
        let log = Log::default();
        let site = club(&log, without(MARKER));
        http(&site, "club:http", kind, "", &handle(200, &[], &lit(r#""kumquat""#))).await;
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": {"route": "club:http", "input": {}}}});
        let fields = [
            ("host", "localhost"),
            ("accept", "application/json, text/event-stream"),
            ("mcp-protocol-version", "2025-11-25"),
        ];
        let r = req(&site, "POST", "/mcp", &fields, Some(body)).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let result: &Value = &r.json["result"];
        assert_eq!(result["isError"], true, "{tool}: {}", r.text);
        assert_eq!(result["structuredContent"]["restact_code"], "result-refused", "{tool}: {}", r.text);
        assert_absent(&r, MARKER);
        assert_eq!(log.count(), 1, "{tool}");
        assert_eq!(log.last().kind, SiteKind::Response, "{tool}");
    }
}

#[tokio::test]
async fn an_invoke_from_a_custom_route_is_refused() {
    if js_runner().is_none() {
        return;
    }
    let log = Log::default();
    let mut b = under_responses("club", &log, without(MARKER)).register_route(
        "GET",
        "/x/{word}",
        Arc::new(|rc: RouteContext| {
            let route = if rc.path.ends_with("/bad") { "club:bad" } else { "club:ok" };
            let said = match rc.exec.invoke(route, None, rc.caller(), Vec::new()) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => format!("{}|{}", e.code, e.message),
            };
            Ok(RouteResponse::json(said.into_bytes()))
        }),
    );
    let routes = b.take_routes();
    let site = host(b);
    http(&site, "club:ok", "function", "", &handle(200, &[], &lit(r#""heron""#))).await;
    http(&site, "club:bad", "function", "", &handle(200, &[], &lit(r#""kumquat""#))).await;
    let router = crate::build_router(site.st.clone(), routes);
    let ok = crate::tests::grants_tests::send(router.clone(), "GET", "/x/ok", None, None).await;
    assert_eq!(ok.text, r#""heron""#, "control");
    let bad = crate::tests::grants_tests::send(router, "GET", "/x/bad", None, None).await;
    assert_eq!(bad.text, format!("result-refused|{REFUSED}"));
    assert_eq!(log.count(), 2);
}

// ---- a webhook delivery ------------------------------------------------------------------------------

/// Counts its commits on the bound object, then answers `status`.
fn delivered(status: u16) -> String {
    format!(
        r#"function handle(i){{ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n));
        response.setHeader("content-language", "en"); return {{status: {status}, body: "\"done\""}}; }}"#
    )
}

/// A verify-gated `src` of alice on a host that has `hook` on the whole site.
async fn webhook(hook: Hook, src: &str, extra: &str) -> Option<(Rig, Gated)> {
    let rig = Rig::open(Opts::checked(HostBuilder::new().register_site_check(Scope::under("/"), REV, hook)))?;
    let g = gated(&rig.st, "alice", "github", src, extra).await;
    Some((rig, g))
}

const DELIVERY: &[u8] = br#"{"d":1}"#;

/// The delivery, sent with bob's credential.
async fn by_bob(rig: &Rig, g: &Gated) -> R {
    let route = format!("/act/{}", g.route);
    let headers = github(KEY, DELIVERY);
    send(&rig.st, "POST", &route, Some(&token("bob")), "application/json", DELIVERY.to_vec(), &headers).await
}

/// The commits on the verb's object, `None` when there were none.
async fn commits(rig: &Rig, g: &Gated) -> Option<String> {
    let object = g.route.split(':').next().unwrap();
    let r = send(&rig.st, "GET", &format!("/act/{object}"), Some(&token("alice")), "application/json", Vec::new(), &[])
        .await;
    r.json["n"].as_str().map(str::to_string)
}

fn kinds_and_callers(log: &Log) -> Vec<(SiteKind, Option<String>)> {
    log.all().into_iter().map(|s| (s.kind, s.caller.subject)).collect()
}

async fn assert_released(rig: &Rig, g: &Gated) {
    assert_eq!(rig.held("alice"), 0, "the claim is released");
    assert_eq!(commits(rig, g).await, None, "nothing is written");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_delivery_writes_nothing_and_releases_the_claim() {
    for status in [200, 404] {
        let log = Log::default();
        let hook = answering(&log, false, Ok(false));
        let Some((rig, g)) = webhook(hook, &delivered(status), "").await else { return };
        let r = by_bob(&rig, &g).await;
        assert_eq!((r.status, r.code()), (StatusCode::UNPROCESSABLE_ENTITY, "result-refused"), "{status}: {}", r.text);
        assert_eq!(r.json["detail"], REFUSED, "{status}");
        assert_eq!(r.header("content-language"), None, "{status}");
        assert_eq!(kinds_and_callers(&log), [(SiteKind::Response, Some("bob".to_string()))], "{status}");
        assert_released(&rig, &g).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_whose_check_fails_is_500_and_releases_the_claim() {
    let log = Log::default();
    let hook = answering(&log, false, Err("model down"));
    let Some((rig, g)) = webhook(hook, &delivered(200), "").await else { return };
    let r = by_bob(&rig, &g).await;
    assert_eq!((r.status, r.code()), (StatusCode::INTERNAL_SERVER_ERROR, "internal"), "{}", r.text);
    assert_eq!(r.header("content-language"), None);
    assert_eq!(log.count(), 1);
    assert_released(&rig, &g).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_whose_check_hangs_is_504_and_releases_the_claim() {
    let log = Log::default();
    let hook = answering(&log, true, Ok(true));
    let Some((rig, g)) = webhook(hook, &delivered(200), "&wall_ms=8000").await else { return };
    let r = by_bob(&rig, &g).await;
    assert_eq!((r.status, r.code()), (StatusCode::GATEWAY_TIMEOUT, "timeout"), "{}", r.text);
    assert_eq!(r.header("content-language"), None);
    assert_eq!(log.count(), 1, "the check ran");
    assert_released(&rig, &g).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_runs_again_once_accepted_and_is_then_a_replay_the_check_does_not_see() {
    let (log, allow) = (Log::default(), Arc::new(AtomicBool::new(false)));
    let rule = allow.clone();
    let seen = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        seen.record(r);
        rule.load(Ordering::SeqCst)
    })
    .skip(JUDGES_RESPONSES);
    let Some((rig, g)) = webhook(hook, &delivered(200), "").await else { return };
    assert_eq!(by_bob(&rig, &g).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    allow.store(true, Ordering::SeqCst);
    let second = by_bob(&rig, &g).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text);
    assert_eq!(second.header("restact-webhook-replay"), None, "the verb ran again");
    assert_eq!(commits(&rig, &g).await.as_deref(), Some("1"));
    let third = by_bob(&rig, &g).await;
    assert_eq!((third.status, third.header("restact-webhook-replay")), (StatusCode::OK, Some("1")), "{}", third.text);
    assert_eq!(commits(&rig, &g).await.as_deref(), Some("1"), "the repeat did not run");
    assert_eq!(log.count(), 2, "the duplicate is not judged");
    assert_eq!(rig.held("alice"), 1);
}

/// The check sees the sender's credential; the verb still runs as anonymous.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_delivery_is_free_to_be_sent_again() {
    let (log, allow) = (Log::default(), Arc::new(AtomicBool::new(false)));
    let rule = allow.clone();
    let seen = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| {
        seen.record(r);
        rule.load(Ordering::SeqCst)
    })
    .skip(JUDGES_RESPONSES);
    let Some((rig, g)) = webhook(hook, WHO, "").await else { return };
    let headers = github(KEY, DELIVERY);
    let route = format!("/act/{}", g.route);
    let tok = token("bob");
    let first = send(&rig.st, "POST", &route, Some(&tok), "application/json", DELIVERY.to_vec(), &headers).await;
    assert_eq!(first.code(), "result-refused", "{}", first.text);
    assert_eq!(rig.held("alice"), 0, "the claim is free");
    allow.store(true, Ordering::SeqCst);
    // Without a credential this time: the identity of a delivery is its signature.
    let again = deliver(&rig.st, &g.route, DELIVERY, &headers).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.text);
    let verb: Value = serde_json::from_str(&again.text).expect("the verb's answer");
    assert_eq!(verb["anon"], true, "{verb}");
    assert_eq!(kinds_and_callers(&log), [(SiteKind::Response, Some("bob".to_string())), (SiteKind::Response, None)]);
    assert_ne!(verb["sub"], "bob");
}

/// Below a delivery the check sees the sender on the child's answer too, while the child runs as anonymous.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_composed_below_a_delivery_is_judged_for_the_sender_and_runs_as_anonymous() {
    let log = Log::default();
    let hook = answering(&log, false, Ok(true));
    let parent = r#"function handle(i){ return {status: 200, body: compose("kid:who")}; }"#;
    let Some((rig, g)) = webhook(hook, parent, "&calls=kid:who").await else { return };
    let child =
        r#"function invoke(i){ return JSON.stringify({anon: caller.isAnonymous(), sub: caller.subject() || null}); }"#;
    plain(&rig.st, "alice", "kid:who", "function", child, "").await;
    let r = by_bob(&rig, &g).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let said: Value = serde_json::from_str(&r.text).expect("the child's answer");
    assert_eq!(said, json!({"anon": true, "sub": null}));
    let bob = Some("bob".to_string());
    assert_eq!(kinds_and_callers(&log), [(SiteKind::Function, bob.clone()), (SiteKind::Response, bob)]);
    assert_eq!(log.all()[0].route, "kid:who");
}

// ---- an Idempotency-Key ------------------------------------------------------------------------------

#[tokio::test]
async fn a_key_runs_again_after_a_refusal_then_replays_without_judging() {
    if js_runner().is_none() {
        return;
    }
    let (log, ran, allow) = (Log::default(), Witness::default(), Arc::new(AtomicBool::new(false)));
    let rule = allow.clone();
    let site = host(ran.on(under_responses("club", &log, move |_| rule.load(Ordering::SeqCst))));
    let src = r#"function handle(i){ compose("zz:ran"); return {body: "\"done\""}; }"#;
    http(&site, "club:http", "action", "&calls=zz:ran", src).await;
    let key = [("idempotency-key", "k-1")];
    let send = || req(&site, "POST", "/act/club:http", &key, Some(json!({})));
    refused_answer(&send().await, "done");
    allow.store(true, Ordering::SeqCst);
    let second = send().await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text);
    let third = send().await;
    assert_eq!((third.status, &third.text), (StatusCode::OK, &second.text));
    assert_eq!(ran.ran(), 2, "the repeat did not run");
    assert_eq!(log.count(), 2, "the replay is not judged");
}

// ---- the `responses` kind in `skip` ------------------------------------------------------------------

#[tokio::test]
async fn a_check_that_skips_responses_is_not_called_and_the_answer_is_sent_as_set() {
    if js_runner().is_none() {
        return;
    }
    let src = handle(404, &[LANG], &lit(r#""kumquat""#));
    let log = Log::default();
    let checked = host(under("club", &log, refuse));
    let plain = host(HostBuilder::new());
    for site in [&checked, &plain] {
        http(site, "club:http", "action", "", &src).await;
    }
    let want = wire(&plain, "action", "club:http").await;
    assert_eq!(wire(&checked, "action", "club:http").await, want);
    assert_eq!(log.count(), 0);
}

/// An error the host raises for an HTTP verb stays an error, so `skip` of responses leaves it judged.
async fn checked_although_responses_are_skipped(src: &str) {
    let plain = host(HostBuilder::new());
    let log = Log::default();
    let ok = host(under("club", &log, accept));
    let no_log = Log::default();
    let no = host(under("club", &no_log, refuse));
    for site in [&plain, &ok, &no] {
        http(site, "club:page", "action", "", src).await;
    }
    let want = post(&plain, "club:page").await;
    assert!(want.status.as_u16() >= 400, "control: {}", want.text);

    let r = post(&ok, "club:page").await;
    assert_eq!(
        (r.status, &r.json["restact_code"], &r.json["detail"]),
        (want.status, &want.json["restact_code"], &want.json["detail"]),
        "{}",
        r.text
    );
    let s = log.only();
    assert_eq!(s.kind, SiteKind::Error);
    assert_eq!(s.code.as_deref(), want.json["restact_code"].as_str());
    assert_eq!(s.message.as_deref(), want.json["detail"].as_str());

    assert_refused(&post(&no, "club:page").await);
    assert_eq!(no_log.count(), 1);
}

#[tokio::test]
async fn a_raised_error_is_checked_although_responses_are_skipped() {
    if js_runner().is_none() {
        return;
    }
    let src = format!("function handle(i){{ {} }}", js_raise("conflict", MARKER));
    checked_although_responses_are_skipped(&src).await;
}

#[tokio::test]
async fn a_refused_setter_is_checked_although_responses_are_skipped() {
    if js_runner().is_none() {
        return;
    }
    let src = "function handle(i){ try { response.setHeader('x-kumquat', '1') } catch (e) {} return {}; }";
    checked_although_responses_are_skipped(src).await;
}

#[tokio::test]
async fn a_response_refused_as_a_whole_is_checked_although_responses_are_skipped() {
    if js_runner().is_none() {
        return;
    }
    // Refused by the look at the whole response, after the verb returned, and by no setter.
    let src = "function handle(i){ response.setHeader('location', '/kite'); return {}; }";
    checked_although_responses_are_skipped(src).await;
}

// ---- what stays skipped ------------------------------------------------------------------------------

#[test]
fn a_plain_action_is_still_a_skipped_kind() {
    let skips = [Skip::Objects, Skip::Listings, Skip::Responses, Skip::Events];
    let b = HostBuilder::new().register_site_check(
        Scope::under("club"),
        REV,
        Hook::new(|_: &SiteResult<'_>| true).skip(skips),
    );
    let served = Served { events: true, process_isolation: false };
    let Err(e) = SiteRegistry::build(&b.site_checks, served) else { panic!("a check must name actions in skip") };
    assert!(e.contains("actions"), "{e}");
}
