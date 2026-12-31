//! The metric table (`telemetry::instruments`): the committed list and docs table are rendered from it,
//! and a recording that disagrees with it is refused.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;

use crate::egress::secret_refused;
use crate::http_verb::webhook::keys::KeyRefusal;
use crate::http_verb::webhook::schemes::Reason;
use crate::http_verb::webhook::verify::{
    self, lookup_refused, AuditLimiter, AuditReason, DeliveryOutcome, AUDIT_DROPPED_COUNTER, DELIVERIES_COUNTER,
};
use crate::secret_lookup::{NotBound, Refused};
use crate::telemetry::facade::{
    self, BlobReclaimPath, EgressOutcome, EventsTopicClass, InvokeOutcome, LifecycleOp, PolicyDenyReason,
    ScheduleOutcome, WorkerExit,
};
use crate::telemetry::instruments::{
    check, render_json, render_markdown_table, Instrument, Kind, Label, LabelValue, ALL,
};
use crate::wasm_exec::{InvokeError, VerbKind};

const BEGIN: &str = "<!-- metrics-table:begin -->\n";
const END: &str = "<!-- metrics-table:end -->";
const UNDECLARED: &str = "undeclared.key";
const NOT_A_VALUE: &str = "not-a-value";
const HTTP_OK: axum::http::StatusCode = axum::http::StatusCode::OK;

fn repo_file(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(rel)
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_file(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}; run make metrics-list"))
}

/// The page split around the generated block: (up to and including BEGIN, the block, END onwards).
fn split_page(page: &str) -> (&str, &str, &str) {
    let start = page.find(BEGIN).expect("observability.md has the begin marker") + BEGIN.len();
    let end = start + page[start..].find(END).expect("observability.md has the end marker");
    (&page[..start], &page[start..end], &page[end..])
}

fn find(name: &str) -> &'static Instrument {
    ALL.iter().copied().find(|i| i.name() == name).unwrap_or_else(|| panic!("no instrument {name}"))
}

fn label(i: &'static Instrument, key: &str) -> &'static Label {
    i.labels().iter().find(|l| l.key() == key).unwrap_or_else(|| panic!("{} has no label {key}", i.name()))
}

fn type_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Counter => "counter",
        Kind::Histogram => "histogram",
        Kind::UpDownCounter => "up-down-counter",
        Kind::Gauge => "gauge",
    }
}

/// Every declared label, each with a value its set admits.
fn all_labels(i: &Instrument) -> Vec<(&'static str, String)> {
    i.labels().iter().map(|l| (l.key(), l.values().first().copied().unwrap_or("x").to_string())).collect()
}

fn borrowed<'a>(labels: &'a [(&'static str, String)]) -> Vec<(&'static str, LabelValue<'a>)> {
    labels.iter().map(|(k, v)| (*k, LabelValue::Borrowed(v))).collect()
}

#[test]
fn the_committed_metric_list_is_what_the_table_renders() {
    assert_eq!(
        read("docs/operate/metrics.json"),
        render_json(),
        "docs/operate/metrics.json is stale: run make metrics-list"
    );
}

#[test]
fn the_docs_table_is_what_the_table_renders() {
    let page = read("docs/operate/observability.md");
    let block = split_page(&page).1;
    assert_eq!(block, render_markdown_table(), "the metrics table in observability.md is stale: run make metrics-list");
    for i in ALL {
        assert!(block.contains(i.name()), "the docs table omits {}", i.name());
    }
}

/// `make metrics-list`.
#[test]
#[ignore = "rewrites the committed metric list and docs table; run through make metrics-list"]
fn write_the_metric_list() {
    std::fs::write(repo_file("docs/operate/metrics.json"), render_json()).expect("write metrics.json");
    let page = read("docs/operate/observability.md");
    let (head, _, tail) = split_page(&page);
    let page = format!("{head}{}{tail}", render_markdown_table());
    std::fs::write(repo_file("docs/operate/observability.md"), page).expect("write observability.md");
}

#[test]
fn the_rendered_list_carries_the_table_in_order() {
    let text = render_json();
    assert!(text.starts_with("{\n  \"metrics\": [") && text.ends_with("}\n"), "2-space indent and a final newline");
    let doc: Value = serde_json::from_str(&text).expect("the list is JSON");
    assert_eq!(doc.as_object().expect("an object").keys().collect::<Vec<_>>(), ["metrics"]);
    let rows = doc["metrics"].as_array().expect("metrics is an array");
    assert_eq!(rows.len(), ALL.len());
    for (row, i) in rows.iter().zip(ALL) {
        let name = i.name();
        assert_eq!(row["name"], name);
        assert_eq!(row["type"], type_name(i.kind()), "{name}");
        assert_eq!(row["feature"], i.feature(), "{name}");
        assert_eq!(row["description"], i.description(), "{name}");
        assert!(!i.description().is_empty(), "{name} has no description");
        let labels = row["labels"].as_array().expect("labels is an array");
        assert_eq!(labels.len(), i.labels().len(), "{name}");
        for (out, l) in labels.iter().zip(i.labels()) {
            assert_eq!(out["key"], l.key(), "{name}");
            assert_eq!(out["always"], l.always(), "{name} {}", l.key());
            if l.values().is_empty() {
                assert!(out.get("values").is_none(), "{name} {}: an open set has no `values`", l.key());
            } else {
                assert_eq!(out["values"], serde_json::json!(l.values()), "{name} {}", l.key());
            }
        }
    }
}

#[test]
fn units_and_buckets_are_the_exported_ones() {
    let doc: Value = serde_json::from_str(&render_json()).expect("the list is JSON");
    let mut specced = 0;
    for row in doc["metrics"].as_array().expect("metrics is an array") {
        let name = row["name"].as_str().expect("name");
        assert!(row.as_object().expect("object").contains_key("unit"), "{name}: `unit` is always written");
        match facade::histogram_spec(name) {
            Some((unit, buckets)) => {
                specced += 1;
                assert_eq!(row["unit"], unit, "{name}");
                assert_eq!(row["buckets"], serde_json::json!(buckets), "{name}");
            }
            None => {
                assert!(row["unit"].is_null(), "{name} exports no unit");
                assert!(row.get("buckets").is_none(), "{name} has no buckets");
            }
        }
    }
    assert_eq!(specced, ALL.iter().filter(|i| i.kind() == Kind::Histogram).count(), "every histogram has a spec");
}

#[test]
fn every_instrument_name_is_unique_and_needs_otel() {
    let names: BTreeSet<&str> = ALL.iter().map(|i| i.name()).collect();
    assert_eq!(names.len(), ALL.len(), "duplicate instrument name");
    assert_eq!(ALL.len(), 24, "the table holds exactly the metrics recorded today");
    for i in ALL {
        assert_eq!(i.feature(), "otel", "{}: only an otel build exports", i.name());
        let keys: BTreeSet<&str> = i.labels().iter().map(|l| l.key()).collect();
        assert_eq!(keys.len(), i.labels().len(), "{}: duplicate label key", i.name());
    }
}

#[test]
fn closed_value_sets_are_the_codes_own() {
    let invoke = find(concat!("restact", ".invoke.duration"));
    let outcomes: BTreeSet<&str> = label(invoke, facade::INVOKE_OUTCOME).values().iter().copied().collect();
    let want = [
        "ok",
        "verb-error",
        "policy-denied",
        "fuel-exhausted",
        "timeout",
        "memory",
        "worker-failed",
        "precondition-failed",
    ];
    assert_eq!(outcomes, BTreeSet::from(want));
    let lifecycle = find(concat!("restact", ".verb.lifecycle"));
    let ops: BTreeSet<&str> =
        label(lifecycle, concat!("restact", ".verb.lifecycle.op")).values().iter().copied().collect();
    assert_eq!(ops, BTreeSet::from(["upload", "code", "policy", "props", "rollback", "delete"]));
    let llm = find(concat!("restact", ".llm.calls"));
    assert_eq!(label(llm, concat!("restact", ".llm.provider")).values(), ["anthropic-messages/v1"]);
    let http = find("http.server.request.duration");
    assert!(label(http, "http.route").values().is_empty(), "route patterns are an open set");
}

/// Every variant of an enum, from a match with no wildcard arm: a new variant does not compile until it is listed
/// here, and then the table must carry its string.
macro_rules! variants {
    ($t:ident: $($v:ident),+) => {{
        let _every = |x: $t| match x {
            $($t::$v => ()),+
        };
        [$($t::$v),+]
    }};
}

fn values(name: &str, key: &str) -> BTreeSet<&'static str> {
    label(find(name), key).values().iter().copied().collect()
}

fn strings<T, const N: usize>(all: [T; N], as_str: impl Fn(T) -> &'static str) -> BTreeSet<&'static str> {
    all.into_iter().map(as_str).collect()
}

#[test]
fn every_enum_backed_set_is_exactly_its_variants() {
    let invoke = strings(
        variants!(InvokeOutcome: Ok, VerbError, PolicyDenied, FuelExhausted, Timeout, Memory, WorkerFailed,
            PreconditionFailed),
        |v| v.as_str(),
    );
    assert_eq!(values(facade::M_INVOKE_DURATION, facade::INVOKE_OUTCOME), invoke);

    let kinds = strings(variants!(VerbKind: Function, Action), |v| v.as_str());
    for name in [facade::M_INVOKE_DURATION, facade::M_INVOKE_FUEL] {
        assert_eq!(values(name, facade::VERB_KIND), kinds, "{name}");
    }

    let exits = strings(variants!(WorkerExit: Ok, Timeout, Killed, DecodeFailed, SpawnFailed), |v| v.as_str());
    assert_eq!(values(facade::M_WORKER_SPAWN_DURATION, facade::WORKER_EXIT), exits);

    let classes = strings(variants!(EventsTopicClass: Object, Anchor, Gap), |v| v.as_str());
    let published = values(facade::M_EVENTS_PUBLISHED, facade::EVENTS_TOPIC_CLASS);
    let dropped = values(facade::M_EVENTS_DROPPED, facade::EVENTS_TOPIC_CLASS);
    assert_eq!(&published | &dropped, classes);
    assert_eq!(published, strings([EventsTopicClass::Object, EventsTopicClass::Anchor], |v| v.as_str()));
    assert_eq!(dropped, strings([EventsTopicClass::Gap], |v| v.as_str()));

    let firings = strings(variants!(ScheduleOutcome: Ok, VerbError, TaskFailed), |v| v.as_str());
    assert_eq!(values(facade::M_SCHEDULE_FIRED, facade::SCHEDULE_OUTCOME), firings);

    let ops = strings(variants!(LifecycleOp: Upload, Code, Policy, Props, Rollback, Delete), |v| v.as_str());
    assert_eq!(values(facade::M_VERB_LIFECYCLE, facade::LIFECYCLE_OP), ops);

    let denials = strings(variants!(PolicyDenyReason: ObjectBinding, Policy, SubTokenScope), |v| v.as_str());
    assert_eq!(values(facade::M_POLICY_DECISIONS, facade::POLICY_REASON), denials);

    let paths = strings(variants!(BlobReclaimPath: Overwrite, Release, Boot, Checkpoint, PinExpiry), |v| v.as_str());
    for name in [facade::M_STORE_BLOB_RECLAIMED, facade::M_STORE_BLOB_RECLAIMED_BYTES] {
        assert_eq!(values(name, facade::STORE_BLOB_PATH), paths, "{name}");
    }
}

#[test]
fn the_webhook_sets_are_exactly_what_the_producers_can_record() {
    let outcomes = strings(variants!(DeliveryOutcome: Accepted, Refused, Released, Unknown), |v| v.as_str());
    assert_eq!(values(DELIVERIES_COUNTER, "outcome"), outcomes);

    let all = variants!(AuditReason: NoReason, TooLarge, WrongRoute, MissingHeader, MalformedHeader, StaleTimestamp,
        FutureTimestamp, Mismatch, NotBound, SecretDenied, SecretUnavailable, KeyTooShort, OwnerChanged, Replay,
        InFlight, GuardFull, Quota, RateLimited);
    let reasons = strings(all, |v| v.as_str());
    assert_eq!(values(DELIVERIES_COUNTER, "reason"), reasons);
    let free = strings(all, |v| if v.is_free() { v.as_str() } else { "" });
    assert_eq!(values(AUDIT_DROPPED_COUNTER, "reason"), &free - &BTreeSet::from([""]));

    let scheme = variants!(Reason: MissingHeader, MalformedHeader, StaleTimestamp, FutureTimestamp, Mismatch,
        KeyTooShort);
    for r in scheme {
        assert_eq!(AuditReason::from(r).as_str(), r.as_str());
    }
    for k in variants!(KeyRefusal: RateLimited, SecretUnavailable) {
        assert!(reasons.contains(k.audit_reason().as_str()), "{k:?}");
    }
}

/// Every way a use of a secret is refused, with `text` wherever a refusal can hold any, and the reason a webhook
/// delivery and the outcome a connector call are counted under.
fn lookup_refusals(text: &'static str) -> [(Refused, &'static str, &'static str); 7] {
    let _every = |r: Refused| match r {
        Refused::Fault(_) | Refused::Denied | Refused::NoValue | Refused::Failed => (),
        Refused::NotBound(NotBound::Unlisted | NotBound::Malformed(_) | NotBound::ByLookup) => (),
    };
    [
        (Refused::Fault(InvokeError::Unavailable(text.to_string())), "secret-unavailable", "unavailable"),
        (Refused::Denied, "secret-denied", "secret-denied"),
        (Refused::NotBound(NotBound::Unlisted), "not-bound", "secret-not-bound"),
        (Refused::NotBound(NotBound::Malformed(text)), "not-bound", "secret-not-bound"),
        (Refused::NotBound(NotBound::ByLookup), "not-bound", "secret-not-bound"),
        (Refused::NoValue, "secret-unavailable", "secret-unresolvable"),
        (Refused::Failed, "secret-unavailable", "secret-unresolvable"),
    ]
}

#[test]
fn a_refused_lookup_is_labelled_by_the_codes_own_words_and_never_by_a_name() {
    const PLANTED: &str = "planted/name";
    for (r, reason, _) in lookup_refusals(PLANTED) {
        let what = format!("{r:?}");
        assert_eq!(lookup_refused(r).reason.as_str(), reason, "{what}");
    }
    // Mediated calls and `llm` share this one label.
    for (r, _, code) in lookup_refusals(PLANTED) {
        let what = format!("{r:?}");
        let outcome = facade::egress_outcome(&Err(secret_refused(PLANTED, PLANTED, r)));
        assert!(!matches!(outcome, EgressOutcome::Other(_)), "{what}: an outcome the enum does not name");
        assert_eq!(outcome.as_str(), code, "{what}");
    }
}

#[test]
fn the_check_accepts_a_correct_recording() {
    for i in ALL {
        assert_eq!(check(i, i.kind(), &borrowed(&all_labels(i))), Ok(()), "{}: every label", i.name());
        let always: Vec<_> =
            all_labels(i).into_iter().filter(|(k, _)| i.labels().iter().any(|l| l.key() == *k && l.always())).collect();
        assert_eq!(check(i, i.kind(), &borrowed(&always)), Ok(()), "{}: the always labels alone", i.name());
        for l in i.labels() {
            for v in l.values() {
                let mut attrs = all_labels(i);
                attrs.iter_mut().filter(|(k, _)| *k == l.key()).for_each(|a| a.1 = v.to_string());
                assert_eq!(check(i, i.kind(), &borrowed(&attrs)), Ok(()), "{} {}={v}", i.name(), l.key());
            }
        }
    }
}

#[test]
fn the_check_refuses_what_the_table_does_not_declare() {
    let (mut missing, mut closed) = (0, 0);
    for i in ALL {
        let name = i.name();
        let mut extra = all_labels(i);
        extra.push((UNDECLARED, "x".to_string()));
        assert!(check(i, i.kind(), &borrowed(&extra)).is_err(), "{name}: undeclared key accepted");
        for kind in [Kind::Counter, Kind::Histogram, Kind::UpDownCounter, Kind::Gauge] {
            if kind != i.kind() {
                assert!(check(i, kind, &borrowed(&all_labels(i))).is_err(), "{name}: {kind:?} accepted");
            }
        }
        for l in i.labels() {
            if l.always() {
                let attrs: Vec<_> = all_labels(i).into_iter().filter(|(k, _)| *k != l.key()).collect();
                assert!(check(i, i.kind(), &borrowed(&attrs)).is_err(), "{name}: missing {} accepted", l.key());
                missing += 1;
            }
            if !l.values().is_empty() {
                let mut attrs = all_labels(i);
                attrs.iter_mut().filter(|(k, _)| *k == l.key()).for_each(|a| a.1 = NOT_A_VALUE.to_string());
                assert!(check(i, i.kind(), &borrowed(&attrs)).is_err(), "{name}: {} outside its set accepted", l.key());
                closed += 1;
            }
        }
    }
    assert!(missing > 0 && closed > 0, "control: the table has always labels and closed sets");
}

/// Every recording function the host has, called once or more. `limiter` admits no audit line.
fn record_everything(limiter: &AuditLimiter) {
    let freed = crate::store::Reclaimed { blobs: 1, bytes: 2 };
    let span = tracing::Span::none();
    facade::record_http_active(1, "GET", Some("http"));
    facade::record_http_duration("GET", Some("/act/{*path}"), HTTP_OK, Some("http"), 0.1);
    facade::record_http_active(-1, "GET", Some("http"));
    facade::record_invoke_duration_metric("ws/{id}:x", "function", "js", InvokeOutcome::Ok, "user", 0.1);
    facade::record_invoke_fuel_metric("ws/{id}:x", "function", 7);
    facade::record_invoke_inflight(1);
    facade::record_worker_spawn_duration(WorkerExit::Ok, 0.1);
    facade::record_store_op_duration("mem", "put", true, 0.1);
    facade::record_events_published(EventsTopicClass::Object);
    facade::record_events_dropped(1);
    facade::record_schedule_fired(ScheduleOutcome::Ok);
    facade::record_lifecycle(LifecycleOp::Upload, true, "user", "metric-work/{id}:x");
    facade::record_egress_call(EgressOutcome::Ok, Some(200), 0.1); // two instruments
    facade::record_egress_bytes("in", 1);
    let provider = crate::llm::REGISTERED_PROVIDERS.first().copied();
    facade::record_llm_call(provider, EgressOutcome::Ok);
    facade::record_llm_tokens(provider, EgressOutcome::Ok, "in", 1);
    facade::record_auth_decision(Some("oidc"), "ok");
    facade::record_policy_allow(&span);
    facade::record_policy_deny(&span, PolicyDenyReason::Policy);
    facade::record_guest_log_dropped("rate", 1);
    facade::record_blob_reclaimed("fs", BlobReclaimPath::Boot, &freed); // two instruments
    verify::record(limiter, "r", "github", DeliveryOutcome::Accepted, AuditReason::NoReason, None);
    assert!(!limiter.admit(AuditReason::TooLarge), "control: the limiter counts a dropped line");
}

/// With metrics off (no `otel` build, or no exporter) a recording builds no label list and copies no
/// label value, whatever the instrument. No lib test installs an exporter.
#[test]
fn no_recording_builds_a_label_list_while_metrics_are_off() {
    use crate::telemetry::metrics::work::take;

    let clock = std::sync::Arc::new(crate::quota::InstantClock);
    let limiter = AuditLimiter::new(0, std::time::Duration::from_secs(60), clock);
    take();
    record_everything(&limiter);
    let work = take();
    let recorded: BTreeSet<_> = work.recorded.into_iter().collect();
    let table: BTreeSet<_> = ALL.iter().filter(|i| i.kind() != Kind::Gauge).map(|i| i.name()).collect();
    assert_eq!(recorded, table, "every instrument but the gauge, which reads a count at collection, is recorded");
    assert_eq!((work.label_lists, work.owned_labels), (0, 0));
}

/// The recording functions apply the check themselves, with or without `otel`.
#[cfg(debug_assertions)]
#[test]
fn a_wrong_recording_panics_in_a_debug_build() {
    use crate::telemetry::metrics;
    let counter = find(concat!("restact", ".events.published"));
    let good = all_labels(counter);
    let good = borrowed(&good);
    let bad = [(UNDECLARED, "x".into())];
    let refused = |f: &dyn Fn()| std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err();
    assert!(refused(&|| metrics::add_counter(counter, 1, &bad)), "add_counter took an undeclared key");
    assert!(refused(&|| metrics::record_histogram(counter, 1.0, &good)), "record_histogram took a counter");
    assert!(refused(&|| metrics::add_updown(counter, 1, &good)), "add_updown took a counter");
    assert!(refused(&|| metrics::observe_gauge(counter, || 0)), "observe_gauge took a counter");
}

#[cfg(feature = "otel")]
#[test]
fn the_viewed_instruments_labels_are_the_view_allowlists() {
    let mut viewed = 0;
    for i in ALL {
        let Some(allowed) = facade::view_allowed_keys(i.name()) else { continue };
        viewed += 1;
        let declared: BTreeSet<&str> = i.labels().iter().map(|l| l.key()).collect();
        assert_eq!(declared, allowed.iter().copied().collect(), "{}", i.name());
    }
    assert_eq!(viewed, 3);
}
