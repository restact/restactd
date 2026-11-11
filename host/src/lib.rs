//! REST:ACT reference host.
//!
//! Management plane:  `POST /v1/modules?verb=<id>&calls=<a,b>` — validate,
//! import-allow-list, content-address, persist, and register an uploaded
//! component (the durable store is selected by `RESTACT_DATA_DIR`; ADR-0016).
//! Invocation plane:  `GET /v1/<path>:<function>` or `POST /v1/<path>:<action>`
//! — resolve the verb up the path hierarchy (with `{id}` patterns), enforce the
//! function/action method taxonomy, and run it under its limits, including
//! composition (`compose.invoke`) with a shared budget.
//!
//! This is the library crate root + server wiring: the [`run`]/[`run_default`]
//! entry points, `run_worker`, the `build_router` route table, and the `handle_v1`
//! dispatcher. The thin `restactd` binary (`main.rs`) just calls [`run_default`];
//! a downstream crate embeds the host by building a [`HostBuilder`] and calling
//! [`run`] (ADR-0052 Phase 3). The HTTP handlers `build_router` dispatches to live in
//! per-concern sibling modules — [`discovery`], [`management`] (upload + verb-property
//! CRUD), [`invoke`] (invocation + async operations), and [`data_plane`] (the
//! bare-object noun) — over the shared [`app_state::AppState`]. The execution backend
//! is behind the [`executors`] `Executor` seam ([`wasm_exec`] is the in-process
//! implementation).
//!
//! ## Embedding surface (ADR-0052 Phase 3)
//!
//! The curated public API for embedders: [`run`]/[`run_default`], [`HostBuilder`]
//! (`.register_native_verb` / `.register_route`), the custom-route types
//! [`RouteContext`]/[`RouteResponse`]/[`RouteHandler`] — including
//! [`RouteContext::mediated_call`], the ADR-0094 mediated outbound call and its
//! [`MediatedRequest`]/[`MediatedResponse`]/[`EgressError`] types — and the re-exports below
//! ([`NativeCtx`], [`NativeVerbSpec`], [`VerbKind`], [`Policy`], [`Principal`], …).
//! Everything else stays crate-private and may churn (0.x).

// ---- the curated embedding surface (ADR-0052 Phase 3) ----------------------
pub use auth::Principal;
pub use egress::{EgressError, EgressMetering, MediatedRequest, MediatedResponse};
pub use policy::{Policy, PropertyDef};
pub use page_token::PageTokenError;
pub use preconditions::{EntityTag, EntityTags, InvalidPrecondition, Preconditions};
pub use store::QueryObject;
pub use wasm_exec::{InvocationError, Limits, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};

pub(crate) use executors::Executor;

mod admin;
mod admin_reown;
mod reown;
mod replay_floor;
mod ancestry_audit;
mod ancestry_guard;
mod strict_json;
mod app_state;
mod auth;
mod bootstrap;
// ADR-0095 amendment §8: the D6 budget plane over the `<b>/state.totals`
// envelope — `resolve_budget`/`reserve`/`reconcile`, the two-writer CAS
// discipline, the fold, and the grid-aligned rollover. Self-contained: wired
// into the `llm` typed-connector call path by `llm.rs`.
mod budget;
mod canonical_json;
// The UTC cron parser for schedules: only its tests call it until the schedule wiring does.
#[allow(dead_code)]
mod cron;
mod verb_schema;
mod checkpoint;
mod compile_cache;
mod coordinator;
mod data_plane;
mod datadir_lock;
mod delegation;
mod provenance;
mod discovery;
// ADR-0094: the mediated outbound call — the `RouteContext::mediated_call`
// surface, connector-record validation, and the D8 boot interlock/config.
mod egress;
mod events;
mod keyfile;
mod executors;
// ADR-0109 D1/D2: delegation grants API (`/v1/tokens/grants`).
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
mod origin_guard;
mod page_token;
mod preconditions;
/// restact#1026: per-principal in-flight wasm cap.
mod principal_inflight;
#[cfg(test)]
mod principal_inflight_http_tests;
#[cfg(test)]
mod idem_claim_tests;
#[cfg(test)]
mod install_layout_tests;
/// restact#976: WASI sleeps and polls end at the verb's wall limit.
#[cfg(test)]
mod wasi_wall_tests;
/// restact#244: one wall-clock deadline per composition tree.
#[cfg(test)]
mod tree_deadline_tests;
/// restact#1217: a hook fired by a write inside a tree is capped by that tree's deadline.
#[cfg(test)]
mod tree_deadline_hook_tests;
#[cfg(test)]
mod wasi_alloc_tests;
#[cfg(test)]
mod wasi_limits_tests;
#[cfg(test)]
mod page_token_tests;
/// restact#815 (ADR-0136 D8 step 1): typed property values in the host.
#[cfg(test)]
mod typed_values_tests;
#[cfg(test)]
mod store_checkpoint_tests;
#[cfg(test)]
mod store_probe_tests;
mod oidc;
mod openapi_doc;
#[cfg(feature = "postgres")]
mod pg;
mod policy;
mod process_exec;
mod quota;
mod registrations;
mod registry;
mod request;
// The `SecretsBackend` trait + file backend (ADR-0087 D1/D2/D4): `put`/`delete`/
// `ping`/`label` are live production callers now (the mediated mount,
// `wasm_exec::data`'s `secret_mount_put`/`secret_mount_delete`, tranche c).
// `meta`/`resolve` stay genuinely uncalled in production — `resolve()` is
// host-internal-only for the future egress ADR's point-of-use resolution (no
// caller exists at this rev, by design), and `meta()` has no caller because the
// mediation reads the reference's OWN persisted metadata (`version`/
// `$create_time`/`$update_time`) rather than round-tripping the backend for it.
// Non-test code is exercised by `secrets::tests` and the D2b conformance suite
// either way.
#[allow(dead_code)]
mod secrets;
#[cfg(test)]
mod test_support;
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
mod site;
mod store;
mod sub_tokens;
mod sync;
mod webhook_replay;
mod webhook_replay_fs;
#[cfg(test)]
mod webhook_replay_tests;
#[doc(hidden)]
pub mod cli;
/// ADR-0100 — the `tracing` foundation. `pub` (unlike its sibling modules
/// above) because `telemetry::init`/`TelemetryConfig` are the embedder API
/// (D1): an embedder that prints its own boot diagnostics before calling
/// [`run`] needs to install the subscriber first.
pub mod telemetry;
mod wasi_limits;
mod wasm_exec;

#[cfg(test)]
mod require_artifact;
#[cfg(test)]
mod bootstrap_allowlist_tests;
#[cfg(test)]
mod grants_tests;
#[cfg(test)]
mod schedule_delete_tests;
#[cfg(test)]
mod grants_exchange_tests;
/// restact#254 Task C1 (ADR-0111 D4): the `paused` lifecycle-hook tests.
#[cfg(test)]
mod paused_hook_tests;
/// restact#307 (ADR-0120 D8): the hook read-gate tests.
#[cfg(test)]
mod hook_read_gate_tests;
/// restact#984: a hook runs the definition its authority was resolved from.
#[cfg(test)]
mod hook_definition_tests;
/// restact#311 (ADR-0120 D1/D3/D4/D5): the in-crate publish-integrity tests.
#[cfg(test)]
mod publish_integrity_tests;
#[cfg(test)]
mod admin_reown_tests;
#[cfg(test)]
mod reown_tests;
#[cfg(test)]
mod replay_floor_tests;
#[cfg(test)]
mod replay_floor_prop_tests;
#[cfg(test)]
mod replay_floor_bus_tests;
#[cfg(test)]
mod multi_node_mem_tests;
#[cfg(test)]
mod anchored_definitions_tests;
#[cfg(test)]
mod same_level_precedence_tests;
#[cfg(test)]
mod delegation_edge_tests;
#[cfg(test)]
mod delegation_stamp_tests;
#[cfg(test)]
mod delegation_advert_tests;
#[cfg(test)]
mod delegation_client_subject_tests;
#[cfg(test)]
mod fault_store_tests;
/// Host faults answer `internal` / `unavailable`.
#[cfg(test)]
mod fault_codes_tests;
/// Request content over a size cap answers `payload-too-large`.
#[cfg(test)]
mod payload_too_large_tests;
/// The egress and llm refusals carry registered codes.
#[cfg(test)]
mod egress_codes_tests;
// restact#612: a write dropped entirely at commit leaves no trace.
#[cfg(test)]
mod dropped_write_tests;
#[cfg(test)]
mod http_tests;
// ADR-0127 phase A: a `null` member in a data-plane PUT removes that property.
#[cfg(test)]
mod put_null_tests;
// ADR-0148: the object ETag covers $owner and $policy (restactd#252).
#[cfg(test)]
mod etag_policy_tests;
// ADR-0127 phase B: object.remove / object.remove-at at the verb tier.
#[cfg(test)]
mod object_remove_tests;
// `@`-prefixed property names are reserved everywhere, as `$` names are.
#[cfg(test)]
mod reserved_at_tests;
#[cfg(test)]
mod transport_guard_tests;
#[cfg(test)]
mod origin_guard_tests;
#[cfg(test)]
mod ownership_tests;
// restact#622: a JSON request body with a repeated member name is refused 400.
#[cfg(test)]
mod ijson_tests;
#[cfg(test)]
mod ancestry_guard_tests;
#[cfg(test)]
mod secret_slot_path_tests;
// restact#1017: a data-plane PUT that creates answers 201, a replace 204.
#[cfg(test)]
mod put_create_tests;
#[cfg(test)]
mod cron_tests;
#[cfg(test)]
mod dot_segment_tests;
/// The object path cap (1024 bytes) on every route and store.
#[cfg(test)]
mod path_cap_tests;
/// restactd#863: U+0000 is refused on every write surface, on every store.
#[cfg(test)]
mod nul_refusal_tests;
/// restactd#937: a U+0000 in a read-side parameter answers like Mem and Fs on every store.
#[cfg(test)]
mod nul_937_tests;
/// restactd#737: native, Wasm, facet, executor and discovery cells for `verb-not-deployed`
/// (the JavaScript and Python cells are a child of `delegation_stamp_tests`).
#[cfg(test)]
mod verb_not_deployed_host_tests;
/// restact#391: the per-owner object-count cap, end to end over the host's write sites.
#[cfg(test)]
mod object_count_tests;
/// restactd#183: the per-owner storage residency quota at the data plane and the embedding API.
#[cfg(test)]
mod storage_quota_tests;
/// restactd#722: reclaiming data blobs that no object references any more (store level).
#[cfg(test)]
mod blob_gc_tests;
/// restactd#988: the per-owner deployed-verb cap (`RESTACT_QUOTA_VERBS`), over every creation entry.
#[cfg(test)]
mod verb_quota_tests;
#[cfg(test)]
mod source_validate_budget_tests;
#[cfg(test)]
mod sec_principal_tests;
#[cfg(test)]
mod reserved_external_subject_tests;
// restact#419 / #199: custom-route credential refusal and the /v1 shadowing refusal.
#[cfg(test)]
mod custom_route_credential_tests;
// #1092: the split core's host rules (Read-Set gating, delegated aud refusal, on[A-Z] hook
// names, `?input=`). Written FIRST (TDD).
#[cfg(test)]
mod core_rules_1092_tests;
// #1153: an unrecognised deploy parameter is refused 400 invalid-input.
#[cfg(test)]
mod strict_deploy_params_1153_tests;

// The HTTP-verb switches, the ceiling, the deployment record and the deploy parameters.
#[cfg(test)]
mod http_verb_deploy_tests;

// The stamped `requires`, the off switch and the boot lines.
#[cfg(test)]
mod http_verb_off_switch_tests;

// #1159: the `requires` deploy parameter and the `requiresFeatures` descriptor member.
#[cfg(test)]
mod requires_features_1159_tests;
#[cfg(test)]
mod requires_invoke_paths_tests;
// ADR-0119 D1-D6: the verified compile cache (in-process). Compile-red until
// `compile_cache` and the `restact-cwasm` crate exist.
#[cfg(test)]
mod compile_cache_tests;
// The secrets-mount DELETE is one critical section (restact#584).
#[cfg(test)]
mod secret_mount_lock_tests;
/// restact#571: the index load reads each distinct blob at most once.
#[cfg(test)]
mod blob_read_tests;
/// restact#227: uploaded verbs write binary object values (`set-bytes` / `set-bytes-at`).
#[cfg(test)]
mod blob_write_tests;
/// restactd#1099 (ADR-0157): binary writes publish lifecycle events and fire hooks.
#[cfg(test)]
mod binary_reaction_tests;
#[cfg(test)]
mod link_at_deploy_tests;
/// restact#204: create-only and verb policy writes across two PostgreSQL nodes.
#[cfg(test)]
mod verb_section_pg_tests;
#[cfg(test)]
mod wasm_threads_tests;
/// restact#986: the memory cap bounds the invocation's total, not each memory.
#[cfg(test)]
mod invocation_memory_tests;
/// A guest wasm stack overflow is a resource-limit problem, not `500 trap`.
#[cfg(test)]
mod stack_overflow_tests;
/// A damaged object index under process isolation: the worker still opens.
#[cfg(test)]
mod worker_damaged_index_tests;
/// restact#626: a stored verb that no longer links answers 500 `verb-unlinkable`.
#[cfg(test)]
mod verb_unlinkable_tests;

/// ADR-0100 B.5 — the span-tree / facade / exfiltration-battery tests.
/// A SIBLING of `http_tests`, not
/// a submodule of it, so it reuses that module's `pub(crate)` state builders
/// (`fresh_state`, `mk_state`, `with_egress`, `with_secrets`,
/// `fresh_state_egress_configured`) the same way `mcp_facet`'s own tests do
/// — see `http_tests.rs`'s doc comments on those functions. `allow(dead_code)`
/// at the module boundary (not inside the pinned file itself, which this
/// task's brief holds unedited): `get_as` is request-plumbing this RED-pinned
/// harness ships ahead of every test that will need a bearer-authenticated
/// GET, not dead scaffolding to trim.
#[cfg(test)]
#[allow(dead_code)]
mod spans_tests;

use anyhow::Context;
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
use coordinator::{
    wants_cross_process_locks, Coordinator, FileLockCoordinator, InProcessCoordinator,
};
use events::EventTransport;
use policy::ObjectBinding;
use quota::Quotas;
use registry::VerbInfo;
use shared_state::{InProcessSharedState, SharedState};
use store::{FsStore, MemStore, Store};
use wasm_exec::{
    is_addressable_object_path, path_cap_detail, MAX_OBJECT_PATH_BYTES, DeployError, DeployOptions, InvokeError, WasmtimeExecutor,
};
// `Principal`, `Executor`, `Policy`, `Limits`, `VerbKind` reach this module via the
// public re-exports near the top (the embedding surface) — not re-imported here.

use bootstrap::bootstrap_all;
use http_util::{
    empty_response, etag_response, invoke_error_parts, invoke_error_to_problem, json_response,
    not_allowed, octet_response, options_response, problem, problem_value,
};
use site::healthz;

// The HTTP handlers now live in the per-concern modules below; `build_router`
// and the `handle_v1` dispatcher reference them by name.
use app_state::AppState;
use data_plane::{data_plane_op, meta_op, options_data_plane};
use discovery::discovery;
use invoke::{
    cancel_operation, get_operation, invoke_action, invoke_op, run_wasm_blocking, start_async,
};
use management::{options_for, property_op, upload_module, with_allow_on_405};
use object_list::list_objects_op;

// Re-exported at the crate root so the in-crate HTTP tests reach them as
// `crate::…`, and so these test-/module-only items don't read as unused imports
// in a non-test build.
#[cfg(test)]
pub(crate) use invoke::operation_json;
#[cfg(test)]
pub(crate) use management::parse_kind;
#[cfg(test)]
pub(crate) use shared_state::OperationView;

/// Version of the x-restact extension this host targets.
const EXT_VERSION: &str = "0.1.0";

const MAX_MODULE_BYTES: usize = 10 * 1024 * 1024;

/// Representative fuel cost debited to a tenant per accepted deploy (wasm or source),
/// so the validate/compile work + durable storage on the upload path is metered
/// against the per-tenant quota (security-F1 / MOD-D1). This is the FLOOR: an accepted
/// source deploy debits the larger of this and the fuel its validation actually consumed
/// (up to 1.44G for a 256 KiB source, ADR-0123). The same charge applies to a request
/// that ran validation and was then refused (restact#541).
const DEPLOY_FUEL: u64 = 50_000_000;

/// Spawns ALL of this node's PostgreSQL LISTEN loops once the `EventBus`, `Executor`,
/// and `RegState` exist (ADR-0050): cross-node event fan-out, deployment-registry
/// propagation, and registration (schedule/subscription) reconcile. One boxed closure
/// (it captures the PG transport once) so backend selection stays a single value, not
/// three parallel spawn handles + Arc clones (review M-F).
type ListenerSpawner =
    Box<dyn FnOnce(Arc<events::EventBus>, Arc<dyn Executor>, Arc<registrations::RegState>) + Send>;

/// The selected backends (ADR-0050): they must all AGREE on the same store, so one
/// function picks them together.
struct Backends {
    store: Arc<dyn Store>,
    coordinator: Arc<dyn Coordinator>,
    shared: Arc<dyn SharedState>,
    quotas: Arc<Quotas>,
    /// Cross-node event transport (ADR-0050): `Some` on PostgreSQL (set on the
    /// `EventBus`); `None` in-process (local-only bus).
    event_transport: Option<Arc<dyn EventTransport>>,
    /// Spawns this node's PostgreSQL LISTEN loops (events + deployment + registration)
    /// once the bus / executor / RegState exist — PostgreSQL only, invoked once after
    /// backend selection + bootstrap.
    listeners: Option<ListenerSpawner>,
    /// The one-server-per-directory lock (restact#508, ADR-0125 D1); held for the process's
    /// life, `None` unless the store is a locked filesystem directory.
    data_dir_lock: Option<Arc<datadir_lock::DataDirLock>>,
}

/// The refusal for `RESTACT_DATABASE_URL` on a binary built without the `postgres` feature
/// (restact#477), without its `fatal: ` prefix. The server's boot and `restactd checkpoint` and
/// `restore` all word it this way.
pub(crate) const NO_POSTGRES_MESSAGE: &str = "RESTACT_DATABASE_URL is set but this binary was built without the `postgres` feature; use the `restactd-full` download or the `-full` image, or build with `--features postgres`, or unset RESTACT_DATABASE_URL";

/// Where snapshots go: `RESTACT_CHECKPOINT_DIR`, else `<data-dir>/snapshots` (an in-memory store
/// dumps under the temp dir, diagnostics only). The server and `restactd checkpoint` share it.
pub(crate) fn checkpoint_dir_setting(data_dir: Option<&str>) -> std::path::PathBuf {
    env_opt("RESTACT_CHECKPOINT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| match data_dir {
            Some(dir) => std::path::Path::new(dir).join("snapshots"),
            None => std::env::temp_dir().join("restact-snapshots"),
        })
}

/// Select the durable store + the matching coordinator / shared-state / quota ledger
/// (ADR-0016, ADR-0050): a PostgreSQL URL → the shared, active-active-capable PG
/// backends over one `PgBackend` (requires the `postgres` feature; a binary built
/// without it refuses to start, restact#477); else a data dir → durable filesystem; else
/// in-memory (ephemeral); both with the single-node in-process backends. A bad DB URL is
/// fatal — silently falling back to a per-node store would split a cluster's state. A data dir that fails to
/// open (unwritable, or — ADR-0100's F-2 amendment, 2026-09-24 — a corrupt manifest) is
/// ALSO fatal, for the same reason: an operator who configured `RESTACT_DATA_DIR`
/// asked for durability, and falling back to `MemStore` would silently lose every
/// write at the next restart. An UNSET data dir keeps meaning ephemeral in-memory —
/// that path is unchanged.
fn open_backends(pg_url: Option<&str>, data_dir: Option<&str>, object_cap: Option<u64>, storage_cap: Option<u64>) -> Backends {
    #[cfg(feature = "postgres")]
    if let Some(url) = pg_url {
        if let Err(e) = pg::resync_interval() {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
        match pg::connect_with_caps(url, object_cap, storage_cap) {
            Ok(b) => {
                println!("store: postgresql (durable, active-active capable)");
                let transport = b.event_transport; // Arc<PgEventTransport>
                let transport_dyn: Arc<dyn EventTransport> = transport.clone();
                return Backends {
                    store: b.store,
                    coordinator: b.coordinator,
                    shared: b.shared,
                    quotas: b.quotas,
                    event_transport: Some(transport_dyn),
                    listeners: Some(Box::new(move |bus, exec, regs| {
                        transport.spawn_listener(bus);
                        transport.spawn_deployment_listener(exec);
                        transport.spawn_registration_listener(regs);
                    })),
                    data_dir_lock: None,
                };
            }
            Err(e) => {
                tracing::error!(
                    target: telemetry::facade::TARGET_BOOT,
                    "fatal: cannot connect to RESTACT_DATABASE_URL: {e}"
                );
                std::process::exit(1);
            }
        }
    }
    #[cfg(not(feature = "postgres"))]
    if pg_url.is_some() {
        tracing::error!(
            target: telemetry::facade::TARGET_BOOT,
            "fatal: {NO_POSTGRES_MESSAGE}"
        );
        std::process::exit(1);
    }
    // Whether the durable store really IS an `FsStore` over `data_dir`. Only that case
    // can want cross-process locks: a fallback to `MemStore` shares nothing between
    // processes, so there would be nothing for a file lock to protect.
    let mut fs_dir: Option<&str> = None;
    // Decided once, from the parsed environment, and handed to the data-directory lock and the
    // coordinator alike, so the two cannot disagree about process isolation.
    let cross_process = env_wants_cross_process_locks(data_dir);
    let data_dir_lock = data_dir.and_then(|dir| lock_data_dir(dir, cross_process));
    let store: Arc<dyn Store> = match data_dir {
        Some(dir) => match FsStore::open_with_caps(dir, object_cap, storage_cap) {
            Ok(s) => {
                println!("store: filesystem (durable) at {dir}");
                fs_dir = Some(dir);
                // The counts are derived: a crash or a killed worker can leave one too high, and
                // the file may be absent or stale (a restored checkpoint). Rebuild them from the
                // rows now, while the data-directory lock is held and before anything is served
                // or bootstrapped. Workers and the offline commands never recount.
                //
                // The blob reference counts and code flags are derived the same way and are rebuilt in
                // the same pass over the rows. The unreferenced blobs are deleted later, once the
                // bootstrap has registered the runners.
                if let Err(e) = s.rebuild_derived_state() {
                    fatal_cannot_open_data_dir(dir, &format_args!("cannot recount the object tally: {e}"));
                }
                Arc::new(s)
            }
            Err(e) => {
                fatal_cannot_open_data_dir(dir, &e);
            }
        },
        None => {
            println!("store: in-memory (ephemeral); set RESTACT_DATA_DIR to persist");
            Arc::new(MemStore::with_caps(object_cap, storage_cap))
        }
    };
    let coordinator = select_fs_coordinator(fs_dir, cross_process, false, store.clone());
    // The replay guard's store follows the store type: a file under the data directory on a filesystem
    // store, memory otherwise (ADR-0161 D21). A bad cap refuses boot.
    let replay_cfg = match webhook_replay::ReplayConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    let clock = Arc::new(webhook_replay::SystemClock);
    let shared: Arc<dyn SharedState> = match fs_dir {
        Some(dir) => match InProcessSharedState::with_replay_fs(std::path::Path::new(dir), replay_cfg, clock) {
            Ok(s) => Arc::new(s),
            Err(e) => fatal_cannot_open_data_dir(dir, &format_args!("cannot open the webhook replay log: {e}")),
        },
        None => Arc::new(InProcessSharedState::with_replay(replay_cfg, clock)),
    };
    let quotas = Arc::new(Quotas::from_env());
    Backends {
        store,
        coordinator,
        shared,
        quotas,
        event_transport: None,
        listeners: None,
        data_dir_lock,
    }
}

/// The fatal pair for a data directory that cannot be opened (ADR-0100's F-2 amendment). Used
/// for the store's own open and for the lock file's.
fn fatal_cannot_open_data_dir(dir: &str, e: &dyn std::fmt::Display) -> ! {
    // ADR-0100's F-2 amendment (2026-09-24, orchestrator): an operator who set
    // RESTACT_DATA_DIR asked for durability -- silently (or loudly)
    // falling back to an ephemeral MemStore would lose every write at
    // the next restart, which is data loss disguised as a working
    // server. FATAL for ANY FsStore::open failure (an unwritable dir, a
    // corrupt format.json, or a corrupt deployments.json/
    // registrations.json), matching the bad-RESTACT_DATABASE_URL
    // precedent above and the lock-establishment fatal pair below.
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "fatal: cannot open RESTACT_DATA_DIR={dir}: {e}"
    );
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "       RESTACT_DATA_DIR asks for a durable store; falling back to an ephemeral in-memory store would silently lose every write at the next restart. Refusing to start rather than run without the durability that was configured; fix the directory's permissions -- a corrupt manifest's own remediation is in the line above -- then restart."
    );
    std::process::exit(1);
}

/// Take the one-server-per-directory lock before the store opens (restact#508, ADR-0125 D1).
/// A lock file that cannot be opened is the same fatal as an unopenable data directory, and a
/// directory another process holds is fatal. The lock comes before the restore-marker check, so a
/// live restore reports "in use"; a marker found under the lock is an interrupted restore. Only a
/// filesystem that cannot lock warns, and under process isolation (`cross_process`) the
/// coordinator's probe then refuses the same filesystem. Under process isolation a non-directory
/// standing in `locks` exits through the coordinator's own fatal pair; any other failure to create
/// it is the cannot-open pair. Parent-only: a worker
/// never calls this and inherits the descriptor instead.
fn lock_data_dir(dir: &str, cross_process: bool) -> Option<Arc<datadir_lock::DataDirLock>> {
    let path = std::path::Path::new(dir);
    let held = match datadir_lock::acquire_server(path, &datadir_lock::FlockProbe) {
        Ok(datadir_lock::ServerLock::Held(lock)) => Some(lock),
        Ok(datadir_lock::ServerLock::Unlocked { warning }) => {
            tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: {warning}");
            None
        }
        // Under process isolation a `locks` directory that cannot be created is the
        // coordinator's own fatal, in its own words (ADR-0072).
        // Only a non-directory standing in `locks` goes there; any other failure (a permissions
        // problem) gets the cannot-open pair and its advice, in both modes.
        Err(datadir_lock::ServerRefusal::LocksDir(e))
            if cross_process
                && matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory
                ) =>
        {
            let locks = path.join(coordinator::LOCK_SUBDIR);
            fatal_cross_process_locks(&coordinator::locks_dir_error(&locks, &e))
        }
        Err(
            datadir_lock::ServerRefusal::LocksDir(e) | datadir_lock::ServerRefusal::Open(e),
        ) => fatal_cannot_open_data_dir(dir, &e),
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    if datadir_lock::restore_marker_present(path) {
        tracing::error!(
            target: telemetry::facade::TARGET_BOOT,
            "fatal: data directory {} holds {}, an interrupted restore; finish or roll it back with `restactd restore --from {}` before starting the server",
            datadir_lock::one_line(&path.display().to_string()),
            datadir_lock::RESTORE_MARKER,
            datadir_lock::interrupted_restore_source(path)
        );
        std::process::exit(1);
    }
    let lock = held?;
    if cross_process {
        lock.inherit_across_exec();
    }
    Some(Arc::new(lock))
}

/// Whether this process coordinates object writes with other processes over `data_dir`, read
/// from `RESTACT_ISOLATION` and `RESTACT_WORKER` (see [`wants_cross_process_locks`]).
fn env_wants_cross_process_locks(data_dir: Option<&str>) -> bool {
    let isolation = std::env::var("RESTACT_ISOLATION").ok();
    let worker = std::env::var("RESTACT_WORKER").ok();
    wants_cross_process_locks(isolation.as_deref(), worker.as_deref(), data_dir)
}

/// The fatal pair for cross-process object-write locks that cannot be established (ADR-0072).
fn fatal_cross_process_locks(e: &dyn std::fmt::Display) -> ! {
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "fatal: cannot establish cross-process object-write locks: {e}"
    );
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "       RESTACT_ISOLATION=process runs each verb in a separate process, so object-write atomicity — including the advertised `atomic-conditional` / `object-cas` guarantees and the integrity of `$policy`, which degrades OPEN when its state file is torn — depends on these locks. Refusing to start rather than corrupt object state; unset RESTACT_ISOLATION, or use RESTACT_DATABASE_URL, to run without them."
    );
    std::process::exit(1);
}

/// The fatal pair for a missing or invalid `locks/stripe.key` under process isolation; the
/// remedy is the file's, not the isolation setting (ADR-0072).
fn fatal_stripe_seed(e: &dyn std::fmt::Display) -> ! {
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "fatal: cross-process object-write locks need their stripe seed: {e}"
    );
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "       The lock-stripe seed must be a 32-byte regular file owned by the server's user with an owner-only mode; a worker never creates it. Fix its mode or owner, or delete it while no restactd process on the data directory is running, and the next boot creates a new one."
    );
    std::process::exit(1);
}

/// Pick the coordinator for a **filesystem** (or in-memory) deployment: the cross-process
/// [`FileLockCoordinator`] when this process shares object writes with other processes
/// over `fs_dir`, else today's [`InProcessCoordinator`], byte-identical (ADR-0072).
///
/// Both selection sites call this — `open_backends` (the parent) and
/// `build_worker_executor` (the isolation worker) — so the two cannot disagree about which
/// locks are in force. That symmetry is the whole point: `process_exec.rs` strips
/// `RESTACT_ISOLATION` from the worker's environment, so keying only on that variable
/// would put the parent on file locks and every worker on process-local ones — i.e. no
/// shared lock at all, with no symptom until data is lost.
///
/// **A failure to establish the locks is FATAL**, matching the posture `open_backends`
/// already takes for a bad `RESTACT_DATABASE_URL` ("silently falling back to a per-node
/// store would split a cluster's state"). Withdrawing the `atomic-conditional` /
/// `object-cas` discovery tokens instead was considered and rejected: it fixes the
/// sentence, not the corruption; a worker serves no discovery, so it could not withdraw
/// anything and would run silently unlocked; and discovery is cached, so a mid-life
/// degradation is uncommunicable. See ADR-0072.
///
/// The PostgreSQL backend never reaches here (`open_backends` returns on that branch, and
/// `pg_advisory_lock` already spans processes and nodes). Diagnostics go to **stderr**:
/// this runs on the `RESTACT_WORKER` path too, where stdout carries only the response.
fn select_fs_coordinator(
    fs_dir: Option<&str>,
    wanted: bool,
    is_worker: bool,
    store: Arc<dyn Store>,
) -> Arc<dyn Coordinator> {
    match (wanted, fs_dir) {
        (true, Some(dir)) => {
            let path = std::path::Path::new(dir);
            // The worker only loads the server's stripe seed; the server creates it, at boot,
            // before any worker can be spawned.
            let opened = if is_worker {
                FileLockCoordinator::open_worker(path, store.clone())
            } else {
                FileLockCoordinator::open_server(path, store.clone())
            };
            match opened {
                Ok(c) => {
                    tracing::info!(
                        target: telemetry::facade::TARGET_BOOT,
                        "coordinator: cross-process advisory locks at {dir}/locks (process isolation over a filesystem store)"
                    );
                    Arc::new(c)
                }
                Err(e) if coordinator::is_seed_error(&e) => fatal_stripe_seed(&e),
                Err(e) => fatal_cross_process_locks(&e),
            }
        }
        _ => Arc::new(InProcessCoordinator::new(store)),
    }
}

/// A safe read/query/invoke view of the execution backend for a custom route handler
/// (ADR-0052 Phase 2). Deliberately a NARROW facade: it surfaces the principal-gated
/// data-plane + query + verb-invocation methods, and **not** the `Executor`
/// control-plane methods (`reset`/`remove`/`set_policy`/`replace_code`/…) the `/v1` HTTP
/// plane gates — so a custom route can't reach them by construction (review Sec-M1). Every
/// method takes an explicit `&Principal`: there is no ambient authority, and the handler
/// resolves identity itself (e.g. from a verified HTTP signature, or `Principal::anonymous`
/// for a public read). The in-flight slot is billed to the request's caller; the call and
/// fuel quotas are billed to the `&Principal` a method is given; stored blob bytes are charged by
/// the store to the row's `$owner` (ADR-0152). To charge
/// the request's caller, pass [`RouteContext::caller`].
#[derive(Clone)]
pub struct RouteExecutor {
    inner: Arc<dyn Executor>,
    // The in-flight limiters every guest-running method takes, so an embedder route is bounded
    // like a built-in one.
    state: Arc<AppState>,
    // The request's own principal, which the per-principal slot is billed to (ADR-0144 D1);
    // the `principal` a method takes is only the authority the work runs as.
    requester: Principal,
}

/// An embedder's error: the code and detail the HTTP plane answers with, not the sub-verb
/// wording a composing guest sees.
fn route_error(e: wasm_exec::InvokeError) -> InvocationError {
    let (_, code, message) = http_util::invoke_error_parts(e);
    InvocationError { code, message }
}

/// The data plane's `invalid-input` for a path no client can address.
fn check_addressable(path: &str) -> Result<(), InvocationError> {
    if is_addressable_object_path(path) {
        Ok(())
    } else {
        Err(InvocationError {
            code: "invalid-input".into(),
            message: if path.len() > MAX_OBJECT_PATH_BYTES {
                path_cap_detail()
            } else {
                "object path is empty or uses the reserved '@' namespace".into()
            },
        })
    }
}

impl RouteExecutor {
    pub(crate) fn new(state: &Arc<AppState>, requester: Principal) -> Self {
        Self { inner: state.exec.clone(), state: state.clone(), requester }
    }

    /// The bounds a built-in request holds while guest code runs (ADR-0144 D1, D6): the
    /// requester's slot, then the global permit, waited for up to 5 s like source validation.
    /// The wait happens only on a multi-thread runtime (production, and where custom routes run on
    /// the blocking pool); otherwise the permit is taken without waiting.
    fn admit(&self) -> Result<(Option<principal_inflight::Slot>, invoke::InflightPermit), InvocationError> {
        let slot = self.state.principal_inflight.try_slot(&self.state, &self.requester).map_err(|()| InvocationError {
            code: "quota".into(),
            message: principal_inflight::QUOTA_DETAIL.into(),
        })?;
        let limiter = &self.state.wasm_limiter;
        let mut permit = invoke::try_acquire_wasm_permit(limiter);
        if permit.is_none() {
            // Custom routes run on the blocking pool under a multi-thread runtime, where
            // `block_in_place` allows the wait; any other runtime gets the no-wait answer.
            if let Ok(h) = tokio::runtime::Handle::try_current() {
                if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                    let wait = std::time::Duration::from_secs(5);
                    permit = tokio::task::block_in_place(|| h.block_on(invoke::acquire_wasm_permit(limiter, Some(wait))));
                }
            }
        }
        match permit {
            Some(p) => Ok((slot, p)),
            None => Err(InvocationError {
                code: "unavailable".into(),
                message: http_util::WASM_SATURATED_DETAIL.into(),
            }),
        }
    }
    /// Read an object's representation — the caller-readable properties, ACL-gated.
    pub fn object_get(
        &self,
        path: &str,
        principal: &Principal,
    ) -> Option<crate::store::Attrs> {
        self.inner.object_get(path, principal)
    }
    /// Merge properties into an object's data, ACL/`final`-gated. `principal` pays one call
    /// against its `RESTACT_QUOTA_CALLS`, as a data-plane JSON `PUT` does; a refused write is not
    /// charged. Values must be strings until typed values land (ADR-0136 D8 step 1); any other JSON type is refused `invalid-input`.
    pub fn object_put(
        &self,
        path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
    ) -> Result<bool, InvocationError> {
        check_addressable(path)?;
        // A write can fire a lifecycle hook, which is guest code.
        let _admitted = self.admit()?;
        // The passed principal pays the call quota, as on the data plane.
        let tenant = principal.label();
        if let Some(hit) = self.inner.quota_exceeded(tenant) {
            return Err(route_error(wasm_exec::InvokeError::Quota(hit)));
        }
        // Host-side embedding seam (RouteExecutor): unconditional writes only —
        // conditional `If-Match` is a client/data-plane concern (ADR-0061).
        let created = self.inner.object_put(path, principal, incoming, None).map_err(route_error)?;
        self.inner.quota_debit(tenant, 0);
        Ok(created)
    }
    /// Read an object's binary value `(content_type, bytes)`, ACL-gated.
    /// A store fault (`unavailable`) or a dangling or corrupt `$blob` reference (`internal`) is an
    /// `Err`; an absent or unreadable object is `Ok(None)`.
    pub fn object_get_blob(
        &self,
        path: &str,
        principal: &Principal,
    ) -> Result<Option<(String, Vec<u8>)>, InvocationError> {
        self.inner.object_get_blob_checked(path, principal).map_err(route_error)
    }
    /// Store an object's binary value (content-addressed blob + `$blob` ref), ACL-gated.
    /// `principal` pays one call; the stored bytes are charged to the row's `$owner` against
    /// `RESTACT_QUOTA_STORAGE_BYTES` (ADR-0152), as a data-plane blob `PUT` does. An over-cap write
    /// is refused `quota` and stores nothing.
    /// A non-empty `content_type` that is not exactly one media type (a comma list, no slash,
    /// inner whitespace) or holds a control character is refused `invalid-input`; an empty one
    /// is stored as `application/octet-stream`.
    pub fn object_put_blob(
        &self,
        path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<bool, InvocationError> {
        check_addressable(path)?;
        let _admitted = self.admit()?;
        // The same call pre-check as the data plane's blob PUT, billed to the passed principal; the
        // store charges the bytes to the row's owner. A request origin carries no creation exemption.
        let tenant = principal.label();
        if let Some(hit) = data_plane::blob_put_quota_hit(&*self.inner, tenant) {
            return Err(route_error(wasm_exec::InvokeError::Quota(hit)));
        }
        let created = self
            .inner
            .object_put_blob_origin(path, principal, content_type, bytes, None, crate::ancestry_guard::CreateOrigin::REQUEST)
            .map_err(route_error)?;
        self.inner.quota_debit(tenant, 0);
        Ok(created)
    }
    /// An ordered, prefix-scoped, ACL-filtered object query (the Collections primitive).
    #[allow(clippy::too_many_arguments)]
    pub fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError> {
        self.inner
            .query_objects(prefix, order_by, descending, predicate, limit, token, principal)
    }
    /// Invoke a verb (function/action) by route, AS `principal`; returns its output bytes.
    /// The route takes no leading slash (`"things/x:verb"`).
    /// Bounded like a built-in invocation (ADR-0144): the requester at its slot cap is refused
    /// `quota` at once; a host with no free permit after 5 s is refused `unavailable`. Map them
    /// to 429 and 503, each with `Retry-After`. Object writes are bounded the same way.
    pub fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvocationError> {
        let _admitted = self.admit()?;
        self.inner.invoke(route, required, principal, input).map_err(route_error)
    }
    /// The resolved verb's kind (function/action), or `None` if no verb resolves.
    pub fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        self.inner.resolve_kind(route)
    }
}

/// The request a custom route handler sees (ADR-0052 Phase 2). A minimal,
/// axum-free view so an embedding crate's handler stays decoupled from the HTTP
/// framework: the method/path/query/headers/body plus a narrowed [`RouteExecutor`]
/// handle (so the route can read the data plane, query, or invoke verbs — but not reach
/// the control plane). The host authenticates the request first: a presented
/// credential that fails verification is answered `401` before the handler runs, and a request
/// with none runs as anonymous. Beyond that, auth is the handler's own concern (a federation
/// route verifies its HTTP signatures). **The one exception is
/// [`RouteContext::mediated_call`]** (ADR-0094): it resolves the principal ITSELF from
/// the headers below, through the host's identity chain, and takes no `Principal` — a
/// handler that could name one could spend any principal's credential.
/// `#[non_exhaustive]` — part of the 0.x embedding surface.
#[non_exhaustive]
pub struct RouteContext {
    /// The narrowed execution backend (read/query/invoke; see [`RouteExecutor`]).
    pub exec: RouteExecutor,
    /// The host's own shared state — PRIVATE, host-populated, and unreachable
    /// from an embedder (the struct is `#[non_exhaustive]` and has no
    /// constructor, so no downstream crate can build a `RouteContext` at all).
    /// [`RouteContext::mediated_call`] (ADR-0094) reaches the egress
    /// configuration through it.
    pub(crate) state: Arc<AppState>,
    /// The principal the host's identity chain resolved for THIS inbound
    /// request, before the handler ran (ADR-0094 A1). **`pub(crate)`, and it
    /// must stay that way**: `headers` below is `pub` and this context is handed
    /// to the handler BY VALUE, so a handler can append a trusted-identity
    /// header or swap the bearer at will — a `mediated_call` that re-derived its
    /// principal from `self.headers` would run as whoever the handler named,
    /// which is exactly the "any native route can spend any principal's
    /// credential" hole A1 exists to close. Resolved once, in
    /// `custom_route_handler`, from the REQUEST's own `parts.headers`; anonymous
    /// when the request carried no credential (a credential that fails
    /// verification is answered `401` before the handler runs).
    pub(crate) principal: Principal,
    /// The request method (`GET`/`POST`/…).
    pub method: String,
    /// The matched request path (e.g. `/.well-known/webfinger`).
    pub path: String,
    /// The raw query string after `?` (empty when absent).
    pub query: String,
    /// Request headers, names lowercased.
    pub headers: Vec<(String, String)>,
    /// The request body bytes (empty for a bodyless GET).
    pub body: Vec<u8>,
}

impl RouteContext {
    /// The caller the host verified for this request: anonymous when no credential was presented
    /// (a failing one never reaches the handler). Pass it to `RouteExecutor` to run, and be
    /// charged, as the request's caller.
    pub fn caller(&self) -> &Principal {
        &self.principal
    }
    /// A request header by (case-insensitive) name.
    pub fn header(&self, name: &str) -> Option<&str> {
        let n = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_str())
    }
}

/// A custom route handler's response (ADR-0052 Phase 2). `#[non_exhaustive]` — build it
/// with [`RouteResponse::ok`]/`json`/`status` + `with_header` rather than a struct literal
/// so the 0.x embedding surface can grow additively.
#[non_exhaustive]
pub struct RouteResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    /// Extra response headers beyond `Content-Type`.
    pub headers: Vec<(String, String)>,
}

impl RouteResponse {
    /// A `200 OK` with an explicit content type.
    pub fn ok(content_type: impl Into<String>, body: Vec<u8>) -> Self {
        Self { status: 200, content_type: content_type.into(), body, headers: Vec::new() }
    }
    /// A `200 OK` JSON response.
    pub fn json(body: Vec<u8>) -> Self {
        Self::ok("application/json", body)
    }
    /// A bare status with a plain-text body.
    pub fn status(status: u16, msg: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".to_string(),
            body: msg.into().into_bytes(),
            headers: Vec::new(),
        }
    }
    /// Set the status on an already-built response (builder style) — used by
    /// the ADR-0094 demo route to answer with the refusal's own status while
    /// keeping a JSON body.
    ///
    /// `pub(crate)`, not `pub` (M4, fix round 2): nothing outside this crate
    /// needs it today — `configure_host`, its one caller, is in the same
    /// crate — and a demo-named method is not a shape to freeze into the
    /// permanent embedder-facing API on the strength of one internal use.
    pub(crate) fn with_status_for_demo(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    /// Add a response header (builder style).
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// A handler error → an RFC 9457 problem response (ADR-0052 Phase 2). Lets a handler use
/// `?` for failures (a bad signature, a missing resource) and get a uniform
/// `application/problem+json` body instead of hand-building each error response.
#[non_exhaustive]
pub struct RouteError {
    pub status: u16,
    pub detail: String,
}

impl RouteError {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self { status, detail: detail.into() }
    }
}

/// A custom route handler: a synchronous function over a [`RouteContext`] returning a
/// [`RouteResponse`] or a [`RouteError`] (mapped to RFC 9457). It runs on the blocking
/// pool, so it may block (e.g. `NativeCtx::block_on` outbound HTTP) without starving the
/// async reactor.
pub type RouteHandler =
    Arc<dyn Fn(RouteContext) -> Result<RouteResponse, RouteError> + Send + Sync>;

/// One registered custom route (method + path + handler).
#[derive(Clone)]
struct RouteSpec {
    method: Method,
    path: String,
    handler: RouteHandler,
}

/// Collects host EXTENSIONS to register before serving — the embedding seam
/// (ADR-0052). Native (host-implemented) verbs are applied to the executor in BOTH the
/// parent and each isolation worker (every process calls `configure_host`), so they
/// resolve identically everywhere. Custom HTTP routes (non-`/v1`, e.g. WebFinger /
/// ActivityPub surfaces) are mounted only in the parent's router. A downstream binary
/// that embeds the host swaps in its own builder. `Clone` is cheap — the handlers are
/// `Arc`s — and lets the isolation worker re-apply the same native verbs.
#[derive(Default, Clone)]
pub struct HostBuilder {
    native_verbs: Vec<(String, wasm_exec::NativeVerbSpec, wasm_exec::NativeHandler)>,
    routes: Vec<RouteSpec>,
    /// Paths `register_route` refused (at or under `/v1`); `serve()` stops on any.
    rejected_routes: Vec<String>,
    // ADR-0106 D1: `#[derive(Default)]` gives `false` — no built-in site — which is
    // the correct default under the ruling. `with_builtin_site()` below flips it;
    // `build_router_with` (below) merges the site block + `repo_doc` fallback only
    // when it's set, and `serve()` reads it via `builtin_site()` before building the
    // router.
    builtin_site: bool,
    // Subject prefixes the embedder reserves against external identity sources
    // (restact#325); validated and merged with the environment's in `serve()`.
    reserved_prefixes: Vec<String>,
}

impl HostBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mount the reference host's built-in static site AND its repo-doc fallback
    /// (ADR-0106 D1). Chainable, consuming and idempotent, like
    /// [`HostBuilder::register_route`]. There is no disabling counterpart: off is
    /// the default, so nothing needs to turn the site off again.
    pub fn with_builtin_site(mut self) -> Self {
        self.builtin_site = true;
        self
    }

    /// Reserve a subject prefix (restact#325): a subject from OIDC or the trusted identity
    /// header that starts with `prefix` is refused `401`. An HS256 bearer is exempt, which
    /// is how an embedder's own principals in that namespace authenticate. Chainable and
    /// consuming. The entry is validated in `serve()`, with the environment's: an empty
    /// prefix, or one holding whitespace or a control character, stops the host at boot.
    /// End the prefix with its separator (`agent:`, not `agent`).
    pub fn reserve_subject_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.reserved_prefixes.push(prefix.into());
        self
    }

    /// Read the switch (ADR-0106 D7) — used by `serve()` to choose the router it
    /// builds, and by tests to assert the default builder's state.
    pub(crate) fn builtin_site(&self) -> bool {
        self.builtin_site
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
    /// federation surfaces beside `/v1`; a `path` at or under `/v1` would shadow the
    /// object plane, so it is recorded and the host refuses to start. A `method` that is unparseable OR that the
    /// router can't dispatch (e.g. `CONNECT`/`TRACE`/an extension method, which have no
    /// `axum` `MethodFilter`) is warned to stderr and the route is **skipped** — never
    /// silently downgraded to another method.
    pub fn register_route(
        mut self,
        method: &str,
        path: impl Into<String>,
        handler: RouteHandler,
    ) -> Self {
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
        // A route at or under `/v1` would shadow the object plane. It is recorded
        // here and the host refuses to start (see `check_routes`), so a dropped
        // route's path never silently becomes an ordinary object path.
        if path == "/v1" || path.starts_with("/v1/") {
            self.rejected_routes.push(path);
            return self;
        }
        self.routes.push(RouteSpec { method: parsed, path, handler });
        self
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
            "register_route: {} is at or under /v1, which is the object plane; mount custom routes beside /v1",
            self.rejected_routes.join(", ")
        ))
    }

    /// Take the collected custom routes (the parent mounts these in its router).
    fn take_routes(&mut self) -> Vec<RouteSpec> {
        std::mem::take(&mut self.routes)
    }
}

/// The stock host's extension set. By default it registers NOTHING (behavior is
/// byte-identical to a host without ADR-0052). Independently, setting
/// `RESTACT_BUILTIN_SITE=1` mounts the built-in static site + the `repo_doc`
/// in-repo-docs fallback (ADR-0106; off by default, see below). Setting
/// `RESTACT_DEMO_NATIVE=1` adds THREE demo surfaces, none of which exist on a
/// default host (I8, fix round 2 — this comment used to name only the first):
/// - the native verb `sys:objects` — a function that lists the caller's readable
///   object paths via the native `query` capability (run-as-caller ACL) — so the
///   native-verb path can be exercised end-to-end (and under process isolation, since
///   the worker inherits the env and re-runs this).
/// - `GET /.well-known/demo-webfinger`, a custom route (ADR-0052 Phase 2).
/// - `POST /demo/egress` (ADR-0094), a custom route that performs a CREDENTIALED
///   outbound call through [`crate::RouteContext::mediated_call`] on the caller's own
///   principal — this one is new surface with real consequences if exposed
///   off-box, not an inert read like the other two.
fn configure_host() -> HostBuilder {
    let mut b = HostBuilder::new();
    // ADR-0106 D2: independent of RESTACT_DEMO_NATIVE — an operator sets either,
    // both or neither. Only `1`/`true` (trimmed, case-insensitive) turn the site
    // on; anything else, including a typo, fails closed. Read only here, never in
    // `run()`/`serve()`/`build_router` — an embedder fixes its own surface in code
    // via `HostBuilder::with_builtin_site()`, and this variable has no effect on
    // an embedding binary.
    if env_bool("RESTACT_BUILTIN_SITE") {
        b = b.with_builtin_site();
    }
    let demo = env_bool("RESTACT_DEMO_NATIVE");
    if demo {
        let handler: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let (rows, _next) = ctx.query("", None, false, None, 1000, None)?;
            let objects: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
            // Phase 4: negotiate the response representation on the request `Accept`.
            if ctx.accept().unwrap_or("").contains("application/activity+json") {
                ctx.set_content_type("application/activity+json");
            } else {
                ctx.set_content_type("application/json");
            }
            let body = serde_json::json!({ "objects": objects, "subject": ctx.subject() });
            Ok(serde_json::to_vec(&body).unwrap_or_default())
        });
        let mut spec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Function,
            policy::Policy::default_for("anonymous"),
        );
        spec.produces = Some("application/json".to_string());
        b = b.register_native_verb("sys:objects", spec, handler);

        // A native QUERY verb `sys:query` exposing the FULL ordered/predicate/keyset
        // surface of the Collections query primitive (ADR-0053): order by a property,
        // descending, an equality predicate, a bounded limit, and a keyset cursor.
        // `GET /v1` only drives the prefix+path-ordered path, so this is how the
        // cross-backend SQL override (PgStore::query's `ORDER BY attrs->>$k`, the
        // `attrs->>$k=$v` predicate, and the `(order,path) > (cursor)` keyset) gets
        // exercised end-to-end over HTTP — run AS the caller, ACL-filtered.
        let q: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            #[derive(serde::Deserialize, Default)]
            #[serde(default, rename_all = "camelCase")]
            struct Spec {
                prefix: String,
                order_by: Option<String>,
                descending: bool,
                key: Option<String>,
                val: Option<String>,
                limit: usize,
                // The opaque, sealed token a previous call returned as `next` (ADR-0071
                // amendment); a cursor this host did not issue is `invalid-input`.
                cursor: Option<String>,
            }
            // A demo is also an exemplar an embedder copies: surface malformed input as a
            // structured error rather than silently coercing it to "return everything"
            // (an empty input is allowed — it means a default full query).
            let mut s: Spec = if ctx.input().is_empty() {
                Spec::default()
            } else {
                match serde_json::from_slice(ctx.input()) {
                    Ok(s) => s,
                    Err(e) => {
                        return Err(wasm_exec::InvocationError {
                            code: "invalid-input".to_string(),
                            message: format!("malformed query spec: {e}"),
                        })
                    }
                }
            };
            if s.limit == 0 {
                s.limit = 100;
            }
            let predicate = match (s.key.as_deref(), s.val.as_deref()) {
                (Some(k), Some(v)) => Some((k, v)),
                _ => None,
            };
            let (rows, next) = ctx.query(
                &s.prefix,
                s.order_by.as_deref(),
                s.descending,
                predicate,
                s.limit,
                s.cursor.as_deref(),
            )?;
            let out: Vec<_> = rows
                .iter()
                .map(|r| serde_json::json!({ "path": r.path, "order": r.order_value }))
                .collect();
            let body = serde_json::json!({ "rows": out, "next": next });
            Ok(serde_json::to_vec(&body).unwrap_or_default())
        });
        let mut qspec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Function,
            policy::Policy::default_for("anonymous"),
        );
        qspec.produces = Some("application/json".to_string());
        b = b.register_native_verb("sys:query", qspec, q);

        // A native ACCESSOR `notes/{id}:get`: exercises accessor dispatch (a bare
        // `GET /v1/notes/<id>` resolves to it), the bound-object `object_path()`, and
        // the per-invocation Content-Type FALLBACK — it does NOT call
        // `set_content_type`, so the deploy-time `produces` applies.
        let acc: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let body = serde_json::json!({ "path": ctx.object_path(), "kind": "note" });
            Ok(serde_json::to_vec(&body).unwrap_or_default())
        });
        let mut aspec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Function,
            policy::Policy::default_for("anonymous"),
        );
        aspec.produces = Some("application/json".to_string());
        b = b.register_native_verb("notes/{id}:get", aspec, acc);

        // A native ACTION `ctr/{id}:bump` (granted object data) — reads + increments a
        // `count` property. Exercises native object WRITES end-to-end, including that a
        // write performed in an isolation worker persists to the SHARED store (the
        // parent's GET reads it back).
        let bump: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let n: u64 = ctx.get("count")?.and_then(|s| s.parse().ok()).unwrap_or(0);
            ctx.set("count", &(n + 1).to_string())?;
            Ok(serde_json::to_vec(&serde_json::json!({ "count": n + 1 })).unwrap_or_default())
        });
        let mut cspec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Action,
            policy::Policy::default_for("anonymous"),
        );
        cspec.granted_data = true;
        b = b.register_native_verb("ctr/{id}:bump", cspec, bump);

        // A demo CUSTOM ROUTE `GET /.well-known/demo-webfinger` (ADR-0052 Phase 2),
        // modeling a federation surface (WebFinger) an embedder mounts beside `/v1`.
        // Echoes the `?resource=` query + a request header and reports the public
        // object count via the Executor — proving the route sees the request AND can
        // reach the host's data plane.
        let wf: RouteHandler = Arc::new(|rc: RouteContext| {
            let resource = rc
                .query
                .split('&')
                .find_map(|kv| kv.strip_prefix("resource="))
                .unwrap_or("")
                .to_string();
            // A missing `resource=` is a client error — modeled as a RouteError so the
            // demo also shows the `?`/Err path mapping to RFC 9457 (it's an exemplar).
            if resource.is_empty() {
                return Err(RouteError::new(400, "webfinger requires a ?resource= parameter"));
            }
            let (rows, _next) = rc
                .exec
                .query_objects("", None, false, None, 1000, None, &Principal::anonymous())
                .map_err(|e| match e {
                    crate::PageTokenError::StoreUnavailable => RouteError::new(503, e.to_string()),
                    _ => RouteError::new(500, e.to_string()),
                })?;
            let body = serde_json::json!({
                "subject": resource,
                "objectCount": rows.len(),
                "ua": rc.header("user-agent").unwrap_or(""),
                "method": rc.method,
            });
            Ok(RouteResponse::ok(
                "application/jrd+json",
                serde_json::to_vec(&body).unwrap_or_default(),
            ))
        });
        b = b.register_route("GET", "/.well-known/demo-webfinger", wf);

        // ADR-0094: the embedder's side of the mediated outbound call. The host
        // mints NO route for egress by design ("an embedder that wants its
        // clients to reach a mediated call registers its own route and inherits
        // every bound"), so the black-box suite needs exactly this shim to
        // exercise the surface over HTTP — and it doubles as the worked example
        // of what such a route looks like.
        //
        // `POST /demo/egress?connector=<object path>&target=</path?query>` with
        // the request body forwarded as the outbound body. It names no
        // principal: `mediated_call` resolves that itself (A1).
        let eg: RouteHandler = Arc::new(|rc: RouteContext| {
            let param = |k: &str| {
                rc.query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                    .map(|v| v.replace("%2F", "/").replace("%3F", "?"))
            };
            let connector = param("connector")
                .ok_or_else(|| RouteError::new(400, "?connector= is required"))?;
            let target = param("target").unwrap_or_else(|| "/".to_string());
            let method = param("method").unwrap_or_else(|| "GET".to_string());
            let mut req = MediatedRequest::new(connector, method, target);
            if !rc.body.is_empty() {
                req = req.with_body(rc.body.clone());
            }
            match rc.mediated_call(req) {
                // D8: the feature does not exist on this host.
                None => Ok(RouteResponse {
                    status: 404,
                    content_type: "application/problem+json".to_string(),
                    body: serde_json::to_vec(&http_util::problem_value(
                        StatusCode::NOT_FOUND,
                        "not-found",
                        "no resource at /demo/egress".into(),
                        "/demo/egress",
                    ))
                    .unwrap_or_default(),
                    headers: Vec::new(),
                }),
                Some(Err(e)) => {
                    let body = serde_json::json!({
                        "restact_code": e.code,
                        "detail": e.detail,
                        "wall_ms": e.metering.wall_ms,
                    });
                    Ok(RouteResponse::json(serde_json::to_vec(&body).unwrap_or_default())
                        .with_status_for_demo(e.status()))
                }
                Some(Ok(r)) => {
                    let body = serde_json::json!({
                        "status": r.status,
                        "truncated": r.truncated,
                        "bytes_in": r.metering.bytes_in,
                        "bytes_out": r.metering.bytes_out,
                        "headers": r.headers,
                        "body": String::from_utf8_lossy(&r.body),
                    });
                    Ok(RouteResponse::json(serde_json::to_vec(&body).unwrap_or_default()))
                }
            }
        });
        b = b.register_route("POST", "/demo/egress", eg);
    }
    b
}

/// Run the host with the stock extension set ([`configure_host`] — the native demo
/// verbs gated by `RESTACT_DEMO_NATIVE`, otherwise nothing; the built-in static
/// site + repo-doc fallback gated by `RESTACT_BUILTIN_SITE`, ADR-0106, otherwise
/// off). The `restactd` binary's entry point.
pub fn run_default() -> anyhow::Result<()> {
    run(configure_host())
}

/// Run the host with a caller-supplied [`HostBuilder`] — the embedding entry point
/// (ADR-0052 Phase 3). A downstream crate registers its native verbs + custom routes
/// on the builder, then calls this. Handles BOTH the HTTP server (parent) and the
/// isolation-worker subprocess (`RESTACT_WORKER`, which re-execs the same binary), so
/// the embedder's native verbs resolve in both processes — the binary must construct
/// the builder identically each time it is exec'd (the worker re-runs `main`).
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
///             let _subject = ctx.subject();
///             Ok(b"[]".to_vec())
///         }),
///     )
///     // A custom HTTP route mounted beside `/v1` (e.g. WebFinger).
///     .register_route(
///         "GET",
///         "/.well-known/webfinger",
///         Arc::new(|rc: RouteContext| {
///             Ok(RouteResponse::json(format!("{{\"path\":{:?}}}", rc.path).into_bytes()))
///         }),
///     );
///
/// restactd::run(builder)?;
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn run(builder: HostBuilder) -> anyhow::Result<()> {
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
    let telemetry_guard =
        match crate::telemetry::init(crate::telemetry::TelemetryConfig::from_env()) {
            Ok(guard) => guard,
            Err(e) => {
                eprintln!("fatal: telemetry initialization failed: {e}");
                std::process::exit(1);
            }
        };
    // Worker mode (ADR-0019): a `RESTACT_WORKER` child runs a single invocation in
    // isolation and exits, writing only its response to stdout. Fully synchronous (no
    // reactor); it registers the builder's native verbs into its own executor.
    if std::env::var("RESTACT_WORKER").is_ok() {
        let result = run_worker(&builder);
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
    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(serve(builder, &mut data_dir_lock));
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

/// The governed-creation boot interlock (ADR-0085 D2), shared by the server and the audit command:
/// when `RESTACT_GOVERNED_CREATION=1` is set without `RESTACT_POLICY_INHERITANCE=1` it logs the
/// refusal and returns true; the caller exits.
pub(crate) fn governed_creation_refused() -> bool {
    if !(wasm_exec::governed_creation_from_env() && !wasm_exec::policy_inheritance_from_env()) {
        return false;
    }
    tracing::error!(target: telemetry::facade::TARGET_BOOT, r#"fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 — without it every create would be judged "ungoverned" and, since verbs can never write $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset RESTACT_GOVERNED_CREATION"#);
    true
}

/// Sets the flag when dropped: the boot count watches it so a stop never waits for the count.
struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// The async HTTP-server body: open backends, register extensions, bootstrap, build
/// the router, and serve until shutdown. Driven by [`run`].
async fn serve(
    mut builder: HostBuilder,
    lock_out: &mut Option<Arc<datadir_lock::DataDirLock>>,
) -> anyhow::Result<()> {
    // Governed-creation boot interlock (ADR-0085 D2): RESTACT_GOVERNED_CREATION=1
    // without RESTACT_POLICY_INHERITANCE=1 is refused at startup — fail-safe,
    // never half-on. Without inheritance, `nearest_marked_anchor` never resolves
    // (the ancestor walk is itself feature-gated), so EVERY create would be
    // "ungoverned" and — since verbs can never write `$policy` (ADR-0062 R2) —
    // every verb-driven create on the host would refuse. That is not a posture
    // anyone configures on purpose; it looks like protection and behaves like an
    // outage, so it never boots rather than run silently in that shape. This
    // check runs only in `serve()` and the audit command — never on the
    // `RESTACT_WORKER` re-exec path (`run` returns via `run_worker` before
    // `serve` is ever called), matching `open_backends`'s bad
    // `RESTACT_DATABASE_URL` fatal-exit precedent below, itself parent-only
    // for the same reason. (`select_fs_coordinator`'s own lock-establishment
    // failure is NOT parent-only the same way — it is ALSO reachable from
    // the `RESTACT_WORKER` re-exec path via `build_worker_executor`, so it
    // is not cited as a same-reason precedent here.)
    if governed_creation_refused() {
        std::process::exit(1);
    }
    // A custom route under `/v1` would shadow the object plane: refuse to start.
    if let Err(e) = builder.check_routes() {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        std::process::exit(1);
    }
    // ADR-0117 D1/D2: the Host allowlist and the non-loopback bind interlock. Early
    // (before bootstrap and the runner compile) so a misconfigured host fails fast;
    // parent-only, like every fatal check here (a worker returns through `run_worker`
    // before `serve`). The authoritative check on the bound address follows the bind.
    let host_allowlist = match origin_guard::HostAllowlist::parse(std::env::var("RESTACT_ALLOWED_HOSTS").ok().as_deref()) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    if host_allowlist.is_any() {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_ALLOWED_HOSTS=* turns the Host check off; this host is open to DNS rebinding");
    }
    let bind_setting = bind_setting();
    // restactd#998: the opt-out from the unauthenticated-bind refusal; a bad value refuses boot.
    let allow_unauthenticated_bind = match env_switch(origin_guard::ALLOW_UNAUTHENTICATED_BIND) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    if let Ok(sa) = bind_setting.parse::<std::net::SocketAddr>() {
        if origin_guard::bind_requires_allowlist(&sa) && !host_allowlist.is_configured() {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{}", origin_guard::bind_refusal(&bind_setting));
            std::process::exit(1);
        }
        // Early, by presence, over the variables the authentication parsers read: with none of them
        // set at all there is no authentication. One set to anything (empty included) is an intent
        // the parsers below either honour or refuse with their own message; the authoritative
        // check, on the parsed settings, follows the bind.
        let auth_set = AUTH_ENV.iter().any(|k| std::env::var_os(k).is_some());
        if origin_guard::unauthenticated_bind_refused(&sa, auth_set, allow_unauthenticated_bind) {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{}", origin_guard::unauthenticated_bind_refusal(&bind_setting));
            std::process::exit(1);
        }
    }
    let cors_origins = origin_guard::CorsOrigins::parse(std::env::var("RESTACT_CORS_ALLOW_ORIGIN").ok().as_deref());
    if cors_origins.lists_null() {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_CORS_ALLOW_ORIGIN lists \"null\"; the opaque origin is never treated as listed by the cross-origin check");
    }
    // restactd#862: the route length bound; a bad value refuses boot before the store opens.
    let max_route_bytes = match crate::management::parse_max_route_bytes(std::env::var_os("RESTACT_MAX_ROUTE_BYTES").as_deref()) {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // restact#1235: the WASI allocation caps and the table-element cap; a bad value refuses boot.
    let wasi_limits = match wasi_limits::WasiLimits::from_env() {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // restact#491 / ADR-0123: the operator's compile-only validation window; a bad value
    // refuses boot, with the other env checks, before the store opens.
    let source_validate_wall_ms = match wasm_exec::resolve_source_validate_wall_ms(
        std::env::var("RESTACT_SOURCE_VALIDATE_WALL_MS").ok().as_deref(),
        env_u64("RESTACT_MAX_VERB_WALL_MS", wasm_exec::DEFAULT_MAX_VERB_WALL_MS),
    ) {
        Ok(ms) => ms,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // Secrets backend selection + boot interlock (ADR-0087 D3): a misconfigured
    // RESTACT_SECRETS_URL/RESTACT_SECRETS_MOUNT (partial config, an
    // unreachable/unusable backend, or an OpenBao URL this binary can't yet
    // serve) is fatal here rather than discovered on first use — same posture
    // as `open_backends`'s bad RESTACT_DATABASE_URL below. Captured (not
    // discarded, unlike tranche (a)): wired into `wexec` below via
    // `set_secrets_backend`, once the executor exists, so the mediated mount
    // (D4, tranche c) can reach it.
    let secrets_backend = crate::secrets::open_secrets_backend_from_env();
    // The per-owner object cap: a set-but-unusable value refuses boot, before the store opens.
    let object_cap = match quota::object_cap_from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // The per-owner stored-bytes cap (ADR-0152 D5): a set-but-unusable value refuses boot too.
    let storage_cap = match quota::storage_cap_from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // The per-owner deployed-verb cap: a set-but-unusable value refuses boot too.
    let verb_cap = match quota::verb_cap_from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    let data_dir = std::env::var("RESTACT_DATA_DIR")
        .ok()
        .filter(|s| !s.is_empty());
    let pg_url = std::env::var("RESTACT_DATABASE_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let Backends {
        store,
        coordinator,
        shared,
        quotas,
        event_transport,
        listeners,
        data_dir_lock,
    } = open_backends(pg_url.as_deref(), data_dir.as_deref(), object_cap, storage_cap);
    // Handed to `run` at once, so every exit from here on (an early `?` included) leaves the
    // directory locked until the runtime is gone.
    lock_out.clone_from(&data_dir_lock);
    // ADR-0109 D12: `RESTACT_DELEGATION` fails closed. A bad value refuses boot;
    // `off` revokes every stored grant (in the shared store on a multi-node
    // backend) BEFORE the first request, and a revocation that cannot be
    // committed refuses boot. Parent-only, like the other boot interlocks: a
    // `RESTACT_WORKER` re-exec returns before `serve`.
    // The signing secret is read ONCE, here, because delegation's liveness needs it:
    // `delegation_enabled` below is "the switch is not off AND the node can sign".
    // restact#415: a set-but-unusable secret or trusted-header setting refuses boot.
    let jwt_secret = match check_auth_env() {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // restact#186: the sub-token mint switch; unset is on, a bad value refuses boot.
    let sub_tokens_enabled = match env_set("RESTACT_SUB_TOKENS").and_then(|v| v.map_or(Ok(true), |v| parse_switch("RESTACT_SUB_TOKENS", &v))) {
        Ok(on) => on,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // RESTACT_DISABLE_EVENTS is read through `events_enabled()` everywhere; a value that is
    // not a boolean switch refuses boot, like every other switch.
    if let Err(e) = env_switch("RESTACT_DISABLE_EVENTS") {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        std::process::exit(1);
    }
    // The event byte bounds: a zero or non-numeric value refuses boot.
    if let Err(e) = events::check_event_bounds_env() {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        std::process::exit(1);
    }
    let delegation_switch_on = match grants::boot_delegation_switch_from_env(store.as_ref()) {
        Ok(on) => {
            if !on {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "delegation: switched off by RESTACT_DELEGATION; every stored grant was revoked, and switching it back on revives none"
                );
            }
            on
        }
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    // ADR-0109 D12: delegation is live when the switch is not off AND signing is
    // possible ("enabled, when signing is possible"). Computed once; the
    // advertisement, the routes, recognition, the executor's stamp checks, the
    // registration firings and the worker processes all read this one value. A
    // node that cannot sign PAUSES delegated code (grants are untouched and live
    // again when it can sign); only the explicit `off` revokes.
    let delegation_enabled = delegation_switch_on && jwt_secret.is_some();
    // Quiet by default (an anonymous node is the common case); loud only when the
    // operator set the switch explicitly.
    if delegation_switch_on && !delegation_enabled && std::env::var_os("RESTACT_DELEGATION").is_some() {
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "delegation: no RESTACT_JWT_SECRET, so delegated tokens cannot be signed; delegated code is paused (stored grants are kept)"
        );
    }
    // The coordinator + quota ledger are shared (ADR-0050): the executor uses them for
    // write locks / metering, and the schedule loop (via AppState) claims through the
    // same coordinator — all over one backend. `shared` (idempotency + async ops) is
    // HTTP-layer only and lives in AppState.
    // One startup line echoing the resolved quota posture + a warning on an
    // unusable RESTACT_QUOTA_WINDOW_SECS (which would otherwise silently mean
    // "lifetime", the lockout the operator set it to escape) — ADR-0057.
    quotas.log_config(store.storage_cap(), store.object_cap());
    // ADR-0119 D2/D3: the verified compile cache, resolved once. A bad operator key file refuses
    // boot; a bad or missing root turns the disk cache off with a warning (it is an optimization).
    let compile_cache = match compile_cache::CompileCacheConfig::resolve(|k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: compile cache: {e}");
            std::process::exit(1);
        }
    };
    // ADR-0071 A4: the page-token key is created (insert-if-absent) HERE, once, at server boot,
    // before the executor is built; a bad key file is a fatal refusal, like a bad cache key.
    let page_token_key = match page_token::server_key(store.as_ref()) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    let trusted_headers = auth::TrustedHeaders {
        subject_header: env_opt("RESTACT_TRUSTED_IDENTITY_HEADER"),
        roles_header: env_opt("RESTACT_TRUSTED_ROLES_HEADER"),
        scopes_header: env_opt("RESTACT_TRUSTED_SCOPES_HEADER"),
        groups_header: env_opt("RESTACT_TRUSTED_GROUPS_HEADER"),
    };
    let oidc_cfg = match build_oidc_config() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: OIDC configuration: {e}");
            std::process::exit(1);
        }
    };
    let raw_binding = env_opt("RESTACT_OBJECT_BINDING");
    // ADR-0113: ONE auth predicate (shared with `AppState::auth_configured` and the
    // reown parse) decides the posture default; the resolver returns the mode AND
    // why, so the boot lines below key on the reason, never on the raw string.
    let auth_configured = policy::auth_configured(
        jwt_secret.is_some(),
        oidc_cfg.is_some(),
        trusted_headers.subject_header.is_some(),
    );
    let (object_binding, binding_reason) =
        policy::resolve_object_binding(raw_binding.as_deref(), auth_configured);
    // The ancestor-creation guard (restact#292): computed once, here, and handed to the
    // executor (and, through it, to every isolation worker).
    let ancestry_guard = ancestry_guard::AncestryGuard::from_config(
        auth_configured,
        object_binding.is_coupled(),
        wasm_exec::policy_inheritance_from_env(),
    );
    let mut wexec = WasmtimeExecutor::with_backends_and_cache(store.clone(), coordinator.clone(), quotas, wasm_exec::StoreRole::Server, compile_cache, page_token_key, wasi_limits)?;
    wexec.sweep_compile_cache();
    wexec.set_delegation_enabled(delegation_enabled);
    wexec.set_ancestry_guard(ancestry_guard);
    wexec.set_verb_cap(verb_cap);
    wexec.set_source_validate_wall_ms(source_validate_wall_ms);
    // ADR-0087 D3/D4: wire the boot-verified backend into the engine so the
    // mediated mount (D4) can reach it — a worker's own executor never gets
    // this (`build_worker_executor` never calls it; a worker never serves the
    // HTTP data plane, so `secret_mount_put`/`secret_mount_delete` are
    // unreachable there in the first place).
    if let Some(backend) = secrets_backend.clone() {
        wexec.set_secrets_backend(backend);
    }
    // Mediated outbound calls (ADR-0094 D8), read + interlocked HERE — moved up
    // from its original later position so the boot-verified config can
    // be wired into `wexec` (`set_egress_config`, mirroring `set_secrets_backend`
    // just above) BEFORE the executor is moved into the `Executor` arc below —
    // after that move it is no longer a concrete `WasmtimeExecutor` a setter can
    // reach. `RESTACT_EGRESS_ALLOW` unset → the feature does not exist and this
    // host is byte-identical to one built before the ADR; set WITHOUT the
    // ADR-0087 secrets mount in service (or without a declared connector
    // prefix) → refuses to start; set with both → the surface exists and
    // discovery advertises `mediated-egress`. `secrets_backend.is_some()` is
    // the SAME boot-verified source discovery's `secrets-management` token
    // reads, so the two halves cannot disagree. Parent-only, like every other
    // fatal check in `serve` (a worker returns through `run_worker` first).
    let egress = crate::egress::egress_from_env(secrets_backend.is_some());
    // HTTP-verb switches (ADR-0161 D1): a bad value refuses boot, like the egress interlock above.
    let http_verbs = match crate::http_verb::config_from_env(secrets_backend.is_some(), crate::http_verb::identity_headers(&trusted_headers, oidc_cfg.as_ref())) {
        Ok(c) => c,
        Err(e) => {
            // The release gate's refusal is already a whole `fatal:` line.
            let line = if e.starts_with("fatal: ") { e } else { format!("fatal: {e}") };
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
            std::process::exit(1);
        }
    };
    // ADR-0095: wire the SAME `EgressConfig` into the engine so
    // `host::llm::complete` can reach `egress::send` (D5/D6/D7) from inside a
    // verb invocation — a worker's own executor never gets this (mirrors
    // `set_secrets_backend`'s own comment: unreachable there, since `llm.complete`
    // refuses under a worker before this would ever be read, ADR-0095 D7).
    if let Some(cfg) = egress.clone() {
        wexec.set_egress_config(cfg);
    }
    // Register host extensions (native verbs; ADR-0052) before the executor is moved
    // into the `Executor` arc — the same builder the worker uses. The custom HTTP
    // routes are taken out here for the parent's router (the worker serves no HTTP).
    let custom_routes = builder.take_routes();
    // ADR-0106 D7: read before `builder` is otherwise consumed; the only site of
    // this call in the whole binary (D6 — the field never travels through
    // `AppState`, and `run_worker` never reaches this function at all).
    let builtin_site = builder.builtin_site();
    builder.apply(&wexec);
    // ADR-0118 D11: the registry the boot line counts, taken here, before the executor moves.
    let precedence_registry = wexec.registry().clone();
    // The event bus (ADR-0039) is owned by the executor; grab a handle before
    // `wexec` is moved into the `Executor` arc so the SSE endpoint can tail the
    // same bus the in-process verbs publish to (and the host auto-publishes to).
    let event_bus = wexec.event_bus();
    // ADR-0050: wire the cross-node event transport onto the bus BEFORE bootstrap (so
    // bootstrap publishes are written to the shared event_log). No-op in-process. The
    // LISTEN loops are started later (after bootstrap + AppState), via `listeners`.
    if let Some(t) = &event_transport {
        event_bus.set_transport(t.clone());
    }

    // Isolation backend (ADR-0019): RESTACT_ISOLATION=process runs each invocation in
    // a worker subprocess. The worker reaches the verbs through a durable backend it
    // re-opens per request — a filesystem data dir, OR (ADR-0050 Phase 8) the same
    // PostgreSQL database as the parent (the worker inherits RESTACT_DATABASE_URL and
    // shares the backend, so its capability writes serialize cluster-wide for free).
    let pg_active = cfg!(feature = "postgres") && pg_url.is_some();
    let isolate = match std::env::var("RESTACT_ISOLATION") {
        Ok(v) if v == "process" => true,
        Err(std::env::VarError::NotPresent) => false,
        Ok(v) if v.is_empty() => {
            tracing::error!(
                target: telemetry::facade::TARGET_BOOT,
                "fatal: RESTACT_ISOLATION is set but empty; set it to `process`, or unset it to run in-process"
            );
            std::process::exit(1);
        }
        Ok(v) => {
            tracing::error!(
                target: telemetry::facade::TARGET_BOOT,
                "fatal: RESTACT_ISOLATION={v} is not a known value; set it to `process`, or unset it to run in-process"
            );
            std::process::exit(1);
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            tracing::error!(
                target: telemetry::facade::TARGET_BOOT,
                "fatal: RESTACT_ISOLATION is not valid UTF-8; set it to `process`, or unset it to run in-process"
            );
            std::process::exit(1);
        }
    };
    if isolate && data_dir.is_none() && !pg_active {
        tracing::error!(
            target: telemetry::facade::TARGET_BOOT,
            "fatal: RESTACT_ISOLATION=process needs a durable store: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL, or unset RESTACT_ISOLATION to run in-process"
        );
        std::process::exit(1);
    }
    let process_isolation = isolate;
    let exec: Arc<dyn Executor> = if process_isolation {
        println!(
            "isolation: per-request worker process{}",
            if pg_active { ", postgresql-backed" } else { "" }
        );
        telemetry::facade::set_isolation_posture("process");
        // `None` is how the parent says "I run the PostgreSQL backend" (restact#255): the
        // worker then inherits `RESTACT_DATABASE_URL`; with a directory it is stripped.
        Arc::new(process_exec::ProcessExecutor::new(
            wexec,
            if pg_active { None } else { data_dir.clone() },
        )?)
    } else {
        telemetry::facade::set_isolation_posture("in-process");
        Arc::new(wexec)
    };

    // Auth: a configured HS256 secret enables bearer-JWT validation; otherwise
    // the host is anonymous-only (open), preserving the spike's behavior.
    println!(
        "auth: {}",
        if jwt_secret.is_some() {
            "HS256 bearer tokens"
        } else {
            "anonymous-only (set RESTACT_JWT_SECRET)"
        }
    );
    // Trusted forwarded identity (ADR-0026, Phase 1): a perimeter proxy that has
    // already authenticated the user forwards the identity in a header, consulted
    // ahead of the bearer path. Off unless the subject header name is set; the
    // value is trusted at face value (no signature), so only safe when restact is
    // exclusively reachable through that proxy.
    if let Some(h) = &trusted_headers.subject_header {
        println!(
            "auth: trusted identity header '{h}' enabled (Phase 1, no signature — \
             only safe behind a trusted proxy that sets/strips it)"
        );
    }
    // Generic OIDC / JWKS verification (ADR-0026 Phase 2): cryptographically
    // verify a forwarded RS256/ES256 bearer JWT against the issuer's JWKS,
    // consulted between the trusted header and the HS256 path. Enabled only when
    // issuer + JWKS URL + audience are all set (audience validation is
    // mandatory). A partial or unusable OIDC config refuses boot (fail closed,
    // restact#415): never a host with OIDC silently off.
    let oidc = oidc_cfg.map(|cfg| {
        // ADR-0100 D10: this boot banner printed the
        // configured issuer and JWKS URL verbatim on every successful OIDC
        // boot -- either can carry a `user:password@` userinfo (a loopback
        // `http://` JWKS URL is permitted for dev/test). Redact both before
        // they reach stdout; every other field here is a short fixed/operator
        // string with no credential shape.
        println!(
            "auth: OIDC/JWKS verification enabled (issuer '{}', aud '{}', header '{}', jwks '{}')",
            crate::telemetry::redact_url(&cfg.issuer),
            cfg.audience,
            cfg.header,
            crate::telemetry::redact_url(&cfg.jwks_url)
        );
        std::sync::Arc::new(oidc::OidcVerifier::from_config(&cfg))
    });
    // MOD-A2: the trusted forwarded-identity header is consulted FIRST and silently
    // wins over OIDC (and HS256). Warn when both are configured — a deployment that
    // expects OIDC to be authoritative would be quietly overridden by the unsigned,
    // spoofable header unless the perimeter proxy is the sole ingress.
    if trusted_headers.subject_header.is_some() && oidc.is_some() {
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "auth: WARNING — RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the host is reachable solely via the proxy that sets/strips that header."
        );
    }
    // Reserved subjects from external identity sources (restact#325): the builder's
    // prefixes plus `RESTACT_RESERVED_SUBJECT_PREFIXES`, and the operator's relaxations of
    // the colon and whitespace rules. A bad value is fatal, never silently ignored.
    let subject_rules = {
        let rules = env_set("RESTACT_RESERVED_SUBJECT_PREFIXES")
            .and_then(|raw| {
                auth::parse_reserved_prefixes(raw.as_deref()).map_err(|e| format!("RESTACT_RESERVED_SUBJECT_PREFIXES: {e}"))
            })
            .and_then(|env| auth::merge_reserved_prefixes(&builder.reserved_prefixes, env))
            .and_then(|prefixes| {
                env_set("RESTACT_EXTERNAL_SUBJECT_ALLOW")
                    .and_then(|raw| auth::parse_external_allow(raw.as_deref()))
                    .map(|allow| auth::SubjectRules { prefixes, allow })
            });
        match rules {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                std::process::exit(1);
            }
        }
    };
    if let Some(line) = subject_rules.boot_line(oidc.is_some() || trusted_headers.subject_header.is_some()) {
        tracing::info!(target: telemetry::facade::TARGET_BOOT, "{line}");
    }
    // The optional remote MCP facet (ADR-0093 D1): off by default, a single env
    // gate mounts `/mcp` (`mcp_facet::mount`, called from `build_router` below)
    // and advertises the `mcp-facet` discovery token (`discovery.rs`) — both
    // read this SAME captured value so they can't drift from each other.
    let mcp_enabled = mcp_facet::enabled_from_env();
    println!(
        "mcp facet: {}",
        if mcp_enabled { "on at /mcp" } else { "off (set RESTACT_MCP=1 to enable)" }
    );
    // Object-binding policy (ADR-0030): whether deploying a verb on a not-yet-
    // existing object is a no-op (`implicit`, the backward-compatible default),
    // creates an empty caller-owned object (`auto-create`), or is refused
    // (`strict`). Advertised in discovery; drives the deploy gate + DELETE cascade.
    match binding_reason {
        policy::BindingReason::Explicit if object_binding == ObjectBinding::Implicit && auth_configured => {
            // Stderr via tracing (worker stdout is sacred; this block is server-only).
            tracing::warn!(
                target: telemetry::facade::TARGET_BOOT,
                "warning: RESTACT_OBJECT_BINDING=implicit on a host with authentication configured: any caller can bind verbs, reserved accessors, lifecycle hooks and property declarations on objects it does not own; unset it to use the default strict. Under implicit binding the ancestor-creation guard is on only with RESTACT_POLICY_INHERITANCE"
            );
        }
        policy::BindingReason::UnrecognizedAnonymous | policy::BindingReason::UnrecognizedAuthenticated => {
            let raw = crate::egress::escape_field(raw_binding.as_deref().unwrap_or_default());
            if binding_reason == policy::BindingReason::UnrecognizedAuthenticated {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|auto-create|strict); using strict (the default for an authenticated host)"
                );
            } else {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|auto-create|strict); using implicit"
                );
            }
        }
        _ => {}
    }
    println!("object binding: {}", object_binding.as_str());
    // Accessor dispatch (ADR-0031): a bare-object CRUD request dispatches to a
    // defined accessor verb. On by default; `RESTACT_ACCESSOR_DISPATCH=off|0|false`
    // forces stored-data serving even when an accessor is deployed.
    let accessor_dispatch = env_opt("RESTACT_ACCESSOR_DISPATCH")
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        })
        .unwrap_or(true);
    println!(
        "accessor dispatch: {}",
        if accessor_dispatch { "on" } else { "off" }
    );
    // Lifecycle hooks (ADR-0035/0039): a successful bare-object data-plane mutation
    // fires the object's `on{Create,Change,Delete}` hook verb (if deployed) under
    // registrant authority (the hook verb's owner, not the triggering caller) and
    // auto-publishes the event to the bus for SSE subscribers, best-effort and
    // depth-capped. On by default (inert until a hook is deployed);
    // `RESTACT_LIFECYCLE_HOOKS=off|0|false` disables server-initiated invocation.
    let lifecycle_hooks = env_opt("RESTACT_LIFECYCLE_HOOKS")
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        })
        .unwrap_or(true);
    println!(
        "lifecycle hooks: {}",
        if lifecycle_hooks { "on" } else { "off" }
    );
    // Operator clean-reset (ADR-0047): OFF unless RESTACT_ADMIN_RESET names the
    // subject matchers admitted to POST /admin/reset. Reuses the one canonical
    // matcher vocabulary; `owner`/`prop:` have no meaning here (there is no
    // resource context) and any unparseable token leaves the feature OFF —
    // fail-closed, never half-configured.
    let reset_policy = policy::parse_admin_matchers("RESTACT_ADMIN_RESET");
    match &reset_policy {
        Some(subs) => println!(
            "admin reset: on for [{}] (POST /admin/reset)",
            policy::render_subjects(subs).join(", ")
        ),
        None => println!("admin reset: off (RESTACT_ADMIN_RESET unset)"),
    }
    // Operator reown (ADR-0111 D3): OFF unless RESTACT_ADMIN_REOWN names `sub:` matchers only
    // (no `public`/`role:`/..., no `sub:anonymous`) AND authentication is configured. A
    // non-empty but refused value prints one boot `warning:` and leaves the route off.
    let reown_policy = {
        let raw = env_opt("RESTACT_ADMIN_REOWN");
        match policy::parse_reown_matchers(raw.as_deref(), auth_configured) {
            Ok(subs) => {
                println!(
                    "admin reown: on for [{}] (POST /admin/reown; X-Restact-Operator-Exempt for direct creates)",
                    policy::render_subjects(&subs).join(", ")
                );
                Some(subs)
            }
            Err(reason) => {
                println!("admin reown: off (RESTACT_ADMIN_REOWN unset or refused)");
                if let Some(raw) = raw.as_deref().filter(|r| !r.trim().is_empty()) {
                    let raw = crate::egress::escape_field(raw);
                    let reason = crate::egress::escape_field(&reason);
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_BOOT,
                        "warning: RESTACT_ADMIN_REOWN='{raw}' refused: {reason}; the feature stays OFF"
                    );
                }
                None
            }
        }
    };
    // The ancestor-creation guard's posture (restact#292), one line beside the binding and reown ones.
    if ancestry_guard.is_on() {
        let exemption = match &reown_policy {
            Some(subs) => format!("[{}] (RESTACT_ADMIN_REOWN)", policy::render_subjects(subs).join(", ")),
            None => "none (RESTACT_ADMIN_REOWN unset)".to_string(),
        };
        println!(
            "ancestor-creation guard: on ({} binding, policy inheritance {}); operator exemption: {exemption}",
            object_binding.as_str(),
            if wasm_exec::policy_inheritance_from_env() { "on" } else { "off" },
        );
    } else if !auth_configured {
        println!("ancestor-creation guard: off (no authentication configured)");
    } else {
        println!(
            "ancestor-creation guard: off ({} binding, policy inheritance off)",
            object_binding.as_str()
        );
    }
    // Durable checkpoints (ADR-0048): the manual endpoint is gated like reset
    // (same matcher vocabulary, fail-closed); snapshots default to
    // `<data-dir>/snapshots` (an in-memory store dumps under the temp dir —
    // diagnostics only, nothing durable to snapshot).
    let checkpoint_policy = policy::parse_admin_matchers("RESTACT_ADMIN_CHECKPOINT");
    let checkpoint_dir = checkpoint_dir_setting(data_dir.as_deref());
    // A copy cut off by an earlier run left `.partial-*` behind; none can be running yet. Only a
    // filesystem-store host owns its checkpoint directory (the data-dir lock makes it the sole
    // writer); an in-memory host dumps under a shared temp path and must not sweep it.
    if data_dir.is_some() && !pg_active {
        checkpoint::remove_stale_partials(&checkpoint_dir);
    }
    match &checkpoint_policy {
        Some(subs) => println!(
            "admin checkpoint: on for [{}] → {} (POST /admin/checkpoint)",
            policy::render_subjects(subs).join(", "),
            checkpoint_dir.display()
        ),
        None => println!("admin checkpoint: off (RESTACT_ADMIN_CHECKPOINT unset)"),
    }
    // Operator-supplied OpenAPI base document (ADR-0055): `/openapi.json` merges
    // it with the live generated parts on every request (openapi_doc.rs). Absent
    // → exactly today's fully-generated document. A bad path or a parse failure
    // is FATAL at startup, mirroring the RESTACT_DATABASE_URL convention — a
    // broken base is an operator configuration mistake, caught immediately
    // rather than silently ignored or serving a stale/partial document.
    let openapi_base = match env_opt("RESTACT_OPENAPI_SPEC") {
        Some(path) => {
            let doc = openapi_doc::load_openapi_base(&path)
                .with_context(|| format!("fatal: cannot load RESTACT_OPENAPI_SPEC={path}"))?;
            println!("openapi: merging operator base spec from {path}");
            Some(doc)
        }
        None => None,
    };
    // `egress` was computed earlier (moved up, see the comment there)
    // so it could be wired into `wexec` before the executor moved into the
    // `Executor` arc; used here unchanged for the `AppState` field below.
    // 0 = unbounded — the reset quiesce skips permit acquisition.
    let wasm_permits = env_u64("RESTACT_MAX_WASM_INFLIGHT", 256) as usize;
    // restact#1026: junk in either per-principal cap refuses boot.
    let principal_inflight = principal_inflight::from_env(wasm_permits).map_err(|e| anyhow::anyhow!("fatal: {e}"))?;
    let state = Arc::new(AppState {
        max_route_bytes,
        host_allowlist,
        cors_origins: cors_origins.clone(),
        // ADR-0109 D12: the boot's resolved liveness (switch not off AND able to
        // sign), the same value the executor and the workers were given.
        delegation_enabled,
        exec,
        jwt_secret,
        trusted_headers,
        subject_rules,
        oidc,
        // HTTP-layer shared state (idempotency + async ops) behind the SharedState
        // seam (ADR-0050) — the PG-backed `shared` when clustered, else in-process.
        shared,
        // The SAME coordinator the executor uses (ADR-0050), so the schedule loop
        // claims a due schedule through the same backend (single-fire on PostgreSQL).
        coordinator,
        // The SAME store the executor + registrations use — held directly for the
        // `/readyz` probe and the discovery `admin-checkpoint` gate (ADR-0050).
        store: store.clone(),
        event_bus,
        // M2: bound concurrently-running wasm independently of the HTTP request.
        // Default 256 (≤ tokio's default 512-thread blocking pool); 0 → unbounded.
        wasm_limiter: Arc::new(tokio::sync::Semaphore::new(match wasm_permits {
            0 => tokio::sync::Semaphore::MAX_PERMITS,
            n => n,
        })),
        wasm_permits,
        reset_policy,
        reown_policy,
        checkpoint_policy,
        checkpoint_dir,
        checkpoint_seq: AtomicU64::new(0),
        admin_lock: crate::app_state::AdminLock::default(),
        openapi_base,
        // M5: bound concurrent SSE subscriptions (default 256; 0 → unbounded).
        sse_limiter: Arc::new(tokio::sync::Semaphore::new(
            match env_u64("RESTACT_MAX_SSE_STREAMS", 256) as usize {
                0 => tokio::sync::Semaphore::MAX_PERMITS,
                n => n,
            },
        )),
        object_binding,
        accessor_dispatch,
        lifecycle_hooks,
        events_enabled: events_enabled(),
        process_isolation,
        // Prefix-inherited object policy (ADR-0062): the discovery advert, from the
        // same env source the engine's resolver reads, so they can't disagree.
        policy_inheritance: crate::wasm_exec::policy_inheritance_from_env(),
        // Governed creation (ADR-0085): the discovery advert, from the same env
        // source the engine's gate reads, so they can't disagree.
        governed_creation: crate::wasm_exec::governed_creation_from_env(),
        ancestry_guard: ancestry_guard.is_on(),
        // ADR-0087 D3/D7: the secrets mount pattern, from the SAME env source
        // the engine's `ExecCtx::secrets_mount_pattern` reads (and, transitively,
        // whether the boot-verified backend was actually opened above) — so
        // discovery's `secrets-management` token and the data plane's own mount
        // check can't drift from the engine or from each other.
        secrets_mount: crate::secrets::secrets_mount_pattern_from_env(),
        // Schedules/subscriptions (ADR-0045): registry reloaded from the SAME
        // store the executor persists to (`registrations.json` beside
        // `deployments.json`), bounds from env.
        regs: Arc::new(registrations::RegState::from_env(store.clone())),
        sub_token_mint_rate: sub_tokens::MintRateLimiter::new(),
        sub_tokens_enabled,
        mcp_enabled,
        // ADR-0087 D3 / ADR-0094 D4: the SAME boot-verified backend handle the
        // engine got above, so the splice resolves through one backend and one
        // boot check — and only ever in this process.
        secrets_backend: secrets_backend.clone(),
        principal_inflight: Arc::new(principal_inflight),
        // ADR-0094 D8: `None` unless the interlock above admitted the feature.
        // Discovery's token and `RouteContext::mediated_call` both read THIS
        // field, so the advert can never drift from the behavior.
        egress,
        http_verbs,
    });

    // The install layout (release.md 5.1) is fixed for the process; say which one this is before
    // the bootstrap reads it through `BootPaths::from_env`.
    match install_layout::layout() {
        install_layout::Layout::Installed { share } => println!("layout: installed (share {})", share.display()),
        install_layout::Layout::Checkout { cwd, why } => {
            println!("layout: checkout (cwd {})", cwd.display());
            if let Some(why) = why {
                tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: install layout is checkout: {why}");
            }
        }
    }

    // Bootstrap (demo verbs, JS/Python runners + examples, rendered docs) — the
    // whole sequence lives in `bootstrap_all` so the operator clean-reset
    // (ADR-0047) re-runs exactly what startup ran.
    bootstrap_all(&state);

    // The runners are code blobs again now, so every stored blob that no row, deployment or runner
    // names is a leftover (an overwrite or crash before blobs were reclaimed, a snapshot's orphans).
    // No other process exists yet, hence no pin.
    match state.store.reclaim_unreferenced_blobs() {
        Ok(r) if r.blobs > 0 => tracing::info!(
            target: telemetry::facade::TARGET_BOOT,
            "reclaimed {} unreferenced blobs ({} bytes)",
            r.blobs,
            r.bytes
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "warning: cannot reclaim unreferenced blobs: {e}"
        ),
    }

    // Cross-node sync (ADR-0050): start this node's PostgreSQL LISTEN loops — event
    // fan-out, deployment-registry propagation, and registration (schedule/subscription)
    // reconcile — so a publish/deploy/registration on any PEER node converges here. No-op
    // (absent) in-process. Started AFTER bootstrap so this node's own bootstrap writes
    // don't round-trip through it (each loop reconciles from the shared store on connect).
    if let Some(spawn_listeners) = listeners {
        spawn_listeners(state.event_bus.clone(), state.exec.clone(), state.regs.clone());
    }

    // Schedules + subscriptions firing loops (ADR-0045). The schedule timer
    // sweeps ~1s for due schedules (RESTACT_DISABLE_SCHEDULES kills it +
    // registration); subscription delivery tails the event bus's global tap
    // (killed with everything else by RESTACT_DISABLE_EVENTS). Each firing runs
    // through the Executor seam under the registrant's attenuated authority.
    if state.regs.schedules_enabled {
        println!("schedules: on (RESTACT_DISABLE_SCHEDULES=1 to disable)");
        registrations::spawn_schedule_loop(state.clone());
    } else {
        println!("schedules: off (RESTACT_DISABLE_SCHEDULES)");
    }
    if state.events_enabled {
        registrations::spawn_subscription_loop(state.clone());
    }
    // Replay-floor tombstones that can no longer withhold anything (ADR-0158 D4): swept at boot, then hourly.
    // Whether or not events are served, since a delete writes one either way.
    replay_floor::spawn_sweeper(state.store.clone(), state.event_bus.clone(), state.coordinator.clone());
    // Interval checkpoints (ADR-0048): inert unless
    // RESTACT_CHECKPOINT_INTERVAL_SECS is a positive integer.
    // Set right after the shutdown signal, so no interval tick starts a checkpoint once the host
    // is stopping (ADR-0125 D5).
    let (checkpoint_stop_tx, checkpoint_stop_rx) = tokio::sync::watch::channel(false);
    checkpoint::spawn_checkpoint_loop(state.clone(), checkpoint_stop_rx);

    // Captured BEFORE `state` moves into `build_router` below — `cors_layer`
    // needs both to fully verify a sub-token bearer (H2), the same source
    // `authenticate_request` itself reads.
    let cors_jwt_secret = state.jwt_secret.clone();
    let state_host_configured = state.host_allowlist.is_configured();
    let state_auth_configured = state.auth_configured();
    let admin_lock_for_shutdown = state.admin_lock.clone();
    let cors_trusted_headers = state.trusted_headers.clone();
    let app = build_router_with(state, custom_routes, builtin_site);

    // Cross-Origin Resource Sharing (ADR-0041). OFF by default: with no
    // `RESTACT_CORS_ALLOW_ORIGIN` the host emits no CORS headers, preserving the
    // same-origin-only posture (the bundled site + playground call the API
    // same-origin, so they never need it). Enable it ONLY when a browser client
    // served from another origin must call the API directly. Safe to enable
    // because the host authenticates with bearer tokens, not ambient cookies: we
    // never set `allow_credentials`, so no credentials are reflected and CORS
    // grants no new authority (an attacker page could already make these requests
    // from a non-browser client — CORS only governs whether a *browser* lets the
    // page read the response). `*` therefore stays legal.
    let app = if let Some(cors) = cors_layer(&cors_origins, cors_jwt_secret, cors_trusted_headers) {
        app.layer(cors)
    } else {
        app
    };

    // Outer hardening layers (env-tunable; 0 disables). The concurrency cap is
    // applied OUTERMOST so excess requests queue before any work; the timeout
    // bounds total client-visible request time (the in-process backend otherwise
    // relies solely on the per-verb epoch deadline). BP-M1.
    let request_timeout_ms = env_u64("RESTACT_REQUEST_TIMEOUT_MS", 60_000);
    let max_inflight = env_u64("RESTACT_MAX_INFLIGHT", 256) as usize;
    let app = if request_timeout_ms > 0 {
        // A custom timeout instead of tower_http's blanket one, so a long-lived SSE
        // subscribe (a bare-object GET with Accept: text/event-stream, ADR-0039) is
        // EXEMPT from the deadline — otherwise the outer timeout would cut it every
        // RESTACT_REQUEST_TIMEOUT_MS (a browser EventSource reconnects, but it
        // churns). The exemption is scoped to the actual subscribe path
        // (`is_sse_subscribe`, M2.1) so a verb invocation can't bypass the deadline
        // by spoofing the Accept header. Everything else is bounded (504 on elapse).
        let dur = std::time::Duration::from_millis(request_timeout_ms);
        // M2: only exempt the SSE subscribe path when eventing is actually ENABLED.
        // With `RESTACT_DISABLE_EVENTS` set, an `Accept: text/event-stream` GET falls
        // through to accessor/data-plane handling instead of a long-lived stream, so
        // it MUST stay bounded by the request timeout like any other request.
        let events_on = events_enabled();
        app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| async move {
                // restact#215(a): a HARD deadline on the whole request-body transfer, on
                // EVERY route including the SSE-subscribe shape that is exempt from the
                // timeout below (`handle_v1` still buffers its body, so a trickled body
                // would otherwise hold a global concurrency permit indefinitely).
                // A cut body is flagged so the response is the 408 `timeout` problem, not axum's
                // 400 text/plain extractor rejection.
                let body_cut = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let req = req.map({
                    let body_cut = body_cut.clone();
                    move |b| {
                        use http_body_util::BodyExt;
                        axum::body::Body::new(
                            tower_http::timeout::DeadlineBody::new(dur, b).map_err(move |e| {
                                if e.is::<tower_http::timeout::TimeoutError>() {
                                    body_cut.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                e
                            }),
                        )
                    }
                });
                // ADR-0125 D5: a checkpoint's copy can outlast the deadline, and the caller
                // should get the real result; the body deadline above still applies.
                let exempt_checkpoint = req.method() == axum::http::Method::POST
                    && req.uri().path() == "/admin/checkpoint";
                let mut outer_elapsed = false;
                let resp = if exempt_checkpoint || (events_on && is_sse_subscribe(&req)) {
                    next.run(req).await
                } else {
                    match tokio::time::timeout(dur, next.run(req)).await {
                        Ok(resp) => resp,
                        Err(_) => {
                            outer_elapsed = true;
                            problem(
                                StatusCode::GATEWAY_TIMEOUT,
                                "timeout",
                                "request exceeded the deadline".into(),
                                "/v1",
                            )
                        }
                    }
                };
                // A body still arriving when the outer deadline also elapsed is still a body cut.
                if body_cut.load(std::sync::atomic::Ordering::Relaxed)
                    && (outer_elapsed || resp.status().is_client_error())
                {
                    // Keep the CORS headers the inner layer put on the replaced response, so a
                    // browser client can read the 408.
                    let mut cut = problem(
                        StatusCode::REQUEST_TIMEOUT,
                        "timeout",
                        "request body exceeded the deadline".into(),
                        "/v1",
                    );
                    for (k, v) in resp.headers() {
                        if k.as_str().starts_with("access-control-") || k == axum::http::header::VARY {
                            cut.headers_mut().append(k.clone(), v.clone());
                        }
                    }
                    return cut;
                }
                resp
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
    let addr = bind_setting;
    // A host name that resolves to several addresses would bind only the first one that works and
    // skip the rest silently (restact#555), so it is refused; an IP literal resolves to one address.
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host(&addr).await?.collect();
    let bind_to = match single_bind_address(&addr, &resolved) {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            std::process::exit(1);
        }
    };
    let listener = tokio::net::TcpListener::bind(bind_to).await?;
    // ADR-0117 D2, authoritative: the address actually bound (covers a name such as
    // `localhost:8080`), before the boot line and before serving.
    if origin_guard::bind_requires_allowlist(&listener.local_addr()?) && !state_host_configured {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{}", origin_guard::bind_refusal(&addr));
        std::process::exit(1);
    }
    // restactd#998, authoritative: the address bound and the authentication the host parsed.
    if origin_guard::unauthenticated_bind_refused(&listener.local_addr()?, state_auth_configured, allow_unauthenticated_bind) {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{}", origin_guard::unauthenticated_bind_refusal(&addr));
        std::process::exit(1);
    }
    if origin_guard::bind_requires_allowlist(&listener.local_addr()?) && !state_auth_configured {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "{}", origin_guard::unauthenticated_bind_warning(&listener.local_addr()?));
    }
    // Report the address the OS ACTUALLY bound, via
    // `listener.local_addr()`, never the configured `addr` string verbatim. For a canonical IP
    // literal with a fixed port (`127.0.0.1:8080`, `[::1]:8080`) the two print byte-identically
    // (pinned by `f_port_fixed_bind_boot_line_is_byte_identical_to_today`). A host name that
    // resolves to one address (`RESTACT_BIND=somehost:8080`) is bound as that address, and the line
    // prints that address; a name with several addresses is refused above. `<host>:0` asks the OS
    // for a port, so printing the literal `:0` back would be a port no caller could dial.
    let bound_addr = listener.local_addr()?;
    // ADR-0118 D11: one boot line when same-level pairs resolve differently since D8. The count
    // runs off the serving path, on a blocking thread, and prints when it finishes; the audit
    // (`restactd audit ancestry`) lists the pairs.
    // Dropped when `serve` returns, before the runtime is, so a stop never waits for the count.
    let count_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _stop_count = StopOnDrop(count_stop.clone());
    tokio::task::spawn_blocking(move || {
        if let Some(flipped) = precedence_registry.precedence_change_count(&count_stop) {
            if flipped > 0 {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "warning: {flipped} same-level pattern pairs are won by the leftmost literal where literal count alone would tie or pick the other route; run restactd audit ancestry to list them"
                );
            }
            // Last, so a reader that sees it has seen the warning (the tests wait on it).
            tracing::debug!(target: telemetry::facade::TARGET_BOOT, "precedence count finished: {flipped}");
        }
    });
    println!("REST:ACT host on http://{bound_addr}");
    if let Some(lock) = &data_dir_lock {
        lock.mark_serving();
    }
    // `run` holds the lock past this function (see `lock_out`), so the directory stays locked until the
    // drain is over; the shutdown future holds a second handle only to rewrite the holder text.
    let stopping_lock = data_dir_lock.clone();
    // Connect info: the delegation token endpoints rate-limit per source address
    // (ADR-0109 D3), and the TCP peer is the only source this host trusts.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = checkpoint_stop_tx.send(true);
        if let Some(lock) = &stopping_lock {
            lock.mark_stopping();
        }
    })
        .await?;
    // ADR-0125 D5: a checkpoint task that is still copying finishes before the process exits. The
    // wait has no cap: the copy is blocking work the runtime waits for anyway.
    admin_lock_for_shutdown.wait_idle().await;
    println!("shutdown complete");
    Ok(())
}

/// The one address `RESTACT_BIND` resolves to, or the refusal text: none, or several (restact#555).
fn single_bind_address(setting: &str, resolved: &[std::net::SocketAddr]) -> Result<std::net::SocketAddr, String> {
    match resolved {
        [one] => Ok(*one),
        [] => Err(format!("RESTACT_BIND={setting} resolves to no address")),
        many => Err(format!(
            "RESTACT_BIND={setting} resolves to {} addresses ({}); use an IP literal such as 127.0.0.1:PORT or [::1]:PORT",
            many.len(),
            many.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Build the application router and bind the shared state. Extracted from `main`
/// so the in-crate HTTP tests can drive the exact same route table + dispatch
/// via `ServiceExt::oneshot` without binding a socket. The outer hardening layers
/// (request timeout, global concurrency cap) wrap the value `main` gets back.
/// Readiness probe (ADR-0050 / review 4B-H3): 200 when the backing store is reachable,
/// 503 when it is not — so a load balancer / k8s readiness probe drains a node whose
/// PostgreSQL link is down instead of routing requests it would fail-open. The store ping
/// is synchronous (it bridges to sqlx), so run it off the reactor.
async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    let store = state.store.clone();
    match tokio::task::spawn_blocking(move || store.ping()).await {
        Ok(Ok(())) => (StatusCode::OK, "ready\n").into_response(),
        Ok(Err(e)) => {
            tracing::warn!(
                target: telemetry::facade::LOG_READYZ,
                "{} store_unreachable err={e}",
                telemetry::facade::LOG_READYZ
            );
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "backing store is unreachable".into(),
                "",
            )
        }
        Err(_) => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "readiness check failed".into(),
            "",
        ),
    }
}

/// Build the application router, choosing whether the built-in static site +
/// `repo_doc` fallback are mounted (ADR-0106). `build_router` (below) is a thin
/// wrapper that passes `false`, so its nine existing test call sites keep
/// exercising the production default; only `serve()` passes the builder's own
/// [`HostBuilder::builtin_site`] flag.
pub(crate) fn build_router_with(
    state: Arc<AppState>,
    custom_routes: Vec<RouteSpec>,
    builtin_site: bool,
) -> axum::Router {
    // ADR-0109 D12: the grants API, the exchange and recognition are mounted
    // exactly when the host advertises `delegated-tokens` (it can sign and the
    // operator has not switched delegation off): one predicate, so the
    // advertisement, the routes and authentication cannot disagree.
    let grants_live = grants::delegation_live(&state);
    build_router_assembled(state, custom_routes, builtin_site, grants_live)
}

/// #863: PostgreSQL cannot store U+0000, so a URL path naming it (`%00` is the only spelling of a
/// decoded U+0000 in a path) is refused on every method and route. Only the path, never the query:
/// verb input travels in `?input=`. The detail does not echo the path.
async fn nul_path_guard(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if req.uri().path().contains("%00") {
        return problem(StatusCode::BAD_REQUEST, "invalid-input", "a URL path may not contain U+0000".into(), "");
    }
    next.run(req).await
}

/// [`build_router_with`] plus the one switch the delegation PRs move: whether
/// the grants API (`/v1/tokens/grants`, ADR-0109 D2) is mounted live or dark.
pub(crate) fn build_router_assembled(
    state: Arc<AppState>,
    custom_routes: Vec<RouteSpec>,
    builtin_site: bool,
    grants_live: bool,
) -> axum::Router {
    build_router_rooted(state, custom_routes, builtin_site, grants_live, None)
}

/// [`build_router_assembled`] with the directory the built-in site's `repo_doc`
/// fallback serves from. `None` (every production caller) is the process working
/// directory; tests pass a fixture tree.
pub(crate) fn build_router_rooted(
    state: Arc<AppState>,
    custom_routes: Vec<RouteSpec>,
    builtin_site: bool,
    grants_live: bool,
    repo_root: Option<std::path::PathBuf>,
) -> axum::Router {
    let mut router = axum::Router::new()
        .route(
            "/healthz",
            get(healthz)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        )
        // Readiness (ADR-0050 / review 4B-H3): liveness `/healthz` answers OK while the
        // HTTP listener is up; `/readyz` additionally probes the store (a `SELECT 1` on
        // PostgreSQL), so an orchestrator drains a node whose DB link is down instead of
        // routing to one that would fail-open. In-memory/filesystem stores are always ready.
        .route(
            "/readyz",
            get(readyz)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        );
    // ADR-0106 D1/D3/D7: the built-in static site (10 pages, the use-case
    // route, 3 assets, 6 example sources — `site::site_routes()`) is merged
    // ONLY when the switch is on, and BEFORE the custom-route loop below, so
    // a site-on collision with an embedder's own route still panics at the
    // same point it always has. Off by default: none of those paths exist,
    // and they are ordinary custom-route territory for an embedder.
    if builtin_site {
        router = router.merge(site::site_routes());
    }
    // Path-scoped sub-token mint (ADR-0092 D2): a strictly-attenuated,
    // read-only, single-prefix-confined, short-lived credential minted from an
    // authenticated caller's own authority. A static route, like `/v1/modules`
    // (it shadows an object literally named `tokens`), mounted unless the
    // operator set `RESTACT_SUB_TOKENS` off (restact#186). The switch gates
    // minting only; an issued sub-token still verifies.
    if state.sub_tokens_enabled {
        router = router.route(
            "/v1/tokens/sub",
            post(sub_tokens::mint_sub_token)
                .options(sub_tokens::options_mint_sub_token)
                .fallback(sub_tokens::mint_not_allowed),
        );
    } else {
        // Off: the path stays reserved. Every method answers 404 here instead of
        // falling through to the `/v1/{*path}` data plane, where a deployed
        // `tokens/...` accessor could capture a client's bearer posted to the
        // well-known mint path.
        router = router.route("/v1/tokens/sub", axum::routing::any(site::not_found));
    }
    router = router
        .route(
            "/.well-known/restact",
            get(discovery)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        )
        // The generated OpenAPI 3.1 document for the live surface (ADR-0054),
        // advertised as `service.openapi`. Unauthenticated, like discovery.
        .route(
            "/openapi.json",
            get(openapi_doc::openapi_json)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        )
        // The object collection (the noun; ADR-0028): `GET /v1` lists the caller's
        // readable objects; `OPTIONS /v1` advertises the methods. Distinct from
        // `/v1/modules` and the `/v1/{*path}` catch-all (which needs ≥1 segment),
        // so there's no route overlap.
        .route(
            "/v1",
            get(list_objects_handler)
                .options(|| async { options_response(COLLECTION_METHODS) })
                .fallback(|| async { not_allowed(COLLECTION_METHODS) }),
        )
        .route(
            "/v1/modules",
            post(upload_module)
                .options(|| async { options_response(MODULES_METHODS) })
                .fallback(|| async { not_allowed(MODULES_METHODS) }),
        )
        // Catch-all for `/v1/<obj>:<verb>` (invocation: GET function / POST
        // action) and `/v1/<obj>:<verb>/<property>` (the code/policy/meta
        // management plane: GET/PUT/DELETE). One dispatcher, by method + shape.
        .route(
            "/v1/{*path}",
            get(handle_v1)
                .head(handle_v1)
                .post(handle_v1)
                .put(handle_v1)
                .patch(handle_v1)
                .delete(handle_v1)
                .options(handle_v1),
        )
        // Asynchronous operation resources (AIP-151): poll with GET, cancel with DELETE.
        // Owner-scoped listing beside the item route (ADR-0049).
        .route(
            "/operations",
            get(invoke::list_operations)
                .options(|| async { options_response(OPS_COLLECTION_METHODS) })
                .fallback(|| async { not_allowed(OPS_COLLECTION_METHODS) }),
        )
        .route(
            "/operations/{id}",
            get(get_operation)
                .delete(cancel_operation)
                .options(|| async { options_response(OPS_ITEM_METHODS) })
                .fallback(|| async { not_allowed(OPS_ITEM_METHODS) }),
        )
        // Operator clean-reset (ADR-0047): opt-in via RESTACT_ADMIN_RESET; the
        // `off_gate` layer 404s every method when unconfigured (deny-by-default —
        // indistinguishable from no route, OPTIONS included).
        // The gate wraps the method router from outside (`route_service`): a layer inside it
        // would let axum stamp `Allow` on the 404, leaking the route while it is off.
        .route_service(
            "/admin/reset",
            tower::Layer::layer(
                &axum::middleware::from_fn_with_state(state.clone(), admin::off_gate),
                post(admin::admin_reset)
                    .options(|| async { options_response(ADMIN_METHODS) })
                    .fallback(|| async { not_allowed(ADMIN_METHODS) })
                    .with_state(state.clone()),
            ),
        )
        // Operator reown (ADR-0111): opt-in via RESTACT_ADMIN_REOWN; gated the same way.
        .route_service(
            "/admin/reown",
            tower::Layer::layer(
                &axum::middleware::from_fn_with_state(state.clone(), admin_reown::off_gate),
                post(admin_reown::admin_reown)
                    .options(|| async { options_response(ADMIN_METHODS) })
                    .fallback(|| async { not_allowed(ADMIN_METHODS) })
                    // The body cap applies only when the route is ON (the outer gate answers
                    // 404 first when it is off), so an oversized body is never buffered.
                    .layer(axum::extract::DefaultBodyLimit::max(admin_reown::MAX_BODY_BYTES))
                    .with_state(state.clone()),
            ),
        )
        // Durable checkpoint (ADR-0048): opt-in via RESTACT_ADMIN_CHECKPOINT; gated the same way.
        .route_service(
            "/admin/checkpoint",
            tower::Layer::layer(
                &axum::middleware::from_fn_with_state(state.clone(), checkpoint::off_gate),
                post(checkpoint::admin_checkpoint)
                    .options(|| async { options_response(ADMIN_METHODS) })
                    .fallback(|| async { not_allowed(ADMIN_METHODS) })
                    .with_state(state.clone()),
            ),
        )
        // Schedules + topic subscriptions as registered resources (ADR-0045):
        // owner-scoped collections, like the operations above. Static routes, so
        // they shadow objects literally named `schedules`/`subscriptions` (the
        // `modules` precedent).
        .route(
            "/v1/schedules",
            post(registrations::create_schedule)
                .get(registrations::list_schedules)
                .options(registrations::options_collection)
                .fallback(registrations::collection_not_allowed),
        )
        .route(
            "/v1/schedules/{id}",
            get(registrations::schedule_item)
                .delete(registrations::schedule_item)
                .options(registrations::options_item)
                .fallback(registrations::item_not_allowed),
        )
        .route(
            "/v1/subscriptions",
            post(registrations::create_subscription)
                .get(registrations::list_subscriptions)
                .options(registrations::options_collection)
                .fallback(registrations::collection_not_allowed),
        )
        .route(
            "/v1/subscriptions/{id}",
            get(registrations::subscription_item)
                .delete(registrations::subscription_item)
                .options(registrations::options_item)
                .fallback(registrations::item_not_allowed),
        );
    // ADR-0109 D12: the grants API and the exchange are reserved paths. Static
    // routes beside the `/v1/{*path}` wildcard, like `/v1/tokens/sub`, so an
    // object can never be created where they will live. Dark (every method,
    // `404`) until delegation is advertised.
    router = router.merge(if grants_live { grants::live_routes() } else { grants::dark_routes() });
    // ADR-0106 D4: the site's own `repo_doc` fallback — curated read-only
    // access to in-repo docs (the OpenAPI
    // extension, examples, conformance, WIT) so the static site's
    // `../openapi/`, `../conformance/`, etc. links resolve same-origin. Safelisted
    // top-level dirs only, with canonicalized containment. Mounted only when
    // the site is on; a site-less host gets `site::not_found`, the SAME
    // problem+json shape `repo_doc` already gives for any path outside its
    // safelist (`site::not_found_response`), so a client cannot tell "site
    // off" from "no such resource". Both accept any method, like today's
    // `repo_doc`.
    router = if builtin_site {
        router.fallback(move |uri: axum::http::Uri| {
            let root = repo_root.clone();
            async move { site::repo_doc_in(root, uri).await }
        })
    } else {
        router.fallback(site::not_found)
    };
    // axum's body-limit rejection is a bare text 413; answer it as the problem document every
    // other request-size refusal is. Layered here, before the embedder routes and the MCP facet
    // exist, so their own 413 bodies are never rewritten.
    router = router.layer(axum::middleware::from_fn(body_limit_problem_middleware));
    // Custom routes (ADR-0052 Phase 2): the non-`/v1` surfaces an embedder mounts via
    // `HostBuilder::register_route` (WebFinger, ActivityPub actor/inbox, …). Added
    // before DefaultBodyLimit + before state is baked in, so each sees the same
    // limits and the shared `AppState`. The stock host registers none (empty vec → no
    // change). A path that collides with a built-in route panics at build time (an
    // embedder error, surfaced loudly).
    for spec in custom_routes {
        router = router.route(&spec.path, custom_route_handler(spec.method, spec.handler));
    }
    // The optional remote MCP facet (ADR-0093): a no-op when `state.mcp_enabled`
    // is false (the default) — added at the same point as the custom routes
    // above, for the same reason (before DefaultBodyLimit + before state is
    // baked in, so it sees the same limits and the shared `AppState`).
    router = mcp_facet::mount(router, &state, grants_live);
    router
        // #863: innermost, so the transport guards keep precedence; refused before auth.
        .layer(axum::middleware::from_fn(nul_path_guard))
        // ADR-0117 D5: inside the `http.server` span (a refusal is traced), Host guard
        // first, then the cross-origin guard, then the handlers. Neither reads the body.
        .layer(axum::middleware::from_fn_with_state(state.clone(), origin_guard::cross_origin_guard))
        .layer(axum::middleware::from_fn_with_state(state.clone(), origin_guard::host_guard))
        // ADR-0100 D4: `http.server` is ROUTER-WIDE — "one
        // trace per inbound HTTP request" — applied here at the outermost
        // router (replacing the former `MethodRouter::layer` +
        // `fallback_service` pair scoped to `/v1/{*path}` + the doc-site
        // fallback only), so every route this function registers (the static
        // management plane, `/operations/*`, custom embedder routes, the MCP
        // facet, the unmatched-path fallback, …) gets exactly one span, with
        // `http.route` present only for a route axum actually matched (the
        // `MatchedPath` request-extension is inserted by axum's routing
        // BEFORE a router-level `.layer()` runs — see `MatchedPath`'s own
        // "Accessing `MatchedPath` via extensions" doc example, which uses
        // this exact `Router::layer` position — so it's visible here despite
        // sitting outside any single `.route()` call).
        .layer(axum::middleware::from_fn(http_server_span_middleware))
        // ADR-0109 D4: recognition is a property of THIS router,
        // carried on the request's task and never on the shared `AppState`, so
        // two routers built from one state keep their own.
        .layer(axum::middleware::from_fn(move |req, next: axum::middleware::Next| {
            DELEGATION_RECOGNISED.scope(grants_live, next.run(req))
        }))
        // Allow request bodies up to the module cap (axum defaults to 2 MiB),
        // so the explicit MAX_MODULE_BYTES check is the effective gate and
        // legitimate multi-MiB modules upload + oversized ones get a clean 413.
        .layer(axum::extract::DefaultBodyLimit::max(
            MAX_MODULE_BYTES + 2 * 1024 * 1024,
        ))
        .with_state(state)
}

fn body_too_large_problem() -> Response {
    problem(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload-too-large",
        "request body is over the size limit".into(),
        "",
    )
}

/// Rewrites a 413 that is not already a problem document (axum's `DefaultBodyLimit` rejection).
async fn body_limit_problem_middleware(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let resp = next.run(req).await;
    let is_problem = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/problem+json"));
    if resp.status() == StatusCode::PAYLOAD_TOO_LARGE && !is_problem {
        return body_too_large_problem();
    }
    resp
}

tokio::task_local! {
    /// ADR-0109 D4: whether the router serving this request recognises delegated
    /// tokens. Set by [`build_router_assembled`]'s layer; absent (outside any
    /// router, e.g. a direct call) reads as `false`, the refusing default.
    static DELEGATION_RECOGNISED: bool;
}

/// Does the router serving the current request recognise delegated tokens?
pub(crate) fn delegation_recognised() -> bool {
    DELEGATION_RECOGNISED.try_with(|v| *v).unwrap_or(false)
}

/// Run `fut` as a request served by a router whose recognition is `recognised`
/// (for a facet whose handler runs on a task of its own, such as `/mcp`).
pub(crate) async fn with_delegation_recognised<F: std::future::Future>(
    recognised: bool,
    fut: F,
) -> F::Output {
    DELEGATION_RECOGNISED.scope(recognised, fut).await
}

/// The production default: the built-in site off (ADR-0106 D1). Kept as its
/// own entry point for its nine existing test call sites (`http_tests` ×6,
/// `spans_tests` ×2, `mcp_facet` ×1) — `serve()` calls `build_router_with`
/// directly with the builder's own flag, so this wrapper has no non-test
/// caller any more.
#[cfg(test)]
fn build_router(state: Arc<AppState>, custom_routes: Vec<RouteSpec>) -> axum::Router {
    build_router_with(state, custom_routes, false)
}

/// The `http.server` middleware span (ADR-0100 D4): method + matched route
/// template, `http.route` present only when [`axum::extract::MatchedPath`]
/// resolved (absent on an unmatched/fallback path — the `MatchedPath` docs'
/// own "Accessing `MatchedPath` via extensions" pattern, read BEFORE
/// `next.run` consumes the request). Status is recorded on the way out.
/// Bounds `http.request.method` to a fixed set for metric cardinality (D5) —
/// an arbitrary custom method string is folded into `"_OTHER"`, mirroring
/// the semconv guidance the span-side field already follows loosely.
fn http_method_label(m: &Method) -> &'static str {
    match *m {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "_OTHER",
    }
}

async fn http_server_span_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use tracing::Instrument as _;
    let metric_start = std::time::Instant::now();
    let method = req.method().as_str().to_string();
    let method_label = http_method_label(req.method());
    let scheme = req.uri().scheme_str().unwrap_or("http").to_string();
    let scheme_label: &'static str = if scheme == "https" { "https" } else { "http" };
    // The raw `Host` header value is validated by
    // `telemetry::facade::server_address` (host[:port] grammar, ≤ 253 bytes)
    // BEFORE it ever reaches a span field — an unparsed/oversized/userinfo-
    // carrying Host header leaves `server.address` absent, never truncated
    // or recorded verbatim.
    let raw_host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let validated_address = telemetry::facade::server_address(&raw_host).map(str::to_string);
    let matched_route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|m| m.as_str().to_string());
    let span = telemetry::facade::http_server_span(&method, &scheme);
    if let Some(route) = &matched_route {
        telemetry::facade::record_http_route(&span, route);
    }
    if let Some(address) = &validated_address {
        telemetry::facade::record_server_address(&span, address);
    }
    // ADR-0100 review B2: `active`'s `Drop` is the ONLY thing that must run on
    // every exit path, including a client abort — when the peer disconnects
    // while this future is still awaiting `next.run(req).await`, hyper drops
    // the whole in-flight service future rather than letting it run to
    // completion, so any code written to run "after the `.await`" (the
    // pre-fix shape here) silently never executes. `active` is constructed
    // INSIDE the instrumented async block (so it is dropped when THAT
    // future is dropped, not merely when this outer fn returns) and released
    // explicitly on the normal-completion path; the ruling is explicit that
    // an aborted request records NO duration point (never a status-less one)
    // — `active`'s `Drop` decrements the gauge and stops, nothing else.
    async move {
        let mut active = HttpActiveGuard::new(method_label, Some(scheme_label));
        let resp = next.run(req).await;
        let status = resp.status().as_u16();
        telemetry::facade::record_http_status(&tracing::Span::current(), status);
        active.release();
        telemetry::facade::record_http_duration(
            method_label,
            matched_route.as_deref(),
            status,
            Some(scheme_label),
            metric_start.elapsed().as_secs_f64(),
        );
        resp
    }
    .instrument(span)
    .await
}

/// ADR-0100 review B2: `http.server.active_requests`'s `+1`/`-1` pairing,
/// made abort-safe with a drop guard — `Self::new` records `+1`; `release`
/// (the normal-completion path) records `-1` and marks itself done so `Drop`
/// is a no-op; a `Drop` that runs WITHOUT a prior `release` (the future was
/// cancelled mid-request) records the same `-1` and, deliberately, nothing
/// else — no duration point for a request that never finished.
struct HttpActiveGuard {
    method: &'static str,
    scheme: Option<&'static str>,
    released: bool,
}

impl HttpActiveGuard {
    fn new(method: &'static str, scheme: Option<&'static str>) -> Self {
        telemetry::facade::record_http_active(1, method, scheme);
        Self { method, scheme, released: false }
    }

    fn release(&mut self) {
        if !self.released {
            telemetry::facade::record_http_active(-1, self.method, self.scheme);
            self.released = true;
        }
    }
}

impl Drop for HttpActiveGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Build an axum [`MethodRouter`] that adapts a [`RouteHandler`] (ADR-0052 Phase 2): it
/// reads the request into a [`RouteContext`], runs the (synchronous, possibly blocking)
/// handler on the blocking pool, and maps its [`RouteResponse`] back to an HTTP response.
fn custom_route_handler(
    method: Method,
    handler: RouteHandler,
) -> axum::routing::MethodRouter<Arc<AppState>> {
    use axum::routing::{on, MethodFilter};
    // `register_route` only admits methods `MethodFilter` can express; the `GET` fallback
    // is therefore unreachable for registered routes (defensive, not a downgrade path).
    let filter = MethodFilter::try_from(method).unwrap_or(MethodFilter::GET);
    on(
        filter,
        move |State(state): State<Arc<AppState>>, req: axum::extract::Request| {
            let handler = handler.clone();
            async move {
                let (parts, body) = req.into_parts();
                // A sub-token has no authority on any custom route (refused below,
                // before the handler runs), and a request that presents a credential
                // which fails verification is refused here with the same `401` body
                // `/v1` answers. A request with no credential runs as anonymous. This
                // one resolution is also the principal `RouteContext::mediated_call`
                // spends.
                let (principal, deleg) = match authenticate_in_span(&state, &parts.headers).await {
                    Ok(x) => x,
                    Err(refusal) => {
                        // A bearer naming the delegated audience: a router that
                        // recognises delegation answers the surface refusal (`403`);
                        // one that does not answers the authentication refusal.
                        if bearer_token(&parts.headers).is_some_and(auth::names_delegated_aud)
                            && delegation_recognised()
                        {
                            return delegation::bound(
                                parts.uri.path(),
                                "a delegated token may not use this surface",
                            );
                        }
                        return refusal;
                    }
                };
                // ADR-0100 C.8 (D8 (iv)): this IS the authorizing resolution
                // for every custom route — an adopted-or-linked traceparent here
                // covers the whole D8 surface for this site. A failed credential
                // never gets this far (refused above), so it neither parents nor
                // links.
                telemetry::decide_graft(
                    parts.headers.get("traceparent").and_then(|v| v.to_str().ok()),
                    !principal.is_anonymous(),
                );
                if let Some(resp) = sub_tokens::deny_unscoped(&principal, parts.uri.path()) {
                    return resp;
                }
                // ADR-0109 D7: embedder custom routes are refused under delegation.
                // The host cannot know what a handler touches. The refusal keys on
                // the delegation record, never on the principal: an anonymous
                // principal carries no record, so the principal alone could not tell
                // a delegated caller.
                if let Some(resp) = delegation::deny_surface(&deleg, parts.uri.path()) {
                    return resp;
                }
                // Bound the body read; an oversized body is a clean 413, not a silently
                // empty request fed to the handler (B3).
                let bytes = match axum::body::to_bytes(body, MAX_MODULE_BYTES + 2 * 1024 * 1024)
                    .await
                {
                    Ok(b) => b,
                    Err(_) => return body_too_large_problem(),
                };
                let headers: Vec<(String, String)> = parts
                    .headers
                    .iter()
                    .filter_map(|(k, v)| {
                        v.to_str().ok().map(|s| (k.as_str().to_ascii_lowercase(), s.to_string()))
                    })
                    .collect();
                let rc = RouteContext {
                    exec: RouteExecutor::new(&state, principal.clone()),
                    state: state.clone(),
                    principal,
                    method: parts.method.as_str().to_string(),
                    path: parts.uri.path().to_string(),
                    query: parts.uri.query().unwrap_or("").to_string(),
                    headers,
                    body: bytes.to_vec(),
                };
                // The handler runs on the blocking pool (it may `block_on`). A panic →
                // 500; a returned `Err(RouteError)` → an RFC 9457 problem.
                //
                // ADR-0100 D4: carries the calling task's span AND dispatch across
                // the `spawn_blocking` hop (see `invoke.rs::run_wasm_blocking`'s
                // longer comment on why both are needed) — an embedder's route
                // handler may reach `RouteContext::mediated_call`, which creates
                // `restact.egress.call`.
                let carry_span = tracing::Span::current();
                let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
                let resp = match tokio::task::spawn_blocking(move || {
                    tracing::dispatcher::with_default(&carry_dispatch, || {
                        let _entered = carry_span.enter();
                        handler(rc)
                    })
                })
                .await
                {
                    Ok(Ok(resp)) => resp,
                    Ok(Err(e)) => {
                        let status = StatusCode::from_u16(e.status)
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                        return crate::http_util::problem(status, "route-error", e.detail, "");
                    }
                    Err(_) => RouteResponse::status(500, "route handler panicked"),
                };
                let mut builder = Response::builder()
                    .status(
                        StatusCode::from_u16(resp.status)
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    )
                    .header(CONTENT_TYPE, resp.content_type);
                for (k, v) in resp.headers {
                    builder = builder.header(k, v);
                }
                builder
                    .body(Body::from(resp.body))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        },
    )
}

/// Parse a `u64` env var, falling back to `default` if unset or unparseable.
/// `RESTACT_PG_OP_TIMEOUT_MS`, defaulting to the statement timeout plus five seconds.
pub(crate) fn pg_op_timeout_ms_from_env() -> u64 {
    env_u64("RESTACT_PG_OP_TIMEOUT_MS", env_u64("RESTACT_PG_STATEMENT_TIMEOUT_MS", 30_000).saturating_add(5_000))
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Is the boolean env var `key` truthy (`1`/`true`, case-insensitive)? The single source
/// of truth for the host's on/off flags, so they all parse identically.
fn env_bool(key: &str) -> bool {
    std::env::var(key)
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true"
        })
        .unwrap_or(false)
}

/// Is eventing enabled? The SAME flag (`RESTACT_DISABLE_EVENTS`) that suppresses the
/// discovery `event-subscriptions` token and host auto-publish; when disabled the
/// SSE endpoint is inert too (M5 — a complete kill-switch).
pub(crate) fn events_enabled() -> bool {
    // Boot refuses a value `parse_switch` rejects, so the fallback is never reached on a
    // serving host; every reader of this switch goes through here.
    !env_switch("RESTACT_DISABLE_EVENTS").unwrap_or(false)
}

/// Is this request the SSE subscribe path (M2.1)? Only a `GET` on a BARE object
/// path (`/v1/<obj>`, no `:verb`) with `Accept: text/event-stream` is content-
/// negotiated into a long-lived event stream (`sse_subscribe`, checked before any
/// accessor dispatch), and only that is exempt from the request timeout. A colon
/// (raw `:` or percent-encoded `%3a`) in the path means a verb invocation, which is
/// NOT a stream and MUST stay bounded — so a spoofed `Accept` on a slow verb can no
/// longer bypass the deadline.
fn is_sse_subscribe(req: &axum::extract::Request) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let accepts_stream = req
        .headers()
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/event-stream"))
        .unwrap_or(false);
    if !accepts_stream {
        return false;
    }
    match req.uri().path().strip_prefix("/v1/") {
        Some(rest) => !rest.contains(':') && !rest.to_ascii_lowercase().contains("%3a"),
        None => false,
    }
}

/// Build the env-gated CORS layer (ADR-0041), or `None` when CORS is off.
///
/// Returns `None` (CORS disabled, same-origin-only) when `RESTACT_CORS_ALLOW_ORIGIN`
/// is unset or empty. When set:
/// - `*` → allow **any** origin (`Any`).
/// - one or more origins (comma-separated) → allow exactly those (each parsed to a
///   `HeaderValue`; unparseable entries are dropped). An all-unparseable list still
///   yields a layer that simply matches no origin.
///
/// The method + request-header + exposed-header allowlists are fixed (they cover the
/// REST:ACT surface). `allow_credentials` is intentionally NEVER set: auth is by
/// bearer token, not cookies, so no credentials are reflected — which is what keeps
/// `*` legal (the CORS spec forbids `*` together with credentials).
fn cors_layer(
    cors_origins: &origin_guard::CorsOrigins,
    jwt_secret: Option<Vec<u8>>,
    trusted_headers: auth::TrustedHeaders,
) -> Option<tower_http::cors::CorsLayer> {
    use axum::http::header::{
        AUTHORIZATION, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, LOCATION,
    };
    use axum::http::HeaderName;
    use tower_http::cors::{AllowOrigin, CorsLayer};

    let origin = if matches!(cors_origins, origin_guard::CorsOrigins::Off) {
        return None;
    } else if matches!(cors_origins, origin_guard::CorsOrigins::Any) {
        // `*` already matches every origin including `null` (it is a literal
        // wildcard value, not a per-origin reflection — and never legal
        // alongside `allow_credentials`, which this layer never sets), so the
        // ADR-0092 D6 sub-token allowance needs no extra handling here.
        AllowOrigin::any()
    } else {
        // ADR-0092 D6: extend the operator's configured origin list with a
        // NARROW allowance for a path-scoped sub-token's `Origin: null`
        // cross-origin read (the opaque-origin sandboxIframe consumer,
        // ADR-0091) — WITHOUT requiring the operator to add "null" to
        // RESTACT_CORS_ALLOW_ORIGIN themselves (listing "null" is
        // pointless: ADR-0117 D3 never treats it as a listed origin). This predicate
        // only ever runs when the layer exists at all, i.e. when
        // RESTACT_CORS_ALLOW_ORIGIN is already configured to something (the
        // early `raw.is_empty()` return above is unchanged) — so a deployment
        // with CORS off entirely is byte-identical to before.
        let configured: Vec<HeaderValue> = match cors_origins {
            origin_guard::CorsOrigins::List(v) => v.clone(),
            _ => Vec::new(),
        };
        let secret = jwt_secret.clone();
        let trusted = trusted_headers.clone();
        AllowOrigin::predicate(move |origin_hdr, parts| {
            configured.iter().any(|o| o == origin_hdr)
                || sub_tokens::null_origin_allowed(origin_hdr, parts, secret.as_deref(), &trusted)
        })
    };

    let layer = CorsLayer::new()
        .allow_origin(origin)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        // Request headers a browser client may send on a REST:ACT call: bearer
        // auth, the body type, the idempotency key, and the conditional/prefer
        // headers the data + invocation planes honor.
        .allow_headers([
            AUTHORIZATION,
            CONTENT_TYPE,
            HeaderName::from_static("idempotency-key"),
            IF_MATCH,
            IF_NONE_MATCH,
            HeaderName::from_static("prefer"),
            // MOD-T7: an EventSource resuming a cross-origin SSE stream sends
            // `Last-Event-ID`; without it in the allow-list the preflight blocks resume.
            HeaderName::from_static("last-event-id"),
        ])
        // Response headers a browser client must be able to read: the ETag/Location
        // pair above, plus the ADR-0083 half-1 read-set headers a targeted-
        // invalidation client reads off a ui+json response (custom headers are not
        // CORS-safelisted, so a cross-origin fetch() cannot see them without this).
        .expose_headers([
            ETAG,
            LOCATION,
            HeaderName::from_static("restact-read-set"),
            HeaderName::from_static("restact-read-set-coarse"),
            HeaderName::from_static("restact-warning"),
        ]);
    // NB: no `.allow_credentials(true)` — see the call site in `run()`.

    Some(layer)
}

/// Read an optional string env var, treating unset *or* empty as absent.
/// restactd#998: every variable whose presence `check_auth_env` or `build_oidc_config` takes as an
/// intent to configure authentication.
const AUTH_ENV: [&str; 11] = [
    "RESTACT_JWT_SECRET",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "RESTACT_TRUSTED_ROLES_HEADER",
    "RESTACT_TRUSTED_SCOPES_HEADER",
    "RESTACT_TRUSTED_GROUPS_HEADER",
    "RESTACT_OIDC_ISSUER",
    "RESTACT_OIDC_JWKS_URL",
    "RESTACT_OIDC_AUDIENCE",
    "RESTACT_OIDC_JWT_HEADER",
    "RESTACT_OIDC_SUBJECT_CLAIM",
    "RESTACT_OIDC_JWKS_TTL_SECS",
];

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// Assemble the OIDC verifier config (ADR-0026 Phase 2) from `RESTACT_OIDC_*`.
/// `Ok(None)` (feature off) only when NO `RESTACT_OIDC_*` variable is set at all.
/// Setting any of them, even to an empty or whitespace value, is an intent to
/// configure OIDC, so the three required values (issuer, JWKS URL, audience:
/// audience validation is mandatory and never implied) must then all be
/// non-blank, the JWKS URL secure, the token header a legal header name, and the
/// TTL a number. Anything else is an `Err` (the host refuses to boot), never a
/// host with OIDC silently off. Messages name variables, never their values
/// (apart from the already-redacted JWKS URL and the offending header name).
fn build_oidc_config() -> Result<Option<oidc::OidcConfig>, String> {
    const VARS: [&str; 6] = [
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWKS_URL",
        "RESTACT_OIDC_AUDIENCE",
        "RESTACT_OIDC_JWT_HEADER",
        "RESTACT_OIDC_SUBJECT_CLAIM",
        "RESTACT_OIDC_JWKS_TTL_SECS",
    ];
    let mut any_set = false;
    for k in VARS {
        any_set |= env_set(k)?.is_some();
    }
    if !any_set {
        return Ok(None); // feature off
    }
    let nonblank = |k: &str| -> Result<Option<String>, String> {
        Ok(env_set(k)?.filter(|v| !v.trim().is_empty()))
    };
    let issuer = nonblank("RESTACT_OIDC_ISSUER")?;
    let jwks_url = nonblank("RESTACT_OIDC_JWKS_URL")?;
    let audience = nonblank("RESTACT_OIDC_AUDIENCE")?;
    let (Some(issuer), Some(jwks_url), Some(audience)) = (issuer.clone(), jwks_url.clone(), audience.clone())
    else {
        let missing: Vec<&str> = [
            ("RESTACT_OIDC_ISSUER", issuer.is_none()),
            ("RESTACT_OIDC_JWKS_URL", jwks_url.is_none()),
            ("RESTACT_OIDC_AUDIENCE", audience.is_none()),
        ]
        .iter()
        .filter(|(_, m)| *m)
        .map(|(k, _)| *k)
        .collect();
        return Err(format!(
            "need RESTACT_OIDC_ISSUER + RESTACT_OIDC_JWKS_URL + RESTACT_OIDC_AUDIENCE, missing {}",
            missing.join(", ")
        ));
    };
    // The JWKS is the crypto trust root: a plaintext fetch is MITM-able (an
    // on-path attacker substitutes signing keys and forges any token). Require
    // HTTPS, except explicit loopback for the dev/test harness.
    let Some(jwks_url) = secure_jwks_url(&jwks_url) else {
        // ADR-0100 D10: redact the URL (it may carry userinfo).
        let shown = crate::telemetry::redact_url(&jwks_url);
        return Err(format!(
            "RESTACT_OIDC_JWKS_URL must be https:// (or http://localhost for dev/test): a plaintext JWKS fetch is MITM-able and would substitute the crypto trust root (got '{shown}')"
        ));
    };
    // The token header must be a syntactically valid HTTP header name, or it
    // would silently never match and leave OIDC inert.
    let header = nonblank("RESTACT_OIDC_JWT_HEADER")?.unwrap_or_else(oidc::OidcConfig::default_header);
    if axum::http::HeaderName::try_from(header.to_ascii_lowercase()).is_err() {
        return Err(format!("RESTACT_OIDC_JWT_HEADER '{header}' is not a valid HTTP header name"));
    }
    let ttl_secs = match env_set("RESTACT_OIDC_JWKS_TTL_SECS")? {
        None => oidc::DEFAULT_JWKS_TTL_SECS,
        Some(v) => v
            .trim()
            .parse::<u64>()
            .map_err(|_| "RESTACT_OIDC_JWKS_TTL_SECS is not a whole number of seconds".to_string())?,
    };
    Ok(Some(oidc::OidcConfig {
        issuer,
        jwks_url,
        audience,
        header,
        subject_claim: nonblank("RESTACT_OIDC_SUBJECT_CLAIM")?
            .unwrap_or_else(oidc::OidcConfig::default_subject_claim),
        ttl_secs,
    }))
}

/// Read an env var that may be set to anything, empty included: `Ok(None)` when
/// unset, `Err` naming the variable when it is not valid Unicode (restact#415:
/// `.ok()` would silently read that as unset).
fn env_set(key: &str) -> Result<Option<String>, String> {
    match std::env::var(key) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{key} is not valid Unicode")),
    }
}

/// Parse a boolean switch value: `1`/`true`/`on`/`yes` are true and
/// `0`/`false`/`off`/`no` are false (trimmed, case-insensitive). Anything else,
/// empty included, is an `Err` naming the variable.
pub(crate) fn parse_switch(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        _ => Err(format!("{key} is not a boolean; use 1/true/on/yes or 0/false/off/no")),
    }
}

/// Read a boolean switch env var: unset is false, a bad value is an `Err`.
pub(crate) fn env_switch(key: &str) -> Result<bool, String> {
    env_set(key)?.map_or(Ok(false), |v| parse_switch(key, &v))
}

/// restact#433: the minimum HS256 secret length in bytes (RFC 7518 section 3.2).
const HS256_MIN_SECRET_BYTES: usize = 32;

/// restact#415: the shared-secret and trusted-header auth variables, checked as
/// one unit before any is used. A value that is set but unusable (non-Unicode, or
/// an empty/blank secret or identity header name) refuses boot, and so does a
/// roles/scopes/groups header without the identity header that gives it meaning.
/// Returns the HS256 secret.
fn check_auth_env() -> Result<Option<Vec<u8>>, String> {
    const SIBLINGS: [&str; 3] = [
        "RESTACT_TRUSTED_ROLES_HEADER",
        "RESTACT_TRUSTED_SCOPES_HEADER",
        "RESTACT_TRUSTED_GROUPS_HEADER",
    ];
    let secret = env_set("RESTACT_JWT_SECRET")?;
    if secret.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err("RESTACT_JWT_SECRET is set but empty; unset it or give it a value".into());
    }
    if let Some(s) = secret.as_deref() {
        if s.len() < HS256_MIN_SECRET_BYTES {
            return Err(format!(
                "RESTACT_JWT_SECRET is too short: an HS256 secret must be at least {HS256_MIN_SECRET_BYTES} bytes (the hash output size); generate one with `openssl rand -base64 32`"
            ));
        }
    }
    let identity = env_set("RESTACT_TRUSTED_IDENTITY_HEADER")?;
    if identity.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err("RESTACT_TRUSTED_IDENTITY_HEADER is set but blank; unset it or name the header".into());
    }
    for k in SIBLINGS {
        if env_set(k)?.is_some() && identity.is_none() {
            return Err(format!(
                "{k} is set without RESTACT_TRUSTED_IDENTITY_HEADER, which gives it meaning; set both or neither"
            ));
        }
    }
    Ok(secret.map(String::into_bytes))
}

/// Whether a JWKS URL is acceptable: `https://` always, or plaintext `http://`
/// only for explicit loopback (so the dev/test harness can serve JWKS locally
/// without TLS). A remote plaintext URL is refused — the JWKS is the trust root.
/// This checks the CONFIGURED url only — the first hop. It does not, and
/// cannot, re-check a URL the JWKS fetch is later redirected to; that is a
/// separate guard (`oidc.rs`'s agent pins `.redirects(0)` so no such second
/// hop exists to worry about — see its own doc comment).
///
/// Decided entirely by `url::Url::parse`. A hand-written string scan once did
/// this job and disagreed with `url::Url::parse` on what a URL's *authority* is
/// whenever the input carried a `#` fragment, a `?` query, or a literal `\`
/// before an `@`-delimited tail, so `http://evil.invalid#@127.0.0.1/` passed as
/// loopback-secure while the client dialed `evil.invalid` in the clear (a JWKS
/// MITM). Using the real parser closes that class for the first hop.
///
/// **Why the client dials a canonical string.** ureq 3 dials `http::Uri`'s
/// host, a different parser from `url::Url` with its own authority-splitting and
/// host-normalisation rules (`http://127.1/` and `http://0x7f.1/` are loopback
/// to `url` but unresolved names to `Uri`). So [`secure_jwks_url`] parses the
/// configured value ONCE with `url::Url` at boot, runs this check on that
/// value, and returns its `as_str()` serialization; that string is what the
/// provider dials and what error text is redacted against. The checked host and
/// the dialed host are then the same by construction, and anything `url` and
/// `Uri` would disagree on is already normalised away.
fn secure_jwks_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?; // unparseable → refused (fail-closed)
    let secure = match parsed.scheme() {
        "https" => true,
        "http" => parsed.host().is_some_and(|h| host_is_loopback(&h)),
        _ => false, // any other scheme (or none) → refused
    };
    secure.then(|| parsed.as_str().to_string())
}

#[cfg(test)]
fn jwks_url_is_secure(url: &str) -> bool {
    secure_jwks_url(url).is_some()
}

/// The definition of "loopback" [`jwks_url_is_secure`] uses, factored out so
/// the ADR-0100 hardening OpenBao plaintext-to-non-loopback WARN
/// (`secrets.rs`'s `open_openbao_backend`, ADR-0100 D2) shares the
/// SAME `url::Url`-parsed definition rather than a second hand-rolled scan —
/// exactly the class of bug (a naive `/`-splitting check reading a smuggled
/// `#@127.0.0.1` fragment as the host) `jwks_url_is_secure`'s own doc comment
/// documents for the JWKS case. `url` already normalizes a domain host to
/// lowercase ASCII, so the literal comparison below is case-insensitive by
/// construction; a trailing-dot FQDN (`localhost.`) is a DIFFERENT domain
/// string and is refused here, not inferred as an alias via DNS.
pub(crate) fn host_is_loopback(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => *d == "localhost",
        url::Host::Ipv4(addr) => addr.is_loopback(),
        url::Host::Ipv6(addr) => addr.is_loopback(),
    }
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
    tracing::info!(
        target: telemetry::facade::TARGET_LIFECYCLE,
        "shutdown signal received; draining in-flight requests"
    );
}

/// Build the executor a worker subprocess runs the verb tree on, over the SAME durable
/// backend the parent uses (ADR-0019 / ADR-0050 Phase 8). When `RESTACT_DATABASE_URL`
/// is set and this binary was built with the `postgres` feature, the worker shares the
/// parent's PostgreSQL database (a small migration-skipping pool — the parent already
/// migrated; no prune loop / event transport, since the parent owns those); otherwise
/// it opens an `FsStore` over `RESTACT_DATA_DIR`. The worker's quota ledger is always
/// the ephemeral default — `RESTACT_QUOTA_*` is stripped by the parent, which owns the
/// real ledger and debits the fuel the worker reports.
///
/// **The worker's coordinator is not the default one** (ADR-0072). `WasmtimeExecutor::new`
/// builds its own `InProcessCoordinator`, whose lock stripes are process-local — so a
/// worker built that way serializes its object writes against nothing, which is exactly
/// the defect this fix closes. It goes through `select_fs_coordinator` instead, the same
/// predicate the parent uses, so parent and workers contend on ONE set of locks. Note the
/// worker cannot see `RESTACT_ISOLATION` (`process_exec.rs` removes it before spawning),
/// which is why that predicate also keys on `RESTACT_WORKER`.
fn build_worker_executor(
    compile_cache: Option<compile_cache::CompileCacheConfig>,
    hook_allowance: Option<Vec<quota::HookAllowance>>,
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
    wasi_limits: wasi_limits::WasiLimits,
) -> anyhow::Result<WasmtimeExecutor> {
    #[cfg(feature = "postgres")]
    if let Some(url) = std::env::var("RESTACT_DATABASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
    {
        let pg::PgWorkerBackends { store, coordinator } = pg::connect_worker(&url, object_cap, storage_cap)?;
        let quotas = Arc::new(Quotas::for_worker(hook_allowance));
        // ADR-0071 A4: a worker only LOADS the server's page-token key; it never creates one.
        let key = page_token::worker_key(store.as_ref())?;
        return WasmtimeExecutor::with_backends_and_cache(store, coordinator, quotas, wasm_exec::StoreRole::Worker, compile_cache, key, wasi_limits);
    }
    let dir = std::env::var("RESTACT_DATA_DIR").map_err(|_| {
        anyhow::anyhow!("worker requires RESTACT_DATA_DIR or RESTACT_DATABASE_URL")
    })?;
    let store: Arc<dyn Store> = Arc::new(FsStore::open_for_worker(&dir, object_cap, storage_cap)?);
    let coordinator = select_fs_coordinator(
        Some(dir.as_str()),
        env_wants_cross_process_locks(Some(dir.as_str())),
        true,
        store.clone(),
    );
    let quotas = Arc::new(Quotas::for_worker(hook_allowance));
    let key = page_token::worker_key(store.as_ref())?;
    WasmtimeExecutor::with_backends_and_cache(store, coordinator, quotas, wasm_exec::StoreRole::Worker, compile_cache, key, wasi_limits)
}

/// The executor `restactd audit ancestry` reads through (ADR-0124): the store opened as a worker
/// opens it, but with the in-process coordinator whatever isolation the environment names (so no
/// `locks/` directory is created), an in-memory page-token key (the audit mints and checks no page
/// token, so it never reads `page-token.key` or the `host_keys` row), and no store directory
/// created. The caller has already checked a filesystem root.
pub(crate) fn build_audit_executor() -> anyhow::Result<WasmtimeExecutor> {
    let key = page_token::ephemeral_key()?;
    let quotas = Arc::new(Quotas::for_worker(None));
    #[cfg(feature = "postgres")]
    if let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) {
        let pg::PgWorkerBackends { store, .. } = pg::connect_audit(&url)?;
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()));
        return WasmtimeExecutor::with_backends_and_cache(store, coordinator, quotas, wasm_exec::StoreRole::Worker, None, key, wasi_limits::WasiLimits::default());
    }
    let dir = std::env::var("RESTACT_DATA_DIR").map_err(|_| anyhow::anyhow!("the audit requires RESTACT_DATA_DIR or RESTACT_DATABASE_URL"))?;
    let store: Arc<dyn Store> = Arc::new(FsStore::open(&dir)?);
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()));
    WasmtimeExecutor::with_backends_and_cache(store, coordinator, quotas, wasm_exec::StoreRole::Worker, None, key, wasi_limits::WasiLimits::default())
}

/// The auth switches the audit computes from its own environment, through the server's own
/// parsing (ADR-0124 D1: a command may read the variables the server reads). `Err` is what the
/// server would refuse to boot on.
pub(crate) fn audit_guard_env() -> Result<(bool, ancestry_guard::AncestryGuard), String> {
    let secret = check_auth_env()?;
    let oidc = build_oidc_config()?;
    let trusted = env_opt("RESTACT_TRUSTED_IDENTITY_HEADER").is_some();
    let auth = policy::auth_configured(secret.is_some(), oidc.is_some(), trusted);
    let (binding, _) = policy::resolve_object_binding(env_opt("RESTACT_OBJECT_BINDING").as_deref(), auth);
    let guard = ancestry_guard::AncestryGuard::from_config(auth, binding.is_coupled(), wasm_exec::policy_inheritance_from_env());
    Ok((auth, guard))
}

/// Worker process (ADR-0019): read one request from stdin, run it in this
/// process against the shared durable store, write the response to stdout
/// (stdout carries ONLY the response — all diagnostics go to stderr). `builder`
/// carries the embedder's native verbs so they resolve here as in the parent.
fn run_worker(builder: &HostBuilder) -> anyhow::Result<()> {
    use std::io::{Read, Write};

    // The ancestor-creation guard's switch comes from the parent only; a worker without it is a
    // broken spawn and refuses to start (stderr only: stdout carries the response).
    let ancestry_guard = ancestry_guard::AncestryGuard::for_worker(std::env::var("RESTACT_ANCESTRY_GUARD").ok().as_deref())
        .map_err(|m| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
            anyhow::anyhow!(m)
        })?;

    // The object cap comes from the parent only, like the guard's switch: it is always handed over
    // (`off` or a number), so a worker without a usable value is a broken spawn.
    let object_cap = quota::cap_for_worker("RESTACT_QUOTA_OBJECTS", "objects", std::env::var("RESTACT_QUOTA_OBJECTS").ok().as_deref())
        .map_err(|m| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
            anyhow::anyhow!(m)
        })?;

    // The storage cap likewise (ADR-0152 D6): handed over always, a worker without it refuses to start.
    let storage_cap = quota::cap_for_worker("RESTACT_QUOTA_STORAGE_BYTES", "bytes", std::env::var("RESTACT_QUOTA_STORAGE_BYTES").ok().as_deref())
        .map_err(|m| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
            anyhow::anyhow!(m)
        })?;

    // The WASI and table caps come from the parent only, like the object cap: it always hands over all
    // six, so a worker without a usable value is a broken spawn.
    let wasi_limits = wasi_limits::WasiLimits::for_worker().map_err(|m| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
        anyhow::anyhow!(m)
    })?;

    // The request carries the compile-cache key, so the raw stdin bytes are wiped on drop too.
    let mut buf = zeroize::Zeroizing::new(Vec::new());
    std::io::stdin().read_to_end(&mut buf)?;
    let req: process_exec::WireRequest = serde_json::from_slice(&buf)?;
    // Run all Wasmtime work on a plain OS thread, NOT a Tokio runtime thread:
    // wasmtime-wasi's sync shims `block_on` internally (e.g. a guest panic writing to
    // WASI stderr), which panics inside a tokio runtime. The builder is cloned in (the
    // handler Arcs are cheap to clone) so the worker can register the native verbs.
    let builder = builder.clone();
    std::thread::spawn(move || -> anyhow::Result<()> {
        // ADR-0100 C.8 (D9): held for the whole invocation so every span
        // this worker creates gets a real trace id for stderr correlation
        // — graft-aware via an inherited `TRACEPARENT` (pin 9), a fresh
        // local id when it was absent or malformed (pin 9b).
        let _worker_root = telemetry::enter_worker_root();
        // ADR-0119 D3: root and key come from the parent's request, never from the environment.
        let compile_cache = match (&req.compile_cache_root, &req.compile_cache_key_b64) {
            (Some(root), Some(key)) => compile_cache::CompileCacheConfig::from_parent(root, key.as_str()),
            _ => None,
        };
        if let Some(ms) = req.deadline_unix_ms {
            wasm_exec::set_worker_deadline(ms);
        }
        if !req.blob_scope.is_empty() {
            store::set_worker_blob_scope(&req.blob_scope);
        }
        let mut exec = build_worker_executor(compile_cache, req.hook_allowance.clone(), object_cap, storage_cap, wasi_limits)?;
        exec.set_ancestry_guard(ancestry_guard);
        if let Some(f) = &req.advertised_features {
            exec.set_advertised_features(Arc::new(f.iter().cloned().collect()));
        }
        // Native verbs (ADR-0052) are host code, not stored — register them in the
        // worker too (it re-runs the same binary + builder), so a native verb resolves
        // identically here and in the parent.
        builder.apply(&exec);
        // Capture events the verb publishes (guest event.publish or host
        // auto-publish during the invoke) so they can be forwarded to the parent's
        // SSE bus — the worker's own bus is ephemeral (ADR-0039).
        let bus = exec.event_bus();
        bus.start_capture();
        bus.set_parent_epoch(req.replay_epoch.clone());
        let principal = Principal {
            subject: req.principal,
            scopes: req.scopes,
            roles: req.roles,
            groups: req.groups,
            claims: req.claims,
            // The sub-token enforcement gate (ADR-0092 D4) runs entirely at the
            // HTTP layer in the PARENT process, before a request ever reaches a
            // worker — so a request that got this far was already scope-checked
            // (or was never sub-scoped). The worker wire format carries no
            // `sub_scope` field, so it is always reconstructed as `None` here.
            // It DOES carry the delegation actor (`req.actor`, ADR-0109 D6 a), which
            // is not a field of `Principal` and rides the root frame instead.
            sub_scope: None,
        };
        let required = req.required.as_deref().map(VerbKind::from_str);
        let input = process_exec::unb64(&req.input_b64);
        // Meter without debiting: the worker's quota state is ephemeral, so it
        // reports consumed fuel and the parent debits the tenant (ADR-0019).
        // ADR-0109 D6 a: the root frame carries the actor the parent sent.
        let (result, consumed_fuel, ran_produces) = delegation::with_invoke_actor(req.actor, || {
            exec.invoke_metered(&req.root, required, &principal, input)
        });
        let events = bus.drain_captured();
        let pending_marks = bus.take_pending();
        let hook_usage = exec.take_hook_usage();
        // Classify NATIVELY, in-process, on the
        // fully-typed `result` — BEFORE it is flattened to a `code` string a
        // guest could otherwise steer — via the SAME `facade::invoke_outcome`
        // the parent's in-process backend uses. Computed on `&result` so
        // `result` is still available to move into the `match` below. This
        // is `facade::wire_tag_for`, the ONE
        // function both this call site and the oracle pin
        // (`b1_oracle_isolated_outcome_matches_in_process_for_every_native_
        // class`, `telemetry/facade.rs`) call, so the oracle actually pins
        // THIS call site rather than a copy of its logic.
        let outcome = telemetry::facade::wire_tag_for(&result);
        let resp = match result {
            Ok(out) => process_exec::WireResponse {
                ok: true,
                output_b64: Some(process_exec::b64(&out)),
                status: None,
                code: None,
                detail: None,
                consumed_fuel,
                events,
                pending_marks,
                outcome: None,
                hook_usage,
                unlinkable: exec.take_unlinkable_reports(),
                ran_produces,
            },
            Err(e) => {
                let unlinkable = exec.take_unlinkable_reports();
                let (status, code, detail) = invoke_error_parts(e);
                // A guest picks both strings; the parent reads only a bounded reply.
                let code = process_exec::truncate_to(code, process_exec::WORKER_CODE_MAX_BYTES);
                let detail = process_exec::truncate_to(detail, process_exec::WORKER_DETAIL_MAX_BYTES);
                process_exec::WireResponse {
                    ok: false,
                    output_b64: None,
                    status: Some(status.as_u16()),
                    code: Some(code),
                    detail: Some(detail),
                    consumed_fuel,
                    events,
                    pending_marks,
                    outcome: Some(outcome),
                    hook_usage,
                    unlinkable,
                    ran_produces,
                }
            }
        };
        // The response goes out before the executor and the telemetry guard are dropped, which
        // takes a noticeable part of the margin before the parent's kill; a kill that lands
        // after this point still finds the whole response in the pipe.
        let json = serde_json::to_vec(&resp)?;
        let mut out = std::io::stdout();
        out.write_all(&json)?;
        out.flush()?;
        Ok(())
    })
    .join()
    .map_err(|_| anyhow::anyhow!("worker execution thread panicked"))??;
    Ok(())
}

/// Authenticate a request, returning the caller principal or a 401 response.
///
/// An ordered identity chain (ADR-0026), first non-anonymous source wins:
/// 1. a trusted forwarded-identity header set by a perimeter proxy (Phase 1, no
///    crypto);
/// 2. a cryptographically-verified OIDC/JWKS bearer JWT (Phase 2), if configured;
/// 3. an `Authorization: Bearer` HS256 token;
/// 4. anonymous.
///
/// The trusted path never errors — an absent/empty header falls through. OIDC,
/// when configured, owns its header on *success*; on failure it **falls through**
/// to the HS256 path so an HS256 service token on the same header still
/// authenticates (and a genuinely-bad token then yields a 401 there or via the
/// no-secret path — a present-but-invalid token never silently becomes anonymous).
///
/// `async` because the OIDC step may block on a JWKS fetch, which it runs off the
/// reactor via `spawn_blocking`.
/// ADR-0100 D4: records onto whatever `restact.auth` span is already
/// CURRENT, rather than minting its own — this function is shared by every
/// authenticated call site. The span itself is
/// NOT always minted by [`handle_v1`] specifically — most call sites mint
/// theirs through [`authenticate_in_span`] below, and a handful that predate
/// that helper (`handle_v1`, `list_objects_handler`, `upload_module`, and
/// the async-operations listing/poll/cancel handlers) mint their own by
/// hand around a direct call to this function instead; MCP's `call_tool`
/// also calls this function directly, under `restact.mcp.call_tool` (never
/// `restact.auth`). Either way, exactly one `restact.auth` span exists per
/// request by the time this function records onto it — enforced by
/// `spans_tests.rs`'s
/// `no_authenticate_request_call_outside_the_helper_the_ad_hoc_wrappers_
/// and_mcp` structural pin, not by this doc comment.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn authenticate_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, Option<delegation::Delegation>), Response> {
    let result = authenticate_request_inner(state, headers).await;
    let span = tracing::Span::current();
    match &result {
        Ok((principal, mechanism, deleg)) => {
            telemetry::facade::record_auth_success(&span, principal, *mechanism, deleg.as_ref());
            // D4/D8 (orchestrator ruling): `restact.agent.turn_id` from
            // `X-Restact-Turn-Id`, non-anonymous principals only.
            let raw = headers
                .get(telemetry::facade::TURN_ID_HEADER)
                .and_then(|v| v.to_str().ok());
            telemetry::facade::record_turn_id(&span, principal, raw);
            // `restact.auth.decisions` (D5, §6-5): ONLY when a credential was
            // actually presented — an anonymous request never increments
            // this metric (the ruling: "there is no `anonymous` value").
            if mechanism.is_some() {
                telemetry::facade::record_auth_decision(*mechanism, "ok");
            }
        }
        // A REJECTED authentication still gets
        // `restact.auth.outcome=rejected` — no longer an empty span. A
        // rejection only ever happens when a credential WAS presented (a
        // fully anonymous request always falls through to `Ok`), so this arm
        // always counts — never gated on `mechanism`, which doesn't exist here.
        Err(_) => {
            telemetry::facade::record_auth_rejected(&span);
            telemetry::facade::record_auth_decision(None, "rejected");
        }
    }
    result.map(|(p, _, d)| (p, d))
}

/// ADR-0100 D4: the ONE facade helper for a call site
/// that authenticates with no dedicated `restact.auth` span already wrapping
/// it. `/admin/reset`, checkpoint restore, the sub-token mint, the three
/// `/v1/schedules*`/`/v1/subscriptions*` handlers, and every
/// embedder-registered custom route route through this instead of calling
/// `authenticate_request` directly. This is NOT
/// the only path onto a `restact.auth` span, and getting one is not
/// enforced "by construction" merely by this function existing — a call
/// site may still mint its own span by hand and call `authenticate_request`
/// directly instead. `handle_v1`, `list_objects_handler`, `upload_module`,
/// and the async-operations listing/poll/cancel handlers do exactly that
/// (they predate this helper); MCP's `call_tool` calls
/// `authenticate_request` directly too, under
/// `restact.mcp.call_tool` (it cannot use this helper — its call runs from
/// inside the `rmcp` SDK's own tool-call dispatch, already current under
/// that span, so D4 documents that span as MCP's auth span instead of
/// minting a second one). What actually closes the gap is a structural pin,
/// `spans_tests.rs`'s `no_authenticate_request_call_outside_the_helper_the_
/// ad_hoc_wrappers_and_mcp`: any NEW direct call to `authenticate_request`
/// outside its fixed allowlist fails that test, so a new authenticating
/// call site belongs here instead.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn authenticate_in_span(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, Option<delegation::Delegation>), Response> {
    use tracing::Instrument as _;
    let auth_span = telemetry::facade::auth_span();
    async { authenticate_request(state, headers).await }
        .instrument(auth_span)
        .await
}

/// [`authenticate_request`]'s body, additionally returning WHICH mechanism
/// (if any) produced the principal — `None` for anonymous (D4: "there is no
/// `anonymous` mechanism value") — so the wrapper above can record
/// `restact.auth.mechanism` on the `restact.auth` span only when a
/// credential was actually presented.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn authenticate_request_inner(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, Option<&'static str>, Option<delegation::Delegation>), Response> {
    // The HS256 bearer token, if the `Authorization` header carries one. MIN-5:
    // the `Bearer` auth-scheme is case-insensitive (RFC 9110 §11.1), so match it
    // that way rather than only `Bearer `/`bearer `.
    let token = bearer_token(headers);
    if let Some(p) = auth::principal_from_trusted_headers(headers, &state.trusted_headers) {
        // ADR-0109 D4: a trusted identity header together with a bearer that
        // names the delegated audience is refused. Otherwise the proxy's
        // identity would win and the request would run with none of the grant's
        // bounds, silently. Reading `aud` unverified is safe: it only refuses.
        if token.is_some_and(auth::names_delegated_aud) {
            return Err(problem(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "a delegated token may not accompany a trusted identity header".into(),
                "",
            ));
        }
        return reserve_subject(state, p, "trusted-header", D8_DETAIL_TRUSTED_HEADER).map(|p| (p, Some("trusted-header"), None));
    }
    if let Some(verifier) = &state.oidc {
        if let Some(token) = verifier.extract_bearer(headers) {
            let verifier = verifier.clone();
            let now = store::now_unix();
            // The verify is sync + may block on a JWKS fetch — run it off the
            // async reactor.
            match tokio::task::spawn_blocking(move || verifier.verify(&token, now)).await {
                Ok(Ok(p)) => return reserve_subject(state, p, "oidc", D8_DETAIL_OIDC).map(|p| (p, Some("oidc"), None)),
                Ok(Err(e)) => {
                    // MOD-A1: fail CLOSED. A token that WAS an OIDC token but failed
                    // verification (bad signature, expired, wrong audience, unknown
                    // kid, JWKS unavailable, …) is a `401` — NOT a fall-through to
                    // anonymous, which would silently downgrade an authenticated
                    // request to unauthenticated. Only the benign "wasn't an OIDC
                    // token" case (e.g. an HS256 service token on the same header)
                    // falls through, so HS256 can still try it. (`OidcError` Display
                    // carries no token internals.)
                    if !e.is_benign_fallthrough() {
                        tracing::warn!(
                            target: telemetry::facade::TARGET_AUTH,
                            "auth: OIDC rejected token: {e}"
                        );
                        return Err(problem(
                            StatusCode::UNAUTHORIZED,
                            "unauthorized",
                            if matches!(e, oidc::OidcError::DelegatedAudience) {
                                "delegated tokens are not accepted by this server".into()
                            } else {
                                "OIDC token verification failed".into()
                            },
                            "",
                        ));
                    }
                }
                Err(join) => {
                    return Err(problem(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        format!("auth task failed: {join}"),
                        "",
                    ))
                }
            }
        }
    }
    let mechanism = token.is_some().then_some("hs256");
    // ADR-0109 D4: a token this host issued through the exchange is a delegated
    // credential, recognised only where the host has delegation live (ADR-0109 D12).
    // Everything else, including a delegated token on a host without it, takes
    // the ordinary path, which refuses the delegated audience `401`.
    if delegation_recognised() {
        if let (Some(tok), Some(secret)) = (token, state.jwt_secret.as_deref()) {
            if let Some(dc) = auth::verified_delegated_claims(tok, secret, store::now_unix()) {
                let (p, d) = delegated_principal(state, dc).await?;
                return Ok((p, mechanism, Some(d)));
            }
        }
    }
    match auth::authenticate(token, state.jwt_secret.as_deref(), store::now_unix()) {
        Ok(p) => reserve_subject(state, p, "hs256", D8_DETAIL_HS256).map(|p| (p, mechanism, None)),
        Err(AuthError::InvalidToken(m)) => Err(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            format!("invalid bearer token: {m}"),
            "",
        )),
    }
}

/// The subject rules, applied to every ORDINARY authentication path (trusted header,
/// OIDC, HS256 bearer including the path-scoped sub-token). Host rules apply on every
/// path: the exact subject `anonymous` (restact#276), the `client:` prefix while
/// delegation is live ([`client_subjects_reserved`], ADR-0109 D8) and any control
/// character. The external rules (a reserved prefix, a format character, `:`, whitespace)
/// apply only to the trusted header and OIDC; see [`auth::SubjectRules::classify`]. The
/// `client:` prefix is never applied to the delegated principal, whose subject is the
/// grant's; `anonymous` is (see `delegated_principal`). A refusal is the ordinary
/// invalid-credential problem and does not say why, so no rule is an oracle.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn reserve_subject(state: &AppState, p: Principal, mechanism: &'static str, detail: &str) -> Result<Principal, Response> {
    let Some(sub) = p.subject.as_deref() else { return Ok(p) };
    if let Some(class) = state.subject_rules.classify(sub, mechanism, client_subjects_reserved()) {
        // One operator-visible line naming the mechanism and the rule class, never the
        // subject, the matched prefix or a token byte, so the log is no oracle either.
        tracing::warn!(target: telemetry::facade::TARGET_AUTH, "{}", auth::SubjectRules::refusal_log(mechanism, class));
        return Err(problem(StatusCode::UNAUTHORIZED, "unauthorized", detail.into(), ""));
    }
    Ok(p)
}

/// `RESTACT_BIND`, or its loopback default. The server binds it and `restactd healthcheck` probes
/// it, so both read the one definition.
pub(crate) fn bind_setting() -> String {
    std::env::var("RESTACT_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string())
}

/// The host's encoding of the anonymous identity, which no credential may carry.
const ANONYMOUS_SUBJECT: &str = "anonymous";

// The `detail` of each D8 refusal is byte-identical to the invalid-credential `401` the
// SAME path already answers, so the refusal is no oracle for the reservation: the HS256
// forged-signature `401` (`auth::verify_hs256`) and the OIDC verification `401`. The
// trusted-header path has no invalid-credential `401` (the proxy's value is taken at
// face value and no bearer was sent), so it gets the plain refusal that names none.
const D8_DETAIL_HS256: &str = "invalid bearer token: signature mismatch";
const D8_DETAIL_OIDC: &str = "OIDC token verification failed";
const D8_DETAIL_TRUSTED_HEADER: &str = "the credential is not accepted";

/// Is the `client:` subject reservation (ADR-0109 D8) in force for the current call?
/// It is when the serving router recognises delegation, and also, FAILING CLOSED, when
/// no router scope is present (an authenticating call on a task spawned outside the
/// router layer): [`delegation_recognised`] reads `false` there, which is the refusing
/// default for delegated tokens but would be a fail-open here.
fn client_subjects_reserved() -> bool {
    DELEGATION_RECOGNISED.try_with(|v| *v).unwrap_or(true)
}

/// The bearer token of an `Authorization` header (MIN-5: the `Bearer` auth-scheme
/// is case-insensitive, RFC 9110 §11.1).
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let (scheme, rest) = s.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest)
        })
}

/// ADR-0109 D4, per request: load the grant the verified delegated token names,
/// check that it is live with a recorded exchange and that its subject and actor
/// are the token's, and build the delegated principal from the stored snapshot.
/// Every refusal is the same `401 unauthorized`. Nothing is cached, so a revoke,
/// an expiry, a `PATCH` or a lost exchange record is visible on the next request
/// (`revocationLatencySeconds` is 0), and the token's own claims never reach a
/// matcher.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn delegated_principal(
    state: &AppState,
    dc: auth::DelegatedClaims,
) -> Result<(Principal, delegation::Delegation), Response> {
    let unauthorized = || {
        problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid bearer token: the delegation is not valid".into(),
            "",
        )
    };
    let (Some(sub), Some(act), Some(gid)) = (dc.sub, dc.act_sub, dc.grant) else {
        return Err(unauthorized());
    };
    let store = state.store.clone();
    let loaded = tokio::task::spawn_blocking(move || store.grant(&gid))
        .await
        .map_err(|e| {
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                format!("auth task failed: {e}"),
                "",
            )
        })?
        .map_err(|e| {
            tracing::warn!(target: telemetry::facade::TARGET_STORE, "delegation: grant read: {e}");
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "grant store unavailable".into(),
                "",
            )
        })?;
    let Some(g) = loaded else {
        return Err(unauthorized());
    };
    // restact#276: a grant whose subject is the reserved `anonymous` (e.g. a legacy or
    // directly stored record) never yields a delegated principal either.
    if !g.binds_its_actor(store::now_unix()) || g.subject != sub || g.actor_id() != act || g.subject == ANONYMOUS_SUBJECT {
        return Err(unauthorized());
    }
    let principal = Principal {
        subject: Some(g.subject.clone()),
        scopes: g.snapshot.scopes.clone(),
        roles: g.snapshot.roles.clone(),
        groups: g.snapshot.groups.clone(),
        claims: g.snapshot.claims.clone(),
        sub_scope: None,
    };
    let d = delegation::Delegation {
        actor: act,
        grant: g.id.clone(),
        read_only: g.read_only,
    };
    Ok((principal, d))
}

/// M3: on a server with authentication configured, an ANONYMOUS caller may not
/// MUTATE. Otherwise the unauthenticated attacker matches the `owner` matcher of
/// anonymously-owned / bootstrapped resources (the default `$policy`/verb-policy is
/// owner-write) and can seize them — e.g. replace `docs:renderHTML`'s code, or
/// PUT/DELETE any anonymously-uploaded resource. Returns a `401` to short-circuit a
/// mutating method (`POST`/`PUT`/`PATCH`/`DELETE`); reads (`GET`/`OPTIONS`/`HEAD`)
/// are always allowed, and with no auth configured the deployment is intentionally
/// open so anonymous may write. Apply right after `authenticate_request` on every
/// mutating path (`handle_v1`'s data-plane and verb branches, module upload).
pub(crate) fn deny_anonymous_mutation(
    state: &AppState,
    principal: &Principal,
    method: &Method,
) -> Option<Response> {
    let mutating = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if mutating && state.is_anonymous_under_auth(principal) {
        return Some(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required to mutate on this server".into(),
            "/v1",
        ));
    }
    None
}

/// `GET /v1`: list the caller's readable objects (the noun collection; ADR-0028),
/// paginated via `?pageSize`/`?pageToken` (AIP-158) and optionally refined with
/// `?filter=key=value` (AIP-160) and `?read_mask=a,b` (AIP-161) — ADR-0038 — and
/// `?prefix=<P/>` (empty or ending in `/`; feature `object-listing-prefix`, ADR-0028).
/// Mirrors the data-plane arm of `handle_v1` — authenticate, then run the listing
/// (which does synchronous FsStore I/O) off the async runtime thread.
///
/// ADR-0100 B3: a standalone route (not nested under
/// `handle_v1`), so — now that `http.server` is router-wide — it mints its
/// OWN `restact.auth` span here, matching `handle_v1`'s pattern.
async fn list_objects_handler(
    state: State<Arc<AppState>>,
    params: Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    use tracing::Instrument as _;
    let auth_span = telemetry::facade::auth_span();
    list_objects_handler_inner(state, params, headers)
        .instrument(auth_span)
        .await
}

async fn list_objects_handler_inner(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    // ADR-0109 D5: the listing is a read, allowed to a read-only grant.
    let (principal, _) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0100 C.8 (D8 (iii)): `GET /v1`'s own deciding resolution.
    telemetry::decide_graft(
        headers.get("traceparent").and_then(|v| v.to_str().ok()),
        !principal.is_anonymous(),
    );
    // ADR-0092 D4/D5: the unscoped collection listing has no per-object prefix
    // to confine a sub-token to — refused outright (see `sub_tokens`'s module doc).
    if let Some(resp) = sub_tokens::deny_unscoped(&principal, "/v1") {
        return resp;
    }
    let page_size = params.get("pageSize").and_then(|s| s.parse::<usize>().ok());
    let page_token = params.get("pageToken").cloned();
    let prefix = params.get("prefix").cloned();
    // AIP-160 `filter=` and AIP-161 `read_mask=` query refinement (ADR-0038).
    let filter = params.get("filter").cloned();
    let read_mask = params
        .get("read_mask")
        .or_else(|| params.get("readMask"))
        .cloned();
    let who = principal.label().to_string();
    let st = state.clone();
    // ADR-0100 D4 "the one non-obvious wiring step" (see `invoke.rs`'s
    // `run_wasm_blocking` doc comment): carry both the span and the dispatch
    // across the thread hop, or `restact.store.op` (`op="list"`, minted inside
    // `list_objects_op`'s `query_objects` call) is silently dropped by a
    // thread-local-only subscriber.
    let carry_span = tracing::Span::current();
    let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
    let resp = tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&carry_dispatch, || {
            let _entered = carry_span.enter();
            list_objects_op(
                &st,
                &principal,
                page_size,
                page_token.as_deref(),
                filter.as_deref(),
                read_mask.as_deref(),
                prefix.as_deref(),
            )
        })
    })
    .await
    .unwrap_or_else(|j| {
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("object-listing task failed: {j}"),
            "",
        )
    });
    access_log("GET", "/v1", &who, resp.status());
    resp
}

// One method list per fixed route: OPTIONS and the 405 `Allow` both read it.
const COLLECTION_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];
const MODULES_METHODS: &[&str] = &["POST", "OPTIONS"];
const ADMIN_METHODS: &[&str] = &["POST", "OPTIONS"];
const PROBE_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];
const OPS_COLLECTION_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];
const OPS_ITEM_METHODS: &[&str] = &["GET", "HEAD", "DELETE", "OPTIONS"];

/// Whether the optional access log is enabled (env `RESTACT_ACCESS_LOG=1`/`true`),
/// read once. Off by default to avoid log volume.
pub(crate) fn access_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| env_bool("RESTACT_ACCESS_LOG"))
}

/// Optional structured access log for the data / enumeration surface (review
/// SEC-F3/OPS-4): without it, bulk enumeration and object writes leave no trace.
/// Emitted to stderr (the worker stdout path stays sacred) and never logs object
/// *values*. Gated by `RESTACT_ACCESS_LOG` so it's opt-in.
///
/// ADR-0100 D10: `path` and `subject` are caller-influenced (a crafted object
/// path or a JWT `sub` claim can carry a raw newline — or, review B4, a raw
/// space followed by fake `subject=`/`status=` text) and pass through
/// [`crate::egress::escape_field`] (fix round 2, R8 — the stricter sibling of
/// `escape_for_audit`, which only closed the newline vector) before the line
/// is built, at this ONE place every one of this function's callers shares —
/// so one access event is exactly one stderr line, and `path=`/`subject=` are
/// each exactly one token: a first-occurrence parser reading this line can no
/// longer be shown an attacker-chosen `subject=`/`status=` ahead of the real
/// ones. `path` continues to come from the matched route parameter (never
/// `req.uri()`) at every call site, unchanged by this escaping.
pub(crate) fn access_log(method: &str, path: &str, subject: &str, status: StatusCode) {
    if access_log_enabled() {
        let path = crate::egress::escape_field(path);
        let subject = crate::egress::escape_field(subject);
        let status_code = status.as_u16();
        // ADR-0100 B.4 pilot conversion: the
        // FIRST `eprintln!` site in this file converted to a `tracing` event
        // — `message` is byte-identical to the pre-conversion line (T3(i)
        // pins this in `adr0100_telemetry_boot.rs`, and is the reason this
        // must never drift from the literal grammar below), with the four
        // values also carried as structured fields on target
        // `restact.access` for `RESTACT_LOG_FORMAT=json` and (once stage C
        // ships) the OTLP log plane. Every other `eprintln!` site in this
        // file has since been converted too (ADR-0100 B.6 cluster 6), except
        // the three still-allowlisted pre-subscriber boot lines
        // (`run`'s own `telemetry::init` failure, and `register_route`'s two
        // pre-init-reachable arms) — `host/src/telemetry.rs`'s hand-written
        // `FormatEvent` is what keeps stderr's TEXT-mode output unchanged
        // despite the mechanism switch. This line's own appearance on stderr
        // is, like every other converted line's, conditional on `RESTACT_LOG`
        // not filtering `restact.access`'s level/target (D3(c)'s own example
        // is `RESTACT_LOG=error` hiding this exact line) — it is NOT exempt
        // from that; ON TOP OF that filter, this call only happens at all
        // when `RESTACT_ACCESS_LOG` is itself on (`access_log_enabled()`
        // above), which the other converted lines do not have.
        tracing::info!(
            target: telemetry::facade::TARGET_ACCESS,
            method,
            path = %path,
            subject = %subject,
            status = status_code,
            "access method={method} path={path} subject={subject} status={status_code}"
        );
    }
}

/// Whether `RESTACT_ACCESS_LOG_INVOCATIONS` is set — ADR-0100 D10's scope
/// widener on the already-opt-in access log: inert unless `RESTACT_ACCESS_LOG`
/// is ALSO on. That inertness needs no extra check here — this flag only gates
/// whether [`log_invocation_access`] calls [`access_log`] at all, and
/// `access_log` itself still gates on `access_log_enabled()` regardless.
fn access_log_invocations_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| env_bool("RESTACT_ACCESS_LOG_INVOCATIONS"))
}

/// Extend the access log to a verb invocation (ADR-0100 D10): the DIRECT
/// `obj:verb` dispatch arm (GET function / POST action) is the one site of
/// the eight-plus-this-one that never logged before this ADR — accessor
/// dispatch and the data plane already call [`access_log`] at their own call
/// sites. Same grammar, `path=` the matched concrete route INCLUDING its
/// `:verb` suffix (formatted here, once), no new field.
fn log_invocation_access(method: &str, route: &str, subject: &str, status: StatusCode) {
    if access_log_invocations_enabled() {
        access_log(method, &format!("/v1/{route}"), subject, status);
    }
}

/// Does the request accept an SSE stream (ADR-0039 event subscription)?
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

/// The `gap` frame's data: the host's stamp and how many events the subscriber missed.
/// An unknown count (`u64::MAX`, a failed replay read) leaves `missed` out: it is optional, and the
/// value is past what most clients can hold exactly.
fn gap_data(missed: u64) -> String {
    let payload = if missed == u64::MAX { serde_json::json!({}) } else { serde_json::json!({ "missed": missed }) };
    crate::events::with_host_publisher(payload).to_string()
}

/// Render one bus event as an SSE frame (id = seq, event = name, data = payload).
///
/// ADR-0065 (amending ADR-0039/ADR-0059): a frame MUST always carry a `data:` line.
/// Per the WHATWG EventSource dispatch algorithm, a frame whose data buffer is empty
/// is silently undeliverable — the browser drops it before ever invoking a listener.
/// axum's `Event::data("")` writes zero bytes for an empty string, so a bare
/// `event.publish(topic, name, "")` (the anchor-topic idiom every downstream
/// `event-subscriptions` consumer uses to mean "something changed, refetch") used to
/// reach the wire as `id: N\nevent: onChange\n\n` — no `data:` field at all — and
/// never fired on any listener, in any browser. The event-publish capability's data
/// argument is spec'd as an "opaque payload" ({{event-publish}}): a non-empty payload
/// is still carried byte-for-byte, unchanged from before this fix. Only the empty
/// case is substituted, with an empty JSON object (valid, minimal, and consistent
/// with auto-publish's own JSON-envelope convention) so the invariant "every frame
/// has a `data:` line" holds unconditionally.
fn event_to_sse(
    ev: crate::events::Event,
) -> Option<Result<axum::response::sse::Event, std::convert::Infallible>> {
    if !crate::events::event_name_is_valid(&ev.name) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_EVENTS,
            "warning: skipping an SSE event with an unframeable name (topic {}, seq {})",
            crate::egress::escape_field(&ev.topic),
            ev.seq
        );
        return None;
    }
    // A `gap` the bus signals itself (seq 0) is no part of the topic's history, so it carries no id and
    // leaves the client's resume cursor where it was.
    if ev.name == "gap" && ev.seq == 0 {
        return event_to_sse_no_id(ev);
    }
    let data = if ev.data.is_empty() {
        "{}".to_string()
    } else {
        ev.data
    };
    Some(Ok(axum::response::sse::Event::default()
        .id(ev.seq.to_string())
        .event(ev.name)
        .data(data)))
}

/// Render a SUBTREE-DELIVERED frame (ADR-0083 half 2): identical to [`event_to_sse`]
/// except the `id:` line is OMITTED — a correctness requirement, not a nicety. The
/// bus's event ids are process-global (`events.rs`'s single `fetch_add` counter
/// across all topics), so a descendant's frame typically carries a HIGHER seq than
/// the subscribed topic's own pending events; per WHATWG `EventSource` semantics,
/// an `id:` field updates the browser's `Last-Event-ID` buffer, and the next
/// reconnect would replay the topic's OWN ring past its own undelivered events —
/// silently, no `gap`. Omitting `id:` keeps the reconnect cursor tracking the
/// subscribed topic's own stream exclusively; subtree deliveries are therefore
/// never replayed (real and bounded, priced in the ADR — a reconnect does one
/// coarse refresh, then resumes targeted mode).
fn event_to_sse_no_id(
    ev: crate::events::Event,
) -> Option<Result<axum::response::sse::Event, std::convert::Infallible>> {
    if !crate::events::event_name_is_valid(&ev.name) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_EVENTS,
            "warning: skipping an SSE event with an unframeable name (topic {}, seq {})",
            crate::egress::escape_field(&ev.topic),
            ev.seq
        );
        return None;
    }
    let data = if ev.data.is_empty() {
        "{}".to_string()
    } else {
        ev.data
    };
    Some(Ok(axum::response::sse::Event::default().event(ev.name).data(data)))
}

#[cfg(test)]
mod event_to_sse_frame_tests {
    use super::*;
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    use futures_util::stream;

    /// Render `event_to_sse`'s output through axum's REAL SSE body encoder, so the
    /// assertion is on the actual bytes that would hit the wire (the WHATWG
    /// EventSource dispatch algorithm operates on those bytes) rather than on
    /// axum internals this crate doesn't own.
    async fn wire_bytes(ev: crate::events::Event) -> Vec<u8> {
        let sse_ev = event_to_sse(ev).unwrap().unwrap();
        let stream = stream::once(async move { Ok::<_, std::convert::Infallible>(sse_ev) });
        let resp = Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response();
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    /// restact#669: the gap the bus signals itself (seq 0) is no part of any topic's history, so its frame
    /// carries NO `id:`. An `id: 0` would make the client reconnect with `Last-Event-ID: 0`, which means
    /// "no cursor", i.e. silence. A real event still carries its id (the control).
    #[tokio::test]
    async fn the_bus_signalled_gap_frame_carries_no_id() {
        let gap = crate::events::Event {
            seq: 0,
            topic: "room/1".to_string(),
            name: "gap".to_string(),
            data: r#"{"missed":3}"#.to_string(),
            ..Default::default()
        };
        let bytes = wire_bytes(gap).await;
        let frame = String::from_utf8_lossy(&bytes);
        assert!(frame.contains("event: gap"), "{frame:?}");
        assert!(!frame.contains("id:"), "a seq-0 gap must not set the client's Last-Event-ID: {frame:?}");
        let real = crate::events::Event { seq: 7, topic: "room/1".into(), name: "onChange".into(), data: "{}".into(), ..Default::default() };
        let frame = String::from_utf8_lossy(&wire_bytes(real).await).to_string();
        assert!(frame.contains("id: 7"), "control: an ordinary event carries its id: {frame:?}");
    }

    /// restact#669: a gap whose count is unknown (`u64::MAX`, a failed replay read) omits `missed` rather than
    /// print 18446744073709551615, which is past 2^53 and so not a number most clients can hold. A known count
    /// is carried as before.
    #[test]
    fn the_gap_data_omits_missed_when_it_is_unknown() {
        let unknown: serde_json::Value = serde_json::from_str(&gap_data(u64::MAX)).expect("json");
        assert!(unknown.get("missed").is_none(), "{unknown}");
        let known: serde_json::Value = serde_json::from_str(&gap_data(3)).expect("json");
        assert_eq!(known["missed"], 3);
    }

    /// The defect this pins: `event.publish(topic, "onChange", "")` (empty data —
    /// the anchor-topic idiom every downstream verb uses to say "something
    /// changed, go re-fetch") must still produce a wire frame carrying a `data:`
    /// line. Per the WHATWG EventSource dispatch algorithm ("If the data buffer is
    /// an empty string, [...] return"), a frame with NO data field at all is
    /// silently undeliverable — it never fires on ANY listener, in any browser.
    /// Red before the fix: axum's `Event::data("")` writes zero bytes, so a frame
    /// built from an explicit empty-data publish carries no `data:` line at all.
    #[tokio::test]
    async fn empty_data_publish_still_carries_a_data_line() {
        let ev = crate::events::Event {
            seq: 7,
            topic: "docs/pages/1".to_string(),
            name: "onChange".to_string(),
            data: String::new(),
            ..Default::default()
        };
        let bytes = wire_bytes(ev).await;
        let frame = String::from_utf8_lossy(&bytes);
        assert!(
            frame.contains("data:"),
            "an explicit empty-data publish must still emit a `data:` line \
             (WHATWG dispatch drops a frame with none entirely): {frame:?}"
        );
        // Sanity: id/event fields are unaffected by the fix.
        assert!(frame.contains("id: 7"), "frame: {frame:?}");
        assert!(frame.contains("event: onChange"), "frame: {frame:?}");
    }
}

/// Subscribe to a topic's events as an SSE stream (ADR-0039): replay the retained
/// events past `after`, then live-tail. Read-ACL gated like the data-plane GET —
/// a topic whose object the caller can't read 404s (indistinguishable from
/// absent), so a stream can never reveal what `GET /v1/<obj>` would withhold.
/// A long-lived stream is bounded by `RESTACT_SSE_MAX_SECS` (`take_until`, M5) — NOT
/// the request timeout, which exempts the subscribe path (M2.1). When the stream
/// ends (the cap, or a dropped connection), a browser `EventSource` reconnects with
/// `Last-Event-ID` and the ring buffer replays the gap, so delivery is seamless.
///
/// `subtree_scope` (ADR-0083 half 2, `?scope=subtree`) additionally merges in
/// deliveries for writes/deletes under `topic` (not just `topic` itself), via the
/// ancestor-walk mechanism (`events.rs`'s `subscribe_subtree`). Those frames omit
/// `id:` ([`event_to_sse_no_id`]) and are individually read-gated against the
/// WRITTEN descendant path — never against `topic` — because subscribe authority
/// on an anchor does not imply read authority on every descendant (a workspace's
/// tight-policy secret under a shared root is exactly this shape). `false` (the
/// parameter absent) is byte-identical to pre-ADR-0083 behavior: nothing new is
/// computed, no extra channel is subscribed.
fn sse_subscribe(
    state: &Arc<AppState>,
    topic: &str,
    principal: &crate::auth::Principal,
    after: u64,
    subtree_scope: bool,
    has_precondition: bool,
) -> Response {
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    use tokio_stream::StreamExt;
    if crate::wasm_exec::is_host_topic(topic) {
        // The host-reserved `@host/…` namespace (ADR-0048): no backing object,
        // so the read-ACL gate cannot apply — consume-only lifecycle
        // announcements, admitted for any AUTHENTICATED principal. Anonymous
        // may listen only on an intentionally open (no-auth) deployment.
        if state.auth_configured() && principal.is_anonymous() {
            return problem(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                format!("authentication required to subscribe to '{topic}'"),
                topic,
            );
        }
    } else {
        // One read and one walk decide both the answer and whether it was a store fault, so a
        // fault is a 503 and never the denial's 404.
        match state.exec.object_directly_readable_checked(topic, principal) {
            Ok(true) => {}
            Ok(false) => {
                return problem(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    format!("no readable topic at '{topic}'"),
                    topic,
                )
            }
            Err(_) => return data_plane::store_fault_problem(topic),
        }
    }
    // A stream has no entity-tag to compare, so a precondition is refused, after the
    // read gate above (a caller who can't read the topic is answered as without it).
    if has_precondition {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("an event subscription to /v1/{topic} does not accept If-Match or If-None-Match"),
            topic,
        );
    }
    // ADR-0100 D4: "SSE subscriptions get an event ... never a long-lived
    // span" — a span open for the stream's whole lifetime would never export
    // until it closes (lost outright on `SIGKILL`), so an authorized subscribe
    // is recorded as ONE point-in-time event instead. Deliberately carries no
    // field naming the concrete topic/object path (D4's never-list) — a bare,
    // static message naming the event class only.
    tracing::debug!(target: telemetry::facade::TARGET_SSE, "sse subscribe");
    // M5: bound concurrent subscriptions. The permit is held for the stream's
    // lifetime (captured in the stream below) and released when it ends; past the
    // cap a new subscribe is refused rather than accumulating long-lived streams.
    let permit = match state.sse_limiter.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "too many concurrent event subscriptions".into(),
                topic,
            )
        }
    };
    // ADR-0100 review B4: `restact.events.subscribers` (D5: a host-wide
    // total, no label) is kept current here, ONE increment per live
    // subscription — never sampled from a topic's own receiver count at
    // publish time (the prior mechanism). `subscriber_guard` is held for the
    // stream's lifetime exactly like `permit` below and decrements on drop,
    // covering a graceful stream end and a dropped/aborted connection alike.
    let subscriber_guard = telemetry::facade::note_subscriber_connect();
    // M5: bound the stream's lifetime — `take_until` ends it after the max duration
    // (default 1 h) so a stream is never truly unbounded (it was also exempt from the
    // request timeout). A client reconnects with `Last-Event-ID` to resume.
    let max = std::time::Duration::from_secs(env_u64("RESTACT_SSE_MAX_SECS", 3600));
    let crate::events::LiveSubscription { replay, rx, missed, head: snapshot_head } = state.event_bus.subscribe_live(topic, after);
    // ADR-0158 D6: nothing published before the latest authorization change on this topic is replayed. The
    // ADR-0156 deletion floor is already applied inside the bus snapshot, under its lock, so the replay
    // starts after max(cursor, deletion floor, authorization floor) (ADR-0158 D8). Read after the bus
    // snapshot, so a change racing the subscribe can only withhold more.
    let floor = match state.exec.replay_floor(topic) {
        Ok(f) => f,
        Err(_) => return data_plane::store_fault_problem(topic),
    };
    let start_seq = crate::replay_floor::replay_start(after, &[floor]);
    // A resume the floor cut is told so, without a count: the number cannot be split at the floor, and it
    // must not include events the subscriber may not have. A cursorless subscribe has nothing to repair.
    let floor_withheld = after > 0 && start_seq > after && (missed > 0 || replay.iter().any(|e| e.seq <= start_seq));
    let replay: Vec<crate::events::Event> = replay.into_iter().filter(|e| e.seq > start_seq).collect();
    // The per-event gate does blocking store I/O (a `get_attrs` per delivered non-delete event,
    // plus the ancestor walk under inheritance) on the stream's task; it is bounded by
    // the `sse_limiter` cap on concurrent streams (`RESTACT_MAX_SSE_STREAMS`).
    let gate_exec = state.exec.clone();
    let gate_subscriber = principal.clone();
    let gate_host_topic = crate::wasm_exec::is_host_topic(topic);
    let sse_admits = move |ev: &crate::events::Event| -> bool {
        gate_host_topic
            // The gap the bus signals itself says nothing about any object, so no read gate applies.
            || (ev.name == "gap" && ev.seq == 0)
            || crate::registrations::event_read_gate(&*gate_exec, ev, &gate_subscriber).is_ok()
    };
    // A resume whose cursor predates the oldest retained event is told how many events the ring
    // evicted, ahead of the replay.
    // When the replay holds an onCreate/onDelete boundary, everything the ring evicted predates it and belongs
    // to an earlier incarnation, which replay never includes, so no gap is reported (restact#983).
    let held_boundary = crate::events::has_incarnation_boundary(&replay);
    let start = crate::events::current_incarnation_start(&replay);
    let gap_frame = ((floor_withheld || missed > 0) && !held_boundary).then(|| {
        Ok(axum::response::sse::Event::default()
            .event("gap")
            .data(gap_data(if floor_withheld { u64::MAX } else { missed })))
    });
    let replay_stream = tokio_stream::iter(
        // The replay starts at the object's current incarnation (restact#983), so it holds no `onDelete` of
        // an earlier owner: the `onDelete` re-gate below is defense in depth. The open check above already
        // made the read decision for every other event on this topic, and gating each retained event would
        // multiply store reads by the ring size.
        gap_frame
            .into_iter()
            .chain(
                replay
                    .into_iter()
                    .skip(start)
                    .filter(|ev| ev.name != "onDelete" || sse_admits(ev))
                    .filter_map(event_to_sse),
            )
            .collect::<Vec<_>>(),
    );
    // restact#308: an exact-topic stream re-checks read PER EVENT (the subtree branch
    // below already does), so a reader revoked after open stops receiving the topic's
    // events. Host topics have no backing object and were decided at open. A topic's own
    // `onDelete` is gated like any other: on the read set it carries (ADR-0159), and one
    // that carries none is withheld.
    let live_bus = state.event_bus.clone();
    // Whether an event past the snapshot head has arrived: before that, a lag count can include rows the
    // replay already delivered, cut or counted, so it cannot be told as a number (ADR-0156 D6).
    let mut past_head = false;
    let live = tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(move |r| match r {
        Ok(ev) => {
            if live_bus.live_floor_refusal(&ev, snapshot_head).is_some() {
                return None;
            }
            past_head |= ev.seq > snapshot_head;
            if !sse_admits(&ev) {
                return None;
            }
            event_to_sse(ev)
        }
        // MIN-6: the subscriber fell behind and the bus dropped `n` events. Emit a
        // `gap` signal (instead of silently dropping it) so the client knows it
        // missed events and can reconnect with `Last-Event-ID` to replay the ring.
        Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
            telemetry::facade::record_events_dropped(n);
            let count = if snapshot_head > 0 && !past_head { u64::MAX } else { n };
            Some(Ok(axum::response::sse::Event::default()
                .event("gap")
                .data(gap_data(count))))
        }
    });
    // ADR-0083 half 2: merge in the subtree (descendant) deliveries, live-only —
    // never replayed (see `event_to_sse_no_id`'s doc). Host topics (`@host/…`) have
    // no backing object and no addressable descendants, so subtree scope is a no-op
    // there (mirrors the read-ACL carve-out above). `false`/absent is the pre-M16
    // path exactly: no extra subscribe, no extra channel, no extra per-event work.
    type SseItem = Result<axum::response::sse::Event, std::convert::Infallible>;
    let subtree_live: std::pin::Pin<Box<dyn futures_util::Stream<Item = SseItem> + Send>> =
        if subtree_scope && !crate::wasm_exec::is_host_topic(topic) {
            let (subtree_rx, subtree_head) = state.event_bus.subscribe_subtree_live(topic);
            let subtree_bus = state.event_bus.clone();
            let mut subtree_past_head = false;
            let exec = state.exec.clone();
            let subscriber = principal.clone();
            Box::pin(
                tokio_stream::wrappers::BroadcastStream::new(subtree_rx).filter_map(
                    move |r| match r {
                        Ok(ev) => {
                            if subtree_bus.live_floor_refusal(&ev, subtree_head).is_some() {
                                return None;
                            }
                            subtree_past_head |= ev.seq > subtree_head;
                            // Per-delivery read-gate (ADR-0083's SUPPRESSED disclosure
                            // rule): checked against the WRITTEN descendant path
                            // (`ev.topic`), never against the subscribed anchor —
                            // subscribe authority on `topic` does not imply read
                            // authority on everything under it.
                            let allowed = (ev.name == "gap" && ev.seq == 0)
                                || crate::registrations::event_read_gate(&*exec, &ev, &subscriber).is_ok();
                            if allowed {
                                event_to_sse_no_id(ev)
                            } else {
                                // Suppressed: the SSE surface's existing read-gate MUST
                                // NOT (spec §event-sse) applied per delivered object —
                                // no frame at all, not a coarsened stand-in (that would
                                // itself be a new disclosure channel).
                                None
                            }
                        }
                        Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                            telemetry::facade::record_events_dropped(n);
                            let count = if subtree_head > 0 && !subtree_past_head { u64::MAX } else { n };
                            Some(Ok(axum::response::sse::Event::default()
                                .event("gap")
                                .data(gap_data(count))))
                        }
                    },
                ),
            )
        } else {
            Box::pin(futures_util::stream::empty())
        };
    // `take_until` is from `futures_util::StreamExt` (fully qualified so it does not
    // shadow the in-scope `tokio_stream::StreamExt` used for `chain`/`filter_map`/`map`).
    let bounded = futures_util::StreamExt::take_until(
        futures_util::stream::select(replay_stream.chain(live), subtree_live),
        Box::pin(tokio::time::sleep(max)),
    );
    let stream = bounded.map(move |ev| {
        // Hold the subscription permit for the stream's lifetime; dropped with the
        // stream, releasing the slot. Same for `subscriber_guard` (B4): dropped
        // with the stream, decrementing `restact.events.subscribers`.
        let _keep = &permit;
        let _keep2 = &subscriber_guard;
        ev
    });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    // The stream's content is principal-dependent (read-ACL gated above), so mark
    // it uncacheable-by-identity (spec §HTTP-semantics: `Cache-Control: private` +
    // `Vary: Authorization`) — an intermediary must never serve one subscriber's
    // authenticated stream to another. Browsers don't cache event streams in
    // practice; the headers make the contract explicit for any cache in the path.
    let h = resp.headers_mut();
    h.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("Authorization"),
    );
    resp
}

/// Thin `HEAD` wrapper (L11): `/v1/{*path}` registers `HEAD` alongside the
/// other methods so a plain in-scope GET-equivalent read is reachable by
/// HEAD too (including for a sub-token, whose confinement gate treats GET and
/// HEAD identically — see `sub_tokens::enforce_object_scope`). HEAD is
/// normalized to GET for the ENTIRE inner dispatch (every branch — data
/// plane, verb invocation, management, SSE negotiation, accessor dispatch —
/// stays byte-identical to a real GET), then the response body is stripped
/// here at the very end, mirroring ordinary HTTP HEAD semantics (RFC 9110
/// §9.3.2: "identical to GET except no response content"). A non-HEAD
/// request passes straight through unchanged.
async fn handle_v1(
    method: Method,
    state: State<Arc<AppState>>,
    path: Path<String>,
    params: Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    use tracing::Instrument as _;
    let is_head = method == Method::HEAD;
    let eff_method = if is_head { Method::GET } else { method };
    // ADR-0100 D4: the ONE `restact.auth` span for this request, entered
    // around the whole dispatch (not just the `authenticate_request` call)
    // so it's the ambient parent for whatever `restact.invoke`/`restact.worker`
    // spans a downstream branch goes on to create — see `authenticate_request`'s
    // doc comment for why the span lives here and not in the shared function.
    let auth_span = telemetry::facade::auth_span();
    let resp = handle_v1_inner(eff_method, state, path, params, headers, body)
        .instrument(auth_span)
        .await;
    if is_head {
        let (parts, _) = resp.into_parts();
        Response::from_parts(parts, Body::empty())
    } else {
        resp
    }
}

/// Dispatcher for `/v1/<obj>:<verb>[/<property>]`. A bare verb is invoked
/// (GET function / POST action); a `/<property>` tail (code/policy/meta) is the
/// management plane (GET/PUT/DELETE). OPTIONS reports the supported methods.
async fn handle_v1_inner(
    method: Method,
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // An object path with a `.` or `..` segment is not addressable: refused before any other
    // outcome (the 404 of an unknown verb, PATCH's 405, OPTIONS' 204). The detail does not echo
    // the path. A `:verb` request is judged on the object part only.
    let obj_part = path.rsplit_once(':').map_or(path.as_str(), |(o, _)| o);
    if obj_part.split('/').any(|seg| seg == "." || seg == "..") {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "object path has a '.' or '..' segment".into(),
            "",
        );
    }
    if obj_part.len() > MAX_OBJECT_PATH_BYTES {
        return problem(StatusCode::BAD_REQUEST, "invalid-input", path_cap_detail(), "");
    }
    if path.contains(':') && obj_part.split('/').any(|seg| seg.starts_with('@')) {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "object path uses the reserved '@' namespace".into(),
            "",
        );
    }
    let (obj, rest) = match path.rsplit_once(':') {
        Some(x) => x,
        None => {
            // No `:verb` → the bare object path is the data plane (the noun;
            // ADR-0023). With accessor dispatch (ADR-0031) a CRUD request may be
            // mediated by a defined accessor verb; otherwise GET reads the object's
            // stored representation, PUT stores it, etc.
            if method == Method::OPTIONS {
                return options_data_plane(&state, &path);
            }
            let (principal, deleg) = match authenticate_request(&state, &headers).await {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            // ADR-0100 C.8 (D8 (iii)): the data plane's own deciding
            // resolution.
            telemetry::decide_graft(
                headers.get("traceparent").and_then(|v| v.to_str().ok()),
                !principal.is_anonymous(),
            );
            // A JSON body that repeats a member name is refused after authentication
            // (an anonymous mutation is a 401 first, body unparsed) and before any
            // authority or lookup decision.
            if method == Method::PUT {
                if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
                    return resp;
                }
                if let Some(resp) = data_plane::refuse_repeated_member(&headers, &body, &path) {
                    return resp;
                }
            }
            // Classified up front (before the sub-token gate below needs
            // them) so the v1 confinement amendment can refuse SSE/`?meta=`
            // reads STRUCTURALLY rather than relying on the branches further
            // down to individually remember to check `sub_scope`.
            let wants_sse =
                method == Method::GET && wants_event_stream(&headers) && state.events_enabled;
            let wants_meta_facet = method == Method::GET && params.contains_key("meta");
            // ADR-0092 D4 (v1-amended): a path-scoped sub-token's ENTIRE
            // authority is a direct GET/HEAD read of the stored
            // representation of an in-scope object — checked before anything
            // else can run. See `sub_tokens`'s module doc for the full
            // enforcement-scope rationale.
            if let Some(resp) = sub_tokens::enforce_object_scope(
                &principal,
                &method,
                &path,
                wants_sse,
                wants_meta_facet,
                &path,
            ) {
                return resp;
            }
            // ADR-0109 D5: a read-only grant admits only `GET`/`HEAD` here, decided
            // from the method and the grant alone, before policy, existence or the
            // anonymous-mutation rule, so the refusal is no existence oracle.
            if let Some(resp) = delegation::deny_change(&deleg, &method, &path) {
                return resp;
            }
            // ADR-0109 D7: a stream outlives revocation and its read gate runs once,
            // at subscribe, so SSE is refused under delegation whatever the grant.
            if wants_sse {
                if let Some(resp) = delegation::deny_surface(&deleg, &path) {
                    return resp;
                }
            }
            // M3: when auth is configured, an anonymous caller may not mutate.
            if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
                return resp;
            }
            // Event subscription (ADR-0039): a GET on the bare object path with
            // `Accept: text/event-stream` tails that topic's events over SSE
            // instead of returning the JSON representation — content negotiation
            // on the data-plane path. Read-ACL gated like the data-plane GET.
            // M5: only enter the SSE branch when eventing is enabled — the SAME flag
            // that gates the discovery `event-subscriptions` token and host
            // auto-publish. When disabled, a `text/event-stream` GET falls through to
            // the normal data-plane representation (the kill-switch is complete).
            if wants_sse {
                let last_id = last_event_id(&headers, &params);
                // ADR-0083 half 2: `?scope=subtree` opts this connection into
                // descendant deliveries too (the ancestor-walk mechanism). Any other
                // value (or absence) keeps today's exact-topic-only behavior —
                // byte-identical for a client that never sends the parameter.
                let subtree_scope = params.get("scope").map(String::as_str) == Some("subtree");
                let resp = sse_subscribe(&state, &path, &principal, last_id, subtree_scope, Preconditions::any_header(&headers));
                access_log(
                    "GET-SSE",
                    &format!("/v1/{path}"),
                    principal.label(),
                    resp.status(),
                );
                return resp;
            }
            let who = principal.label().to_string();
            // Object metadata channel (ADR-0031): `GET /v1/<obj>?meta=<facet>` reads
            // object-level info kept OUT of the representation (today `?meta=policy`,
            // the manage-gated `$policy` read-back). Checked before accessor dispatch
            // so a deployed `:get` accessor can't shadow it, and so it never collides
            // with the `?input=` accessor convention. GET-only.
            if method == Method::GET {
                if let Some(facet) = params.get("meta") {
                    let st = state.clone();
                    let (p2, facet2) = (path.clone(), facet.clone());
                    // `?meta=policy&raw=1` returns the STORED policy (ADR-0034);
                    // default returns the effective (defaults-filled) policy.
                    let raw = params
                        .get("raw")
                        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
                        .unwrap_or(false);
                    // ADR-0100 D4 "the one non-obvious wiring step": `meta_op`
                    // now enters a `restact.policy` span (the raw `$policy`
                    // read's manage-authority gate), so this hop needs the
                    // SAME span+dispatch carry-over `run_wasm_blocking`
                    // (`invoke.rs`) already does for the data-plane's own
                    // blocking hop — a bare `spawn_blocking` resolves the
                    // AMBIENT dispatcher on the blocking-pool's OS thread,
                    // which has never entered any span. Under a test's
                    // thread-local-scoped subscriber (`install_capture()`)
                    // that silently drops the span from the capture entirely;
                    // under production's process-global subscriber the span
                    // is still recorded, but as a SECOND, orphaned root
                    // (`parent: None`) rather than nested anywhere under this
                    // request's `http.server` — production is not spared,
                    // only differently broken (see the sub-token mint's own
                    // attenuation-read carry in `sub_tokens.rs` for the same
                    // defect, confirmed under both subscriber shapes).
                    let span = tracing::Span::current();
                    let dispatch = tracing::dispatcher::get_default(Clone::clone);
                    let pre = Preconditions::from_headers_deferred(&headers);
                    let resp = tokio::task::spawn_blocking(move || {
                        tracing::dispatcher::with_default(&dispatch, || {
                            let _entered = span.enter();
                            meta_op(&st, &p2, &facet2, &principal, raw)
                        })
                    })
                    .await
                    .unwrap_or_else(|j| {
                        problem(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal",
                            format!("meta task failed: {j}"),
                            &path,
                        )
                    });
                    // The facet has no entity-tag, so a tag list never matches and `*`
                    // sees it exist. Evaluated only on a served facet: the manage / read
                    // gate inside `meta_op` has already answered anyone it refuses.
                    let resp = if resp.status() == StatusCode::OK {
                        match pre.evaluate_read(None) {
                            Ok(()) => resp,
                            Err(preconditions::ReadPrecondition::Invalid(m)) => {
                                problem(StatusCode::BAD_REQUEST, "invalid-input", m, &path)
                            }
                            Err(preconditions::ReadPrecondition::Failed) => problem(
                                StatusCode::PRECONDITION_FAILED,
                                "precondition-failed",
                                format!("If-Match did not match ?meta={facet} of /v1/{path}"),
                                &path,
                            ),
                            Err(preconditions::ReadPrecondition::NotModified) => empty_response(StatusCode::NOT_MODIFIED),
                        }
                    } else {
                        resp
                    };
                    access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
                    return resp;
                }
            }
            // Accessor dispatch (ADR-0031): if enabled AND a representation accessor
            // for this method resolves on the object (or an ancestor), invoke it
            // through the ordinary verb path — inheriting its policy, capabilities,
            // composition, budget, and idempotency. The accessor's own `execute`
            // policy governs (the object-level override). Dispatch fires only when an
            // accessor is actually deployed, so default deployments are unchanged.
            //
            // NEVER for a sub-scoped principal (v1 amendment): dispatching to an
            // accessor is VERB invocation, which is refused for a sub-token
            // unconditionally — an in-scope GET always falls through to the raw
            // stored-representation read below instead.
            //
            // NEVER on a secrets-mount path, for any method (ADR-0087 D4/R1): no
            // guest holds a slot's value and the visible surface is the native one,
            // so an accessor deployed at the slot pattern or at an ancestor is not
            // consulted and the data plane serves the request.
            if state.accessor_dispatch && principal.sub_scope.is_none() && !crate::secrets::is_mount_path(&state, &path) {
                if let Some((kind, candidates)) = accessor_for_method(&method) {
                    // Try each candidate accessor in preference order; the first one
                    // DEPLOYED (ancestry walk) handles the request (ADR-0031/ADR-0037).
                    // GET prefers `:get` (the object's own representation) then `:list`
                    // (collection enumeration); PATCH prefers `:set` (partial/property
                    // write) then `:update` (full replace — back-compat). All candidates
                    // for a method share `kind`, so the response handling is uniform.
                    let resolved = candidates.iter().find_map(|name| {
                        let route = format!("{path}:{name}");
                        state.exec.resolve_kind(&route).map(|_| route)
                    });
                    if let Some(route) = resolved {
                        // A write an accessor serves can't honour a precondition (the
                        // accessor, not the host, decides what is stored), and a request
                        // that carries one must not be run as if it were unconditional:
                        // refuse it before the accessor runs. No store is read, so every
                        // backend and both executors agree.
                        if kind == VerbKind::Action && Preconditions::any_header(&headers) {
                            let resp = precondition_refused(&format!("/v1/{path}"), &route);
                            access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
                            return resp;
                        }
                        let resp = match kind {
                            VerbKind::Function => {
                                // Mirror the verb GET input rule: the body, or `?input=`, never both.
                                if params.contains_key("input") && !body.is_empty() {
                                    let resp = both_inputs_refused(&route);
                                    access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
                                    return resp;
                                }
                                let input = match params.get("input") {
                                    Some(v) => Bytes::copy_from_slice(v.as_bytes()),
                                    None => body,
                                };
                                let pre = Preconditions::from_headers_deferred(&headers);
                                invoke_op(&state, &route, VerbKind::Function, principal, input, pre, collect_request_headers(&headers, &deleg), deleg.as_ref().map(|d| d.actor.clone()))
                                    .await
                            }
                            VerbKind::Action => {
                                let idem = match invoke::idempotency_key(&headers, &route) {
                                    Ok(k) => k,
                                    Err(resp) => {
                                        access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
                                        return *resp;
                                    }
                                };
                                invoke_action(&state, &route, principal, idem, body, collect_request_headers(&headers, &deleg), deleg.as_ref().map(|d| d.actor.clone())).await
                            }
                        };
                        let resp = accessor_undeployed_to_not_found(resp, &route);
                        access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
                        // Returning HERE (an accessor served the CRUD request) means the
                        // data-plane mutation path (`data_plane_op` below, which fires
                        // `publish_write_event`/`fire_write_hook`/`on_object_delete`) is bypassed, so the HTTP
                        // request itself fires no lifecycle hook (ADR-0039). Hooks DO
                        // fire on an accessor's own `object.set`/`set-at` writes; the
                        // hook→write→hook recursion is bounded by `MAX_HOOK_DEPTH`.
                        return resp;
                    }
                }
            }
            // No accessor (or dispatch off): serve stored object data. The data
            // plane does synchronous FsStore I/O; run it off the async runtime
            // thread, like the invoke handlers (review M1). M2: route it through the
            // wasm in-flight limiter too — a PUT/DELETE can fire a lifecycle-hook
            // verb (wasm), so the permit bounds that work alongside the invoke paths
            // (a write itself is cheap; over-acquiring a permit for it is harmless).
            let st = state.clone();
            let delegated = deleg.is_some();
            let origin = ancestry_guard::operator_origin(&state, &headers, &principal, delegated);
            let actor = deleg.as_ref().map(|d| d.actor.clone());
            let (p2, m2) = (path.clone(), method.clone());
            // One parser for the data plane's `If-Match` / `If-None-Match`. A
            // malformed value is carried down and refused with a 400 only after
            // the caller's authority is established (RFC 9110 13.2.1), so a
            // caller without authority gets the 403/404 it would get anyway.
            let pre = if matches!(method, Method::GET | Method::HEAD | Method::PUT | Method::DELETE) {
                Preconditions::from_headers_deferred(&headers)
            } else {
                Preconditions::default()
            };
            // A repeated Content-Type is read first-wins by `HeaderMap::get`, so a filter
            // keyed on the last or joined value would see a different type than the host
            // acts on (#660). Refuse it here, after the same auth/M3/accessor steps.
            if method == Method::PUT && headers.get_all(CONTENT_TYPE).iter().count() > 1 {
                let resp = problem(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "invalid-input",
                    "the request carries more than one Content-Type; send exactly one".into(),
                    &path,
                );
                access_log(method.as_str(), &format!("/v1/{path}"), &who, resp.status());
                return resp;
            }
            let content_type = header_str(&headers, CONTENT_TYPE).map(String::from);
            // restact#1026: only PUT/DELETE can fire a hook; reads run no guest code.
            let slot = if matches!(method, Method::PUT | Method::DELETE) {
                match state.principal_inflight.try_acquire(&state, &principal, &path) {
                    Ok(s) => s,
                    Err(r) => {
                        access_log(method.as_str(), &format!("/v1/{path}"), &who, r.status());
                        return r;
                    }
                }
            } else {
                None
            };
            let resp = run_wasm_blocking(&state.wasm_limiter, move || {
                let _slot = slot;
                // ADR-0109 D9: the write's lifecycle events carry the actor.
                delegation::with_request_actor(actor, || {
                    data_plane_op(&st, &p2, &m2, &principal, body, pre, content_type, delegated, origin)
                })
            })
            .await
            .unwrap_or_else(|j| {
                problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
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

    let (principal, deleg) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0100 C.8 (D8 (iii)): the verb/management arm's own deciding
    // resolution.
    telemetry::decide_graft(
        headers.get("traceparent").and_then(|v| v.to_str().ok()),
        !principal.is_anonymous(),
    );
    // A JSON body that repeats a member name is refused after authentication (an
    // anonymous mutation is a 401 first, body unparsed) and before any authority or
    // lookup decision.
    if matches!(
        (property.as_deref(), &method),
        (Some("policy"), &Method::PUT) | (Some("props"), &Method::PUT) | (Some("rollback"), &Method::POST)
    ) {
        if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
            return resp;
        }
        if let Some(resp) = strict_json::repeat_refusal(&body, &route) {
            return resp;
        }
        // #863: U+0000 in a string or member name, likewise refused before any lookup.
        if let Some(resp) = strict_json::nul_refusal(&body, &route) {
            return resp;
        }
    }
    // ADR-0092 D4 (v1-amended): a path-scoped sub-token has NO authority on
    // this arm at all — verb invocation (function via GET or action via
    // POST) and every management-plane property read/write
    // (`:verb/code|policy|props|history`) are refused unconditionally,
    // regardless of method. A v1 sub-token's only permitted operation is a
    // direct GET/HEAD on the BARE object path (the other arm of this
    // function, above) — `obj:verb...` is never that, even when `obj` is
    // itself in scope and the method is GET (closes C1/H3/L13/L14 — see
    // `sub_tokens`'s module doc for the full reasoning).
    if let Some(resp) = sub_tokens::deny_unscoped(&principal, &route) {
        return resp;
    }
    // ADR-0109 D5: a read-only grant admits only `GET` (HEAD arrives here as GET)
    // on this arm: a function invocation or a management-plane read. An action,
    // a `:verb/code|policy|props` write and a rollback are changes. Decided from
    // the method and the grant alone, before policy or existence.
    if let Some(resp) = delegation::deny_change(&deleg, &method, &route) {
        return resp;
    }

    // The 405 sites below (a wrong-method invocation, a method the property does
    // not support) all get the OPTIONS method set as `Allow`.
    let allow_prop = property.clone();
    let resp = match property {
        Some(prop) => {
            // M3: a `:verb` management mutation (PUT/DELETE on code/policy/props) is
            // owner-gated, so an anonymous caller may not perform it when auth is
            // configured. Action INVOCATION (the `None` arm below) is execute-policy-
            // gated, so a public action may still be invoked anonymously.
            if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
                return resp;
            }
            // `PUT :verb/code` takes no query parameter, so any is unknown.
            if prop == "code" && method == Method::PUT {
                if let Some(name) = params.keys().min() {
                    return management::unknown_param_problem(&[name.as_str()], &[], &route);
                }
            }
            // The management plane can do CPU-bound wasm work (compile-only source
            // validation on PUT :code) and synchronous FsStore I/O; run it off the
            // async runtime thread like the data plane / invoke handlers (perf-F5).
            let st = state.clone();
            let (r2, pr, h2, m2, dg) = (
                route.clone(),
                principal.clone(),
                headers.clone(),
                method.clone(),
                deleg.clone(),
            );
            // ADR-0100 D4 "the one non-obvious wiring step" (see `invoke.rs`'s
            // `run_wasm_blocking` doc comment): carry both the span and the dispatch
            // across the thread hop, or `object_binding_gate`'s `restact.policy` span
            // (and the `restact.verb.*` management spans) minted inside `property_op`
            // are silently dropped by a thread-local-only subscriber.
            let carry_span = tracing::Span::current();
            let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
            // restact#491 / ADR-0123: the three writes that re-validate a source verb hold an
            // in-flight wasm permit like an invocation. It is taken HERE, before the blocking
            // task takes the per-verb lock, so the order (permit, then lock) matches
            // `POST /v1/modules`; a bounded wait, then 503 + Retry-After.
            let validates = matches!(
                (prop.as_str(), &method),
                ("code", &Method::PUT) | ("policy", &Method::PUT) | ("rollback", &Method::POST)
            );
            let slot = if validates {
                match state.principal_inflight.try_acquire(&state, &principal, &route) {
                    Ok(s) => s,
                    Err(r) => return r,
                }
            } else {
                None
            };
            let permit = if validates {
                match invoke::acquire_wasm_permit(&state.wasm_limiter, Some(std::time::Duration::from_secs(5))).await {
                    Some(p) => Some(p),
                    None => return http_util::wasm_saturated_problem(&route),
                }
            } else {
                None
            };
            let run = move || {
                let _slot = slot;
                tracing::dispatcher::with_default(&carry_dispatch, || {
                    let _entered = carry_span.enter();
                    property_op(&st, &r2, &prop, &m2, &pr, &dg, &h2, body)
                })
            };
            let joined = match permit {
                Some(p) => invoke::run_with_permit(p, run).await,
                None => tokio::task::spawn_blocking(run).await,
            };
            joined
                .unwrap_or_else(|j| {
                    problem(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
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
                // a safe/cacheable function (ADR-0021). A request carrying both is
                // refused: a body-derived response must not sit under a URL keyed
                // by `?input=`.
                if params.contains_key("input") && !body.is_empty() {
                    let resp = both_inputs_refused(&route);
                    log_invocation_access("GET", &route, principal.label(), resp.status());
                    return resp;
                }
                let input = match params.get("input") {
                    Some(v) => Bytes::copy_from_slice(v.as_bytes()),
                    None => body,
                };
                let pre = Preconditions::from_headers_deferred(&headers);
                // ADR-0100 D10: capture the subject before `principal` moves
                // into `invoke_op` below, so a `RESTACT_ACCESS_LOG_INVOCATIONS`
                // access line can still name who made the call.
                let who = principal.label().to_string();
                let resp = invoke_op(&state, &route, VerbKind::Function, principal, input, pre, collect_request_headers(&headers, &deleg), deleg.as_ref().map(|d| d.actor.clone())).await;
                log_invocation_access("GET", &route, &who, resp.status());
                resp
            }
            Method::POST => {
                // An action's writes are buffered and committed by the verb, not
                // checked against a stored tag, so a precondition on it can't be
                // honoured: refuse it rather than run the action unconditionally.
                if Preconditions::any_header(&headers)
                    && state.exec.resolve_kind(&route) == Some(VerbKind::Action)
                {
                    return precondition_refused(&format!("/v1/{route}"), &route);
                }
                // The cap is a validity check on the header, so it holds in async mode too.
                let idem = match invoke::idempotency_key(&headers, &route) {
                    Ok(k) => k,
                    Err(resp) => {
                        log_invocation_access("POST", &route, principal.label(), resp.status());
                        return *resp;
                    }
                };
                // F-4: `Prefer: respond-async` → 202 + operation resource.
                let want_async = headers
                    .get("prefer")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.contains("respond-async"))
                    .unwrap_or(false);
                // Operations are owner-scoped by the caller's label, and every
                // anonymous caller shares "anonymous", so under configured auth an
                // anonymous caller's preference is ignored and the action runs
                // synchronously (like its Idempotency-Key, see `invoke_action`).
                let want_async = want_async && !state.is_anonymous_under_auth(&principal);
                if want_async {
                    // ADR-0100 D10 fix round (R4/I5): `start_async` returns
                    // before this branch could log — an async-accepted
                    // invocation must still emit exactly one `access` line,
                    // carrying the RESPONSE the caller received (202, or a
                    // quota/saturation refusal), same as a synchronous call.
                    let who = principal.label().to_string();
                    let resp = start_async(&state, &route, principal, body, deleg.as_ref().map(|d| d.actor.clone()));
                    log_invocation_access("POST", &route, &who, resp.status());
                    return resp;
                }
                let who = principal.label().to_string();
                let resp = invoke_action(&state, &route, principal, idem, body, collect_request_headers(&headers, &deleg), deleg.as_ref().map(|d| d.actor.clone())).await;
                log_invocation_access("POST", &route, &who, resp.status());
                resp
            }
            _ => problem(
                StatusCode::METHOD_NOT_ALLOWED,
                "method-not-allowed",
                "invoke with GET (function) or POST (action); manage code via :verb/code".into(),
                &route,
            ),
        },
    };
    with_allow_on_405(&state, &route, allow_prop.as_deref(), resp)
}

/// `400 invalid-input` for an `If-Match` / `If-None-Match` on a request whose
/// route can't evaluate it (an accessor-served write, a verb-route action).
fn precondition_refused(route: &str, instance: &str) -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        "invalid-input",
        format!(
            "{route} does not accept If-Match or If-None-Match: the write is made by a verb, not checked against a stored ETag. Resend without the header"
        ),
        instance,
    )
}

/// `400 invalid-input` for a function request carrying both `?input=` and a body: a body-derived
/// response must not sit under a URL whose cache key is the `?input=` value.
fn both_inputs_refused(route: &str) -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        "invalid-input",
        "a function request takes its input from the `input` query parameter or the request body, not both".to_string(),
        route,
    )
}

fn header_str(headers: &HeaderMap, name: axum::http::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Snapshot the request headers (names lowercased) for the verb request context
/// (ADR-0052/0053): a native verb reads `Accept` for negotiation and, e.g.,
/// `Signature`/`Digest`/`Date` for federation. Non-UTF-8 header values are dropped.
fn collect_request_headers(
    headers: &HeaderMap,
    deleg: &Option<delegation::Delegation>,
) -> Vec<(String, String)> {
    headers
        .iter()
        // ADR-0109 D7: under delegation a verb is never handed the raw delegated
        // bearer to replay, so `Authorization` is withheld from the request
        // context (a native verb's `NativeCtx::header` reads only this).
        .filter(|(k, _)| deleg.is_none() || !delegation::withheld_header(k.as_str()))
        .filter_map(|(k, v)| {
            v.to_str().ok().map(|s| (k.as_str().to_ascii_lowercase(), s.to_string()))
        })
        .collect()
}

/// ADR-0138 A3: the accessor resolved at the dispatch pre-check and was undeployed before the call
/// ran. The bare path named no verb, so the caller gets the data plane's `404 not-found`, never
/// `verb-not-deployed`.
fn accessor_undeployed_to_not_found(resp: Response, route: &str) -> Response {
    if resp.extensions().get::<http_util::VerbNotDeployedMarker>().is_some() {
        return problem(StatusCode::NOT_FOUND, "not-found", "not found".into(), route);
    }
    resp
}

/// The accessor names a bare-object `GET` dispatches to, in preference order.
pub(crate) const GET_ACCESSORS: &[&str] = &["get", "list"];

/// The representation accessors a bare-object HTTP method may dispatch to, in
/// **preference order**, plus the kind they share (ADR-0031 + ADR-0037, draft
/// §Active Properties). The first candidate actually deployed handles the request:
///
/// - `GET` → `get` (the object's own representation) then `list` (collection
///   enumeration) — both functions.
/// - `PUT` → `update` (full replace).
/// - `PATCH` → `set` (single-property / partial write) then `update` (full replace,
///   so a PATCH still reaches a `:update`-only object — back-compatible).
/// - `POST` → `create`; `DELETE` → `delete`.
///
/// Other methods have no accessor mapping. All candidates for a given method share
/// the returned `VerbKind`, so the caller's response handling is uniform.
fn accessor_for_method(method: &Method) -> Option<(VerbKind, &'static [&'static str])> {
    match *method {
        Method::GET => Some((VerbKind::Function, GET_ACCESSORS)),
        Method::PUT => Some((VerbKind::Action, &["update"])),
        Method::PATCH => Some((VerbKind::Action, &["set", "update"])),
        Method::POST => Some((VerbKind::Action, &["create"])),
        Method::DELETE => Some((VerbKind::Action, &["delete"])),
        _ => None,
    }
}

#[cfg(test)]
mod cors_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    // The `RESTACT_CORS_ALLOW_ORIGIN` value is a local here, so the process environment is
    // never touched and no other test can race it.
    #[test]
    fn cors_layer_env_gated() {
        // restact#1030: the value is a local, never the process environment, so a spawned
        // host or a parallel test cannot see it.
        let mut val: Option<String>;
        let no_trusted = || auth::TrustedHeaders::default();
        let cors_secret = b"cors-test-secret".to_vec();

        // 1. Unset → no layer.
        val = None;
        assert!(cors_layer(&origin_guard::CorsOrigins::parse(val.as_deref()), None, no_trusted()).is_none(), "unset env var → CORS off");

        // 2. Empty → still no layer.
        val = Some("  ".to_string());
        assert!(
            cors_layer(&origin_guard::CorsOrigins::parse(val.as_deref()), None, no_trusted()).is_none(),
            "empty/whitespace env var → CORS off"
        );

        // 3. A specific origin → a layer that emits the allow-origin header on a
        //    preflight. Drive it through a tiny router via `oneshot`.
        val = Some("http://localhost:8090".to_string());
        let layer = cors_layer(&origin_guard::CorsOrigins::parse(val.as_deref()), None, no_trusted()).expect("set env var → CORS on");
        let app = axum::Router::new()
            .route("/v1", get(|| async { "ok" }))
            .layer(layer);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let resp = rt.block_on(async {
            app.oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/v1")
                    .header(header::ORIGIN, "http://localhost:8090")
                    .header("access-control-request-method", "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        // tower-http auto-handles the preflight (200/204) and reflects the origin.
        assert!(
            resp.status() == StatusCode::OK || resp.status() == StatusCode::NO_CONTENT,
            "preflight handled, got {}",
            resp.status()
        );
        let allow_origin = resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        assert_eq!(
            allow_origin.as_deref(),
            Some("http://localhost:8090"),
            "allow-origin reflects the configured origin"
        );

        // 4. `*` → wildcard allow-origin.
        val = Some("*".to_string());
        let layer = cors_layer(&origin_guard::CorsOrigins::parse(val.as_deref()), None, no_trusted()).expect("`*` → CORS on");
        let app = axum::Router::new()
            .route("/v1", get(|| async { "ok" }))
            .layer(layer);
        let resp = rt.block_on(async {
            app.oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/v1")
                    .header(header::ORIGIN, "http://anywhere.example")
                    .header("access-control-request-method", "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("*"),
            "`*` → wildcard allow-origin"
        );

        // 5. ADR-0092 D6 (v1-amended, H2 fix): an explicit origin list (NOT
        // `*`) still narrowly allows `Origin: null` for a GENUINE sub-token
        // read — declared at preflight (Access-Control-Request-Headers:
        // authorization + Access-Control-Request-Method: GET/HEAD) and, on
        // the actual request, only after FULL cryptographic verification
        // against the real configured secret — while an ORDINARY bearer, a
        // sub-token-SHAPED-but-wrongly-signed bearer, and a mutating method
        // all get NO allowance, and credentials are never reflected either
        // way (this layer never calls `.allow_credentials(true)`).
        val = Some("http://localhost:8090".to_string());
        let layer = cors_layer(&origin_guard::CorsOrigins::parse(val.as_deref()), Some(cors_secret.clone()), no_trusted()).expect("set env var → CORS on");
        let app = axum::Router::new()
            .route("/v1", get(|| async { "ok" }))
            .layer(layer);

        // 5a. Preflight declaring an Authorization header + a GET follow-up,
        // from Origin: null.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("OPTIONS")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header("access-control-request-method", "GET")
                        .header("access-control-request-headers", "authorization")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("null"),
            "preflight declaring Authorization + GET from Origin: null is allowed"
        );
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(),
            "never reflects credentials"
        );

        // 5a-neg. H2: a preflight declaring a MUTATING follow-up method gets
        // NO allowance — a v1 sub-token is read-only.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("OPTIONS")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header("access-control-request-method", "PUT")
                        .header("access-control-request-headers", "authorization")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "a preflight declaring PUT from Origin: null must NOT be allowed"
        );

        // 5b. The actual request, carrying a GENUINELY-signed sub-token —
        // allowed, no credential reflection.
        let sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "ws/1", "exp": 9999999999u64}),
            &cors_secret,
        );
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("null"),
            "an actual, genuinely-signed sub-token request from Origin: null is allowed"
        );
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());

        // 5b-neg. H2 core fix: a token SHAPED like a sub-token (right `aud`/
        // `prefix`/`exp`) but signed with the WRONG key gets NO allowance —
        // the pre-fix version of this test minted 5b/5c's tokens with a key
        // CORS never checked at all, which is exactly the bug this closes.
        let bogus_signed = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "ws/1", "exp": 9999999999u64}),
            b"attacker-does-not-know-the-real-secret",
        );
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {bogus_signed}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "a sub-token-SHAPED bearer signed with the WRONG key must NOT be allowed"
        );

        // 5c. An ORDINARY bearer (no sub-token aud), genuinely signed, from
        // Origin: null gets NO allowance — the allowance is sub-token-specific,
        // not a blanket null opening.
        let ordinary = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "alice", "exp": 9999999999u64}),
            &cors_secret,
        );
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {ordinary}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "an ordinary bearer from Origin: null is NOT allowed"
        );

        // 5c-neg. A mutating method on the actual request, even with a
        // genuine sub-token bearer, gets NO allowance.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "a PUT with a sub-token bearer from Origin: null is NOT allowed"
        );

        // 5d. `Origin: null` with no Authorization at all — not allowed either.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        // 5e. H2 residual fix: a layer built with a configured TRUSTED
        // forwarded-identity header refuses the allowance for a genuine
        // sub-token bearer when THIS request also carries that trusted
        // header — the real `authenticate_request` chain would serve it as
        // the ambient full-authority principal, ignoring the sub-token
        // bearer entirely, so CORS must not open the door for it either.
        let trusted = auth::TrustedHeaders {
            subject_header: Some("x-forwarded-user".into()),
            ..Default::default()
        };
        let layer2 = cors_layer(&origin_guard::CorsOrigins::parse(val.as_deref()), Some(cors_secret.clone()), trusted).expect("set env var → CORS on");
        let app2 = axum::Router::new()
            .route("/v1", get(|| async { "ok" }))
            .layer(layer2);
        let resp = rt.block_on(async {
            app2.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                        .header("x-forwarded-user", "ambient-admin")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "ambient trusted-header identity on this request must refuse the sub-token allowance"
        );
        // Sanity: the SAME layer, on a request WITHOUT the trusted header,
        // still allows the genuine sub-token bearer normally.
        let resp = rt.block_on(async {
            app2.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1")
                    .header(header::ORIGIN, "null")
                    .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("null")
        );
    }

    /// A browser client reads the accessor advisory off a deploy or policy write, so it
    /// is listed in `Access-Control-Expose-Headers` beside the headers already exposed.
    #[test]
    fn expose_headers_list_the_accessor_advisory() {
        let layer = cors_layer(
            &origin_guard::CorsOrigins::parse(Some("http://localhost:8090")),
            None,
            auth::TrustedHeaders::default(),
        )
        .expect("CORS on");
        let app = axum::Router::new()
            .route("/v1", get(|| async { "ok" }))
            .layer(layer);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let resp = rt.block_on(async {
            app.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1")
                    .header(header::ORIGIN, "http://localhost:8090")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        let exposed = resp
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        // Control: the layer is exposing headers at all.
        assert!(exposed.contains("etag") && exposed.contains("restact-read-set"), "{exposed}");
        assert!(exposed.contains("restact-warning"), "restact-warning must be exposed: {exposed}");
    }
}

#[cfg(test)]
mod sse_exemption_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request};

    fn req(method: &str, uri: &str, accept: Option<&str>) -> axum::extract::Request {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(a) = accept {
            b = b.header(header::ACCEPT, a);
        }
        b.body(Body::empty()).unwrap()
    }

    /// M2.1: only a bare-object GET (`/v1/<obj>`, no `:verb`) with the event-stream
    /// Accept is the SSE subscribe — and only that is exempt from the request
    /// timeout. A verb invocation (a colon, raw or encoded), a non-GET method, the
    /// collection endpoint, or a missing Accept all stay bounded.
    #[test]
    fn sse_exemption_is_scoped_to_the_subscribe_path() {
        let sse = Some("text/event-stream");
        // The genuine subscribe → exempt.
        assert!(is_sse_subscribe(&req("GET", "/v1/room/42", sse)));
        assert!(is_sse_subscribe(&req("GET", "/v1/topic", sse)));
        // A verb invocation must NOT be exempt, even with a spoofed Accept.
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic:run", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic%3arun", sse))); // encoded colon
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic%3Arun", sse)));
        // Not a GET, no Accept, or the collection endpoint → not exempt.
        assert!(!is_sse_subscribe(&req("POST", "/v1/topic", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/v1/topic", None)));
        assert!(!is_sse_subscribe(&req("GET", "/v1", sse)));
        assert!(!is_sse_subscribe(&req("GET", "/.well-known/restact", sse)));
    }
}

#[cfg(test)]
mod bind_address_tests {
    use super::single_bind_address;
    use std::net::SocketAddr;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn no_address_is_an_error() {
        let e = single_bind_address("nowhere.invalid:80", &[]).unwrap_err();
        assert!(e.contains("RESTACT_BIND") && e.contains("nowhere.invalid:80"), "{e}");
    }

    #[test]
    fn one_address_is_bound() {
        assert_eq!(single_bind_address("localhost:80", &[a("127.0.0.1:80")]).unwrap(), a("127.0.0.1:80"));
    }

    #[test]
    fn two_addresses_are_refused_naming_both_and_asking_for_a_literal() {
        let e = single_bind_address("localhost:80", &[a("127.0.0.1:80"), a("[::1]:80")]).unwrap_err();
        assert!(e.contains("RESTACT_BIND=localhost:80") && e.contains("2 addresses"), "{e}");
        assert!(e.contains("127.0.0.1:80") && e.contains("[::1]:80"), "{e}");
        assert!(e.contains("IP literal"), "{e}");
    }
}

#[cfg(test)]
mod accessor_undeployed_tests {
    use super::*;
    use axum::http::StatusCode;

    async fn body_of(resp: Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec()
    }

    #[tokio::test]
    async fn an_absent_accessor_becomes_the_data_planes_not_found() {
        let marked = http_util::invoke_error_to_problem("r", wasm_exec::InvokeError::VerbNotDeployed);
        assert_eq!(marked.status(), StatusCode::NOT_FOUND);
        let out = accessor_undeployed_to_not_found(marked, "p/o");
        assert_eq!(out.status(), StatusCode::NOT_FOUND);
        let v: serde_json::Value = serde_json::from_slice(&body_of(out).await).expect("json");
        assert_eq!((v["restact_code"].as_str(), v["detail"].as_str()), (Some("not-found"), Some("not found")), "{v}");
    }

    #[tokio::test]
    async fn a_deployed_accessors_own_not_found_is_untouched_byte_for_byte() {
        for body in [
            // Its own `not-found`, and a body that merely mentions the absent-route code.
            http_util::invoke_error_to_problem("r", wasm_exec::InvokeError::Guest { code: "not-found".into(), message: "mine".into() }),
            http_util::problem(StatusCode::NOT_FOUND, "not-found", "restact_code verb-not-deployed".into(), "r"),
        ] {
            // Rebuild from the original parts so the response extensions (the marker) survive.
            let (parts, b) = body.into_parts();
            let bytes_in = axum::body::to_bytes(b, usize::MAX).await.expect("body").to_vec();
            let rebuilt = Response::from_parts(parts, Body::from(bytes_in.clone()));
            let out = accessor_undeployed_to_not_found(rebuilt, "p/o");
            assert_eq!(out.status(), StatusCode::NOT_FOUND);
            assert_eq!(body_of(out).await, bytes_in);
        }
    }

    #[tokio::test]
    async fn a_success_passes_through() {
        let out = accessor_undeployed_to_not_found(Response::new(Body::from("hello")), "p/o");
        assert_eq!(out.status(), StatusCode::OK);
        assert_eq!(body_of(out).await, b"hello");
    }

    /// The race this guards (an accessor undeployed between the dispatch pre-check and the call)
    /// is not driven through the router: that would need a full delegating `Executor` whose
    /// `resolve_kind` claims an undeployed accessor. The route is untested end to end; this pins
    /// only that the call site is the response of the bare-path accessor arm.
    #[test]
    fn the_bare_path_arm_applies_the_conversion() {
        let src = include_str!("lib.rs");
        // Two occurrences: the call site, and this literal.
        assert_eq!(src.matches("let resp = accessor_undeployed_to_not_found(resp, &route);").count(), 2);
    }
}
