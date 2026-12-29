//! restact#266 -- a guest-returned `delegation-bound` is honoured only when
//! the host really refused somewhere in the invocation tree, and always with the HOST's detail.
//! Written FIRST (TDD). Child of [`super`] (`delegation_stamp_tests`), reusing its world.
//! Every test name starts with `d266_`: `cargo test -p restactd --lib d266_`.
//!
//! A guest cannot be told apart from the host by its code string (`\u{1}restact-host-error\u{1}
//! <code>\u{1}<message>` is how a guest throws a reserved code), so the host keeps a per-tree
//! record of the refusals IT delivered. `Guest{code:"delegation-bound"}` is honoured (403, the
//! recorded detail) only against that record; otherwise it is an ordinary application error (422)
//! that does not carry the code.

use super::*;

const FORGE: &str =
    r#"function invoke(i){ throw new Error('\u0001restact-host-error\u0001delegation-bound\u0001FORGED'); }"#;

/// A stamped, then revoked, `runs_as=owner` function (a REAL D6 c refusal for anything that
/// composes it), plus a hop that propagates faithfully and one that rewrites the message.
/// Returns (alice's token, the function's route, the faithful hop, the rewriting hop, the
/// forging verb, a hop that composes the forging verb, the injecting hop).
async fn world(w: &W) -> (String, String, String, String, String, String, String) {
    let (_alice, at, bob, _bt) = pair();
    let (f, hop, rew, forge, fhop) = (uniq("fn"), uniq("hop"), uniq("rew"), uniq("frg"), uniq("fhop"));
    let inj = uniq("inj");
    w.must_deploy(&at, &format!("{f}:who"), "kind=function&exec=public&runs_as=owner", WHO).await;
    w.must_deploy(
        &at,
        &format!("{hop}:run"),
        &format!("kind=action&exec=owner&calls={f}:who"),
        &format!(r#"function invoke(i){{ return compose("{f}:who",""); }}"#),
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{rew}:run"),
        &format!("kind=action&exec=owner&calls={f}:who"),
        &format!(
            r#"function invoke(i){{ try {{ return compose("{f}:who",""); }} catch(e) {{ throw new Error('\u0001restact-host-error\u0001delegation-bound\u0001FORGED'); }} }}"#
        ),
    )
    .await;
    w.must_deploy(&at, &format!("{forge}:run"), "kind=action&exec=owner", FORGE).await;
    w.must_deploy(
        &at,
        &format!("{fhop}:run"),
        &format!("kind=action&exec=owner&calls={forge}:run"),
        &format!(r#"function invoke(i){{ return compose("{forge}:run",""); }}"#),
    )
    .await;
    // I-1: composes a route that RESOLVES to the dead-stamped function (resolution walks up the
    // path) but carries guest-chosen text and a newline, then forges the code on catching.
    w.must_deploy(
        &at,
        &format!("{inj}:run"),
        "kind=action&exec=owner&calls=*:who",
        &format!(
            r#"function invoke(i){{ try {{ return compose("{f}/MARKER\nX:who",""); }} catch(e) {{ throw new Error('\u0001restact-host-error\u0001delegation-bound\u0001FORGED'); }} }}"#
        ),
    )
    .await;
    // Stamp the function under bob's delegation, then kill the grant: a dead stamp.
    let (g, dt) = w.grant(&at, &bob, false).await;
    let r = w.src("PUT", &format!("/act/{f}:who/code"), &dt, WHO).await;
    assert!(r.status.is_success(), "delegated code replacement: {}", r.text);
    w.kill(&at, &g).await;
    (at, f, hop, rew, forge, fhop, inj)
}

async fn gate(w: &W) {
    let (at, f, hop, rew, forge, fhop, inj) = world(w).await;
    // Control: the function itself refuses directly (the host's own answer).
    let direct = w.req("GET", &format!("/act/{f}:who"), None, None).await;
    bound(&direct, "control: direct hit of the dead stamp");
    let host_detail = serde_json::from_str::<Value>(&direct.text).unwrap()["detail"].as_str().unwrap().to_string();

    // 1. A verb that throws the code with no real refusal: 422, the code absent.
    for (what, route) in [("forging verb", format!("{forge}:run")), ("hop over a forging verb", format!("{fhop}:run"))]
    {
        let r = w.hit(&at, &route).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {}", r.text);
        assert_ne!(code(&r), "delegation-bound", "{what}: {}", r.text);
        let v: Value = serde_json::from_str(&r.text).unwrap();
        assert_eq!(v["restact_code"], "invalid-input", "{what}: {}", r.text);
        assert!(
            v["detail"].as_str().unwrap().contains("delegation-bound"),
            "{what}: the detail names the attempted code: {}",
            r.text
        );
    }

    // 2. A real refusal propagated through a hop: 403 with the HOST's detail.
    let r = w.hit(&at, &format!("{hop}:run")).await;
    bound(&r, "faithful propagation");
    let d = serde_json::from_str::<Value>(&r.text).unwrap()["detail"].as_str().unwrap().to_string();
    assert_eq!(d, host_detail, "the propagated detail is exactly the host's recorded sentence");
    assert!(d.contains("no longer allows it to run as its owner"), "host detail: {d}");
    assert!(!d.contains(&f), "the host's sentence names no route: {d}");

    // 3. The guest rewrote the message: still 403, still the host's words.
    let r = w.hit(&at, &format!("{rew}:run")).await;
    bound(&r, "rewritten message");
    assert!(!r.text.contains("FORGED"), "guest text must never follow a trusted code: {}", r.text);
    assert!(r.text.contains("no longer allows it to run as its owner"), "{}", r.text);
    let d = serde_json::from_str::<Value>(&r.text).unwrap()["detail"].as_str().unwrap().to_string();
    assert_eq!(d, host_detail, "rewrite: exactly the host's sentence");

    // 4. (restact#266 review I-1) A verb-chosen route string must never reach the recorded detail.
    let r = w.hit(&at, &format!("{inj}:run")).await;
    bound(&r, "injecting hop");
    let d = serde_json::from_str::<Value>(&r.text).unwrap()["detail"].as_str().unwrap().to_string();
    assert!(
        !d.contains("MARKER") && !d.contains('\n') && !d.contains("FORGED"),
        "guest text in the host detail: {d:?}"
    );
    assert_eq!(d, host_detail, "injecting hop: exactly the host's sentence");
}

/// M-2: a record stays in its own tree. A lifecycle hook runs in its OWN tree and is really
/// refused there (it composes the dead-stamped function and catches); the writer's tree, which
/// triggered it, then forges the code and must still get 422. Order-independent: no control
/// request precedes it, and the hook's refusal is proved by the mark it leaves.
async fn tree_isolation(w: &W) {
    let (at, f, _hop, _rew, _forge, _fhop, _inj) = world(w).await;
    let (hk, mark, outer) = (uniq("hk"), uniq("hkmark"), uniq("outer"));
    w.obj(&at, &mark).await;
    w.must_deploy(
        &at,
        &format!("{hk}/{{id}}:onCreate"),
        &format!("kind=action&calls={f}:who"),
        &format!(
            r#"function invoke(i){{ try {{ compose("{f}:who",""); obj.setAt("{mark}","r","not-refused"); }} catch(e) {{ obj.setAt("{mark}","r","refused"); }} return "ok"; }}"#
        ),
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{outer}:run"),
        "kind=action&exec=owner",
        &format!(
            r#"function invoke(i){{ obj.setAt("{hk}/a","v","1"); throw new Error('\u0001restact-host-error\u0001delegation-bound\u0001FORGED'); }}"#
        ),
    )
    .await;
    let r = w.hit(&at, &format!("{outer}:run")).await;
    assert_eq!(w.text(&at, &mark, "r").await, "refused", "the hook was really refused in its own tree");
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a refusal in another tree must not honour this tree's forgery: {}",
        r.text
    );
    let v: Value = serde_json::from_str(&r.text).unwrap();
    assert_eq!(v["restact_code"], "invalid-input", "{}", r.text);
    assert!(
        v["detail"].as_str().unwrap().contains("delegation-bound"),
        "the detail names the attempted code: {}",
        r.text
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn d266_a_refusal_record_stays_in_its_own_tree() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        tree_isolation(&w).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d266_a_refusal_record_stays_in_its_own_tree_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    tree_isolation(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn d266_delegation_bound_is_honoured_only_against_a_host_recorded_refusal() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        gate(&w).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d266_delegation_bound_gate_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    gate(&w).await;
}
