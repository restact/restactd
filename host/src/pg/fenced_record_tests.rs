//! A worker over PostgreSQL that cannot restore everything it reads (#1769): an undecodable deployments row
//! (the whole list fails), a blob whose bytes were overwritten (integrity error) and a blob that is gone.
//! The worker is a real subprocess (`Be::Proc`). The answers are a retryable 503, never `Superseded`, and a
//! record whose code cannot be read keeps applying its declared property ACLs. They need `RESTACT_DATABASE_URL`
//! (a skip without one unless `RESTACT_TEST_REQUIRE_PG` is set). The in-process cells are in
//! `tests/fenced_record_tests.rs`; the multi-node cells (an owner healing a fenced verb, a reconcile lifting the
//! fence, a restarted server) are `pg_vcr_fenced_*` and `pg_vcr_restarted_*` in `tests/verb_section_pg_tests.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io;
use std::sync::Arc;

use super::webhook_replay_tests::with_scratch;
use super::{test_support, PgBackend, PgQuotaStore};
use crate::auth::Principal;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::Quotas;
use crate::store::{AclRecord, PropertyDefRecord, Store};
use crate::wasm_exec::invoke_http_tests::{guest, PLAIN};
use crate::wasm_exec::webhook_account_tests::{served, Be, Rig};
use crate::wasm_exec::{InvokeError, VerbKind};

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// Run `body` on a plain thread (no runtime context, as the rig's blocking store calls need) over a scratch database.
fn on_scratch(what: &'static str, body: impl FnOnce(String) + Send + 'static) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(with_scratch(what, 1, |url| async move {
        // The body's thread draws its backends from the units `with_scratch` reserved, not from a second
        // reservation made while those are held: with more test threads than the gate has permits, every
        // test would hold one reservation and wait for another.
        let units = test_support::detach_scope();
        std::thread::spawn(move || {
            let _scope = units.map(test_support::scope);
            body(url)
        })
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p));
    }));
}

fn rig(be: Be, scratch: &str) -> (Rig, Arc<PgBackend>, Arc<dyn Store>) {
    let backend = test_support::backend(scratch).expect("connect the scratch backend");
    let store: Arc<dyn Store> = Arc::new(crate::pg::PgStore::from_backend_with_caps(backend.clone(), None, None));
    let q = Quotas::with_backend_lookup(Arc::new(PgQuotaStore::new(backend.clone())), &lookup(&[]));
    let rig = Rig::over(be, store.clone(), tempfile::tempdir().expect("tempdir"), Some(scratch), q);
    (rig, backend, store)
}

fn sql(b: &Arc<PgBackend>, stmt: &'static str, bind: Option<String>) {
    let pool = b.pool();
    b.block(async move {
        let q = sqlx::query(stmt);
        let q = if let Some(s) = bind { q.bind(s) } else { q };
        q.execute(&pool).await.map_err(io::Error::other)?;
        Ok(())
    })
    .expect("sql");
}

fn deliver(rig: &Rig) -> InvokeError {
    rig.deliver(&Principal::default(), CostAccount::webhook("alice"))
        .err()
        .unwrap_or_else(|| panic!("failed: the verb ran although its deployments could not be restored"))
}

/// An undecodable row fails the worker's whole `deployments()` read. The worker replies (it does not exit),
/// the answer is a retryable store fault, and a second delivery is answered the same way, so the first one
/// did not consume anything.
#[test]
fn pg_fr_a_worker_with_an_undecodable_deployments_row_answers_busy_not_superseded() {
    on_scratch("pg_fr_undecodable_row", |scratch| {
        let (rig, backend, _store) = rig(Be::Proc, &scratch);
        sql(&backend, "INSERT INTO deployments (route, record) VALUES ('zz/unreadable:x', '{\"route\":\"zz/unreadable:x\"}'::jsonb)", None);
        for n in 1..=2 {
            let e = deliver(&rig);
            assert!(
                !matches!(e, InvokeError::Superseded(_)),
                "failed: delivery {n}: a store fault answered as a redeploy: {e:?}"
            );
            let (status, detail, retry) = served(e);
            assert_eq!(status, 503, "failed: delivery {n}: expected 503");
            assert_eq!(detail, crate::wasm_exec::LIST_FAULT_DETAIL, "failed: delivery {n}: names the list");
            assert_eq!(retry.as_deref(), Some("1"), "failed: delivery {n}: the fault is retryable");
        }
    });
}

/// The blob's bytes overwritten: the worker's read fails verification, which no retry clears. The verb answers 503
/// with no retry hint, and another verb whose blob reads fine still runs.
#[test]
fn pg_fr_a_worker_with_an_overwritten_blob_answers_busy_and_other_routes_run() {
    on_scratch("pg_fr_overwritten_blob", |scratch| {
        let (rig, backend, store) = rig(Be::Proc, &scratch);
        let other = "fr2/main:run".to_string();
        let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
        rig.exec.deploy(&other, &guest(false, &format!("(nop) {PLAIN}")), opts).expect("deploys the second verb");
        let sha = store.deployment(&rig.route).unwrap().expect("record").sha256;
        sql(&backend, "UPDATE blobs SET bytes = '\\x00'::bytea WHERE sha256 = $1", Some(sha));
        let e = deliver(&rig);
        assert!(
            !matches!(e, InvokeError::Superseded(_)),
            "failed: a blob that cannot be read answered as a redeploy: {e:?}"
        );
        let (status, _d, retry) = served(e);
        assert_eq!(status, 503, "failed: an unreadable blob answers 503");
        assert_eq!(retry, None, "failed: damaged bytes are not retryable");
        let ok = rig.exec.invoke(&other, None, &who("bob"), Vec::new());
        assert!(ok.is_ok(), "failed: a verb whose blob reads fine must still run: {ok:?}");
    });
}

/// A missing blob answers 503 with no retry hint (it needs an operator).
#[test]
fn pg_fr_a_worker_with_a_missing_blob_answers_unavailable_without_a_retry_hint() {
    on_scratch("pg_fr_missing_blob", |scratch| {
        let (rig, backend, store) = rig(Be::Proc, &scratch);
        let sha = store.deployment(&rig.route).unwrap().expect("record").sha256;
        sql(&backend, "DELETE FROM blobs WHERE sha256 = $1", Some(sha));
        let e = deliver(&rig);
        let (status, _d, retry) = served(e);
        assert_eq!(status, 503, "failed: a missing blob answers 503");
        assert_eq!(retry, None, "failed: a missing blob has no retry hint");
    });
}

/// The ACL case: alice declares `secret` owner-only on a verb whose blob then disappears. Under process
/// isolation another principal's verb must still not read it (get-at).
#[test]
fn pg_fr_a_declared_owner_only_property_stays_hidden_when_the_declaring_blob_is_gone() {
    use crate::tests::grants_tests::uniq;
    let probe_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
    let wc_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/word-count/target/wasm32-wasip1/release/word_count.wasm");
    let (Ok(probe), Ok(wc)) = (std::fs::read(probe_path), std::fs::read(wc_path)) else {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            "obj_probe.wasm / word_count.wasm",
        );
        return;
    };
    on_scratch("pg_fr_acl", move |scratch| {
        let (rig, backend, store) = rig(Be::Proc, &scratch);
        let root = format!("frpg{}", uniq("v").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>());
        let mut declaring = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
        declaring.policy = crate::policy::Policy::default_for("alice");
        let open = format!("{root}/{{id}}:open");
        rig.exec.deploy(&open, &wc, declaring).expect("deploy the declaring verb");
        let mut probing = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, true);
        probing.policy = crate::policy::Policy::default_for("bob");
        let probe_route = format!("{root}p/{{id}}:probe");
        rig.exec.deploy(&probe_route, &probe, probing).expect("deploy the probe");
        let prop = PropertyDefRecord {
            name: "secret".into(),
            scope: "instance".into(),
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: AclRecord { read: vec!["owner".into()], write: vec!["owner".into()] },
        };
        rig.exec
            .set_properties(&open, vec![prop], Some("alice".into()), None)
            .expect("the verb exists")
            .expect("declare");
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("secret".to_string(), serde_json::Value::from("S3CRET-1769"));
        attrs.insert("note".to_string(), serde_json::Value::from("open"));
        attrs.insert("$owner".to_string(), serde_json::Value::from("alice"));
        store.put_attrs(&format!("{root}/1"), &attrs).expect("seed the object");
        let ask = |who_: &str| {
            rig.exec.invoke(
                &format!("{root}p/1:probe"),
                None,
                &who(who_),
                format!("getat {root}/1 secret").into_bytes(),
            )
        };
        assert_eq!(
            ask("bob").map(|b| String::from_utf8_lossy(&b).to_string()).ok().as_deref(),
            Some("<none>"),
            "control: the worker hides it while every blob reads"
        );
        let sha = store.deployment(&open).unwrap().expect("record").sha256;
        sql(&backend, "DELETE FROM blobs WHERE sha256 = $1", Some(sha));
        let got = ask("bob").map(|b| String::from_utf8_lossy(&b).to_string());
        assert!(
            !matches!(&got, Ok(v) if v.contains("S3CRET-1769")),
            "failed: a worker that could not read the declaring blob served an owner-only property: {got:?}"
        );
        let ok = ask("bob");
        assert!(ok.is_ok(), "failed: the probe's own blob reads fine, so the verb runs: {ok:?}");
    });
}

/// The isolation worker's restore over PostgreSQL reads no component bodies either: the cost the measurement
/// found (a read per distinct deployed blob, per call) is on this backend. Counted at the store seam.
#[test]
fn pg_fr_an_isolation_worker_restore_reads_no_component_bodies() {
    use crate::tests::restore_blob_read_tests::{build, deploy_all, HEADER_BOUND, N};
    on_scratch("pg_fr_restore_reads", |scratch| {
        let backend = test_support::backend(&scratch).expect("connect the scratch backend");
        let store: Arc<dyn Store> = Arc::new(crate::pg::PgStore::from_backend_with_caps(backend, None, None));
        deploy_all(&store);
        let counting = crate::tests::blob_read_tests::CountingStore::new(store);
        let exec = build(counting.clone(), crate::wasm_exec::StoreRole::IsolationWorker);
        assert_eq!(exec.descriptors().len(), N, "control: every record restored");
        let bound = HEADER_BOUND * N as u64;
        assert!(
            counting.bytes_read() <= bound,
            "a worker restore of {N} distinct components read {} blob bytes (bound {bound})",
            counting.bytes_read()
        );
    });
}
