//! The operator names the claims for roles and groups (ADR-0026).

use std::sync::{Arc, OnceLock};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt;

use super::*;
use crate::telemetry::facade::TARGET_AUTH;
use crate::telemetry::test_capture::CaptureLayer;

const ROLES: &str = "RESTACT_OIDC_ROLES_CLAIM";
const GROUPS: &str = "RESTACT_OIDC_GROUPS_CLAIM";
/// Every value a token carries holds this, so a line that quotes one is caught.
const MARK: &str = "zq7";
const SUBJECT: &str = "zq7-subject@example.test";
const ISSUER: &str = "https://issuer.claims.test/";
const AUDIENCE: &str = "claims-aud";
const NOW: u64 = TEST_NOW;
const PROBE: &str = "capture probe";

struct Signer {
    jwks: String,
    key: jsonwebtoken::EncodingKey,
}

fn signer() -> &'static Signer {
    static SIGNER: OnceLock<Signer> = OnceLock::new();
    SIGNER.get_or_init(|| {
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
        let raw = rcgen::PublicKeyData::der_bytes(&kp).to_vec();
        let b64 = |b: &[u8]| URL_SAFE_NO_PAD.encode(b);
        let jwks = json!({"keys": [{"kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig",
            "kid": "claims-1", "x": b64(&raw[1..33]), "y": b64(&raw[33..65])}]})
        .to_string();
        Signer { jwks, key: jsonwebtoken::EncodingKey::from_ec_der(&kp.serialize_der()) }
    })
}

/// A signed token with the members of `extra` added to the required claims.
fn token(extra: Value) -> String {
    let mut claims = json!({"sub": SUBJECT, "iss": ISSUER, "aud": AUDIENCE,
        "exp": NOW + 100_000, "nbf": NOW - 10, "iat": NOW - 10});
    for (k, v) in extra.as_object().expect("an object of claims") {
        claims[k] = v.clone();
    }
    let mut header = jsonwebtoken::Header::new(Algorithm::ES256);
    header.kid = Some("claims-1".into());
    jsonwebtoken::encode(&header, &claims, &signer().key).expect("sign")
}

fn name(variable: &str, value: &str) -> ClaimName {
    ClaimName::parse(variable, value, "sub").expect("a legal claim name")
}

/// A verifier on the request path, with every thread's log captured.
struct Bench {
    verifier: Arc<OidcVerifier>,
    rt: tokio::runtime::Runtime,
    layer: CaptureLayer,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Bench {
    fn new(roles: Option<&str>, groups: Option<&str>) -> Self {
        let cfg = OidcConfig {
            issuer: ISSUER.into(),
            jwks_url: "https://issuer.claims.test/jwks".into(),
            audience: AUDIENCE.into(),
            header: OidcConfig::default_header(),
            subject_claim: OidcConfig::default_subject_claim(),
            ttl_secs: DEFAULT_JWKS_TTL_SECS,
            roles_claim: roles.map(|v| name(ROLES, v)),
            groups_claim: groups.map(|v| name(GROUPS, v)),
        };
        let verifier = Arc::new(OidcVerifier::new(&cfg, Arc::new(StaticJwksProvider::from_jwks_json(&signer().jwks))));
        let layer = CaptureLayer::new();
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(layer.clone()));
        let guard = tracing::dispatcher::set_default(&dispatch);
        // The signature is checked on a pool thread, which would otherwise log past the capture.
        let on_pool = dispatch.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&on_pool)))
            .build()
            .expect("runtime");
        tracing::callsite::rebuild_interest_cache();
        rt.block_on(async {
            tokio::task::spawn_blocking(|| tracing::info!(target: TARGET_AUTH, "{}", PROBE)).await.expect("probe")
        });
        let bench = Self { verifier, rt, layer, _guard: guard };
        assert!(
            bench.layer.events().iter().any(|e| e.fields.get("message").map(String::as_str) == Some(PROBE)),
            "the capture does not see pool threads"
        );
        bench
    }

    fn verify(&self, token: &str, now: u64) -> Result<Principal, OidcError> {
        self.rt.block_on(self.verifier.clone().verify_async(token.to_string(), now)).expect("blocking task")
    }

    fn principal(&self, claims: Value, now: u64) -> Principal {
        self.verify(&token(claims), now).expect("a valid token")
    }

    /// (level, message) of every authentication line, oldest first.
    fn lines(&self) -> Vec<(String, String)> {
        self.layer
            .events()
            .iter()
            .filter(|e| e.target == TARGET_AUTH)
            .map(|e| (e.level.clone(), e.fields.get("message").cloned().unwrap_or_default()))
            .filter(|(_, m)| m != PROBE)
            .collect()
    }

    /// No field of any event holds a claim value, the subject or a part of the token.
    fn assert_nothing_leaked(&self, token: &str) {
        for event in self.layer.events() {
            for value in event.fields.values() {
                assert!(!value.contains(MARK), "a line holds a claim value or the subject");
                for part in token.split('.') {
                    assert!(!value.contains(part), "a line holds part of the token");
                }
            }
        }
    }
}

fn warn(variable: &str, found: &str, count: u64) -> (String, String) {
    let what = if variable == ROLES { "roles" } else { "groups" };
    let tokens = if count == 1 { "token" } else { "tokens" };
    let text =
        format!("{variable}: the claim is {found}, not a list of strings; the caller has no {what} ({count} {tokens})");
    ("WARN".into(), text)
}

fn info(variable: &str, count: u64) -> (String, String) {
    let tokens = if count == 1 { "token" } else { "tokens" };
    ("INFO".into(), format!("{variable}: no token has carried this claim yet ({count} {tokens} without it)"))
}

#[derive(Clone, Copy)]
enum Want {
    List(&'static [&'static str]),
    /// No roles, and a warning that names this JSON type.
    Wrong(&'static str),
    /// A list with another entry; the wording of what was found is free.
    Mixed,
    Absent,
}

/// Runs every form of a claim for roles and groups, with the variable set and not set.
#[test]
fn every_form_of_the_claim_gives_its_roles_or_groups_and_its_line() {
    let rows: Vec<(&str, Option<Value>, Want)> = vec![
        ("list", Some(json!(["zq7-a", "zq7-a", "zq7-b"])), Want::List(&["zq7-a", "zq7-a", "zq7-b"])),
        ("empty list", Some(json!([])), Want::List(&[])),
        ("string", Some(json!("zq7-admin zq7-user")), Want::Wrong("a string")),
        ("number", Some(json!(987_654_321)), Want::Wrong("a number")),
        ("boolean", Some(json!(true)), Want::Wrong("a boolean")),
        ("object", Some(json!({"zq7-k": "zq7-v"})), Want::Wrong("an object")),
        ("null", Some(Value::Null), Want::Wrong("null")),
        ("number in the list", Some(json!(["zq7-a", 987_654_321, "zq7-b"])), Want::Mixed),
        ("null in the list", Some(json!(["zq7-a", null])), Want::Mixed),
        ("list in the list", Some(json!([["zq7-a"]])), Want::Mixed),
        ("absent", None, Want::Absent),
    ];
    let mut failures = Vec::new();
    for (variable, claim) in [(ROLES, "roles"), (GROUPS, "groups")] {
        for set in [false, true] {
            for (row, value, want) in &rows {
                let label = format!("{variable} set={set} {row}");
                let named = set.then_some(if variable == ROLES { "zq7roles" } else { "zq7groups" });
                let (roles, groups) = if variable == ROLES { (named, None) } else { (None, named) };
                let bench = Bench::new(roles, groups);
                let key = named.unwrap_or(claim);
                let claims = value.as_ref().map_or_else(|| json!({}), |v| json!({ key: v }));
                let t = token(claims);
                let p = bench.verify(&t, NOW).expect("the caller is signed in whatever the claim holds");
                assert_eq!(p.subject.as_deref(), Some(SUBJECT), "{label}");
                let got = if variable == ROLES { &p.roles } else { &p.groups };
                let expected: &[&str] = match want {
                    Want::List(l) => l,
                    _ => &[],
                };
                if got != expected {
                    failures.push(format!("{label}: got {} entries, want {}", got.len(), expected.len()));
                }
                // The other variable is not set and its claim is absent, so it says nothing.
                let lines = bench.lines();
                let ok = match want {
                    Want::List(_) => lines.is_empty(),
                    Want::Wrong(found) => lines == [warn(variable, found, 1)],
                    Want::Mixed => {
                        let (_, frame) = warn(variable, "\0", 1);
                        let (head, tail) = frame.split_once('\0').expect("frame");
                        matches!(lines.as_slice(), [(level, m)]
                            if level == "WARN" && m.starts_with(head) && m.ends_with(tail))
                    }
                    Want::Absent if set => lines == [info(variable, 1)],
                    Want::Absent => lines.is_empty(),
                };
                if !ok {
                    failures.push(format!("{label}: lines {lines:?}"));
                }
                if !matches!(value, Some(Value::Bool(_))) {
                    bench.assert_nothing_leaked(&t);
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_claim_is_found_by_its_name_or_by_its_pointer() {
    let cases: [(&str, Value); 6] = [
        ("memberships", json!({"memberships": ["zq7-r"]})),
        ("https://example.com/roles", json!({"https://example.com/roles": ["zq7-r"]})),
        ("/realm_access/roles", json!({"realm_access": {"roles": ["zq7-r"]}})),
        ("/a~1b/m~0n", json!({"a/b": {"m~n": ["zq7-r"]}})),
        ("/~1name", json!({"/name": ["zq7-r"]})),
        ("realm_access.roles", json!({"realm_access.roles": ["zq7-r"], "realm_access": {"roles": ["zq7-no"]}})),
    ];
    for (value, claims) in cases {
        let p = Bench::new(Some(value), None).principal(claims.clone(), NOW);
        assert_eq!(p.roles, ["zq7-r"], "roles from {value}");
        let p = Bench::new(None, Some(value)).principal(claims, NOW);
        assert_eq!(p.groups, ["zq7-r"], "groups from {value}");
    }
}

#[test]
fn the_named_claim_replaces_the_default_and_nothing_is_merged() {
    let bench = Bench::new(Some("app_roles"), Some("teams"));
    let both = json!({"roles": ["zq7-old"], "app_roles": ["zq7-new"], "groups": ["zq7-g-old"], "teams": ["zq7-g-new"]});
    let p = bench.principal(both, NOW);
    assert_eq!(p.roles, ["zq7-new"]);
    assert_eq!(p.groups, ["zq7-g-new"]);
    // A token with only the default claims gives nothing, so a user cannot fall back to them.
    let p = bench.principal(json!({"roles": ["zq7-old"], "groups": ["zq7-g-old"]}), NOW);
    assert!(p.roles.is_empty() && p.groups.is_empty(), "the default claim still counts");
}

#[test]
fn both_variables_may_name_one_claim() {
    let bench = Bench::new(Some("/realm_access/roles"), Some("/realm_access/roles"));
    let p = bench.principal(json!({"realm_access": {"roles": ["zq7-x"]}}), NOW);
    assert_eq!(p.roles, ["zq7-x"]);
    assert_eq!(p.groups, ["zq7-x"]);
    assert!(bench.lines().is_empty());
}

/// RFC 6901: a number indexes an array; any other step into an array or a scalar finds no claim.
#[test]
fn a_pointer_that_stops_half_way_finds_no_claim() {
    let found = json!({"orgs": [{"roles": ["zq7-r"]}]});
    let bench = Bench::new(Some("/orgs/0/roles"), None);
    assert_eq!(bench.principal(found, NOW).roles, ["zq7-r"]);
    let cases = [
        ("/orgs/roles", json!({"orgs": [{"roles": ["zq7-r"]}], "roles": ["zq7-r"]})),
        ("/orgs/9/roles", json!({"orgs": [{"roles": ["zq7-r"]}]})),
        ("/realm_access/roles", json!({"realm_access": "zq7-scalar", "roles": ["zq7-r"]})),
        ("/realm_access/roles/deeper", json!({"realm_access": {"roles": 987_654_321}})),
    ];
    for (pointer, claims) in cases {
        let bench = Bench::new(Some(pointer), None);
        let t = token(claims);
        let p = bench.verify(&t, NOW).expect("signed in");
        assert!(p.roles.is_empty(), "{pointer}");
        assert_eq!(bench.lines(), [info(ROLES, 1)], "{pointer}");
        bench.assert_nothing_leaked(&t);
    }
}

/// The clock is the verification time: a line at once, then one per ten minutes with the count.
#[test]
fn a_warning_comes_at_once_and_then_every_ten_minutes_for_each_variable() {
    let bench = Bench::new(None, None);
    let roles = json!({"roles": "zq7-admin"});
    bench.principal(roles.clone(), NOW);
    bench.principal(roles.clone(), NOW + 1);
    // Groups have a window of their own.
    bench.principal(json!({"groups": "zq7-team"}), NOW + 2);
    bench.principal(roles.clone(), NOW + 599);
    assert_eq!(bench.lines(), [warn(ROLES, "a string", 1), warn(GROUPS, "a string", 1)]);
    bench.principal(roles.clone(), NOW + 600);
    assert_eq!(bench.lines().last(), Some(&warn(ROLES, "a string", 3)));
    assert_eq!(bench.lines().len(), 3);
    bench.principal(roles, NOW + 601);
    assert_eq!(bench.lines().len(), 3, "the window starts again");
}

#[test]
fn a_missing_claim_is_counted_until_one_token_has_carried_it() {
    let bench = Bench::new(Some("app_roles"), Some("teams"));
    let none = json!({"teams": ["zq7-t"]});
    bench.principal(none.clone(), NOW);
    bench.principal(none.clone(), NOW + 1);
    assert_eq!(bench.lines(), [info(ROLES, 1)]);
    bench.principal(none.clone(), NOW + 600);
    assert_eq!(bench.lines(), [info(ROLES, 1), info(ROLES, 2)]);
    bench.principal(json!({"app_roles": ["zq7-r"], "teams": ["zq7-t"]}), NOW + 601);
    bench.principal(none, NOW + 5_000);
    assert_eq!(bench.lines().len(), 2, "the claim has been seen, so its absence says nothing");
    bench.principal(json!({}), NOW + 9_000);
    assert_eq!(bench.lines().len(), 2, "both claims have been seen");
}

#[test]
fn a_claim_of_a_wrong_form_counts_as_carried() {
    let bench = Bench::new(Some("app_roles"), None);
    bench.principal(json!({"app_roles": "zq7-admin"}), NOW);
    bench.principal(json!({}), NOW + 700);
    assert_eq!(bench.lines(), [warn(ROLES, "a string", 1)]);
}

/// The cheap pre-check sees each token first, so a line or a count there would be doubled.
#[test]
fn the_pre_check_logs_nothing_and_counts_nothing() {
    let bench = Bench::new(Some("app_roles"), Some("teams"));
    let wrong = token(json!({"app_roles": "zq7-admin"}));
    for _ in 0..3 {
        bench.verifier.verify_cached(&wrong, NOW).expect("cached key");
    }
    bench.verifier.verify_cached(&token(json!({"teams": ["zq7-t"]})), NOW).expect("cached key");
    assert!(bench.lines().is_empty(), "the pre-check logged");
    bench.verify(&wrong, NOW).expect("signed in");
    assert_eq!(bench.lines(), [warn(ROLES, "a string", 1), info(GROUPS, 1)]);
}

/// A token that fails verification was not proven to come from the issuer, so nobody can flood or steer the log with one.
#[test]
fn a_refused_token_logs_no_claim_line() {
    let bench = Bench::new(Some("app_roles"), Some("teams"));
    let good = token(json!({"app_roles": "zq7-admin"}));
    let tampered = format!("{}AAAA", &good[..good.len() - 4]);
    assert!(bench.verify(&tampered, NOW).is_err());
    assert!(bench.verify(&good, NOW + 200_000).is_err(), "expired");
    assert!(bench.lines().is_empty());
    bench.verify(&good, NOW).expect("valid");
    assert_eq!(bench.lines().first(), Some(&warn(ROLES, "a string", 1)));
}

/// `claim:` matchers read scalar claims by their own name, whatever is named here.
#[test]
fn scalar_claims_and_scopes_do_not_change() {
    let bench = Bench::new(Some("dept"), None);
    let p = bench.principal(json!({"dept": "zq7-eng", "level": 7, "scope": "read write"}), NOW);
    assert_eq!(p.claims.get("dept").map(String::as_str), Some("zq7-eng"));
    assert_eq!(p.claims.get("level").map(String::as_str), Some("7"));
    assert_eq!(p.scopes, ["read", "write"]);
}

#[test]
fn a_claim_name_that_cannot_work_is_refused() {
    let reserved = ["iss", "sub", "aud", "exp", "nbf", "iat", "jti", "scope", "act", "preferred_username"];
    let mut bad: Vec<String> = Vec::new();
    for claim in reserved {
        bad.extend([claim.to_string(), format!("/{claim}"), format!("/{claim}/zq7inner")]);
    }
    let fixed = [
        "",
        "   ",
        " zq7roles",
        "zq7roles ",
        "\u{a0}zq7roles",
        "zq7\troles",
        "zq7\u{7f}roles",
        "zq7\u{85}roles",
        "/zq7/a\n",
        "/zq7~2",
        "/zq7~",
        "/~zq7",
        "/",
        "//zq7",
        "/zq7//b",
        "/zq7/",
    ];
    bad.extend(fixed.iter().map(|s| s.to_string()));
    let mut accepted = Vec::new();
    for variable in [ROLES, GROUPS] {
        for value in &bad {
            match ClaimName::parse(variable, value, "preferred_username") {
                Ok(_) => accepted.push(format!("{variable}={value:?}")),
                Err(e) => {
                    assert!(e.contains(variable), "the refusal of {value:?} must name {variable}: {e}");
                    assert!(!e.contains("zq7"), "the refusal must not quote the value");
                }
            }
        }
    }
    assert!(accepted.is_empty(), "accepted: {}", accepted.join(", "));
}

#[test]
fn a_legal_claim_name_is_accepted() {
    let good = [
        "roles",
        "realm_access.roles",
        "https://example.com/roles",
        "app roles",
        "a~2",
        "subject",
        "Sub",
        "/realm_access/roles",
        "/a~1b/m~0n",
        "/~1name",
        "/orgs/0/sub",
    ];
    for value in good {
        assert!(ClaimName::parse(ROLES, value, "preferred_username").is_ok(), "{value:?} must be accepted");
    }
}
