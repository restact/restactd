//! ADR-0100 C.8 pin 1 — D8 (i): the sampling decision is always LOCAL.
//!
//! Ruling (brief C.8, "binding"): the sampler is `TraceIdRatioBased(ARG)`
//! over the HOST-GENERATED trace id (or sampled when a LOCAL, `!is_remote`,
//! sampled link is present at start — pin 10c); any `OTEL_TRACES_SAMPLER`
//! value other than `traceidratio` is a `fatal:` boot refusal.
//!
//! **Pin 1 (statistical).** 2,000 requests, alternating a valid bearer and
//! anonymous, each carrying a `-01` (sampled) `traceparent` whose trace id's
//! low 64 bits are `1` — so `opentelemetry_sdk` 0.33's `TraceIdRatioBased`
//! (`trace/sampler.rs:259`: sample iff `low64 >> 1 < ratio * 2^63`) would
//! sample EVERY one of them if it were ever handed the remote id, and a
//! `ParentBased` sampler would sample every one on the `-01` flag. Under the
//! ruled sampler the remote id never reaches the sampler (anonymous: a link
//! added after start; bearer: a parent grafted at EXPORT, R2), so each
//! request's root is recorded independently with p = 0.01 on its own random
//! id.
//!
//! **The bound, derived.** Recorded roots X ~ Binomial(n = 2000, p = 0.01):
//! mean 20, sd = sqrt(2000 · 0.01 · 0.99) ≈ 4.45. Computed exactly (log-gamma
//! pmf, summed): P(X ≤ 2) = 4.2e-7 and P(X ≥ 47) = 1.59e-7, so the
//! acceptance window [3, 46] fails a CORRECT host with probability
//! 5.8e-7 < 1e-6 — the brief's false-failure ceiling. (Host-generated ids are
//! random, so this is the one pin that cannot be made fully deterministic;
//! the ratio is the thing under test.) Every mutation the plan lists for pin
//! 1 lands far outside it: a `ParentBased` sampler records all 2,000 (the
//! flag is `01`); a sampler fed the remote id records all 2,000 (low bits
//! 1); either leak on ONLY the bearer half still records ≥ 1,000.
//! `AlwaysOn` (today's C.7a sampler, F5) records 2,000 — which is why this pin
//! is RED before C.8.
//!
//! **The sampler set (ADR-0100 D8).** ACCEPTED:
//! `always_on` (ratio 1), `always_off` (ratio 0), `traceidratio` + ARG, and
//! unset (ratio 1.0). REFUSED with a `fatal:` line naming
//! `OTEL_TRACES_SAMPLER`: every `parentbased_*`, `jaeger_remote`, `xray`, and
//! any unknown value (pin 1b). Every refused value is paired, in the same
//! test, with accepted values that boot.
//!
//! **ARG, the no-exporter case, and the boot line.** ARG must
//! parse as a float in [0, 1]; anything else is a `fatal:` naming
//! `OTEL_TRACES_SAMPLER_ARG` (pin 1c, with in-range controls). With NO
//! exporter built (no endpoint, `OTEL_SDK_DISABLED=true`, or a worker) a bad
//! sampler or ARG is NOT refused — the headers rule's shape — and the same
//! value IS refused by an exporting host in the same test (pin 1d). The
//! exporting boot line prints `sampler=<ratio>` in Rust's f64 `Debug` form
//! (`1.0`, `0.01`, `0.0`) — pin 1e.
//!
//! NOTE: the ADR-0100 D8 sampler set keeps C.7a pin 5's
//! `always_off` BOOT valid, but that pin also asserts the `http.server` root
//! is still EXPORTED under `always_off` ("AlwaysOn until C.8"); at ratio 0
//! nothing is recorded, so C.7a pin 5 turns RED under the ruled sampler.
//! This file therefore pins `always_off`'s boot and boot line only, and adds
//! no "always_off records nothing" pin until that conflict is ruled.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c8_sampler::`.

#![cfg(feature = "otel")]
/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::c7a_host;
use crate::c8_support;
use crate::otlp_stub;

use crate::private_tempdir;

use std::time::Duration;

use c7a_host::{fatal_lines, spawn_expect_exit, HostProc};
use c8_support::{base_env, bearer, collect, dump, flags, run_worker, seed_js_verb, start_host, Tp, FLAG_IS_REMOTE};
use otlp_stub::{span_name, spans, trace_id, OtlpStub};

const N: u32 = 2000;
const LO: usize = 3;
const HI: usize = 46;

fn c8_pin1_a_sampled_remote_context_never_raises_the_local_ratio() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("OTEL_TRACES_SAMPLER".into(), "traceidratio".into()));
    env.push(("OTEL_TRACES_SAMPLER_ARG".into(), "0.01".into()));
    let mut host = start_host(&env);
    let tok = bearer();
    let agent = http();
    let mut remote_ids = std::collections::HashSet::new();
    for i in 0..N {
        let tp = Tp::new(1, i);
        remote_ids.insert(tp.trace.clone());
        let mut req = agent.get(&format!("{}/act/c8pinone/o{i}", host.base)).header("traceparent", &tp.header());
        if i % 2 == 0 {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let status = match req.call() {
            Ok(r) => r.status().as_u16(),
            Err(e) => panic!("request {i} failed to get a status: {e}"),
        };
        assert!(status < 500, "request {i} (a GET of an absent object) must not be a server error; got {status}");
    }
    let reqs = collect(&stub, &mut host);
    let all = spans(&reqs);
    // Only the 2,000 data-plane roots: the harness's own `/healthz` polls
    // also mint `http.server` roots before any pin traffic.
    let roots: Vec<&serde_json::Value> = all
        .iter()
        .filter(|s| span_name(s) == "http.server")
        .filter(|s| !c8_support::attr_str(s, "http.route").unwrap_or_default().contains("healthz"))
        .collect();
    let remote_rooted = roots.iter().filter(|s| remote_ids.contains(&trace_id(s))).count();
    let remote_parented = roots.iter().filter(|s| flags(s) & FLAG_IS_REMOTE != 0).count();
    assert!(
        (LO..=HI).contains(&roots.len()),
        "pin 1 (D8 (i)): at OTEL_TRACES_SAMPLER_ARG=0.01, {N} requests carrying a sampled (`-01`) \
         traceparent whose remote trace id ALWAYS passes a naive ratio sampler must record \
         Binomial({N}, 0.01) roots — accepted window [{LO}, {HI}] (false-failure < 1e-6, derivation \
         in this file's header). Recorded {} `http.server` roots ({remote_rooted} under a remote trace \
         id, {remote_parented} with a remote parent). A count near {N} means the remote context \
         reached the sampler (ParentBased, a remote id sampled, or AlwaysOn).\nfirst 10 roots:\n{}",
        roots.len(),
        dump(&roots.iter().take(10).map(|s| (*s).clone()).collect::<Vec<_>>())
    );
}

/// Fatal-boot probe: spawn an exporting host with `extra` and report
/// `(label, stderr, exit status or None if it kept running)`.
fn probe(
    label: String,
    extra: Vec<(&'static str, String)>,
) -> std::thread::JoinHandle<(String, String, Option<std::process::ExitStatus>)> {
    std::thread::spawn(move || {
        let stub = OtlpStub::start();
        let url = stub.base_url();
        let mut env: Vec<(&str, &str)> = vec![("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str())];
        env.extend(extra.iter().map(|(k, v)| (*k, v.as_str())));
        let (stderr, status) = spawn_expect_exit(&env, Duration::from_secs(12));
        (label, stderr, status)
    })
}

/// Collect a refusal verdict: the host must EXIT non-zero with a `fatal:`
/// line naming `var`.
fn expect_refused(
    h: std::thread::JoinHandle<(String, String, Option<std::process::ExitStatus>)>,
    var: &str,
    failures: &mut Vec<String>,
) {
    let (label, stderr, status) = h.join().expect("probe thread");
    let fatal = fatal_lines(&stderr);
    let names_var = fatal.iter().any(|l| l.contains(var));
    match status {
        Some(st) if !st.success() && names_var => {}
        Some(st) => failures.push(format!(
            "{label}: exited ({st}) but without a `fatal:` line naming {var} (or with success); fatal \
             lines: {fatal:?}"
        )),
        None => failures.push(format!(
            "{label}: the host BOOTED (still running after 12 s) — an exporting host must refuse it \
             with a `fatal:` line naming {var}"
        )),
    }
}

/// Boot an exporting host with `extra` (an ACCEPTED value — a refusal fails
/// the test inside `HostProc::start`, with the host's stderr), assert it
/// serves, and return its `telemetry:` boot line(s). The boot line precedes
/// `/healthz` answering.
fn boots_exporting(label: &str, extra: &[(&str, &str)], failures: &mut Vec<String>) -> Vec<String> {
    let stub = OtlpStub::start();
    let url = stub.base_url();
    let mut env: Vec<(&str, &str)> = vec![("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str())];
    env.extend_from_slice(extra);
    let host = HostProc::start(&env);
    if host.get("/healthz") != 200 {
        failures.push(format!("positive control [{label}]: an ACCEPTED value must boot and serve"));
    }
    host.stderr_text().lines().filter(|l| l.starts_with("telemetry:")).map(str::to_string).collect()
}

/// the accepted set boots; every other value refuses, naming the
/// variable.
fn c8_pin1_b_only_always_on_always_off_and_traceidratio_are_accepted() {
    let refused = [
        "parentbased_traceidratio",
        "parentbased_always_on",
        "parentbased_always_off",
        "parentbased_jaeger_remote",
        "jaeger_remote",
        "xray",
        "c8-not-a-sampler",
        "AlwaysOn",
    ];
    let handles: Vec<_> = refused
        .iter()
        .map(|v| probe(format!("OTEL_TRACES_SAMPLER={v}"), vec![("OTEL_TRACES_SAMPLER", (*v).to_string())]))
        .collect();
    let mut failures = Vec::new();
    // Positive controls: the refusal must be about the VALUE, not the
    // variable's presence.
    for (label, extra) in [
        ("unset", vec![]),
        ("always_on", vec![("OTEL_TRACES_SAMPLER", "always_on")]),
        ("always_off", vec![("OTEL_TRACES_SAMPLER", "always_off")]),
        ("traceidratio + ARG=0.5", vec![("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", "0.5")]),
    ] {
        boots_exporting(label, &extra, &mut failures);
    }
    for h in handles {
        expect_refused(h, "OTEL_TRACES_SAMPLER", &mut failures);
    }
    assert!(failures.is_empty(), "pin 1b failures:\n{}", failures.join("\n"));
}

/// `OTEL_TRACES_SAMPLER_ARG` parses as a float in [0, 1], or the
/// exporting host refuses to boot naming the variable. Controls: the
/// in-range boundaries and an interior value boot.
fn c8_pin1_c_sampler_arg_outside_zero_one_or_unparseable_is_fatal() {
    let refused = ["1.5", "-0.1", "1.0000001", "abc", "0.5x", "NaN", "inf", "-inf"];
    let handles: Vec<_> = refused
        .iter()
        .map(|a| {
            probe(
                format!("traceidratio + OTEL_TRACES_SAMPLER_ARG={a}"),
                vec![
                    ("OTEL_TRACES_SAMPLER", "traceidratio".to_string()),
                    ("OTEL_TRACES_SAMPLER_ARG", (*a).to_string()),
                ],
            )
        })
        .collect();
    let mut failures = Vec::new();
    for a in ["0", "1", "0.0", "1.0", "0.25"] {
        boots_exporting(
            &format!("traceidratio + ARG={a}"),
            &[("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", a)],
            &mut failures,
        );
    }
    for h in handles {
        expect_refused(h, "OTEL_TRACES_SAMPLER_ARG", &mut failures);
    }
    assert!(failures.is_empty(), "pin 1c failures:\n{}", failures.join("\n"));
}

/// only an EXPORTING host refuses. No endpoint, or
/// `OTEL_SDK_DISABLED=true`, or a `RESTACT_WORKER` child → a bad sampler and
/// a bad ARG are not refused (the headers rule's shape). Positive control in
/// the same test: the same values ARE refused by an exporting host.
fn c8_pin1_d_a_bad_sampler_is_not_refused_when_no_exporter_is_built() {
    const BAD: [(&str, &str); 2] =
        [("OTEL_TRACES_SAMPLER", "parentbased_always_on"), ("OTEL_TRACES_SAMPLER_ARG", "1.5")];
    let bad_sampler =
        probe("exporting + bad sampler".into(), vec![("OTEL_TRACES_SAMPLER", "parentbased_always_on".into())]);
    let bad_arg = probe(
        "exporting + bad ARG".into(),
        vec![("OTEL_TRACES_SAMPLER", "traceidratio".into()), ("OTEL_TRACES_SAMPLER_ARG", "1.5".into())],
    );
    let mut failures = Vec::new();

    // (a) no endpoint, (b) endpoint + OTEL_SDK_DISABLED=true.
    for (label, env) in [
        ("no endpoint + bad sampler", vec![BAD[0]]),
        ("no endpoint + traceidratio + bad ARG", vec![("OTEL_TRACES_SAMPLER", "traceidratio"), BAD[1]]),
        (
            "OTEL_SDK_DISABLED=true + bad sampler",
            vec![("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9"), ("OTEL_SDK_DISABLED", "true"), BAD[0]],
        ),
        (
            "OTEL_SDK_DISABLED=true + bad ARG",
            vec![
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9"),
                ("OTEL_SDK_DISABLED", "true"),
                ("OTEL_TRACES_SAMPLER", "traceidratio"),
                BAD[1],
            ],
        ),
    ] {
        let (stderr, status) = spawn_expect_exit(&env, Duration::from_secs(6));
        if let Some(st) = status {
            failures.push(format!(
                "[{label}] no exporter is built, so the value must NOT be refused; the host exited ({st}); \
                 fatal lines: {:?}",
                fatal_lines(&stderr)
            ));
        }
    }

    // (c) a worker, driven directly with an endpoint AND the bad values in
    // its own environment: it builds no exporter (D2), so it must run the
    // verb and exit 0.
    let data = private_tempdir::private_tempdir();
    if seed_js_verb(data.path(), "c8samp/{id}:hi", "action", r#"function invoke(i){ return "hi"; }"#).is_some() {
        let stub = OtlpStub::start();
        let url = stub.base_url();
        for (label, extra) in [
            ("worker + bad sampler", vec![BAD[0]]),
            ("worker + traceidratio + bad ARG", vec![("OTEL_TRACES_SAMPLER", "traceidratio"), BAD[1]]),
        ] {
            let mut env = vec![("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str())];
            env.extend(extra);
            let run = run_worker(data.path(), &env, "c8samp/w:hi", "");
            if !(run.status.success() && run.ok()) || !fatal_lines(&run.stderr).is_empty() {
                failures.push(format!(
                    "[{label}] a worker builds no exporter, so the value must NOT be refused: it must run \
                     the verb and exit 0; status={:?} stdout={:?} fatal lines: {:?}",
                    run.status,
                    run.stdout,
                    fatal_lines(&run.stderr)
                ));
            }
        }
    }

    expect_refused(bad_sampler, "OTEL_TRACES_SAMPLER", &mut failures);
    expect_refused(bad_arg, "OTEL_TRACES_SAMPLER_ARG", &mut failures);
    assert!(failures.is_empty(), "pin 1d failures:\n{}", failures.join("\n"));
}

/// the exporting boot line prints the EFFECTIVE ratio as
/// `sampler=<f64 Debug>`.
fn c8_pin1_e_boot_line_prints_the_effective_ratio_in_f64_debug_form() {
    let mut failures = Vec::new();
    for (label, extra, want) in [
        ("unset", vec![], "1.0"),
        ("always_on", vec![("OTEL_TRACES_SAMPLER", "always_on")], "1.0"),
        ("always_off", vec![("OTEL_TRACES_SAMPLER", "always_off")], "0.0"),
        (
            "traceidratio 0.01",
            vec![("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", "0.01")],
            "0.01",
        ),
        ("traceidratio 0", vec![("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", "0")], "0.0"),
        ("traceidratio 1", vec![("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", "1")], "1.0"),
        (
            "traceidratio 0.25",
            vec![("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", "0.25")],
            "0.25",
        ),
    ] {
        let lines = boots_exporting(label, &extra, &mut failures);
        let got: Vec<&str> =
            lines.iter().filter_map(|l| l.split_whitespace().find_map(|w| w.strip_prefix("sampler="))).collect();
        if got != vec![want] {
            failures.push(format!(
                "[{label}] the boot line must carry exactly `sampler={want}`; telemetry lines: {lines:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "pin 1e failures:\n{}", failures.join("\n"));
}

#[test]
fn adr0100_c8_sampler_batch_01() {
    batch!(
        c8_pin1_a_sampled_remote_context_never_raises_the_local_ratio,
        c8_pin1_b_only_always_on_always_off_and_traceidratio_are_accepted,
        c8_pin1_c_sampler_arg_outside_zero_one_or_unparseable_is_fatal,
        c8_pin1_d_a_bad_sampler_is_not_refused_when_no_exporter_is_built,
    );
}

#[test]
fn adr0100_c8_sampler_batch_02() {
    batch!(c8_pin1_e_boot_line_prints_the_effective_ratio_in_f64_debug_form,);
}
