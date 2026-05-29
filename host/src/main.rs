//! REST/ACT reference host.
//!
//! Management plane:  `POST /v1/modules?verb=<id>&calls=<a,b>` — validate,
//! import-allow-list, content-address, persist, and register an uploaded
//! component (the durable store is selected by `RESTACT_DATA_DIR`; ADR-0016).
//! Invocation plane:  `GET /v1/<path>:<function>` or `POST /v1/<path>:<action>`
//! — resolve the verb up the path hierarchy (with `{id}` patterns), enforce the
//! function/action method taxonomy, and run it under its limits, including
//! composition (`compose.invoke`) with a shared budget.

mod auth;
mod executors;
mod policy;
mod quota;
mod registry;
mod store;
mod wasm_exec;

use std::collections::HashSet;
use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{header::CONTENT_TYPE, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
    routing::{get, post},
    Json,
};
use serde::Deserialize;

use auth::{AuthError, Principal};
use policy::{Policy, Visibility};
use registry::VerbInfo;
use store::{FsStore, MemStore, Store};
use wasm_exec::{DeployError, InvokeError, Limits, VerbKind, WasmtimeExecutor};

/// Version of the x-restact extension this host targets.
const EXT_VERSION: &str = "0.1.0";

const MAX_MODULE_BYTES: usize = 10 * 1024 * 1024;

struct AppState {
    exec: WasmtimeExecutor,
    /// HS256 secret for bearer-JWT validation; None → anonymous-only (ADR-0017).
    jwt_secret: Option<Vec<u8>>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Store backend: RESTACT_DATA_DIR set → durable filesystem store; else
    // in-memory (ephemeral). See ADR-0016.
    let store: Arc<dyn Store> = match std::env::var("RESTACT_DATA_DIR") {
        Ok(dir) if !dir.is_empty() => match FsStore::open(&dir) {
            Ok(s) => {
                println!("store: filesystem (durable) at {dir}");
                Arc::new(s)
            }
            Err(e) => {
                eprintln!("warning: cannot open RESTACT_DATA_DIR={dir}: {e}; using in-memory");
                Arc::new(MemStore::new())
            }
        },
        _ => {
            println!("store: in-memory (ephemeral); set RESTACT_DATA_DIR to persist");
            Arc::new(MemStore::new())
        }
    };
    let exec = WasmtimeExecutor::new(store)?;

    // Auth: a configured HS256 secret enables bearer-JWT validation; otherwise
    // the host is anonymous-only (open), preserving the spike's behavior.
    let jwt_secret = std::env::var("RESTACT_JWT_SECRET").ok().filter(|s| !s.is_empty()).map(String::into_bytes);
    println!(
        "auth: {}",
        if jwt_secret.is_some() { "HS256 bearer tokens" } else { "anonymous-only (set RESTACT_JWT_SECRET)" }
    );
    let state = Arc::new(AppState { exec, jwt_secret });

    // Bootstrap: deploy the demo component under two routes so composition has
    // a caller (`demo:run`, allowed to call `demo:other`) and a leaf
    // (`demo:other`).
    let demo_path = std::env::var("RESTACT_DEMO_WASM").unwrap_or_else(|_| {
        "examples/demo/target/wasm32-wasip1/release/demo.wasm".to_string()
    });
    if let Err(e) = bootstrap_demo(&state, &demo_path) {
        eprintln!("warning: could not bootstrap demo from {demo_path}: {e}");
    }

    let app = axum::Router::new()
        .route("/healthz", get(healthz))
        .route("/.well-known/restact", get(discovery))
        .route("/v1/modules", post(upload_module))
        // Catch-all invocation: the AIP-136 `:verb` suffix isn't a matchit
        // param, so we capture the whole path and split on the last ':'. GET
        // invokes functions, POST invokes actions (draft §HTTP Method Semantics).
        .route("/v1/{*path}", get(invoke_verb).post(invoke_verb).options(verb_options))
        .with_state(state);

    let addr = "127.0.0.1:8080";
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("REST/ACT host (spike) on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

fn bootstrap_demo(state: &AppState, path: &str) -> anyhow::Result<()> {
    let bytes = std::fs::read(path)?;
    // Deploy is idempotent (content-addressed + write-through), so re-running
    // bootstrap over a durable store just refreshes the same records. The demo
    // verbs are anonymous-owned with the default public-execute policy.
    state.exec.deploy(
        "demo:run",
        &bytes,
        VerbKind::Action,
        Limits::default(),
        HashSet::from(["demo:other".to_string()]),
        "application/wasm",
        Policy::default_for("anonymous"),
        true,
    )?;
    state.exec.deploy(
        "demo:other",
        &bytes,
        VerbKind::Action,
        Limits::default(),
        HashSet::new(),
        "application/wasm",
        Policy::default_for("anonymous"),
        true,
    )?;
    println!("bootstrapped verbs: demo:run -> {{demo:other}}, demo:other");
    Ok(())
}

/// Authenticate a request from its `Authorization: Bearer` header, returning the
/// caller principal or a 401 response.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn authenticate_request(state: &AppState, headers: &HeaderMap) -> Result<Principal, Response> {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")));
    match auth::authenticate(token, state.jwt_secret.as_deref(), store::now_unix()) {
        Ok(p) => Ok(p),
        Err(AuthError::InvalidToken(m)) => Err(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            format!("invalid bearer token: {m}"),
            "",
        )),
    }
}

async fn healthz() -> &'static str {
    "ok\n"
}

/// The discovery document (draft §Discovery), served at /.well-known/restact.
/// Shape: `{ service: <x-restact serviceConfig>, verbs: [<x-restact-verb>...] }`
/// — directly composing the two definitions in the companion OpenAPI extension.
async fn discovery(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let d = Limits::default();
    // Each entry pairs the verb's route (which identifies it across objects)
    // with its x-restact-verb descriptor.
    let verbs: Vec<serde_json::Value> = state
        .exec
        .descriptors()
        .iter()
        .map(|vi| serde_json::json!({ "route": vi.route, "verb": verb_descriptor_json(&state, vi) }))
        .collect();
    Json(serde_json::json!({
        "service": {
            "version": EXT_VERSION,
            // The in-memory store offers no concurrency guarantee yet;
            // `conditional` arrives with ETags (Milestone F).
            "consistency": "eventual",
            "features": ["composition"],
            "defaultCapabilities": capabilities_json("plugin", &["rest-act:plugin/host".to_string()], &d),
        },
        "verbs": verbs,
    }))
}

/// Render a verb's capability/resource envelope as an x-restact `capabilities`.
fn capabilities_json(world: &str, interfaces: &[String], limits: &Limits) -> serde_json::Value {
    serde_json::json!({
        "world": world,
        "interfaces": interfaces,
        "networkAccess": "none",
        "maxDurationSeconds": (limits.wall_clock_ms as f64) / 1000.0,
        "maxComputeUnits": limits.fuel,
        "maxMemoryBytes": limits.memory_bytes,
    })
}

/// Render a deployed verb as an x-restact-verb descriptor.
fn verb_descriptor_json(state: &AppState, vi: &VerbInfo) -> serde_json::Value {
    // Capability manifest from the component's own imports.
    let interfaces: Vec<String> = vi
        .imports
        .iter()
        .filter(|i| i.starts_with("rest-act:plugin/"))
        .map(|i| i.split('@').next().unwrap_or(i).to_string())
        .collect();
    let world = if interfaces.iter().any(|i| i == "rest-act:plugin/compose") {
        "plugin-compose"
    } else {
        "plugin"
    };
    // Declared call graph; resolve each callee's current kind (default action).
    let call_graph: Vec<serde_json::Value> = vi
        .allowed_calls
        .iter()
        .map(|c| {
            let kind = state.exec.resolve_kind(c).map(|k| k.as_str()).unwrap_or("action");
            serde_json::json!({ "verb": c, "kind": kind })
        })
        .collect();
    serde_json::json!({
        "name": vi.name,
        "kind": vi.kind.as_str(),
        "binding": vi.binding.as_str(),
        "capabilities": capabilities_json(world, &interfaces, &vi.limits),
        "callGraph": call_graph,
        "sourceMediaType": "application/wasm",
    })
}

#[derive(Deserialize)]
struct UploadParams {
    /// Route id to deploy under, e.g. `docs:summarize` or `docs/{id}:wordCount`.
    verb: String,
    /// Invocation taxonomy: `function` (GET) or `action` (POST, default).
    kind: Option<String>,
    /// Execute visibility: `public` (default) or `owner` (MOO subset; ADR-0017).
    exec: Option<String>,
    /// Capability grant: `deny` withholds the compose capability even if the
    /// component imports it (E-3 attenuation). Default: grant what's declared.
    compose: Option<String>,
    /// Comma-separated verb ids this module may call (declared call graph).
    calls: Option<String>,
    fuel: Option<u64>,
    mem_mb: Option<usize>,
    wall_ms: Option<u64>,
}

/// Parse the `kind` upload param; defaults to `action`.
fn parse_kind(s: Option<&str>) -> VerbKind {
    match s {
        Some("function") => VerbKind::Function,
        _ => VerbKind::Action,
    }
}

/// Management plane: upload + register a verb component.
async fn upload_module(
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

    // The executor runs the whole deploy pipeline: validate → import allow-list
    // → persist (content-addressed) → index.
    match state.exec.deploy(
        &p.verb,
        &bytes,
        kind,
        limits,
        allowed_calls,
        "application/wasm",
        policy,
        grant_compose,
    ) {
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
    }
}

/// Invocation plane. `path` is everything after `/v1/`, e.g. `docs/1:wordCount`.
/// GET invokes a function, POST invokes an action (draft §HTTP Method Semantics).
async fn invoke_verb(
    method: Method,
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (_resource, verb) = match path.rsplit_once(':') {
        Some((r, v)) => (r, v),
        None => {
            return problem(
                StatusCode::BAD_REQUEST,
                "missing-verb",
                format!("no ':verb' in path '/v1/{path}'"),
                &path,
            )
        }
    };
    // A `/<property>` tail after the verb (e.g. `:verb/code`) is verb-property
    // addressing — the code/policy/meta management plane (Milestone F).
    if verb.contains('/') {
        return problem(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported-feature",
            "verb-property addressing is not yet supported".into(),
            &path,
        );
    }
    let route = path.clone();
    let required = match method {
        Method::GET => VerbKind::Function,
        _ => VerbKind::Action, // route only binds GET + POST
    };

    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.clone();
    let result = tokio::task::spawn_blocking(move || {
        st.exec.invoke(&route2, Some(required), &principal, input)
    })
    .await;

    match result {
        Ok(Ok(bytes)) => octet_response(StatusCode::OK, bytes),
        Ok(Err(e)) => invoke_error_to_problem(&route, e),
        Err(join) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "host-error",
            format!("execution task failed: {join}"),
            &route,
        ),
    }
}

/// `OPTIONS` on a verb path reports the verb's method (draft §Discovery: a
/// server MUST support OPTIONS on object/verb/property paths). Other paths
/// report only OPTIONS, since the data plane and management plane are not yet
/// implemented.
async fn verb_options(State(state): State<Arc<AppState>>, Path(path): Path<String>) -> Response {
    if let Some((_resource, verb)) = path.rsplit_once(':') {
        if !verb.contains('/') {
            return match state.exec.resolve_kind(&path) {
                Some(kind) => options_response(&[kind.method(), "OPTIONS"]),
                None => problem(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    format!("no verb deployed at '{path}'"),
                    &path,
                ),
            };
        }
    }
    options_response(&["OPTIONS"])
}

fn options_response(methods: &[&str]) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    resp.headers_mut().insert(
        axum::http::header::ALLOW,
        HeaderValue::from_str(&methods.join(", ")).unwrap_or(HeaderValue::from_static("OPTIONS")),
    );
    resp
}

fn invoke_error_to_problem(verb: &str, e: InvokeError) -> Response {
    use InvokeError::*;
    let (status, code, detail): (StatusCode, &str, String) = match e {
        Timeout => (StatusCode::REQUEST_TIMEOUT, "timeout", "wall-clock deadline exceeded".into()),
        OutOfMemory => (StatusCode::INSUFFICIENT_STORAGE, "memory-limit", "memory limit exceeded".into()),
        OutOfFuel => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget", "CPU budget exhausted".into()),
        // Shared-pool exhaustion is a compute-budget condition; it shares the
        // `cpu-budget` (429) code rather than a separate token (frozen §Errors).
        BudgetExhausted => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget", "shared request compute budget exhausted".into()),
        // Cycle, depth, and fan-out are all composition-bound violations → 508.
        Composition(m) => (StatusCode::LOOP_DETECTED, "composition-cycle", m),
        NotFound => (StatusCode::NOT_FOUND, "not-found", format!("no verb deployed at '{verb}'")),
        // A guest-returned error. When the guest faithfully propagates a
        // sub-invocation's host failure, its code is a reserved one — honor the
        // matching status (e.g. not-declared→403, cpu-budget→429, cycle→508)
        // instead of collapsing everything to 422. Application codes fall back
        // to 422 (invalid-input).
        Guest { code, message } => return problem(restact_status(&code), &code, message, verb),
        MethodMismatch(k) => (
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            format!("verb is a {k:?}; invoke it with {}", k.method()),
        ),
        Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized", "authentication required".into()),
        Forbidden(m) => (StatusCode::FORBIDDEN, "forbidden", m),
        Quota => (StatusCode::TOO_MANY_REQUESTS, "quota", "per-tenant quota exhausted".into()),
        Trap(m) => (StatusCode::INTERNAL_SERVER_ERROR, "trap", format!("guest trapped: {m}")),
    };
    problem(status, code, detail, verb)
}

/// HTTP status for a reserved `restact_code` (frozen draft §Errors). Unknown
/// codes (guest application errors) fall back to 422 (invalid-input).
fn restact_status(code: &str) -> StatusCode {
    match code {
        "timeout" => StatusCode::REQUEST_TIMEOUT,                       // 408
        "cpu-budget" | "quota" => StatusCode::TOO_MANY_REQUESTS,        // 429
        "memory-limit" => StatusCode::INSUFFICIENT_STORAGE,            // 507
        "composition-cycle" => StatusCode::LOOP_DETECTED,              // 508
        "disallowed-import" | "not-declared" | "forbidden" => StatusCode::FORBIDDEN, // 403
        "unauthorized" => StatusCode::UNAUTHORIZED,                   // 401
        "unsupported-feature" => StatusCode::NOT_IMPLEMENTED,         // 501
        "conflict" => StatusCode::CONFLICT,                            // 409
        "not-found" => StatusCode::NOT_FOUND,                          // 404
        _ => StatusCode::UNPROCESSABLE_ENTITY,                         // 400/422 invalid-input
    }
}

/// The `restact_verb` field is "the path from the colon onward" (draft §Errors),
/// e.g. the route `docs/1:summarize` reports `:summarize`.
fn colon_verb(route: &str) -> String {
    match route.rsplit_once(':') {
        Some((_, v)) => format!(":{v}"),
        None => route.to_string(),
    }
}

/// RFC 9457 Problem Details response with a `restact_code`.
fn problem(status: StatusCode, code: &str, detail: String, verb: &str) -> Response {
    let body = serde_json::json!({
        "type": "about:blank",
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "detail": detail,
        "restact_code": code,
        "restact_verb": colon_verb(verb),
    });
    let mut resp = Response::new(Body::from(serde_json::to_vec(&body).unwrap_or_default()));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/problem+json"));
    resp
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut resp = Response::new(Body::from(serde_json::to_vec(&value).unwrap_or_default()));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

fn octet_response(status: StatusCode, bytes: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    resp
}
