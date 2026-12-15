//! restact#486 (T6): unit tests for the CLI skeleton's pure logic: config parsing, target and
//! token precedence, the plaintext and credentials-file refusals, exit-code mapping and output
//! sanitizing. Design: ADR-0128 D3 to D5, docs/cli.md.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::config::{
    check_credentials_mode, check_plaintext, config_path, resolve_target, resolve_token, ConfigFile, Credentials,
    TargetInputs, TokenSource, DEFAULT_URL,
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
fn env_token_for(inputs: &TargetInputs<'_>, c: &ConfigFile) -> Option<(String, TokenSource)> {
    let t = resolve_target(inputs, c).unwrap();
    resolve_token(&t, Some("env-tok"), &creds())
}

#[test]
fn config_and_credentials_parsing_round_trip_and_redaction() {
    let c = cfg();
    assert_eq!((c.current_context.as_deref(), c.contexts.len()), (Some("prod"), 3));
    assert_eq!(c.contexts["prod"].url, "https://prod.example.com");
    assert!(!c.contexts["prod"].allow_plaintext && c.contexts["lan"].allow_plaintext);

    let empty = ConfigFile::parse("").unwrap();
    assert!(empty.current_context.is_none() && empty.contexts.is_empty());

    for (label, bad) in [
        ("syntax", "current-context = ["),
        ("url int", "[contexts.a]\nurl = 5"),
        ("allow-plaintext str", "[contexts.a]\nallow-plaintext = \"yes\""),
    ] {
        assert!(ConfigFile::parse(bad).is_err(), "{label}");
    }

    let again = ConfigFile::parse(&c.to_toml()).unwrap();
    assert_eq!((again.current_context, again.contexts), (c.current_context, c.contexts));

    if let Ok(tok_cfg) = ConfigFile::parse("[contexts.a]\nurl = \"http://127.0.0.1:1\"\ntoken = \"leak-me\"\n") {
        assert!(!tok_cfg.to_toml().contains("leak-me"));
    }

    let k = creds();
    assert_eq!((k.token("prod"), k.token("lab"), k.token("lan")), (Some("prod-token"), Some("lab-token"), None));
    assert!(Credentials::parse("[contexts.a]\ntoken = 5").is_err());

    let mut k2 = Credentials::parse("").unwrap();
    k2.set("a", "tok-a");
    let mut k3 = Credentials::parse(&k2.to_toml()).unwrap();
    assert_eq!(k3.token("a"), Some("tok-a"));
    k3.remove("a");
    assert!(k3.token("a").is_none() && !k3.to_toml().contains("tok-a"));

    let dbg = format!("{k:?}");
    assert!(!dbg.contains("prod-token") && !dbg.contains("lab-token"), "{dbg}");
}

#[test]
fn config_path_and_target_precedence() {
    assert_eq!(config_path(Some("/etc/x/c.toml"), Some("/xdg"), Some("/home/u")), Some(PathBuf::from("/etc/x/c.toml")));
    assert_eq!(config_path(None, Some("/xdg"), Some("/home/u")), Some(PathBuf::from("/xdg/restact/config.toml")));
    assert_eq!(config_path(None, None, Some("/home/u")), Some(PathBuf::from("/home/u/.config/restact/config.toml")));
    assert_eq!(
        config_path(Some(""), Some(""), Some("/home/u")),
        Some(PathBuf::from("/home/u/.config/restact/config.toml"))
    );
    assert_eq!(config_path(None, None, None), None);

    let c = cfg();
    let empty = ConfigFile::parse("").unwrap();
    let mut i = inputs();
    i.url_flag = Some("http://127.0.0.1:1");
    i.context_flag = Some("lab");
    i.env_url = Some("http://127.0.0.1:2");
    i.env_context = Some("lan");
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!((t.url.as_str(), t.context.as_deref()), ("http://127.0.0.1:1", None), "--url first");

    i.url_flag = None;
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!((t.url.as_str(), t.context.as_deref()), ("http://127.0.0.1:9100", Some("lab")), "--context second");

    i.context_flag = None;
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!((t.url.as_str(), t.context.as_deref()), ("http://127.0.0.1:2", None), "RESTACT_URL third");

    i.env_url = None;
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!((t.url.as_str(), t.context.as_deref()), ("http://10.1.2.3:8080", Some("lan")), "RESTACT_CONTEXT fourth");

    i.env_context = None;
    let t = resolve_target(&i, &c).unwrap();
    assert_eq!(
        (t.url.as_str(), t.context.as_deref()),
        ("https://prod.example.com", Some("prod")),
        "current-context fifth"
    );

    let mut blank = inputs();
    blank.env_url = Some("");
    blank.env_context = Some("");
    assert_eq!(resolve_target(&blank, &c).unwrap().url, "https://prod.example.com");

    let def = resolve_target(&inputs(), &empty).unwrap();
    assert_eq!((def.url.as_str(), def.context, DEFAULT_URL), (DEFAULT_URL, None, "http://127.0.0.1:8080"));

    // Unknown contexts name themselves.
    let mut u1 = inputs();
    u1.context_flag = Some("nosuch");
    assert!(resolve_target(&u1, &c).unwrap_err().to_string().contains("nosuch"));
    let mut u2 = inputs();
    u2.env_context = Some("ghost");
    assert!(resolve_target(&u2, &c).unwrap_err().to_string().contains("ghost"));
    let dangling = ConfigFile::parse("current-context = \"gone\"").unwrap();
    assert!(resolve_target(&inputs(), &dangling).unwrap_err().to_string().contains("gone"));
}

#[test]
fn token_precedence_binding_and_fallback_guard() {
    let c = cfg();
    let empty = ConfigFile::parse("").unwrap();
    let env_tok = Some(("env-tok".to_string(), TokenSource::Env));

    let t = resolve_target(&inputs(), &c).unwrap();
    assert_eq!(resolve_token(&t, Some("env-tok"), &creds()), env_tok);
    assert_eq!(resolve_token(&t, None, &creds()), Some(("prod-token".into(), TokenSource::Stored)));
    assert_eq!(resolve_token(&t, Some(""), &creds()).map(|x| x.1), Some(TokenSource::Stored));

    // Ad hoc target never borrows stored token, but gets env token.
    for (url_flag, env_url) in [(Some("https://evil.example"), None), (None, Some("https://evil.example"))] {
        let mut i = inputs();
        i.url_flag = url_flag;
        i.env_url = env_url;
        let t = resolve_target(&i, &c).unwrap();
        assert_eq!(resolve_token(&t, None, &creds()), None);
        assert_eq!(resolve_token(&t, Some("env"), &creds()), Some(("env".into(), TokenSource::Env)));
    }

    // Stored token belongs only to its own context.
    let mut i = inputs();
    i.context_flag = Some("lab");
    assert_eq!(resolve_token(&resolve_target(&i, &c).unwrap(), None, &creds()).map(|x| x.0), Some("lab-token".into()));
    i.context_flag = Some("lan");
    assert_eq!(resolve_token(&resolve_target(&i, &c).unwrap(), None, &creds()), None);

    // Built-in fallback gets no env token; chosen hosts (even at 127.0.0.1:8080) do.
    assert_eq!(env_token_for(&inputs(), &empty), None);
    let mut blank = inputs();
    blank.env_url = Some("");
    blank.env_context = Some("");
    assert_eq!(env_token_for(&blank, &empty), None);

    for url in ["https://other.example", DEFAULT_URL, "http://127.0.0.1:8080"] {
        let mut a = inputs();
        a.url_flag = Some(url);
        assert_eq!(env_token_for(&a, &empty), env_tok, "--url {url}");
        let mut b = inputs();
        b.env_url = Some(url);
        assert_eq!(env_token_for(&b, &empty), env_tok, "RESTACT_URL {url}");
    }
    assert_eq!(env_token_for(&inputs(), &c), env_tok);
    let mut i = inputs();
    i.context_flag = Some("lab");
    assert_eq!(env_token_for(&i, &c), env_tok);
    let mut j = inputs();
    j.env_context = Some("lan");
    assert_eq!(env_token_for(&j, &c), env_tok);
    let local = ConfigFile::parse("[contexts.local]\nurl = \"http://127.0.0.1:8080\"\n").unwrap();
    let mut k = inputs();
    k.context_flag = Some("local");
    assert_eq!(env_token_for(&k, &local), env_tok);
}

#[test]
fn plaintext_refusal_and_loopback_classification() {
    for u in ["http://example.com", "http://10.1.2.3:8080", "http://192.0.2.1:9/x", "http://[2001:db8::1]:8080"] {
        let e = check_plaintext(u, true, false, true).unwrap_err().to_string();
        assert!(e.contains("allow-plaintext"), "{u}: {e}");
    }
    for u in [
        "http://localhost:8080",
        "http://LOCALHOST:8080",
        "http://127.0.0.1:8080",
        "http://127.0.0.2:1",
        "http://127.255.255.254",
        "http://[::1]:8080",
    ] {
        check_plaintext(u, true, false, true).unwrap_or_else(|e| panic!("{u}: {e}"));
    }
    for u in [
        "http://localhost.evil.com",
        "http://127.0.0.1.evil.com",
        "http://127.0.0.1@evil.com",
        "http://evil.com#@127.0.0.1",
        "http://evil.com/?h=127.0.0.1",
        "http://0.0.0.0:8080",
    ] {
        assert!(check_plaintext(u, true, false, true).is_err(), "{u}");
    }
    check_plaintext("https://example.com", true, false, true).unwrap();
    check_plaintext("http://10.1.2.3:8080", true, true, true).unwrap();
    check_plaintext("http://10.1.2.3:8080", false, false, true).unwrap();
}

#[test]
fn credentials_permissions_and_owner_checks() {
    for m in [0o600, 0o400, 0o700] {
        check_credentials_mode(m, true).unwrap_or_else(|e| panic!("{m:o}: {e}"));
    }
    for m in [0o640, 0o644, 0o660, 0o604, 0o666, 0o620] {
        let e = check_credentials_mode(m, true).unwrap_err().to_string();
        assert!(e.contains("chmod 600"), "{m:o}: {e}");
    }
    assert!(check_credentials_mode(0o600, false).is_err());
}

#[test]
fn exit_codes_and_output_sanitizing() {
    assert_eq!(
        [exit::OK, exit::FAILED, exit::USAGE, exit::UNSUPPORTED, exit::AUTH, exit::TRANSPORT, exit::INTERRUPTED],
        [0, 1, 2, 3, 4, 5, 130]
    );
    for s in [301, 302, 307, 308, 400, 404, 405, 409, 412, 422, 429, 500, 502, 503] {
        assert_eq!(exit::for_http_status(s), 1, "{s}");
    }
    assert_eq!((exit::for_http_status(501), exit::for_http_status(401), exit::for_http_status(403)), (3, 4, 4));

    let clean = "name\tvalue\nsecond line, caf\u{e9} \u{1f600} \u{4e2d}\u{6587}";
    assert_eq!(sanitize(clean), clean);
    let nasty = "a\x1b[31mred\x1b[0m\x1b]0;title\x07 b\x00\x08\x0b\x0c\r\x7f c\u{9b}31m \u{85} \u{80}\u{9f} d";
    let out = sanitize(nasty);
    assert!(
        !out.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || ('\u{7f}'..='\u{9f}').contains(&c)),
        "{out:?}"
    );
    assert!(!out.contains('\x1b'));
    for keep in ["a", "red", "b", "c", "d"] {
        assert!(out.contains(keep), "{keep} in {out:?}");
    }
    assert!(!sanitize("safe\rEVIL").contains('\r'));
}
