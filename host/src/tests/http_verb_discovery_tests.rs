//! HTTP-shaped verbs in discovery and OpenAPI (ADR-0161 D24): `service.httpVerbs`, a descriptor's
//! `httpVerb`, the `-http-handler` world names and the OpenAPI statuses and header parameters.
//!
//! A verb's world and `interfaces` are checked on synthetic `VerbInfo`s (a script verb needs no
//! runner); the OpenAPI cells deploy real verbs over HTTP.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::{HttpDecl, HttpVerbsConfig, Redirects};
use crate::registry::VerbInfo;
use crate::tests::grants_tests::{token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

fn schema() -> Value {
    serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema parses")
}

fn state_with(cfg: Option<HttpVerbsConfig>) -> Arc<AppState> {
    let st = build(Arc::new(crate::store::MemStore::new()), Cfg::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = cfg;
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

fn names(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("expected an array, got {v}"))
        .iter()
        .map(|s| s.as_str().expect("string").to_string())
        .collect()
}

fn decl(headers: &[&str], produces: &[&str], redirects: Redirects) -> HttpDecl {
    HttpDecl {
        request_query: Vec::new(),
        request_query_any: false,
        request_headers: headers.iter().map(|s| s.to_string()).collect(),
        produces: produces.iter().map(|s| s.to_string()).collect(),
        redirects,
        verify: None,
    }
}

/// A synthetic wasm verb whose component imports exactly `imports`.
fn wasm_verb(imports: &[&str], http: Option<HttpDecl>) -> VerbInfo {
    VerbInfo {
        owner_authored: false,
        http,
        route: "t11:probe".to_string(),
        name: "probe".to_string(),
        kind: crate::wasm_exec::VerbKind::Action,
        binding: crate::registry::Binding::Unbound,
        imports: imports.iter().map(|i| format!("rest-act:plugin/{i}@0.1.0")).collect(),
        allowed_calls: vec![],
        action_calls: vec![],
        limits: crate::wasm_exec::Limits::default(),
        source_media_type: "application/wasm".to_string(),
        code_sha256: String::new(),
        granted_compose: imports.contains(&"compose"),
        granted_data: imports.contains(&"object"),
        granted_event: imports.contains(&"event"),
        granted_llm: imports.contains(&"llm"),
        produces: Some("text/html".to_string()),
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: vec![],
        runs_as_owner: false,
        invoker_grant: false,
        elevated: None,
        policy: crate::policy::Policy::owner_only("alice"),
        paused: false,
        code_writer: Default::default(),
        anonymous_code: false,
        native: false,
    }
}

/// A synthetic script verb granted `grants` (any of `object`, `compose`, `event`).
fn script_verb(grants: &[&str], http: Option<HttpDecl>) -> VerbInfo {
    let mut v = wasm_verb(&[], http);
    v.source_media_type = "text/javascript".to_string();
    v.granted_data = grants.contains(&"object");
    v.granted_compose = grants.contains(&"compose");
    v.granted_event = grants.contains(&"event");
    v
}

fn http() -> Option<HttpDecl> {
    Some(decl(&[], &[], Redirects::None))
}

fn world_and_interfaces(vi: &VerbInfo) -> (String, Vec<String>) {
    let first = &crate::discovery::verb_descriptor_json(vi)["capabilities"];
    let ifaces = names(&first["interfaces"]);
    let mut once = ifaces.clone();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), ifaces.len(), "an interface is listed once however it got there: {ifaces:?}");
    (first["world"].as_str().expect("world").to_string(), ifaces)
}

// ---- the world table ------------------------------------------------------------------------

fn an_http_component_reports_the_http_handler_world_that_extends_its_base() {
    let cases: [(&[&str], &str); 5] = [
        (&["host", "request", "response"], "plugin-http-handler"),
        (&["host", "identity", "object", "request", "response"], "plugin-object-http-handler"),
        (
            &["host", "identity", "object", "compose", "event", "request", "response"],
            "plugin-object-compose-event-http-handler",
        ),
        // An `llm` import is reported under the world without it (the reference host's rule), so the
        // HTTP world is the one extending that base.
        (&["host", "identity", "object", "llm", "request", "response"], "plugin-object-http-handler"),
        (
            &["host", "identity", "object", "compose", "event", "llm", "request", "response"],
            "plugin-object-compose-event-http-handler",
        ),
    ];
    for (imports, want) in cases {
        let (world, ifaces) = world_and_interfaces(&wasm_verb(imports, http()));
        assert_eq!(world, want, "imports {imports:?}");
        for i in ["rest-act:plugin/request", "rest-act:plugin/response"] {
            assert!(ifaces.contains(&i.to_string()), "{want}: interfaces list {i}, got {ifaces:?}");
        }
    }
}

fn an_http_component_with_no_extending_world_reports_its_base_world_unchanged() {
    let cases: [(&[&str], &str); 4] = [
        (&["host", "compose", "request", "response"], "plugin-compose"),
        (&["host", "identity", "request", "response"], "plugin-identity"),
        (&["host", "identity", "object", "compose", "request", "response"], "plugin-object-compose"),
        (&["host", "identity", "object", "event", "request", "response"], "plugin-object-event"),
    ];
    for (imports, want) in cases {
        let (world, ifaces) = world_and_interfaces(&wasm_verb(imports, http()));
        assert_eq!(world, want, "imports {imports:?}");
        assert!(ifaces.contains(&"rest-act:plugin/request".to_string()), "{want}: {ifaces:?}");
        assert!(ifaces.contains(&"rest-act:plugin/response".to_string()), "{want}: {ifaces:?}");
    }
}

/// A component that imports `request` and `response` itself and an HTTP declaration that adds them again
/// must not list either twice.
fn a_component_importing_request_and_response_lists_each_once() {
    let (_, ifaces) = world_and_interfaces(&wasm_verb(&["host", "request", "response"], http()));
    for i in ["rest-act:plugin/request", "rest-act:plugin/response"] {
        assert_eq!(ifaces.iter().filter(|n| n.as_str() == i).count(), 1, "{i} appears exactly once: {ifaces:?}");
    }
}

fn an_http_verb_lists_request_and_response_even_when_the_component_imports_neither() {
    let (world, ifaces) = world_and_interfaces(&wasm_verb(&["host"], http()));
    assert_eq!(world, "plugin-http-handler");
    assert!(ifaces.contains(&"rest-act:plugin/request".to_string()), "{ifaces:?}");
    assert!(ifaces.contains(&"rest-act:plugin/response".to_string()), "{ifaces:?}");
}

#[test]
fn an_http_script_verb_reports_the_world_its_grants_select() {
    let cases: [(&[&str], &str); 5] = [
        (&[], "plugin-identity"),
        (&["object"], "plugin-object-http-handler"),
        (&["object", "compose", "event"], "plugin-object-compose-event-http-handler"),
        (&["compose"], "plugin-compose"),
        (&["object", "compose"], "plugin-object-compose"),
    ];
    for (grants, want) in cases {
        let (world, ifaces) = world_and_interfaces(&script_verb(grants, http()));
        assert_eq!(world, want, "grants {grants:?}");
        assert!(ifaces.contains(&"rest-act:plugin/request".to_string()), "{want}: {ifaces:?}");
        assert!(ifaces.contains(&"rest-act:plugin/response".to_string()), "{want}: {ifaces:?}");
    }
}

fn a_verb_that_is_not_an_http_verb_keeps_its_world_and_lists_neither_interface() {
    let cases = [
        (wasm_verb(&["host", "identity", "object", "request", "response"], None), "plugin-object"),
        (wasm_verb(&["host"], None), "plugin"),
        (script_verb(&[], None), "plugin-identity"),
        (script_verb(&["object", "compose", "event"], None), "plugin-object-compose-event"),
    ];
    for (vi, want) in cases {
        let (world, ifaces) = world_and_interfaces(&vi);
        assert_eq!(world, want);
        assert!(!world.ends_with("-http-handler"));
        // A component that imports the HTTP interfaces without declaring `http` is refused at deploy,
        // so the stored `http` is the one authority for the world.
        if vi.source_media_type != "application/wasm" {
            assert!(!ifaces.contains(&"rest-act:plugin/request".to_string()), "{ifaces:?}");
            assert!(!ifaces.contains(&"rest-act:plugin/response".to_string()), "{ifaces:?}");
        }
    }
}

// ---- the descriptor's httpVerb --------------------------------------------------------------

fn the_descriptor_carries_the_declaration_with_the_produces_type_first() {
    let mut vi = script_verb(
        &[],
        Some(decl(&["x-b", "x-a"], &["text/csv", "text/html", "application/xml"], Redirects::SameOrigin)),
    );
    vi.produces = Some("text/html".to_string());
    let d = crate::discovery::verb_descriptor_json(&vi);
    let h = &d["httpVerb"];
    let mut headers = names(&h["requestHeaders"]);
    headers.sort();
    assert_eq!(headers, ["x-a", "x-b"], "{d}");
    assert_eq!(
        names(&h["produces"]),
        ["text/html", "text/csv", "application/xml"],
        "the produces type first, once: {d}"
    );
    assert_eq!(h["redirects"], "same-origin", "{d}");
    assert!(h.get("verify").is_none(), "an unverified verb has no verify member: {d}");
    // Control: a verb that is not an HTTP verb has no member at all.
    let plain = crate::discovery::verb_descriptor_json(&script_verb(&[], None));
    assert!(plain.get("httpVerb").is_none(), "{plain}");
}

/// ADR-0161 D24: a verify-gated verb's descriptor names the scheme and nothing else of the gate.
fn a_verify_gated_descriptor_names_the_scheme_and_nothing_else_of_the_gate() {
    let mut d = decl(&["x-github-event"], &[], Redirects::None);
    d.verify = Some(crate::http_verb::VerifyDecl {
        scheme: "github".to_string(),
        secret: "ws/1/secrets/t23w-hook-key".to_string(),
        accepted_by: "alice".to_string(),
    });
    let vi = script_verb(&[], Some(d));
    let desc = crate::discovery::verb_descriptor_json(&vi);
    assert_eq!(desc["httpVerb"]["verify"], json!({"scheme": "github"}), "{desc}");
    let text = desc.to_string();
    for leak in ["t23w-hook-key", "secrets/", "accepted_by", "acceptedBy", "alice"] {
        assert!(!text.contains(leak), "the descriptor must not carry `{leak}`: {desc}");
    }
}

fn a_descriptor_with_no_declared_fields_still_carries_the_required_members() {
    let d = crate::discovery::verb_descriptor_json(&wasm_verb(&["host"], http()));
    let h = &d["httpVerb"];
    assert_eq!(h["requestHeaders"], json!([]), "{d}");
    assert_eq!(names(&h["produces"]), ["text/html"], "{d}");
    assert_eq!(h["redirects"], "none", "{d}");
}

/// The x-restact schema is the contract: its `$defs.verb`, `httpVerb` and `world` are strict, so the
/// emitted members must be declared, required members present, and the enums respected.
fn an_http_verb_descriptor_satisfies_the_x_restact_schema() {
    let schema = schema();
    let verb_props = schema["$defs"]["verb"]["properties"].as_object().expect("verb props");
    let hv = &schema["$defs"]["httpVerb"];
    let hv_props = hv["properties"].as_object().expect("httpVerb props");
    assert_eq!(hv["additionalProperties"], json!(false), "the pin needs a strict httpVerb");
    let worlds = names(&schema["$defs"]["world"]["enum"]);
    let verbs = [
        wasm_verb(
            &["host", "identity", "object", "request", "response"],
            Some(decl(&["x-a"], &["text/csv"], Redirects::ListedOrigins)),
        ),
        script_verb(&["object", "compose", "event"], Some(decl(&["x-a", "x-b"], &[], Redirects::SameOrigin))),
        script_verb(&[], http()),
    ];
    for vi in &verbs {
        let d = crate::discovery::verb_descriptor_json(vi);
        for k in d.as_object().expect("object").keys() {
            assert!(verb_props.contains_key(k), "$defs.verb does not declare `{k}`: {d}");
        }
        let h = d["httpVerb"].as_object().unwrap_or_else(|| panic!("an http verb carries httpVerb: {d}"));
        for k in h.keys() {
            assert!(hv_props.contains_key(k), "$defs.httpVerb does not declare `{k}`: {d}");
        }
        for req in names(&hv["required"]) {
            assert!(h.contains_key(&req), "httpVerb lacks required `{req}`: {d}");
        }
        let redirects = names(&hv_props["redirects"]["enum"]);
        assert!(redirects.contains(&h["redirects"].as_str().unwrap_or("").to_string()), "{d}");
        let headers = names(&h["requestHeaders"]);
        assert!(headers.len() <= 16, "{d}");
        for n in &headers {
            assert!(
                !n.is_empty()
                    && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "!#$%&'*+.^_`|~-".contains(c)),
                "header name `{n}` breaks the schema pattern: {d}"
            );
        }
        let produces = names(&h["produces"]);
        let mut dedup = produces.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(dedup.len(), produces.len(), "produces items are unique: {d}");
        let world = d["capabilities"]["world"].as_str().expect("world");
        assert!(worlds.contains(&world.to_string()), "world `{world}` is not in the schema's enum: {d}");
    }
    let tokens = names(&schema["$defs"]["featureToken"]["enum"]);
    assert!(tokens.contains(&"verb-http-handler".to_string()));
}

// ---- service.httpVerbs ----------------------------------------------------------------------

fn the_ceiling_is_advertised_sorted_and_only_when_the_switch_is_on() {
    let on = state_with(Some(HttpVerbsConfig::for_test(&["x-b", "accept", "x-a"], &[], false)));
    let svc = crate::discovery::service_config_json(&on);
    assert_eq!(names(&svc["httpVerbs"]["requestHeaders"]), ["accept", "x-a", "x-b"], "{svc}");
    assert!(svc["httpVerbs"].get("webhookSchemes").is_none(), "no webhook-verification, no schemes: {svc}");
    assert!(names(&svc["features"]).contains(&"verb-http-handler".to_string()));

    let off = state_with(None);
    let svc = crate::discovery::service_config_json(&off);
    assert!(svc.get("httpVerbs").is_none(), "no switch, no member: {svc}");
    assert!(!names(&svc["features"]).contains(&"verb-http-handler".to_string()));
}

fn the_advertised_ceiling_never_lists_a_denied_name() {
    // The default ceiling, built through the real parse, never reaches the deny.
    let vals = crate::http_verb::EnvValues { handlers: Some("1"), ..Default::default() };
    let cfg = crate::http_verb::config_from_values(&vals).expect("parses").expect("on");
    let st = state_with(Some(cfg));
    let ceiling = names(&crate::discovery::service_config_json(&st)["httpVerbs"]["requestHeaders"]);
    assert!(ceiling.contains(&"accept".to_string()), "control: the default ceiling is listed: {ceiling:?}");
    for denied in ["authorization", "cookie", "proxy-authorization", "host"] {
        assert!(!ceiling.contains(&denied.to_string()), "{denied} is on the fixed deny: {ceiling:?}");
    }
    // A ceiling that somehow held a denied name is still filtered at the advert.
    let cfg = HttpVerbsConfig::for_test(&["authorization", "x-a"], &[], false);
    let st = state_with(Some(cfg));
    let ceiling = names(&crate::discovery::service_config_json(&st)["httpVerbs"]["requestHeaders"]);
    assert!(ceiling.contains(&"x-a".to_string()), "control: {ceiling:?}");
    assert!(!ceiling.contains(&"authorization".to_string()), "{ceiling:?}");
}

/// A header this server reads identity from is on the deny, so discovery never offers it to a verb author:
/// not an operator-named one, and not a default name an operator has turned into one.
fn the_advertised_ceiling_never_lists_a_header_the_server_reads_identity_from() {
    use crate::http_verb::IdentityHeader;
    let identity = ["X-Auth-Subject", "Accept-Language"]
        .map(|n| IdentityHeader { name: n.to_string(), source: "RESTACT_TRUSTED_IDENTITY_HEADER" })
        .to_vec();
    let vals = crate::http_verb::EnvValues {
        handlers: Some("1"),
        request_headers: Some("x-ok"),
        identity,
        ..Default::default()
    };
    let cfg = crate::http_verb::config_from_values(&vals).expect("parses").expect("on");
    let st = state_with(Some(cfg));
    let ceiling = names(&crate::discovery::service_config_json(&st)["httpVerbs"]["requestHeaders"]);
    assert!(
        ceiling.contains(&"x-ok".to_string()) && ceiling.contains(&"accept".to_string()),
        "control: the rest is listed: {ceiling:?}"
    );
    for id in ["x-auth-subject", "accept-language"] {
        assert!(!ceiling.contains(&id.to_string()), "{id} carries identity here and is never advertised: {ceiling:?}");
    }
}

fn service_http_verbs_satisfies_the_x_restact_schema() {
    let schema = schema();
    let def = &schema["$defs"]["httpVerbs"];
    let props = def["properties"].as_object().expect("props");
    let svc_props = schema["$defs"]["serviceConfig"]["properties"].as_object().expect("serviceConfig props");
    assert!(svc_props.contains_key("httpVerbs"), "serviceConfig declares httpVerbs");
    let st = state_with(Some(HttpVerbsConfig::for_test(&["x-a"], &[], false)));
    let svc = crate::discovery::service_config_json(&st);
    for k in svc["httpVerbs"].as_object().expect("httpVerbs member").keys() {
        assert!(props.contains_key(k), "$defs.httpVerbs does not declare `{k}`: {svc}");
    }
    for req in names(&def["required"]) {
        assert!(svc["httpVerbs"].get(&req).is_some(), "httpVerbs lacks required `{req}`: {svc}");
    }
}

// ---- OpenAPI --------------------------------------------------------------------------------

async fn call(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ct: &str, body: Vec<u8>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::from(body))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Deploys `verb` with `query` as alice and returns its OpenAPI operation, found by the verb's name.
async fn operation(st: &Arc<AppState>, verb: &str, query: &str) -> Value {
    let tok = token("alice");
    let wasm = crate::tests::link_at_deploy_tests::verb_component("");
    let (s, body) =
        call(st, "POST", &format!("/act/modules?verb={verb}&{query}"), &tok, "application/wasm", wasm).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {verb}: {body}");
    let (s, doc) = call(st, "GET", "/openapi.json", &tok, "application/json", Vec::new()).await;
    assert_eq!(s, StatusCode::OK, "{doc}");
    let name = verb.rsplit(':').next().expect("verb name");
    let ops: Vec<Value> = doc["paths"]
        .as_object()
        .expect("paths")
        .iter()
        .filter(|(k, _)| k.ends_with(&format!(":{name}")))
        .flat_map(|(_, item)| item.as_object().expect("path item").values().cloned().collect::<Vec<_>>())
        .collect();
    assert_eq!(ops.len(), 1, "exactly one operation for {verb}: {}", doc["paths"]);
    ops.into_iter().next().expect("one")
}

fn statuses(op: &Value) -> Vec<String> {
    op["responses"].as_object().expect("responses").keys().cloned().collect()
}

fn http_state() -> Arc<AppState> {
    state_with(Some(HttpVerbsConfig::for_test(&["x-a", "x-b"], &[], false)))
}

/// Statuses the draft refuses outright, which an operation must never list.
const REFUSED: [&str; 13] = ["100", "101", "206", "304", "301", "307", "308", "401", "407", "412", "416", "429", "500"];

async fn a_same_origin_function_lists_302_and_a_function_without_a_grant_does_not() {
    let st = http_state();
    let p = uniq("t11");
    let with = operation(&st, &format!("{p}:fnredir"), "kind=function&http=true&redirects=same-origin").await;
    let s = statuses(&with);
    assert!(s.contains(&"302".to_string()), "a same-origin function admits 302: {s:?}");
    assert!(!s.contains(&"303".to_string()), "a function redirects with 302 only: {s:?}");
    for ok in ["200", "204", "400", "403", "404", "409", "410", "415", "422"] {
        assert!(s.contains(&ok.to_string()), "baseline {ok} is listed: {s:?}");
    }
    for no in ["201", "202"] {
        assert!(!s.contains(&no.to_string()), "a function never answers {no}: {s:?}");
    }
    for r in REFUSED {
        assert!(!s.contains(&r.to_string()), "{r} is refused for every verb: {s:?}");
    }

    let without = operation(&st, &format!("{p}:fnplain"), "kind=function&http=true").await;
    let s = statuses(&without);
    assert!(!s.contains(&"302".to_string()) && !s.contains(&"303".to_string()), "no grant, no 3xx: {s:?}");
    assert!(s.contains(&"200".to_string()), "control: {s:?}");
}

async fn an_action_with_a_redirect_grant_lists_303_not_302() {
    let st = http_state();
    let p = uniq("t11");
    let s = statuses(&operation(&st, &format!("{p}:actredir"), "kind=action&http=true&redirects=same-origin").await);
    assert!(s.contains(&"303".to_string()), "{s:?}");
    assert!(!s.contains(&"302".to_string()), "an action redirects with 303 only: {s:?}");
    for ok in ["200", "201", "202", "204", "400", "403", "404", "409", "410", "415", "422"] {
        assert!(s.contains(&ok.to_string()), "baseline {ok} is listed: {s:?}");
    }
    for r in REFUSED {
        assert!(!s.contains(&r.to_string()), "{r} is refused for every verb: {s:?}");
    }
    let s = statuses(&operation(&st, &format!("{p}:actplain"), "kind=action&http=true").await);
    assert!(!s.contains(&"303".to_string()) && !s.contains(&"302".to_string()), "{s:?}");
    assert!(s.contains(&"201".to_string()), "control: {s:?}");
}

async fn declared_request_headers_are_header_parameters_and_undeclared_ones_are_not() {
    let st = http_state();
    let p = uniq("t11");
    let op = operation(&st, &format!("{p}:hdrs"), "kind=function&http=true&request_headers=x-a").await;
    let params = op["parameters"].as_array().expect("parameters");
    let headers: Vec<&str> =
        params.iter().filter(|x| x["in"] == "header").map(|x| x["name"].as_str().expect("name")).collect();
    assert_eq!(headers, ["x-a"], "only the declared field is a header parameter: {params:?}");
    let hp = params.iter().find(|x| x["name"] == "x-a").expect("x-a");
    assert_eq!(hp["required"], json!(false), "a header a verb may read is optional: {hp}");
    assert!(hp["schema"].is_object(), "{hp}");
}

async fn a_verb_that_is_not_an_http_verb_keeps_its_operation_unchanged() {
    let st = http_state();
    let p = uniq("t11");
    let op = operation(&st, &format!("{p}:plainfn"), "kind=function").await;
    assert_eq!(statuses(&op), ["200"], "the existing single-status shape: {op}");
    let headers = op["parameters"].as_array().map(|a| a.iter().filter(|x| x["in"] == "header").count()).unwrap_or(0);
    assert_eq!(headers, 0, "{op}");
    assert!(op["x-restact-verb"].get("httpVerb").is_none(), "{op}");
}

/// An accessor verb's operation lists only the statuses its name admits (ADR-0161 D24; the draft's Status
/// section): `201` from `create`, `204` from `create`, `update`, `set` and `delete`.
async fn an_accessor_operation_lists_only_the_statuses_its_name_admits() {
    let st = http_state();
    let p = uniq("t11acc");
    let cases: [(&str, &str, bool, bool); 6] = [
        ("get", "function", false, false),
        ("list", "function", false, false),
        ("create", "action", true, true),
        ("update", "action", false, true),
        ("set", "action", false, true),
        ("delete", "action", false, true),
    ];
    for (name, kind, created, no_content) in cases {
        let s = statuses(&operation(&st, &format!("{p}/%7Bid%7D:{name}"), &format!("kind={kind}&http=true")).await);
        assert_eq!(s.contains(&"201".to_string()), created, "{name}: 201 is listed only for create: {s:?}");
        assert_eq!(
            s.contains(&"204".to_string()),
            no_content,
            "{name}: 204 is listed only for create, update, set and delete: {s:?}"
        );
        for ok in ["200", "400", "403", "404", "409", "410", "415", "422"] {
            assert!(s.contains(&ok.to_string()), "{name}: baseline {ok} is listed: {s:?}");
        }
        assert!(
            !s.contains(&"302".to_string()) && !s.contains(&"303".to_string()),
            "{name}: an accessor never redirects: {s:?}"
        );
    }
}

/// OpenAPI 3.1 ignores a header parameter named `Accept`, `Content-Type` or `Authorization`, so listing one
/// documents nothing; the media types ride in the content objects instead.
async fn accept_and_content_type_are_not_header_parameters() {
    let st = state_with(Some(HttpVerbsConfig::for_test(&["accept", "content-type", "x-a"], &[], false)));
    let p = uniq("t11");
    let op =
        operation(&st, &format!("{p}:mediahdrs"), "kind=function&http=true&request_headers=accept,content-type,x-a")
            .await;
    let headers: Vec<String> = op["parameters"]
        .as_array()
        .expect("parameters")
        .iter()
        .filter(|x| x["in"] == "header")
        .map(|x| x["name"].as_str().expect("name").to_ascii_lowercase())
        .collect();
    assert_eq!(headers, ["x-a"], "control: an ordinary declared field stays, the two media fields do not: {headers:?}");
}

/// A redirect response names where its target comes from.
async fn a_redirect_response_declares_a_location_header() {
    let st = http_state();
    let p = uniq("t11");
    for (verb, kind, code) in [("fnloc", "function", "302"), ("actloc", "action", "303")] {
        let op = operation(&st, &format!("{p}:{verb}"), &format!("kind={kind}&http=true&redirects=same-origin")).await;
        let h = op["responses"][code]["headers"]
            .as_object()
            .unwrap_or_else(|| panic!("{code} declares `headers`: {}", op["responses"][code]));
        assert!(h.keys().any(|k| k.eq_ignore_ascii_case("location")), "{code} declares Location: {h:?}");
    }
}

#[test]
fn http_verb_world_and_interface_reporting_cases() {
    crate::tests::test_support::run_cases!(
        an_http_component_reports_the_http_handler_world_that_extends_its_base,
        an_http_component_with_no_extending_world_reports_its_base_world_unchanged,
        a_component_importing_request_and_response_lists_each_once,
        an_http_verb_lists_request_and_response_even_when_the_component_imports_neither,
        a_verb_that_is_not_an_http_verb_keeps_its_world_and_lists_neither_interface,
    );
}

#[test]
fn http_verb_descriptor_and_ceiling_schema_cases() {
    crate::tests::test_support::run_cases!(
        the_descriptor_carries_the_declaration_with_the_produces_type_first,
        a_verify_gated_descriptor_names_the_scheme_and_nothing_else_of_the_gate,
        a_descriptor_with_no_declared_fields_still_carries_the_required_members,
        an_http_verb_descriptor_satisfies_the_x_restact_schema,
        the_ceiling_is_advertised_sorted_and_only_when_the_switch_is_on,
        the_advertised_ceiling_never_lists_a_denied_name,
        the_advertised_ceiling_never_lists_a_header_the_server_reads_identity_from,
        service_http_verbs_satisfies_the_x_restact_schema,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn http_verb_openapi_redirects_and_parameters_cases() {
    crate::tests::test_support::run_async_cases!(
        a_same_origin_function_lists_302_and_a_function_without_a_grant_does_not,
        an_action_with_a_redirect_grant_lists_303_not_302,
        declared_request_headers_are_header_parameters_and_undeclared_ones_are_not,
        a_verb_that_is_not_an_http_verb_keeps_its_operation_unchanged,
        an_accessor_operation_lists_only_the_statuses_its_name_admits,
        accept_and_content_type_are_not_header_parameters,
        a_redirect_response_declares_a_location_header,
    );
}

// ---- relative Location (ADR-0161) and the API root (ADR-0204) -------------------------------

#[test]
fn relative_location_follows_verb_http_handler_and_host_api_root_is_always_advertised() {
    let on = state_with(Some(HttpVerbsConfig::for_test(&["x-a"], &[], false)));
    let off = state_with(None);
    for (switch, st) in [("on", &on), ("off", &off)] {
        let f = names(&crate::discovery::service_config_json(st)["features"]);
        assert!(f.contains(&"host-api-root".to_string()), "host-api-root with the switch {switch}: {f:?}");
        assert!(!f.contains(&"request-api-root".to_string()), "request-api-root with the switch {switch}: {f:?}");
        for tok in ["verb-http-handler", "verb-relative-location"] {
            assert_eq!(f.contains(&tok.to_string()), switch == "on", "{tok} with the switch {switch}: {f:?}");
        }
    }
}

/// The schema's feature enum is strict; a token the host advertises must be in it.
#[test]
fn the_x_restact_schema_lists_host_api_root_and_not_request_api_root() {
    let tokens = names(&schema()["$defs"]["featureToken"]["enum"]);
    for tok in ["verb-relative-location", "host-api-root"] {
        assert!(tokens.contains(&tok.to_string()), "{tok} is missing from the featureToken enum");
    }
    assert!(!tokens.contains(&"request-api-root".to_string()), "request-api-root is in the featureToken enum");
}
