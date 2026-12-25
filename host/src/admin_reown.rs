//! The operator ownership-recovery endpoint (`POST /admin/reown`, ADR-0111 D3).
//!
//! Ownership is otherwise fixed (ADR-0111 D1). This route lets a configured operator (a
//! `sub:`-only `RESTACT_ADMIN_REOWN` list) move the verbs and objects one subject owns, under a
//! path, to another subject. It is the only code path that changes an owner.
//!
//! Gate order mirrors [`crate::admin::admin_reset`]: off -> 404 (OPTIONS included), authenticate,
//! path-scoped sub-token -> 403, anonymous -> 401, non-operator -> 403, then the body (400).
//!
//! Verbs move first, then objects, each in sorted order, each item atomically; the call as a
//! whole is not atomic. A store error part-way is a `500` carrying the counts already done, and a
//! retry finishes the move (the `from` filter skips what already moved).
//!
//! Concurrency windows (ADR-0111 honest copy): the per-verb write runs in the verb critical
//! section (cluster-wide on PostgreSQL, per-process elsewhere) and, under a coupled binding, the
//! anchor object's lock too (restact#1169); the object write under the object's coordinator lock. A worker
//! or peer node sees the new record when it next reloads the route (PostgreSQL: on the registry
//! NOTIFY), and an invocation already in flight finishes under the authority it started with.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde_json::Value;

use crate::app_state::AppState;
use crate::executors::{Executor, ReownVerbOutcome};
use crate::http_util::{json_response, problem, problem_value, RequestBody};
use crate::reown::{self, Env, MoveVerb, Progress, ReownRequest};
use crate::wasm_exec::DeployError;
use crate::{authenticate_in_span, deny_anonymous_mutation};

const ROUTE: &str = "/admin/reown";

/// The route's own body cap: the request is two short subjects and a path.
pub(crate) const MAX_BODY_BYTES: usize = 64 * 1024;

/// Route-level off-gate, outermost on the route: off -> 404 before any body is read, so the
/// cap below it (and the global module cap) never answers 413 for a route that does not exist.
pub(crate) async fn off_gate(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if state.reown_policy.is_none() {
        return not_configured();
    }
    next.run(req).await
}

fn not_configured() -> Response {
    crate::http_util::not_found_response(ROUTE)
}

fn invalid(detail: impl Into<String>) -> Response {
    problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), ROUTE)
}

/// A string member of the body, with the HTTP-only presence and type checks; the value rules
/// are the engine's ([`crate::reown::check_subject`]).
fn subject_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    match obj.get(key) {
        Some(Value::String(s)) => {
            reown::check_subject(key, s)?;
            Ok(s.clone())
        }
        Some(_) => Err(format!("'{key}' must be a string")),
        None => Err(format!("'{key}' is required")),
    }
}

fn bool_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<bool, String> {
    match obj.get(key) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("'{key}' must be a boolean")),
    }
}

fn parse_request(headers: &HeaderMap, body: &[u8]) -> Result<ReownRequest, String> {
    let ctype = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    if ctype != "application/json" {
        return Err("Content-Type must be application/json".into());
    }
    let v: Value = crate::strict_json::from_slice(body).map_err(|e| format!("body is not valid JSON: {e}"))?;
    let Value::Object(obj) = v else {
        return Err("body must be a JSON object".into());
    };
    if let Some(k) = obj.keys().find(|k| !["from", "to", "path", "subtree", "dryRun"].contains(&k.as_str())) {
        return Err(format!("unknown member '{}'", crate::egress::escape_field(k)));
    }
    let from = subject_field(&obj, "from")?;
    let to = subject_field(&obj, "to")?;
    reown::check_pair(&from, &to)?;
    let path = match obj.get("path") {
        Some(Value::String(p)) if reown::is_object_path(p) => p.clone(),
        Some(Value::String(_)) => return Err(reown::PATH_REFUSED.into()),
        Some(_) => return Err("'path' must be a string".into()),
        None => return Err("'path' is required".into()),
    };
    ReownRequest::new(&from, &to, &path, bool_field(&obj, "subtree")?, bool_field(&obj, "dryRun")?)
}

/// The server's side of a verb move: its executor re-indexes the node's registry.
struct ExecVerbs<'a>(&'a dyn Executor);

impl MoveVerb for ExecVerbs<'_> {
    fn move_verb(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>> {
        self.0.reown(route, from, to)
    }
}

fn reown_blocking(state: &AppState, req: &ReownRequest, operator: &str, prog: &mut Progress) -> Result<(), String> {
    let env = Env {
        store: state.store.as_ref(),
        coordinator: state.coordinator.as_ref(),
        verbs: &ExecVerbs(state.exec.as_ref()),
        secrets_mount: state.secrets_mount.as_deref(),
        updated_by: operator,
        lock_anchors: state.object_binding.is_coupled(),
        mark: crate::replay_floor::MarkSource::Bus(&state.event_bus),
    };
    reown::run(&env, req, prog, &mut |_| Ok(()))
}

pub(crate) async fn admin_reown(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RequestBody(body): RequestBody,
) -> Response {
    let Some(policy) = state.reown_policy.clone() else {
        return not_configured();
    };
    let (principal, deleg) = match authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // An anonymous mutation is a 401 with the body unparsed; a body that repeats a member
    // name is then refused before any authority decision.
    if let Some(deny) = deny_anonymous_mutation(&state, &principal, &Method::POST) {
        return deny;
    }
    if let Some(resp) = crate::strict_json::repeat_refusal(&body, ROUTE) {
        return resp;
    }
    // ADR-0092 D4: admin operations are never permitted for a sub-token.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, ROUTE) {
        return resp;
    }
    // ADR-0109 D7 / ADR-0111 D8 item 6: host administration is not an application
    // outcome, so it is refused under delegation, whatever the grant.
    if let Some(resp) = crate::delegation::deny_surface(&deleg, ROUTE) {
        return resp;
    }
    if let Some(deny) = deny_anonymous_mutation(&state, &principal, &Method::POST) {
        return deny;
    }
    // No resource context: `sub:` matchers only (enforced at boot).
    if !policy.iter().any(|s| s.matches(&principal, "")) {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "caller matches no RESTACT_ADMIN_REOWN subject".into(),
            ROUTE,
        );
    }
    let req = match parse_request(&headers, &body) {
        Ok(r) => r,
        Err(detail) => return invalid(detail),
    };

    // A move holds no wasm permit, so it shares the reset gate instead, to the end of the blocking work (ADR-0047).
    // A dry run stores nothing.
    let share = if req.dry_run {
        None
    } else {
        let Some(share) = state.reset_gate.try_share() else {
            return crate::admin::reset_refusal(ROUTE);
        };
        Some(share)
    };

    // The audit line is emitted INSIDE the blocking closure: the move runs to completion on the
    // blocking pool even if this future is dropped (a client or proxy timeout), so its record
    // must not depend on the response path. Both the tracing dispatch and the request span cross
    // the hop (ADR-0100 D4), so the audit event keeps the `http.server` ancestry; a panic in the
    // move is audited as part-way and then resumed.
    let st = state.clone();
    let operator = principal.subject.clone().unwrap_or_default();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let span = tracing::Span::current();
    let joined = tokio::task::spawn_blocking(move || {
        let _share = share;
        tracing::dispatcher::with_default(&dispatch, || {
            let _entered = span.enter();
            let mut prog = Progress::default();
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reown_blocking(&st, &req, &operator, &mut prog)));
            if !req.dry_run {
                let part_way = !matches!(ran, Ok(Ok(())));
                tracing::warn!(target: crate::telemetry::facade::TARGET_MGMT, "{}", prog.audit_message(&operator, &req, part_way));
            }
            match ran {
                Ok(res) => (req, prog, res),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        })
    })
    .await;
    let (req, prog, res) = match joined {
        Ok(t) => t,
        Err(join) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "reown", ROUTE, join).to_string(),
                ROUTE,
            )
        }
    };

    match res {
        Ok(()) => json_response(StatusCode::OK, prog.body(&req)),
        Err(detail) => {
            // A store error part-way: the counts already done ride in the problem body; a retry
            // completes the move.
            let mut body = problem_value(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                format!("reown stopped part-way (retry to finish): {detail}"),
                ROUTE,
            );
            if let (Some(o), Value::Object(counts)) = (body.as_object_mut(), prog.body(&req)) {
                for (k, v) in counts {
                    if matches!(k.as_str(), "verbs" | "objects" | "skipped") {
                        o.insert(k, v);
                    }
                }
            }
            let mut resp = json_response(StatusCode::INTERNAL_SERVER_ERROR, body);
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/problem+json"));
            resp
        }
    }
}
