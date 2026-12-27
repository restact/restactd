//! An upload must state `kind` (core, "Kind") and its source language (core, "Source language"), and a refused
//! `PUT` on a bare verb address says how a verb is created (core, "Other methods"). Run with
//! `cargo test -p restactd --lib upload_kind`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{BlobRead, Store};
use crate::tests::ancestry_guard_tests::{state, tag, Cfg};
use crate::tests::grants_tests::{backends, token};

struct Answer {
    status: StatusCode,
    allow: Option<String>,
    json: Value,
    bytes: Vec<u8>,
}

impl Answer {
    fn code(&self) -> &str {
        self.json["restact_code"].as_str().unwrap_or("")
    }
    fn detail(&self) -> &str {
        self.json["detail"].as_str().unwrap_or("")
    }
    fn shown(&self) -> String {
        let text: String = String::from_utf8_lossy(&self.bytes).chars().take(300).collect();
        format!("{} allow={:?} {text}", self.status, self.allow)
    }
}

async fn send(
    st: &Arc<AppState>,
    who: Option<&str>,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Answer {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let resp = crate::grants::test_router(st).oneshot(b.body(Body::from(body.to_vec())).expect("request")).await;
    let resp = resp.expect("response");
    let status = resp.status();
    let allow = resp.headers().get(header::ALLOW).and_then(|v| v.to_str().ok()).map(String::from);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec();
    Answer { status, allow, json: serde_json::from_slice(&bytes).unwrap_or(Value::Null), bytes }
}

const WASM: &str = "application/wasm";

/// A component no other upload shares, so its blob can be looked up.
fn component(mark: &str) -> Vec<u8> {
    let mut bytes = crate::tests::link_at_deploy_tests::verb_component("");
    let name = mark.as_bytes();
    assert!(name.len() < 120, "one-byte LEB lengths");
    // A custom section: id 0, size, name length, name.
    bytes.extend_from_slice(&[0, name.len() as u8 + 1, name.len() as u8]);
    bytes.extend_from_slice(name);
    bytes
}

struct Form {
    label: &'static str,
    media: &'static str,
    body: fn(&str) -> Vec<u8>,
}

fn upload_uri(form: &Form, query: &str) -> String {
    let lang = if form.media == WASM { String::new() } else { format!("&lang={}", form.media) };
    format!("/act/modules?{query}{lang}&wall_ms=30000")
}

async fn upload(st: &Arc<AppState>, form: &Form, query: &str, body: &[u8]) -> Answer {
    send(st, Some("alice"), "POST", &upload_uri(form, query), &[("content-type", form.media)], body).await
}

/// A state with every runner that is built, and the upload forms it takes.
fn host(store: Arc<dyn Store>) -> (Arc<AppState>, Vec<Form>) {
    let js = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let js = js.exists().then_some(js);
    if js.is_none() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner");
    }
    let st = state(store, Cfg::INHERIT, js.as_deref().and_then(|p| p.to_str()));
    let mut forms = vec![Form { label: "wasm", media: WASM, body: component }];
    if js.is_some() {
        forms.push(Form {
            label: "javascript",
            media: "text/javascript",
            body: |m| format!("function invoke(i){{ return 1; }} // {m}").into_bytes(),
        });
    }
    if let Some(py) = crate::tests::http_verb_py_tests::py_runner() {
        crate::bootstrap::bootstrap_py_runner(&st, &py);
        forms.push(Form {
            label: "python",
            media: "text/x-python",
            body: |m| format!("def invoke(i):\n    return 1  # {m}\n").into_bytes(),
        });
    }
    (st, forms)
}

fn record(store: &dyn Store, route: &str) -> Option<Value> {
    let records = store.deployments().expect("records");
    records.into_iter().find(|r| r.route == route).map(|r| serde_json::to_value(r).expect("json"))
}

fn blob_stored(store: &dyn Store, bytes: &[u8]) -> bool {
    let sha: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    !matches!(store.get_blob_bounded(&sha, u64::MAX).expect("blob read"), BlobRead::Missing)
}

/// What the refusal of an omitted `kind` gets wrong, if anything.
fn kind_refusal_faults(a: &Answer) -> Vec<String> {
    let mut out = Vec::new();
    if a.status != StatusCode::BAD_REQUEST || a.code() != "invalid-input" {
        out.push(format!("want 400 invalid-input, got {}", a.shown()));
        return out;
    }
    for word in ["kind", "'function'", "'action'"] {
        if !a.detail().contains(word) {
            out.push(format!("detail lacks {word:?}: {:?}", a.detail()));
        }
    }
    if a.json.get("errors") != Some(&json!([{ "source": { "parameter": "kind" } }])) {
        out.push(format!("errors {:?}", a.json.get("errors")));
    }
    out
}

#[tokio::test]
async fn upload_kind_missing_is_refused_for_a_new_verb_and_stores_nothing() {
    let mut failed = Vec::new();
    for b in backends() {
        let (st, forms) = host(b.store.clone());
        for form in &forms {
            let at = format!("[{}] {}", b.name, form.label);
            let object = tag();
            let route = format!("{object}:v");
            let body = (form.body)(&object);
            let a = upload(&st, form, &format!("verb={route}"), &body).await;
            let mut faults = kind_refusal_faults(&a);
            if st.exec.verb_info(&route).is_some() {
                faults.push("the verb is registered".into());
            }
            if record(b.store.as_ref(), &route).is_some() {
                faults.push("a record is stored".into());
            }
            if blob_stored(b.store.as_ref(), &body) {
                faults.push("the code blob is stored".into());
            }
            failed.extend(faults.into_iter().map(|f| format!("{at}: {f}")));

            // Control: the same bytes deploy once `kind` is stated, and the blob lookup sees them.
            let ok = upload(&st, form, &format!("verb={route}&kind=action"), &body).await;
            assert_eq!(ok.status, StatusCode::CREATED, "{at}: control: {}", ok.shown());
            assert!(blob_stored(b.store.as_ref(), &body), "{at}: control: the blob probe finds a deployed verb's code");
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn upload_kind_missing_on_a_replacement_leaves_the_verb_as_it_was() {
    let mut failed = Vec::new();
    for b in backends() {
        let (st, forms) = host(b.store.clone());
        for form in &forms {
            for kind in ["function", "action"] {
                let at = format!("[{}] {} over a stored {kind}", b.name, form.label);
                let object = tag();
                let route = format!("{object}:v");
                let (old, new) = ((form.body)(&format!("old-{object}")), (form.body)(&format!("new-{object}")));
                let first = upload(&st, form, &format!("verb={route}&kind={kind}"), &old).await;
                assert_eq!(first.status, StatusCode::CREATED, "{at}: setup: {}", first.shown());
                let read = |property: &str| format!("/act/{route}/{property}");
                let before_record = record(b.store.as_ref(), &route).expect("stored");
                let before_code = send(&st, Some("alice"), "GET", &read("code"), &[], b"").await;
                let before_history = send(&st, Some("alice"), "GET", &read("history"), &[], b"").await;
                assert_eq!(before_code.status, StatusCode::OK, "{at}: setup: {}", before_code.shown());
                assert_eq!(before_history.status, StatusCode::OK, "{at}: setup: {}", before_history.shown());

                let a = upload(&st, form, &format!("verb={route}"), &new).await;
                let mut faults = kind_refusal_faults(&a);
                if record(b.store.as_ref(), &route).as_ref() != Some(&before_record) {
                    faults.push("the record changed".into());
                }
                if st.exec.verb_info(&route).expect("still deployed").kind.as_str() != kind {
                    faults.push("the kind changed".into());
                }
                if send(&st, Some("alice"), "GET", &read("code"), &[], b"").await.bytes != before_code.bytes {
                    faults.push("the code changed".into());
                }
                if send(&st, Some("alice"), "GET", &read("history"), &[], b"").await.bytes != before_history.bytes {
                    faults.push("the history changed".into());
                }
                if blob_stored(b.store.as_ref(), &new) {
                    faults.push("the refused code blob is stored".into());
                }
                failed.extend(faults.into_iter().map(|f| format!("{at}: {f}")));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Who answers when a request has another fault besides its `kind`.
#[derive(Clone, Copy)]
enum First {
    Kind,
    Other(u16, &'static str),
}

#[derive(Clone, Copy)]
enum Payload {
    Component,
    Junk,
    Big,
}

struct Row {
    label: &'static str,
    who: Option<&'static str>,
    /// `%R%` is the row's own object path, `%HELD%` a verb alice has deployed.
    query: String,
    header: Option<(&'static str, &'static str)>,
    body: Payload,
    first: First,
}

fn row(label: &'static str, query: impl Into<String>, first: First) -> Row {
    Row { label, who: Some("alice"), query: query.into(), header: None, body: Payload::Component, first }
}

fn rows() -> Vec<Row> {
    use First::{Kind, Other};
    let calls: Vec<String> = (0..257).map(|i| format!("c{i}:x")).collect();
    let long = "p".repeat(260);
    vec![
        Row { who: None, ..row("anonymous", "verb=%R%:v", Other(401, "unauthorized")) },
        row("unknown parameter", "verb=%R%:v&bogus=1", Other(400, "invalid-input")),
        row("parameter not UTF-8", "verb=%R%:v&description=%FF", Other(400, "invalid-input")),
        row("U+0000", "verb=%R%:v&description=%00", Other(400, "invalid-input")),
        row("unreadable number", "verb=%R%:v&fuel=abc", Other(400, "invalid-input")),
        row("route not canonical", "verb=%R%//a:v", Other(400, "invalid-input")),
        row("route over the cap", format!("verb=%R%:{}", "v".repeat(80)), Other(400, "invalid-input")),
        row("too many calls", format!("verb=%R%:v&calls={}", calls.join(",")), Other(400, "invalid-input")),
        row("produces too long", format!("verb=%R%:v&produces=text/{long}"), Other(400, "invalid-input")),
        row("limit overflow", "verb=%R%:v&mem_mb=20000000000000000", Other(400, "invalid-input")),
        Row { body: Payload::Big, ..row("body too large", "verb=%R%:v", Other(413, "payload-too-large")) },
        row("bad exec", "verb=%R%:v&exec=everyone", Kind),
        row("bad grant", "verb=%R%:v&compose=maybe", Kind),
        row("bad produces", "verb=%R%:v&produces=text/html,image/png", Kind),
        row("bad runs_as", "verb=%R%:v&runs_as=nobody", Kind),
        row("bad invoker", "verb=%R%:v&invoker=2", Kind),
        row("root scope", "verb=:%R%", Kind),
        Row { body: Payload::Junk, ..row("not a component", "verb=%R%:v", Kind) },
        Row { who: Some("bob"), ..row("not the writer of the verb", "verb=%HELD%", Kind) },
        Row { header: Some(("if-none-match", "*")), ..row("create-only on a verb", "verb=%HELD%", Kind) },
        Row { header: Some(("if-match", "\"a\"")), ..row("If-Match", "verb=%R%:v", Kind) },
    ]
}

/// An omitted `kind` is refused at the same point as a misspelt one: every other check answers ahead of both
/// or behind both.
#[tokio::test]
async fn upload_kind_missing_is_checked_where_a_misspelt_kind_is() {
    let mut failed = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.max_route_bytes = 64;
        let st = Arc::new(st);
        let held = format!("{}:v", tag());
        let uri = format!("/act/modules?verb={held}&kind=action");
        let a = send(&st, Some("alice"), "POST", &uri, &[("content-type", WASM)], &component("held")).await;
        assert_eq!(a.status, StatusCode::CREATED, "[{}] setup: {}", b.name, a.shown());

        for r in rows() {
            let at = format!("[{}] {}", b.name, r.label);
            let object = tag();
            let query = r.query.replace("%R%", &object).replace("%HELD%", &held);
            let body = match r.body {
                Payload::Component => component(&object),
                Payload::Junk => b"not a component".to_vec(),
                Payload::Big => vec![0; crate::MAX_MODULE_BYTES + 1],
            };
            let mut headers = vec![("content-type", WASM)];
            headers.extend(r.header);
            let uri = format!("/act/modules?{query}");
            let misspelt = send(&st, r.who, "POST", &format!("{uri}&kind=functoin"), &headers, &body).await;
            let missing = send(&st, r.who, "POST", &uri, &headers, &body).await;
            // Control: the order pinned here is the one the misspelt kind has.
            match r.first {
                First::Kind => assert!(
                    misspelt.status == StatusCode::BAD_REQUEST && misspelt.detail().contains("functoin"),
                    "{at}: control: the kind is refused first: {}",
                    misspelt.shown()
                ),
                First::Other(status, code) => assert_eq!(
                    (misspelt.status.as_u16(), misspelt.code()),
                    (status, code),
                    "{at}: control: {}",
                    misspelt.shown()
                ),
            }
            match r.first {
                First::Kind => {
                    failed.extend(kind_refusal_faults(&missing).into_iter().map(|f| format!("{at}: {f}")));
                }
                First::Other(..) => {
                    let norm = |a: &Answer| {
                        (
                            a.status,
                            a.code().to_string(),
                            a.detail().replace(&object, "R"),
                            a.json.get("errors").cloned(),
                        )
                    };
                    // The route-length detail counts the request's own bytes, the same in both.
                    if norm(&missing) != norm(&misspelt) {
                        failed.push(format!("{at}: {} differs from {}", missing.shown(), misspelt.shown()));
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A host with alice's function `<object>:fn` and action `<object>:act`, both owner-only.
async fn two_verbs(st: &Arc<AppState>) -> (String, String) {
    let object = tag();
    let (function, action) = (format!("{object}:fn"), format!("{object}:act"));
    for (route, kind) in [(&function, "function"), (&action, "action")] {
        let uri = format!("/act/modules?verb={route}&kind={kind}");
        let a = send(st, Some("alice"), "POST", &uri, &[("content-type", WASM)], &component(kind)).await;
        assert_eq!(a.status, StatusCode::CREATED, "setup: {}", a.shown());
    }
    (function, action)
}

async fn bare(st: &Arc<AppState>, who: Option<&str>, method: &str, route: &str) -> Answer {
    send(st, who, method, &format!("/act/{route}"), &[("content-type", WASM)], b"x").await
}

/// The statuses and `Allow` of the bare address: a control for the detail tests below.
#[tokio::test]
async fn upload_kind_bare_address_statuses() {
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (function, action) = two_verbs(&st).await;
        let absent = format!("{}:new", tag());
        for method in ["PUT", "PATCH", "DELETE"] {
            let at = format!("[{}] {method}", b.name);
            let a = bare(&st, Some("alice"), method, &absent).await;
            assert_eq!((a.status, a.code()), (StatusCode::NOT_FOUND, "not-found"), "{at}: {}", a.shown());
            assert_eq!(a.allow, None, "{at}: {}", a.shown());
            for (route, allow) in [(&function, "GET, HEAD, OPTIONS"), (&action, "POST, OPTIONS")] {
                let a = bare(&st, Some("alice"), method, route).await;
                assert_eq!(
                    (a.status, a.code()),
                    (StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed"),
                    "{at}: {}",
                    a.shown()
                );
                assert_eq!(a.allow.as_deref(), Some(allow), "{at}: {}", a.shown());
            }
        }
    }
}

#[tokio::test]
async fn upload_kind_refused_put_on_a_bare_address_says_how_to_create_a_verb() {
    let mut failed = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (function, action) = two_verbs(&st).await;
        let absent = format!("{}:new", tag());
        let mut selected = Vec::new();
        for (label, route) in [("new name", &absent), ("function", &function), ("action", &action)] {
            let a = bare(&st, Some("alice"), "PUT", route).await;
            for words in ["POST /act/modules", "/code"] {
                if !a.detail().contains(words) {
                    failed.push(format!("[{}] {label}: detail lacks {words:?}: {}", b.name, a.shown()));
                }
            }
            if route != &absent {
                selected.push(a.detail().replace(route.as_str(), "R"));
            }
        }
        if selected[0] != selected[1] {
            failed.push(format!("[{}] the detail differs by the verb selected: {selected:?}", b.name));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A caller who may not see a verb learns no more about it from these refusals than the owner is told, or is
/// answered as for an absent one.
#[tokio::test]
async fn upload_kind_bare_address_refusals_add_nothing_about_a_hidden_verb() {
    let mut failed = Vec::new();
    for b in backends() {
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let (function, action) = two_verbs(&st).await;
        for route in [&function, &action] {
            let meta = bare(&st, Some("bob"), "GET", &format!("{route}/meta")).await;
            assert!(meta.status.is_client_error(), "[{}] control: hidden from bob: {}", b.name, meta.shown());
            let absent = format!("{}:new", tag());
            for who in [Some("bob"), None] {
                for method in ["PUT", "PATCH", "DELETE"] {
                    let seen = |a: &Answer, r: &str| {
                        (a.status, a.allow.clone(), a.code().to_string(), a.detail().replace(r, "R"))
                    };
                    let owner = seen(&bare(&st, Some("alice"), method, route).await, route);
                    let none = seen(&bare(&st, who, method, &absent).await, &absent);
                    let got = seen(&bare(&st, who, method, route).await, route);
                    if got != owner && got != none {
                        failed
                            .push(format!("[{}] {who:?} {method}: {got:?}, owner {owner:?}, absent {none:?}", b.name));
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

const NO_HEADERS: &[(&str, &str)] = &[];

/// What the refusal of an upload in no supported language gets wrong, if anything.
fn language_refusal_faults(st: &Arc<AppState>, store: &dyn Store, route: &str, body: &[u8], a: &Answer) -> Vec<String> {
    let mut out = Vec::new();
    if a.status != StatusCode::UNSUPPORTED_MEDIA_TYPE || a.code() != "unsupported-language" {
        out.push(format!("want 415 unsupported-language, got {}", a.shown()));
    }
    if st.exec.verb_info(route).is_some() || record(store, route).is_some() {
        out.push("the verb is deployed".into());
    }
    if blob_stored(store, body) {
        out.push("the code blob is stored".into());
    }
    out
}

#[tokio::test]
async fn upload_kind_language_comes_from_the_content_type_when_lang_is_absent() {
    let mut failed = Vec::new();
    for b in backends() {
        let (st, forms) = host(b.store.clone());
        for form in &forms {
            for sent in [
                form.media.to_string(),
                format!("{}; charset=utf-8", form.media),
                format!("{} ;charset=utf-8", form.media),
                form.media.to_uppercase(),
            ] {
                let at = format!("[{}] {sent}", b.name);
                let route = format!("{}:v", tag());
                let body = (form.body)(&route);
                let uri = format!("/act/modules?verb={route}&kind=action&wall_ms=30000");
                let a = send(&st, Some("alice"), "POST", &uri, &[("content-type", &sent)], &body).await;
                if a.status != StatusCode::CREATED {
                    failed.push(format!("{at}: {}", a.shown()));
                    continue;
                }
                let code = [("accept", form.media)];
                let code = send(&st, Some("alice"), "GET", &format!("/act/{route}/code"), &code, b"").await;
                if code.bytes != body {
                    failed.push(format!("{at}: the stored code is not the upload: {}", code.shown()));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn upload_kind_language_named_by_neither_is_refused_and_stores_nothing() {
    let mut failed = Vec::new();
    for b in backends() {
        let (st, forms) = host(b.store.clone());
        for form in &forms {
            for (label, headers) in [
                ("no Content-Type", NO_HEADERS),
                ("an empty Content-Type", &[("content-type", "")]),
                ("a Content-Type of parameters only", &[("content-type", "; charset=utf-8")]),
            ] {
                let at = format!("[{}] {} with {label}", b.name, form.label);
                let route = format!("{}:v", tag());
                let body = (form.body)(&route);
                let uri = format!("/act/modules?verb={route}&kind=action&wall_ms=30000");
                let a = send(&st, Some("alice"), "POST", &uri, headers, &body).await;
                let mut faults = language_refusal_faults(&st, b.store.as_ref(), &route, &body, &a);
                for word in ["Content-Type", "lang"] {
                    if !a.detail().contains(word) {
                        faults.push(format!("detail lacks {word:?}: {:?}", a.detail()));
                    }
                }
                failed.extend(faults.into_iter().map(|f| format!("{at}: {f}")));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The error names `lang` only when the request sent it.
#[tokio::test]
async fn upload_kind_language_the_host_does_not_run_is_refused() {
    let mut failed = Vec::new();
    for b in backends() {
        let (st, _) = host(b.store.clone());
        for (query, sent, names_lang) in [
            ("", "text/x-ruby", false),
            ("", "application/x-www-form-urlencoded", false),
            ("", "application/octet-stream", false),
            ("&lang=text/x-ruby", WASM, true),
        ] {
            let at = format!("[{}] {query:?} as {sent}", b.name);
            let route = format!("{}:v", tag());
            let body = component(&route);
            let uri = format!("/act/modules?verb={route}&kind=action{query}");
            let a = send(&st, Some("alice"), "POST", &uri, &[("content-type", sent)], &body).await;
            let mut faults = language_refusal_faults(&st, b.store.as_ref(), &route, &body, &a);
            let named = a.json.get("errors") == Some(&json!([{ "source": { "parameter": "lang" } }]));
            if named != names_lang {
                faults.push(format!("errors {:?}", a.json.get("errors")));
            }
            failed.extend(faults.into_iter().map(|f| format!("{at}: {f}")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn upload_kind_language_in_lang_wins_over_the_content_type() {
    let mut failed = Vec::new();
    for b in backends() {
        let (st, forms) = host(b.store.clone());
        for form in &forms {
            for sent in [NO_HEADERS, &[("content-type", "text/x-ruby")]] {
                let at = format!("[{}] lang={} with {sent:?}", b.name, form.media);
                let route = format!("{}:v", tag());
                let body = (form.body)(&route);
                let uri = format!("/act/modules?verb={route}&kind=action&lang={}&wall_ms=30000", form.media);
                let a = send(&st, Some("alice"), "POST", &uri, sent, &body).await;
                if a.status != StatusCode::CREATED {
                    failed.push(format!("{at}: {}", a.shown()));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A code replacement keeps its own default: no `Content-Type` means a component.
#[tokio::test]
async fn upload_kind_language_of_a_code_put_without_a_type_is_wasm() {
    for b in backends() {
        let (st, _) = host(b.store.clone());
        let route = format!("{}:v", tag());
        let form = Form { label: "wasm", media: WASM, body: component };
        let first = upload(&st, &form, &format!("verb={route}&kind=action"), &component("old")).await;
        assert_eq!(first.status, StatusCode::CREATED, "[{}] setup: {}", b.name, first.shown());
        let uri = format!("/act/{route}/code");
        let put = send(&st, Some("alice"), "PUT", &uri, &[], &component("new")).await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "[{}] {}", b.name, put.shown());
        let typed = [("content-type", "Application/WASM")];
        let put = send(&st, Some("alice"), "PUT", &uri, &typed, &component("newer")).await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "[{}] mixed case: {}", b.name, put.shown());
    }
}
