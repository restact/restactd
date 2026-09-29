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
//! **Fatal pin.** Every other `OTEL_TRACES_SAMPLER` value refuses to boot
//! with a `fatal:` line naming the variable; positive controls in the same
//! test boot with `traceidratio` and with the variable unset.
//! NOTE for the orchestrator: `always_off` is in the refused set by the
//! ruling's own words ("any other value → fatal:"), which contradicts C.7a
//! pin 5 (`adr0100_c7a_span_export.rs::c7a_pin5_env_sampler_always_off_still_exports_the_root`,
//! which boots with `always_off` and expects export). C.8's implementation
//! turns that C.7a pin RED; it needs a ruled edit in the same change.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restact-host --features otel
//! --test adr0100_c8_sampler`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c8_support.rs"]
mod c8_support;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use std::time::Duration;

use c7a_host::{fatal_lines, spawn_expect_exit, HostProc};
use c8_support::{base_env, bearer, collect, dump, flags, start_host, Tp, FLAG_IS_REMOTE};
use otlp_stub::{span_name, spans, trace_id, OtlpStub};

const N: u32 = 2000;
const LO: usize = 3;
const HI: usize = 46;

#[test]
fn c8_pin1_a_sampled_remote_context_never_raises_the_local_ratio() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("OTEL_TRACES_SAMPLER".into(), "traceidratio".into()));
    env.push(("OTEL_TRACES_SAMPLER_ARG".into(), "0.01".into()));
    let mut host = start_host(&env);
    let tok = bearer();
    let agent = ureq::AgentBuilder::new().build();
    let mut remote_ids = std::collections::HashSet::new();
    for i in 0..N {
        let tp = Tp::new(1, i);
        remote_ids.insert(tp.trace.clone());
        let mut req = agent
            .get(&format!("{}/v1/c8pinone/o{i}", host.base))
            .set("traceparent", &tp.header());
        if i % 2 == 0 {
            req = req.set("Authorization", &format!("Bearer {tok}"));
        }
        let status = match req.call() {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(c, _)) => c,
            Err(e) => panic!("request {i} failed to get a status: {e}"),
        };
        assert!(
            status < 500,
            "request {i} (a GET of an absent object) must not be a server error; got {status}"
        );
    }
    let reqs = collect(&stub, &mut host);
    let all = spans(&reqs);
    // Only the 2,000 data-plane roots: the harness's own `/healthz` polls
    // also mint `http.server` roots before any pin traffic.
    let roots: Vec<&serde_json::Value> = all
        .iter()
        .filter(|s| span_name(s) == "http.server")
        .filter(|s| {
            !c8_support::attr_str(s, "http.route")
                .unwrap_or_default()
                .contains("healthz")
        })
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

/// The ruled sampler set is exactly `traceidratio` (or unset); every other
/// `OTEL_TRACES_SAMPLER` value refuses to boot, naming the variable.
/// Positive controls: both admitted spellings boot and serve.
#[test]
fn c8_pin1_b_any_sampler_other_than_traceidratio_is_fatal() {
    // Positive controls first: the refusal must be about the VALUE, not the
    // variable's presence.
    for (label, extra) in [
        ("traceidratio + ARG=0.5", vec![("OTEL_TRACES_SAMPLER", "traceidratio"), ("OTEL_TRACES_SAMPLER_ARG", "0.5")]),
        ("unset", vec![]),
    ] {
        let stub = OtlpStub::start();
        let url = stub.base_url();
        let mut env = vec![("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str())];
        env.extend(extra);
        let host = HostProc::start(&env);
        assert_eq!(host.get("/healthz"), 200, "positive control [{label}]: the host must boot and serve");
    }

    let refused = [
        "parentbased_traceidratio",
        "parentbased_always_on",
        "parentbased_always_off",
        "always_on",
        "always_off",
        "jaeger_remote",
        "c8-not-a-sampler",
    ];
    let handles: Vec<_> = refused
        .iter()
        .map(|v| {
            let v = (*v).to_string();
            std::thread::spawn(move || {
                let stub = OtlpStub::start();
                let url = stub.base_url();
                let (stderr, status) = spawn_expect_exit(
                    &[("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str()), ("OTEL_TRACES_SAMPLER", v.as_str())],
                    Duration::from_secs(12),
                );
                (v, stderr, status)
            })
        })
        .collect();
    let mut failures = Vec::new();
    for h in handles {
        let (v, stderr, status) = h.join().expect("sampler probe thread");
        let fatal = fatal_lines(&stderr);
        let names_var = fatal.iter().any(|l| l.contains("OTEL_TRACES_SAMPLER"));
        match status {
            Some(st) if !st.success() && names_var => {}
            Some(st) => failures.push(format!(
                "OTEL_TRACES_SAMPLER={v}: exited ({st}) but without a `fatal:` line naming \
                 OTEL_TRACES_SAMPLER (or with success); fatal lines: {fatal:?}"
            )),
            None => failures.push(format!(
                "OTEL_TRACES_SAMPLER={v}: the host BOOTED (still running after 12 s) — the ruled \
                 sampler set is `traceidratio` only; any other value must be a `fatal:` refusal"
            )),
        }
    }
    assert!(failures.is_empty(), "pin 1b failures:\n{}", failures.join("\n"));
}
