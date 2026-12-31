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

/// The two keys a worker is handed go, also after a call that used the context; the store stands for the rest, which is
/// not freed.
#[test]
fn a_worker_about_to_end_wipes_its_keys_and_frees_nothing_else() {
    let mut exec = WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).unwrap();
    exec.ctx.identity = Arc::new(crate::identity::IdentityConfig {
        key: Some(zeroize::Zeroizing::new([7; 32])),
        disclose_real: false,
        claims: Vec::new(),
    });
    exec.deploy("exit/a:run", &crate::tests::compile_deploy_tests::wat_unique(2857), options()).expect("deploy");
    exec.invoke("exit/a:run", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).expect("the verb runs");
    let boot_key = restact_cwasm::CacheKey::from_bytes(&[9; 32]).unwrap();
    exec.set_artifact_channel(boot_key, Arc::new(|_, _| Err(crate::frames::FrameError::Malformed("not asked"))));

    let identity = Arc::downgrade(&exec.ctx.identity);
    let artifact = Arc::downgrade(exec.ctx.artifact.as_ref().unwrap());
    let (registry, store) = (Arc::downgrade(&exec.ctx.registry), Arc::downgrade(&exec.store));
    exec.leave_to_process_exit();

    // Both keys are wiped when their holder is dropped, so nothing may still hold one.
    assert!(identity.upgrade().is_none(), "the identity key is still held");
    assert!(artifact.upgrade().is_none(), "the per-boot artifact key is still held");
    assert!(registry.upgrade().is_some() && store.upgrade().is_some(), "the teardown ran");
}
