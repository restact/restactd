//! ADR-0100 C.9 review round 1 — B2 (the abort guard), B4 (the subscriber
//! gauge) and B5 (schedule fires only) — process-level against the stub OTLP
//! receiver (the REAL host, `--features otel`; SIGTERM's bounded shutdown
//! flushes the cumulative export).
//!
//! - **B2 (a client abort leaks nothing and records no duration).** A verb
//!   deployed with a real, generous fuel/wall budget runs a busy loop that
//!   reliably takes ~2s. A raw TCP client sends a complete, valid request
//!   for it, then — before it can finish — forcibly resets the connection
//!   (`SO_LINGER(0)`, so the drop sends RST rather than a graceful FIN).
//!   After the verb's own budget has had time to finish server-side:
//!   `http.server.active_requests` settles back to 0, and NO
//!   `http.server.request.duration` point ever carries the invocation
//!   route's `http.route` (`/v1/{*path}`) — the deploy call's own POST (a
//!   DIFFERENT matched route, `/v1/modules`) is the positive control that
//!   duration recording isn't just globally broken.
//! - **B4 (the subscriber gauge is a real running total).** Two SSE
//!   subscriptions on topic A plus one on topic B, held open concurrently,
//!   then a publish on B: the gauge's peak carries the ACTUAL total (3),
//!   never a single topic's own receiver count.
//! - **B5 (schedule fires only).** A subscription delivery (driven by a
//!   publish) increments nothing on `restact.schedule.fired`; a schedule
//!   registration's own tick does.
//!
//! RED at C.9 review round 1 start: B2 — the middleware has no drop guard
//! (active leaks by 1, no negative duration control is even meaningful
//! since the whole mechanism is untested); B4 — the gauge samples whichever
//! topic last published, so 2-on-A + 1-on-B + publish-on-B reports A's or
//! B's own local receiver count, never the total 3; B5 — `fire()` records
//! inside the shared function, so a subscription delivery also counts.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c9_review1::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::c9_host;
use crate::otlp_stub;

use std::io::Write as _;
use std::net::TcpStream;
use std::time::Duration;

use c7a_host::{require_js_runner, HostProc};
use c9_host::{call, deploy_js, named, stop_and_collect, sum_where, HEADER};
use otlp_stub::{describe_points, OtlpStub};

/// A busy-loop action verb, deployed with a generous explicit fuel/wall
/// budget (well past the ~200M/2000ms defaults) so the invocation reliably
/// takes real wall-clock time without hitting its OWN limits first —
/// calibrated (manually, against this same build) at ~2.3s for 6,000,000
/// iterations against an 8,000,000,000 fuel ceiling and a 15,000ms wall
/// ceiling.
const BUSY_JS: &str = r#"function invoke(i){ let x=0; for (let n=0;n<6000000;n++){ x = x + n; } return String(x); }"#;

/// B2.
fn c9_reviewb2_client_abort_releases_active_and_records_no_duration() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);
    let deploy = format!(
        "{}/v1/modules?verb=c9b2%2F%7Bid%7D%3Atouch&kind=action&lang=text%2Fjavascript&fuel=8000000000&wall_ms=15000",
        host.base
    );
    let resp = ureq::post(&deploy).header("Content-Type", "text/javascript").send(BUSY_JS);
    assert_eq!(c7a_host::status_of(resp), 201, "deploy the busy verb");

    // A raw TCP client: send a COMPLETE, valid request, then abort by
    // resetting the connection (never a graceful close) well before the
    // verb's ~2.3s finishes.
    let authority = host.base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(authority).expect("connect");
    let body = b"x";
    let req = format!(
        "POST /v1/c9b2/w1:touch HTTP/1.1\r\nHost: {authority}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request line/headers");
    stream.write_all(body).expect("write body");
    std::thread::sleep(Duration::from_millis(250));
    // RST on drop, not FIN — an abrupt abort, not a clean shutdown.
    // `std::net::TcpStream::set_linger` is unstable (rust-lang/rust#88494) on
    // this toolchain; round-trip the OWNED fd through `socket2::Socket` (a
    // stable wrapper already in the dependency tree via tokio) — safe, no
    // `unsafe` block, because it moves ownership rather than borrowing a raw
    // fd — set SO_LINGER(0), then convert back and let `stream`'s own drop
    // do the actual close.
    let owned: std::os::fd::OwnedFd = stream.into();
    let sock = socket2::Socket::from(owned);
    sock.set_linger(Some(Duration::ZERO)).expect("set SO_LINGER(0)");
    let stream: TcpStream = std::os::fd::OwnedFd::from(sock).into();
    drop(stream);

    // Give the server-side invocation time to actually finish (it runs to
    // completion regardless of the HTTP-layer abort — the review's own
    // finding) before we settle and collect.
    std::thread::sleep(Duration::from_secs(4));

    let (_, points) = stop_and_collect(&mut host, &stub);
    let mut failures = Vec::new();

    // Positive control: the deploy call's own POST (a different route,
    // `/v1/modules`) DID record a duration point — duration recording isn't
    // globally broken.
    if named(&points, "http.server.request.duration")
        .iter()
        .all(|p| p.attrs.get("http.route").map(String::as_str) != Some("/v1/modules"))
    {
        failures.push("control: no duration point for the deploy call's own `/v1/modules` route".to_string());
    }
    // The aborted request's own route must carry NO duration point at all.
    let invoke_duration_points: Vec<_> = named(&points, "http.server.request.duration")
        .into_iter()
        .filter(|p| p.attrs.get("http.route").map(String::as_str) == Some("/v1/{*path}"))
        .collect();
    if !invoke_duration_points.is_empty() {
        failures.push(format!(
            "the aborted request recorded a duration point on `/v1/{{*path}}` — it must record none: {:?}",
            invoke_duration_points.iter().map(|p| &p.attrs).collect::<Vec<_>>()
        ));
    }
    // `active_requests` must have settled back to 0.
    let active = sum_where(&points, "http.server.active_requests", |_| true);
    if active != 0.0 {
        failures.push(format!("`http.server.active_requests` settled at {active}, want 0 (the abort must release it)"));
    }
    assert!(failures.is_empty(), "pin B2 failures:\n{}\n\npoints:\n{}", failures.join("\n"), describe_points(&points));
}

/// B4. A short `OTEL_METRIC_EXPORT_INTERVAL` so we can observe the gauge
/// WHILE subscriptions are still open — the final (shutdown) flush alone
/// would only ever show 0 once every test connection has closed.
fn c9_reviewb4_subscriber_gauge_is_a_real_running_total_not_last_publish() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("OTEL_METRIC_EXPORT_INTERVAL", "200"),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);
    let who = Some("c9-b4-user");
    // Two topics the subject can read (owner of both).
    assert!((200..300).contains(&call(&host, "PUT", "/v1/c9b4a", who, Some("application/json"), r#"{"k":"v"}"#)));
    assert!((200..300).contains(&call(&host, "PUT", "/v1/c9b4b", who, Some("application/json"), r#"{"k":"v"}"#)));

    let authority = host.base.trim_start_matches("http://");
    // Two subscribers on topic A, one on topic B — held open by NOT reading
    // to completion / NOT closing (the SSE response never ends on its own
    // within this test's lifetime).
    let mut subs = Vec::new();
    for path in ["/v1/c9b4a", "/v1/c9b4a", "/v1/c9b4b"] {
        let mut stream = TcpStream::connect(authority).expect("connect");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: text/event-stream\r\nX-C9-Subject: c9-b4-user\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).expect("write SSE subscribe request");
        subs.push(stream);
    }
    let publish_js = r#"function invoke(i){ publish("c9b4b", "invalidate", "{}"); return "ok"; }"#;
    assert_eq!(deploy_js(&host, who, "c9b4pub:kick", "action", publish_js), 201, "deploy publish-kicker verb");
    let kick = call(&host, "POST", "/v1/c9b4pub:kick", who, None, "x");
    assert_eq!(kick, 200, "kick publish on topic B: {kick}");
    // Barrier that matches the assertion: poll (bounded) until an export
    // shows the full total of 3 while all three subscriptions are open. The
    // gauge is observable, so every export carries the live count; waiting
    // for "some two exports of any value" would only sample the ramp-up.
    stub.wait_for(Duration::from_secs(10), |reqs| {
        otlp_stub::metric_points(&otlp_stub::metrics_requests(reqs))
            .iter()
            .any(|p| p.name == "restact.events.subscribers" && p.value >= 3.0)
    });
    let while_open = otlp_stub::metric_points(&otlp_stub::metrics_requests(&stub.requests()));
    let peak = while_open
        .iter()
        .filter(|p| p.name == "restact.events.subscribers")
        .map(|p| p.value)
        .fold(0.0_f64, f64::max);

    // Now let every subscription end (a clean close, not an abort — B2
    // already covers the abort path), then wait for a flush that reflects
    // the decrement.
    for s in subs {
        drop(s);
    }
    // Barrier that matches the assertion: the LATEST gauge value is 0 (not
    // merely "some export was ever 0").
    stub.wait_for(Duration::from_secs(10), |reqs| {
        otlp_stub::metric_points(&otlp_stub::metrics_requests(reqs))
            .iter()
            .rfind(|p| p.name == "restact.events.subscribers")
            .is_some_and(|p| p.value == 0.0)
    });
    let after_close = otlp_stub::metric_points(&otlp_stub::metrics_requests(&stub.requests()));
    let latest_after_close =
        after_close.iter().rfind(|p| p.name == "restact.events.subscribers").map(|p| p.value);

    let (_, _points) = stop_and_collect(&mut host, &stub);
    let mut failures = Vec::new();
    if while_open.iter().all(|p| p.name != "restact.events.subscribers") {
        failures.push("`restact.events.subscribers` was never exported while subscriptions were open".to_string());
    }
    if peak < 3.0 {
        failures.push(format!(
            "the gauge's peak while all 3 subscriptions were open was {peak}, want >= 3 (2 on topic A + 1 on \
             topic B, concurrently) — a value < 3 means the gauge is still sampling one topic's own receiver \
             count rather than a host-wide total"
        ));
    }
    if latest_after_close != Some(0.0) {
        failures.push(format!(
            "after every subscription closed, the latest gauge value was {latest_after_close:?}, want Some(0.0) \
             — the decrement (subscribe/unsubscribe bookkeeping) must run on close too"
        ));
    }
    for p in while_open.iter().filter(|p| p.name == "restact.events.subscribers") {
        if !p.attrs.is_empty() {
            failures.push(format!("D5: `restact.events.subscribers` carries no label; got {:?}", p.attrs));
        }
    }
    assert!(
        failures.is_empty(),
        "pin B4 failures:\n{}\n\nwhile open:\n{}\n\nafter close:\n{}",
        failures.join("\n"),
        describe_points(&while_open),
        describe_points(&after_close)
    );
}

/// B5. Two SEPARATE hosts (avoids any wall-clock-timing ambiguity from
/// mixing a ticking schedule loop with a one-shot subscription delivery in
/// the same run): host A drives ONLY a subscription delivery and must show
/// NO `restact.schedule.fired` point at all; host B drives ONLY a schedule
/// tick and must show at least one.
fn c9_reviewb5_schedule_fired_counts_schedule_fires_only() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let who = Some("c9-b5-user");
    let noop = r#"function invoke(i){ return "ok"; }"#;

    // Host A: a subscription, fired via a publish. Schedules are disabled
    // outright, so the ONLY possible source of a `restact.schedule.fired`
    // point is the subscription delivery this drives.
    let stub_a = OtlpStub::start();
    let mut a = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub_a.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
        ("RESTACT_DISABLE_SCHEDULES", "1"),
    ]);
    assert_eq!(deploy_js(&a, who, "c9b5target:kick", "action", noop), 201, "deploy subscription target");
    assert!((200..300).contains(&call(&a, "PUT", "/v1/c9b5topic", who, Some("application/json"), r#"{"k":"v"}"#)));
    let sub_resp = ureq::post(&format!("{}/v1/subscriptions", a.base))
        .header(HEADER, "c9-b5-user")
        .header("Content-Type", "application/json")
        .send(r#"{"target":"c9b5target:kick","topic":"c9b5topic"}"#);
    assert_eq!(c7a_host::status_of(sub_resp), 201, "register subscription");
    let publish_js = r#"function invoke(i){ publish("c9b5topic", "invalidate", "{}"); return "ok"; }"#;
    assert_eq!(deploy_js(&a, who, "c9b5pub:kick", "action", publish_js), 201, "deploy publish-kicker verb");
    let kick = call(&a, "POST", "/v1/c9b5pub:kick", who, None, "x");
    assert_eq!(kick, 200, "kick publish (drives the subscription): {kick}");
    std::thread::sleep(Duration::from_millis(500));
    let (_, points_a) = stop_and_collect(&mut a, &stub_a);

    // Host B: a schedule only (no publish, no subscription at all).
    // `intervalSeconds=1` with the floor lowered so the ~1s sweep loop
    // fires it within the wait.
    let stub_b = OtlpStub::start();
    let mut b = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub_b.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
        ("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", "1"),
    ]);
    assert_eq!(deploy_js(&b, who, "c9b5target:kick", "action", noop), 201, "deploy schedule target");
    let sched_resp = ureq::post(&format!("{}/v1/schedules", b.base))
        .header(HEADER, "c9-b5-user")
        .header("Content-Type", "application/json")
        .send(r#"{"target":"c9b5target:kick","intervalSeconds":1}"#);
    assert_eq!(c7a_host::status_of(sched_resp), 201, "register schedule");
    std::thread::sleep(Duration::from_secs(3));
    let (_, points_b) = stop_and_collect(&mut b, &stub_b);

    let mut failures = Vec::new();
    let fired_a = sum_where(&points_a, "restact.schedule.fired", |_| true);
    if fired_a != 0.0 {
        failures.push(format!(
            "host A (subscription delivery only, schedules disabled) counted {fired_a} on \
             `restact.schedule.fired` — a subscription delivery must increment nothing on it"
        ));
    }
    let fired_b = sum_where(&points_b, "restact.schedule.fired", |_| true);
    if fired_b < 1.0 {
        failures.push(format!("host B (a schedule tick) counted {fired_b} on `restact.schedule.fired`, want >= 1"));
    }
    assert!(
        failures.is_empty(),
        "pin B5 failures:\n{}\n\nhost A points:\n{}\n\nhost B points:\n{}",
        failures.join("\n"),
        describe_points(&points_a),
        describe_points(&points_b)
    );
}

#[test]
fn adr0100_c9_review1_batch_01() {
    batch!(
        c9_reviewb2_client_abort_releases_active_and_records_no_duration,
        c9_reviewb4_subscriber_gauge_is_a_real_running_total_not_last_publish,
        c9_reviewb5_schedule_fired_counts_schedule_fires_only,
    );
}
