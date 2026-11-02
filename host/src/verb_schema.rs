//! Verb-schema profile validator and `$ref` relocation (ADR-0137 D2/D7). STUB: tests first.
#![allow(dead_code)] // stub until task 01 is implemented and task 02/03 call it

use serde_json::Value;

/// Check `v` against the self-contained 2020-12 profile (ADR-0137 D2). `Err` names the JSON
/// Pointer of the offending node and the rule broken.
pub(crate) fn validate_schema(_v: &Value) -> Result<(), String> {
    Ok(()) // STUB
}

/// Rewrite every schema-position `$ref` `#P` to `#<prefix>P` (ADR-0137 D7). `prefix` is already
/// RFC 6901-escaped and URI-fragment-encoded and is inserted verbatim.
pub(crate) fn relocate_refs(v: &Value, _prefix: &str) -> Value {
    v.clone() // STUB
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn ok(v: Value) {
        if let Err(e) = validate_schema(&v) {
            panic!("expected accept, got Err({e}) for {v}");
        }
    }
    /// Refused, and the message names `ptr` (the offending node's JSON Pointer).
    fn refused(v: Value, ptr: &str) {
        match validate_schema(&v) {
            Ok(()) => panic!("expected refusal at {ptr:?}, got Ok for {v}"),
            Err(e) => assert!(e.contains(ptr), "message {e:?} must name {ptr:?}"),
        }
    }
    fn refused_any(v: Value) {
        assert!(validate_schema(&v).is_err(), "expected refusal for {v}");
    }
    /// `n` nested objects: `{"not":{"not":...{}}}`, so the deepest value sits at level `n`.
    fn nest(n: usize) -> Value {
        let mut v = json!({});
        for _ in 1..n {
            v = json!({ "not": v });
        }
        v
    }

    // ---- accepted ----

    #[test]
    fn accepts_bool_and_empty() {
        ok(json!(true));
        ok(json!(false));
        ok(json!({}));
    }

    #[test]
    fn accepts_realistic_object_schema() {
        ok(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"name": {"type": "string", "minLength": 1}, "tags": {"type": "array", "items": {"type": "string"}}},
            "required": ["name"],
            "additionalProperties": false
        }));
    }

    #[test]
    fn accepts_defs_ref_and_recursive_root_ref() {
        ok(json!({"$defs": {"Item": {"type": "string"}}, "items": {"$ref": "#/$defs/Item"}}));
        ok(json!({"properties": {"child": {"$ref": "#"}}}));
    }

    #[test]
    fn accepts_escaped_and_percent_encoded_ref_targets() {
        ok(json!({"$defs": {"a/b": {}, "a b": {}},
                  "properties": {"x": {"$ref": "#/$defs/a~1b"}, "y": {"$ref": "#/$defs/a%20b"}}}));
    }

    #[test]
    fn accepts_integral_float_type_array_and_unknown_keywords() {
        ok(json!({"minLength": 1.0}));
        ok(json!({"type": ["string", "null"]}));
        ok(json!({"example": {"$ref": "https://x"}, "x-foo": [1, {"$id": "z"}], "discriminator": {"propertyName": "k"}}));
    }

    #[test]
    fn accepts_data_keywords_holding_ref_shaped_values() {
        ok(json!({"enum": [{"$ref": "https://x"}], "const": {"$ref": "https://x"}, "default": {"$id": "q"}}));
    }

    #[test]
    fn accepts_depth_exactly_64() {
        ok(nest(64));
    }

    // ---- refused ----

    #[test]
    fn refuses_non_object_non_bool_root() {
        refused_any(json!(5));
        refused_any(json!("s"));
        refused_any(json!(null));
        refused_any(json!([]));
    }

    #[test]
    fn refuses_non_schema_in_schema_position() {
        refused(json!({"properties": {"a": 5}}), "/properties/a");
    }

    #[test]
    fn refuses_wrong_root_dollar_schema() {
        refused_any(json!({"$schema": "http://json-schema.org/draft-07/schema#"}));
    }

    #[test]
    fn refuses_dollar_schema_below_root() {
        refused(json!({"properties": {"a": {"$schema": "https://json-schema.org/draft/2020-12/schema"}}}), "/properties/a/$schema");
    }

    #[test]
    fn refuses_each_banned_keyword() {
        for k in ["$id", "$anchor", "$dynamicAnchor", "$dynamicRef", "$vocabulary"] {
            refused(json!({"properties": {"a": {k: "x"}}}), &format!("/properties/a/{k}"));
        }
    }

    #[test]
    fn refuses_remote_relative_and_anchor_refs() {
        refused(json!({"items": {"$ref": "https://example.com/s.json"}}), "/items/$ref");
        refused(json!({"items": {"$ref": "other.json#/x"}}), "/items/$ref");
        refused(json!({"items": {"$ref": "#foo"}}), "/items/$ref");
    }

    #[test]
    fn refuses_dangling_ref() {
        refused(json!({"items": {"$ref": "#/$defs/missing"}}), "/items/$ref");
    }

    #[test]
    fn refuses_ref_resolving_to_a_non_schema() {
        refused(json!({"properties": {"a": {"description": "d"}, "b": {"$ref": "#/properties/a/description"}}}), "/properties/b/$ref");
    }

    #[test]
    fn refuses_ref_with_invalid_percent_utf8() {
        refused(json!({"items": {"$ref": "#/%FF"}}), "/items/$ref");
    }

    #[test]
    fn refuses_non_string_ref() {
        refused(json!({"items": {"$ref": 5}}), "/items/$ref");
    }

    #[test]
    fn refuses_depth_65() {
        refused_any(nest(65));
    }

    #[test]
    fn refuses_nul_in_key_and_in_values() {
        refused_any(json!({"properties": {"a\u{0}b": {}}}));
        refused(json!({"properties": {"a": {"description": "x\u{0}y"}}}), "/properties/a/description");
        refused_any(json!({"enum": ["ok", {"k": "v\u{0}"}]}));
    }

    #[test]
    fn refuses_bad_type() {
        refused(json!({"properties": {"a": {"type": "strnig"}}}), "/properties/a/type");
        refused(json!({"type": []}), "/type");
        refused(json!({"type": ["string", "string"]}), "/type");
    }

    #[test]
    fn refuses_bad_required_shapes() {
        refused(json!({"required": "a"}), "/required");
        refused(json!({"required": ["a", "a"]}), "/required");
        refused(json!({"dependentRequired": {"a": "b"}}), "/dependentRequired");
    }

    #[test]
    fn refuses_bad_applicator_shapes() {
        refused(json!({"allOf": []}), "/allOf");
        refused(json!({"properties": []}), "/properties");
        refused(json!({"items": 5}), "/items");
    }

    #[test]
    fn refuses_bad_numeric_and_scalar_shapes() {
        refused(json!({"minLength": -1}), "/minLength");
        refused(json!({"minLength": 1.5}), "/minLength");
        refused(json!({"multipleOf": 0}), "/multipleOf");
        refused(json!({"maximum": "1"}), "/maximum");
        refused(json!({"uniqueItems": "yes"}), "/uniqueItems");
    }

    #[test]
    fn names_the_deep_pointer_of_a_nested_bad_shape() {
        refused(json!({"$defs": {"X": {"properties": {"y": {"items": 5}}}}}), "/$defs/X/properties/y/items");
    }

    // ---- relocation ----

    #[test]
    fn relocates_refs_under_prefix() {
        let s = json!({"$ref": "#/$defs/A", "$defs": {"A": {"$ref": "#"}}});
        assert_eq!(
            relocate_refs(&s, "/properties/input"),
            json!({"$ref": "#/properties/input/$defs/A", "$defs": {"A": {"$ref": "#/properties/input"}}})
        );
    }

    #[test]
    fn relocates_nested_schema_positions() {
        let s = json!({"properties": {"a": {"$ref": "#/$defs/A"}}, "items": {"$ref": "#"}, "allOf": [{"$ref": "#/$defs/A"}], "$defs": {"A": {}}});
        assert_eq!(
            relocate_refs(&s, "/p"),
            json!({"properties": {"a": {"$ref": "#/p/$defs/A"}}, "items": {"$ref": "#/p"}, "allOf": [{"$ref": "#/p/$defs/A"}], "$defs": {"A": {}}})
        );
    }

    #[test]
    fn relocation_leaves_data_and_unknown_keywords_alone() {
        let s = json!({"enum": [{"$ref": "#/x"}], "const": {"$ref": "#/x"}, "default": {"$ref": "#/x"},
                       "examples": [{"$ref": "#/x"}], "x-foo": {"$ref": "#/x"}});
        assert_eq!(relocate_refs(&s, "/p"), s);
    }

    #[test]
    fn relocation_leaves_bool_schemas_unchanged() {
        assert_eq!(relocate_refs(&json!(true), "/p"), json!(true));
        assert_eq!(relocate_refs(&json!(false), "/p"), json!(false));
    }

    #[test]
    fn relocation_inserts_encoded_prefix_verbatim() {
        let s = json!({"$ref": "#/$defs/A", "$defs": {"A": {}}});
        let p = "/paths/~1v1~1a~1%7Bid%7D:v/post/requestBody";
        assert_eq!(
            relocate_refs(&s, p),
            json!({"$ref": format!("#{p}/$defs/A"), "$defs": {"A": {}}})
        );
    }
}
