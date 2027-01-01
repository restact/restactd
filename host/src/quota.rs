//! Per-tenant quotas (Milestone C-3, draft §Security: denial-of-wallet).
//!
//! A fail-closed circuit breaker keyed by principal: cumulative compute
//! (Wasmtime fuel) and invocation count, each with an optional cap. Checked
//! BEFORE dispatch and debited after each request root. Caps come from
//! `RESTACT_QUOTA_FUEL` / `RESTACT_QUOTA_CALLS`; unset → unlimited (no
//! enforcement), preserving the open spike behavior. Accounting is in-memory
//! and cumulative for the process, OR — with `RESTACT_QUOTA_WINDOW_SECS` set —
//! windowed (ADR-0057): a tenant's fuel/calls tally expires that many seconds
//! after its window opened, so the breaker becomes a per-window budget instead
//! of a lifetime one. Expiry is lazy (an expired tally reads as zero; the next
//! debit restarts the window) — no timer or sweep. Storage is NOT windowed:
//! stored bytes are a level, not a rate, and don't expire with time.
//!
//! **Soft cap, bounded overshoot (MOD-C1).** The cap is a cumulative-usage circuit
//! breaker, not a hard rate limit: admission is check-then-debit (the check reads the
//! current total; the debit lands after the request's compute is known), so several
//! requests in flight for the same tenant can each pass the check before any debits.
//! The overshoot is therefore bounded by the tenant's concurrent in-flight requests
//! (≤ `RESTACT_MAX_INFLIGHT`); once the debits land the breaker fail-closes and stays
//! closed for the rest of the accounting window (forever, when unwindowed). A tenant
//! cannot run away, only briefly exceed the line — acceptable for a budget breaker,
//! and it avoids a hot-path reservation on every invocation. A deployment needing an
//! EXACT cap sets a stricter limit, or pairs the quota with the global in-flight cap
//! to bound the overshoot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::http_verb::webhook::account::CostAccount;
use crate::sync::LockExt;

use crate::wasm_exec::{
    DEFAULT_WEBHOOK_ACCOUNT_CALLS, DEFAULT_WEBHOOK_ACCOUNT_FUEL, DEFAULT_WEBHOOK_ACCOUNT_WINDOW_SECS,
};

/// Upper bound on an accepted window (100 years). Anything longer is
/// indistinguishable from lifetime and would overflow the PostgreSQL interval
/// math — where the resulting query error FAILS OPEN, i.e. a fat-fingered huge
/// window would silently turn quota enforcement OFF. Rejected (→ lifetime,
/// warned at startup) instead.
const MAX_WINDOW_SECS: u64 = 100 * 365 * 24 * 60 * 60;

/// Parse a `RESTACT_QUOTA_WINDOW_SECS` value. `Ok(None)` = lifetime (unset or
/// an explicit `0`); `Err(raw)` = set but unusable — the caller warns rather
/// than silently reverting to the lifetime lockout the operator set the var to
/// escape.
fn parse_window(raw: Option<String>) -> Result<Option<u64>, String> {
    let Some(raw) = raw else { return Ok(None) };
    match raw.trim().parse::<u64>() {
        Ok(0) => Ok(None),
        Ok(s) if s <= MAX_WINDOW_SECS => Ok(Some(s)),
        _ => Err(raw),
    }
}

/// The ONE reader of `RESTACT_QUOTA_WINDOW_SECS`, shared by the in-process
/// tally and the PostgreSQL backend so the two can never disagree on the window.
pub(crate) fn window_secs_from_env() -> Result<Option<u64>, String> {
    parse_window(std::env::var("RESTACT_QUOTA_WINDOW_SECS").ok())
}

/// Parse a per-owner cap value for the variable `var`: unset, empty and `off` mean no cap, a whole
/// number is the cap (`0` is a cap of zero), and anything else is an error naming `var` and the
/// counted `unit`.
fn parse_cap(var: &str, unit: &str, raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let v = raw.trim();
    if v.is_empty() || v == "off" {
        return Ok(None);
    }
    // Digits only: `+3`, `-1`, `1e4`, `10k` and `3.0` are all refused, not read as something near.
    if v.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = v.parse::<u64>() {
            return Ok(Some(n));
        }
    }
    Err(format!(
        "{var}='{}' is not a whole number of {unit}, `off` or empty; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

/// Parse a `RESTACT_QUOTA_OBJECTS` value.
pub(crate) fn parse_object_cap(raw: Option<&str>) -> Result<Option<u64>, String> {
    parse_cap("RESTACT_QUOTA_OBJECTS", "objects", raw)
}

/// The ONE reader of `RESTACT_QUOTA_OBJECTS` for the server: the boot refusal for an unusable value.
pub(crate) fn object_cap_from_env() -> Result<Option<u64>, String> {
    parse_object_cap(std::env::var("RESTACT_QUOTA_OBJECTS").ok().as_deref())
}

/// The value a process-isolation worker receives from its parent for the cap `var`: `off` or a number,
/// always set. A worker without it is a broken spawn and refuses to start.
pub(crate) fn cap_for_worker(var: &str, unit: &str, raw: Option<&str>) -> Result<Option<u64>, String> {
    match raw.map(str::trim) {
        None | Some("") => {
            Err(format!("{var} is not set; a worker takes its cap from its parent and refuses to start without it"))
        }
        Some(v) => parse_cap(var, unit, Some(v)),
    }
}

/// Parse a `RESTACT_QUOTA_STORAGE_BYTES` value: the same rules as [`parse_object_cap`].
pub(crate) fn parse_storage_cap(raw: Option<&str>) -> Result<Option<u64>, String> {
    parse_cap("RESTACT_QUOTA_STORAGE_BYTES", "bytes", raw)
}

/// The ONE reader of `RESTACT_QUOTA_STORAGE_BYTES` for the server: the boot refusal for an unusable value.
pub(crate) fn storage_cap_from_env() -> Result<Option<u64>, String> {
    parse_storage_cap(std::env::var("RESTACT_QUOTA_STORAGE_BYTES").ok().as_deref())
}

/// Parse a `RESTACT_QUOTA_VERBS` value (restactd#988): the same rules as [`parse_object_cap`].
pub(crate) fn parse_verb_cap(raw: Option<&str>) -> Result<Option<u64>, String> {
    parse_cap("RESTACT_QUOTA_VERBS", "verbs", raw)
}

/// Why `Executor::verb_creation_gate` refused a creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerbCapRefusal {
    /// The owner already owns the cap many records.
    AtCap,
    /// The count could not be read; the creation is refused with the store-error response.
    Store(String),
}

/// The ONE reader of `RESTACT_QUOTA_VERBS` for the server: the boot refusal for an unusable value.
pub(crate) fn verb_cap_from_env() -> Result<Option<u64>, String> {
    parse_verb_cap(std::env::var("RESTACT_QUOTA_VERBS").ok().as_deref())
}

/// The text a parent hands a worker for a resolved cap.
pub(crate) fn cap_as_env(cap: Option<u64>) -> String {
    cap.map_or_else(|| "off".to_string(), |n| n.to_string())
}

/// The time source of the in-process tally, injectable so a window's rollover needs no sleep.
pub(crate) trait QuotaClock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The real monotonic clock.
pub(crate) struct InstantClock;

impl QuotaClock for InstantClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A clock that moves only when told to.
#[cfg(test)]
pub(crate) struct ManualClock {
    base: Instant,
    offset: Mutex<Duration>,
}

#[cfg(test)]
impl ManualClock {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { base: Instant::now(), offset: Mutex::new(Duration::ZERO) })
    }

    pub(crate) fn advance(&self, by: Duration) {
        *self.offset.lock_safe() += by;
    }
}

#[cfg(test)]
impl QuotaClock for ManualClock {
    fn now(&self) -> Instant {
        self.base + *self.offset.lock_safe()
    }
}

/// Whole seconds, rounded up and never zero, so advice never says to retry before the window opens.
fn ceil_secs(d: Duration) -> u64 {
    d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0)).max(1)
}

/// Which quota dimension refused the caller and — when windowed — how long
/// until it rolls over. Threaded into the 429 (`Retry-After` + the problem
/// `detail`) so a refused caller learns what to do: wait out the window, free
/// stored bytes, or contact the operator.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct QuotaHit {
    /// `"fuel"`, `"calls"`, `"storage"`, `"objects"`, `"verbs"`, `"instances"`, or one of ADR-0094 D6's three egress
    /// dimensions (`"egress_calls"`, `"egress_bytes"`, `"egress_wall_ms"`).
    pub dimension: &'static str,
    /// Seconds until the tenant's window rolls over; `None` when waiting won't
    /// help (lifetime caps, the storage dimension).
    pub retry_after_secs: Option<u64>,
    /// Set only by the parent-side gate that refuses an invocation before its target starts. A
    /// quota met while the target runs leaves it false, on every backend.
    pub pre_run: bool,
    /// The refused tally is an owner's webhook account, not a principal (ADR-0161 D20); only the `detail` reads it.
    pub webhook_account: bool,
}

// `pre_run` is a classification marker, not part of the logged form, which operators and tests pin.
impl std::fmt::Debug for QuotaHit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuotaHit")
            .field("dimension", &self.dimension)
            .field("retry_after_secs", &self.retry_after_secs)
            .finish()
    }
}

impl QuotaHit {
    pub(crate) fn storage() -> Self {
        Self { dimension: "storage", retry_after_secs: None, pre_run: false, webhook_account: false }
    }

    /// The per-owner object-count cap refused a creation. Waiting does not help.
    pub(crate) fn objects() -> Self {
        Self { dimension: "objects", retry_after_secs: None, pre_run: false, webhook_account: false }
    }

    /// The quota hit for a store refusal's dimension (`"storage"` or `"objects"`).
    pub(crate) fn from_refusal(r: &crate::store::ObjectQuotaRefusal) -> Self {
        match r.dimension {
            crate::store::QuotaDimension::Storage => Self::storage(),
            crate::store::QuotaDimension::Objects => Self::objects(),
        }
    }

    /// The per-owner deployed-verb cap refused a creation. Waiting does not help.
    pub(crate) fn verbs() -> Self {
        Self { dimension: "verbs", retry_after_secs: None, pre_run: false, webhook_account: false }
    }

    /// The account's running verbs hold its share of the instance pool. A call that ends frees some of it.
    pub(crate) fn instances() -> Self {
        Self { dimension: "instances", retry_after_secs: Some(1), pre_run: false, webhook_account: false }
    }

    /// The problem-details `detail` line (shared by the HTTP mapping, the
    /// worker wire mapping, and `InvokeError`'s `Display`).
    pub fn detail(&self) -> String {
        match (self.dimension, self.retry_after_secs) {
            ("storage", _) => "per-tenant storage quota exhausted; stored bytes do not \
                               expire with time — delete objects or blobs to free budget"
                .into(),
            ("objects", _) => "per-tenant objects quota exhausted; the object count does not \
                               expire with time — delete objects to free budget"
                .into(),
            ("verbs", _) => "per-tenant verbs quota exhausted; the deployed-verb count does not \
                             expire with time — delete verbs to free budget"
                .into(),
            ("instances", _) => "this caller's running verbs hold their share of the server's instance pool; \
                                 retry when one of them has finished"
                .into(),
            (d, Some(n)) if self.webhook_account => {
                format!("the owner's webhook account {d} quota exhausted; window resets in ~{n}s")
            }
            (d, None) if self.webhook_account => format!("the owner's webhook account {d} quota exhausted"),
            (d, Some(n)) => format!("per-tenant {d} quota exhausted; window resets in ~{n}s"),
            (d, None) => format!("per-tenant {d} quota exhausted"),
        }
    }
}

/// Pluggable cross-node quota ledger (ADR-0050). The default is in-process (the
/// `Mutex<HashMap>` below); the PostgreSQL backend implements this so a tenant's
/// cumulative usage aggregates across NODES — otherwise N nodes each track their own
/// tally and the effective cap is N× the configured one. The caps themselves stay
/// env-configured per node either way. Best-effort on a backend error (logged +
/// treated as no usage / no-op): a transient DB blip degrades the circuit breaker to
/// open rather than failing every request.
pub trait QuotaStore: Send + Sync {
    /// Current cumulative `(fuel, calls)` for `tenant` in a window of `window_secs` seconds (`None`:
    /// lifetime); `(0, 0)` if none / on error. The window is per call because a webhook account's
    /// differs from a principal's (ADR-0161 D20).
    fn usage(&self, tenant: &str, window_secs: Option<u64>) -> (u64, u64);
    /// Current cumulative `(fuel, calls)` for every tenant in `tenants`, in ONE round trip.
    /// A tenant with no usage (or any tenant, on error) is simply absent from the map.
    fn usage_many(&self, tenants: &[String], window_secs: Option<u64>) -> HashMap<String, (u64, u64)>;
    /// Record one invocation's `fuel` + a call against `tenant`, restarting a tally whose window elapsed.
    fn debit(&self, tenant: &str, fuel: u64, window_secs: Option<u64>);
    /// Seconds until `tenant`'s accounting window rolls over (ADR-0057). Only
    /// consulted on the already-refused path (a 429's `Retry-After`), so a
    /// round-trip is fine; `None` when unwindowed/unknown (advisory only).
    fn window_remaining_secs(&self, _tenant: &str, _window_secs: Option<u64>) -> Option<u64> {
        None
    }
    /// Forget all accrued usage (the operator clean-reset).
    fn reset(&self);
}

#[derive(Default, Clone, Copy)]
struct Usage {
    fuel: u64,
    calls: u64,
    /// Start of the current accounting window (ADR-0057). `None` until fuel/calls are
    /// first debited; restamped when a debit lands after the window elapsed. Only
    /// meaningful when a window is configured.
    window_start: Option<Instant>,
    /// ADR-0094 D6 Tier-0 metering: mediated outbound calls, their bytes
    /// (request + response) and their wall time. Tracked in-process per node;
    /// these are cost dimensions, and a cross-node ledger for them is a schema change that
    /// belongs with the operator-facing work, not with the first landing.
    egress_calls: u64,
    egress_bytes: u64,
    egress_wall_ms: u64,
}

pub struct Quotas {
    max_fuel: Option<u64>,
    max_calls: Option<u64>,
    /// ADR-0094 D6's three per-principal egress caps
    /// (`RESTACT_QUOTA_EGRESS_CALLS` / `_BYTES` / `_WALL_MS`). Unset → that
    /// dimension is metered but never gates, which is D6's own posture:
    /// "reported, not gated" until an operator sets a ceiling.
    max_egress_calls: Option<u64>,
    max_egress_bytes: Option<u64>,
    max_egress_wall_ms: Option<u64>,
    /// Accounting window for fuel/calls (`RESTACT_QUOTA_WINDOW_SECS`), ADR-0057.
    /// `None` (unset/`0`) → lifetime cumulative, the original behavior. Applies only
    /// to the in-process tally; a cross-node `backend` judges expiry itself (by the
    /// DB clock, so all nodes agree on the rollover).
    window: Option<Duration>,
    /// In-process tally (the default backend for fuel/calls; ALWAYS the backend for
    /// `storage`). Unused for fuel/calls when `backend` is `Some`.
    usage: Mutex<HashMap<String, Usage>>,
    /// Cross-node ledger (ADR-0050): `Some` on the PostgreSQL backend, else `None`.
    backend: Option<Arc<dyn QuotaStore>>,
    /// Set only inside a process-isolation worker: each hook registrant's remaining allowance
    /// as the parent saw it, and the hook usage this worker accrued for the parent to debit.
    worker_hooks: Option<WorkerHooks>,
    /// The in-process tally's time source; `None` is the system clock.
    clock: Option<Arc<dyn QuotaClock>>,
}

/// What a lifecycle-hook registrant may still spend before the parent's caps refuse them:
/// remaining fuel and remaining calls, `None` for a dimension that has no cap.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HookAllowance {
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuel: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
}

/// A worker's view of lifecycle-hook metering. The worker holds no caps of its own, so the
/// parent hands it each registrant's remaining allowance (`None`: no caps are configured) and
/// takes back one `(registrant, fuel)` entry per hook that ran, to debit on its own ledger. A
/// hook runs only while the registrant's usage in this invocation is below the allowance, the
/// same `>=` test the parent's cap check applies; a registrant the parent did not list is refused.
struct WorkerHooks {
    allowance: Option<HashMap<String, HookAllowance>>,
    usage: Mutex<Vec<(String, u64)>>,
}

impl Quotas {
    /// Build from the environment (`RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS`,
    /// `RESTACT_QUOTA_STORAGE_BYTES`), in-process tally.
    pub fn from_env() -> Self {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Build from a variable lookup instead of the process environment, so a test sets the
    /// `RESTACT_QUOTA_*` values without racing other tests. `from_env` is this over `std::env::var`.
    pub(crate) fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let parse = |k: &str| lookup(k).and_then(|v| v.parse::<u64>().ok());
        Self {
            max_fuel: parse("RESTACT_QUOTA_FUEL"),
            max_calls: parse("RESTACT_QUOTA_CALLS"),
            max_egress_calls: parse("RESTACT_QUOTA_EGRESS_CALLS"),
            max_egress_bytes: parse("RESTACT_QUOTA_EGRESS_BYTES"),
            max_egress_wall_ms: parse("RESTACT_QUOTA_EGRESS_WALL_MS"),
            window: parse_window(lookup("RESTACT_QUOTA_WINDOW_SECS")).ok().flatten().map(Duration::from_secs),
            usage: Mutex::new(HashMap::new()),
            backend: None,
            worker_hooks: None,
            clock: None,
        }
    }

    /// The same ledger reading its time from `clock`.
    #[cfg(test)]
    pub(crate) fn with_clock(self, clock: Arc<dyn QuotaClock>) -> Self {
        Self { clock: Some(clock), ..self }
    }

    fn now(&self) -> Instant {
        self.clock.as_ref().map_or_else(Instant::now, |c| c.now())
    }

    /// [`Self::with_backend`] over a variable lookup.
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn with_backend_lookup(backend: Arc<dyn QuotaStore>, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        Self { backend: Some(backend), ..Self::from_lookup(lookup) }
    }

    /// `Some(hit)` if `account` is at or over a cap, as [`Self::exceeded`] answers for a principal. A webhook
    /// account is checked whether or not a principal cap is set, and its refusal names it (ADR-0161 D20).
    pub(crate) fn exceeded_account(&self, account: &CostAccount) -> Option<QuotaHit> {
        match account {
            CostAccount::Principal(label) => self.exceeded(label),
            CostAccount::Webhook(_) => self.exceeded_key(&account.quota_key(), true),
        }
    }

    /// Record one call's compute against `account`. A webhook account's tally is kept whether or not a
    /// principal cap is set.
    pub(crate) fn debit_account(&self, account: &CostAccount, fuel: u64) {
        self.debit_key(&account.quota_key(), fuel, account.is_webhook());
    }

    /// [`Self::egress_exceeded`] for `account`.
    pub(crate) fn egress_exceeded_account(&self, account: &CostAccount) -> Option<QuotaHit> {
        self.egress_exceeded_key(&account.quota_key(), account.is_webhook())
    }

    /// [`Self::debit_egress`] for `account`.
    pub(crate) fn debit_egress_account(&self, account: &CostAccount, bytes: u64, wall_ms: u64) {
        self.debit_egress_key(&account.quota_key(), bytes, wall_ms, account.is_webhook());
    }

    /// Test seam: the `(fuel, calls)` tally of `account` in the current window.
    #[cfg(test)]
    pub(crate) fn account_usage(&self, account: &CostAccount) -> (u64, u64) {
        self.tally(account)
    }

    /// [`Self::account_usage`] for a test that prints the numbers: code scanning takes a call with `account` in
    /// its name for account data.
    #[cfg(test)]
    pub(crate) fn tally(&self, account: &CostAccount) -> (u64, u64) {
        let key = account.quota_key();
        match &self.backend {
            Some(b) => b.usage(&key, self.window_secs_of(account.is_webhook())),
            None => {
                let cur = self.usage.lock_safe().get(&key).copied().unwrap_or_default();
                if self.expired_for(account.is_webhook(), &cur) {
                    (0, 0)
                } else {
                    (cur.fuel, cur.calls)
                }
            }
        }
    }

    /// Test seam: set the in-process `(fuel, calls)` tally of `account` as if that much had been spent.
    #[cfg(test)]
    pub(crate) fn seed_account_usage(&self, account: &CostAccount, fuel: u64, calls: u64) {
        let mut u = self.usage.lock_safe();
        let e = u.entry(account.quota_key()).or_default();
        e.fuel = fuel;
        e.calls = calls;
        e.window_start = Some(self.now());
    }

    /// Test seam: the three egress tallies of `account`.
    #[cfg(test)]
    pub(crate) fn account_egress_usage(&self, account: &CostAccount) -> (u64, u64, u64) {
        self.egress_usage(&account.quota_key())
    }

    /// The ledger of a process-isolation worker: no caps, no tally, but its hooks are gated on
    /// the parent's `allowance` and their usage is recorded for the parent
    /// ([`Self::take_hook_usage`]).
    pub fn for_worker(allowance: Option<Vec<HookAllowance>>) -> Self {
        let allowance = allowance.map(|v| v.into_iter().map(|a| (a.owner.clone(), a)).collect());
        Self { worker_hooks: Some(WorkerHooks { allowance, usage: Mutex::new(Vec::new()) }), ..Self::from_env() }
    }

    /// Would a lifecycle hook registered by `owner` be refused for being over quota? In a worker
    /// this counts what the registrant's hooks already spent in this invocation against the
    /// allowance the parent sent, so a registrant who crosses the cap mid-invocation gets no
    /// further hook compute.
    pub fn hook_refused(&self, owner: &str) -> bool {
        match &self.worker_hooks {
            Some(WorkerHooks { allowance: None, .. }) => false,
            Some(WorkerHooks { allowance: Some(map), usage }) => match map.get(owner) {
                None => true,
                Some(HookAllowance { fuel, calls, .. }) => {
                    let u = usage.lock_safe();
                    let (spent, n) = u
                        .iter()
                        .filter(|(o, _)| o == owner)
                        .fold((0u64, 0u64), |(f, n), (_, x)| (f.saturating_add(*x), n + 1));
                    fuel.is_some_and(|m| spent >= m) || calls.is_some_and(|m| n >= m)
                }
            },
            None => self.is_exceeded(owner),
        }
    }

    /// Each registrant's remaining allowance, for a worker. `None` when no fuel or calls cap is
    /// configured (nothing to gate, and `owners` is never called). Otherwise every registrant's
    /// usage is read in one batched call.
    pub fn hook_allowances(
        &self,
        owners: impl FnOnce() -> std::collections::HashSet<String>,
    ) -> Option<Vec<HookAllowance>> {
        if !self.enabled() {
            return None;
        }
        let owners: Vec<String> = owners().into_iter().collect();
        if owners.is_empty() {
            return Some(Vec::new());
        }
        let used: HashMap<String, (u64, u64)> = match &self.backend {
            Some(b) => b.usage_many(&owners, self.window.map(|w| w.as_secs())),
            None => {
                let tally = self.usage.lock_safe();
                owners
                    .iter()
                    .filter_map(|o| {
                        let cur = tally.get(o).copied()?;
                        Some((o.clone(), if self.expired(&cur) { (0, 0) } else { (cur.fuel, cur.calls) }))
                    })
                    .collect()
            }
        };
        Some(
            owners
                .into_iter()
                .map(|owner| {
                    let (fuel, calls) = used.get(&owner).copied().unwrap_or((0, 0));
                    HookAllowance {
                        fuel: self.max_fuel.map(|m| m.saturating_sub(fuel)),
                        calls: self.max_calls.map(|m| m.saturating_sub(calls)),
                        owner,
                    }
                })
                .collect(),
        )
    }

    /// Charge one lifecycle hook's compute to its registrant: against this ledger in the host
    /// process, or recorded for the parent to debit when running in a worker.
    pub fn debit_hook(&self, owner: &str, fuel: u64) {
        match &self.worker_hooks {
            Some(w) => w.usage.lock_safe().push((owner.to_string(), fuel)),
            None => self.debit(owner, fuel),
        }
    }

    /// The hook usage a worker recorded, drained.
    pub fn take_hook_usage(&self) -> Vec<(String, u64)> {
        self.worker_hooks.as_ref().map(|w| std::mem::take(&mut *w.usage.lock_safe())).unwrap_or_default()
    }

    /// One startup line echoing the resolved quota posture, plus a warning when
    /// `RESTACT_QUOTA_WINDOW_SECS` is set but unusable — otherwise a typo (`1h`,
    /// `-1`, an absurd magnitude) silently reverts to the lifetime lockout the
    /// operator set the var to escape. Called once by the parent `serve` (not
    /// the worker, which would duplicate it per invocation). The posture line
    /// is INFO, so an explicit `RESTACT_LOG=warn` hides it while leaving the
    /// window warning (WARN) visible — a pin already asserts this
    /// (`adr0100_b6_c7b_final_sites.rs`'s
    /// `b6c7b_restact_log_warn_hides_the_quota_posture_info_line_but_not_the_window_warning`).
    pub fn log_config(&self, storage_cap: Option<u64>, object_cap: Option<u64>, webhook_account: bool) {
        if let Err(raw) = window_secs_from_env() {
            // Flattened onto one line (ADR-0100 B.6 site_pin.rs's raw-source
            // layout constraint) — the runtime bytes are unchanged, since a
            // `\`+newline continuation elides to the same string at compile
            // time as the equivalent single-line literal.
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: RESTACT_QUOTA_WINDOW_SECS='{raw}' is not a whole number of seconds in 1..={MAX_WINDOW_SECS}; quota window OFF — caps are lifetime cumulative"
            );
        }
        if self.enabled() || storage_cap.is_some() || object_cap.is_some() || webhook_account {
            let show = |v: Option<u64>| v.map_or("off".to_string(), |n| n.to_string());
            tracing::info!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "quota: fuel={} calls={} storage_bytes={} objects={} window={}{}",
                show(self.max_fuel),
                show(self.max_calls),
                show(storage_cap),
                show(object_cap),
                self.window.map_or("lifetime".to_string(), |w| format!("{}s", w.as_secs())),
                self.webhook_posture(webhook_account),
            );
        }
    }

    /// The webhook account's effective caps for the boot line, each marked when it is the default rather
    /// than the operator's (ADR-0161 D20); empty when verification is off.
    fn webhook_posture(&self, on: bool) -> String {
        if !on {
            return String::new();
        }
        let note = |set: bool| if set { "" } else { " (default)" };
        format!(
            " webhook: calls={}{} fuel={}{} window={}s{}",
            self.max_calls.unwrap_or(DEFAULT_WEBHOOK_ACCOUNT_CALLS),
            note(self.max_calls.is_some()),
            self.max_fuel.unwrap_or(DEFAULT_WEBHOOK_ACCOUNT_FUEL),
            note(self.max_fuel.is_some()),
            self.window.map_or(DEFAULT_WEBHOOK_ACCOUNT_WINDOW_SECS, |w| w.as_secs()),
            note(self.window.is_some()),
        )
    }

    /// Has `u`'s accounting window elapsed? Always `false` without a configured window.
    fn expired(&self, u: &Usage) -> bool {
        matches!((self.window, u.window_start), (Some(w), Some(s)) if self.now().saturating_duration_since(s) >= w)
    }

    /// The accounting window of the ledger `key`: a webhook account's is the operator's, else a day
    /// (ADR-0161 D20); a principal's is the operator's, else lifetime.
    fn window_of(&self, webhook: bool) -> Option<Duration> {
        if webhook {
            Some(self.window.unwrap_or(Duration::from_secs(DEFAULT_WEBHOOK_ACCOUNT_WINDOW_SECS)))
        } else {
            self.window
        }
    }

    fn window_secs_of(&self, webhook: bool) -> Option<u64> {
        self.window_of(webhook).map(|w| w.as_secs())
    }

    /// The `(fuel, calls)` caps of the ledger `key`: an operator's cap for either, else a webhook account's
    /// default for it (ADR-0161 D20); a principal with none is uncapped.
    fn caps_of(&self, webhook: bool) -> (Option<u64>, Option<u64>) {
        if webhook {
            (
                Some(self.max_fuel.unwrap_or(DEFAULT_WEBHOOK_ACCOUNT_FUEL)),
                Some(self.max_calls.unwrap_or(DEFAULT_WEBHOOK_ACCOUNT_CALLS)),
            )
        } else {
            (self.max_fuel, self.max_calls)
        }
    }

    fn expired_for(&self, webhook: bool, u: &Usage) -> bool {
        matches!((self.window_of(webhook), u.window_start), (Some(w), Some(s)) if self.now().saturating_duration_since(s) >= w)
    }

    /// Env-configured caps, but a cross-node ledger (ADR-0050) — the PostgreSQL
    /// backend, so the cumulative tally aggregates across nodes. Only the `postgres`
    /// feature constructs a `QuotaStore` to pass here.
    #[cfg(feature = "postgres")]
    pub fn with_backend(backend: Arc<dyn QuotaStore>) -> Self {
        Self { backend: Some(backend), ..Self::from_env() }
    }

    /// Explicit fuel/calls caps, in-process tally, no cross-node backend — the
    /// test-only counterpart to `from_env` (which reads process-global env, a
    /// hazard under parallel tests — see `WasmtimeExecutor::set_quotas`, its one
    /// caller). Storage/window stay unconfigured; add fields here if a test
    /// needs them.
    #[cfg(test)]
    pub(crate) fn for_test(max_fuel: Option<u64>, max_calls: Option<u64>) -> Self {
        Self {
            max_fuel,
            max_calls,
            max_egress_calls: None,
            max_egress_bytes: None,
            max_egress_wall_ms: None,
            window: None,
            usage: Mutex::new(HashMap::new()),
            backend: None,
            worker_hooks: None,
            clock: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_backend(max_fuel: Option<u64>, backend: Arc<dyn QuotaStore>) -> Self {
        // A backend is a ledger to write to, so metering is on even with no cap.
        Self { backend: Some(backend), ..Self::for_test(max_fuel.or(Some(u64::MAX)), None) }
    }

    fn enabled(&self) -> bool {
        self.max_fuel.is_some() || self.max_calls.is_some()
    }

    /// True if `principal` is at or over either cap (fail-closed).
    pub fn is_exceeded(&self, principal: &str) -> bool {
        self.exceeded(principal).is_some()
    }

    /// `Some(hit)` if `principal` is at or over a cap (fail-closed), naming the
    /// dimension that tripped and — when windowed — the seconds until rollover.
    pub fn exceeded(&self, principal: &str) -> Option<QuotaHit> {
        self.exceeded_key(principal, false)
    }

    /// [`Self::exceeded`] over a ledger key; `webhook` marks a webhook account, which is checked even when
    /// no principal cap enables the ledger and whose refusal names it.
    fn exceeded_key(&self, principal: &str, webhook: bool) -> Option<QuotaHit> {
        if !webhook && !self.enabled() {
            return None;
        }
        let (fuel, calls) = match &self.backend {
            Some(b) => b.usage(principal, self.window_secs_of(webhook)),
            None => {
                let cur = self.usage.lock_safe().get(principal).copied().unwrap_or_default();
                // An expired window reads as zero without mutating (a tripped tenant
                // recovers on the read path — no debit ever reaches them otherwise);
                // the next debit does the actual reset + restamp.
                if self.expired_for(webhook, &cur) {
                    (0, 0)
                } else {
                    (cur.fuel, cur.calls)
                }
            }
        };
        let (max_fuel, max_calls) = self.caps_of(webhook);
        let dimension = if max_fuel.is_some_and(|m| fuel >= m) {
            "fuel"
        } else if max_calls.is_some_and(|m| calls >= m) {
            "calls"
        } else {
            return None;
        };
        // Only computed on the refused path (cold): remaining window = advisory
        // Retry-After. Lifetime caps get None — waiting genuinely won't help.
        let retry_after_secs = self.window_of(webhook).and_then(|w| match &self.backend {
            Some(b) => b.window_remaining_secs(principal, Some(w.as_secs())),
            None => self
                .usage
                .lock_safe()
                .get(principal)
                .and_then(|u| u.window_start)
                .and_then(|s| w.checked_sub(self.now().saturating_duration_since(s)))
                .map(ceil_secs), // round up; never advise 0
        });
        Some(QuotaHit { dimension, retry_after_secs, pre_run: false, webhook_account: webhook })
    }

    /// Record one invocation's compute against `principal`.
    pub fn debit(&self, principal: &str, fuel: u64) {
        self.debit_key(principal, fuel, false);
    }

    /// [`Self::debit`] over a ledger key; `webhook` marks a webhook account, whose tally is kept even when
    /// no cap enables the ledger.
    fn debit_key(&self, principal: &str, fuel: u64, webhook: bool) {
        if !webhook && !self.enabled() {
            return;
        }
        if let Some(b) = &self.backend {
            b.debit(principal, fuel, self.window_secs_of(webhook));
            return;
        }
        let mut u = self.usage.lock_safe();
        let e = u.entry(principal.to_string()).or_default();
        if self.expired_for(webhook, e) {
            // Lazy window rollover (ADR-0057): the tally restarts, storage stays.
            e.fuel = 0;
            e.calls = 0;
            e.egress_calls = 0;
            e.egress_bytes = 0;
            e.egress_wall_ms = 0;
            e.window_start = None;
        }
        if e.window_start.is_none() {
            e.window_start = Some(self.now());
        }
        e.fuel = e.fuel.saturating_add(fuel);
        e.calls = e.calls.saturating_add(1);
    }

    /// ADR-0094 D6: is `principal` at or over one of the three egress caps —
    /// checked BEFORE a mediated call runs, with the call itself counted (`+1`),
    /// `None` when no egress cap is set:
    /// D6 meters unconditionally but gates only what an operator capped.
    pub fn egress_exceeded(&self, principal: &str) -> Option<QuotaHit> {
        self.egress_exceeded_key(principal, false)
    }

    fn egress_exceeded_key(&self, principal: &str, webhook: bool) -> Option<QuotaHit> {
        let u = self.usage.lock_safe().get(principal).copied().unwrap_or_default();
        let (calls, bytes, wall) =
            if self.expired_for(webhook, &u) { (0, 0, 0) } else { (u.egress_calls, u.egress_bytes, u.egress_wall_ms) };
        let dimension = if self.max_egress_calls.is_some_and(|m| calls.saturating_add(1) > m) {
            "egress_calls"
        } else if self.max_egress_bytes.is_some_and(|m| bytes >= m) {
            "egress_bytes"
        } else if self.max_egress_wall_ms.is_some_and(|m| wall >= m) {
            "egress_wall_ms"
        } else {
            return None;
        };
        let retry_after_secs = self.window_of(webhook).and_then(|w| {
            self.usage
                .lock_safe()
                .get(principal)
                .and_then(|u| u.window_start)
                .and_then(|s| w.checked_sub(self.now().saturating_duration_since(s)))
                .map(ceil_secs)
        });
        Some(QuotaHit { dimension, retry_after_secs, pre_run: false, webhook_account: webhook })
    }

    /// ADR-0094 D6: record one mediated call's MEASURED facts against
    /// `principal` — one call, its request+response bytes, its wall time. Always
    /// tallied (even with no cap configured) so an operator who sets a cap later
    /// is not starting from a blank ledger mid-window, and so a refusal past the
    /// policy gate still costs its caller a call.
    pub fn debit_egress(&self, principal: &str, bytes: u64, wall_ms: u64) {
        self.debit_egress_key(principal, bytes, wall_ms, false);
    }

    fn debit_egress_key(&self, principal: &str, bytes: u64, wall_ms: u64, webhook: bool) {
        let mut u = self.usage.lock_safe();
        let e = u.entry(principal.to_string()).or_default();
        if self.expired_for(webhook, e) {
            e.fuel = 0;
            e.calls = 0;
            e.egress_calls = 0;
            e.egress_bytes = 0;
            e.egress_wall_ms = 0;
            e.window_start = None;
        }
        if e.window_start.is_none() {
            e.window_start = Some(self.now());
        }
        e.egress_calls = e.egress_calls.saturating_add(1);
        e.egress_bytes = e.egress_bytes.saturating_add(bytes);
        e.egress_wall_ms = e.egress_wall_ms.saturating_add(wall_ms);
    }

    /// Test seam: the three egress tallies for `principal`.
    #[cfg(test)]
    pub(crate) fn egress_usage(&self, principal: &str) -> (u64, u64, u64) {
        let u = self.usage.lock_safe().get(principal).copied().unwrap_or_default();
        (u.egress_calls, u.egress_bytes, u.egress_wall_ms)
    }

    /// Test seam: set the three egress caps without process-global env.
    #[cfg(test)]
    pub(crate) fn set_egress_caps(&mut self, calls: Option<u64>, bytes: Option<u64>, wall_ms: Option<u64>) {
        self.max_egress_calls = calls;
        self.max_egress_bytes = bytes;
        self.max_egress_wall_ms = wall_ms;
    }

    /// Forget all accrued usage (the operator clean-reset, ADR-0047). The
    /// configured caps stay — only the tallies reset, exactly as on a restart.
    pub fn reset(&self) {
        if let Some(b) = &self.backend {
            b.reset();
        }
        // Always clear the in-process tally too — it holds the per-node `storage`
        // counter even when a cross-node backend owns fuel/calls.
        self.usage.lock_safe().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quotas(max_fuel: Option<u64>, max_calls: Option<u64>) -> Quotas {
        Quotas {
            max_egress_calls: None,
            max_egress_bytes: None,
            max_egress_wall_ms: None,
            max_fuel,
            max_calls,
            window: None,
            usage: Mutex::new(HashMap::new()),
            backend: None,
            worker_hooks: None,
            clock: None,
        }
    }

    #[test]
    fn egress_debits_the_measured_facts_and_a_cap_refuses_the_next_call() {
        // ADR-0094 D6 Tier-0 metering: calls, bytes (request + response) and
        // wall time, debited from what the call MEASURED — not an estimate, and
        // not a constant.
        let mut q = Quotas::for_test(None, None);
        assert_eq!(q.egress_usage("alice"), (0, 0, 0));
        // Metered even with no cap configured, so an operator who sets one later
        // is not starting from a blank ledger mid-window.
        q.debit_egress("alice", 1200, 42);
        q.debit_egress("alice", 300, 8);
        assert_eq!(q.egress_usage("alice"), (2, 1500, 50));
        assert_eq!(q.egress_usage("bob"), (0, 0, 0), "per principal");
        // No caps → metered, never gated (D6's "reported, not gated" posture).
        assert!(q.egress_exceeded("alice").is_none());
        // Each dimension gates independently, and names itself.
        q.set_egress_caps(Some(2), None, None);
        let hit = q.egress_exceeded("alice").expect("calls cap");
        assert_eq!(hit.dimension, "egress_calls");
        assert!(hit.detail().contains("egress_calls"), "{}", hit.detail());
        q.set_egress_caps(Some(99), Some(1500), None);
        assert_eq!(q.egress_exceeded("alice").map(|h| h.dimension), Some("egress_bytes"));
        q.set_egress_caps(Some(99), Some(99_999), Some(50));
        assert_eq!(q.egress_exceeded("alice").map(|h| h.dimension), Some("egress_wall_ms"));
        q.set_egress_caps(Some(99), Some(99_999), Some(99_999));
        assert!(q.egress_exceeded("alice").is_none());
        // The check counts the call about to run (`+1`), the storage precedent:
        // a principal with 2 calls and a cap of 3 is admitted, one with a cap of
        // 2 is not.
        q.set_egress_caps(Some(3), None, None);
        assert!(q.egress_exceeded("alice").is_none());
        q.set_egress_caps(Some(2), None, None);
        assert!(q.egress_exceeded("alice").is_some());
    }

    #[test]
    fn worker_ledger_gates_hooks_on_the_remaining_allowance_and_records_usage_for_the_parent() {
        let allow = |owner: &str, fuel, calls| HookAllowance { owner: owner.into(), fuel, calls };
        let q = Quotas::for_worker(Some(vec![
            allow("bob", Some(0), None),
            allow("alice", Some(10), None),
            allow("dan", None, Some(2)),
        ]));
        assert!(q.hook_refused("bob"), "no allowance left: refused from the start");
        assert!(!q.hook_refused("alice"));
        assert!(q.hook_refused("nobody"), "a registrant the parent did not list is refused");
        q.debit_hook("alice", 7);
        assert!(!q.hook_refused("alice"), "7 of 10 spent");
        q.debit_hook("alice", 3);
        assert!(q.hook_refused("alice"), "the allowance is reached: the same >= test the caps use");
        q.debit_hook("dan", 1);
        assert!(!q.hook_refused("dan"));
        q.debit_hook("dan", 1);
        assert!(q.hook_refused("dan"), "calls allowance reached");
        assert!(!Quotas::for_worker(None).hook_refused("anyone"), "no caps: nothing is gated");
        let q = Quotas::for_worker(Some(vec![allow("alice", Some(10), None)]));
        q.debit_hook("alice", 7);
        q.debit_hook("alice", 3);
        assert_eq!(q.take_hook_usage(), vec![("alice".to_string(), 7), ("alice".to_string(), 3)]);
        assert!(q.take_hook_usage().is_empty());
        // In the host process the same call debits the real ledger.
        let host = Quotas::for_test(Some(10), None);
        host.debit_hook("carol", 10);
        assert!(host.hook_refused("carol"));
    }

    #[test]
    fn hook_allowances_are_the_remainder_and_are_skipped_without_a_cap() {
        let owners = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<std::collections::HashSet<_>>();
        let uncapped = Quotas::for_test(None, None);
        assert!(uncapped.hook_allowances(|| unreachable!("no cap: the registry is not scanned")).is_none());
        let q = Quotas::for_test(Some(100), Some(3));
        q.debit("bob", 60);
        q.debit("carol", 500);
        let mut got = q.hook_allowances(|| owners(&["bob", "carol", "dan"])).unwrap();
        got.sort_by(|a, b| a.owner.cmp(&b.owner));
        let a = |owner: &str, fuel, calls| HookAllowance { owner: owner.into(), fuel: Some(fuel), calls: Some(calls) };
        assert_eq!(got, vec![a("bob", 40, 2), a("carol", 0, 2), a("dan", 100, 3)]);
    }

    #[test]
    fn disabled_quotas_never_enforce() {
        let q = quotas(None, None);
        assert!(!q.enabled());
        assert!(!q.is_exceeded("alice"));
        // Debiting a disabled quota is a no-op (no entry is created).
        q.debit("alice", 1_000_000);
        assert!(!q.is_exceeded("alice"));
        assert!(q.usage.lock_safe().is_empty());
    }

    #[test]
    fn fuel_cap_trips_at_or_over_limit() {
        let q = quotas(Some(100), None);
        assert!(q.enabled());
        assert!(!q.is_exceeded("alice"));
        q.debit("alice", 60);
        assert!(!q.is_exceeded("alice")); // 60 < 100
        q.debit("alice", 40);
        assert!(q.is_exceeded("alice")); // 100 >= 100 → fail-closed
                                         // A different principal has independent accounting.
        assert!(!q.is_exceeded("bob"));
    }

    #[test]
    fn call_cap_trips_independently_and_saturates() {
        let q = quotas(None, Some(2));
        q.debit("p", 0);
        assert!(!q.is_exceeded("p")); // 1 call
        q.debit("p", u64::MAX);
        q.debit("p", u64::MAX); // saturating_add must not panic/overflow
        assert!(q.is_exceeded("p")); // >= 2 calls
    }

    #[test]
    fn windowed_quota_recovers_after_the_window() {
        let q = Quotas { window: Some(Duration::from_millis(50)), ..quotas(Some(100), None) };
        q.debit("alice", 100);
        assert!(q.is_exceeded("alice"), "tripped within the window");
        std::thread::sleep(Duration::from_millis(60));
        assert!(!q.is_exceeded("alice"), "expired window reads as zero (no debit needed)");
        q.debit("alice", 30);
        assert!(!q.is_exceeded("alice"), "debit after rollover restarts the tally");
        q.debit("alice", 70);
        assert!(q.is_exceeded("alice"), "the cap still enforces within the new window");
    }

    #[test]
    fn windowed_calls_cap_rolls_over() {
        // The calls dimension through a rollover. (The storage half of this test pinned the
        // in-memory write meter; stored bytes are the store's residency tally, which a
        // window never touches by construction.)
        let q = Quotas { window: Some(Duration::from_millis(50)), ..quotas(None, Some(2)) };
        q.debit("alice", 0);
        q.debit("alice", 0);
        assert!(q.is_exceeded("alice"), "2 calls >= cap 2");
        std::thread::sleep(Duration::from_millis(60));
        assert!(!q.is_exceeded("alice"), "calls tally expired with the window");
        q.debit("alice", 0); // rollover happens on this debit
        assert!(!q.is_exceeded("alice"), "1 call in the new window");
    }

    #[test]
    fn parse_storage_cap_reads_unset_empty_off_zero_and_numbers() {
        assert_eq!(parse_storage_cap(None), Ok(None), "unset: no cap");
        assert_eq!(parse_storage_cap(Some("")), Ok(None), "empty: no cap");
        assert_eq!(parse_storage_cap(Some("  ")), Ok(None), "blank: no cap");
        assert_eq!(parse_storage_cap(Some("off")), Ok(None), "off: no cap");
        assert_eq!(parse_storage_cap(Some("0")), Ok(Some(0)), "0 is a cap of zero, not no cap");
        assert_eq!(parse_storage_cap(Some("1048576")), Ok(Some(1_048_576)));
        assert_eq!(parse_storage_cap(Some(" 100 ")), Ok(Some(100)), "surrounding whitespace is trimmed");
    }

    #[test]
    fn parse_storage_cap_refuses_everything_else_naming_the_variable() {
        for bad in ["10GB", "10k", "-1", "+3", "1e4", "3.0", "abc", "18446744073709551616"] {
            let e = parse_storage_cap(Some(bad)).expect_err(bad);
            assert!(e.contains("RESTACT_QUOTA_STORAGE_BYTES"), "{bad}: the error names the variable: {e}");
            assert!(e.contains("bytes"), "{bad}: and the unit: {e}");
        }
    }

    #[test]
    fn exceeded_names_the_dimension_and_window_rollover() {
        // Windowed: the hit names what tripped and how long until recovery.
        let q = Quotas { window: Some(Duration::from_secs(60)), ..quotas(Some(100), None) };
        assert_eq!(q.exceeded("alice"), None);
        q.debit("alice", 100);
        let hit = q.exceeded("alice").expect("tripped");
        assert_eq!(hit.dimension, "fuel");
        let retry = hit.retry_after_secs.expect("windowed → rollover advice");
        assert!((1..=61).contains(&retry), "remaining window, rounded up: {retry}");
        // Lifetime: no rollover to advise (waiting won't help).
        let q = quotas(None, Some(1));
        q.debit("bob", 0);
        let hit = q.exceeded("bob").expect("tripped");
        assert_eq!(hit.dimension, "calls");
        assert_eq!(hit.retry_after_secs, None);
        // Storage: fixed hit, never time-based.
        assert_eq!(QuotaHit::storage().retry_after_secs, None);
        assert!(QuotaHit::storage().detail().contains("delete objects or blobs"));
    }

    #[test]
    fn parse_window_accepts_seconds_and_rejects_garbage() {
        // Unset / explicit 0 → lifetime, silently (documented semantics).
        assert_eq!(parse_window(None), Ok(None));
        assert_eq!(parse_window(Some("0".into())), Ok(None));
        // Valid (with tolerant whitespace).
        assert_eq!(parse_window(Some("86400".into())), Ok(Some(86400)));
        assert_eq!(parse_window(Some(" 60 ".into())), Ok(Some(60)));
        // Set-but-unusable → Err(raw), so startup can warn instead of silently
        // reverting to the lifetime lockout: units, negatives, absurd magnitude.
        assert_eq!(parse_window(Some("1h".into())), Err("1h".into()));
        assert_eq!(parse_window(Some("-5".into())), Err("-5".into()));
        assert_eq!(parse_window(Some(u64::MAX.to_string())), Err(u64::MAX.to_string()));
        assert_eq!(parse_window(Some((MAX_WINDOW_SECS + 1).to_string())), Err((MAX_WINDOW_SECS + 1).to_string()));
        assert_eq!(parse_window(Some(MAX_WINDOW_SECS.to_string())), Ok(Some(MAX_WINDOW_SECS)));
    }

    #[test]
    fn from_env_unset_is_disabled() {
        // With neither RESTACT_QUOTA_* set (the default in the test process), the
        // circuit breaker is open. We do not mutate the env here to avoid racing
        // other tests that construct executors.
        let q = Quotas::from_env();
        assert!(!q.is_exceeded("anyone"));
    }

    #[test]
    fn reset_forgets_tallies_but_keeps_caps() {
        // ADR-0047: the clean-reset clears accrued usage exactly like a restart;
        // the configured caps keep enforcing for new work.
        let q = quotas(Some(100), None);
        q.debit("alice", 100);
        assert!(q.is_exceeded("alice"));
        q.reset();
        assert!(!q.is_exceeded("alice"), "tally forgotten");
        q.debit("alice", 100);
        assert!(q.is_exceeded("alice"), "caps still enforce after reset");
    }
}
