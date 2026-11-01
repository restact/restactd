//! restact#486 (T6): unit tests for the CLI skeleton's pure logic: config parsing, target and
//! token precedence, the plaintext and credentials-file refusals, exit-code mapping and output
//! sanitizing. Design: ADR-0128 D3 to D5, docs/cli.md.
//!
//! These tests do not compile until the implementer exposes the skeleton's modules from the
//! library, `#[doc(hidden)] pub mod config; pub mod exit; pub mod output;` in `cli/src/lib.rs`,
//! with the items used below (the names are the contract; the bodies are the implementer's).
//! The binary's `main.rs` then calls into the same modules, so `scripts/cli-test.sh` and
//! these tests exercise one implementation.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::config::{
    check_credentials_mode, check_plaintext, config_path, resolve_target, resolve_token, ConfigFile,
    Credentials, TargetInputs, TokenSource, DEFAULT_URL,
};
use restact::exit;
use restact::output::sanitize;
use std::path::PathBuf;

const CONFIG: &str = r#"
current-context = "prod"

[contexts.prod]
url = "https://prod.example.com"

[contexts.lab]
url = "http://127.0.0.1:9100"

[contexts.lan]
url = "http://10.1.2.3:8080"
allow-plaintext = true
"#;

const CREDS: &str = r#"
[contexts.prod]
token = "prod-token"

[contexts.lab]
token = "lab-token"
"#;

fn cfg() -> ConfigFile {
    ConfigFile::parse(CONFIG).unwrap()
}
fn creds() -> Credentials {
    Credentials::parse(CREDS).unwrap()
}
fn inputs<'a>() -> TargetInputs<'a> {
    TargetInputs { url_flag: None, context_flag: None, env_url: None, env_context: None }
}

// ---- config parsing -------------------------------------------------------------------------

#[test]
fn config_parses_contexts_and_current() {
    let c = cfg();
    assert_eq!(c.current_context.as_deref(), Some("prod"));
    assert_eq!(c.contexts.len(), 3);
    assert_eq!(c.contexts["prod"].url, "https://prod.example.com");
    assert!(!c.contexts["prod"].allow_plaintext, "allow-plaintext defaults to false");
    assert!(c.contexts["lan"].allow_plaintext);
}

#[test]
fn empty_config_is_valid_and_has_no_current_context() {
    let c = ConfigFile::parse("").unwrap();
    assert_eq!(c.current_context, None);
    assert!(c.contexts.is_empty());
}

#[test]
fn malformed_config_is_an_error_not_a_default() {
    assert!(ConfigFile::parse("current-context = [").is_err());
    assert!(ConfigFile::parse("[contexts.a]\nurl = 5").is_err(), "url must be a string");
    assert!(ConfigFile::parse("[contexts.a]\nallow-plaintext = \"yes\"").is_err(), "allow-plaintext must be a bool");
}

#[test]
fn config_round_trips_through_its_own_writer() {
    let c = cfg();
    let again = ConfigFile::parse(&c.to_toml()).unwrap();
    assert_eq!(again.current_context, c.current_context);
    assert_eq!(again.contexts, c.contexts);
}

#[test]
fn a_token_in_config_toml_is_not_a_config_field() {
    // Tokens live in credentials.toml only. A token key in config.toml is either rejected or
    // ignored, and is never carried into what the writer emits.
    if let Ok(c) = ConfigFile::parse("[contexts.a]\nurl = \"http://127.0.0.1:1\"\ntoken = \"leak-me\"\n") {
        assert!(!c.to_toml().contains("leak-me"));
    }
}

#[test]
fn credentials_parse_and_look_up_by_context() {
    let k = creds();
    assert_eq!(k.token("prod"), Some("prod-token"));
    assert_eq!(k.token("lab"), Some("lab-token"));
    assert_eq!(k.token("lan"), None);
    assert!(Credentials::parse("[contexts.a]\ntoken = 5").is_err());
}

#[test]
fn credentials_set_and_remove_round_trip() {
    let mut k = Credentials::parse("").unwrap();
    k.set("a", "tok-a");
    let k2 = Credentials::parse(&k.to_toml()).unwrap();
    assert_eq!(k2.token("a"), Some("tok-a"));
    let mut k3 = k2;
    k3.remove("a");
    assert_eq!(k3.token("a"), None);
    assert!(!k3.to_toml().contains("tok-a"));
}

#[test]
fn credentials_debug_output_never_contains_a_token() {
    let k = creds();
    let dbg = format!("{k:?}");
    assert!(!dbg.contains("prod-token") && !dbg.contains("lab-token"), "{dbg}");
}

// ---- config location (3.2) ------------------------------------------------------------------

#[test]
fn config_path_precedence_is_restact_config_then_xdg_then_home() {
    assert_eq!(
        config_path(Some("/etc/x/c.toml"), Some("/xdg"), Some("/home/u")),
        Some(PathBuf::from("/etc/x/c.toml")),
        "RESTACT_CONFIG is a file path and wins"
    );
    assert_eq!(
        config_path(None, Some("/xdg"), Some("/home/u")),
        Some(PathBuf::from("/xdg/restact/config.toml"))
    );
    assert_eq!(
        config_path(None, None, Some("/home/u")),
        Some(PathBuf::from("/home/u/.config/restact/config.toml"))
    );
    assert_eq!(config_path(None, None, None), None, "no location at all is reported, not guessed");
}

#[test]
fn empty_env_values_count_as_unset_for_the_config_path() {
    assert_eq!(
        config_path(Some(""), Some(""), Some("/home/u")),
        Some(PathBuf::from("/home/u/.config/restact/config.toml"))
    );
}

// ---- target precedence (3.2) ----------------------------------------------------------------

#[test]
fn target_precedence_is_url_context_envurl_envcontext_current_default() {
    let c = cfg();
    let mut i = inputs();
    i.url_flag = Some("http://127.0.0.1:1");
    i.context_flag = Some("lab");
    i.env_url = Some("http://127.0.0.1:2");
    i.env_context = Some("lan");
    assert_eq!(resolve_target(&i, &c).unwrap().url, "http://127.0.0.1:1", "--url first");

    i.url_flag = None;
    assert_eq!(resolve_target(&i, &c).unwrap().url, "http://127.0.0.1:9100", "--context second");

    i.context_flag = None;
    assert_eq!(resolve_target(&i, &c).unwrap().url, "http://127.0.0.1:2", "RESTACT_URL third");

    i.env_url = None;
    assert_eq!(resolve_target(&i, &c).unwrap().url, "http://10.1.2.3:8080", "RESTACT_CONTEXT fourth");

    i.env_context = None;
    assert_eq!(resolve_target(&i, &c).unwrap().url, "https://prod.example.com", "current-context fifth");

    assert_eq!(resolve_target(&inputs(), &ConfigFile::parse("").unwrap()).unwrap().url, DEFAULT_URL);
    assert_eq!(DEFAULT_URL, "http://127.0.0.1:8080", "restactd's default bind");
}

#[test]
fn target_context_naming_matches_how_it_was_chosen() {
    let c = cfg();
    let mut i = inputs();
    assert_eq!(resolve_target(&i, &c).unwrap().context.as_deref(), Some("prod"));
    i.url_flag = Some("http://127.0.0.1:1");
    assert_eq!(resolve_target(&i, &c).unwrap().context, None, "--url is ad hoc");
    let mut j = inputs();
    j.env_url = Some("http://127.0.0.1:1");
    assert_eq!(resolve_target(&j, &c).unwrap().context, None, "RESTACT_URL is ad hoc");
    assert_eq!(resolve_target(&inputs(), &ConfigFile::parse("").unwrap()).unwrap().context, None, "the default target is ad hoc");
}

#[test]
fn an_unknown_context_is_an_error_naming_it() {
    let c = cfg();
    let mut i = inputs();
    i.context_flag = Some("nosuch");
    let e = resolve_target(&i, &c).unwrap_err().to_string();
    assert!(e.contains("nosuch"), "{e}");
    let mut j = inputs();
    j.env_context = Some("ghost");
    assert!(resolve_target(&j, &c).unwrap_err().to_string().contains("ghost"));
    let dangling = ConfigFile::parse("current-context = \"gone\"").unwrap();
    assert!(resolve_target(&inputs(), &dangling).unwrap_err().to_string().contains("gone"));
}

#[test]
fn empty_env_values_count_as_unset_for_the_target() {
    let c = cfg();
    let mut i = inputs();
    i.env_url = Some("");
    i.env_context = Some("");
    assert_eq!(resolve_target(&i, &c).unwrap().url, "https://prod.example.com");
}

// ---- token precedence and binding (3.3) -----------------------------------------------------

#[test]
fn env_token_beats_the_stored_token() {
    let t = resolve_target(&inputs(), &cfg()).unwrap();
    assert_eq!(resolve_token(&t, Some("env-tok"), &creds()), Some(("env-tok".to_string(), TokenSource::Env)));
    assert_eq!(resolve_token(&t, None, &creds()), Some(("prod-token".to_string(), TokenSource::Stored)));
}

#[test]
fn a_stored_token_is_never_used_for_an_ad_hoc_target() {
    let c = cfg();
    let mut i = inputs();
    i.url_flag = Some("https://evil.example");
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!(resolve_token(&t, None, &creds()), None, "the current context's token must not follow --url");
    assert_eq!(resolve_token(&t, Some("env"), &creds()), Some(("env".to_string(), TokenSource::Env)));

    let mut j = inputs();
    j.env_url = Some("https://evil.example");
    let t = resolve_target(&j, &c).unwrap();
    assert_eq!(resolve_token(&t, None, &creds()), None, "nor RESTACT_URL");
}

#[test]
fn a_stored_token_belongs_to_exactly_its_own_context() {
    let c = cfg();
    let mut i = inputs();
    i.context_flag = Some("lab");
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!(resolve_token(&t, None, &creds()).map(|x| x.0), Some("lab-token".to_string()));
    i.context_flag = Some("lan");
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!(resolve_token(&t, None, &creds()), None, "lan has no stored token; none borrowed from elsewhere");
}

#[test]
fn an_empty_env_token_is_no_token() {
    let t = resolve_target(&inputs(), &cfg()).unwrap();
    assert_eq!(resolve_token(&t, Some(""), &creds()).map(|x| x.1), Some(TokenSource::Stored));
}

// ---- restact#713: an environment token goes only to a host someone chose --------------------

fn env_token_for(inputs: &TargetInputs<'_>, c: &ConfigFile) -> Option<(String, TokenSource)> {
    let t = resolve_target(inputs, c).unwrap();
    resolve_token(&t, Some("env-tok"), &creds())
}

#[test]
fn the_built_in_fallback_gets_no_env_token() {
    let empty = ConfigFile::parse("").unwrap();
    assert_eq!(env_token_for(&inputs(), &empty), None, "nobody chose a host: RESTACT_TOKEN must not be sent");
    // Empty values count as unset, so they land on the fallback too.
    let mut i = inputs();
    i.env_url = Some("");
    i.env_context = Some("");
    assert_eq!(env_token_for(&i, &empty), None);
}

#[test]
fn a_chosen_ad_hoc_host_gets_the_env_token_even_when_it_is_the_fallback_address() {
    let empty = ConfigFile::parse("").unwrap();
    let env = Some(("env-tok".to_string(), TokenSource::Env));
    for url in ["https://other.example", DEFAULT_URL, "http://127.0.0.1:8080"] {
        let mut i = inputs();
        i.url_flag = Some(url);
        assert_eq!(env_token_for(&i, &empty), env, "--url {url}");
        let mut j = inputs();
        j.env_url = Some(url);
        assert_eq!(env_token_for(&j, &empty), env, "RESTACT_URL {url}");
    }
}

#[test]
fn a_context_target_keeps_the_env_token_and_its_stored_token() {
    let c = cfg();
    // current-context
    assert_eq!(env_token_for(&inputs(), &c), Some(("env-tok".to_string(), TokenSource::Env)));
    let t = resolve_target(&inputs(), &c).unwrap();
    assert_eq!(resolve_token(&t, None, &creds()), Some(("prod-token".to_string(), TokenSource::Stored)));
    // --context and RESTACT_CONTEXT, including one whose URL is the fallback address
    let mut i = inputs();
    i.context_flag = Some("lab");
    assert_eq!(env_token_for(&i, &c), Some(("env-tok".to_string(), TokenSource::Env)));
    let mut j = inputs();
    j.env_context = Some("lan");
    assert_eq!(env_token_for(&j, &c), Some(("env-tok".to_string(), TokenSource::Env)));
    let local = ConfigFile::parse("[contexts.local]\nurl = \"http://127.0.0.1:8080\"\n").unwrap();
    let mut k = inputs();
    k.context_flag = Some("local");
    assert_eq!(
        env_token_for(&k, &local),
        Some(("env-tok".to_string(), TokenSource::Env)),
        "a context that names the fallback address is still a chosen host"
    );
}

// ---- plaintext refusal (3.3) ----------------------------------------------------------------

#[test]
fn plaintext_to_a_non_loopback_host_is_refused_with_a_token() {
    for u in ["http://example.com", "http://10.1.2.3:8080", "http://192.0.2.1:9/x", "http://[2001:db8::1]:8080"] {
        let e = check_plaintext(u, true, false, true).unwrap_err().to_string();
        assert!(e.contains("allow-plaintext"), "{u}: the refusal says how to opt in: {e}");
    }
}

#[test]
fn plaintext_to_loopback_is_allowed() {
    for u in [
        "http://localhost:8080", "http://LOCALHOST:8080", "http://127.0.0.1:8080", "http://127.0.0.2:1",
        "http://127.255.255.254", "http://[::1]:8080",
    ] {
        check_plaintext(u, true, false, true).unwrap_or_else(|e| panic!("{u} should be allowed: {e}"));
    }
}

#[test]
fn hostnames_that_merely_start_like_loopback_are_not_loopback() {
    for u in [
        "http://localhost.evil.com", "http://127.0.0.1.evil.com", "http://127.0.0.1@evil.com",
        "http://evil.com#@127.0.0.1", "http://evil.com/?h=127.0.0.1", "http://0.0.0.0:8080",
    ] {
        assert!(check_plaintext(u, true, false, true).is_err(), "{u} must be treated as non-loopback");
    }
}

#[test]
fn https_and_allow_plaintext_and_no_token_are_never_refused() {
    check_plaintext("https://example.com", true, false, true).unwrap();
    check_plaintext("http://10.1.2.3:8080", true, true, true).unwrap();
    check_plaintext("http://10.1.2.3:8080", false, false, true).unwrap();
}

// ---- credentials-file permissions (3.2) -----------------------------------------------------

#[test]
fn credentials_modes_group_or_world_readable_are_refused() {
    for m in [0o600, 0o400, 0o700] {
        check_credentials_mode(m, true).unwrap_or_else(|e| panic!("{m:o} should pass: {e}"));
    }
    for m in [0o640, 0o644, 0o660, 0o604, 0o666, 0o604, 0o620] {
        let e = check_credentials_mode(m, true).unwrap_err().to_string();
        assert!(e.contains("chmod 600"), "{m:o}: the refusal gives the fix: {e}");
    }
}

#[test]
fn a_credentials_file_owned_by_another_user_is_refused() {
    assert!(check_credentials_mode(0o600, false).is_err());
}

// ---- exit codes (3.5) -----------------------------------------------------------------------

#[test]
fn exit_code_constants_are_the_documented_numbers() {
    assert_eq!(
        [exit::OK, exit::FAILED, exit::USAGE, exit::UNSUPPORTED, exit::AUTH, exit::TRANSPORT, exit::INTERRUPTED],
        [0, 1, 2, 3, 4, 5, 130]
    );
}

#[test]
fn http_status_maps_to_exit_code() {
    for s in [400, 404, 405, 409, 412, 422, 429, 500, 502, 503] {
        assert_eq!(exit::for_http_status(s), 1, "{s}");
    }
    for s in [301, 302, 307, 308] {
        assert_eq!(exit::for_http_status(s), 1, "a 3xx that was not followed is {s} -> 1");
    }
    assert_eq!(exit::for_http_status(501), 3);
    assert_eq!(exit::for_http_status(401), 4);
    assert_eq!(exit::for_http_status(403), 4);
}

// ---- output sanitizing (3.4) ----------------------------------------------------------------

fn has_bad(s: &str) -> bool {
    s.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || ('\u{7f}'..='\u{9f}').contains(&c))
}

#[test]
fn sanitize_keeps_text_newline_and_tab() {
    let s = "name\tvalue\nsecond line, caf\u{e9} \u{1f600} \u{4e2d}\u{6587}";
    assert_eq!(sanitize(s), s);
}

#[test]
fn sanitize_removes_terminal_escapes_and_controls() {
    let nasty = "a\x1b[31mred\x1b[0m\x1b]0;title\x07 b\x00\x08\x0b\x0c\r\x7f c\u{9b}31m \u{85} \u{80}\u{9f} d";
    let out = sanitize(nasty);
    assert!(!has_bad(&out), "{out:?}");
    assert!(!out.contains('\x1b'));
    for keep in ["a", "red", "b", "c", "d"] {
        assert!(out.contains(keep), "visible text survives: {keep} in {out:?}");
    }
}

#[test]
fn sanitize_carriage_return_cannot_overwrite_a_line() {
    assert!(!sanitize("safe\rEVIL").contains('\r'));
}
