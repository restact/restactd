//! REST/ACT reference host.
//!
//! Management plane:  `POST /v1/modules?verb=<id>&calls=<a,b>` — validate,
//! import-allow-list, content-address, persist, and register an uploaded
//! component (the durable store is selected by `RESTACT_DATA_DIR`; ADR-0016).
//! Invocation plane:  `GET /v1/<path>:<function>` or `POST /v1/<path>:<action>`
//! — resolve the verb up the path hierarchy (with `{id}` patterns), enforce the
//! function/action method taxonomy, and run it under its limits, including
//! composition (`compose.invoke`) with a shared budget.
//!
//! This file is the binary entry + server wiring: `main`/`run_worker`, the
//! `build_router` route table, and the `handle_v1` dispatcher. The HTTP handlers
//! it dispatches to live in per-concern sibling modules — [`discovery`],
//! [`management`] (upload + verb-property CRUD), [`invoke`] (invocation + async
//! operations), and [`data_plane`] (the bare-object noun) — over the shared
//! [`app_state::AppState`]. The execution backend is behind the [`executors`]
//! `Executor` seam ([`wasm_exec`] is the in-process implementation).

mod app_state;
mod auth;
mod bootstrap;
mod data_plane;
mod discovery;
mod events;
mod executors;
mod http_util;
mod invoke;
mod management;
mod object_list;
mod policy;
mod process_exec;
mod quota;
mod registry;
mod site;
mod store;
mod sync;
mod wasm_exec;

#[cfg(test)]
mod http_tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{
        header::{ACCEPT, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, LOCATION},
        HeaderMap, HeaderValue, Method, StatusCode,
    },
    response::Response,
    routing::{get, post},
    Json,
};
use serde::Deserialize;

use auth::{AuthError, Principal};
use executors::Executor;
use policy::{Policy, Visibility};
use registry::VerbInfo;
use store::{FsStore, MemStore, Store};
use sync::LockExt;
use wasm_exec::{
    is_addressable_object_path, DeployError, DeployOptions, InvokeError, Limits, VerbKind,
    WasmtimeExecutor,
};

use bootstrap::{
    bootstrap_demo, bootstrap_docs, bootstrap_js_examples, bootstrap_js_runner,
    bootstrap_py_examples, bootstrap_py_runner,
};
use http_util::{
    empty_response, etag_response, invoke_error_parts, invoke_error_to_problem, json_response,
    octet_response, options_response, problem, problem_value,
};
use site::{healthz, repo_doc, site_asset, use_case_page};

// The HTTP handlers now live in the per-concern modules below; `build_router`
// and the `handle_v1` dispatcher reference them by name.
use app_state::{AppState, BoundedMap, MAX_IDEMPOTENCY_ENTRIES, MAX_OPERATIONS};
use data_plane::{data_plane_op, options_data_plane};
use object_list::list_objects_op;
use discovery::discovery;
use invoke::{cancel_operation, get_operation, invoke_action, invoke_op, start_async};
use management::{options_for, property_op, upload_module};

// Re-exported at the crate root so the in-crate HTTP tests reach them as
// `crate::…`, and so these test-/module-only items don't read as unused imports
// in a non-test build.
pub(crate) use app_state::Operation;
#[cfg(test)]
pub(crate) use invoke::operation_json;
#[cfg(test)]
pub(crate) use management::parse_kind;

/// Version of the x-restact extension this host targets.
const EXT_VERSION: &str = "0.1.0";

const MAX_MODULE_BYTES: usize = 10 * 1024 * 1024;

/// Representative fuel cost debited to a tenant per accepted source deploy, so the
/// validation-parse work on the upload path is metered (security-F1). Matches the
/// compile-only validation budget; the actual parse is bounded well under it.
const SOURCE_DEPLOY_FUEL: u64 = 50_000_000;


#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Worker mode (ADR-0019): a `RESTACT_WORKER` child runs a single invocation
    // in isolation and exits, writing only its response to stdout.
    if std::env::var("RESTACT_WORKER").is_ok() {
        return run_worker();
    }

    let data_dir = std::env::var("RESTACT_DATA_DIR").ok().filter(|s| !s.is_empty());
    // Store backend: a data dir → durable filesystem store; else in-memory
    // (ephemeral). See ADR-0016.
    let store: Arc<dyn Store> = match &data_dir {
        Some(dir) => match FsStore::open(dir) {
            Ok(s) => {
                println!("store: filesystem (durable) at {dir}");
                Arc::new(s)
            }
            Err(e) => {
                eprintln!("warning: cannot open RESTACT_DATA_DIR={dir}: {e}; using in-memory");
                Arc::new(MemStore::new())
            }
        },
        None => {
            println!("store: in-memory (ephemeral); set RESTACT_DATA_DIR to persist");
            Arc::new(MemStore::new())
        }
    };
    let wexec = WasmtimeExecutor::new(store)?;
    // The event bus (ADR-0030) is owned by the executor; grab a handle before
    // `wexec` is moved into the `Executor` arc so the SSE endpoint can tail the
    // same bus the in-process verbs publish to (and the host auto-publishes to).
    let event_bus = wexec.event_bus();

    // Isolation backend (ADR-0019): RESTACT_ISOLATION=process runs each
    // invocation in a worker subprocess (needs a durable data dir).
    let isolate = std::env::var("RESTACT_ISOLATION").map(|v| v == "process").unwrap_or(false);
    let exec: Arc<dyn Executor> = match (isolate, &data_dir) {
        (true, Some(dir)) => {
            println!("isolation: per-request worker process (ADR-0019)");
            Arc::new(process_exec::ProcessExecutor::new(wexec, dir.clone())?)
        }
        (true, None) => {
            eprintln!("warning: RESTACT_ISOLATION=process needs RESTACT_DATA_DIR; using in-process");
            Arc::new(wexec)
        }
        _ => Arc::new(wexec),
    };

    // Auth: a configured HS256 secret enables bearer-JWT validation; otherwise
    // the host is anonymous-only (open), preserving the spike's behavior.
    let jwt_secret = std::env::var("RESTACT_JWT_SECRET").ok().filter(|s| !s.is_empty()).map(String::into_bytes);
    println!(
        "auth: {}",
        if jwt_secret.is_some() { "HS256 bearer tokens" } else { "anonymous-only (set RESTACT_JWT_SECRET)" }
    );
    // Trusted forwarded identity (ADR-0026, Phase 1): a perimeter proxy that has
    // already authenticated the user forwards the identity in a header, consulted
    // ahead of the bearer path. Off unless the subject header name is set; the
    // value is trusted at face value (no signature), so only safe when restact is
    // exclusively reachable through that proxy.
    let trusted_headers = auth::TrustedHeaders {
        subject_header: env_opt("RESTACT_TRUSTED_IDENTITY_HEADER"),
        roles_header: env_opt("RESTACT_TRUSTED_ROLES_HEADER"),
        scopes_header: env_opt("RESTACT_TRUSTED_SCOPES_HEADER"),
    };
    if let Some(h) = &trusted_headers.subject_header {
        println!(
            "auth: trusted identity header '{h}' enabled (Phase 1, no signature — \
             only safe behind a trusted proxy that sets/strips it)"
        );
    }
    let state = Arc::new(AppState {
        exec,
        jwt_secret,
        trusted_headers,
        idempotency: Mutex::new(BoundedMap::new(MAX_IDEMPOTENCY_ENTRIES)),
        operations: Mutex::new(BoundedMap::new(MAX_OPERATIONS)),
        op_counter: AtomicU64::new(0),
        event_bus,
    });

    // Bootstrap: deploy the demo component under two routes so composition has
    // a caller (`demo:run`, allowed to call `demo:other`) and a leaf
    // (`demo:other`).
    let demo_path = std::env::var("RESTACT_DEMO_WASM").unwrap_or_else(|_| {
        "examples/demo/target/wasm32-wasip1/release/demo.wasm".to_string()
    });
    if let Err(e) = bootstrap_demo(&state, &demo_path) {
        eprintln!("warning: could not bootstrap demo from {demo_path}: {e}");
    }
    // Register the embedded-QuickJS JavaScript runtime (ADR-0024), if built, and
    // pre-deploy the JS example verbs (the same sources the playground offers).
    let js_runner = std::env::var("RESTACT_JS_RUNNER_WASM").unwrap_or_else(|_| {
        "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm".to_string()
    });
    bootstrap_js_runner(&state, &js_runner);
    let site_examples =
        format!("{}/examples", std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".into()));
    bootstrap_js_examples(&state, &site_examples);

    // Register the embedded-monty Python runtime (ADR-0025), if built, and
    // pre-deploy the Python example verbs (the same sources the playground offers).
    let py_runner = std::env::var("RESTACT_PY_RUNNER_WASM").unwrap_or_else(|_| {
        "examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm".to_string()
    });
    bootstrap_py_runner(&state, &py_runner);
    bootstrap_py_examples(&state, &site_examples);

    // Dogfood the object-data capability: render the project's own docs through
    // a sandboxed verb (ADR-0023). Skipped if the renderer isn't built.
    let docs_dir = std::env::var("RESTACT_DOCS_DIR").unwrap_or_else(|_| "docs".to_string());
    let render_wasm = std::env::var("RESTACT_RENDER_WASM").unwrap_or_else(|_| {
        "examples/render-html/target/wasm32-wasip1/release/render_html.wasm".to_string()
    });
    let pdf_wasm = std::env::var("RESTACT_RENDER_PDF_WASM").unwrap_or_else(|_| {
        "examples/render-pdf/target/wasm32-wasip1/release/render_pdf.wasm".to_string()
    });
    bootstrap_docs(&state, &docs_dir, &render_wasm, &pdf_wasm);

    let app = build_router(state);

    // Outer hardening layers (env-tunable; 0 disables). The concurrency cap is
    // applied OUTERMOST so excess requests queue before any work; the timeout
    // bounds total client-visible request time (the in-process backend otherwise
    // relies solely on the per-verb epoch deadline). BP-M1.
    let request_timeout_ms = env_u64("RESTACT_REQUEST_TIMEOUT_MS", 60_000);
    let max_inflight = env_u64("RESTACT_MAX_INFLIGHT", 256) as usize;
    let app = if request_timeout_ms > 0 {
        // A custom timeout instead of tower_http's blanket one, so a long-lived SSE
        // stream (Accept: text/event-stream, ADR-0030) is EXEMPT from the deadline
        // — otherwise the outer timeout would cut it every RESTACT_REQUEST_TIMEOUT_MS
        // (a browser EventSource reconnects, but it churns). Everything else is
        // bounded exactly as before (408 on elapse).
        let dur = std::time::Duration::from_millis(request_timeout_ms);
        app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| async move {
                let is_sse = req
                    .headers()
                    .get(axum::http::header::ACCEPT)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.contains("text/event-stream"))
                    .unwrap_or(false);
                if is_sse {
                    next.run(req).await
                } else {
                    match tokio::time::timeout(dur, next.run(req)).await {
                        Ok(resp) => resp,
                        Err(_) => problem(
                            StatusCode::REQUEST_TIMEOUT,
                            "timeout",
                            "request exceeded the deadline".into(),
                            "/v1",
                        ),
                    }
                }
            },
        ))
    } else {
        app
    };
    let app = if max_inflight > 0 {
        app.layer(tower::limit::GlobalConcurrencyLimitLayer::new(max_inflight))
    } else {
        app
    };

    // Bind address is configurable (default localhost-only, preserving the safe
    // default); set RESTACT_BIND=0.0.0.0:8080 to expose beyond localhost.
    let addr = std::env::var("RESTACT_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("REST/ACT host (spike) on http://{addr}");
    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await?;
    println!("shutdown complete");
    Ok(())
}

/// Build the application router and bind the shared state. Extracted from `main`
/// so the in-crate HTTP tests can drive the exact same route table + dispatch
/// via `ServiceExt::oneshot` without binding a socket. The outer hardening layers
/// (request timeout, global concurrency cap) wrap the value `main` gets back.
fn build_router(state: Arc<AppState>) -> axum::Router {
    axum::Router::new()
        .route("/healthz", get(healthz))
        // Static site (Phase 6): served same-origin so the playground can call
        // the API without CORS. Fixed filenames only — no path traversal.
        .route("/", get(|| site_asset("index.html", "text/html; charset=utf-8")))
        .route("/index.html", get(|| site_asset("index.html", "text/html; charset=utf-8")))
        .route("/playground.html", get(|| site_asset("playground.html", "text/html; charset=utf-8")))
        .route("/why.html", get(|| site_asset("why.html", "text/html; charset=utf-8")))
        .route("/concepts.html", get(|| site_asset("concepts.html", "text/html; charset=utf-8")))
        .route("/demos.html", get(|| site_asset("demos.html", "text/html; charset=utf-8")))
        .route("/docs.html", get(|| site_asset("docs.html", "text/html; charset=utf-8")))
        .route("/use-cases.html", get(|| site_asset("use-cases.html", "text/html; charset=utf-8")))
        .route("/history.html", get(|| site_asset("history.html", "text/html; charset=utf-8")))
        .route("/reference.html", get(|| site_asset("reference.html", "text/html; charset=utf-8")))
        // Use-case detail pages live under site/uses/<name>.html — one handler,
        // name validated to a bare *.html filename (no traversal).
        .route("/uses/{name}", get(use_case_page))
        .route("/style.css", get(|| site_asset("style.css", "text/css; charset=utf-8")))
        .route("/play.js", get(|| site_asset("play.js", "application/javascript; charset=utf-8")))
        .route("/reference.js", get(|| site_asset("reference.js", "application/javascript; charset=utf-8")))
        // The MOO demo SPA (moo-demo/): a programmable world over REST/ACT. Served
        // same-origin so the client's verb invocations need no CORS. Point
        // RESTACT_SITE_DIR at moo-demo/web (moo-demo/scripts/run.sh does this);
        // moo-lib.js + moo-tokens.json are written by moo-demo/scripts/seed.sh.
        .route("/moo", get(|| site_asset("moo.html", "text/html; charset=utf-8")))
        .route("/moo.html", get(|| site_asset("moo.html", "text/html; charset=utf-8")))
        .route("/moo-lib.js", get(|| site_asset("moo-lib.js", "text/javascript; charset=utf-8")))
        .route("/moo-tokens.json", get(|| site_asset("moo-tokens.json", "application/json; charset=utf-8")))
        // The example verb sources, served so the playground editor's "load
        // example" can fetch them — the same files the host bootstraps as the JS
        // example verbs (ADR-0024).
        .route("/examples/hello.js", get(|| site_asset("examples/hello.js", "text/javascript; charset=utf-8")))
        .route("/examples/whoami.js", get(|| site_asset("examples/whoami.js", "text/javascript; charset=utf-8")))
        .route("/examples/counter.js", get(|| site_asset("examples/counter.js", "text/javascript; charset=utf-8")))
        .route("/examples/hello.py", get(|| site_asset("examples/hello.py", "text/x-python; charset=utf-8")))
        .route("/examples/whoami.py", get(|| site_asset("examples/whoami.py", "text/x-python; charset=utf-8")))
        .route("/examples/counter.py", get(|| site_asset("examples/counter.py", "text/x-python; charset=utf-8")))
        .route("/.well-known/restact", get(discovery))
        // The object collection (the noun; ADR-0028): `GET /v1` lists the caller's
        // readable objects; `OPTIONS /v1` advertises the methods. Distinct from
        // `/v1/modules` and the `/v1/{*path}` catch-all (which needs ≥1 segment),
        // so there's no route overlap.
        .route("/v1", get(list_objects_handler).options(options_object_collection))
        .route("/v1/modules", post(upload_module))
        // Catch-all for `/v1/<obj>:<verb>` (invocation: GET function / POST
        // action) and `/v1/<obj>:<verb>/<property>` (the code/policy/meta
        // management plane: GET/PUT/DELETE). One dispatcher, by method + shape.
        .route(
            "/v1/{*path}",
            get(handle_v1).post(handle_v1).put(handle_v1).delete(handle_v1).options(handle_v1),
        )
        // Asynchronous operation resources (AIP-151): poll with GET, cancel with DELETE.
        .route("/operations/{id}", get(get_operation).delete(cancel_operation))
        // Curated read-only access to in-repo docs (the rendered Internet-Draft,
        // the OpenAPI extension, ADRs, examples, conformance) so the static
        // site's `../spec/…`, `../openapi/`, etc. links resolve same-origin.
        // Safelisted top-level dirs only, with canonicalized containment.
        .fallback(repo_doc)
        // Allow request bodies up to the module cap (axum defaults to 2 MiB),
        // so the explicit MAX_MODULE_BYTES check is the effective gate and
        // legitimate multi-MiB modules upload + oversized ones get a clean 413.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_MODULE_BYTES + 2 * 1024 * 1024))
        .with_state(state)
}

/// Parse a `u64` env var, falling back to `default` if unset or unparseable.
fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// Read an optional string env var, treating unset *or* empty as absent.
fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// Resolve when the process receives SIGINT (Ctrl-C) or SIGTERM (container stop /
/// k8s rollout), so in-flight requests drain instead of being killed mid-flight.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
    eprintln!("shutdown signal received; draining in-flight requests");
}

/// Worker process (ADR-0019): read one request from stdin, run it in this
/// process against the shared durable store, write the response to stdout
/// (stdout carries ONLY the response — all diagnostics go to stderr).
fn run_worker() -> anyhow::Result<()> {
    use std::io::{Read, Write};

    let mut buf = Vec::new();
    std::io::stdin().read_to_end(&mut buf)?;
    let req: process_exec::WireRequest = serde_json::from_slice(&buf)?;

    // Run all Wasmtime work on a plain OS thread, NOT this `#[tokio::main]`
    // thread: wasmtime-wasi's sync shims `block_on` internally (e.g. a guest
    // panic writing to WASI stderr), which panics inside a tokio runtime.
    let resp = std::thread::spawn(move || -> anyhow::Result<process_exec::WireResponse> {
        let dir = std::env::var("RESTACT_DATA_DIR")
            .map_err(|_| anyhow::anyhow!("worker requires RESTACT_DATA_DIR"))?;
        let store: Arc<dyn Store> = Arc::new(FsStore::open(&dir)?);
        let exec = WasmtimeExecutor::new(store)?;
        // Capture events the verb publishes (guest event.publish or host
        // auto-publish during the invoke) so they can be forwarded to the parent's
        // SSE bus — the worker's own bus is ephemeral (ADR-0030).
        let bus = exec.event_bus();
        bus.start_capture();
        let principal = Principal {
            subject: req.principal,
            scopes: req.scopes,
            roles: req.roles,
            claims: req.claims,
        };
        let required = req.required.as_deref().map(VerbKind::from_str);
        let input = process_exec::unb64(&req.input_b64);
        // Meter without debiting: the worker's quota state is ephemeral, so it
        // reports consumed fuel and the parent debits the tenant (ADR-0019).
        let (result, consumed_fuel) = exec.invoke_metered(&req.root, required, &principal, input);
        let events = bus.drain_captured();
        Ok(match result {
            Ok(out) => process_exec::WireResponse {
                ok: true,
                output_b64: Some(process_exec::b64(&out)),
                status: None,
                code: None,
                detail: None,
                consumed_fuel,
                events,
            },
            Err(e) => {
                let (status, code, detail) = invoke_error_parts(e);
                process_exec::WireResponse {
                    ok: false,
                    output_b64: None,
                    status: Some(status.as_u16()),
                    code: Some(code),
                    detail: Some(detail),
                    consumed_fuel,
                    events,
                }
            }
        })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("worker execution thread panicked"))??;

    let json = serde_json::to_vec(&resp)?;
    let mut out = std::io::stdout();
    out.write_all(&json)?;
    out.flush()?;
    Ok(())
}

/// Authenticate a request, returning the caller principal or a 401 response.
///
/// An ordered identity chain (ADR-0026): a trusted forwarded-identity header set
/// by a perimeter proxy wins first (Phase 1, no crypto), else the
/// `Authorization: Bearer` HS256 token, else anonymous. The trusted path never
/// errors — an absent/empty header falls through to bearer (so service tokens on
/// the bearer path still work).
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn authenticate_request(state: &AppState, headers: &HeaderMap) -> Result<Principal, Response> {
    if let Some(p) = auth::principal_from_trusted_headers(headers, &state.trusted_headers) {
        return Ok(p);
    }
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



/// `GET /v1`: list the caller's readable objects (the noun collection; ADR-0028),
/// paginated via `?pageSize`/`?pageToken` (AIP-158) and optionally refined with
/// `?filter=key=value` (AIP-160) and `?read_mask=a,b` (AIP-161) — ADR-0029.
/// Mirrors the data-plane arm of `handle_v1` — authenticate, then run the listing
/// (which does synchronous FsStore I/O) off the async runtime thread.
async fn list_objects_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let page_size = params.get("pageSize").and_then(|s| s.parse::<usize>().ok());
    let page_token = params.get("pageToken").cloned();
    // AIP-160 `filter=` and AIP-161 `read_mask=` query refinement (ADR-0029).
    let filter = params.get("filter").cloned();
    let read_mask = params.get("read_mask").or_else(|| params.get("readMask")).cloned();
    let who = principal.label().to_string();
    let st = state.clone();
    let resp = tokio::task::spawn_blocking(move || {
        list_objects_op(
            &st,
            &principal,
            page_size,
            page_token.as_deref(),
            filter.as_deref(),
            read_mask.as_deref(),
        )
    })
    .await
    .unwrap_or_else(|j| {
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "host-error",
            format!("object-listing task failed: {j}"),
            "",
        )
    });
    access_log("GET", "/v1", &who, resp.status());
    resp
}

/// `OPTIONS /v1`: advertise the object-collection methods (read-only — the
/// collection is enumerated with GET; objects are created/updated via the data
/// plane `PUT /v1/<obj>`). Parity with the data plane's `OPTIONS` (review F5).
async fn options_object_collection() -> Response {
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    resp.headers_mut()
        .insert(axum::http::header::ALLOW, HeaderValue::from_static("GET, OPTIONS"));
    resp
}

/// Whether the optional access log is enabled (env `RESTACT_ACCESS_LOG=1`/`true`),
/// read once. Off by default to avoid log volume.
fn access_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("RESTACT_ACCESS_LOG").map(|v| v == "1" || v == "true").unwrap_or(false)
    })
}

/// Optional structured access log for the data / enumeration surface (review
/// SEC-F3/OPS-4): without it, bulk enumeration and object writes leave no trace.
/// Emitted to stderr (the worker stdout path stays sacred) and never logs object
/// *values*. Gated by `RESTACT_ACCESS_LOG` so it's opt-in.
fn access_log(method: &str, path: &str, subject: &str, status: StatusCode) {
    if access_log_enabled() {
        eprintln!("access method={method} path={path} subject={subject} status={}", status.as_u16());
    }
}

/// Does the request accept an SSE stream (ADR-0030 event subscription)?
fn wants_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/event-stream"))
        .unwrap_or(false)
}

/// The SSE replay cursor: the `Last-Event-ID` header (set automatically by a
/// reconnecting `EventSource`) or an `?after=` query fallback; 0 (replay all
/// retained) if absent or unparsable.
fn last_event_id(headers: &HeaderMap, params: &HashMap<String, String>) -> u64 {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| params.get("after").cloned())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Render one bus event as an SSE frame (id = seq, event = name, data = payload).
fn event_to_sse(
    ev: crate::events::Event,
) -> Result<axum::response::sse::Event, std::convert::Infallible> {
    Ok(axum::response::sse::Event::default().id(ev.seq.to_string()).event(ev.name).data(ev.data))
}

/// Subscribe to a topic's events as an SSE stream (ADR-0030): replay the retained
/// events past `after`, then live-tail. Read-ACL gated like the data-plane GET —
/// a topic whose object the caller can't read 404s (indistinguishable from
/// absent), so a stream can never reveal what `GET /v1/<obj>` would withhold.
/// The outer request-timeout layer will recycle a long-lived stream; a browser
/// `EventSource` reconnects with `Last-Event-ID` and the ring buffer replays the
/// gap, so delivery is seamless across the recycle.
fn sse_subscribe(
    state: &Arc<AppState>,
    topic: &str,
    principal: &crate::auth::Principal,
    after: u64,
) -> Response {
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    use tokio_stream::StreamExt;
    if state.exec.object_get(topic, principal).is_none() {
        return problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no readable topic at '{topic}'"),
            topic,
        );
    }
    let (replay, rx) = state.event_bus.subscribe(topic, after);
    let replay_stream = tokio_stream::iter(replay.into_iter().map(event_to_sse));
    let live = tokio_stream::wrappers::BroadcastStream::new(rx)
        .filter_map(|r| r.ok().map(event_to_sse));
    Sse::new(replay_stream.chain(live)).keep_alive(KeepAlive::default()).into_response()
}

/// Dispatcher for `/v1/<obj>:<verb>[/<property>]`. A bare verb is invoked
/// (GET function / POST action); a `/<property>` tail (code/policy/meta) is the
/// management plane (GET/PUT/DELETE). OPTIONS reports the supported methods.
async fn handle_v1(
    method: Method,
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (obj, rest) = match path.rsplit_once(':') {
        Some(x) => x,
        None => {
            // No `:verb` → the bare object path is the data plane (the noun;
            // ADR-0023): GET reads the object's representation, PUT stores it.
            if method == Method::OPTIONS {
                return options_data_plane();
            }
            let principal = match authenticate_request(&state, &headers) {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            // Event subscription (ADR-0030): a GET on the bare object path with
            // `Accept: text/event-stream` tails that topic's events over SSE
            // instead of returning the JSON representation — content negotiation
            // on the data-plane path. Read-ACL gated like the data-plane GET.
            if method == Method::GET && wants_event_stream(&headers) {
                let last_id = last_event_id(&headers, &params);
                let resp = sse_subscribe(&state, &path, &principal, last_id);
                access_log("GET-SSE", &format!("/v1/{path}"), principal.label(), resp.status());
                return resp;
            }
            // The data plane does synchronous FsStore I/O; run it off the async
            // runtime thread, like the invoke handlers (review M1).
            let who = principal.label().to_string();
            let st = state.clone();
            let (p2, m2) = (path.clone(), method.clone());
            let if_match = header_str(&headers, IF_MATCH).map(String::from);
            let if_none_match = header_str(&headers, IF_NONE_MATCH).map(String::from);
            let resp = tokio::task::spawn_blocking(move || {
                data_plane_op(&st, &p2, &m2, &principal, body, if_match, if_none_match)
            })
            .await
            .unwrap_or_else(|j| {
                problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "host-error",
                    format!("data-plane task failed: {j}"),
                    &path,
                )
            });
            access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
            return resp;
        }
    };
    if obj.contains(':') {
        return problem(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported-feature",
            "nested verb-property addressing is not yet supported".into(),
            &path,
        );
    }
    let (verb, property) = match rest.split_once('/') {
        Some((v, p)) => (v, Some(p.to_string())),
        None => (rest, None),
    };
    let route = format!("{obj}:{verb}");

    if method == Method::OPTIONS {
        return options_for(&state, &route, property.as_deref());
    }

    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match property {
        Some(prop) => {
            // The management plane can do CPU-bound wasm work (compile-only source
            // validation on PUT :code) and synchronous FsStore I/O; run it off the
            // async runtime thread like the data plane / invoke handlers (perf-F5).
            let st = state.clone();
            let (r2, pr, h2, m2) = (route.clone(), principal.clone(), headers.clone(), method.clone());
            tokio::task::spawn_blocking(move || property_op(&st, &r2, &prop, &m2, &pr, &h2, body))
                .await
                .unwrap_or_else(|j| {
                    problem(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "host-error",
                        format!("management task failed: {j}"),
                        &route,
                    )
                })
        }
        None => match method {
            Method::GET => {
                // A function reads its input from the request body, but a browser
                // cannot attach a body to a GET (the Fetch standard forbids it).
                // The query `?input=…` carries it instead — and, being part of the
                // URL, it participates in the cache key, which is exactly right for
                // a safe/cacheable function (ADR-0021). A body still wins when one
                // is present (e.g. a non-browser GET-with-body).
                let input = if !body.is_empty() {
                    body
                } else if let Some(v) = params.get("input") {
                    Bytes::copy_from_slice(v.as_bytes())
                } else {
                    body
                };
                let inm = header_str(&headers, IF_NONE_MATCH).map(String::from);
                invoke_op(&state, &route, VerbKind::Function, principal, input, inm).await
            }
            Method::POST => {
                // F-4: `Prefer: respond-async` → 202 + operation resource.
                let want_async = headers
                    .get("prefer")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.contains("respond-async"))
                    .unwrap_or(false);
                if want_async {
                    return start_async(&state, &route, principal, body);
                }
                // F-3: Idempotency-Key replays a prior successful result.
                let idem = headers
                    .get("idempotency-key")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                invoke_action(&state, &route, principal, idem, body).await
            }
            _ => problem(
                StatusCode::METHOD_NOT_ALLOWED,
                "method-not-allowed",
                "invoke with GET (function) or POST (action); manage code via :verb/code".into(),
                &route,
            ),
        },
    }
}




fn header_str(headers: &HeaderMap, name: axum::http::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}



