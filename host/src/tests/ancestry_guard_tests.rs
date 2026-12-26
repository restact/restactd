//! The ancestor-creation guard (restact#292). A write by principal P that would CREATE object
//! X is refused `409` with `restact_code` `ancestor-claim` when anything strictly below X is
//! owned by someone other than P (an ownerless or anonymous-owned object is foreign to every
//! writer), or, under a coupled binding mode, when a non-native definition anchored at X or
//! below it is. It applies when authentication is configured and the binding mode is coupled
//! or policy inheritance is on.
//!
//! Each test loops `grants_tests::backends` (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL). The verb-tier tests need the js-runner artifact: they
//! skip with a note when it is absent and panic under `RESTACT_REQUIRE_JS=1`. The process-isolation
//! run and the log lines live in `scripts/object-binding-test.sh`.
//!
//! IMPLEMENTER: the switch is wired for these tests in exactly two places, `arm_exec` and
//! `arm_state` below. Both are empty today. Fill them from the configuration (never a hard-coded
//! `true`): the flag must come out `auth && (coupled || inheritance)`, the same value `serve()`
//! computes, so the "off" cells keep their meaning.

use crate::store::AttrsExt;
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::store::Store;
use crate::tests::anchored_definitions_tests::{have_runner, raw, raw_send, R};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::http_tests::{mk_state_bound, with_reown_policy};
use crate::tests::test_support::seal_request;
use crate::wasm_exec::WasmtimeExecutor;

const MOUNT: &str = "ws/{ws}/secrets/{name}";
const OPEN_WRITE: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"],"inherit":false}"#;

/// The signal a direct operator request carries to be exempt.
const SIGNAL: (&str, &str) = ("X-Restact-Operator-Exempt", "ancestor-claim");

// ---- configuration and fixtures -------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) struct Cfg {
    binding: ObjectBinding,
    inheritance: bool,
    atomic: bool,
    auth: bool,
}

impl Cfg {
    /// Implicit binding with policy inheritance on: the guard is on through inheritance alone.
    pub(crate) const INHERIT: Cfg =
        Cfg { binding: ObjectBinding::Implicit, inheritance: true, atomic: false, auth: true };
    const STRICT: Cfg = Cfg { binding: ObjectBinding::Strict, inheritance: false, atomic: false, auth: true };
    fn atomic(self, on: bool) -> Cfg {
        Cfg { atomic: on, ..self }
    }
    fn guard_expected(&self) -> bool {
        self.auth
    }
}

/// Implicit binding and folder rules on or off both guard; so does strict binding.
const ON: [Cfg; 2] = [Cfg::INHERIT, Cfg::STRICT];

struct Sink;
impl crate::secrets::SecretsBackend for Sink {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Ok(crate::secrets::SecretMeta { version: 2, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_100 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn resolve(&self, _key: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "mock (ancestry_guard_tests)"
    }
}

/// Arm the executor's copy of the switch, as `serve()` does.
fn arm_exec(exec: &mut WasmtimeExecutor, cfg: &Cfg) {
    exec.set_ancestry_guard(crate::ancestry_guard::AncestryGuard::from_config(cfg.auth, cfg.binding.is_coupled()));
}

/// Arm the state's copy of the switch, as `serve()` does.
fn arm_state(st: &mut AppState, cfg: &Cfg) {
    st.ancestry_guard = cfg.auth && (cfg.binding.is_coupled() || cfg.inheritance);
}

/// A deployment may name only bytes the store holds (PostgreSQL enforces it with a trigger), so a
/// fixture stores the bytes first and names their hash.
fn stored_code(store: &dyn Store) -> String {
    let sha = crate::store::sha256_hex(b"ancestry-guard-fixture");
    store.put_blob(&sha, b"ancestry-guard-fixture").expect("code blob");
    sha
}

/// An auth-on (unless `cfg.auth` is false) host over `store` whose executor and state share ONE
/// coordinator, with the JS tier, a secrets mount, and `RESTACT_ADMIN_REOWN=sub:op`.
pub(crate) fn state(store: Arc<dyn Store>, cfg: Cfg, runner: Option<&str>) -> Arc<AppState> {
    state_with_backend(store, cfg, runner, Arc::new(Sink))
}

pub(crate) fn state_with_backend(
    store: Arc<dyn Store>,
    cfg: Cfg,
    runner: Option<&str>,
    backend: Arc<dyn crate::secrets::SecretsBackend>,
) -> Arc<AppState> {
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    exec.set_atomic_invocation(cfg.atomic);
    exec.set_policy_inheritance(cfg.inheritance);
    exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
    exec.set_secrets_backend(backend);
    arm_exec(&mut exec, &cfg);
    let jwt = cfg.auth.then(|| SECRET.to_vec());
    let st = mk_state_bound(Arc::new(exec), jwt, Default::default(), cfg.binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    st.policy_inheritance = cfg.inheritance;
    st.secrets_mount = Some(MOUNT.to_string());
    arm_state(&mut st, &cfg);
    let st = with_reown_policy(Arc::new(st), &["sub:op"]);
    if let Some(r) = runner {
        crate::bootstrap::bootstrap_js_runner(&st, r);
    }
    st
}

/// A path prefix unique to one test run (shared PostgreSQL databases need no truncation).
pub(crate) fn tag() -> String {
    uniq("g").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn seed(st: &Arc<AppState>, path: &str, owner: Option<&str>) {
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), serde_json::Value::from("v".to_string()));
    if let Some(o) = owner {
        m.insert("$owner".to_string(), serde_json::Value::from(o.to_string()));
    }
    st.store.put_attrs(path, &m).expect("seed");
}

fn seed_open(st: &Arc<AppState>, path: &str, owner: Option<&str>) {
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), serde_json::Value::from("v".to_string()));
    m.insert("$policy".to_string(), serde_json::Value::from(OPEN_WRITE.to_string()));
    if let Some(o) = owner {
        m.insert("$owner".to_string(), serde_json::Value::from(o.to_string()));
    }
    st.store.put_attrs(path, &m).expect("seed");
}

pub(crate) fn exists(st: &Arc<AppState>, path: &str) -> bool {
    !st.store.get_attrs(path).expect("get_attrs").is_empty()
}

fn owner_of(st: &Arc<AppState>, path: &str) -> Option<String> {
    st.store.get_attrs(path).expect("get_attrs").str_of("$owner").map(String::from)
}

async fn call(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    who: Option<&str>,
    headers: &[(&str, &str)],
    ctype: Option<&str>,
    body: &str,
) -> R {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(w)));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

async fn put_json(st: &Arc<AppState>, who: &str, path: &str) -> R {
    raw(st, "PUT", &format!("/act/{path}"), Some(&token(who)), Some("application/json"), r#"{"k":"v"}"#).await
}

async fn put_blob(st: &Arc<AppState>, who: &str, path: &str) -> R {
    raw(st, "PUT", &format!("/act/{path}"), Some(&token(who)), Some("application/octet-stream"), "raw-bytes").await
}

async fn put_secret(st: &Arc<AppState>, who: &str, path: &str) -> R {
    raw_send(st, seal_request(Some(&token(who)), path, "s3cret")).await
}

async fn deploy_js(st: &Arc<AppState>, who: &str, query: &str, src: &str) -> R {
    let uri = format!("/act/modules?{query}&lang=text/javascript&wall_ms=30000");
    raw(st, "POST", &uri, Some(&token(who)), Some("text/javascript"), src).await
}

async fn invoke(st: &Arc<AppState>, who: &str, route: &str) -> R {
    raw(st, "POST", &format!("/act/{route}"), Some(&token(who)), None, "").await
}

/// The one detail text of every `ancestor-claim` refusal (ADR-0118 D4).
fn claim_detail(x: &str) -> String {
    format!(
        "cannot create '{x}': objects or verb definitions at or below it might belong to another principal, \
         and an object cannot be created above anything another principal owns. This is not retryable: \
         resubmitting the request unchanged will not succeed. Create the object at a different path, or \
         ask the host operator to create '{x}'."
    )
}

/// The refusal: `409`, the code, the one detail text, and nothing that names the foreign object or
/// its owner.
fn assert_claim(r: &R, x: &str, ctx: &str) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{ctx}: want 409 ancestor-claim, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "ancestor-claim", "{ctx}: {}", r.text);
    assert_eq!(r.json["detail"].as_str(), Some(claim_detail(x).as_str()), "{ctx}: the detail is the one fixed text");
    for leak in ["alice", "carol"] {
        assert!(!r.text.contains(leak), "{ctx}: the refusal must not name an owner ({leak}): {}", r.text);
    }
}

fn assert_not_claim(r: &R, ctx: &str) {
    assert!(
        r.json["restact_code"] != "ancestor-claim" && r.status != StatusCode::CONFLICT,
        "{ctx}: must not be an ancestor-claim refusal, got {}: {}",
        r.status,
        r.text
    );
}

// ---- the status table and discovery ---------------------------------------------------------

fn ancestor_claim_renders_409_in_the_status_table() {
    assert_eq!(crate::http_util::restact_status_for("ancestor-claim"), StatusCode::CONFLICT);
}

async fn discovery_advertises_the_guard_token_exactly_when_the_switch_is_on() {
    let cases = [
        (Cfg::INHERIT, true),
        (Cfg::STRICT, true),
        (Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true }, true),
        (Cfg { binding: ObjectBinding::Strict, inheritance: false, atomic: false, auth: false }, false),
        (Cfg { binding: ObjectBinding::Implicit, inheritance: true, atomic: false, auth: false }, false),
    ];
    for (cfg, want) in cases {
        assert_eq!(cfg.guard_expected(), want, "the table itself");
        let b = backends().into_iter().next().expect("a backend");
        let st = state(b.store.clone(), cfg, None);
        let r = raw(&st, "GET", "/.well-known/restact", None, None, "").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let advertised = r.text.contains("\"ancestor-creation-guard\"");
        assert_eq!(
            advertised, want,
            "ancestor-creation-guard advertised={advertised}, want {want} (binding {:?}, inheritance {}, auth {})",
            cfg.binding, cfg.inheritance, cfg.auth
        );
    }
}

// ---- the data plane: write_object_props_as and object_put_blob -----------------------------

async fn a_json_create_above_a_foreign_descendant_is_refused() {
    for cfg in ON {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let t = tag();
            let (x, child) = (format!("{t}/a"), format!("{t}/a/b"));
            assert_eq!(
                put_json(&st, "alice", &child).await.status,
                StatusCode::CREATED,
                "[{n}] control: alice creates the descendant"
            );
            let r = put_json(&st, "bob", &x).await;
            assert_claim(&r, &x, &format!("[{n}] bob creates above alice's object"));
            assert!(!exists(&st, &x), "[{n}] a refused create stores nothing");
            // The owner of the descendant may create above it, and so may anyone where nothing foreign lies below.
            assert_eq!(
                put_json(&st, "alice", &x).await.status,
                StatusCode::CREATED,
                "[{n}] the descendant's owner creates the ancestor"
            );
            assert_eq!(
                put_json(&st, "bob", &format!("{t}/free")).await.status,
                StatusCode::CREATED,
                "[{n}] control: nothing below"
            );
            // The writer's own descendants are not foreign.
            assert_eq!(put_json(&st, "bob", &format!("{t}/m/n")).await.status, StatusCode::CREATED);
            assert_eq!(
                put_json(&st, "bob", &format!("{t}/m")).await.status,
                StatusCode::CREATED,
                "[{n}] own descendants never block"
            );
            // A sibling sharing the name prefix is not below X.
            assert_eq!(put_json(&st, "alice", &format!("{t}/pq/z")).await.status, StatusCode::CREATED);
            assert_eq!(
                put_json(&st, "bob", &format!("{t}/p")).await.status,
                StatusCode::CREATED,
                "[{n}] 'p' is not above 'pq/z'"
            );
        }
    }
}

async fn ownerless_and_anonymous_owned_descendants_are_foreign_to_every_writer() {
    for cfg in ON {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let t = tag();
            seed(&st, &format!("{t}/leg/doc"), None);
            seed(&st, &format!("{t}/anon/doc"), Some("anonymous"));
            for (x, what) in [("leg", "an ownerless"), ("anon", "an anonymous-owned")] {
                let x = format!("{t}/{x}");
                for who in ["alice", "bob"] {
                    let r = put_json(&st, who, &x).await;
                    assert_claim(&r, &x, &format!("[{n}] {who} above {what} descendant"));
                    assert!(!exists(&st, &x), "[{n}] nothing stored");
                }
            }
            // The reserved subject cannot be presented as a credential, so it is no way around the rule.
            let x = format!("{t}/leg");
            let r = put_json(&st, "anonymous", &x).await;
            assert!(
                !r.status.is_success(),
                "[{n}] a credential naming 'anonymous' is refused: {} {}",
                r.status,
                r.text
            );
            assert!(!exists(&st, &x), "[{n}] nothing stored for it either");
        }
    }
}

#[test]
fn discovery_advertises_guard_create_anonymous_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        discovery_advertises_the_guard_token_exactly_when_the_switch_is_on,
        a_json_create_above_a_foreign_descendant_is_refused,
        ownerless_and_anonymous_owned_descendants_are_foreign_to_every_writer,
    );
}

async fn the_guard_follows_authentication_alone() {
    // Implicit binding with folder rules off: an object without a rule is its owner's, so a claim above it is refused.
    let flat = Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true };
    // No authentication: every writer is the same principal.
    let anon = Cfg { binding: ObjectBinding::Strict, inheritance: true, atomic: false, auth: false };
    for (cfg, want) in [(flat, StatusCode::CONFLICT), (anon, StatusCode::CREATED)] {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let t = tag();
            seed(&st, &format!("{t}/a/b"), Some("alice"));
            let r = if cfg.auth {
                put_json(&st, "bob", &format!("{t}/a")).await
            } else {
                raw(&st, "PUT", &format!("/act/{t}/a"), None, Some("application/json"), r#"{"k":"v"}"#).await
            };
            assert_eq!(r.status, want, "[{n}] auth {}: {}", cfg.auth, r.text);
        }
    }
}

async fn a_blob_create_above_a_foreign_descendant_is_refused() {
    for cfg in ON {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let t = tag();
            let x = format!("{t}/blob");
            seed(&st, &format!("{x}/doc"), Some("alice"));
            let r = put_blob(&st, "bob", &x).await;
            assert_claim(&r, &x, &format!("[{n}] a non-JSON PUT"));
            assert!(!exists(&st, &x), "[{n}] no blob record stored");
            assert!(!r.text.contains("raw-bytes"));
            assert_eq!(
                put_blob(&st, "bob", &format!("{t}/blob-free")).await.status,
                StatusCode::CREATED,
                "[{n}] control"
            );
        }
    }
}

async fn a_secret_mount_create_above_a_foreign_descendant_is_refused() {
    for cfg in [Cfg::INHERIT, Cfg::STRICT] {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let w = tag();
            let x = format!("ws/{w}/secrets/s1");
            seed(&st, &format!("{x}/c"), Some("alice"));
            let r = put_secret(&st, "bob", &x).await;
            assert_claim(&r, &x, &format!("[{n}] a mount slot above a foreign object"));
            assert!(!exists(&st, &x), "[{n}] no slot stored");
            let free = format!("ws/{w}/secrets/s2");
            assert!(put_secret(&st, "bob", &free).await.status.is_success(), "[{n}] control: a free slot");
        }
    }
}

#[test]
fn the_guard_premise_create_mount_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        the_guard_follows_authentication_alone,
        a_blob_create_above_a_foreign_descendant_is_refused,
        a_secret_mount_create_above_a_foreign_descendant_is_refused,
    );
}

/// The creation predicate is the write's own "no stored state before it": an update to an
/// existing, ownerless object that has a foreign descendant is not a creation, at every site.
async fn updating_an_existing_ownerless_object_is_not_a_creation() {
    for cfg in [Cfg::INHERIT, Cfg::INHERIT.atomic(true)] {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let t = tag();
            for leaf in ["j", "k", "s"] {
                let x = if leaf == "s" { format!("ws/{t}/secrets/u") } else { format!("{t}/{leaf}") };
                seed_open(&st, &x, None);
                seed(&st, &format!("{x}/c"), Some("alice"));
            }
            let r = put_json(&st, "bob", &format!("{t}/j")).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] json update of an ownerless object: {}", r.text);
            let r = put_blob(&st, "bob", &format!("{t}/k")).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] blob update of an ownerless object: {}", r.text);
            let r = put_secret(&st, "bob", &format!("ws/{t}/secrets/u")).await;
            assert!(r.status.is_success(), "[{n}] secret-slot update of an ownerless slot: {}", r.text);
        }
    }
    // The verb tier: a bound set and a foreign set-at on an existing ownerless object.
    let Some(runner) = have_runner() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), Cfg::INHERIT.atomic(atomic), Some(&runner));
            let t = tag();
            for o in ["bs", "sa"] {
                seed_open(&st, &format!("{t}/{o}"), None);
                seed(&st, &format!("{t}/{o}/c"), Some("alice"));
            }
            let r = deploy_js(
                &st,
                "alice",
                &format!("verb={t}/bs:mk&kind=action&exec=public"),
                r#"function invoke(i){ obj.set("k","bob"); return "ok"; }"#,
            )
            .await;
            assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
            let r = deploy_js(
                &st,
                "alice",
                &format!("verb={t}/u:at&kind=action&exec=public"),
                &format!(r#"function invoke(i){{ obj.setAt("{t}/sa","k","bob"); return "ok"; }}"#),
            )
            .await;
            assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
            let r = invoke(&st, "bob", &format!("{t}/bs:mk")).await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "[{n} atomic={atomic}] bound set on an existing ownerless object: {}",
                r.text
            );
            let r = invoke(&st, "bob", &format!("{t}/u:at")).await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "[{n} atomic={atomic}] set-at on an existing ownerless object: {}",
                r.text
            );
        }
    }
}

// ---- the verb tier ---------------------------------------------------------------------------

const BOUND_SET: &str = r#"function invoke(i){ obj.set("k","v"); return "ok"; }"#;
const BOUND_SET_CAUGHT: &str = r#"function invoke(i){ try { obj.set("k","v"); return "no-error"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("ancestor-claim") >= 0 ? "ancestor-claim" : String(e && e.message)); } }"#;

fn set_at_src(target: &str) -> String {
    format!(r#"function invoke(i){{ obj.setAt("{target}","k","v"); return "ok"; }}"#)
}
fn set_at_caught(target: &str) -> String {
    format!(
        r#"function invoke(i){{ try {{ obj.setAt("{target}","k","v"); return "no-error"; }} catch(e){{ return "caught:" + (String(e && e.message).indexOf("ancestor-claim") >= 0 ? "ancestor-claim" : String(e && e.message)); }} }}"#
    )
}

/// A bound `object.set` that would create the bound object, and a foreign `set-at`, refuse AT THE
/// CALL: uncaught, the caller sees `409 ancestor-claim`; caught, the verb sees the code. Both
/// consistency levels, `strict` binding and inheritance alone.
async fn a_verb_creating_above_a_foreign_descendant_is_refused_at_the_call() {
    let Some(runner) = have_runner() else { return };
    for cfg in ON {
        for atomic in [false, true] {
            for b in backends() {
                let n = format!("{} atomic={atomic} binding={:?} inh={}", b.name, cfg.binding, cfg.inheritance);
                let st = state(b.store.clone(), cfg.atomic(atomic), Some(&runner));
                let t = tag();
                // Pattern verbs anchored at an object that exists (so strict deploys), run on instances that do not.
                assert_eq!(put_json(&st, "alice", &t).await.status, StatusCode::CREATED);
                for (name, src) in [("mk", BOUND_SET.to_string()), ("try", BOUND_SET_CAUGHT.to_string())] {
                    let r =
                        deploy_js(&st, "alice", &format!("verb={t}/{{id}}:{name}&kind=action&exec=public"), &src).await;
                    assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {name}: {}", r.text);
                }
                let sa = format!("{t}/shared");
                let r =
                    deploy_js(&st, "alice", &format!("verb={t}/{{id}}:at&kind=action&exec=public"), &set_at_src(&sa))
                        .await;
                assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
                let r = deploy_js(
                    &st,
                    "alice",
                    &format!("verb={t}/{{id}}:atry&kind=action&exec=public"),
                    &set_at_caught(&sa),
                )
                .await;
                assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);

                let bound = format!("{t}/7");
                seed(&st, &format!("{bound}/c"), Some("alice"));
                seed(&st, &format!("{sa}/c"), Some("alice"));

                let r = invoke(&st, "bob", &format!("{bound}:mk")).await;
                assert_claim(&r, &bound, &format!("[{n}] bound set, uncaught"));
                assert!(!exists(&st, &bound), "[{n}] the refused create stored nothing");
                let r = invoke(&st, "bob", &format!("{bound}:try")).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] a verb that catches keeps its frame: {}", r.text);
                assert!(r.text.contains("caught:ancestor-claim"), "[{n}] the verb sees the code: {}", r.text);

                let r = invoke(&st, "bob", &format!("{t}/8:at")).await;
                assert_claim(&r, &sa, &format!("[{n}] set-at, uncaught"));
                let r = invoke(&st, "bob", &format!("{t}/8:atry")).await;
                assert_eq!(r.status, StatusCode::OK, "{}", r.text);
                assert!(r.text.contains("caught:ancestor-claim"), "[{n}] set-at: the verb sees the code: {}", r.text);
                assert!(!exists(&st, &sa), "[{n}] nothing stored for the foreign set-at");

                // Controls: the same verbs where nothing foreign lies below.
                let r = invoke(&st, "bob", &format!("{t}/9:mk")).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] control bound set: {}", r.text);
                assert_eq!(
                    owner_of(&st, &format!("{t}/9")).as_deref(),
                    Some("bob"),
                    "[{n}] control: the caller owns what it created"
                );
                // The object's owner running the same verb above their own descendant is admitted.
                let r = invoke(&st, "alice", &format!("{bound}:mk")).await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] the descendant's owner may create above it: {}", r.text);
            }
        }
    }
}

/// An accessor that turns a data-plane write into a verb call: the verb's refused create is the
/// caller-visible 409, not a 500 or a swallowed error.
async fn an_uncaught_refusal_through_accessor_dispatch_is_a_409() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        assert_eq!(put_json(&st, "alice", &t).await.status, StatusCode::CREATED);
        let r = deploy_js(&st, "alice", &format!("verb={t}/{{id}}:set&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let x = format!("{t}/5");
        seed(&st, &format!("{x}/c"), Some("alice"));
        let r = raw(&st, "PATCH", &format!("/act/{x}"), Some(&token("bob")), Some("application/json"), r#"{"k":"v"}"#)
            .await;
        assert_claim(&r, &x, &format!("[{n}] a PATCH dispatched to the :set accessor"));
        assert!(!exists(&st, &x));
        let ok = format!("{t}/6");
        let r = raw(&st, "PATCH", &format!("/act/{ok}"), Some(&token("bob")), Some("application/json"), r#"{"k":"v"}"#)
            .await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{n}] control: the accessor creates where nothing foreign lies below: {}",
            r.text
        );
    }
}

#[test]
fn updating_an_existing_creating_refusal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        updating_an_existing_ownerless_object_is_not_a_creation,
        a_verb_creating_above_a_foreign_descendant_is_refused_at_the_call,
        an_uncaught_refusal_through_accessor_dispatch_is_a_409,
    );
}

// ---- definitions listed by the store, not by this node's registry (restact#549) -------------

/// A coupled DELETE removes every definition anchored at the object as the STORE lists them. A
/// definition deployed through another node that this node's registry has not loaded yet (its
/// notification lost or late) is removed too.
async fn a_coupled_delete_removes_a_definition_this_nodes_registry_has_not_loaded() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let node_b = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let node_a = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let t = tag();
        let obj = format!("{t}/lag");
        let route = format!("{obj}:act");
        assert_eq!(
            put_json(&node_a, "carol", &obj).await.status,
            StatusCode::CREATED,
            "[{n}] carol creates the anchor"
        );
        let r = deploy_js(&node_a, "carol", &format!("verb={route}&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy on node A: {}", r.text);
        assert!(node_a.store.deployment(&route).expect("deployment").is_some(), "[{n}] the definition is stored");
        // The intercept: node B really has not loaded it (else this passes vacuously).
        let r = raw(&node_b, "GET", &format!("/act/{route}/code"), Some(&token("carol")), None, "").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] node B's registry must lack the definition: {}", r.text);
        assert!(exists(&node_b, &obj), "[{n}] the anchor object exists");

        let r = raw(&node_b, "DELETE", &format!("/act/{obj}"), Some(&token("carol")), None, "").await;
        assert!(r.status.is_success(), "[{n}] the owner's delete on node B: {} {}", r.status, r.text);
        assert!(!exists(&node_b, &obj), "[{n}] the object is gone");
        assert!(
            node_b.store.deployment(&route).expect("deployment").is_none(),
            "[{n}] the definition anchored at the deleted object is gone from the store, though node B's registry never had it"
        );
    }
}

/// The same cascade on one node, where the registry and the store agree: the definition and the
/// definitions of patterns beneath the object are removed, and a sibling's are not.
async fn a_coupled_delete_removes_exactly_the_definitions_anchored_at_the_object() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let t = tag();
        let obj = format!("{t}/one");
        let sib = format!("{t}/onex");
        let routes = [format!("{obj}:act"), format!("{obj}/{{id}}:act"), format!("{sib}:act")];
        for o in [&obj, &sib] {
            assert_eq!(put_json(&st, "carol", o).await.status, StatusCode::CREATED, "[{n}] carol creates {o}");
        }
        for route in &routes {
            let r = deploy_js(&st, "carol", &format!("verb={route}&kind=action&exec=public"), BOUND_SET).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] deploy {route}: {}", r.text);
        }
        let r = raw(&st, "DELETE", &format!("/act/{obj}"), Some(&token("carol")), None, "").await;
        assert!(r.status.is_success(), "[{n}] delete: {} {}", r.status, r.text);
        assert!(
            st.store.deployment(&routes[0]).expect("deployment").is_none(),
            "[{n}] the bound definition is removed"
        );
        assert!(
            st.store.deployment(&routes[1]).expect("deployment").is_none(),
            "[{n}] the pattern beneath the object is removed"
        );
        assert!(
            st.store.deployment(&routes[2]).expect("deployment").is_some(),
            "[{n}] a sibling object's definition stays"
        );
    }
}

/// `Store::deployments_anchored_under` on every backend: a route at or beneath the object, a
/// superset the caller refines by anchor, and never a sibling that merely shares the prefix.
fn the_store_lists_the_definitions_at_or_beneath_an_object_and_not_a_sibling() {
    for b in backends() {
        let n = b.name;
        let t = tag();
        let routes = [
            format!("{t}/x:a"),
            format!("{t}/x/{{id}}:b"),
            format!("{t}/x/{{id}}/sub/{{id}}:c"),
            format!("{t}/x/lit:d"),
            format!("{t}/x/lit/{{id}}:e"),
            format!("{t}/xy:f"),
            format!("{t}/xy/{{id}}:g"),
            ":h".to_string(),
            "{id}:i".to_string(),
        ];
        for r in &routes {
            let rec = serde_json::from_value(serde_json::json!({
                "route": r, "kind": "action", "sha256": stored_code(&*b.store),
                "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
            }))
            .expect("record");
            b.store.put_deployment(&rec).expect("put");
        }
        let listed = |p: &str| {
            let mut v: Vec<String> =
                b.store.deployments_anchored_under(p).expect("list").into_iter().map(|r| r.route).collect();
            v.sort();
            v
        };
        let x = format!("{t}/x");
        // The cascade's refinement: anchored exactly at the object.
        let anchored = |p: &str| -> Vec<String> {
            let mut v: Vec<String> =
                crate::registry::anchored_at(b.store.deployments_anchored_under(p).expect("list"), p)
                    .into_iter()
                    .map(|r| r.route)
                    .collect();
            v.sort();
            v
        };
        let anchored_x = anchored(&x);
        let mut want = vec![routes[0].clone(), routes[1].clone(), routes[2].clone()];
        want.sort();
        assert_eq!(anchored_x, want, "[{n}] exactly the definitions anchored at x");
        let lit = format!("{t}/x/lit");
        let at_lit = anchored(&lit);
        let mut want = vec![routes[3].clone(), routes[4].clone()];
        want.sort();
        assert_eq!(at_lit, want, "[{n}] x/lit's own definitions");
        assert_eq!(listed(&format!("{t}/xy")).len(), 2, "[{n}] the sibling's own definitions");
        assert!(listed(&format!("{t}/x/none")).is_empty(), "[{n}]");
        assert!(listed("").is_empty(), "[{n}] unbound and leading-wildcard definitions have no anchor");
        // At or below x (the creation guard's walk) includes the deeper anchors but not the sibling.
        assert_eq!(listed(&x).len(), 5, "[{n}] everything routed beneath x, none of xy");
        for r in &routes {
            b.store.delete_deployment(r).expect("cleanup");
        }
    }
}

/// restact#1167: `Store::deployment_routes` lists stored routes by byte prefix and optional verb,
/// from the store itself, on every backend.
#[test]
fn the_store_lists_routes_by_prefix_and_verb_on_every_backend() {
    for b in backends() {
        let n = b.name;
        let t = tag();
        let routes = [format!("{t}:a"), format!("{t}/x:a"), format!("{t}x:a"), format!("{t}/x:b"), ":a".to_string()];
        for r in &routes {
            let rec = serde_json::from_value(serde_json::json!({
                "route": r, "kind": "action", "sha256": stored_code(&*b.store), "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
            }))
            .expect("record");
            b.store.put_deployment(&rec).expect("put");
        }
        assert_eq!(
            b.store.deployment_routes(&t, Some("a")).expect("list"),
            vec![format!("{t}/x:a"), format!("{t}:a"), format!("{t}x:a")],
            "[{n}] prefix + verb, bytewise order"
        );
        assert_eq!(
            b.store.deployment_routes(&format!("{t}:"), None).expect("list"),
            vec![format!("{t}:a")],
            "[{n}] prefix with the colon, any verb"
        );
        assert!(
            b.store.deployment_routes(&format!("{t}\0"), None).expect("list").is_empty(),
            "[{n}] a NUL lists nothing"
        );
        assert!(
            b.store.deployment_routes("", Some("a")).expect("list").is_empty(),
            "[{n}] an empty prefix lists nothing"
        );
        // A prefix made only of U+10FFFF has no upper bound: the range is open-ended, not empty.
        let top = format!("{}{t}", '\u{10FFFF}');
        let top_route = format!("{top}:a");
        let rec = serde_json::from_value(serde_json::json!({
            "route": top_route, "kind": "action", "sha256": stored_code(&*b.store), "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
        }))
        .expect("record");
        b.store.put_deployment(&rec).expect("put");
        assert!(
            b.store.deployment_routes("\u{10FFFF}", Some("a")).expect("list").contains(&top_route),
            "[{n}] a U+10FFFF-only prefix lists its routes"
        );
        b.store.delete_deployment(&top_route).expect("cleanup");
        for r in &routes {
            b.store.delete_deployment(r).expect("cleanup");
        }
    }
}

#[test]
fn ancestor_claim_renders_lists_routes_cases() {
    crate::tests::test_support::run_cases!(
        ancestor_claim_renders_409_in_the_status_table,
        the_store_lists_the_definitions_at_or_beneath_an_object_and_not_a_sibling,
    );
}

/// The registrants whose lifecycle hooks a process-isolation worker may charge come from the same
/// source as the hooks the worker loads, the store: a hook a peer stored and this node's registry
/// has not loaded yet still names its registrant. A non-hook verb's owner does not.
fn the_hook_registrants_include_a_hook_this_nodes_registry_has_not_loaded() {
    for b in backends() {
        let n = b.name;
        let t = tag();
        let (peer, other) = (format!("peer{t}").replace('/', "_"), format!("other{t}").replace('/', "_"));
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let put = |route: String, owner: &str| {
            let rec = serde_json::from_value(serde_json::json!({
                "route": route, "kind": "action", "sha256": stored_code(&*b.store), "owner": owner,
                "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
            }))
            .expect("record");
            b.store.put_deployment(&rec).expect("put");
        };
        put(format!("{t}/hooked:onChange"), &peer);
        put(format!("{t}/hooked:act"), &other);
        let owners = exec.hook_owners();
        assert!(owners.contains(&peer), "[{n}] the stored hook's registrant is listed: {owners:?}");
        assert!(!owners.contains(&other), "[{n}] a registrant of a non-hook verb is not: {owners:?}");
        for r in [format!("{t}/hooked:onChange"), format!("{t}/hooked:act")] {
            b.store.delete_deployment(&r).expect("cleanup");
        }
    }
}

/// The cascade removes only what is anchored at the deleted object. Definitions anchored at a
/// different object beneath it (`X/lit`) stay, and a foreign owner's definition there does not
/// refuse the delete.
async fn a_coupled_delete_keeps_the_definitions_anchored_at_other_objects_beneath_it() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let node = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let before = state(
            b.store.clone(),
            Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true },
            Some(&runner),
        );
        let t = tag();
        let obj = format!("{t}/tree");
        let own = format!("{obj}:act");
        let others = [format!("{obj}/lit:v"), format!("{obj}/lit/{{id}}:v")];
        let r = deploy_js(&before, "carol", &format!("verb={own}&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] carol's deploy: {}", r.text);
        for route in &others {
            let r = deploy_js(&before, "dave", &format!("verb={route}&kind=action&exec=public"), BOUND_SET).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] dave's deploy {route}: {}", r.text);
        }
        seed(&before, &obj, Some("carol"));
        let r = raw(&node, "DELETE", &format!("/act/{obj}"), Some(&token("carol")), None, "").await;
        assert!(r.status.is_success(), "[{n}] carol may delete her object; dave's verbs at X/lit are not hers to remove and not hers to be refused over: {} {}", r.status, r.text);
        assert!(
            node.store.deployment(&own).expect("deployment").is_none(),
            "[{n}] the definition anchored at the object is removed"
        );
        for route in &others {
            assert!(
                node.store.deployment(route).expect("deployment").is_some(),
                "[{n}] {route} is anchored at another object and stays"
            );
        }
    }
}

#[test]
fn a_coupled_delete_removes_exactly_keeps_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_coupled_delete_removes_a_definition_this_nodes_registry_has_not_loaded,
        a_coupled_delete_removes_exactly_the_definitions_anchored_at_the_object,
        a_coupled_delete_keeps_the_definitions_anchored_at_other_objects_beneath_it,
    );
}

/// Negative: the store-side listing does not widen what a DELETE may remove. A definition anchored
/// at the object that the caller may not write still refuses the whole delete, whether or not this
/// node's registry had loaded it.
async fn a_coupled_delete_still_refuses_an_unloaded_definition_the_caller_may_not_remove() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let node_b = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let before = state(
            b.store.clone(),
            Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true },
            Some(&runner),
        );
        let t = tag();
        let obj = format!("{t}/own");
        // Dave's pattern definition predates the coupled mode: its anchor was never created. Carol's
        // object is then stored at that anchor.
        let route = format!("{obj}/{{id}}:act");
        let r = deploy_js(&before, "dave", &format!("verb={route}&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] dave's deploy: {}", r.text);
        seed(&before, &obj, Some("carol"));
        let r = raw(&node_b, "GET", &format!("/act/{t}/own/7:act/code"), Some(&token("dave")), None, "").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] node B's registry must lack the definition: {}", r.text);
        let r = raw(&node_b, "DELETE", &format!("/act/{obj}"), Some(&token("carol")), None, "").await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "[{n}] carol may not remove dave's verb, so the delete is refused: {}",
            r.text
        );
        assert!(exists(&node_b, &obj), "[{n}] the object stays");
        assert!(node_b.store.deployment(&route).expect("deployment").is_some(), "[{n}] and so does dave's definition");
    }
}

/// The ancestor-creation check reads definitions from the store too: a foreign orphan definition
/// that this node's registry has not loaded still refuses the creation of its anchor.
async fn the_creation_guard_sees_a_definition_this_nodes_registry_has_not_loaded() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let x = format!("{t}/lagp");
        let node_b = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let before = state(
            b.store.clone(),
            Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true },
            Some(&runner),
        );
        let route = format!("{x}/{{id}}:v");
        let r = deploy_js(&before, "alice", &format!("verb={route}&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        assert!(!exists(&before, &x), "[{n}] the fixture is an orphan: its anchor is absent");
        let r = raw(&node_b, "GET", &format!("/act/{x}/7:v/code"), Some(&token("alice")), None, "").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] node B's registry must lack the definition: {}", r.text);
        let r = put_json(&node_b, "bob", &x).await;
        assert_claim(&r, &x, &format!("[{n}] bob creates the anchor of a definition node B has not loaded"));
        assert!(!exists(&node_b, &x), "[{n}] nothing stored");
        assert_eq!(
            put_json(&node_b, "alice", &x).await.status,
            StatusCode::CREATED,
            "[{n}] control: the definition's owner may create it"
        );
    }
}

// ---- definitions (strict binding only) -------------------------------------------------------

async fn a_foreign_orphan_definition_below_the_object_refuses_its_creation() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let x = format!("{t}/p");
        // Alice's pattern definition predates the coupled mode: its anchor object was never created.
        let before = state(
            b.store.clone(),
            Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true },
            Some(&runner),
        );
        let y = format!("{t}/q");
        for route in [format!("{x}/{{id}}:v"), format!("{y}/deep/{{id}}:v")] {
            let r = deploy_js(&before, "alice", &format!("verb={route}&kind=action&exec=public"), BOUND_SET).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        }
        assert!(!exists(&before, &x), "[{n}] the fixture is an orphan: its anchor is absent");

        let st = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let r = put_json(&st, "bob", &x).await;
        assert_claim(&r, &x, &format!("[{n}] bob creates the anchor of alice's definition"));
        assert!(!exists(&st, &x), "[{n}] nothing stored");
        assert_eq!(
            put_json(&st, "alice", &x).await.status,
            StatusCode::CREATED,
            "[{n}] the definition's owner may create its anchor"
        );
        // The same holds for a definition anchored deeper below X.
        let r = put_json(&st, "bob", &y).await;
        assert_claim(&r, &y, &format!("[{n}] bob creates above a deeper orphan"));
    }
}

#[test]
fn a_coupled_delete_guard_orphan_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_coupled_delete_still_refuses_an_unloaded_definition_the_caller_may_not_remove,
        the_creation_guard_sees_a_definition_this_nodes_registry_has_not_loaded,
        a_foreign_orphan_definition_below_the_object_refuses_its_creation,
    );
}

async fn under_implicit_binding_a_foreign_pattern_does_not_refuse_creation() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        let x = format!("{t}/p");
        let r = deploy_js(&st, "alice", &format!("verb={x}/{{id}}:v&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let r = put_json(&st, "bob", &x).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] definitions only count under a coupled mode: {}", r.text);
        assert_not_claim(&r, &format!("[{n}]"));
    }
}

// ---- the operator exemption -----------------------------------------------------------------

async fn the_operator_exemption_needs_the_request_signal_and_a_direct_request() {
    let Some(runner) = have_runner() else { return };
    for cfg in [Cfg::INHERIT, Cfg::STRICT] {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, Some(&runner));
            let t = tag();
            let hdr = [SIGNAL];
            let body = r#"{"k":"v"}"#;
            let mk = |x: &str| format!("/act/{x}");
            for x in ["x1", "x2", "x3", "x4", "x5"] {
                seed(&st, &format!("{t}/{x}/c"), Some("alice"));
            }
            // Without the signal, or with any other value, the operator is refused like anyone else.
            let x = format!("{t}/x1");
            let r = call(&st, "PUT", &mk(&x), Some("op"), &[], Some("application/json"), body).await;
            assert_claim(&r, &x, &format!("[{n}] the operator without the signal"));
            let r = call(
                &st,
                "PUT",
                &mk(&x),
                Some("op"),
                &[("X-Restact-Operator-Exempt", "yes")],
                Some("application/json"),
                body,
            )
            .await;
            assert_claim(&r, &x, &format!("[{n}] the operator with another value"));
            // Not the operator: the signal alone exempts nobody.
            let r = call(&st, "PUT", &mk(&x), Some("bob"), &hdr, Some("application/json"), body).await;
            assert_claim(&r, &x, &format!("[{n}] a non-operator with the signal"));
            assert!(!exists(&st, &x), "[{n}] nothing stored by any refused attempt");
            // The operator, on a direct request, with the signal: admitted, owned by the operator.
            let r = call(&st, "PUT", &mk(&x), Some("op"), &hdr, Some("application/json"), body).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] the operator with the signal: {}", r.text);
            assert_eq!(
                owner_of(&st, &x).as_deref(),
                Some("op"),
                "[{n}] the exempt create is the operator's own object"
            );
            // The blob site honours the same rule.
            let xb = format!("{t}/x2");
            let r = call(&st, "PUT", &mk(&xb), Some("op"), &[], Some("application/octet-stream"), "raw").await;
            assert_claim(&r, &xb, &format!("[{n}] blob, no signal"));
            let r = call(&st, "PUT", &mk(&xb), Some("op"), &hdr, Some("application/octet-stream"), "raw").await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] blob with the signal: {}", r.text);
            // A verb frame is never exempt, whoever invokes it and whatever header rides the request.
            // (Its own namespace: the anchor object must be created by alice, above nothing foreign.)
            let v = tag();
            if cfg.binding.is_coupled() {
                // Strict needs the anchor object first.
                let r =
                    deploy_js(&st, "alice", &format!("verb={v}/{{id}}:mk&kind=action&exec=public"), BOUND_SET).await;
                assert_eq!(r.status, StatusCode::CONFLICT, "pre-deploy: anchor absent under strict: {}", r.text);
                assert_eq!(put_json(&st, "alice", &v).await.status, StatusCode::CREATED);
            }
            let r = deploy_js(&st, "alice", &format!("verb={v}/{{id}}:mk&kind=action&exec=public"), BOUND_SET).await;
            assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
            let xv = format!("{v}/3");
            seed(&st, &format!("{xv}/c"), Some("alice"));
            let r = call(&st, "POST", &mk(&format!("{xv}:mk")), Some("op"), &hdr, None, "").await;
            assert_claim(&r, &xv, &format!("[{n}] the operator invoking a verb that creates"));
            assert!(!exists(&st, &xv), "[{n}] nothing stored through a verb frame");
        }
    }
}

// ---- accessor-bound and orphan paths --------------------------------------------------------

/// An operator write that accessor dispatch turns into a verb call gets no exemption.
async fn an_operator_write_dispatched_to_an_accessor_is_not_exempt() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        assert_eq!(put_json(&st, "alice", &t).await.status, StatusCode::CREATED);
        let r = deploy_js(&st, "alice", &format!("verb={t}/{{id}}:set&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let x = format!("{t}/5");
        seed(&st, &format!("{x}/c"), Some("alice"));
        let r =
            call(&st, "PATCH", &format!("/act/{x}"), Some("op"), &[SIGNAL], Some("application/json"), r#"{"k":"v"}"#)
                .await;
        assert_claim(&r, &x, &format!("[{n}] an operator PATCH that dispatches to :set"));
    }
}

#[test]
fn under_implicit_binding_exemption_write_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        under_implicit_binding_a_foreign_pattern_does_not_refuse_creation,
        the_operator_exemption_needs_the_request_signal_and_a_direct_request,
        an_operator_write_dispatched_to_an_accessor_is_not_exempt,
    );
}

// ---- the operator signal's edge decision and the bootstrap degrade ---------------------------

fn principal_of(sub: &str) -> crate::auth::Principal {
    crate::auth::Principal { subject: Some(sub.to_string()), ..crate::auth::Principal::anonymous() }
}

/// The exemption is decided once at the edge, and only a direct, unscoped, undelegated request by an
/// operator carrying the exact signal gets it.
fn the_edge_decision_exempts_only_a_direct_unscoped_operator_request_with_the_signal() {
    use crate::ancestry_guard::{operator_origin, CreateOrigin};
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::STRICT, None);
    let mut signalled = axum::http::HeaderMap::new();
    signalled.insert("x-restact-operator-exempt", "ancestor-claim".parse().expect("value"));
    let mut other = axum::http::HeaderMap::new();
    other.insert("x-restact-operator-exempt", "yes".parse().expect("value"));
    let none = axum::http::HeaderMap::new();
    let op = principal_of("op");
    let exempt = CreateOrigin::Request { operator_exempt: true, signal_absent: false };
    assert_eq!(operator_origin(&st, &signalled, &op, false), exempt, "the control: direct, unscoped, signalled");
    // A sub-scoped credential is refused.
    let mut scoped = principal_of("op");
    scoped.sub_scope = Some(crate::auth::SubScope { prefix: "ws/".to_string(), read_only: false });
    assert_eq!(operator_origin(&st, &signalled, &scoped, false), CreateOrigin::REQUEST, "a sub-scoped operator");
    // A delegated request is refused.
    assert_eq!(operator_origin(&st, &signalled, &op, true), CreateOrigin::REQUEST, "a delegated operator");
    // The signal must be exact; an operator without it is told so; a non-operator is nobody special.
    assert_eq!(
        operator_origin(&st, &other, &op, false),
        CreateOrigin::Request { operator_exempt: false, signal_absent: true }
    );
    assert_eq!(
        operator_origin(&st, &none, &op, false),
        CreateOrigin::Request { operator_exempt: false, signal_absent: true }
    );
    assert_eq!(operator_origin(&st, &signalled, &principal_of("bob"), false), CreateOrigin::REQUEST);
}

/// A guard refusal while bootstrapping a backing object prints a boot `warning:` and boot goes on.
fn bootstrap_degrades_with_a_warning_when_the_guard_refuses_a_backing_object() {
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    let st = state(Arc::new(crate::store::MemStore::new()), Cfg::STRICT, None);
    let t = tag();
    seed(&st, &format!("{t}/bk/child"), Some("alice"));
    crate::bootstrap::ensure_backing_object(&st, &format!("{t}/bk:act"));
    assert!(!exists(&st, &format!("{t}/bk")), "the refused backing object was not created");
    let lines: Vec<String> = layer.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
    assert!(
        lines.iter().any(|m| m.starts_with("warning:") && m.contains(&format!("{t}/bk"))),
        "a boot warning names the object: {lines:?}"
    );
}

#[test]
fn the_hook_registrants_decision_warning_cases() {
    crate::tests::test_support::run_cases!(
        the_hook_registrants_include_a_hook_this_nodes_registry_has_not_loaded,
        the_edge_decision_exempts_only_a_direct_unscoped_operator_request_with_the_signal,
        bootstrap_degrades_with_a_warning_when_the_guard_refuses_a_backing_object,
    );
}

// ---- the signal is honoured only on a direct, full-authority request (HTTP wiring) ------------

async fn put_with_bearer(st: &Arc<AppState>, bearer: &str, path: &str) -> R {
    let b = Request::builder()
        .method("PUT")
        .uri(format!("/act/{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(SIGNAL.0, SIGNAL.1);
    let resp = crate::grants::test_router(st)
        .oneshot(b.body(Body::from(r#"{"k":"v"}"#)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

/// A delegated token for operator `op`, acted on by `actor`, over a stored write-capable grant;
/// `None` on a store without grant support.
fn delegated_op_token(st: &Arc<AppState>, op: &str, actor: &str) -> Option<String> {
    let mut g = crate::tests::grants_tests::rec(op, actor);
    g.read_only = false;
    if st.store.put_grant(&g).is_err() {
        return None;
    }
    crate::tests::grants_tests::mark_exchanged(&st.store, &g.id);
    let now = crate::store::now_unix();
    Some(crate::auth::mint_hs256(
        &serde_json::json!({"sub": op, "aud": "restact-delegated", "act": {"sub": actor}, "grant": g.id, "iat": now, "exp": now + 600}),
        SECRET,
    ))
}

/// A delegated token and a path-scoped sub-token naming an operator get no exemption even with
/// the signal: the refusal is the same as for anyone.
async fn a_delegated_or_sub_scoped_operator_gets_no_exemption_even_with_the_signal() {
    for cfg in [Cfg::INHERIT, Cfg::STRICT] {
        for b in backends() {
            let n = b.name;
            let st = state(b.store.clone(), cfg, None);
            let t = tag();
            seed(&st, &format!("{t}/d/c"), Some("alice"));
            seed(&st, &format!("{t}/s/c"), Some("alice"));
            // Control: the operator's own full bearer with the signal is exempt.
            let r = put_with_bearer(&st, &token("op"), &format!("{t}/ctl")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] control: no foreign descendant: {}", r.text);
            seed(&st, &format!("{t}/e/c"), Some("alice"));
            let r = put_with_bearer(&st, &token("op"), &format!("{t}/e")).await;
            assert_eq!(
                r.status,
                StatusCode::CREATED,
                "[{n}] control: the operator with the signal is exempt: {}",
                r.text
            );

            if let Some(dt) = delegated_op_token(&st, "op", "bob") {
                let x = format!("{t}/d");
                let r = put_with_bearer(&st, &dt, &x).await;
                assert_claim(&r, &x, &format!("[{n}] a delegated operator token with the signal"));
                assert!(!exists(&st, &x), "[{n}] nothing stored");
            }
            let sub = crate::tests::grants_tests::token_with(
                "op",
                serde_json::json!({"aud": "restact-subtoken", "prefix": t}),
            );
            let x = format!("{t}/s");
            let r = put_with_bearer(&st, &sub, &x).await;
            assert!(
                !r.status.is_success(),
                "[{n}] a sub-scoped operator token with the signal: {} {}",
                r.status,
                r.text
            );
            assert!(!exists(&st, &x), "[{n}] nothing stored");
        }
    }
}

/// An operator's exempt direct create fires its `onCreate` hook; the hook's own create above a
/// foreign descendant is refused: the hook is a verb frame and carries no exemption.
async fn a_hook_fired_by_an_exempt_create_is_not_itself_exempt() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::INHERIT, Some(&runner));
        let t = tag();
        let (sa, mk) = (format!("{t}/sa"), format!("{t}/mk"));
        seed(&st, &format!("{sa}/c"), Some("alice"));
        let hook = format!(
            r#"function invoke(i){{ var r = "none"; try {{ obj.setAt("{sa}","k","v"); r = "no-error"; }} catch(e) {{ r = String(e && e.message).indexOf("ancestor-claim") >= 0 ? "claim" : "other"; }} obj.setAt("{mk}","r",r); return "ok"; }}"#
        );
        let r = deploy_js(&st, "carol", &format!("verb={t}/{{id}}:onCreate&kind=action"), &hook).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        // The operator's own create is exempt (alice owns something below it).
        let x = format!("{t}/x");
        seed(&st, &format!("{x}/c"), Some("alice"));
        // Public read, because carol's hook runs only for an object she may read.
        let body = r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;
        let r = call(&st, "PUT", &format!("/act/{x}"), Some("op"), &[SIGNAL], Some("application/json"), body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] the exempt create: {}", r.text);
        let mut seen = String::new();
        for _ in 0..100 {
            seen = st.store.get_attrs(&mk).expect("get_attrs").str_of("r").map(String::from).unwrap_or_default();
            if !seen.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(seen, "claim", "[{n}] the hook ran (else this is vacuous) and its create was refused");
        assert!(!exists(&st, &sa), "[{n}] the hook's refused create stored nothing");
    }
}

// ---- the operator log lines --------------------------------------------------------------------

fn capture_lines() -> (crate::telemetry::test_capture::CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    (layer, g)
}

fn claim_lines(layer: &crate::telemetry::test_capture::CaptureLayer) -> Vec<String> {
    layer
        .events()
        .iter()
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.starts_with("ancestor-claim: refused create of"))
        .collect()
}

/// A walk that reaches its check limit refuses, and the operator line says so.
fn the_check_limit_refusal_logs_the_bound() {
    for b in backends() {
        let n = b.name;
        let fs = crate::tests::fault_store_tests::FaultStore::new(b.store.clone());
        let st = state(fs.clone(), Cfg::STRICT, None);
        let t = tag();
        fs.force_probe_bound();
        let (layer, _g) = capture_lines();
        crate::bootstrap::ensure_backing_object(&st, &format!("{t}/bk:act"));
        assert!(!exists(&st, &format!("{t}/bk")), "[{n}] the refused backing object was not created");
        let lines = claim_lines(&layer);
        assert!(
            lines.iter().any(|m| m.contains("check limit reached") && m.contains(&format!("{t}/bk"))),
            "[{n}] {lines:?}"
        );
    }
}

/// An ownerless descendant is foreign, and the line says the owner is `(none)`.
fn an_ownerless_descendant_logs_none_as_its_owner() {
    for b in backends() {
        let n = b.name;
        let st = state(b.store.clone(), Cfg::STRICT, None);
        let t = tag();
        seed(&st, &format!("{t}/bk/child"), None);
        let (layer, _g) = capture_lines();
        crate::bootstrap::ensure_backing_object(&st, &format!("{t}/bk:act"));
        let lines = claim_lines(&layer);
        assert!(
            lines.iter().any(|m| m.contains("first foreign object")
                && m.contains(&format!("{t}/bk/child"))
                && m.contains("owned by (none)")),
            "[{n}] {lines:?}"
        );
    }
}

#[test]
fn the_check_limit_descendant_cases() {
    crate::tests::test_support::run_cases!(
        the_check_limit_refusal_logs_the_bound,
        an_ownerless_descendant_logs_none_as_its_owner,
    );
}

/// A foreign definition refuses, and the line names the `definition` kind.
async fn a_foreign_definition_logs_the_definition_kind() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let t = tag();
        let x = format!("{t}/p");
        let before = state(
            b.store.clone(),
            Cfg { binding: ObjectBinding::Implicit, inheritance: false, atomic: false, auth: true },
            Some(&runner),
        );
        let r = deploy_js(&before, "alice", &format!("verb={x}/{{id}}:v&kind=action&exec=public"), BOUND_SET).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let st = state(b.store.clone(), Cfg::STRICT, Some(&runner));
        let (layer, _g) = capture_lines();
        crate::bootstrap::ensure_backing_object(&st, &format!("{x}:act"));
        let lines = claim_lines(&layer);
        assert!(lines.iter().any(|m| m.contains("first foreign definition")), "[{n}] {lines:?}");
    }
}

#[test]
fn a_delegated_scoped_fired_definition_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_delegated_or_sub_scoped_operator_gets_no_exemption_even_with_the_signal,
        a_hook_fired_by_an_exempt_create_is_not_itself_exempt,
        a_foreign_definition_logs_the_definition_kind,
    );
}
