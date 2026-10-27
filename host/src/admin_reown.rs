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
//! Concurrency windows (ADR-0111 honest copy): the per-verb write runs inside ADR-0108 D11's
//! per-process critical section, the object write under the object's coordinator lock. A worker
//! or peer node sees the new record when it next reloads the route (PostgreSQL: on the registry
//! NOTIFY), and an invocation already in flight finishes under the authority it started with.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::executors::ReownVerbOutcome;
use crate::http_util::{json_response, options_response, problem, problem_value};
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
    problem(StatusCode::NOT_FOUND, "not-found", "no such endpoint".into(), ROUTE)
}

fn invalid(detail: impl Into<String>) -> Response {
    problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), ROUTE)
}

pub(crate) async fn options_admin_reown(State(state): State<Arc<AppState>>) -> Response {
    if state.reown_policy.is_none() {
        return not_configured();
    }
    options_response(&["POST", "OPTIONS"])
}

/// A validated request body (ADR-0111 D3).
struct ReownRequest {
    from: String,
    to: String,
    path: String,
    subtree: bool,
    dry_run: bool,
}

fn subject_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    match obj.get(key) {
        Some(Value::String(s)) if s.trim() != s => {
            Err(format!("'{key}' must not have leading or trailing whitespace"))
        }
        Some(Value::String(s)) if !s.trim().is_empty() && !s.chars().any(|c| c.is_ascii_control()) => {
            Ok(s.clone())
        }
        Some(Value::String(_)) => Err(format!("'{key}' must be non-empty and free of control characters")),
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

/// Is `p` a data-plane object path (ADR-0111 D3)? Not: a leading `/`, a `v1` prefix, a `:` (a
/// verb segment), an `@` reserved topic, `..` or an empty segment, or anything at or under the
/// reserved delegation paths.
fn is_object_path(p: &str) -> bool {
    if p.is_empty() || p.contains(':') {
        return false;
    }
    if crate::grants::is_reserved_object_path(p) {
        return false;
    }
    let mut segs = p.split('/').peekable();
    if segs.peek() == Some(&"v1") {
        return false;
    }
    segs.all(|s| !s.is_empty() && s != ".." && !s.starts_with('@'))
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
    if from == to {
        return Err("'from' and 'to' must differ".into());
    }
    if to == "anonymous" {
        return Err("'to' must not be 'anonymous'".into());
    }
    if to.starts_with("client:") {
        return Err("'to' must not begin 'client:' (reserved for client actors)".into());
    }
    let path = match obj.get("path") {
        Some(Value::String(p)) if is_object_path(p) => p.clone(),
        Some(Value::String(_)) => return Err("'path' is not a data-plane object path".into()),
        Some(_) => return Err("'path' must be a string".into()),
        None => return Err("'path' is required".into()),
    };
    Ok(ReownRequest {
        from,
        to,
        path,
        subtree: bool_field(&obj, "subtree")?,
        dry_run: bool_field(&obj, "dryRun")?,
    })
}

/// Is the object part of `route` (or an object path itself) `path`, or under it when `subtree`?
fn selected(object: &str, path: &str, subtree: bool) -> bool {
    let object = object.trim_matches('/');
    object == path || (subtree && object.starts_with(path) && object.as_bytes().get(path.len()) == Some(&b'/'))
}

/// Is the definition at `route` anchored at `path` (its concrete ancestor, the leading run of
/// literal segments, is `path`), or under it when `subtree`? A definition with no anchor
/// (unbound, or a leading wildcard) is never selected.
fn definition_selected(route: &str, path: &str, subtree: bool) -> bool {
    selected(crate::wasm_exec::split_route(route).0, path, subtree)
        || crate::registry::concrete_ancestor(route).is_some_and(|a| selected(&a, path, subtree))
}

/// The progress of one call, for the response and the 500 body.
#[derive(Default)]
struct Progress {
    verbs: Vec<(String, ReownVerbOutcome)>,
    objects: u64,
    secret_slots: u64,
}

impl Progress {
    fn body(&self, req: &ReownRequest) -> Value {
        json!({
            "from": req.from,
            "to": req.to,
            "path": req.path,
            "subtree": req.subtree,
            "dryRun": req.dry_run,
            "verbs": self.verbs.iter().map(|(route, o)| json!({
                "route": route,
                "runsAsCleared": o.runs_as_cleared,
                "invokerCleared": o.invoker_cleared,
                "paused": o.paused,
            })).collect::<Vec<_>>(),
            "objects": self.objects,
            "skipped": { "secretSlots": self.secret_slots },
        })
    }
}

/// The store work: verbs, then objects. `Err` carries the failure text (progress stays in `prog`).
fn reown_blocking(state: &AppState, req: &ReownRequest, operator: &str, prog: &mut Progress) -> Result<(), String> {
    // Verbs come from the STORED deployments, never the registry, so native verbs are never seen.
    let mut recs: Vec<_> = state
        .store
        .deployments()
        .map_err(|e| format!("could not list deployments: {e}"))?
        .into_iter()
        .filter(|r| r.owner == req.from && definition_selected(&r.route, &req.path, req.subtree))
        .collect();
    recs.sort_by(|a, b| a.route.cmp(&b.route));
    for rec in recs {
        if req.dry_run {
            prog.verbs.push((rec.route.clone(), ReownVerbOutcome::for_record(&rec)));
            continue;
        }
        // The same per-verb critical section as `POST /v1/modules` and every verb-management
        // write (ADR-0108 D11).
        let moved = crate::management::with_verb_key(&rec.route, || state.exec.reown(&rec.route, &req.from, &req.to));
        match moved {
            None => {}
            Some(Ok(o)) => prog.verbs.push((rec.route.clone(), o)),
            Some(Err(e)) => return Err(format!("verb '{}' failed: {e:?}", crate::egress::escape_field(&rec.route))),
        }
    }

    let mut paths: Vec<String> = state
        .store
        .list_objects()
        .map_err(|e| format!("could not list objects: {e}"))?
        .into_iter()
        .filter(|p| selected(p, &req.path, req.subtree))
        .collect();
    paths.sort();
    for p in paths {
        let owner_of = |attrs: &std::collections::BTreeMap<String, String>| {
            attrs.get("$owner").cloned().unwrap_or_else(|| "anonymous".to_string())
        };
        let attrs = state.store.get_attrs(&p).map_err(|e| format!("could not read object: {e}"))?;
        if attrs.is_empty() || owner_of(&attrs) != req.from {
            continue;
        }
        // A secret-mount slot is skipped and counted (D5): moving it would let the new owner's
        // connectors splice the old owner's credential.
        if state.secrets_mount.as_deref().is_some_and(|pat| crate::secrets::mount_matches(pat, &p)) {
            prog.secret_slots += 1;
            continue;
        }
        if req.dry_run {
            prog.objects += 1;
            continue;
        }
        let mut moved = false;
        let mut failure: Option<String> = None;
        let locked = state.coordinator.with_locks(&[p.as_str()], &mut || {
            let mut fresh = state
                .store
                .get_attrs(&p)
                .map_err(|e| crate::wasm_exec::InvokeError::Trap(format!("object reload failed: {e}")))?;
            moved = false;
            if fresh.is_empty() || owner_of(&fresh) != req.from {
                return Ok(());
            }
            fresh.insert("$owner".to_string(), req.to.clone());
            // ADR-0111 D8 item 7 / ADR-0109 D10: an object reown is a committed `$owner`
            // mutation, so `updated.subject` is the operator and there is no `actor`.
            crate::provenance::stamp(&mut fresh, Some(operator), None, false);
            // The owner-move write: the count follows the owner, and the cap never refuses a reown.
            match state.store.put_attrs_owner_move(&p, &fresh) {
                Ok(()) => {
                    moved = true;
                    Ok(())
                }
                Err(e) => {
                    failure = Some(e.to_string());
                    Err(crate::wasm_exec::InvokeError::Trap(format!("object write failed: {e}")))
                }
            }
        });
        if let Err(e) = locked {
            let why = failure.unwrap_or_else(|| format!("{e:?}"));
            return Err(format!("object '{}' was not moved: {}", crate::egress::escape_field(&p), crate::egress::escape_field(&why)));
        }
        if moved {
            prog.objects += 1;
        }
    }
    Ok(())
}

pub(crate) async fn admin_reown(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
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
        tracing::dispatcher::with_default(&dispatch, || {
            let _entered = span.enter();
            let mut prog = Progress::default();
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reown_blocking(&st, &req, &operator, &mut prog)));
            if !req.dry_run {
                let part_way = if matches!(ran, Ok(Ok(()))) { "" } else { " (stopped part-way)" };
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_MGMT,
                    "warning: admin reown by '{}': '{}' -> '{}' at '{}' (subtree={}): {} verbs, {} objects, {} secret slots skipped{}",
                    crate::egress::escape_field(&operator),
                    crate::egress::escape_field(&req.from),
                    crate::egress::escape_field(&req.to),
                    crate::egress::escape_field(&req.path),
                    req.subtree,
                    prog.verbs.len(),
                    prog.objects,
                    prog.secret_slots,
                    part_way,
                );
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
                "host-error",
                format!("reown task failed: {join}"),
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
                StatusCode::INTERNAL_SERVER_ERROR,
                "store-error",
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
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/problem+json"),
            );
            resp
        }
    }
}
