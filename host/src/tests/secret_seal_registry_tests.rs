//! The server-provided `seal` verb of a secrets mount (ADR-0087): the registry pin, who reaches it through the
//! engine, the deploy refusals and discovery.
//!
//! One filter selects the file: cargo test -p restactd --lib secret_seal_registry_tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registry::{CodeWriter, DeployedVerb};
use crate::secrets::{FileSecretsBackend, SecretsBackend};
use crate::store::{MemStore, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::compile_deploy_tests::wat_unique;
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::{Limits, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const MOUNT: &str = "{t}/secrets/{n}";
/// The mount as the registry renders it.
const ROUTE: &str = "{id}/secrets/{id}:seal";
const NATIVE_KEY: &str = "the verb at this route is provided by the server and cannot be written";
const NATIVE_SHADOW: &str = "a server-provided verb covers this route";

struct Rig {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    store: Arc<dyn Store>,
    secrets: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

#[derive(Default)]
struct Opts {
    /// No authentication configured.
    open: bool,
    /// No secrets mount at all.
    no_mount: bool,
    quota_fuel: Option<u64>,
}

/// A host with a file secrets backend mounted at [`MOUNT`]; `setup` runs before the pin, as a stored load does.
fn rig_with(opts: Opts, setup: impl FnOnce(&WasmtimeExecutor)) -> Rig {
    let dir = tempfile::tempdir().expect("tempdir");
    let secrets = dir.path().join("secrets.json");
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let backend: Arc<dyn SecretsBackend> = Arc::new(FileSecretsBackend::open(&secrets).expect("file backend"));
    if !opts.no_mount {
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        exec.set_secrets_backend(backend.clone());
    }
    if let Some(fuel) = opts.quota_fuel {
        exec.set_quotas(Some(fuel), None);
    }
    setup(&exec);
    if !opts.no_mount {
        exec.pin_secret_seal(MOUNT);
    }
    let exec = Arc::new(exec);
    let jwt = (!opts.open).then(|| SECRET.to_vec());
    let st = crate::tests::http_tests::mk_state(exec.clone(), jwt, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    st.event_bus = exec.event_bus();
    // Root-scope routes are operator-only; alice is one, so the route's own refusal is what answers.
    st.reset_policy = Some(vec![Subject::Sub("alice".to_string())]);
    if !opts.no_mount {
        st.secrets_mount = Some(MOUNT.to_string());
        st.secrets_backend = Some(backend);
    }
    Rig { st: Arc::new(st), exec, store, secrets, _dir: dir }
}

fn rig() -> Rig {
    rig_with(Opts::default(), |_| {})
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn call(r: &Rig, method: &str, uri: &str, who: Option<&str>, ctype: Option<&str>, body: Vec<u8>) -> R {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp =
        crate::grants::test_router(&r.st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

async fn post_json(r: &Rig, uri: &str, who: &str, body: Value) -> R {
    call(r, "POST", uri, Some(who), Some("application/json"), body.to_string().into_bytes()).await
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

async fn upload(r: &Rig, route: &str, bytes: Vec<u8>) -> R {
    let uri = format!("/act/modules?verb={}&kind=action&exec=public&wall_ms=30000", enc(route));
    call(r, "POST", &uri, Some(&token("alice")), Some("application/wasm"), bytes).await
}

fn public_policy(owner: &str) -> Policy {
    Policy {
        owner: owner.to_string(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    }
}

/// A stored upload as the registry holds it, inserted past the deploy gate.
fn uploaded(props: Vec<crate::policy::PropertyDef>) -> DeployedVerb {
    DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: CodeWriter::NotOwner,
        http: None,
        sha256: "deadbeef".into(),
        kind: VerbKind::Action,
        limits: Limits::default(),
        imports: vec![],
        allowed_calls: Default::default(),
        action_calls: Default::default(),
        policy: public_policy("mallory"),
        granted_compose: false,
        granted_data: false,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: props,
        runs_as_owner: false,
        invoker_grant: false,
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    }
}

fn pdef(name: &str) -> crate::policy::PropertyDef {
    crate::policy::PropertyDef {
        name: name.to_string(),
        scope: crate::policy::PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        inherit: false,
        acl: crate::policy::PropAcl::default_acl(),
    }
}

/// What each of the four lookups answers for `seal` at `path`: (definition is native, definition path, route).
fn lookups(exec: &WasmtimeExecutor, path: &str) -> [Option<(bool, String)>; 4] {
    let reg = exec.registry();
    [
        reg.resolve(path, "seal").map(|d| (d.native.is_some(), String::new())),
        reg.resolve_def(path, "seal").map(|(d, p)| (d.native.is_some(), p)),
        reg.resolve_def_route(path, "seal").map(|(d, _, route)| (d.native.is_some(), route)),
        reg.info(path, "seal").map(|i| (i.source_media_type == "application/x-native", i.route)),
    ]
}

fn assert_pinned(exec: &WasmtimeExecutor, path: &str) {
    let want = [
        Some((true, String::new())),
        Some((true, "{id}/secrets/{id}".to_string())),
        Some((true, ROUTE.to_string())),
        Some((true, ROUTE.to_string())),
    ];
    assert_eq!(lookups(exec, path), want, "resolve, resolve_def, resolve_def_route and info at {path}");
}

// ---- 1: the pin -------------------------------------------------------------------------------

#[test]
fn pin_answers_exact_depth_only() {
    let r = rig();
    assert_pinned(&r.exec, "a/secrets/b");
    for path in ["a/secrets/b/c", "a/secrets", "a/b/c"] {
        assert_eq!(lookups(&r.exec, path), [None, None, None, None], "nothing is provided at {path}");
    }
}

// ---- 2: stored uploads ------------------------------------------------------------------------

#[test]
fn pin_beats_stored_upload() {
    for before in [true, false] {
        let insert = |exec: &WasmtimeExecutor| {
            exec.registry().insert("a/secrets/{n}", "seal", uploaded(vec![pdef("label")]));
            exec.registry().insert("{x}/{y}/{z}", "seal", uploaded(vec![]));
        };
        let r = rig_with(Opts::default(), |e| {
            if before {
                insert(e);
            }
        });
        if !before {
            insert(&r.exec);
        }
        assert_pinned(&r.exec, "a/secrets/b");
        assert_pinned(&r.exec, "z/secrets/y");
        let listed: Vec<String> = r.exec.registry().descriptors().into_iter().map(|d| d.route).collect();
        assert!(
            !listed.contains(&"a/secrets/{id}:seal".to_string()),
            "the upload inside the mount is dormant: {listed:?}"
        );
        assert!(listed.contains(&"{id}/{id}/{id}:seal".to_string()), "a partial overlap stays listed: {listed:?}");
        let (dv, path) = r.exec.registry().resolve_def("a/b/c", "seal").expect("the overlap serves off the mount");
        assert!(dv.native.is_none(), "a/b/c is the upload's");
        assert_eq!(path, "{id}/{id}/{id}");
        assert!(
            r.exec.registry().resolve_property("a/secrets/b", "label").is_some(),
            "before={before}: the dormant upload's property declarations still apply"
        );
    }
}

// ---- 3: clear ----------------------------------------------------------------------------------

#[test]
fn pin_survives_clear() {
    let r = rig();
    r.exec.registry().clear();
    assert_pinned(&r.exec, "a/secrets/b");
}

// ---- 4: deploy refusals ------------------------------------------------------------------------

/// Every write that would define `route`, with a body and media type a deploy would accept up to the refusal.
async fn writes(r: &Rig, route: &str, i: usize) -> Vec<(&'static str, R)> {
    let e = enc(route);
    let alice = token("alice");
    vec![
        ("POST /act/modules", upload(r, route, wat_unique(i)).await),
        (
            "PUT :verb/code",
            call(r, "PUT", &format!("/act/{e}/code"), Some(&alice), Some("application/wasm"), wat_unique(i + 1)).await,
        ),
        (
            "PUT :verb/policy",
            call(
                r,
                "PUT",
                &format!("/act/{e}/policy"),
                Some(&alice),
                Some("application/json"),
                br#"{"execute":["public"]}"#.to_vec(),
            )
            .await,
        ),
        ("POST :verb/rollback", post_json(r, &format!("/act/{e}/rollback"), &alice, json!({"sha256": "x"})).await),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn deploy_conflict_table() {
    let refused = [
        ("{a}/secrets/{b}:seal", NATIVE_KEY, "the mount's own key"),
        ("ws/secrets/{n}:seal", NATIVE_SHADOW, "inside the mount"),
        ("ws/secrets/gh:seal", NATIVE_SHADOW, "one slot of the mount"),
        ("acme/{x}/{y}:seal", NATIVE_SHADOW, "an overlap that would win"),
    ];
    for (i, (route, detail, what)) in refused.into_iter().enumerate() {
        let r = rig_with(Opts { quota_fuel: Some(1), ..Default::default() }, |_| {});
        for (door, res) in writes(&r, route, 1000 + 10 * i).await {
            assert_eq!(res.status, StatusCode::FORBIDDEN, "{what} ({route}) {door}: {}", res.text);
            assert_eq!(res.json["restact_code"], "forbidden", "{what} {door}: {}", res.text);
            assert_eq!(res.json["detail"], detail, "{what} {door}: {}", res.text);
        }
        assert!(r.store.deployments().expect("deployments").is_empty(), "{what}: a refused write stored a record");
        assert!(r.exec.quota_exceeded("alice").is_none(), "{what}: a refused write debited quota");
    }

    // Removing at the mount key is refused too.
    let r = rig();
    let del = call(&r, "DELETE", &format!("/act/{}/code", enc(ROUTE)), Some(&token("alice")), None, Vec::new()).await;
    assert_eq!(del.status, StatusCode::FORBIDDEN, "DELETE :seal/code: {}", del.text);
    assert_eq!(del.json["detail"], NATIVE_KEY, "{}", del.text);

    let allowed = [
        ("{a}/{b}/{c}:seal", "an overlap that loses"),
        ("{t}/secrets/{n}/sub:seal", "deeper"),
        ("{t}:seal", "shallower"),
        ("{t}/secrets/{n}:rotate", "another verb on the mount"),
    ];
    for (i, (route, what)) in allowed.into_iter().enumerate() {
        let r = rig();
        let res = upload(&r, route, wat_unique(1100 + i)).await;
        assert_eq!(res.status, StatusCode::CREATED, "{what} ({route}): {}", res.text);
    }
}

// ---- 5: seeding --------------------------------------------------------------------------------

#[test]
fn seed_manifest_naming_the_route_is_refused() {
    for (route, detail) in [("acme/{x}/{y}:seal", Some(NATIVE_SHADOW)), ("ws/secrets/gh:seal", None)] {
        let r = rig();
        let d = tempfile::tempdir().expect("bundle");
        let manifest = json!({"restact_seed": 1, "entries": [{"verb": route, "module": "a.wasm", "optional": false}]});
        std::fs::write(d.path().join("restact-seed.json"), manifest.to_string()).expect("manifest");
        std::fs::write(d.path().join("a.wasm"), wat_unique(1200)).expect("module");
        let res = crate::seed::plan(&crate::write_rules::WriteRules::from_state(&r.st), &[d.path().to_path_buf()])
            .map_err(|e| e.to_string())
            .and_then(|plan| crate::seed::apply(&r.st, &plan).map_err(|e| e.to_string()));
        let err = res.expect_err(&format!("seeding {route} must be refused"));
        // Inside the mount the seed's own mount rule may answer first; off its literals only the server route can.
        if let Some(detail) = detail {
            assert!(err.contains(detail), "{route}: {err}");
        }
        assert!(r.store.deployments().expect("deployments").is_empty(), "{route}: the seed stored a record");
    }
}

// ---- 6: the boot log ---------------------------------------------------------------------------

#[test]
fn boot_logs_each_shadowed_route() {
    let layer = CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("executor");
    for path in ["ws/secrets/gh", "ev\nil/secrets/{n}"] {
        exec.registry().insert(path, "seal", uploaded(vec![]));
    }
    exec.registry().insert("ws/other", "seal", uploaded(vec![]));
    let shadowed = exec.pin_secret_seal(MOUNT);
    crate::secrets::warn_shadowed_seal(&shadowed);
    let lines: Vec<(String, String)> = layer
        .events()
        .iter()
        .filter_map(|e| e.fields.get("message").map(|m| (e.level.clone(), format!("{m} {:?}", e.fields))))
        .filter(|(_, m)| m.contains("secrets/"))
        .collect();
    assert_eq!(lines.len(), 2, "one line per shadowed definition: {lines:?}");
    for needle in ["ws/secrets/gh:seal", "il/secrets/{id}:seal"] {
        assert_eq!(lines.iter().filter(|(_, m)| m.contains(needle)).count(), 1, "{needle}: {lines:?}");
    }
    for (level, m) in &lines {
        assert_eq!(level, "WARN", "{m}");
        assert!(!m.contains('\n'), "a stored route is tenant text and is escaped: {m:?}");
    }
}

// ---- 7: composition ----------------------------------------------------------------------------

/// A native verb that composes `target` and answers "ran" or the refusal's code.
fn composer(
    exec: &WasmtimeExecutor,
    route: &str,
    call: &str,
    target: &'static str,
    owner_run: bool,
    seen: Arc<Mutex<Vec<String>>>,
) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, public_policy("alice"));
    spec.granted_compose = true;
    spec.allowed_calls = [call.to_string()].into_iter().collect();
    spec.runs_as_owner = owner_run;
    exec.register_native_verb(
        route,
        spec,
        Arc::new(move |ctx| {
            let out = match ctx.compose(target, br#"{"value":"sk-composed"}"#.to_vec()) {
                Ok(_) => "ran".to_string(),
                Err(e) => e.code,
            };
            seen.lock().unwrap().push(out.clone());
            Ok(out.into_bytes())
        }),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn composed_seal_is_forbidden() {
    const SEAL: &str = "a/secrets/b:seal";
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let hook: Arc<Mutex<Vec<String>>> = Default::default();
    let r = rig_with(Opts::default(), |e| {
        composer(e, "c/control:go", "c/target:ok", "c/target:ok", false, seen.clone());
        e.register_native_verb(
            "c/target:ok",
            NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
            Arc::new(|_| Ok(Vec::new())),
        );
        for (name, call) in [("exact", SEAL), ("star", "*:seal")] {
            for (who, owner_run) in [("caller", false), ("owner", true)] {
                composer(e, &format!("c/{name}{who}:go"), call, SEAL, owner_run, seen.clone());
            }
        }
        composer(e, "hk/{id}:onCreate", SEAL, SEAL, false, hook.clone());
    });
    let alice = token("alice");
    let control = post_json(&r, "/act/c/control:go", &alice, json!({})).await;
    assert_eq!(control.text, "ran", "control: a composed call from a native verb runs: {}", control.text);
    for name in ["exactcaller", "exactowner", "starcaller", "starowner"] {
        let res = post_json(&r, &format!("/act/c/{name}:go"), &alice, json!({})).await;
        assert_eq!(res.status, StatusCode::OK, "{name}: {}", res.text);
        assert_eq!(res.text, "forbidden", "{name}: nobody may execute the server's seal");
    }
    let put = call(&r, "PUT", "/act/hk/1", Some(&alice), Some("application/json"), br#"{"k":"v"}"#.to_vec()).await;
    assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
    assert_eq!(*hook.lock().unwrap(), ["forbidden"], "the onCreate hook ran and its composed seal was refused");
    let file = std::fs::read_to_string(&r.secrets).expect("secrets file");
    assert!(!file.contains("c2stY29tcG9zZWQ"), "no composed call reached the backend: {file}");
}

// ---- 8: registrations --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn schedule_and_subscription_targets_are_refused() {
    let r = rig_with(Opts::default(), |e| {
        e.register_native_verb(
            "c/target:ok",
            NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
            Arc::new(|_| Ok(Vec::new())),
        );
    });
    let alice = token("alice");
    let put = call(&r, "PUT", "/act/bells/1", Some(&alice), Some("application/json"), br#"{"k":"v"}"#.to_vec()).await;
    assert!(put.status.is_success(), "{}", put.text);
    let target = "a/secrets/b:seal";
    for (uri, body) in [
        ("/act/schedules", json!({"target": target, "intervalSeconds": 10})),
        ("/act/subscriptions", json!({"target": target, "topic": "bells/1", "event": "onChange"})),
    ] {
        let res = post_json(&r, uri, &alice, body).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{uri}: {}", res.text);
        assert_eq!(res.json["restact_code"], "forbidden", "{uri}: {}", res.text);
    }
    assert!(r.store.registrations().expect("registrations").is_empty(), "a refused registration was stored");
    let ok = post_json(&r, "/act/schedules", &alice, json!({"target": "c/target:ok", "intervalSeconds": 10})).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
}

// ---- 9: discovery and OpenAPI ------------------------------------------------------------------

fn seal_entry(doc: &Value) -> Option<Value> {
    doc["verbs"]
        .as_array()
        .expect("verbs")
        .iter()
        .find(|v| v["route"].as_str().is_some_and(|r| r.ends_with(":seal")))
        .cloned()
}

fn seal_paths(doc: &Value) -> Vec<(String, Value)> {
    let paths = doc["paths"].as_object().expect("paths");
    paths.iter().filter(|(k, _)| k.ends_with(":seal")).map(|(k, v)| (k.clone(), v.clone())).collect()
}

async fn documents(r: &Rig, who: Option<&str>) -> (Value, Value) {
    let d = call(r, "GET", "/.well-known/restact", who, None, Vec::new()).await;
    assert_eq!(d.status, StatusCode::OK, "{}", d.text);
    let o = call(r, "GET", "/openapi.json", who, None, Vec::new()).await;
    assert_eq!(o.status, StatusCode::OK, "{}", o.text);
    (d.json, o.json)
}

async fn delegated(r: &Rig, grant: Value) -> String {
    use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
    let g = crate::tests::grants_tests::create(&r.st, &token("alice"), "bob", grant).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let x = ok(xchg(&r.st, &id, &token("bob"), ACCESS_TYPE).await);
    x.json["access_token"].as_str().expect("access_token").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_lists_seal_to_an_authenticated_caller_only() {
    let r = rig();
    let alice = token("alice");
    let (doc, oas) = documents(&r, Some(&alice)).await;
    let e = seal_entry(&doc).unwrap_or_else(|| panic!("an authenticated caller sees seal: {}", doc["verbs"]));
    assert_eq!(e["route"], ROUTE, "{e}");
    let v = &e["verb"];
    assert_eq!(v["kind"], "action", "{e}");
    assert_eq!(v["sourceMediaType"], "application/x-native", "{e}");
    assert_eq!(e["ownedByCaller"], false, "{e}");
    assert!(v["description"].as_str().is_some_and(|d| !d.contains('\n')), "{e}");
    assert!(v["capabilities"]["maxDurationSeconds"].as_f64().is_some_and(|s| s > 0.0), "{e}");
    assert_eq!(v["inputSchema"]["required"], json!(["value"]), "{e}");
    for member in ["value", "ifVersion"] {
        assert_eq!(v["inputSchema"]["properties"][member]["type"], "string", "{e}");
    }
    assert!(v["outputSchema"]["properties"]["version"].is_object(), "{e}");
    let service = doc["service"].to_string();
    assert!(!service.contains("secrets/{"), "no service member names the mount: {service}");
    let paths = seal_paths(&oas);
    assert_eq!(paths.len(), 1, "/openapi.json documents seal once: {paths:?}");
    let op = paths[0].1.to_string();
    assert!(paths[0].1["post"].is_object() && op.contains("ifVersion"), "with its request schema: {op}");

    let now = crate::store::now_unix();
    let sub = crate::auth::mint_hs256(
        &json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "a/", "iat": now, "exp": now + 600}),
        SECRET,
    );
    let read_only = delegated(&r, json!({"read_only": true})).await;
    let full = delegated(&r, json!({})).await;
    for (what, who) in [
        ("anonymous", None),
        ("a sub-token", Some(sub.as_str())),
        ("a read-only delegated token", Some(read_only.as_str())),
        ("a delegated token", Some(full.as_str())),
    ] {
        let (doc, oas) = documents(&r, who).await;
        assert_eq!(seal_entry(&doc), None, "{what} is not shown seal");
        assert!(seal_paths(&oas).is_empty(), "{what}: /openapi.json shows no seal");
    }
    let open = rig_with(Opts { open: true, ..Default::default() }, |_| {});
    let (doc, oas) = documents(&open, None).await;
    assert_eq!(seal_entry(&doc), None, "an open host lists seal to nobody");
    assert!(seal_paths(&oas).is_empty(), "an open host documents no seal");
}

// ---- 10: verb lists on an object ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn shape_and_meta_do_not_list_seal() {
    // A wildcard upload off the mount's key makes `seal` a name the ancestry walk sees at the slot.
    let r = rig_with(Opts::default(), |e| {
        e.registry().insert("{x}/{y}/{z}", "seal", uploaded(vec![]));
        e.registry().insert("a/secrets/{n}", "rotate", uploaded(vec![]));
    });
    let alice = crate::auth::Principal { subject: Some("alice".to_string()), ..Default::default() };
    let verbs = r.exec.ctx().object_shape("a/secrets/b", &alice).verbs;
    assert!(verbs.contains(&"rotate".to_string()), "control: the object lists its verbs: {verbs:?}");
    assert!(!verbs.contains(&"seal".to_string()), "no verb could call seal here: {verbs:?}");
    let off = r.exec.ctx().object_shape("a/b/c", &alice).verbs;
    assert!(off.contains(&"seal".to_string()), "off the mount the upload is an ordinary verb: {off:?}");
}

// ---- 11: no mount ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn no_mount_no_pin() {
    let r = rig_with(Opts { no_mount: true, quota_fuel: Some(1), ..Default::default() }, |_| {});
    let res = upload(&r, "x/secrets/y:seal", wat_unique(1300)).await;
    assert_eq!(res.status, StatusCode::CREATED, "seal is an ordinary name with no mount: {}", res.text);
    let dv = r.exec.registry().resolve("x/secrets/y", "seal").expect("the upload resolves");
    assert!(dv.native.is_none(), "nothing is pinned");
    // Control for the refusal cells: a deploy that runs does debit this measure.
    assert!(r.exec.quota_exceeded("alice").is_some(), "a performed deploy debits quota");
}
