//! ADR-0100 C.9 pin 3 — the D5 table IS the budget: every instrument's
//! name, type and label keys equal its D5 row, and every key is admitted by
//! D4 (it admits D5's low-cardinality label keys, never identifiers).
//!
//! - **3a (the record).** Every label key D5 uses (`support/c9_d5.rs`'s
//!   transcription) has a D4 allowlist row whose Signals column names
//!   `metric`. Negative control, same test: `enduser.id`'s row exists and
//!   does NOT name `metric` ("Never on a metric"); positive control:
//!   `restact.verb.route`'s row exists and names `metric` already.
//! - **3b (the wire).** The REAL host (`--features otel`) against the stub
//!   OTLP receiver, driven through a request mix (deploy, invoke with a guest
//!   `publish`, object PUT/GET, authenticated traffic), then SIGTERM (the
//!   bounded shutdown flushes the cumulative export). Every exported
//!   `restact.*` / `http.server.*` metric must be a D5 row, with that row's
//!   type (histogram / counter / up-down counter / gauge); every data point's
//!   keys must be a subset of the row's keys and include the row's required
//!   keys; and the instruments this mix necessarily drives must all be
//!   present (so "no violation" is never "nothing exported").
//!
//! RED at C.9 start: 3a — the §6-5 keys (topic class, lifecycle op/outcome,
//! store/schedule outcome, egress status class/direction, LLM
//! provider/outcome/direction, guest-log reason) are not D4 rows, and
//! `restact.isolation` / `restact.policy.*` rows do not name `metric`; 3b —
//! no D5 instrument exists, so none of the required instruments is exported.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_c9_table::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::c9_d5;
use crate::c9_host;
use crate::otlp_stub;

use std::collections::BTreeMap;

use c7a_host::{require_js_runner, HostProc};
use c9_host::{call, deploy_js, stop_and_collect, HEADER};
use otlp_stub::{describe_points, OtlpStub};

/// D4's attribute table: backticked key → that row's Signals cell.
fn d4_rows() -> BTreeMap<String, String> {
    let adr =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../spec/decisions/0100-observability-tracing-otlp.md");
    let text = std::fs::read_to_string(&adr).expect("read ADR-0100");
    let start = text.find("### D4 ").expect("ADR-0100 has a D4 heading");
    let end = start + text[start..].find("### D5 ").expect("ADR-0100 has a D5 heading");
    let mut rows = BTreeMap::new();
    for line in text[start..end].lines() {
        let line = line.trim();
        if !line.starts_with("| `") {
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() < 3 {
            continue;
        }
        // Column 1 holds one or more backticked keys; column 3 is Signals.
        for (i, part) in cells[0].split('`').enumerate() {
            if i % 2 == 1 && !part.is_empty() {
                rows.insert(part.to_string(), cells[2].to_string());
            }
        }
    }
    rows
}

fn names_metric(signals: &str) -> bool {
    signals.to_ascii_lowercase().contains("metric")
}

/// 3a: every D5 label key is a D4 row admitted on the metric signal.
fn c9_pin3a_every_d5_label_key_is_admitted_by_amended_d4() {
    let rows = d4_rows();
    // Controls: the parser reads the real table.
    let route = rows.get("restact.verb.route").expect("control: D4 has a `restact.verb.route` row");
    assert!(names_metric(route), "control: `restact.verb.route` already names metric (via D5's view): {route}");
    let subject = rows.get("enduser.id").expect("control: D4 has an `enduser.id` row");
    assert!(!names_metric(subject), "negative control: `enduser.id` is never a metric label: {subject}");

    let mut failures = Vec::new();
    for key in c9_d5::all_keys() {
        match rows.get(key) {
            None => failures.push(format!("D5 label key `{key}` has no D4 allowlist row (§6-5 amendment owed)")),
            Some(sig) if !names_metric(sig) => failures.push(format!(
                "D4's `{key}` row does not admit the metric signal (Signals: {sig:?}); §6-5 admits D5's label keys"
            )),
            Some(_) => {}
        }
    }
    for key in c9_d5::FORBIDDEN_KEYS {
        if let Some(sig) = rows.get(*key) {
            if names_metric(sig) && !sig.to_ascii_lowercase().contains("never on a metric") {
                failures.push(format!("identifier key `{key}` must never be admitted on a metric; D4 says {sig:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "pin 3a failures:\n{}", failures.join("\n"));
}

/// The fixture verb: one guest `publish` (the `events.rs` ring), then ok.
const PUBLISH_JS: &str = r#"function invoke(i){ publish("c9ws/w1", "invalidate", "{}"); return "ok"; }"#;

/// Instruments this mix necessarily drives.
const REQUIRED_PRESENT: &[&str] = &[
    "http.server.request.duration",
    "http.server.active_requests",
    "restact.invoke.duration",
    "restact.invoke.fuel",
    "restact.invoke.inflight",
    "restact.store.op.duration",
    "restact.events.published",
    "restact.verb.lifecycle",
    "restact.auth.decisions",
    "restact.policy.decisions",
];

/// 3b: every exported instrument matches its D5 row on the wire.
fn c9_pin3b_exported_instruments_match_their_d5_rows() {
    let Some(runner) = require_js_runner() else { return };
    let runner_s = runner.to_str().expect("utf8 runner path").to_string();
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[
        ("RESTACT_OBJECT_BINDING", "implicit"), // auth host defaults to strict (restact#282); this pin tests metrics, not binding
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_JS_RUNNER_WASM", &runner_s),
    ]);
    let who = Some("c9-table-user");
    assert_eq!(deploy_js(&host, who, "c9ws/{id}:touch", "action", PUBLISH_JS), 201, "deploy fixture verb");
    let topic = call(&host, "PUT", "/act/c9ws/w1", who, Some("application/json"), r#"{"k":"v"}"#);
    assert_eq!(topic, 201, "PUT the topic object");
    for i in 0..3 {
        assert_eq!(call(&host, "POST", "/act/c9ws/w1:touch", who, None, "x"), 200, "invoke #{i}");
    }
    let put = call(
        &host,
        "PUT",
        "/act/c9ws/obj",
        who,
        Some("application/json"),
        r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#,
    );
    assert!((200..300).contains(&put), "PUT object: {put}");
    assert_eq!(call(&host, "GET", "/act/c9ws/obj", who, None, ""), 200, "GET object");
    assert_eq!(call(&host, "GET", "/act/c9ws/obj", None, None, ""), 200, "anonymous GET object");

    let (reqs, points) = stop_and_collect(&mut host, &stub);
    let mut failures = Vec::new();
    if reqs.is_empty() {
        failures.push("no request reached /v1/metrics at all".to_string());
    }
    for name in REQUIRED_PRESENT {
        if !points.iter().any(|p| p.name == *name) {
            failures.push(format!("required instrument `{name}` was not exported (this mix drives its D5 source)"));
        }
    }
    for p in &points {
        if !(p.name.starts_with("restact.") || p.name.starts_with("http.server.")) {
            continue;
        }
        let Some(row) = c9_d5::row(&p.name) else {
            failures.push(format!("`{}` is not a D5 row — the table is the budget; a new metric is a new row", p.name));
            continue;
        };
        if p.d5_type() != row.d5_type {
            failures.push(format!("`{}` exports as {} but D5 says {}", p.name, p.d5_type(), row.d5_type));
        }
        for k in p.attrs.keys() {
            if !row.keys.contains(&k.as_str()) {
                failures.push(format!("`{}` point carries key `{k}`, not in its D5 row {:?}", p.name, row.keys));
            }
        }
        for k in row.required {
            if !p.attrs.contains_key(*k) {
                failures.push(format!("`{}` point lacks required key `{k}`: {:?}", p.name, p.attrs));
            }
        }
    }
    failures.sort();
    failures.dedup();
    assert!(
        failures.is_empty(),
        "pin 3b failures:\n{}\n\nexported points:\n{}\n\nhost stderr (tail):\n{}",
        failures.join("\n"),
        describe_points(&points),
        host.stderr_text().lines().rev().take(20).collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn adr0100_c9_table_batch_01() {
    batch!(c9_pin3a_every_d5_label_key_is_admitted_by_amended_d4, c9_pin3b_exported_instruments_match_their_d5_rows,);
}
