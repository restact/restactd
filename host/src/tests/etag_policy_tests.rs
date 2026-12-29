//! ADR-0148 (restactd#252): the object `ETag` covers the object's own stored `$owner` and
//! `$policy`, is keyed (HMAC under a key derived from the store's host key) and bound to the
//! path. Written FIRST: every test here fails on a host whose tag is the sha256 of the readable
//! member map alone, for the reason named on it. The cell numbers are these tests' own.
//!
//! Over HTTP (the router), every behaviour test loops `grants_tests::backends()` (Mem, Fs, and
//! PostgreSQL under `--features postgres` with `RESTACT_DATABASE_URL`). alice owns, bob reads
//! where a `$policy` names him or the public, and is not a manager.
//!
//! Cells 11, 12 (the executor and budget tests) live beside the code they rewrite, in
//! `wasm_exec/data.rs` and `budget.rs`; cell 5 is in `admin_reown_tests.rs`; cell 13 is the
//! rewritten pins in `typed_values_tests.rs` and `http_tests.rs`; cell 14 sits beside the other
//! secrets-mount slot tests in `http_tests.rs`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{sha256_hex, Attrs, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
const PUBLIC_READ_WRITE: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nETAG-POLICY-BYTES";

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    fn etag(&self) -> String {
        self.headers
            .get(header::ETAG)
            .unwrap_or_else(|| panic!("no ETag on {} {:?}", self.status, self.headers))
            .to_str()
            .unwrap()
            .to_string()
    }
}

struct Fx {
    st: Arc<AppState>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    fn on(store: Arc<dyn Store>, inherit: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        let root: String = uniq("ep").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st: Arc::new(st), root: format!("ep{root}"), alice: token("alice"), bob: token("bob") }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        who: &str,
        ctype: Option<&str>,
        body: &[u8],
        hdrs: &[(&str, &str)],
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {who}"));
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        for (k, v) in hdrs {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_vec())).expect("request"))
            .await
            .expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec();
        Resp { status, headers, body }
    }

    async fn get(&self, who: &str, path: &str) -> Resp {
        self.call("GET", &format!("/act/{path}"), who, None, b"", &[]).await
    }
    async fn get_meta_policy_raw(&self, who: &str, path: &str) -> Resp {
        self.call("GET", &format!("/act/{path}?meta=policy&raw=1"), who, None, b"", &[]).await
    }
    async fn put(&self, who: &str, path: &str, body: &str, if_match: Option<&str>) -> Resp {
        let h: Vec<(&str, &str)> = if_match.map(|t| ("if-match", t)).into_iter().collect();
        self.call("PUT", &format!("/act/{path}"), who, Some("application/json"), body.as_bytes(), &h).await
    }
    async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body, None).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.text()
        );
    }
    async fn put_bin(&self, who: &str, path: &str, ctype: &str, bytes: &[u8], if_match: Option<&str>) -> Resp {
        let h: Vec<(&str, &str)> = if_match.map(|t| ("if-match", t)).into_iter().collect();
        self.call("PUT", &format!("/act/{path}"), who, Some(ctype), bytes, &h).await
    }
    async fn delete(&self, who: &str, path: &str, if_match: Option<&str>) -> Resp {
        let h: Vec<(&str, &str)> = if_match.map(|t| ("if-match", t)).into_iter().collect();
        self.call("DELETE", &format!("/act/{path}"), who, None, b"", &h).await
    }
    async fn tag(&self, who: &str, path: &str) -> String {
        let r = self.get(who, path).await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.text());
        r.etag()
    }
    fn stored(&self, path: &str) -> Attrs {
        self.st.store.get_attrs(path).expect("store read")
    }
}

fn quoted_sha(bytes: &[u8]) -> String {
    format!("\"{}\"", sha256_hex(bytes))
}

// ---- cells 1-4 ----------------------------------------------------------------------------

/// Cell 1. A `$policy`-only write changes the tag; the body is byte-identical. Fails today: the
/// tag is over the readable map, which never holds `$policy`, so it does not move.
async fn adr0148_c1_a_policy_write_changes_the_tag_and_not_the_body() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c1");
        fx.must_put(&fx.alice, &o, r#"{"a":"1"}"#).await;
        let g0 = fx.get(&fx.alice, &o).await;
        let t0 = g0.etag();
        let r = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ}}}"#), None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text());
        let g1 = fx.get(&fx.alice, &o).await;
        assert_eq!(g1.body, g0.body, "[{n}] the body is byte-identical");
        assert_ne!(g1.etag(), t0, "[{n}] ADR-0148 D1: a `$policy` write must change the ETag");
    }
}

/// Cell 2. A stale tag (taken before a `$policy`-only write) is refused on a member PUT, a
/// `$policy` PUT and a DELETE, each writing nothing; each then succeeds with the current tag.
async fn adr0148_c2_a_stale_tag_is_refused_and_nothing_is_written() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c2");
        fx.must_put(&fx.alice, &o, r#"{"a":"1"}"#).await;
        let t0 = fx.tag(&fx.alice, &o).await;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ}}}"#)).await;
        let policy_before = fx.get_meta_policy_raw(&fx.alice, &o).await;
        assert_eq!(policy_before.status, StatusCode::OK, "[{n}] {}", policy_before.text());

        let r = fx.put(&fx.alice, &o, r#"{"a":"2"}"#, Some(&t0)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] member PUT with a pre-policy tag: {}", r.text());
        assert_eq!(fx.stored(&o).get("a"), Some(&json!("1")), "[{n}] `a` is still \"1\"");

        let other = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
        let r = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{other}}}"#), Some(&t0)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] $policy PUT with a pre-policy tag: {}", r.text());
        assert_eq!(
            fx.get_meta_policy_raw(&fx.alice, &o).await.body,
            policy_before.body,
            "[{n}] the policy is unchanged"
        );

        let r = fx.delete(&fx.alice, &o, Some(&t0)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] DELETE with a pre-policy tag: {}", r.text());
        assert_eq!(fx.get(&fx.alice, &o).await.status, StatusCode::OK, "[{n}] the object remains");

        // Each succeeds with the current tag.
        let t1 = fx.tag(&fx.alice, &o).await;
        assert_eq!(fx.put(&fx.alice, &o, r#"{"a":"2"}"#, Some(&t1)).await.status, StatusCode::NO_CONTENT, "[{n}]");
        let t2 = fx.tag(&fx.alice, &o).await;
        let r = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{other}}}"#), Some(&t2)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text());
        let t3 = fx.tag(&fx.alice, &o).await;
        assert_eq!(fx.delete(&fx.alice, &o, Some(&t3)).await.status, StatusCode::NO_CONTENT, "[{n}]");
    }
}

/// Cell 3. A `$policy: null` removal changes the tag; the same removal with the pre-removal tag
/// is `412` and the policy remains.
async fn adr0148_c3_a_policy_removal_changes_the_tag_and_a_stale_removal_is_refused() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c3");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ}}}"#)).await;
        let before = fx.tag(&fx.alice, &o).await;
        // A concurrent manager changes the policy; the editor then tries to remove it.
        let other = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"$policy":{other}}}"#)).await;
        let r = fx.put(&fx.alice, &o, r#"{"$policy":null}"#, Some(&before)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] removal with the pre-change tag: {}", r.text());
        assert!(fx.stored(&o).contains_key("$policy"), "[{n}] the policy remains");

        let current = fx.tag(&fx.alice, &o).await;
        let r = fx.put(&fx.alice, &o, r#"{"$policy":null}"#, Some(&current)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text());
        assert!(!fx.stored(&o).contains_key("$policy"), "[{n}] removed");
        assert_ne!(fx.tag(&fx.alice, &o).await, current, "[{n}] the removal changes the tag");
    }
}

/// Cell 4. Re-`PUT` of the exact stored `$policy` (no member) leaves the tag unchanged. Guard
/// against a tag that moves on every write; red today only through the setup, so it also pins
/// that the tag covers the policy at all (a different policy moves it).
async fn adr0148_c4_an_identical_policy_rewrite_leaves_the_tag_unchanged() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c4");
        fx.must_put(&fx.alice, &o, r#"{"a":"1"}"#).await;
        let bare = fx.tag(&fx.alice, &o).await;
        let body = format!(r#"{{"$policy":{PUBLIC_READ}}}"#);
        fx.must_put(&fx.alice, &o, &body).await;
        let t1 = fx.tag(&fx.alice, &o).await;
        assert_ne!(t1, bare, "[{n}] control: the first `$policy` write moved the tag");
        fx.must_put(&fx.alice, &o, &body).await;
        assert_eq!(fx.tag(&fx.alice, &o).await, t1, "[{n}] ADR-0148 D4: an identical rewrite leaves the tag unchanged");
    }
}

// ---- cell 6: the D9 bit --------------------------------------------------------------------

/// Cell 6. bob (a reader, not a manager) sees the tag change on a `$policy` write while his body
/// does not, and his `?meta=policy` stays `404`.
async fn adr0148_c6_a_reader_sees_the_tag_change_and_nothing_else() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c6");
        let named = r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","$policy":{named}}}"#)).await;
        let g0 = fx.get(&fx.bob, &o).await;
        assert_eq!(g0.status, StatusCode::OK, "[{n}] bob reads");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ}}}"#)).await;
        let g1 = fx.get(&fx.bob, &o).await;
        assert_eq!(g1.body, g0.body, "[{n}] bob's body does not change");
        assert_ne!(g1.etag(), g0.etag(), "[{n}] ADR-0148 D9: bob's tag changes");
        let m = fx.call("GET", &format!("/act/{o}?meta=policy"), &fx.bob, None, b"", &[]).await;
        assert_eq!(m.status, StatusCode::NOT_FOUND, "[{n}] bob's ?meta=policy is still not found: {}", m.text());
    }
}

// ---- cell 7: non-disclosure ----------------------------------------------------------------

fn readable_of(r: &Resp) -> Attrs {
    serde_json::from_slice(&r.body).unwrap_or_else(|e| panic!("GET body is not a JSON map ({e}): {}", r.text()))
}

/// Cell 7(a). The served tag equals neither sha256(JCS(readable)) nor the same over readable
/// plus `$owner` and `$policy`: the key stops offline guessing.
async fn adr0148_c7a_the_tag_is_not_a_plain_hash_of_anything_a_reader_can_compute() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c7a");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ}}}"#)).await;
        let g = fx.get(&fx.bob, &o).await;
        let tag = g.etag();
        let readable = readable_of(&g);
        assert_eq!(tag.len(), 66, "[{n}] the tag keeps its format: quoted, 64 hex digits: {tag}");
        assert_ne!(
            tag,
            quoted_sha(&crate::canonical_json::canonical_json_map(&readable)),
            "[{n}] not sha256(JCS(readable))"
        );
        let stored = fx.stored(&o);
        // `$owner` and `$policy` as stored, and `$policy` as the parsed object.
        let mut with = readable.clone();
        with.insert("$owner".into(), stored["$owner"].clone());
        with.insert("$policy".into(), stored["$policy"].clone());
        assert_ne!(
            tag,
            quoted_sha(&crate::canonical_json::canonical_json_map(&with)),
            "[{n}] not sha256(JCS(readable + stored $owner/$policy))"
        );
        if let Some(parsed) = stored["$policy"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
            with.insert("$policy".into(), parsed);
            assert_ne!(
                tag,
                quoted_sha(&crate::canonical_json::canonical_json_map(&with)),
                "[{n}] not sha256(JCS(readable + parsed $policy))"
            );
        }
    }
}

/// Cell 7(b). Two paths with identical members, owner and policy have different tags.
async fn adr0148_c7b_the_tag_is_bound_to_the_path() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (x, y) = (fx.p("c7b-x"), fx.p("c7b-y"));
        for o in [&x, &y] {
            fx.must_put(&fx.alice, o, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ}}}"#)).await;
        }
        let (rx, ry) = (fx.get(&fx.bob, &x).await, fx.get(&fx.bob, &y).await);
        assert_eq!(rx.body, ry.body, "[{n}] control: identical readable members");
        assert_ne!(rx.etag(), ry.etag(), "[{n}] ADR-0148 D2: equal state at two paths has two tags");
    }
}

/// Cell 7(c). Two executors over one store (the server's, then a worker's loading the same key)
/// serve the same tag for the same state. The tag is first required to be the keyed form, so
/// this fails today for the same reason as 7(a) and guards agreement after the change. The cross-node
/// check on PostgreSQL is `scripts/postgres-test.sh` Phase T.
async fn adr0148_c7c_the_server_and_a_worker_key_serve_one_tag() {
    use crate::coordinator::InProcessCoordinator;
    use crate::wasm_exec::StoreRole;
    for b in backends() {
        let n = b.name;
        let server = Fx::on(b.store.clone(), false);
        let o = server.p("c7c");
        server.must_put(&server.alice, &o, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ}}}"#)).await;
        let t_server = server.get(&server.bob, &o).await.etag();
        assert_ne!(
            t_server,
            quoted_sha(&crate::canonical_json::canonical_json_map(&readable_of(&server.get(&server.bob, &o).await))),
            "[{n}] the tag must be the keyed form before agreement means anything"
        );
        let coordinator: Arc<dyn crate::coordinator::Coordinator> =
            Arc::new(InProcessCoordinator::new(b.store.clone()).expect("coordinator"));
        let key = crate::page_token::worker_key(b.store.as_ref()).expect("the worker loads the server's key");
        let worker_exec = WasmtimeExecutor::with_backends_and_cache(
            b.store.clone(),
            coordinator,
            Arc::new(crate::quota::Quotas::from_env()),
            StoreRole::Worker,
            None,
            key,
            crate::identity::IdentityConfig::for_worker(b.store.as_ref()).expect("identity config"),
            crate::wasi_limits::WasiLimits::default(),
            crate::wasm_exec::component_charge::default_bound(),
        )
        .expect("worker executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(worker_exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        let worker =
            Fx { st: Arc::new(st), root: server.root.clone(), alice: server.alice.clone(), bob: server.bob.clone() };
        assert_eq!(worker.get(&worker.bob, &o).await.etag(), t_server, "[{n}] the worker's key derives the same tag");
        // A conditional write through the worker accepts the server's tag.
        let r = worker.put(&worker.alice, &o, r#"{"a":"2"}"#, Some(&t_server)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text());
    }
}

// ---- cell 8: own policy only ---------------------------------------------------------------

/// Cell 8 (inheritance on). An anchor's `$policy` write changes the anchor's tag and not a
/// governed descendant's (ADR-0148 D3).
async fn adr0148_c8_an_anchors_policy_write_changes_its_tag_and_not_a_descendants() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let anchor = fx.p("anchor");
        let child = fx.p("anchor/child");
        let anchor_policy = |extra: &str| {
            format!(r#"{{"$policy":{{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]{extra}}}}}"#)
        };
        fx.must_put(&fx.alice, &anchor, &anchor_policy("")).await;
        fx.must_put(&fx.alice, &child, r#"{"a":"1"}"#).await;
        let (ta, tc) = (fx.tag(&fx.alice, &anchor).await, fx.tag(&fx.alice, &child).await);
        let r = fx
            .put(
                &fx.alice,
                &anchor,
                r#"{"$policy":{"inherit":true,"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}"#,
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text());
        assert_ne!(fx.tag(&fx.alice, &anchor).await, ta, "[{n}] the anchor's tag changes with its own policy");
        assert_eq!(fx.tag(&fx.alice, &child).await, tc, "[{n}] ADR-0148 D3: the descendant's tag does not");
    }
}

// ---- cell 9: binary ------------------------------------------------------------------------

/// Cell 9(a). A binary tag is not the content hash; a `304` repeats it.
async fn adr0148_c9a_a_binary_tag_is_not_the_content_hash() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c9a");
        assert_eq!(fx.put_bin(&fx.alice, &o, "image/png", PNG, None).await.status, StatusCode::CREATED, "[{n}]");
        let g = fx.get(&fx.alice, &o).await;
        assert_eq!(g.body, PNG, "[{n}] control: the bytes");
        let tag = g.etag();
        assert_ne!(tag, quoted_sha(PNG), "[{n}] ADR-0148 D5: the binary tag is no longer the content hash");
        let c = fx.call("GET", &format!("/act/{o}"), &fx.alice, None, b"", &[("if-none-match", &tag)]).await;
        assert_eq!(c.status, StatusCode::NOT_MODIFIED, "[{n}]");
        assert_eq!(c.etag(), tag, "[{n}] the 304 repeats the tag");
    }
}

/// ADR-0148 D1: a JSON member written onto a binary object is part of the
/// binary tag, so a stale-tag member `PUT` is `412` and writes nothing.
async fn adr0148_c9d_a_member_write_on_a_binary_object_stales_the_tag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c9d");
        assert_eq!(fx.put_bin(&fx.alice, &o, "image/png", PNG, None).await.status, StatusCode::CREATED, "[{n}]");
        let t0 = fx.tag(&fx.alice, &o).await;
        let r = fx.put(&fx.alice, &o, r#"{"note":"a"}"#, None).await;
        assert!(r.status.is_success(), "[{n}] setup: a JSON member PUT on a binary object: {} {}", r.status, r.text());
        assert_eq!(fx.get(&fx.alice, &o).await.body, PNG, "[{n}] the bytes survive the member write");
        let t1 = fx.tag(&fx.alice, &o).await;
        assert_ne!(t1, t0, "[{n}] the member write moves the binary tag");
        let r = fx.put(&fx.alice, &o, r#"{"note":"b"}"#, Some(&t0)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] member PUT with the pre-change tag: {}", r.text());
        assert_eq!(fx.stored(&o).get("note"), Some(&json!("a")), "[{n}] note stays \"a\"");
    }
}

/// Cell 9(b). A JSON `$policy` PUT on a binary object changes its tag; a binary PUT and a DELETE
/// with the pre-policy tag are `412`; with the current tag they succeed. (If a host refuses the
/// JSON `$policy` write on a binary object, the setup assert names it and the cell moves to
/// reassignment, as in cell 5.)
async fn adr0148_c9b_a_policy_write_on_a_binary_object_stales_the_tag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c9b");
        assert_eq!(fx.put_bin(&fx.alice, &o, "image/png", PNG, None).await.status, StatusCode::CREATED, "[{n}]");
        let t0 = fx.tag(&fx.alice, &o).await;
        let r = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ}}}"#), None).await;
        assert!(r.status.is_success(), "[{n}] setup: a JSON $policy PUT on a binary object: {} {}", r.status, r.text());
        let g = fx.get(&fx.alice, &o).await;
        assert_eq!(g.body, PNG, "[{n}] the bytes survive the policy write");
        assert_ne!(g.etag(), t0, "[{n}] ADR-0148 D5: the policy write moves the binary tag");
        let r = fx.put_bin(&fx.alice, &o, "image/png", b"new-bytes", Some(&t0)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] binary PUT with the pre-policy tag: {}", r.text());
        assert_eq!(fx.get(&fx.alice, &o).await.body, PNG, "[{n}] nothing written");
        let r = fx.delete(&fx.alice, &o, Some(&t0)).await;
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] DELETE with the pre-policy tag: {}", r.text());
        let cur = fx.tag(&fx.alice, &o).await;
        let r = fx.put_bin(&fx.alice, &o, "image/png", b"new-bytes", Some(&cur)).await;
        assert!(r.status.is_success(), "[{n}] binary PUT with the current tag: {} {}", r.status, r.text());
        let cur = fx.tag(&fx.alice, &o).await;
        assert_eq!(
            fx.delete(&fx.alice, &o, Some(&cur)).await.status,
            StatusCode::NO_CONTENT,
            "[{n}] DELETE with the current tag"
        );
    }
}

/// Cell 9(c). The same bytes under another content type have another tag.
async fn adr0148_c9c_the_content_type_is_in_the_binary_tag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("c9c");
        assert_eq!(fx.put_bin(&fx.alice, &o, "image/png", PNG, None).await.status, StatusCode::CREATED, "[{n}]");
        let png = fx.tag(&fx.alice, &o).await;
        let r = fx.put_bin(&fx.alice, &o, "image/jpeg", PNG, None).await;
        assert!(r.status.is_success(), "[{n}] {}", r.text());
        assert_ne!(fx.tag(&fx.alice, &o).await, png, "[{n}] ADR-0148 D5: `$blob-type` is in the basis");
    }
}

// ---- cell 10: GET and write agree ----------------------------------------------------------

/// Cell 10. For a JSON and a binary object that store `$owner` and `$policy`, the tag `GET` serves
/// satisfies `If-Match` on `PUT` and `DELETE` and refuses `If-None-Match` on `PUT` with `412`.
/// The last step (a `$policy` write stales the served tag) is what makes it red today.
async fn adr0148_c10_the_tag_get_serves_is_the_tag_writes_compare() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        for kind in ["json", "binary"] {
            let o = fx.p(&format!("c10-{kind}"));
            let write = |body: &'static str, tag: Option<String>| {
                let (fx, o) = (&fx, o.clone());
                async move {
                    if kind == "json" {
                        fx.put(&fx.alice, &o, body, tag.as_deref()).await
                    } else {
                        fx.put_bin(&fx.alice, &o, "image/png", body.as_bytes(), tag.as_deref()).await
                    }
                }
            };
            if kind == "json" {
                fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","$policy":{PUBLIC_READ_WRITE}}}"#)).await;
            } else {
                assert_eq!(fx.put_bin(&fx.alice, &o, "image/png", PNG, None).await.status, StatusCode::CREATED);
                fx.must_put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ_WRITE}}}"#)).await;
            }
            assert!(
                fx.stored(&o).contains_key("$owner") && fx.stored(&o).contains_key("$policy"),
                "[{n}] {kind}: setup stores both"
            );
            let t = fx.tag(&fx.alice, &o).await;
            let r = fx
                .call(
                    "PUT",
                    &format!("/act/{o}"),
                    &fx.alice,
                    Some("application/json"),
                    br#"{"a":"x"}"#,
                    &[("if-none-match", &t)],
                )
                .await;
            assert_eq!(
                r.status,
                StatusCode::PRECONDITION_FAILED,
                "[{n}] {kind}: If-None-Match with the served tag: {}",
                r.text()
            );
            let r = write(if kind == "json" { r#"{"a":"2"}"# } else { "next-bytes" }, Some(t.clone())).await;
            assert!(
                r.status.is_success(),
                "[{n}] {kind}: If-Match with the served tag on PUT: {} {}",
                r.status,
                r.text()
            );
            let t2 = fx.tag(&fx.alice, &o).await;
            // A policy write stales the tag the next GET served.
            fx.must_put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ}}}"#)).await;
            let r = fx.delete(&fx.alice, &o, Some(&t2)).await;
            assert_eq!(
                r.status,
                StatusCode::PRECONDITION_FAILED,
                "[{n}] {kind}: ADR-0148: a stale tag refuses DELETE: {}",
                r.text()
            );
            let t3 = fx.tag(&fx.alice, &o).await;
            assert_eq!(
                fx.delete(&fx.alice, &o, Some(&t3)).await.status,
                StatusCode::NO_CONTENT,
                "[{n}] {kind}: DELETE with the served tag"
            );
        }
    }
}

// ---- negative: authority is decided before the precondition ---------------------------------

/// ADR-0148 §Threat model. A caller who may not write gets `403`, never a `412` that would show
/// whether a tag matched, on the state the new tag now covers (a policy it cannot see).
async fn adr0148_neg_a_non_writer_gets_403_not_412_with_a_stale_or_a_current_tag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("neg");
        let named = r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"a":"1","$policy":{named}}}"#)).await;
        let stale = fx.tag(&fx.bob, &o).await;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"$policy":{PUBLIC_READ}}}"#)).await;
        let current = fx.tag(&fx.bob, &o).await;
        assert_ne!(current, stale, "[{n}] control: bob's tag moved");
        for (what, tag) in [("stale", &stale), ("current", &current)] {
            let r = fx.put(&fx.bob, &o, r#"{"a":"x"}"#, Some(tag)).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {what} tag, member PUT: {}", r.text());
            let r = fx.put(&fx.bob, &o, r#"{"$policy":null}"#, Some(tag)).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {what} tag, $policy removal: {}", r.text());
            let r = fx.delete(&fx.bob, &o, Some(tag)).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {what} tag, DELETE: {}", r.text());
        }
        assert!(fx.stored(&o).contains_key("$policy"), "[{n}] nothing changed");
    }
}

#[test]
fn adr0148_policy_etag_change_stale_and_reader_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        adr0148_c1_a_policy_write_changes_the_tag_and_not_the_body,
        adr0148_c2_a_stale_tag_is_refused_and_nothing_is_written,
        adr0148_c3_a_policy_removal_changes_the_tag_and_a_stale_removal_is_refused,
        adr0148_c4_an_identical_policy_rewrite_leaves_the_tag_unchanged,
        adr0148_c6_a_reader_sees_the_tag_change_and_nothing_else,
    );
}

#[test]
fn adr0148_etag_opacity_path_binding_worker_and_anchor_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        adr0148_c7a_the_tag_is_not_a_plain_hash_of_anything_a_reader_can_compute,
        adr0148_c7b_the_tag_is_bound_to_the_path,
        adr0148_c7c_the_server_and_a_worker_key_serve_one_tag,
        adr0148_c8_an_anchors_policy_write_changes_its_tag_and_not_a_descendants,
    );
}

#[test]
fn adr0148_binary_etag_comparison_and_non_writer_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        adr0148_c9a_a_binary_tag_is_not_the_content_hash,
        adr0148_c9d_a_member_write_on_a_binary_object_stales_the_tag,
        adr0148_c9b_a_policy_write_on_a_binary_object_stales_the_tag,
        adr0148_c9c_the_content_type_is_in_the_binary_tag,
        adr0148_c10_the_tag_get_serves_is_the_tag_writes_compare,
        adr0148_neg_a_non_writer_gets_403_not_412_with_a_stale_or_a_current_tag,
    );
}
