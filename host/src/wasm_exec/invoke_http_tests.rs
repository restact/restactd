//! `Executor::invoke_http`: the root HTTP frame carrier (ADR-0161 D8). It is `invoke` plus an
//! explicit entry and the outcome, never a second path. The entry's method is the root frame's
//! request for every verb kind; every other frame, a lifecycle hook fired inside the call
//! included, sees the synthetic request. The cost account parameterizes the one tenant quota
//! check and debit.
//!
//! The guests that read the request import are installed straight into the registry and the
//! pre-instantiation cache: deploy refuses that import until the handler feature is on (ADR-0161 D6), and the carrier
//! is what is under test here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::executors::Executor;
use crate::http_verb::frame::HttpOutcome;
use crate::http_verb::frame_tests::entry;
use crate::policy::Policy;
use crate::store::MemStore;

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn exec_with(quotas: Option<(Option<u64>, Option<u64>)>) -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let mut e = WasmtimeExecutor::new(store).expect("executor");
    if let Some((fuel, calls)) = quotas {
        e.set_quotas(fuel, calls);
    }
    e
}

/// A guest whose `invoke` runs `body` and returns the bytes at `[64]` (ptr) and `[68]` (len).
/// With `http`, it imports `request.method` and `object.set-at`; the memory holds the paths the
/// bodies below use. Without it the component imports nothing, so a real deploy accepts it.
pub(crate) fn guest(http: bool, body: &str) -> Vec<u8> {
    let (imports, lowers, core_imports, inst) = if http {
        (
            r#"(import "rest-act:plugin/request@0.1.0" (instance $req (export "method" (func (result string)))))
  (import "rest-act:plugin/object@0.1.0" (instance $obj
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    (type $pv0 (variant (case "text" string) (case "json" string)))
    (export "property-value" (type $pv (eq $pv0)))
    (export "set-at" (func (param "path" string) (param "name" string) (param "value" $pv) (result (result (error $e)))))))"#,
            r#"(alias export $req "method" (func $method))
  (alias export $obj "set-at" (func $setat))
  (core func $method_l (canon lower (func $method) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core func $setat_l (canon lower (func $setat) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $r (export "method" (func $method_l)))
  (core instance $o (export "set-at" (func $setat_l)))"#,
            r#"(import "r" "method" (func $method (param i32)))
    (import "o" "set-at" (func $setat (param i32 i32 i32 i32 i32 i32 i32 i32)))"#,
            r#"(with "r" (instance $r)) (with "o" (instance $o))"#,
        )
    } else {
        ("", "", "", "")
    };
    let src = format!(
        r#"(component
  {imports}
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $mi (instantiate $mem))
  {lowers}
  (core module $m
    (import "m" "memory" (memory 1))
    {core_imports}
    (data (i32.const 128) "hk/probe")
    (data (i32.const 144) "m")
    (data (i32.const 148) "hk/obj")
    (data (i32.const 160) "x")
    (data (i32.const 164) "1")
    (data (i32.const 176) "plain-bytes")
    (func (export "invoke") (param i32 i32) (result i32)
      {body}
      (i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.load (i32.const 64)))
      (i32.store (i32.const 8) (i32.load (i32.const 68)))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) {inst}))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// Returns the constant `plain-bytes`.
pub(crate) const PLAIN: &str = "(i32.store (i32.const 64) (i32.const 176)) (i32.store (i32.const 68) (i32.const 11))";
/// Returns the request method it sees.
const ECHO_METHOD: &str = "(call $method (i32.const 64))";
/// Echoes the method, then writes `x` on `hk/obj`, which fires that object's `onChange` hook.
pub(crate) const ECHO_THEN_WRITE: &str = "(call $method (i32.const 64))
      (call $setat (i32.const 148) (i32.const 6) (i32.const 160) (i32.const 1) (i32.const 0) (i32.const 164) (i32.const 1) (i32.const 96))";
/// The hook: records the method it sees as `m` on `hk/probe`.
pub(crate) const HOOK_RECORDS_METHOD: &str = "(call $method (i32.const 64))
      (call $setat (i32.const 128) (i32.const 8) (i32.const 144) (i32.const 1) (i32.const 0) (i32.load (i32.const 64)) (i32.load (i32.const 68)) (i32.const 96))";

/// Register `bytes` as the verb `object:verb`, owned by alice, with the data capability.
fn install(exec: &WasmtimeExecutor, object: &str, verb: &str, kind: VerbKind, bytes: &[u8]) {
    install_as(exec, object, verb, kind, bytes, "alice")
}

/// [`install`] with `owner` as the verb's owner (a lifecycle hook's registrant).
pub(crate) fn install_as(exec: &WasmtimeExecutor, object: &str, verb: &str, kind: VerbKind, bytes: &[u8], owner: &str) {
    let (component, _census) =
        crate::compile_cache::load_component(None, &exec.ctx.engine, bytes).expect("fixture compiles");
    let ip = exec.ctx.linker.instantiate_pre(&component).expect("the host defines every import the fixture uses");
    let pre: VerbPre = Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("world"));
    let sha = format!("invoke-http-test:{object}:{verb}");
    exec.ctx.pre_cache.lock_safe().insert(&sha, pre, 0, &super::pre_cache::Key::Host);
    exec.ctx.registry.insert(
        object,
        verb,
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            sha256: sha,
            kind,
            limits: Limits::default(),
            imports: vec!["rest-act:plugin/request@0.1.0".to_string(), "rest-act:plugin/object@0.1.0".to_string()],
            allowed_calls: Default::default(),
            action_calls: Default::default(),
            policy: Policy::owner_only(owner),
            granted_compose: false,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            http: None,
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        },
    );
}

pub(crate) fn seed(exec: &WasmtimeExecutor, path: &str) {
    exec.object_put(path, &who("alice"), crate::store::Attrs::new(), None)
        .unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
}

fn stored_m(exec: &WasmtimeExecutor) -> Option<String> {
    exec.ctx.store.get_attrs("hk/probe").unwrap_or_default().get("m").and_then(|v| v.as_str().map(str::to_string))
}

/// A root that writes `hk/obj`, with the `onChange` hook that records its method on `hk/probe`.
fn hook_rig() -> WasmtimeExecutor {
    let e = exec_with(None);
    for p in ["hk/root", "hk/obj", "hk/probe"] {
        seed(&e, p);
    }
    install(&e, "hk/root", "act", VerbKind::Action, &guest(true, ECHO_THEN_WRITE));
    install(&e, "hk/obj", "onChange", VerbKind::Action, &guest(true, HOOK_RECORDS_METHOD));
    e
}

// ---- the fixtures themselves, through the existing `invoke` ----

/// Control for the tests below: the fixtures link, run, fire the hook and report the kind's method
/// through plain `invoke`, so a red `invoke_http` test is the carrier's gap and not a broken guest.
#[test]
fn the_fixtures_run_under_plain_invoke_and_the_hook_fires() {
    let e = hook_rig();
    let out = e.invoke("hk/root:act", None, &who("alice"), Vec::new()).expect("root runs");
    assert_eq!(out, b"POST", "an action root sees its kind's method");
    assert_eq!(stored_m(&e).as_deref(), Some("POST"), "the root's write fired the hook, which recorded a method");
}

// ---- the carrier ----

fn http(
    exec: &WasmtimeExecutor,
    route: &str,
    required: Option<VerbKind>,
    who_: &str,
    e: crate::http_verb::frame::HttpEntry,
) -> Result<HttpOutcome, InvokeError> {
    exec.invoke_http(route, required, &who(who_), Vec::new(), e)
}

/// A plain verb answers `200` and the same bytes as `invoke`, with no header fields and no
/// content type of its own. Deploys through the real path (it imports nothing).
#[test]
fn a_plain_verb_answers_200_and_the_bytes_invoke_returns() {
    let e = exec_with(None);
    let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
    e.deploy("ih/plain:run", &guest(false, PLAIN), opts).expect("deploys");
    let via_invoke = e.invoke("ih/plain:run", None, &who("alice"), Vec::new()).expect("invoke");
    assert_eq!(via_invoke, b"plain-bytes", "control: the fixture answers its bytes");
    let o = http(&e, "ih/plain:run", None, "alice", entry("POST")).expect("invoke_http");
    assert_eq!(o.status, 200);
    assert_eq!(o.body, via_invoke);
    assert!(o.headers.is_empty(), "a non-HTTP verb sets no header field: {:?}", o.headers);
    assert_eq!(o.content_type, None);
}

/// The same on the process-isolation backend. Only the cost account reaches the parent's quota
/// (as its key); the entry's method does not cross, so the worker's root sees its kind's method.
/// Negative controls: a missing worker binary fails `invoke_http` exactly as `invoke` (so the call
/// runs in the worker, not the parent), and the debit lands on the account, not the caller.
#[test]
fn a_plain_verb_answers_200_and_the_bytes_under_process_isolation() {
    use crate::process_exec::ProcessExecutor;
    let dir = tempfile::tempdir().expect("tempdir");
    // The worker reads the same directory, so the parent's registry must persist to it.
    let store: Arc<dyn crate::store::Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
    let mut inner = WasmtimeExecutor::new(store).expect("executor");
    inner.set_quotas(None, Some(1));
    let quotas = inner.ctx.quotas.clone();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
    pe.set_confinement(None);
    crate::store::FsStore::open(crate::store::fs_store_root(dir.path()))
        .expect("worker store")
        .page_token_key(&[7u8; 32])
        .expect("page-token key");
    let host_bin = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    pe.with_test_compile_child();
    pe.set_exe(host_bin);
    let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
    Executor::deploy(&pe, "ih/plainp:run", &guest(false, PLAIN), opts).expect("deploys");
    let via_invoke = Executor::invoke(&pe, "ih/plainp:run", None, &who("alice"), Vec::new()).expect("invoke");
    assert_eq!(via_invoke, b"plain-bytes", "control");
    assert!(quotas.exceeded("alice").is_some(), "control: plain invoke debited the caller's label");
    assert!(quotas.exceeded("acct-x").is_none(), "control: the account is untouched so far");

    // A caller no earlier call debited, so a debit to the caller's own label would show.
    let o = pe
        .invoke_http(
            "ih/plainp:run",
            None,
            &who("erin"),
            Vec::new(),
            entry("POST").with_account(crate::http_verb::webhook::account::CostAccount::principal("acct-x")),
        )
        .expect("invoke_http");
    assert_eq!((o.status, o.body.as_slice()), (200, &b"plain-bytes"[..]));
    assert!(quotas.exceeded("acct-x").is_some(), "the debit landed on the entry's account");
    assert!(quotas.exceeded("erin").is_none(), "the caller's own label is not debited at all");

    // A worker that cannot start: both calls must fail the same way, so neither ran in the parent.
    // Distinct callers, because the one-call cap debits each label after the worker attempt, failed or not.
    pe.set_exe(std::path::PathBuf::from("/nonexistent/restactd-worker"));
    let broken =
        Executor::invoke(&pe, "ih/plainp:run", None, &who("carol"), Vec::new()).expect_err("control: no worker");
    let got = pe.invoke_http("ih/plainp:run", None, &who("dave"), Vec::new(), entry("POST")).expect_err("no worker");
    assert_eq!(format!("{got:?}"), format!("{broken:?}"));
}

/// Same refusals as `invoke`, in the same order: it is `invoke_core` plus the entry, not a parallel path.
#[test]
fn invoke_http_refuses_what_invoke_refuses() {
    let e = exec_with(None);
    seed(&e, "ih/r");
    install(&e, "ih/r", "get", VerbKind::Function, &guest(true, ECHO_METHOD));
    let wrong_kind =
        e.invoke("ih/r:get", Some(VerbKind::Action), &who("alice"), Vec::new()).expect_err("control: kind mismatch");
    let got = http(&e, "ih/r:get", Some(VerbKind::Action), "alice", entry("POST")).expect_err("kind mismatch");
    assert_eq!(format!("{got:?}"), format!("{wrong_kind:?}"));
    let absent = e.invoke("ih/none:run", None, &who("alice"), Vec::new()).expect_err("control: no verb");
    let got = http(&e, "ih/none:run", None, "alice", entry("POST")).expect_err("no verb");
    assert_eq!(format!("{got:?}"), format!("{absent:?}"));
    // The execute policy: alice owns the default policy, bob may not run it.
    let denied = e.invoke("ih/r:get", None, &who("bob"), Vec::new()).expect_err("control: bob is denied");
    let got = http(&e, "ih/r:get", None, "bob", entry("GET")).expect_err("bob is denied");
    assert_eq!(format!("{got:?}"), format!("{denied:?}"));
    http(&e, "ih/r:get", None, "alice", entry("GET")).expect("control: the owner runs it");
}

/// The entry's method is the root frame's request for every verb kind, and it wins over a request
/// the thread-local still holds (the edge's). Negative: the thread-local's method is never seen.
#[test]
fn the_root_sees_the_entrys_method_not_the_thread_locals_nor_the_kinds() {
    let e = exec_with(None);
    seed(&e, "ih/m");
    install(&e, "ih/m", "act", VerbKind::Action, &guest(true, ECHO_METHOD));
    install(&e, "ih/m", "fn", VerbKind::Function, &guest(true, ECHO_METHOD));
    for (verb, method) in [("act", "PUT"), ("act", "PATCH"), ("act", "DELETE"), ("fn", "GET"), ("fn", "HEAD")] {
        let ctx = Arc::new(crate::request::RequestContext::new("TRACE", vec![]));
        let o = crate::request::with_request(ctx, || http(&e, &format!("ih/m:{verb}"), None, "alice", entry(method)))
            .expect("runs");
        assert_eq!(String::from_utf8_lossy(&o.body), method, "{verb}: the root sees the entry's method");
    }
    // Control: with no thread-local at all the entry still sets the request.
    let o = http(&e, "ih/m:act", None, "alice", entry("PUT")).expect("runs");
    assert_eq!(o.body, b"PUT");
}

/// A hook fired inside the call sees the synthetic request (`POST`, its kind's method), never the
/// root's entry or the thread-local. Control: the root saw the entry's method in the same call.
#[test]
fn a_hook_fired_inside_the_call_sees_the_synthetic_request() {
    let e = hook_rig();
    let ctx = Arc::new(crate::request::RequestContext::new("DELETE", vec![("x-secret".into(), "v".into())]));
    let o = crate::request::with_request(ctx, || http(&e, "hk/root:act", None, "alice", entry("PUT"))).expect("runs");
    assert_eq!(o.body, b"PUT", "control: the root sees the entry's method");
    assert_eq!(stored_m(&e).as_deref(), Some("POST"), "the hook ran and saw the synthetic request, not PUT or DELETE");
}

/// The cost account is the key the one quota check and debit use. Negative: the caller's own label
/// is not debited, and an account at its cap refuses the next call before it runs.
#[test]
fn the_entrys_cost_account_is_the_one_the_quota_check_and_debit_see() {
    let e = exec_with(Some((None, Some(1))));
    let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
    e.deploy("ih/q:run", &guest(false, PLAIN), opts).expect("deploys");
    assert!(
        e.ctx.quotas.exceeded("acct-x").is_none() && e.ctx.quotas.exceeded("alice").is_none(),
        "control: nothing is debited yet"
    );

    http(
        &e,
        "ih/q:run",
        None,
        "alice",
        entry("POST").with_account(crate::http_verb::webhook::account::CostAccount::principal("acct-x")),
    )
    .expect("the first call runs");
    assert!(e.ctx.quotas.exceeded("acct-x").is_some(), "the debit landed on the entry's account");
    assert!(e.ctx.quotas.exceeded("alice").is_none(), "the caller's own label was not debited");

    match http(
        &e,
        "ih/q:run",
        None,
        "alice",
        entry("POST").with_account(crate::http_verb::webhook::account::CostAccount::principal("acct-x")),
    ) {
        Err(InvokeError::Quota(hit)) => assert!(hit.pre_run, "refused before the verb runs"),
        other => panic!("an account at its cap must refuse the next call: {other:?}"),
    }
    http(
        &e,
        "ih/q:run",
        None,
        "alice",
        entry("POST").with_account(crate::http_verb::webhook::account::CostAccount::principal("acct-y")),
    )
    .expect("control: another account is unaffected");
    e.invoke("ih/q:run", None, &who("alice"), Vec::new())
        .expect("control: plain invoke still bills the caller and alice has room");
}
