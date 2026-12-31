//! restactd#937: a U+0000 in a READ-side parameter answers the same on every store (ADR-0140, the
//! maintainer ruling of 2026-11-05: PostgreSQL answers it with an empty page, like Mem and Fs).
//! No stored path, key or value holds U+0000, so such a parameter matches nothing: an empty page
//! for the query surfaces (a query PREFIX with U+0000 is refused as invalid-input, like any prefix the
//! listing refuses) and "unknown grant" for a token-exchange `subject_token`.
//!
//! Every name starts `nul_937_` (the CI postgres step filters on it). Each cell loops
//! [`backends`] (Mem, Fs and, under `--features postgres` with `RESTACT_DATABASE_URL`, PostgreSQL).
//! Each cell first asserts a CONTROL on the same store (a clean parameter finds the seeded
//! object / the real grant), so a route or seeding change breaks it loudly instead of passing
//! vacuously on an empty store.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::store::Store;
use crate::tests::grants_tests::{backends, call, state_on, token, uniq};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

fn tag() -> String {
    uniq("n").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

async fn put(st: &Arc<AppState>, tok: &str, path: &str, body: Value) {
    let r = call(st, "PUT", &format!("/act/{path}"), Some(tok), Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "seed {path}: {}", r.text);
}

fn paths(j: &Value) -> Vec<String> {
    j["objects"]
        .as_array()
        .map(|a| a.iter().filter_map(|o| o["path"].as_str().map(String::from)).collect())
        .unwrap_or_default()
}

// ---- GET /act?filter= ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn nul_937_filter_with_u0000_answers_an_empty_page_on_every_store() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        let pol = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
        put(&st, &alice, &format!("{t}/a"), json!({"color": "red", "$policy": pol})).await;

        // Control: a clean filter on the same store finds the object.
        let ok = call(&st, "GET", &format!("/act?prefix={t}/&filter=color%3Dred"), Some(&alice), None).await;
        assert_eq!(ok.status, StatusCode::OK, "[{n}] control: {}", ok.text);
        assert_eq!(paths(&ok.json), vec![format!("{t}/a")], "[{n}] control finds the object: {}", ok.text);

        // %00 in the key, in the value, and in both.
        for (what, f) in [
            ("key", "co%00lor=red"),
            ("value", "color=re%00d"),
            ("key and value", "co%00lor=re%00d"),
            ("value only, empty rest", "color=%00"),
        ] {
            let r = call(&st, "GET", &format!("/act?prefix={t}/&filter={f}"), Some(&alice), None).await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "[{n}] filter {what}: expected an empty 200 page, got {}: {}",
                r.status,
                r.text
            );
            assert!(paths(&r.json).is_empty(), "[{n}] filter {what}: a NUL parameter matches nothing: {}", r.text);
            assert!(r.json.get("nextPageToken").is_none(), "[{n}] filter {what}: no continuation: {}", r.text);
        }
        // Without a prefix too (the whole-store listing path).
        let r = call(&st, "GET", "/act?filter=co%00lor%3Dred", Some(&alice), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] filter key, no prefix: {}", r.text);
        assert!(paths(&r.json).is_empty(), "[{n}] filter key, no prefix: {}", r.text);
    }
}

// ---- native verb query (the verb-tier funnel) ---------------------------------------------------

/// One command per line: `q <prefix> <order|-> <desc|asc> <predkey|-> <predval|->`; the result is the
/// matched object paths, comma-joined, or `ERR:<code>:<message>`. Fields are `\0`-bearing as given.
fn query_handler() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let w: Vec<&str> = input.split(' ').collect();
        let a = |i: usize| w.get(i).copied().unwrap_or("-");
        let order = (a(2) != "-").then(|| a(2));
        let pred = (a(4) != "-").then(|| (a(4), a(5)));
        let line = match ctx.query(a(1), order, a(3) == "desc", pred, 50, None) {
            Ok((objs, next)) => {
                format!("OK:{}:{}", objs.iter().map(|o| o.path.clone()).collect::<Vec<_>>().join(","), next.is_some())
            }
            Err(InvocationError { code, message }) => format!("ERR:{code}:{message}"),
        };
        Ok(line.into_bytes())
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn nul_937_native_query_with_u0000_answers_the_same_on_every_store() {
    for b in backends() {
        let n = b.name;
        let store: Arc<dyn Store> = b.store.clone();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let root = format!("n{}", tag());
        let mut s = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for("alice"));
        s.granted_data = true;
        exec.register_native_verb(&format!("{root}/{{id}}:find"), s, query_handler());
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(
            exec.clone(),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        );
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store.clone();
        let st = Arc::new(st);
        let alice = token("alice");
        let pol = json!({"read": ["public"], "write": ["owner"], "delete": ["owner"]});
        put(&st, &alice, &format!("{root}/a"), json!({"color": "red", "rank": "1", "$policy": pol})).await;

        let run = |line: String| -> String {
            let out = exec
                .invoke(&format!("{root}/a:find"), Some(VerbKind::Function), &principal("alice"), line.into_bytes())
                .unwrap_or_else(|e| panic!("[{n}] invoke failed: {e:?}"));
            String::from_utf8_lossy(&out).to_string()
        };
        let pre = format!("{root}/");

        // Control (the intercept): clean parameters find the object through the same verb.
        let ok = run(format!("q {pre} rank asc color red"));
        assert_eq!(ok, format!("OK:{root}/a:false"), "[{n}] control");

        // A predicate matches nothing: an empty page.
        let empty = "OK::false".to_string();
        for (what, line) in [
            ("predicate key", format!("q {pre} - asc co\0lor red")),
            ("predicate value", format!("q {pre} - asc color re\0d")),
            ("order-by and predicate value", format!("q {pre} ra\0nk asc color re\0d")),
        ] {
            assert_eq!(run(line), empty, "[{n}] native query {what}: an empty page, as Mem and Fs answer");
        }
        // A prefix with U+0000 is outside the listing grammar: refused with the rule text on every store.
        let refused = run(format!("q {root}\0/ - asc - -"));
        assert!(
            refused.starts_with("ERR:invalid-input:prefix cannot begin any object path"),
            "[{n}] native query prefix: refused as invalid-input, got {refused}"
        );
        // An order-by key no object holds only orders (it does not filter): Mem and Fs answer the
        // same page as for any other absent key, and so must PostgreSQL.
        let absent = run(format!("q {pre} rankx asc - -"));
        assert_eq!(absent, format!("OK:{root}/a:false"), "[{n}] control: an absent order key still lists the object");
        for (what, line) in [
            ("order-by", format!("q {pre} ra\0nk asc - -")),
            ("order-by descending", format!("q {pre} ra\0nk desc - -")),
        ] {
            assert_eq!(
                run(line),
                absent,
                "[{n}] native query {what}: answers as an absent order key, as Mem and Fs do"
            );
        }
    }
}

// ---- token exchange subject_token ---------------------------------------------------------------

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const SUBJECT_TYPE: &str = "urn:restact:params:oauth:token-type:grant";
const ACCESS_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";

async fn exchange(st: &Arc<AppState>, subject_token: &str, actor_tok: &str, n: u32) -> (StatusCode, Value, String) {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("grant_type", GRANT_TYPE),
            ("subject_token", subject_token),
            ("subject_token_type", SUBJECT_TYPE),
            ("actor_token", actor_tok),
            ("actor_token_type", ACCESS_TYPE),
        ])
        .finish();
    let mut req = Request::builder()
        .method("POST")
        .uri("/act/tokens/exchange")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .expect("request");
    // A source address unique to this call keeps the per-source failure limiter out of the picture.
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([10, 93, 7, n as u8], 41_000 + n as u16))));
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn nul_937_exchange_subject_token_with_u0000_is_an_unknown_grant_on_every_store() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let bob = uniq("bob");
        let bob_tok = token(&bob);
        let g = crate::tests::grants_tests::create(&st, &alice, &bob, json!({})).await;
        let id = g["id"].as_str().expect("grant id").to_string();

        // Control: the real grant id exchanges (proves the route, the form and the actor are right).
        let (s, j, t) = exchange(&st, &id, &bob_tok, 1).await;
        assert_eq!(s, StatusCode::OK, "[{n}] control exchange: {t}");
        assert!(j["access_token"].is_string(), "[{n}] control mints a token: {t}");

        // The refusal shape for a grant that does not exist, taken from the same store.
        let (us, uj, ut) = exchange(&st, &uniq("nogrant"), &bob_tok, 2).await;
        assert_eq!(us, StatusCode::UNAUTHORIZED, "[{n}] unknown-grant baseline: {ut}");
        assert_eq!(uj["error"], "invalid_grant", "[{n}] unknown-grant baseline: {ut}");

        for (i, (what, sub)) in [
            ("NUL appended to a real id", format!("{id}\0")),
            ("NUL inside a real id", format!("{}\0{}", &id[..id.len() / 2], &id[id.len() / 2..])),
            ("NUL only", "\0".to_string()),
        ]
        .iter()
        .enumerate()
        {
            let (s, j, t) = exchange(&st, sub, &bob_tok, 10 + i as u32).await;
            assert_eq!(
                (s, &j["error"]),
                (us, &uj["error"]),
                "[{n}] {what}: must answer as an unknown grant (invalid_grant), got {s}: {t}"
            );
            assert!(!t.contains('\0'), "[{n}] {what}: never echo the value: {t:?}");
        }
    }
}
