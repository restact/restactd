//! restact#486 (T7 round-1 review): pure helpers behind the `--json` shape (M8) and the capped
//! readers (M1, M2).
//!
//! These tests do not compile until the implementer adds, to `cli/src/cmdargs.rs`:
//!
//! * `pub fn base64_encode(data: &[u8]) -> String` (standard alphabet, `=` padding), the encoder
//!   behind `bodyBase64`; and
//! * `pub fn read_capped(r: impl std::io::Read, max: u64) -> std::io::Result<Option<Vec<u8>>>`, the
//!   one bounded reader `read_stdin` and `read_file` share: `Some(bytes)` when the input is at most
//!   `max` bytes, `None` when it is longer. It reads at most `max.saturating_add(1)` bytes.
//!
//! The names and signatures are the contract; the bodies are the implementer's. If the
//! implementer uses a base64 crate, `base64_encode` is still the seam these tests call.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::cmdargs::{base64_encode, read_capped};
use std::io::Cursor;

#[test]
fn base64_of_nothing_is_empty() {
    assert_eq!(base64_encode(b""), "");
}

#[test]
fn base64_pads_one_two_and_three_byte_inputs() {
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
}

#[test]
fn base64_matches_the_rfc_4648_vectors() {
    assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
}

#[test]
fn base64_covers_the_whole_alphabet_and_high_bytes() {
    assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd]), "//79");
    assert_eq!(base64_encode(&[0x00, 0x01, 0x02, 0xff]), "AAEC/w==");
    let all: Vec<u8> = (0..=255u8).collect();
    let enc = base64_encode(&all);
    assert_eq!(enc.len(), 344);
    assert!(enc.starts_with("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4v"));
    assert!(enc.ends_with("/P3+/w=="), "{enc}");
}

#[test]
fn a_reader_at_the_cap_is_returned_whole() {
    assert_eq!(read_capped(Cursor::new(b"abc".to_vec()), 3).unwrap(), Some(b"abc".to_vec()));
    assert_eq!(read_capped(Cursor::new(Vec::new()), 0).unwrap(), Some(Vec::new()));
}

#[test]
fn a_reader_over_the_cap_is_none() {
    assert_eq!(read_capped(Cursor::new(b"abcd".to_vec()), 3).unwrap(), None);
    assert_eq!(read_capped(Cursor::new(b"a".to_vec()), 0).unwrap(), None);
}

#[test]
fn a_cap_of_u64_max_does_not_overflow() {
    assert_eq!(
        read_capped(Cursor::new(b"abc".to_vec()), u64::MAX).unwrap(),
        Some(b"abc".to_vec())
    );
}

#[test]
fn the_reader_stops_just_past_the_cap() {
    // An endless reader must not be drained: one byte past the cap decides it.
    struct Endless(u64);
    impl std::io::Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0 += buf.len() as u64;
            assert!(self.0 < 1 << 20, "read far past the cap");
            buf.fill(b'x');
            Ok(buf.len())
        }
    }
    assert_eq!(read_capped(Endless(0), 10).unwrap(), None);
}
