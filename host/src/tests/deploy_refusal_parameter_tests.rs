//! A deploy refusal whose cause is one query parameter names it in `errors[].source.parameter`
//! (core, "Query parameters"); every other refusal carries no `errors`. Status, code and detail are pinned.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::{HttpVerbsConfig, LLM_VERIFY_DETAIL};
use crate::management::deploy_params;
use crate::secrets::SecretsBackend;
use crate::store::{MemStore, Store};
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::tests::link_at_deploy_tests::verb_component;
use crate::tests::sec_principal_tests::{build, Cfg};
use crate::tests::secrets_rig::Vault;

/// Stands for the case's own object path, in a request and in its expected detail.
const R: &str = "%R%";

/// Every switch on: authentication, HTTP verbs, webhooks, secrets and mediated egress.
fn full_host() -> Arc<AppState> {
    let cfg = match crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_egress_config(cfg.clone());
    let backend: Arc<dyn SecretsBackend> = Arc::new(Vault::default());
    exec.set_secrets_backend(backend.clone());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.egress = Some(cfg);
    st.secrets_backend = Some(backend);
    st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a"], &[], true));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

/// No HTTP verbs, so their parameters are unknown; no egress, so no `llm`.
fn bare_host() -> Arc<AppState> {
    build(Arc::new(MemStore::new()), Cfg::default())
}

#[derive(Clone, Copy)]
enum Host {
    Full,
    Bare,
}

#[derive(Clone, Copy)]
enum Upload {
    /// A component that deploys.
    Wasm,
    /// The same, importing the named `rest-act:plugin` interface.
    Imports(&'static str),
    Junk,
    /// One byte over the module limit.
    Big,
    Json(&'static str),
}

#[derive(Clone, Copy)]
enum Setup {
    Nothing,
    /// `%R%:v`, deployed by alice with these parameters.
    Deploy(&'static str),
    /// The action `%R%:act`.
    Action,
    /// `%R%:v` by alice, with bob allowed to replace it.
    Granted,
    /// `%R%:v` by alice, verify-gated and running as its owner.
    OwnerGated,
}

#[derive(Debug)]
enum Want<'a> {
    Param(&'a str),
    NoErrors,
}

struct Case<'a> {
    label: &'a str,
    host: Host,
    who: Option<&'a str>,
    method: &'a str,
    uri: &'a str,
    header: Option<(&'a str, &'a str)>,
    body: Upload,
    setup: Setup,
    status: u16,
    code: &'a str,
    detail: &'a str,
    want: Want<'a>,
}

fn case<'a>(label: &'a str, uri: &'a str, status: u16, code: &'a str, detail: &'a str, want: Want<'a>) -> Case<'a> {
    Case {
        label,
        host: Host::Full,
        who: Some("alice"),
        method: "POST",
        uri,
        header: None,
        body: Upload::Wasm,
        setup: Setup::Nothing,
        status,
        code,
        detail,
        want,
    }
}

fn many(n: usize, f: impl Fn(usize) -> String) -> String {
    (0..n).map(f).collect::<Vec<_>>().join(",")
}

/// A long string built at run time, held like the table's literals.
fn leak(s: String) -> &'static str {
    s.leak()
}

/// The detail of an unknown deploy parameter: the fault, then every name the full host accepts.
fn listed(fault: &str) -> &'static str {
    leak(format!(
        "{fault}; the parameters are {}",
        "verb, kind, exec, compose, object, event, llm, webhook, produces, calls, fuel, mem_mb, wall_ms, lang, runs_as, invoker, description, input_schema, output_schema, requires, http, request_headers, http_produces, redirects, request_query, verify, verify_secret"
    ))
}

fn cases() -> Vec<Case<'static>> {
    vec![
        Case { ..case("unknown parameter", "/act/modules?verb=%R%:v&kind=action&frobnicate=1", 400, "invalid-input", listed(r#"unknown deploy parameter 'frobnicate'"#), Want::Param("frobnicate")) },
        Case { ..case("unknown parameter, percent-encoded name", "/act/modules?verb=%R%:v&kind=action&fro%62=1", 400, "invalid-input", listed(r#"unknown deploy parameter 'frob'"#), Want::Param("frob")) },
        Case { ..case("unknown parameter, control character", "/act/modules?verb=%R%:v&kind=action&bad%01=1", 400, "invalid-input", listed(r#"unknown deploy parameter 'bad\u{1}'"#), Want::Param(r#"bad\u{1}"#)) },
        Case { ..case("unknown parameter, quote", "/act/modules?verb=%R%:v&kind=action&a%22b=1", 400, "invalid-input", listed(r#"unknown deploy parameter 'a\"b'"#), Want::Param(r#"a\"b"#)) },
        Case { ..case("unknown parameter, U+0000", "/act/modules?verb=%R%:v&kind=action&z%00=1", 400, "invalid-input", listed(r#"unknown deploy parameter 'z\u{0}'"#), Want::Param(r#"z\u{0}"#)) },
        Case { ..case("unknown parameter, long name", leak(format!("/act/modules?verb=%R%:v&{}=1", "x".repeat(80))), 400, "invalid-input", listed(leak(format!("unknown deploy parameter '{}'", "x".repeat(64)))), Want::Param(leak("x".repeat(64)))) },
        Case { ..case("unknown parameter before a value fault", "/act/modules?verb=%R%:v&kind=action&fuel=abc&frobnicate=1", 400, "invalid-input", listed(r#"unknown deploy parameter 'frobnicate'"#), Want::Param("frobnicate")) },
        Case { host: Host::Bare, ..case("HTTP parameter with the feature off", "/act/modules?verb=%R%:v&kind=action&http=true", 400, "invalid-input", r#"unknown deploy parameter 'http': it needs the feature 'verb-http-handler', which this server does not advertise"#, Want::Param("http")) },
        Case { host: Host::Bare, ..case("query parameter list with the feature off", "/act/modules?verb=%R%:v&kind=action&request_query=a", 400, "invalid-input", r#"unknown deploy parameter 'request_query': it needs the feature 'verb-http-query', which this server does not advertise"#, Want::Param("request_query")) },
        Case { host: Host::Bare, ..case("verify with the feature off", "/act/modules?verb=%R%:v&kind=action&verify=github", 400, "invalid-input", r#"unknown deploy parameter 'verify': it needs the feature 'webhook-verification', which this server does not advertise"#, Want::Param("verify")) },
        Case { method: "PUT", setup: Setup::Deploy("kind=action"), ..case("PUT code takes no parameter", "/act/%R%:v/code?frobnicate=1", 400, "invalid-input", r#"query parameter 'frobnicate' is not accepted: a verb property takes no parameters"#, Want::Param("frobnicate")) },
        Case { method: "PUT", setup: Setup::Deploy("kind=action"), ..case("PUT code, encoded name", "/act/%R%:v/code?%6Bind=action", 400, "invalid-input", r#"query parameter 'kind' is not accepted: a verb property takes no parameters"#, Want::Param("kind")) },
        Case { method: "PUT", setup: Setup::Deploy("kind=action"), ..case("PUT code, control character", "/act/%R%:v/code?bad%01=1", 400, "invalid-input", r#"query parameter 'bad\u{1}' is not accepted: a verb property takes no parameters"#, Want::Param(r#"bad\u{1}"#)) },
        Case { method: "PUT", setup: Setup::Deploy("kind=action"), ..case("PUT code, several names", "/act/%R%:v/code?zz=1&aa=1", 400, "invalid-input", r#"query parameter 'zz' is not accepted: a verb property takes no parameters"#, Want::Param("zz")) },
        Case { ..case("verb is not UTF-8", "/act/modules?verb=%FF&kind=action", 400, "invalid-input", r#"verb is not valid UTF-8"#, Want::Param("verb")) },
        Case { ..case("kind is not UTF-8", "/act/modules?verb=%R%:v&kind=%FF", 400, "invalid-input", r#"kind is not valid UTF-8"#, Want::Param("kind")) },
        Case { ..case("exec is not UTF-8", "/act/modules?verb=%R%:v&kind=action&exec=%FF", 400, "invalid-input", r#"exec is not valid UTF-8"#, Want::Param("exec")) },
        Case { ..case("compose is not UTF-8", "/act/modules?verb=%R%:v&kind=action&compose=%FF", 400, "invalid-input", r#"compose is not valid UTF-8"#, Want::Param("compose")) },
        Case { ..case("object is not UTF-8", "/act/modules?verb=%R%:v&kind=action&object=%FF", 400, "invalid-input", r#"object is not valid UTF-8"#, Want::Param("object")) },
        Case { ..case("event is not UTF-8", "/act/modules?verb=%R%:v&kind=action&event=%FF", 400, "invalid-input", r#"event is not valid UTF-8"#, Want::Param("event")) },
        Case { ..case("llm is not UTF-8", "/act/modules?verb=%R%:v&kind=action&llm=%FF", 400, "invalid-input", r#"llm is not valid UTF-8"#, Want::Param("llm")) },
        Case { ..case("webhook is not UTF-8", "/act/modules?verb=%R%:v&kind=action&webhook=%FF", 400, "invalid-input", r#"webhook is not valid UTF-8"#, Want::Param("webhook")) },
        Case { ..case("produces is not UTF-8", "/act/modules?verb=%R%:v&kind=action&produces=%FF", 400, "invalid-input", r#"produces is not valid UTF-8"#, Want::Param("produces")) },
        Case { ..case("fuel is not UTF-8", "/act/modules?verb=%R%:v&kind=action&fuel=%FF", 400, "invalid-input", r#"fuel is not valid UTF-8"#, Want::Param("fuel")) },
        Case { ..case("mem_mb is not UTF-8", "/act/modules?verb=%R%:v&kind=action&mem_mb=%FF", 400, "invalid-input", r#"mem_mb is not valid UTF-8"#, Want::Param("mem_mb")) },
        Case { ..case("wall_ms is not UTF-8", "/act/modules?verb=%R%:v&kind=action&wall_ms=%FF", 400, "invalid-input", r#"wall_ms is not valid UTF-8"#, Want::Param("wall_ms")) },
        Case { ..case("lang is not UTF-8", "/act/modules?verb=%R%:v&kind=action&lang=%FF", 400, "invalid-input", r#"lang is not valid UTF-8"#, Want::Param("lang")) },
        Case { ..case("runs_as is not UTF-8", "/act/modules?verb=%R%:v&kind=action&runs_as=%FF", 400, "invalid-input", r#"runs_as is not valid UTF-8"#, Want::Param("runs_as")) },
        Case { ..case("invoker is not UTF-8", "/act/modules?verb=%R%:v&kind=action&invoker=%FF", 400, "invalid-input", r#"invoker is not valid UTF-8"#, Want::Param("invoker")) },
        Case { ..case("description is not UTF-8", "/act/modules?verb=%R%:v&kind=action&description=%FF", 400, "invalid-input", r#"description is not valid UTF-8"#, Want::Param("description")) },
        Case { ..case("input_schema is not UTF-8", "/act/modules?verb=%R%:v&kind=action&input_schema=%FF", 400, "invalid-input", r#"input_schema is not valid UTF-8"#, Want::Param("input_schema")) },
        Case { ..case("output_schema is not UTF-8", "/act/modules?verb=%R%:v&kind=action&output_schema=%FF", 400, "invalid-input", r#"output_schema is not valid UTF-8"#, Want::Param("output_schema")) },
        Case { ..case("requires is not UTF-8", "/act/modules?verb=%R%:v&kind=action&requires=%FF", 400, "invalid-input", r#"requires is not valid UTF-8"#, Want::Param("requires")) },
        Case { ..case("http is not UTF-8", "/act/modules?verb=%R%:v&kind=action&http=%FF", 400, "invalid-input", r#"http is not valid UTF-8"#, Want::Param("http")) },
        Case { ..case("request_headers is not UTF-8", "/act/modules?verb=%R%:v&kind=action&request_headers=%FF", 400, "invalid-input", r#"request_headers is not valid UTF-8"#, Want::Param("request_headers")) },
        Case { ..case("request_query is not UTF-8", "/act/modules?verb=%R%:v&kind=action&request_query=%FF", 400, "invalid-input", r#"request_query is not valid UTF-8"#, Want::Param("request_query")) },
        Case { ..case("http_produces is not UTF-8", "/act/modules?verb=%R%:v&kind=action&http_produces=%FF", 400, "invalid-input", r#"http_produces is not valid UTF-8"#, Want::Param("http_produces")) },
        Case { ..case("redirects is not UTF-8", "/act/modules?verb=%R%:v&kind=action&redirects=%FF", 400, "invalid-input", r#"redirects is not valid UTF-8"#, Want::Param("redirects")) },
        Case { ..case("verify is not UTF-8", "/act/modules?verb=%R%:v&kind=action&verify=%FF", 400, "invalid-input", r#"verify is not valid UTF-8"#, Want::Param("verify")) },
        Case { ..case("verify_secret is not UTF-8", "/act/modules?verb=%R%:v&kind=action&verify_secret=%FF", 400, "invalid-input", r#"verify_secret is not valid UTF-8"#, Want::Param("verify_secret")) },
        Case { ..case("calls is not UTF-8", "/act/modules?verb=%R%:v&kind=action&calls=%FF", 400, "invalid-input", r#"calls is not valid UTF-8"#, Want::Param("calls")) },
        Case { ..case("fuel is not a number", "/act/modules?verb=%R%:v&kind=action&fuel=abc", 400, "invalid-input", r#"Failed to deserialize query string: fuel: invalid digit found in string"#, Want::Param("fuel")) },
        Case { ..case("mem_mb is negative", "/act/modules?verb=%R%:v&kind=action&mem_mb=-1", 400, "invalid-input", r#"Failed to deserialize query string: mem_mb: invalid digit found in string"#, Want::Param("mem_mb")) },
        Case { ..case("wall_ms is not a whole number", "/act/modules?verb=%R%:v&kind=action&wall_ms=1.5", 400, "invalid-input", r#"Failed to deserialize query string: wall_ms: invalid digit found in string"#, Want::Param("wall_ms")) },
        Case { ..case("kind given twice", "/act/modules?verb=%R%:v&kind=action&kind=function", 400, "invalid-input", r#"Failed to deserialize query string: duplicate field `kind`"#, Want::Param("kind")) },
        Case { ..case("no verb", "/act/modules?kind=action", 400, "invalid-input", r#"Failed to deserialize query string: missing field `verb`"#, Want::Param("verb")) },
        Case { ..case("U+0000 in a value", "/act/modules?verb=%R%:v&kind=action&description=a%00b", 400, "invalid-input", r#"upload parameter 'description' may not contain U+0000"#, Want::Param("description")) },
        Case { ..case("U+0000 under an encoded name", "/act/modules?verb=%R%:v&%6Bind=%00", 400, "invalid-input", r#"upload parameter '%6Bind' may not contain U+0000"#, Want::Param("kind")) },
        Case { ..case("U+0000 in the verb", "/act/modules?verb=%R%%00:v&kind=action", 400, "invalid-input", r#"upload parameter 'verb' may not contain U+0000"#, Want::Param("verb")) },
        Case { ..case("non-canonical object path", "/act/modules?verb=%R%//a:v&kind=action", 400, "invalid-input", r#"the object path must be canonical: no empty, '.', '..' or '@' segment, no ':' and no leading or trailing '/'"#, Want::Param("verb")) },
        Case { ..case("object path over the cap", leak(format!("/act/modules?verb={}:v&kind=action", "p".repeat(1100))), 400, "invalid-input", r#"object path is longer than 1024 bytes"#, Want::Param("verb")) },
        Case { ..case("route over the cap", leak(format!("/act/modules?verb=%R%:{}&kind=action", "v".repeat(1101))), 400, "invalid-input", r#"route exceeds 1024 bytes (got %LEN%)"#, Want::Param("verb")) },
        Case { ..case("empty verb name", "/act/modules?verb=%R%:&kind=action", 400, "invalid-input", r#"verb name '' is not a valid identifier (camelCase: [a-z][a-zA-Z0-9]*)"#, Want::Param("verb")) },
        Case { ..case("verb name is not an identifier", "/act/modules?verb=%R%:Bad-name&kind=action", 400, "invalid-input", r#"verb name 'Bad-name' is not a valid identifier (camelCase: [a-z][a-zA-Z0-9]*)"#, Want::Param("verb")) },
        Case { ..case("accessor of the wrong kind", "/act/modules?verb=%R%:get&kind=action", 400, "invalid-input", r#"accessor 'get' must be a function (got action)"#, Want::Param("verb")) },
        Case { ..case("hook of the wrong kind", "/act/modules?verb=%R%:onChange&kind=function", 400, "invalid-input", r#"'onChange' is a lifecycle hook name and must be an action (got function)"#, Want::Param("verb")) },
        Case { ..case("calls with a URI scheme", "/act/modules?verb=%R%:v&kind=action&calls=https://a.example/x:y", 400, "invalid-input", r#"calls entry 'https://a.example/x:y' begins with a URI scheme; a calls entry names a route on this host"#, Want::Param("calls")) },
        Case { ..case("calls entry too long", leak(format!("/act/modules?verb=%R%:v&kind=action&calls={}:v", "c".repeat(1100))), 400, "invalid-input", r#"calls entry exceeds 1024 bytes (got 1102)"#, Want::Param("calls")) },
        Case { ..case("too many calls", leak(format!("/act/modules?verb=%R%:v&kind=action&calls={}", many(257, |i| format!("c{i}:v")))), 400, "invalid-input", r#"calls exceeds 256 entries (got 257)"#, Want::Param("calls")) },
        Case { ..case("calls entry with a '..' segment", "/act/modules?verb=%R%:v&kind=action&calls=a/../b:x", 400, "invalid-input", r#"calls entry 'a/../b:x' names no route a verb can have: an entry is '<object path>:<verb>', the path without a ':' or a '.', '..' or '@' segment and at most 1024 bytes, the verb camelCase ([a-z][a-zA-Z0-9]*); entries are separated by a ',' that is not percent-encoded"#, Want::Param("calls")) },
        Case { ..case("route with a second colon", "/act/modules?verb=%R%:b:v&kind=action", 400, "invalid-input", r#"the object path must be canonical: no empty, '.', '..' or '@' segment, no ':' and no leading or trailing '/'"#, Want::Param("verb")) },
        Case { ..case("calls entry with a second colon", "/act/modules?verb=%R%:v&kind=action&calls=a:b:c", 400, "invalid-input", r#"calls entry 'a:b:c' names no route a verb can have: an entry is '<object path>:<verb>', the path without a ':' or a '.', '..' or '@' segment and at most 1024 bytes, the verb camelCase ([a-z][a-zA-Z0-9]*); entries are separated by a ',' that is not percent-encoded"#, Want::Param("calls")) },
        Case { ..case("calls list encoded as a whole", "/act/modules?verb=%R%:v&kind=action&calls=demo:one%2Cdemo:two", 400, "invalid-input", r#"calls entry 'demo:one,demo:two' names no route a verb can have: an entry is '<object path>:<verb>', the path without a ':' or a '.', '..' or '@' segment and at most 1024 bytes, the verb camelCase ([a-z][a-zA-Z0-9]*); entries are separated by a ',' that is not percent-encoded"#, Want::Param("calls")) },
        Case { ..case("calls entry with a bad verb name", "/act/modules?verb=%R%:v&kind=action&calls=a:Bad-name", 400, "invalid-input", r#"calls entry 'a:Bad-name' names no route a verb can have: an entry is '<object path>:<verb>', the path without a ':' or a '.', '..' or '@' segment and at most 1024 bytes, the verb camelCase ([a-z][a-zA-Z0-9]*); entries are separated by a ',' that is not percent-encoded"#, Want::Param("calls")) },
        Case { ..case("invalid call pattern", "/act/modules?verb=%R%:v&kind=action&calls=rooms/*:x", 400, "invalid-call-graph", r#"invalid compose pattern 'rooms/*:x' (the only pattern form is '*:<verbName>')"#, Want::Param("calls")) },
        Case { ..case("call pattern in a function", "/act/modules?verb=%R%:v&kind=function&calls=*:x", 400, "invalid-call-graph", r#"a function may not declare the dynamic call pattern '*:x' (a wildcard edge cannot be statically checked function-only)"#, Want::Param("calls")) },
        Case { setup: Setup::Action, ..case("function calls an action", "/act/modules?verb=%R%:v&kind=function&calls=%R%:act", 400, "invalid-call-graph", r#"a function may not declare a call to the action '%R%:act'"#, Want::Param("calls")) },
        Case { ..case("HTTP verb with a call pattern", "/act/modules?verb=%R%:v&kind=action&http=true&calls=*:x", 400, "invalid-call-graph", r#"an HTTP verb may not declare the dynamic call pattern '*:x'"#, Want::Param("calls")) },
        Case { setup: Setup::Action, ..case("HTTP verb calls an action", "/act/modules?verb=%R%:v&kind=action&http=true&calls=%R%:act", 400, "invalid-call-graph", r#"an HTTP verb may not declare a call to the action '%R%:act'"#, Want::Param("calls")) },
        Case { ..case("produces too long", leak(format!("/act/modules?verb=%R%:v&kind=action&produces=text/{}", "a".repeat(260))), 400, "invalid-input", r#"produces exceeds 256 bytes (got 265)"#, Want::Param("produces")) },
        Case { ..case("produces is a list", "/act/modules?verb=%R%:v&kind=action&produces=text/plain,text/html", 400, "invalid-input", r#"produces must be exactly one ASCII media type (type/subtype with optional parameters; no comma list)"#, Want::Param("produces")) },
        Case { ..case("mem_mb overflows", "/act/modules?verb=%R%:v&kind=action&mem_mb=18446744073709551615", 400, "invalid-input", r#"mem_mb=18446744073709551615 overflows the byte count"#, Want::Param("mem_mb")) },
        Case { ..case("wall_ms is zero", "/act/modules?verb=%R%:v&kind=action&wall_ms=0", 400, "invalid-input", r#"wall_ms must be at least 1 (got 0); omit it for the default"#, Want::Param("wall_ms")) },
        Case { ..case("fuel is zero", "/act/modules?verb=%R%:v&kind=action&fuel=0", 400, "invalid-input", r#"fuel must be at least 1 (got 0); omit it for the default"#, Want::Param("fuel")) },
        Case { ..case("mem_mb is zero", "/act/modules?verb=%R%:v&kind=action&mem_mb=0", 400, "invalid-input", r#"mem_mb must be at least 1 (got 0); omit it for the default"#, Want::Param("mem_mb")) },
        Case { ..case("kind value", "/act/modules?verb=%R%:v&kind=functoin", 400, "invalid-input", r#"kind must be 'function' or 'action' (got 'functoin')"#, Want::Param("kind")) },
        Case { ..case("kind in another case", "/act/modules?verb=%R%:v&kind=Function", 400, "invalid-input", r#"kind must be 'function' or 'action' (got 'Function')"#, Want::Param("kind")) },
        Case { ..case("empty kind", "/act/modules?verb=%R%:v&kind=", 400, "invalid-input", r#"kind must be 'function' or 'action' (got '')"#, Want::Param("kind")) },
        Case { ..case("exec value", "/act/modules?verb=%R%:v&kind=action&exec=everyone", 400, "invalid-input", r#"exec must be 'public' or 'owner' (got 'everyone')"#, Want::Param("exec")) },
        Case { ..case("compose value", "/act/modules?verb=%R%:v&kind=action&compose=yes", 400, "invalid-input", r#"compose must be 'allow' or 'deny' (got 'yes')"#, Want::Param("compose")) },
        Case { ..case("object value", "/act/modules?verb=%R%:v&kind=action&object=yes", 400, "invalid-input", r#"object must be 'allow' or 'deny' (got 'yes')"#, Want::Param("object")) },
        Case { ..case("event value", "/act/modules?verb=%R%:v&kind=action&event=yes", 400, "invalid-input", r#"event must be 'allow' or 'deny' (got 'yes')"#, Want::Param("event")) },
        Case { ..case("llm value", "/act/modules?verb=%R%:v&kind=action&llm=yes", 400, "invalid-input", r#"llm must be 'allow' or 'deny' (got 'yes')"#, Want::Param("llm")) },
        Case { ..case("webhook value", "/act/modules?verb=%R%:v&kind=action&webhook=yes", 400, "invalid-input", r#"webhook must be 'allow' or 'deny' (got 'yes')"#, Want::Param("webhook")) },
        Case { ..case("webhook=allow", "/act/modules?verb=%R%:v&kind=action&webhook=allow", 400, "invalid-input", r#"webhook=allow: this server does not implement the webhook capability, so the verb cannot hold it here; send webhook=deny or omit the parameter"#, Want::Param("webhook")) },
        Case { host: Host::Bare, ..case("llm=allow without the capability", "/act/modules?verb=%R%:v&kind=action&llm=allow", 400, "invalid-input", r#"llm=allow: this server does not implement the llm capability, so the verb cannot hold it here; send llm=deny or omit the parameter"#, Want::Param("llm")) },
        Case { ..case("runs_as value", "/act/modules?verb=%R%:v&kind=action&runs_as=me", 400, "invalid-input", r#"runs_as must be 'caller' or 'owner' (got 'me')"#, Want::Param("runs_as")) },
        Case { ..case("invoker value", "/act/modules?verb=%R%:v&kind=action&invoker=0", 400, "invalid-input", r#"invoker must be '1' (got '0')"#, Want::Param("invoker")) },
        Case { ..case("description too long", leak(format!("/act/modules?verb=%R%:v&kind=action&description={}", "d".repeat(1025))), 400, "invalid-input", r#"description exceeds 1024 bytes (got 1025)"#, Want::Param("description")) },
        Case { ..case("requires is malformed", "/act/modules?verb=%R%:v&kind=action&requires=Nope", 400, "invalid-input", r#"requires must be a comma-separated list of feature-token names (lowercase kebab-case)"#, Want::Param("requires")) },
        Case { ..case("requires too many", leak(format!("/act/modules?verb=%R%:v&kind=action&requires={}", many(257, |_| "a".to_string()))), 400, "invalid-input", r#"requires names more than 256 features"#, Want::Param("requires")) },
        Case { ..case("requires an unadvertised feature", "/act/modules?verb=%R%:v&kind=action&requires=no-such-feature", 501, "unsupported-feature", r#"this server does not advertise the required feature 'no-such-feature'"#, Want::Param("requires")) },
        Case { ..case("input_schema is not JSON", "/act/modules?verb=%R%:v&kind=action&input_schema=nope", 400, "invalid-input", r#"input_schema is not JSON: expected ident at line 1 column 2"#, Want::Param("input_schema")) },
        Case { ..case("input_schema given twice", "/act/modules?verb=%R%:v&kind=action&input_schema=%7B%7D&input_schema=%7B%7D", 400, "invalid-input", r#"input_schema is given more than once"#, Want::Param("input_schema")) },
        Case { ..case("input_schema too long", leak(format!("/act/modules?verb=%R%:v&kind=action&input_schema={}", "s".repeat(8193))), 400, "invalid-input", r#"input_schema exceeds 8192 bytes (got 8193)"#, Want::Param("input_schema")) },
        Case { ..case("input_schema is not a verb schema", "/act/modules?verb=%R%:v&kind=action&input_schema=%7B%22type%22%3A%22nope%22%7D", 400, "invalid-input", r#"input_schema is not a valid verb schema: /type: must be a JSON Schema type name or a non-empty array of unique names"#, Want::Param("input_schema")) },
        Case { ..case("output_schema is not JSON", "/act/modules?verb=%R%:v&kind=action&output_schema=nope", 400, "invalid-input", r#"output_schema is not JSON: expected ident at line 1 column 2"#, Want::Param("output_schema")) },
        Case { ..case("output_schema given twice", "/act/modules?verb=%R%:v&kind=action&output_schema=%7B%7D&output_schema=%7B%7D", 400, "invalid-input", r#"output_schema is given more than once"#, Want::Param("output_schema")) },
        Case { ..case("output_schema too long", leak(format!("/act/modules?verb=%R%:v&kind=action&output_schema={}", "s".repeat(8193))), 400, "invalid-input", r#"output_schema exceeds 8192 bytes (got 8193)"#, Want::Param("output_schema")) },
        Case { ..case("output_schema is not a verb schema", "/act/modules?verb=%R%:v&kind=action&output_schema=%7B%22type%22%3A%22nope%22%7D", 400, "invalid-input", r#"output_schema is not a valid verb schema: /type: must be a JSON Schema type name or a non-empty array of unique names"#, Want::Param("output_schema")) },
        Case { ..case("lang has no runtime", "/act/modules?verb=%R%:v&kind=action&lang=text/x-ruby", 415, "unsupported-language", r#"no runtime for source language 'text/x-ruby'"#, Want::Param("lang")) },
        Case { ..case("http value", "/act/modules?verb=%R%:v&kind=action&http=yes", 400, "invalid-input", r#"http must be 'true' or 'false'"#, Want::Param("http")) },
        Case { ..case("request_headers without http=true", "/act/modules?verb=%R%:v&kind=action&request_headers=x-a", 400, "invalid-input", r#"request_headers is present without http=true"#, Want::Param("request_headers")) },
        Case { ..case("request_query without http=true", "/act/modules?verb=%R%:v&kind=action&request_query=a", 400, "invalid-input", r#"request_query is present without http=true"#, Want::Param("request_query")) },
        Case { ..case("http_produces without http=true", "/act/modules?verb=%R%:v&kind=action&http_produces=text/plain", 400, "invalid-input", r#"http_produces is present without http=true"#, Want::Param("http_produces")) },
        Case { ..case("redirects without http=true", "/act/modules?verb=%R%:v&kind=action&redirects=none", 400, "invalid-input", r#"redirects is present without http=true"#, Want::Param("redirects")) },
        Case { ..case("request header outside the ceiling", "/act/modules?verb=%R%:v&kind=action&http=true&request_headers=x-nope", 400, "invalid-input", r#"request_headers: 'x-nope' is not in this server's request-header allowlist"#, Want::Param("request_headers")) },
        Case { ..case("reserved query name", "/act/modules?verb=%R%:v&kind=action&http=true&request_query=input", 400, "invalid-input", r#"request_query: 'input' cannot be declared: 'input' is the verb's input, 'access_token' is refused on every request, and names that start with '_' are the protocol's"#, Want::Param("request_query")) },
        Case { ..case("pre-dispatch query name on an accessor", "/act/modules?verb=%R%:get&kind=function&http=true&request_query=meta", 400, "invalid-input", r#"request_query: 'meta' cannot be declared on the accessor verb 'get': the server answers it before it chooses an accessor, so a request that carries it never reaches the verb"#, Want::Param("request_query")) },
        Case { ..case("http_produces names a server type", "/act/modules?verb=%R%:v&kind=action&http=true&http_produces=text/event-stream", 400, "invalid-input", r#"http_produces may not name a type only the server writes"#, Want::Param("http_produces")) },
        Case { ..case("produces of an HTTP verb names a server type", "/act/modules?verb=%R%:v&kind=action&http=true&produces=text/event-stream", 400, "invalid-input", r#"produces may not name a type only the server writes"#, Want::Param("produces")) },
        Case { ..case("redirects value", "/act/modules?verb=%R%:v&kind=action&http=true&redirects=all", 400, "invalid-input", r#"redirects must be 'none', 'same-origin' or 'listed-origins'"#, Want::Param("redirects")) },
        Case { ..case("redirects on an accessor", "/act/modules?verb=%R%:get&kind=function&http=true&redirects=same-origin", 400, "invalid-input", r#"redirects must be 'none' on the accessor verb 'get'"#, Want::Param("redirects")) },
        Case { ..case("action produces the presentation type", "/act/modules?verb=%R%:v&kind=action&produces=application/vnd.restact.ui%2Bjson", 400, "invalid-input", r#"produces names application/vnd.restact.ui+json, which only a function may answer with (kind=function)"#, Want::Param("produces")) },
        Case { ..case("action http_produces the presentation type", "/act/modules?verb=%R%:v&kind=action&http=true&http_produces=application/vnd.restact.ui%2Bjson", 400, "invalid-input", r#"http_produces names application/vnd.restact.ui+json, which only a function may answer with (kind=function)"#, Want::Param("http_produces")) },
        Case { body: Upload::Imports("request"), ..case("component imports request without http=true", "/act/modules?verb=%R%:v&kind=action", 400, "invalid-input", r#"the component imports rest-act:plugin/request@0.1.0 but is deployed without the http parameter (http=true)"#, Want::Param("http")) },
        Case { ..case("verify value", "/act/modules?verb=%R%:v&kind=action&http=true&verify=nonesuch&verify_secret=k", 400, "invalid-input", r#"verify must be 'github', 'stripe', 'slack', 'standard-webhooks' or 'none'"#, Want::Param("verify")) },
        Case { ..case("verify without its secret", "/act/modules?verb=%R%:v&kind=action&http=true&verify=github", 400, "invalid-input", r#"verify needs verify_secret, the name of the secret holding the key"#, Want::Param("verify")) },
        Case { ..case("verify_secret without verify", "/act/modules?verb=%R%:v&kind=action&verify_secret=k", 400, "invalid-input", r#"verify_secret is present without verify"#, Want::Param("verify_secret")) },
        Case { ..case("verify_secret with verify=none", "/act/modules?verb=%R%:v&kind=action&verify=none&verify_secret=k", 400, "invalid-input", r#"verify_secret is present with verify=none"#, Want::Param("verify_secret")) },
        Case { ..case("verify given twice", "/act/modules?verb=%R%:v&kind=action&verify=none&verify=none", 400, "invalid-input", r#"verify is given more than once"#, Want::Param("verify")) },
        Case { ..case("verify_secret given twice", "/act/modules?verb=%R%:v&kind=action&verify=github&verify_secret=a&verify_secret=b", 400, "invalid-input", r#"verify_secret is given more than once"#, Want::Param("verify_secret")) },
        Case { ..case("verify without http=true", "/act/modules?verb=%R%:v&kind=action&verify=github&verify_secret=k", 400, "invalid-input", r#"verify is present without http=true"#, Want::Param("verify")) },
        Case { ..case("request_query on a gated verb", "/act/modules?verb=%R%:v&kind=action&exec=public&http=true&verify=github&verify_secret=ws/1/secrets/k&request_query=a", 400, "invalid-input", r#"request_query must be absent or empty, with no '*', on a verify-gated verb: a signature covers the body and not the query, so a parameter on a verified delivery is not something the sender signed; use a route for each source you want to tell apart"#, Want::Param("request_query")) },
        Case { ..case("requires=object-cas on an HTTP verb", "/act/modules?verb=%R%:v&kind=action&http=true&requires=object-cas", 400, "invalid-input", r#"http=true cannot be combined with requires=object-cas: an HTTP verb's writes commit together when it returns, so a compare-and-swap cannot join them"#, Want::Param("http")) },
        Case { ..case("verify on a function", "/act/modules?verb=%R%:v&exec=public&http=true&verify=github&verify_secret=ws/1/secrets/k&kind=function", 400, "invalid-input", r#"verify applies to an action; a webhook receiver changes state ('%R%:v' is a function)"#, Want::Param("verify")) },
        Case { ..case("verify on an {id} route", "/act/modules?verb=%R%/%7Bid%7D:v&kind=action&exec=public&http=true&verify=github&verify_secret=ws/1/secrets/k", 400, "invalid-input", r#"verify needs a concrete route; a {id} pattern route cannot be verified"#, Want::Param("verify")) },
        Case { ..case("verify on a reserved name", "/act/modules?verb=%R%:create&kind=action&exec=public&http=true&verify=github&verify_secret=ws/1/secrets/k", 400, "invalid-input", r#"verify may not be set on the reserved name 'create'"#, Want::Param("verify")) },
        Case { ..case("verify with redirects", "/act/modules?verb=%R%:v&kind=action&exec=public&http=true&verify=github&verify_secret=ws/1/secrets/k&redirects=same-origin", 400, "invalid-input", r#"verify needs redirects=none"#, Want::Param("verify")) },
        Case { ..case("verify without exec=public", "/act/modules?verb=%R%:v&kind=action&http=true&verify=github&verify_secret=ws/1/secrets/k", 400, "invalid-input", r#"a webhook sender calls anonymously; deploy with exec=public (the signature check is its authentication)"#, Want::Param("exec")) },
        Case { setup: Setup::OwnerGated, ..case("clearing the gate of an owner-run verb", "/act/modules?verb=%R%:v&kind=action&exec=public&verify=none", 400, "invalid-input", r#"verify=none removes the signature check from a verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that, or runs_as=caller to run it as each caller"#, Want::Param("verify")) },
        Case { who: Some("bob"), setup: Setup::Granted, ..case("non-owner redeploy with exec", "/act/modules?verb=%R%:v&kind=action&exec=public", 400, "invalid-input", r#"exec is a policy shorthand; a non-owner redeploy may not change policy this way (use PUT :verb/policy, which requires manage authority)"#, Want::Param("exec")) },
        Case { who: None, ..case("anonymous, unknown parameter", "/act/modules?verb=%R%:v&kind=action&frobnicate=1", 401, "unauthorized", r#"authentication required to deploy on this server"#, Want::NoErrors) },
        Case { who: None, ..case("anonymous, unreadable value", "/act/modules?verb=%R%:v&kind=action&fuel=abc", 401, "unauthorized", r#"authentication required to deploy on this server"#, Want::NoErrors) },
        Case { who: None, ..case("anonymous, bad value", "/act/modules?verb=%R%:v&kind=action&exec=everyone", 401, "unauthorized", r#"authentication required to deploy on this server"#, Want::NoErrors) },
        Case { who: None, method: "PUT", ..case("anonymous, PUT code", "/act/%R%:v/code?frobnicate=1", 401, "unauthorized", r#"authentication required to mutate on this server"#, Want::NoErrors) },
        Case { ..case("root scope", "/act/modules?verb=:v&kind=action", 403, "forbidden", r#"a verb bound at root scope (the service root or a leading wildcard) is available on every object of this host; only the host operator may deploy one there (bind it to an object you own instead)"#, Want::NoErrors) },
        Case { body: Upload::Big, ..case("body too large", "/act/modules?verb=%R%:v&kind=action", 413, "payload-too-large", r#"module is 10485761 bytes; limit is 10485760"#, Want::NoErrors) },
        Case { body: Upload::Junk, ..case("not a component", "/act/modules?verb=%R%:v&kind=action", 400, "invalid-component", r#"not a valid WebAssembly component: failed to parse WebAssembly module: magic header not detected: bad magic number - expected=[ 0x0, 0x61, 0x73, 0x6d, ] actual=[ 0x6e, 0x6f, 0x74, 0x20, ] (at offset 0x0)"#, Want::NoErrors) },
        Case { body: Upload::Imports("nope"), ..case("disallowed import", "/act/modules?verb=%R%:v&kind=action", 403, "disallowed-import", r#"module imports forbidden interface 'rest-act:plugin/nope@0.1.0'"#, Want::NoErrors) },
        Case { header: Some(("if-match", r#""a""#)), ..case("If-Match with no verb", "/act/modules?verb=%R%:v&kind=action", 412, "precondition-failed", r#"If-Match does not match a verb defined at '%R%:v': read deploymentTag in the 201 of its deploy or in GET …/meta"#, Want::NoErrors) },
        Case { header: Some(("if-match", r#""a""#)), ..case("If-Match with exec", "/act/modules?verb=%R%:v&kind=action&exec=public", 400, "invalid-input", r#"exec does not go with If-Match: the deploymentTag does not cover the policy that exec changes"#, Want::Param("exec")) },
        Case { header: Some(("if-none-match", r#""a""#)), ..case("If-None-Match that is not *", "/act/modules?verb=%R%:v&kind=action", 400, "invalid-input", r#"POST /act/modules accepts only 'If-None-Match: *' (create-only)"#, Want::NoErrors) },
        Case { header: Some(("if-none-match", r#"*"#)), setup: Setup::Deploy("kind=action"), ..case("create-only on an existing verb", "/act/modules?verb=%R%:v&kind=action", 412, "precondition-failed", r#"a verb already exists at '%R%:v' (If-None-Match: *)"#, Want::NoErrors) },
        Case { who: Some("bob"), setup: Setup::Deploy("kind=action"), ..case("not the writer of the verb", "/act/modules?verb=%R%:v&kind=action", 403, "forbidden", r#"may not replace the verb registered at '%R%:v'"#, Want::NoErrors) },
        Case { who: Some("bob"), setup: Setup::Granted, ..case("non-owner sets runs_as=owner", "/act/modules?verb=%R%:v&kind=action&runs_as=owner", 403, "forbidden", r#"runs_as=owner lends the owner's execution authority; only the owner may set it"#, Want::NoErrors) },
        Case { who: Some("bob"), setup: Setup::Granted, ..case("non-owner sets invoker", "/act/modules?verb=%R%:v&kind=action&invoker=1", 403, "forbidden", r#"invoker exposes the frame originator; only the owner may grant it"#, Want::NoErrors) },
        Case { ..case("verify_secret that is no secret's name", "/act/modules?verb=%R%:v&kind=action&exec=public&http=true&verify=github&verify_secret=elsewhere//k", 400, "invalid-input", r#"verify_secret: "elsewhere//k" is not the name of a secret"#, Want::Param("verify_secret")) },
        Case { ..case("verify_secret with nothing stored", "/act/modules?verb=%R%:v&kind=action&exec=public&http=true&verify=github&verify_secret=elsewhere/k", 403, "secret-denied", r#"no secret readable at "elsewhere/k" for this principal; rule secret-denied"#, Want::NoErrors) },
        Case { method: "PUT", body: Upload::Json(r#"{"read":"owner","execute":"owner","write":"owner"}"#), ..case("PUT policy, non-canonical path", "/act/%R%//a:v/policy", 400, "invalid-input", r#"the object path must be canonical: no empty, '.', '..' or '@' segment, no ':' and no leading or trailing '/'"#, Want::NoErrors) },
        Case { method: "PUT", body: Upload::Json(r#"{"read":"owner","execute":"owner","write":"owner"}"#), ..case("PUT policy, route over the cap", leak(format!("/act/%R%:{}/policy", "v".repeat(1101))), 400, "invalid-input", r#"route exceeds 1024 bytes (got %LEN%)"#, Want::NoErrors) },
        Case { method: "PUT", ..case("PUT code, route over the cap", leak(format!("/act/%R%:{}/code", "v".repeat(1101))), 400, "invalid-input", r#"route exceeds 1024 bytes (got %LEN%)"#, Want::NoErrors) },
        Case { body: Upload::Imports("llm"), ..case("function importing llm", "/act/modules?verb=%R%:v&kind=function", 400, "forbidden-side-effect", r#"a function may not import the effectful rest-act:plugin/llm typed-connector interface; deploy it as an action, or drop the llm import"#, Want::NoErrors) },
        Case { setup: Setup::OwnerGated, ..case("kept gate, redeployed as a function", "/act/modules?verb=%R%:v&kind=function&exec=public&http=true", 400, "invalid-input", r#"verify applies to an action; a webhook receiver changes state ('%R%:v' is a function)"#, Want::NoErrors) },
        // A gate kept from the stored verb: the detail's first parameter was not sent, so the next one sent is named.
        Case { setup: Setup::OwnerGated, ..case("kept gate, requires=object-cas without http", "/act/modules?verb=%R%:v&kind=action&exec=public&requires=object-cas", 400, "invalid-input", r#"http=true cannot be combined with requires=object-cas: an HTTP verb's writes commit together when it returns, so a compare-and-swap cannot join them"#, Want::Param("requires")) },
        Case { setup: Setup::OwnerGated, ..case("kept gate, requires=object-cas with http=false", "/act/modules?verb=%R%:v&kind=action&exec=public&http=false&requires=object-cas", 400, "invalid-input", r#"http=true cannot be combined with requires=object-cas: an HTTP verb's writes commit together when it returns, so a compare-and-swap cannot join them"#, Want::Param("requires")) },
        Case { setup: Setup::OwnerGated, ..case("kept gate, redirects without verify", "/act/modules?verb=%R%:v&kind=action&http=true&redirects=same-origin", 400, "invalid-input", r#"verify needs redirects=none"#, Want::Param("redirects")) },
        Case { setup: Setup::OwnerGated, body: Upload::Imports("llm"), ..case("kept gate, llm=allow without verify", "/act/modules?verb=%R%:v&kind=action&llm=allow", 400, "invalid-input", LLM_VERIFY_DETAIL, Want::Param("llm")) },
        Case { setup: Setup::Deploy("kind=action"), ..case("redeploy without exec keeps the owner-only policy", "/act/modules?verb=%R%:v&kind=action&http=true&verify=github&verify_secret=ws/1/secrets/k", 400, "invalid-input", r#"a webhook sender calls anonymously; deploy with exec=public (the signature check is its authentication)"#, Want::Param("exec")) },
    ]
}

struct Answer {
    status: StatusCode,
    json: Value,
    text: String,
}

async fn send(
    st: &Arc<AppState>,
    who: Option<&str>,
    method: &str,
    uri: &str,
    header_: Option<(&str, &str)>,
    body: Vec<u8>,
) -> Answer {
    let json_body = body.first() == Some(&b'{');
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, if json_body { "application/json" } else { "application/wasm" });
    if let Some(who) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    }
    if let Some((name, value)) = header_ {
        b = b.header(name, value);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Answer { status, json: serde_json::from_str(&text).unwrap_or(Value::Null), text }
}

async fn setup_step(st: &Arc<AppState>, label: &str, method: &str, uri: &str, body: Vec<u8>) {
    let a = send(st, Some("alice"), method, uri, None, body).await;
    assert!(a.status.is_success(), "setup for {label:?}, {method}: {} {}", a.status, a.text);
}

async fn set_up(st: &Arc<AppState>, label: &str, setup: Setup, route: &str) {
    let deploy = |q: &str| format!("/act/modules?verb={route}:v&{q}");
    match setup {
        Setup::Nothing => {}
        Setup::Deploy(q) => setup_step(st, label, "POST", &deploy(q), verb_component("")).await,
        Setup::Action => {
            let uri = format!("/act/modules?verb={route}:act&kind=action");
            setup_step(st, label, "POST", &uri, verb_component("")).await;
        }
        Setup::Granted => {
            setup_step(st, label, "POST", &deploy("kind=action"), verb_component("")).await;
            let policy = json!({"read": "owner", "execute": "owner", "write": ["owner", "sub:bob"]});
            setup_step(st, label, "PUT", &format!("/act/{route}:v/policy"), policy.to_string().into_bytes()).await;
        }
        Setup::OwnerGated => {
            let secret = format!("ws/1/secrets/{route}");
            let listed = json!([{"route": format!("{route}:v"), "owner": "alice"}]);
            let body = json!({ "value": "k".repeat(32), "verifiers": listed }).to_string().into_bytes();
            setup_step(st, label, "PUT", &format!("/secrets/{secret}"), body).await;
            let q = format!("kind=action&exec=public&http=true&verify=github&verify_secret={secret}&runs_as=owner");
            setup_step(st, label, "POST", &deploy(&q), verb_component("")).await;
        }
    }
}

fn upload(body: Upload) -> Vec<u8> {
    match body {
        Upload::Wasm => verb_component(""),
        Upload::Imports(name) => verb_component(&format!(r#"(import "rest-act:plugin/{name}@0.1.0" (instance))"#)),
        Upload::Junk => b"not a component".to_vec(),
        Upload::Big => vec![0; crate::MAX_MODULE_BYTES + 1],
        Upload::Json(text) => text.as_bytes().to_vec(),
    }
}

/// What is wrong with the answer to `case`, if anything.
async fn faults(full: &Arc<AppState>, bare: &Arc<AppState>, case: &Case<'_>) -> Vec<String> {
    let st = match case.host {
        Host::Full => full,
        Host::Bare => bare,
    };
    let route = uniq("e2274");
    set_up(st, case.label, case.setup, &route).await;
    let uri = case.uri.replace(R, &route);
    let a = send(st, case.who, case.method, &uri, case.header, upload(case.body)).await;
    let mut out = Vec::new();
    if a.status.as_u16() != case.status {
        out.push(format!("status {} (want {})", a.status.as_u16(), case.status));
    }
    if a.json["restact_code"] != case.code {
        out.push(format!("code {} (want {})", a.json["restact_code"], case.code));
    }
    // The three routes over the cap are the generated object path, a colon and 1,101 bytes.
    let detail = a.json["detail"]
        .as_str()
        .unwrap_or("")
        .replace(&route, R)
        .replace(&format!("(got {})", route.len() + 1102), "(got %LEN%)");
    if detail != case.detail {
        out.push(format!("detail {detail:?}"));
    }
    let errors = a.json.get("errors");
    match case.want {
        Want::Param(name) if errors != Some(&json!([{ "source": { "parameter": name } }])) => {
            out.push(format!("errors {errors:?} (want source.parameter {name:?})"));
        }
        Want::NoErrors if errors.is_some() => out.push(format!("errors {errors:?} (want none)")),
        _ => {}
    }
    out
}

#[tokio::test]
async fn a_deploy_refusal_names_the_one_parameter_at_fault() {
    let (full, bare) = (full_host(), bare_host());
    let mut failed = Vec::new();
    for case in &cases() {
        let f = faults(&full, &bare, case).await;
        if !f.is_empty() {
            failed.push(format!("{}: {}", case.label, f.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{} case(s) failed:\n{}", failed.len(), failed.join("\n"));
}

/// A parameter added to any of the accepted lists needs a case that names it.
#[test]
fn every_deploy_parameter_has_a_case_that_names_it() {
    let accepted = deploy_params(&full_host());
    let cases = cases();
    let named: std::collections::BTreeSet<&str> = cases
        .iter()
        .filter_map(|c| match c.want {
            Want::Param(p) => Some(p),
            _ => None,
        })
        .collect();
    let missing: Vec<_> = accepted.iter().filter(|p| !named.contains(**p)).collect();
    assert!(missing.is_empty(), "no case names {missing:?}");
}
