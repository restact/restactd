//! Same-level precedence is deterministic (restact#370).
//!
//! Two definitions at the same depth can both match one concrete path: `ws/1/{id}:x` and
//! `ws/{id}/p:x` both match `ws/1/p`. The rule: compare the patterns segment by segment from the
//! left; at the first segment where one has a literal and the other a wildcard, the literal wins.
//! So `ws/1/{id}:x` wins, whichever was deployed first, on the node that did the deploys, after
//! a restart, on a peer, after a redeploy, for verb dispatch, `resolve_kind` and lifecycle hooks.
//!
//! The registry-level cases (`verbs`, declared properties, natives, three-way sets) are unit
//! tests in `registry.rs`. This module drives the whole host: every store backend of
//! `grants_tests::backends`, both deploy orders, and a node rebuilt from the store (which
//! orders the stored definitions its own way, and on PostgreSQL by the database collation).
//! The process-isolation cell is CORE/RES-05 in `scripts/conformance-test.sh`.

use axum::http::StatusCode;

use crate::policy::ObjectBinding;
use crate::tests::anchored_definitions_tests::{enc, have_runner, raw, Node};
use crate::tests::grants_tests::backends;
use crate::wasm_exec::VerbKind;

/// The leftmost-literal pattern (a function) and the crossed one (an action).
const LEFT: &str = "ws/1/{id}:x";
const RIGHT: &str = "ws/{id}/p:x";
/// The concrete path both match.
const PATH: &str = "ws/1/p";

async fn deploy_pair(n: &Node, left_first: bool) {
    if left_first {
        assert_eq!(n.deploy_kind("bob", &n.p(LEFT), "L", "function", "").await.status, StatusCode::CREATED);
        assert_eq!(n.deploy_kind("bob", &n.p(RIGHT), "R", "action", "").await.status, StatusCode::CREATED);
    } else {
        assert_eq!(n.deploy_kind("bob", &n.p(RIGHT), "R", "action", "").await.status, StatusCode::CREATED);
        assert_eq!(n.deploy_kind("bob", &n.p(LEFT), "L", "function", "").await.status, StatusCode::CREATED);
    }
}

/// Dispatch, `resolve_kind` and the descriptor path all name the left-to-right winner.
async fn assert_left_wins(n: &Node, cell: &str) {
    let concrete = format!("{}:x", n.p(PATH));
    assert_eq!(
        n.st.exec.resolve_kind(&concrete),
        Some(VerbKind::Function),
        "[{cell}] resolve_kind names the function on the leftmost-literal pattern"
    );
    let r = raw(&n.st, "GET", &format!("/act/{concrete}"), Some(n.tok("carol")), None, "").await;
    assert_eq!(r.status, StatusCode::OK, "[{cell}] dispatch reaches the leftmost-literal verb: {}", r.text);
    assert!(r.text.contains("ran:L") && !r.text.contains("ran:R"), "[{cell}] ran the wrong verb: {}", r.text);
    let meta = raw(&n.st, "GET", &format!("/act/{}/meta", enc(&concrete)), Some(n.tok("bob")), None, "").await;
    if meta.status == StatusCode::OK {
        let route = meta.json["verb"]["route"].as_str().unwrap_or("");
        assert!(route.is_empty() || route == n.p(LEFT), "[{cell}] meta names {route}");
    }
}

#[tokio::test]
async fn crossed_pair_resolves_to_the_same_verb_in_both_deploy_orders_on_every_node() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for left_first in [true, false] {
            let order = if left_first { "left first" } else { "right first" };
            let n = Node::on(b.store.clone(), &runner, ObjectBinding::Implicit, None);
            // A peer that exists before the deploys and learns of them one route at a time.
            let peer = n.rebuilt();
            deploy_pair(&n, left_first).await;
            let cell = |what: &str| format!("{}/{order}/{what}", b.name);

            assert_left_wins(&n, &cell("the node that deployed")).await;

            // Redeploying either side does not flip it.
            assert_eq!(n.deploy_kind("bob", &n.p(RIGHT), "R", "action", "").await.status, StatusCode::CREATED);
            assert_left_wins(&n, &cell("after redeploying the loser")).await;
            assert_eq!(n.deploy_kind("bob", &n.p(LEFT), "L", "function", "").await.status, StatusCode::CREATED);
            assert_left_wins(&n, &cell("after redeploying the winner")).await;

            // The full reload.
            n.st.exec.reload_all();
            assert_left_wins(&n, &cell("after reload_all")).await;

            // A node built from the store (a restart, or a process-isolation worker's rebuild).
            assert_left_wins(&n.rebuilt(), &cell("rebuilt from the store")).await;

            // A peer told about the two routes, in each notification order.
            for notify_left_first in [true, false] {
                let (a, c) = (n.p(LEFT), n.p(RIGHT));
                let seq = if notify_left_first { [a, c] } else { [c, a] };
                for route in seq {
                    peer.st.exec.reload_route(&route);
                }
                let what = if notify_left_first { "peer, left notified first" } else { "peer, right notified first" };
                assert_left_wins(&peer, &cell(what)).await;
            }
        }
    }
}

#[tokio::test]
async fn a_crossed_pair_of_hooks_fires_the_leftmost_literal_one_in_every_cell() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for left_first in [true, false] {
            let order = if left_first { "left first" } else { "right first" };
            let n = Node::on(b.store.clone(), &runner, ObjectBinding::Implicit, None);
            let tag = n.tag.clone();
            let hook = |label: &str| {
                format!(
                    r#"function invoke(i){{
  var e = {{}}; try {{ e = JSON.parse(i); }} catch (x) {{}}
  var o = String(e.object || "direct").replace(/[^A-Za-z0-9]/g, "_");
  try {{ obj.setAt("hk{tag}/hits", "{label}_" + o, "1"); }} catch (x) {{}}
  return "ok";
}}"#
                )
            };
            let put_hook = |route: String, label: &'static str| {
                let n = &n;
                let src = hook(label);
                async move {
                    let q =
                        format!("verb={route}&kind=action&object=allow&lang=text/javascript&wall_ms=30000&exec=public");
                    raw(&n.st, "POST", &format!("/act/modules?{q}"), Some(n.tok("bob")), Some("text/javascript"), &src)
                        .await
                }
            };
            let l = n.p("ws/1/{id}:onCreate");
            let r = n.p("ws/{id}/p:onCreate");
            if left_first {
                assert_eq!(put_hook(l.clone(), "L").await.status, StatusCode::CREATED);
                assert_eq!(put_hook(r.clone(), "R").await.status, StatusCode::CREATED);
            } else {
                assert_eq!(put_hook(r.clone(), "R").await.status, StatusCode::CREATED);
                assert_eq!(put_hook(l.clone(), "L").await.status, StatusCode::CREATED);
            }
            let target = n.p("ws/1/p");
            let hits = format!("hk{tag}/hits");
            let fired = |who: &'static str| {
                let (n, hits, target) = (&n, hits.clone(), target.clone());
                async move {
                    let g = raw(&n.st, "GET", &format!("/act/{hits}"), Some(n.tok(who)), None, "").await;
                    let key = target.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
                    (g.text.contains(&format!("\"L_{key}\"")), g.text.contains(&format!("\"R_{key}\"")))
                }
            };

            // Live node: creating the object fires exactly the leftmost-literal hook. bob's hooks run
            // only on an object bob may read.
            let body = r#"{"k":"v","$policy":{"read":["public"]}}"#;
            let uri = format!("/act/{target}");
            let made = raw(&n.st, "PUT", &uri, Some(n.tok("carol")), Some("application/json"), body).await;
            assert_eq!(made.status, StatusCode::CREATED, "{}", made.text);
            let (l_ran, r_ran) = fired("bob").await;
            assert!(l_ran || r_ran, "[{}/{order}/live] control: a hook fired at all (L={l_ran} R={r_ran})", b.name);
            assert!(l_ran, "[{}/{order}/live] the leftmost-literal hook fired (R fired instead: {r_ran})", b.name);
            assert!(!r_ran, "[{}/{order}/live] and the crossed one did not", b.name);

            // A node rebuilt from the store: same hook.
            assert_eq!(n.delete_obj("carol", &target).await.status, StatusCode::NO_CONTENT);
            assert_eq!(n.delete_obj("bob", &hits).await.status, StatusCode::NO_CONTENT, "clear the hits object");
            let re = n.rebuilt();
            let made = raw(&re.st, "PUT", &uri, Some(re.tok("carol")), Some("application/json"), body).await;
            assert_eq!(made.status, StatusCode::CREATED, "{}", made.text);
            let (l_ran, r_ran) = fired("bob").await;
            assert!(l_ran && !r_ran, "[{}/{order}/rebuilt] hook parity after a restart: L={l_ran} R={r_ran}", b.name);
        }
    }
}

#[tokio::test]
async fn a_literal_further_right_never_outranks_an_earlier_literal_over_http() {
    // `a/b/{id}/{id}` (two literals) against `a/{id}/c/d` (three): the first differing
    // segment decides, so the two-literal pattern wins in both deploy orders.
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        for early_first in [true, false] {
            let n = Node::on(b.store.clone(), &runner, ObjectBinding::Implicit, None);
            let (early, late) = (n.p("a/b/{id}/{id}:x"), n.p("a/{id}/c/d:x"));
            if early_first {
                assert_eq!(n.deploy("bob", &early, "early", "").await.status, StatusCode::CREATED);
                assert_eq!(n.deploy("bob", &late, "late", "").await.status, StatusCode::CREATED);
            } else {
                assert_eq!(n.deploy("bob", &late, "late", "").await.status, StatusCode::CREATED);
                assert_eq!(n.deploy("bob", &early, "early", "").await.status, StatusCode::CREATED);
            }
            for (cell, node) in [("live", &n), ("rebuilt", &n.rebuilt())] {
                let r = node.invoke("carol", &format!("{}:x", node.p("a/b/c/d"))).await;
                assert!(
                    r.text.contains("ran:early"),
                    "[{}/early_first={early_first}/{cell}] the earlier literal wins: {} {}",
                    b.name,
                    r.status,
                    r.text
                );
            }
        }
    }
}
