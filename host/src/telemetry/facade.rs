//! ADR-0100 D4 — the attribute facade: the ONE place a `restact.`-prefixed
//! attribute key or a semconv key is minted (D1's "single accessor"
//! discipline, applied to the telemetry vocabulary rather than an env var).
//! Every span this crate creates is built through a function in this file;
//! every `restact.*`/semconv field is recorded through a function in this
//! file. Callers pass VALUES only — never a key string — so a
//! `"restact."`-prefixed literal can only ever appear here.
//!
//! Structural pin: `spans_tests.rs`'s
//! `no_restact_dotted_literal_exists_outside_the_facade_file` greps every
//! other `.rs` file under `host/src/` (excluding the test files that
//! legitimately assert against this facade's OUTPUT) for the substring
//! `"restact.` and fails if it finds one. That is what makes this file's
//! header comment true rather than aspirational.
//!
//! This module also owns the never-list (D4 "Never an attribute, on any
//! signal") by CONSTRUCTION: every function below takes a closed enum, a
//! `&Principal`, or another already-validated value — never an arbitrary
//! `&str` that could carry a body, a credential, a query string, or a
//! concrete object path. A call site that wants to record something this
//! facade has no function for cannot do so without adding one HERE, in the
//! open, next to this comment.

use crate::auth::Principal;
use crate::wasm_exec::InvokeError;

// ── semconv attribute keys (D4's allowlist table, first row) ──────────────

const HTTP_REQUEST_METHOD: &str = "http.request.method";
const HTTP_ROUTE: &str = "http.route";
const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
const URL_SCHEME: &str = "url.scheme";
const SERVER_ADDRESS: &str = "server.address";
const ENDUSER_ID: &str = "enduser.id";

// ── restact.* attribute keys ───────────────────────────────────────────────

const AUTH_MECHANISM: &str = "restact.auth.mechanism";
const CALLER_KIND: &str = "restact.caller.kind";
const VERB_ROUTE: &str = "restact.verb.route";
const VERB_KIND: &str = "restact.verb.kind";
const VERB_TIER: &str = "restact.verb.tier";
const INVOKE_DEPTH: &str = "restact.invoke.depth";
const INVOKE_OUTCOME: &str = "restact.invoke.outcome";
const FUEL_CONSUMED: &str = "restact.fuel.consumed";
const WORKER_EXIT: &str = "restact.worker.exit";
const CONNECTOR: &str = "restact.connector";
const EGRESS_OUTCOME: &str = "restact.egress.outcome";

/// D4: "the `validate` refusal arm ... records `__unvalidated__`, never the
/// caller's bytes" — a fixed sentinel, not derived from anything the caller
/// supplied.
pub(crate) const UNVALIDATED_CONNECTOR: &str = "__unvalidated__";

// ── span names ──────────────────────────────────────────────────────────

const SPAN_HTTP_SERVER: &str = "http.server";
const SPAN_AUTH: &str = "restact.auth";
const SPAN_INVOKE: &str = "restact.invoke";
const SPAN_WORKER: &str = "restact.worker";
const SPAN_EGRESS_CALL: &str = "restact.egress.call";

// ── enduser.id / restact.caller.kind (D4's one function per plane) ───────

/// The authenticated subject, **raw** (D4: "rides raw, in-network and
/// off-box alike" — the 2026-09-22 ruling declined an HMAC form). `None` for
/// an anonymous principal — there is no `enduser.id` for a caller with no
/// subject.
pub(crate) fn enduser_id(principal: &Principal) -> Option<&str> {
    principal.subject.as_deref()
}

/// `anonymous` / `user` / `sub-token`, derived from the principal's SHAPE
/// (`is_anonymous()`, `sub_scope`) — never from its id (D4).
pub(crate) fn caller_kind(principal: &Principal) -> &'static str {
    if principal.is_anonymous() {
        "anonymous"
    } else if principal.sub_scope.is_some() {
        "sub-token"
    } else {
        "user"
    }
}

// ── closed outcome enums, as &'static str ──────────────────────────────────

/// `restact.invoke.outcome` (D4's closed enum): `ok`, `verb-error`,
/// `policy-denied`, `fuel-exhausted`, `timeout`, `memory`, `worker-failed`,
/// `precondition-failed` — never the error message.
pub(crate) fn invoke_outcome(result: &Result<Vec<u8>, InvokeError>) -> &'static str {
    match result {
        Ok(_) => "ok",
        Err(InvokeError::Timeout) => "timeout",
        Err(InvokeError::OutOfMemory) => "memory",
        Err(InvokeError::OutOfFuel)
        | Err(InvokeError::BudgetExhausted)
        | Err(InvokeError::Quota(_)) => "fuel-exhausted",
        Err(InvokeError::Unauthorized)
        | Err(InvokeError::Forbidden(_))
        | Err(InvokeError::FunctionSideEffect(_)) => "policy-denied",
        Err(InvokeError::PreconditionFailed(_)) => "precondition-failed",
        Err(InvokeError::Remote { .. }) => "worker-failed",
        Err(InvokeError::Guest { .. })
        | Err(InvokeError::MethodMismatch(_))
        | Err(InvokeError::Composition(_))
        | Err(InvokeError::PropertyFinal(_))
        | Err(InvokeError::TooLarge(_))
        | Err(InvokeError::Trap(_))
        | Err(InvokeError::Unavailable(_))
        | Err(InvokeError::Refused { .. })
        | Err(InvokeError::NotFound) => "verb-error",
    }
}

/// `restact.worker.exit` (D4's closed enum): `ok`, `timeout`, `killed`,
/// `decode-failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerExit {
    Ok,
    Timeout,
    Killed,
    DecodeFailed,
}

impl WorkerExit {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            WorkerExit::Ok => "ok",
            WorkerExit::Timeout => "timeout",
            WorkerExit::Killed => "killed",
            WorkerExit::DecodeFailed => "decode-failed",
        }
    }
}

/// `restact.verb.kind`/`restact.verb.tier`: `function`/`action`; `wasm`/`js`.
/// `tier` is derived from whether the verb has a source representation
/// (ADR-0024's interpreted path) — `js` for every scripted verb (the only
/// interpreted tier this host runs today), `wasm` otherwise.
pub(crate) fn verb_tier(is_scripted: bool) -> &'static str {
    if is_scripted {
        "js"
    } else {
        "wasm"
    }
}

// ── span constructors + recorders ─────────────────────────────────────────
//
// Every field a span will ever carry is declared HERE, at creation, with
// `tracing::field::Empty` for anything filled in later — `tracing` requires
// a span's field set to be fixed at the callsite that creates it, so
// `record_*` below can only ever set a value for a key this module already
// declared.

/// The `http.server` span (D4): NO parent at creation (stage C attaches one
/// from an adopted context) — the tower/axum middleware layer enters this
/// immediately around `next.run(req)`.
pub(crate) fn http_server_span(method: &str, scheme: &str, server_address: &str) -> tracing::Span {
    tracing::info_span!(
        parent: None,
        SPAN_HTTP_SERVER,
        { HTTP_REQUEST_METHOD } = %method,
        { HTTP_ROUTE } = tracing::field::Empty,
        { HTTP_RESPONSE_STATUS_CODE } = tracing::field::Empty,
        { URL_SCHEME } = %scheme,
        { SERVER_ADDRESS } = %server_address,
    )
}

/// Record the matched route TEMPLATE (e.g. `ws/{id}:x`) — never called for
/// an unmatched request, so `http.route` stays absent there (D4).
pub(crate) fn record_http_route(span: &tracing::Span, route_template: &str) {
    span.record(HTTP_ROUTE, route_template);
}

pub(crate) fn record_http_status(span: &tracing::Span, status: u16) {
    span.record(HTTP_RESPONSE_STATUS_CODE, status);
}

/// The `restact.auth` span (D4).
pub(crate) fn auth_span() -> tracing::Span {
    tracing::info_span!(
        SPAN_AUTH,
        { AUTH_MECHANISM } = tracing::field::Empty,
        { CALLER_KIND } = tracing::field::Empty,
        { ENDUSER_ID } = tracing::field::Empty,
    )
}

/// Record a successful authentication: `mechanism` is `None` for an
/// anonymous caller (D4: "there is no `anonymous` mechanism value" — the
/// field stays ABSENT, not present-and-empty, which is why this only
/// `.record()`s it when `Some`).
pub(crate) fn record_auth_success(
    span: &tracing::Span,
    principal: &Principal,
    mechanism: Option<&'static str>,
) {
    if let Some(m) = mechanism {
        span.record(AUTH_MECHANISM, m);
    }
    span.record(CALLER_KIND, caller_kind(principal));
    if let Some(id) = enduser_id(principal) {
        span.record(ENDUSER_ID, id);
    }
}

/// The `restact.invoke` span (D4): created at the `Executor::invoke` seam
/// (the request root, `depth = 0`) and at the `compose.invoke` host-function
/// boundary (a composed sub-invocation, `depth = call_stack.len()` at the
/// moment of composing — the outer frame is already on the stack, so that
/// length IS the new frame's depth). `route_pattern` is always the DEPLOYED
/// pattern (e.g. `ws/{id}:x`), never a concrete instance path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn invoke_span(
    route_pattern: &str,
    kind: &'static str,
    tier: &'static str,
    depth: u32,
    caller_kind: &'static str,
) -> tracing::Span {
    tracing::info_span!(
        SPAN_INVOKE,
        { VERB_ROUTE } = %route_pattern,
        { VERB_KIND } = kind,
        { VERB_TIER } = tier,
        { INVOKE_DEPTH } = depth,
        { CALLER_KIND } = caller_kind,
        { INVOKE_OUTCOME } = tracing::field::Empty,
        { FUEL_CONSUMED } = tracing::field::Empty,
    )
}

pub(crate) fn record_invoke_outcome(span: &tracing::Span, outcome: &'static str) {
    span.record(INVOKE_OUTCOME, outcome);
}

pub(crate) fn record_invoke_fuel(span: &tracing::Span, fuel_consumed: u64) {
    span.record(FUEL_CONSUMED, fuel_consumed);
}

/// The `restact.worker` span (D4): wraps the process-isolation spawn/wait
/// (`process_exec.rs`'s `run_in_worker`).
pub(crate) fn worker_span() -> tracing::Span {
    tracing::info_span!(SPAN_WORKER, { WORKER_EXIT } = tracing::field::Empty,)
}

pub(crate) fn record_worker_exit(span: &tracing::Span, exit: WorkerExit) {
    span.record(WORKER_EXIT, exit.as_str());
}

/// The `restact.egress.call` span (D4): wraps `egress.rs`'s `dispatch`.
/// `connector` starts `Empty` — the `validate` refusal arm records
/// [`UNVALIDATED_CONNECTOR`] (never the caller's bytes); a validated call
/// records the resolved connector id.
pub(crate) fn egress_call_span() -> tracing::Span {
    tracing::info_span!(
        SPAN_EGRESS_CALL,
        { CONNECTOR } = tracing::field::Empty,
        { EGRESS_OUTCOME } = tracing::field::Empty,
    )
}

pub(crate) fn record_egress_connector(span: &tracing::Span, connector: &str) {
    span.record(CONNECTOR, connector);
}

pub(crate) fn record_egress_outcome(span: &tracing::Span, outcome: &'static str) {
    span.record(EGRESS_OUTCOME, outcome);
}

// ── pre-existing `restact.`-prefixed LOG-LINE prefixes ─────────────────────
//
// NOT attribute keys, and not part of the D4 facade this file otherwise
// implements: these are the pre-B.5 `"restact.<component> <event> k=v …"`
// diagnostic-line convention several modules already used (`eprintln!`
// prefixes, one `tracing` event `target:`) before this ADR existed. They are
// collected here — the ONE file the structural pin
// (`spans_tests.rs::no_restact_dotted_literal_exists_outside_the_facade_file`)
// excludes — purely so that crude, file-wide `"restact.` scan sees exactly
// one occurrence of each, at its point of definition. Each constant's own
// call site interpolates it rather than spelling the literal again.
pub(crate) const LOG_READ_SET: &str = "restact.read_set";
pub(crate) const LOG_PG_REGISTRATIONS: &str = "restact.pg.registrations";
pub(crate) const LOG_READYZ: &str = "restact.readyz";
pub(crate) const TARGET_ACCESS: &str = "restact.access";
// These four are read only from `pg/mod.rs` and `pg/shared.rs`, both under
// `mod pg;`'s `#[cfg(feature = "postgres")]` — cfg'd the same way here so a
// default (non-`postgres`) build doesn't see them as dead code.
#[cfg(feature = "postgres")]
pub(crate) const LOG_PG_PRUNE: &str = "restact.pg.prune";
#[cfg(feature = "postgres")]
pub(crate) const LOG_PG: &str = "restact.pg";
#[cfg(feature = "postgres")]
pub(crate) const LOG_PG_IDEMPOTENCY: &str = "restact.pg.idempotency";
#[cfg(feature = "postgres")]
pub(crate) const LOG_PG_QUOTA: &str = "restact.pg.quota";
pub(crate) const LOG_QUERY: &str = "restact.query";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_kind_covers_the_three_shapes() {
        assert_eq!(caller_kind(&Principal::anonymous()), "anonymous");
        let user = Principal {
            subject: Some("alice".to_string()),
            ..Default::default()
        };
        assert_eq!(caller_kind(&user), "user");
        let sub = Principal {
            subject: Some("alice".to_string()),
            sub_scope: Some(crate::auth::SubScope {
                prefix: "ws/1".to_string(),
                read_only: true,
            }),
            ..Default::default()
        };
        assert_eq!(caller_kind(&sub), "sub-token");
    }

    #[test]
    fn enduser_id_is_none_for_anonymous_and_raw_subject_otherwise() {
        assert_eq!(enduser_id(&Principal::anonymous()), None);
        let user = Principal {
            subject: Some("alice".to_string()),
            ..Default::default()
        };
        assert_eq!(enduser_id(&user), Some("alice"));
    }

    #[test]
    fn invoke_outcome_ok_on_success() {
        assert_eq!(invoke_outcome(&Ok(Vec::new())), "ok");
    }

    #[test]
    fn worker_exit_as_str_matches_the_closed_enum() {
        assert_eq!(WorkerExit::Ok.as_str(), "ok");
        assert_eq!(WorkerExit::Timeout.as_str(), "timeout");
        assert_eq!(WorkerExit::Killed.as_str(), "killed");
        assert_eq!(WorkerExit::DecodeFailed.as_str(), "decode-failed");
    }
}
