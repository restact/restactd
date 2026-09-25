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
/// Widened to `pub(crate)` (ADR-0100 ruling 9, C.7b): the ONLY non-`otlp`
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
const CALLER_KIND: &str = "restact.caller.kind";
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

/// D4: "the `validate` refusal arm ... records `__unvalidated__`, never the
/// caller's bytes" — a fixed sentinel, not derived from anything the caller
/// supplied.
pub(crate) const UNVALIDATED_CONNECTOR: &str = "__unvalidated__";

// ── span names ──────────────────────────────────────────────────────────

/// Widened to `pub(crate)` (ADR-0100 ruling 9, C.7b): the log appender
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
const SPAN_MCP_CALL_TOOL: &str = "restact.mcp.call_tool";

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
        // `"host-error"` sentinel now — every OTHER case this used to
        // classify by `code` (a guest's own chosen code, an execute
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
        | Err(InvokeError::Refused { .. })
        | Err(InvokeError::NotFound) => InvokeOutcome::VerbError,
    }
}

/// The WORKER's tag computation, extracted to ONE function so the
/// `RESTACT_WORKER` path (`lib.rs`'s `run_worker`) and the oracle pin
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

/// `restact.verb.kind`/`restact.verb.tier`: `function`/`action`; `wasm`/`js`.
/// `tier` is derived from the deployed verb's `source_media_type`
/// (ADR-0024's interpreted path): `js` for anything other than
/// `"application/wasm"` — the only interpreted tier this host runs today —
/// `wasm` for `"application/wasm"` itself. The predicate lives HERE, in
/// the facade, not spelled out at each call
/// site — every telemetry call site passes the raw `source_media_type`
/// straight through.
pub(crate) fn verb_tier(source_media_type: &str) -> &'static str {
    if source_media_type != "application/wasm" {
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
) {
    // `restact.caller.kind` is ALSO a declared field of
    // `restact.invoke` (`invoke_span` above). This function writes onto
    // whatever span its caller passes as `current()` — today that is one of:
    // `restact.auth` (the `/v1/{*path}` dispatch path and `upload_module`,
    // each of which mints its own); `http.server` (B3 made it ROUTER-WIDE, so
    // it is ambient-current for every embedder-registered custom/native
    // route's `authenticate_request` call in `lib.rs`'s generic `on(...)`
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
    span.record(CALLER_KIND, caller_kind(principal));
    if let Some(id) = enduser_id(principal) {
        span.record(ENDUSER_ID, id);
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
/// hit; `egress.rs` mints no code outside this list) rather than a panic,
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
    EgressBusy,
    EgressMethodRefused,
    ConnectorTypedNotHttp,
    ConnectorBirthUngoverned,
    EgressUnavailableInWorker,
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
            EgressOutcome::EgressBusy => "egress-busy",
            EgressOutcome::EgressMethodRefused => "egress-method-refused",
            EgressOutcome::ConnectorTypedNotHttp => "connector-typed-not-http",
            EgressOutcome::ConnectorBirthUngoverned => "connector-birth-ungoverned",
            EgressOutcome::EgressUnavailableInWorker => "egress-unavailable-in-worker",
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
            "egress-busy" => EgressOutcome::EgressBusy,
            "egress-method-refused" => EgressOutcome::EgressMethodRefused,
            "connector-typed-not-http" => EgressOutcome::ConnectorTypedNotHttp,
            "connector-birth-ungoverned" => EgressOutcome::ConnectorBirthUngoverned,
            "egress-unavailable-in-worker" => EgressOutcome::EgressUnavailableInWorker,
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

pub(crate) fn record_policy_allow(span: &tracing::Span) {
    span.record(POLICY_DECISION, "allow");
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
/// caller-derived string.
pub(crate) fn record_policy_deny(span: &tracing::Span, reason: PolicyDenyReason) {
    span.record(POLICY_DECISION, "deny");
    span.record(POLICY_REASON, reason.as_str());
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

/// `restact.mcp.call_tool` (D4): wraps the MCP facet's tool call — arguments
/// and result never recorded (D4's never-list: verb inputs/results).
pub(crate) fn mcp_call_tool_span() -> tracing::Span {
    tracing::info_span!(SPAN_MCP_CALL_TOOL)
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
/// `lib.rs`'s SSE-subscribe event target (D4: "SSE subscriptions get an
/// event … never a long-lived span" — a bare, static message, never the
/// concrete topic).
///
/// **body exported: path-free** (ADR-0100 ruling 9, 2026-09-24 amendment;
/// re-audited 2026-09-25 at 3b78013): ONE production site,
/// `host/src/lib.rs:2843`, `tracing::debug!(target: TARGET_SSE, "sse
/// subscribe")` — a compile-time string literal, no interpolation, DEBUG
/// level. Listed in [`EXPORT_BODY_TARGETS`] below.
pub(crate) const TARGET_SSE: &str = "restact.sse";
/// `process_exec.rs`'s worker-plumbing diagnostics (e.g. a stdin-write
/// EPIPE after a successful spawn) — a `tracing` event target rather than a
/// raw `eprintln!`, so it is subject to the SAME export-filter admission
/// rule as every other diagnostic this crate emits (D1).
pub(crate) const TARGET_WORKER: &str = "restact.worker";
/// ADR-0100 B.6 cluster 1: `registrations.rs`'s schedule/subscription
/// diagnostics (a quota-exceeded skip, a firing-task/claim-persist failure,
/// a min-gap drop, a lagged subscription-delivery skip, and the `postgres`-
/// feature reload failure) — a `tracing` event target rather than a raw
/// `eprintln!`, so each is subject to the SAME export-filter admission rule
/// as every other diagnostic this crate emits (D1). The plain "firing
/// failed" line (`registrations.rs`'s own, not the task-panic one) targets
/// [`TARGET_GUEST_REGISTRATIONS`] below instead, per rule 8. The `pg/`
/// backend's registration-change NOTIFY failure (send side,
/// `pg/coordinator.rs`) and its listener's three lines (receive side,
/// `pg/events.rs`'s `spawn_registration_listener`) also target this
/// constant, by the target-coherence ruling documented on
/// [`TARGET_STORE_PG`] below.
pub(crate) const TARGET_REGISTRATIONS: &str = "restact.registrations";
/// A registration firing's failure line interpolates the invocation's error,
/// which can carry guest-authored text (a verb's thrown message). It rides the
/// `restact.guest.` prefix so stderr keeps it and `export_filter` — which
/// excludes that whole prefix — never hands it to an exporter (D4 never-list).
pub(crate) const TARGET_GUEST_REGISTRATIONS: &str = "restact.guest.registrations";
/// ADR-0100 B.6 cluster 1: `events.rs`'s durable event log persist-failure
/// diagnostic — same reasoning as [`TARGET_REGISTRATIONS`] above (two consts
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
/// and `pg/events.rs`'s `spawn_registration_listener`'s three lines (the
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
/// (`EgressBoot::Fatal`'s exit(1) line and `EgressBoot::On`'s loopback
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
/// async-context refusal (fully static text). ADR-0100 ruling 9 (2026-09-24,
/// m-1, review-B6-c7b.md): this "never a caller/guest byte" claim was FALSE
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
/// `query_objects_capped` diagnostics, whose `prefix` is either `""` (the
/// plain `GET /v1` listing), a GUEST-chosen prefix from `obj.query`, or an
/// embedder native verb's own prefix (`NativeCtx::query`, the public
/// `query_objects`) (`store_error`, ERROR — the store read itself failed,
/// fail-closed; `scan_cap_hit`, WARN — a degraded short page, not a
/// failure).
pub(crate) const TARGET_GUEST_WASM: &str = "restact.guest.wasm";
/// ADR-0100 B.6 cluster 5: `guest_log.rs`'s drop marker (`emit_marker`) —
/// ruled a HOST target, not a guest one: `route` is the host-minted
/// DEPLOYED ROUTE PATTERN (never the caller's concrete route),
/// `count`/`reason` are host-computed, and `window` is a compile-time
/// constant, so nothing on this line is guest-authored text.
pub(crate) const TARGET_TELEMETRY: &str = "restact.telemetry";
/// ADR-0100 B.6 cluster 6: `lib.rs`'s boot-time configuration diagnostics —
/// store/coordinator selection (`open_backends`, `select_fs_coordinator`),
/// the governed-creation interlock, the isolation-fallback notice, the
/// trusted-header-plus-OIDC warning, the `RESTACT_OBJECT_BINDING` warning,
/// and the OIDC configuration refusals/warning — a `tracing` event target
/// rather than a raw `eprintln!`, so each is subject to the SAME
/// export-filter admission rule as every other diagnostic this crate emits
/// (D1). (The readiness-probe unreachable warning reuses the pre-existing
/// [`LOG_READYZ`] target above, not this constant — it is not one of this
/// target's own sites; review-B6-c6.md n-6.) Every interpolated value on
/// this target is OPERATOR-supplied env (e.g. `RESTACT_DATA_DIR`,
/// `RESTACT_OBJECT_BINDING`, `RESTACT_OIDC_JWKS_URL`) or host/library error
/// text — `sqlx`'s connection error, or an `io::Error` (including the
/// lock-establishment failure, whose message `FileLockCoordinator::open`
/// builds around the operator's own lock-dir path, `coordinator.rs:331-336`
/// — NOT a `Display` of `FileLockCoordinator` itself; review-B6-c6.md n-6)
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
/// ADR-0100 B.6 cluster 6: `lib.rs`'s process-lifecycle notices — today,
/// only the shutdown-signal-received drain notice (`shutdown_signal`).
/// Fully static text; never guest- or caller-authored.
///
/// **body exported: path-free** (ADR-0100 ruling 9, 2026-09-24 amendment;
/// re-audited 2026-09-25 at 3b78013): ONE production site,
/// `host/src/lib.rs:2164-2167`, `tracing::info!(target: TARGET_LIFECYCLE,
/// "shutdown signal received; draining in-flight requests")` — a
/// compile-time string literal, no interpolation, INFO level. Listed in
/// [`EXPORT_BODY_TARGETS`] below.
pub(crate) const TARGET_LIFECYCLE: &str = "restact.lifecycle";
/// ADR-0100 B.6 cluster 6: `lib.rs`'s per-request auth diagnostic — today,
/// only the OIDC-token-rejection warning (`auth: OIDC rejected token:
/// {e}`). `{e}` is `oidc::OidcError`'s own `Display` (`oidc.rs`) — MOST
/// variants are fixed host strings or wrap `jsonwebtoken`'s own fixed-tag
/// or claim-NAME (never claim VALUE) error text, but two carry more than
/// that (review-B6-c6.md m-2, source-traced and live-probed there):
/// `Jwks(m)` wraps `ureq`/`io`/`serde_json` text — the operator's OWN JWKS
/// URL, including any userinfo credential in it (`ureq` 2.12's
/// `Transport` `Display` prints the full URL), and, on a parse failure,
/// `serde_json`'s quotation of values from the JWKS SERVER's own response
/// body; `UnsupportedKey(m)` Debug-prints the JWKS-sourced JWK's own
/// parameters (e.g. an `oct` JWK's `k`). The one CALLER-chosen content
/// anywhere on this line is `Verify`'s base64 case, which renders one
/// invalid signature byte as a DECIMAL NUMBER plus its offset (`base64`
/// 0.22's own `Invalid symbol N, offset M` wording) — never the byte's own
/// text/character form. So this line never echoes the rejected token's raw
/// claims/`iss`/`aud`/`kid` bytes, or any other caller-chosen TEXT, and
/// does not need the `restact.guest.` prefix (rule 8 does not apply) — but,
/// unlike the rest of this crate's `restact.boot`-family diagnostics, it is
/// not "host/library text only" either; see review-B6-c6.md m-2's full
/// per-variant trace, and n-7 (DEFERRED, stage C) for the pre-existing
/// `UnsupportedKey`/`Jwks` JWKS-content exposure this target now makes
/// exportable.
/// Distinct from the pre-existing `restact.auth` SPAN name (`SPAN_AUTH`
/// above) — `TARGET_INVOKE`/the `restact.invoke` span already share a name
/// the same way (review B6-c34.md n-2).
pub(crate) const TARGET_AUTH: &str = "restact.auth";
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
/// secret's decoded value verbatim (S-1, review-B6-c7a.md; this file
/// previously described that substitution's target as unconditionally
/// `serde_json`'s own text) — or, `#[cfg(feature =
/// "openbao")]`, `secrets_openbao.rs`'s own error text, which can echo an
/// OpenBao HTTP error body or a `ureq` `Transport` error's connection-target
/// URL — pre-existing content this conversion changes nothing about, per
/// rule 1; DEFERRED for stage C review, `adr0100_b6_c7a_secrets_bootstrap.rs`'s
/// credential findings) — never guest-authored, so rule 8 never applies to
/// this target itself (contrast [`TARGET_GUEST_AUDIT_SECRETS`] below).
pub(crate) const TARGET_SECRETS: &str = "restact.secrets";
/// ADR-0100 B.6 cluster 7a, rule 8 (ruling 2026-09-23, `brief-B6-c7a-impl.md`,
/// superseding this pin file's own original `TARGET_SECRETS_AUDIT` host-target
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
/// (review-B6-c7a.md m-5, live-confirmed): the interpreter echoes the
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
/// path, review-B6-c7a.md round-2 R2-m3(b)) call `compile_code`
/// only, whose `DisallowedImport` variant can carry a WASM **component
/// author's own import name** (review-B6-c7a.md m-6): still ruled a HOST
/// target, because these are operator-configured artifacts and the
/// mechanism is host validation, not guest output, and the name itself is
/// confined to wasmparser's extern-name grammar — a name containing a
/// newline is rejected outright with a fixed message, so no line can be
/// forged this way (see `adr0100_b6_c7a_secrets_bootstrap.rs`'s verdict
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

/// ADR-0100 ruling 9 (2026-09-24, P-2 option A, the D6 amendment): the ONLY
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
/// EMBEDDER (e.g. tabularasa's own `src/`) that emits `target:
/// "restact.lifecycle"` (or `"restact.sse"`) with a path-bearing message
/// gets that message exported as a body, and no test in THIS repo can see
/// it. An embedder that reuses either literal target string is responsible
/// for its own re-audit against the path-free criterion above.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) const EXPORT_BODY_TARGETS: &[&str] = &[TARGET_SSE, TARGET_LIFECYCLE];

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
        assert_eq!(invoke_outcome(&Ok(Vec::new())).as_str(), "ok");
    }

    /// The worker tags `Err` NATIVELY, in-process, before it
    /// is ever flattened to a `code` string — so the only `Remote` the
    /// parent's `invoke_outcome` ever sees (reached only for host-side
    /// failures that never got a worker to classify anything) is
    /// `host_err`'s own `"host-error"` sentinel. An earlier design
    /// re-derived a tag from `Remote`'s `code` (`"forbidden"` →
    /// policy-denied, `"cpu-budget"`/`"quota"` → fuel-exhausted) — retired,
    /// because `code` can be a guest's own chosen string, so classifying by
    /// it let a guest steer its own outcome; the dedicated `remote_outcome`
    /// helper that implemented that mapping is gone, folded into
    /// `invoke_outcome`'s `Remote` arm directly. Every code, including ones
    /// that used to steer, now classifies `WorkerFailed`.
    #[test]
    fn remote_always_classifies_worker_failed_regardless_of_code() {
        for code in ["forbidden", "cpu-budget", "quota", "host-error", "script-error", ""] {
            let err = InvokeError::Remote {
                status: 500,
                code: code.to_string(),
                detail: String::new(),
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
    /// `invoke_outcome(&result)` — the exact call `lib.rs`'s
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
            "host-error",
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
}
