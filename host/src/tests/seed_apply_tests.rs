//! The apply half of startup seeding, seen through the executor and the store (ADR-0193): what a seed does between the
//! plan and the commit. The plan's own cases live in seed.rs, the black-box boot cases in host/tests.
//!
//! A spy executor and a section-recording coordinator observe the order of events (compile outside every lock, commit
//! inside the verb section with the anchor held), so a later change of the apply cannot silently move them.
//!
//! Not covered here: the audit's acceptance of a seeded `$policy` (the audit still takes the old bootstrap's Seeds), and
//! the openat2 fallback, which seed.rs pins at the Root level in both confinement modes (apply opens its roots itself).
//! `Executor::prepare_source_trusted`'s backstop and its ProcessExecutor forwarding are pinned in
//! source_validate_budget_tests, directly and through the seed.
//!
//! Run with `cargo test -p restactd --lib seed_apply`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::executors::{ExactRegistration, Executor, ObjectRepr, ReownVerbOutcome};
use crate::policy::ObjectBinding;
use crate::seed::{self, SeedPlan};
use crate::store::{sha256_hex, MemStore, Store};
use crate::telemetry::facade::{TARGET_BOOT, TARGET_GUEST_BOOT};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::compile_deploy_tests::wat_unique;
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::{DeployError, DeployInfo, DeployOptions, InvokeError, VerbKind, WasmtimeExecutor};
use crate::write_rules::WriteRules;

// ------------------------------------------------------------------------------------------ rig

pub(super) type Stop = Mutex<Option<Box<dyn FnOnce() + Send>>>;

fn run_stop(stop: &Stop) {
    let hook = stop.lock().unwrap().take();
    if let Some(f) = hook {
        f();
    }
}

/// What the spy executor and the recording coordinator saw, in one place.
#[derive(Default)]
pub(super) struct Probe {
    /// Runs before the next look-up of a verb's properties.
    pub(super) before_props: Stop,
    /// Runs before the next look-up of the route a verb is defined at.
    pub(super) before_defining: Stop,
    /// Runs after the next verb policy or property look-up that found nothing, before it returns.
    pub(super) after_miss: Stop,
    /// Verb sections open right now, each with its lock keys.
    open: Mutex<Vec<Vec<String>>>,
    /// (route, sections open) at each prepare.
    prepared: Mutex<Vec<(String, usize)>>,
    /// (route, the sections open) at each commit.
    committed: Mutex<Vec<(String, Vec<Vec<String>>)>>,
    /// (path, sections open) at each object write through the executor.
    puts: Mutex<Vec<(String, usize)>>,
    /// A foreign deploy to run between a prepare's start and its commit: (route, bytes, deployer). Taken once.
    race: Mutex<Option<(String, Vec<u8>, String)>>,
}

impl Probe {
    fn on_prepare(&self, route: &str) {
        let n = self.open.lock().unwrap().len();
        self.prepared.lock().unwrap().push((route.to_string(), n));
    }
    fn on_commit(&self, route: &str) {
        let open = self.open.lock().unwrap().clone();
        self.committed.lock().unwrap().push((route.to_string(), open));
    }
    fn on_object_put(&self, path: &str) {
        let n = self.open.lock().unwrap().len();
        self.puts.lock().unwrap().push((path.to_string(), n));
    }
    fn clear(&self) {
        self.prepared.lock().unwrap().clear();
        self.committed.lock().unwrap().clear();
        self.puts.lock().unwrap().clear();
    }
    fn prepared_routes(&self) -> Vec<String> {
        self.prepared.lock().unwrap().iter().map(|(r, _)| r.clone()).collect()
    }
}

/// The in-process coordinator, claiming to span nodes so every verb write takes a section, and noting the keys of each.
struct DepthCoord {
    inner: InProcessCoordinator,
    probe: Arc<Probe>,
}

impl Coordinator for DepthCoord {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.inner.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }
    fn spans_nodes(&self) -> bool {
        true
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        let keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        self.inner.with_locks(&keys.iter().map(String::as_str).collect::<Vec<_>>(), &mut || {
            self.probe.open.lock().unwrap().push(keys.clone());
            let r = body();
            self.probe.open.lock().unwrap().pop();
            r
        })
    }
    fn claim_schedule(&self, rec: &crate::store::RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.inner.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, id: &str, seq: u64) -> bool {
        self.inner.claim_subscription_fire(id, seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.inner.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

/// A real executor that reports each prepare, commit and object write to the probe.
pub(super) struct SpyExec {
    pub(super) inner: Arc<dyn Executor>,
    pub(super) probe: Arc<Probe>,
}

impl Executor for SpyExec {
    fn identity_disclosed(&self) -> bool {
        self.inner.identity_disclosed()
    }
    fn verb_creation_gate(&self, route: &str, owner: &str) -> Result<(), crate::quota::VerbCapRefusal> {
        self.inner.verb_creation_gate(route, owner)
    }
    fn deploy(&self, route: &str, wasm: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError> {
        self.inner.deploy(route, wasm, opts)
    }
    fn deploy_source(&self, route: &str, source: &[u8], opts: DeployOptions) -> Result<DeployInfo, DeployError> {
        self.inner.deploy_source(route, source, opts)
    }
    fn withdraw_script_runtime(&self, mt: &str) {
        self.inner.withdraw_script_runtime(mt)
    }
    fn register_script_runtime(&self, mt: &str, wasm: &[u8]) -> Result<String, crate::wasm_exec::RunnerRegisterError> {
        self.inner.register_script_runtime(mt, wasm)
    }
    fn prepare_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        want_wasm: bool,
        opts: &DeployOptions,
    ) -> Result<crate::wasm_exec::PreparedDeploy, DeployError> {
        self.probe.on_prepare(route);
        let race = self.probe.race.lock().unwrap().take();
        if let Some((r, theirs, by)) = race.filter(|(r, _, _)| r == route) {
            let policy = crate::policy::Policy::default_for(&by);
            self.inner
                .deploy(&r, &theirs, DeployOptions { deployed_by: Some(by), policy, ..wait_opts() })
                .expect("the racing deploy");
        }
        self.inner.prepare_deploy(route, bytes, want_wasm, opts)
    }
    fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: crate::wasm_exec::PreparedDeploy,
        opts: DeployOptions,
    ) -> Result<DeployInfo, DeployError> {
        self.probe.on_commit(route);
        self.inner.commit_deploy(route, bytes, prepared, opts)
    }
    fn replay_floor(&self, topic: &str) -> Result<u64, InvokeError> {
        self.inner.replay_floor(topic)
    }
    fn judged_topic_read(
        &self,
        topic: &str,
        reader: Option<&crate::auth::Principal>,
        dated: bool,
        first: &mut dyn FnMut(),
    ) -> Result<crate::executors::TopicRead, crate::InvokeError> {
        self.inner.judged_topic_read(topic, reader, dated, first)
    }
    fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &crate::auth::Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvokeError> {
        self.inner.invoke(route, required, principal, input)
    }
    fn invoke_http(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &crate::auth::Principal,
        input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        self.inner.invoke_http(route, required, principal, input, entry)
    }
    fn descriptors(&self) -> Vec<crate::registry::VerbInfo> {
        self.inner.descriptors()
    }
    fn script_languages(&self) -> Vec<String> {
        self.inner.script_languages()
    }
    fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        self.inner.resolve_kind(route)
    }
    fn resolve_defining_route(&self, route: &str) -> Option<String> {
        run_stop(&self.probe.before_defining);
        self.inner.resolve_defining_route(route)
    }
    fn query_refusal(
        &self,
        route: &str,
        required: crate::wasm_exec::VerbKind,
        principal: &crate::auth::Principal,
        account: &crate::http_verb::webhook::account::CostAccount,
        q: &crate::query_params::ParsedQuery,
    ) -> Option<crate::wasm_exec::InvokeError> {
        self.inner.query_refusal(route, required, principal, account, q)
    }
    fn restore_refusal(&self) -> Option<InvokeError> {
        self.inner.restore_refusal()
    }
    fn lookup_note(&self) -> u64 {
        self.inner.lookup_note()
    }
    fn miss_refusal(&self, note: u64) -> Option<InvokeError> {
        self.inner.miss_refusal(note)
    }
    fn verb_policy(&self, route: &str) -> Option<crate::policy::Policy> {
        let found = self.inner.verb_policy(route);
        if found.is_none() {
            run_stop(&self.probe.after_miss);
        }
        found
    }
    fn verb_registration_at(&self, route: &str) -> Option<ExactRegistration> {
        self.inner.verb_registration_at(route)
    }
    fn native_write_conflict(
        &self,
        route: &str,
        write: crate::registry::NativeWrite,
    ) -> Option<crate::registry::NativeConflict> {
        self.inner.native_write_conflict(route, write)
    }
    fn try_verb_code(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String)>> {
        self.inner.try_verb_code(route)
    }
    fn try_verb_source(&self, route: &str) -> std::io::Result<Option<(Vec<u8>, String, String)>> {
        self.inner.try_verb_source(route)
    }
    fn try_verb_history(&self, route: &str) -> std::io::Result<Option<crate::store::DeploymentRecord>> {
        self.inner.try_verb_history(route)
    }
    fn verb_info(&self, route: &str) -> Option<crate::registry::VerbInfo> {
        self.inner.verb_info(route)
    }
    fn set_advertised_features(&self, features: std::sync::Arc<std::collections::BTreeSet<String>>) {
        self.inner.set_advertised_features(features)
    }
    fn advertised_features(&self) -> Option<std::sync::Arc<std::collections::BTreeSet<String>>> {
        self.inner.advertised_features()
    }
    fn replace_code(
        &self,
        route: &str,
        wasm: &[u8],
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_code(route, wasm, by, via, hint)
    }
    fn replace_source(
        &self,
        route: &str,
        source: &[u8],
        mt: &str,
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.replace_source(route, source, mt, by, via, hint)
    }
    fn code_target(&self, route: &str) -> std::io::Result<Option<crate::wasm_exec::CodeTarget>> {
        self.inner.code_target(route)
    }
    fn prepare_override(
        &self,
        from: &crate::wasm_exec::InheritedDefinition,
        copy: &crate::wasm_exec::OverrideWrite,
        bytes: &[u8],
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_override(from, copy, bytes)
    }
    fn commit_override(
        &self,
        from: &crate::wasm_exec::InheritedDefinition,
        copy: &crate::wasm_exec::OverrideWrite,
        bytes: &[u8],
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Result<crate::wasm_exec::Overridden, DeployError> {
        self.inner.commit_override(from, copy, bytes, hint)
    }
    fn prepare_replace(
        &self,
        route: &str,
        bytes: &[u8],
        mt: Option<&str>,
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_replace(route, bytes, mt)
    }
    fn prepare_rollback(
        &self,
        route: &str,
        sha: &str,
        src: Option<&str>,
        mt: Option<&str>,
    ) -> Option<crate::wasm_exec::PreparedReplace> {
        self.inner.prepare_rollback(route, sha, src, mt)
    }
    fn set_policy(
        &self,
        route: &str,
        policy: crate::policy::Policy,
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<(), DeployError>> {
        self.inner.set_policy(route, policy, by, via)
    }
    fn verb_props(&self, route: &str) -> Option<Vec<crate::store::PropertyDefRecord>> {
        run_stop(&self.probe.before_props);
        let found = self.inner.verb_props(route);
        if found.is_none() {
            run_stop(&self.probe.after_miss);
        }
        found
    }
    fn set_properties(
        &self,
        route: &str,
        props: Vec<crate::store::PropertyDefRecord>,
        writer: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
    ) -> Option<Result<crate::executors::PropsWrite, DeployError>> {
        self.inner.set_properties(route, props, writer, via)
    }
    fn visit_property_overlaps(
        &self,
        rec: &crate::store::DeploymentRecord,
        visit: &mut dyn FnMut(crate::executors::DeclarationOverlap),
    ) -> std::io::Result<()> {
        self.inner.visit_property_overlaps(rec, visit)
    }
    fn reown(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>> {
        self.inner.reown(route, from, to)
    }
    fn rollback(
        &self,
        route: &str,
        sha: &str,
        src: Option<&str>,
        mt: Option<&str>,
        by: Option<String>,
        via: Option<crate::store::DelegatedWrite>,
        hint: Option<crate::wasm_exec::PreparedReplace>,
    ) -> Option<Result<DeployInfo, DeployError>> {
        self.inner.rollback(route, sha, src, mt, by, via, hint)
    }
    fn remove(&self, route: &str) -> Option<Result<(), DeployError>> {
        self.inner.remove(route)
    }
    fn reload_route(&self, route: &str) {
        self.inner.reload_route(route)
    }
    fn refresh_held(&self, route: &str) -> std::io::Result<()> {
        self.inner.refresh_held(route)
    }
    fn refresh_definitions(&self, route: &str) -> std::io::Result<()> {
        self.inner.refresh_definitions(route)
    }
    fn reload_all(&self) {
        self.inner.reload_all()
    }
    fn reset(&self) -> Result<(), InvokeError> {
        self.inner.reset()
    }
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.inner.checkpoint(dest)
    }
    fn object_get(&self, p: &str, who: &crate::auth::Principal) -> Option<crate::store::Attrs> {
        self.inner.object_get(p, who)
    }
    fn object_get_checked(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> std::result::Result<Option<crate::store::Attrs>, crate::wasm_exec::InvokeError> {
        self.inner.object_get_checked(p, who)
    }
    fn object_get_withheld(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> std::result::Result<
        Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>,
        crate::wasm_exec::InvokeError,
    > {
        self.inner.object_get_withheld(p, who)
    }
    fn object_put(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> Result<bool, InvokeError> {
        self.probe.on_object_put(p);
        self.inner.object_put(p, who, incoming, pre)
    }
    fn object_put_origin(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        incoming: crate::store::Attrs,
        removals: std::collections::BTreeSet<String>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError> {
        self.probe.on_object_put(p);
        self.inner.object_put_origin(p, who, incoming, removals, pre, origin)
    }
    fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        who: &crate::auth::Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError> {
        self.inner.query_objects(prefix, order_by, descending, predicate, limit, token, who)
    }
    fn object_put_blob_origin(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        ct: &str,
        bytes: Vec<u8>,
        pre: Option<crate::Preconditions>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<bool, InvokeError> {
        self.inner.object_put_blob_origin(p, who, ct, bytes, pre, origin)
    }
    fn object_access(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> Result<Option<crate::executors::ObjectAccess>, InvokeError> {
        self.inner.object_access(p, who)
    }
    fn object_provenance(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> Result<Option<serde_json::Value>, InvokeError> {
        self.inner.object_provenance(p, who)
    }
    fn object_get_blob_checked(
        &self,
        p: &str,
        who: &crate::auth::Principal,
    ) -> Result<Option<(String, Vec<u8>)>, InvokeError> {
        self.inner.object_get_blob_checked(p, who)
    }
    fn object_directly_readable_checked(&self, p: &str, who: &crate::auth::Principal) -> Result<bool, InvokeError> {
        self.inner.object_directly_readable_checked(p, who)
    }
    fn hook_reader_gap(&self, route: &str, owner: &str) -> bool {
        self.inner.hook_reader_gap(route, owner)
    }
    fn object_write_allowed_checked(&self, p: &str, who: &crate::auth::Principal) -> Result<bool, InvokeError> {
        self.inner.object_write_allowed_checked(p, who)
    }
    fn readers_can_read(&self, p: &str, who: &crate::auth::Principal) -> crate::policy::Decision {
        self.inner.readers_can_read(p, who)
    }
    fn object_get_repr(&self, p: &str, who: &crate::auth::Principal) -> ObjectRepr {
        self.inner.object_get_repr(p, who)
    }
    fn object_owner(&self, p: &str) -> Result<Option<String>, InvokeError> {
        self.inner.object_owner(p)
    }
    fn object_policy(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        raw: bool,
    ) -> Result<Option<crate::executors::PolicyReadback>, InvokeError> {
        self.inner.object_policy(p, who, raw)
    }
    fn object_get_for_use(
        &self,
        object_path: &str,
        principal: &Principal,
    ) -> std::result::Result<
        Option<(crate::store::Attrs, Vec<crate::wasm_exec::Withheld>)>,
        crate::wasm_exec::InvokeError,
    > {
        self.inner.object_get_for_use(object_path, principal)
    }
    fn object_own_policy_raw(&self, p: &str) -> std::result::Result<Option<String>, crate::wasm_exec::InvokeError> {
        self.inner.object_own_policy_raw(p)
    }
    fn accessor_read_advisory(
        &self,
        r: &str,
        who: &crate::auth::Principal,
        anon: bool,
    ) -> Option<crate::executors::AccessorAdvisory> {
        self.inner.accessor_read_advisory(r, who, anon)
    }
    fn object_delete(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        cascade: bool,
        pre: Option<&crate::Preconditions>,
    ) -> Result<(), InvokeError> {
        self.inner.object_delete(p, who, cascade, pre)
    }
    fn quota_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        self.inner.quota_exceeded(tenant)
    }
    fn quota_debit(&self, tenant: &str, fuel: u64) {
        self.inner.quota_debit(tenant, fuel)
    }
    fn secret_seal(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        value: zeroize::Zeroizing<Vec<u8>>,
        if_version: Option<&str>,
        origin: crate::ancestry_guard::CreateOrigin,
    ) -> Result<crate::wasm_exec::Sealed, InvokeError> {
        self.inner.secret_seal(p, who, value, if_version, origin)
    }
    fn secret_mount_delete(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        pre: &crate::Preconditions,
        cascade: bool,
    ) -> Result<(), InvokeError> {
        self.inner.secret_mount_delete(p, who, pre, cascade)
    }
}

struct Rig {
    st: Arc<AppState>,
    probe: Arc<Probe>,
    store: Arc<dyn Store>,
}

fn rig(binding: ObjectBinding) -> Rig {
    rig_with(binding, |_| {})
}

/// A rig whose executor is set up by `setup` (native verbs, engine switches) before the spy wraps it.
fn rig_with(binding: ObjectBinding, setup: impl FnOnce(&mut WasmtimeExecutor)) -> Rig {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let probe = Arc::new(Probe::default());
    let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
    setup(&mut inner);
    let exec = Arc::new(SpyExec { inner: Arc::new(inner), probe: probe.clone() });
    let st = crate::tests::http_tests::mk_state_bound(exec, None, Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = Arc::new(DepthCoord {
        inner: InProcessCoordinator::new(store.clone()).expect("coordinator"),
        probe: probe.clone(),
    });
    Rig { st: Arc::new(st), probe, store }
}

/// A bundle directory: the manifest over `entries` and the files beside it.
fn bundle(entries: Vec<Value>, files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let d = tempfile::tempdir().expect("tempdir");
    std::fs::write(d.path().join("restact-seed.json"), json!({ "restact_seed": 1, "entries": entries }).to_string())
        .expect("manifest");
    for (name, bytes) in files {
        let p = d.path().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).expect("mkdir");
        std::fs::write(p, bytes).expect("file");
    }
    d
}

fn plan_for(r: &Rig, d: &tempfile::TempDir) -> SeedPlan {
    seed::plan(&WriteRules::from_state(&r.st), &[d.path().to_path_buf()]).expect("the bundle plans")
}

fn apply(r: &Rig, plan: &SeedPlan) -> Result<(), String> {
    seed::apply(&r.st, plan).map_err(|e| e.to_string())
}

/// Deploy a wasm verb outside the seed, as `by` (None: anonymous), then forget what the spy saw. A real
/// foreign deploy records the deployer and makes it the policy owner.
fn deploy_as(r: &Rig, route: &str, wasm: &[u8], by: Option<&str>) {
    let policy = crate::policy::Policy::default_for(by.unwrap_or("anonymous"));
    r.st.exec
        .deploy(route, wasm, DeployOptions { deployed_by: by.map(String::from), policy, ..wait_opts() })
        .expect("setup deploy");
    r.probe.clear();
}

/// The deployer-only form: the record names `by` as its deployer while the policy still says anonymous.
fn deploy_recorded_as(r: &Rig, route: &str, wasm: &[u8], by: &str) {
    r.st.exec
        .deploy(route, wasm, DeployOptions { deployed_by: Some(by.to_string()), ..wait_opts() })
        .expect("setup deploy");
    r.probe.clear();
}

/// An object another principal owns, whose write ACL admits only its owner.
fn foreign_object(r: &Rig, path: &str, members: &[(&str, &str)]) {
    let mut a = std::collections::BTreeMap::new();
    a.insert("$owner".to_string(), Value::from("alice"));
    a.insert("$policy".to_string(), Value::from(r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#));
    for (k, v) in members {
        a.insert(k.to_string(), Value::from(*v));
    }
    r.store.put_attrs(path, &a).expect("seed foreign object");
}

fn registered(r: &Rig, route: &str) -> bool {
    r.st.exec.verb_registration_at(route).is_some()
}

fn code_sha(r: &Rig, route: &str) -> Option<String> {
    r.st.exec.verb_code(route).map(|(bytes, _)| sha256_hex(&bytes))
}

fn capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    (layer, guard)
}

/// The messages logged on `target`.
fn lines(layer: &CaptureLayer, target: &str) -> Vec<String> {
    layer.events().iter().filter(|e| e.target == target).filter_map(|e| e.fields.get("message").cloned()).collect()
}

fn verb(route: &str, module: &str, optional: bool) -> Value {
    json!({ "verb": route, "module": module, "optional": optional })
}

// ------------------------------------------------------------------------------------------ controls

/// The spy sees a prepare and a commit made through the state's executor: the later cases rely on it, so a renamed
/// method breaks here instead of turning them into vacuous passes.
fn the_spy_sees_the_executor_calls_it_is_built_to_see() {
    let r = rig(ObjectBinding::Implicit);
    let wasm = wat_unique(900);
    let opts = wait_opts();
    let prepared = r.st.exec.prepare_deploy("spy/ctl:run", &wasm, true, &opts).expect("prepare");
    r.st.exec.commit_deploy("spy/ctl:run", &wasm, prepared, opts).expect("commit");
    assert_eq!(r.probe.prepared_routes(), ["spy/ctl:run"]);
    assert_eq!(r.probe.committed.lock().unwrap().len(), 1);
    assert!(registered(&r, "spy/ctl:run"));
}

// ------------------------------------------------------------------------------------------ read, hash, deploy

fn the_bytes_deployed_and_written_are_the_bytes_the_plan_hashed() {
    let r = rig(ObjectBinding::Implicit);
    let wasm = wat_unique(901);
    let text = "hello seed";
    let d = bundle(
        vec![
            verb("hash/v:run", "v.wasm", false),
            json!({ "object": "hash/o", "members": { "k": 1 }, "text": { "body": "b.txt" } }),
        ],
        &[("v.wasm", &wasm), ("b.txt", text.as_bytes())],
    );
    let plan = plan_for(&r, &d);
    apply(&r, &plan).expect("the bundle applies");
    let seed::Body::Verb(v) = &plan.dirs[0].entries[0].body else { panic!("a verb entry") };
    assert_eq!(code_sha(&r, "hash/v:run").as_deref(), Some(v.sha256.as_str()), "the stored module is the hashed one");
    assert_eq!(v.sha256, sha256_hex(&wasm));
    let o = r.st.exec.object_get("hash/o", &Principal::anonymous()).expect("the object is written");
    assert_eq!(o.get("body"), Some(&Value::from(text)));
    assert_eq!(o.get("k"), Some(&json!(1)));
}

fn a_module_changed_after_the_plan_is_refused_and_never_compiled() {
    let r = rig(ObjectBinding::Implicit);
    let d = bundle(vec![verb("chg/a:run", "a.wasm", false)], &[("a.wasm", &wat_unique(902))]);
    let plan = plan_for(&r, &d);
    std::fs::write(d.path().join("a.wasm"), wat_unique(903)).unwrap();
    let e = apply(&r, &plan).expect_err("a changed file refuses a required entry");
    assert!(e.contains("changed during seeding"), "{e}");
    assert!(!registered(&r, "chg/a:run"));
    assert!(r.probe.prepared_routes().is_empty(), "the changed bytes are not compiled");
}

fn an_optional_entry_changed_after_the_plan_warns_and_the_rest_apply() {
    let r = rig(ObjectBinding::Implicit);
    let d = bundle(
        vec![verb("chg2/a:run", "a.wasm", true), verb("chg2/b:run", "b.wasm", true)],
        &[("a.wasm", &wat_unique(904)), ("b.wasm", &wat_unique(905))],
    );
    let plan = plan_for(&r, &d);
    std::fs::write(d.path().join("a.wasm"), wat_unique(906)).unwrap();
    let (layer, _g) = capture();
    apply(&r, &plan).expect("an optional failure does not refuse");
    assert!(!registered(&r, "chg2/a:run"));
    assert!(registered(&r, "chg2/b:run"), "the next entry still applies");
    let boot = lines(&layer, TARGET_BOOT);
    let a = plan.dirs[0].entries[0].index;
    assert!(
        boot.iter().any(|l| l.contains("changed during seeding") && l.contains(&format!("entry {a} (chg2/a:run)"))),
        "{boot:?}"
    );
}

fn a_text_file_changed_after_the_plan_writes_nothing_of_its_object() {
    let r = rig(ObjectBinding::Implicit);
    let d = bundle(
        vec![json!({ "object": "chg3/o", "members": { "k": 1 }, "text": { "body": "b.txt" } })],
        &[("b.txt", b"before")],
    );
    let plan = plan_for(&r, &d);
    std::fs::write(d.path().join("b.txt"), "after").unwrap();
    let e = apply(&r, &plan).expect_err("a changed file refuses a required entry");
    assert!(e.contains("changed during seeding"), "{e}");
    assert!(
        r.st.exec.object_get("chg3/o", &Principal::anonymous()).is_none(),
        "neither the members nor the text were written"
    );
}

fn a_reboot_redeploys_an_anonymous_owned_verb_with_the_new_bytes() {
    let r = rig(ObjectBinding::Implicit);
    let (first, second) = (wat_unique(907), wat_unique(908));
    let d = bundle(vec![verb("re/v:run", "v.wasm", false)], &[("v.wasm", &first)]);
    apply(&r, &plan_for(&r, &d)).expect("first boot");
    assert_eq!(code_sha(&r, "re/v:run"), Some(sha256_hex(&first)));
    apply(&r, &plan_for(&r, &d)).expect("the same bundle again");
    std::fs::write(d.path().join("v.wasm"), &second).unwrap();
    apply(&r, &plan_for(&r, &d)).expect("changed bytes");
    assert_eq!(code_sha(&r, "re/v:run"), Some(sha256_hex(&second)), "the seed reconciles on every boot (D7)");
}

// ------------------------------------------------------------------------------------------ ownership

fn a_route_another_principal_owns_is_refused_before_anything_is_compiled() {
    let r = rig(ObjectBinding::Implicit);
    let theirs = wat_unique(909);
    deploy_as(&r, "fr/foreign:run", &theirs, Some("alice"));
    let d = bundle(
        vec![verb("fr/foreign:run", "a.wasm", true), verb("fr/sibling:run", "b.wasm", true)],
        &[("a.wasm", &wat_unique(910)), ("b.wasm", &wat_unique(911))],
    );
    let plan = plan_for(&r, &d);
    let (layer, _g) = capture();
    apply(&r, &plan).expect("an optional refusal does not refuse");
    assert_eq!(
        r.probe.prepared_routes(),
        ["fr/sibling:run"],
        "the sibling compiled (the spy is live), the foreign route did not"
    );
    assert_eq!(code_sha(&r, "fr/foreign:run"), Some(sha256_hex(&theirs)), "the tenant's verb is untouched");
    assert!(registered(&r, "fr/sibling:run"));
    let boot = lines(&layer, TARGET_BOOT);
    assert!(boot.iter().any(|l| l.contains("held by another owner") && l.contains("fr/foreign:run")), "{boot:?}");
}

fn a_route_recorded_as_deployed_by_another_principal_is_refused_even_with_an_anonymous_policy_owner() {
    let r = rig(ObjectBinding::Implicit);
    let theirs = wat_unique(930);
    deploy_recorded_as(&r, "fd/foreign:run", &theirs, "alice");
    let d = bundle(vec![verb("fd/foreign:run", "a.wasm", true)], &[("a.wasm", &wat_unique(931))]);
    let plan = plan_for(&r, &d);
    let (layer, _g) = capture();
    apply(&r, &plan).expect("an optional refusal does not refuse");
    assert!(
        r.probe.prepared_routes().is_empty(),
        "nothing compiled for the foreign route: {:?}",
        r.probe.prepared_routes()
    );
    assert_eq!(code_sha(&r, "fd/foreign:run"), Some(sha256_hex(&theirs)), "the tenant's verb is untouched");
    let boot = lines(&layer, TARGET_BOOT);
    assert!(boot.iter().any(|l| l.contains("held by another owner") && l.contains("fd/foreign:run")), "{boot:?}");
}

/// A native at `route`, shadow-denying unless `allow`.
fn native_at(exec: &WasmtimeExecutor, route: &str, allow: bool) {
    use crate::wasm_exec::{NativeCtx, NativeVerbSpec, Shadow};
    let handler: crate::NativeHandler = Arc::new(|_: &mut NativeCtx| Ok(Vec::new()));
    let spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"))
        .shadow(if allow { Shadow::Allow } else { Shadow::Deny });
    exec.register_native_verb(route, spec, handler);
}

fn a_verb_entry_at_a_natives_key_or_under_a_shadow_denying_one_is_refused_and_one_under_an_allowing_one_is_not() {
    // A coupled binding, which is where a deploy creates its anchor object.
    let r = rig_with(ObjectBinding::Strict, |e| {
        native_at(e, "nk/{id}:t", false);
        native_at(e, "na/{id}:t", true);
    });
    let d = bundle(
        vec![
            verb("nk/{id}:t", "a.wasm", true),
            verb("nk/7:t", "b.wasm", true),
            verb("na/7:t", "c.wasm", true),
            verb("nk/{id}:other", "d.wasm", true),
        ],
        &[
            ("a.wasm", &wat_unique(940)),
            ("b.wasm", &wat_unique(941)),
            ("c.wasm", &wat_unique(942)),
            ("d.wasm", &wat_unique(943)),
        ],
    );
    let plan = plan_for(&r, &d);
    let (layer, _g) = capture();
    apply(&r, &plan).expect("an optional refusal does not refuse");
    let boot = lines(&layer, TARGET_BOOT);
    assert!(
        boot.iter().any(|l| l.contains("nk/{id}:t") && l.contains("cannot be written")),
        "the native's own key: {boot:?}"
    );
    assert!(
        boot.iter().any(|l| l.contains("nk/7:t") && l.contains("covers this route")),
        "below a shadow-denying native: {boot:?}"
    );
    assert!(!registered(&r, "nk/7:t") && r.st.exec.verb_code("nk/7:t").is_none());
    assert!(
        !r.store.get_attrs("na/7").expect("read").is_empty(),
        "control: a seeded verb leaves its anchor object, so the next check can fail"
    );
    assert!(r.store.get_attrs("nk/7").expect("read").is_empty(), "a refused verb leaves no anchor object behind");
    assert!(registered(&r, "na/7:t"), "a native that allows shadowing leaves the route to the seed");
    assert!(registered(&r, "nk/{id}:other"), "another verb name on the same object is no conflict");
    assert!(
        !r.probe.prepared_routes().iter().any(|p| p.starts_with("nk/") && p.ends_with(":t")),
        "nothing compiled for a refused route"
    );
}

fn a_required_verb_entry_at_a_natives_key_refuses_the_apply() {
    let r = rig_with(ObjectBinding::Implicit, |e| native_at(e, "nr/{id}:t", false));
    let d = bundle(vec![verb("nr/{id}:t", "a.wasm", false)], &[("a.wasm", &wat_unique(944))]);
    let e = apply(&r, &plan_for(&r, &d)).expect_err("a required refusal refuses");
    assert!(e.contains("nr/{id}:t") && e.contains("cannot be written"), "{e}");
}

fn an_owner_who_takes_the_route_between_prepare_and_commit_is_refused_by_the_recheck_under_the_lock() {
    let r = rig(ObjectBinding::Implicit);
    let theirs = wat_unique(932);
    *r.probe.race.lock().unwrap() = Some(("rc/raced:run".to_string(), theirs.clone(), "alice".to_string()));
    let d = bundle(vec![verb("rc/raced:run", "a.wasm", true)], &[("a.wasm", &wat_unique(933))]);
    let plan = plan_for(&r, &d);
    let (layer, _g) = capture();
    apply(&r, &plan).expect("an optional refusal does not refuse");
    assert!(
        r.probe.race.lock().unwrap().is_none(),
        "the foreign deploy ran between the plan and the commit (the spy is live)"
    );
    assert!(r.probe.committed.lock().unwrap().is_empty(), "the seed never committed over the new owner");
    assert_eq!(code_sha(&r, "rc/raced:run"), Some(sha256_hex(&theirs)), "alice's code is kept");
    assert_eq!(
        r.st.exec.verb_policy("rc/raced:run").map(|p| p.owner).as_deref(),
        Some("alice"),
        "and alice still owns the route"
    );
    let boot = lines(&layer, TARGET_BOOT);
    assert!(boot.iter().any(|l| l.contains("held by another owner") && l.contains("rc/raced:run")), "{boot:?}");
}

fn a_required_refusal_stops_the_apply_and_keeps_the_earlier_entries() {
    let r = rig(ObjectBinding::Implicit);
    deploy_as(&r, "stop/b:run", &wat_unique(912), Some("alice"));
    let d = bundle(
        vec![
            verb("stop/a:run", "a.wasm", false),
            verb("stop/b:run", "b.wasm", false),
            verb("stop/c:run", "c.wasm", false),
        ],
        &[("a.wasm", &wat_unique(913)), ("b.wasm", &wat_unique(914)), ("c.wasm", &wat_unique(915))],
    );
    let e = apply(&r, &plan_for(&r, &d)).expect_err("a required refusal refuses");
    assert!(e.contains("stop/b:run") && e.contains("held by another owner"), "{e}");
    assert!(registered(&r, "stop/a:run"), "the entry before it stays applied");
    assert!(!registered(&r, "stop/c:run"), "the entry after it never ran");
}

fn an_object_another_principal_owns_keeps_its_members_when_its_acl_refuses_anonymous() {
    let r = rig(ObjectBinding::Implicit);
    foreign_object(&r, "acl/o", &[("a", "1")]);
    let d = bundle(
        vec![
            json!({ "object": "acl/mine", "members": { "a": "1" } }),
            json!({ "object": "acl/o", "members": { "a": "2" } }),
        ],
        &[],
    );
    let e = apply(&r, &plan_for(&r, &d)).expect_err("the write ACL refuses anonymous");
    assert!(e.contains("acl/o"), "{e}");
    assert!(
        r.st.exec.object_get("acl/mine", &Principal::anonymous()).is_some(),
        "the entry before it was applied, so this refusal is the ACL's"
    );
    assert_eq!(r.store.get_attrs("acl/o").unwrap().get("a"), Some(&Value::from("1")));
}

fn a_coupled_anchor_another_principal_owns_refuses_the_verb() {
    let r = rig(ObjectBinding::Strict);
    foreign_object(&r, "anch/things", &[]);
    let d = bundle(vec![verb("anch/things:run", "v.wasm", true)], &[("v.wasm", &wat_unique(916))]);
    let (layer, _g) = capture();
    apply(&r, &plan_for(&r, &d)).expect("an optional refusal does not refuse");
    assert!(!registered(&r, "anch/things:run"));
    assert!(r.probe.committed.lock().unwrap().is_empty(), "nothing was committed under another owner's anchor");
    let boot = lines(&layer, TARGET_BOOT);
    assert!(boot.iter().any(|l| l.contains("anchor") && l.contains("anch/things:run")), "{boot:?}");
    assert_eq!(
        r.store.get_attrs("anch/things").unwrap().get("$owner"),
        Some(&Value::from("alice")),
        "the anchor's owner stays"
    );
}

// ------------------------------------------------------------------------------------------ order

fn a_coupled_verb_that_fails_to_prepare_leaves_no_anchor_behind() {
    let r = rig(ObjectBinding::Strict);
    let d = bundle(
        vec![verb("bad/things:run", "bad.wasm", true), verb("good/things:run", "good.wasm", false)],
        &[("bad.wasm", b"this is not a component"), ("good.wasm", &wat_unique(934))],
    );
    apply(&r, &plan_for(&r, &d)).expect("an optional prepare failure does not refuse");
    let prepared = r.probe.prepared_routes();
    assert!(prepared.contains(&"bad/things:run".to_string()), "the refused module reached its prepare: {prepared:?}");
    assert!(registered(&r, "good/things:run"), "control: the good verb deployed");
    assert!(r.st.exec.object_owner("good/things").unwrap().is_some(), "control: a deployed verb's anchor is created");
    assert!(r.st.exec.object_owner("bad/things").unwrap().is_none(), "a refused module leaves no empty anchor object");
}

/// The anchor is created outside the section (the section holds its lock and the write takes the same one), the
/// compile runs with no section open, and the commit runs inside the section that holds the anchor.
fn a_coupled_verb_compiles_outside_every_section_and_commits_inside_the_one_holding_its_anchor() {
    let r = rig(ObjectBinding::Strict);
    let d = bundle(vec![verb("bound/things:run", "v.wasm", false)], &[("v.wasm", &wat_unique(917))]);
    apply(&r, &plan_for(&r, &d)).expect("the bundle applies");
    assert_eq!(
        *r.probe.prepared.lock().unwrap(),
        [("bound/things:run".to_string(), 0)],
        "no section is open while compiling"
    );
    let committed = r.probe.committed.lock().unwrap().clone();
    assert_eq!(committed.len(), 1, "one commit (the spy is live)");
    assert!(
        committed[0].1.iter().any(|keys| keys.iter().any(|k| k == "bound/things")),
        "the section holds the anchor: {:?}",
        committed[0].1
    );
    assert!(
        r.probe.puts.lock().unwrap().iter().any(|(p, n)| p == "bound/things" && *n == 0),
        "the anchor is created outside the section"
    );
}

fn an_uncoupled_verb_still_commits_inside_a_section_and_compiles_outside() {
    let r = rig(ObjectBinding::Implicit);
    let d = bundle(vec![verb("loose/v:run", "v.wasm", false)], &[("v.wasm", &wat_unique(918))]);
    apply(&r, &plan_for(&r, &d)).expect("the bundle applies");
    assert_eq!(*r.probe.prepared.lock().unwrap(), [("loose/v:run".to_string(), 0)]);
    let committed = r.probe.committed.lock().unwrap().clone();
    assert_eq!(committed.len(), 1);
    assert!(!committed[0].1.is_empty(), "the commit runs in the verb section like an HTTP deploy");
}

// ------------------------------------------------------------------------------------------ log targets

fn a_prepare_failure_logs_on_the_guest_target_and_every_other_failure_on_the_boot_target() {
    const MARKER: &str = "MARKER-9f3a-never-logged";
    let r = rig(ObjectBinding::Implicit);
    deploy_as(&r, "lg/foreign:run", &wat_unique(919), Some("alice"));
    foreign_object(&r, "lg/obj", &[("a", "1")]);
    let d = bundle(
        vec![
            verb("lg/bad:run", "bad.wasm", true),
            verb("lg/foreign:run", "f.wasm", true),
            json!({ "object": "lg/obj", "members": { "secret": MARKER }, "optional": true }),
        ],
        &[("bad.wasm", b"this is not a component"), ("f.wasm", &wat_unique(920))],
    );
    let plan = plan_for(&r, &d);
    let (layer, _g) = capture();
    apply(&r, &plan).expect("optional failures do not refuse");
    let guest = lines(&layer, TARGET_GUEST_BOOT);
    let boot = lines(&layer, TARGET_BOOT);
    assert!(
        guest.len() == 1 && guest[0].contains("lg/bad:run") && guest[0].starts_with("warning: seed: "),
        "{guest:?}"
    );
    assert!(boot.iter().any(|l| l.contains("lg/foreign:run") && l.contains("held by another owner")), "{boot:?}");
    assert!(boot.iter().any(|l| l.contains("lg/obj")), "{boot:?}");
    assert!(
        !boot.iter().any(|l| l.contains("lg/bad:run")),
        "a prepare failure is never on the exported boot target: {boot:?}"
    );
    assert!(!guest.iter().any(|l| l.contains("lg/foreign:run") || l.contains("lg/obj")), "{guest:?}");
    for e in layer.events() {
        assert!(!e.fields.values().any(|v| v.contains(MARKER)), "a member value was logged: {:?}", e.fields);
    }
}

fn a_required_prepare_failure_refuses_and_still_logs_on_the_guest_target() {
    let r = rig(ObjectBinding::Implicit);
    let d = bundle(vec![verb("lg2/bad:run", "bad.wasm", false)], &[("bad.wasm", b"this is not a component")]);
    let (layer, _g) = capture();
    apply(&r, &plan_for(&r, &d)).expect_err("a required prepare failure refuses");
    assert!(lines(&layer, TARGET_GUEST_BOOT).iter().any(|l| l.contains("lg2/bad:run")));
    assert!(!registered(&r, "lg2/bad:run"));
}

fn an_absent_script_tier_is_a_boot_target_skip_for_an_optional_entry_and_a_refusal_for_a_required_one() {
    let r = rig(ObjectBinding::Implicit);
    let js: &[u8] = b"function invoke(i){return 'x';}";
    let d = bundle(
        vec![verb("tier/opt:run", "x.js", true), verb("tier/ok:run", "v.wasm", true)],
        &[("x.js", js), ("v.wasm", &wat_unique(921))],
    );
    let (layer, _g) = capture();
    apply(&r, &plan_for(&r, &d)).expect("an optional entry whose tier is absent is skipped");
    assert!(!registered(&r, "tier/opt:run"));
    assert!(registered(&r, "tier/ok:run"), "the next entry still applies");
    assert!(lines(&layer, TARGET_BOOT).iter().any(|l| l.contains("tier/opt:run")));
    assert!(lines(&layer, TARGET_GUEST_BOOT).is_empty(), "an absent tier is not a guest validation failure");
    let d = bundle(
        vec![verb("tier/first:run", "v.wasm", false), verb("tier/req:run", "x.js", false)],
        &[("x.js", js), ("v.wasm", &wat_unique(922))],
    );
    let e = apply(&r, &plan_for(&r, &d)).expect_err("a required entry whose tier is absent refuses");
    assert!(e.contains("tier/req:run"), "{e}");
    assert!(registered(&r, "tier/first:run"), "the refusal is the tier's, after the entry before it applied");
}

// ------------------------------------------------------------------------------------------ plan size check

/// The executor's cap counts member names, the `$owner` a create stamps and at most 1024 keys
/// (check_object_size_stamped). The plan refuses what the apply would refuse, so boot never half-applies an object.
const OWNER_STAMP: usize = "$owner".len() + "anonymous".len();

fn plan_text(name: &str, size: usize) -> Result<(), String> {
    let mut text = Map::new();
    text.insert(name.to_string(), Value::from("t.txt"));
    let d = bundle(vec![json!({ "object": "sz/o", "text": text })], &[("t.txt", &vec![b'x'; size])]);
    seed::plan(&WriteRules::for_tests(ObjectBinding::Implicit, None), &[d.path().to_path_buf()])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn the_plans_text_size_check_counts_member_names_and_the_owner_stamp() {
    let max = crate::wasm_exec::MAX_OBJECT_BYTES;
    for name_len in [1usize, 100] {
        let name = "t".repeat(name_len);
        let fits = max - name_len - OWNER_STAMP;
        plan_text(&name, fits).unwrap_or_else(|e| panic!("name {name_len}: {fits} bytes fit exactly: {e}"));
        let e = plan_text(&name, fits + 1).expect_err(&format!("name {name_len}: one byte over the executor's cap"));
        assert!(e.contains("limit"), "{e}");
    }
}

/// The running total ends the loop at the file that crosses the cap, so a file after it is never read: a third text
/// member whose file is absent would otherwise be the reported failure.
fn the_plans_running_text_total_ends_the_read_before_a_later_missing_file() {
    let half = vec![b'x'; crate::wasm_exec::MAX_OBJECT_BYTES / 2 + 1];
    let d = bundle(
        vec![json!({ "object": "tot/o", "text": { "a": "a.txt", "b": "b.txt", "c": "absent.txt" } })],
        &[("a.txt", &half), ("b.txt", &half)],
    );
    let e = seed::plan(&WriteRules::for_tests(ObjectBinding::Implicit, None), &[d.path().to_path_buf()])
        .err()
        .expect("two halves are over one object's cap")
        .to_string();
    assert!(e.contains("text members are"), "the running total names the size, not the missing third file: {e}");
    assert!(!e.contains("absent.txt"), "{e}");
}

fn the_plans_member_count_check_counts_the_owner_stamp() {
    let plan_members = |n: usize| {
        let members: Map<String, Value> = (0..n).map(|i| (format!("m{i}"), Value::from("1"))).collect();
        let d = bundle(vec![json!({ "object": "keys/o", "members": members })], &[]);
        seed::plan(&WriteRules::for_tests(ObjectBinding::Implicit, None), &[d.path().to_path_buf()])
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    plan_members(crate::wasm_exec::MAX_OBJECT_KEYS - 1).expect("1023 members and the owner stamp are 1024 keys");
    let e =
        plan_members(crate::wasm_exec::MAX_OBJECT_KEYS).expect_err("1024 members and the owner stamp are one key over");
    assert!(e.contains("1024") || e.contains("propert") || e.contains("limit"), "{e}");
}

/// A seed object over the parsed-size cap (restactd#2360) refuses boot and names the entry; one under it applies.
#[test]
fn object_parsed_cap_a_seed_over_it_refuses_and_names_the_entry() {
    use crate::tests::object_parsed_cap_tests::{records, OVER, UNDER};
    let run = |path: &str, count: usize| {
        let r = rig(ObjectBinding::Implicit);
        let d = bundle(vec![json!({ "object": path, "members": { "k": records(count) } })], &[]);
        let out = seed::plan(&WriteRules::from_state(&r.st), &[d.path().to_path_buf()])
            .map_err(|e| e.to_string())
            .and_then(|p| apply(&r, &p));
        (out, r.store.get_attrs(path).unwrap_or_default().contains_key("k"))
    };
    let (ok, stored) = run("pcap/under", UNDER);
    assert!(ok.is_ok() && stored, "control: a seed under the cap applies: {ok:?}");
    let (out, stored) = run("pcap/over", OVER);
    let e = out.expect_err("a seed over the cap refuses");
    assert!(e.contains("pcap/over"), "the refusal names the entry: {e}");
    assert!(e.contains("25165824") || e.contains("24 MiB"), "the refusal names the limit: {e}");
    assert!(!stored, "a refused seed stored something");
}

#[test]
fn seed_apply_hash_integrity_and_tamper_cases() {
    crate::tests::test_support::run_cases!(
        the_spy_sees_the_executor_calls_it_is_built_to_see,
        the_bytes_deployed_and_written_are_the_bytes_the_plan_hashed,
        a_module_changed_after_the_plan_is_refused_and_never_compiled,
        an_optional_entry_changed_after_the_plan_warns_and_the_rest_apply,
        a_text_file_changed_after_the_plan_writes_nothing_of_its_object,
        a_reboot_redeploys_an_anonymous_owned_verb_with_the_new_bytes,
    );
}

#[test]
fn seed_apply_ownership_and_native_shadow_cases() {
    crate::tests::test_support::run_cases!(
        a_route_another_principal_owns_is_refused_before_anything_is_compiled,
        a_route_recorded_as_deployed_by_another_principal_is_refused_even_with_an_anonymous_policy_owner,
        a_verb_entry_at_a_natives_key_or_under_a_shadow_denying_one_is_refused_and_one_under_an_allowing_one_is_not,
        a_required_verb_entry_at_a_natives_key_refuses_the_apply,
        an_owner_who_takes_the_route_between_prepare_and_commit_is_refused_by_the_recheck_under_the_lock,
        a_required_refusal_stops_the_apply_and_keeps_the_earlier_entries,
        an_object_another_principal_owns_keeps_its_members_when_its_acl_refuses_anonymous,
    );
}

#[test]
fn seed_apply_coupled_anchors_and_locking_cases() {
    crate::tests::test_support::run_cases!(
        a_coupled_anchor_another_principal_owns_refuses_the_verb,
        a_coupled_verb_that_fails_to_prepare_leaves_no_anchor_behind,
        a_coupled_verb_compiles_outside_every_section_and_commits_inside_the_one_holding_its_anchor,
        an_uncoupled_verb_still_commits_inside_a_section_and_compiles_outside,
    );
}

/// Gives the executor the creation list read from `value`.
fn allow(exec: &mut WasmtimeExecutor, value: &str) {
    exec.set_creation_allow(crate::policy::allow_list_or_nobody("RESTACT_CREATION_ALLOW", Some(value.as_ref())));
}

/// Seeds are the operator's own writes: `RESTACT_CREATION_ALLOW` is not asked about them, nor about the objects
/// made for seeded verbs.
#[test]
fn seeds_load_under_a_creation_list_naming_nobody_on_them() {
    let r = rig_with(ObjectBinding::Strict, |e| allow(e, "sub:somebody"));
    let attrs = std::collections::BTreeMap::from([("k".to_string(), Value::from("v"))]);
    r.st.exec
        .object_put("free/x", &crate::wasm_exec::registrant_principal("bob"), attrs, None)
        .expect_err("control: the list is in force");
    let d = bundle(
        vec![verb("seeded/things:run", "v.wasm", false), json!({ "object": "seeded/o", "members": { "k": 1 } })],
        &[("v.wasm", &wat_unique(960))],
    );
    apply(&r, &plan_for(&r, &d)).expect("the bundle applies");
    assert!(registered(&r, "seeded/things:run"));
    assert!(r.st.exec.object_owner("seeded/things").unwrap().is_some(), "the verb's object was made");
    assert!(r.st.exec.object_owner("seeded/o").unwrap().is_some(), "the seeded object was made");
}

#[test]
fn seed_apply_logging_targets_and_plan_limits() {
    crate::tests::test_support::run_cases!(
        a_prepare_failure_logs_on_the_guest_target_and_every_other_failure_on_the_boot_target,
        a_required_prepare_failure_refuses_and_still_logs_on_the_guest_target,
        an_absent_script_tier_is_a_boot_target_skip_for_an_optional_entry_and_a_refusal_for_a_required_one,
        the_plans_text_size_check_counts_member_names_and_the_owner_stamp,
        the_plans_running_text_total_ends_the_read_before_a_later_missing_file,
        the_plans_member_count_check_counts_the_owner_stamp,
    );
}

// ------------------------------------------------------------------------------------------ list order

const ORDER_CHILD: &str = "RESTACT_TEST_SEED_ORDER_CHILD";
const ORDER_DONE: &str = "seed-order-child-done";

/// An object entry; `policy` is its `$policy`, if any.
fn object_entry(path: &str, policy: Option<Value>) -> Value {
    let mut members = json!({ "v": 1 });
    if let Some(p) = policy {
        members["$policy"] = p;
    }
    json!({ "object": path, "members": members })
}

/// A `$policy` that covers the objects below it.
fn covering() -> Option<Value> {
    Some(json!({ "read": ["sub:alice"], "inherit": true }))
}

fn order_warning(object: &str, container: &str) -> String {
    format!(
        "warning: seed: '{object}' is listed before '{container}', whose $policy covers it; during a reset the object can \
         be visible without that policy until the container is written; list the container first"
    )
}

fn order_lines(layer: &CaptureLayer) -> Vec<String> {
    lines(layer, TARGET_BOOT).into_iter().filter(|l| l.contains("is listed before")).collect()
}

fn warned(r: &Rig, dirs: &[&tempfile::TempDir], inherits: bool) -> Vec<String> {
    let roots: Vec<_> = dirs.iter().map(|d| d.path().to_path_buf()).collect();
    // The rules that admit the mark; the warning's own switch is `inherits`.
    let mut rules = WriteRules::from_state(&r.st);
    rules.folder_rules = true;
    let plan = seed::plan(&rules, &roots).expect("the bundles plan");
    let (layer, _guard) = capture();
    seed::warn_order(&plan, inherits);
    order_lines(&layer)
}

#[test]
fn an_object_listed_before_its_container_is_warned_about_with_both_paths() {
    let r = rig(ObjectBinding::Implicit);
    let wrong =
        bundle(vec![object_entry("box/a", None), object_entry("box/in/b", None), object_entry("box", covering())], &[]);
    assert_eq!(warned(&r, &[&wrong], true), [order_warning("box/a", "box"), order_warning("box/in/b", "box")]);

    // The list order runs through all directories.
    let child = bundle(vec![object_entry("box/a", None)], &[]);
    let container = bundle(vec![object_entry("box", covering())], &[]);
    assert_eq!(warned(&r, &[&child, &container], true), [order_warning("box/a", "box")]);

    // A nearer `$policy` that covers nothing is passed, as the walk passes it.
    let past = bundle(
        vec![
            object_entry("box/in", Some(json!({ "read": ["public"] }))),
            object_entry("box/in/a", None),
            object_entry("box", covering()),
        ],
        &[],
    );
    assert_eq!(warned(&r, &[&past], true), [order_warning("box/in/a", "box")]);
}

#[test]
fn an_order_that_leaves_no_object_uncovered_is_not_warned_about() {
    let r = rig(ObjectBinding::Implicit);
    let skipped = |path: &str, policy: Option<Value>| {
        let mut e = object_entry(path, policy);
        e["text"] = json!({ "b": "absent.txt" });
        e["optional"] = json!(true);
        e
    };
    let own = Some(json!({ "read": ["public"] }));
    for (what, entries, inherits) in [
        ("the container first", vec![object_entry("box", covering()), object_entry("box/a", None)], true),
        ("its own $policy", vec![object_entry("box/a", own.clone()), object_entry("box", covering())], true),
        ("a $policy that covers nothing", vec![object_entry("box/a", None), object_entry("box", own)], true),
        ("inheritance off", vec![object_entry("box/a", None), object_entry("box", covering())], false),
        ("a skipped container", vec![object_entry("box/a", None), skipped("box", covering())], true),
        ("a skipped object", vec![skipped("box/a", None), object_entry("box", covering())], true),
        (
            "a nearer container first",
            vec![object_entry("box/in", covering()), object_entry("box/in/a", None), object_entry("box", covering())],
            true,
        ),
    ] {
        assert_eq!(warned(&r, &[&bundle(entries, &[])], inherits), [""; 0], "{what}");
    }
}

#[test]
fn a_warned_order_is_applied_as_listed() {
    let r = inheriting_rig(false);
    let wrong = bundle(vec![object_entry("box/a", None), object_entry("box", covering())], &[]);
    let plan = plan_for(&r, &wrong);
    seed::warn_order(&plan, true);
    apply(&r, &plan).expect("the bundle applies");
    let child = r.store.get_attrs("box/a").expect("the object");
    assert_eq!(child.get("v"), Some(&json!(1)));
    assert!(!child.contains_key("$policy"), "nothing is added to the object");
    assert!(r.store.get_attrs("box").expect("the container").contains_key("$policy"));
}

/// `RESTACT_SEED_DIRS` is read from the process environment, so this runs in a child of the test binary.
#[test]
fn planning_from_the_environment_warns_only_with_inheritance_on() {
    let d = bundle(vec![object_entry("box/a", None), object_entry("box", covering())], &[]);
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "tests::seed_apply_tests::seed_order_child", "--nocapture", "--test-threads=1"])
        .env(ORDER_CHILD, "1")
        .env("RESTACT_SEED_DIRS", d.path())
        .output()
        .expect("run the child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "child: {:?}\n{text}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    assert!(text.contains(ORDER_DONE), "the child ran its body: {text}");
}

#[test]
fn seed_order_child() {
    if std::env::var_os(ORDER_CHILD).is_none() {
        return;
    }
    for inherits in [false, true] {
        let mut r = rig(ObjectBinding::Implicit);
        Arc::get_mut(&mut r.st).expect("sole owner").policy_inheritance = inherits;
        let (layer, _guard) = capture();
        let planned = seed::plan_from_env(&r.st);
        if inherits {
            planned.expect("the bundle plans").expect("a directory is named");
        } else {
            let refused = planned.err().expect("the mark is refused").to_string();
            assert!(refused.contains("RESTACT_POLICY_INHERITANCE"), "{refused}");
        }
        let wanted = if inherits { vec![order_warning("box/a", "box")] } else { Vec::new() };
        assert_eq!(order_lines(&layer), wanted, "inheritance {inherits}");
    }
    println!("{ORDER_DONE}");
}

// ------------------------------------------------------------------------------------------ the advised order

/// A rig as a host with `RESTACT_POLICY_INHERITANCE=1`, and with `governed` also `RESTACT_GOVERNED_CREATION=1`.
fn inheriting_rig(governed: bool) -> Rig {
    let mut r = rig_with(ObjectBinding::Implicit, |e| {
        e.set_policy_inheritance(true);
        e.set_governed_creation(governed);
    });
    Arc::get_mut(&mut r.st).expect("sole owner").policy_inheritance = true;
    r
}

/// A container whose inherited `write` list is `write`, then an object below it.
fn container_first(write: &str) -> tempfile::TempDir {
    let policy = json!({ "read": ["public"], "write": [write], "inherit": true });
    bundle(vec![object_entry("box", Some(policy)), object_entry("box/a", None)], &[])
}

#[test]
fn a_container_listed_first_admits_the_objects_below_it_only_where_the_seed_may_write() {
    for governed in [false, true] {
        let r = inheriting_rig(governed);
        apply(&r, &plan_for(&r, &container_first("owner"))).expect("both are written");
        let child = r.store.get_attrs("box/a").expect("the object");
        assert_eq!(child.get("v"), Some(&json!(1)), "governed {governed}");

        let r = inheriting_rig(governed);
        let refused = apply(&r, &plan_for(&r, &container_first("role:x"))).expect_err("the object is refused");
        assert!(refused.contains("may not create objects under governed prefix"), "governed {governed}: {refused}");
        assert!(r.store.get_attrs("box/a").expect("read").is_empty(), "governed {governed}");
        assert!(!r.store.get_attrs("box").expect("read").is_empty(), "the container was written");
    }
    // With inheritance off the mark is refused, so nothing is planned.
    let r = rig(ObjectBinding::Implicit);
    let d = container_first("role:x");
    let refused = seed::plan(&WriteRules::from_state(&r.st), &[d.path().to_path_buf()]).err();
    let refused = refused.expect("the mark is refused").to_string();
    assert!(refused.contains("RESTACT_POLICY_INHERITANCE"), "{refused}");
}
