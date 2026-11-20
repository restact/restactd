//! Typed property values (ADR-0136 D1, #816): the SDK exposes the WIT `property-value` variant on its
//! object API, and an optional `json` Cargo feature converts it to and from `serde_json::Value`.
//!
//! Run: `cargo test --features object,json` (the `object` feature selects the world that has the
//! object interface). Until dispatch 2 of #816 these fail to COMPILE: `restact_sdk::object` has no
//! `PropertyValue`, there is no `json` feature, and `lib.rs` still calls the old string-typed bindings.
//!
//! The conversion contract the tests pin (the implementer may add more, not less):
//!   * `restact_sdk::object::PropertyValue` is the bindings' variant: `Text(String)` and `Json(String)`.
//!   * `TryFrom<serde_json::Value> for PropertyValue`: a string is `Text` (raw, unquoted); any other
//!     value is `Json` carrying canonical (RFC 8785) text; a top-level `Null` is an `invalid-input` error.
//!   * `TryFrom<PropertyValue> for serde_json::Value`: `Text(s)` is `Value::String(s)`; `Json(t)` is the
//!     parse of `t`; malformed `t`, or a `Json` that parses to top-level null, is an `invalid-input` error.
//!     A `Json` that parses to a string is that string (one stored form).
//!   * The error type is `restact_sdk::Error` (the `invocation-error` record) with code `invalid-input`.
#![cfg(feature = "object")]

use restact_sdk::object::PropertyValue;

#[test]
fn the_variant_has_text_and_json_cases() {
    // Exhaustive match: a third case (or a renamed one) breaks this loudly.
    for v in [PropertyValue::Text("abc".into()), PropertyValue::Json("5".into())] {
        match v {
            PropertyValue::Text(s) => assert_eq!(s, "abc"),
            PropertyValue::Json(t) => assert_eq!(t, "5"),
        }
    }
}

#[cfg(feature = "json")]
mod json {
    use super::PropertyValue;
    use serde_json::{json, Value};

    fn to_pv(v: Value) -> Result<PropertyValue, restact_sdk::Error> {
        PropertyValue::try_from(v)
    }
    fn to_value(p: PropertyValue) -> Result<Value, restact_sdk::Error> {
        Value::try_from(p)
    }
    fn text(p: &PropertyValue) -> &str {
        match p {
            PropertyValue::Text(s) | PropertyValue::Json(s) => s,
        }
    }

    #[test]
    fn a_string_is_text_raw_and_unquoted() {
        let p = to_pv(json!("abc")).unwrap();
        assert!(matches!(p, PropertyValue::Text(ref s) if s == "abc"), "got {}", text(&p));
        // The string \"5\" is still text: it must not be confused with the number 5.
        assert!(matches!(to_pv(json!("5")).unwrap(), PropertyValue::Text(ref s) if s == "5"));
        assert!(matches!(to_pv(json!("")).unwrap(), PropertyValue::Text(ref s) if s.is_empty()));
    }

    #[test]
    fn any_other_value_is_json_in_canonical_form() {
        assert!(matches!(to_pv(json!(5)).unwrap(), PropertyValue::Json(ref t) if t == "5"));
        assert!(matches!(to_pv(json!(true)).unwrap(), PropertyValue::Json(ref t) if t == "true"));
        assert!(matches!(to_pv(json!([1, 2])).unwrap(), PropertyValue::Json(ref t) if t == "[1,2]"));
        // Keys sorted (RFC 8785), no whitespace, nested null kept as data.
        let p = to_pv(json!({"z": 1, "a": [null, "x"]})).unwrap();
        assert!(matches!(p, PropertyValue::Json(ref t) if t == r#"{"a":[null,"x"],"z":1}"#), "got {}", text(&p));
        // A number with a fraction round-trips through its shortest form.
        assert!(matches!(to_pv(json!(1.5)).unwrap(), PropertyValue::Json(ref t) if t == "1.5"));
    }

    #[test]
    fn a_top_level_null_is_invalid_input() {
        let e = to_pv(Value::Null).expect_err("top-level null is not a value");
        assert_eq!(e.code, "invalid-input");
    }

    #[test]
    fn reading_back_maps_text_and_json_to_values() {
        assert_eq!(to_value(PropertyValue::Text("abc".into())).unwrap(), json!("abc"));
        assert_eq!(to_value(PropertyValue::Text("5".into())).unwrap(), json!("5"));
        assert_eq!(to_value(PropertyValue::Json("5".into())).unwrap(), json!(5));
        assert_eq!(to_value(PropertyValue::Json(r#"{"a":[1]}"#.into())).unwrap(), json!({"a": [1]}));
        assert_eq!(to_value(PropertyValue::Json("true".into())).unwrap(), json!(true));
        // One stored form: a json payload that parses to a string is that string.
        assert_eq!(to_value(PropertyValue::Json(r#""abc""#.into())).unwrap(), json!("abc"));
    }

    #[test]
    fn reading_back_a_malformed_or_null_json_is_invalid_input() {
        for bad in ["{oops", "", "null"] {
            let e = to_value(PropertyValue::Json(bad.into())).expect_err(bad);
            assert_eq!(e.code, "invalid-input", "Json({bad:?})");
        }
    }

    #[test]
    fn a_value_survives_a_round_trip() {
        for v in [json!("abc"), json!("5"), json!(5), json!(1.5), json!(false), json!([1, "a"]), json!({"a": {"b": [null]}})] {
            let back = to_value(to_pv(v.clone()).unwrap()).unwrap();
            assert_eq!(back, v);
        }
    }
}
