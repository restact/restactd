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
    /// In a read of several names, after the bound object's own steps and before the names they handed on are read
    /// from the store (`name` is empty).
    BeforeStoreRead,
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

thread_local! {
    static HELD: Cell<usize> = const { Cell::new(0) };
    static HELD_PEAK: Cell<usize> = const { Cell::new(0) };
}

/// The parsed size of one record, or of the values kept of one, that `get-many-at` holds decoded. It is counted
/// from its making to its drop, so it lives exactly as long as what it measures: the object's row, each `shared`
/// record, and whatever is kept of either.
pub(crate) struct HeldRecord(usize);

impl HeldRecord {
    pub(crate) fn of(attrs: &crate::store::Attrs) -> Self {
        let bytes = attrs.iter().map(|(k, v)| k.len() + crate::strict_json::parsed_size(v)).sum();
        HELD.set(HELD.get() + bytes);
        HELD_PEAK.set(HELD_PEAK.get().max(HELD.get()));
        HeldRecord(bytes)
    }
}

impl Drop for HeldRecord {
    fn drop(&mut self) {
        HELD.set(HELD.get() - self.0);
    }
}

thread_local! {
    static INHERITED_NOW: Cell<usize> = const { Cell::new(0) };
    static SHARED_NOW: Cell<usize> = const { Cell::new(0) };
    static VALUES_PEAK: Cell<usize> = const { Cell::new(0) };
    static HELD_AT_JUDGEMENT: Cell<usize> = const { Cell::new(0) };
    static GIVEN_NOW: Cell<usize> = const { Cell::new(0) };
    static GIVEN_BEFORE_A_VIEW: Cell<usize> = const { Cell::new(0) };
    #[cfg(feature = "postgres")]
    static HOLDER_TASKS: Cell<usize> = const { Cell::new(0) };
}

fn bytes_of<'a>(values: impl Iterator<Item = &'a serde_json::Value>) -> usize {
    values.map(crate::strict_json::parsed_size).sum()
}

fn note_values(bytes: usize) {
    VALUES_PEAK.set(VALUES_PEAK.get().max(bytes));
}

/// The `shared` values a read of several holds kept, as its load takes each record.
pub(crate) fn shared_kept<'a>(kept: impl Iterator<Item = &'a serde_json::Value>) {
    let bytes = bytes_of(kept);
    SHARED_NOW.set(bytes);
    HELD_PEAK.set(HELD_PEAK.get().max(HELD.get() + bytes));
    note_values(INHERITED_NOW.get() + bytes);
}

/// A view of a read of several is about to be judged; `given` are the counted values the views before it gave.
pub(crate) fn view_begins<'a>(given: impl Iterator<Item = &'a serde_json::Value>) {
    let bytes = bytes_of(given);
    GIVEN_NOW.set(bytes);
    GIVEN_BEFORE_A_VIEW.set(GIVEN_BEFORE_A_VIEW.get().max(bytes));
    INHERITED_NOW.set(0);
}

/// The most that was given before a view was judged, since the last `reset_values`.
pub(crate) fn given_before_a_view() -> usize {
    GIVEN_BEFORE_A_VIEW.get()
}

/// The load is done and judgement begins: what is held decoded now, kept values included.
pub(crate) fn judging<'a>(kept: impl Iterator<Item = &'a serde_json::Value>) {
    HELD_AT_JUDGEMENT.set(HELD.get() + bytes_of(kept));
}

/// Judgement is done: the values still kept and the counted ones given.
pub(crate) fn judged<'a>(values: impl Iterator<Item = &'a serde_json::Value>) {
    note_values(bytes_of(values));
}

pub(crate) fn held_at_judgement() -> usize {
    HELD_AT_JUDGEMENT.get()
}

/// The most inherited and `shared` values held together since the last `reset_values`.
pub(crate) fn values_peak() -> usize {
    VALUES_PEAK.get()
}

pub(crate) fn reset_values() {
    INHERITED_NOW.set(0);
    SHARED_NOW.set(0);
    VALUES_PEAK.set(0);
    GIVEN_NOW.set(0);
    GIVEN_BEFORE_A_VIEW.set(0);
}

/// A task that takes advisory locks is about to be started by this thread.
#[cfg(feature = "postgres")]
pub(crate) fn holder_task() {
    HOLDER_TASKS.set(HOLDER_TASKS.get() + 1);
}

#[cfg(feature = "postgres")]
pub(crate) fn holder_tasks() -> usize {
    HOLDER_TASKS.get()
}

/// The most held at once on this thread since the last `reset_held`.
pub(crate) fn held_peak() -> usize {
    HELD_PEAK.get()
}

pub(crate) fn reset_held() {
    HELD_PEAK.set(HELD.get());
}

/// The parsed size of the inherited values the pass holds now.
pub(crate) fn note_kept(bytes: usize) {
    KEPT.set(KEPT.get().max(bytes));
    INHERITED_NOW.set(bytes);
    note_values(bytes + SHARED_NOW.get() + GIVEN_NOW.get());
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
