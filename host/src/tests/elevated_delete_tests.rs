//! restactd#2190, restactd#2335 (ADR-0217): a cascading object DELETE refuses while a verb it would
//! remove runs as its owner or has the invoker grant, asks for the authority a direct verb delete
//! needs, and names no verb the caller cannot discover.
//!
//! Every case loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL). The verbs are runner-free components unless a hook must run.

#![allow(clippy::await_holding_lock)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::ObjectBinding;
use crate::store::{DeploymentRecord, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, create, token, uniq, Resp, SECRET};
use crate::wasm_exec::{StoreRole, WasmtimeExecutor};

const MOUNT: &str = "ws/{ws}/secrets/{name}";
const BLOCKING: &str = "restact_blocking_verbs";
const RUNS_AS: &str = "&runs_as=owner";
const INVOKER: &str = "&invoker=1";

/// A secrets backend that only counts the purges it is asked for.
struct CountingSecrets(Arc<AtomicUsize>);
impl crate::secrets::SecretsBackend for CountingSecrets {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Ok(crate::secrets::SecretMeta { version: 1, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn resolve(&self, _key: &str, _version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "counting (elevated_delete_tests)"
    }
}

/// Two states over one executor and store: `st` binds strictly, `imp` implicitly, so a fixture can
/// bind a verb to an object its author does not own.
struct Fx {
    st: Arc<AppState>,
    imp: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    purges: Arc<AtomicUsize>,
    root: String,
    alice_sub: String,
    bob_sub: String,
    alice: String,
    bob: String,
}

fn state(
    exec: &Arc<WasmtimeExecutor>,
    store: &Arc<dyn Store>,
    coord: &Arc<dyn Coordinator>,
    binding: ObjectBinding,
) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state_bound(exec.clone(), Some(SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord.clone();
    st.policy_inheritance = true;
    st.events_enabled = true;
    st.secrets_mount = Some(MOUNT.to_string());
    st.reown_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
    Arc::new(st)
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

fn assert_status(n: &str, r: &Resp, want: StatusCode) {
    assert_eq!(r.status, want, "[{n}] {}", r.text);
}

/// The elevated-verb refusal: 409 `object-binding`, the member listing exactly `want` in path order,
/// and a detail giving the count, the first path and the way out.
fn assert_refused(n: &str, r: &Resp, want: &[String]) {
    let mut want = want.to_vec();
    want.sort();
    assert_status(n, r, StatusCode::CONFLICT);
    assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
    assert_eq!(r.json[BLOCKING], json!(want), "[{n}] {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or_default();
    assert!(detail.contains(&want[0]), "[{n}] the detail names the first path: {detail}");
    let count = match want.len() {
        1 => "1 verb that runs".to_string(),
        many => format!("{many} verbs that run"),
    };
    assert!(detail.contains(&count), "[{n}] the detail counts: {detail}");
    assert!(detail.contains("will not succeed"), "[{n}] the detail says a retry fails: {detail}");
    assert!(detail.contains("DELETE") && detail.contains("/code"), "[{n}] the detail says what to do: {detail}");
}

impl Fx {
    fn new(store: Arc<dyn Store>) -> Fx {
        let fault = FaultStore::new(store);
        let dynstore: Arc<dyn Store> = fault.clone();
        // The executor and the states share one coordinator, so a deploy and a delete contend for the same lock.
        let coord: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(dynstore.clone()).expect("coordinator"));
        let quotas = Arc::new(crate::quota::Quotas::from_env());
        let mut exec = WasmtimeExecutor::with_backends(dynstore.clone(), coord.clone(), quotas, StoreRole::Server)
            .expect("executor");
        exec.set_events_enabled(true);
        exec.set_policy_inheritance(true);
        exec.set_object_binding(ObjectBinding::Strict);
        let purges = Arc::new(AtomicUsize::new(0));
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        exec.set_secrets_backend(Arc::new(CountingSecrets(purges.clone())));
        let exec = Arc::new(exec);
        let st = state(&exec, &dynstore, &coord, ObjectBinding::Strict);
        let imp = state(&exec, &dynstore, &coord, ObjectBinding::Implicit);
        let tag: String = uniq("el").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase();
        let (alice_sub, bob_sub) = (uniq("alice"), uniq("bob"));
        let (alice, bob) = (token(&alice_sub), token(&bob_sub));
        Fx { st, imp, exec, fault, purges, root: format!("el{tag}"), alice_sub, bob_sub, alice, bob }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn send(
        st: &Arc<AppState>,
        method: &str,
        uri: &str,
        tok: &str,
        headers: &[(&str, &str)],
        body: Option<(&str, Vec<u8>)>,
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let body = match body {
            Some((ct, bytes)) => {
                b = b.header(header::CONTENT_TYPE, ct);
                Body::from(bytes)
            }
            None => Body::empty(),
        };
        let resp = crate::grants::test_router(st).oneshot(b.body(body).expect("request")).await.expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        Resp { status, headers, text, json }
    }

    async fn get(&self, tok: &str, path: &str) -> Resp {
        Fx::send(&self.st, "GET", &format!("/act/{}", enc(path)), tok, &[], None).await
    }

    async fn put(&self, tok: &str, path: &str, body: Value) {
        let body = Some(("application/json", body.to_string().into_bytes()));
        let r = Fx::send(&self.st, "PUT", &format!("/act/{path}"), tok, &[], body).await;
        assert!(r.status.is_success(), "setup PUT {path}: {} {}", r.status, r.text);
    }

    async fn delete(&self, tok: &str, path: &str) -> Resp {
        self.delete_with(tok, path, &[]).await
    }

    async fn delete_with(&self, tok: &str, path: &str, headers: &[(&str, &str)]) -> Resp {
        Fx::send(&self.st, "DELETE", &format!("/act/{path}"), tok, headers, None).await
    }

    async fn delete_verb(&self, tok: &str, route: &str) -> Resp {
        Fx::send(&self.st, "DELETE", &format!("/act/{}/code", enc(route)), tok, &[], None).await
    }

    async fn upload(st: &Arc<AppState>, tok: &str, route: &str, options: &str) -> Resp {
        let body = Some(("application/wasm", crate::tests::link_at_deploy_tests::verb_component("")));
        let uri = format!("/act/modules?verb={}&kind=action{options}", enc(route));
        Fx::send(st, "POST", &uri, tok, &[], body).await
    }

    /// Deploy at `route` under strict binding, with the upload options `options`.
    async fn deploy(&self, tok: &str, route: &str, options: &str) -> String {
        let r = Fx::upload(&self.st, tok, route, options).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route}{options}: {}", r.text);
        route.to_string()
    }

    /// As [`Fx::deploy`] under implicit binding (the object's owner is not asked).
    async fn plant(&self, tok: &str, route: &str, options: &str) -> String {
        let r = Fx::upload(&self.imp, tok, route, options).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup plant {route}{options}: {}", r.text);
        route.to_string()
    }

    async fn deploy_js(&self, tok: &str, route: &str, options: &str, source: &str) {
        let body = Some(("text/javascript", source.as_bytes().to_vec()));
        let uri = format!("/act/modules?verb={}&kind=action&lang=text/javascript&wall_ms=30000{options}", enc(route));
        let r = Fx::send(&self.st, "POST", &uri, tok, &[], body).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy {route}: {}", r.text);
    }

    /// Set the verb policy of `route` as its owner.
    async fn verb_policy(&self, tok: &str, route: &str, policy: Value) {
        let body = Some(("application/json", policy.to_string().into_bytes()));
        let r = Fx::send(&self.imp, "PUT", &format!("/act/{}/policy", enc(route)), tok, &[], body).await;
        assert!(r.status.is_success(), "setup policy {route}: {} {}", r.status, r.text);
    }

    fn record(&self, route: &str) -> Option<DeploymentRecord> {
        self.st.store.deployment(route).expect("deployment read")
    }

    fn exists(&self, path: &str) -> bool {
        !self.st.store.get_attrs(path).expect("object read").is_empty()
    }

    fn events(&self, topic: &str, name: &str) -> usize {
        self.exec.event_bus().subscribe(topic, 0).0.into_iter().filter(|e| e.name == name).count()
    }

    fn tombstone(&self, path: &str) -> bool {
        let key = crate::replay_floor::tombstone_key(path);
        self.st.store.get_attrs(&key).expect("read").contains_key(crate::replay_floor::ATTR)
    }

    /// An object alice owns, its delete list and write list left at their defaults.
    async fn object(&self, name: &str) -> String {
        let o = self.p(name);
        self.put(&self.alice, &o, json!({"k": "v"})).await;
        o
    }

    /// An object alice owns that admits bob to delete, and to read it when `bob_reads`.
    async fn shared_object(&self, name: &str, bob_reads: bool) -> String {
        let o = self.p(name);
        let bob = format!("sub:{}", self.bob_sub);
        let read = if bob_reads { json!(["owner", bob]) } else { json!(["owner"]) };
        self.put(&self.alice, &o, json!({"k": "v", "$policy": {"read": read, "delete": ["owner", bob]}})).await;
        o
    }
}

// Which verbs block.

#[tokio::test(flavor = "multi_thread")]
async fn a_runs_as_owner_verb_bound_to_the_object_refuses_the_delete() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, std::slice::from_ref(&v));
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invoker_verb_refuses_the_delete() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:who"), INVOKER).await;
        assert!(fx.record(&v).is_some_and(|r| r.invoker_grant), "[{n}] premise: the grant is stored");
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, std::slice::from_ref(&v));
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_with_both_options_is_listed_once_beside_an_anchored_pattern() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let both = fx.deploy(&fx.alice, &format!("{o}:both"), &format!("{RUNS_AS}{INVOKER}")).await;
        let pattern = fx.deploy(&fx.alice, &format!("{o}/{{id}}:archive"), INVOKER).await;
        let purge = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let plain = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, &[both.clone(), pattern.clone(), purge.clone()]);
        for v in [&both, &pattern, &purge, &plain] {
            assert!(fx.record(v).is_some(), "[{n}] {v} stands, ordinary ones too");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_verbs_still_go_with_their_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let p = fx.deploy(&fx.alice, &format!("{o}/{{id}}:count"), "").await;
        assert_status(n, &fx.delete(&fx.alice, &o).await, StatusCode::NO_CONTENT);
        assert!(!fx.exists(&o) && fx.record(&v).is_none() && fx.record(&p).is_none(), "[{n}] all removed");
    }
}

// What a refusal leaves behind.

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_delete_changes_nothing_and_publishes_nothing() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.p("anchor");
        let policy = json!({"inherit": true, "read": ["owner"], "write": ["owner"], "delete": ["owner"]});
        fx.put(&fx.alice, &o, json!({"k": "v", "$policy": policy})).await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let plain = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let view = |r: Resp| (r.status, r.headers.get(header::ETAG).cloned(), r.text);
        let object = view(fx.get(&fx.alice, &o).await);
        let meta = view(fx.get(&fx.alice, &format!("{plain}/meta")).await);
        let history = view(fx.get(&fx.alice, &format!("{v}/history")).await);
        assert!(object.1.is_some() && meta.0.is_success() && history.0.is_success(), "[{n}] premise");

        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, std::slice::from_ref(&v));

        assert_eq!(view(fx.get(&fx.alice, &o).await), object, "[{n}] the object and its entity tag");
        assert_eq!(view(fx.get(&fx.alice, &format!("{plain}/meta")).await), meta, "[{n}] the ordinary verb");
        assert_eq!(view(fx.get(&fx.alice, &format!("{v}/history")).await), history, "[{n}] the verb history");
        assert_eq!(fx.events(&o, "onDelete"), 0, "[{n}] no onDelete");
        assert!(!fx.tombstone(&o), "[{n}] no tombstone");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_delete_fires_no_hook() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let hits = fx.object("hits").await;
        let key = |o: &str| o.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        // One hook at a pattern, so no cascade takes it, counting by the object it ran for.
        fx.put(&fx.alice, &fx.root, json!({})).await;
        let hook = format!(
            r#"function invoke(i){{ var e=JSON.parse(i); obj.setAt("{hits}", String(e.object).replace(/[^A-Za-z0-9]/g,"_"), "1"); return "ran"; }}"#
        );
        fx.deploy_js(&fx.alice, &format!("{}/{{id}}:onDelete", fx.root), "", &hook).await;
        // Control: the hook's write is observable after a delete that goes through.
        let free = fx.object("free").await;
        assert_status(n, &fx.delete(&fx.alice, &free).await, StatusCode::NO_CONTENT);
        assert_eq!(fx.get(&fx.alice, &hits).await.json[key(&free)], json!("1"), "[{n}] control: the hook ran");

        let held = fx.object("held").await;
        let v = fx.deploy(&fx.alice, &format!("{held}:purge"), RUNS_AS).await;
        let r = fx.delete(&fx.alice, &held).await;
        assert_refused(n, &r, &[v]);
        assert!(fx.get(&fx.alice, &hits).await.json.get(key(&held)).is_none(), "[{n}] the hook did not run");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_delete_on_a_secrets_mount_purges_no_value() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        // Control: a delete on the mount that goes through reaches the backend.
        let free = format!("ws/{}/secrets/free", fx.root);
        fx.put(&fx.alice, &free, json!({"k": "v"})).await;
        assert_status(n, &fx.delete(&fx.alice, &free).await, StatusCode::NO_CONTENT);
        assert_eq!(fx.purges.swap(0, Ordering::SeqCst), 1, "[{n}] control: the backend is purged");
        let o = format!("ws/{}/secrets/held", fx.root);
        fx.put(&fx.alice, &o, json!({"k": "v"})).await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, &[v]);
        assert_eq!(fx.purges.load(Ordering::SeqCst), 0, "[{n}] no backend value was purged");
        assert!(fx.exists(&o), "[{n}] the reference stands");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_each_listed_verb_then_deletes_the_object() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        fx.deploy(&fx.alice, &format!("{o}/{{id}}:archive"), INVOKER).await;
        let plain = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_status(n, &r, StatusCode::CONFLICT);
        let listed = r.json[BLOCKING].as_array().unwrap_or_else(|| panic!("[{n}] no list: {}", r.text)).clone();
        assert_eq!(listed.len(), 2, "[{n}] {}", r.text);
        for v in listed {
            let v = v.as_str().expect("a path");
            assert!(!v.starts_with('/'), "[{n}] paths as discovery writes them: {v}");
            let d = fx.delete_verb(&fx.alice, v).await;
            assert!(d.status.is_success(), "[{n}] delete {v}: {} {}", d.status, d.text);
        }
        assert_status(n, &fx.delete(&fx.alice, &o).await, StatusCode::NO_CONTENT);
        assert!(!fx.exists(&o) && fx.record(&plain).is_none(), "[{n}] the rest went with it");
    }
}

// Order of the refusals.

#[tokio::test(flavor = "multi_thread")]
async fn verb_authority_is_decided_before_the_elevated_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let mine = fx.deploy(&fx.alice, &format!("{o}:mine"), RUNS_AS).await;
        let theirs = fx.plant(&fx.bob, &format!("{o}:theirs"), RUNS_AS).await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_status(n, &r, StatusCode::FORBIDDEN);
        assert!(r.json.get(BLOCKING).is_none(), "[{n}] {}", r.text);

        // A caller who cannot read the object learns neither the object nor its verbs.
        let blind = fx.shared_object("blind", false).await;
        fx.deploy(&fx.alice, &format!("{blind}:purge"), RUNS_AS).await;
        let r = fx.delete(&fx.bob, &blind).await;
        assert_status(n, &r, StatusCode::NOT_FOUND);
        assert!(r.json.get(BLOCKING).is_none(), "[{n}] {}", r.text);
        assert!(fx.record(&mine).is_some() && fx.record(&theirs).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_precondition_is_decided_before_the_elevated_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let r = fx.delete_with(&fx.alice, &o, &[("If-Match", r#""stale""#)]).await;
        assert_status(n, &r, StatusCode::PRECONDITION_FAILED);
        assert!(r.json.get(BLOCKING).is_none(), "[{n}] {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_elevated_refusal_comes_before_the_governing_anchor_one() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.p("anchor");
        let policy = json!({"inherit": true, "read": ["owner"], "write": ["owner"], "delete": ["owner"]});
        fx.put(&fx.alice, &o, json!({"k": "v", "$policy": policy})).await;
        fx.put(&fx.alice, &format!("{o}/kid"), json!({"k": "v"})).await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, std::slice::from_ref(&v));
        assert!(fx.delete_verb(&fx.alice, &v).await.status.is_success(), "[{n}] delete the verb");
        let r = fx.delete(&fx.alice, &o).await;
        assert_status(n, &r, StatusCode::CONFLICT);
        assert_eq!(r.json["restact_code"], json!("governing-anchor"), "[{n}] {}", r.text);
        assert!(r.json.get(BLOCKING).is_none(), "[{n}] {}", r.text);
    }
}

// The bound on the list.

#[tokio::test(flavor = "multi_thread")]
async fn the_list_holds_at_most_sixteen_paths() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for count in [16usize, 17] {
            let o = fx.object(&format!("o{count}")).await;
            let mut all = Vec::new();
            for i in (0..count).rev() {
                all.push(fx.deploy(&fx.alice, &format!("{o}:v{i:02}"), RUNS_AS).await);
            }
            all.sort();
            let r = fx.delete(&fx.alice, &o).await;
            assert_status(n, &r, StatusCode::CONFLICT);
            assert_eq!(r.json[BLOCKING], json!(all[..16]), "[{n}] {count}: {}", r.text);
            let detail = r.json["detail"].as_str().unwrap_or_default();
            let phrase = if count > 16 { "more than 16 verbs" } else { "16 verbs that run" };
            assert!(detail.contains(phrase), "[{n}] {count}: {detail}");
            assert_eq!(detail.contains("more than"), count > 16, "[{n}] {count}: {detail}");
            assert!(all.iter().all(|v| fx.record(v).is_some()), "[{n}] {count}: nothing was removed");
        }
    }
}

// Verbs the deciding node does not run.

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_hook_that_runs_as_owner_is_listed() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:onChange"), RUNS_AS).await;
        let mut rec = serde_json::to_value(fx.record(&v).expect("record")).expect("record to json");
        rec["paused"] = json!(true);
        let rec: DeploymentRecord = serde_json::from_value(rec).expect("record from json");
        fx.st.store.put_deployment(&rec).expect("write the paused record");
        fx.exec.reload_route(&v);
        assert!(fx.record(&v).is_some_and(|r| r.paused), "[{n}] premise: paused");
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, std::slice::from_ref(&v));
        assert!(fx.record(&v).is_some(), "[{n}] the hook stands");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verb_another_node_deployed_is_listed() {
    for b in backends() {
        let n = b.name;
        // A second executor over the same store never loads what the first one deploys.
        let other = Fx::new(b.store.clone());
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let r = Fx::upload(&other.st, &fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        assert_status(n, &r, StatusCode::CREATED);
        let r = fx.delete(&fx.alice, &o).await;
        assert_refused(n, &r, &[format!("{o}:purge")]);
        assert!(fx.record(&format!("{o}:purge")).is_some(), "[{n}] it stands");
    }
}

// A deploy that adds the option while a DELETE is waiting.

/// Park a redeploy that adds `runs_as=owner` just before it stores the record, send the DELETE, release.
/// The DELETE runs second and must see the option.
async fn delete_behind_a_redeploy(n: &str, deploy_on: Arc<AppState>, fault: Arc<FaultStore>, fx: Fx, o: String) {
    let route = format!("{o}:go");
    let park = fault.park_next_put_deployment();
    let (st, tok, r2) = (deploy_on, fx.alice.clone(), route.clone());
    let redeploy = tokio::spawn(async move { Fx::upload(&st, &tok, &r2, RUNS_AS).await });
    let p = park.clone();
    let reached = tokio::task::spawn_blocking(move || p.wait_reached(std::time::Duration::from_secs(30)));
    assert!(reached.await.expect("join"), "[{n}] the intercept fired: the redeploy reached its store write");
    let (st, tok, obj) = (fx.st.clone(), fx.alice.clone(), o.clone());
    let delete = tokio::spawn(async move { Fx::send(&st, "DELETE", &format!("/act/{obj}"), &tok, &[], None).await });
    // Only sensitivity depends on this wait: a delete that takes no lock gets time to run first.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    park.release();
    let redeploy = redeploy.await.expect("join redeploy");
    assert!(redeploy.status.is_success(), "[{n}] redeploy: {} {}", redeploy.status, redeploy.text);
    let r = delete.await.expect("join delete");
    assert_refused(n, &r, std::slice::from_ref(&route));
    assert!(fx.exists(&o) && fx.record(&route).is_some_and(|r| r.runs_as_owner), "[{n}] the elevated verb stands");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_behind_a_redeploy_that_adds_the_option_sees_it() {
    for b in backends() {
        let n = b.name;
        // Two PostgreSQL executors in one process are the two-node cell below.
        if n == "postgres" {
            continue;
        }
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        fx.deploy(&fx.alice, &format!("{o}:go"), "").await;
        let (st, fault) = (fx.st.clone(), fx.fault.clone());
        delete_behind_a_redeploy(n, st, fault, fx, o).await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn pg_two_nodes_a_delete_behind_a_redeploy_that_adds_the_option_sees_it() {
    let url = match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_DATABASE_URL unset");
            return;
        }
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let (_pgs, fault_a, a, b) = pg_two_nodes(&url);
    let mut fx = Fx::new(Arc::new(crate::store::MemStore::new()));
    fx.st = b;
    let o = fx.p("o");
    let r = Fx::send(&a, "PUT", &format!("/act/{o}"), &fx.alice, &[], Some(("application/json", b"{}".to_vec()))).await;
    assert!(r.status.is_success(), "setup: {}", r.text);
    let r = Fx::upload(&a, &fx.alice, &format!("{o}:go"), "").await;
    assert_status("postgres", &r, StatusCode::CREATED);
    delete_behind_a_redeploy("postgres", a, fault_a, fx, o).await;
}

/// Two nodes over one PostgreSQL database: the handles to keep alive, node A's fault store, and both states.
#[cfg(feature = "postgres")]
#[allow(clippy::type_complexity)]
fn pg_two_nodes(url: &str) -> (Vec<Box<dyn std::any::Any>>, Arc<FaultStore>, Arc<AppState>, Arc<AppState>) {
    use crate::pg::test_support as ts;
    let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
    let node = |budget: ts::Budget| {
        let pg = ts::connect_in(budget, url).expect("connect the PostgreSQL test backend");
        let fault = FaultStore::new(pg.store.clone());
        let st = crate::tests::anchored_definitions_tests::shared_coordinator_state_on(
            fault.clone(),
            pg.coordinator.clone(),
            None,
            ObjectBinding::Strict,
        );
        (pg, fault, st)
    };
    let (pg_a, fault_a, a) = node(budget.split(ts::POOLS_WEIGHT));
    let (pg_b, _, b) = node(budget.split(ts::POOLS_WEIGHT));
    (vec![Box::new(pg_a), Box::new(pg_b)], fault_a, a, b)
}

// Reduced credentials.

#[tokio::test(flavor = "multi_thread")]
async fn a_write_delegation_is_refused_like_its_subject_and_a_read_only_one_as_before() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let actor = uniq("actor");
        let mut delegated = Vec::new();
        for read_only in [false, true] {
            let g = create(&fx.st, &fx.alice, &actor, json!({ "read_only": read_only })).await;
            let id = g["id"].as_str().expect("grant id").to_string();
            let t = ok(xchg(&fx.st, &id, &token(&actor), ACCESS_TYPE).await).json["access_token"].clone();
            delegated.push(t.as_str().expect("access_token").to_string());
        }
        let r = fx.delete(&delegated[1], &o).await;
        assert_status(n, &r, StatusCode::FORBIDDEN);
        assert!(r.json.get(BLOCKING).is_none(), "[{n}] read-only: {}", r.text);
        let r = fx.delete(&delegated[0], &o).await;
        assert_refused(n, &r, std::slice::from_ref(&v));
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_scope_that_holds_the_object_meets_the_refusal_and_none_is_forbidden() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let r = fx.delete_with(&fx.alice, &o, &[("Restact-Write-Scope", "none")]).await;
        assert_status(n, &r, StatusCode::FORBIDDEN);
        assert!(r.json.get(BLOCKING).is_none(), "[{n}] {}", r.text);
        let scope = format!("\"{o}\"");
        let r = fx.delete_with(&fx.alice, &o, &[("Restact-Write-Scope", &scope)]).await;
        assert_refused(n, &r, &[v]);
    }
}

// What does not change.

#[tokio::test(flavor = "multi_thread")]
async fn implicit_binding_deletes_the_object_and_keeps_its_verbs() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.plant(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let r = Fx::send(&fx.imp, "DELETE", &format!("/act/{o}"), &fx.alice, &[], None).await;
        assert_status(n, &r, StatusCode::NO_CONTENT);
        assert!(!fx.exists(&o) && fx.record(&v).is_some(), "[{n}] the verb stays");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_accessor_answers_as_before() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:delete"), RUNS_AS).await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_status(n, &r, StatusCode::OK);
        assert!(
            r.json.get(BLOCKING).is_none() && r.json["restact_code"] != json!("object-binding"),
            "[{n}] {}",
            r.text
        );
        assert!(fx.record(&v).is_some(), "[{n}] the accessor stands");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reown_clears_the_options_and_the_delete_then_succeeds() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        assert_refused(n, &fx.delete(&fx.alice, &o).await, std::slice::from_ref(&v));
        let body = json!({"from": fx.alice_sub, "to": fx.bob_sub, "path": o, "subtree": true, "dryRun": false});
        let body = Some(("application/json", body.to_string().into_bytes()));
        let r = Fx::send(&fx.st, "POST", "/admin/reown", &token("op"), &[], body).await;
        assert_status(n, &r, StatusCode::OK);
        assert!(fx.record(&v).is_some_and(|r| !r.runs_as_owner), "[{n}] premise: the option is cleared: {}", r.text);
        assert_status(n, &fx.delete(&fx.bob, &o).await, StatusCode::NO_CONTENT);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verbs_own_delete_keeps_its_fixed_refusal() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let (home, o) = (fx.object("home").await, fx.object("o").await);
        let v = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let src = format!(r#"function invoke(i){{ obj.deleteAt("{o}"); return "ran"; }}"#);
        fx.deploy_js(&fx.alice, &format!("{home}:drop"), "", &src).await;
        let r = Fx::send(&fx.st, "POST", &format!("/act/{home}:drop"), &fx.alice, &[], None).await;
        assert_status(n, &r, StatusCode::CONFLICT);
        assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
        assert!(r.json.get(BLOCKING).is_none() && !r.text.contains(&v), "[{n}] {}", r.text);
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] nothing was removed");
    }
}

// The cascade needs the authority a direct verb delete needs.

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_left_out_of_the_object_write_list_may_not_cascade() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        fx.put(&fx.alice, &o, json!({"$policy": {"read": ["public"], "write": ["role:editor"], "delete": ["owner"]}}))
            .await;
        assert_status(n, &fx.delete_verb(&fx.alice, &v).await, StatusCode::FORBIDDEN);
        let r = fx.delete(&fx.alice, &o).await;
        assert_status(n, &r, StatusCode::FORBIDDEN);
        assert_eq!(r.json["restact_code"], json!("forbidden"), "[{n}] {}", r.text);
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_owner_on_the_delete_list_may_not_cascade_their_own_verb() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for bob_reads in [true, false] {
            let o = fx.shared_object(if bob_reads { "seen" } else { "blind" }, bob_reads).await;
            let v = fx.plant(&fx.bob, &format!("{o}:count"), "").await;
            let r = fx.delete(&fx.bob, &o).await;
            if bob_reads {
                assert_status(n, &r, StatusCode::FORBIDDEN);
                assert_eq!(r.json["restact_code"], json!("forbidden"), "[{n}] {}", r.text);
            } else {
                assert_status(n, &r, StatusCode::NOT_FOUND);
                let absent = fx.delete(&fx.bob, &fx.p("absent")).await;
                assert_eq!(r.json["restact_code"], absent.json["restact_code"], "[{n}] as an absent object");
                assert!(!r.text.contains(":count"), "[{n}] {}", r.text);
            }
            assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] reads={bob_reads}: nothing was removed");
        }
    }
}

/// An object with no stored verb deletes as before: the delete list alone decides.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_owner_on_the_delete_list_still_deletes_an_object_without_verbs() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.shared_object("o", true).await;
        assert_status(n, &fx.delete(&fx.bob, &o).await, StatusCode::NO_CONTENT);
    }
}

/// Twin fixtures per (caller, object policy): the object DELETE is admitted exactly when the direct
/// verb delete is, the delete list admitting the caller in every row.
#[tokio::test(flavor = "multi_thread")]
async fn a_cascade_is_admitted_exactly_where_the_direct_verb_delete_is() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let bob = format!("sub:{}", fx.bob_sub);
        let alice = format!("sub:{}", fx.alice_sub);
        let both = json!(["owner", bob]);
        let rows: [(&str, bool, Value); 6] = [
            ("owner, default write", false, json!({"read": ["public"], "delete": both})),
            ("owner left out of write", false, json!({"read": ["public"], "delete": both, "write": ["role:editor"]})),
            ("owner written by name", false, json!({"read": ["public"], "delete": both, "write": [alice]})),
            ("another, reader", true, json!({"delete": both, "read": both})),
            ("another, may write", true, json!({"delete": both, "read": both, "write": both})),
            ("another, delete only", true, json!({"read": ["public"], "delete": both})),
        ];
        let mut wrong = Vec::new();
        for (i, (label, as_bob, policy)) in rows.iter().enumerate() {
            let tok = if *as_bob { fx.bob.clone() } else { fx.alice.clone() };
            let mut twins = Vec::new();
            for twin in ["direct", "object"] {
                let o = fx.object(&format!("{twin}{i}")).await;
                let v = fx.plant(&tok, &format!("{o}:count"), "").await;
                fx.put(&fx.alice, &o, json!({ "$policy": policy })).await;
                twins.push((o, v));
            }
            let direct = fx.delete_verb(&tok, &twins[0].1).await.status;
            let cascade = fx.delete(&tok, &twins[1].0).await.status;
            if direct.is_success() != cascade.is_success() {
                wrong.push(format!("{label}: direct {direct}, object {cascade}"));
            }
            assert_eq!(fx.record(&twins[1].1).is_none(), cascade.is_success(), "[{n}] {label}");
        }
        assert!(wrong.is_empty(), "[{n}] {wrong:#?}");
    }
}

/// A store fault in the check is 503 and removes nothing, for a caller the check would refuse.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_fault_during_the_authority_check_is_unavailable() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        // The object has no `$policy` of its own, so the check reads the ancestor that governs it.
        let top = fx.object("top").await;
        let o = fx.object("top/o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let policy = json!({"inherit": true, "read": ["owner"], "write": ["role:editor"], "delete": ["owner"]});
        fx.put(&fx.alice, &top, json!({"$policy": policy})).await;
        assert_status(n, &fx.delete(&fx.alice, &o).await, StatusCode::FORBIDDEN);
        let mut fired = 0;
        for nth in 1..=8 {
            let before = fx.fault.injected();
            fx.fault.fail_get_attrs_nth(&top, nth);
            let r = fx.delete(&fx.alice, &o).await;
            fx.fault.heal();
            if fx.fault.injected() > before {
                fired += 1;
                assert_status(n, &r, StatusCode::SERVICE_UNAVAILABLE);
            } else {
                assert_status(n, &r, StatusCode::FORBIDDEN);
            }
            assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] read {nth}: nothing was removed");
        }
        // One read decides the delete itself; the check makes another.
        assert!(fired >= 2, "[{n}] the check's own ancestor read was faulted: {fired}");
    }
}

// The 403 names only a verb the caller could discover.

/// Alice's object carrying bob's verbs `hidden` (his alone to see) and `shown`.
async fn foreign_verbs(fx: &Fx, name: &str, hidden: &[&str], shown: &[&str]) -> String {
    let o = fx.object(name).await;
    for (verbs, execute) in [(hidden, "owner"), (shown, "public")] {
        for verb in verbs {
            let v = fx.plant(&fx.bob, &format!("{o}:{verb}"), "").await;
            fx.verb_policy(&fx.bob, &v, json!({"read": ["owner"], "execute": [execute]})).await;
        }
    }
    // Discovery is what decides which verbs a refusal may name, so it states both premises.
    let d = Fx::send(&fx.st, "GET", "/.well-known/restact", &fx.alice, &[], None).await;
    assert_status(name, &d, StatusCode::OK);
    let listed: Vec<&str> =
        d.json["verbs"].as_array().expect("verbs").iter().filter_map(|v| v["route"].as_str()).collect();
    for verb in shown {
        assert!(listed.contains(&format!("{o}:{verb}").as_str()), "premise: alice discovers {o}:{verb}: {listed:?}");
    }
    for verb in hidden {
        assert!(!listed.contains(&format!("{o}:{verb}").as_str()), "premise: alice does not discover {o}:{verb}");
    }
    o
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cascade_refusal_names_the_verb_the_caller_can_discover() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = foreign_verbs(&fx, "o", &["ahidden"], &["zshown"]).await;
        let r = fx.delete(&fx.alice, &o).await;
        assert_status(n, &r, StatusCode::FORBIDDEN);
        assert!(!r.text.contains("ahidden"), "[{n}] a hidden verb is named: {}", r.text);
        assert!(r.text.contains(&format!("{o}:zshown")), "[{n}] the visible one is named: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cascade_refusal_over_hidden_verbs_names_none_and_counts_none() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let mut details = Vec::new();
        for (name, hidden) in [("one", &["ahidden"][..]), ("two", &["ahidden", "bhidden"][..])] {
            let o = foreign_verbs(&fx, name, hidden, &[]).await;
            let r = fx.delete(&fx.alice, &o).await;
            assert_status(n, &r, StatusCode::FORBIDDEN);
            assert!(!r.text.contains("hidden"), "[{n}] a hidden route is named: {}", r.text);
            details.push(r.json["detail"].as_str().unwrap_or_default().replace(&o, "OBJ"));
        }
        assert_eq!(details[0], details[1], "[{n}] the refusal does not depend on how many there are");
    }
}

// A DELETE that asks to remove no verb (`?_cascade=refuse`, ADR-0219).

const REFUSE: &str = "?_cascade=refuse";

/// 409 `object-binding` listing `want` in path order (at most 16), with a detail that claims no elevated
/// option of the verbs and offers no way around the parameter.
fn assert_blocked(n: &str, r: &Resp, want: &[String]) {
    let mut want = want.to_vec();
    want.sort();
    want.truncate(16);
    assert_status(n, r, StatusCode::CONFLICT);
    assert_eq!(r.json["restact_code"], json!("object-binding"), "[{n}] {}", r.text);
    assert_eq!(r.json[BLOCKING], json!(want), "[{n}] {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or_default();
    assert!(detail.contains(&want[0]), "[{n}] the detail names the first path: {detail}");
    let lower = detail.to_lowercase();
    assert!(!lower.contains("as its owner") && !lower.contains("as their owner"), "[{n}] wrong reason: {detail}");
    for way_round in ["without _cascade", "without the", "omit", "drop", "remove the parameter", "remove _cascade"] {
        assert!(!lower.contains(way_round), "[{n}] the detail suggests dropping the parameter: {detail}");
    }
}

impl Fx {
    async fn delete_refusing(&self, tok: &str, path: &str) -> Resp {
        self.delete(tok, &format!("{path}{REFUSE}")).await
    }

    /// The DELETE with the parameter answers exactly as without it, and that answer is the refusal
    /// `want`, so the comparison is not between two successes.
    async fn assert_same_refusal(&self, n: &str, tok: &str, path: &str, headers: &[(&str, &str)], want: StatusCode) {
        let plain = self.delete_with(tok, path, headers).await;
        assert_status(n, &plain, want);
        let with = self.delete_with(tok, &format!("{path}{REFUSE}"), headers).await;
        assert_eq!((with.status, &with.text), (plain.status, &plain.text), "[{n}] the parameter changed the answer");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_lists_an_ordinary_verb_and_a_pattern_beneath() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for (name, routes) in
            [("exact", &[":count"][..]), ("beneath", &["/{id}:count"]), ("both", &[":count", "/{id}:count"])]
        {
            let o = fx.p(name);
            let policy = json!({"inherit": true, "read": ["owner"], "write": ["owner"], "delete": ["owner"]});
            fx.put(&fx.alice, &o, json!({"k": "v", "$policy": policy})).await;
            let mut verbs = Vec::new();
            for route in routes {
                verbs.push(fx.deploy(&fx.alice, &format!("{o}{route}"), "").await);
            }
            let before = fx.get(&fx.alice, &o).await;
            let r = fx.delete_refusing(&fx.alice, &o).await;
            assert_blocked(n, &r, &verbs);
            let after = fx.get(&fx.alice, &o).await;
            assert_eq!((after.status, after.text), (before.status, before.text), "[{n}] the object stays");
            assert!(verbs.iter().all(|v| fx.record(v).is_some()), "[{n}] the verbs stay");
            assert_eq!(fx.events(&o, "onDelete"), 0, "[{n}] no onDelete");
            assert!(!fx.tombstone(&o), "[{n}] no tombstone");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_fires_no_hook() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        let hits = fx.object("hits").await;
        let key = |o: &str| o.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        fx.put(&fx.alice, &fx.root, json!({})).await;
        let hook = format!(
            r#"function invoke(i){{ var e=JSON.parse(i); obj.setAt("{hits}", String(e.object).replace(/[^A-Za-z0-9]/g,"_"), "1"); return "ran"; }}"#
        );
        fx.deploy_js(&fx.alice, &format!("{}/{{id}}:onDelete", fx.root), "", &hook).await;
        let free = fx.object("free").await;
        assert_status(n, &fx.delete_refusing(&fx.alice, &free).await, StatusCode::NO_CONTENT);
        assert_eq!(fx.get(&fx.alice, &hits).await.json[key(&free)], json!("1"), "[{n}] control: the hook ran");

        let held = fx.object("held").await;
        let v = fx.deploy(&fx.alice, &format!("{held}:count"), "").await;
        assert_blocked(n, &fx.delete_refusing(&fx.alice, &held).await, &[v]);
        assert!(fx.get(&fx.alice, &hits).await.json.get(key(&held)).is_none(), "[{n}] the hook did not run");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_lists_ordinary_and_elevated_verbs_together() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let owned = fx.deploy(&fx.alice, &format!("{o}:purge"), RUNS_AS).await;
        let seen = fx.deploy(&fx.alice, &format!("{o}/{{id}}:seen"), INVOKER).await;
        let plain = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        assert_refused(n, &fx.delete(&fx.alice, &o).await, &[owned.clone(), seen.clone()]);
        assert_blocked(n, &fx.delete_refusing(&fx.alice, &o).await, &[owned.clone(), seen, plain]);
        assert!(fx.exists(&o) && fx.record(&owned).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_of_an_object_without_verbs_succeeds() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let other = fx.object("other").await;
        let v = fx.deploy(&fx.alice, &format!("{other}:count"), "").await;
        let o = fx.object("o").await;
        assert_status(n, &fx.delete_refusing(&fx.alice, &o).await, StatusCode::NO_CONTENT);
        assert!(!fx.exists(&o) && fx.record(&v).is_some(), "[{n}] only the object went");
    }
}

// The parameter alone is no precondition: it adds no store read, so no fault a plain DELETE could not meet.
#[tokio::test(flavor = "multi_thread")]
async fn the_parameter_adds_no_store_read() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let top = fx.object("top").await;
        fx.put(&fx.alice, &top, json!({"$policy": {"inherit": true, "read": ["owner"], "delete": ["owner"]}})).await;
        let mut reads = Vec::new();
        for (name, query) in [("top/plain", ""), ("top/asked", REFUSE)] {
            let o = fx.object(name).await;
            let before = fx.fault.get_attrs_log().len();
            assert_status(n, &fx.delete(&fx.alice, &format!("{o}{query}")).await, StatusCode::NO_CONTENT);
            reads.push(fx.fault.get_attrs_log().len() - before);
        }
        assert_eq!(reads[0], reads[1], "[{n}] store reads without and with the parameter");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn implicit_binding_accepts_the_parameter_and_keeps_the_verb() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.plant(&fx.alice, &format!("{o}:count"), "").await;
        let r = Fx::send(&fx.imp, "DELETE", &format!("/act/{o}{REFUSE}"), &fx.alice, &[], None).await;
        assert_status(n, &r, StatusCode::NO_CONTENT);
        assert!(!fx.exists(&o) && fx.record(&v).is_some(), "[{n}] the verb stays");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_accessor_answers_the_same_with_the_parameter() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:delete"), "").await;
        let plain = fx.delete(&fx.alice, &o).await;
        assert_status(n, &plain, StatusCode::OK);
        let with = fx.delete_refusing(&fx.alice, &o).await;
        assert_eq!((with.status, &with.text), (plain.status, &plain.text), "[{n}]");
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] the accessor serves the DELETE");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_lists_a_verb_another_node_deployed() {
    for b in backends() {
        let n = b.name;
        // A second executor over the same store never loads what the first one deploys.
        let other = Fx::new(b.store.clone());
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let r = Fx::upload(&other.st, &fx.alice, &format!("{o}:count"), "").await;
        assert_status(n, &r, StatusCode::CREATED);
        assert_blocked(n, &fx.delete_refusing(&fx.alice, &o).await, &[format!("{o}:count")]);
        assert!(fx.record(&format!("{o}:count")).is_some(), "[{n}] it stands");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_lists_at_most_sixteen_paths() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let mut all = Vec::new();
        for i in (0..17).rev() {
            all.push(fx.deploy(&fx.alice, &format!("{o}:v{i:02}"), "").await);
        }
        assert_blocked(n, &fx.delete_refusing(&fx.alice, &o).await, &all);
        assert!(all.iter().all(|v| fx.record(v).is_some()), "[{n}] nothing was removed");
    }
}

/// A caller refused without the parameter learns nothing new with it.
#[tokio::test(flavor = "multi_thread")]
async fn the_parameter_changes_no_answer_of_a_caller_without_authority() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        // May delete the object, may not manage the verb.
        let seen = fx.shared_object("seen", true).await;
        fx.deploy(&fx.alice, &format!("{seen}:count"), "").await;
        fx.assert_same_refusal(n, &fx.bob, &seen, &[], StatusCode::FORBIDDEN).await;
        // May not read the object, and no object at all.
        let blind = fx.shared_object("blind", false).await;
        fx.plant(&fx.bob, &format!("{blind}:count"), "").await;
        fx.assert_same_refusal(n, &fx.bob, &blind, &[], StatusCode::NOT_FOUND).await;
        fx.assert_same_refusal(n, &fx.bob, &fx.p("absent"), &[], StatusCode::NOT_FOUND).await;
        // Verbs the object's owner cannot discover.
        let foreign = foreign_verbs(&fx, "foreign", &["ahidden"], &[]).await;
        fx.assert_same_refusal(n, &fx.alice, &foreign, &[], StatusCode::FORBIDDEN).await;
        // The owner, left out of the object's write list.
        let closed = fx.object("closed").await;
        fx.deploy(&fx.alice, &format!("{closed}:count"), "").await;
        fx.put(
            &fx.alice,
            &closed,
            json!({"$policy": {"read": ["public"], "write": ["role:editor"], "delete": ["owner"]}}),
        )
        .await;
        fx.assert_same_refusal(n, &fx.alice, &closed, &[], StatusCode::FORBIDDEN).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_parameter_changes_no_refusal_of_a_reduced_credential() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let none = [("Restact-Write-Scope", "none")];
        fx.assert_same_refusal(n, &fx.alice, &o, &none, StatusCode::FORBIDDEN).await;
        let actor = uniq("actor");
        let g = create(&fx.st, &fx.alice, &actor, json!({ "read_only": true })).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let t = ok(xchg(&fx.st, &id, &token(&actor), ACCESS_TYPE).await).json["access_token"].clone();
        let read_only = t.as_str().expect("access_token");
        fx.assert_same_refusal(n, read_only, &o, &[], StatusCode::FORBIDDEN).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_precondition_is_answered_before_the_parameters_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let v = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        for (value, want) in [("\"stale\"", StatusCode::PRECONDITION_FAILED), ("not-a-tag", StatusCode::BAD_REQUEST)] {
            fx.assert_same_refusal(n, &fx.alice, &o, &[("If-Match", value)], want).await;
        }
        assert!(fx.exists(&o) && fx.record(&v).is_some(), "[{n}] nothing was removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_comes_before_the_governing_anchor_refusal() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let o = fx.p("anchor");
        let policy = json!({"inherit": true, "read": ["owner"], "write": ["owner"], "delete": ["owner"]});
        fx.put(&fx.alice, &o, json!({"k": "v", "$policy": policy})).await;
        fx.put(&fx.alice, &format!("{o}/kid"), json!({"k": "v"})).await;
        let v = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        let plain = fx.delete(&fx.alice, &o).await;
        assert_eq!(plain.json["restact_code"], json!("governing-anchor"), "[{n}] premise: {}", plain.text);
        assert_blocked(n, &fx.delete_refusing(&fx.alice, &o).await, std::slice::from_ref(&v));
        // With no verb left the anchor rule answers, parameter or not.
        assert!(fx.delete_verb(&fx.alice, &v).await.status.is_success(), "[{n}] delete the verb");
        fx.assert_same_refusal(n, &fx.alice, &o, &[], StatusCode::CONFLICT).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_on_a_secrets_mount_calls_no_backend() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        let free = format!("ws/{}/secrets/free", fx.root);
        fx.put(&fx.alice, &free, json!({"k": "v"})).await;
        assert_status(n, &fx.delete_refusing(&fx.alice, &free).await, StatusCode::NO_CONTENT);
        assert_eq!(fx.purges.swap(0, Ordering::SeqCst), 1, "[{n}] control: the backend is purged");
        let o = format!("ws/{}/secrets/held", fx.root);
        fx.put(&fx.alice, &o, json!({"k": "v"})).await;
        let v = fx.deploy(&fx.alice, &format!("{o}:count"), "").await;
        assert_blocked(n, &fx.delete_refusing(&fx.alice, &o).await, &[v]);
        assert_eq!(fx.purges.load(Ordering::SeqCst), 0, "[{n}] no backend value was purged");
        assert!(fx.exists(&o), "[{n}] the reference stays");
    }
}

// A deploy racing the refusing delete.

/// Park a first deploy just before it stores the record, send the refusing DELETE, release.
async fn refusing_delete_behind_a_deploy(n: &str, deploy_on: Arc<AppState>, fault: Arc<FaultStore>, fx: Fx, o: String) {
    let route = format!("{o}:go");
    let park = fault.park_next_put_deployment();
    let (st, tok, r2) = (deploy_on, fx.alice.clone(), route.clone());
    let deploy = tokio::spawn(async move { Fx::upload(&st, &tok, &r2, "").await });
    let p = park.clone();
    let reached = tokio::task::spawn_blocking(move || p.wait_reached(std::time::Duration::from_secs(30)));
    assert!(reached.await.expect("join"), "[{n}] the intercept fired: the deploy reached its store write");
    let (st, tok, obj) = (fx.st.clone(), fx.alice.clone(), o.clone());
    let delete =
        tokio::spawn(async move { Fx::send(&st, "DELETE", &format!("/act/{obj}{REFUSE}"), &tok, &[], None).await });
    // Only sensitivity depends on this wait: a delete that takes no lock gets time to run first.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    park.release();
    let deploy = deploy.await.expect("join deploy");
    assert_status(n, &deploy, StatusCode::CREATED);
    assert_blocked(n, &delete.await.expect("join delete"), std::slice::from_ref(&route));
    assert!(fx.exists(&o) && fx.record(&route).is_some(), "[{n}] object and verb stand");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusing_delete_behind_a_first_deploy_sees_it() {
    for b in backends() {
        let n = b.name;
        // Two PostgreSQL executors in one process are the two-node cell below.
        if n == "postgres" {
            continue;
        }
        let fx = Fx::new(b.store.clone());
        let o = fx.object("o").await;
        let (st, fault) = (fx.st.clone(), fx.fault.clone());
        refusing_delete_behind_a_deploy(n, st, fault, fx, o).await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn pg_two_nodes_a_refusing_delete_behind_a_first_deploy_sees_it() {
    let url = match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            assert!(std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(), "RESTACT_DATABASE_URL unset");
            return;
        }
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let (_pgs, fault_a, a, b) = pg_two_nodes(&url);
    let mut fx = Fx::new(Arc::new(crate::store::MemStore::new()));
    fx.st = b;
    let o = fx.p("o");
    let r = Fx::send(&a, "PUT", &format!("/act/{o}"), &fx.alice, &[], Some(("application/json", b"{}".to_vec()))).await;
    assert!(r.status.is_success(), "setup: {}", r.text);
    refusing_delete_behind_a_deploy("postgres", a, fault_a, fx, o).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_and_a_refusing_delete_never_both_succeed() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for i in 0..20u64 {
            let o = fx.object(&format!("race{i}")).await;
            let route = format!("{o}:go");
            let (st, tok, r2) = (fx.st.clone(), fx.alice.clone(), route.clone());
            let deploy = tokio::spawn(async move { Fx::upload(&st, &tok, &r2, "").await });
            tokio::time::sleep(std::time::Duration::from_micros(i * 100)).await;
            let delete = fx.delete_refusing(&fx.alice, &o).await;
            let deploy = deploy.await.expect("join deploy");
            let pair = (deploy.status.as_u16(), delete.status.as_u16());
            assert!(
                matches!(pair, (201, 409) | (409, 204)),
                "[{n}] round {i}: deploy, delete = {pair:?} {}",
                delete.text
            );
            assert_eq!(fx.exists(&o), fx.record(&route).is_some(), "[{n}] round {i}: a verb without its object");
        }
    }
}

// Discovery and schema.

#[tokio::test(flavor = "multi_thread")]
async fn discovery_advertises_the_refusing_delete_in_both_binding_modes() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone());
        for (mode, st) in [("strict", &fx.st), ("implicit", &fx.imp)] {
            let d = Fx::send(st, "GET", "/.well-known/restact", &fx.alice, &[], None).await;
            assert_status(n, &d, StatusCode::OK);
            let features = d.json["service"]["features"].as_array().expect("features");
            assert!(features.iter().any(|f| f == "delete-refuse-cascade"), "[{n}] {mode}: {features:?}");
        }
    }
}

#[test]
fn the_schema_declares_the_refusing_delete_token() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(tokens.iter().any(|t| t == "delete-refuse-cascade"), "featureToken lacks delete-refuse-cascade");
}
