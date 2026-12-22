//! restact#222 — `restact.llm.calls` and `restact.llm.tokens` carry a `restact.llm.provider`
//! label equal to the registered provider of the connector the call went through.
//!
//! The provider is a closed, code-defined set (`llm.rs`'s `REGISTERED_PROVIDERS`), so it is a
//! bounded label. The verb-supplied model string is not and must stay off every label, and a
//! call that never reached a registered provider (no connector, an unreadable record) has no
//! provider to report, so it carries no such label rather than an invented value.
//!
//! Process-level: the real host (`--features otel`) against the stub OTLP receiver and a loopback
//! stub standing in for the provider (the fixtures follow `adr0100_c8_egress.rs`).
//!
//! RED today: both instruments label only `restact.llm.outcome` / `restact.llm.direction`.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel --test adr0100_otel -- adr0100_llm_provider_label::`.

#![cfg(feature = "otel")]
use crate::c8_support;
use crate::c9_host;
use crate::otlp_stub;

use std::io::{Read, Write};
use std::net::{TcpListener, ToSocketAddrs as _};

use c8_support::{base_env, bearer, deploy_js_llm, send, start_js_host};
use c9_host::{named, stop_and_collect};
use otlp_stub::{describe_points, needle_hits, OtlpStub};

const PROVIDER_KEY: &str = "restact.llm.provider";
const PROVIDER: &str = "anthropic-messages/v1";
const MODEL: &str = "claude-3-5-sonnet";

/// A loopback upstream on the first address `localhost` resolves to, answering every request
/// with `reply` until the test process ends.
fn upstream(reply: String) -> u16 {
    let addr = "localhost:0".to_socket_addrs().expect("resolve localhost").next().expect("an address");
    let listener = TcpListener::bind(addr).expect("bind the upstream stub");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut sock) = conn else { continue };
            let mut data = Vec::new();
            let mut buf = [0u8; 16384];
            loop {
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len: usize = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + len {
                        break;
                    }
                }
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                }
            }
            if data.is_empty() {
                continue;
            }
            let _ = sock.write_all(reply.as_bytes());
            let _ = sock.flush();
        }
    });
    port
}

fn put_json(base: &str, tok: &str, path: &str, body: &serde_json::Value) {
    let r = send(
        "PUT",
        &format!("{base}/act/{path}"),
        &[("Authorization", &format!("Bearer {tok}")), ("Content-Type", "application/json")],
        Some(&body.to_string()),
    );
    assert!((200..300).contains(&r.status), "harness: PUT {path} refused ({}): {}", r.status, r.body);
}

fn seal_value(base: &str, tok: &str, path: &str, value: &str) {
    let (status, body) = crate::seal::seal(base, path, value, &[("Authorization", &format!("Bearer {tok}"))]);
    assert!((200..300).contains(&status), "harness: value write at {path} refused ({status}): {body}");
}

fn owner_only() -> serde_json::Value {
    serde_json::json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"]})
}

#[test]
fn llm_metrics_carry_the_registered_provider_and_never_the_model() {
    let reply_body = format!(
        r#"{{"content":[{{"type":"text","text":"hello"}}],"model":"{MODEL}","stop_reason":"end_turn","usage":{{"input_tokens":5,"output_tokens":3}}}}"#
    );
    let port = upstream(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
        reply_body.len()
    ));
    let secrets = tempfile::tempdir().expect("secrets dir");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(secrets.path(), std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    }
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    for (k, v) in [
        ("RESTACT_SECRETS_URL", format!("file:{}", secrets.path().join("secrets.json").display())),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}".to_string()),
        ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/{ws}/connectors".to_string()),
        ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1".to_string()),
        ("RESTACT_EGRESS_ALLOW", format!("localhost:{port}")),
    ] {
        env.push((k.to_string(), v));
    }
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    let base = host.base.clone();

    put_json(
        &base,
        &tok,
        "ws/1/budget/state",
        &serde_json::json!({
            "$policy": owner_only(),
            "totals": r#"{"periodStart":"0","nextLedgerSeq":"1"}"#,
        }),
    );
    put_json(
        &base,
        &tok,
        "ws/1/connectors/llm",
        &serde_json::json!({
            "$policy": owner_only(),
            "kind": "llm",
            "provider": PROVIDER,
            "destination": serde_json::json!({"host": "localhost", "port": port.to_string(), "tls": "required"}).to_string(),
            "secretRefs": serde_json::json!(["ws/1/secrets/llmkey"]).to_string(),
            "models": format!(r#"{{"default":"{MODEL}","allowed":["{MODEL}"]}}"#),
            "budget": "ws/1/budget",
        }),
    );
    put_json(
        &base,
        &tok,
        "ws/1/secrets/llmkey",
        &serde_json::json!({
            "$policy": owner_only(),
            "connectors": serde_json::json!(["ws/1/connectors/llm"]).to_string(),
        }),
    );
    seal_value(&base, &tok, "ws/1/secrets/llmkey", "sk-ant-llm222-credential-0123456789");
    assert_eq!(
        deploy_js_llm(
            &base,
            &tok,
            "llm222/{id}:ask",
            "action",
            r#"function invoke(i){ const r = llm.complete({connector: "ws/1/connectors/llm", messages: [{role: "user", content: "hi"}]}); return JSON.stringify(r); }"#,
        ),
        201,
        "deploy the llm verb"
    );
    // A call that never reaches a provider: no such connector.
    assert_eq!(
        deploy_js_llm(
            &base,
            &tok,
            "llm222/{id}:absent",
            "action",
            r#"function invoke(i){ try { llm.complete({connector: "ws/1/connectors/nope", messages: [{role: "user", content: "hi"}]}); return "sent"; } catch (e) { return "refused"; } }"#,
        ),
        201,
        "deploy the refused-call verb"
    );
    let auth = format!("Bearer {tok}");
    let ok = send("POST", &format!("{base}/act/llm222/a:ask"), &[("Authorization", &auth)], Some(""));
    assert_eq!(ok.status, 200, "harness: the llm verb must complete against the stub; body: {}", ok.body);
    assert!(ok.body.contains("hello"), "harness: the reply must come from the stub; body: {}", ok.body);
    let refused = send("POST", &format!("{base}/act/llm222/a:absent"), &[("Authorization", &auth)], Some(""));
    assert!(refused.body.contains("refused"), "harness: the absent connector must be refused; body: {}", refused.body);

    let (reqs, points) = stop_and_collect(&mut host, &stub);
    let mut failures = Vec::new();

    // Presence: the successful call is metered on both instruments with the provider.
    let calls = named(&points, "restact.llm.calls");
    let tokens = named(&points, "restact.llm.tokens");
    let ok_calls: Vec<_> =
        calls.iter().filter(|p| p.attrs.get("restact.llm.outcome").map(String::as_str) == Some("ok")).collect();
    if ok_calls.is_empty() {
        failures.push(
            "harness: no `restact.llm.calls` point with outcome ok; the successful call was not metered".to_string(),
        );
    }
    for p in &ok_calls {
        if p.attrs.get(PROVIDER_KEY).map(String::as_str) != Some(PROVIDER) {
            failures.push(format!(
                "`restact.llm.calls` outcome=ok must carry {PROVIDER_KEY}={PROVIDER:?}; attrs: {:?}",
                p.attrs
            ));
        }
    }
    if tokens.is_empty() {
        failures.push(
            "harness: no `restact.llm.tokens` point; the usage of the successful call was not metered".to_string(),
        );
    }
    for p in &tokens {
        if p.attrs.get(PROVIDER_KEY).map(String::as_str) != Some(PROVIDER) {
            failures.push(format!("`restact.llm.tokens` must carry {PROVIDER_KEY}={PROVIDER:?}; attrs: {:?}", p.attrs));
        }
    }

    // Negative: a call refused before any provider was resolved has no provider to report.
    let refused_calls: Vec<_> =
        calls.iter().filter(|p| p.attrs.get("restact.llm.outcome").map(String::as_str) != Some("ok")).collect();
    if refused_calls.is_empty() {
        failures.push(
            "harness: no refused `restact.llm.calls` point; the absent-connector call was not metered".to_string(),
        );
    }
    for p in &refused_calls {
        if p.attrs.contains_key(PROVIDER_KEY) {
            failures.push(format!(
                "a call refused before any provider was resolved must not carry {PROVIDER_KEY}; attrs: {:?}",
                p.attrs
            ));
        }
    }
    // Any provider value on either instrument is a registered one, whatever else happens.
    for p in calls.iter().chain(tokens.iter()) {
        if let Some(v) = p.attrs.get(PROVIDER_KEY) {
            if v != PROVIDER {
                failures.push(format!("{PROVIDER_KEY} carries {v:?}, which is not a registered provider"));
            }
        }
    }

    // The model string stays off every label (and off every exported byte).
    failures.extend(needle_hits(&reqs, MODEL));
    for p in &points {
        for k in p.attrs.keys() {
            if k.contains("model") {
                failures.push(format!("`{}` carries a model-bearing key `{k}`", p.name));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "restact#222 failures:\n{}\n\nexported points:\n{}",
        failures.join("\n"),
        describe_points(&points)
    );
}
