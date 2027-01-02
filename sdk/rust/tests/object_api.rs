//! Typed property values (ADR-0136 D1) and binary writes (`set_bytes`/`set_bytes_at`) on the
//! SDK's `object` module (feature `object`), plus optional RFC 8785 JSON conversions (feature
//! `json`). The signatures of the update, select and limited compose wrappers are pinned here too.
//!
//! Run: `cargo test --features object,json,compose --test object_api`.
//!
//! The `set_bytes` contract: content type first, then the bytes (the WIT argument order); `_at` takes the
//! path first, like `set_at`. The error is `restact_sdk::Error`, the WIT `invocation-error` passed through
//! unchanged, as `set` and `set_at` do, so a host refusal reaches the verb with its code.
//!
//! The conversion contract the `json` tests pin (more may be added, not less):
//!   * `restact_sdk::object::PropertyValue` is the bindings' variant: `Text(String)` and `Json(String)`.
//!   * `TryFrom<serde_json::Value> for PropertyValue`: a string is `Text` (raw, unquoted); any other
//!     value is `Json` carrying canonical (RFC 8785) text; a top-level `Null` is an `invalid-input` error.
//!   * `TryFrom<PropertyValue> for serde_json::Value`: `Text(s)` is `Value::String(s)`; `Json(t)` is the
//!     parse of `t`; malformed `t`, or a `Json` that parses to top-level null, is an `invalid-input` error.
//!     A `Json` that parses to a string is that string (one stored form).
//!   * The error type is `restact_sdk::Error` (the `invocation-error` record) with code `invalid-input`.
#![cfg(feature = "object")]

use restact_sdk::object::{self, PropertyValue};
use restact_sdk::Error;

#[test]
fn property_value_variants_and_set_bytes_signatures() {
    // Exhaustive match: a third case (or a renamed one) breaks this loudly.
    for v in [PropertyValue::Text("abc".into()), PropertyValue::Json("5".into())] {
        match v {
            PropertyValue::Text(s) => assert_eq!(s, "abc"),
            PropertyValue::Json(t) => assert_eq!(t, "5"),
        }
    }

    // Content type first, then bytes (WIT argument order); `_at` takes path first, like `set_at`.
    let set_bytes_fn: fn(&str, &[u8]) -> Result<(), Error> = object::set_bytes;
    let set_bytes_at_fn: fn(&str, &str, &[u8]) -> Result<(), Error> = object::set_bytes_at;
    let _ = (set_bytes_fn, set_bytes_at_fn);
}

#[test]
fn update_and_query_select_signatures() {
    // Path first, like `set_at`; `compare` follows `expected` (WIT argument order).
    let update_at_fn: fn(&str, &str, PropertyValue) -> Result<(), Error> = object::update_at;
    type UpdateAtIf = fn(&str, &str, PropertyValue, Option<PropertyValue>, Option<&str>) -> Result<(), Error>;
    let update_at_if_fn: UpdateAtIf = object::update_at_if;
    // `query`'s arguments, then the selected names.
    type QuerySelect = fn(
        &str,
        Option<&str>,
        bool,
        Option<(&str, &str)>,
        u32,
        Option<&object::QueryCursor>,
        &[&str],
    ) -> object::QueryPage;
    let query_select_fn: QuerySelect = object::query_select;
    let _ = (update_at_fn, update_at_if_fn, query_select_fn);
}

#[test]
fn get_many_at_signature() {
    type GetManyAt = fn(&str, &[&str]) -> Vec<(String, PropertyValue)>;
    let get_many_at_fn: GetManyAt = object::get_many_at;
    let _ = get_many_at_fn;
}

#[test]
fn remove_at_if_signature() {
    type RemoveAtIf = fn(&str, &str, Option<PropertyValue>, Option<&str>) -> Result<(), Error>;
    let remove_at_if_fn: RemoveAtIf = object::remove_at_if;
    let _ = remove_at_if_fn;
}

#[cfg(feature = "compose")]
#[test]
fn compose_limited_signature() {
    use restact_sdk::{CallLimits, Payload};

    let compose_limited_fn: fn(&str, &[u8], CallLimits) -> Result<Payload, Error> = restact_sdk::compose_limited;
    // Each member is optional on its own.
    let _ = (compose_limited_fn, CallLimits { fuel: Some(1_u64), wall_ms: None::<u32> });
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
    fn value_conversions_errors_and_round_trip() {
        // Value -> PropertyValue: strings become raw unquoted Text; non-strings become canonical
        // (RFC 8785) Json; top-level null is invalid-input.
        let to_pv_text_cases = [
            ("plain string", json!("abc"), "abc"),
            ("numeric string stays text", json!("5"), "5"),
            ("empty string", json!(""), ""),
        ];
        for (label, input, expected) in to_pv_text_cases {
            let p = to_pv(input).unwrap();
            assert!(matches!(p, PropertyValue::Text(ref s) if s == expected), "{label}: got {}", text(&p));
        }

        let to_pv_json_cases = [
            ("integer", json!(5), "5"),
            ("bool", json!(true), "true"),
            ("array", json!([1, 2]), "[1,2]"),
            // Keys sorted (RFC 8785), no whitespace, nested null kept as data.
            ("object with sorted keys and nested null", json!({"z": 1, "a": [null, "x"]}), r#"{"a":[null,"x"],"z":1}"#),
            // A number with a fraction round-trips through its shortest form.
            ("float", json!(1.5), "1.5"),
        ];
        for (label, input, expected) in to_pv_json_cases {
            let p = to_pv(input).unwrap();
            assert!(matches!(p, PropertyValue::Json(ref t) if t == expected), "{label}: got {}", text(&p));
        }

        let e = to_pv(Value::Null).expect_err("top-level null is not a value");
        assert_eq!(e.code, "invalid-input", "top-level null error code");

        // PropertyValue -> Value: Text maps to String; Json parses; one stored form for JSON string.
        let to_val_cases = [
            ("text abc", PropertyValue::Text("abc".into()), json!("abc")),
            ("text 5", PropertyValue::Text("5".into()), json!("5")),
            ("json 5", PropertyValue::Json("5".into()), json!(5)),
            ("json object", PropertyValue::Json(r#"{"a":[1]}"#.into()), json!({"a": [1]})),
            ("json true", PropertyValue::Json("true".into()), json!(true)),
            ("json string collapses to string", PropertyValue::Json(r#""abc""#.into()), json!("abc")),
        ];
        for (label, pv, expected) in to_val_cases {
            assert_eq!(to_value(pv).unwrap(), expected, "{label}");
        }

        // Malformed or top-level null JSON payload -> invalid-input.
        for bad in ["{oops", "", "null"] {
            let e = to_value(PropertyValue::Json(bad.into())).expect_err(bad);
            assert_eq!(e.code, "invalid-input", "Json({bad:?})");
        }

        // Round-trip Value -> PropertyValue -> Value.
        for v in
            [json!("abc"), json!("5"), json!(5), json!(1.5), json!(false), json!([1, "a"]), json!({"a": {"b": [null]}})]
        {
            let back = to_value(to_pv(v.clone()).unwrap()).unwrap();
            assert_eq!(back, v, "round-trip for {v}");
        }
    }
}
