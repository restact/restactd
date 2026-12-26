//! restactd#2334: creating an object whose path has more than 32 segments is `400 invalid-input`, on
//! every channel that creates, decided before the first ancestor walk. It is creation only: an object
//! already stored deeper (written straight to the store here) stays readable, writable and deletable.
//!
//! Every case loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL) and reports all failing cells together. The guest cells need
//! the obj-probe artifact and skip without it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

use crate::ancestry_guard::CreateOrigin;
use crate::app_state::AppState;
use crate::policy::{Policy, PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{Attrs, Store};
use crate::telemetry::facade::TARGET_GUEST_WASM;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::anchor_create_race_tests::Seals;
use crate::tests::anchored_definitions_tests::{raw, R};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, token_with, uniq, Backend, Scratch, SECRET};
use crate::tests::object_parsed_cap_tests::records;
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, WasmtimeExecutor};
use crate::InvokeError;
use crate::VerbKind;

const LIMIT: usize = 32;
const OVER: usize = LIMIT + 1;
pub(crate) const JSON: &str = "application/json";

pub(crate) fn name(prefix: &str) -> String {
    uniq(prefix).chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

/// A path of exactly `n` segments whose first is `root`.
fn deep(root: &str, n: usize) -> String {
    let p = format!("{root}{}", "/s".repeat(n - 1));
    assert_eq!(p.split('/').count(), n);
    p
}

/// [`Backend::scratch_also`], with one row under the tag so its cleanup has something to delete when every
/// write was refused.
fn scratch_also(b: &Backend, tag: &str, also: &[&str]) -> Scratch {
    let row = Attrs::from([("k".to_string(), Value::from("v"))]);
    b.store.put_attrs(&format!("{tag}-mark"), &row).expect("marker");
    b.scratch_also(tag, also)
}

pub(crate) fn scratch(b: &Backend, tag: &str) -> Scratch {
    scratch_also(b, tag, &[])
}

pub(crate) fn report(failures: Vec<String>) {
    assert!(failures.is_empty(), "{} case(s) failed:\n{}", failures.len(), failures.join("\n"));
}

pub(crate) struct Rig {
    pub(crate) st: Arc<AppState>,
    pub(crate) exec: Arc<WasmtimeExecutor>,
    pub(crate) fault: Arc<FaultStore>,
    pub(crate) seals: Arc<Seals>,
    pub(crate) owner: String,
    token: String,
}

fn rig(b: &Backend, atomic: bool, mount: Option<&str>) -> Rig {
    rig_on(b.store.clone(), atomic, mount, None)
}

/// [`rig`] over any store, with an optional connector prefix.
pub(crate) fn rig_on(backing: Arc<dyn Store>, atomic: bool, mount: Option<&str>, connector: Option<&str>) -> Rig {
    rig_with(backing, atomic, mount, connector, |_| {})
}

/// [`rig_on`] with more executor setup before it is shared.
pub(crate) fn rig_with(
    backing: Arc<dyn Store>,
    atomic: bool,
    mount: Option<&str>,
    connector: Option<&str>,
    setup: impl FnOnce(&mut WasmtimeExecutor),
) -> Rig {
    let fault = FaultStore::new(backing);
    let store: Arc<dyn Store> = fault.clone();
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_policy_inheritance(true);
    exec.set_atomic_invocation(atomic);
    exec.set_egress_connector_prefix(connector.map(str::to_string));
    let seals = Arc::new(Seals::default());
    if let Some(m) = mount {
        exec.set_secrets_mount_pattern(Some(m.to_string()));
        exec.set_secrets_backend(seals.clone());
    }
    setup(&mut exec);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.policy_inheritance = true;
    st.secrets_mount = mount.map(str::to_string);
    let owner = name("alice");
    let token = token(&owner);
    Rig { st: Arc::new(st), exec, fault, seals, owner, token }
}

impl Rig {
    async fn http(&self, method: &str, uri: &str, ctype: &str, body: &str) -> R {
        let ctype = (!body.is_empty()).then_some(ctype);
        raw(&self.st, method, &format!("/act/{uri}"), Some(&self.token), ctype, body).await
    }
    pub(crate) fn stored(&self, path: &str) -> Attrs {
        self.st.store.get_attrs(path).expect("get_attrs")
    }
    /// Straight to the store, past every creation rule.
    fn seed(&self, path: &str, extra: &[(&str, &str)]) {
        let mut a = Attrs::new();
        a.insert("k".into(), Value::from("v"));
        a.insert("$owner".into(), Value::from(self.owner.clone()));
        for (k, v) in extra {
            a.insert((*k).into(), Value::from(*v));
        }
        self.st.store.put_attrs(path, &a).expect("seed");
    }
    fn reads(&self) -> usize {
        self.fault.get_attrs_log().len()
    }
    /// Reads of a proper prefix of `path` since the log held `from` entries.
    fn ancestor_reads(&self, path: &str, from: usize) -> usize {
        let above: Vec<&str> = path.match_indices('/').map(|(i, _)| &path[..i]).collect();
        self.fault.get_attrs_log()[from..].iter().filter(|p| above.contains(&p.as_str())).count()
    }
}

/// The refusal names the limit and never the path, one of whose segments is `root`.
fn refusal(r: &R, root: &str) -> Result<(), String> {
    let detail = r.json["detail"].as_str().unwrap_or_default();
    if r.status == StatusCode::BAD_REQUEST
        && r.json["restact_code"] == "invalid-input"
        && detail.contains("32")
        && !detail.contains(root)
    {
        return Ok(());
    }
    Err(format!("wanted 400 invalid-input naming 32 and no path, got {} {}", r.status, brief(&r.text)))
}

fn brief(s: &str) -> String {
    s.chars().take(200).collect()
}

/// As [`refusal`], for one `ERR:<code>:<message>` line of a verb's answer.
fn line_refusal(line: &str, root: &str) -> Result<(), String> {
    match line.strip_prefix("ERR:invalid-input:") {
        Some(m) if m.contains("32") && !m.contains(root) => Ok(()),
        _ => Err(format!("wanted ERR:invalid-input naming 32 and no path, got '{}'", brief(line))),
    }
}

// ---- the data plane ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_data_plane_creation_past_32_segments_is_refused() {
    let anchoring = r#"{"k":"v","$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#;
    // (channel, method, content type, body). The data plane answers a leading slash `400` at any depth.
    let channels = [
        ("PUT json", "PUT", JSON, r#"{"k":"v"}"#),
        ("PUT empty object", "PUT", JSON, "{}"),
        ("PUT with its own marked policy", "PUT", JSON, anchoring),
        ("PUT binary", "PUT", "text/plain", "bytes"),
    ];
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig(&b, false, None);
        for (what, method, ctype, body) in channels {
            let n = format!("[{}] {what}", b.name);
            let root = name("dp");
            let _scratch = scratch(&b, &root);
            let path = deep(&root, LIMIT);
            let from = r.reads();
            let got = r.http(method, &path, ctype, body).await;
            assert!(got.status.is_success(), "{n} control at 32: {} {}", got.status, got.text);
            assert!(!r.stored(&path).is_empty(), "{n} control at 32: stored");
            // The log does see the walk, so an empty one below means there was none.
            assert!(r.ancestor_reads(&path, from) > 0, "{n}: the fixture saw no ancestor read at 32");

            let root = name("dp");
            let _scratch = scratch(&b, &root);
            let path = deep(&root, OVER);
            let from = r.reads();
            let got = r.http(method, &path, ctype, body).await;
            let walked = r.ancestor_reads(&path, from);
            if let Err(e) = refusal(&got, &root) {
                failures.push(format!("{n} at 33: {e}"));
            }
            if walked != 0 {
                failures.push(format!("{n} at 33: {walked} ancestor reads before the refusal"));
            }
            if !r.stored(&path).is_empty() {
                failures.push(format!("{n} at 33: the object was stored"));
            }
        }
    }
    report(failures);
}

fn principal(subject: &str) -> crate::auth::Principal {
    crate::auth::Principal {
        subject: Some(subject.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: BTreeMap::new(),
        sub_scope: None,
    }
}

// ---- sealed secrets ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_born_past_32_segments_is_refused_before_the_backend() {
    let mut failures = Vec::new();
    for b in backends() {
        for n_seg in [LIMIT, OVER] {
            for seal in [false, true] {
                let n = format!("[{}] {} at {n_seg}", b.name, if seal { "seal" } else { "PUT on the mount" });
                let root = name("se");
                let _scratch = scratch(&b, &root);
                let dir = format!("{}/secrets", deep(&root, n_seg - 2));
                let r = rig(&b, false, Some(&format!("{dir}/{{name}}")));
                let path = format!("{dir}/one");
                assert_eq!(path.split('/').count(), n_seg);
                let from = r.reads();
                let answer: Result<(), String> = if seal {
                    let who = principal(&r.owner);
                    match r.exec.secret_seal(
                        &path,
                        &who,
                        zeroize::Zeroizing::new(b"v".to_vec()),
                        None,
                        CreateOrigin::REQUEST,
                    ) {
                        Ok(_) => Err("wanted invalid-input naming 32, got stored".into()),
                        Err(crate::InvokeError::BadRequest(d)) if d.contains("32") && !d.contains(&root) => Ok(()),
                        Err(e) => Err(format!("wanted invalid-input naming 32, got {e:?}")),
                    }
                } else {
                    // An empty slot: the value itself only goes through `seal`.
                    let got = r.http("PUT", &path, JSON, "{}").await;
                    refusal(&got, &root)
                };
                let walked = r.ancestor_reads(&path, from);
                let (puts, stored) = (r.seals.puts.load(Ordering::SeqCst), !r.stored(&path).is_empty());
                if n_seg == LIMIT {
                    assert_eq!((puts, stored), (usize::from(seal), true), "{n} control: stored; {answer:?}");
                    assert!(walked > 0, "{n}: the fixture saw no ancestor read at 32");
                    continue;
                }
                if let Err(e) = answer {
                    failures.push(format!("{n}: {e}"));
                }
                if walked != 0 || puts != 0 || stored {
                    failures.push(format!("{n}: ancestor reads {walked}, backend writes {puts}, stored {stored}"));
                }
            }
        }
    }
    report(failures);
}

// ---- the verb tier and native verbs ---------------------------------------------------------------

/// Runs `set k v`, `setat <path> k v`, `setsubject k`, `setsubjectat <path> k`, `remove k`,
/// `removeat <path> k`, `delete` and `deleteat <path>` lines, answering one line each.
fn script() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        // `/mcp` sends its `input` as JSON, here one string.
        let input = serde_json::from_slice::<String>(ctx.input())
            .unwrap_or_else(|_| String::from_utf8_lossy(ctx.input()).to_string());
        let out: Vec<String> = input
            .lines()
            .filter(|l| *l != "multi")
            .map(|line| {
                let w: Vec<&str> = line.split(' ').collect();
                let r = match w[0] {
                    "set" => ctx.set(w[1], w[2]),
                    "setat" => ctx.set_at(w[1], w[2], w[3]),
                    "setsubject" => ctx.set_subject(w[1]),
                    "setsubjectat" => ctx.set_subject_at(w[1], w[2]),
                    "remove" => ctx.remove(w[1]),
                    "removeat" => ctx.remove_at(w[1], w[2]),
                    "delete" => ctx.delete(),
                    "deleteat" => ctx.delete_at(w[1]),
                    other => panic!("unknown line {other}"),
                };
                match r {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("ERR:{}:{}", e.code, e.message),
                }
            })
            .collect();
        Ok(out.join("\n").into_bytes())
    })
}

pub(crate) fn spec(owner: &str) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(owner));
    s.granted_data = true;
    s.limits.wall_clock_ms = 30_000;
    s
}

/// [`spec`] with a shared property `s`.
fn wide(owner: &str) -> NativeVerbSpec {
    let mut s = spec(owner);
    s.data_properties = vec![PropertyDef {
        name: "s".into(),
        scope: PropScope::Shared,
        final_: false,
        ty: None,
        default: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
    }];
    s
}

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";

pub(crate) fn have_probe() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL);
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
            None
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Verb<'a> {
    Native,
    Guest(&'a [u8]),
}

impl Verb<'_> {
    /// Put this verb at `<pattern>:run`, owned by the rig's owner.
    async fn deploy(self, r: &Rig, pattern: &str) {
        self.deploy_as(r, pattern, "run", spec(&r.owner)).await;
    }

    /// As [`Verb::deploy`] at `<pattern>:run`, declaring the shared property `s`.
    async fn deploy_wide(self, r: &Rig, pattern: &str) {
        self.deploy_as(r, pattern, "run", wide(&r.owner)).await;
        if let Verb::Guest(_) = self {
            let props = json!({ "dataProperties": [
                { "name": "s", "scope": "shared", "acl": { "read": ["public"], "write": ["public"] } }
            ]});
            let got = r.http("PUT", &format!("{pattern}:run/props"), JSON, &props.to_string()).await;
            assert_eq!(got.status, StatusCode::NO_CONTENT, "declare the shared property: {}", got.text);
        }
    }

    pub(crate) async fn deploy_as(self, r: &Rig, pattern: &str, verb: &str, spec: NativeVerbSpec) {
        let wasm = match self {
            Verb::Native => return r.exec.register_native_verb(&format!("{pattern}:{verb}"), spec, script()),
            Verb::Guest(w) => w,
        };
        let q = format!("verb={pattern}:{verb}&kind=action&exec=public&wall_ms=30000&object=allow");
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/act/modules?{q}"))
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {}", r.token))
            .header(axum::http::header::CONTENT_TYPE, "application/wasm")
            .body(axum::body::Body::from(wasm.to_vec()))
            .expect("request");
        let got = crate::tests::anchored_definitions_tests::raw_send(&r.st, req).await;
        assert_eq!(got.status, StatusCode::CREATED, "deploy obj-probe at {pattern}: {}", got.text);
    }
}

async fn run(r: &Rig, path: &str, ops: &str) -> R {
    r.http("POST", &format!("{path}:run"), "text/plain", &format!("multi\n{ops}")).await
}

/// Every creating operation on ANOTHER object, `{p}` standing for its path.
fn foreign_ops(verb: Verb<'_>) -> Vec<&'static str> {
    match verb {
        Verb::Native => vec!["setat {p} k v", "setsubjectat {p} k"],
        Verb::Guest(_) => vec![
            "setat {p} k v",
            "setat /{p} k v",
            "setatj {p} k \"v\"",
            r#"cas {p} k "v" -"#,
            "setbytesat {p} text/plain x",
            "setsubjectat {p} k",
        ],
    }
}

/// Every creating operation on the BOUND object.
fn bound_ops(verb: Verb<'_>) -> Vec<&'static str> {
    match verb {
        Verb::Native => vec!["set k v", "setsubject k"],
        Verb::Guest(_) => vec!["set k v", "setj k \"v\"", "setbytes text/plain x", "setsubject k"],
    }
}

async fn foreign_matrix(verb: Verb<'_>, label: &str) {
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let r = rig(&b, atomic, None);
            let home = name("hm");
            let _home = scratch(&b, &home);
            verb.deploy(&r, &format!("{home}/{{id}}")).await;
            for op in foreign_ops(verb) {
                // A compare-and-swap is not admitted under atomic invocation at any depth.
                if atomic && op.starts_with("cas") {
                    continue;
                }
                let n = format!("[{} {label} atomic={atomic}] {op}", b.name);
                let root = name("fo");
                let _scratch = scratch(&b, &root);
                let path = deep(&root, LIMIT);
                let from = r.reads();
                let got = run(&r, &format!("{home}/x"), &op.replace("{p}", &path)).await;
                assert_eq!((got.status, got.text.as_str()), (StatusCode::OK, "ok"), "{n} control at 32");
                assert!(!r.stored(&path).is_empty(), "{n} control at 32: stored");
                assert!(r.ancestor_reads(&path, from) > 0, "{n}: the fixture saw no ancestor read at 32");

                let root = name("fo");
                let _scratch = scratch(&b, &root);
                let path = deep(&root, OVER);
                let from = r.reads();
                let got = run(&r, &format!("{home}/x"), &op.replace("{p}", &path)).await;
                let walked = r.ancestor_reads(&path, from);
                if let Err(e) = line_refusal(&got.text, &root) {
                    failures.push(format!("{n} at 33: {e}"));
                }
                if walked != 0 {
                    failures.push(format!("{n} at 33: {walked} ancestor reads before the refusal"));
                }
                if !r.stored(&path).is_empty() {
                    failures.push(format!("{n} at 33: the object was stored"));
                }
            }
        }
    }
    report(failures);
}

async fn bound_matrix(verb: Verb<'_>, label: &str) {
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let r = rig(&b, atomic, None);
            for n_seg in [LIMIT, OVER] {
                for op in bound_ops(verb) {
                    let n = format!("[{} {label} atomic={atomic}] {op} at {n_seg}", b.name);
                    let root = name("bo");
                    let _scratch = scratch(&b, &root);
                    let stem = deep(&root, n_seg - 1);
                    verb.deploy(&r, &format!("{stem}/{{id}}")).await;
                    let path = format!("{stem}/x");
                    // What the invocation itself reads above the object, with nothing to write.
                    let from = r.reads();
                    let got = run(&r, &path, "").await;
                    assert_eq!(got.status, StatusCode::OK, "{n}: the verb runs: {}", got.text);
                    let idle = r.ancestor_reads(&path, from);
                    let from = r.reads();
                    let got = run(&r, &path, op).await;
                    let walked = r.ancestor_reads(&path, from);
                    let stored = !r.stored(&path).is_empty();
                    if n_seg == LIMIT {
                        assert_eq!((got.status, got.text.as_str()), (StatusCode::OK, "ok"), "{n} control");
                        assert!(stored, "{n} control: stored");
                        continue;
                    }
                    if let Err(e) = line_refusal(&got.text, &root) {
                        failures.push(format!("{n}: {e}"));
                    }
                    if walked > idle {
                        failures.push(format!("{n}: the refused write walked ({walked} ancestor reads, idle {idle})"));
                    }
                    if stored {
                        failures.push(format!("{n}: the object was stored"));
                    }
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_native_write_creating_another_object_past_32_segments_is_refused() {
    foreign_matrix(Verb::Native, "native").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_native_write_creating_its_bound_object_past_32_segments_is_refused() {
    bound_matrix(Verb::Native, "native").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_write_creating_another_object_past_32_segments_is_refused() {
    let Some(wasm) = have_probe() else { return };
    foreign_matrix(Verb::Guest(&wasm), "guest").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_write_creating_its_bound_object_past_32_segments_is_refused() {
    let Some(wasm) = have_probe() else { return };
    bound_matrix(Verb::Guest(&wasm), "guest").await;
}

/// Control: a property declared shared is stored under its definition, not on the object, so writing one
/// creates no object and meets no limit.
#[tokio::test(flavor = "multi_thread")]
async fn control_a_native_shared_property_write_below_a_deeper_definition_works() {
    for b in backends() {
        for atomic in [false, true] {
            let r = rig(&b, atomic, None);
            for existing in [false, true] {
                let n = format!("[{} atomic={atomic} existing={existing}]", b.name);
                let root = name("sh");
                let stem = deep(&root, LIMIT);
                let pattern = format!("{stem}/{{id}}");
                let key = format!("@shared/{pattern}");
                let _scratch = scratch_also(&b, &root, &[&key]);
                Verb::Native.deploy_wide(&r, &pattern).await;
                let path = format!("{stem}/x");
                assert_eq!(path.split('/').count(), OVER);
                if existing {
                    r.seed(&path, &[]);
                }
                let got = run(&r, &path, "set s x").await;
                assert_eq!((got.status, got.text.as_str()), (StatusCode::OK, "ok"), "{n}");
                assert_eq!(r.stored(&key).get("s"), Some(&Value::from("x")), "{n}: the shared value is stored");
                assert_eq!(!r.stored(&path).is_empty(), existing, "{n}: no object is created");
            }
        }
    }
}

// ---- seeds ---------------------------------------------------------------------------------------

#[test]
fn a_seeded_object_past_32_segments_is_refused() {
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig(&b, false, None);
        for n_seg in [LIMIT, OVER] {
            let n = format!("[{}] seed at {n_seg}", b.name);
            let root = name("sd");
            let _scratch = scratch(&b, &root);
            let path = deep(&root, n_seg);
            let dir = tempfile::tempdir().expect("tempdir");
            let manifest = json!({ "restact_seed": 1, "entries": [{ "object": path, "members": { "k": "v" } }] });
            std::fs::write(dir.path().join("restact-seed.json"), manifest.to_string()).expect("manifest");
            let dirs = [std::fs::canonicalize(dir.path()).expect("canonical")];
            let rules = crate::write_rules::WriteRules::from_state(&r.st);
            let got = crate::seed::plan(&rules, &dirs).and_then(|plan| crate::seed::apply(&r.st, &plan));
            let stored = !r.stored(&path).is_empty();
            if n_seg == LIMIT {
                assert!(got.is_ok() && stored, "{n} control: {:?}", got.map_err(|e| e.to_string()));
                continue;
            }
            match got {
                Err(e) if e.to_string().contains("32 segments") => {}
                other => failures.push(format!(
                    "{n}: wanted a refusal naming 32 segments, got {:?}",
                    other.map_err(|e| e.to_string())
                )),
            }
            if stored {
                failures.push(format!("{n}: the object was stored"));
            }
        }
    }
    report(failures);
}

// ---- the /mcp facet -------------------------------------------------------------------------------

/// The facet writes an object only through a verb it calls, so `call_action` is its creating channel.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_call_action_creating_past_32_segments_is_refused() {
    let mut failures = Vec::new();
    for b in backends() {
        let mut r = rig(&b, false, None);
        Arc::get_mut(&mut r.st).expect("state not shared yet").mcp_enabled = true;
        let home = name("hm");
        let _home = scratch(&b, &home);
        Verb::Native.deploy(&r, &format!("{home}/{{id}}")).await;
        for segments in [LIMIT, OVER] {
            let n = format!("[{}] at {segments}", b.name);
            let root = name("mc");
            let _scratch = scratch(&b, &root);
            let path = deep(&root, segments);
            let params = json!({"name": "call_action", "arguments": {
                "route": format!("{home}/x:run"), "input": format!("setat {path} k v")}});
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "localhost")
                .header("authorization", format!("Bearer {}", r.token))
                .header("content-type", JSON)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-11-25")
                .body(axum::body::Body::from(call.to_string()))
                .expect("request");
            let got = crate::tests::anchored_definitions_tests::raw_send(&r.st, req).await;
            let text = got.json["result"]["content"][0]["text"].as_str().unwrap_or_default();
            let stored = !r.stored(&path).is_empty();
            let ok =
                if segments == LIMIT { text == "ok" && stored } else { line_refusal(text, &root).is_ok() && !stored };
            if !ok {
                failures.push(format!("{n}: stored {stored}, answered {} {}", got.status, brief(&got.text)));
            }
        }
    }
    report(failures);
}

// ---- already stored deeper ------------------------------------------------------------------------

/// Control: the limit is on creation. Nothing here may be refused.
#[tokio::test(flavor = "multi_thread")]
async fn control_an_object_stored_deeper_is_read_written_and_deleted() {
    let wasm = have_probe();
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("[{} atomic={atomic}]", b.name);
            let r = rig(&b, atomic, None);
            let root = name("ex");
            let _scratch = scratch(&b, &root);
            let home = name("hm");
            let _home = scratch(&b, &home);

            let path = deep(&root, OVER);
            r.seed(&path, &[]);
            let got = r.http("GET", &path, JSON, "").await;
            assert_eq!(got.status, StatusCode::OK, "{n} GET: {}", got.text);
            for (method, ctype, body) in [("PUT", JSON, r#"{"k":"2"}"#), ("PUT", "text/plain", "bytes")] {
                let got = r.http(method, &path, ctype, body).await;
                assert!(got.status.is_success(), "{n} {method} {ctype}: {} {}", got.status, got.text);
            }

            let mut verbs = vec![(Verb::Native, "native")];
            if let Some(w) = wasm.as_deref() {
                verbs.push((Verb::Guest(w), "guest"));
            }
            for (verb, label) in verbs {
                let via = format!("{home}{label}");
                let _via = scratch(&b, &via);
                verb.deploy(&r, &format!("{via}/{{id}}")).await;
                for op in foreign_ops(verb) {
                    if atomic && op.starts_with("cas") {
                        continue;
                    }
                    r.seed(&path, &[]);
                    // The probe's compare-and-set expects the stored string.
                    let op = op.replace(r#""v" -"#, r#""w" t:v"#).replace("{p}", &path);
                    let got = run(&r, &format!("{via}/x"), &op).await;
                    assert_eq!(got.text, "ok", "{n} {label} {op}");
                }
                let stem = deep(&format!("{root}{label}"), LIMIT);
                let _bound = scratch(&b, &format!("{root}{label}"));
                verb.deploy(&r, &format!("{stem}/{{id}}")).await;
                let bound = format!("{stem}/x");
                for op in bound_ops(verb) {
                    r.seed(&bound, &[]);
                    let got = run(&r, &bound, op).await;
                    assert_eq!(got.text, "ok", "{n} {label} bound {op}");
                }
            }

            let got = r.http("DELETE", &path, JSON, "").await;
            assert_eq!(got.status, StatusCode::NO_CONTENT, "{n} DELETE: {}", got.text);
            assert!(r.stored(&path).is_empty(), "{n} deleted");

            // A deep anchor: its delete also writes the host's own record of it.
            let anchor = deep(&format!("{root}a"), OVER);
            let _anchor = scratch(&b, &format!("{root}a"));
            r.seed(
                &anchor,
                &[("$policy", r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#)],
            );
            let got = r.http("DELETE", &anchor, JSON, "").await;
            assert_eq!(got.status, StatusCode::NO_CONTENT, "{n} DELETE of a deep anchor: {}", got.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn control_a_secret_stored_deeper_rotates() {
    for b in backends() {
        let root = name("se");
        let _scratch = scratch(&b, &root);
        let dir = format!("{}/secrets", deep(&root, OVER - 2));
        let r = rig(&b, false, Some(&format!("{dir}/{{name}}")));
        let path = format!("{dir}/one");
        r.seed(&path, &[("version", "1"), ("$policy", &crate::secrets::birth_policy_json())]);
        let got = r.exec.secret_seal(
            &path,
            &principal(&r.owner),
            zeroize::Zeroizing::new(b"v".to_vec()),
            None,
            CreateOrigin::REQUEST,
        );
        assert!(got.is_ok(), "[{}] rotate: {:?}", b.name, got.err());
        assert_eq!(r.seals.puts.load(Ordering::SeqCst), 1, "[{}] the backend was written", b.name);
    }
}

/// Deleting a deeper object and writing it again is a creation.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_deeper_object_cannot_be_created_again() {
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig(&b, false, None);
        let root = name("re");
        let _scratch = scratch(&b, &root);
        let path = deep(&root, OVER);
        r.seed(&path, &[]);
        let got = r.http("DELETE", &path, JSON, "").await;
        assert_eq!(got.status, StatusCode::NO_CONTENT, "[{}] control DELETE: {}", b.name, got.text);
        let got = r.http("PUT", &path, JSON, r#"{"k":"v"}"#).await;
        if let Err(e) = refusal(&got, &root) {
            failures.push(format!("[{}] {e}", b.name));
        }
    }
    report(failures);
}

/// The verb writes a stored object, which is deleted before the commit. A bound write is held until then,
/// and in an atomic invocation a write to another object is too.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_does_not_create_a_deeper_object_deleted_since_the_call() {
    let logs = CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let dropped = || {
        let dropped = ["dropped bound object.set create", "atomic-invocation commit DISCARDED (creating"];
        logs.events()
            .into_iter()
            .filter(|e| e.target == TARGET_GUEST_WASM)
            .filter(|e| e.fields.get("message").is_some_and(|m| dropped.iter().any(|d| m.contains(d))))
            .count()
    };
    let mut failures = Vec::new();
    for b in backends() {
        for (atomic, foreign) in [(false, false), (true, false), (true, true)] {
            let r = rig(&b, atomic, None);
            for segments in [LIMIT, OVER] {
                let n = format!("[{} atomic={atomic} foreign={foreign}] at {segments}", b.name);
                let (root, home) = (name("dl"), name("hm"));
                let (_scratch, _home) = (scratch(&b, &root), scratch(&b, &home));
                let path = deep(&root, segments);
                r.seed(&path, &[]);
                let bound = if foreign { format!("{home}/x") } else { path.clone() };
                let (store, gone) = (r.st.store.clone(), path.clone());
                let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
                    let wrote = if foreign { ctx.set_at(&gone, "k2", "v") } else { ctx.set("k2", "v") };
                    wrote.expect("held write");
                    store.delete_attrs(&gone).expect("delete");
                    Ok(b"ok".to_vec())
                });
                let (parent, _) = bound.rsplit_once('/').expect("a parent");
                r.exec.register_native_verb(&format!("{parent}/{{id}}:drop"), spec(&r.owner), handler);
                let fired = Arc::new(AtomicUsize::new(0));
                let (parent, _) = path.rsplit_once('/').expect("a parent");
                for hook in ["onCreate", "onChange"] {
                    let fired = fired.clone();
                    let count: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
                        fired.fetch_add(1, Ordering::SeqCst);
                        Ok(Vec::new())
                    });
                    r.exec.register_native_verb(&format!("{parent}/{{id}}:{hook}"), spec(&r.owner), count);
                }
                let before = dropped();
                let got = r.http("POST", &format!("{bound}:drop"), "text/plain", "").await;
                let created = !r.stored(&path).is_empty();
                let events = r.exec.event_bus().subscribe(&path, 0).0.len();
                let fired = fired.load(Ordering::SeqCst);
                let logged = dropped() - before;
                if segments == LIMIT {
                    assert!(got.status == StatusCode::OK && created, "{n} control: {} {}", got.status, got.text);
                    assert!(events > 0 && fired > 0 && logged == 0, "{n} control: {events} {fired} {logged}");
                    continue;
                }
                if events != 0 || fired != 0 || logged != 1 {
                    failures.push(format!("{n}: {events} events, {fired} hooks, {logged} log lines"));
                }
                if created {
                    failures.push(format!("{n}: the object was created again"));
                }
                // A policy discard at commit: the call answers as it would without the write.
                if got.status != StatusCode::OK {
                    failures.push(format!("{n}: answered {} {}", got.status, got.text));
                }
            }
        }
    }
    report(failures);
}

/// An isolation worker drops the same write. Its verb deletes the bound object at the call, then commits.
#[tokio::test(flavor = "multi_thread")]
async fn an_isolation_worker_does_not_create_a_deeper_object_deleted_since_the_call() {
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm");
    let Ok(wasm) = std::fs::read(probe) else {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            "obj_remove_probe.wasm",
        );
        return;
    };
    let host = crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds");
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore");
    let store: Arc<dyn Store> = Arc::new(fs);
    let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    let bus = inner.event_bus();
    let data = Some(dir.path().to_str().expect("utf8").to_string());
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, data).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(host);
    let pe = Arc::new(pe);
    let st = crate::tests::http_tests::mk_state(pe.clone(), Some(SECRET.to_vec()), Default::default());
    let owner = name("alice");
    let who = token(&owner);
    for segments in [LIMIT, OVER] {
        let path = deep(&name("iso"), segments);
        let (parent, _) = path.rsplit_once('/').expect("a parent");
        let route = format!(
            "/act/modules?verb={parent}/{{id}}:wrun&kind=action&exec=public&object=allow&calls=*:wrun&wall_ms=30000"
        );
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(route)
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {who}"))
            .header(axum::http::header::CONTENT_TYPE, "application/wasm")
            .body(axum::body::Body::from(wasm.clone()))
            .expect("request");
        let got = crate::tests::anchored_definitions_tests::raw_send(&st, req).await;
        assert_eq!(got.status, StatusCode::CREATED, "deploy: {}", got.text);
        let mut row = Attrs::new();
        row.insert("$owner".to_string(), json!(owner));
        store.put_attrs(&path, &row).expect("seed");
        let ops = format!("set k2 v\ncall {parent}/other:wrun delat {path}");
        let got = raw(&st, "POST", &format!("/act/{path}:wrun"), Some(&who), Some("text/plain"), &ops).await;
        assert_eq!(got.status, StatusCode::OK, "at {segments}: {}", got.text);
        assert_eq!(got.text, "ok\nok", "at {segments}: control: both calls answered");
        let stored = store.get_attrs(&path).expect("get_attrs");
        let names = bus.subscribe(&path, 0).0.into_iter().map(|e| e.name).collect::<Vec<_>>();
        if segments == LIMIT {
            assert_eq!(stored.get("k2"), Some(&json!("v")), "control: the write creates the object again");
            assert_eq!(names, ["onDelete", "onCreate"], "control");
        } else {
            assert!(stored.is_empty(), "at {segments}: the object was created again: {stored:?}");
            assert_eq!(names, ["onDelete"], "at {segments}");
        }
    }
}

// ---- what a caller without the right to write learns ----------------------------------------------

/// A path over the byte cap answers `400` before authorization; depth answers in the same place, and a
/// stored deeper object the caller may not read answers as an absent one does.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_may_not_write_is_answered_as_for_a_path_over_the_byte_cap() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        let n = b.name;
        let r = rig(&b, false, None);
        let root = name("au");
        let _scratch = scratch(&b, &root);
        let bob = token(&name("bob"));
        let got = r
            .http(
                "PUT",
                &root,
                JSON,
                r#"{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}"#,
            )
            .await;
        assert_eq!(got.status, StatusCode::CREATED, "[{n}] anchor: {}", got.text);
        let hidden = deep(&root, OVER);
        r.seed(&hidden, &[]);
        let absent = format!("{}/t", deep(&root, OVER - 1));
        let put = |path: String, who: Option<String>| {
            let st = r.st.clone();
            async move { raw(&st, "PUT", &format!("/act/{path}"), who.as_deref(), Some(JSON), r#"{"k":"v"}"#).await }
        };
        let long = put(format!("{root}/{}", "x".repeat(1100)), Some(bob.clone())).await;
        assert_eq!(long.status, StatusCode::BAD_REQUEST, "[{n}] control: the byte cap comes first: {}", long.text);
        let anon = put(absent.clone(), None).await;
        assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "[{n}] control: anonymous: {}", anon.text);
        let get = raw(&r.st, "GET", &format!("/act/{hidden}"), Some(&bob), None, "").await;
        assert_eq!(get.status, StatusCode::NOT_FOUND, "[{n}] control: bob cannot read it: {}", get.text);

        let free = put(absent.clone(), Some(bob.clone())).await;
        let taken = put(hidden.clone(), Some(bob.clone())).await;
        for (what, got) in [("absent", &free), ("stored and unreadable", &taken)] {
            if let Err(e) = refusal(got, &root) {
                failures.push(format!("[{n}] bob PUT, {what}: {e}"));
            }
        }
        if (free.status, &free.json["detail"]) != (taken.status, &taken.json["detail"]) {
            failures.push(format!("[{n}] absent and stored differ: {} / {}", free.status, taken.status));
        }
        // A stored object with no `$owner` meets the creation gate too.
        let bare = format!("{}/u", deep(&root, OVER - 1));
        r.st.store.put_attrs(&bare, &Attrs::from([("k".to_string(), Value::from("v"))])).expect("seed");
        let got = put(bare.clone(), Some(bob.clone())).await;
        if (free.status, &free.json["detail"]) != (got.status, &got.json["detail"]) {
            failures.push(format!("[{n}] absent and ownerless differ: {} / {}", free.status, got.status));
        }

        // Readable but not writable: the object exists for this caller, so the ordinary refusal stands.
        let open = deep(&format!("{root}o"), OVER);
        let _open = scratch(&b, &format!("{root}o"));
        r.seed(&open, &[("$policy", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#)]);
        let got = put(open, Some(bob.clone())).await;
        assert_eq!(got.status, StatusCode::FORBIDDEN, "[{n}] control: readable, not writable: {}", got.text);

        let Some(w) = wasm.as_deref() else { continue };
        let home = name("hm");
        let _home = scratch(&b, &home);
        Verb::Guest(w).deploy(&r, &format!("{home}/{{id}}")).await;
        let mut lines = Vec::new();
        for path in [&absent, &hidden] {
            let got = raw(
                &r.st,
                "POST",
                &format!("/act/{home}/x:run"),
                Some(&bob),
                Some("text/plain"),
                &format!("setat {path} k v"),
            )
            .await;
            lines.push(format!("{} {}", got.status, brief(&got.text)));
            if got.json["restact_code"] != "invalid-input" || !got.text.contains("32") {
                failures
                    .push(format!("[{n}] bob set-at: wanted invalid-input naming 32, got {}", lines[lines.len() - 1]));
            }
        }
        if lines[0] != lines[1] {
            failures.push(format!("[{n}] bob set-at tells absent from stored: {lines:?}"));
        }
    }
    report(failures);
}

// ---- absent, stored and hidden, stored with no owner ----------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Above {
    /// A marked ancestor the caller may neither read nor write under.
    Private,
    /// A marked ancestor the caller may read and not write under.
    Readable,
    Nothing,
    /// A marked ancestor whose policy does not parse.
    Broken,
}

const EVERY_ABOVE: [Above; 4] = [Above::Private, Above::Readable, Above::Nothing, Above::Broken];
const HIDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

impl Above {
    fn seed(self, r: &Rig, root: &str) {
        let policy = match self {
            Above::Private => r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#,
            Above::Readable => r#"{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}"#,
            Above::Nothing => return,
            Above::Broken => "{",
        };
        r.seed(root, &[("$policy", policy)]);
    }

    /// The policy a stored row needs of its own to be hidden from the caller.
    fn own(self) -> Option<&'static str> {
        matches!(self, Above::Readable | Above::Nothing).then_some(HIDING)
    }
}

#[derive(Clone, Copy)]
enum How {
    /// Method, query, one header, content type, body.
    Http(&'static str, &'static str, Option<(&'static str, &'static str)>, &'static str, &'static str),
    /// One line run by the named verb bound to the target.
    Bound(&'static str, &'static str),
    /// One line, `{p}` the target, run by the named verb bound elsewhere.
    Foreign(&'static str, &'static str),
}

/// Name, how, and whether a free path would be created by it.
const EVERY_OP: &[(&str, How, bool)] = &[
    ("PUT json", How::Http("PUT", "", None, JSON, r#"{"k":"v"}"#), true),
    ("PUT if-none-match", How::Http("PUT", "", Some(("if-none-match", "*")), JSON, r#"{"k":"v"}"#), true),
    ("PUT if-match", How::Http("PUT", "", Some(("if-match", "\"x\"")), JSON, r#"{"k":"v"}"#), true),
    ("PUT binary", How::Http("PUT", "", None, "text/plain", "x"), true),
    ("PATCH", How::Http("PATCH", "", None, "application/merge-patch+json", r#"{"k":"v"}"#), false),
    ("GET", How::Http("GET", "", None, "", ""), false),
    ("GET ?meta=access", How::Http("GET", "?meta=access", None, "", ""), false),
    ("DELETE", How::Http("DELETE", "", None, "", ""), false),
    ("set", How::Bound("nat", "set k v"), true),
    ("set-subject", How::Bound("nat", "setsubject k"), true),
    ("remove", How::Bound("nat", "remove k"), false),
    ("delete", How::Bound("nat", "delete"), false),
    ("set-at", How::Foreign("nat", "setat {p} k v"), true),
    ("set-subject-at", How::Foreign("nat", "setsubjectat {p} k"), true),
    ("remove-at", How::Foreign("nat", "removeat {p} k"), false),
    ("delete-at", How::Foreign("nat", "deleteat {p}"), false),
    ("set-bytes", How::Bound("run", "setbytes text/plain x"), true),
    ("set-at-if", How::Foreign("run", r#"cas {p} k "v" -"#), true),
    ("set-bytes-at", How::Foreign("run", "setbytesat {p} text/plain x"), true),
];

/// One answer as the caller sees it, the path written `{p}`. A creation that went through is `ok`.
fn answer(got: &R, path: &str, creates: bool) -> String {
    let text = if got.text.starts_with("ERR:") {
        got.text.clone()
    } else if got.status.is_success() && creates {
        "ok".to_string()
    } else if got.status.is_success() {
        format!("ok {} {}", got.status.as_u16(), brief(&got.text))
    } else {
        let code = got.json["restact_code"].as_str().unwrap_or_default();
        format!("{} {code} {}", got.status.as_u16(), got.json["detail"].as_str().unwrap_or_default())
    };
    text.replace(path, "{p}")
}

fn is_depth(a: &str) -> bool {
    a.contains("32") && ["400 invalid-input", "ERR:invalid-input:", "BadRequest"].iter().any(|p| a.starts_with(p))
}

/// Holds the three answers to the rule: alike, except where the free path lets the caller act, and past the
/// limit every creating write gets the depth answer. With no ancestor rule a row with no owner is its first
/// writer's to take, so a write of it may go through.
fn judge(cell: &str, above: Above, segments: usize, creates: bool, got: &[String; 3], failures: &mut Vec<String>) {
    let [absent, owned, ownerless] = got;
    let taken = above == Above::Nothing && (ownerless.starts_with("ok") || ownerless.contains("precondition-failed"));
    let alike = if segments == OVER && creates {
        is_depth(absent) && is_depth(owned) && (is_depth(ownerless) || taken)
    } else {
        (absent == owned || (above == Above::Nothing && absent.starts_with("ok"))) && (owned == ownerless || taken)
    };
    if !alike {
        failures.push(format!("{cell}:\n    absent    {absent}\n    owned     {owned}\n    ownerless {ownerless}"));
    }
}

/// A row the caller cannot read: with `owner`, or with none.
fn hidden_row(r: &Rig, path: &str, above: Above, owned: bool, secret: bool) {
    let mut a = Attrs::from([("k".to_string(), Value::from("v"))]);
    let policy =
        if secret && owned { Some(crate::secrets::birth_policy_json()) } else { above.own().map(str::to_string) };
    if let Some(p) = policy {
        a.insert("$policy".into(), Value::from(p));
    }
    if owned {
        a.insert("$owner".into(), Value::from(r.owner.clone()));
        if secret {
            a.insert("version".into(), Value::from("1"));
        }
    }
    r.st.store.put_attrs(path, &a).expect("seed");
}

async fn send(r: &Rig, uri: &str, method: &str, who: &str, header: Option<(&str, &str)>, ctype: &str, body: &str) -> R {
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {who}"));
    if let Some((k, v)) = header {
        req = req.header(k, v);
    }
    if !body.is_empty() {
        req = req.header(axum::http::header::CONTENT_TYPE, ctype);
    }
    let req = req.body(axum::body::Body::from(body.to_string())).expect("request");
    crate::tests::anchored_definitions_tests::raw_send(&r.st, req).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_cannot_read_cannot_tell_absent_from_stored() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let r = rig(&b, atomic, None);
            let bob = token_with(&name("bob"), json!({ "scope": "identity:disclose" }));
            let home = name("hm");
            let _home = scratch(&b, &home);
            let at_home = format!("{home}/{{id}}");
            Verb::Native.deploy_as(&r, &at_home, "nat", spec(&r.owner)).await;
            if let Some(w) = wasm.as_deref() {
                Verb::Guest(w).deploy(&r, &at_home).await;
            }
            for above in EVERY_ABOVE {
                for segments in [LIMIT, OVER] {
                    let root = name("tw");
                    let _scratch = scratch(&b, &root);
                    let parent = deep(&root, segments - 1);
                    let under = format!("{parent}/{{id}}");
                    Verb::Native.deploy_as(&r, &under, "nat", spec(&r.owner)).await;
                    if let Some(w) = wasm.as_deref() {
                        Verb::Guest(w).deploy(&r, &under).await;
                    }
                    above.seed(&r, &root);
                    for (i, (op, how, creates)) in EVERY_OP.iter().enumerate() {
                        if wasm.is_none() && matches!(how, How::Bound("run", _) | How::Foreign("run", _)) {
                            continue;
                        }
                        // A compare-and-swap is not admitted under atomic invocation at any depth.
                        let judged = *creates && !(atomic && *op == "set-at-if");
                        if above == Above::Broken && !judged {
                            continue;
                        }
                        let mut got: [String; 3] = Default::default();
                        for (state, slot) in got.iter_mut().enumerate() {
                            let path = format!("{parent}/p{i}x{state}");
                            if state > 0 {
                                hidden_row(&r, &path, above, state == 1, false);
                            }
                            let answered = match *how {
                                How::Http(method, query, header, ctype, body) => {
                                    let uri = format!("/act/{path}{query}");
                                    send(&r, &uri, method, &bob, header, ctype, body).await
                                }
                                How::Bound(verb, line) => {
                                    let uri = format!("/act/{path}:{verb}");
                                    send(&r, &uri, "POST", &bob, None, "text/plain", &format!("multi\n{line}")).await
                                }
                                How::Foreign(verb, line) => {
                                    let uri = format!("/act/{home}/x:{verb}");
                                    let ops = format!("multi\n{}", line.replace("{p}", &path));
                                    send(&r, &uri, "POST", &bob, None, "text/plain", &ops).await
                                }
                            };
                            *slot = answer(&answered, &path, *creates);
                        }
                        let cell = format!("[{} atomic={atomic} {above:?}] {op} at {segments}", b.name);
                        judge(&cell, above, segments, judged, &got, &mut failures);
                    }
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_cannot_read_a_secret_slot_cannot_tell_absent_from_stored() {
    let channels: &[(&str, Option<&str>)] =
        &[("seal", None), ("PUT empty", Some("{}")), ("PUT value", Some(r#"{"k":"v"}"#))];
    let mut failures = Vec::new();
    for b in backends() {
        for above in EVERY_ABOVE {
            for segments in [LIMIT, OVER] {
                let root = name("tw");
                let _scratch = scratch(&b, &root);
                let dir = format!("{}/secrets", deep(&root, segments - 2));
                let r = rig(&b, false, Some(&format!("{dir}/{{name}}")));
                above.seed(&r, &root);
                let bob = name("bob");
                for (i, (op, body)) in channels.iter().enumerate() {
                    let mut got: [String; 3] = Default::default();
                    for (state, slot) in got.iter_mut().enumerate() {
                        let path = format!("{dir}/p{i}x{state}");
                        if state > 0 {
                            hidden_row(&r, &path, above, state == 1, true);
                        }
                        *slot = match body {
                            Some(body) => {
                                let uri = format!("/act/{path}");
                                let got = send(&r, &uri, "PUT", &token(&bob), None, JSON, body).await;
                                answer(&got, &path, true)
                            }
                            None => {
                                let value = zeroize::Zeroizing::new(b"v".to_vec());
                                let who = principal(&bob);
                                match r.exec.secret_seal(&path, &who, value, None, CreateOrigin::REQUEST) {
                                    Ok(_) => "ok".to_string(),
                                    Err(e) => format!("{e:?}").replace(&path, "{p}"),
                                }
                            }
                        };
                    }
                    let cell = format!("[{} {above:?}] {op} at {segments}", b.name);
                    judge(&cell, above, segments, true, &got, &mut failures);
                    // A legacy slot, owned and with no policy of its own, takes the ancestor's.
                    if matches!(above, Above::Private | Above::Broken) {
                        let path = format!("{dir}/p{i}x3");
                        hidden_row(&r, &path, above, true, false);
                        let legacy = match body {
                            Some(body) => {
                                let uri = format!("/act/{path}");
                                answer(&send(&r, &uri, "PUT", &token(&bob), None, JSON, body).await, &path, true)
                            }
                            None => {
                                let value = zeroize::Zeroizing::new(b"v".to_vec());
                                let who = principal(&bob);
                                match r.exec.secret_seal(&path, &who, value, None, CreateOrigin::REQUEST) {
                                    Ok(_) => "ok".to_string(),
                                    Err(e) => format!("{e:?}").replace(&path, "{p}"),
                                }
                            }
                        };
                        let [absent, _, ownerless] = got;
                        let cell = format!("{cell} legacy");
                        judge(&cell, above, segments, true, &[absent, legacy, ownerless], &mut failures);
                    }
                    // A slot whose own `$policy` does not parse passes the creation gate; past the
                    // limit its fault is answered as an absent path is.
                    if above == Above::Nothing && segments == OVER && body.is_none() {
                        let path = format!("{dir}/p{i}x4");
                        r.seed(&path, &[("$policy", "not a policy")]);
                        let value = zeroize::Zeroizing::new(b"v".to_vec());
                        let who = principal(&bob);
                        let broken = r.exec.secret_seal(&path, &who, value, None, CreateOrigin::REQUEST);
                        assert!(
                            matches!(&broken, Err(InvokeError::BadRequest(d)) if d.contains("segments")),
                            "[{}] broken own policy: {:?}",
                            b.name,
                            broken.err()
                        );
                    }
                }
                let puts = r.seals.puts.load(Ordering::SeqCst);
                assert_eq!(puts > 0, above == Above::Nothing, "{above:?} {segments}: {puts} backend writes");
            }
        }
    }
    report(failures);
}

/// An owner writing their own stored object is told of a store fault past the limit as within it, and nothing
/// is stored. An anonymous caller is never the recorded owner.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_meets_a_store_fault_past_the_limit_as_within_it() {
    // (the ancestor's policy, the ancestor reads that fail one at a time; 0 fails none)
    let anchors: [(&str, std::ops::RangeInclusive<usize>); 3] = [
        ("{", 0..=0),
        (r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#, 0..=6),
        (r#"{"inherit":true,"read":["sub:nobody"],"write":["owner"],"delete":["owner"]}"#, 0..=6),
    ];
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (policy, faults) in &anchors {
                let mut seen: [Vec<String>; 2] = Default::default();
                for (segments, answers) in [LIMIT, OVER].into_iter().zip(&mut seen) {
                    let root = name("ow");
                    let home = name("hm");
                    let _scratch = (scratch(&b, &root), scratch(&b, &home));
                    let parent = deep(&root, segments - 1);
                    let dir = format!("{}/secrets", deep(&root, segments - 2));
                    let r = rig(&b, atomic, Some(&format!("{dir}/{{name}}")));
                    let at_home = format!("{home}/{{id}}");
                    let under = format!("{parent}/{{id}}");
                    for pattern in [&at_home, &under] {
                        Verb::Native.deploy_as(&r, pattern, "nat", spec(&r.owner)).await;
                        if let Some(w) = wasm.as_deref() {
                            Verb::Guest(w).deploy(&r, pattern).await;
                        }
                    }
                    r.seed(&root, &[("$policy", policy)]);
                    for op in ["PUT json", "PUT binary", "set", "set-at", "set-bytes-at", "seal"] {
                        if op == "set-bytes-at" && wasm.is_none() {
                            continue;
                        }
                        for nth in faults.clone() {
                            let path = match op {
                                "seal" => format!("{dir}/q{nth}"),
                                _ => format!("{parent}/q{nth}-{}", op.replace(' ', "-")),
                            };
                            r.seed(&path, &[]);
                            let before = r.stored(&path);
                            let at_x = format!("/act/{home}/x");
                            r.fault.fail_get_attrs_nth(&root, nth);
                            let (uri, method, ctype, body) = match op {
                                "PUT json" => (format!("/act/{path}"), "PUT", JSON, r#"{"k":"w"}"#.to_string()),
                                "PUT binary" => (format!("/act/{path}"), "PUT", "text/plain", "w".to_string()),
                                "set" => {
                                    (format!("/act/{path}:nat"), "POST", "text/plain", "multi\nset k w".to_string())
                                }
                                "set-at" => {
                                    (format!("{at_x}:nat"), "POST", "text/plain", format!("multi\nsetat {path} k w"))
                                }
                                _ => (
                                    format!("{at_x}:run"),
                                    "POST",
                                    "text/plain",
                                    format!("multi\nsetbytesat {path} text/plain w"),
                                ),
                            };
                            let got = if op == "seal" {
                                let value = zeroize::Zeroizing::new(b"w".to_vec());
                                let who = principal(&r.owner);
                                match r.exec.secret_seal(&path, &who, value, None, CreateOrigin::REQUEST) {
                                    Ok(_) => "ok".to_string(),
                                    Err(e) => format!("{e:?}").replace(&path, "{p}"),
                                }
                            } else {
                                let got = send(&r, &uri, method, &r.token, None, ctype, &body).await;
                                answer(&got, &path, true)
                            };
                            r.fault.fail_get_attrs_nth(&root, 0);
                            let cell = format!("[{} atomic={atomic}] {op} at {segments}, read {nth}, {policy}", b.name);
                            if got != "ok" && r.stored(&path) != before {
                                failures.push(format!("{cell}: changed, answered {got}"));
                            }
                            answers.push(format!("{op} read {nth}: {got}"));
                        }
                    }
                }
                let [within, past] = seen;
                let cell = format!("[{} atomic={atomic}] {policy}", b.name);
                if !within.iter().any(|a| a.contains("navailable")) {
                    failures.push(format!("{cell}: no fault was met: {within:?}"));
                }
                for (w, p) in within.iter().zip(&past).filter(|(w, p)| w != p) {
                    failures.push(format!("{cell}:\n    at 32 {w}\n    at 33 {p}"));
                }
            }
        }
        let r = rig(&b, false, None);
        let root = name("an");
        let _scratch = scratch(&b, &root);
        r.seed(&root, &[("$policy", "{")]);
        let path = deep(&root, OVER);
        let row = Attrs::from([("$owner".to_string(), Value::from("anonymous"))]);
        let reserved = principal("anonymous");
        for who in [crate::auth::Principal::anonymous(), reserved] {
            let refused = InvokeError::Unavailable(String::new());
            let got = r.exec.ctx().hidden_gate_refusal(&path, &row, &who, false, refused);
            if !matches!(&got, InvokeError::BadRequest(_)) {
                failures.push(format!("[{}] anonymous {:?}: {got:?}", b.name, who.subject));
            }
        }
    }
    report(failures);
}

/// A writer who may not read an ownerless row: a store fault met by `remove-bytes`, on whichever ancestor
/// read, is answered past the limit as within it.
#[test]
fn a_store_fault_during_a_removal_is_answered_past_the_limit_as_within_it() {
    for b in backends() {
        let mut got: [Vec<String>; 2] = Default::default();
        for (segments, answers) in [LIMIT, OVER].into_iter().zip(&mut got) {
            let r = rig(&b, false, None);
            let root = name("rf");
            let _scratch = scratch(&b, &root);
            let mut anchor = Attrs::new();
            anchor.insert("$policy".into(), Value::from(r#"{"inherit":true,"read":["owner"],"write":["public"]}"#));
            anchor.insert("$owner".into(), Value::from(r.owner.clone()));
            r.st.store.put_attrs(&root, &anchor).expect("seed");
            let path = deep(&root, segments);
            // With no `$owner`, so the creation gate walks the ancestors again.
            r.st.store.put_attrs(&path, &Attrs::from([("k".to_string(), Value::from("v"))])).expect("seed");
            let who = principal(&name("bob"));
            for nth in 1..=6 {
                r.fault.fail_get_attrs_nth(&root, nth);
                let answer = r.exec.ctx().object_remove_blob(&path, &who);
                answers.push(format!("{answer:?}").replace(&path, "{p}"));
            }
        }
        assert!(got[0].iter().any(|a| a.starts_with("Err(Unavailable")), "[{}] no fault seen: {got:?}", b.name);
        assert_eq!(got[0], got[1], "[{}]", b.name);
    }
}

/// A write that is also over the parsed-size cap is answered by the depth limit first, stored or not. With no
/// ancestor rule an ownerless row is the writer's to take, so its write gets as far as the cap.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_over_the_parsed_cap_past_the_limit_is_answered_alike() {
    let big = records(crate::tests::object_parsed_cap_tests::OVER).to_string();
    let put = format!(r#"{{"k":{big}}}"#);
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig(&b, false, None);
        let bob = token(&name("bob"));
        let home = name("hm");
        let _home = scratch(&b, &home);
        if let Some(w) = wasm.as_deref() {
            Verb::Guest(w).deploy(&r, &format!("{home}/{{id}}")).await;
        }
        for above in EVERY_ABOVE {
            let channels = [("PUT", true), ("set-at-if", wasm.is_some())];
            for (op, _) in channels.into_iter().filter(|(_, on)| *on) {
                for segments in [LIMIT, OVER] {
                    let root = name("tw");
                    let _scratch = scratch(&b, &root);
                    let parent = deep(&root, segments - 1);
                    above.seed(&r, &root);
                    let mut got: [String; 3] = Default::default();
                    for (state, slot) in got.iter_mut().enumerate() {
                        let path = format!("{parent}/q{state}");
                        if state > 0 {
                            hidden_row(&r, &path, above, state == 1, false);
                        }
                        let answered = if op == "PUT" {
                            send(&r, &format!("/act/{path}"), "PUT", &bob, None, JSON, &put).await
                        } else {
                            let ops = format!("multi\ncas {path} big {big} -");
                            send(&r, &format!("/act/{home}/x:run"), "POST", &bob, None, "text/plain", &ops).await
                        };
                        *slot = answer(&answered, &path, true);
                    }
                    let [absent, owned, ownerless] = got.map(|a| a.chars().take(200).collect::<String>());
                    let capped = |a: &str| a.contains("too-large");
                    let held = if segments == LIMIT {
                        // Control: the value is over the cap.
                        above != Above::Nothing || capped(&absent)
                    } else {
                        is_depth(&absent) && is_depth(&owned) && {
                            // As in `judge`: a compare-and-swap by a non-reader fails its precondition.
                            is_depth(&ownerless)
                                || (above == Above::Nothing
                                    && (capped(&ownerless) || ownerless.contains("precondition-failed")))
                        }
                    };
                    if !held {
                        failures.push(format!(
                            "[{} {above:?}] {op} at {segments}:\n    absent    {absent}\n    owned     {owned}\n    ownerless {ownerless}",
                            b.name
                        ));
                    }
                }
            }
        }
    }
    report(failures);
}

/// `?meta=access` of a stored object anyone may read, though the ancestor's creation rule admits no one.
#[tokio::test(flavor = "multi_thread")]
async fn access_of_a_readable_ownerless_object_is_answered_past_the_limit_as_within_it() {
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig(&b, false, None);
        let root = name("ac");
        let _scratch = scratch(&b, &root);
        Above::Private.seed(&r, &root);
        for who in [None, Some(token(&name("bob")))] {
            let mut got = Vec::new();
            for segments in [LIMIT, OVER] {
                let path = deep(&root, segments);
                let row = Attrs::from([
                    ("k".to_string(), Value::from("v")),
                    ("$policy".to_string(), Value::from(r#"{"read":["public"]}"#)),
                ]);
                r.st.store.put_attrs(&path, &row).expect("seed");
                let answered = raw(&r.st, "GET", &format!("/act/{path}?meta=access"), who.as_deref(), None, "").await;
                got.push((answered.status, answered.text.replace(&path, "{p}")));
            }
            if got[0].0 != StatusCode::OK || got[0] != got[1] {
                failures.push(format!("[{} anonymous={}] {got:?}", b.name, who.is_none()));
            }
        }
    }
    report(failures);
}
