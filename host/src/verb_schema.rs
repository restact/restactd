//! Verb-schema profile validator and `$ref` relocation (ADR-0137 D2/D7).

use crate::canonical_json::MAX_VALUE_DEPTH;
use serde_json::Value;
use std::collections::HashSet;

/// How a keyword's value is walked.
enum Kind {
    Schema,
    Map,
    Arr,
    Other,
}

// Keep in step with the bridge copy in `cli/src/mcp/tools.rs` (same schema-position table).
fn kind(k: &str) -> Kind {
    match k {
        "items"
        | "contains"
        | "additionalProperties"
        | "propertyNames"
        | "if"
        | "then"
        | "else"
        | "not"
        | "unevaluatedItems"
        | "unevaluatedProperties"
        | "contentSchema" => Kind::Schema,
        "$defs" | "properties" | "patternProperties" | "dependentSchemas" => Kind::Map,
        "prefixItems" | "allOf" | "anyOf" | "oneOf" => Kind::Arr,
        _ => Kind::Other,
    }
}

fn esc(k: &str) -> String {
    k.replace('~', "~0").replace('/', "~1")
}

/// A pointer for a message; the root is the empty pointer.
fn loc(ptr: &str) -> &str {
    if ptr.is_empty() {
        "(root)"
    } else {
        ptr
    }
}

/// Depth (whole value, data included) and U+0000 (strings and keys) checks.
fn scan(v: &Value, depth: usize, ptr: &str) -> Result<(), String> {
    match v {
        Value::String(s) if s.contains('\0') => Err(format!("{}: U+0000 is not allowed", loc(ptr))),
        Value::Array(_) | Value::Object(_) if depth > MAX_VALUE_DEPTH => {
            Err(format!("{}: nests deeper than {MAX_VALUE_DEPTH} levels", loc(ptr)))
        }
        Value::Array(a) => a.iter().enumerate().try_for_each(|(i, x)| scan(x, depth + 1, &format!("{ptr}/{i}"))),
        Value::Object(o) => o.iter().try_for_each(|(k, x)| {
            if k.contains('\0') {
                return Err(format!("{}: a member name contains U+0000, which is not allowed", loc(ptr)));
            }
            scan(x, depth + 1, &format!("{ptr}/{}", esc(k)))
        }),
        _ => Ok(()),
    }
}

fn is_schema(v: &Value) -> bool {
    v.is_object() || v.is_boolean()
}

fn uniq_strings(v: &Value) -> bool {
    v.as_array().is_some_and(|a| {
        let mut seen = HashSet::new();
        a.iter().all(|x| x.as_str().is_some_and(|s| seen.insert(s)))
    })
}

/// Check one non-walked keyword's shape; `Err` names the expected shape.
fn shape(k: &str, v: &Value) -> Result<(), &'static str> {
    let (ok, want) = match k {
        "type" => {
            let name = |x: &Value| {
                matches!(x.as_str(), Some("array" | "boolean" | "integer" | "null" | "number" | "object" | "string"))
            };
            (
                name(v) || (v.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(name)) && uniq_strings(v)),
                "must be a JSON Schema type name or a non-empty array of unique names",
            )
        }
        "maxLength" | "minLength" | "maxItems" | "minItems" | "maxContains" | "minContains" | "maxProperties"
        | "minProperties" => {
            (v.as_f64().is_some_and(|n| n >= 0.0 && n.fract() == 0.0), "must be a non-negative integer")
        }
        "maximum" | "exclusiveMaximum" | "minimum" | "exclusiveMinimum" => (v.is_number(), "must be a number"),
        "multipleOf" => (v.as_f64().is_some_and(|n| n > 0.0), "must be a number greater than 0"),
        "$comment" | "pattern" | "format" | "title" | "description" | "contentEncoding" | "contentMediaType" => {
            (v.is_string(), "must be a string")
        }
        "uniqueItems" | "deprecated" | "readOnly" | "writeOnly" => (v.is_boolean(), "must be a boolean"),
        "enum" | "examples" => (v.is_array(), "must be an array"),
        "required" => (uniq_strings(v), "must be an array of unique strings"),
        "dependentRequired" => (
            v.as_object().is_some_and(|o| o.values().all(uniq_strings)),
            "must be an object whose values are arrays of unique strings",
        ),
        _ => (true, ""),
    };
    if ok {
        Ok(())
    } else {
        Err(want)
    }
}

const NOT_SCHEMA: &str = "$ref must point at a schema (use $defs)";

/// Unescape one RFC 6901 token of an already percent-decoded pointer; `~` must be `~0` or `~1`.
fn unescape(t: &str) -> Option<String> {
    let mut out = String::with_capacity(t.len());
    let mut cs = t.chars();
    while let Some(c) = cs.next() {
        out.push(if c == '~' {
            match cs.next()? {
                '0' => '~',
                '1' => '/',
                _ => return None,
            }
        } else {
            c
        });
    }
    Some(out)
}

/// Resolve `$ref` token by token from the root: each step must land on a schema through a
/// schema keyword, a schema-map keyword + member, or a schema-array keyword + index (ADR-0137 D2).
fn check_ref(r: &Value, root: &Value) -> Result<(), &'static str> {
    // Follow the chain of `$ref` edges: revisiting one never applies another keyword to a
    // different instance location (a draft MAY, ADR-0137 D2). Cycles through applicators are fine.
    let mut seen = vec![r];
    let mut cur = resolve_ref(r, root)?;
    while let Some(next) = ref_of(cur) {
        if seen.contains(&next) {
            return Err("$ref cycle never reaches a schema");
        }
        seen.push(next);
        cur = resolve_ref(next, root)?;
    }
    Ok(())
}

/// The `$ref` of a schema, whatever its siblings: a cycle made only of `$ref` edges never moves
/// into the instance (JSON Schema Core 9.4.1).
fn ref_of(v: &Value) -> Option<&Value> {
    v.as_object()?.get("$ref")
}

fn resolve_ref<'a>(r: &Value, root: &'a Value) -> Result<&'a Value, &'static str> {
    let s = r.as_str().ok_or("$ref must be a string")?;
    let frag = s
        .strip_prefix('#')
        .filter(|f| f.is_empty() || f.starts_with('/'))
        .ok_or("$ref must be \"#\" or start with \"#/\"")?;
    // Only what RFC 3986's `fragment` rule allows may appear raw, so every consumer reads the same bytes.
    if !frag.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?%".contains(&c)) {
        return Err("$ref has a character the URI fragment rule does not allow; percent-encode it");
    }
    let b = frag.as_bytes();
    if b.iter()
        .enumerate()
        .any(|(i, &c)| c == b'%' && !b.get(i + 1..i + 3).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)))
    {
        return Err("$ref has a malformed percent-escape");
    }
    if b.windows(3).any(|w| w[0] == b'%' && w[1] == b'2' && (w[2] == b'F' || w[2] == b'f')) {
        return Err("$ref may not contain %2F; write ~1 for a / inside a name");
    }
    let dec = percent_encoding::percent_decode_str(frag)
        .decode_utf8()
        .map_err(|_| "$ref is not valid percent-encoded UTF-8")?;
    let mut toks = Vec::new();
    for t in dec.split('/').skip(1) {
        toks.push(unescape(t).ok_or("$ref has a malformed ~ escape")?);
    }
    let mut it = toks.iter();
    let mut cur = root;
    while let Some(t) = it.next() {
        let x = cur.as_object().and_then(|o| o.get(t)).ok_or(NOT_SCHEMA)?;
        cur = match kind(t) {
            Kind::Schema => x,
            Kind::Map => it.next().and_then(|m| x.as_object()?.get(m)).ok_or(NOT_SCHEMA)?,
            Kind::Arr => it
                .next()
                .filter(|i| i.bytes().all(|c| c.is_ascii_digit()) && (*i == "0" || !i.starts_with('0')))
                .and_then(|i| x.as_array()?.get(i.parse::<usize>().ok()?))
                .ok_or(NOT_SCHEMA)?,
            Kind::Other => return Err(NOT_SCHEMA),
        };
        if !is_schema(cur) {
            return Err(NOT_SCHEMA);
        }
    }
    Ok(cur)
}

/// The identifier rule: no object inside the value of a non-schema, non-data keyword, at any depth,
/// has a member named `$id`, `$anchor` or `$dynamicAnchor` (names and keywords are not told apart there).
fn identifiers(v: &Value, ptr: &str) -> Result<(), String> {
    match v {
        Value::Object(o) => o.iter().try_for_each(|(k, x)| {
            let p = format!("{ptr}/{}", esc(k));
            if matches!(k.as_str(), "$id" | "$anchor" | "$dynamicAnchor") {
                return Err(format!(
                    "{p}: an identifier is not allowed in a self-contained schema, inside an extension value too"
                ));
            }
            identifiers(x, &p)
        }),
        Value::Array(a) => a.iter().enumerate().try_for_each(|(i, x)| identifiers(x, &format!("{ptr}/{i}"))),
        _ => Ok(()),
    }
}

fn walk(v: &Value, root: &Value, ptr: &str) -> Result<(), String> {
    let Value::Object(o) = v else {
        return if v.is_boolean() {
            Ok(())
        } else {
            Err(format!("{}: a schema must be an object or a boolean", loc(ptr)))
        };
    };
    for (k, x) in o {
        let p = format!("{ptr}/{}", esc(k));
        let bad = |m: &str| Err(format!("{p}: {m}"));
        match k.as_str() {
            "$id" | "$anchor" | "$dynamicAnchor" | "$dynamicRef" | "$vocabulary" => {
                return bad("keyword is not allowed in a self-contained schema")
            }
            // Keywords of earlier drafts that a validator may read as a schema or an identifier (restact#265).
            "definitions" => return bad("keyword is from an earlier draft; write $defs"),
            "dependencies" => {
                return bad("keyword is from an earlier draft; write dependentSchemas or dependentRequired")
            }
            "additionalItems" => return bad("keyword is from an earlier draft; write items after prefixItems"),
            "id" | "$recursiveAnchor" => {
                return bad("keyword is an earlier draft's identifier and is not allowed in a self-contained schema")
            }
            "$recursiveRef" => {
                return bad(
                    "keyword is an earlier draft's dynamic reference and is not allowed in a self-contained schema",
                )
            }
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
                    Some(a) if !a.is_empty() => {
                        a.iter().enumerate().try_for_each(|(i, e)| walk(e, root, &format!("{p}/{i}")))?
                    }
                    _ => return bad("must be a non-empty array of schemas"),
                },
                Kind::Other => {
                    shape(k, x).or_else(bad)?;
                    if k == "dependentRequired" {
                        // Its member names are property names, like those under `properties`; only the values are scanned.
                        if let Value::Object(m) = x {
                            m.iter().try_for_each(|(mk, mv)| identifiers(mv, &format!("{p}/{}", esc(mk))))?;
                        }
                    } else if !matches!(k.as_str(), "const" | "default" | "enum" | "examples") {
                        identifiers(x, &p)?;
                    }
                }
            },
        }
    }
    Ok(())
}

/// Check `v` against the self-contained 2020-12 profile (ADR-0137 D2). `Err` names the JSON
/// Pointer of the offending node and the rule broken. Callers bound the input first (the host
/// uses `MAX_VERB_SCHEMA_BYTES`): pointer building is quadratic in nesting.
pub(crate) fn validate_schema(v: &Value) -> Result<(), String> {
    scan(v, 1, "")?;
    walk(v, v, "")
}

/// Rewrite every schema-position `$ref` `#P` to `#<prefix>P` (ADR-0137 D7). `prefix` is already
/// RFC 6901-escaped and URI-fragment-encoded and is inserted verbatim. `v` must have passed
/// [`validate_schema`].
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
                        Value::Object(m) => {
                            Value::Object(m.iter().map(|(mk, mv)| (mk.clone(), relocate_refs(mv, prefix))).collect())
                        }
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
    fn accepts_valid_schemas_and_boundary_depths() {
        for (label, schema) in [
            ("bool true", json!(true)),
            ("bool false", json!(false)),
            ("empty object", json!({})),
            (
                "realistic object schema",
                json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {"name": {"type": "string", "minLength": 1}, "tags": {"type": "array", "items": {"type": "string"}}},
                    "required": ["name"],
                    "additionalProperties": false
                }),
            ),
            ("defs ref", json!({"$defs": {"Item": {"type": "string"}}, "items": {"$ref": "#/$defs/Item"}})),
            ("recursive root ref", json!({"properties": {"child": {"$ref": "#"}}})),
            (
                "escaped and percent-encoded ref targets",
                json!({"$defs": {"a/b": {}, "a b": {}},
                       "properties": {"x": {"$ref": "#/$defs/a~1b"}, "y": {"$ref": "#/$defs/a%20b"}}}),
            ),
            ("integral float", json!({"minLength": 1.0})),
            ("type array", json!({"type": ["string", "null"]})),
            (
                "unknown keywords",
                json!({"example": {"$ref": "https://x"}, "x-foo": [1, {"$ref": "z"}], "discriminator": {"propertyName": "k"}}),
            ),
            (
                "data keywords holding ref-shaped values",
                json!({"enum": [{"$ref": "https://x"}], "const": {"$ref": "https://x"}, "default": {"$id": "q"}}),
            ),
            ("depth exactly 64", nest(64)),
            (
                "data keywords keep identifier spellings",
                json!({"default": {"$id": "urn:x"}, "const": {"$anchor": "a"}, "enum": [{"$dynamicAnchor": "d"}], "examples": [{"$id": "urn:y"}]}),
            ),
            (
                "member names keep identifier spellings",
                json!({"properties": {"$id": {"type": "string"}, "$anchor": {"type": "string"}}}),
            ),
            (
                "data keyword + extension with $ref/$schema",
                json!({"default": {"$id": "urn:x"}, "x-k": {"$ref": "https://example.com/y", "$schema": "q"}}),
            ),
            (
                "contentSchema ref",
                json!({"contentSchema": {"type": "string"}, "properties": {"a": {"$ref": "#/contentSchema"}}}),
            ),
            (
                "percent decode before pointer unescape (%7E1 -> ~1 -> /)",
                json!({"$defs": {"a/b": {}}, "items": {"$ref": "#/$defs/a%7E1b"}}),
            ),
            ("fragment grammar allowed chars", {
                let name = "a-._~!$&'()*+,;=:@?";
                // The member name keeps ~ as itself, so the pointer escapes it.
                let escaped = "a-._~0!$&'()*+,;=:@?";
                json!({"$defs": {(name): {}}, "items": {"$ref": format!("#/$defs/{escaped}")}})
            }),
            (
                "percent-encoded space and utf-8 in fragment",
                json!({"$defs": {"a b": {}, "\u{e9}": {}}, "properties": {"x": {"$ref": "#/$defs/a%20b"}, "y": {"$ref": "#/$defs/%C3%A9"}}}),
            ),
            (
                "older keywords as member names",
                json!({"properties": {"definitions": {"type": "object"}, "id": {"type": "string"}, "dependencies": {}}, "required": ["id"]}),
            ),
            (
                "older keywords in data keywords",
                json!({"default": {"id": "x", "definitions": 1, "$recursiveRef": "#"}, "enum": [{"additionalItems": 1}]}),
            ),
            ("older keyword id inside extension value", json!({"x-codegen": {"id": "User"}})),
        ] {
            if let Err(e) = validate_schema(&schema) {
                panic!("case {label:?}: expected accept, got Err({e}) for {schema}");
            }
        }
    }

    // ---- refused ----

    #[test]
    fn refuses_invalid_roots_and_schema_shapes() {
        for root in [json!(5), json!("s"), json!(null), json!([])] {
            refused_any(root);
        }
        for (label, v, ptr) in [
            ("non-schema in schema position", json!({"properties": {"a": 5}}), "/properties/a"),
            ("bad type typo", json!({"properties": {"a": {"type": "strnig"}}}), "/properties/a/type"),
            ("empty type array", json!({"type": []}), "/type"),
            ("duplicate type array", json!({"type": ["string", "string"]}), "/type"),
            ("non-string type element", json!({"type": ["string", 5]}), "/type"),
            ("required string", json!({"required": "a"}), "/required"),
            ("required duplicate", json!({"required": ["a", "a"]}), "/required"),
            ("dependentRequired string", json!({"dependentRequired": {"a": "b"}}), "/dependentRequired"),
            ("dependentRequired duplicate", json!({"dependentRequired": {"a": ["b", "b"]}}), "/dependentRequired"),
            ("empty allOf", json!({"allOf": []}), "/allOf"),
            ("properties array", json!({"properties": []}), "/properties"),
            ("properties scalar", json!({"properties": 5}), "/properties"),
            ("items scalar", json!({"items": 5}), "/items"),
            ("negative minLength", json!({"minLength": -1}), "/minLength"),
            ("fractional minLength", json!({"minLength": 1.5}), "/minLength"),
            ("zero multipleOf", json!({"multipleOf": 0}), "/multipleOf"),
            ("string maximum", json!({"maximum": "1"}), "/maximum"),
            ("string uniqueItems", json!({"uniqueItems": "yes"}), "/uniqueItems"),
            (
                "deep nested bad shape",
                json!({"$defs": {"X": {"properties": {"y": {"items": 5}}}}}),
                "/$defs/X/properties/y/items",
            ),
        ] {
            match validate_schema(&v) {
                Ok(()) => panic!("case {label:?}: expected refusal at {ptr:?}, got Ok"),
                Err(e) => assert!(e.contains(ptr), "case {label:?}: message {e:?} must name {ptr:?}"),
            }
        }
        refused_any(json!({"items": 5, "not": {"$ref": "#/items"}}));
        match validate_schema(&json!({"type": "strnig"})) {
            Err(e) => assert!(e.contains("type name"), "{e}"),
            Ok(()) => panic!("accepted"),
        }
    }

    /// `older_keyword_spellings_are_data_as_member_names_and_in_data_keywords`: A draft-04 reader that records ids inside an extension value is the residual the draft names.
    #[test]
    fn refuses_banned_dollar_and_older_draft_keywords() {
        refused(json!({"$schema": "http://json-schema.org/draft-07/schema#"}), "/$schema");
        refused(
            json!({"properties": {"a": {"$schema": "https://json-schema.org/draft/2020-12/schema"}}}),
            "/properties/a/$schema",
        );
        refused(json!({"contentSchema": {"$id": "urn:x"}}), "/contentSchema/$id");
        for k in ["$id", "$anchor", "$dynamicAnchor", "$dynamicRef", "$vocabulary"] {
            refused(json!({"properties": {"a": {k: "x"}}}), &format!("/properties/a/{k}"));
        }
        for (v, at) in [
            (json!({"x-k": {"$id": "urn:x"}}), "/x-k"),
            (json!({"x-k": [{"a": {"$anchor": "a"}}]}), "/x-k"),
            (json!({"title": "t", "x-k": {"b": {"$dynamicAnchor": "d"}}}), "/x-k"),
            (json!({"properties": {"p": {"x-k": {"$id": "urn:x"}}}}), "/properties/p/x-k"),
            (json!({"discriminator": {"mapping": [[{"$anchor": "a"}]]}}), "/discriminator"),
        ] {
            refused(v, at);
        }
        // Inside an extension value names and keywords are not told apart, so a property named
        // like an identifier is refused too.
        refused_any(json!({"x-foo": {"properties": {"$id": {}}}}));

        for (k, v) in [
            ("definitions", json!({"X": {}})),
            ("dependencies", json!({"a": ["b"]})),
            ("additionalItems", json!({})),
            ("id", json!("urn:x")),
            ("$recursiveAnchor", json!(true)),
            ("$recursiveRef", json!("#")),
        ] {
            refused(json!({ k: v.clone() }), &format!("/{k}"));
            refused(json!({"properties": {"a": { k: v }}}), &format!("/properties/a/{k}"));
        }
        let e = validate_schema(&json!({"definitions": {"X": {}}})).unwrap_err();
        assert!(e.contains("$defs"), "{e}");
        let e = validate_schema(&json!({"dependencies": {"a": ["b"]}})).unwrap_err();
        assert!(e.contains("dependentSchemas") && e.contains("dependentRequired"), "{e}");
        refused_any(json!({"definitions": {"X": {}}, "items": {"$ref": "#/definitions/X"}}));
    }

    #[test]
    fn refuses_invalid_refs_and_fragment_grammar() {
        for (label, v, ptr) in [
            ("remote ref", json!({"items": {"$ref": "https://example.com/s.json"}}), "/items/$ref"),
            ("relative ref", json!({"items": {"$ref": "other.json#/x"}}), "/items/$ref"),
            ("anchor ref", json!({"items": {"$ref": "#foo"}}), "/items/$ref"),
            ("dangling ref", json!({"items": {"$ref": "#/$defs/missing"}}), "/items/$ref"),
            (
                "ref to non-schema",
                json!({"properties": {"a": {"description": "d"}, "b": {"$ref": "#/properties/a/description"}}}),
                "/properties/b/$ref",
            ),
            ("invalid percent utf8", json!({"items": {"$ref": "#/%FF"}}), "/items/$ref"),
            ("non-string ref", json!({"items": {"$ref": 5}}), "/items/$ref"),
        ] {
            match validate_schema(&v) {
                Ok(()) => panic!("case {label:?}: expected refusal at {ptr:?}, got Ok"),
                Err(e) => assert!(e.contains(ptr), "case {label:?}: message {e:?} must name {ptr:?}"),
            }
        }
        for r in [
            "#/x-foo",
            "#/enum/0",
            "#/default",
            "#/properties",
            "#/examples/0",
            "#/allOf/00",
            "#/allOf/+0",
            "#/allOf/0/x",
        ] {
            refused(
                json!({"x-foo": {}, "enum": [{}], "default": {}, "examples": [{}],
                           "allOf": [{}], "properties": {}, "items": {"$ref": r}}),
                "/items/$ref",
            );
        }
        for r in ["#/allOf/0", "#/prefixItems/0", "#/dependentSchemas/a", "#/$defs/T", "#/properties/a/items", "#/not"]
        {
            ok(json!({"allOf": [{}], "prefixItems": [{}], "dependentSchemas": {"a": {}}, "$defs": {"T": true},
                      "properties": {"a": {"items": {}}}, "not": {}, "contains": {"$ref": r}}));
        }
        for r in ["#/$defs/a~2", "#/$defs/a%", "#/$defs/a%zz", "#/$defs/a%2z"] {
            let k = &r[8..];
            refused(json!({"$defs": {(k): {}}, "items": {"$ref": r}}), "/items/$ref");
        }
        for (name, r) in [
            ("a b", "#/$defs/a b"),
            ("a\"b", "#/$defs/a\"b"),
            ("a#b", "#/$defs/a#b"),
            ("a{b", "#/$defs/a{b"),
            ("a}b", "#/$defs/a}b"),
            ("a^b", "#/$defs/a^b"),
            ("a|b", "#/$defs/a|b"),
            ("a<b", "#/$defs/a<b"),
            ("a\\b", "#/$defs/a\\b"),
            ("a\u{e9}b", "#/$defs/a\u{e9}b"),
            ("a\tb", "#/$defs/a\tb"),
        ] {
            refused(json!({"$defs": {(name): {}}, "items": {"$ref": r}}), "/items/$ref");
        }
        for r in ["#%2F%24defs%2Fa", "#/$defs/a%2Fnot", "#/$defs/a%2fnot", "#%2f%24defs%2fa", "#/%2F"] {
            refused(json!({"$defs": {"a": {"not": {}}, "a/not": {}}, "items": {"$ref": r}}), "/items/$ref");
        }
        // The same member is named with ~1.
        ok(json!({"$defs": {"a/not": {}}, "items": {"$ref": "#/$defs/a~1not"}}));
    }

    fn arr_nest(k: usize) -> Value {
        (1..k).fold(json!([]), |v, _| json!([v]))
    }

    #[test]
    fn refuses_excessive_depth_and_nul_characters() {
        refused(nest(65), &"/not".repeat(64));
        for kw in ["default", "x-foo"] {
            ok(json!({ kw: arr_nest(63) }));
            refused(json!({ kw: arr_nest(64) }), &format!("/{kw}{}", "/0".repeat(63)));
        }
        refused(json!({"properties": {"a\u{0}b": {}}}), "/properties");
        refused(json!({"properties": {"a": {"description": "x\u{0}y"}}}), "/properties/a/description");
        refused(json!({"enum": ["ok", {"k": "v\u{0}"}]}), "/enum/1/k");
        let e = validate_schema(&json!({"properties": {"a\u{0}b": {}}})).unwrap_err();
        assert!(!e.contains('\0') && !e.contains("a\u{0}b"), "{e:?}");
        assert!(validate_schema(&json!({"x-foo": "a\u{0}"})).unwrap_err().contains("/x-foo"));
        assert!(validate_schema(&json!(5)).unwrap_err().contains("(root)"));
        assert!(validate_schema(&json!({"a\u{0}": 1})).unwrap_err().contains("(root)"));
    }

    // ---- cycles & relocation ----

    // ---- relocation ----
    #[test]
    fn ref_cycles_that_never_reach_a_schema_are_refused() {
        refused_any(json!({"$ref": "#"}));
        refused_any(
            json!({"$defs": {"A": {"$ref": "#/$defs/B"}, "B": {"$ref": "#/$defs/A"}}, "properties": {"x": {"$ref": "#/$defs/A"}}}),
        );
        refused_any(json!({"$defs": {"A": {"title": "t", "$ref": "#/$defs/A"}}, "$ref": "#/$defs/A"}));
        for bypass in [
            json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "$ref": "#"}),
            json!({"$ref": "#/$defs/A", "$defs": {"A": {"$ref": "#"}}}),
            json!({"x-note": 1, "$ref": "#"}),
            json!({"format": "email", "$ref": "#"}),
            json!({"type": "object", "$ref": "#"}),
        ] {
            refused_any(bypass);
        }
        ok(json!({"allOf": [{"$ref": "#"}]}));
        ok(json!({"properties": {"next": {"$ref": "#"}}}));
        ok(json!({"$defs": {"A": {"type": "string"}, "B": {"$ref": "#/$defs/A"}}, "$ref": "#/$defs/B"}));
    }

    #[test]
    fn relocates_refs_across_schema_positions_and_preserves_non_schema() {
        let p = "/paths/~1v1~1a~1%7Bid%7D:v/post/requestBody";
        let data_and_ext = json!({"enum": [{"$ref": "#/x"}], "const": {"$ref": "#/x"}, "default": {"$ref": "#/x"},
                                  "examples": [{"$ref": "#/x"}], "x-foo": {"$ref": "#/x"}});
        for (label, input, prefix, expected) in [
            (
                "under prefix",
                json!({"$ref": "#/$defs/A", "$defs": {"A": {"$ref": "#"}}}),
                "/properties/input",
                json!({"$ref": "#/properties/input/$defs/A", "$defs": {"A": {"$ref": "#/properties/input"}}}),
            ),
            (
                "nested schema positions",
                json!({"properties": {"a": {"$ref": "#/$defs/A"}}, "items": {"$ref": "#"}, "allOf": [{"$ref": "#/$defs/A"}], "$defs": {"A": {}}}),
                "/p",
                json!({"properties": {"a": {"$ref": "#/p/$defs/A"}}, "items": {"$ref": "#/p"}, "allOf": [{"$ref": "#/p/$defs/A"}], "$defs": {"A": {}}}),
            ),
            ("data and unknown keywords unchanged", data_and_ext.clone(), "/p", data_and_ext),
            ("bool true unchanged", json!(true), "/p", json!(true)),
            ("bool false unchanged", json!(false), "/p", json!(false)),
            (
                "encoded prefix verbatim",
                json!({"$ref": "#/$defs/A", "$defs": {"A": {}}}),
                p,
                json!({"$ref": format!("#{p}/$defs/A"), "$defs": {"A": {}}}),
            ),
        ] {
            assert_eq!(relocate_refs(&input, prefix), expected, "case: {label}");
        }
    }

    /// `decodes_percent_escapes_before_unescaping_the_pointer`: %7E1 is the escape ~1, which names the member "a/b"; unescaping first would look for "a~1b".
    #[test]
    fn every_walked_keyword_checks_shape_and_relocates() {
        let schema_kws = [
            "items",
            "contains",
            "additionalProperties",
            "propertyNames",
            "if",
            "then",
            "else",
            "not",
            "unevaluatedItems",
            "unevaluatedProperties",
            "contentSchema",
        ];
        let map_kws = ["$defs", "properties", "patternProperties", "dependentSchemas"];
        let arr_kws = ["prefixItems", "allOf", "anyOf", "oneOf"];
        for k in schema_kws {
            refused(json!({ k: 5 }), &format!("/{k}"));
            assert_eq!(relocate_refs(&json!({ k: {"$ref": "#/x"} }), "/p"), json!({ k: {"$ref": "#/p/x"} }));
        }
        for k in map_kws {
            refused(json!({ k: {"a": 5} }), &format!("/{k}/a"));
            refused(json!({ k: [5] }), &format!("/{k}"));
            assert_eq!(relocate_refs(&json!({ k: {"a": {"$ref": "#"}} }), "/p"), json!({ k: {"a": {"$ref": "#/p"}} }));
        }
        for k in arr_kws {
            refused(json!({ k: [5] }), &format!("/{k}/0"));
            refused(json!({ k: 5 }), &format!("/{k}"));
            assert_eq!(relocate_refs(&json!({ k: [{"$ref": "#"}] }), "/p"), json!({ k: [{"$ref": "#/p"}] }));
        }
    }

    // ---- dependentRequired member names are property names (restact#284) ----

    #[test]
    fn accepts_an_identifier_spelling_as_a_dependent_required_member_name() {
        ok(
            json!({"type": "object", "properties": {"$id": {"type": "string"}, "a": {}}, "dependentRequired": {"$id": ["a"]}}),
        );
        ok(json!({"dependentRequired": {"$anchor": ["a"], "$dynamicAnchor": ["b"], "plain": ["$id"], "c": []}}));
    }

    #[test]
    fn accepts_an_identifier_spelling_as_a_dependent_required_member_name_below_the_root() {
        ok(json!({"$defs": {"X": {"properties": {"$id": {}, "a": {}}, "dependentRequired": {"$id": ["a"]}}}}));
        ok(json!({"properties": {"x": {"dependentRequired": {"$anchor": ["a"]}}}}));
    }

    #[test]
    fn dependent_required_values_stay_strings_so_an_identifier_object_in_one_is_refused() {
        refused(json!({"dependentRequired": {"a": [{"$id": "urn:x"}]}}), "/dependentRequired");
        refused(json!({"dependentRequired": {"$id": {"$id": "urn:x"}}}), "/dependentRequired");
        refused(json!({"dependentRequired": {"$id": "a"}}), "/dependentRequired");
        refused(json!({"dependentRequired": {"$id": [1]}}), "/dependentRequired");
        refused(json!({"dependentRequired": ["$id"]}), "/dependentRequired");
    }

    #[test]
    fn dependent_required_is_a_keyword_only_where_a_schema_keyword_sits() {
        // Inside an extension value names and keywords are not told apart, so its members are scanned.
        refused(json!({"x-meta": {"dependentRequired": {"$id": ["a"]}}}), "/x-meta/dependentRequired/$id");
        refused(json!({"x-meta": [{"dependentRequired": {"$anchor": ["a"]}}]}), "/x-meta/0/dependentRequired/$anchor");
        // A property named dependentRequired holds a schema, so an identifier keyword in it is refused.
        refused(json!({"properties": {"dependentRequired": {"$id": "x"}}}), "/properties/dependentRequired/$id");
        ok(json!({"properties": {"dependentRequired": {"properties": {"$id": {}}}}}));
        ok(json!({"const": {"dependentRequired": {"$id": 1}}}));
    }
}
