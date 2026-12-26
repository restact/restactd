//! A bound on concurrent blocking store reads (ADR-0175). A covered read takes a [`ReadPermit`] in async
//! context before it hops to the blocking pool, and the blocking task keeps it until the read returns, so
//! a client that disconnects cannot start reads faster than they finish. The limiter is per-node memory in
//! the parent process, above the `Executor` seam; a worker never sees it.
//!
//! An event that a site check judges holds its permit until the hook returns (ADR-0221), so those checks have slots of
//! their own: half the limit, and for anonymous callers also half their share, each at least 1. A slot is taken before
//! the share slot and the node permit, so a stream that waits for one holds no read permit and no share slot.

use std::sync::Arc;
use std::time::Duration;

use axum::response::Response;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const LIMIT_VAR: &str = "RESTACT_MAX_BLOCKING_READS";
pub(crate) const SHARE_VAR: &str = "RESTACT_MAX_BLOCKING_READS_ANONYMOUS";
pub(crate) const DEFAULT_LIMIT: usize = 64;
/// How long a read waits for a node permit before the `503`.
pub(crate) const READ_WAIT: Duration = Duration::from_secs(1);

pub(crate) struct ReadLimiter {
    /// `None`: the limit is off.
    permits: Option<Arc<Semaphore>>,
    /// `None`: no anonymous share.
    share: Option<Arc<Semaphore>>,
    /// The slots of checks on events. `None`: the limit is off.
    checks: Option<Arc<Semaphore>>,
    /// Those of anonymous callers. `None`: no anonymous share.
    anonymous_checks: Option<Arc<Semaphore>>,
    wait: Duration,
}

/// The slots a covered read holds. Constructible only through [`ReadLimiter::acquire`],
/// [`ReadLimiter::acquire_waiting`] or [`ReadLimiter::acquire_for_check`], and moved into the blocking closure so a
/// dropped request cannot return any early.
pub(crate) struct ReadPermit {
    _slot: Option<OwnedSemaphorePermit>,
    _permit: Option<OwnedSemaphorePermit>,
    /// The slots of a check on an event: the anonymous one, then the one all callers share.
    _check: [Option<OwnedSemaphorePermit>; 2],
}

impl ReadLimiter {
    #[cfg(test)]
    pub(crate) fn off() -> Self {
        Self::new(None, None, READ_WAIT)
    }

    pub(crate) fn new(limit: Option<usize>, share: Option<usize>, wait: Duration) -> Self {
        let half = |n: usize| Arc::new(Semaphore::new((n / 2).max(1)));
        // With no limit there is no share to protect.
        let share = limit.and(share);
        Self {
            permits: limit.map(|n| Arc::new(Semaphore::new(n))),
            share: share.map(|n| Arc::new(Semaphore::new(n))),
            checks: limit.map(half),
            anonymous_checks: share.map(half),
            wait,
        }
    }

    /// `anonymous` is `AppState::is_anonymous_under_auth` of the authenticated principal; `instance` is
    /// the problem's instance string. An anonymous caller takes a share slot without waiting (`429`), then
    /// every caller waits at most the configured time for a node permit (`503`). The share slot is dropped
    /// with the future if the wait is abandoned.
    #[allow(clippy::result_large_err)] // the refusal is the response the handler returns as is
    pub(crate) async fn acquire(&self, anonymous: bool, instance: &str) -> Result<ReadPermit, Response> {
        let slot = match (&self.share, anonymous) {
            (Some(share), true) => match share.clone().try_acquire_owned() {
                Ok(slot) => Some(slot),
                Err(_) => return Err(crate::http_util::anonymous_reads_full_problem()),
            },
            _ => None,
        };
        let permit = match &self.permits {
            Some(permits) => match tokio::time::timeout(self.wait, permits.clone().acquire_owned()).await {
                Ok(Ok(p)) => Some(p),
                _ => return Err(crate::http_util::reads_saturated_problem(instance)),
            },
            None => None,
        };
        Ok(ReadPermit { _slot: slot, _permit: permit, _check: [None, None] })
    }

    /// [`Self::acquire`] for a stream, which cannot answer `503` or `429` mid-body: it waits with no
    /// timeout for the share slot, then for the node permit, and holds no thread while it waits. A stream
    /// that waits falls behind and the event bus turns that into a `gap`. Dropping the future leaves nothing
    /// held.
    pub(crate) async fn acquire_waiting(&self, anonymous: bool) -> ReadPermit {
        // The semaphores are never closed, so an acquire only ever waits.
        let slot = match (&self.share, anonymous) {
            (Some(share), true) => share.clone().acquire_owned().await.ok(),
            _ => None,
        };
        let permit = match &self.permits {
            Some(permits) => permits.clone().acquire_owned().await.ok(),
            None => None,
        };
        ReadPermit { _slot: slot, _permit: permit, _check: [None, None] }
    }

    /// [`Self::acquire_waiting`] for an event that a site check judges. The anonymous slot comes first, so an anonymous
    /// stream that waits holds no slot another caller needs.
    pub(crate) async fn acquire_for_check(&self, anonymous: bool) -> ReadPermit {
        let own = match (&self.anonymous_checks, anonymous) {
            (Some(checks), true) => checks.clone().acquire_owned().await.ok(),
            _ => None,
        };
        let shared = match &self.checks {
            Some(checks) => checks.clone().acquire_owned().await.ok(),
            None => None,
        };
        ReadPermit { _check: [own, shared], ..self.acquire_waiting(anonymous).await }
    }

    /// `(node permits free, share slots free)`.
    #[cfg(test)]
    pub(crate) fn available(&self) -> (usize, usize) {
        let free = |s: &Option<Arc<Semaphore>>| s.as_ref().map_or(0, |s| s.available_permits());
        (free(&self.permits), free(&self.share))
    }
}

/// Parse one limit variable: `off` or any number of zeros is `None`, a whole number up to Tokio's permit
/// ceiling is `Some`. Anything else refuses boot naming the variable and the escaped value.
fn parse_count(var: &str, raw: &str) -> Result<Option<usize>, String> {
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{var}='{}' is not a whole number of reads, `0` or `off`; refusing to start",
            crate::egress::escape_field(raw)
        ));
    }
    match v.parse::<usize>().ok().filter(|n| *n <= Semaphore::MAX_PERMITS) {
        Some(n) => Ok((n > 0).then_some(n)),
        None => Err(format!(
            "{var}='{}' is above {}, the most permits a limit can hold; refusing to start",
            crate::egress::escape_field(raw),
            Semaphore::MAX_PERMITS
        )),
    }
}

/// `RESTACT_MAX_BLOCKING_READS`: unset is the default.
pub(crate) fn parse_limit(raw: Option<&str>) -> Result<Option<usize>, String> {
    match raw {
        None => Ok(Some(DEFAULT_LIMIT)),
        Some(raw) => parse_count(LIMIT_VAR, raw),
    }
}

/// `RESTACT_MAX_BLOCKING_READS_ANONYMOUS`: unset is half the limit (at least 1). With the limit off the
/// share is off whatever the variable says, but the variable is still checked.
pub(crate) fn parse_share(raw: Option<&str>, limit: Option<usize>) -> Result<Option<usize>, String> {
    let share = match raw {
        None => limit.map(|n| (n / 2).max(1)),
        Some(raw) => parse_count(SHARE_VAR, raw)?,
    };
    Ok(limit.and(share))
}

/// The two variables, parsed for the server boot (the worker never reads them).
pub(crate) fn from_env() -> Result<(Option<usize>, Option<usize>), String> {
    let get = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
    let limit = parse_limit(get(LIMIT_VAR).as_deref())?;
    let share = parse_share(get(SHARE_VAR).as_deref(), limit)?;
    Ok((limit, share))
}
