//! Strict parsing of JSON request bodies: a body that repeats a member name in any
//! object, at any depth, is refused. `serde_json` keeps the last of a repeated name, so
//! two readers of one body (a validator and a store, or the host and a later consumer)
//! could otherwise disagree about what the body says. The rule follows I-JSON (RFC 7493
//! section 2.3).
//!
//! Use [`from_slice`] at every site that parses a request body the host
//! acts on. Verb input is handed to the guest unparsed and does not come through here.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

const DUPLICATE: &str = "duplicate member name";

struct Strict(Value);

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Strict;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Strict, E> {
        Ok(Strict(Value::Bool(v)))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Strict, E> {
        Ok(Strict(Value::Number(v.into())))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Strict, E> {
        Ok(Strict(Value::Number(v.into())))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Strict, E> {
        Ok(Strict(Number::from_f64(v).map_or(Value::Null, Value::Number)))
    }
    fn visit_str<E>(self, v: &str) -> Result<Strict, E> {
        Ok(Strict(Value::String(v.to_owned())))
    }
    fn visit_string<E>(self, v: String) -> Result<Strict, E> {
        Ok(Strict(Value::String(v)))
    }
    fn visit_unit<E>(self) -> Result<Strict, E> {
        Ok(Strict(Value::Null))
    }
    fn visit_none<E>(self) -> Result<Strict, E> {
        Ok(Strict(Value::Null))
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Strict, D::Error> {
        Strict::deserialize(d)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Strict, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
        while let Some(Strict(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Strict(Value::Array(out)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Strict, A::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            if out.contains_key(&k) {
                let shown: String = k.chars().flat_map(char::escape_default).take(64).collect();
                return Err(de::Error::custom(format!("{DUPLICATE} \"{shown}\"")));
            }
            let Strict(v) = map.next_value()?;
            out.insert(k, v);
        }
        Ok(Strict(Value::Object(out)))
    }
}

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Strict, D::Error> {
        d.deserialize_any(StrictVisitor)
    }
}

/// Parse a request body to a `Value`, refusing a repeated member name at any depth.
pub(crate) fn from_slice(body: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice::<Strict>(body).map(|s| s.0)
}

/// The refusal for a body that repeats a member name: `Some(400 invalid-input)` naming the
/// member, `None` for any other body (malformed JSON is left to the site's own parse so its
/// answer is unchanged). Call it before authentication, lookup or authority checks.
pub(crate) fn repeat_refusal(body: &[u8], instance: &str) -> Option<axum::response::Response> {
    let e = serde_json::from_slice::<Strict>(body).err()?;
    let msg = e.to_string();
    msg.contains(DUPLICATE).then(|| {
        crate::http_util::problem(axum::http::StatusCode::BAD_REQUEST, "invalid-input", format!("invalid JSON: {msg}"), instance)
    })
}

/// Parse a request body into `T`, refusing a repeated member name at any depth.
pub(crate) fn typed_from_slice<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_value(from_slice(body)?)
}

#[cfg(test)]
mod tests {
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
}
