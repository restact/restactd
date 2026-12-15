//! restact#588 (T6 review round 3, decision 1): a config owned by the current user or by uid 0
//! is trusted, as ssh treats its config. A file owned by uid 0 cannot be staged without root, so
//! the rule is checked at the unit level.
//!
//! Expected signature in `restact::config`:
//!
//! ```ignore
//! pub fn owner_is_trusted(file_uid: u32, effective_uid: u32) -> bool
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::config::{check_config_file, owner_is_trusted, FileMeta};
use std::path::Path;

#[test]
fn the_current_user_is_trusted() {
    assert!(owner_is_trusted(1000, 1000));
}

#[test]
fn root_is_trusted() {
    assert!(owner_is_trusted(0, 1000));
}

#[test]
fn another_user_is_not_trusted() {
    assert!(!owner_is_trusted(1001, 1000));
    assert!(!owner_is_trusted(1, 1000));
}

// The group- and world-writable refusal applies whatever the owner (root included).
#[test]
fn a_writable_config_is_refused_even_when_the_owner_is_trusted() {
    for mode in [0o664, 0o662, 0o646, 0o620] {
        let meta = FileMeta {
            mode,
            owner_is_self: owner_is_trusted(0, 1000),
        };
        let e = check_config_file(Path::new("/etc/restact/config.toml"), meta)
            .unwrap_err()
            .to_string();
        assert!(e.contains("chmod"), "{mode:o}: {e}");
    }
}

#[test]
fn a_root_owned_private_config_passes() {
    let meta = FileMeta {
        mode: 0o100644,
        owner_is_self: owner_is_trusted(0, 1000),
    };
    check_config_file(Path::new("/etc/restact/config.toml"), meta).unwrap();
}
