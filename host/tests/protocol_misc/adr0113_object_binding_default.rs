//! restact#282 (hardening batch, tests first): a host with
//! authentication configured defaults `RESTACT_OBJECT_BINDING` to `strict`; an
//! explicit `implicit` stays possible and boots with a `warning:`; an unrecognized
//! value on an authenticated host falls back CLOSED (`strict`). Black-box: each case
//! boots the real `restactd` binary and reads the advertised mode from discovery
//! (`objectBinding`) and the boot diagnostics from stderr.
//!
//! "Authentication configured" is the draft's own phrase (§Authorization), i.e. ANY
//! of `RESTACT_JWT_SECRET`, the OIDC verifier set, or `RESTACT_TRUSTED_IDENTITY_HEADER`.
//!
//! The §2.2 resolver table and the one-predicate unit tests (plan §4.2 B1) are NOT
//! written as unit tests here: they would have to invent function names that do not
//! exist yet, and a non-compiling test target would make every red here a wrong-reason
//! red. This file pins the same table through the only stable seam (the binary). The
//! implementer should add the small unit tests next to the resolver they write; the
//! row names below map 1:1 onto the §2.2 table.

use crate::c7a_host;

use c7a_host::HostProc;

/// The §2.3 warning, character for character (plan §2.3).
const IMPLICIT_WARNING: &str = "warning: RESTACT_OBJECT_BINDING=implicit on a host with authentication configured: any caller can bind verbs, reserved accessors, lifecycle hooks and property declarations on objects it does not own; unset it to use the default strict. Under implicit binding the ancestor-creation guard is on only with RESTACT_POLICY_INHERITANCE";

const SECRET: &str = "adr0113-secret-padding-to-32-bytes";

fn discovery_mode(host: &HostProc) -> String {
    let body = ureq::get(&format!("{}/.well-known/restact", host.base))
        .call()
        .expect("discovery")
        .into_body()
        .read_to_string()
        .expect("discovery body");
    let v: serde_json::Value = serde_json::from_str(&body).expect("discovery json");
    find_key(&v, "objectBinding").expect("objectBinding advertised in discovery")
}

fn find_key(v: &serde_json::Value, key: &str) -> Option<String> {
    match v {
        serde_json::Value::Object(m) => m
            .get(key)
            .and_then(|x| x.as_str().map(str::to_string))
            .or_else(|| m.values().find_map(|c| find_key(c, key))),
        serde_json::Value::Array(a) => a.iter().find_map(|c| find_key(c, key)),
        _ => None,
    }
}

fn binding_warnings(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter(|l| l.starts_with("warning:") && l.contains("RESTACT_OBJECT_BINDING"))
        .map(str::to_string)
        .collect()
}

// ---- authenticated + unset -> strict -------------------------------------------------

/// Row 2: unset + JWT secret -> `strict`, no binding warning. RED today (`implicit`).
fn jwt_secret_and_unset_binding_defaults_to_strict() {
    let host = HostProc::start(&[("RESTACT_JWT_SECRET", SECRET)]);
    assert_eq!(discovery_mode(&host), "strict", "stderr:\n{}", host.stderr_text());
    assert!(binding_warnings(&host.stderr_text()).is_empty(), "{}", host.stderr_text());
}

/// An EMPTY value counts as unset (plan §2.2 row 1/2). RED today.
fn jwt_secret_and_empty_binding_defaults_to_strict() {
    let host = HostProc::start(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "")]);
    assert_eq!(discovery_mode(&host), "strict", "stderr:\n{}", host.stderr_text());
}

/// The trusted identity header alone is "authentication configured". RED today.
fn trusted_header_only_defaults_to_strict() {
    let host = HostProc::start(&[("RESTACT_TRUSTED_IDENTITY_HEADER", "X-Forwarded-User")]);
    assert_eq!(discovery_mode(&host), "strict", "stderr:\n{}", host.stderr_text());
}

/// The OIDC verifier set alone is "authentication configured" (JWKS is fetched lazily,
/// never at boot). RED today.
fn oidc_only_defaults_to_strict() {
    let host = HostProc::start(&[
        ("RESTACT_OIDC_ISSUER", "https://issuer.example.test"),
        ("RESTACT_OIDC_JWKS_URL", "http://localhost:1/jwks"),
        ("RESTACT_OIDC_AUDIENCE", "test-aud"),
    ]);
    assert_eq!(discovery_mode(&host), "strict", "stderr:\n{}", host.stderr_text());
}

// ---- explicit values -------------------------------------------------------------------

/// Row 4: explicit `implicit` on an authenticated host is honored, with exactly one
/// §2.3 `warning:` (warning only, no refusal). The warning half is RED today.
fn explicit_implicit_on_an_authenticated_host_is_honored_with_a_warning() {
    let host = HostProc::start(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "implicit")]);
    let stderr = host.stderr_text();
    assert_eq!(discovery_mode(&host), "implicit", "stderr:\n{stderr}");
    let w = binding_warnings(&stderr);
    assert_eq!(w, vec![IMPLICIT_WARNING.to_string()], "full stderr:\n{stderr}");
}

/// Explicit `strict` on an authenticated host: as given, no warning.
fn explicit_strict_on_an_authenticated_host_warns_nothing() {
    let host = HostProc::start(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "strict")]);
    assert_eq!(discovery_mode(&host), "strict");
    assert!(binding_warnings(&host.stderr_text()).is_empty(), "{}", host.stderr_text());
}

/// The removed `auto-create` mode is refused at boot, not mapped to a fallback: an operator who asked
/// for a coupled host must not silently get an uncoupled one. The refusal names `strict`, on an
/// authenticated host and on an open one, before any port is bound.
fn explicit_auto_create_refuses_boot_and_names_strict() {
    for env in [
        vec![("RESTACT_OBJECT_BINDING", "auto-create")],
        vec![("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", "auto-create")],
    ] {
        let (stderr, status) = c7a_host::spawn_expect_exit(&env, std::time::Duration::from_secs(30));
        let status =
            status.unwrap_or_else(|| panic!("the host must exit by itself, not keep serving: {env:?}\n{stderr}"));
        assert!(!status.success(), "{env:?}: exit must be non-zero: {status:?}\n{stderr}");
        assert!(
            stderr.contains("RESTACT_OBJECT_BINDING=auto-create") && stderr.contains("strict"),
            "{env:?}: the refusal names the removed value and strict:\n{stderr}"
        );
    }
}

/// Row 7: an unrecognized value (including wrong case) on an authenticated host falls
/// back CLOSED to `strict`, with the existing "not recognized" warning naming `strict`.
/// RED today (falls back to `implicit`).
fn unrecognized_binding_on_an_authenticated_host_falls_back_to_strict() {
    for raw in ["bogus", "Implicit"] {
        let host = HostProc::start(&[("RESTACT_JWT_SECRET", SECRET), ("RESTACT_OBJECT_BINDING", raw)]);
        let stderr = host.stderr_text();
        assert_eq!(discovery_mode(&host), "strict", "{raw}: stderr:\n{stderr}");
        let w = binding_warnings(&stderr);
        assert_eq!(w.len(), 1, "{raw}: {stderr}");
        assert!(
            w[0].starts_with(&format!("warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized"))
                && w[0].ends_with("using strict (the default for an authenticated host)"),
            "{raw}: {}",
            w[0]
        );
    }
}

// ---- anonymous hosts are unchanged ------------------------------------------------------

/// Rows 1, 3, 6: no authentication configured. Unset and explicit `implicit` stay
/// `implicit` with NO binding warning; an unrecognized value still falls back to
/// `implicit` (the existing line, byte-identical). PASSES today; pins "anonymous is unchanged".
fn anonymous_host_binding_resolution_is_unchanged() {
    let host = HostProc::start(&[]);
    assert_eq!(discovery_mode(&host), "implicit");
    assert!(binding_warnings(&host.stderr_text()).is_empty());
    drop(host);

    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "implicit")]);
    assert_eq!(discovery_mode(&host), "implicit");
    assert!(binding_warnings(&host.stderr_text()).is_empty(), "{}", host.stderr_text());
    drop(host);

    let host = HostProc::start(&[("RESTACT_OBJECT_BINDING", "bogus")]);
    assert_eq!(discovery_mode(&host), "implicit");
    let w = binding_warnings(&host.stderr_text());
    assert_eq!(
        w,
        vec!["warning: RESTACT_OBJECT_BINDING='bogus' is not recognized (expected implicit|strict); using implicit"
            .to_string()]
    );
}

// ---- server process only ---------------------------------------------------------------

/// The §2.3 warning is emitted by the SERVER process only, never by a re-exec'd
/// `RESTACT_WORKER`. Under `RESTACT_ISOLATION=process` every invocation spawns a worker
/// that inherits the same environment; the warning must still appear exactly once.
/// RED today only in that the warning is absent entirely (the count assertion is the
/// pin that must survive the fix); the worker spawn is proven by the per-spawn
/// coordinator line.
fn the_implicit_warning_is_not_repeated_by_worker_processes() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let Some(runner) = c7a_host::require_js_runner() else { return };
    let runner = runner.to_string_lossy().into_owned();
    let host = HostProc::start(&[
        ("RESTACT_JS_RUNNER_WASM", runner.as_str()),
        ("RESTACT_JWT_SECRET", SECRET),
        ("RESTACT_OBJECT_BINDING", "implicit"),
        ("RESTACT_ISOLATION", "process"),
    ]);
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(format!(
        r#"{{"sub":"alice","exp":{}}}"#,
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400
    ));
    let mut mac = <Hmac<Sha256>>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    let token = format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()));
    let dep = ureq::post(&format!("{}/act/modules", host.base))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "text/javascript")
        .query("verb", "wk:echo")
        .query("kind", "action")
        .query("lang", "text/javascript")
        // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
        .query("wall_ms", "30000")
        .send(r#"function invoke(i){ return "hi"; }"#);
    assert_eq!(c7a_host::status_of(dep), 201);
    for _ in 0..2 {
        let r = ureq::post(&format!("{}/act/wk:echo", host.base))
            .header("Authorization", &format!("Bearer {token}"))
            .send("x");
        assert_eq!(c7a_host::status_of(r), 200);
    }
    let stderr = host.stderr_text();
    let spawns = stderr.lines().filter(|l| l.starts_with("coordinator: cross-process advisory locks")).count();
    assert!(spawns >= 2, "a worker must have been spawned (parent boot + >=1 worker): {stderr}");
    let w = binding_warnings(&stderr);
    assert_eq!(w, vec![IMPLICIT_WARNING.to_string()], "exactly one, from the server process only:\n{stderr}");
}

#[test]
fn adr0113_object_binding_default_batch_01() {
    batch!(
        jwt_secret_and_unset_binding_defaults_to_strict,
        jwt_secret_and_empty_binding_defaults_to_strict,
        trusted_header_only_defaults_to_strict,
    );
}

#[test]
fn adr0113_object_binding_default_batch_02() {
    batch!(
        oidc_only_defaults_to_strict,
        explicit_implicit_on_an_authenticated_host_is_honored_with_a_warning,
        explicit_strict_on_an_authenticated_host_warns_nothing,
    );
}

#[test]
fn adr0113_object_binding_default_batch_03() {
    batch!(
        explicit_auto_create_refuses_boot_and_names_strict,
        unrecognized_binding_on_an_authenticated_host_falls_back_to_strict,
        anonymous_host_binding_resolution_is_unchanged,
    );
}

#[test]
fn adr0113_object_binding_default_batch_04() {
    batch!(the_implicit_warning_is_not_repeated_by_worker_processes,);
}
