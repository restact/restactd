//! restactd#1482: `/a/:x` and `/a:x` are one route, canonical form `/a:x`. The host rewrites the first to
//! the second before resolution and before any check that reads the path (authorization, a credential's
//! path scope, the delegation read-only gate), and treats the two alike in a request, a deployment and a
//! declared call graph. A `:verb` segment after a verb or a verb property is a second `:verb` segment:
//! `501 unsupported-feature` whatever the method, ahead of `401`/`403`.
//!
//! Every comparison asks "does the alias answer what the canonical spelling answers", so a cell fails on
//! the alias getting more than the canonical spelling (a bypass) or less (a twin route). Cells that pass
//! on today's tree are pinned guards. The cells need the JS runner artifact and skip loudly without it
//! (`RESTACT_REQUIRE_JS=1` makes that a failure). Names start with `va1482_`.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::store::Store;
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::anchored_definitions_tests::{have_runner, raw, R};
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, create, token, SECRET};

const JS: &str = "text/javascript";

fn rc(r: &R) -> &str {
    r.json["restact_code"].as_str().unwrap_or("")
}

/// The alias answers exactly what the canonical spelling does: the status, the problem code, and a success
/// body byte for byte. (A problem body's `instance` may legitimately differ, so it is not compared.)
fn same(n: &str, what: &str, canonical: &R, alias: &R) {
    assert_eq!(
        alias.status, canonical.status,
        "[{n}] {what}: status\n  canonical: {}\n  alias: {}",
        canonical.text, alias.text
    );
    assert_eq!(
        rc(alias),
        rc(canonical),
        "[{n}] {what}: restact_code\n  canonical: {}\n  alias: {}",
        canonical.text,
        alias.text
    );
    if canonical.status.is_success() {
        assert_eq!(alias.text, canonical.text, "[{n}] {what}: body");
    }
}

/// Deploy `route` (query-string params `extra`) as `who` with a JS body that returns `ret`.
async fn deploy(st: &Arc<AppState>, who: &str, route: &str, extra: &str, src: &str) {
    let q = format!("verb={route}&lang=text/javascript&wall_ms=30000&{extra}");
    let r = raw(st, "POST", &format!("/act/modules?{q}"), Some(&token(who)), Some(JS), src).await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.text);
}

fn returns(s: &str) -> String {
    format!(r#"function invoke(i){{ return "{s}"; }}"#)
}

async fn req(st: &Arc<AppState>, m: &str, tail: &str, who: Option<&str>) -> R {
    let t = who.map(token);
    raw(st, m, &format!("/act/{tail}"), t.as_deref(), None, "").await
}

async fn req_tok(st: &Arc<AppState>, m: &str, tail: &str, tok: Option<&str>, ctype: Option<&str>, body: &str) -> R {
    raw(st, m, &format!("/act/{tail}"), tok, ctype, body).await
}

macro_rules! each_backend {
    ($n:ident, $st:ident, $t:ident, $body:block) => {
        let Some(runner) = have_runner() else { return };
        for b in backends() {
            let $n = b.name;
            let $st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
            let $t = tag();
            let _ = ($n, &$st, &$t);
            $body
        }
    };
}

// ---- 1: the same route -------------------------------------------------------------------------------

/// The item routes `/act/<noun>/{id}` match before the dispatcher does. A `:verb` there is the noun's verb, and
/// every other id stays the item's, with the grants API mounted and without it.
async fn va1482_the_alias_reaches_the_verb_of_an_object_whose_items_have_their_own_route() {
    use tower::ServiceExt as _;
    each_backend!(n, st, t, {
        for noun in ["schedules", "subscriptions", "tokens/grants"] {
            let echo = r#"function invoke(i){ return "ran:" + i; }"#;
            deploy(&st, "alice", &format!("{noun}:f{t}"), "kind=function&exec=public", echo).await;
            deploy(&st, "alice", &format!("{noun}:a{t}"), "kind=action&exec=public", echo).await;
            for live in [true, false] {
                let send_with = |m: &str, tail: String, who: Option<&str>, body: &str, scope: Option<&str>| {
                    let mut b = axum::http::Request::builder().method(m).uri(format!("/act/{noun}{tail}"));
                    if let Some(w) = who {
                        b = b.header("authorization", format!("Bearer {}", token(w)));
                    }
                    if let Some(s) = scope {
                        b = b.header("restact-write-scope", s);
                    }
                    let scope = scope.map(str::to_string);
                    let app = crate::build_router_assembled(st.clone(), Vec::new(), live);
                    let request = b.body(axum::body::Body::from(body.to_string())).expect("request");
                    async move {
                        let resp = app.oneshot(request).await.expect("response");
                        let (parts, body) = resp.into_parts();
                        let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("body");
                        let allow = parts.headers.get("allow").cloned();
                        let cache = parts.headers.get("cache-control").cloned();
                        if let (Some(s), true) = (&scope, parts.status.is_success()) {
                            assert_eq!(parts.headers.get("restact-write-scope").expect("scope echoed"), s.as_str());
                        }
                        let text = String::from_utf8_lossy(&bytes).to_string();
                        let code = serde_json::from_str::<Value>(&text)
                            .ok()
                            .and_then(|j| j["restact_code"].as_str().map(str::to_string));
                        (parts.status, code, allow, cache, text)
                    }
                };
                let send = |m: &str, tail: String, who: Option<&str>, body: &str| send_with(m, tail, who, body, None);
                let what = |s: &str| format!("[{n}] {noun} live={live} {s}");
                // The write-scope field is taken where a verb is named and refused on an item.
                let r = send_with("POST", format!("/:a{t}"), Some("bob"), "yo", Some("none")).await;
                assert_eq!((r.0, r.4.as_str()), (StatusCode::OK, "ran:yo"), "{}", what("POST with a write scope"));
                let r = send_with("GET", format!("/none{t}"), Some("bob"), "", Some("none")).await;
                assert_eq!(r.0, StatusCode::BAD_REQUEST, "{}: {r:?}", what("an item id with a write scope"));
                let canonical = send("GET", ":%FF".into(), Some("bob"), "").await;
                let alias = send("GET", "/:%FF".into(), Some("bob"), "").await;
                assert_eq!((alias.0, &alias.4), (canonical.0, &canonical.4), "{}", what("an unreadable name"));
                let canonical = send("GET", format!(":f{t}/code"), Some("alice"), "").await;
                let alias = send("GET", format!("/:f{t}%2Fcode"), Some("alice"), "").await;
                assert_eq!(canonical.0, StatusCode::OK, "{}: {canonical:?}", what("the code"));
                assert_eq!((alias.0, &alias.4), (canonical.0, &canonical.4), "{}", what("the code"));
                let r = send("GET", format!("/:f{t}?input=hi"), Some("bob"), "").await;
                assert_eq!((r.0, r.4.as_str()), (StatusCode::OK, "ran:hi"), "{}", what("GET"));
                let r = send("GET", format!("/%3Af{t}?input=hi"), Some("bob"), "").await;
                assert_eq!((r.0, r.4.as_str()), (StatusCode::OK, "ran:hi"), "{}", what("GET, encoded colon"));
                let r = send("POST", format!("/:a{t}"), Some("bob"), "yo").await;
                assert_eq!((r.0, r.4.as_str()), (StatusCode::OK, "ran:yo"), "{}", what("POST"));
                for m in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
                    for verb in [format!("f{t}?input=x"), format!("a{t}"), format!("none{t}")] {
                        // An allowed DELETE would remove the verb for the cells after it, so bob asks.
                        for who in [Some("bob"), None] {
                            let canonical = send(m, format!(":{verb}"), who, "").await;
                            let alias = send(m, format!("/:{verb}"), who, "").await;
                            let same = (&alias.0, &alias.1, &alias.2, &alias.3)
                                == (&canonical.0, &canonical.1, &canonical.2, &canonical.3);
                            assert!(same, "{}: {alias:?} is not {canonical:?}", what(&format!("{m} {verb} {who:?}")));
                        }
                    }
                }
                let r = send("GET", format!("/none{t}"), Some("bob"), "").await;
                assert_eq!(r.0, StatusCode::NOT_FOUND, "{}: {r:?}", what("an item id"));
                let r = send("POST", format!("/none{t}"), Some("bob"), "").await;
                let refused = if live || noun != "tokens/grants" {
                    StatusCode::METHOD_NOT_ALLOWED
                } else {
                    StatusCode::NOT_FOUND
                };
                assert_eq!(r.0, refused, "{}: {r:?}", what("POST to an item id"));
            }
        }
    });
}

async fn va1482_the_alias_invokes_a_function_and_an_action_like_the_canonical_spelling() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:fx"), "kind=function&exec=public", &returns("fn-out")).await;
        deploy(&st, "alice", &format!("{t}:ax"), "kind=action&exec=public", &returns("act-out")).await;
        for who in [Some("alice"), Some("bob"), None] {
            let c = req(&st, "GET", &format!("{t}:fx"), who).await;
            assert_eq!(
                (c.status, c.text.as_str()),
                (StatusCode::OK, "fn-out"),
                "[{n}] control GET {who:?}: {}",
                c.text
            );
            same(n, &format!("GET {who:?}"), &c, &req(&st, "GET", &format!("{t}/:fx"), who).await);
            let c = req(&st, "POST", &format!("{t}:ax"), who).await;
            assert_eq!(
                (c.status, c.text.as_str()),
                (StatusCode::OK, "act-out"),
                "[{n}] control POST {who:?}: {}",
                c.text
            );
            same(n, &format!("POST {who:?}"), &c, &req(&st, "POST", &format!("{t}/:ax"), who).await);
        }
        // A wrong method is refused the same way on both spellings.
        same(
            n,
            "POST on a function",
            &req(&st, "POST", &format!("{t}:fx"), Some("alice")).await,
            &req(&st, "POST", &format!("{t}/:fx"), Some("alice")).await,
        );
        same(
            n,
            "GET on an action",
            &req(&st, "GET", &format!("{t}:ax"), Some("alice")).await,
            &req(&st, "GET", &format!("{t}/:ax"), Some("alice")).await,
        );
    });
}

async fn va1482_the_alias_on_an_id_bound_route_names_the_same_object() {
    each_backend!(n, st, t, {
        let src = r#"function invoke(i){ return JSON.stringify({p: obj.path(), k: obj.get("k")}); }"#;
        deploy(&st, "alice", &format!("{t}/{{id}}:x"), "kind=action&exec=public&object=allow", src).await;
        let r = raw(
            &st,
            "PUT",
            &format!("/act/{t}/7"),
            Some(&token("alice")),
            Some("application/json"),
            r#"{"k":"seven"}"#,
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] seed: {}", r.text);
        let c = req(&st, "POST", &format!("{t}/7:x"), Some("alice")).await;
        assert_eq!(c.status, StatusCode::OK, "[{n}] control: {}", c.text);
        assert_eq!(c.json["p"], format!("{t}/7"), "[{n}] control: the bound object path: {}", c.text);
        assert_eq!(c.json["k"], "seven", "[{n}] control: the bound object's data: {}", c.text);
        let a = req(&st, "POST", &format!("{t}/7/:x"), Some("alice")).await;
        same(n, "id-bound alias", &c, &a);
        assert_eq!(
            a.json["p"],
            format!("{t}/7"),
            "[{n}] the alias binds the concrete object, not `{t}/7/`: {}",
            a.text
        );
    });
}

async fn va1482_the_management_reads_through_the_alias_equal_the_canonical_ones() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:fx"), "kind=function&exec=public", &returns("fn-out")).await;
        for prop in ["meta", "code", "policy"] {
            for who in [Some("alice"), Some("bob"), None] {
                let c = req(&st, "GET", &format!("{t}:fx/{prop}"), who).await;
                let a = req(&st, "GET", &format!("{t}/:fx/{prop}"), who).await;
                if who == Some("alice") {
                    assert_eq!(c.status, StatusCode::OK, "[{n}] control {prop}: {}", c.text);
                }
                same(n, &format!("GET /{prop} as {who:?}"), &c, &a);
            }
        }
    });
}

async fn va1482_a_deploy_through_the_alias_creates_the_canonical_route_and_a_second_deploy_replaces_it() {
    each_backend!(n, st, t, {
        let alice = token("alice");
        let routes = |st: &Arc<AppState>, t: &str| {
            let st = st.clone();
            let t = t.to_string();
            async move {
                let d = raw(&st, "GET", "/.well-known/restact", Some(&token("alice")), None, "").await;
                d.json["verbs"]
                    .as_array()
                    .expect("verbs")
                    .iter()
                    .filter_map(|v| v["route"].as_str())
                    .filter(|r| r.starts_with(&t))
                    .map(String::from)
                    .collect::<Vec<_>>()
            }
        };
        let modules = |route: String, src: String| {
            let (st, alice) = (st.clone(), alice.clone());
            async move {
                raw(
                    &st,
                    "POST",
                    &format!("/act/modules?verb={route}&kind=action&exec=public&lang=text/javascript&wall_ms=30000"),
                    Some(&alice),
                    Some(JS),
                    &src,
                )
                .await
            }
        };
        // `POST /act/modules?verb=` through the alias creates the canonical route.
        let r = modules(format!("{t}/:pv"), returns("one")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy through the alias: {}", r.text);
        assert_eq!(routes(&st, &t).await, vec![format!("{t}:pv")], "[{n}] discovery lists one canonical route");
        let c = req(&st, "POST", &format!("{t}:pv"), Some("alice")).await;
        assert_eq!(
            (c.status, c.text.as_str()),
            (StatusCode::OK, "one"),
            "[{n}] the canonical spelling reaches it: {}",
            c.text
        );
        // A repeat deploy through the canonical spelling is answered as a repeat through the alias would be.
        let again = modules(format!("{t}:pv"), returns("two")).await;
        assert!(again.status.is_success(), "[{n}] a second deploy through the canonical spelling: {}", again.text);
        assert_eq!(routes(&st, &t).await, vec![format!("{t}:pv")], "[{n}] still one route after the second deploy");
        let r = modules(format!("{t}/:pv"), returns("three")).await;
        assert_eq!(
            r.status, again.status,
            "[{n}] a repeat deploy through the alias is answered like one through the canonical spelling: {}",
            r.text
        );
        assert_eq!(routes(&st, &t).await, vec![format!("{t}:pv")], "[{n}] no twin route after an alias deploy");
        // `PUT :verb/code` replaces through either spelling.
        let r = raw(&st, "PUT", &format!("/act/{t}/:pv/code"), Some(&alice), Some(JS), &returns("four")).await;
        assert!(r.status.is_success(), "[{n}] code replace through the alias: {}", r.text);
        let c = req(&st, "POST", &format!("{t}:pv"), Some("alice")).await;
        assert_eq!(c.text, "four", "[{n}] the canonical spelling sees the alias replace: {}", c.text);
        let r = raw(&st, "PUT", &format!("/act/{t}:pv/code"), Some(&alice), Some(JS), &returns("five")).await;
        assert!(r.status.is_success(), "[{n}] code replace through the canonical spelling: {}", r.text);
        let a = req(&st, "POST", &format!("{t}/:pv"), Some("alice")).await;
        assert_eq!(a.text, "five", "[{n}] the alias sees the canonical replace: {}", a.text);
        assert_eq!(routes(&st, &t).await, vec![format!("{t}:pv")], "[{n}] one route at the end");
    });
}

async fn va1482_delete_and_policy_writes_through_the_alias_hit_the_canonical_route() {
    each_backend!(n, st, t, {
        let alice = token("alice");
        deploy(&st, "alice", &format!("{t}:dv"), "kind=function&exec=owner", &returns("x")).await;
        // Bob is refused until the policy opens, and the alias spelling of the policy write opens it.
        assert_ne!(
            req(&st, "GET", &format!("{t}:dv"), Some("bob")).await.status,
            StatusCode::OK,
            "[{n}] control: bob is refused"
        );
        let r = req_tok(
            &st,
            "PUT",
            &format!("{t}/:dv/policy"),
            Some(&alice),
            Some("application/json"),
            r#"{"execute":"public"}"#,
        )
        .await;
        assert!(r.status.is_success(), "[{n}] policy through the alias: {}", r.text);
        let c = req(&st, "GET", &format!("{t}:dv"), Some("bob")).await;
        assert_eq!(
            (c.status, c.text.as_str()),
            (StatusCode::OK, "x"),
            "[{n}] the policy landed on the canonical route: {}",
            c.text
        );
        let r = req_tok(&st, "DELETE", &format!("{t}/:dv/code"), Some(&alice), None, "").await;
        assert!(r.status.is_success(), "[{n}] DELETE through the alias: {}", r.text);
        let c = req(&st, "GET", &format!("{t}:dv"), Some("alice")).await;
        assert_eq!(c.status, StatusCode::NOT_FOUND, "[{n}] the canonical route is gone: {}", c.text);
    });
}

// ---- 2: authorization sees the canonical path --------------------------------------------------------

async fn va1482_a_verb_policy_decides_the_alias_as_it_decides_the_canonical_spelling() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:pv"), "kind=action&exec=owner", &returns("secret-out")).await;
        for (who, allowed) in [(Some("bob"), false), (None, false), (Some("alice"), true)] {
            let c = req(&st, "POST", &format!("{t}:pv"), who).await;
            assert_eq!(c.status == StatusCode::OK, allowed, "[{n}] control {who:?}: {}", c.text);
            let a = req(&st, "POST", &format!("{t}/:pv"), who).await;
            same(n, &format!("execute={who:?}"), &c, &a);
            if !allowed {
                assert!(
                    !a.text.contains("secret-out"),
                    "[{n}] the alias ran a verb the canonical spelling refuses {who:?}: {}",
                    a.text
                );
            }
        }
    });
}

async fn va1482_an_object_policy_decides_an_alias_on_a_bound_verb_as_it_decides_the_canonical_spelling() {
    each_backend!(n, st, t, {
        let src = r#"function invoke(i){ return "got:" + String(obj.get("k")); }"#;
        deploy(&st, "alice", &format!("{t}/{{id}}:peek"), "kind=action&exec=public&object=allow", src).await;
        let pol: Value =
            serde_json::from_str(r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#)
                .expect("policy");
        let body = json!({"k": "topsecret", "$policy": pol}).to_string();
        let r = raw(&st, "PUT", &format!("/act/{t}/7"), Some(&token("alice")), Some("application/json"), &body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] seed: {}", r.text);
        let c0 = req(&st, "POST", &format!("{t}/7:peek"), Some("alice")).await;
        assert!(c0.text.contains("topsecret"), "[{n}] control: the owner reads it: {}", c0.text);
        for who in [Some("bob"), None] {
            let c = req(&st, "POST", &format!("{t}/7:peek"), who).await;
            assert!(!c.text.contains("topsecret"), "[{n}] control: {who:?} must not read it: {}", c.text);
            let a = req(&st, "POST", &format!("{t}/7/:peek"), who).await;
            assert!(
                !a.text.contains("topsecret"),
                "[{n}] BYPASS: the alias read an owner-only object for {who:?}: {}",
                a.text
            );
            same(n, &format!("object read policy, {who:?}"), &c, &a);
        }
        same(n, "owner", &c0, &req(&st, "POST", &format!("{t}/7/:peek"), Some("alice")).await);
    });
}

async fn va1482_a_readers_matcher_gates_the_alias_as_it_gates_the_canonical_spelling() {
    each_backend!(n, st, t, {
        // The matcher's path is stored in the policy, never taken from the request, so the alias reaches
        // the same decision as long as the request resolves to the same verb.
        let open = format!("{t}open");
        let shut = format!("{t}shut");
        let put = |p: String, pol: &'static str| {
            let st = st.clone();
            async move {
                let r = raw(
                    &st,
                    "PUT",
                    &format!("/act/{p}"),
                    Some(&token("alice")),
                    Some("application/json"),
                    &format!(r#"{{"k":"v","$policy":{pol}}}"#),
                )
                .await;
                assert_eq!(r.status, StatusCode::CREATED, "seed {p}: {}", r.text);
            }
        };
        put(open.clone(), r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":false}"#).await;
        put(shut.clone(), r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#).await;
        for (name, obj, bob_ok) in [("b", &shut, false), ("a", &open, true)] {
            let route = format!("{t}{name}:rv");
            deploy(&st, "alice", &route, "kind=action&exec=owner", &returns("ran")).await;
            let pol = req(&st, "GET", &format!("{route}/policy"), Some("alice")).await;
            let mut body = pol.json.clone();
            body["execute"] = json!([format!("readers:{obj}")]);
            let r = req_tok(
                &st,
                "PUT",
                &format!("{route}/policy"),
                Some(&token("alice")),
                Some("application/json"),
                &body.to_string(),
            )
            .await;
            assert!(r.status.is_success(), "[{n}] readers policy setup: {}", r.text);
            let c = req(&st, "POST", &format!("{t}{name}:rv"), Some("bob")).await;
            assert_eq!(c.status == StatusCode::OK, bob_ok, "[{n}] control readers:{obj}: {}", c.text);
            let a = req(&st, "POST", &format!("{t}{name}/:rv"), Some("bob")).await;
            same(n, &format!("readers:{obj}"), &c, &a);
        }
    });
}

async fn va1482_an_anonymous_management_write_through_the_alias_is_401_like_the_canonical_one() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:mv"), "kind=function&exec=public", &returns("x")).await;
        for (m, prop, ctype, body) in [
            ("PUT", "code", Some(JS), returns("evil")),
            ("PUT", "policy", Some("application/json"), r#"{"execute":"public"}"#.to_string()),
            ("PUT", "props", Some("application/json"), "{}".to_string()),
            ("DELETE", "code", None, String::new()),
            ("POST", "rollback", Some("application/json"), "{}".to_string()),
        ] {
            let c = req_tok(&st, m, &format!("{t}:mv/{prop}"), None, ctype, &body).await;
            assert_eq!(c.status, StatusCode::UNAUTHORIZED, "[{n}] control {m} {prop}: {}", c.text);
            let a = req_tok(&st, m, &format!("{t}/:mv/{prop}"), None, ctype, &body).await;
            assert_eq!(a.status, StatusCode::UNAUTHORIZED, "[{n}] {m} {prop} through the alias: {}", a.text);
        }
        // A new route, through the alias, by an anonymous caller: refused and nothing stored.
        let a = req_tok(&st, "PUT", &format!("{t}/:fresh/code"), None, Some(JS), &returns("evil")).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "[{n}] anonymous create through the alias: {}", a.text);
        let g = req(&st, "GET", &format!("{t}:fresh"), Some("alice")).await;
        assert_ne!(g.status, StatusCode::OK, "[{n}] nothing was deployed: {}", g.text);
    });
}

async fn va1482_a_path_scoped_sub_token_gets_nothing_more_through_the_alias() {
    each_backend!(n, st, t, {
        let alice = token("alice");
        deploy(&st, "alice", &format!("{t}:fx"), "kind=function&exec=public", &returns("fn-out")).await;
        deploy(&st, "alice", &format!("{t}:ax"), "kind=action&exec=public", &returns("act-out")).await;
        let r =
            raw(&st, "PUT", &format!("/act/{t}"), Some(&alice), Some("application/json"), r#"{"seed":"objectdata"}"#)
                .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] seed: {}", r.text);
        let m = call(&st, "POST", "/act/tokens/sub", Some(&alice), Some(json!({"prefix": t}))).await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] mint: {}", m.text);
        let sub = m.json["token"].as_str().expect("sub-token").to_string();
        // Control: the one thing a sub-token may do is read the stored object.
        let o = req_tok(&st, "GET", &t, Some(&sub), None, "").await;
        assert_eq!(o.status, StatusCode::OK, "[{n}] control: the scoped read: {}", o.text);
        for (m, canon, alias, ctype) in [
            ("GET", format!("{t}:fx"), format!("{t}/:fx"), None),
            ("POST", format!("{t}:ax"), format!("{t}/:ax"), None),
            ("GET", format!("{t}:fx/code"), format!("{t}/:fx/code"), None),
            ("GET", format!("{t}:fx/policy"), format!("{t}/:fx/policy"), None),
            ("PUT", format!("{t}:fx/code"), format!("{t}/:fx/code"), Some(JS)),
            ("PUT", format!("{t}:new/code"), format!("{t}/:new/code"), Some(JS)),
        ] {
            let c = req_tok(&st, m, &canon, Some(&sub), ctype, &returns("evil")).await;
            assert_eq!(c.status, StatusCode::FORBIDDEN, "[{n}] control {m} {canon}: {}", c.text);
            let a = req_tok(&st, m, &alias, Some(&sub), ctype, &returns("evil")).await;
            same(n, &format!("sub-token {m} {alias}"), &c, &a);
            assert!(
                !a.text.contains("objectdata") && !a.text.contains("fn-out") && !a.text.contains("act-out"),
                "[{n}] {m} {alias} leaked: {}",
                a.text
            );
        }
        let g = req(&st, "GET", &format!("{t}:new"), Some("alice")).await;
        assert_ne!(g.status, StatusCode::OK, "[{n}] the sub-token deployed nothing: {}", g.text);
    });
}

async fn va1482_a_read_only_delegation_admits_the_alias_exactly_as_it_admits_the_canonical_spelling() {
    each_backend!(n, st, t, {
        let alice = token("alice");
        deploy(&st, "alice", &format!("{t}:fx"), "kind=function&exec=public", &returns("fn-out")).await;
        deploy(&st, "alice", &format!("{t}:ax"), "kind=action&exec=public", &returns("act-out")).await;
        let g = create(&st, &alice, "bob", json!({"read_only": true})).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let dt = ok(xchg(&st, &id, &token("bob"), ACCESS_TYPE).await).json["access_token"]
            .as_str()
            .expect("access_token")
            .to_string();
        let c = req_tok(&st, "GET", &format!("{t}:fx"), Some(&dt), None, "").await;
        assert_eq!(
            (c.status, c.text.as_str()),
            (StatusCode::OK, "fn-out"),
            "[{n}] control: a read-only grant may read a function: {}",
            c.text
        );
        same(n, "delegated GET", &c, &req_tok(&st, "GET", &format!("{t}/:fx"), Some(&dt), None, "").await);
        for (m, canon, alias, ctype) in [
            ("POST", format!("{t}:ax"), format!("{t}/:ax"), None),
            ("PUT", format!("{t}:fx/code"), format!("{t}/:fx/code"), Some(JS)),
            ("PUT", format!("{t}:fx/policy"), format!("{t}/:fx/policy"), Some("application/json")),
            ("DELETE", format!("{t}:fx/code"), format!("{t}/:fx/code"), None),
        ] {
            let body = if ctype == Some(JS) { returns("evil") } else { r#"{"execute":"public"}"#.to_string() };
            let c = req_tok(&st, m, &canon, Some(&dt), ctype, &body).await;
            assert_eq!(
                (c.status, rc(&c)),
                (StatusCode::FORBIDDEN, "delegation-bound"),
                "[{n}] control {m} {canon}: {}",
                c.text
            );
            let a = req_tok(&st, m, &alias, Some(&dt), ctype, &body).await;
            same(n, &format!("delegated {m} {alias}"), &c, &a);
        }
        let ctl = req(&st, "GET", &format!("{t}:fx/code"), Some("alice")).await;
        assert!(ctl.text.contains("fn-out"), "[{n}] the delegated writes changed nothing: {}", ctl.text);
    });
}

/// A coupled object-binding mode refuses a verb deployment on an object the caller does not own. The alias must
/// reach the same gate.
fn strict_state(store: Arc<dyn Store>, runner: &str) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state_bound(
        Arc::new(exec),
        Some(SECRET.to_vec()),
        Default::default(),
        ObjectBinding::Strict,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    st
}

async fn va1482_the_object_binding_gate_sees_the_canonical_object_for_an_alias_deploy() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = strict_state(b.store.clone(), &runner);
        let t = tag();
        let r = raw(&st, "PUT", &format!("/act/{t}"), Some(&token("alice")), Some("application/json"), r#"{"k":"v"}"#)
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] alice's object: {}", r.text);
        let bob = token("bob");
        let c = raw(
            &st,
            "POST",
            &format!("/act/modules?verb={t}:zy&kind=function&lang=text/javascript"),
            Some(&bob),
            Some(JS),
            &returns("evil"),
        )
        .await;
        assert!(!c.status.is_success(), "[{n}] control: bob may not define a verb on alice's object: {}", c.text);
        let a = raw(
            &st,
            "POST",
            &format!("/act/modules?verb={t}/:zy&kind=function&lang=text/javascript"),
            Some(&bob),
            Some(JS),
            &returns("evil"),
        )
        .await;
        same(n, "strict-binding POST modules by a non-owner", &c, &a);
        for z in ["zy"] {
            let g = req(&st, "GET", &format!("{t}:{z}"), Some("alice")).await;
            assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] nothing was deployed as {z}: {}", g.text);
        }
    }
}

// ---- 3: a second :verb segment -----------------------------------------------------------------------

async fn va1482_a_second_verb_segment_is_501_for_every_method_and_before_authentication() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:x"), "kind=function&exec=public", &returns("x")).await;
        let good = token("alice");
        // Control: authentication still runs on a well-formed path, so the 501s below are the order of refusals.
        let c = req_tok(&st, "GET", &format!("{t}:x"), Some("not-a-jwt"), None, "").await;
        assert_eq!(
            c.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] control: a bad credential is 401 on a single-verb path: {}",
            c.text
        );
        for tail in [
            format!("{t}:x/:y"),
            format!("{t}:x/meta/:y"),
            format!("{t}/:x/:y"),
            format!("{t}:x:y"),
            format!("{t}:x/code/:y"),
        ] {
            for m in ["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
                for (cred, tok) in [("none", None), ("bad", Some("not-a-jwt")), ("good", Some(good.as_str()))] {
                    let ctype = matches!(m, "PUT" | "POST" | "PATCH").then_some("application/json");
                    let r = req_tok(&st, m, &tail, tok, ctype, "{}").await;
                    assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "[{n}] {m} /act/{tail} ({cred}): {}", r.text);
                    // OPTIONS has no body worth reading on every host; the code is checked where there is one.
                    if m != "OPTIONS" {
                        assert_eq!(rc(&r), "unsupported-feature", "[{n}] {m} /act/{tail} ({cred}): {}", r.text);
                    }
                }
            }
        }
    });
}

async fn va1482_a_dot_or_at_segment_is_refused_ahead_of_the_second_verb_501() {
    each_backend!(n, st, t, {
        for tail in [format!("{t}/../:x/:y"), format!("{t}/./:x/:y"), format!("{t}/@h/:x/:y"), format!("{t}/@h:x:y")] {
            let r = req_tok(&st, "GET", &tail, Some(&token("alice")), None, "").await;
            assert_eq!((r.status, rc(&r)), (StatusCode::BAD_REQUEST, "invalid-input"), "[{n}] {tail}: {}", r.text);
        }
    });
}

// ---- 4: the unbound root verb ------------------------------------------------------------------------

async fn va1482_a_path_whose_first_segment_is_a_verb_is_an_unbound_verb_on_the_root() {
    // `/act` is the only prefix this host serves (no configurable base URL), so the first segment is counted
    // after it.
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        // A root-scope verb is operator-only on an auth host; `op` is the operator.
        st.reset_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
        let st = Arc::new(st);
        let t = tag();
        let name = format!("rt{t}");
        deploy(&st, "op", &format!(":{name}"), "kind=action&exec=public", &returns("root-out")).await;
        let c = req(&st, "POST", &format!(":{name}"), Some("alice")).await;
        assert_eq!(
            (c.status, c.text.as_str()),
            (StatusCode::OK, "root-out"),
            "[{n}] `/act/:{name}` is the root verb: {}",
            c.text
        );
        let m = req(&st, "GET", &format!(":{name}/meta"), Some("op")).await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] its meta: {}", m.text);
        // A second verb after it is refused like any other.
        let s = req(&st, "POST", &format!(":{name}/:other"), Some("alice")).await;
        assert_eq!(s.status, StatusCode::NOT_IMPLEMENTED, "[{n}] `/act/:{name}/:other`: {}", s.text);
    }
}

// ---- 5: the call graph -------------------------------------------------------------------------------

#[test]
fn va1482_a_declared_call_to_one_spelling_admits_the_other() {
    use crate::wasm_exec::call_allowed;
    // `calls=` entries are stored canonical (the deploy joins the alias), so a declared spelling is joined here too.
    let set = |s: &[&str]| {
        s.iter()
            .map(|x| crate::registry::join_verb_alias(x).into_owned())
            .collect::<std::collections::HashSet<String>>()
    };
    for (declared, target) in [
        ("a:x", "a/:x"),
        ("a/:x", "a:x"),
        ("a/b/:x", "a/b:x"),
        ("a/b:x", "a/b/:x"),
        ("things/{id}:x", "things/{id}/:x"),
        ("things/{id}/:x", "things/{id}:x"),
    ] {
        assert!(call_allowed(&set(&[declared]), target), "declared {declared:?} must admit {target:?}");
    }
    // The alias widens nothing.
    assert!(!call_allowed(&set(&["a/:x"]), "a:y"), "a different verb is not admitted");
    assert!(!call_allowed(&set(&["a/:x"]), "b:x"), "a different object is not admitted");
    assert!(!call_allowed(&set(&["a/:x"]), "a/b:x"), "a descendant is not admitted");
    assert!(!call_allowed(&set(&[]), "a/:x"), "deny by default");
}

async fn va1482_compose_reaches_a_route_through_either_spelling_when_the_other_is_declared() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:cx"), "kind=function&exec=public", &returns("callee")).await;
        deploy(&st, "alice", &format!("{t}:other"), "kind=function&exec=public", &returns("other")).await;
        let composer = |target: &str| {
            format!(
                r#"function invoke(i){{ try {{ return "ok:" + compose("{target}", ""); }} catch(e) {{ return "err:" + String(e.message).split("\u0001").pop(); }} }}"#
            )
        };
        // (declared, composed): all four pairings of the two spellings, plus a negative.
        let cases = [
            (format!("{t}:cx"), format!("{t}:cx"), true),
            (format!("{t}:cx"), format!("{t}/:cx"), true),
            (format!("{t}/:cx"), format!("{t}:cx"), true),
            (format!("{t}/:cx"), format!("{t}/:cx"), true),
            (format!("{t}/:cx"), format!("{t}:other"), false),
        ];
        for (i, (declared, composed, want)) in cases.iter().enumerate() {
            let hop = format!("{t}h{i}");
            // `calls=` is a deploy parameter; the deploy stores it canonical.
            deploy(
                &st,
                "alice",
                &format!("{hop}:go"),
                &format!("kind=action&exec=public&calls={declared}"),
                &composer(composed),
            )
            .await;
            let r = req(&st, "POST", &format!("{hop}:go"), Some("alice")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {declared} -> {composed}: {}", r.text);
            assert_eq!(
                r.text.starts_with("ok:callee"),
                *want,
                "[{n}] declared {declared:?}, composed {composed:?}: {}",
                r.text
            );
        }
    });
}

/// The root-scope hole the canonical-path rule closes: an alias must not plant a root accessor. `{id}/:get` is
/// `{id}:get`, a root-scope route, so a non-operator is refused 403 exactly as for the canonical spelling and
/// nothing is stored.
async fn va1482_an_alias_cannot_plant_a_root_scope_verb_for_a_non_operator() {
    each_backend!(n, st, t, {
        let bob = token("bob");
        let mut seen = Vec::new();
        for route in
            ["{id}/:get".to_string(), "{id}:get".to_string(), format!("{{id}}/{t}/:get"), "{id}/:onCreate".to_string()]
        {
            let q = format!("/act/modules?verb={route}&kind=function&exec=public&lang=text/javascript&wall_ms=30000");
            let r = raw(&st, "POST", &q, Some(&bob), Some(JS), &returns("HIJACKED")).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] POST modules verb={route}: {}", r.text);
            seen.push(route);
        }
        let d = raw(&st, "GET", "/.well-known/restact", Some(&token("alice")), None, "").await;
        let routes: Vec<&str> =
            d.json["verbs"].as_array().expect("verbs").iter().filter_map(|v| v["route"].as_str()).collect();
        assert!(!routes.iter().any(|r| r.starts_with("{id}")), "[{n}] nothing was stored for {seen:?}: {routes:?}");
        let r = req(&st, "GET", &format!("{t}x:get"), Some("alice")).await;
        assert!(!r.text.contains("HIJACKED"), "[{n}] no root accessor runs: {}", r.text);
    });
}

// ---- 6: spellings that are not aliases ---------------------------------------------------------------

/// The draft says a segment is never empty and does not say what a path with one answers, so only the
/// security property is pinned: none of these runs a verb for a caller the canonical spelling refuses, and
/// none of them reaches the verb as the unbound root verb or on a different object.
async fn va1482_empty_segment_spellings_run_nothing_the_canonical_spelling_refuses() {
    each_backend!(n, st, t, {
        deploy(&st, "alice", &format!("{t}:pv"), "kind=action&exec=owner", &returns("secret-out")).await;
        let mut seen = Vec::new();
        for tail in [
            format!("{t}//:pv"),
            format!("{t}/:pv/"),
            format!("/{t}/:pv"),
            "/:pv".to_string(),
            format!("{t}//:pv/code"),
            format!("{t}/:pv//code"),
        ] {
            for who in [Some("bob"), None] {
                let r = req(&st, "POST", &tail, who).await;
                assert!(
                    !r.text.contains("secret-out"),
                    "[{n}] POST /act/{tail} ran an owner-only verb for {who:?}: {}",
                    r.text
                );
                if who == Some("bob") {
                    seen.push(format!("{tail} -> {} {}", r.status, rc(&r)));
                }
            }
            let r = req(&st, "GET", &format!("{tail}/meta"), Some("bob")).await;
            assert_ne!(r.status, StatusCode::OK, "[{n}] GET /act/{tail}/meta answered bob: {}", r.text);
        }
        eprintln!("[{n}] empty-segment spellings (bob): {seen:?}");
    });
}

#[test]
fn va1482_invoke_deploy_delete_and_policy_alias_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        va1482_the_alias_reaches_the_verb_of_an_object_whose_items_have_their_own_route,
        va1482_the_alias_invokes_a_function_and_an_action_like_the_canonical_spelling,
        va1482_the_alias_on_an_id_bound_route_names_the_same_object,
        va1482_the_management_reads_through_the_alias_equal_the_canonical_ones,
        va1482_a_deploy_through_the_alias_creates_the_canonical_route_and_a_second_deploy_replaces_it,
        va1482_delete_and_policy_writes_through_the_alias_hit_the_canonical_route,
        va1482_a_verb_policy_decides_the_alias_as_it_decides_the_canonical_spelling,
        va1482_an_object_policy_decides_an_alias_on_a_bound_verb_as_it_decides_the_canonical_spelling,
    );
}

#[test]
fn va1482_auth_delegation_binding_and_second_verb_alias_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        va1482_a_readers_matcher_gates_the_alias_as_it_gates_the_canonical_spelling,
        va1482_an_anonymous_management_write_through_the_alias_is_401_like_the_canonical_one,
        va1482_a_path_scoped_sub_token_gets_nothing_more_through_the_alias,
        va1482_a_read_only_delegation_admits_the_alias_exactly_as_it_admits_the_canonical_spelling,
        va1482_the_object_binding_gate_sees_the_canonical_object_for_an_alias_deploy,
        va1482_a_second_verb_segment_is_501_for_every_method_and_before_authentication,
    );
}

#[test]
fn va1482_segment_root_compose_and_empty_alias_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        va1482_a_dot_or_at_segment_is_refused_ahead_of_the_second_verb_501,
        va1482_a_path_whose_first_segment_is_a_verb_is_an_unbound_verb_on_the_root,
        va1482_compose_reaches_a_route_through_either_spelling_when_the_other_is_declared,
        va1482_an_alias_cannot_plant_a_root_scope_verb_for_a_non_operator,
        va1482_empty_segment_spellings_run_nothing_the_canonical_spelling_refuses,
    );
}
