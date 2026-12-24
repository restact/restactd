//! ADR-0100 C.8 pin 10 — the async continuation (`invoke.rs::start_async`,
//! the `Prefer: respond-async` → 202 path at `invoke.rs:274`, spawned at
//! `:313` and today `.instrument(kickoff_span)`-ed at `:340`) becomes a NEW
//! ROOT that `follows_from` its kickoff: a LINK, never a parent (ruled).
//!
//! Why this is observable: `tracing`'s registry closes a span only after its
//! children close (C.8a c1), so today the 202's `http.server` stays open
//! until the background invocation finishes, and the invocation's spans are
//! exported INSIDE the kickoff trace. Under the ruling, the 202's
//! `http.server` ends at the response, the continuation lives in its own
//! trace, and its root links (local → local) to the kickoff.
//!
//! - 10a: that shape, for a bearer request with no inbound context.
//! - 10b: for a GRAFTED kickoff (bearer + `traceparent`), the continuation's
//!   link is rewritten to the grafted (inbound) trace — C.8a c2/c3's
//!   tombstone rewrite — and still never a parent.
//! - 10c: the local-link sampler rule ("sampled when a LOCAL sampled link is
//!   present at start") restores joint capture below ratio 1: at
//!   `ARG=0.5`, every RECORDED kickoff has a recorded continuation. Under
//!   independent sampling each of the ≥ 10 recorded kickoffs' continuations
//!   would survive with p = 0.5 — the chance a broken sampler passes is
//!   ≤ 0.5^10 ≈ 1e-3 at the non-vacuity floor and ≈ 1e-9 at the expected ~30;
//!   a correct host passes deterministically once ≥ 10 kickoffs are
//!   recorded (P(Binomial(60, 0.5) < 10) ≈ 3e-8).
//!
//! Mutation → RED (plan): parent the continuation → 10a/10b.

#![cfg(feature = "otel")]
use crate::c8_support;
use crate::otlp_stub;

use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use c8_support::{
    attr_int, attr_str, base_env, bearer, collect, deploy_js, deploy_js_with_fuel, dump, end_ns, flags, links,
    parent_span_id, send, span_id, spans_in, start_js_host, Tp, FLAG_HAS_IS_REMOTE, FLAG_IS_REMOTE,
};
use otlp_stub::{span_name, spans, trace_id, OtlpStub, Recorded};

const SPIN_JS: &str = r#"function invoke(i){ var e = Date.now() + 1500; var n = 0; while (Date.now() < e) { n++; } return "spun:" + n; }"#;
/// Fuel for `SPIN_JS`: the loop's own `Date.now()+1500` deadline, not the default 200 M fuel, must end it (the
/// server ceiling is 100 G).
const SPIN_FUEL: u64 = 100_000_000_000;
const QUICK_JS: &str = r#"function invoke(i){ return "quick"; }"#;

fn now_ns() -> u64 {
    u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()).unwrap()
}

/// POST with `Prefer: respond-async`; returns the operation URL and the
/// client-side time the 202 was in hand.
fn kick(base: &str, tok: &str, route: &str, tp: Option<&Tp>) -> (String, u64) {
    let tph = tp.map(Tp::header);
    let mut h: Vec<(&str, &str)> = Vec::new();
    let auth = format!("Bearer {tok}");
    h.push(("Authorization", &auth));
    h.push(("Prefer", "respond-async"));
    if let Some(v) = &tph {
        h.push(("traceparent", v));
    }
    let r = send("POST", &format!("{base}/act/{route}"), &h, Some("x"));
    let at = now_ns();
    assert_eq!(r.status, 202, "harness: `Prefer: respond-async` must answer 202; body: {}", r.body);
    let loc = r.header("location").expect("harness: a 202 carries Location").to_string();
    (loc, at)
}

/// Poll the operation until it is done, then assert its result starts with `expect_prefix`,
/// so a fuel or wall-clock failure names itself instead of surfacing as a span-timing diff.
fn wait_done(base: &str, tok: &str, loc: &str, expect_prefix: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let r = send("GET", &format!("{base}{loc}"), &[("Authorization", &format!("Bearer {tok}"))], None);
        if r.status == 200 && r.body.contains(r#""done":true"#) {
            let v: serde_json::Value = serde_json::from_str(&r.body).expect("harness: operation body is JSON");
            let result = v["result"].as_str().unwrap_or("");
            assert!(
                result.starts_with(expect_prefix),
                "harness: operation {loc} finished without a `{expect_prefix}` result (fuel or wall-clock failure?): {}",
                r.body
            );
            return;
        }
        assert!(Instant::now() < deadline, "harness: operation {loc} did not finish; last: {} {}", r.status, r.body);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The exported `http.server` roots that answered 202.
fn kickoff_roots(reqs: &[Recorded]) -> Vec<serde_json::Value> {
    spans(reqs)
        .into_iter()
        .filter(|s| span_name(s) == "http.server" && attr_int(s, "http.response.status_code") == Some(202))
        .collect()
}

/// The `restact.invoke` spans of `route_fragment`'s verb.
fn invokes_of(reqs: &[Recorded], route_fragment: &str) -> Vec<serde_json::Value> {
    spans(reqs)
        .into_iter()
        .filter(|s| {
            span_name(s) == "restact.invoke"
                && attr_str(s, "restact.verb.route").is_some_and(|r| r.contains(route_fragment))
        })
        .collect()
}

/// The root (no parent) span of trace `tid`, if exported.
fn root_of(reqs: &[Recorded], tid: &str) -> Option<serde_json::Value> {
    spans_in(reqs, tid).into_iter().find(|s| parent_span_id(s).is_empty())
}

/// Shared checks for one kickoff/continuation pair. `link_trace` is the trace
/// the continuation's link must name (the kickoff's exported trace).
fn check_pair(
    reqs: &[Recorded],
    label: &str,
    kickoff: &serde_json::Value,
    link_trace: &str,
    responded_at: u64,
    route_fragment: &str,
    failures: &mut Vec<String>,
) {
    let invs = invokes_of(reqs, route_fragment);
    if invs.len() != 1 {
        failures.push(format!(
            "[{label}] harness: exactly one `restact.invoke` for {route_fragment} must be exported; \
             found {}:\n{}",
            invs.len(),
            dump(&invs)
        ));
        return;
    }
    let inv = &invs[0];
    let k_end = end_ns(kickoff);
    let inv_end = end_ns(inv);
    // The spinning continuation outlives the response by ~1.5 s; `http.server`
    // must end with the response, well before it (and no later than the
    // client had the 202 in hand — the same host clock, plus 250 ms of slack).
    if !(k_end + 500_000_000 < inv_end && k_end <= responded_at + 250_000_000) {
        failures.push(format!(
            "[{label}] the 202's `http.server` must END AT THE RESPONSE: ended at {k_end}, the \
             client had the 202 at {responded_at}, the continuation's invoke ended at {inv_end} \
             (end - response = {} ms; a parent/child continuation holds the kickoff open until \
             its children close, C.8a c1)",
            (i128::from(k_end) - i128::from(responded_at)) / 1_000_000
        ));
    }
    let inv_trace = trace_id(inv);
    if inv_trace == trace_id(kickoff) || inv_trace == link_trace {
        failures.push(format!(
            "[{label}] the continuation must be a NEW ROOT in its own trace — never a child of the \
             kickoff; its invoke is in trace {inv_trace} (kickoff trace {}, link target {link_trace})",
            trace_id(kickoff)
        ));
        return;
    }
    let Some(root) = root_of(reqs, &inv_trace) else {
        failures.push(format!(
            "[{label}] the continuation's trace {inv_trace} has no exported root span:\n{}",
            dump(&spans_in(reqs, &inv_trace))
        ));
        return;
    };
    let target_ids: HashSet<String> = spans_in(reqs, link_trace).iter().map(span_id).collect();
    let ls: Vec<_> = links(&root).into_iter().filter(|l| l.trace == link_trace).collect();
    if ls.len() != 1 {
        failures.push(format!(
            "[{label}] the continuation root must carry exactly ONE link (follows_from) to the \
             kickoff trace {link_trace}; root:\n{}",
            dump(std::slice::from_ref(&root))
        ));
        return;
    }
    if !target_ids.contains(&ls[0].span) {
        failures.push(format!(
            "[{label}] the link's span id {} must be an exported span of the kickoff trace {link_trace}",
            ls[0].span
        ));
    }
    if ls[0].flags & FLAG_IS_REMOTE != 0 || ls[0].flags & FLAG_HAS_IS_REMOTE == 0 {
        failures.push(format!(
            "[{label}] the continuation link is LOCAL → LOCAL (flags 0x100 set, 0x200 clear); flags={:#x}",
            ls[0].flags
        ));
    }
    if flags(&root) & FLAG_IS_REMOTE != 0 {
        failures.push(format!("[{label}] the continuation root has no (remote) parent; flags={:#x}", flags(&root)));
    }
}

fn c8_pin10a_async_continuation_is_a_linked_new_root_and_the_202_ends_at_response() {
    let stub = OtlpStub::start();
    let Some(mut host) = start_js_host(base_env(&stub)) else { return };
    let tok = bearer();
    deploy_js_with_fuel(&host.base, &tok, "c8pinten/{id}:spin", "action", SPIN_FUEL, SPIN_JS);
    let (loc, at) = kick(&host.base, &tok, "c8pinten/a:spin", None);
    wait_done(&host.base, &tok, &loc, "spun:");
    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();
    let ks = kickoff_roots(&reqs);
    assert_eq!(ks.len(), 1, "harness: exactly one 202 `http.server` must be exported:\n{}", dump(&spans(&reqs)));
    let k = &ks[0];
    check_pair(&reqs, "10a", k, &trace_id(k), at, "c8pinten", &mut failures);
    assert!(failures.is_empty(), "pin 10a failures:\n{}", failures.join("\n"));
}

fn c8_pin10b_grafted_kickoff_continuation_links_to_the_grafted_trace() {
    let stub = OtlpStub::start();
    let Some(mut host) = start_js_host(base_env(&stub)) else { return };
    let tok = bearer();
    deploy_js_with_fuel(&host.base, &tok, "c8pintenb/{id}:spin", "action", SPIN_FUEL, SPIN_JS);
    let tp = Tp::new(10, 2);
    let (loc, at) = kick(&host.base, &tok, "c8pintenb/a:spin", Some(&tp));
    wait_done(&host.base, &tok, &loc, "spun:");
    let reqs = collect(&stub, &mut host);
    let mut failures = Vec::new();
    let grafted: Vec<serde_json::Value> =
        kickoff_roots(&reqs).into_iter().filter(|s| trace_id(s) == tp.trace).collect();
    if grafted.len() != 1 {
        failures.push(format!(
            "[10b] the bearer kickoff carrying {} must be grafted: its 202 `http.server` exported \
             under the inbound trace {} with parent {}. 202 roots exported:\n{}",
            tp.header(),
            tp.trace,
            tp.span,
            dump(&kickoff_roots(&reqs))
        ));
    } else {
        if parent_span_id(&grafted[0]) != tp.span {
            failures.push(format!(
                "[10b] the grafted kickoff's parent must be {}; got {:?}",
                tp.span,
                parent_span_id(&grafted[0])
            ));
        }
        // The continuation's link names the GRAFTED trace (tombstone rewrite),
        // never the kickoff's pre-graft local id.
        check_pair(&reqs, "10b", &grafted[0], &tp.trace, at, "c8pintenb", &mut failures);
    }
    assert!(failures.is_empty(), "pin 10b failures:\n{}", failures.join("\n"));
}

fn c8_pin10c_a_recorded_kickoff_always_has_a_recorded_continuation_below_ratio_one() {
    const KICKS: usize = 60;
    const FLOOR: usize = 10;
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("OTEL_TRACES_SAMPLER".into(), "traceidratio".into()));
    env.push(("OTEL_TRACES_SAMPLER_ARG".into(), "0.5".into()));
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    deploy_js(&host.base, &tok, "c8pintenc/{id}:quick", "action", QUICK_JS);
    for i in 0..KICKS {
        let (loc, _) = kick(&host.base, &tok, &format!("c8pintenc/k{i}:quick"), None);
        wait_done(&host.base, &tok, &loc, "quick");
    }
    let reqs = collect(&stub, &mut host);
    let ks = kickoff_roots(&reqs);
    assert!(
        ks.len() >= FLOOR,
        "non-vacuity: at ARG=0.5, at least {FLOOR} of {KICKS} kickoffs must be recorded \
         (P(fewer) ≈ 3e-8); recorded {}",
        ks.len()
    );
    let mut failures = Vec::new();
    for k in &ks {
        let kt = trace_id(k);
        let continued = spans(&reqs)
            .into_iter()
            .any(|s| trace_id(&s) != kt && parent_span_id(&s).is_empty() && links(&s).iter().any(|l| l.trace == kt));
        if !continued {
            failures.push(format!("recorded kickoff trace {kt} has no recorded continuation root linking to it"));
        }
    }
    assert!(
        failures.is_empty(),
        "pin 10c: the local-link sampler rule must record every recorded kickoff's continuation \
         ({} of {} recorded kickoffs lack one):\n{}",
        failures.len(),
        ks.len(),
        failures.join("\n")
    );
}

#[test]
fn adr0100_c8_async_batch_01() {
    batch!(
        c8_pin10a_async_continuation_is_a_linked_new_root_and_the_202_ends_at_response,
        c8_pin10b_grafted_kickoff_continuation_links_to_the_grafted_trace,
        c8_pin10c_a_recorded_kickoff_always_has_a_recorded_continuation_below_ratio_one,
    );
}
