//! A conditional read of a binary value: the tag comes from the object's attributes, so an answer the preconditions
//! settle loads no bytes. The read gate and a site check come first, whatever tag the caller sends.
//!
//! cargo test -p restactd --lib conditional_binary_read
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::http::{header, StatusCode};
use serde_json::json;

use crate::site_checks::Scope;
use crate::store::sha256_hex;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::blob_read_tests::CountingStore;
use crate::tests::grants_tests::{token, Resp};
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_object_tests::put_bytes;
use crate::tests::site_checks_support::*;
use crate::{HostBuilder, Principal};

const PATH: &str = "media/one";
const BYTES: &[u8] = b"\x89PNG-conditional";

struct Rig {
    site: Site,
    store: Arc<CountingStore>,
}

/// A host that holds [`PATH`], a binary value of alice's, readable by everybody.
async fn rig(b: HostBuilder) -> Rig {
    let store = CountingStore::new(Arc::new(MemStore::new()));
    let site = host_on(b, store.clone());
    put_bytes(&site, PATH, "image/png", BYTES).await;
    readable_by(&site, "public");
    Rig { site, store }
}

fn readable_by(site: &Site, read: &str) {
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    let policy = json!({"read": [read], "write": ["owner"], "delete": ["owner"]}).to_string();
    let attrs = serde_json::from_value(json!({ "$policy": policy })).expect("attributes");
    site.exec.object_put(PATH, &alice, attrs, None).expect("set the policy");
}

impl Rig {
    /// The answer, and how often the value's bytes were read for it.
    async fn ask(&self, method: &str, sub: &str, path: &str, fields: &[(&str, &str)]) -> (Resp, usize) {
        self.store.reset();
        let r = stock(&self.site.st, method, &format!("/act/{path}"), Some(&token(sub)), fields, None).await;
        (r, self.store.reads_of(&sha256_hex(BYTES)))
    }

    async fn tag(&self) -> String {
        let (r, reads) = self.ask("GET", "alice", PATH, &[]).await;
        assert_eq!((r.status, reads), (StatusCode::OK, 1), "{}", r.text);
        etag(&r).expect("a tag")
    }
}

fn etag(r: &Resp) -> Option<String> {
    r.headers.get(header::ETAG).map(|v| v.to_str().unwrap().to_string())
}

/// Everything a caller can compare: status, header fields and body.
fn face(r: &Resp) -> (StatusCode, String, String) {
    (r.status, format!("{:?}", r.headers), r.text.clone())
}

#[tokio::test]
async fn preconditions_that_settle_the_answer_load_no_bytes() {
    let rig = rig(HostBuilder::new()).await;
    let tag = rig.tag().await;
    let weak = format!("W/{tag}");
    let cases: [(&[(&str, &str)], u16); 7] = [
        (&[("if-none-match", &tag)], 304),
        (&[("if-none-match", &weak)], 304),
        (&[("if-none-match", "*")], 304),
        (&[("if-match", &tag), ("if-none-match", &tag)], 304),
        (&[("if-match", "\"other\"")], 412),
        (&[("if-match", "\"other\""), ("if-none-match", &tag)], 412),
        (&[("if-none-match", "not-a-tag")], 400),
    ];
    for method in ["GET", "HEAD"] {
        for (fields, status) in cases {
            let (r, reads) = rig.ask(method, "alice", PATH, fields).await;
            assert_eq!(r.status.as_u16(), status, "{method} {fields:?}: {}", r.text);
            assert_eq!(reads, 0, "{method} {fields:?} read the bytes");
            if status == 304 {
                assert_eq!(etag(&r).as_deref(), Some(tag.as_str()), "{method} {fields:?}");
                assert_eq!(r.headers[header::CACHE_CONTROL], "private, max-age=3600", "{method} {fields:?}");
            }
        }
    }
}

#[tokio::test]
async fn preconditions_that_pass_send_the_value() {
    let rig = rig(HostBuilder::new()).await;
    let tag = rig.tag().await;
    for fields in [&[("if-none-match", "\"other\"")], &[("if-match", tag.as_str())], &[("if-match", "*")]] {
        let (r, reads) = rig.ask("GET", "alice", PATH, fields).await;
        assert_eq!((r.status, reads), (StatusCode::OK, 1), "{fields:?}: {}", r.text);
        assert_eq!(etag(&r).as_deref(), Some(tag.as_str()), "{fields:?}");
        assert_eq!(r.headers[header::CONTENT_TYPE], "image/png", "{fields:?}");
    }
}

#[tokio::test]
async fn a_caller_who_may_not_read_gets_one_answer_whatever_tag_they_send() {
    let rig = rig(HostBuilder::new()).await;
    readable_by(&rig.site, "owner");
    let tag = rig.tag().await;
    let (plain, reads) = rig.ask("GET", "bob", PATH, &[]).await;
    assert_eq!((plain.status, reads), (StatusCode::NOT_FOUND, 0));
    let conditions = [
        ("if-none-match", tag.as_str()),
        ("if-none-match", "*"),
        ("if-none-match", "not-a-tag"),
        ("if-match", tag.as_str()),
        ("if-match", "\"other\""),
    ];
    for condition in conditions {
        let (r, reads) = rig.ask("GET", "bob", PATH, &[condition]).await;
        assert_eq!(face(&r), face(&plain), "{condition:?}");
        assert_eq!(reads, 0, "{condition:?}");
        let (absent, _) = rig.ask("GET", "bob", "media/two", &[condition]).await;
        assert_eq!(absent.status, r.status, "{condition:?}");
        assert_eq!(absent.text.replace("media/two", PATH), r.text, "{condition:?}: as at an absent path");
    }
}

#[tokio::test]
async fn a_checked_value_is_loaded_and_judged_before_its_tag_is_compared() {
    let log = Log::default();
    let accepts = Arc::new(AtomicBool::new(true));
    let now = accepts.clone();
    let rig =
        rig(check_objects(HostBuilder::new(), Scope::under("media"), &log, move |_| now.load(Ordering::SeqCst))).await;
    let tag = rig.tag().await;
    let judged = log.count();
    let (r, reads) = rig.ask("GET", "alice", PATH, &[("if-none-match", &tag)]).await;
    assert_eq!((r.status, reads), (StatusCode::NOT_MODIFIED, 1));
    assert_eq!(r.headers[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(log.count(), judged + 1, "the check saw the value");
    assert_eq!(log.last().bytes, BYTES);

    accepts.store(false, Ordering::SeqCst);
    let (plain, _) = rig.ask("GET", "alice", PATH, &[]).await;
    assert_refused(&plain);
    for condition in [("if-none-match", tag.as_str()), ("if-none-match", "*"), ("if-match", "\"other\"")] {
        let (r, reads) = rig.ask("GET", "alice", PATH, &[condition]).await;
        assert_eq!((face(&r), reads), (face(&plain), 1), "{condition:?}");
    }

    readable_by(&rig.site, "owner");
    let before = log.count();
    let (plain, _) = rig.ask("GET", "bob", PATH, &[]).await;
    assert_eq!(plain.status, StatusCode::NOT_FOUND);
    let (r, reads) = rig.ask("GET", "bob", PATH, &[("if-none-match", "*")]).await;
    assert_eq!((face(&r), reads), (face(&plain), 0));
    assert_eq!(log.count(), before, "a value its caller may not read is not judged");
}

fn file_holding(dir: &Path, bytes: &[u8]) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find_map(|p| {
        if p.is_dir() {
            return file_holding(&p, bytes);
        }
        (std::fs::read(&p).ok()? == bytes).then_some(p)
    })
}

/// The bytes are not looked at, so only a read that needs them reports that they are damaged or gone.
#[tokio::test]
async fn a_damaged_or_missing_value_is_reported_where_its_bytes_are_needed() {
    for gone in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).unwrap());
        let site = host_on(HostBuilder::new(), store);
        put_bytes(&site, PATH, "image/png", BYTES).await;
        let whole = get(&site, PATH).await;
        let tag = etag(&whole).expect("a tag");
        let blob = file_holding(dir.path(), BYTES).expect("the value's file");
        if gone {
            std::fs::remove_file(&blob).unwrap();
        } else {
            std::fs::write(&blob, b"something else").unwrap();
        }
        let r = get(&site, PATH).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "gone={gone}: {}", r.text);
        let r = req(&site, "GET", &format!("/act/{PATH}"), &[("if-none-match", &tag)], None).await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED, "gone={gone}: {}", r.text);
        let r = req(&site, "GET", &format!("/act/{PATH}"), &[("if-none-match", "\"other\"")], None).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "gone={gone}: {}", r.text);
    }
}
