//! restact#1017 / RFC 9110 9.3.4: a data-plane `PUT` that CREATES the object answers
//! `201 Created`; one that replaces an existing object answers `204 No Content`. This holds
//! for a JSON body, a binary (`$blob`) body and a secrets-mount slot, on every store.
//! A refused write is never `201`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::grants_tests::{backends, token};

async fn put(
    st: &Arc<AppState>,
    who: &str,
    uri: &str,
    ctype: &str,
    body: &str,
    extra: &[(&str, &str)],
) -> (StatusCode, String) {
    let mut b = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .header(header::CONTENT_TYPE, ctype);
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn get(st: &Arc<AppState>, who: &str, uri: &str) -> String {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .body(Body::empty())
        .unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    String::from_utf8_lossy(&bytes).to_string()
}

async fn delete(st: &Arc<AppState>, who: &str, uri: &str) -> StatusCode {
    let req = Request::builder()
        .method("DELETE")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .body(Body::empty())
        .unwrap();
    crate::grants::test_router(st).oneshot(req).await.expect("response").status()
}

/// A first JSON PUT is `201`, the replacement is `204`, and a PUT after a DELETE creates again.
#[tokio::test]
async fn a_json_put_answers_201_on_create_and_204_on_replace() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let uri = format!("/act/{t}/doc");
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"v":"1"}"#, &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] first PUT creates: {body}");
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"v":"2"}"#, &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] second PUT replaces: {body}");
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"v":"2"}"#, &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] an identical re-PUT is still an update: {body}");
        assert_eq!(delete(&st, "alice", &uri).await, StatusCode::NO_CONTENT, "[{n}] DELETE keeps 204");
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"v":"3"}"#, &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] a PUT after DELETE creates again: {body}");
    }
}

/// Children and siblings are independent objects: each first PUT is a create.
#[tokio::test]
async fn each_new_path_is_its_own_create() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for p in ["parent", "parent/child", "sibling"] {
            let (s, body) = put(&st, "alice", &format!("/act/{t}/{p}"), "application/json", r#"{"k":"v"}"#, &[]).await;
            assert_eq!(s, StatusCode::CREATED, "[{n}] {p}: {body}");
        }
        let (s, body) =
            put(&st, "alice", &format!("/act/{t}/parent/child"), "application/json", r#"{"k":"w"}"#, &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] child replace: {body}");
    }
}

/// The create-only write (`If-None-Match: *`, restact#182) creates with `201`.
#[tokio::test]
async fn a_create_only_put_answers_201_and_its_refusal_is_412() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let uri = format!("/act/{t}/once");
        let inm: &[(&str, &str)] = &[("if-none-match", "*")];
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"v":"1"}"#, inm).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] create-only on an absent object: {body}");
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"v":"2"}"#, inm).await;
        assert_eq!(s, StatusCode::PRECONDITION_FAILED, "[{n}] create-only on an existing object: {body}");
    }
}

/// A binary (non-JSON) PUT stores a `$blob`: first `201`, replacement `204`.
#[tokio::test]
async fn a_binary_put_answers_201_on_create_and_204_on_replace() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let uri = format!("/act/{t}/blob");
        let (s, body) = put(&st, "alice", &uri, "application/octet-stream", "abc", &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] first binary PUT creates: {body}");
        let (s, body) = put(&st, "alice", &uri, "application/octet-stream", "abcd", &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] second binary PUT replaces: {body}");
        // A different media type on the same object is still a replace.
        let (s, body) = put(&st, "alice", &uri, "image/png", "png", &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] retyping an existing blob replaces: {body}");
    }
}

/// A JSON object PUT over an existing blob (and the reverse) is a replace, not a create.
#[tokio::test]
async fn switching_between_json_and_blob_on_an_existing_object_is_a_replace() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let uri = format!("/act/{t}/morph");
        assert_eq!(
            put(&st, "alice", &uri, "application/json", r#"{"k":"v"}"#, &[]).await.0,
            StatusCode::CREATED,
            "[{n}]"
        );
        let (s, body) = put(&st, "alice", &uri, "application/octet-stream", "raw", &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] blob over json: {body}");
        let (s, body) = put(&st, "alice", &uri, "application/json", r#"{"k":"v2"}"#, &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] json over blob: {body}");
    }
}

/// A secrets-mount slot (`/act/ws/<t>/secrets/<name>`): a value-carrying and a
/// metadata-only create are `201`, the rewrite is `204`.
#[tokio::test]
async fn a_secrets_mount_put_answers_201_on_create_and_204_on_replace() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let with_value = format!("/act/ws/{t}/secrets/key");
        let (s, body) = put(&st, "alice", &with_value, "application/json", r#"{"value":"s3cret"}"#, &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] first slot PUT creates: {body}");
        assert!(!body.contains("s3cret"), "[{n}] the value is never echoed");
        let (s, body) = put(&st, "alice", &with_value, "application/json", r#"{"value":"rotated"}"#, &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] rotating the slot replaces: {body}");

        let meta = format!("/act/ws/{t}/secrets/meta-only");
        let (s, body) = put(&st, "alice", &meta, "application/json", "{}", &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] a metadata-only slot create: {body}");
        let (s, body) = put(&st, "alice", &meta, "application/json", "{}", &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] its rewrite: {body}");
    }
}

/// Negative: a refused PUT is never `201` and creates nothing. A non-owner cannot write over
/// an existing object (403), and an invalid body on an absent path is 400, not 201.
#[tokio::test]
async fn a_refused_put_is_never_201() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let uri = format!("/act/{t}/mine");
        assert_eq!(
            put(&st, "alice", &uri, "application/json", r#"{"k":"v"}"#, &[]).await.0,
            StatusCode::CREATED,
            "[{n}] seed"
        );
        let (s, body) = put(&st, "bob", &uri, "application/json", r#"{"k":"theft"}"#, &[]).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "[{n}] a non-owner's overwrite is refused, not 201/204: {body}");
        let stored = get(&st, "alice", &uri).await;
        assert!(
            stored.contains(r#""k":"v""#) && !stored.contains("theft"),
            "[{n}] alice's value is unchanged: {stored}"
        );
        let (s, body) =
            put(&st, "alice", &format!("/act/{t}/bad"), "application/json", r#""not an object""#, &[]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "[{n}] {body}");
        let (s, _) = put(&st, "alice", &format!("/act/{t}/bad"), "application/json", r#"{"k":"v"}"#, &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] the refused write left the path absent, so this PUT creates");
    }
}

/// A PUT to an ancestor of an existing object: a path that holds no stored data of its own
/// is created by its first PUT, even though descendants already exist beneath it.
#[tokio::test]
async fn a_put_to_the_ancestor_of_an_existing_object() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        let child = format!("/act/{t}/parent/child");
        let (s, body) = put(&st, "alice", &child, "application/json", r#"{"k":"v"}"#, &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] the child create: {body}");
        let parent = format!("/act/{t}/parent");
        let (s, body) = put(&st, "alice", &parent, "application/json", r#"{"p":"1"}"#, &[]).await;
        assert_eq!(s, StatusCode::CREATED, "[{n}] the ancestor held no data of its own: {body}");
        let (s, body) = put(&st, "alice", &parent, "application/json", r#"{"p":"2"}"#, &[]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] its second PUT replaces: {body}");
    }
}
