//! restact#815 / ADR-0136 D8 step 1: typed property values in the host, no WIT change and no
//! observable HTTP change. These are written first: they do not compile until the
//! `canonical_json` module exists and the store's attribute map is a
//! `BTreeMap<String, serde_json::Value>`.
//!
//! The data plane still refuses a non-string member in #815 (pinned in `http_tests.rs`), so the
//! typed cases here seed the store directly.
//!
//! Not testable: "`normalize_value` refuses NaN/inf". A `serde_json::Value` cannot hold a
//! non-finite number (`Number::from_f64` returns `None` and `from_str("1e999")` errors), so there
//! is no value to hand the function.

use crate::canonical_json::{canonical_json, canonical_json_len, normalize_value};
use crate::page_token::{PageTokenKey, QueryIdentity, TokenPlane};
use crate::store::{object_policy_from_attrs, Cursor, FsStore, MemStore, Query, Store};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;

type Attrs = BTreeMap<String, Value>;

fn cj(v: &Value) -> String {
    let text = canonical_json(v);
    assert_eq!(canonical_json_len(v), text.len(), "the counted length of {text}");
    text
}

fn f(bits: u64) -> Value {
    Value::Number(serde_json::Number::from_f64(f64::from_bits(bits)).expect("finite"))
}

// ---- 1. canonicalizer: RFC 8785 ------------------------------------------------------------

fn jcs_appendix_b_number_vectors() {
    // (IEEE-754 bits, RFC 8785 Appendix B text; every text checked against ECMAScript's own output)
    let cases: [(u64, &str); 17] = [
        (0x4340000000000000, "9007199254740992"),
        (0x4430000000000000, "295147905179352830000"),
        (0x44b52d02c7e14af5, "9.999999999999997e+22"),
        (0x44b52d02c7e14af6, "1e+23"),
        (0x44b52d02c7e14af7, "1.0000000000000001e+23"),
        (0x444b1ae4d6e2ef4e, "999999999999999700000"),
        (0x444b1ae4d6e2ef4f, "999999999999999900000"),
        (0x444b1ae4d6e2ef50, "1e+21"),
        (0x3eb0c6f7a0b5ed8c, "9.999999999999997e-7"),
        (0x3eb0c6f7a0b5ed8d, "0.000001"),
        (0x41b3de4355555553, "333333333.3333332"),
        (0x41b3de4355555554, "333333333.33333325"),
        (0x41b3de4355555555, "333333333.3333333"),
        (0x41b3de4355555556, "333333333.3333334"),
        (0x41b3de4355555557, "333333333.33333343"),
        (0xbecbf647612f3696, "-0.0000033333333333333333"),
        (0x43143ff3c1cb0959, "1424953923781206.2"),
    ];
    for (bits, want) in cases {
        assert_eq!(cj(&f(bits)), want, "bits {bits:#018x}");
    }
}

fn jcs_number_formatting_table() {
    // (value, canonical text)
    let cases: Vec<(Value, &str)> = vec![
        (json!(1e30), "1e+30"),
        (json!(1.0), "1"),
        (json!(0.1), "0.1"),
        (json!(1e21), "1e+21"),
        (json!(-0.0), "0"),
        (json!(1e-7), "1e-7"),
        (json!(1e-6), "0.000001"),
        (json!(100000000000000000000.0), "100000000000000000000"),
        (json!(4.50), "4.5"),
        (json!(2e-3), "0.002"),
        (json!(1e-27), "1e-27"),
        (json!(0), "0"),
        (json!(-1), "-1"),
        (json!(9007199254740991_i64), "9007199254740991"),
        (json!(-9007199254740991_i64), "-9007199254740991"),
    ];
    for (v, want) in cases {
        assert_eq!(cj(&v), want, "{v:?}");
    }
}

#[allow(clippy::excessive_precision)]
fn jcs_rfc_section_3_2_2_example() {
    let v = json!({
        "numbers": [333333333.33333329, 1E30, 4.50, 2e-3, 0.000000000000000000000000001],
        "string": "\u{20ac}$\u{000F}\u{000a}A'B\"\\\\\"/",
        "literals": [null, true, false]
    });
    assert_eq!(
        cj(&v),
        "{\"literals\":[null,true,false],\"numbers\":[333333333.3333333,1e+30,4.5,0.002,1e-27],\
         \"string\":\"\u{20ac}$\\u000f\\nA'B\\\"\\\\\\\\\\\"/\"}"
    );
}

fn jcs_sorts_keys_by_utf16_code_units() {
    // RFC 8785 section 3.2.3: U+10000 (surrogates D800 DC00) sorts BEFORE U+E000..U+FFFF, the
    // reverse of code-point order. Also CR < "1" < U+0080 < U+00F6 < U+20AC < U+FB33.
    let mut m = serde_json::Map::new();
    for k in ["\u{20ac}", "\r", "\u{fb33}", "1", "\u{1f600}", "\u{80}", "\u{f6}"] {
        m.insert(k.to_string(), json!(0));
    }
    assert_eq!(
        cj(&Value::Object(m)),
        "{\"\\r\":0,\"1\":0,\"\u{80}\":0,\"\u{f6}\":0,\"\u{20ac}\":0,\"\u{1f600}\":0,\"\u{fb33}\":0}"
    );
    let mut m = serde_json::Map::new();
    m.insert("\u{e000}".into(), json!("b"));
    m.insert("\u{10000}".into(), json!("a"));
    assert_eq!(cj(&Value::Object(m)), "{\"\u{10000}\":\"a\",\"\u{e000}\":\"b\"}");
}

fn jcs_nested_sort_and_no_whitespace() {
    let v: Value =
        serde_json::from_str(r#" { "b" : [ 3 , { "z":1, "a" : [ ] } ] , "a" : { "y" : null , "x" : true } } "#)
            .unwrap();
    assert_eq!(cj(&v), r#"{"a":{"x":true,"y":null},"b":[3,{"a":[],"z":1}]}"#);
}

fn jcs_string_escaping() {
    let cases = [
        ("\u{8}\u{c}\n\r\t", r#""\b\f\n\r\t""#),
        ("\u{0}\u{1f}", r#""\u0000\u001f""#),
        ("\"\\/", r#""\"\\/""#),
        ("\u{7f}\u{e9}\u{1f980}", "\"\u{7f}\u{e9}\u{1f980}\""),
    ];
    for (s, want) in cases {
        assert_eq!(cj(&json!(s)), want, "{s:?}");
    }
}

fn normalize_folds_integral_doubles_and_negative_zero() {
    let n = normalize_value(json!(3.0)).unwrap();
    assert_eq!(n.as_i64(), Some(3), "3.0 is stored as the integer 3: {n:?}");
    let z = normalize_value(json!(-0.0)).unwrap();
    assert_eq!(z.as_i64(), Some(0), "-0 is stored as 0: {z:?}");
    let nested = normalize_value(json!({"a": [1.0, {"b": 2.0}], "c": null})).unwrap();
    assert_eq!(nested, json!({"a": [1, {"b": 2}], "c": null}), "nested null kept, nested doubles folded");
    assert_eq!(normalize_value(json!(0.5)).unwrap(), json!(0.5));
    assert_eq!(normalize_value(json!("s")).unwrap(), json!("s"));
}

fn normalize_integer_boundary_is_2_pow_53_minus_1() {
    let max = 9_007_199_254_740_991_i64;
    for ok in [json!(max), json!(-max), json!([max, -max]), json!({"k": max})] {
        assert!(normalize_value(ok.clone()).is_ok(), "{ok}");
    }
    let over = [
        json!(max + 1),
        json!(-max - 1),
        json!(i64::MIN),
        json!(i64::MAX),
        json!(u64::MAX),
        json!([1, [max + 1]]),
        json!({"a": {"b": -max - 1}}),
    ];
    for bad in over {
        assert!(normalize_value(bad.clone()).is_err(), "{bad} must be refused");
    }
}

fn normalize_refuses_top_level_null_only() {
    assert!(normalize_value(Value::Null).is_err(), "json(\"null\") is refused");
    assert!(normalize_value(json!([null])).is_ok());
    assert!(normalize_value(json!({"a": null})).is_ok());
}

// ---- 2. ETag: byte-identical for all-string maps -------------------------------------------

fn typed(m: &BTreeMap<String, String>) -> Attrs {
    m.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect()
}

/// ADR-0148 (restactd#252): the tag is now keyed and path-bound, so this pin is on the CANONICAL
/// BYTES the tag's basis is hashed over: for an all-string map they are serde_json's bytes.
fn canonical_bytes_of_all_string_maps_are_unchanged() {
    let s = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
    let cases = vec![
        s(&[]),
        s(&[("a", "b")]),
        s(&[("b", "2"), ("a", "1"), ("c", "3")]),
        s(&[("$owner", "alice"), ("$policy", r#"{"read":["public"]}"#)]),
        s(&[("note", "she said \"hi\"")]),
        s(&[("multi", "line1\nline2\ttab\r")]),
        s(&[("back", "a\\b"), ("slash", "a/b")]),
        s(&[("\u{e9}t\u{e9}", "caf\u{e9}"), ("\u{65e5}\u{672c}", "\u{1f980}")]),
        s(&[("ctl", "\u{0}\u{1f}\u{7f}")]),
        s(&[("", "empty key"), ("empty value", "")]),
        s(&[("n", "3"), ("t", "true"), ("z", "null")]),
        s(&[("json", r#"{"a":[1,2,{"b":null}]}"#)]),
        s(&[("long", &"x".repeat(10_000))]),
    ];
    for m in cases {
        assert_eq!(crate::canonical_json::canonical_json_map(&typed(&m)), serde_json::to_vec(&m).unwrap(), "{m:?}");
    }
}

/// ADR-0148: asserted on the canonical bytes the tag's basis is hashed over (the tag itself is
/// keyed, so a test cannot recompute it).
fn canonical_bytes_distinguish_a_typed_value_from_its_string_and_follow_jcs_key_order() {
    let a: Attrs = BTreeMap::from([("n".to_string(), json!(3))]);
    let b: Attrs = BTreeMap::from([("n".to_string(), json!("3"))]);
    assert_ne!(crate::canonical_json::canonical_json_map(&a), crate::canonical_json::canonical_json_map(&b));
    // D2: the one documented exception. UTF-16 order puts U+10000 before U+E000.
    let c: Attrs = BTreeMap::from([("\u{e000}".to_string(), json!("b")), ("\u{10000}".to_string(), json!("a"))]);
    assert_eq!(crate::canonical_json::canonical_json_map(&c), "{\"\u{10000}\":\"a\",\"\u{e000}\":\"b\"}".as_bytes());
}

// ---- 3-5. stores: Mem, Fs (and PostgreSQL, gated) ------------------------------------------

fn one(k: &str, v: Value) -> Attrs {
    BTreeMap::from([(k.to_string(), v)])
}

fn check_round_trip(s: &dyn Store, p: &str) {
    let m: Attrs = BTreeMap::from([
        ("s".to_string(), json!("text")),
        ("n".to_string(), json!(42)),
        ("x".to_string(), json!(0.25)),
        ("b".to_string(), json!(true)),
        ("a".to_string(), json!([1, "two", [3], {"k": null}])),
        ("o".to_string(), json!({"nested": {"deep": null, "list": [false]}})),
    ]);
    s.put_attrs(p, &m).unwrap();
    assert_eq!(s.get_attrs(p).unwrap(), m, "typed values round trip");
    let strings: Attrs =
        typed(&BTreeMap::from([("$owner".to_string(), "alice".to_string()), ("k".to_string(), "v".to_string())]));
    s.put_attrs(&format!("{p}/legacy"), &strings).unwrap();
    assert_eq!(s.get_attrs(&format!("{p}/legacy")).unwrap(), strings, "an all-string object reads back as strings");
    assert!(s.get_attrs(&format!("{p}/legacy")).unwrap().values().all(Value::is_string));
}

fn q(
    prefix: &str,
    order: Option<&str>,
    desc: bool,
    pred: Option<(&str, &str)>,
    limit: usize,
    cursor: Option<Cursor>,
) -> Query {
    Query {
        prefix: prefix.to_string(),
        order_by: order.map(String::from),
        descending: desc,
        predicate: pred.map(|(k, v)| (k.to_string(), v.to_string())),
        limit,
        cursor,
        deadline: None,
    }
}

fn paths(rows: &[crate::store::QueryRow], prefix: &str) -> Vec<String> {
    rows.iter().map(|r| r.path.strip_prefix(prefix).unwrap_or(&r.path).to_string()).collect()
}

/// D4 equality: a string matches byte for byte; a non-string matches when the literal parses as
/// JSON and the canonical forms are equal.
fn check_filter(s: &dyn Store, pre: &str) {
    let seed: Vec<(&str, Option<Value>)> = vec![
        ("str3", Some(json!("3"))),
        ("num3", Some(json!(3))),
        ("num3f", Some(normalize_value(json!(3.0)).unwrap())),
        ("strtrue", Some(json!("true"))),
        ("booltrue", Some(json!(true))),
        ("abc", Some(json!("abc"))),
        ("arr1", Some(json!([1]))),
        ("num4", Some(json!(4))),
        ("absent", None),
    ];
    for (name, v) in seed {
        let attrs = match v {
            Some(v) => one("n", v),
            None => one("other", json!("x")),
        };
        s.put_attrs(&format!("{pre}{name}"), &attrs).unwrap();
    }
    let run = |lit: &str| -> Vec<String> {
        let (rows, next) = s.query(&q(pre, None, false, Some(("n", lit)), 0, None)).unwrap();
        assert!(next.is_none());
        paths(&rows, pre)
    };
    assert_eq!(run("3"), ["num3", "num3f", "str3"], "n=3 matches \"3\" and both numeric 3s");
    assert_eq!(run("true"), ["booltrue", "strtrue"], "n=true matches \"true\" and true");
    assert_eq!(run("abc"), ["abc"], "n=abc matches only the string");
    assert_eq!(run("3.0"), ["num3", "num3f"], "3.0 is canonical 3 for a number, but not byte-equal to \"3\"");
    assert_eq!(run("03"), Vec::<String>::new(), "03 is not JSON, and is no stored string");
    assert_eq!(run("[1]"), ["arr1"], "a container matches by canonical form");
    assert_eq!(run("null"), Vec::<String>::new(), "null matches nothing, absent is not null");
}

/// D4 order: rank (string/absent, number, boolean, array, object), within rank, then path.
fn check_order(s: &dyn Store, pre: &str) {
    let seed: Vec<(&str, Option<Value>)> = vec![
        ("p1", Some(json!("b"))),
        ("p2", Some(json!("a"))),
        ("p3", None),
        ("p4", Some(json!(10))),
        ("p5", Some(json!(9))),
        ("p6", Some(json!(false))),
        ("p7", Some(json!(true))),
        ("p8", Some(json!([1]))),
        ("p9", Some(json!({"a": 1}))),
        ("p10", Some(json!([2]))),
        ("p11", Some(json!(-5))),
        ("p12", Some(json!(0.5))),
    ];
    for (name, v) in seed {
        let attrs = match v {
            Some(v) => one("n", v),
            None => one("other", json!("x")),
        };
        s.put_attrs(&format!("{pre}{name}"), &attrs).unwrap();
    }
    // absent sorts as "" (first), then "a","b"; numbers -5 < 0.5 < 9 < 10; false < true;
    // arrays tie, broken by path ("p10" < "p8" bytewise); then the object.
    let asc = ["p3", "p2", "p1", "p11", "p12", "p5", "p4", "p6", "p7", "p10", "p8", "p9"];
    let desc: Vec<&str> = asc.iter().rev().copied().collect();
    for (descending, want) in [(false, asc.to_vec()), (true, desc)] {
        let (rows, next) = s.query(&q(pre, Some("n"), descending, None, 0, None)).unwrap();
        assert!(next.is_none());
        assert_eq!(paths(&rows, pre), want, "descending={descending}");
        // pageSize 2 walks the same sequence: no duplicates, no gaps.
        for limit in [2usize, 5] {
            let mut got = Vec::new();
            let mut cursor = None;
            for _ in 0..20 {
                let (page, next) = s.query(&q(pre, Some("n"), descending, None, limit, cursor.take())).unwrap();
                got.extend(paths(&page, pre));
                match next {
                    Some(c) => cursor = Some(c),
                    None => break,
                }
            }
            assert_eq!(got, want, "descending={descending} limit={limit}");
        }
    }
}

fn each_local_store(f: impl Fn(&dyn Store, &str)) {
    f(&MemStore::new(), "t/");
    let dir = tempfile::tempdir().unwrap();
    let fs = FsStore::open(dir.path()).unwrap();
    f(&fs, "t/");
}

#[test]
fn local_stores_typed_round_trip_filter_order_and_reopen() {
    each_local_store(check_round_trip);
    let dir = tempfile::tempdir().unwrap();
    let m: Attrs = BTreeMap::from([
        ("n".to_string(), json!(7)),
        ("o".to_string(), json!({"a": [null]})),
        ("s".to_string(), json!("x")),
    ]);
    FsStore::open(dir.path()).unwrap().put_attrs("r/1", &m).unwrap();
    assert_eq!(FsStore::open(dir.path()).unwrap().get_attrs("r/1").unwrap(), m);
    each_local_store(|s, p| check_filter(s, &format!("{p}f/")));
    each_local_store(|s, p| check_order(s, &format!("{p}o/")));
    fs_store_reopens_with_a_depth_64_default_and_object_value();
}

#[cfg(feature = "postgres")]
mod pg {
    use super::*;

    fn tag(kind: &str) -> String {
        format!(
            "{kind}{}x{}/",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        )
    }

    fn with_pg(name: &str, f: impl Fn(&dyn Store, &str)) {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG set without RESTACT_DATABASE_URL"
            );
            eprintln!("SKIP {name}: RESTACT_DATABASE_URL unset");
            return;
        };
        let pg = crate::pg::test_support::connect(&url).expect("connect postgres");
        let pre = tag("tv");
        f(pg.store.as_ref(), &pre);
        for p in pg.store.list_objects().unwrap().into_iter().filter(|p| p.starts_with(&pre)) {
            let _ = pg.store.delete_attrs(&p);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pg_typed_attrs_filter_order_and_paging() {
        with_pg("pg_typed_attrs_round_trip", check_round_trip);
        with_pg("pg_typed_filter", |s, p| check_filter(s, &format!("{p}f/")));
        with_pg("pg_typed_order_and_paging", |s, p| check_order(s, &format!("{p}o/")));
    }
}

// ---- 6. page-token compatibility -----------------------------------------------------------

fn id() -> QueryIdentity<'static> {
    QueryIdentity {
        prefix: "p/",
        order_by: Some("m"),
        descending: false,
        predicate: None,
        subject: Some("alice"),
        placed: None,
    }
}

fn lp(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

/// A token minted exactly as the host did before #815 (version 0x01), for `id()` on the Listing
/// plane: this is pagination already in flight across the upgrade.
fn mint_v1(key: &[u8; 32], order_value: &str, path: &str) -> String {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
    let mut aad = b"restact-page-token".to_vec();
    aad.extend_from_slice(&[0x01, 0x01]); // version, Listing plane
    lp(&mut aad, b"p/");
    aad.push(0x01);
    lp(&mut aad, b"m");
    aad.push(0x00); // ascending
    aad.push(0x00); // no predicate
    aad.push(0x01);
    lp(&mut aad, b"alice");
    let mut plain = Vec::new();
    lp(&mut plain, order_value.as_bytes());
    lp(&mut plain, path.as_bytes());
    plain.resize(plain.len().div_ceil(64).max(1) * 64, 0);
    let nonce = [9u8; 12];
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).unwrap())
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad), &mut plain)
        .unwrap();
    let mut raw = vec![0x01];
    raw.extend_from_slice(&nonce);
    raw.extend_from_slice(&plain);
    URL_SAFE_NO_PAD.encode(raw)
}

fn a_v1_page_token_still_resumes_with_a_string_order_value() {
    let key = PageTokenKey::from_bytes(&[5; 32]);
    let tok = mint_v1(&[5; 32], "some-string", "p/9");
    assert_eq!(
        key.open(TokenPlane::Listing, &id(), &tok).expect("a v1 token resumes"),
        Cursor::new("some-string", "p/9")
    );
    // The version byte is bound: relabelling a v1 token as v2 is refused.
    let mut raw = URL_SAFE_NO_PAD.decode(&tok).unwrap();
    raw[0] = 0x02;
    assert!(key.open(TokenPlane::Listing, &id(), &URL_SAFE_NO_PAD.encode(raw)).is_err());
}

fn a_new_page_token_is_version_2_and_round_trips_a_canonical_order_value() {
    let key = PageTokenKey::from_bytes(&[5; 32]);
    for (identity, ov) in [(id(), "10"), (id(), "{\"a\":1}"), (QueryIdentity { order_by: None, ..id() }, "p/1")] {
        let tok = key.seal(TokenPlane::Query, &identity, &Cursor::new(ov, "p/1")).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(&tok).unwrap()[0], 0x02, "new tokens carry version 0x02");
        assert_eq!(key.open(TokenPlane::Query, &identity, &tok).unwrap(), Cursor::new(ov, "p/1"));
    }
}

fn page_tokens_round_trip_ranks_2_to_5_and_refuse_0_and_6() {
    let key = PageTokenKey::from_bytes(&[5; 32]);
    for rank in 2..=5u8 {
        let c = Cursor::with_rank("7", "p/1", rank);
        let tok = key.seal(TokenPlane::Query, &id(), &c).unwrap();
        assert_eq!(key.open(TokenPlane::Query, &id(), &tok).unwrap(), c, "rank {rank}");
    }
    for rank in [0u8, 6] {
        let tok = key.seal(TokenPlane::Query, &id(), &Cursor::with_rank("7", "p/1", rank)).unwrap();
        assert!(key.open(TokenPlane::Query, &id(), &tok).is_err(), "rank {rank} must be refused");
    }
}

fn canonical_json_is_total_over_out_of_range_integers() {
    assert_eq!(cj(&json!(u64::MAX)), "18446744073709551615");
    assert_eq!(cj(&json!(i64::MIN)), "-9223372036854775808");
    // Only the normalizer refuses.
    assert!(normalize_value(json!(u64::MAX)).is_err());
}

// ---- 7. D6: readers fail closed on a non-string `$` member ---------------------------------

fn object_policy_from_attrs_denies_on_a_non_string_policy() {
    let garbage = [json!(7), json!(true), json!({"read": ["public"]}), json!(["public"]), json!(null)];
    for g in garbage {
        let attrs: Attrs = one("$policy", g.clone());
        let p = object_policy_from_attrs(&attrs);
        assert!(
            p.read.is_empty() && p.write.is_empty() && p.delete.is_empty(),
            "a non-string $policy ({g}) must deny all, not coerce or default to public: {p:?}"
        );
    }
    // Control: a string policy parses as before.
    let ok = object_policy_from_attrs(&one("$policy", json!(r#"{"read":["owner"]}"#)));
    assert!(!ok.read.is_empty());
}

// ---- 8. #816: the WIT boundary and typed defaults -------------------------------------------

fn property_value_boundary_follows_d1() {
    use crate::wasm_exec::rest_act::plugin::object::PropertyValue::{Json, Text};
    use crate::wasm_exec::{value_in, value_out};
    // A string is `text`; anything else is `json` in canonical form.
    assert!(matches!(value_out(&json!("a")), Text(s) if s == "a"));
    assert!(matches!(value_out(&json!({"b": 1, "a": [true]})), Json(t) if t == r#"{"a":[true],"b":1}"#));
    // Writes: text is a string; json is parsed, normalized, and a json string is the string.
    assert_eq!(value_in(Text("[1]".into())).unwrap(), json!("[1]"));
    assert_eq!(value_in(Json("[1,2.0]".into())).unwrap(), json!([1, 2]));
    assert_eq!(value_in(Json("\"s\"".into())).unwrap(), json!("s"));
    for bad in ["null", "{", "9007199254740992", "1e400", ""] {
        match value_in(Json(bad.into())) {
            Err(crate::wasm_exec::InvokeError::Refused { code, .. }) => assert_eq!(code, "invalid-input", "{bad}"),
            other => panic!("{bad}: {other:?}"),
        }
    }
}

fn a_non_string_default_is_admitted_and_normalized() {
    let ps = crate::management::parse_props_body(
        br#"{"dataProperties":[{"name":"c","default":0},{"name":"d","default":5.0},{"name":"e","default":{"a":[1]}}]}"#,
    )
    .unwrap();
    assert_eq!(
        ps.iter().map(|p| p.default.clone().unwrap()).collect::<Vec<_>>(),
        [json!(0), json!(5), json!({"a": [1]})]
    );
    assert!(crate::management::parse_props_body(br#"{"dataProperties":[{"name":"c","default":9007199254740992}]}"#)
        .is_err());
}

// ---- depth bound (review fix) --------------------------------------------------------------

fn nest(arr: bool, depth: usize) -> Value {
    let mut v = json!(1);
    for _ in 1..depth {
        v = if arr { json!([v]) } else { json!({ "k": v }) };
    }
    if arr {
        json!([v])
    } else {
        json!({ "k": v })
    }
}

fn normalize_value_bounds_depth_at_64() {
    for arr in [true, false] {
        assert!(normalize_value(nest(arr, 64)).is_ok(), "depth 64 admitted (array={arr})");
        let e = normalize_value(nest(arr, 65)).expect_err("depth 65 refused");
        assert!(e.to_string().contains("deeper than 64"), "{e}");
    }
}

fn fs_store_reopens_with_a_depth_64_default_and_object_value() {
    let dir = tempfile::tempdir().unwrap();
    let deep = normalize_value(nest(true, 64)).unwrap();
    let mut rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
        "route": "docs:count", "kind": "action", "sha256": "0".repeat(64),
        "fuel": 1, "memory_bytes": 2, "wall_clock_ms": 3,
    }))
    .unwrap();
    rec.data_properties = vec![serde_json::from_value(json!({"name": "d", "default": deep.clone()})).unwrap()];
    let m: Attrs = BTreeMap::from([("deep".to_string(), deep.clone())]);
    {
        let s = FsStore::open(dir.path()).unwrap();
        s.put_deployment(&rec).unwrap();
        s.put_attrs("r/1", &m).unwrap();
    }
    let s = FsStore::open(dir.path()).expect("reopens");
    assert_eq!(s.deployments().unwrap()[0].data_properties[0].default, Some(deep));
    assert_eq!(s.get_attrs("r/1").unwrap(), m);
    s.put_deployment(&rec).expect("a later deploy still works");
}

fn value_in_parses_json_strictly() {
    use crate::wasm_exec::rest_act::plugin::object::PropertyValue as P;
    match crate::wasm_exec::value_in(P::Json(r#"{"a":1,"a":2}"#.into())) {
        Err(crate::wasm_exec::InvokeError::Refused { code, .. }) => assert_eq!(code, "invalid-input"),
        other => panic!("expected invalid-input, got {other:?}"),
    }
    assert!(crate::wasm_exec::value_in(P::Json(serde_json::to_string(&nest(true, 65)).unwrap())).is_err(), "depth 65");
}

#[test]
fn jcs_canonicalization_vectors_key_order_and_escaping() {
    crate::tests::test_support::run_cases!(
        jcs_appendix_b_number_vectors,
        jcs_number_formatting_table,
        jcs_rfc_section_3_2_2_example,
        jcs_sorts_keys_by_utf16_code_units,
        jcs_nested_sort_and_no_whitespace,
        jcs_string_escaping,
        canonical_json_is_total_over_out_of_range_integers,
    );
}

#[test]
fn normalize_value_rules_and_depth_bound() {
    crate::tests::test_support::run_cases!(
        normalize_folds_integral_doubles_and_negative_zero,
        normalize_integer_boundary_is_2_pow_53_minus_1,
        normalize_refuses_top_level_null_only,
        normalize_value_bounds_depth_at_64,
    );
}

#[test]
fn canonical_bytes_etag_compatibility() {
    crate::tests::test_support::run_cases!(
        canonical_bytes_of_all_string_maps_are_unchanged,
        canonical_bytes_distinguish_a_typed_value_from_its_string_and_follow_jcs_key_order,
    );
}

#[test]
fn page_token_v1_v2_and_ranks() {
    crate::tests::test_support::run_cases!(
        a_v1_page_token_still_resumes_with_a_string_order_value,
        a_new_page_token_is_version_2_and_round_trips_a_canonical_order_value,
        page_tokens_round_trip_ranks_2_to_5_and_refuse_0_and_6,
    );
}

#[test]
fn policy_fail_closed_and_wit_property_value_boundary() {
    crate::tests::test_support::run_cases!(
        object_policy_from_attrs_denies_on_a_non_string_policy,
        property_value_boundary_follows_d1,
        a_non_string_default_is_admitted_and_normalized,
        value_in_parses_json_strictly,
    );
}
