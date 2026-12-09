//! ADR-0100 C.8 pin 11 — stderr JSON `trace_id` against the R2 graft, as
//! the orchestrator ruled on the C.8a spike (progress.md, 2026-09-24 18:10):
//!
//! 1. stderr lines written BEFORE the auth decision keep the LOCAL trace id
//!    (they are on the wire already and cannot be rewritten);
//! 2. lines written AFTER it carry the GRAFTED id — the id the request's
//!    spans are exported under (the formatter consults the graft state);
//! 3. ONE correlation event at graft time names both ids (local → remote),
//!    so an operator can join the two halves.
//!
//! Observable used: `RESTACT_LOG_FORMAT=json` + `RESTACT_ACCESS_LOG=1`. The
//! access line is written at response time (after the decision). The
//! correlation event's exact target/message/field names are NOT ruled, so
//! the pin finds it structurally: a JSON line, written for this request,
//! whose raw text carries the inbound trace id AND a different valid 32-hex
//! id (the local one).
//!
//! Half (1), hardened: ordering alone
//! is not enough. The pin requires a line written BEFORE the correlation
//! event (i.e. before the auth decision) whose `trace_id` VALUE is the local
//! id, and requires that same local id to appear in the correlation event —
//! so the operator's join key is proven on both sides. No production event
//! fires inside `http.server` before the auth decision on an accepted
//! request today (re-derived at `3c4185c`, and probed at `RESTACT_LOG=trace`:
//! the access line is the request's only line), so this half REQUIRES C.8 to
//! emit a pre-decision event; the pin runs at `RESTACT_LOG=debug`, so a
//! debug-level event satisfies it.
//!
//! Negative control in the same test: an ANONYMOUS request with an inbound
//! `traceparent` (a link, nothing grafted) emits NO correlation event, and
//! its access line carries its own local exported id, never the inbound one.
//!
//! RED before C.8: the bearer request is not grafted, so its access line
//! carries the local id and no correlation event exists.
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
    base_env, bearer, collect, hex32_runs, is_trace_id, jstr, json_lines, send, spans_linking_to,
    start_host, Tp,
};
use otlp_stub::{span_name, spans, trace_id, OtlpStub};

fn is_access_for(line: &serde_json::Value, frag: &str) -> bool {
    jstr(line, "target") == "restact.access" && jstr(line, "message").contains(frag)
}

/// Wait (bounded) until the host's stderr, from byte `from`, carries a JSON access line for `frag`;
/// returns the end of the last complete line then. The access line is a request's last line (written
/// at response time, after the auth decision), so a window cut here holds all of the request's lines
/// and none of the next one's, whatever the stderr reader thread had picked up when the reply arrived.
fn wait_for_access_line(host: &c7a_host::HostProc, from: usize, frag: &str) -> usize {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let text = host.stderr_text();
        let window = &text[from..];
        if json_lines(window).iter().any(|l| is_access_for(l, frag)) {
            return from + window.rfind('\n').map_or(0, |i| i + 1);
        }
        assert!(std::time::Instant::now() < end, "no access line for {frag:?} within 30 s; stderr window:\n{window}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn c8_pin11_stderr_trace_id_local_before_grafted_after_and_one_correlation_event() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_LOG_FORMAT".into(), "json".into()));
    env.push(("RESTACT_ACCESS_LOG".into(), "1".into()));
    env.push(("RESTACT_LOG".into(), "debug".into()));
    let mut host = start_host(&env);
    let tok = bearer();
    let grafted = Tp::new(11, 1);
    let anon = Tp::new(11, 2);

    let mark_g = host.stderr_text().len();
    let r = send(
        "PUT",
        &format!("{}/v1/c8pineleven/g", host.base),
        &[
            ("Authorization", &format!("Bearer {tok}")),
            ("traceparent", &grafted.header()),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&r.status), "bearer PUT: {} {}", r.status, r.body);
    let mark_a = wait_for_access_line(&host, mark_g, "c8pineleven/g");
    let r = send(
        "GET",
        &format!("{}/v1/c8pineleven/g", host.base),
        &[("traceparent", &anon.header())],
        None,
    );
    assert_eq!(r.status, 200, "anonymous GET: {}", r.body);
    // SIGTERM, then the exit joins the stderr reader at EOF: the text read after it holds every line,
    // including the GET's access line, which the negative control below needs to be there.
    let reqs = collect(&stub, &mut host);
    let stderr = host.stderr_text();

    let g_lines = json_lines(&stderr[mark_g..mark_a]);
    let a_lines = json_lines(&stderr[mark_a..]);
    let mut failures = Vec::new();

    // ── (2) post-decision: the access line carries the grafted id, and that
    //    is the id the request's root is exported under.
    let Some(g_access_idx) = g_lines.iter().position(|l| is_access_for(l, "c8pineleven/g")) else {
        panic!("harness: the bearer PUT's JSON access line is missing; stderr window:\n{}", &stderr[mark_g..mark_a]);
    };
    let g_tid = jstr(&g_lines[g_access_idx], "trace_id").to_string();
    if g_tid != grafted.trace {
        failures.push(format!(
            "(2) the bearer PUT's access line (written after the auth decision) must carry the \
             GRAFTED trace id {}; got {g_tid:?}",
            grafted.trace
        ));
    }
    if !spans(&reqs).iter().any(|s| span_name(s) == "http.server" && trace_id(s) == grafted.trace) {
        failures.push(format!(
            "(2) the access line's trace id must be the EXPORTED id: no `http.server` was exported \
             under {}",
            grafted.trace
        ));
    }

    // ── (3) exactly one correlation line naming the inbound id and at
    //    least one other (local) id; (1) a PRE-decision line carries that
    //    local id's VALUE, and no post-decision line does.
    let corr: Vec<(usize, Vec<String>)> = g_lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let ids = hex32_runs(&l.to_string());
            if !ids.contains(&grafted.trace) {
                return None;
            }
            let locals: Vec<String> = ids.into_iter().filter(|t| *t != grafted.trace && is_trace_id(t)).collect();
            (!locals.is_empty()).then_some((i, locals))
        })
        .collect();
    if corr.len() == 1 {
        let (ci, locals) = &corr[0];
        let ci = *ci;
        if ci > g_access_idx {
            failures.push("(3) the correlation event must be written at graft time, before the access line".into());
        }
        // Fix round 1 (B1): a candidate pre-decision line must
        // be THE production event, not merely any line whose `trace_id`
        // happens to coincide with a local id — an `opentelemetry_sdk`
        // internal diagnostic (e.g. its lazy first-instrument-creation
        // notice) also carries a `trace_id` field and satisfied the OLD,
        // looser filter below by pure ordering/id coincidence. It counts
        // only if ALL hold: target/message equal the production event's
        // declared constants (`restact.graft` / `pre-graft-decision`,
        // `telemetry/facade.rs`'s `TARGET_GRAFT`/`MSG_PRE_GRAFT_DECISION`);
        // its OWN `fields.local_trace_id` equals its own top-level
        // `trace_id`; that same value equals the correlation event's own
        // `fields.local_trace_id`; and it carries no `fields.remote_trace_id`
        // (a post-decision line never has this shape). Any `opentelemetry`-
        // family target never counts, checked explicitly even though the
        // exact-target check above already excludes it.
        let corr_local_field = g_lines[ci]
            .get("fields")
            .and_then(|f| f.get("local_trace_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let is_pre_decision_event = |l: &serde_json::Value| -> bool {
            let target = jstr(l, "target");
            if target.starts_with("opentelemetry") {
                return false;
            }
            if target != "restact.graft" || jstr(l, "message") != "pre-graft-decision" {
                return false;
            }
            let Some(fields) = l.get("fields") else { return false };
            if fields.get("remote_trace_id").is_some() {
                return false;
            }
            let Some(field_local) = fields.get("local_trace_id").and_then(|v| v.as_str()) else {
                return false;
            };
            field_local == jstr(l, "trace_id") && field_local == corr_local_field
        };
        let pre: Vec<&serde_json::Value> = g_lines[..ci].iter().filter(|l| is_pre_decision_event(l)).collect();
        if pre.is_empty() {
            failures.push(format!(
                "(1) a line written BEFORE the auth decision (before the correlation event) must be THE \
                 pre-decision event (target=\"restact.graft\", message=\"pre-graft-decision\"), whose OWN \
                 fields.local_trace_id equals its own trace_id and the correlation event's fields.local_trace_id \
                 ({corr_local_field:?}), and carries no fields.remote_trace_id; lines before the event:\n{}",
                g_lines[..ci].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
            ));
        }
        for l in &g_lines[..ci] {
            if jstr(l, "trace_id") == grafted.trace {
                failures.push(format!("(1) a line written before the graft already carries the GRAFTED id: {l}"));
            }
        }
        for l in &g_lines[ci + 1..] {
            if locals.iter().any(|t| t == jstr(l, "trace_id")) {
                failures.push(format!("(2) a line written after the graft still carries the LOCAL id: {l}"));
            }
        }
    } else {
        failures.push(format!(
            "(3) the grafted request must emit exactly ONE correlation line naming the inbound id {} \
             and its local id; found {}:\n{}",
            grafted.trace,
            corr.len(),
            g_lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
        ));
        failures.push(
            "(1) with no correlation event there is no pre-decision line whose local trace_id the event \
             names"
                .into(),
        );
    }

    // ── negative control: the anonymous request is linked, not grafted.
    let a_corr = a_lines.iter().filter(|l| l.to_string().contains(&anon.trace)).count();
    if a_corr != 0 {
        failures.push(format!(
            "(control) an anonymous request (link only) must emit no line naming the inbound id \
             {}; found {a_corr}",
            anon.trace
        ));
    }
    match a_lines.iter().find(|l| is_access_for(l, "c8pineleven/g")) {
        None => failures.push("(control) harness: the anonymous GET's access line is missing".into()),
        Some(l) => {
            let tid = jstr(l, "trace_id");
            let linked_root = spans_linking_to(&reqs, &anon.trace)
                .into_iter()
                .find(|s| span_name(s) == "http.server")
                .map(|s| trace_id(&s));
            if tid == anon.trace || linked_root.as_deref() != Some(tid) {
                failures.push(format!(
                    "(control) the anonymous GET's access line must carry its own LOCAL exported id \
                     (the root that links to {}); line trace_id={tid:?}, linked root={linked_root:?}",
                    anon.trace
                ));
            }
        }
    }
    assert!(failures.is_empty(), "pin 11 failures:\n{}", failures.join("\n"));
}

/// Fix round 2: every correlation-line text is
/// pinned directly against the pure helper (`telemetry.rs`'s
/// `correlation_text_tests`); this is the ONE live-process check that the
/// "not grafted" wording actually reaches stderr for a real host — the exact
/// case the round-2 review executed by hand and found correct
/// (`OTEL_TRACES_SAMPLER=always_off`: the sampler never records this trace,
/// so `start_root` is never called and the root stays untracked).
#[test]
fn c8_correlation_text_always_off_says_not_grafted() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("OTEL_TRACES_SAMPLER".into(), "always_off".into()));
    env.push(("RESTACT_LOG_FORMAT".into(), "json".into()));
    env.push(("RESTACT_LOG".into(), "debug".into()));
    let mut host = start_host(&env);
    let tok = bearer();
    let tp = Tp::new(12, 1);

    let mark = host.stderr_text().len();
    let r = send(
        "PUT",
        &format!("{}/v1/c8notgrafted/g", host.base),
        &[
            ("Authorization", &format!("Bearer {tok}")),
            ("traceparent", &tp.header()),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"k":"v"}"#),
    );
    assert!((200..300).contains(&r.status), "bearer PUT: {} {}", r.status, r.body);
    // The exit joins the stderr reader at EOF, so the correlation line is in the text if it was written.
    let _ = collect(&stub, &mut host);
    let stderr = host.stderr_text();
    let lines = json_lines(&stderr[mark..]);

    let corr = lines
        .iter()
        .find(|l| jstr(l, "target") == "restact.graft" && jstr(l, "message").contains(&tp.trace));
    let Some(corr) = corr else {
        panic!(
            "no restact.graft line names the inbound trace {} under always_off; stderr window:\n{}",
            tp.trace,
            &stderr[mark..]
        );
    };
    let msg = jstr(corr, "message");
    assert!(
        msg.contains("not grafted") && msg.contains("not tracked"),
        "under always_off (never sampled/recorded, root never tracked) the correlation line must say \
         \"not grafted\"/\"not tracked\" — never \"adopted\"/\"granted\" or \"linked\"; got {msg:?}"
    );
    assert!(
        !msg.contains("adopted") && !msg.to_ascii_lowercase().contains("granted"),
        "must never claim any adoption happened; got {msg:?}"
    );
}
