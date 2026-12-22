//! ADR-0109 D11 -- `identity.actor()` (`caller.actor()` in a JS verb).
//! Every JS verb here probes the API without
//! throwing when it is absent (`typeof caller.actor === "function"`), so a run against the
//! tree before the WIT method / js-runner binding exists reports the sentinel `NOAPI` in an
//! assertion message instead of a harness error, and the CONTROL assertion that precedes
//! each actor assertion (the frame's `subject`) stays green.
//!
//! Compiled as a child of [`super`] (`delegation_stamp_tests`), like `prov`, reusing its
//! world (`W`, `pair`, `bk`, `finish`). Every test name starts with `idactor_` so one filter
//! selects the file: `cargo test -p restactd --lib idactor_` (CI: the `idactor_` steps in ci.yml).
//! The native-verb test lives in `host/tests/adr0109_actor_native.rs` (it needs an embedder
//! `HostBuilder`; keeping it out of the lib keeps this file compiling before `NativeCtx::actor`
//! exists).
//!
//! **Pinned choices** (the implementer follows them; escalate, do not weaken):
//! - WIT: `actor: func() -> option<string>;` on the `identity` interface of
//!   `rest-act:plugin@0.1.0` (ambient, no deploy grant).
//! - JS: `caller.actor()` returns a string (see Value below), and `null` or `undefined` when
//!   there is none (these tests read it as `caller.actor() || null`).
//! - Native: `NativeCtx::actor(&self) -> Option<String>` (see the integration test).
//! - Value: the fixed string `delegated` on a host that does not disclose (the actor id on one that does).
//!   Never the delegating subject, never a grant id, never a pairwise form of the actor.
//! - Read from the frame record (`HostState.actor`), so it holds across composition, a
//!   `runs_as` switch, hooks, registration firings and async operations (D6 a), and a
//!   stamped frame reports the STAMP's actor even under the actor's own bearer (D6 c).
//!
//! **Both executor backends:** the in-process executor (every test, over mem/fs/PostgreSQL
//! via `bk()`) and `RESTACT_ISOLATION=process` (`idactor_frames_under_process_isolation`, the
//! real host binary as the worker): the worker wire must carry the record and the
//! guest must read it there.

use super::*;

// ---- the world --------------------------------------------------------------

/// `RESTACT_ISOLATION=process`: a `ProcessExecutor` over an `FsStore`, the real host binary
/// as the worker (same construction as `prov`'s `Pw::process`).
fn process_world() -> Option<W> {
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
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
        .expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(host);
    let st = crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default());
    Some(W::from(finish(st, &store), store, Some(dir)))
}

/// The expression every probe uses. `NOAPI` = the binding does not exist yet.
const ACTOR_EXPR: &str = r#"(typeof caller.actor === "function" ? (caller.actor() || null) : "NOAPI")"#;

/// Returns `{s: <subject|null>, a: <actor|null|"NOAPI">}` as its body. No writes.
fn probe_src() -> String {
    format!(r#"function invoke(i){{ return JSON.stringify({{s: caller.subject() || null, a: {ACTOR_EXPR}}}); }}"#)
}

/// As [`probe_src`], and records the same JSON on `mark` (member `seen`), so a frame that
/// has no response channel (hook, registration firing, async operation) is observable.
fn probe_mark_src(mark: &str) -> String {
    format!(
        r#"function invoke(i){{ var r = JSON.stringify({{s: caller.subject() || null, a: {ACTOR_EXPR}}}); obj.setAt("{mark}","seen",r); return r; }}"#
    )
}

/// The probe's answer from a response body.
fn seen(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| panic!("probe body is not JSON: {text:?}"))
}

/// The probe recorded on `mark` by `tok`'s read; `Value::Null` when nothing was recorded.
async fn recorded(w: &W, tok: &str, mark: &str) -> Value {
    let t = w.text(tok, mark, "seen").await;
    if t.is_empty() {
        Value::Null
    } else {
        seen(&t)
    }
}

/// Assert a probe answer: the subject first (the CONTROL half: green today), then the actor.
/// `actor = None` accepts the `NOAPI` sentinel as well as null: before the binding exists
/// "no actor" is trivially true, so every none-case is a control that is green today and
/// stays a real assertion afterwards (once the binding exists `NOAPI` can no longer appear,
/// and the positive cases in the same test are the red ones).
fn expect(
    w: impl std::borrow::Borrow<W>,
    owner: &str,
    v: &Value,
    subject: Option<&str>,
    actor: Option<&str>,
    what: &str,
) {
    // The verb is owned by `owner`, so it reads `pw(owner, caller)`; the real name must never appear.
    let store = &w.borrow().store;
    let pwn = |s: Option<&str>| s.map(|s| crate::tests::test_support::pw(store.as_ref(), owner, s));
    assert_eq!(v["s"].as_str(), pwn(subject).as_deref(), "{what}: the frame's subject (control): {v}");
    let got = v["a"].as_str();
    // A host that does not disclose answers the fixed string `delegated`, never the actor or a pairwise form of it.
    let ok = match actor {
        Some(_) => got == Some("delegated"),
        None => got.is_none() || got == Some("NOAPI"),
    };
    assert!(
        ok,
        "{what}: identity.actor() want {:?} (\"NOAPI\" = the binding is missing), got {v}",
        actor.map(|_| "delegated")
    );
    if let Some(a) = actor {
        assert!(
            !v.to_string().contains(&pwn(Some(a)).unwrap_or_default()),
            "{what}: a pairwise form of the actor reached the guest: {v}"
        );
        assert!(!v.to_string().contains(a), "{what}: the actor's real subject reached the guest: {v}");
    }
}

// =========================================================================
// the cores, shared by the in-process and process-isolation tests
// =========================================================================

/// Direct call, anonymous and own-bearer controls, and the composition hop.
/// D11: the actor in a direct call and in a composition hop; `none` under the subject's own
/// call, under the actor's OWN bearer ("including frames under the actor's own bearer"),
/// and anonymous. Never the delegating subject, never the grant id.
async fn core_direct_and_hop(w: &W, n: &str) {
    let (alice, at, bob, bt) = pair();
    let (d, hop, ho) = (uniq("ad"), uniq("ah"), uniq("aho"));
    w.obj(&at, &d).await;
    w.obj(&at, &ho).await;
    w.must_deploy(&at, &format!("{d}:run"), "kind=action&exec=public", &probe_src()).await;
    // The hop's own frame is probed too, and the inner verb's answer is embedded.
    let hop_src = format!(
        r#"function invoke(i){{ return JSON.stringify({{o: {{s: caller.subject() || null, a: {ACTOR_EXPR}}}, i: compose("{d}:run","")}}); }}"#
    );
    w.must_deploy(&at, &format!("{hop}:run"), &format!("kind=action&exec=public&calls={d}:run"), &hop_src).await;
    let (gid, dt) = w.grant(&at, &bob, false).await;

    // Controls: no delegation bounds these frames.
    let r = w.hit(&at, &format!("{d}:run")).await;
    is_ok(&r, "alice's own call");
    expect(w, &alice, &seen(&r.text), Some(&alice), None, &format!("[{n}] alice's own call"));
    let r = w.hit(&bt, &format!("{d}:run")).await;
    is_ok(&r, "bob's own bearer");
    expect(
        w,
        &alice,
        &seen(&r.text),
        Some(&bob),
        None,
        &format!("[{n}] the actor's OWN bearer (no delegation bounds it)"),
    );
    let r = w.req("POST", &format!("/act/{d}:run"), None, Some(json!({}))).await;
    is_ok(&r, "anonymous");
    expect(w, &alice, &seen(&r.text), None, None, &format!("[{n}] anonymous"));

    // Delegated, direct.
    let r = w.hit(&dt, &format!("{d}:run")).await;
    is_ok(&r, "delegated direct");
    expect(w, &alice, &seen(&r.text), Some(&alice), Some(&bob), &format!("[{n}] delegated direct call"));
    assert!(!r.text.contains(&gid), "[{n}] a grant id reached the guest: {}", r.text);

    // Delegated, composition hop: both frames see the actor.
    let r = w.hit(&dt, &format!("{hop}:run")).await;
    is_ok(&r, "delegated hop");
    let v = seen(&r.text);
    expect(w, &alice, &v["o"], Some(&alice), Some(&bob), &format!("[{n}] hop (outer frame)"));
    let inner = seen(v["i"].as_str().unwrap_or_else(|| panic!("[{n}] compose result: {v}")));
    expect(w, &alice, &inner, Some(&alice), Some(&bob), &format!("[{n}] hop (inner frame)"));
    // Control: the same hop under alice's own bearer.
    let v = seen(&w.hit(&at, &format!("{hop}:run")).await.text);
    expect(w, &alice, &v["o"], Some(&alice), None, &format!("[{n}] control hop, outer"));
    expect(w, &alice, &seen(v["i"].as_str().expect("inner")), Some(&alice), None, &format!("[{n}] control hop, inner"));
}

/// D11: "authority-switched frames". Carol's `runs_as=owner` probe, called with alice's
/// delegated token (actor bob): the frame runs as carol and still reports bob (the record
/// rides the switch unchanged), also through a composition hop into it. Controls: alice's
/// own calls report none.
async fn core_switched(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let ct = {
        let c = uniq("carol");
        (c.clone(), token(&c))
    };
    let (carol, ct) = ct;
    let (sw, hop) = (uniq("asw"), uniq("ahop"));
    w.obj(&ct, &sw).await;
    w.must_deploy(&ct, &format!("{sw}:run"), "kind=action&runs_as=owner&exec=public", &probe_src()).await;
    w.obj(&at, &hop).await;
    w.must_deploy(
        &at,
        &format!("{hop}:run"),
        &format!("kind=action&exec=public&calls={sw}:run"),
        &format!(r#"function invoke(i){{ return compose("{sw}:run",""); }}"#),
    )
    .await;
    let (_g, dt) = w.grant(&at, &bob, false).await;

    for (route, what) in [(format!("{sw}:run"), "direct"), (format!("{hop}:run"), "through a hop")] {
        let r = w.hit(&at, &route).await;
        is_ok(&r, "control");
        expect(w, &carol, &seen(&r.text), Some(&carol), None, &format!("[{n}] control, switched frame, {what}"));
        let r = w.hit(&dt, &route).await;
        is_ok(&r, "delegated");
        expect(
            w,
            &carol,
            &seen(&r.text),
            Some(&carol),
            Some(&bob),
            &format!("[{n}] delegated, switched frame, {what}"),
        );
    }
    let _ = alice;
}

/// D11 + D6 c: a verb STAMPED under delegation (bob deployed an elevated action with the
/// delegated token) reports the stamp's actor to whoever triggers it: bob's OWN bearer (the
/// case the "none under the actor's own bearer" rule excepts) and an anonymous caller.
/// Control: alice's own elevated action, triggered by bob's bearer, reports none.
async fn core_stamped(w: &W, n: &str) {
    let (alice, at, bob, bt) = pair();
    let (st, ctl) = (uniq("ast"), uniq("act"));
    w.obj(&at, &st).await;
    w.obj(&at, &ctl).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(&dt, &format!("{st}:run"), "kind=action&runs_as=owner&exec=public", &probe_src()).await;
    w.must_deploy(&at, &format!("{ctl}:run"), "kind=action&runs_as=owner&exec=public", &probe_src()).await;

    let r = w.hit(&bt, &format!("{ctl}:run")).await;
    is_ok(&r, "control");
    expect(
        w,
        &alice,
        &seen(&r.text),
        Some(&alice),
        None,
        &format!("[{n}] control: an unstamped elevated verb, bob's bearer"),
    );
    for (who, tok) in [("bob's own bearer", Some(bt.as_str())), ("an anonymous caller", None)] {
        let r = w.req("POST", &format!("/act/{st}:run"), tok, Some(json!({}))).await;
        is_ok(&r, who);
        expect(w, &alice, &seen(&r.text), Some(&alice), Some(&bob), &format!("[{n}] stamped verb, {who}"));
    }
}

/// D11: "hooks fired by a delegated write", and hook chains (D6 a). Hook A (alice's,
/// `onCreate` on the collection) writes `q`; hook B (on `q`) records its probe on `mark`.
/// Both hooks record their own `identity.actor()`. A delegated PUT -> bob in both; alice's
/// own PUT -> none in both (a hook from a non-delegated write).
async fn core_hooks(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let (c, q, ma, mb) = (uniq("hc"), uniq("hq"), uniq("hma"), uniq("hmb"));
    for o in [&q, &ma, &mb] {
        w.obj(&at, o).await;
    }
    // Hook A probes and also writes `q` (to trigger hook B).
    let a_src = format!(
        r#"function invoke(i){{ var r = JSON.stringify({{s: caller.subject() || null, a: {ACTOR_EXPR}}}); obj.setAt("{ma}","seen",r); obj.setAt("{q}","k",obj.path()); return "ok"; }}"#
    );
    w.must_deploy(&at, &format!("{c}/{{id}}:onCreate"), "kind=action", &a_src).await;
    w.must_deploy(&at, &format!("{q}:onChange"), "kind=action", &probe_mark_src(&mb)).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;

    // Control: alice's own PUT fires the chain; no actor.
    let r = w.req("PUT", &format!("/act/{c}/own"), Some(&at), Some(json!({"v": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    expect(
        w,
        &alice,
        &recorded(w, &at, &ma).await,
        Some(&alice),
        None,
        &format!("[{n}] control: hook A, non-delegated write"),
    );
    expect(
        w,
        &alice,
        &recorded(w, &at, &mb).await,
        Some(&alice),
        None,
        &format!("[{n}] control: hook B, non-delegated write"),
    );

    // Delegated PUT: a hook still runs as its registrant (alice) but reports the actor.
    let r = w.req("PUT", &format!("/act/{c}/dg"), Some(&dt), Some(json!({"v": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
    expect(
        w,
        &alice,
        &recorded(w, &at, &ma).await,
        Some(&alice),
        Some(&bob),
        &format!("[{n}] hook A, delegated write"),
    );
    expect(
        w,
        &alice,
        &recorded(w, &at, &mb).await,
        Some(&alice),
        Some(&bob),
        &format!("[{n}] hook B (chain), delegated write"),
    );
}

/// D11: "firings of registrations made under delegation": a schedule and a subscription
/// created with the delegated token both report the actor when they fire; the same
/// registrations made with alice's own bearer report none. Targets are distinct so neither
/// firing can borrow the other's label.
async fn core_registrations(w: &W, n: &str) {
    let (alice, at, bob, _bt) = pair();
    let (m_os, m_ds, m_osub, m_dsub) = (uniq("mos"), uniq("mds"), uniq("mosub"), uniq("mdsub"));
    let (a_os, a_ds, a_osub, a_dsub) = (uniq("aos"), uniq("ads"), uniq("aosub"), uniq("adsub"));
    let topic = uniq("atopic");
    w.obj(&at, &topic).await;
    for (m, a) in [(&m_os, &a_os), (&m_ds, &a_ds), (&m_osub, &a_osub), (&m_dsub, &a_dsub)] {
        w.obj(&at, m).await;
        w.obj(&at, a).await;
        w.must_deploy(&at, &format!("{a}:run"), "kind=action&exec=public", &probe_mark_src(m)).await;
    }
    let (_g, dt) = w.grant(&at, &bob, false).await;
    w.schedule(&at, &format!("{a_os}:run")).await;
    w.schedule(&dt, &format!("{a_ds}:run")).await;
    w.subscription(&at, &topic, &format!("{a_osub}:run")).await;
    w.subscription(&dt, &topic, &format!("{a_dsub}:run")).await;

    w.sweep().await;
    w.deliver(&topic).await;
    expect(
        w,
        &alice,
        &recorded(w, &at, &m_os).await,
        Some(&alice),
        None,
        &format!("[{n}] control: an ordinary schedule's firing"),
    );
    expect(
        w,
        &alice,
        &recorded(w, &at, &m_osub).await,
        Some(&alice),
        None,
        &format!("[{n}] control: an ordinary subscription's firing"),
    );
    expect(
        w,
        &alice,
        &recorded(w, &at, &m_ds).await,
        Some(&alice),
        Some(&bob),
        &format!("[{n}] a schedule made under delegation"),
    );
    expect(
        w,
        &alice,
        &recorded(w, &at, &m_dsub).await,
        Some(&alice),
        Some(&bob),
        &format!("[{n}] a subscription made under delegation"),
    );
}

// =========================================================================
// the tests
// =========================================================================

/// Direct call, composition hop, and the `none` cases (own call, actor's own bearer,
/// anonymous). Kills: `actor()` re-deriving from the request (the actor's own bearer would
/// then report itself); returning the delegating subject; the record dropped on a hop.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_direct_call_and_composition_hop() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        core_direct_and_hop(&w, b.name).await;
    }
}

/// A `runs_as=owner` switched frame, direct and through a hop.
/// Kills: `actor()` reading the switched frame's own principal; a switch that resets the
/// record.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_switched_frame() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        core_switched(&w, b.name).await;
    }
}

/// A stamped verb invoked by the actor's own bearer, and anonymously.
/// Kills: `actor()` answering none for "the actor's own bearer" without the D6 c exception.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_stamped_verb_reports_the_stamps_actor_to_any_caller() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        core_stamped(&w, b.name).await;
    }
}

/// Hooks fired by a delegated write, a hook chain, and a hook from a non-delegated write.
/// Kills: clearing the record around `fire_hook`; the chain's second hop dropping it.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_hooks_fired_by_a_delegated_write() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        core_hooks(&w, b.name).await;
    }
}

/// Firings of registrations (schedule and subscription) made under delegation.
/// Kills: the firing frame built without the stored registration's actor.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_registration_firings() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        core_registrations(&w, b.name).await;
    }
}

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

/// An asynchronous operation started under delegation reports the actor when it runs,
/// even though the grant is deleted while it is in flight (it completes under the bounds
/// captured at start, D6 a). Control: an ordinary async operation reports none.
/// Kills: the continuation dropping the record; re-deriving the actor at completion.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_async_operation_started_under_delegation() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let n = b.name;
        let (alice, at, bob, _bt) = pair();
        let (m, act) = (uniq("am"), uniq("aa"));
        w.obj(&at, &m).await;
        w.obj(&at, &act).await;
        let src = format!(
            r#"function invoke(i){{ for(var k=0;k<400000;k++){{}} var r = JSON.stringify({{s: caller.subject() || null, a: {ACTOR_EXPR}}}); obj.setAt("{m}","seen",r); return r; }}"#
        );
        w.must_deploy(&at, &format!("{act}:run"), "kind=action&exec=public", &src).await;

        let id = start_op(&w, &at, &format!("{act}:run")).await;
        let done = finish_op(&w, &at, &id).await;
        assert!(done.get("error").is_none(), "[{n}] control op failed: {done}");
        expect(
            &w,
            &alice,
            &recorded(&w, &at, &m).await,
            Some(&alice),
            None,
            &format!("[{n}] control: ordinary async op"),
        );

        let (g, dt) = w.grant(&at, &bob, false).await;
        let id = start_op(&w, &dt, &format!("{act}:run")).await;
        w.kill(&at, &g).await;
        let done = finish_op(&w, &at, &id).await;
        assert!(done.get("error").is_none(), "[{n}] the op completes under the captured bounds: {done}");
        expect(
            &w,
            &alice,
            &recorded(&w, &at, &m).await,
            Some(&alice),
            Some(&bob),
            &format!("[{n}] async op started under delegation"),
        );
    }
}

/// The other executor backend: every core with the frame executing in a re-exec'd worker
/// (`RESTACT_ISOLATION=process`). A worker that did not receive the record, or whose guest
/// cannot read it, reports none.
/// Kills: the worker wire dropping the record; the worker not restoring it onto the frame.
#[tokio::test(flavor = "multi_thread")]
async fn idactor_frames_under_process_isolation() {
    let Some(w) = process_world() else {
        return;
    };
    core_direct_and_hop(&w, "process").await;
    core_switched(&w, "process").await;
    core_stamped(&w, "process").await;
    core_hooks(&w, "process").await;
    core_registrations(&w, "process").await;
}
