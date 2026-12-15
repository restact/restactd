//! ADR-0100 C.9 — D5's metric table, transcribed ONCE for every
//! `adr0100_c9_*.rs` pin (a file under `tests/support/` is not its own test
//! binary; each pin includes it via `#[path]`).
//!
//! **Label-key names are fixed HERE** (test-engineer decision, for the
//! orchestrator to confirm): D5 names each label by concept ("verb route
//! pattern", "topic class", "reason") and D4, amended per plan §6-5, admits
//! them. Where D4 already mints a key (`restact.verb.route`,
//! `restact.caller.kind`, `restact.store.op`, …) that key is used verbatim;
//! the §6-5 keys D4 did not yet spell are named `restact.<area>.<concept>`:
//! `restact.events.topic_class`, `restact.verb.lifecycle.op`,
//! `restact.verb.lifecycle.outcome`, `restact.store.outcome`,
//! `restact.schedule.outcome`, `restact.egress.status_class`,
//! `restact.egress.direction`,
//! `restact.llm.outcome`, `restact.llm.direction`,
//! `restact.guest.log.reason`. `restact.isolation` (D4: resource-only) is
//! admitted as a label on `restact.invoke.inflight` by §6-5.
//!
//! `restact.llm.calls, restact.llm.tokens | counter, counter | outcome;
//! direction` is read as: both carry outcome; `tokens` alone adds direction.
//!
//! **RULED EDIT (C.9 implementer, orchestrator rulings):** `restact.connector`
//! is struck from `restact.egress.calls`/`.duration`/`.bytes` and
//! `restact.llm.calls`/`.tokens` — D4's never-list (a connector id is
//! caller-mintable, unbounded cardinality) never permitted it on a metric.
//! `restact.llm.provider` is kept on `restact.llm.calls`/`.tokens`: `llm.rs`'s
//! `REGISTERED_PROVIDERS` is a closed code-defined enum, and the label is
//! absent (never invented) on a call that did not reach a registered provider.
//! The verb-supplied `model` is on no label.
#![allow(dead_code)]

/// One D5 row: instrument name, D5 type (`histogram`, `counter`, `updown`,
/// `gauge`), the label keys it MAY carry, and the subset it MUST carry on
/// every data point.
pub struct Row {
    pub name: &'static str,
    pub d5_type: &'static str,
    pub keys: &'static [&'static str],
    pub required: &'static [&'static str],
}

pub const ROUTE: &str = "restact.verb.route";
pub const OVERFLOW: &str = "otel.metric.overflow";

pub const INVOKE_DURATION_KEYS: &[&str] =
    &["restact.verb.route", "restact.verb.kind", "restact.verb.tier", "restact.invoke.outcome", "restact.caller.kind"];
pub const INVOKE_FUEL_KEYS: &[&str] = &["restact.verb.route", "restact.verb.kind"];
pub const LIFECYCLE_KEYS: &[&str] =
    &["restact.verb.lifecycle.op", "restact.verb.lifecycle.outcome", "restact.caller.kind", "restact.verb.route"];

/// The three instruments the route view names (D5), with their
/// allowed-attribute lists.
pub const VIEWED: &[(&str, &[&str])] = &[
    ("restact.invoke.duration", INVOKE_DURATION_KEYS),
    ("restact.invoke.fuel", INVOKE_FUEL_KEYS),
    ("restact.verb.lifecycle", LIFECYCLE_KEYS),
];

/// ADR-0100 D5.
pub const VIEW_CARDINALITY_LIMIT: usize = 500;

pub const D5: &[Row] = &[
    Row {
        name: "http.server.request.duration",
        d5_type: "histogram",
        keys: &["http.request.method", "http.route", "http.response.status_code", "url.scheme"],
        // `http.route` is absent on an unmatched route and `url.scheme` on
        // a bogus one (D4), so only the two always-derivable keys are required.
        required: &["http.request.method", "http.response.status_code"],
    },
    Row {
        name: "http.server.active_requests",
        d5_type: "updown",
        keys: &["http.request.method", "url.scheme"],
        required: &["http.request.method"],
    },
    Row {
        name: "restact.invoke.duration",
        d5_type: "histogram",
        keys: INVOKE_DURATION_KEYS,
        required: INVOKE_DURATION_KEYS,
    },
    Row { name: "restact.invoke.fuel", d5_type: "histogram", keys: INVOKE_FUEL_KEYS, required: INVOKE_FUEL_KEYS },
    Row {
        name: "restact.invoke.inflight",
        d5_type: "updown",
        keys: &["restact.verb.tier", "restact.isolation"],
        required: &["restact.isolation"],
    },
    Row {
        name: "restact.worker.spawn.duration",
        d5_type: "histogram",
        keys: &["restact.worker.exit"],
        required: &["restact.worker.exit"],
    },
    Row {
        name: "restact.store.op.duration",
        d5_type: "histogram",
        keys: &["restact.store.backend", "restact.store.op", "restact.store.outcome"],
        required: &["restact.store.backend", "restact.store.op", "restact.store.outcome"],
    },
    Row { name: "restact.events.subscribers", d5_type: "gauge", keys: &[], required: &[] },
    Row {
        name: "restact.events.published",
        d5_type: "counter",
        keys: &["restact.events.topic_class"],
        required: &["restact.events.topic_class"],
    },
    Row {
        name: "restact.events.dropped",
        d5_type: "counter",
        keys: &["restact.events.topic_class"],
        required: &["restact.events.topic_class"],
    },
    Row {
        name: "restact.schedule.fired",
        d5_type: "counter",
        keys: &["restact.schedule.outcome"],
        required: &["restact.schedule.outcome"],
    },
    Row { name: "restact.verb.lifecycle", d5_type: "counter", keys: LIFECYCLE_KEYS, required: LIFECYCLE_KEYS },
    Row {
        name: "restact.egress.calls",
        d5_type: "counter",
        keys: &["restact.egress.outcome", "restact.egress.status_class"],
        required: &["restact.egress.outcome"],
    },
    Row {
        name: "restact.egress.duration",
        d5_type: "histogram",
        keys: &["restact.egress.outcome", "restact.egress.status_class"],
        required: &["restact.egress.outcome"],
    },
    Row {
        name: "restact.egress.bytes",
        d5_type: "counter",
        keys: &["restact.egress.direction"],
        required: &["restact.egress.direction"],
    },
    Row {
        name: "restact.llm.calls",
        d5_type: "counter",
        keys: &["restact.llm.outcome", "restact.llm.provider"],
        required: &["restact.llm.outcome"],
    },
    Row {
        name: "restact.llm.tokens",
        d5_type: "counter",
        keys: &["restact.llm.outcome", "restact.llm.direction", "restact.llm.provider"],
        required: &["restact.llm.direction"],
    },
    Row {
        name: "restact.auth.decisions",
        d5_type: "counter",
        keys: &["restact.auth.mechanism", "restact.auth.outcome"],
        required: &["restact.auth.outcome"],
    },
    Row {
        name: "restact.policy.decisions",
        d5_type: "counter",
        keys: &["restact.policy.decision", "restact.policy.reason"],
        required: &["restact.policy.decision"],
    },
    Row {
        name: "restact.guest.log.dropped",
        d5_type: "counter",
        keys: &["restact.guest.log.reason"],
        required: &["restact.guest.log.reason"],
    },
    Row {
        name: "restact.store.blob.reclaimed",
        d5_type: "counter",
        keys: &["restact.store.backend", "restact.store.blob.path"],
        required: &["restact.store.backend", "restact.store.blob.path"],
    },
    Row {
        name: "restact.store.blob.reclaimed_bytes",
        d5_type: "counter",
        keys: &["restact.store.backend", "restact.store.blob.path"],
        required: &["restact.store.backend", "restact.store.blob.path"],
    },
];

pub fn row(name: &str) -> Option<&'static Row> {
    D5.iter().find(|r| r.name == name)
}

/// Every label key D5 uses, deduplicated.
pub fn all_keys() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = D5.iter().flat_map(|r| r.keys.iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Keys that are identifiers and never a metric label (D4 never-list, the
/// "`enduser.id` never on a metric" row, D5's struck `model`), plus the
/// concrete-path and host-header spellings a careless site might use.
pub const FORBIDDEN_KEYS: &[&str] = &[
    "enduser.id",
    "model",
    "restact.llm.model",
    "gen_ai.request.model",
    "gen_ai.response.model",
    "url.path",
    "url.full",
    "url.query",
    "restact.object.path",
    "server.address",
    "restact.agent.turn_id",
    // RULED EDIT (C.9 implementer, orchestrator ruling): a connector id is
    // caller-mintable (D4 never-list) — never a metric label, on ANY
    // instrument, not only the egress refusal arm this key used to be
    // checked on as a required PRESENT value.
    "restact.connector",
];
