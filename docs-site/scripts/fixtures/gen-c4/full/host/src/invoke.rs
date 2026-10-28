//! Invocation plane.
//! Second doc line that must not be used.

use crate::caps::Gate;
use crate::executor::Engine;

fn x() {
    crate::caps::check();
    crate::executor::run();
    crate::executor::run();
}
