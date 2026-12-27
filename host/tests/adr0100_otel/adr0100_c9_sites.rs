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
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c9_sites::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::c9_host;
use crate::otlp_stub;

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
        let path = format!("/act/c9anon/o{i}");
        let st = call(host, "GET", &path, None, None, "");
        assert!(st == 200 || st == 404, "anonymous GET {path}: {st}");
    }
}

/// Pin 5.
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
        let path = format!("/act/c9auth/o{i}");
        let st = call(&b, "PUT", &path, Some("c9-user"), Some("application/json"), r#"{"k":"v"}"#);
        assert!((200..300).contains(&st), "credentialed PUT {path}: {st}");
    }
    let (_, pb) = stop_and_collect(&mut b, &stub_b);

    let mut failures = Vec::new();
    // Host A control: its traffic was metered.
    if named(&pa, "http.server.request.duration").is_empty() {
        failures
            .push("host A: `http.server.request.duration` not exported — the absence check below is vacuous".into());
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
fn c9_pin6_guest_log_dropped_carries_reason_only() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host =
        HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), ("RESTACT_JS_RUNNER_WASM", &runner_s)]);
    // One line over D6's 4096-byte cap (`size`), then 300 lines in one
    // invocation — past the burst of 50 (`rate`).
    let flood = r#"function invoke(i){ log("x".repeat(5000)); for (let n = 0; n < 300; n++) { log("c9 flood " + n); } return "ok"; }"#;
    assert_eq!(deploy_js(&host, None, "c9log/{id}:flood", "action", flood), 201, "deploy flood verb");
    let (st, body) = call_body(&host, "POST", "/act/c9log/w1:flood", None);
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

/// Review B1: `restact.verb.lifecycle`'s `restact.verb.route` label comes
/// ONLY from the registered pattern, resolved before this fixed
/// `UNRESOLVED_ROUTE` sentinel's caller ever gets a say — never the
/// caller's own raw route text. Drives (1) an ANONYMOUS upload to a
/// sentinel route on an auth-configured host (the "anonymous-on-auth-host"
/// 401 — reached without ever authenticating for real), (2) a 404 property
/// op (`PUT :code`) on a route nothing was ever deployed at, (3) a real
/// deploy then a `PUT :code` on a CONCRETE instance of that pattern (a save over the inherited verb), and
/// (4) ~20 more distinct refused uploads. No exported lifecycle point may
/// ever carry a sentinel or the concrete segment; the concrete-instance op
/// must carry the deployed PATTERN; and the ~22 refused/unresolved ops must
/// collapse under ONE fixed value rather than each consuming its own
/// cardinality set (no overflow).
fn c9_pinb1_lifecycle_route_is_the_registered_pattern_never_caller_text() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);

    // (1) An ANONYMOUS upload to a sentinel route, refused before any deploy
    // exists (auth is configured via RESTACT_TRUSTED_IDENTITY_HEADER above,
    // so an anonymous caller is refused deploy outright).
    const SENTINEL_UPLOAD: &str = "c9b1sentinelupload9x7q:touch";
    let upload_401 = deploy_js(&host, None, SENTINEL_UPLOAD, "action", V1);
    assert_eq!(upload_401, 401, "an anonymous upload must be refused on an auth-configured host");

    // (2) A 404 property op on a route nothing was ever deployed at.
    const SENTINEL_404: &str = "c9b1sentinel404m3vwk:touch";
    let user = Some("c9-b1-user");
    let put_404 = call(&host, "PUT", &format!("/act/{SENTINEL_404}/code"), user, Some("text/javascript"), V1);
    assert_eq!(put_404, 404, "PUT :code on an undeployed route must 404");

    // (3) A real deploy, then a `PUT :code` on a CONCRETE instance — the
    // point must carry the PATTERN, never the concrete segment.
    const ROUTE: &str = "c9b1/{id}:touch";
    let owner = Some("c9-b1-owner");
    // Deployed without `event`: saving code over an inherited verb that holds a grant is refused.
    let fixture = "/act/modules?verb=c9b1/%7Bid%7D:touch&kind=action&lang=text/javascript&wall_ms=30000";
    assert_eq!(call(&host, "POST", fixture, owner, Some("text/javascript"), V1), 201, "deploy fixture verb");
    let concrete = call(&host, "PUT", "/act/c9b1/w123concrete:touch/code", owner, Some("text/javascript"), V2);
    assert_eq!(concrete, 201, "PUT :code on a concrete instance creates the saver's own definition there");

    // (4) ~20 more distinct refused uploads (each a DIFFERENT route
    // pattern), so a fix that merely special-cases ONE sentinel string
    // cannot pass by accident.
    for i in 0..20 {
        let route = format!("c9b1refused{i}xk9:touch");
        let st = deploy_js(&host, None, &route, "action", V1);
        assert_eq!(st, 401, "refused upload #{i}: {st}");
    }

    let (_, points) = stop_and_collect(&mut host, &stub);
    let life = named(&points, "restact.verb.lifecycle");
    let mut failures = Vec::new();

    for p in &life {
        if let Some(r) = p.attrs.get("restact.verb.route") {
            if r.contains("sentinel") || r.contains("w123concrete") || r.contains("refused") {
                failures.push(format!(
                    "lifecycle point carries caller-controlled text in restact.verb.route: {r:?} ({:?})",
                    p.attrs
                ));
            }
        }
    }
    // Positive control: the concrete-instance op's point carries the PATTERN.
    let concrete_pattern_count = sum_where(&points, "restact.verb.lifecycle", |p| {
        p.attrs.get("restact.verb.route").map(String::as_str) == Some(ROUTE)
            && p.attrs.get("restact.verb.lifecycle.op").map(String::as_str) == Some("code")
    });
    if concrete_pattern_count < 1.0 {
        failures.push(format!("expected a lifecycle point for op=code route={ROUTE:?} (the concrete op's PATTERN)"));
    }
    // No overflow: ~22 refused/unresolved ops must collapse to ONE sentinel
    // set, never each consuming its own.
    let overflow = sum_where(&points, "restact.verb.lifecycle", |p| {
        p.attrs.get("otel.metric.overflow").map(String::as_str) == Some("true")
    });
    if overflow != 0.0 {
        failures.push(format!(
            "refused/unresolved lifecycle ops pushed the instrument into overflow ({overflow}) — they must \
             collapse to one fixed sentinel set, not each consume their own"
        ));
    }
    assert!(failures.is_empty(), "pin B1 failures:\n{}\n\npoints:\n{}", failures.join("\n"), describe_points(&points));
}

/// Review B3: `restact.policy.decisions` counts a decision at the DATA-PLANE
/// object write gate too (`wasm_exec/data.rs`'s `check_object_write`, one of
/// the 7 sites the plan named that the pre-fix code never counted at all).
/// `check_object_write`'s object-level gate is skipped entirely on the
/// FIRST write to an object (no `$owner` yet — first-writer-owns, gated
/// separately by the creation admission check, not this span), so the
/// "allowed" arm here is the owner's SECOND write to their own
/// already-owned object, not the create itself. Drives exactly one denied
/// data-plane write (a non-owner PUT, 403) and exactly one allowed one (the
/// owner's own follow-up write), on a fresh host with no other
/// policy-bearing traffic, and asserts the counter carries exactly one
/// point of each on this metric.
fn c9_pinb3_data_plane_policy_decisions_are_counted_in_the_facade() {
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
    ]);
    let owner = Some("c9-b3-owner");
    let intruder = Some("c9-b3-intruder");

    // Owner creates the object (the FIRST write — no `$owner` yet, so the
    // object-level policy gate in `check_object_write` is skipped and mints
    // no point at all; see the doc comment above).
    let create = call(
        &host,
        "PUT",
        "/act/c9b3/obj",
        owner,
        Some("application/json"),
        r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#,
    );
    assert!((200..300).contains(&create), "owner create: {create}");

    // The owner's OWN follow-up write — now `$owner` is set, so this DOES
    // reach the object-level gate, and is allowed.
    let update = call(&host, "PUT", "/act/c9b3/obj", owner, Some("application/json"), r#"{"k":"v2"}"#);
    assert!((200..300).contains(&update), "owner update: {update}");

    // A different subject, with no grant, is refused.
    let denied = call(&host, "PUT", "/act/c9b3/obj", intruder, Some("application/json"), r#"{"k":"v3"}"#);
    assert_eq!(denied, 403, "non-owner write must be refused: {denied}");

    let (_, points) = stop_and_collect(&mut host, &stub);
    const POLICY: &str = "restact.policy.decisions";
    let allow =
        sum_where(&points, POLICY, |p| p.attrs.get("restact.policy.decision").map(String::as_str) == Some("allow"));
    let deny =
        sum_where(&points, POLICY, |p| p.attrs.get("restact.policy.decision").map(String::as_str) == Some("deny"));
    let mut failures = Vec::new();
    if allow != 1.0 {
        failures.push(format!("expected exactly one allow point, got {allow}"));
    }
    if deny != 1.0 {
        failures.push(format!("expected exactly one deny point, got {deny}"));
    }
    for p in named(&points, POLICY) {
        if p.attrs.get("restact.policy.decision").map(String::as_str) == Some("deny")
            && !p.attrs.contains_key("restact.policy.reason")
        {
            failures.push(format!("a deny point must carry a reason: {:?}", p.attrs));
        }
    }
    assert!(failures.is_empty(), "pin B3 failures:\n{}\n\npoints:\n{}", failures.join("\n"), describe_points(&points));
}

/// Pin 7.
fn c9_pin7_lifecycle_counts_each_op_under_the_route_pattern() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);
    let who = Some("c9-owner");
    const ROUTE: &str = "c9life/{id}:touch";
    let base = format!("/act/{ROUTE}");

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
        r#"{"dataProperties":[{"name":"count","scope":"shared"}]}"#,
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
    for (op, want) in
        [("upload", 2.0), ("code", 1.0), ("policy", 1.0), ("props", 1.0), ("rollback", 1.0), ("delete", 1.0)]
    {
        let got = sum_where(&points, "restact.verb.lifecycle", |p| {
            p.attrs.get("restact.verb.lifecycle.op").map(String::as_str) == Some(op)
        });
        if got != want {
            failures.push(format!("op={op}: counted {got}, want {want}"));
        }
    }
    for p in &life {
        if p.attrs.get("restact.verb.route").map(String::as_str) != Some(ROUTE) {
            failures
                .push(format!("lifecycle point must carry restact.verb.route={ROUTE:?} (the pattern): {:?}", p.attrs));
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

#[test]
fn adr0100_c9_sites_batch_01() {
    batch!(
        c9_pin5_anonymous_requests_increment_no_auth_decision,
        c9_pin6_guest_log_dropped_carries_reason_only,
        c9_pinb1_lifecycle_route_is_the_registered_pattern_never_caller_text,
        c9_pinb3_data_plane_policy_decisions_are_counted_in_the_facade,
    );
}

#[test]
fn adr0100_c9_sites_batch_02() {
    batch!(c9_pin7_lifecycle_counts_each_op_under_the_route_pattern,);
}
