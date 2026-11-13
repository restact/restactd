//! ADR-0164 D4: what a deploy that cost the host work is debited, once, however its request ends.
//!
//! One unarmed charge is made per deploy and shared by every thread that can still do work for it. It arms
//! when work starts (a compile child is spawned, a cache entry is opened, a negative-cache answer is given,
//! a source validation ran) and never for a refusal that cost nothing. When the last holder lets go, an armed
//! charge debits once. The debit can touch the PostgreSQL ledger, so it never runs on a runtime worker.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

struct Shared {
    armed: AtomicBool,
    /// Fuel a source validation consumed, folded in at the end of the closure that ran it.
    spent: AtomicU64,
    holders: AtomicUsize,
    debit: Box<dyn Fn(u64) + Send + Sync>,
}

/// One holder of a deploy's charge. The drop of the last holder debits an armed charge.
pub(crate) struct ChargeHandle {
    shared: Arc<Shared>,
    /// This holder lives on a blocking thread, where the debit may run in place.
    inline: bool,
}

impl ChargeHandle {
    /// A new, unarmed charge whose debit is `debit(fuel)`.
    pub(crate) fn new(debit: impl Fn(u64) + Send + Sync + 'static) -> Self {
        ChargeHandle {
            shared: Arc::new(Shared {
                armed: AtomicBool::new(false),
                spent: AtomicU64::new(0),
                holders: AtomicUsize::new(1),
                debit: Box::new(debit),
            }),
            inline: false,
        }
    }

    /// Another holder, for a thread that works for the same deploy.
    pub(crate) fn share(&self) -> ChargeHandle {
        self.shared.holders.fetch_add(1, Ordering::AcqRel);
        ChargeHandle { shared: self.shared.clone(), inline: false }
    }

    /// This holder is on a blocking thread: its drop may debit in place.
    pub(crate) fn mark_inline(&mut self) {
        self.inline = true;
    }

    pub(crate) fn arm(&self) {
        self.shared.armed.store(true, Ordering::SeqCst);
    }

    /// The fuel a validation run consumed: arms the charge and raises its amount.
    pub(crate) fn add_spent(&self, fuel: u64) {
        self.shared.spent.fetch_add(fuel, Ordering::SeqCst);
        self.arm();
    }

    /// A closure that arms the charge, for the driver to call at the spawn. It is not a holder.
    pub(crate) fn armer(&self) -> impl Fn() + Send + 'static {
        let shared = self.shared.clone();
        move || shared.armed.store(true, Ordering::SeqCst)
    }
}

impl Drop for ChargeHandle {
    fn drop(&mut self) {
        if self.shared.holders.fetch_sub(1, Ordering::AcqRel) != 1 || !self.shared.armed.load(Ordering::SeqCst) {
            return;
        }
        let fuel = crate::management::validation_charge(self.shared.spent.load(Ordering::SeqCst));
        let shared = self.shared.clone();
        if self.inline {
            (shared.debit)(fuel);
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(move || (shared.debit)(fuel));
            }
            Err(_) => (shared.debit)(fuel),
        }
    }
}
