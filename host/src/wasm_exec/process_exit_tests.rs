//! What a worker's executor releases when its process is about to end, and what it leaves.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::disallowed_methods)] // test code deploys fixtures directly

use super::*;

fn options() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

fn over(store: Arc<dyn VerbStore>) -> WasmtimeExecutor {
    WasmtimeExecutor::new(store).unwrap()
}

fn fresh_key() -> zeroize::Zeroizing<[u8; 32]> {
    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut key[..]).unwrap();
    key
}

/// The keys a worker is handed are wiped when their holder drops, so nothing may still hold one, also after a call that
/// used the context. The registry stands for what is left to the kernel, and a store decides for itself.
#[test]
fn a_worker_about_to_end_drops_its_keys_and_leaves_what_is_only_memory() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
    for (what, mut exec, store_left) in
        [("files", over(fs), true), ("any other store", over(Arc::new(crate::store::MemStore::new())), false)]
    {
        exec.ctx.identity = Arc::new(crate::identity::IdentityConfig {
            key: Some(fresh_key()),
            disclose_real: false,
            claims: Vec::new(),
        });
        exec.deploy("exit/a:run", &crate::tests::compile_deploy_tests::wat_unique(2857), options()).expect("deploy");
        let boot_key = restact_cwasm::CacheKey::from_bytes(&fresh_key()[..]).unwrap();
        exec.set_artifact_channel(boot_key, Arc::new(|_, _| Err(crate::frames::FrameError::Malformed("not asked"))));
        // The deploy left the component loaded, so the call asks the channel for nothing.
        exec.invoke("exit/a:run", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).expect("the verb runs");

        let identity = Arc::downgrade(&exec.ctx.identity);
        let artifact = Arc::downgrade(exec.ctx.artifact.as_ref().unwrap());
        let coordinator = Arc::downgrade(&exec.ctx.coordinator);
        let (registry, store) = (Arc::downgrade(&exec.ctx.registry), Arc::downgrade(&exec.store));
        exec.leave_to_process_exit();

        assert!(identity.upgrade().is_none(), "{what}: the identity key is still held");
        assert!(artifact.upgrade().is_none(), "{what}: the per-boot artifact key is still held");
        assert!(coordinator.upgrade().is_none(), "{what}: the coordinator is still held");
        assert!(registry.upgrade().is_some(), "{what}: the registry was freed");
        assert_eq!(store.upgrade().is_some(), store_left, "{what}: the store");
    }
}

/// A native handler is an embedder's closure: what it owns (a key, a temporary file) is dropped with the process's last
/// worker step, although the registry itself is left.
#[test]
fn a_worker_about_to_end_drops_what_a_native_handler_owns() {
    let exec = over(Arc::new(crate::store::MemStore::new()));
    let owned = Arc::new(fresh_key());
    let left = Arc::downgrade(&owned);
    let builder = crate::HostBuilder::new().register_native_verb(
        "exit/n:run",
        NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous")),
        Arc::new(move |_: &mut NativeCtx| Ok(vec![owned[0]])),
    );
    builder.apply(&exec);
    exec.invoke("exit/n:run", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).expect("the verb runs");
    drop(builder);
    assert!(left.upgrade().is_some(), "the registry holds the handler until the worker ends");
    let registry = Arc::downgrade(&exec.ctx.registry);
    exec.leave_to_process_exit();
    assert!(left.upgrade().is_none(), "the handler's value is still held");
    assert!(registry.upgrade().is_some(), "the registry was freed");
}

/// A TLS connection to the database wipes its session secrets when it drops, so both holders of the connections must go.
/// The pools are lazy: no server is needed.
#[cfg(feature = "postgres")]
#[test]
fn a_worker_about_to_end_drops_its_database_connections() {
    let pg = crate::pg::test_support::unconnected_worker();
    let held = (Arc::downgrade(&pg.store), Arc::downgrade(&pg.coordinator));
    let mut exec = over(Arc::new(crate::store::MemStore::new()));
    exec.store = pg.store.clone();
    exec.ctx.store = pg.store;
    exec.ctx.coordinator = pg.coordinator;
    exec.leave_to_process_exit();
    assert!(held.0.upgrade().is_none() && held.1.upgrade().is_none(), "the connection pools are still held");
}
