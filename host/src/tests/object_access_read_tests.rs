//! A caller's own access to an object: `GET /act/<obj>?meta=access` (feature `object-access-read`).
//!
//! The facet answers `{"read","write","delete","manage"}` for the request's principal and credential. The
//! central test is agreement with trying: every bit equals whether the matching probe (`GET`, a `PUT` of an
//! undeclared member, `DELETE`, a `PUT` of a `$policy`) is admitted, on a fresh copy of the fixture per probe.
//! Everything is observed over HTTP, so the tests compile against the router alone. Each behaviour test loops
//! `grants_tests::backends()` (Mem, Fs, and PostgreSQL under `--features postgres`). Process isolation is
//! exercised black-box in `scripts/cas-test.sh`.
//!
//! One filter selects the file: `cargo test -p restactd --lib object_access_read`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, call, token, token_with, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const FEATURE: &str = "object-access-read";
const SCOPE_FIELD: &str = "Restact-Write-Scope";
/// The members, in the order [`Resp::bits`] reports them.
const MEMBERS: [&str; 4] = ["read", "write", "delete", "manage"];
const WHO: [&str; 5] = ["alice", "edith", "rita", "sam", "anonymous"];

/// edith edits through an anchor; everyone reads it.
const EDITOR_ANCHOR: &str = r#"{"inherit":true,"read":["public"],"write":["owner","sub:edith"],"delete":["owner"]}"#;
/// A nested anchor that changes who reads and writes below it.
const INNER_ANCHOR: &str =
    r#"{"inherit":true,"read":["owner","sub:rita"],"write":["owner","sub:rita"],"delete":["owner"]}"#;

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<String> {
        self.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
    }
    /// `[read, write, delete, manage]` when the body is the four booleans.
    fn bits(&self) -> Option<[bool; 4]> {
        let v = self.json();
        Some([v["read"].as_bool()?, v["write"].as_bool()?, v["delete"].as_bool()?, v["manage"].as_bool()?])
    }
}

fn admitted(s: StatusCode) -> bool {
    matches!(s.as_u16(), 200 | 201 | 204)
}

/// The response headers except `date`, by lower-case name (the host sets no per-request id header).
fn stable_headers(r: &Resp) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut m: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (k, v) in &r.headers {
        if k != header::DATE {
            m.entry(k.as_str().to_string()).or_default().push(v.to_str().unwrap_or("?").to_string());
        }
    }
    m
}

/// Two refusals are the same answer: status, every header but `date` (a `no-store` on one would show), and the
/// whole problem body (type, detail, code).
fn same_answer(a: &Resp, b: &Resp) -> bool {
    a.status == b.status && stable_headers(a) == stable_headers(b) && a.json() == b.json()
}

struct Fx {
    st: Arc<AppState>,
    alice: String,
    edith: String,
    rita: String,
    sam: String,
}

impl Fx {
    fn on(store: Arc<dyn Store>, inherit: bool) -> Fx {
        Fx::with(store, inherit, false)
    }

    /// `governed`: `RESTACT_GOVERNED_CREATION`, a creating write outside every anchor needs its own `$policy`.
    fn with(store: Arc<dyn Store>, inherit: bool, governed: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        exec.set_governed_creation(governed);
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        st.governed_creation = governed;
        st.delegation_enabled = true;
        Fx { st: Arc::new(st), alice: token("alice"), edith: token("edith"), rita: token("rita"), sam: token("sam") }
    }

    fn tok(&self, who: &str) -> Option<&str> {
        match who {
            "alice" => Some(&self.alice),
            "edith" => Some(&self.edith),
            "rita" => Some(&self.rita),
            "sam" => Some(&self.sam),
            "anonymous" => None,
            other => panic!("no principal {other}"),
        }
    }

    /// A path root no other test or probe shares.
    fn fresh(&self) -> String {
        uniq("oar").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        tok: Option<&str>,
        ctype: Option<&str>,
        body: &str,
        hdrs: &[(&str, &str)],
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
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

    async fn get_tok(&self, tok: Option<&str>, uri: &str, hdrs: &[(&str, &str)]) -> Resp {
        self.send("GET", uri, tok, None, "", hdrs).await
    }
    async fn get(&self, who: &str, path: &str) -> Resp {
        self.get_tok(self.tok(who), &format!("/act/{path}"), &[]).await
    }
    async fn facet(&self, who: &str, path: &str) -> Resp {
        self.get_tok(self.tok(who), &format!("/act/{path}?meta=access"), &[]).await
    }
    async fn facet_tok(&self, tok: Option<&str>, path: &str, hdrs: &[(&str, &str)]) -> Resp {
        self.get_tok(tok, &format!("/act/{path}?meta=access"), hdrs).await
    }
    async fn meta_policy(&self, who: &str, path: &str) -> Resp {
        self.get_tok(self.tok(who), &format!("/act/{path}?meta=policy"), &[]).await
    }
    async fn put(&self, who: &str, path: &str, body: &str) -> Resp {
        self.send("PUT", &format!("/act/{path}"), self.tok(who), Some("application/json"), body, &[]).await
    }
    async fn delete(&self, who: &str, path: &str) -> Resp {
        self.send("DELETE", &format!("/act/{path}"), self.tok(who), None, "", &[]).await
    }
    /// A marked write is refused with folder rules off, so the record is then planted as alice's.
    async fn must_put_marked(&self, path: &str, body: &str) {
        if self.st.policy_inheritance {
            self.must_put(path, body).await;
            return;
        }
        let mut record: crate::store::Attrs = serde_json::from_str(body).expect("json body");
        let policy = record.remove("$policy").expect("a policy").to_string();
        record.insert("$policy".to_string(), policy.into());
        record.insert("$owner".to_string(), "alice".into());
        self.st.store.put_attrs(path, &record).expect("plant");
    }
    async fn must_put_tok(&self, tok: &str, path: &str, body: &str) {
        let r = self.send("PUT", &format!("/act/{path}"), Some(tok), Some("application/json"), body, &[]).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }
    /// alice creates `path`.
    async fn must_put(&self, path: &str, body: &str) {
        self.must_put_tok(&self.alice, path, body).await;
    }
}

fn pol(read: &[&str], write: &[&str], delete: &[&str]) -> String {
    json!({"read": read, "write": write, "delete": delete}).to_string()
}

const CASES: [&str; 16] = [
    "default",
    "owner-only",
    "public-read",
    "public-write",
    "public-delete",
    "sub-editor",
    "prop-editor",
    "write-only",
    "inherited",
    "own-policy-under-anchor",
    "nested-anchors",
    "ownerless-under-anchor",
    "ownerless-anchor-owner-cannot-write",
    "ownerless-public-row-under-private-anchor",
    "nested-anchors-different-owners",
    "anchor-delete-grantee",
];

/// Under `RESTACT_GOVERNED_CREATION`, with no anchor: an ownerless row, and an owned one that anchors itself.
const GOVERNED_CASES: [&str; 2] = ["ownerless-ungoverned", "self-anchored"];

/// [`ownerless`] with a `$policy` of its own.
fn ownerless_with_policy(fx: &Fx, path: &str, policy: &str) {
    let mut m = std::collections::BTreeMap::new();
    m.insert("k".to_string(), Value::from("v"));
    m.insert("$policy".to_string(), Value::from(policy));
    fx.st.store.put_attrs(path, &m).expect("seed an ownerless row");
}

/// A row with no `$owner`, as a store written before ownership was recorded holds it.
fn ownerless(fx: &Fx, path: &str) {
    let mut m = std::collections::BTreeMap::new();
    m.insert("k".to_string(), Value::from("v"));
    fx.st.store.put_attrs(path, &m).expect("seed an ownerless row");
}

/// A fresh copy of the fixture `case`, created by alice; the path to probe.
async fn seed(fx: &Fx, case: &str) -> String {
    let root = fx.fresh();
    let obj = format!("{root}/obj");
    let with = |p: String| format!(r#"{{"k":"v","editor":"edith","$policy":{p}}}"#);
    match case {
        "default" => fx.must_put(&obj, r#"{"k":"v"}"#).await,
        "owner-only" => fx.must_put(&obj, &with(pol(&["owner"], &["owner"], &["owner"]))).await,
        "public-read" => fx.must_put(&obj, &with(pol(&["public"], &["owner"], &["owner"]))).await,
        "public-write" => fx.must_put(&obj, &with(pol(&["public"], &["public"], &["owner"]))).await,
        "public-delete" => fx.must_put(&obj, &with(pol(&["public"], &["owner"], &["public"]))).await,
        "sub-editor" => {
            let p = pol(&["owner", "sub:edith"], &["owner", "sub:edith"], &["owner", "sub:edith"]);
            fx.must_put(&obj, &with(p)).await
        }
        "prop-editor" => {
            let p = pol(&["owner", "prop:editor"], &["owner", "prop:editor"], &["owner"]);
            fx.must_put(&obj, &with(p)).await
        }
        "write-only" => fx.must_put(&obj, &with(pol(&["owner"], &["owner", "sub:edith"], &["owner"]))).await,
        "inherited" => {
            let anchor = format!("{root}/anc");
            fx.must_put_marked(&anchor, &format!(r#"{{"$policy":{EDITOR_ANCHOR}}}"#)).await;
            let obj = format!("{anchor}/obj");
            fx.must_put(&obj, r#"{"k":"v"}"#).await;
            return obj;
        }
        "own-policy-under-anchor" => {
            let anchor = format!("{root}/anc");
            fx.must_put_marked(&anchor, &format!(r#"{{"$policy":{EDITOR_ANCHOR}}}"#)).await;
            let obj = format!("{anchor}/obj");
            fx.must_put(&obj, &with(pol(&["public"], &["owner"], &["owner"]))).await;
            return obj;
        }
        "nested-anchors" => {
            let outer = format!("{root}/out");
            fx.must_put_marked(&outer, &format!(r#"{{"$policy":{EDITOR_ANCHOR}}}"#)).await;
            let inner = format!("{outer}/in");
            fx.must_put_marked(&inner, &format!(r#"{{"$policy":{INNER_ANCHOR}}}"#)).await;
            let obj = format!("{inner}/obj");
            fx.must_put(&obj, r#"{"k":"v"}"#).await;
            return obj;
        }
        "nested-anchors-different-owners" => {
            // The outer anchor is alice's; edith owns the inner object, which alice (the outer owner) then marks. The probe
            // is the inner anchor itself: each member is compared with its real probe, whoever the host lets manage it.
            let outer = format!("{root}/out");
            fx.must_put_marked(&outer, &format!(r#"{{"$policy":{EDITOR_ANCHOR}}}"#)).await;
            let inner = format!("{outer}/in");
            fx.must_put_tok(&fx.edith, &inner, r#"{"k":"v"}"#).await;
            let marked = fx.put("alice", &inner, &format!(r#"{{"$policy":{INNER_ANCHOR}}}"#)).await;
            // Under inheritance the outer owner may mark an object beneath her anchor; without it the objects are plain
            // and alice may not set edith's policy, so the inner object stays unmarked.
            assert_eq!(
                admitted(marked.status),
                fx.st.policy_inheritance,
                "setup: alice marks the inner anchor only under inheritance: {} {}",
                marked.status,
                marked.body
            );
            return inner;
        }
        "ownerless-under-anchor" => {
            // The anchor reads for everyone and writes for its owner only; the row below it has no owner.
            let anchor = format!("{root}/anc");
            let p = pol(&["public"], &["owner"], &["owner"]);
            fx.must_put_marked(&anchor, &format!(r#"{{"$policy":{{"inherit":true,{}}}}}"#, &p[1..p.len() - 1])).await;
            let obj = format!("{anchor}/obj");
            ownerless(fx, &obj);
            return obj;
        }
        "ownerless-anchor-owner-cannot-write" => {
            // The anchor's owner holds no role its `write` names, so a creating write under it is refused.
            let anchor = format!("{root}/anc");
            let p = pol(&["public"], &["role:editor"], &["owner"]);
            fx.must_put_marked(&anchor, &format!(r#"{{"$policy":{{"inherit":true,{}}}}}"#, &p[1..p.len() - 1])).await;
            let obj = format!("{anchor}/obj");
            ownerless(fx, &obj);
            return obj;
        }
        "ownerless-public-row-under-private-anchor" => {
            // The row reads for everyone through its own policy, yet its anchor denies a stranger both read and write,
            // so a creating write by one is answered as for an absent path (the gate's `NotFound`).
            let anchor = format!("{root}/anc");
            let p = pol(&["owner"], &["owner"], &["owner"]);
            fx.must_put_marked(&anchor, &format!(r#"{{"$policy":{{"inherit":true,{}}}}}"#, &p[1..p.len() - 1])).await;
            let obj = format!("{anchor}/obj");
            ownerless_with_policy(fx, &obj, &pol(&["public"], &["owner"], &["owner"]));
            return obj;
        }
        "anchor-delete-grantee" => {
            // edith is on the anchor's `delete` list but may not write its `$policy`, which deleting an anchor also
            // needs (ADR-0199); the probe is the anchor itself.
            let p = pol(&["public"], &["owner"], &["owner", "sub:edith"]);
            fx.must_put_marked(&obj, &format!(r#"{{"k":"v","$policy":{{"inherit":true,{}}}}}"#, &p[1..p.len() - 1]))
                .await
        }
        "ownerless-ungoverned" => ownerless(fx, &obj),
        "self-anchored" => fx.must_put(&obj, &with(pol(&["public"], &["owner"], &["owner"]))).await,
        other => panic!("no case {other}"),
    }
    obj
}

// ---- agreement with trying ---------------------------------------------------------------------------

/// For every policy shape and principal, each facet bit equals whether the matching probe is admitted; a caller who
/// cannot read gets exactly the `GET` refusal. Mismatches are collected so one run names every divergent cell.
async fn oar_every_bit_equals_the_probe_it_stands_for() {
    for b in backends() {
        for inherit in [true, false] {
            let n = b.name;
            let mut tally = Tally::default();
            let fx = Fx::on(b.store.clone(), inherit);
            for case in CASES {
                for who in WHO {
                    check_cell(&fx, &format!("[{n}/inherit={inherit}] {case} as {who}"), case, who, &mut tally).await;
                }
            }
            // The fixtures first: a matrix that never varies would pass a facet that answers one constant.
            assert!(tally.non_readers > 0, "[{n}/inherit={inherit}] the matrix held no non-reader cell");
            for (i, m) in MEMBERS[1..].iter().enumerate() {
                assert!(
                    tally.seen[i][0] && tally.seen[i][1],
                    "[{n}/inherit={inherit}] the matrix never saw {m} both true and false"
                );
            }
            // Governed creation is a different host, so its cells run on their own.
            let fx = Fx::with(b.store.clone(), inherit, true);
            for case in GOVERNED_CASES {
                for who in WHO {
                    let cell = format!("[{n}/inherit={inherit}/governed] {case} as {who}");
                    check_cell(&fx, &cell, case, who, &mut tally).await;
                }
            }
            assert!(
                tally.bad.is_empty(),
                "{} of the cells disagree with trying:\n{}",
                tally.bad.len(),
                tally.bad.join("\n")
            );
        }
    }
}

#[derive(Default)]
struct Tally {
    bad: Vec<String>,
    /// Per member (write, delete, manage): was a false and a true answer both observed?
    seen: [[bool; 2]; 3],
    non_readers: usize,
}

/// One cell of the matrix: `who` asks the facet about a fresh copy of `case`, and each answer is compared with the
/// probe it stands for, run on its own fresh copy.
async fn check_cell(fx: &Fx, cell: &str, case: &str, who: &str, t: &mut Tally) {
    let obj = seed(fx, case).await;
    let g = fx.get(who, &obj).await;
    let facet = fx.facet(who, &obj).await;
    if g.status != StatusCode::OK {
        t.non_readers += 1;
        if g.status != StatusCode::NOT_FOUND || !same_answer(&facet, &g) {
            t.bad.push(format!(
                "{cell}: a non-reader wants GET's {} {}, got {} {}",
                g.status, g.body, facet.status, facet.body
            ));
        }
        return;
    }
    // Setting the policy is the act `manage` stands for, so it is probed with a real `$policy` write (the readback,
    // `?meta=policy`, is gated on `may_set_policy` alone and does not meet the creation gate).
    let m_obj = seed(fx, case).await;
    let m = fx.put(who, &m_obj, &format!(r#"{{"$policy":{}}}"#, pol(&["public"], &["owner"], &["owner"]))).await;
    let manage = admitted(m.status);
    let w_obj = seed(fx, case).await;
    let w = fx.put(who, &w_obj, r#"{"probe":"x"}"#).await;
    let d_obj = seed(fx, case).await;
    let d = fx.delete(who, &d_obj).await;
    for (probe, r) in [("write", &w), ("delete", &d), ("manage", &m)] {
        if !admitted(r.status) && !matches!(r.status.as_u16(), 401 | 403 | 404) {
            t.bad.push(format!("{cell}: the {probe} probe was neither admitted nor refused: {} {}", r.status, r.body));
        }
    }
    let want = [true, admitted(w.status), admitted(d.status), manage];
    for (i, v) in want[1..].iter().enumerate() {
        t.seen[i][usize::from(*v)] = true;
    }
    // Holding `manage` also admits the readback (the converse need not hold).
    if want[3] && fx.meta_policy(who, &obj).await.status != StatusCode::OK {
        t.bad.push(format!("{cell}: manage is true but ?meta=policy is refused"));
    }
    match (facet.status, facet.bits()) {
        (StatusCode::OK, Some(got)) if got == want => {}
        _ => t.bad.push(format!(
            "{cell}: wanted {:?} from the probes, got {} {}",
            MEMBERS.iter().zip(want).collect::<Vec<_>>(),
            facet.status,
            facet.body
        )),
    }
}

// ---- the 404 a GET gives -------------------------------------------------------------------------------

/// A non-reader, a missing object and a write-only caller get the `404` a plain `GET` gives: status, content type,
/// `restact_code`, problem type and detail.
async fn oar_a_caller_who_cannot_read_gets_the_get_404() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        // A plain GET is deterministic, so a facet that differs differs in what it says.
        let missing = format!("{}/missing", fx.fresh());
        let g1 = fx.get("alice", &missing).await;
        assert_eq!(g1.status, StatusCode::NOT_FOUND, "[{n}] control: GET of a missing object");
        assert!(same_answer(&g1, &fx.get("alice", &missing).await), "[{n}] control: GET answers the same twice");

        // Control: the comparison sees a header. A served facet carries `no-store` and a plain `GET` does not, and a
        // copy of one response that differs only by an added header is not the same answer.
        let ok = seed(&fx, "default").await;
        let (served, plain) = (fx.facet("alice", &ok).await, fx.get("alice", &ok).await);
        assert_eq!(stable_headers(&served).get("cache-control"), Some(&vec!["no-store".to_string()]), "[{n}]");
        let own = Some(&vec!["private, no-cache".to_string()]);
        assert_eq!(stable_headers(&plain).get("cache-control"), own, "[{n}] control: a plain GET may be kept");
        let mut twin = Resp { status: served.status, headers: served.headers.clone(), body: served.body.clone() };
        assert!(same_answer(&served, &twin), "[{n}] control: a copy is the same answer");
        twin.headers.insert("x-probe", "1".parse().expect("header value"));
        assert!(!same_answer(&served, &twin), "[{n}] a header alone makes two answers differ");

        let private = seed(&fx, "owner-only").await;
        let drop_box = seed(&fx, "write-only").await;
        // The write-only caller does write: its refusal below is the read, not a missing right.
        let w = fx.put("edith", &seed(&fx, "write-only").await, r#"{"k":"edith"}"#).await;
        assert_eq!(w.status, StatusCode::NO_CONTENT, "[{n}] control: edith's write lands: {}", w.body);
        let cells: Vec<(&str, &str, String)> = vec![
            ("non-reader", "sam", private.clone()),
            ("anonymous non-reader", "anonymous", private),
            ("missing object, alice", "alice", missing.clone()),
            ("missing object, sam", "sam", missing),
            ("write-only caller", "edith", drop_box.clone()),
        ];
        for (what, who, path) in cells {
            let g = fx.get(who, &path).await;
            assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] {what}: control, GET: {}", g.body);
            let f = fx.facet(who, &path).await;
            assert_eq!(f.status, StatusCode::NOT_FOUND, "[{n}] {what}: {}", f.body);
            assert_eq!(f.json()["restact_code"], g.json()["restact_code"], "[{n}] {what}: restact_code");
            assert_eq!(f.json()["detail"], g.json()["detail"], "[{n}] {what}: detail");
            assert!(same_answer(&f, &g), "[{n}] {what}: want GET's {} got {}", g.body, f.body);
            // A precondition header changes nothing for a refused caller either: still exactly the GET's answer.
            for hdr in [("If-None-Match", "*"), ("If-Match", "*"), ("If-None-Match", "garbage")] {
                let g = fx.get_tok(fx.tok(who), &format!("/act/{path}"), &[hdr]).await;
                let f = fx.facet_tok(fx.tok(who), &path, &[hdr]).await;
                assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] {what} with {hdr:?}: control, GET: {}", g.body);
                assert!(
                    same_answer(&f, &g),
                    "[{n}] {what} with {hdr:?}: want GET's {} {} got {} {}",
                    g.status,
                    g.body,
                    f.status,
                    f.body
                );
            }
        }
    }
}

/// `HEAD` of the facet is the `HEAD` of the object for a non-reader: status and every header but `date`.
async fn oar_a_non_reader_head_is_the_object_head() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let private = seed(&fx, "owner-only").await;
        let h = fx.send("HEAD", &format!("/act/{private}"), fx.tok("sam"), None, "", &[]).await;
        let f = fx.send("HEAD", &format!("/act/{private}?meta=access"), fx.tok("sam"), None, "", &[]).await;
        assert_eq!(h.status, StatusCode::NOT_FOUND, "[{n}] control: HEAD of the object");
        assert!(
            f.status == h.status && stable_headers(&f) == stable_headers(&h),
            "[{n}] {:?} vs {:?}",
            f.headers,
            h.headers
        );
    }
}

/// A role matcher decides the bits like any other: a token carrying the role may write, one without may not.
async fn oar_a_role_matcher_decides_the_bits() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let obj = fx.fresh();
        fx.must_put(
            &obj,
            &format!(r#"{{"k":"v","$policy":{}}}"#, pol(&["public"], &["owner", "role:editor"], &["owner"])),
        )
        .await;
        for (roles, want) in [(json!(["editor"]), true), (json!(["viewer"]), false)] {
            let tok = token_with(&uniq("rhea"), json!({ "roles": roles }));
            let f = fx.facet_tok(Some(&tok), &obj, &[]).await;
            let w =
                fx.send("PUT", &format!("/act/{obj}"), Some(&tok), Some("application/json"), r#"{"p":"x"}"#, &[]).await;
            assert_eq!(admitted(w.status), want, "[{n}] control: the write probe for {roles}: {}", w.body);
            assert_eq!(f.bits(), Some([true, want, false, false]), "[{n}] {roles}: {}", f.body);
        }
    }
}

/// The facet has no entity tag, so a precondition header is ignored: a reader always gets the four booleans, `no-store`.
async fn oar_preconditions_are_ignored() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let obj = seed(&fx, "default").await;
        // A malformed `If-None-Match` and an `If-Match` that fails would each be `400` and `412` on the other facets.
        let hdrs = [("If-None-Match", "*"), ("If-None-Match", "garbage"), ("If-Match", "\"nope\""), ("If-Match", "*")];
        for hdr in hdrs {
            let f = fx.facet_tok(fx.tok("alice"), &obj, &[hdr]).await;
            assert_eq!(f.status, StatusCode::OK, "[{n}] {hdr:?}: {} {}", f.status, f.body);
            assert_eq!(f.bits(), Some([true; 4]), "[{n}] {hdr:?}: {}", f.body);
            assert_eq!(f.header("cache-control").as_deref(), Some("no-store"), "[{n}] {hdr:?}");
            assert_eq!(f.header("etag"), None, "[{n}] {hdr:?}");
        }
    }
}

// ---- other refusals and bounds -----------------------------------------------------------------------

/// A path-scoped sub-token is refused `403` as on every `?meta=` facet; the same token still reads the object.
async fn oar_a_path_scoped_sub_token_is_refused_403() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let obj = fx.fresh();
        fx.must_put(&obj, r#"{"k":"v"}"#).await;
        let m = call(&fx.st, "POST", "/act/tokens/sub", Some(&fx.alice), Some(json!({"prefix": obj}))).await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] setup: mint a sub-token: {}", m.text);
        let sub = m.json["token"].as_str().expect("sub-token").to_string();
        let read = fx.get_tok(Some(&sub), &format!("/act/{obj}"), &[]).await;
        assert_eq!(read.status, StatusCode::OK, "[{n}] control: the sub-token reads its object: {}", read.body);
        let sibling = fx.get_tok(Some(&sub), &format!("/act/{obj}?meta=policy"), &[]).await;
        assert_eq!(sibling.status, StatusCode::FORBIDDEN, "[{n}] control: ?meta=policy is refused: {}", sibling.body);
        let f = fx.facet_tok(Some(&sub), &obj, &[]).await;
        assert_eq!(f.status, StatusCode::FORBIDDEN, "[{n}] {}", f.body);
        assert_eq!(f.json()["restact_code"], sibling.json()["restact_code"], "[{n}] the sibling facet's code");
        // The parent's own bearer is unaffected.
        assert_eq!(fx.facet("alice", &obj).await.bits(), Some([true; 4]), "[{n}] control: alice's answer");
    }
}

/// An unresolvable anchor or an unreadable own record is `503`, as `?meta=policy` answers it, never `404`; the
/// answer is back once the store heals.
async fn oar_a_store_fault_is_503_as_meta_policy_is() {
    let fs = FaultStore::new(Arc::new(crate::store::MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    let fx = Fx::on(store, true);
    let root = fx.fresh();
    fx.must_put_marked(&root, r#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#)
        .await;
    let child = format!("{root}/p1");
    fx.must_put(&child, r#"{"k":"v"}"#).await;
    assert_eq!(fx.facet("alice", &child).await.bits(), Some([true; 4]), "control: the healthy answer");

    for (what, faulted) in [("a faulted anchor", root.clone()), ("an unreadable own record", child.clone())] {
        fs.heal();
        fs.fail_get_attrs(&faulted);
        let before = fs.injected();
        let sibling = fx.meta_policy("alice", &child).await;
        assert_eq!(sibling.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: control, ?meta=policy: {}", sibling.body);
        let f = fx.facet("alice", &child).await;
        assert_eq!(f.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", f.body);
        assert!(!f.body.contains("injected"), "{what}: the raw store error reached the client: {}", f.body);
        assert!(fs.injected() > before, "{what}: the fault was never hit");
    }
    fs.heal();
    assert_eq!(fx.facet("alice", &child).await.bits(), Some([true; 4]), "the answer is back after the store heals");
}

/// Anonymous under authentication may not write, delete or manage even where the policy names `public`; a signed-in
/// stranger on the same object may, so the bound is the cause.
async fn oar_anonymous_under_auth_cannot_write_delete_or_manage() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let obj = fx.fresh();
        fx.must_put(&obj, &format!(r#"{{"k":"v","$policy":{}}}"#, pol(&["public"], &["public"], &["public"]))).await;
        assert_eq!(
            fx.facet("sam", &obj).await.bits(),
            Some([true, true, true, false]),
            "[{n}] control: a signed-in stranger"
        );
        assert_eq!(
            fx.put("anonymous", &obj, r#"{"k":"anon"}"#).await.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] control: M3 refuses the write"
        );
        let f = fx.facet("anonymous", &obj).await;
        assert_eq!(f.status, StatusCode::OK, "[{n}] {}", f.body);
        assert_eq!(f.bits(), Some([true, false, false, false]), "[{n}] {}", f.body);
    }
}

/// A read-only delegated grant reads and nothing more; a write grant reports the subject's own rights.
async fn oar_a_read_only_grant_cannot_write_delete_or_manage() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (owner, actor) = (uniq("owner"), uniq("actor"));
        let otok = token(&owner);
        let obj = fx.fresh();
        fx.must_put_tok(&otok, &obj, &format!(r#"{{"k":"v","$policy":{}}}"#, pol(&["owner"], &["owner"], &["owner"])))
            .await;
        let own = fx.facet_tok(Some(&otok), &obj, &[]).await;
        assert_eq!(own.bits(), Some([true; 4]), "[{n}] control: the subject's own bearer: {}", own.body);

        let (_g, ro) =
            crate::tests::delegation_advert_tests::deleg(&fx.st, &otok, &actor, json!({"read_only": true})).await;
        let refused =
            fx.send("PUT", &format!("/act/{obj}"), Some(&ro), Some("application/json"), r#"{"k":"x"}"#, &[]).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "[{n}] control: the grant is read-only: {}", refused.body);
        let f = fx.facet_tok(Some(&ro), &obj, &[]).await;
        assert_eq!(f.status, StatusCode::OK, "[{n}] {}", f.body);
        assert_eq!(f.bits(), Some([true, false, false, false]), "[{n}] read-only grant: {}", f.body);

        let (_g, wr) =
            crate::tests::delegation_advert_tests::deleg(&fx.st, &otok, &actor, json!({"read_only": false})).await;
        let f = fx.facet_tok(Some(&wr), &obj, &[]).await;
        assert_eq!(f.bits(), Some([true; 4]), "[{n}] write grant reports the subject's rights: {}", f.body);
    }
}

/// `Restact-Write-Scope`: outside the scope write, delete and manage are false; inside (or beneath an ancestor) the
/// answer equals the unscoped one; the response echoes the scope; a non-reader still gets the `GET` 404.
async fn oar_a_write_scope_bounds_the_answer_and_is_echoed() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let root = fx.fresh();
        let (inside, sibling) = (format!("{root}/in"), format!("{root}/in2"));
        // owner-only, so sam below is a non-reader (a default object is public-read)
        fx.must_put(&inside, &format!(r#"{{"k":"v","$policy":{}}}"#, pol(&["owner"], &["owner"], &["owner"]))).await;
        fx.must_put(&sibling, r#"{"k":"v"}"#).await;
        let q = |s: &str| format!("\"{s}\"");

        let plain = fx.facet("alice", &inside).await;
        assert_eq!(plain.bits(), Some([true; 4]), "[{n}] control, unscoped: {}", plain.body);
        assert_eq!(plain.header(SCOPE_FIELD), None, "[{n}] an unscoped request carries no field back");

        let elsewhere = q("elsewhere/x");
        let refused = fx
            .send(
                "PUT",
                &format!("/act/{inside}"),
                Some(&fx.alice),
                Some("application/json"),
                r#"{"k":"x"}"#,
                &[(SCOPE_FIELD, &elsewhere)],
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::FORBIDDEN,
            "[{n}] control: the real write is refused outside the scope: {}",
            refused.body
        );

        for (what, target, scope, want) in [
            ("the exact path", &inside, q(&inside), [true; 4]),
            ("an ancestor", &inside, q(&root), [true; 4]),
            ("a path elsewhere", &inside, elsewhere.clone(), [true, false, false, false]),
            ("none", &inside, "none".to_string(), [true, false, false, false]),
            ("a sibling past the segment boundary", &sibling, q(&inside), [true, false, false, false]),
        ] {
            let f = fx.facet_tok(Some(&fx.alice), target, &[(SCOPE_FIELD, &scope)]).await;
            assert_eq!(f.status, StatusCode::OK, "[{n}] {what}: {}", f.body);
            assert_eq!(f.bits(), Some(want), "[{n}] {what}: {}", f.body);
            assert_eq!(
                f.header(SCOPE_FIELD).as_deref(),
                Some(scope.as_str()),
                "[{n}] {what}: the response echoes the scope"
            );
        }

        let hdr = [(SCOPE_FIELD, q(&inside))];
        let hdr: Vec<(&str, &str)> = hdr.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let g = fx.get_tok(Some(&fx.sam), &format!("/act/{inside}"), &hdr).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] control: sam cannot read it: {}", g.body);
        let f = fx.facet_tok(Some(&fx.sam), &inside, &hdr).await;
        assert!(same_answer(&f, &g), "[{n}] a non-reader under a scope gets GET's 404: {} {}", f.status, f.body);
    }
}

// ---- headers, methods, body --------------------------------------------------------------------------

/// No `ETag` (the answer depends on the credential, which the object's tag does not cover), `Cache-Control:
/// no-store`, `application/json`; the read changes nothing.
async fn oar_headers() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let obj = seed(&fx, "public-read").await;
        let g = fx.get("alice", &obj).await;
        assert!(g.header("etag").is_some(), "[{n}] control: a plain GET carries an ETag");
        let before = fx.get("alice", &obj).await.body;
        for who in ["alice", "rita", "anonymous"] {
            let f = fx.facet(who, &obj).await;
            assert_eq!(f.status, StatusCode::OK, "[{n}] {who}: {}", f.body);
            assert_eq!(f.header("etag"), None, "[{n}] {who}: no ETag");
            assert!(
                f.header("cache-control").is_some_and(|c| c.contains("no-store")),
                "[{n}] {who}: Cache-Control {:?}",
                f.header("cache-control")
            );
            assert!(
                f.header("content-type").is_some_and(|c| c.starts_with("application/json")),
                "[{n}] {who}: Content-Type {:?}",
                f.header("content-type")
            );
        }
        assert_eq!(fx.get("alice", &obj).await.body, before, "[{n}] the facet changed nothing");
    }
}

/// Exactly the four booleans: no owner, no source path, no `create`.
async fn oar_the_body_is_exactly_four_booleans() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        for case in ["inherited", "public-write", "owner-only"] {
            let obj = seed(&fx, case).await;
            for who in ["alice", "rita", "anonymous"] {
                if fx.get(who, &obj).await.status != StatusCode::OK {
                    continue;
                }
                let f = fx.facet(who, &obj).await;
                let v = f.json();
                let mut keys: Vec<&str> = v
                    .as_object()
                    .unwrap_or_else(|| panic!("[{n}] {case}/{who}: not an object: {} {}", f.status, f.body))
                    .keys()
                    .map(String::as_str)
                    .collect();
                keys.sort_unstable();
                assert_eq!(keys, ["delete", "manage", "read", "write"], "[{n}] {case}/{who}: {}", f.body);
                assert!(MEMBERS.iter().all(|m| v[*m].is_boolean()), "[{n}] {case}/{who}: {}", f.body);
            }
        }
    }
}

/// The facet is a `GET` facet: any other method with `?meta=access` behaves as it does with `?meta=provenance`. This
/// holds today too; it pins that adding the facet does not change another method's dispatch, and it is gated on the
/// facet answering so a missing facet is not a vacuous pass.
async fn oar_other_methods_behave_as_for_provenance() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let probe = seed(&fx, "owner-only").await;
        assert_eq!(fx.facet("alice", &probe).await.bits(), Some([true; 4]), "[{n}] control: the facet answers");
        for method in ["HEAD", "POST", "PUT", "PATCH", "DELETE"] {
            let mut seen = Vec::new();
            for facet in ["access", "provenance"] {
                let obj = seed(&fx, "owner-only").await;
                let (ctype, body) = if matches!(method, "POST" | "PUT" | "PATCH") {
                    (Some("application/json"), r#"{"k":"x"}"#)
                } else {
                    (None, "")
                };
                let r = fx.send(method, &format!("/act/{obj}?meta={facet}"), Some(&fx.alice), ctype, body, &[]).await;
                seen.push((r.status, r.header("content-type")));
            }
            assert_eq!(seen[0], seen[1], "[{n}] {method}: ?meta=access vs ?meta=provenance");
        }
    }
}

// ---- discovery ---------------------------------------------------------------------------------------

/// The token is advertised unconditionally: with authentication, without it, with delegation off.
async fn oar_discovery_advertises_the_token_without_any_switch() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let feats = |doc: &Value| -> Vec<String> {
            doc["features"]
                .as_array()
                .unwrap_or_else(|| panic!("no features: {doc}"))
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        };
        let f = feats(&crate::discovery::service_config_json(&fx.st));
        assert!(f.contains(&"object-provenance".to_string()), "[{n}] control: its sibling is advertised: {f:?}");
        assert!(f.contains(&FEATURE.to_string()), "[{n}] {FEATURE}: {f:?}");

        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        st.delegation_enabled = false;
        let f = feats(&crate::discovery::service_config_json(&st));
        assert!(f.contains(&FEATURE.to_string()), "[{n}] no auth, no delegation: {f:?}");
    }
}

// ---- telemetry ---------------------------------------------------------------------------------------

/// The three advisory decisions record no allow/deny outcome: a facet read whose answer is `write:false` adds no
/// `restact.policy` deny span (it would count as a refusal in the deny metrics). The read gate still records its allow,
/// which shows the spans were captured at all.
async fn oar_the_advisory_decisions_record_no_deny() {
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let obj = seed(&fx, "public-read").await;
        let decisions = crate::tests::spans_tests::policy_decisions;
        let (deny0, allow0) = (decisions(&layer, "deny"), decisions(&layer, "allow"));
        for who in ["rita", "sam", "anonymous"] {
            let f = fx.facet(who, &obj).await;
            assert_eq!(f.bits(), Some([true, false, false, false]), "[{n}] {who}: {} {}", f.status, f.body);
        }
        assert_eq!(
            decisions(&layer, "deny"),
            deny0,
            "[{n}] a facet read recorded a deny: {:?}",
            crate::tests::spans_tests::policy_spans(&layer)
        );
        assert!(decisions(&layer, "allow") > allow0, "[{n}] the read gate recorded no allow: the capture saw nothing");
    }
}

#[test]
fn object_access_read_agreement_with_trying() {
    crate::tests::test_support::run_isolated_async_cases!(unpaused; oar_every_bit_equals_the_probe_it_stands_for);
}

#[test]
fn object_access_read_refusals_and_bounds() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        oar_a_caller_who_cannot_read_gets_the_get_404,
        oar_a_non_reader_head_is_the_object_head,
        oar_preconditions_are_ignored,
        oar_a_role_matcher_decides_the_bits,
        oar_a_path_scoped_sub_token_is_refused_403,
        oar_a_store_fault_is_503_as_meta_policy_is,
        oar_anonymous_under_auth_cannot_write_delete_or_manage,
        oar_a_read_only_grant_cannot_write_delete_or_manage,
        oar_a_write_scope_bounds_the_answer_and_is_echoed,
    );
}

#[test]
fn object_access_read_wire_shape_discovery_and_telemetry() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        oar_headers,
        oar_the_body_is_exactly_four_booleans,
        oar_other_methods_behave_as_for_provenance,
        oar_discovery_advertises_the_token_without_any_switch,
        oar_the_advisory_decisions_record_no_deny,
    );
}
