//! What one account may hold of the server's instance pool (ADR-0018). Every memory and table a component declares takes
//! a slot of its own, so frames are counted by their slots and not one by one.
use super::lifecycle::PoolSlots;
use super::MAX_DEPTH;
use crate::http_verb::webhook::account::CostAccount;
use crate::quota::QuotaHit;
use crate::sync::LockExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Memories and tables.
type Slots = (u32, u32);

/// The most each account may hold; `None` counts nothing for it.
#[derive(Clone, Copy)]
struct Limits {
    account: Option<Slots>,
    anonymous: Option<Slots>,
}

/// The slots each account's live frames hold. Empty and unused on an engine without a pool.
pub(crate) struct PoolShares {
    pool: Option<PoolSlots>,
    limits: OnceLock<Limits>,
    held: Mutex<HashMap<String, Slots>>,
}

/// One frame's slots, given back when it is dropped.
pub(super) struct Held {
    shares: Arc<PoolShares>,
    account: String,
    slots: Slots,
}

/// One `part` of the pool, or what `calls` calls composed to the full depth need if that is more, at most the pool.
pub(super) fn share(pool: &PoolSlots, part: u32, calls: u32) -> Slots {
    let frames = calls.saturating_mul(MAX_DEPTH as u32);
    let full = PoolSlots::for_frames(frames.min(pool.memories));
    ((pool.memories / part).max(full.memories), (pool.tables / part).max(full.tables))
}

impl PoolShares {
    pub(super) fn new(pool: Option<PoolSlots>) -> Self {
        PoolShares { pool, limits: OnceLock::new(), held: Mutex::default() }
    }

    /// Sets the shares from the caps on concurrent calls, `None` for a cap that is off. Until then nothing is counted.
    /// Without authentication everyone is the one anonymous caller, who then has no share to stay in.
    pub(crate) fn set_call_caps(&self, per_principal: Option<u32>, anonymous: Option<u32>, auth_configured: bool) {
        let Some(pool) = &self.pool else { return };
        let _ = self.limits.set(Limits {
            account: per_principal.map(|calls| share(pool, 4, calls)),
            anonymous: anonymous.filter(|_| auth_configured).map(|calls| share(pool, 2, calls)),
        });
    }

    /// Takes the slots of one frame billed to `account`, or refuses at once when they pass its share.
    pub(super) fn take(
        self: &Arc<Self>,
        account: &CostAccount,
        slots: impl FnOnce() -> Slots,
    ) -> Result<Option<Held>, QuotaHit> {
        let Some(limits) = self.limits.get() else { return Ok(None) };
        let anonymous = matches!(account, CostAccount::Principal(label) if label == "anonymous");
        let Some(limit) = (if anonymous { limits.anonymous } else { limits.account }) else { return Ok(None) };
        let slots = slots();
        if slots == (0, 0) {
            return Ok(None);
        }
        let account = account.quota_key();
        let mut held = self.held.lock_safe();
        let now = held.get(&account).copied().unwrap_or_default();
        let next = (now.0.saturating_add(slots.0), now.1.saturating_add(slots.1));
        if next.0 > limit.0 || next.1 > limit.1 {
            return Err(QuotaHit::instances());
        }
        held.insert(account.clone(), next);
        drop(held);
        Ok(Some(Held { shares: Arc::clone(self), account, slots }))
    }

    #[cfg(test)]
    pub(super) fn held(&self, account: &CostAccount) -> Slots {
        self.held.lock_safe().get(&account.quota_key()).copied().unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn live_accounts(&self) -> usize {
        self.held.lock_safe().len()
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut held = self.shares.held.lock_safe();
        if let Some(now) = held.get_mut(&self.account) {
            *now = (now.0.saturating_sub(self.slots.0), now.1.saturating_sub(self.slots.1));
            if *now == (0, 0) {
                held.remove(&self.account);
            }
        }
    }
}
