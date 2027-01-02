//! ADR-0173 D1, D4, D5, D8, D11: what a verb reads through the `identity` interface.
//!
//! Compiled as a child of [`super`] (`delegation_stamp_tests`), reusing its world (`W`, `bk`, `finish`,
//! `pair`). Every expected pairwise value is `pw(store, owner, caller)` under the executor's own key, never
//! a shape check alone, and each cell keeps a control (a different owner, a different caller, the real name)
//! that a constant or the wrong frame's owner would fail. One filter selects the file:
//! `cargo test -p restactd --lib idpw_`. Every cell runs in process and under `RESTACT_ISOLATION=process`.

use super::*;
use crate::identity::IdentityConfig;
use crate::tests::grants_tests::token_with;
use crate::tests::test_support::{assert_pairwise_shape, pw};

// ---- worlds ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// The default: a key, nothing disclosed.
    Pairwise,
    /// Pairwise, with `dept` on the claim allow-list.
    Claims,
    /// `RESTACT_IDENTITY_DISCLOSE_REAL=1`, no key.
    Disclose,
    /// No key and no disclosure: only a fault reaches it.
    Keyless,
}

fn config(store: &dyn Store, m: Mode) -> IdentityConfig {
    match m {
        Mode::Pairwise => IdentityConfig::for_store(store).expect("identity config"),
        Mode::Claims => {
            let mut c = IdentityConfig::for_store(store).expect("identity config");
            c.claims = vec!["dept".to_string()];
            c
        }
        Mode::Disclose => IdentityConfig { key: None, disclose_real: true, claims: Vec::new() },
        Mode::Keyless => IdentityConfig { key: None, disclose_real: false, claims: Vec::new() },
    }
}

fn executor(store: &Arc<dyn Store>, ic: IdentityConfig) -> WasmtimeExecutor {
    let coordinator: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let key = crate::page_token::server_key(store.as_ref()).expect("page-token key");
    // The unit tests' shared compile cache, so the script runners are not cold-compiled per world.
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/test-compile-cache").to_string();
    let cache = crate::compile_cache::CompileCacheConfig::resolve(move |k| {
        (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone())
    })
    .ok()
    .flatten();
    WasmtimeExecutor::with_backends_and_cache(
        store.clone(),
        coordinator,
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Worker,
        cache,
        key,
        ic,
        crate::wasi_limits::WasiLimits::default(),
        crate::wasm_exec::component_charge::default_bound(),
    )
    .expect("executor")
}

fn world(store: Arc<dyn Store>, m: Mode) -> Option<W> {
    if !have_runner() {
        return None;
    }
    let exec = executor(&store, config(store.as_ref(), m));
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    Some(W::from(finish(st, &store), store, None))
}

/// `RESTACT_ISOLATION=process`: the real host binary as the worker, over an `FsStore`.
fn process_world(m: Mode) -> Option<W> {
    process_world_over(m, false)
}

/// As [`process_world`]; `patching` runs the worker behind the request-patching proxy
/// (`crate::tests::worker_no_cache_key_tests::patching_worker`).
fn process_world_over(m: Mode, patching: bool) -> Option<W> {
    if !have_runner() {
        return None;
    }
    let Some(host) = host_binary() else {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
        }
        return None;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let inner = executor(&store, config(store.as_ref(), m));
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
        .expect("process executor");
    pe.with_test_compile_child();
    pe.set_exe(if patching {
        crate::tests::worker_no_cache_key_tests::patching_worker(dir.path(), &host).0
    } else {
        host
    });
    pe.set_confinement(None);
    let st = crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default());
    Some(W::from(finish(st, &store), store, Some(dir)))
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn wasm_probe() -> Option<Vec<u8>> {
    let p = root().join("examples/identity-probe/target/wasm32-wasip1/release/identity_probe.wasm");
    let b = std::fs::read(p).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "identity_probe.wasm");
    }
    b
}

/// Registers the Python runner on `w`; false (a loud skip, or a panic under `RESTACT_REQUIRE_PY=1`) when unbuilt.
fn with_py(w: &W) -> bool {
    let p = root().join("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    if !p.exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py_runner.wasm");
        return false;
    }
    crate::bootstrap::bootstrap_py_runner(&w.st, p.to_str().expect("utf8"));
    true
}

// ---- probes ------------------------------------------------------------------

/// Everything the interface returns, as JSON. `invoker=1` is granted on every deploy so `i` is readable.
const PROBE: &str = r#"function invoke(i){ return JSON.stringify({
  s: caller.subject()||null, i: caller.invoker()||null, a: caller.actor()||null, k: caller.subjectKind(),
  an: caller.isAnonymous(), sub: caller.claim("sub")||null, email: caller.claim("email")||null, dept: caller.claim("dept")||null}); }"#;

/// As [`PROBE`], and records the answer on `mark` so a frame with no response channel is observable.
fn probe_mark(mark: &str) -> String {
    format!(
        r#"function invoke(i){{ var r = JSON.stringify({{s: caller.subject()||null, k: caller.subjectKind()}}); obj.setAt("{mark}","seen",r); return r; }}"#
    )
}

fn j(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| panic!("probe body is not JSON: {text:?}"))
}

async fn probe(w: &W, tok: &str, route: &str) -> Value {
    let r = w.hit(tok, route).await;
    is_ok(&r, route);
    j(&r.text)
}

/// A verb owned by `tok`'s subject on a fresh bound object; returns the route.
async fn deploy_probe(w: &W, tok: &str, extra: &str, src: &str) -> String {
    let o = uniq("idpw");
    w.obj(tok, &o).await;
    let route = format!("{o}:run");
    w.must_deploy(tok, &route, &format!("kind=action&exec=public&invoker=1&{extra}"), src).await;
    route
}

fn tok(sub: &str) -> String {
    token(sub)
}

// =========================================================================
// the cores (JS)
// =========================================================================

/// D4 root frame: the name is the owner-keyed pairwise name; stable across one owner's verbs, different across
/// owners and across callers; anonymous has none and the kind does not change.
async fn core_root_frame(w: &W, n: &str) {
    let (alice, bob, carol, dave) = (uniq("alice"), uniq("bob"), uniq("carol"), uniq("dave"));
    let (at, bt, ct, dt) = (tok(&alice), tok(&bob), tok(&carol), tok(&dave));
    let (a1, a2) = (deploy_probe(w, &at, "", PROBE).await, deploy_probe(w, &at, "", PROBE).await);
    let b1 = deploy_probe(w, &bt, "", PROBE).await;
    let st = w.store.as_ref();

    let v = probe(w, &ct, &a1).await;
    let want = pw(st, &alice, &carol);
    assert_eq!(v["s"].as_str(), Some(want.as_str()), "[{n}] carol in alice's verb is pw(alice, carol): {v}");
    assert_pairwise_shape(v["s"].as_str().unwrap_or(""), &carol, &format!("[{n}] carol in alice's verb"));
    assert_eq!(v["k"], "pairwise", "[{n}] subject-kind: {v}");
    assert_eq!(v["i"].as_str(), Some(want.as_str()), "[{n}] an unswitched frame's invoker equals its subject: {v}");
    // Controls: the wrong owner's name and another caller's name are different strings.
    assert_ne!(want, pw(st, &bob, &carol), "[{n}] harness: two owners derive two names");
    assert_ne!(want, pw(st, &alice, &dave), "[{n}] harness: two callers derive two names");

    // Two verbs of one owner: the same name.
    let v2 = probe(w, &ct, &a2).await;
    assert_eq!(v2["s"], v["s"], "[{n}] two verbs of one owner see one name");
    // Two owners: a different name, and it is the other owner's derivation.
    let vb = probe(w, &ct, &b1).await;
    assert_eq!(
        vb["s"].as_str(),
        Some(pw(st, &bob, &carol).as_str()),
        "[{n}] carol in bob's verb is pw(bob, carol): {vb}"
    );
    assert_ne!(vb["s"], v["s"], "[{n}] two owners see two names");
    // Two callers of one verb: two names.
    let vd = probe(w, &dt, &a1).await;
    assert_eq!(vd["s"].as_str(), Some(pw(st, &alice, &dave).as_str()), "[{n}] dave in alice's verb: {vd}");
    assert_ne!(vd["s"], v["s"], "[{n}] two callers see two names");

    // Anonymous: no subject, no invoker, the kind unchanged.
    let r = w.req("POST", &format!("/act/{a1}"), None, Some(json!({}))).await;
    is_ok(&r, "anonymous");
    let va = j(&r.text);
    assert!(va["s"].is_null() && va["i"].is_null(), "[{n}] anonymous has no subject: {va}");
    assert_eq!(va["an"], true, "[{n}] is-anonymous is unchanged");
    assert_eq!(va["k"], "pairwise", "[{n}] subject-kind does not depend on the caller: {va}");
}

/// D4 composed child of another owner: each frame computes over its own verb's owner; the real name never
/// appears in either.
async fn core_composition(w: &W, n: &str) {
    let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
    let (at, bt, ct) = (tok(&alice), tok(&bob), tok(&carol));
    let inner = deploy_probe(w, &bt, "", PROBE).await;
    let outer_src = format!(
        r#"function invoke(i){{ return JSON.stringify({{o: {{s: caller.subject()||null, i: caller.invoker()||null}}, c: compose("{inner}","")}}); }}"#
    );
    let outer = deploy_probe(w, &at, &format!("calls={inner}"), &outer_src).await;
    // alice's verb is another account's to bob's, so the child lists her (ADR-0241).
    let via = json!({ "invokerVia": [format!("sub:{alice}")] });
    let r = w.req("PUT", &format!("/act/{inner}/policy"), Some(&bt), Some(via)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    let v = probe(w, &ct, &outer).await;
    let st = w.store.as_ref();
    assert_eq!(v["o"]["s"].as_str(), Some(pw(st, &alice, &carol).as_str()), "[{n}] outer frame: pw(alice, carol): {v}");
    assert_eq!(
        v["o"]["i"].as_str(),
        Some(pw(st, &alice, &carol).as_str()),
        "[{n}] outer invoker: pw(alice, carol): {v}"
    );
    let c = j(v["c"].as_str().unwrap_or_else(|| panic!("[{n}] compose result: {v}")));
    assert_eq!(
        c["s"].as_str(),
        Some(pw(st, &bob, &carol).as_str()),
        "[{n}] the child (bob's) frame: pw(bob, carol): {c}"
    );
    // The child's granted invoker is the originator over the CHILD's owner, not the parent's.
    assert_eq!(c["i"].as_str(), Some(pw(st, &bob, &carol).as_str()), "[{n}] child invoker: pw(bob, originator): {c}");
    assert_ne!(c["s"], v["o"]["s"], "[{n}] two owners in one tree, two names");
    assert!(!v.to_string().contains(&carol), "[{n}] the real subject reached a frame: {v}");
}

/// D4 `runs_as=owner`: the subject is the owner's pairwise name over the owner (pw(O, O)); a granted `invoker()`
/// is the originator over that owner (pw(O, caller)).
async fn core_runs_as_owner(w: &W, n: &str) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let (at, ct) = (tok(&alice), tok(&carol));
    let sw = deploy_probe(w, &at, "runs_as=owner", PROBE).await;
    let v = probe(w, &ct, &sw).await;
    let st = w.store.as_ref();
    assert_eq!(v["s"].as_str(), Some(pw(st, &alice, &alice).as_str()), "[{n}] the switched frame is pw(O, O): {v}");
    assert_eq!(
        v["i"].as_str(),
        Some(pw(st, &alice, &carol).as_str()),
        "[{n}] the granted invoker is pw(O, caller): {v}"
    );
    assert_ne!(v["s"], v["i"], "[{n}] invoker != subject still detects a switched frame");
    assert_eq!(v["k"], "pairwise");
}

/// D4 lifecycle hook: runs as its registrant (the hook's owner H): pw(H, H).
async fn core_hook(w: &W, n: &str) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let (at, ct) = (tok(&alice), tok(&carol));
    let (c, mark) = (uniq("idhc"), uniq("idhm"));
    w.obj(&at, &mark).await;
    let src = probe_mark(&mark);
    w.must_deploy(&at, &format!("{c}/{{id}}:onCreate"), "kind=action", &src).await;
    // Public read, so the hook runs for carol's write under alice's authority.
    let body = json!({"v": "1", "$policy": {"read": ["public"]}});
    let r = w.req("PUT", &format!("/act/{c}/x"), Some(&ct), Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    let seen = j(&w.text(&at, &mark, "seen").await);
    let st = w.store.as_ref();
    assert_eq!(seen["s"].as_str(), Some(pw(st, &alice, &alice).as_str()), "[{n}] the hook reads pw(H, H): {seen}");
    for (o, c) in [(&alice, &carol), (&carol, &carol), (&carol, &alice)] {
        assert_ne!(seen["s"].as_str(), Some(pw(st, o, c).as_str()), "[{n}] the hook is not pw({o}, {c})");
    }
}

/// D4 schedule firing: the registrant R (carol) runs a verb of owner V (alice): pw(V, R).
async fn core_schedule(w: &W, n: &str) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let (at, ct) = (tok(&alice), tok(&carol));
    let (mark, o) = (uniq("idsm"), uniq("idsv"));
    w.obj(&ct, &mark).await;
    w.obj(&at, &o).await;
    w.must_deploy(&at, &format!("{o}:run"), "kind=action&exec=public", &probe_mark(&mark)).await;
    w.schedule(&ct, &format!("{o}:run")).await;
    w.sweep().await;
    let seen = j(&w.text(&ct, &mark, "seen").await);
    let st = w.store.as_ref();
    assert_eq!(seen["s"].as_str(), Some(pw(st, &alice, &carol).as_str()), "[{n}] a firing reads pw(V, R): {seen}");
    assert_ne!(seen["s"].as_str(), Some(pw(st, &carol, &carol).as_str()), "[{n}] not the registrant's own owner");
    assert_ne!(seen["s"].as_str(), Some(pw(st, &alice, &alice).as_str()), "[{n}] not the verb owner as caller");
}

/// D4 accessor dispatch: `GET /act/<obj>` runs the accessor's `:get` as a root frame of the accessor's owner.
async fn core_accessor(w: &W, n: &str) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let (at, ct) = (tok(&alice), tok(&carol));
    let c = uniq("idac");
    w.must_deploy(&at, &format!("{c}/%7Bid%7D:get"), "kind=function&exec=public&invoker=1", PROBE).await;
    w.obj(&ct, &format!("{c}/1")).await;
    let r = w.req("GET", &format!("/act/{c}/1"), Some(&ct), None).await;
    is_ok(&r, "accessor get");
    let v = j(&r.text);
    assert_eq!(
        v["s"].as_str(),
        Some(pw(w.store.as_ref(), &alice, &carol).as_str()),
        "[{n}] accessor :get is a root frame: pw(owner, caller): {v}"
    );
    assert_ne!(
        v["s"].as_str(),
        Some(pw(w.store.as_ref(), &carol, &carol).as_str()),
        "[{n}] not the object owner's frame"
    );
}

/// Delegation draft: a host that does not disclose answers the fixed string `delegated` for `actor()`, never a
/// name, a pairwise form of it, or the delegating subject. The leak check runs over the whole probe body, so no
/// field can carry the actor's identity either.
fn assert_actor_delegated(w: &W, v: &Value, owners: &[&str], actor: &str, n: &str, what: &str) {
    let st = w.store.as_ref();
    assert_eq!(v["a"].as_str(), Some("delegated"), "[{n}] {what}: actor() is the fixed string `delegated`: {v}");
    assert_ne!(v["a"], v["s"], "[{n}] {what}: the actor is not the delegating subject");
    let body = v.to_string();
    assert!(!body.contains(actor), "[{n}] {what}: the actor's real subject reached the guest: {v}");
    for o in owners {
        assert!(!body.contains(&pw(st, o, actor)), "[{n}] {what}: a pairwise form of the actor reached the guest: {v}");
    }
}

/// D4 delegated actor on a non-disclosing host: `delegated`, while `subject()` stays pw(owner, delegating subject).
async fn core_actor(w: &W, n: &str) {
    let (alice, at, bob, bt) = pair();
    let dave = uniq("dave");
    let route = deploy_probe(w, &tok(&dave), "", PROBE).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    let v = probe(w, &dt, &route).await;
    let st = w.store.as_ref();
    assert_eq!(
        v["s"].as_str(),
        Some(pw(st, &dave, &alice).as_str()),
        "[{n}] control: dave's verb reads the delegating subject: {v}"
    );
    assert_actor_delegated(w, &v, &[&dave, &alice], &bob, n, "delegated call");
    // Controls: the actor's own bearer and an anonymous caller are not delegated, so there is no actor to name.
    let own = probe(w, &bt, &route).await;
    assert_eq!(own["s"].as_str(), Some(pw(st, &dave, &bob).as_str()), "[{n}] control: bob's own call: {own}");
    assert!(own["a"].is_null(), "[{n}] a non-delegated frame has no actor: {own}");
    let anon = j(&w.req("POST", &format!("/act/{route}"), None, Some(json!({}))).await.text);
    assert!(anon["a"].is_null(), "[{n}] an anonymous frame has no actor: {anon}");
}

/// The fixed string holds for a `client:` actor too, and its id never reaches the guest.
async fn core_actor_client(w: &W, n: &str) {
    let _g = crate::tests::grants_exchange_tests::client_lock().await;
    let alice = uniq("alice");
    let at = tok(&alice);
    let dave = uniq("dave");
    let route = deploy_probe(w, &tok(&dave), "", PROBE).await;
    let (gid, secret, cid) =
        crate::tests::grants_exchange_tests::signed_in_with(&w.st, &at, json!({"read_only": false})).await;
    assert!(cid.starts_with("client:"), "[{n}] setup: a client actor: {cid}");
    let r = crate::tests::grants_exchange_tests::ok(
        crate::tests::grants_exchange_tests::xchg(
            &w.st,
            &gid,
            &secret,
            crate::tests::grants_exchange_tests::SECRET_TYPE,
        )
        .await,
    );
    let dt = r.json["access_token"].as_str().expect("access_token").to_string();
    let v = probe(w, &dt, &route).await;
    assert_eq!(
        v["s"].as_str(),
        Some(pw(w.store.as_ref(), &dave, &alice).as_str()),
        "[{n}] control: the client acts as alice: {v}"
    );
    assert_actor_delegated(w, &v, &[&dave, &alice], &cid, n, "client actor");
    assert!(!v.to_string().contains("client:"), "[{n}] a client id reached the guest: {v}");
}

/// `actor()` rides an authority switch as `delegated`; the same frame with no delegation has none.
async fn core_actor_switched(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let carol = uniq("carol");
    let ct = tok(&carol);
    let sw = deploy_probe(w, &ct, "runs_as=owner", PROBE).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    let v = probe(w, &dt, &sw).await;
    assert_eq!(
        v["s"].as_str(),
        Some(pw(w.store.as_ref(), &carol, &carol).as_str()),
        "[{n}] control: the switched frame runs as its owner: {v}"
    );
    assert_actor_delegated(w, &v, &[&carol, &alice], &bob, n, "authority-switched frame");
    assert!(probe(w, &ct, &sw).await["a"].is_null(), "[{n}] control: the same frame with no delegation has no actor");
}

/// A hook reached by delegated work reads `delegated`; a hook of a non-delegated write has none.
async fn core_actor_hook(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let (c, mark) = (uniq("idah"), uniq("idam"));
    w.obj(&at, &mark).await;
    let src = format!(
        r#"function invoke(i){{ var r = JSON.stringify({{s: caller.subject()||null, a: caller.actor()||null}}); obj.setAt("{mark}","seen",r); return r; }}"#
    );
    w.must_deploy(&at, &format!("{c}/{{id}}:onCreate"), "kind=action", &src).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    // Control first: a hook fired by a non-delegated write has none, so the value recorded next is the delegated write's.
    let r = w.req("PUT", &format!("/act/{c}/own"), Some(&at), Some(json!({"v": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    let own = j(&w.text(&at, &mark, "seen").await);
    assert_eq!(
        own["s"].as_str(),
        Some(pw(w.store.as_ref(), &alice, &alice).as_str()),
        "[{n}] control: the hook ran: {own}"
    );
    assert!(own["a"].is_null(), "[{n}] a hook of a non-delegated write has no actor: {own}");
    let r = w.req("PUT", &format!("/act/{c}/dg"), Some(&dt), Some(json!({"v": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    let seen = j(&w.text(&at, &mark, "seen").await);
    assert_actor_delegated(w, &seen, &[&alice, &bob], &bob, n, "hook reached by delegated work");
}

/// A host that discloses real identities still answers the actor id.
async fn core_actor_disclose(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let route = deploy_probe(w, &at, "", PROBE).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    let v = probe(w, &dt, &route).await;
    assert_eq!(v["s"].as_str(), Some(alice.as_str()), "[{n}] control: disclosing, the delegating subject: {v}");
    assert_eq!(v["a"].as_str(), Some(bob.as_str()), "[{n}] disclosing: the actor id, unchanged: {v}");
}

/// D5: `claim("sub")` and `claim("email")` are none; an allow-listed claim returns its value; `sub` is never
/// allowed through.
async fn core_claims_default(w: &W, n: &str, allow_dept: bool) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let at = tok(&alice);
    let ct = token_with(&carol, json!({"email": "carol@example.com", "dept": "eng"}));
    let route = deploy_probe(w, &at, "", PROBE).await;
    let v = probe(w, &ct, &route).await;
    assert!(v["sub"].is_null(), "[{n}] claim(\"sub\") is none: {v}");
    assert!(v["email"].is_null(), "[{n}] claim(\"email\") is none: {v}");
    if allow_dept {
        assert_eq!(v["dept"], "eng", "[{n}] an allow-listed claim returns its value: {v}");
    } else {
        assert!(v["dept"].is_null(), "[{n}] a claim off the allow-list is none: {v}");
    }
    // Control: the caller is authenticated and the probe is live.
    assert_eq!(v["an"], false);
    assert!(!v.to_string().contains("carol@example.com"), "[{n}] {v}");
}

/// D1 disclosing: real values, the `real` kind, and every claim.
async fn core_disclose(w: &W, n: &str) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let at = tok(&alice);
    let ct = token_with(&carol, json!({"email": "carol@example.com", "dept": "eng"}));
    let route = deploy_probe(w, &at, "", PROBE).await;
    let v = probe(w, &ct, &route).await;
    assert_eq!(v["s"].as_str(), Some(carol.as_str()), "[{n}] disclosing: the real subject: {v}");
    assert_eq!(v["i"].as_str(), Some(carol.as_str()), "[{n}] disclosing: the real invoker: {v}");
    assert_eq!(v["k"], "real", "[{n}] disclosing: subject-kind is real: {v}");
    assert_eq!(v["email"], "carol@example.com", "[{n}] disclosing returns every claim: {v}");
    assert_eq!(v["dept"], "eng", "[{n}] {v}");
    let r = w.req("POST", &format!("/act/{route}"), None, Some(json!({}))).await;
    let va = j(&r.text);
    assert!(va["s"].is_null(), "[{n}] anonymous still has none: {va}");
    assert_eq!(va["k"], "real", "[{n}] the kind does not depend on the caller: {va}");
}

/// D4: no key and no disclosure traps `subject()` and `invoker()` rather than answer a real name or a misleading
/// none; `actor()` needs no key and still answers `delegated`.
async fn core_fail_closed(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let carol = uniq("carol");
    let ct = tok(&carol);
    let subj = deploy_probe(w, &at, "", r#"function invoke(i){ return String(caller.subject()); }"#).await;
    let inv = deploy_probe(w, &at, "", r#"function invoke(i){ return String(caller.invoker()); }"#).await;
    let act = deploy_probe(w, &at, "", r#"function invoke(i){ return String(caller.actor()); }"#).await;
    let live = deploy_probe(w, &at, "", r#"function invoke(i){ return String(caller.isAnonymous()); }"#).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    // Control: the interface itself is live and ambient reads that need no key still answer.
    let r = w.hit(&ct, &live).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "false"),
        "[{n}] control: is-anonymous answers: {}",
        r.text
    );
    let r = w.hit(&dt, &act).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "delegated"),
        "[{n}] actor() needs no key and answers `delegated`: {}",
        r.text
    );
    for (route, tok, what) in [(&subj, &ct, "subject"), (&inv, &ct, "invoker")] {
        let r = w.hit(tok, route).await;
        assert_eq!(
            (r.status.as_u16(), r.json["restact_code"].as_str()),
            (500, Some("internal")),
            "[{n}] {what}() with no key must trap: {}",
            r.text
        );
        for real in [&carol, &alice, &bob] {
            assert!(!r.text.contains(real.as_str()), "[{n}] {what}() leaked {real}: {}", r.text);
        }
    }
}

/// D11: `$owner` is not a channel: unreadable through `get`, `get-at`, `query` (order column and predicate)
/// and `shape`. The probe's own reads of an ordinary member are the control that it ran.
async fn core_owner_pin(w: &W, n: &str) {
    let (owner, bob) = (uniq("zedowner"), uniq("bob"));
    let (ot, bt) = (tok(&owner), tok(&bob));
    let c = uniq("idpin");
    let target = format!("{c}/1");
    let put = w
        .req(
            "PUT",
            &format!("/act/{target}"),
            Some(&ot),
            Some(json!({"seed": "1", "$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"]}})),
        )
        .await;
    assert_eq!(put.status, StatusCode::CREATED, "[{n}] {}", put.text);
    let src = format!(
        r#"function invoke(i){{
  function t(f){{ try {{ return f(); }} catch(e) {{ return "ERR"; }} }}
  return JSON.stringify({{
    seed: t(function(){{ return obj.getAt("{target}","seed"); }}),
    getAt: t(function(){{ return obj.getAt("{target}","$owner"); }}),
    order: t(function(){{ return obj.query({{prefix:"{c}/", orderBy:"$owner"}}); }}),
    pred: t(function(){{ return obj.query({{prefix:"{c}/", predicate:{{key:"$owner", value:"{owner}"}}}}); }}),
    ctl: t(function(){{ return obj.query({{prefix:"{c}/", predicate:{{key:"seed", value:"1"}}}}); }}),
    shape: t(function(){{ return obj.shapeAt("{target}"); }})
  }}); }}"#
    );
    let route = deploy_probe(w, &ot, "", &src).await;
    let r = w.hit(&bt, &route).await;
    is_ok(&r, "pin probe");
    let v = j(&r.text);
    assert_eq!(v["seed"], "1", "[{n}] control: the probe reads an ordinary member of {target}: {v}");
    assert!(!r.text.contains(&owner), "[{n}] $owner (the real subject) reached bob: {}", r.text);
    assert_eq!(
        v["ctl"]["objects"].as_array().map(Vec::len),
        Some(1),
        "[{n}] control: a predicate on an ordinary member finds the object: {v}"
    );
    assert_eq!(v["order"]["objects"], json!([]), "[{n}] ordering by $owner returns no rows: {v}");
    assert_eq!(v["pred"]["objects"], json!([]), "[{n}] a $owner predicate matches nothing: {v}");
    assert!(v["getAt"].is_null() || v["getAt"] == "ERR", "[{n}] get-at of $owner: {v}");
}

// =========================================================================
// Wasm and Python tiers
// =========================================================================

async fn deploy_wasm(w: &W, tok: &str, bytes: &[u8]) -> String {
    let o = uniq("idw");
    w.obj(tok, &o).await;
    let r = w
        .raw(
            "POST",
            &format!("/act/modules?verb={o}:run&kind=action&exec=public&wall_ms=30000"),
            tok,
            "application/wasm",
            bytes.to_vec(),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy wasm: {}", r.text);
    format!("{o}:run")
}

const PY_SRC: &str = "def invoke(i):\n\
    \x20   if i == 'who': return caller.subject() or 'anon'\n\
    \x20   if i == 'kind': return caller.subject_kind()\n\
    \x20   if i == 'actor': return caller.actor() or '<none>'\n\
    \x20   if i == 'sub': return caller.claim('sub') or '<none>'\n\
    \x20   if i == 'dept': return caller.claim('dept') or '<none>'\n\
    \x20   return 'x'\n";

async fn deploy_py(w: &W, tok: &str) -> String {
    let o = uniq("idp");
    w.obj(tok, &o).await;
    let r = w
        .raw(
            "POST",
            &format!("/act/modules?verb={o}:run&kind=action&lang=text/x-python&exec=public&wall_ms=30000"),
            tok,
            "text/x-python",
            PY_SRC.as_bytes().to_vec(),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy py: {}", r.text);
    format!("{o}:run")
}

async fn ask(w: &W, tok: &str, route: &str, cmd: &str) -> String {
    let r = w.raw("POST", &format!("/act/{route}"), tok, "text/plain", cmd.as_bytes().to_vec()).await;
    is_ok(&r, &format!("{route} {cmd}"));
    r.text
}

/// As [`ask`], with no credential.
async fn ask_anon(w: &W, route: &str, cmd: &str) -> String {
    let rq = Request::builder()
        .method("POST")
        .uri(format!("/act/{route}"))
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(cmd.to_string()))
        .expect("request");
    let resp = crate::grants::test_router(&w.st).oneshot(rq).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "{route} {cmd} anonymous");
    String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body")).to_string()
}

/// The pairwise cell in the Wasm and Python tiers: owner-keyed value, two verbs of one owner equal, two
/// owners differ, kind, and `claim("sub")` none.
async fn core_other_tiers_pairwise(w: &W, n: &str, wasm: &[u8], py: bool) {
    let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
    let (at, bt, ct) = (tok(&alice), tok(&bob), tok(&carol));
    let st = w.store.as_ref();
    let mut tiers: Vec<(&str, String, String, String, &str, &str, &str)> = Vec::new();
    tiers.push((
        "wasm",
        deploy_wasm(w, &at, wasm).await,
        deploy_wasm(w, &at, wasm).await,
        deploy_wasm(w, &bt, wasm).await,
        "whoami",
        "kind",
        "claim sub",
    ));
    if py {
        tiers.push((
            "py",
            deploy_py(w, &at).await,
            deploy_py(w, &at).await,
            deploy_py(w, &bt).await,
            "who",
            "kind",
            "sub",
        ));
    }
    for (tier, a1, a2, b1, who, kind, sub) in tiers {
        let want = pw(st, &alice, &carol);
        let got = ask(w, &ct, &a1, who).await;
        assert_eq!(got, want, "[{n}/{tier}] carol in alice's verb is pw(alice, carol)");
        assert_pairwise_shape(&got, &carol, &format!("[{n}/{tier}]"));
        assert_eq!(ask(w, &ct, &a2, who).await, want, "[{n}/{tier}] two verbs of one owner");
        let other = ask(w, &ct, &b1, who).await;
        assert_eq!(other, pw(st, &bob, &carol), "[{n}/{tier}] carol in bob's verb is pw(bob, carol)");
        assert_ne!(other, got, "[{n}/{tier}] two owners differ");
        assert_eq!(ask(w, &ct, &a1, kind).await, "pairwise", "[{n}/{tier}] subject-kind");
        let s = ask(w, &ct, &a1, sub).await;
        assert!(s == "<none>" || s.is_empty(), "[{n}/{tier}] claim(\"sub\") is none, got {s:?}");
        // Anonymous: no subject, and the kind does not change.
        let anon = ask_anon(w, &a1, who).await;
        assert!(matches!(anon.as_str(), "anonymous" | "anon"), "[{n}/{tier}] anonymous has no subject, got {anon:?}");
        assert_eq!(ask_anon(w, &a1, kind).await, "pairwise", "[{n}/{tier}] subject-kind does not depend on the caller");
    }
}

/// The Python tier's `caller.actor()`: `delegated` under a delegation on a non-disclosing host, none otherwise.
async fn core_actor_py(w: &W, n: &str, disclosing: bool) {
    let (alice, at, bob, bt) = pair();
    let route = deploy_py(w, &at).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    let got = ask(w, &dt, &route, "actor").await;
    let want = if disclosing { bob.as_str() } else { "delegated" };
    assert_eq!(got, want, "[{n}/py] actor() under delegation");
    assert!(!got.contains(&alice), "[{n}/py] the delegating subject reached the actor: {got}");
    assert_eq!(ask(w, &bt, &route, "actor").await, "<none>", "[{n}/py] control: a non-delegated frame has no actor");
}

/// A Claims world (`dept` allow-listed): Wasm and Python return it, and still withhold `sub`.
async fn core_other_tiers_claims(w: &W, n: &str, wasm: &[u8], py: bool) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let at = tok(&alice);
    let ct = token_with(&carol, json!({"dept": "eng"}));
    let mut tiers = vec![("wasm", deploy_wasm(w, &at, wasm).await, "claim dept", "claim sub")];
    if py {
        tiers.push(("py", deploy_py(w, &at).await, "dept", "sub"));
    }
    for (tier, route, dept, sub) in tiers {
        assert_eq!(ask(w, &ct, &route, dept).await, "eng", "[{n}/{tier}] an allow-listed claim returns its value");
        let s = ask(w, &ct, &route, sub).await;
        assert!(s == "<none>" || s.is_empty(), "[{n}/{tier}] claim(\"sub\") stays none, got {s:?}");
    }
}

/// Disclosing, Wasm and Python tiers: the real subject and the `real` kind.
async fn core_other_tiers_real(w: &W, n: &str, wasm: &[u8], py: bool) {
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let (at, ct) = (tok(&alice), tok(&carol));
    let mut tiers = vec![("wasm", deploy_wasm(w, &at, wasm).await, "whoami")];
    if py {
        tiers.push(("py", deploy_py(w, &at).await, "who"));
    }
    for (tier, route, who) in tiers {
        assert_eq!(ask(w, &ct, &route, who).await, carol, "[{n}/{tier}] disclosing: the real subject");
        assert_eq!(ask(w, &ct, &route, "kind").await, "real", "[{n}/{tier}] disclosing: subject-kind");
    }
}

// =========================================================================
// discovery
// =========================================================================

async fn features(w: &W) -> Vec<String> {
    let d = w.req("GET", "/.well-known/restact", None, None).await;
    d.json["service"]["features"]
        .as_array()
        .expect("features")
        .iter()
        .filter_map(|f| f.as_str().map(str::to_string))
        .collect()
}

/// D1: `identity-subject-kind` always; `identity-real` exactly when disclosing; `requires=identity-real` is
/// refused `501 unsupported-feature` on a host that does not disclose and accepted on one that does.
async fn core_discovery(w: &W, n: &str, disclosing: bool) {
    let f = features(w).await;
    assert!(f.iter().any(|x| x == "identity-subject-kind"), "[{n}] identity-subject-kind is advertised: {f:?}");
    assert_eq!(f.iter().any(|x| x == "identity-real"), disclosing, "[{n}] identity-real iff disclosing: {f:?}");
    let alice = uniq("alice");
    let at = tok(&alice);
    let o = uniq("idreq");
    w.obj(&at, &o).await;
    let r = w.deploy(&at, &format!("{o}:run"), "kind=action&exec=public&requires=identity-real", PROBE).await;
    if disclosing {
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] a disclosing host accepts requires=identity-real: {}", r.text);
    } else {
        assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "[{n}] requires=identity-real on a default host: {}", r.text);
        assert!(r.text.contains("unsupported-feature"), "[{n}] {}", r.text);
    }
}

// =========================================================================
// the tests
// =========================================================================

async fn idpw_root_frame_and_anonymous() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_root_frame(&w, b.name).await;
    }
}

async fn idpw_composition_and_runs_as_owner() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_composition(&w, b.name).await;
        core_runs_as_owner(&w, b.name).await;
    }
}

async fn idpw_server_initiated_and_accessor_frames() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_hook(&w, b.name).await;
        core_schedule(&w, b.name).await;
        core_accessor(&w, b.name).await;
        core_actor(&w, b.name).await;
    }
}

async fn idpw_actor_of_a_client_grant_is_delegated() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_actor_client(&w, b.name).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_root_frame_runs_initiated_client_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_root_frame_and_anonymous,
        idpw_composition_and_runs_as_owner,
        idpw_server_initiated_and_accessor_frames,
        idpw_actor_of_a_client_grant_is_delegated,
    );
}

async fn idpw_actor_in_a_switched_frame_is_delegated() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_actor_switched(&w, b.name).await;
    }
}

async fn idpw_actor_in_a_hook_of_delegated_work_is_delegated() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_actor_hook(&w, b.name).await;
    }
}

async fn idpw_claims_withheld_unless_allow_listed() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_claims_default(&w, b.name, false).await;
        let Some(w) = world(b.store.clone(), Mode::Claims) else { return };
        core_claims_default(&w, b.name, true).await;
    }
}

async fn idpw_disclosing_host_returns_real_values() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Disclose) else { return };
        core_disclose(&w, b.name).await;
        core_actor_disclose(&w, b.name).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_actor_switched_hook_withheld_host_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_actor_in_a_switched_frame_is_delegated,
        idpw_actor_in_a_hook_of_delegated_work_is_delegated,
        idpw_claims_withheld_unless_allow_listed,
        idpw_disclosing_host_returns_real_values,
    );
}

async fn idpw_no_key_and_no_disclosure_traps() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Keyless) else { return };
        core_fail_closed(&w, b.name).await;
    }
}

async fn idpw_owner_is_not_a_channel() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_owner_pin(&w, b.name).await;
    }
}

async fn idpw_wasm_and_python_tiers() {
    let Some(wasm) = wasm_probe() else { return };
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        let py = with_py(&w);
        core_other_tiers_pairwise(&w, b.name, &wasm, py).await;
        if py {
            core_actor_py(&w, b.name, false).await;
        }
        let Some(w) = world(b.store.clone(), Mode::Claims) else { return };
        let py = with_py(&w);
        core_other_tiers_claims(&w, b.name, &wasm, py).await;
        let Some(w) = world(b.store.clone(), Mode::Disclose) else { return };
        let py = with_py(&w);
        core_other_tiers_real(&w, b.name, &wasm, py).await;
        if py {
            core_actor_py(&w, b.name, true).await;
        }
    }
}

async fn idpw_discovery_and_requires_identity_real() {
    for b in bk() {
        let Some(w) = world(b.store.clone(), Mode::Pairwise) else { return };
        core_discovery(&w, b.name, false).await;
        let Some(w) = world(b.store.clone(), Mode::Disclose) else { return };
        core_discovery(&w, b.name, true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_no_disclosure_channel_python_requires_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_no_key_and_no_disclosure_traps,
        idpw_owner_is_not_a_channel,
        idpw_wasm_and_python_tiers,
        idpw_discovery_and_requires_identity_real,
    );
}

/// The same identifiers after a restart: a new executor over the same durable store reads the stored key.
async fn idpw_identifiers_survive_a_restart_on_fs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let Some(w) = world(store.clone(), Mode::Pairwise) else { return };
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let (at, ct) = (tok(&alice), tok(&carol));
    let route = deploy_probe(&w, &at, "", PROBE).await;
    let before = probe(&w, &ct, &route).await;
    assert_eq!(before["s"].as_str(), Some(pw(store.as_ref(), &alice, &carol).as_str()), "setup: the derivation");
    drop(w);
    let reopened: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("reopen FsStore"));
    let w = W::from(
        finish(
            crate::tests::http_tests::mk_state(
                Arc::new(WasmtimeExecutor::new(reopened.clone()).expect("executor")),
                Some(SECRET.to_vec()),
                Default::default(),
            ),
            &reopened,
        ),
        reopened.clone(),
        None,
    );
    let after = probe(&w, &ct, &route).await;
    assert_eq!(after["s"], before["s"], "the same identifier after a restart");
}

// ---- under RESTACT_ISOLATION=process --------------------------------------------

async fn idpw_frames_under_process_isolation() {
    let Some(w) = process_world(Mode::Pairwise) else { return };
    core_root_frame(&w, "process").await;
    core_composition(&w, "process").await;
    core_runs_as_owner(&w, "process").await;
    core_hook(&w, "process").await;
    core_schedule(&w, "process").await;
    core_accessor(&w, "process").await;
    core_actor(&w, "process").await;
    core_owner_pin(&w, "process").await;
    core_claims_default(&w, "process", false).await;
    core_discovery(&w, "process", false).await;
    if let Some(wasm) = wasm_probe() {
        let py = with_py(&w);
        core_other_tiers_pairwise(&w, "process", &wasm, py).await;
        if py {
            core_actor_py(&w, "process", false).await;
        }
    }
}

async fn idpw_actor_client_under_process_isolation() {
    let Some(w) = process_world(Mode::Pairwise) else { return };
    core_actor_client(&w, "process").await;
}

async fn idpw_actor_switched_frame_under_process_isolation() {
    let Some(w) = process_world(Mode::Pairwise) else { return };
    core_actor_switched(&w, "process").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_identifiers_survive_under_client_switched_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_identifiers_survive_a_restart_on_fs,
        idpw_frames_under_process_isolation,
        idpw_actor_client_under_process_isolation,
        idpw_actor_switched_frame_under_process_isolation,
    );
}

async fn idpw_actor_hook_under_process_isolation() {
    let Some(w) = process_world(Mode::Pairwise) else { return };
    core_actor_hook(&w, "process").await;
}

async fn idpw_claim_allow_list_under_process_isolation() {
    let Some(w) = process_world(Mode::Claims) else { return };
    core_claims_default(&w, "process", true).await;
    if let Some(wasm) = wasm_probe() {
        let py = with_py(&w);
        core_other_tiers_claims(&w, "process", &wasm, py).await;
    }
}

async fn idpw_disclosing_under_process_isolation() {
    let Some(w) = process_world(Mode::Disclose) else { return };
    core_disclose(&w, "process").await;
    core_actor_disclose(&w, "process").await;
    core_discovery(&w, "process", true).await;
    if let Some(wasm) = wasm_probe() {
        let py = with_py(&w);
        core_other_tiers_real(&w, "process", &wasm, py).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_actor_hook_allow_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_actor_hook_under_process_isolation,
        idpw_claim_allow_list_under_process_isolation,
        idpw_disclosing_under_process_isolation,
    );
}

async fn idpw_no_key_traps_under_process_isolation() {
    let Some(w) = process_world(Mode::Keyless) else { return };
    core_fail_closed(&w, "process").await;
}

// ---- the worker wire fails closed ------------------------------------------------

/// D8: a `WireRequest` without the identity key makes the worker trap `subject()` even though the key file
/// is in the store it opens (the worker takes the key from the wire, never from the store). The real parent
/// drives the real binary behind a proxy that edits the request's identity members. The control (a request
/// that says `identity_disclose_real`) proves the harness reaches the verb and that the answer would otherwise
/// be the real name.
async fn idpw_a_worker_request_without_identity_fields_fails_closed() {
    let Some(wasm) = wasm_probe() else { return };
    let Some(w) = process_world_over(Mode::Pairwise, true) else { return };
    let (alice, carol) = (uniq("alice"), uniq("carol"));
    let at = tok(&alice);
    let ct = tok(&carol);
    let route = deploy_wasm(&w, &at, &wasm).await;
    // The stored key is what the process world's executor created: pw() finding it proves it is on disk.
    let _ = pw(w.store.as_ref(), &alice, &carol);
    let patch = w._dir.as_ref().expect("process world data dir").path().join("patching-out/patch.json");
    let uri = format!("/act/{route}");
    let set = |patch_json: Value| std::fs::write(&patch, patch_json.to_string()).expect("write the request patch");

    set(json!({"identity_disclose_real": true}));
    let control = w.raw("POST", &uri, &ct, "text/plain", b"whoami".to_vec()).await;
    assert_eq!(control.status, StatusCode::OK, "control: the worker ran the verb: {}", control.text);
    assert_eq!(control.text, carol, "control: a disclosing request answers the real subject: {}", control.text);

    set(json!({"identity_key_b64": null}));
    let r = w.raw("POST", &uri, &ct, "text/plain", b"whoami".to_vec()).await;
    assert_eq!(
        (r.status.as_u16(), r.json["restact_code"].as_str()),
        (500, Some("internal")),
        "a request without the identity key must trap subject(): {}",
        r.text
    );
    assert_ne!(r.text, carol, "the real subject was disclosed: {}", r.text);
    let sent: Value = serde_json::from_slice(
        &std::fs::read(patch.with_file_name("request.json")).expect("the proxy recorded the request"),
    )
    .expect("a JSON request");
    let named: Vec<&String> =
        sent.as_object().expect("an object").keys().filter(|k| k.starts_with("identity_")).collect();
    assert!(named.is_empty(), "the worker's request carried identity members, so the cell tested nothing: {named:?}");
}

// =========================================================================
// native verbs (ADR-0173 D9): the same values a guest in the frame reads
// =========================================================================
//
// In process only: a native verb is registered on the executor in this process, and the lib harness's worker
// is a scrubbed process that cannot see it. The isolation leg is `scripts/pairwise-identity-test.sh` section 9
// (the demo native inside a real worker). The `real_*`, `subject_kind` and `set_subject` accessors are
// covered in `host/tests/native_identity_real_accessors.rs`.

use crate::wasm_exec::{InvocationError, NativeCtx, NativeVerbSpec, VerbKind};

/// Every default accessor a native verb has, as JSON.
fn native_who(ctx: &mut NativeCtx) -> Result<Vec<u8>, InvocationError> {
    let v = json!({
        "s": ctx.subject()?, "i": ctx.invoker()?, "a": ctx.actor(), "an": ctx.is_anonymous(),
        "sub": ctx.claim("sub"), "email": ctx.claim("email"), "dept": ctx.claim("dept"),
    });
    Ok(serde_json::to_vec(&v).unwrap_or_default())
}

fn reg(
    exec: &WasmtimeExecutor,
    route: &str,
    owner: &str,
    kind: VerbKind,
    tweak: impl FnOnce(&mut NativeVerbSpec),
    h: crate::wasm_exec::NativeHandler,
) {
    let mut spec = NativeVerbSpec::new(kind, crate::policy::Policy::default_for(owner));
    spec.granted_data = kind == VerbKind::Action;
    tweak(&mut spec);
    exec.register_native_verb(route, spec, h);
}

/// `natanon:who` (owner `anonymous`), `natcarol:who` (owner `carol`, invoker granted), `natcarolng:who` (invoker
/// not granted), `natcarolro:who` (`runs_as_owner`), the latch probe `natswallow:who`, `natplain:who` (reads
/// nothing that needs a key), `natbuf/{id}:run` (writes, then reads `subject()`, as its owner `carol`),
/// `natswbuf/{id}:run` (the same, but swallows the `subject()` error) and `natfx/{id}:run` (reads `subject()`,
/// swallows the error, then attempts every side effect and logs each outcome).
fn native_world(store: Arc<dyn Store>, m: Mode) -> Option<W> {
    native_world_log(store, m).map(|(w, _, _)| w)
}

/// The owner of the verbs that compose `natanon:who` and `natcarol:who`; both list it in `invoker_via`
/// (ADR-0241).
const COMPOSER: &str = "idpw-composer";

type FxLog = Arc<std::sync::Mutex<Vec<String>>>;

/// [`native_world`] plus the log `natfx/{id}:run` writes its per-call outcomes to and the executor's event bus
/// (the state's own bus is a separate one, which a verb's `publish` never reaches).
fn native_world_log(store: Arc<dyn Store>, m: Mode) -> Option<(W, FxLog, Arc<crate::events::EventBus>)> {
    if !have_runner() {
        return None;
    }
    let log = FxLog::default();
    let exec = executor(&store, config(store.as_ref(), m));
    let who: crate::wasm_exec::NativeHandler = Arc::new(native_who);
    let listed = |s: &mut NativeVerbSpec| {
        s.invoker_grant = true;
        s.invoker_via = vec![format!("sub:{COMPOSER}")];
    };
    reg(&exec, "natanon:who", "anonymous", VerbKind::Function, listed, who.clone());
    reg(&exec, "natcarol:who", "carol", VerbKind::Function, listed, who.clone());
    reg(&exec, "natcarolng:who", "carol", VerbKind::Function, |_| {}, who.clone());
    reg(
        &exec,
        "natcarolro:who",
        "carol",
        VerbKind::Function,
        |s| {
            s.invoker_grant = true;
            s.runs_as_owner = true;
        },
        who,
    );
    reg(
        &exec,
        "natswallow:who",
        "anonymous",
        VerbKind::Function,
        |_| {},
        Arc::new(|ctx: &mut NativeCtx| {
            let s = ctx.subject().ok().flatten();
            Ok(serde_json::to_vec(&json!({ "s": s })).unwrap_or_default())
        }),
    );
    reg(
        &exec,
        "natplain:who",
        "anonymous",
        VerbKind::Function,
        |_| {},
        Arc::new(|ctx: &mut NativeCtx| {
            let v = json!({ "an": ctx.is_anonymous(), "a": ctx.actor(), "dept": ctx.claim("dept") });
            Ok(serde_json::to_vec(&v).unwrap_or_default())
        }),
    );
    reg(
        &exec,
        "natbuf/{id}:run",
        "carol",
        VerbKind::Action,
        |s| s.runs_as_owner = true,
        Arc::new(|ctx: &mut NativeCtx| {
            ctx.set("buffered", "yes")?;
            let s = ctx.subject()?;
            Ok(serde_json::to_vec(&json!({ "s": s })).unwrap_or_default())
        }),
    );
    reg(
        &exec,
        "natswbuf/{id}:run",
        "carol",
        VerbKind::Action,
        |s| s.runs_as_owner = true,
        Arc::new(|ctx: &mut NativeCtx| {
            ctx.set("buffered", "yes")?;
            let s = ctx.subject().ok().flatten();
            Ok(serde_json::to_vec(&json!({ "s": s })).unwrap_or_default())
        }),
    );
    let fx_log = log.clone();
    reg(
        &exec,
        "natfx/{id}:run",
        "carol",
        VerbKind::Action,
        |s| {
            s.runs_as_owner = true;
            s.granted_event = true;
            s.granted_compose = true;
            s.allowed_calls.insert("natplain:who".to_string());
        },
        Arc::new(move |ctx: &mut NativeCtx| {
            let _ = ctx.subject();
            let input: Value = serde_json::from_slice(ctx.input()).unwrap_or(Value::Null);
            let foreign = input["foreign"].as_str().unwrap_or("").to_string();
            let topic = input["topic"].as_str().unwrap_or("").to_string();
            let code = |r: Result<(), InvocationError>| r.err().map_or("ok".to_string(), |e| e.code);
            let out = vec![
                code(ctx.set("bound", "x")),
                code(ctx.set_value("boundv", &json!("x"))),
                code(ctx.remove("seed")),
                code(ctx.set_at(&foreign, "leak", "yes")),
                code(ctx.set_value_at(&foreign, "leakv", &json!("yes"))),
                code(ctx.remove_at(&foreign, "seed")),
                code(ctx.set_subject("who")),
                code(ctx.set_subject_at(&foreign, "who")),
                code(ctx.publish(&topic, "leaked", "{}")),
                code(ctx.compose("natplain:who", Vec::new()).map(|_| ())),
            ];
            *fx_log.lock().unwrap_or_else(|e| e.into_inner()) = out;
            Ok(Vec::new())
        }),
    );
    let bus = exec.event_bus();
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    Some((W::from(finish(st, &store), store, None), log, bus))
}

async fn nget(w: &W, tok: Option<&str>, route: &str) -> crate::tests::grants_tests::Resp {
    w.req("GET", &format!("/act/{route}"), tok, None).await
}

async fn nprobe(w: &W, tok: &str, route: &str) -> Value {
    let r = nget(w, Some(tok), route).await;
    is_ok(&r, route);
    j(&r.text)
}

const MARKER: &str = "marker-1495.native@example.test";

/// N1: a native verb's root frame reads pw(its owner, caller); the real name does not appear in `s`.
async fn idpw_native_root_reads_pairwise_over_its_owner() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let alice = uniq("alice");
        let at = tok(&alice);
        let st = w.store.as_ref();
        let anon = nprobe(&w, &at, "natanon:who").await;
        let want = pw(st, "anonymous", &alice);
        assert_eq!(
            anon["s"].as_str(),
            Some(want.as_str()),
            "[{}] alice on the anonymous-owned native is pw(anonymous, alice): {anon}",
            b.name
        );
        assert_pairwise_shape(anon["s"].as_str().unwrap_or(""), &alice, "alice on natanon:who");
        let carol = nprobe(&w, &at, "natcarol:who").await;
        let want_c = pw(st, "carol", &alice);
        assert_eq!(
            carol["s"].as_str(),
            Some(want_c.as_str()),
            "[{}] alice on carol's native is pw(carol, alice): {carol}",
            b.name
        );
        // Controls: two owners derive two names; the answer is not a constant.
        assert_ne!(want, want_c, "[{}] harness: two owners derive two names", b.name);
        assert_ne!(anon["s"], carol["s"], "[{}] two native owners, two names", b.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_no_traps_worker_root_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_no_key_traps_under_process_isolation,
        idpw_a_worker_request_without_identity_fields_fails_closed,
        idpw_native_root_reads_pairwise_over_its_owner,
    );
}

/// N2: a native verb and an uploaded verb of one owner read one name for a caller.
async fn idpw_native_matches_an_upload_of_the_same_owner() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let alice = uniq("alice");
        let (at, ct) = (tok(&alice), tok("carol"));
        // The upload is owned by `carol`, the native's owner.
        let route = deploy_probe(&w, &ct, "", PROBE).await;
        let up = probe(&w, &at, &route).await;
        let nat = nprobe(&w, &at, "natcarol:who").await;
        assert_eq!(
            up["s"].as_str(),
            Some(pw(w.store.as_ref(), "carol", &alice).as_str()),
            "[{}] control: the upload reads pw(carol, alice): {up}",
            b.name
        );
        assert_eq!(nat["s"], up["s"], "[{}] a native and an upload of one owner read one name: {nat} vs {up}", b.name);
    }
}

/// N3, the ruling's case: what a native verb returns reaches the verb that composes it, so it must not carry
/// the real subject. The composer reads the native's name, which is not its own and not the real one.
async fn idpw_native_output_does_not_launder_into_a_composer() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let (bt, marker) = (tok(COMPOSER), tok(MARKER));
        for (native, owner) in [("natanon:who", "anonymous"), ("natcarol:who", "carol")] {
            let src = format!(
                r#"function invoke(i){{ return JSON.stringify({{mine: caller.subject()||null, got: compose("{native}","")}}); }}"#
            );
            let route = deploy_probe(&w, &bt, &format!("calls={native}"), &src).await;
            let r = w.hit(&marker, &route).await;
            is_ok(&r, &route);
            assert!(
                !r.text.contains(MARKER),
                "[{}] the real subject reached a composer through {native}: {}",
                b.name,
                r.text
            );
            let v = j(&r.text);
            let got = j(v["got"].as_str().unwrap_or_else(|| panic!("[{}] compose result: {v}", b.name)));
            let want = pw(w.store.as_ref(), owner, MARKER);
            assert_eq!(
                got["s"].as_str(),
                Some(want.as_str()),
                "[{}] {native} read through compose is pw({owner}, caller): {got}",
                b.name
            );
            assert_ne!(got["s"], v["mine"], "[{}] the composer's own name differs from the native's: {v}", b.name);
        }
    }
}

/// N3 (Python composer): the same boundary through the Python tier.
async fn idpw_native_output_does_not_launder_into_a_python_composer() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        if !with_py(&w) {
            return;
        }
        let (bt, marker) = (tok(COMPOSER), tok(MARKER));
        let o = uniq("idpwpy");
        w.obj(&bt, &o).await;
        let route = format!("{o}:run");
        let src = "def invoke(i):\n    return compose('natanon:who', '')\n";
        let r = w.src("POST", &format!("/act/modules?verb={route}&lang=text/x-python&wall_ms=30000&kind=action&exec=public&calls=natanon:who"), &bt, src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] deploy python composer: {}", b.name, r.text);
        let r = w.hit(&marker, &route).await;
        is_ok(&r, &route);
        assert!(!r.text.contains(MARKER), "[{}] the real subject reached a Python composer: {}", b.name, r.text);
        assert_eq!(
            j(&r.text)["s"].as_str(),
            Some(pw(w.store.as_ref(), "anonymous", MARKER).as_str()),
            "[{}] {}",
            b.name,
            r.text
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_native_matches_output_launder_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_native_matches_an_upload_of_the_same_owner,
        idpw_native_output_does_not_launder_into_a_composer,
        idpw_native_output_does_not_launder_into_a_python_composer,
    );
}

/// N4: a `runs_as_owner` native reads pw(O, O), and a granted invoker is the originator over that owner.
async fn idpw_native_runs_as_owner_and_invoker() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let alice = uniq("alice");
        let at = tok(&alice);
        let st = w.store.as_ref();
        let v = nprobe(&w, &at, "natcarolro:who").await;
        assert_eq!(
            v["s"].as_str(),
            Some(pw(st, "carol", "carol").as_str()),
            "[{}] the switched frame is pw(carol, carol): {v}",
            b.name
        );
        assert_eq!(
            v["i"].as_str(),
            Some(pw(st, "carol", &alice).as_str()),
            "[{}] the granted invoker is pw(carol, alice): {v}",
            b.name
        );
        assert_ne!(v["s"], v["i"], "[{}] invoker != subject still detects a switched frame", b.name);
        assert!(!v.to_string().contains(&alice), "[{}] the real caller reached the answer: {v}", b.name);
    }
}

/// N5: without `invoker_grant` reading the invoker is refused.
async fn idpw_native_ungranted_invoker_is_refused() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let at = tok(&uniq("alice"));
        let r = nget(&w, Some(&at), "natcarolng:who").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", b.name, r.text);
        assert!(r.text.contains(crate::tests::invoker_chain_tests::NO_GRANT), "[{}] {}", b.name, r.text);
    }
}

/// N6: `claim` follows the operator's allow-list; `sub` is never allowed through.
async fn idpw_native_claims_follow_the_allow_list() {
    for b in bk() {
        for (m, allow_dept) in [(Mode::Pairwise, false), (Mode::Claims, true)] {
            let Some(w) = native_world(b.store.clone(), m) else { return };
            let carol = uniq("carol");
            let ct = token_with(&carol, json!({"email": "carol@example.com", "dept": "eng"}));
            let v = nprobe(&w, &ct, "natanon:who").await;
            assert!(v["sub"].is_null(), "[{}] claim(\"sub\") is none: {v}", b.name);
            assert!(v["email"].is_null(), "[{}] claim(\"email\") is none: {v}", b.name);
            if allow_dept {
                assert_eq!(v["dept"], "eng", "[{}] an allow-listed claim returns its value: {v}", b.name);
            } else {
                assert!(v["dept"].is_null(), "[{}] a claim off the allow-list is none: {v}", b.name);
            }
            assert_eq!(v["an"], false, "[{}] control: authenticated", b.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_native_runs_ungranted_claims_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_native_runs_as_owner_and_invoker,
        idpw_native_ungranted_invoker_is_refused,
        idpw_native_claims_follow_the_allow_list,
    );
}

/// N7: under a delegation the native reads `delegated`, never the actor; without one, none.
async fn idpw_native_actor_is_delegated() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let (alice, at, bob, bt) = pair();
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let v = nprobe(&w, &dt, "natcarol:who").await;
        assert_eq!(
            v["s"].as_str(),
            Some(pw(w.store.as_ref(), "carol", &alice).as_str()),
            "[{}] control: the delegating subject, pairwise: {v}",
            b.name
        );
        assert_eq!(v["a"].as_str(), Some("delegated"), "[{}] a native's actor() is the fixed string: {v}", b.name);
        assert!(!v.to_string().contains(&bob), "[{}] the actor's real subject reached the answer: {v}", b.name);
        let own = nprobe(&w, &bt, "natcarol:who").await;
        assert_eq!(
            own["s"].as_str(),
            Some(pw(w.store.as_ref(), "carol", &bob).as_str()),
            "[{}] control: bob's own call: {own}",
            b.name
        );
        assert!(own["a"].is_null(), "[{}] no delegation, no actor: {own}", b.name);
    }
}

/// N8: a disclosing host answers real values to a native verb, as to a guest (a control that holds before the change).
async fn idpw_native_disclosing_reads_real() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Disclose) else { return };
        let (alice, at, bob, _bt) = pair();
        let ct = token_with(&alice, json!({"dept": "eng"}));
        let v = nprobe(&w, &ct, "natcarol:who").await;
        assert_eq!(v["s"].as_str(), Some(alice.as_str()), "[{}] disclosing: the real subject: {v}", b.name);
        assert_eq!(v["i"].as_str(), Some(alice.as_str()), "[{}] disclosing: the real invoker: {v}", b.name);
        assert_eq!(v["dept"], "eng", "[{}] disclosing: every claim: {v}", b.name);
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let d = nprobe(&w, &dt, "natcarol:who").await;
        assert_eq!(d["a"].as_str(), Some(bob.as_str()), "[{}] disclosing: the actor id: {d}", b.name);
    }
}

/// N9: no key and no disclosure fails the frame with `internal`, even when the handler swallows the error, and
/// nothing the handler buffered is committed. Keyless reads that need no key still answer.
async fn idpw_native_keyless_fails_closed() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Keyless) else { return };
        let alice = uniq("alice");
        let at = tok(&alice);
        let ct = tok("carol");
        // Control: a native that needs no key answers, and an anonymous caller (no key needed) reads none.
        let r = nget(&w, Some(&at), "natplain:who").await;
        is_ok(&r, "natplain:who keyless");
        let r = nget(&w, None, "natanon:who").await;
        is_ok(&r, "natanon:who anonymous keyless");
        assert!(j(&r.text)["s"].is_null(), "[{}] anonymous reads none: {}", b.name, r.text);
        for route in ["natanon:who", "natswallow:who"] {
            let r = nget(&w, Some(&at), route).await;
            assert_eq!(
                (r.status.as_u16(), r.json["restact_code"].as_str()),
                (500, Some("internal")),
                "[{}] {route} keyless must fail: {}",
                b.name,
                r.text
            );
            assert!(r.text.contains("identity key"), "[{}] {route} names the missing key: {}", b.name, r.text);
            assert!(!r.text.contains(&alice), "[{}] {route} leaked the caller: {}", b.name, r.text);
        }
        // A write buffered before the fault is not committed, whether the handler propagates the error or swallows it.
        for (route_stem, how) in [("natbuf", "propagates"), ("natswbuf", "swallows")] {
            let o = uniq("idpwbuf");
            let bound = format!("natbuf-{o}");
            w.obj(&ct, &format!("{route_stem}/{bound}")).await;
            let r = w.hit(&ct, &format!("{route_stem}/{bound}:run")).await;
            assert_eq!(
                (r.status.as_u16(), r.json["restact_code"].as_str()),
                (500, Some("internal")),
                "[{}] {route_stem} keyless must fail: {}",
                b.name,
                r.text
            );
            assert_eq!(
                w.text(&ct, &format!("{route_stem}/{bound}"), "buffered").await,
                "",
                "[{}] a write buffered before the fault was committed by a handler that {how}",
                b.name
            );
        }
        // A composer that catches the failure reads the host code `internal`.
        let bob = tok(&uniq("bob"));
        let src = r#"function hostCode(e){ var m=String((e&&e.message)||""); return m.indexOf("\u0001restact-host-error\u0001")===0 ? m.split("\u0001")[2] : null; }
function invoke(i){ try { return "ok:" + compose("natanon:who",""); } catch(e) { return "caught:" + hostCode(e); } }"#;
        let comp = deploy_probe(&w, &bob, "calls=natanon:who", src).await;
        let r = w.hit(&at, &comp).await;
        is_ok(&r, &comp);
        assert_eq!(r.text, "caught:internal", "[{}] the composer reads internal: {}", b.name, r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_native_actor_disclosing_keyless_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_native_actor_is_delegated,
        idpw_native_disclosing_reads_real,
        idpw_native_keyless_fails_closed,
    );
}

/// N9 control: with a key the same two writers commit what they buffered, so N9's empty read is the latch's doing.
async fn idpw_native_keyed_writers_commit() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let ct = tok("carol");
        for route_stem in ["natbuf", "natswbuf"] {
            let bound = uniq("idpwbuf");
            w.obj(&ct, &format!("{route_stem}/{bound}")).await;
            let r = w.hit(&ct, &format!("{route_stem}/{bound}:run")).await;
            assert_eq!(r.status.as_u16(), 200, "[{}] {route_stem} keyed: {}", b.name, r.text);
            assert_eq!(
                w.text(&ct, &format!("{route_stem}/{bound}"), "buffered").await,
                "yes",
                "[{}] {route_stem} keyed must commit",
                b.name
            );
        }
    }
}

/// N9 effects: after the keyless fault every later side effect is refused with `internal` and reaches nothing,
/// not a foreign object, not the event bus, not a composed verb; the keyed control reaches both.
async fn idpw_native_keyless_refuses_later_effects() {
    for b in bk() {
        for (mode, keyed) in [(Mode::Keyless, false), (Mode::Pairwise, true)] {
            let Some((w, log, bus)) = native_world_log(b.store.clone(), mode) else { return };
            let ct = tok("carol");
            let (bound, foreign, topic) = (uniq("idpwfx"), uniq("idpwfxforeign"), uniq("idpwfxtopic"));
            w.obj(&ct, &format!("natfx/{bound}")).await;
            w.obj(&ct, &foreign).await;
            // The verb runs as its owner, carol, who owns the topic. A store write puts no onCreate in the ring.
            let topic_attrs: crate::store::Attrs =
                [("k".to_string(), json!("v")), ("$owner".to_string(), json!("carol"))].into_iter().collect();
            b.store.put_attrs(&topic, &topic_attrs).expect("store the topic object");
            let r = w
                .req(
                    "POST",
                    &format!("/act/natfx/{bound}:run"),
                    Some(&ct),
                    Some(json!({"foreign": foreign, "topic": topic})),
                )
                .await;
            let out = log.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let (replay, _rx) = bus.subscribe(&topic, 0);
            if keyed {
                assert_eq!(r.status.as_u16(), 200, "[{}] control: {}", b.name, r.text);
                assert_eq!(w.text(&ct, &foreign, "leak").await, "yes", "[{}] control: the foreign write lands", b.name);
                assert!(!replay.is_empty(), "[{}] control: the event reaches the bus: {out:?}", b.name);
                assert_eq!(
                    (out[3].as_str(), out[8].as_str(), out[9].as_str()),
                    ("ok", "ok", "ok"),
                    "[{}] control outcomes: {out:?}",
                    b.name
                );
            } else {
                assert_eq!(
                    (r.status.as_u16(), r.json["restact_code"].as_str()),
                    (500, Some("internal")),
                    "[{}] the frame fails: {}",
                    b.name,
                    r.text
                );
                assert_eq!(out.len(), 10, "[{}] the handler ran to the end: {out:?}", b.name);
                let names = [
                    "set",
                    "set_value",
                    "remove",
                    "set_at",
                    "set_value_at",
                    "remove_at",
                    "set_subject",
                    "set_subject_at",
                    "publish",
                    "compose",
                ];
                for (n, c) in names.iter().zip(&out) {
                    assert_eq!(c, "internal", "[{}] {n} after the fault must be refused: {out:?}", b.name);
                }
                assert_eq!(
                    w.text(&ct, &foreign, "leak").await,
                    "",
                    "[{}] a foreign write after the fault landed",
                    b.name
                );
                assert_eq!(
                    w.text(&ct, &foreign, "leakv").await,
                    "",
                    "[{}] a foreign typed write after the fault landed",
                    b.name
                );
                assert_eq!(
                    w.text(&ct, &foreign, "seed").await,
                    "1",
                    "[{}] a foreign remove after the fault landed",
                    b.name
                );
                assert!(
                    replay.is_empty(),
                    "[{}] an event published after the fault reached the bus: {} events",
                    b.name,
                    replay.len()
                );
            }
        }
    }
}

/// N10: an anonymous caller reads no subject and no invoker, and is anonymous.
async fn idpw_native_anonymous_caller() {
    for b in bk() {
        let Some(w) = native_world(b.store.clone(), Mode::Pairwise) else { return };
        let alice = uniq("alice");
        let at = tok(&alice);
        // Control: the same route answers a named caller a pairwise name, so a null below is not a dead route.
        let named = nprobe(&w, &at, "natcarol:who").await;
        assert_eq!(
            named["s"].as_str(),
            Some(pw(w.store.as_ref(), "carol", &alice).as_str()),
            "[{}] control: {named}",
            b.name
        );
        let r = nget(&w, None, "natcarol:who").await;
        is_ok(&r, "anonymous");
        let v = j(&r.text);
        assert!(v["s"].is_null() && v["i"].is_null(), "[{}] anonymous has no subject or invoker: {v}", b.name);
        assert_eq!(v["an"], true, "[{}] {v}", b.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idpw_native_keyed_keyless_anonymous_cases() {
    crate::tests::test_support::run_async_cases!(
        idpw_native_keyed_writers_commit,
        idpw_native_keyless_refuses_later_effects,
        idpw_native_anonymous_caller,
    );
}
