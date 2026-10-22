//! ADR-0100 C.9 pin 4 — no identifier ever becomes a metric label: the
//! verb-supplied LLM `model` (struck from every `restact.llm.*` label set,
//! D5), the authenticated subject (`enduser.id` is "never on a metric", D4),
//! a concrete object path (D4 never-list), and the caller's own connector
//! bytes on the egress `validate` refusal arm, which records the fixed
//! `__unvalidated__` (D4/D5).
//!
//! Process-level: the REAL host (`--features otel`, mediated egress + the
//! `/demo/egress` shim configured) against the stub OTLP receiver. Traffic:
//! every request carries a sentinel SUBJECT (trusted-identity header); object
//! PUT/GET and a verb invocation on concrete paths carrying a sentinel; a JS
//! action verb calling `llm.complete({model: "SENTINEL-MODEL", ..})` (refused
//! at the connector read — `llm.rs` meters EVERY exit); and a `/demo/egress`
//! call whose connector is an invalid object path carrying a sentinel (the
//! `validate` refusal arm). Then SIGTERM (the bounded shutdown flushes the
//! cumulative export).
//!
//! ABSENCE (every `/v1/metrics` request body, raw — keys and values alike —
//! in plain, percent-encoded, base64 and 12-char-prefix forms): the model,
//! the subject, the path sentinel, the connector sentinel; and no data point
//! carries an identifier KEY (`support/c9_d5.rs`'s `FORBIDDEN_KEYS`).
//! PRESENCE, same test: every sentinel IS on stderr (the access log and the
//! audit lines saw it, so each absence is non-vacuous); `restact.llm.calls`
//! IS exported; `restact.egress.calls` IS exported (the validate refusal arm
//! is metered — but, RULED EDIT, carries no `restact.connector` key at all:
//! D4's never-list forbids it on any metric, so `restact.connector` moved
//! into the FORBIDDEN_KEYS absence sweep instead of being a required
//! PRESENT value); `restact.auth.decisions` and
//! `http.server.request.duration` ARE exported (the subject's and the path's
//! requests were metered).
//!
//! RED at C.9 start: no D5 instrument exists, so every presence half fails.
//!
//! Mutations this catches: `model` (or `requested_model`) added as an
//! `llm.*` label; `enduser.id` or a concrete-path-valued key added to any
//! instrument; the egress refusal arm labelled with `req.connector`.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_c9_no_identifiers`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c9_d5.rs"]
mod c9_d5;
#[path = "support/c9_host.rs"]
mod c9_host;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use c7a_host::{require_js_runner, HostProc};
use c9_host::{call, call_body, deploy_js, named, stop_and_collect, HEADER};
use otlp_stub::{describe_points, needle_hits, OtlpStub};

const MODEL: &str = "SENTINEL-MODEL";
const SUBJECT: &str = "c9subjsnt5kqzr";
const PATH_SNT: &str = "c9pathsnt8vwmx";
const CONN_SNT: &str = "c9connsnt3hjty";

#[test]
fn c9_pin4_model_subject_path_and_caller_connector_never_label_a_metric() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let secrets = private_tempdir::private_tempdir();
    let secrets_url = format!("file:{}", secrets.path().join("secrets.json").display());
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
        ("RESTACT_ACCESS_LOG", "1"),
        ("RESTACT_ACCESS_LOG_INVOCATIONS", "1"),
        // Mediated egress on (the llm typed connector needs it), the
        // `/demo/egress` shim mounted; no call here ever reaches an upstream.
        ("RESTACT_EGRESS_ALLOW", "localhost:9"),
        ("RESTACT_EGRESS_ALLOW_LOOPBACK", "1"),
        ("RESTACT_SECRETS_URL", &secrets_url),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_EGRESS_CONNECTOR_PREFIX", "ws/1/connectors"),
        ("RESTACT_DEMO_NATIVE", "1"),
    ]);
    let who = Some(SUBJECT);

    // Object traffic on a concrete path carrying the path sentinel.
    let obj = format!("/v1/c9ws/{PATH_SNT}/x");
    let put = call(&host, "PUT", &obj, who, Some("application/json"), r#"{"k":"v"}"#);
    assert!((200..300).contains(&put), "PUT {obj}: {put}");
    assert_eq!(call(&host, "GET", &obj, who, None, ""), 200, "GET {obj}");

    // An LLM call carrying the model sentinel, refused at the connector
    // read (no such connector) — still metered (llm.rs: every exit).
    let llm_js = format!(
        r#"function invoke(i){{ try {{ llm.complete({{connector:"ws/1/connectors/c9absent", model:"{MODEL}", messages:[{{role:"user",content:"hi"}}]}}); return "sent"; }} catch (e) {{ return "refused"; }} }}"#
    );
    assert_eq!(deploy_js(&host, who, "c9llm/{id}:ask", "action", &llm_js), 201, "deploy llm fixture verb");
    let inv = format!("/v1/c9llm/{PATH_SNT}:ask");
    let (st, body) = call_body(&host, "POST", &inv, who);
    assert_eq!(st, 200, "POST {inv}: {body}");
    assert!(body.contains("refused"), "control: the llm call must be refused at the connector read; body {body:?}");

    // The egress `validate` refusal arm: an invalid connector object path
    // carrying the connector sentinel.
    let bad_conn = format!("{CONN_SNT}//bad");
    let (eg, eg_body) = call_body(
        &host,
        "POST",
        &format!("/demo/egress?connector={}&target=/x&method=GET", bad_conn.replace('/', "%2F")),
        who,
    );
    assert!((400..500).contains(&eg), "control: the invalid connector is refused (4xx); got {eg}: {eg_body}");

    let (reqs, points) = stop_and_collect(&mut host, &stub);
    let stderr = host.stderr_text();

    // ── presence controls ──────────────────────────────────────────────
    for (what, needle) in [("subject", SUBJECT), ("path", PATH_SNT), ("model", MODEL), ("connector", CONN_SNT)] {
        assert!(
            stderr.contains(needle),
            "control: the {what} sentinel {needle:?} must be on stderr (else its absence below is vacuous); \
             stderr:\n{stderr}"
        );
    }
    let mut failures = Vec::new();
    if named(&points, "restact.llm.calls").is_empty() {
        failures.push("`restact.llm.calls` was not exported — the refused LLM call must be metered".to_string());
    }
    // RULED EDIT (C.9 implementer, orchestrator ruling): `restact.connector`
    // is on D4's never-list for a metric (caller-mintable, unbounded
    // cardinality) — the `__unvalidated__` sentinel this pin used to require
    // as a PRESENT value is now a value that must never appear at all. The
    // presence half becomes "the refusal arm still metered the call" (mirrors
    // the `restact.llm.calls` check above); the absence half is folded into
    // the FORBIDDEN_KEYS sweep below, which now includes `restact.connector`
    // itself (see `support/c9_d5.rs`).
    if named(&points, "restact.egress.calls").is_empty() {
        failures.push("`restact.egress.calls` was not exported — the validate refusal arm must be metered".to_string());
    }
    for name in ["restact.auth.decisions", "http.server.request.duration"] {
        if named(&points, name).is_empty() {
            failures.push(format!("`{name}` was not exported — the sentinel-bearing requests were never metered"));
        }
    }

    // ── absence ────────────────────────────────────────────────────────
    for needle in [MODEL, SUBJECT, PATH_SNT, CONN_SNT] {
        failures.extend(needle_hits(&reqs, needle));
    }
    for p in &points {
        for k in p.attrs.keys() {
            if c9_d5::FORBIDDEN_KEYS.contains(&k.as_str()) {
                failures.push(format!("`{}` carries identifier key `{k}` = {:?}", p.name, p.attrs[k]));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "pin 4 failures:\n{}\n\nexported points:\n{}",
        failures.join("\n"),
        describe_points(&points)
    );
}
