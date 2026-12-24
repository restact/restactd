//! ADR-0109 D6 a, D9 (frames) and D10 -- the delegation record on frames, the event
//! `actor` for writes inside frames, and the provenance facet.
//!
//! Compiled as a child of [`super`] (`delegation_stamp_tests`) so it reuses that
//! module's world (`W`, the verb sources, `pair`, `finish`, `bk`) without widening any
//! visibility. Every test name starts with `prov_` so one filter selects the file:
//! `cargo test -p restactd --lib prov_` (CI: see the `prov_` steps in ci.yml).
//!
//! **How the tests observe anything.** Only over HTTP (`GET /act/<obj>?meta=provenance`,
//! reads, deploys) and the executor's event bus (the payload a subscriber would receive:
//! `event`, `subject`, `actor`). Never through a stored field: where provenance lives in
//! the store is the implementer's to name.
//!
//! **Every test has a control that passes today** (an ordinary-bearer step, or the
//! unchanged-behaviour half of the same scenario), asserted BEFORE the new behaviour, so
//! a red run names the missing D6 a / D9 / D10 behaviour and not a broken harness. The
//! first facet read in every test is the thing that is red today.
//!
//! **Both backends** (mem, fs, PostgreSQL when `RESTACT_DATABASE_URL` is set) via `bk()`.
//! **Process isolation:** `prov_frames_under_process_isolation` runs the frame cores with
//! a `ProcessExecutor` over an `FsStore` and the real host binary as the worker; the
//! real-binary round trip is `host/tests/adr0109_delegation_frames_worker.rs`.
//!
//! **Pinned choices** (the implementer follows them; escalate, do not weaken): see
//! `task-7-tests-report.md`.

use super::*;
use crate::events::EventBus;

// ---- the world --------------------------------------------------------------

/// A world that also holds the executor's event bus.
struct Pw {
    w: W,
    bus: Arc<EventBus>,
}

impl Pw {
    fn new(store: Arc<dyn Store>) -> Option<Pw> {
        Pw::with_atomic(store, false)
    }

    /// As [`Pw::new`], with `RESTACT_CONSISTENCY=atomic-invocation` set or not on the
    /// executor (so the bound instance's write set commits through `persist_atomic`).
    fn with_atomic(store: Arc<dyn Store>, atomic: bool) -> Option<Pw> {
        Pw::with_setup(store, atomic, |_| {})
    }

    /// As [`Pw::with_atomic`], running `setup` on the executor before it is shared (to
    /// register a native verb).
    fn with_setup(store: Arc<dyn Store>, atomic: bool, setup: impl FnOnce(&WasmtimeExecutor)) -> Option<Pw> {
        Pw::build(store, atomic, Some(SECRET.to_vec()), setup)
    }

    /// A host with no signing secret (anonymous mode: unauthenticated callers may write).
    fn anonymous_mode(store: Arc<dyn Store>) -> Option<Pw> {
        Pw::build(store, false, None, |_| {})
    }

    fn build(
        store: Arc<dyn Store>,
        atomic: bool,
        secret: Option<Vec<u8>>,
        setup: impl FnOnce(&WasmtimeExecutor),
    ) -> Option<Pw> {
        if !have_runner() {
            return None;
        }
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        setup(&exec);
        let bus = exec.event_bus();
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), secret, Default::default());
        Some(Pw { w: W::from(finish(st, &store), store, None), bus })
    }

    /// `RESTACT_ISOLATION=process`: a `ProcessExecutor` over an `FsStore`; the worker's
    /// events are republished onto the parent's bus (the same bus handle we hold).
    fn process() -> Option<Pw> {
        if !have_runner() {
            return None;
        }
        let Some(host) = host_binary() else {
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
            }
            // Silent skip: the B.6 c7b print scanner only exempts a `#[cfg(test)] mod`
            // declaration it can resolve, and this file is a `#[path]` child of one.
            return None;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        let bus = inner.event_bus();
        let mut pe =
            crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
                .expect("process executor");
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host);
        let st = crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default());
        Some(Pw { w: W::from(finish(st, &store), store, Some(dir)), bus })
    }

    /// Every retained payload published on `topic`, in order.
    fn events(&self, topic: &str) -> Vec<Value> {
        let (replay, _rx) = self.bus.subscribe(topic, 0);
        replay.iter().filter_map(|e| serde_json::from_str::<Value>(&e.data).ok()).collect()
    }

    /// The payloads of the `onChange`/`onCreate` events on `topic` published after the
    /// first `skip` ones (so a scenario can take "the next write's event").
    fn writes_after(&self, topic: &str, skip: usize) -> Vec<Value> {
        self.events(topic)
            .into_iter()
            .filter(|p| matches!(p["event"].as_str(), Some("onChange" | "onCreate")))
            .skip(skip)
            .collect()
    }

    fn write_count(&self, topic: &str) -> usize {
        self.writes_after(topic, 0).len()
    }
}

/// `GET /act/<obj>?meta=provenance` as `tok`.
async fn facet(w: &W, tok: Option<&str>, obj: &str) -> Resp {
    w.req("GET", &format!("/act/{obj}?meta=provenance"), tok, None).await
}

/// The facet body, asserted `200` (this is the assertion that is red today).
async fn prov(w: &W, tok: &str, obj: &str) -> Value {
    let r = facet(w, Some(tok), obj).await;
    assert_eq!(r.status, StatusCode::OK, "GET /act/{obj}?meta=provenance: {} {}", r.status, r.text);
    r.json
}

/// A `created`/`updated` member is `{subject, actor?, at}` and nothing else: `subject`
/// is the principal the write ran as, `actor` is present iff `actor` is `Some`, `at` is
/// an RFC 3339 UTC instant (`2026-10-06T14:02:11Z`).
fn stamp(p: &Value, member: &str, subject: &str, actor: Option<&str>, what: &str) {
    let m = p
        .get(member)
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("{what}: provenance has no `{member}` object: {p}"));
    for k in m.keys() {
        assert!(
            matches!(k.as_str(), "subject" | "actor" | "at"),
            "{what}: `{member}` carries `{k}` (only subject, actor, at are allowed): {p}"
        );
    }
    assert_eq!(m.get("subject").and_then(Value::as_str), Some(subject), "{what}: `{member}.subject`: {p}");
    assert_eq!(
        m.get("actor").and_then(Value::as_str),
        actor,
        "{what}: `{member}.actor` (None = the member must be absent): {p}"
    );
    let at = m.get("at").and_then(Value::as_str).unwrap_or_else(|| panic!("{what}: `{member}.at` missing: {p}"));
    let b = at.as_bytes();
    let shaped = b.len() == 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'Z'
        && b.iter().enumerate().all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19) || c.is_ascii_digit());
    assert!(shaped, "{what}: `{member}.at` must be RFC 3339 UTC seconds (YYYY-MM-DDTHH:MM:SSZ), got {at:?}");
}

fn pol(read: &str, write_extra: &str) -> Value {
    json!({"read": [read], "write": ["owner", write_extra], "delete": ["owner"]})
}

/// `PUT` with an optional `If-Match`, through the recognising test router.
async fn put_if(w: &W, tok: &str, obj: &str, if_match: Option<&str>, body: &str) -> StatusCode {
    let mut rq = Request::builder()
        .method("PUT")
        .uri(format!("/act/{obj}"))
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(m) = if_match {
        rq = rq.header(header::IF_MATCH, m);
    }
    crate::grants::test_router(&w.st)
        .oneshot(rq.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response")
        .status()
}

fn writer_src(target: &str) -> String {
    format!(
        r#"function invoke(i){{ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.setAt("{target}","k",String(n)); return String(n); }}"#
    )
}

// =========================================================================
// D10 -- the facet: what is recorded
// =========================================================================

/// DELEG-PROVENANCE, every committed mutation kind (D10: not only delegated
/// writes). Each step is a different writer so a kind that records nothing leaves the
/// previous writer's `updated.subject` behind and the step is red.
/// Kinds: data-plane create, data-plane update, `$policy` write, `$owner` write (a restatement),
/// capability write (a verb's `obj.setAt`, plain and `runs_as=owner`), blob write.
/// Kills: a store write path that commits without recording provenance (one per kind);
/// provenance recorded for the first write only; `created` overwritten by later writes.
async fn prov_records_every_committed_mutation_kind() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let n = b.name;
        let (alice, at, bob, bt) = pair();
        let carol = uniq("carol");
        let o = uniq("pv");

        // Control (passes today): the data-plane writes themselves succeed.
        let put = |tok: String, body: Value| {
            let (w, o) = (&w, o.clone());
            async move { w.req("PUT", &format!("/act/{o}"), Some(&tok), Some(body)).await }
        };
        let r = put(at.clone(), json!({"k": "1", "$policy": pol("public", &format!("sub:{bob}"))})).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] create: {}", r.text);

        // data-plane create
        let p = prov(&w, &at, &o).await;
        stamp(&p, "created", &alice, None, &format!("[{n}] create"));
        stamp(&p, "updated", &alice, None, &format!("[{n}] create"));
        let created0 = p["created"].clone();

        // data-plane update by another principal
        let r = put(bt.clone(), json!({"k": "2"})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let p = prov(&w, &at, &o).await;
        stamp(&p, "updated", &bob, None, &format!("[{n}] data update by bob"));
        assert_eq!(p["created"], created0, "[{n}] `created` is written once and never moves");

        // `$policy` write (alice rewrites the policy; no other member changes)
        let r = put(at.clone(), json!({"$policy": pol("public", &format!("sub:{bob}"))})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] policy write: {}", r.text);
        let p = prov(&w, &at, &o).await;
        stamp(&p, "updated", &alice, None, &format!("[{n}] a $policy write is a mutation"));

        // data update again by bob, then an `$owner` write by the owner. Ownership is fixed
        // (ADR-0111), so the write can only restate the current owner (a 204 no-op write);
        // it is still a committed mutation and records its writer.
        let r = put(bt.clone(), json!({"k": "3"})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        stamp(&prov(&w, &at, &o).await, "updated", &bob, None, &format!("[{n}] bob again"));
        let r = put(at.clone(), json!({"$owner": alice})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] owner restatement: {}", r.text);
        let p = prov(&w, &at, &o).await;
        stamp(&p, "updated", &alice, None, &format!("[{n}] an $owner write is a mutation"));
        assert_eq!(p["created"], created0, "[{n}] `created` survives an owner write");
        // The transfer itself is refused and records nothing (ADR-0111 D1).
        let r = put(at.clone(), json!({"$owner": carol})).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] owner transfer is refused: {}", r.text);
        assert_eq!(
            prov(&w, &at, &o).await,
            p,
            "[{n}] the refused transfer recorded nothing: provenance is exactly as the owner write left it"
        );

        // capability write, plain frame: bob invokes his own action that writes `cw`.
        let cw = uniq("cw");
        w.obj(&bt, &cw).await;
        let act = uniq("cwa");
        w.obj(&bt, &act).await;
        w.must_deploy(&bt, &format!("{act}:run"), "kind=action", &writer_src(&cw)).await;
        is_ok(&w.hit(&bt, &format!("{act}:run")).await, "bob's own writer");
        stamp(&prov(&w, &bt, &cw).await, "updated", &bob, None, &format!("[{n}] capability write"));

        // capability write in an authority-switched frame: the object records the OWNER.
        let sw = uniq("sw");
        let swt = uniq("swt");
        w.obj(&at, &swt).await;
        w.obj(&at, &sw).await;
        w.must_deploy(&at, &format!("{sw}:run"), "kind=action&runs_as=owner&exec=public", &writer_src(&swt)).await;
        is_ok(&w.hit(&bt, &format!("{sw}:run")).await, "bob invokes alice's elevated writer");
        stamp(
            &prov(&w, &at, &swt).await,
            "updated",
            &alice,
            None,
            &format!("[{n}] switched frame: subject is the owner, never the invoker"),
        );

        // blob write: created and updated both recorded at creation.
        let blob = uniq("blob");
        let r = w.raw("PUT", &format!("/act/{blob}"), &bt, "application/octet-stream", vec![1, 2, 3, 4]).await;
        assert!(r.status.is_success(), "[{n}] blob write: {} {}", r.status, r.text);
        let p = prov(&w, &bt, &blob).await;
        stamp(&p, "created", &bob, None, &format!("[{n}] blob create"));
        stamp(&p, "updated", &bob, None, &format!("[{n}] blob create"));
    }
}

/// DELEG-PROVENANCE, the delegated half, and the shape rules: `actor` appears only for
/// a write made under delegation and does not stick to a later ordinary write; a grant
/// id never appears; the facet is never part of the object's representation.
/// Kills: dropping `actor`; recording the grant id (or the whole delegation record);
/// leaking `provenance` into the representation; the previous write's actor surviving.
async fn prov_delegated_write_records_the_actor_and_never_a_grant_id() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let n = b.name;
        let (alice, at, bob, bt) = pair();
        let (gid, dt) = w.grant(&at, &bob, false).await;
        let o = uniq("pd");

        // Control (passes today): the delegated token creates and writes as alice.
        let r = w
            .req(
                "PUT",
                &format!("/act/{o}"),
                Some(&dt),
                Some(json!({"k": "1", "$policy": pol("public", &format!("sub:{bob}"))})),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] delegated create: {}", r.text);

        let r = facet(&w, Some(&at), &o).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {} {}", r.status, r.text);
        let p = r.json.clone();
        stamp(&p, "created", &alice, Some(&bob), &format!("[{n}] delegated create"));
        stamp(&p, "updated", &alice, Some(&bob), &format!("[{n}] delegated create"));
        assert!(!r.text.contains(&gid), "[{n}] a grant id appeared in the facet: {}", r.text);
        assert!(!r.text.contains("grant"), "[{n}] the facet names a grant: {}", r.text);
        let created0 = p["created"].clone();

        // The representation never surfaces provenance.
        let rep = w.req("GET", &format!("/act/{o}"), Some(&at), None).await;
        assert_eq!(rep.status, StatusCode::OK);
        for banned in ["provenance", "created", "updated", "\"actor\""] {
            assert!(!rep.text.contains(banned), "[{n}] the representation surfaces `{banned}`: {}", rep.text);
        }

        // An ordinary write by bob afterwards: `updated` has NO actor; `created` keeps its.
        let r = w.req("PUT", &format!("/act/{o}"), Some(&bt), Some(json!({"k": "2"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let p = prov(&w, &at, &o).await;
        stamp(&p, "updated", &bob, None, &format!("[{n}] an ordinary write after a delegated one"));
        assert_eq!(p["created"], created0, "[{n}] `created` keeps its actor");

        // Delegated update: back to actor = bob, subject = alice.
        let r = w.req("PUT", &format!("/act/{o}"), Some(&dt), Some(json!({"k": "3"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let r = facet(&w, Some(&at), &o).await;
        stamp(&r.json, "updated", &alice, Some(&bob), &format!("[{n}] delegated update"));
        assert!(!r.text.contains(&gid), "[{n}] grant id in {}", r.text);

        // A delegated BLOB write is a mutation too.
        let blob = uniq("pdb");
        let r = w.raw("PUT", &format!("/act/{blob}"), &dt, "application/octet-stream", vec![9, 9, 9]).await;
        assert!(r.status.is_success(), "[{n}] delegated blob write: {} {}", r.status, r.text);
        let r = facet(&w, Some(&at), &blob).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        stamp(&r.json, "created", &alice, Some(&bob), &format!("[{n}] delegated blob"));
        stamp(&r.json, "updated", &alice, Some(&bob), &format!("[{n}] delegated blob"));
        assert!(!r.text.contains(&gid), "[{n}] grant id in {}", r.text);

        // Delegated `$policy` write by a read-write grant.
        let r = w
            .req("PUT", &format!("/act/{o}"), Some(&dt), Some(json!({"$policy": pol("public", &format!("sub:{bob}"))})))
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        stamp(&prov(&w, &at, &o).await, "updated", &alice, Some(&bob), &format!("[{n}] delegated $policy write"));
    }
}

/// D10: an object last written before the feature existed returns no `created` or
/// `updated` member (and is still `200`: the object is readable). Written straight to
/// the store with no provenance, which is exactly what an upgrade leaves behind. A later
/// write then records its own.
/// Kills: inventing a record for a legacy object (`updated` from a clock or the owner);
/// `404` for a readable legacy object.
async fn prov_a_pre_feature_object_has_no_members_until_it_is_written() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let n = b.name;
        let (alice, at, _bob, _bt) = pair();
        let o = uniq("legacy");
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        attrs.insert("$owner".to_string(), serde_json::Value::from(alice.clone()));
        w.store.put_attrs(&o, &attrs).expect("legacy object");
        // Control (passes today): the object is readable.
        assert_eq!(w.req("GET", &format!("/act/{o}"), Some(&at), None).await.status, StatusCode::OK);
        let p = prov(&w, &at, &o).await;
        assert!(
            p.get("created").is_none() && p.get("updated").is_none(),
            "[{n}] a legacy object has no provenance members: {p}"
        );
        let r = w.req("PUT", &format!("/act/{o}"), Some(&at), Some(json!({"k": "w"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        stamp(&prov(&w, &at, &o).await, "updated", &alice, None, &format!("[{n}] after a first post-feature write"));
    }
}

/// D10 "who may read it": read-gated by the object's own `read`, answering exactly as a
/// `GET` of the object does -- NOT manage-gated like `?meta=policy`. Controls: the
/// unknown-facet and `policy` facets behave as today.
/// Kills: gating on write/manage; skipping the gate for the delegated or anonymous
/// caller; a status that differs from the object's own refusal (an existence oracle).
async fn prov_facet_is_read_gated_exactly_like_get() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let n = b.name;
        let (_alice, at, bob, bt) = pair();
        let ct = token(&uniq("carol"));
        let (private, open, ghost) = (uniq("priv"), uniq("open"), uniq("ghost"));
        // private: read owner + bob; open: read public, write owner only.
        let r = w.req("PUT", &format!("/act/{private}"), Some(&at), Some(json!({"k": "1", "$policy": {"read": ["owner", format!("sub:{bob}")], "write": ["owner"], "delete": ["owner"]}}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let r = w
            .req(
                "PUT",
                &format!("/act/{open}"),
                Some(&at),
                Some(json!({"k": "1", "$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"]}})),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);

        // Controls (pass today): the unknown facet is 400, the policy facet works for the owner.
        assert_eq!(
            w.req("GET", &format!("/act/{private}?meta=nonsense"), Some(&at), None).await.status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(w.req("GET", &format!("/act/{private}?meta=policy"), Some(&at), None).await.status, StatusCode::OK);

        // Readers get the facet -- including a reader who cannot WRITE (so not manage-gated).
        assert_eq!(facet(&w, Some(&at), &private).await.status, StatusCode::OK, "[{n}] owner");
        let r = facet(&w, Some(&bt), &private).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] a read-only reader of the object reads its provenance: {}", r.text);
        let r = facet(&w, Some(&ct), &open).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] a stranger reads a public object's provenance: {}", r.text);
        let r = facet(&w, None, &open).await;
        let get_anon = w.req("GET", &format!("/act/{open}"), None, None).await;
        assert_eq!(r.status, get_anon.status, "[{n}] anonymous: the facet answers as GET does");

        // Non-readers get EXACTLY the object's own refusal.
        for (who, tok) in [("stranger", Some(ct.as_str())), ("anonymous", None)] {
            let g = w.req("GET", &format!("/act/{private}"), tok, None).await;
            assert_ne!(g.status, StatusCode::OK, "[{n}] control: {who} cannot read the object");
            let f = facet(&w, tok, &private).await;
            assert_eq!(f.status, g.status, "[{n}] {who}: facet {} vs GET {}: {}", f.status, g.status, f.text);
            assert_eq!(code(&f), code(&g), "[{n}] {who}: same problem code as GET");
        }
        // An absent object answers as GET does.
        let g = w.req("GET", &format!("/act/{ghost}"), Some(&at), None).await;
        let f = facet(&w, Some(&at), &ghost).await;
        assert_eq!(f.status, g.status, "[{n}] absent object: facet {} vs GET {}", f.status, g.status);

        // A delegated token reads as its subject (a GET, so read-only is no obstacle).
        let (_g, dt) = w.grant(&at, &bob, true).await;
        assert_eq!(facet(&w, Some(&dt), &private).await.status, StatusCode::OK, "[{n}] delegated read-only token");
    }
}

/// D10 "committed atomically with the write it describes": a write that fails -- a
/// precondition (`412`), a refusal (`403`/`404`), a malformed body (`400`), a verb that
/// throws -- leaves the facet byte-identical.
/// Kills: recording provenance before the write is known to commit (or outside the
/// write's lock/transaction).
async fn prov_a_failed_write_leaves_no_provenance_change() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let n = b.name;
        let (_alice, at, bob, bt) = pair();
        let ct = token(&uniq("carol"));
        let o = uniq("atom");
        let r = w.req("PUT", &format!("/act/{o}"), Some(&at), Some(json!({"k": "1", "$policy": {"read": ["public"], "write": ["owner", format!("sub:{bob}")], "delete": ["owner"]}}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let r = w.req("PUT", &format!("/act/{o}"), Some(&bt), Some(json!({"k": "2"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
        let before = prov(&w, &at, &o).await;
        stamp(&before, "updated", &bob, None, &format!("[{n}] baseline"));

        // 412: a stale precondition.
        assert_eq!(
            put_if(&w, &at, &o, Some("\"nope\""), r#"{"k":"3"}"#).await,
            StatusCode::PRECONDITION_FAILED,
            "[{n}] control: the precondition fails"
        );
        assert_eq!(prov(&w, &at, &o).await, before, "[{n}] a 412 changed provenance");
        // Refusal: a stranger may not write.
        let s = put_if(&w, &ct, &o, None, r#"{"k":"4"}"#).await;
        assert_ne!(s, StatusCode::NO_CONTENT, "[{n}] control: the stranger's write is refused");
        assert_eq!(prov(&w, &at, &o).await, before, "[{n}] a refused write changed provenance");
        // 400: a reserved system member.
        let s = put_if(&w, &at, &o, None, r#"{"k":"5","$create_time":"x"}"#).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "[{n}] control: reserved member refused");
        assert_eq!(prov(&w, &at, &o).await, before, "[{n}] a malformed write changed provenance");

        // A verb that writes and then throws: provenance moves iff the data did.
        let v = uniq("boom");
        w.obj(&at, &v).await;
        let pv = prov(&w, &at, &v).await;
        w.must_deploy(
            &at,
            &format!("{v}:run"),
            "kind=action&exec=public",
            r#"function invoke(i){ obj.set("k","x"); throw new Error("boom"); }"#,
        )
        .await;
        let r = w.hit(&at, &format!("{v}:run")).await;
        assert!(!r.status.is_success(), "[{n}] control: the verb fails: {}", r.text);
        let data_moved = w.text(&at, &v, "k").await == "x";
        let after = prov(&w, &at, &v).await;
        assert_eq!(
            after != pv,
            data_moved,
            "[{n}] provenance must move exactly when the write committed (data moved: {data_moved}): {pv} -> {after}"
        );
    }
}

// =========================================================================
// D6 a / D9 -- the actor in frames (event payloads and provenance)
// =========================================================================

/// The core scenarios, shared by the in-process and the process-isolation tests.
///
/// Plain frame: bob, holding alice's delegated token, invokes alice's action, which
/// writes `tgt`. The write's event and provenance carry actor = bob beside
/// subject = alice. Control: alice's own invocation carries no actor.
async fn core_plain_frame(p: &Pw, n: &str) {
    let w = &p.w;
    let (alice, at, bob, _bt) = pair();
    let (tgt, act) = (uniq("ft"), uniq("fa"));
    w.obj(&at, &tgt).await;
    w.obj(&at, &act).await;
    w.must_deploy(&at, &format!("{act}:run"), "kind=action&exec=public", &writer_src(&tgt)).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;

    // Control: alice's own call.
    let before = p.write_count(&tgt);
    is_ok(&w.hit(&at, &format!("{act}:run")).await, "alice's own call");
    let own = p.writes_after(&tgt, before);
    assert_eq!(own.len(), 1, "[{n}] one event for alice's write: {own:?}");
    assert_eq!(own[0]["subject"], alice.as_str(), "[{n}] {own:?}");
    assert!(own[0].get("actor").is_none(), "[{n}] control: no actor on an ordinary frame write: {own:?}");

    // Delegated.
    let before = p.write_count(&tgt);
    is_ok(&w.hit(&dt, &format!("{act}:run")).await, "delegated call");
    let ev = p.writes_after(&tgt, before);
    assert_eq!(ev.len(), 1, "[{n}] one event for the frame's write: {ev:?}");
    assert_eq!(ev[0]["subject"], alice.as_str(), "[{n}] subject keeps its meaning: {ev:?}");
    assert_eq!(
        ev[0]["actor"],
        bob.as_str(),
        "[{n}] D9: a write inside a frame the delegated request caused carries the actor: {ev:?}"
    );
    let pv = prov(w, &at, &tgt).await;
    stamp(&pv, "updated", &alice, Some(&bob), &format!("[{n}] frame write"));
}

/// The record rides the frame unchanged ACROSS a `runs_as=owner` switch: alice's
/// delegated token (actor bob) invokes carol's elevated action; carol's object records
/// `subject: carol` and the actor `bob` (ADR-0109 D10 "what it discloses"). Also through a
/// composition hop into the elevated verb.
async fn core_switched_frame(p: &Pw, n: &str) {
    let w = &p.w;
    let (_alice, at, bob, _bt) = pair();
    let (carol, ct) = {
        let c = uniq("carol");
        let t = token(&c);
        (c, t)
    };
    let (tgt, sw, hop, hopo) = (uniq("st"), uniq("sw"), uniq("hop"), uniq("hopo"));
    w.obj(&ct, &tgt).await;
    w.obj(&ct, &sw).await;
    w.must_deploy(&ct, &format!("{sw}:run"), "kind=action&runs_as=owner&exec=public", &writer_src(&tgt)).await;
    // The hop is alice's plain action composing into carol's elevated one.
    w.obj(&at, &hopo).await;
    w.must_deploy(
        &at,
        &format!("{hop}:run"),
        &format!("kind=action&exec=public&calls={sw}:run"),
        &format!(r#"function invoke(i){{ return compose("{sw}:run",""); }}"#),
    )
    .await;
    let (_g, dt) = w.grant(&at, &bob, false).await;

    // Controls: alice's own (non-delegated) calls, direct and through the hop.
    let before = p.write_count(&tgt);
    is_ok(&w.hit(&at, &format!("{sw}:run")).await, "alice's own direct call");
    is_ok(&w.hit(&at, &format!("{hop}:run")).await, "alice's own hop");
    let own = p.writes_after(&tgt, before);
    assert_eq!(own.len(), 2, "[{n}] {own:?}");
    for e in &own {
        assert_eq!(e["subject"], carol.as_str(), "[{n}] a switched frame writes as its owner: {e}");
        assert!(e.get("actor").is_none(), "[{n}] control: no actor: {e}");
    }
    let pv = prov(w, &ct, &tgt).await;
    stamp(&pv, "updated", &carol, None, &format!("[{n}] control, switched frame"));

    // Delegated, direct.
    let before = p.write_count(&tgt);
    is_ok(&w.hit(&dt, &format!("{sw}:run")).await, "delegated direct");
    let ev = p.writes_after(&tgt, before);
    assert_eq!(ev.len(), 1, "[{n}] {ev:?}");
    assert_eq!(ev[0]["subject"], carol.as_str(), "[{n}] subject is the principal the write ran as: {ev:?}");
    assert_eq!(ev[0]["actor"], bob.as_str(), "[{n}] the record is unchanged across a runs_as switch: {ev:?}");
    stamp(&prov(w, &ct, &tgt).await, "updated", &carol, Some(&bob), &format!("[{n}] delegated, switched frame"));

    // Delegated, through a composition hop into the elevated verb.
    let before = p.write_count(&tgt);
    is_ok(&w.hit(&dt, &format!("{hop}:run")).await, "delegated hop");
    let ev = p.writes_after(&tgt, before);
    assert_eq!(ev.len(), 1, "[{n}] {ev:?}");
    assert_eq!(ev[0]["subject"], carol.as_str(), "[{n}] {ev:?}");
    assert_eq!(ev[0]["actor"], bob.as_str(), "[{n}] the record rides a composition hop and a switch: {ev:?}");
}

/// A STAMPED elevated frame (D6 c): bob deploys an elevated action under delegation;
/// whoever triggers it later -- bob's own bearer, or anonymous -- runs it with the
/// stamp's actor (the agent cannot launder its acts into acts with no actor). Control:
/// alice's own elevated action, triggered the same way, carries none.
async fn core_stamped_frame(p: &Pw, n: &str) {
    let w = &p.w;
    let (alice, at, bob, bt) = pair();
    let (tgt, st, ctl) = (uniq("kt"), uniq("ks"), uniq("kc"));
    w.obj(&at, &tgt).await;
    w.obj(&at, &st).await;
    w.obj(&at, &ctl).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(&dt, &format!("{st}:run"), "kind=action&runs_as=owner&exec=public", &writer_src(&tgt)).await;
    w.must_deploy(&at, &format!("{ctl}:run"), "kind=action&runs_as=owner&exec=public", &writer_src(&tgt)).await;
    // Control: the unstamped verb, by bob's own bearer.
    let before = p.write_count(&tgt);
    is_ok(&w.hit(&bt, &format!("{ctl}:run")).await, "bob invokes alice's own elevated verb");
    let own = p.writes_after(&tgt, before);
    assert_eq!(own.len(), 1, "[{n}] {own:?}");
    assert_eq!(own[0]["subject"], alice.as_str(), "[{n}] {own:?}");
    assert!(own[0].get("actor").is_none(), "[{n}] control: an unstamped elevated verb carries no actor: {own:?}");

    for (who, tok) in [("bob's own bearer", Some(bt.as_str())), ("an anonymous caller", None)] {
        let before = p.write_count(&tgt);
        let r = w.req("POST", &format!("/act/{st}:run"), tok, Some(json!({}))).await;
        is_ok(&r, who);
        let ev = p.writes_after(&tgt, before);
        assert_eq!(ev.len(), 1, "[{n}] {who}: {ev:?}");
        assert_eq!(ev[0]["subject"], alice.as_str(), "[{n}] {who}: the stamped frame runs as its owner: {ev:?}");
        assert_eq!(ev[0]["actor"], bob.as_str(), "[{n}] {who}: the stamp's actor rides the frame: {ev:?}");
        stamp(&prov(w, &at, &tgt).await, "updated", &alice, Some(&bob), &format!("[{n}] {who}"));
    }
}

async fn prov_event_actor_for_a_delegated_invoke_that_writes() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        core_plain_frame(&p, b.name).await;
    }
}

async fn prov_the_record_is_unchanged_across_a_runs_as_switch() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        core_switched_frame(&p, b.name).await;
    }
}

async fn prov_a_stamped_elevated_frame_carries_the_stamps_actor() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        core_stamped_frame(&p, b.name).await;
    }
}

/// Worker-wire round trip (D6 a "the process-isolation worker's wire format gains the
/// record"): the same three cores with the frame executing in a worker process. The
/// worker's events are republished to the parent's bus, and its store writes go to the
/// shared fs store, so a worker that did not receive the record shows no actor in either.
/// Kills: the spawn envelope/`WorkerRequest` dropping the record; the worker not
/// restoring it onto the frame; the stamp's actor lost on the wire.
async fn prov_frames_under_process_isolation() {
    let Some(p) = Pw::process() else {
        return;
    };
    core_plain_frame(&p, "process").await;
    core_switched_frame(&p, "process").await;
    core_stamped_frame(&p, "process").await;
}

/// D6 a: "A hook fired by a delegated write still runs under its registrant's
/// authority, never the writer's. It carries the actor, and so do hook-to-write-to-hook
/// chains." Hook A (alice's, on the delegated PUT's collection) writes `q`; hook B (on
/// `q`) writes `rec`. Both writes publish `subject` = alice (the registrant) and
/// `actor` = bob, and both objects record the actor. Control: alice's own PUT does the
/// same with no actor anywhere.
/// Kills: clearing the record around `fire_hook`; the chain's second hop dropping it.
async fn prov_hooks_and_hook_chains_carry_the_actor() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (c, q, rec) = (uniq("hc"), uniq("hq"), uniq("hrec"));
        w.obj(&at, &q).await;
        w.obj(&at, &rec).await;
        w.must_deploy(
            &at,
            &format!("{c}/{{id}}:onCreate"),
            "kind=action",
            &format!(r#"function invoke(i){{ obj.setAt("{q}","k",obj.path()); return "ok"; }}"#),
        )
        .await;
        w.must_deploy(
            &at,
            &format!("{q}:onChange"),
            "kind=action",
            &format!(r#"function invoke(i){{ obj.setAt("{rec}","k",String(i)); return "ok"; }}"#),
        )
        .await;
        let (_g, dt) = w.grant(&at, &bob, false).await;

        // Control: alice's own write fires the chain; no actor on either hop.
        let (bq, br) = (p.write_count(&q), p.write_count(&rec));
        let r = w.req("PUT", &format!("/act/{c}/own"), Some(&at), Some(json!({"v": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let (eq, er) = (p.writes_after(&q, bq), p.writes_after(&rec, br));
        assert!(!eq.is_empty() && !er.is_empty(), "[{n}] control: the chain fires: q={eq:?} rec={er:?}");
        for e in eq.iter().chain(er.iter()) {
            assert_eq!(e["subject"], alice.as_str(), "[{n}] a hook writes as its registrant: {e}");
            assert!(e.get("actor").is_none(), "[{n}] control: no actor: {e}");
        }

        // Delegated.
        let (bq, br) = (p.write_count(&q), p.write_count(&rec));
        let r = w.req("PUT", &format!("/act/{c}/dg"), Some(&dt), Some(json!({"v": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let (eq, er) = (p.writes_after(&q, bq), p.writes_after(&rec, br));
        assert!(!eq.is_empty() && !er.is_empty(), "[{n}] the chain fires: q={eq:?} rec={er:?}");
        for (hop, evs) in [("hook A's write", &eq), ("hook B's write (the chain)", &er)] {
            for e in evs {
                assert_eq!(e["subject"], alice.as_str(), "[{n}] {hop} runs as the registrant: {e}");
                assert_eq!(e["actor"], bob.as_str(), "[{n}] {hop} carries the actor: {e}");
            }
        }
        stamp(&prov(w, &at, &q).await, "updated", &alice, Some(&bob), &format!("[{n}] hook A's object"));
        stamp(&prov(w, &at, &rec).await, "updated", &alice, Some(&bob), &format!("[{n}] hook B's object"));
    }
}

/// D6 a/b: a schedule created by a delegated request fires as the registrant's
/// attenuated authority AND carries the actor; an ordinary schedule's firing does not.
/// Both fire in the same sweep, against different targets, so neither can borrow the
/// other's label.
/// Kills: the firing path building its frame without the stored registration's actor.
async fn prov_a_registration_firing_carries_the_actor() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (own_t, own_a, dg_t, dg_a) = (uniq("ot"), uniq("oa"), uniq("dt"), uniq("da"));
        for o in [&own_t, &own_a, &dg_t, &dg_a] {
            w.obj(&at, o).await;
        }
        w.must_deploy(&at, &format!("{own_a}:run"), "kind=action&exec=public", &writer_src(&own_t)).await;
        w.must_deploy(&at, &format!("{dg_a}:run"), "kind=action&exec=public", &writer_src(&dg_t)).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.schedule(&at, &format!("{own_a}:run")).await;
        w.schedule(&dt, &format!("{dg_a}:run")).await;
        // The setup `PUT`s above published their own `onCreate` events (alice's, no
        // actor); only the firings' writes are under test, so count past them.
        let (b_own, b_dg) = (p.write_count(&own_t), p.write_count(&dg_t));
        w.sweep().await;
        let (own, dg) = (p.writes_after(&own_t, b_own), p.writes_after(&dg_t, b_dg));
        assert!(!own.is_empty() && !dg.is_empty(), "[{n}] both schedules fire: {own:?} / {dg:?}");
        for e in &own {
            assert_eq!(e["subject"], alice.as_str(), "[{n}] {e}");
            assert!(e.get("actor").is_none(), "[{n}] control: an ordinary schedule's firing carries no actor: {e}");
        }
        for e in &dg {
            assert_eq!(e["subject"], alice.as_str(), "[{n}] the firing runs as the subject: {e}");
            assert_eq!(e["actor"], bob.as_str(), "[{n}] D6 b: the firing carries the actor: {e}");
        }
        stamp(&prov(w, &at, &dg_t).await, "updated", &alice, Some(&bob), &format!("[{n}] registration firing"));
        stamp(&prov(w, &at, &own_t).await, "updated", &alice, None, &format!("[{n}] control firing"));
    }
}

// =========================================================================
// D6 a, last bullet -- asynchronous operations (follow-up commit)
// =========================================================================

/// `POST` an action with `Prefer: respond-async`; returns the operation's id.
async fn start_op(w: &W, tok: &str, route: &str) -> String {
    let rq = Request::builder()
        .method("POST")
        .uri(format!("/act/{route}"))
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("prefer", "respond-async")
        .body(Body::from("{}"))
        .expect("request");
    let resp = crate::grants::test_router(&w.st).oneshot(rq).await.expect("response");
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "respond-async start");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let v: Value = serde_json::from_slice(&bytes).expect("202 body");
    v["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string()
}

/// Poll `/operations/<id>` as `tok` until `done` (30 s).
async fn finish_op(w: &W, tok: &str, id: &str) -> Value {
    for _ in 0..300 {
        let r = w.req("GET", &format!("/operations/{id}"), Some(tok), None).await;
        if r.json["done"] == true {
            return r.json;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("operation {id} never finished");
}

/// D6 a: "An asynchronous operation started under delegation completes under the bounds
/// captured when it started, and carries the actor." The operation spins, the grant is
/// DELETED while it is in flight (before its write), and the write still commits as the
/// captured subject, publishes `actor` = bob and records the actor in the facet. Control:
/// an ordinary async operation of alice's publishes and records no actor.
/// (The race between the revoke and the spin is benign for the assertions: if the spin
/// finishes first the op simply completed under the live grant; what must hold either way
/// is success + actor.)
/// Kills: the continuation dropping the record (`start_async` carrying only a bool);
/// re-checking liveness at completion; the actor lost between kickoff and continuation.
async fn prov_an_async_operation_started_under_delegation_carries_the_actor() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (tgt, act) = (uniq("at"), uniq("aa"));
        w.obj(&at, &tgt).await;
        w.obj(&at, &act).await;
        let src = format!(
            r#"function invoke(i){{ for(var k=0;k<400000;k++){{}} var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.setAt("{tgt}","k",String(n)); return String(n); }}"#
        );
        w.must_deploy(&at, &format!("{act}:run"), "kind=action&exec=public", &src).await;

        // Control: alice's own async operation.
        let before = p.write_count(&tgt);
        let id = start_op(w, &at, &format!("{act}:run")).await;
        let done = finish_op(w, &at, &id).await;
        assert!(done.get("error").is_none(), "[{n}] control op failed: {done}");
        let own = p.writes_after(&tgt, before);
        assert_eq!(own.len(), 1, "[{n}] {own:?}");
        assert_eq!(own[0]["subject"], alice.as_str(), "[{n}] {own:?}");
        assert!(own[0].get("actor").is_none(), "[{n}] control: no actor: {own:?}");

        // Delegated: start, revoke mid-flight, complete.
        let (g, dt) = w.grant(&at, &bob, false).await;
        let before = p.write_count(&tgt);
        let id = start_op(w, &dt, &format!("{act}:run")).await;
        w.kill(&at, &g).await;
        let done = finish_op(w, &at, &id).await;
        assert!(done.get("error").is_none(), "[{n}] the op completes under the bounds captured at start: {done}");
        let ev = p.writes_after(&tgt, before);
        assert_eq!(ev.len(), 1, "[{n}] {ev:?}");
        assert_eq!(ev[0]["subject"], alice.as_str(), "[{n}] {ev:?}");
        assert_eq!(ev[0]["actor"], bob.as_str(), "[{n}] D6 a: the async write carries the actor: {ev:?}");
        stamp(&prov(w, &at, &tgt).await, "updated", &alice, Some(&bob), &format!("[{n}] async write"));
    }
}

// =========================================================================
// Gaps found by mutation: paths no test above reached
// =========================================================================

/// D10: the bound instance's OWN write -- the buffered `object.set` commit
/// (`persist_object_data`, default) and the atomic-invocation batch
/// (`persist_atomic`) -- is a committed mutation and records subject and actor.
/// Kills: dropping the stamp from either commit path.
async fn prov_a_verbs_own_bound_write_records_subject_and_actor() {
    for atomic in [false, true] {
        for b in bk() {
            let Some(p) = Pw::with_atomic(b.store.clone(), atomic) else {
                return;
            };
            let n = format!("{}{}", b.name, if atomic { "+atomic" } else { "" });
            let w = &p.w;
            let (alice, at, bob, _bt) = pair();
            let (a, tgt) = (uniq("ba"), uniq("bt"));
            w.obj(&at, &a).await;
            w.obj(&at, &tgt).await;
            w.must_deploy(&at, &format!("{a}:run"), "kind=action&exec=public", &writer_src(&tgt)).await;
            let (_g, dt) = w.grant(&at, &bob, false).await;

            // Control: an ordinary invocation records the subject and no actor.
            let r = w.hit(&at, &format!("{a}:run")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
            stamp(&prov(w, &at, &a).await, "updated", &alice, None, &format!("[{n}] control: bound write"));

            // Delegated: the subject is alice, the actor bob.
            let r = w.hit(&dt, &format!("{a}:run")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
            stamp(&prov(w, &at, &a).await, "updated", &alice, Some(&bob), &format!("[{n}] delegated bound write"));
            stamp(&prov(w, &at, &tgt).await, "updated", &alice, Some(&bob), &format!("[{n}] delegated foreign write"));
        }
    }
}

/// D6 a: a hook DEPLOYED under delegation is stamped; when it fires for an ORDINARY
/// write (no actor on the writer) its frame still carries the stamp's actor.
/// Kills: `fire_hook` not taking the live stamp's actor.
async fn prov_a_stamped_hook_carries_the_stamps_actor_for_an_ordinary_write() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (c, mark) = (uniq("sh"), uniq("sm"));
        w.obj(&at, &mark).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&dt, &format!("{c}/{{id}}:onCreate"), "kind=action", &hook_src(&mark)).await;
        let before = p.write_count(&mark);
        let r = w.req("PUT", &format!("/act/{c}/a"), Some(&at), Some(json!({"v": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let evs = p.writes_after(&mark, before);
        assert!(!evs.is_empty(), "[{n}] the stamped hook fires");
        for e in &evs {
            assert_eq!(e["subject"], alice.as_str(), "[{n}] {e}");
            assert_eq!(e["actor"], bob.as_str(), "[{n}] a stamped hook carries the stamp's actor: {e}");
        }
        stamp(&prov(w, &at, &mark).await, "updated", &alice, Some(&bob), &format!("[{n}] stamped hook's object"));
    }
}

/// D10: the record is system-owned -- a client write of `$provenance` is refused as
/// any reserved field, and a refused write moves nothing.
/// Kills: admitting `$provenance` through the data plane.
async fn prov_a_client_cannot_write_the_record() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, _bob, _bt) = pair();
        let o = uniq("cw");
        w.obj(&at, &o).await;
        let r = w
            .req(
                "PUT",
                &format!("/act/{o}"),
                Some(&at),
                Some(json!({"$provenance": "{\"updated\":{\"subject\":\"mallory\"}}"})),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {}", r.text);
        stamp(&prov(w, &at, &o).await, "updated", &alice, None, &format!("[{n}] unmoved"));
    }
}

/// D6 a: a delegated POST carrying an `Idempotency-Key` takes the replay-guarded edge
/// (`invoke_action`'s keyed branch); its frame carries the actor all the same.
/// Kills: that branch building its executor call without the record.
async fn prov_a_keyed_action_carries_the_actor() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (a, tgt) = (uniq("ka"), uniq("kt"));
        w.obj(&at, &a).await;
        w.obj(&at, &tgt).await;
        w.must_deploy(&at, &format!("{a}:run"), "kind=action&exec=public", &writer_src(&tgt)).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let rq = Request::builder()
            .method("POST")
            .uri(format!("/act/{a}:run"))
            .header(header::AUTHORIZATION, format!("Bearer {dt}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", uniq("idem"))
            .body(Body::from("{}"))
            .expect("request");
        let resp = crate::grants::test_router(&w.st).oneshot(rq).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK, "[{n}]");
        stamp(&prov(w, &at, &tgt).await, "updated", &alice, Some(&bob), &format!("[{n}] keyed delegated action"));
    }
}

/// D6 a: a NATIVE (host-implemented) verb's frame carries the record, so its writes
/// record the actor too.
/// Kills: `invoke_native` running its handler outside the frame's write scope.
async fn prov_a_native_verbs_writes_carry_the_actor() {
    for b in bk() {
        // A unique object per run: the PostgreSQL store outlives the test.
        let nat = uniq("natw");
        let route = format!("{nat}:write");
        let setup = |exec: &WasmtimeExecutor| {
            let h: crate::wasm_exec::NativeHandler = Arc::new(|ctx| {
                ctx.set("n", "1")?;
                Ok(b"ok".to_vec())
            });
            let mut spec = crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Action,
                crate::policy::Policy::default_for("anonymous"),
            );
            spec.produces = Some("text/plain".into());
            spec.granted_data = true;
            exec.register_native_verb(&route, spec, h);
        };
        let Some(p) = Pw::with_setup(b.store.clone(), false, setup) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        w.obj(&at, &nat).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let r = w.hit(&dt, &route).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        stamp(&prov(w, &at, &nat).await, "updated", &alice, Some(&bob), &format!("[{n}] native verb's write"));
    }
}

// =========================================================================
// Fix round 1 (B1): the host-owned record never counts against the object caps
// =========================================================================

/// An object of `1023` properties (`p0..p1022`) plus `$owner`: exactly the key cap as a
/// user counts it. Returns after asserting the first write landed.
async fn at_key_cap(w: &W, tok: &str, name: &str) {
    at_key_cap_n(w, tok, name, 1023).await;
}

async fn at_key_cap_n(w: &W, tok: &str, name: &str, props: usize) {
    let body: serde_json::Map<String, Value> = (0..props).map(|i| (format!("p{i}"), json!("v"))).collect();
    let r = w.req("PUT", &format!("/act/{name}"), Some(tok), Some(Value::Object(body))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{name} at the key cap: {}", r.text);
}

const REWRITER: &str = r#"function invoke(i){ obj.set("p0", String(i)); return "ok"; }"#;

/// B1: an object at the documented key cap stays writable, by every write kind. Before
/// the fix the first write stored 1025 keys (the record added after the check) and every
/// later write was refused 413. Each step writes TWICE.
/// Kills: the record counted by `check_object_size`.
async fn prov_an_object_at_the_key_cap_stays_writable() {
    for atomic in [false, true] {
        for b in bk() {
            let Some(p) = Pw::with_atomic(b.store.clone(), atomic) else {
                return;
            };
            let n = format!("{}{}", b.name, if atomic { "+atomic" } else { "" });
            let w = &p.w;
            let (_alice, at, _bob, _bt) = pair();
            let (dp, bound, foreign, drv) = (uniq("cd"), uniq("cb"), uniq("cf"), uniq("cv"));
            for o in [&dp, &bound, &foreign] {
                at_key_cap(w, &at, o).await;
            }
            // Data-plane PUT of an existing key, twice.
            for k in 0..2 {
                let r = w.req("PUT", &format!("/act/{dp}"), Some(&at), Some(json!({"p0": format!("w{k}")}))).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] data-plane write {k} at the cap: {}", r.text);
            }
            // The bound instance's own `object.set` (buffered, or the atomic batch), twice.
            w.must_deploy(&at, &format!("{bound}:run"), "kind=action&exec=public", REWRITER).await;
            for k in 0..2 {
                let r = w.hit(&at, &format!("{bound}:run")).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] bound object.set {k} at the cap: {}", r.text);
            }
            // A foreign `set-at`, twice.
            w.obj(&at, &drv).await;
            w.must_deploy(
                &at,
                &format!("{drv}:run"),
                "kind=action&exec=public",
                &format!(r#"function invoke(i){{ obj.setAt("{foreign}","p0","x"); return "ok"; }}"#),
            )
            .await;
            for k in 0..2 {
                let r = w.hit(&at, &format!("{drv}:run")).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] set-at {k} at the cap: {}", r.text);
            }
            // A `$policy` write by the owner, twice (the policy is itself a user-visible key:
            // 1022 properties + `$owner` + `$policy` = the cap).
            let pol = uniq("cp");
            at_key_cap_n(w, &at, &pol, 1022).await;
            for k in 0..3 {
                let r = w
                    .req(
                        "PUT",
                        &format!("/act/{pol}"),
                        Some(&at),
                        Some(json!({"$policy": {"write": ["owner"], "read": ["owner"]}, "p1": format!("{k}")})),
                    )
                    .await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] $policy write {k} at the cap: {}", r.text);
            }
            // Over the cap by one USER key is still refused (the cap did not move).
            let r = w.req("PUT", &format!("/act/{dp}"), Some(&at), Some(json!({"extra": "x"}))).await;
            assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "[{n}] the documented cap still binds: {}", r.text);
        }
    }
}

/// B1, bytes: one property sized just under the byte cap; a rewrite must still land.
/// Kills: the record counted by the byte cap.
async fn prov_an_object_at_the_byte_cap_stays_writable() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, _bob, _bt) = pair();
        let o = uniq("cy");
        // What a user counts: `$owner` + the subject, `small` + its 1-byte value, `big` +
        // its value. Size `big` so the total sits 20 bytes under the cap -- far less than
        // the record's own size, so a count that included it would refuse the rewrite.
        let used = "$owner".len() + alice.len() + "small".len() + 1 + "big".len();
        let big = "x".repeat(1024 * 1024 - 20 - used);
        for k in 0..2 {
            let r = w
                .req("PUT", &format!("/act/{o}"), Some(&at), Some(json!({"big": big.clone(), "small": format!("{k}")})))
                .await;
            assert_eq!(
                r.status,
                if k == 0 { StatusCode::CREATED } else { StatusCode::NO_CONTENT },
                "[{n}] write {k} just under the byte cap: {}",
                r.text
            );
        }
    }
}

/// B1: the record never surfaces to a user -- not in the representation, not to a verb's
/// `obj.get`, not in the event payload -- which is what makes excluding it from the caps
/// safe.
/// Kills: the record leaking into a representation / a verb's view.
async fn prov_the_record_never_surfaces_outside_the_facet() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (_alice, at, _bob, _bt) = pair();
        let (o, v) = (uniq("sf"), uniq("sv"));
        let r = w.req("PUT", &format!("/act/{o}"), Some(&at), Some(json!({"k": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let g = w.req("GET", &format!("/act/{o}"), Some(&at), None).await;
        assert!(!g.text.contains("provenance"), "[{n}] representation: {}", g.text);
        w.obj(&at, &v).await;
        w.must_deploy(
            &at,
            &format!("{v}:peek"),
            "kind=action&exec=public",
            &format!(r#"function invoke(i){{ var x = obj.getAt("{o}","$provenance"); return x === null || x === undefined ? "none" : "leak:"+x; }}"#),
        )
        .await;
        let r = w.hit(&at, &format!("{v}:peek")).await;
        assert!(!r.text.contains("leak:"), "[{n}] a verb read the record: {}", r.text);
        for e in p.events(&o) {
            assert!(!e.to_string().contains("provenance"), "[{n}] event payload: {e}");
        }
    }
}

/// M3 / D10: `subject` has the event payload's meaning -- the member is OMITTED for an
/// anonymous write (the event's `subject` is null), and a principal whose subject is
/// literally `anonymous` is refused (restact#276: reserved), so it cannot be confused with it.
/// Kills: recording `principal.label()` (which renders both as "anonymous").
async fn prov_an_anonymous_write_has_no_subject_and_a_user_named_anonymous_is_refused() {
    for b in bk() {
        let (Some(p), Some(pn)) = (Pw::anonymous_mode(b.store.clone()), Pw::new(b.store.clone())) else {
            return;
        };
        let (n, w, wn) = (b.name, &p.w, &pn.w);
        let (anon, named) = (uniq("an"), uniq("nm"));
        let r = w.req("PUT", &format!("/act/{anon}"), None, Some(json!({"k": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] anonymous create: {}", r.text);
        let f = facet(w, None, &anon).await;
        assert_eq!(f.status, StatusCode::OK, "[{n}] {}", f.text);
        for m in ["created", "updated"] {
            let mem = f.json[m].as_object().unwrap_or_else(|| panic!("[{n}] {m} is an object: {}", f.text));
            assert!(!mem.contains_key("subject"), "[{n}] an anonymous write has no subject: {}", f.text);
            assert!(mem.contains_key("at"), "[{n}] {}", f.text);
        }
        // A principal whose subject is literally "anonymous" is told apart from the
        // anonymous principal by being REFUSED (restact#276: the subject is reserved), so
        // no record can carry it; an ordinary subject records itself.
        let tok = token("anonymous");
        let r = wn.req("PUT", &format!("/act/{named}"), Some(&tok), Some(json!({"k": "1"}))).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] named-anonymous create: {}", r.text);
        let g = wn.req("GET", &format!("/act/{named}"), Some(&token("alice")), None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] the refused create left an object: {}", g.text);
        let tok = token("alice");
        let r = wn.req("PUT", &format!("/act/{named}"), Some(&tok), Some(json!({"k": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control: an ordinary subject creates: {}", r.text);
        let rec = prov(wn, &tok, &named).await;
        stamp(&rec, "created", "alice", None, &format!("[{n}] an ordinary subject"));
    }
}

/// M2 / D6 b: liveness and the actor a firing carries come from ONE read of the grant, so
/// a store error can never produce a live firing with no actor: the firing is skipped
/// (fail closed, as the switch check is), and when the grant reads again it fires WITH
/// its actor.
/// Kills: a second, error-swallowing read of the grant for the actor.
async fn prov_a_firing_never_runs_without_its_actor() {
    use crate::tests::grants_exchange_tests::HookStore;
    use std::sync::atomic::Ordering as O;
    for b in bk() {
        if !have_runner() {
            return;
        }
        let hs = HookStore::new(b.store.clone());
        let store: Arc<dyn Store> = hs.clone();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let bus = exec.event_bus();
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let p = Pw { w: W::from(finish(st, &store), store, None), bus };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (t, a) = (uniq("ft"), uniq("fa"));
        w.obj(&at, &t).await;
        w.obj(&at, &a).await;
        w.must_deploy(&at, &format!("{a}:run"), "kind=action&exec=public", &writer_src(&t)).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.schedule(&dt, &format!("{a}:run")).await;
        let before = p.write_count(&t);
        hs.fail.store(true, O::SeqCst);
        w.sweep().await;
        hs.fail.store(false, O::SeqCst);
        assert_eq!(
            p.write_count(&t),
            before,
            "[{n}] an unreadable grant: the firing is skipped, not run without its actor"
        );
        w.sweep().await;
        let evs = p.writes_after(&t, before);
        assert!(!evs.is_empty(), "[{n}] readable again: it fires");
        for e in &evs {
            assert_eq!(e["subject"], alice.as_str(), "[{n}] {e}");
            assert_eq!(e["actor"], bob.as_str(), "[{n}] the firing carries its actor: {e}");
        }
    }
}

/// M1 / D6 a: the actor a frame's write records is the FRAME's, restored on exit -- an
/// outer frame's own write made AFTER a stamped inner hop returns must not inherit the
/// stamp's actor (the thread-local scope's restore), and concurrent requests on the
/// blocking pool must not leak an actor to each other or to later requests on a reused
/// thread. Each round runs three requests at once on fresh targets: alice's own verb
/// composing a stamped elevated verb then writing its own target (no actor expected),
/// bob's delegated writer (actor bob), and alice's own writer (no actor).
/// Kills: the `REQUEST_ACTOR` restore becoming a no-op; the frame write scope reading a
/// stale thread value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prov_a_frames_actor_is_restored_after_a_stamped_hop_and_never_leaks() {
    for b in bk() {
        let Some(p) = Pw::new(b.store.clone()) else {
            return;
        };
        let (n, w) = (b.name, &p.w);
        let (alice, at, bob, _bt) = pair();
        let (_g, dt) = w.grant(&at, &bob, false).await;
        for round in 0..6 {
            let (door_t, outer_t, dg_t, own_t) = (uniq("rd"), uniq("ro"), uniq("rg"), uniq("rw"));
            let (door, outer, dgv, ownv) = (uniq("rdv"), uniq("rov"), uniq("rgv"), uniq("rwv"));
            for o in [&door_t, &outer_t, &dg_t, &own_t, &door, &outer, &dgv, &ownv] {
                w.obj(&at, o).await;
            }
            // The stamped elevated verb: deployed under delegation (actor bob).
            w.must_deploy(&dt, &format!("{door}:run"), "kind=action&runs_as=owner&exec=public", &writer_src(&door_t))
                .await;
            // Alice's own verb: compose the stamped one, THEN write its own target.
            let outer_src = format!(
                r#"function invoke(i){{ compose("{door}:run",""); obj.setAt("{outer_t}","k","after"); return "ok"; }}"#
            );
            w.must_deploy(
                &at,
                &format!("{outer}:run"),
                &format!("kind=action&exec=public&calls={door}:run"),
                &outer_src,
            )
            .await;
            w.must_deploy(&at, &format!("{dgv}:run"), "kind=action&exec=public", &writer_src(&dg_t)).await;
            w.must_deploy(&at, &format!("{ownv}:run"), "kind=action&exec=public", &writer_src(&own_t)).await;
            let (c0, c1, c2) = (p.write_count(&outer_t), p.write_count(&dg_t), p.write_count(&own_t));
            let (ro, rg, rw) = (format!("{outer}:run"), format!("{dgv}:run"), format!("{ownv}:run"));
            let (r0, r1, r2) = tokio::join!(w.hit(&at, &ro), w.hit(&dt, &rg), w.hit(&at, &rw));
            for (r, what) in [(&r0, "outer"), (&r1, "delegated"), (&r2, "own")] {
                assert_eq!(r.status, StatusCode::OK, "[{n}] round {round} {what}: {}", r.text);
            }
            // Alice's outer frame: no actor on its own write, in the event or the record.
            let ev = p.writes_after(&outer_t, c0);
            assert!(!ev.is_empty(), "[{n}] round {round}: outer wrote");
            for e in &ev {
                assert!(
                    e.get("actor").is_none(),
                    "[{n}] round {round}: the outer frame inherited the inner hop's actor: {e}"
                );
            }
            stamp(&prov(w, &at, &outer_t).await, "updated", &alice, None, &format!("[{n}] round {round} outer"));
            // The stamped hop itself carried bob.
            stamp(&prov(w, &at, &door_t).await, "updated", &alice, Some(&bob), &format!("[{n}] round {round} door"));
            // The siblings: bob's carries bob, alice's carries nothing.
            for e in p.writes_after(&dg_t, c1) {
                assert_eq!(e["actor"], bob.as_str(), "[{n}] round {round}: {e}");
            }
            for e in p.writes_after(&own_t, c2) {
                assert!(e.get("actor").is_none(), "[{n}] round {round}: an ordinary request picked up an actor: {e}");
            }
            stamp(&prov(w, &at, &own_t).await, "updated", &alice, None, &format!("[{n}] round {round} own"));
        }
    }
}

/// ADR-0111 D8 item 7. An operator `admin-reown` of an object is a committed `$owner`
/// mutation: the facet's `updated.subject` is the operator and it carries no `actor`;
/// `created` is untouched. Kills: `reown_blocking` writing the new owner without stamping.
async fn prov_an_operator_reown_stamps_the_operator() {
    for b in bk() {
        let n = b.name;
        if !have_runner() {
            return;
        }
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let op = uniq("op");
        let st = crate::tests::http_tests::with_reown_policy(st, &[&format!("sub:{op}")]);
        let w = W::from(finish(st, &b.store), b.store.clone(), None);
        let (alice, at, _bob, _bt) = pair();
        let carol = uniq("carol");
        let name = uniq("pr");
        w.obj(&at, &name).await;
        let before = prov(&w, &at, &name).await;
        assert_eq!(before["updated"]["subject"], json!(alice), "[{n}] control: alice wrote it");
        let r = w
            .req("POST", "/admin/reown", Some(&token(&op)), Some(json!({"from": alice, "to": carol, "path": name})))
            .await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        let after = prov(&w, &token(&carol), &name).await;
        assert_eq!(after["updated"]["subject"], json!(op), "[{n}] the operator is the updater: {after}");
        assert!(after["updated"].get("actor").is_none(), "[{n}] no actor on an operator write: {after}");
        assert_eq!(after["created"]["subject"], json!(alice), "[{n}] created is unchanged: {after}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn prov_core_mutation_and_facet_gating() {
    crate::tests::test_support::run_async_cases!(
        prov_records_every_committed_mutation_kind,
        prov_delegated_write_records_the_actor_and_never_a_grant_id,
        prov_a_pre_feature_object_has_no_members_until_it_is_written,
        prov_facet_is_read_gated_exactly_like_get,
        prov_a_failed_write_leaves_no_provenance_change,
        prov_event_actor_for_a_delegated_invoke_that_writes,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prov_runs_as_isolation_hooks_and_registrations() {
    crate::tests::test_support::run_async_cases!(
        prov_the_record_is_unchanged_across_a_runs_as_switch,
        prov_a_stamped_elevated_frame_carries_the_stamps_actor,
        prov_frames_under_process_isolation,
        prov_hooks_and_hook_chains_carry_the_actor,
        prov_a_registration_firing_carries_the_actor,
        prov_an_async_operation_started_under_delegation_carries_the_actor,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prov_bound_write_stamps_keyed_and_native_verbs() {
    crate::tests::test_support::run_async_cases!(
        prov_a_verbs_own_bound_write_records_subject_and_actor,
        prov_a_stamped_hook_carries_the_stamps_actor_for_an_ordinary_write,
        prov_a_client_cannot_write_the_record,
        prov_a_keyed_action_carries_the_actor,
        prov_a_native_verbs_writes_carry_the_actor,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prov_caps_visibility_anonymous_and_reown() {
    crate::tests::test_support::run_async_cases!(
        prov_an_object_at_the_key_cap_stays_writable,
        prov_an_object_at_the_byte_cap_stays_writable,
        prov_the_record_never_surfaces_outside_the_facet,
        prov_an_anonymous_write_has_no_subject_and_a_user_named_anonymous_is_refused,
        prov_a_firing_never_runs_without_its_actor,
        prov_an_operator_reown_stamps_the_operator,
    );
}
