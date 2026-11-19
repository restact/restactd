//! #1690 on PostgreSQL: a bounded blob read measures the row with `octet_length` and never sends an
//! over-max row's bytes. Gated on `RESTACT_DATABASE_URL` like the other PG cells.
//!
//! API the implementer must provide: `pg::store::BLOB_BOUNDED_SQL`, the `&str` constant holding the single bounded-read
//! statement (`$1` the sha, `$2` the max; it returns `(octet_length(bytes)::bigint, bytes or NULL)`). `get_blob_bounded`
//! runs it and these cells run it directly. The name is the tests' choice: rename it here if another is picked.

use crate::store::{is_blob_integrity_fault, sha256_hex, BlobRead, Store};
use std::sync::Arc;

fn url(what: &str) -> Option<String> {
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
    if url.is_none() {
        assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not");
        eprintln!("SKIP {what}: RESTACT_DATABASE_URL unset");
    }
    url
}

fn node(url: &str) -> Arc<dyn Store> {
    let backend = super::test_support::backend(url).expect("connect postgres");
    Arc::new(super::store::PgStore::from_backend_with_object_cap(backend, None))
}

fn unique(kind: &str) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{kind}{}x{nanos}", std::process::id())
}

/// S1 on PostgreSQL: exactly `max` bytes is found, one more is `TooLarge` carrying the stored length, an absent
/// hash is `Missing`, and bytes under the wrong hash are an integrity fault.
#[tokio::test(flavor = "multi_thread")]
async fn pg_s1_bounded_read_edges() {
    let Some(url) = url("pg_s1_bounded_read_edges") else { return };
    let _scope = super::test_support::scope_for(1, super::test_support::MAX_EXTRA_LOCKERS);
    let s = node(&url);
    let bytes = unique("s1").into_bytes();
    let n = bytes.len() as u64;
    let sha = sha256_hex(&bytes);
    s.put_blob(&sha, &bytes).unwrap();
    assert!(matches!(s.get_blob_bounded(&sha, n).unwrap(), BlobRead::Found(b) if b == bytes), "exactly max bytes is found");
    assert!(matches!(s.get_blob_bounded(&sha, n - 1).unwrap(), BlobRead::TooLarge { len } if len == n), "one over is TooLarge carrying the length");
    assert!(matches!(s.get_blob_bounded(&sha256_hex(unique("none").as_bytes()), n).unwrap(), BlobRead::Missing));
    // Planted under the wrong key: within max it is damage.
    let wrong = sha256_hex(unique("wrong").as_bytes());
    let mut conn = super::test_support::raw_connect(&url).await.expect("connect");
    sqlx::query("INSERT INTO blobs (sha256, bytes) VALUES ($1, $2)").bind(&wrong).bind(&b"not the preimage"[..]).execute(&mut conn).await.unwrap();
    let e = s.get_blob_bounded(&wrong, 1024).unwrap_err();
    assert!(is_blob_integrity_fault(&e), "bytes that do not hash to their key are an integrity fault: {e}");
}

/// S4: a 4 MiB row planted by SQL, whose bytes do not hash, read with max 1 MiB is `TooLarge`, not an integrity
/// fault (size is checked before the hash), and the store's own statement sends no bytes for it.
#[tokio::test(flavor = "multi_thread")]
async fn pg_s4_an_oversize_row_is_refused_by_size_and_its_bytes_stay_on_the_server() {
    let Some(url) = url("pg_s4") else { return };
    let _scope = super::test_support::scope_for(1, super::test_support::MAX_EXTRA_LOCKERS);
    let s = node(&url);
    let key = sha256_hex(unique("s4").as_bytes());
    let four_mib = 4u64 * 1024 * 1024;
    let mut conn = super::test_support::raw_connect(&url).await.expect("connect");
    sqlx::query("INSERT INTO blobs (sha256, bytes) VALUES ($1, $2)").bind(&key).bind(vec![0xABu8; four_mib as usize]).execute(&mut conn).await.unwrap();
    match s.get_blob_bounded(&key, 1024 * 1024) {
        Ok(BlobRead::TooLarge { len }) => assert_eq!(len, four_mib),
        other => panic!("a 4 MiB row under max 1 MiB must be TooLarge {{ len: 4 MiB }}, not {other:?}"),
    }
    // The same statement the store runs: the bytes column is NULL for an over-max row, the length is not.
    let (len, bytes): (i64, Option<Vec<u8>>) =
        sqlx::query_as(super::store::BLOB_BOUNDED_SQL).bind(&key).bind(1024i64 * 1024).fetch_one(&mut conn).await.unwrap();
    assert_eq!(len as u64, four_mib);
    assert!(bytes.is_none(), "an over-max row's bytes must not leave the server");
    let (_, under): (i64, Option<Vec<u8>>) =
        sqlx::query_as(super::store::BLOB_BOUNDED_SQL).bind(&key).bind(i64::try_from(four_mib).unwrap()).fetch_one(&mut conn).await.unwrap();
    assert_eq!(under.map(|b| b.len() as u64), Some(four_mib), "a row at max is sent");
}
