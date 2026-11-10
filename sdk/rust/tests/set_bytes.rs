//! The binary WRITES on the SDK's `object` module (feature `object`): `set_bytes` and `set_bytes_at`
//! sit beside `get_bytes`/`get_bytes_at`, so a verb need not reach into the generated bindings.
//!
//! Run: `cargo test --features object --test set_bytes`. These fail to COMPILE until the wrappers exist.
//!
//! The contract the tests pin: content type first, then the bytes (the WIT argument order); `_at`
//! takes the path first, like `set_at`. The error is `restact_sdk::Error`, the WIT `invocation-error`
//! passed through unchanged, as `set` and `set_at` do, so a host refusal reaches the verb with its code.
#![cfg(feature = "object")]

use restact_sdk::{object, Error};

#[test]
fn set_bytes_takes_a_content_type_and_bytes() {
    let f: fn(&str, &[u8]) -> Result<(), Error> = object::set_bytes;
    let _ = f;
}

#[test]
fn set_bytes_at_takes_a_path_a_content_type_and_bytes() {
    let f: fn(&str, &str, &[u8]) -> Result<(), Error> = object::set_bytes_at;
    let _ = f;
}

#[test]
#[allow(clippy::type_complexity)]
fn the_write_wrappers_mirror_the_read_wrappers() {
    // The value a verb reads is `(content_type, bytes)`; the pair it writes is the same two things.
    let read: fn() -> Option<(String, Vec<u8>)> = object::get_bytes;
    let read_at: fn(&str) -> Option<(String, Vec<u8>)> = object::get_bytes_at;
    let _ = (read, read_at);
}
