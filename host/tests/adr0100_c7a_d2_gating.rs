//! ADR-0100 C.7a pin 1 — D2 "no endpoint, no exporter", decided by this
//! module (not the SDK), process-level against the in-repo stub receiver.
//!
//! D2's "What a test pins": (i) no endpoint → zero bytes reach a stub;
//! (ii) `OTEL_SDK_DISABLED=true` with an endpoint → likewise; (iii)
//! `RESTACT_WORKER=1` with an endpoint → likewise, asserted from the CHILD's
//! own behaviour; (v) each paired with a positive control — endpoint set,
//! server process, no kill switch → bytes DO arrive — so no absence assertion
//! can pass vacuously. Every negative test below runs its own (v) control
//! in the same test body, against its own stub.
//!
//! RED before C.7a: the absence halves pass trivially (nothing exports
//! anything yet); every test fails on its positive control, which waits for a
//! `POST /v1/traces` carrying an `http.server` span that never comes.
//!
//! Mutation this file must catch (plan §1 C.7a): drop the worker condition
//! from the D2 check → (iii) RED. That relies on the worker's exporter being
//! flushed when the worker returns — i.e. the `TelemetryGuard` held in
//! `run()` across BOTH branches (server and worker) and shut down when it
//! drops; a worker that built an exporter and never flushed it would evade
//! this pin, and the implementer's report should say which holds.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_c7a_d2_gating`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use c7a_host::{base_command, free_port, require_js_runner, HostProc};
use otlp_stub::{has_span_named, OtlpStub};

/// How long a positive control waits for the first export. The SDK's batch
/// span processor exports on a 5 s schedule by default
/// (`OTEL_BSP_SCHEDULE_DELAY`, stripped from the env here), so 20 s is four
/// schedule periods — generous under load, and still a bounded wait.
const EXPORT_WAIT: Duration = Duration::from_secs(20);

/// How long an absence assertion watches the stub. Longer than one full
/// default batch schedule (5 s), so a scheduled export would have landed.
const QUIET_WINDOW: Duration = Duration::from_secs(7);

/// D2 (v): a server with an endpoint and no kill switch POSTs OTLP/JSON to
/// `/v1/traces`, and the body carries the `http.server` span the traffic
/// minted. Shared by every test below as its positive control.
fn assert_positive_control(label: &str) {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    host.drive_traffic(label);
    let got = stub.wait_for(EXPORT_WAIT, |r| {
        r.iter().any(|q| q.method == "POST" && q.path == "/v1/traces") && has_span_named(r, "http.server")
    });
    assert!(
        got,
        "D2 (v) positive control [{label}]: a server process with OTEL_EXPORTER_OTLP_ENDPOINT set \
         (no OTEL_SDK_DISABLED, not a worker) must POST an OTLP/JSON body with an `http.server` \
         span to /v1/traces within {EXPORT_WAIT:?}. Stub saw:\n{}\nhost stderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    let traces = stub.requests().into_iter().find(|q| q.path == "/v1/traces").unwrap();
    assert!(
        traces.json.is_some(),
        "D12: the export codec is http/json — the /v1/traces body must parse as JSON"
    );
    assert!(
        traces
            .header("content-type")
            .is_some_and(|v| v.starts_with("application/json")),
        "D12: http/json export must send Content-Type: application/json; got {:?}",
        traces.header("content-type")
    );
}

/// D2 (v) on its own, so a RED run names the missing behaviour directly.
#[test]
fn c7a_pin1_v_server_with_endpoint_exports_json_to_v1_traces() {
    assert_positive_control("pin1v");
}

/// D2 (i): no endpoint → no exporter → zero requests. Non-vacuous twice
/// over: the (v) control proves the stub + traffic DO produce requests when
/// enabled, and — when the port is free — a second stub listens on the SDK's
/// OWN default endpoint (`localhost:4318`), which is where an exporter built
/// without this module's presence check would send.
#[test]
fn c7a_pin1_i_no_endpoint_zero_requests() {
    let stub = OtlpStub::start();
    let default_ep = OtlpStub::try_start_on("127.0.0.1:4318");
    if default_ep.is_none() {
        eprintln!("NOTE: 127.0.0.1:4318 is taken; the SDK-default-endpoint half of D2 (i) is not exercised this run");
    }
    {
        // An unrelated OTEL_* variable is set so the SDK has something to
        // read — but no endpoint.
        let host = HostProc::start(&[("OTEL_SERVICE_NAME", "c7a-pin1-i")]);
        host.drive_traffic("pin1i");
        std::thread::sleep(QUIET_WINDOW);
        host.sigterm();
        let mut host = host;
        let _ = host.wait_exit(Duration::from_secs(15));
        assert_eq!(
            stub.request_count() + stub.connection_count(),
            0,
            "D2 (i): no endpoint set → no exporter; the stub must see nothing. Saw:\n{}",
            stub.summary()
        );
        if let Some(d) = &default_ep {
            assert_eq!(
                d.connection_count(),
                0,
                "D2 (i): no endpoint set → nothing may reach the SDK's default endpoint \
                 (localhost:4318) either — that is what an exporter built without the presence \
                 check does. Saw:\n{}",
                d.summary()
            );
        }
    }
    assert_positive_control("pin1i-control");
}

/// D2 (ii): `OTEL_SDK_DISABLED=true` with an endpoint set → zero requests.
#[test]
fn c7a_pin1_ii_sdk_disabled_with_endpoint_zero_requests() {
    let stub = OtlpStub::start();
    {
        let host = HostProc::start(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
            ("OTEL_SDK_DISABLED", "true"),
        ]);
        host.drive_traffic("pin1ii");
        std::thread::sleep(QUIET_WINDOW);
        host.sigterm();
        let mut host = host;
        let _ = host.wait_exit(Duration::from_secs(15));
        assert_eq!(
            stub.request_count() + stub.connection_count(),
            0,
            "D2 (ii): OTEL_SDK_DISABLED=true must win over an endpoint — no exporter, nothing at \
             the stub. Saw:\n{}",
            stub.summary()
        );
    }
    assert_positive_control("pin1ii-control");
}

/// JS action that writes an object — under a worker it mints
/// `restact.store.op`/`restact.policy` spans IN THE CHILD, i.e. exportable
/// work an (erroneously) built worker exporter would ship.
const TOUCH_JS: &str = r#"function invoke(i){ obj.set("x","y"); return "ok"; }"#;

/// D2 (iii): `RESTACT_WORKER=1` with an endpoint → zero requests, asserted
/// from the CHILD's own behaviour. The worker path is driven directly — the
/// real binary, `RESTACT_WORKER=1`, a real `WireRequest` on stdin, the stub
/// endpoint in its OWN environment — rather than through a
/// `RESTACT_ISOLATION=process` parent, because the parent's spawn
/// starts from an empty environment and an allowlist (defence in depth, D9), which would
/// make "the worker exported nothing" true for a reason other than the
/// worker's own D2 check.
///
/// In-test controls: (a) the worker's stdout is a `WireResponse` with
/// `ok: true` — it really ran the verb (and so really minted spans) with the
/// endpoint in its environment; (b) D2 (v) — the same stub type receives
/// traces from a server process.
#[test]
fn c7a_pin1_iii_worker_with_endpoint_zero_requests() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let data = private_tempdir::private_tempdir();

    // Seed: deploy the verb through a normal (no-endpoint) server, prove it
    // runs, then stop that server so the worker owns the data dir alone.
    {
        let mut seed = HostProc::start_in(data.path(), &[("RESTACT_JS_RUNNER_WASM", &runner_s)]);
        assert_eq!(seed.deploy_js("c7aw/{id}:touch", "action", TOUCH_JS), 201, "deploy the worker fixture verb");
        assert_eq!(seed.post("/v1/c7aw/seed:touch", ""), 200, "the fixture verb runs in-process");
        seed.sigterm();
        assert!(seed.wait_exit(Duration::from_secs(15)).is_some(), "seed host must stop");
    }

    c7a_host::seed_stripe_key(data.path());
    let stub = OtlpStub::start();
    let mut cmd = base_command(data.path(), free_port());
    cmd.env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .envs(c7a_host::WASI_CAP_ENV)
        .env("RESTACT_JS_RUNNER_WASM", &runner_s)
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", stub.base_url())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn restactd as a worker");
    let wire = serde_json::json!({
        "root": "c7aw/w1:touch",
        "input_b64": "",
        "principal": null,
        "required": null,
        "parent_pid": std::process::id(),
        "confinement": "skip",
    });
    child
        .stdin
        .take()
        .expect("worker stdin")
        .write_all(wire.to_string().as_bytes())
        .expect("write WireRequest");
    let out = child.wait_with_output().expect("worker exits");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let resp: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("worker stdout must be exactly one WireResponse ({e}); stdout={stdout:?} stderr:\n{stderr}")
    });
    assert_eq!(
        resp.get("ok").and_then(serde_json::Value::as_bool),
        Some(true),
        "control (a): the worker must actually run the verb with the endpoint in its environment; \
         response={resp} stderr:\n{stderr}"
    );
    // The worker has exited; give the stub's reader threads a moment to
    // record anything that was already on the wire.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        stub.request_count() + stub.connection_count(),
        0,
        "D2 (iii): a RESTACT_WORKER child must build no exporter even with an endpoint in its own \
         environment; the stub saw:\n{}",
        stub.summary()
    );
    assert!(
        !stderr.lines().any(|l| l.starts_with("telemetry:")),
        "D3/D9: the worker prints no telemetry boot line; stderr:\n{stderr}"
    );

    assert_positive_control("pin1iii-control");
}

/// A worker whose recorded spawner is not its parent exits non-zero with the
/// refusal on stderr and nothing on stdout: the check is what stops a request
/// replayed by some other process from running a verb with the server gone.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_whose_recorded_parent_is_not_its_parent_refuses_and_prints_nothing() {
    let Some(runner) = require_js_runner() else { return };
    let data = private_tempdir::private_tempdir();
    c7a_host::seed_stripe_key(data.path());
    let mut cmd = base_command(data.path(), free_port());
    cmd.env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .envs(c7a_host::WASI_CAP_ENV)
        .env("RESTACT_JS_RUNNER_WASM", &runner)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn restactd as a worker");
    let wire = serde_json::json!({
        "root": "c7aw/w1:touch",
        "input_b64": "",
        "principal": null,
        "required": null,
        "parent_pid": std::process::id() + 1,
        "confinement": "skip",
    });
    child.stdin.take().expect("worker stdin").write_all(wire.to_string().as_bytes()).expect("write WireRequest");
    let out = child.wait_with_output().expect("worker exits");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "the worker must refuse; stderr:\n{stderr}");
    assert!(
        stderr.contains("the server that spawned this worker has exited"),
        "the refusal must say why; stderr:\n{stderr}"
    );
    assert!(out.stdout.is_empty(), "a refusing worker writes nothing to stdout; got {:?}", String::from_utf8_lossy(&out.stdout));
}
