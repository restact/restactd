//! A deployment asks an embedder's secret lookup only where the root-scope and object gates let it through (ADR-0087).
//! The lookup can be slow, so asking for a refused caller would tell them by the time it takes whether a verb is there.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::policy::ObjectBinding;
use crate::secret_lookup::{SecretLookup, SecretRefusal, SecretRequest};
use crate::secrets::SecretValue;
use crate::store::Store;
use crate::tests::grants_tests::{backends, backends_own_db, token, uniq, SECRET};

struct Counting(Arc<AtomicUsize>);

impl SecretLookup for Counting {
    fn lookup(&self, _: &SecretRequest<'_>) -> Result<SecretValue, SecretRefusal> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(SecretRefusal::NoValue)
    }
}

struct Fx {
    st: Arc<AppState>,
    asked: Arc<AtomicUsize>,
}

impl Fx {
    /// A host with authentication, strict binding and an embedder's lookup, whose root-scope operator is `ops`.
    fn new(store: Arc<dyn Store>) -> Fx {
        let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_governed_creation(false);
        let st = crate::tests::http_tests::mk_state_bound(
            Arc::new(exec),
            Some(SECRET.to_vec()),
            Default::default(),
            ObjectBinding::Strict,
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        let asked = Arc::new(AtomicUsize::new(0));
        st.store = store;
        st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-github-event"], &[], true));
        st.secret_lookup = Some(Arc::new(Counting(asked.clone())));
        st.reset_policy = Some(vec![crate::policy::Subject::Sub("ops".to_string())]);
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        Fx { st, asked }
    }

    async fn send(&self, who: &str, method: &str, uri: &str, ct: &str, body: Vec<u8>) -> (StatusCode, String) {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", ct)
            .header("authorization", format!("Bearer {}", token(who)))
            .body(axum::body::Body::from(body))
            .expect("request");
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn object(&self, path: &str, read: &str) {
        let body = format!(r#"{{"k":"v","$policy":{{"read":["{read}"]}}}}"#).into_bytes();
        let (s, b) = self.send("alice", "PUT", &format!("/act/{path}"), "application/json", body).await;
        assert!(s.is_success(), "setup: {path}: {s} {b}");
    }

    /// `who` deploys a verify-gated verb at `route`: the answer, and how often the lookup was asked for it.
    async fn deploy(&self, who: &str, route: &str) -> (StatusCode, String, usize) {
        self.asked.store(0, Ordering::SeqCst);
        let uri = format!("/act/modules?verb={route}&kind=action&exec=public&http=true&request_headers=x-github-event&verify=github&verify_secret=team/key");
        let code = crate::tests::link_at_deploy_tests::verb_component("");
        let (s, b) = self.send(who, "POST", &uri, "application/wasm", code).await;
        (s, b, self.asked.load(Ordering::SeqCst))
    }
}

/// Whether a verb is there, whether only the object is, and whether neither is: no lookup, and one answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_the_object_gate_refuses_costs_no_lookup() {
    for be in backends() {
        let (fx, n) = (Fx::new(be.store.clone()), be.name);
        let (hidden, empty, absent, public) = (uniq("lgh"), uniq("lge"), uniq("lga"), uniq("lgp"));
        fx.object(&hidden, "owner").await;
        fx.object(&empty, "owner").await;
        fx.object(&public, "public").await;
        for object in [&hidden, &public] {
            let (s, b, asked) = fx.deploy("alice", &format!("{object}:a")).await;
            assert_eq!((s, asked), (StatusCode::CREATED, 1), "[{n}] control, the owner's deployment asks once: {b}");
        }
        for (case, object) in [("a verb is there", &hidden), ("no verb", &empty), ("no object", &absent)] {
            let (s, b, asked) = fx.deploy("bob", &format!("{object}:a")).await;
            assert_eq!(s, StatusCode::CONFLICT, "[{n}] {case}: {b}");
            assert!(b.contains("object-binding"), "[{n}] {case}: {b}");
            assert_eq!(asked, 0, "[{n}] {case}: the lookup was asked");
        }
        for verb in ["a", "new"] {
            let (s, b, asked) = fx.deploy("bob", &format!("{public}:{verb}")).await;
            assert_eq!((s, asked), (StatusCode::FORBIDDEN, 0), "[{n}] a reader, {verb}: {b}");
        }
    }
}

/// The object gate leaves the service root to the root-scope rule.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_the_root_scope_rule_refuses_costs_no_lookup() {
    for be in backends_own_db().await {
        let (fx, n) = (Fx::new(be.store.clone()), be.name);
        let (s, b, asked) = fx.deploy("ops", ":lookupthere").await;
        assert_eq!((s, asked), (StatusCode::CREATED, 1), "[{n}] control: {b}");
        for verb in ["lookupthere", "lookupabsent"] {
            let (s, b, asked) = fx.deploy("bob", &format!(":{verb}")).await;
            assert_eq!((s, asked), (StatusCode::FORBIDDEN, 0), "[{n}] {verb}: {b}");
        }
    }
}
