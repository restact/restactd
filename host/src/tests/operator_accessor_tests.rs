//! An operator's own object write and accessor dispatch: it asks before running an accessor somebody else owns or
//! wrote, and `X-Restact-Operator-Exempt` carries the choice (ADR-0031). The operator is `sub:op`.
//!
//! The accessors are JavaScript, so a test skips with a note without the js-runner artifact and panics under
//! `RESTACT_REQUIRE_JS=1`. "Ran" is the `ran` member the accessor leaves on its object.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::http_verb::frame::HttpEntry;
use crate::policy::ObjectBinding;
use crate::store::{AttrsExt, Store};
use crate::tests::anchored_definitions_tests::{enc, have_runner, raw_send, R};
use crate::tests::grants_tests::{backends, mark_exchanged, rec, token, token_with, uniq, SECRET};
use crate::tests::http_tests::{mk_state_bound, with_reown_policy};
use crate::wasm_exec::{InvokeError, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const EXEMPT: &str = "x-restact-operator-exempt";
const RUN: (&str, &str) = (EXEMPT, "run-accessor");
const SKIP: (&str, &str) = (EXEMPT, "skip-accessor");
const MARK: &str = r#"function invoke(i){ obj.set("ran","1"); return "ran"; }"#;
const ANSWER: &str = r#"function invoke(i){ return "ran"; }"#;
/// The methods a write accessor serves, with the accessor name each reaches.
const WRITES: [(&str, &str); 5] =
    [("PUT", "update"), ("PATCH", "set"), ("PATCH", "update"), ("POST", "create"), ("DELETE", "delete")];

// ---- hosts ------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Opts {
    binding: ObjectBinding,
    trusted: Option<&'static str>,
    dispatch: bool,
    operator: bool,
    auth: bool,
}

const HOST: Opts = Opts { binding: ObjectBinding::Implicit, trusted: None, dispatch: true, operator: true, auth: true };
const STRICT: Opts = Opts { binding: ObjectBinding::Strict, ..HOST };

/// A host over `store`. It loads what the store already holds, so open it after the deploys it should see.
fn host(store: &Arc<dyn Store>, runner: &str, o: Opts) -> Arc<AppState> {
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    exec.set_policy_inheritance(true);
    exec.set_object_binding(o.binding);
    exec.set_ancestry_guard(crate::ancestry_guard::AncestryGuard::from_config(o.auth, o.binding.is_coupled()));
    exec.set_trusted_authors(
        o.trusted.and_then(|v| crate::policy::parse_author_list(Some(v.as_ref()), true).expect("an author list")),
    );
    let st = mk_state_bound(Arc::new(exec), o.auth.then(|| SECRET.to_vec()), Default::default(), o.binding);
    finish(st, store, coord, runner, o)
}

fn finish(
    st: Arc<AppState>,
    store: &Arc<dyn Store>,
    coord: Arc<dyn crate::coordinator::Coordinator>,
    runner: &str,
    o: Opts,
) -> Arc<AppState> {
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord;
    st.policy_inheritance = true;
    st.accessor_dispatch = o.dispatch;
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
    st.ancestry_guard = crate::ancestry_guard::AncestryGuard::from_config(o.auth, o.binding.is_coupled()).is_on();
    let st = Arc::new(st);
    let st = if o.operator { with_reown_policy(st, &["sub:op"]) } else { st };
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    crate::discovery::refresh_advertised_features(&st);
    st
}

// ---- requests and fixtures ---------------------------------------------------

async fn send(
    st: &Arc<AppState>,
    method: &str,
    path: &str,
    tok: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> R {
    let mut b = Request::builder().method(method).uri(format!("/act/{}", enc(path)));
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    if body.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    raw_send(st, b.body(Body::from(body.unwrap_or_default().to_string())).expect("request")).await
}

/// A write as the accessor tests send it: a member `k` to change, and no body for `DELETE`.
async fn write(st: &Arc<AppState>, method: &str, path: &str, tok: &str, headers: &[(&str, &str)]) -> R {
    let body = (method != "DELETE").then_some(r#"{"k":"new"}"#);
    send(st, method, path, Some(tok), headers, body).await
}

fn tag() -> String {
    uniq("oa").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase()
}

const WRITERS: &str =
    r#"{"read":["public"],"write":["owner","sub:op","sub:bob"],"delete":["owner","sub:op","sub:bob"]}"#;

/// An object holding `k`, owned by `owner`, under `policy`.
fn object(st: &Arc<AppState>, path: &str, owner: &str, policy: &str) {
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), Value::from("v"));
    m.insert("$owner".to_string(), Value::from(owner));
    m.insert("$policy".to_string(), Value::from(policy));
    st.store.put_attrs(path, &m).expect("seed object");
}

fn member(st: &Arc<AppState>, path: &str, name: &str) -> Option<String> {
    st.store.get_attrs(path).expect("get_attrs").str_of(name).map(String::from)
}

fn ran(st: &Arc<AppState>, path: &str) -> bool {
    st.store.get_attrs(path).expect("get_attrs").contains_key("ran")
}

/// The object is as [`object`] left it: it exists, `k` is unchanged and no accessor marked it.
fn untouched(st: &Arc<AppState>, path: &str, ctx: &str) {
    assert_eq!(member(st, path, "k").as_deref(), Some("v"), "{ctx}: the object is as it was");
    assert!(!ran(st, path), "{ctx}: the accessor did not run");
}

async fn deploy(st: &Arc<AppState>, tok: Option<&str>, route: &str, src: &str, extra: &str) {
    let kind = if route.ends_with(":get") { "function" } else { "action" };
    let uri =
        format!("/act/modules?verb={}&kind={kind}&exec=public&lang=text/javascript&wall_ms=30000{extra}", enc(route));
    let mut b = Request::builder().method("POST").uri(uri).header(header::CONTENT_TYPE, "text/javascript");
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let r = raw_send(st, b.body(Body::from(src.to_string())).expect("request")).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route}: {}", r.text);
}

/// An object owned by `alice` with a marking accessor `name` that `author` deployed.
async fn with_accessor(st: &Arc<AppState>, path: &str, name: &str, author: &str) {
    object(st, path, "alice", WRITERS);
    deploy(st, Some(&token(author)), &format!("{path}:{name}"), MARK, "").await;
}

/// A delegated token whose grant subject is `subject`, held by `bob`.
fn delegated(st: &Arc<AppState>, subject: &str, read_only: bool) -> String {
    let mut g = rec(subject, "bob");
    g.read_only = read_only;
    st.store.put_grant(&g).expect("put grant");
    mark_exchanged(&st.store, &g.id);
    let now = crate::store::now_unix();
    crate::auth::mint_hs256(
        &json!({"sub": subject, "aud": "restact-delegated", "act": {"sub": "bob"}, "grant": g.id, "iat": now, "exp": now + 600}),
        SECRET,
    )
}

fn sub_scoped(prefix: &str) -> String {
    token_with("op", json!({"aud": "restact-subtoken", "prefix": prefix}))
}

fn refused(r: &R, status: StatusCode, code: &str, ctx: &str) {
    assert_eq!(r.status, status, "{ctx}: want {status} {code}, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], code, "{ctx}: {}", r.text);
}

/// The answer that asks the operator to choose: it names the accessor.
fn asked(r: &R, name: &str, ctx: &str) {
    refused(r, StatusCode::FORBIDDEN, "forbidden", ctx);
    let detail = r.json["detail"].as_str().unwrap_or_default();
    assert!(detail.contains(&format!(":{name}")), "{ctx}: the detail names the accessor route: {detail}");
}

fn accessor_ran(r: &R, st: &Arc<AppState>, path: &str, ctx: &str) {
    assert_eq!(r.status, StatusCode::OK, "{ctx}: {}", r.text);
    assert!(ran(st, path), "{ctx}: the accessor ran: {}", r.text);
}

macro_rules! on_backends {
    ($(#[$doc:meta])* $name:ident, |$st:ident, $store:ident, $runner:ident, $n:ident| $body:block) => {
        $(#[$doc])*
        #[tokio::test]
        async fn $name() {
            let Some($runner) = have_runner() else { return };
            for backend in backends() {
                let ($n, $store) = (backend.name, backend.store.clone());
                #[allow(unused_variables)]
                let $st = host(&$store, &$runner, HOST);
                $body
            }
        }
    };
}

// ---- the edge decision --------------------------------------------------------

/// The header is a list: the ancestor exemption holds beside an accessor choice, on one line or several.
#[test]
fn the_exemption_header_is_read_as_a_list() {
    use crate::ancestry_guard::{operator_origin, CreateOrigin};
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let st = mk_state_bound(
        Arc::new(WasmtimeExecutor::new(store).expect("executor")),
        Some(SECRET.to_vec()),
        Default::default(),
        ObjectBinding::Strict,
    );
    let st = with_reown_policy(st, &["sub:op"]);
    let op = crate::auth::Principal { subject: Some("op".into()), ..crate::auth::Principal::anonymous() };
    let cases: [(&[&str], bool); 9] = [
        (&["ancestor-claim"], true),
        (&["ancestor-claim, skip-accessor"], true),
        (&["skip-accessor,ancestor-claim"], true),
        (&[" ancestor-claim ,  run-accessor"], true),
        (&["skip-accessor", "ancestor-claim"], true),
        (&["ancestor-claim", "run-accessor"], true),
        (&["skip-accessor"], false),
        (&["run-accessor"], false),
        (&["ancestor-claims, yes"], false),
    ];
    for (lines, exempt) in cases {
        let mut headers = axum::http::HeaderMap::new();
        for line in lines {
            headers.append(EXEMPT, line.parse().expect("value"));
        }
        assert_eq!(
            operator_origin(&st, &headers, &op, false),
            CreateOrigin::Request { operator_exempt: exempt, signal_absent: !exempt },
            "{lines:?}"
        );
    }
}

// ---- asking, and the choices --------------------------------------------------

on_backends!(an_operator_write_is_refused_where_another_wrote_the_accessor, |st, store, runner, n| {
    let t = tag();
    for (i, (method, name)) in WRITES.into_iter().enumerate() {
        let o = format!("{t}/o{i}");
        with_accessor(&st, &o, name, "alice").await;
        for headers in [&[][..], &[(EXEMPT, "ancestor-claim")], &[(EXEMPT, "yes")]] {
            let ctx = format!("[{n}] {method} :{name} {headers:?}");
            asked(&write(&st, method, &o, &token("op"), headers).await, name, &ctx);
            untouched(&st, &o, &ctx);
        }
    }
});

on_backends!(an_accessor_held_at_an_ancestor_asks_too, |st, store, runner, n| {
    let t = tag();
    let o = format!("{t}/o");
    object(&st, &o, "alice", WRITERS);
    deploy(&st, Some(&token("alice")), &format!("{t}/{{id}}:update"), MARK, "").await;
    asked(&write(&st, "PUT", &o, &token("op"), &[]).await, "update", n);
    untouched(&st, &o, n);
});

on_backends!(another_callers_write_runs_the_accessor, |st, store, runner, n| {
    let t = tag();
    for (i, (method, name)) in WRITES.into_iter().enumerate() {
        for who in ["bob", "alice"] {
            let o = format!("{t}/{who}{i}");
            with_accessor(&st, &o, name, "alice").await;
            let r = write(&st, method, &o, &token(who), &[]).await;
            accessor_ran(&r, &st, &o, &format!("[{n}] {who} {method} :{name}"));
        }
    }
});

on_backends!(run_accessor_runs_it, |st, store, runner, n| {
    let t = tag();
    for (i, (method, name)) in WRITES.into_iter().enumerate() {
        let o = format!("{t}/o{i}");
        with_accessor(&st, &o, name, "alice").await;
        // The control for the choice: without it the same request is refused.
        asked(&write(&st, method, &o, &token("op"), &[]).await, name, &format!("[{n}] {method} unasked"));
        let r = write(&st, method, &o, &token("op"), &[RUN]).await;
        accessor_ran(&r, &st, &o, &format!("[{n}] {method} :{name} run-accessor"));
    }
});

on_backends!(skip_accessor_writes_and_deletes_the_stored_object, |st, store, runner, n| {
    let t = tag();
    let (put, del) = (format!("{t}/put"), format!("{t}/del"));
    with_accessor(&st, &put, "update", "alice").await;
    with_accessor(&st, &del, "delete", "alice").await;
    let r = write(&st, "PUT", &put, &token("op"), &[SKIP]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    assert_eq!(member(&st, &put, "k").as_deref(), Some("new"), "[{n}] stored");
    assert!(!ran(&st, &put), "[{n}] the accessor did not run");
    let r = write(&st, "DELETE", &del, &token("op"), &[SKIP]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    assert!(st.store.get_attrs(&del).expect("get_attrs").is_empty(), "[{n}] the object is gone");
});

on_backends!(skip_accessor_with_no_accessor_is_the_plain_operation, |st, store, runner, n| {
    let t = tag();
    let o = format!("{t}/o");
    object(&st, &o, "alice", WRITERS);
    let r = write(&st, "PUT", &o, &token("op"), &[SKIP]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
    assert_eq!(member(&st, &o, "k").as_deref(), Some("new"), "[{n}] stored");
    let r = write(&st, "DELETE", &o, &token("op"), &[SKIP]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
});

on_backends!(skip_accessor_leaves_every_rule_of_the_object_in_force, |st, store, runner, n| {
    let t = tag();
    let o = token("op");

    // $policy: no write, no delete for the operator.
    let closed = format!("{t}/closed");
    object(&st, &closed, "alice", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#);
    deploy(&st, Some(&token("alice")), &format!("{closed}:update"), MARK, "").await;
    deploy(&st, Some(&token("alice")), &format!("{closed}:delete"), MARK, "").await;
    for method in ["PUT", "DELETE"] {
        let ctx = format!("[{n}] {method} against $policy");
        refused(&write(&st, method, &closed, &o, &[SKIP]).await, StatusCode::FORBIDDEN, "forbidden", &ctx);
        untouched(&st, &closed, &ctx);
    }

    // A property rule.
    let ruled = format!("{t}/ruled");
    with_accessor(&st, &ruled, "update", "alice").await;
    let props = r#"{"dataProperties":[{"name":"k","acl":{"read":["public"],"write":["owner"]}}]}"#;
    let r = send(&st, "PUT", &format!("{ruled}:update/props"), Some(&token("alice")), &[], Some(props)).await;
    assert!(r.status.is_success(), "[{n}] setup props: {}", r.text);
    let ctx = format!("[{n}] a property rule");
    refused(&write(&st, "PUT", &ruled, &o, &[SKIP]).await, StatusCode::FORBIDDEN, "forbidden", &ctx);
    untouched(&st, &ruled, &ctx);

    // Preconditions are the stored engine's, not the accessor path's 400.
    let cas = format!("{t}/cas");
    with_accessor(&st, &cas, "update", "alice").await;
    let ctx = format!("[{n}] a stale If-Match");
    let r = write(&st, "PUT", &cas, &o, &[SKIP, ("if-match", "\"stale\"")]).await;
    refused(&r, StatusCode::PRECONDITION_FAILED, "precondition-failed", &ctx);
    untouched(&st, &cas, &ctx);
    let r = write(&st, "PUT", &cas, &o, &[SKIP, ("if-match", "*")]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] a matching If-Match: {}", r.text);

    // The write scope.
    let scoped = format!("{t}/scoped");
    with_accessor(&st, &scoped, "update", "alice").await;
    let r = write(&st, "PUT", &scoped, &o, &[SKIP, ("restact-write-scope", "none")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] write scope none: {}", r.text);
    untouched(&st, &scoped, &format!("[{n}] write scope"));
});

on_backends!(skip_accessor_is_invalid_on_a_method_that_has_no_plain_operation, |st, store, runner, n| {
    let t = tag();
    let op = token("op");
    for (i, (method, name)) in
        [("PATCH", "set"), ("PATCH", "update"), ("POST", "create"), ("GET", "get")].into_iter().enumerate()
    {
        let o = format!("{t}/o{i}");
        with_accessor(&st, &o, name, "alice").await;
        let body = (method != "GET").then_some(r#"{"k":"new"}"#);
        let ctx = format!("[{n}] {method} :{name} skip-accessor");
        refused(&send(&st, method, &o, Some(&op), &[SKIP], body).await, StatusCode::BAD_REQUEST, "invalid-input", &ctx);
        untouched(&st, &o, &ctx);
    }
    // The same answer with no accessor there, and for HEAD.
    let bare = format!("{t}/bare");
    object(&st, &bare, "alice", WRITERS);
    for method in ["PATCH", "POST", "GET"] {
        let body = (method != "GET").then_some(r#"{"k":"new"}"#);
        let r = send(&st, method, &bare, Some(&op), &[SKIP], body).await;
        refused(&r, StatusCode::BAD_REQUEST, "invalid-input", &format!("[{n}] {method}, no accessor"));
    }
    let r = send(&st, "HEAD", &bare, Some(&op), &[SKIP], None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] HEAD: {}", r.text);
    untouched(&st, &bare, n);
});

on_backends!(both_accessor_values_together_are_invalid_from_the_operator, |st, store, runner, n| {
    let t = tag();
    for (i, (method, name)) in WRITES.into_iter().enumerate() {
        let o = format!("{t}/o{i}");
        with_accessor(&st, &o, name, "alice").await;
        for headers in [&[(EXEMPT, "run-accessor, skip-accessor")][..], &[SKIP, RUN]] {
            let ctx = format!("[{n}] {method} {headers:?}");
            let r = write(&st, method, &o, &token("op"), headers).await;
            refused(&r, StatusCode::BAD_REQUEST, "invalid-input", &ctx);
            untouched(&st, &o, &ctx);
        }
        // Authority is decided first.
        let ctx = format!("[{n}] {method} both, not the operator");
        let r = write(&st, method, &o, &token("bob"), &[SKIP, RUN]).await;
        refused(&r, StatusCode::FORBIDDEN, "forbidden", &ctx);
        untouched(&st, &o, &ctx);
    }
});

on_backends!(skip_accessor_is_forbidden_to_every_other_caller, |st, store, runner, n| {
    let t = tag();
    let (with, without) = (format!("{t}/with"), format!("{t}/without"));
    object(&st, &with, "alice", WRITERS);
    object(&st, &without, "alice", WRITERS);
    for name in ["update", "set", "create", "delete", "get"] {
        let src = if name == "get" { ANSWER } else { MARK };
        deploy(&st, Some(&token("alice")), &format!("{with}:{name}"), src, "").await;
    }
    let callers = [
        ("a writer", token("bob")),
        ("the object's owner", token("alice")),
        ("a delegated token of the operator", delegated(&st, "op", false)),
        ("a sub-scoped token of the operator", sub_scoped(&t)),
    ];
    for path in [&with, &without] {
        for (who, tok) in &callers {
            for method in ["PUT", "PATCH", "POST", "DELETE", "GET"] {
                let ctx = format!("[{n}] {who} {method} {path}");
                // A sub-scoped token's GET is a read it may make; the header alone decides here.
                let body = (!matches!(method, "DELETE" | "GET")).then_some(r#"{"k":"new"}"#);
                let r = send(&st, method, path, Some(tok), &[SKIP], body).await;
                refused(&r, StatusCode::FORBIDDEN, "forbidden", &ctx);
                untouched(&st, path, &ctx);
            }
        }
    }
    // A host with no operator named.
    let none = host(&store, &runner, Opts { operator: false, ..HOST });
    for path in [&with, &without] {
        for method in ["PUT", "DELETE"] {
            let ctx = format!("[{n}] no RESTACT_ADMIN_REOWN, {method} {path}");
            refused(&write(&none, method, path, &token("op"), &[SKIP]).await, StatusCode::FORBIDDEN, "forbidden", &ctx);
            untouched(&none, path, &ctx);
        }
    }
});

on_backends!(the_gates_before_dispatch_keep_their_answers, |st, store, runner, n| {
    let t = tag();
    let o = format!("{t}/o");
    with_accessor(&st, &o, "update", "alice").await;
    deploy(&st, Some(&token("alice")), &format!("{o}:delete"), MARK, "").await;
    let ro = delegated(&st, "op", true);
    for method in ["PUT", "DELETE"] {
        for headers in [&[][..], &[SKIP], &[RUN]] {
            let ctx = format!("[{n}] {method} {headers:?}");
            let r = write(&st, method, &o, &ro, headers).await;
            // A read-only grant is refused from the method alone.
            refused(&r, StatusCode::FORBIDDEN, "delegation-bound", &ctx);
            let body = (method == "PUT").then_some(r#"{"k":"new"}"#);
            let r = send(&st, method, &o, None, headers, body).await;
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{ctx} anonymous: {}", r.text);
            untouched(&st, &o, &ctx);
        }
    }
});

on_backends!(a_delegated_token_of_the_operator_dispatches_as_any_callers, |st, store, runner, n| {
    let t = tag();
    let rw = delegated(&st, "op", false);
    for (i, (method, name)) in WRITES.into_iter().enumerate() {
        for (j, headers) in [&[][..], &[RUN], &[(EXEMPT, "ancestor-claim")]].into_iter().enumerate() {
            let o = format!("{t}/o{i}h{j}");
            with_accessor(&st, &o, name, "alice").await;
            let r = write(&st, method, &o, &rw, headers).await;
            accessor_ran(&r, &st, &o, &format!("[{n}] delegated {method} :{name} {headers:?}"));
        }
    }
});

on_backends!(an_operator_read_still_runs_the_get_accessor_and_a_sub_token_read_does_not, |st, store, runner, n| {
    let t = tag();
    let o = format!("{t}/o");
    object(&st, &o, "alice", WRITERS);
    deploy(&st, Some(&token("alice")), &format!("{o}:get"), ANSWER, "").await;
    let r = send(&st, "GET", &o, Some(&token("op")), &[], None).await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "ran"), "[{n}]");
    let r = send(&st, "GET", &o, Some(&sub_scoped(&t)), &[], None).await;
    assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
    assert_eq!(r.json["k"], "v", "[{n}] the stored object: {}", r.text);
});

on_backends!(the_operators_own_accessor_runs_as_before, |st, store, runner, n| {
    let t = tag();
    let (full, under) = (format!("{t}/full"), format!("{t}/delegated"));
    with_accessor(&st, &full, "update", "op").await;
    object(&st, &under, "alice", WRITERS);
    deploy(&st, Some(&delegated(&st, "op", false)), &format!("{under}:update"), MARK, "").await;
    for o in [full, under] {
        let r = write(&st, "PUT", &o, &token("op"), &[]).await;
        accessor_ran(&r, &st, &o, &format!("[{n}] {o}"));
    }
});

/// A native verb, and a verb the trusted-authors list trusts, are not asked about.
#[tokio::test]
async fn a_native_or_listed_authors_accessor_is_not_asked_about() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let t = tag();
        let (native, listed) = (format!("{t}/native"), format!("{t}/listed"));
        let st = host(&store, &runner, HOST);
        with_accessor(&st, &listed, "update", "alice").await;
        let trusting = host(&store, &runner, Opts { trusted: Some("sub:alice"), ..HOST });
        object(&trusting, &native, "alice", WRITERS);
        let coord: Arc<dyn crate::coordinator::Coordinator> =
            Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let exec = WasmtimeExecutor::with_backends(
            store.clone(),
            coord.clone(),
            Arc::new(crate::quota::Quotas::from_env()),
            crate::wasm_exec::StoreRole::Server,
        )
        .expect("executor");
        let policy = crate::policy::Policy {
            owner: "the-host".into(),
            read: vec![crate::policy::Subject::Public],
            execute: vec![crate::policy::Subject::Public],
            write: vec![crate::policy::Subject::Owner],
        };
        exec.register_native_verb(
            &format!("{native}:update"),
            NativeVerbSpec::new(VerbKind::Action, policy),
            Arc::new(|_| Ok(b"ran-native".to_vec())),
        );
        let with_native = finish(
            mk_state_bound(Arc::new(exec), Some(SECRET.to_vec()), Default::default(), ObjectBinding::Implicit),
            &store,
            coord,
            &runner,
            HOST,
        );
        let r = write(&with_native, "PUT", &native, &token("op"), &[]).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "ran-native"), "[{n}] native");
        let r = write(&trusting, "PUT", &listed, &token("op"), &[]).await;
        accessor_ran(&r, &trusting, &listed, &format!("[{n}] a listed author's"));
    }
}

/// A seeded verb, which nobody signed in wrote, is asked about unless the list says `seeded`.
#[tokio::test]
async fn a_seeded_accessor_is_asked_about_unless_the_list_says_seeded() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let t = tag();
        let (plain, listed, other) = (format!("{t}/plain"), format!("{t}/listed"), format!("{t}/other"));
        let open = host(&store, &runner, Opts { auth: false, operator: false, ..HOST });
        for o in [&plain, &listed, &other] {
            object(&open, o, "alice", WRITERS);
            deploy(&open, None, &format!("{o}:update"), MARK, "").await;
        }

        let trusting = host(&store, &runner, Opts { trusted: Some("seeded"), ..HOST });
        let r = write(&trusting, "PUT", &listed, &token("op"), &[]).await;
        accessor_ran(&r, &trusting, &listed, &format!("[{n}] seeded is listed"));

        let st = host(&store, &runner, HOST);
        let ctx = format!("[{n}] the list unset");
        asked(&write(&st, "PUT", &plain, &token("op"), &[]).await, "update", &ctx);
        untouched(&st, &plain, &ctx);

        let without = host(&store, &runner, Opts { trusted: Some("sub:carol"), ..HOST });
        let ctx = format!("[{n}] a list without seeded");
        let r = write(&without, "PUT", &other, &token("op"), &[]).await;
        refused(&r, StatusCode::FORBIDDEN, "forbidden", &ctx);
        untouched(&without, &other, &ctx);
        let r = write(&without, "PUT", &other, &token("op"), &[SKIP]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{ctx}, skip-accessor: {}", r.text);
    }
}

/// An author the list does not name is asked about as any other: the answer names the accessor.
#[tokio::test]
async fn an_unlisted_authors_accessor_is_asked_about() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let o = format!("{}/o", tag());
        let st = host(&store, &runner, HOST);
        object(&st, &o, "alice", WRITERS);
        deploy(&st, Some(&token("alice")), &format!("{o}:update"), ANSWER, "&object=deny").await;
        let trusting = host(&store, &runner, Opts { trusted: Some("sub:carol"), ..HOST });
        let ctx = format!("[{n}] an unlisted author's");
        asked(&write(&trusting, "PUT", &o, &token("op"), &[]).await, "update", &ctx);
    }
}

/// What an accessor may do does not excuse it: one with no grant at all, or one running as its owner, is asked about.
#[tokio::test]
async fn a_powerless_or_owner_running_accessor_is_asked_about_too() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let t = tag();
        let st = host(&store, &runner, HOST);
        for (name, extra) in [("powerless", "&object=deny&compose=deny"), ("asowner", "&runs_as=owner")] {
            let o = format!("{t}/{name}");
            object(&st, &o, "alice", WRITERS);
            deploy(&st, Some(&token("alice")), &format!("{o}:update"), ANSWER, extra).await;
            let trusting = host(&store, &runner, Opts { trusted: Some("sub:carol"), ..HOST });
            for (list, on) in [("unset", &st), ("naming another", &trusting)] {
                let ctx = format!("[{n}] {name}, the list {list}");
                asked(&write(on, "PUT", &o, &token("op"), &[]).await, "update", &ctx);
                // The control: the invocation itself admits the operator, so only the question stood in the way.
                let r = write(on, "PUT", &o, &token("op"), &[RUN]).await;
                assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "ran"), "{ctx}");
            }
        }
    }
}

// `skip-accessor` is refused whatever would have answered: with dispatch off too, and on an anonymous read.
on_backends!(skip_accessor_is_refused_with_dispatch_off_and_on_an_anonymous_read, |st, store, runner, n| {
    let o = format!("{}/o", tag());
    with_accessor(&st, &o, "update", "alice").await;
    let off = host(&store, &runner, Opts { dispatch: false, ..HOST });
    for method in ["PUT", "PATCH", "POST", "DELETE", "GET"] {
        let ctx = format!("[{n}] dispatch off, {method}");
        let body = (!matches!(method, "DELETE" | "GET")).then_some(r#"{"k":"new"}"#);
        let r = send(&off, method, &o, Some(&token("bob")), &[SKIP], body).await;
        refused(&r, StatusCode::FORBIDDEN, "forbidden", &ctx);
        untouched(&off, &o, &ctx);
    }
    let r = send(&st, "GET", &o, None, &[SKIP], None).await;
    refused(&r, StatusCode::FORBIDDEN, "forbidden", &format!("[{n}] anonymous GET"));
    let r = write(&off, "PATCH", &o, &token("op"), &[SKIP]).await;
    refused(&r, StatusCode::BAD_REQUEST, "invalid-input", &format!("[{n}] dispatch off, the operator's PATCH"));
    untouched(&off, &o, n);
});

#[tokio::test]
async fn with_accessor_dispatch_off_nothing_is_asked() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let o = format!("{}/o", tag());
        let st = host(&store, &runner, HOST);
        with_accessor(&st, &o, "update", "alice").await;
        let off = host(&store, &runner, Opts { dispatch: false, ..HOST });
        let r = write(&off, "PUT", &o, &token("op"), &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert!(!ran(&off, &o), "[{n}] the stored engine served it");
    }
}

/// The exemption and the choice are separate: an accessor's own writes are never exempt from the ancestor guard.
#[tokio::test]
async fn a_put_that_needs_the_exemption_and_a_choice_takes_both() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let t = tag();
        let st = host(&store, &runner, HOST);
        deploy(&st, Some(&token("alice")), &format!("{t}/{{id}}:update"), MARK, "").await;
        let x = format!("{t}/x");
        object(&st, &format!("{x}/c"), "alice", WRITERS);
        let op = token("op");

        let r = write(&st, "PUT", &x, &op, &[(EXEMPT, "ancestor-claim")]).await;
        asked(&r, "update", &format!("[{n}] the exemption alone makes no choice"));
        let r = write(&st, "PUT", &x, &op, &[(EXEMPT, "ancestor-claim, run-accessor")]).await;
        refused(&r, StatusCode::CONFLICT, "ancestor-claim", &format!("[{n}] the accessor's write"));
        assert!(st.store.get_attrs(&x).expect("get_attrs").is_empty(), "[{n}] nothing created");
        let r = write(&st, "PUT", &x, &op, &[SKIP]).await;
        refused(&r, StatusCode::CONFLICT, "ancestor-claim", &format!("[{n}] a choice is no exemption"));
        let r = write(&st, "PUT", &x, &op, &[(EXEMPT, "ancestor-claim, skip-accessor")]).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] both: {}", r.text);
        assert!(!ran(&st, &x), "[{n}] the accessor did not run");
    }
}

// ---- the operator log -----------------------------------------------------------

#[tokio::test]
async fn each_operator_choice_is_logged_once_and_no_one_elses() {
    let Some(runner) = have_runner() else { return };
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    let lines = |path: &str, choice: &str| {
        layer
            .events()
            .iter()
            .filter_map(|e| e.fields.get("message").cloned())
            .filter(|m| m.contains(path) && m.contains(choice))
            .collect::<Vec<_>>()
    };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let t = tag();
        let st = host(&store, &runner, HOST);
        let (op, rw) = (token("op"), delegated(&st, "op", false));
        for choice in ["run-accessor", "skip-accessor"] {
            let (with, without) = (format!("{t}/{choice}/with"), format!("{t}/{choice}/without"));
            with_accessor(&st, &with, "update", "alice").await;
            object(&st, &without, "alice", WRITERS);
            for o in [&with, &without] {
                let r = write(&st, "PUT", o, &op, &[(EXEMPT, choice)]).await;
                assert!(r.status.is_success(), "[{n}] {choice} {o}: {}", r.text);
                assert_eq!(lines(o, choice).len(), 1, "[{n}] one line for {choice} on {o}: {:?}", lines(o, choice));
            }
            let other = format!("{t}/{choice}/other");
            with_accessor(&st, &other, "update", "alice").await;
            write(&st, "PUT", &other, &token("bob"), &[(EXEMPT, choice)]).await;
            write(&st, "PUT", &other, &rw, &[(EXEMPT, choice)]).await;
            write(&st, "PUT", &other, &op, &[]).await;
            assert_eq!(lines(&other, choice), Vec::<String>::new(), "[{n}] not an operator's choice");
        }
        // The line names the choice, on a path that holds neither word, and a refused choice is logged too.
        let (one, two, three) = (format!("{t}/one"), format!("{t}/two"), format!("{t}/three"));
        for o in [&one, &two, &three] {
            with_accessor(&st, o, "update", "alice").await;
        }
        let r = write(&st, "PUT", &one, &op, &[RUN]).await;
        assert!(r.status.is_success(), "[{n}] {}", r.text);
        let r = write(&st, "PUT", &two, &op, &[RUN, SKIP]).await;
        refused(&r, StatusCode::BAD_REQUEST, "invalid-input", &format!("[{n}] both"));
        let r = write(&st, "PATCH", &three, &op, &[SKIP]).await;
        refused(&r, StatusCode::BAD_REQUEST, "invalid-input", &format!("[{n}] skip on PATCH"));
        // A check that comes before the choice refuses it, and the choice is on record all the same.
        let early = format!("{t}/early");
        with_accessor(&st, &early, "update", "alice").await;
        let r = write(&st, "PUT", &early, &op, &[SKIP, ("restact-write-scope", "none")]).await;
        assert!(r.status.is_client_error(), "[{n}] premise, the write scope refuses: {} {}", r.status, r.text);
        untouched(&st, &early, n);
        assert_eq!(lines(&early, "skip-accessor").len(), 1, "[{n}] {:?}", lines(&early, "skip-accessor"));
        for (o, find, also) in [
            (&one, "run-accessor", "run-accessor"),
            (&two, "run-accessor", "skip-accessor"),
            (&three, "skip-accessor", "skip-accessor"),
        ] {
            let found = lines(o, find);
            assert!(found.len() == 1 && found[0].contains(also), "[{n}] one line naming {find} on {o}: {found:?}");
        }
    }
}

// ---- moving ownership -------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Moved {
    ObjectAndVerbs,
    ObjectOnly,
    Nothing,
}

/// `alice`'s object with `:update` and `:delete`, then ownership moved to the operator as `moved` says.
async fn moved_case(store: &Arc<dyn Store>, runner: &str, moved: Moved, o: &str) {
    let st = host(store, runner, HOST);
    object(&st, o, "alice", WRITERS);
    // Another author's verbs stay where they are when alice's ownership moves.
    let author = token(if moved == Moved::ObjectOnly { "carol" } else { "alice" });
    deploy(&st, Some(&author), &format!("{o}:update"), MARK, "").await;
    deploy(&st, Some(&author), &format!("{o}:delete"), MARK, "").await;
    if moved != Moved::Nothing {
        let body = json!({"from": "alice", "to": "op", "path": o, "subtree": true, "dryRun": false}).to_string();
        let mut b = Request::builder().method("POST").uri("/admin/reown");
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token("op")));
        b = b.header(header::CONTENT_TYPE, "application/json");
        let r = raw_send(&st, b.body(Body::from(body)).expect("request")).await;
        assert_eq!(r.status, StatusCode::OK, "reown: {}", r.text);
        assert_eq!(member(&st, o, "$owner").as_deref(), Some("op"), "premise: the object moved");
    }
}

const NEW_POLICY: &str = r#"{"$policy":{"read":["public"],"write":["owner","sub:op"],"delete":["owner","sub:op"]}}"#;

async fn after_moving(moved: Moved, opts: Opts) {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let o = format!("{}/o", tag());
        moved_case(&store, &runner, moved, &o).await;
        let st = host(&store, &runner, opts);
        let op = token("op");
        let ctx = format!("[{n}] {moved:?}");
        let before = member(&st, &o, "$policy");

        for (method, body, name) in [("DELETE", None, "delete"), ("PUT", Some(NEW_POLICY), "update")] {
            asked(&send(&st, method, &o, Some(&op), &[], body).await, name, &format!("{ctx} {method}"));
            untouched(&st, &o, &ctx);
            assert_eq!(member(&st, &o, "$policy"), before, "{ctx} {method}: the policy is as it was");
        }

        let r = send(&st, "PUT", &o, Some(&op), &[SKIP], Some(NEW_POLICY)).await;
        if moved == Moved::Nothing {
            // `$policy` is the owner's alone, which write access does not change.
            refused(&r, StatusCode::FORBIDDEN, "forbidden", &format!("{ctx} $policy"));
            assert_eq!(member(&st, &o, "$policy"), before, "{ctx}: the policy is as it was");
            let r = write(&st, "PUT", &o, &op, &[SKIP]).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "{ctx} a data write: {}", r.text);
        } else {
            assert_eq!(r.status, StatusCode::NO_CONTENT, "{ctx} $policy: {}", r.text);
            assert_ne!(member(&st, &o, "$policy"), before, "{ctx}: the policy changed");
        }
        assert!(!ran(&st, &o), "{ctx}: the accessor did not run");

        let r = send(&st, "DELETE", &o, Some(&op), &[SKIP], None).await;
        let gone = st.store.get_attrs(&o).expect("get_attrs").is_empty();
        // A coupled binding's delete removes the anchored verbs, which needs authority over each.
        if opts.binding.is_coupled() && moved != Moved::ObjectAndVerbs {
            refused(&r, StatusCode::FORBIDDEN, "forbidden", &format!("{ctx} strict DELETE"));
            assert!(!gone, "{ctx}: the object stands");
        } else {
            assert_eq!(r.status, StatusCode::NO_CONTENT, "{ctx} DELETE: {}", r.text);
            assert!(gone, "{ctx}: the object is gone");
        }
    }
}

#[tokio::test]
async fn after_the_object_and_its_verbs_move() {
    after_moving(Moved::ObjectAndVerbs, HOST).await;
}

#[tokio::test]
async fn after_the_object_and_its_verbs_move_under_strict_binding() {
    after_moving(Moved::ObjectAndVerbs, STRICT).await;
}

#[tokio::test]
async fn after_only_the_object_moves() {
    after_moving(Moved::ObjectOnly, HOST).await;
}

#[tokio::test]
async fn after_only_the_object_moves_under_strict_binding() {
    after_moving(Moved::ObjectOnly, STRICT).await;
}

#[tokio::test]
async fn where_the_policy_alone_admits_the_operator() {
    after_moving(Moved::Nothing, HOST).await;
}

#[tokio::test]
async fn where_the_policy_alone_admits_the_operator_under_strict_binding() {
    after_moving(Moved::Nothing, STRICT).await;
}

// ---- process isolation -------------------------------------------------------------

/// A host whose verbs run in worker processes. `None` where the server binary cannot be built.
fn isolated_host(runner: &str) -> Option<(tempfile::TempDir, Arc<AppState>)> {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "the restactd binary could not be built");
        return None;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let data = dir.path().to_str().expect("utf8").to_string();
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(data)).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(bin);
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let st = mk_state_bound(Arc::new(pe), Some(SECRET.to_vec()), Default::default(), ObjectBinding::Implicit);
    let st = finish(st, &store, coord, runner, HOST);
    Some((dir, st))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_choices_hold_under_process_isolation() {
    let Some(runner) = have_runner() else { return };
    let Some((_dir, st)) = isolated_host(&runner) else { return };
    let t = tag();
    let (put, del) = (format!("{t}/put"), format!("{t}/del"));
    with_accessor(&st, &put, "update", "alice").await;
    with_accessor(&st, &del, "delete", "alice").await;
    let op = token("op");
    asked(&write(&st, "PUT", &put, &op, &[]).await, "update", "isolated PUT");
    untouched(&st, &put, "isolated PUT");
    asked(&write(&st, "DELETE", &del, &op, &[]).await, "delete", "isolated DELETE");
    untouched(&st, &del, "isolated DELETE");
    let r = write(&st, "DELETE", &del, &op, &[SKIP]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "isolated skip: {}", r.text);
    let r = write(&st, "PUT", &put, &op, &[RUN]).await;
    accessor_ran(&r, &st, &put, "isolated run-accessor");
}

// ---- the frame asks too -------------------------------------------------------------

// The edge judges a definition that may be replaced before it runs, so these hand the frame a request the edge let
// through: the mark set, against a verb that does need a choice.

/// The verb kinds accessor dispatch hands a write to: an action, and an HTTP verb.
const KINDS: [(&str, bool, &str); 2] = [("action", false, ""), ("http", true, "&http=true")];

fn marked_context(unchosen: bool) -> Arc<crate::request::RequestContext> {
    let mut ctx = crate::request::RequestContext::new("PUT", Vec::new());
    ctx.operator_unchosen = unchosen;
    Arc::new(ctx)
}

fn operator() -> crate::auth::Principal {
    crate::auth::Principal { subject: Some("op".into()), ..crate::auth::Principal::anonymous() }
}

/// The operator's call into the executor, as accessor dispatch makes it.
async fn frame(st: &Arc<AppState>, route: &str, http: bool, unchosen: bool) -> Result<Vec<u8>, InvokeError> {
    let (exec, route) = (st.exec.clone(), route.to_string());
    tokio::task::spawn_blocking(move || {
        crate::request::with_request(marked_context(unchosen), || {
            let (op, body) = (operator(), br#"{"k":"new"}"#.to_vec());
            if http {
                let entry = HttpEntry::accessor("PUT");
                exec.invoke_http(&route, Some(VerbKind::Action), &op, body, entry).map(|o| o.body)
            } else {
                exec.invoke(&route, Some(VerbKind::Action), &op, body)
            }
        })
    })
    .await
    .expect("join")
}

/// An HTTP verb run with no request context entered.
async fn bare_frame(st: &Arc<AppState>, route: &str, unchosen: bool) -> Result<Vec<u8>, InvokeError> {
    let (exec, route) = (st.exec.clone(), route.to_string());
    tokio::task::spawn_blocking(move || {
        let entry = HttpEntry::accessor("PUT").with_operator_unchosen(unchosen);
        let body = br#"{"k":"new"}"#.to_vec();
        exec.invoke_http(&route, Some(VerbKind::Action), &operator(), body, entry).map(|o| o.body)
    })
    .await
    .expect("join")
}

/// Compared as the caller sees it: a worker's refusal reaches the parent as another variant.
fn frame_asked(r: Result<Vec<u8>, InvokeError>, route: &str, ctx: &str) {
    let want = (StatusCode::FORBIDDEN, "forbidden".to_string(), crate::policy::accessor_choice_detail(route));
    assert_eq!(r.map_err(crate::http_util::invoke_error_parts), Err(want), "{ctx}: want the question");
}

fn frame_ran(r: Result<Vec<u8>, InvokeError>, st: &Arc<AppState>, path: &str, ctx: &str) {
    assert!(r.is_ok(), "{ctx}: {r:?}");
    assert!(ran(st, path), "{ctx}: the accessor ran");
}

/// Another's verb is refused with the mark and runs without it, the operator's own runs with it, and so does a
/// verb of somebody else that the operator's own composes.
async fn frame_cases(st: &Arc<AppState>, n: &str) {
    let t = tag();
    for (kind, http, extra) in KINDS {
        let ctx = format!("[{n}] {kind}");
        let (theirs, own) = (format!("{t}/{kind}/theirs"), format!("{t}/{kind}/own"));
        for (o, author) in [(&theirs, "alice"), (&own, "op")] {
            object(st, o, "alice", WRITERS);
            deploy(st, Some(&token(author)), &format!("{o}:update"), MARK, extra).await;
        }
        let route = format!("{theirs}:update");
        frame_asked(frame(st, &route, http, true).await, &route, &ctx);
        untouched(st, &theirs, &ctx);
        frame_ran(frame(st, &route, http, false).await, st, &theirs, &ctx);
        frame_ran(frame(st, &format!("{own}:update"), http, true).await, st, &own, &ctx);
    }

    // An HTTP verb's entry carries the mark by itself where no request context was entered.
    let o = format!("{t}/bare");
    object(st, &o, "alice", WRITERS);
    deploy(st, Some(&token("alice")), &format!("{o}:update"), MARK, "&http=true").await;
    let (route, ctx) = (format!("{o}:update"), format!("[{n}] no context"));
    frame_asked(bare_frame(st, &route, true).await, &route, &ctx);
    untouched(st, &o, &ctx);
    frame_ran(bare_frame(st, &route, false).await, st, &o, &ctx);

    // An HTTP verb composes functions only, so the composing root is an action.
    let (root, child) = (format!("{t}/root"), format!("{t}/child"));
    object(st, &root, "alice", WRITERS);
    object(st, &child, "alice", WRITERS);
    deploy(st, Some(&token("alice")), &format!("{child}:act"), MARK, "").await;
    let src = format!(r#"function invoke(i){{ return compose("{child}:act", "{{}}"); }}"#);
    let calls = format!("&calls={}", enc(&format!("{child}:act")));
    deploy(st, Some(&token("op")), &format!("{root}:update"), &src, &calls).await;
    let r = frame(st, &format!("{root}:update"), false, true).await;
    frame_ran(r, st, &child, &format!("[{n}] a composed child of another's"));

    // The write inside the operator's own accessor fires another's hook, which is nobody's request.
    let o = format!("{t}/hooked");
    object(st, &o, "alice", WRITERS);
    let hook = r#"function invoke(i){ obj.set("hooked","1"); return "ok"; }"#;
    deploy(st, Some(&token("alice")), &format!("{o}:onChange"), hook, "").await;
    deploy(st, Some(&token("op")), &format!("{o}:update"), MARK, "").await;
    frame_ran(frame(st, &format!("{o}:update"), false, true).await, st, &o, &format!("[{n}] beside a hook"));
    for _ in 0..100 {
        if member(st, &o, "hooked").is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(member(st, &o, "hooked").as_deref(), Some("1"), "[{n}] another's hook ran without a choice");
}

/// The claim a keyed call took before the frame refused it is released: the same key runs once a choice is made.
/// Drives the handlers accessor dispatch hands a write to, past the edge check.
async fn keyed_cases(st: &Arc<AppState>, n: &str) {
    use crate::request::EdgeMarks;
    let t = tag();
    for (kind, http, extra) in KINDS {
        let o = format!("{t}/{kind}");
        object(st, &o, "alice", WRITERS);
        deploy(st, Some(&token("alice")), &format!("{o}:update"), MARK, extra).await;
        let route = format!("{o}:update");
        for (unchosen, want) in [(true, StatusCode::FORBIDDEN), (false, StatusCode::OK)] {
            let (key, body) = (Some(format!("key-{t}-{kind}")), r#"{"k":"new"}"#.into());
            let resp = if http {
                let entry = HttpEntry::accessor("PUT").with_operator_unchosen(unchosen);
                crate::invoke::invoke_http_action(
                    st,
                    &route,
                    entry,
                    operator(),
                    key,
                    body,
                    Vec::new(),
                    None,
                    None,
                    None,
                )
                .await
            } else {
                let marks = EdgeMarks { operator_unchosen: unchosen, ..Default::default() };
                crate::invoke::invoke_action(
                    st,
                    &route,
                    operator(),
                    key,
                    body,
                    Vec::new(),
                    None,
                    None,
                    None,
                    Default::default(),
                    marks,
                )
                .await
            };
            assert_eq!(resp.status(), want, "[{n}] {kind}, unchosen {unchosen}");
            assert_eq!(ran(st, &o), !unchosen, "[{n}] {kind}, unchosen {unchosen}");
        }
    }
}

on_backends!(the_root_frame_asks_on_the_definition_it_runs, |st, store, runner, n| {
    frame_cases(&st, n).await;
    keyed_cases(&st, n).await;

    let o = format!("{}/listed", tag());
    with_accessor(&st, &o, "update", "alice").await;
    let trusting = host(&store, &runner, Opts { trusted: Some("sub:alice"), ..HOST });
    let r = frame(&trusting, &format!("{o}:update"), false, true).await;
    frame_ran(r, &trusting, &o, &format!("[{n}] a listed author's"));
});

#[tokio::test(flavor = "multi_thread")]
async fn the_root_frame_asks_under_process_isolation() {
    let Some(runner) = have_runner() else { return };
    let Some((_dir, st)) = isolated_host(&runner) else { return };
    frame_cases(&st, "isolated").await;
    keyed_cases(&st, "isolated").await;
}

/// Writing a verb's code does not make it the writer's own while somebody else owns it.
#[tokio::test]
async fn a_verb_another_owns_is_asked_about_after_the_operator_wrote_its_code() {
    let Some(runner) = have_runner() else { return };
    for backend in backends() {
        let (n, store) = (backend.name, backend.store.clone());
        let o = format!("{}/o", tag());
        let st = host(&store, &runner, HOST);
        with_accessor(&st, &o, "update", "alice").await;
        let route = format!("{o}:update");
        for (who, tail, kind, body, want) in [
            ("alice", "policy", "application/json", r#"{"write":["owner","sub:op"]}"#, StatusCode::NO_CONTENT),
            ("op", "code", "text/javascript", MARK, StatusCode::NO_CONTENT),
        ] {
            let b = Request::builder()
                .method("PUT")
                .uri(format!("/act/{}/{tail}", enc(&route)))
                .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
                .header(header::CONTENT_TYPE, kind);
            let r = raw_send(&st, b.body(Body::from(body)).expect("request")).await;
            assert_eq!(r.status, want, "[{n}] setup PUT {tail}: {}", r.text);
        }
        asked(&write(&st, "PUT", &o, &token("op"), &[]).await, "update", n);
        untouched(&st, &o, n);
    }
}

/// Use the original credential for each definition, including on accessor dispatch.
async fn compute_cases(mut state: Arc<AppState>) {
    // Only the direct credential can replace a service-root definition (ADR-0214).
    Arc::get_mut(&mut state).expect("unshared state").reset_policy =
        Some(vec![crate::policy::Subject::Sub("alice".into())]);
    let st = &state;
    use tower::ServiceExt;
    const ASK: (&str, &str) = ("prefer", "restact-compute-units");
    const USED: &str = "restact-compute-units";
    let (t, owner, op) = (tag(), token("alice"), token("op"));
    let send = async |method: &str, path: &str, who: &str, fields: &[(&str, &str)]| {
        let mut b = Request::builder()
            .method(method)
            .uri(format!("/act/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {who}"));
        for (k, v) in fields {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(st).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, _) = resp.into_parts();
        parts
    };
    let agent = delegated(st, "alice", false);
    for (name, extra, allowed) in [("own", "", true), ("lent", "&runs_as=owner", false), ("foreign", "", false)] {
        let child = format!("{t}/{name}/child:get");
        let root = format!("{t}/{name}/root:get");
        let author = if name == "foreign" { token("bob") } else { owner.clone() };
        deploy(st, Some(&author), &child, ANSWER, extra).await;
        let src = format!(r#"function invoke(i){{ return compose("{child}", "{{}}"); }}"#);
        deploy(st, Some(&owner), &root, &src, &format!("&calls={}", enc(&child))).await;
        for (who, show) in [(&agent, allowed), (&owner, name != "foreign"), (&op, true)] {
            let r = send("GET", &root, who, &[ASK]).await;
            assert_eq!(r.status, 200, "{name}");
            assert_eq!(r.headers.contains_key(USED), show, "{name}");
        }
    }
    // The store can name a different code version by the time the delegate check reads it.
    let changed = format!("{t}/changed:get");
    deploy(st, Some(&owner), &changed, ANSWER, "").await;
    let ordinary = send("GET", &changed, &agent, &[]).await;
    assert!(send("GET", &changed, &agent, &[ASK]).await.headers.contains_key(USED));
    let mut record = st.store.deployment(&changed).unwrap().unwrap();
    record.source_sha256 = Some("0".repeat(64));
    let store = st.store.clone();
    crate::tests::http_tests::after_run_hooks()
        .lock()
        .unwrap()
        .push((changed.clone(), Box::new(move || store.put_deployment(&record).unwrap())));
    let stale = send("GET", &changed, &agent, &[ASK]).await;
    assert_eq!(stale.status, 200);
    assert!(!stale.headers.contains_key(USED));
    assert_eq!(stale.headers[header::CACHE_CONTROL], ordinary.headers[header::CACHE_CONTROL]);
    assert_eq!(stale.headers[header::ETAG], ordinary.headers[header::ETAG]);

    let parent = format!("{t}/caller:run");
    deploy(st, Some(&owner), ":global", ANSWER, "").await;
    deploy(st, Some(&owner), &parent, r#"function invoke(i){ return compose(":global", "{}"); }"#, "&calls=%3Aglobal")
        .await;
    for (who, show) in [(&agent, false), (&owner, true)] {
        let r = send("POST", &parent, who, &[ASK]).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.headers.contains_key(USED), show, "root-scope child");
    }
    for (kind, _, extra) in KINDS {
        let path = format!("{t}/{kind}");
        let route = format!("{path}:get");
        deploy(st, Some(&owner), &route, ANSWER, extra).await;
        let plain = send("GET", &route, &owner, &[]).await;
        assert_eq!(plain.status, 200);
        assert!(!plain.headers.contains_key(USED));
        let tag = plain.headers[header::ETAG].to_str().unwrap();
        for (method, target, who, fields, expected) in [
            ("GET", &path, &owner, vec![ASK], 200),
            ("GET", &path, &agent, vec![ASK], 200),
            ("GET", &route, &agent, vec![("prefer", "wait=5, RESTACT-COMPUTE-UNITS")], 200),
            ("GET", &route, &owner, vec![("prefer", "wait=5"), ASK], 200),
            ("HEAD", &route, &op, vec![ASK], 200),
            ("GET", &route, &owner, vec![ASK, ("if-none-match", tag)], 304),
        ] {
            let r = send(method, target, who, &fields).await;
            assert_eq!(r.status, expected, "{method} {target}");
            assert!(r.headers[USED].to_str().unwrap().parse::<u64>().unwrap() > 0);
            assert_eq!(r.headers.get_all(header::CACHE_CONTROL).iter().count(), 1);
            assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");
            assert_eq!(r.headers[header::ETAG], tag);
        }
        for who in [token("bob"), delegated(st, "op", false), delegated(st, "alice", true)] {
            let r = send("GET", &route, &who, &[ASK]).await;
            assert_eq!(r.status, 200);
            assert!(!r.headers.contains_key(USED));
            assert_eq!(r.headers[header::CACHE_CONTROL], plain.headers[header::CACHE_CONTROL]);
        }
        // ADR-0092 restricts a sub-token to bare object reads. Opting in cannot change the refusal.
        let refused = send("GET", &route, &sub_scoped(&t), &[ASK]).await;
        assert_eq!(refused.status, 403);
        assert!(!refused.headers.contains_key(USED));
        for fields in [
            vec![(ASK.0, "restact-compute-units=1")],
            vec![(ASK.0, "restact-compute-units;foo")],
            vec![(ASK.0, r#"example="a, restact-compute-units, b""#)],
            vec![(ASK.0, r#"example="a\", restact-compute-units, b""#)],
        ] {
            assert!(!send("GET", &route, &owner, &fields).await.headers.contains_key(USED));
        }
        let action = format!("{path}:act");
        deploy(st, Some(&owner), &action, ANSWER, extra).await;
        if extra.is_empty() {
            let accepted = send("POST", &action, &owner, &[ASK, ("prefer", "respond-async; foo=bar")]).await;
            assert_eq!(accepted.status, 202);
            assert!(!accepted.headers.contains_key(USED));
        } else {
            let route = format!("{path}:missing");
            let source = "function handle(i){ response.setStatus(404); return {body: 'missing'}; }";
            deploy(st, Some(&owner), &route, source, extra).await;
            let error = send("POST", &route, &owner, &[ASK]).await;
            assert_eq!(error.status, 404);
            assert!(!error.headers.contains_key(USED));
            let route = format!("{path}:redirect");
            let source = "function handle(i){ return {status: 303, headers: {Location: 'x'}}; }";
            deploy(st, Some(&owner), &route, source, "&http=true&redirects=same-origin").await;
            let redirect = send("POST", &route, &owner, &[ASK]).await;
            assert_eq!(redirect.status, 303);
            assert!(redirect.headers.contains_key(USED));
            assert_eq!(redirect.headers[header::CACHE_CONTROL], "no-store");
        }
        let fields = [ASK, ("idempotency-key", kind)];
        for first in [true, false] {
            let r = send("POST", &action, &owner, &fields).await;
            assert_eq!(r.status, 200);
            assert_eq!(r.headers.contains_key(USED), first);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn compute_reports_follow_the_callers_own_authority_and_never_replay() {
    let Some(runner) = have_runner() else { return };
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    compute_cases(host(&store, &runner, HOST)).await;
    if let Some((_dir, st)) = isolated_host(&runner) {
        compute_cases(st).await;
    }
}
