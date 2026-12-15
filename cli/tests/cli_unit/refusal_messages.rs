//! restact#486 (T6 review round 2, decision 5): every refusal names its fix. A file owned by
//! another user cannot be staged without root, so the owner refusal is checked here, at the unit
//! level.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::config::check_credentials_mode;

#[test]
fn an_owner_refusal_names_the_fix() {
    let e = check_credentials_mode(0o600, false)
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("chown") || e.contains("remove"),
        "the owner refusal must say how to fix it (chown or remove the file): {e}"
    );
}

#[test]
fn a_mode_refusal_still_names_chmod() {
    let e = check_credentials_mode(0o644, true).unwrap_err().to_string();
    assert!(e.contains("chmod"), "{e}");
}
