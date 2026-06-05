//! The management plane: verb upload + verb-property CRUD.
//!
//! `POST /v1/modules` (upload/register a verb — wasm or interpreted source) and
//! the `:verb/{code,policy,meta,props}` property plane (GET/PUT/DELETE), each
//! gated by the verb's policy. Content negotiation on `code` (source vs wasm),
//! F-2 conditional requests, and source-deploy quota metering live here.

use super::*;

use crate::discovery::verb_descriptor_json;

#[derive(Deserialize)]
pub(crate) struct UploadParams {
    /// Route id to deploy under, e.g. `docs:summarize` or `docs/{id}:wordCount`.
    verb: String,
    /// Invocation taxonomy: `function` (GET) or `action` (POST, default).
    kind: Option<String>,
    /// Execute visibility: `public` (default) or `owner` (MOO subset; ADR-0017).
    exec: Option<String>,
    /// Capability grant: `deny` withholds the compose capability even if the
    /// component imports it (E-3 attenuation). Default: grant what's declared.
    compose: Option<String>,
    /// Capability grant: `deny` withholds the object-data capability even if the
    /// component imports it (ADR-0023). Default: grant what's declared.
    object: Option<String>,
    /// Capability grant: `deny` withholds the event-publish capability even if the
    /// component imports it (ADR-0030). Default: grant what's declared.
    event: Option<String>,
    /// Output media type the invocation response should carry (e.g. `text/html`).
    /// Absent → the default `application/octet-stream` (ADR-0023).
    produces: Option<String>,
    /// Comma-separated verb ids this module may call (declared call graph).
    calls: Option<String>,
    fuel: Option<u64>,
    mem_mb: Option<usize>,
    wall_ms: Option<u64>,
    /// Source language the verb was authored in (MIME; ADR-0010). The compiled
    /// wasm is uploaded either way; this records provenance (e.g.
    /// `text/javascript` for a JS source verb). Default `application/wasm`.
    lang: Option<String>,
}

/// Parse the `kind` upload param; defaults to `action`.
pub(crate) fn parse_kind(s: Option<&str>) -> VerbKind {
    match s {
        Some("function") => VerbKind::Function,
        _ => VerbKind::Action,
    }
}

/// Management plane: upload + register a verb component.
pub(crate) async fn upload_module(
    State(state): State<Arc<AppState>>,
    Query(p): Query<UploadParams>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // The uploader becomes the verb's owner (anonymous if unauthenticated).
    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if body.len() > MAX_MODULE_BYTES {
        return problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "module-too-large",
            format!("module is {} bytes; limit is {MAX_MODULE_BYTES}", body.len()),
            &p.verb,
        );
    }
    let bytes = body.to_vec();

    let d = Limits::default();
    let limits = Limits {
        fuel: p.fuel.unwrap_or(d.fuel),
        memory_bytes: p.mem_mb.map(|m| m * 1024 * 1024).unwrap_or(d.memory_bytes),
        wall_clock_ms: p.wall_ms.unwrap_or(d.wall_clock_ms),
    };
    let allowed_calls: HashSet<String> = p
        .calls
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let kind = parse_kind(p.kind.as_deref());
    // Owner = uploader; execute visibility from the `exec` param (default public).
    let mut policy = Policy::default_for(principal.label());
    if p.exec.as_deref() == Some("owner") {
        policy.execute = Visibility::Owner;
    }
    let grant_compose = p.compose.as_deref() != Some("deny");
    let grant_data = p.object.as_deref() != Some("deny");
    let grant_event = p.event.as_deref() != Some("deny");
    // Validate `produces` at the management plane so a bad value fails visibly
    // here (201 + silently-dropped header otherwise; review M2).
    if let Some(pr) = &p.produces {
        if HeaderValue::from_str(pr).is_err() {
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid-input",
                "produces is not a valid media type".into(),
                &p.verb,
            );
        }
    }
    let source_media_type = p.lang.as_deref().unwrap_or("application/wasm");

    let opts = DeployOptions {
        kind,
        limits,
        allowed_calls,
        source_media_type: source_media_type.to_string(),
        policy,
        grant_compose,
        grant_data,
        grant_event,
        produces: p.produces.clone(),
    };
    // `application/wasm` is a component, deployed directly. Any other media type
    // is SOURCE for a language the host interprets via a shared runtime
    // (ADR-0010 / ADR-0024): deploy_source stores it and binds the runner, or
    // returns UnsupportedLanguage (→ 415) when no runtime is registered.
    // Deploy (and, for source, the compile-only validation parse) is CPU-bound
    // wasm work; run it off the async runtime thread like the invoke/data-plane
    // handlers, so an upload can't stall the runtime (perf-F5).
    let want_wasm = source_media_type == "application/wasm";
    // Meter the source-deploy path against the uploader's quota: validating a
    // source runs the interpreter over untrusted bytes, so an over-quota tenant is
    // refused before that work, and each accepted source deploy is debited a
    // representative cost (closes the denial-of-wallet, security-F1).
    if !want_wasm && state.exec.quota_exceeded(principal.label()) {
        return invoke_error_to_problem(&p.verb, InvokeError::Quota);
    }
    let exec = state.exec.clone();
    let verb = p.verb.clone();
    let result = tokio::task::spawn_blocking(move || {
        if want_wasm {
            exec.deploy(&verb, &bytes, opts)
        } else {
            exec.deploy_source(&verb, &bytes, opts)
        }
    })
    .await
    .unwrap_or_else(|j| Err(DeployError::Io(format!("deploy task failed: {j}"))));
    if !want_wasm && result.is_ok() {
        state.exec.quota_debit(principal.label(), SOURCE_DEPLOY_FUEL);
    }
    match result {
        Ok(info) => json_response(
            StatusCode::CREATED,
            serde_json::json!({
                "verb": p.verb,
                "kind": kind.as_str(),
                "sha256": info.sha256,
                "imports": info.imports,
            }),
        ),
        Err(DeployError::InvalidComponent(e)) => problem(
            StatusCode::BAD_REQUEST,
            "invalid-component",
            format!("not a valid WebAssembly component: {e}"),
            &p.verb,
        ),
        Err(DeployError::DisallowedImport(bad)) => problem(
            StatusCode::FORBIDDEN,
            "disallowed-import",
            format!("module imports forbidden interface '{bad}'"),
            &p.verb,
        ),
        Err(DeployError::Io(e)) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store-error",
            format!("could not persist module: {e}"),
            &p.verb,
        ),
        Err(DeployError::Conflict(m)) => problem(StatusCode::CONFLICT, "conflict", m, &p.verb),
        Err(DeployError::UnsupportedLanguage(l)) => problem(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-language",
            format!("no runtime for source language '{l}'"),
            &p.verb,
        ),
        Err(DeployError::InvalidSource(m)) => {
            problem(StatusCode::UNPROCESSABLE_ENTITY, "invalid-source", m, &p.verb)
        }
    }
}

/// The verb-property management plane (Milestone F-1): code (GET/PUT/DELETE),
/// policy (GET/PUT), meta (GET). Each access is governed by the verb's policy.
pub(crate) fn property_op(
    state: &Arc<AppState>,
    route: &str,
    prop: &str,
    method: &Method,
    principal: &Principal,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    // The verb must exist; its policy governs property access.
    let policy = match state.exec.verb_policy(route) {
        Some(p) => p,
        None => {
            return problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no verb deployed at '{route}'"),
                route,
            )
        }
    };
    let read_verb = format!("{route}/{prop}"); // for restact_verb context

    match (prop, method) {
        ("code", &Method::GET) => {
            if let Some(r) = deny(&policy, policy::Action::Read, principal, route) {
                return r;
            }
            // Content negotiation (ADR-0010): a source-language verb returns its
            // SOURCE by default (and for `text/javascript` / `*/*`); an explicit
            // `Accept: application/wasm` returns the executable (the shared
            // runner). A wasm verb only has the wasm representation.
            let wants_wasm =
                header_str(headers, ACCEPT).unwrap_or("*/*").contains("application/wasm");
            let (bytes, sha, ctype) = match (wants_wasm, state.exec.verb_source(route)) {
                (false, Some((b, s, mt))) => (b, s, mt),
                _ => match state.exec.verb_code(route) {
                    Some((b, s)) => (b, s, "application/wasm".to_string()),
                    None => {
                        return problem(StatusCode::NOT_FOUND, "not-found", "no code stored".into(), route)
                    }
                },
            };
            let etag = format!("\"{sha}\"");
            // Conditional GET (F-2): If-None-Match → 304.
            if let Some(inm) = header_str(headers, IF_NONE_MATCH) {
                if inm == "*" || inm.split(',').any(|t| t.trim() == etag) {
                    return etag_response(StatusCode::NOT_MODIFIED, &etag, &ctype, Vec::new());
                }
            }
            etag_response(StatusCode::OK, &etag, &ctype, bytes)
        }
        ("code", &Method::PUT) => {
            if let Some(r) = deny(&policy, policy::Action::Write, principal, route) {
                return r;
            }
            // Content negotiation (ADR-0010): `application/wasm` (or no type) is a
            // component, replaced directly; any other media type is SOURCE for a
            // host runtime (ADR-0024) — `replace_source`, which 415s if the
            // language is unregistered. Parameters (`; charset=…`) are stripped.
            let ct = header_str(headers, CONTENT_TYPE).unwrap_or("");
            let media = ct.split(';').next().unwrap_or(ct).trim();
            let is_wasm = media.is_empty() || media == "application/wasm";
            // Optimistic concurrency (F-2): If-Match compares the representation
            // being replaced — the source hash for a source verb, else the wasm.
            if let Some(im) = header_str(headers, IF_MATCH) {
                let cur = if is_wasm {
                    state.exec.verb_code(route).map(|(_, sha)| format!("\"{sha}\""))
                } else {
                    state.exec.verb_source(route).map(|(_, sha, _)| format!("\"{sha}\""))
                }
                .unwrap_or_default();
                if im != "*" && im.split(',').all(|t| t.trim() != cur) {
                    return problem(
                        StatusCode::PRECONDITION_FAILED,
                        "conflict",
                        "If-Match precondition failed".into(),
                        route,
                    );
                }
            }
            // Meter the source-replace path against the uploader's quota, like the
            // POST upload (security-F1): replacing source re-validates (re-parses)
            // it, so refuse an over-quota tenant and debit on success.
            if !is_wasm && state.exec.quota_exceeded(principal.label()) {
                return invoke_error_to_problem(route, InvokeError::Quota);
            }
            let put_result = if is_wasm {
                state.exec.replace_code(route, &body)
            } else {
                state.exec.replace_source(route, &body, media)
            };
            if !is_wasm && matches!(put_result, Some(Ok(_))) {
                state.exec.quota_debit(principal.label(), SOURCE_DEPLOY_FUEL);
            }
            match put_result {
                Some(Ok(info)) => {
                    let etag = format!("\"{}\"", info.sha256);
                    etag_response(StatusCode::NO_CONTENT, &etag, "application/wasm", Vec::new())
                }
                Some(Err(DeployError::InvalidComponent(e))) => problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-component",
                    format!("not a valid WebAssembly component: {e}"),
                    route,
                ),
                Some(Err(DeployError::DisallowedImport(b))) => problem(
                    StatusCode::FORBIDDEN,
                    "disallowed-import",
                    format!("module imports forbidden interface '{b}'"),
                    route,
                ),
                Some(Err(DeployError::Io(e))) => problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store-error",
                    format!("could not persist module: {e}"),
                    route,
                ),
                Some(Err(DeployError::Conflict(m))) => {
                    problem(StatusCode::CONFLICT, "conflict", m, route)
                }
                Some(Err(DeployError::UnsupportedLanguage(l))) => problem(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "unsupported-language",
                    format!("no runtime for source language '{l}'"),
                    route,
                ),
                Some(Err(DeployError::InvalidSource(m))) => {
                    problem(StatusCode::UNPROCESSABLE_ENTITY, "invalid-source", m, route)
                }
                None => problem(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "verb does not exist; create it via POST /v1/modules".into(),
                    route,
                ),
            }
        }
        ("code", &Method::DELETE) => {
            if let Some(r) = deny(&policy, policy::Action::Write, principal, route) {
                return r;
            }
            if state.exec.remove(route) {
                empty_response(StatusCode::NO_CONTENT)
            } else {
                problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route)
            }
        }
        ("policy", &Method::GET) => {
            if let Some(r) = deny(&policy, policy::Action::Read, principal, route) {
                return r;
            }
            json_response(StatusCode::OK, policy_json(&policy))
        }
        ("policy", &Method::PUT) => {
            if let Some(r) = deny(&policy, policy::Action::Write, principal, route) {
                return r;
            }
            let np = match parse_policy_body(&body, &policy) {
                Ok(p) => p,
                Err(m) => return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route),
            };
            match state.exec.set_policy(route, np) {
                Some(Ok(())) => empty_response(StatusCode::NO_CONTENT),
                Some(Err(e)) => problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store-error",
                    format!("could not update policy: {e}"),
                    route,
                ),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        ("meta", &Method::GET) => {
            if let Some(r) = deny(&policy, policy::Action::Read, principal, route) {
                return r;
            }
            match state.exec.verb_info(route) {
                Some(info) => json_response(
                    StatusCode::OK,
                    serde_json::json!({ "route": info.route, "verb": verb_descriptor_json(state, &info) }),
                ),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        // Declared data properties (ADR-0020). GET returns the declarations; PUT
        // replaces them with a JSON array (or { "dataProperties": [...] }).
        ("props", &Method::GET) => {
            if let Some(r) = deny(&policy, policy::Action::Read, principal, route) {
                return r;
            }
            match state.exec.verb_props(route) {
                Some(props) => {
                    json_response(StatusCode::OK, serde_json::json!({ "dataProperties": props }))
                }
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        ("props", &Method::PUT) => {
            if let Some(r) = deny(&policy, policy::Action::Write, principal, route) {
                return r;
            }
            let props = match parse_props_body(&body) {
                Ok(p) => p,
                Err(m) => return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route),
            };
            match state.exec.set_properties(route, props) {
                Some(Ok(())) => empty_response(StatusCode::NO_CONTENT),
                Some(Err(DeployError::Conflict(m))) => {
                    problem(StatusCode::CONFLICT, "conflict", m, route)
                }
                Some(Err(e)) => problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store-error",
                    format!("could not update properties: {e}"),
                    route,
                ),
                None => problem(StatusCode::NOT_FOUND, "not-found", "verb not found".into(), route),
            }
        }
        ("code" | "policy" | "meta" | "props", _) => problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            format!("method not allowed on property '{prop}'"),
            &read_verb,
        ),
        _ => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no such verb property '{prop}' (try code, policy, meta, props)"),
            &read_verb,
        ),
    }
}

/// Policy gate: None to proceed, or a ready 401/403 response.
#[allow(clippy::result_large_err)]
fn deny(policy: &Policy, action: policy::Action, p: &Principal, route: &str) -> Option<Response> {
    if policy.allows(action, p) {
        return None;
    }
    Some(if p.is_anonymous() {
        problem(StatusCode::UNAUTHORIZED, "unauthorized", "authentication required".into(), route)
    } else {
        problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("'{}' may not access '{route}'", p.label()),
            route,
        )
    })
}

/// OPTIONS: report the methods supported at a verb or verb-property path.
pub(crate) fn options_for(state: &Arc<AppState>, route: &str, property: Option<&str>) -> Response {
    match property {
        Some("code") => options_response(&["GET", "PUT", "DELETE", "OPTIONS"]),
        Some("policy") => options_response(&["GET", "PUT", "OPTIONS"]),
        Some("meta") => options_response(&["GET", "OPTIONS"]),
        Some(_) => problem(StatusCode::NOT_FOUND, "not-found", "no such verb property".into(), route),
        None => match state.exec.resolve_kind(route) {
            Some(kind) => options_response(&[kind.method(), "OPTIONS"]),
            None => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no verb deployed at '{route}'"),
                route,
            ),
        },
    }
}

/// Render a policy as the MOO simple profile.
fn policy_json(p: &Policy) -> serde_json::Value {
    serde_json::json!({
        "owner": p.owner,
        "read": p.read.as_str(),
        "execute": p.execute.as_str(),
        "write": p.write.as_str(),
    })
}

/// Parse a MOO-profile policy body; missing fields keep the current values.
fn parse_policy_body(body: &[u8], current: &Policy) -> Result<Policy, String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid policy JSON: {e}"))?;
    // Fail CLOSED on the untrusted management path: an absent key keeps the
    // current value, but an unrecognized token (e.g. "Owner", "private") is a
    // 400 rather than silently coercing to Public (which would open the verb up).
    let vis = |key: &str, default: Visibility| -> Result<Visibility, String> {
        match v.get(key).and_then(|x| x.as_str()) {
            None => Ok(default),
            Some(s) => Visibility::try_parse(s).ok_or_else(|| {
                format!("invalid visibility '{s}' for '{key}' (expected \"public\" or \"owner\")")
            }),
        }
    };
    Ok(Policy {
        owner: v.get("owner").and_then(|x| x.as_str()).unwrap_or(&current.owner).to_string(),
        read: vis("read", current.read)?,
        execute: vis("execute", current.execute)?,
        write: vis("write", current.write)?,
    })
}

/// Parse the body of a `PUT …/props`: a JSON array of data-property
/// declarations, or an object `{ "dataProperties": [...] }`.
fn parse_props_body(body: &[u8]) -> Result<Vec<store::PropertyDefRecord>, String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let arr = match v.get("dataProperties") {
        Some(a) => a.clone(),
        None => v,
    };
    serde_json::from_value(arr).map_err(|e| format!("invalid data properties: {e}"))
}
