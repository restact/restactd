//! An AUTHENTICATED MCP `tools/call` exports its telemetry with `enduser.id` = the raw
//! subject, like every `/act` request does, and a DELEGATED one (ADR-0188 D8) also carries
//! the delegation attributes.
//!
//! The facet authenticates through `authenticate_in_span`, so one `restact.auth` span is a
//! child of `http.server` and records `enduser.id`, the mechanism and, for a
//! delegated token, `restact.caller.kind=delegated`, `restact.auth.actor` and
//! `restact.auth.grant_id`. The first test requires SOME exported span of an authenticated call's
//! trace to carry `enduser.id` = subject and every exported LOG record in that trace to carry it
//! too (non-vacuous: at least one record must exist; the host runs with `RESTACT_ACCESS_LOG=1`).
//!
//! Positive control in the same host: a `/act` bearer request's trace carries `enduser.id` =
//! subject. Negative control: an ANONYMOUS MCP `tools/call`'s trace carries no `enduser.id`
//! (D4: no id for a caller with no identity).
//!
//! Second test: an authenticated CUSTOM ROUTE request's records
//! carry `enduser.id` — see `c8_custom_route_authenticated_request_exports_enduser_id`.
//!
//! Third test: a delegated facet call matches the same token's `/act` call — see
//! `c8_mcp_delegated_tool_call_exports_the_delegation_attributes`.
//!
//! Fourth test: an unknown tool name is never written to the access line — see
//! `c8_mcp_unknown_tool_name_is_not_logged`.

#![cfg(feature = "otel")]
use crate::c8_support;
use crate::otlp_stub;

use c8_support::{
    attr_str, base_env, bearer, bearer_for, collect, deploy_js, dump, json_lines, jstr, parent_span_id, send, span_id,
    start_js_host, SUBJECT,
};
use otlp_stub::{log_records, span_name, spans, trace_id, OtlpStub};

fn mcp_call(base: &str, bearer: Option<&str>, id: i64, route: &str) -> (u16, String) {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": "call_action", "arguments": {"route": route, "input": "hi"}}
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

fn c8_mcp_authenticated_tool_call_exports_enduser_id() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_MCP".into(), "1".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    deploy_js(&host.base, &tok, "c8mcp/{id}:hello", "action", r#"function invoke(i){ return "hello " + i; }"#);

    // Positive control: the /act path.
    let r = send(
        "PUT",
        &format!("{}/act/c8mcpctl/obj", host.base),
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
    let mcp_traces: Vec<String> =
        all.iter().filter(|s| span_name(s) == "restact.mcp.call_tool").map(trace_id).collect();
    assert_eq!(
        mcp_traces.len(),
        2,
        "harness: both MCP calls must export a `restact.mcp.call_tool` span:\n{}",
        dump(&all)
    );
    let carries = |tid: &str| -> Vec<String> {
        all.iter().filter(|s| trace_id(s) == tid).filter_map(|s| attr_str(s, "enduser.id")).collect()
    };
    let mut failures = Vec::new();
    // Positive control.
    let act_ok =
        all.iter().any(|s| span_name(s) == "restact.auth" && attr_str(s, "enduser.id").as_deref() == Some(SUBJECT));
    if !act_ok {
        failures.push(format!("control: the /act bearer PUT's `restact.auth` must carry enduser.id={SUBJECT:?}"));
    }
    // Which MCP trace is which: the authenticated call's invoke ran with a
    // `user` caller kind; the anonymous one's did not.
    let (mut authed, mut anon) = (None, None);
    for t in &mcp_traces {
        let kind = all.iter().filter(|s| trace_id(s) == *t).find_map(|s| attr_str(s, "restact.caller.kind"));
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
                     least one exported span; its spans:\n{}",
                    dump(&all.iter().filter(|s| trace_id(s) == *a).cloned().collect::<Vec<_>>())
                ));
            }
            let recs: Vec<_> = log_records(&reqs).into_iter().filter(|r| r.trace_id() == *a).collect();
            if recs.is_empty() {
                failures.push(
                    "non-vacuity: the authenticated MCP call's trace must hold at least ONE exported log \
                     record before its enduser.id can be checked; it holds none"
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
                failures
                    .push(format!("negative control: the ANONYMOUS MCP call's trace carries enduser.id {leaked:?}"));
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

/// an authenticated CUSTOM ROUTE request (`GET
/// /.well-known/demo-webfinger`, `RESTACT_DEMO_NATIVE=1`) exports
/// `enduser.id` = the raw subject on its records: on at least one span of its
/// trace, and on every exported log record of its trace. Negative controls on
/// the same host: an anonymous request and a forged-bearer one (refused `401`
/// in `custom_route_handler`) carry no `enduser.id` anywhere.
///
/// Today the span half already holds (the custom route authenticates under a
/// `restact.auth` span, `authenticate_in_span`) — this is a regression guard
/// for C.8's rework of that call site.
///
/// Fix round 1 (S2): this test used to also loop over
/// `log_records` for each webfinger trace and check their `enduser.id` — a
/// custom route emits NO exported log record (no access line; its egress
/// audit is a `restact.guest.*` target, which export never admits), so that
/// loop's body could never run and the check was dead assertion code.
/// Dropped, sanctioned; the span half above is the only live check.
fn c8_custom_route_authenticated_request_exports_enduser_id() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_DEMO_NATIVE".into(), "1".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    let mut host = c8_support::start_host(&env);
    let tok = bearer();
    let forged = c8_support::forged_bearer();
    let wf = |who: &str, auth: Option<&str>, want: u16| {
        let url = format!("{}/.well-known/demo-webfinger?resource=acct:{who}", host.base);
        let h = auth.map(|a| format!("Bearer {a}"));
        let hs: Vec<(&str, &str)> = h.iter().map(|v| ("Authorization", v.as_str())).collect();
        let r = send("GET", &url, &hs, None);
        assert_eq!(r.status, want, "harness: webfinger ({who}) must answer {want}: {}", r.body);
    };
    wf("authed", Some(&tok), 200);
    wf("anon", None, 200);
    wf("forged", Some(&forged), 401);
    let reqs = collect(&stub, &mut host);

    let all = spans(&reqs);
    let wf_traces: Vec<String> = all
        .iter()
        .filter(|s| {
            span_name(s) == "http.server" && attr_str(s, "http.route").as_deref() == Some("/.well-known/demo-webfinger")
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
    }
    assert!(failures.is_empty(), "custom-route enduser.id failures:\n{}", failures.join("\n"));
}

/// ADR-0188 D8: a delegated token's facet call exports the same identity attributes as the
/// same token's `/act` call. Exactly one `restact.auth` span sits under `http.server`,
/// carrying `enduser.id` = the subject, `restact.caller.kind=delegated`, the actor and the grant
/// id; its attributes equal the `/act` call's, and the facet's exported log records carry
/// `enduser.id` too. Kills: a facet that authenticates off the span (no id, no actor).
fn c8_mcp_delegated_tool_call_exports_the_delegation_attributes() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_MCP".into(), "1".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    let Some(mut host) = start_js_host(env) else { return };
    let alice = bearer();
    let bob = bearer_for("c8-bob");
    deploy_js(&host.base, &alice, "c8dg/{id}:hello", "action", r#"function invoke(i){ return "hello " + i; }"#);

    let g = send(
        "POST",
        &format!("{}/act/tokens/grants", host.base),
        &[("Authorization", &format!("Bearer {alice}")), ("Content-Type", "application/json")],
        Some(r#"{"actor":"c8-bob","read_only":false}"#),
    );
    assert_eq!(g.status, 201, "harness: grant: {}", g.body);
    let gid = serde_json::from_str::<serde_json::Value>(&g.body).unwrap()["id"].as_str().expect("grant id").to_string();
    let form = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={gid}&subject_token_type=urn%3Arestact%3Aparams%3Aoauth%3Atoken-type%3Agrant&actor_token={bob}&actor_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
    );
    let x = send(
        "POST",
        &format!("{}/act/tokens/exchange", host.base),
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&form),
    );
    assert_eq!(x.status, 200, "harness: exchange: {}", x.body);
    let dt = serde_json::from_str::<serde_json::Value>(&x.body).unwrap()["access_token"]
        .as_str()
        .expect("access_token")
        .to_string();

    // A data-plane write emits an access record under a delegated token (the control the facet is held to).
    let act = send(
        "PUT",
        &format!("{}/act/c8dgctl/obj", host.base),
        &[("Authorization", &format!("Bearer {dt}")), ("Content-Type", "application/json")],
        Some(r#"{"k":"v"}"#),
    );
    assert!(
        (200..300).contains(&act.status),
        "harness: the delegated /act write must succeed: {} {}",
        act.status,
        act.body
    );
    let (st, body) = mcp_call(&host.base, Some(&dt), 1, "c8dg/b:hello");
    assert_eq!(st, 200, "harness: the delegated MCP call must be admitted; body: {body}");
    let reqs = collect(&stub, &mut host);

    let all = spans(&reqs);
    let calls: Vec<_> = all.iter().filter(|s| span_name(s) == "restact.mcp.call_tool").collect();
    assert_eq!(calls.len(), 1, "harness: one restact.mcp.call_tool span:\n{}", dump(&all));
    let tid = trace_id(calls[0]);
    let act_auth: Vec<_> = all
        .iter()
        .filter(|s| {
            trace_id(s) != tid
                && span_name(s) == "restact.auth"
                && attr_str(s, "restact.caller.kind").as_deref() == Some("delegated")
        })
        .collect();
    assert_eq!(act_auth.len(), 1, "harness: the delegated /act call's restact.auth span:\n{}", dump(&all));
    let act_tid = trace_id(act_auth[0]);
    let act_recs: Vec<_> = log_records(&reqs).into_iter().filter(|r| r.trace_id() == act_tid).collect();
    let keys = ["enduser.id", "restact.auth.actor", "restact.auth.grant_id"];
    for key in keys {
        assert!(
            act_recs.iter().any(|r| r.attr_str(key).is_some()),
            "control: the /act access record carries {key}; its records: {:?}",
            act_recs.iter().map(|r| (r.scope.clone(), r.rec.to_string())).collect::<Vec<_>>()
        );
    }
    assert!(body.contains("hello"), "the delegated MCP call must be admitted and reach the verb; body: {body}");
    let facet_auth: Vec<_> = all.iter().filter(|s| trace_id(s) == tid && span_name(s) == "restact.auth").collect();
    assert_eq!(facet_auth.len(), 1, "exactly one restact.auth span in the facet call's trace:\n{}", dump(&all));
    let fa = facet_auth[0];
    let server: Vec<_> = all.iter().filter(|s| trace_id(s) == tid && span_name(s) == "http.server").collect();
    assert_eq!(server.len(), 1, "harness: the facet request's http.server span:\n{}", dump(&all));
    assert_eq!(parent_span_id(fa), span_id(server[0]), "restact.auth is a child of http.server");
    for key in
        ["enduser.id", "restact.auth.mechanism", "restact.caller.kind", "restact.auth.actor", "restact.auth.grant_id"]
    {
        assert!(attr_str(fa, key).is_some(), "the facet's restact.auth span lacks {key}:\n{}", dump(&[(*fa).clone()]));
        assert_eq!(attr_str(fa, key), attr_str(act_auth[0], key), "{key} must equal the same token's /act call");
    }
    assert_eq!(attr_str(fa, "enduser.id").as_deref(), Some(SUBJECT), "the subject, never the actor");
    assert_eq!(attr_str(fa, "restact.caller.kind").as_deref(), Some("delegated"));
    assert_eq!(attr_str(fa, "restact.auth.actor").as_deref(), Some("c8-bob"));

    // The facet's access record carries what the same token's /act access record carries.
    let recs: Vec<_> = log_records(&reqs).into_iter().filter(|r| r.trace_id() == tid).collect();
    assert!(!recs.is_empty(), "non-vacuity: the delegated facet call's trace must hold an exported log record");
    for rec in &recs {
        assert_eq!(
            rec.attr_str("enduser.id").as_deref(),
            Some(SUBJECT),
            "a log record ({}) of the delegated MCP call lacks enduser.id",
            rec.scope
        );
    }
    for key in &keys[1..] {
        let want = act_recs.iter().find_map(|r| r.attr_str(key));
        assert!(
            recs.iter().any(|r| r.attr_str(key).is_some() && r.attr_str(key) == want),
            "the facet's access record must carry {key} as the /act record does ({want:?})"
        );
    }
}

/// A `tools/call` naming no tool still gets exactly one access line, and the line carries a fixed
/// token, not the caller's name: `/act` bounds the logged path, and the facet's tool name is caller
/// text of any length (ADR-0100 D10).
fn c8_mcp_unknown_tool_name_is_not_logged() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_MCP".into(), "1".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    env.push(("RESTACT_LOG_FORMAT".into(), "json".into()));
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    let name = "n".repeat(200_000);
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": {}}});
    let auth = format!("Bearer {tok}");
    let r = send(
        "POST",
        &format!("{}/mcp", host.base),
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("mcp-protocol-version", "2025-11-25"),
            ("Authorization", &auth),
        ],
        Some(&body.to_string()),
    );
    assert_eq!(r.status, 200, "harness: a JSON-RPC error rides a 200: {}", &r.body[..r.body.len().min(300)]);
    // The exit after SIGTERM joins the stderr reader at EOF, so "exactly one" counts every line written.
    let _ = collect(&stub, &mut host);
    let stderr = host.stderr_text();
    let lines: Vec<String> = json_lines(&stderr)
        .iter()
        .filter(|l| jstr(l, "target") == "restact.access" && jstr(l, "message").contains("access method=MCP"))
        .map(|l| jstr(l, "message").to_string())
        .collect();
    assert_eq!(lines.len(), 1, "exactly one MCP access line for the call: {lines:?}");
    assert!(lines[0].len() < 1024, "the access line is bounded, got {} bytes", lines[0].len());
    assert!(lines[0].contains("path=unknown "), "the line names the fixed token: {}", lines[0]);
    assert!(!lines[0].contains("nnnn"), "the caller's name is not in the line");
}

#[test]
fn adr0100_c8_mcp_enduser_batch_01() {
    batch!(
        c8_mcp_authenticated_tool_call_exports_enduser_id,
        c8_custom_route_authenticated_request_exports_enduser_id,
        c8_mcp_delegated_tool_call_exports_the_delegation_attributes,
        c8_mcp_unknown_tool_name_is_not_logged,
    );
}
