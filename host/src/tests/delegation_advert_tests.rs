//! ADR-0109 D9 (edge traces) and D12 (advertising, mounting).
//!
//! **The delegation switch.** Recognition (ADR-0109 D4), mounting (carry d) and
//! the `delegated-tokens` advertisement move together: they are all on exactly
//! when the host can sign (`state.jwt_secret` is set) AND the operator has not
//! switched delegation off. The operator's switch is `AppState.delegation_enabled`
//! (set at boot from `grants::boot_delegation_switch_from_env`, read by
//! `grants::delegation_live`).
//! The stock `crate::build_router` is the router under test for everything that
//! is about the STOCK host; the traces and telemetry tests drive
//! `grants::test_router` (recognition on) so they fail for their own reason and
//! not for the mounting.
//!
//! **Which tests are controls (green today, pin the seam so it stays green).**
//! Every `control_*` test and the PostgreSQL liveness/off-boot legs that go
//! through `build_router_assembled(.., true)`. The red ones are named in the
//! report.
//!
//! **Both backends.** Loops `backends()` (mem, fs, PostgreSQL when
//! `RESTACT_DATABASE_URL` is set). Scope any PG env to these tests (restact#255).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, code, create, send, token, uniq, Resp, SECRET};
use crate::store::Store;
use crate::wasm_exec::WasmtimeExecutor;

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const SUBJECT_TYPE: &str = "urn:restact:params:oauth:token-type:grant";

// ---- state ------------------------------------------------------------------

/// A state over `store`. `signing` = an HS256 secret is configured; `enabled` =
/// the operator's `RESTACT_DELEGATION` switch (`true` = unset or `on`).
fn state(store: Arc<dyn Store>, signing: bool, enabled: bool) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        signing.then(|| SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.delegation_enabled = enabled;
    Arc::new(st)
}

pub(crate) fn on(store: &Arc<dyn Store>) -> Arc<AppState> {
    state(store.clone(), true, true)
}

fn off(store: &Arc<dyn Store>) -> Arc<AppState> {
    state(store.clone(), true, false)
}

/// As [`on`], with the executor's event bus kept so a test can read the events a
/// real write auto-publishes (the AppState's own bus is a separate one).
fn on_with_bus(store: &Arc<dyn Store>) -> (Arc<AppState>, Arc<crate::events::EventBus>) {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let bus = exec.event_bus();
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.delegation_enabled = true;
    (Arc::new(st), bus)
}

fn stock(st: &Arc<AppState>) -> axum::Router {
    crate::build_router(st.clone(), Vec::new())
}

/// A real delegated token for `alice` -> `actor` (a principal), minted through
/// the exchange (never hand-built), on `st`'s test router. Returns (grant id,
/// token).
pub(crate) async fn deleg(
    st: &Arc<AppState>,
    alice_tok: &str,
    actor: &str,
    extra: Value,
) -> (String, String) {
    let g = create(st, alice_tok, actor, extra).await;
    let gid = g["id"].as_str().expect("grant id").to_string();
    let r = ok(xchg(st, &gid, &token(actor), ACCESS_TYPE).await);
    (
        gid,
        r.json["access_token"]
            .as_str()
            .expect("access_token")
            .to_string(),
    )
}

fn write_grant() -> Value {
    json!({"read_only": false})
}

/// The form body of a principal-actor exchange.
fn exchange_form(grant: &str, actor_tok: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("grant_type", GRANT_TYPE),
            ("subject_token", grant),
            ("subject_token_type", SUBJECT_TYPE),
            ("actor_token", actor_tok),
            ("actor_token_type", ACCESS_TYPE),
        ])
        .finish()
}

/// POST the exchange through `router`, with or without a peer address.
async fn exchange_on(
    router: axum::Router,
    grant: &str,
    actor_tok: &str,
    peer: Option<std::net::SocketAddr>,
) -> Resp {
    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/tokens/exchange")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(exchange_form(grant, actor_tok)))
        .expect("request");
    if let Some(p) = peer {
        req.extensions_mut().insert(axum::extract::ConnectInfo(p));
    }
    let resp = router.oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp {
        status,
        headers,
        text,
        json,
    }
}

/// A signed delegated-shaped token no exchange issued.
fn forge(sub: &str, actor: &str, grant: &str) -> String {
    let now = crate::store::now_unix();
    crate::auth::mint_hs256(
        &json!({"sub": sub, "aud": crate::auth::DELEGATED_AUD, "act": {"sub": actor}, "grant": grant, "iat": now, "exp": now + 600}),
        SECRET,
    )
}

/// Alice's owner-only object.
pub(crate) async fn mine(st: &Arc<AppState>, alice_tok: &str) -> String {
    let obj = uniq("ws");
    let r = call(
        st,
        "PUT",
        &format!("/v1/{obj}"),
        Some(alice_tok),
        Some(json!({"k": "v", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    obj
}

fn features(doc: &Value) -> Vec<String> {
    doc["features"]
        .as_array()
        .unwrap_or_else(|| panic!("no features array in {doc}"))
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

// =========================================================================
// D12 - the advertisement, computed from live state
// =========================================================================

/// D12: with signing possible and the switch on, discovery advertises BOTH tokens
/// and `serviceConfig.delegation` carries the reference values. Red today: no
/// token, no `delegation` member. Kills: an advertisement keyed on nothing, a
/// wrong reference value, a `delegation` member that is absent while advertised.
async fn d12_signing_and_switch_on_advertises_both_tokens_and_the_delegation_config() {
    for b in backends() {
        let n = b.name;
        let doc = crate::discovery::service_config_json(&on(&b.store));
        let f = features(&doc);
        assert!(
            f.contains(&"delegated-tokens".to_string()),
            "[{n}] delegated-tokens: {f:?}"
        );
        assert!(
            f.contains(&"delegated-client-actors".to_string()),
            "[{n}] delegated-client-actors: {f:?}"
        );
        let d = &doc["delegation"];
        assert_eq!(
            d["tokenTtl"],
            json!({"defaultSeconds": 900, "maxSeconds": 900}),
            "[{n}] D12 tokenTtl: {doc}"
        );
        assert_eq!(
            d["grantTtl"],
            json!({"defaultSeconds": 3600, "maxSeconds": 2_592_000}),
            "[{n}] D12 grantTtl: {doc}"
        );
        assert_eq!(
            d["revocationLatencySeconds"],
            json!(0),
            "[{n}] D12 revocationLatencySeconds: {doc}"
        );
        // `identity-actor` (D11/D12) is advertised alongside `delegated-tokens`,
        // from the same liveness value (ADR-0109 D11).
        assert!(
            f.contains(&"identity-actor".to_string()),
            "[{n}] `identity-actor` is advertised with `delegated-tokens`: {f:?}"
        );
        // `object-provenance` is advertised once the facet exists (ADR-0109 D12:
        // usable without delegation).
        assert!(
            f.contains(&"object-provenance".to_string()),
            "[{n}] `object-provenance`: {f:?}"
        );
    }
}

/// D12: no signing, no advertisement and no `delegation` member (the same
/// live-state rule as `path-scoped-tokens`). The control half is green today.
async fn d12_without_signing_nothing_is_advertised() {
    for b in backends() {
        let n = b.name;
        let doc = crate::discovery::service_config_json(&state(b.store.clone(), false, true));
        let f = features(&doc);
        for t in ["delegated-tokens", "delegated-client-actors"] {
            assert!(
                !f.contains(&t.to_string()),
                "[{n}] `{t}` needs signing: {f:?}"
            );
        }
        assert!(
            doc.get("delegation").is_none(),
            "[{n}] serviceConfig.delegation only when advertised: {doc}"
        );
        // CONTROL (green today): the sibling rule this one follows.
        assert!(
            !f.contains(&"path-scoped-tokens".to_string()),
            "[{n}] control: {f:?}"
        );
        // D12: `object-provenance` is usable without delegation, so its
        // advertisement does NOT depend on signing. Kills: an
        // advertisement keyed on `delegation_live`.
        assert!(
            f.contains(&"object-provenance".to_string()),
            "[{n}] `object-provenance` is independent of delegation: {f:?}"
        );
    }
}

/// D12: signing possible but the operator switched delegation off: not
/// advertised, no `delegation` member. The state-with-signing control
/// (`path-scoped-tokens` present) is green today; the on-state above is the
/// positive half that is red.
async fn d12_switched_off_advertises_nothing() {
    for b in backends() {
        let n = b.name;
        let doc = crate::discovery::service_config_json(&off(&b.store));
        let f = features(&doc);
        for t in ["delegated-tokens", "delegated-client-actors"] {
            assert!(
                !f.contains(&t.to_string()),
                "[{n}] `{t}` is withdrawn when switched off: {f:?}"
            );
        }
        assert!(doc.get("delegation").is_none(), "[{n}] {doc}");
        assert!(
            f.contains(&"path-scoped-tokens".to_string()),
            "[{n}] control: signing is possible, the off switch is the only difference: {f:?}"
        );
        // The pair that makes this test red today is the on-state's advertisement:
        let on_f = features(&crate::discovery::service_config_json(&on(&b.store)));
        assert!(on_f.contains(&"delegated-tokens".to_string()), "[{n}] the on-state must advertise (so the off-state absence above means something): {on_f:?}");
    }
}

/// D12: `delegated-prefixes` is never advertised by this record's implementation,
/// in any configuration, and `delegated-client-actors` never appears without
/// `delegated-tokens`. Green-today for the absence; the pairing assertion makes
/// it red until the tokens exist.
async fn d12_delegated_prefixes_is_never_advertised_and_client_actors_need_the_base_token() {
    for b in backends() {
        let n = b.name;
        for (label, st) in [
            ("on", on(&b.store)),
            ("off", off(&b.store)),
            ("no signing", state(b.store.clone(), false, true)),
        ] {
            let f = features(&crate::discovery::service_config_json(&st));
            assert!(
                !f.contains(&"delegated-prefixes".to_string()),
                "[{n}/{label}] delegated-prefixes is the later amendment's: {f:?}"
            );
            if f.contains(&"delegated-client-actors".to_string()) {
                assert!(
                    f.contains(&"delegated-tokens".to_string()),
                    "[{n}/{label}] delegated-client-actors requires delegated-tokens: {f:?}"
                );
            }
        }
        let f = features(&crate::discovery::service_config_json(&on(&b.store)));
        assert!(
            f.contains(&"delegated-client-actors".to_string()),
            "[{n}] the on-state carries the pair: {f:?}"
        );
    }
}

/// D12: "`identity-actor` ... A server advertises it only alongside `delegated-tokens`",
/// and from the SAME computed liveness value (switch not off AND can sign). Over all four
/// (signing, switch) combinations the two tokens appear together or not at all; the
/// no-secret and off nodes advertise neither. Also pins that `object-provenance` stays
/// independent of that value, so the pairing is not "everything or nothing".
/// Red today: the on-state does not advertise `identity-actor`.
/// Kills: an advertisement keyed on its own condition (e.g. always on, or keyed on the
/// runner / WIT presence), or on signing alone, or on the switch alone.
async fn d12_identity_actor_is_advertised_only_alongside_delegated_tokens() {
    for b in backends() {
        let n = b.name;
        for (signing, enabled) in [(true, true), (true, false), (false, true), (false, false)] {
            let f = features(&crate::discovery::service_config_json(&state(b.store.clone(), signing, enabled)));
            let (tokens, actor) = (
                f.contains(&"delegated-tokens".to_string()),
                f.contains(&"identity-actor".to_string()),
            );
            assert_eq!(
                tokens,
                signing && enabled,
                "[{n}/signing={signing}/enabled={enabled}] control: delegated-tokens liveness: {f:?}"
            );
            assert_eq!(
                actor, tokens,
                "[{n}/signing={signing}/enabled={enabled}] `identity-actor` must appear exactly when `delegated-tokens` does (D12): {f:?}"
            );
            assert!(
                f.contains(&"object-provenance".to_string()),
                "[{n}/signing={signing}/enabled={enabled}] control: object-provenance is independent of delegation: {f:?}"
            );
        }
    }
}

/// ADR-0188 D1: `mcp-delegated-tokens` is advertised exactly when the MCP facet is mounted AND
/// delegation is live, and the strict schema's `features` enum declares it. Kills: an always-on
/// token, one keyed on the facet or on delegation alone, or one missing from the schema.
async fn mcp_delegated_tokens_is_advertised_only_with_the_facet_and_live_delegation() {
    for b in backends() {
        let n = b.name;
        for (signing, enabled, mcp) in [
            (true, true, true),
            (true, true, false),
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            let mut st = state(b.store.clone(), signing, enabled);
            Arc::get_mut(&mut st).expect("unshared").mcp_enabled = mcp;
            let f = features(&crate::discovery::service_config_json(&st));
            assert_eq!(
                f.contains(&"mcp-facet".to_string()),
                mcp,
                "[{n}/signing={signing}/enabled={enabled}/mcp={mcp}] control: mcp-facet: {f:?}"
            );
            assert_eq!(
                f.contains(&"mcp-delegated-tokens".to_string()),
                signing && enabled && mcp,
                "[{n}/signing={signing}/enabled={enabled}/mcp={mcp}] mcp-delegated-tokens: {f:?}"
            );
        }
    }
}

/// The token is a member of the schema's `features` enum (the array that lists `mcp-facet`).
#[test]
fn mcp_delegated_tokens_is_declared_in_the_schema_features_enum() {
    let schema: Value = serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    fn enums<'a>(v: &'a Value, out: &mut Vec<&'a Vec<Value>>) {
        match v {
            Value::Object(m) => {
                if let Some(Value::Array(a)) = m.get("enum") {
                    out.push(a);
                }
                m.values().for_each(|x| enums(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| enums(x, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    enums(&schema, &mut all);
    let features = all.into_iter().find(|a| a.iter().any(|x| x == "mcp-facet")).expect("the features enum");
    assert!(features.iter().any(|x| x == "mcp-delegated-tokens"), "the features enum must declare mcp-delegated-tokens");
}

/// The advertisement reaches clients through the real discovery document: the on node
/// lists `identity-actor`, the off and no-secret nodes do not. Red today (on node).
async fn d12_identity_actor_reaches_the_discovery_documents() {
    for b in backends() {
        let n = b.name;
        for (label, st, want) in [("on", on(&b.store), true), ("off", off(&b.store), false), ("no secret", state(b.store.clone(), false, true), false)] {
            let r = send(stock(&st), "GET", "/.well-known/restact", None, None).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}/{label}] {}", r.text);
            let f = features(&r.json["service"]);
            assert_eq!(f.contains(&"identity-actor".to_string()), want, "[{n}/{label}] /.well-known/restact: {f:?}");
            assert_eq!(f.contains(&"delegated-tokens".to_string()), want, "[{n}/{label}] control: {f:?}");
        }
    }
}

/// The strict x-restact serviceConfig schema declares every key the on-state
/// emits (the `delegation` member included) and the tokens are in the `features`
/// enum. The schema already declares them (PR 1); this keeps the implementer from
/// emitting a mis-named member. Red today only through the missing `delegation`
/// (asserted present first).
async fn d12_the_on_state_document_is_declared_in_the_x_restact_schema() {
    let b = &backends()[0];
    let doc = crate::discovery::service_config_json(&on(&b.store));
    assert!(
        doc.get("delegation").is_some(),
        "serviceConfig.delegation must be present when advertised: {doc}"
    );
    let schema: Value = serde_json::from_str(include_str!(
        "../../../openapi/x-restact-extension.schema.json"
    ))
    .expect("schema");
    let declared = schema["$defs"]["serviceConfig"]["properties"]
        .as_object()
        .expect("properties");
    for k in doc.as_object().expect("object").keys() {
        assert!(
            declared.contains_key(k),
            "serviceConfig emits `{k}`, which the schema does not declare"
        );
    }
    let enum_ok = |t: &str| schema.to_string().contains(&format!("\"{t}\""));
    assert!(enum_ok("delegated-tokens") && enum_ok("delegated-client-actors"));
    for k in doc["delegation"]
        .as_object()
        .expect("delegation object")
        .keys()
    {
        let props = &declared["delegation"]["properties"];
        assert!(
            props.get(k).is_some(),
            "serviceConfig.delegation.{k} is not declared in the schema"
        );
    }
}

/// The advertisement reaches clients through the real routes: `/.well-known/restact`
/// and the OpenAPI document's `info.x-restact` (one source). Red today.
async fn d12_discovery_and_openapi_over_http_carry_the_advertisement() {
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let d = send(stock(&st), "GET", "/.well-known/restact", None, None).await;
        assert_eq!(d.status, StatusCode::OK, "{}", d.text);
        let f = features(&d.json["service"]);
        assert!(
            f.contains(&"delegated-tokens".to_string()),
            "[{n}] discovery: {f:?}"
        );
        assert_eq!(
            d.json["service"]["delegation"]["revocationLatencySeconds"],
            json!(0),
            "[{n}] {}",
            d.text
        );
        let o = send(stock(&st), "GET", "/openapi.json", None, None).await;
        assert_eq!(o.status, StatusCode::OK);
        let of = features(&o.json["info"]["x-restact"]);
        assert!(
            of.contains(&"delegated-tokens".to_string()),
            "[{n}] the OpenAPI document never advertises less than discovery: {of:?}"
        );
        // CONTROL: switched off, neither document advertises.
        let st_off = off(&b.store);
        let d = send(stock(&st_off), "GET", "/.well-known/restact", None, None).await;
        assert!(
            !features(&d.json["service"]).contains(&"delegated-tokens".to_string()),
            "[{n}] off: {}",
            d.text
        );
    }
}

// =========================================================================
// The stock host: mounting + recognition behind the advertisement
// =========================================================================

/// The stock `build_router` MOUNTS the grants API, the exchange and the redeem
/// when delegation is advertised: alice creates a grant, bob exchanges it (both
/// on the stock router), and `redeem` is mounted (a garbage body is refused, not
/// 404). Red today: every route is the dark 404.
async fn stock_mounts_grants_exchange_and_redeem_when_advertised() {
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let created = send(
            stock(&st),
            "POST",
            "/v1/tokens/grants",
            Some(&token(&alice)),
            Some(json!({"actor": bob})),
        )
        .await;
        assert_eq!(
            created.status,
            StatusCode::CREATED,
            "[{n}] stock POST grants: {}",
            created.text
        );
        let gid = created.json["id"].as_str().unwrap_or_default().to_string();
        let list = send(
            stock(&st),
            "GET",
            "/v1/tokens/grants",
            Some(&token(&alice)),
            None,
        )
        .await;
        assert_eq!(list.status, StatusCode::OK, "[{n}] {}", list.text);
        let x = exchange_on(
            stock(&st),
            &gid,
            &token(&bob),
            Some(([10, 9, 9, 9], 4000).into()),
        )
        .await;
        assert_eq!(x.status, StatusCode::OK, "[{n}] stock exchange: {}", x.text);
        assert_eq!(x.json["subject"], json!(alice), "[{n}] {}", x.text);
        let redeem = send(
            stock(&st),
            "POST",
            "/v1/tokens/grants/redeem",
            None,
            Some(json!({})),
        )
        .await;
        assert_ne!(
            redeem.status,
            StatusCode::NOT_FOUND,
            "[{n}] redeem is mounted on the stock host: {}",
            redeem.text
        );
        assert!(
            redeem.status.is_client_error(),
            "[{n}] a garbage redeem is refused, not served: {}",
            redeem.text
        );
    }
}

/// The stock host RECOGNISES a delegated token when advertised: it acts as the
/// subject (GET and HEAD of alice's owner-only object), the actor's own bearer
/// cannot read it. Red today: the stock router answers every delegated token 401.
/// The ordinary-bearer control is green.
async fn stock_recognises_delegated_tokens_when_advertised() {
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let uri = format!("/v1/{obj}");
        let (_gid, dt) = deleg(&st, &token(&alice), &bob, json!({})).await;
        let control = send(stock(&st), "GET", &uri, Some(&token(&alice)), None).await;
        assert_eq!(
            control.status,
            StatusCode::OK,
            "[{n}] control: the owner's own bearer: {}",
            control.text
        );
        for m in ["GET", "HEAD"] {
            let r = send(stock(&st), m, &uri, Some(&dt), None).await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "[{n}] stock {m} as the subject: {}",
                r.text
            );
        }
        let bobs = send(stock(&st), "GET", &uri, Some(&token(&bob)), None).await;
        assert_ne!(
            bobs.status,
            StatusCode::OK,
            "[{n}] the actor's own bearer adds nothing: {}",
            bobs.text
        );
        // A read-only delegated write is still refused on the stock host (D5):
        let w = send(stock(&st), "PUT", &uri, Some(&dt), Some(json!({"k": "x"}))).await;
        assert_eq!(w.status, StatusCode::FORBIDDEN, "[{n}] {}", w.text);
        assert_eq!(code(&w), "delegation-bound", "[{n}] {}", w.text);
    }
}

/// A delegated token that carries a real grant but no `exp` is refused `401`: the exchange always
/// sets one, so the host never issued it, and dropping `exp` must not buy an unbounded credential.
/// The real token is the positive control, so the refusal is the missing claim and nothing else.
async fn a_delegated_token_without_exp_is_401_even_with_a_real_grant() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let uri = format!("/v1/{obj}");
        let (_gid, dt) = deleg(&st, &token(&alice), &bob, json!({})).await;
        let real = send(stock(&st), "GET", &uri, Some(&dt), None).await;
        assert_eq!(real.status, StatusCode::OK, "[{n}] control: the exchanged token: {}", real.text);

        let payload = URL_SAFE_NO_PAD.decode(dt.split('.').nth(1).expect("payload")).expect("base64");
        let mut claims: Value = serde_json::from_slice(&payload).expect("claims");
        assert!(claims.get("exp").is_some(), "[{n}] the exchange sets exp");
        claims.as_object_mut().expect("object").remove("exp");
        let stripped = crate::auth::mint_hs256(&claims, SECRET);
        let r = send(stock(&st), "GET", &uri, Some(&stripped), None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
        assert!(r.text.contains("missing exp"), "[{n}] the reason is named: {}", r.text);
    }
}

/// D12 off / no signing: every delegation route answers `404` on the stock host
/// (all methods, with and without credentials) and authentication refuses a
/// delegated token `401`, even one correctly signed over a live, exchanged grant
/// in the SAME store (so the `401` is the recognition switch, not the grant).
/// Green today for the 404s and the 401; the positive controls (the on-state
/// serves the very same token, then the off-state refuses it) make it red.
async fn stock_switched_off_is_404_and_401_while_the_on_state_serves_the_same_token() {
    for b in backends() {
        let n = b.name;
        let on_st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&on_st, &token(&alice)).await;
        let uri = format!("/v1/{obj}");
        let (gid, dt) = deleg(&on_st, &token(&alice), &bob, json!({})).await;
        // Positive control (red until mounted + recognised): the on-state serves it.
        let served = send(stock(&on_st), "GET", &uri, Some(&dt), None).await;
        assert_eq!(
            served.status,
            StatusCode::OK,
            "[{n}] the on-state stock host serves the delegated token: {}",
            served.text
        );
        // Same store, same secret, same live grant, switch OFF:
        let off_st = off(&b.store);
        let r = send(stock(&off_st), "GET", &uri, Some(&dt), None).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] off: a delegated token is 401: {}",
            r.text
        );
        for (st, label) in [
            (&off_st, "off"),
            (&state(b.store.clone(), false, true), "no signing"),
        ] {
            for tok in [Some(token(&alice)), None] {
                for (method, u, body) in [
                    (
                        "POST",
                        "/v1/tokens/grants".to_string(),
                        Some(json!({"actor": bob})),
                    ),
                    ("GET", "/v1/tokens/grants".to_string(), None),
                    ("GET", format!("/v1/tokens/grants/{gid}"), None),
                    (
                        "PATCH",
                        format!("/v1/tokens/grants/{gid}"),
                        Some(json!({"read_only": false})),
                    ),
                    ("DELETE", format!("/v1/tokens/grants/{gid}"), None),
                    ("POST", "/v1/tokens/exchange".to_string(), Some(json!({}))),
                ] {
                    let r = send(stock(st), method, &u, tok.as_deref(), body).await;
                    assert_eq!(
                        r.status,
                        StatusCode::NOT_FOUND,
                        "[{n}/{label}] {method} {u} must be 404: {}",
                        r.text
                    );
                }
            }
        }
        // The grant was not touched by any of it.
        assert!(
            crate::tests::grants_tests::stored(&b.store, &gid).is_some(),
            "[{n}] nothing deleted the grant"
        );
    }
}

/// Recognition is per ROUTER, not per state. Two
/// routers built from ONE state keep independent recognition, whichever was built
/// last. Red today: `delegation_recognised` is a shared atomic, so the last
/// router built wins for both.
async fn m8_two_routers_from_one_state_keep_independent_recognition() {
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let uri = format!("/v1/{obj}");
        let (_gid, dt) = deleg(&st, &token(&alice), &bob, json!({})).await;
        let build = |live: bool| crate::build_router_assembled(st.clone(), Vec::new(), live);
        // Live router built FIRST, dark router built LAST ...
        let (live, dark) = (build(true), build(false));
        let r = send(live.clone(), "GET", &uri, Some(&dt), None).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{n}] the live router recognises even though a dark one was built after it: {}",
            r.text
        );
        let r = send(dark.clone(), "GET", &uri, Some(&dt), None).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] the dark router refuses: {}",
            r.text
        );
        // ... and the other order.
        let (dark, live) = (build(false), build(true));
        let r = send(dark, "GET", &uri, Some(&dt), None).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] a dark router built before a live one still refuses: {}",
            r.text
        );
        let r = send(live, "GET", &uri, Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        // The dark router's grants routes are dark and the live one's are mounted, whatever the order.
        let (live, dark) = (build(true), build(false));
        let g = send(dark, "GET", "/v1/tokens/grants", Some(&token(&alice)), None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] {}", g.text);
        let g = send(live, "GET", "/v1/tokens/grants", Some(&token(&alice)), None).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] {}", g.text);
    }
}

/// When delegation is off or unrecognised, a delegated
/// token on an embedder CUSTOM route answers `401` (D12: authentication refuses
/// every delegated token), not `403 delegation-bound`; the handler never runs.
/// Red today: the custom-route error arm refuses a delegated-`aud` bearer `403`
/// on every router. Covers a stock off router, a stock no-signing router and a
/// dark `build_router_assembled(.., false)` router. CONTROLS (green today): an
/// ordinary bearer reaches the handler (a no-credential GET does on the no-signing
/// router, so three handler runs in all); on a RECOGNISING router a revoked
/// delegated token is still refused 403 (D7, M2) and the handler never runs.
async fn n1_a_delegated_token_on_a_custom_route_is_401_when_delegation_is_off() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for b in backends() {
        let n = b.name;
        let on_st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (gid, dt) = deleg(&on_st, &token(&alice), &bob, write_grant()).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let mut hb = crate::HostBuilder::new().register_route(
            "GET",
            "/probe/custom",
            Arc::new(move |_rc: crate::RouteContext| {
                h.fetch_add(1, Ordering::SeqCst);
                Ok(crate::RouteResponse::json(b"{\"ok\":true}".to_vec()))
            }),
        );
        let routes = hb.take_routes();
        let get = |router: axum::Router, tok: String| async move {
            let req = Request::builder()
                .method("GET")
                .uri("/probe/custom")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).to_string())
        };
        let off_st = off(&b.store);
        let nosign = state(b.store.clone(), false, true);
        let routers: Vec<(&str, axum::Router)> = vec![
            (
                "stock off",
                crate::build_router(off_st.clone(), routes.clone()),
            ),
            (
                "stock no signing",
                crate::build_router(nosign, routes.clone()),
            ),
            (
                "dark assembled",
                crate::build_router_assembled(on_st.clone(), routes.clone(), false),
            ),
        ];
        for (label, router) in routers {
            let (s, body) = get(router.clone(), dt.clone()).await;
            assert_eq!(
                s,
                StatusCode::UNAUTHORIZED,
                "[{n}/{label}] D12: a delegated token is 401, not 403 delegation-bound: {body}"
            );
            let (s, body) = get(router.clone(), forge(&alice, &bob, "no-such-grant")).await;
            assert_eq!(
                s,
                StatusCode::UNAUTHORIZED,
                "[{n}/{label}] a forged delegated token too: {body}"
            );
            let (s, body) = get(router.clone(), token(&alice)).await;
            // A router with no signing key cannot verify any bearer, so a presented
            // one is a 401 there; elsewhere the ordinary bearer reaches the handler.
            let want = if label == "stock no signing" { StatusCode::UNAUTHORIZED } else { StatusCode::OK };
            assert_eq!(s, want, "[{n}/{label}] control: an ordinary bearer: {body}");
            if label == "stock no signing" {
                // Positive control: with no credential the handler still runs.
                let req = Request::builder().method("GET").uri("/probe/custom").body(Body::empty()).unwrap();
                let resp = router.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "[{n}/{label}] control: no credential reaches the handler");
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3, "[{n}] the handler ran for the verifiable ordinary-bearer controls only, never for a delegated token");
        // Three runs so far: two ordinary-bearer controls plus the no-credential control.
        // CONTROL (green today): a recognising router keeps M2's 403 for a revoked token.
        let live = crate::build_router_assembled(on_st.clone(), routes, true);
        assert_eq!(
            call(
                &on_st,
                "DELETE",
                &format!("/v1/tokens/grants/{gid}"),
                Some(&token(&alice)),
                None
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        let (s, body) = get(live, dt).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "[{n}] control: on a recognising router a revoked delegated token is still refused 403 (D7): {body}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "[{n}] and the handler did not run"
        );
    }
}

/// M5 / carry (c), pinned choice: the exchange works on the stock host with NO
/// connect info on the request (the in-process router case); mounting does not
/// REFUSE for it. Such a caller is keyed to the one shared `unknown` source
/// (documented in ADR-0109's rate-limit amendment). `serve()` always starts the
/// server with connect info, which is what makes the per-source limit real on
/// the stock host. Red today only through the mounting; the same request through
/// the test router is the green control.
async fn m5_the_exchange_without_connect_info_is_served_not_refused_at_mount() {
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let g = create(&st, &token(&alice), &bob, json!({})).await;
        let gid = g["id"].as_str().unwrap().to_string();
        let control = exchange_on(crate::grants::test_router(&st), &gid, &token(&bob), None).await;
        assert_eq!(
            control.status,
            StatusCode::OK,
            "[{n}] control (test router): {}",
            control.text
        );
        let r = exchange_on(stock(&st), &gid, &token(&bob), None).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{n}] stock, no connect info: {}",
            r.text
        );
    }
}

// =========================================================================
// D9 - edge traces: the event `actor`, `$owner`, no grant id
// =========================================================================

fn event_payloads(bus: &crate::events::EventBus, topic: &str) -> Vec<Value> {
    let (replay, _rx) = bus.subscribe(topic, 0);
    replay
        .iter()
        .map(|e| serde_json::from_str(&e.data).unwrap_or(Value::Null))
        .collect()
}

/// DELEG-TRACES (event half): a data-plane write made BY the delegated request
/// publishes `actor` = the actor beside `subject` = the principal it ran as: on
/// create (`onCreate`), change (`onChange`) and delete (`onDelete`). Event names
/// are unchanged. CONTROL (green today): alice's own writes publish the same
/// events with NO `actor` member at all. Red today: no `actor` on any delegated
/// event. Kills: an `actor` on ordinary writes; an `actor` that is the grant id
/// or the subject; a renamed event.
async fn deleg_traces_a_delegated_data_plane_write_publishes_actor_beside_subject() {
    for b in backends() {
        let n = b.name;
        let (st, bus) = on_with_bus(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (gid, dt) = deleg(&st, &token(&alice), &bob, write_grant()).await;

        // CONTROL: alice's own create + change + delete.
        let own = uniq("own");
        for (m, body, want) in [
            ("PUT", Some(json!({"k": "1"})), StatusCode::CREATED),
            ("PUT", Some(json!({"k": "2"})), StatusCode::NO_CONTENT),
            ("DELETE", None, StatusCode::NO_CONTENT),
        ] {
            let r = call(&st, m, &format!("/v1/{own}"), Some(&token(&alice)), body).await;
            assert_eq!(
                r.status,
                want,
                "[{n}] control {m}: {}",
                r.text
            );
        }
        let ev = event_payloads(&bus, &own);
        let names: Vec<&str> = ev.iter().filter_map(|p| p["event"].as_str()).collect();
        assert_eq!(
            names,
            vec!["onCreate", "onChange", "onDelete"],
            "[{n}] control: the fixed event names: {ev:?}"
        );
        for p in &ev {
            assert_eq!(p["subject"], json!(alice), "[{n}] control: {p}");
            assert!(
                p.get("actor").is_none(),
                "[{n}] an ordinary write publishes no `actor` member: {p}"
            );
        }

        // The delegated request's own writes.
        let obj = uniq("deleg");
        for (m, body, want) in [
            ("PUT", Some(json!({"k": "1"})), "onCreate"),
            ("PUT", Some(json!({"k": "2"})), "onChange"),
            ("DELETE", None, "onDelete"),
        ] {
            let r = call(&st, m, &format!("/v1/{obj}"), Some(&dt), body).await;
            assert_eq!(
                r.status,
                if want == "onCreate" { StatusCode::CREATED } else { StatusCode::NO_CONTENT },
                "[{n}] delegated {m}: {}",
                r.text
            );
            let ev = event_payloads(&bus, &obj);
            let last = ev
                .last()
                .unwrap_or_else(|| panic!("[{n}] no event after {m}"));
            assert_eq!(last["event"], json!(want), "[{n}] {last}");
            assert_eq!(
                last["subject"],
                json!(alice),
                "[{n}] `subject` keeps its meaning, the principal the write ran as: {last}"
            );
            assert_eq!(
                last["actor"],
                json!(bob),
                "[{n}] D9: the delegated write publishes `actor` = the actor ({want}): {last}"
            );
            assert!(
                !last.to_string().contains(&gid),
                "[{n}] no grant id in an event payload: {last}"
            );
        }
    }
}

/// D9: `$owner` of an object created under delegation is the SUBJECT, never the
/// actor, and no representation of it (the `?meta=policy` facet, the object, the
/// write's own headers/body) carries the grant id. PIN of existing behaviour
/// (green today through the recognising test router): it must stay so when the
/// edge is mounted.
async fn control_deleg_traces_a_delegated_create_is_owned_by_the_subject() {
    for b in backends() {
        let n = b.name;
        let st = on(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (gid, dt) = deleg(&st, &token(&alice), &bob, write_grant()).await;
        let obj = uniq("made");
        let put = call(
            &st,
            "PUT",
            &format!("/v1/{obj}"),
            Some(&dt),
            Some(json!({"k": "v"})),
        )
        .await;
        assert_eq!(put.status, StatusCode::CREATED, "[{n}] {}", put.text);
        let hdrs = format!("{:?}", put.headers);
        assert!(
            !hdrs.contains(&gid) && !put.text.contains(&gid),
            "[{n}] no grant id in the write's response: {hdrs} {}",
            put.text
        );
        let meta = call(
            &st,
            "GET",
            &format!("/v1/{obj}?meta=policy"),
            Some(&token(&alice)),
            None,
        )
        .await;
        assert_eq!(meta.status, StatusCode::OK, "[{n}] {}", meta.text);
        assert_eq!(
            meta.json["owner"],
            json!(alice),
            "[{n}] $owner is the subject: {}",
            meta.text
        );
        assert!(
            !meta.text.contains(&bob) && !meta.text.contains(&gid),
            "[{n}] the policy facet names neither the actor nor the grant: {}",
            meta.text
        );
        let got = call(
            &st,
            "GET",
            &format!("/v1/{obj}"),
            Some(&token(&alice)),
            None,
        )
        .await;
        assert!(
            !got.text.contains(&gid) && !format!("{:?}", got.headers).contains(&gid),
            "[{n}] no grant id in the object representation: {}",
            got.text
        );
        // bob's OWN bearer does not own it (the actor stops owning what it builds for a user).
        let bobs = call(
            &st,
            "GET",
            &format!("/v1/{obj}?meta=policy"),
            Some(&token(&bob)),
            None,
        )
        .await;
        assert_ne!(
            bobs.status,
            StatusCode::OK,
            "[{n}] the actor is not the owner: {}",
            bobs.text
        );
    }
}

// =========================================================================
// Multi-node PostgreSQL (D12 "Multi-node", test plan)
// =========================================================================

#[cfg(feature = "postgres")]
fn second_pg_store(budget: crate::pg::test_support::Budget) -> Option<Arc<dyn Store>> {
    match std::env::var("RESTACT_DATABASE_URL") {
        Ok(url) if !url.is_empty() => Some(
            crate::pg::test_support::connect_in(budget, &url)
                .expect("second PostgreSQL connection")
                .store,
        ),
        _ => None,
    }
}

/// Two "nodes": independent states, executors and connections over ONE shared
/// PostgreSQL database. SKIPs (loudly) without `RESTACT_DATABASE_URL`.
#[cfg(feature = "postgres")]
fn two_nodes() -> Option<(crate::tests::grants_tests::Backend, Arc<dyn Store>)> {
    // Both nodes' units come from one reservation made under the exclusive lock, so two-node tests cannot hold one each and wait on the other's.
    let (backends, spare) = crate::tests::grants_tests::backends_exclusive_with_spare(1);
    let pg = backends.into_iter().find(|b| b.name == "postgres")?;
    let other = second_pg_store(spare?)?;
    Some((pg, other))
}

/// A `DELETE` on node A is seen by node B on B's next request (the advertised
/// `revocationLatencySeconds` is 0): B served the delegated token before the
/// delete and refuses it after, on B's STOCK router. Red today for the stock
/// router's lack of mounting (the pre-delete 200 on B); the post-delete refusal
/// is the cross-node pin. Run with `RESTACT_DATABASE_URL` and `--features postgres`.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_revoke_on_one_node_is_seen_by_the_other() {
    let Some((a_backend, b_store)) = two_nodes() else {
        eprintln!("SKIP postgres multi-node: RESTACT_DATABASE_URL unset");
        return;
    };
    let (a, b) = (on(&a_backend.store), on(&b_store));
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let obj = mine(&a, &token(&alice)).await;
    let uri = format!("/v1/{obj}");
    let (gid, dt) = deleg(&a, &token(&alice), &bob, json!({})).await;
    let served = send(stock(&b), "GET", &uri, Some(&dt), None).await;
    assert_eq!(
        served.status,
        StatusCode::OK,
        "node B serves the token node A's exchange issued: {}",
        served.text
    );
    let del = send(
        stock(&a),
        "DELETE",
        &format!("/v1/tokens/grants/{gid}"),
        Some(&token(&alice)),
        None,
    )
    .await;
    assert_eq!(del.status, StatusCode::NO_CONTENT, "{}", del.text);
    let gone = send(stock(&b), "GET", &uri, Some(&dt), None).await;
    assert_eq!(
        gone.status,
        StatusCode::UNAUTHORIZED,
        "node B refuses on its next request (latency 0): {}",
        gone.text
    );
    // And B's own grants API no longer lists it.
    let list = send(
        stock(&b),
        "GET",
        "/v1/tokens/grants",
        Some(&token(&alice)),
        None,
    )
    .await;
    assert!(!list.text.contains(&gid), "{}", list.text);
}

/// A node booted OFF revokes every stored grant for EVERY node (the shared
/// store), and a node running off treats a grant another node created AFTER it
/// booted as not live. Node A boots off (`boot_delegation_switch`); node B (on)
/// then creates and exchanges a fresh grant. B's stock router serves the token
/// (red today: not mounted); A's stock router, which is off, answers 401 and
/// 404 for it; and the grant B held before A's off boot is gone for B too
/// (green today: `delete_all_grants` is in the shared store).
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn pg_an_off_boot_on_one_node_revokes_for_both_and_off_stays_off() {
    let Some((a_backend, b_store)) = two_nodes() else {
        eprintln!("SKIP postgres multi-node: RESTACT_DATABASE_URL unset");
        return;
    };
    let b = on(&b_store);
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let obj = mine(&b, &token(&alice)).await;
    let uri = format!("/v1/{obj}");
    let (old_gid, old_dt) = deleg(&b, &token(&alice), &bob, json!({})).await;
    // Node A boots with the switch off.
    let boot = crate::grants::boot_delegation_switch(a_backend.store.as_ref(), Some("off"));
    assert_eq!(boot, Ok(false));
    let a = off(&a_backend.store);
    assert!(
        crate::tests::grants_tests::stored(&b_store, &old_gid).is_none(),
        "the off boot revoked the grant in the SHARED store, so node B sees it gone"
    );
    let r = send(
        crate::grants::test_router(&b),
        "GET",
        &uri,
        Some(&old_dt),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "node B refuses the token of a grant the off boot revoked: {}",
        r.text
    );
    // B (still on) creates a NEW grant after A booted.
    let (new_gid, new_dt) = deleg(&b, &token(&alice), &bob, json!({})).await;
    let on_b = send(stock(&b), "GET", &uri, Some(&new_dt), None).await;
    assert_eq!(
        on_b.status,
        StatusCode::OK,
        "node B (on) serves its fresh grant: {}",
        on_b.text
    );
    let on_a = send(stock(&a), "GET", &uri, Some(&new_dt), None).await;
    assert_eq!(
        on_a.status,
        StatusCode::UNAUTHORIZED,
        "node A (off) treats every grant as not live, even one created after it booted: {}",
        on_a.text
    );
    let g = send(
        stock(&a),
        "GET",
        &format!("/v1/tokens/grants/{new_gid}"),
        Some(&token(&alice)),
        None,
    )
    .await;
    assert_eq!(
        g.status,
        StatusCode::NOT_FOUND,
        "node A's grants routes are dark: {}",
        g.text
    );
}

/// CONTROL (green today): the same cross-node revoke through the recognising test
/// router on both nodes - the seam the stock-host test above rests on.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn control_pg_a_revoke_on_one_node_is_seen_by_the_other_on_the_test_router() {
    let Some((a_backend, b_store)) = two_nodes() else {
        eprintln!("SKIP postgres multi-node: RESTACT_DATABASE_URL unset");
        return;
    };
    let (a, b) = (on(&a_backend.store), on(&b_store));
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let obj = mine(&a, &token(&alice)).await;
    let uri = format!("/v1/{obj}");
    let (gid, dt) = deleg(&a, &token(&alice), &bob, json!({})).await;
    let served = send(crate::grants::test_router(&b), "GET", &uri, Some(&dt), None).await;
    assert_eq!(served.status, StatusCode::OK, "{}", served.text);
    assert_eq!(
        call(
            &a,
            "DELETE",
            &format!("/v1/tokens/grants/{gid}"),
            Some(&token(&alice)),
            None
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    let gone = send(crate::grants::test_router(&b), "GET", &uri, Some(&dt), None).await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED, "{}", gone.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn d12_delegation_advertisement_and_schema_cases() {
    crate::tests::test_support::run_async_cases!(
        d12_signing_and_switch_on_advertises_both_tokens_and_the_delegation_config,
        d12_without_signing_nothing_is_advertised,
        d12_switched_off_advertises_nothing,
        d12_delegated_prefixes_is_never_advertised_and_client_actors_need_the_base_token,
        d12_identity_actor_is_advertised_only_alongside_delegated_tokens,
        mcp_delegated_tokens_is_advertised_only_with_the_facet_and_live_delegation,
        d12_identity_actor_reaches_the_discovery_documents,
        d12_the_on_state_document_is_declared_in_the_x_restact_schema,
        d12_discovery_and_openapi_over_http_carry_the_advertisement,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stock_delegation_mounting_and_recognition_cases() {
    crate::tests::test_support::run_async_cases!(
        stock_mounts_grants_exchange_and_redeem_when_advertised,
        stock_recognises_delegated_tokens_when_advertised,
        a_delegated_token_without_exp_is_401_even_with_a_real_grant,
        stock_switched_off_is_404_and_401_while_the_on_state_serves_the_same_token,
        m8_two_routers_from_one_state_keep_independent_recognition,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delegation_custom_route_exchange_and_trace_cases() {
    crate::tests::test_support::run_async_cases!(
        n1_a_delegated_token_on_a_custom_route_is_401_when_delegation_is_off,
        m5_the_exchange_without_connect_info_is_served_not_refused_at_mount,
        deleg_traces_a_delegated_data_plane_write_publishes_actor_beside_subject,
        control_deleg_traces_a_delegated_create_is_owned_by_the_subject,
    );
}
