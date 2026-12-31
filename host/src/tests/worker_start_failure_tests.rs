//! A real worker that cannot open the store or build its executor ran no guest code, so it answers with a store
//! fault: the caller gets a retryable `503` and nothing is marked unknown. A broken spawn, or a worker without its
//! write locks, still gives no reply.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::http_verb::webhook::account::CostAccount;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::quota::Quotas;
use crate::store::{FsStore, Store};
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};

const ROUTE: &str = "wsf:run";
const VERB: &str = "function invoke(i){ return 'ran'; }";

struct Rig {
    pe: ProcessExecutor,
    quotas: Arc<Quotas>,
    dir: tempfile::TempDir,
}

/// The built worker behind a shell script, so a case can prove one was spawned or alter what it inherits.
/// `prefix` goes between `exec` and the binary.
fn wrapper(dir: &Path, prefix: &str) -> PathBuf {
    let real = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    let p = dir.join("worker.sh");
    let text = format!(
        "#!/bin/sh\necho x >> '{}'\nexec {prefix} '{}' \"$@\"\n",
        dir.join("spawns.log").display(),
        real.display()
    );
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

impl Rig {
    fn open() -> Option<Rig> {
        let runner = crate::tests::webhook_verify_tests::runner()?;
        let js = std::fs::read(runner).expect("js runner");
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        let mut inner = WasmtimeExecutor::new(store.clone()).unwrap();
        inner.set_quotas(Some(u64::MAX / 2), None);
        let quotas = inner.ctx().quotas().clone();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        store.page_token_key(&[7u8; 32]).unwrap();
        pe.with_test_compile_child();
        pe.set_exe(wrapper(dir.path(), ""));
        pe.register_script_runtime("text/javascript", &js).expect("register js runner");
        let opts = DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
            allowed_calls: HashSet::new(),
            source_media_type: "text/javascript".to_string(),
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
        };
        pe.deploy_source(ROUTE, VERB.as_bytes(), opts).expect("deploy");
        Some(Rig { pe, quotas, dir })
    }

    /// The call's result and whether the parent marked its outcome unknown.
    fn call(&self) -> (Result<Vec<u8>, InvokeError>, bool) {
        let (result, marks) = crate::worker::run_with_request_marks(Default::default(), || {
            self.pe.invoke(ROUTE, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
        });
        (result, marks.unknown_outcome)
    }

    fn fuel(&self) -> u64 {
        self.quotas.account_usage(&CostAccount::principal(Principal::anonymous().label())).0
    }

    fn spawns(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("spawns.log")).map(|s| s.lines().count()).unwrap_or(0)
    }
}

/// The answer of a worker that ran nothing: the one a fenced verb gets in process, with nothing unknown or charged.
fn assert_store_fault(rig: &Rig, result: Result<Vec<u8>, InvokeError>, unknown: bool) {
    let err = result.expect_err("a worker without its store runs nothing");
    let retry = match &err {
        InvokeError::Busy { retry_after_secs, .. } => Some(*retry_after_secs),
        _ => None,
    };
    let got = crate::http_util::invoke_error_parts(err);
    // The parent's own words, so no operating-system or path text can ride along.
    let want =
        crate::http_util::invoke_error_parts(crate::wasm_exec::code_fault_error(crate::registry::CodeFault::ReadError));
    assert_eq!(got.0, StatusCode::SERVICE_UNAVAILABLE, "{got:?}");
    assert_eq!(got, want);
    assert_eq!(got.2, "the verb's stored code could not be read; retry");
    assert_eq!(retry, Some(1), "Retry-After: 1");
    assert!(!unknown, "no guest code ran, so the outcome is known");
    assert_eq!(rig.fuel(), 0, "no fuel is charged");
}

/// The answer the parent gives for a worker that exited without a reply.
fn assert_no_reply(case: &str, result: Result<Vec<u8>, InvokeError>, unknown: bool) {
    let (status, code, detail) = crate::http_util::invoke_error_parts(result.expect_err(case));
    assert_eq!((status, code.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, "internal"), "[{case}] {detail}");
    assert_eq!(detail, "the worker running this call gave no usable reply; the call may have run", "[{case}]");
    assert!(unknown, "[{case}] a lost worker leaves the outcome unknown");
}

/// A worker that cannot start answers as a fenced verb does in process; restored, the same call runs.
fn answers_a_store_fault(break_store: impl FnOnce(&Path) -> Box<dyn FnOnce()>) {
    let Some(rig) = Rig::open() else { return };
    let root = crate::store::fs_store_root(rig.dir.path());
    let restore = break_store(&root);

    let (result, unknown) = rig.call();
    assert_eq!(rig.spawns(), 1, "a worker was spawned, so the fault was met there and not in the parent");
    assert_store_fault(&rig, result, unknown);

    restore();
    let (result, _) = rig.call();
    assert_eq!(result.map_err(crate::http_util::invoke_error_parts).expect("restored"), b"ran");
    assert!(rig.fuel() > 0, "control: the ledger read above does see a run's fuel");
}

#[test]
fn a_worker_without_the_page_token_key_answers_a_retryable_store_fault() {
    answers_a_store_fault(|root| {
        let key = root.join("page-token.key");
        let aside = root.join("page-token.aside");
        std::fs::rename(&key, &aside).expect("the key is where the test removes it");
        Box::new(move || std::fs::rename(&aside, &key).unwrap())
    });
}

#[test]
fn a_worker_that_cannot_open_the_store_answers_a_retryable_store_fault() {
    answers_a_store_fault(|root| {
        let stamp = root.join("format.json");
        let good = std::fs::read(&stamp).expect("the format stamp is where the test damages it");
        std::fs::write(&stamp, b"{ this is not json").unwrap();
        Box::new(move || std::fs::write(&stamp, &good).unwrap())
    });
}

/// Control: a hand-over the parent owes the worker is not a store fault. The worker still exits without a reply.
#[test]
fn a_broken_spawn_still_gives_no_reply() {
    for unset in ["RESTACT_ANCESTRY_GUARD", "RESTACT_DATA_DIR"] {
        let Some(mut rig) = Rig::open() else { return };
        rig.pe.set_exe(wrapper(rig.dir.path(), &format!("env -u {unset}")));
        let (result, unknown) = rig.call();
        assert_eq!(rig.spawns(), 1, "[{unset}] the altered worker was spawned");
        assert_no_reply(unset, result, unknown);
    }
}

/// Control: a worker that cannot take the cross-process write locks refuses to start (ADR-0072 D-2). It exits without
/// a reply and never makes the seed the server owns.
#[test]
fn a_worker_without_its_write_locks_gives_no_reply() {
    for case in ["no stripe seed", "a stripe lock that cannot be opened"] {
        let Some(rig) = Rig::open() else { return };
        let locks = crate::store::fs_store_root(rig.dir.path()).join("locks");
        let seed = locks.join("stripe.key");
        if case == "no stripe seed" {
            std::fs::remove_file(&seed).expect("the seed is where the test removes it");
        } else {
            let first = locks.join("stripe-0000.lock");
            let _ = std::fs::remove_file(&first);
            std::fs::create_dir(&first).unwrap();
        }
        let (result, unknown) = rig.call();
        assert_eq!(rig.spawns(), 1, "[{case}] a worker was spawned, so it met the fault");
        assert_no_reply(case, result, unknown);
        assert_eq!(seed.exists(), case != "no stripe seed", "[{case}] a worker never creates the seed");
    }
}

/// Nothing listens on port 1, so the PostgreSQL path can be taken and failed with no database.
#[cfg(feature = "postgres")]
const DEAD_DATABASE: &str = "postgres://u@127.0.0.1:1/db";

/// A rig with a whole filesystem store, whose worker is also handed `vars`, which send it to PostgreSQL.
#[cfg(feature = "postgres")]
fn handed(vars: &str) -> Option<Rig> {
    let mut rig = Rig::open()?;
    rig.pe.set_exe(wrapper(rig.dir.path(), &format!("env -u RESTACT_PG_ALLOW_PLAINTEXT {vars}")));
    Some(rig)
}

#[cfg(feature = "postgres")]
#[test]
fn pg_worker_start_without_a_database_answers_a_retryable_store_fault() {
    let vars = format!(
        "RESTACT_DATABASE_URL='{DEAD_DATABASE}' RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_PG_ACQUIRE_TIMEOUT_MS=300"
    );
    let Some(mut rig) = handed(&vars) else { return };
    let (result, unknown) = rig.call();
    assert_eq!(rig.spawns(), 1, "a worker was spawned, so the fault was met there");
    assert_store_fault(&rig, result, unknown);

    // The filesystem store was whole all along, so the fault was on the PostgreSQL path.
    rig.pe.set_exe(wrapper(rig.dir.path(), ""));
    let (result, _) = rig.call();
    assert_eq!(result.map_err(crate::http_util::invoke_error_parts).expect("without the URL"), b"ran");
}

/// Control: a URL the server's rules refuse is a broken spawn, not a store fault.
#[cfg(feature = "postgres")]
#[test]
fn pg_worker_start_with_a_refused_url_gives_no_reply() {
    let Some(rig) = handed(&format!("RESTACT_DATABASE_URL='{DEAD_DATABASE}?sslmode=disable'")) else { return };
    let (result, unknown) = rig.call();
    assert_eq!(rig.spawns(), 1, "a worker was spawned");
    assert_no_reply("refused URL", result, unknown);
}
