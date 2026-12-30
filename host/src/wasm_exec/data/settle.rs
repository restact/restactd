//! A read judged by declarations that changed while it was made is made again, a few times at most.

use super::*;
use std::cell::Cell;

/// How often a read is made before it is refused.
const ATTEMPTS: usize = 3;

/// One attempt at a read. Made before the row it judges is loaded.
pub(in crate::wasm_exec) struct Turn<'r> {
    registry: &'r Registry,
    noted: u64,
    changed: Cell<bool>,
}

impl<'r> Turn<'r> {
    pub(in crate::wasm_exec) fn new(registry: &'r Registry) -> Self {
        Turn { registry, noted: registry.declaration_mark(), changed: Cell::new(false) }
    }

    /// A first attempt at another row loaded after this turn was made.
    pub(in crate::wasm_exec) fn again(&self) -> Turn<'r> {
        Turn { registry: self.registry, noted: self.noted, changed: Cell::new(false) }
    }

    /// Asked after a row is judged, with each name it was judged on. `names` is read only where some declaration
    /// changed since the turn was made.
    pub(in crate::wasm_exec) fn check<'n>(&self, path: &str, names: impl IntoIterator<Item = &'n str>) {
        if self.registry.declaration_mark() != self.noted
            && names.into_iter().any(|name| self.registry.declaration_changed(path, name, self.noted))
        {
            self.changed.set(true);
        }
    }

    /// [`Self::check`] for a read of one name, judged by its rule here and the rule's `prop:` names.
    pub(in crate::wasm_exec) fn check_read(&self, path: &str, name: &str) {
        if self.registry.read_changed(path, name, self.noted) {
            self.changed.set(true);
        }
    }

    pub(in crate::wasm_exec) fn changed(&self) -> bool {
        self.changed.get()
    }
}

/// The first answer of `read` whose turn saw no change, or `None` after [`ATTEMPTS`].
pub(in crate::wasm_exec) fn settle<T>(registry: &Registry, read: impl FnMut(&Turn<'_>) -> T) -> Option<T> {
    settle_from(Turn::new(registry), read)
}

/// [`settle`] where the first attempt judges a row loaded since `first` was made.
pub(in crate::wasm_exec) fn settle_from<T>(first: Turn<'_>, mut read: impl FnMut(&Turn<'_>) -> T) -> Option<T> {
    let registry = first.registry;
    let mut turn = first;
    for attempt in 1..=ATTEMPTS {
        let answer = read(&turn);
        if !turn.changed() {
            return Some(answer);
        }
        drop(answer);
        if attempt < ATTEMPTS {
            // A record memoised before the next turn must not judge the row that turn loads.
            ancestor_memo_drop_held();
            turn = Turn::new(registry);
        }
    }
    None
}

/// [`settle`] for a read refused `unavailable` when it never settles.
pub(in crate::wasm_exec) fn settle_read<T>(
    registry: &Registry,
    read: impl FnMut(&Turn<'_>) -> std::result::Result<T, InvokeError>,
) -> std::result::Result<T, InvokeError> {
    settle(registry, read).unwrap_or_else(|| Err(redeclared()))
}

/// One row of a page, loaded since `loaded_at` was made: [`settle_from`] with only this row loaded `again`.
/// `None`: the row is gone, or `judge` passes it over.
pub(super) fn settle_row<T>(
    loaded_at: &Turn<'_>,
    row: crate::store::QueryRow,
    mut again: impl FnMut() -> std::result::Result<Option<crate::store::QueryRow>, PageTokenError>,
    mut judge: impl FnMut(crate::store::QueryRow, &Turn<'_>) -> std::result::Result<Option<T>, PageTokenError>,
) -> std::result::Result<Option<T>, PageTokenError> {
    let mut loaded = Some(row);
    settle_from(loaded_at.again(), |turn| {
        let row = match loaded.take() {
            Some(row) => row,
            None => match again()? {
                Some(row) => row,
                None => return Ok(None),
            },
        };
        judge(row, turn)
    })
    .unwrap_or(Err(PageTokenError::Unready(REDECLARED_DETAIL)))
}
