use super::schemes::*;
use axum::http::{HeaderMap, HeaderName, HeaderValue};

// Published or generated test keys only; none is a credential.
const NOW: i64 = 1_614_265_330;

fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    h
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// Independent MAC for cases the registry has no vector for.
fn mac(key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut c = ring::hmac::Context::with_key(&k);
    for p in parts {
        c.update(p);
    }
    c.sign().as_ref().to_vec()
}

/// Steps 4 to 6 composed the way the host will.
fn run(
    scheme: Scheme,
    stored_key: &[u8],
    headers: &HeaderMap,
    body: &[u8],
    now: i64,
) -> Result<(), Reason> {
    let parsed = parse(scheme, headers, now)?;
    let key = decode_key(scheme, stored_key)?;
    verify(&key, &[&parsed.prefix, body], &parsed.candidates).map(|_| ())
}

/// `decode_key` result as plain bytes; the key type itself is `Zeroizing<Vec<u8>>`.
fn dk(scheme: Scheme, stored: &[u8]) -> Result<Vec<u8>, Reason> {
    let k: zeroize::Zeroizing<Vec<u8>> = decode_key(scheme, stored)?;
    Ok(k.to_vec())
}

fn expect(r: Result<(), Reason>, want: Reason) {
    assert_eq!(r, Err(want));
}

const GH_KEY: &[u8] = b"It's a Secret to Everybody";
const GH_SIG: &str = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

const SLACK_KEY: &[u8] = b"8f742231b10e8888abcd99yyyzzz85a5";
const SLACK_TS: &str = "1531420618";
const SLACK_BODY: &[u8] = b"token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&team_domain=testteamnow&channel_id=G8PSS9T3V&channel_name=foobar&user_id=U2CERLKJA&user_name=roadrunner&command=%2Fwebhook-collect&text=&response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2FT1DC2JH3J%2F397700885554%2F96rGlfmibIGlgcZRskXaIFfN&trigger_id=398738663015.47445629121.803a0bc887a14d10d2c447fce8b6703c";
const SLACK_SIG: &str = "v0=a2114d57b48eac39b9ad189dd8316235a7b4a8d21a10bd27519666489c69b503";
const SLACK_NOW: i64 = 1_531_420_618;

const SW_KEY: &[u8] = b"whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
const SW_ID: &str = "msg_p5jXN8AQM9LWM0D4loKWxJek";
const SW_TS: &str = "1614265330";
const SW_BODY: &[u8] = br#"{"test": 2432232314}"#;
const SW_SIG: &str = "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=";

// Generated for the registry row with stripe-node's `generateTestHeaderString` algorithm.
const ST_KEY: &[u8] = b"whsec_test_secret_0123";
const ST_BODY: &[u8] = br#"{"id":"evt_1"}"#;
const ST_SIG: &str = "70251bb3b7e9c02f5c90b83339e0d0a46a6c42dffa55bf643a3d8678c99400cb";

fn github(sig: &str) -> HeaderMap {
    hdrs(&[("x-hub-signature-256", sig)])
}
fn slack(ts: &str, sig: &str) -> HeaderMap {
    hdrs(&[("x-slack-request-timestamp", ts), ("x-slack-signature", sig)])
}
fn stripe(v: &str) -> HeaderMap {
    hdrs(&[("stripe-signature", v)])
}
fn sw(id: &str, ts: &str, sig: &str) -> HeaderMap {
    hdrs(&[
        ("webhook-id", id),
        ("webhook-timestamp", ts),
        ("webhook-signature", sig),
    ])
}
fn st_header(t: &str, extra: &str) -> String {
    format!("t={t},v1={ST_SIG}{extra}")
}

// ---- registry vectors ----

#[test]
fn github_vector_recomputes() {
    assert_eq!(run(Scheme::Github, GH_KEY, &github(GH_SIG), b"Hello, World!", NOW), Ok(()));
}

#[test]
fn slack_vector_recomputes() {
    let h = slack(SLACK_TS, SLACK_SIG);
    assert_eq!(run(Scheme::Slack, SLACK_KEY, &h, SLACK_BODY, SLACK_NOW), Ok(()));
}

#[test]
fn standard_webhooks_vector_recomputes() {
    let h = sw(SW_ID, SW_TS, SW_SIG);
    assert_eq!(run(Scheme::StandardWebhooks, SW_KEY, &h, SW_BODY, NOW), Ok(()));
}

#[test]
fn stripe_generated_vector_recomputes() {
    let h = stripe(&st_header("1614265330", ""));
    assert_eq!(run(Scheme::Stripe, ST_KEY, &h, ST_BODY, NOW), Ok(()));
}

#[test]
fn scheme_names_resolve() {
    assert_eq!(Scheme::from_name("github"), Some(Scheme::Github));
    assert_eq!(Scheme::from_name("stripe"), Some(Scheme::Stripe));
    assert_eq!(Scheme::from_name("slack"), Some(Scheme::Slack));
    assert_eq!(Scheme::from_name("standard-webhooks"), Some(Scheme::StandardWebhooks));
    // `hmac-sha256` is a primitive of another registry; no scheme takes it.
    assert_eq!(Scheme::from_name("hmac-sha256"), None);
    assert_eq!(Scheme::from_name("GitHub"), None);
    assert_eq!(Scheme::from_name(""), None);
}

#[test]
fn reason_tokens_are_the_closed_audit_set() {
    assert_eq!(Reason::MissingHeader.as_str(), "missing-header");
    assert_eq!(Reason::MalformedHeader.as_str(), "malformed-header");
    assert_eq!(Reason::StaleTimestamp.as_str(), "stale-timestamp");
    assert_eq!(Reason::FutureTimestamp.as_str(), "future-timestamp");
    assert_eq!(Reason::Mismatch.as_str(), "mismatch");
    assert_eq!(Reason::KeyTooShort.as_str(), "key-too-short");
}

// ---- wrong signature / wrong inputs ----

#[test]
fn a_changed_body_key_or_signature_is_a_mismatch() {
    let h = github(GH_SIG);
    expect(run(Scheme::Github, GH_KEY, &h, b"Hello, World?", NOW), Reason::Mismatch);
    expect(run(Scheme::Github, b"another key, 16+ bytes", &h, b"Hello, World!", NOW), Reason::Mismatch);
    let flipped = GH_SIG.replace("757107", "757108");
    expect(run(Scheme::Github, GH_KEY, &github(&flipped), b"Hello, World!", NOW), Reason::Mismatch);
}

#[test]
fn the_timestamp_is_signed_as_received_and_bound_to_the_body() {
    // A signature for ts A does not verify under ts B.
    let h = slack("1531420619", SLACK_SIG);
    expect(run(Scheme::Slack, SLACK_KEY, &h, SLACK_BODY, SLACK_NOW), Reason::Mismatch);
    let h = sw("msg_other", SW_TS, SW_SIG);
    expect(run(Scheme::StandardWebhooks, SW_KEY, &h, SW_BODY, NOW), Reason::Mismatch);
}

#[test]
fn leading_zeros_in_a_timestamp_are_signed_as_written() {
    let ts = "01614265330";
    let m = mac(ST_KEY, &[ts.as_bytes(), b".", ST_BODY]);
    let h = stripe(&format!("t={ts},v1={}", hex(&m)));
    assert_eq!(run(Scheme::Stripe, ST_KEY, &h, ST_BODY, NOW), Ok(()));
    // The same MAC under the normalised value must not verify.
    let h = stripe(&format!("t=1614265330,v1={}", hex(&m)));
    expect(run(Scheme::Stripe, ST_KEY, &h, ST_BODY, NOW), Reason::Mismatch);
}

// ---- header form: github ----

#[test]
fn github_missing_header() {
    expect(run(Scheme::Github, GH_KEY, &HeaderMap::new(), b"x", NOW), Reason::MissingHeader);
    // A neighbouring scheme's field is not read.
    let h = hdrs(&[("x-hub-signature", "sha1=abc")]);
    expect(run(Scheme::Github, GH_KEY, &h, b"x", NOW), Reason::MissingHeader);
}

#[test]
fn github_malformed_forms() {
    let hex64 = &GH_SIG["sha256=".len()..];
    for v in [
        hex64.to_string(),
        format!("sha1={hex64}"),
        format!("SHA256={hex64}"),
        format!("sha256={}", &hex64[..63]),
        format!("sha256={hex64}0"),
        format!("sha256={}", hex64.to_uppercase()),
        format!("sha256={}g", &hex64[..63]),
        format!("sha256= {hex64}"),
        String::new(),
    ] {
        expect(run(Scheme::Github, GH_KEY, &github(&v), b"Hello, World!", NOW), Reason::MalformedHeader);
    }
}

#[test]
fn a_field_on_two_lines_is_malformed() {
    let h = hdrs(&[("x-hub-signature-256", GH_SIG), ("x-hub-signature-256", GH_SIG)]);
    expect(run(Scheme::Github, GH_KEY, &h, b"Hello, World!", NOW), Reason::MalformedHeader);
    let h = hdrs(&[
        ("x-slack-request-timestamp", SLACK_TS),
        ("x-slack-request-timestamp", SLACK_TS),
        ("x-slack-signature", SLACK_SIG),
    ]);
    expect(run(Scheme::Slack, SLACK_KEY, &h, SLACK_BODY, SLACK_NOW), Reason::MalformedHeader);
    let v = st_header("1614265330", "");
    let h = hdrs(&[("stripe-signature", &v), ("stripe-signature", &v)]);
    expect(run(Scheme::Stripe, ST_KEY, &h, ST_BODY, NOW), Reason::MalformedHeader);
}

#[test]
fn a_non_text_field_value_is_malformed() {
    let mut h = HeaderMap::new();
    h.insert(
        HeaderName::from_static("x-hub-signature-256"),
        HeaderValue::from_bytes(b"sha256=\xff\xfe").unwrap(),
    );
    expect(run(Scheme::Github, GH_KEY, &h, b"x", NOW), Reason::MalformedHeader);
}

#[test]
fn a_non_ascii_webhook_id_is_malformed_even_when_signed() {
    // Correctly signed over the raw bytes, so only the field's form refuses it.
    let id: &[u8] = "msg_\u{e9}".as_bytes();
    let key = dk(Scheme::StandardWebhooks, SW_KEY).unwrap();
    let sig = format!("v1,{}", b64(&mac(&key, &[id, b".", SW_TS.as_bytes(), b".", SW_BODY])));
    let mut h = sw(SW_ID, SW_TS, &sig);
    h.insert(HeaderName::from_static("webhook-id"), HeaderValue::from_bytes(id).unwrap());
    expect(run(Scheme::StandardWebhooks, SW_KEY, &h, SW_BODY, NOW), Reason::MalformedHeader);
}

#[test]
fn a_non_ascii_stripe_signature_is_malformed() {
    // An unknown element is otherwise ignored, so only the field's form refuses it.
    let v = format!("{},x=\u{e9}", st_header("1614265330", ""));
    let mut h = HeaderMap::new();
    h.insert(HeaderName::from_static("stripe-signature"), HeaderValue::from_bytes(v.as_bytes()).unwrap());
    expect(run(Scheme::Stripe, ST_KEY, &h, ST_BODY, NOW), Reason::MalformedHeader);
}

// ---- stripe ----

#[test]
fn stripe_missing_header() {
    expect(run(Scheme::Stripe, ST_KEY, &HeaderMap::new(), ST_BODY, NOW), Reason::MissingHeader);
}

#[test]
fn stripe_malformed_forms() {
    let v1 = format!("v1={ST_SIG}");
    for v in [
        format!("t=1614265330,t=1614265330,{v1}"),
        v1.clone(),
        "t=1614265330".to_string(),
        "t=1614265330,v0=abcd".to_string(),
        format!("t=1614265330,{v1},garbage"),
        format!("t=1614265330,{v1},"),
        format!("t=,{v1}"),
        format!("t=16142653x0,{v1}"),
        format!("t=-1614265330,{v1}"),
        format!("t=+1614265330,{v1}"),
        format!("t=1614265330.5,{v1}"),
        String::new(),
    ] {
        expect(run(Scheme::Stripe, ST_KEY, &stripe(&v), ST_BODY, NOW), Reason::MalformedHeader);
    }
}

#[test]
fn stripe_v0_and_unknown_elements_are_ignored() {
    let v = format!("t=1614265330,v0=deadbeef,v1={ST_SIG},scheme=x,v2=zz");
    assert_eq!(run(Scheme::Stripe, ST_KEY, &stripe(&v), ST_BODY, NOW), Ok(()));
}

#[test]
fn stripe_any_v1_may_match_and_a_bad_form_never_matches() {
    let wrong = "0".repeat(64);
    let v = format!("t=1614265330,v1={wrong},v1={ST_SIG}");
    assert_eq!(run(Scheme::Stripe, ST_KEY, &stripe(&v), ST_BODY, NOW), Ok(()));
    // Grammar-wise the element is present; a non-hex or uppercase v1 only fails to match.
    for bad in ["zz".to_string(), ST_SIG.to_uppercase(), ST_SIG[..62].to_string()] {
        let v = format!("t=1614265330,v1={bad}");
        expect(run(Scheme::Stripe, ST_KEY, &stripe(&v), ST_BODY, NOW), Reason::Mismatch);
    }
}

#[test]
fn stripe_splits_each_element_at_the_first_equals() {
    let v = format!("t=1614265330,v1={ST_SIG},note=a=b");
    assert_eq!(run(Scheme::Stripe, ST_KEY, &stripe(&v), ST_BODY, NOW), Ok(()));
}

#[test]
fn stripe_key_is_the_stored_bytes_prefix_included() {
    // Decoding or stripping `whsec_` would give a different key.
    let h = stripe(&st_header("1614265330", ""));
    expect(run(Scheme::Stripe, b"test_secret_0123xxxxx", &h, ST_BODY, NOW), Reason::Mismatch);
}

// ---- slack ----

#[test]
fn slack_missing_header() {
    let only_sig = hdrs(&[("x-slack-signature", SLACK_SIG)]);
    expect(run(Scheme::Slack, SLACK_KEY, &only_sig, SLACK_BODY, SLACK_NOW), Reason::MissingHeader);
    let only_ts = hdrs(&[("x-slack-request-timestamp", SLACK_TS)]);
    expect(run(Scheme::Slack, SLACK_KEY, &only_ts, SLACK_BODY, SLACK_NOW), Reason::MissingHeader);
}

#[test]
fn slack_absence_is_reported_before_form() {
    let h = hdrs(&[("x-slack-request-timestamp", "not-a-number")]);
    expect(run(Scheme::Slack, SLACK_KEY, &h, SLACK_BODY, SLACK_NOW), Reason::MissingHeader);
}

#[test]
fn slack_form_is_reported_before_the_window() {
    let h = slack("12ab", SLACK_SIG);
    expect(run(Scheme::Slack, SLACK_KEY, &h, SLACK_BODY, SLACK_NOW), Reason::MalformedHeader);
}

#[test]
fn slack_malformed_forms() {
    let hex64 = &SLACK_SIG[3..];
    for sig in [
        hex64.to_string(),
        format!("v1={hex64}"),
        format!("v0={}", hex64.to_uppercase()),
        format!("v0={}", &hex64[..63]),
        format!("v0={hex64}00"),
    ] {
        expect(run(Scheme::Slack, SLACK_KEY, &slack(SLACK_TS, &sig), SLACK_BODY, SLACK_NOW), Reason::MalformedHeader);
    }
    for ts in ["", " 1531420618", "1531420618 ", "-1", "+1531420618", "1.5", "0x10"] {
        expect(run(Scheme::Slack, SLACK_KEY, &slack(ts, SLACK_SIG), SLACK_BODY, SLACK_NOW), Reason::MalformedHeader);
    }
}

// ---- standard-webhooks ----

#[test]
fn sw_missing_header_and_svix_fields_are_not_read() {
    expect(run(Scheme::StandardWebhooks, SW_KEY, &HeaderMap::new(), SW_BODY, NOW), Reason::MissingHeader);
    for drop in ["webhook-id", "webhook-timestamp", "webhook-signature"] {
        let all = [("webhook-id", SW_ID), ("webhook-timestamp", SW_TS), ("webhook-signature", SW_SIG)];
        let pairs: Vec<_> = all.iter().filter(|(k, _)| *k != drop).cloned().collect();
        expect(run(Scheme::StandardWebhooks, SW_KEY, &hdrs(&pairs), SW_BODY, NOW), Reason::MissingHeader);
    }
    let h = hdrs(&[("svix-id", SW_ID), ("svix-timestamp", SW_TS), ("svix-signature", SW_SIG)]);
    expect(run(Scheme::StandardWebhooks, SW_KEY, &h, SW_BODY, NOW), Reason::MissingHeader);
}

#[test]
fn sw_malformed_forms() {
    for sig in ["", "v2,abcd", "v1", "   ", "v0,x v2,y"] {
        expect(run(Scheme::StandardWebhooks, SW_KEY, &sw(SW_ID, SW_TS, sig), SW_BODY, NOW), Reason::MalformedHeader);
    }
    expect(run(Scheme::StandardWebhooks, SW_KEY, &sw(SW_ID, "12.5", SW_SIG), SW_BODY, NOW), Reason::MalformedHeader);
}

#[test]
fn sw_empty_id_is_malformed_even_when_signed() {
    // Signed over `.<ts>.<body>`, so only the id's form refuses it.
    let key = dk(Scheme::StandardWebhooks, SW_KEY).unwrap();
    let sig = format!("v1,{}", b64(&mac(&key, &[b".", SW_TS.as_bytes(), b".", SW_BODY])));
    expect(run(Scheme::StandardWebhooks, SW_KEY, &sw("", SW_TS, &sig), SW_BODY, NOW), Reason::MalformedHeader);
    // Form comes after presence and before the window.
    expect(run(Scheme::StandardWebhooks, SW_KEY, &sw("", SW_TS, &sig), SW_BODY, NOW + 301), Reason::MalformedHeader);
    let h = hdrs(&[("webhook-id", ""), ("webhook-timestamp", SW_TS)]);
    expect(run(Scheme::StandardWebhooks, SW_KEY, &h, SW_BODY, NOW), Reason::MissingHeader);
}

#[test]
fn sw_other_versions_and_empty_entries_are_ignored() {
    let sig = format!("v2,xxxx  {SW_SIG} v0,yyyy");
    assert_eq!(run(Scheme::StandardWebhooks, SW_KEY, &sw(SW_ID, SW_TS, &sig), SW_BODY, NOW), Ok(()));
}

#[test]
fn sw_any_v1_entry_may_match() {
    let wrong = format!("v1,{}", b64(&[7u8; 32]));
    let sig = format!("{wrong} {SW_SIG}");
    assert_eq!(run(Scheme::StandardWebhooks, SW_KEY, &sw(SW_ID, SW_TS, &sig), SW_BODY, NOW), Ok(()));
}

#[test]
fn sw_a_v1_signature_not_padded_base64_of_32_bytes_never_matches() {
    let good = &SW_SIG[3..];
    let unpadded = good.trim_end_matches('=');
    let url_safe = good.replace('+', "-").replace('/', "_");
    let short = b64(&[1u8; 31]);
    let long = b64(&[1u8; 33]);
    for bad in [unpadded.to_string(), url_safe, short, long, "!!!!".to_string()] {
        let sig = format!("v1,{bad}");
        expect(run(Scheme::StandardWebhooks, SW_KEY, &sw(SW_ID, SW_TS, &sig), SW_BODY, NOW), Reason::Mismatch);
    }
}

#[test]
fn sw_key_decoding() {
    let raw = [0x5au8; 24];
    let m = mac(&raw, &[SW_ID.as_bytes(), b".", SW_TS.as_bytes(), b".", SW_BODY]);
    let sig = format!("v1,{}", b64(&m));
    let h = sw(SW_ID, SW_TS, &sig);
    // `whsec_` plus base64, and the base64 alone, are the same key.
    let prefixed = format!("whsec_{}", b64(&raw));
    assert_eq!(run(Scheme::StandardWebhooks, prefixed.as_bytes(), &h, SW_BODY, NOW), Ok(()));
    assert_eq!(run(Scheme::StandardWebhooks, b64(&raw).as_bytes(), &h, SW_BODY, NOW), Ok(()));
}

#[test]
fn sw_an_undecodable_key_is_below_the_floor() {
    for stored in ["whsec_!!!!not base64!!!!", "whsec_", "", "@@@@@@@@@@@@@@@@@@@@@@@@"] {
        assert_eq!(dk(Scheme::StandardWebhooks, stored.as_bytes()), Err(Reason::KeyTooShort), "{stored:?}");
    }
}

// ---- the key floor ----

#[test]
fn key_floor_is_sixteen_bytes_for_every_scheme() {
    for s in [Scheme::Github, Scheme::Stripe, Scheme::Slack] {
        assert_eq!(dk(s, &[b'k'; 15]), Err(Reason::KeyTooShort));
        assert_eq!(dk(s, &[b'k'; 16]), Ok(vec![b'k'; 16]));
        // A longer key is never refused for its length.
        assert_eq!(dk(s, &[b'k'; 4096]).map(|k| k.len()), Ok(4096));
        assert_eq!(dk(s, b""), Err(Reason::KeyTooShort));
    }
    let sw_key = |n: usize, prefix: &str| format!("{prefix}{}", b64(&vec![1u8; n])).into_bytes();
    assert_eq!(dk(Scheme::StandardWebhooks, &sw_key(15, "")), Err(Reason::KeyTooShort));
    assert_eq!(dk(Scheme::StandardWebhooks, &sw_key(16, "")), Ok(vec![1u8; 16]));
    assert_eq!(dk(Scheme::StandardWebhooks, &sw_key(15, "whsec_")), Err(Reason::KeyTooShort));
    assert_eq!(dk(Scheme::StandardWebhooks, &sw_key(18, "whsec_")).map(|k| k.len()), Ok(18));
}

#[test]
fn a_short_key_never_verifies_even_with_a_matching_mac() {
    let key = b"short key 15 by";
    assert_eq!(key.len(), 15);
    let m = mac(key, &[b"Hello, World!"]);
    let h = github(&format!("sha256={}", hex(&m)));
    expect(run(Scheme::Github, key, &h, b"Hello, World!", NOW), Reason::KeyTooShort);
}

// ---- the timestamp window ----

#[test]
fn window_is_300_seconds_both_ways() {
    let go = |t: i64| parse(Scheme::Slack, &slack(&t.to_string(), SLACK_SIG), NOW).map(|_| ());
    assert_eq!(go(NOW), Ok(()));
    assert_eq!(go(NOW + 300), Ok(()));
    assert_eq!(go(NOW - 300), Ok(()));
    assert_eq!(go(NOW + 301), Err(Reason::FutureTimestamp));
    assert_eq!(go(NOW - 301), Err(Reason::StaleTimestamp));
    assert_eq!(go(0), Err(Reason::StaleTimestamp));
}

#[test]
fn window_applies_to_stripe_and_standard_webhooks() {
    let go_st = |t: i64| parse(Scheme::Stripe, &stripe(&st_header(&t.to_string(), "")), NOW).map(|_| ());
    assert_eq!(go_st(NOW + 300), Ok(()));
    assert_eq!(go_st(NOW + 301), Err(Reason::FutureTimestamp));
    assert_eq!(go_st(NOW - 301), Err(Reason::StaleTimestamp));
    let go_sw = |t: i64| parse(Scheme::StandardWebhooks, &sw(SW_ID, &t.to_string(), SW_SIG), NOW).map(|_| ());
    assert_eq!(go_sw(NOW - 300), Ok(()));
    assert_eq!(go_sw(NOW + 301), Err(Reason::FutureTimestamp));
    assert_eq!(go_sw(NOW - 301), Err(Reason::StaleTimestamp));
}

#[test]
fn github_has_no_timestamp_and_no_window() {
    for now in [0, NOW, i64::MAX] {
        assert_eq!(run(Scheme::Github, GH_KEY, &github(GH_SIG), b"Hello, World!", now), Ok(()));
    }
}

#[test]
fn a_valid_signature_does_not_rescue_a_stale_timestamp() {
    let ts = (NOW - 301).to_string();
    let m = mac(ST_KEY, &[ts.as_bytes(), b".", ST_BODY]);
    let h = stripe(&format!("t={ts},v1={}", hex(&m)));
    expect(run(Scheme::Stripe, ST_KEY, &h, ST_BODY, NOW), Reason::StaleTimestamp);
}

#[test]
fn timestamp_grammar_is_at_most_19_ascii_digits() {
    // 19 digits is well-formed and past the window: no overflow panic, no wrap to stale.
    let nineteen = "9".repeat(19);
    assert_eq!(parse(Scheme::Slack, &slack(&nineteen, SLACK_SIG), NOW).map(|_| ()), Err(Reason::FutureTimestamp));
    // 20 digits is malformed, even when every digit is a zero.
    for twenty in ["1".repeat(20), "0".repeat(20)] {
        assert_eq!(parse(Scheme::Slack, &slack(&twenty, SLACK_SIG), NOW).map(|_| ()), Err(Reason::MalformedHeader), "{twenty}");
    }
    assert_eq!(parse(Scheme::Stripe, &stripe(&st_header(&"1".repeat(20), "")), NOW).map(|_| ()), Err(Reason::MalformedHeader));
    assert_eq!(parse(Scheme::StandardWebhooks, &sw(SW_ID, &"1".repeat(20), SW_SIG), NOW).map(|_| ()), Err(Reason::MalformedHeader));
    // Non-ASCII digits are not digits.
    let arabic = HeaderValue::from_bytes("١٢٣".as_bytes()).unwrap();
    let mut h = slack(SLACK_TS, SLACK_SIG);
    h.insert(HeaderName::from_static("x-slack-request-timestamp"), arabic);
    assert_eq!(parse(Scheme::Slack, &h, NOW).map(|_| ()), Err(Reason::MalformedHeader));
}

// ---- the MAC compare ----

#[test]
fn verify_matches_any_candidate_over_the_parts_concatenated() {
    let key = [9u8; 20];
    let m = mac(&key, &[b"ab", b"cd", b"ef"]);
    let wrong = vec![0u8; 32];
    assert_eq!(verify(&key, &[b"abcdef"], std::slice::from_ref(&m)).map(|t| t.to_vec()), Ok(m.clone()));
    assert_eq!(verify(&key, &[b"ab", b"cd", b"ef"], &[wrong.clone(), m.clone()]).map(|t| t.to_vec()), Ok(m.clone()));
    assert_eq!(verify(&key, &[b"", b"abcdef", b""], std::slice::from_ref(&m)).map(|t| t.to_vec()), Ok(m.clone()));
    assert_eq!(verify(&key, &[b"abcdeg"], std::slice::from_ref(&m)), Err(Reason::Mismatch));
    assert_eq!(verify(&key, &[b"abcdef"], &[wrong]), Err(Reason::Mismatch));
    assert_eq!(verify(&key, &[b"abcdef"], &[]), Err(Reason::Mismatch));
}

#[test]
fn verify_compares_full_length_decoded_bytes() {
    let key = [9u8; 20];
    let m = mac(&key, &[b"body"]);
    // A prefix of the right MAC, or the MAC with a byte appended, is a different value.
    let mut longer = m.clone();
    longer.push(0);
    for bad in [m[..31].to_vec(), m[..16].to_vec(), longer, Vec::new()] {
        assert_eq!(verify(&key, &[b"body"], &[bad]), Err(Reason::Mismatch));
    }
    let mut last = m.clone();
    *last.last_mut().unwrap() ^= 1;
    assert_eq!(verify(&key, &[b"body"], &[last]), Err(Reason::Mismatch));
}

#[test]
fn the_body_is_not_required_to_be_text() {
    let body = [0u8, 255, 128, 10, 13];
    let m = mac(GH_KEY, &[&body]);
    let h = github(&format!("sha256={}", hex(&m)));
    assert_eq!(run(Scheme::Github, GH_KEY, &h, &body, NOW), Ok(()));
}

#[test]
fn parsed_prefix_is_the_scheme_signed_content_before_the_body() {
    let p = parse(Scheme::Github, &github(GH_SIG), NOW).unwrap();
    assert_eq!(p.prefix, b"");
    let p = parse(Scheme::Stripe, &stripe(&st_header("1614265330", "")), NOW).unwrap();
    assert_eq!(p.prefix, b"1614265330.");
    let p = parse(Scheme::Slack, &slack(SLACK_TS, SLACK_SIG), SLACK_NOW).unwrap();
    assert_eq!(p.prefix, b"v0:1531420618:");
    let p = parse(Scheme::StandardWebhooks, &sw(SW_ID, SW_TS, SW_SIG), NOW).unwrap();
    assert_eq!(p.prefix, format!("{SW_ID}.{SW_TS}.").into_bytes());
}

#[test]
fn verify_returns_the_computed_mac_not_a_candidate() {
    let key = [9u8; 20];
    let m = mac(&key, &[b"ab", b"cd"]);
    let clean: [u8; 32] = verify(&key, &[b"ab", b"cd"], std::slice::from_ref(&m)).unwrap();
    assert_eq!(clean.as_slice(), m.as_slice());
    // A bogus candidate ahead of the real one changes nothing the caller can see.
    let bogus = vec![0xeeu8; 32];
    let mixed = verify(&key, &[b"ab", b"cd"], &[bogus.clone(), m.clone()]).unwrap();
    assert_eq!(mixed, clean);
    assert_ne!(mixed.as_slice(), bogus.as_slice());
    // The same delivery through the scheme path yields the same identity input.
    let p = parse(Scheme::Github, &github(GH_SIG), NOW).unwrap();
    let k = decode_key(Scheme::Github, GH_KEY).unwrap();
    let tag = verify(&k, &[&p.prefix, b"Hello, World!"], &p.candidates).unwrap();
    assert_eq!(hex(&tag), GH_SIG["sha256=".len()..]);
}

/// The name a variant answers to, by an exhaustive match so a new variant fails to compile until it is listed here.
fn name_of(s: Scheme) -> &'static str {
    match s {
        Scheme::Github => "github",
        Scheme::Stripe => "stripe",
        Scheme::Slack => "slack",
        Scheme::StandardWebhooks => "standard-webhooks",
    }
}

#[test]
fn names_and_from_name_list_the_same_schemes() {
    for n in Scheme::NAMES {
        let s = Scheme::from_name(n).unwrap_or_else(|| panic!("{n} is advertised but does not parse"));
        assert_eq!(name_of(s), n, "{n} parses to a variant that answers to another name");
    }
    for s in [Scheme::Github, Scheme::Stripe, Scheme::Slack, Scheme::StandardWebhooks] {
        assert!(Scheme::NAMES.contains(&name_of(s)), "{s:?} parses but discovery does not list it");
    }
}
