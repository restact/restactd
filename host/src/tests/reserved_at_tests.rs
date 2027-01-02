//! `@`-prefixed property names are reserved everywhere, exactly as `$`-prefixed names are. Written
//! before the implementation.
//!
//! The rule, in five parts:
//!   1. a data-plane `PUT` whose body has an `@` member is `400 invalid-input` and stores nothing,
//!      `null` included (a null member would otherwise be a removal);
//!   2. a property declaration named `@x` is refused wherever a `$x` one is, and a stored legacy
//!      declaration is inert;
//!   3. every read hides an `@` attribute as it hides a `$` one;
//!   4. (`/secrets` takes a fixed set of members, so it needs no rule for the prefix);
//!   5. the refusal text calls both prefixes a reserved namespace.
//!
//! Only the NAME PREFIX is reserved: `a@b` and `b@` stay ordinary.
//!
//! The data plane has no direct `PATCH` write: `PATCH` dispatches to a deployed `:set`/`:update`
//! accessor verb, whose writes go through the verb-tier gates that already refuse `@`
//! (`object_remove_tests`, `wasm_exec::data::tests`). So there is no `PATCH` cell here.
//!
//! Every behaviour test loops [`backends`]. The cells that deploy a verb need the JS runner and
//! print a SKIP without it. The conformance checks for reserved members run in-process and under
//! process isolation in `scripts/conformance-test.sh`.

use crate::store::AttrsExt;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

struct Resp {
    status: StatusCode,
    #[allow(dead_code)]
    headers: HeaderMap,
    body: String,
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    root: String,
    alice: String,
}

impl Fx {
    async fn new(store: Arc<dyn Store>, runner: Option<&str>) -> Fx {
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&st, r);
        }
        let root: String = uniq("ra").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st, exec, root: format!("ra{root}"), alice: token("alice") }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn call(&self, method: &str, uri: &str, who: Option<&str>, ctype: Option<&str>, body: &str) -> Resp {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    async fn put(&self, path: &str, body: &str) -> Resp {
        self.call("PUT", &format!("/act/{path}"), Some(&self.alice), Some("application/json"), body).await
    }
    async fn must_put(&self, path: &str, body: &str) {
        let r = self.put(path, body).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup PUT {path}: {}", r.body);
    }
    async fn get(&self, uri: &str) -> Resp {
        self.call("GET", uri, Some(&self.alice), None, "").await
    }
    fn stored(&self, path: &str) -> Option<crate::store::Attrs> {
        self.st.store.get_attrs(path).ok().filter(|m| !m.is_empty())
    }
    /// Write an attribute straight into the store, past every write gate.
    fn seed(&self, path: &str, name: &str, value: &str) {
        let mut attrs = self.st.store.get_attrs(path).unwrap_or_default();
        attrs.insert(name.to_string(), value.into());
        self.st.store.put_attrs(path, &attrs).expect("seed attribute");
    }

    /// Deploy a JS verb at `route`, with the object capability.
    async fn deploy(&self, route: &str, kind: &str, src: &str) {
        let q = format!("verb={route}&kind={kind}&exec=public&object=allow&lang=text/javascript&wall_ms=30000");
        let r = self.call("POST", &format!("/act/modules?{q}"), Some(&self.alice), Some("text/javascript"), src).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy {route}: {}", r.body);
    }
}

fn is_invalid_input(r: &Resp) -> bool {
    r.status == StatusCode::BAD_REQUEST && r.body.contains("invalid-input")
}

// ---------------------------------------------------------------------------------------------
// 1. Data-plane writes.
// ---------------------------------------------------------------------------------------------

/// A PUT with an `@` member is `400 invalid-input`, whatever the value, and creates nothing.
#[tokio::test]
async fn data_plane_put_with_an_at_member_is_refused_and_stores_nothing() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        for (i, body) in [r#"{"@x":"v"}"#, r#"{"@x":""}"#, r#"{"@shared":"v"}"#, r#"{"@":"v"}"#].iter().enumerate() {
            let path = fx.p(&format!("new{i}"));
            let r = fx.put(&path, body).await;
            assert!(is_invalid_input(&r), "[{}] {body}: want 400 invalid-input, got {} {}", be.name, r.status, r.body);
            assert!(fx.stored(&path).is_none(), "[{}] {body}: a refused PUT stored {:?}", be.name, fx.stored(&path));
            assert_eq!(fx.get(&format!("/act/{path}")).await.status, StatusCode::NOT_FOUND, "[{}] {body}", be.name);
        }
    }
}

/// `"@x": null` is a removal under `put-null-removes`; a reserved name is refused there, as a
/// `$` member's null is. The seeded attribute survives, and so does everything else.
#[tokio::test]
async fn data_plane_put_with_an_at_null_is_refused_and_removes_nothing() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = fx.p("obj");
        fx.must_put(&path, r#"{"a":"1"}"#).await;
        fx.seed(&path, "@x", "kept");
        let before = fx.stored(&path);

        for body in [r#"{"@x":null}"#, r#"{"a":null,"@x":null}"#] {
            let r = fx.put(&path, body).await;
            assert!(is_invalid_input(&r), "[{}] {body}: want 400 invalid-input, got {} {}", be.name, r.status, r.body);
            assert_eq!(fx.stored(&path), before, "[{}] {body}: a refused PUT changed the object", be.name);
        }
        // A null on a path with no object stores nothing and creates nothing either.
        let fresh = fx.p("fresh");
        let r = fx.put(&fresh, r#"{"@x":null}"#).await;
        assert!(is_invalid_input(&r), "[{}] null on a free path: {} {}", be.name, r.status, r.body);
        assert!(fx.stored(&fresh).is_none(), "[{}] a refused null created an object", be.name);
    }
}

/// An `@` member beside ordinary members refuses the whole PUT: no partial write.
#[tokio::test]
async fn data_plane_put_with_an_at_member_beside_ordinary_members_refuses_the_whole_put() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = fx.p("obj");
        fx.must_put(&path, r#"{"a":"1"}"#).await;
        let before = fx.stored(&path);
        for body in [r#"{"a":"2","b":"3","@x":"v"}"#, r#"{"@x":"v","a":"2"}"#, r#"{"b":"3","a":null,"@x":"v"}"#] {
            let r = fx.put(&path, body).await;
            assert!(is_invalid_input(&r), "[{}] {body}: want 400 invalid-input, got {} {}", be.name, r.status, r.body);
            assert_eq!(fx.stored(&path), before, "[{}] {body}: the refused PUT was partly applied", be.name);
        }
        // A refused PUT onto a free path creates no object.
        let fresh = fx.p("fresh");
        let r = fx.put(&fresh, r#"{"b":"3","@x":"v"}"#).await;
        assert!(is_invalid_input(&r), "[{}] free path: {} {}", be.name, r.status, r.body);
        assert!(fx.stored(&fresh).is_none(), "[{}] a refused PUT created {fresh}", be.name);
    }
}

/// The two prefixes get the same answer: status and problem code. (Holds today for `$x`; the `@x`
/// half is what the change adds.)
#[tokio::test]
async fn at_and_dollar_members_get_the_same_refusal() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = fx.p("obj");
        fx.must_put(&path, r#"{"a":"1"}"#).await;
        for (at, dollar) in [
            (r#"{"@x":"v"}"#, r#"{"$x":"v"}"#),
            (r#"{"@x":null}"#, r#"{"$x":null}"#),
            (r#"{"a":"2","@x":"v"}"#, r#"{"a":"2","$x":"v"}"#),
        ] {
            let a = fx.put(&path, at).await;
            let d = fx.put(&path, dollar).await;
            assert_eq!(
                (a.status, a.body.contains("invalid-input")),
                (d.status, d.body.contains("invalid-input")),
                "[{}] {at} vs {dollar}: {} / {}",
                be.name,
                a.body,
                d.body
            );
            assert!(is_invalid_input(&d), "[{}] control `{dollar}` must be refused: {} {}", be.name, d.status, d.body);
        }
    }
}

/// Only the prefix is reserved. A name that merely contains or ends in `@` is ordinary.
#[tokio::test]
async fn data_plane_put_allows_names_with_a_non_leading_at() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = fx.p("obj");
        let r = fx.put(&path, r#"{"a@b":"1","b@":"2","email":"me@example.com"}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.body);
        let got: Value = serde_json::from_str(&fx.get(&format!("/act/{path}")).await.body).expect("json");
        assert_eq!(got["a@b"], "1", "[{}] {got}", be.name);
        assert_eq!(got["b@"], "2", "[{}] {got}", be.name);
        assert_eq!(got["email"], "me@example.com", "[{}] {got}", be.name);
    }
}

// ---------------------------------------------------------------------------------------------
// 2. Declarations.
// ---------------------------------------------------------------------------------------------

/// `PUT <verb>/props` refuses an `@`-named declaration as it refuses a `$`-named one, with the
/// same status, and stores no part of the refused document.
#[tokio::test]
async fn props_declaration_named_at_is_refused_like_dollar() {
    let Some(runner) = have_runner() else { return };
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Some(&runner)).await;
        let route = format!("{}/{{id}}:decl", fx.root);
        fx.deploy(&route, "action", r#"function invoke(i){ return "ok"; }"#).await;
        let uri = format!("/act/{route}/props");
        for body in [
            r#"{"dataProperties":[{"name":"$x"}]}"#,
            r#"{"dataProperties":[{"name":"@x"}]}"#,
            r#"{"dataProperties":[{"name":"ok"},{"name":"@y","final":true}]}"#,
            r#"{"dataProperties":[{"name":"@x","scope":"shared"}]}"#,
        ] {
            let r = fx.call("PUT", &uri, Some(&fx.alice), Some("application/json"), body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] {body}: {}", be.name, r.body);
        }
        let listed = fx.get(&uri).await.body;
        assert!(
            !listed.contains('@') && !listed.contains("\"ok\""),
            "[{}] a refused document left declarations: {listed}",
            be.name
        );
        // Control: an ordinary declaration (and a non-leading `@`) is accepted.
        let r = fx
            .call(
                "PUT",
                &uri,
                Some(&fx.alice),
                Some("application/json"),
                r#"{"dataProperties":[{"name":"ok"},{"name":"a@b"}]}"#,
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.body);
    }
}

/// A stored (legacy) declaration named `@x` is inert, as a stored `$x` one is: not served by
/// `GET .../props`, and its `default` never lands in an object's representation. Checked after a
/// reload, after a fresh executor loads the registry from the store, and after a redeploy.
#[tokio::test]
async fn a_stored_at_named_declaration_is_inert() {
    let Some(runner) = have_runner() else { return };
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Some(&runner)).await;
        let route = format!("{}/{{id}}:legacy", fx.root);
        let src = r#"function invoke(i){ return "ok"; }"#;
        fx.deploy(&route, "action", src).await;
        let obj = fx.p("1");
        fx.must_put(&obj, r#"{"k":"v"}"#).await;

        let rec = fx.st.store.deployment(&route).expect("read record").expect("deployment record");
        let mut v = serde_json::to_value(&rec).expect("record to json");
        v["data_properties"] = json!([
            {"name": "@d", "scope": "instance", "default": "leaked-at-default", "acl": {"read": [], "write": []}},
            {"name": "$d", "scope": "instance", "default": "leaked-dollar-default", "acl": {"read": [], "write": []}},
            {"name": "legit", "scope": "instance", "acl": {"read": [], "write": []}},
        ]);
        let rec: crate::store::DeploymentRecord = serde_json::from_value(v).expect("record from json");
        fx.st.store.put_deployment(&rec).expect("seed legacy declarations");
        fx.exec.reload_route(&route);

        assert_inert(&fx, format!("[{}] reload_route", be.name)).await;

        // A fresh executor over the SAME store loads the registry from the seeded record.
        let fx2 = Fx::new(be.store.clone(), Some(&runner)).await;
        let fx2 = Fx { root: fx.root.clone(), ..fx2 };
        assert_inert(&fx2, format!("[{}] fresh load", be.name)).await;

        // A redeploy re-inserts the stored record's properties, bypassing the load-time drop.
        fx.deploy(&route, "action", r#"function invoke(i){ return "ok2"; }"#).await;
        assert_inert(&fx, format!("[{}] redeploy", be.name)).await;
    }
}

/// The legacy `@d` / `$d` declarations of `<root>/{id}:legacy` govern and show nothing.
async fn assert_inert(fx: &Fx, tag: String) {
    let props = fx.get(&format!("/act/{}/{{id}}:legacy/props", fx.root)).await;
    assert_eq!(props.status, StatusCode::OK, "{tag}: {}", props.body);
    assert!(
        !props.body.contains("@d") && !props.body.contains("$d"),
        "{tag}: GET props lists a reserved declaration: {}",
        props.body
    );
    let got = fx.get(&format!("/act/{}", fx.p("1"))).await;
    assert_eq!(got.status, StatusCode::OK, "{tag}: {}", got.body);
    assert!(
        !got.body.contains("leaked-at-default") && !got.body.contains("@d"),
        "{tag}: a legacy @-named declaration's default reached the representation: {}",
        got.body
    );
    assert!(!got.body.contains("leaked-dollar-default"), "{tag}: $ control: {}", got.body);
}

// ---------------------------------------------------------------------------------------------
// 3. Reads hide `@` names as they hide `$` names.
// ---------------------------------------------------------------------------------------------

const AT_SECRET: &str = "seeded-at-value-7c1e";

/// An object with one ordinary member and an `@`-named attribute seeded past the write gates.
async fn seeded(fx: &Fx) -> String {
    let path = fx.p("obj");
    fx.must_put(&path, r#"{"a":"1"}"#).await;
    fx.seed(&path, "@x", AT_SECRET);
    assert_eq!(
        fx.stored(&path).and_then(|m| m.str_of("@x").map(String::from)).as_deref(),
        Some(AT_SECRET),
        "seed did not land"
    );
    path
}

/// `GET /act/<obj>` omits the `@` attribute from the representation.
#[tokio::test]
async fn object_get_hides_an_at_attribute() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = seeded(&fx).await;
        let r = fx.get(&format!("/act/{path}")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.body);
        let got: Value = serde_json::from_str(&r.body).expect("json");
        assert_eq!(got["a"], "1", "[{}] control: {got}", be.name);
        assert!(
            got.get("@x").is_none() && !r.body.contains(AT_SECRET),
            "[{}] the representation shows an @ attribute: {}",
            be.name,
            r.body
        );
        // A read mask is a listing name, so an object read refuses it without echoing a value.
        let masked = fx.get(&format!("/act/{path}?read_mask=a,@x")).await;
        assert_eq!(masked.status, StatusCode::BAD_REQUEST, "[{}] {}", be.name, masked.body);
        assert!(masked.body.contains("'read_mask'"), "[{}] {}", be.name, masked.body);
        assert!(!masked.body.contains(AT_SECRET), "[{}] the refusal exposed an @ attribute: {}", be.name, masked.body);
    }
}

/// The `GET /act` listing counts only readable members, and neither `filter=` nor `read_mask=`
/// can reach an `@` attribute (a match on it would be a value oracle).
#[tokio::test]
async fn listing_does_not_count_filter_or_project_an_at_attribute() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = seeded(&fx).await;
        let uri = format!("/act?prefix={}/", fx.root);
        let r = fx.get(&uri).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.body);
        let listing: Value = serde_json::from_str(&r.body).expect("json");
        let entry = listing["objects"]
            .as_array()
            .and_then(|a| a.iter().find(|o| o["path"] == path.as_str()))
            .unwrap_or_else(|| panic!("[{}] {path} not listed: {}", be.name, r.body));
        assert_eq!(entry["properties"], 1, "[{}] the count includes the @ attribute: {}", be.name, r.body);

        let r = fx.get(&format!("{uri}&filter=@x%3D{AT_SECRET}")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.body);
        assert!(!r.body.contains(&path), "[{}] filter matched on an @ attribute: {} {}", be.name, r.status, r.body);
        let r = fx.get(&format!("{uri}&read_mask=a,@x")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.body);
        assert!(!r.body.contains(AT_SECRET), "[{}] read_mask projected an @ attribute: {}", be.name, r.body);
    }
}

/// The verb tier's reads (`get`, `get-at`, `query`) return nothing for an `@` attribute and omit
/// it from a queried row, as for a `$` one. The probe is a JS verb, so this needs the runner.
#[tokio::test]
async fn verb_get_get_at_and_query_hide_an_at_attribute() {
    let Some(runner) = have_runner() else { return };
    for be in backends() {
        let fx = Fx::new(be.store.clone(), Some(&runner)).await;
        let path = seeded(&fx).await;
        let src = format!(
            r#"function invoke(i){{
                var q = obj.query({{prefix: "{root}/"}});
                var qo = obj.query({{prefix: "{root}/", orderBy: "@x"}});
                var qp = obj.query({{prefix: "{root}/", predicate: {{key: "@x", value: "{secret}"}}}});
                var qk = obj.query({{prefix: "{root}/", predicate: {{key: "a", value: "1"}}}});
                var match = "hidden=" + qp.objects.length + " shown=" + qk.objects.map(o => o.path).join() + ";";
                return JSON.stringify({{ g: obj.get("@x"), ga: obj.getAt("{path}", "@x"), gok: obj.getAt("{path}", "a"),
                                        q: q, qo: qo, qp: qp, match: match }});
            }}"#,
            root = fx.root,
            path = path,
            secret = AT_SECRET
        );
        fx.deploy(&format!("{}/{{id}}:peek", fx.root), "action", &src).await;
        let r = fx.call("POST", &format!("/act/{path}:peek"), Some(&fx.alice), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.body);
        // The intercept fired: the probe really read the ordinary member of the same object.
        assert!(
            r.body.contains(r#"\"gok\":\"1\""#) || r.body.contains(r#""gok":"1""#),
            "[{}] the probe did not run as expected: {}",
            be.name,
            r.body
        );
        // The same filter on the ordinary member finds the object, so no match on `@x` means hidden.
        assert!(
            r.body.contains(&format!("hidden=0 shown={path};")),
            "[{}] a filter on an @ attribute matched, or the control did not: {}",
            be.name,
            r.body
        );
        assert!(!r.body.contains(AT_SECRET), "[{}] a verb read an @ attribute: {}", be.name, r.body);
    }
}

/// The engine-level read primitives, without a runner: `object_get_at`, and `verb_query` rows,
/// ordering and predicate. An `@` name is never an ordering column and never matches.
#[tokio::test]
async fn engine_reads_hide_an_at_attribute() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        let path = seeded(&fx).await;
        let alice = crate::auth::Principal {
            subject: Some("alice".to_string()),
            scopes: vec![],
            roles: vec![],
            groups: vec![],
            claims: std::collections::BTreeMap::new(),
            sub_scope: None,
            seeding: Default::default(),
        };
        let ctx = fx.exec.ctx();
        assert_eq!(
            ctx.object_get_at(&path, "a", &alice).as_ref().and_then(|v| v.as_str()),
            Some("1"),
            "[{}] control",
            be.name
        );
        assert_eq!(ctx.object_get_at(&path, "@x", &alice), None, "[{}] get-at returned an @ attribute", be.name);

        let prefix = format!("{}/", fx.root);
        let (rows, _) = ctx.verb_query(&prefix, None, false, None, 0, None, &alice, None, 64 << 20).expect("query");
        let row =
            rows.iter().find(|o| o.path == path).unwrap_or_else(|| panic!("[{}] {path} not in the page", be.name));
        assert!(
            !row.readable.contains_key("@x"),
            "[{}] a queried row carries the @ attribute: {:?}",
            be.name,
            row.readable
        );

        let (rows, _) =
            ctx.verb_query(&prefix, Some("@x"), false, None, 0, None, &alice, None, 64 << 20).expect("query");
        assert!(rows.is_empty(), "[{}] an @ column ordered a page: {} rows", be.name, rows.len());
        let (rows, _) = ctx
            .verb_query(&prefix, None, false, Some(("@x", AT_SECRET)), 0, None, &alice, None, 64 << 20)
            .expect("query");
        assert!(rows.iter().all(|o| o.path != path), "[{}] a predicate matched an @ attribute", be.name);
    }
}

// ---------------------------------------------------------------------------------------------
// 5. Wording.
// ---------------------------------------------------------------------------------------------

/// Both prefixes are refused with the words "reserved namespace": on the data plane, and by the
/// verb tier's `set-at`.
#[tokio::test]
async fn refusals_call_both_prefixes_a_reserved_namespace() {
    for be in backends() {
        let fx = Fx::new(be.store.clone(), None).await;
        for name in ["$x", "@x"] {
            let r = fx.put(&fx.p("w"), &format!(r#"{{"{name}":"v"}}"#)).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] {name}: {}", be.name, r.body);
            assert!(r.body.contains("reserved namespace"), "[{}] data plane {name}: {}", be.name, r.body);
            assert!(!r.body.contains("reserved system field"), "[{}] data plane {name}: {}", be.name, r.body);

            let anon = crate::auth::Principal::anonymous();
            let err = fx.exec.ctx().object_set_at(&fx.p("w2"), name, "v".into(), &anon, 0).unwrap_err();
            let text = match err {
                crate::wasm_exec::InvokeError::Forbidden(m) => m,
                other => panic!("[{}] set-at {name}: want Forbidden, got {other:?}", be.name),
            };
            assert!(text.contains("reserved namespace"), "[{}] set-at {name}: {text}", be.name);
            assert!(!text.contains("reserved system field"), "[{}] set-at {name}: {text}", be.name);
        }
    }
}
