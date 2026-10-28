//! Executor engine.
//! Second doc line that must not be used.

use crate::caps::Gate;
use crate::store::Store;
// A test-only import: never an arrow.
#[cfg(test)]
use crate::oidc::Verifier;

fn x() {
    crate::caps::check();
    crate::caps::check();
    crate::caps::check();
    crate::caps::check();
    crate::caps::check();
    crate::caps::check();
    crate::caps::check();
    crate::caps::check();
}
