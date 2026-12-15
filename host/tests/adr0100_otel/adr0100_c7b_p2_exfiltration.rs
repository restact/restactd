//! ADR-0100 C.7b pins 1 and 2 — the OTLP log signal carries no message body
//! outside the path-free allowlist (ADR-0100 D6) and no event
//! field ever becomes a log-record attribute (§6-3, §6-6).
//!
//! Process-level: the REAL `restactd` binary (built `--features otel`)
//! against the in-repo stub OTLP `http/json` receiver (`support/otlp_stub.rs`),
//! through C.7a's harness (`support/c7a_host.rs` — a host is accepted only
//! after its OWN child printed its post-bind line).
//!
//! - **Pin 1 (the exfiltration pair).** A concrete object path carrying a
//!   sentinel drives `restact.access` events (the access line interpolates
//!   the concrete path, D4's never-list) and a `restact.wasm` event emitted
//!   on the `run_wasm_blocking` `spawn_blocking` hop (the B.5 context carry:
//!   the `@shared/<def>` snapshot-load fault line, driven by a
//!   non-JSON state file for the verb's shared key — the store-layer event a
//!   request can reach; `restact.store`'s own three sites are boot-time
//!   only at 3b78013). ABSENCE: the sentinel, in plain / percent / base64 /
//!   12-char-prefix form, is in no exported payload (logs, traces, metrics;
//!   bodies and attributes alike — the raw request bytes are searched), and
//!   no record on a non-allowlisted target carries a body at all. PRESENCE,
//!   in the same test: the sentinel IS on stderr; a record for each of those
//!   targets IS exported with its severity and the request's trace id (the
//!   blocking-hop record carries the SAME trace id as its request's access
//!   line); and the `restact.lifecycle` record's body equals its stderr
//!   message byte for byte (the allowlisted target is the negative control
//!   for every body mutation).
//! - **Pin 2 (attribute closure).** Every exported log record's attribute
//!   keys are a subset of {`http.route`, `restact.verb.route`,
//!   `enduser.id`}; the access event's own structured fields (`method`,
//!   `path`, `subject`, `status`) never appear. Positive control: an
//!   AUTHENTICATED request's access record carries `http.route` (equal to
//!   the exported `http.server` span's own `http.route` for the same trace)
//!   and `enduser.id` (the raw subject, ADR-0100 D4).
//!
//! RED before C.7b: no log provider exists, so no record is exported and
//! every presence half fails.
//!
//! Mutations this file must catch: add `TARGET_ACCESS` to
//! `EXPORT_BODY_TARGETS` → pin 1; set the body unconditionally → pin 1; copy
//! every event field as an attribute → pin 2.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c7b_p2_exfiltration::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use crate::private_tempdir;

use std::path::Path;
use std::time::{Duration, Instant};

use c7a_host::{require_js_runner, status_of, HostProc};
use otlp_stub::{log_records, needle_hits, severity_for, span_name, spans, trace_id, LogRec, OtlpStub};

/// Four default batch-schedule periods (C.7a's figure).
const EXPORT_WAIT: Duration = Duration::from_secs(20);
/// Stderr barrier bound.
const STDERR_WAIT: Duration = Duration::from_secs(10);

/// D6 amendment (2026-09-24): the ONLY keys a log record may carry.
const LOG_ATTR_KEYS: &[&str] = &["http.route", "restact.verb.route", "enduser.id"];

/// `restact.lifecycle`'s one site at 3b78013 (`lib.rs:2164-2167`).
const LIFECYCLE_MSG: &str = "shutdown signal received; draining in-flight requests";

/// A verb whose invocation writes a SHARED-scope property, so the
/// post-invocation persist reloads the `@shared/<def>` key under the lock
/// (`wasm_exec.rs`'s `merge` closure).
const SHARED_TOUCH_JS: &str = r#"function invoke(i){ obj.set("count","1"); return "ok"; }"#;

/// Not JSON: `get_attrs` fails with serde's position-only syntax text.
const NOT_JSON: &[u8] = b"c7b-not-json";

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let d = sha2::Sha256::digest(bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// `FsStore::state_path`: `<data>/store/state/<sha256(object_path)>.json`.
fn write_state_file(data_dir: &Path, object_path: &str, content: &[u8]) {
    let state = data_dir.join("store").join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    std::fs::write(state.join(format!("{}.json", sha256_hex(object_path.as_bytes()))), content)
        .expect("write state file");
}

fn json_lines(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|j| j.is_object())
        .collect()
}

fn s<'a>(j: &'a serde_json::Value, k: &str) -> &'a str {
    j.get(k).and_then(|v| v.as_str()).unwrap_or("")
}

/// Poll the host's stderr (bounded) until `pred` holds; returns the text.
fn stderr_when(host: &HostProc, pred: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + STDERR_WAIT;
    loop {
        let t = host.stderr_text();
        if pred(&t) || Instant::now() > deadline {
            return t;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn is_hex32(t: &str) -> bool {
    t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()) && t.chars().any(|c| c != '0')
}

fn describe(recs: &[LogRec]) -> String {
    if recs.is_empty() {
        return "<no log records exported>".to_string();
    }
    recs.iter()
        .map(|r| {
            format!(
                "scope={:?} sev={} trace={} body={:?} keys={:?} path={}",
                r.scope,
                r.severity_number(),
                r.trace_id(),
                r.body(),
                r.attr_keys(),
                r.path
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Pin 1: the exfiltration pair, with the blocking-hop carry and the
/// allowlisted-target body as the in-test negative control.
fn c7b_pin1_sentinel_path_never_leaves_while_records_and_allowlisted_body_do() {
    const SENTINEL: &str = "c7bp2snt7qzw4k";
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let data = private_tempdir::private_tempdir();
    let mut host = HostProc::start_in(
        data.path(),
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
            ("RESTACT_ACCESS_LOG", "1"),
            // D10: the direct `obj:verb` dispatch arm logs only with this on.
            ("RESTACT_ACCESS_LOG_INVOCATIONS", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
            ("RESTACT_JS_RUNNER_WASM", &runner_s),
        ],
    );

    // Fixture: a shared-scope verb whose `@shared/<def>` key is unreadable. The
    // invocation fails closed (503) before the verb runs, and the snapshot-load
    // fault is the `restact.wasm` record emitted on the blocking hop.
    assert_eq!(host.deploy_js("c7bdef/{id}:touch", "action", SHARED_TOUCH_JS), 201, "deploy fixture verb");
    let props = host.put("/v1/c7bdef/{id}:touch/props", r#"{"dataProperties":[{"name":"count","scope":"shared"}]}"#);
    assert_eq!(props, 204, "declare the shared property on the fixture verb");
    write_state_file(data.path(), "@shared/c7bdef/{id}", NOT_JSON);

    // Traffic carrying the sentinel in the CONCRETE path only (never in a
    // route pattern, which D4 admits as `http.route`/`restact.verb.route`).
    let obj = format!("/v1/c7bws/{SENTINEL}/x");
    assert!((200..300).contains(&host.put(&obj, r#"{"k":"v"}"#)), "PUT {obj}");
    assert_eq!(host.get(&obj), 200, "GET {obj}");
    let inv = format!("/v1/c7bdef/{SENTINEL}:touch");
    assert_eq!(host.post(&inv, ""), 503, "POST {inv}: the unreadable shared scope fails the invocation closed");

    let persist_marker = "object store read failed for '@shared/c7bdef/";
    let stderr = stderr_when(&host, |t| {
        t.contains(persist_marker)
            && json_lines(t)
                .iter()
                .filter(|j| s(j, "target") == "restact.access" && s(j, "message").contains(SENTINEL))
                .count()
                >= 3
    });

    // Stop the host: the SIGTERM path emits the `restact.lifecycle` line
    // and the bounded shutdown flushes every pending batch.
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(15)).is_some(), "host must exit after SIGTERM");
    let stderr_final = host.stderr_text();
    let lines = json_lines(&stderr_final);

    // ── presence controls on stderr ────────────────────────────────────
    assert!(
        stderr.contains(SENTINEL),
        "control: the sentinel must be on stderr (else every absence below is vacuous); stderr:\n{stderr_final}"
    );
    let access: Vec<&serde_json::Value> = lines
        .iter()
        .filter(|j| s(j, "target") == "restact.access" && s(j, "message").contains(SENTINEL))
        .collect();
    assert!(
        access.len() >= 3,
        "control: three `restact.access` lines naming {SENTINEL} (PUT, GET, POST) must be on stderr; stderr:\n{stderr_final}"
    );
    let wasm_line = lines
        .iter()
        .find(|j| s(j, "target") == "restact.wasm" && s(j, "message").contains(persist_marker))
        .unwrap_or_else(|| {
            panic!(
                "control: the blocking-hop `restact.wasm` snapshot-fault line must be on stderr; stderr:\n{stderr_final}"
            )
        });
    let lifecycle_line = lines
        .iter()
        .find(|j| s(j, "target") == "restact.lifecycle")
        .unwrap_or_else(|| panic!("control: the `restact.lifecycle` SIGTERM line must be on stderr; stderr:\n{stderr_final}"));
    assert_eq!(s(lifecycle_line, "message"), LIFECYCLE_MSG, "control: lifecycle stderr text");

    // The access line of the SAME invocation request as the blocking-hop
    // event: both must carry one trace id (the B.5 carry, JSON side).
    let inv_access = access
        .iter()
        .find(|j| s(j, "message").contains(":touch"))
        .copied()
        .unwrap_or_else(|| panic!("control: the invocation's access line; stderr:\n{stderr_final}"));
    let inv_tid = s(inv_access, "trace_id").to_ascii_lowercase();
    assert!(is_hex32(&inv_tid), "control: the invocation's access line carries a real trace id: {inv_access}");
    assert_eq!(
        s(wasm_line, "trace_id").to_ascii_lowercase(),
        inv_tid,
        "control: the blocking-hop event's JSON trace_id equals its request's (B.5 carry)"
    );

    // ── the exported side ──────────────────────────────────────────────
    let expected_access = access.len();
    stub.wait_for(EXPORT_WAIT, |r| {
        let recs = log_records(r);
        recs.iter().filter(|l| l.scope == "restact.access").count() >= expected_access
            && recs.iter().any(|l| l.scope == "restact.wasm")
            && recs.iter().any(|l| l.scope == "restact.lifecycle")
    });
    let reqs = stub.requests();
    let recs = log_records(&reqs);
    let mut failures = Vec::new();

    // ABSENCE: every form of the sentinel, every payload, every signal.
    failures.extend(needle_hits(&reqs, SENTINEL));

    // PRESENCE: each access line has its record — target, severity, trace.
    for line in &access {
        let tid = s(line, "trace_id").to_ascii_lowercase();
        let want_sev = severity_for(s(line, "level"));
        if !recs
            .iter()
            .any(|r| r.scope == "restact.access" && r.severity_number() == want_sev && r.trace_id() == tid)
        {
            failures.push(format!(
                "no exported `restact.access` record with severityNumber={want_sev} and traceId={tid} \
                 (stderr line: {line})"
            ));
        }
    }
    // PRESENCE: the blocking-hop record, under its request's trace id.
    if !recs.iter().any(|r| {
        r.scope == "restact.wasm" && r.severity_number() == severity_for("WARN") && r.trace_id() == inv_tid
    }) {
        failures.push(format!(
            "no exported `restact.wasm` WARN record carrying the invocation's trace id {inv_tid} — the \
             spawn_blocking hop lost the request context, or the record was not exported"
        ));
    }
    // NO BODY on a non-allowlisted target (P-2 option A).
    for r in recs.iter().filter(|r| r.scope != "restact.lifecycle" && r.scope != "restact.sse") {
        if let Some(b) = r.body() {
            failures.push(format!(
                "record on non-allowlisted target {:?} carries a body {b:?} — only exact entries of \
                 EXPORT_BODY_TARGETS may",
                r.scope
            ));
        }
    }
    // The allowlisted body IS exported, equal to its stderr message.
    match recs.iter().find(|r| r.scope == "restact.lifecycle") {
        None => failures.push("no exported `restact.lifecycle` record (the shutdown flush lost it, or no log signal)".into()),
        Some(r) => {
            if r.body().as_deref() != Some(LIFECYCLE_MSG) {
                failures.push(format!(
                    "the `restact.lifecycle` record's body must equal its stderr message {LIFECYCLE_MSG:?}; got {:?}",
                    r.body()
                ));
            }
            if r.severity_number() != severity_for("INFO") {
                failures.push(format!("lifecycle severityNumber {} != INFO (9)", r.severity_number()));
            }
        }
    }
    // Pin 2's closure holds on this run too.
    for r in &recs {
        for k in r.attr_keys() {
            if !LOG_ATTR_KEYS.contains(&k.as_str()) {
                failures.push(format!("record on {:?} carries attribute {k:?} (not in {LOG_ATTR_KEYS:?})", r.scope));
            }
        }
    }
    // F4: logs go to `/v1/logs` under the generic endpoint.
    for r in &recs {
        if r.path != "/v1/logs" {
            failures.push(format!("a log record arrived on {:?}, not /v1/logs (F4)", r.path));
        }
    }

    assert!(
        failures.is_empty(),
        "pin 1 failures:\n{}\n\nexported log records:\n{}\n\nstub:\n{}",
        failures.join("\n"),
        describe(&recs),
        stub.summary()
    );
}

/// Pin 2: attribute closure, with an authenticated request as the positive
/// control for `http.route` + `enduser.id`.
fn c7b_pin2_log_attributes_are_route_and_subject_only() {
    const SUBJECT: &str = "c7b-subject-alice";
    const HEADER: &str = "X-C7b-Subject";
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_ACCESS_LOG", "1"),
        ("RESTACT_LOG_FORMAT", "json"),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
    ]);
    let path = "/v1/c7bauth/obj";
    let put = status_of(
        ureq::put(&format!("{}{path}", host.base))
            .header("Content-Type", "application/json")
            .header(HEADER, SUBJECT)
            .send(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&put), "authenticated PUT {path}: {put}");

    let stderr = stderr_when(&host, |t| {
        json_lines(t)
            .iter()
            .any(|j| s(j, "target") == "restact.access" && s(j, "message").contains(SUBJECT))
    });
    let line = json_lines(&stderr)
        .into_iter()
        .find(|j| s(j, "target") == "restact.access" && s(j, "message").contains(SUBJECT))
        .unwrap_or_else(|| panic!("control: the authenticated access line must be on stderr; stderr:\n{stderr}"));
    // Control: the event really does carry the structured fields the
    // closure below must keep off the record.
    let fields = line.get("fields").cloned().unwrap_or_default();
    for f in ["method", "path", "subject", "status"] {
        assert!(fields.get(f).is_some(), "control: the access event carries field {f:?}: {line}");
    }
    let tid = s(&line, "trace_id").to_ascii_lowercase();
    assert!(is_hex32(&tid), "control: the access line carries a real trace id: {line}");

    let got = stub.wait_for(EXPORT_WAIT, |r| {
        log_records(r).iter().any(|l| l.scope == "restact.access" && l.trace_id() == tid)
            && spans(r).iter().any(|sp| span_name(sp) == "http.server" && trace_id(sp) == tid)
    });
    let reqs = stub.requests();
    let recs = log_records(&reqs);
    assert!(
        got,
        "pin 2: the authenticated request's `restact.access` record (traceId {tid}) and its `http.server` \
         span must both be exported within {EXPORT_WAIT:?}.\nlog records:\n{}\nstub:\n{}",
        describe(&recs),
        stub.summary()
    );
    let server_route = spans(&reqs)
        .into_iter()
        .find(|sp| span_name(sp) == "http.server" && trace_id(sp) == tid)
        .and_then(|sp| {
            sp.get("attributes")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .find(|a| a.get("key").and_then(|k| k.as_str()) == Some("http.route"))
                .and_then(|a| a.get("value").and_then(|v| v.get("stringValue")).and_then(|v| v.as_str()))
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("control: the exported http.server span for {tid} carries http.route"));

    let rec = recs.iter().find(|l| l.scope == "restact.access" && l.trace_id() == tid).unwrap();
    let mut failures = Vec::new();
    if rec.attr_str("enduser.id").as_deref() != Some(SUBJECT) {
        failures.push(format!(
            "the authenticated access record must carry enduser.id={SUBJECT:?} (raw, ADR-0100 D4; copied from the \
             ancestor span); got {:?}",
            rec.attr_str("enduser.id")
        ));
    }
    if rec.attr_str("http.route").as_deref() != Some(server_route.as_str()) {
        failures.push(format!(
            "the access record must carry http.route={server_route:?} (the ancestor http.server span's); got {:?}",
            rec.attr_str("http.route")
        ));
    }
    for r in &recs {
        for k in r.attr_keys() {
            if !LOG_ATTR_KEYS.contains(&k.as_str()) {
                failures.push(format!(
                    "record on {:?} carries attribute {k:?} — event fields are never copied (§6-3); only \
                     {LOG_ATTR_KEYS:?} may appear",
                    r.scope
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "pin 2 failures:\n{}\n\nexported log records:\n{}",
        failures.join("\n"),
        describe(&recs)
    );
}

#[test]
fn adr0100_c7b_p2_exfiltration_batch_01() {
    batch!(
        c7b_pin1_sentinel_path_never_leaves_while_records_and_allowlisted_body_do,
        c7b_pin2_log_attributes_are_route_and_subject_only,
    );
}
