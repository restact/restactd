//! The host and the published client crate hold one table of unseen characters, as two copies of one file.

use std::path::PathBuf;

#[test]
fn the_host_and_the_client_hold_the_same_table_of_unseen_characters() {
    let read = |rel: &str| {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(rel);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
    };
    let (host, client) = (read("host/src/invisible.rs"), read("cli/src/invisible.rs"));
    assert!(host == client, "copy host/src/invisible.rs to cli/src/invisible.rs");
}
