//! A declared call's kind is recorded when its caller is written, and a call over an edge recorded
//! as a function call whose target is now an action is refused (ADR-0043, core draft
//! "The `calls` parameter" and Composition rule 5). Also the `calls` parse: split on a literal `,`
//! before decoding, canonical spelling, an empty value declares none.
//!
//! Every cell reads the new record member as JSON (`action_calls`) and goes through HTTP, so the file
//! compiles on the tree before the member exists and fails on assertion. Cells marked "guard" pass today
//! and pin behaviour the change must keep.
//!
//! The runtime cells run in-process over every store; the process-isolation twin is the second pass of
//! `scripts/conformance-test.sh` (COMPOSE/EDGE-KIND).
//! The JavaScript cells need the JS runner (`scripts/build-js-runner.sh`) and skip with a note without it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{DeploymentRecord, Store};
use crate::tests::grants_tests::{backends, backends_own_db, token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    None
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ct: &str, body: Vec<u8>) -> R {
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
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

/// A host over `store`; building it reloads the stored records, as a restart does.
fn open(store: Arc<dyn Store>, js: Option<&str>) -> Arc<AppState> {
    let st = build(store, Cfg::default());
    if let Some(js) = js {
        crate::bootstrap::bootstrap_js_runner(&st, js);
    }
    crate::discovery::refresh_advertised_features(&st);
    st
}

fn ns() -> String {
    uniq("ek").replace('-', "")
}

fn wasm() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

fn other_wasm() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("(core module)")
}

async fn deploy(st: &Arc<AppState>, tok: &str, query: &str) -> R {
    send(st, "POST", &format!("/act/modules?{query}"), tok, "application/wasm", wasm()).await
}

async fn deploy_js(st: &Arc<AppState>, tok: &str, route: &str, kind: &str, calls: &str, src: &str) -> R {
    let calls = if calls.is_empty() { String::new() } else { format!("&calls={calls}") };
    let q = format!("verb={route}&kind={kind}&lang=text/javascript&exec=public&wall_ms=30000{calls}");
    send(st, "POST", &format!("/act/modules?{q}"), tok, "text/javascript", src.as_bytes().to_vec()).await
}

fn record(st: &Arc<AppState>, route: &str) -> DeploymentRecord {
    st.store
        .deployments()
        .expect("deployments")
        .into_iter()
        .find(|r| r.route == route)
        .unwrap_or_else(|| panic!("no record for {route}"))
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn strs(v: &[&str]) -> Vec<String> {
    sorted(v.iter().map(|s| s.to_string()).collect())
}

fn allowed(st: &Arc<AppState>, route: &str) -> Vec<String> {
    sorted(record(st, route).allowed_calls)
}

/// The recorded action edges, read as the stored JSON so the cell does not depend on the field existing.
fn action_calls(st: &Arc<AppState>, route: &str) -> Vec<String> {
    let v = serde_json::to_value(record(st, route)).expect("record json");
    sorted(
        v.get("action_calls")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default(),
    )
}

/// A discovery entry's call graph as `(verb, kind)` pairs, sorted.
async fn call_graph(st: &Arc<AppState>, tok: &str, route: &str) -> Vec<(String, String)> {
    let r = send(st, "GET", "/.well-known/restact", tok, "application/json", Vec::new()).await;
    let entry = r.json["verbs"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["route"] == route))
        .unwrap_or_else(|| panic!("{route} not in discovery: {}", r.text))
        .clone();
    let mut out: Vec<(String, String)> = entry["verb"]["callGraph"]
        .as_array()
        .expect("callGraph")
        .iter()
        .map(|e| (e["verb"].as_str().unwrap_or("").to_string(), e["kind"].as_str().unwrap_or("").to_string()))
        .collect();
    out.sort();
    out
}

fn edge(verb: &str, kind: &str) -> (String, String) {
    (verb.to_string(), kind.to_string())
}

// ---- A. the `calls` parse -------------------------------------------------------------------------------

async fn an_encoded_comma_is_one_entry_and_a_raw_comma_splits() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let route = format!("{ns}:a");
        // The list is split before it is decoded, so `%2C` stays inside its entry.
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls=w%2C{ns}:fn,{ns}q:g")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_eq!(allowed(&st, &route), strs(&[&format!("w,{ns}:fn"), &format!("{ns}q:g")]), "[{}]", be.name);
    }
}

async fn two_raw_entries_are_two_edges() {
    // guard
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let route = format!("{ns}:a");
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={ns}a:x,{ns}b:y")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_eq!(allowed(&st, &route), strs(&[&format!("{ns}a:x"), &format!("{ns}b:y")]), "[{}]", be.name);
    }
}

async fn the_slash_colon_spelling_is_recorded_canonical_and_deduplicated() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let want = strs(&[&format!("{ns}:x")]);
        for (i, spelling) in [format!("{ns}/:x"), format!("{ns}%2F%3Ax"), format!("/{ns}:x"), format!("{ns}:x,{ns}/:x")]
            .into_iter()
            .enumerate()
        {
            let route = format!("{ns}c{i}:a");
            let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={spelling}")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] calls={spelling}: {}", be.name, r.text);
            assert_eq!(allowed(&st, &route), want, "[{}] calls={spelling} records the canonical route, once", be.name);
        }
    }
}

async fn an_empty_calls_value_declares_none() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        for (i, v) in ["", ",,", "%20", "%20,%20"].into_iter().enumerate() {
            let route = format!("{ns}e{i}:a");
            let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={v}")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] calls={v:?}: {}", be.name, r.text);
            assert!(
                allowed(&st, &route).is_empty(),
                "[{}] calls={v:?} declares none: {:?}",
                be.name,
                allowed(&st, &route)
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encoded_comma_entries_colon_calls_cases() {
    crate::tests::test_support::run_async_cases!(
        an_encoded_comma_is_one_entry_and_a_raw_comma_splits,
        two_raw_entries_are_two_edges,
        the_slash_colon_spelling_is_recorded_canonical_and_deduplicated,
        an_empty_calls_value_declares_none,
    );
}

async fn an_entry_that_is_not_utf8_is_400_invalid_input() {
    let st = open(Arc::new(crate::store::MemStore::new()), None);
    let tok = token("alice");
    let ns = ns();
    let r = deploy(&st, &tok, &format!("verb={ns}:a&kind=action&calls={ns}x:y,%FF")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{}", r.text);
    assert!(
        st.store.deployments().expect("deployments").iter().all(|d| d.route != format!("{ns}:a")),
        "nothing was deployed"
    );
}

async fn the_bounds_apply_to_decoded_entries() {
    let st = open(Arc::new(crate::store::MemStore::new()), None);
    let tok = token("alice");
    let ns = ns();
    // 257 entries is over the cap (guard).
    let many: Vec<String> = (0..257).map(|i| format!("{ns}m{i}:v")).collect();
    let r = deploy(&st, &tok, &format!("verb={ns}:many&kind=action&calls={}", many.join(","))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "257 entries: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "257 entries: {}", r.text);
    // One entry over the route bound once decoded (1024 bytes by default); the commas inside it are `%2C`, so it is one entry.
    let long = format!("{ns}{}:v", "%2C".repeat(1100));
    let r = deploy(&st, &tok, &format!("verb={ns}:long&kind=action&calls={long}")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "a decoded entry over the bound: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{}", r.text);
    // An entry over the bound as sent (1200 raw bytes of `%41`) and under it decoded (400 bytes) is accepted,
    // stored decoded: the bound measures the decoded entry.
    let route = format!("{ns}:wide");
    let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={ns}{}:v", "%41".repeat(400))).await;
    assert_eq!(r.status, StatusCode::CREATED, "a raw-long, decoded-short entry: {}", r.text);
    assert_eq!(allowed(&st, &route), strs(&[&format!("{ns}{}:v", "A".repeat(400))]));
}

async fn a_function_declaring_a_pattern_is_still_invalid_call_graph_and_a_placeholder_entry_is_kept() {
    // guard
    let st = open(Arc::new(crate::store::MemStore::new()), None);
    let tok = token("alice");
    let ns = ns();
    let r = deploy(&st, &tok, &format!("verb={ns}:f&kind=function&calls=*:x")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-call-graph", "{}", r.text);
    let route = format!("{ns}:a");
    let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={ns}/%7Bx%7D:go")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(allowed(&st, &route), strs(&[&format!("{ns}/{{x}}:go")]));
}

/// An entry no call can match is refused whole, naming the entry. That no call can match it is shown beside each row:
/// its object path does not resolve whatever is deployed, or its verb name is one no definition may have.
async fn an_entry_no_call_can_match_is_400_invalid_input_and_deploys_nothing() {
    let registry = crate::registry::Registry::new();
    let st = open(Arc::new(crate::store::MemStore::new()), None);
    let tok = token("alice");
    let ns = ns();
    for (i, entry) in [
        format!("{ns}/../b:x"),
        format!("{ns}/./b:x"),
        format!("{ns}/@shared:x"),
        format!("@shared/{ns}:x"),
        format!("{ns}:Bad-name"),
        format!("{ns}:"),
        format!("{ns}:a:B"),
        format!("{ns}/b"),
        "!!".to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let (path, verb) = crate::wasm_exec::split_route(&entry);
        let unresolvable = !path.is_empty()
            && matches!(
                crate::wasm_exec::resolve_route_def(&registry, path, "x"),
                Err(crate::wasm_exec::InvokeError::NotFound)
            );
        assert!(unresolvable || !crate::wasm_exec::is_verb_name(verb), "{entry}: a call could match it");
        let route = format!("{ns}n{i}:a");
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={ns}:ok,{entry}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "calls={entry}: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "calls={entry}: {}", r.text);
        assert!(r.json["detail"].as_str().is_some_and(|d| d.contains(&format!("'{entry}'"))), "{}", r.text);
        assert!(st.store.deployments().expect("deployments").iter().all(|d| d.route != route), "{entry} deployed");
    }
    // Guards: an unbound verb in both spellings, and a name outside the usual characters.
    for (i, entry) in
        [":x".to_string(), "x".to_string(), format!("{ns}%20b/..c:x"), format!("{ns}/a@b:x")].into_iter().enumerate()
    {
        let r = deploy(&st, &tok, &format!("verb={ns}g{i}:a&kind=action&calls={entry}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "calls={entry}: {}", r.text);
        assert_eq!(r.json["warnings"].to_string().matches("names one object").count(), 0, "{entry}: {}", r.text);
    }
}

/// A `{…}` segment in an entry names the object called that, so the deploy says it is no pattern.
async fn an_entry_with_a_placeholder_segment_warns_that_it_names_one_object() {
    let st = open(Arc::new(crate::store::MemStore::new()), None);
    let tok = token("alice");
    let ns = ns();
    let warned = |r: &R| -> Vec<String> {
        let all = r.json["warnings"].as_array().expect("warnings");
        all.iter().filter_map(|w| w.as_str()).filter(|w| w.contains("names one object")).map(String::from).collect()
    };
    for (i, kind) in ["action", "function"].into_iter().enumerate() {
        let q =
            format!("verb={ns}w{i}:a&kind={kind}&calls={ns}/%7Bid%7D:go,{ns}/%7Bid%7D/:go,{ns}/1:go,{ns}/a%7Bb%7D:go");
        let r = deploy(&st, &tok, &q).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let w = warned(&r);
        assert_eq!(w.len(), 1, "one for the one placeholder entry: {}", r.text);
        assert!(w[0].contains(&format!("'{ns}/{{id}}:go'")) && w[0].contains("'*:go'"), "{}", w[0]);
    }
    // Many of them: the first eight are named, the rest counted.
    let many = (0..20).map(|i| format!("{ns}/%7Bp{i}%7D:go")).collect::<Vec<_>>().join(",");
    let r = deploy(&st, &tok, &format!("verb={ns}m:a&kind=action&calls={many}")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(warned(&r).len(), 8, "{}", r.text);
    assert!(r.text.contains("12 more calls entries"), "{}", r.text);
}

/// A pattern in the alias spelling `*/:x` is the pattern `*:x`: a function declaring it is refused, and an
/// action records and keeps it as `*:x`.
async fn a_pattern_in_the_alias_spelling_is_the_pattern() {
    let st = open(Arc::new(crate::store::MemStore::new()), None);
    let tok = token("alice");
    let ns = ns();
    let r = deploy(&st, &tok, &format!("verb={ns}:f&kind=function&calls=*/:x")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-call-graph", "{}", r.text);
    let route = format!("{ns}:a");
    let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls=*/:x")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(allowed(&st, &route), strs(&["*:x"]));
    assert_eq!(action_calls(&st, &route), strs(&["*:x"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_utf8_apply_declaring_alias_cases() {
    crate::tests::test_support::run_async_cases!(
        an_entry_that_is_not_utf8_is_400_invalid_input,
        the_bounds_apply_to_decoded_entries,
        a_function_declaring_a_pattern_is_still_invalid_call_graph_and_a_placeholder_entry_is_kept,
        an_entry_no_call_can_match_is_400_invalid_input_and_deploys_nothing,
        an_entry_with_a_placeholder_segment_warns_that_it_names_one_object,
        a_pattern_in_the_alias_spelling_is_the_pattern,
    );
}

// ---- B. recording -----------------------------------------------------------------------------------------

async fn a_function_records_no_action_edge_and_an_action_records_the_edges_that_are_not_functions() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (f, act, fcaller, a) =
            (format!("{ns}f:run"), format!("{ns}u:run"), format!("{ns}fc:run"), format!("{ns}a:run"));
        for (route, kind) in [(&f, "function"), (&act, "action")] {
            let r = deploy(&st, &tok, &format!("verb={route}&kind={kind}")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] setup {route}: {}", be.name, r.text);
        }
        // guard: a function's edges are all function calls.
        let r = deploy(&st, &tok, &format!("verb={fcaller}&kind=function&calls={f},{ns}future:run")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert!(action_calls(&st, &fcaller).is_empty(), "[{}] a function records no action edge", be.name);

        // An action: function target -> function call; action target, undeployed target, pattern -> action call.
        let absent = format!("{ns}absent:run");
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={f},{act},{absent},*:go")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_eq!(action_calls(&st, &a), strs(&[&act, &absent, "*:go"]), "[{}] the recorded action edges", be.name);
        assert_eq!(
            allowed(&st, &a),
            strs(&[&f, &act, &absent, "*:go"]),
            "[{}] every declared edge stays declared",
            be.name
        );
    }
}

/// The two ways a target changes kind under a recorded edge, with the caller written while the target
/// is `before` and the target then redeployed as `after`.
async fn flip(st: &Arc<AppState>, tok: &str, target: &str, kind: &str) {
    let r = deploy(st, tok, &format!("verb={target}&kind={kind}")).await;
    assert_eq!(r.status, StatusCode::CREATED, "flip {target} to {kind}: {}", r.text);
}

async fn a_policy_or_properties_write_keeps_the_kinds_and_a_code_write_records_them_again() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        for (before, after) in [("function", "action"), ("action", "function")] {
            let (t, a) = (format!("{ns}{before}t:run"), format!("{ns}{before}a:run"));
            flip(&st, &tok, &t, before).await;
            let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
            let recorded = if before == "action" { strs(&[&t]) } else { Vec::new() };
            assert_eq!(action_calls(&st, &a), recorded, "[{}] written while the target is a {before}", be.name);

            flip(&st, &tok, &t, after).await;
            let r = send(
                &st,
                "PUT",
                &format!("/act/{a}/policy"),
                &tok,
                "application/json",
                br#"{"execute":["public"]}"#.to_vec(),
            )
            .await;
            assert!(r.status.is_success(), "[{}] policy: {} {}", be.name, r.status, r.text);
            assert_eq!(
                action_calls(&st, &a),
                recorded,
                "[{}] a policy write keeps the kinds ({before} -> {after})",
                be.name
            );
            let r = send(
                &st,
                "PUT",
                &format!("/act/{a}/props"),
                &tok,
                "application/json",
                br#"{"dataProperties":[{"name":"ok"}]}"#.to_vec(),
            )
            .await;
            assert!(r.status.is_success(), "[{}] props: {} {}", be.name, r.status, r.text);
            assert_eq!(
                action_calls(&st, &a),
                recorded,
                "[{}] a properties write keeps the kinds ({before} -> {after})",
                be.name
            );

            // A code write records the edge again against the target as it is now.
            let r = send(&st, "PUT", &format!("/act/{a}/code"), &tok, "application/wasm", other_wasm()).await;
            assert!(r.status.is_success(), "[{}] code: {} {}", be.name, r.status, r.text);
            let now = if after == "action" { strs(&[&t]) } else { Vec::new() };
            assert_eq!(action_calls(&st, &a), now, "[{}] a code write records again ({before} -> {after})", be.name);

            // So does a redeploy through POST /act/modules.
            flip(&st, &tok, &t, before).await;
            let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
            assert_eq!(action_calls(&st, &a), recorded, "[{}] a redeploy records again", be.name);
        }
    }
}

async fn a_rollback_records_the_kinds_again() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (t, a) = (format!("{ns}t:run"), format!("{ns}a:run"));
        flip(&st, &tok, &t, "function").await;
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let first = record(&st, &a).sha256;
        let r = send(&st, "PUT", &format!("/act/{a}/code"), &tok, "application/wasm", other_wasm()).await;
        assert!(r.status.is_success(), "[{}] replace: {}", be.name, r.text);
        flip(&st, &tok, &t, "action").await;
        assert!(
            action_calls(&st, &a).is_empty(),
            "[{}] control: the replace recorded the function edge before the flip",
            be.name
        );
        let r = send(
            &st,
            "POST",
            &format!("/act/{a}/rollback"),
            &tok,
            "application/json",
            json!({ "sha256": first }).to_string().into_bytes(),
        )
        .await;
        assert!(r.status.is_success(), "[{}] rollback: {} {}", be.name, r.status, r.text);
        assert_eq!(record(&st, &a).sha256, first, "[{}] rolled back", be.name);
        assert_eq!(
            action_calls(&st, &a),
            strs(&[&t]),
            "[{}] a rollback records the edge against the target as it is now",
            be.name
        );
    }
}

/// Rewrite one stored record through its JSON and open a host over the store, as a restart would.
fn plant(store: &Arc<dyn Store>, route: &str, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Arc<AppState> {
    let rec = store.deployments().expect("deployments").into_iter().find(|r| r.route == route).expect("record");
    let mut v = serde_json::to_value(rec).expect("json");
    edit(v.as_object_mut().expect("object"));
    let rec: DeploymentRecord = serde_json::from_value(v).expect("record");
    store.put_deployment(&rec).expect("put");
    open(store.clone(), None)
}

async fn a_record_without_recorded_kinds_reads_as_all_function_calls() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (t, a) = (format!("{ns}t:run"), format!("{ns}a:run"));
        flip(&st, &tok, &t, "action").await;
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let st = plant(&be.store, &a, |m| {
            m.remove("action_calls");
        });
        assert_eq!(
            call_graph(&st, &tok, &a).await,
            vec![edge(&t, "function")],
            "[{}] a record from before the member exists is all function calls",
            be.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_records_properties_kinds_cases() {
    crate::tests::test_support::run_async_cases!(
        a_function_records_no_action_edge_and_an_action_records_the_edges_that_are_not_functions,
        a_policy_or_properties_write_keeps_the_kinds_and_a_code_write_records_them_again,
        a_rollback_records_the_kinds_again,
        a_record_without_recorded_kinds_reads_as_all_function_calls,
    );
}

async fn a_recorded_name_that_is_not_declared_is_ignored_and_a_function_record_loads_empty() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (t, a, f, fc) = (format!("{ns}t:run"), format!("{ns}a:run"), format!("{ns}f:run"), format!("{ns}fc:run"));
        flip(&st, &tok, &t, "action").await;
        flip(&st, &tok, &f, "function").await;
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let r = deploy(&st, &tok, &format!("verb={fc}&kind=function&calls={f}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);

        // An undeclared name in the member labels nothing: `t` is still not an action edge.
        let st = plant(&be.store, &a, |m| {
            m.insert("action_calls".into(), json!([format!("{ns}undeclared:x")]));
        });
        assert_eq!(
            call_graph(&st, &tok, &a).await,
            vec![edge(&t, "function")],
            "[{}] only a declared edge can be labelled",
            be.name
        );
        // A function record carrying the member loads with none (guard).
        let st = plant(&be.store, &fc, |m| {
            m.insert("action_calls".into(), json!([f.clone()]));
        });
        assert_eq!(
            call_graph(&st, &tok, &fc).await,
            vec![edge(&f, "function")],
            "[{}] a function's edges are function calls",
            be.name
        );
    }
}

async fn a_native_verbs_edges_follow_its_own_kind_not_the_registry() {
    use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let t = ns();
    let policy = crate::policy::Policy {
        owner: "alice".to_string(),
        read: vec![crate::policy::Subject::Public],
        execute: vec![crate::policy::Subject::Public],
        write: vec![crate::policy::Subject::Owner],
    };
    let h: NativeHandler = Arc::new(|_| Ok(b"ok".to_vec()));
    let spec = |kind, calls: &[&str]| {
        let mut s = NativeVerbSpec::new(kind, policy.clone());
        s.granted_compose = true;
        s.allowed_calls = calls.iter().map(|c| c.to_string()).collect();
        s
    };
    exec.register_native_verb(&format!("{t}nv:fn"), spec(VerbKind::Function, &[]), h.clone());
    exec.register_native_verb(&format!("{t}nv:act"), spec(VerbKind::Action, &[]), h.clone());
    exec.register_native_verb(&format!("{t}nv:calls-fn"), spec(VerbKind::Action, &[&format!("{t}nv:fn")]), h.clone());
    exec.register_native_verb(&format!("{t}nv:fcalls"), spec(VerbKind::Function, &[&format!("{t}nv:fn")]), h);
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let tok = token("alice");
    // Natives have no write to record at, so a native action's edges are action calls even to a function (guard for the function caller).
    assert_eq!(call_graph(&st, &tok, &format!("{t}nv:calls-fn")).await, vec![edge(&format!("{t}nv:fn"), "action")]);
    assert_eq!(call_graph(&st, &tok, &format!("{t}nv:fcalls")).await, vec![edge(&format!("{t}nv:fn"), "function")]);
}

// ---- D. discovery shows the recorded kind -----------------------------------------------------------------

async fn call_graph_keeps_the_recorded_kind_across_a_flip_until_the_caller_is_written_again() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (t, a) = (format!("{ns}t:run"), format!("{ns}a:run"));
        flip(&st, &tok, &t, "function").await;
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_eq!(call_graph(&st, &tok, &a).await, vec![edge(&t, "function")], "[{}] control", be.name);

        flip(&st, &tok, &t, "action").await;
        assert_eq!(
            call_graph(&st, &tok, &a).await,
            vec![edge(&t, "function")],
            "[{}] the recorded kind, not the target's current one",
            be.name
        );
        let again = open(be.store.clone(), None);
        assert_eq!(
            call_graph(&again, &tok, &a).await,
            vec![edge(&t, "function")],
            "[{}] a restart reads the kind, it does not recompute it",
            be.name
        );

        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_eq!(
            call_graph(&st, &tok, &a).await,
            vec![edge(&t, "action")],
            "[{}] writing the caller records the current kind",
            be.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_name_verbs_keeps_cases() {
    crate::tests::test_support::run_async_cases!(
        a_recorded_name_that_is_not_declared_is_ignored_and_a_function_record_loads_empty,
        a_native_verbs_edges_follow_its_own_kind_not_the_registry,
        call_graph_keeps_the_recorded_kind_across_a_flip_until_the_caller_is_written_again,
    );
}

async fn a_recorded_action_edge_stays_an_action_when_the_target_becomes_a_function() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (t, a) = (format!("{ns}t:run"), format!("{ns}a:run"));
        flip(&st, &tok, &t, "action").await;
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        flip(&st, &tok, &t, "function").await;
        assert_eq!(call_graph(&st, &tok, &a).await, vec![edge(&t, "action")], "[{}]", be.name);
    }
}

// ---- C. runtime (JavaScript verbs, in-process) ------------------------------------------------------------

const T_FN: &str = r#"function invoke(i){ return "t-fn-ran"; }"#;
const T_ACT: &str = r#"function invoke(i){ obj.set("ran", "marker-yes"); return "t-act-ran"; }"#;

fn caller_src(target: &str) -> String {
    format!(r#"function invoke(i){{ return compose("{target}", "{{}}"); }}"#)
}

struct Rig {
    st: Arc<AppState>,
    tok: String,
    t: String,
    a: String,
    be: &'static str,
}

impl Rig {
    async fn post(&self, route: &str) -> R {
        send(&self.st, "POST", &format!("/act/{route}"), &self.tok, "application/json", b"{}".to_vec()).await
    }

    /// The target's bound object holds the marker only if the action target ran.
    async fn target_wrote(&self) -> bool {
        let obj = self.t.split(':').next().unwrap_or("");
        let r = send(&self.st, "GET", &format!("/act/{obj}"), &self.tok, "application/json", Vec::new()).await;
        r.text.contains("marker-yes")
    }

    async fn assert_stale_refused(&self, what: &str) {
        let r = self.post(&self.a).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {what}: {}", self.be, r.text);
        assert!(r.text.contains("forbidden-side-effect"), "[{}] {what}: {}", self.be, r.text);
        assert!(
            r.text.contains(&self.a) && r.text.contains(&self.t),
            "[{}] {what}: the detail names both verbs: {}",
            self.be,
            r.text
        );
        assert!(!r.text.contains("t-act-ran"), "[{}] {what}: the target must not run: {}", self.be, r.text);
        assert!(!self.target_wrote().await, "[{}] {what}: the target must not have written", self.be);
    }

    async fn assert_runs(&self, expect: &str, what: &str) {
        let r = self.post(&self.a).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {what}: {}", self.be, r.text);
        assert!(r.text.contains(expect), "[{}] {what}: {}", self.be, r.text);
    }

    async fn deploy_a(&self, calls: &str) -> R {
        deploy_js(&self.st, &self.tok, &self.a, "action", calls, &caller_src(&self.t)).await
    }

    async fn flip_to_action(&self) {
        let r = deploy_js(&self.st, &self.tok, &self.t, "action", "", T_ACT).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] flip: {}", self.be, r.text);
    }
}

/// T deployed as a function, A as an action calling it, then T redeployed as an action.
async fn stale(be: &'static str, store: Arc<dyn Store>, js: &str, calls: impl Fn(&str) -> String) -> Rig {
    let st = open(store, Some(js));
    let ns = ns();
    let rig = Rig { st, tok: token("alice"), t: format!("{ns}t:run"), a: format!("{ns}a:run"), be };
    let r = deploy_js(&rig.st, &rig.tok, &rig.t, "function", "", T_FN).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{be}] setup T: {}", r.text);
    let r = rig.deploy_a(&calls(&rig.t)).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{be}] setup A: {}", r.text);
    rig.assert_runs("t-fn-ran", "control: the call runs while the target is a function").await;
    rig
}

async fn a_function_edge_whose_target_became_an_action_is_refused_and_the_target_does_not_run() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let rig = stale(be.name, be.store.clone(), &js, |t| t.to_string()).await;
        rig.flip_to_action().await;
        rig.assert_stale_refused("after the target flipped").await;
        // Writing the caller again records the edge as an action call; the target then runs.
        let r = rig.deploy_a(&rig.t).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        rig.assert_runs("t-act-ran", "after the caller was deployed again").await;
        assert!(
            rig.target_wrote().await,
            "[{}] control: the intercept is real, the action target writes when admitted",
            be.name
        );
    }
}

async fn a_code_write_to_the_caller_records_the_edge_again_and_a_policy_write_does_not() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let rig = stale(be.name, be.store.clone(), &js, |t| t.to_string()).await;
        rig.flip_to_action().await;
        rig.assert_stale_refused("after the flip").await;
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{}/policy", rig.a),
            &rig.tok,
            "application/json",
            br#"{"execute":["public"]}"#.to_vec(),
        )
        .await;
        assert!(r.status.is_success(), "[{}] policy: {}", be.name, r.text);
        rig.assert_stale_refused("after a policy write on the caller").await;
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{}/code", rig.a),
            &rig.tok,
            "text/javascript",
            caller_src(&rig.t).into_bytes(),
        )
        .await;
        assert!(r.status.is_success(), "[{}] code: {}", be.name, r.text);
        rig.assert_runs("t-act-ran", "after PUT :code on the caller").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_action_edge_write_cases() {
    crate::tests::test_support::run_async_cases!(
        a_recorded_action_edge_stays_an_action_when_the_target_becomes_a_function,
        a_function_edge_whose_target_became_an_action_is_refused_and_the_target_does_not_run,
        a_code_write_to_the_caller_records_the_edge_again_and_a_policy_write_does_not,
    );
}

async fn a_rollback_of_the_caller_records_the_edge_again() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let rig = stale(be.name, be.store.clone(), &js, |t| t.to_string()).await;
        let first = record(&rig.st, &rig.a);
        let r = send(
            &rig.st,
            "PUT",
            &format!("/act/{}/code", rig.a),
            &rig.tok,
            "text/javascript",
            format!("{} // v2", caller_src(&rig.t)).into_bytes(),
        )
        .await;
        assert!(r.status.is_success(), "[{}] v2: {}", be.name, r.text);
        rig.flip_to_action().await;
        rig.assert_stale_refused("after the flip").await;
        let r = send(&rig.st, "POST", &format!("/act/{}/rollback", rig.a), &rig.tok, "application/json", json!({ "sha256": first.sha256, "sourceSha256": first.source_sha256, "sourceMediaType": first.source_media_type }).to_string().into_bytes()).await;
        assert!(r.status.is_success(), "[{}] rollback: {} {}", be.name, r.status, r.text);
        rig.assert_runs("t-act-ran", "after the rollback").await;
    }
}

async fn an_exact_edge_beats_a_pattern_that_also_matches() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let rig = stale(be.name, be.store.clone(), &js, |t| format!("{t},*:run")).await;
        rig.flip_to_action().await;
        rig.assert_stale_refused("T and *:run declared, T flipped").await;
    }
}

async fn a_pattern_only_edge_reaches_an_action() {
    // guard: the pattern admits actions and the exact-edge rule does not touch it.
    let Some(js) = runner() else { return };
    for be in backends() {
        let rig = stale(be.name, be.store.clone(), &js, |_| "*:run".to_string()).await;
        rig.flip_to_action().await;
        rig.assert_runs("t-act-ran", "a pattern-admitted call to an action").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_caller_edge_reaches_cases() {
    crate::tests::test_support::run_async_cases!(
        a_rollback_of_the_caller_records_the_edge_again,
        an_exact_edge_beats_a_pattern_that_also_matches,
        a_pattern_only_edge_reaches_an_action,
    );
}

async fn an_action_edge_whose_target_became_a_function_is_allowed() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let st = open(be.store.clone(), Some(&js));
        let ns = ns();
        let rig = Rig { st, tok: token("alice"), t: format!("{ns}t:run"), a: format!("{ns}a:run"), be: be.name };
        rig.flip_to_action().await;
        let r = rig.deploy_a(&rig.t).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        assert_eq!(
            action_calls(&rig.st, &rig.a),
            strs(&[&rig.t]),
            "[{}] the edge was recorded as an action call",
            be.name
        );
        let r = deploy_js(&rig.st, &rig.tok, &rig.t, "function", "", T_FN).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        rig.assert_runs("t-fn-ran", "a reverse flip narrows the target and stays allowed").await;
    }
}

async fn a_record_without_recorded_kinds_refuses_a_call_to_an_action() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let st = open(be.store.clone(), Some(&js));
        let ns = ns();
        let rig = Rig { st, tok: token("alice"), t: format!("{ns}t:run"), a: format!("{ns}a:run"), be: be.name };
        rig.flip_to_action().await;
        let r = rig.deploy_a(&rig.t).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let st = plant(&be.store, &rig.a, |m| {
            m.remove("action_calls");
        });
        crate::bootstrap::bootstrap_js_runner(&st, &js);
        let rig = Rig { st, ..rig };
        rig.assert_stale_refused("a record from before the member exists").await;
    }
}

async fn a_reown_keeps_the_recorded_kinds() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        let (t, a) = (format!("{ns}t:run"), format!("{ns}a:run"));
        flip(&st, &tok, &t, "function").await;
        let r = deploy(&st, &tok, &format!("verb={a}&kind=action&calls={t}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        flip(&st, &tok, &t, "action").await;
        let moved = st.exec.reown(&a, "alice", "bob");
        assert!(matches!(moved, Some(Ok(_))), "[{}] reown: {:?}", be.name, moved.map(|r| r.map(|_| ())));
        assert_eq!(record(&st, &a).owner, "bob", "[{}] control: the verb moved", be.name);
        assert!(
            action_calls(&st, &a).is_empty(),
            "[{}] a reown does not record the edge against the target as it is now",
            be.name
        );
        assert_eq!(
            call_graph(&st, &token("bob"), &a).await,
            vec![edge(&t, "function")],
            "[{}] the loaded kinds are the recorded ones",
            be.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_edge_without_keeps_cases() {
    crate::tests::test_support::run_async_cases!(
        an_action_edge_whose_target_became_a_function_is_allowed,
        a_record_without_recorded_kinds_refuses_a_call_to_an_action,
        a_reown_keeps_the_recorded_kinds,
    );
}

async fn an_accessors_composed_call_over_a_stale_edge_is_refused_and_bare_path_dispatch_is_not() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let st = open(be.store.clone(), Some(&js));
        let tok = token("alice");
        let ns = ns();
        let (t, obj) = (format!("{ns}t:run"), format!("{ns}acc"));
        let r = deploy_js(&st, &tok, &t, "function", "", T_FN).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup T: {}", be.name, r.text);
        let src = caller_src(&t);
        let plain = format!("{ns}plain");
        let r = deploy_js(&st, &tok, &format!("{obj}:set"), "action", &t, &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup accessor: {}", be.name, r.text);
        let r = deploy_js(&st, &tok, &format!("{plain}:set"), "action", "", r#"function invoke(i){ return "plain"; }"#)
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup plain accessor: {}", be.name, r.text);
        let put = |o: &str| format!("/act/{o}");
        let r = send(&st, "PATCH", &put(&obj), &tok, "application/json", b"{}".to_vec()).await;
        assert!(
            r.status.is_success() && r.text.contains("t-fn-ran"),
            "[{}] control: the accessor composes the function: {} {}",
            be.name,
            r.status,
            r.text
        );

        let r = deploy_js(&st, &tok, &t, "action", "", T_ACT).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] flip: {}", be.name, r.text);
        let r = send(&st, "PATCH", &put(&obj), &tok, "application/json", b"{}".to_vec()).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "[{}] the accessor's composed call is refused: {}",
            be.name,
            r.text
        );
        assert!(r.text.contains("forbidden-side-effect"), "[{}] {}", be.name, r.text);
        let r = send(&st, "PATCH", &put(&plain), &tok, "application/json", b"{}".to_vec()).await;
        assert!(
            r.status.is_success() && r.text.contains("plain"),
            "[{}] the dispatch itself has no edge: {} {}",
            be.name,
            r.status,
            r.text
        );
    }
}

async fn a_natives_edges_do_not_depend_on_the_registry_it_registers_into() {
    // The parent registers natives after loading the store and every isolation worker does the same
    // against its own registry, so the kinds must not be read from it.
    use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
    let policy = crate::policy::Policy {
        owner: "alice".to_string(),
        read: vec![crate::policy::Subject::Public],
        execute: vec![crate::policy::Subject::Public],
        write: vec![crate::policy::Subject::Owner],
    };
    let h: NativeHandler = Arc::new(|_| Ok(b"ok".to_vec()));
    let t = ns();
    let mut graphs = Vec::new();
    for target_kind in [VerbKind::Function, VerbKind::Action] {
        let exec = WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor");
        exec.register_native_verb(
            &format!("{t}nv:target"),
            NativeVerbSpec::new(target_kind, policy.clone()),
            h.clone(),
        );
        let mut s = NativeVerbSpec::new(VerbKind::Action, policy.clone());
        s.granted_compose = true;
        s.allowed_calls = [format!("{t}nv:target")].into_iter().collect();
        exec.register_native_verb(&format!("{t}nv:caller"), s, h.clone());
        let st = crate::tests::http_tests::mk_state(
            Arc::new(exec),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        );
        graphs.push(call_graph(&st, &token("alice"), &format!("{t}nv:caller")).await);
    }
    assert_eq!(graphs[0], graphs[1], "the same edge kind whatever the target was when the native registered");
    assert_eq!(graphs[0], vec![edge(&format!("{t}nv:target"), "action")]);
}

/// A scheme-qualified entry names no verb on this host: it is refused whole and nothing is deployed.
async fn a_calls_entry_with_a_url_scheme_is_400_invalid_input_and_deploys_nothing() {
    for be in backends_own_db().await {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let ns = ns();
        for (i, entry) in
            ["https://other.example/act/a:b", "http://other.example/a:b", "ftp://h/a:b"].into_iter().enumerate()
        {
            let route = format!("{ns}u{i}:a");
            let before = st.store.deployments().expect("deployments").len();
            let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={entry}")).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] calls={entry}: {}", be.name, r.text);
            assert_eq!(r.json["restact_code"], "invalid-input", "[{}] calls={entry}: {}", be.name, r.text);
            assert_eq!(
                st.store.deployments().expect("deployments").len(),
                before,
                "[{}] calls={entry} deployed nothing",
                be.name
            );
        }
        // Guard: the scheme refusal is about `://`, so an ordinary entry beside it still deploys.
        let route = format!("{ns}ok:a");
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action&calls={ns}x:y")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accessors_composed_edges_entry_cases() {
    crate::tests::test_support::run_async_cases!(
        an_accessors_composed_call_over_a_stale_edge_is_refused_and_bare_path_dispatch_is_not,
        a_natives_edges_do_not_depend_on_the_registry_it_registers_into,
        a_calls_entry_with_a_url_scheme_is_400_invalid_input_and_deploys_nothing,
    );
}

/// A path that is not valid UTF-8 once decoded is the client's mistake and answers a JSON problem,
/// never the extractor's plain-text rejection.
async fn a_non_utf8_object_path_is_a_400_invalid_input_problem_on_get_and_put() {
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let n = ns();
        for (method, body) in [("GET", Vec::new()), ("PUT", b"{\"k\":\"v\"}".to_vec())] {
            let r = send(&st, method, &format!("/act/{n}%FF"), &tok, "application/json", body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] {method}: {}", be.name, r.text);
            assert_eq!(
                r.json["restact_code"], "invalid-input",
                "[{}] {method} answers a problem body, got: {}",
                be.name, r.text
            );
        }
    }
}

/// The routes that take an id in the path refuse one that is not valid UTF-8 the same way, for every method.
async fn a_non_utf8_item_id_is_a_400_invalid_input_problem() {
    let st = open(backends()[0].store.clone(), None);
    let tok = token(&uniq("alice"));
    for (path, methods) in [
        ("/operations", &["GET", "DELETE"][..]),
        ("/act/schedules", &["GET", "DELETE"]),
        ("/act/subscriptions", &["GET", "DELETE"]),
        ("/act/tokens/grants", &["GET", "PATCH", "DELETE"]),
    ] {
        for method in methods {
            for (id, status, code) in
                [("x%FF", StatusCode::BAD_REQUEST, "invalid-input"), ("none-such", StatusCode::NOT_FOUND, "not-found")]
            {
                let what = format!("{method} {path}/{id}");
                let body = if *method == "PATCH" { b"{}".to_vec() } else { Vec::new() };
                let req = Request::builder()
                    .method(*method)
                    .uri(format!("{path}/{id}"))
                    .header(header::HOST, "localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::from(body))
                    .expect("request");
                let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                assert_eq!(resp.status(), status, "{what}");
                if path.contains("/tokens/") {
                    let cache = resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok());
                    assert_eq!(cache, Some("no-store"), "{what}");
                }
                let ct = resp.headers().get(header::CONTENT_TYPE).cloned();
                assert_eq!(ct.as_ref().and_then(|v| v.to_str().ok()), Some("application/problem+json"), "{what}");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                let json: Value = serde_json::from_slice(&bytes).expect("a problem body");
                assert_eq!(json["restact_code"], code, "{what}: {json}");
            }
        }
    }
}

/// The `verb=` route is decoded strictly like `calls`: an invalid byte is refused, not turned into U+FFFD.
async fn a_verb_route_that_is_not_utf8_is_400_invalid_input_and_deploys_nothing() {
    for be in backends_own_db().await {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let n = ns();
        let before = st.store.deployments().expect("deployments").len();
        let r = deploy(&st, &tok, &format!("verb={n}%FF:x&kind=action")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] {}", be.name, r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "[{}] {}", be.name, r.text);
        assert_eq!(st.store.deployments().expect("deployments").len(), before, "[{}] deployed nothing", be.name);
    }
}

// ---- E. a scheme-qualified route or path is outside the grammar wherever it appears ------------------------

const SCHEME_FORMS: [&str; 3] = ["https://x/y", "HTTPS://x/y", "hTtP://x/y"];

/// A composition target that begins with a scheme runs nothing, with the verb name it is declared by
/// (a `*:go` pattern) or without one.
async fn a_scheme_qualified_compose_target_is_refused_and_runs_nothing() {
    let Some(js) = runner() else { return };
    for be in backends() {
        let st = open(be.store.clone(), Some(&js));
        let tok = token("alice");
        let ns = ns();
        let t = format!("{ns}t:go");
        let r = deploy_js(&st, &tok, &t, "function", "", T_FN).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup T: {}", be.name, r.text);
        let a = format!("{ns}a:run");
        let r = deploy_js(&st, &tok, &a, "action", "*:go", &caller_src(&t)).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup A: {}", be.name, r.text);
        let r = send(&st, "POST", &format!("/act/{a}"), &tok, "application/json", b"{}".to_vec()).await;
        assert!(
            r.status.is_success() && r.text.contains("t-fn-ran"),
            "[{}] control: the pattern admits a real target: {} {}",
            be.name,
            r.status,
            r.text
        );
        for form in SCHEME_FORMS {
            for target in [format!("{form}:go"), form.to_string()] {
                let b = format!("{ns}b:run");
                let r = deploy_js(&st, &tok, &b, "action", "*:go", &caller_src(&target)).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{}] setup B: {}", be.name, r.text);
                let r = send(&st, "POST", &format!("/act/{b}"), &tok, "application/json", b"{}".to_vec()).await;
                assert!(
                    !r.status.is_success(),
                    "[{}] compose({target}) was admitted: {} {}",
                    be.name,
                    r.status,
                    r.text
                );
                assert!(!r.text.contains("t-fn-ran"), "[{}] compose({target}) ran a verb: {}", be.name, r.text);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_utf8_route_qualified_cases() {
    crate::tests::test_support::run_async_cases!(
        a_non_utf8_object_path_is_a_400_invalid_input_problem_on_get_and_put,
        a_non_utf8_item_id_is_a_400_invalid_input_problem,
        a_verb_route_that_is_not_utf8_is_400_invalid_input_and_deploys_nothing,
        a_scheme_qualified_compose_target_is_refused_and_runs_nothing,
    );
}

/// `get-at`, `set-at`, `shape-at` and `query` treat a path that begins with a scheme exactly as they
/// treat `a//b`, the other path outside the grammar: a read finds nothing, a write is refused, a query
/// prefix fails the call as `invalid-input` (a trap, so it takes its own invocation).
async fn a_scheme_qualified_object_path_is_refused_by_the_object_capability() {
    let Some(js) = runner() else { return };
    let src = format!(
        r#"function invoke(i){{
            var inp = typeof i === "string" ? JSON.parse(i) : i;
            if (inp && inp.q !== undefined) {{ return JSON.stringify(obj.query({{prefix: inp.q}}).objects.length); }}
            var out = {{}};
            var forms = {};
            forms.forEach(function(p){{
                var t = function(f){{ try {{ return JSON.stringify(f()) || "none"; }} catch(e) {{ return "refused"; }} }};
                out[p] = [t(function(){{ return obj.getAt(p, "k"); }}), t(function(){{ return obj.setAt(p, "k", "v"); }}), t(function(){{ return obj.shapeAt(p); }})];
            }});
            return JSON.stringify(out);
        }}"#,
        serde_json::to_string(&[SCHEME_FORMS.as_slice(), &["a//b"]].concat()).expect("forms")
    );
    for be in backends() {
        let st = open(be.store.clone(), Some(&js));
        let tok = token("alice");
        let probe = format!("{}p:probe", ns());
        let r = deploy_js(&st, &tok, &probe, "action", "", &src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let r = send(&st, "POST", &format!("/act/{probe}"), &tok, "application/json", b"{}".to_vec()).await;
        assert!(r.status.is_success(), "[{}] {} {}", be.name, r.status, r.text);
        let got: Value = serde_json::from_str(r.json.as_str().unwrap_or(&r.text))
            .unwrap_or_else(|_| panic!("[{}] probe answer: {}", be.name, r.text));
        assert_eq!(got["a//b"][1], "refused", "[{}] control: a write outside the grammar is refused: {got}", be.name);
        for form in SCHEME_FORMS {
            assert_eq!(got[form], got["a//b"], "[{}] {form} differs from the out-of-grammar control: {got}", be.name);
            let q = serde_json::to_vec(&json!({ "q": format!("{form}/") })).expect("body");
            let r = send(&st, "POST", &format!("/act/{probe}"), &tok, "application/json", q).await;
            assert_eq!(
                r.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "[{}] query prefix {form}/: {} {}",
                be.name,
                r.status,
                r.text
            );
            assert_eq!(r.json["restact_code"], "invalid-input", "[{}] query prefix {form}/: {}", be.name, r.text);
        }
    }
}

/// A `readers:` matcher whose path begins with a scheme is not a path: the policy write is 400.
async fn a_scheme_qualified_readers_matcher_is_400_invalid_input() {
    for form in SCHEME_FORMS {
        assert!(
            crate::policy::Subject::try_parse_verb(&format!("readers:{form}")).is_none(),
            "{form} parsed as a readers path"
        );
    }
    for be in backends() {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        let route = format!("{}r:run", ns());
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        for form in SCHEME_FORMS {
            let body = json!({"execute": [format!("readers:{form}")]}).to_string().into_bytes();
            let r = send(&st, "PUT", &format!("/act/{route}/policy"), &tok, "application/json", body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] readers:{form}: {}", be.name, r.text);
            assert_eq!(r.json["restact_code"], "invalid-input", "[{}] readers:{form}: {}", be.name, r.text);
        }
    }
}

/// The `verb=` route of a deploy is judged as the other route sites are.
async fn a_scheme_qualified_deploy_route_is_refused_and_deploys_nothing() {
    for be in backends_own_db().await {
        let st = open(be.store.clone(), None);
        let tok = token("alice");
        for form in SCHEME_FORMS {
            for route in [format!("{form}:go"), form.to_string()] {
                let before = st.store.deployments().expect("deployments").len();
                let r = deploy(&st, &tok, &format!("verb={route}&kind=action")).await;
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] verb={route}: {}", be.name, r.text);
                assert_eq!(r.json["restact_code"], "invalid-input", "[{}] verb={route}: {}", be.name, r.text);
                assert_eq!(
                    st.store.deployments().expect("deployments").len(),
                    before,
                    "[{}] verb={route} deployed something",
                    be.name
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scheme_qualified_object_readers_deploy_cases() {
    crate::tests::test_support::run_async_cases!(
        a_scheme_qualified_object_path_is_refused_by_the_object_capability,
        a_scheme_qualified_readers_matcher_is_400_invalid_input,
        a_scheme_qualified_deploy_route_is_refused_and_deploys_nothing,
    );
}
