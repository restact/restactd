//! Crate root and router.
//! Second doc line that must not be used.

use crate::invoke::Router;
// A crate-root re-export: `crate::Store` is the store module's item.
pub use crate::store::Store;

fn x() {
    crate::invoke::route();
    crate::invoke::route();
    crate::store::open();
    crate::store::open();
}
