//! The webhook replay guard's types and pure rules (ADR-0161 D21). The guard itself is behind
//! `SharedState`: `webhook_claim`, `webhook_start`, `webhook_accept`, `webhook_release`.

/// The SHA-256 of the route, the reference path and the computed MAC.
pub(crate) type ReplayId = [u8; 32];
/// The first 16 bytes of the SHA-256 of the webhook account key.
pub(crate) type OwnerTag = [u8; 16];

pub(crate) const DEFAULT_HOST_CAP: usize = 262_144;
/// The two cap variables; every read and every message names them through these.
pub(crate) const HOST_CAP_VAR: &str = "RESTACT_WEBHOOK_MAX_REPLAY_IDS";
pub(crate) const OWNER_CAP_VAR: &str = "RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER";
/// PostgreSQL: how long a cached count is reused (ADR-0161 D21).
const COUNT_REFRESH_SECS: u64 = 10;

/// 128 random bits naming whoever holds a pending claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HolderToken([u8; 16]);

#[cfg(test)]
thread_local! {
    /// Makes this thread's next tokens fail, as a failed system random source does.
    pub(crate) static RANDOM_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl HolderToken {
    /// `None` when the system source of randomness fails; the caller refuses the claim.
    pub(crate) fn random() -> Option<Self> {
        #[cfg(test)]
        if RANDOM_DOWN.get() {
            return None;
        }
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).ok()?;
        Some(Self(b))
    }
    #[allow(dead_code)] // a shared store rebuilds the token it persisted
    pub(crate) fn from_bytes(b: [u8; 16]) -> Self {
        Self(b)
    }
    #[allow(dead_code)] // a shared store persists the token
    pub(crate) fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// How long an identity is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retention {
    /// Until this unix second (a timestamped scheme: the signed timestamp plus 360 s).
    Until(u64),
    /// This many seconds on the store's own clock (`github`: 72 h).
    For(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FullScope {
    Owner,
    Host,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WebhookClaim {
    Claimed(HolderToken),
    Accepted,
    InFlight,
    Full(FullScope),
    /// The guard could not be read or written, or no holder token could be made: refused, with nothing known
    /// about another holder.
    Unavailable,
}

/// What the start re-stamp answers: run the verb, or the answer `webhook_claim` would now give.
#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)] // a store that can lose a claim answers these; the in-process guard never does
pub(crate) enum WebhookStart {
    Run,
    InFlight,
    Accepted,
    /// The claim is gone or the guard could not be read: the verb must not run, and no other holder is known.
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayCaps {
    pub host: usize,
    /// `None`: the per-owner cap is off.
    pub per_owner: Option<usize>,
}

impl ReplayCaps {
    /// `RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER`, raw. An error names the variable.
    pub(crate) fn parse(host: Option<&str>, per_owner: Option<&str>) -> Result<ReplayCaps, String> {
        const HOST_VAR: &str = HOST_CAP_VAR;
        const OWNER_VAR: &str = OWNER_CAP_VAR;
        // Whitespace around a value is ignored, as for the other caps; a refusal echoes the value escaped.
        let whole = |v: &str, var: &str| -> Result<usize, String> {
            let v = v.trim();
            let shown = crate::egress::escape_field(v);
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{var} must be a whole number, got '{shown}'"));
            }
            v.parse::<usize>().map_err(|_| format!("{var} is out of range: '{shown}'"))
        };
        let host = match host {
            None => DEFAULT_HOST_CAP,
            Some(v) => match whole(v, HOST_VAR)? {
                0 => return Err(format!("{HOST_VAR} must be at least 1")),
                n => n,
            },
        };
        let per_owner = match per_owner {
            None => Some((host / 4).max(1)),
            // Off is the only spelling that disables the cap besides zero.
            Some(v) if v.trim() == "off" => None,
            Some(v) => match whole(v, OWNER_VAR)? {
                0 => None,
                n if n > host => return Err(format!("{OWNER_VAR} ({n}) must not exceed {HOST_VAR} ({host})")),
                n => Some(n),
            },
        };
        Ok(ReplayCaps { host, per_owner })
    }
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // the PostgreSQL guard reads the lease and refresh bounds
pub(crate) struct ReplayConfig {
    pub caps: ReplayCaps,
    /// PostgreSQL: the lease a claim and its start re-stamp add to the database's `now()`.
    pub lease_secs: u64,
    /// PostgreSQL: the longest a cached count is reused. Zero re-counts on every claim.
    pub count_refresh_secs: u64,
}

/// The webhook sizing variables that are set while nothing reads them.
pub(crate) fn inert_webhook_vars(is_set: impl Fn(&str) -> bool, verifying: bool) -> Vec<&'static str> {
    if verifying {
        return Vec::new();
    }
    [HOST_CAP_VAR, OWNER_CAP_VAR, crate::http_verb::ENV_WEBHOOK_MAX_BODY].into_iter().filter(|v| is_set(v)).collect()
}

/// A valid value nothing reads says so. `verifying` is whether the host serves webhook verification, as boot resolved it.
pub(crate) fn warn_inert_caps(verifying: bool) {
    for var in inert_webhook_vars(|v| std::env::var(v).is_ok(), verifying) {
        tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: {var} has no effect while webhook verification is off");
    }
}

impl ReplayConfig {
    /// The boot configuration from the environment. An error names the bad variable and refuses boot.
    pub(crate) fn from_env() -> Result<Self, String> {
        let get = |k: &str| std::env::var(k).ok();
        let caps = ReplayCaps::parse(get(HOST_CAP_VAR).as_deref(), get(OWNER_CAP_VAR).as_deref())?;
        let pg_op_ms = crate::pg_op_timeout_ms_from_env();
        let lease_secs = lease_secs(
            crate::env_u64("RESTACT_MAX_VERB_WALL_MS", crate::wasm_exec::DEFAULT_MAX_VERB_WALL_MS),
            pg_op_ms,
            crate::process_exec::worker_timeout_ms_from_env(),
        );
        Ok(Self { caps, lease_secs, count_refresh_secs: COUNT_REFRESH_SECS })
    }
}

/// The lease: max(wall + PG op timeout, worker timeout) + 30 s.
pub(crate) fn lease_secs(max_verb_wall_ms: u64, pg_op_timeout_ms: u64, worker_timeout_ms: u64) -> u64 {
    let bound_ms = max_verb_wall_ms.saturating_add(pg_op_timeout_ms).max(worker_timeout_ms);
    bound_ms.div_ceil(1000).saturating_add(30)
}

/// The store's wall clock, injected so a test moves it.
pub(crate) trait ReplayClock: Send + Sync {
    fn now_secs(&self) -> u64;
}

/// The wall clock, for a guard nobody injected one into.
pub(crate) struct SystemClock;

impl ReplayClock for SystemClock {
    fn now_secs(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

/// One owner's fill and the host's, for the capacity gauge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayFill {
    pub owner_count: usize,
    pub owner_cap: Option<usize>,
    pub host_count: usize,
    pub host_cap: usize,
}

/// An owner that just crossed 80% of its cap; the caller logs it after releasing the guard's lock.
#[derive(Debug)]
pub(crate) struct NearFull {
    pub owner: OwnerTag,
    pub count: usize,
    pub cap: usize,
}

enum EntryState {
    Pending(HolderToken),
    Accepted,
}

struct Entry {
    owner: OwnerTag,
    state: EntryState,
    /// Absolute unix second after which an accepted identity is forgotten. A pending claim ignores it.
    retain_until: u64,
    /// Set for a `Retention::For` claim: accepting restamps `retain_until` so the span runs from acceptance.
    retain_for: Option<u64>,
}

/// The in-memory claim table: exact counts, total and per owner, under whatever lock the caller holds.
pub(crate) struct ReplayTable {
    caps: ReplayCaps,
    entries: std::collections::HashMap<ReplayId, Entry>,
    /// Accepted identities by expiry, so pruning pops only what has aged out.
    expiry: std::collections::BTreeSet<(u64, ReplayId)>,
    per_owner: std::collections::HashMap<OwnerTag, usize>,
    /// Owners currently at or above 80% of their cap, so the warning fires once per upward crossing.
    near_full: std::collections::HashSet<OwnerTag>,
}

impl ReplayTable {
    pub(crate) fn new(caps: ReplayCaps) -> Self {
        Self {
            caps,
            entries: Default::default(),
            expiry: Default::default(),
            per_owner: Default::default(),
            near_full: Default::default(),
        }
    }

    fn drop_count(&mut self, owner: &OwnerTag) {
        if let Some(n) = self.per_owner.get_mut(owner) {
            *n -= 1;
            if *n == 0 {
                self.per_owner.remove(owner);
            }
        }
        self.recheck(owner);
    }

    /// Clear the owner's warned flag once it is back under 80%; report an upward crossing.
    fn recheck(&mut self, owner: &OwnerTag) -> Option<NearFull> {
        let cap = self.caps.per_owner?;
        let count = self.per_owner.get(owner).copied().unwrap_or(0);
        if count.saturating_mul(5) >= cap.saturating_mul(4) {
            self.near_full.insert(*owner).then_some(NearFull { owner: *owner, count, cap })
        } else {
            self.near_full.remove(owner);
            None
        }
    }

    fn prune(&mut self, now: u64) {
        while let Some(&(at, id)) = self.expiry.first() {
            if at >= now {
                break;
            }
            self.expiry.remove(&(at, id));
            if let Some(e) = self.entries.remove(&id) {
                self.drop_count(&e.owner);
            }
        }
    }

    pub(crate) fn claim(
        &mut self,
        now: u64,
        id: &ReplayId,
        owner: &OwnerTag,
        retention: Retention,
    ) -> (WebhookClaim, Option<NearFull>) {
        self.prune(now);
        if let Some(e) = self.entries.get(id) {
            let c = match e.state {
                EntryState::Pending(_) => WebhookClaim::InFlight,
                EntryState::Accepted => WebhookClaim::Accepted,
            };
            return (c, None);
        }
        // The caller's own cap first: when both are full the owner is told it is the one at its limit.
        if let Some(cap) = self.caps.per_owner {
            if self.per_owner.get(owner).copied().unwrap_or(0) >= cap {
                return (WebhookClaim::Full(FullScope::Owner), None);
            }
        }
        if self.entries.len() >= self.caps.host {
            return (WebhookClaim::Full(FullScope::Host), None);
        }
        let Some(token) = HolderToken::random() else {
            // No entropy, no claim: refuse rather than mint a guessable token.
            tracing::error!(target: crate::telemetry::facade::TARGET_STORE, "webhook replay guard: the system random source failed; refusing the claim");
            return (WebhookClaim::Unavailable, None);
        };
        let (retain_until, retain_for) = match retention {
            Retention::Until(t) => (t, None),
            Retention::For(s) => (now.saturating_add(s), Some(s)),
        };
        self.entries
            .insert(*id, Entry { owner: *owner, state: EntryState::Pending(token.clone()), retain_until, retain_for });
        *self.per_owner.entry(*owner).or_insert(0) += 1;
        let warn = self.recheck(owner);
        (WebhookClaim::Claimed(token), warn)
    }

    /// What a claim would answer for an identity already present, without claiming.
    pub(crate) fn peek(&mut self, now: u64, id: &ReplayId) -> Option<WebhookClaim> {
        self.prune(now);
        self.entries.get(id).map(|e| match e.state {
            EntryState::Pending(_) => WebhookClaim::InFlight,
            EntryState::Accepted => WebhookClaim::Accepted,
        })
    }

    pub(crate) fn accept(&mut self, now: u64, id: &ReplayId, token: &HolderToken) -> bool {
        match self.entries.get_mut(id) {
            Some(e) if matches!(&e.state, EntryState::Pending(t) if t == token) => {
                e.state = EntryState::Accepted;
                // A relative retention runs from acceptance (the draft), not from the claim.
                if let Some(s) = e.retain_for {
                    e.retain_until = now.saturating_add(s);
                }
                self.expiry.insert((e.retain_until, *id));
                true
            }
            _ => false,
        }
    }

    pub(crate) fn release(&mut self, id: &ReplayId, token: &HolderToken) -> bool {
        match self.entries.get(id) {
            Some(e) if matches!(&e.state, EntryState::Pending(t) if t == token) => {
                if let Some(e) = self.entries.remove(id) {
                    self.drop_count(&e.owner);
                }
                true
            }
            _ => false,
        }
    }

    /// An accepted identity read back from the Fs log at boot. Caps are not tested: what was
    /// accepted stays accepted, even under a cap lowered since.
    pub(crate) fn load_accepted(&mut self, id: ReplayId, owner: OwnerTag, retain_until: u64) {
        if self.entries.contains_key(&id) {
            return;
        }
        self.entries.insert(id, Entry { owner, state: EntryState::Accepted, retain_until, retain_for: None });
        self.expiry.insert((retain_until, id));
        *self.per_owner.entry(owner).or_insert(0) += 1;
        self.recheck(&owner);
    }

    /// The owner and expiry of an accepted identity, for the Fs log's record.
    pub(crate) fn accepted_record(&self, id: &ReplayId) -> Option<(OwnerTag, u64)> {
        match self.entries.get(id) {
            Some(Entry { owner, state: EntryState::Accepted, retain_until, .. }) => Some((*owner, *retain_until)),
            _ => None,
        }
    }

    /// Every accepted identity still within its retention, for a compaction.
    pub(crate) fn accepted_records(&mut self, now: u64) -> Vec<(ReplayId, OwnerTag, u64)> {
        self.prune(now);
        self.expiry.iter().filter_map(|(at, id)| self.entries.get(id).map(|e| (*id, e.owner, *at))).collect()
    }

    /// How many accepted identities are live, after pruning the aged-out ones.
    pub(crate) fn accepted_len(&mut self, now: u64) -> usize {
        self.prune(now);
        self.expiry.len()
    }

    pub(crate) fn fill(&mut self, now: u64, owner: &OwnerTag) -> ReplayFill {
        self.prune(now);
        ReplayFill {
            owner_count: self.per_owner.get(owner).copied().unwrap_or(0),
            owner_cap: self.caps.per_owner,
            host_count: self.entries.len(),
            host_cap: self.caps.host,
        }
    }
}

/// The 80% warning, on the calling thread.
pub(crate) fn audit_near_full(n: &NearFull) {
    let tag: String = n.owner[..4].iter().map(|b| format!("{b:02x}")).collect();
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_WEBHOOK_AUDIT,
        "webhook-audit: reason=guard-near-full owner={tag} count={} cap={}",
        n.count,
        n.cap
    );
}

/// A holder's accept or release found the claim gone.
pub(crate) fn audit_claim_lost(op: &str) {
    tracing::warn!(target: crate::telemetry::facade::TARGET_WEBHOOK_AUDIT, "webhook-audit: reason=claim-lost op={op}");
}
