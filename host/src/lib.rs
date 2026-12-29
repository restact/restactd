//! REST:ACT reference host, as a library.
//!
//! restactd serves the REST:ACT protocol: sandboxed WebAssembly verbs invoked as
//! `GET /act/<obj>:<function>` and `POST /act/<obj>:<action>`, over objects that are also plain
//! `GET`/`PUT` nouns. The `restactd` binary is a thin wrapper over this crate, so an
//! application can embed the same host and add its own verbs and routes.
//!
//! # Embedding
//!
//! - [`run_default`] runs the stock host, as the binary does.
//! - [`run`] takes a [`HostBuilder`]: register native (host-implemented) verbs with
//!   [`HostBuilder::register_native_verb`] and custom HTTP routes with
//!   [`HostBuilder::register_route`]. Build the builder the same way on every start, because the
//!   isolation worker re-executes the binary and must resolve the same verbs.
//! - Both block until the host stops and return a [`BootError`] on a refusal or failure. The host
//!   has already logged it once, so map it with `fn main() -> ExitCode` and print nothing more.
//!
//! The curated public surface is the entry points, the builder, the custom-route types
//! ([`RouteContext`], [`RouteResponse`], [`RouteHandler`], including the mediated outbound call
//! [`RouteContext::mediated_call`]) and the re-exports below ([`NativeCtx`], [`NativeVerbSpec`],
//! [`VerbKind`], [`Policy`], [`Principal`], ...), plus [`telemetry`] (install the subscriber
//! yourself before `run` if you log first). Everything else is crate-private and may change
//! between 0.x releases.
//!
//! Configuration is by `RESTACT_*` environment variables, listed in
//! <https://github.com/restact/restactd/blob/main/docs/configuration.md>.
#![warn(missing_docs)]

// ---- the curated embedding surface (ADR-0052 Phase 3) ----------------------
pub use auth::Principal;
pub use boot_error::BootError;
pub use bootstrap::ScriptTier;
pub use egress::{EgressError, EgressMetering, MediatedRequest, MediatedResponse};
pub use page_token::PageTokenError;
pub use policy::{Policy, PropAcl, PropScope, PropertyDef, Subject};
pub use preconditions::{EntityTag, EntityTags, InvalidPrecondition, Preconditions};
pub use secret_lookup::{SecretLookup, SecretRefusal, SecretRequest, SecretUse};
pub use secrets::SecretValue;
pub use store::QueryObject;
// The struct itself: bindgen's world alias cannot carry a doc comment.
pub use wasm_exec::rest_act::plugin::types::InvocationError;
pub use wasm_exec::{Limits, NativeCtx, NativeHandler, NativeVerbSpec, Shadow, SubjectForm, VerbKind};

pub(crate) use executors::Executor;

pub use custom_routes::{RouteContext, RouteError, RouteExecutor, RouteHandler, RouteResponse};

mod accepted_ops;
mod admin;
mod admin_reown;
mod ancestry_audit;
mod ancestry_guard;
mod app_state;
mod auth;
mod body_budget;
mod boot_error;
mod bootstrap;
mod reown;
mod replay_floor;
mod response_budget;
mod strict_json;
mod unread_body;
mod write_scope;
// ADR-0095 D6: the budget plane over the `<b>/state.totals`
// envelope — `resolve_budget`/`reserve`/`reconcile`, the two-writer CAS
// discipline, the fold, and the grid-aligned rollover. Self-contained: wired
// into the `llm` typed-connector call path by `llm.rs`.
mod budget;
mod canonical_json;
// The UTC cron parser for schedules: only its tests call it until the schedule wiring does.
mod checkpoint;
mod civil;
mod claim_limiter;
mod compile_cache;
#[allow(dead_code)]
mod cron;
mod verb_schema;
// The serving path installs the child compile mode in the deploy-path change; until then only tests build it.
#[allow(dead_code)]
mod compile_child;
mod confine;
mod coordinator;
mod data_plane;
mod datadir_lock;
mod delegation;
mod discovery;
mod provenance;
// ADR-0094: the mediated outbound call — the `RouteContext::mediated_call`
// surface, connector-record validation, and the D8 boot interlock/config.
mod egress;
mod events;
mod identity;
mod invisible;
// The parent-worker query/answer frame layer; wired in when the worker channel lands.
mod executors;
mod failure;
#[cfg_attr(not(test), allow(dead_code))]
mod frames;
mod keyfile;
// ADR-0109 D1/D2: delegation grants API (`/act/tokens/grants`).
mod grants;
// ADR-0100 D6 (stage A): the guest-log limiter (process ceiling + per-tenant
// token bucket + the per-(tenant, route) drop marker) behind `wasm_exec.rs`'s
// `HostState::log`.
mod guest_log;
mod http_util;
mod http_verb;
mod install_layout;
mod invoke;
mod runner_pin;
// ADR-0095 part 2: the `llm` typed-connector's real dispatch —
// resolves + validates the D2 connector record, builds the
// `anthropic-messages/v1` wire request, and sends it through `egress`'s own
// D4/D5/D6/D7 machinery. Called from `wasm_exec.rs`'s `llm::Host::complete`.
mod llm;
mod management;
mod mcp_facet;
mod object_list;
mod object_log;
mod origin_guard;
mod page_token;
mod phase_timing;
mod preconditions;
/// restact#1026: per-principal in-flight wasm cap.
mod principal_inflight;
mod read_limiter;
mod refused_subjects;
mod seed;
#[cfg(test)]
mod tests;
mod write_rules;

mod oidc;
mod openapi_doc;
#[cfg(feature = "postgres")]
mod pg;
mod policy;
mod process_exec;
mod query_params;
mod quota;
mod registrations;
mod registry;
mod request;
mod secret_lookup;
// `SecretsBackend::meta` has no caller outside the tests: the mount reads the metadata the reference itself stores.
#[allow(dead_code)]
mod secrets;

// The OpenBao adapter (ADR-0087 D2, tranche b): compiled only under the
// `openbao` Cargo feature (the `postgres`/`mod pg` precedent just above), so a
// default build's dependency graph and binary are unchanged. Same `dead_code`
// posture as `secrets` above — `put`/`resolve`/etc. gain a real caller once the
// mediated mount (D4, tranche c) lands; today it's reached only via
// `secrets::open_secrets_backend_from_env`'s boot-time construct-then-`ping()`.
#[cfg(feature = "openbao")]
#[allow(dead_code)]
mod secrets_openbao;
mod shared_state;
mod store;
mod sub_tokens;
mod sync;
mod ureq_tls;
mod webhook_replay;
mod webhook_replay_fs;

#[doc(hidden)]
pub mod cli;
pub mod site_checks;
/// ADR-0100 — the `tracing` foundation. `pub` (unlike its sibling modules
/// above) because `telemetry::init`/`TelemetryConfig` are the embedder API
/// (D1): an embedder that prints its own boot diagnostics before calling
/// [`run`] needs to install the subscriber first.
pub mod telemetry;
mod wasi_limits;
mod wasm_exec;

mod boot;
mod custom_routes;
mod demo;
mod edge_auth;
mod server;
mod sse;
mod worker;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, RawQuery, State},
    http::{
        header::{ACCEPT, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, LOCATION},
        HeaderMap, HeaderValue, Method, StatusCode,
    },
    response::{IntoResponse, Response},
    routing::{get, post},
    Json,
};
use serde::Deserialize;

use auth::AuthError;
use coordinator::{wants_cross_process_locks, Coordinator, FileLockCoordinator, InProcessCoordinator};
use events::EventTransport;
use policy::ObjectBinding;
use quota::Quotas;
use registry::VerbInfo;
use shared_state::{InProcessSharedState, SharedState};
use store::{FsStore, MemStore, Store};
use wasm_exec::{
    is_addressable_object_path, path_cap_detail, DeployError, DeployOptions, InvokeError, WasmtimeExecutor,
    MAX_OBJECT_PATH_BYTES,
};
// `Principal`, `Executor`, `Policy`, `Limits`, `VerbKind` reach this module via the
// public re-exports near the top (the embedding surface) — not re-imported here.

use bootstrap::bootstrap_all;
use http_util::{
    empty_response, etag_response, healthz, invoke_error_parts, invoke_error_to_problem, json_response, not_allowed,
    not_found, octet_response, options_response, problem, problem_naming, problem_value,
};

// The HTTP handlers now live in the per-concern modules below; `build_router`
// and the `handle_act` dispatcher reference them by name.
use app_state::AppState;
use data_plane::{data_plane_op, meta_op, options_data_plane};
use discovery::discovery;
use invoke::{cancel_operation, get_operation, invoke_action, invoke_op, run_wasm_blocking, start_async};
use management::{options_for, property_op, upload_module, with_allow_on_405};
use object_list::list_objects_op;

// Re-exported at the crate root so the in-crate HTTP tests reach them as
// `crate::…`, and so these test-/module-only items don't read as unused imports
// in a non-test build.
#[cfg(test)]
pub(crate) use invoke::operation_json;
#[cfg(test)]
pub(crate) use shared_state::OperationView;
#[cfg(test)]
pub(crate) use write_rules::parse_kind;

// Every item in the modules below is reachable as `crate::<name>`; they open with `use crate::*;`.
pub(crate) use boot::*;
pub(crate) use custom_routes::*;
pub(crate) use demo::*;
pub(crate) use edge_auth::*;
pub(crate) use server::{access_log::*, dispatch::*, middleware::*, router::*, serve::*};
pub(crate) use sse::*;
pub(crate) use worker::*;

/// Version of the x-restact extension this host targets.
const EXT_VERSION: &str = "0.1.0";

const MAX_MODULE_BYTES: usize = 10 * 1024 * 1024;

/// The largest request body the host buffers: the module cap plus room for the deploy envelope.
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = MAX_MODULE_BYTES + 2 * 1024 * 1024;

/// Representative fuel cost debited to a tenant per accepted deploy (wasm or source),
/// so the validate/compile work + durable storage on the upload path is metered
/// against the per-tenant quota (security-F1 / MOD-D1). This is the FLOOR: an accepted
/// source deploy debits the larger of this and the fuel its validation actually consumed
/// (up to 1.44G for a 256 KiB source, ADR-0123). The same charge applies to a request
/// that ran validation and was then refused (restact#541).
const DEPLOY_FUEL: u64 = 50_000_000;

/// Collects host EXTENSIONS to register before serving — the embedding seam
/// (ADR-0052). Native (host-implemented) verbs are applied to the executor in BOTH the
/// parent and each isolation worker (every process calls `configure_host`), so they
/// resolve identically everywhere. Custom HTTP routes (non-`/act`, e.g. WebFinger /
/// ActivityPub surfaces) are mounted only in the parent's router. A downstream binary
/// that embeds the host swaps in its own builder. `Clone` is cheap — the handlers are
/// `Arc`s — and lets the isolation worker re-apply the same native verbs.
#[derive(Default, Clone)]
pub struct HostBuilder {
    native_verbs: Vec<(String, wasm_exec::NativeVerbSpec, wasm_exec::NativeHandler)>,
    routes: Vec<RouteSpec>,
    /// Paths `register_route` refused (at or under `/act`); `serve()` stops on any.
    rejected_routes: Vec<String>,
    // Subject prefixes the embedder reserves against external identity sources
    // (restact#325); validated and merged with the environment's in `serve()`.
    reserved_prefixes: Vec<String>,
    // The binary re-executed as the compile child (ADR-0164 D1); `None` is the running binary.
    compile_child_exe: Option<std::path::PathBuf>,
    // In registration order; `serve()` validates and freezes them (ADR-0221).
    site_checks: Vec<site_checks::Registration>,
    site_check_time_ms: u32,
    required_script_tiers: Vec<ScriptTier>,
    // At most one; `serve()` refuses a second, and one beside the server's own secrets.
    secret_lookups: Vec<Arc<dyn SecretLookup>>,
}

impl HostBuilder {
    /// An empty builder: no native verbs, no custom routes, no reserved subject prefixes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve a subject prefix: a subject from OIDC or the trusted identity
    /// header that starts with `prefix` is refused `401`. An HS256 bearer is exempt, which
    /// is how an embedder's own principals in that namespace authenticate. Chainable and
    /// consuming. The entry is validated in `serve()`, with the environment's: an empty
    /// prefix, or one holding whitespace or a control character, stops the host at boot.
    /// End the prefix with its separator (`agent:`, not `agent`).
    pub fn reserve_subject_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.reserved_prefixes.push(prefix.into());
        self
    }

    /// The binary restactd re-executes for its compile child, by default the running binary. An embedder
    /// whose binary cannot enter [`run`] before anything else names one that can, for example a test harness
    /// naming the stock `restactd`. The boot probe and every compile use it, and the probe checks it exactly as
    /// it checks the default (ADR-0164 D1). The path is resolved once at boot and a path that does not resolve refuses
    /// boot. The file must not be replaced while the host runs: a replaced binary fails closed, since its engine
    /// fingerprint no longer matches.
    pub fn compile_child_exe(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.compile_child_exe = Some(path.into());
        self
    }

    /// Refuse to start unless the runner of `tier` registers from its file, as naming the tier in
    /// `RESTACT_REQUIRE_SCRIPT_TIERS` does; the host requires what either of them names. A runner kept from the store does
    /// not count. Chainable; naming a tier twice is naming it once.
    pub fn require_script_tier(mut self, tier: ScriptTier) -> Self {
        self.required_script_tiers.push(tier);
        self
    }

    /// Use the embedder's own secrets for webhook verification, [`RouteContext::mediated_call`] and `llm`
    /// connectors, in place of the server's (`RESTACT_SECRETS_URL`). The lookup decides who may use a secret and for
    /// what; see [`SecretLookup`]. The server then offers those features without `secrets-management`.
    ///
    /// One lookup per server: a second one, or one beside `RESTACT_SECRETS_URL`, stops the host at boot. Only
    /// the server process calls it. An isolation worker builds the same builder, so open connections and read
    /// credentials on first use, not while building.
    pub fn secret_lookup(mut self, lookup: impl SecretLookup + 'static) -> Self {
        self.secret_lookups.push(Arc::new(lookup));
        self
    }

    /// Register a native verb (ADR-0052) at `route`.
    pub fn register_native_verb(
        mut self,
        route: impl Into<String>,
        spec: wasm_exec::NativeVerbSpec,
        handler: wasm_exec::NativeHandler,
    ) -> Self {
        self.native_verbs.push((route.into(), spec, handler));
        self
    }

    /// Register a custom HTTP route (ADR-0052 Phase 2) at `path` for `method` — one of
    /// `GET`/`POST`/`PUT`/`PATCH`/`DELETE`/`HEAD`/`OPTIONS`. The path is an axum route
    /// pattern — `/.well-known/webfinger` or `/users/{id}` — so an embedder can mount
    /// federation surfaces beside `/act`; a `path` at or under `/act` would shadow the
    /// object plane, so it is recorded and the host refuses to start. A `method` that is unparseable OR that the
    /// router can't dispatch (e.g. `CONNECT`/`TRACE`/an extension method, which have no
    /// `axum` `MethodFilter`) is warned to stderr and the route is **skipped** — never
    /// silently downgraded to another method.
    pub fn register_route(mut self, method: &str, path: impl Into<String>, handler: RouteHandler) -> Self {
        let parsed = match Method::from_bytes(method.to_ascii_uppercase().as_bytes()) {
            Ok(m) => m,
            Err(_) => {
                // Stays `eprintln!` (ADR-0100 B.6 cluster 6 ruling P): this method
                // executes IMMEDIATELY when an embedder chains `.register_route(...)`
                // while building a `HostBuilder`, which happens BEFORE `run()` ever
                // calls `telemetry::init` — this call site may run before any
                // subscriber exists, where an event would be lost, not merely
                // routed differently (`telemetry` is `pub`, and an embedder MAY
                // install its own subscriber first, so "no subscriber exists" is
                // not always true).
                eprintln!("restact: register_route ignored — invalid HTTP method {method:?}");
                return self;
            }
        };
        // The router maps the method to an `axum` `MethodFilter`; reject anything it can't
        // express HERE (at registration) rather than letting the adapter fall back to a
        // different method at dispatch — a silent-wrong-method trap.
        if axum::routing::MethodFilter::try_from(parsed.clone()).is_err() {
            // Stays `eprintln!` for the same reason as the sibling arm above: reachable
            // before `telemetry::init`, so a `tracing` event here could be lost.
            eprintln!("restact: register_route ignored — unsupported method {parsed} (use GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS)");
            return self;
        }
        let path = path.into();
        // A route at or under `/act` would shadow the object plane. It is recorded
        // here and the host refuses to start (see `check_routes`), so a dropped
        // route's path never silently becomes an ordinary object path.
        if path == "/act" || path.starts_with("/act/") {
            self.rejected_routes.push(path);
            return self;
        }
        self.routes.push(RouteSpec { method: parsed, path, handler });
        self
    }

    /// Extra time for the site checks, 0 (the default) to 30,000 ms; more stops the host at startup. A stored read and a
    /// listing page each have it on top of their 2,000 ms, and the checks of a called verb may run this long past its
    /// wall limit, as may the commit of a checked answer of an action or an HTTP verb. It never passes the wall of a calling verb or
    /// the request's deadline, and neither a guest nor a preparation gets any of it. A waiting caller keeps its wasm permit and slot that much longer, and a
    /// listing holds its blocking-read permit while its checks run. Without registrations it does nothing.
    pub fn site_check_time_ms(mut self, ms: u32) -> Self {
        self.site_check_time_ms = ms;
        self
    }

    /// Judge every result the hook can see at the addresses `scope` covers (ADR-0221). All covering checks must accept.
    ///
    /// `revision` names this version of the rule and its settings; change it whenever either changes. The host refuses to
    /// start on an invalid registration, and under `RESTACT_ISOLATION=process` on scope names too long in all to hand a worker.
    /// Every kind of result is judged unless [`site_checks::Hook::skip`] names it.
    ///
    /// The hook runs on the call's own thread, or under `RESTACT_ISOLATION=process` on a thread of the server's process
    /// while the worker waits (ADR-0229). It may block, but its time counts against the call's limit and nothing
    /// interrupts it. Do not call this server from a hook. A stored read gives its checks 2,000 ms in all, within what the
    /// request has left. A listing with a filter or a mask judges the members of each covered object, with 2,000 ms of hook
    /// time for one page. [`Self::site_check_time_ms`] adds to both, and lets the check of a call run past its limit.
    pub fn register_site_check(
        mut self,
        scope: site_checks::Scope,
        revision: impl Into<String>,
        hook: impl Into<site_checks::Hook>,
    ) -> Self {
        self.site_checks.push(site_checks::Registration::check(scope, revision.into(), hook.into()));
        self
    }

    /// Prepare each call of the function at `route` (`"club/rules:plan"`) and below, and judge its answer with the
    /// predicate the preparation returns. One preparation per route.
    ///
    /// The target must be an uploaded function, not an HTTP verb, that runs as its caller and answers `application/json`;
    /// any other call there is refused before it runs. Over `:get`, a plain read of stored data is refused too, and a
    /// listing withholds its values. `None` refuses the call. If the hook replaces the input, tell callers
    /// that theirs is ignored.
    pub fn register_site_prepare<F, P>(
        mut self,
        route: impl Into<String>,
        revision: impl Into<String>,
        prepare: F,
    ) -> Self
    where
        F: Fn(&mut site_checks::PrepareCall<'_>) -> P + Send + Sync + 'static,
        P: site_checks::IntoPreparation,
    {
        self.site_checks.push(site_checks::Registration::prepare(route.into(), revision.into(), prepare));
        self
    }

    /// `Err` naming a native verb whose name is outside the verb-name grammar, which no declared `calls` entry could
    /// name, or whose `invoker_via` the policy endpoint would refuse; `serve()` turns it into a fatal startup error.
    pub(crate) fn check_native_verbs(&self) -> Result<(), String> {
        for (route, spec, _) in &self.native_verbs {
            if !wasm_exec::is_verb_name(wasm_exec::split_route(route).1) {
                return Err(format!("the native verb {route}: a verb name is camelCase ([a-z][a-zA-Z0-9]*)"));
            }
            policy::parse_invoker_via(&spec.invoker_via).map_err(|e| format!("the native verb {route}: {e}"))?;
        }
        Ok(())
    }

    /// The registered lookup, or why the host may not start with what is registered. `built_in` says whether the
    /// server's own secrets are configured.
    pub(crate) fn checked_secret_lookup(&self, built_in: bool) -> Result<Option<Arc<dyn SecretLookup>>, String> {
        match self.secret_lookups.as_slice() {
            [] => Ok(None),
            [_] if built_in => {
                Err("a secret lookup is registered and RESTACT_SECRETS_URL or RESTACT_SECRETS_MOUNT is \
                 set; a server takes its secrets from one of the two"
                    .into())
            }
            [one] => Ok(Some(one.clone())),
            _ => Err("secret_lookup was called more than once; a server has one lookup".into()),
        }
    }

    /// Apply the native-verb registrations to `exec` (does not consume the routes,
    /// which the parent extracts via [`HostBuilder::take_routes`] for the router).
    fn apply(&self, exec: &WasmtimeExecutor) {
        for (route, spec, handler) in &self.native_verbs {
            exec.register_native_verb(route, spec.clone(), handler.clone());
        }
    }

    /// `Err` naming the paths `register_route` refused; `serve()` turns it into a
    /// fatal startup error.
    pub(crate) fn check_routes(&self) -> Result<(), String> {
        if self.rejected_routes.is_empty() {
            return Ok(());
        }
        Err(format!(
            "register_route: {} is at or under /act, which is the object plane; mount custom routes beside /act",
            self.rejected_routes.join(", ")
        ))
    }

    /// Take the collected custom routes (the parent mounts these in its router).
    fn take_routes(&mut self) -> Vec<RouteSpec> {
        std::mem::take(&mut self.routes)
    }
}

/// Run the host with the stock extension set (`configure_host` — the native demo
/// verbs gated by `RESTACT_DEMO_NATIVE`, otherwise nothing). The `restactd` binary's entry point.
///
/// A boot refusal or a failure comes back as a [`BootError`]; this never ends the process. Map it
/// with `fn main() -> ExitCode` (see [`BootError`]), not by returning the `Result` from `main`,
/// which would print a second line after the one the host already logged.
pub fn run_default() -> Result<(), BootError> {
    run(configure_host())
}

/// Run the host with a caller-supplied [`HostBuilder`] — the embedding entry point
/// (ADR-0052 Phase 3). A downstream crate registers its native verbs + custom routes
/// on the builder, then calls this. Handles BOTH the HTTP server (parent) and the
/// isolation-worker subprocess (`RESTACT_WORKER`, which re-execs the same binary), so
/// the embedder's native verbs resolve in both processes — the binary must construct
/// the builder identically each time it is exec'd (the worker re-runs `main`).
///
/// A boot refusal or a failure comes back as a [`BootError`] and the library never ends the
/// process itself. Map it with `fn main() -> ExitCode` (see [`BootError`]); returning the
/// `Result` from `main` would print a second `Error:` line after the one already logged.
///
/// # Embedding example
///
/// ```no_run
/// use std::sync::Arc;
/// use restactd::{
///     HostBuilder, NativeCtx, NativeVerbSpec, Policy, RouteContext, RouteResponse, VerbKind,
/// };
///
/// let builder = HostBuilder::new()
///     // A native (host-implemented) verb, run as the caller.
///     .register_native_verb(
///         "feed:candidates",
///         NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")),
///         Arc::new(|ctx: &mut NativeCtx| {
///             let _subject = ctx.subject()?;
///             Ok(b"[]".to_vec())
///         }),
///     )
///     // A custom HTTP route mounted beside `/act` (e.g. WebFinger).
///     .register_route(
///         "GET",
///         "/.well-known/webfinger",
///         Arc::new(|rc: RouteContext| {
///             Ok(RouteResponse::json(format!("{{\"path\":{:?}}}", rc.path).into_bytes()))
///         }),
///     );
///
/// // The host logs every failure once; the embedder only maps it to an exit status.
/// let _status: std::process::ExitCode = match restactd::run(builder) {
///     Ok(()) => std::process::ExitCode::SUCCESS,
///     Err(e) => e.into(),
/// };
/// ```
///
/// # Inherited descriptors
///
/// `run` first marks every descriptor numbered 3 or higher close-on-exec, so a worker, the compile child and the
/// boot probe child do not inherit one. A descriptor the embedder opened without `FD_CLOEXEC` on purpose, for a
/// child of its own to inherit, is re-marked and no longer inherited. If neither `close_range` nor the descriptor
/// directory walk works, `run` refuses to start in every executor mode, because the compile child runs untrusted
/// modules in all of them.
pub fn run(builder: HostBuilder) -> Result<(), BootError> {
    // Idempotent after `main`'s own call (ADR-0177).
    #[cfg(unix)]
    if let Err(e) = restact_cwasm::inherited_fds::mark_inherited_fds_cloexec() {
        return Err(BootError::refused(e.to_string()));
    }
    // The compile child (ADR-0164) is this binary re-executed with the marker: it sets its limits
    // before it reads the module, so nothing else may run first.
    if std::env::var_os(crate::compile_child::CHILD_MARKER).is_some() {
        crate::compile_child::child_main();
    }
    // The confinement boot probe (ADR-0177) is this binary re-executed to apply a plan and report; like the
    // compile child it runs before anything can start a thread.
    if std::env::var_os(crate::confine::PROBE_MARKER).is_some() {
        crate::confine::probe_child_main();
    }
    // A worker dies with the server that spawned it, so none outlives it and writes the store after a new
    // server took the directory (ADR-0125 D1). First thing: the kernel's kill follows the parent from here on,
    // and the worker checks it is still the same parent once its request names it (`worker.rs`).
    if crate::telemetry::is_worker() {
        crate::confine::die_with_parent();
    }
    // Resolve the install layout (release.md 5.1) before anything else, so an executable that is
    // deleted or replaced later cannot flip an installed host to a checkout.
    let _ = install_layout::layout();
    // ADR-0100 D1: install the process's one `tracing` subscriber first
    // thing — before the worker/server split below — so an embedder that
    // never calls `telemetry::init` itself still gets it (and one that
    // already called it gets this call's idempotent no-op), in BOTH the
    // parent and the `RESTACT_WORKER` re-exec'd child (which re-runs this
    // same `run` via its own `main`). A failure is boot-fatal, matching the
    // `secrets.rs` precedent below: print `fatal:` and refuse to start
    // rather than run un-instrumented and un-warned.
    //
    // The returned guard is HELD across both branches below (ADR-0100 C.7a):
    // when this call built the OTLP providers, dropping the guard flushes and
    // shuts them down, capped at 2 s. It is dropped after
    // `rt.block_on(serve(..))` returns, but that placement is belt and braces,
    // not load-bearing: export runs on the SDK's own threads (no tokio feature
    // of the otlp/sdk crates is compiled in) and the shutdown itself runs on
    // its own threads behind a 2 s `recv_timeout`, so dropping it inside
    // `block_on` would be equivalent (plan F6's deadlock is unreachable by
    // construction). What IS load-bearing is dropping it after `run_worker`
    // returns: a worker that ever built an exporter (D2 forbids it) then
    // flushes it and is caught by D2's worker pin instead of hiding the
    // export.
    let telemetry_guard = match crate::telemetry::init(crate::telemetry::TelemetryConfig::from_env()) {
        Ok(guard) => guard,
        Err(e) => {
            eprintln!("fatal: telemetry initialization failed: {e}");
            return Err(BootError::refused(format!("telemetry initialization failed: {e}")));
        }
    };
    // Worker mode (ADR-0019): a `RESTACT_WORKER` child runs a single invocation in
    // isolation and exits, writing only its response to stdout. Fully synchronous (no
    // reactor); it registers the builder's native verbs into its own executor.
    if std::env::var("RESTACT_WORKER").is_ok() {
        let result = run_worker(&builder).map_err(BootError::from);
        if let Err(e) = &result {
            e.log_if_runtime();
        }
        drop(telemetry_guard);
        return result;
    }
    // The build line: the first stdout line of a serving host (ADR-0100 D3 banner). After the
    // worker branch so a worker's stdout carries only its response.
    println!("{}", crate::cli::VERSION_LINE);
    // A multi-thread Tokio runtime (matching the former `#[tokio::main]` default), then
    // the async server body.
    //
    // `serve` leaves the data-directory lock in this slot instead of dropping it: a verb that
    // outlived its request keeps writing on a blocking thread until the runtime is dropped, and
    // the directory must stay locked until then (ADR-0125 D1). The slot is declared BEFORE the
    // runtime so an unwind (a panic in `serve`) drops the runtime first, as the normal path does.
    let mut data_dir_lock = None;
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            let e = BootError::from(e);
            e.log_if_runtime();
            return Err(e);
        }
    };
    let result = rt.block_on(serve(builder, &mut data_dir_lock));
    if let Err(e) = &result {
        e.log_if_runtime();
    }
    drop(rt);
    drop(data_dir_lock);
    // Outside the runtime by choice, not necessity (see the guard comment above).
    // Known cosmetic residual (review C.7b m-5/R2-4, non-blocking, same shape as
    // the pre-existing one for spans): a `spawn_blocking` invocation still running
    // past this point can still emit a `tracing` event after the guard's drop has
    // flushed and shut the log/trace providers down; the SDK then emits its own
    // "Logs/Spans are being emitted even after Shutdown…" WARN via its
    // `otel_warn!` internal-diagnostics macro, which (the `internal-logs` Cargo
    // feature is on) is a plain `tracing::warn!` on the SDK's own crate-named
    // target — it goes through THIS crate's own fmt layer on stderr, same as any
    // other event, and `RESTACT_LOG` can filter it like any other SDK-targeted
    // event; `export_filter` keeps it out of export regardless (ADR-0100 D1's
    // confinement pin is why this comment names neither the target string nor the
    // SDK crate itself — see `telemetry.rs` for both). No record is corrupted and
    // nothing is exported twice — fixing the ordering would need `rt` itself
    // dropped (or joined) before the guard, which is a bigger restructuring than
    // this review round.
    drop(telemetry_guard);
    result
}
