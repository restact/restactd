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
    /// A mount other than [`MOUNT`].
    mount: Option<&'static str>,
    /// Leave the pin to the test, so it can upload first.
    late_pin: bool,
}

/// A host with a file secrets backend mounted at [`MOUNT`]; `setup` runs before the pin, as a stored load does.
fn rig_with(opts: Opts, setup: impl FnOnce(&WasmtimeExecutor)) -> Rig {
    let mount = opts.mount.unwrap_or(MOUNT);
    let dir = tempfile::tempdir().expect("tempdir");
    let secrets = dir.path().join("secrets.json");
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let backend: Arc<dyn SecretsBackend> = Arc::new(FileSecretsBackend::open(&secrets).expect("file backend"));
    if !opts.no_mount {
        exec.set_secrets_mount_pattern(Some(mount.to_string()));
        exec.set_secrets_backend(backend.clone());
    }
    if let Some(fuel) = opts.quota_fuel {
        exec.set_quotas(Some(fuel), None);
    }
    setup(&exec);
    if !opts.no_mount && !opts.late_pin {
        exec.pin_secret_seal(mount);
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
        st.secrets_mount = Some(mount.to_string());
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
        data_properties: props.into_iter().map(Into::into).collect(),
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

// ---- 12: a mount with a one-letter literal ------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn literal_mount_segments_stay_literal() {
    const LIT: &str = "x/{w}/secrets/{n}";
    const LIT_ROUTE: &str = "x/{id}/secrets/{id}:seal";
    let r = rig_with(Opts { mount: Some(LIT), ..Default::default() }, |_| {});
    let (doc, oas) = documents(&r, Some(&token("alice"))).await;
    assert_eq!(seal_entry(&doc).expect("seal is listed")["route"], LIT_ROUTE);
    let paths = seal_paths(&oas);
    assert!(paths.len() == 1 && paths[0].0.contains("/x/"), "{paths:?}");
    assert_eq!(r.exec.registry().info("x/a/secrets/b", "seal").expect("the pin").route, LIT_ROUTE);
    let own = upload(&r, "x/{a}/secrets/{b}:seal", wat_unique(1400)).await;
    assert_eq!((own.status, &own.json["detail"]), (StatusCode::FORBIDDEN, &json!(NATIVE_KEY)), "{}", own.text);
    let other = upload(&r, "y/{a}/secrets/{b}:seal", wat_unique(1401)).await;
    assert_eq!(other.status, StatusCode::CREATED, "another literal is off the mount: {}", other.text);
    let dv = r.exec.registry().resolve("y/a/secrets/b", "seal").expect("the upload resolves");
    assert!(dv.native.is_none(), "y/a/secrets/b is the upload's");
}

// ---- 13: a declared call to the pinned verb -------------------------------------------------------

async fn upload_calling(r: &Rig, route: &str, callee: &str, bytes: Vec<u8>) -> R {
    let uri = format!("/act/modules?verb={}&kind=action&exec=public&wall_ms=30000&calls={}", enc(route), enc(callee));
    call(r, "POST", &uri, Some(&token("alice")), Some("application/wasm"), bytes).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_edge_to_the_pin_records_no_owner() {
    let r = rig_with(Opts::default(), |e| {
        e.register_native_verb(
            "c/target:ok",
            NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
            Arc::new(|_| Ok(Vec::new())),
        );
    });
    for (i, callee) in ["a/secrets/b:seal", "c/target:ok"].into_iter().enumerate() {
        let res = upload_calling(&r, &format!("app/x{i}:go"), callee, wat_unique(1500 + i)).await;
        assert_eq!(res.status, StatusCode::CREATED, "{callee}: {}", res.text);
    }
    let pinned = r.store.deployment("app/x0:go").expect("read").expect("record");
    assert!(pinned.call_owners.is_empty(), "no owner is recorded for the pin: {:?}", pinned.call_owners);
    let record = serde_json::to_string(&pinned).expect("serialize");
    assert!(!record.contains(r"\u0000"), "PostgreSQL jsonb refuses U+0000: {record}");
    let ordinary = r.store.deployment("app/x1:go").expect("read").expect("record");
    assert_eq!(ordinary.call_owners.get("c/target:ok").map(String::as_str), Some("alice"), "other natives keep theirs");
}

/// The same deploy on the PostgreSQL store. Without a database URL it skips; under `RESTACT_TEST_REQUIRE_PG` it fails.
#[cfg(feature = "postgres")]
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_seal_call_edge_deploys() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        return;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let pg = crate::pg::test_support::connect(&url).expect("connect");
    let mut exec = WasmtimeExecutor::with_backends(
        pg.store.clone(),
        pg.coordinator.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
    exec.pin_secret_seal(MOUNT);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = pg.store.clone();
    st.coordinator = pg.coordinator.clone();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let route = format!("pgseal{nanos}/x:go");
    let uri = format!("/act/modules?verb={route}&kind=action&exec=public&calls=a/secrets/b:seal");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wat_unique(1510)))
        .expect("request");
    let resp = crate::grants::test_router(&Arc::new(st)).oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let stored = pg.store.deployment(&route).expect("read");
    pg.store.delete_deployment(&route).expect("clean up");
    assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    assert!(stored.expect("stored").call_owners.is_empty(), "no owner is recorded for the pin");
}

// ---- 14: removing a shadowed upload -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_shadowed_upload_is_removed_by_its_owner_only() {
    use StatusCode as S;
    const SHADOWED: &str = "a/secrets/gh:seal";
    let cases = [
        ("no If-Match", Some("alice"), None, S::NO_CONTENT),
        ("its own etag", Some("alice"), Some("own"), S::NO_CONTENT),
        ("any etag", Some("alice"), Some("*"), S::NO_CONTENT),
        ("a wrong etag", Some("alice"), Some("\"deadbeef\""), S::PRECONDITION_FAILED),
        ("a stranger", Some("bob"), None, S::FORBIDDEN),
        ("anonymous", None, None, S::UNAUTHORIZED),
    ];
    for (what, who, if_match, want) in cases {
        let r = rig_with(Opts { late_pin: true, ..Default::default() }, |_| {});
        let up = upload(&r, SHADOWED, wat_unique(1600)).await;
        assert_eq!(up.status, S::CREATED, "{what}: {}", up.text);
        let own = format!("\"{}\"", r.exec.verb_code(SHADOWED).expect("code").1);
        r.exec.pin_secret_seal(MOUNT);
        let mut req = Request::builder().method("DELETE").uri(format!("/act/{SHADOWED}/code"));
        if let Some(who) = who {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
        }
        if let Some(v) = if_match {
            req = req.header(header::IF_MATCH, if v == "own" { own.as_str() } else { v });
        }
        let req = req.body(Body::empty()).expect("request");
        let res = crate::grants::test_router(&r.st).oneshot(req).await.expect("response");
        assert_eq!(res.status(), want, "{what}");
        let held = r.store.deployments().expect("deployments").len();
        assert_eq!(held, usize::from(want != S::NO_CONTENT), "{what}");
        assert_pinned(&r.exec, "a/secrets/gh");
    }
}

/// A shadowed source upload's ETag is its source's, so the one its owner read before the mount removes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_shadowed_source_upload_is_removed_under_the_etag_of_its_source() {
    const SHADOWED: &str = "a/secrets/gh:seal";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(runner) = std::fs::read(&path) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    };
    let r = rig_with(Opts { late_pin: true, ..Default::default() }, |e| {
        e.register_script_runtime("text/javascript", &runner).expect("runner");
    });
    let uri = format!("/act/modules?verb={}&lang=text/javascript&kind=action&exec=public", enc(SHADOWED));
    let source = b"function invoke() { return {}; }".to_vec();
    let up = call(&r, "POST", &uri, Some(&token("alice")), Some("text/javascript"), source).await;
    assert_eq!(up.status, StatusCode::CREATED, "{}", up.text);
    let own = format!("\"{}\"", r.exec.verb_source(SHADOWED).expect("source").1);
    r.exec.pin_secret_seal(MOUNT);
    let req = Request::builder()
        .method("DELETE")
        .uri(format!("/act/{SHADOWED}/code"))
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::IF_MATCH, own)
        .body(Body::empty())
        .expect("request");
    let res = crate::grants::test_router(&r.st).oneshot(req).await.expect("response");
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(r.store.deployments().expect("deployments").is_empty());
}

/// With nothing uploaded at a mount route there is no code to remove, and the pin stays.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_code_of_a_mount_route_with_no_upload_is_404() {
    let r = rig();
    let res = call(&r, "DELETE", "/act/a/secrets/gh:seal/code", Some(&token("alice")), None, Vec::new()).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.text);
    assert_pinned(&r.exec, "a/secrets/gh");
}

// ---- 15: what a lookup costs and reaches ----------------------------------------------------------

#[test]
fn a_deep_lookup_joins_one_ancestor() {
    let r = rig();
    let deep = vec!["a"; 500].join("/");
    crate::registry::work::reset();
    assert!(r.exec.registry().resolve(&deep, "seal").is_none());
    assert_eq!(crate::registry::work::mount_join(), 1, "only the mount's depth is compared as a path");
}

#[test]
fn a_shallower_upload_serves_below_a_slot_and_not_the_slot() {
    for route in ["a", "a/secrets", "{x}"] {
        let r = rig_with(Opts::default(), |e| {
            e.registry().insert(route, "seal", uploaded(vec![]));
        });
        assert_pinned(&r.exec, "a/secrets/b");
        for below in ["a/secrets/b/c", "a/secrets/b/c/d"] {
            let dv = r.exec.registry().resolve(below, "seal").unwrap_or_else(|| panic!("{route} serves {below}"));
            assert!(dv.native.is_none(), "{route} at {below}");
        }
    }
}

#[test]
fn slashes_do_not_change_what_the_mount_answers() {
    let r = rig();
    for path in ["a/secrets/b", "/a/secrets/b", "a/secrets/b/", "//a//secrets//b//"] {
        assert_eq!(
            lookups(&r.exec, path).map(|l| l.map(|(native, _)| native)),
            [Some(true), Some(true), Some(true), Some(true)],
            "{path}"
        );
    }
    for path in ["a/secrets/", "//secrets/b", "a//b", "a/secrets/b/c/", ""] {
        assert_eq!(lookups(&r.exec, path), [None, None, None, None], "nothing is provided at {path:?}");
    }
}

// ---- 16: the boot warnings ------------------------------------------------------------------------

/// The warnings the pin logs for `routes`, each a stored upload.
fn boot_warnings(routes: &[String]) -> Vec<String> {
    let layer = CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("executor");
    for route in routes {
        exec.registry().insert(route, "seal", uploaded(vec![]));
    }
    crate::secrets::warn_shadowed_seal(&exec.pin_secret_seal(MOUNT));
    layer
        .events()
        .iter()
        .filter(|e| e.level == "WARN")
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.contains("server-provided seal"))
        .collect()
}

#[test]
fn boot_warnings_name_a_partial_overlap_and_are_capped() {
    let lines = boot_warnings(&["a/secrets/gh".to_string(), "{x}/{y}/{z}".to_string()]);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for (route, partial) in [("a/secrets/gh:seal", false), ("{id}/{id}/{id}:seal", true)] {
        let line = lines.iter().find(|m| m.contains(route)).unwrap_or_else(|| panic!("{route}: {lines:?}"));
        assert_eq!(line.contains("still serves its other paths"), partial, "{line}");
    }
    let lines = boot_warnings(&(0..25).map(|i| format!("a/secrets/n{i:02}")).collect::<Vec<_>>());
    assert_eq!(lines.len(), 21, "20 lines and the count of the rest: {lines:?}");
    assert!(lines[20].contains("5 more"), "{}", lines[20]);
}

// ---- 17: a covered upload a peer removed ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn reload_drops_a_dormant_upload_its_store_no_longer_holds() {
    let r = rig_with(Opts { late_pin: true, ..Default::default() }, |_| {});
    for (i, route) in ["a/secrets/gh:seal", "n/target:v"].into_iter().enumerate() {
        let up = upload(&r, route, wat_unique(1700 + i)).await;
        assert_eq!(up.status, StatusCode::CREATED, "{route}: {}", up.text);
    }
    r.exec.pin_secret_seal(MOUNT);
    r.exec.register_native_verb(
        "n/target:v",
        NativeVerbSpec::new(VerbKind::Action, public_policy("alice")),
        Arc::new(|_| Ok(Vec::new())),
    );
    let held = |path: &str, verb: &str| r.exec.registry().exists_exact_uploaded(path, verb);
    r.exec.reload_all();
    assert!(held("a/secrets/gh", "seal") && held("n/target", "v"), "control: a stored record stays");
    for route in ["a/secrets/gh:seal", "n/target:v"] {
        r.store.delete_deployment(route).expect("a peer's delete");
    }
    r.exec.reload_all();
    assert!(!held("a/secrets/gh", "seal"), "under the pin");
    assert!(!held("n/target", "v"), "under a native");
    assert_pinned(&r.exec, "a/secrets/gh");
    let res =
        call(&r, "POST", "/act/n/target:v", Some(&token("alice")), Some("application/json"), b"{}".to_vec()).await;
    assert_eq!(res.status, StatusCode::OK, "the native still answers: {}", res.text);
}
