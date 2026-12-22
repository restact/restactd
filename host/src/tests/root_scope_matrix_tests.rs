//! Root-scope operator gate, measured as a matrix: object-binding mode x route x
//! operation x caller. Root scope is the unbound service root (`:v`) or a route
//! whose first segment is a wildcard (`{id}:v`, `{id}/x:v`). With authentication
//! configured only the operator (the `RESTACT_ADMIN_RESET` matcher list) may define,
//! replace, roll back or declare data properties there; anyone else is `403`.
//! The table below is the single source of truth for every observed answer,
//! including which gate answers first under `strict` on a leading wildcard.
//!
//! Needs the JS runner (skips loudly without it, panics under `RESTACT_REQUIRE_JS=1`).

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::tests::grants_exchange_tests::{xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{create, token, token_with, SECRET};
use crate::tests::sec_principal_tests::rq;
use crate::wasm_exec::WasmtimeExecutor;

fn runner_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn have_runner() -> bool {
    if runner_path().exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable (root-scope matrix tests)");
    }
    eprintln!("  (skip) js-runner unavailable");
    false
}

const BINDINGS: [(ObjectBinding, &str); 2] = [(ObjectBinding::Implicit, "implicit"), (ObjectBinding::Strict, "strict")];

/// Routes as the URI spells them (braces percent-encoded).
const ROUTES: [(&str, &str); 3] = [(":v", ":v"), ("{id}:v", "%7Bid%7D:v"), ("{id}/x:v", "%7Bid%7D/x:v")];

const SRC: &str = r#"function invoke(i){ return "ROOT"; }"#;
const PROPS: &str = r#"{"dataProperties":[{"name":"note","default":"x"}]}"#;
/// A rollback target that names no history entry: a caller who clears the gates gets a
/// non-`403` answer (the gate is evaluated before the target is looked up).
const ROLLBACK: &str = r#"{"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#;

#[derive(Clone, Copy)]
enum Auth {
    /// HS256 configured; the operator list is the given matchers (`None`: no operator).
    On(Option<&'static [&'static str]>),
    Off,
}

/// A new, empty store per state: a verb one state registers must not be a replacement in the next.
/// The PostgreSQL backend is not covered: the gate is decided in the parent before any store call.
fn fresh_stores() -> Vec<(&'static str, Arc<dyn crate::store::Store>, Option<tempfile::TempDir>)> {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = crate::store::FsStore::open(dir.path()).expect("open FsStore");
    vec![("mem", Arc::new(crate::store::MemStore::new()), None), ("fs", Arc::new(fs), Some(dir))]
}

fn build(store: Arc<dyn crate::store::Store>, binding: ObjectBinding, auth: Auth) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let jwt = matches!(auth, Auth::On(_)).then(|| SECRET.to_vec());
    let st = crate::tests::http_tests::mk_state_bound(Arc::new(exec), jwt, Default::default(), binding);
    crate::bootstrap::bootstrap_js_runner(&st, runner_path().to_str().expect("utf8 path"));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    if let Auth::On(Some(ops)) = auth {
        let toks: Vec<String> = ops.iter().map(|s| s.to_string()).collect();
        st.reset_policy = Some(crate::policy::parse_subjects(&toks));
    }
    Arc::new(st)
}

/// Plant the verb the way an earlier operator deployment left it, readable, writable and
/// executable by everyone, so a refusal of a later caller is the root-scope gate and not
/// the verb's own write policy.
fn seed(st: &Arc<AppState>, route: &str) {
    st.exec
        .deploy_source(
            route,
            SRC.as_bytes(),
            crate::wasm_exec::DeployOptions {
                http: None,
                kind: crate::wasm_exec::VerbKind::Function,
                limits: crate::wasm_exec::Limits::default(),
                allowed_calls: Default::default(),
                source_media_type: "text/javascript".to_string(),
                policy: crate::policy::Policy {
                    owner: "ops".to_string(),
                    read: vec![crate::policy::Subject::Public],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Public],
                },
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: false,
                produces: None,
                description: None,
                requires: Vec::new(),
                schemas: Default::default(),
                runs_as_owner: false,
                invoker_grant: false,
                paused: false,
                deployed_by: Some("ops".to_string()),
                stamp: Default::default(),
            },
        )
        .unwrap_or_else(|e| panic!("seed '{route}': {e}"));
}

/// The operator's delegated twin: a write grant whose SUBJECT is `ops`, exchanged by `bob`.
async fn delegated_ops(st: &Arc<AppState>) -> String {
    let g = create(st, &token("ops"), "bob", json!({"read_only": false})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let r = xchg(st, &id, &token("bob"), ACCESS_TYPE).await;
    assert_eq!(r.status, StatusCode::OK, "exchange: {}", r.text);
    r.json["access_token"].as_str().expect("access_token").to_string()
}

fn subtoken_ops() -> String {
    crate::auth::mint_hs256(
        &json!({"sub": "ops", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "scoped/", "exp": 9_999_999_999u64}),
        SECRET,
    )
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Define,
    Replace,
    Rollback,
    Props,
}

const OPS: [Op; 4] = [Op::Define, Op::Replace, Op::Rollback, Op::Props];

/// `(status, restact_code)` of one request.
async fn run(st: &Arc<AppState>, op: Op, enc: &str, who: Option<&str>) -> (u16, String) {
    let router = crate::grants::test_router(st);
    let r = match op {
        // A fresh name per route so the defining cell is a creation, not a replacement.
        Op::Define => {
            let route = enc.replace(":v", ":d");
            rq(
                router,
                "POST",
                &format!("/act/modules?verb={route}&kind=function&lang=text/javascript&exec=public"),
                who,
                &[],
                Some("text/javascript"),
                SRC,
            )
            .await
        }
        Op::Replace => rq(router, "PUT", &format!("/act/{enc}/code"), who, &[], Some("text/javascript"), SRC).await,
        Op::Rollback => {
            rq(router, "POST", &format!("/act/{enc}/rollback"), who, &[], Some("application/json"), ROLLBACK).await
        }
        Op::Props => rq(router, "PUT", &format!("/act/{enc}/props"), who, &[], Some("application/json"), PROPS).await,
    };
    (r.status.as_u16(), r.json["restact_code"].as_str().unwrap_or("").to_string())
}

const MATCHER_CASES: [(&str, &str, &str); 4] = [
    ("role:admin", "roles", r#"["admin"]"#),
    ("group:ops", "groups", r#"["ops"]"#),
    ("scope:root:deploy", "scope", r#""root:deploy""#),
    ("claim:team=ops", "team", r#""ops""#),
];

/// What one request must answer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Want {
    Exact(u16, &'static str),
    /// Anything but the gate's own refusals: the request got past the root-scope gate.
    PastGate,
}

fn check(got: (u16, String), want: Want) -> bool {
    match want {
        Want::Exact(s, c) => got.0 == s && got.1 == c,
        Want::PastGate => got.0 != 401 && got.0 != 403,
    }
}

const REFUSED: Want = Want::Exact(403, "forbidden");
const UNAUTH: Want = Want::Exact(401, "unauthorized");

/// The operator's answer: the unbound root, and a leading wildcard under `implicit`, are
/// served; a leading wildcard under a coupled mode is the Objects draft's `409` for every
/// caller, the operator included.
fn operator_want(binding: ObjectBinding, route: &str, op: Op) -> Want {
    let coupled_wildcard = route.starts_with("{id}") && !matches!(binding, ObjectBinding::Implicit);
    match (coupled_wildcard, op) {
        (true, _) => Want::Exact(409, "object-binding"),
        (false, Op::Define) => Want::Exact(201, ""),
        (false, Op::Replace | Op::Props) => Want::Exact(204, ""),
        // The target names no history entry, so the answer past the gate is the host's own.
        (false, Op::Rollback) => Want::PastGate,
    }
}

async fn seeded(store: Arc<dyn crate::store::Store>, binding: ObjectBinding, auth: Auth) -> Arc<AppState> {
    let st = build(store, binding, auth);
    for (route, _) in ROUTES {
        seed(&st, route);
    }
    st
}

/// A server with an operator: everyone else, the operator's path-scoped sub-token and the
/// operator's delegated request included, is refused `403` on every route in every mode; the
/// refusal comes before the Objects draft's `409`, so a non-operator learns nothing of the binding.
async fn root_scope_is_operator_only_in_every_binding_mode() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for bn in 0..2 {
        for (binding, bname) in BINDINGS {
            let (name, store, _guard) = fresh_stores().remove(bn);
            let st = seeded(store, binding, Auth::On(Some(&["sub:ops"]))).await;
            let deleg = delegated_ops(&st).await;
            let callers = [
                ("anonymous", None, UNAUTH),
                ("carol", Some(token("carol")), REFUSED),
                ("operator sub-token", Some(subtoken_ops()), REFUSED),
                ("operator delegated", Some(deleg), REFUSED),
            ];
            for (route, enc) in ROUTES {
                for op in OPS {
                    for (who, tok, want) in &callers {
                        let got = run(&st, op, enc, tok.as_deref()).await;
                        if !check(got.clone(), *want) {
                            fails.push(format!("{name}/{bname} {route} {op:?} as {who}: got {got:?}, want {want:?}"));
                        }
                    }
                    // Control last: the operator's own definition registers the verb the next op reuses.
                    let want = operator_want(binding, route, op);
                    let got = run(&st, op, enc, Some(&token("ops"))).await;
                    if !check(got.clone(), want) {
                        fails
                            .push(format!("{name}/{bname} {route} {op:?} as the operator: got {got:?}, want {want:?}"));
                    }
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// Precedence: a non-operator on a leading-wildcard route in a coupled mode gets this
/// gate's `403 forbidden`, not the binding gate's `409 object-binding`, and nothing is
/// registered. The operator on the same routes gets the `409`, which shows the binding gate
/// is live there and the `403` is the gate answering first.
async fn root_scope_refusal_comes_before_the_strict_wildcard_conflict() {
    if !have_runner() {
        return;
    }
    let binding = ObjectBinding::Strict;
    let (_, store, _g) = fresh_stores().remove(0);
    let st = build(store, binding, Auth::On(Some(&["sub:ops"])));
    for (_, enc) in &ROUTES[1..] {
        let carol = run(&st, Op::Define, enc, Some(&token("carol"))).await;
        assert_eq!(carol, (403, "forbidden".to_string()), "{enc}: non-operator define");
        let ops = run(&st, Op::Define, enc, Some(&token("ops"))).await;
        assert_eq!(ops, (409, "object-binding".to_string()), "{enc}: operator define reaches the binding gate");
    }
    let leaked: Vec<String> = st
        .store
        .deployments()
        .expect("deployments")
        .into_iter()
        .map(|d| d.route)
        .filter(|r| r.ends_with(":d"))
        .collect();
    assert!(leaked.is_empty(), "a refused or conflicting define registered {leaked:?}");
}

/// With no operator configured nobody may: the would-be operator's subject is refused like
/// any other, and the anonymous caller is `401`.
async fn root_scope_with_no_operator_configured_refuses_everyone() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for bn in 0..2 {
        for (binding, bname) in BINDINGS {
            let (name, store, _guard) = fresh_stores().remove(bn);
            let st = seeded(store, binding, Auth::On(None)).await;
            let deleg = delegated_ops(&st).await;
            let callers = [
                ("anonymous", None, UNAUTH),
                ("carol", Some(token("carol")), REFUSED),
                ("would-be operator", Some(token("ops")), REFUSED),
                ("operator sub-token", Some(subtoken_ops()), REFUSED),
                ("operator delegated", Some(deleg), REFUSED),
            ];
            for (route, enc) in ROUTES {
                for op in OPS {
                    for (who, tok, want) in &callers {
                        let got = run(&st, op, enc, tok.as_deref()).await;
                        if !check(got.clone(), *want) {
                            fails.push(format!("{name}/{bname} {route} {op:?} as {who}: got {got:?}, want {want:?}"));
                        }
                    }
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// A host with no authentication is unchanged: the one anonymous caller defines, replaces and
/// declares at the unbound root, and under `implicit` at a leading wildcard; a leading
/// wildcard under a coupled mode is the Objects draft's `409` as ever.
async fn root_scope_without_authentication_is_unchanged() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for bn in 0..2 {
        for (binding, bname) in BINDINGS {
            let (name, store, _guard) = fresh_stores().remove(bn);
            let st = seeded(store, binding, Auth::Off).await;
            for (route, enc) in ROUTES {
                for op in OPS {
                    let want = operator_want(binding, route, op);
                    let got = run(&st, op, enc, None).await;
                    if !check(got.clone(), want) {
                        fails.push(format!("{name}/{bname} {route} {op:?} anonymous: got {got:?}, want {want:?}"));
                    }
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// An operator list that names the anonymous subject confers nothing: `anonymous` is `401`
/// and an ordinary caller `403`.
async fn root_scope_operator_list_naming_anonymous_confers_nothing() {
    if !have_runner() {
        return;
    }
    let st = seeded(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(&["sub:anonymous"]))).await;
    for (route, enc) in ROUTES {
        for op in OPS {
            assert_eq!(run(&st, op, enc, None).await, (401, "unauthorized".to_string()), "{route} {op:?} anonymous");
            assert_eq!(
                run(&st, op, enc, Some(&token("carol"))).await,
                (403, "forbidden".to_string()),
                "{route} {op:?} carol"
            );
        }
    }
}

/// Only an operator named by subject is an operator at root scope: never through a role,
/// group, scope or claim matcher. The `sub:` control shows each red is the matcher kind.
async fn root_scope_operator_is_never_conferred_by_a_role_group_scope_or_claim_matcher() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for (matcher, claim, val) in MATCHER_CASES {
        let ops: &'static [&'static str] =
            Box::leak(vec![&*Box::leak(matcher.to_string().into_boxed_str())].into_boxed_slice());
        let st = seeded(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(ops))).await;
        let holder =
            token_with("dana", json!({ claim: serde_json::from_str::<serde_json::Value>(val).expect("json") }));
        for (route, enc) in &ROUTES[..2] {
            for op in OPS {
                let got = run(&st, op, enc, Some(&holder)).await;
                if got.0 != 403 {
                    fails.push(format!(
                        "RESTACT_ADMIN_RESET={matcher} {route} {op:?} as a holder of it: got {got:?}, want 403"
                    ));
                }
            }
        }
    }
    // Control: the same caller named by `sub:` clears the gate, so each refusal above is the matcher kind.
    let st = seeded(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(&["sub:dana"]))).await;
    let named = token("dana");
    for (route, enc) in &ROUTES[..2] {
        for op in OPS {
            let want = operator_want(ObjectBinding::Implicit, route, op);
            let got = run(&st, op, enc, Some(&named)).await;
            if !check(got.clone(), want) {
                fails.push(format!("RESTACT_ADMIN_RESET=sub:dana {route} {op:?} as dana: got {got:?}, want {want:?}"));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// `public` and `owner` name no operator. Whether the boot refuses them or the gate does, an
/// ordinary authenticated caller must not define, replace or declare at root scope.
async fn root_scope_operator_is_never_conferred_by_the_public_or_owner_matcher() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for raw in ["public", "owner"] {
        // `owner` and `prop:` switch the feature off, so `parse_admin_value` yields no list.
        let parsed = crate::policy::parse_admin_value("RESTACT_ADMIN_RESET", raw);
        let st = seeded(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(None)).await;
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.reset_policy = parsed;
        let st = Arc::new(st);
        for (route, enc) in &ROUTES[..2] {
            for op in OPS {
                let got = run(&st, op, enc, Some(&token("carol"))).await;
                if got.0 != 403 {
                    fails.push(format!(
                        "RESTACT_ADMIN_RESET={raw} {route} {op:?} as an ordinary caller: got {got:?}, want 403"
                    ));
                }
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

fn seed_owned(st: &Arc<AppState>, route: &str, owner: &str, src: &str) {
    seed_with_policy(st, route, owner, src, crate::policy::Policy::owner_only(owner));
}

fn seed_with_policy(st: &Arc<AppState>, route: &str, owner: &str, src: &str, policy: crate::policy::Policy) {
    st.exec
        .deploy_source(
            route,
            src.as_bytes(),
            crate::wasm_exec::DeployOptions {
                http: None,
                kind: crate::wasm_exec::VerbKind::Function,
                limits: crate::wasm_exec::Limits::default(),
                allowed_calls: Default::default(),
                source_media_type: "text/javascript".to_string(),
                policy,
                grant_compose: false,
                grant_data: true,
                grant_event: true,
                grant_llm: false,
                produces: None,
                description: None,
                requires: Vec::new(),
                schemas: Default::default(),
                runs_as_owner: false,
                invoker_grant: false,
                paused: false,
                deployed_by: Some(owner.to_string()),
                stamp: Default::default(),
            },
        )
        .unwrap_or_else(|e| panic!("seed '{route}': {e}"));
}

/// Passing the root-scope gate is not enough to replace a root verb another principal owns:
/// the operator also needs the verb's own `write` action, which an owner-only policy withholds.
/// The operator's DELETE is the one cleanup that skips it.
async fn root_scope_operator_still_needs_write_on_a_verb_another_principal_owns() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for (binding, bname) in BINDINGS {
        let st = build(fresh_stores().remove(0).1, binding, Auth::On(Some(&["sub:ops"])));
        let ops = token("ops");
        for (route, enc) in ROUTES {
            seed_owned(&st, route, "carol", SRC);
            let got = run(&st, Op::Replace, enc, Some(&ops)).await;
            // A leading wildcard under a coupled mode is the binding gate's `409`, which also
            // refuses the operator; the unbound root and `implicit` reach the verb's own policy.
            let want = if route.starts_with("{id}") && !matches!(binding, ObjectBinding::Implicit) {
                Want::Exact(409, "object-binding")
            } else {
                REFUSED
            };
            if !check(got.clone(), want) {
                fails.push(format!("{bname} {route} operator replace of carol's verb: got {got:?}, want {want:?}"));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// Control for the cell above: an operator whom the verb's policy grants `write` replaces a root
/// verb another principal owns, so the `403` there is the policy and the root-scope gate cleared.
async fn root_scope_operator_who_holds_write_replaces_a_root_verb_another_principal_owns() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for (route, enc) in &ROUTES[..2] {
        let st = build(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(&["sub:ops"])));
        let mut policy = crate::policy::Policy::owner_only("carol");
        policy.write = vec![crate::policy::Subject::Sub("ops".to_string())];
        seed_with_policy(&st, route, "carol", SRC, policy);
        let got = run(&st, Op::Replace, enc, Some(&token("ops"))).await;
        if got.0 != 204 {
            fails.push(format!("{route}: operator holding write replaces carol's verb: got {got:?}, want 204"));
        }
        // Not the operator, though granted write by the same policy: the root-scope gate refuses.
        let st = build(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(&["sub:ops"])));
        let mut policy = crate::policy::Policy::owner_only("carol");
        policy.write = vec![crate::policy::Subject::Sub("dana".to_string())];
        seed_with_policy(&st, route, "carol", SRC, policy);
        let got = run(&st, Op::Replace, enc, Some(&token("dana"))).await;
        if got != (403, "forbidden".to_string()) {
            fails.push(format!("{route}: write-grantee non-operator replaces carol's verb: got {got:?}, want 403"));
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// The root-scope refusal of a rollback does not depend on what the history holds: a stale
/// expected-echo (the source digest names no recorded entry) is `403`, not the `409` a caller
/// who cleared the gate gets.
async fn root_scope_rollback_refusal_ignores_a_stale_expected_echo() {
    if !have_runner() {
        return;
    }
    let stale = r#"{"sha256":"0000000000000000000000000000000000000000000000000000000000000000","sourceSha256":"1111111111111111111111111111111111111111111111111111111111111111","sourceMediaType":"text/javascript"}"#;
    for (binding, bname) in BINDINGS {
        let st = seeded(fresh_stores().remove(0).1, binding, Auth::On(Some(&["sub:ops"]))).await;
        for (route, enc) in ROUTES {
            let router = || crate::grants::test_router(&st);
            let carol = rq(
                router(),
                "POST",
                &format!("/act/{enc}/rollback"),
                Some(&token("carol")),
                &[],
                Some("application/json"),
                stale,
            )
            .await;
            assert_eq!(
                (carol.status.as_u16(), carol.json["restact_code"].as_str().unwrap_or("")),
                (403, "forbidden"),
                "{bname} {route}: non-operator, stale echo"
            );
            let ops = rq(
                router(),
                "POST",
                &format!("/act/{enc}/rollback"),
                Some(&token("ops")),
                &[],
                Some("application/json"),
                stale,
            )
            .await;
            assert_ne!(ops.status.as_u16(), 403, "{bname} {route}: the operator clears the gate: {}", ops.text);
        }
    }
}

/// The operator removes a root verb another principal deployed, in every mode and on every
/// route, skipping the verb's own write check: the only cleanup of a planted root verb.
async fn root_scope_operator_can_delete_a_root_verb_another_principal_owns() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for (binding, bname) in BINDINGS {
        for (route, enc) in ROUTES {
            let st = build(fresh_stores().remove(0).1, binding, Auth::On(Some(&["sub:ops"])));
            seed_owned(&st, route, "carol", SRC);
            let got = rq(
                crate::grants::test_router(&st),
                "DELETE",
                &format!("/act/{enc}/code"),
                Some(&token("ops")),
                &[],
                None,
                "",
            )
            .await;
            if got.status.as_u16() != 204 {
                fails
                    .push(format!("{bname} {route}: operator DELETE of carol's verb: got {} {}", got.status, got.text));
            }
            if st.exec.verb_policy(route).is_some() {
                fails.push(format!("{bname} {route}: the verb is still registered after the operator's DELETE"));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// A root `PUT :verb/props` is refused for a non-operator whether or not a verb is defined at
/// the route: the refusal depends on the route and the credential, never on stored state. The
/// operator, who clears the gate, gets the host's own `404` for the absent verb.
async fn root_scope_props_refusal_does_not_depend_on_a_verb_being_defined() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for (binding, bname) in BINDINGS {
        let st = build(fresh_stores().remove(0).1, binding, Auth::On(Some(&["sub:ops"])));
        for enc in [":nosuch", "%7Bid%7D:nosuch"] {
            let carol = run(&st, Op::Props, enc, Some(&token("carol"))).await;
            if carol != (403, "forbidden".to_string()) {
                fails.push(format!("{bname} {enc}: non-operator props on an undefined route: got {carol:?}"));
            }
            let ops = run(&st, Op::Props, enc, Some(&token("ops"))).await;
            if ops.0 != 404 {
                fails.push(format!("{bname} {enc}: operator props on an undefined route: got {ops:?}"));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// The upload's root-scope refusal comes before any check that reads the stored verb: a
/// non-operator granted `write` on a root verb who also sends `exec=` is `403 forbidden`, not
/// the replacement's `400 invalid-input`.
async fn root_scope_upload_refusal_comes_before_the_replacement_checks() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    for (route, enc) in &ROUTES[..2] {
        let st = seeded(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(&["sub:ops"]))).await;
        let got = rq(
            crate::grants::test_router(&st),
            "POST",
            &format!("/act/modules?verb={enc}&kind=function&lang=text/javascript&exec=public"),
            Some(&token("carol")),
            &[],
            Some("text/javascript"),
            SRC,
        )
        .await;
        if (got.status.as_u16(), got.json["restact_code"].as_str().unwrap_or("")) != (403, "forbidden") {
            fails.push(format!(
                "{route}: write-grantee non-operator re-deploy with exec: got {} {}",
                got.status, got.text
            ));
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

/// The operator's DELETE bypass is the operator's alone: a holder of a role, group, scope, claim
/// or `public` entry of the list, the operator's path-scoped sub-token and the operator's
/// delegated request cannot use it, and the verb is still registered afterwards.
async fn root_scope_operator_delete_is_refused_for_everyone_else() {
    if !have_runner() {
        return;
    }
    let mut fails = Vec::new();
    let lists: [(&str, &'static [&'static str]); 5] = [
        ("role:admin", &["role:admin", "sub:ops"]),
        ("group:ops", &["group:ops", "sub:ops"]),
        ("scope:root:deploy", &["scope:root:deploy", "sub:ops"]),
        ("claim:team=ops", &["claim:team=ops", "sub:ops"]),
        ("public", &["public", "sub:ops"]),
    ];
    for (route, enc) in ROUTES {
        for (matcher, list) in lists {
            let st = build(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(list)));
            seed_owned(&st, route, "carol", SRC);
            let (_, claim, val) =
                MATCHER_CASES.iter().find(|c| c.0 == matcher).copied().unwrap_or(("public", "", "null"));
            let holder = if claim.is_empty() {
                token("dana")
            } else {
                token_with("dana", json!({ claim: serde_json::from_str::<serde_json::Value>(val).expect("json") }))
            };
            let got = rq(
                crate::grants::test_router(&st),
                "DELETE",
                &format!("/act/{enc}/code"),
                Some(&holder),
                &[],
                None,
                "",
            )
            .await;
            if got.status.as_u16() == 204 || st.exec.verb_policy(route).is_none() {
                fails.push(format!(
                    "{route}: a holder of '{matcher}' deleted carol's verb: got {} {}",
                    got.status, got.text
                ));
            }
        }
        let st = build(fresh_stores().remove(0).1, ObjectBinding::Implicit, Auth::On(Some(&["sub:ops"])));
        seed_owned(&st, route, "carol", SRC);
        let deleg = delegated_ops(&st).await;
        for (who, tok) in [("operator sub-token", subtoken_ops()), ("operator delegated", deleg)] {
            let got =
                rq(crate::grants::test_router(&st), "DELETE", &format!("/act/{enc}/code"), Some(&tok), &[], None, "")
                    .await;
            if got.status.as_u16() == 204 || st.exec.verb_policy(route).is_none() {
                fails.push(format!("{route}: {who} deleted carol's verb: got {} {}", got.status, got.text));
            }
        }
    }
    assert!(fails.is_empty(), "{} cells wrong:\n{}", fails.len(), fails.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn root_scope_operator_auth_and_matcher_refusal_cases() {
    crate::tests::test_support::run_async_cases!(
        root_scope_is_operator_only_in_every_binding_mode,
        root_scope_refusal_comes_before_the_strict_wildcard_conflict,
        root_scope_with_no_operator_configured_refuses_everyone,
        root_scope_without_authentication_is_unchanged,
        root_scope_operator_list_naming_anonymous_confers_nothing,
        root_scope_operator_is_never_conferred_by_a_role_group_scope_or_claim_matcher,
        root_scope_operator_is_never_conferred_by_the_public_or_owner_matcher,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn root_scope_operator_write_replace_rollback_delete_and_props_cases() {
    crate::tests::test_support::run_async_cases!(
        root_scope_operator_still_needs_write_on_a_verb_another_principal_owns,
        root_scope_operator_who_holds_write_replaces_a_root_verb_another_principal_owns,
        root_scope_rollback_refusal_ignores_a_stale_expected_echo,
        root_scope_operator_can_delete_a_root_verb_another_principal_owns,
        root_scope_props_refusal_does_not_depend_on_a_verb_being_defined,
        root_scope_upload_refusal_comes_before_the_replacement_checks,
        root_scope_operator_delete_is_refused_for_everyone_else,
    );
}
