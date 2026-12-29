//! Access-log switches and line emission.

use crate::*;

#[cfg(test)]
thread_local! {
    /// Both access-log switches on for this thread: the environment's are read once per process.
    pub(crate) static LOG_INVOCATIONS_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the optional access log is enabled (env `RESTACT_ACCESS_LOG=1`/`true`),
/// read once. Off by default to avoid log volume.
pub(crate) fn access_log_enabled() -> bool {
    #[cfg(test)]
    if LOG_INVOCATIONS_HERE.get() {
        return true;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| env_bool("RESTACT_ACCESS_LOG"))
}

/// Optional structured access log for the data / enumeration surface (review
/// SEC-F3/OPS-4): without it, bulk enumeration and object writes leave no trace.
/// Emitted to stderr (the worker stdout path stays sacred) and never logs object
/// *values*. Gated by `RESTACT_ACCESS_LOG` so it's opt-in.
///
/// ADR-0100 D10: `path` and `subject` are caller-influenced (a crafted object
/// path or a JWT `sub` claim can carry a raw newline — or, review B4, a raw
/// space followed by fake `subject=`/`status=` text) and pass through
/// [`crate::egress::escape_field`] (fix round 2, R8 — the stricter sibling of
/// `escape_for_audit`, which only closed the newline vector) before the line
/// is built, at this ONE place every one of this function's callers shares —
/// so one access event is exactly one stderr line, and `path=`/`subject=` are
/// each exactly one token: a first-occurrence parser reading this line can no
/// longer be shown an attacker-chosen `subject=`/`status=` ahead of the real
/// ones. `path` continues to come from the matched route parameter (never
/// `req.uri()`) at every call site, unchanged by this escaping.
pub(crate) fn access_log(method: &str, path: &str, subject: &str, status: StatusCode) {
    if access_log_enabled() {
        let path = crate::egress::escape_field(path);
        let subject = crate::egress::escape_field(subject);
        let status_code = status.as_u16();
        // ADR-0100 B.4 pilot conversion: the
        // FIRST `eprintln!` site in this file converted to a `tracing` event
        // — `message` is byte-identical to the pre-conversion line (T3(i)
        // pins this in `adr0100_telemetry_boot.rs`, and is the reason this
        // must never drift from the literal grammar below), with the four
        // values also carried as structured fields on target
        // `restact.access` for `RESTACT_LOG_FORMAT=json` and (once stage C
        // ships) the OTLP log plane. Every other `eprintln!` site in this
        // file has since been converted too (ADR-0100 B.6 cluster 6), except
        // the three still-allowlisted pre-subscriber boot lines
        // (`run`'s own `telemetry::init` failure, and `register_route`'s two
        // pre-init-reachable arms) — `host/src/telemetry.rs`'s hand-written
        // `FormatEvent` is what keeps stderr's TEXT-mode output unchanged
        // despite the mechanism switch. This line's own appearance on stderr
        // is, like every other converted line's, conditional on `RESTACT_LOG`
        // not filtering `restact.access`'s level/target (D3(c)'s own example
        // is `RESTACT_LOG=error` hiding this exact line) — it is NOT exempt
        // from that; ON TOP OF that filter, this call only happens at all
        // when `RESTACT_ACCESS_LOG` is itself on (`access_log_enabled()`
        // above), which the other converted lines do not have.
        tracing::info!(
            target: telemetry::facade::TARGET_ACCESS,
            method,
            path = %path,
            subject = %subject,
            status = status_code,
            "access method={method} path={path} subject={subject} status={status_code}"
        );
    }
}

/// A verified caller's body that did not reach its end: refused by the body budget, cut by the
/// deadline, or abandoned by the client (ADR-0170 D10). It names who held the bytes. `path` is
/// the URI path, never the query, which can carry verb input; `actor` is the client of a delegated
/// token, whose `subject` is the grantor.
pub(crate) fn body_incomplete(method: &str, path: &str, subject: &str, actor: Option<&str>, held: usize) {
    if access_log_enabled() {
        let path = crate::egress::escape_field(path);
        let subject = crate::egress::escape_field(subject);
        let actor_field = actor.map(crate::egress::escape_field).unwrap_or_default();
        let actor = actor.map(|a| format!(" actor={}", crate::egress::escape_field(a))).unwrap_or_default();
        tracing::info!(
            target: telemetry::facade::TARGET_ACCESS,
            method = %method,
            path = %path,
            subject = %subject,
            actor = %actor_field,
            held = held,
            "access body-incomplete method={method} path={path} subject={subject}{actor} held={held}"
        );
    }
}

/// Whether `RESTACT_ACCESS_LOG_INVOCATIONS` is set — ADR-0100 D10's scope
/// widener on the already-opt-in access log: inert unless `RESTACT_ACCESS_LOG`
/// is ALSO on. That inertness needs no extra check here — this flag only gates
/// whether [`log_invocation_access`] calls [`access_log`] at all, and
/// `access_log` itself still gates on `access_log_enabled()` regardless.
fn access_log_invocations_enabled() -> bool {
    #[cfg(test)]
    if LOG_INVOCATIONS_HERE.get() {
        return true;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| env_bool("RESTACT_ACCESS_LOG_INVOCATIONS"))
}

/// Extend the access log to a verb invocation (ADR-0100 D10): the DIRECT
/// `obj:verb` dispatch arm (GET function / POST action) is the one site of
/// the eight-plus-this-one that never logged before this ADR — accessor
/// dispatch and the data plane already call [`access_log`] at their own call
/// sites. Same grammar, `path=` the matched concrete route INCLUDING its
/// `:verb` suffix (formatted here, once), no new field.
pub(crate) fn log_invocation_access(method: &str, route: &str, subject: &str, status: StatusCode) {
    if access_log_invocations_enabled() {
        access_log(method, &format!("/act/{route}"), subject, status);
    }
}
