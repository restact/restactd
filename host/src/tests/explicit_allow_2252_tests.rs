//! Capability grants (ADR-0205): `event`, `llm` and `webhook` are granted only with `allow`, a replacement that
//! omits a flag keeps the stored grant, and the deploy answer lists what the verb holds and what was withheld.
//! Run with `cargo test -p restactd --lib explicit_allow`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::policy::Policy;
use crate::registry::{DeclaredGrants, HeldGrants};
use crate::store::{MemStore, Store};
use crate::tests::http_tests::fresh_state;
use crate::tests::link_at_deploy_tests::{opts, verb_component};
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::write_rules::Grants;
use crate::AppState;

const EVENT: &str = "rest-act:plugin/event@0.1.0";
const COMPOSE: &str = "rest-act:plugin/compose@0.1.0";

fn importing(iface: &str) -> Vec<u8> {
    verb_component(&format!(r#"(import "{iface}" (instance))"#))
}

async fn deploy(state: &Arc<AppState>, query: &str, wasm: &[u8]) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{query}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wasm.to_vec()))
        .unwrap();
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

fn lists(body: &serde_json::Value, member: &str, needle: &str) -> bool {
    body[member].as_array().is_some_and(|a| a.iter().any(|v| v.as_str().is_some_and(|s| s.contains(needle))))
}

fn granted_event(state: &Arc<AppState>, route: &str) -> bool {
    state.exec.verb_info(route).unwrap_or_else(|| panic!("{route} is not registered")).granted_event
}

#[test]
fn an_omitted_flag_grants_compose_and_object_and_withholds_event_and_llm() {
    let first = Grants::default().resolve(None);
    assert!(first.compose && first.data, "compose and object are granted when omitted");
    assert!(!first.event && !first.llm, "event and llm need allow");
    let stated = Grants { compose: Some(false), data: Some(false), event: Some(true), llm: Some(true) }.resolve(None);
    assert!(!stated.compose && !stated.data && stated.event && stated.llm, "a stated flag decides");
}

#[test]
fn an_omitted_flag_keeps_the_stored_grant_only_where_the_record_holds_one() {
    let all = HeldGrants { compose: true, data: true, event: true, llm: true };
    let stored = DeclaredGrants { compose: false, data: false, event: true, llm: true, held: all, settled: true };
    let kept = Grants::default().resolve(Some(stored));
    assert!(!kept.compose && !kept.data && kept.event && kept.llm, "every stored grant is kept: {kept:?}");
    let changed = Grants { event: Some(false), compose: Some(true), ..Grants::default() }.resolve(Some(stored));
    assert!(changed.compose && !changed.event && !changed.data && changed.llm, "only a stated flag changes one");
    // No deployment of the verb declared these, so the stored values are defaults and the omitted-flag rule applies.
    let unheld = DeclaredGrants { held: HeldGrants::default(), ..stored };
    let fresh = Grants::default().resolve(Some(unheld));
    assert!(fresh.compose && fresh.data && !fresh.event && !fresh.llm, "{fresh:?}");
}

#[tokio::test]
async fn event_is_withheld_without_the_flag_and_the_answer_names_it() {
    let state = fresh_state();
    let (s, body) = deploy(&state, "verb=ea2252/a:pub&kind=action", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(!lists(&body, "imports", "rest-act:plugin/event"), "imports lists what the verb holds: {body}");
    assert!(lists(&body, "warnings", "event is withheld"), "the withheld capability is named: {body}");
    assert!(lists(&body, "warnings", "event=allow"), "the warning names the flag: {body}");
    assert!(!granted_event(&state, "ea2252/a:pub"));

    let (s, body) = deploy(&state, "verb=ea2252/b:pub&kind=action&event=allow", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(lists(&body, "imports", "rest-act:plugin/event"), "{body}");
    assert!(!lists(&body, "warnings", "withheld"), "{body}");
    assert!(granted_event(&state, "ea2252/b:pub"));

    let (s, body) = deploy(&state, "verb=ea2252/c:pub&kind=action&event=deny", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(!lists(&body, "warnings", "withheld"), "a stated deny is not a withhold for want of a flag: {body}");
}

#[tokio::test]
async fn discovery_lists_what_the_verb_imports_less_what_its_record_withholds() {
    let state = fresh_state();
    for (route, flag) in [("ea2252/d:off", ""), ("ea2252/d:on", "&event=allow")] {
        let (s, body) = deploy(&state, &format!("verb={route}&kind=action&exec=public{flag}"), &importing(EVENT)).await;
        assert_eq!(s, StatusCode::CREATED, "{body}");
    }
    let interfaces = |route: &str| {
        let vi = state.exec.verb_info(route).expect("registered");
        crate::discovery::verb_descriptor_json(&vi)["capabilities"]["interfaces"].clone()
    };
    assert!(!lists(&serde_json::json!({"i": interfaces("ea2252/d:off")}), "i", "event"), "withheld is not listed");
    assert!(lists(&serde_json::json!({"i": interfaces("ea2252/d:on")}), "i", "event"), "granted is listed");
}

#[tokio::test]
async fn a_replacement_that_omits_a_flag_keeps_the_stored_grant() {
    let state = fresh_state();
    let (s, body) = deploy(&state, "verb=ea2252/e:pub&kind=action&event=allow", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (s, body) = deploy(&state, "verb=ea2252/e:pub&kind=action&description=again", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(granted_event(&state, "ea2252/e:pub"), "the grant is not dropped silently");
    assert!(lists(&body, "imports", "rest-act:plugin/event") && !lists(&body, "warnings", "withheld"), "{body}");
    let (s, _) = deploy(&state, "verb=ea2252/e:pub&kind=action&event=deny", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(!granted_event(&state, "ea2252/e:pub"), "a stated flag changes it");
    let (s, body) = deploy(&state, "verb=ea2252/e:pub&kind=action", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(!granted_event(&state, "ea2252/e:pub"), "and the withhold is kept the same way");
    assert!(lists(&body, "warnings", "event is withheld"), "{body}");

    // A stated compose=deny is kept too, though an omitted compose flag grants on a first deploy.
    let (s, _) = deploy(&state, "verb=ea2252/f:run&kind=action&compose=deny", &importing(COMPOSE)).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = deploy(&state, "verb=ea2252/f:run&kind=action", &importing(COMPOSE)).await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(!state.exec.verb_info("ea2252/f:run").expect("registered").granted_compose);
}

#[tokio::test]
async fn a_flag_never_adds_an_import_and_a_newly_declared_capability_needs_its_flag() {
    let state = fresh_state();
    let (s, body) = deploy(&state, "verb=ea2252/g:pub&kind=action&event=allow", &verb_component("")).await;
    assert_eq!(s, StatusCode::CREATED, "allow for an undeclared capability is accepted: {body}");
    assert!(!lists(&body, "imports", "rest-act:plugin/event"), "and grants nothing: {body}");

    // No deployment of this verb declared `event`, so the record holds nothing for it.
    let (s, _) = deploy(&state, "verb=ea2252/h:pub&kind=action", &verb_component("")).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, body) = deploy(&state, "verb=ea2252/h:pub&kind=action", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(!granted_event(&state, "ea2252/h:pub"), "a replacement that first declares event omitted the flag");
    assert!(lists(&body, "warnings", "event is withheld"), "{body}");
}

#[tokio::test]
async fn deny_is_accepted_for_every_flag_and_allow_is_refused_for_an_unimplemented_capability() {
    let state = fresh_state();
    let all_denied = "verb=ea2252/i:x&kind=action&compose=deny&object=deny&event=deny&llm=deny&webhook=deny";
    let (s, body) = deploy(&state, all_denied, &verb_component("")).await;
    assert_eq!(s, StatusCode::CREATED, "one request that denies everything works on every server: {body}");
    for flag in ["webhook", "llm"] {
        let (s, body) =
            deploy(&state, &format!("verb=ea2252/j:{flag}&kind=action&{flag}=allow"), &verb_component("")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{flag}: {body}");
        assert_eq!(body["restact_code"], "invalid-input", "{flag}: {body}");
        assert!(body["detail"].as_str().is_some_and(|d| d.contains(&format!("{flag}=allow"))), "{flag}: {body}");
        assert!(state.exec.verb_info(&format!("ea2252/j:{flag}")).is_none(), "{flag}: nothing is deployed");
    }
    let (s, body) = deploy(&state, "verb=ea2252/k:x&kind=action&webhook=yes", &verb_component("")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
}

/// A record written before the held list existed keeps the grant it was deployed with, at load and at a replacement
/// that omits the flag.
#[test]
fn a_stored_verb_keeps_the_grant_it_was_deployed_with() {
    let store = Arc::new(MemStore::new());
    let route = "ea2252/l:pub";
    {
        let e = WasmtimeExecutor::new(store.clone()).expect("executor");
        let mut o = opts(VerbKind::Action, true, true);
        o.grant_event = true;
        e.deploy(route, &importing(EVENT), o).expect("deploys");
    }
    let mut rec = store.deployment(route).expect("read").expect("record");
    assert_eq!(
        rec.grants_held.as_deref(),
        Some(&["event".to_string()][..]),
        "a new record lists what its code declared"
    );
    rec.grants_held = None;
    store.put_deployment(&rec).expect("write the older shape");

    let e = WasmtimeExecutor::new(store.clone()).expect("executor over the stored record");
    let vi = e.verb_info(route).expect("loaded");
    assert!(vi.granted_event, "the stored verb still publishes");
    let prior = e.verb_registration_at(route).expect("registered").declared;
    assert!(prior.held.event && !prior.held.llm, "an older record holds a decision for what its code imports");
    assert!(Grants::default().resolve(Some(prior)).event, "a replacement that omits the flag keeps it");
}

async fn get_json(state: &Arc<AppState>, uri: &str) -> serde_json::Value {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Where a served descriptor, `meta` or the registry says `route` holds `event`.
async fn event_listed_in(state: &Arc<AppState>, route: &str) -> Vec<&'static str> {
    let meta = get_json(state, &format!("/act/{route}/meta")).await;
    let discovery = get_json(state, "/.well-known/restact").await;
    let entry = discovery["verbs"].as_array().unwrap().iter().find(|v| v["route"] == route).expect("listed");
    let mut held = Vec::new();
    if granted_event(state, route) {
        held.push("granted");
    }
    if lists(&entry["verb"]["capabilities"], "interfaces", "plugin/event") {
        held.push("discovery");
    }
    if lists(&meta["verb"]["capabilities"], "interfaces", "plugin/event") {
        held.push("meta interfaces");
    }
    if meta["grants"].as_array().expect("grants").iter().any(|g| g == "event") {
        held.push("meta grants");
    }
    held
}

const EVERYWHERE: [&str; 4] = ["granted", "discovery", "meta interfaces", "meta grants"];

#[tokio::test]
async fn a_function_component_neither_holds_nor_lists_event_and_a_redeploy_as_an_action_does() {
    let state = fresh_state();
    let (s, body) = deploy(&state, "verb=ea950/a:x&kind=function&event=allow", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(!lists(&body, "imports", "rest-act:plugin/event"), "the 201 imports: {body}");
    assert_eq!(event_listed_in(&state, "ea950/a:x").await, Vec::<&str>::new(), "function");

    let (s, body) = deploy(&state, "verb=ea950/a:x&kind=action", &importing(EVENT)).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert!(lists(&body, "imports", "rest-act:plugin/event"), "the declared grant is kept: {body}");
    assert_eq!(event_listed_in(&state, "ea950/a:x").await, EVERYWHERE, "action");
}

#[tokio::test]
async fn a_javascript_function_deployed_with_event_allow_does_not_list_it() {
    let Some(runner) = crate::tests::verb_meta_2229_tests::have_runner() else { return };
    let state = fresh_state();
    crate::bootstrap::bootstrap_js_runner(&state, &runner);
    for (route, kind, want) in [("ea950/b:act", "action", &EVERYWHERE[..]), ("ea950/b:fn", "function", &[][..])] {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?verb={route}&kind={kind}&event=allow&lang=text/javascript&wall_ms=30000"))
            .header(header::CONTENT_TYPE, "text/javascript")
            .body(Body::from("function invoke(i){ return 1; }"))
            .unwrap();
        let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "{route}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(lists(&body, "imports", "plugin/event"), kind == "action", "{route}: 201 imports: {body}");
        assert_eq!(event_listed_in(&state, route).await, want, "{route}");
    }
}

#[test]
fn a_reloaded_function_record_keeps_the_declared_grant_and_holds_nothing() {
    let store = Arc::new(MemStore::new());
    let route = "ea950/c:fn";
    {
        let e = WasmtimeExecutor::new(store.clone()).expect("executor");
        let mut o = opts(VerbKind::Function, true, true);
        o.grant_event = true;
        e.deploy(route, &importing(EVENT), o).expect("deploys");
    }
    assert!(store.deployment(route).expect("read").expect("record").granted_event, "the declared grant is stored");

    let e = WasmtimeExecutor::new(store).expect("executor over the stored record");
    let vi = e.verb_info(route).expect("loaded");
    assert!(!vi.granted_event, "a function holds no event grant after a reload");
    let descriptor = crate::discovery::verb_descriptor_json(&vi);
    assert!(!lists(&descriptor["capabilities"], "interfaces", "plugin/event"), "{descriptor}");
}

#[tokio::test]
async fn a_native_function_holds_no_event_and_its_publish_is_a_side_effect_refusal() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let state = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
    let mut wrong = Vec::new();
    for (route, grant) in [("ea950/d:granted", true), ("ea950/d:bare", false)] {
        let mut spec = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous"));
        spec.granted_event = grant;
        spec.imports = vec![EVENT.to_string()];
        exec.register_native_verb(
            route,
            spec,
            Arc::new(|ctx| {
                ctx.publish("ea950/t", "ping", "{}")?;
                Ok(b"published".to_vec())
            }),
        );
        let req = Request::builder().uri(format!("/act/{route}")).body(Body::empty()).unwrap();
        let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        if (status, body["restact_code"].as_str()) != (StatusCode::FORBIDDEN, Some("forbidden-side-effect")) {
            wrong.push(format!("{route}: publish answered {status} {}", body["restact_code"]));
        }
        let descriptor = crate::discovery::verb_descriptor_json(&state.exec.verb_info(route).expect("registered"));
        if granted_event(&state, route) || lists(&descriptor["capabilities"], "interfaces", "plugin/event") {
            wrong.push(format!("{route}: event is held or listed"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("; "));
}
