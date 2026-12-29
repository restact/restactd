//! A secrets-mount slot whose path could never be named in a connector's `secretRefs`
//! (a control character, `?`, `#`, `%`, `\`, `:`, space or a relative segment) is refused `400`
//! on a write, with or without `value`, and nothing is stored. A backend that itself reports
//! `InvalidInput` for a key is a `400`, not a `503`.

use std::sync::Arc;

use axum::http::StatusCode;

use crate::app_state::AppState;
use crate::tests::ancestry_guard_tests::{exists, state, state_with_backend, tag, Cfg};
use crate::tests::anchored_definitions_tests::raw;
use crate::tests::grants_tests::{backends, token};
use crate::tests::test_support::seal;

async fn put(st: &Arc<AppState>, who: &str, uri_tail: &str, body: &str) -> (StatusCode, String) {
    let r = raw(st, "PUT", &format!("/act/{uri_tail}"), Some(&token(who)), Some("application/json"), body).await;
    (r.status, r.text)
}

#[tokio::test]
async fn an_unnameable_slot_path_is_refused_400_and_creates_nothing() {
    let cases: [(&str, &str); 5] =
        [("caf%C3%A9", "caf\u{e9}"), ("git%09hub", "git\thub"), ("a%3Fb", "a?b"), ("a%23b", "a#b"), ("a%25b", "a%b")];
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for (enc, raw_name) in cases {
            for writes_value in [true, false] {
                let tail = format!("ws/{t}/secrets/{enc}");
                let (status, text) = if writes_value {
                    seal(&st, Some(&token("alice")), &tail, "s3cret").await
                } else {
                    put(&st, "alice", &tail, r#"{"note":"x"}"#).await
                };
                assert_eq!(status, StatusCode::BAD_REQUEST, "[{n}] {enc} value={writes_value}: {text}");
                assert!(!text.contains(enc) && !text.contains(raw_name), "[{n}] the message must not echo the path");
                assert!(!exists(&st, &format!("ws/{t}/secrets/{raw_name}")), "[{n}] {enc}: nothing stored");
            }
        }
        let (status, text) = put(&st, "alice", &format!("ws/{t}/secrets/%2e%2e"), r#"{"note":"x"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "[{n}] ..: {text}");
        assert!(!exists(&st, &format!("ws/{t}/secrets/..")), "[{n}] ..: nothing stored");
        // Control: a nameable slot still works.
        let (status, text) = seal(&st, Some(&token("alice")), &format!("ws/{t}/secrets/ok"), "s3cret").await;
        assert!(status.is_success(), "[{n}] control: {text}");
    }
}

/// An empty body and a binary body on an unnameable slot are refused alike.
#[tokio::test]
async fn an_unnameable_slot_path_is_refused_for_every_body_shape() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let uri = format!("/act/ws/{t}/secrets/a%3Fb");
        for (ctype, body) in [(Some("application/json"), "{}"), (Some("application/octet-stream"), "raw")] {
            let r = raw(&st, "PUT", &uri, Some(&token("alice")), ctype, body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {ctype:?}: {}", r.text);
        }
        assert!(!exists(&st, &format!("ws/{t}/secrets/a?b")), "[{n}] nothing stored");
    }
}

/// A backend that reports `InvalidInput` for a key is a client error, not an outage.
struct RefusingBackend;
impl crate::secrets::SecretsBackend for RefusingBackend {
    fn put(&self, _k: &str, _v: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "refused"))
    }
    fn meta(&self, _k: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _k: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn resolve(&self, _k: &str, _version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "refusing (secret_slot_path_tests)"
    }
}

#[tokio::test]
async fn a_backend_invalid_input_on_put_is_400_not_503() {
    for b in backends() {
        let n = b.name;
        let st = state_with_backend(b.store.clone(), Cfg::INHERIT, None, Arc::new(RefusingBackend));
        let t = tag();
        let (status, text) = seal(&st, Some(&token("alice")), &format!("ws/{t}/secrets/k"), "s3cret").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "[{n}] {text}");
        assert!(!exists(&st, &format!("ws/{t}/secrets/k")), "[{n}] nothing stored");
    }
}
