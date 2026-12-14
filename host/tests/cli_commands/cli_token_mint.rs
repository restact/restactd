//! restact#505: `restactd token mint` (see docs/guides/authentication.md). Black-box against the
//! built binary, plus round trips through a live host under HS256 auth.
//!
//! Every refusal test runs a passing control with the same secret first, so a refusal here is a
//! refusal of the input and not of an unknown subcommand (which would also exit 2).

use crate::private_tempdir;
use crate::bound_port;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bound_port::BoundHost;
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const SECRET: &str = "cli-mint-test-secret-0123456789abcdef-xyz";
const OTHER_SECRET: &str = "a-different-secret-0123456789abcdef-qrs";
/// The public example value from the docs: long enough for the floor, refused by exact match.
const PLACEHOLDER_SECRET: &str = "replace-with-at-least-32-random-bytes";

const CAP: &str = "RESTACT_JWT_MAX_TTL_SECS";

fn mint_env(args: &[&str], secret: Option<&str>) -> Output {
    mint_env_cap(args, secret, None)
}

/// As `mint_env`, with `RESTACT_JWT_MAX_TTL_SECS` set to `cap` (unset when `None`).
fn mint_env_cap(args: &[&str], secret: Option<&str>, cap: Option<&str>) -> Output {
    let d = private_tempdir::private_tempdir();
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.args(["token", "mint"])
        .args(args)
        // A subcommand never boots a server: if it did, this bind refusal would exit 1.
        .env("RESTACT_BIND", "not-an-address")
        .env("RESTACT_DATA_DIR", d.path().join("must-not-exist"))
        .env_remove("RESTACT_JWT_SECRET")
        .env_remove(CAP)
        .env_remove("RESTACT_TRUSTED_IDENTITY_HEADER")
        .env_remove("RESTACT_TRUSTED_ROLES_HEADER")
        .env_remove("RESTACT_TRUSTED_SCOPES_HEADER")
        .env_remove("RESTACT_TRUSTED_GROUPS_HEADER")
        .stdin(Stdio::null());
    if let Some(s) = secret {
        c.env("RESTACT_JWT_SECRET", s);
    }
    if let Some(v) = cap {
        c.env(CAP, v);
    }
    let o = c.output().expect("spawn restactd");
    assert!(
        !d.path().join("must-not-exist").exists(),
        "token mint must not create a data dir"
    );
    o
}

fn mint(args: &[&str]) -> Output {
    mint_env(args, Some(SECRET))
}

/// A refused mint under `cap` (`None` = the default environment): exit 2, no token on stdout, the
/// secret absent, and one stderr line, which is returned.
fn refused_cap(args: &[&str], cap: Option<&str>, what: &str) -> String {
    let o = mint_env_cap(args, Some(SECRET), cap);
    assert_eq!(o.status.code(), Some(2), "{what}: exit 2; stdout {:?} stderr {:?}", out(&o), err(&o));
    assert_eq!(out(&o), "", "{what}: nothing on stdout, so no token to misuse");
    let e = err(&o);
    assert_eq!(e.lines().count(), 1, "{what}: one stderr line: {e:?}");
    assert!(!e.contains(SECRET), "{what}: the secret never appears in output");
    e
}

/// A mint that succeeds under `cap`, returning its `exp`, checked against `secs` from now.
fn minted_exp(args: &[&str], cap: Option<&str>, secs: u64) -> u64 {
    let b = now();
    let o = mint_env_cap(args, Some(SECRET), cap);
    let exp = payload(&token_of(&o))["exp"].as_u64().expect("exp");
    assert!(exp >= b + secs && exp <= now() + secs, "exp {exp} is {secs} s from now");
    exp
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// The token a successful mint printed: exactly one line, nothing else on either stream.
fn token_of(o: &Output) -> String {
    assert_eq!(
        o.status.code(),
        Some(0),
        "mint exit 0; stdout {:?} stderr {:?}",
        out(o),
        err(o)
    );
    assert_eq!(err(o), "", "stderr silent on success");
    let s = out(o);
    assert!(s.ends_with('\n'), "newline-terminated: {s:?}");
    assert_eq!(s.lines().count(), 1, "exactly one stdout line: {s:?}");
    let t = s.trim_end().to_string();
    let segs: Vec<&str> = t.split('.').collect();
    assert_eq!(segs.len(), 3, "a JWT has three segments: {t:?}");
    for seg in &segs {
        assert!(
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "base64url segment: {seg:?}"
        );
    }
    t
}

fn payload(token: &str) -> Value {
    let p = token.split('.').nth(1).unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).unwrap()).unwrap()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn assert_refused(args: &[&str], what: &str) {
    let o = mint(args);
    assert_eq!(
        o.status.code(),
        Some(2),
        "{what}: exit 2; stdout {:?} stderr {:?}",
        out(&o),
        err(&o)
    );
    assert_eq!(
        out(&o),
        "",
        "{what}: nothing on stdout, so no token to misuse"
    );
    let e = err(&o);
    assert_eq!(e.lines().count(), 1, "{what}: one stderr line: {e:?}");
    assert!(
        !e.contains(SECRET),
        "{what}: the secret never appears in output"
    );
}

fn control_mint_works() {
    let _ = token_of(&mint(&["--sub", "alice"]));
}

fn prints_only_the_token_and_it_is_a_valid_hs256_jwt_for_the_subject() {
    let t = token_of(&mint(&["--sub", "alice"]));
    let hdr: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(t.split('.').next().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(hdr["alg"], "HS256");
    assert_eq!(payload(&t)["sub"], "alice");
    assert!(!t.contains(SECRET));
}

fn default_ttl_is_one_hour() {
    let before = now();
    let t = token_of(&mint(&["--sub", "alice"]));
    let after = now();
    let exp = payload(&t)["exp"].as_u64().expect("exp is set and numeric");
    assert!(
        exp >= before + 3600 && exp <= after + 3600,
        "default ttl 1 h: exp {exp} not in [{}, {}]",
        before + 3600,
        after + 3600
    );
    minted_exp(&["--sub", "alice", "--ttl", "90s"], None, 90);
}

/// The server's default lifetime cap is 7 days, so `token mint` refuses what the server would
/// refuse: a longer token would verify nowhere. The refusal names the variable that raises it.
fn the_default_environment_caps_the_ttl_at_seven_days() {
    control_mint_works();
    for ok in ["7d", "168h", "604800s", "10080m"] {
        minted_exp(&["--sub", "alice", "--ttl", ok], None, 604_800);
    }
    let e = refused_cap(&["--sub", "alice", "--ttl", "604801s"], None, "one second over 7 days");
    assert!(e.contains(CAP), "the refusal names the variable: {e}");
    let e = refused_cap(&["--sub", "alice", "--ttl", "8d"], None, "8d");
    assert!(e.contains(CAP), "{e}");
}

/// `off` removes the server's cap, leaving the command's own 30-day ceiling.
fn with_the_cap_off_the_ceiling_is_thirty_days() {
    for cap in ["off", "0"] {
        for ok in ["720h", "2592000s", "30d"] {
            minted_exp(&["--sub", "alice", "--ttl", ok], Some(cap), 2_592_000);
        }
        let e = refused_cap(&["--sub", "alice", "--ttl", "2592001s"], Some(cap), "over 30 days with the cap off");
        assert!(e.contains("30d"), "the refusal names the 30-day ceiling: {e}");
    }
}

/// A configured cap below the 30-day ceiling is the ceiling: the default 1h token passes at the
/// floor, one second more does not. A token is refused rather than clamped, so the caller never
/// gets a shorter token than the one they asked for.
fn a_configured_cap_is_the_ceiling() {
    minted_exp(&["--sub", "alice"], Some("3600"), 3600);
    let e = refused_cap(&["--sub", "alice", "--ttl", "3601s"], Some("3600"), "one second over a 3600 cap");
    assert!(e.contains(CAP), "{e}");
    minted_exp(&["--sub", "alice", "--ttl", "2h"], Some("86400"), 7200);
    refused_cap(&["--sub", "alice", "--ttl", "25h"], Some("86400"), "over a one-day cap");
    // A cap above 30 days does not raise the command's own ceiling.
    refused_cap(&["--sub", "alice", "--ttl", "31d"], Some("99999999"), "over 30 days under a huge cap");
}

/// The command parses the variable the way the server does: a malformed value refuses, and no
/// token is printed.
fn a_malformed_cap_refuses_without_minting() {
    for bad in ["7d", "", "-1", "1e6", "600", "3599"] {
        let e = refused_cap(&["--sub", "alice"], Some(bad), &format!("{CAP}={bad:?}"));
        assert!(e.contains(CAP), "{bad:?}: the refusal names the variable: {e}");
    }
}

fn ttl_over_the_cap_zero_and_garbage_are_refused() {
    control_mint_works();
    // With the server cap off, the command's own 30-day ceiling is what refuses these.
    for (ttl, what) in [("2592001s", "ttl one second over 30 days"), ("721h", "ttl 721h")] {
        refused_cap(&["--sub", "alice", "--ttl", ttl], Some("off"), what);
    }
    assert_refused(&["--sub", "alice", "--ttl", "0s"], "ttl 0s");
    assert_refused(&["--sub", "alice", "--ttl", "0"], "ttl 0");
    assert_refused(&["--sub", "alice", "--ttl", "forever"], "ttl garbage");
    assert_refused(&["--sub", "alice", "--ttl", "-5m"], "negative ttl");
}

fn json_output_has_token_and_expires_at_only() {
    let o = mint(&["--sub", "alice", "--json"]);
    assert_eq!(o.status.code(), Some(0), "stderr {:?}", err(&o));
    assert_eq!(err(&o), "");
    assert_eq!(
        out(&o).lines().count(),
        1,
        "one JSON object on one line: {:?}",
        out(&o)
    );
    let v: Value = serde_json::from_str(out(&o).trim()).expect("stdout is JSON");
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 2, "exactly token and expiresAt: {keys:?}");
    let t = v["token"].as_str().expect("token is a string");
    assert_eq!(payload(t)["sub"], "alice");
    let exp = payload(t)["exp"].as_u64().unwrap();
    match &v["expiresAt"] {
        Value::Number(n) => assert_eq!(
            n.as_u64(),
            Some(exp),
            "numeric expiresAt equals the token's exp"
        ),
        Value::String(s) => {
            let b = s.as_bytes();
            assert!(
                b.len() >= 20 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && s.ends_with('Z'),
                "string expiresAt is RFC 3339 UTC: {s:?}"
            );
        }
        other => panic!("expiresAt must be a number or an RFC 3339 string: {other:?}"),
    }
}

fn roles_groups_scopes_and_claims_land_in_the_payload() {
    let t = token_of(&mint(&[
        "--sub", "bob", "--role", "editor", "--role", "admin", "--group", "eng", "--group",
        "oncall", "--scope", "docs", "--scope", "read", "--claim", "dept=eng", "--claim",
        "level=7",
    ]));
    let p = payload(&t);
    assert_eq!(p["sub"], "bob");
    assert_eq!(p["roles"], json!(["editor", "admin"]));
    assert_eq!(p["groups"], json!(["eng", "oncall"]));
    assert_eq!(
        p["scope"], "docs read",
        "scopes use the OAuth space-joined `scope` claim the verifier reads"
    );
    assert_eq!(p["dept"], "eng");
    assert_eq!(p["level"], "7");
}

fn malformed_claim_pairs_are_refused() {
    control_mint_works();
    assert_refused(
        &["--sub", "alice", "--claim", "nokeyvalue"],
        "claim without =",
    );
    assert_refused(&["--sub", "alice", "--claim", "=v"], "claim with empty key");
}

fn a_claim_cannot_override_the_identity_or_time_claims() {
    control_mint_works();
    for k in [
        "sub", "exp", "iat", "nbf", "aud", "iss", "prefix", "act", "grant", "roles", "groups",
        "scope",
    ] {
        let kv = format!("{k}=x");
        let o = mint(&["--sub", "alice", "--claim", &kv]);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{k}: refused with exit 2; stdout {:?} stderr {:?}",
            out(&o),
            err(&o)
        );
        assert_eq!(out(&o), "", "{k}: a refusal prints no token");
        assert_eq!(
            err(&o).lines().count(),
            1,
            "{k}: one stderr line: {:?}",
            err(&o)
        );
    }
}

fn hyphen_values_are_allowed_only_on_ttl_so_a_typo_cannot_become_a_subject() {
    control_mint_works();
    for args in [
        &["--role", "admin", "--sub", "--json"][..],
        &["--sub", "--json"][..],
        &["--sub", "alice", "--role", "--json"][..],
    ] {
        let o = mint(args);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{args:?}: exit 2; stdout {:?} stderr {:?}",
            out(&o),
            err(&o)
        );
        assert_eq!(out(&o), "", "{args:?}: no token printed");
    }
}

fn blank_and_edge_whitespace_subjects_are_refused_but_an_inner_space_is_not() {
    control_mint_works();
    assert_refused(&["--sub", " "], "blank subject");
    assert_refused(&["--sub", " alice"], "leading space");
    assert_refused(&["--sub", "alice "], "trailing space");
    let p = payload(&token_of(&mint(&["--sub", "alice smith"])));
    assert_eq!(p["sub"], "alice smith");
}

fn a_multibyte_or_overflowing_ttl_is_refused_without_a_panic() {
    control_mint_works();
    for bad in ["5\u{e9}", "18446744073709551615s"] {
        assert_refused(&["--sub", "alice", "--ttl", bad], &format!("--ttl {bad:?}"));
        let o = mint(&["--sub", "alice", "--ttl", bad]);
        assert!(
            !err(&o).contains("panicked"),
            "--ttl {bad:?}: no panic text: {:?}",
            err(&o)
        );
    }
}

fn refused_subjects_exit_2() {
    control_mint_works();
    assert_refused(&["--sub", ""], "empty subject");
    assert_refused(&["--sub", "anonymous"], "reserved subject `anonymous`");
    assert_refused(
        &["--sub", "client:x"],
        "delegated-client namespace `client:x`",
    );
    assert_refused(&["--sub", "client:"], "bare `client:` prefix");
    assert_refused(&["--sub", "ali\nce"], "newline in subject");
    assert_refused(&["--sub", "ali\tce"], "tab in subject");
    assert_refused(&["--sub", "ali\u{7f}ce"], "DEL in subject");
    assert_refused(&["--sub", "ali\u{1b}[31mce"], "ESC in subject");
    assert_refused(
        &["--sub", "ali\u{200b}ce"],
        "zero-width space (format char) in subject",
    );
    assert_refused(
        &["--sub", "ali\u{202e}ce"],
        "right-to-left override (format char) in subject",
    );
}

fn missing_subject_is_a_usage_error() {
    control_mint_works();
    assert_refused(&[], "no --sub");
}

fn no_secret_blank_secret_short_secret_and_non_unicode_secret_all_exit_2() {
    control_mint_works();
    let cases: Vec<(&str, Output)> = vec![
        ("unset", mint_env(&["--sub", "alice"], None)),
        ("blank", mint_env(&["--sub", "alice"], Some("   "))),
        ("empty", mint_env(&["--sub", "alice"], Some(""))),
        ("short", mint_env(&["--sub", "alice"], Some("too-short"))),
        ("placeholder", mint_env(&["--sub", "alice"], Some(PLACEHOLDER_SECRET))),
        ("padded placeholder", mint_env(&["--sub", "alice"], Some(&format!("  {PLACEHOLDER_SECRET}\n")))),
    ];
    for (what, o) in cases {
        assert_eq!(
            o.status.code(),
            Some(2),
            "{what}: exit 2; stderr {:?}",
            err(&o)
        );
        assert_eq!(out(&o), "", "{what}: no token");
        assert!(
            err(&o).contains("RESTACT_JWT_SECRET"),
            "{what}: names the variable: {:?}",
            err(&o)
        );
        assert_eq!(err(&o).lines().count(), 1, "{what}: one stderr line");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let d = private_tempdir::private_tempdir();
        let bad = OsStr::from_bytes(&[
            0xff, 0xfe, b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'i', b'j', b'k', b'l',
            b'm', b'n', b'o', b'p', b'q', b'r', b's', b't', b'u', b'v', b'w', b'x', b'y', b'z',
            b'0', b'1', b'2', b'3', b'4', b'5',
        ]);
        let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
            .args(["token", "mint", "--sub", "alice"])
            .env("RESTACT_JWT_SECRET", bad)
            .env("RESTACT_DATA_DIR", d.path().join("must-not-exist"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(2),
            "non-Unicode secret refused like the server: stderr {:?}",
            err(&o)
        );
        assert_eq!(out(&o), "");
    }
}

fn a_trusted_sibling_header_without_the_identity_header_is_refused_like_the_server() {
    control_mint_works();
    let d = private_tempdir::private_tempdir();
    let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .args(["token", "mint", "--sub", "alice"])
        .env("RESTACT_JWT_SECRET", SECRET)
        .env("RESTACT_TRUSTED_ROLES_HEADER", "X-Roles")
        .env_remove("RESTACT_TRUSTED_IDENTITY_HEADER")
        .env("RESTACT_DATA_DIR", d.path().join("must-not-exist"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(2),
        "the server's check_auth_env refusal applies: stderr {:?}",
        err(&o)
    );
    assert_eq!(out(&o), "");
    assert!(
        err(&o).contains("RESTACT_TRUSTED_ROLES_HEADER"),
        "{:?}",
        err(&o)
    );
}

fn the_secret_is_never_accepted_from_argv() {
    control_mint_works();
    for flag in ["--secret", "--jwt-secret", "--key", "--hs256-secret"] {
        let o = mint_env(&["--sub", "alice", flag, OTHER_SECRET], Some(SECRET));
        assert_eq!(
            o.status.code(),
            Some(2),
            "{flag}: unknown option is a usage error; stderr {:?}",
            err(&o)
        );
        assert_eq!(out(&o), "", "{flag}: no token");
        assert!(
            !err(&o).contains(OTHER_SECRET),
            "{flag}: an argv secret is not echoed back"
        );
    }
    // With no env secret, an argv secret does not rescue the run.
    let o = mint_env(&["--sub", "alice", "--secret", SECRET], None);
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(out(&o), "");
}

fn the_secret_never_reaches_stdout_or_stderr_on_any_path() {
    for args in [
        vec!["--sub", "alice"],
        vec!["--sub", "alice", "--json"],
        vec!["--sub", "anonymous"],
        vec!["--sub", "alice", "--ttl", "0s"],
    ] {
        let o = mint(&args);
        assert!(
            !out(&o).contains(SECRET) && !err(&o).contains(SECRET),
            "{args:?}"
        );
    }
    let _ = token_of(&mint(&["--sub", "alice"]));
}

// ---- live round trips -------------------------------------------------------------------

/// The data dir comes first, so a `let (_data, _h, base)` binding drops it after the host stops.
fn host() -> (tempfile::TempDir, BoundHost, String) {
    // BoundHost drops its own data dir on return, so a write would find none; give the host one
    // that outlives it.
    let data = private_tempdir::private_tempdir();
    let h = BoundHost::start(
        "127.0.0.1:0",
        &[
            ("RESTACT_JWT_SECRET", SECRET),
            ("RESTACT_DATA_DIR", data.path().to_str().unwrap()),
        ],
    );
    let base = format!("http://127.0.0.1:{}", h.port.unwrap());
    (data, h, base)
}

fn call(method: &str, url: &str, bearer: Option<&str>, body: Option<&str>) -> (u16, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let mut r = ureq::http::Request::builder().method(method).uri(url).header("Content-Type", "application/json");
    if let Some(b) = bearer {
        r = r.header("Authorization", format!("Bearer {b}"));
    }
    let req = r.body(body.unwrap_or("").to_string()).expect("request");
    match agent.run(req) {
        Ok(resp) => {
            let status = resp.status().as_u16();
            (status, resp.into_body().read_to_string().unwrap_or_default())
        }
        Err(e) => panic!("transport error on {method} {url}: {e}"),
    }
}

fn a_minted_token_authenticates_as_its_subject_on_a_live_host() {
    let (_data, _h, base) = host();
    // The host really enforces auth: an anonymous write is 401 (M3), so a 2xx below is the token's doing.
    let (st, _) = call(
        "PUT",
        &format!("{base}/v1/mint/anon"),
        None,
        Some(r#"{"v":"1"}"#),
    );
    assert_eq!(
        st, 401,
        "premise: anonymous mutation is refused under HS256 auth"
    );

    let t = token_of(&mint(&["--sub", "alice"]));
    let (st, body) = call(
        "PUT",
        &format!("{base}/v1/mint/doc"),
        Some(&t),
        Some(r#"{"v":"1"}"#),
    );
    assert!((200..300).contains(&st), "PUT as alice: {st} {body}");
    let (st, body) = call(
        "GET",
        &format!("{base}/v1/mint/doc?meta=provenance"),
        Some(&t),
        None,
    );
    assert_eq!(st, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["created"]["subject"], "alice",
        "the host sees the minted subject: {body}"
    );
}

fn a_token_minted_under_another_secret_is_rejected_by_the_host() {
    let (_data, _h, base) = host();
    let good = token_of(&mint(&["--sub", "alice"]));
    let (st, _) = call(
        "PUT",
        &format!("{base}/v1/mint/ctl"),
        Some(&good),
        Some(r#"{"v":"1"}"#),
    );
    assert!(
        (200..300).contains(&st),
        "control: the right secret is admitted: {st}"
    );
    let bad = token_of(&mint_env(&["--sub", "alice"], Some(OTHER_SECRET)));
    let (st, _) = call(
        "PUT",
        &format!("{base}/v1/mint/bad"),
        Some(&bad),
        Some(r#"{"v":"1"}"#),
    );
    assert_eq!(st, 401, "a different secret does not verify");
}

fn roles_groups_scopes_and_claims_arrive_as_policy_matchers_do() {
    let (_data, _h, base) = host();
    let alice = token_of(&mint(&["--sub", "alice"]));
    let bob = token_of(&mint(&[
        "--sub", "bob", "--role", "editor", "--group", "eng", "--scope", "docs", "--claim",
        "dept=eng",
    ]));
    let carol = token_of(&mint(&["--sub", "carol"]));
    for (name, matcher) in [
        ("role", "role:editor"),
        ("group", "group:eng"),
        ("scope", "scope:docs"),
        ("claim", "claim:dept=eng"),
    ] {
        let url = format!("{base}/v1/mint/{name}");
        let body = json!({"v": "x", "$policy": {"read": ["owner", matcher]}}).to_string();
        let (st, b) = call("PUT", &url, Some(&alice), Some(&body));
        assert!(
            (200..300).contains(&st),
            "{name}: alice creates the object: {st} {b}"
        );
        let (st, _) = call("GET", &url, Some(&alice), None);
        assert_eq!(st, 200, "{name}: the owner reads it");
        let (st, b) = call("GET", &url, Some(&bob), None);
        assert_eq!(st, 200, "{name}: bob's minted {matcher} admits him: {b}");
        let (st, _) = call("GET", &url, Some(&carol), None);
        assert!(
            st == 403 || st == 404,
            "{name}: carol, minted without it, is refused: {st}"
        );
    }
}

fn the_host_refuses_the_reserved_subject_the_command_refuses_to_mint() {
    // The refusals above are the guard; this pins the host side of the premise so a change in the
    // server's reserved names breaks here loudly.
    let (_data, _h, base) = host();
    let sub = "anonymous";
    let hand = {
        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let p = URL_SAFE_NO_PAD.encode(json!({"sub": sub, "exp": now() + 600}).to_string());
        // the command refuses to mint this subject, so sign it here to prove the host refuses it too
        use hmac::{Hmac, KeyInit, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(format!("{hdr}.{p}").as_bytes());
        format!(
            "{hdr}.{p}.{}",
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        )
    };
    let (st, _) = call(
        "PUT",
        &format!("{base}/v1/mint/reserved"),
        Some(&hand),
        Some(r#"{"v":"1"}"#),
    );
    assert!(
        st == 401 || st == 403,
        "premise: a credential naming {sub} is refused by the host: {st}"
    );
}

fn ttl_accepts_a_day_unit_up_to_thirty_days() {
    // Under `off`, so the server's own 7-day default cap is not the ceiling.
    minted_exp(&["--sub", "alice", "--ttl", "30d"], Some("off"), 2_592_000);
    let e = refused_cap(&["--sub", "alice", "--ttl", "31d"], Some("off"), "ttl 31d");
    assert!(e.contains("30d"), "{e}");
}

/// A token minted at the default ceiling authenticates on a live host booted with the same
/// environment: the command and the server agree on the lifetime they allow.
fn a_token_minted_at_the_default_ceiling_authenticates_on_a_live_host() {
    let (_data, _h, base) = host();
    let t = token_of(&mint(&["--sub", "alice", "--ttl", "7d"]));
    let (st, body) = call("PUT", &format!("{base}/v1/mint/ceiling"), Some(&t), Some(r#"{"v":"1"}"#));
    assert!(st == 200 || st == 201, "the 7d token is accepted: {st} {body}");
    // The host refuses what the command refuses: a hand-signed token past the cap plus leeway.
    let over = hand_token(&json!({"sub": "alice", "exp": now() + 604_800 + 3600}));
    let (st, body) = call("PUT", &format!("{base}/v1/mint/ceiling"), Some(&over), Some(r#"{"v":"2"}"#));
    assert_eq!(st, 401, "an over-cap token is refused: {body}");
    // And one with no exp at all.
    let none = hand_token(&json!({"sub": "alice"}));
    let (st, body) = call("PUT", &format!("{base}/v1/mint/ceiling"), Some(&none), Some(r#"{"v":"3"}"#));
    assert_eq!(st, 401, "an exp-less token is refused: {body}");
}

/// Sign `claims` with the test secret, bypassing the command's own checks.
fn hand_token(claims: &Value) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(claims.to_string());
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{hdr}.{p}").as_bytes());
    format!("{hdr}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

#[test]
fn cli_token_mint_batch_01() {
    batch!(
        prints_only_the_token_and_it_is_a_valid_hs256_jwt_for_the_subject,
        default_ttl_is_one_hour,
        the_default_environment_caps_the_ttl_at_seven_days,
        with_the_cap_off_the_ceiling_is_thirty_days,
    );
}

#[test]
fn cli_token_mint_batch_02() {
    batch!(
        a_configured_cap_is_the_ceiling,
        a_malformed_cap_refuses_without_minting,
        ttl_over_the_cap_zero_and_garbage_are_refused,
        json_output_has_token_and_expires_at_only,
    );
}

#[test]
fn cli_token_mint_batch_03() {
    batch!(
        roles_groups_scopes_and_claims_land_in_the_payload,
        malformed_claim_pairs_are_refused,
        a_claim_cannot_override_the_identity_or_time_claims,
        hyphen_values_are_allowed_only_on_ttl_so_a_typo_cannot_become_a_subject,
    );
}

#[test]
fn cli_token_mint_batch_04() {
    batch!(
        blank_and_edge_whitespace_subjects_are_refused_but_an_inner_space_is_not,
        a_multibyte_or_overflowing_ttl_is_refused_without_a_panic,
        refused_subjects_exit_2,
        missing_subject_is_a_usage_error,
    );
}

#[test]
fn cli_token_mint_batch_05() {
    batch!(
        no_secret_blank_secret_short_secret_and_non_unicode_secret_all_exit_2,
        a_trusted_sibling_header_without_the_identity_header_is_refused_like_the_server,
        the_secret_is_never_accepted_from_argv,
        the_secret_never_reaches_stdout_or_stderr_on_any_path,
    );
}

#[test]
fn cli_token_mint_batch_06() {
    batch!(
        a_minted_token_authenticates_as_its_subject_on_a_live_host,
        a_token_minted_under_another_secret_is_rejected_by_the_host,
        roles_groups_scopes_and_claims_arrive_as_policy_matchers_do,
        the_host_refuses_the_reserved_subject_the_command_refuses_to_mint,
    );
}

#[test]
fn cli_token_mint_batch_07() {
    batch!(
        ttl_accepts_a_day_unit_up_to_thirty_days,
        a_token_minted_at_the_default_ceiling_authenticates_on_a_live_host,
    );
}
