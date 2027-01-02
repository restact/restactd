//! Data-property declarations of two verbs whose patterns overlap (PUT :verb/props), the operator's
//! line for an accepted overlap, and the `propertyOverlaps` member of GET :verb/history.
//! Patterns overlap when they have as many segments and each position is equal or a wildcard. The
//! owner of a rule is the owner of the verb that carries it.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::store::Store;
use crate::telemetry::facade::TARGET_MGMT;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::grants_tests::{backends, token, uniq, Backend, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

#[path = "property_max_bytes_overlap_tests.rs"]
mod max_bytes;

const HI: &str = "hi-owner-q7";
const LO: &str = "lo-owner-q7";
const THIRD: &str = "third-owner-q7";
const ACL_MARK: &str = "acl-mark-q7";
const DEFAULT_MARK: &str = "default-mark-q7";

struct R {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    json: Value,
}

impl R {
    fn warned(&self) -> bool {
        self.headers
            .get_all("restact-warning")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|m| m.trim() == "property-overlap")
    }
}

/// One host and one object namespace; every name is unique, so a shared database does not mix cells.
struct W {
    st: Arc<AppState>,
    ns: String,
    ctx: String,
    /// Holds the backend's temporary directory.
    _backend: Option<Backend>,
}

fn host(store: Arc<dyn Store>, binding: ObjectBinding) -> Arc<AppState> {
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let st = crate::tests::http_tests::mk_state_bound(exec, Some(SECRET.to_vec()), Default::default(), binding);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

fn worlds(binding: ObjectBinding) -> Vec<W> {
    backends()
        .into_iter()
        .map(|be| W {
            st: host(be.store.clone(), binding),
            ns: uniq("po").replace('-', ""),
            ctx: format!("{}/{binding:?}", be.name),
            _backend: Some(be),
        })
        .collect()
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

fn name(n: &str) -> String {
    uniq(n).replace('-', "_")
}

fn rule(n: &str) -> Value {
    json!({"name": n})
}

fn shared(n: &str) -> Value {
    json!({"name": n, "scope": "shared"})
}

fn marked(n: &str) -> Value {
    json!({"name": n, "default": DEFAULT_MARK, "acl": {"read": [format!("sub:{ACL_MARK}")], "write": ["owner"]}})
}

impl W {
    async fn req(&self, who: &str, method: &str, uri: &str, ct: &str, body: Vec<u8>) -> R {
        let mut req = Request::builder()
            .method(method)
            .uri(enc(uri))
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, ct);
        // An empty name sends no credential.
        if !who.is_empty() {
            req = req.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
        }
        let req = req.body(Body::from(body)).expect("request");
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        R { status, headers, text, json }
    }

    async fn put_json(&self, who: &str, uri: &str, v: Value) -> R {
        self.req(who, "PUT", uri, "application/json", v.to_string().into_bytes()).await
    }

    async fn get(&self, who: &str, uri: &str) -> R {
        self.req(who, "GET", uri, "application/json", Vec::new()).await
    }

    /// `owner` creates the object `path`, letting every subject in `writers` write it.
    async fn object(&self, owner: &str, path: &str, writers: &[&str]) {
        let mut write = vec!["owner".to_string()];
        write.extend(writers.iter().map(|w| format!("sub:{w}")));
        let body = json!({"$policy": {"read": ["public"], "write": write, "delete": ["owner"]}});
        let r = self.put_json(owner, &format!("/act/{path}"), body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup object {path}: {}", self.ctx, r.text);
    }

    async fn deploy(&self, who: &str, route: &str) {
        let uri = format!("/act/modules?verb={route}&kind=action");
        let wasm = crate::tests::link_at_deploy_tests::verb_component("");
        let r = self.req(who, "POST", &uri, "application/wasm", wasm).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup deploy {route}: {}", self.ctx, r.text);
    }

    async fn policy(&self, owner: &str, route: &str, body: Value) {
        let r = self.put_json(owner, &format!("/act/{route}/policy"), body).await;
        assert!(r.status.is_success(), "[{}] setup policy {route}: {} {}", self.ctx, r.status, r.text);
    }

    async fn props(&self, who: &str, route: &str, decls: Vec<Value>) -> R {
        self.put_json(who, &format!("/act/{route}/props"), json!({"dataProperties": decls})).await
    }

    /// A save that must be accepted, as setup.
    async fn saved(&self, who: &str, route: &str, decls: Vec<Value>) -> R {
        let r = self.props(who, route, decls).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] setup props {route}: {}", self.ctx, r.text);
        r
    }

    fn stored(&self, route: &str) -> Vec<String> {
        let rec = self.st.store.deployment(route).expect("store read").expect("stored verb");
        rec.data_properties.iter().map(|p| p.name.clone()).collect()
    }

    async fn etag(&self, who: &str, route: &str) -> String {
        let r = self.get(who, &format!("/act/{route}/props")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] props of {route}: {}", self.ctx, r.text);
        r.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).expect("props etag").to_string()
    }

    /// The `propertyOverlaps` member of the history, `None` when left out.
    async fn overlaps(&self, who: &str, route: &str) -> Option<Value> {
        let r = self.get(who, &format!("/act/{route}/history")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] history of {route}: {}", self.ctx, r.text);
        r.json.get("propertyOverlaps").cloned()
    }

    /// HI owns `ns`, LO owns `ns/sub`: HI's `ns/{id}:hi` and LO's `ns/sub:lo` overlap, HI the higher.
    async fn tree(&self) -> (String, String) {
        let ns = &self.ns;
        self.object(HI, ns, &[LO]).await;
        self.object(LO, &format!("{ns}/sub"), &[]).await;
        let (hi, lo) = (format!("{ns}/{{id}}:hi"), format!("{ns}/sub:lo"));
        self.deploy(HI, &hi).await;
        self.deploy(LO, &lo).await;
        self.policy(HI, &hi, json!({"read": ["public"]})).await;
        self.policy(LO, &lo, json!({"read": ["public"]})).await;
        (hi, lo)
    }

    fn refused(&self, r: &R, what: &str) {
        assert_eq!(r.status, StatusCode::CONFLICT, "[{}] {what} must be refused: {}", self.ctx, r.text);
        assert_eq!(r.json["restact_code"], "conflict", "[{}] {what}: {}", self.ctx, r.text);
    }

    fn accepted_with_warning(&self, r: &R, what: &str) {
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {what} must be accepted: {}", self.ctx, r.text);
        assert!(r.warned(), "[{}] {what}: no property-overlap member in Restact-Warning: {:?}", self.ctx, r.headers);
    }

    fn accepted_quietly(&self, r: &R, what: &str) {
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {what} must be accepted: {}", self.ctx, r.text);
        assert!(!r.warned(), "[{}] {what}: property-overlap on a save with no overlap: {:?}", self.ctx, r.headers);
    }
}

// ---- who may save -----------------------------------------------------------------------------------------

async fn a_lower_owners_rule_over_a_higher_owners_is_409() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(HI, &hi, vec![rule(&n)]).await;
        w.refused(&w.props(LO, &lo, vec![rule(&n)]).await, "the lower owner's later rule");
        assert!(w.stored(&lo).is_empty(), "[{}] a refused save stores nothing", w.ctx);
    }
}

async fn a_higher_owners_later_rule_is_accepted_with_the_warning() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![rule(&n)]).await;
        w.accepted_with_warning(&w.props(HI, &hi, vec![rule(&n)]).await, "the higher owner's later rule");
        assert_eq!(w.stored(&hi), vec![n], "[{}] stored", w.ctx);
    }
}

async fn two_instance_rules_of_one_owner_are_accepted_with_the_warning() {
    for w in worlds(ObjectBinding::Strict) {
        let ns = w.ns.clone();
        w.object(HI, &ns, &[]).await;
        w.object(HI, &format!("{ns}/sub"), &[]).await;
        let (a, b) = (format!("{ns}/{{id}}:a"), format!("{ns}/sub:b"));
        w.deploy(HI, &a).await;
        w.deploy(HI, &b).await;
        let n = name("r");
        w.saved(HI, &a, vec![rule(&n)]).await;
        w.accepted_with_warning(&w.props(HI, &b, vec![rule(&n)]).await, "the same owner's second rule");
    }
}

async fn one_owners_two_rules_need_no_object_on_the_shared_path() {
    for open in [false, true] {
        for mut w in worlds(ObjectBinding::Implicit) {
            let who = if open { "" } else { HI };
            if open {
                let mut st = Arc::try_unwrap(w.st).unwrap_or_else(|_| panic!("state already shared"));
                st.jwt_secret = None;
                w.st = Arc::new(st);
            }
            let ns = w.ns.clone();
            let (a, b) = (format!("{ns}/{{id}}:a"), format!("{ns}/sub:b"));
            w.deploy(who, &a).await;
            w.deploy(who, &b).await;
            let n = name("r");
            w.saved(who, &a, vec![rule(&n)]).await;
            w.accepted_with_warning(&w.props(who, &b, vec![rule(&n)]).await, "the same owner's second rule");
        }
    }
}

async fn an_owners_instance_rule_over_its_own_shared_one_is_accepted_with_the_warning() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let (a, b) = (format!("{ns}/{{id}}:a"), format!("{ns}/sub:b"));
        w.deploy(HI, &a).await;
        w.deploy(HI, &b).await;
        let n = name("r");
        w.saved(HI, &a, vec![shared(&n)]).await;
        w.accepted_with_warning(&w.props(HI, &b, vec![rule(&n)]).await, "an instance rule over its own shared one");
    }
}

async fn the_owner_of_a_rule_is_the_verbs_owner_not_the_sender() {
    for w in worlds(ObjectBinding::Implicit) {
        let (hi, lo) = w.tree().await;
        w.policy(LO, &lo, json!({"write": ["owner", format!("sub:{HI}")]})).await;
        w.policy(HI, &hi, json!({"write": ["owner", format!("sub:{LO}")]})).await;
        let n = name("r");
        w.saved(HI, &hi, vec![rule(&n)]).await;
        w.refused(&w.props(HI, &lo, vec![rule(&n)]).await, "the higher owner sending the lower owner's rule");
        let m = name("r");
        w.saved(LO, &lo, vec![rule(&m)]).await;
        w.accepted_with_warning(
            &w.props(LO, &hi, vec![rule(&n), rule(&m)]).await,
            "the lower owner sending the higher owner's rule",
        );
    }
}

async fn the_higher_owner_is_found_from_the_top_of_the_shared_path() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        w.object(HI, &ns, &[LO]).await;
        w.object(LO, &format!("{ns}/m"), &[]).await;
        let (hi, lo) = (format!("{ns}/m/{{id}}:hi"), format!("{ns}/m/x:lo"));
        w.deploy(HI, &hi).await;
        w.deploy(LO, &lo).await;
        let (n, m) = (name("r"), name("r"));
        w.saved(HI, &hi, vec![rule(&n)]).await;
        w.refused(&w.props(LO, &lo, vec![rule(&n)]).await, "the owner of the deeper object, later");
        w.saved(LO, &lo, vec![rule(&m)]).await;
        w.accepted_with_warning(&w.props(HI, &hi, vec![rule(&n), rule(&m)]).await, "the owner of the top, later");
    }
}

async fn an_object_of_a_third_owner_on_the_shared_path_is_passed_over() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        w.object(THIRD, &ns, &[LO]).await;
        w.object(LO, &format!("{ns}/m"), &[]).await;
        let (hi, lo) = (format!("{ns}/m/{{id}}:hi"), format!("{ns}/m/x:lo"));
        w.deploy(HI, &hi).await;
        w.deploy(LO, &lo).await;
        let (n, m) = (name("r"), name("r"));
        w.saved(LO, &lo, vec![rule(&n)]).await;
        w.refused(&w.props(HI, &hi, vec![rule(&n)]).await, "an owner of nothing on the path, later");
        w.saved(HI, &hi, vec![rule(&m)]).await;
        w.accepted_with_warning(&w.props(LO, &lo, vec![rule(&n), rule(&m)]).await, "the owner on the path, later");
    }
}

async fn with_neither_owner_on_the_shared_path_the_later_save_is_409() {
    for w in worlds(ObjectBinding::Implicit) {
        for third_owns_the_top in [false, true] {
            let ns = format!("{}{}", w.ns, u8::from(third_owns_the_top));
            if third_owns_the_top {
                w.object(THIRD, &ns, &[]).await;
            }
            let (a, b) = (format!("{ns}/{{id}}:a"), format!("{ns}/x:b"));
            w.deploy(HI, &a).await;
            w.deploy(LO, &b).await;
            let (n, m) = (name("r"), name("r"));
            w.saved(HI, &a, vec![rule(&n)]).await;
            w.refused(&w.props(LO, &b, vec![rule(&n)]).await, "the later save");
            w.saved(LO, &b, vec![rule(&m)]).await;
            w.refused(&w.props(HI, &a, vec![rule(&n), rule(&m)]).await, "the later save, the other way round");
        }
    }
}

async fn a_shared_rule_over_any_overlapping_declaration_is_409() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![rule(&n)]).await;
        w.refused(&w.props(HI, &hi, vec![shared(&n)]).await, "the higher owner's shared rule");

        let n = name("r");
        w.saved(HI, &hi, vec![rule(&n)]).await;
        w.refused(&w.props(LO, &lo, vec![shared(&n)]).await, "the lower owner's shared rule");

        let ns = w.ns.clone();
        let (a, b) = (format!("{ns}/{{id}}:mine"), format!("{ns}/other:mine2"));
        w.object(HI, &format!("{ns}/other"), &[]).await;
        w.deploy(HI, &a).await;
        w.deploy(HI, &b).await;
        for first in [rule as fn(&str) -> Value, shared] {
            let n = name("r");
            w.saved(HI, &a, vec![first(&n)]).await;
            w.refused(&w.props(HI, &b, vec![shared(&n)]).await, "the same owner's shared rule");
            assert!(w.stored(&b).is_empty(), "[{}] a refused save stores nothing", w.ctx);
        }
    }
}

async fn the_higher_owners_instance_rule_over_a_lower_shared_one_is_accepted_with_the_warning() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![shared(&n)]).await;
        w.accepted_with_warning(&w.props(HI, &hi, vec![rule(&n)]).await, "an instance rule over a lower shared one");
    }
}

/// Guard.
async fn the_same_pattern_on_another_verb_is_409_whoever_owns_it() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let (a, mine, theirs) = (format!("{ns}/{{id}}:a"), format!("{ns}/{{x}}:mine"), format!("{ns}/{{y}}:theirs"));
        w.object(HI, &ns, &[LO]).await;
        w.deploy(HI, &a).await;
        w.deploy(HI, &mine).await;
        w.deploy(LO, &theirs).await;
        let n = name("r");
        w.saved(HI, &a, vec![rule(&n)]).await;
        w.refused(&w.props(HI, &format!("{ns}/{{id}}:mine"), vec![rule(&n)]).await, "the same owner");
        w.refused(&w.props(LO, &format!("{ns}/{{id}}:theirs"), vec![rule(&n)]).await, "another owner");
    }
}

async fn a_refused_save_stores_nothing_and_names_every_refused_name() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let same = format!("{}/sub:same", w.ns);
        w.deploy(LO, &same).await;
        let (a, b, c) = (name("over_a"), name("over_b"), name("same_c"));
        let (kept, fresh) = (name("kept"), name("fresh"));
        w.saved(HI, &hi, vec![rule(&a), rule(&b)]).await;
        w.saved(LO, &same, vec![rule(&c)]).await;
        w.saved(LO, &lo, vec![rule(&kept)]).await;
        let before = w.etag(LO, &lo).await;
        let r = w.props(LO, &lo, vec![rule(&fresh), rule(&a), rule(&c), rule(&b)]).await;
        w.refused(&r, "a mix of good and refused names");
        let detail = r.json["detail"].as_str().unwrap_or("");
        for n in [&a, &b, &c] {
            assert!(detail.contains(n.as_str()), "[{}] the detail misses refused name {n}: {detail}", w.ctx);
        }
        assert!(!detail.contains(&fresh), "[{}] the detail lists a name that is not refused: {detail}", w.ctx);
        assert_eq!(w.stored(&lo), vec![kept], "[{}] the stored declarations stay", w.ctx);
        assert_eq!(w.etag(LO, &lo).await, before, "[{}] the props ETag stays", w.ctx);
    }
}

async fn an_unchanged_entry_is_not_checked_again_and_a_changed_one_is() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let (n, other) = (name("r"), name("other"));
        w.saved(LO, &lo, vec![rule(&n)]).await;
        w.saved(HI, &hi, vec![rule(&n)]).await;
        let r = w.props(LO, &lo, vec![rule(&n), rule(&other)]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] the other name changes: {}", w.ctx, r.text);
        let changed = json!({"name": n, "type": "string"});
        w.refused(&w.props(LO, &lo, vec![changed, rule(&other)]).await, "a change to the overlapping entry");
        let r = w.get(LO, &format!("/act/{lo}/props")).await;
        assert!(!r.text.contains("\"type\""), "[{}] the entry is unchanged: {}", w.ctx, r.text);
        w.saved(LO, &lo, vec![rule(&other)]).await;
        w.refused(&w.props(LO, &lo, vec![rule(&n), rule(&other)]).await, "adding the entry back");
    }
}

async fn the_refusal_names_the_other_route_only_to_a_reader_and_nothing_of_its_owner() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let same = format!("{}/sub:hiddenSame", w.ns);
        w.deploy(LO, &same).await;
        let shown = format!("{}/{{id}}:shownRule", w.ns);
        w.deploy(HI, &shown).await;
        w.policy(HI, &shown, json!({"read": ["public"]})).await;
        w.policy(HI, &hi, json!({"read": ["owner"]})).await;
        let (n, m) = (name("r"), name("r"));
        w.saved(HI, &hi, vec![marked(&n)]).await;
        w.saved(HI, &shown, vec![marked(&m)]).await;

        let r = w.props(LO, &lo, vec![rule(&n)]).await;
        w.refused(&r, "over a rule the caller may not read");
        for hidden in [hi.as_str(), ":hi", "'hi'", HI, ACL_MARK, DEFAULT_MARK] {
            assert!(!r.text.contains(hidden), "[{}] the refusal tells {hidden}: {}", w.ctx, r.text);
        }

        let r = w.props(LO, &lo, vec![rule(&m)]).await;
        w.refused(&r, "over a rule the caller may read");
        assert!(r.text.contains(&shown), "[{}] the refusal names the readable route: {}", w.ctx, r.text);
        for hidden in [HI, ACL_MARK, DEFAULT_MARK] {
            assert!(!r.text.contains(hidden), "[{}] the refusal tells {hidden}: {}", w.ctx, r.text);
        }
    }
}

async fn a_same_pattern_refusal_does_not_name_a_verb_the_caller_may_not_read() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let (a, b) = (format!("{ns}/{{id}}:hiddenOne"), format!("{ns}/{{id}}:other"));
        w.deploy(HI, &a).await;
        w.deploy(LO, &b).await;
        w.policy(HI, &a, json!({"read": ["owner"]})).await;
        let n = name("r");
        w.saved(HI, &a, vec![marked(&n)]).await;
        let r = w.props(LO, &b, vec![rule(&n)]).await;
        w.refused(&r, "the same pattern");
        for hidden in ["hiddenOne", HI, ACL_MARK, DEFAULT_MARK] {
            assert!(!r.text.contains(hidden), "[{}] the refusal tells {hidden}: {}", w.ctx, r.text);
        }
    }
}

/// Guard.
async fn rules_that_do_not_overlap_are_accepted_without_the_warning() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let (a, deeper, x, y) =
            (format!("{ns}:a"), format!("{ns}/{{id}}:deeper"), format!("{ns}/x:x"), format!("{ns}/y:y"));
        let any = format!("{ns}/{{id}}:any");
        w.object(HI, &ns, &[LO]).await;
        w.deploy(HI, &a).await;
        w.deploy(LO, &deeper).await;
        w.deploy(HI, &x).await;
        w.deploy(LO, &y).await;
        w.deploy(LO, &any).await;
        let n = name("r");
        w.accepted_quietly(&w.props(HI, &a, vec![rule(&n)]).await, "the first rule");
        w.accepted_quietly(&w.props(LO, &deeper, vec![rule(&n)]).await, "another depth");
        let m = name("r");
        w.accepted_quietly(&w.props(HI, &x, vec![rule(&m)]).await, "one literal");
        w.accepted_quietly(&w.props(LO, &y, vec![rule(&m)]).await, "another literal at the same position");
        let k = name("r");
        w.accepted_quietly(&w.props(LO, &any, vec![rule(&k)]).await, "another name");
    }
}

async fn a_store_fault_reading_the_object_owners_is_503_and_stores_nothing() {
    for be in backends() {
        let fs = crate::tests::fault_store_tests::FaultStore::new(be.store.clone());
        let w = W {
            st: host(fs.clone(), ObjectBinding::Implicit),
            ns: uniq("po").replace('-', ""),
            ctx: be.name.to_string(),
            _backend: None,
        };
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(HI, &hi, vec![rule(&n)]).await;
        fs.fail_get_attrs(&w.ns);
        let r = w.props(LO, &lo, vec![rule(&n)]).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{}] unreadable owners: {}", w.ctx, r.text);
        assert!(fs.injected() > 0, "[{}] the owner read never ran (intercept did not fire)", w.ctx);
        fs.heal();
        assert!(w.stored(&lo).is_empty(), "[{}] nothing was written", w.ctx);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_rule_save_cases() {
    crate::tests::test_support::run_async_cases!(
        a_lower_owners_rule_over_a_higher_owners_is_409,
        a_higher_owners_later_rule_is_accepted_with_the_warning,
        two_instance_rules_of_one_owner_are_accepted_with_the_warning,
        one_owners_two_rules_need_no_object_on_the_shared_path,
        an_owners_instance_rule_over_its_own_shared_one_is_accepted_with_the_warning,
        the_owner_of_a_rule_is_the_verbs_owner_not_the_sender,
        the_higher_owner_is_found_from_the_top_of_the_shared_path,
        an_object_of_a_third_owner_on_the_shared_path_is_passed_over,
        with_neither_owner_on_the_shared_path_the_later_save_is_409,
        a_shared_rule_over_any_overlapping_declaration_is_409,
        the_higher_owners_instance_rule_over_a_lower_shared_one_is_accepted_with_the_warning,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_rule_refusal_cases() {
    crate::tests::test_support::run_async_cases!(
        the_same_pattern_on_another_verb_is_409_whoever_owns_it,
        a_refused_save_stores_nothing_and_names_every_refused_name,
        an_unchanged_entry_is_not_checked_again_and_a_changed_one_is,
        the_refusal_names_the_other_route_only_to_a_reader_and_nothing_of_its_owner,
        a_same_pattern_refusal_does_not_name_a_verb_the_caller_may_not_read,
        rules_that_do_not_overlap_are_accepted_without_the_warning,
        a_store_fault_reading_the_object_owners_is_503_and_stores_nothing,
        a_long_refusal_lists_names_and_routes_up_to_their_bounds,
    );
}

/// The `a, b and N more` list after `lead`, as the items shown and N.
fn counted(detail: &str, lead: &str) -> (usize, usize, usize) {
    let tail = detail.split_once(lead).map(|(_, t)| t).unwrap_or_default();
    let list = tail.split(';').next().unwrap_or_default();
    let (shown, more) = list.rsplit_once(" and ").expect("a counted list");
    let more = more.strip_suffix(" more").and_then(|m| m.parse().ok()).expect("a count");
    (shown.split(", ").count(), more, shown.len())
}

async fn a_long_refusal_lists_names_and_routes_up_to_their_bounds() {
    for w in worlds(ObjectBinding::Implicit) {
        let (hi, lo) = w.tree().await;
        let names: Vec<String> = (0..200).map(|i| format!("p{i:03}{}", "x".repeat(36))).collect();
        let (bulk, rest) = names.split_at(191);
        w.saved(HI, &hi, rules(bulk)).await;
        for (i, n) in rest.iter().enumerate() {
            let route = format!("{}/{{id}}:v{i}{}", w.ns, "a".repeat(100));
            w.deploy(HI, &route).await;
            w.policy(HI, &route, json!({"read": ["public"]})).await;
            w.saved(HI, &route, vec![rule(n)]).await;
        }
        let r = w.props(LO, &lo, rules(&names)).await;
        w.refused(&r, "names covered above");
        let detail = r.json["detail"].as_str().unwrap_or_default();
        let (shown, more, bytes) = counted(detail, "already covers ");
        assert_eq!(shown + more, names.len(), "[{}] names", w.ctx);
        assert!(bytes <= 4096, "[{}] {bytes} bytes of names", w.ctx);
        let (shown, more, bytes) = counted(detail, "declared by ");
        assert_eq!(shown + more, rest.len() + 1, "[{}] routes", w.ctx);
        assert!(bytes <= 1024, "[{}] {bytes} bytes of routes", w.ctx);
    }
}

// ---- the operator's line ----------------------------------------------------------------------------------

/// The management-target events naming `needle`, each as all its fields in one string.
fn lines(layer: &CaptureLayer, needle: &str) -> Vec<String> {
    layer
        .events()
        .iter()
        .filter(|e| e.target == TARGET_MGMT)
        .map(|e| e.fields.values().cloned().collect::<Vec<_>>().join(" "))
        .filter(|l| l.contains(needle))
        .collect()
}

fn capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    use tracing_subscriber::layer::SubscriberExt;
    let layer = CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    (layer, guard)
}

async fn an_accepted_overlapping_save_logs_one_line_with_routes_and_names_only() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let second = format!("{}/sub:lo2", w.ns);
        w.deploy(LO, &second).await;
        let (n, m) = (name("first"), name("second"));
        w.saved(LO, &lo, vec![marked(&n)]).await;
        w.saved(LO, &second, vec![marked(&m)]).await;
        let (layer, guard) = capture();
        w.saved(HI, &hi, vec![marked(&n), marked(&m)]).await;
        drop(guard);
        let got = lines(&layer, &n);
        assert_eq!(got.len(), 1, "[{}] one operator line for the save: {got:?}", w.ctx);
        for part in [&hi, &lo, &second, &n, &m] {
            assert!(got[0].contains(part.as_str()), "[{}] the line misses {part}: {}", w.ctx, got[0]);
        }
        for hidden in [HI, LO, ACL_MARK, DEFAULT_MARK] {
            assert!(!got[0].contains(hidden), "[{}] the line holds {hidden}: {}", w.ctx, got[0]);
        }
    }
}

async fn saving_an_unchanged_overlapping_entry_again_warns_and_logs() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("first");
        w.saved(LO, &lo, vec![rule(&n)]).await;
        w.saved(HI, &hi, vec![rule(&n)]).await;
        let (layer, guard) = capture();
        let r = w.props(LO, &lo, vec![rule(&n)]).await;
        drop(guard);
        w.accepted_with_warning(&r, "the unchanged entry");
        let got = lines(&layer, &n);
        assert_eq!(got.len(), 1, "[{}] one operator line for the save: {got:?}", w.ctx);
        assert!(got[0].contains(hi.as_str()), "[{}] the line misses {hi}: {}", w.ctx, got[0]);
    }
}

/// Guard.
async fn a_save_without_overlap_logs_no_line() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, _) = w.tree().await;
        let n = name("first");
        let (layer, guard) = capture();
        w.saved(HI, &hi, vec![rule(&n)]).await;
        drop(guard);
        let got = lines(&layer, &n);
        assert!(got.is_empty(), "[{}] a line for a save without overlap: {got:?}", w.ctx);
    }
}

async fn a_long_log_line_counts_the_routes_and_names_left_out() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        w.object(HI, &ns, &[LO]).await;
        let hi = format!("{ns}/{{id}}:hi");
        w.deploy(HI, &hi).await;
        let tag = name("first");
        let names: Vec<String> = (0..20).map(|i| format!("{tag}{i:02}")).collect();
        let (bulk, rest) = names.split_at(11);
        for (i, decls) in std::iter::once(bulk).chain(rest.iter().map(std::slice::from_ref)).enumerate() {
            let route = format!("{ns}/s{i}:lo");
            w.deploy(LO, &route).await;
            w.saved(LO, &route, rules(decls)).await;
        }
        let (layer, guard) = capture();
        w.saved(HI, &hi, rules(&names)).await;
        drop(guard);
        let got = lines(&layer, &tag);
        assert_eq!(got.len(), 1, "[{}] one operator line for the save: {got:?}", w.ctx);
        let listed =
            |field: &str| got[0].split_once(field).map(|(_, t)| t.split(' ').next().unwrap_or_default().to_string());
        for (field, more) in [("others=", ",+2"), ("properties=", ",+4")] {
            let list = listed(field).unwrap_or_default();
            assert!(list.ends_with(more), "[{}] {field}{list} must end {more}", w.ctx);
        }
    }
}

#[test]
fn overlapping_rule_log_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        an_accepted_overlapping_save_logs_one_line_with_routes_and_names_only,
        saving_an_unchanged_overlapping_entry_again_warns_and_logs,
        a_save_without_overlap_logs_no_line,
        a_long_log_line_counts_the_routes_and_names_left_out,
    );
}

// ---- the list in :verb/history ----------------------------------------------------------------------------

fn entry(n: &str, kind: &str, route: Option<&str>) -> Value {
    match route {
        Some(r) => json!({"name": n, "kind": kind, "route": r}),
        None => json!({"name": n, "kind": kind}),
    }
}

fn unordered(v: Option<Value>) -> Vec<String> {
    let mut out: Vec<String> =
        v.and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().map(Value::to_string).collect();
    out.sort();
    out
}

async fn both_verbs_of_an_overlapping_pair_list_it() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![marked(&n)]).await;
        w.saved(HI, &hi, vec![marked(&n)]).await;
        assert_eq!(w.overlaps(HI, &hi).await, Some(json!([entry(&n, "same-level", Some(&lo))])), "[{}] later", w.ctx);
        assert_eq!(w.overlaps(LO, &lo).await, Some(json!([entry(&n, "same-level", Some(&hi))])), "[{}] first", w.ctx);
        for (who, route, other) in [(HI, &hi, LO), (LO, &lo, HI)] {
            let listed = w.overlaps(who, route).await.map(|v| v.to_string()).unwrap_or_default();
            for hidden in [other, ACL_MARK, DEFAULT_MARK] {
                assert!(!listed.contains(hidden), "[{}] the list of {route} holds {hidden}: {listed}", w.ctx);
            }
        }
    }
}

async fn a_shared_rule_under_an_instance_one_is_listed_as_instance_over_shared() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![shared(&n)]).await;
        w.saved(HI, &hi, vec![rule(&n)]).await;
        assert_eq!(
            w.overlaps(LO, &lo).await,
            Some(json!([entry(&n, "instance-over-shared", Some(&hi))])),
            "[{}] the shared side",
            w.ctx
        );
        assert_eq!(
            w.overlaps(HI, &hi).await,
            Some(json!([entry(&n, "same-level", Some(&lo))])),
            "[{}] the instance side",
            w.ctx
        );
    }
}

async fn a_deeper_overlapping_rule_is_listed_and_a_shallower_one_is_not() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let (top, under, off) = (format!("{ns}/sub:top"), format!("{ns}/{{id}}/x:under"), format!("{ns}/other/y:off"));
        w.object(HI, &ns, &[]).await;
        for route in [&top, &under, &off] {
            w.deploy(HI, route).await;
        }
        let n = name("r");
        w.saved(HI, &top, vec![rule(&n)]).await;
        w.saved(HI, &under, vec![rule(&n)]).await;
        w.saved(HI, &off, vec![rule(&n)]).await;
        assert_eq!(w.overlaps(HI, &top).await, Some(json!([entry(&n, "deeper", Some(&under))])), "[{}]", w.ctx);
        assert_eq!(w.overlaps(HI, &under).await, None, "[{}] a shallower rule is not listed", w.ctx);
    }
}

async fn hidden_verbs_collapse_to_one_entry_without_a_route() {
    for w in worlds(ObjectBinding::Strict) {
        let ns = w.ns.clone();
        let (hi, _) = w.tree().await;
        let (one, two) = (format!("{ns}/s1:one"), format!("{ns}/s2:two"));
        let n = name("r");
        for (path, route) in [("s1", &one), ("s2", &two)] {
            w.object(LO, &format!("{ns}/{path}"), &[]).await;
            w.deploy(LO, route).await;
            w.policy(LO, route, json!({"read": ["owner"]})).await;
            w.saved(LO, route, vec![rule(&n)]).await;
        }
        w.saved(HI, &hi, vec![rule(&n)]).await;
        assert_eq!(w.overlaps(HI, &hi).await, Some(json!([entry(&n, "same-level", None)])), "[{}]", w.ctx);
        w.policy(LO, &two, json!({"read": ["public"]})).await;
        assert_eq!(
            unordered(w.overlaps(HI, &hi).await),
            unordered(Some(json!([entry(&n, "same-level", None), entry(&n, "same-level", Some(&two))]))),
            "[{}] the readable verb keeps its route",
            w.ctx
        );
    }
}

async fn an_entry_without_a_route_sorts_after_those_with_one() {
    for w in worlds(ObjectBinding::Strict) {
        let ns = w.ns.clone();
        let (hi, _) = w.tree().await;
        let (hidden, open) = (format!("{ns}/s1:one"), format!("{ns}/s2:two"));
        let n = name("r");
        for (path, route) in [("s1", &hidden), ("s2", &open)] {
            w.object(LO, &format!("{ns}/{path}"), &[]).await;
            w.deploy(LO, route).await;
            w.saved(LO, route, vec![rule(&n)]).await;
        }
        w.policy(LO, &hidden, json!({"read": ["owner"]})).await;
        w.policy(LO, &open, json!({"read": ["public"]})).await;
        w.saved(HI, &hi, vec![rule(&n)]).await;
        let want = json!([entry(&n, "same-level", Some(&open)), entry(&n, "same-level", None)]);
        assert_eq!(w.overlaps(HI, &hi).await, Some(want), "[{}]", w.ctx);
    }
}

async fn the_list_is_ordered_by_name_then_kind_then_route() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let (own, b, c, d) =
            (format!("{ns}/{{id}}:own"), format!("{ns}/bbb:b"), format!("{ns}/aaa:c"), format!("{ns}/aaa/x:d"));
        w.object(HI, &ns, &[]).await;
        for route in [&own, &b, &c, &d] {
            w.deploy(HI, route).await;
            w.policy(HI, route, json!({"read": ["public"]})).await;
        }
        let (a, z) = (name("aname"), name("zname"));
        w.saved(HI, &own, vec![rule(&z), rule(&a)]).await;
        w.saved(HI, &b, vec![rule(&z), rule(&a)]).await;
        w.saved(HI, &c, vec![rule(&a)]).await;
        w.saved(HI, &d, vec![rule(&a)]).await;
        let want = json!([
            entry(&a, "deeper", Some(&d)),
            entry(&a, "same-level", Some(&c)),
            entry(&a, "same-level", Some(&b)),
            entry(&z, "same-level", Some(&b)),
        ]);
        assert_eq!(w.overlaps(HI, &own).await, Some(want), "[{}]", w.ctx);
    }
}

async fn the_list_is_for_writers_and_a_route_for_a_writer_who_reads_the_other_verb() {
    for w in worlds(ObjectBinding::Implicit) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![rule(&n)]).await;
        w.saved(HI, &hi, vec![rule(&n)]).await;
        w.policy(LO, &lo, json!({"read": ["owner"]})).await;
        let r = w.get(THIRD, &format!("/act/{hi}/history")).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] a reader who may not write: {}", w.ctx, r.text);
        assert!(!r.text.contains("propertyOverlaps") && !r.text.contains(&n), "[{}] {}", w.ctx, r.text);
        w.policy(HI, &hi, json!({"write": ["owner", format!("sub:{THIRD}")]})).await;
        assert_eq!(
            w.overlaps(THIRD, &hi).await,
            Some(json!([entry(&n, "same-level", None)])),
            "[{}] a writer who may not read the other verb",
            w.ctx
        );
    }
}

/// Guard: nothing to list, and no other representation carries the member.
async fn the_member_is_left_out_of_an_empty_history_and_of_meta_and_props() {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let (n, m) = (name("r"), name("r"));
        w.saved(HI, &hi, vec![rule(&n)]).await;
        w.saved(LO, &lo, vec![rule(&m)]).await;
        assert_eq!(w.overlaps(HI, &hi).await, None, "[{}] nothing to list", w.ctx);
        w.saved(HI, &hi, vec![rule(&n), rule(&m)]).await;
        for doc in ["meta", "props"] {
            let r = w.get(HI, &format!("/act/{hi}/{doc}")).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] {doc}: {}", w.ctx, r.text);
            assert!(!r.text.contains("propertyOverlaps"), "[{}] {doc} carries the member: {}", w.ctx, r.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_rule_list_cases() {
    crate::tests::test_support::run_async_cases!(
        both_verbs_of_an_overlapping_pair_list_it,
        a_shared_rule_under_an_instance_one_is_listed_as_instance_over_shared,
        a_deeper_overlapping_rule_is_listed_and_a_shallower_one_is_not,
        hidden_verbs_collapse_to_one_entry_without_a_route,
        an_entry_without_a_route_sorts_after_those_with_one,
        the_list_is_ordered_by_name_then_kind_then_route,
        the_list_is_for_writers_and_a_route_for_a_writer_who_reads_the_other_verb,
        the_member_is_left_out_of_an_empty_history_and_of_meta_and_props,
    );
}

// ---- the bound on the list --------------------------------------------------------------------------------

/// The most entries the list holds.
const LIST_BOUND: usize = 256;

fn full_names() -> Vec<String> {
    (0..LIST_BOUND).map(|i| format!("n{i:03}")).collect()
}

fn rules(names: &[String]) -> Vec<Value> {
    names.iter().map(|n| rule(n)).collect()
}

impl W {
    async fn history(&self, who: &str, route: &str) -> Value {
        let r = self.get(who, &format!("/act/{route}/history")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] history of {route}: {}", self.ctx, r.text);
        r.json
    }

    /// On HI's `ns`: HI saves every name on `ns/{id}:own`, then `peer_names` on `ns/aaa:peer`.
    async fn own_and_peer(&self, names: &[String], peer_names: &[String]) -> (String, String) {
        let ns = &self.ns;
        let (own, peer) = (format!("{ns}/{{id}}:own"), format!("{ns}/aaa:peer"));
        for route in [&own, &peer] {
            self.deploy(HI, route).await;
            self.policy(HI, route, json!({"read": ["public"]})).await;
        }
        self.saved(HI, &own, rules(names)).await;
        self.saved(HI, &peer, rules(peer_names)).await;
        (own, peer)
    }

    fn assert_list(&self, body: &Value, want: &[Value], truncated: bool) {
        let got = body["propertyOverlaps"].as_array().cloned().unwrap_or_default();
        let differs = got.iter().zip(want).position(|(g, w)| g != w);
        assert!(
            got == want,
            "[{}] {} entries, {} wanted, first difference at {differs:?}, last {:?}",
            self.ctx,
            got.len(),
            want.len(),
            got.last()
        );
        let marker = body.get("propertyOverlapsTruncated");
        assert_eq!(marker, truncated.then_some(&Value::Bool(true)), "[{}] the marker", self.ctx);
    }
}

async fn a_history_of_256_entries_lists_them_all_with_no_truncated_member() {
    for w in worlds(ObjectBinding::Implicit) {
        let names = full_names();
        w.object(HI, &w.ns, &[]).await;
        let (own, peer) = w.own_and_peer(&names, &names).await;
        let want: Vec<Value> = names.iter().map(|n| entry(n, "same-level", Some(&peer))).collect();
        w.assert_list(&w.history(HI, &own).await, &want, false);
    }
}

async fn a_history_of_257_entries_lists_the_first_256_and_says_truncated() {
    for w in worlds(ObjectBinding::Implicit) {
        let names = full_names();
        w.object(HI, &w.ns, &[]).await;
        let (own, peer) = w.own_and_peer(&names, &names).await;
        // The extra entry sorts second, so the entry left out is the last name's.
        let extra = format!("{}/bbb:extra", w.ns);
        w.deploy(HI, &extra).await;
        w.policy(HI, &extra, json!({"read": ["public"]})).await;
        w.saved(HI, &extra, vec![rule(&names[0])]).await;
        let mut want: Vec<Value> = names.iter().map(|n| entry(n, "same-level", Some(&peer))).collect();
        want.insert(1, entry(&names[0], "same-level", Some(&extra)));
        want.truncate(LIST_BOUND);
        w.assert_list(&w.history(HI, &own).await, &want, true);
    }
}

async fn entries_of_unreadable_verbs_collapse_before_the_bound() {
    for w in worlds(ObjectBinding::Implicit) {
        let ns = w.ns.clone();
        let names = full_names();
        let (last, open) = names.split_last().expect("names");
        w.object(HI, &ns, &[LO]).await;
        for path in ["s1", "s2"] {
            w.object(LO, &format!("{ns}/{path}"), &[]).await;
            let route = format!("{ns}/{path}:hidden");
            w.deploy(LO, &route).await;
            w.policy(LO, &route, json!({"read": ["owner"]})).await;
            w.saved(LO, &route, vec![rule(last)]).await;
        }
        let (own, peer) = w.own_and_peer(&names, open).await;
        let mut want: Vec<Value> = open.iter().map(|n| entry(n, "same-level", Some(&peer))).collect();
        want.push(entry(last, "same-level", None));
        w.assert_list(&w.history(HI, &own).await, &want, false);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_rule_list_bound_cases() {
    crate::tests::test_support::run_async_cases!(
        a_history_of_256_entries_lists_them_all_with_no_truncated_member,
        a_history_of_257_entries_lists_the_first_256_and_says_truncated,
        entries_of_unreadable_verbs_collapse_before_the_bound,
    );
}

// ---- against a native's rule ------------------------------------------------------------------------------

/// Hosts with a native at `ns/{id}:nat` declaring `n`. A native's owner owns no object.
fn worlds_with_native(n: &str) -> Vec<W> {
    backends()
        .into_iter()
        .map(|be| {
            let ns = uniq("po").replace('-', "");
            let exec = Arc::new(WasmtimeExecutor::new(be.store.clone()).expect("executor"));
            let mut spec = crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Function,
                crate::policy::Policy::default_for("anonymous"),
            );
            spec.data_properties = vec![crate::policy::PropertyDef {
                name: n.to_string(),
                scope: crate::policy::PropScope::Instance,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: crate::policy::PropAcl::default_acl(),
            }];
            exec.register_native_verb(&format!("{ns}/{{id}}:nat"), spec, Arc::new(|_| Ok(Vec::new())));
            let st = crate::tests::http_tests::mk_state_bound(
                exec,
                Some(SECRET.to_vec()),
                Default::default(),
                ObjectBinding::Implicit,
            );
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = be.store.clone();
            W { st: Arc::new(st), ns, ctx: format!("{}/native", be.name), _backend: Some(be) }
        })
        .collect()
}

async fn the_owner_of_an_object_above_saves_over_a_natives_rule_with_the_warning() {
    let n = name("r");
    for w in worlds_with_native(&n) {
        let ns = w.ns.clone();
        w.object(HI, &ns, &[]).await;
        let up = format!("{ns}/sub:up");
        w.deploy(HI, &up).await;
        w.accepted_with_warning(&w.props(HI, &up, vec![rule(&n)]).await, "the object owner's rule");
    }
}

async fn a_later_rule_over_a_natives_is_409_without_an_object_above_of_the_savers() {
    let n = name("r");
    for w in worlds_with_native(&n) {
        let up = format!("{}/sub:up", w.ns);
        w.deploy(HI, &up).await;
        w.refused(&w.props(HI, &up, vec![rule(&n)]).await, "a tie with a native");
        assert!(w.stored(&up).is_empty(), "[{}] a refused save stores nothing", w.ctx);
        let other = format!("{}/own:up", w.ns);
        w.object(HI, &w.ns, &[LO]).await;
        w.deploy(LO, &other).await;
        w.refused(&w.props(LO, &other, vec![rule(&n)]).await, "another owner of the object above");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_native_rule_cases() {
    crate::tests::test_support::run_async_cases!(
        the_owner_of_an_object_above_saves_over_a_natives_rule_with_the_warning,
        a_later_rule_over_a_natives_is_409_without_an_object_above_of_the_savers,
    );
}
