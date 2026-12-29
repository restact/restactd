//! A principal the `write` policy admits and the `read` policy does not (a drop box:
//! `read: [owner]`, `write: [public]`), and the one authority that is never a `write` grant:
//! setting `$policy` (the `manage` action, held by the object's owner alone).
//!
//! Spec: the core draft's `$policy` row and "Refusing a caller who may not read".
//!
//! Part 1: a write carrying `$policy` is admitted only from the object's owner (an ownerless
//! object is owned by `anonymous`; a governed descendant takes the anchor's owner), and
//! `?meta=policy` answers only whoever may set `$policy`.
//! Part 2: a caller who may not read the object is never sent its `ETag`; its `If-Match` fails
//! `412` whatever it carries (`*` included); an `If-None-Match` tag list never matches;
//! `If-None-Match: *` tests existence.
//!
//! Every negative case has a positive control on the same path (the owner, or a reader), so a
//! host that refuses everything cannot pass. Every behaviour test loops
//! `grants_tests::backends()` (Mem, Fs, and PostgreSQL under `--features postgres`). Process
//! isolation is exercised black-box in `scripts/accessor-test.sh`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{Attrs, Store};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

/// bob may write and not read; carol is a reader and may not write.
const DROP_BOX: &str = r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#;
/// Everyone reads and writes the members, only the owner deletes.
const OPEN: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#;
/// The policy a non-owner tries to install: it would admit itself to read and delete.
const GRAB: &str = r#"{"read":["public"],"write":["public"],"delete":["public"]}"#;

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn etag(&self) -> Option<String> {
        self.headers.get(header::ETAG).map(|v| v.to_str().unwrap().to_string())
    }
}

struct Fx {
    st: Arc<AppState>,
    root: String,
    alice: String,
    bob: String,
    carol: String,
}

impl Fx {
    fn on(store: Arc<dyn Store>, inherit: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        let root: String = uniq("wnr").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st: Arc::new(st), root, alice: token("alice"), bob: token("bob"), carol: token("carol") }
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
        body: &str,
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
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    async fn get(&self, who: &str, path: &str) -> Resp {
        self.call("GET", &format!("/act/{path}"), who, None, "", &[]).await
    }
    async fn meta(&self, who: &str, path: &str, raw: bool) -> Resp {
        let q = if raw { "?meta=policy&raw=1" } else { "?meta=policy" };
        self.call("GET", &format!("/act/{path}{q}"), who, None, "", &[]).await
    }
    async fn put(&self, who: &str, path: &str, body: &str, hdrs: &[(&str, &str)]) -> Resp {
        self.call("PUT", &format!("/act/{path}"), who, Some("application/json"), body, hdrs).await
    }
    async fn delete(&self, who: &str, path: &str, hdrs: &[(&str, &str)]) -> Resp {
        self.call("DELETE", &format!("/act/{path}"), who, None, "", hdrs).await
    }
    async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body, &[]).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }
    /// alice creates `path` holding `{"k":"v"}` under `policy`.
    async fn seed(&self, path: &str, policy: &str) {
        self.must_put(&self.alice, path, &format!(r#"{{"k":"v","$policy":{policy}}}"#)).await;
    }
    fn stored(&self, path: &str) -> Attrs {
        self.st.store.get_attrs(path).expect("store read")
    }
}

/// The stored attributes, for "nothing of the write was stored".
fn snapshot(fx: &Fx, path: &str) -> String {
    format!("{:?}", fx.stored(path))
}

fn quoted(tag: &str) -> String {
    if tag.starts_with('"') || tag.starts_with("W/") {
        tag.to_string()
    } else {
        format!("\"{tag}\"")
    }
}

// ---- part 1: `$policy` is the owner's alone -----------------------------------------------

/// A non-owner whose `write` grant admits it may still not set `$policy`: `403` to a caller who
/// can read the object, and nothing of the write (the member beside it included) is stored. The
/// owner's identical write lands, and bob's write of an ordinary member lands.
async fn wnr_a_non_owner_writer_who_may_read_cannot_set_policy_403() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("readable");
        fx.seed(&o, OPEN).await;
        assert_eq!(fx.get(&fx.bob, &o).await.status, StatusCode::OK, "[{n}] control: bob reads it");
        let ok = fx.put(&fx.bob, &o, r#"{"k":"bob"}"#, &[]).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] control: bob's ordinary write lands: {}", ok.body);
        let before = snapshot(&fx, &o);
        for body in [format!(r#"{{"$policy":{GRAB}}}"#), format!(r#"{{"k":"x","$policy":{GRAB}}}"#)] {
            let r = fx.put(&fx.bob, &o, &body, &[]).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {body}: {}", r.body);
        }
        assert_eq!(snapshot(&fx, &o), before, "[{n}] nothing of the refused writes was stored");
        let own = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{GRAB}}}"#), &[]).await;
        assert_eq!(
            own.status,
            StatusCode::NO_CONTENT,
            "[{n}] control: the owner's identical write lands: {}",
            own.body
        );
        assert_ne!(snapshot(&fx, &o), before, "[{n}] control: and it was stored");
    }
}

/// The drop box: bob may write it and may not read it, so his `$policy` write gets the answer for
/// an absent object (`404`), and the object keeps its policy. Without this refusal bob admits
/// himself to `read` and `delete`.
async fn wnr_a_non_owner_writer_who_may_not_read_cannot_set_policy_404() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("dropbox");
        fx.seed(&o, DROP_BOX).await;
        assert_eq!(fx.get(&fx.bob, &o).await.status, StatusCode::NOT_FOUND, "[{n}] control: bob cannot read it");
        let ok = fx.put(&fx.bob, &o, r#"{"k":"bob"}"#, &[]).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] control: bob's ordinary write lands: {}", ok.body);
        let before = snapshot(&fx, &o);
        for body in [
            format!(r#"{{"$policy":{GRAB}}}"#),
            format!(r#"{{"k":"x","$policy":{GRAB}}}"#),
            r#"{"$policy":null}"#.to_string(),
        ] {
            let r = fx.put(&fx.bob, &o, &body, &[]).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {body}: {}", r.body);
        }
        assert_eq!(snapshot(&fx, &o), before, "[{n}] nothing of the refused writes was stored");
        assert_eq!(fx.get(&fx.bob, &o).await.status, StatusCode::NOT_FOUND, "[{n}] bob still cannot read it");
        let own = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{GRAB}}}"#), &[]).await;
        assert_eq!(own.status, StatusCode::NO_CONTENT, "[{n}] control: the owner's write lands: {}", own.body);
        assert_eq!(fx.get(&fx.bob, &o).await.status, StatusCode::OK, "[{n}] control: and bob now reads it");
    }
}

/// The owner needs no `write` grant for `$policy`, while every other member of the same write
/// still needs one: alice, left out of her own `write` list, changes the policy alone, and a write
/// that also carries a member she may not write stores neither.
async fn wnr_the_owner_needs_no_write_grant_for_policy_but_does_for_other_members() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("bobwrites");
        fx.seed(&o, r#"{"read":["public"],"write":["sub:bob"],"delete":["owner"]}"#).await;
        let alone = fx
            .put(&fx.alice, &o, r#"{"$policy":{"read":["public"],"write":["sub:bob"],"delete":["sub:bob"]}}"#, &[])
            .await;
        assert_eq!(alone.status, StatusCode::NO_CONTENT, "[{n}] the owner's $policy-only write lands: {}", alone.body);
        let before = snapshot(&fx, &o);
        let mixed = fx.put(&fx.alice, &o, &format!(r#"{{"k":"alice","$policy":{OPEN}}}"#), &[]).await;
        assert_eq!(mixed.status, StatusCode::FORBIDDEN, "[{n}] the member beside it needs write: {}", mixed.body);
        assert_eq!(snapshot(&fx, &o), before, "[{n}] neither the member nor the policy was stored");
        let own_member = fx.put(&fx.alice, &o, r#"{"k":"alice"}"#, &[]).await;
        assert_eq!(
            own_member.status,
            StatusCode::FORBIDDEN,
            "[{n}] control: alice has no write grant for k: {}",
            own_member.body
        );
        let bob = fx.put(&fx.bob, &o, r#"{"k":"bob"}"#, &[]).await;
        assert_eq!(bob.status, StatusCode::NO_CONTENT, "[{n}] control: bob's write grant covers k: {}", bob.body);
    }
}

/// An object with no recorded owner is owned by `anonymous` for this: no `write` grant admits a
/// caller to set its `$policy`. Control: bob's ordinary write lands, and a reader gets `403`.
async fn wnr_an_ownerless_object_is_owned_by_anonymous_so_no_write_grant_admits_policy() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        for (name, policy, want) in
            [("ownerless-open", OPEN, StatusCode::FORBIDDEN), ("ownerless-drop", DROP_BOX, StatusCode::NOT_FOUND)]
        {
            let o = fx.p(name);
            let mut attrs = Attrs::new();
            attrs.insert("k".to_string(), Value::from("v"));
            attrs.insert("$policy".to_string(), Value::from(policy.to_string()));
            fx.st.store.put_attrs(&o, &attrs).expect("seed an ownerless object");
            assert!(!fx.stored(&o).contains_key("$owner"), "[{n}] vacuity: no owner is recorded");
            let ok = fx.put(&fx.bob, &o, r#"{"k":"bob"}"#, &[]).await;
            assert_eq!(
                ok.status,
                StatusCode::NO_CONTENT,
                "[{n}] {name}: control: bob's ordinary write lands: {}",
                ok.body
            );
            let before = snapshot(&fx, &o);
            let r = fx.put(&fx.bob, &o, &format!(r#"{{"$policy":{GRAB}}}"#), &[]).await;
            assert_eq!(r.status, want, "[{n}] {name}: {}", r.body);
            assert_eq!(snapshot(&fx, &o), before, "[{n}] {name}: nothing was stored");
        }
    }
}

/// A governed descendant's `$policy` takes the anchor's owner: bob owns the descendant he created
/// under a `write: [public]` anchor and may not set its `$policy`; the anchor's owner may.
/// Regression pin: green on a host that already takes the anchor's owner.
async fn wnr_a_governed_descendants_policy_takes_the_anchors_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let anchor = fx.p("anchor");
        fx.must_put(
            &fx.alice,
            &anchor,
            r#"{"$policy":{"inherit":true,"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        let d = format!("{anchor}/d");
        fx.must_put(&fx.bob, &d, r#"{"k":"v"}"#).await;
        let ok = fx.put(&fx.bob, &d, r#"{"k":"bob"}"#, &[]).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] control: bob's ordinary write lands: {}", ok.body);
        let before = snapshot(&fx, &d);
        let r = fx.put(&fx.bob, &d, &format!(r#"{{"$policy":{GRAB}}}"#), &[]).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {}", r.body);
        assert_eq!(snapshot(&fx, &d), before, "[{n}] nothing was stored");
        let own = fx
            .put(&fx.alice, &d, r#"{"$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#, &[])
            .await;
        assert_eq!(own.status, StatusCode::NO_CONTENT, "[{n}] control: the anchor's owner may: {}", own.body);
    }
}

/// Under a marked anchor the readback follows the set: the anchor's owner reads a descendant's
/// policy and the descendant's own owner does not, whether or not the descendant stores a
/// `$policy` of its own.
async fn wnr_a_governed_descendants_policy_reads_back_to_the_anchors_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let anchor = fx.p("anchor");
        fx.must_put(
            &fx.alice,
            &anchor,
            r#"{"$policy":{"inherit":true,"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        let d = format!("{anchor}/d");
        fx.must_put(&fx.bob, &d, r#"{"k":"v"}"#).await;
        for stage in ["inherited", "own policy"] {
            if stage == "own policy" {
                let set = fx
                    .put(&fx.alice, &d, r#"{"$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#, &[])
                    .await;
                assert_eq!(set.status, StatusCode::NO_CONTENT, "[{n}] setup: the anchor's owner sets it: {}", set.body);
            }
            for raw in [false, true] {
                let a = fx.meta(&fx.alice, &d, raw).await;
                assert_eq!(
                    a.status,
                    StatusCode::OK,
                    "[{n}] {stage} raw={raw}: the anchor's owner reads it: {}",
                    a.body
                );
                let r = fx.meta(&fx.bob, &d, raw).await;
                assert_eq!(
                    r.status,
                    StatusCode::NOT_FOUND,
                    "[{n}] {stage} raw={raw}: the child's owner does not: {}",
                    r.body
                );
            }
        }
    }
}

/// A write-only grantee of an ungoverned, unmarked object writes its members: write authority
/// never depends on read authority, and the refusal path built for non-readers does not fire.
async fn wnr_a_write_only_grantee_of_an_ungoverned_object_writes_members() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let path = fx.p("box");
        fx.seed(&path, DROP_BOX).await;
        let r = fx.put(&fx.bob, &path, r#"{"note":"hi"}"#, &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] a write-only grantee writes a member: {}", r.body);
        assert_eq!(fx.stored(&path).get("note"), Some(&json!("hi")), "[{n}] the member landed");
        let r = fx.get(&fx.bob, &path).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] vacuity: bob still cannot read it");
    }
}

/// A write-only grantee who does not own a hidden, self-marked object may write its members (write
/// authority never depends on read authority) and still may not set `$policy`.
async fn wnr_a_write_only_grantee_of_a_marked_object_writes_members_but_not_policy() {
    const MARKED_BOX: &str = r#"{"inherit":true,"read":["owner"],"write":["public"],"delete":["owner"]}"#;
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let path = fx.p("mbox");
        fx.seed(&path, MARKED_BOX).await;
        let r = fx.put(&fx.bob, &path, r#"{"note":"hi"}"#, &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] member write: {}", r.body);
        assert_eq!(fx.stored(&path).get("note"), Some(&json!("hi")), "[{n}] the member landed");
        let r = fx.put(&fx.bob, &path, &format!(r#"{{"$policy":{GRAB}}}"#), &[]).await;
        assert!(
            matches!(r.status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
            "[{n}] $policy stays refused: {} {}",
            r.status,
            r.body
        );
        let r = fx.put(&fx.alice, &path, &format!(r#"{{"$policy":{MARKED_BOX}}}"#), &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] control: the owner sets it: {}", r.body);
    }
}

/// A nested marked anchor's `$policy` is managed by the anchor above it alone: the outer owner
/// (alice) sets and reads it back, effective and `raw=1`; its own owner (bob, who created it) and a
/// third party do neither. An object alice owns under her own anchor, marked, stays hers to set and read.
async fn wnr_a_nested_marked_anchor_is_managed_by_the_anchor_above_it() {
    const MARKED: &str = r#"{"inherit":true,"read":["public"],"write":["public"],"delete":["owner"]}"#;
    const MARKED_OWNER_WRITES: &str = r#"{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}"#;
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let outer = fx.p("outer");
        fx.must_put(&fx.alice, &outer, &format!(r#"{{"$policy":{MARKED}}}"#)).await;
        let bobs = format!("{outer}/bobs");
        fx.must_put(&fx.bob, &bobs, r#"{"k":"v"}"#).await;
        let mark = fx.put(&fx.alice, &bobs, &format!(r#"{{"$policy":{MARKED}}}"#), &[]).await;
        assert_eq!(
            mark.status,
            StatusCode::NO_CONTENT,
            "[{n}] setup: the anchor's owner marks the child: {}",
            mark.body
        );
        for raw in [false, true] {
            let read = fx.meta(&fx.alice, &bobs, raw).await;
            assert_eq!(read.status, StatusCode::OK, "[{n}] raw={raw}: the outer owner reads it back: {}", read.body);
        }
        let set = fx.put(&fx.alice, &bobs, &format!(r#"{{"$policy":{MARKED_OWNER_WRITES}}}"#), &[]).await;
        assert_eq!(set.status, StatusCode::NO_CONTENT, "[{n}] the outer owner sets it: {}", set.body);
        let before = fx.stored(&bobs);
        for (who, label) in [(&fx.bob, "the nested owner"), (&fx.carol, "a third party")] {
            let set = fx.put(who, &bobs, &format!(r#"{{"$policy":{GRAB}}}"#), &[]).await;
            assert_eq!(set.status, StatusCode::FORBIDDEN, "[{n}] {label} may not set it: {}", set.body);
            for raw in [false, true] {
                let read = fx.meta(who, &bobs, raw).await;
                assert_eq!(
                    read.status,
                    StatusCode::NOT_FOUND,
                    "[{n}] raw={raw}: {label} may not read it back: {}",
                    read.body
                );
            }
        }
        assert_eq!(fx.stored(&bobs), before, "[{n}] the refused writes stored nothing");
        let hers = format!("{outer}/hers");
        fx.must_put(&fx.alice, &hers, &format!(r#"{{"k":"v","$policy":{MARKED}}}"#)).await;
        let set = fx.put(&fx.alice, &hers, &format!(r#"{{"$policy":{MARKED}}}"#), &[]).await;
        assert_eq!(set.status, StatusCode::NO_CONTENT, "[{n}] control: the owner of both sets it: {}", set.body);
        let read = fx.meta(&fx.alice, &hers, false).await;
        assert_eq!(read.status, StatusCode::OK, "[{n}] control: and reads it: {}", read.body);
    }
}

/// An object created before auth was configured is owned by `anonymous`; with auth on, an
/// anonymous caller may not set its `$policy`, so it may not read it back either.
async fn wnr_an_anonymous_caller_never_reads_a_policy_back_when_auth_is_on() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("anon-owned");
        let mut attrs = Attrs::new();
        attrs.insert("k".to_string(), json!("v"));
        attrs.insert("$policy".to_string(), json!(OPEN));
        attrs.insert("$owner".to_string(), json!("anonymous"));
        fx.st.store.put_attrs(&o, &attrs).expect("seed");
        let req =
            Request::builder().method("GET").uri(format!("/act/{o}?meta=policy")).body(Body::empty()).expect("request");
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "[{n}] anonymous");
        let own = fx.p("alice-owned");
        fx.seed(&own, OPEN).await;
        let c = fx.meta(&fx.alice, &own, false).await;
        assert_eq!(c.status, StatusCode::OK, "[{n}] control: an owner reads its own: {}", c.body);
    }
}

/// `?meta=policy` and `?meta=policy&raw=1` answer only whoever may set `$policy`; every other
/// caller, a writer and a reader included, gets `404`.
async fn wnr_meta_policy_answers_only_the_owner() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        for (name, policy) in
            [("meta-open", r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#), ("meta-drop", DROP_BOX)]
        {
            let o = fx.p(name);
            fx.seed(&o, policy).await;
            for raw in [false, true] {
                let a = fx.meta(&fx.alice, &o, raw).await;
                assert_eq!(a.status, StatusCode::OK, "[{n}] {name} raw={raw}: control: the owner reads it: {}", a.body);
                assert!(
                    a.body.contains(if raw { "read" } else { "alice" }),
                    "[{n}] {name} raw={raw}: control: the owner sees the read-back: {}",
                    a.body
                );
                for (who, label) in [(&fx.bob, "bob (writer)"), (&fx.carol, "carol")] {
                    let r = fx.meta(who, &o, raw).await;
                    assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {name} raw={raw}: {label}: {}", r.body);
                }
            }
        }
        let free = fx.p("meta-free");
        let at_free = fx.meta(&fx.bob, &free, false).await;
        let at_hidden = fx.meta(&fx.bob, &fx.p("meta-drop"), false).await;
        assert_eq!(
            (at_free.status, at_free.body.replace(&free, "")),
            (at_hidden.status, at_hidden.body.replace(&fx.p("meta-drop"), "")),
            "[{n}] same answer as an absent object"
        );
    }
}

/// A `PUT` without `$policy` never removes the stored policy, and a `$policy`-only `PUT` leaves
/// the other members alone. Regression pin: green on a host that already merges.
async fn wnr_put_semantics_around_policy_are_unchanged() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("keeps");
        fx.seed(&o, DROP_BOX).await;
        let r = fx.put(&fx.alice, &o, r#"{"k":"two"}"#, &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        assert_eq!(
            fx.get(&fx.bob, &o).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] the policy survived a PUT without it"
        );
        let policy = fx.meta(&fx.alice, &o, true).await;
        assert!(policy.body.contains("owner"), "[{n}] the explicit read dimension is still set: {}", policy.body);
        let r = fx.put(&fx.alice, &o, &format!(r#"{{"$policy":{OPEN}}}"#), &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let g = fx.get(&fx.carol, &o).await;
        assert_eq!(
            serde_json::from_str::<Value>(&g.body).expect("json")["k"],
            json!("two"),
            "[{n}] the member survived a $policy-only PUT: {}",
            g.body
        );
    }
}

// ---- part 2: preconditions from a caller who may write but not read -----------------------

/// The drop box answers bob no `ETag` on any response, and a `GET` of it is the absent answer.
/// Control: alice and a reader of an open object get one. Regression pin: green on a host that
/// already withholds the tag.
async fn wnr_a_writer_who_may_not_read_is_sent_no_etag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (d, open) = (fx.p("tag-drop"), fx.p("tag-open"));
        fx.seed(&d, r#"{"read":["owner"],"write":["public"],"delete":["public"]}"#).await;
        fx.seed(&open, OPEN).await;
        let a = fx.get(&fx.alice, &d).await;
        assert!(a.etag().is_some(), "[{n}] control: the owner is sent the tag");
        let c = fx.get(&fx.carol, &open).await;
        assert!(c.etag().is_some(), "[{n}] control: a reader is sent the tag");
        let g = fx.get(&fx.bob, &d).await;
        assert_eq!((g.status, g.etag()), (StatusCode::NOT_FOUND, None), "[{n}] GET");
        let w = fx.put(&fx.bob, &d, r#"{"k":"x"}"#, &[]).await;
        assert_eq!(w.status, StatusCode::NO_CONTENT, "[{n}] control: the write is admitted: {}", w.body);
        assert_eq!(w.etag(), None, "[{n}] PUT: {:?}", w.headers);
        let w = fx.put(&fx.bob, &d, r#"{"k":"y"}"#, &[("if-none-match", "\"nope\"")]).await;
        assert_eq!(w.etag(), None, "[{n}] PUT with If-None-Match: {:?}", w.headers);
        let w = fx.put(&fx.bob, &d, r#"{"k":"z"}"#, &[("if-match", "\"nope\"")]).await;
        assert_eq!(
            (w.status, w.etag()),
            (StatusCode::PRECONDITION_FAILED, None),
            "[{n}] a failed If-Match: {:?}",
            w.headers
        );
        let r = fx.delete(&fx.bob, &d, &[("if-match", "\"nope\"")]).await;
        assert_eq!(r.etag(), None, "[{n}] DELETE: {:?}", r.headers);
    }
}

/// bob's `If-Match` fails `412` whatever it carries, the object's real tag and `*` included, and
/// nothing is written: a `412` that depended on the tag would let him test guesses at the content.
/// Controls: the owner's real tag and a readable object's tag succeed.
async fn wnr_if_match_from_a_writer_who_may_not_read_is_always_412() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (d, open) = (fx.p("im-drop"), fx.p("im-open"));
        fx.seed(&d, DROP_BOX).await;
        fx.seed(&open, OPEN).await;
        let real = fx.get(&fx.alice, &d).await.etag().expect("alice reads the tag");
        let real_open = fx.get(&fx.carol, &open).await.etag().expect("carol reads the tag");
        let ok = fx.put(&fx.bob, &open, r#"{"k":"bob"}"#, &[("if-match", &quoted(&real_open))]).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] control: a reader-writer's real tag matches: {}", ok.body);
        let stale = fx.put(&fx.bob, &open, r#"{"k":"bob2"}"#, &[("if-match", &quoted(&real_open))]).await;
        assert_eq!(
            stale.status,
            StatusCode::PRECONDITION_FAILED,
            "[{n}] control: and it is stale after the write: {}",
            stale.body
        );
        let before = snapshot(&fx, &d);
        for want in
            [quoted(&real), "\"deadbeef\"".to_string(), "*".to_string(), format!("\"deadbeef\", {}", quoted(&real))]
        {
            let r = fx.put(&fx.bob, &d, r#"{"k":"guess"}"#, &[("if-match", &want)]).await;
            assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] If-Match {want}: {}", r.body);
        }
        assert_eq!(snapshot(&fx, &d), before, "[{n}] nothing was written");
        let ok = fx.put(&fx.alice, &d, r#"{"k":"alice"}"#, &[("if-match", &quoted(&real))]).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] control: the owner's real tag matches: {}", ok.body);
        let ok = fx.put(&fx.alice, &d, r#"{"k":"alice2"}"#, &[("if-match", "*")]).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "[{n}] control: the owner's * matches: {}", ok.body);
    }
}

/// bob's `If-None-Match` tag list never matches, so the request proceeds even when it lists the
/// object's real tag; `If-None-Match: *` tests existence as for any caller. Controls: a reader's
/// listed real tag stops the write. Regression pin: green on a host that already withholds the tag.
async fn wnr_if_none_match_from_a_writer_who_may_not_read_never_matches_a_tag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (d, open) = (fx.p("inm-drop"), fx.p("inm-open"));
        fx.seed(&d, DROP_BOX).await;
        fx.seed(&open, OPEN).await;
        let real = fx.get(&fx.alice, &d).await.etag().expect("alice reads the tag");
        let real_open = fx.get(&fx.carol, &open).await.etag().expect("carol reads the tag");
        let stop = fx.put(&fx.bob, &open, r#"{"k":"bob"}"#, &[("if-none-match", &quoted(&real_open))]).await;
        assert_eq!(
            stop.status,
            StatusCode::PRECONDITION_FAILED,
            "[{n}] control: a reader's listed real tag stops the write: {}",
            stop.body
        );
        for (i, hdr) in [quoted(&real), format!("\"deadbeef\", {}", quoted(&real))].iter().enumerate() {
            let r = fx.put(&fx.bob, &d, &format!(r#"{{"k":"p{i}"}}"#), &[("if-none-match", hdr)]).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] If-None-Match {hdr} proceeds: {}", r.body);
            assert_eq!(fx.stored(&d).get("k"), Some(&json!(format!("p{i}"))), "[{n}] and the write landed");
        }
        let star = fx.put(&fx.bob, &d, r#"{"k":"s"}"#, &[("if-none-match", "*")]).await;
        assert_eq!(
            star.status,
            StatusCode::PRECONDITION_FAILED,
            "[{n}] If-None-Match: * on an existing object: {}",
            star.body
        );
        let free = fx.put(&fx.bob, &fx.p("inm-free"), r#"{"k":"s"}"#, &[("if-none-match", "*")]).await;
        assert_eq!(free.status, StatusCode::CREATED, "[{n}] control: * on a free path creates: {}", free.body);
    }
}

/// A `DELETE` from a principal who may delete and not read follows the same rules: `If-Match`
/// (any tag, `*` included) is `412` and keeps the object; a listed `If-None-Match` tag does not
/// stop it. Control: the owner's real tag deletes.
async fn wnr_delete_preconditions_from_a_principal_who_may_not_read() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (a, d) = (fx.p("del-a"), fx.p("del-b"));
        let policy = r#"{"read":["owner"],"write":["public"],"delete":["public"]}"#;
        fx.seed(&a, policy).await;
        fx.seed(&d, policy).await;
        let real = fx.get(&fx.alice, &a).await.etag().expect("alice reads the tag");
        for want in [quoted(&real), "\"deadbeef\"".to_string(), "*".to_string()] {
            let r = fx.delete(&fx.bob, &a, &[("if-match", &want)]).await;
            assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "[{n}] If-Match {want}: {}", r.body);
        }
        assert_eq!(fx.get(&fx.alice, &a).await.status, StatusCode::OK, "[{n}] the object is still there");
        let r = fx.delete(&fx.bob, &a, &[("if-none-match", &quoted(&real))]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] a listed If-None-Match tag never matches: {}", r.body);
        assert_eq!(fx.get(&fx.alice, &a).await.status, StatusCode::NOT_FOUND, "[{n}] and the delete happened");
        let real_d = fx.get(&fx.alice, &d).await.etag().expect("alice reads the tag");
        let r = fx.delete(&fx.alice, &d, &[("if-match", &quoted(&real_d))]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] control: the owner's real tag deletes: {}", r.body);
    }
}

#[test]
fn wnr_policy_write_and_governed_descendant_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        wnr_a_non_owner_writer_who_may_read_cannot_set_policy_403,
        wnr_a_non_owner_writer_who_may_not_read_cannot_set_policy_404,
        wnr_the_owner_needs_no_write_grant_for_policy_but_does_for_other_members,
        wnr_an_ownerless_object_is_owned_by_anonymous_so_no_write_grant_admits_policy,
        wnr_a_governed_descendants_policy_takes_the_anchors_owner,
        wnr_a_governed_descendants_policy_reads_back_to_the_anchors_owner,
    );
}

#[test]
fn wnr_write_only_grantee_anonymous_and_meta_policy_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        wnr_a_write_only_grantee_of_an_ungoverned_object_writes_members,
        wnr_a_write_only_grantee_of_a_marked_object_writes_members_but_not_policy,
        wnr_a_nested_marked_anchor_is_managed_by_the_anchor_above_it,
        wnr_an_anonymous_caller_never_reads_a_policy_back_when_auth_is_on,
        wnr_meta_policy_answers_only_the_owner,
        wnr_put_semantics_around_policy_are_unchanged,
    );
}

#[tokio::test]
async fn wnr_etag_and_conditional_preconditions_without_read() {
    crate::tests::test_support::run_async_cases!(
        wnr_a_writer_who_may_not_read_is_sent_no_etag,
        wnr_if_match_from_a_writer_who_may_not_read_is_always_412,
        wnr_if_none_match_from_a_writer_who_may_not_read_never_matches_a_tag,
        wnr_delete_preconditions_from_a_principal_who_may_not_read,
    );
}
