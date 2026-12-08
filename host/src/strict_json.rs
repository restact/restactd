//! Strict parsing of JSON request bodies: a body that repeats a member name in any
//! object, at any depth, is refused. `serde_json` keeps the last of a repeated name, so
//! two readers of one body (a validator and a store, or the host and a later consumer)
//! could otherwise disagree about what the body says. The rule follows I-JSON (RFC 7493
//! section 2.3).
//!
//! [`from_slice`] refuses a string or member name holding U+0000 too (#863: PostgreSQL cannot store it).
//! [`from_slice_allow_nul`] admits it, for output the host does not store.
//!
//! Every parser here also refuses the member name serde_json reserves for raw values (ADR-0136, amendment 2026-12-08).
//!
//! Use [`from_slice`] at every site that parses a request body the host acts on. Verb input
//! is handed to the guest unparsed; a `json` property value a guest hands back does come through here.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use crate::canonical_json::RAW_VALUE_KEY;

const DUPLICATE: &str = "duplicate member name";
const NUL: &str = "U+0000 is not allowed in a string or member name";
const RESERVED: &str = "reserved member name";

struct Strict<const REFUSE_NUL: bool>(Value);

struct StrictVisitor<const REFUSE_NUL: bool>;

impl<'de, const REFUSE_NUL: bool> Visitor<'de> for StrictVisitor<REFUSE_NUL> {
    type Value = Strict<REFUSE_NUL>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Strict<REFUSE_NUL>, E> {
        Ok(Strict(Value::Bool(v)))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Strict<REFUSE_NUL>, E> {
        Ok(Strict(Value::Number(v.into())))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Strict<REFUSE_NUL>, E> {
        Ok(Strict(Value::Number(v.into())))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Strict<REFUSE_NUL>, E> {
        Ok(Strict(Number::from_f64(v).map_or(Value::Null, Value::Number)))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Strict<REFUSE_NUL>, E> {
        if REFUSE_NUL && v.contains('\0') {
            return Err(E::custom(NUL));
        }
        Ok(Strict(Value::String(v.to_owned())))
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<Strict<REFUSE_NUL>, E> {
        if REFUSE_NUL && v.contains('\0') {
            return Err(E::custom(NUL));
        }
        Ok(Strict(Value::String(v)))
    }
    fn visit_unit<E>(self) -> Result<Strict<REFUSE_NUL>, E> {
        Ok(Strict(Value::Null))
    }
    fn visit_none<E>(self) -> Result<Strict<REFUSE_NUL>, E> {
        Ok(Strict(Value::Null))
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Strict<REFUSE_NUL>, D::Error> {
        Strict::<REFUSE_NUL>::deserialize(d)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Strict<REFUSE_NUL>, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
        while let Some(Strict::<REFUSE_NUL>(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Strict(Value::Array(out)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Strict<REFUSE_NUL>, A::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            if REFUSE_NUL && k.contains('\0') {
                return Err(de::Error::custom(NUL));
            }
            if k == RAW_VALUE_KEY {
                return Err(reserved());
            }
            if out.contains_key(&k) {
                return Err(duplicate(&k));
            }
            let Strict::<REFUSE_NUL>(v) = map.next_value()?;
            out.insert(k, v);
        }
        Ok(Strict(Value::Object(out)))
    }
}

impl<'de, const REFUSE_NUL: bool> Deserialize<'de> for Strict<REFUSE_NUL> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Strict<REFUSE_NUL>, D::Error> {
        d.deserialize_any(StrictVisitor::<REFUSE_NUL>)
    }
}

/// Parse a request body to a `Value`, refusing a repeated member name at any depth.
pub(crate) fn from_slice(body: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice::<Strict<true>>(body).map(|s| s.0)
}

/// Like [`from_slice`] but admits U+0000: the NUL refusal protects storage, and a verb's output is not stored.
pub(crate) fn from_slice_allow_nul(body: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice::<Strict<false>>(body).map(|s| s.0)
}

/// Validates a body without building a value: a unit-valued visitor that keeps only the
/// member names of the object it is inside. It refuses [`RAW_VALUE_KEY`], and a repeated name unless `NAME_ONLY`.
struct Check<const NAME_ONLY: bool>;

struct CheckVisitor<const NAME_ONLY: bool>;

struct KeyVisitor;

impl<'de> Visitor<'de> for KeyVisitor {
    type Value = Cow<'de, str>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a member name")
    }
    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(Cow::Borrowed(v))
    }
    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Cow::Owned(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(Cow::Owned(v))
    }
}

struct Key<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_str(KeyVisitor).map(Key)
    }
}

impl<'de, const NAME_ONLY: bool> Visitor<'de> for CheckVisitor<NAME_ONLY> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any valid JSON value")
    }
    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element::<Check<NAME_ONLY>>()?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen: HashSet<Cow<'de, str>> = HashSet::new();
        while let Some(Key(k)) = map.next_key::<Key>()? {
            if k == RAW_VALUE_KEY {
                return Err(reserved());
            }
            if !NAME_ONLY {
                if seen.contains(&k) {
                    return Err(duplicate(&k));
                }
                seen.insert(k);
            }
            map.next_value::<Check<NAME_ONLY>>()?;
        }
        Ok(())
    }
}

impl<'de, const NAME_ONLY: bool> Deserialize<'de> for Check<NAME_ONLY> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Check<NAME_ONLY>, D::Error> {
        d.deserialize_any(CheckVisitor::<NAME_ONLY>).map(|()| Check)
    }
}

fn reserved<E: de::Error>() -> E {
    de::Error::custom(format!("{RESERVED} \"{RAW_VALUE_KEY}\""))
}

fn duplicate<E: de::Error>(k: &str) -> E {
    let shown: String = k.chars().flat_map(char::escape_default).take(64).collect();
    de::Error::custom(format!("{DUPLICATE} \"{shown}\""))
}

/// The refusal for a body that repeats a member name: `Some(400 invalid-input)` naming the
/// member, `None` for any other body (malformed JSON is left to the site's own parse so its
/// answer is unchanged). Builds no value. Call it after authentication and before any
/// authority or lookup decision.
pub(crate) fn repeat_refusal(body: &[u8], instance: &str) -> Option<axum::response::Response> {
    let detail = repeat_detail(body)?;
    Some(crate::http_util::problem(axum::http::StatusCode::BAD_REQUEST, "invalid-input", format!("invalid JSON: {detail}"), instance))
}

/// The U+0000 refusal (400) when `body` holds U+0000 in a string or member name; any other parse
/// error is left to the site's own parse. Lets a handler refuse before an existence check.
pub(crate) fn nul_refusal(body: &[u8], instance: &str) -> Option<axum::response::Response> {
    let e = from_slice(body).err().filter(|e| e.to_string().starts_with(NUL))?;
    Some(crate::http_util::problem(axum::http::StatusCode::BAD_REQUEST, "invalid-input", format!("invalid JSON: {e}"), instance))
}

/// The refusal message when `body` holds the reserved member name [`RAW_VALUE_KEY`], whatever else is in it,
/// so a reader of already-stored JSON can name that one defect without judging the rest.
pub(crate) fn reserved_name_detail(body: &[u8]) -> Option<String> {
    let msg = serde_json::from_slice::<Check<true>>(body).err()?.to_string();
    msg.starts_with(RESERVED).then_some(msg)
}

/// The refusal message (`duplicate member name "x"`, or the reserved member name) when `body` repeats a member
/// name or holds [`RAW_VALUE_KEY`]; the latter would be re-read as raw JSON by anything that builds a `Value`.
pub(crate) fn repeat_detail(body: &[u8]) -> Option<String> {
    let msg = serde_json::from_slice::<Check<false>>(body).err()?.to_string();
    (msg.contains(DUPLICATE) || msg.starts_with(RESERVED)).then_some(msg)
}

/// Parse a request body into `T`, refusing a repeated member name at any depth.
pub(crate) fn typed_from_slice<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_value(from_slice(body)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn nul_is_refused_by_from_slice_and_admitted_by_allow_nul() {
        assert!(super::from_slice(br#""\u0000""#).is_err());
        assert_eq!(super::from_slice_allow_nul(br#""\u0000""#).unwrap(), serde_json::json!("\u{0}"));
    }

    use super::*;

    #[test]
    fn repeats_are_refused_at_any_depth_and_distinct_names_pass() {
        assert!(from_slice(br#"{"a":1,"a":2}"#).is_err());
        assert!(from_slice(br#"{"a":{"b":[{"c":1,"c":2}]}}"#).is_err());
        let e = from_slice(br#"{"x":1,"x":2}"#).unwrap_err().to_string();
        assert!(e.contains("duplicate") && e.contains("\"x\""), "{e}");
        let v = from_slice(br#"{"a":{"a":[1,2.5,null,true,"s"]},"b":-3}"#).unwrap();
        assert_eq!(v, serde_json::json!({"a":{"a":[1,2.5,null,true,"s"]},"b":-3}));
        assert!(from_slice(b"[1,2").is_err());
    }

    fn refused(body: &[u8]) -> bool {
        repeat_refusal(body, "x").is_some()
    }

    #[test]
    fn the_validator_flags_repeats_only() {
        assert!(refused(br#"{"a":1,"a":2}"#));
        assert!(refused(br#"[{"a":1},{"b":[{"c":1,"c":2}]}]"#));
        assert!(refused(b"{\"a\":1,\"\\u0061\":2}"), "an escaped spelling is the same name");
        assert!(!refused(br#"{"a":{"a":1},"b":[{"a":1},{"a":2}]}"#));
        assert!(!refused(b"[1,2"), "malformed JSON is the site's own answer");
        assert!(!refused(b""));
    }

    #[test]
    fn the_validator_flags_the_raw_value_key_and_the_name_scan_ignores_repeats() {
        let e = repeat_detail(br#"{"p":{"$serde_json::private::RawValue":"{\"a\":1,\"a\":2}"}}"#).expect("the name is flagged by the validator");
        assert!(e.contains("$serde_json::private::RawValue"), "{e}");
        assert!(repeat_detail(br#"{"p":{"$serde_json::private::RawValue2":"x"}}"#).is_none());
        // A repeated member before the name must not hide it from a reader of stored JSON.
        let masked = br#"{"a":1,"a":2,"p":{"$serde_json::private::RawValue":"{\"b\":1}"}}"#;
        assert!(reserved_name_detail(masked).is_some(), "a repeat before the name must not mask it");
        assert!(reserved_name_detail(br#"{"a":1,"a":2}"#).is_none(), "a repeat alone is not the name");
    }

    #[test]
    fn the_raw_value_key_is_refused() {
        let e = from_slice(br#"{"$serde_json::private::RawValue":"x"}"#).unwrap_err();
        assert!(e.to_string().contains("$serde_json::private::RawValue"), "{e}");
    }

    #[test]
    fn nesting_past_the_depth_limit_is_an_error_not_a_repeat() {
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        assert!(from_slice(deep.as_bytes()).is_err());
        assert!(!refused(deep.as_bytes()));
    }
}
