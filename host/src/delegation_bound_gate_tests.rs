//! restact#266 / stackumi ruling 61 -- a guest-returned `delegation-bound` is honoured only when
//! the host really refused somewhere in the invocation tree, and always with the HOST's detail.
//! Written FIRST (TDD). Child of [`super`] (`delegation_stamp_tests`), reusing its world.
//! Every test name starts with `d266_`: `cargo test -p restact-host --lib d266_`.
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
/// forging verb, a hop that composes the forging verb).
async fn world(w: &W) -> (String, String, String, String, String, String) {
    let (_alice, at, bob, _bt) = pair();
    let (f, hop, rew, forge, fhop) = (uniq("fn"), uniq("hop"), uniq("rew"), uniq("frg"), uniq("fhop"));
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
    // Stamp the function under bob's delegation, then kill the grant: a dead stamp.
    let (g, dt) = w.grant(&at, &bob, false).await;
    let r = w.src("PUT", &format!("/v1/{f}:who/code"), &dt, WHO).await;
    assert!(r.status.is_success(), "delegated code replacement: {}", r.text);
    w.kill(&at, &g).await;
    (at, f, hop, rew, forge, fhop)
}

async fn gate(w: &W) {
    let (at, f, hop, rew, forge, fhop) = world(w).await;
    // Control: the function itself refuses directly (the host's own answer).
    let direct = w.req("GET", &format!("/v1/{f}:who"), None, None).await;
    bound(&direct, "control: direct hit of the dead stamp");
    let host_detail = serde_json::from_str::<Value>(&direct.text).unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. A verb that throws the code with no real refusal: 422, the code absent.
    for (what, route) in [("forging verb", format!("{forge}:run")), ("hop over a forging verb", format!("{fhop}:run"))] {
        let r = w.hit(&at, &route).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {}", r.text);
        assert_ne!(code(&r), "delegation-bound", "{what}: {}", r.text);
        assert!(!r.text.contains("delegation-bound"), "{what}: the code must be absent: {}", r.text);
    }

    // 2. A real refusal propagated through a hop: 403 with the HOST's detail.
    let r = w.hit(&at, &format!("{hop}:run")).await;
    bound(&r, "faithful propagation");
    let d = serde_json::from_str::<Value>(&r.text).unwrap()["detail"].as_str().unwrap().to_string();
    assert!(d.contains("no longer allows it to run as its owner"), "host detail: {d}");
    assert!(d.contains(&format!("{f}:who")), "names the refused route: {d}");
    let _ = &host_detail;

    // 3. The guest rewrote the message: still 403, still the host's words.
    let r = w.hit(&at, &format!("{rew}:run")).await;
    bound(&r, "rewritten message");
    assert!(!r.text.contains("FORGED"), "guest text must never follow a trusted code: {}", r.text);
    assert!(r.text.contains("no longer allows it to run as its owner"), "{}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn d266_delegation_bound_is_honoured_only_against_a_host_recorded_refusal() {
    for b in bk() {
        let _ = &b.name;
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
