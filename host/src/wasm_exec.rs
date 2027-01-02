//! In-process Wasmtime executor — Phase 1 spike (milestones A–C).
//!
//! Responsibilities:
//!   * compile + introspect uploaded components (the upload pipeline calls these)
//!   * invoke a verb under wall-clock (epoch), CPU (fuel), and memory limits
//!   * **composition**: a running verb may call another via `compose.invoke`,
//!     subject to a declared call graph, depth/fan-out/cycle limits, capability
//!     attenuation, and a SINGLE fuel budget shared across the whole call tree.
//!
//! A std-based guest imports `wasi:*` even when unused; we satisfy those with an
//! EMPTY `WasiCtx` (no preopens, no env, no network) — linked but no authority.
//!
//! The linker is built once and an `InstancePre` is cached per component
//! (Milestone E-1), so the hot path only instantiates. Remaining Milestone E
//! simplification: capability attenuation is structural (every verb gets the
//! same minimal capability set) rather than a per-call intersection. Sub-verb
//! failures still surface as catchable structured errors rather than
//! hard-aborting the tree via trap, but their restact_code + HTTP status are
//! faithful to the frozen §Errors table (Milestone 0).

use crate::store::AttrsExt;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, Store};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::ancestry_guard::CreateOrigin;
use crate::auth::Principal;
use crate::coordinator::Coordinator;
use crate::failure::{ChildFailures, Failure, FailureKind, Language};
use crate::frames::site::HookCaller;
use crate::http_verb::webhook::account::CostAccount;
use crate::page_token::{PageTokenError, PageTokenKey, Position, QueryIdentity, TokenPlane};
use crate::policy::{render_subjects, Action, Policy, PropScope, PropertyDef};
use crate::quota::Quotas;
use crate::registry::{rule_named, CodeFault, DeclaredGrants, DeployedVerb, PropertyRule, Registry, VerbInfo};
use crate::site_checks::asking::Asking;
use crate::site_checks::judge::Judge;
use crate::store::{now_unix, sha256_hex, DeploymentRecord, PropertyDefRecord, Store as VerbStore};
use crate::sync::LockExt;

// Pure, Wasmtime-free pieces live in submodules so they are testable in
// isolation and this file stays focused on the execution core. The types module
// is re-exported wholesale so existing `crate::wasm_exec::{InvokeError, …}` paths
// keep resolving.
mod frame;
pub(crate) mod props;
mod types;

// The inherent `impl WasmtimeExecutor` is split by concern across these child
// modules; the `Executor` trait impl that the protocol layer talks to lives in
// `executor_impl`. Splitting an inherent impl across descendant modules leaves
// the type's API and field visibility unchanged — each block is just
// `impl WasmtimeExecutor` over `super`'s items (`use super::*`). What stays in
// this parent is the execution *engine*: the bindgen world, `HostState` + its
// `Host` impls, `ExecCtx`, and `invoke_core`/`run_tree`/`instantiate_and_call`.
mod ancestry;
mod anchor_delete;
mod clocks;
// Charged-bytes rule for the loaded-component cache (ADR-0168).
pub(crate) mod component_charge;
mod creation;
mod data;
#[cfg(all(test, feature = "postgres"))]
pub(crate) use data::inherit_test_hooks::holder_task;
mod deploy;
mod governor_hold;
use creation::{BlobCharge, Creation, SizedRow, ADMISSION, AUTHORITY};
pub(crate) use deploy::{begin_validation_ledger, effective_event_grant, effective_llm_grant, take_validation_spend};
pub use deploy::{PreparedDeploy, PreparedReplace};
use governor_hold::{with_governor_hold, GovernorHold, MOVED_DETAIL};
pub(crate) use manage::{only_opens, owner_only_reasons};
pub use manage::{CodeTarget, InheritedDefinition, Overridden, OverrideWrite};
mod component_count;
mod executor_impl;
mod lifecycle;
pub(crate) use component_count::check_component_count;
pub(crate) use lifecycle::parse_max_component_functions;
pub use lifecycle::StoreRole;
pub(crate) use lifecycle::{deploy_error_of, refresh_failure};
pub(crate) use lifecycle::{engine_config, CompileLimits};
mod manage;
mod member_list;
mod pool_share;
mod pre_cache;
// The native-verb surface (`NativeCtx`, `NativeVerbSpec`, `register_native_verb`) is
// the public embedding API (ADR-0052). In the standalone binary its methods look
// unused; they become live API once the crate is consumed as a library (Phase 3) and
// when an embedder registers native verbs — so the dead-code lint is allowed here.
#[allow(dead_code)]
mod native;
/// The `source_media_type` of a host-implemented verb; discovery keys the native descriptor on it.
pub(crate) const NATIVE_SOURCE_MEDIA_TYPE: &str = "application/x-native";

pub(crate) use native::on_blocking_pool;
pub use native::{NativeCtx, SubjectForm};
// `NativeVerbSpec` is part of the embedding API (Phase 3 `HostBuilder`); the bin does
// not construct one yet, so its re-export is allowed-unused until then.
#[allow(unused_imports)]
pub use native::{NativeVerbSpec, Shadow};
pub use types::*;
// ADR-0095 D6's budget plane (`budget.rs`) drives its two-writer
// CAS discipline directly over `ExecCtx::write_host_row` (it only ever holds
// an `&ExecCtx`, never a `WasmtimeExecutor` — see the narrow-accessors block above),
// so it needs this precondition type; `data` is otherwise a private submodule.
#[cfg(test)]
pub(crate) use data::inherit_test_hooks;
pub(crate) use data::secret_records;
use data::settle::{settle_read, Turn};
use data::store_fault;
pub(crate) use data::store_fault_answer;
pub(crate) use data::store_fault_def_key;
pub(crate) use data::BlobReadError;
use data::BoundDecision;
pub(crate) use data::CascadeMode;
pub(crate) use data::MALFORMED_PRECONDITION;
#[cfg(test)]
pub(crate) use data::MEMBERS_COPIED;
pub(crate) use data::{ancestor_paths, governs_descendants};
pub(crate) use data::{check_object_size_stamped, WritePrecondition};
pub(crate) use data::{withheld_for_log, Withheld};

/// A native (host-implemented) verb body (ADR-0052): a host Rust closure invoked
/// with a [`NativeCtx`] (the trusted analogue of a wasm guest's capabilities), it
/// returns the verb's output payload or a structured `invocation-error` — exactly the
/// shape of the 0.1.0 `invoke(payload) -> result<payload, invocation-error>` export,
/// so a native verb is indistinguishable from a wasm one at the boundary.
pub type NativeHandler =
    std::sync::Arc<dyn Fn(&mut NativeCtx) -> std::result::Result<Vec<u8>, InvocationError> + Send + Sync>;

pub(crate) use frame::resolve_source_validate_wall_ms;
pub(crate) use frame::MAX_SOURCE_BYTES;
use frame::{frame, looks_like_component, run_mode, FRAME_VALIDATE, VALIDATE_LIMITS};
use props::{is_reserved_property, prop_read, prop_write_check, Deny};

// The host binds the SUPERSET world (host + compose + object + event + llm + request +
// response), so it can instantiate verbs built against any of `plugin`, `plugin-compose`,
// `plugin-object`, `plugin-object-compose`, `plugin-object-event`,
// `plugin-object-compose-event`, `plugin-llm`, `plugin-object-llm`, or the other `*-http-handler`
// worlds (ADR-0161): Wasmtime
// only wires the imports a component actually declares, so a verb that imports
// neither `compose` nor `object` nor `event` nor `llm` simply never has them
// linked — deny-by-default falls out for free. Adding an import is additive, so every
// already-compiled component built against a narrower world keeps linking.
wasmtime::component::bindgen!({
    world: "plugin-object-compose-event-llm-http-handler",
    path: "wit",
    // ADR-0071 A5: `object.query` has no error variant, so a refused cursor traps the guest
    // through a typed host error.
    // restact#999: `get-bytes`/`get-bytes-at` return an option, which cannot carry a store fault;
    // a fault traps the guest through a typed host error rather than reading as "no value".
    imports: {
        "rest-act:plugin/object.query": trappable,
        "rest-act:plugin/object.query-select": trappable,
        "rest-act:plugin/object.get-bytes": trappable,
        "rest-act:plugin/object.get-bytes-at": trappable,
        // restact#1011: the same for the JSON reads that touch a record other than the
        // snapshot: a store fault is an unavailable trap, never "no value" / an empty shape.
        "rest-act:plugin/object.get": trappable,
        "rest-act:plugin/object.get-at": trappable,
        "rest-act:plugin/object.get-many-at": trappable,
        "rest-act:plugin/object.shape": trappable,
        "rest-act:plugin/object.shape-at": trappable,
        // The ancestor-creation probe's deadline ends the frame as a trap, so a guest cannot catch it and
        // go on (ADR-0118).
        "rest-act:plugin/object.set": trappable,
        "rest-act:plugin/object.set-at": trappable,
        "rest-act:plugin/object.set-at-if": trappable,
        "rest-act:plugin/object.update-at": trappable,
        "rest-act:plugin/object.update-at-if": trappable,
        "rest-act:plugin/object.set-bytes": trappable,
        "rest-act:plugin/object.set-bytes-at": trappable,
        "rest-act:plugin/object.set-subject": trappable,
        "rest-act:plugin/object.set-subject-at": trappable,
        // A call started past the frame's wall ends the frame as a trap too, so a guest cannot catch the
        // refusal and go on.
        "rest-act:plugin/object.remove-at": trappable,
        "rest-act:plugin/object.remove-at-if": trappable,
        "rest-act:plugin/object.delete-at": trappable,
        "rest-act:plugin/object.remove-bytes-at": trappable,
        "rest-act:plugin/event.publish": trappable,
        "rest-act:plugin/event.publish-ephemeral": trappable,
        "rest-act:plugin/llm.complete": trappable,
        // A pairwise subject needs the identity key; a frame without one traps rather than
        // answering the real value (ADR-0173).
        "rest-act:plugin/identity.subject": trappable,
        "rest-act:plugin/identity.invoker": trappable,
        // A source-language verb deployed without `http=true` ends the invocation on any call of these.
        "rest-act:plugin/request.method": trappable,
        "rest-act:plugin/request.header": trappable,
        "rest-act:plugin/request.query": trappable,
        "rest-act:plugin/request.query-all": trappable,
        "rest-act:plugin/response.set-status": trappable,
        "rest-act:plugin/response.set-header": trappable,
        "rest-act:plugin/response.set-content-type": trappable,
    },
});

// `InvocationError` is brought into module scope by `bindgen!` (the world
// `use`s it); only `LogLevel` needs importing.
use rest_act::plugin::object::PropertyValue;
use rest_act::plugin::types::LogLevel;

/// A stored value as it crosses the WIT boundary (ADR-0136 D1): a string as `text`, anything else
/// as `json` carrying its canonical text.
pub(crate) fn value_out(v: &serde_json::Value) -> PropertyValue {
    match v {
        serde_json::Value::String(s) => PropertyValue::Text(s.clone()),
        other => PropertyValue::Json(crate::store::value_text(other)),
    }
}

/// A guest's `property-value` as a stored value: `text` is a string; `json` must parse, pass the
/// number rule and not be `null`, and a `json` string is stored as that string (ADR-0136 D1, D2).
pub(crate) fn value_in(pv: PropertyValue) -> std::result::Result<serde_json::Value, InvokeError> {
    let bad = |detail: String| InvokeError::Refused { code: "invalid-input".into(), detail };
    match pv {
        PropertyValue::Text(s) => {
            crate::canonical_json::normalize_value(serde_json::Value::String(s)).map_err(|e| bad(e.to_string()))
        }
        PropertyValue::Json(t) => {
            let v: serde_json::Value = crate::strict_json::from_slice(t.as_bytes())
                .map_err(|e| bad(format!("property value is not valid JSON: {e}")))?;
            crate::canonical_json::normalize_value(v).map_err(|e| bad(e.to_string()))
        }
    }
}

/// #863: PostgreSQL cannot store U+0000, so the verb tier refuses it in a path, a property name or a
/// value before anything is buffered; a property name may not be serde_json's reserved raw-value member
/// name either (a value's is refused by `normalize_value`). Never echoes the offending text.
fn refuse_unstorable(
    path: Option<&str>,
    name: &str,
    values: &[&serde_json::Value],
) -> std::result::Result<(), InvocationError> {
    if path.is_some_and(|p| p.contains('\0')) {
        return Err(ie("invalid-input", "an object path contains U+0000, which is not allowed".into()));
    }
    if path.is_some_and(|p| p.len() > MAX_OBJECT_PATH_BYTES) {
        return Err(ie("invalid-input", path_cap_detail()));
    }
    if name.contains('\0') {
        return Err(ie("invalid-input", "a property name contains U+0000, which is not allowed".into()));
    }
    if name == crate::canonical_json::RAW_VALUE_KEY {
        return Err(ie("invalid-input", format!("the property name \"{name}\" is reserved")));
    }
    if values.iter().any(|v| crate::canonical_json::contains_nul(v)) {
        return Err(ie("invalid-input", "a value contains U+0000, which is not allowed".into()));
    }
    Ok(())
}

/// A pre-instantiated verb component, ready to instantiate into a fresh store.
type VerbPre = Arc<PluginObjectComposeEventLlmHttpHandlerPre<HostState>>;

/// The cache key a deploy is charged to: its deployer, or the host when none is named.
fn deployer_key(deployed_by: Option<&str>) -> pre_cache::Key {
    match deployed_by {
        None => pre_cache::Key::Host,
        Some("anonymous") => pre_cache::Key::Anonymous,
        Some(s) => pre_cache::Key::Principal(s.to_string()),
    }
}

/// The cache key of a request's principal (ADR-0168 D4): one principal is one key everywhere.
pub(crate) fn load_key_of(p: &Principal) -> pre_cache::Key {
    match p.subject.as_deref() {
        None | Some("anonymous") => pre_cache::Key::Anonymous,
        Some(s) => pre_cache::Key::Principal(s.to_string()),
    }
}

/// The compile scheduler's FIFO a reload by `p` queues in (ADR-0168 D6).
pub(crate) fn ring_key_of(p: &Principal) -> String {
    pre_cache::ring_key(&load_key_of(p))
}

thread_local! {
    /// Whose account a load on this thread is charged to; none outside a request, a hook or a firing.
    static LOAD_KEY: std::cell::RefCell<Option<pre_cache::Key>> = const { std::cell::RefCell::new(None) };
}

/// Names the key for loads on this thread until dropped. The outermost scope wins, so a verb's
/// composed callees and the hooks its writes fire (which run under their registrants) are all
/// charged to the request's own principal, never to a registrant the writer could pick.
pub(crate) struct LoadKeyScope(bool);

impl LoadKeyScope {
    pub(crate) fn enter(key: pre_cache::Key) -> Self {
        LOAD_KEY.with(|k| {
            let mut k = k.borrow_mut();
            let fresh = k.is_none();
            if fresh {
                *k = Some(key);
            }
            Self(fresh)
        })
    }
}

impl Drop for LoadKeyScope {
    fn drop(&mut self) {
        if self.0 {
            LOAD_KEY.with(|k| *k.borrow_mut() = None);
        }
    }
}

pub(crate) fn scoped_load_key() -> Option<pre_cache::Key> {
    LOAD_KEY.with(|k| k.borrow().clone())
}

fn current_load_key() -> pre_cache::Key {
    scoped_load_key().unwrap_or(pre_cache::Key::Host)
}

/// Which kind of load a miss is (ADR-0168 D6).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Miss {
    First,
    Reload,
}

/// Counts one served load: a first use, or a reload that was opened from the disk cache or compiled.
/// An in-process first-use compile has no priority class to count.
fn note_load<V>(cache: &mut pre_cache::PreCache<V>, miss: Miss, compiled: bool, in_process: bool) {
    cache.count(|c| match (miss, compiled) {
        (Miss::First, compiled) => {
            c.first_loads += 1;
            if compiled && !in_process {
                c.priority_compiles += 1;
            }
        }
        (Miss::Reload, true) => c.reload_compiles += 1,
        (Miss::Reload, false) => c.reload_opens += 1,
    });
}

/// A registered source-language runtime (ADR-0024): the shared interpreter
/// component that backs every verb authored in some source media type. Built
/// once at bootstrap; every script verb reuses its compiled artifact.
#[derive(Clone)]
struct ScriptRuntime {
    /// Content hash of the runner component (each script verb's executable hash).
    sha256: String,
    /// The runner's import ids (its capability manifest), shared by every verb
    /// it backs.
    imports: Vec<String>,
}

/// What a worker sends the parent for a component: its sha and this engine's fingerprint (ADR-0180). The closure
/// adds the time left ([`lazy_time_left_ms`]), so it must run on the invoking thread.
pub(crate) type ArtifactAsk = dyn Fn(&str, &restact_cwasm::Fingerprint) -> Result<crate::frames::DecodedAnswer, crate::frames::FrameError>
    + Send
    + Sync;

/// The parent's artifact channel, the key its entries are opened under and this engine's print.
struct ArtifactChannel {
    boot_key: restact_cwasm::CacheKey,
    fp: restact_cwasm::Fingerprint,
    ask: Arc<ArtifactAsk>,
}

/// Shared execution context: the engine, the linker (built once), the cache of
/// per-component `InstancePre`s (keyed by content hash), and the registry. Cheap
/// to clone (all fields are `Arc`/`Copy`); threaded into every `HostState` so
/// composed sub-invocations reuse the same cache.
#[derive(Clone)]
pub(crate) struct ExecCtx {
    engine: Engine,
    /// The guest-driven allocation caps and the table-element cap (restact#1235), fixed at construction.
    wasi_limits: crate::wasi_limits::WasiLimits,
    /// The operator's per-verb memory ceiling at construction: a verb stored under a higher one is held to it.
    max_verb_memory: usize,
    /// The most functions an uploaded component may define in total, checked before it is compiled.
    max_component_functions: usize,
    /// Whether `compile_code` compiles here or in a compile child (ADR-0164).
    compile_mode: crate::compile_child::CompileMode,
    /// ADR-0119: the host-owned verified compile cache; `None` compiles every component.
    compile_cache: Option<Arc<crate::compile_cache::CompileCache>>,
    /// The deploy scheduler (ADR-0164 D4); `None` leaves a deploy's compile to the closure that prepares it.
    compile_sched: Option<Arc<crate::compile_cache::sched::Scheduler>>,
    /// Bytes the host refused to compile, answered again without a child.
    compile_negative: Arc<Mutex<crate::compile_cache::sched::NegativeCache>>,
    /// The charge ceiling every compile and cache open is held to (ADR-0168).
    census: component_charge::CensusPolicy,
    /// Stored components refused at first use, answered again without a child (ADR-0164 D4).
    lazy_negative: Arc<Mutex<crate::compile_cache::sched::LazyNegativeCache>>,
    /// First-use compiles in flight, by sha, so concurrent callers share one compile.
    lazy_flights: Arc<crate::compile_cache::lazy::Flights>,
    /// An isolation worker's way to get a component: ask the parent and open the answer under the per-boot key
    /// (ADR-0180). It holds no cache key, reads no blob and compiles nothing.
    artifact: Option<Arc<ArtifactChannel>>,
    /// An isolation worker: every component load goes through `artifact`, and without one it answers `internal`
    /// rather than compile in this process (ADR-0180 D5).
    artifact_only: bool,
    /// Boot's compiles may use the child's compile threads; a request's never do.
    compile_parallel: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    seams: Arc<crate::compile_cache::TestSeams>,
    /// ADR-0071 A4: the page-token AEAD key, loaded by the caller (the server creates it at
    /// boot, a worker loads it); the constructor does no key I/O.
    page_token_key: Arc<PageTokenKey>,
    /// ADR-0173 D4: the pairwise key and the disclosure settings, handed in like the page-token key.
    identity: Arc<crate::identity::IdentityConfig>,
    linker: Arc<Linker<HostState>>,
    /// How far the engine's epoch lags behind the time, for the deadline of a call that starts now.
    epoch: Arc<lifecycle::EpochClock>,
    /// What each account's live frames hold of the engine's instance pool.
    pool_shares: Arc<pool_share::PoolShares>,
    /// The loaded-component cache (ADR-0168): byte-bounded, fair-share evicting; runner shas are pinned.
    pre_cache: Arc<Mutex<pre_cache::PreCache<PluginObjectComposeEventLlmHttpHandlerPre<HostState>>>>,
    /// Component content hash -> the import that does not link, for a stored verb the host can no
    /// longer link. Consulted before `pre_cache` so a repeat call neither loads nor links again;
    /// its insertion is also the once-per-hash guard for the operator log line. Keyed by the
    /// stored hashes, so it never outgrows the deployed set.
    unlinkable: Arc<Mutex<HashMap<String, String>>>,
    /// Routes whose boot-time line was already written, so a reload does not repeat it.
    unlinkable_logged: Arc<Mutex<HashSet<(String, String)>>>,
    /// In a worker: every `(route pattern, component hash, import)` its own link step refused
    /// during the request, reported to the parent on the wire.
    unlinkable_reports: Arc<Mutex<Vec<(String, String, String)>>>,
    /// Import ids of each registered script runner, by content hash (restact#381). Like
    /// a pinned `pre_cache` entry it survives `reset`, so a reset re-registers a runner it already compiled
    /// without a second load. Written only by `register_script_runtime` (boot), so it is
    /// bounded by the number of distinct runner builds registered over the process lifetime,
    /// never by uploads.
    runner_imports: Arc<Mutex<HashMap<String, Vec<String>>>>,
    registry: Arc<Registry>,
    /// The durable store — reached on the hot path for per-object attribute state.
    store: Arc<dyn VerbStore>,
    /// Coordinates per-storage-key write critical sections so concurrent writers
    /// (e.g. a shared counter) serialize their load→run→persist cycle (no lost
    /// updates). Default `InProcessCoordinator` is today's per-process lock map;
    /// the PostgreSQL backend (ADR-0050) makes it span nodes. Injected so the
    /// engine is backend-agnostic.
    coordinator: Arc<dyn Coordinator>,
    tick_ms: u64,
    /// The operator's compile-only validation window (`RESTACT_SOURCE_VALIDATE_WALL_MS`,
    /// restact#491, ADR-0123). Set once at boot via `set_source_validate_wall_ms`.
    validate_wall_ms: u64,
    /// Registered source-language runtimes (ADR-0024): media type → the shared
    /// interpreter component. Populated at bootstrap and rebuilt from the store
    /// on restart; consulted by `deploy_source`.
    script_runners: Arc<Mutex<HashMap<String, ScriptRuntime>>>,
    /// Source media types whose runtime the operator withdrew at boot (a runner pin the
    /// file did not match). A reload of a stored verb must not re-register one.
    withdrawn_runtimes: Arc<Mutex<HashSet<String>>>,
    /// In-memory cache of source blobs (content-addressed, immutable) so a hot
    /// source-language verb doesn't re-read the store every invoke (perf-F1).
    /// Bounded; keyed by `source_sha256`.
    source_cache: Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>,
    /// An isolation worker's per-invocation verdicts on the code it runs (restactd#1816): its restore skips the
    /// code reads, so each distinct blob is read once here, on first use. `None` in every other role.
    code_checks: Option<Arc<Mutex<lifecycle::BlobMemo>>>,
    /// Per-tenant quota ledger. Shared here (not just on `WasmtimeExecutor`) so
    /// server-initiated invocations (lifecycle hooks, ADR-0039) can charge their
    /// registrant's tenant from the engine, where only `&ExecCtx` is in hand.
    quotas: Arc<Quotas>,
    /// ADR-0100 D6: the guest-log limiter (process ceiling + per-tenant token
    /// bucket + the per-(tenant, route) drop marker) behind `HostState::log`.
    /// Shared here for the same reason `quotas` is — a server-initiated tree
    /// (`fire_hook`) needs it from the engine too.
    guest_log_limiter: Arc<crate::guest_log::GuestLogLimiter>,
    /// The in-memory event bus (ADR-0039): the `event.publish` capability and the
    /// host's lifecycle auto-publish both feed it; the SSE endpoint tails it.
    event_bus: Arc<crate::events::EventBus>,
    /// Lifecycle-hook firing kill-switch (ADR-0035/0039). When false
    /// (`RESTACT_LIFECYCLE_HOOKS=off`), the host never fires `on<Event>` hook verbs
    /// — closing the denial-of-wallet / amplification surface. Default on.
    hooks_enabled: bool,
    /// False in an isolation parent: a deploy keeps nothing loaded, so the parent's cache holds only what a write's hook loads.
    warm_on_deploy: bool,
    /// `RESTACT_DELEGATION` (ADR-0109 D12): false when this node runs with
    /// delegation switched off. The D6 b/c stamp checks treat every grant as not
    /// live then, even one another node created after boot. Read from the env
    /// like `hooks_enabled`, so a `RESTACT_ISOLATION=process` worker (which
    /// inherits it and never revokes) agrees with its parent.
    delegation_enabled: bool,
    /// The feature tokens the server advertises, set by the host once it is built (and again after
    /// a reset). A verb that requires a token outside it is refused `501` before it runs, on every
    /// path that invokes a deployed verb. Unset counts as advertising nothing, so it fails closed.
    advertised: Arc<Mutex<Option<Arc<std::collections::BTreeSet<String>>>>>,
    /// Event auto-publish kill-switch (ADR-0039). When false
    /// (`RESTACT_DISABLE_EVENTS=1`), the host does not auto-publish lifecycle events
    /// to the bus (the SSE route + discovery token are withheld in parallel). The
    /// gated guest `event.publish` capability is unaffected. Default on.
    events_enabled: bool,
    /// What governs publishing where the governing `$policy` has no `publish` list (ADR-0223 D5).
    publish_default: std::sync::Arc<crate::policy::PublishList>,
    /// `RESTACT_CONSISTENCY=atomic-invocation` (ADR-0013/ADR-0046): when true, a
    /// verb invocation's ENTIRE write set — bound instance + bound shared + every
    /// foreign `set-at` target (buffered instead of committing mid-invocation) —
    /// commits together at frame success under all touched per-key locks, and any
    /// commit-time refusal discards the whole set. False (the default) keeps the
    /// `conditional` level's per-key last-writer-wins paths byte-identical.
    atomic_invocation: bool,
    /// `RESTACT_POLICY_INHERITANCE=1` (ADR-0062): when true, an object that lacks
    /// its OWN `$policy` resolves its effective object policy from the nearest
    /// marked (`inherit:true`) ancestor `$policy`, and a first write under such a
    /// governing anchor is admission-gated. When false (the default) the resolver
    /// never walks ancestors — every gate reads the object's own `$policy` or the
    /// global default exactly as before, so behavior AND discovery are
    /// byte-identical. Read once here (like `atomic_invocation`); the same env
    /// reaches the isolation worker at spawn, so both backends resolve identically.
    policy_inheritance: bool,
    /// `RESTACT_GOVERNED_CREATION=1` (ADR-0085): when true, `check_creation_gate`'s
    /// ungoverned branch (no marked anchor covers the path) additionally requires
    /// the creating write itself to establish an explicit `$policy` — a create
    /// that does neither is refused (`403`) rather than admitted by today's
    /// unconditional first-writer-owns. Requires `policy_inheritance` (checked at
    /// boot, `serve()`); false (the default) keeps `check_creation_gate`'s
    /// ungoverned branch byte-identical to before this ADR. Read once here (like
    /// `policy_inheritance`); the same env reaches the isolation worker at spawn.
    governed_creation: bool,
    /// `RESTACT_CREATION_ALLOW` (ADR-0085 D8): who may create where no anchor governs; `None` is no limit. An
    /// isolation worker reads the same variable.
    creation_allow: Option<Vec<crate::policy::Subject>>,
    /// `RESTACT_TRUSTED_AUTHORS` (ADR-0227): whose verbs may run with another caller's authority; `None` is no limit.
    /// An isolation worker reads the same variable.
    trusted_authors: Option<crate::policy::TrustedAuthors>,
    /// The ancestor-creation guard (restact#292): computed once by the server from
    /// the authentication and binding settings and handed to every isolation worker
    /// explicitly (`RESTACT_ANCESTRY_GUARD`), never re-derived, because a worker has neither
    /// the signing secret nor the resolved binding mode. `Off` by default.
    ancestry_guard: crate::ancestry_guard::AncestryGuard,
    /// The resolved object-binding mode a verb's delete reads (ADR-0030, ADR-0199 D6): under a coupled mode it refuses
    /// to remove an object a stored verb is bound to. Handed to every isolation worker as resolved, never re-derived
    /// from authentication. `Strict` until set, so an unset executor can only refuse more.
    object_binding: crate::policy::ObjectBinding,
    /// This host provides `object.delete`/`object.delete-at` (feature `object-delete`). The upload gate reads it, so a
    /// host that lacks the feature refuses a component importing them.
    object_delete_supported: bool,
    /// The embedder's frozen site checks (ADR-0221); `None` when none are registered.
    site_checks: Option<Arc<crate::site_checks::registry::SiteRegistry>>,
    /// The per-owner deployed-verb cap (`RESTACT_QUOTA_VERBS`); `None` is no cap. Enforced on the
    /// HTTP management plane only, in the parent process.
    verb_cap: Option<u64>,
    /// The server's own secrets backend (ADR-0087). Only the server's executor has it, set by `serve()` once the
    /// backend is verified; a worker's never does.
    secrets_backend: Option<Arc<dyn crate::secrets::SecretsBackend>>,
    /// The embedder's own secret lookup, in place of `secrets_backend`. Set as that is: only on the server's
    /// executor, never on a worker's.
    secret_lookup: Option<Arc<dyn crate::secret_lookup::SecretLookup>>,
    /// The declared connector prefix (ADR-0094), or `None` on a host without mediated egress, where both its rules are
    /// inert. A verb's write under it is refused at the call and at the commit (`connector_write_check`). A direct
    /// write that creates an object there must be born governed: judged inside the object write lock, after the
    /// write-authorization gate, so an unauthorized writer never learns whether the object existed. An isolation
    /// worker gets it from its parent with the request (`worker_hand_over`).
    egress_connector_prefix: Option<String>,
    /// ADR-0095: the boot-verified mediated-egress config, so
    /// `host::llm::complete` (reached from `llm::Host::complete`, a wasm host
    /// binding) can send THROUGH the same `egress::send` machinery
    /// `RouteContext::mediated_call` uses — one execution path, never a second
    /// HTTP stack. `Some` ONLY on the executor that serves the HTTP data plane
    /// (the PARENT — mirrors `secrets_backend` immediately above verbatim: a
    /// worker's own `ExecCtx` leaves this `None`, which is moot anyway since
    /// D7 refuses `llm.complete` under a worker before this field is ever
    /// read). Wired in by `WasmtimeExecutor::set_egress_config` AFTER
    /// construction, once `serve()` has boot-verified it — the executor
    /// already exists by then.
    egress: Option<Arc<crate::egress::EgressConfig>>,
}

impl ExecCtx {
    /// The first of `required` the server does not advertise, as the refusal's fixed sentence.
    fn unadvertised_required(&self, required: &[String]) -> Option<String> {
        let adv = self.advertised.lock_safe().clone();
        let missing = required.iter().find(|t| !adv.as_ref().is_some_and(|a| a.contains(t.as_str())))?;
        Some(format!("this server does not advertise the feature '{missing}' that this verb requires"))
    }

    /// Get-or-create the lock guarding a storage key. Delegates to the injected
    /// `Coordinator` (ADR-0050) — `InProcessCoordinator` by default, so this stays
    /// the same per-process lock map every call site has always seen.
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.coordinator.lock_for(key)
    }

    // ---- ADR-0095: narrow accessors for `host::llm::complete` ----
    // -------------------------------------------------------------------
    // `llm::Host::complete` (below, in this same file) runs INSIDE a wasm
    // invocation — it holds an `ExecCtx`, never an `AppState` (that type lives
    // one layer up, in `app_state.rs`, and would be circular to reference from
    // here). Rather than plumb a second `AppState`-shaped parameter through
    // the whole execution core, `host::llm::complete` reaches the SAME
    // substrate `RouteContext::mediated_call`'s `AppState.exec`/
    // `AppState.secrets_*` fields ultimately delegate to, directly, through
    // these thin accessors — mirroring the `object_get`/`object_own_policy_raw`
    // delegation pattern already established by `WasmtimeExecutor` (data.rs).

    /// The pairwise key and disclosure settings (ADR-0173 D4).
    pub(crate) fn identity(&self) -> &crate::identity::IdentityConfig {
        &self.identity
    }

    /// ADR-0094 D1 rule 1: the object's OWN stored `$policy` string, or `None`. `Err` is a store
    /// fault, never "no policy".
    /// Mirrors [`crate::wasm_exec::WasmtimeExecutor::object_own_policy_raw`]
    /// exactly (that method now delegates here) — the same single
    /// implementation `egress::connector_policy`'s caller already fetches this
    /// way for the untyped connector path.
    pub(crate) fn object_own_policy_raw(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
        Ok(attrs.str_of("$policy").map(String::from))
    }

    /// The object's owner (`$owner`), or `None` if unset / the object has no
    /// data; [`crate::store::UNMATCHABLE_OWNER`] when it is stored as a non-string
    /// (ADR-0136 D6, matches no caller). Mirrors [`crate::wasm_exec::WasmtimeExecutor::object_owner`]
    /// exactly (that method now delegates here) — added for ADR-0095
    /// D6's budget plane (`budget.rs`): [`resolve_budget`]
    /// reads a budget root's own `$owner` for ADR-0095 D2's owner-
    /// equality check, and only ever holds an `ExecCtx` (the same
    /// `host::llm::complete` seam this accessor block exists for).
    ///
    /// [`resolve_budget`]: crate::budget::resolve_budget
    ///
    /// `Err` is a store fault (`Unavailable`, 503), never "absent": a caller that reads the answer
    /// as "the object does not exist" would admit a create over an object it cannot see
    /// (restact#1082).
    pub(crate) fn object_owner(&self, object_path: &str) -> std::result::Result<Option<String>, InvokeError> {
        let attrs = self.store.get_attrs(object_path).map_err(|e| store_fault(object_path, "read", &e))?;
        Ok(data::stored_owner(&attrs))
    }

    /// The per-tenant quota ledger (ADR-0057), shared with
    /// [`crate::app_state::AppState`]'s own `Executor::quota_debit_egress`/
    /// `quota_egress_exceeded` trait methods — this IS the same `Arc<Quotas>`
    /// those delegate to, so `host::llm::complete`'s Tier-0 metering (ADR-0095
    /// D5) lands in the identical ledger a mediated HTTP call's does.
    pub(crate) fn quotas(&self) -> &Arc<crate::quota::Quotas> {
        &self.quotas
    }

    /// The mode a verb's own delete runs in (ADR-0199 D6): see [`data::CascadeMode::for_verb_delete`].
    pub(crate) fn verb_delete_mode(&self) -> CascadeMode {
        CascadeMode::for_verb_delete(self.object_binding)
    }

    /// Where a use of a secret gets its value: the backend `serve()` boot-verified, or the embedder's lookup. A
    /// `RESTACT_ISOLATION=process` worker has neither, which is moot for `llm.complete` since D7 refuses it there
    /// before this is read.
    pub(crate) fn secret_source<'a>(
        &'a self,
        read: &'a crate::secret_lookup::RecordRead<'a>,
    ) -> crate::secret_lookup::SecretSource<'a> {
        crate::secret_lookup::SecretSource::of(self.secret_lookup.as_ref(), self.secrets_backend.as_ref(), read)
    }

    /// The boot-verified mediated-egress config (ADR-0094 D8) — `Some` only
    /// once `serve()` has wired it in (`set_egress_config`); `None`
    /// when the feature does not exist on this host, exactly like
    /// `AppState.egress`.
    pub(crate) fn egress_config(&self) -> Option<&Arc<crate::egress::EgressConfig>> {
        self.egress.as_ref()
    }

    /// Fetch a verb's stored bytes from the content-addressed store by hash, under the ceiling of their kind.
    fn load_blob(&self, sha256: &str, class: crate::store::BlobClass) -> std::result::Result<Vec<u8>, InvokeError> {
        match crate::store::read_blob(&*self.store, sha256, class) {
            Ok(Some(b)) => Ok(b),
            Ok(None) => Err(blob_missing(sha256)),
            Err(e) => Err(blob_unreadable(&e)),
        }
    }

    /// The fault of the code `dv` runs, read on its first use in an isolation worker, whose restore skips the
    /// read (ADR-0016). `None` in any other role, for a native entry and for healthy code.
    fn unchecked_code_fault(&self, route: &str, dv: &DeployedVerb) -> Option<CodeFault> {
        let memo = self.code_checks.as_ref()?;
        if dv.native.is_some() {
            return None;
        }
        let held = memo.lock_safe().cached(&dv.sha256);
        let verdict = held.unwrap_or_else(|| {
            let read = lifecycle::BlobMemo::read(&*self.store, &dv.sha256);
            memo.lock_safe().remember(&dv.sha256, read.clone());
            read
        });
        if matches!(verdict, Ok(Some(true))) || (matches!(verdict, Ok(Some(false))) && dv.source_sha256.is_some()) {
            return None;
        }
        let route_esc = crate::egress::escape_field(route);
        let (fault, warning) = match verdict {
            Ok(Some(_)) => (CodeFault::Missing, format!("blob {} is not a component for '{route_esc}'", dv.sha256)),
            Ok(None) => (CodeFault::Missing, format!("blob {} missing for '{route_esc}'", dv.sha256)),
            Err(e) => (e.code_fault(), format!("blob read failed for '{route_esc}': {e}")),
        };
        if self.registry.warn_first(format!("{route}|{}", dv.sha256)) {
            tracing::warn!(target: crate::telemetry::facade::TARGET_GUEST_WASM, "warning: {warning}");
        }
        Some(fault)
    }

    /// Fetch a source blob by hash through a bounded in-memory cache (perf-F1).
    /// Source is content-addressed and immutable, so the hash is the cache key and
    /// entries never need invalidation. Bounded so many distinct verbs can't grow
    /// it without limit (a miss past the cap just re-reads the store).
    fn source_bytes(&self, sha256: &str) -> std::result::Result<Arc<Vec<u8>>, InvokeError> {
        if let Some(b) = self.source_cache.lock_safe().get(sha256) {
            return Ok(b.clone());
        }
        let bytes = Arc::new(self.load_blob(sha256, crate::store::BlobClass::Source)?);
        let mut cache = self.source_cache.lock_safe();
        if cache.len() < 256 {
            cache.insert(sha256.to_string(), bytes.clone());
        }
        Ok(bytes)
    }

    /// The cached pre-instantiation for a deployed COMPONENT verb. Compiles the
    /// component from its stored bytes on first use (lazy; PERF-C2) and caches
    /// the `InstancePre` by content hash, so identical components share one and
    /// the hot path only instantiates.
    fn verb_pre(&self, route: &str, dv: &DeployedVerb) -> std::result::Result<VerbPre, InvokeError> {
        // Script verbs run on a shared runner that the host registers itself; only a stored
        // component can have gone stale.
        if dv.source_sha256.is_some() {
            return self.pre_for_sha(&dv.sha256);
        }
        let known = self.unlinkable.lock_safe().get(&dv.sha256).cloned();
        if let Some(import) = known {
            self.report_unlinkable(route, &dv.sha256, &import);
            return Err(unlinkable_error(route, &import));
        }
        if let Some(import) = undefined_host_interface(&dv.imports) {
            self.remember_unlinkable(&dv.sha256, route, &import);
            self.report_unlinkable(route, &dv.sha256, &import);
            return Err(unlinkable_error(route, &import));
        }
        self.pre_for_sha_linked(&dv.sha256).map_err(|e| match e {
            PreError::Link(e) => {
                let import = deploy::unlinked_import(&format!("{e:#}"));
                self.remember_unlinkable(&dv.sha256, route, &import);
                self.report_unlinkable(route, &dv.sha256, &import);
                unlinkable_error(route, &import)
            }
            PreError::Other(e) => e,
        })
    }

    /// In a worker, note a link refusal for the wire report (once per route and hash).
    fn report_unlinkable(&self, route: &str, sha: &str, import: &str) {
        if !crate::telemetry::is_worker() {
            return;
        }
        let mut r = self.unlinkable_reports.lock_safe();
        if !r.iter().any(|(p, h, _)| p == route && h == sha) {
            r.push((route.to_string(), sha.to_string(), import.to_string()));
        }
    }

    /// Remember that the component `sha` does not link, and log it the first time only.
    fn remember_unlinkable(&self, sha: &str, route: &str, import: &str) {
        let mut cache = self.unlinkable.lock_safe();
        if cache.insert(sha.to_string(), import.to_string()).is_none() {
            log_unlinkable(route, import);
        }
    }

    /// Boot-time form of [`remember_unlinkable`](Self::remember_unlinkable): every verb whose
    /// stored import names show a removed interface is logged (several verbs can share one
    /// component), and the hash is remembered so a call answers without loading it.
    fn note_unlinkable_at_boot(&self, sha: &str, route: &str, import: &str) {
        if self.unlinkable_logged.lock_safe().insert((route.to_string(), sha.to_string())) {
            log_unlinkable(route, import);
        }
        self.unlinkable.lock_safe().insert(sha.to_string(), import.to_string());
    }

    /// Like [`verb_pre`](Self::verb_pre) but keyed directly on a content hash —
    /// used to run the shared script runtime (which has no `DeployedVerb` of its
    /// own) for compile-only source validation (ADR-0024).
    fn pre_for_sha(&self, sha: &str) -> std::result::Result<VerbPre, InvokeError> {
        self.pre_for_sha_linked(sha).map_err(|e| match e {
            PreError::Link(e) => InvokeError::Trap(e.to_string()),
            PreError::Other(e) => e,
        })
    }

    /// [`pre_for_sha`](Self::pre_for_sha) that tells a link failure apart from a load failure.
    fn pre_for_sha_linked(&self, sha: &str) -> std::result::Result<VerbPre, PreError> {
        if let Some(ch) = &self.artifact {
            return self.pre_for_sha_artifact(ch, sha);
        }
        if self.artifact_only {
            return Err(InvokeError::Internal("this worker has no way to load a component".to_string()).into());
        }
        match self.lazy_compiler() {
            Some(lazy) => self.pre_for_sha_lazy(&lazy, sha),
            None => self.pre_for_sha_in_process(sha),
        }
    }

    /// A first use in a worker that holds no cache key: the parent supplies the entry (ADR-0180 D2). One flight per
    /// sha, as a compile child's first use has.
    fn pre_for_sha_artifact(&self, ch: &ArtifactChannel, sha: &str) -> std::result::Result<VerbPre, PreError> {
        use crate::compile_cache::lazy::{Role, Shared};
        let deadline = lazy_deadline();
        let key = current_load_key();
        loop {
            if let Ok(p) = self.cached_as(sha, &key) {
                self.note_cache_use(sha);
                return Ok(p);
            }
            // No give-up time: the parent holds the slot, and bounds the wait for it.
            match self.lazy_flights.join(sha, deadline, None) {
                Role::TimedOut => return Err(InvokeError::Timeout.into()),
                Role::Busy => return Err(lazy_busy().into()),
                Role::Follower(Some(Shared::Link(m))) => return Err(PreError::Link(anyhow::anyhow!(m))),
                Role::Follower(Some(Shared::Failed(f))) => return Err(lazy_invoke_error(&f).into()),
                Role::Follower(_) => continue,
                Role::Leader(lead) => return self.lead_artifact(ch, lead, sha, &key),
            }
        }
    }

    /// The leader's turn in [`Self::pre_for_sha_artifact`]: everything `lead_lazy` does before the blob read,
    /// then the ask, then the open and the cache insert it shares with every other load.
    fn lead_artifact(
        &self,
        ch: &ArtifactChannel,
        lead: crate::compile_cache::lazy::Lead,
        sha: &str,
        key: &pre_cache::Key,
    ) -> std::result::Result<VerbPre, PreError> {
        use crate::compile_cache::lazy::{class_of, LazyFailure, Shared};
        use crate::frames::DecodedAnswer;
        let miss = match self.cached_as(sha, key) {
            Ok(p) => {
                lead.finish(Some(Shared::Built));
                return Ok(p);
            }
            Err(m) => m,
        };
        let digest = digest_of_hex(sha);
        let charged = digest.map(|d| self.census_tuple(&d));
        if let Some(detail) = charged.and_then(|t| self.compile_negative.lock_safe().get(t, std::time::Instant::now()))
        {
            let f = LazyFailure::charged(detail);
            lead.finish(Shared::of_failure(&f));
            return Err(lazy_invoke_error(&f).into());
        }
        let fail = |lead: crate::compile_cache::lazy::Lead, detail: &str| {
            lead.finish(None);
            Err(PreError::Other(InvokeError::Internal(detail.to_string())))
        };
        let Some(digest) = digest else { return fail(lead, "the stored component's hash is not a digest") };
        let mut ask_phase = crate::phase_timing::worker("artifact_ask");
        let asked = (ch.ask)(sha, &ch.fp);
        if let Ok(crate::frames::DecodedAnswer::Ok { tail, .. }) = &asked {
            ask_phase.note(format_args!("bytes={}", tail.len()));
        }
        drop(ask_phase);
        let answer = match asked {
            Ok(a) => a,
            // The production closure exits the worker on a broken exchange, so only a stand-in ask reaches this arm.
            Err(e) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_WORKER, "worker: the artifact channel failed: {e}");
                return fail(lead, "the component could not be fetched");
            }
        };
        let (fields, tail) = match answer {
            DecodedAnswer::Ok { fields, tail, .. } => (fields, tail),
            DecodedAnswer::Err { .. } => return fail(lead, "the component could not be fetched"),
        };
        match fields.get("outcome").and_then(|o| o.as_str()) {
            Some("entry") => {
                let admit = |c: &[u8], n: usize| self.census.admit(c, n).map(|_| ());
                let open_phase = crate::phase_timing::worker("artifact_open");
                let opened = restact_cwasm::open(&self.engine, &ch.boot_key, &ch.fp, &digest, &tail, admit)
                    .map_err(|e| e.to_string())
                    .and_then(|(c, sealed)| component_charge::Census::decode(&sealed).map(|census| (c, census)));
                drop(open_phase);
                let (component, census) = match opened {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::error!(target: crate::telemetry::facade::TARGET_WORKER, "worker: the parent's component was refused ({e})");
                        return fail(lead, "the component could not be opened");
                    }
                };
                let (built, shared) = self.cache_built(sha, miss, key, &component, &census, true);
                lead.finish(shared);
                built
            }
            Some("failed") => {
                let text = |name: &str| fields.get(name).and_then(|v| v.as_str()).map(str::to_string);
                let charge = fields.get("charge").and_then(|v| v.as_bool()).unwrap_or(false);
                let Some(class) = text("class").as_deref().and_then(class_of) else {
                    return fail(lead, "the component could not be fetched");
                };
                let f = LazyFailure {
                    class,
                    detail: text("detail").unwrap_or_default(),
                    retry_after: fields.get("retry_after").and_then(|v| v.as_u64()).unwrap_or(0),
                    charge,
                };
                if f.charge {
                    if let Some(t) = charged {
                        self.compile_negative.lock_safe().record_with(
                            t,
                            f.class,
                            f.detail.clone(),
                            std::time::Instant::now(),
                        );
                    }
                }
                lead.finish(Shared::of_failure(&f));
                Err(lazy_invoke_error(&f).into())
            }
            Some("missing") => {
                lead.finish(None);
                Err(InvokeError::Trap(format!("blob {sha} missing from store")).into())
            }
            _ => fail(lead, "the component could not be fetched"),
        }
    }

    /// The first-use compile in this process, under the cache lock. Only executors built without a compile
    /// child take it; a worker never reaches it, it gets components from its parent (ADR-0180 D5).
    fn pre_for_sha_in_process(&self, sha: &str) -> std::result::Result<VerbPre, PreError> {
        let key = current_load_key();
        let mut cache = self.pre_cache.lock_safe();
        let miss = match cache.classify(sha, &key) {
            pre_cache::Classified::Hit(p) => {
                drop(cache);
                self.note_cache_use(sha);
                return Ok(p);
            }
            pre_cache::Classified::Revive(ins) => {
                drop(cache);
                self.note_cache_use(sha);
                return Ok(ins.value);
            }
            pre_cache::Classified::Reload => Miss::Reload,
            pre_cache::Classified::FirstUse => Miss::First,
        };
        // A component refused for its charge is remembered, so a repeat call neither reads nor compiles it again.
        let refused = digest_of_hex(sha).map(|d| self.census_tuple(&d));
        if let Some(detail) = refused.and_then(|t| self.compile_negative.lock_safe().get(t, std::time::Instant::now()))
        {
            return Err(InvokeError::Trap(detail).into());
        }
        let bytes = self.load_blob(sha, crate::store::BlobClass::Component)?;
        let (component, census, pending, opened) = match crate::compile_cache::load_component_deferred_under(
            &self.census,
            self.compile_cache.as_deref(),
            &self.engine,
            &bytes,
        ) {
            Ok(loaded) => loaded,
            Err(f) => {
                if f.reason == Some(crate::compile_child::Refusal::Charge) {
                    // Logged here, past the negative-cache check above: once per refused component, not per call.
                    crate::compile_cache::log_charge_refusal("load", self.census.ceiling, || sha.to_string(), &f);
                    if let Some(t) = refused {
                        self.compile_negative.lock_safe().record_with(
                            t,
                            f.class,
                            f.detail.clone(),
                            std::time::Instant::now(),
                        );
                    }
                }
                return Err(InvokeError::Trap(f.detail).into());
            }
        };
        let mut built = self.pre_of(&component);
        let mut released = Vec::new();
        if let Ok(pre) = &mut built {
            let ins = cache.insert(sha, pre.clone(), component_charge::component_charge(&component, &census), &key);
            *pre = ins.value;
            released = ins.released;
            note_load(&mut cache, miss, !opened, true);
        }
        // The entry's write can wait on the bound lock, so it runs after the guard drops: a warm call
        // never queues behind a cold load (ADR-0172 D9). What the cache let go drops after it too.
        drop(cache);
        drop(released);
        if let (Some(pending), Some(disk)) = (pending, self.compile_cache.as_deref()) {
            pending.store(disk);
        }
        built
    }

    /// The negative-cache key of a lazy load of the component `digest` under this ceiling and engine.
    fn census_tuple(&self, digest: &[u8; 32]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"lazy-load");
        h.update(digest);
        h.update(self.census.ceiling.to_le_bytes());
        h.update(restact_cwasm::Fingerprint::of(&self.engine).as_bytes());
        h.finalize().into()
    }

    fn pre_of(&self, component: &Component) -> std::result::Result<VerbPre, PreError> {
        match self.linker.instantiate_pre(component) {
            Ok(ip) => PluginObjectComposeEventLlmHttpHandlerPre::new(ip)
                .map(Arc::new)
                .map_err(|e| PreError::Other(InvokeError::Trap(e.to_string()))),
            Err(e) => Err(PreError::Link(e.into())),
        }
    }

    /// A loaded component for `sha`: a hit, or a value a call still held when the cache let it go (inserted
    /// again under `key`). A miss says whether the sha is a first use or a reload (ADR-0168 D6).
    fn cached_as(&self, sha: &str, key: &pre_cache::Key) -> std::result::Result<VerbPre, Miss> {
        let classified = self.pre_cache.lock_safe().classify(sha, key);
        match classified {
            pre_cache::Classified::Hit(p) => Ok(p),
            pre_cache::Classified::Revive(ins) => Ok(ins.value),
            pre_cache::Classified::Reload => Err(Miss::Reload),
            pre_cache::Classified::FirstUse => Err(Miss::First),
        }
    }

    fn cached(&self, sha: &str) -> Option<VerbPre> {
        self.cached_as(sha, &current_load_key()).ok()
    }

    /// Insert into the cache charged `charge` to `key`; what it lets go drops after the lock. Returns the value to use.
    fn cache_insert(&self, sha: &str, pre: VerbPre, charge: u64, key: &pre_cache::Key) -> VerbPre {
        let ins = self.pre_cache.lock_safe().insert(sha, pre, charge, key);
        drop(ins.released);
        ins.value
    }

    /// Pin `sha` for the script language `lang`: never evicted, charged to no key, and kept by `reset`.
    fn pin_loaded(&self, sha: &str, pre: VerbPre, charge: u64, lang: &str) {
        let released = self.pre_cache.lock_safe().pin(sha, pre, charge, lang);
        drop(released);
    }

    /// `lang` stops holding any pin except `keep`'s; a runner nothing else pins is dropped with a ghost.
    fn unpin_runners(&self, lang: &str, keep: Option<&str>) {
        let released = self.pre_cache.lock_safe().unpin_lang(lang, keep);
        drop(released);
    }

    /// The shas no route references any more leave the cache (a pinned one stays); each leaves a ghost.
    fn drop_unreferenced(&self, shas: Vec<String>) {
        let mut released = Vec::new();
        {
            let mut cache = self.pre_cache.lock_safe();
            for sha in &shas {
                released.extend(cache.drop_sha(sha));
            }
        }
        drop(released);
    }

    /// How a first use compiles in a child; `None` when this executor compiles in process.
    fn lazy_compiler(&self) -> Option<crate::compile_cache::lazy::LazyCompiler> {
        let crate::compile_child::CompileMode::Child(cfg) = &self.compile_mode else { return None };
        Some(crate::compile_cache::lazy::LazyCompiler {
            cfg: cfg.clone(),
            policy: self.census.clone(),
            engine: self.engine.clone(),
            cache: self.compile_cache.clone(),
            sched: self.compile_sched.clone()?,
            negative: crate::compile_cache::lazy::Negative(self.lazy_negative.clone()),
            #[cfg(test)]
            seams: Some(self.seams.clone()),
        })
    }

    /// A first use outside the cache lock, one compile per sha (ADR-0164 D3). A cached sha never waits on another's.
    fn pre_for_sha_lazy(
        &self,
        lazy: &crate::compile_cache::lazy::LazyCompiler,
        sha: &str,
    ) -> std::result::Result<VerbPre, PreError> {
        let deadline = lazy_deadline();
        self.share_lazy(lazy, sha, deadline, lazy.sched.give_up(deadline))
    }

    /// [`Self::pre_for_sha_lazy`] for a caller that already has its deadline and give-up time.
    fn share_lazy(
        &self,
        lazy: &crate::compile_cache::lazy::LazyCompiler,
        sha: &str,
        deadline: Option<std::time::Instant>,
        give_up: std::time::Instant,
    ) -> std::result::Result<VerbPre, PreError> {
        use crate::compile_cache::lazy::{Role, Shared};
        let key = current_load_key();
        loop {
            if let Ok(p) = self.cached_as(sha, &key) {
                self.note_cache_use(sha);
                return Ok(p);
            }
            match self.lazy_flights.join(sha, deadline, Some(give_up)) {
                Role::TimedOut => return Err(InvokeError::Timeout.into()),
                Role::Busy => return Err(lazy_busy().into()),
                Role::Follower(Some(Shared::Link(m))) => return Err(PreError::Link(anyhow::anyhow!(m))),
                Role::Follower(Some(Shared::Failed(f))) => return Err(lazy_invoke_error(&f).into()),
                // Built: the leader cached it, so the next pass hits. Nothing shared: this caller takes the lead.
                Role::Follower(_) => continue,
                Role::Leader(lead) => return self.lead_lazy(lazy, lead, sha, (deadline, give_up), &key),
            }
        }
    }

    fn lead_lazy(
        &self,
        lazy: &crate::compile_cache::lazy::LazyCompiler,
        lead: crate::compile_cache::lazy::Lead,
        sha: &str,
        (deadline, give_up): (Option<std::time::Instant>, std::time::Instant),
        key: &pre_cache::Key,
    ) -> std::result::Result<VerbPre, PreError> {
        use crate::compile_cache::lazy::{Prepared, Shared};
        // A flight that ended between this caller's miss and its election has already cached the sha.
        let miss = match self.cached_as(sha, key) {
            Ok(p) => {
                lead.finish(Some(Shared::Built));
                return Ok(p);
            }
            Err(m) => m,
        };
        // A component refused for its charge answers before the blob is read, like an in-process load's.
        let charged = digest_of_hex(sha).map(|d| self.census_tuple(&d));
        if let Some(detail) = charged.and_then(|t| self.compile_negative.lock_safe().get(t, std::time::Instant::now()))
        {
            let f = crate::compile_cache::lazy::LazyFailure::charged(detail);
            lead.finish(crate::compile_cache::lazy::Shared::of_failure(&f));
            return Err(lazy_invoke_error(&f).into());
        }
        // A remembered refusal answers before the blob is read.
        if let Some(f) = digest_of_hex(sha).and_then(|d| lazy.remembered(&d)) {
            lead.finish(Shared::of_failure(&f));
            return Err(lazy_invoke_error(&f).into());
        }
        if miss == Miss::Reload {
            let Some(digest) = digest_of_hex(sha) else {
                lead.finish(None);
                return Err(blob_missing(sha).into());
            };
            // The open is this flight's; a compile is a ring item shared by the waiters (ADR-0168 D6).
            return match lazy.open_reload(&digest, deadline) {
                Ok(Prepared::Opened((component, census, _, opened, _))) => {
                    let (built, shared) = self.cache_built(sha, miss, key, &component, &census, opened);
                    lead.finish(shared);
                    built
                }
                Ok(Prepared::Compile(probe)) => {
                    lead.finish(None);
                    // `None`: another waiter's run built it, so the cache answers.
                    self.reload_lazy(lazy, sha, probe, deadline, key)
                        .unwrap_or_else(|| self.share_lazy(lazy, sha, deadline, give_up))
                }
                Err(f) => {
                    lead.finish(Shared::of_failure(&f));
                    Err(lazy_invoke_error(&f).into())
                }
            };
        }
        let bytes = match self.load_blob(sha, crate::store::BlobClass::Component) {
            Ok(b) => b,
            Err(e) => {
                lead.finish(None);
                return Err(e.into());
            }
        };
        let reread = || self.load_blob(sha, crate::store::BlobClass::Component);
        let compiled = lazy.compile_first(bytes, deadline, give_up, Some(&lead), reread);
        let (component, census, pending, opened, lease) = match compiled {
            Ok(x) => x,
            Err(crate::compile_cache::lazy::Unbuilt::Gone(e)) => {
                lead.finish(None);
                return Err(e.unwrap_or_else(|| blob_missing(sha)).into());
            }
            Err(crate::compile_cache::lazy::Unbuilt::Failed(f)) => {
                if f.charge {
                    if let Some(t) = charged {
                        self.compile_negative.lock_safe().record_with(
                            t,
                            f.class,
                            f.detail.clone(),
                            std::time::Instant::now(),
                        );
                    }
                }
                lead.finish(Shared::of_failure(&f));
                return Err(lazy_invoke_error(&f).into());
            }
        };
        let (built, shared) = self.cache_built(sha, miss, key, &component, &census, opened);
        // Written after the cache lock is free (ADR-0172 D9) and before the followers are told, so one whose
        // lookup misses (the entry evicted meanwhile) reopens it instead of compiling again.
        if let (Some(pending), Some(disk)) = (pending, self.compile_cache.as_deref()) {
            pending.store(disk);
        }
        // Freed only now: the next caller to take the slot must find the entry on disk.
        drop(lease);
        lead.finish(shared);
        built
    }

    /// Cache a freshly loaded component under `key`; with what a flight or ring item shares of it.
    fn cache_built(
        &self,
        sha: &str,
        miss: Miss,
        key: &pre_cache::Key,
        component: &wasmtime::component::Component,
        census: &component_charge::Census,
        opened: bool,
    ) -> (std::result::Result<VerbPre, PreError>, Option<crate::compile_cache::lazy::Shared>) {
        use crate::compile_cache::lazy::Shared;
        let mut built = self.pre_of(component);
        if let Ok(pre) = &mut built {
            let mut cache = self.pre_cache.lock_safe();
            let ins = cache.insert(sha, pre.clone(), component_charge::component_charge(component, census), key);
            if !ins.hit {
                note_load(&mut cache, miss, !opened, false);
            }
            drop(cache);
            *pre = ins.value;
            drop(ins.released);
        }
        let shared = match &built {
            Ok(_) => Some(Shared::Built),
            Err(PreError::Link(e)) => Some(Shared::Link(format!("{e:#}"))),
            Err(_) => None,
        };
        (built, shared)
    }

    /// A reload that must compile (ADR-0168 D6): a ring turn, shared with every key that waits on the same sha,
    /// charged to the key whose turn ran it. `None`: another waiter's run built it, so the caller looks again.
    fn reload_lazy(
        &self,
        lazy: &crate::compile_cache::lazy::LazyCompiler,
        sha: &str,
        probe: crate::compile_cache::lazy::Probe,
        deadline: Option<std::time::Instant>,
        key: &pre_cache::Key,
    ) -> Option<std::result::Result<VerbPre, PreError>> {
        use crate::compile_cache::lazy::{Reloaded, Shared};
        // `lead_lazy` checked both negative caches under this sha's flight just before.
        let charged = digest_of_hex(sha).map(|d| self.census_tuple(&d));
        let cached = || self.cached_as(sha, key).is_ok();
        let load = || crate::store::read_blob(&*self.store, sha, crate::store::BlobClass::Component);
        let (out, run) = lazy.compile_reload(probe, deadline, &pre_cache::ring_key(key), &cached, &load);
        let end = |shared: Option<Shared>| {
            if let Some(run) = run {
                run.finish(shared);
            }
        };
        match out {
            Reloaded::Shared(Shared::Built) => {
                end(Some(Shared::Built));
                None
            }
            Reloaded::Shared(Shared::Link(m)) => Some(Err(PreError::Link(anyhow::anyhow!(m)))),
            Reloaded::Shared(Shared::Failed(f)) => Some(Err(lazy_invoke_error(&f).into())),
            Reloaded::Shared(Shared::Unread(fault)) => {
                let answer = fault.as_deref().map_or_else(|| blob_missing(sha), blob_unreadable);
                end(Some(Shared::Unread(fault)));
                Some(Err(answer.into()))
            }
            Reloaded::Failed(f) => {
                if f.charge {
                    if let Some(t) = charged {
                        self.compile_negative.lock_safe().record_with(
                            t,
                            f.class,
                            f.detail.clone(),
                            std::time::Instant::now(),
                        );
                    }
                }
                end(Shared::of_failure(&f));
                Some(Err(lazy_invoke_error(&f).into()))
            }
            Reloaded::Built(built) => {
                let (component, census, pending, opened, lease) = *built;
                let (built, shared) = self.cache_built(sha, Miss::Reload, key, &component, &census, opened);
                // Stored before the waiters are told: one whose cache lookup misses (evicted meanwhile) then
                // reopens this entry instead of compiling again.
                if let (Some(pending), Some(disk)) = (pending, self.compile_cache.as_deref()) {
                    pending.store(disk);
                }
                // Freed only now: the next caller to take the slot must find the entry on disk.
                drop(lease);
                end(shared);
                Some(built)
            }
        }
    }

    /// Keep a script runner's disk entry whatever the bound evicts (ADR-0172 D5).
    fn pin_runner(&self, sha: &str) {
        if let Some(disk) = self.compile_cache.as_deref() {
            disk.pin(sha);
        }
    }

    /// A call served from memory is a use of its disk entry; a sha that is not a digest is none.
    fn note_cache_use(&self, sha: &str) {
        let (Some(disk), Some(digest)) = (self.compile_cache.as_deref(), digest_of_hex(sha)) else { return };
        disk.note_use(&digest);
    }

    /// Compile component bytes through the ADR-0119 verified disk cache when one is configured.
    /// The only way a component is compiled (D1).
    fn load_component(
        &self,
        bytes: &[u8],
    ) -> Result<crate::compile_cache::Loaded, crate::compile_child::CompileFailure> {
        crate::compile_cache::load_component_under(
            &self.census,
            &crate::compile_child::CompileMode::InProcess,
            self.compile_cache.as_deref(),
            &self.engine,
            bytes,
        )
    }

    /// The registered runtime for a source media type (ADR-0024), if any.
    fn script_runtime(&self, media_type: &str) -> Option<ScriptRuntime> {
        self.script_runners.lock_safe().get(media_type).cloned()
    }
}

thread_local! {
    /// When the request on this thread ends; a first-use compile stops by it (ADR-0164 D4).
    static REQUEST_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

struct RequestDeadlineScope(Option<std::time::Instant>);

impl Drop for RequestDeadlineScope {
    fn drop(&mut self) {
        REQUEST_DEADLINE.with(|c| c.set(self.0));
    }
}

/// Run `f` with the request's deadline known to any first-use compile it causes.
pub(crate) fn with_request_deadline<R>(deadline: Option<std::time::Instant>, f: impl FnOnce() -> R) -> R {
    let _restore = RequestDeadlineScope(REQUEST_DEADLINE.with(|c| c.replace(deadline)));
    f()
}

/// When the request on this thread ends, if the timeout layer set one.
pub(crate) fn request_deadline() -> Option<std::time::Instant> {
    REQUEST_DEADLINE.with(std::cell::Cell::get)
}

/// The earlier of the request's deadline and the running tree's, if either is known. A composed call's
/// compile ends at the root's; a hook or schedule firing has only its tree's.
fn lazy_deadline() -> Option<std::time::Instant> {
    let request = REQUEST_DEADLINE.with(std::cell::Cell::get);
    let tree = CURRENT_DEADLINE.with(|c| c.borrow().as_ref().and_then(|d| d.work_end()));
    // The process's own deadline also bounds the work, so it is cut as a deadline and not killed with the process; in a worker it bounds the artifact ask.
    let tree = match (tree, WORKER_DEADLINE.get().copied()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    match (request, tree) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The answer for a verb whose stored code is not there.
fn blob_missing(sha256: &str) -> InvokeError {
    InvokeError::Trap(format!("blob {sha256} missing from store"))
}

fn blob_unreadable(e: &std::io::Error) -> InvokeError {
    InvokeError::Trap(format!("blob read failed: {e}"))
}

/// What an isolation worker tells its parent it has left for a component; `u64::MAX` when nothing bounds it.
pub(crate) fn lazy_time_left_ms() -> u64 {
    let left = lazy_deadline().map(|d| d.saturating_duration_since(std::time::Instant::now()));
    left.map_or(u64::MAX, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A sharer whose give-up time passed behind a queued compile.
fn lazy_busy() -> InvokeError {
    lazy_invoke_error(&crate::compile_cache::lazy::LazyFailure::busy())
}

/// What a failed first-use compile answers (ADR-0164 D6).
fn lazy_invoke_error(f: &crate::compile_cache::lazy::LazyFailure) -> InvokeError {
    use crate::compile_child::Class;
    if f.charge {
        return InvokeError::Trap(f.detail.clone());
    }
    match f.class {
        Class::Deadline => InvokeError::Timeout,
        Class::Cpu | Class::Busy | Class::OomKilled => {
            InvokeError::Busy { detail: f.detail.clone(), retry_after_secs: f.retry_after.max(1) }
        }
        _ => InvokeError::Internal(f.detail.clone()),
    }
}

/// A lowercase 64-hex sha as its 32 bytes.
fn digest_of_hex(sha: &str) -> Option<[u8; 32]> {
    let b = sha.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = nib(b[2 * i])? << 4 | nib(b[2 * i + 1])?;
    }
    Some(out)
}

/// Why a component's pre-instantiation could not be built.
enum PreError {
    /// The linker rejected the component; the error names the import.
    Link(anyhow::Error),
    Other(InvokeError),
}
impl From<InvokeError> for PreError {
    fn from(e: InvokeError) -> Self {
        PreError::Other(e)
    }
}

/// The first stored import naming a `rest-act:plugin/` interface the host does not define.
pub(crate) fn undefined_host_interface(imports: &[String]) -> Option<String> {
    imports.iter().find_map(|i| {
        let iface = i.split('@').next().unwrap_or(i);
        let n = iface.strip_prefix("rest-act:plugin/")?;
        (!HOST_INTERFACES.contains(&n)).then(|| i.clone())
    })
}

pub(crate) fn unlinkable_error(route: &str, import: &str) -> InvokeError {
    InvokeError::Refused {
        code: "verb-unlinkable".to_string(),
        detail: format!(
            "the stored verb '{route}' no longer links against this host (import {import}); redeploy it against this host or delete it"
        ),
    }
}

/// The one operator line for an unlinkable verb (stderr through the log layer, never stdout).
fn log_unlinkable(route: &str, import: &str) {
    // A worker is spawned per request; the parent writes the line once for the verb.
    if crate::telemetry::is_worker() {
        return;
    }
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "verb-unlinkable: route={} import={}",
        crate::egress::escape_field(route),
        crate::egress::escape_field(import)
    );
}

/// Composition guard rails.
pub(crate) const MAX_DEPTH: usize = 8;
pub(crate) const MAX_FANOUT: u32 = 16;

/// Cross-firing loop bound for lifecycle hooks (ADR-0039). A hook may trigger
/// further object writes that fire more hooks (`onChange` → write → `onChange` →
/// …); the per-firing composition bounds reset each firing and so do not catch a
/// hook→write→hook chain. This thread-local depth counter does: once
/// `MAX_HOOK_DEPTH` firings are nested on the current (synchronous) request
/// thread, further hooks are not fired (logged, not errored).
const MAX_HOOK_DEPTH: u32 = 4;
thread_local! {
    static HOOK_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Test seam: the current hook nesting depth on this thread.
#[cfg(test)]
pub(crate) fn hook_depth() -> u32 {
    HOOK_DEPTH.with(|d| d.get())
}

/// Note on the request that its root frame answered with a declared property's refusal. Only a root frame holds
/// the request; a hook's root runs on the same one and is not the caller's answer.
fn mark_request_refusal(request: Option<&crate::request::RequestContext>) {
    if HOOK_DEPTH.with(|d| d.get()) == 0 {
        if let Some(r) = request {
            r.mark_property_refusal();
        }
    }
}

/// RAII guard that restores `HOOK_DEPTH` to its saved value on drop (MIN-3). The
/// hook fire bumps the thread-local depth before running the hook tree; if that run
/// PANICS (a Rust unwind, not a wasm trap — which is a `Result`), a manual decrement
/// would be skipped and the depth would leak, permanently elevated on the reused
/// blocking-pool thread until no hook ever fires. The guard's `Drop` runs on the
/// normal path AND during unwind, so the depth is always restored.
struct HookDepthGuard(u32);
impl Drop for HookDepthGuard {
    fn drop(&mut self) {
        HOOK_DEPTH.with(|d| d.set(self.0));
    }
}

/// Fire the lifecycle hook `hook` on the concrete object `object_path` (ADR-0039)
/// if an `on<Event>` verb resolves for it via the standard ancestry walk. A no-op
/// when no such verb is deployed (the common case — including all pre-hook tests
/// and host-initiated seeding) or when hook firing is disabled
/// (`RESTACT_LIFECYCLE_HOOKS=off`).
///
/// Runs under **registrant authority**: the hook executes as its verb's owner
/// (the principal who deployed it), NOT the caller who triggered it, and its cost
/// is charged to the registrant's tenant. This is what makes "your code runs when
/// I touch your object" safe — the triggering caller's authority never leaks in,
/// and the hook acts strictly as its owner (so it may write its own object's data
/// and reads its own identity). The triggering subject is carried in the JSON
/// `payload` for information only, granting no authority.
///
/// Synchronous and fire-and-observe: a hook trap / quota / authorization failure
/// is logged (stderr; worker-stdout is sacred) and swallowed, so it never fails
/// the triggering write — conditional on `RESTACT_LOG`, which can silence these
/// lines via an explicit `error` or `restact.guest=off`: all six hook lines
/// (the reown-paused, delegation-paused, read-gate, depth and quota skips, and the hook-`{e}` line) ride
/// `TARGET_GUEST_WASM`, and `restact.guest.wasm=warn` keeps them.
/// Bounded by [`MAX_HOOK_DEPTH`].
pub(crate) fn fire_hook(
    ctx: &ExecCtx,
    object_path: &str,
    hook: &str,
    payload: serde_json::Value,
    // ADR-0109 D6 a: the delegation actor of the write that fired this hook. The
    // hook still runs under its registrant's authority, never the writer's, but
    // its frame carries the actor (and so do hook-to-write-to-hook chains).
    actor: Option<String>,
    // ADR-0120 D8, ADR-0159 D4: for `onDelete`, the read set captured under the delete lock (the
    // object is gone and its anchors may have changed since); `None` for the others.
    pre_delete_read: Option<&crate::policy::PreDeleteRead>,
) {
    if !ctx.hooks_enabled {
        return;
    }
    // A hook a running write sets off keeps the set that write's tree began with (ADR-0225 D6).
    let refused = crate::refused_subjects::of_tree();
    let _held = crate::refused_subjects::hold(refused.clone());
    // The ONE resolution: every check below and the run itself use this same definition, so a
    // more specific hook deployed meanwhile never runs under this registrant's authority.
    // A non-addressable object path (the data plane cannot write one) resolves to `NotFound`
    // and no hook fires, as `invoke_core` would have refused it anyway.
    let resolved = match resolve_route_def(&ctx.registry, object_path, hook) {
        Ok(x) => x,
        Err(_) => return,
    };
    let dv = resolved.0.clone();
    let def = resolved.1.clone();
    // ADR-0111 D4: a hook paused by an operator reown is not fired, and resolution does not
    // continue past it (that would unmask an ancestor's hook). Checked FIRST and
    // unconditionally (ADR-0111 D8 item 3); the stamp check below follows it.
    if dv.paused {
        let object_path = crate::egress::escape_field(object_path);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "[hook {object_path}:{hook}] not fired: paused by an operator reown; its owner resumes it by redeploying its code"
        );
        return;
    }
    // No hook runs as a refused registrant; the write that would have fired it stands (ADR-0225 D5).
    if refused.contains(&dv.policy.owner) {
        let object_path = crate::egress::escape_field(object_path);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "[hook {object_path}:{hook}] not fired: nothing runs as its registrant now"
        );
        return;
    }
    // ADR-0109 D6 c, stamp-check site 2 of 3: a stamped hook fires only while
    // its grant is live and write (hooks are actions, so a read-only grant
    // pauses them too). The skip is final -- not redelivered -- and logged. A
    // stamped hook that fires carries the STAMP's actor, whoever wrote.
    let mut actor = actor;
    if let Some(stamp) = &dv.elevated {
        if crate::delegation::paused(ctx.delegation_enabled, &*ctx.store, &stamp.grant, true) {
            let object_path = crate::egress::escape_field(object_path);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "[hook {object_path}:{hook}] not fired: its delegation no longer allows it"
            );
            return;
        }
        actor = Some(stamp.actor.clone());
    }
    // ADR-0120 D8 / restact#307: a hook whose REGISTRANT cannot read the object is skipped
    // (not invoked, no ancestry fallthrough, no quota debit, no depth increment). The
    // principal is the registrant's subject-only principal, never the writer or `runs_as`.
    {
        let registrant = registrant_principal(&dv.policy.owner);
        let readable = match pre_delete_read {
            Some(set) => set.admits(&registrant),
            None => ctx.object_directly_readable(object_path, &registrant),
        };
        if !readable {
            let def_route = format!("{def}:{hook}");
            let def_route = crate::egress::escape_field(&def_route);
            let owner = crate::egress::escape_field(&dv.policy.owner);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "[hook {def_route}] not fired: registrant '{owner}' cannot read the object, reason=not-readable"
            );
            return;
        }
    }
    // ADR-0100 D10: `object_path` is the CALLER's
    // written path -- a raw newline/space in it would otherwise start a
    // second, attacker-authored stderr line (or shadow a following field) on
    // every line below. Escaped, SCOPED to each early-return branch (a
    // top-level shadow would also reach `route` below, which the real
    // dispatch needs unescaped) via `escape_field`, preserving each
    // fragment's own literal source text (`object_path`/`owner`) for the
    // structural site pin.
    let depth = HOOK_DEPTH.with(|d| d.get());
    if depth >= MAX_HOOK_DEPTH {
        let object_path = crate::egress::escape_field(object_path);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "[hook {object_path}:{hook}] not fired: max hook depth {MAX_HOOK_DEPTH} reached"
        );
        return;
    }
    // Registrant authority: synthesize the owner's principal (the shared
    // owner-authority rule — see `registrant_principal`).
    let owner = dv.policy.owner.clone();
    let registrant = registrant_principal(&owner);
    // Cost is charged to the registrant; fail-closed if they are over quota.
    if ctx.quotas.hook_refused(&owner) {
        // `owner` is a trusted-identity-header value (ADR-0026 Phase 1): a
        // registrant-chosen label a space in which is already a field
        // boundary to a naive reader (the c7a principal precedent).
        let object_path = crate::egress::escape_field(object_path);
        let owner = crate::egress::escape_field(&owner);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "[hook {object_path}:{hook}] not fired: registrant '{owner}' over quota"
        );
        return;
    }
    #[cfg(test)]
    crate::tests::hook_definition_tests::after_lookup();
    let route = format!("{object_path}:{hook}");
    let input = serde_json::to_vec(&payload).unwrap_or_default();
    // MIN-3: restore the depth on drop (incl. a panic during `run_tree`), so a leaked
    // counter can't permanently disable hooks on a reused blocking-pool thread.
    let _depth_guard = HookDepthGuard(depth);
    HOOK_DEPTH.with(|d| d.set(depth + 1));
    // The write that fired this hook runs inside a guest frame; the hook is its own tree, billed to its
    // registrant, so the frame's own run time leaves it out.
    let (result, consumed) = {
        let _other = OtherTree::enter();
        run_tree(ctx, &route, dv.limits.fuel, input, &registrant, actor, None, resolved, None, false, TreeOrigin::Hook)
    };
    // MOD-C2: charge the hook's compute to the REGISTRANT. In the host process that is a debit
    // on the real ledger; in a process-isolation worker it is recorded and returned in the
    // worker's response, and the parent debits it, so the charge is the same on both backends.
    ctx.quotas.debit_hook(&owner, consumed);
    // ADR-0100 D6: flush any guest-log drops this hook tree accrued (fix
    // round 3, Minor B9: `flush_drops` walks the whole pending map, not a
    // caller-selected tenant, so this call's own attribution comes from
    // whatever tenant `record_drop` keyed the drop under — the registrant,
    // for a hook verb that logs — mirroring the quota debit just above).
    ctx.guest_log_limiter.flush_drops();
    if let Err(e) = result {
        // ADR-0100 D10: `route` (dispatch already
        // happened above, so shadowing it here is safe) carries the same
        // caller-chosen `object_path` -- escaped via `escape_field`, in
        // place, so the log line below keeps its literal source text.
        let route = crate::egress::escape_field(&route);
        // ADR-0100 D10: a
        // guest's own thrown error text can itself carry a raw newline (a
        // multi-line stack trace is the common case, but `throw new
        // Error("x\nfatal: y")` is an ordinary guest choice too) -- escaped
        // to ONE line with the same free-form-trailing-field treatment the
        // `[guest …]` log line's own message already gets (`escape_for_
        // audit`: closes the newline vector, leaves spaces alone since
        // nothing follows this field).
        let e_str = e.log_line();
        // A refusal's text names no principal, so the line names the registrant.
        let registrant_field = if matches!(e, InvokeError::Forbidden(_) | InvokeError::PropertyForbidden(_))
            || matches!(&e, InvokeError::Refused { code, .. } if code == "forbidden")
        {
            format!(" registrant='{}'", crate::egress::escape_field(&owner))
        } else {
            String::new()
        };
        let e = crate::egress::escape_for_audit(&e_str);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "[hook {route}] not fired: {e}{registrant_field}"
        );
    }
}

/// Synthesize the attenuated principal an owner-authority execution runs as —
/// lifecycle hooks (ADR-0039), `runs-as: owner` verbs (ADR-0044), and registered
/// schedules/subscriptions (ADR-0014): the owning SUBJECT with no roles/scopes/
/// groups/claims, a conservative attenuation that satisfies `owner`/`sub:`
/// matchers on the owner's own resources but never role/group-gated authority.
/// An `"anonymous"` owner synthesizes the anonymous principal.
pub(crate) fn registrant_principal(owner: &str) -> Principal {
    if owner == "anonymous" {
        Principal::anonymous()
    } else {
        Principal { subject: Some(owner.to_string()), ..Default::default() }
    }
}

/// The scope a caller's credential carries to let a verb store their subject (ADR-0181).
const SUBJECT_CONSENT_SCOPE: &str = "identity:disclose";

/// The payload a write's lifecycle event and hook share (ADR-0035/0039); `created` selects `onCreate` vs `onChange`.
fn write_event_payload(object_path: &str, created: bool, subject: Option<&str>) -> (&'static str, serde_json::Value) {
    let kind = if created { "onCreate" } else { "onChange" };
    let payload = with_actor(serde_json::json!({ "event": kind, "object": object_path, "subject": subject }));
    (kind, payload)
}

/// Auto-publish a successful write's `onCreate`/`onChange` to the bus (ADR-0035/0039) so SSE subscribers
/// see it even with no guest hook. Called INSIDE the write's critical section, after the store write
/// succeeded: a racing delete's `onDelete` boundary then cannot be recorded ahead of it (ADR-0156, the
/// write-side twin of ADR-0143's delete boundary). Best-effort, and a no-op when events are disabled.
fn publish_write_event(ctx: &ExecCtx, object_path: &str, created: bool, subject: Option<&str>) {
    if !ctx.events_enabled {
        return;
    }
    let (kind, payload) = write_event_payload(object_path, created, subject);
    let stamped = crate::events::with_host_publisher(payload);
    ctx.event_bus.publish(object_path, kind, &stamped.to_string());
}

/// Fire the object's guest `on<Event>` hook for a successful write, after the object lock is released
/// (a hook may write the same object). The bus event was already recorded by [`publish_write_event`].
fn fire_write_hook(ctx: &ExecCtx, object_path: &str, created: bool, writer: &Principal) {
    let (kind, payload) = write_event_payload(object_path, created, writer.subject.as_deref());
    // The hook's loads are the writer's, not the registrant's (ADR-0168 D4).
    let _key = LoadKeyScope::enter(load_key_of(writer));
    // A hook runs under the registrant's authority, not as this request, but its
    // frame carries the writer's actor (D6 a): handed over by value, never read
    // back from the thread by the hook's own writes.
    fire_hook(ctx, object_path, kind, payload, crate::delegation::request_actor(), None);
}

/// The prefix of the refusal [`publish_delete_boundary`] returns; the audit tells an event-log refusal apart by it.
pub(crate) const EVENT_LOG_REFUSAL: &str = "the event log could not record";

/// Record the `onDelete` bus event BEFORE the store delete, inside the delete's critical section
/// (restact#983): the topic then already ends at the deletion boundary when the path becomes free, so a
/// re-creation's SSE replay can never include the earlier owner's history. Fail closed: when the
/// transport (PostgreSQL reports seq 0) or the Fs durable log cannot record it, the delete is refused as a store fault and
/// nothing is deleted. A boundary published for a delete that then fails only hides history from replay,
/// which is the safe direction. With events disabled it records only when history persists (ADR-0156).
///
/// The boundary is published before the delete completes, so a delete that FAILS after it (the store
/// delete, a cascade `delete_deployment`, a secrets purge) still leaves a live `onDelete`: connected
/// subscribers and the subscription-delivery loop receive it, and even on success a subscription can run
/// before the data is gone. Only the refusals decided before it (authority, preconditions) emit nothing.
///
/// `read_set` (ADR-0159) is the read policy the object had at this delete; it rides the event (in memory
/// in process, in the `event_log` column on PostgreSQL) so every delivery gate decides without a store
/// read. A set that would push the event past the per-event data cap is replaced by the empty set, which
/// admits no one: the delete still succeeds and its notifications are withheld.
fn publish_delete_boundary(
    ctx: &ExecCtx,
    object_path: &str,
    subject: Option<&str>,
    read_set: std::sync::Arc<crate::policy::PreDeleteRead>,
) -> std::result::Result<(), InvokeError> {
    // Disabled events still record the boundary when history persists, so a re-creation never replays
    // the earlier owner's events (ADR-0156); an in-memory bus has no history past the process.
    if !ctx.events_enabled && !ctx.event_bus.persists_history() {
        return Ok(());
    }
    let payload = with_actor(serde_json::json!({ "event": "onDelete", "object": object_path, "subject": subject }));
    let stamped = crate::events::with_host_publisher(payload);
    let data = stamped.to_string();
    let size = read_set.encode().len().saturating_add(data.len());
    let read_set = if size > crate::events::max_event_data_bytes() {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "[object {}] onDelete read set is {size} bytes with its event, over the event data cap; the event is withheld from every subscriber",
            crate::egress::escape_field(object_path)
        );
        std::sync::Arc::new(crate::policy::PreDeleteRead::deny_all())
    } else {
        read_set
    };
    ctx.event_bus.publish_delete_checked(object_path, "onDelete", &data, read_set).map(|_| ()).map_err(|()| {
        InvokeError::Unavailable(format!("{EVENT_LOG_REFUSAL} the deletion, so the object was not deleted"))
    })
}

/// React to a successful object DELETE (ADR-0035/0039): fire the object's guest `onDelete` hook under
/// registrant authority (the bus event was already published by [`publish_delete_boundary`], before the
/// store delete). Fired AFTER the data (and, in a coupled mode, the exactly-bound verbs) are removed, so a
/// hook bound to the deleted path was itself cascade-removed and won't fire (unless its removal failed), while an
/// ancestor/`{id}` hook still resolves and runs.
fn on_object_delete(
    ctx: &ExecCtx,
    object_path: &str,
    subject: Option<&str>,
    pre_delete_read: std::sync::Arc<crate::policy::PreDeleteRead>,
) {
    let payload = with_actor(serde_json::json!({ "event": "onDelete", "object": object_path, "subject": subject }));
    fire_hook(ctx, object_path, "onDelete", payload, crate::delegation::request_actor(), Some(&*pre_delete_read));
}

/// ADR-0109 D9: add the optional `actor` member when the write is a delegated
/// request's own. Event names and `subject` are unchanged; an ordinary write has
/// no `actor` member at all.
fn with_actor(mut payload: serde_json::Value) -> serde_json::Value {
    if let (Some(actor), Some(obj)) = (crate::delegation::request_actor(), payload.as_object_mut()) {
        obj.insert("actor".to_string(), serde_json::Value::String(actor));
    }
    payload
}

/// A frame's write that a declared property's `acl` or `final` refused. It ends the frame even when the verb
/// catches it (restactd#2480); a composing parent gets it as an ordinary error.
enum PropertyRefusal {
    Forbidden(String),
    Final(String),
}

impl PropertyRefusal {
    fn of(e: &InvokeError) -> Option<Self> {
        match e {
            InvokeError::PropertyForbidden(m) => Some(Self::Forbidden(m.clone())),
            InvokeError::PropertyFinal(m) => Some(Self::Final(m.clone())),
            _ => None,
        }
    }

    /// The error a call of the refused frame gets.
    fn guest(&self) -> InvocationError {
        match self {
            Self::Forbidden(m) => ie("forbidden", m.clone()),
            Self::Final(m) => ie("property-final", m.clone()),
        }
    }

    /// The error the refused frame answers with.
    fn answer(&self) -> InvokeError {
        match self {
            Self::Forbidden(m) => InvokeError::Forbidden(m.clone()),
            Self::Final(m) => InvokeError::PropertyFinal(m.clone()),
        }
    }
}

/// Per-`Store` host state.
struct HostState {
    /// restact#976: this frame's wall-clock limit, armed by `instantiate_and_call`. A WASI clock
    /// subscription is cut to it so a guest cannot park inside a host call past its limit.
    wall: WallGuard,
    // WASI (capability-denied) + memory limiter bookkeeping.
    wasi: WasiCtx,
    table: ResourceTable,
    max_memory: usize,
    /// Store-wide linear-memory and table totals (the limiter below bounds the SUM, not each one).
    tally: LimitTally,
    oom: bool,
    // Shared execution context (engine, linker, pre-cache, registry).
    ctx: ExecCtx,
    /// Shared fuel pool for the entire call tree. Each frame reserves its slice from
    /// this pool on entry and refunds the unburned remainder on exit; the compose
    /// trampoline lends/reclaims across each boundary, so the tree is bounded to one
    /// budget regardless of burn/compose ordering (C3).
    pool: Arc<AtomicU64>,
    /// D3 (ADR-0095): the shared count of `llm.complete` calls THIS
    /// invocation tree has made so far — cloned at every `HostState`
    /// construction site exactly like `pool` above, so the cap
    /// (`crate::llm::MAX_CALLS_PER_TREE`) is tree-wide, not per-frame. Minted
    /// once per tree, in `run_tree`, at zero. M-6 (fix round 1): `fire_hook`
    /// (below) starts a FRESH tree with a fresh counter, so a verb whose
    /// writes trip N lifecycle hooks can multiply this cap N-fold in one HTTP
    /// request — read D3 literally, a hook IS a new invocation tree, so this
    /// is precedent-matching (the fuel `pool` above has the identical
    /// property), not a defect. What actually closes the CROSS-TREE spend is
    /// the budget plane (shared per connector, across every tree).
    llm_calls: Arc<AtomicU32>,
    /// The wall-clock deadline of the whole composition tree, shared by every frame so a child never
    /// gets a fresh one; it starts when the root frame is armed.
    tree_deadline: Arc<TreeDeadline>,
    /// restact#266: the host's own `delegation-bound` refusal of THIS invocation tree,
    /// if any -- the detail the host wrote when it refused a stamped authority switch
    /// (D6 c) that a guest then saw. Minted once per tree (`run_tree`), cloned into
    /// every frame like `llm_calls`; written only by the host (`invoke_core`), so a guest
    /// can neither set nor forge it. `run_tree` honours a guest-returned
    /// `delegation-bound` only against it.
    delegation_refusal: DelegationRefusal,
    /// Verb ids currently on the call stack (for cycle/depth checks).
    call_stack: Arc<CallStack>,
    /// What THIS verb is permitted to call.
    allowed_calls: HashSet<String>,
    /// The declared edges recorded as action calls; the rest of `allowed_calls` are function calls (ADR-0043).
    action_calls: HashSet<String>,
    /// The owner each exact declared edge reached when this verb was written (ADR-0197).
    call_owners: std::collections::BTreeMap<String, String>,
    /// This verb's own id — the CONCRETE route this frame was invoked on
    /// (e.g. `ws/x:noisy` for a caller-invented `{id}` segment `x`). Used for
    /// cycle detection and error messages; NEVER for the guest-log line or
    /// its drop marker (see `route_pattern` below — ADR-0100 D6 fix round
    /// B1/B2).
    verb: String,
    /// The HOST-MINTED DEPLOYED ROUTE PATTERN this frame resolved against
    /// (e.g. `ws/{id}:noisy`), built from `Registry::resolve_def`'s
    /// definition path plus the verb name. The ONLY route form `host.log`'s
    /// line and its drop marker may ever carry — the concrete `verb` above
    /// is caller-influenced (a crafted object id) and forging it into an
    /// operator-facing line let a caller split it into a fake `access …`
    /// record (ADR-0100 D6 fix round, review B1) or buy an unmetered marker
    /// per invented id (B2).
    route_pattern: String,
    /// This frame's verb kind (function/action). A `function` frame may not
    /// mutate observable state — no `object.set`/`set-at`, no `event.publish`, and
    /// no invoking an `action` through composition — so a `GET` root (always a
    /// function) yields a side-effect-free, cacheable tree (C2, draft §HTTP Method
    /// Semantics).
    kind: VerbKind,
    /// The request's caller principal (runs-as-caller; threaded down the tree).
    /// Reassigned to the owner's synthesized principal on a `runs_as_owner`
    /// frame (ADR-0044) — unlike `invoker` below, which is NEVER reassigned.
    principal: Principal,
    /// The frame originator (ADR-0084): the tree's ROOT principal — the real
    /// caller, or the synthesized registrant for a server-initiated tree — set
    /// once in `run_tree` and threaded UNCHANGED through every descendant frame,
    /// including through a nested `runs_as_owner` switch. In a tree with no
    /// authority switch this is always identical to `principal`. Read through
    /// `identity.invoker()`, gated by `invoker_granted` and `invoker_known` below.
    invoker: Principal,
    /// The owner of the verb that runs in this frame: the other half of what a verb's pairwise
    /// identity is computed over (ADR-0173 D4).
    owner: String,
    /// Whether this frame sits on an owner-rooted chain: its verb's owner started the work, or a
    /// `runs_as=owner` verb switched to them, with every frame since owned by the same principal.
    /// Computed by the host per frame from its parent's bit (ADR-0181), never from anything a verb controls.
    owner_chain: bool,
    /// This frame runs with lent authority: a `runs_as=owner` switch or a hook root above it lent it a principal the
    /// request did not bring, or it belongs to a registration firing. Its composed children are checked against it
    /// (ADR-0196 D1), so it is computed by the host per frame, never from anything a verb controls.
    lent: bool,
    /// The delegation record on this frame (ADR-0109 D6 a): the actor whose grant
    /// bounds the work, or `None`. Beside `invoker`; see `invoke_core`.
    actor: Option<String>,
    /// The write scope of the request this tree serves (ADR-0187), or `None`. One value per tree, set once by
    /// `run_tree` and passed down unchanged, so a composed or `runs_as=owner` frame cannot drop or widen it.
    write_scope: Option<Arc<crate::write_scope::TreeWriteScope>>,
    /// Whether THIS frame's verb was deployed with the invoker grant
    /// (`?invoker=1`, ADR-0084) — evaluated per-frame from the resolved verb's
    /// own `invoker_grant`, not inherited down the tree. Deny-by-default:
    /// `identity.invoker()` is refused unless this is true.
    invoker_granted: bool,
    /// Whether every call from the root down to this frame passes the originator on (ADR-0084 rule 6); the host
    /// computes it per frame, never from anything a verb controls.
    invoker_known: bool,
    /// This invocation's effective (attenuated) capability set (E-3).
    effective: CapSet,
    /// The verb's own granted set, before the caller's narrows it: a refusal says which deployment withheld.
    own: CapSet,
    /// Sub-invocations this instance has started.
    fan_out: u32,
    /// The failures of this frame's direct children, for a verb that passes one on unchanged.
    failed_children: crate::failure::ChildFailures,
    /// Object-data working state (ADR-0023), present only when this verb is
    /// granted the `object` capability. The snapshot is loaded once before the
    /// guest runs; writes are buffered and merged back on success — no store
    /// lock is held across `call_invoke` or a nested compose, so a
    /// composition-capable data verb cannot deadlock against its own tree.
    data: Option<ObjData>,
    /// Representation-negotiation context (ADR-0053): the request's `Accept` +
    /// method, plus a channel to set the response `Content-Type`. Present only on the
    /// ROOT frame (a composed sub-verb does not negotiate); `None` otherwise.
    request: Option<Arc<crate::request::RequestContext>>,
    /// ADR-0126 D2: the script heap of this frame's verb when it is a source-language verb,
    /// else `None`. A script frame's `get-bytes` is capped at a quarter of it.
    script_heap: Option<usize>,
    /// [`frame::page_divisor`] of this frame's verb.
    page_divisor: usize,
    /// This frame's HTTP request, stored response and sticky first refusal (ADR-0161 D8, D9). The
    /// root frame carries the `invoke_http` entry, every other frame the synthetic request of its
    /// kind; `None` wherever no request-serving guest runs: a native verb's frame and the
    /// deploy-time validation frame.
    http: Option<crate::http_verb::frame::HttpFrame>,
    /// The first such refusal; every later write, compose and publish of the frame answers with it.
    property_refusal: Option<PropertyRefusal>,
    /// What a publish list judges of the running definition.
    publisher: PublisherFacts,
    /// The events of a frame that commits its write set together, until that commit.
    held: frame::HeldEvents,
}

/// The publisher a frame presents to a publish list (ADR-0223 D3), built at its first publish.
#[derive(Default)]
struct PublisherFacts {
    /// The definition's owner wrote its current code. False for a native verb.
    owner_written: bool,
    built: Option<Arc<crate::policy::Publishing>>,
}

/// Whether a frame commits its whole write set together (ADR-0046) rather than per key: the
/// executor's consistency level asks for it, or the frame is an HTTP frame, which is always atomic
/// so a status of 400 or more can discard its writes (ADR-0161 D9).
fn frame_atomic(ctx: &ExecCtx, http: Option<&crate::http_verb::frame::HttpFrame>) -> bool {
    ctx.atomic_invocation || http.is_some_and(crate::http_verb::frame::HttpFrame::is_http)
}

impl HostState {
    fn atomic(&self) -> bool {
        frame_atomic(&self.ctx, self.http.as_ref())
    }

    /// This frame as a publish list sees it.
    fn publishing(&mut self) -> Arc<crate::policy::Publishing> {
        let built = self.publisher.built.get_or_insert_with(|| {
            Arc::new(crate::policy::Publishing {
                principal: self.principal.clone(),
                verb_owner: self.owner.clone(),
                owner_written: self.publisher.owner_written,
                route: crate::registry::canonical_route(&self.route_pattern),
            })
        });
        Arc::clone(built)
    }

    /// Refuse a call that would have an effect once a declared property has refused one.
    fn open_after_refusal(&self) -> std::result::Result<(), InvocationError> {
        match &self.property_refusal {
            Some(refusal) => Err(refusal.guest()),
            None => Ok(()),
        }
    }

    /// The guest form of a refused write; the frame's first refusal by a declared property is remembered.
    fn write_error(&mut self, e: InvokeError) -> InvocationError {
        if let Some(refusal) = PropertyRefusal::of(&e) {
            self.property_refusal.get_or_insert(refusal);
        }
        object_write_error_to_ie(e)
    }
}

/// Loaded object-data state for one component invocation (ADR-0023).
struct ObjData {
    /// The concrete bound object (`this`) — the instance-attr storage key.
    object_path: String,
    /// The resolution-definition object — the `@shared/<def>` storage key, and the
    /// def-path the buffered enforcement core compares against to tell THIS verb's
    /// own `shared` state apart from another verb's (C1).
    def_path: String,
    /// `instance`-scoped snapshot, overlaid with this invocation's writes (what
    /// `get` reads, and what `final` is checked against). Carries the object's
    /// reserved `$owner`/`$policy` keys too, so the buffered read decision applies
    /// the SAME whole-object `$policy` gate as the data plane.
    instance_attrs: crate::store::Attrs,
    /// The instance attrs as stored: the snapshot plus this frame's own swaps (after one
    /// that created the object, the row it committed), never a buffered write. The
    /// call-time write decision (`prop:` matchers, `$policy`, the birth rule) is made
    /// against this, as the commit and the data plane decide against stored state.
    stored_instance: crate::store::Attrs,
    /// `shared`-scoped snapshot, overlaid with this invocation's writes. Empty until `shared_loaded`.
    shared_attrs: crate::store::Attrs,
    /// Whether `shared_attrs` was read: at the start if a rule kept a value there, else when one first does
    /// (`load_shared_late`).
    shared_loaded: bool,
    /// The `@shared/<def>` values this frame read (`None`: absent). A commit that writes the record is refused
    /// when one of them has changed (ADR-0020).
    seen_shared: BTreeMap<String, Option<serde_json::Value>>,
    /// Two reads of one such value differed: `get` reads the snapshot and `get-at` the store.
    shared_reads_differ: bool,
    /// Names written this invocation (per scope), merged back on success.
    wrote_instance: HashSet<String>,
    wrote_shared: HashSet<String>,
    /// Paths this frame staged a binary value at: (row owner, last staged length, its sha). Settles the
    /// tree's in-flight ledger when the frame ends (ADR-0152 D3).
    blob_holds: HashMap<String, (String, u64, String)>,
    /// FOREIGN-path write buffers (ADR-0046, atomic-invocation mode only): a
    /// `set-at` to a non-bound path lands here — snapshot loaded on first touch,
    /// overlaid with this invocation's writes (`get-at` and the inherited walk of
    /// `get`/`get-at` read through it) — and
    /// commits with the rest of the write set at frame success. Empty (and the
    /// foreign `set-at` commits synchronously) under the default `conditional`
    /// level, keeping that path byte-identical.
    foreign: BTreeMap<String, ForeignBuf>,
    /// The bound object did not exist in the store when the snapshot was taken (C1).
    /// `$owner` is stamped only at commit, so until then the invocation's effective
    /// writer is the PENDING CREATOR and resolves as the object's ACL `owner` for
    /// every buffered check of this invocation (ADR-0112 D5), not just the first write.
    /// A bound swap stores the object, which ends this.
    pending_create: bool,
    /// The ancestor-creation guard's answer for a creation at the bound object's path, decided at the
    /// first write of this invocation that asks and reused by every later one: `None` = not
    /// asked yet, `Some(None)` = admitted, `Some(Some(detail))` = refused with that detail.
    ancestry_checked: Option<Option<String>>,
    /// Holder-admitted inherited values for this frame's principal (ADR-0112
    /// A1/A3). Never persisted, never a `prop:` source, never counted for
    /// size, never `final`-present: only `get` reads it. Each entry is (holder path, value).
    /// A write this frame makes to another object forgets them all (`forget_inherited`).
    /// Together at most one read's bound, parsed (`keep_inherited`).
    inherited: BTreeMap<String, (String, serde_json::Value)>,
    /// The parsed size of `inherited`.
    inherited_bytes: usize,
    /// Inherited members already resolved lazily this invocation (a miss included).
    inherit_checked: HashSet<String>,
    /// This frame deleted the bound object: its view is absent, and the commit runs the shared delete body in
    /// place of merging writes (restactd#2234).
    deleted: bool,
    /// Every path this frame deleted, the bound one included. Closed to writes for the rest of the frame
    /// (`write_after_delete_refusal`) and read as absent.
    closed_paths: std::collections::BTreeSet<String>,
    /// Paths a held `update-at` found stored at its call, the bound one included. The commit refuses the whole
    /// write set when one is gone (ADR-0230 D4).
    updated: std::collections::BTreeSet<String>,
    /// The registry's declaration mark from before the loaded rows were read.
    noted: u64,
    /// The removal mark from then too. A later read does not renew it.
    trail: crate::registry::TrailMark,
    /// Names of the bound object this frame stored by compare-and-swap: its own writes, outside `wrote_instance`.
    swapped: HashSet<String>,
    /// How `stored_instance` compares with the store, as `ForeignBuf::compared`.
    compared: std::sync::OnceLock<Compared>,
    /// How `shared_attrs` compares with the store, set at the first allowed `get` of a shared name.
    shared_differs: std::sync::OnceLock<Compared>,
    /// Whether a `get` asked for the object's row with the rules above it. Once a call is enough: a refused `get` drops
    /// the row.
    row_asked: bool,
}

impl ObjData {
    /// Keeps a value read from the `@shared/<def>` record for the commit to compare.
    fn note_shared(&mut self, name: &str, value: Option<serde_json::Value>) {
        match self.seen_shared.get(name) {
            Some(seen) => self.shared_reads_differ |= *seen != value,
            None => {
                self.seen_shared.insert(name.to_string(), value);
            }
        }
    }

    /// Refuses a commit that writes the shared record when a value this frame read from it has changed (ADR-0020).
    fn refuse_changed_shared(&self, stored: Option<&crate::store::Attrs>) -> std::result::Result<(), InvokeError> {
        let changed =
            |(name, seen): (&String, &Option<serde_json::Value>)| stored.and_then(|r| r.get(name)) != seen.as_ref();
        if self.wrote_shared.is_empty() || !(self.shared_reads_differ || self.seen_shared.iter().any(changed)) {
            return Ok(());
        }
        Err(InvokeError::Refused { code: "conflict".into(), detail: SHARED_CHANGED_DETAIL.into() })
    }

    /// This frame's first swap on an object it loaded as absent. `row` is what the swap committed, whose
    /// `$owner` may be another principal's; the writes still buffered lie over it. It is not what the frame loaded, so
    /// names the frame did not write are the store's to answer.
    fn adopt_created(&mut self, row: crate::store::Attrs) {
        self.compared = Compared::of(&self.stored_instance, &row).into();
        let mut view = row.clone();
        for name in &self.wrote_instance {
            match self.instance_attrs.get(name) {
                Some(v) => view.insert(name.clone(), v.clone()),
                None => view.remove(name),
            };
        }
        self.instance_attrs = view;
        self.stored_instance = row;
        self.pending_create = false;
    }

    /// Whether this frame wrote `name` where `rule` keeps it: a `shared` value to the record it is kept in, any
    /// other to the object. Elsewhere the name is the store's to answer (ADR-0080).
    fn wrote_as_kept(&self, name: &str, rule: Option<&PropertyRule>) -> bool {
        match rule.and_then(PropertyRule::shared_path) {
            Some(home) => home == self.def_path && self.wrote_shared.contains(name),
            None => self.wrote_instance.contains(name),
        }
    }

    /// Whether this frame changed or deleted the bound object, stored yet or not.
    fn wrote_object(&self) -> bool {
        self.deleted || !self.wrote_instance.is_empty() || !self.swapped.is_empty()
    }
}

/// A value from the loaded copy, with the shared value read for it (`Some(None)`: absent).
type Copied = (Option<serde_json::Value>, Option<Option<serde_json::Value>>);

/// The names of a path that one view judges: the view, whether the call is creating the object, and the names.
type JudgedView<'n> = (crate::store::Attrs, bool, Vec<&'n str>);

/// The values resolved again from the copy, and the names that are the store's.
type GotAgain<'n> = (Vec<(&'n str, serde_json::Value)>, Vec<&'n str>);

/// A `shared` value of the verb's own definition that a read was given from, by name; `None`: absent.
type SharedSeen = (String, Option<serde_json::Value>);

/// The values one attempt of `get-many-at` gave, and the shared values of the verb's own definition it read.
type ManySeen = (Vec<(String, data::Given)>, Vec<SharedSeen>);

/// The most names one `get-many-at` takes (ADR-0237 D5).
const MAX_GET_MANY_NAMES: usize = 2048;

/// What a read of several names of the bound object decides once: whether its policy lets the caller read, and the
/// holder values for the names.
#[derive(Default)]
struct BoundRead {
    admitted: bool,
    inherited: BTreeMap<String, (String, serde_json::Value)>,
    /// [`LoadedCopy::same`] for the names.
    looked: std::cell::Cell<bool>,
}

/// Where `get` of a name the frame's copy does not stand for takes its answer.
enum AnsweredFrom {
    Nothing,
    Store,
    /// The copy, with what shows in place of a value it does not hold resolved again.
    Copy,
}

/// [`Copied`], with what the object's policy said and read.
#[derive(Default)]
struct CopiedOf {
    found: Option<serde_json::Value>,
    /// The shared value read, for the caller to keep if it gives the answer.
    seen: Option<Option<serde_json::Value>>,
    /// Whether the object's policy let the caller read.
    admitted: bool,
    /// The object's row, where it was asked for and nothing `found` depends on was read after it.
    row: Option<std::io::Result<crate::store::Attrs>>,
}

/// A written name still in the overlay (a binary value's reference keys count); a tombstone alone
/// leaves nothing (ADR-0127 D5).
fn leaves_set(wrote: &HashSet<String>, overlay: &crate::store::Attrs) -> bool {
    overlay.keys().any(|k| wrote.contains(k))
}

/// Whether a removal of `name` is held in `wrote` until the commit. The host holds the name outside the verb's
/// memory limit, so one object's held removals stay within the limits of the object itself. A name too
/// long for any object is not held: its removal can have no effect.
fn hold_removal(
    wrote: &HashSet<String>,
    overlay: &crate::store::Attrs,
    name: &str,
) -> std::result::Result<bool, InvocationError> {
    if name.len() > MAX_OBJECT_BYTES {
        return Ok(false);
    }
    let removed = |n: &str| !overlay.contains_key(n);
    if wrote.contains(name) && removed(name) {
        return Ok(true);
    }
    let (names, bytes) =
        wrote.iter().filter(|n| removed(n)).fold((1, name.len()), |(names, bytes), n| (names + 1, bytes + n.len()));
    if names > MAX_OBJECT_KEYS || bytes > MAX_OBJECT_BYTES {
        return Err(ie(
            "object-too-large",
            format!("an invocation may remove at most {MAX_OBJECT_KEYS} distinct properties of one object, with {MAX_OBJECT_BYTES} bytes of names"),
        ));
    }
    Ok(true)
}

impl ObjData {
    fn held(&self) -> Held<'_> {
        Held { foreign: &self.foreign, deleted_bound: self.deleted.then_some(self.object_path.as_str()) }
    }

    fn copy(&self) -> LoadedCopy<'_> {
        LoadedCopy {
            path: &self.object_path,
            row: &self.stored_instance,
            wrote: &self.wrote_instance,
            deleted: self.deleted,
            written: self.wrote_object(),
            only_writes: false,
            compared: &self.compared,
            noted: self.noted,
            bound: Some(self),
            same: None,
        }
    }

    /// The paths this frame leaves a set at, the bound object and the foreign ones, each with whether it was
    /// there when the frame loaded it.
    fn left_set(&self) -> BTreeMap<String, bool> {
        let bound = leaves_set(&self.wrote_instance, &self.instance_attrs)
            .then(|| (self.object_path.clone(), !self.pending_create));
        let foreign = self
            .foreign
            .iter()
            .filter(|(_, b)| !b.deleted && leaves_set(&b.wrote, &b.attrs))
            .map(|(p, b)| (p.clone(), !b.pending_create));
        bound.into_iter().chain(foreign).collect()
    }

    /// The paths this frame creates and has not stored.
    fn pending_created(&self) -> std::collections::BTreeSet<String> {
        self.left_set().into_iter().filter(|(_, existed)| !existed).map(|(p, _)| p).collect()
    }
}

/// What a call's copy of an object no longer answers for, found by comparing it with the stored row (ADR-0080).
#[derive(Debug)]
struct Compared {
    /// No name answers from the copy: the object is gone or was stored since the load, its `$policy` or `$owner` is
    /// not the same, or a comparison made again after a write found a difference.
    whole: std::sync::atomic::AtomicBool,
    /// The names whose values are not the same.
    names: std::collections::BTreeSet<String>,
}

impl Compared {
    fn of(copy: &crate::store::Attrs, row: &crate::store::Attrs) -> Self {
        let whole =
            copy.is_empty() != row.is_empty() || ["$policy", "$owner"].iter().any(|n| copy.get(*n) != row.get(*n));
        let names = if whole { Default::default() } else { Self::differing(copy, row) };
        Self { whole: whole.into(), names }
    }

    /// Keeps a first comparison in `cell`, or takes a later one into it.
    fn keep(cell: &std::sync::OnceLock<Compared>, now: Compared) {
        if let (Err(now), Some(before)) = (cell.set(now), cell.get()) {
            before.again(&now);
        }
    }

    /// Takes in a comparison made after the call wrote to the object, where any difference ends the copy.
    fn again(&self, now: &Compared) {
        if !now.all_same() {
            self.whole.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn is_whole(&self) -> bool {
        self.whole.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The names, reserved ones aside, that one of the two holds with another value or not at all.
    fn differing(copy: &crate::store::Attrs, row: &crate::store::Attrs) -> std::collections::BTreeSet<String> {
        let names = copy.keys().chain(row.keys());
        names.filter(|n| !is_reserved_property(n) && copy.get(*n) != row.get(*n)).cloned().collect()
    }

    fn all_same(&self) -> bool {
        !self.is_whole() && self.names.is_empty()
    }
}

/// One foreign object's buffered state (ADR-0046).
struct ForeignBuf {
    /// Snapshot + this invocation's writes (read-your-writes for `get-at`).
    attrs: crate::store::Attrs,
    /// The snapshot as loaded, never overlaid: the write decision's view (see
    /// `ObjData::stored_instance`).
    stored: crate::store::Attrs,
    /// Names this invocation wrote (the only keys merged at commit).
    wrote: HashSet<String>,
    /// The foreign object did not exist at snapshot time: the writer is its pending
    /// creator for the whole invocation (see `ObjData::pending_create`).
    pending_create: bool,
    /// The ancestor-creation guard's answer for this path, kept as `ObjData::ancestry_checked` is.
    ancestry_checked: Option<Option<String>>,
    /// This frame deleted the object: it commits as a deletion in the write set, or as nothing when the frame
    /// was the object's pending creator.
    deleted: bool,
    /// The registry's declaration mark from before the row was read.
    noted: u64,
    /// The removal mark from then too.
    trail: crate::registry::TrailMark,
    /// Set at the first read of a name the frame did not write, an own one of an object it deleted aside.
    compared: std::sync::OnceLock<Compared>,
}

impl ForeignBuf {
    /// Loads the object under a brief lock. A load error fails the write: an empty view could erase keys.
    fn load(ctx: &ExecCtx, path: &str) -> std::result::Result<Self, InvocationError> {
        let noted = ctx.registry.declaration_mark();
        let trail = ctx.registry.removal_mark();
        let attrs = {
            let lock = ctx.lock_for(path);
            let _held = lock.lock_safe();
            ctx.store.get_attrs(path).map_err(|e| invoke_error_to_ie(store_fault(path, "read", &e)))?
        };
        Ok(Self {
            pending_create: attrs.is_empty(),
            ancestry_checked: None,
            deleted: false,
            stored: attrs.clone(),
            attrs,
            wrote: HashSet::new(),
            noted,
            trail,
            compared: Default::default(),
        })
    }

    fn copy<'a>(&'a self, path: &'a str) -> LoadedCopy<'a> {
        LoadedCopy {
            path,
            row: &self.stored,
            wrote: &self.wrote,
            deleted: self.deleted,
            written: true,
            only_writes: self.pending_create,
            compared: &self.compared,
            noted: self.noted,
            bound: None,
            same: None,
        }
    }

    /// Whether the stored row was found to differ.
    fn found_different(&self) -> bool {
        self.compared.get().is_some_and(|c| !c.all_same())
    }
}

/// A frame's copy of one object, the bound one or a held one, as [`answers`](LoadedCopy::answers) sees it.
struct LoadedCopy<'a> {
    path: &'a str,
    /// The row as loaded, for the bound object with the frame's own swaps.
    row: &'a crate::store::Attrs,
    wrote: &'a HashSet<String>,
    deleted: bool,
    /// Whether the call wrote to the object; a held one counts as written.
    written: bool,
    /// A held creation holds nothing but the call's writes, so a declaration changes nothing it holds.
    only_writes: bool,
    compared: &'a std::sync::OnceLock<Compared>,
    noted: u64,
    /// The bound object, for its swaps and the shared record it loaded.
    bound: Option<&'a ObjData>,
    /// For a read of several names: set once the stored row was compared, so it is read once for them all.
    same: Option<&'a std::cell::Cell<bool>>,
}

impl LoadedCopy<'_> {
    fn wrote_name(&self, name: &str) -> bool {
        self.wrote.contains(name) || self.bound.is_some_and(|d| d.swapped.contains(name))
    }

    /// Whether the copy still answers for `name`, judged by its rule at the object or `by`. Every read of an
    /// object asks this after the copy was judged, whatever the copy said (ADR-0080). `shared`: the loaded shared
    /// record gave the answer. `admitted`: the caller, where the object's policy let it read on the copy. `row`: the
    /// stored row, where that decision read it.
    fn answers(
        &self,
        ctx: &ExecCtx,
        name: &str,
        by: Option<&PropertyRule>,
        shared: bool,
        admitted: Option<&Principal>,
        row: Option<std::io::Result<crate::store::Attrs>>,
    ) -> std::result::Result<bool, InvokeError> {
        let own = !shared && self.own(ctx, name);
        if !own {
            self.compare(ctx, name, by, shared, admitted, row)?;
        } else if self.bound.is_none() {
            return Ok(true);
        }
        // For a bound name the call wrote, `false` has the caller resolve again what shows in place of a removal.
        // A `prop:` name the call wrote counts too: it wrote the value, not who may read it.
        let stale = |n: &str| ctx.registry.declaration_changed(self.path, n, self.noted);
        let redeclared = !self.only_writes
            && (ctx.registry.read_changed(self.path, name, self.noted)
                || by.is_some_and(|r| r.read_prop_names().any(stale)));
        Ok(!redeclared && !self.differs(ctx, name))
    }

    /// What the call wrote, and the own names of an object it deleted, are not the store's to answer.
    fn own(&self, ctx: &ExecCtx, name: &str) -> bool {
        let gone = || self.deleted && !ctx.registry.resolve_property(self.path, name).is_some_and(|r| r.is_shared());
        self.wrote_name(name) || self.bound.is_some_and(|d| d.wrote_shared.contains(name)) || gone()
    }

    /// Whether the rule of `name`, `by` or at the object, reads by `prop:` a name the call wrote, which has the
    /// stored row compared again.
    fn reads_written(&self, ctx: &ExecCtx, name: &str, by: Option<&PropertyRule>) -> bool {
        if !self.written {
            return false;
        }
        let written = |rule: &PropertyRule| rule.read_prop_names().any(|p| self.wrote_name(p));
        by.is_some_and(written) || ctx.registry.resolve_property(self.path, name).is_some_and(|r| written(&r))
    }

    /// For a read of several names, before the first is answered: a comparison one of them has made again is made
    /// for them all, so that they answer from one version. A first comparison needs no call here.
    fn compare_ahead<'n>(
        &self,
        ctx: &ExecCtx,
        names: impl IntoIterator<Item = (&'n str, Option<&'n PropertyRule>)>,
    ) -> std::result::Result<(), InvokeError> {
        if self.compared.get().is_none() {
            return Ok(());
        }
        for (name, by) in names {
            // A written `shared` value is still compared for.
            let shared = || ctx.registry.resolve_property(self.path, name).is_some_and(|r| r.is_shared());
            if (shared() || !self.own(ctx, name)) && self.reads_written(ctx, name, by) && !self.differs(ctx, name) {
                return self.compare(ctx, name, by, false, None, None);
            }
        }
        Ok(())
    }

    /// Reads the store for the copy: until a comparison is kept, and again where the rule of `name` reads by `prop:`
    /// a name the call wrote; a read of several names reads the row once. A bound object the call did not write to
    /// is compared only once its policy let the caller read, and not where nothing above it has a say.
    fn compare(
        &self,
        ctx: &ExecCtx,
        name: &str,
        by: Option<&PropertyRule>,
        shared: bool,
        admitted: Option<&Principal>,
        row: Option<std::io::Result<crate::store::Attrs>>,
    ) -> std::result::Result<(), InvokeError> {
        let again = self.reads_written(ctx, name, by);
        let shared_copy = self.bound.filter(|_| shared);
        if self.compared.get().is_some() && shared_copy.is_none_or(|d| d.shared_differs.get().is_some()) && !again {
            return Ok(());
        }
        if let Some(d) = self.bound.filter(|_| !self.written) {
            let Some(principal) = admitted else { return Ok(()) };
            if !ctx.read_from_above(self.path, &d.instance_attrs, principal) {
                return Ok(());
            }
        }
        // A read the object refused keeps a difference it finds, never that all is the same.
        let settles = |now: &Compared| admitted.is_some() || !now.all_same();
        let looked = self.same.is_some_and(std::cell::Cell::get);
        if !looked && (self.compared.get().is_none() || (again && !self.differs(ctx, name))) {
            let now = ctx.compare_stored(self.path, self.row, row)?;
            if settles(&now) {
                Compared::keep(self.compared, now);
            }
            if let Some(same) = self.same {
                same.set(true);
            }
        }
        if let Some(d) = shared_copy {
            if d.shared_differs.get().is_none() || (again && !self.differs(ctx, name)) {
                let key = SharedRecord::of(&d.def_path).row;
                let row = ctx.store.get_attrs(&key).map_err(|e| store_fault_def_key(&key, "read", &e))?;
                let mut names = Compared::differing(&d.shared_attrs, &row);
                // What the call wrote there itself is no change by another.
                names.retain(|n| !d.wrote_shared.contains(n));
                let now = Compared { whole: false.into(), names };
                if settles(&now) {
                    Compared::keep(&d.shared_differs, now);
                }
            }
        }
        Ok(())
    }

    /// Whether the stored rows were found to differ in `name` or in what its rule reads by `prop:`, or, for an
    /// object the call wrote to, in anything it holds.
    fn differs(&self, ctx: &ExecCtx, name: &str) -> bool {
        let row = self.compared.get().filter(|c| !c.all_same());
        let shared = self.bound.and_then(|d| d.shared_differs.get()).filter(|c| !c.all_same());
        if row.is_none() && shared.is_none() {
            return false;
        }
        if row.is_some_and(|c| c.is_whole() || self.written) {
            return true;
        }
        let in_row = |n: &str| row.is_some_and(|c| c.names.contains(n));
        let rule = ctx.registry.resolve_property(self.path, name);
        let here =
            rule.as_ref().is_some_and(|r| self.bound.is_some_and(|d| r.shared_path() == Some(d.def_path.as_str())));
        let own = if here { shared.is_some_and(|c| c.is_whole() || c.names.contains(name)) } else { in_row(name) };
        own || rule.is_some_and(|r| r.read_prop_names().any(in_row))
    }
}

/// A frame's foreign write buffers by path; empty below atomic-invocation.
type ForeignBufs = BTreeMap<String, ForeignBuf>;

/// What a frame's held writes change for the ancestor walk of an inherited value. A held foreign delete is
/// an emptied buffer; the held delete of the bound object is named apart, since the store still has its record.
#[derive(Clone, Copy)]
struct Held<'a> {
    foreign: &'a ForeignBufs,
    deleted_bound: Option<&'a str>,
}

static NO_FOREIGN: ForeignBufs = ForeignBufs::new();

impl Held<'static> {
    /// Committed state only.
    const NOTHING: Self = Held { foreign: &NO_FOREIGN, deleted_bound: None };
}

/// Max DISTINCT foreign paths one invocation may buffer writes to under
/// atomic-invocation (ADR-0046) — bounds the commit's lock set and the memory
/// the buffers pin. Generous for legitimate verbs.
const MAX_FOREIGN_PATHS: usize = 32;

/// [`persist_object_data_checked`] at the executor's own consistency level, for the unit tests that
/// drive a commit and read the store.
#[cfg(test)]
fn persist_object_data(ctx: &ExecCtx, d: &ObjData, principal: &Principal) {
    let _ = persist_object_data_checked(ctx, d, principal, ctx.atomic_invocation, None);
}

/// Every object a frame's buffer holds a write for lies inside the scope that bound the frame and outside the connector
/// prefix, before any lock is taken. A `shared` value is no connector's member, so the prefix does not judge it.
fn recheck_write_targets(
    ctx: &ExecCtx,
    d: &ObjData,
    principal: &Principal,
    scope: Option<&crate::write_scope::TreeWriteScope>,
) -> std::result::Result<(), InvokeError> {
    if scope.is_none() && ctx.egress_connector_prefix.is_none() {
        return Ok(());
    }
    let check = |target: &str| {
        data::write_scope_refusal(scope, principal, target)?;
        ctx.connector_write_check(target)
    };
    if !d.wrote_instance.is_empty() || d.deleted {
        check(&d.object_path)?;
    }
    if !d.wrote_shared.is_empty() {
        data::write_scope_refusal(scope, principal, &d.def_path)?;
    }
    for (path, buf) in &d.foreign {
        if !buf.wrote.is_empty() || buf.deleted {
            check(path)?;
        }
    }
    d.blob_holds.keys().try_for_each(|path| check(path))
}

/// Defence in depth for the capability layer's refusal (restact#784): every buffered tombstone
/// comes from a verb's `remove` / `remove-at`, so one naming a `$`- or `@`-prefixed property is
/// refused with the capability's own error and none of its buffered writes commit.
fn refuse_reserved_tombstones(d: &ObjData) -> std::result::Result<(), InvokeError> {
    // `remove-bytes` tombstones the binary reference as a unit; one member alone stays refused.
    let scopes = [(&d.wrote_instance, &d.instance_attrs, true), (&d.wrote_shared, &d.shared_attrs, false)]
        .into_iter()
        .chain(d.foreign.values().map(|b| (&b.wrote, &b.attrs, true)));
    for (written, src, blob_unit_ok) in scopes {
        let whole_blob =
            blob_unit_ok && data::BLOB_REF_KEYS.iter().all(|k| written.contains(*k) && !src.contains_key(*k));
        let exempt = |n: &String| whole_blob && data::is_blob_ref_key(n);
        if let Some(n) = written.iter().find(|n| is_reserved_property(n) && !src.contains_key(*n) && !exempt(n)) {
            return Err(InvokeError::Forbidden(format!("'{n}' is in a reserved namespace")));
        }
    }
    Ok(())
}

/// ADR-0230 D4: a held update relied on a stored object, so one that is gone by the commit discards the whole
/// write set. `records` holds the row of every path in `updated`, read under its lock. The text names no path,
/// since the caller's right to read one may be gone with it.
fn refuse_gone_updates(
    updated: &std::collections::BTreeSet<String>,
    records: &BTreeMap<&str, crate::store::Attrs>,
) -> std::result::Result<(), InvokeError> {
    if updated.iter().any(|p| records.get(p.as_str()).is_none_or(|r| r.is_empty())) {
        return Err(gone_update());
    }
    Ok(())
}

fn gone_update() -> InvokeError {
    InvokeError::Refused {
        code: "conflict".into(),
        detail: "an object was deleted before the invocation committed its update".into(),
    }
}

/// Persist an object-data verb's buffered writes (called only on a successful
/// invocation). Every record the commit reads or writes is locked once, in sorted order, and
/// reloaded: just the keys this invocation wrote are applied (so a concurrent writer of OTHER keys
/// on the same object is not clobbered). Locks are never held across guest execution or a nested
/// invocation, so this cannot deadlock. An `instance` key is last-writer-wins (ADR-0013). A write of the
/// shared record is refused when a value the frame read from that record has changed (ADR-0020). The object and the
/// shared record go to the store in one call, so a failed write stores neither; where the call also deletes its
/// object, the delete is stored first.
///
/// Returns `Err` when a buffered write lies outside the write scope or under the connector prefix, when a bound
/// delete's checks refuse, when a declared property's rule, as read at this commit,
/// refuses a buffered write (`PropertyForbidden`, `PropertyFinal`, `PropertyTooLarge`) or keeps its value in another record than the one
/// it was buffered for (`Busy`), when a value's declaration was removed since the frame loaded the object (`Busy`),
/// when no definition declares a written shared value any more (`Busy`), when a shared value the frame read has
/// changed (`Refused`, `conflict`), when the ancestor-creation guard or the owner's object-count cap refused
/// the commit's creation of an object, when a buffered removal names a reserved (`$`/`@`) property, or
/// when the store failed while committing (a reload, a write or a lock that could not be taken:
/// `Unavailable`). A refusal discards the invocation's writes and the caller receives it, a
/// refusal by the object itself too (its `$policy`, a member list it names, the size caps, the path depth, the rule on
/// hidden characters in a new path, governed creation), which [`refused_at_commit`] words. All of them but the store's
/// own object count are decided before the first write. A stored object whose governing policy cannot be resolved fails with `Unavailable`.
fn persist_object_data_checked(
    ctx: &ExecCtx,
    d: &ObjData,
    principal: &Principal,
    atomic: bool,
    scope: Option<&crate::write_scope::TreeWriteScope>,
) -> std::result::Result<(), InvokeError> {
    // The call-time checks decided every write; this is the backstop for a site that missed one (ADR-0187).
    recheck_write_targets(ctx, d, principal, scope)?;
    // restact#784: a buffered removal (a name written but absent from its scope's overlay) of a
    // reserved name is refused before anything commits, on both commit paths.
    refuse_reserved_tombstones(d)?;
    // Atomic-invocation (ADR-0046): the whole write set commits together.
    if atomic {
        return persist_atomic(ctx, d, principal);
    }
    let deleting = d.deleted && !d.pending_create;
    if !deleting && d.wrote_instance.is_empty() && d.wrote_shared.is_empty() && d.updated.is_empty() {
        return Ok(());
    }
    let own = SharedRecord::of(&d.def_path);
    let mut shared: Vec<SharedRecord> = Vec::new();
    if !d.wrote_shared.is_empty() {
        shared.push(SharedRecord::of(&d.def_path));
    }
    add_rule_records(ctx, &d.object_path, d.wrote_instance.iter().chain(&d.wrote_shared), &mut shared);
    let object = std::iter::once(d.object_path.as_str());
    let mut rows: Vec<&str> = object.clone().chain(shared.iter().map(|s| s.row.as_str())).collect();
    rows.sort_unstable();
    rows.dedup();
    let delete_lock = deleting.then(|| ctx.verb_delete_mode().shared_lock(&d.object_path)).flatten();
    let mut locks: Vec<&str> =
        object.chain(shared.iter().map(|s| s.lock.as_str())).chain(delete_lock.as_deref()).collect();
    locks.sort_unstable();
    locks.dedup();
    // The instance write captures whether this was a create (no prior stored data)
    // for the lifecycle reaction below. The locks are released BEFORE firing, because a
    // hook may write this same object via `object.set` and re-acquire its lock.
    let mut instance_change: Option<bool> = None;
    let mut deleted = None;
    // The object's refusal is for a caller who may not read it, whose answer is made once the locks are released.
    let unseen = std::cell::Cell::new(false);
    let committed = commit_held(ctx, &locks, &mut |hold| {
        unseen.set(false);
        let mut instance = None;
        let mut records = reload_records(ctx, &rows)?;
        // Before every gate below, and on each run of this body.
        refuse_gone_updates(&d.updated, &records)?;
        let fresh = records.remove(d.object_path.as_str()).unwrap_or_default();
        // The delete is checked first: its refusal, a gone object included, answers whatever else the frame wrote.
        let delete = deleting.then(|| check_bound_delete(ctx, d, principal)).transpose()?;
        // ADR-0127 D5: a commit whose every write is a removal of a property that
        // is not stored has no effect: it creates nothing and records no trace.
        let effect = d.wrote_instance.iter().any(|n| d.instance_attrs.contains_key(n) || fresh.contains_key(n));
        // A refusal by the object itself waits until every name is judged, so that it takes no other refusal away.
        let creates =
            !d.updated.contains(&d.object_path) && d.wrote_instance.iter().any(|n| d.instance_attrs.contains_key(n));
        let hidden = |e: &InvokeError| refused_unseen(ctx, &d.object_path, &fresh, principal, e, creates);
        let gates = match effect.then(|| instance_gates(ctx, d, &fresh, principal)).transpose() {
            Err(e) if hidden(&e) => Some(Err(e)),
            decided => decided?,
        };
        let (open, mut refused) = match gates {
            Some(Ok(gate)) => (Some(gate), None),
            Some(Err(e)) => (None, Some(e)),
            None => (None, None),
        };
        // Every name of both records is decided before the first write.
        let mut moved = judge_names(ctx, principal, &OwnWrites::bound(d, &own), open.is_some(), &fresh, &records)?;
        if open.is_some() {
            // ADR-0042: judged again on the fresh row.
            refused = member_list::at_commit(&d.object_path, &fresh, &d.wrote_instance, &d.instance_attrs).err();
        }
        // After the caller's refusals: a value whose declaration was removed is not stored under what applies now. A
        // record its object refuses reports none.
        if open.is_some() && refused.is_none() {
            let values = d.wrote_instance.iter().filter(|n| d.instance_attrs.contains_key(*n));
            moved |= gone_value(ctx, &d.object_path, values, &d.trail);
        }
        if moved {
            return Err(redeclared());
        }
        refuse_undeclared_shared(ctx, d)?;
        d.refuse_changed_shared(records.get(own.row.as_str()))?;
        if let Some(e) = refused {
            unseen.set(hidden(&e));
            return Err(refused_at_commit(e));
        }
        if let Some(checked) = delete {
            // Every name is judged and no shared value is stored yet, so a refusal above commits none of them.
            // `deleted` is set once the row is gone; it is marked and `onDelete` fires once the locks are released.
            let (path, mode) = (&d.object_path, ctx.verb_delete_mode());
            if !d.wrote_shared.is_empty() {
                // The record is sized before anything goes, as the delete will leave it.
                let row = &own.row;
                let cleared = ctx.cleared_shared_keys(mode, path, &checked)?.contains(row);
                let left = records.remove(row.as_str()).filter(|_| !cleared).unwrap_or_default();
                merge_shared(row, &d.wrote_shared, &d.shared_attrs, left)?;
            }
            if !ctx.admit_delete(hold, path, &checked, principal)? {
                return Ok(());
            }
            ctx.object_delete_checked(path, principal, mode, checked, &mut deleted)?;
        } else if let Some((anchor, missing)) = &open {
            match stage_instance(ctx, d, principal, hold, anchor.as_deref(), missing, fresh)? {
                Some(row) => instance = Some(row),
                // Nothing is stored: the body runs again with more held (ADR-0209).
                None => return Ok(()),
            }
        }
        let mut shared = None;
        if !d.wrote_shared.is_empty() {
            let row = own.row.as_str();
            // A delete above may have pruned the record, so it is read again.
            let fresh = match deleting {
                true => reload_records(ctx, &[row])?.remove(row),
                false => records.remove(row),
            };
            shared = merge_shared(row, &d.wrote_shared, &d.shared_attrs, fresh.unwrap_or_default())?;
        }
        let shared = shared.map(|attrs| (own.row.as_str(), attrs));
        store_parts(ctx, d, principal, instance, shared, &mut instance_change)
    });
    if unseen.get() {
        let writes = (&d.wrote_instance, &d.instance_attrs);
        return Err(unseen_answer(ctx, principal, &d.object_path, writes, d.updated.contains(&d.object_path)));
    }
    // The hooks fire after the locks are released; their bus events were already recorded under
    // them (ADR-0156).
    if let Some(read) = deleted {
        mark_object(&d.object_path, false);
        mark_blob(ctx, &d.object_path, RowCharge::default(), None);
        let _key = LoadKeyScope::enter(load_key_of(principal));
        on_object_delete(ctx, &d.object_path, principal.subject.as_deref(), read);
    }
    // Lifecycle hook (ADR-0035/0039) for the `object.set` write path.
    if let Some(created) = instance_change {
        fire_write_hook(ctx, &d.object_path, created, principal);
    }
    committed
}

/// Whether the commit would take the call's writes of one object against its stored `row`, asked by the commit's
/// own checks and logging nothing. A store fault is an error.
fn commit_accepts(
    ctx: &ExecCtx,
    principal: &Principal,
    writes: &OwnWrites<'_>,
    updated: bool,
    row: &crate::store::Attrs,
    atomic: bool,
) -> std::result::Result<bool, InvokeError> {
    if updated && row.is_empty() {
        return Ok(false);
    }
    match ask_commit(ctx, principal, writes, row, atomic) {
        Err(e @ (InvokeError::Unavailable(_) | InvokeError::Timeout)) => Err(e),
        asked => Ok(asked.unwrap_or(false)),
    }
}

/// [`commit_accepts`] with its refusals as errors, in the order of the commit of that consistency level.
fn ask_commit(
    ctx: &ExecCtx,
    principal: &Principal,
    writes: &OwnWrites<'_>,
    row: &crate::store::Attrs,
    atomic: bool,
) -> std::result::Result<bool, InvokeError> {
    let shared_wrote = writes.shared.iter().flat_map(|(wrote, ..)| wrote.iter());
    let mut shared: Vec<SharedRecord> = Vec::new();
    add_rule_records(ctx, writes.path, writes.wrote.iter().chain(shared_wrote), &mut shared);
    let own = writes.shared.iter().filter(|(wrote, ..)| !wrote.is_empty()).map(|(.., held_in)| *held_in);
    let mut records: BTreeMap<&str, crate::store::Attrs> = BTreeMap::new();
    for key in own.chain(shared.iter().map(|s| s.row.as_str())) {
        if !records.contains_key(key) {
            let record = ctx.store.get_attrs(key).map_err(|e| store_fault_def_key(key, "read", &e))?;
            records.insert(key, record);
        }
    }
    if atomic {
        if judge_names(ctx, principal, writes, false, row, &records)? {
            return Ok(false);
        }
        let mut names = sorted_names(writes.wrote);
        names.retain(|n| !ctx.registry.resolve_property(writes.path, n).is_some_and(|r| r.is_shared()));
        let (incoming, removed) = sets_and_removals(&names, writes.values);
        if incoming.is_empty() && !removed.iter().any(|n| row.contains_key(*n)) {
            return Ok(true);
        }
        if row.is_empty() && new_object_path_refusal(writes.path).is_some() {
            return Ok(false);
        }
        atomic_write_rules(ctx, writes.path, row, (&incoming, &removed), &names, writes.values, principal)?;
        return Ok(true);
    }
    if !writes.wrote.iter().any(|n| writes.values.contains_key(n) || row.contains_key(n)) {
        return Ok(true);
    }
    match decide_instance_gates(ctx, writes.path, row, principal)? {
        Err(GateClosed::Admission(e @ (InvokeError::Unavailable(_) | InvokeError::Timeout))) => return Err(e),
        Err(_) => return Ok(false),
        Ok(_) => {}
    }
    if judge_names(ctx, principal, writes, true, row, &records)? {
        return Ok(false);
    }
    Ok(member_list::named_lists(row, writes.wrote, writes.values).is_empty())
}

/// `row`, the stored object of `writes`, with those writes put on it, or `None` where it would not accept them.
/// `$` names are the store's alone.
fn accepted_view(
    ctx: &ExecCtx,
    principal: &Principal,
    writes: &OwnWrites<'_>,
    updated: bool,
    row: &crate::store::Attrs,
    atomic: bool,
) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
    if !commit_accepts(ctx, principal, writes, updated, row, atomic)? {
        return Ok(None);
    }
    let mut view = row.clone();
    for name in writes.wrote.iter().filter(|n| !is_reserved_property(n)) {
        match writes.values.get(name) {
            Some(v) => view.insert(name.clone(), v.clone()),
            None => view.remove(name),
        };
    }
    Ok(Some(view))
}

/// Whether a read rule in force for the object `row`, one of `rules` or its own `$policy`, names by `prop:` a
/// property among `wrote`.
fn reads_by_written(rules: &[&PropertyRule], row: &crate::store::Attrs, wrote: &HashSet<String>) -> bool {
    let written = |p: &str| !is_reserved_property(p) && wrote.contains(p);
    rules.iter().any(|r| r.read_prop_names().any(written))
        || row.contains_key("$policy")
            && crate::store::object_policy_from_attrs(row)
                .read
                .iter()
                .any(|s| matches!(s, crate::policy::Subject::Prop(p) if written(p)))
}

fn sorted_names(written: &HashSet<String>) -> Vec<&String> {
    let mut names: Vec<&String> = written.iter().collect();
    names.sort();
    names
}

/// One object's buffered writes: the values a written name has in `values`, or none where it is removed.
struct OwnWrites<'a> {
    path: &'a str,
    wrote: &'a HashSet<String>,
    values: &'a crate::store::Attrs,
    /// The names written to the verb's own shared record, their values, and that record.
    shared: Option<(&'a HashSet<String>, &'a crate::store::Attrs, &'a str)>,
}

impl<'a> OwnWrites<'a> {
    fn bound(d: &'a ObjData, own: &'a SharedRecord) -> Self {
        let shared = Some((&d.wrote_shared, &d.shared_attrs, own.row.as_str()));
        Self { path: &d.object_path, wrote: &d.wrote_instance, values: &d.instance_attrs, shared }
    }
}

/// Every written name against its rule, on the object's fresh row. Unless `open`, only those whose value is kept
/// in shared state. `Ok(true)`: one is now kept in a record other than the one it was buffered for.
fn judge_names(
    ctx: &ExecCtx,
    principal: &Principal,
    writes: &OwnWrites<'_>,
    open: bool,
    row: &crate::store::Attrs,
    records: &BTreeMap<&str, crate::store::Attrs>,
) -> std::result::Result<bool, InvokeError> {
    let shared = writes.shared.iter().flat_map(|(wrote, ..)| wrote.iter());
    // This read picks each name's gate and the refusal the caller gets; the object gates resolve it again.
    let rules: BTreeMap<&String, Option<PropertyRule>> =
        writes.wrote.iter().chain(shared).map(|n| (n, ctx.registry.resolve_property(writes.path, n))).collect();
    let rule = |name: &String| rules.get(name).and_then(Option::as_ref);
    let mut moved = false;
    let row = (row, &std::cell::OnceCell::new());
    for name in sorted_names(writes.wrote) {
        // A closed gate refuses the object's own writes; a shared value meets no object gate.
        if !open && !rule(name).is_some_and(PropertyRule::is_shared) {
            continue;
        }
        let (value, named) = (writes.values.get(name), (name.as_str(), rule(name)));
        moved |= judge_at_commit(principal, writes.path, named, value, writes.path, row, records)?;
    }
    if let Some((wrote, values, held_in)) = writes.shared {
        for name in sorted_names(wrote) {
            let (value, named) = (values.get(name), (name.as_str(), rule(name)));
            moved |= judge_at_commit(principal, writes.path, named, value, held_in, row, records)?;
        }
    }
    Ok(moved)
}

/// A shared record a commit uses: the key it is read and written at, and the key of the lock it is written under.
struct SharedRecord {
    row: String,
    lock: String,
}

impl SharedRecord {
    fn of(def_path: &str) -> Self {
        Self { row: format!("@shared/{def_path}"), lock: crate::registry::shared_lock_key(def_path) }
    }
}

/// Adds the shared record each name's rule now keeps its value in, so the commit's one acquisition holds it.
fn add_rule_records<'a>(
    ctx: &ExecCtx,
    path: &str,
    names: impl IntoIterator<Item = &'a String>,
    records: &mut Vec<SharedRecord>,
) {
    let rules = names.into_iter().filter_map(|n| ctx.registry.resolve_property(path, n));
    records.extend(rules.filter_map(|r| r.shared_path().map(SharedRecord::of)));
}

/// The fresh row at every storage key a commit reads.
fn reload_records<'k>(
    ctx: &ExecCtx,
    keys: &[&'k str],
) -> std::result::Result<BTreeMap<&'k str, crate::store::Attrs>, InvokeError> {
    let mut records = BTreeMap::new();
    for &key in keys {
        // A reload I/O error must NOT default to an empty map: the write-back would erase every
        // other key on the record.
        let row = ctx.store.get_attrs(key).map_err(|e| {
            // ADR-0100 D10: a key is a caller's object path or a deployer's route pattern, and
            // either can hold a raw newline.
            if key.starts_with("@shared/") {
                let key = crate::egress::escape_field(key);
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: object-data persist skipped for '{key}' (reload failed: {e})"
                );
            } else {
                let object_path_esc = crate::egress::escape_field(key);
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_WASM,
                    "warning: object-data persist skipped for '{}' (reload failed: {e})",
                    object_path_esc
                );
            }
            commit_fault("read", &e)
        })?;
        records.insert(key, row);
    }
    Ok(records)
}

const REDECLARED_DETAIL: &str = "the property's declaration changed during the call; send the request again";

const SHARED_CHANGED_DETAIL: &str =
    "a shared property this call read has changed; none of the writes it still held were stored, send the request again";

/// A rule admits a buffered value but now keeps it in the other record: nothing is moved.
fn redeclared() -> InvokeError {
    InvokeError::Busy { detail: REDECLARED_DETAIL.into(), retry_after_secs: 1 }
}

/// Whether the declaration of one of the values `names` on `path` has gone since `since`; the first such is
/// logged. A removal needs no declaration, so it is not among them.
fn gone_value<'a>(
    ctx: &ExecCtx,
    path: &str,
    names: impl IntoIterator<Item = &'a String>,
    since: &crate::registry::TrailMark,
) -> bool {
    let Some(name) = names.into_iter().find(|n| ctx.registry.declaration_gone(path, n, since)) else {
        return false;
    };
    // ADR-0100 D10: both are chosen by a caller or a deployer.
    let (name, path) = (crate::egress::escape_field(name), crate::egress::escape_field(path));
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "warning: object-data commit refused: the declaration of '{name}' on '{path}' was removed during the call"
    );
    true
}

/// A shared value is stored only while a definition at the frame's `def_path` declares its name `shared`. Asked
/// under the shared lock, which an object delete holds too. A removal needs no definition.
fn refuse_undeclared_shared(ctx: &ExecCtx, d: &ObjData) -> std::result::Result<(), InvokeError> {
    let values = d.wrote_shared.iter().filter(|n| d.shared_attrs.contains_key(*n));
    let written: std::collections::BTreeSet<&str> = values.map(String::as_str).collect();
    if written.is_empty() {
        return Ok(());
    }
    let store = ctx.coordinator.spans_nodes().then_some(&*ctx.store);
    // ADR-0100 D10: both are chosen by a caller or a deployer.
    let def = || crate::egress::escape_field(&d.def_path);
    match ctx.registry.undeclared_shared(store, &d.def_path, written) {
        Ok(None) => Ok(()),
        Ok(Some(name)) => {
            let (name, def) = (crate::egress::escape_field(name), def());
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "warning: object-data commit refused: no definition at '{def}' declares '{name}' shared"
            );
            Err(redeclared())
        }
        Err(e) => {
            let def = def();
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "warning: object-data commit failed: the declarations at '{def}' could not be read: {e}"
            );
            Err(commit_fault("read", &e))
        }
    }
}

/// One buffered set or removal of `name` on `path`, judged by `rule`, as read for it at this commit. `row`
/// is the object's fresh row and what names the caller in it, found once for all names, `held_in` the record the
/// write was buffered for, `records` the other locked records.
/// `Ok(true)`: the rule admits it but keeps the value in a record other than `held_in`.
#[allow(clippy::too_many_arguments)]
fn judge_at_commit(
    principal: &Principal,
    path: &str,
    (name, rule): (&str, Option<&PropertyRule>),
    value: Option<&serde_json::Value>,
    held_in: &str,
    (row, naming): (&crate::store::Attrs, &std::cell::OnceCell<crate::store::Attrs>),
    records: &BTreeMap<&str, crate::store::Attrs>,
) -> std::result::Result<bool, InvokeError> {
    let Some(rule) = rule else {
        return Ok(false);
    };
    let home = rule.shared_path().map(|def| format!("@shared/{def}"));
    let home = home.as_deref().unwrap_or(path);
    let record = |key: &str| if key == path { Some(row) } else { records.get(key) };
    // `None`: the rule names a record that is not locked, so it is not read.
    let kept = record(home);
    // A removal of nothing stored has no effect, and so nothing to refuse.
    let removal = value.is_none();
    if removal && !record(held_in).is_some_and(|r| r.contains_key(name)) && kept.is_some_and(|r| !r.contains_key(name))
    {
        return Ok(false);
    }
    // A shared rule's lists name their verb owners, so it takes no object owner.
    let owner = if rule.is_shared() {
        String::new()
    } else {
        let created = row.is_empty();
        data::acl_owner_of(row, created.then(|| principal.label()))
    };
    let naming = naming.get_or_init(|| crate::policy::naming(principal, row.iter()));
    rule.check_write(principal, &owner, naming, kept.is_some_and(|r| r.contains_key(name)), value)
        .map_err(|r| InvokeError::refused_property(r, name))?;
    Ok(home != held_in)
}

/// The nearest marked anchor of a write that newly governs the object, and the missing parents.
type CreationGate = (Option<String>, Vec<String>);

/// What a held write that its object refuses at the commit ends the call with: the code the same write gets when it
/// is made, in a fixed text. By the commit the caller's right to read the object may be gone, so the text names no
/// object and no size (ADR-0046). A property's own refusal stays as it is.
fn refused_at_commit(refusal: InvokeError) -> InvokeError {
    match refusal {
        InvokeError::Forbidden(_) => InvokeError::Forbidden(
            "the object refused a write this call held; none of the writes it still held were stored".into(),
        ),
        InvokeError::NotFound => {
            InvokeError::Refused { code: "not-found".into(), detail: "object not found".into() }
        }
        InvokeError::TooLarge(_) => InvokeError::TooLarge(
            "a write this call held would take an object past its size limits; none of the writes it still held were stored"
                .into(),
        ),
        // A verb's write at a path that takes no new object is the code alone at the call, never the data plane's `400`.
        InvokeError::BadRequest(_) => InvokeError::Refused {
            code: "invalid-input".into(),
            detail: "a write this call held would create an object whose path is too deep, holds a hidden character or \
                     has a segment that starts or ends with a space; none of the writes it still held were stored"
                .into(),
        },
        other => other,
    }
}

/// Whether `refusal` is for a stored object, `row`, that the caller may not read: [`unseen_answer`] then answers in
/// its place. `creates`: the held writes would create the object, so they meet the rules of a new path first. A removal or an
/// update has one answer with nothing stored.
fn refused_unseen(
    ctx: &ExecCtx,
    path: &str,
    row: &crate::store::Attrs,
    principal: &Principal,
    refusal: &InvokeError,
    creates: bool,
) -> bool {
    let asked_again = match refusal {
        InvokeError::Forbidden(_) => true,
        InvokeError::NotFound => !creates || data::path_answers_first(path, row, principal, false),
        InvokeError::Unavailable(_) => creates && data::path_answers_first(path, row, principal, true),
        _ => false,
    };
    asked_again && !row.is_empty() && !ctx.write_policy(path, row, principal).allows_read(principal)
}

/// What the held writes of `path`, `written` with their `values`, get with nothing stored there. Asked with no lock
/// held. `updated`: one of them needs a stored object.
fn unseen_answer(
    ctx: &ExecCtx,
    principal: &Principal,
    path: &str,
    (written, values): (&HashSet<String>, &crate::store::Attrs),
    updated: bool,
) -> InvokeError {
    if updated {
        return gone_update();
    }
    let own = data::own_writes(values, written);
    // A removal creates nothing.
    if own.is_empty() {
        return refused_at_commit(InvokeError::NotFound);
    }
    let members: crate::store::Attrs =
        own.iter().filter(|(k, _)| !data::is_blob_ref_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
    let write = Creation {
        incoming: (!members.is_empty()).then_some(&members),
        ..Creation::new(path, principal, CreateOrigin::VerbFrame, "commit")
    };
    refused_at_commit(ctx.hidden_answer(write, &own))
}

/// Why an object refuses a buffered instance write at the commit.
enum GateClosed {
    /// It would create the object at a path that takes no new one; holds the refusal's text.
    Path(String),
    /// Governed-tree admission refused it.
    Admission(InvokeError),
    /// The object's `$policy.write` does not admit the caller.
    Vetoed,
}

/// The object's own gates on a buffered instance write of `path`, on the fresh row.
fn decide_instance_gates(
    ctx: &ExecCtx,
    path: &str,
    fresh: &crate::store::Attrs,
    principal: &Principal,
) -> std::result::Result<std::result::Result<CreationGate, GateClosed>, InvokeError> {
    // Refused at the call, so only an object deleted since the call gets here.
    if let Some(detail) = fresh.is_empty().then(|| new_object_path_refusal(path)).flatten() {
        return Ok(Err(GateClosed::Path(detail)));
    }
    // Governed-tree creation admission (ADR-0062 rule 5, extended by
    // ADR-0085): if this bound `set` is creating the object under a
    // marked anchor, the runs-as-caller must be admitted by the
    // anchor (`creation_gate_anchor`); with no anchor and the ADR-0085 gate
    // on, a verb can never self-anchor (verbs never write `$policy`,
    // R2) so the create refuses. The call itself refused such a
    // write already (`creation_gate_at_call`); this recheck under
    // the object lock is the race backstop (the anchor or the
    // object changed since), and refuses the whole write if denied.
    // No-op when governed-tree-admitted or the gate is off. A stored object
    // with neither `$owner` nor `$policy` is held to the same anchor
    // admission, as on the data plane.
    let (mut anchor, mut missing) = (None, Vec::new());
    if data::decided_as_creation(principal, fresh) {
        match ctx.creation_gate_anchor(path, fresh, principal, false, false) {
            Ok(gate) => (anchor, missing) = gate,
            Err(e) => return Ok(Err(GateClosed::Admission(e))),
        }
    }
    // ADR-0112 D7/D8: re-check, on the fresh reload
    // UNDER THE LOCK, what the buffered gate decided against the
    // (possibly stale) snapshot — for UNDECLARED and DECLARED
    // instance members alike, the object's CURRENT effective
    // `$policy.write` (unless decided as a creation). A concurrent create or a narrowed
    // `$policy` refuses the racing write; a declared
    // member's own lists and `final` are `judge_at_commit`'s.
    // An unresolvable policy is a store fault, not a narrowing: failing
    // visibly commits nothing, where an authorization refusal would hide the corruption.
    let stored = (!fresh.is_empty()).then(|| ctx.write_policy(path, fresh, principal));
    if let Some(s) = &stored {
        s.require_resolved()?;
    }
    let object_vetoed = !data::decided_as_creation(principal, fresh)
        && stored.as_ref().is_some_and(|s| !s.allows_data_write(principal));
    Ok(if object_vetoed { Err(GateClosed::Vetoed) } else { Ok((anchor, missing)) })
}

/// [`decide_instance_gates`] as the commit asks it. The inner `Err` is the object's refusal, logged; the outer one is
/// a store fault.
fn instance_gates(
    ctx: &ExecCtx,
    d: &ObjData,
    fresh: &crate::store::Attrs,
    principal: &Principal,
) -> std::result::Result<std::result::Result<CreationGate, InvokeError>, InvokeError> {
    let closed = match decide_instance_gates(ctx, &d.object_path, fresh, principal)? {
        Ok(gate) => return Ok(Ok(gate)),
        Err(closed) => closed,
    };
    let created = fresh.is_empty();
    let refusal = match closed {
        GateClosed::Path(detail) => {
            let object_path_esc = crate::egress::escape_field(&d.object_path);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "warning: dropped bound object.set create of '{}' ({detail})",
                object_path_esc
            );
            InvokeError::BadRequest(detail)
        }
        GateClosed::Admission(refusal) => {
            // ADR-0100 D10: `d.object_path` is the CALLER's written
            // path (directly, or via a guest-composed route)
            // -- can carry a raw newline, and it appears
            // TWICE here: once quoted, and again inside
            // `check_creation_gate`'s own error text -- whose
            // ANCHOR branch also names the (different,
            // ancestor) governing prefix, which `d.object_path`
            // never names, so a targeted replace of just that
            // one value can never scrub it. The refusal text
            // names no principal, so the line carries the
            // denied principal as its own field.
            // Escape the WHOLE rendered `e` once instead
            // (`escape_for_audit`) -- this is a NEW, local
            // copy of the text for THIS printed line only;
            // the error VALUE itself is untouched, so its
            // `Display` still reaches the synchronous PUT
            // path's live HTTP 403 `detail` byte-identically.
            let object_path_esc = crate::egress::escape_field(&d.object_path);
            let e = crate::egress::escape_for_audit(&refusal.to_string()).into_owned();
            let who = crate::egress::escape_field(principal.label());
            if created {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_WASM,
                    "warning: dropped bound object.set create of '{}' (governed-tree admission denied: {e}) principal='{who}'",
                    object_path_esc
                );
            } else {
                // a stored object, not a first write.
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_WASM,
                    "warning: dropped bound object.set write to '{}' (governed-tree admission denied: {e}) principal='{who}'",
                    object_path_esc
                );
            }
            refusal
        }
        GateClosed::Vetoed => {
            for name in sorted_names(&d.wrote_instance) {
                if !d.instance_attrs.contains_key(name) && !fresh.contains_key(name) {
                    continue;
                }
                let declared = ctx.registry.resolve_property(&d.object_path, name).is_some();
                // ADR-0100 D10: `name` shadowed in place.
                let name = crate::egress::escape_field(name);
                let object_path_esc = crate::egress::escape_field(&d.object_path);
                if !declared {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: dropped a racing undeclared write to '{name}' on '{}' (object became write-protected mid-invocation)",
                        object_path_esc
                    );
                } else {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: dropped a racing declared write to '{name}' on '{}' (object became write-protected or changed owner mid-invocation)",
                        object_path_esc
                    );
                }
            }
            InvokeError::Forbidden(format!("may not write '{}'", d.object_path))
        }
    };
    Ok(Err(refusal))
}

/// The object row to store, and what its storing records.
struct InstanceRow {
    row: crate::store::Attrs,
    created: bool,
    announce: bool,
    took_blob: bool,
}

/// The instance part of a commit that its gates and rules admitted: everything short of the write. `None`: nothing is
/// stored, and the body runs again with more held (ADR-0209).
fn stage_instance(
    ctx: &ExecCtx,
    d: &ObjData,
    principal: &Principal,
    hold: &mut GovernorHold<'_>,
    anchor: Option<&str>,
    missing: &[String],
    mut fresh: crate::store::Attrs,
) -> std::result::Result<Option<InstanceRow>, InvokeError> {
    let created = fresh.is_empty();
    if created {
        // ADR-0094: `recheck_write_targets` has refused a verb's write under the prefix; this only backs it.
        if let Some(e) =
            crate::egress::connector_birth_refusal(ctx.egress_connector_prefix.as_deref(), &d.object_path, true, None)
        {
            let object_path_esc = crate::egress::escape_field(&d.object_path);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "warning: dropped bound object.set create of '{}' ({}: it must be born governed)",
                object_path_esc,
                e.code
            );
            return Err(InvokeError::Refused { code: e.code.to_string(), detail: e.detail });
        }
        // A verb writes no `$policy`, so every create falls under what is above it (ADR-0209).
        let governor = match anchor {
            Some(anchor) => Some(anchor.to_string()),
            None => ctx.exposing_folder(&d.object_path, principal.label() == "anonymous")?,
        };
        if !hold.admit(&d.object_path, governor.as_deref(), missing, false, principal)? {
            return Ok(None);
        }
        // The ancestor-creation guard, the race backstop for the call-time check.
        if let Err(e) = ctx.admit_creation(
            &d.object_path,
            principal,
            true,
            crate::ancestry_guard::CreateOrigin::VerbFrame,
            "commit",
        ) {
            // A probe past its deadline refuses fail closed too, and keeps its `timeout` code.
            if !matches!(e, InvokeError::Timeout) {
                log_ancestry_discard(&d.object_path);
            }
            return Err(e);
        }
    }
    let mut written = sorted_names(&d.wrote_instance);
    // ADR-0127 D5: a removal of a property that is not stored is no effect.
    written.retain(|n| d.instance_attrs.contains_key(*n) || fresh.contains_key(*n));
    let admitted: Vec<(String, Option<serde_json::Value>)> =
        written.into_iter().map(|n| (n.clone(), d.instance_attrs.get(n).cloned())).collect();
    let announce = data::change_announces(admitted.iter().all(|(n, v)| v.is_none() && data::is_blob_ref_key(n)));
    let took_blob = fresh.contains_key("$blob") && admitted.iter().any(|(n, v)| n == "$blob" && v.is_none());
    let read_props = crate::replay_floor::ReadProps::of(&fresh);
    for (n, v) in admitted {
        match v {
            Some(v) => {
                fresh.insert(n, v);
            }
            None => {
                fresh.remove(&n);
            }
        }
    }
    // ADR-0111 D1: a bound `set` that CREATES the object
    // records the frame's principal as owner, exactly as a foreign
    // `set-at` does; a write to an existing ownerless object never does.
    if created {
        fresh.entry("$owner".to_string()).or_insert_with(|| principal.label().to_string().into());
    }
    // ADR-0158 D11: a change to a property the object's own `prop:` read matcher names moves its
    // replay floor, in this same write.
    if read_props.changed_in(&fresh) {
        ctx.stamp_prop_replay_floor(&d.object_path, &mut fresh)?;
    }
    // the per-object size caps, on the merged result
    // (including the stamped `$owner`), checked before anything is
    // written; over the caps nothing is stored and no hook fires.
    if let Err(e) = data::check_object_size(&fresh) {
        let object_path_esc = crate::egress::escape_field(&d.object_path);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "warning: dropped bound object.set write to '{}' (it exceeds the per-object size limits: {e})",
            object_path_esc
        );
        return Err(refused_at_commit(e));
    }
    // ADR-0109 D10: the buffered `object.set` commit is a mutation of
    // the bound object; stamped into the map that is written.
    crate::provenance::stamp(
        &mut fresh,
        principal.subject.as_deref(),
        crate::delegation::request_actor().as_deref(),
        created,
    );
    Ok(Some(InstanceRow { row: fresh, created, announce, took_blob }))
}

/// The shared record with a commit's writes put on `fresh`, or `None` where they change nothing. A record over its
/// size limits is refused.
fn merge_shared(
    key: &str,
    written: &HashSet<String>,
    src: &crate::store::Attrs,
    mut fresh: crate::store::Attrs,
) -> std::result::Result<Option<crate::store::Attrs>, InvokeError> {
    // A name written but absent from `src` is a buffered removal (ADR-0127 D5).
    let mut changed = false;
    for name in written {
        match src.get(name) {
            Some(v) => {
                fresh.insert(name.clone(), v.clone());
                changed = true;
            }
            None => changed |= fresh.remove(name).is_some(),
        }
    }
    // A commit that changed nothing stores nothing (ADR-0127 D5).
    if !changed {
        return Ok(None);
    }
    // the per-object size caps on the merged result, as the
    // bound arm does.
    if let Err(e) = data::check_object_size(&fresh) {
        let key_esc = crate::egress::escape_field(key);
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "warning: dropped object.set write to '{key_esc}' (it exceeds the per-object size limits: {e})"
        );
        return Err(refused_at_commit(e));
    }
    Ok(Some(fresh))
}

/// Writes a commit's object row and shared record in one store call, so that a reader sees both as they were or both
/// as written, then records what the object's change brings. A failed call records nothing.
fn store_parts(
    ctx: &ExecCtx,
    d: &ObjData,
    principal: &Principal,
    instance: Option<InstanceRow>,
    shared: Option<(&str, crate::store::Attrs)>,
    instance_change: &mut Option<bool>,
) -> std::result::Result<(), InvokeError> {
    let mut rows = Vec::with_capacity(2);
    let object_row = instance.map(|i| {
        rows.push((d.object_path.clone(), i.row));
        (i.created, i.announce, i.took_blob)
    });
    rows.extend(shared.map(|(key, attrs)| (key.to_string(), attrs)));
    let Some((first_key, first)) = rows.first() else {
        return Ok(());
    };
    // ADR-0100 D4: `restact.store.op` (`op="put"`) around the buffered `object.set` best-effort commit (the
    // non-atomic-invocation default path), a CHILD of `restact.invoke`.
    let op_span = crate::telemetry::facade::store_op_span(ctx.store.backend_tag(), "put");
    let _op_entered = op_span.enter();
    let op_start = std::time::Instant::now();
    let put_result = match rows.len() {
        1 => ctx.store.put_attrs(first_key, first),
        _ => ctx.store.put_attrs_batch(&rows),
    };
    crate::telemetry::facade::record_store_op_duration(
        ctx.store.backend_tag(),
        "put",
        put_result.is_ok(),
        op_start.elapsed().as_secs_f64(),
    );
    if let Err(e) = put_result {
        // A call that held the object row answers and logs as that row's write.
        if object_row.is_none() {
            let failed = commit_fault("write", &e);
            // ADR-0100 D10: the key holds a deployer's route pattern, which can hold a raw newline.
            let key = first_key.as_str();
            let key = crate::egress::escape_field(key);
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
                "warning: object-data persist failed for '{key}': {e}"
            );
            return Err(failed);
        }
        // ADR-0100 D10: `d.object_path`.
        let object_path_esc = crate::egress::escape_field(&d.object_path);
        if let Some(r) = crate::store::object_quota_refusal(&e) {
            // The store's check is the authoritative one: a write that landed since the
            // call-time check discards the invocation, like an ancestor-claim at commit.
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                "warning: dropped bound object write of '{}' ({} quota reached)",
                object_path_esc,
                r.dimension
            );
            return Err(InvokeError::Quota(crate::quota::QuotaHit::from_refusal(r)));
        }
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_GUEST_WASM,
            "warning: object-data persist failed for '{}': {e}",
            object_path_esc
        );
        return Err(commit_fault("write", &e));
    }
    // The object row, where there is one, is the first of the call.
    if let Some((created, announce, took_blob)) = object_row {
        mark_object(&d.object_path, true);
        let hold = d.blob_holds.get(&d.object_path);
        let landed = hold.filter(|h| first.str_of("$blob") == Some(h.2.as_str()));
        if landed.is_some() || took_blob {
            mark_blob(ctx, &d.object_path, row_cost(first), landed);
        }
        if announce {
            publish_write_event(ctx, &d.object_path, created, principal.subject.as_deref());
            *instance_change = Some(created);
        }
    }
    Ok(())
}

/// The failure a store fault at commit answers (restact#947): the call must not report success, whether
/// the write did not happen or its outcome is unknown. The one place the status is chosen (`unavailable`, 503).
fn commit_store_failure() -> InvokeError {
    InvokeError::Unavailable("the object store failed while committing the invocation's writes".into())
}

/// A commit-time store fault with its error in hand: the same fixed `503` message as the data
/// plane's (`data::store_fault`), including the objects.log-damage wording. The commit logs its
/// own record, so this adds none.
fn commit_fault(op: &str, e: &std::io::Error) -> InvokeError {
    data::store_fault_answer(op, e)
}

fn lock_error_text(e: &InvokeError) -> String {
    match e {
        InvokeError::Trap(m) | InvokeError::Unavailable(m) => m.clone(),
        other => format!("{other:?}"),
    }
}

/// `Coordinator::with_locks_shared` for a commit. A lock the coordinator could not take (a
/// PostgreSQL outage, a failed lock file) never runs `body`; that failure is a store failure at
/// commit, not success, whatever error type the coordinator reports it as.
fn commit_locked(
    ctx: &ExecCtx,
    keys: &[&str],
    shared: &[&str],
    body: &mut dyn FnMut() -> std::result::Result<(), InvokeError>,
) -> std::result::Result<(), InvokeError> {
    let mut entered = false;
    let r = ctx.coordinator.with_locks_shared(keys, shared, &mut || {
        entered = true;
        body()
    });
    match r {
        Err(e) if !entered => Err(lock_failure(&e)),
        other => other,
    }
}

/// A commit whose write locks could not be taken: logged, and a store failure to the caller.
fn lock_failure(e: &InvokeError) -> InvokeError {
    // The coordinator's own error names its failure (a timeout, a refused connection); it carries no caller data.
    tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "warning: object-data commit failed: the write locks could not be taken ({})", lock_error_text(e));
    commit_store_failure()
}

/// [`commit_locked`] for a commit that may newly govern an object (ADR-0209).
fn commit_held(
    ctx: &ExecCtx,
    keys: &[&str],
    body: &mut dyn FnMut(&mut GovernorHold<'_>) -> std::result::Result<(), InvokeError>,
) -> std::result::Result<(), InvokeError> {
    with_governor_hold(keys, &mut |keys, shared, locked| commit_locked(ctx, keys, shared, locked), body)
}

/// The operator log line of a commit the object-count cap discarded.
fn log_object_cap_discard(what: &str, dimension: crate::store::QuotaDimension) {
    let what = crate::egress::escape_field(what);
    let var = dimension.env_var();
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "warning: {dimension} quota discarded the invocation's writes: {what} would carry an owner past {var}"
    );
}

/// The operator log line of a commit the ancestor-creation guard discarded.
fn log_ancestry_discard(path: &str) {
    let path = crate::egress::escape_field(path);
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_ANCESTRY,
        "warning: ancestry guard discarded the invocation's writes: creating '{path}' would sit above objects another principal owns"
    );
}

/// An atomic commit that would leave an object past its size limits: log it once and refuse
/// the whole write set. Shared by the bound/foreign arm and the `@shared/<def>` arm.
fn atomic_over_caps(key: &str, e: InvokeError) -> InvokeError {
    // ADR-0100 D10: `p.key`.
    let key_esc = crate::egress::escape_field(key);
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        "warning: atomic-invocation commit DISCARDED ('{}' over the size caps: {e})",
        key_esc
    );
    refused_at_commit(e)
}

/// The values a buffered write sets among `written`, and the names it removes: those `values` has none for
/// (ADR-0127 D5).
fn sets_and_removals<'a>(
    written: &[&'a String],
    values: &crate::store::Attrs,
) -> (crate::store::Attrs, Vec<&'a String>) {
    let set = written.iter().filter_map(|n| values.get(*n).map(|v| ((*n).clone(), v.clone()))).collect();
    (set, written.iter().copied().filter(|n| !values.contains_key(*n)).collect())
}

/// The write rules an atomic commit asks of one object's buffered write, on the fresh row `current`: the gate of a
/// creating write, `$policy.write`, each property's own lists and `final`, and the member lists.
fn atomic_write_rules(
    ctx: &ExecCtx,
    op: &str,
    current: &crate::store::Attrs,
    (incoming, removed): (&crate::store::Attrs, &[&String]),
    written: &[&String],
    values: &crate::store::Attrs,
    principal: &Principal,
) -> std::result::Result<CreationGate, InvokeError> {
    // Authority sees each removed name as a member being written.
    // The binary reference (#227) is not a property write: its authority is the
    // object-level write grant `check_object_write` applies to a member-less write.
    let authz: crate::store::Attrs = incoming
        .iter()
        .filter(|(k, _)| !data::is_blob_ref_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .chain(
            removed
                .iter()
                .filter(|n| !data::is_blob_ref_key(n))
                .map(|n| ((*n).clone(), serde_json::Value::from(String::new()))),
        )
        .collect();
    let effective = ctx.write_policy(op, current, principal);
    data::write_stateless_refusal(&ctx.registry, op, &authz)?;
    let gate = ctx.creation_gate_anchor(op, current, principal, incoming.contains_key("$policy"), false)?;
    // An unresolvable policy is a store fault, answered before the grant rules in the JSON core's order and
    // returned as such rather than as a discarded write.
    if !current.is_empty() {
        effective.require_resolved()?;
    }
    data::check_object_write(&ctx.registry, op, principal, current, &authz, &effective, data::WriteFlags::default())?;
    // ADR-0042: judged again on the fresh row. A `final` or size refusal is the caller's answer and stays.
    member_list::check_all(current, written.iter().copied(), values)?;
    Ok(gate)
}

/// The atomic-invocation commit (ADR-0046): ALL of one invocation's buffered
/// writes — bound instance, bound shared, and every foreign `set-at` target —
/// commit together. Deadlock-free: every touched storage key's lock is acquired
/// in SORTED order (the snapshot loader's pattern), then each key is reloaded
/// fresh and the FULL write-authorization core re-runs against it; **any
/// commit-time refusal — or any reload failure — discards the ENTIRE set**
/// (all-or-nothing, foreign writes included). A declared property's refusal, an ancestor claim, a
/// quota, a store fault and a timeout return at once; a redeclaration once every record is judged; then the first
/// refusal by an object itself, which [`refused_at_commit`] words. Then every
/// per-key write is applied. A store failure at commit (reload, batch write or lock) returns
/// `Unavailable`. ADR-0013's levels are *observable* guarantees: on PostgreSQL the batch is one
/// transaction, and FsStore puts the rows back when a write fails (ADR-0184); a crash mid-batch
/// can still leave part of the set on FsStore (no journal; recorded in ADR-0046). Lifecycle
/// reactions fire per changed OBJECT after all locks are released.
fn persist_atomic(ctx: &ExecCtx, d: &ObjData, principal: &Principal) -> std::result::Result<(), InvokeError> {
    /// One key's candidate row; `effective` is whether it is written, `announce` whether its change is published,
    /// `blob_removed` whether the write took a stored binary value away.
    struct Staged {
        merged: crate::store::Attrs,
        created: bool,
        effective: bool,
        announce: bool,
        blob_removed: bool,
    }
    struct Pending<'a> {
        key: String,
        written: &'a HashSet<String>,
        src: &'a crate::store::Attrs,
        /// `Some(path)` for an OBJECT write (re-validate + lifecycle hooks);
        /// `None` for the component-private `@shared` state (checked at buffer
        /// time; the object gates don't apply).
        object_path: Option<&'a str>,
        /// The removal mark of the copy the write was made on.
        since: &'a crate::registry::TrailMark,
    }
    let own = SharedRecord::of(&d.def_path);
    let mut pending: Vec<Pending> = Vec::new();
    if !d.wrote_instance.is_empty() {
        pending.push(Pending {
            key: d.object_path.clone(),
            written: &d.wrote_instance,
            src: &d.instance_attrs,
            object_path: Some(&d.object_path),
            since: &d.trail,
        });
    }
    if !d.wrote_shared.is_empty() {
        pending.push(Pending {
            key: own.row.clone(),
            written: &d.wrote_shared,
            src: &d.shared_attrs,
            object_path: None,
            since: &d.trail,
        });
    }
    for (path, buf) in &d.foreign {
        if !buf.wrote.is_empty() {
            let (written, src, since) = (&buf.wrote, &buf.attrs, &buf.trail);
            pending.push(Pending { key: path.clone(), written, src, object_path: Some(path), since });
        }
    }
    // The paths this frame deleted. One it was itself creating cancels with the create and has nothing to delete.
    let mut doomed: Vec<&str> = Vec::new();
    if d.deleted && !d.pending_create {
        doomed.push(&d.object_path);
    }
    doomed.extend(d.foreign.iter().filter(|(_, b)| b.deleted && !b.pending_create).map(|(p, _)| p.as_str()));
    doomed.sort_unstable();
    let updated: Vec<&str> = d.updated.iter().map(String::as_str).collect();
    if pending.is_empty() && doomed.is_empty() && updated.is_empty() {
        return Ok(());
    }
    pending.sort_by(|a, b| a.key.cmp(&b.key));
    // What the commit reads or writes beyond its write set to judge it: the bound object for its shared values,
    // and the shared record each name's rule now keeps its value in.
    let judged_object = (!d.wrote_shared.is_empty()).then_some(d.object_path.as_str());
    let mut shared: Vec<SharedRecord> = Vec::new();
    if !d.wrote_shared.is_empty() {
        shared.push(SharedRecord::of(&d.def_path));
    }
    for p in &pending {
        add_rule_records(ctx, p.object_path.unwrap_or(&d.object_path), p.written, &mut shared);
    }
    let mut judged: Vec<&str> = judged_object.into_iter().chain(shared.iter().map(|s| s.row.as_str())).collect();
    judged.sort_unstable();
    judged.dedup();
    let delete_mode = ctx.verb_delete_mode();
    // The shared state a delete clears is under its object's one shared lock.
    let cleared_locks: Vec<String> =
        doomed.iter().filter(|_| delete_mode.cascades()).map(|p| crate::registry::shared_lock_key(p)).collect();
    // A shared row is locked by its anchor's one key, not by its storage key.
    let mut keys: Vec<&str> = pending
        .iter()
        .filter_map(|p| p.object_path)
        .chain(judged_object)
        .chain(shared.iter().map(|s| s.lock.as_str()))
        .chain(doomed.iter().copied())
        .chain(updated.iter().copied())
        .chain(cleared_locks.iter().map(String::as_str))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    // The write whose refusal is for a caller who may not read its object, whose answer is made once the locks are
    // released.
    let unseen: std::cell::Cell<Option<usize>> = std::cell::Cell::new(None);
    let mut checked: Vec<(&str, data::DeleteChecked)> = Vec::with_capacity(doomed.len());
    // What the commit deletes together: an anchor goes with the objects below it that go in the same set.
    let departing: std::collections::BTreeSet<String> = doomed.iter().map(|p| (*p).to_string()).collect();
    // The whole write set commits under ALL its keys' write locks, held together in
    // sorted order (ADR-0050: per-process today, cross-node `pg_advisory_lock`s on the
    // PostgreSQL backend). `staged` is filled under the locks and read after for the
    // hooks.
    let mut staged: Vec<Staged> = Vec::with_capacity(pending.len());
    let committed = commit_held(ctx, &keys, &mut |hold| {
        // A body that is run again starts from nothing (ADR-0209).
        staged.clear();
        checked.clear();
        // Before every gate below, a re-judged delete and a creation included, and on each run of this body.
        if !updated.is_empty() {
            refuse_gone_updates(&d.updated, &reload_records(ctx, &updated)?)?;
        }
        unseen.set(None);
        // Each object this set creates, with what its creation gate resolved.
        let mut born: Vec<(&str, Option<String>, Vec<String>)> = Vec::new();
        // Phase A — reload + re-validate every key; build the merged candidates. ANY
        // failure returns Err → the locks release and NOTHING is written (Phase B has
        // not run yet): the whole set is discarded (all-or-nothing). Every delete is
        // re-judged first, by the body the data plane's DELETE runs, against the row stored now.
        for path in &doomed {
            match ctx.delete_checks_locked(path, principal, delete_mode, None, &departing) {
                Ok(c) => checked.push((path, c)),
                Err(e) => {
                    return Err(match e {
                        InvokeError::NotFound => commit_time_not_found(),
                        other => other,
                    });
                }
            }
        }
        let reload = |key: &str| {
            ctx.store.get_attrs(key).map_err(|e| {
                // ADR-0100 D10: a key is a caller-chosen object path (bound instance or a foreign
                // `set-at` target) or a deployer's route pattern.
                let key_esc = crate::egress::escape_field(key);
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_WASM,
                    "warning: atomic-invocation commit DISCARDED (reload of '{}' failed: {e})",
                    key_esc
                );
                commit_fault("read", &e)
            })
        };
        let mut records: BTreeMap<&str, crate::store::Attrs> = BTreeMap::new();
        for &key in &judged {
            records.insert(key, reload(key)?);
        }
        // A value the rule admits but now keeps in the other record; answered once every name is decided.
        let mut moved = false;
        // The first write its object refuses, and its place in `pending` where the caller may not read that object. It
        // answers only when no property, redeclaration or changed shared value does.
        let mut refused: Option<(InvokeError, Option<usize>)> = None;
        for (at, p) in pending.iter().enumerate() {
            let fresh = reload(&p.key)?;
            // The names this record's own gates decide. A shared value, and one the rule now keeps in shared
            // state, is judged here by its rule alone.
            let mut written: Vec<&String> = Vec::with_capacity(p.written.len());
            let naming = std::cell::OnceCell::new();
            for name in sorted_names(p.written) {
                let path = p.object_path.unwrap_or(&d.object_path);
                // This read picks the record's gates and the refusal the caller gets; the object gates resolve the name
                // again.
                let rule = ctx.registry.resolve_property(path, name);
                if p.object_path.is_some() && !rule.as_ref().is_some_and(PropertyRule::is_shared) {
                    written.push(name);
                    continue;
                }
                let row = match p.object_path {
                    Some(_) => Some(&fresh),
                    None => records.get(path),
                };
                let empty = crate::store::Attrs::new();
                let (value, named) = (p.src.get(name), (name.as_str(), rule.as_ref()));
                let row = (row.unwrap_or(&empty), &naming);
                moved |= judge_at_commit(principal, path, named, value, &p.key, row, &records)?;
                if p.object_path.is_none() {
                    written.push(name);
                }
            }
            let created = fresh.is_empty();
            let read_props = crate::replay_floor::ReadProps::of(&fresh);
            let mut merged = fresh;
            let (incoming, removed) = sets_and_removals(&written, p.src);
            // A written name with no buffered value is a removal (ADR-0127 D5). A key whose
            // write set holds no set and no removal of a stored property has no effect: it
            // is not stored, stamped or hooked, and no gate runs for it.
            if incoming.is_empty() && !removed.iter().any(|n| merged.contains_key(*n)) {
                staged.push(Staged { merged, created, effective: false, announce: false, blob_removed: false });
                continue;
            }
            let blob_removed = merged.contains_key("$blob") && removed.iter().any(|n| n.as_str() == "$blob");
            let announce = data::change_announces(
                incoming.is_empty()
                    && removed.iter().filter(|n| merged.contains_key(n.as_str())).all(|n| data::is_blob_ref_key(n)),
            );
            if let Some(op) = p.object_path {
                // Refused at the call, so only an object deleted since the call gets here.
                if let Some(detail) = created.then(|| new_object_path_refusal(op)).flatten() {
                    let key_esc = crate::egress::escape_field(&p.key);
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: atomic-invocation commit DISCARDED (creating '{}': {detail})",
                        key_esc
                    );
                    refused.get_or_insert((refused_at_commit(InvokeError::BadRequest(detail)), None));
                    continue;
                }
                // Creation-admission for a governed tree (ADR-0062 rule 5, extended
                // by ADR-0085): a verb's foreign first write under a marked anchor
                // needs the anchor to admit the runs-as-caller (`creation_gate_anchor`);
                // with no anchor and the ADR-0085 gate on, a verb can never self-
                // anchor (verbs never write `$policy`, set-at rejects reserved
                // names) so `incoming.contains_key("$policy")` is always false
                // here — the create refuses, same as the effective-policy check
                // there always sees `policy_write_authorized=false`. `merged`
                // at this point is still the pre-fold reload (`incoming` is not
                // merged in until after this check succeeds), so it is exactly the
                // `current`/pre-write attrs `check_creation_gate` expects.
                let (mut anchor, mut missing) = (None, Vec::new());
                if let Err(e) = atomic_write_rules(ctx, op, &merged, (&incoming, &removed), &written, p.src, principal)
                    .map(|gate| (anchor, missing) = gate)
                    // ADR-0094: `recheck_write_targets` has refused a verb's write under the prefix; this only backs it.
                    .and_then(|()| {
                        match crate::egress::connector_birth_refusal(
                            ctx.egress_connector_prefix.as_deref(),
                            op,
                            created,
                            incoming.str_of("$policy"),
                        ) {
                            Some(e) => Err(InvokeError::Refused { code: e.code.to_string(), detail: e.detail }),
                            None => Ok(()),
                        }
                    })
                    // The ancestor-creation guard, the race backstop for the call-time check.
                    .and_then(|()| {
                        ctx.admit_creation(
                            op,
                            principal,
                            created,
                            crate::ancestry_guard::CreateOrigin::VerbFrame,
                            "commit",
                        )
                    })
                {
                    // A declared property's refusal is the caller's answer.
                    if e.is_property_rule_refusal() {
                        return Err(e);
                    }
                    if matches!(&e, InvokeError::Refused { code, .. } if code == crate::ancestry_guard::CLAIM_CODE) {
                        log_ancestry_discard(&p.key);
                        return Err(e);
                    }
                    if matches!(&e, InvokeError::Quota(_)) {
                        log_object_cap_discard(&format!("creating {}", p.key), crate::store::QuotaDimension::Objects);
                        return Err(e);
                    }
                    let creates = !incoming.is_empty() && !d.updated.contains(&p.key);
                    let hidden = refused_unseen(ctx, op, &merged, principal, &e, creates);
                    if matches!(&e, InvokeError::Unavailable(_) | InvokeError::Timeout) && !hidden {
                        return Err(e);
                    }
                    // A name made shared since this commit resolved it is refused as a shared write above: that
                    // is a redeclaration, not the object's refusal.
                    if matches!(&e, InvokeError::Forbidden(_))
                        && written.iter().any(|n| ctx.registry.resolve_property(op, n).is_some_and(|r| r.is_shared()))
                    {
                        moved = true;
                        continue;
                    }
                    // ADR-0100 D10: `p.key` echoes TWICE here (once quoted, once
                    // inside `e`'s own Display), but `e` can ALSO be
                    // `check_object_write`'s error, which can carry a
                    // guest's own foreign `setAt` property name -- neither
                    // of those is `p.key`, so a targeted replace of only
                    // `p.key` can never scrub them. Escape the WHOLE
                    // rendered `e` once instead (`escape_for_audit`) -- a
                    // NEW, local copy for THIS printed line only; the error
                    // VALUE itself is untouched, so its `Display` still
                    // reaches a live HTTP 403 `detail` byte-identically.
                    let key_esc = crate::egress::escape_field(&p.key);
                    let refusal = e;
                    let e = crate::egress::escape_for_audit(&refusal.to_string()).into_owned();
                    let who = crate::egress::escape_field(principal.label());
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: atomic-invocation commit DISCARDED ('{}' became inadmissible under the lock: {e}) principal='{who}'",
                        key_esc
                    );
                    if refused.is_none() {
                        refused = Some((refused_at_commit(refusal), hidden.then_some(at)));
                    }
                    continue;
                }
                for (n, v) in incoming {
                    merged.insert(n, v);
                }
                for n in &removed {
                    merged.remove(*n);
                }
                if created {
                    merged.entry("$owner".to_string()).or_insert_with(|| principal.label().to_string().into());
                    born.push((op, anchor, missing));
                }
                // After the record's gates: a value whose declaration was removed refuses the set.
                let values = written.iter().copied().filter(|n| p.src.contains_key(*n));
                moved |= gone_value(ctx, op, values, p.since);
                if let Err(e) = data::check_object_size(&merged) {
                    refused.get_or_insert((atomic_over_caps(&p.key, e), None));
                    continue;
                }
                // ADR-0158 D11: a changed `prop:` read property moves the replay floor, in the same batch.
                if read_props.changed_in(&merged) {
                    ctx.stamp_prop_replay_floor(op, &mut merged)?;
                }
                // ADR-0109 D10: committed with the batch below, in the same map.
                crate::provenance::stamp(
                    &mut merged,
                    principal.subject.as_deref(),
                    crate::delegation::request_actor().as_deref(),
                    created,
                );
            } else {
                for (n, v) in incoming {
                    merged.insert(n, v);
                }
                for n in &removed {
                    merged.remove(*n);
                }
                // restact#450: the component-private `@shared/<def>` state is
                // size-capped like every other object.
                if let Err(e) = data::check_object_size(&merged) {
                    refused.get_or_insert((atomic_over_caps(&p.key, e), None));
                    continue;
                }
            }
            staged.push(Staged { merged, created, effective: true, announce, blob_removed });
        }
        // A property refusal has returned by now; then a redeclaration or a removal, a shared value without a
        // definition, the changed shared value, an object's own refusal.
        if moved {
            return Err(redeclared());
        }
        refuse_undeclared_shared(ctx, d)?;
        d.refuse_changed_shared(records.get(own.row.as_str()))?;
        if let Some((e, hidden)) = refused.take() {
            unseen.set(hidden);
            return Err(e);
        }
        // An anchor that goes with the set must not leave a child this same set creates below it (ADR-0199 D2).
        let created: std::collections::BTreeSet<String> = pending
            .iter()
            .zip(&staged)
            .filter(|(_, s)| s.created && s.effective)
            .filter_map(|(p, _)| p.object_path.map(str::to_string))
            .collect();
        for (path, guard) in checked.iter().filter_map(|(p, c)| c.guard().map(|g| (p, g))) {
            ctx.refuse_delete_over_creates(guard, path, principal, &created, &departing)?;
        }
        // Every key, the deletes' too, is asked for at once, so one second pass holds them all (ADR-0209). A verb
        // writes no `$policy`, so every create falls under what is above it and none is a marked birth. A pass that
        // stops here has recorded no boundary or tombstone, removed no verb and stored nothing.
        let mut held = true;
        for (op, anchor, missing) in &born {
            let governor = match anchor {
                Some(anchor) => Some(anchor.clone()),
                None => ctx.exposing_folder(op, principal.label() == "anonymous")?,
            };
            held &= hold.admit(op, governor.as_deref(), missing, false, principal)?;
        }
        for (path, c) in &checked {
            held &= ctx.admit_delete(hold, path, c, principal)?;
        }
        if !held {
            return Ok(());
        }
        // Listed before any boundary or tombstone, so a failed listing leaves nothing behind.
        let mut cleared: Vec<String> = Vec::new();
        for (path, c) in &checked {
            cleared.extend(ctx.cleared_shared_keys(delete_mode, path, c)?);
        }
        // Every put is admitted, so each delete's boundary is recorded and its tombstone written before the batch
        // (restact#983). A batch that then fails leaves them behind: the boundary also sends a live `onDelete` to
        // the object's readers (limited by its read set; a tombstone fails closed), and both withhold earlier history.
        for (path, c) in &checked {
            // No cascade here: a verb's delete is refused while a verb is anchored at the object (ADR-0199 D6).
            ctx.delete_prepare_locked(path, principal, c)?;
        }
        // Phase B — commit the WHOLE write set as one unit (ADR-0050, ADR-0184): the store
        // puts every row back on any error the call returns, and a cross-node reader never
        // sees a torn subset. Only PostgreSQL (one transaction) is also atomic across a crash.
        // The keys' write locks are held for the whole body, so no other writer interleaves.
        let batch: Vec<(String, crate::store::Attrs)> = pending
            .iter()
            .zip(&staged)
            .filter(|(_, s)| s.effective)
            .map(|(p, s)| (p.key.clone(), s.merged.clone()))
            .collect();
        // Shared state goes before the objects. State this frame wrote along with a delete stays, as where the write
        // follows the delete.
        let mut deletes: Vec<String> =
            cleared.into_iter().filter(|k| !batch.iter().any(|(written, _)| written == k)).collect();
        deletes.extend(checked.iter().map(|(p, _)| (*p).to_string()));
        // ADR-0100 D4: `restact.store.op` (`op="put"`) around the buffered
        // `object.set`/`set-at` commit — the atomic-invocation write path
        // (ADR-0046), distinct from `write_object_props_held`'s single-object write
        // (the data plane and `object.set-at-if`'s CAS retry loop). A no-op when
        // nothing was staged (`batch` empty): no span for a commit with no writes.
        // An isolation worker asks its parent first, so the kill deadline cannot land inside the write within the
        // cap (ADR-0185); a refusal or a dead channel discards the set, nothing written. A no-op elsewhere.
        let writes_anything = !batch.is_empty() || !deletes.is_empty();
        if writes_anything {
            if let Err(e) = crate::frames::request_commit() {
                tracing::warn!(target: crate::telemetry::facade::TARGET_WASM, "warning: atomic-invocation commit DISCARDED (the parent gave no leave to write: {e})");
                return Err(commit_fault("write", &std::io::Error::other(e.to_string())));
            }
        }
        let batch_start = std::time::Instant::now();
        let _op_span_entered = if writes_anything {
            let span = crate::telemetry::facade::store_op_span(ctx.store.backend_tag(), "put");
            Some(span.entered())
        } else {
            None
        };
        let batch_result = if deletes.is_empty() {
            ctx.store.put_attrs_batch(&batch)
        } else {
            ctx.store.put_delete_batch(&batch, &deletes)
        };
        if writes_anything {
            crate::telemetry::facade::record_store_op_duration(
                ctx.store.backend_tag(),
                "put",
                batch_result.is_ok(),
                batch_start.elapsed().as_secs_f64(),
            );
        }
        if let Err(e) = batch_result {
            // Propagate the failure so `committed` reflects REAL persistence: on PG the
            // batch is one transaction, so a failure rolled the whole set back and the
            // lifecycle hooks below must NOT fire for a write that isn't there.
            // The store's count check is the authoritative one: a creation past the cap discards the
            // whole set, and the invocation answers as the ancestor-claim refusal does.
            if let Some(r) = crate::store::object_quota_refusal(&e) {
                log_object_cap_discard("the invocation's writes", r.dimension);
                return Err(InvokeError::Quota(crate::quota::QuotaHit::from_refusal(r)));
            }
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
                "warning: atomic-invocation persist failed: {e}"
            );
            // A fault raised before any write, or a batch the store put back whole (ADR-0184), is a known
            // failure. Any other fault (a rollback that failed, a PostgreSQL commit whose answer was lost)
            // leaves the outcome unknown, so an edge keeps its claim (ADR-0161 D21).
            if !crate::store::is_object_index_fault(&e)
                && !crate::store::is_blob_gone_fault(&e)
                && !crate::store::is_batch_rolled_back(&e)
            {
                crate::request::mark_unknown_outcome();
            }
            return Err(commit_fault("write", &e));
        }
        // The whole set is marked before the first hook runs, which must see all of it stored.
        for (p, s) in pending.iter().zip(&staged) {
            if let (Some(op), true) = (p.object_path, s.effective) {
                mark_object(op, true);
                let hold = d.blob_holds.get(op);
                let landed = hold.filter(|h| s.merged.str_of("$blob") == Some(h.2.as_str()));
                if landed.is_some() || s.blob_removed {
                    mark_blob(ctx, op, row_cost(&s.merged), landed);
                }
            }
        }
        for (path, _) in &checked {
            mark_object(path, false);
            mark_blob(ctx, path, RowCharge::default(), None);
        }
        // The events are recorded under the sorted locks, with the set (ADR-0156).
        for (p, s) in pending.iter().zip(&staged) {
            if let (Some(op), true) = (p.object_path, s.effective && s.announce) {
                publish_write_event(ctx, op, s.created, principal.subject.as_deref());
            }
        }
        Ok(())
    });
    if let Some(p) = unseen.get().map(|at| &pending[at]) {
        return Err(unseen_answer(ctx, principal, &p.key, (p.written, p.src), d.updated.contains(&p.key)));
    }
    // Phase C — the hooks per changed object, locks released (a hook may write via
    // `object.set`/`set-at` and re-enter the lock). Only when the whole set persisted.
    if committed.is_ok() {
        for (p, s) in pending.iter().zip(&staged) {
            if !(s.effective && s.announce) {
                continue;
            }
            if let Some(op) = p.object_path {
                fire_write_hook(ctx, op, s.created, principal);
            }
        }
        // The boundary is recorded; each deleted object's hook fires under registrant authority (ADR-0035/0039).
        for (path, c) in &checked {
            let _key = LoadKeyScope::enter(load_key_of(principal));
            on_object_delete(ctx, path, principal.subject.as_deref(), c.read_set().clone());
        }
    }
    committed
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

/// Committed linear-memory bytes and table elements across ALL of one store's memories and tables.
///
/// A component can hold many core instances, each with a memory and tables of its own, so comparing
/// each against the cap on its own would let one invocation hold N times the verb's `memory_bytes`.
/// Each frame (a compose callee included) has its own store, so the bound is per frame, like fuel's
/// per-frame wall; across a compose tree the total is bounded by depth x cap.
///
/// The tally only ever grows, and `memory_grow_failed` / `table_grow_failed` are deliberately not
/// implemented. wasmtime can call them with no matching `*_growing` approval (an overflowing table64
/// delta, a memory growth the engine refuses before asking), so backing out "the last approved grow" would let a guest
/// drain the tally. Failing closed costs nothing legitimate: pool slots are at least the ceiling, and
/// a memory grow past the guest's own declared maximum is refused in `memory_growing` before it is
/// charged, so an approved grow cannot fail for that reason (ADR-0171 D10).
#[derive(Default)]
struct LimitTally {
    mem: usize,
    tables: usize,
}

/// The most core instances, memories and tables one frame's store may create, on either allocator: one verb
/// can take only this much of the server's pool, and a worker has no pool to hold it back. The wasm runner's
/// `limits.rs` mirrors the numbers.
const STORE_CORE_INSTANCES: usize = 1000;
const STORE_MEMORIES: usize = 256;
const STORE_TABLES: usize = 256;

/// The detail of the `503` for a frame that found no slot in the instance pool.
pub(crate) const POOL_EMPTY_DETAIL: &str =
    "the server's instance pool has no free slot; retry when other verbs have finished";

/// The memories and tables one frame of `pre` takes from the pool, which the component declares.
fn frame_slots(pre: &VerbPre) -> (u32, u32) {
    match pre.instance_pre().component().resources_required() {
        Some(r) => (r.num_memories, r.num_tables),
        // Only a component that imports a core module, which no host interface is.
        None => (STORE_MEMORIES as u32, STORE_TABLES as u32),
    }
}

impl wasmtime::ResourceLimiter for HostState {
    fn instances(&self) -> usize {
        STORE_CORE_INSTANCES
    }
    fn memories(&self) -> usize {
        STORE_MEMORIES
    }
    fn tables(&self) -> usize {
        STORE_TABLES
    }
    fn memory_growing(&mut self, current: usize, desired: usize, maximum: Option<usize>) -> wasmtime::Result<bool> {
        // The engine would refuse this grow anyway and the guest's allocator would then abort, which
        // classifies as a trap, not a memory limit. Refusing it here also keeps it off the tally.
        if maximum.is_some_and(|m| desired > m) {
            self.oom = true;
            return Ok(false);
        }
        // Memories never shrink, so `desired >= current`; the initial allocation arrives with
        // `current == 0`. Saturating so a hostile size cannot wrap the sum.
        let delta = desired.saturating_sub(current);
        if self.tally.mem.saturating_add(delta) > self.max_memory {
            self.oom = true;
            Ok(false)
        } else {
            self.tally.mem += delta;
            Ok(true)
        }
    }
    fn table_growing(&mut self, current: usize, desired: usize, _maximum: Option<usize>) -> wasmtime::Result<bool> {
        // MOD-D2: bound table growth too. A table's elements live in host memory OUTSIDE the
        // linear-memory limiter, so the elements of ALL the store's tables together are held to
        // the table-element cap (the on-demand allocator fallback has no pool cap).
        let delta = desired.saturating_sub(current);
        if self.tally.tables.saturating_add(delta) > self.ctx.wasi_limits.table_elements {
            self.oom = true;
            Ok(false)
        } else {
            self.tally.tables += delta;
            Ok(true)
        }
    }
}

// The `types` interface declares no functions but bindgen still emits an empty
// Host trait.
impl rest_act::plugin::types::Host for HostState {}

// host.log — an ambient capability.
//
// ADR-0100 D6: the MESSAGE goes through the shared audit escaper before it
// can ever reach stderr, so a guest can never forge a second operator-facing
// line via an embedded newline (`escape_for_audit`, promoted to shared use
// here from its original home in `egress.rs`) — it stays on that escaper
// because it is this line's own last, free-form field, with nothing after
// it to shadow. Fix round (review B1): the ROUTE named on the line is ALSO
// escaped and, more importantly, is the HOST-MINTED DEPLOYED PATTERN
// (`route_pattern`), never the caller-supplied concrete route — the
// concrete form let a crafted object id forge a second line (e.g. a fake
// `access …` record) via an embedded newline of its own. Fix round 2
// (review B4/R8): the route is escaped with the STRICTER `escape_field`,
// not `escape_for_audit` — a deployed pattern needs no control byte to
// carry fake `n=`/`reason=` text into the drop marker built from this same
// `route_pattern` (`guest_log.rs`'s `emit_marker`), so the route field must
// be exactly one token, never merely newline-safe. The cap is measured on
// the WHOLE resulting line, prefix included, not just the message. The
// escaped, capped line is then admitted or dropped by the process-wide
// ceiling + per-tenant token bucket (`ctx.guest_log_limiter`), keyed on the
// tree's billing account (the root invoker's label, or the owner's webhook
// account for a delivery, ADR-0161 D20) — unchanged by a `runs_as_owner`
// switch — never on `principal`, which IS reassigned on such a switch (see
// the field doc above). A dropped line is never printed
// here at all; it is only recorded, and reported later (batched, per
// request root) by `guest_log_limiter::flush_drops`.
impl rest_act::plugin::host::Host for HostState {
    fn log(&mut self, level: LogLevel, message: String) {
        // The WIT enum's own names, lowercase, not Rust's `{:?}` form.
        let level = match level {
            LogLevel::Trace => "trace",
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        };
        let tenant = self.call_stack.billing(&self.invoker).quota_key();
        // A line already over the cap unescaped is dropped before it is escaped and built.
        let unescaped = guest_log_line_len(&self.route_pattern, level, &message);
        if self.ctx.guest_log_limiter.drop_oversize(&tenant, &self.route_pattern, unescaped) {
            return;
        }
        let escaped_message = crate::egress::escape_for_audit(&message);
        let escaped_route = crate::egress::escape_field(&self.route_pattern);
        let line = guest_log_line(&escaped_route, level, &escaped_message);
        match self.ctx.guest_log_limiter.admit(&tenant, &self.route_pattern, &line) {
            crate::guest_log::GuestLogAdmit::Admitted => {
                tracing::info!(target: crate::telemetry::facade::TARGET_GUEST, "{line}");
            }
            crate::guest_log::GuestLogAdmit::Dropped => {}
        }
    }

    /// The base URL has no prefix (ADR-0163), so `/act` in every frame, never read from the request (ADR-0204 D4).
    fn api_root(&mut self) -> String {
        "/act".to_string()
    }
}

/// The guest log line `HostState::log` writes.
fn guest_log_line(route: &str, level: &str, message: &str) -> String {
    format!("[guest {route} log {level}] {message}")
}

/// The length of [`guest_log_line`] before escaping, which escaping only grows.
fn guest_log_line_len(route: &str, level: &str, message: &str) -> usize {
    "[guest  log ] ".len() + route.len() + level.len() + message.len()
}

#[cfg(test)]
#[test]
fn guest_log_line_len_is_the_built_line_length() {
    for (route, level, message) in [("docs/{id}:run", "info", "hello"), ("", "error", ""), ("a:b", "warn", "caf\u{e9}")]
    {
        assert_eq!(guest_log_line_len(route, level, message), guest_log_line(route, level, message).len());
    }
}

fn no_subject_refusal() -> InvocationError {
    ie("forbidden", data::NO_SUBJECT_REFUSAL.into())
}

impl HostState {
    /// The value `set-subject` writes and whether it is check-only (the anonymous caller has no subject).
    fn subject_write(&self) -> (serde_json::Value, bool) {
        match &self.principal.subject {
            Some(s) => (serde_json::Value::String(s.clone()), false),
            None => (serde_json::Value::String(String::new()), true),
        }
    }

    /// The grant and purity refusals every object write makes first, so `set`, `set-at` and the consent check
    /// answer alike.
    fn write_refusal(&self) -> std::result::Result<(), InvocationError> {
        self.open_after_refusal()?;
        if !self.effective.data {
            return Err(ie("forbidden", not_granted(&self.verb, "object-data", "object", self.own.data)));
        }
        // Function purity (C2): a `function` may not mutate, so a `GET` tree stays safe and cacheable.
        if self.kind == VerbKind::Function {
            return Err(ie("forbidden-side-effect", format!("function '{}' may not write object data", self.verb)));
        }
        Ok(())
    }

    /// The invocation write scope (ADR-0187), asked of every write BEFORE anything stored at `target` is read.
    fn scope_refusal(&self, target: &str) -> std::result::Result<(), InvocationError> {
        data::write_scope_refusal(self.write_scope.as_deref(), &self.principal, target).map_err(invoke_error_to_ie)
    }

    /// What the path alone refuses, asked of every write of an object before anything stored there is read: the write
    /// scope, then the connector prefix. An event is no object write and asks the scope alone.
    fn target_refusal(&self, target: &str) -> std::result::Result<(), InvocationError> {
        self.scope_refusal(target)?;
        self.ctx.connector_write_check(target).map_err(invoke_error_to_ie)
    }

    /// [`Self::target_refusal`] for a write of `name` on the bound object. A `shared`-scoped member lands on its
    /// definition object (the registry says, no stored state is read), which the scope judges and the connector prefix
    /// does not. An unbound frame has no target: no scope holds it, and only its `shared` names can be written
    /// (ADR-0160 D1).
    fn bound_target_refusal(&self, name: &str) -> std::result::Result<(), InvocationError> {
        let Some(d) = self.data.as_ref() else { return self.scope_refusal("") };
        let unbound = d.object_path.is_empty();
        if !unbound && self.write_scope.is_none() && self.ctx.egress_connector_prefix.is_none() {
            return Ok(());
        }
        let rule = self.ctx.registry.resolve_property(&d.object_path, name);
        match rule.as_ref().and_then(PropertyRule::shared_path) {
            Some(definition) => self.scope_refusal(definition),
            None => {
                self.target_refusal(&d.object_path)?;
                if unbound {
                    return Err(ie("forbidden", "a verb called at the service root has no object to write".into()));
                }
                Ok(())
            }
        }
    }

    /// ADR-0181: storing a real subject needs consent unless this frame is on an owner-rooted chain (the verb's
    /// owner started the work, directly or through `runs_as=owner`); decided from per-frame state only, never from
    /// anything a verb controls. Runs after the refusals above and before any store access.
    fn subject_consent(&self) -> std::result::Result<(), InvocationError> {
        self.write_refusal()?;
        if self.ctx.identity.disclose_real || self.principal.subject.is_none() || self.owner_chain {
            return Ok(());
        }
        // A delegation on the frame is never consent: a delegated snapshot's scopes cannot grant it.
        if self.actor.is_none() && self.principal.scopes.iter().any(|s| s == SUBJECT_CONSENT_SCOPE) {
            return Ok(());
        }
        Err(ie(
            "forbidden",
            "set-subject needs the caller's consent to store their identity: the caller's credential must carry the identity:disclose scope (a delegated credential cannot give it); a verb deployed with runs_as=owner stores its owner's subject instead".into(),
        ))
    }

    /// What a verb in this frame sees for `real` (ADR-0173 D1, D4). A host that neither holds a key nor
    /// discloses reports the fault, so it never turns into a real value or a misleading none.
    fn visible_subject(&self, real: &Option<String>) -> std::result::Result<Option<String>, KeylessFault> {
        let Some(real) = real else { return Ok(None) };
        self.ctx.identity.visible_subject(&self.owner, real).map(Some).ok_or(KeylessFault)
    }

    /// The host's refusal of a read of the originator in this frame (ADR-0084): no grant, else a call step on the
    /// way down that does not pass it on. It ends a guest as a trap, which the guest cannot catch.
    fn invoker_refusal(&self) -> Option<InvokeError> {
        let detail = if !self.invoker_granted {
            INVOKER_NOT_GRANTED_DETAIL
        } else if !self.invoker_known {
            INVOKER_CHAIN_DETAIL
        } else {
            return None;
        };
        Some(InvokeError::Refused { code: "forbidden".to_string(), detail: detail.to_string() })
    }

    /// The originator a verb in this frame sees, once [`Self::invoker_refusal`] has admitted the read; none is an
    /// anonymous originator and nothing else.
    fn visible_invoker(&self) -> std::result::Result<Option<String>, KeylessFault> {
        self.visible_subject(&self.invoker.subject)
    }

    /// A claim a verb in this frame may read: only allow-listed names while pairwise (ADR-0173 D5), since a
    /// claim can name its subject (`sub`, `email`).
    fn visible_claim(&self, name: &str) -> Option<String> {
        let ic = &self.ctx.identity;
        if !ic.disclose_real && !ic.claims.iter().any(|c| c == name) {
            return None;
        }
        self.principal.claims.get(name).cloned()
    }

    /// The actor a verb in this frame reads (ADR-0109 D11): the fixed string `delegated` unless the host
    /// discloses, never a pairwise form, so it needs no key.
    fn visible_actor(&self) -> Option<String> {
        let real = self.actor.as_ref()?;
        Some(if self.ctx.identity.disclose_real { real.clone() } else { "delegated".to_string() })
    }

    fn visible_subject_form(&self) -> rest_act::plugin::identity::SubjectForm {
        use rest_act::plugin::identity::SubjectForm;
        if self.ctx.identity.disclose_real {
            SubjectForm::Real
        } else {
            SubjectForm::Pairwise
        }
    }
}

/// The host holds no identity key and does not disclose (ADR-0173 D3 refuses to boot this way, so it is a fault).
pub(crate) struct KeylessFault;

const KEYLESS_MESSAGE: &str = "the host holds no identity key";

impl KeylessFault {
    fn trap(self) -> wasmtime::Error {
        wasmtime::Error::new(StoreFaultTrap(InvokeError::Internal(KEYLESS_MESSAGE.into())))
    }
}

// identity.*: the ambient view of the runs-as principal. subject/invoker are pairwise over the frame's
// verb owner unless the host discloses, actor() reads `delegated`, and claims are allow-listed (ADR-0173 D4, D5).
// `NativeCtx` answers through the same `visible_*` helpers, so a native verb and a guest cannot drift.
impl rest_act::plugin::identity::Host for HostState {
    fn subject(&mut self) -> wasmtime::Result<Option<String>> {
        self.visible_subject(&self.principal.subject).map_err(KeylessFault::trap)
    }
    fn is_anonymous(&mut self) -> bool {
        self.principal.is_anonymous()
    }
    fn roles(&mut self) -> Vec<String> {
        self.principal.roles.clone()
    }
    fn scopes(&mut self) -> Vec<String> {
        self.principal.scopes.clone()
    }
    fn groups(&mut self) -> Vec<String> {
        self.principal.groups.clone()
    }
    fn claim(&mut self, name: String) -> Option<String> {
        self.visible_claim(&name)
    }
    // invoker() (ADR-0084), the one method here that is not ambient: the frame needs its own grant and a chain
    // that passes the originator on, else the verb ends as a trap, which guest code cannot catch.
    fn invoker(&mut self) -> wasmtime::Result<Option<String>> {
        if let Some(refusal) = self.invoker_refusal() {
            return Err(wasmtime::Error::new(StoreFaultTrap(refusal)));
        }
        self.visible_invoker().map_err(KeylessFault::trap)
    }
    // actor() — ADR-0109 D11, AMBIENT (no deploy grant: its main consumer is a
    // refusal, and a forgotten flag would read `none`, the same answer as "not
    // delegated"). Reads this frame's record (`HostState.actor`, re-scoped per
    // frame by `invoke_core`); never re-derives it.
    fn actor(&mut self) -> Option<String> {
        self.visible_actor()
    }
    fn subject_kind(&mut self) -> rest_act::plugin::identity::SubjectForm {
        self.visible_subject_form()
    }
}

// compose.invoke — gated, budgeted, deny-by-default composition. NOT linked via
// bindgen's `Host` trait: the import is wrapped manually in `build_linker` so the
// trampoline can read the calling frame's live store fuel and debit the shared
// budget at the compose boundary (C3 boundary-debit), then dispatch here.
impl HostState {
    /// `get-bytes`/`get-bytes-at` after the grant and path checks. A script frame reads through
    /// the capped form and gets the tagged `memory-limit` refusal for a value over the cap
    /// (ADR-0126 D2/D3); any other frame reads the whole value.
    fn read_blob(&self, path: &str) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
        if self.path_closed(path) {
            return Ok(None);
        }
        // Read-your-writes (#227): an object this invocation has staged a `set-bytes` for is read
        // through the staged view, under the same read gate. Every other path reads the store.
        let overlay = self.staged_blob_view(path);
        let read = |cap: usize| match &overlay {
            Some(attrs) => self.ctx.object_get_blob_overlay(path, &self.principal, attrs, cap),
            None => self.ctx.object_get_blob_capped(path, &self.principal, cap),
        };
        let capped = match self.script_heap {
            Some(heap) => match read(heap / 4) {
                Ok(v) => Ok(v),
                Err(BlobReadError::Fault(e)) => Err(e),
                Err(BlobReadError::OverCap) => {
                    let detail = format!(
                        "binary value is over the {}-byte read limit for script verbs \
                         (a quarter of the {} MiB script heap); read it from a compiled verb",
                        heap / 4,
                        heap / (1024 * 1024)
                    );
                    self.delegation_refusal.lock_safe().record("memory-limit", &detail);
                    Ok(Some((format!("{}memory-limit\u{1}{detail}", frame::HOST_ERROR_TAG), Vec::new())))
                }
            },
            None => match read(usize::MAX) {
                Ok(v) => Ok(v),
                Err(BlobReadError::Fault(e)) => Err(e),
                // `usize::MAX` is never exceeded; kept total rather than unreachable.
                Err(BlobReadError::OverCap) => Ok(None),
            },
        };
        capped.map_err(|e| wasmtime::Error::new(StoreFaultTrap(e)))
    }

    /// The invocation's view of `path` when it has a `set-bytes` staged for it: the bound object's
    /// overlay, or (at `atomic-invocation`) a foreign buffer's.
    fn staged_blob_view(&self, path: &str) -> Option<crate::store::Attrs> {
        let d = self.data.as_ref()?;
        let (attrs, pending_create) = if d.object_path == path {
            d.wrote_instance.contains("$blob").then_some((&d.instance_attrs, d.pending_create))?
        } else if self.atomic() {
            let b = d.foreign.get(path).filter(|b| b.wrote.contains("$blob"))?;
            (&b.attrs, b.pending_create)
        } else {
            return None;
        };
        let judged = data::as_created(attrs, pending_create.then(|| self.principal.label()));
        Some(judged.into_owned())
    }

    fn compose_invoke_inner(&mut self, verb: String, input: Vec<u8>) -> std::result::Result<Vec<u8>, InvocationError> {
        self.compose_within(verb, input, None)
    }

    /// The one entry of a composed call, plain or within the limits its caller sets for it (ADR-0231).
    fn compose_within(
        &mut self,
        verb: String,
        input: Vec<u8>,
        limits: Option<CallLimits>,
    ) -> std::result::Result<Vec<u8>, InvocationError> {
        self.open_after_refusal()?;
        // Capability attenuation (E-3): this verb may compose only if `compose`
        // is in its EFFECTIVE (attenuated) capability set — even if its code
        // imports compose and the edge is declared.
        if !self.effective.compose {
            return Err(ie("forbidden", not_granted(&self.verb, "compose", "compose", self.own.compose)));
        }
        // The tree's deadline gates a child's start; this frame's own wall can pass first.
        self.refuse_past_wall()?;
        let verb = crate::registry::join_verb_alias(without_leading_slash(&verb)).into_owned();
        // Declared call graph (deny-by-default): an exact route, or a declared
        // `*:<verbName>` pattern admitting any object path (ADR-0043).
        if !call_allowed(&self.allowed_calls, &verb) {
            return Err(ie("not-declared", format!("verb '{}' is not declared to call '{verb}'", self.verb)));
        }
        // An HTTP verb composes functions only (ADR-0161 D7): a callee admitted only by a `*:` pattern could
        // be an action, so it is refused whatever it is.
        let http_frame = self.http.as_ref().is_some_and(|h| h.is_http());
        if http_frame && !self.allowed_calls.contains(&verb) {
            return Err(ie("forbidden-side-effect", http_compose_detail(&verb, "is reached through a '*:' pattern")));
        }
        if limits.is_some_and(|l| (l.fuel, l.wall_ms) == (None, None) || l.fuel == Some(0) || l.wall_ms == Some(0)) {
            return Err(ie("invalid-input", "a limited call needs a fuel or a time limit, each above zero".into()));
        }
        // Fan-out cap for this instance (a composition bound → composition-cycle/508).
        if self.fan_out >= MAX_FANOUT {
            return Err(ie("composition-cycle", format!("max fan-out {MAX_FANOUT} exceeded")));
        }
        self.fan_out += 1;

        // ADR-0100 D4: `restact.invoke` for this composed sub-invocation.
        // NEVER created inside `invoke_core` itself (D4: under process
        // isolation `invoke_core` runs in the worker child, which exports
        // nothing) — this wraps the CALL to it instead, exactly like the
        // request root does at the `Executor::invoke` seam. `depth` is how
        // many frames are already on the shared call stack: the outer frame
        // pushed itself before dispatching into wasm (which is what let this
        // host function run at all), so that length IS the new frame's
        // depth — 1 for a direct child of the root, etc. Resolution mirrors
        // what `invoke_core` is about to do internally; a `None` here (an
        // undeployed or unaddressable target) leaves this composed call unspanned — nothing
        // downstream depends on this span existing, and `invoke_core` will
        // itself return `VerbNotDeployed` or `NotFound`.
        let (vobject_path, vverb) = split_route(&verb);
        let depth = self.call_stack.lock_safe().len() as u32;
        let resolved = resolve_route_def(&self.ctx.registry, vobject_path, vverb).ok();
        // `restact.invoke.duration`/`.fuel` (D5's route view) need the same
        // labels the span above already resolves — captured here so they
        // survive past the span's own borrow, for use after `invoke_core`.
        let hop_caller_kind = crate::telemetry::facade::caller_kind_in_request(&self.principal);
        let metric_labels = resolved.as_ref().map(|(dv, _def_path, route)| {
            (
                route.clone(),
                dv.kind.as_str(),
                crate::telemetry::facade::verb_tier(&dv.source_media_type),
                hop_caller_kind,
            )
        });
        let span = resolved.map(|(dv, _def_path, route)| {
            crate::telemetry::facade::invoke_span(
                // The registry's OWN rendering (`e.verb`),
                // never a re-splice of the caller's `vverb` token.
                &route,
                dv.kind.as_str(),
                // The SAME field
                // `process_exec.rs`'s isolation path uses, not the sha256-presence
                // proxy — `upload_module` always defaults `source_media_type`, so
                // the two fields agreed by construction, but this reads the field
                // the tier is actually ABOUT, on both backends. The predicate
                // itself now lives in `verb_tier` (the facade), not here.
                crate::telemetry::facade::verb_tier(&dv.source_media_type),
                depth,
                hop_caller_kind,
            )
        });
        let _entered = span.as_ref().map(tracing::Span::enter);
        let metric_start = std::time::Instant::now();

        // Runs-as-caller: the composed verb is checked against the SAME caller,
        // and its authority is attenuated by THIS verb's effective set. The caller's
        // kind is threaded so a `function` can never compose an `action` (C2).
        // An exact declared edge decides; with none, a `*:` pattern admitted the call, which is an action
        // call (ADR-0043).
        let edge_kind = if self.allowed_calls.contains(&verb) && !self.action_calls.contains(&verb) {
            VerbKind::Function
        } else {
            VerbKind::Action
        };
        let above = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
        let budget = CallBudget::carve(&self.pool, &self.tree_deadline, limits.unwrap_or_default());
        let own_deadline = budget.deadline.as_ref().map(DeadlineScope::enter);
        let core_result = invoke_core(
            &self.ctx,
            &verb,
            input,
            budget.pool(),
            &self.llm_calls,
            budget.deadline.as_ref().unwrap_or(&self.tree_deadline),
            &self.delegation_refusal,
            &self.call_stack,
            &self.principal,
            &self.invoker,
            &self.actor,
            &self.write_scope,
            CallerCtx {
                caps: self.effective,
                kind: Some(self.kind),
                edge: Some(CallEdge { kind: edge_kind, caller: self.route_pattern.clone() }),
                under_http: http_frame,
                owner_chain: self.owner_chain,
                invoker_known: self.invoker_known,
                lent: self.lent,
                hook_root: false,
                // Only an exact edge was resolved at the caller's write; a `*:` pattern pins no owner.
                pinned_owner: if self.allowed_calls.contains(&verb) {
                    self.call_owners.get(&verb).cloned()
                } else {
                    None
                },
            },
        );
        drop(own_deadline);
        drop(above);
        let met = core_result.as_ref().err().and_then(|e| budget.met(e, self.ctx.tick_ms));
        drop(budget);
        let outcome = crate::telemetry::facade::invoke_outcome(&core_result);
        if let Some(span) = &span {
            crate::telemetry::facade::record_invoke_outcome(span, outcome);
        }
        if let Some((route, kind, tier, caller_kind)) = &metric_labels {
            crate::telemetry::facade::record_invoke_duration_metric(
                route,
                kind,
                tier,
                outcome,
                caller_kind,
                metric_start.elapsed().as_secs_f64(),
            );
        }
        if let Some(limit) = met {
            self.failed_children.met_limit(limit);
            return Err(ie(CALL_LIMIT_CODE, limit.detail().into()));
        }
        match core_result {
            Ok(bytes) => Ok(bytes),
            Err(InvokeError::VerbFailed(failure)) => {
                let error = ie(failure.code(), failure.detail().to_string());
                self.failed_children.keep(failure);
                Err(error)
            }
            Err(e) => Err(invoke_error_to_ie(e)),
        }
    }
}

impl HostState {
    /// Reads the `@shared/<def>` record of a frame that started when no rule kept a value there. `true` if it did,
    /// so what was decided without the record is decided again.
    fn load_shared_late(&mut self) -> std::result::Result<bool, InvokeError> {
        let Some(d) = self.data.as_mut().filter(|d| !d.shared_loaded) else { return Ok(false) };
        let key = SharedRecord::of(&d.def_path).row;
        d.shared_attrs = self.ctx.store.get_attrs(&key).map_err(|e| store_fault_def_key(&key, "read", &e))?;
        d.shared_loaded = true;
        // Read later than the object, so it answers nothing from the copy (ADR-0080).
        d.shared_differs = Compared { whole: true.into(), names: Default::default() }.into();
        Ok(true)
    }

    fn get_value(&mut self, name: String) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        self.get_value_in(name, None)
    }

    /// [`get_value`](Self::get_value), where a read of several names has already asked the object's policy and
    /// walked its ancestors.
    fn get_value_in(
        &mut self,
        name: String,
        several: Option<&BoundRead>,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        // Attenuation: only reachable if `object` is in the effective set.
        if !self.effective.data {
            return Ok(None);
        }
        match self.get_from_copy(&name, several)? {
            Some((found, seen)) => {
                self.note_seen(&name, seen);
                Ok(found)
            }
            None => self.get_from_store(&name),
        }
    }

    /// What the frame's copy answers `get` of `name` with, and the shared value it gave that from, for the caller to
    /// keep; `None` where it does not stand for the name.
    fn get_from_copy(
        &mut self,
        name: &str,
        several: Option<&BoundRead>,
    ) -> std::result::Result<Option<Copied>, InvokeError> {
        // A shared value that is not in the frame's copy is the store's to answer. A write of one loads the record.
        let from_store = self.data.as_ref().is_some_and(|d| {
            let rule = self.ctx.registry.resolve_property(&d.object_path, name);
            rule.is_some_and(|r| r.shared_path().is_some_and(|home| home != d.def_path || !d.shared_loaded))
        });
        if from_store {
            return Ok(None);
        }
        let CopiedOf { found, seen, admitted, row } = match several {
            None => self.copy_value(name, true)?,
            Some(read) if read.admitted => self.read_copy(name, Some(&read.inherited), None)?,
            Some(_) => CopiedOf::default(),
        };
        let admitted = admitted.then_some(&self.principal);
        let stands = match &self.data {
            Some(d) => {
                let mut copy = d.copy();
                copy.same = several.map(|read| &read.looked);
                copy.answers(&self.ctx, name, None, seen.is_some(), admitted, row)?
            }
            None => true,
        };
        Ok(stands.then_some((found, seen)))
    }

    /// `get` of a name the frame's copy does not answer for: what the call wrote, and what an object nobody has
    /// stored yet shows, from the copy; anything else from the store. Refused `unavailable` where a declaration
    /// changed during each of the reads.
    fn get_from_store(&mut self, name: &str) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        let registry = self.ctx.registry.clone();
        settle_read(&registry, |turn| {
            let Some(d) = self.data.as_ref() else { return Ok(None) };
            let path = d.object_path.clone();
            let (found, seen) = match self.answered_from(name, &mut None)? {
                AnsweredFrom::Nothing => return Ok(None),
                AnsweredFrom::Store => self.get_at_seen(&path, name, true, turn)?,
                AnsweredFrom::Copy => {
                    self.forget_replaced(&[name]);
                    let CopiedOf { found, seen, .. } = self.copy_value(name, false)?;
                    (found, seen)
                }
            };
            turn.check_read(&path, name);
            if !turn.changed() {
                self.note_seen(name, seen);
            }
            Ok(found)
        })
    }

    /// Where `get` of a name the copy does not stand for takes its answer. `absent` keeps the one look at whether
    /// the object is stored.
    fn answered_from(&self, name: &str, absent: &mut Option<bool>) -> std::result::Result<AnsweredFrom, InvokeError> {
        let Some(d) = self.data.as_ref() else { return Ok(AnsweredFrom::Nothing) };
        let rule = self.ctx.registry.resolve_property(&d.object_path, name);
        let shared = rule.as_ref().is_some_and(|r| r.is_shared());
        if d.wrote_as_kept(name, rule.as_ref()) || !shared && d.swapped.contains(name) {
            return Ok(AnsweredFrom::Copy);
        }
        // A deleted object's own names read as absent; a `shared` one is not the object's.
        if d.deleted && !shared {
            return Ok(AnsweredFrom::Nothing);
        }
        // Until the object is stored, the copy says what an instance name it never had shows.
        let creating = !shared
            && !d.deleted
            && d.pending_create
            && match *absent {
                Some(absent) => absent,
                None => *absent.insert(self.ctx.is_absent(&d.object_path)?),
            };
        Ok(if creating { AnsweredFrom::Copy } else { AnsweredFrom::Store })
    }

    /// What shows in place of a value the call removed, or never had, is resolved again.
    fn forget_replaced(&mut self, names: &[&str]) {
        let Some(d) = self.data.as_ref() else { return };
        let replaced = |name: &&&str| {
            let shared = || self.ctx.registry.resolve_property(&d.object_path, name).is_some_and(|r| r.is_shared());
            !d.instance_attrs.contains_key(**name) && !shared()
        };
        let replaced: Vec<&str> = names.iter().filter(replaced).copied().collect();
        if replaced.is_empty() {
            return;
        }
        #[cfg(test)]
        for name in &replaced {
            data::inherit_test_hooks::reached(data::inherit_test_hooks::Point::RemovedName, &d.object_path, name);
        }
        self.forget_inherited();
    }

    /// [`get_from_store`](Self::get_from_store) for several names the copy answers when resolved again, with one
    /// resolve for them all, as part of the caller's attempt. Returns the values given, and the names that are the
    /// store's to answer.
    fn get_again_from_copy<'n>(
        &mut self,
        names: &[&'n str],
        seen: &mut Vec<SharedSeen>,
    ) -> std::result::Result<GotAgain<'n>, InvokeError> {
        // Asked in each attempt: a redeclaration can make a name the store's.
        let mut absent = None;
        let (mut here, mut stored) = (Vec::new(), Vec::new());
        for &name in names {
            match self.answered_from(name, &mut absent)? {
                AnsweredFrom::Copy => here.push(name),
                AnsweredFrom::Store => stored.push(name),
                AnsweredFrom::Nothing => {}
            }
        }
        let mut out = Vec::new();
        if !here.is_empty() {
            self.forget_replaced(&here);
            let mut read = self.resolve_bound(&here)?;
            for name in here {
                if self.wall.expired() {
                    return Err(InvokeError::Timeout);
                }
                let copied = match read.admitted {
                    true => self.read_copy(name, Some(&read.inherited), None)?,
                    false => CopiedOf::default(),
                };
                // Not held twice.
                read.inherited.remove(name);
                seen.extend(copied.seen.map(|value| (name.to_string(), value)));
                out.extend(copied.found.map(|value| (name, value)));
            }
        }
        Ok((out, stored))
    }

    /// A name that is not the definition's and that the call neither wrote nor deleted with its object.
    fn unwritten(&self, path: &str, name: &str) -> bool {
        let shared = || self.ctx.registry.resolve_property(path, name).is_some_and(|r| r.is_shared());
        self.data.as_ref().is_some_and(|d| !d.copy().own(&self.ctx, name)) && !shared()
    }

    /// Keeps the shared value an answer was given from, for the commit to compare.
    fn note_seen(&mut self, name: &str, seen: Option<Option<serde_json::Value>>) {
        if let (Some(v), Some(d)) = (seen, self.data.as_mut()) {
            d.note_shared(name, v);
        }
    }

    /// `get` from the frame's loaded copy. `compares`: the caller goes on to compare the copy with the stored row,
    /// which is then asked for with the rules above the object where the comparison is the first.
    fn copy_value(&mut self, name: &str, compares: bool) -> std::result::Result<CopiedOf, InvokeError> {
        let (mut row, mut asked) = (None, false);
        {
            let Some(d) = self.data.as_ref() else { return Ok(CopiedOf::default()) };
            let (path, attrs, creating) = (&d.object_path, &d.instance_attrs, d.pending_create);
            let first = compares && !d.row_asked && !d.wrote_object() && d.compared.get().is_none();
            let allowed = if first && self.ctx.read_from_above(path, attrs, &self.principal) {
                let (allowed, beside) = self.ctx.bound_read_beside(path, attrs, &self.principal, name, creating)?;
                row = beside;
                asked = true;
                allowed
            } else {
                self.ctx.bound_read_allowed(path, attrs, &self.principal, name, creating)?
            };
            if let Some(d) = self.data.as_mut().filter(|_| asked) {
                d.row_asked = true;
            }
            if !allowed {
                return Ok(CopiedOf::default());
            }
        }
        // restact#451: resolve an inherited member the frame keeps no answer for, and remember it (a miss
        // included) so repeated gets agree and do not re-walk. One that does not fit is resolved again each time.
        // A frame on lent authority remembers none (ADR-0112).
        let mut unkept = BTreeMap::new();
        {
            let Some(d) = self.data.as_mut() else { return Ok(CopiedOf::default()) };
            if !d.instance_attrs.is_empty() && !d.inherited.contains_key(name) && !d.inherit_checked.contains(name) {
                if let Some(found) =
                    self.ctx.inherit_candidate(&d.object_path, &d.instance_attrs, &self.principal, name, d.held())?
                {
                    // The folders were read after the row, which may not judge them.
                    row = None;
                    let unfit = match found {
                        found if self.lent => found,
                        found => {
                            let unfit = found.and_then(|hv| d.keep_inherited(name.to_string(), hv).err());
                            if unfit.is_none() {
                                d.inherit_checked.insert(name.to_string());
                            }
                            unfit
                        }
                    };
                    if let Some(hv) = unfit {
                        unkept.insert(name.to_string(), hv);
                    }
                }
            }
        }
        self.read_copy(name, (!unkept.is_empty()).then_some(&unkept), row)
    }

    /// What the frame's copy gives for `name`, with the shared value read for it, once the object's policy let the
    /// caller read. `inherited` stands for the frame's kept holder values where given. `row` is passed on unless
    /// something was read after it.
    fn read_copy(
        &mut self,
        name: &str,
        inherited: Option<&BTreeMap<String, (String, serde_json::Value)>>,
        mut row: Option<std::io::Result<crate::store::Attrs>>,
    ) -> std::result::Result<CopiedOf, InvokeError> {
        let mut seen: Option<Option<serde_json::Value>> = None;
        let mut read = |this: &Self| {
            let d = this.data.as_ref()?;
            this.ctx.buffered_prop_read_checked(
                &d.object_path,
                &d.instance_attrs,
                &d.shared_attrs,
                inherited.unwrap_or(&d.inherited),
                &d.def_path,
                &this.principal,
                name,
                d.pending_create,
                // A name this frame wrote answers from its buffer, which is no read of the record.
                &mut |v| seen = (d.shared_loaded && !d.wrote_shared.contains(name)).then(|| v.cloned()),
            )
        };
        let mut found = read(self);
        // Asked after the read, so a declaration that turned shared before it is not missed.
        let turned_shared = found.is_none()
            && self.data.as_ref().is_some_and(|d| {
                !d.shared_loaded && self.ctx.registry.rules_if_shared_at(&d.object_path, &d.def_path).is_some()
            });
        if turned_shared && self.load_shared_late()? {
            row = None;
            found = read(self);
        }
        Ok(CopiedOf { found, seen, admitted: true, row })
    }

    /// The object's policy decision and the holder values for `names` of the bound object, asked once for them all
    /// (ADR-0237 D8) and kept for later gets as `get` keeps them.
    fn resolve_bound(&mut self, names: &[&str]) -> std::result::Result<BoundRead, InvokeError> {
        let Some(d) = self.data.as_ref() else { return Ok(BoundRead::default()) };
        let unresolved = |name: &&&str| {
            let name: &str = name;
            !d.instance_attrs.contains_key(name) && !d.inherited.contains_key(name) && !d.inherit_checked.contains(name)
        };
        let rules: Vec<PropertyRule> = names
            .iter()
            .filter(|name| !d.instance_attrs.is_empty() && unresolved(name))
            .filter_map(|name| self.ctx.registry.resolve_property(&d.object_path, name))
            .filter(PropertyRule::inherits)
            .collect();
        let wanted: Vec<&PropertyRule> = rules.iter().collect();
        let found = self.ctx.bound_read_inherited(
            &d.object_path,
            &d.instance_attrs,
            &self.principal,
            d.pending_create,
            &wanted,
            d.held(),
            self.wall.deadline,
        )?;
        let Some(found) = found else { return Ok(BoundRead::default()) };
        let kept = names.iter().filter_map(|name| d.inherited.get(*name).map(|v| (name.to_string(), v.clone())));
        let mut inherited: BTreeMap<_, _> = kept.collect();
        // A frame on lent authority remembers none (ADR-0112).
        if let Some(d) = self.data.as_mut().filter(|_| !self.lent) {
            for rule in &rules {
                let value = found.get(rule.name());
                if value.is_none_or(|v| d.keep_inherited(rule.name().to_string(), v.clone()).is_ok()) {
                    d.inherit_checked.insert(rule.name().to_string());
                }
            }
        }
        inherited.extend(found);
        Ok(BoundRead { admitted: true, inherited, ..BoundRead::default() })
    }

    /// The names of the bound object that `get` answers, each as it does. Their counted values are bounded as they
    /// are collected, and the shared values they were given from go to `seen`. Returns what was counted, and the
    /// names that are the store's to answer.
    fn get_many_bound<'n>(
        &mut self,
        path: &str,
        names: &[&'n str],
        given: &mut BTreeMap<String, data::Given>,
        seen: &mut Vec<SharedSeen>,
    ) -> std::result::Result<(data::Counted, Vec<&'n str>), InvokeError> {
        let mut counted = data::Counted::default();
        let (mut again, mut stored) = (Vec::new(), Vec::new());
        if names.is_empty() {
            return Ok((counted, stored));
        }
        let read = self.resolve_bound(names)?;
        if let Some(d) = self.data.as_ref() {
            let mut copy = d.copy();
            copy.same = Some(&read.looked);
            copy.compare_ahead(&self.ctx, names.iter().map(|&name| (name, None)))?;
        }
        let mut absent = None;
        for &name in names {
            if self.wall.expired() {
                return Err(InvokeError::Timeout);
            }
            match self.get_from_copy(name, Some(&read))? {
                Some((found, from)) => {
                    seen.extend(from.map(|value| (name.to_string(), value)));
                    if let Some(value) = found {
                        self.give_bound(path, name, value, &mut counted, given)?;
                    }
                }
                None => match self.answered_from(name, &mut absent)? {
                    AnsweredFrom::Copy => again.push(name),
                    AnsweredFrom::Store => stored.push(name),
                    AnsweredFrom::Nothing => {}
                },
            }
        }
        drop(read);
        if !again.is_empty() {
            let (found, turned) = self.get_again_from_copy(&again, seen)?;
            for (name, value) in found {
                self.give_bound(path, name, value, &mut counted, given)?;
            }
            stored.extend(turned);
        }
        // Once a name that is not shared is the store's, every unwritten one is, so that they answer from one version.
        let shared = |name: &str| self.ctx.registry.resolve_property(path, name).is_some_and(|r| r.is_shared());
        if stored.iter().any(|name| !shared(name)) {
            let there: BTreeSet<&str> = stored.iter().copied().collect();
            for &name in names.iter().filter(|name| !there.contains(*name) && self.unwritten(path, name)) {
                given.remove(name);
                stored.push(name);
            }
            counted = data::Counted::default();
            given.values().try_for_each(|g| counted.add(g))?;
        }
        Ok((counted, stored))
    }

    /// Adds the `value` the frame's copy gave for `name`.
    fn give_bound(
        &self,
        path: &str,
        name: &str,
        value: serde_json::Value,
        counted: &mut data::Counted,
        given: &mut BTreeMap<String, data::Given>,
    ) -> std::result::Result<(), InvokeError> {
        let shared = self.ctx.registry.resolve_property(path, name).is_some_and(|r| r.is_shared());
        let stored_here = self.data.as_ref().is_some_and(|d| d.instance_attrs.contains_key(name));
        let value = data::Given { value, counted: shared || !stored_here };
        counted.add(&value)?;
        given.insert(name.to_string(), value);
        Ok(())
    }

    fn set_value(
        &mut self,
        name: String,
        value: serde_json::Value,
        check_only: bool,
    ) -> std::result::Result<(), InvocationError> {
        self.write_bound(name, value, PropWrite::set(check_only))
    }

    /// `remove` and `update-at` of the bound object need one stored in the invocation's view, which a `shared`
    /// name of this verb's own state does not. `true`: it is stored and the caller may not read it, so a
    /// refusal of authority is `not-found`.
    fn bound_stored_target(&self, name: &str) -> std::result::Result<bool, InvocationError> {
        let d = match self.data.as_ref() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        let own_shared = self
            .ctx
            .registry
            .resolve_property(&d.object_path, name)
            .is_some_and(|r| r.shared_path() == Some(d.def_path.as_str()));
        if own_shared {
            return Ok(false);
        }
        if d.stored_instance.is_empty() && !leaves_set(&d.wrote_instance, &d.instance_attrs) {
            return Err(ie("not-found", "object not found".into()));
        }
        Ok(!d.pending_create
            && !d.stored_instance.is_empty()
            && !self.ctx.write_policy(&d.object_path, &d.stored_instance, &self.principal).allows_read(&self.principal))
    }

    /// `set` or `update-at` of the bound object; a held update is remembered for the commit.
    fn write_bound(
        &mut self,
        name: String,
        value: serde_json::Value,
        mode: PropWrite,
    ) -> std::result::Result<(), InvocationError> {
        let (check_only, update) = (mode == PropWrite::CheckOnly, mode == PropWrite::Update);
        // Refused before any buffering.
        self.write_refusal()?;
        refuse_unstorable(None, &name, &[&value])?;
        // Ahead of the existence check below, so a reserved name is refused alike at both paths.
        if update && is_reserved_property(&name) {
            return Err(ie("forbidden", format!("'{name}' is in a reserved namespace")));
        }
        self.bound_target_refusal(&name)?;
        if self.bound_member_closed(&name) {
            return Err(if update { removal_after_delete_refusal() } else { write_after_delete_refusal() });
        }
        let hidden_existing = update && self.bound_stored_target(&name)?;
        // Decide first (immutable view of the buffer + the shared enforcement core),
        // then route the write into the buffer (mutable) — the borrows don't overlap.
        let decide = |this: &Self| {
            let d = match this.data.as_ref() {
                Some(d) => d,
                None => return Err(ie("forbidden", "object-data state unavailable".into())),
            };
            Ok(if hidden_existing {
                let decided = this.ctx.buffered_prop_write_decide(
                    &d.object_path,
                    &d.stored_instance,
                    &d.shared_attrs,
                    &d.def_path,
                    &this.principal,
                    &name,
                    Some(&value),
                    d.pending_create,
                );
                decided.map(|shared| if shared { BoundDecision::Shared } else { BoundDecision::Object })
            } else {
                this.ctx.buffered_set_check(
                    &d.object_path,
                    &d.stored_instance,
                    &d.shared_attrs,
                    &d.def_path,
                    &this.principal,
                    &name,
                    Some(&value),
                    d.pending_create,
                )
            })
        };
        let mut decision = decide(self)?;
        if matches!(decision, Ok(BoundDecision::Shared)) && self.load_shared_late().map_err(invoke_error_to_ie)? {
            decision = decide(self)?;
        }
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        // ADR-0042: after the write's authority and before `final` and the size. Either refusal of the object's own
        // member means the authority passed.
        let authorized = match &decision {
            Ok(BoundDecision::Object) => true,
            Err(e) if e.passed_property_lists() => {
                !self.ctx.registry.resolve_property(&d.object_path, &name).is_some_and(|r| r.is_shared())
            }
            _ => false,
        };
        if authorized {
            member_list::check(&d.stored_instance, &name, Some(&value)).map_err(invoke_error_to_ie)?;
        }
        // `final` comes before the size, for a value this invocation holds as for a stored one.
        if matches!(decision, Err(Deny::PropertyTooLarge(_))) {
            if let Some(m) = self.ctx.overlay_final_violation(&d.object_path, &name, &d.instance_attrs) {
                decision = Err(Deny::PropertyFinal(m));
            }
        }
        if hidden_existing {
            decision = decision.map_err(as_absent);
        }
        match decision {
            Ok(BoundDecision::Shared) => {
                // restact#450: the per-object size caps apply to the shared scope too.
                if let Err(e) = data::check_object_size_with(&d.shared_attrs, Some((name.as_str(), &value))) {
                    return Err(invoke_error_to_ie(e));
                }
                if check_only {
                    return Err(no_subject_refusal());
                }
                d.shared_attrs.insert(name.clone(), value);
                d.wrote_shared.insert(name);
                Ok(())
            }
            Ok(BoundDecision::Object) => {
                if let Some(m) = self.ctx.overlay_final_violation(&d.object_path, &name, &d.instance_attrs) {
                    return Err(self.write_error(InvokeError::PropertyFinal(m)));
                }
                // The admission rules apply at EVERY consistency level, at the call, so the guest sees the refusal
                // (restact#262). A create is sized with the `$owner` the commit stamps (restact#295).
                let pending = self.call_stack.pending_creations(&self.ctx, &self.principal, Some(d), &d.object_path);
                let mut write = Creation {
                    creates: d.pending_create,
                    recreates: self.call_stack.recreates(&d.object_path),
                    counted: leaves_set(&d.wrote_instance, &d.instance_attrs),
                    pending,
                    sized: Some(SizedRow {
                        base: &d.instance_attrs,
                        extra: Some((name.as_str(), &value)),
                        stamps_owner: d.pending_create,
                    }),
                    no_subject: check_only,
                    verdict: Some(&mut d.ancestry_checked),
                    ..Creation::new(&d.object_path, &self.principal, CreateOrigin::VerbFrame, "verb set")
                };
                self.ctx.admit(ADMISSION, &mut write).map_err(invoke_error_to_ie)?;
                // After the caller's own checks, as the commit answers it.
                if self.ctx.registry.declaration_gone(&d.object_path, &name, &d.trail) {
                    return Err(invoke_error_to_ie(redeclared()));
                }
                d.instance_attrs.insert(name.clone(), value);
                d.wrote_instance.insert(name);
                if update && !d.stored_instance.is_empty() {
                    d.updated.insert(d.object_path.clone());
                }
                Ok(())
            }
            Ok(BoundDecision::Hidden) => {
                // The size of what this frame would create, never of what is stored.
                let staged = data::own_writes(&d.instance_attrs, &d.wrote_instance);
                let pending = self.call_stack.pending_creations(&self.ctx, &self.principal, Some(d), &d.object_path);
                let write = Creation {
                    pending,
                    sized: Some(SizedRow { base: &staged, extra: Some((name.as_str(), &value)), stamps_owner: true }),
                    no_subject: check_only,
                    verdict: Some(&mut d.ancestry_checked),
                    ..Creation::new(&d.object_path, &self.principal, CreateOrigin::VerbFrame, "verb set")
                };
                Err(object_write_error_to_ie(self.ctx.hidden_admission(write)))
            }
            Err(Deny::Forbidden(m)) => Err(ie("forbidden", m)),
            Err(Deny::PropertyForbidden(m)) => Err(self.write_error(InvokeError::PropertyForbidden(m))),
            Err(Deny::PropertyFinal(m)) => Err(self.write_error(InvokeError::PropertyFinal(m))),
            Err(Deny::PropertyTooLarge(m)) => Err(self.write_error(InvokeError::PropertyTooLarge(m))),
            Err(Deny::Refused { code, detail }) => Err(ie(&code, detail)),
        }
    }

    fn get_at_value(
        &mut self,
        path: String,
        name: String,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        // Attenuation + deny-by-default, same as get/set. For another path the read core (resolve +
        // ACL + scope + bounded inheritance) lives on `ExecCtx`, symmetric with
        // `object_set_at`, so it is the single source of truth shared with any other
        // caller and is unit-testable without a full `HostState`.
        if !self.effective.data {
            return Ok(None);
        }
        // A path this frame deleted reads as absent, whatever the store holds, and so does one no caller may name:
        // the empty path of a verb at the root is read by `get` alone.
        if !is_addressable_object_path(&path) || self.path_closed(&path) {
            return Ok(None);
        }
        // The bound object's own path: this call's writes over a fresh store read (ADR-0080).
        if self.data.as_ref().is_some_and(|d| d.object_path == path) {
            return self.get_at_bound(&path, name);
        }
        self.get_at_noted(&path, &name)
    }

    /// `get-at` past the bound object's buffer. A value from this definition's shared record is kept for the commit
    /// to compare, through whichever object it was read (ADR-0020).
    fn get_at_noted(&mut self, path: &str, name: &str) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        let registry = self.ctx.registry.clone();
        let (found, seen) = settle_read(&registry, |turn| self.get_at_seen(path, name, false, turn))?;
        self.note_seen(name, seen);
        Ok(found)
    }

    /// [`get_at_noted`](Self::get_at_noted) as one attempt under the caller's `turn`. It hands the shared value to
    /// the caller, to keep if it gives the answer. `own_get`: `path` is the bound one and the read is `get`'s.
    fn get_at_seen(
        &self,
        path: &str,
        name: &str,
        own_get: bool,
        turn: &Turn<'_>,
    ) -> std::result::Result<Copied, InvokeError> {
        let held = self.data.as_ref().map_or(Held::NOTHING, ObjData::held);
        let own = self.data.as_ref().map_or("", |d| d.def_path.as_str());
        let shared = self.ctx.registry.resolve_property(path, name).is_some_and(|r| r.is_shared());
        // Atomic-invocation mode (ADR-0046): an instance name of a foreign path this invocation has buffered writes
        // to reads through the buffer (read-your-writes), with the same gates over the buffered view, as does an
        // ancestor of the path. A shared value is not in the buffer, so it is always read from the store.
        if let Some(buf) = held.foreign.get(path).filter(|_| !shared) {
            let pending = buf.pending_create;
            let found =
                self.ctx.object_get_at_in(path, name, &self.principal, &buf.attrs, pending, held, None, &mut |_, _| ());
            #[cfg(test)]
            data::inherit_test_hooks::reached(data::inherit_test_hooks::Point::BetweenRowAndShared, path, name);
            turn.check_read(path, name);
            // A written name answers from the buffer whatever is stored, so nothing is asked for it.
            let admitted = !buf.wrote.contains(name)
                && buf.compared.get().is_none()
                && (matches!(found, Ok(Some(_))) || {
                    let judged = data::as_created(&buf.attrs, pending.then(|| self.principal.label()));
                    self.ctx.object_read_allowed_checked(path, &judged, &self.principal)?
                });
            // Judged first, then asked. A held creation with nothing stored there answers all the same.
            if buf.copy(path).answers(&self.ctx, name, None, false, admitted.then_some(&self.principal), None)?
                || (pending && self.ctx.is_absent(path)?)
            {
                return Ok((found?, None));
            }
        }
        #[cfg(test)]
        if shared && self.data.as_ref().is_some_and(|d| d.object_path == path && d.pending_create) {
            data::inherit_test_hooks::reached(data::inherit_test_hooks::Point::AbsentShared, path, name);
        }
        let mut seen = None;
        let mut note = |home: &str, v: Option<&serde_json::Value>| seen = (home == own).then(|| v.cloned());
        let until = self.wall.deadline;
        // One name has one view.
        let view = |row: crate::store::Attrs| {
            let view = self.judged_views(path, &[name], row, own_get)?.pop();
            Ok(view.map(|(attrs, creating, _)| (attrs, creating)).unwrap_or_default())
        };
        let found = self.ctx.object_get_at_noted(path, name, &self.principal, held, &mut note, turn, until, view)?;
        Ok((found, seen))
    }

    /// What the values of `path` read from the store are judged by: the stored `row` with this call's own writes of
    /// that object on it, where `row` would still accept them, and whether the call is still creating it
    /// (ADR-0080). Each view comes with the `names` it judges.
    fn judged_views<'n>(
        &self,
        path: &str,
        names: &[&'n str],
        row: crate::store::Attrs,
        own_get: bool,
    ) -> std::result::Result<Vec<JudgedView<'n>>, InvokeError> {
        let all = |view: crate::store::Attrs, creating: bool| Ok(vec![(view, creating, names.to_vec())]);
        let Some(d) = self.data.as_ref() else { return all(row, false) };
        let own = SharedRecord::of(&d.def_path);
        let (writes, creating, updated, atomic) = if d.object_path == path {
            // A deleted object is judged as the call holds it while the store has what the call copied.
            if d.deleted && Compared::of(&d.stored_instance, &row).all_same() {
                return all(d.instance_attrs.clone(), d.pending_create);
            }
            let creating = d.pending_create && row.is_empty();
            // `get-at` of the bound path reads the stored object, once there is one (ADR-0080).
            if d.deleted || !(own_get || creating) {
                return all(row, false);
            }
            (OwnWrites::bound(d, &own), creating, d.updated.contains(path), self.atomic())
        } else if let Some(buf) = d.foreign.get(path) {
            let writes = OwnWrites { path, wrote: &buf.wrote, values: &buf.attrs, shared: None };
            (writes, buf.pending_create && row.is_empty(), d.updated.contains(path), true)
        } else {
            return all(row, false);
        };
        if writes.wrote.is_empty() {
            return all(row, creating);
        }
        // Nothing to judge a creator by but what the call wrote.
        let (written, mut plain): (Vec<&str>, Vec<&str>) = names.iter().copied().partition(|name| {
            let rule = self.ctx.registry.resolve_property(path, name);
            let rules: Vec<&PropertyRule> = rule.iter().collect();
            creating || reads_by_written(&rules, &row, writes.wrote)
        });
        let mut views = Vec::new();
        if !written.is_empty() {
            match accepted_view(&self.ctx, &self.principal, &writes, updated, &row, atomic)? {
                Some(view) => views.push((view, creating, written)),
                None => plain.extend(written),
            }
        }
        if !plain.is_empty() {
            views.push((row, creating, plain));
        }
        Ok(views)
    }

    /// `get-many-at` (ADR-0237): each of `names` that `get-at` of `path` would give a value for, with it, in byte
    /// order.
    fn get_many_at_values(
        &mut self,
        path: String,
        names: Vec<String>,
    ) -> std::result::Result<Vec<(String, serde_json::Value)>, InvokeError> {
        if !self.effective.data {
            return Ok(Vec::new());
        }
        // Counted as given (ADR-0237 D5).
        if names.len() > MAX_GET_MANY_NAMES {
            return Err(InvokeError::Refused {
                code: "invalid-input".into(),
                detail: format!("get-many-at takes at most {MAX_GET_MANY_NAMES} names"),
            });
        }
        // Byte order, each name once.
        let names: BTreeSet<String> = names.into_iter().filter(|name| !is_reserved_property(name)).collect();
        if names.is_empty() || !is_addressable_object_path(&path) || self.path_closed(&path) {
            return Ok(Vec::new());
        }
        let registry = self.ctx.registry.clone();
        // One turn for what the copy answers and what the store does, so a redeclaration between them repeats both.
        let (given, seen) = settle_read(&registry, |turn| {
            let read = self.get_many_once(&path, &names, turn);
            names.iter().for_each(|name| turn.check_read(&path, name));
            read
        })?;
        for (name, value) in seen {
            self.note_seen(&name, Some(value));
        }
        data::check_counted(given.values())?;
        Ok(given.into_iter().map(|(name, g)| (name, g.value)).collect())
    }

    /// One attempt of [`get_many_at_values`](Self::get_many_at_values). The shared values it was given from are
    /// handed back, to keep only if it is the attempt that counts.
    fn get_many_once(
        &mut self,
        path: &str,
        names: &BTreeSet<String>,
        turn: &Turn<'_>,
    ) -> std::result::Result<(BTreeMap<String, data::Given>, Vec<SharedSeen>), InvokeError> {
        let mut given = BTreeMap::new();
        let mut seen = Vec::new();
        let mut stored: Vec<&str> = Vec::new();
        // The stored names that are read as `get` reads them, and what the copy's values already count.
        let (mut as_get, mut counted) = (Vec::new(), data::Counted::default());
        if self.data.as_ref().is_some_and(|d| d.object_path == path) {
            let mut absent = None;
            let mut buffered = Vec::new();
            for name in names {
                match self.bound_get_answers(path, name, &mut absent)? {
                    true => buffered.push(name.as_str()),
                    false => stored.push(name),
                }
            }
            (counted, as_get) = self.get_many_bound(path, &buffered, &mut given, &mut seen)?;
            stored.extend(&as_get);
        } else {
            stored = names.iter().map(String::as_str).collect();
        }
        #[cfg(test)]
        data::inherit_test_hooks::reached(data::inherit_test_hooks::Point::BeforeStoreRead, path, "");
        if !stored.is_empty() {
            let (found, from_store) = self.get_many_seen(path, &stored, &as_get, &counted, turn)?;
            seen.extend(from_store);
            given.extend(found);
        }
        Ok((given, seen))
    }

    /// [`get_at_seen`](Self::get_at_seen) for several names, as one attempt under the caller's `turn`. `as_get` are
    /// those of `names` that `get` reads from the store, and `counted` what the call already counts.
    fn get_many_seen(
        &self,
        path: &str,
        names: &[&str],
        as_get: &[&str],
        counted: &data::Counted,
        turn: &Turn<'_>,
    ) -> std::result::Result<ManySeen, InvokeError> {
        let held = self.data.as_ref().map_or(Held::NOTHING, ObjData::held);
        let own = self.data.as_ref().map_or("", |d| d.def_path.as_str());
        let until = self.wall.deadline;
        let mut given = Vec::new();
        let mut counted = *counted;
        let mut stored = names.to_vec();
        // As in `get_at_seen`: an instance name of a buffered path reads through the buffer.
        if let Some(buf) = held.foreign.get(path) {
            let shared = |name: &&str| self.ctx.registry.resolve_property(path, name).is_some_and(|r| r.is_shared());
            let (from_store, mut buffered): (Vec<&str>, Vec<&str>) = names.iter().copied().partition(shared);
            stored = from_store;
            if !buffered.is_empty() {
                let pending = buf.pending_create;
                let rules = self.ctx.rules_of(path, &buffered);
                let judge = |names: &[&str]| {
                    self.ctx.object_get_many_in(
                        path,
                        names,
                        &rules,
                        &self.principal,
                        &buf.attrs,
                        pending,
                        held,
                        data::Shared::Records(&[], counted),
                        &mut |_, _, _| (),
                        until,
                    )
                };
                let mut found = judge(&buffered);
                buffered.iter().for_each(|name| turn.check_read(path, name));
                let (mut answering, mut gate, mut absent) = (Vec::new(), None, None);
                // Whether an unwritten name is the store's, which makes them all its own.
                let mut split = false;
                let looked = std::cell::Cell::new(false);
                let mut copy = buf.copy(path);
                copy.same = Some(&looked);
                copy.compare_ahead(&self.ctx, buffered.iter().map(|&name| (name, None)))?;
                for (place, name) in buffered.iter().enumerate() {
                    if self.wall.expired() {
                        return Err(InvokeError::Timeout);
                    }
                    // A written name answers from the buffer whatever is stored, so nothing is asked for it.
                    let mut admitted = !buf.wrote.contains(*name) && buf.compared.get().is_none();
                    if admitted && !found.as_ref().is_ok_and(|f| f.get(place).is_some_and(Option::is_some)) {
                        admitted = match gate {
                            Some(gate) => gate,
                            None => {
                                let judged = data::as_created(&buf.attrs, pending.then(|| self.principal.label()));
                                *gate.insert(self.ctx.object_read_allowed_checked(path, &judged, &self.principal)?)
                            }
                        };
                    }
                    let admitted = admitted.then_some(&self.principal);
                    // Judged first, then asked. A held creation with nothing stored there answers all the same.
                    let mut answers = copy.answers(&self.ctx, name, None, false, admitted, None)?;
                    if !answers && pending {
                        answers = match absent {
                            Some(absent) => absent,
                            None => *absent.insert(self.ctx.is_absent(path)?),
                        };
                    }
                    if answers {
                        answering.push(place);
                    } else {
                        split |= !copy.own(&self.ctx, name);
                        stored.push(name);
                    }
                }
                if split {
                    answering.retain(|&place| {
                        let name = buffered[place];
                        let written = copy.own(&self.ctx, name);
                        if !written {
                            stored.push(name);
                        }
                        written
                    });
                }
                // What did not fit may be of a name that is the store's now, so those that stay are judged alone.
                if found.is_err() && !answering.is_empty() && answering.len() < buffered.len() {
                    buffered = answering.iter().map(|&place| buffered[place]).collect();
                    answering = (0..buffered.len()).collect();
                    found = judge(&buffered);
                }
                if !answering.is_empty() {
                    let mut found = found?;
                    for place in answering {
                        if let (Some(name), Some(value)) =
                            (buffered.get(place), found.get_mut(place).and_then(Option::take))
                        {
                            counted.add(&value)?;
                            given.push((name.to_string(), value));
                        }
                    }
                }
            }
        }
        let mut seen = Vec::new();
        if !stored.is_empty() {
            let mut note = |name: &str, home: &str, value: Option<&serde_json::Value>| {
                if home == own {
                    seen.push((name.to_string(), value.cloned()));
                }
            };
            let as_get: BTreeSet<&str> = as_get.iter().copied().collect();
            let views = |row: crate::store::Attrs| {
                let (got, plain): (Vec<&str>, Vec<&str>) = stored.iter().partition(|name| as_get.contains(*name));
                if got.is_empty() {
                    return self.judged_views(path, &plain, row, false);
                }
                let mut views = self.judged_views(path, &got, row.clone(), true)?;
                if !plain.is_empty() {
                    views.extend(self.judged_views(path, &plain, row, false)?);
                }
                Ok(views)
            };
            let found = self.ctx.object_get_many_noted(
                path,
                &stored,
                &self.principal,
                held,
                &mut note,
                turn,
                until,
                counted,
                views,
            )?;
            given.extend(found.into_iter().map(|(name, value)| (name.to_string(), value)));
        }
        Ok((given, seen))
    }

    /// `get-at` of the bound path: names this call has a buffered write or removal of come from the buffer, the
    /// rest (a swapped one included) from a fresh store read, so a `set-at-if` loop on `path()` sees committed
    /// values (ADR-0080). Until the store holds an object this call created, `get`'s existence rule
    /// decides the unwritten instance names (restact#539), so an inherited member reads as `get` does and a swap
    /// on it cannot match before the object is stored. A `shared` name is the definition's state, not the
    /// object's, so it is always a fresh read, gated until then by the object as this call is creating it.
    fn get_at_bound(
        &mut self,
        path: &str,
        name: String,
    ) -> std::result::Result<Option<serde_json::Value>, InvokeError> {
        if self.data.is_none() {
            return Ok(None);
        }
        if self.bound_get_answers(path, &name, &mut None)? {
            return self.get_value(name);
        }
        self.get_at_noted(path, &name)
    }

    /// Whether `get-at` of the bound path answers `name` as `get` does, not from a fresh store read. `absent` keeps
    /// the one look at whether the object is stored.
    fn bound_get_answers(
        &self,
        path: &str,
        name: &str,
        absent: &mut Option<bool>,
    ) -> std::result::Result<bool, InvokeError> {
        let Some(d) = self.data.as_ref() else { return Ok(false) };
        let rule = self.ctx.registry.resolve_property(path, name);
        if d.wrote_as_kept(name, rule.as_ref()) {
            return Ok(true);
        }
        if rule.is_some_and(|r| r.is_shared()) || !d.pending_create {
            return Ok(false);
        }
        Ok(match *absent {
            Some(absent) => absent,
            None => *absent.insert(self.ctx.is_absent(path)?),
        })
    }

    /// Drop everything resolved for inherited members: a write this frame made to another object may have
    /// changed which holder supplies a value, or who may read it (a `prop:` matcher names another member).
    fn forget_inherited(&mut self) {
        if let Some(d) = self.data.as_mut() {
            d.forget_inherited();
        }
    }

    /// A host call that starts after the frame's wall takes no effect: it is refused before it touches the
    /// store, the event bus or a provider. A call already running at the wall may finish. Fuel and epoch
    /// interruption only run while guest code does, so this is what closes the gap between the wall and the
    /// guest's next epoch check. The import's wrapper (`trap_on_probe_timeout`) turns the refusal into a
    /// trap, so a guest cannot catch it and go on.
    fn refuse_past_wall(&self) -> std::result::Result<(), InvocationError> {
        if !self.wall.expired() {
            return Ok(());
        }
        self.wall.refused.store(true, Ordering::Release);
        note_probe_timeout();
        Err(ie("timeout", "the verb's wall-clock limit passed before this call started".into()))
    }

    fn set_at_value(
        &mut self,
        path: String,
        name: String,
        value: serde_json::Value,
        check_only: bool,
    ) -> std::result::Result<(), InvocationError> {
        self.write_at(path, name, value, PropWrite::set(check_only))
    }

    /// `set-at` or `update-at`.
    fn write_at(
        &mut self,
        path: String,
        name: String,
        value: serde_json::Value,
        mode: PropWrite,
    ) -> std::result::Result<(), InvocationError> {
        let update = mode == PropWrite::Update;
        // Attenuation, deny-by-default and purity, as for get/set/get-at; the bound branch below routes through
        // `set`, which repeats them, so this call is what covers the foreign write path.
        self.write_refusal()?;
        refuse_unstorable(Some(&path), &name, &[&value])?;
        self.refuse_past_wall()?;
        // A `set-at` targeting the verb's OWN bound object routes to the buffered
        // `set` (uniform read-your-writes via `get` + success-gated merge), so the
        // same key never has divergent in-invocation views; only writes to a
        // FOREIGN object commit synchronously (ADR-0033).
        let is_bound = self.data.as_ref().map(|d| d.object_path == path).unwrap_or(false);
        if is_bound {
            return self.write_bound(name, value, mode);
        }
        self.target_refusal(&path)?;
        if self.path_closed(&path) {
            return Err(if update { removal_after_delete_refusal() } else { write_after_delete_refusal() });
        }
        // Atomic-invocation mode (ADR-0046): buffer the foreign write — the whole
        // write set (bound + foreign) commits together at frame success, and a
        // trap discards everything. The write-check runs NOW against the buffered
        // snapshot (same `check_object_write` core as the synchronous path) so a
        // refusal still surfaces to the guest immediately.
        if self.atomic() {
            self.buffer_foreign_set(path, name, value, mode)?;
            self.forget_inherited();
            return Ok(());
        }
        if update {
            let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
            self.ctx.object_update_at(&path, &name, value, &self.principal).map_err(|e| self.write_error(e))?;
            self.forget_inherited();
            return Ok(());
        }
        // Default (`conditional`) level: the foreign write runs as the caller and
        // commits synchronously, gated exactly as a data-plane PUT by that caller
        // (cross-object write-policy intersection; ADR-0033) — a verb is never a
        // confused deputy.
        let pending = self.call_stack.pending_creations(&self.ctx, &self.principal, self.data.as_ref(), &path);
        let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
        self.ctx
            .object_set_at_mode(&path, &name, value, &self.principal, pending, mode == PropWrite::CheckOnly)
            .map_err(|e| self.write_error(e))?;
        self.forget_inherited();
        Ok(())
    }

    fn set_at_if_value(
        &mut self,
        path: String,
        name: String,
        value: serde_json::Value,
        expected: Option<serde_json::Value>,
    ) -> std::result::Result<(), InvocationError> {
        self.swap_at(path, name, expected, Swap::Set { value })
    }

    /// `set-at-if`, `update-at-if` and `remove-at-if`: one compare-and-swap, committed at the call.
    fn swap_at(
        &mut self,
        path: String,
        name: String,
        expected: Option<serde_json::Value>,
        swap: Swap,
    ) -> std::result::Result<(), InvocationError> {
        let called = swap.name();
        self.open_after_refusal()?;
        // Attenuation + deny-by-default, same as get/set/get-at/set-at.
        if !self.effective.data {
            return Err(ie("forbidden", not_granted(&self.verb, "object-data", "object", self.own.data)));
        }
        // Function purity (C2): a compare-and-swap is a write; a `function` may not
        // mutate observable state, so a `GET` stays safe/cacheable.
        if self.kind == VerbKind::Function {
            return Err(ie("forbidden-side-effect", format!("function '{}' may not write object data", self.verb)));
        }
        refuse_unstorable(Some(&path), &name, swap.value().as_slice())?;
        if let Some(e) = &expected {
            refuse_unstorable(None, "", &[e])?;
        }
        if let Swap::Update { compare: Some(c), .. } | Swap::Remove { compare: Some(c) } = &swap {
            refuse_unstorable(None, c, &[])?;
        }
        self.refuse_past_wall()?;
        // ADR-0046 ("`set-at-if` at this level"): `set-at-if` is REFUSED while this
        // invocation executes at the `atomic-invocation` level — no compare, no
        // write. A CAS against committed state cannot join a buffered frame:
        // ADR-0061's always-synchronous commit would otherwise durably land a
        // CAS *reference* mid-frame while its buffered *referent* waits for
        // frame end, so a mere trap (no crash needed) could manufacture a
        // durable dangling reference. The refusal is interim by declaration —
        // the write-intent journal (#229) lifts it by admitting CAS
        // into the atomic write set. Discovery withdraws the `object-cas`
        // token at this same level (`discovery.rs`, same `consistency_from_env()`
        // seam) so the incompatibility is discoverable before any call.
        // ADR-0161 D9: the same refusal for an HTTP frame, named for the frame and not for a level.
        if self.http.as_ref().is_some_and(|h| h.is_http()) {
            return Err(ie(
                "unsupported-consistency",
                format!("{called} is not available in an HTTP verb's call tree: its writes commit together when the root returns"),
            ));
        }
        if self.ctx.atomic_invocation {
            return Err(ie(
                "unsupported-consistency",
                format!(
                    "{called} is not admitted under the atomic-invocation level; a compare-and-swap commits \
                     synchronously and cannot join a buffered frame"
                ),
            ));
        }
        // ADR-0061: at every OTHER level a swap ALWAYS commits synchronously,
        // even for the verb's OWN bound object — a CAS against committed state is
        // meaningless if buffered. So, unlike `set-at`, there is no bound-object →
        // buffered-`set` reroute: the compare + write happen as one atomic step
        // under the target's write lock, an explicit external effect that is not
        // rolled back if the invocation later traps. Gated exactly as `set-at`
        // (cross-object write-policy intersection).
        self.target_refusal(&path)?;
        if self.path_closed(&path) {
            return Err(match swap {
                Swap::Set { .. } => write_after_delete_refusal(),
                Swap::Update { .. } | Swap::Remove { .. } => removal_after_delete_refusal(),
            });
        }
        // The bound object's swap is judged by its load too; another object is loaded now.
        let since = self.data.as_ref().filter(|d| d.object_path == path).map(|d| &d.trail);
        let swapped = match &swap {
            Swap::Set { value } => {
                let pending = self.call_stack.pending_creations(&self.ctx, &self.principal, self.data.as_ref(), &path);
                let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
                let (ctx, value) = (&self.ctx, value.clone());
                ctx.object_set_at_if_since(&path, &name, value, expected, &self.principal, pending, since)
            }
            Swap::Update { value, compare } => {
                let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
                let (compare, value) = (compare.as_deref(), value.clone());
                self.ctx.object_update_at_if(&path, &name, value, expected, compare, &self.principal, since)
            }
            Swap::Remove { compare } => {
                let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
                self.ctx.object_remove_at_if(&path, &name, expected, compare.as_deref(), &self.principal)
            }
        };
        let row = swapped.map_err(|e| self.write_error(e))?;
        // A removal that found `name` unset stored nothing, so the frame's view and held writes stay (ADR-0127 D9).
        if matches!(swap, Swap::Remove { .. }) && row.is_none() {
            return Ok(());
        }
        let value = swap.into_value();
        // A swap of the bound object is stored now (`value` is already in stored form), so the loaded copy
        // takes it; an earlier buffered write of the name must not be shown or committed over it.
        match self.data.as_mut().filter(|d| d.object_path == path) {
            Some(d) => {
                d.wrote_instance.remove(&name);
                d.swapped.insert(name.clone());
                match (row.filter(|_| d.pending_create), value) {
                    (Some(row), _) => d.adopt_created(row),
                    (None, Some(value)) => {
                        d.stored_instance.insert(name.clone(), value.clone());
                        d.instance_attrs.insert(name, value);
                    }
                    (None, None) => {
                        d.stored_instance.remove(&name);
                        d.instance_attrs.remove(&name);
                        // The removal may have exposed a farther holder's value, or the default.
                        d.forget_inherited();
                    }
                }
            }
            None => self.forget_inherited(),
        }
        Ok(())
    }
}

impl HostState {
    /// `set-bytes` / `set-bytes-at` (#227, feature `object-binary-write`): write the BINARY
    /// representation of the bound object (`path` `None`) or of `path`, authorized as a binary
    /// `PUT /act/<path>` by the runs-as-caller principal would be. The bytes are written through
    /// to the blob store at the call (idempotent, so ordering needs nothing else) and the
    /// REFERENCE (`$blob`/`$blob-type`/`$blob-size`) rides the same buffers and commit paths a
    /// `set` / `set-at` does.
    fn set_bytes_value(
        &mut self,
        path: Option<String>,
        content_type: String,
        data: Vec<u8>,
    ) -> std::result::Result<(), InvocationError> {
        self.open_after_refusal()?;
        if !self.effective.data {
            return Err(ie("forbidden", not_granted(&self.verb, "object-data", "object", self.own.data)));
        }
        // Function purity (C2): refused before anything is checked or buffered.
        if self.kind == VerbKind::Function {
            return Err(ie("forbidden-side-effect", format!("function '{}' may not write object data", self.verb)));
        }
        if self.data.is_none() {
            return Err(ie("forbidden", "object-data state unavailable".into()));
        }
        refuse_unstorable(path.as_deref(), "", &[])?;
        // The bytes are written through to the blob store at the call, bound object or not.
        self.refuse_past_wall()?;
        // A `set-bytes-at` of the verb's OWN bound object is `set-bytes`.
        let bound_path = self.data.as_ref().map(|d| d.object_path.clone());
        let bound = match (&path, &bound_path) {
            (None, _) => true,
            (Some(p), Some(b)) => p == b,
            _ => false,
        };
        let target = match (&path, &bound_path) {
            (Some(p), _) => p.clone(),
            (None, Some(b)) if !b.is_empty() => b.clone(),
            _ => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        self.target_refusal(&target)?;
        if self.path_closed(&target) {
            return Err(write_after_delete_refusal());
        }
        let ctx = self.ctx.clone();
        let ct = ctx.check_blob_input(&target, &content_type, data.len()).map_err(invoke_error_to_ie)?;
        ExecCtx::check_verb_blob_type(&ct).map_err(invoke_error_to_ie)?;
        // The delegation paths are reserved on every server, as for `set-at`.
        data::write_stateless_refusal(&ctx.registry, &target, &crate::store::Attrs::new())
            .map_err(invoke_error_to_ie)?;
        let sha = crate::store::sha256_hex(&data);
        if bound {
            self.stage_bound_blob(&target, ct, data, sha)?;
        } else if self.atomic() {
            self.buffer_foreign_blob(&target, ct, data, sha)?;
        } else {
            // Default (`conditional`) level: the foreign write runs as the caller and commits
            // synchronously, exactly as the data plane's binary PUT by that caller does.
            let cs = &self.call_stack;
            let pending = cs.pending_creations(&ctx, &self.principal, self.data.as_ref(), &target);
            let _held = cs.hold_pending(&ctx, &self.principal, self.data.as_ref());
            let len = data.len() as u64;
            ctx.object_put_blob_pending(
                &target,
                &self.principal,
                &ct,
                data,
                None,
                crate::ancestry_guard::CreateOrigin::VerbFrame,
                pending,
                // The row is read under the lock, so its own charge is the base.
                &|o| data::Inflight { row: None, ..cs.inflight_of(o, &target, len) },
            )
            .map_err(object_write_error_to_ie)?;
        }
        Ok(())
    }

    /// Stage a `set-bytes` of the bound object: decide against the stored snapshot, write the
    /// bytes through, then put the reference in the overlay so it commits with the frame.
    fn stage_bound_blob(
        &mut self,
        path: &str,
        ct: String,
        data: Vec<u8>,
        sha: String,
    ) -> std::result::Result<(), InvocationError> {
        let ctx = self.ctx.clone();
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        let cs = &self.call_stack;
        let pending = cs.pending_creations(&ctx, &self.principal, Some(d), path);
        let len = data.len() as u64;
        let inflight = |o: &str| cs.inflight_of(o, path, len);
        let own = || {
            let mut own = data::own_writes(&d.instance_attrs, &d.wrote_instance);
            data::insert_blob_ref(&mut own, &sha, &ct, data.len());
            own
        };
        let gate = Creation {
            pending,
            blob: Some(BlobCharge { current: &d.stored_instance, len, inflight: &inflight }),
            verdict: Some(&mut d.ancestry_checked),
            ..Creation::new(path, &self.principal, CreateOrigin::VerbFrame, "verb set-bytes")
        };
        ctx.blob_write_gate(&d.stored_instance, None, gate, |c| ctx.hidden_answer(c, &own()))
            .map_err(object_write_error_to_ie)?;
        // Sized with the `$owner` a create stamps (restact#295). The storage check is advisory: the store's
        // commit check is the authoritative one.
        let mut candidate = d.instance_attrs.clone();
        data::insert_blob_ref(&mut candidate, &sha, &ct, data.len());
        if d.pending_create && !candidate.contains_key("$owner") {
            candidate.insert("$owner".to_string(), self.principal.label().into());
        }
        let mut write = Creation {
            creates: d.pending_create,
            recreates: cs.recreates(path),
            counted: leaves_set(&d.wrote_instance, &d.instance_attrs),
            pending,
            sized: Some(SizedRow { base: &candidate, extra: None, stamps_owner: false }),
            blob: Some(BlobCharge { current: &d.stored_instance, len, inflight: &inflight }),
            verdict: Some(&mut d.ancestry_checked),
            ..Creation::new(path, &self.principal, CreateOrigin::VerbFrame, "verb set-bytes")
        };
        ctx.admit(ADMISSION, &mut write).map_err(invoke_error_to_ie)?;
        cs.put_data_blob(&ctx.store, &sha, &data)
            .map_err(|e| invoke_error_to_ie(data::store_fault(path, "write", &e)))?;
        cs.stage_blob(&mut d.blob_holds, &self.principal, path, &d.stored_instance, data.len() as u64, &sha);
        data::insert_blob_ref(&mut d.instance_attrs, &sha, &ct, data.len());
        d.wrote_instance.extend(data::BLOB_REF_KEYS.iter().map(|k| (*k).to_string()));
        Ok(())
    }

    /// Buffer a FOREIGN `set-bytes-at` under atomic-invocation: the same snapshot, 32-path cap and
    /// call-time decision [`Self::buffer_foreign_set`] makes, with the binary write's decision
    /// core; the bytes are written through and the reference joins the buffer.
    fn buffer_foreign_blob(
        &mut self,
        path: &str,
        ct: String,
        data: Vec<u8>,
        sha: String,
    ) -> std::result::Result<(), InvocationError> {
        let ctx = self.ctx.clone();
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        let pending_creates = self.call_stack.pending_creations(&ctx, &self.principal, Some(d), path);
        if !d.foreign.contains_key(path) {
            if d.foreign.len() >= MAX_FOREIGN_PATHS {
                return Err(ie(
                    "object-too-large",
                    format!("an invocation may write at most {MAX_FOREIGN_PATHS} distinct foreign objects"),
                ));
            }
            d.foreign.insert(path.to_string(), ForeignBuf::load(&ctx, path)?);
        }
        let buf = match d.foreign.get_mut(path) {
            Some(b) => b,
            None => return Err(ie("internal", "foreign write buffer missing".into())),
        };
        let cs = &self.call_stack;
        let len = data.len() as u64;
        let inflight = |o: &str| cs.inflight_of(o, path, len);
        let own = || {
            let mut own = data::own_writes(&buf.attrs, &buf.wrote);
            data::insert_blob_ref(&mut own, &sha, &ct, data.len());
            own
        };
        let mut candidate = buf.attrs.clone();
        data::insert_blob_ref(&mut candidate, &sha, &ct, data.len());
        if buf.pending_create && !candidate.contains_key("$owner") {
            candidate.insert("$owner".to_string(), self.principal.label().into());
        }
        let gate = Creation {
            pending: pending_creates,
            blob: Some(BlobCharge { current: &buf.stored, len, inflight: &inflight }),
            verdict: Some(&mut buf.ancestry_checked),
            ..Creation::new(path, &self.principal, CreateOrigin::VerbFrame, "verb set-bytes-at")
        };
        let gated = ctx.blob_write_gate(&buf.stored, None, gate, |c| ctx.hidden_answer(c, &own()));
        let checked = gated.and_then(|_| {
            let mut write = Creation {
                creates: buf.pending_create,
                recreates: cs.recreates(path),
                counted: leaves_set(&buf.wrote, &buf.attrs),
                pending: pending_creates,
                sized: Some(SizedRow { base: &candidate, extra: None, stamps_owner: false }),
                blob: Some(BlobCharge { current: &buf.stored, len, inflight: &inflight }),
                verdict: Some(&mut buf.ancestry_checked),
                ..Creation::new(path, &self.principal, CreateOrigin::VerbFrame, "verb set-bytes-at")
            };
            ctx.admit(ADMISSION, &mut write).map(drop)
        });
        checked.map_err(object_write_error_to_ie)?;
        cs.put_data_blob(&ctx.store, &sha, &data)
            .map_err(|e| invoke_error_to_ie(data::store_fault(path, "write", &e)))?;
        cs.stage_blob(&mut d.blob_holds, &self.principal, path, &buf.stored, data.len() as u64, &sha);
        data::insert_blob_ref(&mut buf.attrs, &sha, &ct, data.len());
        buf.wrote.extend(data::BLOB_REF_KEYS.iter().map(|k| (*k).to_string()));
        Ok(())
    }
}

impl HostState {
    /// Buffer a FOREIGN `set-at` under atomic-invocation (ADR-0046): load the
    /// target's snapshot on first touch (brief lock, like the bound snapshot),
    /// run the SAME write-authorization core the synchronous path applies
    /// (`check_object_write`, against the STORED snapshot, as the commit and the
    /// data plane decide; only `final` also sees this invocation's own prior
    /// writes), enforce the size caps, and
    /// record the write. Commit-time re-validation under the real locks happens
    /// in `persist_object_data`.
    fn buffer_foreign_set(
        &mut self,
        path: String,
        name: String,
        value: serde_json::Value,
        mode: PropWrite,
    ) -> std::result::Result<(), InvocationError> {
        let (check_only, update) = (mode == PropWrite::CheckOnly, mode == PropWrite::Update);
        // The same early gates as `object_set_at`.
        if !is_addressable_object_path(&path) {
            return Err(ie("forbidden", "object path is empty or uses the reserved '@' namespace".into()));
        }
        if is_reserved_property(&name) {
            return Err(ie("forbidden", format!("'{name}' is in a reserved namespace")));
        }
        let ctx = self.ctx.clone();
        {
            let mut probe = BTreeMap::new();
            probe.insert(name.clone(), value.clone());
            if let Err(e) = data::write_stateless_refusal(&ctx.registry, &path, &probe) {
                return Err(invoke_error_to_ie(e));
            }
        }
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        let pending_creates = self.call_stack.pending_creations(&ctx, &self.principal, Some(d), &path);
        let recreates = self.call_stack.recreates(&path);
        if !d.foreign.contains_key(&path) {
            if d.foreign.len() >= MAX_FOREIGN_PATHS {
                return Err(ie(
                    "object-too-large",
                    format!("an invocation may write at most {MAX_FOREIGN_PATHS} distinct foreign objects"),
                ));
            }
            d.foreign.insert(path.clone(), ForeignBuf::load(&ctx, &path)?);
        }
        let buf = match d.foreign.get_mut(&path) {
            Some(b) => b,
            None => return Err(ie("internal", "foreign write buffer missing".into())),
        };
        // An update needs an object stored in the invocation's view (the snapshot plus its writes).
        if update && buf.stored.is_empty() && !leaves_set(&buf.wrote, &buf.attrs) {
            return Err(ie("not-found", "object not found".into()));
        }
        let mut incoming = crate::store::Attrs::new();
        incoming.insert(name.clone(), value.clone());
        // A verb never writes `$policy`, so an ungoverned create by a verb always refuses (ADR-0085). Refused at
        // the call, so the guest sees the error; re-checked under the object lock at commit.
        let authorized = if buf.stored.is_empty() {
            let mut creation = Creation {
                incoming: Some(&incoming),
                ..Creation::new(&path, &self.principal, CreateOrigin::VerbFrame, "verb set-at")
            };
            ctx.admit(AUTHORITY, &mut creation).map(drop)
        } else {
            let effective = ctx.write_policy(&path, &buf.stored, &self.principal);
            ctx.check_creation_gate(&path, &buf.stored, &self.principal, incoming.contains_key("$policy"))
                .and_then(|()| effective.require_resolved())
                .map_err(|e| ctx.hidden_gate_refusal(&path, &buf.stored, &self.principal, update, e))
                .and_then(|()| {
                    data::check_object_write(
                        &ctx.registry,
                        &path,
                        &self.principal,
                        &buf.stored,
                        &incoming,
                        &effective,
                        data::WriteFlags { policy_write_authorized: false, pending_create: buf.pending_create },
                    )
                    // The same shaping the direct write applies: a non-reader is
                    // answered as the same write is at an empty path.
                    .map_err(|e| {
                        if update {
                            return ctx.hidden_gate_refusal(&path, &buf.stored, &self.principal, true, e);
                        }
                        ctx.hide_unreadable(&effective, &buf.attrs, &self.principal, e, || {
                            let hidden = Creation {
                                incoming: Some(&incoming),
                                pending: pending_creates,
                                no_subject: check_only,
                                verdict: Some(&mut buf.ancestry_checked),
                                ..Creation::new(&path, &self.principal, CreateOrigin::VerbFrame, "verb set-at")
                            };
                            ctx.hidden_answer(hidden, &data::own_writes(&buf.attrs, &buf.wrote))
                        })
                    })
                })
        };
        // ADR-0042: after the write's authority and before `final` and the size.
        let authorized = match authorized {
            Err(e) if !e.passed_property_lists() => Err(e),
            a => member_list::check(&buf.stored, &name, Some(&value)).and(a),
        };
        // `final` comes before the size, for a value this invocation holds as for a stored one.
        let checked = match (authorized, ctx.overlay_final_violation(&path, &name, &buf.attrs)) {
            (Ok(()) | Err(InvokeError::PropertyTooLarge(_)), Some(m)) => Err(InvokeError::PropertyFinal(m)),
            (a, _) => a,
        };
        let checked = checked
            // At the call, after the authorization gates; sized with the `$owner` a create stamps (restact#295).
            .and_then(|()| {
                let mut write = Creation {
                    creates: buf.pending_create,
                    recreates,
                    counted: leaves_set(&buf.wrote, &buf.attrs),
                    pending: pending_creates,
                    sized: Some(SizedRow {
                        base: &buf.attrs,
                        extra: Some((name.as_str(), &value)),
                        stamps_owner: buf.pending_create,
                    }),
                    no_subject: check_only,
                    verdict: Some(&mut buf.ancestry_checked),
                    ..Creation::new(&path, &self.principal, CreateOrigin::VerbFrame, "verb set-at")
                };
                ctx.admit(ADMISSION, &mut write).map(drop)
            });
        if let Err(e) = checked {
            return Err(self.write_error(e));
        }
        // After the caller's own checks, as the commit answers it.
        if ctx.registry.declaration_gone(&path, &name, &buf.trail) {
            return Err(invoke_error_to_ie(redeclared()));
        }
        buf.attrs.insert(name.clone(), value);
        buf.wrote.insert(name);
        if update && !buf.stored.is_empty() {
            d.updated.insert(path);
        }
        Ok(())
    }
}

impl HostState {
    /// Buffer a FOREIGN `remove-at` under atomic-invocation (ADR-0127 D5): the same early
    /// gates and write-authorization core as [`Self::buffer_foreign_set`], run against the
    /// buffered snapshot; the removal is recorded as a tombstone (written, absent from the
    /// overlay) and commits with the rest of the write set.
    fn buffer_foreign_remove(&mut self, path: String, name: String) -> std::result::Result<(), InvocationError> {
        if !is_addressable_object_path(&path) {
            return Err(ie("forbidden", "object path is empty or uses the reserved '@' namespace".into()));
        }
        if is_reserved_property(&name) {
            return Err(ie("forbidden", format!("'{name}' is in a reserved namespace")));
        }
        let ctx = self.ctx.clone();
        let mut incoming = crate::store::Attrs::new();
        incoming.insert(name.clone(), serde_json::Value::from(String::new()));
        if let Err(e) = data::write_stateless_refusal(&ctx.registry, &path, &incoming) {
            return Err(invoke_error_to_ie(e));
        }
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        if !d.foreign.contains_key(&path) {
            if d.foreign.len() >= MAX_FOREIGN_PATHS {
                return Err(ie(
                    "object-too-large",
                    format!("an invocation may write at most {MAX_FOREIGN_PATHS} distinct foreign objects"),
                ));
            }
            d.foreign.insert(path.clone(), ForeignBuf::load(&ctx, &path)?);
        }
        let buf = match d.foreign.get_mut(&path) {
            Some(b) => b,
            None => return Err(ie("internal", "foreign write buffer missing".into())),
        };
        // D1 step 4: an object stored in the invocation's view (the snapshot plus its writes).
        if buf.stored.is_empty() && !leaves_set(&buf.wrote, &buf.attrs) {
            return Err(ie("not-found", "object not found".into()));
        }
        // D1 step 5: the authority a `set-at` of the name needs. A non-reader refused it is answered
        // as at a free path, which for a removal is `not-found`.
        {
            let effective = ctx.write_policy(&path, &buf.stored, &self.principal);
            // The creation gate `buffer_foreign_set` runs at the call (ADR-0062 rule 5/ADR-0085): an
            // object with neither `$owner` nor `$policy` under a non-admitting anchor is refused here, as
            // `set-at` answers, rather than discarding the whole write set at the commit gate.
            let checked = ctx
                .check_creation_gate(&path, &buf.stored, &self.principal, false)
                .and_then(|()| effective.require_resolved())
                .and_then(|()| {
                    data::check_object_write(
                        &ctx.registry,
                        &path,
                        &self.principal,
                        &buf.stored,
                        &incoming,
                        &effective,
                        data::WriteFlags { policy_write_authorized: false, pending_create: buf.pending_create },
                    )
                })
                .map_err(|e| ctx.hidden_gate_refusal(&path, &buf.stored, &self.principal, true, e));
            // ADR-0042: after the removal's authority and before `final`, told to a non-reader too.
            let checked = match checked {
                Err(e) if !e.passed_property_lists() => Err(e),
                a => member_list::check(&buf.stored, &name, None).and(a),
            };
            if let Err(e) = checked {
                return Err(self.write_error(e));
            }
        }
        // D1 step 6: a `final` property that is set.
        if let Some(m) = ctx.overlay_final_violation(&path, &name, &buf.attrs) {
            return Err(self.write_error(InvokeError::PropertyFinal(m)));
        }
        if !hold_removal(&buf.wrote, &buf.attrs, &name)? {
            return Ok(());
        }
        buf.attrs.remove(&name);
        buf.wrote.insert(name);
        // A cancelled pending create is not counted, so its cached admission (the owner-count
        // decision) is re-run when it is created again (ADR-0127 D5).
        if buf.pending_create && !leaves_set(&buf.wrote, &buf.attrs) {
            buf.ancestry_checked = None;
        }
        Ok(())
    }
}

// ---- delete and delete-at (feature `object-delete`, restactd#2234) -----------------------------------------
//
// Each refusal rule is one small function here, shared by every call site.

/// A write to a path this frame deleted is a conflict, and the path stays closed for the rest of the frame. A
/// bound delete closes the bound object's own members, decided by property scope (`bound_member_closed`): a
/// `shared` member lives on the verb's definition object, which a literal route makes the bound object itself,
/// so it stays readable and writable after the delete.
fn write_after_delete_refusal() -> InvocationError {
    ie("conflict", "the object was deleted earlier in this invocation".into())
}

/// What a property write through `write_bound` or `write_at` does.
#[derive(Clone, Copy, PartialEq)]
enum PropWrite {
    Set,
    /// `set` with every check made and nothing stored: the caller has no subject to write.
    CheckOnly,
    /// `update-at` (ADR-0230): a stored object only.
    Update,
}

impl PropWrite {
    fn set(check_only: bool) -> Self {
        if check_only {
            Self::CheckOnly
        } else {
            Self::Set
        }
    }
}

/// Which compare-and-swap a verb called, with the value it stores.
enum Swap {
    Set {
        value: serde_json::Value,
    },
    /// `update-at-if`: never creates, and may compare another property.
    Update {
        value: serde_json::Value,
        compare: Option<String>,
    },
    /// `remove-at-if`: as `update-at-if`, with a removal in place of the write.
    Remove {
        compare: Option<String>,
    },
}

impl Swap {
    fn name(&self) -> &'static str {
        match self {
            Swap::Set { .. } => "set-at-if",
            Swap::Update { .. } => "update-at-if",
            Swap::Remove { .. } => "remove-at-if",
        }
    }

    /// The value the swap stores, `None` for a removal.
    fn value(&self) -> Option<&serde_json::Value> {
        match self {
            Swap::Set { value } | Swap::Update { value, .. } => Some(value),
            Swap::Remove { .. } => None,
        }
    }

    fn into_value(self) -> Option<serde_json::Value> {
        match self {
            Swap::Set { value } | Swap::Update { value, .. } => Some(value),
            Swap::Remove { .. } => None,
        }
    }
}

/// A removal, update, delete or remove-bytes of a path this frame deleted finds nothing (the draft's removal rule).
fn removal_after_delete_refusal() -> InvocationError {
    ie("not-found", "object not found".into())
}

/// A refusal of a write that never creates, for a caller who may not read the object. A store fault is not a
/// hidden object and stays visible, and `final` and the size are reached only by a caller who may write.
fn as_absent(e: Deny) -> Deny {
    match e {
        _ if e.passed_property_lists() => e,
        Deny::Refused { ref code, .. } if code == "unavailable" => e,
        _ => Deny::Refused { code: "not-found".to_string(), detail: "object not found".to_string() },
    }
}

/// A bound delete the commit refuses fails the invocation, and the frame's other bound writes are not committed.
/// A target that is gone by then (deleted by another writer, or no longer readable) is a conflict, not a verb `not-found`.
fn commit_time_not_found() -> InvokeError {
    InvokeError::Refused {
        code: "conflict".into(),
        detail: "the object changed before the invocation committed its delete".into(),
    }
}

/// The bound delete's checks at commit (conditional level), under the commit's locks and before any name is judged,
/// so a caller who may not delete is answered by them alone.
fn check_bound_delete(
    ctx: &ExecCtx,
    d: &ObjData,
    principal: &Principal,
) -> std::result::Result<data::DeleteChecked, InvokeError> {
    data::refuse_unaddressable_delete(&d.object_path)?;
    let (mode, departing) = (ctx.verb_delete_mode(), Default::default());
    ctx.delete_checks_locked(&d.object_path, principal, mode, None, &departing).map_err(|e| match e {
        InvokeError::NotFound => commit_time_not_found(),
        other => other,
    })
}

impl HostState {
    /// A write of `name` on the bound object is closed when the bound object's path is deleted and `name` is not a
    /// `shared` member. Decided by the property's scope, not by the path it lands on: a `shared` member lives on the
    /// definition object, which is the bound object itself for a literal route.
    fn bound_member_closed(&self, name: &str) -> bool {
        let Some(d) = self.data.as_ref() else { return false };
        d.closed_paths.contains(&d.object_path)
            && !self.ctx.registry.resolve_property(&d.object_path, name).is_some_and(|r| r.is_shared())
    }

    /// This frame deleted `path`, the bound object or another.
    fn path_closed(&self, path: &str) -> bool {
        self.data.as_ref().is_some_and(|d| d.closed_paths.contains(path))
    }

    /// The refusals every delete makes first, none of which reads stored state.
    fn delete_prelude(&self) -> std::result::Result<(), InvocationError> {
        self.write_refusal()?;
        self.refuse_past_wall()
    }

    /// The refusal decided from the path alone: a reserved delegation path, which the data plane answers as absent and
    /// every other verb write refuses.
    fn delete_path_refusal(&self, path: &str) -> std::result::Result<(), InvocationError> {
        data::write_stateless_refusal(&self.ctx.registry, path, &crate::store::Attrs::new())
            .map_err(invoke_error_to_ie)?;
        Ok(())
    }

    /// `delete`: the bound object is marked deleted in the frame's buffer and removed when the invocation
    /// commits. The authority is decided now, against the snapshot, so the guest sees a refusal at the call; the
    /// commit decides it again against the stored state.
    fn delete_value(&mut self) -> std::result::Result<(), InvocationError> {
        self.delete_prelude()?;
        let Some(path) = self.data.as_ref().map(|d| d.object_path.clone()) else {
            return Err(ie("forbidden", "object-data state unavailable".into()));
        };
        self.target_refusal(&path)?;
        self.delete_path_refusal(&path)?;
        {
            let Some(d) = self.data.as_ref() else {
                return Err(ie("forbidden", "object-data state unavailable".into()));
            };
            if d.deleted {
                return Err(removal_after_delete_refusal());
            }
            // Nothing stored and nothing pending: there is no object in this frame's view.
            if d.stored_instance.is_empty() && !leaves_set(&d.wrote_instance, &d.instance_attrs) {
                return Err(ie("not-found", "object not found".into()));
            }
            // The frame is the creator of a pending object, which has no stored policy to ask.
            if !d.pending_create {
                self.ctx
                    .delete_refusal_at_call(
                        &path,
                        &d.stored_instance,
                        &self.principal,
                        self.ctx.verb_delete_mode(),
                        &d.closed_paths,
                        &d.pending_created(),
                    )
                    .map_err(object_write_error_to_ie)?;
            }
        }
        if let Some(d) = self.data.as_mut() {
            // A blob staged by `set-bytes` goes with the object: its hold is dropped, its bytes stay pinned for the tree.
            self.call_stack.release_hold(&mut d.blob_holds, &path);
            d.deleted = true;
            d.closed_paths.insert(path);
            d.instance_attrs.clear();
            d.wrote_instance.clear();
            d.forget_inherited();
        }
        Ok(())
    }

    /// Buffer a FOREIGN `delete-at` where the frame's writes commit together: the snapshot and 32-path cap of
    /// [`Self::buffer_foreign_remove`] and the refusals the commit will run, decided now against the snapshot so
    /// the guest sees one at the call. The path leaves with the write set, or not at all.
    fn buffer_foreign_delete(&mut self, path: &str) -> std::result::Result<(), InvocationError> {
        let ctx = self.ctx.clone();
        let mode = ctx.verb_delete_mode();
        let Some(d) = self.data.as_mut() else {
            return Err(ie("forbidden", "object-data state unavailable".into()));
        };
        if !d.foreign.contains_key(path) {
            if d.foreign.len() >= MAX_FOREIGN_PATHS {
                return Err(ie(
                    "object-too-large",
                    format!("an invocation may write at most {MAX_FOREIGN_PATHS} distinct foreign objects"),
                ));
            }
            d.foreign.insert(path.to_string(), ForeignBuf::load(&ctx, path)?);
        }
        let created = d.pending_created();
        let Some(buf) = d.foreign.get_mut(path) else {
            return Err(ie("internal", "foreign write buffer missing".into()));
        };
        // Nothing stored and nothing pending: there is no object in this frame's view.
        if buf.stored.is_empty() && !leaves_set(&buf.wrote, &buf.attrs) {
            return Err(ie("not-found", "object not found".into()));
        }
        // The frame is the creator of a pending object, which has no stored policy to ask.
        if !buf.pending_create {
            ctx.delete_refusal_at_call(path, &buf.stored, &self.principal, mode, &d.closed_paths, &created)
                .map_err(object_write_error_to_ie)?;
        }
        self.call_stack.release_hold(&mut d.blob_holds, path);
        buf.deleted = true;
        buf.attrs.clear();
        buf.wrote.clear();
        Ok(())
    }

    /// `delete-at`: another object is deleted at the call, as a foreign `set-at` commits at the call, by the shared
    /// delete body under the object's lock (the hook fires after it); where the frame's writes commit together it
    /// is buffered with them instead. The bound path is `delete`.
    fn delete_at_value(&mut self, path: String) -> std::result::Result<(), InvocationError> {
        self.delete_prelude()?;
        refuse_unstorable(Some(&path), "", &[])?;
        if !is_addressable_object_path(&path) {
            return Err(ie("forbidden", "object path is empty or uses the reserved '@' namespace".into()));
        }
        if self.data.as_ref().is_some_and(|d| d.object_path == path) {
            return self.delete_value();
        }
        self.target_refusal(&path)?;
        self.delete_path_refusal(&path)?;
        if self.path_closed(&path) {
            return Err(removal_after_delete_refusal());
        }
        if self.atomic() {
            self.buffer_foreign_delete(&path)?;
        } else {
            let mode = self.ctx.verb_delete_mode();
            let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
            self.ctx.object_delete_as(&path, &self.principal, mode, None).map_err(object_write_error_to_ie)?;
        }
        if let Some(d) = self.data.as_mut() {
            d.closed_paths.insert(path);
        }
        // A deleted holder no longer gives the bound object its inherited values: resolve them afresh.
        self.forget_inherited();
        Ok(())
    }
}

// ---- remove-bytes and remove-bytes-at (feature `object-binary-write`, restactd#2234) -------------------------

impl HostState {
    /// `remove-bytes` (`path` `None`) and `remove-bytes-at`: take the binary value off the bound object or off
    /// `path`, authorized as the binary `PUT` by the runs-as-caller would be. The bound removal and an atomic
    /// foreign one are buffered tombstones of the whole reference; at the default level a foreign one commits at
    /// the call.
    fn remove_bytes_value(&mut self, path: Option<String>) -> std::result::Result<(), InvocationError> {
        self.write_refusal()?;
        refuse_unstorable(path.as_deref(), "", &[])?;
        self.refuse_past_wall()?;
        if let Some(p) = path.as_deref() {
            if !is_addressable_object_path(p) {
                return Err(ie("forbidden", "object path is empty or uses the reserved '@' namespace".into()));
            }
        }
        let bound_path = self.data.as_ref().map(|d| d.object_path.clone());
        // A `remove-bytes-at` of the verb's own bound object is `remove-bytes`.
        let (target, bound) = match (path, bound_path) {
            (Some(p), b) => {
                let bound = b.as_deref() == Some(p.as_str());
                (p, bound)
            }
            (None, Some(b)) if !b.is_empty() => (b, true),
            _ => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        self.target_refusal(&target)?;
        if self.path_closed(&target) {
            return Err(removal_after_delete_refusal());
        }
        // The refusals `set-bytes` meets before any store access (the reserved delegation
        // paths), so an absent and a held path answer alike and a removal never probes them.
        let ctx = self.ctx.clone();
        ctx.check_blob_input(&target, "", 0).map_err(invoke_error_to_ie)?;
        data::write_stateless_refusal(&ctx.registry, &target, &crate::store::Attrs::new())
            .map_err(invoke_error_to_ie)?;
        if bound {
            return self.remove_bound_bytes();
        }
        if self.atomic() {
            return self.buffer_foreign_blob_removal(&target);
        }
        let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
        self.ctx.object_remove_blob(&target, &self.principal).map_err(object_write_error_to_ie)?;
        Ok(())
    }

    /// The bound removal: the three reference members become tombstones in the overlay and commit with the frame's
    /// other bound writes. A blob this frame staged is dropped from its hold; its bytes stay pinned for the tree.
    fn remove_bound_bytes(&mut self) -> std::result::Result<(), InvocationError> {
        let Some(path) = self.data.as_ref().map(|d| d.object_path.clone()) else {
            return Err(ie("forbidden", "object-data state unavailable".into()));
        };
        let ctx = self.ctx.clone();
        let Some(d) = self.data.as_mut() else {
            return Err(ie("forbidden", "object-data state unavailable".into()));
        };
        let in_view = !d.stored_instance.is_empty() || leaves_set(&d.wrote_instance, &d.instance_attrs);
        if !in_view {
            return Err(object_write_error_to_ie(data::remove_bytes_absent_object()));
        }
        // The frame is the creator of a pending object, which has no stored policy to ask.
        if !d.pending_create {
            let cs = &self.call_stack;
            let inflight = |o: &str| cs.inflight_of(o, &path, 0);
            ctx.remove_blob_gate(&path, &self.principal, &d.stored_instance, &inflight)
                .map_err(object_write_error_to_ie)?;
        }
        // Marked even when the snapshot shows no blob: the commit decides from the stored row, which a child or a
        // concurrent writer may have given one since.
        if d.instance_attrs.contains_key("$blob") {
            self.call_stack.release_hold(&mut d.blob_holds, &path);
        }
        data::drop_blob_ref(&mut d.instance_attrs);
        d.wrote_instance.extend(data::BLOB_REF_KEYS.iter().map(|k| (*k).to_string()));
        // A cancelled pending create is not counted: re-run its admission on re-creation (ADR-0127 D5).
        if d.pending_create && !leaves_set(&d.wrote_instance, &d.instance_attrs) {
            d.ancestry_checked = None;
        }
        Ok(())
    }

    /// Buffer a FOREIGN `remove-bytes-at` under atomic-invocation: the snapshot and 32-path cap of
    /// [`Self::buffer_foreign_remove`], the binary write's gate, and tombstones that commit with the write set.
    fn buffer_foreign_blob_removal(&mut self, path: &str) -> std::result::Result<(), InvocationError> {
        let ctx = self.ctx.clone();
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        if !d.foreign.contains_key(path) {
            if d.foreign.len() >= MAX_FOREIGN_PATHS {
                return Err(ie(
                    "object-too-large",
                    format!("an invocation may write at most {MAX_FOREIGN_PATHS} distinct foreign objects"),
                ));
            }
            d.foreign.insert(path.to_string(), ForeignBuf::load(&ctx, path)?);
        }
        let Some(buf) = d.foreign.get_mut(path) else {
            return Err(ie("internal", "foreign write buffer missing".into()));
        };
        if buf.stored.is_empty() && !leaves_set(&buf.wrote, &buf.attrs) {
            return Err(object_write_error_to_ie(data::remove_bytes_absent_object()));
        }
        if !buf.pending_create {
            let cs = &self.call_stack;
            let inflight = |o: &str| cs.inflight_of(o, path, 0);
            ctx.remove_blob_gate(path, &self.principal, &buf.stored, &inflight).map_err(object_write_error_to_ie)?;
        }
        if buf.attrs.contains_key("$blob") {
            self.call_stack.release_hold(&mut d.blob_holds, path);
        }
        data::drop_blob_ref(&mut buf.attrs);
        buf.wrote.extend(data::BLOB_REF_KEYS.iter().map(|k| (*k).to_string()));
        if buf.pending_create && !leaves_set(&buf.wrote, &buf.attrs) {
            buf.ancestry_checked = None;
        }
        Ok(())
    }
}

// object.get / object.set — gated, ACL- and scope-aware data access (ADR-0023).
// The interface is only linked for verbs whose world imports `object`, and is
// additionally gated on the EFFECTIVE (attenuated) capability set, mirroring
// `compose`. Reads/writes operate on the bound object `this`; the authorization
// (whole-object `$policy`, per-property scope/`final`/ACL resolved REGISTRY-WIDE,
// using the OBJECT's `$owner`) is the SAME decision core the data plane applies —
// `ExecCtx::buffered_prop_read`/`buffered_prop_write_check` mirror
// `read_object`/`write_object_props` (C1) — so the capability can never read or
// write what the runs-as-caller could not. The VALUES are served from this
// invocation's buffered snapshot (read-your-writes; merged back on success).
impl rest_act::plugin::object::Host for HostState {
    fn path(&mut self) -> Option<String> {
        // ADR-0080, feature `object-self-path`. Deny-by-default on the `object`
        // grant, exactly as `shape`/`get-bytes` do — `none`, not an error, since a
        // denied read is indistinguishable from an absent one throughout this
        // interface.
        if !self.effective.data {
            return None;
        }
        // `self.data.object_path` is the CONCRETE object of THIS frame's route
        // (`split_route(route).0`), not the definition pattern the verb resolved
        // through — so `ws/{id}/pages/{id}:render` invoked on `ws/w1/pages/p3`
        // reads `ws/w1/pages/p3`. Every invocation path funnels through
        // `invoke_core`/`invoke_native` with a concrete route, so this holds
        // identically for a direct HTTP invoke, an accessor dispatch (`foo:get`),
        // a lifecycle hook (`fire_hook` builds `<mutated object>:<hook>`), a
        // schedule/subscription firing, and a composed sub-verb — which sees ITS
        // OWN bound object, because each frame carries its own `HostState`.
        //
        // An `unbound` verb (route `:name`) has `object_path == ""` — there is no
        // object, so report `none` rather than an empty string a guest would have
        // to special-case. Purely a property of the invocation: no store read, no
        // principal dependence (so `runs-as=owner` does not change it), and
        // unaffected by buffered writes.
        let p = &self.data.as_ref()?.object_path;
        if p.is_empty() {
            return None;
        }
        Some(p.clone())
    }

    fn get(&mut self, name: String) -> wasmtime::Result<Option<PropertyValue>> {
        let v = self.get_value(name).map_err(|e| wasmtime::Error::new(StoreFaultTrap(e)))?;
        Ok(v.map(|v| value_out(&v)))
    }

    fn set(
        &mut self,
        name: String,
        value: PropertyValue,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let _probe = write_probe_scope(self.wall.deadline);
        let r = match value_in(value) {
            Ok(value) => self.set_value(name, value, false),
            Err(e) => Err(invoke_error_to_ie(e)),
        };
        trap_on_probe_timeout(r)
    }

    fn get_at(&mut self, path: String, name: String) -> wasmtime::Result<Option<PropertyValue>> {
        let path = strip_leading_slash(path);
        let v = self.get_at_value(path, name).map_err(|e| wasmtime::Error::new(StoreFaultTrap(e)))?;
        Ok(v.map(|v| value_out(&v)))
    }

    fn get_many_at(&mut self, path: String, names: Vec<String>) -> wasmtime::Result<Vec<(String, PropertyValue)>> {
        let given = self
            .get_many_at_values(strip_leading_slash(path), names)
            .map_err(|e| wasmtime::Error::new(StoreFaultTrap(e)))?;
        Ok(given.into_iter().map(|(name, value)| (name, value_out(&value))).collect())
    }

    fn set_at(
        &mut self,
        path: String,
        name: String,
        value: PropertyValue,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        let _probe = write_probe_scope(self.wall.deadline);
        let r = match value_in(value) {
            Ok(value) => self.set_at_value(path, name, value, false),
            Err(e) => Err(invoke_error_to_ie(e)),
        };
        trap_on_probe_timeout(r)
    }

    fn set_at_if(
        &mut self,
        path: String,
        name: String,
        value: PropertyValue,
        expected: Option<PropertyValue>,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        let _probe = write_probe_scope(self.wall.deadline);
        let r = (|| {
            let value = value_in(value).map_err(invoke_error_to_ie)?;
            let expected = expected.map(value_in).transpose().map_err(invoke_error_to_ie)?;
            self.set_at_if_value(path, name, value, expected)
        })();
        trap_on_probe_timeout(r)
    }

    fn update_at(
        &mut self,
        path: String,
        name: String,
        value: PropertyValue,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        let _probe = write_probe_scope(self.wall.deadline);
        let r = match value_in(value) {
            Ok(value) => self.write_at(path, name, value, PropWrite::Update),
            Err(e) => Err(invoke_error_to_ie(e)),
        };
        trap_on_probe_timeout(r)
    }

    fn update_at_if(
        &mut self,
        path: String,
        name: String,
        value: PropertyValue,
        expected: Option<PropertyValue>,
        compare: Option<String>,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        let _probe = write_probe_scope(self.wall.deadline);
        let r = (|| {
            let value = value_in(value).map_err(invoke_error_to_ie)?;
            let expected = expected.map(value_in).transpose().map_err(invoke_error_to_ie)?;
            self.swap_at(path, name, expected, Swap::Update { value, compare })
        })();
        trap_on_probe_timeout(r)
    }

    fn remove(&mut self, name: String) -> std::result::Result<(), InvocationError> {
        self.open_after_refusal()?;
        // D1 step 1: the `object` grant.
        if !self.effective.data {
            return Err(ie("forbidden", not_granted(&self.verb, "object-data", "object", self.own.data)));
        }
        // D1 step 2: function purity. Nothing is buffered.
        if self.kind == VerbKind::Function {
            return Err(ie("forbidden-side-effect", format!("function '{}' may not write object data", self.verb)));
        }
        refuse_unstorable(None, &name, &[])?;
        // D1 step 3: the name checks `set` makes, and the reserved `@` namespace.
        if is_reserved_property(&name) {
            return Err(ie("forbidden", format!("'{name}' is in a reserved namespace")));
        }
        // Before the stateful step 4 below, so a target outside the scope answers alike whether or not it exists.
        self.bound_target_refusal(&name)?;
        if self.bound_member_closed(&name) {
            return Err(removal_after_delete_refusal());
        }
        let decide = |this: &Self| {
            // D1 step 4: an instance-scoped (or undeclared) name needs an object stored in the
            // invocation's view; a `shared` name of this verb's own state needs none.
            // D1 step 5: the authority a `set` of the same name needs. A caller refused it who may
            // not read the object gets a free path's `not-found` (step 4); `property-final` is
            // step 6, reached only with it. A verb's own `shared` name answers alike at both paths.
            let hidden_existing = this.bound_stored_target(&name)?;
            let d = match this.data.as_ref() {
                Some(d) => d,
                None => return Err(ie("forbidden", "object-data state unavailable".into())),
            };
            let decided = if hidden_existing {
                this.ctx.buffered_prop_write_decide(
                    &d.object_path,
                    &d.stored_instance,
                    &d.shared_attrs,
                    &d.def_path,
                    &this.principal,
                    &name,
                    None,
                    d.pending_create,
                )
            } else {
                this.ctx.buffered_prop_write_check(
                    &d.object_path,
                    &d.stored_instance,
                    &d.shared_attrs,
                    &d.def_path,
                    &this.principal,
                    &name,
                    d.pending_create,
                )
            };
            // ADR-0042: after the removal's authority and before `final`, told to a non-reader too.
            let authorized = match &decided {
                Ok(shared) => !shared,
                Err(e) if e.passed_property_lists() => d.stored_instance.contains_key(&name),
                Err(_) => false,
            };
            if authorized {
                member_list::check(&d.stored_instance, &name, None).map_err(invoke_error_to_ie)?;
            }
            Ok(if hidden_existing { decided.map_err(as_absent) } else { decided })
        };
        let mut decision = decide(self)?;
        if matches!(decision, Ok(true)) && self.load_shared_late().map_err(invoke_error_to_ie)? {
            decision = decide(self)?;
        }
        let d = match self.data.as_mut() {
            Some(d) => d,
            None => return Err(ie("forbidden", "object-data state unavailable".into())),
        };
        match decision {
            Ok(true) => {
                d.shared_attrs.remove(&name);
                d.wrote_shared.insert(name);
                Ok(())
            }
            Ok(false) => {
                // D1 step 6: a `final` property that is set.
                if let Some(m) = self.ctx.overlay_final_violation(&d.object_path, &name, &d.instance_attrs) {
                    return Err(self.write_error(InvokeError::PropertyFinal(m)));
                }
                // D1 step 7: buffered as a tombstone: written, and absent from the overlay.
                if !hold_removal(&d.wrote_instance, &d.instance_attrs, &name)? {
                    return Ok(());
                }
                d.instance_attrs.remove(&name);
                d.wrote_instance.insert(name);
                // A cancelled pending create is not counted: re-run its admission on re-creation (ADR-0127 D5).
                if d.pending_create && !leaves_set(&d.wrote_instance, &d.instance_attrs) {
                    d.ancestry_checked = None;
                }
                Ok(())
            }
            Err(Deny::Forbidden(m)) => Err(ie("forbidden", m)),
            Err(Deny::PropertyForbidden(m)) => Err(self.write_error(InvokeError::PropertyForbidden(m))),
            Err(Deny::PropertyFinal(m)) => Err(self.write_error(InvokeError::PropertyFinal(m))),
            Err(Deny::PropertyTooLarge(m)) => Err(self.write_error(InvokeError::PropertyTooLarge(m))),
            Err(Deny::Refused { code, detail }) => Err(ie(&code, detail)),
        }
    }

    // ADR-0173 D7: the real runs-as subject through the same write paths as `set`/`set-at`; the
    // anonymous principal has none, so it runs the checks of a write of "" and then refuses.
    fn set_subject(&mut self, name: String) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        // Consent is decided before the probe scope opens, so a refused call walks no ancestors.
        if let Err(e) = self.subject_consent() {
            return Ok(Err(e));
        }
        let _probe = write_probe_scope(self.wall.deadline);
        let (v, check_only) = self.subject_write();
        trap_on_probe_timeout(self.set_value(name, v, check_only))
    }

    fn set_subject_at(
        &mut self,
        path: String,
        name: String,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        // Consent is decided before the probe scope opens, so a refused call walks no ancestors.
        if let Err(e) = self.subject_consent() {
            return Ok(Err(e));
        }
        let _probe = write_probe_scope(self.wall.deadline);
        let (v, check_only) = self.subject_write();
        trap_on_probe_timeout(self.set_at_value(strip_leading_slash(path), name, v, check_only))
    }

    fn remove_at(&mut self, path: String, name: String) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        PROBE_TIMED_OUT.with(|c| c.set(false));
        trap_on_probe_timeout((|| -> std::result::Result<(), InvocationError> {
            self.open_after_refusal()?;
            if !self.effective.data {
                return Err(ie("forbidden", not_granted(&self.verb, "object-data", "object", self.own.data)));
            }
            if self.kind == VerbKind::Function {
                return Err(ie("forbidden-side-effect", format!("function '{}' may not write object data", self.verb)));
            }
            refuse_unstorable(Some(&path), &name, &[])?;
            self.refuse_past_wall()?;
            // A `remove-at` of the verb's own bound object is `remove`.
            let is_bound = self.data.as_ref().map(|d| d.object_path == path).unwrap_or(false);
            if is_bound {
                return self.remove(name);
            }
            self.target_refusal(&path)?;
            if self.path_closed(&path) {
                return Err(removal_after_delete_refusal());
            }
            if self.atomic() {
                self.buffer_foreign_remove(path, name)?;
            } else {
                let _held = self.call_stack.hold_pending(&self.ctx, &self.principal, self.data.as_ref());
                self.ctx.object_remove_at(&path, &name, &self.principal).map_err(|e| self.write_error(e))?;
            }
            // The removal may have exposed a farther holder's value, or the default.
            self.forget_inherited();
            Ok(())
        })())
    }

    fn remove_at_if(
        &mut self,
        path: String,
        name: String,
        expected: Option<PropertyValue>,
        compare: Option<String>,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        let _probe = write_probe_scope(self.wall.deadline);
        let r = (|| {
            let expected = expected.map(value_in).transpose().map_err(invoke_error_to_ie)?;
            self.swap_at(path, name, expected, Swap::Remove { compare })
        })();
        trap_on_probe_timeout(r)
    }

    fn shape(&mut self) -> wasmtime::Result<rest_act::plugin::object::ObjectShape> {
        if !self.effective.data {
            return Ok(empty_object_shape());
        }
        // `this` is the concrete object the verb was invoked on — always present
        // once `effective.data` holds (the `None` arm is unreachable given that
        // invariant; defensive, mirroring `set`).
        let object_path = match self.data.as_ref() {
            Some(d) => d.object_path.clone(),
            None => return Ok(empty_object_shape()),
        };
        let shape = self
            .ctx
            .object_shape_checked_until(&object_path, &self.principal, self.wall.deadline)
            .map_err(|e| wasmtime::Error::new(StoreFaultTrap(e)))?;
        Ok(object_shape_to_wit(shape))
    }

    fn shape_at(&mut self, path: String) -> wasmtime::Result<rest_act::plugin::object::ObjectShape> {
        let path = strip_leading_slash(path);
        if !self.effective.data || !is_addressable_object_path(&path) {
            return Ok(empty_object_shape());
        }
        let shape = self
            .ctx
            .object_shape_checked_until(&path, &self.principal, self.wall.deadline)
            .map_err(|e| wasmtime::Error::new(StoreFaultTrap(e)))?;
        Ok(object_shape_to_wit(shape))
    }

    fn get_bytes(&mut self) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
        // Binary read of the bound object `this` (ADR-0053). Gated on the `object`
        // grant; the object-level read policy is applied in `object_get_blob_checked`.
        if !self.effective.data {
            return Ok(None);
        }
        let Some(path) = self.data.as_ref().map(|d| d.object_path.clone()) else { return Ok(None) };
        self.read_blob(&path)
    }

    fn get_bytes_at(&mut self, path: String) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
        let path = strip_leading_slash(path);
        // Parity with `shape_at`/`get_at`: gate on the grant + reject unaddressable paths
        // up front. (`object_get_blob_checked` re-checks addressability, so this is defensive.)
        if !self.effective.data || !is_addressable_object_path(&path) {
            return Ok(None);
        }
        self.read_blob(&path)
    }

    fn set_bytes(
        &mut self,
        content_type: String,
        data: Vec<u8>,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let _probe = write_probe_scope(self.wall.deadline);
        trap_on_probe_timeout(self.set_bytes_value(None, content_type, data))
    }

    fn set_bytes_at(
        &mut self,
        path: String,
        content_type: String,
        data: Vec<u8>,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let _probe = write_probe_scope(self.wall.deadline);
        trap_on_probe_timeout(self.set_bytes_value(Some(strip_leading_slash(path)), content_type, data))
    }

    fn delete(&mut self) -> std::result::Result<(), InvocationError> {
        self.delete_value()
    }

    fn delete_at(&mut self, path: String) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        PROBE_TIMED_OUT.with(|c| c.set(false));
        trap_on_probe_timeout(self.delete_at_value(path))
    }

    fn remove_bytes(&mut self) -> std::result::Result<(), InvocationError> {
        self.remove_bytes_value(None)
    }

    fn remove_bytes_at(&mut self, path: String) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let path = strip_leading_slash(path);
        PROBE_TIMED_OUT.with(|c| c.set(false));
        trap_on_probe_timeout(self.remove_bytes_value(Some(path)))
    }

    fn query_select(
        &mut self,
        prefix: String,
        order_by: Option<String>,
        descending: bool,
        predicate: Option<(String, String)>,
        limit: u32,
        cursor: Option<rest_act::plugin::object::QueryCursor>,
        properties: Vec<String>,
    ) -> wasmtime::Result<rest_act::plugin::object::QueryPage> {
        self.query_rows(prefix, order_by, descending, predicate, limit, cursor, Some(properties))
    }

    fn query(
        &mut self,
        prefix: String,
        order_by: Option<String>,
        descending: bool,
        predicate: Option<(String, String)>,
        limit: u32,
        cursor: Option<rest_act::plugin::object::QueryCursor>,
    ) -> wasmtime::Result<rest_act::plugin::object::QueryPage> {
        self.query_rows(prefix, order_by, descending, predicate, limit, cursor, None)
    }
}

impl HostState {
    /// The body of `query` and `query-select`; `properties` is the selection as the guest gave it.
    #[allow(clippy::too_many_arguments)]
    fn query_rows(
        &mut self,
        prefix: String,
        order_by: Option<String>,
        descending: bool,
        predicate: Option<(String, String)>,
        limit: u32,
        cursor: Option<rest_act::plugin::object::QueryCursor>,
        properties: Option<Vec<String>>,
    ) -> wasmtime::Result<rest_act::plugin::object::QueryPage> {
        // ADR-0071, feature `verb-object-query`. Deny-by-default on the `object` grant,
        // exactly as `shape`/`shape-at` do (an empty page, not an error — a read-denied
        // result is indistinguishable from an empty one throughout this interface).
        if !self.effective.data {
            return Ok(empty_query_page());
        }
        // Counted as given, before the set drops repeats.
        if properties.as_ref().is_some_and(|p| p.len() > MAX_OBJECT_KEYS) {
            return Err(wasmtime::Error::new(StoreFaultTrap(InvokeError::Refused {
                code: "invalid-input".to_string(),
                detail: format!("at most {MAX_OBJECT_KEYS} properties may be selected"),
            })));
        }
        // A reserved name is never carried in a selected row.
        let select: Option<std::collections::BTreeSet<String>> =
            properties.map(|p| p.into_iter().filter(|name| !is_reserved_property(name)).collect());
        // Before the grammar check and the cursor: a cursor is bound to the prefix without the '/'.
        let prefix = strip_leading_slash(prefix);
        // A prefix the listing refuses fails the call whatever the cursor holds, so it is judged before the
        // cursor is looked at. It follows the grant check: a verb without the grant gets an empty page for every
        // argument.
        if let Some(why) = crate::object_list::prefix_refusal(&prefix) {
            return Err(wasmtime::Error::new(PageTokenError::PrefixRefused(why)));
        }
        // ADR-0071 A2/A5: the cursor is a SEALED token carried in `order-value`; `path` is
        // always empty on the wire. A cursor with a path, or one this host did not issue for
        // this exact query and caller, is refused (the guest traps, mapped to `invalid-input`).
        let token = match &cursor {
            Some(c) if !c.path.is_empty() => return Err(wasmtime::Error::new(PageTokenError::Refused)),
            Some(c) => Some(c.order_value.as_str()),
            None => None,
        };
        // Runs AS the caller: `ExecCtx::verb_query` applies the SAME whole-object
        // `$policy` + per-property ACL gate as `get-at`, so the binding is a batching
        // accelerator over reads the caller could already have made one at a time —
        // never a widening of authority. It is a pure read, so (unlike `set-at` /
        // `set-at-if`) there is no function-purity refusal: view verbs are functions,
        // and they are the whole point of the binding.
        //
        // COMMITTED state only: this deliberately does not read through the invocation's
        // buffered bound-object writes (nor, under `atomic-invocation`, through buffered
        // foreign ones) — `shape`/`shape-at` set that precedent, and a page assembled
        // half from committed rows and half from in-flight ones would have no coherent
        // ordering or cursor. A verb needing its own in-flight value uses `get`.
        let order_by = order_by.as_deref();
        let predicate = predicate.as_ref().map(|(k, v)| (k.as_str(), v.as_str()));
        let (who, deadline) = (&self.principal, self.wall.deadline);
        let bytes = data::verb_page_bytes(
            self.script_heap.map_or(self.max_memory, |heap| heap.min(self.max_memory)),
            self.page_divisor,
        );
        let page = match &select {
            None => self.ctx.verb_query(&prefix, order_by, descending, predicate, limit, token, who, deadline, bytes),
            Some(names) => self
                .ctx
                .verb_query_select(&prefix, order_by, descending, predicate, limit, token, who, deadline, bytes, names),
        };
        let (rows, next) = page.map_err(wasmtime::Error::new)?;
        Ok(rest_act::plugin::object::QueryPage {
            objects: rows
                .into_iter()
                .map(|o| rest_act::plugin::object::QueryObject {
                    path: o.path,
                    // `BTreeMap` iteration order — the pairs cross the boundary sorted
                    // by name, so a guest sees a deterministic shape.
                    properties: o.readable.iter().map(|(k, v)| (k.clone(), value_out(v))).collect(),
                    // Rank 1 (a string, the path, or an absent property) is `text`; 2-5 hold canonical JSON.
                    order_value: if o.order_rank >= 2 {
                        PropertyValue::Json(o.order_value)
                    } else {
                        PropertyValue::Text(o.order_value)
                    },
                })
                .collect(),
            cursor: next.map(|t| rest_act::plugin::object::QueryCursor { order_value: t, path: String::new() }),
        })
    }
}

/// The empty query page (no rows, no continuation) — returned when the `object`
/// capability is not granted (deny-by-default, mirroring [`empty_object_shape`]).
fn empty_query_page() -> rest_act::plugin::object::QueryPage {
    rest_act::plugin::object::QueryPage { objects: Vec::new(), cursor: None }
}

/// The empty object shape (no readable properties/children/verbs) — returned when
/// the capability is not granted or the path is unaddressable (deny-by-default).
fn empty_object_shape() -> rest_act::plugin::object::ObjectShape {
    rest_act::plugin::object::ObjectShape { properties: Vec::new(), children: Vec::new(), verbs: Vec::new() }
}

/// Map the host-side [`data::ObjShape`] to the WIT `object-shape` record.
fn object_shape_to_wit(s: data::ObjShape) -> rest_act::plugin::object::ObjectShape {
    rest_act::plugin::object::ObjectShape { properties: s.properties, children: s.children, verbs: s.verbs }
}

// event.publish — gated event emission on a topic (ADR-0039). Linked only for a
// verb whose world imports `event`, and additionally gated on the EFFECTIVE
// capability set (attenuated down the tree like `compose`/`object`). The host
// appends to the topic's ring buffer and fans out to SSE subscribers; the
// publisher's compute is already metered by the enclosing invocation.
impl rest_act::plugin::event::Host for HostState {
    fn publish(
        &mut self,
        topic: String,
        name: String,
        data: String,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        self.publish_event(topic, name, data, false)
    }

    fn publish_ephemeral(
        &mut self,
        topic: String,
        name: String,
        data: String,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        self.publish_event(topic, name, data, true)
    }
}

impl HostState {
    /// Both event publishes: the same checks, in one order, with the same codes (ADR-0233 D1).
    fn publish_event(
        &mut self,
        topic: String,
        name: String,
        data: String,
        ephemeral: bool,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        let topic = strip_leading_slash(topic);
        PROBE_TIMED_OUT.with(|c| c.set(false));
        trap_on_probe_timeout((|| -> std::result::Result<(), InvocationError> {
            self.open_after_refusal()?;
            // Function purity (C2): publishing an event is an observable side effect, so a `function` may not
            // publish. Judged before the grant, which a function never holds.
            if self.kind == VerbKind::Function {
                return Err(ie("forbidden-side-effect", format!("function '{}' may not publish events", self.verb)));
            }
            if !self.effective.event {
                return Err(ie("forbidden", not_granted(&self.verb, "event-publish", "event", self.own.event)));
            }
            // Before the topic is validated and before the payload is charged, retained, buffered or delivered, as for
            // `set-at`: a refused event leaves no trace.
            self.scope_refusal(&topic)?;
            if topic.len() > crate::events::MAX_TOPIC_BYTES {
                return Err(ie(
                    "invalid-input",
                    format!("event topic is {} bytes; limit is {}", topic.len(), crate::events::MAX_TOPIC_BYTES),
                ));
            }
            if !is_addressable_object_path(&topic) {
                return Err(ie(
                    "invalid-input",
                    // ADR-0140: never echo a topic holding U+0000; any other topic is named.
                    if topic.contains('\0') {
                        "the topic contains U+0000, which is not allowed".to_string()
                    } else {
                        format!("'{topic}' is not an addressable topic path")
                    },
                ));
            }
            if !crate::events::event_name_is_valid(&name) {
                return Err(ie(
                    "invalid-input",
                    "event name must be 1-128 bytes with no control characters".to_string(),
                ));
            }
            if crate::events::RESERVED_EVENT_NAMES.contains(&name.as_str()) {
                return Err(ie("forbidden", "this event name is reserved for the server".to_string()));
            }
            self.refuse_past_wall()?;
            // The publish list, before the data is looked at (ADR-0120 D3, ADR-0223 D7).
            let second_look = if self.ctx.events_enabled {
                let who = self.publishing();
                let creating = self.data.as_ref().is_some_and(|d| d.pending_created().contains(&topic));
                let nothing_stored =
                    self.ctx.check_publish(&topic, &who, creating).map_err(object_write_error_to_ie)?;
                nothing_stored.then_some(who)
            } else {
                None
            };
            let publisher = crate::events::verb_publisher(&self.route_pattern);
            let cap = if ephemeral {
                crate::events::max_ephemeral_data_bytes()
            } else {
                crate::events::max_event_data_bytes()
            };
            // The payload plus the stamp it will carry is already a floor on the stored size, so an
            // oversized payload is refused before it is parsed or copied.
            crate::events::check_event_data_floor(data.len(), &publisher, cap)
                .map_err(|m| ie("payload-too-large", m))?;
            let data =
                crate::events::stamp_publisher(&data, &publisher).map_err(|m| ie("invalid-input", m.to_string()))?;
            // The cap counts the data as sent, `$publisher` included.
            crate::events::check_event_data_len(&data, cap).map_err(|m| ie("payload-too-large", m))?;
            // What one invocation publishes in total is bounded too.
            crate::events::charge_invocation_event(&topic, &name, &data).map_err(|m| ie("payload-too-large", m))?;
            // M5: when eventing is disabled (`RESTACT_DISABLE_EVENTS`), the feature is
            // not advertised in discovery — so the guest publish capability must also be
            // inert (a no-op), or the kill-switch would be incomplete. Keeping the call
            // a success (rather than a trap) avoids breaking a verb that opportunistically
            // publishes; the event is simply dropped.
            if !self.ctx.events_enabled {
                return Ok(());
            }
            // Where the writes wait for the commit the event does too, so what drops them drops it (ADR-0046,
            // ADR-0161 D10).
            if self.atomic() {
                self.held.events.push(frame::HeldEvent { topic, name, data, second_look, ephemeral });
                return Ok(());
            }
            match second_look {
                Some(who) => self.ctx.event_bus.publish_held(&topic, &name, &data, ephemeral, who),
                None if ephemeral => {
                    self.ctx.event_bus.publish_ephemeral(&topic, &name, &data, None);
                }
                None => {
                    self.ctx.event_bus.publish_by_verb(&topic, &name, &data);
                }
            }
            Ok(())
        })())
    }
}

/// D7/D4.1/C2, collapsed into ONE pure precedence check — a review's
/// I-3 fix, order revised by a later review's I-1 fix. Three independent
/// predicates (worker isolation, function purity, capability grant) used to
/// be three separate `if` statements in `llm::Host::complete`'s body; nothing
/// pinned that WORKER came first, and a review mutation moving it LAST still
/// passed all 750 tests. Collapsed here so the ORDER is unit-testable with no
/// live frame. Pinned order, and why each must precede the next:
/// 1. **Worker (D7) first** — a worker frame must never spend, whatever else
///    is true; a frame that is simultaneously in a worker, a function, AND
///    ungranted must still receive `typed-call-unavailable-under-isolation`,
///    never a later code. Normative because the budget and policy planes insert a policy read
///    and a budget debit between "worker" and everything else — get the
///    order wrong and a worker frame spends money before it refuses (mirrors
///    [ADR-0094] D2.2's `mediated_call_inner`, `host/src/egress.rs`).
/// 2. **Function purity (D4.1) second** — a `function` frame may never call
///    `llm.complete`, whatever the grant machinery decided; D4.1 is
///    unconditional, so it is checked before, not after, `granted`.
/// 3. **Capability grant third** — the residual case: not a worker, not a
///    function, but never granted the capability at all.
///
/// [ADR-0094]: ../../spec/decisions/0094-mediated-outbound-call.md
fn llm_refusal(in_worker: bool, granted: bool, own: bool, kind: VerbKind, verb: &str) -> Option<InvocationError> {
    if in_worker {
        return Some(ie(
            "typed-call-unavailable-under-isolation",
            "a typed-connector call (llm.complete) runs only in the server process; \
            an isolation worker never resolves a secret value"
                .to_string(),
        ));
    }
    if kind == VerbKind::Function {
        // Function purity (C2/ADR-0095 D4.1): `llm.complete` is effectful by
        // construction — it spends money, is non-deterministic, and leaves
        // the prompt with a counterparty. D4.1 is UNCONDITIONAL ("a `function`
        // frame calling it receives `forbidden-side-effect`" — not scoped to
        // wasm components), so this arm is checked ahead of the grant
        // (fix round 1/I-1): a `function` may never call `llm.complete`,
        // whatever the grant machinery decided.
        //
        // For a WASM-COMPONENT verb this arm stays defense-in-depth — deploy's
        // `validate_function_llm_purity` already refuses (400) a `function`
        // that DECLARES `llm`, so a live frame here would mean that check was
        // somehow bypassed. For a SOURCE-LANGUAGE (script) verb it is the SOLE
        // D4.1 producer: the shared runner's imports are a world superset, not
        // a per-verb fact, so `deploy_source` has no deploy-time refusal to
        // give (ADR-0095 D4) — this arm fires unconditionally
        // for `Function` kind, before `granted` is even consulted, which is
        // why it must sit ahead of the `!granted` arm below rather than after
        // it (an earlier revision of this comment had it the other way
        // around and called this arm unreachable for source verbs; the
        // real-guest tests (http_tests.rs's ADR-0095 part 4 section) showed
        // that ordering produces the wrong D8 code — `forbidden`, not
        // `forbidden-side-effect` — for a source function/view).
        return Some(ie("forbidden-side-effect", format!("function '{verb}' may not call llm.complete")));
    }
    if !granted {
        return Some(ie("forbidden", not_granted(verb, "llm typed-connector", "llm", own)));
    }
    None
}

/// D3: refuse BEFORE any dispatch once a frame's own tree has already made
/// [`crate::llm::MAX_CALLS_PER_TREE`] calls — a pure predicate over the
/// POST-increment count, so it is unit-testable without a shared counter.
fn llm_calls_exceeded(count_after_increment: u32) -> Option<InvocationError> {
    if count_after_increment > crate::llm::MAX_CALLS_PER_TREE {
        return Some(ie(
            crate::llm::LLM_CALLS_EXCEEDED,
            format!(
                "this invocation tree has already made {} llm.complete call(s); the cap is {} \
                 per invocation tree",
                count_after_increment - 1,
                crate::llm::MAX_CALLS_PER_TREE
            ),
        ));
    }
    None
}

/// `request` for every frame but a non-HTTP script frame, which traps (ADR-0161 D6, D12): `method()` is the frame's method (the entry's at an
/// `invoke_http` root, else its kind's) and `header()` reads a declared name from the pairs the frame was handed.
impl rest_act::plugin::request::Host for HostState {
    fn method(&mut self) -> wasmtime::Result<String> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::Method)?;
        Ok(self.http.as_ref().map_or_else(|| self.kind.method().to_string(), |h| h.method().to_string()))
    }
    fn header(&mut self, name: String) -> wasmtime::Result<std::result::Result<Option<String>, InvocationError>> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::RequestHeader)?;
        Ok(self.http_frame().call_header(&name).map_err(|d| ie("invalid-input", d)))
    }
    fn query(&mut self, name: String) -> wasmtime::Result<std::result::Result<Option<String>, InvocationError>> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::RequestQuery)?;
        Ok(self.http_frame().call_query(&name).map_err(|d| ie("invalid-input", d)))
    }
    fn query_all(&mut self, name: String) -> wasmtime::Result<std::result::Result<Vec<String>, InvocationError>> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::RequestQueryAll)?;
        Ok(self.http_frame().call_query_all(&name).map_err(|d| ie("invalid-input", d)))
    }
}

impl HostState {
    fn http_frame(&mut self) -> &mut crate::http_verb::frame::HttpFrame {
        let kind = self.kind;
        self.http.get_or_insert_with(|| crate::http_verb::frame::HttpFrame::synthetic(kind))
    }

    /// A script runner imports `request` and `response` for every verb, so only the frame's own
    /// declaration counts: a frame that runs a script and is not an `http=true` frame traps on any
    /// call (draft HTTP Verbs). Keyed on the script, so a frame with no HTTP state fails closed.
    fn script_http_guard(&self, call: crate::http_verb::frame::HttpCall) -> wasmtime::Result<()> {
        if self.script_heap.is_none() || self.http.as_ref().is_some_and(|h| h.is_http()) {
            return Ok(());
        }
        let spelling = self.http.as_ref().map_or(crate::http_verb::frame::Spelling::JavaScript, |h| h.spelling());
        Err(wasmtime::Error::new(HttpGlobalTrap(format!(
            "{} is available only to a verb deployed with http=true",
            spelling.call(call)
        ))))
    }
}

/// The trap a non-HTTP script verb's `request`/`response` call ends the invocation with; its
/// message is the `500 trap` detail (ADR-0161 D6).
#[derive(Debug)]
struct HttpGlobalTrap(String);

impl std::fmt::Display for HttpGlobalTrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpGlobalTrap {}

/// The setters check each call against the deployed record and keep the first refusal for the
/// frame (ADR-0161 D9, D11); a Wasm verb not deployed with `http=true` has no rules, so every call is
/// refused, and a script verb in that state traps.
impl rest_act::plugin::response::Host for HostState {
    fn set_status(&mut self, status: u16) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::SetStatus)?;
        Ok(self.http_frame().call_set_status(status).map_err(|d| ie("invalid-verb-response", d)))
    }
    fn set_header(
        &mut self,
        name: String,
        value: String,
    ) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::SetHeader)?;
        Ok(self.http_frame().call_set_header(&name, &value).map_err(|d| ie("invalid-verb-response", d)))
    }
    fn set_content_type(&mut self, value: String) -> wasmtime::Result<std::result::Result<(), InvocationError>> {
        self.script_http_guard(crate::http_verb::frame::HttpCall::SetContentType)?;
        Ok(self.http_frame().call_set_content_type(&value).map_err(|d| ie("invalid-verb-response", d)))
    }
}

/// The spelling a verb's setter and `request.header` details use: its source language's, else the component's.
fn spelling_for(dv: &DeployedVerb) -> crate::http_verb::frame::Spelling {
    use crate::http_verb::frame::Spelling;
    match (&dv.source_sha256, crate::telemetry::facade::verb_tier(&dv.source_media_type)) {
        (None, _) | (_, "wasm") => Spelling::Component,
        (_, "py") => Spelling::Python,
        _ => Spelling::JavaScript,
    }
}

/// D7's refusal text for a compose from an HTTP frame, naming what to do instead.
fn http_compose_detail(callee: &str, why: &str) -> String {
    format!(
        "an HTTP verb may call only functions in this version; '{callee}' {why}. To start work, write a work item \
         that a schedule drains (see the webhook guide), or publish an event for a best-effort subscription"
    )
}

/// The response rules a deployed HTTP verb's record fixes (ADR-0161 D11).
fn frame_rules(
    dv: &DeployedVerb,
    route_pattern: &str,
    h: &crate::http_verb::HttpDecl,
) -> crate::http_verb::frame::FrameRules {
    record_frame_rules(dv.kind, route_pattern, dv.effective_produces(), h)
}

/// The same rules from the fields a stored record carries, so the process parent judges a worker's
/// answer by the record it pinned (ADR-0161 D13).
pub(crate) fn record_frame_rules(
    kind: VerbKind,
    route_pattern: &str,
    produces: Option<String>,
    h: &crate::http_verb::HttpDecl,
) -> crate::http_verb::frame::FrameRules {
    use crate::http_verb::response::RedirectGrant;
    use crate::http_verb::Redirects;
    crate::http_verb::frame::FrameRules {
        kind,
        // The verb's own name: an accessor-named verb gets the accessor's status subset whatever entry invoked it.
        verb_name: Some(split_route(route_pattern).1.to_string()),
        grant: match h.redirects {
            Redirects::None => RedirectGrant::None,
            Redirects::SameOrigin => RedirectGrant::SameOrigin,
            Redirects::ListedOrigins => RedirectGrant::ListedOrigins,
        },
        listed_origins: crate::request::current().map(|r| r.redirect_origins().to_vec()).unwrap_or_default(),
        declared_types: produces.into_iter().chain(h.produces.iter().cloned()).collect(),
        request_headers: h.request_headers.clone(),
        request_query: h.request_query.clone(),
    }
}

/// llm.complete — one bounded, synchronous, text-only model completion through a
// governed connector object (ADR-0095). Linked only for a verb whose world
// imports `llm`, additionally gated on the EFFECTIVE capability set (attenuated
// down the tree like `compose`/`object`/`event`; D1 rule 2), refused for a
// `function` frame (D4.1 — checked in `llm_refusal` AHEAD of the grant as of
// fix round 1/I-1: for a wasm-COMPONENT verb this is belt-and-braces, since
// deploy's `validate_function_llm_purity` already refuses a `function` that
// DECLARES `llm`; for a SOURCE-LANGUAGE verb, whose shared runner world
// carries no per-verb deploy-time signal — ADR-0095 D4 — this
// arm is the sole D4.1 producer, firing unconditionally for `Function` kind
// regardless of the grant), refused under process isolation (D7), refused
// past the D3 per-tree call cap, and otherwise dispatched for real through
// `crate::llm::complete` — the SAME `egress::send` machinery a
// mediated HTTP call uses, never a second HTTP path.
impl rest_act::plugin::llm::Host for HostState {
    fn complete(
        &mut self,
        req: rest_act::plugin::llm::CompletionRequest,
    ) -> wasmtime::Result<std::result::Result<rest_act::plugin::llm::Completion, InvocationError>> {
        // D2.2's own precedent (`egress.rs`'s `mediated_call`/
        // `mediated_call_inner` split): the process-env read stays at this
        // ONE call site, everything else is a plain parameter — fix round 1
        // (I-2), so D7's ordering is unit-testable without mutating
        // `RESTACT_WORKER` globally (which would race every other test under
        // `cargo test`'s default parallelism).
        //
        // Re-review N-1: this ONE line — the env read itself, not
        // `llm_refusal`'s pure `in_worker` predicate — was unpinned; a
        // mutation hardcoding `false` here left the in-process suite green
        // (the call-site tests all call `complete_inner` directly). Closed
        // by a real subprocess test,
        // `process_exec::tests::llm_complete_refuses_under_process_isolation_from_a_real_js_guest`,
        // which spawns a REAL worker with `RESTACT_WORKER` genuinely set —
        // verified by mutation: the same X3 mutation
        // (hardcode `false`) now fails that test with
        // `unsupported-feature` instead of the expected
        // `typed-call-unavailable-under-isolation`, because a real worker
        // process never configures the mediated-egress feature at all.
        // `egress::mediated_call`'s identical wrapper (`egress.rs:1241`)
        // remains its own, separate seam — not pinned by this test.
        PROBE_TIMED_OUT.with(|c| c.set(false));
        trap_on_probe_timeout(self.complete_inner(std::env::var("RESTACT_WORKER").is_ok(), req))
    }
}

impl HostState {
    /// [`rest_act::plugin::llm::Host::complete`]'s ENTIRE body — the D7/C2/D4
    /// refusal (`llm_refusal`), the D3 per-tree cap, and the dispatch through
    /// `crate::llm::complete` — with the worker-role predicate as a
    /// PARAMETER rather than an inline env read, so a test can call this
    /// exact call site directly (fix round 1, I-2: `wasm_exec.rs`'s own
    /// review finding — deleting `llm_refusal`'s call here left 776/776
    /// green, because nothing exercised this function above the pure
    /// predicate it wraps).
    fn complete_inner(
        &mut self,
        in_worker: bool,
        req: rest_act::plugin::llm::CompletionRequest,
    ) -> std::result::Result<rest_act::plugin::llm::Completion, InvocationError> {
        // D7/C2/D4, in that PINNED order (I-3) — before the per-tree cap or
        // the adapter/send machinery. This is D7's own normative clause:
        // BEFORE any policy read, budget reserve, or I/O — the budget plane is about
        // to insert a budget debit into this exact window, so this ordering
        // is load-bearing, not incidental.
        if let Some(e) = llm_refusal(in_worker, self.effective.llm, self.own.llm, self.kind, &self.verb) {
            return Err(e);
        }
        // A call started after the wall never reaches the provider or the ledger, and does not count
        // against the tree's call cap.
        self.refuse_past_wall()?;
        // D3: the per-invocation-tree call cap. `llm_calls` is shared down the
        // WHOLE composition tree exactly like the fuel `pool` (cloned at every
        // `HostState` construction site — see `invoke_core`/
        // `compose_invoke_trampoline`), so this is a tree-wide count, not a
        // per-frame one. Incremented even on a refusal below (an attempted
        // call still counts — the cap bounds ATTEMPTS, not just successes).
        let count = self.llm_calls.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(e) = llm_calls_exceeded(count) {
            return Err(e);
        }
        let converted = crate::llm::CompletionRequest {
            connector: req.connector,
            system: req.system,
            messages: req
                .messages
                .into_iter()
                .map(|m| crate::llm::Message { role: m.role, content: m.content })
                .collect(),
            model: req.model,
            max_output_tokens: req.max_output_tokens,
            temperature: req.temperature,
        };
        match crate::llm::complete_for(
            &self.ctx,
            &self.principal,
            &self.invoker,
            &self.call_stack.billing(&self.invoker),
            &self.verb,
            converted,
            self.wall.deadline,
            self.write_scope.as_deref().filter(|s| s.binds(&self.principal)),
        ) {
            Ok(resp) => Ok(rest_act::plugin::llm::Completion {
                text: resp.text,
                dropped_content: resp.dropped_content,
                stop_reason: resp.stop_reason,
                model: resp.model,
                usage: rest_act::plugin::llm::Usage {
                    input_tokens: resp.usage.input_tokens,
                    output_tokens: resp.usage.output_tokens,
                    cache_read_tokens: resp.usage.cache_read_tokens,
                    estimated_usd_micros: resp.usage.estimated_usd_micros,
                    meter_tier: resp.usage.meter_tier,
                },
            }),
            Err(e) => Err(ie(e.code, e.detail)),
        }
    }
}

/// restact#266: see `HostState::delegation_refusal`.
type DelegationRefusal = Arc<Mutex<TreeRefusals>>;

/// Codes whose status the host decides from machinery a native verb does not run: the quota
/// ledger, the request deadline, the claim store, `object-binding`, which only a delete's shared body mints,
/// and a verb's failure to run. A native that returns one is judged as a forgery unless that machinery
/// raised it in the tree (ADR-0147, ADR-0052, ADR-0214).
const HOST_TRACKED_CODES: &[&str] =
    &["quota", "timeout", "object-binding", "request-in-flight", "trap", "script-error"];

/// The most details kept per code, so a loop that is refused again and again stays bounded.
const MAX_DETAILS_PER_CODE: usize = 8;

/// The most of one detail the host hands a guest or keeps: what a worker's reply carries, so both backends answer
/// alike. A detail can quote text the verb chose, and the record is outside the verb's memory limit.
const MAX_DETAIL_BYTES: usize = crate::process_exec::WORKER_DETAIL_MAX_BYTES;

/// `detail` cut to [`MAX_DETAIL_BYTES`] at a character boundary.
fn clip_detail(detail: &str) -> &str {
    &detail[..detail.floor_char_boundary(MAX_DETAIL_BYTES)]
}

/// The codes the host itself minted anywhere in one request tree, each with the details it gave,
/// so a verb that propagates a refusal can be told from one that forges the code. Every error the
/// host hands a guest under a code a verb may not raise is recorded (`ie`, the frame records below); a guest-returned
/// error is never.
#[derive(Default)]
struct TreeRefusals {
    minted: std::collections::HashMap<String, Vec<String>>,
    /// The code of each detail kept, in order, so a covered frame's can be taken back (ADR-0221 D9). Kept only while
    /// a site check is registered, which also reserves `result-refused` (D8).
    journal: Option<Vec<String>>,
}

impl TreeRefusals {
    fn new(checked: bool) -> Self {
        Self { journal: checked.then(Vec::new), ..Self::default() }
    }

    fn record(&mut self, code: &str, detail: &str) {
        // Only a code a verb may not raise is ever looked up. A native verb can pass on any code its child made up, so
        // keeping the others would let the record grow with every call.
        // `call-limit` is the calling frame's alone (`frame_outcome`), so no other verb of the tree may pass one on.
        if !self.reserves(code) || code == CALL_LIMIT_CODE {
            return;
        }
        let detail = clip_detail(detail);
        let details = self.minted.entry(code.to_string()).or_default();
        if details.len() < MAX_DETAILS_PER_CODE && !details.iter().any(|d| d == detail) {
            details.push(detail.to_string());
            if let Some(journal) = &mut self.journal {
                journal.push(code.to_string());
            }
        }
    }

    fn mark(&self) -> usize {
        self.journal.as_ref().map_or(0, Vec::len)
    }

    /// Takes back every detail kept since `mark`, which leaves room under the cap again.
    fn rewind(&mut self, mark: usize) {
        let Some(journal) = &mut self.journal else { return };
        for code in journal.drain(mark.min(journal.len())..).rev() {
            if let Some(details) = self.minted.get_mut(&code) {
                details.pop();
                if details.is_empty() {
                    self.minted.remove(&code);
                }
            }
        }
    }

    /// Whether a verb may return `code` only when the host minted it in this tree.
    fn reserves(&self, code: &str) -> bool {
        use crate::http_util::{guest_raisable, is_host_code};
        (is_host_code(code) && !guest_raisable(code))
            || (self.journal.is_some() && code == crate::site_checks::RESULT_REFUSED_CODE)
    }

    fn holds(&self, code: &str, detail: &str) -> bool {
        self.minted.get(code).is_some_and(|details| details.iter().any(|d| d == clip_detail(detail)))
    }

    /// `code` as the table spells it, when only the server attests it and the host did not raise it here.
    fn forged(&self, code: &str, message: &str) -> Option<&'static str> {
        self.attested_detail(code, message).is_none().then(|| crate::site_checks::judge::server_code(code)).flatten()
    }

    /// The host's own words for `code`: the guest's message when it equals one the host gave,
    /// else the first the host gave. `None` when the host never minted the code in this tree.
    fn attested_detail(&self, code: &str, message: &str) -> Option<String> {
        let (details, message) = (self.minted.get(code)?, clip_detail(message));
        Some(details.iter().find(|d| *d == message).or(details.first())?.clone())
    }
}

thread_local! {
    /// The record of the request tree running on this thread. The whole tree runs on one thread,
    /// so `ie` reaches it without every host import carrying a handle.
    static CURRENT_TREE: std::cell::RefCell<Option<DelegationRefusal>> = const { std::cell::RefCell::new(None) };
}

/// Makes `refusal` the current tree's record for this thread, restoring the previous one on drop
/// (a lifecycle hook tree runs inside its parent's).
struct TreeScope(Option<DelegationRefusal>);

impl TreeScope {
    fn enter(refusal: &DelegationRefusal) -> Self {
        TreeScope(CURRENT_TREE.with(|c| c.replace(Some(refusal.clone()))))
    }
}

impl Drop for TreeScope {
    fn drop(&mut self) {
        CURRENT_TREE.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// Cuts the record back to where a covered frame began, on every way out of it, so nothing the frame's code chose
/// stays attested beside what the checks saw (ADR-0221 D9).
struct CoveredRecord<'a> {
    refusal: &'a DelegationRefusal,
    mark: usize,
}

impl<'a> CoveredRecord<'a> {
    fn mark(refusal: &'a DelegationRefusal) -> Self {
        Self { mark: refusal.lock_safe().mark(), refusal }
    }

    /// Records what the frame returns, as judged and past the gate, so its caller can pass it on. The cut before it
    /// makes room under the cap, unless the frame's callers had filled the record themselves.
    fn finish(self, result: &std::result::Result<Vec<u8>, InvokeError>) {
        let refusal = self.refusal;
        drop(self);
        let mut refusal = refusal.lock_safe();
        match result {
            Err(InvokeError::Guest { code, message }) if refusal.reserves(code) => refusal.record(code, message),
            Err(InvokeError::ScriptLimit { limit, detail }) => refusal.record(limit.code(), detail),
            _ => {}
        }
    }
}

impl Drop for CoveredRecord<'_> {
    fn drop(&mut self) {
        self.refusal.lock_safe().rewind(self.mark);
    }
}

/// Whether the verb raised what its frame ended with, rather than the host ending it (ADR-0221 D5). Asked of the
/// runtime's own result: a script runner reports its own ends as guest codes, unless one came from a sub-call.
fn raised_by_verb(r: &std::result::Result<Vec<u8>, InvokeError>, is_script: bool, refusal: &DelegationRefusal) -> bool {
    match r {
        Err(InvokeError::Guest { code, message })
            if is_script && matches!(code.as_str(), "cpu-budget" | "memory-limit" | "internal") =>
        {
            refusal.lock_safe().holds(code, message)
        }
        Err(InvokeError::Guest { .. }) => true,
        Err(InvokeError::Refused { code, .. }) => code == "invalid-verb-response",
        // A declared property's refusal of the verb's own write, its answer even when the verb caught it.
        Err(InvokeError::Forbidden(_) | InvokeError::PropertyFinal(_)) => true,
        _ => false,
    }
}

/// The first of the walls now running (the frame's own and every ancestor's), the tree's and the worker's: when a
/// preparation must be done, and the checks of a frame that gets no extra time.
fn frame_ends(tree: &TreeDeadline) -> std::time::Instant {
    let walls = [tree.frames_end(), tree.get(), WORKER_DEADLINE.get().copied()];
    walls.into_iter().flatten().min().unwrap_or_else(std::time::Instant::now)
}

/// When the checks of a frame's result must be done: `extra` past the frame's own wall, never past a wall around it,
/// the request's deadline or the worker's (ADR-0221 D10).
fn judging_ends(
    tree: &TreeDeadline,
    wall: Option<&FrameWall<'_>>,
    root: bool,
    extra: std::time::Duration,
) -> std::time::Instant {
    let Some(wall) = wall.filter(|_| !extra.is_zero()) else { return frame_ends(tree) };
    // A root's wall is the tree's deadline, so only an enclosing tree's binds it.
    let around = if root { tree.cap } else { tree.get() };
    let own = wall.own.and_then(|own| own.checked_add(extra));
    let ends = [own, wall.outer, around, request_deadline(), WORKER_DEADLINE.get().copied()];
    ends.into_iter().flatten().min().unwrap_or_else(std::time::Instant::now)
}

/// The type a plain answer is served as: a native root's own choice, else the declared one. The root of a lifecycle
/// hook tree sees the request that fired it, whose choice of type is about another answer, and a worker's reply
/// carries no choice, so a caller in one passes no request.
fn answered_type(
    request: Option<&Arc<crate::request::RequestContext>>,
    hook_root: bool,
    dv: &DeployedVerb,
) -> Option<String> {
    request.filter(|_| !hook_root).and_then(|r| r.response_content_type()).or_else(|| dv.effective_produces())
}

/// Note that the host minted `code` for a guest in the current tree.
fn record_minted(code: &str, detail: &str) {
    CURRENT_TREE.with(|c| {
        if let Some(r) = c.borrow().as_ref() {
            r.lock_safe().record(code, detail);
        }
    });
}

/// Judges a guest-returned error: a host code the verb may not raise survives only if the host
/// minted it in this tree, else it is `invalid-input` naming it (ADR-0147).
fn gate_guest_codes(
    result: std::result::Result<Vec<u8>, InvokeError>,
    refusal: &DelegationRefusal,
) -> std::result::Result<Vec<u8>, InvokeError> {
    match result {
        Err(InvokeError::Guest { code, message }) if refusal.lock_safe().reserves(&code) => {
            let attested = refusal.lock_safe().attested_detail(&code, &message);
            Err(match attested {
                Some(detail) => InvokeError::Guest { code, message: detail },
                None => InvokeError::Guest {
                    code: "invalid-input".to_string(),
                    message: format!("the verb raised '{code}', a code only the host may raise: {message}"),
                },
            })
        }
        other => other,
    }
}

/// Record a runner-minted code from a script frame, so the gate keeps it instead of calling it a forgery.
/// `script-error` is skipped: the host does not reserve it, so the gate never looks it up.
fn record_runner_refusal(r: &std::result::Result<Vec<u8>, InvokeError>, refusal: &DelegationRefusal) {
    if let Err(InvokeError::Guest { code, message }) = r {
        if code != "script-error" && frame::RUNNER_CODES.contains(&code.as_str()) {
            refusal.lock_safe().record(code, message);
        }
    } else if let Err(InvokeError::ScriptLimit { limit, detail }) = r {
        refusal.lock_safe().record(limit.code(), detail);
    }
}

/// The limit a script frame's result names, if any. A compiled or native frame's code is its own, never a limit.
fn script_limit(is_script: bool, r: &std::result::Result<Vec<u8>, InvokeError>) -> Option<ScriptLimit> {
    match r {
        Err(InvokeError::Guest { code, .. }) if is_script => ScriptLimit::of_code(code),
        _ => None,
    }
}

fn ie(code: &str, mut message: String) -> InvocationError {
    message.truncate(clip_detail(&message).len());
    record_minted(code, &message);
    InvocationError { code: code.to_string(), message }
}

/// The guest-visible form of a refused object write. A not-found here is the target object
/// (absent, or hidden from a caller who may not read it), never a sub-verb.
fn object_write_error_to_ie(e: InvokeError) -> InvocationError {
    match e {
        InvokeError::NotFound => ie("not-found", "object not found".into()),
        other => invoke_error_to_ie(other),
    }
}

pub(crate) fn invoke_error_to_ie(e: InvokeError) -> InvocationError {
    match e {
        InvokeError::Timeout => ie("timeout", "sub-verb wall-clock deadline exceeded".into()),
        InvokeError::OutOfMemory => ie("memory-limit", "sub-verb memory limit exceeded".into()),
        InvokeError::OutOfFuel => ie("cpu-budget", "sub-verb CPU budget exhausted".into()),
        InvokeError::BudgetExhausted => ie("cpu-budget", "shared request compute budget exhausted".into()),
        InvokeError::Composition(m) => ie("composition-cycle", m),
        // An object or an unaddressable composed target (ADR-0138 D2.4).
        InvokeError::NotFound => ie("not-found", "not found".into()),
        InvokeError::VerbNotDeployed => ie("verb-not-deployed", "sub-verb not deployed".into()),
        // A verb's own error is passed on as it came, never recorded as the host's.
        InvokeError::Guest { code, message } => InvocationError { code, message },
        // Recorded by the frame that returned it, so passed on the same way.
        InvokeError::ScriptLimit { limit, detail } => InvocationError { code: limit.code().into(), message: detail },
        // Composition edges carry their own kind (call graph), not an HTTP
        // method, so a method mismatch cannot arise on a sub-invocation.
        InvokeError::MethodMismatch(k) => ie("method-not-allowed", format!("verb is a {k:?}")),
        InvokeError::Unauthorized => ie("unauthorized", "caller not authenticated for sub-verb".into()),
        InvokeError::Forbidden(m) | InvokeError::PropertyForbidden(m) => ie("forbidden", m),
        InvokeError::PropertyFinal(m) => ie("property-final", m),
        // A `set-at-if` CAS mismatch surfaces to the guest as `precondition-failed`
        // (ADR-0061) — the retry signal for its read-modify-write loop.
        InvokeError::PreconditionFailed(m) => ie("precondition-failed", m),
        InvokeError::Quota(hit) => ie("quota", hit.detail()),
        InvokeError::TooLarge(m) | InvokeError::PropertyTooLarge(m) => ie("object-too-large", m),
        InvokeError::FunctionSideEffect(m) => ie("forbidden-side-effect", m),
        // A worker only runs a single request tree in its own process; a remote
        // error never appears on an in-process sub-invocation, but the match
        // must be exhaustive.
        InvokeError::Remote { code, detail, .. } => ie(&code, detail),
        InvokeError::BadRequest(m) => ie("invalid-input", m),
        InvokeError::BadParameter { detail, .. } => ie("invalid-input", detail),
        InvokeError::Trap(m) => {
            crate::failure::log_host_fault(&m);
            ie("trap", crate::failure::host_fault_detail(&m).to_string())
        }
        // A failure keeps its code and its fixed sentence; what the runtime said never reaches a guest.
        InvokeError::VerbFailed(failure) => ie(failure.code(), failure.detail().to_string()),
        // A store fault or unresolvable governing policy (restact#205) reaches a
        // guest through the synchronous `set-at` and `require_resolved` in
        // `buffer_foreign_set`.
        InvokeError::Unavailable(m) | InvokeError::Superseded(m) => ie("unavailable", m),
        InvokeError::Busy { detail, .. } => ie("unavailable", detail),
        InvokeError::Internal(m) => ie("internal", m),
        // A host rule's own reserved code, honored verbatim (ADR-0094's
        // creating-write rule) — the same shape a guest's structured error takes.
        InvokeError::Refused { code, detail } => ie(&code, detail),
        // Only the data plane mints it; the match is exhaustive.
        InvokeError::BlockedByVerbs { detail, .. } => ie("object-binding", detail),
    }
}

/// The host error an import traps the guest with when the request's answer is the host's: a store fault on an
/// `object` read (`get-at`, `shape`, `shape-at`, `get-bytes`, `get-bytes-at`; restact#999, restact#1011), a frame
/// with no identity key (ADR-0173 D4), or a refused read of the originator (ADR-0084). It carries that
/// `InvokeError`.
#[derive(Debug)]
struct StoreFaultTrap(InvokeError);

impl std::fmt::Display for StoreFaultTrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StoreFaultTrap {}

thread_local! {
    /// Set by the ancestor-creation probe when it answers `Timeout`, and read by the write import that
    /// asked. The probe runs synchronously inside the import's host call, on its thread.
    static PROBE_TIMED_OUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Record that the ancestor-creation probe on this thread ran past its deadline.
pub(crate) fn note_probe_timeout() {
    PROBE_TIMED_OUT.with(|c| c.set(true));
}

/// The scope a creating write import runs its probe in: the frame's wall, tightening any enclosing
/// scope, and a clean probe-timeout mark so a stale one cannot trap this call.
fn write_probe_scope(frame_deadline: Option<std::time::Instant>) -> crate::store::ProbeDeadline {
    PROBE_TIMED_OUT.with(|c| c.set(false));
    crate::store::ProbeDeadline::enter(frame_deadline)
}

/// A creating write whose ancestor-creation probe ran past its deadline ends the frame as a trap, so a
/// guest cannot catch the error and go on (ADR-0118). Only the probe's own timeout does: any other
/// `timeout` a write returns stays a value the guest sees, as does every other refusal.
fn trap_on_probe_timeout<T>(
    r: std::result::Result<T, InvocationError>,
) -> wasmtime::Result<std::result::Result<T, InvocationError>> {
    match r {
        Err(e) if e.code == "timeout" && PROBE_TIMED_OUT.with(|c| c.replace(false)) => {
            Err(wasmtime::Error::new(StoreFaultTrap(InvokeError::Timeout)))
        }
        other => Ok(other),
    }
}

#[cfg(test)]
mod probe_timeout_trap_tests {
    use super::*;

    fn timeout_value() -> std::result::Result<(), InvocationError> {
        Err(ie("timeout", "x".into()))
    }

    #[test]
    fn probe_timeout_trap_and_write_scope_rules() {
        // Timeout not raised by probe stays a guest value.
        PROBE_TIMED_OUT.with(|c| c.set(false));
        let r = trap_on_probe_timeout(timeout_value()).expect("not a trap");
        assert_eq!(r.expect_err("the guest's value").code, "timeout");

        // Probe timeout traps once, then consumes the mark.
        note_probe_timeout();
        let e = trap_on_probe_timeout(timeout_value()).expect_err("a trap");
        assert!(matches!(classify_trap_inner(false, e), InvokeError::Timeout));
        // The mark is consumed, so the next write's own `timeout` is a value again.
        assert!(trap_on_probe_timeout(timeout_value()).is_ok());

        // Another refusal or Ok stays a value even with probe mark set.
        note_probe_timeout();
        let r = trap_on_probe_timeout::<()>(Err(ie("forbidden", "no".into()))).expect("not a trap");
        assert_eq!(r.expect_err("the guest's value").code, "forbidden");
        assert!(trap_on_probe_timeout(Ok(())).expect("ok").is_ok());

        // A write scope clears a stale probe mark.
        note_probe_timeout();
        let far = std::time::Instant::now().checked_add(std::time::Duration::from_secs(3600));
        let _scope = write_probe_scope(far);
        assert!(trap_on_probe_timeout(timeout_value()).is_ok());
    }
}

/// Map a trap (plus the limiter's `oom` flag) to an `InvokeError`. Takes the
/// `oom` flag directly so it is independent of the concrete `Store` state type.
fn classify_trap_inner(oom: bool, mut err: wasmtime::Error) -> InvokeError {
    if oom {
        return InvokeError::OutOfMemory;
    }
    // restact#999: a binary read's store fault (503) or dangling/corrupt ref (500).
    match err.downcast::<StoreFaultTrap>() {
        Ok(StoreFaultTrap(e)) => return e,
        Err(back) => err = back,
    }
    if let Some(e) = err.downcast_ref::<HttpGlobalTrap>() {
        return guest_trap(&e.to_string());
    }
    if let Some(e) = err.downcast_ref::<PageTokenError>() {
        return match e {
            PageTokenError::Refused => InvokeError::Refused {
                code: "invalid-input".into(),
                detail: "query cursor is not one this host issued for this query and caller".into(),
            },
            PageTokenError::StoreUnavailable => InvokeError::Unavailable(e.to_string()),
            PageTokenError::ScanBound => {
                InvokeError::Refused { code: "unsupported-feature".into(), detail: e.to_string() }
            }
            PageTokenError::DeadlinePassed => InvokeError::Timeout,
            PageTokenError::PrefixRefused(why) => {
                InvokeError::Refused { code: "invalid-input".into(), detail: (*why).into() }
            }
            PageTokenError::Unready(why) => InvokeError::Busy { detail: (*why).into(), retry_after_secs: 1 },
            _ => InvokeError::Trap(e.to_string()),
        };
    }
    if err.downcast_ref::<wasmtime::PoolConcurrencyLimitError>().is_some() {
        return InvokeError::Busy { detail: POOL_EMPTY_DETAIL.into(), retry_after_secs: 1 };
    }
    if let Some(trap) = err.downcast_ref::<wasmtime::Trap>() {
        return match trap {
            wasmtime::Trap::Interrupt => InvokeError::Timeout,
            wasmtime::Trap::OutOfFuel => InvokeError::OutOfFuel,
            // The wasm stack is bounded guest memory: unbounded recursion is the verb
            // exhausting its memory, answered `memory-limit` (507) like a heap overrun.
            wasmtime::Trap::StackOverflow => InvokeError::OutOfMemory,
            _ => guest_trap(&format!("{trap:?}")),
        };
    }
    guest_trap(&err.to_string())
}

/// The guest's run ended in a trap. `InvokeError::Trap` is left for the host's own faults.
fn guest_trap(text: &str) -> InvokeError {
    InvokeError::VerbFailed(Box::new(Failure::trap(text)))
}

/// What a frame ended in: a child's failure passed on unchanged stays that failure, a script runner's
/// `script-error` becomes this frame's (ADR-0214), and a script frame's limit code becomes a limit.
fn frame_outcome(
    r: std::result::Result<Vec<u8>, InvokeError>,
    children: &mut ChildFailures,
    script: Option<Language>,
) -> std::result::Result<Vec<u8>, InvokeError> {
    let limit = script_limit(script.is_some(), &r);
    match r {
        Err(InvokeError::Guest { code, message }) => Err(match (children.passed_on(&code, &message), script) {
            (Some(child), _) => InvokeError::VerbFailed(child),
            // Left as it is when no call of this frame met its limit, and then refused as a forgery.
            (None, _) if code == CALL_LIMIT_CODE => match children.limit() {
                Some(limit) => {
                    let InvocationError { code, message } = limit.passed_on();
                    InvokeError::Guest { code, message }
                }
                None => InvokeError::Guest { code, message },
            },
            (None, Some(language)) if code == FailureKind::ScriptError.code() => {
                InvokeError::VerbFailed(Box::new(Failure::script_error(&message, language)))
            }
            _ => match limit {
                Some(limit) => InvokeError::ScriptLimit { limit, detail: message },
                None => InvokeError::Guest { code, message },
            },
        }),
        other => other,
    }
}

fn classify_trap(store: &Store<HostState>, err: wasmtime::Error) -> InvokeError {
    // A host call can stop the guest with an exact fuel counter. Even then, a parent
    // catching the trap cannot report the tree. Only stale counters incur a forfeit.
    store.data().call_stack.withhold_fuel.store(true, Ordering::Relaxed);
    classify_trap_inner(store.data().oom, err)
}

fn build_linker(engine: &Engine) -> Result<Linker<HostState>> {
    use wasmtime::component::HasSelf;
    let mut linker = Linker::<HostState>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;
    clamp_monotonic_clock(&mut linker)?;
    clamp_output_stream_writes(&mut linker)?;
    clamp_poll(&mut linker)?;
    // Bindgen-link every host interface EXCEPT compose. `compose` is wrapped
    // manually below so the trampoline gets a `StoreContextMut` and can read the
    // calling frame's live store fuel — the bindgen `Host` trait only yields
    // `&mut HostState`, with no fuel access (C3 boundary-debit needs it).
    rest_act::plugin::host::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    rest_act::plugin::object::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    rest_act::plugin::event::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    rest_act::plugin::identity::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    rest_act::plugin::llm::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    rest_act::plugin::request::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    rest_act::plugin::response::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s| s)?;
    linker.instance("rest-act:plugin/compose@0.1.0")?.func_wrap("invoke", compose_invoke_trampoline)?;
    linker.instance("rest-act:plugin/compose@0.1.0")?.func_wrap("invoke-limited", compose_invoke_limited_trampoline)?;
    Ok(linker)
}

/// Atomically reserve up to `want` fuel from the shared `pool`, returning the amount
/// actually taken (`min(pool, want)`) and reducing the pool by it. The basis of the
/// C3 bound: every frame draws its slice from the one pool, so concurrent/descendant
/// frames see a budget that already accounts for it.
fn reserve_fuel(pool: &AtomicU64, want: u64) -> u64 {
    let mut granted = 0;
    let _ = pool.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        granted = cur.min(want);
        Some(cur - granted)
    });
    granted
}

/// Return `amount` fuel to the shared `pool` (saturating, so a refund can't wrap).
fn refund_fuel(pool: &AtomicU64, amount: u64) {
    if amount > 0 {
        let _ = pool.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| Some(cur.saturating_add(amount)));
    }
}

/// The fuel and the time of one composed call. With no limit they are the caller's own.
struct CallBudget<'a> {
    tree: &'a Arc<AtomicU64>,
    /// The call's own pool and whether it got the whole limit, not the less that the request had left.
    own: Option<(Arc<AtomicU64>, bool)>,
    /// The call's own deadline, capped by the caller's. Its clock starts when the called verb is armed.
    deadline: Option<Arc<TreeDeadline>>,
}

impl<'a> CallBudget<'a> {
    fn carve(tree: &'a Arc<AtomicU64>, around: &TreeDeadline, limits: CallLimits) -> Self {
        let own = limits.fuel.map(|limit| {
            let granted = reserve_fuel(tree, limit);
            (Arc::new(AtomicU64::new(granted)), granted == limit)
        });
        let deadline = limits.wall_ms.map(|ms| {
            Arc::new(TreeDeadline {
                cap: around.get(),
                frames_end: Mutex::new(around.frames_end()),
                ..TreeDeadline::new(std::time::Duration::from_millis(ms.into()))
            })
        });
        CallBudget { tree, own, deadline }
    }

    fn pool(&self) -> &Arc<AtomicU64> {
        self.own.as_ref().map_or(self.tree, |(pool, _)| pool)
    }

    /// The limit of this call that ended it with `e`, if one did: its pool is empty and the request's was not the
    /// smaller, or its deadline came and is before every deadline around it. The epoch may stop a
    /// frame early, by up to one tick plus the part of a millisecond that `frame_deadline_ticks` drops.
    fn met(&self, e: &InvokeError, tick_ms: u64) -> Option<CallLimit> {
        match e {
            InvokeError::OutOfFuel | InvokeError::BudgetExhausted => self.fuel_met(),
            InvokeError::ScriptLimit { limit: ScriptLimit::Cpu, .. } => self.fuel_met(),
            InvokeError::Guest { code, .. } if code == "cpu-budget" => self.fuel_met(),
            InvokeError::Timeout => self.time_met(tick_ms),
            InvokeError::Guest { code, .. } if code == "timeout" => self.time_met(tick_ms),
            _ => None,
        }
    }

    fn fuel_met(&self) -> Option<CallLimit> {
        let (pool, whole) = self.own.as_ref()?;
        (*whole && pool.load(Ordering::Acquire) == 0).then_some(CallLimit::Fuel)
    }

    fn time_met(&self, tick_ms: u64) -> Option<CallLimit> {
        let deadline = self.deadline.as_ref()?;
        let at = (*deadline.at.get()?)?;
        let first = [deadline.cap, WORKER_DEADLINE.get().copied()].into_iter().flatten().all(|around| at < around);
        let reached = std::time::Instant::now() + std::time::Duration::from_millis(tick_ms + 1) >= at;
        (first && reached).then_some(CallLimit::Time)
    }
}

impl Drop for CallBudget<'_> {
    /// What the call did not use goes back to the request's pool, however the call was left.
    fn drop(&mut self) {
        if let Some((pool, _)) = &self.own {
            refund_fuel(self.tree, pool.swap(0, Ordering::AcqRel));
        }
    }
}

impl CallLimit {
    /// What the verb that set the limit is told.
    fn detail(self) -> &'static str {
        match self {
            CallLimit::Fuel => "the call used up its fuel limit",
            CallLimit::Time => "the call ran past its time limit",
        }
    }

    /// What that verb's own caller is told when the verb returns the `call-limit` it was given.
    fn passed_on(self) -> InvocationError {
        match self {
            CallLimit::Fuel => ie("cpu-budget", "a call of this verb used up its fuel limit".into()),
            CallLimit::Time => ie("timeout", "a call of this verb ran past its time limit".into()),
        }
    }
}

/// Manual host wrapper for `compose.invoke` and `compose.invoke-limited`. To keep the whole call tree bounded by
/// ONE shared fuel budget regardless of whether a frame burns before or after it
/// composes (C3), the wrapper LENDS the calling frame's currently-unburned store fuel
/// back to the shared `pool` before dispatching the child (so the child and its
/// descendants can draw on it), zeroes the suspended parent's store so the same fuel
/// can't be spent twice, then RECLAIMS up to that amount when the child returns. Net
/// effect: `pool` always reflects the TRUE free budget, so a composed child can never
/// re-grant itself fuel the parent still holds — the depth× overspend (and the
/// matching quota under-count) is closed for every burn/compose ordering.
fn compose_invoke_trampoline(
    caller: wasmtime::StoreContextMut<'_, HostState>,
    (verb, input): (String, Vec<u8>),
) -> wasmtime::Result<(std::result::Result<Vec<u8>, InvocationError>,)> {
    lend_and_call(caller, verb, input, None)
}

fn compose_invoke_limited_trampoline(
    caller: wasmtime::StoreContextMut<'_, HostState>,
    (verb, input, limits): (String, Vec<u8>, rest_act::plugin::compose::CallLimits),
) -> wasmtime::Result<(std::result::Result<Vec<u8>, InvocationError>,)> {
    lend_and_call(caller, verb, input, Some(CallLimits { fuel: limits.fuel, wall_ms: limits.wall_ms }))
}

fn lend_and_call(
    mut caller: wasmtime::StoreContextMut<'_, HostState>,
    verb: String,
    input: Vec<u8>,
    limits: Option<CallLimits>,
) -> wasmtime::Result<(std::result::Result<Vec<u8>, InvocationError>,)> {
    let pool = caller.data().pool.clone();
    let lent = caller.get_fuel().unwrap_or(0);
    // Only lend if we could zero the parent first — otherwise the same fuel would be
    // counted in both the pool and the (still-fueled) parent store (double-spend).
    let out = if lent > 0 && caller.set_fuel(0).is_ok() {
        refund_fuel(&pool, lent);
        let out = timed_child_call(caller.data_mut(), verb, input, limits);
        let reclaim = reserve_fuel(&pool, lent);
        let _ = caller.set_fuel(reclaim);
        out
    } else {
        timed_child_call(caller.data_mut(), verb, input, limits)
    };
    trap_on_own_wall_refusal(&caller.data().wall, out).map(|o| (o,))
}

/// One compose call, timed so the calling frame's own run time leaves it out.
fn timed_child_call(
    state: &mut HostState,
    verb: String,
    input: Vec<u8>,
    limits: Option<CallLimits>,
) -> std::result::Result<Vec<u8>, InvocationError> {
    let _other = OtherTree::enter();
    state.compose_within(verb, input, limits)
}

thread_local! {
    /// Nanoseconds the guest call running on this thread has spent inside other trees (a compose child, a
    /// lifecycle hook a write fired). A frame's host calls run on its own thread, so one counter per thread
    /// suffices, and [`FrameClock`] and [`OtherTree`] swap it so nested frames never share a reading.
    static OTHER_TREES_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Marks one guest call, so [`FrameClock::excluded`] reads only what the other trees run inside it took.
struct FrameClock {
    outer: u64,
}

impl FrameClock {
    fn enter() -> Self {
        FrameClock { outer: OTHER_TREES_NS.replace(0) }
    }

    fn excluded(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(OTHER_TREES_NS.get())
    }
}

impl Drop for FrameClock {
    fn drop(&mut self) {
        OTHER_TREES_NS.set(self.outer);
    }
}

/// Times a region that runs another tree on the frame's thread and adds it to the frame's excluded time on drop;
/// what a nested region counted is discarded, so nothing counts twice. That tree is billed for its own run.
struct OtherTree {
    outer: u64,
    started: std::time::Instant,
}

impl OtherTree {
    fn enter() -> Self {
        OtherTree { outer: OTHER_TREES_NS.replace(0), started: std::time::Instant::now() }
    }
}

impl Drop for OtherTree {
    fn drop(&mut self) {
        let ns = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        OTHER_TREES_NS.set(self.outer.saturating_add(ns));
    }
}

/// This frame's own refusal for starting past its wall ends the frame as a trap; a child's `timeout` is an
/// ordinary value the guest sees, and the frame's own flag tells the two apart.
fn trap_on_own_wall_refusal(
    wall: &WallGuard,
    out: std::result::Result<Vec<u8>, InvocationError>,
) -> wasmtime::Result<std::result::Result<Vec<u8>, InvocationError>> {
    if wall.refused() && matches!(&out, Err(e) if e.code == "timeout") {
        return Err(wasmtime::Error::new(StoreFaultTrap(InvokeError::Timeout)));
    }
    Ok(out)
}

/// The verdict on a frame's result once its wall is known. Host calls can carry a frame past its wall
/// without reaching a guest epoch check, so a success or a guest error returned past the armed deadline is a
/// timeout; a host limit or a trap keeps its own code (ADR-0052).
fn settle_at_wall(
    r: std::result::Result<Vec<u8>, InvokeError>,
    wall: &WallGuard,
) -> std::result::Result<Vec<u8>, InvokeError> {
    if wall.expired() && matches!(r, Ok(_) | Err(InvokeError::Guest { .. })) {
        Err(InvokeError::Timeout)
    } else {
        r
    }
}

/// Instantiate `pre` into a fresh `Store` under the given fuel/epoch/memory
/// limits and call its `invoke` export with `payload`. The single place both the
/// request path (`invoke_core`) and the validate path (`run_runtime`) drive a
/// component, so the limit wiring and trap classification can't drift between
/// them. The store is returned alongside the result so the caller can read back
/// consumed fuel and any buffered object-data writes (only `invoke_core` does). The last element is how long
/// the guest call ran its own code, on the monotonic clock and without the time other trees ran inside it
/// (compose calls, lifecycle hooks), when it ended in a `wasmtime::Trap` (whose store fuel reading may be
/// stale) and `None` otherwise.
fn instantiate_and_call(
    engine: &wasmtime::Engine,
    pre: &VerbPre,
    state: HostState,
    deadline: u64,
    tick_ms: u64,
    fuel: u64,
    payload: Vec<u8>,
) -> (std::result::Result<Vec<u8>, InvokeError>, Store<HostState>, Option<std::time::Duration>) {
    let mut state = state;
    state.wall.arm(deadline, tick_ms);
    let max_handles = state.ctx.wasi_limits.handles;
    state.table.set_max_capacity(max_handles);
    state.max_memory = state.max_memory.min(state.ctx.max_verb_memory);
    let mut store = Store::new(engine, state);
    store.set_max_component_handles(max_handles);
    store.limiter(|s| s);
    // The ticks the epoch still lacks were spent before this call.
    let owed = store.data().ctx.epoch.owed();
    store.set_epoch_deadline(deadline.saturating_add(owed));
    if let Err(e) = store.set_fuel(fuel) {
        return (Err(InvokeError::Internal(format!("the fuel budget could not be set: {e}"))), store, None);
    }
    // Compiled code saves the fuel counter to the store only at calls, returns, `unreachable` and out-of-gas,
    // so after any `wasmtime::Trap` the reading is stale and every other error comes from a host call, which saved
    // it. An epoch callback or a limiter that returned Err would raise a non-Trap error mid-loop and break that.
    let mut trapped = false;
    let clock = FrameClock::enter();
    let started = std::time::Instant::now();
    let r = (|| {
        let plugin = pre.instantiate(&mut store).map_err(|e| {
            trapped = e.downcast_ref::<wasmtime::Trap>().is_some();
            classify_trap(&store, e)
        })?;
        match plugin.call_invoke(&mut store, &payload) {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(g)) => Err(guest_error(g.code, g.message)),
            Err(e) => {
                trapped = e.downcast_ref::<wasmtime::Trap>().is_some();
                Err(classify_trap(&store, e))
            }
        }
    })();
    let ran = started.elapsed().saturating_sub(clock.excluded());
    // A script frame's limit is still a code here (`frame_outcome` types it afterwards), and it keeps that code
    // past the wall unless a call was already refused for the wall.
    let limited = script_limit(store.data().script_heap.is_some(), &r).is_some();
    let r = if limited && !store.data().wall.refused() { r } else { settle_at_wall(r, &store.data().wall) };
    // A declared property's refusal replaces a success or the verb's own error; a trap or a limit still wins.
    let r = match (&store.data().property_refusal, r) {
        (Some(refusal), Ok(_) | Err(InvokeError::Guest { .. })) if !limited => {
            mark_request_refusal(store.data().request.as_deref());
            Err(refusal.answer())
        }
        (_, r) => r,
    };
    // A refused setter outlives the verb swallowing it; a trap or a limit still wins (D9).
    let r = match store.data_mut().http.as_mut() {
        Some(h) => {
            if let Ok(body) = &r {
                h.assemble(body.len());
            }
            if limited {
                r
            } else {
                h.settle(r)
            }
        }
        None => r,
    };
    (r, store, trapped.then_some(ran))
}

/// A frame's wall-clock deadline as the WASI clock imports see it (restact#976). Fuel and epoch
/// interruption only run while guest code does, so a `monotonic-clock` subscription a guest then
/// blocks on (`pollable.block`, `poll`) is cut to this deadline plus one epoch tick of slack. It
/// never produces an unbounded wait. `expired()` also decides the at-return verdict: a success or a guest
/// error returned past the deadline is a timeout.
#[derive(Default)]
struct WallGuard {
    deadline: Option<std::time::Instant>,
    slack: std::time::Duration,
    /// Set when a host call was refused for starting past the deadline, so the frame ends as a timeout
    /// even if the guest caught the refusal and returned its own error. The compose trampoline reads it
    /// to tell this frame's own refusal, which traps, from a child's `timeout`, which is a value.
    refused: std::sync::atomic::AtomicBool,
}

impl WallGuard {
    fn arm(&mut self, ticks: u64, tick_ms: u64) {
        let tick = std::time::Duration::from_millis(tick_ms.max(1));
        let wall = tick.saturating_mul(u32::try_from(ticks).unwrap_or(u32::MAX));
        self.deadline = std::time::Instant::now().checked_add(wall);
        self.slack = tick;
    }

    /// The longest a subscription may wait, from now, given the guest asked for `want`.
    fn clamp(&self, want: std::time::Duration) -> std::time::Duration {
        let Some(deadline) = self.deadline else { return want };
        let cap = deadline.saturating_duration_since(std::time::Instant::now()) + self.slack;
        want.min(cap)
    }

    fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| std::time::Instant::now() >= d)
    }

    fn refused(&self) -> bool {
        self.refused.load(Ordering::Acquire)
    }
}

/// Shadow `wasi:clocks/monotonic-clock`'s two subscribe functions with versions that cut the wait to
/// the calling frame's wall deadline (restact#976), then delegate to wasmtime-wasi's own so the
/// pollables behave as before. `now`/`resolution` stay the stock ones. wasmtime-wasi 52 links the
/// interface once, as `@0.2.12`; the linker resolves a guest's import of any other `0.2.x` to it.
/// The version is a literal because the linker cannot list its instances. If a wasmtime-wasi bump links
/// another version, this would shadow a stray instance and leave the stock one unclamped; the
/// `wasi_wall_tests` wat cells import `@0.2.0` and then fail, which is what flags the bump.
fn clamp_monotonic_clock(linker: &mut Linker<HostState>) -> Result<()> {
    use wasmtime::component::Resource;
    use wasmtime::StoreContextMut;
    use wasmtime_wasi::clocks::WasiClocksView as _;
    use wasmtime_wasi::p2::bindings::clocks::monotonic_clock::Host as _;
    use wasmtime_wasi::p2::DynPollable;
    linker.allow_shadowing(true);
    let mut inst = linker.instance("wasi:clocks/monotonic-clock@0.2.12")?;
    inst.func_wrap(
        "subscribe-duration",
        |mut c: StoreContextMut<'_, HostState>, (ns,): (u64,)| -> wasmtime::Result<(Resource<DynPollable>,)> {
            let st = c.data_mut();
            let ns = u64::try_from(st.wall.clamp(std::time::Duration::from_nanos(ns)).as_nanos()).unwrap_or(u64::MAX);
            Ok((st.clocks().subscribe_duration(ns)?,))
        },
    )?;
    inst.func_wrap(
        "subscribe-instant",
        |mut c: StoreContextMut<'_, HostState>, (when,): (u64,)| -> wasmtime::Result<(Resource<DynPollable>,)> {
            let st = c.data_mut();
            let now = st.clocks().now()?;
            let want = std::time::Duration::from_nanos(when.saturating_sub(now));
            let ns = u64::try_from(st.wall.clamp(want).as_nanos()).unwrap_or(u64::MAX);
            Ok((st.clocks().subscribe_duration(ns)?,))
        },
    )?;
    linker.allow_shadowing(false);
    Ok(())
}

/// Shadow `output-stream.write`, `.check-write`, `.blocking-write-and-flush` and the zero-fill and splice forms: the stock functions copy the guest's
/// whole `list<u8>` into a host `Vec` before checking (or, for the sink, ignoring) the permit, so the
/// length is checked first and an over-permit write traps. Same literal-version caveat as
/// [`clamp_monotonic_clock`].
fn clamp_output_stream_writes(linker: &mut Linker<HostState>) -> Result<()> {
    use wasmtime::component::{Resource, WasmList};
    use wasmtime::AsContext as _;
    use wasmtime::StoreContextMut;
    use wasmtime_wasi::p2::bindings::sync::io::streams::{Host as _, HostOutputStream as _, InputStream, OutputStream};
    type SpliceResult =
        wasmtime::Result<(std::result::Result<u64, wasmtime_wasi::p2::bindings::sync::io::streams::StreamError>,)>;
    type WriteResult =
        wasmtime::Result<(std::result::Result<(), wasmtime_wasi::p2::bindings::sync::io::streams::StreamError>,)>;
    linker.allow_shadowing(true);
    let mut inst = linker.instance("wasi:io/streams@0.2.12")?;
    inst.func_wrap(
        "[method]output-stream.write",
        |mut c: StoreContextMut<'_, HostState>, (s, list): (Resource<OutputStream>, WasmList<u8>)| -> WriteResult {
            let max = c.data().ctx.wasi_limits.stream_write_bytes;
            if list.len() > max {
                return Err(wasmtime::format_err!("output-stream.write of {} bytes exceeds limit {max}", list.len()));
            }
            let bytes = list.as_le_slice(c.as_context()).to_vec();
            let t = &mut c.data_mut().table;
            match t.write(s, bytes) {
                Ok(()) => Ok((Ok(()),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    // The permit follows the write bound, so a guest that honours `check-write` never exceeds it.
    inst.func_wrap(
        "[method]output-stream.check-write",
        |mut c: StoreContextMut<'_, HostState>,
         (s,): (Resource<OutputStream>,)|
         -> wasmtime::Result<(
            std::result::Result<u64, wasmtime_wasi::p2::bindings::sync::io::streams::StreamError>,
        )> {
            let max = c.data().ctx.wasi_limits.stream_write_bytes as u64;
            let t = &mut c.data_mut().table;
            match t.check_write(s) {
                Ok(n) => Ok((Ok(n.min(max)),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    // The zero-fill and splice forms reach the stock permit (64 KiB, 4096 blocking), not the configured
    // bounds, so each is held to the same setting as its byte-list sibling.
    inst.func_wrap(
        "[method]output-stream.write-zeroes",
        |mut c: StoreContextMut<'_, HostState>, (s, len): (Resource<OutputStream>, u64)| -> WriteResult {
            let max = c.data().ctx.wasi_limits.stream_write_bytes;
            if len > max as u64 {
                return Err(wasmtime::format_err!("output-stream.write-zeroes of {len} bytes exceeds limit {max}"));
            }
            let t = &mut c.data_mut().table;
            match t.write_zeroes(s, len) {
                Ok(()) => Ok((Ok(()),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    inst.func_wrap(
        "[method]output-stream.blocking-write-zeroes-and-flush",
        |mut c: StoreContextMut<'_, HostState>, (s, len): (Resource<OutputStream>, u64)| -> WriteResult {
            let max = c.data().ctx.wasi_limits.blocking_write_bytes;
            if len > max as u64 {
                return Err(wasmtime::format_err!(
                    "output-stream.blocking-write-zeroes-and-flush of {len} bytes exceeds limit {max}"
                ));
            }
            let t = &mut c.data_mut().table;
            match t.blocking_write_zeroes_and_flush(s, len) {
                Ok(()) => Ok((Ok(()),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    inst.func_wrap(
        "[method]output-stream.splice",
        |mut c: StoreContextMut<'_, HostState>,
         (d, src, len): (Resource<OutputStream>, Resource<InputStream>, u64)|
         -> SpliceResult {
            let len = len.min(c.data().ctx.wasi_limits.stream_write_bytes as u64);
            let t = &mut c.data_mut().table;
            match t.splice(d, src, len) {
                Ok(n) => Ok((Ok(n),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    inst.func_wrap(
        "[method]output-stream.blocking-splice",
        |mut c: StoreContextMut<'_, HostState>,
         (d, src, len): (Resource<OutputStream>, Resource<InputStream>, u64)|
         -> SpliceResult {
            let len = len.min(c.data().ctx.wasi_limits.blocking_write_bytes as u64);
            let t = &mut c.data_mut().table;
            match t.blocking_splice(d, src, len) {
                Ok(n) => Ok((Ok(n),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    inst.func_wrap(
        "[method]output-stream.blocking-write-and-flush",
        |mut c: StoreContextMut<'_, HostState>, (s, list): (Resource<OutputStream>, WasmList<u8>)| -> WriteResult {
            let max = c.data().ctx.wasi_limits.blocking_write_bytes;
            if list.len() > max {
                return Err(wasmtime::format_err!(
                    "output-stream.blocking-write-and-flush of {} bytes exceeds limit {max}",
                    list.len()
                ));
            }
            let bytes = list.as_le_slice(c.as_context()).to_vec();
            let t = &mut c.data_mut().table;
            match t.blocking_write_and_flush(s, bytes) {
                Ok(()) => Ok((Ok(()),)),
                Err(e) => Ok((Err(t.convert_stream_error(e)?),)),
            }
        },
    )?;
    linker.allow_shadowing(false);
    Ok(())
}

/// Shadow `poll` so the guest's `list<borrow<pollable>>` is length-checked before it is lifted. Each
/// lent borrow counts against the store's handle cap, but only as it is lifted, after the stock lift
/// has reserved `Vec::with_capacity(len)`; this shadow bounds that reservation. A longer list could only
/// repeat a pollable. Same literal-version caveat as [`clamp_monotonic_clock`].
fn clamp_poll(linker: &mut Linker<HostState>) -> Result<()> {
    use wasmtime::component::{Resource, WasmList};
    use wasmtime::AsContextMut as _;
    use wasmtime::StoreContextMut;
    use wasmtime_wasi::p2::bindings::sync::io::poll::{Host as _, Pollable};
    linker.allow_shadowing(true);
    let mut inst = linker.instance("wasi:io/poll@0.2.12")?;
    inst.func_wrap(
        "poll",
        |mut c: StoreContextMut<'_, HostState>,
         (list,): (WasmList<Resource<Pollable>>,)|
         -> wasmtime::Result<(Vec<u32>,)> {
            let max = c.data().ctx.wasi_limits.poll_list;
            if list.len() > max {
                return Err(wasmtime::format_err!("poll of {} pollables exceeds limit {max}", list.len()));
            }
            let mut v = Vec::with_capacity(list.len());
            for p in list.iter(c.as_context_mut())? {
                v.push(p?);
            }
            Ok((c.data_mut().table.poll(v)?,))
        },
    )?;
    linker.allow_shadowing(false);
    Ok(())
}

/// The `forbidden` detail of a call through a gated capability the frame does not hold. It names the grant flag
/// and says whose deployment withheld it: the verb's own, or a verb above it in the call tree, whose set narrows
/// every verb it composes (ADR-0205).
fn not_granted(verb: &str, label: &str, flag: &str, own: bool) -> String {
    if own {
        format!(
            "verb '{verb}' is not granted the {label} capability in this call: a verb that composes it does not hold it; deploy that verb with {flag}=allow"
        )
    } else {
        format!("verb '{verb}' is not granted the {label} capability; deploy it with {flag}=allow")
    }
}

/// What a calling frame contributes to a sub-invocation: its effective (attenuated)
/// capability set — which flows DOWN the tree as an intersection so a descendant
/// never exceeds an ancestor — and its kind. A `function` caller may not reach an
/// `action` (C2); the request root has no caller, so `kind` is `None` there.
#[derive(Clone)]
struct CallerCtx {
    caps: CapSet,
    kind: Option<VerbKind>,
    /// The edge that admitted this call, `None` for a root (ADR-0043).
    edge: Option<CallEdge>,
    /// The calling frame is an HTTP verb, which composes functions only (ADR-0161 D7).
    under_http: bool,
    /// The calling frame's `owner_chain` bit; ignored at a root (ADR-0181).
    owner_chain: bool,
    /// The calling frame's `invoker_known` bit; ignored at a root (ADR-0084 rule 6).
    invoker_known: bool,
    /// The calling frame's `lent` bit, or at a root whether its tree is a firing of a real registrant (ADR-0196 D1).
    lent: bool,
    /// The root of a lifecycle hook tree, which switches to its registrant like a `runs_as=owner` verb (ADR-0196 D1).
    hook_root: bool,
    /// The one owner besides the lender whose code this call may run on lent authority: the owner the calling verb's
    /// record pinned for the exact edge that admitted the call, or the owner a firing's registration pinned for its
    /// root target (ADR-0197).
    pinned_owner: Option<String>,
}

/// The origin of the tree an `Executor::invoke` is starting: a firing sets the thread's scope, anything else is a request.
fn tree_origin() -> TreeOrigin {
    if crate::delegation::in_firing() {
        TreeOrigin::Firing
    } else {
        TreeOrigin::Request
    }
}

/// What started an invocation tree (ADR-0196 D1): decided where the tree starts, never inside `run_tree`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeOrigin {
    /// A request, an async continuation or `/mcp`: the principal is the one the request brought.
    Request,
    /// A lifecycle hook, which runs as its registrant.
    Hook,
    /// A schedule or subscription firing, which runs as its registrant.
    Firing,
}

/// The refusals of `identity.invoker()` (ADR-0084). Fixed sentences, with no route and no principal.
const INVOKER_NOT_GRANTED_DETAIL: &str = "this verb may not ask who started the call; deploy it with invoker=1";
const INVOKER_CHAIN_DETAIL: &str = "this verb may not ask who started this call, because a verb of another owner made it; this verb's owner can allow that account with invokerVia in the verb's policy";

/// One call step of ADR-0084 rule 6: whether a frame running as `caller` passes the originator on to `callee`.
/// Two anonymous principals are the same one; the anonymous owner is nobody's account.
fn passes_invoker(caller: &Principal, invoker: &Principal, callee: &DeployedVerb) -> bool {
    caller.subject == invoker.subject
        || caller.subject.as_deref().is_some_and(|s| {
            (s == callee.policy.owner && s != "anonymous") || crate::policy::invoker_via_names(&callee.invoker_via, s)
        })
}

/// Fixed sentences, with no route and no principal: on a composition hop the route is the guest's own string.
const LENT_NOT_OWNER_DETAIL: &str = "a verb in this request would run with lent authority, but its code was not written by its owner; this lasts until its owner saves the code again";
const LENT_DELEGATED_DETAIL: &str = "a verb in this request would run with lent authority, but its code was written under a delegation; this lasts until its owner saves the code again with their own credential";
const LENT_REACH_DETAIL: &str = "a verb in this request would run with lent authority, but the verb it reaches belongs to another principal that neither lends this authority nor was chosen by the calling verb's owner; this lasts until that owner chooses it or the route stops reaching it";
/// The detail of a call ADR-0227 refuses: no route and no principal, as above.
const UNTRUSTED_AUTHOR_DETAIL: &str = "a verb in this request would run with the authority of someone who did not save its code, and this server allows that only for authors its operator trusts";
/// The one sentence for a refused owner (ADR-0225 D5): it names no subject and no list.
const OWNER_REFUSED_DETAIL: &str =
    "a verb in this request runs as its owner, and this server runs nothing as that owner now";

/// The declared edge a composed call travels, with the route of the verb that declared it.
#[derive(Clone)]
struct CallEdge {
    kind: VerbKind,
    caller: String,
}

/// The one resolution step (ADR-0138 D7): `NotFound` for an object part that is not addressable
/// (a `.`/`..` or `@` segment; the empty root path stays valid), `VerbNotDeployed` when no
/// definition resolves, else the definition, its definition path and its
/// rendered route pattern.
pub(crate) fn resolve_route_def(
    registry: &Registry,
    object_path: &str,
    verb: &str,
) -> std::result::Result<(Arc<DeployedVerb>, String, String), InvokeError> {
    if !object_path.is_empty() && !is_addressable_object_path(object_path) {
        return Err(InvokeError::NotFound);
    }
    registry.resolve_def_route(object_path, verb).ok_or(InvokeError::VerbNotDeployed)
}

/// `restact_code` grammar: a stable lower-kebab-case token (ASCII letters a-z, digits, single
/// interior hyphens), at most 64 bytes.
fn is_restact_code_token(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && !code.starts_with('-')
        && !code.ends_with('-')
        && !code.contains("--")
        && code.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The frame boundary for a code a guest or native verb returns, checked before any other
/// judgement of the code. A code outside the token grammar (an SOH-suffixed forgery of a reserved
/// code, say) becomes the ordinary application-error code `invalid-input`, which is also what a
/// non-honoured reserved code becomes; the message is kept.
pub(crate) fn guest_error(code: String, message: String) -> InvokeError {
    if is_restact_code_token(&code) {
        InvokeError::Guest { code, message }
    } else {
        InvokeError::Guest { code: "invalid-input".to_string(), message }
    }
}

/// True when `code`, or its first SOH-separated field, is the reserved absent-route code.
pub(crate) fn is_not_deployed_code(code: &str) -> bool {
    code.split('\u{1}').next() == Some("verb-not-deployed")
}

/// The D3 rewrite (ADR-0138): an error from a verb that RAN never carries `verb-not-deployed`,
/// whatever its shape, so no verb can tell its caller that the route it was invoked on is empty.
/// The message is kept.
fn rewrite_not_deployed(e: InvokeError) -> InvokeError {
    match e {
        InvokeError::VerbNotDeployed => {
            InvokeError::Guest { code: "not-found".into(), message: "no verb deployed".into() }
        }
        InvokeError::Guest { code, message } if is_not_deployed_code(&code) => {
            InvokeError::Guest { code: "not-found".into(), message }
        }
        InvokeError::Remote { code, detail, .. } if is_not_deployed_code(&code) => {
            InvokeError::Remote { status: 404, code: "not-found".into(), detail, over_limit: false }
        }
        InvokeError::Refused { code, detail } if is_not_deployed_code(&code) => {
            InvokeError::Refused { code: "not-found".into(), detail }
        }
        other => other,
    }
}

/// Instantiate + invoke `verb` from the registry, debiting the shared `pool`.
/// Used for every composed sub-invocation (a root resolves first and calls `run_tree`). Returns
/// `VerbNotDeployed` exactly when `route` itself does not resolve (D3).
#[allow(clippy::too_many_arguments)]
fn invoke_core(
    ctx: &ExecCtx,
    route: &str,
    input: Vec<u8>,
    pool: &Arc<AtomicU64>,
    llm_calls: &Arc<AtomicU32>,
    tree_deadline: &Arc<TreeDeadline>,
    delegation_refusal: &DelegationRefusal,
    call_stack: &Arc<CallStack>,
    principal: &Principal,
    invoker: &Principal,
    actor: &Option<String>,
    write_scope: &Option<Arc<crate::write_scope::TreeWriteScope>>,
    caller: CallerCtx,
) -> std::result::Result<Vec<u8>, InvokeError> {
    let (object_path, verb) = split_route(route);
    let resolved = resolve_route_def(&ctx.registry, object_path, verb)?;
    let result = invoke_core_resolved(
        ctx,
        route,
        input,
        pool,
        llm_calls,
        tree_deadline,
        delegation_refusal,
        call_stack,
        principal,
        invoker,
        actor,
        write_scope,
        caller,
        resolved,
        None,
    )
    .map_err(rewrite_not_deployed);
    // A composed child is judged at its own boundary, so its caller never reads a forged code.
    gate_guest_codes(result, delegation_refusal)
}

/// Whether a call tree with this root can reach the store's path index. A frame below the root holds no capability the
/// root lacks, but a native's `query` asks for none, and a model call writes its budget's rows.
fn tree_may_use_index(root: CapSet, declares_calls: bool, native: bool) -> bool {
    root.data || root.llm || (root.compose && declares_calls) || native
}

#[allow(clippy::too_many_arguments)]
fn invoke_core_resolved(
    ctx: &ExecCtx,
    route: &str,
    input: Vec<u8>,
    pool: &Arc<AtomicU64>,
    // D3 (ADR-0095): the tree-shared `llm.complete` call counter, threaded
    // exactly like `pool` (see `HostState::llm_calls`'s doc comment).
    llm_calls: &Arc<AtomicU32>,
    tree_deadline: &Arc<TreeDeadline>,
    // restact#266: the tree-shared host refusal record (`HostState::delegation_refusal`).
    delegation_refusal: &DelegationRefusal,
    call_stack: &Arc<CallStack>,
    principal: &Principal,
    // The frame originator (ADR-0084): the tree's ROOT principal, set once by
    // `run_tree` and passed down UNCHANGED across every hop and every
    // `runs_as=owner` switch. Whether a frame may read it is `CallerCtx::invoker_known`.
    invoker: &Principal,
    // The delegation record (ADR-0109 D6 a): the actor whose grant bounds the
    // work, carried on the frame BESIDE `invoker`, set once by `run_tree`,
    // passed down unchanged through every hop and across a `runs_as=owner`
    // switch (the switched frame keeps the owner's authority and carries the
    // actor), and never re-derived from anything but the caller's own frame --
    // except that a switch into STAMPED code takes the stamp's actor (D6 c).
    actor: &Option<String>,
    // The request's write scope (ADR-0187), beside `actor`: set once by `run_tree`, passed down unchanged through every
    // hop and across a `runs_as=owner` switch, and `None` for a tree no request scoped (a hook, a firing).
    write_scope: &Option<Arc<crate::write_scope::TreeWriteScope>>,
    caller: CallerCtx,
    // Resolved by `invoke_core`, or by the root before `run_tree` (the ancestor walk, draft §Resolution): the DEFINITION, its
    // definition path (the pattern, e.g. `counters/{id}`, which a `shared` data property's single
    // value is stored against) and the route rendered from the registry entry's OWN verb field.
    // The concrete `route` is the call-stack identity, so two distinct target objects sharing one
    // `{id}` definition are not a cycle.
    resolved: (Arc<DeployedVerb>, String, String),
    // The root's explicit HTTP entry (ADR-0161 D8): used only when the call stack is empty. A
    // composed child and a lifecycle hook tree pass `None` and see the synthetic request.
    entry: Option<&crate::http_verb::frame::HttpEntry>,
) -> std::result::Result<Vec<u8>, InvokeError> {
    let (object_path, _verb) = split_route(route);
    let (dv, def_path, route_pattern) = resolved;

    // Use the definition selected at this hop and the original caller, even across runs-as-owner.
    if invoker.subject.as_deref() != Some(&dv.policy.owner) {
        call_stack.foreign_owner.store(true, Ordering::Relaxed);
    }
    if let Some(definitions) = &call_stack.delegated_definitions {
        let route = route_pattern.trim_start_matches('/');
        let sha = dv.source_sha256.as_deref().unwrap_or(&dv.sha256);
        if dv.runs_as_owner || caller.lent || dv.native.is_some() || !definitions.lock_safe().record(route, sha) {
            call_stack.withhold_fuel.store(true, Ordering::Relaxed);
        }
    }

    // Representation-negotiation context (ADR-0053): only the ROOT frame (the
    // request the HTTP layer invoked, i.e. an empty call stack) negotiates a
    // representation; a composed sub-verb gets `None`.
    let is_root = call_stack.lock_safe().is_empty();
    let request = if is_root { crate::request::current() } else { None };
    let mut http_frame = match entry {
        Some(e) if is_root => crate::http_verb::frame::HttpFrame::root(e),
        _ => crate::http_verb::frame::HttpFrame::synthetic(dv.kind),
    }
    .with_rules(dv.http.as_ref().map(|h| frame_rules(&dv, &route_pattern, h)))
    .with_spelling(spelling_for(&dv));
    if dv.http.is_some() {
        http_frame = http_frame.with_route(&crate::http_verb::frame::route_target(route));
    }

    // Function purity (C2, draft §HTTP Method Semantics: "a function MUST NOT
    // invoke an action"): a `function` caller may compose only other functions, so
    // a `GET` root can never reach a side-effecting action through the tree. The
    // root itself has no caller kind (`None`) — its method↔kind match is enforced
    // at the HTTP edge (`invoke`/`invoke_metered`).
    if caller.kind == Some(VerbKind::Function) && dv.kind == VerbKind::Action {
        return Err(InvokeError::FunctionSideEffect(format!("a function may not invoke the action '{route}'")));
    }

    // An edge recorded as a function call refuses a target that is an action now, until the caller is
    // written again (ADR-0043); after C5 and before the execute policy.
    if let Some(edge) = &caller.edge {
        if edge.kind == VerbKind::Function && dv.kind == VerbKind::Action {
            return Err(InvokeError::FunctionSideEffect(format!(
                "'{route}' is an action, but '{}' recorded this call as a function call when its record was last written; write '{}' again to record the edge's current kind",
                edge.caller, edge.caller
            )));
        }
    }

    // D7 is decided here, on the record that runs, so a callee redeployed as an action between a
    // caller's read and this one cannot run beneath an HTTP frame.
    if caller.under_http && dv.kind == VerbKind::Action {
        return Err(InvokeError::FunctionSideEffect(http_compose_detail(route, "is an action")));
    }

    // Effective authority = caller's effective set ∩ this verb's GRANTED
    // capabilities (E-3). Flows down the tree; a descendant never exceeds an
    // ancestor.
    let own =
        CapSet { compose: dv.granted_compose, data: dv.granted_data, event: dv.granted_event, llm: dv.granted_llm };
    let effective = caller.caps.intersect(own);

    // Authorization: execute is checked against the request's caller at EVERY
    // hop (runs-as-caller; ADR-0017). Anonymous denial → 401, otherwise 403.
    let readers_resolver = crate::request::RequestScopedReaders(ctx);
    match dv.policy.allows(Action::Execute, principal, &readers_resolver) {
        crate::policy::Decision::Admits => {}
        crate::policy::Decision::Unknown => return Err(undecided_error()),
        crate::policy::Decision::Refuses => {
            return Err(if principal.is_anonymous() {
                InvokeError::Unauthorized
            } else {
                InvokeError::Forbidden(format!("may not execute '{route}'"))
            });
        }
    }

    // A fenced record (ADR-0016): its code could not be read at restore, so nothing runs. After the
    // execute check, so a caller who may not run the verb learns nothing of the store, and on the one path
    // every invocation takes: a root, a composed call, a lifecycle hook and a schedule or subscription firing.
    if let Some(fault) = dv.code_fault {
        if is_root {
            crate::request::mark_store_fault(route, fault);
        }
        return Err(code_fault_error(fault));
    }
    // An isolation worker's restore did not read the code, so this is where a missing or damaged blob fences.
    if let Some(fault) = ctx.unchecked_code_fault(route, &dv) {
        if is_root {
            crate::request::mark_store_fault(route, fault);
        }
        return Err(code_fault_error(fault));
    }

    // Required features (draft, Deployment profile): after the execute check, so a caller who may
    // not run the verb learns nothing of it, and on this one path every invocation takes: a root,
    // a composed call, a lifecycle hook and a schedule or subscription firing. The host attests the
    // code, so a verb cannot forge it.
    if !dv.requires.is_empty() {
        if let Some(detail) = ctx.unadvertised_required(&dv.requires) {
            delegation_refusal.lock_safe().record("unsupported-feature", &detail);
            return Err(InvokeError::Refused { code: "unsupported-feature".to_string(), detail });
        }
    }

    // The entry gate (ADR-0161 D18): a verify-gated verb runs only as the root of an `invoke_http` call
    // whose entry carries the mark the parent sets after verifying. A composed child, a schedule, a
    // subscription and any other entry reach here with no entry, so none can borrow a verification.
    if dv.http.as_ref().is_some_and(|h| h.verify.is_some()) && !(is_root && entry.is_some_and(|e| e.verified())) {
        return Err(InvokeError::Forbidden(crate::http_verb::webhook::verify::OWN_ROUTE_ONLY.to_string()));
    }

    // Lent authority reaches only owners its lender chose (ADR-0197). After the execute check, so a caller who may not
    // run it learns nothing, and before the writer check, which a re-save of the stranger's code would satisfy.
    let switches = dv.runs_as_owner || caller.hook_root;
    if caller.lent && !switches && dv.native.is_none() {
        let owner = dv.policy.owner.as_str();
        if principal.subject.as_deref() != Some(owner) && caller.pinned_owner.as_deref() != Some(owner) {
            delegation_refusal.lock_safe().record("unavailable", LENT_REACH_DETAIL);
            return Err(InvokeError::Refused {
                code: "unavailable".to_string(),
                detail: LENT_REACH_DETAIL.to_string(),
            });
        }
    }

    // Lent authority (ADR-0196 D2): a verb that does not switch itself runs only code its owner wrote with full
    // authority; after the execute check so a caller who may not run it learns nothing, before anything of it runs.
    if caller.lent && !switches && dv.native.is_none() {
        let refusal = match dv.code_writer {
            crate::registry::CodeWriter::OwnerFull => None,
            crate::registry::CodeWriter::OwnerDelegated => Some(("delegation-bound", LENT_DELEGATED_DETAIL)),
            crate::registry::CodeWriter::NotOwner => Some(("unavailable", LENT_NOT_OWNER_DETAIL)),
        };
        if let Some((code, detail)) = refusal {
            // Kept for the tree so a parent that passes the refusal up keeps the host's status (ADR-0147).
            delegation_refusal.lock_safe().record(code, detail);
            return Err(InvokeError::Refused { code: code.to_string(), detail: detail.to_string() });
        }
    }

    // The operator's trusted authors (ADR-0227 D4): after the checks above and before the switch, over what the callee
    // was granted. A hook's root runs as its registrant.
    if !caller.hook_root
        && !crate::policy::trusted_author_admits(ctx.trusted_authors.as_ref(), principal, &dv.author_facts())
    {
        return Err(InvokeError::Forbidden(UNTRUSTED_AUTHOR_DETAIL.to_string()));
    }

    // An operator's own write (ADR-0031), asked again on the definition about to run: the edge's look-up may be old.
    // Only the request's root carries the mark, and a hook's root is not it.
    if !caller.hook_root
        && request.as_ref().is_some_and(|r| r.operator_unchosen)
        && crate::policy::operator_must_choose(ctx.trusted_authors.as_ref(), principal, &dv.author_facts())
    {
        return Err(InvokeError::Forbidden(crate::policy::accessor_choice_detail(route)));
    }

    // ADR-0084 rule 6, decided on the principal the calling frame runs as, so before this verb's own switch below.
    let invoker_known = is_root || (caller.invoker_known && passes_invoker(principal, invoker, &dv));

    // Runs-as-owner (ADR-0044): a verb deployed with `?runs_as=owner` executes
    // with its OWNER's authority — setuid-style; the owner opted in at deploy.
    // The execute check ABOVE ran against the REAL caller (policy still gates
    // who can trigger it), and billing is untouched (the fuel pool and the
    // tenant quota stay the real caller's — authority switches, cost does not).
    // The switched principal threads down the whole subtree (the owner's verb
    // acts as the owner end-to-end), drives the identity capability, the object
    // ACLs, and descendants' execute checks. Same conservative synthesis as
    // lifecycle hooks: subject only, no roles/scopes/groups/claims.
    let owner_authority;
    let mut frame_actor: Option<String> = actor.clone();
    let principal: &Principal = if dv.runs_as_owner {
        // ADR-0187 R2: a scoped tree does not run with another owner's authority, whoever started it and whether this is
        // the root or a composed call. Decided from the record alone, before the stamp read below, so the answer does
        // not depend on stored state.
        if let Some(ws) = write_scope {
            if !ws.admits_owner(&dv.policy.owner) {
                return Err(InvokeError::Forbidden(crate::write_scope::SWITCH_REFUSAL.to_string()));
            }
        }
        // Nothing runs as a refused owner, natives included (ADR-0225 D5). Before the stamp read below.
        if crate::refused_subjects::of_tree().contains(&dv.policy.owner) {
            delegation_refusal.lock_safe().record("unavailable", OWNER_REFUSED_DETAIL);
            return Err(InvokeError::Refused {
                code: "unavailable".to_string(),
                detail: OWNER_REFUSED_DETAIL.to_string(),
            });
        }
        // ADR-0109 D6 c, stamp-check site 1 of 3: every authority switch into a
        // stamped verb, whoever the caller and whatever the path (a direct
        // request, a composition hop, a registration firing, an anonymous GET of
        // a public function). Refused BEFORE the switch, so no owner authority
        // is ever lent to code a dead (or, for an action, read-only) grant left.
        if let Some(stamp) = &dv.elevated {
            if crate::delegation::paused(ctx.delegation_enabled, &*ctx.store, &stamp.grant, dv.kind == VerbKind::Action)
            {
                // restact#266 (review I-1): one FIXED sentence, no route and no value a guest
                // influenced -- on a composition hop `route` is the guest's own `compose()`
                // string, and resolution walks up the path, so interpolating it would let a
                // verb put arbitrary text (newlines included) under a trusted code.
                let detail = "a verb in this request was installed under a delegation that no \
                              longer allows it to run as its owner; its owner \
                              re-saving it ends the pause"
                    .to_string();
                // restact#266: the host's own words, kept for the tree (first refusal wins), so
                // a guest that propagates this refusal can be told from one that forges it.
                delegation_refusal.lock_safe().record("delegation-bound", &detail);
                return Err(InvokeError::Refused { code: "delegation-bound".to_string(), detail });
            }
            // A live stamp: the switched frame carries the stamp's actor (D6 c),
            // even when someone else triggered it, so code an agent installed
            // cannot launder the agent's acts into acts with no actor.
            frame_actor = Some(stamp.actor.clone());
        }
        owner_authority = registrant_principal(&dv.policy.owner);
        &owner_authority
    } else {
        principal
    };
    // ADR-0181: a root frame is on the chain when its principal owns the verb, a `runs_as=owner` frame
    // always, and a child only while its parent was and its principal still owns the verb.
    let owns = principal.subject.as_deref() == Some(dv.policy.owner.as_str());
    let owner_chain = dv.runs_as_owner || (owns && (is_root || caller.owner_chain));
    // A switch to a real principal starts lending for the frames below it; a switch to the anonymous principal lends
    // nothing. Any other frame passes its caller's bit down (ADR-0196 D1).
    let lent = if switches { !principal.is_anonymous() } else { caller.lent };

    // The site's checks for this call (ADR-0221), looked up once; a host with none does nothing more.
    let judge = ctx.site_checks.as_deref().and_then(|checks| {
        let bare_read =
            is_root && (entry.is_some_and(|e| e.is_bare_read()) || request.as_ref().is_some_and(|r| r.bare_read));
        let covering = checks.covering(route, bare_read)?;
        let route = route.trim_start_matches('/');
        let asking = checks.is_remote().then(|| Asking {
            root: is_root && call_stack.hook_route.is_none(),
            caller: match &call_stack.hook_route {
                Some(hook) => HookCaller::Registrant { hook: hook.clone() },
                None => HookCaller::Request,
            },
        });
        Some(Judge { covering, route, caller: invoker, sender: call_stack.sender.as_deref(), asking })
    });
    // A preparation covers only a definition it can hold to its answer (ADR-0221 D6), decided on the one that runs.
    let prepares = judge.as_ref().is_some_and(|j| j.covering.prepares());
    if prepares && !crate::site_checks::prepare::eligible(&dv) {
        return Err(crate::site_checks::judge::refused());
    }
    let covered = judge.as_ref().map(|_| CoveredRecord::mark(delegation_refusal));

    // Before the tree's clock starts, and before any lock a write takes.
    if is_root && tree_may_use_index(effective, !dv.allowed_calls.is_empty(), dv.native.is_some()) {
        ctx.store.prepare_index();
    }

    // Native (host-implemented) verb (ADR-0052): dispatch to the registered host fn
    // instead of compiling/instantiating wasm. It shares the resolved `dv`, the
    // switched `principal`, the `effective` caps, the cycle/depth bounds, the
    // object-data snapshot, and the success-persist — but burns NO fuel (it is trusted
    // host code, bounded by wall-time + quota, not the fuel model; ADR-0052 sd-3).
    if let Some(native_fn) = dv.native.clone() {
        let run = invoke_native(
            ctx,
            route,
            &dv,
            &def_path,
            &route_pattern,
            input,
            pool,
            llm_calls,
            tree_deadline,
            delegation_refusal,
            call_stack,
            principal,
            invoker,
            &frame_actor,
            write_scope,
            owner_chain,
            invoker_known,
            lent,
            effective,
            native_fn,
            request,
            caller.hook_root,
            judge.as_ref(),
        );
        if let Some(covered) = covered {
            covered.finish(&run);
        }
        return run;
    }

    // Script-backed verb (ADR-0024): the executable is the shared interpreter
    // component, so its stored source is framed ahead of the input below — the
    // 0.1.0 `invoke(payload)` then carries both. Read before the call-stack push
    // so a missing-source blob is a clean early return.
    let (source, script) = match &dv.source_sha256 {
        None => (None, None),
        Some(src) => {
            let source = ctx.source_bytes(src)?;
            let language = Language::of(&dv.source_media_type, source.as_slice());
            (Some(source), Some(language))
        }
    };
    // What a failure of this frame is stamped with: the code that ran.
    let code_sha = dv.source_sha256.clone().unwrap_or_else(|| dv.sha256.clone());

    // Cycle + depth checks against the shared call stack.
    {
        let stack = call_stack.lock_safe();
        if stack.iter().any(|v| v == route) {
            return Err(InvokeError::Composition(format!("cycle detected: '{route}' is already on the call stack")));
        }
        if stack.len() >= MAX_DEPTH {
            return Err(InvokeError::Composition(format!("max composition depth {MAX_DEPTH} exceeded")));
        }
    }

    // A worker past its wasm deadline, or a tree past its own, starts no further frame.
    if worker_deadline_passed() || tree_deadline.passed() {
        return Err(InvokeError::Timeout);
    }

    // Shared budget: cheap early-out if the pool is already drained (skips the
    // compile below). The actual reservation is atomic, just before instantiation.
    if pool.load(Ordering::Acquire) == 0 {
        return Err(InvokeError::BudgetExhausted);
    }
    let frame_ticks = (dv.limits.wall_clock_ms / ctx.tick_ms).max(1);

    call_stack.lock_safe().push(route.to_string());

    // Instantiate + run the verb component under the same Store-level
    // fuel/epoch/memory limits.
    let loaded = ctx.verb_pre(&route_pattern, &dv).inspect_err(|e| {
        // The host's own link refusal, kept for the tree (first wins), so a verb that
        // passes it on is told from one that forges the code.
        if let InvokeError::Refused { code, detail } = e {
            if code == "verb-unlinkable" {
                delegation_refusal.lock_safe().record("verb-unlinkable", detail);
            }
        }
    });
    // A prepared frame's wall counts from its preparation, and the guest gets what is left (ADR-0221 D10).
    let prepared_wall = (prepares && loaded.is_ok()).then(|| tree_deadline.enter_frame(dv.limits.wall_clock_ms));
    // Before any fuel is reserved, with no lock held and outside the epoch-interrupted call.
    let loaded = loaded.and_then(|pre| {
        let (replaced, prepared) = match judge.as_ref().filter(|_| prepares) {
            Some(j) => j.prepare(ctx, frame_ends(tree_deadline))?,
            None => Default::default(),
        };
        Ok((pre, replaced, prepared))
    });
    let run: std::result::Result<Vec<u8>, InvokeError> = match loaded {
        Err(e) => Err(e),
        Ok((pre, replaced, prepared)) => {
            if replaced.is_some() {
                // Fuel can reveal a site's private choice of input (ADR-0235).
                call_stack.withhold_fuel.store(true, Ordering::Relaxed);
                if let Some(request) = crate::request::current() {
                    request.mark_prepared_input();
                }
            }
            let input = replaced.unwrap_or(input);
            let input = match &source {
                Some(source) => frame(run_mode(&dv), source.as_slice(), &input),
                None => input,
            };
            // Reserve this frame's fuel slice from the shared pool (C3): take
            // min(remaining, this verb's limit) OUT of the pool now, so a composed
            // child — and any concurrent sibling — sees the reduced budget. The
            // unburned remainder is refunded on return, and the trampoline
            // lends/reclaims across each compose boundary; the tree is therefore
            // bounded to one budget for every burn/compose ordering.
            // Declared before the store, so the slots are free again when they stop counting.
            let account = call_stack.billing(invoker);
            let _slots = match ctx.pool_shares.take(&account, || frame_slots(&pre)) {
                Ok(held) => held,
                Err(hit) => {
                    call_stack.lock_safe().pop();
                    return Err(InvokeError::Quota(crate::quota::QuotaHit { pre_run: is_root, ..hit }));
                }
            };
            let grant = reserve_fuel(pool, dv.limits.fuel);
            if grant == 0 {
                // A concurrent sibling drained the pool after the load above.
                call_stack.lock_safe().pop();
                return Err(InvokeError::BudgetExhausted);
            }
            let held = ctx.hold_events(frame_atomic(ctx, Some(&http_frame)), effective.event, dv.kind);
            // Load the object-data snapshot ONLY for a verb granted `object`
            // (ADR-0023). Lock both keys briefly to read a consistent
            // snapshot, then release — no lock is held across the guest run
            // or a nested compose (deadlock-safe).
            let data = if effective.data {
                match try_load_frame_snapshot(ctx, object_path, &def_path, &dv, principal, lent) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        call_stack.lock_safe().pop();
                        refund_fuel(pool, grant);
                        return Err(e);
                    }
                }
            } else {
                None
            };
            let state = HostState {
                wall: WallGuard::default(),
                wasi: clocks::verb_wasi_ctx(&ctx.wasi_limits),
                table: ResourceTable::new(),
                max_memory: dv.limits.memory_bytes,
                tally: LimitTally::default(),
                oom: false,
                ctx: ctx.clone(),
                pool: pool.clone(),
                llm_calls: llm_calls.clone(),
                tree_deadline: tree_deadline.clone(),
                delegation_refusal: delegation_refusal.clone(),
                call_stack: call_stack.clone(),
                allowed_calls: dv.allowed_calls.clone(),
                action_calls: dv.action_calls.clone(),
                call_owners: dv.call_owners.clone(),
                verb: route.to_string(),
                // ADR-0100 D6 fix round (B1/B2): the host-minted deployed
                // pattern, never the caller's concrete route — from
                // `resolve_def_route`'s own rendering, never re-spliced from
                // `verb`.
                route_pattern,
                kind: dv.kind,
                principal: principal.clone(),
                invoker: invoker.clone(),
                owner: dv.policy.owner.clone(),
                owner_chain,
                lent,
                actor: frame_actor.clone(),
                write_scope: write_scope.clone(),
                invoker_granted: dv.invoker_grant,
                invoker_known,
                effective,
                own,
                fan_out: 0,
                failed_children: Default::default(),
                data,
                request: request.clone(),
                script_heap: frame::script_heap_for(dv.source_sha256.as_deref()),
                page_divisor: frame::page_divisor(&dv.source_media_type),
                http: Some(http_frame),
                property_refusal: None,
                publisher: PublisherFacts {
                    owner_written: dv.code_writer == crate::registry::CodeWriter::OwnerFull || dv.anonymous_code,
                    built: None,
                },
                held,
            };
            // ADR-0109 D6 a / D9 / D10: every write this frame makes -- the guest's
            // synchronous `set-at`, the commit of its buffered writes, the hooks they
            // fire -- is scoped to THIS frame's record, never to whatever the thread
            // was last doing. The scope is set and restored here, per frame, so a
            // frame with no actor (or a different one) cannot inherit its caller's.
            let (r, store, trap_ran) = crate::delegation::with_request_actor(frame_actor.clone(), || {
                // The clamp is taken here, right before the epoch deadline is armed, after the
                // component load and snapshot above, and a frame that is already late never starts.
                let ticks = match prepared_wall.as_ref().and_then(|wall| wall.own) {
                    None => Some(frame_ticks),
                    Some(end) => ticks_until(end, ctx.tick_ms).map(|left| left.min(frame_ticks)),
                };
                let Some(deadline) = ticks.and_then(|t| frame_deadline_ticks(ctx, tree_deadline, t)) else {
                    // Nothing ran: the store carries the whole grant back so it is refunded.
                    let mut store = Store::new(&ctx.engine, state);
                    let _ = store.set_fuel(grant);
                    return (Err(InvokeError::Timeout), store, None);
                };
                // Covered or not: a frame's wall bounds the checks of every call below it.
                let wall = ctx.site_checks.as_ref().map(|_| tree_deadline.enter_frame(dv.limits.wall_clock_ms));
                let (r, mut store, trap_ran) =
                    instantiate_and_call(&ctx.engine, &pre, state, deadline, ctx.tick_ms, grant, input);
                let raised = judge.is_some() && raised_by_verb(&r, script.is_some(), delegation_refusal);
                let mut forged = None;
                let state = store.data_mut();
                let mut r = frame_outcome(r, &mut state.failed_children, script);
                if let Err(InvokeError::VerbFailed(failure)) = &mut r {
                    failure.place(&state.route_pattern, &code_sha, &state.owner, lent);
                }
                // A prepared frame's wall counts from its preparation.
                let ends = |j: &Judge<'_>| {
                    let wall = prepared_wall.as_ref().or(wall.as_ref());
                    judging_ends(tree_deadline, wall, is_root, j.covering.extra())
                };
                let mut answer_checked = false;
                // The one judging point, before the commit and with no lock held (ADR-0221 D5).
                if let Some(j) = &judge {
                    if dv.source_sha256.is_some() {
                        record_runner_refusal(&r, delegation_refusal);
                    }
                    r = r.map_err(rewrite_not_deployed);
                    // Read before the gate rewrites it: a prepared route names the code the verb forged.
                    if let Err(InvokeError::Guest { code, message }) = &r {
                        forged = delegation_refusal.lock_safe().forged(code, message);
                    }
                    let answering = store.data().http.as_ref().filter(|h| h.is_http());
                    r = match (gate_guest_codes(r, delegation_refusal), answering) {
                        // Whatever the verb's kind and the status, an HTTP verb answers a response.
                        (Ok(bytes), Some(h)) => {
                            let media_type = h.content_type().map(str::to_string).or_else(|| dv.effective_produces());
                            let answer = match j.asking {
                                Some(_) => h.told_answer(),
                                None => h.shown_answer(media_type.as_deref()),
                            };
                            j.response(&bytes, media_type.as_deref(), &answer, ends(j)).map(|checked| {
                                answer_checked = checked;
                                bytes
                            })
                        }
                        (Ok(bytes), None) => {
                            let chosen = request.as_ref().filter(|_| j.asking.is_none());
                            let media_type = answered_type(chosen, caller.hook_root, &dv);
                            if dv.kind == VerbKind::Function {
                                j.function(&bytes, media_type.as_deref(), ends(j), prepared).map(|()| bytes)
                            } else {
                                j.action(&bytes, media_type.as_deref(), ends(j)).map(|checked| {
                                    answer_checked = checked;
                                    bytes
                                })
                            }
                        }
                        (Err(e), _) if raised => Err(j.raised(e, forged, ends(j))),
                        (other, _) => other,
                    };
                }
                // A composed or registered HTTP verb answering 400 or more is a failure to its caller, not a
                // body (ADR-0161 D15). It is judged above, as the response it is.
                if r.is_ok() {
                    if let Some(e) = store.data().http.as_ref().and_then(|h| h.failed_outcome()) {
                        r = Err(e);
                    }
                }
                // A status of 400 or more is an error return for the commit; the body is still served (ADR-0161 D9).
                let discarded = store.data().http.as_ref().is_some_and(|h| h.discards_commit());
                // Persist buffered object-data writes only on success. The lifecycle
                // reaction (ADR-0039) inside fires under registrant authority.
                if r.is_ok() && !discarded {
                    // An answer is judged before its commit, so one accepted in the extra time commits in it too.
                    let _commit_time =
                        judge.as_ref().filter(|_| answer_checked).map(|j| tree_deadline.extend_commit(ends(j)));
                    if let Some(d) = store.data().data.as_ref() {
                        if let Err(e) = persist_object_data_checked(
                            ctx,
                            d,
                            principal,
                            frame_atomic(ctx, store.data().http.as_ref()),
                            write_scope.as_deref(),
                        ) {
                            // What the commit refuses is an error like any other; a declared property's refusal is
                            // the frame's answer, as it is at the call.
                            let e = match PropertyRefusal::of(&e) {
                                Some(refusal) => {
                                    mark_request_refusal(store.data().request.as_deref());
                                    refusal.answer()
                                }
                                None => e,
                            };
                            r = Err(match &judge {
                                Some(j) => j.raised(e, None, ends(j)),
                                None => e,
                            });
                        }
                    }
                }
                if let Some(d) = store.data().data.as_ref() {
                    call_stack.end_frame(&d.blob_holds);
                }
                // What the frame held goes out after its commit, and only a successful one (ADR-0046, ADR-0161 D10).
                if r.is_ok() && !discarded {
                    ctx.publish_held_events(std::mem::take(&mut store.data_mut().held));
                }
                // The one channel the edge reads for a response content type (D8).
                if let (true, Some(h), Some(req)) = (r.is_ok(), store.data().http.as_ref(), request.as_ref()) {
                    h.finish_root(req);
                }
                (r, store, trap_ran)
            });
            // The script runners mint these themselves and refuse a script's forgery of them, so
            // from a script frame they are the host's.
            if dv.source_sha256.is_some() {
                record_runner_refusal(&r, delegation_refusal);
            }
            // Refund this frame's unburned fuel to the shared pool. Combined with the
            // reserve-on-entry above and the trampoline's lend/reclaim, every frame's
            // net effect on the pool is exactly `-consumed`, so after the whole tree
            // unwinds `pool == budget - total_consumed`. The tenant quota (run_tree)
            // is therefore debited the TRUE total with no saturation loss (C3).
            // A trapped frame's leftover is a stale reading, not a measure, so the pool still takes it (a parent
            // receives the child's error) while the quota is also charged what the frame could have burned
            // unmeasured: the stale leftover, capped by the most fuel its run time can burn (ADR-0022).
            let leftover = store.get_fuel().unwrap_or(0);
            if let Some(ran) = trap_ran {
                call_stack.forfeit(leftover.min(fuel_burnable_in(ran)));
            }
            refund_fuel(pool, leftover);
            r
        }
    };

    call_stack.lock_safe().pop();
    if let Some(covered) = covered {
        covered.finish(&run);
    }
    run
}

/// One wall-clock deadline for a composition tree: the root's wall, counted from when the root
/// frame is armed (so a wasm root's compile and snapshot load don't spend it) and shared by every frame. A tree started inside another (a lifecycle hook fired by
/// a write inside it) also ends by that tree's deadline, so a hook cannot outrun the request's wall.
struct TreeDeadline {
    wall: std::time::Duration,
    /// The enclosing tree's deadline, if this tree runs inside one.
    cap: Option<std::time::Instant>,
    /// `None` once started means no deadline: the wall overflows an `Instant`.
    at: std::sync::OnceLock<Option<std::time::Instant>>,
    /// The earliest wall of the frames now running, in this tree and around it. Only site checks read it, so it
    /// shortens no verb's run; only a host with registrations keeps it (ADR-0221 D10).
    frames_end: Mutex<Option<std::time::Instant>>,
    /// Set while a checked answer commits: the commit's own work may run to it, nothing it starts (ADR-0221 D10).
    commit_end: Mutex<Option<std::time::Instant>>,
}

/// Drops one frame's wall from its tree, however the frame is left.
struct FrameWall<'a> {
    tree: &'a TreeDeadline,
    outer: Option<std::time::Instant>,
    /// This frame's wall alone; `None` when it overflows an `Instant`.
    own: Option<std::time::Instant>,
}

impl Drop for FrameWall<'_> {
    fn drop(&mut self) {
        *self.tree.frames_end.lock_safe() = self.outer;
    }
}

impl TreeDeadline {
    fn new(wall: std::time::Duration) -> Self {
        Self {
            wall,
            cap: None,
            at: std::sync::OnceLock::new(),
            frames_end: Mutex::new(None),
            commit_end: Mutex::new(None),
        }
    }

    /// What a tree started inside this one ends by: this deadline, without any extra of a commit.
    fn handed_down(&self) -> Option<std::time::Instant> {
        self.at.get().copied().unwrap_or(self.cap)
    }

    /// What this tree's own store work ends by.
    fn work_end(&self) -> Option<std::time::Instant> {
        let commit = *self.commit_end.lock_safe();
        self.handed_down().map(|at| commit.map_or(at, |commit| commit.max(at)))
    }

    /// Lets the commit of a checked answer run to `end`, until the guard drops.
    fn extend_commit(&self, end: std::time::Instant) -> CommitTime<'_> {
        *self.commit_end.lock_safe() = Some(end);
        CommitTime(self)
    }

    fn frames_end(&self) -> Option<std::time::Instant> {
        *self.frames_end.lock_safe()
    }

    /// Counts the wall of a frame starting now until the guard drops.
    fn enter_frame(&self, wall_clock_ms: u64) -> FrameWall<'_> {
        let own = std::time::Instant::now().checked_add(std::time::Duration::from_millis(wall_clock_ms));
        let mut end = self.frames_end.lock_safe();
        let outer = *end;
        *end = [outer, own].into_iter().flatten().min();
        FrameWall { tree: self, outer, own }
    }

    /// The deadline, starting the clock on first use (the root, before any child can run).
    fn get(&self) -> Option<std::time::Instant> {
        *self.at.get_or_init(|| {
            let own = std::time::Instant::now().checked_add(self.wall);
            match (own, self.cap) {
                (Some(own), Some(cap)) => Some(own.min(cap)),
                (own, cap) => own.or(cap),
            }
        })
    }

    /// Has the deadline run out? Never starts the clock; before it starts, only the cap can pass.
    fn passed(&self) -> bool {
        let now = std::time::Instant::now();
        match self.at.get() {
            Some(at) => at.is_some_and(|at| now >= at),
            None => self.cap.is_some_and(|cap| now >= cap),
        }
    }
}

struct CommitTime<'a>(&'a TreeDeadline);

impl Drop for CommitTime<'_> {
    fn drop(&mut self) {
        *self.0.commit_end.lock_safe() = None;
    }
}

thread_local! {
    /// The deadline of the tree running on this thread; a tree started inside it is capped by it.
    static CURRENT_DEADLINE: std::cell::RefCell<Option<Arc<TreeDeadline>>> = const { std::cell::RefCell::new(None) };
}

/// Makes `deadline` the thread's current tree deadline, restoring the previous one on drop.
struct DeadlineScope(Option<Arc<TreeDeadline>>);

impl DeadlineScope {
    fn enter(deadline: &Arc<TreeDeadline>) -> Self {
        DeadlineScope(CURRENT_DEADLINE.with(|c| c.replace(Some(deadline.clone()))))
    }
}

impl Drop for DeadlineScope {
    fn drop(&mut self) {
        CURRENT_DEADLINE.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// The instant by which a process-isolation worker must have stopped running wasm, set once
/// from the parent's request. The parent kills the worker some margin after it, so wasm always
/// ends first and the response still carries the fuel and hook usage to be charged.
static WORKER_DEADLINE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Record the worker's wasm deadline as a unix-epoch millisecond timestamp (the form the parent
/// sends). A deadline already past makes every frame stop at its first tick.
pub(crate) fn set_worker_deadline(unix_ms: u64) {
    let now_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let _ = WORKER_DEADLINE
        .set(std::time::Instant::now() + std::time::Duration::from_millis(unix_ms.saturating_sub(now_ms)));
}

/// Has `at` (a worker deadline, when one is set) been reached by `now`?
fn deadline_passed(at: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    at.is_some_and(|at| now >= at)
}

/// Is this a worker whose wasm deadline has passed? No new frame (root, composed child or
/// lifecycle hook) may start then, so the worker returns its response before the parent's kill.
fn worker_deadline_passed() -> bool {
    deadline_passed(WORKER_DEADLINE.get().copied(), std::time::Instant::now())
}

/// A frame's wall in ticks, taken right before it is armed: its own limit, cut down to what the call tree has
/// left (no frame runs past the root's wall; fuel is one pool for the tree, wall is one deadline) and to the
/// worker's overall deadline. `None` when the worker or the tree is already past its deadline, so the frame
/// never starts. Guest and native frames both arm from this, so the two cannot drift.
fn frame_deadline_ticks(ctx: &ExecCtx, tree_deadline: &TreeDeadline, frame_ticks: u64) -> Option<u64> {
    let tree_at = tree_deadline.get();
    if worker_deadline_passed() || tree_at.is_some_and(|at| std::time::Instant::now() >= at) {
        return None;
    }
    let tree_ticks = tree_at.map_or(u64::MAX, |at| {
        let left_ms = at.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
        left_ms.div_ceil(ctx.tick_ms.max(1)).max(1)
    });
    Some(clamp_to_worker_deadline(frame_ticks.min(tree_ticks), ctx.tick_ms))
}

/// The ticks from now to `end`, `None` once it has passed.
fn ticks_until(end: std::time::Instant, tick_ms: u64) -> Option<u64> {
    let left = end.checked_duration_since(std::time::Instant::now()).filter(|d| !d.is_zero())?;
    Some((left.as_millis() as u64).div_ceil(tick_ms.max(1)).max(1))
}

/// A frame's epoch deadline in ticks, cut down to the worker's overall deadline when there is one.
fn clamp_to_worker_deadline(ticks: u64, tick_ms: u64) -> u64 {
    match WORKER_DEADLINE.get() {
        None => ticks,
        Some(at) => {
            let left_ms = at.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
            ticks.min(left_ms.div_ceil(tick_ms.max(1)).max(1))
        }
    }
}

#[cfg(test)]
mod leaves_set_tests {
    use super::leaves_set;
    use crate::store::Attrs;
    use std::collections::HashSet;

    fn names(n: &[&str]) -> HashSet<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn leaves_set_cases() {
        // Tombstone alone leaves nothing set.
        assert!(!leaves_set(&names(&["n"]), &Attrs::new()));
        assert!(!leaves_set(&HashSet::new(), &Attrs::new()));

        // A property left set keeps the path in view.
        let mut a = Attrs::new();
        a.insert("m".into(), serde_json::json!(1));
        assert!(leaves_set(&names(&["n", "m"]), &a));

        // A binary value keeps a cancelled path in view.
        let mut b = Attrs::new();
        for k in super::data::BLOB_REF_KEYS {
            b.insert((*k).to_string(), serde_json::json!("x"));
        }
        let wrote: HashSet<String> =
            super::data::BLOB_REF_KEYS.iter().map(|k| (*k).to_string()).chain(["n".to_string()]).collect();
        assert!(leaves_set(&wrote, &b));
    }
}

#[cfg(test)]
mod worker_deadline_tests {
    use super::deadline_passed;
    use std::time::{Duration, Instant};

    #[test]
    fn a_frame_may_not_start_once_the_worker_deadline_has_passed() {
        let now = Instant::now();
        assert!(!deadline_passed(None, now), "no worker deadline: never passed");
        assert!(!deadline_passed(Some(now + Duration::from_secs(5)), now), "time left: may start");
        assert!(deadline_passed(Some(now), now), "at the deadline: may not start");
        assert!(deadline_passed(Some(now - Duration::from_millis(1)), now), "past it: may not start");
    }
}

/// Load the per-invocation object-data snapshot for a verb granted `object`
/// (ADR-0023): a brief-locked, consistent read of the bound instance + (if a `shared` rule
/// in effect there lives on this definition's path, whichever verb declares it) the
/// `@shared/<def>` attrs, with value inheritance applied. No lock is held across the
/// guest run / a nested compose (deadlock-safe).
/// Shared by the wasm path (`HostState`) and native verbs (`NativeCtx`) so both
/// observe identical data.
///
/// `Err` is a store fault on the bound record or the `@shared/<def>` record (`Unavailable`,
/// 503): the invocation fails before the verb runs rather than seeing an empty object
/// (restact#1011). A never-created object is `Ok` with empty attrs. A `lent` frame is seeded with no
/// inherited value (ADR-0112).
fn try_load_frame_snapshot(
    ctx: &ExecCtx,
    object_path: &str,
    def_path: &str,
    dv: &DeployedVerb,
    principal: &Principal,
    lent: bool,
) -> std::result::Result<ObjData, InvokeError> {
    // Noted before any row is read, so no copy is newer than its number.
    let noted = ctx.registry.declaration_mark();
    let trail = ctx.registry.removal_mark();
    let instance_key = object_path.to_string();
    // The `@shared/<def>` key is read only when a rule in effect stores its value there: the buffered
    // `get`, `set` and `remove` route by the rule, not by what this verb declares (ADR-0220).
    let shared_rules = ctx.registry.rules_if_shared_at(&instance_key, def_path);
    let needs_shared = shared_rules.iter().flatten().any(|r| r.shared_path() == Some(def_path));
    let shared_key = format!("@shared/{def_path}");
    let mut keys = vec![instance_key.clone()];
    if needs_shared {
        keys.push(crate::registry::shared_lock_key(def_path));
    }
    // Each lock stripe once, in the stripe order `with_locks` takes (not key-string order):
    // the stripe mutexes are non-reentrant and two keys can share one, and a different order
    // could deadlock against a concurrent writer holding the other stripe.
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    // None where they would keep no writer out: each record is one atomic read.
    let locks = if ctx.coordinator.snapshot_locks_exclude_writers() {
        ctx.coordinator.lock_set_for(&key_refs)
    } else {
        Vec::new()
    };
    let guards: Vec<_> = locks.iter().map(|l| l.lock_safe()).collect();
    let read_row = || ctx.store.get_attrs(&instance_key).map_err(|e| store_fault(&instance_key, "read", &e));
    let (instance_attrs, shared_attrs) = if !needs_shared {
        (read_row()?, BTreeMap::new())
    } else if guards.is_empty() {
        ctx.read_beside(&instance_key, &shared_key, "", lazy_deadline())?
    } else {
        // The held stripes keep every writer out of both.
        let row = read_row()?;
        #[cfg(test)]
        data::inherit_test_hooks::reached(data::inherit_test_hooks::Point::BetweenRowAndShared, &instance_key, "");
        (row, ctx.store.get_attrs(&shared_key).map_err(|e| store_fault_def_key(&shared_key, "read", &e))?)
    };
    // C1: the stored attrs only; inherited values are kept apart in `inherited`.
    let pending_create = instance_attrs.is_empty();
    // Value inheritance (ADR-0031, ADR-0112 A1): for each property the verb
    // declares that this concrete object lacks locally, and whose rule at the object
    // inherits, keep the nearest ancestor value the caller
    // could read on that ancestor; past the bound, none, and each `get` resolves its
    // own. Defaults are never seeded. Ancestor reads touch DIFFERENT keys; no lock is
    // held across the guest run.
    let mut inherit_checked = HashSet::new();
    // An absent object (no stored data) inherits nothing; `get_value` resolves lazily
    // once the verb's own write makes it exist (restact#539).
    let mut unstored = dv
        .data_properties
        .iter()
        .filter(|p| !(lent || pending_create || p.scope == PropScope::Shared || instance_attrs.contains_key(&p.name)))
        .peekable();
    let rules = match unstored.peek() {
        Some(_) => shared_rules.unwrap_or_else(|| ctx.registry.effective_properties(&instance_key)),
        None => Vec::new(),
    };
    let mut wanted = Vec::new();
    for p in unstored {
        if let Some(rule) = rule_named(&rules, &p.name).filter(|r| r.inherits()) {
            if inherit_checked.insert(p.name.clone()) {
                wanted.push(rule);
            }
        }
    }
    let seeded = ctx.seed_values(&instance_key, &wanted, principal)?;
    drop(guards);
    if seeded.is_none() {
        inherit_checked.clear();
    }
    let mut data = ObjData {
        object_path: instance_key,
        def_path: def_path.to_string(),
        stored_instance: instance_attrs.clone(),
        instance_attrs,
        shared_attrs,
        shared_loaded: needs_shared,
        seen_shared: BTreeMap::new(),
        shared_reads_differ: false,
        wrote_instance: HashSet::new(),
        wrote_shared: HashSet::new(),
        blob_holds: HashMap::new(),
        foreign: BTreeMap::new(),
        pending_create,
        ancestry_checked: None,
        inherited: BTreeMap::new(),
        inherited_bytes: 0,
        inherit_checked,
        deleted: false,
        closed_paths: std::collections::BTreeSet::new(),
        updated: std::collections::BTreeSet::new(),
        noted,
        trail,
        swapped: HashSet::new(),
        compared: Default::default(),
        shared_differs: Default::default(),
        row_asked: false,
    };
    for (name, found) in seeded.into_iter().flatten() {
        // Together within the bound, so each is kept.
        let _ = data.keep_inherited(name, found);
    }
    Ok(data)
}

/// [`try_load_frame_snapshot`] of a frame that runs as its caller.
#[cfg(test)]
fn try_load_object_snapshot(
    ctx: &ExecCtx,
    object_path: &str,
    def_path: &str,
    dv: &DeployedVerb,
    principal: &Principal,
) -> std::result::Result<ObjData, InvokeError> {
    try_load_frame_snapshot(ctx, object_path, def_path, dv, principal, false)
}

/// [`try_load_object_snapshot`] for test fixtures, which seed a store that cannot fault.
#[cfg(test)]
fn load_object_snapshot(
    ctx: &ExecCtx,
    object_path: &str,
    def_path: &str,
    dv: &DeployedVerb,
    principal: &Principal,
) -> ObjData {
    try_load_object_snapshot(ctx, object_path, def_path, dv, principal).expect("snapshot")
}

/// Dispatch a native (host-implemented) verb (ADR-0052). Mirrors the wasm path's
/// envelope — cycle/depth bounds, the object-data snapshot, success-persist — but
/// runs a host Rust closure instead of a wasm component, and consumes no fuel.
#[allow(clippy::too_many_arguments)]
fn invoke_native(
    ctx: &ExecCtx,
    route: &str,
    dv: &DeployedVerb,
    def_path: &str,
    // The caller's already-resolved `resolve_def_route`
    // rendering, never re-spliced here from `split_route(route)`'s verb
    // component.
    route_pattern: &str,
    input: Vec<u8>,
    pool: &Arc<AtomicU64>,
    llm_calls: &Arc<AtomicU32>,
    tree_deadline: &Arc<TreeDeadline>,
    delegation_refusal: &DelegationRefusal,
    call_stack: &Arc<CallStack>,
    principal: &Principal,
    invoker: &Principal,
    actor: &Option<String>,
    write_scope: &Option<Arc<crate::write_scope::TreeWriteScope>>,
    owner_chain: bool,
    invoker_known: bool,
    lent: bool,
    effective: CapSet,
    native_fn: NativeHandler,
    request: Option<Arc<crate::request::RequestContext>>,
    hook_root: bool,
    judge: Option<&Judge<'_>>,
) -> std::result::Result<Vec<u8>, InvokeError> {
    let (object_path, _verb) = split_route(route);
    let is_root;
    // Cycle + depth — identical to the wasm path.
    {
        let stack = call_stack.lock_safe();
        is_root = stack.is_empty();
        if stack.iter().any(|v| v == route) {
            return Err(InvokeError::Composition(format!("cycle detected: '{route}' is already on the call stack")));
        }
        if stack.len() >= MAX_DEPTH {
            return Err(InvokeError::Composition(format!("max composition depth {MAX_DEPTH} exceeded")));
        }
    }
    // A worker past its wasm deadline, or a tree past its own, starts no further frame, native or not.
    if worker_deadline_passed() || tree_deadline.passed() {
        return Err(InvokeError::Timeout);
    }
    // A drained shared pool means an ancestor wasm frame already spent the request's
    // compute budget; a native frame burns none but shouldn't keep working a dead tree.
    if pool.load(Ordering::Acquire) == 0 {
        return Err(InvokeError::BudgetExhausted);
    }
    call_stack.lock_safe().push(route.to_string());
    let held = ctx.hold_events(frame_atomic(ctx, None), effective.event, dv.kind);
    let data = if effective.data {
        match try_load_frame_snapshot(ctx, object_path, def_path, dv, principal, lent) {
            Ok(d) => Some(d),
            Err(e) => {
                call_stack.lock_safe().pop();
                return Err(e);
            }
        }
    } else {
        None
    };
    // A native frame is bounded by the same wall as a guest's, computed the same way; nothing has run yet, so a
    // tree that ran out while the snapshot loaded ends it here.
    let frame_ticks = (dv.limits.wall_clock_ms / ctx.tick_ms).max(1);
    let Some(deadline) = frame_deadline_ticks(ctx, tree_deadline, frame_ticks) else {
        call_stack.lock_safe().pop();
        return Err(InvokeError::Timeout);
    };
    let checked_request = judge.filter(|j| j.asking.is_none()).and_then(|_| request.clone());
    let state = HostState {
        wall: WallGuard::default(),
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        max_memory: dv.limits.memory_bytes,
        tally: LimitTally::default(),
        oom: false,
        ctx: ctx.clone(),
        pool: pool.clone(),
        llm_calls: llm_calls.clone(),
        tree_deadline: tree_deadline.clone(),
        delegation_refusal: delegation_refusal.clone(),
        call_stack: call_stack.clone(),
        allowed_calls: dv.allowed_calls.clone(),
        action_calls: dv.action_calls.clone(),
        call_owners: dv.call_owners.clone(),
        verb: route.to_string(),
        // ADR-0100 D6 fix round (B1/B2): the host-minted deployed pattern,
        // never the caller's concrete route. Native verbs never call
        // `host.log` themselves (no such export on `NativeCtx`), but the
        // field is populated uniformly for parity with the wasm path.
        route_pattern: route_pattern.to_string(),
        kind: dv.kind,
        principal: principal.clone(),
        invoker: invoker.clone(),
        owner: dv.policy.owner.clone(),
        owner_chain,
        lent,
        actor: actor.clone(),
        write_scope: write_scope.clone(),
        invoker_granted: dv.invoker_grant,
        invoker_known,
        effective,
        own: effective,
        fan_out: 0,
        failed_children: Default::default(),
        data,
        request,
        script_heap: frame::script_heap_for(dv.source_sha256.as_deref()),
        page_divisor: frame::page_divisor(&dv.source_media_type),
        http: None,
        property_refusal: None,
        publisher: Default::default(),
        held,
    };
    let mut state = state;
    state.wall.arm(deadline, ctx.tick_ms);
    let mut nctx = native::NativeCtx::new(state, input).with_hook_root(hook_root);
    // The native frame's writes carry its record, exactly like the wasm path's.
    // A store fault at commit stays a typed `Unavailable` (503) rather than a guest-error code, and so does
    // the host's refusal of ADR-0209.
    let mut store_fault: Option<InvokeError> = None;
    let wall = ctx.site_checks.as_ref().map(|_| tree_deadline.enter_frame(dv.limits.wall_clock_ms));
    let ends = |j: &Judge<'_>| judging_ends(tree_deadline, wall.as_ref(), is_root, j.covering.extra());
    // Set when a check was shown a refused commit, which then goes out as shown.
    let mut judged_commit = false;
    let result = crate::delegation::with_request_actor(actor.clone(), || {
        let mut result = native_fn(&mut nctx);
        // A keyless identity read fails the frame even if the handler swallowed the error, and its
        // buffered writes are dropped, as a guest's trap drops them (ADR-0173 D9).
        if nctx.keyless_fault() {
            store_fault = Some(InvokeError::Internal(KEYLESS_MESSAGE.into()));
            return Err(ie("internal", KEYLESS_MESSAGE.into()));
        }
        // So does a refused read of the originator (ADR-0084 rule 6).
        if let Some(refusal) = nctx.invoker_fault() {
            let g = invoke_error_to_ie(refusal);
            store_fault = nctx.invoker_fault();
            return Err(g);
        }
        // After the keyless check, any return past the wall, or after a refused call, is a timeout whatever it
        // holds, and commits nothing (ADR-0052).
        if nctx.wall().refused() || nctx.wall().expired() {
            store_fault = Some(InvokeError::Timeout);
            return Err(ie("timeout", "wall-clock deadline exceeded".into()));
        }
        // A declared property's refusal is the answer whatever the handler returned, and nothing is committed.
        if let Some(refusal) = nctx.property_refusal() {
            mark_request_refusal(nctx.request());
            store_fault = Some(match judge {
                Some(j) => j.raised(refusal.answer(), None, ends(j)),
                None => refusal.answer(),
            });
            return Err(refusal.guest());
        }
        // A native verb is host code: what it refuses with is the host's word, except the codes in
        // `HOST_TRACKED_CODES`; those reach the record only when the host's own machinery raised them.
        if let Err(g) = &result {
            let mut refusal = delegation_refusal.lock_safe();
            // Nor `result-refused` while checks are registered: only their refusal attests it.
            let own_refusal = refusal.journal.is_some() && g.code == crate::site_checks::RESULT_REFUSED_CODE;
            if !own_refusal && !HOST_TRACKED_CODES.contains(&g.code.as_str()) {
                refusal.record(&g.code, &g.message);
            }
        }
        // A plain action's answer is judged here, before its commit; a function commits nothing and is judged below.
        let mut answer_checked = false;
        if let (Some(j), Ok(bytes), VerbKind::Action) = (judge, &result, dv.kind) {
            let media_type = answered_type(checked_request.as_ref(), hook_root, dv);
            match j.action(bytes, media_type.as_deref(), ends(j)) {
                Ok(checked) => answer_checked = checked,
                Err(instead) => store_fault = Some(instead),
            }
        }
        // Persist buffered object-data writes only on success (same as the wasm path); the
        // lifecycle reaction fires under registrant authority inside `persist_object_data_checked`.
        if result.is_ok() && store_fault.is_none() {
            // As on the wasm path: an answer accepted in the extra time commits in it too.
            let _commit_time = judge.filter(|_| answer_checked).map(|j| tree_deadline.extend_commit(ends(j)));
            if let Some(d) = nctx.committed_data() {
                // Every commit refusal reaches the caller, as the wasm path's does: the ancestor
                // guard's and the object-count cap's (`Quota` keeps its code and its detail).
                if let Err(e) =
                    persist_object_data_checked(ctx, d, principal, ctx.atomic_invocation, write_scope.as_deref())
                {
                    // A declared property's refusal answers as it does at the call.
                    if let Some(refusal) = PropertyRefusal::of(&e) {
                        mark_request_refusal(nctx.request());
                        store_fault = Some(match judge {
                            Some(j) => j.raised(refusal.answer(), None, ends(j)),
                            None => refusal.answer(),
                        });
                    }
                    let seen = judge.filter(|_| {
                        PropertyRefusal::of(&e).is_none() && crate::site_checks::judge::shown(&e).is_some()
                    });
                    result = Err(match e {
                        InvokeError::Refused { code, detail } if detail == MOVED_DETAIL => {
                            let g = ie(&code, detail.clone());
                            store_fault = Some(InvokeError::Refused { code, detail });
                            g
                        }
                        InvokeError::Refused { code, detail } => ie(&code, detail),
                        InvokeError::Quota(h) => ie("quota", h.detail()),
                        InvokeError::Forbidden(m) | InvokeError::PropertyForbidden(m) => ie("forbidden", m),
                        InvokeError::PropertyFinal(m) => ie("property-final", m),
                        InvokeError::TooLarge(m) | InvokeError::PropertyTooLarge(m) => ie("object-too-large", m),
                        InvokeError::Busy { detail, retry_after_secs } => {
                            let g = ie("unavailable", detail.clone());
                            store_fault = Some(InvokeError::Busy { detail, retry_after_secs });
                            g
                        }
                        InvokeError::Unavailable(m) => {
                            store_fault = Some(InvokeError::Unavailable(m.clone()));
                            ie("unavailable", m)
                        }
                        InvokeError::Timeout => {
                            store_fault = Some(InvokeError::Timeout);
                            ie("timeout", "the commit ran past its wall-clock deadline".into())
                        }
                        other => {
                            crate::failure::log_host_fault(&other.to_string());
                            ie("trap", crate::failure::HOST_FAULT_DETAIL.to_string())
                        }
                    });
                    // A refused commit is judged here, where it happens, and not again below.
                    if let (Some(j), Err(g)) = (seen, &result) {
                        judged_commit = true;
                        if let Err(instead) = j.error(&g.code, &g.message, ends(j)) {
                            store_fault = Some(instead);
                        }
                    }
                }
            }
        }
        result
    });
    // Every way the handler ended releases the frame's holds here.
    if let Some(d) = nctx.committed_data() {
        call_stack.end_frame(&d.blob_holds);
    }
    if result.is_ok() && store_fault.is_none() {
        ctx.publish_held_events(nctx.take_held());
    }
    call_stack.lock_safe().pop();
    // Map a native verb's `invocation-error` onto the host error the same way the wasm
    // guest's returned error is mapped (`instantiate_and_call`) — so a native verb is
    // indistinguishable from a wasm one at the boundary.
    if let Some(e) = store_fault {
        return Err(e);
    }
    let result = result.map_err(|g| guest_error(g.code, g.message));
    let result = frame_outcome(result, nctx.failed_children(), None);
    let Some(j) = judge else { return result };
    // The host's own words, already judged: the gate below could answer with another detail of the same code.
    if judged_commit {
        return result;
    }
    match gate_guest_codes(result.map_err(rewrite_not_deployed), delegation_refusal) {
        // A function commits nothing, so its answer is judged here.
        Ok(bytes) if dv.kind == VerbKind::Function => {
            let media_type = answered_type(checked_request.as_ref(), hook_root, dv);
            // No preparation covers a native: such a call was refused before it ran.
            j.function(&bytes, media_type.as_deref(), ends(j), Default::default()).map(|()| bytes)
        }
        Err(e) => Err(j.raised(e, None, ends(j))),
        ok => ok,
    }
}

/// The in-process Wasmtime executor: owns the shared execution context (engine,
/// linker, InstancePre cache, registry) and the durable store.
pub struct WasmtimeExecutor {
    ctx: ExecCtx,
    store: Arc<dyn VerbStore>,
}

impl ExecCtx {
    /// See [`WasmtimeExecutor::late_verdicts`].
    fn late_verdicts(
        &self,
        topics: &[String],
        deletion_mark: u64,
        dated: u64,
    ) -> std::collections::HashMap<String, crate::replay_floor::LateVerdict> {
        use crate::replay_floor::{withheld_by_floor, LateVerdict};
        let deleted = self.event_bus.topics_deleted_since(topics, deletion_mark);
        topics
            .iter()
            .map(|t| {
                let v = if deleted.contains(t) {
                    LateVerdict::Deleted
                } else if withheld_by_floor(self.replay_floor_marked(t).map_err(drop), dated) {
                    LateVerdict::Withheld
                } else {
                    LateVerdict::Deliver
                };
                (t.clone(), v)
            })
            .collect()
    }

    /// What a frame starts with to hold its events. One that commits its write set together and can publish dates
    /// itself before it reads anything (ADR-0161 D10): the dispatch value is reserved so no event ever takes it, and
    /// the deletion mark bounds the topics deleted meanwhile. A capturing bus (an isolation worker) leaves the
    /// verdicts to the parent, which dated the run, and notes where the frame's own deletes will start.
    fn hold_events(&self, atomic: bool, may_publish: bool, kind: VerbKind) -> frame::HeldEvents {
        let dated = atomic
            && may_publish
            && kind != VerbKind::Function
            && self.events_enabled
            && !self.event_bus.is_capturing();
        let marks = dated.then(|| frame::FrameMarks {
            deletion: self.event_bus.deletion_mark(),
            s0: self.event_bus.dispatch_mark(),
        });
        frame::HeldEvents { events: Vec::new(), marks, captured: self.event_bus.captured_len() }
    }

    /// Publish what a frame held, in call order, after its commit (ADR-0046, ADR-0161 D10). Each topic gets
    /// ADR-0158's late verdict against the marks the frame took at its start: a deleted topic's events are
    /// dropped, a topic whose authorization changed since is dropped with one sequence-0 `gap`, and the rest
    /// go out. A frame with no marks (a capturing bus, where the parent judges the republish) drops only the events of
    /// a topic deleted since it started, as the verdict above does.
    fn publish_held_events(&self, held: frame::HeldEvents) {
        use crate::replay_floor::LateVerdict;
        let frame::HeldEvents { events, marks, captured } = held;
        if events.is_empty() {
            return;
        }
        // An event held for an object that was not stored is judged again on what is stored now (ADR-0223 D9).
        let events: Vec<_> = events
            .into_iter()
            .filter(|e| e.second_look.as_ref().is_none_or(|who| self.check_publish(&e.topic, who, false).is_ok()))
            .collect();
        let bus = &self.event_bus;
        let Some(marks) = marks else {
            let deleted = bus.captured_deletes(captured);
            for e in events.iter().filter(|e| !deleted.contains(&e.topic)) {
                if e.ephemeral {
                    bus.publish_ephemeral(&e.topic, &e.name, &e.data, None);
                } else {
                    bus.publish_by_verb(&e.topic, &e.name, &e.data);
                }
            }
            return;
        };
        let mut topics: Vec<String> = events.iter().map(|e| e.topic.clone()).collect();
        topics.sort();
        topics.dedup();
        let verdicts = self.late_verdicts(&topics, marks.deletion, marks.s0);
        let mut gapped: HashSet<&str> = HashSet::new();
        for e in &events {
            match verdicts.get(&e.topic) {
                // The deletion check is decided again where the event takes its seq.
                Some(LateVerdict::Deliver) if e.ephemeral => {
                    bus.publish_ephemeral(&e.topic, &e.name, &e.data, Some(marks.deletion));
                }
                Some(LateVerdict::Deliver) => {
                    bus.publish_unless_deleted_since(&e.topic, &e.name, &e.data, marks.deletion);
                }
                Some(LateVerdict::Deleted) => {}
                // Every topic has a verdict; a missing one withholds rather than delivers.
                Some(LateVerdict::Withheld) | None => {
                    // A withheld ephemeral event causes no gap (ADR-0233 D6).
                    if !e.ephemeral && gapped.insert(e.topic.as_str()) {
                        bus.signal_topic_gap(&e.topic);
                    }
                }
            }
        }
    }
}

impl WasmtimeExecutor {
    /// Test-only: warm (released, still resident) pooled memory slots of this executor's engine.
    #[cfg(test)]
    pub fn unused_warm_memories(&self) -> u64 {
        self.ctx.engine.pooling_allocator_metrics().map_or(0, |m| m.unused_warm_memories() as u64)
    }

    /// The shared event bus (ADR-0039), so the HTTP layer can serve SSE from the
    /// same bus this executor's verbs publish to (and the host auto-publishes to).
    pub fn event_bus(&self) -> Arc<crate::events::EventBus> {
        self.ctx.event_bus.clone()
    }

    /// Test seam: run on `bus`; a durable one is otherwise chosen from the environment at construction.
    #[cfg(test)]
    pub(crate) fn set_event_bus(&mut self, bus: Arc<crate::events::EventBus>) {
        self.ctx.event_bus = bus;
    }

    /// Both late-delivery terms for topics whose events were produced no earlier than `dated` (a run's reserved
    /// dispatch value): the deletion term against `deletion_mark` first, so a deleted topic gets no gap, then
    /// the authorization floor (ADR-0158 D7).
    pub(crate) fn late_verdicts(
        &self,
        topics: &[String],
        deletion_mark: u64,
        dated: u64,
    ) -> std::collections::HashMap<String, crate::replay_floor::LateVerdict> {
        self.ctx.late_verdicts(topics, deletion_mark, dated)
    }

    /// Replace a worker's `pending` replay-floor mark on `object_path` with a real one (ADR-0158 D11).
    /// Returns false when a fault left the mark in place.
    pub fn replace_pending_replay_floor(&self, object_path: &str) -> bool {
        self.ctx.replace_pending_replay_floor(object_path)
    }

    /// Test-only seam (mirrors `set_egress_quota_caps` just below): the `ExecCtx` this executor holds,
    /// so `crate::llm`'s own tests can call `crate::llm::complete` against a
    /// REAL executor (deployed connector objects, a real secrets backend,
    /// a real egress config) without going through a full wasm component —
    /// the D7/D4-purity/per-tree-cap gates this seam bypasses are
    /// `wasm_exec.rs`'s OWN, already covered by `llm_seam_tests` above.
    #[cfg(test)]
    pub(crate) fn ctx(&self) -> &ExecCtx {
        &self.ctx
    }

    /// The identity settings the executor runs with, for a worker's wire request (ADR-0173 D8).
    pub(crate) fn identity(&self) -> &crate::identity::IdentityConfig {
        &self.ctx.identity
    }

    /// The backing store — the SAME `Arc` `ExecCtx` holds. `ProcessExecutor` needs
    /// it to announce a reaped worker's writes (`Store::note_foreign_write`,
    /// ADR-0077 item 2): a worker is a separate process writing the same data
    /// dir, so the parent's cached object-index parse must be retired when one exits.
    pub(crate) fn store(&self) -> &Arc<dyn VerbStore> {
        &self.store
    }

    /// The verb registry, for the boot line and the ancestry audit (ADR-0118 D11).
    pub(crate) fn registry(&self) -> &Arc<Registry> {
        &self.ctx.registry
    }

    /// Set whether delegation is live on this node (ADR-0109 D12: the switch is
    /// not off AND the node can sign). `serve()` passes its once-computed value;
    /// `new()` otherwise derives it from the env, which is what a
    /// `RESTACT_ISOLATION=process` worker is handed explicitly by its parent.
    pub fn set_delegation_enabled(&mut self, enabled: bool) {
        self.ctx.delegation_enabled = enabled;
    }

    /// Set the ancestor-creation guard (restact#292); `serve()` passes its once-computed value.
    pub fn set_ancestry_guard(&mut self, g: crate::ancestry_guard::AncestryGuard) {
        self.ctx.ancestry_guard = g;
    }

    /// Set the object-binding mode a verb delete reads (ADR-0030); `serve()` passes its once-resolved value.
    pub fn set_object_binding(&mut self, binding: crate::policy::ObjectBinding) {
        self.ctx.object_binding = binding;
    }

    /// A host without the feature, for the upload gate's tests.
    #[cfg(test)]
    pub(crate) fn set_object_delete_supported(&mut self, on: bool) {
        self.ctx.object_delete_supported = on;
    }

    /// The mode this executor runs with (what a worker is handed).
    pub(crate) fn object_binding(&self) -> crate::policy::ObjectBinding {
        self.ctx.object_binding
    }

    /// The WASI and table caps this executor runs with (what a worker is handed).
    pub(crate) fn wasi_limits(&self) -> crate::wasi_limits::WasiLimits {
        self.ctx.wasi_limits
    }

    /// The guard this executor runs with (what a worker is handed).
    pub(crate) fn ancestry_guard(&self) -> crate::ancestry_guard::AncestryGuard {
        self.ctx.ancestry_guard
    }

    /// Set the compile-only source validation window (ADR-0123); `serve()` passes the
    /// boot-resolved `RESTACT_SOURCE_VALIDATE_WALL_MS`.
    pub fn set_source_validate_wall_ms(&mut self, ms: u64) {
        self.ctx.validate_wall_ms = ms;
    }

    /// Is delegation live on this node (the value the stamp checks read)?
    pub(crate) fn delegation_live(&self) -> bool {
        self.ctx.delegation_enabled
    }

    /// Override the lifecycle-hook firing kill-switch (ADR-0035/0039). Production
    /// derives it from `RESTACT_LIFECYCLE_HOOKS` in `new()` (which also covers the
    /// isolation worker); this test-only seam builds an executor with hooks disabled
    /// without touching process-global env.
    #[cfg(test)]
    pub fn set_hooks_enabled(&mut self, enabled: bool) {
        self.ctx.hooks_enabled = enabled;
    }

    /// Override the event-bus publishing switch (`RESTACT_DISABLE_EVENTS`) without touching
    /// process-global env.
    #[cfg(test)]
    pub fn set_events_enabled(&mut self, enabled: bool) {
        self.ctx.events_enabled = enabled;
    }

    /// Override the default publish list, parsed as `RESTACT_EVENT_PUBLISH_DEFAULT` is, without touching
    /// process-global env.
    #[cfg(test)]
    pub fn set_publish_default(&mut self, text: &str) -> Result<(), String> {
        self.install_publish_default(crate::policy::PublishList::parse_default(text)?);
        Ok(())
    }

    /// The list the server and each worker read at boot (ADR-0223 D5).
    pub(crate) fn install_publish_default(&mut self, list: crate::policy::PublishList) {
        self.ctx.publish_default = std::sync::Arc::new(list);
    }

    /// Override the consistency level (ADR-0046). Production derives it from
    /// `RESTACT_CONSISTENCY` in `new()`; this test-only seam flips the commit
    /// strategy without touching process-global env (which would race parallel
    /// tests).
    #[cfg(test)]
    pub fn set_atomic_invocation(&mut self, on: bool) {
        self.ctx.atomic_invocation = on;
    }

    /// Replaces the coordinator the executor was built with.
    #[cfg(test)]
    pub(crate) fn set_coordinator(&mut self, coordinator: Arc<dyn Coordinator>) {
        self.ctx.coordinator = coordinator;
    }

    /// `RESTACT_MAX_COMPONENT_FUNCTIONS`, applied at boot before any upload is compiled.
    pub fn set_max_component_functions(&mut self, n: usize) {
        self.ctx.max_component_functions = n;
    }

    /// The ceiling this executor compiles and opens under.
    #[cfg(test)]
    pub(crate) fn set_charge_ceiling(&mut self, ceiling: u64) {
        self.ctx.census.ceiling = ceiling;
    }

    /// Make the census decode fail in this executor's in-process compiles.
    #[cfg(test)]
    pub(crate) fn set_census_decode_fault(&mut self, on: bool) {
        self.ctx.census.decode_fault = on;
    }

    /// Loads that began a compile, in this process or a child.
    #[cfg(test)]
    pub(crate) fn compiles_started(&self) -> u64 {
        self.ctx.census.compiles.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Compile deploys in a child (ADR-0164). An executor built directly compiles in-process.
    pub(crate) fn set_compile_mode(&mut self, mode: crate::compile_child::CompileMode) {
        self.ctx.compile_mode = mode;
    }

    /// This worker gets components from its parent over `ask` and opens them under `boot_key` (ADR-0180 D2); from
    /// here it neither reads a blob for a load nor compiles (D5: a compiling path answers `internal`).
    pub(crate) fn set_artifact_channel(&mut self, boot_key: restact_cwasm::CacheKey, ask: Arc<ArtifactAsk>) {
        let fp = restact_cwasm::Fingerprint::of(&self.ctx.engine);
        self.ctx.artifact = Some(Arc::new(ArtifactChannel { boot_key, fp, ask }));
    }

    /// Drops an isolation worker's executor when the process is about to end, all but what is slow to free and is only
    /// memory: a kept reference leaves the registry, the engine with its instance pool and a store that allows it for
    /// the kernel to reclaim. Freeing them takes tens of milliseconds at a large deployment, and the caller waits for
    /// it. Everything else drops as usual, keys, database backends and native handlers included; keep nothing here that
    /// holds a secret or whose `Drop` acts outside this process.
    pub(crate) fn leave_to_process_exit(self) {
        let ctx = &self.ctx;
        ctx.registry.drop_native_verbs();
        std::mem::forget((ctx.registry.clone(), ctx.engine.clone(), ctx.linker.clone(), ctx.pre_cache.clone()));
        if !self.store.must_drop_at_exit() {
            std::mem::forget(self.store.clone());
        }
    }

    /// This is an isolation worker: its loads use the artifact channel or fail `internal`, never a compile here (ADR-0180 D5).
    pub(crate) fn require_artifact_channel(&mut self) {
        self.ctx.artifact_only = true;
    }

    /// An isolation parent stops warming its loaded-component cache with deploys.
    pub(crate) fn set_warm_on_deploy(&mut self, on: bool) {
        self.ctx.warm_on_deploy = on;
    }

    /// The bound of this executor's loaded-component cache, handed to an isolation worker.
    pub(crate) fn loaded_bound(&self) -> u64 {
        self.ctx.pre_cache.lock_safe().bound()
    }

    /// Pin `sha` in the compile cache the way a registered script runner is.
    #[cfg(test)]
    pub(crate) fn pin_runner(&self, sha: &str) {
        self.ctx.pin_runner(sha);
    }

    /// The scheduler this executor's compiles queue in.
    #[cfg(test)]
    pub(crate) fn compile_scheduler(&self) -> Option<Arc<crate::compile_cache::sched::Scheduler>> {
        self.ctx.compile_sched.clone()
    }

    /// How the parent compiles a stored component for a worker's `artifact` query (ADR-0180): `None` unless
    /// there is both a compile child and a disk cache, since the accessor re-tags cache entries.
    pub(crate) fn artifact_compiler(&self) -> Option<crate::compile_cache::lazy::LazyCompiler> {
        self.ctx.compile_cache.as_ref()?;
        self.ctx.lazy_compiler()
    }

    /// A refusal for a component's compiled charge that this executor already holds, so an ask for it spawns
    /// no compile child (ADR-0168).
    pub(crate) fn remembered_charge(&self, sha: &str) -> Option<crate::compile_cache::lazy::LazyFailure> {
        let t = self.ctx.census_tuple(&digest_of_hex(sha)?);
        let detail = self.ctx.compile_negative.lock_safe().get(t, std::time::Instant::now())?;
        Some(crate::compile_cache::lazy::LazyFailure::charged(detail))
    }

    /// Remember a charge refusal for `sha`, as an in-process load of it would.
    pub(crate) fn remember_charge(&self, sha: &str, f: &crate::compile_cache::lazy::LazyFailure) {
        if let Some(d) = digest_of_hex(sha) {
            let t = self.ctx.census_tuple(&d);
            self.ctx.compile_negative.lock_safe().record_with(t, f.class, f.detail.clone(), std::time::Instant::now());
        }
    }

    /// The slots and queues a deploy's compile child waits for (ADR-0164 D4).
    pub(crate) fn set_compile_scheduler(&mut self, sched: Arc<crate::compile_cache::sched::Scheduler>) {
        self.ctx.compile_sched = Some(sched);
    }
    /// The CPU seconds and pool slots of this host's compile child. An isolating parent has one, and compiles
    /// with it for the workers it serves (ADR-0180).
    pub(crate) fn compile_limits(&self) -> Option<(u32, usize)> {
        let crate::compile_child::CompileMode::Child(cfg) = &self.ctx.compile_mode else { return None };
        let slots = self.ctx.compile_sched.as_ref()?.slots();
        let (_, cpu, _) = cfg.limits();
        Some((cpu, slots))
    }

    /// How a deploy of a component upload compiles outside the wasm permit; `None` compiles in place.
    pub(crate) fn deploy_compiler(&self) -> Option<crate::compile_cache::DeployCompiler> {
        let crate::compile_child::CompileMode::Child(cfg) = &self.ctx.compile_mode else { return None };
        let sched = self.ctx.compile_sched.clone()?;
        let c = crate::compile_cache::DeployCompiler::new(
            cfg.clone().count_limit(Some(self.ctx.max_component_functions)),
            self.ctx.engine.clone(),
            self.ctx.compile_cache.clone(),
            sched,
            self.ctx.compile_negative.clone(),
            self.ctx.census.clone(),
        );
        #[cfg(test)]
        let c = c.with_seams(Some(self.ctx.seams.clone()));
        Some(c)
    }

    #[cfg(test)]
    pub(crate) fn set_compile_stage_gate(
        &mut self,
        stage: crate::compile_cache::GateStage,
        gate: Arc<crate::compile_cache::StageGate>,
    ) {
        self.ctx.seams.set_gate(stage, gate);
    }

    #[cfg(test)]
    pub(crate) fn set_compile_hit_pause(&mut self, pause: Arc<crate::compile_cache::HitPause>) {
        self.ctx.seams.set_gate(crate::compile_cache::GateStage::HitOpen, pause);
    }

    #[cfg(test)]
    pub(crate) fn set_compile_panic_after_spawn(
        &mut self,
        flag: Arc<std::sync::atomic::AtomicBool>,
        started: crate::compile_child::StartCheck,
    ) {
        self.ctx.seams.set_panic_after_spawn(flag, started);
    }

    #[cfg(test)]
    pub(crate) fn set_compile_spawn_errno(&mut self, errno: i32) {
        self.ctx.seams.set_spawn_errno(errno);
    }

    /// [`Self::set_quotas`] over an explicit ledger backend.
    #[cfg(test)]
    pub(crate) fn set_quotas_with_backend(
        &mut self,
        max_fuel: Option<u64>,
        backend: Arc<dyn crate::quota::QuotaStore>,
    ) {
        self.ctx.quotas = Arc::new(crate::quota::Quotas::for_test_with_backend(max_fuel, backend));
    }

    /// The consistency level the executor was set to; a test-spawned worker is handed it, since its
    /// inherited environment is scrubbed.
    #[cfg(test)]
    pub fn atomic_invocation(&self) -> bool {
        self.ctx.atomic_invocation
    }

    /// The per-owner deployed-verb cap (`RESTACT_QUOTA_VERBS`, restactd#988); `None` is no cap.
    pub fn set_verb_cap(&mut self, cap: Option<u64>) {
        self.ctx.verb_cap = cap;
    }

    /// Whether a write at `route` would CREATE a stored record for `owner` past the cap
    /// (`RESTACT_QUOTA_VERBS`). Always `Ok` with no cap. Decided from the stored record, not the
    /// registry (which holds natives and can lag on PostgreSQL). A soft cap: the count is read, not
    /// reserved, so concurrent creates by one owner can overshoot by their own number. A store
    /// error is reported, never read as "under the cap".
    pub fn verb_creation_gate(&self, route: &str, owner: &str) -> Result<(), crate::quota::VerbCapRefusal> {
        use crate::quota::VerbCapRefusal as R;
        let Some(cap) = self.ctx.verb_cap else { return Ok(()) };
        match self.store.deployment(&crate::registry::canonical_route(route)) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(e) => return Err(R::Store(e.to_string())),
        }
        let all = self.store.deployments_where(&|_| true).map_err(|e| R::Store(e.to_string()))?;
        if all.iter().filter(|r| r.owner == owner).count() as u64 >= cap {
            return Err(R::AtCap);
        }
        Ok(())
    }

    /// Override prefix-policy inheritance (ADR-0062). Production derives it from
    /// `RESTACT_POLICY_INHERITANCE` in `new()`; this test-only seam flips the
    /// resolver without touching process-global env (which would race parallel
    /// tests). Also used by the in-crate HTTP tests via `AppState`.
    #[cfg(test)]
    pub fn set_policy_inheritance(&mut self, on: bool) {
        self.ctx.policy_inheritance = on;
    }

    /// Override the governed-creation gate (ADR-0085). Production derives it from
    /// `RESTACT_GOVERNED_CREATION` in `new()`; this test-only seam flips the gate
    /// without touching process-global env (which would race parallel tests).
    /// Also used by the in-crate HTTP tests via `AppState`.
    #[cfg(test)]
    pub fn set_governed_creation(&mut self, on: bool) {
        self.ctx.governed_creation = on;
    }

    /// Test seam for `RESTACT_CREATION_ALLOW`, without process-global env.
    #[cfg(test)]
    pub(crate) fn set_creation_allow(&mut self, list: Option<Vec<crate::policy::Subject>>) {
        self.ctx.creation_allow = list;
    }

    /// Test seam for `RESTACT_TRUSTED_AUTHORS`, without process-global env.
    #[cfg(test)]
    pub(crate) fn set_trusted_authors(&mut self, list: Option<crate::policy::TrustedAuthors>) {
        self.ctx.trusted_authors = list;
    }

    /// Override the per-tenant fuel/calls quota caps (ADR-0089's deploy-metering
    /// tests need a tiny, deterministic cap). Production derives quotas from
    /// `RESTACT_QUOTA_FUEL`/`RESTACT_QUOTA_CALLS` in `new()`; this test-only seam
    /// replaces the ledger with an explicit one (a fresh, empty tally) without
    /// touching process-global env — which would race every OTHER test's `new()`
    /// call under `cargo test`'s default parallelism (see `set_policy_inheritance`
    /// above for the same hazard on a different knob).
    #[cfg(test)]
    pub fn set_quotas(&mut self, max_fuel: Option<u64>, max_calls: Option<u64>) {
        self.ctx.quotas = Arc::new(crate::quota::Quotas::for_test(max_fuel, max_calls));
    }

    /// Test seam: ADR-0094 D6's three egress caps, without process-global env.
    #[cfg(test)]
    pub(crate) fn set_egress_quota_caps(&mut self, calls: Option<u64>, bytes: Option<u64>, wall_ms: Option<u64>) {
        let mut q = crate::quota::Quotas::for_test(None, None);
        q.set_egress_caps(calls, bytes, wall_ms);
        self.ctx.quotas = Arc::new(q);
    }

    /// Test seam: set the ADR-0094 connector prefix without touching the
    /// process environment (which would race a parallel test). Production derives it from
    /// `RESTACT_EGRESS_ALLOW` + `RESTACT_EGRESS_CONNECTOR_PREFIX` in `new()`.
    #[cfg(test)]
    pub(crate) fn set_egress_connector_prefix(&mut self, prefix: Option<String>) {
        self.ctx.egress_connector_prefix = prefix;
    }

    /// Wire the boot-verified secrets backend into the engine (ADR-0087 D3/D4),
    /// AFTER the executor already exists — `serve()` opens the backend once the
    /// executor is built (mirroring the other post-construction setters above,
    /// which flip fields tests need without an env round-trip). Never called for
    /// a worker's own executor: a worker never serves the HTTP data plane
    /// (`build_worker_executor` leaves this unset, so `secrets_backend` stays
    /// `None` there; `/secrets` is served by the parent alone).
    pub fn set_secrets_backend(&mut self, backend: Arc<dyn crate::secrets::SecretsBackend>) {
        self.ctx.secrets_backend = Some(backend);
    }

    /// Wire the embedder's secret lookup into the engine, for `llm` connectors. Never called for a worker.
    pub(crate) fn set_secret_lookup(&mut self, lookup: Arc<dyn crate::secret_lookup::SecretLookup>) {
        self.ctx.secret_lookup = Some(lookup);
    }

    /// Wire the boot-verified mediated-egress config into the engine (ADR-0095,
    /// AFTER the executor already exists — mirrors
    /// [`set_secrets_backend`](Self::set_secrets_backend) exactly, including
    /// its worker caveat: never called for a worker's own executor, and moot
    /// there anyway since `llm.complete` refuses under a worker (D7) before
    /// this field would ever be read.
    pub fn set_egress_config(&mut self, cfg: Arc<crate::egress::EgressConfig>) {
        self.ctx.egress = Some(cfg);
    }

    /// See [`crate::executors::Executor::reset`] — the operator clean-reset
    /// (ADR-0047). Order: registry, execution caches, store, then event rings, which a failed wipe clears only when it
    /// removed the objects. From the registry clear until the rings are cleared every request but the exempt ones
    /// gets `503 unavailable` with `Retry-After: 1`. The loaded-component cache drops every unpinned entry and ghost
    /// but keeps the pinned runners; two caches deliberately SURVIVE: `runner_imports` (keyed by
    /// content hash of immutable bytes, so it can never serve wrong code, and it keeps the runners warm)
    /// and `locks` (an in-flight
    /// frame holds an `Arc<Mutex>` cloned out of that map; clearing it would
    /// mint a second mutex for the same key and break write serialization).
    pub fn reset(&self) -> std::result::Result<(), InvokeError> {
        // No reconcile may read the store between the registry clear and the wipe: it would
        // re-add the verbs the wipe is about to remove. (`refresh_held` takes no reconcile lock; every
        // caller holds a wasm permit or a reset gate share, both held by the reset here, except the
        // seeder, which runs at boot or inside the reset's own reseed.)
        let (reconcile, floor) = self.ctx.registry.begin_reconcile();
        // Reads that judge stored objects are refused until registry and store match again (ADR-0047).
        let rebuild = self.ctx.registry.rebuild(&reconcile);
        self.ctx.registry.clear();
        let released = self.ctx.pre_cache.lock_safe().reset();
        drop(released);
        self.ctx.quotas.reset();
        self.ctx.script_runners.lock_safe().clear();
        self.ctx.source_cache.lock_safe().clear();
        let secret_values = self.secret_values_for_reset();
        if let Err(e) = self.store.wipe_all() {
            // The store may still hold records, and an empty registry applies none of their declarations
            // (ADR-0016): rebuild what is left while the reconcile guard is held.
            self.reindex_after_failed_wipe(floor);
            // Events of removed objects go with them, before the refusal lifts.
            if crate::store::objects_are_gone(&e) {
                self.ctx.event_bus.reset();
            }
            rebuild.settle();
            return Err(InvokeError::Trap(format!("store wipe failed: {e}")));
        }
        // The store and the registry are both empty now, so they agree again.
        self.ctx.registry.set_list_unread(false);
        // Before the refusal lifts, so no subscribe is admitted while the old rings are there.
        self.ctx.event_bus.reset();
        rebuild.settle();
        self.purge_after_reset(&secret_values);
        Ok(())
    }

    /// What the wipe is about to forget: the values its secrets have in the backend. Best effort, since a value that no
    /// record names can never be used (ADR-0087).
    fn secret_values_for_reset(&self) -> Vec<(String, String)> {
        if self.ctx.secrets_backend.is_none() {
            return Vec::new();
        }
        self.ctx.secret_values().unwrap_or_else(|_| {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "secrets backend: the reset could not list the secrets, so their values stay in the backend"
            );
            Vec::new()
        })
    }

    fn purge_after_reset(&self, values: &[(String, String)]) {
        let Some(backend) = self.ctx.secrets_backend.as_ref().filter(|_| !values.is_empty()) else { return };
        if let Err(e) = backend.purge(values) {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_SECRETS,
                "secrets backend: the reset left values behind ({:?})",
                e.kind()
            );
        }
    }

    /// Durable checkpoint (ADR-0048): snapshot the backing store to `dest`.
    /// Pure store copy — no executor caches are touched (they are all
    /// rebuildable from the store), so a checkpoint never disturbs running work.
    pub fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.store.checkpoint(dest)
    }
}

impl WasmtimeExecutor {
    /// Invoke a deployed verb as a request root. Resolves the verb (ancestor
    /// walk), enforces the function/action taxonomy against the request method
    /// (`required`), establishes the shared budget (from the verb's fuel limit)
    /// and an empty call stack, then runs it.
    pub fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, InvokeError> {
        self.invoke_entered(route, required, principal, input, None)
    }

    /// `invoke` for an HTTP request root (ADR-0161 D8): the same path with the entry as the root
    /// frame's request and its cost account as the quota key, then the outcome extracted.
    #[allow(dead_code)] // consumed through the trait by the HTTP edge (ADR-0161 D8)
    pub(crate) fn invoke_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> std::result::Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        // The content-type channel is the request context; make one when the caller has none.
        let (ctx, own) = match crate::request::current() {
            Some(c) => (c, false),
            None => (Arc::new(entry.request_context(Vec::new())), true),
        };
        let run = || self.invoke_entered(route, required, principal, input, Some(&entry));
        let body = if own { crate::request::with_request(ctx.clone(), run) } else { run() }?;
        let (status, headers) = ctx.http_response().unwrap_or((200, Vec::new()));
        Ok(crate::http_verb::frame::HttpOutcome { status, headers, content_type: ctx.response_content_type(), body })
    }

    fn invoke_entered(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: Option<&crate::http_verb::frame::HttpEntry>,
    ) -> std::result::Result<Vec<u8>, InvokeError> {
        if let Some(e) = self.restore_refusal() {
            return Err(e);
        }
        let tenant =
            entry.map_or_else(|| CostAccount::principal(principal.label()), |e| e.cost_account(principal.label()));
        let (object_path, verb) = split_route(route);
        // `resolve_def_route` (not `resolve`): the DEFINITION path is what the
        // `restact.invoke` span below records as `restact.verb.route`
        // (ADR-0100 D4) — the deployed PATTERN, never the caller's concrete
        // `route`, rendered from the registry entry's own verb field, never
        // re-spliced from the local `verb` token.
        let resolved = resolve_route_def(&self.ctx.registry, object_path, verb)?;
        let (dv, route_pattern) = (resolved.0.clone(), resolved.2.clone());
        // ADR-0100 D4: the "verb arm" `restact.policy` span — the
        // request-root execute-policy decision, D4's tree parent of the root
        // `restact.invoke` below. This is an OBSERVABILITY pre-check: the
        // real enforcement still runs inside `invoke_core`/`run_tree` at
        // EVERY hop (composed sub-invocations included), so this duplicates
        // that one check ONLY at the root — a side-effect-free
        // re-evaluation of the same `dv`/`principal` that shares the request's
        // `readers:` answers with the real check. Entered only long enough for
        // `invoke_span` below to pick it up as parent; the actual `Err` (if
        // denied) still comes from `invoke_core`, so `restact.invoke.outcome`
        // is unaffected.
        let policy_span = crate::telemetry::facade::policy_span();
        // One label for the span AND the duration metric, so a test of the span
        // pins the metric's value too.
        let caller_kind = crate::telemetry::facade::caller_kind_in_request(principal);
        let mut may_execute = false;
        let span = {
            let _policy_entered = policy_span.enter();
            let readers_resolver = crate::request::RequestScopedReaders(&self.ctx);
            if dv.policy.allows(Action::Execute, principal, &readers_resolver).admits() {
                may_execute = true;
                crate::telemetry::facade::record_policy_allow(&policy_span);
            } else {
                crate::telemetry::facade::record_policy_deny(
                    &policy_span,
                    crate::telemetry::facade::PolicyDenyReason::Policy,
                );
            }
            // ADR-0100 D4: the `restact.invoke` span at the `Executor::invoke`
            // seam — the request root, depth 0. Every early return below
            // records an outcome on it before leaving.
            crate::telemetry::facade::invoke_span(
                &route_pattern,
                dv.kind.as_str(),
                crate::telemetry::facade::verb_tier(&dv.source_media_type),
                0,
                caller_kind,
            )
        };
        let _entered = span.enter();
        let metric_start = std::time::Instant::now();
        let verb_kind = dv.kind.as_str();
        let verb_tier = crate::telemetry::facade::verb_tier(&dv.source_media_type);
        let record_outcome = |result: &std::result::Result<Vec<u8>, InvokeError>| {
            let outcome = crate::telemetry::facade::invoke_outcome(result);
            crate::telemetry::facade::record_invoke_outcome(&span, outcome);
            crate::telemetry::facade::record_invoke_duration_metric(
                &route_pattern,
                verb_kind,
                verb_tier,
                outcome,
                caller_kind,
                metric_start.elapsed().as_secs_f64(),
            );
        };
        if let Some(req) = required {
            if dv.kind != req {
                let result = Err(InvokeError::MethodMismatch(dv.kind));
                record_outcome(&result);
                return result;
            }
        }
        // Per-tenant quota: fail-closed BEFORE dispatch (C-3).
        if let Some(mut hit) = self.ctx.quotas.exceeded_account(&tenant) {
            hit.pre_run = true;
            let result = Err(InvokeError::Quota(hit));
            record_outcome(&result);
            return result;
        }
        // The declared header fields are selected only for a caller the verb's execute policy admits, so a
        // refusal never tells another caller what a verb declares (ADR-0161 D12). The raw map goes no further.
        let extracted;
        let entry = match (entry, dv.http.as_ref()) {
            (Some(e), Some(decl)) if may_execute => match e.extracted(decl, dv.kind) {
                Ok(x) => {
                    extracted = x;
                    Some(&extracted)
                }
                Err(r) => {
                    let result = Err(r);
                    record_outcome(&result);
                    return result;
                }
            },
            (e, _) => e,
        };
        // Authorization (execute) is enforced uniformly in invoke_core, so it
        // also covers every composed sub-invocation against this caller. The
        // root starts with the full capability grant; attenuation narrows it
        // down the tree (E-3).
        #[cfg(test)]
        crate::tests::hook_definition_tests::after_kind_check();
        // The response's media type is the RAN definition's, never a later lookup's.
        if let Some(r) = crate::request::current() {
            r.record_ran_produces(dv.effective_produces());
        }
        let (result, consumed) = run_tree(
            &self.ctx,
            route,
            dv.limits.fuel,
            input,
            principal,
            crate::delegation::invoke_actor(),
            crate::write_scope::invoke_write_scope(),
            resolved,
            entry,
            true,
            tree_origin(),
        );
        // Debit the whole tree's compute against the caller's tenant.
        self.ctx.quotas.debit_account(&tenant, consumed);
        // ADR-0100 D6: flush any guest-log drops accrued anywhere in the
        // pending map, batched as (at most) two markers per (tenant, route,
        // reason) rather than one per dropped line — see `guest_log.rs`'s
        // module doc. `flush_drops` takes no tenant argument (fix round 3,
        // Minor B9) — it is not scoped to this tree's own `tenant`, only
        // triggered by this request root having finished running.
        self.ctx.guest_log_limiter.flush_drops();
        record_outcome(&result);
        crate::telemetry::facade::record_invoke_fuel(&span, consumed);
        crate::telemetry::facade::record_invoke_fuel_metric(&route_pattern, verb_kind, consumed);
        result
    }

    /// Like [`invoke`](Self::invoke), but returns `(result, fuel_consumed, produces)` and
    /// does NOT touch quota. The process-isolation worker uses this to run the
    /// tree and report consumption back to the parent, which owns the quota
    /// ledger (the worker's own quota state is fresh and meaningless). Resolution
    /// and the method/kind check still apply; on an early error consumption is 0.
    /// `produces` is the effective `produces` of the definition that ran, or `None`
    /// when it has none or nothing ran; the worker sends it back to the parent.
    pub fn invoke_metered(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> (std::result::Result<Vec<u8>, InvokeError>, u64, Option<String>) {
        self.invoke_metered_entered(route, required, principal, input, None)
    }

    /// [`invoke_metered`](Self::invoke_metered) for an HTTP entry (ADR-0161 D10): the root frame sees the
    /// entry's request, and the response its frame assembled comes back for the parent to check again.
    pub fn invoke_metered_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: &crate::http_verb::frame::HttpEntry,
        redirect_origins: Vec<String>,
    ) -> (std::result::Result<Vec<u8>, InvokeError>, u64, Option<String>, Option<crate::process_exec::WireHttp>) {
        let outer = crate::request::current();
        let mut ctx =
            crate::request::RequestContext::new(entry.method(), Vec::new()).with_redirect_origins(redirect_origins);
        ctx.operator_unchosen = outer.as_ref().is_some_and(|o| o.operator_unchosen);
        let ctx = Arc::new(ctx);
        let (result, fuel, produces) = crate::request::with_request(ctx.clone(), || {
            self.invoke_metered_entered(route, required, principal, input, Some(entry))
        });
        // with_request clears rather than restores, so the mark the commit set here is carried to the context
        // the worker reports from (ADR-0161 D21).
        if let Some(o) = outer {
            if let Some(m) = ctx.measured_fuel.get() {
                let _ = o.measured_fuel.set(m.clone());
            }
            if ctx.unknown_outcome() {
                o.mark_unknown_outcome();
            }
            if ctx.property_refused() {
                o.mark_property_refusal();
            }
            if let Some((route, fault)) = ctx.store_fault() {
                o.mark_store_fault(&route, fault);
            }
        }
        let http = ctx.http_response().map(|(status, headers)| crate::process_exec::WireHttp {
            status,
            headers,
            content_type: ctx.response_content_type(),
            location: ctx.location_text(),
        });
        (result, fuel, produces, http)
    }

    fn invoke_metered_entered(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
        entry: Option<&crate::http_verb::frame::HttpEntry>,
    ) -> (std::result::Result<Vec<u8>, InvokeError>, u64, Option<String>) {
        if let Some(e) = self.restore_refusal() {
            return (Err(e), 0, None);
        }
        let (object_path, verb) = split_route(route);
        let resolved = match resolve_route_def(&self.ctx.registry, object_path, verb) {
            Ok(r) => r,
            Err(e) => return (Err(e), 0, None),
        };
        let dv = resolved.0.clone();
        if let Some(req) = required {
            if dv.kind != req {
                return (Err(InvokeError::MethodMismatch(dv.kind)), 0, None);
            }
        }
        #[cfg(test)]
        crate::tests::hook_definition_tests::after_kind_check();
        let result = run_tree(
            &self.ctx,
            route,
            dv.limits.fuel,
            input,
            principal,
            crate::delegation::invoke_actor(),
            crate::write_scope::invoke_write_scope(),
            resolved,
            entry,
            true,
            tree_origin(),
        );
        // ADR-0100 D6: mirrors `invoke` above — this executor's OWN limiter
        // state (fresh in a process-isolation worker's own `ExecCtx`, per the
        // ADR's residual (d)).
        self.ctx.guest_log_limiter.flush_drops();
        (result.0, result.1, dv.effective_produces())
    }
}

/// Establish the shared compute budget (from the root verb's fuel limit) and an
/// empty call stack, run the verb tree as a request root, and return the result
/// plus the total fuel the whole tree consumed.
#[allow(clippy::too_many_arguments)]
fn run_tree(
    ctx: &ExecCtx,
    route: &str,
    budget: u64,
    input: Vec<u8>,
    principal: &Principal,
    // ADR-0109 D6 a: the delegation actor of this tree's root frame, or `None`.
    actor: Option<String>,
    // ADR-0187: the request's write scope, or `None` (a hook, a firing, an unscoped request). Bound to the root principal here.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    // The definition the caller resolved and checked (kind, fuel, authority): the run never re-resolves.
    resolved: (Arc<DeployedVerb>, String, String),
    entry: Option<&crate::http_verb::frame::HttpEntry>,
    // Whether a trapped frame's forfeit is also sent to the isolation parent: only the request's own tree, since a
    // hook tree is billed to its registrant and its forfeit is not the caller's.
    report_forfeits: bool,
    origin: TreeOrigin,
) -> (std::result::Result<Vec<u8>, InvokeError>, u64) {
    let pool = Arc::new(AtomicU64::new(budget));
    // Every load of this tree, composed callees and the hooks its writes fire included, is the root caller's.
    let _load_key = LoadKeyScope::enter(load_key_of(principal));
    // One set of refused names for the whole tree; a hook's tree inherits it (ADR-0225 D6).
    let _list = crate::refused_subjects::hold(crate::refused_subjects::of_tree());
    // The bytes this tree publishes are totalled from zero; a hook tree fired inside an invocation shares that invocation's total.
    let _event_scope = crate::events::InvocationEventScope::enter();
    // D3 (ADR-0095): minted ONCE per tree, at zero — see `HostState::llm_calls`.
    let llm_calls = Arc::new(AtomicU32::new(0));
    let cap = CURRENT_DEADLINE.with(|c| c.borrow().as_ref().and_then(|d| d.handed_down()));
    // A tree inside a frame (a lifecycle hook) keeps that frame's end for its checks.
    let frames_end = ctx
        .site_checks
        .as_ref()
        .and_then(|_| CURRENT_DEADLINE.with(|c| c.borrow().as_ref().and_then(|d| d.frames_end())));
    let tree_deadline = Arc::new(TreeDeadline {
        cap,
        frames_end: Mutex::new(frames_end),
        ..TreeDeadline::new(std::time::Duration::from_millis(resolved.0.limits.wall_clock_ms))
    });
    let _deadline_scope = DeadlineScope::enter(&tree_deadline);
    let delegation_refusal: DelegationRefusal = Arc::new(Mutex::new(TreeRefusals::new(ctx.site_checks.is_some())));
    let _tree_scope = TreeScope::enter(&delegation_refusal);
    // A hook counts against the ledgers of the tree that fired it; the rest of its stack is its own.
    let fired_by = (origin == TreeOrigin::Hook).then(|| CURRENT_LEDGER.with(|c| c.borrow().clone())).flatten();
    let call_stack = Arc::new(
        CallStack { delegated_definitions: actor.is_some().then(Default::default), ..CallStack::new() }
            .sharing(fired_by)
            .in_hook((origin == TreeOrigin::Hook).then(|| route.trim_start_matches('/').to_string()))
            .billed_to(entry.and_then(|e| e.account().cloned()))
            .sent_by(entry.and_then(|e| e.sender().cloned()))
            .reporting_forfeits(report_forfeits),
    );
    let capped = ctx.store.object_cap().is_some() || ctx.store.storage_cap().is_some();
    let _ledger_scope = capped.then(|| LedgerScope::enter(&call_stack));
    // Every blob this tree wrote through and did not commit is reclaimed when the tree ends, however it ends.
    let _pins = PinRelease { store: ctx.store.clone(), stack: call_stack.clone() };
    // The request root has no calling frame — `None` caller kind, full capability
    // ceiling. Its own method↔kind match is enforced at the HTTP edge
    // (`invoke`/`invoke_metered`).
    //
    // The frame originator (ADR-0084) starts as THIS tree's own root principal:
    // for an ordinary HTTP request that's the real runs-as-caller principal; for
    // a server-initiated tree (a lifecycle hook, schedule, or subscription
    // firing) the caller here is already the synthesized registrant (rule 3) —
    // either way, `invoker` and `principal` are the SAME value at the root, and
    // `invoke_core` never re-derives `invoker` from anything but this call.
    let root = CallerCtx {
        caps: CapSet::all(),
        kind: None,
        edge: None,
        under_http: false,
        owner_chain: false,
        invoker_known: true,
        // A firing lends its registrant's authority to its target and everything below (ADR-0196 D1).
        lent: origin == TreeOrigin::Firing && !principal.is_anonymous(),
        hook_root: origin == TreeOrigin::Hook,
        pinned_owner: if origin == TreeOrigin::Firing { crate::delegation::firing_target_owner() } else { None },
    };
    let write_scope = write_scope.map(|s| Arc::new(crate::write_scope::TreeWriteScope::new(s, principal)));
    let result = invoke_core_resolved(
        ctx,
        route,
        input,
        &pool,
        &llm_calls,
        &tree_deadline,
        &delegation_refusal,
        &call_stack,
        principal,
        principal,
        &actor,
        &write_scope,
        root,
        resolved,
        entry,
    )
    .map_err(rewrite_not_deployed);
    let result = gate_guest_codes(result, &delegation_refusal);
    // The figure every debit and metric reads: what the pool measured plus what trapped frames left unmeasured.
    let consumed = budget
        .saturating_sub(pool.load(Ordering::Relaxed))
        .saturating_add(call_stack.forfeited.load(Ordering::Acquire));
    if origin == TreeOrigin::Request
        && result.is_ok()
        && !principal.is_anonymous()
        && !call_stack.withhold_fuel.load(Ordering::Relaxed)
    {
        if let Some(ctx) = crate::request::current() {
            use crate::request::FuelAudience;
            let audience = if call_stack.foreign_owner.load(Ordering::Relaxed) {
                FuelAudience::OperatorOnly
            } else if let Some(definitions) = &call_stack.delegated_definitions {
                FuelAudience::Delegated(std::mem::take(&mut definitions.lock_safe().routes))
            } else {
                FuelAudience::Owner
            };
            let _ = ctx.measured_fuel.set(crate::request::MeasuredFuel { units: consumed, audience });
        }
    }
    (result, consumed)
}

/// What every frame of one invocation tree shares besides its fuel: the verb ids on the call stack
/// (cycle and depth checks) and the tree's blob pin (#722). Composed children share their root's tree;
/// a lifecycle hook is its own tree, linked to the tree that fired it for the object-count and byte ledgers.
pub(crate) struct CallStack {
    frames: Mutex<Vec<String>>,
    /// The pin every `set-bytes` of the tree takes.
    pin: crate::store::BlobPin,
    /// Set before the tree's first pin is taken, so a tree that never wrote bytes skips the release
    /// (a store round trip on PostgreSQL).
    pinned: std::sync::atomic::AtomicBool,
    /// The tree's in-flight binary bytes, for the advisory storage check (ADR-0152 D3).
    inflight: Mutex<InflightBytes>,
    /// The advisory object-count ledger (ADR-0129 D4), shared with the hook trees this tree's writes fire.
    pending: CountLedger,
    /// The tree whose write fired this one; only a hook tree has it.
    fired_by: Option<Arc<CallStack>>,
    /// Who pays the tree's fuel, calls, egress and guest log (ADR-0161 D20); `None` is the root caller.
    account: Option<CostAccount>,
    /// Who sent the webhook delivery the tree runs for. Only checks see it: the tree runs as anonymous (ADR-0221 D5).
    sender: Option<Arc<Principal>>,
    /// The hook a lifecycle tree runs, which an isolation worker names to the parent that knows its registrant.
    hook_route: Option<String>,
    /// The fuel the tree's trapped frames left unmeasured: refunded to the shared pool, charged to the quota.
    forfeited: std::sync::atomic::AtomicU64,
    delegated_definitions: Option<Mutex<MeasuredDefinitions>>,
    foreign_owner: std::sync::atomic::AtomicBool,
    withhold_fuel: std::sync::atomic::AtomicBool,
    /// Whether each forfeit is also sent to the isolation parent, which charges them if it kills the worker
    /// before the reply that carries the sum. Outside a worker the send is a no-op.
    report_forfeits: bool,
}

/// Per tree, never touching the store. `through` is every byte the tree pinned that is not the committed
/// blob of its path (staged, superseded or discarded: all stay pinned until the tree ends); `credit` is the
/// committed charge its live stagings replace, booked per path in `paths`; `committed` is the blobs the tree
/// itself landed, which `held` already counts; `rows` is what the row at a path costs its owner, as first
/// staged over or as the last write left it.
#[derive(Default)]
struct InflightBytes {
    through: HashMap<String, u64>,
    credit: HashMap<String, u64>,
    paths: HashMap<String, StagedPath>,
    committed: HashMap<String, (String, u64)>,
    rows: HashMap<String, RowCharge>,
}

/// A path the tree's frames stage: the owner and charge its credit is booked at, once however many frames
/// compose over it, and each staging frame's length, innermost last (`None`: landed).
struct StagedPath {
    owner: String,
    base: u64,
    frames: Vec<Option<u64>>,
}

/// A row's owner and what its binary value costs that owner; the default once the value is gone.
type RowCharge = (String, u64);

fn row_cost(attrs: &crate::store::Attrs) -> RowCharge {
    (attrs.str_of("$owner").unwrap_or_default().to_string(), crate::store::row_charge(attrs))
}

impl InflightBytes {
    fn row_of(&self, path: &str, owner: &str) -> Option<u64> {
        self.rows.get(path).map(|(o, charge)| if o == owner { *charge } else { 0 })
    }

    /// Book the path's credit at what `row` costs the booked owner.
    fn recredit(&mut self, path: &str, row: Option<&RowCharge>) {
        let Some(h) = self.paths.get_mut(path) else { return };
        let base = row.filter(|(owner, _)| *owner == h.owner).map_or(0, |r| r.1);
        let credit = self.credit.entry(h.owner.clone()).or_insert(0);
        *credit = credit.saturating_sub(h.base).saturating_add(base);
        h.base = base;
    }

    /// A store write left `row` at `path`; `writer` is whether this tree made it.
    fn mark(&mut self, path: &str, row: &RowCharge, writer: bool) {
        // A blob the tree had committed there stays pinned but is no longer the path's (ADR-0152 D3).
        if let Some((o, old)) = self.committed.remove(path) {
            *self.through.entry(o).or_insert(0) += old;
        }
        // The writing tree replaced the row itself, so it credits nothing; a tree above now replaces the new row.
        self.recredit(path, (!writer).then_some(row));
        self.rows.insert(path.to_string(), row.clone());
    }

    /// The innermost staging frame's blob is the one now stored at `path`.
    fn land(&mut self, path: &str, owner: &str, len: u64) {
        if let Some(t) = self.through.get_mut(owner) {
            *t = t.saturating_sub(len);
        }
        if let Some(staged) = self.paths.get_mut(path).and_then(|h| h.frames.last_mut()) {
            *staged = None;
        }
        self.committed.insert(path.to_string(), (owner.to_string(), len));
    }

    /// The innermost staging frame leaves `path`; the last one takes the credit with it.
    fn unstage(&mut self, path: &str) {
        let Some(h) = self.paths.get_mut(path) else { return };
        h.frames.pop();
        if h.frames.is_empty() {
            self.recredit(path, None);
            self.paths.remove(path);
        }
    }

    /// Each path with a staged blob not yet stored, with its longest one.
    fn unstored(&self) -> impl Iterator<Item = (&String, &StagedPath, u64)> {
        self.paths.iter().filter_map(|(p, h)| Some((p, h, h.frames.iter().flatten().copied().max()?)))
    }

    /// What this tree's unstored blobs add for `owner`: each less what it replaces, which is the checked write at
    /// `target`, else what a tree below stages there, else the row.
    fn adds(&self, owner: &str, target: &str, len: u64, below: &HashMap<String, u64>) -> i128 {
        self.unstored()
            .filter(|(_, h, _)| h.owner == owner)
            .map(|(p, _, staged)| {
                let replaced = if p == target {
                    len
                } else {
                    below.get(p).copied().or_else(|| self.row_of(p, owner)).unwrap_or(0)
                };
                i128::from(staged) - i128::from(replaced)
            })
            .sum()
    }
}

/// Kept only under an object cap. `above` has one entry for each frame waiting on a composed call or on a write
/// that can fire a hook: the owner it writes as and [`ObjData::left_set`]. `now` is whether the last store write
/// at a path left an object there, which decides over what a frame loaded.
#[derive(Default)]
struct PendingCreations {
    above: Vec<(String, BTreeMap<String, bool>)>,
    now: HashMap<String, bool>,
}

type CountLedger = Arc<Mutex<PendingCreations>>;

thread_local! {
    /// The running tree under a cap: a hook runs on this thread, so no write core has to carry its ledgers there.
    static CURRENT_LEDGER: std::cell::RefCell<Option<Arc<CallStack>>> = const { std::cell::RefCell::new(None) };
}

struct LedgerScope(Option<Arc<CallStack>>);

impl LedgerScope {
    fn enter(tree: &Arc<CallStack>) -> Self {
        LedgerScope(CURRENT_LEDGER.with(|c| c.replace(Some(tree.clone()))))
    }
}

impl Drop for LedgerScope {
    fn drop(&mut self) {
        CURRENT_LEDGER.with(|c| *c.borrow_mut() = self.0.take());
    }
}

/// Record a store write at `path`. Called before the write's hook runs, so what the hook does there is later
/// and wins. Nothing is recorded outside a tree under a cap.
fn mark_object(path: &str, exists: bool) {
    CURRENT_LEDGER.with(|c| {
        if let Some(tree) = c.borrow().as_ref() {
            tree.pending.lock_safe().now.insert(path.to_string(), exists);
        }
    });
}

/// Record what a store write left of the binary value at `path`, in the running tree and in each tree that fired it
/// (ADR-0152 D3). Call it beside every write or removal of `$blob`, before the write's hook. `row` is what the row
/// costs now; `landed` is the writing frame's hold when its blob is the one stored.
///
/// | write of `$blob` | `row` | `landed` |
/// |---|---|---|
/// | conditional `set-bytes-at` (`object_put_blob_pending`) | the new charge | none |
/// | `delete`, `delete-at` (`object_delete_as`, the bound commit) | gone | none |
/// | conditional `remove-bytes-at` (`object_remove_blob`) | gone | none |
/// | bound commit (`persist_object_data_checked`) | the new charge, or 0 for a removal | the frame's blob |
/// | atomic commit (`persist_atomic`), all before its first hook | as above; gone for a delete | the frame's blob |
///
/// Nothing is recorded outside a tree, or without a storage cap.
fn mark_blob(ctx: &ExecCtx, path: &str, row: RowCharge, landed: Option<&(String, u64, String)>) {
    if ctx.store.storage_cap().is_none() {
        return;
    }
    CURRENT_LEDGER.with(|c| {
        let running = c.borrow();
        let mut tree = running.as_deref();
        let mut writer = true;
        while let Some(stack) = tree {
            let mut l = stack.inflight.lock_safe();
            l.mark(path, &row, writer);
            if let Some((owner, len, _)) = landed.filter(|_| writer) {
                l.land(path, owner, *len);
            }
            writer = false;
            tree = stack.fired_by.as_deref();
        }
    });
}

/// Takes a frame's entry off [`PendingCreations::above`] when its call ends, however it ends.
struct HeldPending(CountLedger);

impl Drop for HeldPending {
    fn drop(&mut self) {
        self.0.lock_safe().above.pop();
    }
}

/// Bound both the worker reply and the number of ADR-0214 checks. A route that ran two versions
/// cannot pass a single current-code check.
#[derive(Default)]
struct MeasuredDefinitions {
    routes: BTreeMap<String, String>,
    bytes: usize,
}

impl MeasuredDefinitions {
    fn record(&mut self, route: &str, sha: &str) -> bool {
        if let Some(previous) = self.routes.get(route) {
            return previous == sha;
        }
        if self.routes.len() >= 256
            || route.is_empty()
            || route.len() > crate::failure::ROUTE_MAX_BYTES
            || sha.is_empty()
            || sha.len() > crate::failure::CODE_SHA_MAX_BYTES
        {
            return false;
        }
        self.bytes += route.len() + sha.len();
        if self.bytes > 64 * 1024 {
            return false;
        }
        self.routes.insert(route.to_owned(), sha.to_owned());
        true
    }
}

impl CallStack {
    pub(crate) fn new() -> Self {
        Self {
            frames: Mutex::new(Vec::new()),
            pin: crate::store::BlobPin::new_tree(),
            pinned: std::sync::atomic::AtomicBool::new(false),
            inflight: Mutex::new(InflightBytes::default()),
            pending: CountLedger::default(),
            fired_by: None,
            account: None,
            sender: None,
            hook_route: None,
            forfeited: std::sync::atomic::AtomicU64::new(0),
            delegated_definitions: None,
            foreign_owner: Default::default(),
            withhold_fuel: Default::default(),
            report_forfeits: false,
        }
    }

    /// A trapped frame's stale leftover, which the quota is charged on top of what the pool measured.
    fn forfeit(&self, fuel: u64) {
        let _ = self.forfeited.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| Some(cur.saturating_add(fuel)));
        if self.report_forfeits {
            crate::frames::report_forfeit(fuel);
        }
    }

    fn reporting_forfeits(mut self, on: bool) -> Self {
        self.report_forfeits = on;
        self
    }

    /// A hook tree shares the object-count ledger of the tree that fired it and counts that tree's staged bytes.
    fn sharing(mut self, fired_by: Option<Arc<CallStack>>) -> Self {
        if let Some(fired_by) = fired_by {
            self.pending = fired_by.pending.clone();
            self.fired_by = Some(fired_by);
        }
        self
    }

    fn in_hook(mut self, hook_route: Option<String>) -> Self {
        self.hook_route = hook_route;
        self
    }

    fn billed_to(mut self, account: Option<CostAccount>) -> Self {
        self.account = account;
        self
    }

    fn sent_by(mut self, sender: Option<Arc<Principal>>) -> Self {
        self.sender = sender;
        self
    }

    /// The account this tree pays: the entry's, else `invoker`'s own label.
    fn billing(&self, invoker: &Principal) -> CostAccount {
        self.account.clone().unwrap_or_else(|| CostAccount::principal(invoker.label()))
    }

    /// How many objects other than `path` the invocation creates for `principal` and has not stored: those of the
    /// frame holding `d` and of the frames above it. The owner's count has not seen them, so the call-time count
    /// check adds them. The answer never depends on what is stored at `path`. Without a cap nothing is counted.
    fn pending_creations(&self, ctx: &ExecCtx, principal: &Principal, d: Option<&ObjData>, path: &str) -> u64 {
        if ctx.store.object_cap().is_none() {
            return 0;
        }
        let own = d.map(ObjData::left_set).unwrap_or_default();
        let l = self.pending.lock_safe();
        let above = l.above.iter().filter(|(owner, _)| owner == principal.label()).flat_map(|(_, held)| held);
        let pending: HashSet<&str> = own
            .iter()
            .chain(above)
            .filter(|(p, existed)| p.as_str() != path && !l.now.get(p.as_str()).copied().unwrap_or(**existed))
            .map(|(p, _)| p.as_str())
            .collect();
        pending.len() as u64
    }

    /// Whether the last store write at `path` was a delete, so a write there creates the object again.
    fn recreates(&self, path: &str) -> bool {
        self.pending.lock_safe().now.get(path) == Some(&false)
    }

    /// Count the frame's pending creations in what it calls or fires until the guard is dropped.
    fn hold_pending(&self, ctx: &ExecCtx, principal: &Principal, d: Option<&ObjData>) -> Option<HeldPending> {
        ctx.store.object_cap()?;
        let paths = d.map(ObjData::left_set).filter(|p| !p.is_empty())?;
        self.pending.lock_safe().above.push((principal.label().to_string(), paths));
        Some(HeldPending(self.pending.clone()))
    }

    /// The tree's [`data::Inflight`] for a write of `len` bytes at `path` for `owner`.
    fn inflight_of(&self, owner: &str, path: &str, len: u64) -> data::Inflight {
        let above = self.above(owner, path, len);
        let l = self.inflight.lock_safe();
        let n = |m: &HashMap<String, u64>| i128::from(m.get(owner).copied().unwrap_or(0));
        data::Inflight {
            net: n(&l.through) - n(&l.credit),
            staged: l.paths.contains_key(path) || l.committed.contains_key(path),
            row: l.row_of(path, owner),
            above,
        }
    }

    /// The bytes the trees that fired this one have staged for `owner` and not stored, less what they replace and
    /// never below zero (ADR-0152 D3). One ledger is locked at a time.
    fn above(&self, owner: &str, path: &str, len: u64) -> i128 {
        if self.fired_by.is_none() {
            return 0;
        }
        // What the trees below the one being counted stage; the nearest of them wins.
        let mut below = HashMap::new();
        below.extend(self.inflight.lock_safe().unstored().map(|(p, _, staged)| (p.clone(), staged)));
        let mut terms = Vec::new();
        let mut tree = self.fired_by.as_deref();
        while let Some(stack) = tree {
            let l = stack.inflight.lock_safe();
            terms.push(l.adds(owner, path, len, &below));
            below.extend(l.unstored().map(|(p, _, staged)| (p.clone(), staged)));
            tree = stack.fired_by.as_deref();
        }
        terms.iter().rev().fold(0i128, |above, term| (above + term).max(0))
    }

    /// Record a write-through of `len` bytes at `path` for the row's owner (none: a legacy ownerless row, uncounted).
    fn stage_blob(
        &self,
        holds: &mut HashMap<String, (String, u64, String)>,
        principal: &Principal,
        path: &str,
        stored: &crate::store::Attrs,
        len: u64,
        sha: &str,
    ) {
        let Some(owner) = data::blob_row_owner(stored, principal) else { return };
        let new_to_frame = holds.insert(path.to_string(), (owner.clone(), len, sha.to_string())).is_none();
        let mut l = self.inflight.lock_safe();
        *l.through.entry(owner.clone()).or_insert(0) += len;
        l.rows.entry(path.to_string()).or_insert_with(|| (owner.clone(), crate::store::row_charge(stored)));
        match l.paths.get_mut(path) {
            Some(h) => {
                if !new_to_frame {
                    h.frames.pop();
                }
                h.frames.push(Some(len));
            }
            None => {
                // A blob this tree committed is in `held` and pinned: nothing of it is replaced.
                let base = if l.committed.contains_key(path) { 0 } else { l.row_of(path, &owner).unwrap_or(0) };
                *l.credit.entry(owner.clone()).or_insert(0) += base;
                l.paths.insert(path.to_string(), StagedPath { owner, base, frames: vec![Some(len)] });
            }
        }
    }

    /// A frame drops its own hold on `path` before it ends: the blob it staged there will not land. Its bytes stay in
    /// `through` until the tree ends (ADR-0152 D3), as for a frame that does not land.
    fn release_hold(&self, holds: &mut HashMap<String, (String, u64, String)>, path: &str) {
        if holds.remove(path).is_some() {
            self.inflight.lock_safe().unstage(path);
        }
    }

    /// A frame ends and releases its holds, after its commit was attempted or skipped. What the commit stored was
    /// marked there; the rest stays in `through`.
    fn end_frame(&self, holds: &HashMap<String, (String, u64, String)>) {
        let mut l = self.inflight.lock_safe();
        for path in holds.keys() {
            l.unstage(path);
        }
    }

    /// The only way a tree takes a pin; marks the tree before the store call, since a failed call may
    /// still have left the pin.
    fn put_data_blob(&self, store: &Arc<dyn crate::store::Store>, sha256: &str, bytes: &[u8]) -> std::io::Result<()> {
        self.pinned.store(true, Ordering::Release);
        store.put_data_blob(sha256, bytes, &self.pin)
    }
}

impl std::ops::Deref for CallStack {
    type Target = Mutex<Vec<String>>;
    fn deref(&self) -> &Self::Target {
        &self.frames
    }
}

/// Releases a tree's blob pins on drop (normal return, error or unwind). A fault is logged and never
/// surfaced: the pin is then left to crash cleanup.
struct PinRelease {
    store: Arc<dyn crate::store::Store>,
    stack: Arc<CallStack>,
}

impl Drop for PinRelease {
    fn drop(&mut self) {
        if !self.stack.pinned.load(Ordering::Acquire) {
            return;
        }
        let pin = &self.stack.pin;
        if let Err(e) = self.store.release_blob_pins(&pin.scope, Some(&pin.tree)) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "blob pin release failed for {}/{}: {e}",
                pin.scope,
                pin.tree
            );
        }
    }
}

// The `Executor` trait impl for `WasmtimeExecutor` lives in `executor_impl`.

/// restact#291: `object.query` traps with a [`crate::PageTokenError`] when its cursor is
/// not one this host issued for this query and caller. The refusal must classify as a
/// host-side rule (`invalid-input`, answered 422), while a seal failure is a host fault.
#[cfg(test)]
mod page_token_trap_tests {
    use super::*;

    #[test]
    fn page_token_error_classification() {
        match classify_trap_inner(false, wasmtime::Error::new(crate::PageTokenError::Refused)) {
            InvokeError::Refused { code, .. } => assert_eq!(code, "invalid-input"),
            other => panic!("expected Refused {{ invalid-input }}, got {other:?}"),
        }
        match classify_trap_inner(false, wasmtime::Error::new(crate::PageTokenError::ScanBound)) {
            InvokeError::Refused { code, .. } => assert_eq!(code, "unsupported-feature"),
            other => panic!("expected Refused {{ unsupported-feature }}, got {other:?}"),
        }
        match classify_trap_inner(false, wasmtime::Error::new(crate::PageTokenError::PrefixRefused("rule text"))) {
            InvokeError::Refused { code, detail } => {
                assert_eq!(code, "invalid-input");
                assert_eq!(detail, "rule text");
            }
            other => panic!("expected Refused {{ invalid-input }}, got {other:?}"),
        }
        let got = classify_trap_inner(false, wasmtime::Error::new(crate::PageTokenError::SealFailed));
        assert!(
            !matches!(got, InvokeError::Refused { .. }),
            "SealFailed is a host failure (500), not the caller's fault: {got:?}"
        );
    }
}

#[cfg(test)]
mod llm_seam_tests {
    use super::*;

    /// `llm_refusal_fires_only_under_worker_when_otherwise_admitted`: D7 (ADR-0095): the worker-isolation refusal fires whenever `in_worker`
    /// is true, regardless of grant/kind — unit-testable WITHOUT mutating the
    /// process environment or a live frame, mirroring ADR-0094's own
    /// `mediated_call_inner` test shape.
    ///
    /// `worker_refusal_wins_precedence_over_grant_and_purity_simultaneously`: a frame that is
    /// SIMULTANEOUSLY in a worker, ungranted, AND a function must still
    /// receive `typed-call-unavailable-under-isolation` — never
    /// `forbidden`/`forbidden-side-effect`. A mutation that moves the worker
    /// check to LAST (as the review's own M2 did) would make this assert a
    /// different code and fail.
    ///
    /// `a_function_frame_refuses_forbidden_side_effect_even_when_ungranted`: purity is checked AHEAD of the grant, so an
    /// UNGRANTED function frame still gets `forbidden-side-effect` — never
    /// the generic `forbidden` an ungranted non-function frame gets
    /// (`ungranted_refuses_forbidden_when_not_in_a_worker` above). This is
    /// exactly the case a source-language `function`/`view` verb hits in
    /// practice (`effective_llm_grant` never grants `Function` kind, so
    /// `granted` is always `false` here for that verb class) — pinning it
    /// with `granted: false` closes the gap that moving the purity arm above the
    /// grant arm would open.
    ///
    /// `llm_calls_exceeded_at_the_cap_is_admitted_one_over_is_refused`: the D3 per-tree call cap needs a boundary test: a
    /// mutation `> MAX_CALLS_PER_TREE + 1000` would leave the suite green. `count`
    /// here is the POST-increment count (the function's own doc comment), so
    /// exactly-the-cap (4) is admitted and one-over (5) refuses.
    #[test]
    fn llm_refusal_precedence_and_cap() {
        for (label, in_worker, granted, kind, want_code) in [
            ("admitted non-worker granted action", false, true, VerbKind::Action, None),
            (
                "worker refuses granted action",
                true,
                true,
                VerbKind::Action,
                Some("typed-call-unavailable-under-isolation"),
            ),
            (
                "worker wins over ungranted + function",
                true,
                false,
                VerbKind::Function,
                Some("typed-call-unavailable-under-isolation"),
            ),
            ("ungranted action refuses forbidden", false, false, VerbKind::Action, Some("forbidden")),
            (
                "granted function refuses forbidden-side-effect",
                false,
                true,
                VerbKind::Function,
                Some("forbidden-side-effect"),
            ),
            (
                "ungranted function refuses forbidden-side-effect ahead of grant",
                false,
                false,
                VerbKind::Function,
                Some("forbidden-side-effect"),
            ),
        ] {
            let got = llm_refusal(in_worker, granted, granted, kind, "v").map(|e| e.code);
            assert_eq!(got.as_deref(), want_code, "case: {label}");
        }

        assert_eq!(crate::llm::MAX_CALLS_PER_TREE, 4, "this test's own premise");
        assert!(llm_calls_exceeded(4).is_none(), "exactly the cap (the 4th call) must be admitted");
        let e = llm_calls_exceeded(5).expect("one over the cap must refuse");
        assert_eq!(e.code, crate::llm::LLM_CALLS_EXCEEDED);
    }

    #[test]
    fn capset_default_all_grants_llm() {
        // The request root's capability CEILING includes `llm` — attenuation
        // narrows it per-verb from there (E-3 / ADR-0095 D1 rule 2), exactly
        // like `compose`/`data`/`event`.
        assert!(CapSet::all().llm);
    }
}

/// Fix round 1 (I-2): `llm_seam_tests` above pins `llm_refusal`'s own
/// precedence as a PURE predicate, but nothing pinned that
/// `HostState::complete_inner` actually CALLS it, runs it BEFORE the D3
/// counter (`llm_calls.fetch_add`) and the dispatch (`crate::llm::complete`),
/// or that a refused call makes ZERO policy reads / ZERO connections. This
/// module tests the CALL SITE itself (`wasm_exec.rs`'s own review finding —
/// deleting `llm_refusal`'s call there left 776/776 green): `HostState` is
/// constructed directly (the `wasm_exec/deploy.rs:326` throwaway-frame
/// pattern), against a REAL `ExecCtx` (a real deployed `llm` connector, a
/// real secrets backend, a real loopback stub) — this needs no guest
/// component.
#[cfg(test)]
mod llm_call_site_tests {
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::egress::{AllowEntry, EgressCeilings, EgressConfig};
    use crate::store::{MemStore, Store};

    const CONN: &str = "ws/1/connectors/anthropic";
    const SECRET: &str = "ws/1/secrets/key";
    const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    const CREDENTIAL: &str = "sk-ant-call-site-test-credential-0123456789";

    /// A minimal loopback stub that only COUNTS accepted connections — these
    /// tests assert on connection COUNT, never request content (that's
    /// `llm.rs`'s own suite's job). Replies immediately so a mutated
    /// (guard-deleted) run doesn't hang waiting for a response.
    ///
    /// The bind, keep-bound, stop and wake-up core is `test_support::LoopbackServer`
    /// (restact#1033, restact#1054); its `addr` and `handle` read through `Deref`.
    struct CountingListener {
        server: crate::tests::test_support::LoopbackServer,
        count: Arc<AtomicUsize>,
    }

    impl std::ops::Deref for CountingListener {
        type Target = crate::tests::test_support::LoopbackServer;
        fn deref(&self) -> &Self::Target {
            &self.server
        }
    }

    impl CountingListener {
        fn start() -> Self {
            let count = Arc::new(AtomicUsize::new(0));
            let count_w = count.clone();
            let server = crate::tests::test_support::LoopbackServer::start("localhost:0", move |incoming| {
                let Some(mut sock) = incoming.next() else {
                    return;
                };
                count_w.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            });
            Self { server, count }
        }

        fn port(&self) -> u16 {
            self.addr.port()
        }

        fn connections(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }
    }

    /// restact#1033: after the one-shot listener has served its last connection and its thread
    /// has finished, the port stays bound until `Drop`, so no other listener can be handed it
    /// (and `Drop`'s wake-up connect can never reach someone else's socket). The release on
    /// `Drop` is checked once, in `test_support`, on a port no parallel test can take (restact#1093).
    #[test]
    fn a_served_listener_keeps_its_port_bound_until_drop() {
        use std::io::{Read, Write};
        let l = CountingListener::start();
        let addr = l.addr;
        let mut c = std::net::TcpStream::connect(addr).expect("connect");
        c.write_all(b"GET / HTTP/1.1\r\nContent-Length: 0\r\n\r\n").expect("write");
        let mut buf = [0u8; 256];
        let _ = c.read(&mut buf);
        let start = std::time::Instant::now();
        while !l.handle.as_ref().expect("handle").is_finished() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the accept thread never finished");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let err = std::net::TcpListener::bind(addr).expect_err("the port must still be held");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    fn alice() -> Principal {
        Principal { subject: Some("alice".into()), ..Default::default() }
    }

    /// A REAL, fully-wired executor: a valid D2 `llm` connector + its bound
    /// secret seeded, egress config + secrets backend set — the SAME
    /// seams `llm.rs`'s own suite and `egress.rs`'s own suite use.
    fn executor_with(port: u16) -> Arc<WasmtimeExecutor> {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let mut connector = BTreeMap::new();
        connector.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        connector.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        connector.insert("kind".to_string(), serde_json::Value::from("llm".to_string()));
        connector.insert("provider".to_string(), serde_json::Value::from("anthropic-messages/v1".to_string()));
        connector.insert("destination".to_string(), serde_json::Value::from(destination));
        connector.insert("secretRefs".to_string(), serde_json::Value::from(format!(r#"["{SECRET}"]"#)));
        connector.insert(
            "models".to_string(),
            serde_json::Value::from(r#"{"default":"claude-3-5-sonnet","allowed":["claude-3-5-sonnet"]}"#.to_string()),
        );
        let budget_path = "ws/1/budgets/default".to_string();
        connector.insert("budget".to_string(), serde_json::Value::from(budget_path.clone()));

        // The real `resolve_budget` reads
        // PAST presence into the named root's own `<budget>/state` — this
        // fixture predates that plane and only satisfied presence; seed a
        // minimal, well-formed state object exactly like `llm.rs`'s own
        // `budget_state()` helper, so a real admitted call actually reaches
        // the stub instead of refusing `budget-unconfigured`.
        let mut budget_state = BTreeMap::new();
        budget_state.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        budget_state.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        budget_state.insert(
            "totals".to_string(),
            serde_json::Value::from(r#"{"periodStart":"0","nextLedgerSeq":"1"}"#.to_string()),
        );

        let store = Arc::new(MemStore::new());
        store.put_attrs(CONN, &connector).expect("seed connector");
        let secret = crate::tests::secrets_rig::planted("alice", &[CONN]);
        store.put_attrs(&secret_records::record_key(SECRET), &secret).expect("seed secret");
        store.put_attrs(&format!("{budget_path}/state"), &budget_state).expect("seed budget state");
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        exec.set_egress_config(Arc::new(EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: None, loopback: true }],
            allow_loopback: true,
            connector_prefix: "ws/{ws}/connectors".to_string(),
            ceilings: EgressCeilings::default(),
            inflight: tokio::sync::Semaphore::new(8),
            force_tls_for_test: false,
        }));
        exec.set_secrets_backend(crate::tests::secrets_rig::Vault::holding(&[(SECRET, CREDENTIAL)]));
        Arc::new(exec)
    }

    /// The `wasm_exec/deploy.rs:326` throwaway-frame construction, reused
    /// here for a REAL (non-validate-mode) frame: real `ctx`, a fresh
    /// `llm_calls` counter at zero, the caller-supplied kind/grant.
    fn frame(exec: &Arc<WasmtimeExecutor>, kind: VerbKind, effective_llm: bool) -> HostState {
        HostState {
            call_owners: Default::default(),
            wall: WallGuard::default(),
            wasi: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            max_memory: 64 * 1024 * 1024,
            tally: LimitTally::default(),
            oom: false,
            ctx: exec.ctx().clone(),
            pool: Arc::new(AtomicU64::new(1_000_000)),
            llm_calls: Arc::new(AtomicU32::new(0)),
            tree_deadline: Arc::new(TreeDeadline::new(std::time::Duration::from_secs(60))),
            delegation_refusal: Arc::new(Mutex::new(TreeRefusals::default())),
            call_stack: Arc::new(CallStack::new()),
            allowed_calls: HashSet::new(),
            action_calls: HashSet::new(),
            verb: "ws/1/verbs/caller".to_string(),
            route_pattern: "ws/1/verbs/caller".to_string(),
            kind,
            principal: alice(),
            invoker: alice(),
            owner: "alice".to_string(),
            owner_chain: true,
            lent: false,
            actor: None,
            write_scope: None,
            invoker_granted: false,
            invoker_known: true,
            effective: CapSet { compose: false, data: false, event: false, llm: effective_llm },
            own: CapSet { compose: false, data: false, event: false, llm: effective_llm },
            fan_out: 0,
            failed_children: Default::default(),
            data: None,
            request: None,
            script_heap: None,
            page_divisor: 4,
            http: None,
            property_refusal: None,
            publisher: Default::default(),
            held: Default::default(),
        }
    }

    fn one_message_req() -> rest_act::plugin::llm::CompletionRequest {
        rest_act::plugin::llm::CompletionRequest {
            connector: CONN.to_string(),
            system: None,
            messages: vec![rest_act::plugin::llm::Message { role: "user".to_string(), content: "hi".to_string() }],
            model: None,
            max_output_tokens: None,
            temperature: None,
        }
    }

    /// `a_worker_frame_refuses_before_any_budget_debit_or_send`: a worker frame — granted, `action` kind,
    /// against a LIVE stub — must refuse `typed-call-unavailable-under-
    /// isolation` with ZERO connections, and must never debit the
    /// egress/budget ledger past that refusal (checked via the same
    /// egress-quota test seam `egress.rs`'s own suite uses:
    /// `Quotas::egress_usage`, debited only by `crate::llm`'s own `meter()`,
    /// which `dispatch` never reaches once `complete_inner` refuses first).
    /// N-4: renamed from `..._before_any_READ_budget_
    /// or_send` — the harness has no object/policy read counter, so no
    /// assertion here ever observed a "read"; only the ledger debit and the
    /// connection count are checked.
    ///
    /// `a_function_frame_refuses_before_any_send`: a `function` frame — granted, NOT in a
    /// worker, against a LIVE stub — must refuse `forbidden-side-effect`
    /// with ZERO connections, REGARDLESS of the grant (`effective_llm: true`
    /// below is deliberate: purity is ordered ahead of the
    /// grant check, so this holds even for a frame the grant machinery would
    /// otherwise allow). This is the arm a SOURCE-LANGUAGE verb relies on as
    /// its SOLE D4.1 producer (`llm_refusal`'s own doc comment).
    ///
    /// `an_admitted_frame_reaches_the_stub_and_advances_the_counter`: The mutation this whole module exists to kill: with the refusal
    /// call site intact, an admitted (non-worker, granted, action-kind)
    /// frame reaches the REAL stub and the counter DOES advance — the
    /// positive control that (a)/(b) above are not vacuously green because
    /// nothing in this harness can ever connect.
    ///
    /// `a_call_started_after_the_wall_never_reaches_the_provider`: A call started after the frame's wall is refused before it reaches the provider or the ledger;
    /// the control above (`an_admitted_frame_reaches_the_stub_and_advances_the_counter`) shows the
    /// same frame with the wall ahead connects.
    ///
    /// `a_worker_frame_refuses_before_any_budget_debit_or_send`: (c) refusal-before-counter: the D3 per-tree counter is untouched.
    #[test]
    fn worker_function_admitted_and_expired_wall_gating() {
        // Refused calls (worker, function, expired wall) make 0 connections, 0 egress debits, 0 counter ticks.
        let listener = CountingListener::start();
        let exec = executor_with(listener.port());

        let mut worker_st = frame(&exec, VerbKind::Action, true);
        let err = worker_st.complete_inner(true, one_message_req()).expect_err("a worker frame must refuse");
        assert_eq!(err.code, "typed-call-unavailable-under-isolation");
        assert_eq!(listener.connections(), 0, "worker refusal must reach the network ZERO times");
        assert_eq!(exec.ctx().quotas().egress_usage("alice").0, 0, "worker refusal must not debit egress");
        assert_eq!(worker_st.llm_calls.load(Ordering::SeqCst), 0, "worker refusal must not tick llm_calls");

        let mut fn_st = frame(&exec, VerbKind::Function, true);
        let err = fn_st.complete_inner(false, one_message_req()).expect_err("a function frame must refuse");
        assert_eq!(err.code, "forbidden-side-effect");
        assert_eq!(listener.connections(), 0, "function refusal must reach the network ZERO times");
        assert_eq!(fn_st.llm_calls.load(Ordering::SeqCst), 0);

        let mut expired_st = frame(&exec, VerbKind::Action, true);
        expired_st.wall.deadline = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1));
        assert!(expired_st.wall.expired(), "the fixture's wall must have passed");
        expired_st.complete_inner(false, one_message_req()).expect_err("after wall must refuse");
        assert_eq!(listener.connections(), 0, "after wall reached provider");
        assert_eq!(exec.ctx().quotas().egress_usage("alice").0, 0, "after wall debited egress");

        // Positive control: an admitted frame reaches the stub and advances the counter.
        let mut ok_st = frame(&exec, VerbKind::Action, true);
        ok_st.complete_inner(false, one_message_req()).expect("an admitted frame must complete");
        assert_eq!(listener.connections(), 1, "the admitted call must reach the stub");
        assert_eq!(ok_st.llm_calls.load(Ordering::SeqCst), 1);
    }

    /// A provider that never answers is cut to the frame's time left, not the egress ceiling, so the call
    /// ends within about a tick of the wall.
    #[test]
    fn a_provider_that_hangs_is_cut_to_the_frames_time_left() {
        let server = crate::tests::test_support::LoopbackServer::start("localhost:0", move |incoming| {
            let Some(mut sock) = incoming.next() else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf);
            std::thread::sleep(std::time::Duration::from_secs(4));
        });
        let exec = executor_with(server.addr.port());
        let mut state = frame(&exec, VerbKind::Action, true);
        state.wall.deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(400));
        let started = std::time::Instant::now();
        state.complete_inner(false, one_message_req()).expect_err("a hung provider must not complete");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "the call outlived the frame's time left by {:?}",
            started.elapsed()
        );
    }

    /// ADR-0187: a frame the write scope binds goes only through a connector the scoping caller owns, and a frame
    /// it does not bind is unaffected. The connector here is alice's: a bound bob frame (scope rooted at bob) is refused
    /// before any send even though bob may read the connector, alice's own frame is admitted under a scope rooted at
    /// alice, and alice's frame under a scope rooted at bob is not bound.
    #[test]
    fn a_bound_frame_calls_only_a_connector_its_scoping_caller_owns() {
        let scope_of = |root: &Principal| {
            let s = crate::write_scope::WriteScope::parse_value("\"ws/9\"").expect("a valid scope");
            Arc::new(crate::write_scope::TreeWriteScope::new(Arc::new(s), root))
        };
        let bob = Principal { subject: Some("bob".into()), ..Default::default() };
        // Alice's frame, scope rooted at alice, alice's connector: admitted.
        let listener = CountingListener::start();
        let exec = executor_with(listener.port());
        let mut state = frame(&exec, VerbKind::Action, true);
        state.write_scope = Some(scope_of(&alice()));
        state.complete_inner(false, one_message_req()).expect("the caller's own connector is admitted");
        assert_eq!(listener.connections(), 1);
        // Alice's frame under a scope rooted at bob does not bind it: unchanged.
        let listener = CountingListener::start();
        let exec = executor_with(listener.port());
        let mut state = frame(&exec, VerbKind::Action, true);
        state.write_scope = Some(scope_of(&bob));
        state.complete_inner(false, one_message_req()).expect("an unbound frame is not gated");
        assert_eq!(listener.connections(), 1);
        // Bob's frame under a scope rooted at bob, over a connector bob can read but alice owns: refused, nothing sent.
        let listener = CountingListener::start();
        let exec = executor_with(listener.port());
        let open_to_readers = |path: &str| {
            let mut open = exec.ctx().store.get_attrs(path).expect("read the row");
            assert_eq!(open.str_of("$owner"), Some("alice"), "{path} is seeded");
            open.insert(
                "$policy".to_string(),
                serde_json::Value::from(r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#.to_string()),
            );
            exec.ctx().store.put_attrs(path, &open).expect("open the row to readers");
        };
        open_to_readers(CONN);
        open_to_readers("ws/1/budgets/default/state");
        let mut state = frame(&exec, VerbKind::Action, true);
        state.principal = bob.clone();
        state.invoker = bob.clone();
        // Control: bob may read the connector, and the secret it names is still its owner's alone.
        let err = state.complete_inner(false, one_message_req()).expect_err("bob may not use alice's secret");
        assert_eq!(err.code, crate::egress::SECRET_DENIED);
        assert_eq!(listener.connections(), 0, "the refused call reached no provider");
        open_to_readers(&secret_records::record_key(SECRET));
        state.write_scope = Some(scope_of(&bob));
        let err = state
            .complete_inner(false, one_message_req())
            .expect_err("a bound frame may not use a connector its scoping caller does not own");
        assert_eq!(err.code, "forbidden");
        assert_eq!(listener.connections(), 0, "the refused call reached no provider");
        // Control: the same bob frame with no scope reaches the stub, so the refusal above was the scope's.
        state.write_scope = None;
        state.complete_inner(false, one_message_req()).expect("an unscoped bob frame may use a connector he can read");
        assert_eq!(listener.connections(), 1);
    }

    /// `a_deliverys_llm_call_bills_the_trees_webhook_account`: A delivery's llm call bills the tree's webhook account for its egress, not the invoker's own label
    /// (a delivery's invoker is `anonymous` or the verifying principal).
    ///
    /// `a_switched_frame_gates_the_egress_quota_on_the_invoker`: Billing wiring: `complete_inner` passes the frame's `invoker` (the real caller) as the
    /// billed principal. Under a `runs_as=owner` frame (principal alice, invoker bob) with bob
    /// already at the egress cap, the call is refused `quota` before any connection, even though
    /// alice (the acting owner) is under the cap.
    #[test]
    fn webhook_account_and_switched_invoker_egress_billing() {
        // Delivery bills the tree's webhook account, not the anonymous invoker.
        {
            let listener = CountingListener::start();
            let exec = executor_with(listener.port());
            let mut state = frame(&exec, VerbKind::Action, true);
            let account = CostAccount::webhook("owner");
            state.call_stack = Arc::new(CallStack::new().billed_to(Some(account.clone())));
            state.invoker = Principal::default();
            state.complete_inner(false, one_message_req()).expect("admitted");
            let q = exec.ctx().quotas();
            assert_eq!(q.account_egress_usage(&account).0, 1, "the account paid the call");
            assert_eq!(q.egress_usage("anonymous").0, 0, "the anonymous invoker paid nothing");
        }

        // Switched runs_as=owner frame gates egress quota on the invoker (real caller).
        {
            let listener = CountingListener::start();
            let mut exec = executor_with(listener.port());
            Arc::get_mut(&mut exec).expect("sole owner of the fresh executor").set_egress_quota_caps(
                Some(1),
                None,
                None,
            );
            exec.ctx().quotas().debit_egress("bob", 1, 1);
            let mut state = frame(&exec, VerbKind::Action, true);
            state.invoker = Principal { subject: Some("bob".into()), ..Default::default() };
            let err = state.complete_inner(false, one_message_req()).expect_err("bob is over his own egress cap");
            assert_eq!(err.code, "quota");
            assert_eq!(listener.connections(), 0, "the refused call must not reach the provider");
        }
    }
}

/// ADR-0126 (restact#559): a script frame's `get-bytes`/`get-bytes-at` refuse a value over a
/// quarter of the script heap, BEFORE reading it, with a tagged `some` that the runners raise as a
/// catchable `memory-limit` error. A compiled frame is unchanged. `HostState` is built directly
/// (the `llm_call_site_tests` pattern) over a store that counts `get_blob` calls.
#[cfg(test)]
mod script_blob_read_tests {
    use super::*;
    use crate::store::{MemStore, Store};
    use crate::tests::fault_store_tests::FaultStore;
    use rest_act::plugin::object::Host as _;

    /// A quarter of the 24 MiB script heap (ADR-0126 D4), written out so a wrong constant fails.
    const CAP: usize = 6_291_456;
    const TAG: &str = "\u{1}restact-host-error\u{1}";
    const DETAIL: &str = "binary value is over the 6291456-byte read limit for script verbs \
        (a quarter of the 24 MiB script heap); read it from a compiled verb";

    fn principal(s: &str) -> Principal {
        Principal { subject: Some(s.into()), ..Default::default() }
    }

    fn setup() -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("build executor"));
        (store, exec)
    }

    fn put(exec: &WasmtimeExecutor, path: &str, len: usize) {
        exec.object_put_blob(path, &principal("alice"), "image/png", vec![0xAB; len], None).expect("put blob");
    }

    /// A frame for `who`; `script_heap` is `Some` for a script frame, `None` for a compiled one.
    /// `bound` is the object a bare `get-bytes` reads.
    fn frame(
        exec: &Arc<WasmtimeExecutor>,
        script_heap: Option<usize>,
        kind: VerbKind,
        who: &str,
        object_grant: bool,
        bound: Option<&str>,
    ) -> HostState {
        HostState {
            call_owners: Default::default(),
            wall: WallGuard::default(),
            wasi: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            max_memory: 64 * 1024 * 1024,
            tally: LimitTally::default(),
            oom: false,
            ctx: exec.ctx().clone(),
            pool: Arc::new(AtomicU64::new(1_000_000)),
            llm_calls: Arc::new(AtomicU32::new(0)),
            tree_deadline: Arc::new(TreeDeadline::new(std::time::Duration::from_secs(60))),
            delegation_refusal: Arc::new(Mutex::new(TreeRefusals::default())),
            call_stack: Arc::new(CallStack::new()),
            allowed_calls: HashSet::new(),
            action_calls: HashSet::new(),
            verb: "ws/1/verbs/reader".to_string(),
            route_pattern: "ws/1/verbs/reader".to_string(),
            kind,
            principal: principal(who),
            invoker: principal(who),
            owner: who.to_string(),
            owner_chain: true,
            lent: false,
            actor: None,
            write_scope: None,
            invoker_granted: false,
            invoker_known: true,
            effective: CapSet { compose: false, data: object_grant, event: false, llm: false },
            own: CapSet { compose: false, data: object_grant, event: false, llm: false },
            fan_out: 0,
            failed_children: Default::default(),
            data: bound.map(|p| ObjData {
                object_path: p.to_string(),
                def_path: p.to_string(),
                instance_attrs: BTreeMap::new(),
                shared_attrs: BTreeMap::new(),
                shared_loaded: true,
                seen_shared: BTreeMap::new(),
                shared_reads_differ: false,
                wrote_instance: HashSet::new(),
                wrote_shared: HashSet::new(),
                blob_holds: HashMap::new(),
                foreign: BTreeMap::new(),
                pending_create: false,
                ancestry_checked: None,
                inherited: BTreeMap::new(),
                inherited_bytes: 0,
                stored_instance: BTreeMap::new(),
                inherit_checked: HashSet::new(),
                deleted: false,
                closed_paths: std::collections::BTreeSet::new(),
                updated: std::collections::BTreeSet::new(),
                noted: u64::MAX,
                trail: Default::default(),
                swapped: HashSet::new(),
                compared: Default::default(),
                shared_differs: Default::default(),
                row_asked: false,
            }),
            request: None,
            script_heap,
            page_divisor: 4,
            http: None,
            property_refusal: None,
            publisher: Default::default(),
            held: Default::default(),
        }
    }

    fn script(exec: &Arc<WasmtimeExecutor>, who: &str, bound: Option<&str>) -> HostState {
        frame(exec, Some(frame::SCRIPT_HEAP_BYTES), VerbKind::Action, who, true, bound)
    }

    fn refusal() -> (String, Vec<u8>) {
        (format!("{TAG}memory-limit\u{1}{DETAIL}"), Vec::new())
    }

    /// `one_byte_over_the_cap_is_refused_in_the_exact_form_without_a_blob_read`: One byte over: the exact refusal form on both reads, and NO blob read at all (the size
    /// comes from `$blob-size`, so the over-cap bytes never leave the store).
    ///
    /// `a_missing_or_understated_blob_size_is_refused_by_the_real_length`: A missing or understated `$blob-size` cannot smuggle a large value past the check: the
    /// real length is checked after the read, and the bytes are not handed back.
    #[test]
    fn script_cap_boundary_and_understated_size_enforcement() {
        assert_eq!(frame::SCRIPT_HEAP_BYTES, 24 * 1024 * 1024);
        assert_eq!(frame::SCRIPT_HEAP_BYTES / 4, CAP);

        let (store, exec) = setup();
        // Exactly at cap: both bound and at-reads succeed whole.
        put(&exec, "media/at-cap", CAP);
        let mut st = script(&exec, "alice", Some("media/at-cap"));
        let (ct, bytes) = st.get_bytes().unwrap().expect("bound read at the cap");
        assert_eq!((ct.as_str(), bytes.len()), ("image/png", CAP));
        let (ct, bytes) = st.get_bytes_at("media/at-cap".into()).unwrap().expect("at-read at the cap");
        assert_eq!((ct.as_str(), bytes.len()), ("image/png", CAP));

        // One byte over: exact refusal without any get_blob call.
        put(&exec, "media/over", CAP + 1);
        let before = store.blob_reads();
        let mut st = script(&exec, "alice", Some("media/over"));
        assert_eq!(st.get_bytes().unwrap(), Some(refusal()), "bound read");
        assert_eq!(st.get_bytes_at("media/over".into()).unwrap(), Some(refusal()), "at-read");
        assert_eq!(store.blob_reads(), before, "a refused read must make no get_blob call");

        // Missing or understated $blob-size is still refused by the real length.
        for (path, size) in [("media/nosize", None), ("media/lowsize", Some("10"))] {
            put(&exec, path, CAP + 1);
            let mut attrs = store.get_attrs(path).unwrap();
            match size {
                Some(v) => attrs.insert("$blob-size".into(), v.into()),
                None => attrs.remove("$blob-size"),
            };
            store.put_attrs(path, &attrs).unwrap();
            let mut st = script(&exec, "alice", Some(path));
            assert_eq!(st.get_bytes().unwrap(), Some(refusal()), "{path}: bound read");
            assert_eq!(st.get_bytes_at(path.into()).unwrap(), Some(refusal()), "{path}: at-read");
        }
    }

    /// `absent_non_binary_and_unreadable_stay_none_over_the_cap`: The refusal is no existence oracle: absent, non-binary and unreadable stay `none` at any
    /// size, decided before the size is looked at.
    ///
    /// `without_the_object_grant_a_big_value_is_none_not_a_refusal`: No `object` grant: `none` at any size, never the refusal (which would confirm a value).
    ///
    /// `a_compiled_frame_reads_past_the_cap`: A compiled frame keeps the full `RESTACT_MAX_BLOB_BYTES` (8 MiB by default).
    ///
    /// `a_function_frame_may_read_and_gets_the_same_refusal`: A `function` frame may read (a pure read), at the cap, and gets the refusal over it.
    #[test]
    fn script_vs_compiled_grant_function_and_non_oracle_cases() {
        let (store, exec) = setup();
        // Non-binary, unreadable, and size-only objects stay None (no existence oracle).
        // Non-binary: a JSON object.
        let mut json = BTreeMap::new();
        json.insert("name".to_string(), serde_json::Value::from("alice".to_string()));
        store.put_attrs("users/alice", &json).unwrap();
        // Unreadable: alice-only read policy on a over-cap blob, with the size recorded.
        let mut seed = BTreeMap::new();
        seed.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        seed.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["sub:alice"]}"#.to_string()));
        store.put_attrs("media/private", &seed).unwrap();
        put(&exec, "media/private", CAP + 1);
        // An over-cap size recorded on an object with no blob at all.
        let mut sized = BTreeMap::new();
        sized.insert("$blob-size".to_string(), serde_json::Value::from((CAP + 1).to_string()));
        store.put_attrs("media/sizeonly", &sized).unwrap();

        let mut st = script(&exec, "bob", Some("media/private"));
        assert_eq!(st.get_bytes().unwrap(), None, "unreadable, bound");
        assert_eq!(st.get_bytes_at("media/private".into()).unwrap(), None, "unreadable, at");
        for p in ["media/absent", "users/alice", "media/sizeonly", "@reserved/x", ""] {
            assert_eq!(st.get_bytes_at(p.into()).unwrap(), None, "{p:?}");
        }
        let mut st = script(&exec, "alice", Some("users/alice"));
        assert_eq!(st.get_bytes().unwrap(), None, "non-binary, bound");

        // Shared blobs for grant, compiled, and function-frame checks.
        put(&exec, "media/at-cap", CAP);
        put(&exec, "media/over", CAP + 1);
        put(&exec, "media/bigger", 7 * 1024 * 1024);

        // No object grant -> None at any size.
        let mut st = frame(&exec, Some(frame::SCRIPT_HEAP_BYTES), VerbKind::Action, "alice", false, None);
        assert_eq!(st.get_bytes_at("media/over".into()).unwrap(), None);

        // Compiled frame reads past script cap.
        let mut st = frame(&exec, None, VerbKind::Action, "alice", true, Some("media/over"));
        assert_eq!(st.get_bytes().unwrap().expect("bound").1.len(), CAP + 1);
        assert_eq!(st.get_bytes_at("media/bigger".into()).unwrap().expect("at").1.len(), 7 * 1024 * 1024);

        // Function frame may read at cap and gets refusal over cap.
        let mut st = frame(&exec, Some(frame::SCRIPT_HEAP_BYTES), VerbKind::Function, "alice", true, None);
        assert_eq!(st.get_bytes_at("media/at-cap".into()).unwrap().expect("function read").1.len(), CAP);
        assert_eq!(st.get_bytes_at("media/over".into()).unwrap(), Some(refusal()));
    }

    /// `a_content_type_with_a_control_character_is_refused_at_write`: The tag names a code a runner turns into an error; stored data must never be able to carry
    /// it, so the one funnel for blob writes refuses a control character in a content type.
    ///
    /// `a_content_type_that_is_not_one_media_type_is_refused_at_write`: restact#673: the blob funnel enforces the data plane's single type/subtype rule, so an
    /// embedder cannot store a type a list-reading filter or a browser would read as another
    /// (a comma anywhere, even inside a parameter, is a second type). Same error kind as the
    /// control-character refusal.
    #[test]
    fn blob_content_type_validation_at_write() {
        let (_s, exec) = setup();
        let alice = principal("alice");
        let forged_tag = format!("{TAG}memory-limit\u{1}forged");
        for ct in [
            forged_tag.as_str(),
            "image/png\u{1}",
            "image/png\r\nX-Evil: 1",
            "image/\0png",
            "image/png\u{7f}",
            "image/png; a=1, text/html",
            "image/png, text/html",
            "text/html,image/png",
            "image/png; a=\"x,y\"",
            "image",
            "/png",
            "image/",
            "image/png/extra",
            ";charset=utf-8",
            "image /png",
            "image/p ng",
            "image/png; x=\u{e9}",
        ] {
            match exec.object_put_blob("media/bad", &alice, ct, vec![1, 2, 3], None) {
                Err(InvokeError::Refused { code, .. }) => assert_eq!(code, "invalid-input", "{ct:?}"),
                other => panic!("{ct:?} must be refused invalid-input, got {other:?}"),
            }
            assert!(exec.object_get_blob_checked("media/bad", &alice).unwrap().is_none(), "{ct:?}: nothing stored");
        }
        // Accepted: a plain type, a parameterised one, a structured suffix, and the empty type
        // (which defaults to application/octet-stream).
        // An ordinary parameterised type still stores.
        for (i, ct) in
            ["image/png", "image/svg+xml; charset=utf-8", "application/vnd.api+json", "Text/Plain;Charset=UTF-8", ""]
                .into_iter()
                .enumerate()
        {
            let p = format!("media/ok{i}");
            exec.object_put_blob(&p, &alice, ct, vec![1], None).unwrap_or_else(|e| panic!("{ct:?} must store: {e:?}"));
            assert!(exec.object_get_blob_checked(&p, &alice).unwrap().is_some(), "{ct:?}: stored");
        }
    }

    // ---- restact#999: a store error on a binary read fails the invocation, it is never "no value" ----

    /// The outcome of a `get-bytes`/`get-bytes-at` import, whatever its return type: today an
    /// `Option` (which cannot carry a fault), after the fix a result whose error traps the guest.
    trait ReadOutcome {
        fn outcome(self) -> std::result::Result<Option<(String, Vec<u8>)>, wasmtime::Error>;
    }
    impl ReadOutcome for Option<(String, Vec<u8>)> {
        fn outcome(self) -> std::result::Result<Option<(String, Vec<u8>)>, wasmtime::Error> {
            Ok(self)
        }
    }
    impl ReadOutcome for wasmtime::Result<Option<(String, Vec<u8>)>> {
        fn outcome(self) -> std::result::Result<Option<(String, Vec<u8>)>, wasmtime::Error> {
            self
        }
    }

    /// The HTTP status the host answers a guest trap with: the real trap classification, then
    /// the real error-to-status table.
    fn status_of(e: wasmtime::Error) -> u16 {
        crate::http_util::invoke_error_parts(classify_trap_inner(false, e)).0.as_u16()
    }

    /// Both read imports, on a script frame and a compiled frame (they read through different
    /// funnels): `(label, outcome)`.
    type ReadResult = std::result::Result<Option<(String, Vec<u8>)>, wasmtime::Error>;
    fn reads(exec: &Arc<WasmtimeExecutor>, who: &str, path: &str) -> Vec<(String, ReadResult)> {
        let mut out = Vec::new();
        for (tier, heap) in [("script", Some(frame::SCRIPT_HEAP_BYTES)), ("compiled", None)] {
            let mut st = frame(exec, heap, VerbKind::Action, who, true, Some(path));
            out.push((format!("{tier} get-bytes"), st.get_bytes().outcome()));
            let mut st = frame(exec, heap, VerbKind::Action, who, true, None);
            out.push((format!("{tier} get-bytes-at"), st.get_bytes_at(path.into()).outcome()));
        }
        out
    }

    fn sha_of(store: &FaultStore, path: &str) -> String {
        store.get_attrs(path).unwrap().str_of("$blob").expect("$blob ref").to_string()
    }

    /// `absent_and_unreadable_stay_no_value_with_blob_faults_armed`: Only errors change: absent, unreadable and non-binary stay "no value" even with every
    /// blob fault armed, and a refusal reaches no blob read (no existence oracle).
    #[test]
    fn blob_read_store_faults_and_dangling_refs() {
        let (store, exec) = setup();
        put(&exec, "media/logo", 12);
        let logo_sha = sha_of(&store, "media/logo");
        for (label, r) in reads(&exec, "alice", "media/logo") {
            assert!(matches!(r, Ok(Some(_))), "control {label}: reads before faults");
        }

        // get_attrs error -> 503.
        store.fail_get_attrs("media/logo");
        let before = store.injected();
        for (label, r) in reads(&exec, "alice", "media/logo") {
            match r {
                Err(e) => assert_eq!(status_of(e), 503, "get_attrs fault {label}"),
                Ok(v) => panic!("{label}: get_attrs error must fail 503, got {v:?}"),
            }
        }
        assert!(store.injected() >= before + 4);
        store.heal();

        // get_blob error -> 503.
        store.fail_get_blob(&logo_sha);
        let before = store.injected();
        for (label, r) in reads(&exec, "alice", "media/logo") {
            match r {
                Err(e) => assert_eq!(status_of(e), 503, "get_blob fault {label}"),
                Ok(v) => panic!("{label}: get_blob error must fail 503, got {v:?}"),
            }
        }
        assert!(store.injected() >= before + 4);
        store.heal();

        // Dangling blob ref -> 500.
        store.hide_blob(&logo_sha);
        let before = store.injected();
        for (label, r) in reads(&exec, "alice", "media/logo") {
            match r {
                Err(e) => assert_eq!(status_of(e), 500, "dangling ref {label}"),
                Ok(v) => panic!("{label}: dangling blob ref must fail 500, got {v:?}"),
            }
        }
        assert!(store.injected() >= before + 4);
        store.heal();

        // Absent and unreadable stay None even with blob faults armed.
        let mut seed = BTreeMap::new();
        seed.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        seed.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["sub:alice"]}"#.to_string()));
        store.put_attrs("media/private", &seed).unwrap();
        put(&exec, "media/private", 12);
        let priv_sha = sha_of(&store, "media/private");
        let before = store.injected();
        for arm in 0..2 {
            store.heal();
            if arm == 0 {
                store.fail_get_blob(&priv_sha)
            } else {
                store.hide_blob(&priv_sha)
            }
            for p in ["media/private", "media/absent"] {
                for (label, r) in reads(&exec, "bob", p) {
                    assert!(matches!(r, Ok(None)), "{label} {p} (arm {arm}): must stay no value");
                }
            }
        }
        assert_eq!(store.injected(), before, "a refused or absent read must not reach the blob store");
    }

    /// restact#999: a governing policy that cannot be resolved (the anchor's record errors) is a
    /// store fault. The data plane answers it 503; `get-bytes`/`get-bytes-at` must not turn it into
    /// "no value" (a denial). A policy that resolves and denies stays "no value".
    #[test]
    fn an_unresolvable_governing_policy_fails_get_bytes_503_not_no_value() {
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let mut e = WasmtimeExecutor::new(store.clone()).expect("build executor");
        e.set_policy_inheritance(true);
        let exec = Arc::new(e);
        let mut anchor = BTreeMap::new();
        anchor.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        anchor.insert(
            "$policy".to_string(),
            serde_json::Value::from(
                r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#.to_string(),
            ),
        );
        store.put_attrs("ws", &anchor).unwrap();
        put(&exec, "ws/p1", 12);
        // Control: the anchor resolves; alice reads, bob is denied (no value).
        for (label, r) in reads(&exec, "alice", "ws/p1") {
            assert!(matches!(r, Ok(Some(_))), "control {label}: the owner reads");
        }
        for (label, r) in reads(&exec, "bob", "ws/p1") {
            assert!(matches!(r, Ok(None)), "control {label}: a resolved denial is no value");
        }
        store.fail_get_attrs("ws");
        let before = store.injected();
        for who in ["alice", "bob"] {
            for (label, r) in reads(&exec, who, "ws/p1") {
                match r {
                    Err(e) => assert_eq!(status_of(e), 503, "{who} {label}"),
                    Ok(v) => {
                        panic!("{who} {label}: an unresolvable governing policy must fail the invocation, got {v:?}")
                    }
                }
            }
        }
        assert!(store.injected() > before, "the injected anchor fault must have fired");
    }
}

#[cfg(test)]
pub(crate) mod store_read_fault_tests;

#[cfg(test)]
mod set_at_if_non_reader_tests;

#[cfg(test)]
mod native_attested_codes_tests;
#[cfg(test)]
mod object_delete_gate_tests;

#[cfg(test)]
mod native_wall_tests;

#[cfg(test)]
mod wall_effects_tests;

#[cfg(test)]
mod write_scope_tests;

#[cfg(test)]
mod refused_owner_tests;

#[cfg(test)]
mod write_scope_site_tests;

#[cfg(test)]
mod connector_write_tests;

#[cfg(test)]
mod unbound_write_tests;

#[cfg(test)]
mod blob_repair_site_tests;

#[cfg(test)]
mod component_charge_tests;

#[cfg(test)]
mod http_world_tests;

#[cfg(test)]
pub(crate) mod invoke_http_tests;

#[cfg(test)]
pub(crate) mod http_isolation_tests;

#[cfg(test)]
pub(crate) mod webhook_account_tests;

#[cfg(test)]
pub(crate) mod http_script_isolation_tests;

#[cfg(test)]
mod http_response_tests;

#[cfg(test)]
pub(crate) mod http_commit_tests;

#[cfg(test)]
mod read_your_writes_tests;

#[cfg(test)]
mod get_many_at_tests;

#[cfg(test)]
mod http_probe;

#[cfg(test)]
mod http_edge_tests;

#[cfg(test)]
mod http_import_grant_tests;

#[cfg(test)]
mod http_mcp_tests;

#[cfg(test)]
mod http_entry_kind_tests;
#[cfg(test)]
mod http_request_tests;

#[cfg(test)]
mod shape_bound_tests;

#[cfg(test)]
mod js_tick_env_tests;
#[cfg(test)]
mod py_clock_entropy_tests;

#[cfg(test)]
mod engine_pool_tests;
#[cfg(test)]
mod js_heap_cap_tests;

#[cfg(test)]
mod js_stack_overflow_tests;

#[cfg(test)]
mod runner_limit_tests;

#[cfg(test)]
mod late_guest_script_tests;

#[cfg(test)]
mod pool_share_tests;
#[cfg(test)]
mod pre_cache_tests;

#[cfg(test)]
mod process_exit_tests;

#[cfg(test)]
pub(crate) mod loaded_cache_tests;

#[cfg(test)]
mod trap_fuel_refund_tests;

#[cfg(test)]
mod worker_index_tests;

#[cfg(test)]
mod compose_limits_tests;

#[cfg(test)]
mod frame_boundary_tests {
    use super::*;

    const FORGED: [&str; 3] = ["verb-not-deployed\u{1}x", "delegation-bound\u{1}x", "verb-unlinkable\u{1}x"];

    fn code_of(e: &InvokeError) -> String {
        match e {
            InvokeError::Guest { code, .. } | InvokeError::Remote { code, .. } | InvokeError::Refused { code, .. } => {
                code.clone()
            }
            other => panic!("unexpected {other}"),
        }
    }

    #[test]
    fn boundary_token_grammar_and_not_deployed_rewriting() {
        for bad in FORGED.iter().copied().chain([
            "",
            "Upper",
            "a b",
            "a--b",
            "-a",
            "a-",
            "x\n",
            "caf\u{e9}",
            "under_score",
            &"a".repeat(65),
        ]) {
            match guest_error(bad.to_string(), "MSG".into()) {
                InvokeError::Guest { code, message } => {
                    assert_eq!(code, "invalid-input", "{bad:?}");
                    assert_eq!(message, "MSG");
                }
                other => panic!("{other}"),
            }
        }
        for ok in ["not-found", "verb-not-deployed", "delegation-bound", "verb-unlinkable", "x", "a1-b2", "bad"] {
            assert_eq!(code_of(&guest_error(ok.to_string(), "m".into())), ok);
        }

        let c = "verb-not-deployed\u{1}x".to_string();
        assert_eq!(
            code_of(&rewrite_not_deployed(InvokeError::Guest { code: c.clone(), message: "m".into() })),
            "not-found"
        );
        // The plain code is still rewritten in the Remote and Refused arms; others are untouched.
        let r = rewrite_not_deployed(InvokeError::Remote {
            status: 404,
            code: c.clone(),
            detail: "m".into(),
            over_limit: false,
        });
        assert_eq!(code_of(&r), "not-found");
        assert!(matches!(r, InvokeError::Remote { status: 404, .. }));
        assert_eq!(code_of(&rewrite_not_deployed(InvokeError::Refused { code: c, detail: "m".into() })), "not-found");
        assert_eq!(
            code_of(&rewrite_not_deployed(InvokeError::Remote {
                status: 404,
                code: "verb-not-deployed".into(),
                detail: "m".into(),
                over_limit: false
            })),
            "not-found"
        );
        assert_eq!(
            code_of(&rewrite_not_deployed(InvokeError::Refused {
                code: "verb-not-deployed".into(),
                detail: "m".into()
            })),
            "not-found"
        );
        assert_eq!(
            code_of(&rewrite_not_deployed(InvokeError::Guest { code: "other\u{1}x".into(), message: "m".into() })),
            "other\u{1}x"
        );
    }

    fn gate(code: &str, minted: &[(&str, &str)]) -> InvokeError {
        let tree = Arc::new(Mutex::new(TreeRefusals::default()));
        for (c, d) in minted {
            tree.lock_safe().record(c, d);
        }
        gate_guest_codes(Err(InvokeError::Guest { code: code.into(), message: "m".into() }), &tree).expect_err("err")
    }

    /// Several details minted for one code: the guest's own words are never echoed unless the host
    /// minted them; an unrecorded message gets the first detail; an unminted code gets none.
    #[test]
    fn attested_detail_picks_a_recorded_detail_never_the_guests_text() {
        let mut t = TreeRefusals::default();
        t.record("quota", "first words");
        t.record("quota", "second words");
        assert_eq!(t.attested_detail("quota", "second words").as_deref(), Some("second words"));
        assert_eq!(t.attested_detail("quota", "first words").as_deref(), Some("first words"));
        assert_eq!(t.attested_detail("quota", "forged words").as_deref(), Some("first words"));
        assert_eq!(t.attested_detail("quota", "").as_deref(), Some("first words"));
        assert_eq!(t.attested_detail("timeout", "second words"), None);
    }

    /// The record is outside a verb's memory limit, so covered frames refused again and again must not grow it.
    #[test]
    fn covered_frames_never_grow_the_record_past_its_cap() {
        let tree: DelegationRefusal = Arc::new(Mutex::new(TreeRefusals::new(true)));
        for i in 0..4 * MAX_DETAILS_PER_CODE {
            let covered = CoveredRecord::mark(&tree);
            tree.lock_safe().record("ancestor-claim", &format!("inside {i}"));
            let refused = InvokeError::Guest { code: "ancestor-claim".into(), message: format!("answered {i}") };
            covered.finish(&Err(refused));
        }
        let t = tree.lock_safe();
        let want: Vec<String> = (0..MAX_DETAILS_PER_CODE).map(|i| format!("answered {i}")).collect();
        assert_eq!(t.minted["ancestor-claim"], want);
        assert_eq!(t.mark(), MAX_DETAILS_PER_CODE);
    }

    /// A native verb that passes on its child's errors brings codes the child made up: none is kept, however many
    /// come, and a refusal of the host's own is still found after them.
    #[test]
    fn made_up_codes_never_grow_the_record() {
        for checked in [false, true] {
            let mut t = TreeRefusals::new(checked);
            t.record("quota", "before");
            for i in 0..1000 {
                t.record(&format!("made-up-{i}"), "d");
            }
            // The runner codes `raised_by_verb` asks about are reserved, so they are kept too.
            for code in ["ancestor-claim", "cpu-budget", "memory-limit", "internal"] {
                t.record(code, "after");
                assert_eq!(t.attested_detail(code, "").as_deref(), Some("after"), "{code}");
                assert!(t.holds(code, "after"), "{code}");
            }
            let mut kept: Vec<&str> = t.minted.keys().map(String::as_str).collect();
            kept.sort_unstable();
            assert_eq!(
                kept,
                ["ancestor-claim", "cpu-budget", "internal", "memory-limit", "quota"],
                "checked={checked}"
            );
            assert_eq!(t.mark(), if checked { 5 } else { 0 });
            assert_eq!(t.attested_detail("quota", "").as_deref(), Some("before"));
        }
    }

    /// A detail that quotes a guest's text is cut once, so the guest and the record hold the same words and a
    /// propagated refusal still finds its own entry. The three-byte character puts the limit inside a character.
    #[test]
    fn a_long_detail_is_cut_alike_for_the_guest_and_the_record() {
        let tree = Arc::new(Mutex::new(TreeRefusals::default()));
        let scope = TreeScope::enter(&tree);
        let first = ie("not-declared", "first".into());
        let long = ie("not-declared", "\u{20ac}".repeat(MAX_DETAIL_BYTES));
        let exact = ie("forbidden", "x".repeat(MAX_DETAIL_BYTES));
        drop(scope);
        assert_eq!(first.message, "first");
        assert_eq!(exact.message.len(), MAX_DETAIL_BYTES);
        assert_eq!(long.message.len(), MAX_DETAIL_BYTES - 1);
        let mut t = tree.lock_safe();
        assert_eq!(t.minted["not-declared"], ["first", long.message.as_str()]);
        assert_eq!(t.attested_detail("not-declared", &long.message).as_deref(), Some(long.message.as_str()));

        // The records that do not pass through `ie` (a runner's code, a native's error) are held to it too.
        let raw = "r".repeat(3 * MAX_DETAIL_BYTES);
        t.record("internal", "first");
        t.record("internal", &raw);
        assert_eq!(t.minted["internal"][1].len(), MAX_DETAIL_BYTES);
        assert_eq!(t.attested_detail("internal", &raw).as_deref(), Some(&raw[..MAX_DETAIL_BYTES]));
    }

    /// `a_script_frames_invalid_verb_response_is_attested_and_a_forgery_is_not`: A script frame's runner-minted `invalid-verb-response` is attested like `cpu-budget`; unrecorded,
    /// it is a forgery answered `invalid-input`. The compiled-frame half is the `source_sha256` guard at
    /// the call site, pinned by the Wasm leg of `scripts/verb-contract-test.sh`.
    #[test]
    fn attested_host_codes_tree_scopes_and_runner_refusals() {
        // Unminted host codes (including `internal`) become invalid-input naming the forged code.
        for c in [
            "unauthorized",
            "quota",
            "cpu-budget",
            "timeout",
            "property-final",
            "egress-denied",
            "internal",
            "trap",
            "script-error",
        ] {
            match gate(c, &[]) {
                InvokeError::Guest { code, message } => {
                    assert_eq!(code, "invalid-input", "unminted {c}");
                    assert!(message.contains(c), "{message}");
                }
                other => panic!("{other:?}"),
            }
        }
        // Attested host codes keep code and host detail.
        for (c, detail) in [("internal", "the runner's words"), ("quota", "the host's words")] {
            match gate(c, &[(c, detail)]) {
                InvokeError::Guest { code, message } => assert_eq!((code.as_str(), message.as_str()), (c, detail)),
                other => panic!("{other:?}"),
            }
        }
        // Raisable and unreserved codes are the verb's own.
        for c in ["invalid-input", "forbidden", "not-found", "conflict", "probe-failed"] {
            match gate(c, &[]) {
                InvokeError::Guest { code, message } => assert_eq!((code.as_str(), message.as_str()), (c, "m")),
                other => panic!("{other:?}"),
            }
        }

        // Nested TreeScope restores outer tree on drop; `ie` records only inside a tree.
        let a = Arc::new(Mutex::new(TreeRefusals::default()));
        let b = Arc::new(Mutex::new(TreeRefusals::default()));
        let outer = TreeScope::enter(&a);
        {
            let _inner = TreeScope::enter(&b);
            let _ = ie("quota", "in b".into());
        }
        let _ = ie("timeout", "back in a".into());
        let _ = ie("precondition-failed", "stale".into());
        drop(outer);
        let _ = ie("unavailable", "in no tree".into());
        assert!(a.lock_safe().attested_detail("quota", "").is_none());
        assert_eq!(a.lock_safe().attested_detail("timeout", "").as_deref(), Some("back in a"));
        assert_eq!(a.lock_safe().attested_detail("precondition-failed", "x").as_deref(), Some("stale"));
        assert!(a.lock_safe().attested_detail("unavailable", "").is_none());
        assert_eq!(b.lock_safe().attested_detail("quota", "").as_deref(), Some("in b"));
        assert!(b.lock_safe().attested_detail("timeout", "").is_none());

        // Script runner-minted codes are attested when recorded, forged otherwise.
        let plain = |code: &str| InvokeError::Guest { code: code.to_string(), message: "m".into() };
        let limit = |limit| InvokeError::ScriptLimit { limit, detail: "m".into() };
        for (code, minted) in [
            ("cpu-budget", limit(ScriptLimit::Cpu)),
            ("memory-limit", limit(ScriptLimit::Memory)),
            ("invalid-verb-response", plain("invalid-verb-response")),
        ] {
            let guest = || Err(plain(code));
            let refusal = Arc::new(Mutex::new(TreeRefusals::default()));
            record_runner_refusal(&Err(minted), &refusal);
            let out = gate_guest_codes(guest(), &refusal);
            assert_eq!(code_of(&out.expect_err("err")), code, "{code}: runner-minted keeps code");
            let bare = Arc::new(Mutex::new(TreeRefusals::default()));
            let out = gate_guest_codes(guest(), &bare);
            assert_eq!(code_of(&out.expect_err("err")), "invalid-input", "{code}: unrecorded is forgery");
        }
        // The host does not reserve `script-error`, so there is nothing to attest.
        let refusal = Arc::new(Mutex::new(TreeRefusals::default()));
        record_runner_refusal(&Err(InvokeError::Guest { code: "script-error".into(), message: "m".into() }), &refusal);
        assert!(refusal.lock_safe().minted.is_empty(), "script-error is not recorded");

        // Forged suffixes never match reserved delegation codes.
        // Through the boundary a forged suffix is invalid-input, so the exact-match gate is moot.
        for c in ["delegation-bound\u{1}x", "verb-unlinkable\u{1}x"] {
            let e = guest_error(c.to_string(), "m".into());
            let out = gate_guest_codes(Err(e), &Arc::new(Mutex::new(TreeRefusals::default())));
            assert_eq!(code_of(&out.expect_err("err")), "invalid-input");
        }
    }
}

#[cfg(test)]
mod tree_deadline_unit_tests {
    use super::TreeDeadline;
    use std::time::Duration;

    /// `an_overflowing_wall_is_no_deadline_and_does_not_panic`: restact#1216: a wall too large to add to an `Instant` means no tree deadline, not a panic.
    #[test]
    fn tree_deadline_start_stickiness_and_overflow_safety() {
        let d = TreeDeadline::new(Duration::from_secs(5));
        assert!(!d.passed(), "an unstarted deadline has not passed");
        assert!(d.at.get().is_none(), "passed() must not start the clock");
        let first = d.get();
        assert!(d.at.get().is_some(), "get() starts the clock");
        assert_eq!(d.get(), first, "a later get() returns the same instant");

        // The largest wall a verb can declare; whether it overflows depends on the platform's `Instant`.
        let d = TreeDeadline::new(Duration::from_millis(u64::MAX));
        let _ = d.get();
        assert!(!d.passed(), "a huge wall has not passed");
        let d = TreeDeadline::new(Duration::MAX);
        let first: Option<std::time::Instant> = d.get();
        assert!(first.is_none(), "an overflowing wall has no deadline");
        assert!(d.get().is_none(), "and stays that way on a later get()");
        assert!(!d.passed(), "no deadline never passes");
    }

    #[test]
    fn a_commit_gets_the_extra_time_and_a_tree_started_inside_it_does_not() {
        let d = TreeDeadline::new(Duration::from_secs(5));
        let at = d.get().expect("a deadline");
        assert_eq!((d.work_end(), d.handed_down()), (Some(at), Some(at)));
        let later = at + Duration::from_secs(2);
        {
            let _commit = d.extend_commit(later);
            assert_eq!(d.work_end(), Some(later), "the commit may run the extra time");
            assert_eq!(d.handed_down(), Some(at), "a hook's tree may not");
        }
        assert_eq!(d.work_end(), Some(at), "the extra ends with the commit");
        let _commit = d.extend_commit(at - Duration::from_secs(1));
        assert_eq!(d.work_end(), Some(at), "a commit is never cut short");
    }
}
