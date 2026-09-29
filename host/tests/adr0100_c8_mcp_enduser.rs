//! ADR-0100 C.8 — the C.7b carry (review-C7b m-2 / R2-5, ruled "carried to
//! C.8, which owns the authenticate call sites"): an AUTHENTICATED MCP
//! `tools/call` exports its telemetry with `enduser.id` = the raw subject
//! (ruling 3), like every `/v1` request already does.
//!
//! Today the MCP facet authenticates directly on `restact.mcp.call_tool`
//! (`mcp_facet.rs:408`), which declares no `enduser.id` field, and no
//! `restact.auth` span is minted under it — so `record_auth_success`'s
//! `enduser.id` record is a documented no-op there and nothing in the call's
//! trace carries the subject. The pin is shape-agnostic about the fix the
//! C.7b comment offers (declare the field on the MCP span, or hoist auth
//! through a dedicated `restact.auth` span): it requires SOME exported span
//! of the MCP call's trace to carry `enduser.id` = subject, and every
//! exported LOG record in that trace to carry it too.
//!
//! Positive control in the same host: a `/v1` bearer request's trace carries
//! `enduser.id` = subject (the reader sees the attribute where it exists
//! today). Negative control: an ANONYMOUS MCP `tools/call`'s trace carries
//! no `enduser.id` at all (D4: no id for a caller with no identity).
//!
//! Log half, non-vacuous (orchestrator ruling 5, 2026-09-28): at least one
//! exported log record must exist in the authenticated MCP call's trace
//! before its `enduser.id` is checked. None exists today (the facet emits no
//! access line and no `restact.*` event fires inside a tool call), so this
//! half REQUIRES C.8 to emit one; the host runs with `RESTACT_ACCESS_LOG=1`
//! so an MCP access line satisfies it.
//!
//! Second test (ruling 6): an authenticated CUSTOM ROUTE request's records
//! carry `enduser.id` — see `c8_custom_route_authenticated_request_exports_enduser_id`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c8_support.rs"]
mod c8_support;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use c8_support::{attr_str, base_env, bearer, collect, deploy_js, dump, send, start_js_host, SUBJECT};
use otlp_stub::{log_records, span_name, spans, trace_id, OtlpStub};

fn mcp_call(base: &str, bearer: Option<&str>, id: i64, route: &str) -> (u16, String) {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "invoke_verb", "arguments": {"route": route, "input": "hi"}}
    });
    let auth = bearer.map(|b| format!("Bearer {b}"));
    let mut h = vec![
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2025-11-25"),
    ];
    if let Some(a) = &auth {
        h.push(("Authorization", a));
    }
    let r = send("POST", &format!("{base}/mcp"), &h, Some(&body.to_string()));
    (r.status, r.body)
}

#[test]
fn c8_mcp_authenticated_tool_call_exports_enduser_id() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_MCP".into(), "1".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    deploy_js(&host.base, &tok, "c8mcp/{id}:hello", "action", r#"function invoke(i){ return "hello " + i; }"#);

    // Positive control: the /v1 path.
    let r = send(
        "PUT",
        &format!("{}/v1/c8mcpctl/obj", host.base),
        &[("Authorization", &format!("Bearer {tok}")), ("Content-Type", "application/json")],
        Some(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&r.status), "control PUT: {} {}", r.status, r.body);
    let (st, body) = mcp_call(&host.base, Some(&tok), 1, "c8mcp/a:hello");
    assert_eq!(st, 200, "harness: authenticated MCP tools/call must succeed; body: {body}");
    assert!(body.contains("hello"), "harness: the MCP call must reach the verb; body: {body}");
    let (st, body) = mcp_call(&host.base, None, 2, "c8mcp/b:hello");
    assert_eq!(st, 200, "harness: anonymous MCP tools/call must get a JSON-RPC answer; body: {body}");
    let reqs = collect(&stub, &mut host);

    let all = spans(&reqs);
    let mcp_traces: Vec<String> = all
        .iter()
        .filter(|s| span_name(s) == "restact.mcp.call_tool")
        .map(trace_id)
        .collect();
    assert_eq!(
        mcp_traces.len(),
        2,
        "harness: both MCP calls must export a `restact.mcp.call_tool` span:\n{}",
        dump(&all)
    );
    let carries = |tid: &str| -> Vec<String> {
        all.iter()
            .filter(|s| trace_id(s) == tid)
            .filter_map(|s| attr_str(s, "enduser.id"))
            .collect()
    };
    let mut failures = Vec::new();
    // Positive control.
    let v1_ok = all.iter().any(|s| {
        span_name(s) == "restact.auth" && attr_str(s, "enduser.id").as_deref() == Some(SUBJECT)
    });
    if !v1_ok {
        failures.push(format!("control: the /v1 bearer PUT's `restact.auth` must carry enduser.id={SUBJECT:?}"));
    }
    // Which MCP trace is which: the authenticated call's invoke ran with a
    // `user` caller kind; the anonymous one's did not.
    let (mut authed, mut anon) = (None, None);
    for t in &mcp_traces {
        let kind = all
            .iter()
            .filter(|s| trace_id(s) == *t)
            .find_map(|s| attr_str(s, "restact.caller.kind"));
        match kind.as_deref() {
            Some("anonymous") | None => anon = Some(t.clone()),
            Some(_) => authed = Some(t.clone()),
        }
    }
    match (&authed, &anon) {
        (Some(a), Some(n)) => {
            let ids = carries(a);
            if !ids.iter().any(|v| v == SUBJECT) {
                failures.push(format!(
                    "an authenticated MCP tools/call's trace must carry enduser.id={SUBJECT:?} on at \
                     least one exported span (ruling 3; C.7b carry m-2); its spans:\n{}",
                    dump(&all.iter().filter(|s| trace_id(s) == *a).cloned().collect::<Vec<_>>())
                ));
            }
            let recs: Vec<_> = log_records(&reqs).into_iter().filter(|r| r.trace_id() == *a).collect();
            if recs.is_empty() {
                failures.push(
                    "non-vacuity: the authenticated MCP call's trace must hold at least ONE exported log \
                     record (ruling 5) before its enduser.id can be checked; it holds none"
                        .into(),
                );
            }
            for rec in &recs {
                if rec.attr_str("enduser.id").as_deref() != Some(SUBJECT) {
                    failures.push(format!(
                        "an exported log record ({}) of the authenticated MCP call lacks \
                         enduser.id={SUBJECT:?}",
                        rec.scope
                    ));
                }
            }
            let leaked = carries(n);
            if !leaked.is_empty() {
                failures.push(format!("negative control: the ANONYMOUS MCP call's trace carries enduser.id {leaked:?}"));
            }
        }
        _ => failures.push(format!(
            "harness: could not tell the authenticated MCP trace from the anonymous one by \
             restact.caller.kind (authed={authed:?}, anon={anon:?}):\n{}",
            dump(&all)
        )),
    }
    assert!(failures.is_empty(), "MCP enduser.id failures:\n{}", failures.join("\n"));
}

/// Ruling 6: an authenticated CUSTOM ROUTE request (`GET
/// /.well-known/demo-webfinger`, `RESTACT_DEMO_NATIVE=1`) exports
/// `enduser.id` = the raw subject on its records: on at least one span of its
/// trace, and on every exported log record of its trace. Negative controls on
/// the same host: an anonymous and a forged-bearer (auth ERROR → anonymous,
/// `lib.rs` `custom_route_handler`) request carry no `enduser.id` anywhere.
///
/// Today the span half already holds (the custom route authenticates under a
/// `restact.auth` span, `authenticate_in_span`) — this is a regression guard
/// for C.8's rework of that call site. The log half is vacuous today: a custom
/// route emits no exported log record (no access line; its egress audit is a
/// `restact.guest.*` target, which export never admits) — recorded, not
/// required, because the ruling did not require a custom-route record to
/// exist.
#[test]
fn c8_custom_route_authenticated_request_exports_enduser_id() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_DEMO_NATIVE".into(), "1".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    let mut host = c8_support::start_host(&env);
    let tok = bearer();
    let forged = c8_support::forged_bearer();
    let wf = |who: &str, auth: Option<&str>| {
        let url = format!("{}/.well-known/demo-webfinger?resource=acct:{who}", host.base);
        let h = auth.map(|a| format!("Bearer {a}"));
        let hs: Vec<(&str, &str)> = h.iter().map(|v| ("Authorization", v.as_str())).collect();
        let r = send("GET", &url, &hs, None);
        assert_eq!(r.status, 200, "harness: webfinger ({who}) must answer 200: {}", r.body);
    };
    wf("authed", Some(&tok));
    wf("anon", None);
    wf("forged", Some(&forged));
    let reqs = collect(&stub, &mut host);

    let all = spans(&reqs);
    let wf_traces: Vec<String> = all
        .iter()
        .filter(|s| {
            span_name(s) == "http.server"
                && attr_str(s, "http.route").as_deref() == Some("/.well-known/demo-webfinger")
        })
        .map(trace_id)
        .collect();
    assert_eq!(wf_traces.len(), 3, "harness: three webfinger roots must be exported:\n{}", dump(&all));
    let enduser_in = |tid: &str| -> Vec<String> {
        all.iter().filter(|s| trace_id(s) == tid).filter_map(|s| attr_str(s, "enduser.id")).collect()
    };
    let mut failures = Vec::new();
    let carrying: Vec<&String> = wf_traces.iter().filter(|t| !enduser_in(t).is_empty()).collect();
    if carrying.len() != 1 {
        failures.push(format!(
            "exactly ONE of the three webfinger traces (the valid bearer's) must carry enduser.id — the \
             anonymous and forged-bearer ones none; {} do:\n{}",
            carrying.len(),
            dump(&all.iter().filter(|s| wf_traces.contains(&trace_id(s))).cloned().collect::<Vec<_>>())
        ));
    }
    for t in &wf_traces {
        let ids = enduser_in(t);
        if ids.iter().any(|v| v != SUBJECT) {
            failures.push(format!("a webfinger trace carries an enduser.id other than {SUBJECT:?}: {ids:?}"));
        }
        let recs: Vec<_> = log_records(&reqs).into_iter().filter(|r| r.trace_id() == *t).collect();
        let authed = !ids.is_empty();
        for rec in &recs {
            let v = rec.attr_str("enduser.id");
            if authed && v.as_deref() != Some(SUBJECT) {
                failures.push(format!("a log record ({}) of the authenticated custom-route request lacks enduser.id={SUBJECT:?}", rec.scope));
            }
            if !authed && v.is_some() {
                failures.push(format!("a log record ({}) of an unauthenticated custom-route request carries enduser.id {v:?}", rec.scope));
            }
        }
    }
    assert!(failures.is_empty(), "custom-route enduser.id failures:\n{}", failures.join("\n"));
}
