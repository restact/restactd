//! Test-only seams of the ancestor pass and of the bound `get`: a byte bound that keeps fixtures small, a gauge
//! of the ancestor records held at once, and one-shot hooks. The bound and the gauge are per thread; a hook is
//! keyed by the object path, which each test makes its own, so parallel tests do not see each other.

use std::cell::Cell;
use std::sync::{Mutex, PoisonError};

/// Where a one-shot hook runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    /// In the pass, before it asks for the record of the ancestor at `path` (`name` is empty).
    AskAncestor,
    /// In the pass, before it judges the value of `name` on the ancestor at `path`.
    HolderVerdict,
    /// In a bound `get` of `name`, before it resolves again what stands in place of a value the call removed.
    RemovedName,
    /// In a `get` of a `shared` name, after the store said nothing is at the path and before the shared value is
    /// read.
    AbsentShared,
    /// In a walk, before it asks the store for the ancestor at `path` (`name` is `whole` where it asks for more than
    /// the rule).
    AskAbove,
    /// Between the read of an object's row and the read of a `shared` value judged by it (`name` is empty where
    /// a call loads both).
    BetweenRowAndShared,
}

type Hook = Box<dyn FnOnce() + Send>;

static HOOKS: Mutex<Vec<(Point, String, String, Hook)>> = Mutex::new(Vec::new());

/// Runs `hook` once, on the reading thread, the next time it reaches `point` for this path and name.
pub(crate) fn once_at(point: Point, path: &str, name: &str, hook: Hook) {
    let armed = (point, path.to_string(), name.to_string(), hook);
    HOOKS.lock().unwrap_or_else(PoisonError::into_inner).push(armed);
}

pub(crate) fn reached(point: Point, path: &str, name: &str) {
    let hook = {
        let mut hooks = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
        let at = hooks.iter().position(|(p, at, n, _)| *p == point && at == path && n == name);
        at.map(|i| hooks.swap_remove(i).3)
    };
    if let Some(hook) = hook {
        hook();
    }
}

thread_local! {
    static LIMIT: Cell<Option<usize>> = const { Cell::new(None) };
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static LOADED: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
    static KEPT: Cell<usize> = const { Cell::new(0) };
    static RULES_AHEAD: Cell<Option<usize>> = const { Cell::new(None) };
}

/// The bound on rules asked for ahead set for this thread, read by a page in place of its constant.
pub(crate) fn rules_ahead_override() -> Option<usize> {
    RULES_AHEAD.get()
}

/// Sets the bound on rules asked for ahead until dropped.
pub(crate) struct RulesAheadOverride(());

impl RulesAheadOverride {
    pub(crate) fn set(rules: usize) -> Self {
        RULES_AHEAD.set(Some(rules));
        RulesAheadOverride(())
    }
}

impl Drop for RulesAheadOverride {
    fn drop(&mut self) {
        RULES_AHEAD.set(None);
    }
}

/// The inherited-values bound set for this thread, read by the pass in place of its constant.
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

/// The parsed size of the inherited values the pass holds now.
pub(crate) fn note_kept(bytes: usize) {
    KEPT.set(KEPT.get().max(bytes));
}

/// The most inherited values the pass held at once since the last `reset`.
pub(crate) fn kept_peak() -> usize {
    KEPT.get()
}

pub(crate) fn reset() {
    LOADED.set(0);
    PEAK.set(LIVE.get());
    KEPT.set(0);
}
