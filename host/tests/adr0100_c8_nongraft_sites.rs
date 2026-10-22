//! ADR-0100 C.8 — authenticate sites OUTSIDE D8's four (orchestrator ruling
//! 3, 2026-09-28): management, sub-token and the other non-D8 `lib.rs`
//! callers NEVER graft and NEVER link — an inbound `traceparent` there is
//! ignored, for a bearer and for an anonymous caller alike.
//!
//! Pinned on one management route and one sub-token route (re-derived at
//! `3c4185c`):
//! - management: `POST /v1/modules` (`management.rs:323`, `upload_module`,
//!   authenticates under its own `restact.auth` span);
//! - sub-token: `POST /v1/tokens/sub` (`lib.rs:1624` →
//!   `sub_tokens.rs:216` `mint_sub_token`).
//!
//! For each: no exported span lives in the inbound trace, no exported span
//! LINKS to it, the route's `http.server` root (found by its `http.route`
//! attribute) has no parent and is not `parent_source="remote"`, and it WAS
//! exported (the absence is not an export gap).
//!
//! Controls on the SAME host (ruled: "each with a control that a D8 site on
//! the same host does graft"): a bearer data-plane PUT carrying an inbound
//! context is GRAFTED, and an anonymous data-plane GET carrying one is
//! LINKED. Both are RED before C.8; the non-D8 absences hold today and are
//! mutation-checked (state-C8.md).
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c8_support.rs"]
mod c8_support;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use c8_support::{
    attr_str, base_env, bearer, collect, dump, links, parent_span_id, send, spans_in, spans_linking_to,
    start_js_host, Tp,
};
use otlp_stub::{span_name, spans, OtlpStub, Recorded};

fn roots_for_route(reqs: &[Recorded], route: &str) -> Vec<serde_json::Value> {
    spans(reqs)
        .into_iter()
        .filter(|s| span_name(s) == "http.server" && attr_str(s, "http.route").as_deref() == Some(route))
        .collect()
}

/// The inbound context `tp` was IGNORED by the request(s) to `route`.
fn assert_ignored(reqs: &[Recorded], tp: &Tp, route: &str, label: &str, failures: &mut Vec<String>) {
    let in_t = spans_in(reqs, &tp.trace);
    if !in_t.is_empty() {
        failures.push(format!(
            "[{label}] {route} is not a D8 site: NO span may be exported under the inbound trace {}; \
             found:\n{}",
            tp.trace,
            dump(&in_t)
        ));
    }
    let linking = spans_linking_to(reqs, &tp.trace);
    if !linking.is_empty() {
        failures.push(format!(
            "[{label}] {route} is not a D8 site: NO span may LINK to the inbound context {}; found:\n{}",
            tp.header(),
            dump(&linking)
        ));
    }
    let roots = roots_for_route(reqs, route);
    if roots.is_empty() {
        failures.push(format!(
            "[{label}] presence: an `http.server` root with http.route={route:?} must be exported (else \
             the absences above prove nothing)"
        ));
    }
    for r in &roots {
        if !parent_span_id(r).is_empty() {
            failures.push(format!("[{label}] {route}'s root must have NO parent; got {}", parent_span_id(r)));
        }
        if attr_str(r, "restact.trace.parent_source").as_deref() == Some("remote") {
            failures.push(format!("[{label}] {route}'s root must not claim parent_source=\"remote\""));
        }
        if links(r).iter().any(|l| l.trace == tp.trace || l.span == tp.span) {
            failures.push(format!("[{label}] {route}'s root links to the inbound context"));
        }
    }
}

#[test]
fn c8_non_d8_auth_sites_management_and_sub_token_ignore_inbound_traceparent() {
    let stub = OtlpStub::start();
    let Some(mut host) = start_js_host(base_env(&stub)) else { return };
    let tok = bearer();
    let auth = format!("Bearer {tok}");

    // Controls (D8 data plane, same host).
    let d8_bearer = Tp::new(14, 1);
    let d8_anon = Tp::new(14, 2);
    let r = send(
        "PUT",
        &format!("{}/v1/c8nd8/obj", host.base),
        &[("Authorization", &auth), ("traceparent", &d8_bearer.header()), ("Content-Type", "application/json")],
        Some(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&r.status), "control PUT: {} {}", r.status, r.body);
    let r = send("GET", &format!("{}/v1/c8nd8/obj", host.base), &[("traceparent", &d8_anon.header())], None);
    assert_eq!(r.status, 200, "control anonymous GET: {}", r.body);

    // Management: POST /v1/modules, bearer and anonymous.
    let mgmt_bearer = Tp::new(14, 3);
    let mgmt_anon = Tp::new(14, 4);
    let deploy = |tp: &Tp, bearer: Option<&str>| {
        let mut h = vec![("traceparent", tp.header()), ("Content-Type", "text/javascript".to_string())];
        if let Some(b) = bearer {
            h.push(("Authorization", b.to_string()));
        }
        let refs: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        send(
            "POST",
            &format!("{}/v1/modules?verb=c8nd8%2F%7Bid%7D%3Ahi&kind=action&lang=text%2Fjavascript", host.base),
            &refs,
            Some(r#"function invoke(i){ return "hi"; }"#),
        )
    };
    let r = deploy(&mgmt_bearer, Some(&auth));
    assert!((200..300).contains(&r.status), "harness: bearer deploy must succeed: {} {}", r.status, r.body);
    let r = deploy(&mgmt_anon, None);
    assert!(r.status >= 200, "harness: anonymous deploy must get an answer: {}", r.status);

    // Sub-token: POST /v1/tokens/sub, bearer and anonymous.
    let sub_bearer = Tp::new(14, 5);
    let sub_anon = Tp::new(14, 6);
    let r = send(
        "POST",
        &format!("{}/v1/tokens/sub", host.base),
        &[("Authorization", &auth), ("traceparent", &sub_bearer.header()), ("Content-Type", "application/json")],
        Some(r#"{"prefix":"c8nd8/obj"}"#),
    );
    assert_eq!(r.status, 200, "harness: bearer sub-token mint must succeed: {}", r.body);
    let r = send(
        "POST",
        &format!("{}/v1/tokens/sub", host.base),
        &[("traceparent", &sub_anon.header()), ("Content-Type", "application/json")],
        Some(r#"{"prefix":"c8nd8/obj"}"#),
    );
    assert!(r.status >= 200, "harness: anonymous mint must get an answer: {}", r.status);

    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();

    // D8 controls.
    let grafted: Vec<_> =
        spans_in(&reqs, &d8_bearer.trace).into_iter().filter(|s| span_name(s) == "http.server").collect();
    if grafted.len() != 1 || parent_span_id(&grafted[0]) != d8_bearer.span {
        failures.push(format!(
            "control: a bearer data-plane PUT on the same host carrying {} must be GRAFTED (root under the \
             inbound trace, parent {}); found:\n{}",
            d8_bearer.header(),
            d8_bearer.span,
            dump(&grafted)
        ));
    }
    let linked: Vec<_> = spans_linking_to(&reqs, &d8_anon.trace)
        .into_iter()
        .filter(|s| span_name(s) == "http.server")
        .collect();
    if linked.len() != 1 {
        failures.push(format!(
            "control: an anonymous data-plane GET on the same host carrying {} must be LINKED (one root \
             linking to it); found {}",
            d8_anon.header(),
            linked.len()
        ));
    }

    assert_ignored(&reqs, &mgmt_bearer, "/v1/modules", "management, bearer", &mut failures);
    assert_ignored(&reqs, &mgmt_anon, "/v1/modules", "management, anonymous", &mut failures);
    assert_ignored(&reqs, &sub_bearer, "/v1/tokens/sub", "sub-token, bearer", &mut failures);
    assert_ignored(&reqs, &sub_anon, "/v1/tokens/sub", "sub-token, anonymous", &mut failures);
    assert!(failures.is_empty(), "non-D8 site failures:\n{}", failures.join("\n"));
}
