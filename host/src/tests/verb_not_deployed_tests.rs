//! restactd#737 -- a route that resolves to no verb answers `404 verb-not-deployed`, and no verb that
//! ran can make its caller believe the route it was invoked on is empty. Written FIRST (TDD). Child of
//! [`super`] (`delegation_stamp_tests`), reusing its world: an auth-on host with the JS tier, every
//! backend of `grants_tests::backends`, and a process-isolation twin (a `ProcessExecutor` over an
//! `FsStore` with the real `restactd` binary as the worker).
//!
//! Every test name starts with `vnd_`: `cargo test -p restactd --lib vnd_`.
//!
//! What is checked, by the decision table it comes from:
//!
//! * H1 to H11 over HTTP: the direct invocation of an absent route, bound and unbound, for every
//!   caller; the order of the other refusals in front of and behind it; the forged code; the async path.
//! * D4: no existence oracle, no object lookup.
//! * C1 to C10 from JavaScript and Python: what a composing verb sees, and the rewrite of a code a
//!   verb that ran passes up or forges.
//! * A1, A5, A6: the accessor plane.
//!
//! Cells that pass on today's tree are controls (the other refusals keep their codes, an unaddressable
//! route stays `not-found`) and are marked so; every other cell fails today because the code does not
//! exist. A control sits BEFORE the cell it guards so a red run names the missing behaviour, not a
//! broken harness. Natives, the Wasm tier, the facet and discovery are in `verb_not_deployed_host_tests`.
//!
//! Python cells need the monty runner and run in-process only (the worker under process isolation is
//! not given the Python runner by these fixtures). They skip with a note when it is absent and panic
//! under `RESTACT_REQUIRE_PY=1`.
//!
//! Where the ADR is silent the choice is marked `PIN`; the implementer follows it or escalates.

use super::*;

use crate::tests::anchored_definitions_tests::enc;

/// `hostCode`, as `docs/authoring-verbs.md` documents it.
const HC: &str = r#"function hostCode(e){ var m=String((e&&e.message)||""); return m.indexOf("\u0001restact-host-error\u0001")===0 ? m.split("\u0001")[2] : null; }"#;

/// The tag a script plants to throw a host code: `\u0001restact-host-error\u0001<code>\u0001<message>`.
fn js_throw(code: &str, msg: &str) -> String {
    format!(r#"function invoke(i){{ throw new Error("\u0001restact-host-error\u0001{code}\u0001{msg}"); }}"#)
}

/// A composer: composes the route in its input and reports what the call did, as
/// `ok:<output>` or `caught:<hostCode>:<message text>`.
fn js_composer() -> String {
    format!(
        r#"{HC} function invoke(i){{ try {{ return "ok:" + compose(String(i), "p"); }} catch(e) {{ return "caught:" + hostCode(e) + ":" + String(e.message).split("\u0001").pop(); }} }}"#
    )
}

const PY_COMPOSER: &str = r#"def host_code(e):
    m = str(e)
    return m.split("\u0001")[2] if m.startswith("\u0001restact-host-error\u0001") else None

def invoke(i):
    try:
        return "ok:" + str(compose(str(i), "p"))
    except Exception as e:
        return "caught:" + str(host_code(e)) + ":" + str(e).split("\u0001")[-1]
"#;

/// A short alphanumeric tag, so a route is unique per test run (a shared PostgreSQL database needs no
/// truncation) and valid in a path.
fn t() -> String {
    uniq("v").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

/// One request with an optional bearer, content type and extra headers.
async fn rq(
    w: &W,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    ctype: Option<&str>,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let resp = crate::grants::test_router(&w.st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// `POST /act/<route>` with a text body.
async fn post(w: &W, tok: Option<&str>, route: &str, body: &str) -> Resp {
    rq(w, "POST", &format!("/act/{route}"), tok, Some("text/plain"), &[], body).await
}

async fn get(w: &W, tok: Option<&str>, route: &str) -> Resp {
    rq(w, "GET", &format!("/act/{route}"), tok, None, &[], "").await
}

/// The `restact_code` of a problem body.
fn rc(r: &Resp) -> String {
    r.json["restact_code"].as_str().unwrap_or("").to_string()
}

/// A `404 verb-not-deployed` answer with the fixed host sentence.
fn vnd(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{what}: {}", r.text);
    assert_eq!(rc(r), "verb-not-deployed", "{what}: {}", r.text);
    assert_eq!(r.json["detail"], "no verb deployed", "{what}: the fixed host sentence: {}", r.text);
}

/// A `404 not-found` answer.
fn not_found(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{what}: {}", r.text);
    assert_eq!(rc(r), "not-found", "{what}: {}", r.text);
}

fn py_runner_path() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py-runner");
    None
}

/// Deploy a Python source verb as `tok`.
async fn must_deploy_py(w: &W, tok: &str, route: &str, extra: &str, src: &str) {
    let r = w
        .raw(
            "POST",
            &format!("/act/modules?verb={route}&lang=text/x-python&wall_ms=30000&{extra}"),
            tok,
            "text/x-python",
            src.as_bytes().to_vec(),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {route} (py): {}", r.text);
}

/// A path-scoped sub-token over a fresh object of `tok`'s.
async fn sub_token(w: &W, tok: &str) -> String {
    let obj = t();
    w.obj(tok, &obj).await;
    let m = w.req("POST", "/act/tokens/sub", Some(tok), Some(json!({"prefix": obj}))).await;
    assert_eq!(m.status, StatusCode::OK, "mint a sub-token: {}", m.text);
    m.json["token"].as_str().expect("sub-token").to_string()
}

// =========================================================================
// H1 to H11: the direct invocation
// =========================================================================

async fn direct(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    w.must_deploy(&at, &format!("{c}:ping"), "kind=action&exec=public", r#"function invoke(i){ return "pong"; }"#)
        .await;
    w.must_deploy(&at, &format!("{c}:fn"), "kind=function&exec=public", r#"function invoke(i){ return "fnout"; }"#)
        .await;

    // Control: a deployed route answers.
    let r = post(w, Some(&bt), &format!("{c}:ping"), "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "pong"), "control: a deployed action runs");

    // H4: every caller, both methods, bound and unbound, deep and shallow. The route is absent whatever
    // is stored at its path and whoever asks.
    let unbound = format!("nosuch{c}");
    for (who, tok) in [("alice", Some(at.as_str())), ("bob", Some(bt.as_str())), ("anonymous", None)] {
        for (method, route) in [
            ("GET", format!("{c}:nosuch")),
            ("POST", format!("{c}:nosuch")),
            ("GET", format!("{c}/deep/x:nosuch")),
            ("POST", format!("{c}/deep/x:nosuch")),
            ("GET", format!("{c}other:nosuch")),
            ("POST", format!(":{unbound}")),
            ("GET", format!(":{unbound}")),
        ] {
            let r = rq(w, method, &format!("/act/{route}"), tok, Some("text/plain"), &[], "").await;
            vnd(&r, &format!("H4 {who} {method} {route}"));
            let want = route.split_once(':').map(|(_, v)| format!(":{v}")).unwrap_or_default();
            assert_eq!(
                r.json["restact_verb"],
                want.as_str(),
                "{who} {method} {route}: restact_verb names the verb part: {}",
                r.text
            );
        }
        // HEAD carries no body: the status is the whole observable answer.
        let r = rq(w, "HEAD", &format!("/act/{c}:nosuch"), tok, None, &[], "").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "H4 {who} HEAD");
    }
    let r = rq(w, "HEAD", &format!("/act/{c}:fn"), Some(&bt), None, &[], "").await;
    assert_eq!(r.status, StatusCode::OK, "control: HEAD on a deployed function");

    // B1: an unbound `/:verb` resolves at the root only. `a:verb` existing does not count.
    let vv = format!("vv{c}");
    w.must_deploy(&at, &format!("{c}b1:{vv}"), "kind=action&exec=public", r#"function invoke(i){ return "bound"; }"#)
        .await;
    vnd(&post(w, Some(&bt), &format!(":{vv}"), "").await, "B1 an unbound route does not find a bound verb");
    // A root-scope verb is the operator's to deploy over HTTP, so it is planted through the executor.
    w.st.exec
        .deploy_source(
            &format!(":{vv}"),
            br#"function invoke(i){ return "root"; }"#,
            crate::wasm_exec::DeployOptions {
                http: None,
                kind: crate::wasm_exec::VerbKind::Action,
                limits: crate::wasm_exec::Limits::default(),
                allowed_calls: Default::default(),
                source_media_type: "text/javascript".to_string(),
                policy: crate::policy::Policy {
                    owner: "alice".to_string(),
                    read: vec![crate::policy::Subject::Owner],
                    execute: vec![crate::policy::Subject::Public],
                    write: vec![crate::policy::Subject::Owner],
                },
                grant_compose: false,
                grant_data: false,
                grant_event: false,
                grant_llm: false,
                produces: None,
                description: None,
                requires: Vec::new(),
                schemas: Default::default(),
                runs_as_owner: false,
                invoker_grant: false,
                paused: false,
                deployed_by: Some("alice".to_string()),
                stamp: Default::default(),
            },
        )
        .expect("plant the root verb");
    let r = post(w, Some(&bt), &format!(":{vv}"), "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "root"), "B1 control: the root verb runs once deployed");

    // B2 control: a bound literal verb is found by the walk `a/b`, `a`, root.
    let r = post(w, Some(&bt), &format!("{c}/deep/x:ping"), "").await;
    assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "pong"), "B2 control: the walk finds the ancestor's verb");

    // B3 control: an entity pattern resolves for every instance, stored or not.
    w.must_deploy(
        &at,
        &enc(&format!("{c}ctr/{{id}}:incr")),
        "kind=action&exec=public",
        r#"function invoke(i){ return "incr"; }"#,
    )
    .await;
    let r = post(w, Some(&bt), &format!("{c}ctr/never-stored:incr"), "").await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "incr"),
        "B3 control: runs on an instance that was never stored"
    );

    // H1 control (passes today): a dot segment is refused before resolution.
    for tail in [format!("{c}/../x:nosuch"), format!("{c}/%2e%2e/x:nosuch")] {
        let r = post(w, Some(&bt), &tail, "").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "H1 {tail}: {}", r.text);
        assert_eq!(rc(&r), "invalid-input", "H1 {tail}: {}", r.text);
    }
    // H3 control (passes today, and is what a naive implementation breaks): an unaddressable object
    // part is `not-found`, never "absent".
    for tail in [format!("{c}/@b:nosuch"), format!("@host{c}:nosuch")] {
        for method in ["GET", "POST"] {
            let r = rq(w, method, &format!("/act/{tail}"), Some(&bt), Some("text/plain"), &[], "").await;
            // The HTTP edge refuses an `@` segment before resolution (400 invalid-input, pinned by
            // `dot_segment_tests`); what matters here is that it is never the new code.
            assert_eq!(
                (r.status, rc(&r).as_str()),
                (StatusCode::BAD_REQUEST, "invalid-input"),
                "H3 {method} {tail}: {}",
                r.text
            );
        }
    }

    // H5 control: a definition resolves and the method does not match its kind.
    let r = get(w, Some(&bt), &format!("{c}:ping")).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "H5 GET on an action: {}", r.text);
    let r = post(w, Some(&bt), &format!("{c}:fn"), "").await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "H5 POST on a function: {}", r.text);
}

async fn vnd_h4_an_absent_route_answers_verb_not_deployed_for_every_caller() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        direct(&w).await;
    }
}

async fn vnd_h4_an_absent_route_answers_verb_not_deployed_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    direct(&w).await;
}

// ---- H2: refusals decided from the credential come first and say the same on both routes ------------

async fn credential_refusals(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let c = t();
    w.must_deploy(&at, &format!("{c}:ping"), "kind=action&exec=public", r#"function invoke(i){ return "pong"; }"#)
        .await;
    w.must_deploy(&at, &format!("{c}:fn"), "kind=function&exec=public", r#"function invoke(i){ return "f"; }"#).await;

    // A path-scoped sub-token may not invoke any verb route (ADR-0092): the same refusal whether or not
    // a verb resolves, so it cannot probe the registry.
    let sub = sub_token(w, &at).await;
    for method in ["GET", "POST"] {
        let present = rq(
            w,
            method,
            &format!("/act/{c}:{}", if method == "GET" { "fn" } else { "ping" }),
            Some(&sub),
            Some("text/plain"),
            &[],
            "",
        )
        .await;
        let absent = rq(w, method, &format!("/act/{c}:nosuch"), Some(&sub), Some("text/plain"), &[], "").await;
        assert_eq!(
            present.status,
            StatusCode::FORBIDDEN,
            "control: a sub-token on a present route, {method}: {}",
            present.text
        );
        assert_eq!(absent.status, present.status, "H2 {method}: a sub-token on an absent route: {}", absent.text);
        assert_eq!(rc(&absent), rc(&present), "H2 {method}: the same code on both: {}", absent.text);
        assert_ne!(
            rc(&absent),
            "verb-not-deployed",
            "H2 {method}: a bounded credential learns nothing about the registry"
        );
    }

    // A read-only grant may not POST (ADR-0109): again identical on a present and an absent route.
    let (_g, dt) = w.grant(&at, &bob, true).await;
    let present = post(w, Some(&dt), &format!("{c}:ping"), "").await;
    let absent = post(w, Some(&dt), &format!("{c}:nosuch"), "").await;
    assert_eq!(
        present.status,
        StatusCode::FORBIDDEN,
        "control: a read-only grant on a present action: {}",
        present.text
    );
    assert_eq!(absent.status, present.status, "H2: a read-only grant on an absent route: {}", absent.text);
    assert_eq!(rc(&absent), rc(&present), "H2: the same code on both: {}", absent.text);
    assert_ne!(rc(&absent), "verb-not-deployed", "H2: a read-only grant learns nothing about the registry");
    // A read-only grant may still GET an absent route, and learns the absence like anyone: H4.
    vnd(&get(w, Some(&dt), &format!("{c}:nosuch")).await, "a read-only grant's GET of an absent route");
    let _ = bt;
}

async fn vnd_h2_credential_refusals_do_not_depend_on_whether_a_verb_resolves() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        credential_refusals(&w).await;
    }
}

async fn vnd_h2_credential_refusals_do_not_depend_on_whether_a_verb_resolves_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    credential_refusals(&w).await;
}

// ---- H7: an execute denial is never "absent" ------------------------------------------------------

async fn execute_denied(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    w.must_deploy(&at, &format!("{c}own:act"), "kind=action&exec=owner", r#"function invoke(i){ return "secret"; }"#)
        .await;
    // Deployed without `exec=`: born private (ADR-0108), owner-only until opened.
    w.must_deploy(&at, &format!("{c}born:act"), "kind=action", r#"function invoke(i){ return "secret"; }"#).await;
    w.must_deploy(&at, &format!("{c}ownf:fn"), "kind=function&exec=owner", r#"function invoke(i){ return "secret"; }"#)
        .await;
    for (route, method) in
        [(format!("{c}own:act"), "POST"), (format!("{c}born:act"), "POST"), (format!("{c}ownf:fn"), "GET")]
    {
        let r = rq(w, method, &format!("/act/{route}"), Some(&bt), Some("text/plain"), &[], "").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "H7 bob {method} {route}: {}", r.text);
        assert_ne!(rc(&r), "verb-not-deployed", "H7 bob {route}: a denied execute is never 'absent'");
        assert!(!r.text.contains("secret"), "{}", r.text);
        let r = rq(w, method, &format!("/act/{route}"), None, Some("text/plain"), &[], "").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "H7 anonymous {method} {route}: {}", r.text);
        assert_ne!(rc(&r), "verb-not-deployed", "H7 anonymous {route}");
        let r = rq(w, method, &format!("/act/{route}"), Some(&at), Some("text/plain"), &[], "").await;
        assert_eq!(r.status, StatusCode::OK, "control: the owner runs it: {}", r.text);
    }
}

async fn vnd_h7_an_execute_denial_is_never_verb_not_deployed() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        execute_denied(&w).await;
    }
}

// ---- H9, H10: only the route the caller named ----------------------------------------------------

async fn forged_and_passed_up(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    // H9 control: a verb that ran and failed `not-found` answers `not-found`.
    w.must_deploy(&at, &format!("{c}nf:run"), "kind=action&exec=public", &js_throw("not-found", "NFMSG")).await;
    let r = post(w, Some(&bt), &format!("{c}nf:run"), "").await;
    not_found(&r, "H9 a verb's own not-found");
    assert!(r.text.contains("NFMSG"), "H9: the verb's message is kept: {}", r.text);

    // H10: a script that builds the tag for `verb-not-deployed` is answered `not-found` at its own
    // frame, message kept. It cannot make its caller believe the route it invoked is empty.
    w.must_deploy(&at, &format!("{c}fg:run"), "kind=action&exec=public", &js_throw("verb-not-deployed", "FORGEDMSG"))
        .await;
    let r = post(w, Some(&bt), &format!("{c}fg:run"), "").await;
    not_found(&r, "H10 a forged tag from JavaScript");
    assert!(r.text.contains("FORGEDMSG"), "H10: the message is kept: {}", r.text);
    // The same through a function (GET).
    w.must_deploy(
        &at,
        &format!("{c}fgf:run"),
        "kind=function&exec=public",
        &js_throw("verb-not-deployed", "FORGEDMSG"),
    )
    .await;
    not_found(&get(w, Some(&bt), &format!("{c}fgf:run")).await, "H10 a forged tag from a JavaScript function");

    // H10: a verb that composes an absent declared target and lets the error propagate. The caller of
    // THIS verb named a route that resolved, so it hears `not-found` (control today: the absent target
    // answers `not-found` already; it must stay so once the callee's code changes).
    w.must_deploy(
        &at,
        &format!("{c}pass:run"),
        &format!("kind=action&exec=public&calls={c}nothere:audit"),
        &format!(r#"function invoke(i){{ return compose("{c}nothere:audit", "p"); }}"#),
    )
    .await;
    let r = post(w, Some(&bt), &format!("{c}pass:run"), "").await;
    not_found(&r, "H10 a pass-up of an absent target");
    assert_ne!(rc(&r), "verb-not-deployed");
}

async fn vnd_h10_a_verb_that_ran_never_passes_the_code_to_its_caller() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        forged_and_passed_up(&w).await;
    }
}

async fn vnd_h10_a_verb_that_ran_never_passes_the_code_to_its_caller_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    forged_and_passed_up(&w).await;
}

// ---- H11: the async path carries the code ---------------------------------------------------------

async fn async_absent(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    w.must_deploy(&at, &format!("{c}:ping"), "kind=action&exec=public", r#"function invoke(i){ return "pong"; }"#)
        .await;
    let r =
        rq(w, "POST", &format!("/act/{c}:nosuch"), Some(&bt), Some("text/plain"), &[("prefer", "respond-async")], "")
            .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "H11: 202 before resolution: {}", r.text);
    let id = r.json["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix");
    assert_eq!(
        r.json,
        json!({"name": format!("operations/{id}"), "done": false}),
        "H11: the 202 body is the operation resource"
    );
    assert_eq!(
        r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/operations/{id}").as_str()),
        "H11: Location names the same id"
    );
    let loc = format!("/operations/{id}");
    let mut op = Value::Null;
    for _ in 0..200 {
        let p = get(w, Some(&bt), loc.trim_start_matches("/act/")).await;
        let p = if p.status == StatusCode::OK { p } else { rq(w, "GET", &loc, Some(&bt), None, &[], "").await };
        assert_eq!(p.status, StatusCode::OK, "poll {loc}: {}", p.text);
        if p.json["done"] == true {
            op = p.json.clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(op["done"], true, "the operation settled: {op}");
    assert_eq!(op["error"]["status"], 404, "H11: {op}");
    assert_eq!(op["error"]["restact_code"], "verb-not-deployed", "H11: the operation's error carries the code: {op}");
}

async fn vnd_h11_an_async_invocation_of_an_absent_route_carries_the_code() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        async_absent(&w).await;
    }
}

async fn vnd_h11_an_async_invocation_of_an_absent_route_carries_the_code_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    async_absent(&w).await;
}

// ---- D4: no existence oracle ----------------------------------------------------------------------

async fn no_oracle(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    let (private, never) = (format!("{c}priv"), format!("{c}never"));
    // alice's object is owner-only: bob can neither read nor write it.
    let put = w
        .req(
            "PUT",
            &format!("/act/{private}"),
            Some(&at),
            Some(json!({"k": "topsecret", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}})),
        )
        .await;
    assert_eq!(put.status, StatusCode::CREATED, "setup: {}", put.text);
    let read = get(w, Some(&bt), &private).await;
    assert_eq!(read.status, StatusCode::NOT_FOUND, "control: bob cannot read alice's private object");

    let norm = |r: &Resp, o: &str| -> (StatusCode, String, String, String) {
        (
            r.status,
            rc(r),
            r.json["detail"].as_str().unwrap_or("").replace(o, "<O>"),
            r.json["restact_verb"].as_str().unwrap_or("").to_string(),
        )
    };
    for (method, tail) in [("POST", "/x:nosuch"), ("GET", "/x:nosuch"), ("POST", ":nosuch"), ("GET", ":nosuch")] {
        let a = rq(w, method, &format!("/act/{private}{tail}"), Some(&bt), Some("text/plain"), &[], "").await;
        let b = rq(w, method, &format!("/act/{never}{tail}"), Some(&bt), Some("text/plain"), &[], "").await;
        assert_eq!(
            norm(&a, &private),
            norm(&b, &never),
            "D4 {method} {tail}: an unreadable object and a never-stored path answer alike: {} / {}",
            a.text,
            b.text
        );
        assert_eq!(rc(&a), "verb-not-deployed", "D4 {method} {tail}: {}", a.text);
        assert!(!a.text.contains("topsecret"), "{}", a.text);
    }
    // The object's own address with a verb: the same.
    let a = post(w, Some(&bt), &format!("{private}:nosuch"), "").await;
    let b = post(w, Some(&bt), &format!("{never}:nosuch"), "").await;
    assert_eq!(norm(&a, &private), norm(&b, &never), "D4: {} / {}", a.text, b.text);
    vnd(&a, "D4 bob at alice's private object");
}

async fn vnd_d4_the_answer_does_not_depend_on_the_object_or_who_may_read_it() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        no_oracle(&w).await;
    }
}

// =========================================================================
// C1 to C10: what a composing verb sees
// =========================================================================

/// The whole JavaScript composition matrix against one world.
async fn composition(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    let go = format!("{c}hall:go");
    w.must_deploy(&at, &go, "kind=action&exec=public&calls=*:accept", &js_composer()).await;
    let report = |tok: String, target: String| {
        let go = go.clone();
        async move { post(w, Some(&tok), &go, &target).await }
    };
    let ok = |r: &Resp, want: &str, what: &str| {
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
        assert_eq!(r.text, want, "{what}");
    };

    // C5: the declared target resolves to no definition. The calling verb gets the new code and the
    // fixed host sentence.
    let r = report(bt.clone(), format!("{c}none:accept")).await;
    ok(&r, "caught:verb-not-deployed:sub-verb not deployed", "C5 an absent target");

    // The veto on an ancestor guards its descendants (`ws/7:accept` finds `ws:accept`): a veto that
    // returns normally accepts. Control: passes today.
    w.must_deploy(&at, &format!("{c}ws:accept"), "kind=action&exec=public", r#"function invoke(i){ return "yes"; }"#)
        .await;
    ok(&report(bt.clone(), format!("{c}ws/7:accept")).await, "ok:yes", "an ancestor's veto resolves for a descendant");

    // C9 control: a deployed veto that refuses `not-found` reads as `not-found`, not as absent.
    w.must_deploy(&at, &format!("{c}nf:accept"), "kind=action&exec=public", &js_throw("not-found", "VETO-NF")).await;
    ok(&report(bt.clone(), format!("{c}nf:accept")).await, "caught:not-found:VETO-NF", "C9 a veto's own not-found");

    // C10: a veto that composes a missing target of its own and lets the error propagate. The composer
    // named `pu:accept`, which resolved and ran, so it must read the pass-up as a refusal. This is the
    // bug: before the change both looked absent.
    w.must_deploy(
        &at,
        &format!("{c}pu:accept"),
        &format!("kind=action&exec=public&calls={c}pu:audit"),
        &format!(r#"function invoke(i){{ return compose("{c}pu:audit", "p"); }}"#),
    )
    .await;
    let r = report(bt.clone(), format!("{c}pu:accept")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(
        r.text.starts_with("caught:not-found:"),
        "C10 a pass-up of the veto's own absent call reads as a refusal: {}",
        r.text
    );

    // C10: a veto that forges the code. It is rewritten at its own frame, message kept.
    w.must_deploy(
        &at,
        &format!("{c}fg:accept"),
        "kind=action&exec=public",
        &js_throw("verb-not-deployed", "FORGED-AT-VETO"),
    )
    .await;
    ok(
        &report(bt.clone(), format!("{c}fg:accept")).await,
        "caught:not-found:FORGED-AT-VETO",
        "C10 a forged code from a veto",
    );

    // C10 at every frame, not only the root: the forger sits two frames below the composer.
    w.must_deploy(
        &at,
        &format!("{c}deep:accept"),
        &format!("kind=action&exec=public&calls={c}fg:accept"),
        &format!(r#"function invoke(i){{ return compose("{c}fg:accept", "p"); }}"#),
    )
    .await;
    let r = report(bt.clone(), format!("{c}deep:accept")).await;
    assert!(
        r.text.starts_with("caught:not-found:"),
        "C10 a forgery two frames down is rewritten at the frame that returned it: {}",
        r.text
    );

    // A veto that catches the absence of its own optional call and carries on is not rewritten: the
    // code it SAW is real. Control for the rewrite not eating a caught error.
    w.must_deploy(
        &at,
        &format!("{c}opt:accept"),
        &format!("kind=action&exec=public&calls={c}opt:audit"),
        &format!(
            r#"{HC} function invoke(i){{ try {{ compose("{c}opt:audit", "p"); }} catch(e) {{ if (hostCode(e) !== "verb-not-deployed") throw e; return "no-audit"; }} return "audited"; }}"#
        ),
    )
    .await;
    ok(
        &report(bt.clone(), format!("{c}opt:accept")).await,
        "ok:no-audit",
        "a veto that sees its own optional call absent",
    );

    // C4: an unaddressable target is `not-found`, never "absent". A composer that builds `<id>:accept`
    // from an attacker's id must be made to refuse, not to skip the guard.
    for bad in ["/@host", "x/@y", "x/./y"] {
        let r = report(bt.clone(), format!("{c}{bad}:accept")).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert!(r.text.starts_with("caught:not-found:"), "C4 {bad}: an unaddressable target is not-found: {}", r.text);
    }
    // PIN: `..` in a composed target is `not-found` too (the ADR lists `..` at C4). The data plane
    // answers 400 invalid-input for it (#750), but a composed call has no HTTP status; what matters is
    // that it is not the new code.
    let r = report(bt.clone(), format!("{c}x/../y:accept")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.text.starts_with("caught:not-found:"), "C4 a dot segment is not-found, never 'absent': {}", r.text);

    // C2 control: a target outside the declared pattern.
    let r = report(bt.clone(), format!("{c}ws:other")).await;
    assert!(r.text.starts_with("caught:not-declared:"), "C2 control: {}", r.text);

    // C7 control: the callee's execute policy denies the frame's principal. Never "absent".
    w.must_deploy(&at, &format!("{c}sec:accept"), "kind=action&exec=owner", r#"function invoke(i){ return "yes"; }"#)
        .await;
    let r = report(bt.clone(), format!("{c}sec:accept")).await;
    // Bob is authenticated, so the denial is `forbidden` exactly.
    assert!(r.text.starts_with("caught:forbidden:"), "C7 an execute-denied veto is a refusal, not absence: {}", r.text);
    ok(&report(at.clone(), format!("{c}sec:accept")).await, "ok:yes", "C7 control: the owner's frame may run it");

    // C5 before C6: a FUNCTION composer's absent declared target is absent, not a side-effect refusal;
    // a deployed ACTION is the side-effect refusal (C6 control, passes today).
    let fsrc = |target: &str| {
        format!(
            r#"{HC} function invoke(i){{ try {{ return "ok:" + compose("{target}", "p"); }} catch(e) {{ return "caught:" + hostCode(e); }} }}"#
        )
    };
    w.must_deploy(
        &at,
        &format!("{c}fc:f"),
        &format!("kind=function&exec=public&calls={c}fc:absentact"),
        &fsrc(&format!("{c}fc:absentact")),
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{c}fc2:f"),
        &format!("kind=function&exec=public&calls={c}act:run"),
        &fsrc(&format!("{c}act:run")),
    )
    .await;
    // The action is deployed after the function: deploy refuses a function that declares a call to a deployed action.
    w.must_deploy(&at, &format!("{c}act:run"), "kind=action&exec=public", r#"function invoke(i){ return "ran"; }"#)
        .await;
    let r = get(w, Some(&bt), &format!("{c}fc2:f")).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "caught:forbidden-side-effect"),
        "C6 control: a function calling a deployed action"
    );
    let r = get(w, Some(&bt), &format!("{c}fc:f")).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "caught:verb-not-deployed"),
        "C5 before C6: a function composer's absent target"
    );
}

async fn vnd_c_composition_from_javascript() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        composition(&w).await;
    }
}

async fn vnd_c_composition_from_javascript_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    composition(&w).await;
}

/// The same code in Python: absent, a pass-up and a forgery.
async fn vnd_c_composition_from_python() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        let Some(py) = py_runner_path() else { return };
        crate::bootstrap::bootstrap_py_runner(&w.st, &py);
        let (_alice, at, _bob, bt) = pair();
        let c = t();
        let go = format!("{c}pyhall:go");
        must_deploy_py(&w, &at, &go, "kind=action&exec=public&calls=*:accept", PY_COMPOSER).await;
        let ok = |r: &Resp, want: &str, what: &str| {
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
            assert_eq!(r.text, want, "{what}");
        };

        ok(
            &post(&w, Some(&bt), &go, &format!("{c}none:accept")).await,
            "caught:verb-not-deployed:sub-verb not deployed",
            "C5 from Python",
        );

        // Control: an accepting veto, and a refusal of its own that reads as a refusal.
        must_deploy_py(
            &w,
            &at,
            &format!("{c}ws:accept"),
            "kind=action&exec=public",
            "def invoke(i):\n    return 'yes'\n",
        )
        .await;
        ok(&post(&w, Some(&bt), &go, &format!("{c}ws/7:accept")).await, "ok:yes", "an ancestor's veto");
        let forge = |code: &str, msg: &str| {
            format!("def invoke(i):\n    raise RuntimeError(\"\\u0001restact-host-error\\u0001{code}\\u0001{msg}\")\n")
        };
        must_deploy_py(&w, &at, &format!("{c}nf:accept"), "kind=action&exec=public", &forge("not-found", "VETO-NF"))
            .await;
        ok(&post(&w, Some(&bt), &go, &format!("{c}nf:accept")).await, "caught:not-found:VETO-NF", "C9 from Python");

        // C10: a forgery, and a pass-up of the veto's own absent call.
        must_deploy_py(
            &w,
            &at,
            &format!("{c}fg:accept"),
            "kind=action&exec=public",
            &forge("verb-not-deployed", "FORGED-PY"),
        )
        .await;
        ok(
            &post(&w, Some(&bt), &go, &format!("{c}fg:accept")).await,
            "caught:not-found:FORGED-PY",
            "C10 a Python forgery",
        );
        must_deploy_py(
            &w,
            &at,
            &format!("{c}pu:accept"),
            &format!("kind=action&exec=public&calls={c}pu:audit"),
            &format!("def invoke(i):\n    return compose(\"{c}pu:audit\", \"p\")\n"),
        )
        .await;
        let r = post(&w, Some(&bt), &go, &format!("{c}pu:accept")).await;
        assert!(
            r.text.starts_with("caught:not-found:"),
            "C10 a Python veto passing up its own absent call: {}",
            r.text
        );

        // C4 from Python.
        let r = post(&w, Some(&bt), &go, &format!("{c}x/@y:accept")).await;
        assert!(r.text.starts_with("caught:not-found:"), "C4 from Python: {}", r.text);

        // A forged tag from Python at the HTTP edge (H10).
        let r = post(&w, Some(&bt), &format!("{c}fg:accept"), "").await;
        not_found(&r, "H10 a forged tag from Python");
        assert!(r.text.contains("FORGED-PY"), "the message is kept: {}", r.text);
    }
}

// =========================================================================
// A guest code outside the token grammar (an SOH-suffixed forgery of a reserved code)
// =========================================================================

fn probe_bytes() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm");
    match std::fs::read(p) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(
                crate::tests::require_artifact::Artifact::Demo,
                "obj_remove_probe.wasm",
            );
            None
        }
    }
}

/// The Wasm probe raises `verb-not-deployed\u{1}x`; a JS and a Python composer must read the
/// replaced code, never `verb-not-deployed`, and the HTTP root must answer the replaced code.
async fn soh_forgery(w: &W, py: bool) {
    let Some(wasm) = probe_bytes() else { return };
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    let probe = format!("{c}soh:audit");
    let r = w
        .raw(
            "POST",
            &format!("/act/modules?verb={probe}&kind=action&exec=public&object=allow&wall_ms=30000"),
            &at,
            "application/wasm",
            wasm,
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy probe: {}", r.text);
    let go = format!("{c}soh:go");
    let script = "raise verb-not-deployed\u{1}x SOHMSG";
    if py {
        let src = format!("def host_code(e):\n    m = str(e)\n    return m.split(\"\\u0001\")[2] if m.startswith(\"\\u0001restact-host-error\\u0001\") else None\n\ndef invoke(i):\n    try:\n        return \"ok:\" + str(compose(\"{probe}\", \"raise verb-not-deployed\\u0001x SOHMSG\"))\n    except Exception as e:\n        return \"caught:\" + str(host_code(e))\n");
        must_deploy_py(w, &at, &go, &format!("kind=action&exec=public&calls={probe}"), &src).await;
    } else {
        let src = format!(
            r#"{HC} function invoke(i){{ try {{ return "ok:" + compose("{probe}", "raise verb-not-deployed\u0001x SOHMSG"); }} catch(e) {{ return "caught:" + hostCode(e); }} }}"#
        );
        w.must_deploy(&at, &go, &format!("kind=action&exec=public&calls={probe}"), &src).await;
    }
    let r = post(w, Some(&bt), &go, "").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.text, "caught:invalid-input",
        "a composer must not read a deployed verb's forged code as absence: {}",
        r.text
    );
    // The HTTP root: the caller gets the replaced code, never the forged string.
    let r = post(w, Some(&bt), &probe, script).await;
    assert_eq!(rc(&r), "invalid-input", "{}", r.text);
    assert!(!r.text.contains('\u{1}') && !r.text.contains("\\u0001"), "{}", r.text);
}

async fn vnd_soh_suffixed_code_is_replaced_at_the_frame_from_javascript() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        soh_forgery(&w, false).await;
    }
}

async fn vnd_soh_suffixed_code_is_replaced_at_the_frame_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    soh_forgery(&w, false).await;
}

async fn vnd_soh_suffixed_code_is_replaced_at_the_frame_from_python() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        let Some(py) = py_runner_path() else { return };
        crate::bootstrap::bootstrap_py_runner(&w.st, &py);
        soh_forgery(&w, true).await;
    }
}

// =========================================================================
// A1, A5, A6: the accessor plane
// =========================================================================

async fn accessors(w: &W) {
    let (_alice, at, _bob, bt) = pair();
    let c = t();
    // A5: an explicit accessor route is an ordinary invocation.
    vnd(&get(w, Some(&bt), &format!("{c}pet/dog:get")).await, "A5 GET of an accessor that is not deployed");
    // A1: a bare path names no verb; it is the data plane and an absent object is `not-found` (control).
    let r = get(w, Some(&bt), &format!("{c}pet/dog")).await;
    not_found(&r, "A1 a bare path with no accessor");
    assert_ne!(r.json["detail"], "no verb deployed", "A1: the request named no verb: {}", r.text);

    // A6: an accessor that composes a child accessor and reads the absence. It runs through bare-path
    // dispatch (the accessor resolves), and reports what its own call saw.
    let kid = format!("{c}kid/1:get");
    w.must_deploy(
        &at,
        &enc(&format!("{c}acc/{{id}}:get")),
        &format!("kind=function&exec=public&calls={kid}"),
        &format!(r#"{HC} function invoke(i){{ try {{ return "ok:" + compose("{kid}", "p"); }} catch(e) {{ return "caught:" + hostCode(e); }} }}"#),
    )
    .await;
    w.obj(&at, &format!("{c}acc/1")).await;
    let r = get(w, Some(&at), &format!("{c}acc/1")).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "caught:verb-not-deployed"),
        "A6 an accessor's absent child accessor, via bare-path dispatch"
    );
    // The explicit route runs the same accessor: A5/A6 are one invocation path.
    let r = get(w, Some(&at), &format!("{c}acc/1:get")).await;
    assert_eq!(
        (r.status, r.text.as_str()),
        (StatusCode::OK, "caught:verb-not-deployed"),
        "A6 the explicit accessor route"
    );

    // A2 control: a resolving accessor that refuses `not-found` is `not-found`, not "absent".
    w.must_deploy(
        &at,
        &enc(&format!("{c}nfa/{{id}}:get")),
        "kind=function&exec=public",
        &js_throw("not-found", "ACC-NF"),
    )
    .await;
    w.obj(&at, &format!("{c}nfa/1")).await;
    let r = get(w, Some(&bt), &format!("{c}nfa/1")).await;
    not_found(&r, "A2 an accessor's own not-found");

    // A2 + H10: a resolving accessor that forges the code answers `not-found`, on the bare path too.
    w.must_deploy(
        &at,
        &enc(&format!("{c}fga/{{id}}:get")),
        "kind=function&exec=public",
        &js_throw("verb-not-deployed", "ACC-FORGED"),
    )
    .await;
    w.obj(&at, &format!("{c}fga/1")).await;
    let r = get(w, Some(&bt), &format!("{c}fga/1")).await;
    not_found(&r, "H10 a forged tag from a resolving accessor, bare path");
    let r = get(w, Some(&bt), &format!("{c}fga/1:get")).await;
    not_found(&r, "H10 a forged tag from a resolving accessor, explicit route");
}

async fn vnd_a_accessor_plane() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        accessors(&w).await;
    }
}

async fn vnd_a_accessor_plane_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    accessors(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn vnd_http_absent_auth_denial_and_async_in_process() {
    crate::tests::test_support::run_async_cases!(
        vnd_h4_an_absent_route_answers_verb_not_deployed_for_every_caller,
        vnd_h2_credential_refusals_do_not_depend_on_whether_a_verb_resolves,
        vnd_h7_an_execute_denial_is_never_verb_not_deployed,
        vnd_h10_a_verb_that_ran_never_passes_the_code_to_its_caller,
        vnd_h11_an_async_invocation_of_an_absent_route_carries_the_code,
        vnd_d4_the_answer_does_not_depend_on_the_object_or_who_may_read_it,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vnd_http_absent_auth_async_and_accessor_under_process_isolation() {
    crate::tests::test_support::run_async_cases!(
        vnd_h4_an_absent_route_answers_verb_not_deployed_under_process_isolation,
        vnd_h2_credential_refusals_do_not_depend_on_whether_a_verb_resolves_under_process_isolation,
        vnd_h10_a_verb_that_ran_never_passes_the_code_to_its_caller_under_process_isolation,
        vnd_h11_an_async_invocation_of_an_absent_route_carries_the_code_under_process_isolation,
        vnd_a_accessor_plane_under_process_isolation,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vnd_composition_and_soh_in_process() {
    crate::tests::test_support::run_async_cases!(
        vnd_c_composition_from_javascript,
        vnd_c_composition_from_python,
        vnd_soh_suffixed_code_is_replaced_at_the_frame_from_javascript,
        vnd_soh_suffixed_code_is_replaced_at_the_frame_from_python,
        vnd_a_accessor_plane,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vnd_composition_and_soh_under_process_isolation() {
    crate::tests::test_support::run_async_cases!(
        vnd_c_composition_from_javascript_under_process_isolation,
        vnd_soh_suffixed_code_is_replaced_at_the_frame_under_process_isolation,
    );
}
