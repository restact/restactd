//! Every metric the host records, in one table: the recording functions check against it, and
//! `docs/operate/metrics.json` and the table in `docs/operate/observability.md` are generated from it
//! (`make metrics-list`).

use crate::http_verb::webhook::verify;
use crate::telemetry::facade::{
    self, BlobReclaimPath, EventsTopicClass, InvokeOutcome, LifecycleOp, PolicyDenyReason, ScheduleOutcome, WorkerExit,
};
use crate::wasm_exec::VerbKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Counter,
    Histogram,
    UpDownCounter,
    Gauge,
}

#[derive(Debug)]
pub(crate) struct Label {
    key: &'static str,
    /// Sent on every recording of the instrument.
    always: bool,
    /// Empty when the code does not close the set.
    values: &'static [&'static str],
}

/// A label value as a call site hands it over. No variant owns its text, so a recording that goes nowhere
/// copies nothing.
#[derive(Clone, Copy, Debug)]
pub(crate) enum LabelValue<'a> {
    /// The label is left off this recording.
    Absent,
    Static(&'static str),
    Borrowed(&'a str),
}

impl<'a> LabelValue<'a> {
    pub(crate) fn as_str(self) -> Option<&'a str> {
        match self {
            LabelValue::Absent => None,
            LabelValue::Static(s) | LabelValue::Borrowed(s) => Some(s),
        }
    }
}

impl From<&'static str> for LabelValue<'_> {
    fn from(s: &'static str) -> Self {
        LabelValue::Static(s)
    }
}

impl From<Option<&'static str>> for LabelValue<'_> {
    fn from(s: Option<&'static str>) -> Self {
        s.map_or(LabelValue::Absent, LabelValue::Static)
    }
}

pub(crate) type Labels<'a> = [(&'static str, LabelValue<'a>)];

#[derive(Debug)]
pub(crate) struct Instrument {
    name: &'static str,
    kind: Kind,
    labels: &'static [Label],
    /// What the instrument is for, as the generated list and docs table print it.
    #[cfg_attr(not(test), allow(dead_code))]
    description: &'static str,
    /// The exporter's instrument, built at the first recording.
    #[cfg(feature = "otel")]
    pub(super) minted: super::metrics::Minted,
}

impl Instrument {
    #[cfg(any(test, feature = "otel"))]
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }
}

#[cfg(test)]
impl Instrument {
    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }

    pub(crate) fn labels(&self) -> &'static [Label] {
        self.labels
    }

    /// The Cargo feature a build needs to export it. No metric needs more than the exporter's.
    pub(crate) fn feature(&self) -> &'static str {
        "otel"
    }

    pub(crate) fn description(&self) -> &'static str {
        self.description
    }
}

#[cfg(test)]
impl Label {
    pub(crate) fn key(&self) -> &'static str {
        self.key
    }

    pub(crate) fn always(&self) -> bool {
        self.always
    }

    pub(crate) fn values(&self) -> &'static [&'static str] {
        self.values
    }
}

/// Whether a recording of `kind` with `attrs` is one the table declares.
pub(crate) fn check(instrument: &Instrument, kind: Kind, attrs: &Labels<'_>) -> Result<(), String> {
    let name = instrument.name;
    if instrument.kind != kind {
        return Err(format!("{name} is a {:?}, recorded as a {kind:?}", instrument.kind));
    }
    let sent = || attrs.iter().filter_map(|(key, value)| Some((*key, value.as_str()?)));
    for (key, value) in sent() {
        let Some(label) = instrument.labels.iter().find(|l| l.key == key) else {
            return Err(format!("{name} declares no label {key}"));
        };
        if !label.values.is_empty() && !label.values.contains(&value) {
            return Err(format!("{name} label {key} has no value {value:?}"));
        }
    }
    match instrument.labels.iter().find(|l| l.always && !sent().any(|(k, _)| k == l.key)) {
        Some(missing) => Err(format!("{name} is recorded without its label {}", missing.key)),
        None => Ok(()),
    }
}

const fn always(key: &'static str, values: &'static [&'static str]) -> Label {
    Label { key, always: true, values }
}

const fn sometimes(key: &'static str, values: &'static [&'static str]) -> Label {
    Label { key, always: false, values }
}

/// A set the code does not close.
const OPEN: &[&str] = &[];

const METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "CONNECT", "TRACE", "_OTHER"];
const SCHEMES: &[&str] = &["http", "https"];
const VERB_KINDS: &[&str] = &[VerbKind::Function.as_str(), VerbKind::Action.as_str()];
const VERB_TIERS: &[&str] = &["wasm", "py", "js"];
const INVOKE_OUTCOMES: &[&str] = &[
    InvokeOutcome::Ok.as_str(),
    InvokeOutcome::VerbError.as_str(),
    InvokeOutcome::PolicyDenied.as_str(),
    InvokeOutcome::FuelExhausted.as_str(),
    InvokeOutcome::Timeout.as_str(),
    InvokeOutcome::Memory.as_str(),
    InvokeOutcome::WorkerFailed.as_str(),
    InvokeOutcome::PreconditionFailed.as_str(),
];
const CALLER_KINDS: &[&str] = &["anonymous", "user", "sub-token", "delegated"];
const ISOLATION: &[&str] = &["in-process", "process"];
const WORKER_EXITS: &[&str] = &[
    WorkerExit::Ok.as_str(),
    WorkerExit::Timeout.as_str(),
    WorkerExit::Killed.as_str(),
    WorkerExit::DecodeFailed.as_str(),
    WorkerExit::SpawnFailed.as_str(),
];
const STORE_BACKENDS: &[&str] = &["mem", "fs", "pg"];
const STORE_OPS: &[&str] = &["get", "put", "cas", "delete", "list"];
const OK_ERROR: &[&str] = &["ok", "error"];
const PUBLISHED_CLASSES: &[&str] = &[EventsTopicClass::Object.as_str(), EventsTopicClass::Anchor.as_str()];
const DROPPED_CLASSES: &[&str] = &[EventsTopicClass::Gap.as_str()];
const SCHEDULE_OUTCOMES: &[&str] =
    &[ScheduleOutcome::Ok.as_str(), ScheduleOutcome::VerbError.as_str(), ScheduleOutcome::TaskFailed.as_str()];
const LIFECYCLE_OPS: &[&str] = &[
    LifecycleOp::Upload.as_str(),
    LifecycleOp::Code.as_str(),
    LifecycleOp::Policy.as_str(),
    LifecycleOp::Props.as_str(),
    LifecycleOp::Rollback.as_str(),
    LifecycleOp::Delete.as_str(),
];
const STATUS_CLASSES: &[&str] = &["1xx", "2xx", "3xx", "4xx", "5xx", "other"];
const IN_OUT: &[&str] = &["in", "out"];
const MECHANISMS: &[&str] = &["trusted-header", "oidc", "hs256"];
const AUTH_OUTCOMES: &[&str] = &["ok", "rejected"];
const DECISIONS: &[&str] = &["allow", "deny"];
const DENY_REASONS: &[&str] = &[
    PolicyDenyReason::ObjectBinding.as_str(),
    PolicyDenyReason::Policy.as_str(),
    PolicyDenyReason::SubTokenScope.as_str(),
];
const LOG_DROP_REASONS: &[&str] = &["rate", "size"];
const RECLAIM_PATHS: &[&str] = &[
    BlobReclaimPath::Overwrite.as_str(),
    BlobReclaimPath::Release.as_str(),
    BlobReclaimPath::Boot.as_str(),
    BlobReclaimPath::Checkpoint.as_str(),
    BlobReclaimPath::PinExpiry.as_str(),
];

macro_rules! instruments {
    ($($id:ident: $kind:ident $name:expr, [$($label:expr),*], $description:expr;)+) => {
        $(pub(crate) static $id: Instrument = Instrument {
            name: $name,
            kind: Kind::$kind,
            labels: &[$($label),*],
            description: $description,
            #[cfg(feature = "otel")]
            minted: super::metrics::Minted::new(),
        };)+
        /// Every instrument, in the order the generated list and docs table print them.
        #[cfg(test)]
        pub(crate) static ALL: &[&Instrument] = &[$(&$id),+];
    };
}

instruments! {
    HTTP_DURATION: Histogram facade::M_HTTP_DURATION,
        [
            always(facade::HTTP_REQUEST_METHOD, METHODS),
            sometimes(facade::HTTP_ROUTE, OPEN),
            always(facade::HTTP_RESPONSE_STATUS_CODE, OPEN),
            always(facade::URL_SCHEME, SCHEMES)
        ],
        "Latency of HTTP requests.";
    HTTP_ACTIVE: UpDownCounter facade::M_HTTP_ACTIVE,
        [always(facade::HTTP_REQUEST_METHOD, METHODS), always(facade::URL_SCHEME, SCHEMES)],
        "HTTP requests in progress.";
    INVOKE_DURATION: Histogram facade::M_INVOKE_DURATION,
        [
            always(facade::VERB_ROUTE, OPEN),
            always(facade::VERB_KIND, VERB_KINDS),
            always(facade::VERB_TIER, VERB_TIERS),
            always(facade::INVOKE_OUTCOME, INVOKE_OUTCOMES),
            always(facade::CALLER_KIND, CALLER_KINDS)
        ],
        "Latency of verb invocations.";
    INVOKE_FUEL: Histogram facade::M_INVOKE_FUEL,
        [always(facade::VERB_ROUTE, OPEN), always(facade::VERB_KIND, VERB_KINDS)],
        "Compute an invocation used, counted once for the whole call tree.";
    INVOKE_INFLIGHT: UpDownCounter facade::M_INVOKE_INFLIGHT,
        [always(facade::STORE_BACKEND_ISOLATION_KEY, ISOLATION)],
        "Calls holding one of the host's execution slots.";
    WORKER_SPAWN_DURATION: Histogram facade::M_WORKER_SPAWN_DURATION,
        [always(facade::WORKER_EXIT, WORKER_EXITS)],
        "Time of one worker run, the verb's own work included. Process isolation only.";
    STORE_OP_DURATION: Histogram facade::M_STORE_OP_DURATION,
        [
            always(facade::STORE_BACKEND, STORE_BACKENDS),
            always(facade::STORE_OP, STORE_OPS),
            always(facade::STORE_OUTCOME, OK_ERROR)
        ],
        "Latency of object reads, writes, deletes and listings in the store. A verb's reads of one object are not timed.";
    EVENTS_SUBSCRIBERS: Gauge facade::M_EVENTS_SUBSCRIBERS,
        [],
        "Live event subscriptions.";
    EVENTS_PUBLISHED: Counter facade::M_EVENTS_PUBLISHED,
        [always(facade::EVENTS_TOPIC_CLASS, PUBLISHED_CLASSES)],
        "Events published.";
    EVENTS_DROPPED: Counter facade::M_EVENTS_DROPPED,
        [always(facade::EVENTS_TOPIC_CLASS, DROPPED_CLASSES)],
        "Events a slow subscriber missed.";
    SCHEDULE_FIRED: Counter facade::M_SCHEDULE_FIRED,
        [always(facade::SCHEDULE_OUTCOME, SCHEDULE_OUTCOMES)],
        "Schedule firings. Subscription deliveries are not counted.";
    VERB_LIFECYCLE: Counter facade::M_VERB_LIFECYCLE,
        [
            always(facade::LIFECYCLE_OP, LIFECYCLE_OPS),
            always(facade::LIFECYCLE_OUTCOME, OK_ERROR),
            always(facade::CALLER_KIND, CALLER_KINDS),
            always(facade::VERB_ROUTE, OPEN)
        ],
        "Management operations on verbs.";
    EGRESS_CALLS: Counter facade::M_EGRESS_CALLS,
        [always(facade::EGRESS_OUTCOME, OPEN), sometimes(facade::EGRESS_STATUS_CLASS, STATUS_CLASSES)],
        "Mediated outbound calls.";
    EGRESS_DURATION: Histogram facade::M_EGRESS_DURATION,
        [always(facade::EGRESS_OUTCOME, OPEN), sometimes(facade::EGRESS_STATUS_CLASS, STATUS_CLASSES)],
        "Latency of mediated outbound calls.";
    EGRESS_BYTES: Counter facade::M_EGRESS_BYTES,
        [always(facade::EGRESS_DIRECTION, IN_OUT)],
        "Bytes sent and received by mediated outbound calls.";
    LLM_CALLS: Counter facade::M_LLM_CALLS,
        [always(facade::LLM_OUTCOME, OPEN), sometimes(facade::LLM_PROVIDER, crate::llm::REGISTERED_PROVIDERS)],
        "Calls to configured model connectors.";
    LLM_TOKENS: Counter facade::M_LLM_TOKENS,
        [
            always(facade::LLM_OUTCOME, OPEN),
            always(facade::LLM_DIRECTION, IN_OUT),
            always(facade::LLM_PROVIDER, crate::llm::REGISTERED_PROVIDERS)
        ],
        "Tokens the model provider reported.";
    AUTH_DECISIONS: Counter facade::M_AUTH_DECISIONS,
        [sometimes(facade::AUTH_MECHANISM, MECHANISMS), always(facade::AUTH_OUTCOME, AUTH_OUTCOMES)],
        "Authentication outcomes. A request without a credential is not counted.";
    POLICY_DECISIONS: Counter facade::M_POLICY_DECISIONS,
        [always(facade::POLICY_DECISION, DECISIONS), sometimes(facade::POLICY_REASON, DENY_REASONS)],
        "Authorization decisions, including those on the data plane.";
    GUEST_LOG_DROPPED: Counter facade::M_GUEST_LOG_DROPPED,
        [always(facade::GUEST_LOG_REASON, LOG_DROP_REASONS)],
        "Verb log lines dropped by the log limits.";
    STORE_BLOB_RECLAIMED: Counter facade::M_STORE_BLOB_RECLAIMED,
        [always(facade::STORE_BACKEND, STORE_BACKENDS), always(facade::STORE_BLOB_PATH, RECLAIM_PATHS)],
        "Binary values freed because nothing references them any more.";
    STORE_BLOB_RECLAIMED_BYTES: Counter facade::M_STORE_BLOB_RECLAIMED_BYTES,
        [always(facade::STORE_BACKEND, STORE_BACKENDS), always(facade::STORE_BLOB_PATH, RECLAIM_PATHS)],
        "Bytes of the binary values freed.";
    WEBHOOK_DELIVERIES: Counter verify::DELIVERIES_COUNTER,
        [always("scheme", OPEN), always("outcome", verify::OUTCOMES), always("reason", verify::REASONS)],
        "Webhook deliveries, except those the blocking-read limiter refused.";
    WEBHOOK_AUDIT_DROPPED: Counter verify::AUDIT_DROPPED_COUNTER,
        [always("reason", verify::FREE_REASONS)],
        "Audit lines of refused deliveries that the rate limit withheld.";
}

#[cfg(test)]
pub(crate) use render::{render_json, render_markdown_table};

#[cfg(test)]
mod render {
    use serde::Serialize;

    use super::{Instrument, Kind, ALL};
    use crate::telemetry::facade::histogram_spec;

    #[derive(Serialize)]
    struct ListRow {
        name: &'static str,
        #[serde(rename = "type")]
        kind: &'static str,
        unit: Option<&'static str>,
        feature: &'static str,
        description: &'static str,
        labels: Vec<LabelRow>,
        #[serde(skip_serializing_if = "Option::is_none")]
        buckets: Option<&'static [f64]>,
    }

    #[derive(Serialize)]
    struct LabelRow {
        key: &'static str,
        always: bool,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        values: &'static [&'static str],
    }

    #[derive(Serialize)]
    struct List {
        metrics: Vec<ListRow>,
    }

    fn type_name(kind: Kind) -> &'static str {
        match kind {
            Kind::Counter => "counter",
            Kind::Histogram => "histogram",
            Kind::UpDownCounter => "up-down-counter",
            Kind::Gauge => "gauge",
        }
    }

    fn row(i: &Instrument) -> ListRow {
        let spec = histogram_spec(i.name);
        ListRow {
            name: i.name,
            kind: type_name(i.kind),
            unit: spec.map(|(unit, _)| unit),
            feature: i.feature(),
            description: i.description,
            labels: i.labels.iter().map(|l| LabelRow { key: l.key, always: l.always, values: l.values }).collect(),
            buckets: spec.map(|(_, buckets)| buckets),
        }
    }

    /// The text of `docs/operate/metrics.json`.
    pub(crate) fn render_json() -> String {
        let list = List { metrics: ALL.iter().map(|i| row(i)).collect() };
        let text = serde_json::to_string_pretty(&list).expect("the metric list serializes");
        format!("{text}\n")
    }

    /// The generated block of `docs/operate/observability.md`.
    pub(crate) fn render_markdown_table() -> String {
        let mut out = String::from("| Instrument | Type | Unit | Labels | Use it to watch |\n|---|---|---|---|---|\n");
        for r in ALL.iter().map(|i| row(i)) {
            let labels: Vec<String> = r
                .labels
                .iter()
                .map(|l| if l.always { format!("`{}`", l.key) } else { format!("`{}` (optional)", l.key) })
                .collect();
            let labels = if labels.is_empty() { "none".to_string() } else { labels.join(", ") };
            let unit = r.unit.map_or_else(|| "none".to_string(), |u| format!("`{u}`"));
            out.push_str(&format!("| `{}` | {} | {unit} | {labels} | {} |\n", r.name, r.kind, r.description));
        }
        out
    }
}
