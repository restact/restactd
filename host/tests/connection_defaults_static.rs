//! The host's header-read deadline doubles as its keep-alive idle close, so the clients' pooled idle
//! timeout must sit well under it or a client reuses a connection the host is closing. Reads both
//! constants from source, independent of the host crate's API.
//! Run with `cargo test -p restactd --test connection_defaults_static`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

fn read(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// The integer literal on the line declaring `const NAME`, underscores removed.
fn const_value(text: &str, name: &str) -> u64 {
    let line = text
        .lines()
        .find(|l| l.contains(&format!("const {name}")) && !l.trim_start().starts_with("//"))
        .unwrap_or_else(|| panic!("no `const {name}` declaration"));
    let rhs = line.split('=').nth(1).unwrap_or_else(|| panic!("no value on: {line}"));
    let digits: String = rhs
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == '_')
        .filter(|c| *c != '_')
        .collect();
    digits.parse().unwrap_or_else(|_| panic!("no integer in: {line}"))
}

#[test]
fn the_pool_idle_timeout_is_at_least_ten_seconds_under_the_header_deadline() {
    let header_ms = const_value(&read("host/src/server/listen.rs"), "DEFAULT_HEADER_READ_TIMEOUT_MS");
    let pool_secs = const_value(&read("cli/src/host.rs"), "POOL_IDLE_TIMEOUT");
    assert!(
        pool_secs * 1000 + 10_000 <= header_ms,
        "pool idle {pool_secs} s must be at least 10 s below the header deadline {header_ms} ms"
    );
}
