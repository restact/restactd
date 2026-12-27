//! The HTTP edge of `/secrets` (ADR-0087), mounted only where the server has its own secrets backend.
//!
//! What the request alone decides is refused here, before anything stored is read, so it is the same for every name;
//! the rest is the engine's (`wasm_exec/data/secret_records.rs`). No answer, log line or panic message here quotes a
//! request body: it may hold a value.

use axum::extract::{FromRequest, Path, Request};
use axum::http::header::CACHE_CONTROL;
use serde_json::{json, Value};

use crate::http_util::{etag_response, problem_naming, query_param_problem, RequestBody};
use crate::object_list::{page_token_problem, prefix_refusal, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
use crate::preconditions::ReadPrecondition;
use crate::query_params::{builtin_refusal, ParsedQuery, QueryRefusal};
use crate::wasm_exec::secret_records::{valid_name, SecretWrite, SecretWritten};
use crate::wasm_exec::{is_addressable_object_path, strip_leading_slash, without_leading_slash};
use crate::*;

const ITEM_METHODS: &[&str] = &["GET", "HEAD", "PUT", "DELETE", "OPTIONS"];
const NAME_DETAIL: &str = "a secret's name must be printable ASCII with no space or any of ':?#%\\{}', and no segment \
                           that is empty, '.' or '..' or starts with '@'";

type PathParams = Result<Path<HashMap<String, String>>, axum::extract::rejection::PathRejection>;

pub(crate) fn mount(router: axum::Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    use axum::routing::any;
    router.route("/secrets", any(collection)).route("/secrets/", any(item)).route("/secrets/{*name}", any(item))
}

/// What the audit line of a request says, filled in as the request is understood. Dropped unwritten, it writes itself:
/// a client that goes away and the request timeout both drop the handler, and no request ends without its line.
struct Audited {
    op: &'static str,
    /// Empty until the name is known to be one: what a caller sent in place of a name is not logged.
    name: String,
    caller: Option<String>,
    /// The outcome of a line that no answer reached.
    unanswered: &'static str,
    written: bool,
}

impl Audited {
    fn new(op: &'static str) -> Self {
        Self { op, name: String::new(), caller: None, unanswered: "cancelled", written: false }
    }

    /// The line itself, for work that goes on when the handler is dropped. This half no longer writes one.
    fn hand_over(&mut self) -> Self {
        self.written = true;
        Self { name: self.name.clone(), caller: self.caller.clone(), written: false, ..*self }
    }

    /// One line for each request, a refused one included. It never holds a value or a value's length.
    fn write(&mut self, status: StatusCode) {
        let outcome = match status.as_u16() {
            200..=399 => "ok",
            401 | 403 => "denied",
            404 => "not-found",
            400..=499 => "refused",
            503 => "unavailable",
            _ => "error",
        };
        self.write_outcome(outcome);
    }

    fn write_outcome(&mut self, outcome: &str) {
        if std::mem::replace(&mut self.written, true) {
            return;
        }
        let name = if self.name.is_empty() { "-" } else { &self.name };
        crate::secrets::audit(self.op, name, self.caller.as_deref().unwrap_or("-"), outcome);
    }
}

impl Drop for Audited {
    fn drop(&mut self) {
        self.write_outcome(self.unanswered);
    }
}

async fn item(State(state): State<Arc<AppState>>, params: PathParams, request: Request) -> Response {
    let method = request.method().clone();
    // First, so that a preflight succeeds whatever the name.
    if method == Method::OPTIONS {
        return options_response(ITEM_METHODS);
    }
    let mut audited = Audited::new(match method {
        Method::PUT => "put",
        Method::DELETE => "delete",
        Method::GET | Method::HEAD => "get",
        _ => "other",
    });
    let name = params.map(|Path(mut found)| found.remove("name").unwrap_or_default());
    let answer = item_answer(&state, name, request, &mut audited);
    let answer = tracing::Instrument::instrument(answer, telemetry::facade::auth_span()).await;
    let path = format!("/secrets/{}", audited.name);
    finish(answer, &method, &mut audited, &path)
}

async fn collection(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let method = request.method().clone();
    if method == Method::OPTIONS {
        return options_response(COLLECTION_METHODS);
    }
    let mut audited = Audited::new("list");
    let answer = collection_answer(&state, request, &mut audited);
    let answer = tracing::Instrument::instrument(answer, telemetry::facade::auth_span()).await;
    finish(answer, &method, &mut audited, "/secrets")
}

fn finish(mut answer: Response, method: &Method, audited: &mut Audited, path: &str) -> Response {
    audited.write(answer.status());
    access_log(method.as_str(), path, audited.caller.as_deref().unwrap_or("-"), answer.status());
    answer.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if *method == Method::HEAD {
        crate::server::dispatch::without_body(answer)
    } else {
        answer
    }
}

fn invalid(detail: &str) -> Response {
    problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), "")
}

/// Who asks, and whether their credential reaches `/secrets` with this method at all: decided before the name's record is
/// read, so alike for every name.
async fn admitted(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    audited: &mut Audited,
) -> Result<(Principal, Option<delegation::Delegation>), Response> {
    let (principal, delegation) = authenticate_request(state, headers).await?;
    audited.caller = Some(principal.label().to_string());
    telemetry::decide_graft(headers.get("traceparent").and_then(|v| v.to_str().ok()), !principal.is_anonymous());
    let refusal = sub_tokens::deny_unscoped(&principal, "")
        .or_else(|| deny_anonymous_mutation(state, &principal, method))
        .or_else(|| delegation::deny_change(&delegation, method, ""));
    match refusal {
        Some(refusal) => Err(refusal),
        None => Ok((principal, delegation)),
    }
}

fn query_params(request: &Request) -> HashMap<String, String> {
    Query::try_from_uri(request.uri()).map(|Query(params)| params).unwrap_or_default()
}

fn request_deadline(request: &Request) -> Option<std::time::Instant> {
    request.extensions().get::<crate::compile_cache::sched::RequestDeadline>().map(|d| d.0)
}

async fn item_answer(
    state: &Arc<AppState>,
    name: Result<String, axum::extract::rejection::PathRejection>,
    request: Request,
    audited: &mut Audited,
) -> Response {
    let name = match name {
        Ok(name) if valid_name(&name) => name,
        Ok(_) => return invalid(NAME_DETAIL),
        Err(rejection) => return http_util::unreadable_path_problem("the secret's name", &rejection),
    };
    audited.name = name.clone();
    let method = request.method().clone();
    let reads = matches!(method, Method::GET | Method::HEAD);
    if !reads && !matches!(method, Method::PUT | Method::DELETE) {
        return http_util::not_allowed(ITEM_METHODS);
    }
    let headers = request.headers().clone();
    let (principal, delegation) = match admitted(state, &method, &headers, audited).await {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    let params = query_params(&request);
    let facet = params.get("meta").filter(|_| reads).map(String::as_str);
    match facet {
        Some("policy") => audited.op = "policy",
        Some("access") => audited.op = "access",
        _ => {}
    }
    let query = ParsedQuery::parse(request.uri().query().unwrap_or(""));
    if let Some(refusal) = item_query_refusal(reads, facet, &query) {
        return query_param_problem("", &refusal);
    }
    let pre = Preconditions::from_headers_deferred(&headers);
    if reads {
        let raw = params.get("raw").is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
        let read = match facet {
            Some("policy") => ItemRead::Policy { raw },
            Some(_) => ItemRead::Access {
                may_change: crate::server::dispatch::access_bound_admits_change(
                    state,
                    &principal,
                    &delegation,
                    None,
                    &name,
                ),
            },
            None => ItemRead::Secret,
        };
        return read_item(state, name, principal, read, pre).await;
    }
    let deadline = request_deadline(&request);
    let origin = crate::ancestry_guard::operator_origin(state, &headers, &principal, delegation.is_some());
    let write = if method == Method::PUT {
        let content_types = headers.get_all(CONTENT_TYPE).iter().count();
        let body = match RequestBody::from_request(request, state).await {
            Ok(RequestBody(body)) => body,
            Err(refusal) => return refusal,
        };
        let json = header_str(&headers, CONTENT_TYPE).is_some_and(http_util::is_json_media_type);
        if content_types > 1 || (!json && !(body.is_empty() && content_types == 0)) {
            let detail = "a secret is written as one JSON object, with one Content-Type: application/json";
            return problem(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid-input", detail.into(), "");
        }
        match parse(&body) {
            Ok(write) if write.value.as_ref().is_some_and(|value| value.len() > crate::secrets::MAX_VALUE_BYTES) => {
                let detail = format!("'value' is longer than {} bytes", crate::secrets::MAX_VALUE_BYTES);
                return problem(StatusCode::PAYLOAD_TOO_LARGE, "payload-too-large", detail, "");
            }
            // A secret's value stays the user's to give (ADR-0109 D13).
            Ok(write) if write.value.is_some() && delegation.is_some() => {
                return delegation::bound("", "a delegated token may not write a secret value")
            }
            Ok(write) => Some(write),
            Err(detail) => return invalid(detail),
        }
    } else {
        None
    };

    let slot = match state.principal_inflight.try_acquire(state, &principal, "") {
        Ok(slot) => slot,
        Err(refusal) => return refusal,
    };
    let actor = delegation.as_ref().map(|d| d.actor.clone());
    let exec = state.exec.clone();
    // The work goes on when this handler is dropped, so the line goes with it.
    let mut line = audited.hand_over();
    let changed = run_wasm_blocking(&state.wasm_limiter, move || {
        line.unanswered = "error";
        let _slot = slot;
        let tenant = principal.label();
        if let Some(hit) = exec.quota_exceeded(tenant) {
            let answer = refused(&name, InvokeError::Quota(hit));
            line.write(answer.status());
            return answer;
        }
        let outcome = crate::wasm_exec::with_request_deadline(deadline, || {
            delegation::with_request_actor(actor, || match &write {
                Some(write) => exec.secrets().secret_put(&name, &principal, write, &pre, origin).map(|done| {
                    line.op = match (done.created, &done.version) {
                        (true, _) => "create",
                        (false, Some(_)) => "rotate",
                        (false, None) => "update",
                    };
                    written(done)
                }),
                None => exec
                    .secrets()
                    .secret_delete(&name, &principal, &pre)
                    .map(|()| empty_response(StatusCode::NO_CONTENT)),
            })
        });
        let answer = match outcome {
            Ok(done) => {
                exec.quota_debit(tenant, 0);
                done
            }
            Err(e) => refused(&name, e),
        };
        line.write(answer.status());
        answer
    })
    .await;
    // The join error carries a panic message, which could quote the request, so it is not read.
    changed.unwrap_or_else(|_| task_failed())
}

fn task_failed() -> Response {
    problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be completed".into(), "")
}

fn item_query_refusal(reads: bool, facet: Option<&str>, query: &ParsedQuery) -> Option<QueryRefusal> {
    match (reads, facet) {
        (false, _) => builtin_refusal(&[], "a PUT or DELETE of a secret takes no query parameters", query),
        (true, None) => builtin_refusal(&[], "a read of a secret takes only meta", query),
        (true, Some("policy")) => builtin_refusal(&["meta", "raw"], "?meta=policy takes only meta and raw", query),
        (true, Some("access")) => builtin_refusal(&["meta"], "?meta=access takes only meta", query),
        (true, Some(_)) => Some(QueryRefusal {
            parameter: "meta".into(),
            detail: "query parameter 'meta' of a secret takes 'policy' or 'access'".into(),
        }),
    }
}

enum ItemRead {
    Secret,
    Policy {
        raw: bool,
    },
    /// `may_change`: whether the credential's own bounds leave room for a write.
    Access {
        may_change: bool,
    },
}

/// One answer for an absent secret and one the caller may not read.
fn absent(name: &str) -> Response {
    problem(StatusCode::NOT_FOUND, "not-found", format!("no secret at /secrets/{name}"), "")
}

fn refused(name: &str, e: InvokeError) -> Response {
    match e {
        InvokeError::Refused { code, detail } if code == crate::wasm_exec::MALFORMED_PRECONDITION => invalid(&detail),
        InvokeError::NotFound => absent(name),
        e => invoke_error_to_problem("", e),
    }
}

async fn read_item(
    state: &Arc<AppState>,
    name: String,
    principal: Principal,
    read: ItemRead,
    pre: Preconditions,
) -> Response {
    // What an anonymous caller owns is nobody's, so its policy is not shown where somebody could sign in.
    if matches!(read, ItemRead::Policy { .. }) && state.is_anonymous_under_auth(&principal) {
        return absent(&name);
    }
    let permit = match state.acquire_read(&principal, "").await {
        Ok(permit) => permit,
        Err(refusal) => return refusal,
    };
    let exec = state.exec.clone();
    invoke::run_blocking_read(permit, move || {
        let secrets = exec.secrets();
        let answer = match read {
            ItemRead::Secret => secrets.secret_get(&name, &principal).map(|found| {
                let view = found?;
                Some(match pre.evaluate_read(Some(&view.etag)) {
                    Ok(()) => shown(StatusCode::OK, &view),
                    Err(ReadPrecondition::NotModified) => {
                        let mut answer = empty_response(StatusCode::NOT_MODIFIED);
                        if let Ok(tag) = HeaderValue::from_str(&view.etag) {
                            answer.headers_mut().insert(axum::http::header::ETAG, tag);
                        }
                        answer
                    }
                    Err(ReadPrecondition::Invalid(detail)) => invalid(&detail),
                    Err(ReadPrecondition::Failed) => unmatched(&name, ""),
                })
            }),
            ItemRead::Policy { raw } => secrets.secret_policy(&name, &principal, raw).map(|found| {
                let answer = policy_shown(found?, raw);
                Some(match pre.evaluate_read(None) {
                    Ok(()) => answer,
                    Err(ReadPrecondition::NotModified) => empty_response(StatusCode::NOT_MODIFIED),
                    Err(ReadPrecondition::Invalid(detail)) => invalid(&detail),
                    Err(ReadPrecondition::Failed) => unmatched(&name, "?meta=policy of "),
                })
            }),
            ItemRead::Access { may_change } => secrets.secret_access(&name, &principal).map(|found| {
                let access = found?;
                Some(json_response(
                    StatusCode::OK,
                    json!({
                        "read": access.read,
                        "write": access.write && may_change,
                        "delete": access.delete && may_change,
                        "manage": access.manage && may_change,
                    }),
                ))
            }),
        };
        match answer {
            Ok(Some(answer)) => answer,
            Ok(None) => absent(&name),
            Err(e) => refused(&name, e),
        }
    })
    .await
    .unwrap_or_else(|_| task_failed())
}

fn unmatched(name: &str, of: &str) -> Response {
    let detail = format!("If-Match did not match the current state of {of}/secrets/{name}");
    problem(StatusCode::PRECONDITION_FAILED, "precondition-failed", detail, "")
}

fn shown(status: StatusCode, view: &crate::wasm_exec::secret_records::SecretView) -> Response {
    let body = serde_json::to_vec(&view.members).unwrap_or_default();
    etag_response(status, &view.etag, "application/json", body)
}

fn written(done: SecretWritten) -> Response {
    let status = if done.created { StatusCode::CREATED } else { StatusCode::OK };
    match (done.view, done.version) {
        (Some(view), _) => shown(status, &view),
        (None, Some(version)) => json_response(status, json!({ "version": version })),
        (None, None) => json_response(status, json!({})),
    }
}

fn policy_shown(found: crate::executors::PolicyReadback, raw: bool) -> Response {
    let crate::executors::PolicyReadback { owner, record, source, .. } = found;
    let body = if raw {
        json!(record)
    } else {
        let mut body = json!({ "owner": owner, "read": record.read, "write": record.write, "delete": record.delete });
        if let Some(source) = source {
            body["source"] = source.into();
        }
        body
    };
    json_response(StatusCode::OK, body)
}

async fn collection_answer(state: &Arc<AppState>, request: Request, audited: &mut Audited) -> Response {
    let method = request.method().clone();
    if !matches!(method, Method::GET | Method::HEAD) {
        return http_util::not_allowed(COLLECTION_METHODS);
    }
    let (principal, _) = match admitted(state, &method, request.headers(), audited).await {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    let query = ParsedQuery::parse(request.uri().query().unwrap_or(""));
    let takes = "the listing of secrets takes prefix, pageSize and pageToken";
    if let Some(refusal) = builtin_refusal(&["prefix", "pageSize", "pageToken"], takes, &query) {
        return query_param_problem("", &refusal);
    }
    let params = query_params(&request);
    let bad = |parameter: &str, detail: &str| {
        problem_naming(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), "", Some(parameter))
    };
    let limit = match params.get("pageSize").map(|size| page_size(size)) {
        None => DEFAULT_PAGE_SIZE,
        Some(Some(limit)) => limit,
        Some(None) => return bad("pageSize", "pageSize must be a positive decimal integer"),
    };
    let prefix = without_leading_slash(params.get("prefix").map_or("", String::as_str)).to_string();
    if let Some(why) = prefix_refusal(&prefix) {
        return bad("prefix", why);
    }
    let token = params.get("pageToken").filter(|token| !token.is_empty()).cloned();
    let deadline = request_deadline(&request);
    let permit = match state.acquire_read(&principal, "").await {
        Ok(permit) => permit,
        Err(refusal) => return refusal,
    };
    let exec = state.exec.clone();
    invoke::run_blocking_read(permit, move || {
        match exec.secrets().secret_page(&prefix, limit, token.as_deref(), &principal, deadline) {
            Ok((secrets, next)) => {
                let secrets: Vec<Value> = secrets
                    .into_iter()
                    .map(|(name, mut members)| {
                        members.insert("name".into(), name.into());
                        json!(members)
                    })
                    .collect();
                let mut body = json!({ "secrets": secrets });
                if let Some(next) = next {
                    body["nextPageToken"] = next.into();
                }
                json_response(StatusCode::OK, body)
            }
            Err(e) => page_token_problem(e),
        }
    })
    .await
    .unwrap_or_else(|_| task_failed())
}

/// A positive decimal integer, capped at the largest page.
fn page_size(text: &str) -> Option<usize> {
    let digits = text.trim_start_matches('0');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(digits.parse().unwrap_or(MAX_PAGE_SIZE).min(MAX_PAGE_SIZE))
}

/// The members of a `PUT`. A refusal has a fixed text: the parser's own message can quote the body.
fn parse(body: &[u8]) -> Result<SecretWrite, &'static str> {
    // U+0000 is admitted in the value alone, which the backend keeps byte for byte.
    let Ok(parsed) = crate::strict_json::from_slice_allow_nul(body) else {
        return Err("the body is not one JSON value with no member name repeated");
    };
    let Value::Object(members) = parsed else {
        return Err("the body must be a JSON object");
    };
    let mut write = SecretWrite::default();
    for (name, member) in members {
        match name.as_str() {
            "value" => {
                let Value::String(value) = member else { return Err("'value' must be a string") };
                write.value = Some(zeroize::Zeroizing::new(value.into_bytes()));
            }
            "connectors" => write.connectors = Some(connectors(member)?),
            "verifiers" => write.verifiers = Some(verifiers(member)?),
            "$policy" => write.policy = Some(crate::write_rules::secret_policy(&member)?),
            "$owner" => {
                let owner = member.as_str().map(str::trim).filter(|o| !o.is_empty() && !o.contains('\0'));
                write.owner = Some(owner.ok_or("'$owner' must be a non-empty subject string")?.to_string());
            }
            "version" => return Err("'version' is set by the server and cannot be written"),
            _ => return Err("a secret takes only 'value', 'connectors', 'verifiers', '$policy' and '$owner'"),
        }
    }
    Ok(write)
}

fn connectors(member: Value) -> Result<Value, &'static str> {
    const DETAIL: &str = "'connectors' must be an array of strings, each the object path of a connector";
    let Value::Array(entries) = member else { return Err(DETAIL) };
    let paths = entries.into_iter().map(|entry| match entry {
        Value::String(path) => {
            let path = strip_leading_slash(path);
            // A ':' would name a verb.
            (is_addressable_object_path(&path) && !path.contains(':')).then_some(Value::from(path)).ok_or(DETAIL)
        }
        _ => Err(DETAIL),
    });
    paths.collect()
}

fn verifiers(member: Value) -> Result<Value, &'static str> {
    const DETAIL: &str = "'verifiers' must be an array of objects, each with the strings 'route' and 'owner' alone";
    let Value::Array(entries) = member else { return Err(DETAIL) };
    let pairs = entries.into_iter().map(|entry| {
        let Value::Object(mut pair) = entry else { return Err(DETAIL) };
        let mut text = |name: &str| match pair.remove(name) {
            Some(Value::String(text)) if !text.contains('\0') => Ok(text),
            _ => Err(DETAIL),
        };
        let (route, owner) = (strip_leading_slash(text("route")?), text("owner")?);
        if !pair.is_empty() {
            return Err(DETAIL);
        }
        Ok(json!({ "route": route, "owner": owner }))
    });
    pairs.collect()
}
