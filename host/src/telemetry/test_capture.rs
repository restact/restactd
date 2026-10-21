//! ADR-0100 B.5 — a test-only, in-memory `tracing_subscriber::Layer` that
//! records every span's name/fields/parent and every event's fields, so
//! router-level tests can assert the D4 span tree and its exact attribute
//! sets. Never compiled into a non-test build: this whole module is behind
//! the `#[cfg(test)]` on its `mod test_capture;` declaration in
//! `telemetry.rs`, mirroring `http_tests.rs`'s own `#[cfg(test)] mod
//! http_tests;` gating in `lib.rs`.
//!
//! Deliberately independent of the stderr `StderrFormat`/`FieldVisitor`
//! above in this file — that formatter renders TEXT for a human; this layer
//! records STRUCTURE (span identity + every field, by name) for an
//! assertion. Sharing code between the two would couple a test harness to a
//! display concern that is free to change shape without touching what a
//! test needs to see.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// One recorded span: its NAME, every field recorded on it — at creation
/// AND via any later `span.record(...)` call, merged into one final map, so
/// a test sees the span's closed-out field set exactly as an exporter would
/// — and the capture-local id of its immediate parent (`None` at the root
/// of whatever was entered while this layer was installed).
#[derive(Clone, Debug, Default)]
pub(crate) struct CapturedSpan {
    pub(crate) name: String,
    pub(crate) fields: BTreeMap<String, String>,
    pub(crate) parent: Option<u64>,
    pub(crate) id: u64,
}

/// One recorded event: every field (`message` included, exactly like any
/// other field — this layer draws no distinction) and the capture-local id
/// of its nearest enclosing span, if it was emitted inside one.
///
/// `target`/`level` (review-B6-c7b.md n-8: added for the `native.rs:221`
/// in-crate pin, which needs both, not just the message text) come from the
/// event's own `Metadata`, never a field -- `level` renders via
/// `tracing::Level`'s `Display` ("ERROR"/"WARN"/"INFO"/…, matching the JSON
/// formatter's own `level` string elsewhere in this crate).
#[derive(Clone, Debug, Default)]
pub(crate) struct CapturedEvent {
    pub(crate) fields: BTreeMap<String, String>,
    pub(crate) parent_span: Option<u64>,
    pub(crate) target: String,
    pub(crate) level: String,
}

#[derive(Default)]
struct Inner {
    spans: Vec<CapturedSpan>,
    events: Vec<CapturedEvent>,
}

/// Cheap to clone (an `Arc` around the shared buffer) — clone one into a
/// `tracing_subscriber::registry().with(...)` stack and keep the original to
/// read back afterward, exactly like `telemetry.rs`'s own `BufWriter` test
/// double a few hundred lines above.
#[derive(Clone, Default)]
pub(crate) struct CaptureLayer(Arc<Mutex<Inner>>);

#[derive(Default)]
struct FieldVisitor(BTreeMap<String, String>);

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_string(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
}

/// Why spans vanished from a capture (restact#339); called by every `CaptureLayer::new()`: `tracing-core` keeps a `has_just_one`
/// flag that `register_dispatch` recomputes as "at most one LIVE dispatcher". While it is
/// set, a callsite's FIRST hit takes its interest from the hitting thread's own current
/// dispatcher, not from the registry. So with a single capture live, a thread with no scoped
/// dispatcher (another test's, or a pool thread) that is first to reach `restact.invoke` or
/// `http.server` caches `Interest::never` for the whole process, and the capture sees nothing.
/// Dropping other tests' guards pushes the count back to one, which is why it only bites
/// under load.
///
/// Two never-dropped dispatchers keep the count at two or more for the life of the process,
/// so a first hit always combines every live dispatcher. They answer `sometimes` to every
/// callsite (never `never`), `false` to `enabled`, and an `OFF` max-level hint, so they
/// record nothing and do not raise the static level.
fn keep_callsite_registry_in_many_mode() {
    use tracing::subscriber::Interest;
    struct Keep;
    impl tracing::Subscriber for Keep {
        fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> Interest {
            Interest::sometimes()
        }
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            false
        }
        fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
            Some(tracing::level_filters::LevelFilter::OFF)
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }
    static KEEP: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| [tracing::Dispatch::new(Keep), tracing::Dispatch::new(Keep)]);
}

impl CaptureLayer {
    pub(crate) fn new() -> Self {
        keep_callsite_registry_in_many_mode();
        Self::default()
    }

    pub(crate) fn spans(&self) -> Vec<CapturedSpan> {
        self.0.lock().expect("capture mutex").spans.clone()
    }

    pub(crate) fn events(&self) -> Vec<CapturedEvent> {
        self.0.lock().expect("capture mutex").events.clone()
    }

    /// Every captured span named `name`, in creation order. Span NAMES are
    /// not unique (a composed call captures `restact.invoke` at every
    /// depth) — callers disambiguate by field values (e.g.
    /// `restact.invoke.depth`) or by walking `parent`.
    pub(crate) fn spans_named(&self, name: &str) -> Vec<CapturedSpan> {
        self.spans().into_iter().filter(|s| s.name == name).collect()
    }

    /// The name of `span`'s immediate parent, if it has one AND that parent
    /// was itself captured (a span entered before this layer was installed
    /// has a parent id this buffer never recorded).
    pub(crate) fn parent_name(&self, span: &CapturedSpan) -> Option<String> {
        let target = span.parent?;
        self.spans().into_iter().find(|s| s.id == target).map(|s| s.name)
    }

    /// Every field key/value from every captured span (name included as a
    /// bare token) and every captured event, concatenated into one haystack
    /// — the exfiltration battery's substring checks scan this rather than
    /// re-deriving the same walk per sentinel per form.
    pub(crate) fn all_text(&self) -> String {
        let mut out = String::new();
        for s in self.spans() {
            out.push(' ');
            out.push_str(&s.name);
            for (k, v) in &s.fields {
                out.push(' ');
                out.push_str(k);
                out.push('=');
                out.push_str(v);
            }
        }
        for e in self.events() {
            for (k, v) in &e.fields {
                out.push(' ');
                out.push_str(k);
                out.push('=');
                out.push_str(v);
            }
        }
        out
    }
}

impl<S> Layer<S> for CaptureLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut visitor = FieldVisitor::default();
        attrs.record(&mut visitor);
        let parent = ctx
            .span(id)
            .and_then(|s| s.parent().map(|p| p.id().into_u64()));
        let mut inner = self.0.lock().expect("capture mutex");
        inner.spans.push(CapturedSpan {
            name: attrs.metadata().name().to_string(),
            fields: visitor.0,
            parent,
            id: id.into_u64(),
        });
    }

    fn on_record(&self, id: &Id, values: &SpanRecord<'_>, _ctx: Context<'_, S>) {
        let mut visitor = FieldVisitor::default();
        values.record(&mut visitor);
        let mut inner = self.0.lock().expect("capture mutex");
        if let Some(s) = inner.spans.iter_mut().find(|s| s.id == id.into_u64()) {
            s.fields.extend(visitor.0);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        let parent_span = ctx.event_span(event).map(|s| s.id().into_u64());
        let mut inner = self.0.lock().expect("capture mutex");
        inner.events.push(CapturedEvent {
            fields: visitor.0,
            parent_span,
            target: event.metadata().target().to_string(),
            level: event.metadata().level().to_string(),
        });
    }
}
