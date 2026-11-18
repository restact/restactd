//! ADR-0100 C.8 — the R2 bounds MUST-ADD (C.8a verdict):
//! the graft buffer is bounded per root (C.8a
//! proposed `max_items` = 256 spans+logs), by a GLOBAL item budget (proposed
//! 64k), by an age sweep for roots that never end, and it is sharded. On
//! overflow it "degrades to an unmodified flush + the link fallback + a
//! counted drop, and never grows".
//!
//! What this file pins, process-level, with NO test-only knob exposed: a
//! bearer request carrying an inbound `traceparent` whose own span count
//! far exceeds any per-root budget (a verb that writes `WRITES` foreign
//! objects — each `obj.setAt` mints `restact.policy` + `restact.store.op`
//! spans; measured below) must
//! - still export its spans (nothing silently lost beyond the SDK's own
//!   batch limits),
//! - export them UNMODIFIED in ONE local trace — never a split trace with
//!   some spans under the inbound id and some under the local id,
//! - carry the inbound context as a LINK on its root (the fallback), with
//!   `restact.trace.parent_source="local"` and no parent.
//!
//! Positive control in the same host: a small bearer request is grafted.
//!
//! Assumption stated for the implementer: the per-root item budget is
//! < `WRITES` (C.8a proposed 256). If the implementation picks a larger
//! per-root budget, this fixture must grow with it — say so in the report
//! rather than weakening the pin.
//!
//! NOT pinned here (no observable without a knob, and none was exposed):
//! the global budget, the age sweep (a root that never ends — e.g. a grafted
//! SSE stream's `http.server` — is the live case), the lock sharding, and
//! the drop COUNTER's name (not ruled; C.9 owns metric names).
//!
//! RED before C.8: the small control request is not grafted.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c8_support.rs"]
mod c8_support;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use c8_support::{
    attr_str, base_env, bearer, collect, deploy_js_with_wall_ms, dump, links, parent_span_id, send,
    spans_in, spans_linking_to, start_js_host_fast, Tp,
};
use otlp_stub::{span_name, spans, trace_id, OtlpStub};

/// Foreign writes in the overflowing request. Far above C.8a's proposed
/// per-root budget (256), and small enough that the resulting span count
/// stays under the SDK batch processor's default queue (2,048), so every
/// span can reach the stub.
const WRITES: usize = 400;

#[test]
fn c8_r2_bounds_per_root_overflow_degrades_to_an_unmodified_local_flush_plus_link() {
    let stub = OtlpStub::start();
    // 400 durable writes: tmpfs keeps disk fsync latency out of the 30 s verb wall (restact#1669).
    let Some(mut host) = start_js_host_fast(base_env(&stub)) else { return };
    let tok = bearer();
    // Orchestrator ask (2026-09-29, hosted CI red on #157/bb31f21): an
    // UNSPECIFIED `wall_ms` gets `Limits::default()`'s 2 s budget, which a
    // 400-synchronous-write verb has no margin against under shared-box/CI
    // load -- measured: even a PLAIN 400-write loop with NO tracing at all
    // ranged 435 ms-2.3 s across 12 interleaved rounds on this contended box
    // (`deploy_js_with_wall_ms`'s doc comment carries the numbers); the
    // graft/otel path's OWN added cost was noise-dominated at that load,
    // never the dominant driver. Fix: grant this verb the full 30 s ceiling
    // explicitly (`DEFAULT_MAX_VERB_WALL_MS`) -- a harness headroom fix; the
    // overflow assertion below is unchanged.
    deploy_js_with_wall_ms(
        &host.base,
        &tok,
        "c8bounds/{id}:many",
        "action",
        30_000,
        &format!(r#"function invoke(i){{ for (var n = 0; n < {WRITES}; n++) {{ obj.setAt("c8boundsobj/o" + n, "k", "v"); }} return "wrote"; }}"#),
    );
    let small = Tp::new(12, 1);
    let big = Tp::new(12, 2);
    let r = send(
        "PUT",
        &format!("{}/v1/c8bounds/small", host.base),
        &[("Authorization", &format!("Bearer {tok}")), ("traceparent", &small.header()), ("Content-Type", "application/json")],
        Some(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&r.status), "control PUT: {} {}", r.status, r.body);
    let r = send(
        "POST",
        &format!("{}/v1/c8bounds/a:many", host.base),
        &[("Authorization", &format!("Bearer {tok}")), ("traceparent", &big.header())],
        Some(""),
    );
    assert_eq!(r.status, 200, "harness: the many-writes verb must succeed; body: {}", r.body);
    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();

    // Harness non-vacuity: the over-budget request really minted more spans
    // than any per-root budget C.8a proposed — measured as the largest
    // exported trace, whichever id it ended up under.
    let mut sizes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for s in spans(&reqs) {
        *sizes.entry(trace_id(&s)).or_default() += 1;
    }
    let biggest = sizes.values().copied().max().unwrap_or(0);
    assert!(
        biggest >= WRITES,
        "harness: the {WRITES}-write verb must mint ≥ {WRITES} spans in one request (else it does \
         not overflow a 256-item per-root budget); the largest exported trace holds {biggest}"
    );

    // Positive control: a small request IS grafted.
    let small_roots: Vec<serde_json::Value> =
        spans_in(&reqs, &small.trace).into_iter().filter(|s| span_name(s) == "http.server").collect();
    if small_roots.len() != 1 || parent_span_id(&small_roots[0]) != small.span {
        failures.push(format!(
            "positive control: a small bearer request carrying {} must be GRAFTED (root exported \
             under the inbound trace, parent {}); found:\n{}",
            small.header(),
            small.span,
            dump(&small_roots)
        ));
    }

    // The overflowing request.
    let in_remote = spans_in(&reqs, &big.trace);
    if !in_remote.is_empty() {
        failures.push(format!(
            "overflow: NO span of the over-budget request may be exported under the inbound trace \
             (unmodified flush, never a partial graft / split trace); {} were, e.g.:\n{}",
            in_remote.len(),
            dump(&in_remote.iter().take(5).cloned().collect::<Vec<_>>())
        ));
    }
    let roots: Vec<serde_json::Value> = spans_linking_to(&reqs, &big.trace)
        .into_iter()
        .filter(|s| span_name(s) == "http.server")
        .collect();
    if roots.len() == 1 {
        let root = &roots[0];
        let local = trace_id(root);
        if !parent_span_id(root).is_empty() {
            failures.push(format!("overflow: the root keeps NO parent; got {:?}", parent_span_id(root)));
        }
        if attr_str(root, "restact.trace.parent_source").as_deref() != Some("local") {
            failures.push(format!(
                "overflow: the root carries restact.trace.parent_source=\"local\"; got {:?}",
                attr_str(root, "restact.trace.parent_source")
            ));
        }
        let l = links(root).into_iter().find(|l| l.trace == big.trace).unwrap();
        if l.span != big.span {
            failures.push(format!("overflow: the fallback link's span id must be {}; got {}", big.span, l.span));
        }
        let local_spans = spans_in(&reqs, &local);
        if local_spans.len() < WRITES {
            failures.push(format!(
                "overflow: the over-budget request's spans must still be exported (flushed \
                 unmodified); only {} of ≥ {WRITES} reached the stub in its local trace {local}",
                local_spans.len()
            ));
        }
    } else {
        failures.push(format!(
            "overflow: the over-budget request's `http.server` must fall back to ONE link to the \
             inbound context {}; found {} such root(s). All http.server roots:\n{}",
            big.header(),
            roots.len(),
            dump(&spans(&reqs).into_iter().filter(|s| span_name(s) == "http.server").collect::<Vec<_>>())
        ));
    }
    assert!(failures.is_empty(), "R2 bounds failures:\n{}", failures.join("\n"));
}
