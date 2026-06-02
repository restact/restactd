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
mod process_exec;
mod quota;
mod registry;
mod store;
mod sync;
mod wasm_exec;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{
        header::{ACCEPT, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, LOCATION},
        HeaderMap, HeaderValue, Method, StatusCode, Uri,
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

/// Version of the x-restact extension this host targets.
const EXT_VERSION: &str = "0.1.0";

/// Source-language media types for the interpreted scripting tiers (ADR-0010).
/// The executable representation is always `application/wasm`; these name the
/// non-wasm *source* languages a shared interpreter runtime is registered for:
/// JavaScript via the QuickJS runner (ADR-0024) and Python via the monty runner
/// (ADR-0025).
const MEDIA_JS: &str = "text/javascript";
const MEDIA_PY: &str = "text/x-python";

const MAX_MODULE_BYTES: usize = 10 * 1024 * 1024;

/// Representative fuel cost debited to a tenant per accepted source deploy, so the
/// validation-parse work on the upload path is metered (security-F1). Matches the
/// compile-only validation budget; the actual parse is bounded well under it.
const SOURCE_DEPLOY_FUEL: u64 = 50_000_000;

/// Caps on the in-memory idempotency cache and operations table. Both hold
/// attacker-influenced entries (distinct Idempotency-Keys / async POSTs), so
/// without a bound they are an unbounded-memory DoS (SEC-M1). FIFO eviction past
/// the cap keeps them best-effort and ephemeral.
const MAX_IDEMPOTENCY_ENTRIES: usize = 1024;
const MAX_OPERATIONS: usize = 1024;

/// A size-bounded map with FIFO eviction: inserting a new key past `cap` evicts
/// the oldest. Keeps the idempotency cache and operations table from growing
/// without limit. Updating an existing key does not change its eviction order.
struct BoundedMap<V> {
    cap: usize,
    map: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> BoundedMap<V> {
    fn new(cap: usize) -> Self {
        Self { cap, map: HashMap::new(), order: VecDeque::new() }
    }
    fn get(&self, k: &str) -> Option<&V> {
        self.map.get(k)
    }
    fn get_mut(&mut self, k: &str) -> Option<&mut V> {
        self.map.get_mut(k)
    }
    fn insert(&mut self, k: String, v: V) {
        if !self.map.contains_key(&k) {
            self.order.push_back(k.clone());
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
        self.map.insert(k, v);
    }
}

struct AppState {
    /// The execution backend, behind the `Executor` seam (G-1).
    exec: Arc<dyn Executor>,
    /// HS256 secret for bearer-JWT validation; None → anonymous-only (ADR-0017).
    jwt_secret: Option<Vec<u8>>,
    /// Idempotency-Key cache: "principal\0route\0key" → cached successful result
    /// (F-3). Size-bounded, and scoped to the route so a key reused on a
    /// different route re-executes rather than replaying an unrelated result
    /// (SEC-M1).
    idempotency: Mutex<BoundedMap<Vec<u8>>>,
    /// Asynchronous operation resources, by id (F-4, AIP-151).
    operations: Mutex<BoundedMap<Operation>>,
    op_counter: AtomicU64,
}

/// An asynchronous operation resource (AIP-151).
#[derive(Default)]
struct Operation {
    done: bool,
    result: Option<Vec<u8>>,
    error: Option<serde_json::Value>,
    cancelled: bool,
}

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
    let state = Arc::new(AppState {
        exec,
        jwt_secret,
        idempotency: Mutex::new(BoundedMap::new(MAX_IDEMPOTENCY_ENTRIES)),
        operations: Mutex::new(BoundedMap::new(MAX_OPERATIONS)),
        op_counter: AtomicU64::new(0),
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

    let app = axum::Router::new()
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
        // The example verb sources, served so the playground editor's "load
        // example" can fetch them — the same files the host bootstraps as the JS
        // example verbs (ADR-0024).
        .route("/examples/hello.js", get(|| site_asset("examples/hello.js", "text/javascript; charset=utf-8")))
        .route("/examples/counter.js", get(|| site_asset("examples/counter.js", "text/javascript; charset=utf-8")))
        .route("/examples/hello.py", get(|| site_asset("examples/hello.py", "text/x-python; charset=utf-8")))
        .route("/examples/counter.py", get(|| site_asset("examples/counter.py", "text/x-python; charset=utf-8")))
        .route("/.well-known/restact", get(discovery))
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
        .with_state(state);

    // Outer hardening layers (env-tunable; 0 disables). The concurrency cap is
    // applied OUTERMOST so excess requests queue before any work; the timeout
    // bounds total client-visible request time (the in-process backend otherwise
    // relies solely on the per-verb epoch deadline). BP-M1.
    let request_timeout_ms = env_u64("RESTACT_REQUEST_TIMEOUT_MS", 60_000);
    let max_inflight = env_u64("RESTACT_MAX_INFLIGHT", 256) as usize;
    let app = if request_timeout_ms > 0 {
        app.layer(tower_http::timeout::TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            std::time::Duration::from_millis(request_timeout_ms),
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

/// Parse a `u64` env var, falling back to `default` if unset or unparseable.
fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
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
        Ok(match result {
            Ok(out) => process_exec::WireResponse {
                ok: true,
                output_b64: Some(process_exec::b64(&out)),
                status: None,
                code: None,
                detail: None,
                consumed_fuel,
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

fn bootstrap_demo(state: &AppState, path: &str) -> anyhow::Result<()> {
    let bytes = std::fs::read(path)?;
    // Deploy is idempotent (content-addressed + write-through), so re-running
    // bootstrap over a durable store just refreshes the same records. The demo
    // verbs are anonymous-owned with the default public-execute policy.
    state.exec.deploy(
        "demo:run",
        &bytes,
        DeployOptions {
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::from(["demo:other".to_string()]),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: true,
            grant_data: true,
            produces: None,
        },
    )?;
    state.exec.deploy(
        "demo:other",
        &bytes,
        DeployOptions {
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: Policy::default_for("anonymous"),
            grant_compose: true,
            grant_data: true,
            produces: None,
        },
    )?;
    println!("bootstrapped verbs: demo:run -> {{demo:other}}, demo:other");
    Ok(())
}

/// Register the shared embedded-QuickJS JavaScript runtime (ADR-0024) if its
/// component is present (built by `scripts/build-js-runner.sh`). Absent is fine:
/// the host then starts without the JavaScript tier (PUT `text/javascript` →
/// 415; discovery omits the language).
fn bootstrap_js_runner(state: &AppState, path: &str) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return,
    };
    // Integrity gate (review 4B-F3 / security-S1): this runner is the untrusted-JS
    // TCB. If RESTACT_JS_RUNNER_SHA is set it is a pin — the file's sha256 MUST
    // match before we register it, so a swapped/rebuilt artifact (the WASI-SDK
    // build is not yet bit-reproducible) cannot silently become the interpreter.
    // On mismatch we refuse and leave the JS tier OFF rather than run unverified
    // bytes. Unset → register whatever is at `path` (dev default); the printed
    // sha is what an operator pins.
    let actual = store::sha256_hex(&bytes);
    if let Ok(expected) = std::env::var("RESTACT_JS_RUNNER_SHA") {
        let expected = expected.trim();
        if !expected.is_empty() && !expected.eq_ignore_ascii_case(&actual) {
            eprintln!(
                "warning: JS runner at {path} sha256 is {actual} but RESTACT_JS_RUNNER_SHA \
                 pins {expected}; refusing to register (JavaScript tier disabled)"
            );
            return;
        }
    }
    match state.exec.register_script_runtime(MEDIA_JS, &bytes) {
        Ok(sha) => println!("registered JavaScript runtime: {}…", &sha[..12.min(sha.len())]),
        Err(e) => eprintln!("warning: could not register JS runtime from {path}: {e}"),
    }
}

/// Register the shared embedded-monty Python runtime (ADR-0025) if its component
/// is present (built by `scripts/build-py-runner.sh`). Absent is fine: the host
/// then starts without the Python tier (PUT `text/x-python` → 415; discovery
/// omits the language). Mirrors `bootstrap_js_runner` — same TCB integrity gate.
fn bootstrap_py_runner(state: &AppState, path: &str) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return,
    };
    // Integrity gate (security-S1): this runner is the untrusted-Python TCB. If
    // RESTACT_PY_RUNNER_SHA is set it is a pin — the file's sha256 MUST match
    // before we register it, so a swapped/rebuilt artifact cannot silently become
    // the interpreter. On mismatch we refuse and leave the Python tier OFF.
    let actual = store::sha256_hex(&bytes);
    if let Ok(expected) = std::env::var("RESTACT_PY_RUNNER_SHA") {
        let expected = expected.trim();
        if !expected.is_empty() && !expected.eq_ignore_ascii_case(&actual) {
            eprintln!(
                "warning: Python runner at {path} sha256 is {actual} but RESTACT_PY_RUNNER_SHA \
                 pins {expected}; refusing to register (Python tier disabled)"
            );
            return;
        }
    }
    match state.exec.register_script_runtime(MEDIA_PY, &bytes) {
        Ok(sha) => println!("registered Python runtime: {}…", &sha[..12.min(sha.len())]),
        Err(e) => eprintln!("warning: could not register Python runtime from {path}: {e}"),
    }
}

/// Pre-deploy the JavaScript example verbs (`hello:greet`, the counter on
/// `counters/{id}`) from `dir` — the same `site/examples/*.js` the playground
/// offers — so discovery and the demos page are non-empty on first load. Skipped
/// per-example if the file is absent or the JS runtime isn't registered.
fn bootstrap_js_examples(state: &AppState, dir: &str) {
    let examples: &[(&str, &str, VerbKind)] = &[
        ("hello.js", "hello:greet", VerbKind::Function),
        ("counter.js", "counters/{id}:increment", VerbKind::Action),
    ];
    let mut done = Vec::new();
    for (file, route, kind) in examples {
        let path = format!("{dir}/{file}");
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        match state.exec.deploy_source(
            route,
            &bytes,
            DeployOptions {
                kind: *kind,
                limits: Limits::default(),
                allowed_calls: HashSet::new(),
                source_media_type: MEDIA_JS.to_string(),
                policy: Policy::default_for("anonymous"),
                grant_compose: false,
                grant_data: true,
                produces: None,
            },
        ) {
            Ok(_) => done.push(*route),
            Err(e) => eprintln!("warning: could not bootstrap JS example '{route}': {e}"),
        }
    }
    if !done.is_empty() {
        println!("bootstrapped JavaScript examples: {}", done.join(", "));
    }
}

/// Pre-deploy the Python example verbs (`hello-py:greet`, the counter on
/// `counters-py/{id}`) from `dir` — the same `site/examples/*.py` the playground
/// offers — so discovery is non-empty for the Python tier too. Distinct routes
/// from the JS examples so both tiers coexist in discovery. Skipped per-example
/// if the file is absent or the Python runtime isn't registered.
fn bootstrap_py_examples(state: &AppState, dir: &str) {
    let examples: &[(&str, &str, VerbKind)] = &[
        ("hello.py", "hello-py:greet", VerbKind::Function),
        ("counter.py", "counters-py/{id}:increment", VerbKind::Action),
    ];
    let mut done = Vec::new();
    for (file, route, kind) in examples {
        let path = format!("{dir}/{file}");
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        match state.exec.deploy_source(
            route,
            &bytes,
            DeployOptions {
                kind: *kind,
                limits: Limits::default(),
                allowed_calls: HashSet::new(),
                source_media_type: MEDIA_PY.to_string(),
                policy: Policy::default_for("anonymous"),
                grant_compose: false,
                grant_data: true,
                produces: None,
            },
        ) {
            Ok(_) => done.push(*route),
            Err(e) => eprintln!("warning: could not bootstrap Python example '{route}': {e}"),
        }
    }
    if !done.is_empty() {
        println!("bootstrapped Python examples: {}", done.join(", "));
    }
}

/// Derive a page title from a markdown document's first H1, else the file stem.
fn doc_title(md: &str, stem: &str) -> String {
    for line in md.lines() {
        if let Some(h) = line.trim().strip_prefix("# ") {
            return format!("{} — REST/ACT", h.trim());
        }
    }
    format!("{stem} — REST/ACT")
}

/// Dogfood the object-data capability (ADR-0023): load the project's own
/// `docs/*.md` as object data under `docs/<name>` and deploy the markdown
/// renderer on `docs`. Then `GET /v1/docs/<name>` returns the stored markdown as
/// JSON and `GET /v1/docs/<name>:renderHTML` returns it rendered to HTML by a
/// sandboxed REST/ACT verb (resolved on `docs` via the inheritance walk).
/// Skipped gracefully if the renderer wasm or the docs dir is absent (a checkout
/// that didn't build the example). Honors `RESTACT_DATA_DIR` for persistence.
fn bootstrap_docs(state: &AppState, docs_dir: &str, render_wasm: &str, pdf_wasm: &str) {
    // Deploy a renderer verb on `docs` with a declared output media type. Each is
    // optional: if its wasm isn't built, we just skip that one.
    let deploy_renderer = |route: &str, path: &str, produces: &str| -> bool {
        let wasm = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => return false,
        };
        match state.exec.deploy(
            route,
            &wasm,
            DeployOptions {
                kind: VerbKind::Function,
                limits: Limits::default(),
                allowed_calls: HashSet::new(),
                source_media_type: "application/wasm".to_string(),
                policy: Policy::default_for("anonymous"),
                grant_compose: false,
                grant_data: true,
                produces: Some(produces.to_string()),
            },
        ) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("warning: could not deploy {route}: {e}");
                false
            }
        }
    };
    // The HTML renderer gates the demo (no renderer → nothing to show); the PDF
    // renderer is a bonus deployed alongside it when present.
    if !deploy_renderer("docs:renderHTML", render_wasm, "text/html") {
        return;
    }
    deploy_renderer("docs:renderPDF", pdf_wasm, "application/pdf");
    let anon = Principal::anonymous();
    let entries = match std::fs::read_dir(docs_dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut loaded: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        let mut attrs = std::collections::BTreeMap::new();
        let title = doc_title(&content, &stem);
        attrs.insert("document".to_string(), content);
        attrs.insert("title".to_string(), title);
        match state.exec.object_put(&format!("docs/{stem}"), &anon, attrs) {
            Ok(()) => loaded.push(stem),
            Err(e) => eprintln!("warning: could not seed docs/{stem}: {e:?}"),
        }
    }
    if !loaded.is_empty() {
        loaded.sort();
        println!("bootstrapped docs (docs:renderHTML): {}", loaded.join(", "));
    }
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

/// Serve a fixed static-site asset from `RESTACT_SITE_DIR` (default `site`).
/// Only the four known filenames are served, so there is no path traversal.
async fn site_asset(name: &'static str, ctype: &'static str) -> Response {
    let dir = std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".to_string());
    match std::fs::read(format!("{dir}/{name}")) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
            resp
        }
        Err(_) => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("site asset '{name}' not found (set RESTACT_SITE_DIR)"),
            name,
        ),
    }
}

/// Serve a curated repository document so the static site's in-repo links
/// resolve same-origin (the rendered Internet-Draft, the OpenAPI extension, the
/// ADRs, the examples and conformance sources). Read-only and confined to a
/// safelist of top-level directories, with a canonicalized containment check —
/// a request can never escape the repo root via `..` or a symlink.
async fn repo_doc(uri: Uri) -> Response {
    const SAFE: &[&str] = &["spec", "openapi", "examples", "conformance", "wit", "docs"];
    let req_path = uri.path();
    let rel = req_path.trim_start_matches('/');
    let first = rel.split('/').next().unwrap_or("");
    let nope = || {
        problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no resource at {req_path}"),
            req_path,
        )
    };
    // Must name a safelisted directory and contain no traversal segments.
    if first.is_empty()
        || !SAFE.contains(&first)
        || rel.split('/').any(|s| s == ".." || s == ".")
    {
        return nope();
    }
    let canon = match std::fs::canonicalize(rel.trim_end_matches('/')) {
        Ok(c) => c,
        Err(_) => return nope(),
    };
    // The resolved path must stay inside the repo root (current working dir).
    match std::env::current_dir() {
        Ok(cwd) if canon.starts_with(&cwd) => {}
        _ => return nope(),
    }
    if canon.is_dir() {
        return directory_listing(&canon, req_path);
    }
    // Serve only intended documentation types. Even inside a safelisted dir, a
    // hostile-threat-model host should not hand out lockfiles or build scripts
    // (Cargo.lock, *.sh, *.py); restrict to docs/markup/example-source (SEC-H4).
    const DOC_EXTS: &[&str] = &[
        "md", "txt", "html", "htm", "css", "js", "json", "xml", "yaml", "yml", "svg", "png", "wit",
        "rs", "toml", "wasm",
    ];
    let ext = canon.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !DOC_EXTS.contains(&ext) {
        return nope();
    }
    match std::fs::read(&canon) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(content_type_for(&canon)));
            resp
        }
        Err(_) => nope(),
    }
}

/// Content type for a repo document, by extension. Source/markup files render
/// inline as text rather than prompting a download.
fn content_type_for(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "wasm" => "application/wasm",
        "md" | "txt" | "wit" | "toml" | "rs" | "yaml" | "yml" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// A minimal dark-themed listing for a safelisted repository directory (the site
/// links to a few directory roots, e.g. /openapi/ and /spec/decisions/).
fn directory_listing(dir: &std::path::Path, req_path: &str) -> Response {
    let esc = |s: &str| {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    };
    let base = if req_path.ends_with('/') {
        req_path.to_string()
    } else {
        format!("{req_path}/")
    };
    let mut entries: Vec<(String, bool)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir()))
        .collect();
    // Directories first, then files; each group alphabetical.
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let rows: String = entries
        .iter()
        .map(|(name, is_dir)| {
            let slash = if *is_dir { "/" } else { "" };
            let icon = if *is_dir { "▸" } else { "·" };
            let n = esc(name);
            format!("<li><a href=\"{base}{n}{slash}\">{icon} {n}{slash}</a></li>")
        })
        .collect();
    let title = esc(req_path.trim_matches('/'));
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>/{title} — REST/ACT repo</title><style>\
:root{{color-scheme:dark}}\
body{{margin:0;background:#0a0b0d;color:#e9ebef;font:15px/1.7 ui-monospace,SFMono-Regular,Menlo,monospace;padding:48px 28px}}\
.wrap{{max-width:760px;margin:0 auto}}\
h1{{font-size:18px;letter-spacing:.02em;margin:0 0 4px}}h1 b{{color:#4fd1c5}}\
.crumb{{color:#636b78;font-size:13px;margin:0 0 22px}}\
ul{{list-style:none;margin:0;padding:0;border:1px solid #23272f;border-radius:12px;overflow:hidden}}\
li+li{{border-top:1px solid #1a1d23}}\
li a{{display:block;padding:11px 16px;color:#cdd3dc;text-decoration:none}}\
li a:hover{{background:rgba(79,209,197,.08);color:#4fd1c5}}\
.back{{display:inline-block;margin-top:20px;color:#9aa1ad;text-decoration:none;font-size:13px}}\
.back:hover{{color:#4fd1c5}}\
</style></head><body><div class=\"wrap\">\
<h1>REST<b>/</b>ACT · /{title}</h1>\
<div class=\"crumb\">repository directory listing</div>\
<ul>{rows}</ul><a class=\"back\" href=\"/\">← home</a>\
</div></body></html>"
    );
    let mut resp = Response::new(Body::from(html));
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    resp
}

/// Serve a use-case detail page from `RESTACT_SITE_DIR/uses/<name>`. `name` is
/// validated to a bare `*.html` filename (alnum/dash/dot only), so there is no
/// path traversal.
async fn use_case_page(Path(name): Path<String>) -> Response {
    let valid = name.ends_with(".html")
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !valid {
        return problem(StatusCode::NOT_FOUND, "not-found", format!("no page '{name}'"), &name);
    }
    let dir = std::env::var("RESTACT_SITE_DIR").unwrap_or_else(|_| "site".to_string());
    match std::fs::read(format!("{dir}/uses/{name}")) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
            resp
        }
        Err(_) => problem(StatusCode::NOT_FOUND, "not-found", format!("no page '{name}'"), &name),
    }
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
    // Accepted source languages (ADR-0010): the executable `application/wasm`
    // plus any source language with a registered interpreter runtime (ADR-0024).
    // The `source-languages` feature is advertised only when a non-wasm language
    // is actually available, so a checkout without the runner built does not
    // claim it.
    let langs = state.exec.script_languages();
    let mut features = vec![
        "data-plane",
        "composition",
        "code-management",
        "conditional-requests",
        "async-operations",
        "data-properties",
        "object-data-access",
        "query-input",
    ];
    if !langs.is_empty() {
        features.push("source-languages");
    }
    let mut accepted: Vec<String> = vec!["application/wasm".to_string()];
    accepted.extend(langs);
    Json(serde_json::json!({
        "service": {
            "version": EXT_VERSION,
            // Single-resource (verb-property) ops are immediately consistent and
            // support ETag / If-Match optimistic concurrency (Milestone F-1/F-2).
            "consistency": "conditional",
            "features": features,
            "acceptedSourceLanguages": accepted,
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
    // Capability manifest. For a hand-written wasm verb the component's imports
    // ARE its per-verb manifest. A source-language verb instead shares the runner
    // (which imports the superset), so advertise its EFFECTIVE (granted) caps —
    // otherwise every JS verb would over-report plugin-object-compose (ADR-0024 F3).
    let (interfaces, has_compose, has_object) = if vi.source_media_type != "application/wasm" {
        let mut ifaces = vec!["rest-act:plugin/host".to_string()];
        if vi.granted_compose {
            ifaces.push("rest-act:plugin/compose".to_string());
        }
        if vi.granted_data {
            ifaces.push("rest-act:plugin/object".to_string());
        }
        (ifaces, vi.granted_compose, vi.granted_data)
    } else {
        let ifaces: Vec<String> = vi
            .imports
            .iter()
            .filter(|i| i.starts_with("rest-act:plugin/"))
            .map(|i| i.split('@').next().unwrap_or(i).to_string())
            .collect();
        let hc = ifaces.iter().any(|i| i == "rest-act:plugin/compose");
        let ho = ifaces.iter().any(|i| i == "rest-act:plugin/object");
        (ifaces, hc, ho)
    };
    let world = match (has_object, has_compose) {
        (true, true) => "plugin-object-compose",
        (true, false) => "plugin-object",
        (false, true) => "plugin-compose",
        (false, false) => "plugin",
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
    let mut desc = serde_json::json!({
        "name": vi.name,
        "kind": vi.kind.as_str(),
        "binding": vi.binding.as_str(),
        "capabilities": capabilities_json(world, &interfaces, &vi.limits),
        "callGraph": call_graph,
        "sourceMediaType": vi.source_media_type,
    });
    // Output media type (ADR-0023), if declared.
    if let Some(produces) = &vi.produces {
        desc["produces"] = serde_json::Value::String(produces.clone());
    }
    // Declared data properties (ADR-0020), if any — omitted when none declared.
    if !vi.data_properties.is_empty() {
        let props: Vec<serde_json::Value> = vi
            .data_properties
            .iter()
            .map(|p| {
                serde_json::to_value(store::PropertyDefRecord::from_def(p))
                    .unwrap_or(serde_json::Value::Null)
            })
            .collect();
        desc["dataProperties"] = serde_json::Value::Array(props);
    }
    desc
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
    /// Capability grant: `deny` withholds the object-data capability even if the
    /// component imports it (ADR-0023). Default: grant what's declared.
    object: Option<String>,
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
    let grant_data = p.object.as_deref() != Some("deny");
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
            // The data plane does synchronous FsStore I/O; run it off the async
            // runtime thread, like the invoke handlers (review M1).
            let st = state.clone();
            let (p2, m2) = (path.clone(), method.clone());
            return tokio::task::spawn_blocking(move || {
                data_plane_op(&st, &p2, &m2, &principal, body)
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

/// The object data plane (the noun; ADR-0023, feature `data-plane`). `GET`
/// returns the object's stored representation as a JSON object (the properties
/// the caller may read); `PUT` merges a JSON object of string-valued properties,
/// honoring per-property write ACL and `final`. Values are strings (the v1
/// property model). Object-level ownership/policy is intentionally minimal in v1
/// (reads filtered by per-property ACL; undeclared properties are public).
fn data_plane_op(
    state: &Arc<AppState>,
    object_path: &str,
    method: &Method,
    principal: &Principal,
    body: Bytes,
) -> Response {
    // The bare-object path must be a client-addressable object — not empty and
    // not in the reserved `@` namespace (the internal `@shared/<def>` storage
    // keys). Naming one directly would bypass the declaring property's ACL
    // (review C1/C2). Defense-in-depth: the executor rejects these too.
    if !is_addressable_object_path(object_path) {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "object path is empty or uses the reserved '@' namespace".into(),
            object_path,
        );
    }
    match *method {
        Method::GET => match state.exec.object_get(object_path, principal) {
            Some(attrs) => {
                let map: serde_json::Map<String, serde_json::Value> = attrs
                    .into_iter()
                    .map(|(k, v)| (k, serde_json::Value::String(v)))
                    .collect();
                json_response(StatusCode::OK, serde_json::Value::Object(map))
            }
            None => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no object data at /v1/{object_path}"),
                object_path,
            ),
        },
        Method::PUT => {
            let parsed: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return problem(
                        StatusCode::BAD_REQUEST,
                        "invalid-input",
                        format!("body must be a JSON object: {e}"),
                        object_path,
                    )
                }
            };
            let Some(obj) = parsed.as_object() else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "body must be a JSON object of string-valued properties".into(),
                    object_path,
                );
            };
            let mut incoming = std::collections::BTreeMap::new();
            for (k, v) in obj {
                // `$`-prefixed names are reserved system fields (e.g. `$owner`),
                // host-managed and not client-writable (ADR-0023 / concepts §13).
                if k.starts_with('$') {
                    return problem(
                        StatusCode::BAD_REQUEST,
                        "invalid-input",
                        format!("'{k}' is a reserved system field and cannot be set"),
                        object_path,
                    );
                }
                match v.as_str() {
                    Some(s) => {
                        incoming.insert(k.clone(), s.to_string());
                    }
                    None => {
                        return problem(
                            StatusCode::BAD_REQUEST,
                            "invalid-input",
                            format!("property '{k}' must be a string value"),
                            object_path,
                        )
                    }
                }
            }
            // Meter client data-plane writes against the per-tenant quota so an
            // unauthenticated caller can't fill the store unbounded (review
            // H-sec3). Host-initiated seeding (bootstrap_docs) calls object_put
            // directly and is intentionally NOT metered here.
            let tenant = principal.label();
            if state.exec.quota_exceeded(tenant) {
                return invoke_error_to_problem(object_path, InvokeError::Quota);
            }
            match state.exec.object_put(object_path, principal, incoming) {
                Ok(()) => {
                    state.exec.quota_debit(tenant, 0);
                    empty_response(StatusCode::NO_CONTENT)
                }
                Err(e) => invoke_error_to_problem(object_path, e),
            }
        }
        _ => problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            "the object data plane supports GET (read) and PUT (write)".into(),
            object_path,
        ),
    }
}

/// `OPTIONS` for a bare object path: advertise the data-plane methods.
fn options_data_plane() -> Response {
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    resp.headers_mut()
        .insert(axum::http::header::ALLOW, HeaderValue::from_static("GET, PUT, OPTIONS"));
    resp
}

/// Invoke a verb (runs on the blocking pool; enforces method/kind, policy, and
/// quota inside the executor).
async fn invoke_op(
    state: &Arc<AppState>,
    route: &str,
    required: VerbKind,
    principal: Principal,
    body: Bytes,
    if_none_match: Option<String>,
) -> Response {
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    let result = tokio::task::spawn_blocking(move || {
        st.exec.invoke(&route2, Some(required), &principal, input)
    })
    .await;
    match result {
        Ok(Ok(bytes)) => {
            // A function (GET) is safe + cacheable: emit a weak `ETag` over the
            // output and honor `If-None-Match` with a `304` (review M-perf3).
            if required == VerbKind::Function {
                let etag = format!("\"{}\"", store::sha256_hex(&bytes));
                if if_none_match.as_deref() == Some(etag.as_str()) {
                    let mut r = empty_response(StatusCode::NOT_MODIFIED);
                    if let Ok(hv) = HeaderValue::from_str(&etag) {
                        r.headers_mut().insert(ETAG, hv);
                    }
                    return r;
                }
                let mut resp = produced_response(state, route, bytes);
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    resp.headers_mut().insert(ETAG, hv);
                }
                return resp;
            }
            produced_response(state, route, bytes)
        }
        Ok(Err(e)) => invoke_error_to_problem(route, e),
        Err(join) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "host-error",
            format!("execution task failed: {join}"),
            route,
        ),
    }
}

/// Invoke an action, honoring an Idempotency-Key (F-3): a repeated key replays
/// the original successful result instead of re-executing the side effect.
async fn invoke_action(
    state: &Arc<AppState>,
    route: &str,
    principal: Principal,
    idem: Option<String>,
    body: Bytes,
) -> Response {
    let Some(key) = idem else {
        return invoke_op(state, route, VerbKind::Action, principal, body, None).await;
    };
    // Scope the cache entry to (principal, route, key), not just (principal,
    // key): a key reused against a *different* route then re-executes instead of
    // replaying an unrelated verb's result (SEC-M1). A repeat on the same route
    // replays per the idempotency contract, regardless of body.
    let ck = format!("{}\u{0}{}\u{0}{}", principal.label(), route, key);
    if let Some(bytes) = state.idempotency.lock_safe().get(&ck).cloned() {
        return produced_response(state, route, bytes); // replay
    }
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    let result = tokio::task::spawn_blocking(move || {
        st.exec.invoke(&route2, Some(VerbKind::Action), &principal, input)
    })
    .await;
    match result {
        Ok(Ok(bytes)) => {
            state.idempotency.lock_safe().insert(ck, bytes.clone());
            produced_response(state, route, bytes)
        }
        Ok(Err(e)) => invoke_error_to_problem(route, e),
        Err(join) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "host-error",
            format!("execution task failed: {join}"),
            route,
        ),
    }
}

/// Start an asynchronous action (F-4, AIP-151): register an operation, run the
/// verb in the background, and respond 202 + Location + the accepted body.
fn start_async(state: &Arc<AppState>, route: &str, principal: Principal, body: Bytes) -> Response {
    let id = format!("op-{}", state.op_counter.fetch_add(1, Ordering::Relaxed));
    state.operations.lock_safe().insert(id.clone(), Operation::default());

    let st = state.clone();
    let route_s = route.to_string();
    let id2 = id.clone();
    let input = body.to_vec();
    tokio::spawn(async move {
        let st_inner = st.clone();
        let r = route_s.clone();
        let result = tokio::task::spawn_blocking(move || {
            st_inner.exec.invoke(&r, Some(VerbKind::Action), &principal, input)
        })
        .await;
        let mut ops = st.operations.lock_safe();
        if let Some(op) = ops.get_mut(&id2) {
            if op.cancelled {
                return; // cancelled while running — discard the result
            }
            op.done = true;
            match result {
                Ok(Ok(bytes)) => op.result = Some(bytes),
                Ok(Err(e)) => {
                    let (s, c, d) = invoke_error_parts(e);
                    op.error = Some(problem_value(s, &c, d, &route_s));
                }
                Err(join) => {
                    op.error = Some(problem_value(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "host-error",
                        format!("execution task failed: {join}"),
                        &route_s,
                    ));
                }
            }
        }
    });

    let status_url = format!("/operations/{id}");
    let mut resp = json_response(
        StatusCode::ACCEPTED,
        serde_json::json!({ "callId": id, "statusUrl": status_url }),
    );
    if let Ok(v) = HeaderValue::from_str(&status_url) {
        resp.headers_mut().insert(LOCATION, v);
    }
    resp
}

fn operation_json(id: &str, op: &Operation) -> serde_json::Value {
    let mut v = serde_json::json!({ "name": format!("operations/{id}"), "done": op.done });
    if let Some(bytes) = &op.result {
        v["result"] = serde_json::json!(String::from_utf8_lossy(bytes));
    }
    if let Some(err) = &op.error {
        v["error"] = err.clone();
    }
    v
}

/// Poll an asynchronous operation (AIP-151).
async fn get_operation(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.operations.lock_safe().get(&id) {
        Some(op) => json_response(StatusCode::OK, operation_json(&id, op)),
        None => problem(StatusCode::NOT_FOUND, "not-found", format!("no operation '{id}'"), &id),
    }
}

/// Request cancellation of an asynchronous operation (best-effort).
async fn cancel_operation(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let mut ops = state.operations.lock_safe();
    match ops.get_mut(&id) {
        Some(op) => {
            if !op.done {
                op.cancelled = true;
                op.done = true;
                op.error = Some(problem_value(
                    StatusCode::OK,
                    "cancelled",
                    "operation cancellation requested".into(),
                    &id,
                ));
            }
            json_response(StatusCode::OK, operation_json(&id, op))
        }
        None => problem(StatusCode::NOT_FOUND, "not-found", format!("no operation '{id}'"), &id),
    }
}

/// The verb-property management plane (Milestone F-1): code (GET/PUT/DELETE),
/// policy (GET/PUT), meta (GET). Each access is governed by the verb's policy.
fn property_op(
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
fn options_for(state: &Arc<AppState>, route: &str, property: Option<&str>) -> Response {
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

fn header_str(headers: &HeaderMap, name: axum::http::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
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
    let (status, code, detail) = invoke_error_parts(e);
    problem(status, &code, detail, verb)
}

/// Map an invocation failure to (HTTP status, restact_code, detail). Shared by
/// the synchronous responder and the async operation's error field.
fn invoke_error_parts(e: InvokeError) -> (StatusCode, String, String) {
    use InvokeError::*;
    match e {
        Timeout => (StatusCode::REQUEST_TIMEOUT, "timeout".into(), "wall-clock deadline exceeded".into()),
        OutOfMemory => (StatusCode::INSUFFICIENT_STORAGE, "memory-limit".into(), "memory limit exceeded".into()),
        OutOfFuel => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget".into(), "CPU budget exhausted".into()),
        // Shared-pool exhaustion is a compute-budget condition (frozen §Errors).
        BudgetExhausted => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget".into(), "shared request compute budget exhausted".into()),
        // Cycle, depth, and fan-out are all composition-bound violations → 508.
        Composition(m) => (StatusCode::LOOP_DETECTED, "composition-cycle".into(), m),
        NotFound => (StatusCode::NOT_FOUND, "not-found".into(), "no verb deployed".into()),
        // A guest-returned error: when the guest faithfully propagates a
        // sub-invocation's host failure, its code is reserved — honor the
        // matching status; application codes fall back to 422.
        Guest { code, message } => (restact_status(&code), code, message),
        MethodMismatch(k) => (
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed".into(),
            format!("verb is a {k:?}; invoke it with {}", k.method()),
        ),
        Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".into(), "authentication required".into()),
        Forbidden(m) => (StatusCode::FORBIDDEN, "forbidden".into(), m),
        PropertyFinal(m) => (StatusCode::CONFLICT, "property-final".into(), m),
        Quota => (StatusCode::TOO_MANY_REQUESTS, "quota".into(), "per-tenant quota exhausted".into()),
        TooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, "object-too-large".into(), m),
        // A worker process already mapped the failure; honor it verbatim.
        Remote { status, code, detail } => {
            (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), code, detail)
        }
        Trap(m) => (StatusCode::INTERNAL_SERVER_ERROR, "trap".into(), format!("guest trapped: {m}")),
    }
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
        "conflict" | "property-final" => StatusCode::CONFLICT,        // 409
        "not-found" => StatusCode::NOT_FOUND,                          // 404
        // A broken runner/frame is a host fault, not a client error (ADR-0024).
        "script-runtime" | "script-frame" | "trap" => StatusCode::INTERNAL_SERVER_ERROR, // 500
        _ => StatusCode::UNPROCESSABLE_ENTITY,                         // 400/422 invalid-input (incl. script-error)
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

/// An RFC 9457 Problem Details JSON value (also used as an operation's `error`).
fn problem_value(status: StatusCode, code: &str, detail: String, verb: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "about:blank",
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "detail": detail,
        "restact_code": code,
        "restact_verb": colon_verb(verb),
    })
}

/// RFC 9457 Problem Details response with a `restact_code`.
fn problem(status: StatusCode, code: &str, detail: String, verb: &str) -> Response {
    let body = problem_value(status, code, detail, verb);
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

/// A successful invocation response carrying the resolved verb's declared output
/// media type (`produces`; ADR-0023), falling back to `application/octet-stream`
/// when none is declared or the declared value is not a valid header.
fn produced_response(state: &Arc<AppState>, route: &str, bytes: Vec<u8>) -> Response {
    let ct = match state.exec.resolve_produces(route).and_then(|c| HeaderValue::from_str(&c).ok()) {
        Some(hv) => hv,
        None => return octet_response(StatusCode::OK, bytes),
    };
    let is_html = ct.to_str().map(|s| s.starts_with("text/html")).unwrap_or(false);
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, ct);
    // A verb's output is attacker-controlled (it may render uploaded object
    // data); never let a browser sniff it into a more dangerous type, and when
    // it is HTML lock it down so injected markup/links can't execute or escape
    // (review H-sec2 — defense in depth alongside the verb's own escaping).
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    if is_html {
        h.insert(
            "content-security-policy",
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'",
            ),
        );
    }
    resp
}

/// A response carrying a content type + an `ETag` (for conditional requests).
fn etag_response(status: StatusCode, etag: &str, content_type: &str, body: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        h.insert(CONTENT_TYPE, ct);
    }
    if let Ok(v) = HeaderValue::from_str(etag) {
        h.insert(ETAG, v);
    }
    resp
}

fn empty_response(status: StatusCode) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = status;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_map_evicts_oldest_at_cap() {
        // SEC-M1/PERF-H1: the cache is bounded; past `cap` the oldest entry is
        // evicted so an attacker can't grow it without limit.
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("c".into(), 3); // evicts "a" (first inserted)
        assert!(m.get("a").is_none());
        assert_eq!(m.get("b"), Some(&2));
        assert_eq!(m.get("c"), Some(&3));
    }

    #[test]
    fn bounded_map_updates_in_place_without_growing() {
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("a".into(), 10); // update existing key: no new slot consumed
        assert_eq!(m.get("a"), Some(&10));
        assert_eq!(m.get("b"), Some(&2));
        // get_mut mutates in place (the operations table path)
        *m.get_mut("b").unwrap() = 20;
        assert_eq!(m.get("b"), Some(&20));
    }

    #[test]
    fn bounded_map_eviction_is_by_first_insertion_order() {
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("a".into(), 10); // update does not refresh insertion order
        m.insert("c".into(), 3); // evicts "a" (oldest by first insertion)
        assert!(m.get("a").is_none());
        assert_eq!(m.get("c"), Some(&3));
    }
}
