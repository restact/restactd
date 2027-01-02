//! The entry kind each dispatch site hands the executor (ADR-0161 D8, D12): a `:verb` route request is
//! a route entry, and an accessor a data-plane request dispatched to is an accessor entry whose request
//! holds none of the request's header fields. A recording executor sees what `invoke_http` receives, so
//! reverting a dispatch site to the route entry fails here and not only in the black-box suites.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use super::{DeployError, DeployInfo, DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};
use crate::executors::{ExactRegistration, Executor, ObjectRepr, ReownVerbOutcome};
use crate::http_verb::frame::EntryKind;
use crate::http_verb::{HttpDecl, HttpVerbsConfig, Redirects};
use crate::policy::Policy;
use crate::registry::DeployedVerb;
use crate::store::MemStore;
use crate::tests::grants_tests::{token, uniq, SECRET};

struct Seen {
    route: String,
    kind: EntryKind,
    fields: usize,
    ctx_header: Option<String>,
}

struct RecordExec {
    inner: WasmtimeExecutor,
    seen: Mutex<Vec<Seen>>,
    /// Every run's route, whether it came as an HTTP verb, and its request context's `operator_unchosen`.
    marks: Mutex<Vec<(String, bool, bool)>>,
}

impl RecordExec {
    fn note_mark(&self, route: &str, http: bool) {
        let marked = crate::request::current().is_some_and(|c| c.operator_unchosen);
        self.marks.lock().unwrap().push((route.to_string(), http, marked));
    }
}

impl Executor for RecordExec {
    fn identity_disclosed(&self) -> bool {
        self.inner.identity_disclosed()
    }
    fn lookup_note(&self) -> u64 {
        self.inner.lookup_note()
    }
    fn miss_refusal(&self, note: u64) -> Option<InvokeError> {
        self.inner.miss_refusal(note)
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
        self.inner.prepare_deploy(route, bytes, want_wasm, opts)
    }
    fn commit_deploy(
        &self,
        route: &str,
        bytes: &[u8],
        prepared: crate::wasm_exec::PreparedDeploy,
        opts: DeployOptions,
    ) -> Result<DeployInfo, DeployError> {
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
        self.note_mark(route, false);
        self.inner.invoke(route, required, principal, input)
    }
    fn invoke_http(
        &self,
        route: &str,
        _required: Option<VerbKind>,
        _principal: &crate::auth::Principal,
        _input: Vec<u8>,
        entry: crate::http_verb::frame::HttpEntry,
    ) -> Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        self.note_mark(route, true);
        let ctx_header = crate::request::current().and_then(|c| c.header("x-github-event").map(str::to_string));
        self.seen.lock().unwrap().push(Seen {
            route: route.to_string(),
            kind: entry.kind(),
            fields: entry.fields().len(),
            ctx_header,
        });
        Err(InvokeError::Internal("recorded".into()))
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
    fn verb_policy(&self, route: &str) -> Option<crate::policy::Policy> {
        self.inner.verb_policy(route)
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
    fn trusted_authors(&self) -> Option<&crate::policy::TrustedAuthors> {
        self.inner.trusted_authors()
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
        self.inner.verb_props(route)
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
    fn object_put(
        &self,
        p: &str,
        who: &crate::auth::Principal,
        incoming: crate::store::Attrs,
        pre: Option<crate::Preconditions>,
    ) -> Result<bool, InvokeError> {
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
    fn object_verb_write_allowed_checked(&self, p: &str, who: &crate::auth::Principal) -> Result<bool, InvokeError> {
        self.inner.object_verb_write_allowed_checked(p, who)
    }
    fn readers_can_read(&self, p: &str, who: &crate::auth::Principal) -> crate::policy::Decision {
        self.inner.readers_can_read(p, who)
    }
    fn object_get_repr(&self, p: &str, who: &crate::auth::Principal, pre: Option<&crate::Preconditions>) -> ObjectRepr {
        self.inner.object_get_repr(p, who, pre)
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
        principal: &crate::Principal,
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
        self.inner.object_delete(p, who, crate::wasm_exec::CascadeMode::of_coupled(cascade), pre)
    }
    fn quota_exceeded(&self, tenant: &str) -> Option<crate::quota::QuotaHit> {
        self.inner.quota_exceeded(tenant)
    }
    fn quota_debit(&self, tenant: &str, fuel: u64) {
        self.inner.quota_debit(tenant, fuel)
    }
    fn secrets(&self) -> &crate::wasm_exec::ExecCtx {
        self.inner.secrets()
    }
}

fn plant(exec: &WasmtimeExecutor, object: &str, verb: &str, kind: VerbKind) {
    plant_requiring(exec, object, verb, kind, Vec::new());
}

fn plant_requiring(exec: &WasmtimeExecutor, object: &str, verb: &str, kind: VerbKind, requires: Vec<String>) {
    exec.ctx.registry.insert(object, verb, deployed(kind, requires));
}

fn deployed(kind: VerbKind, requires: Vec<String>) -> DeployedVerb {
    DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        sha256: "entry-kind-test".to_string(),
        kind,
        limits: Limits::default(),
        imports: Vec::new(),
        allowed_calls: Default::default(),
        action_calls: Default::default(),
        policy: Policy::default_for("alice"),
        granted_compose: false,
        granted_data: false,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires,
        http: Some(HttpDecl {
            request_query: Vec::new(),
            request_query_any: false,
            request_headers: vec!["x-github-event".to_string()],
            produces: Vec::new(),
            redirects: Redirects::None,
            verify: None,
        }),
        schemas: Default::default(),
        data_properties: vec![],
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    }
}

async fn send(st: &Arc<crate::app_state::AppState>, method: &str, uri: &str) {
    send_with(st, method, uri, &[]).await;
}

async fn send_with(st: &Arc<crate::app_state::AppState>, method: &str, uri: &str, headers: &[(&str, &str)]) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header("x-github-event", "push");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let req = req.body(Body::from("{}")).unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    // The recording executor answers every run with an error; only what it saw matters.
    assert_ne!(resp.status(), StatusCode::OK);
}

fn rig() -> (Arc<crate::app_state::AppState>, Arc<RecordExec>, String) {
    let inner = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let u = uniq("t15k");
    let object = format!("{u}/m");
    plant(&inner, &object, "update", VerbKind::Action);
    plant(&inner, &object, "probe", VerbKind::Action);
    plant(&inner, &object, "get", VerbKind::Function);
    let exec = Arc::new(RecordExec { inner, seen: Mutex::default(), marks: Mutex::default() });
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-github-event"], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    (st, exec, object)
}

/// An HTTP accessor reached by `PUT /act/<obj>` gets an accessor entry whose request context holds none of
/// the request's header fields, even though the request carried a declared one.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_accessor_is_dispatched_with_an_accessor_entry_and_none_of_the_headers() {
    let (st, exec, object) = rig();
    send(&st, "PUT", &format!("/act/{object}")).await;
    let seen = exec.seen.lock().unwrap();
    let s = seen.iter().find(|s| s.route.ends_with(":update")).unwrap_or_else(|| {
        panic!("the accessor was not dispatched: {:?}", seen.iter().map(|s| &s.route).collect::<Vec<_>>())
    });
    assert_eq!(s.kind, EntryKind::Accessor);
    assert_eq!(s.fields, 0);
    assert_eq!(s.ctx_header, None, "the accessor's request context holds no x-github-event");
}

/// Control: the `:verb` route entry for the same verb family is a route entry and its request context does
/// hold the field, so the accessor cell above shows absence by kind and not a blanket drop.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_route_request_is_a_route_entry_carrying_its_headers() {
    let (st, exec, object) = rig();
    send(&st, "POST", &format!("/act/{object}:probe")).await;
    let seen = exec.seen.lock().unwrap();
    let s = seen.iter().find(|s| s.route.ends_with(":probe")).expect("the verb was dispatched");
    assert_eq!(s.kind, EntryKind::Route);
    assert_eq!(s.ctx_header.as_deref(), Some("push"));
}

/// The GET accessor site: a `:get` function serving `GET /act/<obj>` is also an accessor entry with none
/// of the request's header fields.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_get_accessor_is_dispatched_with_an_accessor_entry_and_none_of_the_headers() {
    let (st, exec, object) = rig();
    send(&st, "GET", &format!("/act/{object}")).await;
    let seen = exec.seen.lock().unwrap();
    let s = seen.iter().find(|s| s.route.ends_with(":get")).unwrap_or_else(|| {
        panic!("the accessor was not dispatched: {:?}", seen.iter().map(|s| &s.route).collect::<Vec<_>>())
    });
    assert_eq!(s.kind, EntryKind::Accessor);
    assert_eq!(s.fields, 0);
    assert_eq!(s.ctx_header, None, "the GET accessor's request context holds no x-github-event");
}

/// An operator's write to an accessor they own and wrote passes the edge's question, so the edge hands the executor
/// the mark that has the frame ask again, for an action and an HTTP verb, keyed or not. `run-accessor`, and a caller
/// who is no operator, send none.
#[tokio::test(flavor = "multi_thread")]
async fn an_operators_write_reaches_the_executor_marked_until_a_choice_is_made() {
    let (st, exec, object) = rig();
    let own = |http| DeployedVerb {
        code_writer: crate::registry::CodeWriter::OwnerFull,
        http,
        ..deployed(VerbKind::Action, Vec::new())
    };
    let http = deployed(VerbKind::Action, Vec::new()).http;
    let (plain, shaped) = (format!("{object}/plain"), format!("{object}/shaped"));
    exec.inner.ctx.registry.insert(&plain, "update", own(None));
    exec.inner.ctx.registry.insert(&shaped, "update", own(http));
    const CHOICE: (&str, &str) = ("x-restact-operator-exempt", "run-accessor");
    const KEY: (&str, &str) = ("idempotency-key", "k1");
    const KEY2: (&str, &str) = ("idempotency-key", "k2");

    let mut want = Vec::new();
    for (o, is_http) in [(&plain, false), (&shaped, true)] {
        send(&st, "PUT", &format!("/act/{o}")).await;
        want.push((format!("{o}:update"), is_http, false));
    }
    let st = crate::tests::http_tests::with_reown_policy(st, &["sub:alice"]);
    for (o, is_http) in [(&plain, false), (&shaped, true)] {
        for (headers, marked) in
            [(&[][..], true), (&[KEY][..], true), (&[CHOICE][..], false), (&[CHOICE, KEY2][..], false)]
        {
            send_with(&st, "PUT", &format!("/act/{o}"), headers).await;
            want.push((format!("{o}:update"), is_http, marked));
        }
    }
    assert_eq!(*exec.marks.lock().unwrap(), want);
}

/// A verb the server holds (it requires a feature the host no longer advertises) answers 501 at the run, with or
/// without an added query parameter, so the parameter check defers to it. The control, with the token advertised,
/// shows the parameter is otherwise refused.
/// Kills: a query refusal that answers 400 for a held verb.
#[test]
fn a_held_verb_is_not_refused_a_query_parameter() {
    use crate::auth::Principal;
    use crate::http_verb::webhook::account::CostAccount;
    use crate::query_params::ParsedQuery;
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let object = format!("{}/m", uniq("t2cs2"));
    plant_requiring(&exec, &object, "act", VerbKind::Action, vec!["verb-http-query".to_string()]);
    let route = format!("{object}:act");
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    let account = CostAccount::principal(alice.label());
    let q = ParsedQuery::parse("zz=1");
    exec.set_advertised_features(Arc::new(std::collections::BTreeSet::from(["verb-http-query".to_string()])));
    assert!(
        exec.query_refusal(&route, VerbKind::Action, &alice, &account, &q).is_some(),
        "control: refused when advertised"
    );
    exec.set_advertised_features(Arc::new(std::collections::BTreeSet::new()));
    assert!(
        exec.query_refusal(&route, VerbKind::Action, &alice, &account, &q).is_none(),
        "a held verb is left to the 501"
    );
}
