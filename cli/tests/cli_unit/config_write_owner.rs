//! A save writes through a symlinked `config.toml` only to a target the current user owns. A file
//! owned by another user cannot be staged without root, so the rule is checked on its own.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::config::may_write_through;

#[test]
fn only_the_owner_of_the_target_may_write_it_through_a_link() {
    assert!(may_write_through(1000, 1000));
    assert!(!may_write_through(1001, 1000));
    // Root's file is trusted to read, never to replace.
    assert!(!may_write_through(0, 1000));
}
