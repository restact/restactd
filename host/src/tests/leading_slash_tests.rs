//! restactd#2257: a route or object path given to the host may begin with exactly one '/', which the host removes
//! before any check, comparison or store (the draft's "A leading / in a name"). Each cell pins one entry point: the
//! one-'/' form is accepted and names what the plain form names, '//' is refused, and what is stored or returned has
//! no leading '/'. The addressable-path rule itself stays strict, so a caller inside the host is unchanged.
//!
//! The verb-tier cells need the js-runner artifact: they skip with a note when it is absent and panic under
//! RESTACT_REQUIRE_JS=1.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::policy::Subject;
use crate::store::AttrsExt;
use crate::tests::ancestry_guard_tests::{exists, state, tag, Cfg};
use crate::tests::anchored_definitions_tests::{have_runner, raw, R};
use crate::tests::grants_tests::{backends, backends_own_db, token};
use crate::wasm_exec::{is_addressable_object_path, strip_leading_slash, without_leading_slash};
use crate::write_scope::WriteScope;

fn the_helper_removes_one_slash_and_the_path_rule_stays_strict() {
    for (given, want) in [("/a/b", "a/b"), ("a/b", "a/b"), ("//a", "/a"), ("/", ""), ("", ""), ("/:v", ":v")] {
        assert_eq!(without_leading_slash(given), want, "{given:?}");
        assert_eq!(strip_leading_slash(given.to_string()), want, "{given:?} (owned)");
    }
    // What is left of '//a' is refused by the rule every entry point applies next.
    assert!(!is_addressable_object_path(without_leading_slash("//a")));
    assert!(!is_addressable_object_path(without_leading_slash("/")));
    // The rule itself is unchanged: an internal caller never gets the leniency.
    assert!(!is_addressable_object_path("/a"));
}

fn scope(v: &str) -> WriteScope {
    WriteScope::parse_value(v).unwrap_or_else(|e| panic!("{v:?} should parse: {e}"))
}

fn a_write_scope_member_drops_one_leading_slash_from_the_scope_and_the_echo() {
    {
        let given = r#""/ws/1""#;
        let (ws, plain) = (scope(given), scope(r#""ws/1""#));
        assert_eq!(ws.echo, plain.echo, "{given}: the echo is the plain form");
        assert_eq!(ws.wire_text(), r#""ws/1""#, "{given}: a worker and a stored record get the plain form");
        for (path, inside) in [("ws/1", true), ("ws/1/a", true), ("ws/10", false), ("/ws/1", false)] {
            assert_eq!(ws.contains(path), inside, "{given}: contains({path:?})");
            assert_eq!(plain.contains(path), inside, "control: contains({path:?})");
        }
    }
    assert_eq!(scope(r#""/a", "b", "/c/d""#).wire_text(), r#""a", "b", "c/d""#);
    // The '/' is removed from the member as sent, before it is decoded: an encoded one is not removed, so the
    // decoded member still begins with '/'. A second '/' and a lone '/' are refused too.
    for bad in [
        r#""%2Fws/1""#,
        r#""%2fws/1""#,
        r#""//ws/1""#,
        r#""/%2Fws/1""#,
        r#""%2F/ws/1""#,
        r#""/""#,
        r#""%2F""#,
        r#""a", "//b""#,
    ] {
        assert!(WriteScope::parse_value(bad).is_err(), "{bad} must be refused");
    }
}

fn a_readers_path_drops_one_leading_slash_and_renders_without_it() {
    let s = Subject::try_parse_verb("readers:/reports/q3").expect("one leading '/' is accepted");
    assert_eq!(s, Subject::try_parse_verb("readers:reports/q3").expect("control"));
    assert_eq!(s.as_token(), "readers:reports/q3");
    for bad in ["readers:/", "readers://reports/q3", "readers:", "readers:/a/*", "readers:/a:v"] {
        assert!(Subject::try_parse_verb(bad).is_none(), "{bad} must be refused");
    }
}

// ---- over the router ---------------------------------------------------------------------------

fn seed(st: &Arc<AppState>, path: &str) {
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), Value::from("stored"));
    m.insert("$owner".to_string(), Value::from("alice"));
    st.store.put_attrs(path, &m).expect("seed");
}

async fn get(st: &Arc<AppState>, uri: &str) -> R {
    raw(st, "GET", uri, Some(&token("alice")), None, "").await
}

fn assert_400(n: &str, what: &str, r: &R) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "[{n}] {what}: {}", r.text);
}

async fn the_listing_prefix_drops_one_leading_slash_and_shares_page_tokens() {
    for b in backends_own_db().await {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, None);
        let t = tag();
        for leaf in ["a", "b", "c"] {
            seed(&st, &format!("{t}/{leaf}"));
        }
        let plain = get(&st, &format!("/act?prefix={t}/")).await;
        assert_eq!(plain.status, StatusCode::OK, "[{n}] control: {}", plain.text);
        assert_eq!(plain.json["objects"].as_array().map(Vec::len), Some(3), "[{n}] control: {}", plain.text);
        for form in [format!("/{t}/"), format!("%2F{t}/")] {
            let r = get(&st, &format!("/act?prefix={form}")).await;
            assert_eq!((r.status, &r.json), (plain.status, &plain.json), "[{n}] prefix={form}: {}", r.text);
        }
        assert!(!plain.text.contains(&format!("\"/{t}")), "[{n}] a returned path has no leading '/': {}", plain.text);
        // A page token is bound to the prefix without the '/', so either spelling continues the other's listing.
        for (first, second) in [(format!("{t}/"), format!("/{t}/")), (format!("/{t}/"), format!("{t}/"))] {
            let r = get(&st, &format!("/act?prefix={first}&pageSize=2")).await;
            let tok = r.json["nextPageToken"].as_str().unwrap_or_else(|| panic!("[{n}] no token: {}", r.text));
            let r = get(&st, &format!("/act?prefix={second}&pageSize=2&pageToken={tok}")).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {first} then {second}: {}", r.text);
            assert_eq!(r.json["objects"][0]["path"], format!("{t}/c"), "[{n}] {first} then {second}: {}", r.text);
        }
        // A lone '/' is the empty prefix.
        let (all, lone) = (get(&st, "/act?prefix=").await, get(&st, "/act?prefix=/").await);
        assert_eq!((lone.status, &lone.json), (all.status, &all.json), "[{n}] prefix=/: {}", lone.text);
        for bad in [format!("//{t}/"), "//".to_string(), format!("/{t}")] {
            let r = get(&st, &format!("/act?prefix={bad}")).await;
            assert_400(n, &format!("prefix={bad}"), &r);
        }
    }
}

const SET_K: &str = r#"function invoke(i){ obj.set("k","v"); return "ran"; }"#;

async fn deploy_js(st: &Arc<AppState>, route: &str, src: &str, extra: &str) -> R {
    let q = format!("verb={route}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000{extra}");
    raw(st, "POST", &format!("/act/modules?{q}"), Some(&token("alice")), Some("text/javascript"), src).await
}

async fn a_verb_policy_stores_a_readers_path_without_the_slash() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        let r = deploy_js(&st, &format!("{t}:go"), r#"function invoke(i){ return "ran"; }"#, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy: {}", r.text);
        let uri = format!("/act/{t}:go/policy");
        let put = |body: String| {
            let (st, uri) = (st.clone(), uri.clone());
            async move { raw(&st, "PUT", &uri, Some(&token("alice")), Some("application/json"), &body).await }
        };
        let r = put(format!(r#"{{"execute":["readers:/{t}/doc","owner"]}}"#)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] readers:/<path>: {}", r.text);
        let slashed = get(&st, &uri).await;
        assert_eq!(slashed.json["execute"], json!([format!("readers:{t}/doc"), "owner"]), "[{n}] {}", slashed.text);
        assert!(!slashed.text.contains("readers:/"), "[{n}] the stored policy has no leading '/': {}", slashed.text);
        let r = put(format!(r#"{{"execute":["readers:{t}/doc","owner"]}}"#)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] control: {}", r.text);
        assert_eq!(get(&st, &uri).await.json, slashed.json, "[{n}] both spellings store one policy");
        for bad in [format!("readers://{t}/doc"), "readers:/".to_string()] {
            let r = put(format!(r#"{{"execute":["{bad}"]}}"#)).await;
            assert_400(n, &bad, &r);
        }
        assert_eq!(get(&st, &uri).await.json, slashed.json, "[{n}] a refused write changes nothing");
        // The matcher decides as the plain path does: bob reads the object, so bob may run the verb.
        let r = put(format!(r#"{{"execute":["readers:/{t}/doc"]}}"#)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let run = |who: &'static str| {
            let (st, uri) = (st.clone(), format!("/act/{t}:go"));
            async move { raw(&st, "POST", &uri, Some(&token(who)), None, "").await }
        };
        assert_ne!(run("bob").await.status, StatusCode::OK, "[{n}] control: no object, no reader");
        let body = r#"{"k":"v","$policy":{"read":["sub:bob"],"write":["owner"],"delete":["owner"]}}"#;
        let r = raw(&st, "PUT", &format!("/act/{t}/doc"), Some(&token("alice")), Some("application/json"), body).await;
        assert!(r.status.is_success(), "[{n}] share the object: {}", r.text);
        assert_eq!(run("bob").await.status, StatusCode::OK, "[{n}] a reader of <t>/doc runs the verb");
        assert_ne!(run("carol").await.status, StatusCode::OK, "[{n}] a non-reader does not");
    }
}

/// One probe verb: {"op", "p"}. A refusal surfaces uncaught, so its code maps to the HTTP status.
const PROBE: &str = r#"function invoke(i){
  var a = JSON.parse(i), p = a.p;
  if (a.op === "set")    { obj.setAt(p, "k", "v"); return "wrote"; }
  if (a.op === "setif")  { obj.setAtIf(p, "k2", "v", null); return "wrote"; }
  if (a.op === "rm")     { obj.removeAt(p, "k"); return "removed"; }
  if (a.op === "rbytes") { var b = obj.getBytesAt(p); return b ? "bytes" : "none"; }
  if (a.op === "query")  { return JSON.stringify(obj.query({prefix: p, limit: a.n || 50, cursor: a.c})); }
  if (a.op === "get")    { return JSON.stringify(obj.getAt(p, "k")); }
  if (a.op === "shape")  { return JSON.stringify(obj.shapeAt(p)); }
  if (a.op === "pub")    { publish(p, "ping", "{}"); return "published"; }
  return "noop";
}"#;

async fn probe_state(runner: &str, store: Arc<dyn crate::store::Store>, t: &str) -> Arc<AppState> {
    let st = state(store, Cfg::INHERIT, Some(runner));
    let r = deploy_js(&st, &format!("{t}/{{id}}:probe"), PROBE, "&event=allow").await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy probe: {}", r.text);
    st
}

async fn probe(st: &Arc<AppState>, t: &str, args: Value) -> R {
    let uri = format!("/act/{t}/1:probe");
    raw(st, "POST", &uri, Some(&token("alice")), Some("application/json"), &args.to_string()).await
}

async fn the_object_interface_reads_a_path_without_its_leading_slash() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = probe_state(&runner, b.store.clone(), &t).await;
        let (plain, slashed, double) = (format!("{t}/x"), format!("/{t}/x"), format!("//{t}/x"));
        // Writes land on the plain path and nothing is stored under a name that begins with '/'.
        for op in ["set", "setif"] {
            let r = probe(&st, &t, json!({"op": op, "p": slashed})).await;
            assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "wrote"), "[{n}] {op} {slashed}");
        }
        let attrs = st.store.get_attrs(&plain).expect("attrs");
        assert_eq!((attrs.str_of("k"), attrs.str_of("k2")), (Some("v"), Some("v")), "[{n}] stored at {plain}");
        assert!(!exists(&st, &slashed), "[{n}] nothing stored at {slashed}");
        // Reads through either spelling agree.
        for op in ["get", "shape"] {
            let (a, b2) = (
                probe(&st, &t, json!({"op": op, "p": plain})).await,
                probe(&st, &t, json!({"op": op, "p": slashed})).await,
            );
            assert_eq!((a.status, b2.status), (StatusCode::OK, StatusCode::OK), "[{n}] {op}: {} / {}", a.text, b2.text);
            assert_eq!(a.text, b2.text, "[{n}] {op}: both spellings read one object");
        }
        assert_eq!(probe(&st, &t, json!({"op": "get", "p": slashed})).await.text, "\"v\"", "[{n}] get {slashed}");
        // The verb's own object, named with a '/', is its bound object.
        let r = probe(&st, &t, json!({"op": "set", "p": format!("/{t}/1")})).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] set-at on the bound object: {}", r.text);
        assert_eq!(st.store.get_attrs(&format!("{t}/1")).expect("attrs").str_of("k"), Some("v"), "[{n}] bound write");
        // A second '/' is refused as any unaddressable path is (probed with an '@' segment, not hard-coded).
        for op in ["set", "setif", "rm"] {
            let want = probe(&st, &t, json!({"op": op, "p": format!("{t}/@x")})).await;
            assert_ne!(want.status, StatusCode::OK, "[{n}] reference {op}: {}", want.text);
            let r = probe(&st, &t, json!({"op": op, "p": double})).await;
            assert_eq!(
                (r.status, &r.json["restact_code"]),
                (want.status, &want.json["restact_code"]),
                "[{n}] {op} {double}: {}",
                r.text
            );
        }
        for op in ["get", "rbytes"] {
            let absent = probe(&st, &t, json!({"op": op, "p": format!("{t}/absent")})).await;
            let r = probe(&st, &t, json!({"op": op, "p": double})).await;
            assert_eq!((r.status, &r.text), (absent.status, &absent.text), "[{n}] {op} {double} reads nothing");
        }
        assert_eq!(st.store.get_attrs(&plain).expect("attrs").str_of("k"), Some("v"), "[{n}] {double} wrote nothing");
        // remove-at and the binary read.
        let r = probe(&st, &t, json!({"op": "rm", "p": slashed})).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "removed"), "[{n}] rm {slashed}");
        assert_eq!(st.store.get_attrs(&plain).expect("attrs").str_of("k"), None, "[{n}] removed at {plain}");
        let r = raw(&st, "PUT", &format!("/act/{t}/blob"), Some(&token("alice")), Some("text/plain"), "hi").await;
        assert!(r.status.is_success(), "[{n}] store a blob: {}", r.text);
        for p in [format!("{t}/blob"), format!("/{t}/blob")] {
            assert_eq!(probe(&st, &t, json!({"op": "rbytes", "p": p})).await.text, "bytes", "[{n}] get-bytes-at {p}");
        }
    }
}

async fn a_verbs_query_prefix_drops_one_leading_slash_and_shares_cursors() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = probe_state(&runner, b.store.clone(), &t).await;
        for leaf in ["q/a", "q/b", "q/c"] {
            seed(&st, &format!("{t}/{leaf}"));
        }
        let (plain_p, slashed_p) = (format!("{t}/q/"), format!("/{t}/q/"));
        let plain = probe(&st, &t, json!({"op": "query", "p": plain_p})).await;
        assert_eq!(plain.status, StatusCode::OK, "[{n}] control: {}", plain.text);
        assert_eq!(plain.json["objects"].as_array().map(Vec::len), Some(3), "[{n}] control: {}", plain.text);
        let slashed = probe(&st, &t, json!({"op": "query", "p": slashed_p})).await;
        assert_eq!((slashed.status, &slashed.json), (plain.status, &plain.json), "[{n}] {slashed_p}: {}", slashed.text);
        assert!(!slashed.text.contains(&format!("\"/{t}")), "[{n}] a returned path has no leading '/'");
        for (first, second) in [(&plain_p, &slashed_p), (&slashed_p, &plain_p)] {
            let r = probe(&st, &t, json!({"op": "query", "p": first, "n": 2})).await;
            let cursor = r.json["cursor"].clone();
            assert!(!cursor.is_null(), "[{n}] {first}: a two-row page of three has a cursor: {}", r.text);
            let r = probe(&st, &t, json!({"op": "query", "p": second, "n": 2, "c": cursor})).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {first} then {second}: {}", r.text);
            assert_eq!(r.json["objects"][0]["path"], format!("{t}/q/c"), "[{n}] {first} then {second}: {}", r.text);
        }
        let want = probe(&st, &t, json!({"op": "query", "p": format!("{t}/@x/")})).await;
        assert_ne!(want.status, StatusCode::OK, "[{n}] reference: {}", want.text);
        let r = probe(&st, &t, json!({"op": "query", "p": format!("//{t}/q/")})).await;
        assert_eq!(
            (r.status, &r.json["restact_code"]),
            (want.status, &want.json["restact_code"]),
            "[{n}] '//': {}",
            r.text
        );
    }
}

async fn compose_reads_a_route_without_its_leading_slash() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let r = deploy_js(&st, &format!("{t}/{{id}}:put"), SET_K, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy target: {}", r.text);
        // The caller declares ONE exact route, so the composed name is compared after the '/' is removed.
        let composer = r#"function invoke(i){ return compose(i, ""); }"#;
        let r = deploy_js(&st, &format!("{t}c:go"), composer, &format!("&calls={t}/1:put")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy caller: {}", r.text);
        let go = |target: String| {
            let (st, url) = (st.clone(), format!("/act/{t}c:go"));
            async move { raw(&st, "POST", &url, Some(&token("alice")), Some("text/plain"), &target).await }
        };
        let r = go(format!("/{t}/1:put")).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "ran"), "[{n}] compose /<route>");
        assert!(exists(&st, &format!("{t}/1")), "[{n}] the target ran on {t}/1");
        assert!(!exists(&st, &format!("/{t}/1")), "[{n}] nothing stored under a leading '/'");
        // A route the caller did not declare is refused either way, and so is a second '/'.
        let undeclared = go(format!("{t}/2:put")).await;
        assert_ne!(undeclared.status, StatusCode::OK, "[{n}] reference: {}", undeclared.text);
        for target in [format!("/{t}/2:put"), format!("//{t}/1:put")] {
            let r = go(target.clone()).await;
            assert_eq!(
                (r.status, &r.json["restact_code"]),
                (undeclared.status, &undeclared.json["restact_code"]),
                "[{n}] compose {target}: {}",
                r.text
            );
        }
        assert!(!exists(&st, &format!("{t}/2")), "[{n}] the undeclared target never ran");
    }
}

async fn an_event_topic_drops_one_leading_slash_in_publish_and_in_a_subscription() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        // The executor is kept, because its bus carries what a verb publishes.
        let exec = Arc::new(crate::wasm_exec::WasmtimeExecutor::new(b.store.clone()).expect("executor"));
        let st = crate::tests::http_tests::mk_state(
            exec.clone(),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = b.store.clone();
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, &runner);
        let r = deploy_js(&st, &format!("{t}/{{id}}:probe"), PROBE, "&event=allow").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy probe: {}", r.text);
        let topic = format!("{t}/topic");
        seed(&st, &topic);
        let r = probe(&st, &t, json!({"op": "pub", "p": format!("/{topic}")})).await;
        assert_eq!((r.status, r.text.as_str()), (StatusCode::OK, "published"), "[{n}] publish /<topic>");
        let (replay, _rx) = exec.event_bus().subscribe(&topic, 0);
        assert!(replay.iter().any(|e| e.name == "ping" && e.topic == topic), "[{n}] the event is on {topic}");
        let (replay, _rx) = exec.event_bus().subscribe(&format!("/{topic}"), 0);
        assert!(replay.is_empty(), "[{n}] no topic begins with '/'");
        let want = probe(&st, &t, json!({"op": "pub", "p": format!("{t}/@x")})).await;
        assert_ne!(want.status, StatusCode::OK, "[{n}] reference: {}", want.text);
        let r = probe(&st, &t, json!({"op": "pub", "p": format!("//{topic}")})).await;
        assert_eq!(
            (r.status, &r.json["restact_code"]),
            (want.status, &want.json["restact_code"]),
            "[{n}] publish '//': {}",
            r.text
        );

        // A subscription: stored and returned without the '/'.
        let r = deploy_js(&st, &format!("{t}s:rec"), SET_K, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy target: {}", r.text);
        let sub = |topic: String| {
            let (st, body) = (st.clone(), json!({"target": format!("{t}s:rec"), "topic": topic}).to_string());
            async move {
                raw(&st, "POST", "/act/subscriptions", Some(&token("alice")), Some("application/json"), &body).await
            }
        };
        let r = sub(format!("/{topic}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] subscribe /<topic>: {}", r.text);
        assert_eq!(r.json["topic"], topic, "[{n}] the returned topic has no leading '/': {}", r.text);
        let list = get(&st, "/act/subscriptions").await;
        assert!(list.text.contains(&format!("\"{topic}\"")), "[{n}] listed: {}", list.text);
        assert!(
            !list.text.contains(&format!("\"/{topic}\"")),
            "[{n}] the stored topic has no leading '/': {}",
            list.text
        );
        assert_400(n, "subscribe '//'", &sub(format!("//{topic}")).await);
        assert_400(n, "subscribe '/'", &sub("/".to_string()).await);
    }
}

/// Every `NativeCtx` method that takes a path reads it as the same import of an uploaded verb does.
fn a_native_verbs_paths_drop_one_leading_slash() {
    use crate::wasm_exec::{InvocationError, NativeCtx, NativeVerbSpec, WasmtimeExecutor};
    fn done(r: Result<(), InvocationError>) -> String {
        r.map_or_else(|e| e.code, |()| "ok".into())
    }
    fn call(ctx: &mut NativeCtx, op: &str, p: &str) -> String {
        match op {
            "get_at" => ctx.get_at(p, "k").map_or_else(|e| e.code, |v| format!("{v:?}")),
            "get_value_at" => ctx.get_value_at(p, "k").map_or_else(|e| e.code, |v| format!("{v:?}")),
            "get_bytes" => ctx.get_bytes(p).map_or_else(|e| e.code, |v| format!("{v:?}")),
            "query" => ctx.query(p, None, false, None, 10, None).map_or_else(
                |e| e.code,
                |(rows, _)| rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>().join(","),
            ),
            "set_at" => done(ctx.set_at(p, "k", "new")),
            "set_value_at" => done(ctx.set_value_at(p, "k", &json!(7))),
            "set_subject_at" => done(ctx.set_subject_at(p, "k")),
            "remove_at" => done(ctx.remove_at(p, "k")),
            "remove_bytes_at" => done(ctx.remove_bytes_at(p)),
            "delete_at" => done(ctx.delete_at(p)),
            other => panic!("unknown op {other}"),
        }
    }
    let alice = crate::auth::Principal { subject: Some("alice".into()), ..Default::default() };
    // What the call answered, and what the store then holds at the two objects.
    let run = |op: &'static str, path: &'static str| {
        let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let k = BTreeMap::from([("k".to_string(), Value::from("stored"))]);
        exec.object_put("n/doc", &alice, k, None).expect("seed");
        exec.object_put_blob("n/blob", &alice, "text/plain", b"hi".to_vec(), None).expect("seed bytes");
        let mut spec = NativeVerbSpec::new(crate::VerbKind::Action, crate::policy::Policy::default_for("alice"));
        spec.granted_data = true;
        exec.register_native_verb("probe:go", spec, Arc::new(move |ctx| Ok(call(ctx, op, path).into_bytes())));
        let out = exec.invoke("probe:go", Some(crate::VerbKind::Action), &alice, Vec::new()).expect("invoke");
        for slashed in ["/n/doc", "/n/blob", "//n/doc", "//n/blob"] {
            assert!(store.get_attrs(slashed).expect("read").is_empty(), "{op} {path}: nothing is stored at {slashed}");
        }
        // Without the stamps every write renews, which hold the time.
        let held = ["n/doc", "n/blob"].map(|p| {
            let mut a = store.get_attrs(p).expect("read");
            a.remove("$update_time");
            a.remove("$provenance");
            a
        });
        (String::from_utf8(out).expect("text"), held)
    };
    let cells: [(&'static str, [&'static str; 3]); 10] = [
        ("get_at", ["n/doc", "/n/doc", "//n/doc"]),
        ("get_value_at", ["n/doc", "/n/doc", "//n/doc"]),
        ("get_bytes", ["n/blob", "/n/blob", "//n/blob"]),
        ("query", ["n/", "/n/", "//n/"]),
        ("set_at", ["n/doc", "/n/doc", "//n/doc"]),
        ("set_value_at", ["n/doc", "/n/doc", "//n/doc"]),
        ("set_subject_at", ["n/doc", "/n/doc", "//n/doc"]),
        ("remove_at", ["n/doc", "/n/doc", "//n/doc"]),
        ("remove_bytes_at", ["n/blob", "/n/blob", "//n/blob"]),
        ("delete_at", ["n/doc", "/n/doc", "//n/doc"]),
    ];
    let mut wrong = Vec::new();
    for (op, [plain, slashed, double]) in cells {
        let want = run(op, plain);
        assert!(!["None", ""].contains(&want.0.as_str()), "{op} control: {}", want.0);
        let got = run(op, slashed);
        if got != want {
            wrong.push(format!("{op} {slashed}: {got:?}, and {plain}: {want:?}"));
        }
        assert_ne!(run(op, double).0, want.0, "{op}: a second '/' stays and names nothing");
    }
    assert!(wrong.is_empty(), "one leading '/' is not part of the path:\n{}", wrong.join("\n"));
}

#[test]
fn leading_slash_helper_write_scope_and_readers_cases() {
    crate::tests::test_support::run_cases!(
        the_helper_removes_one_slash_and_the_path_rule_stays_strict,
        a_write_scope_member_drops_one_leading_slash_from_the_scope_and_the_echo,
        a_readers_path_drops_one_leading_slash_and_renders_without_it,
        a_native_verbs_paths_drop_one_leading_slash,
    );
}

#[test]
fn leading_slash_listing_policy_and_verb_tier_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        the_listing_prefix_drops_one_leading_slash_and_shares_page_tokens,
        a_verb_policy_stores_a_readers_path_without_the_slash,
        the_object_interface_reads_a_path_without_its_leading_slash,
        a_verbs_query_prefix_drops_one_leading_slash_and_shares_cursors,
        compose_reads_a_route_without_its_leading_slash,
        an_event_topic_drops_one_leading_slash_in_publish_and_in_a_subscription,
    );
}
