//! The webhook replay guard's types and pure rules (ADR-0161 D21). The guard itself is behind
//! `SharedState`: `webhook_claim`, `webhook_start`, `webhook_accept`, `webhook_release`.

// Nothing outside the guard's tests calls these until the pipeline is wired.
#![allow(dead_code)]

/// The SHA-256 of the route, the reference path and the computed MAC.
pub(crate) type ReplayId = [u8; 32];
/// The first 16 bytes of the SHA-256 of the webhook account key.
pub(crate) type OwnerTag = [u8; 16];

pub(crate) const DEFAULT_HOST_CAP: usize = 262_144;

/// 128 random bits naming whoever holds a pending claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HolderToken([u8; 16]);

impl HolderToken {
    pub(crate) fn from_bytes(b: [u8; 16]) -> Self {
        Self(b)
    }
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
}

/// What the start re-stamp answers: run the verb, or the answer `webhook_claim` would now give.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WebhookStart {
    Run,
    InFlight,
    Accepted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayCaps {
    pub host: usize,
    /// `None`: the per-owner cap is off.
    pub per_owner: Option<usize>,
}

impl ReplayCaps {
    /// `RESTACT_WEBHOOK_REPLAY_MAX` and `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER`, raw. An error names the variable.
    pub(crate) fn parse(_host: Option<&str>, _per_owner: Option<&str>) -> Result<ReplayCaps, String> {
        unimplemented!("T17: caps parse")
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReplayConfig {
    pub caps: ReplayCaps,
    /// PostgreSQL: the lease a claim and its start re-stamp add to the database's `now()`.
    pub lease_secs: u64,
    /// PostgreSQL: the longest a cached count is reused. Zero re-counts on every claim.
    pub count_refresh_secs: u64,
}

/// The lease: max(wall + PG op timeout, worker timeout) + 30 s.
pub(crate) fn lease_secs(_max_verb_wall_ms: u64, _pg_op_timeout_ms: u64, _worker_timeout_ms: u64) -> u64 {
    unimplemented!("T17: lease")
}

/// The store's wall clock, injected so a test moves it.
pub(crate) trait ReplayClock: Send + Sync {
    fn now_secs(&self) -> u64;
}

/// One owner's fill and the host's, for the capacity gauge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplayFill {
    pub owner_count: usize,
    pub owner_cap: Option<usize>,
    pub host_count: usize,
    pub host_cap: usize,
}
