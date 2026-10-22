//! ADR-0100 C.8 pin 9b (orchestrator ruling 6, 2026-09-28): a malformed or
//! all-zero `TRACEPARENT` in a WORKER's environment is IGNORED — the worker
//! starts a fresh local trace id, prints no error, and exits 0.
//!
//! The worker is driven directly (the real binary, `RESTACT_WORKER=1`, a real
//! `WireRequest` on stdin — the C.7a D2 (iii) pattern), because a
//! `RESTACT_ISOLATION=process` parent always sets a well-formed carrier: the
//! only way a bad value reaches a worker is an environment the parent did not
//! write, which is exactly what this pin feeds it.
//!
//! What "fresh local id" is observed as: the `trace_id` of the worker's own
//! JSON stderr line for the verb's guest `log()` call (D9 stderr correlation).
//! It must be a valid (32 lowercase hex, non-zero) id, different from every
//! 32-hex run inside the bad value, and different in every run.
//!
//! What "prints no error" is observed as, against an in-test baseline (the
//! SAME worker run with a WELL-FORMED `TRACEPARENT`): no stderr line mentions
//! `traceparent` in any case, no JSON line is at WARN or ERROR, and no
//! non-JSON line appears that the baseline run did not also print (the
//! wasmtime pooling-allocator notice is printed by both).
//!
//! Positive control in the same test: the well-formed `TRACEPARENT` IS used
//! — the baseline worker's line carries its trace id (D9; the inherited
//! context of pin 9's `outbound_traceparent`).
//!
//! RED before C.8: every worker JSON line carries `trace_id: ""` (a worker
//! has no trace layer), so both the control and the "fresh local id" half
//! fail; the exit-0 and no-error halves hold today and are mutation-checked
//! (state-C8.md records the mutations).
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c8_support.rs"]
mod c8_support;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::collections::BTreeSet;

use c8_support::{hex32_runs, is_trace_id, jstr, json_lines, run_worker, seed_js_verb, Tp, WorkerRun};

const LOG_JS: &str = r#"function invoke(i){ log("c8wenv-" + i); return "ok"; }"#;

/// The `trace_id` of the guest-log line for `tag`, if that line exists.
fn marker_tid(run: &WorkerRun, tag: &str) -> Option<String> {
    json_lines(&run.stderr)
        .into_iter()
        .find(|l| l.to_string().contains(&format!("c8wenv-{tag}")))
        .map(|l| jstr(&l, "trace_id").to_string())
}

fn raw_lines(stderr: &str) -> BTreeSet<String> {
    stderr
        .lines()
        .filter(|l| serde_json::from_str::<serde_json::Value>(l).map(|v| !v.is_object()).unwrap_or(true))
        .map(str::to_string)
        .collect()
}

#[test]
fn c8_pin9b_malformed_or_zero_worker_traceparent_is_ignored() {
    let data = private_tempdir::private_tempdir();
    if seed_js_verb(data.path(), "c8wenv/{id}:log", "action", LOG_JS).is_none() {
        return;
    }
    let json = ("RESTACT_LOG_FORMAT", "json");
    let mut failures = Vec::new();

    // Baseline + positive control: a well-formed carrier is used.
    let good = Tp::new(13, 1);
    let good_hdr = good.header();
    let base = run_worker(data.path(), &[json, ("TRACEPARENT", good_hdr.as_str())], "c8wenv/w0:log", "good");
    assert!(
        base.status.success() && base.ok(),
        "harness: the baseline worker must run the verb; status={:?} stdout={:?} stderr:\n{}",
        base.status,
        base.stdout,
        base.stderr
    );
    match marker_tid(&base, "good") {
        None => panic!("harness: the baseline worker's guest-log JSON line is missing; stderr:\n{}", base.stderr),
        Some(t) if t != good.trace => failures.push(format!(
            "control: a WELL-FORMED TRACEPARENT {good_hdr} in the worker's env must be its trace \
             context — the guest line's trace_id must be {}; got {t:?}",
            good.trace
        )),
        Some(_) => {}
    }
    let base_raw = raw_lines(&base.stderr);

    let zeros32 = "0".repeat(32);
    let zeros16 = "0".repeat(16);
    let t = |n: u32| Tp::new(13, n);
    let cases: Vec<(&str, String)> = vec![
        ("all-zero trace id", format!("00-{zeros32}-{}-01", t(2).span)),
        ("all-zero span id", format!("00-{}-{zeros16}-01", t(3).trace)),
        ("all-zero both", format!("00-{zeros32}-{zeros16}-01")),
        ("version ff", format!("ff-{}-{}-01", t(4).trace, t(4).span)),
        ("version 01", format!("01-{}-{}-01", t(5).trace, t(5).span)),
        ("uppercase hex", format!("00-{}-{}-01", t(6).trace.to_uppercase(), t(6).span)),
        ("missing flags", format!("00-{}-{}", t(7).trace, t(7).span)),
        ("short trace id", format!("00-{}-{}-01", &t(8).trace[..31], t(8).span)),
        ("garbage", "c8-not-a-traceparent".to_string()),
    ];
    let mut seen_ids = BTreeSet::new();
    for (n, (label, value)) in cases.iter().enumerate() {
        let tag = format!("bad{n}");
        let run = run_worker(
            data.path(),
            &[json, ("TRACEPARENT", value.as_str())],
            &format!("c8wenv/w{}:log", n + 1),
            &tag,
        );
        if !run.status.success() {
            failures.push(format!("[{label}] TRACEPARENT={value:?}: the worker must exit 0; got {:?}", run.status));
        }
        if !run.ok() {
            failures.push(format!(
                "[{label}] TRACEPARENT={value:?}: the worker must still run the verb (WireResponse ok); \
                 stdout={:?}",
                run.stdout
            ));
        }
        for l in run.stderr.lines() {
            if l.to_ascii_lowercase().contains("traceparent") {
                failures.push(format!("[{label}] the worker printed a line about TRACEPARENT (must be silent): {l}"));
            }
        }
        for l in json_lines(&run.stderr) {
            let level = jstr(&l, "level").to_ascii_uppercase();
            if level == "WARN" || level == "ERROR" {
                failures.push(format!("[{label}] the worker printed a {level} line: {l}"));
            }
        }
        for l in raw_lines(&run.stderr).difference(&base_raw) {
            failures.push(format!(
                "[{label}] the worker printed a non-JSON line the well-formed baseline did not: {l}"
            ));
        }
        match marker_tid(&run, &tag) {
            None => failures.push(format!(
                "[{label}] harness/behaviour: no guest-log JSON line for this run; stderr:\n{}",
                run.stderr
            )),
            Some(tid) => {
                let embedded = hex32_runs(value);
                let lower = tid.chars().all(|c| !c.is_ascii_uppercase());
                if !is_trace_id(&tid) || !lower || embedded.contains(&tid) || tid == zeros32 {
                    failures.push(format!(
                        "[{label}] TRACEPARENT={value:?} must be IGNORED: the worker's line must carry a \
                         FRESH local trace id (32 lowercase hex, non-zero, not taken from the bad value); \
                         got {tid:?}"
                    ));
                } else if tid == good.trace || !seen_ids.insert(tid.clone()) {
                    failures.push(format!(
                        "[{label}] the fresh id {tid} repeats an earlier run's id — each worker run must mint \
                         its own"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "pin 9b failures:\n{}", failures.join("\n"));
}
