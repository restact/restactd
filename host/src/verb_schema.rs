//! Verb-schema profile validator and `$ref` relocation (ADR-0137 D2/D7).
#![allow(dead_code)] // callers land in tasks 02/03

use crate::canonical_json::MAX_VALUE_DEPTH;
use serde_json::Value;

/// How a keyword's value is walked.
enum Kind {
    Schema,
    Map,
    Arr,
    Other,
}

fn kind(k: &str) -> Kind {
    match k {
        "items" | "contains" | "additionalProperties" | "propertyNames" | "if" | "then" | "else" | "not"
        | "unevaluatedItems" | "unevaluatedProperties" | "contentSchema" => Kind::Schema,
        "$defs" | "properties" | "patternProperties" | "dependentSchemas" => Kind::Map,
        "prefixItems" | "allOf" | "anyOf" | "oneOf" => Kind::Arr,
        _ => Kind::Other,
    }
}

fn esc(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}

/// Depth (whole value, data included) and U+0000 (strings and keys) checks.
fn scan(v: &Value, depth: usize, ptr: &str) -> Result<(), String> {
    match v {
        Value::String(s) if s.contains('\0') => Err(format!("{ptr}: U+0000 is not allowed")),
        Value::Array(_) | Value::Object(_) if depth > MAX_VALUE_DEPTH => {
            Err(format!("{ptr}: nests deeper than {MAX_VALUE_DEPTH} levels"))
        }
        Value::Array(a) => a.iter().enumerate().try_for_each(|(i, x)| scan(x, depth + 1, &format!("{ptr}/{i}"))),
        Value::Object(o) => o.iter().try_for_each(|(k, x)| {
            let p = format!("{ptr}/{}", esc(k));
            if k.contains('\0') {
                return Err(format!("{p}: U+0000 is not allowed in a key"));
            }
            scan(x, depth + 1, &p)
        }),
        _ => Ok(()),
    }
}

fn is_schema(v: &Value) -> bool {
    v.is_object() || v.is_boolean()
}

fn uniq_strings(v: &Value) -> bool {
    v.as_array().is_some_and(|a| {
        a.iter().all(Value::is_string) && a.iter().enumerate().all(|(i, x)| !a[..i].contains(x))
    })
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// Check one non-walked keyword's shape; `Err` is the rule text.
fn shape(k: &str, v: &Value) -> Result<(), &'static str> {
    let ok = match k {
        "type" => {
            let name = |x: &Value| matches!(x.as_str(), Some("array" | "boolean" | "integer" | "null" | "number" | "object" | "string"));
            name(v) || (v.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(name)) && uniq_strings(v))
        }
        "maxLength" | "minLength" | "maxItems" | "minItems" | "maxContains" | "minContains" | "maxProperties"
        | "minProperties" => v.is_number() && num(v).is_some_and(|n| n >= 0.0 && n.fract() == 0.0),
        "maximum" | "exclusiveMaximum" | "minimum" | "exclusiveMinimum" => v.is_number(),
        "multipleOf" => num(v).is_some_and(|n| n > 0.0),
        "$comment" | "pattern" | "format" | "title" | "description" | "contentEncoding" | "contentMediaType" => {
            v.is_string()
        }
        "uniqueItems" | "deprecated" | "readOnly" | "writeOnly" => v.is_boolean(),
        "enum" | "examples" => v.is_array(),
        "required" => uniq_strings(v),
        "dependentRequired" => v.as_object().is_some_and(|o| o.values().all(uniq_strings)),
        _ => true,
    };
    if ok { Ok(()) } else { Err("keyword value has the wrong shape") }
}

fn check_ref(r: &Value, root: &Value) -> Result<(), &'static str> {
    let s = r.as_str().ok_or("$ref must be a string")?;
    let frag = s.strip_prefix('#').filter(|f| f.is_empty() || f.starts_with('/')).ok_or("$ref must be \"#\" or start with \"#/\"")?;
    let dec = percent_encoding::percent_decode_str(frag).decode_utf8().map_err(|_| "$ref is not valid percent-encoded UTF-8")?;
    match root.pointer(&dec) {
        Some(t) if is_schema(t) => Ok(()),
        _ => Err("$ref does not resolve to a schema in this document"),
    }
}

fn walk(v: &Value, root: &Value, ptr: &str) -> Result<(), String> {
    let Value::Object(o) = v else {
        return if v.is_boolean() { Ok(()) } else { Err(format!("{ptr}: a schema must be an object or a boolean")) };
    };
    for (k, x) in o {
        let p = format!("{ptr}/{}", esc(k));
        let bad = |m: &str| Err(format!("{p}: {m}"));
        match k.as_str() {
            "$id" | "$anchor" | "$dynamicAnchor" | "$dynamicRef" | "$vocabulary" => return bad("keyword is not allowed in a self-contained schema"),
            "$schema" if !ptr.is_empty() => return bad("$schema is allowed only at the root"),
            "$schema" if x.as_str() != Some("https://json-schema.org/draft/2020-12/schema") => {
                return bad("$schema must be https://json-schema.org/draft/2020-12/schema")
            }
            "$ref" => check_ref(x, root).or_else(bad)?,
            _ => match kind(k) {
                Kind::Schema => walk(x, root, &p)?,
                Kind::Map => match x.as_object() {
                    Some(m) => m.iter().try_for_each(|(mk, mv)| walk(mv, root, &format!("{p}/{}", esc(mk))))?,
                    None => return bad("must be an object of schemas"),
                },
                Kind::Arr => match x.as_array() {
                    Some(a) if !a.is_empty() => a.iter().enumerate().try_for_each(|(i, e)| walk(e, root, &format!("{p}/{i}")))?,
                    _ => return bad("must be a non-empty array of schemas"),
                },
                Kind::Other => shape(k, x).or_else(bad)?,
            },
        }
    }
    Ok(())
}

/// Check `v` against the self-contained 2020-12 profile (ADR-0137 D2). `Err` names the JSON
/// Pointer of the offending node and the rule broken.
pub(crate) fn validate_schema(v: &Value) -> Result<(), String> {
    scan(v, 1, "")?;
    walk(v, v, "").map_err(|e| if e.starts_with(':') { format!("(root){e}") } else { e })
}

/// Rewrite every schema-position `$ref` `#P` to `#<prefix>P` (ADR-0137 D7). `prefix` is already
/// RFC 6901-escaped and URI-fragment-encoded and is inserted verbatim.
pub(crate) fn relocate_refs(v: &Value, prefix: &str) -> Value {
    let Value::Object(o) = v else { return v.clone() };
    Value::Object(
        o.iter()
            .map(|(k, x)| {
                let nx = match (k.as_str(), kind(k)) {
                    ("$ref", _) => match x.as_str().and_then(|s| s.strip_prefix('#')) {
                        Some(f) => Value::String(format!("#{prefix}{f}")),
                        None => x.clone(),
                    },
                    (_, Kind::Schema) => relocate_refs(x, prefix),
                    (_, Kind::Map) => match x {
                        Value::Object(m) => Value::Object(m.iter().map(|(mk, mv)| (mk.clone(), relocate_refs(mv, prefix))).collect()),
                        _ => x.clone(),
                    },
                    (_, Kind::Arr) => match x {
                        Value::Array(a) => Value::Array(a.iter().map(|e| relocate_refs(e, prefix)).collect()),
                        _ => x.clone(),
                    },
                    _ => x.clone(),
                };
                (k.clone(), nx)
            })
            .collect(),
    )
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
