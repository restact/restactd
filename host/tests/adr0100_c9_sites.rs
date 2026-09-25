//! ADR-0100 C.9 pins 5, 6 and 7 — three D5 sources, process-level against
//! the stub OTLP receiver (the REAL host, `--features otel`; SIGTERM's
//! bounded shutdown flushes the cumulative export).
//!
//! - **Pin 5 (anonymous is not an auth decision).** `restact.auth.decisions`
//!   counts only a PRESENTED credential (D4/D5: never an `anonymous`
//!   mechanism). Host A serves anonymous traffic only: the counter has no
//!   non-zero point, while `http.server.request.duration` IS exported (the
//!   traffic was metered — the absence is not "nothing exported"). Host B,
//!   same test, same traffic plus credentialed requests: the counter IS
//!   exported with `restact.auth.mechanism="trusted-header"` and
//!   `restact.auth.outcome="ok"`, and no point anywhere carries
//!   `mechanism="anonymous"`.
//! - **Pin 6 (the guest-log drop counter carries `reason` only).** A JS verb
//!   logs one over-cap line (`size`) and then a flood past the burst
//!   (`rate`). `restact.guest.log.dropped` points carry exactly one key,
//!   `restact.guest.log.reason`, with values from {`rate`, `size`}, both
//!   present; no route/verb/tenant key. Control: the D6 drop marker (which
//!   DOES name the route) is on stderr.
//! - **Pin 7 (lifecycle counts per op).** One verb driven through upload
//!   (twice), `PUT :code`, `PUT :policy`, `PUT :props`, `POST :rollback` and
//!   `DELETE :code`, all 2xx: `restact.verb.lifecycle` counts exactly
//!   upload=2, code=1, policy=1, props=1, rollback=1, delete=1, each point
//!   carrying the route PATTERN (never the concrete path), an outcome and
//!   `restact.caller.kind="user"`. `meta` is NOT driven: D5 lists it as an op
//!   but `management.rs` has no mutating `meta` arm (GET only) — flagged for
//!   the orchestrator, not pinned.
//!
//! RED at C.9 start: no D5 instrument exists (pins 5-B, 6, 7 presence).
//!
//! Mutations these catch: count anonymous requests → 5; add a route label to
//! the drop counter → 6; drop an op arm / count by concrete path → 7.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restact-host --features otel
//! --test adr0100_c9_sites`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c9_host.rs"]
mod c9_host;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use c7a_host::{require_js_runner, HostProc};
use c9_host::{call, call_body, deploy_js, named, stop_and_collect, sum_where, HEADER};
use otlp_stub::{describe_points, OtlpStub};

const AUTH: &str = "restact.auth.decisions";

/// Anonymous reads (an anonymous WRITE is refused 401 once a trusted-identity
/// header is configured, so the traffic is reads of absent objects: each
/// still resolves its principal — anonymously — before answering 404).
fn anonymous_traffic(host: &HostProc) {
    for i in 0..10 {
        let path = format!("/v1/c9anon/o{i}");
        let st = call(host, "GET", &path, None, None, "");
        assert!(st == 200 || st == 404, "anonymous GET {path}: {st}");
    }
}

/// Pin 5.
#[test]
fn c9_pin5_anonymous_requests_increment_no_auth_decision() {
    // Host A: anonymous only.
    let stub_a = OtlpStub::start();
    let mut a = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub_a.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
    ]);
    anonymous_traffic(&a);
    let (_, pa) = stop_and_collect(&mut a, &stub_a);

    // Host B: the same, plus credentialed requests (positive control).
    let stub_b = OtlpStub::start();
    let mut b = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub_b.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
    ]);
    anonymous_traffic(&b);
    for i in 0..2 {
        let path = format!("/v1/c9auth/o{i}");
        let st = call(&b, "PUT", &path, Some("c9-user"), Some("application/json"), r#"{"k":"v"}"#);
        assert!((200..300).contains(&st), "credentialed PUT {path}: {st}");
    }
    let (_, pb) = stop_and_collect(&mut b, &stub_b);

    let mut failures = Vec::new();
    // Host A control: its traffic was metered.
    if named(&pa, "http.server.request.duration").is_empty() {
        failures.push("host A: `http.server.request.duration` not exported — the absence check below is vacuous".into());
    }
    let a_auth = sum_where(&pa, AUTH, |_| true);
    if a_auth != 0.0 {
        failures.push(format!(
            "host A (anonymous only) counted {a_auth} `{AUTH}` — a request with no credential must increment \
             nothing: {:?}",
            named(&pa, AUTH).iter().map(|p| (&p.attrs, p.value)).collect::<Vec<_>>()
        ));
    }
    // Host B: the credentialed requests ARE counted, with their mechanism.
    let b_ok = sum_where(&pb, AUTH, |p| {
        p.attrs.get("restact.auth.mechanism").map(String::as_str) == Some("trusted-header")
            && p.attrs.get("restact.auth.outcome").map(String::as_str) == Some("ok")
    });
    if b_ok < 2.0 {
        failures.push(format!(
            "host B: `{AUTH}` with mechanism=trusted-header outcome=ok counted {b_ok}; want ≥ 2 (two credentialed \
             requests)"
        ));
    }
    for p in pa.iter().chain(pb.iter()) {
        if p.attrs.values().any(|v| v == "anonymous") && p.name == AUTH {
            failures.push(format!("`{AUTH}` point carries an `anonymous` value: {:?}", p.attrs));
        }
    }
    assert!(
        failures.is_empty(),
        "pin 5 failures:\n{}\n\nhost A points:\n{}\n\nhost B points:\n{}",
        failures.join("\n"),
        describe_points(&pa),
        describe_points(&pb)
    );
}

/// Pin 6.
#[test]
fn c9_pin6_guest_log_dropped_carries_reason_only() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);
    // One line over D6's 4096-byte cap (`size`), then 300 lines in one
    // invocation — past the burst of 50 (`rate`).
    let flood = r#"function invoke(i){ log("x".repeat(5000)); for (let n = 0; n < 300; n++) { log("c9 flood " + n); } return "ok"; }"#;
    assert_eq!(deploy_js(&host, None, "c9log/{id}:flood", "action", flood), 201, "deploy flood verb");
    let (st, body) = call_body(&host, "POST", "/v1/c9log/w1:flood", None);
    assert_eq!(st, 200, "invoke flood verb: {body}");
    // Control: the D6 drop marker (route-named, on stderr).
    let deadline = Instant::now() + Duration::from_secs(10);
    while !host.stderr_text().contains("guest log dropped") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let (_, points) = stop_and_collect(&mut host, &stub);
    let stderr = host.stderr_text();
    assert!(
        stderr.contains("guest log dropped") && stderr.contains("c9log/"),
        "control: the D6 drop marker naming the route must be on stderr; stderr:\n{stderr}"
    );

    let dropped = named(&points, "restact.guest.log.dropped");
    let mut failures = Vec::new();
    if dropped.is_empty() {
        failures.push("`restact.guest.log.dropped` was not exported although lines were dropped".to_string());
    }
    let mut reasons = BTreeSet::new();
    for p in &dropped {
        let keys: Vec<&String> = p.attrs.keys().collect();
        if keys != ["restact.guest.log.reason"] {
            failures.push(format!("a drop point must carry exactly {{restact.guest.log.reason}}; got {:?}", p.attrs));
        }
        if let Some(r) = p.attrs.get("restact.guest.log.reason") {
            reasons.insert(r.clone());
        }
    }
    let want: BTreeSet<String> = ["rate", "size"].iter().map(|s| s.to_string()).collect();
    if !dropped.is_empty() && reasons != want {
        failures.push(format!("drop reasons {reasons:?} != {want:?} (both were driven)"));
    }
    assert!(failures.is_empty(), "pin 6 failures:\n{}\n\npoints:\n{}", failures.join("\n"), describe_points(&points));
}

const V1: &str = r#"function invoke(i){ return "v1"; }"#;
const V2: &str = r#"function invoke(i){ return "v2"; }"#;
const V3: &str = r#"function invoke(i){ return "v3"; }"#;

/// Pin 7.
#[test]
fn c9_pin7_lifecycle_counts_each_op_under_the_route_pattern() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);
    let who = Some("c9-owner");
    const ROUTE: &str = "c9life/{id}:touch";
    let base = format!("/v1/{ROUTE}");

    assert_eq!(deploy_js(&host, who, ROUTE, "action", V1), 201, "upload v1");
    assert_eq!(deploy_js(&host, who, ROUTE, "action", V2), 201, "upload v2 (history for rollback)");
    let code = call(&host, "PUT", &format!("{base}/code"), who, Some("text/javascript"), V3);
    assert!((200..300).contains(&code), "PUT :code: {code}");
    let pol = call(&host, "PUT", &format!("{base}/policy"), who, Some("application/json"), r#"{"execute":["owner"]}"#);
    assert!((200..300).contains(&pol), "PUT :policy: {pol}");
    let props = call(
        &host,
        "PUT",
        &format!("{base}/props"),
        who,
        Some("application/json"),
        r#"[{"name":"count","scope":"shared"}]"#,
    );
    assert!((200..300).contains(&props), "PUT :props: {props}");
    let (hs, hist) = call_body(&host, "GET", &format!("{base}/history"), who);
    assert_eq!(hs, 200, "GET :history: {hist}");
    let hist: serde_json::Value = serde_json::from_str(&hist).expect("history JSON");
    let entry = hist["history"].as_array().and_then(|a| a.first()).cloned().expect("a history entry");
    let mut target = serde_json::json!({ "sha256": entry["sha256"] });
    for k in ["sourceSha256", "sourceMediaType"] {
        if let Some(v) = entry.get(k) {
            target[k] = v.clone();
        }
    }
    let rb = call(&host, "POST", &format!("{base}/rollback"), who, Some("application/json"), &target.to_string());
    assert!((200..300).contains(&rb), "POST :rollback: {rb} (target {target})");
    let del = call(&host, "DELETE", &format!("{base}/code"), who, None, "");
    assert!((200..300).contains(&del), "DELETE :code: {del}");

    let (_, points) = stop_and_collect(&mut host, &stub);
    let life = named(&points, "restact.verb.lifecycle");
    let mut failures = Vec::new();
    for (op, want) in [("upload", 2.0), ("code", 1.0), ("policy", 1.0), ("props", 1.0), ("rollback", 1.0), ("delete", 1.0)] {
        let got = sum_where(&points, "restact.verb.lifecycle", |p| {
            p.attrs.get("restact.verb.lifecycle.op").map(String::as_str) == Some(op)
        });
        if got != want {
            failures.push(format!("op={op}: counted {got}, want {want}"));
        }
    }
    for p in &life {
        if p.attrs.get("restact.verb.route").map(String::as_str) != Some(ROUTE) {
            failures.push(format!("lifecycle point must carry restact.verb.route={ROUTE:?} (the pattern): {:?}", p.attrs));
        }
        if !p.attrs.contains_key("restact.verb.lifecycle.outcome") {
            failures.push(format!("lifecycle point lacks an outcome: {:?}", p.attrs));
        }
        if p.attrs.get("restact.caller.kind").map(String::as_str) != Some("user") {
            failures.push(format!("lifecycle point must carry restact.caller.kind=\"user\": {:?}", p.attrs));
        }
        let op = p.attrs.get("restact.verb.lifecycle.op").map(String::as_str).unwrap_or("");
        if !["upload", "code", "policy", "props", "meta", "rollback", "delete"].contains(&op) {
            failures.push(format!("lifecycle op {op:?} is outside D5's closed set: {:?}", p.attrs));
        }
    }
    assert!(failures.is_empty(), "pin 7 failures:\n{}\n\npoints:\n{}", failures.join("\n"), describe_points(&points));
}
