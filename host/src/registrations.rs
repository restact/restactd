//! Schedules + topic subscriptions as registered resources (ADR-0045 — the
//! ADR-0014 remainder).
//!
//! A **schedule** binds a recurrence (`intervalSeconds`) to a target action; a
//! **subscription** binds an event topic (an object path, optionally filtered by
//! event name) to a target action. Each firing is an ordinary invocation through
//! the `Executor` seam — so authorization, limits, quota metering, and process
//! isolation apply exactly as for an HTTP request — run under the REGISTRANT's
//! attenuated authority (`registrant_principal`: the owning subject only) and
//! billed to the registrant (ADR-0014).
//!
//! Resource shape: owner-scoped top-level collections (the `operations`
//! precedent) — `POST/GET /act/schedules`, `GET/DELETE /act/schedules/{id}`, and
//! the same under `/act/subscriptions`. Records persist in the store's
//! `registrations.json` and reload at startup, so a restart resumes firing
//! without bursting missed intervals (at most ONE catch-up firing per schedule).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::coordinator::Claim;
use crate::http_util::{problem, ItemId};
use crate::invoke::{random_op_suffix, run_wasm_blocking};
use crate::store::{now_unix, RegistrationRecord, Store};
use tracing::instrument::WithSubscriber as _;

use crate::sync::{LockExt, RwLockExt};
use crate::wasm_exec::{is_addressable_object_path, is_host_topic, registrant_principal, VerbKind};

/// A test hook awaited before the sweep reserves and claims each due schedule.
#[cfg(test)]
pub(crate) type SweepHook =
    Arc<dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

const WRITE_CAP_VAR: &str = "RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL";
const DEFAULT_WRITE_CAP: u32 = 4;

/// Parse `RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`: unset is 4, `0`/`off` disables, anything
/// other than a whole number is an `Err` naming the variable (a boot refusal).
pub(crate) fn parse_registration_writes_cap(raw: Option<&str>) -> Result<Option<u32>, String> {
    crate::principal_inflight::parse_cap(raw, WRITE_CAP_VAR, "writes", DEFAULT_WRITE_CAP)
}

/// Read the cap from the environment once at boot and echo it.
pub(crate) fn write_cap_from_env() -> Result<Option<u32>, String> {
    let cap = parse_registration_writes_cap(std::env::var(WRITE_CAP_VAR).ok().as_deref())?;
    tracing::info!(
        target: crate::telemetry::facade::TARGET_BOOT,
        "registration writes in flight per principal: {}",
        cap.map_or_else(|| "off".to_string(), |n| n.to_string())
    );
    Ok(cap)
}

/// The refusal for a principal already at its registration-write cap.
fn write_cap_problem(noun: &str) -> Response {
    problem(
        StatusCode::TOO_MANY_REQUESTS,
        "quota",
        "too many of this caller's schedule or subscription writes are running on this node; retry when one finishes"
            .into(),
        noun,
    )
}

/// The published registry map. Records are shared, so a writer's copy clones the keys and bumps the record pointers.
pub(crate) type LiveMap = HashMap<String, Arc<RegistrationRecord>>;

/// Live registration state: the in-memory registry the firing loops consult,
/// the persistence handle, and the env-configured bounds. One per host.
pub(crate) struct RegState {
    /// Persistence (the SAME store the executor uses, so `registrations.json`
    /// lands beside `deployments.json`).
    pub(crate) store: Arc<dyn Store>,
    /// The published registry, keyed by id; loaded from the store at startup. The lock is held only to clone or
    /// swap the `Arc` (ADR-0183), never across store I/O; every change goes through [`RegState::writer`].
    live: RwLock<Arc<LiveMap>>,
    /// Held by every writer from before its store I/O until it publishes, so writers never interleave.
    /// A runtime worker never takes it.
    writer: Mutex<()>,
    counter: AtomicU64,
    /// Resets that have run. A create whose checks are older than the newest one stores nothing.
    resets: AtomicU64,
    /// Per-subscription last-firing instants (the min-gap rate limit, the
    /// publish→fire→publish loop bound).
    pub(crate) sub_last_fired: Mutex<HashMap<String, std::time::Instant>>,
    /// `RESTACT_DISABLE_SCHEDULES` kill switch: registration → 501, no timer,
    /// discovery token omitted. (Subscriptions are killed by the existing
    /// `RESTACT_DISABLE_EVENTS`, which already stops all publishes.)
    pub(crate) schedules_enabled: bool,
    /// `RESTACT_SCHEDULE_MIN_INTERVAL_SECS` (default 10): the floor a
    /// registration's interval is validated against (denial-of-wallet bound).
    pub(crate) min_interval_secs: u64,
    /// `RESTACT_MAX_SCHEDULES` / `RESTACT_MAX_SUBSCRIPTIONS` (default 32):
    /// per-tenant caps on live registrations of each kind.
    pub(crate) max_schedules: usize,
    pub(crate) max_subscriptions: usize,
    /// `RESTACT_SUB_MIN_GAP_MS` (default 1000): minimum gap between two firings
    /// of ONE subscription; firings inside the gap are dropped (logged).
    pub(crate) sub_min_gap_ms: u64,
    /// The shared firing pool both loops hand their claimed firings to.
    pool: Arc<FiringPool>,
    /// `RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`: creates and deletes in flight per caller. Firings
    /// take no slot (the pool bounds them).
    write_slots: Arc<crate::principal_inflight::PrincipalInflight>,
    /// `RESTACT_REGISTRATION_ALLOW` (ADR-0045): who may create a registration; `None` is no limit.
    pub(crate) allow: Option<Vec<crate::policy::Subject>>,
    /// Test seam: awaited with a schedule's id just before the sweep reserves and claims it,
    /// outside every lock, so a test can change the registry between two claims of one sweep.
    #[cfg(test)]
    pub(crate) sweep_hook: Mutex<Option<SweepHook>>,
    /// Test seam: awaited with a new registration's id after its checks, before the writer mutex.
    #[cfg(test)]
    pub(crate) create_hook: Mutex<Option<SweepHook>>,
}

impl RegState {
    /// Production construction: env-configured bounds, registry reloaded from
    /// the store. `wasm_permits` is the boot-parsed `RESTACT_MAX_WASM_INFLIGHT`.
    pub(crate) fn from_env(store: Arc<dyn Store>, wasm_permits: u64) -> Self {
        let env_u64 = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d);
        let disabled = |k: &str| {
            std::env::var(k)
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
                .unwrap_or(false)
        };
        Self::new(
            store,
            !disabled("RESTACT_DISABLE_SCHEDULES"),
            env_u64("RESTACT_SCHEDULE_MIN_INTERVAL_SECS", 10),
            env_u64("RESTACT_MAX_SCHEDULES", 32) as usize,
            env_u64("RESTACT_MAX_SUBSCRIPTIONS", 32) as usize,
            env_u64("RESTACT_SUB_MIN_GAP_MS", 1000),
        )
        .with_firing_slots(firing_slots(wasm_permits))
    }

    #[cfg(test)]
    pub(crate) fn firing_slot_count(&self) -> usize {
        self.pool.slots
    }

    /// Replace the (empty) firing pool with one of `slots` slots.
    pub(crate) fn with_firing_slots(mut self, slots: usize) -> Self {
        self.pool = FiringPool::new(slots);
        self
    }

    /// Replace the per-principal write cap (`None` = uncapped). Anonymous callers are never capped here:
    /// under authentication they cannot mutate, and with none configured everyone is anonymous.
    pub(crate) fn with_write_cap(mut self, cap: Option<u32>) -> Self {
        self.write_slots = Arc::new(crate::principal_inflight::PrincipalInflight::new(cap, None));
        self
    }

    /// Set the operator's registration list, as boot read it.
    pub(crate) fn with_allow(mut self, allow: Option<Vec<crate::policy::Subject>>) -> Self {
        self.allow = allow;
        self
    }

    pub(crate) fn new(
        store: Arc<dyn Store>,
        schedules_enabled: bool,
        min_interval_secs: u64,
        max_schedules: usize,
        max_subscriptions: usize,
        sub_min_gap_ms: u64,
    ) -> Self {
        let live: LiveMap =
            store.registrations().unwrap_or_default().into_iter().map(|r| (r.id.clone(), Arc::new(r))).collect();
        Self {
            store,
            live: RwLock::new(Arc::new(live)),
            writer: Mutex::new(()),
            counter: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            sub_last_fired: Mutex::new(HashMap::new()),
            schedules_enabled,
            min_interval_secs,
            max_schedules,
            max_subscriptions,
            sub_min_gap_ms,
            pool: FiringPool::new(FIRING_SLOTS),
            write_slots: Arc::new(crate::principal_inflight::PrincipalInflight::new(Some(DEFAULT_WRITE_CAP), None)),
            allow: None,
            #[cfg(test)]
            sweep_hook: Mutex::new(None),
            #[cfg(test)]
            create_hook: Mutex::new(None),
        }
    }

    /// The registry as last published. A reader works on this copy without a lock and may see the map from
    /// before a writer that is still running; every writer publishes before it answers.
    pub(crate) fn snapshot(&self) -> Arc<LiveMap> {
        self.live.read_safe().clone()
    }

    /// Take the writer mutex. Blocks the thread, so call it from a blocking closure, never a runtime worker. Private
    /// so that rule can be audited in this file.
    fn writer(&self) -> RegWriter<'_> {
        RegWriter { regs: self, _guard: self.writer.lock_safe() }
    }

    /// Test seam: hold the writer mutex, as a writer parked in its store I/O does.
    #[cfg(test)]
    pub(crate) fn test_hold_writer(&self) -> impl Sized + '_ {
        self.writer()
    }

    /// Test seam: whether a writer could start now, asked from a hook that must not block on the mutex.
    #[cfg(test)]
    pub(crate) fn test_writer_is_free(&self) -> bool {
        self.writer.try_lock().is_ok()
    }

    /// Test seam: insert or replace a registration as a writer would, with no store write.
    #[cfg(test)]
    pub(crate) fn test_insert(&self, rec: RegistrationRecord) {
        self.writer().insert(rec);
    }

    /// Test seam: drop a registration from the published map only.
    #[cfg(test)]
    pub(crate) fn test_remove(&self, id: &str) {
        self.writer().remove(id);
    }

    /// Test seam: empty the published map only.
    #[cfg(test)]
    pub(crate) fn test_clear(&self) {
        self.writer().publish(LiveMap::new());
    }

    /// Test seam: keep the registrations `keep` names, in the published map only.
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn test_retain(&self, mut keep: impl FnMut(&str) -> bool) {
        let w = self.writer();
        let mut next = (*w.current()).clone();
        next.retain(|id, _| keep(id));
        w.publish(next);
    }

    /// Test seam: change one registration in the published map only.
    #[cfg(test)]
    pub(crate) fn test_update(&self, id: &str, change: impl FnOnce(&mut RegistrationRecord)) {
        let w = self.writer();
        let mut rec = (**w.current().get(id).expect("the registration is live")).clone();
        change(&mut rec);
        w.insert(rec);
    }

    /// Resolves once every enqueued firing has finished (test seam: the loops no longer
    /// await their firings).
    #[cfg(test)]
    pub(crate) async fn firings_idle(&self) {
        while !self.pool.is_idle() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// Whether a firing is queued or running (test seam).
    #[cfg(test)]
    pub(crate) fn firings_pending(&self) -> bool {
        !self.pool.is_idle()
    }

    /// Firings claimed, or being claimed, that have not started.
    pub(crate) fn firings_waiting(&self) -> usize {
        let g = self.pool.inner.lock_safe();
        g.waiting_total + g.starting
    }

    /// The host is about to exit: start and claim no more firings. Returns how many that were claimed will not run.
    pub(crate) fn close_firings(&self) -> usize {
        let mut g = self.pool.inner.lock_safe();
        g.closed = true;
        g.waiting_total + g.starting
    }

    fn next_id(&self, kind: &str) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        // Monotonic counter for uniqueness + an unguessable suffix so ids can't
        // be enumerated (the async-operation id rule, M3).
        format!("{}-{}-{}", if kind == "schedule" { "sch" } else { "sub" }, n, random_op_suffix())
    }
}

/// When `rec` next fires: one interval after its last firing (or after creation, before the
/// first). `None` for a subscription and a malformed schedule.
fn due_at(rec: &RegistrationRecord) -> Option<u64> {
    if rec.kind != "schedule" {
        return None;
    }
    rec.interval_seconds.map(|i| rec.last_fired_unix.saturating_add(i))
}

/// Render a record as its public JSON representation.
fn record_json(rec: &RegistrationRecord) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": rec.id,
        "kind": rec.kind,
        "owner": rec.owner,
        "target": rec.target,
        "createdAt": rec.created_at_unix,
    });
    if let Some(i) = rec.interval_seconds {
        v["intervalSeconds"] = i.into();
    }
    if let Some(t) = &rec.topic {
        v["topic"] = t.clone().into();
    }
    if let Some(e) = &rec.event {
        v["event"] = e.clone().into();
    }
    // A new interval schedule is stored with last_fired = createdAt, so "has fired" means a later
    // time; a firing in the creation second stays hidden, which the interval floor prevents
    // (ADR-0146).
    let fired = rec.last_fired_unix > rec.created_at_unix;
    if rec.kind == "schedule" && fired {
        v["lastFiredAt"] = rec.last_fired_unix.into();
    }
    render_outcome(rec, &mut v);
    v
}

/// The firing-outcome members of a registration's representation (restact#1002): `lastOutcome`,
/// `lastError {code, at}`, `consecutiveFailures`, and, for a schedule only, the computed
/// `nextFireAt`. All are host-written and read-only. This is the one place they are rendered.
fn render_outcome(rec: &RegistrationRecord, v: &mut serde_json::Value) {
    let o = &rec.outcome;
    if let Some(last) = &o.last {
        v["lastOutcome"] = last.clone().into();
        v["consecutiveFailures"] = o.consecutive_failures.into();
        if let Some(code) = &o.error_code {
            v["lastError"] = serde_json::json!({ "code": code, "at": o.error_at });
        }
    }
    // Computed, never stored: one interval after the last firing (creation, before the first).
    if let Some(t) = due_at(rec) {
        v["nextFireAt"] = t.into();
    }
}

/// The writer mutex held: the one place the published map changes. The map cannot move while this guard is
/// alive, so a writer reads [`RegWriter::current`], does its store I/O, then publishes the next map (ADR-0183).
struct RegWriter<'a> {
    regs: &'a RegState,
    _guard: std::sync::MutexGuard<'a, ()>,
}

impl RegWriter<'_> {
    fn current(&self) -> Arc<LiveMap> {
        self.regs.snapshot()
    }

    /// Swap in `next`. The snapshot lock is held for the pointer swap only: the previous map is freed after
    /// the guard is released, so a reader never waits behind that free.
    fn publish(&self, next: LiveMap) {
        let next = Arc::new(next);
        let old = std::mem::replace(&mut *self.regs.live.write_safe(), next);
        drop(old);
    }

    /// Publish the current map with `rec` inserted or replaced.
    fn insert(&self, rec: RegistrationRecord) {
        let mut next = (*self.current()).clone();
        next.insert(rec.id.clone(), Arc::new(rec));
        self.publish(next);
    }

    /// Publish the current map without `id`.
    fn remove(&self, id: &str) {
        let mut next = (*self.current()).clone();
        next.remove(id);
        self.publish(next);
    }

    /// Publish what the store holds. The mutex covers the read and the swap, so an older read is never published
    /// over a later create or delete.
    fn reload(&self) -> std::io::Result<()> {
        let recs = self.regs.store.registrations()?;
        let fresh: LiveMap = recs.into_iter().map(|r| (r.id.clone(), Arc::new(r))).collect();
        self.regs.sub_last_fired.lock_safe().retain(|id, _| fresh.contains_key(id));
        self.publish(fresh);
        Ok(())
    }
}

/// Record one firing's outcome on registration `id` (restact#1002): `outcome` is `ok`, `error` or
/// `skipped`, `code` the reserved code of the latter two, and `started_at` the firing's start
/// (claim) time, not its finish time. The pool can finish one owner's firings out of order, so an
/// outcome older than the newest applied one is ignored. A single-node store decides here and
/// writes only when the persisted record changes (see [`crate::store::RegOutcome::apply`]). A
/// store shared by several nodes (`decides_outcomes`) is sent every outcome and decides in one
/// statement, because this node's copy of the record can be stale; the row it answers with
/// replaces the copy. A missing id is a no-op, never an insert; the writer mutex is held across
/// the store write, as DELETE holds it across its removal, so a deleted registration is never
/// resurrected. A failed store write leaves the copy as it was, so the next firing tries again.
pub(crate) fn record_outcome(state: &Arc<AppState>, id: &str, started_at: u64, outcome: &str, code: Option<&str>) {
    let w = state.regs.writer();
    let map = w.current();
    let Some(cur) = map.get(id) else { return };
    let store = &state.regs.store;
    let warn = |e: std::io::Error, rec: &RegistrationRecord| {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_REGISTRATIONS,
            "[{} {}] its outcome could not be stored: {e}",
            rec.kind, rec.id
        );
    };
    if store.decides_outcomes() {
        match store.record_registration_outcome(cur, started_at, outcome, code) {
            Ok(Some(row)) => {
                let mut next = (**cur).clone();
                next.outcome = row;
                w.insert(next);
            }
            Ok(None) => {}
            Err(e) => warn(e, cur),
        }
        return;
    }
    let mut next = (**cur).clone();
    if next.outcome.apply(started_at, outcome, code) {
        if let Err(e) = store.record_registration_outcome(&next, started_at, outcome, code) {
            warn(e, cur);
            return;
        }
    }
    w.insert(next);
}

/// The target must resolve to a deployed **action** (firings are side-effecting). Reads no store.
fn validate_target_shape(state: &AppState, target: &str, noun: &str) -> Result<(), Box<Response>> {
    let (target_obj, _) = crate::wasm_exec::split_route(target);
    if !target_obj.is_empty() && !is_addressable_object_path(target_obj) {
        return Err(Box::new(problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            if target_obj.len() > crate::wasm_exec::MAX_OBJECT_PATH_BYTES {
                crate::wasm_exec::path_cap_detail()
            } else {
                "the target's object path is not addressable".into()
            },
            noun,
        )));
    }
    let note = crate::invoke::lookup_note(state);
    match state.exec.resolve_kind(target) {
        None => Err(Box::new(crate::invoke::miss_response(state, note, noun).unwrap_or_else(|| {
            problem(
                StatusCode::BAD_REQUEST,
                "invalid-input",
                format!("target '{target}' does not resolve to a deployed verb"),
                noun,
            )
        }))),
        Some(VerbKind::Function) => Err(Box::new(problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("target '{target}' is a function; a {noun} target must be an action"),
            noun,
        ))),
        Some(VerbKind::Action) => Ok(()),
    }
}

/// The SYNTHESIZED registrant principal must pass the target's execute policy, checked against the
/// attenuated subject-only authority each firing will actually run with, so registration accurately
/// predicts firing (a role-gated target is refused here rather than silently never firing). A
/// `readers:` matcher reads the store: call this on the blocking pool under a read permit. Answers the owner of the
/// definition it checked, so the caller pins what the execute check read (ADR-0197).
fn execute_refusal(state: &AppState, target: &str, registrant: &Principal, noun: &str) -> Result<String, Response> {
    // `readers:` is evaluated for the registrant's subject-only
    // attenuated principal (ADR-0110): a read only a role/group/scope/
    // claim grants does not carry, and the registration is refused.
    let readers_resolver = crate::executors::ExecutorReaders(state.exec.as_ref());
    let note = crate::invoke::lookup_note(state);
    let policy = state.exec.verb_policy(target);
    // No policy refuses below, so a look-up that does not count is answered before that.
    if let Some(resp) = policy.is_none().then(|| crate::invoke::miss_response(state, note, noun)).flatten() {
        return Err(resp);
    }
    let decision = policy.as_ref().map_or(crate::policy::Decision::Refuses, |p| {
        p.allows(crate::policy::Action::Execute, registrant, &readers_resolver)
    });
    if decision == crate::policy::Decision::Unknown {
        return Err(crate::http_util::invoke_error_to_problem(noun, crate::wasm_exec::undecided_error()));
    }
    let owner = match policy.filter(|_| decision.admits()) {
        Some(p) => p.owner,
        None => {
            return Err(problem(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!(
                    "the registrant's attenuated authority (subject only) may not execute \
                     '{target}'; each firing runs with that authority, so this registration \
                     would never fire"
                ),
                noun,
            ))
        }
    };
    // A firing meets the trusted-authors rule too (ADR-0227), so a target it refuses is refused here.
    let runs = state.exec.verb_info(target).is_none_or(|vi| {
        crate::policy::trusted_author_admits(state.exec.trusted_authors(), registrant, &vi.author_facts())
    });
    if !runs {
        let detail = "the target's code was saved neither by you nor by an author this server trusts, so this \
                      registration would never fire";
        return Err(problem(StatusCode::FORBIDDEN, "forbidden", detail.to_string(), noun));
    }
    Ok(owner)
}

impl RegState {
    /// The registry's part of the operator clean-reset (ADR-0047): `wipe` runs under the writer mutex, so no row is
    /// written during it. A failed wipe leaves the registry as the store holds it, or unchanged if unreadable.
    pub(crate) fn wipe_under_writer<T, E>(&self, wipe: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let w = self.writer();
        // Counted before and after: a create that read the count before or during the wipe is refused. A wipe that
        // panics is counted once, which refuses a create that read the count before it.
        self.resets.fetch_add(1, Ordering::Relaxed);
        let wiped = wipe();
        self.resets.fetch_add(1, Ordering::Relaxed);
        if wiped.is_ok() {
            // Rows are deleted through this handle too: tests give the registry a store apart from the executor's.
            for id in w.current().keys() {
                let _ = self.store.delete_registration(id);
            }
            w.publish(LiveMap::new());
            self.sub_last_fired.lock_safe().clear();
        } else if let Err(e) = w.reload() {
            // Keeping them fires nothing the store does not hold: each firing checks its row.
            tracing::error!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "the registrations could not be read after a failed reset; the ones in memory stay until the next reload: {e}"
            );
        }
        wiped
    }

    /// Test seam: the registry's part of a reset whose wipe succeeds.
    #[cfg(test)]
    pub(crate) fn clear(&self) {
        let _ = self.wipe_under_writer(|| Ok::<(), ()>(()));
    }

    /// Reconcile the live registry from the shared store (ADR-0050 cross-node control
    /// plane): a peer node that registered/deleted a schedule or subscription `pg_notify`s
    /// `restact_registrations`; this node's registration LISTEN loop calls this so its
    /// `live` set converges. Without it a schedule registered on a peer is invisible here
    /// (it can't fail over to this node). Best-effort — a store error leaves `live`
    /// unchanged and is logged.
    // Driven by the PostgreSQL registration listener; unused in a default build.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(crate) fn reload_from_store(&self) {
        if let Err(e) = self.writer().reload() {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "{} reload_failed err={e}",
                crate::telemetry::facade::LOG_PG_REGISTRATIONS
            );
        }
    }
}

/// Only a delete frees a slot, so unlike a compute-budget 429 there is no retry hint.
fn cap_reached_problem(cap: usize, noun: &str) -> Response {
    let mut resp = problem(
        StatusCode::TOO_MANY_REQUESTS,
        "quota",
        format!("the per-owner cap of {cap} {noun} is reached; delete one first"),
        noun,
    );
    resp.headers_mut().remove(axum::http::header::RETRY_AFTER);
    resp
}

/// POST /act/schedules | /act/subscriptions — register (ADR-0045). M3: a mutation,
/// so anonymous is refused once any auth is configured.
async fn create_registration(
    state: Arc<AppState>,
    kind: &'static str,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let noun = if kind == "schedule" { "schedules" } else { "subscriptions" };
    let (principal, deleg) = match crate::authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // An anonymous mutation is a 401 with the body unparsed.
    if let Some(resp) = crate::deny_anonymous_mutation(&state, &principal, &Method::POST) {
        return resp;
    }
    if kind == "schedule" && !state.regs.schedules_enabled {
        return problem(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported-feature",
            "server schedules are disabled (RESTACT_DISABLE_SCHEDULES)".into(),
            noun,
        );
    }
    if kind == "subscription" && !state.events_enabled {
        return problem(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported-feature",
            "eventing is disabled (RESTACT_DISABLE_EVENTS), so subscriptions cannot fire".into(),
            noun,
        );
    }
    // A JSON body that repeats a member name is refused after the disabled-surface answers
    // and before any authority decision.
    if let Some(resp) = crate::strict_json::repeat_refusal(&body, noun) {
        return resp;
    }
    // ADR-0092 D4: schedule/subscription registration is never permitted for a
    // sub-token — a leaked sub-token would otherwise let its holder register a
    // trigger that later fires as the FULL-AUTHORITY minting registrant
    // (`registrant_principal` reconstructs from just the stored owner subject,
    // with no scope memory), defeating the credential's attenuation entirely.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, noun) {
        return resp;
    }
    // ADR-0109 D5: registering standing work is a change, refused to a read-only
    // grant. Under a write grant it is not refused (PX-5: that is the consumer's).
    if let Some(resp) = crate::delegation::deny_change(&deleg, &Method::POST, noun) {
        return resp;
    }
    // ADR-0045: the operator's list, asked at the create alone; a firing, list, read or delete never asks.
    if !crate::policy::allow_list_admits(state.regs.allow.as_deref(), &principal) {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "registering schedules and subscriptions is limited to the accounts the operator allows \
             (RESTACT_REGISTRATION_ALLOW)"
                .into(),
            noun,
        );
    }
    // The slot is taken without waiting, before any store work, and moves into the blocking closure below
    // so it is held for the write's real duration even if the client goes away.
    let Ok(write_slot) = state.regs.write_slots.try_slot(&state, &principal) else {
        return write_cap_problem(noun);
    };
    let v: serde_json::Value = match crate::strict_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return problem(StatusCode::BAD_REQUEST, "invalid-input", format!("invalid JSON: {e}"), noun),
    };
    // Strict body: only this kind's members, each of its type. An unknown or server-owned member
    // (`id`, `createdAt`, `lastFiredAt`, `lastOutcome`, ...) is refused, never ignored.
    let allowed: &[&str] =
        if kind == "schedule" { &["target", "intervalSeconds"] } else { &["target", "topic", "event"] };
    let Some(members) = v.as_object() else {
        return problem(StatusCode::BAD_REQUEST, "invalid-input", "the body must be a JSON object".into(), noun);
    };
    if let Some(k) = members.keys().find(|k| !allowed.contains(&k.as_str())) {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("'{}' is not a member of a {kind} registration", crate::egress::escape_field(k)),
            noun,
        );
    }
    for (name, ok) in [
        ("target", members.get("target").map(|t| t.is_string())),
        ("topic", members.get("topic").map(|t| t.is_string())),
        ("event", members.get("event").map(|t| t.is_string())),
        ("intervalSeconds", members.get("intervalSeconds").map(|t| t.is_u64())),
    ] {
        if ok == Some(false) {
            let want = match name {
                "intervalSeconds" => "a non-negative integer",
                _ => "a string",
            };
            return problem(StatusCode::BAD_REQUEST, "invalid-input", format!("'{name}' must be {want}"), noun);
        }
    }
    let target = match v.get("target").and_then(|t| t.as_str()) {
        Some(t) if !t.is_empty() => crate::registry::join_verb_alias(t).into_owned(),
        _ => {
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid-input",
                "'target' (a verb route) is required".into(),
                noun,
            )
        }
    };
    let owner = principal.label().to_string();
    let registrant = registrant_principal(&owner);
    // Read before the checks below: a reset that runs after them refuses the create at the writer mutex.
    let resets = state.regs.resets.load(Ordering::Relaxed);
    if let Err(resp) = validate_target_shape(&state, &target, noun) {
        return *resp;
    }

    let (interval_seconds, topic, event) = if kind == "schedule" {
        let secs = match v.get("intervalSeconds").and_then(|s| s.as_u64()) {
            Some(s) => s,
            None => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "'intervalSeconds' (a positive integer) is required".into(),
                    noun,
                )
            }
        };
        if secs < state.regs.min_interval_secs {
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid-input",
                format!("intervalSeconds={secs} is below the server floor {}", state.regs.min_interval_secs),
                noun,
            );
        }
        (Some(secs), None, None)
    } else {
        let topic = match v.get("topic").and_then(|t| t.as_str()).map(crate::wasm_exec::without_leading_slash) {
            // Host lifecycle topics (`@host/…`, ADR-0048) are subscribable but
            // never guest-publishable — consume-only by construction.
            Some(t) if is_addressable_object_path(t) || is_host_topic(t) => t.to_string(),
            Some(t) => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    if t.len() > crate::wasm_exec::MAX_OBJECT_PATH_BYTES {
                        crate::wasm_exec::path_cap_detail()
                    } else {
                        format!("'{t}' is not an addressable topic (object path)")
                    },
                    noun,
                )
            }
            None => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "'topic' (an object path) is required".into(),
                    noun,
                )
            }
        };
        let event = v.get("event").and_then(|e| e.as_str()).map(String::from);
        (None, Some(topic), event)
    };

    // One read permit and one blocking hop cover every store read of the create, taken before the first
    // (ADR-0175): the execute check's `readers:` matchers and a subscription's two topic checks. A full
    // limiter refuses here, so a flood of creates cannot park runtime workers on the store.
    let permit = match state.acquire_read(&principal, noun).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (st, tgt, reg, req, topic_to_check) = (
        state.clone(),
        target.clone(),
        registrant.clone(),
        principal.clone(),
        // ADR-0110 D2: the topic must exist and be readable. Host topics (`@host/…`) have no backing
        // object; the anonymous refusal above is their registration-side gate.
        topic.clone().filter(|t| !is_host_topic(t)),
    );
    let refusal = crate::invoke::run_blocking_read(permit, move || -> Result<Option<String>, Response> {
        // The owner whose definition the registration chose, read once by the execute check (ADR-0197).
        let chosen = Some(execute_refusal(&st, &tgt, &reg, noun)?);
        let Some(t) = topic_to_check else { return Ok(chosen) };
        // Stage 1, against the REQUESTER: the answer SSE subscribe and `GET`
        // already give, identical for absent and unreadable (no new oracle). A store
        // fault is a 503, never that answer.
        match st.exec.object_directly_readable_checked(&t, &req) {
            Ok(true) => {}
            Ok(false) => {
                return Err(problem(StatusCode::NOT_FOUND, "not-found", format!("no readable topic at '{t}'"), noun))
            }
            Err(e) => return Err(crate::data_plane::read_fault_problem(noun, e)),
        }
        // Stage 2, against the attenuated REGISTRANT (subject only): the
        // authority every delivery will be checked with. Runs only for a
        // requester who passed stage 1, so it discloses nothing.
        match st.exec.object_directly_readable_checked(&t, &reg) {
            Ok(true) => Ok(chosen),
            Ok(false) => Err(problem(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!(
                    "the registrant's subject-only authority cannot read '{t}'; every delivery \
                     is checked against that authority, so this subscription would never deliver"
                ),
                noun,
            )),
            Err(e) => Err(crate::data_plane::read_fault_problem(noun, e)),
        }
    })
    .await;
    let target_owner = match refusal {
        Ok(Ok(chosen)) => chosen,
        Ok(Err(resp)) => return resp,
        Err(_) => return crate::data_plane::store_fault_problem(noun),
    };

    // Per-tenant cap (the denial-of-wallet bound on standing registrations).
    let cap = if kind == "schedule" { state.regs.max_schedules } else { state.regs.max_subscriptions };
    // ADR-0109 D6 b: a registration follows its grant -- the grant of a
    // delegated request, or (D6 c, "the actor's own registrations") the grant
    // that stamps the target when the registrant IS that grant's actor acting
    // with its own credential. Server-side only; it is never in the
    // representation.
    let grant = match &deleg {
        Some(d) => Some(d.grant.clone()),
        None => {
            let note = crate::invoke::lookup_note(&state);
            let info = state.exec.verb_info(&target);
            // Without the definition the grant it carries is unknown.
            if let Some(resp) = info.is_none().then(|| crate::invoke::miss_response(&state, note, noun)).flatten() {
                return resp;
            }
            info.and_then(|i| i.elevated).filter(|st| st.actor == principal.label()).map(|st| st.grant)
        }
    };
    let now = now_unix();
    let rec = RegistrationRecord {
        id: state.regs.next_id(kind),
        kind: kind.to_string(),
        owner,
        target,
        interval_seconds,
        topic,
        event,
        created_at_unix: now,
        // A schedule's first firing is one interval AFTER registration (not
        // immediately), so registering is never itself an invocation. Both fields read one
        // clock sample: a second boundary between two reads would show `lastFiredAt` before any firing.
        last_fired_unix: now,
        grant,
        target_owner,
        outcome: Default::default(),
    };
    #[cfg(test)]
    {
        let hook = state.regs.create_hook.lock_safe().clone();
        if let Some(h) = hook {
            h(rec.id.clone()).await;
        }
    }
    // The cap count, the store write, the publish, the peer notify and the audit line are one step on
    // the blocking pool, so a dropped request still completes and logs it once. The writer mutex makes the
    // count and the publish atomic, so concurrent creates cannot both pass at cap minus one. A create already
    // at its cap is refused from the snapshot before the mutex, so a flood of refusals never queues behind a
    // writer. The lock order is the delete's and the claim's (writer mutex, then the store's own).
    // The count only covers this node: on a store shared by several nodes the database decides the
    // cap in the write's own transaction, so a peer this node has not heard from cannot be exceeded.
    let (st, r, noun_s) = (state.clone(), rec.clone(), noun.to_string());
    // `None`: a reset ran since the checks. `Some(false)`: the owner is at the cap.
    let done = crate::invoke::run_store_blocking(move || -> Result<Option<bool>, std::io::Error> {
        let _slot = write_slot;
        // The reset may have removed what the checks read (ADR-0047).
        let reset_since = || st.regs.resets.load(Ordering::Relaxed) != resets;
        let owned = |live: &LiveMap| live.values().filter(|x| x.kind == r.kind && x.owner == r.owner).count();
        if owned(&st.regs.snapshot()) >= cap {
            return Ok((!reset_since()).then_some(false));
        }
        let w = st.regs.writer();
        if reset_since() {
            return Ok(None);
        }
        if owned(&w.current()) >= cap {
            return Ok(Some(false));
        }
        if !st.regs.store.create_registration(&r, cap)? {
            return Ok(Some(false));
        }
        w.insert(r.clone());
        drop(w);
        // Tell peer nodes to reload their live registry (ADR-0050); no-op single-node, so the
        // schedule/subscription is known cluster-wide and can fail over.
        st.coordinator.notify_registration_change();
        crate::access_log("POST", &format!("/act/{noun_s}"), &r.owner, StatusCode::CREATED);
        Ok(Some(true))
    })
    .await
    .unwrap_or_else(|e| {
        Err(std::io::Error::other(crate::http_util::task_failed!(
            crate::telemetry::facade::TARGET_REGISTRATIONS,
            "registration",
            e
        )))
    });
    match done {
        Ok(Some(true)) => {}
        Ok(Some(false)) => return cap_reached_problem(cap, noun),
        Ok(None) => return crate::admin::reset_refusal(noun),
        // The raw store error can carry an absolute data-dir path and an operator remediation
        // ("restore … from a backup"); neither belongs in a caller-facing response body, so it takes
        // the generic-body treatment `management.rs`'s deploy paths have.
        Err(e) => {
            // The outcome is unknown and each create gets a new id, so a repeat can leave two registrations firing.
            let retry = crate::wasm_exec::Retry::Withheld;
            return crate::management::store_error_problem(
                "persist a schedule/subscription",
                &e.to_string(),
                retry,
                noun,
            );
        }
    }
    (StatusCode::CREATED, [(header::LOCATION, format!("/act/{noun}/{}", rec.id))], axum::Json(record_json(&rec)))
        .into_response()
}

/// GET /act/schedules | /act/subscriptions — the CALLER's own registrations
/// (owner-scoped, like async operations; no cross-tenant enumeration).
async fn list_registrations(state: Arc<AppState>, kind: &'static str, headers: HeaderMap) -> Response {
    let noun = if kind == "schedule" { "schedules" } else { "subscriptions" };
    let (principal, _) = match crate::authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0092 D4: no per-object prefix to confine a sub-token to — see the
    // module doc / the `create_registration` gate above for the same rule.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, noun) {
        return resp;
    }
    // #980: with auth configured every anonymous caller shares the label
    // "anonymous", so none of them owns a registration: an empty list, no registry read.
    if state.is_anonymous_under_auth(&principal) {
        return axum::Json(serde_json::json!({ noun: Vec::<serde_json::Value>::new() })).into_response();
    }
    // The snapshot is a pointer clone under a lock held only for the clone, but the filter and sort walk every registration on the node, so the
    // read runs on the blocking pool under a read permit like the other listings (ADR-0175).
    let permit = match state.acquire_read(&principal, noun).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (st, owner) = (state.clone(), principal.label().to_string());
    let items = crate::invoke::run_blocking_read(permit, move || {
        let mut items: Vec<serde_json::Value> = st
            .regs
            .snapshot()
            .values()
            .filter(|r| r.kind == kind && r.owner == owner)
            .map(|r| record_json(r))
            .collect();
        items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        items
    })
    .await;
    let Ok(items) = items else {
        return crate::data_plane::store_fault_problem(noun);
    };
    axum::Json(serde_json::json!({ noun: items })).into_response()
}

/// GET/HEAD/DELETE /act/{schedules|subscriptions}/{id} — owner-scoped; anyone else
/// (and a missing id) gets 404 (absent-indistinguishable, no enumeration oracle).
async fn registration_item(
    state: Arc<AppState>,
    kind: &'static str,
    method: Method,
    headers: HeaderMap,
    id: String,
) -> Response {
    let noun = if kind == "schedule" { "schedules" } else { "subscriptions" };
    let (principal, deleg) = match crate::authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0092 D4: no per-object prefix to confine a sub-token to — see the
    // module doc / the `create_registration` gate above for the same rule.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, noun) {
        return resp;
    }
    // ADR-0109 D5: deleting a registration is a change; reading one is not.
    if let Some(resp) = crate::delegation::deny_change(&deleg, &method, noun) {
        return resp;
    }
    if let Some(resp) = crate::deny_anonymous_mutation(&state, &principal, &method) {
        return resp;
    }
    // A delete takes its slot before the registry lookup, so a refusal never waits on anything. The slot
    // moves into the blocking closure below.
    let write_slot = if method == Method::DELETE {
        match state.regs.write_slots.try_slot(&state, &principal) {
            Ok(slot) => slot,
            Err(()) => return write_cap_problem(noun),
        }
    } else {
        None
    };
    // #980: an anonymous caller owns no registration under auth (the same 404 as a
    // missing id), without consulting the registry. DELETE was refused 401 above.
    let owned = if state.is_anonymous_under_auth(&principal) {
        None
    } else {
        // A snapshot lookup waits on no writer, so a DELETE needs no hop for it and a GET or HEAD keeps
        // only its read permit (ADR-0175).
        let (st, rid, label) = (state.clone(), id.clone(), principal.label().to_string());
        let lookup =
            move || st.regs.snapshot().get(&rid).filter(|r| r.kind == kind && r.owner == label).map(|r| (**r).clone());
        if method == Method::DELETE {
            lookup()
        } else {
            match state.acquire_read(&principal, noun).await {
                Ok(permit) => match crate::invoke::run_blocking_read(permit, lookup).await {
                    Ok(r) => r,
                    Err(_) => return crate::data_plane::store_fault_problem(noun),
                },
                Err(resp) => return resp,
            }
        }
    };
    let Some(rec) = owned else {
        return problem(StatusCode::NOT_FOUND, "not-found", format!("no such {kind}"), noun);
    };
    match method {
        Method::GET | Method::HEAD => axum::Json(record_json(&rec)).into_response(),
        Method::DELETE => {
            // The store row and the live entry go under the writer mutex, so a schedule
            // sweep's claim (which holds it too) cannot write the row back after this.
            // The whole block runs on the blocking pool: the delete writes, and the notify is a
            // database call on PostgreSQL. The audit line is inside it, so a dropped request still
            // logs the delete once.
            let (st, rid, label, path) =
                (state.clone(), rec.id.clone(), principal.label().to_string(), format!("/act/{noun}/{id}"));
            let done = crate::invoke::run_store_blocking(move || -> std::io::Result<()> {
                let _slot = write_slot;
                {
                    let w = st.regs.writer();
                    st.regs.store.delete_registration(&rid)?;
                    w.remove(&rid);
                }
                st.regs.sub_last_fired.lock_safe().remove(&rid);
                // Propagate the removal to peer nodes (ADR-0050); no-op single-node.
                st.coordinator.notify_registration_change();
                crate::access_log("DELETE", &path, &label, StatusCode::NO_CONTENT);
                Ok(())
            })
            .await
            .unwrap_or_else(|e| {
                Err(std::io::Error::other(crate::http_util::task_failed!(
                    crate::telemetry::facade::TARGET_REGISTRATIONS,
                    "registration",
                    e
                )))
            });
            // Same generic-body treatment as the create path above.
            if let Err(e) = done {
                let retry = crate::wasm_exec::Retry::of(&e);
                return crate::management::store_error_problem(
                    "remove a schedule/subscription",
                    &e.to_string(),
                    retry,
                    noun,
                );
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => crate::http_util::not_allowed(ITEM_METHODS),
    }
}

// One method list per route shape: OPTIONS and the 405 `Allow` both read it, so they cannot differ.
const COLLECTION_METHODS: &[&str] = &["GET", "HEAD", "POST", "OPTIONS"];
const ITEM_METHODS: &[&str] = &["GET", "HEAD", "DELETE", "OPTIONS"];

pub(crate) async fn options_collection() -> Response {
    crate::http_util::options_response(COLLECTION_METHODS)
}

pub(crate) async fn options_item() -> Response {
    crate::http_util::options_response(ITEM_METHODS)
}

pub(crate) async fn collection_not_allowed() -> Response {
    crate::http_util::not_allowed(COLLECTION_METHODS)
}

pub(crate) async fn item_not_allowed() -> Response {
    crate::http_util::not_allowed(ITEM_METHODS)
}

// ---- axum route adapters ---------------------------------------------------

pub(crate) async fn create_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    crate::http_util::RequestBody(body): crate::http_util::RequestBody,
) -> Response {
    create_registration(state, "schedule", headers, body).await
}
pub(crate) async fn list_schedules(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    list_registrations(state, "schedule", headers).await
}
pub(crate) async fn schedule_item(
    method: Method,
    State(state): State<Arc<AppState>>,
    ItemId(id): ItemId,
    headers: HeaderMap,
) -> Response {
    registration_item(state, "schedule", method, headers, id).await
}
pub(crate) async fn create_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    crate::http_util::RequestBody(body): crate::http_util::RequestBody,
) -> Response {
    create_registration(state, "subscription", headers, body).await
}
pub(crate) async fn list_subscriptions(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    list_registrations(state, "subscription", headers).await
}
pub(crate) async fn subscription_item(
    method: Method,
    State(state): State<Arc<AppState>>,
    ItemId(id): ItemId,
    headers: HeaderMap,
) -> Response {
    registration_item(state, "subscription", method, headers, id).await
}

// ---- firing ------------------------------------------------------------------

/// Fire one registration: synthesize the registrant, gate on their quota, and
/// invoke the target through the `Executor` seam — so limits, the execute
/// policy re-check, quota DEBIT (inside `invoke`), and process isolation apply
/// exactly as for an HTTP request. Errors are logged + swallowed (the hook
/// precedent): a failing target never breaks the loops.
///
/// ADR-0100 review B5: returns a [`Fired`] -- the metric [`ScheduleOutcome`] and the registration
/// outcome -- rather than recording anything itself: this function is shared by the schedule loop
/// (`fire_due_schedules`) AND subscription delivery (`deliver_event`), and D5's
/// `restact.schedule.fired` row is schedule fires ONLY. `fire_due_schedules` records the metric,
/// `deliver_event` discards it; both record the registration outcome. The metric is `None` when
/// the target never ran: a refused registrant, a dead or read-only grant, the quota gate, a pre-check
/// hop that failed, a schedule removed while this firing waited for its permit, or an unreadable
/// shared row -- none of those is a schedule/subscription metric point. The registration outcome
/// (restact#1002) is a skip for the grant and quota refusals, an `unavailable` error for a refused
/// registrant, an `internal` error for the unreadable row or a failed pre-check hop, and nothing at
/// all for a registration removed while the firing waited or a host that is exiting.
async fn fire(state: &Arc<AppState>, rec: &RegistrationRecord, input: Vec<u8>, unstarted: Unstarted) -> Fired {
    // ADR-0109 D6 b / D6 c (stamp-check site 3 of 3): a registration that
    // follows a grant fires only while that grant is live, and -- a target is
    // always an action -- only while it is not read-only. The skip is final
    // (never redelivered; the next interval or event is judged afresh), and the
    // registration itself remains for the subject to delete. Decided from the
    // registration's OWN recorded grant, so re-saving the target never revives a
    // registration the agent set up for itself.
    // One read judges liveness AND yields the actor the firing carries (D6 b); a failed
    // read is a dead grant (fail closed), so a firing never runs without its actor.
    // The grant read and the quota read are store calls, so they share one blocking hop; the firing pool
    // already bounds how many run at once, so they hold no read permit (ADR-0175).
    let (st, grant, owner) = (state.clone(), rec.grant.clone(), rec.owner.clone());
    let list = crate::refused_subjects::current();
    let pre = crate::invoke::run_store_blocking(move || {
        // Before the grant and quota reads, so a refused firing costs neither (ADR-0225 D5).
        if list.contains(&owner) {
            return Err(PreRefusal::Refused);
        }
        let _held = crate::refused_subjects::hold(list);
        let mut actor: Option<String> = None;
        if let Some(grant) = &grant {
            let (gs, a) =
                crate::delegation::grant_state_and_actor(crate::grants::delegation_live(&st), &*st.store, grant);
            actor = a;
            if matches!(gs, crate::delegation::GrantState::Dead | crate::delegation::GrantState::ReadOnly) {
                return Err(PreRefusal::DelegationBound);
            }
        }
        if st.exec.quota_exceeded(&owner).is_some() {
            return Err(PreRefusal::Quota);
        }
        Ok(actor)
    })
    .await;
    let actor = match pre {
        Ok(Ok(actor)) => actor,
        Ok(Err(PreRefusal::Refused)) => return refused_registrant(&rec.kind, &rec.id),
        Ok(Err(PreRefusal::DelegationBound)) => {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "[{} {}] not fired: its delegation no longer allows it",
                rec.kind, rec.id
            );
            return Fired::skipped("delegation-bound");
        }
        Ok(Err(PreRefusal::Quota)) => {
            // ADR-0100 D10: `rec.owner` is a registrant-
            // chosen principal label (the c7a precedent: a space in it is
            // already a field boundary to a naive reader).
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "[{} {}] not fired: registrant '{}' over quota",
                rec.kind, rec.id, crate::egress::escape_field(&rec.owner)
            );
            return Fired::skipped("quota");
        }
        // The pre-checks fail closed: a firing whose reads did not finish never runs.
        Err(e) => {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "[{} {}] not fired: its pre-checks failed: {e}",
                rec.kind, rec.id
            );
            return Fired { metric: None, record: Some(("error", Some("internal"))) };
        }
    };
    let registrant = registrant_principal(&rec.owner);
    let exec = state.exec.clone();
    let route = rec.target.clone();
    let target_owner = rec.target_owner.clone();
    // A schedule or subscription removed while this firing waited for its permit must not start: re-check
    // once the permit is held (a snapshot read, so it never waits on a writer).
    let regs = state.regs.clone();
    let (kind, rec_id) = (rec.kind.clone(), rec.id.clone());
    let owner = rec.owner.clone();
    let res = run_wasm_blocking(&state.wasm_limiter, move || {
        if !regs.snapshot().contains_key(&rec_id) {
            return Ran::Gone;
        }
        // On a store shared by several nodes the in-memory table can lag a peer's DELETE, so
        // the shared row decides (one primary-key read per firing). A failed read fails closed.
        match regs.store.registration_present_shared(&rec_id) {
            Ok(Some(false)) => return Ran::Gone,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                    "[{kind} {rec_id}] not fired: its row could not be read: {e}"
                );
                return Ran::ReadFailed;
            }
        }
        // Judged again after the wait for a permit, and held for the whole tree (ADR-0225 D6).
        let list = crate::refused_subjects::current();
        if list.contains(&owner) {
            return Ran::Refused;
        }
        let _held = crate::refused_subjects::hold(list);
        if !unstarted.start() {
            return Ran::Gone;
        }
        Ran::Done(crate::delegation::with_invoke_actor(actor, || {
            crate::delegation::with_firing(true, || {
                crate::delegation::with_firing_target_owner(target_owner, || {
                    exec.invoke(&route, Some(VerbKind::Action), &registrant, input)
                })
            })
        }))
    })
    .await;
    fired_from(rec, res)
}

/// Why a firing's pre-checks refused it before the target ran.
enum PreRefusal {
    Refused,
    DelegationBound,
    Quota,
}

/// A firing of a refused registrant: recorded, with no charge and no metric. The line names no principal.
fn refused_registrant(kind: &str, id: &str) -> Fired {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
        "[{kind} {id}] not fired: nothing runs as its registrant now"
    );
    Fired { metric: None, record: Some(("error", Some("unavailable"))) }
}

/// How a firing's blocking step ended.
enum Ran {
    /// The registration was deleted while the firing waited, or the host is exiting: not an outcome.
    Gone,
    /// The shared row could not be read, so the target did not run: recorded as `internal`.
    ReadFailed,
    /// The registrant was refused while the firing waited.
    Refused,
    Done(Result<Vec<u8>, crate::wasm_exec::InvokeError>),
}

/// `skipped` is the server refusing the firing BEFORE the target ran: the parent-side quota gate
/// (`QuotaHit::pre_run`, identical in-process and under isolation) or a `delegation-bound` the
/// host itself minted (`InvokeError::Refused`, or a guest's code the tree's refusal record confirms via
/// `gate_guest_codes`, in the worker too). A quota met while running (object caps) and a `quota` the target returns are
/// errors with that registered code, so a verb cannot keep its failures out of the count.
fn outcome_of_error(err: crate::wasm_exec::InvokeError) -> (&'static str, &'static str) {
    use crate::wasm_exec::InvokeError as E;
    let host_refusal = match &err {
        E::Quota(hit) if hit.pre_run => Some("quota"),
        E::Guest { code, .. } | E::Remote { code, .. } | E::Refused { code, .. } if code == "delegation-bound" => {
            Some("delegation-bound")
        }
        _ => None,
    };
    let code = crate::http_util::registration_error_code(err);
    match host_refusal {
        Some(c) => ("skipped", c),
        None => ("error", code),
    }
}

fn fired_from(rec: &RegistrationRecord, res: Result<Ran, tokio::task::JoinError>) -> Fired {
    use crate::telemetry::facade::ScheduleOutcome;
    match res {
        Ok(Ran::Gone) => Fired { metric: None, record: None },
        Ok(Ran::ReadFailed) => Fired { metric: None, record: Some(("error", Some("internal"))) },
        Ok(Ran::Refused) => refused_registrant(&rec.kind, &rec.id),
        Ok(Ran::Done(Ok(_))) => Fired { metric: Some(ScheduleOutcome::Ok), record: Some(("ok", None)) },
        Ok(Ran::Done(Err(err))) => {
            let e = &err;
            // ADR-0100 D10 (guest-error-text
            // residual): `rec.target` is the registrant's own route, and a
            // failing invocation's `e` can itself carry a guest-thrown raw
            // newline (the `[hook …] not fired: {e}` precedent) -- both
            // escaped before this line prints.
            let target = crate::egress::escape_field(&rec.target);
            let e_str = e.log_line();
            // A refusal's text names no principal, so the line names the registrant.
            let registrant = if matches!(
                e,
                crate::wasm_exec::InvokeError::Forbidden(_)
                    | crate::wasm_exec::InvokeError::PropertyForbidden(_)
                    | crate::wasm_exec::InvokeError::Remote { status: 403, .. }
            ) || matches!(e, crate::wasm_exec::InvokeError::Refused { code, .. } if code == "forbidden")
            {
                format!(" registrant='{}'", crate::egress::escape_field(&rec.owner))
            } else {
                String::new()
            };
            let e = crate::egress::escape_for_audit(&e_str);
            tracing::error!(
                target: crate::telemetry::facade::TARGET_GUEST_REGISTRATIONS,
                "[{} {} -> {}] firing failed: {e}{registrant}",
                rec.kind, rec.id, target
            );
            let (outcome, code) = outcome_of_error(err);
            Fired { metric: Some(ScheduleOutcome::VerbError), record: Some((outcome, Some(code))) }
        }
        Err(e) => {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "[{} {}] firing task failed: {e}",
                rec.kind, rec.id
            );
            Fired { metric: Some(ScheduleOutcome::TaskFailed), record: Some(("error", Some("internal"))) }
        }
    }
}

/// What one firing came to: the metric outcome (`None` when the target never ran) and the
/// registration outcome to record (`None` when nothing is recorded: the target never ran because
/// the registration was deleted while the firing waited, or its row could not be read).
struct Fired {
    metric: Option<crate::telemetry::facade::ScheduleOutcome>,
    record: Option<(&'static str, Option<&'static str>)>,
}

impl Fired {
    /// A firing skipped before the target ran: an outcome, but no metric point.
    fn skipped(code: &'static str) -> Self {
        Fired { metric: None, record: Some(("skipped", Some(code))) }
    }

    /// Record this firing on registration `id`, started at `started_at`.
    async fn record_on(&self, state: &Arc<AppState>, id: &str, started_at: u64) {
        let Some((outcome, code)) = self.record else { return };
        let (st, id) = (state.clone(), id.to_string());
        // On the blocking pool, and awaited, so the owner's lane stays held until the outcome is stored.
        if let Err(e) =
            crate::invoke::run_store_blocking(move || record_outcome(&st, &id, started_at, outcome, code)).await
        {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "a firing outcome could not be stored: {e}"
            );
        }
    }
}

/// Firings in flight host-wide. Small on purpose: each one holds a wasm permit and a blocking
/// thread for up to the verb wall limit, and the pool exists to stop one owner's slow targets
/// delaying the rest, not to raise throughput. [`firing_slots`] lowers it on a small wasm budget.
const FIRING_SLOTS: usize = 4;

/// Firing slots for a host-wide wasm budget of `wasm_permits` (`RESTACT_MAX_WASM_INFLIGHT`, `0`
/// = unbounded): at most half the budget, and at least one, so firings never hold every permit
/// and direct invocations always have room.
fn firing_slots(wasm_permits: u64) -> usize {
    if wasm_permits == 0 {
        return FIRING_SLOTS;
    }
    FIRING_SLOTS.min(usize::try_from(wasm_permits / 2).unwrap_or(usize::MAX)).max(1)
}
/// Pending firings one owner may have waiting behind its running one. A firing that finds the
/// queue full is skipped before it is claimed.
const OWNER_QUEUE_CAP: usize = 64;
/// Pending firings host-wide, over all owners.
const TOTAL_QUEUE_CAP: usize = 1024;

type FiringJob = Box<dyn FnOnce(Unstarted) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

/// A firing that has left the queue and whose target has not started: it still makes its pre-checks and waits for a
/// wasm permit. Counted until it starts or is dropped.
struct Unstarted {
    pool: Arc<FiringPool>,
    live: bool,
}

impl Unstarted {
    /// Called on the thread that runs the target, right before it. `false` once the pool is closed: the firing was
    /// counted as lost and must not run.
    fn start(mut self) -> bool {
        self.live = false;
        let mut g = self.pool.inner.lock_safe();
        g.starting -= usize::from(!g.closed);
        !g.closed
    }
}

impl Drop for Unstarted {
    fn drop(&mut self) {
        if self.live {
            self.pool.inner.lock_safe().starting -= 1;
        }
    }
}

/// The shared, bounded, per-owner-fair firing pool. The loops reserve room, claim a firing
/// and submit it here; they never await it. Per owner (the registrant's principal
/// label, so all of one owner's schedules and subscriptions share a lane): at most one firing in
/// flight, run in FIFO order, so one subscription's deliveries keep event order. Across owners:
/// at most [`FIRING_SLOTS`] in flight, and when a slot frees the next owner with queued work is
/// chosen round-robin. Waiting firings are bounded by [`OWNER_QUEUE_CAP`] per owner and
/// [`TOTAL_QUEUE_CAP`] in all; room is reserved BEFORE the claim, so a full queue skips a firing
/// without spending its claim. A schedule with a firing queued or in flight is not claimed again
/// (it stays due, and fires once when the earlier firing ends), which keeps the "at most one
/// catch-up, never a burst" rule.
struct FiringPool {
    inner: Mutex<PoolInner>,
    slots: usize,
}

struct QueuedFiring {
    job: FiringJob,
    sched: Option<String>,
}

#[derive(Default)]
struct PoolInner {
    queues: HashMap<String, VecDeque<QueuedFiring>>,
    /// Owners with queued work and nothing in flight, in round-robin order.
    ready: VecDeque<String>,
    /// Owners with a firing in flight.
    running: HashSet<String>,
    /// Reserved or queued (not running) firings per owner, and in all.
    waiting: HashMap<String, usize>,
    waiting_total: usize,
    /// Firings that have left the queue and whose target has not started ([`Unstarted`]).
    starting: usize,
    /// Schedule ids with a firing reserved, queued or in flight.
    sched_active: HashSet<String>,
    /// Set once by the stop: no firing is reserved or started after it.
    closed: bool,
}

enum ReserveRefusal {
    /// The schedule already has a firing reserved, queued or in flight.
    Active,
    /// The host is about to exit.
    Closed,
    /// The owner's queue or the host-wide queue is full.
    Full,
}

/// Room for one firing, held until it is submitted. Dropped unsubmitted (the claim was lost), it
/// gives the room back.
struct Reservation {
    pool: Arc<FiringPool>,
    owner: String,
    sched: Option<String>,
    live: bool,
}

impl Reservation {
    /// Queue `job` in the reserved room.
    fn submit(mut self, job: FiringJob) {
        self.live = false;
        {
            let mut g = self.pool.inner.lock_safe();
            let q = g.queues.entry(self.owner.clone()).or_default();
            let was_empty = q.is_empty();
            q.push_back(QueuedFiring { job, sched: self.sched.take() });
            if was_empty && !g.running.contains(&self.owner) {
                g.ready.push_back(self.owner.clone());
            }
        }
        self.pool.pump();
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.live {
            let mut g = self.pool.inner.lock_safe();
            g.unwait(&self.owner);
            if let Some(id) = &self.sched {
                g.sched_active.remove(id);
            }
        }
    }
}

impl PoolInner {
    fn unwait(&mut self, owner: &str) {
        self.waiting_total = self.waiting_total.saturating_sub(1);
        if let Some(n) = self.waiting.get_mut(owner) {
            *n -= 1;
            if *n == 0 {
                self.waiting.remove(owner);
            }
        }
    }
}

impl FiringPool {
    fn new(slots: usize) -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(PoolInner::default()), slots })
    }

    /// Reserve room for one firing of `owner` (and of schedule `sched`, if it is one).
    fn reserve(self: &Arc<Self>, owner: &str, sched: Option<&str>) -> Result<Reservation, ReserveRefusal> {
        let mut g = self.inner.lock_safe();
        if g.closed {
            return Err(ReserveRefusal::Closed);
        }
        if sched.is_some_and(|id| g.sched_active.contains(id)) {
            return Err(ReserveRefusal::Active);
        }
        if g.waiting_total >= TOTAL_QUEUE_CAP || g.waiting.get(owner).copied().unwrap_or(0) >= OWNER_QUEUE_CAP {
            return Err(ReserveRefusal::Full);
        }
        g.waiting_total += 1;
        *g.waiting.entry(owner.to_string()).or_default() += 1;
        if let Some(id) = sched {
            g.sched_active.insert(id.to_string());
        }
        Ok(Reservation { pool: self.clone(), owner: owner.to_string(), sched: sched.map(str::to_string), live: true })
    }

    /// Start queued firings while a slot is free.
    fn pump(self: &Arc<Self>) {
        loop {
            let (owner, firing) = {
                let mut g = self.inner.lock_safe();
                if g.closed || g.running.len() >= self.slots {
                    return;
                }
                let Some(owner) = g.ready.pop_front() else { return };
                let firing = g.queues.get_mut(&owner).and_then(VecDeque::pop_front);
                if g.queues.get(&owner).is_some_and(VecDeque::is_empty) {
                    g.queues.remove(&owner);
                }
                let Some(firing) = firing else { continue };
                g.unwait(&owner);
                g.running.insert(owner.clone());
                g.starting += 1;
                (owner, firing)
            };
            let pool = self.clone();
            let unstarted = Unstarted { pool: self.clone(), live: true };
            tokio::spawn(async move {
                // The job runs in its own task so a panic in it still frees the slot.
                let _ = tokio::spawn((firing.job)(unstarted)).await;
                {
                    let mut g = pool.inner.lock_safe();
                    g.running.remove(&owner);
                    if let Some(id) = &firing.sched {
                        g.sched_active.remove(id);
                    }
                    if g.queues.contains_key(&owner) {
                        g.ready.push_back(owner);
                    }
                }
                pool.pump();
            });
        }
    }

    #[cfg(test)]
    fn is_idle(&self) -> bool {
        let g = self.inner.lock_safe();
        g.running.is_empty() && g.queues.is_empty() && g.waiting_total == 0 && g.sched_active.is_empty()
    }
}

/// Reserve room for a firing of `rec` under the registrant's fairness key, BEFORE its claim is
/// taken. `None` when the registration is not to fire now: a schedule that already has a firing
/// pending, or any at the host's exit, stays due (silently), and a full queue is logged.
fn reserve_firing(state: &Arc<AppState>, rec: &RegistrationRecord) -> Option<Reservation> {
    match reserve_room(state, rec) {
        Ok(r) => Some(r),
        Err(ReserveRefusal::Active | ReserveRefusal::Closed) => None,
        Err(ReserveRefusal::Full) => {
            warn_queue_full(rec);
            None
        }
    }
}

/// [`reserve_firing`] without the queue-full warning, for a caller that retries.
fn reserve_room(state: &Arc<AppState>, rec: &RegistrationRecord) -> Result<Reservation, ReserveRefusal> {
    let owner = registrant_principal(&rec.owner).label().to_string();
    let sched = (rec.kind == "schedule").then_some(rec.id.as_str());
    state.regs.pool.reserve(&owner, sched)
}

fn warn_queue_full(rec: &RegistrationRecord) {
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
        "[{} {}] skipped a firing: registrant '{}' has too many firings queued",
        rec.kind, rec.id, crate::egress::escape_field(&rec.owner)
    );
}

/// One schedule sweep: fire every schedule whose interval has elapsed since its
/// last firing. `last_fired` advances to `now` BEFORE the (possibly slow)
/// invocation and is persisted, so a slow target can't double-fire and a
/// restart resumes the cadence with at most ONE catch-up firing (never a burst
/// of missed intervals). Returns how many it enqueued for firing (test seam — the loop is a thin
/// wrapper, so tests drive sweeps deterministically without sleeping).
pub(crate) async fn fire_due_schedules(state: &Arc<AppState>, now: u64) -> usize {
    let due: Vec<RegistrationRecord> =
        state.regs.snapshot().values().filter(|r| due_at(r).is_some_and(|t| t <= now)).map(|r| (**r).clone()).collect();
    let mut fired = 0;
    for mut rec in due {
        #[cfg(test)]
        {
            let hook = state.regs.sweep_hook.lock_safe().clone();
            if let Some(h) = hook {
                h(rec.id.clone()).await;
            }
        }
        // Room first: a schedule with a firing pending, or a full queue, skips this sweep with
        // its claim unspent, so it stays due and fires once when there is room (never a burst).
        let Some(slot) = reserve_firing(state, &rec) else { continue };
        let prev = rec.last_fired_unix;
        rec.last_fired_unix = now;
        // Atomic single-fire CLAIM (ADR-0050): the coordinator advances + persists
        // `last_fired` — in-process this single node always wins; on PostgreSQL a
        // compare-and-swap on `prev` means exactly ONE node fires each due row, so a
        // schedule fires once cluster-wide rather than once per node.
        // The writer mutex spans the presence re-check, the claim and the publish (never
        // the firing), and DELETE holds the same mutex across its store removal. So a delete
        // either lands before this block, and the schedule is skipped with no row written, or
        // after it, and removes the row and the entry this block wrote.
        // The block runs on the blocking pool: the claim writes (an fsync, or a database round trip).
        let (st, sched_id) = (state.clone(), rec.id.clone());
        let step = crate::invoke::run_store_blocking(move || {
            let w = st.regs.writer();
            // The sweep's snapshot predates this mutex; the outcome is host-written and may have
            // moved since, and the claim persists the whole record, so carry the live one.
            let cur = w.current().get(&rec.id).cloned()?;
            rec.outcome = cur.outcome.clone();
            let r = st.coordinator.claim_schedule(&rec, prev);
            if matches!(r, Ok(Some(_))) {
                w.insert(rec.clone());
            }
            Some((rec, r))
        })
        .await;
        let (rec, claim) = match step {
            Ok(Some(v)) => v,
            // Deleted before its claim: `slot` drops and the room goes back.
            Ok(None) => continue,
            Err(e) => {
                // A panic in the claim: nothing was submitted, so the schedule stays due and the
                // next sweep claims it again.
                tracing::error!(
                    target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                    "[schedule {sched_id}] claim/persist task failed: {e}"
                );
                continue;
            }
        };
        match claim {
            Ok(Some(claimed_from)) => {
                // The due time comes from the last-fired value the claim replaced (on PostgreSQL
                // the row's, which a lost claim by a stale node would not have shown).
                let due = claimed_from.saturating_add(rec.interval_seconds.unwrap_or(0));
                let payload = serde_json::json!({
                    "event": "schedule",
                    "schedule": rec.id,
                    "target": rec.target,
                    "firedAt": now,
                    "dueAt": due,
                });
                // ADR-0100 D4: `restact.schedule.fire` is a ROOT span per firing, opened when
                // the pool runs it. `restact.schedule.fired` counts schedule fires ONLY
                // (ADR-0100 review B5), so it is recorded here, never inside the shared `fire()`.
                // The job runs under the dispatcher current where it was claimed, as the
                // inline firing it replaced did.
                let (st, job_rec) = (state.clone(), rec.clone());
                let claimed_under = tracing::dispatcher::get_default(Clone::clone);
                let job: FiringJob = Box::new(move |unstarted| {
                    Box::pin(
                        async move {
                            use tracing::Instrument as _;
                            let span = crate::telemetry::facade::schedule_fire_span();
                            let fired =
                                fire(&st, &job_rec, payload.to_string().into_bytes(), unstarted).instrument(span).await;
                            if let Some(outcome) = fired.metric {
                                crate::telemetry::facade::record_schedule_fired(outcome);
                            }
                            // The firing's start is the sweep's claim time, not when it finished.
                            fired.record_on(&st, &job_rec.id, now).await;
                        }
                        .with_subscriber(claimed_under),
                    )
                });
                slot.submit(job);
                fired += 1;
            }
            // Another node claimed this firing (advanced `last_fired` first).
            Ok(None) => {}
            Err(e) => tracing::error!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "[schedule {}] claim/persist failed: {e}",
                rec.id
            ),
        }
    }
    fired
}

/// The internal refusal for an event at or below the authorization floor; a delivery path logs it as
/// `not-readable`, so ADR-0110 D3's skip set does not grow.
pub(crate) const BELOW_FLOOR: &str = "below-floor";

/// ADR-0110 D3: the ONE read gate for an event delivered to a principal, shared
/// by `deliver_event` (the verb-subscription gate) and the subtree SSE branch so
/// the two cannot drift. `Ok(())` admits. `Err(reason)` is the closed skip-reason
/// set `not-readable` | `no-pre-delete-snapshot` (a delivery path adds `pre-delete`,
/// see [`delivery_gate_refusal`]). Object topics only — host
/// topics (`@host/…`) have no backing object and are decided by the caller.
///
/// An `onDelete` is gated on the read set the host computed under the delete lock (ADR-0159), with no
/// store read: the object is already gone, and a live anchor walk could land on a later, wider policy.
/// It fails closed when no set is carried (a guest-published `onDelete`, or a column cleared by
/// retention) and when the set admits no one.
pub(crate) fn event_read_gate(
    exec: &dyn crate::executors::Executor,
    ev: &crate::events::Event,
    principal: &crate::auth::Principal,
) -> Result<(), &'static str> {
    gate_event(exec, ev, principal, false)
}

/// [`event_read_gate`] for a stream of a whole subtree, whose frames name the object: the principal must be able to
/// list it as well (ADR-0228 D4).
pub(crate) fn subtree_event_gate(
    exec: &dyn crate::executors::Executor,
    ev: &crate::events::Event,
    principal: &crate::auth::Principal,
) -> Result<(), &'static str> {
    gate_event(exec, ev, principal, true)
}

fn gate_event(
    exec: &dyn crate::executors::Executor,
    ev: &crate::events::Event,
    principal: &crate::auth::Principal,
    subtree: bool,
) -> Result<(), &'static str> {
    let carried = |set: &crate::policy::PreDeleteRead| set.admits(principal) && (!subtree || set.lists(principal));
    if ev.name == "onDelete" {
        return match ev.pre_delete_read.as_deref() {
            None => Err("no-pre-delete-snapshot"),
            Some(set) if carried(set) => Ok(()),
            Some(_) => Err("not-readable"),
        };
    }
    // A gap for a deleted topic carries its deletion's read set, since there is no object left to read.
    if ev.name == "gap" && ev.floor_gap {
        if let Some(set) = ev.pre_delete_read.as_deref() {
            return if carried(set) { Ok(()) } else { Err("not-readable") };
        }
    }
    // ADR-0158 D7: every event with a seq is held to the topic's floor, per subscriber, which fails closed. It
    // is read after the read check so a change in between cannot widen the check and miss the floor, and both
    // are one judged pass, so a reset's clear or wipe that overlaps them refuses.
    let Ok(read) = exec.judged_topic_read(&ev.topic, Some(principal), ev.seq > 0, &mut || {}) else {
        return Err("not-readable");
    };
    if !matches!(read.readable, Ok(true)) || (subtree && !read.listed) {
        return Err("not-readable");
    }
    if ev.seq > 0 && crate::replay_floor::withheld_by_floor(read.floor.map(Some).map_err(drop), ev.seq) {
        return Err(BELOW_FLOOR);
    }
    Ok(())
}

/// `Some(reason)` when the registrant may not receive `ev` (ADR-0110 D3 table). The pre-delete check comes
/// first: the event belongs to a deleted incarnation whatever the registrant may read (ADR-0156 D7).
fn delivery_gate_refusal(
    state: &Arc<AppState>,
    rec: &RegistrationRecord,
    ev: &crate::events::Event,
) -> Option<&'static str> {
    if let Some(reason) = state.event_bus.live_floor_refusal(ev, 0) {
        return Some(reason);
    }
    let registrant = registrant_principal(&rec.owner);
    if is_host_topic(&ev.topic) {
        if state.auth_configured() && registrant.is_anonymous() {
            return Some("not-readable");
        }
        return None;
    }
    event_read_gate(&*state.exec, ev, &registrant).err().map(|r| if r == BELOW_FLOOR { "not-readable" } else { r })
}

/// Deliver one published event to its matching subscriptions: exact topic match
/// (+ the optional event-name filter), bounded per subscription by the min-gap
/// rate limit — the publish→fire→publish loop bound (a self-triggering
/// subscription fires at most once per gap, billed to its registrant; the
/// registrant quota is the cumulative bound, per ADR-0014). Claims here, fires
/// in the pool; returns how many it enqueued (test seam).
pub(crate) async fn deliver_event(state: &Arc<AppState>, ev: &crate::events::Event) -> usize {
    let matches: Vec<RegistrationRecord> = state
        .regs
        .snapshot()
        .values()
        .filter(|r| {
            r.kind == "subscription"
                && r.topic.as_deref() == Some(ev.topic.as_str())
                && r.event.as_deref().map(|f| f == ev.name).unwrap_or(true)
        })
        .map(|r| (**r).clone())
        .collect();
    let gap = std::time::Duration::from_millis(state.regs.sub_min_gap_ms);
    // Decide every match first, then claim them in ONE coordinator call per round (restact#691):
    // a claim per subscription cost a database round trip each, so one tenant's many
    // subscriptions on a topic delayed every tenant's deliveries on the node.
    // `Err(reason)` is a read-gate skip, `Ok(slot)` a delivery.
    let mut pending: Vec<(RegistrationRecord, Result<Reservation, &'static str>)> = Vec::new();
    // Past the read gate and the min gap, waiting for firing-pool room.
    let mut todo: Vec<RegistrationRecord> = Vec::new();
    // The gates read the store, so they run together in one blocking hop holding one read permit. A
    // delivery cannot answer 503, so it waits for the permit like an open stream's per-event gate
    // (ADR-0175). A host topic has no object to read and an `onDelete` is decided from its carried read
    // set, so neither takes a permit or a hop.
    let gates: Vec<Option<&'static str>> = if matches.is_empty() || is_host_topic(&ev.topic) || ev.name == "onDelete" {
        matches.iter().map(|rec| delivery_gate_refusal(state, rec, ev)).collect()
    } else {
        let permit = state.read_limiter.acquire_waiting(false).await;
        let (st, ms, e) = (state.clone(), matches.clone(), ev.clone());
        match crate::invoke::run_blocking_read(permit, move || {
            ms.iter().map(|rec| delivery_gate_refusal(&st, rec, &e)).collect()
        })
        .await
        {
            Ok(g) => g,
            // A gate that did not finish refuses, as a failed read does.
            Err(_) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                    "warning: a subscription delivery's read gate task failed; its subscriptions skip the event"
                );
                vec![Some("not-readable"); matches.len()]
            }
        }
    };
    for (rec, gate) in matches.into_iter().zip(gates) {
        // ADR-0110 D3: the read gate runs FIRST of all — before the min gap, the
        // cross-node claim, the quota and the payload — against the registrant
        // (attenuated, subject-only) and current store state. A refusal is a
        // final skip: no invocation, no quota, no min-gap trace, no retry.
        if let Some(reason) = gate {
            // The skip takes the same claim a delivery takes, so a pair already
            // decided is never delivered later by a peer.
            pending.push((rec, Err(reason)));
            continue;
        }
        // The node-local min-gap gate runs next, before the cross-node claim
        // (ADR-0050): a node inside its own min-gap window must NOT consume the
        // (subscription, event) claim — otherwise it would win the claim, then drop
        // the firing, and every peer (which already lost the `ON CONFLICT` claim)
        // would skip too, silently dropping the event cluster-wide. Reading the gap
        // here without recording leaves the claim for a peer that is not gap-blocked.
        {
            let lf = state.regs.sub_last_fired.lock_safe();
            if let Some(prev) = lf.get(&rec.id) {
                if std::time::Instant::now().duration_since(*prev) < gap {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                        "[subscription {}] dropped a firing inside the {}ms min gap",
                        rec.id, state.regs.sub_min_gap_ms
                    );
                    continue;
                }
            }
        }
        todo.push(rec);
    }
    let mut fired = 0;
    for round in 1..=MAX_CLAIM_ROUNDS {
        // Room first, like the min-gap gate: a full queue skips the event with no claim spent
        // and no min-gap recorded, so a peer node with room can still take it. A match that
        // finds the queue full waits for the next round, which the losers' dropped
        // reservations (and the winners' pumped submits) make room for.
        let mut full = Vec::new();
        for rec in todo {
            match reserve_room(state, &rec) {
                Ok(slot) => pending.push((rec, Ok(slot))),
                Err(ReserveRefusal::Full) => full.push(rec),
                Err(ReserveRefusal::Active | ReserveRefusal::Closed) => {}
            }
        }
        let reserved_any = pending.iter().any(|(_, d)| d.is_ok());
        fired += claim_and_submit(state, ev, std::mem::take(&mut pending)).await;
        if full.is_empty() || !reserved_any {
            full.iter().for_each(warn_queue_full);
            break;
        }
        if round == MAX_CLAIM_ROUNDS {
            // Room may have freed this round; the cut is the round limit, not a full queue.
            for rec in &full {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                    "[subscription {}] skipped a firing: event seq={} reached the {MAX_CLAIM_ROUNDS}-round claim limit",
                    rec.id, ev.seq
                );
            }
            break;
        }
        todo = full;
    }
    fired
}

/// Claim calls per event at most. One retry round hands the room a node's lost claims free to
/// the matches that found the queue full, a second covers two nodes colliding on that room. No
/// more: at a queue room of one with a peer winning every match, each round frees the one slot
/// it lost, so unbounded rounds would cost a claim per subscription again (restact#691).
const MAX_CLAIM_ROUNDS: usize = 3;

/// One round of [`deliver_event`]: claim every pending (subscription, event) in one call, log
/// the won read-gate skips, submit the won deliveries. Returns how many it submitted.
async fn claim_and_submit(
    state: &Arc<AppState>,
    ev: &crate::events::Event,
    pending: Vec<(RegistrationRecord, Result<Reservation, &'static str>)>,
) -> usize {
    if pending.is_empty() {
        return 0;
    }
    // Cross-node single-fire (ADR-0050): every node receives every event via the
    // LISTEN fan-out, so claim each (subscription, event) — exactly one node wins.
    // In-process this always wins (no cross-node duplication). A loser records
    // nothing (no phantom min-gap memory on a node that did not fire) and drops its
    // reservation.
    // On a shared store the claim is a database commit, so it runs on the blocking pool. A panic in it counts every
    // pending pair as lost, which fails closed like a claim error: the reservations drop, no min-gap is recorded.
    let ids: Vec<String> = pending.iter().map(|(r, _)| r.id.clone()).collect();
    let claims = if state.regs.store.decides_outcomes() {
        let (st, seq, topic) = (state.clone(), ev.seq, ev.topic.clone());
        crate::invoke::run_store_blocking(move || {
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            st.coordinator.claim_subscription_fires_on(&refs, seq, &topic)
        })
        .await
        .unwrap_or_else(|e| {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                "[subscription] claim task failed: {e}"
            );
            Vec::new()
        })
    } else {
        // A store not shared by several nodes decides the claim in memory, with no I/O to hop for.
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        state.coordinator.claim_subscription_fires_on(&refs, ev.seq, &ev.topic)
    };
    let mut fired = 0;
    for ((rec, decision), claim) in pending.into_iter().zip(claims) {
        let decision = match claim {
            Claim::Lost => continue,
            // The topic was deleted after the event in the shared log, which this node's own floor had not seen:
            // the skip is the read gate's, decided by the claim.
            Claim::Refused => Err("pre-delete"),
            Claim::Won => decision,
        };
        let slot = match decision {
            Ok(slot) => slot,
            Err(reason) => {
                // Only the node that advanced the cursor logs the skip.
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                    "[subscription {}] delivery skipped by the read gate: registrant '{}', reason={}, seq={}",
                    rec.id,
                    crate::egress::escape_field(&rec.owner),
                    reason,
                    ev.seq
                );
                continue;
            }
        };
        // Won the claim and past the gap: record the fire instant for the next gap
        // check, then deliver.
        state.regs.sub_last_fired.lock_safe().insert(rec.id.clone(), std::time::Instant::now());
        let payload = serde_json::json!({
            "event": ev.name,
            "topic": ev.topic,
            "data": ev.data,
            "seq": ev.seq,
            "subscription": rec.id,
        });
        // ADR-0100 D4: `restact.subscription.deliver` is a ROOT span per delivery, opened
        // when the pool runs it. A delivery must never count as a schedule fire (ADR-0100
        // review B5), so `fire()`'s metric outcome is discarded; its registration outcome is recorded.
        let (st, job_rec) = (state.clone(), rec.clone());
        let started_at = now_unix();
        let claimed_under = tracing::dispatcher::get_default(Clone::clone);
        let job: FiringJob = Box::new(move |unstarted| {
            Box::pin(
                async move {
                    use tracing::Instrument as _;
                    let span = crate::telemetry::facade::subscription_deliver_span();
                    let fired = fire(&st, &job_rec, payload.to_string().into_bytes(), unstarted).instrument(span).await;
                    fired.record_on(&st, &job_rec.id, started_at).await;
                }
                .with_subscriber(claimed_under),
            )
        });
        slot.submit(job);
        fired += 1;
    }
    fired
}

/// The schedule timer: a ~1s sweep loop. Spawned once at startup when schedules
/// are enabled. The sweep claims due schedules and hands them to the shared
/// firing pool without awaiting them, so one owner's slow target does not delay
/// another owner's firing or the next tick.
pub(crate) fn spawn_schedule_loop(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            fire_due_schedules(&state, now_unix()).await;
        }
    });
}

/// The subscription-delivery loop: tails the event bus's global tap. A lagged
/// receiver (a publish burst beyond the tap's buffer) logs how many events were
/// skipped and resumes — delivery is best-effort live fan-out, like SSE.
pub(crate) fn spawn_subscription_loop(state: Arc<AppState>) {
    let mut rx = state.event_bus.tap_subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) if ev.name == "gap" && ev.seq == 0 => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                        "subscription delivery saw a gap in the event stream; some events may not have been delivered"
                    );
                }
                Ok(ev) => {
                    deliver_event(&state, &ev).await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
                        "subscription delivery lagged; {n} events skipped"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

#[cfg(all(test, feature = "postgres"))]
mod claim_race_tests;

#[cfg(all(test, feature = "postgres"))]
mod pg_cap_tests;

#[cfg(test)]
mod cap_tests;

#[cfg(test)]
mod fairness_tests;

#[cfg(test)]
mod outcome_tests;

#[cfg(test)]
mod strict_tests;

#[cfg(test)]
mod r3_i1_tests {
    use super::*;
    use crate::tests::http_tests::{mk_state, with_regs};
    use crate::wasm_exec::WasmtimeExecutor;
    use std::fs;

    /// R3-I1: a refused schedule/subscription
    /// persist must NOT leak the raw store error (an absolute data-dir path
    /// plus "restore … from a backup") into the HTTP response body — that
    /// text is written for an operator reading a log, not a caller reading a
    /// response. Routes both `create_registration` and `registration_item`'s
    /// DELETE arm through `management::store_error_problem`, the same
    /// generic-body-plus-server-log treatment M-1 gave the deploy paths.
    fn tiny_component() -> Vec<u8> {
        crate::tests::link_at_deploy_tests::verb_component("")
    }

    fn opts() -> crate::wasm_exec::DeployOptions {
        crate::wasm_exec::DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: crate::wasm_exec::Limits::default(),
            allowed_calls: std::collections::HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: crate::policy::Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    /// Build a state whose `regs.store` is a REAL `FsStore` (so
    /// `registrations.json` can be externally corrupted), with a deployed
    /// anonymous-executable action target already registered as one live
    /// schedule.
    async fn state_with_one_schedule() -> (Arc<AppState>, std::path::PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("open FsStore"));
        let exec = WasmtimeExecutor::new(Arc::clone(&store)).expect("executor");
        exec.deploy("thing:poke", &tiny_component(), opts()).expect("deploy target");
        let regs_store: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("open regs FsStore"));
        let regs = Arc::new(RegState::new(regs_store, true, 1, 32, 32, 1000));
        let state = with_regs(mk_state(Arc::new(exec), None, Default::default()), regs);

        let (s, b) = call_create_schedule(&state, br#"{"target":"thing:poke","intervalSeconds":60}"#).await;
        assert_eq!(s, StatusCode::CREATED, "sanity: schedule create must succeed pre-corruption: {b}");
        let manifest_path = dir.path().join("registrations.json");
        (state, manifest_path, dir)
    }

    async fn call_create_schedule(state: &Arc<AppState>, body: &'static [u8]) -> (StatusCode, String) {
        let resp = create_schedule(
            State(Arc::clone(state)),
            HeaderMap::new(),
            crate::http_util::RequestBody(axum::body::Bytes::from_static(body)),
        )
        .await;
        response_parts(resp).await
    }

    async fn call_delete_schedule(state: &Arc<AppState>, id: &str) -> (StatusCode, String) {
        let resp =
            schedule_item(Method::DELETE, State(Arc::clone(state)), ItemId(id.to_string()), HeaderMap::new()).await;
        response_parts(resp).await
    }

    async fn response_parts(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("collect body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn retry_after_of(resp: Response) -> (StatusCode, Option<String>, String) {
        let h = resp.headers().get(header::RETRY_AFTER).map(|v| v.to_str().expect("ascii").to_string());
        let (status, body) = response_parts(resp).await;
        (status, h, body)
    }

    async fn create_answer(state: &Arc<AppState>) -> (StatusCode, Option<String>, String) {
        let body = axum::body::Bytes::from_static(br#"{"target":"thing:poke","intervalSeconds":60}"#);
        retry_after_of(
            create_schedule(State(Arc::clone(state)), HeaderMap::new(), crate::http_util::RequestBody(body)).await,
        )
        .await
    }

    async fn delete_answer(state: &Arc<AppState>, id: &str) -> (StatusCode, Option<String>, String) {
        let id = ItemId(id.to_string());
        retry_after_of(schedule_item(Method::DELETE, State(Arc::clone(state)), id, HeaderMap::new()).await).await
    }

    /// A create's outcome is unknown after a refused write and each create gets a new id, so only the
    /// delete, which is safe to repeat, invites a retry.
    #[tokio::test]
    async fn a_refused_create_does_not_invite_a_retry_and_a_refused_delete_does() {
        let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(crate::store::MemStore::new()));
        let store: Arc<dyn Store> = fs.clone();
        let exec = WasmtimeExecutor::new(Arc::clone(&store)).expect("executor");
        exec.deploy("thing:poke", &tiny_component(), opts()).expect("deploy target");
        let regs = Arc::new(RegState::new(store, true, 1, 32, 32, 1000));
        let state = with_regs(mk_state(Arc::new(exec), None, Default::default()), regs);
        let (s, _, b) = create_answer(&state).await;
        assert_eq!(s, StatusCode::CREATED, "healthy control: {b}");
        let id = state.regs.snapshot().keys().next().cloned().expect("the control schedule");

        fs.fail_create_registration();
        let before = fs.injected();
        let (s, retry, b) = create_answer(&state).await;
        assert!(fs.injected() > before, "the create never failed");
        assert_eq!((s, retry), (StatusCode::SERVICE_UNAVAILABLE, None), "{b}");
        assert!(b.contains("\"unavailable\""), "{b}");

        fs.fail_delete_registration();
        let before = fs.injected();
        let (s, retry, b) = delete_answer(&state, &id).await;
        assert!(fs.injected() > before, "the delete never failed");
        assert_eq!((s, retry.as_deref()), (StatusCode::SERVICE_UNAVAILABLE, Some("1")), "{b}");
        fs.heal();
        let (s, _, b) = delete_answer(&state, &id).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "the retry lands: {b}");
    }

    #[tokio::test]
    async fn a_delete_refused_for_a_damaged_manifest_says_no_retry() {
        let (state, manifest_path, _dir) = state_with_one_schedule().await;
        let id = state.regs.snapshot().keys().next().cloned().expect("the sanity schedule");
        fs::write(&manifest_path, b"not json at all").expect("corrupt the manifest");
        let (s, retry, b) = delete_answer(&state, &id).await;
        assert_eq!((s, retry), (StatusCode::SERVICE_UNAVAILABLE, None), "{b}");
        assert!(b.contains("the durable store refused the write"), "{b}");
        assert_eq!(fs::read(&manifest_path).expect("manifest"), b"not json at all", "nothing was overwritten");
    }

    #[tokio::test]
    async fn refused_schedule_create_gives_a_generic_store_error_body() {
        let (state, manifest_path, _dir) = state_with_one_schedule().await;
        fs::write(&manifest_path, b"not json at all").expect("corrupt the manifest");

        let (status, body) = call_create_schedule(&state, br#"{"target":"thing:poke","intervalSeconds":60}"#).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.contains("\"unavailable\""), "expected restact_code=unavailable, got: {body}");
        assert!(
            !body.to_lowercase().contains(&manifest_path.to_string_lossy().to_lowercase()),
            "the data-dir path must never reach the response body: {body}"
        );
        assert!(
            !body.to_lowercase().contains("restore"),
            "the operator remediation text must never reach the response body: {body}"
        );
    }

    #[tokio::test]
    async fn refused_schedule_delete_gives_a_generic_store_error_body() {
        let (state, manifest_path, _dir) = state_with_one_schedule().await;
        let id =
            state.regs.snapshot().keys().next().cloned().expect("the sanity schedule from state_with_one_schedule");
        fs::write(&manifest_path, b"not json at all").expect("corrupt the manifest");

        let (status, body) = call_delete_schedule(&state, &id).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.contains("\"unavailable\""), "expected restact_code=unavailable, got: {body}");
        assert!(
            !body.to_lowercase().contains(&manifest_path.to_string_lossy().to_lowercase()),
            "the data-dir path must never reach the response body: {body}"
        );
        assert!(
            !body.to_lowercase().contains("restore"),
            "the operator remediation text must never reach the response body: {body}"
        );
        // The refused delete must never desync the in-memory cache either.
        assert!(
            state.regs.snapshot().contains_key(&id),
            "a refused delete must leave the live registry entry in place"
        );
    }
}
