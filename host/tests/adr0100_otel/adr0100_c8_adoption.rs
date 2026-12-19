//! ADR-0100 C.8 pins 2, 3, 4, 5, 6 and 8 — D8 (ii)–(vi) and D7's
//! `tracestate` rule, process-level against the in-repo OTLP stub.
//!
//! Mechanism under test (ADR-0100 D8, "Graft at export"):
//! - an inbound `traceparent` from a NON-ANONYMOUS principal becomes the
//!   exported root's PARENT — the root and every span of that request are
//!   exported under the inbound trace id, the root's parent is the inbound
//!   span id, the parent is flagged remote, and
//!   `restact.trace.parent_source="remote"`;
//! - from an anonymous caller it is a LINK only: the root keeps its own local
//!   trace, has no parent, carries a link to the inbound context, and
//!   `parent_source="local"`; a request whose credential FAILS verification is
//!   refused `401` first (on the custom-route site as on `/act`) and neither
//!   parents nor links;
//! - a malformed header is ignored entirely (neither), never an error;
//! - nothing inbound is echoed in any response, and `tracestate`/`baggage`
//!   are never read (so never exported).
//!
//! Sites re-derived at restact `3c4185c` (the plan's numbers were 6b1c3316):
//! the custom-route resolution `lib.rs:1810` (inside `custom_route_handler`,
//! `:1775`), `list_objects_handler_inner` `:2531`, the data plane in
//! `handle_act_inner` `:3036`, the verb/management arm `:3247`.
//!
//! RED before C.8: nothing is adopted or linked today, so each test fails on
//! its adoption/link presence half (the absence halves of 5, 6 and 8 are
//! paired with that presence half in the same test, so none passes
//! vacuously).
//!
//! Mutations → RED (plan §1 C.8): graft an anonymous caller → pin 2; treat
//! a custom route's refused credential as authenticated → pin 4; echo
//! the context → pin 5; read `tracestate` → pin 8.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::c8_support;
use crate::otlp_stub;

use c7a_host::require_js_runner;
use c8_support::{
    as_refs, attr_str, base_env, bearer, collect, deploy_js, dump, flags, forged_bearer, hdrs, links, log_trace_ids,
    parent_span_id, send, span_id, spans_in, spans_linking_to, start_host, Resp, Tp, FLAG_HAS_IS_REMOTE,
    FLAG_IS_REMOTE,
};
use otlp_stub::{log_records, needle_hits, span_name, spans, trace_id, OtlpStub, Recorded};

const PARENT_SOURCE: &str = "restact.trace.parent_source";

/// One pin-5 request arm: `(label, method, path, bearer, body)`.
type Case<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, Option<&'a str>);

/// The exported `http.server` root for a request that was GRAFTED onto `tp`:
/// asserts every graft property and returns the root. `label` names the arm.
fn assert_grafted(reqs: &[Recorded], tp: &Tp, label: &str, failures: &mut Vec<String>) {
    let in_trace = spans_in(reqs, &tp.trace);
    let roots: Vec<&serde_json::Value> = in_trace.iter().filter(|s| span_name(s) == "http.server").collect();
    if roots.len() != 1 {
        failures.push(format!(
            "[{label}] a bearer request carrying traceparent {} must export exactly ONE \
             `http.server` under the inbound trace id {} (R2 graft); found {}. Spans linking to it \
             instead:\n{}\nAll spans in that trace:\n{}",
            tp.header(),
            tp.trace,
            roots.len(),
            dump(&spans_linking_to(reqs, &tp.trace)),
            dump(&in_trace)
        ));
        return;
    }
    let root = roots[0];
    if parent_span_id(root) != tp.span {
        failures.push(format!(
            "[{label}] the grafted root's parentSpanId must be the inbound span id {}; got {:?}",
            tp.span,
            parent_span_id(root)
        ));
    }
    if flags(root) & (FLAG_HAS_IS_REMOTE | FLAG_IS_REMOTE) != (FLAG_HAS_IS_REMOTE | FLAG_IS_REMOTE) {
        failures.push(format!(
            "[{label}] the grafted root's parent must be flagged REMOTE (OTLP span flags \
             0x100|0x200); flags={:#x}",
            flags(root)
        ));
    }
    if attr_str(root, PARENT_SOURCE).as_deref() != Some("remote") {
        failures.push(format!(
            "[{label}] the grafted root must carry {PARENT_SOURCE}=\"remote\"; got {:?}",
            attr_str(root, PARENT_SOURCE)
        ));
    }
    if links(root).iter().any(|l| l.trace == tp.trace) {
        failures.push(format!(
            "[{label}] a grafted root carries the inbound context as its PARENT, not also as a \
             link: links={:?}",
            links(root)
        ));
    }
    // Tree consistency: every non-root span of the trace resolves to a span
    // exported in the SAME trace (the graft rewrote children too).
    let ids: std::collections::HashSet<String> = in_trace.iter().map(span_id).collect();
    for s in &in_trace {
        if std::ptr::eq(s, root) {
            continue;
        }
        let p = parent_span_id(s);
        if !ids.contains(&p) {
            failures.push(format!(
                "[{label}] span {:?} in the grafted trace has parent {p:?}, which no exported span \
                 of that trace carries (a split trace)",
                span_name(s)
            ));
        }
    }
    if in_trace.len() < 2 {
        failures.push(format!(
            "[{label}] the grafted request's children (at least `restact.auth`) must be exported \
             in the inbound trace too; only {} span(s) there:\n{}",
            in_trace.len(),
            dump(&in_trace)
        ));
    }
}

/// The exported `http.server` root for a request whose inbound context must
/// be a LINK only.
fn assert_linked(reqs: &[Recorded], tp: &Tp, label: &str, failures: &mut Vec<String>) {
    let parented = spans_in(reqs, &tp.trace);
    if !parented.is_empty() {
        failures.push(format!(
            "[{label}] no span may be exported under the inbound trace id {} (it must never become \
             a parent here); found:\n{}",
            tp.trace,
            dump(&parented)
        ));
    }
    let linking: Vec<serde_json::Value> =
        spans_linking_to(reqs, &tp.trace).into_iter().filter(|s| span_name(s) == "http.server").collect();
    if linking.len() != 1 {
        failures.push(format!(
            "[{label}] the request's `http.server` root must carry exactly one LINK to the inbound \
             context {}; found {} root(s) linking to it:\n{}",
            tp.header(),
            linking.len(),
            dump(&linking)
        ));
        return;
    }
    let root = &linking[0];
    let l = links(root).into_iter().find(|l| l.trace == tp.trace).unwrap();
    if l.span != tp.span {
        failures.push(format!("[{label}] the link's spanId must be the inbound span id {}; got {}", tp.span, l.span));
    }
    if l.flags & FLAG_IS_REMOTE == 0 {
        failures.push(format!("[{label}] the link targets a REMOTE context (flags bit 0x200); flags={:#x}", l.flags));
    }
    if !parent_span_id(root).is_empty() || flags(root) & FLAG_IS_REMOTE != 0 {
        failures.push(format!(
            "[{label}] a linked root has NO parent (local root); parent={:?} flags={:#x}",
            parent_span_id(root),
            flags(root)
        ));
    }
    if attr_str(root, PARENT_SOURCE).as_deref() != Some("local") {
        failures.push(format!(
            "[{label}] a linked root carries {PARENT_SOURCE}=\"local\"; got {:?}",
            attr_str(root, PARENT_SOURCE)
        ));
    }
}

fn url(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

fn req(base: &str, method: &str, path: &str, bearer: Option<&str>, tp: Option<&Tp>, body: Option<&str>) -> Resp {
    let mut h = hdrs(bearer, tp);
    if body.is_some() {
        h.push(("Content-Type".into(), "application/json".into()));
    }
    send(method, &url(base, path), &as_refs(&h), body)
}

/// Pin 2 — D8 (ii): an ANONYMOUS request's inbound context is a link, never
/// a parent — on the data plane (`:3036`), the collection listing
/// (`:2531`) and the verb arm (`:3247`).
fn c8_pin2_anonymous_inbound_context_is_a_link_never_a_parent() {
    let runner = require_js_runner();
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    if let Some(r) = &runner {
        env.push(("RESTACT_JS_RUNNER_WASM".into(), r.to_string_lossy().into_owned()));
    }
    let mut host = start_host(&env);
    let tok = bearer();
    let data = Tp::new(2, 1);
    let list = Tp::new(2, 2);
    let verb = Tp::new(2, 3);
    let r = req(&host.base, "GET", "/act/c8pintwo/absent", None, Some(&data), None);
    assert!(r.status < 500, "data-plane GET: {} {}", r.status, r.body);
    let r = req(&host.base, "GET", "/act", None, Some(&list), None);
    assert!(r.status < 500, "GET /act: {} {}", r.status, r.body);
    let with_verb = runner.is_some();
    if with_verb {
        deploy_js(&host.base, &tok, "c8pintwo/{id}:peek", "function", r#"function invoke(i){ return "peek"; }"#);
        let r = req(&host.base, "GET", "/act/c8pintwo/a:peek", None, Some(&verb), None);
        assert!(r.status < 500, "anonymous verb GET: {} {}", r.status, r.body);
    }
    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();
    assert_linked(&reqs, &data, "data plane", &mut failures);
    assert_linked(&reqs, &list, "GET /act", &mut failures);
    if with_verb {
        assert_linked(&reqs, &verb, "verb arm", &mut failures);
    }
    assert!(failures.is_empty(), "pin 2 failures:\n{}", failures.join("\n"));
}

/// Pin 3 — D8 (iii): a BEARER request's inbound context becomes the parent
/// (grafted at export), on all three `/act` deciding sites; the same bearer
/// without a `traceparent` (and an anonymous one with) stays `local`
/// (the "(else `local`)" half). The request's exported LOG record
/// (`restact.access`) is regrafted too (C.8a Q3).
fn c8_pin3_bearer_inbound_context_becomes_the_remote_parent() {
    let runner = require_js_runner();
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    if let Some(r) = &runner {
        env.push(("RESTACT_JS_RUNNER_WASM".into(), r.to_string_lossy().into_owned()));
    }
    let mut host = start_host(&env);
    let tok = bearer();
    let data = Tp::new(3, 1);
    let list = Tp::new(3, 2);
    let verb = Tp::new(3, 3);
    let anon = Tp::new(3, 4);
    let r = req(&host.base, "PUT", "/act/c8pinthree/obj", Some(&tok), Some(&data), Some(r#"{"k":"v"}"#));
    assert!((200..300).contains(&r.status), "bearer PUT: {} {}", r.status, r.body);
    let r = req(&host.base, "GET", "/act", Some(&tok), Some(&list), None);
    assert!(r.status < 500, "bearer GET /act: {} {}", r.status, r.body);
    let with_verb = runner.is_some();
    if with_verb {
        deploy_js(&host.base, &tok, "c8pinthree/{id}:act", "action", r#"function invoke(i){ return "acted"; }"#);
        let r = req(&host.base, "POST", "/act/c8pinthree/a:act", Some(&tok), Some(&verb), None);
        assert_eq!(r.status, 200, "bearer verb POST: {}", r.body);
    }
    // "(else local)": a bearer request with NO traceparent, and an anonymous
    // one WITH one.
    let r = req(&host.base, "GET", "/act/c8pinthree/noctx", Some(&tok), None, None);
    assert!(r.status < 500, "bearer GET without traceparent: {} {}", r.status, r.body);
    let r = req(&host.base, "GET", "/act/c8pinthree/anon", None, Some(&anon), None);
    assert!(r.status < 500, "anonymous GET: {} {}", r.status, r.body);

    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();
    assert_grafted(&reqs, &data, "data plane PUT", &mut failures);
    assert_grafted(&reqs, &list, "GET /act", &mut failures);
    if with_verb {
        assert_grafted(&reqs, &verb, "verb POST", &mut failures);
    }
    // The access-log record of the grafted PUT is exported under the
    // inbound trace id too (the log processor regrafts, C.8a Q3).
    if !log_trace_ids(&reqs, "restact.access").contains(&data.trace) {
        failures.push(format!(
            "[log] the grafted PUT's exported `restact.access` record must carry traceId {} (the \
             log processor regrafts buffered records); access record trace ids: {:?}",
            data.trace,
            log_trace_ids(&reqs, "restact.access")
        ));
    }
    // (else local): every `http.server` root that is not grafted carries
    // parent_source="local" — at least the no-traceparent bearer GET and the
    // anonymous GET (plus the harness's own /healthz polls).
    let grafted: std::collections::HashSet<String> = [&data, &list, &verb].iter().map(|t| t.trace.clone()).collect();
    let local_roots: Vec<serde_json::Value> =
        spans(&reqs).into_iter().filter(|s| span_name(s) == "http.server" && !grafted.contains(&trace_id(s))).collect();
    let non_local: Vec<serde_json::Value> =
        local_roots.iter().filter(|s| attr_str(s, PARENT_SOURCE).as_deref() != Some("local")).cloned().collect();
    if local_roots.len() < 2 || !non_local.is_empty() {
        failures.push(format!(
            "[else local] every non-adopted `http.server` root carries {PARENT_SOURCE}=\"local\" \
             ({} such roots; {} without it):\n{}",
            local_roots.len(),
            non_local.len(),
            dump(&non_local)
        ));
    }
    assert!(failures.is_empty(), "pin 3 failures:\n{}", failures.join("\n"));
}

/// Pin 4 — D8 (iv): the custom-route site (`custom_route_handler`,
/// `lib.rs`) authenticates first. A VALID bearer grafts a parent; no bearer
/// yields a link; a FORGED bearer is refused `401` (as on `/act`) and neither
/// parents nor links. The route is the stock
/// binary's `GET /.well-known/demo-webfinger` (`RESTACT_DEMO_NATIVE=1`).
fn c8_pin4_custom_route_valid_bearer_parents_forged_bearer_refused() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_DEMO_NATIVE".into(), "1".into()));
    let mut host = start_host(&env);
    let valid = Tp::new(4, 1);
    let forged = Tp::new(4, 2);
    let anon = Tp::new(4, 3);
    let path = "/.well-known/demo-webfinger?resource=acct:c8@example.test";
    let tok = bearer();
    let bad = forged_bearer();
    for (b, tp, label, want) in [
        (Some(tok.as_str()), &valid, "valid", 200),
        (Some(bad.as_str()), &forged, "forged", 401),
        (None, &anon, "anonymous", 200),
    ] {
        let r = req(&host.base, "GET", path, b, Some(tp), None);
        assert_eq!(
            r.status, want,
            "custom route with a {label} bearer must answer {want}; got {} {}",
            r.status, r.body
        );
    }
    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();
    assert_grafted(&reqs, &valid, "custom route, valid bearer", &mut failures);
    if !spans_in(&reqs, &forged.trace).is_empty() || !spans_linking_to(&reqs, &forged.trace).is_empty() {
        failures.push(
            "custom route, forged bearer: the refused credential's traceparent must neither parent nor link"
                .to_string(),
        );
    }
    assert_linked(&reqs, &anon, "custom route, anonymous", &mut failures);
    assert!(failures.is_empty(), "pin 4 failures:\n{}", failures.join("\n"));
}

/// Every form of an inbound id a response could echo it in.
fn id_forms(tp: &Tp) -> Vec<String> {
    vec![tp.trace.clone(), tp.trace.to_ascii_uppercase(), tp.span.clone(), tp.span.to_ascii_uppercase(), tp.header()]
}

/// Pin 5 — D8 (v) / D7: no response on any arm carries adopted (or linked)
/// context — headers and body, every arm this host serves a traced request
/// on, success and error statuses alike. Presence control in the same test:
/// the bearer PUT's context WAS adopted (so there was something to echo),
/// and the scanner itself finds a planted 32-hex value in a response body
/// (so it is not blind).
fn c8_pin5_no_response_echoes_inbound_context() {
    let runner = require_js_runner();
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_DEMO_NATIVE".into(), "1".into()));
    if let Some(r) = &runner {
        env.push(("RESTACT_JS_RUNNER_WASM".into(), r.to_string_lossy().into_owned()));
    }
    let mut host = start_host(&env);
    let tok = bearer();
    let bad = forged_bearer();
    // Scanner control: a 32-hex value planted in an object IS found in the
    // GET response that returns it.
    let planted = "c8c8feedc8c8feedc8c8feedc8c8feed";
    let put =
        req(&host.base, "PUT", "/act/c8pinfive/planted", Some(&tok), None, Some(&format!(r#"{{"v":"{planted}"}}"#)));
    assert!((200..300).contains(&put.status), "seed PUT: {} {}", put.status, put.body);
    let got = req(&host.base, "GET", "/act/c8pinfive/planted", Some(&tok), None, None);
    assert!(
        got.text().contains(planted),
        "scanner control: the planted value must be visible in its own GET response; got:\n{}",
        got.text()
    );

    let adopted = Tp::new(5, 0);
    let mut responses: Vec<(String, Tp, Resp)> = Vec::new();
    let mut n = 0u32;
    let mut next = || {
        n += 1;
        Tp::new(5, n)
    };
    let r = req(&host.base, "PUT", "/act/c8pinfive/obj", Some(&tok), Some(&adopted), Some(r#"{"k":"v"}"#));
    responses.push(("bearer PUT".into(), adopted.clone(), r));
    let cases: Vec<Case<'_>> = vec![
        ("bearer GET", "GET", "/act/c8pinfive/obj", Some(tok.as_str()), None),
        ("anonymous GET", "GET", "/act/c8pinfive/obj", None, None),
        ("bearer GET 404", "GET", "/act/c8pinfive/absent", Some(tok.as_str()), None),
        ("forged bearer 401", "GET", "/act/c8pinfive/obj", Some(bad.as_str()), None),
        ("anonymous PUT 401", "PUT", "/act/c8pinfive/obj2", None, Some(r#"{"k":"v"}"#)),
        ("bearer GET /act", "GET", "/act", Some(tok.as_str()), None),
        ("anonymous GET /act", "GET", "/act", None, None),
        (
            "custom route, bearer",
            "GET",
            "/.well-known/demo-webfinger?resource=acct:c8@example.test",
            Some(tok.as_str()),
            None,
        ),
        ("custom route, anonymous", "GET", "/.well-known/demo-webfinger?resource=acct:c8@example.test", None, None),
        ("custom route 400", "GET", "/.well-known/demo-webfinger", Some(tok.as_str()), None),
    ];
    for (label, method, path, b, body) in cases {
        let tp = next();
        let r = req(&host.base, method, path, b, Some(&tp), body);
        responses.push((label.to_string(), tp, r));
    }
    if runner.is_some() {
        deploy_js(&host.base, &tok, "c8pinfive/{id}:act", "action", r#"function invoke(i){ return "acted:" + i; }"#);
        let tp = next();
        let r = req(&host.base, "POST", "/act/c8pinfive/a:act", Some(&tok), Some(&tp), Some("x"));
        responses.push(("bearer verb POST".into(), tp, r));
        let tp = next();
        let mut h = hdrs(Some(&tok), Some(&tp));
        h.push(("Prefer".into(), "respond-async".into()));
        let r = send("POST", &url(&host.base, "/act/c8pinfive/a:act"), &as_refs(&h), Some("y"));
        let status_url = r.header("location").map(str::to_string);
        responses.push(("bearer verb POST 202".into(), tp, r));
        if let Some(loc) = status_url {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let tp = next();
            let r = req(&host.base, "GET", &loc, Some(&tok), Some(&tp), None);
            responses.push(("operation poll".into(), tp, r));
        }
        let tp = next();
        let r = req(&host.base, "GET", "/act/c8pinfive/a:missing", Some(&tok), Some(&tp), None);
        responses.push(("bearer verb 404".into(), tp, r));
    }

    let mut failures = Vec::new();
    for (label, tp, r) in &responses {
        let text = r.text();
        for form in id_forms(tp) {
            if text.contains(&form) {
                failures
                    .push(format!("[{label}] response ({}) echoes the inbound context as {form:?}:\n{text}", r.status));
            }
        }
    }
    let reqs = collect(&stub, &mut host);
    // Presence control: the bearer PUT's context WAS adopted.
    assert_grafted(&reqs, &adopted, "presence control: bearer PUT", &mut failures);
    assert!(failures.is_empty(), "pin 5 failures:\n{}", failures.join("\n"));
}

/// Pin 6 — D8 (vi): a malformed `traceparent` is ignored ENTIRELY — no
/// parent, no link, a 2xx, and no stderr line at all — even for a bearer
/// caller (whose valid header WOULD graft). The strict parser admits only
/// version `00`, lowercase hex, non-zero ids, the exact 55-byte shape.
/// Presence control in the same host: a well-formed bearer header grafts.
fn c8_pin6_malformed_traceparent_is_neither_parent_nor_link_nor_error() {
    let stub = OtlpStub::start();
    let mut host = start_host(&base_env(&stub));
    let tok = bearer();
    let seed = req(&host.base, "PUT", "/act/c8pinsix/obj", Some(&tok), None, Some(r#"{"k":"v"}"#));
    assert!((200..300).contains(&seed.status), "seed PUT: {} {}", seed.status, seed.body);
    let good = Tp::new(6, 0);
    let t = Tp::new(6, 1);
    let malformed: Vec<(&str, String)> = vec![
        ("version ff", format!("ff-{}-{}-01", t.trace, t.span)),
        ("version 01 (only 00 is admitted)", format!("01-{}-{}-01", t.trace, t.span)),
        ("all-zero trace id", format!("00-{}-{}-01", "0".repeat(32), t.span)),
        ("all-zero span id", format!("00-{}-{}-01", t.trace, "0".repeat(16))),
        ("uppercase hex", format!("00-{}-{}-01", t.trace.to_ascii_uppercase(), t.span.to_ascii_uppercase())),
        ("short trace id", format!("00-{}-{}-01", &t.trace[..30], t.span)),
        ("non-hex", format!("00-{}g-{}-01", &t.trace[..31], t.span)),
        ("trailing field on 00", format!("00-{}-{}-01-00", t.trace, t.span)),
        ("3-char flags", format!("00-{}-{}-001", t.trace, t.span)),
        ("empty", String::new()),
        ("garbage", "not-a-traceparent".to_string()),
    ];
    let before = host.stderr_text().len();
    for (label, value) in &malformed {
        let r = send(
            "GET",
            &url(&host.base, "/act/c8pinsix/obj"),
            &[("Authorization", &format!("Bearer {tok}")), ("traceparent", value)],
            None,
        );
        assert_eq!(
            r.status, 200,
            "[{label}] a malformed traceparent must never fail the request; got {} {}",
            r.status, r.body
        );
    }
    let r = req(&host.base, "GET", "/act/c8pinsix/obj", Some(&tok), Some(&good), None);
    assert_eq!(r.status, 200, "well-formed control GET: {}", r.body);

    // The exit after SIGTERM joins the stderr reader at EOF, so the text read after it holds every line the
    // malformed requests could have written. The shutdown notice is written only after SIGTERM and so follows them
    // all: it ends the window. The control GET's own line names its inbound id; it is not one of theirs.
    let reqs = collect(&stub, &mut host);
    let added = host.stderr_text()[before..]
        .lines()
        .take_while(|l| !l.starts_with("shutdown signal received"))
        .filter(|l| !l.contains(&good.trace))
        .collect::<Vec<_>>()
        .join("\n");
    let mut failures = Vec::new();
    if !added.trim().is_empty() {
        failures.push(format!("malformed headers must produce NO stderr line; got:\n{added}"));
    }
    assert_grafted(&reqs, &good, "presence control: well-formed bearer GET", &mut failures);
    // Every OTHER `http.server` root (the seed PUT, the malformed GETs, the
    // harness's /healthz) is a plain local root: no parent, no link.
    let others: Vec<serde_json::Value> =
        spans(&reqs).into_iter().filter(|s| span_name(s) == "http.server" && trace_id(s) != good.trace).collect();
    if others.len() < malformed.len() {
        failures.push(format!(
            "non-vacuity: the {} malformed-header requests' roots must be exported; only {} \
             non-control roots were",
            malformed.len(),
            others.len()
        ));
    }
    for s in &others {
        if !parent_span_id(s).is_empty() || !links(s).is_empty() {
            failures
                .push(format!("a malformed header produced a parent or a link:\n{}", dump(std::slice::from_ref(s))));
        }
    }
    let t_hits: Vec<serde_json::Value> = spans(&reqs)
        .into_iter()
        .filter(|s| trace_id(s).contains(&t.trace[..16]) || links(s).iter().any(|l| l.trace.contains(&t.trace[..16])))
        .collect();
    if !t_hits.is_empty() {
        failures.push(format!("the malformed headers' ids reached an exported span:\n{}", dump(&t_hits)));
    }
    assert!(failures.is_empty(), "pin 6 failures:\n{}", failures.join("\n"));
}

/// Pin 8 — D7: inbound `tracestate` and `baggage` are never read, so a
/// sentinel carried in either reaches no signal (traces, logs, metrics — the
/// raw export bodies are searched in every encoding `needle_hits` knows)
/// and no stderr line. Presence control: the SAME request's `traceparent`
/// WAS adopted (so the headers beside it were not simply never reached).
fn c8_pin8_inbound_tracestate_and_baggage_reach_no_signal() {
    const STATE_SENTINEL: &str = "c8tstatezq7";
    const BAGGAGE_SENTINEL: &str = "c8bagzq7x";
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    env.push(("RESTACT_LOG".into(), "debug".into()));
    let mut host = start_host(&env);
    let tok = bearer();
    let tp = Tp::new(8, 1);
    let r = send(
        "PUT",
        &url(&host.base, "/act/c8pineight/obj"),
        &[
            ("Authorization", &format!("Bearer {tok}")),
            ("traceparent", &tp.header()),
            ("tracestate", &format!("c8vendor={STATE_SENTINEL},other=x")),
            ("baggage", &format!("c8key={BAGGAGE_SENTINEL}")),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&r.status), "PUT: {} {}", r.status, r.body);
    let stderr_before_exit = host.stderr_text();
    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();
    assert_grafted(&reqs, &tp, "presence control: traceparent adopted", &mut failures);
    for s in [STATE_SENTINEL, BAGGAGE_SENTINEL] {
        failures.extend(needle_hits(&reqs, s));
        if stderr_before_exit.contains(s) || host.stderr_text().contains(s) {
            failures.push(format!("the inbound sentinel {s:?} reached stderr"));
        }
    }
    let recs = log_records(&reqs);
    if recs.is_empty() {
        failures.push("non-vacuity: at least one log record (the access record) must be exported".into());
    }
    assert!(failures.is_empty(), "pin 8 failures:\n{}", failures.join("\n"));
}

#[test]
fn adr0100_c8_adoption_batch_01() {
    batch!(
        c8_pin2_anonymous_inbound_context_is_a_link_never_a_parent,
        c8_pin3_bearer_inbound_context_becomes_the_remote_parent,
        c8_pin4_custom_route_valid_bearer_parents_forged_bearer_refused,
        c8_pin5_no_response_echoes_inbound_context,
    );
}

#[test]
fn adr0100_c8_adoption_batch_02() {
    batch!(
        c8_pin6_malformed_traceparent_is_neither_parent_nor_link_nor_error,
        c8_pin8_inbound_tracestate_and_baggage_reach_no_signal,
    );
}
