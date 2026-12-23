//! Test-only seams of the ancestor pass: a byte bound that keeps fixtures small, and a gauge of the
//! ancestor records held at once. Both are per thread, so parallel tests do not see each other.

use std::cell::Cell;

thread_local! {
    static LIMIT: Cell<Option<usize>> = const { Cell::new(None) };
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static LOADED: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

/// The inherited-values bound set for this thread, read by the pass in place of its constant.
#[allow(dead_code)]
pub(crate) fn limit_override() -> Option<usize> {
    LIMIT.get()
}

/// Sets the bound until dropped.
pub(crate) struct LimitOverride(());

impl LimitOverride {
    pub(crate) fn set(bytes: usize) -> Self {
        LIMIT.set(Some(bytes));
        LimitOverride(())
    }
}

impl Drop for LimitOverride {
    fn drop(&mut self) {
        LIMIT.set(None);
    }
}

/// One per ancestor record the pass has loaded, held exactly as long as the record.
pub(crate) struct LiveRecord(());

impl LiveRecord {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        LIVE.set(LIVE.get() + 1);
        LOADED.set(LOADED.get() + 1);
        PEAK.set(PEAK.get().max(LIVE.get()));
        LiveRecord(())
    }
}

impl Drop for LiveRecord {
    fn drop(&mut self) {
        LIVE.set(LIVE.get() - 1);
    }
}

pub(crate) fn live() -> usize {
    LIVE.get()
}

/// Records loaded and the most held at once since the last `reset`.
pub(crate) fn loaded_and_peak() -> (usize, usize) {
    (LOADED.get(), PEAK.get())
}

pub(crate) fn reset() {
    LOADED.set(0);
    PEAK.set(LIVE.get());
}
