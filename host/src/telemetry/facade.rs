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
use crate::egress::{EgressError, MediatedResponse};
use crate::wasm_exec::InvokeError;

// ── semconv attribute keys (D4's allowlist table, first row) ──────────────

const HTTP_REQUEST_METHOD: &str = "http.request.method";
/// Widened to `pub(crate)` (ADR-0100 D6): the ONLY non-`otlp`
/// consumer is `telemetry.rs`'s hand-written log appender, which reads this
/// SAME constant — never a second `"http.route"` literal — to find the
/// field name on the `http.server` span whose value it copies onto a log
/// record's attribute (D6 amendment §6-6).
pub(crate) const HTTP_ROUTE: &str = "http.route";
const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
const URL_SCHEME: &str = "url.scheme";
const SERVER_ADDRESS: &str = "server.address";
/// Widened to `pub(crate)` for the same reason as [`HTTP_ROUTE`] above — the
/// log appender's ONLY spelling of the `enduser.id` field name.
pub(crate) const ENDUSER_ID: &str = "enduser.id";

// ── restact.* attribute keys ───────────────────────────────────────────────

const AUTH_MECHANISM: &str = "restact.auth.mechanism";
const AUTH_OUTCOME: &str = "restact.auth.outcome";
pub(crate) const CALLER_KIND: &str = "restact.caller.kind";
/// ADR-0109 D9: the delegated actor and the grant id on the auth span (and the
/// log appender's carried copy). Operator telemetry only; NEVER a metric
/// attribute (cardinality), which `adr0100_deleg_attrs_not_metric.rs` pins.
pub(crate) const AUTH_ACTOR: &str = "restact.auth.actor";
pub(crate) const AUTH_GRANT_ID: &str = "restact.auth.grant_id";
/// Widened to `pub(crate)` for the same reason as [`HTTP_ROUTE`] above.
pub(crate) const VERB_ROUTE: &str = "restact.verb.route";
const VERB_KIND: &str = "restact.verb.kind";
const VERB_TIER: &str = "restact.verb.tier";
const INVOKE_DEPTH: &str = "restact.invoke.depth";
const INVOKE_OUTCOME: &str = "restact.invoke.outcome";
const FUEL_CONSUMED: &str = "restact.fuel.consumed";
const WORKER_EXIT: &str = "restact.worker.exit";
const CONNECTOR: &str = "restact.connector";
const EGRESS_OUTCOME: &str = "restact.egress.outcome";
const POLICY_DECISION: &str = "restact.policy.decision";
const POLICY_REASON: &str = "restact.policy.reason";
const STORE_BACKEND: &str = "restact.store.backend";
const STORE_OP: &str = "restact.store.op";
const AGENT_TURN_ID: &str = "restact.agent.turn_id";
/// ADR-0100 C.8 (D8): whether an exported `http.server` root's parent came
/// from an adopted inbound `traceparent` (`"remote"`) or is the host's own
/// local decision (`"local"` — anonymous, a link only, no inbound context at
/// all, or the R2 per-root overflow fallback). Minted by the graft
/// mechanism (`telemetry.rs`, the ONE module allowed to touch OTel types)
/// directly onto the exported `SpanData`, never through a `tracing` span
/// field — so this key is spelled here (D4's single-mint home) but recorded
/// in `telemetry.rs`.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) const PARENT_SOURCE: &str = "restact.trace.parent_source";
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) const PARENT_SOURCE_REMOTE: &str = "remote";
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) const PARENT_SOURCE_LOCAL: &str = "local";

/// D4: "the `validate` refusal arm ... records `__unvalidated__`, never the
/// caller's bytes" — a fixed sentinel, not derived from anything the caller
/// supplied.
pub(crate) const UNVALIDATED_CONNECTOR: &str = "__unvalidated__";

/// ADR-0100 review B1: `restact.verb.lifecycle`'s `restact.verb.route` label
/// is the registry's rendered PATTERN, resolved before this fixed sentinel's
/// caller ever gets to choose otherwise. Recorded instead of the caller's raw
/// text whenever nothing resolved BEFORE this metric point is recorded — an
/// upload that never became a successful deploy (401/400/409/413/…, so there
/// is no deployed pattern to report), or a property/rollback op whose route
/// never resolved to a deployed verb (404). Mirrors [`UNVALIDATED_CONNECTOR`]:
/// a fixed value, never derived from anything a caller supplied — in
/// particular never the caller's concrete object path.
pub(crate) const UNRESOLVED_ROUTE: &str = "__unresolved__";

// ── span names ──────────────────────────────────────────────────────────

/// Widened to `pub(crate)` (ADR-0100 D6): the log appender
/// identifies the request-root span it may write `http.route`/`enduser.id`
/// onto by comparing a span's NAME against this constant — never a second
/// `"http.server"` literal.
pub(crate) const SPAN_HTTP_SERVER: &str = "http.server";
/// Widened to `pub(crate)` for the same reason as [`SPAN_HTTP_SERVER`]
/// above — the log appender's ONLY spelling of the `restact.auth` span name,
/// used to find where `enduser.id` is first recorded (the span closes
/// before the access-log event fires, so its value must be carried onto an
/// ancestor that outlives it).
pub(crate) const SPAN_AUTH: &str = "restact.auth";
/// Widened to `pub(crate)` for the same reason as [`SPAN_HTTP_SERVER`]
/// above — the log appender's ONLY spelling of the `restact.invoke` span
/// name, used to capture `restact.verb.route` at span CREATION (the field is
/// never re-recorded afterward).
pub(crate) const SPAN_INVOKE: &str = "restact.invoke";
const SPAN_WORKER: &str = "restact.worker";
const SPAN_EGRESS_CALL: &str = "restact.egress.call";
const SPAN_POLICY: &str = "restact.policy";
const SPAN_STORE_OP: &str = "restact.store.op";
const SPAN_VERB_DEPLOY: &str = "restact.verb.deploy";
const SPAN_VERB_PROPERTY: &str = "restact.verb.property";
const SPAN_VERB_ROLLBACK: &str = "restact.verb.rollback";
const SPAN_OBJECT_DELETE: &str = "restact.object.delete";
const SPAN_SCHEDULE_FIRE: &str = "restact.schedule.fire";
const SPAN_SUBSCRIPTION_DELIVER: &str = "restact.subscription.deliver";
/// Widened to `pub(crate)` (ADR-0100 C.8): the log appender's ONLY spelling
/// of the `restact.mcp.call_tool` span name, used to carry `enduser.id` onto
/// its own extension (MCP has no dedicated `restact.auth` child span).
pub(crate) const SPAN_MCP_CALL_TOOL: &str = "restact.mcp.call_tool";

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

/// [`caller_kind`] for an authenticated request: `delegated` (ADR-0109 D9,
/// amending ADR-0100 D4's closed list) when the request ran under a delegation
/// record, else the principal's shape. Derived from the record, never the id.
pub(crate) fn caller_kind_for(
    principal: &Principal,
    deleg: Option<&crate::delegation::Delegation>,
) -> &'static str {
    if deleg.is_some() {
        "delegated"
    } else {
        caller_kind(principal)
    }
}

/// [`caller_kind`] for an invoke inside a request: `delegated` when the request
/// path marked this invocation delegated (`delegation::with_invoke_delegated`),
/// else the principal's shape. Composed hops of a delegated request share it.
pub(crate) fn caller_kind_in_request(principal: &Principal) -> &'static str {
    if crate::delegation::invoke_delegated() {
        "delegated"
    } else {
        caller_kind(principal)
    }
}

// ── closed outcome enums, as &'static str ──────────────────────────────────

/// `restact.invoke.outcome` (D4's closed enum): `ok`, `verb-error`,
/// `policy-denied`, `fuel-exhausted`, `timeout`, `memory`, `worker-failed`,
/// `precondition-failed` — never the error message. Symmetric with
/// [`WorkerExit`] rather than a bare `&'static str`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InvokeOutcome {
    Ok,
    VerbError,
    PolicyDenied,
    FuelExhausted,
    Timeout,
    Memory,
    WorkerFailed,
    PreconditionFailed,
}

impl InvokeOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            InvokeOutcome::Ok => "ok",
            InvokeOutcome::VerbError => "verb-error",
            InvokeOutcome::PolicyDenied => "policy-denied",
            InvokeOutcome::FuelExhausted => "fuel-exhausted",
            InvokeOutcome::Timeout => "timeout",
            InvokeOutcome::Memory => "memory",
            InvokeOutcome::WorkerFailed => "worker-failed",
            InvokeOutcome::PreconditionFailed => "precondition-failed",
        }
    }

    /// The inverse of [`Self::as_str`]: parses a tag string back into the
    /// enum, `None` for anything not in the closed set. `WireResponse.outcome`
    /// (`process_exec.rs`) is typed as [`crate::process_exec::WireOutcomeTag`],
    /// the wire twin of this enum, which does its own `#[serde(other)]`
    /// unknown-tag handling at deserialize time rather than going through
    /// this string parser — production code no longer calls this directly;
    /// it is kept `#[cfg(test)]` as the plain str↔enum mapping the
    /// closed-set tests below exercise.
    #[cfg(test)]
    pub(crate) fn from_wire_tag(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(InvokeOutcome::Ok),
            "verb-error" => Some(InvokeOutcome::VerbError),
            "policy-denied" => Some(InvokeOutcome::PolicyDenied),
            "fuel-exhausted" => Some(InvokeOutcome::FuelExhausted),
            "timeout" => Some(InvokeOutcome::Timeout),
            "memory" => Some(InvokeOutcome::Memory),
            "worker-failed" => Some(InvokeOutcome::WorkerFailed),
            "precondition-failed" => Some(InvokeOutcome::PreconditionFailed),
            _ => None,
        }
    }
}

pub(crate) fn invoke_outcome(result: &Result<Vec<u8>, InvokeError>) -> InvokeOutcome {
    match result {
        Ok(_) => InvokeOutcome::Ok,
        Err(InvokeError::Timeout) => InvokeOutcome::Timeout,
        Err(InvokeError::OutOfMemory) => InvokeOutcome::Memory,
        Err(InvokeError::OutOfFuel)
        | Err(InvokeError::BudgetExhausted)
        | Err(InvokeError::Quota(_)) => InvokeOutcome::FuelExhausted,
        Err(InvokeError::Unauthorized)
        | Err(InvokeError::Forbidden(_))
        | Err(InvokeError::FunctionSideEffect(_)) => InvokeOutcome::PolicyDenied,
        Err(InvokeError::PreconditionFailed(_)) => InvokeOutcome::PreconditionFailed,
        // `Remote{code,..}` (returned by a process-isolated worker,
        // `process_exec.rs`) is reachable ONLY through `host_err`'s
        // `"internal"` sentinel — every OTHER case
        // classified by `code` (a guest's own chosen code, an execute
        // refusal, a busy loop) is tagged NATIVELY, in-process, on the
        // worker, via `invoke_outcome`/`wire_tag_for` and sent on the wire,
        // before it is ever flattened to this `code` string — so this arm
        // never actually sees any of those cases; it only ever runs for a
        // genuine HOST-side failure (`process_exec.rs`'s `host_err`, minted
        // only for spawn/stdout/wait/reader-panic plumbing failures — see
        // `WorkerExit::SpawnFailed` and `decode-failed`). `code` itself
        // carries no information this arm still needs, so it is not bound.
        Err(InvokeError::Remote { .. }) => InvokeOutcome::WorkerFailed,
        Err(InvokeError::Guest { .. })
        | Err(InvokeError::MethodMismatch(_))
        | Err(InvokeError::Composition(_))
        | Err(InvokeError::PropertyFinal(_))
        | Err(InvokeError::TooLarge(_))
        | Err(InvokeError::Trap(_))
        | Err(InvokeError::Unavailable(_))
        | Err(InvokeError::Busy { .. })
        | Err(InvokeError::Superseded(_))
        | Err(InvokeError::Internal(_))
        | Err(InvokeError::Refused { .. })
        | Err(InvokeError::BadRequest(_))
        | Err(InvokeError::NotFound)
        | Err(InvokeError::VerbNotDeployed) => InvokeOutcome::VerbError,
    }
}

/// The WORKER's tag computation, extracted to ONE function so the
/// `RESTACT_WORKER` path (`worker.rs`'s `run_worker`) and the oracle pin
/// (`b1_oracle_isolated_outcome_matches_in_process_for_every_native_class`
/// below) call the SAME code, rather than the oracle re-implementing
/// `invoke_outcome(&result)` as its own copy — a copy pins only that two
/// independent implementations happen to agree today, never that the real
/// worker call site keeps calling it. Returns the WIRE type directly
/// (`WireResponse.outcome`'s serde enum), not a bare string: the worker's
/// `run_worker` stores this straight onto the wire struct, so the tag can
/// only ever be one of the closed set `WireOutcomeTag` declares.
pub(crate) fn wire_tag_for(result: &Result<Vec<u8>, InvokeError>) -> crate::process_exec::WireOutcomeTag {
    crate::process_exec::WireOutcomeTag::from_invoke_outcome(invoke_outcome(result))
}

/// `restact.worker.exit` (D4's closed enum): `ok`, `timeout`, `killed`,
/// `decode-failed`, `spawn-failed` (reserved for
/// `Command::spawn`/stdout-take/`wait`/reader failures — a process that
/// never ran, or one whose plumbing broke before the parent could observe
/// ANY output from it — distinct from `decode-failed`, which means a process
/// exited cleanly but its stdout was not valid `WireResponse` JSON). A
/// stdin-write failure is deliberately NOT in that list: by the time a
/// write to the child can fail, the child already spawned, so its exit is
/// classified from what it actually did, never folded into `spawn-failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerExit {
    Ok,
    Timeout,
    Killed,
    DecodeFailed,
    SpawnFailed,
}

impl WorkerExit {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            WorkerExit::Ok => "ok",
            WorkerExit::Timeout => "timeout",
            WorkerExit::Killed => "killed",
            WorkerExit::DecodeFailed => "decode-failed",
            WorkerExit::SpawnFailed => "spawn-failed",
        }
    }
}

/// `restact.verb.kind`/`restact.verb.tier`: `function`/`action`; `wasm`/`js`/`py`.
/// `tier` is derived from the deployed verb's `source_media_type`: `wasm` for
/// `"application/wasm"`, `py` for `"text/x-python"`, and `js` for anything
/// else (the JavaScript tier is the remaining interpreted source). The set is
/// closed, so a caller-chosen media type can never mint a new label value.
/// The predicate lives HERE, in the facade, not spelled out at each call
/// site — every telemetry call site passes the raw `source_media_type`
/// straight through.
pub(crate) fn verb_tier(source_media_type: &str) -> &'static str {
    match source_media_type {
        "application/wasm" => "wasm",
        "text/x-python" => "py",
        _ => "js",
    }
}

// ── span constructors + recorders ─────────────────────────────────────────
//
// Every field a span will ever carry is declared HERE, at creation, with
// `tracing::field::Empty` for anything filled in later — `tracing` requires
// a span's field set to be fixed at the callsite that creates it, so
// `record_*` below can only ever set a value for a key this module already
// declared.

/// `server.address` is recorded ONLY when the raw `Host`
/// header VALUE parses as `host[:port]` — host is DNS-label characters
/// (alnum + hyphen per label, dot-separated) or a bracketed IPv6 literal,
/// total length ≤ 253 bytes; otherwise the field is ABSENT (never truncated,
/// never the raw unvalidated bytes). This is the ONE facade function that
/// takes caller-controlled bytes as input (every other function here takes a
/// closed enum, a `&Principal`, or an already-validated value) — it exists
/// only to VALIDATE those bytes down to a bounded, grammar-checked string or
/// `None`; it mints no key and is called from the middleware before the span
/// is even created.
pub(crate) fn server_address(host_header: &str) -> Option<&str> {
    if host_header.is_empty() || host_header.len() > 253 {
        return None;
    }
    let valid = if let Some(rest) = host_header.strip_prefix('[') {
        match rest.find(']') {
            Some(close) => {
                let literal = &rest[..close];
                let after = &rest[close + 1..];
                is_ipv6_literal(literal)
                    && match after.strip_prefix(':') {
                        Some(port) => is_valid_port(port),
                        None => after.is_empty(),
                    }
            }
            None => false,
        }
    } else {
        match host_header.matches(':').count() {
            0 => is_dns_or_ipv4_host(host_header),
            // `matches(':').count() == 1` guarantees `split_once` finds one —
            // `None` is unreachable, but `clippy::expect_used` (workspace
            // `Cargo.toml`) still bans `.expect()`, so the unreachable arm
            // falls back to `false` (refused, never a panic) instead.
            1 => match host_header.split_once(':') {
                Some((h, p)) => is_dns_or_ipv4_host(h) && is_valid_port(p),
                None => false,
            },
            // An unbracketed literal with more than one colon is ambiguous
            // (bare IPv6 must be bracketed per RFC 3986) — refused, never
            // guessed at.
            _ => false,
        }
    };
    valid.then_some(host_header)
}

fn is_valid_port(p: &str) -> bool {
    !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
}

fn is_ipv6_literal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
}

fn is_dns_or_ipv4_host(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    s.split('.').all(|label| {
        !label.is_empty()
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    })
}

/// `http.request.method` onto semconv's closed set
/// of the nine standard HTTP methods verbatim, else `_OTHER` — never the
/// caller's raw bytes (semconv: an unknown method **MUST** be recorded as
/// `_OTHER`).
fn http_method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "CONNECT" => "CONNECT",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "PATCH" => "PATCH",
        _ => "_OTHER",
    }
}

/// `url.scheme` is `http`/`https` only — any other
/// value (a bogus/attacker-chosen scheme) is `None`, meaning the field is
/// left ABSENT rather than recorded verbatim (never a metric-label-unsafe,
/// unbounded string).
fn url_scheme(scheme: &str) -> Option<&'static str> {
    match scheme {
        "http" => Some("http"),
        "https" => Some("https"),
        _ => None,
    }
}

/// The `http.server` span (D4): NO parent at creation (stage C attaches one
/// from an adopted context) — the tower/axum middleware layer enters this
/// immediately around `next.run(req)`. `server_address` field starts EMPTY —
/// call [`record_server_address`] with the ALREADY I1-validated value (see
/// [`server_address`] above); the middleware never has a validated value
/// before the span exists, so recording is a separate step, matching
/// `http.route`'s own creation-then-record shape below. `method`/`scheme`
/// are derived onto their closed
/// sets HERE, in the facade, before either ever reaches a span field —
/// `method` is always recorded (falling back to `_OTHER`); `scheme` starts
/// EMPTY and is recorded only when it validates to `http`/`https`, the same
/// creation-then-record shape as `server_address`.
pub(crate) fn http_server_span(method: &str, scheme: &str) -> tracing::Span {
    let method = http_method(method);
    let scheme = url_scheme(scheme);
    let span = tracing::info_span!(
        parent: None,
        SPAN_HTTP_SERVER,
        { HTTP_REQUEST_METHOD } = %method,
        { HTTP_ROUTE } = tracing::field::Empty,
        { HTTP_RESPONSE_STATUS_CODE } = tracing::field::Empty,
        { URL_SCHEME } = tracing::field::Empty,
        { SERVER_ADDRESS } = tracing::field::Empty,
    );
    if let Some(scheme) = scheme {
        span.record(URL_SCHEME, scheme);
    }
    span
}

/// Record `server.address` — ABSENT (never called) when [`server_address`]
/// returned `None` for the request's raw `Host` header.
pub(crate) fn record_server_address(span: &tracing::Span, address: &str) {
    span.record(SERVER_ADDRESS, address);
}

/// Record the matched route TEMPLATE (e.g. `ws/{id}:x`) — never called for
/// an unmatched request, so `http.route` stays absent there (D4).
pub(crate) fn record_http_route(span: &tracing::Span, route_template: &str) {
    span.record(HTTP_ROUTE, route_template);
}

pub(crate) fn record_http_status(span: &tracing::Span, status: u16) {
    span.record(HTTP_RESPONSE_STATUS_CODE, status);
}

/// The `restact.auth` span (D4). `restact.auth.outcome`:
/// `ok`/`rejected` — recorded on EVERY path (unlike `mechanism`/`caller.kind`/
/// `enduser.id`, which stay empty on a failed authentication), so a rejected
/// auth is no longer an empty span. `restact.agent.turn_id` (D4/D8,
/// orchestrator ruling): starts Empty; [`record_turn_id`] records it only for
/// a non-anonymous principal whose `X-Restact-Turn-Id` header value passes
/// the grammar.
pub(crate) fn auth_span() -> tracing::Span {
    tracing::info_span!(
        SPAN_AUTH,
        { AUTH_MECHANISM } = tracing::field::Empty,
        { CALLER_KIND } = tracing::field::Empty,
        { ENDUSER_ID } = tracing::field::Empty,
        { AUTH_OUTCOME } = tracing::field::Empty,
        { AGENT_TURN_ID } = tracing::field::Empty,
        { AUTH_ACTOR } = tracing::field::Empty,
        { AUTH_GRANT_ID } = tracing::field::Empty,
    )
}

/// Record a successful authentication: `mechanism` is `None` for an
/// anonymous caller (D4: "there is no `anonymous` mechanism value" — the
/// field stays ABSENT, not present-and-empty, which is why this only
/// `.record()`s it when `Some`). Always records `restact.auth.outcome=ok`
/// (M8) — the ONE call site for a successful authentication.
pub(crate) fn record_auth_success(
    span: &tracing::Span,
    principal: &Principal,
    mechanism: Option<&'static str>,
    deleg: Option<&crate::delegation::Delegation>,
) {
    // `restact.caller.kind` is ALSO a declared field of
    // `restact.invoke` (`invoke_span` above). This function writes onto
    // whatever span its caller passes as `current()` — today that is one of:
    // `restact.auth` (the `/v1/{*path}` dispatch path and `upload_module`,
    // each of which mints its own); `http.server` (B3 made it ROUTER-WIDE, so
    // it is ambient-current for every embedder-registered custom/native
    // route's `authenticate_request` call in `custom_routes.rs`'s generic `on(...)`
    // wrapper — a route with no dedicated `restact.auth` span, exactly the
    // "static/custom route" case this comment originally described as
    // `Span::none()`); `restact.mcp.call_tool` (`mcp_facet.rs`'s `call_tool`
    // enters this span BEFORE `call_tool_impl` runs its own
    // `authenticate_request` call — the MCP transport is owned by the `rmcp`
    // SDK, which calls our `call_tool` trait method directly, so there is no
    // seam to hoist auth out of the span the way `upload_module` was fixed
    // to do); or the disabled `Span::none()` itself (recording off
    // entirely). `http_server_span`/`mcp_call_tool_span` each declare NO
    // auth-overlapping field, so `.record()`ing onto either is a documented
    // no-op, same as `None` — widening this allowlist to include them does
    // not weaken the guard. Found live: BEFORE `restact.mcp.call_tool` was
    // added here, this assert fired inside a tokio task the `rmcp` SDK
    // spawns per tool call; the panic never propagated to the test's own
    // task, so the symptom was an indefinite HANG (the caller waiting on a
    // response the panicked task never sent), not a `FAILED` — a
    // `debug_assert!` panic's visibility depends on which task it unwinds.
    // A FUTURE call site that authenticates while an `restact.invoke` (or
    // `restact.verb.deploy`/`.property`/`.rollback`) span is current would
    // silently overwrite THAT span's `restact.caller.kind` instead — this
    // assertion still catches that. Debug builds only (a `record` on the
    // wrong span is a caller bug, not a runtime fault worth paying for in
    // release).
    debug_assert!(
        match span.metadata() {
            None => true,
            Some(m) => {
                m.name() == SPAN_AUTH
                    || m.name() == SPAN_HTTP_SERVER
                    || m.name() == SPAN_MCP_CALL_TOOL
            }
        },
        "record_auth_success must be called with the restact.auth span current, the router-wide \
         http.server span current, the restact.mcp.call_tool span current (none of which declare \
         an auth-overlapping field, so recording onto them is a no-op), or no span current — got \
         {:?}",
        span.metadata().map(|m| m.name())
    );
    if let Some(m) = mechanism {
        span.record(AUTH_MECHANISM, m);
    }
    span.record(CALLER_KIND, caller_kind_for(principal, deleg));
    if let Some(id) = enduser_id(principal) {
        span.record(ENDUSER_ID, id);
    }
    // ADR-0109 D9: the delegated actor and the grant id. Auth span only: the
    // span-level fields never become a metric attribute.
    if let Some(d) = deleg {
        span.record(AUTH_ACTOR, d.actor.as_str());
        span.record(AUTH_GRANT_ID, d.grant.as_str());
    }
    span.record(AUTH_OUTCOME, "ok");
}

/// Record a REJECTED authentication: a failed auth
/// attempt still gets `restact.auth.outcome=rejected` — no other field is
/// filled in (there is no successfully-resolved principal to derive
/// `caller.kind`/`enduser.id`/`mechanism` from).
pub(crate) fn record_auth_rejected(span: &tracing::Span) {
    span.record(AUTH_OUTCOME, "rejected");
}

/// D4/D8 : `restact.agent.turn_id` is accepted
/// from the `X-Restact-Turn-Id` request header ONLY for a non-anonymous
/// principal, grammar `^[A-Za-z0-9_-]{1,64}$` — a non-matching or over-long
/// value leaves the field ABSENT, never truncated or substituted.
pub(crate) const TURN_ID_HEADER: &str = "x-restact-turn-id";

pub(crate) fn record_turn_id(span: &tracing::Span, principal: &Principal, raw_value: Option<&str>) {
    if principal.is_anonymous() {
        return;
    }
    let Some(v) = raw_value else { return };
    if is_valid_turn_id(v) {
        span.record(AGENT_TURN_ID, v);
    }
}

fn is_valid_turn_id(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The `restact.invoke` span (D4): created at the `Executor::invoke` seam
/// (the request root, `depth = 0`) and at the `compose.invoke` host-function
/// boundary (a composed sub-invocation, `depth = call_stack.len()` at the
/// moment of composing — the outer frame is already on the stack, so that
/// length IS the new frame's depth). `route_pattern` is always the DEPLOYED
/// pattern (e.g. `ws/{id}:x`), never a concrete instance path.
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

pub(crate) fn record_invoke_outcome(span: &tracing::Span, outcome: InvokeOutcome) {
    span.record(INVOKE_OUTCOME, outcome.as_str());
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

/// `restact.egress.outcome` (ADR-0100 D4, ADR-0094 D9's outcome taxonomy): a
/// closed enum — the same pattern `InvokeOutcome`/`WorkerExit` use
/// (`record_egress_outcome` took a bare `&'static str` before this, so any
/// string could reach the field type-unchecked). Every `EgressError::code`
/// is already a fixed `&'static str` constant `egress.rs` alone defines —
/// this is a type layer over an already-closed taxonomy, never a new source
/// of truth, and `Other` is a defensive catch-all (never expected to be
/// hit; `egress.rs` mints no code outside this list, `llm.rs`'s kind-mismatch included) rather than a panic,
/// the same reasoning behind `WireOutcomeTag`'s `Unknown` fallback variant: a
/// `&'static str` origin can't be proven exhaustive at compile time the way
/// a native Rust enum (`InvokeError`) can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EgressOutcome {
    Ok,
    SecretNotDeclared,
    SecretNotBound,
    SecretNotMount,
    SecretDenied,
    SecretTooShort,
    SecretNotUtf8,
    SecretUnresolvable,
    SpliceSlotConflict,
    SpliceBodyNotJson,
    EgressDenied,
    EgressConnectorInvalid,
    EgressConnectorUngoverned,
    EgressNotAllowed,
    EgressBlockedAddress,
    EgressRedirectRefused,
    Quota,
    EgressBoundsExceeded,
    EgressUpstreamError,
    PlaceholderInCallerData,
    ConnectorBirthUngoverned,
    Unavailable,
    InvalidInput,
    Internal,
    ConnectorKindMismatch,
    /// Defensive catch-all — see the doc comment above.
    Other(&'static str),
}

impl EgressOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            EgressOutcome::Ok => "ok",
            EgressOutcome::SecretNotDeclared => "secret-not-declared",
            EgressOutcome::SecretNotBound => "secret-not-bound",
            EgressOutcome::SecretNotMount => "secret-not-mount",
            EgressOutcome::SecretDenied => "secret-denied",
            EgressOutcome::SecretTooShort => "secret-too-short",
            EgressOutcome::SecretNotUtf8 => "secret-not-utf8",
            EgressOutcome::SecretUnresolvable => "secret-unresolvable",
            EgressOutcome::SpliceSlotConflict => "splice-slot-conflict",
            EgressOutcome::SpliceBodyNotJson => "splice-body-not-json",
            EgressOutcome::EgressDenied => "egress-denied",
            EgressOutcome::EgressConnectorInvalid => "egress-connector-invalid",
            EgressOutcome::EgressConnectorUngoverned => "egress-connector-ungoverned",
            EgressOutcome::EgressNotAllowed => "egress-not-allowed",
            EgressOutcome::EgressBlockedAddress => "egress-blocked-address",
            EgressOutcome::EgressRedirectRefused => "egress-redirect-refused",
            EgressOutcome::Quota => "quota",
            EgressOutcome::EgressBoundsExceeded => "egress-bounds-exceeded",
            EgressOutcome::EgressUpstreamError => "egress-upstream-error",
            EgressOutcome::PlaceholderInCallerData => "placeholder-in-caller-data",
            EgressOutcome::ConnectorBirthUngoverned => "connector-birth-ungoverned",
            EgressOutcome::Unavailable => "unavailable",
            EgressOutcome::InvalidInput => "invalid-input",
            EgressOutcome::Internal => "internal",
            EgressOutcome::ConnectorKindMismatch => "connector-kind-mismatch",
            EgressOutcome::Other(code) => code,
        }
    }

    fn from_code(code: &'static str) -> Self {
        match code {
            "secret-not-declared" => EgressOutcome::SecretNotDeclared,
            "secret-not-bound" => EgressOutcome::SecretNotBound,
            "secret-not-mount" => EgressOutcome::SecretNotMount,
            "secret-denied" => EgressOutcome::SecretDenied,
            "secret-too-short" => EgressOutcome::SecretTooShort,
            "secret-not-utf8" => EgressOutcome::SecretNotUtf8,
            "secret-unresolvable" => EgressOutcome::SecretUnresolvable,
            "splice-slot-conflict" => EgressOutcome::SpliceSlotConflict,
            "splice-body-not-json" => EgressOutcome::SpliceBodyNotJson,
            "egress-denied" => EgressOutcome::EgressDenied,
            "egress-connector-invalid" => EgressOutcome::EgressConnectorInvalid,
            "egress-connector-ungoverned" => EgressOutcome::EgressConnectorUngoverned,
            "egress-not-allowed" => EgressOutcome::EgressNotAllowed,
            "egress-blocked-address" => EgressOutcome::EgressBlockedAddress,
            "egress-redirect-refused" => EgressOutcome::EgressRedirectRefused,
            "quota" => EgressOutcome::Quota,
            "egress-bounds-exceeded" => EgressOutcome::EgressBoundsExceeded,
            "egress-upstream-error" => EgressOutcome::EgressUpstreamError,
            "placeholder-in-caller-data" => EgressOutcome::PlaceholderInCallerData,
            "connector-birth-ungoverned" => EgressOutcome::ConnectorBirthUngoverned,
            "unavailable" => EgressOutcome::Unavailable,
            "invalid-input" => EgressOutcome::InvalidInput,
            "internal" => EgressOutcome::Internal,
            "connector-kind-mismatch" => EgressOutcome::ConnectorKindMismatch,
            other => EgressOutcome::Other(other),
        }
    }
}

pub(crate) fn record_egress_outcome(span: &tracing::Span, outcome: EgressOutcome) {
    span.record(EGRESS_OUTCOME, outcome.as_str());
}

/// `restact.egress.outcome` (ADR-0100 D4): `ok` on success, or the
/// [`EgressError`]'s own reserved `code`, classified onto the closed
/// [`EgressOutcome`] enum above — never the
/// free-text `detail`. Moved INTO the facade from
/// `egress.rs` so `restact.invoke.outcome`'s twin (`invoke_outcome` above)
/// and this one share one home, per D1's single-accessor discipline.
pub(crate) fn egress_outcome(outcome: &Result<MediatedResponse, EgressError>) -> EgressOutcome {
    match outcome {
        Ok(_) => EgressOutcome::Ok,
        Err(e) => EgressOutcome::from_code(e.code),
    }
}

// ── restact.policy, restact.store.op, management + schedule + mcp ────

/// `restact.policy` (D4): ONE span per authorizing decision, at the
/// data-plane arm (the object-level `$policy.read` gate, the sub-token
/// confinement gate) AND the verb arm (the execute-policy check, the
/// object-binding gate). `restact.policy.decision` = `allow`/`deny`; on deny
/// only, `restact.policy.reason` ∈ {`object-binding`, `policy`,
/// `sub-token-scope`} (closed) — allow carries no reason.
pub(crate) fn policy_span() -> tracing::Span {
    tracing::info_span!(
        SPAN_POLICY,
        { POLICY_DECISION } = tracing::field::Empty,
        { POLICY_REASON } = tracing::field::Empty,
    )
}

/// ADR-0100 review B3: also counts `restact.policy.decisions` — folded in
/// here (rather than left to each of the ~11 call sites) so every site that
/// already calls this function, including the 7 data-plane sites in
/// `wasm_exec/data.rs` that never called `record_policy_decision` directly,
/// counts by construction. Every other call site's own explicit
/// `record_policy_decision` call is now a duplicate and has been removed.
pub(crate) fn record_policy_allow(span: &tracing::Span) {
    span.record(POLICY_DECISION, "allow");
    record_policy_decision(true, None);
}

/// `restact.policy.reason` (D4): a closed enum — pattern
/// applied here too (`record_policy_deny`
/// took a bare `&'static str` before this).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolicyDenyReason {
    ObjectBinding,
    Policy,
    SubTokenScope,
}

impl PolicyDenyReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PolicyDenyReason::ObjectBinding => "object-binding",
            PolicyDenyReason::Policy => "policy",
            PolicyDenyReason::SubTokenScope => "sub-token-scope",
        }
    }
}

/// `reason` is one of the three closed [`PolicyDenyReason`] values — never a
/// caller-derived string. Also counts `restact.policy.decisions` — see
/// [`record_policy_allow`]'s doc comment (review B3).
pub(crate) fn record_policy_deny(span: &tracing::Span, reason: PolicyDenyReason) {
    span.record(POLICY_DECISION, "deny");
    span.record(POLICY_REASON, reason.as_str());
    record_policy_decision(false, Some(reason));
}

/// `restact.store.op` (D4): `restact.store.backend` (`fs`/`pg`),
/// `restact.store.op` (`get`/`put`/`cas`/`delete`/`list`) — exactly those two
/// keys, NEVER the concrete object id/path.
pub(crate) fn store_op_span(backend: &'static str, op: &'static str) -> tracing::Span {
    tracing::info_span!(SPAN_STORE_OP, { STORE_BACKEND } = backend, { STORE_OP } = op,)
}

/// `restact.verb.deploy` (D4): wraps `management.rs`'s `upload_module`.
pub(crate) fn verb_deploy_span() -> tracing::Span {
    tracing::info_span!(SPAN_VERB_DEPLOY)
}

/// `restact.verb.property` (D4): wraps `management.rs`'s `property_op`
/// (`code`/`policy`/`meta`/`props` — every non-`rollback` property access;
/// `rollback` gets its own span below).
pub(crate) fn verb_property_span() -> tracing::Span {
    tracing::info_span!(SPAN_VERB_PROPERTY)
}

/// `restact.verb.rollback` (D4): wraps the `("rollback", POST)` arm.
pub(crate) fn verb_rollback_span() -> tracing::Span {
    tracing::info_span!(SPAN_VERB_ROLLBACK)
}

/// `restact.object.delete` (D4): ONLY for a `DELETE /v1/<obj>` whose object
/// binds a verb (the coupled-mode cascade) — a plain object delete gets no
/// such span (paired negative control).
pub(crate) fn object_delete_span() -> tracing::Span {
    tracing::info_span!(SPAN_OBJECT_DELETE)
}

/// `restact.schedule.fire` (D4): a ROOT span per tick — `parent: None`, the
/// ONE other root besides `http.server` (D4's "Other roots and subsystem
/// spans").
pub(crate) fn schedule_fire_span() -> tracing::Span {
    tracing::info_span!(parent: None, SPAN_SCHEDULE_FIRE)
}

/// `restact.subscription.deliver` (D4): a ROOT span
/// per delivery — `parent: None`, `restact.schedule.fire`'s sibling on D4's
/// "Other roots" list (previously subscription delivery minted no span at
/// all).
pub(crate) fn subscription_deliver_span() -> tracing::Span {
    tracing::info_span!(parent: None, SPAN_SUBSCRIPTION_DELIVER)
}

/// ADR-0100 C.8 pin 10 — the async continuation's OWN root (`parent: None`):
/// a `202` kickoff's `http.server` ends at the response; the background
/// continuation is a NEW trace that `follows_from` (a link, never a parent)
/// the kickoff — see `telemetry::new_async_root_linked_to_kickoff`, which
/// creates this span and adds that link before it is ever entered.
pub(crate) fn async_continuation_span() -> tracing::Span {
    tracing::info_span!(parent: None, "restact.async.continuation")
}

/// ADR-0100 C.8 (D9): entered once at the start of a `RESTACT_WORKER`
/// child's request handling (`telemetry::enter_worker_root`) — a ROOT
/// (`parent: None`) so the worker's local tracer (which attaches no
/// processor and exports nothing) can still assign it a real trace id for
/// stderr correlation, graft-aware via an inherited `TRACEPARENT` (D9).
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) fn worker_root_span() -> tracing::Span {
    tracing::info_span!(parent: None, "restact.worker.root")
}

/// `restact.mcp.call_tool` (D4): wraps the MCP facet's tool call — arguments
/// and result never recorded (D4's never-list: verb inputs/results).
/// ADR-0100 D4: declares `enduser.id` so
/// `record_auth_success`'s call onto this span (MCP authenticates directly
/// under it, with no dedicated `restact.auth` child) actually lands —
/// previously the field did not exist here, so the `.record()` was a
/// documented no-op.
pub(crate) fn mcp_call_tool_span() -> tracing::Span {
    tracing::info_span!(SPAN_MCP_CALL_TOOL, { ENDUSER_ID } = tracing::field::Empty)
}

// ── D5 metrics (C.9): instrument NAMES + label-key names live HERE; MINTING
// lives in `telemetry::metrics` (D1's single-accessor discipline, applied to
// the metrics vocabulary the same way the span vocabulary above already
// works). Every function below takes plain values (numbers, closed enums,
// already-validated strings) and builds an attribute list from the consts
// below — never a `restact.`-prefixed literal at a CALL site. Behind the
// `otel` feature each named instrument is minted once (memoized, `OnceLock`-
// guarded) through the process-global meter; without it every
// `telemetry::metrics::*` function is a no-op, so nothing here branches on
// the feature itself.

// ── §6-5 label keys D4 did not yet spell (plan §6 item 5; the D4 table edit
// landing in this same change admits each on the metric signal) ──────────
const EVENTS_TOPIC_CLASS: &str = "restact.events.topic_class";
const LIFECYCLE_OP: &str = "restact.verb.lifecycle.op";
const LIFECYCLE_OUTCOME: &str = "restact.verb.lifecycle.outcome";
const STORE_OUTCOME: &str = "restact.store.outcome";
const SCHEDULE_OUTCOME: &str = "restact.schedule.outcome";
const EGRESS_STATUS_CLASS: &str = "restact.egress.status_class";
const EGRESS_DIRECTION: &str = "restact.egress.direction";
const LLM_OUTCOME: &str = "restact.llm.outcome";
const LLM_DIRECTION: &str = "restact.llm.direction";
const LLM_PROVIDER: &str = "restact.llm.provider";
const GUEST_LOG_REASON: &str = "restact.guest.log.reason";
const STORE_BLOB_PATH: &str = "restact.store.blob.path";

// ── D5 instrument names ───────────────────────────────────────────────────
pub(crate) const M_HTTP_DURATION: &str = "http.server.request.duration";
pub(crate) const M_HTTP_ACTIVE: &str = "http.server.active_requests";
pub(crate) const M_INVOKE_DURATION: &str = "restact.invoke.duration";
pub(crate) const M_INVOKE_FUEL: &str = "restact.invoke.fuel";
const M_INVOKE_INFLIGHT: &str = "restact.invoke.inflight";
const M_WORKER_SPAWN_DURATION: &str = "restact.worker.spawn.duration";
const M_STORE_OP_DURATION: &str = "restact.store.op.duration";
const M_EVENTS_SUBSCRIBERS: &str = "restact.events.subscribers";
const M_EVENTS_PUBLISHED: &str = "restact.events.published";
const M_EVENTS_DROPPED: &str = "restact.events.dropped";
const M_SCHEDULE_FIRED: &str = "restact.schedule.fired";
pub(crate) const M_VERB_LIFECYCLE: &str = "restact.verb.lifecycle";
const M_EGRESS_CALLS: &str = "restact.egress.calls";
const M_EGRESS_DURATION: &str = "restact.egress.duration";
const M_EGRESS_BYTES: &str = "restact.egress.bytes";
const M_LLM_CALLS: &str = "restact.llm.calls";
const M_LLM_TOKENS: &str = "restact.llm.tokens";
const M_AUTH_DECISIONS: &str = "restact.auth.decisions";
const M_POLICY_DECISIONS: &str = "restact.policy.decisions";
const M_GUEST_LOG_DROPPED: &str = "restact.guest.log.dropped";
const M_STORE_BLOB_RECLAIMED: &str = "restact.store.blob.reclaimed";
const M_STORE_BLOB_RECLAIMED_BYTES: &str = "restact.store.blob.reclaimed_bytes";

/// ADR-0100 D5: the route view's cardinality limit. Only referenced
/// from `telemetry::meter_provider_builder`'s `with_view` closure (otel-only
/// SDK types), so this stays behind the same feature as that closure — the
/// in-memory probe pins that read it (`adr0100_c9_view.rs`) are themselves
/// `#![cfg(feature = "otel")]`-gated.
#[cfg(feature = "otel")]
pub(crate) const VIEW_CARDINALITY_LIMIT: usize = 500;

/// D5's per-row allowlist for the THREE instruments the route view names —
/// `telemetry::otlp::meter_provider_builder`'s `with_view` closure calls this
/// by instrument NAME (views match by name), so the allowed-key list a
/// pin drives through the in-memory probe is the SAME list production
/// traffic gets. `None` for every other instrument name (no view).
#[cfg(feature = "otel")]
pub(crate) fn view_allowed_keys(instrument_name: &str) -> Option<&'static [&'static str]> {
    const INVOKE_DURATION_KEYS: &[&str] = &[VERB_ROUTE, VERB_KIND, VERB_TIER, INVOKE_OUTCOME, CALLER_KIND];
    const INVOKE_FUEL_KEYS: &[&str] = &[VERB_ROUTE, VERB_KIND];
    const LIFECYCLE_KEYS: &[&str] = &[LIFECYCLE_OP, LIFECYCLE_OUTCOME, CALLER_KIND, VERB_ROUTE];
    match instrument_name {
        M_INVOKE_DURATION => Some(INVOKE_DURATION_KEYS),
        M_INVOKE_FUEL => Some(INVOKE_FUEL_KEYS),
        M_VERB_LIFECYCLE => Some(LIFECYCLE_KEYS),
        _ => None,
    }
}

/// ADR-0100 follow-up (2026-09-29): every host histogram's UCUM unit and
/// explicit bucket boundaries, applied by the meter-provider view
/// (`telemetry::otlp::meter_provider_builder`) BY INSTRUMENT NAME so the
/// in-memory probe and the exporting provider agree. Without them the SDK's
/// default `[0,5,10,25,…,10000]` applied: durations are recorded in SECONDS,
/// so every request under 5 s shared one bucket and fuel (millions) fell into
/// `+Inf`, and any percentile computed from the export was meaningless.
/// `None` for every non-histogram name. The six histograms are exactly the
/// `record_histogram` call sites in this file.
#[cfg(feature = "otel")]
pub(crate) fn histogram_spec(instrument_name: &str) -> Option<(&'static str, &'static [f64])> {
    // OTel semconv's advice for `http.server.request.duration`, verbatim.
    const HTTP_SECONDS: &[f64] = &[0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0];
    // Not semconv (no convention covers verb invocation, worker spawn or a
    // mediated egress call): the semconv shape, extended down to 1 ms (a
    // trivial native verb, a warm worker) and up to 60 s. 30 s is the default
    // `RESTACT_MAX_VERB_WALL_MS` / `RESTACT_WORKER_TIMEOUT_MS` /
    // `RESTACT_EGRESS_MAX_WALL_MS` ceiling; buckets are upper-inclusive and a
    // call cut off at that deadline records slightly MORE than 30 s, so the
    // 60 s bound keeps it in (30,60] rather than `+Inf`. `+Inf` therefore
    // means a call outlived twice the default ceiling.
    const LONG_SECONDS: &[f64] = &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];
    // Not semconv: a store commit is a local file/memory write (tens of
    // microseconds) or a Postgres round trip (milliseconds up to the
    // 30 s default `RESTACT_PG_STATEMENT_TIMEOUT_MS`; the 10 s figure is the
    // pool-ACQUIRE timeout), so the scale starts at 100 us and stops at 60 s.
    const STORE_SECONDS: &[f64] =
        &[0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];
    // Not semconv: wasm fuel spans a trivial verb (thousands) to the default
    // `RESTACT_MAX_VERB_FUEL` ceiling (100 G). Decades from 1e3 to 1e11, with
    // an extra 3x step across 1e5-1e8 where typical script verbs sit.
    const FUEL: &[f64] = &[1e3, 1e4, 1e5, 3e5, 1e6, 3e6, 1e7, 3e7, 1e8, 1e9, 1e10, 1e11];
    match instrument_name {
        M_HTTP_DURATION => Some(("s", HTTP_SECONDS)),
        M_INVOKE_DURATION | M_WORKER_SPAWN_DURATION | M_EGRESS_DURATION => Some(("s", LONG_SECONDS)),
        M_STORE_OP_DURATION => Some(("s", STORE_SECONDS)),
        M_INVOKE_FUEL => Some(("{fuel}", FUEL)),
        _ => None,
    }
}

/// `http.request.method`/`http.response.status_code` onto semconv's closed
/// sets (reusing [`http_method`]/[`url_scheme`] above); `http.route` present
/// only when matched.
fn status_class(status: u16) -> &'static str {
    match status / 100 {
        1 => "1xx",
        2 => "2xx",
        3 => "3xx",
        4 => "4xx",
        5 => "5xx",
        _ => "other",
    }
}

fn attrs(pairs: &[(&'static str, Option<String>)]) -> Vec<(&'static str, String)> {
    pairs.iter().filter_map(|(k, v)| v.clone().map(|v| (*k, v))).collect()
}

/// `http.server.request.duration` (tower layer): recorded once per request,
/// on the way out — `http.route` and `url.scheme` are ABSENT exactly when
/// the span's own fields are (D4's own rule, reused here).
pub(crate) fn record_http_duration(
    method: &'static str,
    route: Option<&str>,
    status: u16,
    scheme: Option<&'static str>,
    elapsed_secs: f64,
) {
    let a = attrs(&[
        (HTTP_REQUEST_METHOD, Some(method.to_string())),
        (HTTP_ROUTE, route.map(str::to_string)),
        (HTTP_RESPONSE_STATUS_CODE, Some(status.to_string())),
        (URL_SCHEME, scheme.map(str::to_string)),
    ]);
    crate::telemetry::metrics::record_histogram(M_HTTP_DURATION, elapsed_secs, &a);
}

/// `http.server.active_requests`: `delta` is `+1` on entry, `-1` on exit.
pub(crate) fn record_http_active(delta: i64, method: &'static str, scheme: Option<&'static str>) {
    let a = attrs(&[(HTTP_REQUEST_METHOD, Some(method.to_string())), (URL_SCHEME, scheme.map(str::to_string))]);
    crate::telemetry::metrics::add_updown(M_HTTP_ACTIVE, delta, &a);
}

/// `restact.invoke.duration` (D5's route view): recorded alongside every
/// [`record_invoke_outcome`] call, at both the request-root and composed
/// `Executor::invoke` seams.
pub(crate) fn record_invoke_duration_metric(
    route_pattern: &str,
    kind: &'static str,
    tier: &'static str,
    outcome: InvokeOutcome,
    caller_kind: &'static str,
    elapsed_secs: f64,
) {
    let a = [
        (VERB_ROUTE, route_pattern.to_string()),
        (VERB_KIND, kind.to_string()),
        (VERB_TIER, tier.to_string()),
        (INVOKE_OUTCOME, outcome.as_str().to_string()),
        (CALLER_KIND, caller_kind.to_string()),
    ];
    crate::telemetry::metrics::record_histogram(M_INVOKE_DURATION, elapsed_secs, &a);
}

/// `restact.invoke.fuel` (D5's route view): recorded only at the request
/// root (fuel is tracked for the whole tree, not per composed step).
pub(crate) fn record_invoke_fuel_metric(route_pattern: &str, kind: &'static str, fuel_consumed: u64) {
    let a = [(VERB_ROUTE, route_pattern.to_string()), (VERB_KIND, kind.to_string())];
    crate::telemetry::metrics::record_histogram(M_INVOKE_FUEL, fuel_consumed as f64, &a);
}

/// `restact.isolation` (D4: resource-only; §6-5 additionally admits it as a
/// per-point LABEL on `restact.invoke.inflight` only). Set once at boot
/// (`main`'s isolation-backend decision, `server/serve.rs`); read by
/// [`record_invoke_inflight`] below. `OnceLock` rather than a plain global:
/// tests that never call the setter get the documented default.
static ISOLATION_POSTURE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

pub(crate) fn set_isolation_posture(posture: &'static str) {
    let _ = ISOLATION_POSTURE.set(posture);
}

fn isolation_posture() -> &'static str {
    ISOLATION_POSTURE.get().copied().unwrap_or("in-process")
}

/// `restact.invoke.inflight`: `delta` is `+1` on acquiring the blocking-pool
/// permit, `-1` on release (`invoke.rs`'s `run_wasm_blocking`).
pub(crate) fn record_invoke_inflight(delta: i64) {
    let a = [(STORE_BACKEND_ISOLATION_KEY, isolation_posture().to_string())];
    crate::telemetry::metrics::add_updown(M_INVOKE_INFLIGHT, delta, &a);
}
// `restact.isolation` reuses no existing const (it names a RESOURCE
// attribute in D4, never before a per-point metric label) — named here,
// next to its one call site.
const STORE_BACKEND_ISOLATION_KEY: &str = "restact.isolation";

/// `restact.worker.spawn.duration`: alongside every [`record_worker_exit`].
pub(crate) fn record_worker_spawn_duration(exit: WorkerExit, elapsed_secs: f64) {
    let a = [(WORKER_EXIT, exit.as_str().to_string())];
    crate::telemetry::metrics::record_histogram(M_WORKER_SPAWN_DURATION, elapsed_secs, &a);
}

/// `restact.store.op.duration`: alongside `restact.store.op`'s span sites
/// (the buffered `object.set`/`set-at` commits) — `outcome_ok` is the
/// `Result` the same call site already has.
pub(crate) fn record_store_op_duration(backend: &'static str, op: &'static str, outcome_ok: bool, elapsed_secs: f64) {
    let a = [
        (STORE_BACKEND, backend.to_string()),
        (STORE_OP, op.to_string()),
        (STORE_OUTCOME, if outcome_ok { "ok".to_string() } else { "error".to_string() }),
    ];
    crate::telemetry::metrics::record_histogram(M_STORE_OP_DURATION, elapsed_secs, &a);
}

/// `restact.events.topic_class` (§6-5): `object` for an ordinary object
/// topic, `anchor` for a host anchor topic (`@host/…`,
/// [`crate::wasm_exec::is_host_topic`]), `gap` for a subscriber's own
/// broadcast-lag notice (never a real publish) — D5's three-value enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventsTopicClass {
    Object,
    Anchor,
    Gap,
}

impl EventsTopicClass {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            EventsTopicClass::Object => "object",
            EventsTopicClass::Anchor => "anchor",
            EventsTopicClass::Gap => "gap",
        }
    }
}

pub(crate) fn topic_class(topic: &str) -> EventsTopicClass {
    if crate::wasm_exec::is_host_topic(topic) {
        EventsTopicClass::Anchor
    } else {
        EventsTopicClass::Object
    }
}

/// `restact.events.subscribers` (a gauge, D5: no label — a HOST-WIDE total,
/// never per-topic). It is an OBSERVABLE (asynchronous) gauge whose callback
/// reads [`EVENTS_SUBSCRIBER_COUNT`] at collection time, so the exported
/// value is always the true current count. The earlier design bumped the
/// atomic and THEN pushed the result into a synchronous last-value gauge;
/// those two steps were not atomic together, so two workers computing n=2
/// and n=3 could record 3 then 2 and leave the export stuck at a stale value
/// (a peak below the real count, or a nonzero value after every subscriber
/// closed). Reading the atomic in the callback leaves no record step to
/// race, keeps the hot path a lock-free `fetch_add`/`fetch_sub` (a `Mutex`
/// around count+record would also work but serializes every subscribe and
/// unsubscribe), and needs no changes at the call sites. (Review B4: the
/// count is host-wide across topics, never sampled from whichever topic
/// last published.)
fn register_events_subscribers_gauge() {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        crate::telemetry::metrics::observe_gauge(M_EVENTS_SUBSCRIBERS, subscribers_now);
    });
}

/// The gauge callback: the live count, read at collection time.
fn subscribers_now() -> u64 {
    EVENTS_SUBSCRIBER_COUNT.load(std::sync::atomic::Ordering::SeqCst).max(0) as u64
}

/// ADR-0100 review B4: a host-wide running total of live SSE subscribers —
/// across every topic, since D5's row carries no label. Kept current at
/// every subscribe ([`note_subscriber_connect`]) and every unsubscribe
/// ([`SubscriberGuard`]'s `Drop`), the latter firing for a graceful stream
/// end AND a dropped/aborted client connection alike (an ordinary Rust
/// `Drop`, not tied to any particular exit path).
static EVENTS_SUBSCRIBER_COUNT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// A live SSE subscription's lifetime token. Hold the returned guard for as
/// long as the subscription's stream is alive; dropping it (including an
/// implicit drop when the stream itself is dropped/cancelled) decrements the
/// count (the observable gauge reads it at collection).
pub(crate) struct SubscriberGuard(());

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        EVENTS_SUBSCRIBER_COUNT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Call once a live SSE subscription is actually created (after its
/// concurrency permit is acquired, alongside it) — never for a subscribe
/// attempt that was refused before a stream existed.
pub(crate) fn note_subscriber_connect() -> SubscriberGuard {
    register_events_subscribers_gauge();
    EVENTS_SUBSCRIBER_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    SubscriberGuard(())
}

pub(crate) fn record_events_published(class: EventsTopicClass) {
    let a = [(EVENTS_TOPIC_CLASS, class.as_str().to_string())];
    crate::telemetry::metrics::add_counter(M_EVENTS_PUBLISHED, 1, &a);
}

/// `restact.events.dropped`: `n` is the lag count a `BroadcastStreamRecvError::Lagged(n)`
/// carries — always `topic_class=gap` (D5: the only source is a subscriber's
/// own lag notice, never a real publish).
pub(crate) fn record_events_dropped(n: u64) {
    let a = [(EVENTS_TOPIC_CLASS, EventsTopicClass::Gap.as_str().to_string())];
    crate::telemetry::metrics::add_counter(M_EVENTS_DROPPED, n, &a);
}

/// `restact.schedule.outcome` (§6-5): closed to what `registrations.rs`'s
/// `fire` can actually classify a firing as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleOutcome {
    Ok,
    VerbError,
    TaskFailed,
}

impl ScheduleOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ScheduleOutcome::Ok => "ok",
            ScheduleOutcome::VerbError => "verb-error",
            ScheduleOutcome::TaskFailed => "task-failed",
        }
    }
}

pub(crate) fn record_schedule_fired(outcome: ScheduleOutcome) {
    let a = [(SCHEDULE_OUTCOME, outcome.as_str().to_string())];
    crate::telemetry::metrics::add_counter(M_SCHEDULE_FIRED, 1, &a);
}

/// `restact.verb.lifecycle.op` (§6-5): D5's closed set, MINUS `meta` (2026-09
/// orchestrator ruling — `management.rs` has no mutating `meta` arm, GET
/// only, so it can never fire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LifecycleOp {
    Upload,
    Code,
    Policy,
    Props,
    Rollback,
    Delete,
}

impl LifecycleOp {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            LifecycleOp::Upload => "upload",
            LifecycleOp::Code => "code",
            LifecycleOp::Policy => "policy",
            LifecycleOp::Props => "props",
            LifecycleOp::Rollback => "rollback",
            LifecycleOp::Delete => "delete",
        }
    }
}

/// The (prop, method) pairs `management.rs`'s `property_op` mutates, mapped
/// onto [`LifecycleOp`] — the SAME set `is_verb_mutation` there gates on,
/// duplicated here (deliberately: this is a pure classification of two
/// already-validated strings, not a new authority decision).
pub(crate) fn property_lifecycle_op(prop: &str, method: &axum::http::Method) -> Option<LifecycleOp> {
    use axum::http::Method;
    match (prop, method) {
        ("code", m) if *m == Method::PUT => Some(LifecycleOp::Code),
        ("code", m) if *m == Method::DELETE => Some(LifecycleOp::Delete),
        ("policy", m) if *m == Method::PUT => Some(LifecycleOp::Policy),
        ("props", m) if *m == Method::PUT => Some(LifecycleOp::Props),
        ("rollback", m) if *m == Method::POST => Some(LifecycleOp::Rollback),
        _ => None,
    }
}

/// `restact.verb.lifecycle` (D5's route view): `route_pattern` is either the
/// registry's rendered PATTERN (never a concrete path) or the fixed
/// [`UNRESOLVED_ROUTE`] sentinel when nothing resolved before this point was
/// recorded (review B1) — never the caller's raw route text, which an
/// unauthenticated caller can set to anything up to the URI cap.
pub(crate) fn record_lifecycle(op: LifecycleOp, outcome_ok: bool, caller_kind: &'static str, route_pattern: &str) {
    #[cfg(test)]
    LIFECYCLE_CALLERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((route_pattern.to_string(), caller_kind));
    let a = [
        (LIFECYCLE_OP, op.as_str().to_string()),
        (LIFECYCLE_OUTCOME, if outcome_ok { "ok".to_string() } else { "error".to_string() }),
        (CALLER_KIND, caller_kind.to_string()),
        (VERB_ROUTE, route_pattern.to_string()),
    ];
    crate::telemetry::metrics::add_counter(M_VERB_LIFECYCLE, 1, &a);
}

/// Test seam: `(route pattern, caller_kind)` of every [`record_lifecycle`] in the
/// process (the metric itself is not capturable in default-feature lib tests; a
/// property op records on a blocking thread, so this is not thread-local). A test
/// filters by its own unique route.
#[cfg(test)]
pub(crate) static LIFECYCLE_CALLERS: std::sync::Mutex<Vec<(String, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

/// `restact.egress.calls`/`.duration` (`restact.connector` REMOVED from
/// both — 2026-09 orchestrator ruling: it is a caller-mintable object path,
/// D4's never-list, never an operator-configured value). `status` is `None`
/// for a refusal that never reached an upstream response.
pub(crate) fn record_egress_call(outcome: EgressOutcome, status: Option<u16>, elapsed_secs: f64) {
    let a = attrs(&[
        (EGRESS_OUTCOME, Some(outcome.as_str().to_string())),
        (EGRESS_STATUS_CLASS, status.map(status_class).map(str::to_string)),
    ]);
    crate::telemetry::metrics::add_counter(M_EGRESS_CALLS, 1, &a);
    crate::telemetry::metrics::record_histogram(M_EGRESS_DURATION, elapsed_secs, &a);
}

/// `restact.egress.bytes` (`restact.connector` REMOVED — same ruling as
/// [`record_egress_call`]): `direction` is `"in"` (received) or `"out"`
/// (sent).
pub(crate) fn record_egress_bytes(direction: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    let a = [(EGRESS_DIRECTION, direction.to_string())];
    crate::telemetry::metrics::add_counter(M_EGRESS_BYTES, n, &a);
}

/// `restact.llm.calls`/`.tokens` (`restact.connector` REMOVED, same ruling).
/// `provider` is the connector's registered provider (a closed, code-defined
/// set, so a bounded label); it is `None`, and the label absent, for a call
/// that never reached a registered provider. The verb-supplied model string
/// never labels either instrument. `outcome` reuses [`EgressOutcome`] —
/// `llm.rs`'s `LlmError` IS `EgressError` (`type LlmError = EgressError`), so
/// [`egress_outcome`]'s classification already covers it.
pub(crate) fn record_llm_call(provider: Option<&'static str>, outcome: EgressOutcome) {
    let mut a = vec![(LLM_OUTCOME, outcome.as_str().to_string())];
    a.extend(provider.map(|p| (LLM_PROVIDER, p.to_string())));
    crate::telemetry::metrics::add_counter(M_LLM_CALLS, 1, &a);
}

pub(crate) fn record_llm_tokens(provider: Option<&'static str>, outcome: EgressOutcome, direction: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    let mut a = vec![(LLM_OUTCOME, outcome.as_str().to_string()), (LLM_DIRECTION, direction.to_string())];
    a.extend(provider.map(|p| (LLM_PROVIDER, p.to_string())));
    crate::telemetry::metrics::add_counter(M_LLM_TOKENS, n, &a);
}

/// `restact.auth.decisions` (D4/D5 deviation: never an `anonymous`
/// mechanism — a request with no credential increments nothing, so this is
/// called ONLY when a credential was presented, successfully or not).
pub(crate) fn record_auth_decision(mechanism: Option<&'static str>, outcome: &'static str) {
    let a = attrs(&[(AUTH_MECHANISM, mechanism.map(str::to_string)), (AUTH_OUTCOME, Some(outcome.to_string()))]);
    crate::telemetry::metrics::add_counter(M_AUTH_DECISIONS, 1, &a);
}

/// `restact.policy.decisions`: `reason` is `None` on `allow` (D4: "allow
/// carries no reason"). ADR-0100 review B3: called ONLY from
/// [`record_policy_allow`]/[`record_policy_deny`] now — every former direct
/// call site (the root execute pre-check, the object-binding gate, the
/// sub-token confinement gate) already calls one of those two, so folding
/// the metric in there covers every `restact.policy` span site by
/// construction, including the 7 data-plane sites in `wasm_exec/data.rs`
/// that never had a direct call here at all. Kept as its own function
/// (rather than inlined into both callers) so the counting logic has one
/// body.
fn record_policy_decision(decision_allow: bool, reason: Option<PolicyDenyReason>) {
    let a = attrs(&[
        (POLICY_DECISION, Some(if decision_allow { "allow".to_string() } else { "deny".to_string() })),
        (POLICY_REASON, reason.map(PolicyDenyReason::as_str).map(str::to_string)),
    ]);
    crate::telemetry::metrics::add_counter(M_POLICY_DECISIONS, 1, &a);
}

/// `restact.guest.log.dropped`: `reason` is exactly `"rate"` or `"size"`
/// (`guest_log.rs`'s own closed set) — the ONLY key, never a route (D5:
/// "carries `reason` alone").
pub(crate) fn record_guest_log_dropped(reason: &str, n: u64) {
    let reason = match reason {
        "rate" => "rate",
        "size" => "size",
        _ => return, // defensive: guest_log.rs never produces another value
    };
    let a = [(GUEST_LOG_REASON, reason.to_string())];
    crate::telemetry::metrics::add_counter(M_GUEST_LOG_DROPPED, n, &a);
}

/// `restact.store.blob.path`: which reclaim found the blob unheld (closed set, ADR-0151).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlobReclaimPath {
    /// A row write dropped the last reference.
    Overwrite,
    /// An invocation's pins were released.
    Release,
    /// The boot pass over stored blobs.
    Boot,
    /// The pass a live checkpoint deferred to its end.
    Checkpoint,
    /// PostgreSQL's leader prune expired a stale pin.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    PinExpiry,
}

impl BlobReclaimPath {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            BlobReclaimPath::Overwrite => "overwrite",
            BlobReclaimPath::Release => "release",
            BlobReclaimPath::Boot => "boot",
            BlobReclaimPath::Checkpoint => "checkpoint",
            BlobReclaimPath::PinExpiry => "pin-expiry",
        }
    }
}

/// `restact.store.blob.reclaimed` (blobs) and `.reclaimed_bytes`, labelled by backend and reclaim path.
/// Nothing is recorded for an empty reclaim. PostgreSQL's trigger path (an overwrite or delete of a row)
/// is not counted: a trigger cannot hand a size to Rust and a shared counter row would be a hot spot.
pub(crate) fn record_blob_reclaimed(backend: &'static str, path: BlobReclaimPath, freed: &crate::store::Reclaimed) {
    if freed.blobs == 0 {
        return;
    }
    let a = [(STORE_BACKEND, backend.to_string()), (STORE_BLOB_PATH, path.as_str().to_string())];
    crate::telemetry::metrics::add_counter(M_STORE_BLOB_RECLAIMED, freed.blobs, &a);
    crate::telemetry::metrics::add_counter(M_STORE_BLOB_RECLAIMED_BYTES, freed.bytes, &a);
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
// Additions, grouped here for the same reason as the constants above —
// this file is the pin's ONE exemption, so every `restact.`-prefixed
// literal a non-facade call site needs is minted here, once, and
// interpolated everywhere else.
/// `sse.rs`'s SSE-subscribe event target (D4: "SSE subscriptions get an
/// event … never a long-lived span" — a bare, static message, never the
/// concrete topic).
///
/// **body exported: path-free** (ADR-0100 D6;
/// re-audited 2026-09-25 at 3b78013): ONE production site,
/// `host/src/sse.rs`, `tracing::debug!(target: TARGET_SSE, "sse
/// subscribe")` — a compile-time string literal, no interpolation, DEBUG
/// level. Listed in [`EXPORT_BODY_TARGETS`] below.
pub(crate) const TARGET_SSE: &str = "restact.sse";
/// `process_exec.rs`'s worker-plumbing diagnostics (e.g. a stdin-write
/// EPIPE after a successful spawn) — a `tracing` event target rather than a
/// raw `eprintln!`, so it is subject to the SAME export-filter admission
/// rule as every other diagnostic this crate emits (D1).
pub(crate) const TARGET_WORKER: &str = "restact.worker";
/// `phase_timing.rs`'s per-phase lines of an isolated call, written only under
/// `RESTACT_WORKER_PHASE_TIMING`; every field is host-made.
pub(crate) const TARGET_PHASE: &str = "restact.phase";
/// ADR-0100 B.6 cluster 1: `registrations.rs`'s schedule/subscription
/// diagnostics (a quota skip, a firing-task/claim-persist failure,
/// a min-gap drop, a lagged subscription-delivery skip, and the `postgres`-
/// feature reload failure) — a `tracing` event target rather than a raw
/// `eprintln!`, so each is subject to the SAME export-filter admission rule
/// as every other diagnostic this crate emits (D1). The plain "firing
/// failed" line (`registrations.rs`'s own, not the task-panic one) targets
/// [`TARGET_GUEST_REGISTRATIONS`] below instead, per rule 8. The `pg/`
/// backend's registration-change NOTIFY failure (send side,
/// `pg/coordinator.rs`) and its listener's four lines (receive side,
/// `pg/events.rs`'s `spawn_registration_listener`) also target this
/// constant, by the target-coherence ruling documented on
/// [`TARGET_STORE_PG`] below.
pub(crate) const TARGET_REGISTRATIONS: &str = "restact.registrations";
/// A registration firing's failure line interpolates the invocation's error,
/// which can carry guest-authored text (a verb's thrown message). It rides the
/// `restact.guest.` prefix so stderr keeps it and `export_filter` — which
/// excludes that whole prefix — never hands it to an exporter (D4 never-list).
pub(crate) const TARGET_GUEST_REGISTRATIONS: &str = "restact.guest.registrations";
/// ADR-0100 B.6 cluster 1: event diagnostics — `events.rs`'s durable event log
/// persist-failure line, the SSE framing refusals in `sse.rs`
/// (`event_to_sse`, `event_to_sse_no_id`), its failed-gate-read warning (`EventGate::gate_live`) and `process_exec.rs` — same reasoning as [`TARGET_REGISTRATIONS`] above (two consts
/// back; [`TARGET_GUEST_REGISTRATIONS`] sits between them for the unrelated,
/// guest-text reason documented on it).
pub(crate) const TARGET_EVENTS: &str = "restact.events";
/// ADR-0100 B.6 cluster 2: `store.rs`'s `FsStore` diagnostics (the
/// corrupt/unreadable `objects.json` warnings and the pre-stamp-adoption
/// notice) — a `tracing` event target rather than a raw `eprintln!`, so each
/// is subject to the SAME export-filter admission rule as every other
/// diagnostic this crate emits (D1). Reachable without the `postgres`
/// feature (the `FsStore` backend is the default), so this const is NOT
/// feature-gated — unlike `TARGET_STORE_PG` below.
pub(crate) const TARGET_STORE: &str = "restact.store";
/// ADR-0100 B.6 cluster 2: the `pg/` backend's (ADR-0050) own diagnostics
/// (NOTIFY/LISTEN loss, prune-tick failures, idempotency-ledger
/// claim/commit/release failures, async-op and quota store failures) — same
/// reasoning as `TARGET_STORE` immediately above. Four sites target
/// `TARGET_REGISTRATIONS` instead, by target-coherence ruling (2026-09-23):
/// `pg/coordinator.rs`'s registration-change NOTIFY failure (the send side)
/// and `pg/events.rs`'s `spawn_registration_listener`'s four lines (the
/// receive side) all share the `LOG_PG_REGISTRATIONS` message-text prefix
/// with `registrations.rs`'s own postgres reload-failure site (cluster 1),
/// so they belong with that sibling rather than under `restact.store.pg`.
/// Only reachable under `#[cfg(feature = "postgres")]` (same reasoning as
/// the `LOG_PG_*` group just below).
#[cfg(feature = "postgres")]
pub(crate) const TARGET_STORE_PG: &str = "restact.store.pg";
/// ADR-0100 B.6 cluster 3: `management.rs`'s auto-create-object
/// best-effort-side-effect-failure diagnostic (the deploy itself already
/// succeeded; only the follow-on `object_put` failed). `{e}` is
/// `exec.object_put`'s own store-layer error, host text. `{obj}` is
/// `registry::concrete_ancestor(route)` of the DEPLOYER's own
/// `POST /v1/modules` route — a caller-chosen concrete object path, not
/// guest-authored code output (no guest code runs on this path, rule 8
/// holds), but the kind of concrete decoded path D4's never-list excludes
/// for ATTRIBUTES once this line is exportable in stage C — it must never
/// become a structured field, only ride inside the message text as it does
/// today (m-3, review B6-c34.md; this doc previously overclaimed "never
/// guest/caller-authored" for the whole line).
pub(crate) const TARGET_MGMT: &str = "restact.mgmt";
/// ADR-0100 B.6 cluster 3: `invoke.rs`'s `read_set_headers` fail-safe
/// diagnostics (the `MAX_TRACKED_READS`-capped and no-common-ancestor
/// header-omitted branches) — a fixed facade constant (`LOG_READ_SET`) plus
/// a count, never guest/caller text.
pub(crate) const TARGET_INVOKE: &str = "restact.invoke";
/// ADR-0100 B.6 cluster 4: `egress.rs`'s boot-time diagnostics
/// (`EgressBoot::Fatal`'s refusal line and `EgressBoot::On`'s loopback
/// acknowledgement warning) — both built entirely from
/// operator-configured `RESTACT_EGRESS_*` env values at boot, never
/// guest/caller text.
pub(crate) const TARGET_EGRESS: &str = "restact.egress";
/// ADR-0100 B.6 cluster 4, rule 8: `egress.rs`'s `egress-audit:` line rides
/// this `restact.guest.`-prefixed target — `connector`, `method` and
/// `path_and_query` are CALLER-supplied bytes on EVERY arm (not only a
/// refusal one; see `egress.rs`'s own R4 comment and `egress.rs:1649-1660`
/// — n-3, review B6-c34.md corrects the prior "the refusal arm's" wording,
/// which understated this), so `export_filter`'s wholesale `restact.guest.`
/// exclusion (D4 never-list) must keep this off any exporter even though
/// the record itself (an audit line, not a failure) is INFO level.
pub(crate) const TARGET_GUEST_AUDIT_EGRESS: &str = "restact.guest.audit.egress";
/// ADR-0100 B.6 cluster 4, rule 8: `llm.rs`'s `llm-audit:` line rides this
/// `restact.guest.`-prefixed target for the same reason as
/// [`TARGET_GUEST_AUDIT_EGRESS`] immediately above — it carries the
/// verb-authored `requested_model` (D4 never-list: a guest-chosen
/// model-name string).
pub(crate) const TARGET_GUEST_AUDIT_LLM: &str = "restact.guest.audit.llm";
/// The snapshot-load store fault on the `@shared/{def_path}` key rides this target
/// too: the key is deployer-chosen, so it is host text (any concrete-path fault
/// rides [`TARGET_GUEST_WASM`] instead).
///
/// ADR-0100 B.6 cluster 5: `wasm_exec.rs`'s best-effort STORE-LAYER
/// persist/reload diagnostics (the buffered-write merge closure's
/// reload/`put_attrs` failures, and the atomic-invocation commit's final
/// batch-persist failure) and `guest_log.rs`'s env-var misconfiguration
/// warning — a `tracing` event target rather than a raw `eprintln!`, so
/// each is subject to the SAME export-filter admission rule as every other
/// diagnostic this crate emits (D1). Every interpolated value on this
/// target is host/store-layer error text, a storage key built from an
/// object/def path, or an operator-supplied env value — **never** a byte a
/// caller or guest chose at runtime: fix round 1 (review B6-c5.md's B-1)
/// moved the ten sites whose message could carry a caller- or
/// guest-chosen concrete object path or property name onto
/// [`TARGET_GUEST_WASM`] below instead, so this target's remaining
/// occupants are narrower than the cluster's original brief. ADR-0100 B.6
/// cluster 7b adds: `wasm_exec/lifecycle.rs`'s engine-construction pooling-
/// allocator fallback, its deployments-read/registry-reconcile store-error
/// warnings, and its "restored N verb(s)" startup notice (INFO — the only
/// success notice on this target; fires on every worker spawn once a verb
/// exists) — every interpolated value on these is host/store-layer error
/// text, a `&'static str` store label, or a host-computed count, never a
/// caller/guest byte — and `wasm_exec/native.rs`'s `NativeCtx::block_on`
/// async-context refusal (fully static text). ADR-0100 D10 (2026-09-24,
/// m-1): this "never a caller/guest byte" claim was FALSE
/// for the registry-reconcile store-error warnings until this fix —
/// `pg/store.rs`'s `deployments()`/`deployment()` passed a `serde_json`
/// `Category::Data` error through verbatim, and that error's `Display`
/// quotes the offending DEPLOYER-chosen scalar (`route`, `owner`, a policy
/// subject, an `allowed_calls`/`imports` entry) from the malformed
/// deployment record. `pg/store.rs::map_deployment_row_err` now replaces a
/// `Category::Data` error with a fixed, position-only message before it
/// reaches this target, matching F-2/`secrets.rs::read_map`'s S-1 shape —
/// `Category::Syntax`/`Category::Eof` never quoted input and are unchanged.
pub(crate) const TARGET_WASM: &str = "restact.wasm";
/// `store_fault`'s records and the policy-anchor-walk and blob-integrity records
/// (`wasm_exec/data.rs`) also ride this target, since they name a concrete
/// object path; `restact.guest=off` silences them along with the rest.
///
/// ADR-0100 B.6 cluster 5, rule 8 (fix round 1, review B6-c5.md's B-1):
/// every `wasm_exec.rs` diagnostic whose message can carry a byte the
/// CALLER or GUEST chose at runtime rides this `restact.guest.`-prefixed
/// target, so `export_filter`'s wholesale `restact.guest.` exclusion (D4
/// never-list) keeps it off any exporter — even though cluster 5's own
/// sites are all WARN level (a best-effort hook/write/commit skipped,
/// never a failure of the triggering request; cluster 7b below is the
/// exception, at ERROR). That covers: the
/// max-hook-depth and over-quota hook skips and `:485`'s hook `{e}` line
/// (`object_path`/`owner` and the hook verb's own thrown/trapped text);
/// the bound-`object.set` create/racing-write/racing-undeclared-write
/// drops (`d.object_path`, and `:800`'s undeclared `name` — an ARBITRARY
/// string a guest passed to `obj.set`, not a path segment); the
/// bound-instance persist-failed/skipped diagnostics (`d.object_path`);
/// and the atomic-invocation commit's reload-failed, inadmissible-under-
/// the-lock and over-size-caps discards (`p.key`, and `:968`'s `{e}`,
/// which can carry a guest's own foreign `setAt` property name via
/// `check_object_write`). `d.object_path`/`p.key` are guest-chosen on a
/// composed frame — the parent verb's own `compose()`/`setAt()` argument,
/// proven live (the `b6c5_json_format_governed_creation_denial_guest_chosen_path_rides_restact_guest_wasm` pin) — not merely
/// caller-chosen, so "paths are host text" does not cover them.
///
/// ADR-0100 B.6 cluster 7b adds six more sites, all guest/caller-chosen on
/// the ROUTE or the verb-tier `object.query` PREFIX (rule 8): four
/// `wasm_exec/lifecycle.rs` rehydration warnings that echo a deployer-chosen
/// route (`registry reload of '{route}' failed to read store: {e}`, `skip
/// '{route}': {e:?}`, `blob {sha256} missing for '{route}'`, `blob read
/// failed for '{route}': {e}`), and `wasm_exec/data.rs`'s two
/// `query_objects_capped` diagnostics, which log the token plane (`listing` or
/// `query`) and never the prefix, since the prefix is caller- or
/// guest-chosen text (`store_error`, ERROR — the store read itself failed,
/// fail-closed; `scan_cap_hit`, WARN — a degraded short page, not a
/// failure).
pub(crate) const TARGET_GUEST_WASM: &str = "restact.guest.wasm";
/// ADR-0100 B.6 cluster 5: `guest_log.rs`'s drop marker (`emit_marker`) —
/// ruled a HOST target, not a guest one: `route` is the host-minted
/// DEPLOYED ROUTE PATTERN (never the caller's concrete route),
/// `count`/`reason` are host-computed, and `window` is a compile-time
/// constant, so nothing on this line is guest-authored text.
pub(crate) const TARGET_TELEMETRY: &str = "restact.telemetry";
/// ADR-0100 B.6 cluster 6: `boot.rs`'s boot-time configuration diagnostics —
/// store/coordinator selection (`open_backends`, `select_fs_coordinator`),
/// the governed-creation interlock, the isolation-fallback notice, the
/// trusted-header-plus-OIDC warning, the `RESTACT_OBJECT_BINDING` warning,
/// and the OIDC configuration refusals/warning — a `tracing` event target
/// rather than a raw `eprintln!`, so each is subject to the SAME
/// export-filter admission rule as every other diagnostic this crate emits
/// (D1). (The readiness-probe unreachable warning reuses the pre-existing
/// [`LOG_READYZ`] target above, not this constant — it is not one of this
/// target's own sites; n-6.) Every interpolated value on
/// this target is OPERATOR-supplied env (e.g. `RESTACT_DATA_DIR`,
/// `RESTACT_OBJECT_BINDING`, `RESTACT_OIDC_JWKS_URL`) or host/library error
/// text — `sqlx`'s connection error, or an `io::Error` (including the
/// lock-establishment failure, whose message `FileLockCoordinator::open_server`
/// builds around the operator's own lock-dir path, `coordinator.rs:331-336`
/// — NOT a `Display` of `FileLockCoordinator` itself; n-6)
/// — never guest- or caller-authored bytes, so rule 8 never applies to
/// this target. ADR-0100 B.6 cluster 7b adds `quota.rs`'s two boot-time
/// diagnostics (the `RESTACT_QUOTA_WINDOW_SECS` unparseable-window warning
/// and the resolved fuel/calls/storage/window posture notice) and
/// `policy.rs`'s admin-matcher parse warning (`RESTACT_ADMIN_RESET`/
/// `RESTACT_ADMIN_CHECKPOINT`) — every interpolated value on these is
/// OPERATOR-supplied env (the raw var value, or `env_key` itself, a
/// hardcoded `"RESTACT_ADMIN_RESET"`/`"RESTACT_ADMIN_CHECKPOINT"`) or a
/// host-computed number/constant/environment value — the general rule for
/// this target; the one documented exception is bootstrap's
/// `DisallowedImport` names, below.
pub(crate) const TARGET_BOOT: &str = "restact.boot";
/// The ancestor-creation guard's operator log (restact#292): one line per refused or exempted
/// creating write and per commit-time discard. The lines carry object paths and principal labels
/// (escaped), so the body is NOT in [`EXPORT_BODY_TARGETS`]: it reaches stderr and no exporter.
/// Under the default filter (`restact.` at info) these lines print.
pub(crate) const TARGET_ANCESTRY: &str = "restact.ancestry";
/// ADR-0100 B.6 cluster 6: `server/serve.rs`'s process-lifecycle notices — today,
/// only the shutdown-signal-received drain notice (`shutdown_signal`).
/// Fully static text; never guest- or caller-authored.
///
/// **body exported: path-free** (ADR-0100 D6;
/// re-audited 2026-09-25 at 3b78013): ONE production site,
/// `host/src/server/serve.rs`, `tracing::info!(target: TARGET_LIFECYCLE,
/// "shutdown signal received; draining in-flight requests")` — a
/// compile-time string literal, no interpolation, INFO level. Listed in
/// [`EXPORT_BODY_TARGETS`] below.
pub(crate) const TARGET_LIFECYCLE: &str = "restact.lifecycle";
/// `server/listen.rs`'s connection events: the throttled "connection cap reached" warning and the
/// debug line for a connection that ended on an error. Both messages carry host-computed numbers
/// and hyper's own error text only; no peer address, path or caller value.
///
/// **body exported: path-free** (two production sites in `host/src/server/listen.rs`, each a
/// literal with inline-captured numbers or a hyper error, no field and no argument). Listed in
/// [`EXPORT_BODY_TARGETS`] below.
pub(crate) const TARGET_CONNECTIONS: &str = "restact.connections";
/// ADR-0100 B.6 cluster 6: `edge_auth.rs`'s per-request auth diagnostic — today,
/// only the OIDC-token-rejection warning (`auth: OIDC rejected token:
/// {e}`). `{e}` is `oidc::OidcError`'s own `Display` (`oidc.rs`) — MOST
/// variants are fixed host strings or wrap `jsonwebtoken`'s own fixed-tag
/// or claim-NAME (never claim VALUE) error text, but two carry more than
/// that (m-2, source-traced and live-probed):
/// `Jwks(m)` wraps `ureq`/`io`/`serde_json` text — the operator's OWN JWKS
/// URL, including any userinfo credential in it (`ureq` 2.12's
/// `Transport` `Display` prints the full URL), and, on a parse failure,
/// `serde_json`'s quotation of values from the JWKS SERVER's own response
/// body; `UnsupportedKey(m)` Debug-printed the JWKS-sourced JWK's own
/// parameters (e.g. an `oct` JWK's `k`). The one CALLER-chosen content
/// anywhere on this line is `Verify`'s base64 case, which renders one
/// invalid signature byte as a DECIMAL NUMBER plus its offset (`base64`
/// 0.22's own `Invalid symbol N, offset M` wording) — never the byte's own
/// text/character form. So this line never echoes the rejected token's raw
/// claims/`iss`/`aud`/`kid` bytes, or any other caller-chosen TEXT, and
/// does not need the `restact.guest.` prefix (rule 8 does not apply) — but,
/// unlike the rest of this crate's `restact.boot`-family diagnostics, it is
/// not "host/library text only" either. It carries the full
/// per-variant trace, including the pre-existing
/// `UnsupportedKey`/`Jwks` JWKS-content exposure this target now makes
/// exportable. ADR-0100 D10 closed that exposure (the JWKS URL is redacted, a
/// parse error names only its position, and a JWK's key material is never dumped).
/// Distinct from the pre-existing `restact.auth` SPAN name (`SPAN_AUTH`
/// above) — `TARGET_INVOKE`/the `restact.invoke` span already share a name
/// the same way (review B6-c34.md n-2).
pub(crate) const TARGET_AUTH: &str = "restact.auth";
/// ADR-0100 C.8's R2 graft decision (`otlp::graft::decide`) — the
/// pre-decision event and the correlation event it pairs with both fire on
/// this target, DECLARED here rather than left at the module's default
/// (`restactd::telemetry::otlp::graft`) so pin 11's stderr fixture can
/// pin an exact value instead of a module path that would move if the code
/// were ever reorganized, and so a line on an OpenTelemetry-crate-family target
/// (that crate's own diagnostics, e.g. its lazy first-instrument creation
/// notice) can never be mistaken for one of these two events (fix round 1,
/// B1). Both consts are `otel`-only: the R2 graft mechanism
/// they name compiles only under that feature (`telemetry.rs`'s
/// `mod otlp::graft`), so a default build never references them.
#[cfg(feature = "otel")]
pub(crate) const TARGET_GRAFT: &str = "restact.graft";
/// The pre-decision event's fixed `message` (pin 11's ordering half,
/// ADR-0100 D8) — emitted before the graft table is ever touched,
/// so a line carrying it always shows the LOCAL trace id.
#[cfg(feature = "otel")]
pub(crate) const MSG_PRE_GRAFT_DECISION: &str = "pre-graft-decision";
/// ADR-0100 B.6 cluster 7a: `secrets.rs`'s secrets-backend boot interlocks —
/// the FILE-backend open/boot-check fatal refusals, the partial-config and
/// unrecognized-scheme fatal refusals, and (feature `openbao`) the
/// missing-token-file / cannot-open / boot-check-failed OpenBao fatal
/// refusals. Every interpolated value on this target is OPERATOR-supplied
/// env (`RESTACT_SECRETS_URL`/`RESTACT_SECRETS_MOUNT`/
/// `RESTACT_SECRETS_TOKEN_FILE`, or their raw values echoed back verbatim
/// on a scheme/config error) or host/library error text (`io::Error`,
/// `secrets.rs::read_map`'s `serde_json` error — a syntax/EOF error's own
/// parse-position `Display`, or, for a data-shape error (a stored record of
/// the wrong JSON type), `read_map`'s own position-only substitute, NEVER
/// `serde_json`'s raw `Display`, which would otherwise quote the stored
/// secret's decoded value verbatim (S-1; this file
/// previously described that substitution's target as unconditionally
/// `serde_json`'s own text) — or, `#[cfg(feature =
/// "openbao")]`, `secrets_openbao.rs`'s own error text, which can echo an
/// OpenBao HTTP error body or a `ureq` `Transport` error's connection-target
/// URL — pre-existing content this conversion changes nothing about, per
/// rule 1; see `adr0100_b6_c7a_secrets_bootstrap.rs`'s
/// credential findings) — never guest-authored, so rule 8 never applies to
/// this target itself (contrast [`TARGET_GUEST_AUDIT_SECRETS`] below).
pub(crate) const TARGET_SECRETS: &str = "restact.secrets";
/// The webhook replay guard's audit lines (capacity warning, lost claim). Host-authored.
pub(crate) const TARGET_WEBHOOK_AUDIT: &str = "restact.webhook.audit";
/// ADR-0100 D4, rule 8 (superseding this pin file's own original `TARGET_SECRETS_AUDIT` host-target
/// proposal): `secrets.rs`'s D8 metadata-only audit line (`secrets-audit:`)
/// rides this `restact.guest.`-prefixed target because its `path`
/// (`object_path`) is the concrete object path the HTTP caller asked to
/// mount — D4's never-list names concrete decoded paths, and cluster 4's
/// `TARGET_GUEST_AUDIT_EGRESS`/`TARGET_GUEST_AUDIT_LLM` precedent already
/// puts exactly this shape of caller-bytes-carrying audit line on a
/// `restact.guest.audit.*` target, so `export_filter`'s wholesale
/// `restact.guest.` exclusion keeps it off any exporter even though the
/// record itself (an audit line, not a failure) is INFO level and fires on
/// every outcome. An operator who silences guest output keeps this line
/// with `…,restact.guest=off,restact.guest.audit=info` (the documented
/// residual cluster 4's own audit lines already use).
pub(crate) const TARGET_GUEST_AUDIT_SECRETS: &str = "restact.guest.audit.secrets";
/// ADR-0100 B.6 cluster 7a, rule 8: `bootstrap.rs`'s two example-verb
/// bootstrap-failure warnings (the JS and Python example deploys) ride this
/// `restact.guest.`-prefixed target — both call `deploy_source`, whose
/// compile-time syntax-check arm can return `InvokeError::Guest`'s own
/// interpreter-produced parse-error text, the SAME `Guest`-tagged variant a
/// genuine untrusted verb-deploy failure produces, even though the ROUTE
/// itself is one of this file's own hardcoded example routes, never
/// guest-chosen. **This is more than a source-derived line/column**
/// (m-5, live-confirmed): the interpreter echoes the
/// example source's own guest-chosen identifiers and string literals
/// VERBATIM, raw newlines included — a deliberately-broken fixture whose
/// source contains a literal `\n` inside a string reproduces that `\n`
/// unescaped in the warning text, which is what makes this guest-authored
/// text in the rule-8 sense rather than a mere position marker.
/// `bootstrap.rs`'s other seven `eprintln!`-derived sites (runtime
/// registration, `docs:render*` deploys, docs seeding, the demo bootstrap
/// warning) stay on the plain [`TARGET_BOOT`] above — four of those
/// (JS/Python runtime registration, `docs:render*` deploys, AND the demo
/// bootstrap warning — `bootstrap_demo` calls the same `state.exec.deploy`
/// path, round-2 R2-m3(b)) call `compile_code`
/// only, whose `DisallowedImport` variant can carry a WASM **component
/// author's own import name** (m-6): still ruled a HOST
/// target, because these are operator-configured artifacts and the
/// mechanism is host validation, not guest output, and `DeployError`'s `Display` cleans the
/// name, so no line can be forged this way (see `adr0100_b6_c7a_secrets_bootstrap.rs`'s verdict
/// table for the per-site trace and its live-driven `DisallowedImport` pins).
pub(crate) const TARGET_GUEST_BOOT: &str = "restact.guest.boot";
/// The prefix every `restact.<area>`-targeted EVENT (never a span — spans
/// are matched by name via the `SPAN_*` consts and `export_filter`'s own
/// module-path check) is targeted under. `telemetry::export_filter()`'s
/// target allowlist checks against this rather than spelling the literal a
/// second time outside this file.
/// `#[cfg_attr(not(test), allow(dead_code))]` (narrowed from a blanket
/// `#[allow(dead_code)]`): `export_filter()`'s
/// only caller today is `spans_tests.rs` (cfg(test)), so a non-test build
/// sees no reachable use — not dead scaffolding, see `telemetry.rs`'s
/// matching allow on that fn.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const EXPORT_TARGET_PREFIX: &str = "restact.";
/// D6: the guest-log target. `telemetry::export_filter()` excluded this
/// target BY NAME before any event ever minted it, so the exclusion
/// pre-dated (and now constrains) the ADR-0100 B.6 cluster 5 conversion
/// that wires it into production: `wasm_exec.rs`'s `HostState::log`
/// (`host.log`, the guest line) is this target's live minter — the
/// already-escaped `line` rides as the event's message verbatim (rule 1),
/// D6: "the OTLP log appender carries a hard-coded target filter excluding
/// the guest-log target, unreachable from `RESTACT_LOG`."
pub(crate) const TARGET_GUEST: &str = "restact.guest";
/// The exact-name exclusion above only matches
/// `TARGET_GUEST` itself, so a future SUB-target under the guest-log
/// namespace (e.g. D5's own metric is named `restact.guest.log.dropped` —
/// a stage-C target called `restact.guest.log` is a plausible next choice)
/// would fall through to the generic `EXPORT_TARGET_PREFIX` rule and be
/// exported. These two prefixes close that gap STRUCTURALLY, ahead of any
/// such sub-target ever being minted — the same "by name, not by hoping
/// the prefix rule happens not to admit it" posture `TARGET_GUEST` itself
/// documents.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TARGET_GUEST_DOT_PREFIX: &str = "restact.guest.";
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TARGET_GUEST_UNDERSCORE_PREFIX: &str = "restact.guest_";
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

/// ADR-0100 D6: the ONLY
/// targets whose OTLP log record carries a body. Default-deny — no prefix
/// matching, no wildcard, no environment variable and no `RESTACT_LOG`
/// directive can add a target or turn a body on; the log appender
/// (`telemetry.rs`'s `otlp::log_layer`) checks membership with `==`, never
/// `starts_with`. Every entry is a bare `TARGET_*` const naming a listed
/// target's doc comment "body exported: path-free" plus its audited site
/// count — `host/tests/adr0100_c7b_body_allowlist_structure.rs` pins both:
/// the declared-const shape (pin 5) and, per listed target, that its
/// production emit sites still match the audited inventory (pin 4) — a new
/// site, an edited message, or a second spelling turns that pin RED until
/// the row is re-audited and updated. Listing a further target here is
/// therefore a reviewed change to both files, never just this one.
///
/// **Scope (review C.7b m-4): the allowlist is process-wide, but the pin
/// audits only `host/src`.** `telemetry.rs`'s appender matches
/// `meta.target()` regardless of which crate the event came from — an
/// EMBEDDER (a binary built on the `restactd` library) that emits `target:
/// "restact.lifecycle"` (or `"restact.sse"`) with a path-bearing message
/// gets that message exported as a body, and no test in THIS repo can see
/// it. An embedder that reuses either literal target string is responsible
/// for its own re-audit against the path-free criterion above.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) const EXPORT_BODY_TARGETS: &[&str] = &[TARGET_SSE, TARGET_LIFECYCLE, TARGET_CONNECTIONS];

#[cfg(test)]
mod tests {
    use super::*;

    /// restact#309: the `restact.verb.tier` value is a bounded closed set, one value per source
    /// representation. A Python verb must not be reported as JavaScript.
    #[test]
    fn verb_tier_names_each_source_representation() {
        assert_eq!(verb_tier("application/wasm"), "wasm");
        assert_eq!(verb_tier("text/javascript"), "js");
        assert_eq!(verb_tier("text/x-python"), "py");
    }

    /// restact#309: the tier is a metric/span label, so a caller-chosen media type must never
    /// mint a new value. Anything outside the three registered representations falls inside
    /// the same closed set.
    #[test]
    fn verb_tier_is_a_closed_set_for_any_input() {
        for mt in ["", "text/plain", "text/x-python; charset=utf-8", "TEXT/X-PYTHON", "application/x-anything-an-attacker-picks"] {
            assert!(["wasm", "js", "py"].contains(&verb_tier(mt)), "{mt:?} -> {:?}", verb_tier(mt));
        }
    }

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
        assert_eq!(invoke_outcome(&Ok(Vec::new())).as_str(), "ok");
    }

    /// The worker tags `Err` NATIVELY, in-process, before it
    /// is ever flattened to a `code` string — so the only `Remote` the
    /// parent's `invoke_outcome` ever sees (reached only for host-side
    /// failures that never got a worker to classify anything) is
    /// `host_err`'s own `"internal"` sentinel. An earlier design
    /// re-derived a tag from `Remote`'s `code` (`"forbidden"` →
    /// policy-denied, `"cpu-budget"`/`"quota"` → fuel-exhausted) — retired,
    /// because `code` can be a guest's own chosen string, so classifying by
    /// it let a guest steer its own outcome; the dedicated `remote_outcome`
    /// helper that implemented that mapping is gone, folded into
    /// `invoke_outcome`'s `Remote` arm directly. Every code, including ones
    /// that used to steer, now classifies `WorkerFailed`.
    #[test]
    fn remote_always_classifies_worker_failed_regardless_of_code() {
        for code in ["forbidden", "cpu-budget", "quota", "internal", "script-error", ""] {
            let err = InvokeError::Remote {
                status: 500,
                code: code.to_string(),
                detail: String::new(),
                over_limit: false,
            };
            assert_eq!(
                invoke_outcome(&Err(err)),
                InvokeOutcome::WorkerFailed,
                "code={code:?}: Remote is reachable only via a host-side failure now, so it must \
                 always classify worker-failed, regardless of `code`"
            );
        }
    }

    #[test]
    fn worker_exit_as_str_matches_the_closed_enum() {
        assert_eq!(WorkerExit::Ok.as_str(), "ok");
        assert_eq!(WorkerExit::Timeout.as_str(), "timeout");
        assert_eq!(WorkerExit::Killed.as_str(), "killed");
        assert_eq!(WorkerExit::DecodeFailed.as_str(), "decode-failed");
        // An earlier form of this enum test omitted `SpawnFailed`.
        assert_eq!(WorkerExit::SpawnFailed.as_str(), "spawn-failed");
    }

    /// The PRIOR form of this
    /// oracle was unsatisfiable — it fed the SAME `Remote{code}` value
    /// through `invoke_outcome` twice, once standing in for a NATIVE class
    /// (whose `code` came from `invoke_error_parts`) and once standing in
    /// for a GUEST choosing that same reserved `code`, and asserted two
    /// different expected outcomes for it. A pure function of `code` alone
    /// cannot satisfy both — that contradiction restates B-1's original
    /// defect (classifying `Remote` by `code`) rather than pinning its fix.
    ///
    /// The REAL mechanism: under isolation the worker never leaves the
    /// parent to re-interpret a bare `code`. It classifies its OWN failure
    /// natively, in-process, on the fully-typed `InvokeError`, via
    /// `invoke_outcome(&result)` — the exact call `worker.rs`'s
    /// `RESTACT_WORKER` path makes before flattening to `code`/`detail` —
    /// and sends that tag (as a `WireOutcomeTag`) on `WireResponse.outcome`.
    /// (a) below reproduces that computation for every native class AND,
    /// separately, for a `Guest{code}` carrying each of the eight reserved
    /// codes, and asserts the tag round-trips through
    /// `WireOutcomeTag::to_invoke_outcome` back to the SAME `InvokeOutcome`
    /// `invoke_outcome` gave it — trivially true by construction for
    /// `wire_tag_for`/`to_invoke_outcome` themselves, but it pins that pair
    /// against ever drifting (a renamed or added variant missing from one
    /// side) AND pins that `Guest{..}`'s catch-all never inspects `code` —
    /// every reserved code a guest could choose still classifies (and
    /// therefore tags) as `verb-error`, because `invoke_outcome` decides the
    /// tag BEFORE the guest's `code` string even exists on the wire, not
    /// after. An unrecognized/foreign wire tag's own decode-to-fallback pin
    /// (`WireOutcomeTag`'s `#[serde(other)]` catch-all over real JSON) lives
    /// in `process_exec.rs`, alongside `WireResponse`'s other wire-shape
    /// tests, not here.
    #[test]
    fn b1_oracle_isolated_outcome_matches_in_process_for_every_native_class() {
        type Ctor = fn() -> InvokeError;
        let native_cases: &[(&str, Ctor)] = &[
            ("Timeout", || InvokeError::Timeout),
            ("OutOfMemory", || InvokeError::OutOfMemory),
            ("OutOfFuel", || InvokeError::OutOfFuel),
            ("BudgetExhausted", || InvokeError::BudgetExhausted),
            ("Unauthorized", || InvokeError::Unauthorized),
            ("Forbidden", || InvokeError::Forbidden("x".into())),
            ("PreconditionFailed", || InvokeError::PreconditionFailed("x".into())),
            ("FunctionSideEffect", || InvokeError::FunctionSideEffect("x".into())),
        ];

        for (name, make) in native_cases {
            // Call `wire_tag_for` — the SAME function `run_worker` calls —
            // rather than re-implementing its body here.
            let in_process = invoke_outcome(&Err(make()));
            let wire_tag = wire_tag_for(&Err(make()));
            let round_tripped = wire_tag.to_invoke_outcome();
            assert_eq!(
                round_tripped,
                Some(in_process),
                "B-1: native class {name}'s worker-computed wire tag {wire_tag:?} must round- \
                 trip back to the SAME in-process outcome {in_process:?}; got {round_tripped:?}"
            );
        }

        // The steering half: a guest cannot land on a native class's outcome
        // by naming that class's reserved `code` for its OWN `Guest{..}` —
        // `invoke_outcome`'s `Guest{..}` arm is `VerbError` unconditionally,
        // so the TAG the worker computes and sends is `verb-error` for every
        // one of these codes, regardless of which one the guest chose.
        let guest_reserved_codes = [
            "forbidden",
            "internal",
            "cpu-budget",
            "quota",
            "timeout",
            "memory-limit",
            "precondition-failed",
            "forbidden-side-effect",
        ];
        for code in guest_reserved_codes {
            let guest_err = || InvokeError::Guest {
                code: code.to_string(),
                message: "guest chose this reserved code".to_string(),
            };
            let in_process = invoke_outcome(&Err(guest_err()));
            assert_eq!(
                in_process,
                InvokeOutcome::VerbError,
                "sanity: in-process Guest{{..}} is ALWAYS verb-error, regardless of code"
            );
            let wire_tag = wire_tag_for(&Err(guest_err()));
            let round_tripped = wire_tag.to_invoke_outcome();
            assert_eq!(
                round_tripped,
                Some(InvokeOutcome::VerbError),
                "B-1: a GUEST-originated error carrying reserved code {code:?} must produce a \
                 wire tag that round-trips to verb-error — the guest chooses `code`, never the \
                 tag; got {round_tripped:?} from tag {wire_tag:?}"
            );
        }

        // An unrecognized/corrupted wire tag — never a value `as_str` itself
        // produces — decodes to `None`, so the caller falls back rather than
        // trusting an unparseable string. This is the plain str↔enum mapping
        // `InvokeOutcome::as_str`/`from_wire_tag` provide directly; the
        // `WireOutcomeTag` serde type's own real-JSON version of this same
        // guarantee is pinned in `process_exec.rs`.
        assert_eq!(InvokeOutcome::from_wire_tag("not-a-real-outcome"), None);
        assert_eq!(InvokeOutcome::from_wire_tag(""), None);
    }

    /// ADR-0100 C.9 gauge-race pin: `restact.events.subscribers` is the LIVE
    /// running total whatever the interleaving of connects and drops across
    /// threads. A count-then-record pair that is not atomic together can
    /// export a stale value permanently (a peak below the true count, a
    /// nonzero value after every guard dropped).
    #[cfg(feature = "otel")]
    #[test]
    fn subscribers_gauge_is_the_true_count_under_concurrent_connect_and_drop() {
        use crate::telemetry::metrics_probe::MetricsProbe;
        use std::sync::atomic::Ordering::SeqCst;

        const THREADS: usize = 8;
        const CYCLES: usize = 5000;
        const ROUNDS: usize = 8;
        const HELD: usize = 100;

        let probe = MetricsProbe::new();
        // The real callback (`subscribers_now`) on the probe's own provider,
        // not the process-global one other lib tests share.
        let _gauge = crate::telemetry::metrics::observe_gauge_on(
            &probe.meter(),
            M_EVENTS_SUBSCRIBERS,
            subscribers_now,
        );
        let read = |what: &str| -> f64 {
            let pts: Vec<_> = probe
                .collect()
                .into_iter()
                .filter(|p| p.instrument == "restact.events.subscribers")
                .collect();
            assert_eq!(pts.len(), 1, "{what}: exactly one label-free series, got {pts:?}");
            assert!(pts[0].attrs.is_empty(), "D5: no label");
            pts[0].value.expect("gauge value")
        };
        
        // Churn: many connect/drop pairs racing across threads. A stale
        // value persists only until the next record, so each round is its
        // own independent chance to observe one.
        for round in 0..ROUNDS {
            let barrier = std::sync::Barrier::new(THREADS);
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        barrier.wait();
                        for _ in 0..CYCLES {
                            drop(note_subscriber_connect());
                        }
                    });
                }
            });
            assert_eq!(EVENTS_SUBSCRIBER_COUNT.load(SeqCst), 0);
            assert_eq!(read(&format!("after churn round {round}, all closed")), 0.0);
        }

        // Hold a known count across threads.
        let barrier = std::sync::Barrier::new(THREADS);
        let held: Vec<Vec<SubscriberGuard>> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        (0..HELD).map(|_| note_subscriber_connect()).collect::<Vec<_>>()
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().expect("thread")).collect()
        });
        let n = (THREADS * HELD) as f64;
        assert_eq!(read("all held"), n);

        // Release them concurrently.
        let barrier = std::sync::Barrier::new(THREADS);
        std::thread::scope(|s| {
            for guards in held {
                s.spawn(|| {
                    barrier.wait();
                    drop(guards);
                });
            }
        });
        assert_eq!(read("all released"), 0.0);
    }
}
