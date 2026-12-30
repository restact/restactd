//! restact#291 / ADR-0071 A1-A8: the sealed pageToken / query cursor.
//!
//! Pure crypto tests for `crate::page_token` (seal, open, binding, length bucketing,
//! tamper refusal) plus the two key-acquisition paths (`server_key` creates,
//! `worker_key` only loads). The module does not exist yet; these tests fail to
//! compile until it lands, which is the expected red.

use crate::page_token::{
    server_key, worker_key, PageTokenKey, Position, QueryIdentity, TokenPlane, CAPPED_TOKEN_ORDERED, CAPPED_TOKEN_PATH,
};
use crate::store::{Cursor, FsStore, PageKey, Store};
use crate::PageTokenError;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

fn key(b: u8) -> PageTokenKey {
    PageTokenKey::from_bytes(&[b; 32])
}

fn base_id() -> QueryIdentity<'static> {
    QueryIdentity {
        prefix: "p/",
        order_by: Some("m"),
        descending: false,
        predicate: Some(("k", "v")),
        subject: Some("alice"),
        placed: None,
    }
}

fn pos(ov: &str, path: &str) -> Cursor {
    Cursor::new(ov, path)
}

fn refused<T: std::fmt::Debug>(r: Result<T, PageTokenError>) -> bool {
    matches!(r, Err(PageTokenError::Refused))
}

fn decode(t: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(t).expect("an issued token is base64url, no padding")
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

// ---- A1: round trip ----------------------------------------------------------------

#[test]
fn a1_round_trip_both_planes_and_shapes() {
    let k = key(7);
    let id = base_id();
    let big = "x".repeat(5_000);
    let cases = [
        ("", "p/1"),
        ("v", "p/1"),
        ("o", "q"),
        (big.as_str(), "p/big"),
        ("caf\u{e9}-\u{65e5}\u{672c}-\u{1f980}", "p/\u{e9}\u{65e5}"),
    ];
    for plane in [TokenPlane::Listing, TokenPlane::Query, TokenPlane::Secrets] {
        for (ov, path) in cases {
            let tok = k.seal(plane_of(&plane), &id, &pos(ov, path)).expect("seal");
            let got = k.open(plane_of(&plane), &id, &tok).expect("open");
            assert_eq!(got, pos(ov, path), "round trip ({} byte order value)", ov.len());
        }
    }
}

fn plane_of(p: &TokenPlane) -> TokenPlane {
    match p {
        TokenPlane::Listing => TokenPlane::Listing,
        TokenPlane::Query => TokenPlane::Query,
        TokenPlane::Secrets => TokenPlane::Secrets,
    }
}

#[test]
fn a1_path_order_opens_with_order_value_equal_path() {
    let k = key(7);
    let id = QueryIdentity { order_by: None, ..base_id() };
    let tok = k.seal(TokenPlane::Listing, &id, &pos("anything", "p/1")).expect("seal");
    let got = k.open(TokenPlane::Listing, &id, &tok).expect("open");
    assert_eq!(got, pos("p/1", "p/1"), "under path order the order value is the path");
}

// ---- A2: alphabet -------------------------------------------------------------------

#[test]
fn a2_tokens_are_url_safe_without_padding() {
    let k = key(7);
    let id = base_id();
    for i in 0..50 {
        let tok = k.seal(TokenPlane::Listing, &id, &pos(&format!("v{i}"), &format!("p/{i}"))).unwrap();
        assert!(!tok.is_empty());
        assert!(
            tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "token alphabet is A-Za-z0-9-_ only: {tok}"
        );
    }
}

// ---- A3: fresh nonce ----------------------------------------------------------------

#[test]
fn a3_sealing_the_same_position_twice_gives_different_tokens() {
    let k = key(7);
    let id = base_id();
    let p = pos("v", "p/1");
    let a = k.seal(TokenPlane::Listing, &id, &p).unwrap();
    let b = k.seal(TokenPlane::Listing, &id, &p).unwrap();
    assert_ne!(a, b, "a fresh nonce per seal");
    assert_eq!(k.open(TokenPlane::Listing, &id, &a).unwrap(), p);
    assert_eq!(k.open(TokenPlane::Listing, &id, &b).unwrap(), p);
}

// ---- A4: length bucketing -----------------------------------------------------------

#[test]
fn a4_length_is_bucketed_in_64_byte_steps() {
    let k = key(7);
    let id = base_id();
    // plaintext = 4 + ov + 4 + path, zero-padded to a multiple of 64.
    let len = |ov: &str, path: &str| k.seal(TokenPlane::Listing, &id, &pos(ov, path)).unwrap().len();
    let one = len("", "a");
    let forty = len("", &"a".repeat(40));
    assert_eq!(one, forty, "1 and 40 byte paths share the first 64-byte bucket");
    assert_eq!(one, 124, "the smallest token is 124 characters (93 bytes, base64url)");
    let sixty = len("", &"a".repeat(60)); // 68 bytes of plaintext: second bucket
    assert!(sixty > one, "the next bucket is longer ({sixty} vs {one})");
    assert_eq!(sixty, len("", &"a".repeat(100)), "56..120 byte paths share bucket two");
}

// ---- A5: tamper ---------------------------------------------------------------------

#[test]
fn a5_every_flipped_byte_is_refused() {
    let k = key(7);
    let id = base_id();
    let tok = k.seal(TokenPlane::Listing, &id, &pos("v", "p/1")).unwrap();
    let raw = decode(&tok);
    assert!(k.open(TokenPlane::Listing, &id, &tok).is_ok(), "the untampered token opens");
    for i in 0..raw.len() {
        let mut bad = raw.clone();
        bad[i] ^= 0x01;
        let bad = URL_SAFE_NO_PAD.encode(&bad);
        assert!(refused(k.open(TokenPlane::Listing, &id, &bad)), "flipping decoded byte {i} must be refused");
    }
}

#[test]
fn a5_truncations_and_non_base64_are_refused() {
    let k = key(7);
    let id = base_id();
    let tok = k.seal(TokenPlane::Listing, &id, &pos("v", "p/1")).unwrap();
    let raw = decode(&tok);
    for n in [raw.len() - 1, 12, 0] {
        let cut = URL_SAFE_NO_PAD.encode(&raw[..n]);
        assert!(refused(k.open(TokenPlane::Listing, &id, &cut)), "a token cut to {n} decoded bytes is refused");
    }
    for junk in ["!!", "a/2", "AAAA=", "p/1", "  ", "\u{e9}"] {
        assert!(refused(k.open(TokenPlane::Listing, &id, junk)), "{junk:?} is not an issued token");
    }
}

// ---- A6: foreign key ----------------------------------------------------------------

#[test]
fn a6_a_token_from_another_key_is_refused() {
    let (k1, k2) = (key(1), key(2));
    let id = base_id();
    let tok = k1.seal(TokenPlane::Query, &id, &pos("v", "p/1")).unwrap();
    assert!(k1.open(TokenPlane::Query, &id, &tok).is_ok());
    assert!(refused(k2.open(TokenPlane::Query, &id, &tok)));
}

// ---- A7: binding --------------------------------------------------------------------

#[test]
fn a7_each_binding_field_change_is_refused() {
    let k = key(7);
    let p = pos("v", "p/1");
    let base = base_id();
    let tok = k.seal(TokenPlane::Listing, &base, &p).unwrap();
    assert!(k.open(TokenPlane::Listing, &base, &tok).is_ok(), "control: same binding opens");

    let variants: Vec<(&str, TokenPlane, QueryIdentity<'static>)> = vec![
        ("plane", TokenPlane::Query, base_id()),
        ("prefix", TokenPlane::Listing, QueryIdentity { prefix: "q/", ..base_id() }),
        ("order_by none", TokenPlane::Listing, QueryIdentity { order_by: None, ..base_id() }),
        ("order_by other", TokenPlane::Listing, QueryIdentity { order_by: Some("n"), ..base_id() }),
        ("descending", TokenPlane::Listing, QueryIdentity { descending: true, ..base_id() }),
        ("predicate key", TokenPlane::Listing, QueryIdentity { predicate: Some(("k2", "v")), ..base_id() }),
        ("predicate value", TokenPlane::Listing, QueryIdentity { predicate: Some(("k", "v2")), ..base_id() }),
        ("predicate dropped", TokenPlane::Listing, QueryIdentity { predicate: None, ..base_id() }),
        ("subject none", TokenPlane::Listing, QueryIdentity { subject: None, ..base_id() }),
        ("subject bob", TokenPlane::Listing, QueryIdentity { subject: Some("bob"), ..base_id() }),
    ];
    for (what, plane, id) in &variants {
        assert!(refused(k.open(plane_of(plane), id, &tok)), "a token sealed for another {what} must be refused");
    }

    // None vs Some(("","")) are different predicates.
    let none_pred = QueryIdentity { predicate: None, ..base_id() };
    let empty_pred = QueryIdentity { predicate: Some(("", "")), ..base_id() };
    let t_none = k.seal(TokenPlane::Listing, &none_pred, &p).unwrap();
    let t_empty = k.seal(TokenPlane::Listing, &empty_pred, &p).unwrap();
    assert!(refused(k.open(TokenPlane::Listing, &empty_pred, &t_none)));
    assert!(refused(k.open(TokenPlane::Listing, &none_pred, &t_empty)));

    // Anonymous (None) is its own subject, distinct from any named one.
    let anon = QueryIdentity { subject: None, ..base_id() };
    let t_anon = k.seal(TokenPlane::Listing, &anon, &p).unwrap();
    assert!(k.open(TokenPlane::Listing, &anon, &t_anon).is_ok());
    assert!(refused(k.open(TokenPlane::Listing, &base_id(), &t_anon)));
}

#[test]
fn a7_adjacent_fields_cannot_be_shifted_into_each_other() {
    let k = key(7);
    let p = pos("v", "p/1");
    let a = QueryIdentity { prefix: "a", order_by: Some("bc"), ..base_id() };
    let b = QueryIdentity { prefix: "ab", order_by: Some("c"), ..base_id() };
    let tok = k.seal(TokenPlane::Listing, &a, &p).unwrap();
    assert!(k.open(TokenPlane::Listing, &a, &tok).is_ok());
    assert!(refused(k.open(TokenPlane::Listing, &b, &tok)), "prefix/order_by boundary");

    let a = QueryIdentity { predicate: Some(("ab", "c")), ..base_id() };
    let b = QueryIdentity { predicate: Some(("a", "bc")), ..base_id() };
    let tok = k.seal(TokenPlane::Listing, &a, &p).unwrap();
    assert!(k.open(TokenPlane::Listing, &a, &tok).is_ok());
    assert!(refused(k.open(TokenPlane::Listing, &b, &tok)), "predicate key/value boundary");
}

// ---- A8: opaque ---------------------------------------------------------------------

#[test]
fn a8_the_token_does_not_contain_the_position() {
    let k = key(7);
    let id = base_id();
    let (ov, path) = ("secret-order-value-9c1e", "q/2-denied-7f3a");
    let tok = k.seal(TokenPlane::Listing, &id, &pos(ov, path)).unwrap();
    let raw = decode(&tok);
    for needle in [ov, path] {
        assert!(!tok.contains(needle), "token string contains {needle}");
        assert!(!contains(&raw, needle.as_bytes()), "token bytes contain {needle}");
    }
    // Path order too.
    let id = QueryIdentity { order_by: None, ..base_id() };
    let tok = k.seal(TokenPlane::Listing, &id, &pos(ov, path)).unwrap();
    let raw = decode(&tok);
    assert!(!tok.contains(path) && !contains(&raw, path.as_bytes()));
}

// ---- A9: path order carries the path once ----------------------------------------------

#[test]
fn a9_path_order_does_not_double_the_path() {
    let k = key(7);
    let id = QueryIdentity { order_by: None, ..base_id() };
    let short = k.seal(TokenPlane::Listing, &id, &pos("x", "a")).unwrap();
    let long_path = "b".repeat(50);
    let long = k.seal(TokenPlane::Listing, &id, &pos("x", &long_path)).unwrap();
    assert_eq!(short.len(), 124);
    assert_eq!(long.len(), short.len(), "a 50 byte path is one 64-byte bucket; carrying it twice would need a second");
    assert_eq!(k.open(TokenPlane::Listing, &id, &long).unwrap(), pos(&long_path, &long_path));
}

// ---- B8: the two acquisition paths ------------------------------------------------------

#[test]
fn b8_worker_key_only_loads_and_never_creates() {
    let dir = tempfile::tempdir().unwrap();
    let worker_store: Box<dyn Store> = Box::new(FsStore::open(dir.path()).unwrap());
    let err = match worker_key(worker_store.as_ref()) {
        Ok(_) => panic!("a worker over a data dir with no key must fail"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("page-token key"), "the error names the page-token key: {err}");
    assert!(!dir.path().join("page-token.key").exists(), "the worker path must not create the key");

    // The server creates it; afterwards the worker succeeds and the two agree.
    let server_store: Box<dyn Store> = Box::new(FsStore::open(dir.path()).unwrap());
    let sk = server_key(server_store.as_ref()).expect("server_key creates");
    assert!(dir.path().join("page-token.key").exists());
    let wk = worker_key(worker_store.as_ref()).expect("worker loads the server's key");
    let id = base_id();
    let t1 = sk.seal(TokenPlane::Query, &id, &pos("v", "p/1")).unwrap();
    let t2 = wk.seal(TokenPlane::Query, &id, &pos("v", "p/2")).unwrap();
    assert_eq!(wk.open(TokenPlane::Query, &id, &t1).unwrap(), pos("v", "p/1"));
    assert_eq!(sk.open(TokenPlane::Query, &id, &t2).unwrap(), pos("v", "p/2"));
}

// ---- the token of a page that ended at a cap --------------------------------------

/// A token carries its version, a nonce and a tag beside its plaintext.
const AROUND: usize = 1 + 12 + 16;

fn capped_plain(rank: u8, flag: u8, value: &str, path: &str, len: usize) -> Vec<u8> {
    let mut p = vec![rank, flag];
    for field in [value, path] {
        p.extend_from_slice(&(field.len() as u32).to_be_bytes());
        p.extend_from_slice(field.as_bytes());
    }
    p.resize(len, 0);
    p
}

fn path_id() -> QueryIdentity<'static> {
    QueryIdentity { order_by: None, predicate: None, ..base_id() }
}

#[test]
fn a10_a_capped_token_round_trips_at_one_length_per_ordering() {
    let k = key(7);
    let long = "s".repeat(5_000);
    for (id, len) in [(path_id(), CAPPED_TOKEN_PATH), (base_id(), CAPPED_TOKEN_ORDERED)] {
        let values: &[&str] = if id.order_by.is_some() { &["", "v", &long] } else { &[""] };
        for value in values {
            for path in ["p/1".to_string(), format!("p/{}", "n".repeat(1_022))] {
                let row = PageKey::cut(path, 1, value);
                let token = k.seal_capped(TokenPlane::Query, &id, &row).expect("seal");
                assert_eq!(decode(&token).len(), len + AROUND, "{} byte value", value.len());
                let got = k.open_position(TokenPlane::Query, &id, &token).expect("open");
                assert!(matches!(got, Position::Capped(got) if got == row), "{} byte value", value.len());
                assert!(refused(k.open(TokenPlane::Query, &id, &token)), "it is no row's cursor");
            }
        }
    }
}

#[test]
fn a10_a_capped_token_with_altered_padding_or_an_unknown_flag_is_refused() {
    let k = key(7);
    let opens = |id: &QueryIdentity<'_>, plain: Vec<u8>| {
        let token = k.seal_plain(0x03, TokenPlane::Query, id, plain);
        match k.open_position(TokenPlane::Query, id, &token) {
            Ok(_) => true,
            Err(e) => {
                assert_eq!(e, PageTokenError::Refused);
                false
            }
        }
    };
    for (id, value, len) in [(path_id(), "", CAPPED_TOKEN_PATH), (base_id(), "v", CAPPED_TOKEN_ORDERED)] {
        let good = capped_plain(1, 0, value, "p/1", len);
        assert!(opens(&id, good.clone()), "the control opens");
        let mut marked = good.clone();
        marked[len - 1] = 1;
        assert!(!opens(&id, marked), "a padding byte that is not zero");
        for other in [len - 1, len + 1, len + 64, len - 64] {
            assert!(!opens(&id, capped_plain(1, 0, value, "p/1", other)), "{other} bytes of plaintext");
        }
        for flag in [2, 0xff] {
            assert!(!opens(&id, capped_plain(1, flag, value, "p/1", len)), "flag {flag}");
        }
        for rank in [0, 6] {
            assert!(!opens(&id, capped_plain(rank, 0, value, "p/1", len)), "rank {rank}");
        }
    }
    assert!(!opens(&path_id(), capped_plain(1, 0, "v", "p/1", CAPPED_TOKEN_PATH)), "path order carries no value");
}
