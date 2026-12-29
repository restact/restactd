//! Strict parsing of JSON request bodies: a body that repeats a member name in any
//! object, at any depth, is refused. `serde_json` keeps the last of a repeated name, so
//! two readers of one body (a validator and a store, or the host and a later consumer)
//! could otherwise disagree about what the body says. The rule follows I-JSON (RFC 7493
//! section 2.3).
//!
//! [`from_slice`] refuses a string or member name holding U+0000 too (#863: PostgreSQL cannot store it).
//! [`from_slice_allow_nul`] admits it, for output the host does not store.
//!
//! Every parser also bounds the number of values and of non-empty objects one document may hold ([`MAX_JSON_VALUES`], [`MAX_JSON_OBJECTS`]).
//!
//! Every parser here also refuses the member name serde_json reserves for raw values (ADR-0136, "Refused content: the raw-value member name").
//!
//! Use [`from_slice`] at every site that parses a request body the host acts on. Verb input
//! is handed to the guest unparsed; a `json` property value a guest hands back does come through here.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashSet;
use std::fmt;

use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use crate::canonical_json::RAW_VALUE_KEY;

/// The most values (every scalar, array and object counts one) one JSON document may hold.
pub(crate) const MAX_JSON_VALUES: usize = 1 << 20;
/// The most non-empty objects one JSON document may hold.
pub(crate) const MAX_JSON_OBJECTS: usize = 1 << 16;
/// The most bytes one object's properties may take once parsed, as the estimate below counts them (ADR-0136).
pub(crate) const MAX_OBJECT_PARSED_BYTES: usize = 24 << 20;
/// The most bytes one verb's `dataProperties` may take once parsed: they are held for as long as the verb is, and
/// reads copy its defaults (ADR-0136).
pub(crate) const MAX_DECLARATION_PARSED_BYTES: usize = 2 << 20;

/// The bytes counted for one node of a JSON object's member map, with its allocator header.
const NODE_BYTES: usize = 640;
/// The members one node holds: a map up to this size is a single node.
const NODE_CAPACITY: usize = 11;
/// Members counted per node of a larger map: keys inserted in order leave each node a little over half full.
const MEMBERS_PER_NODE: usize = 5;

const DUPLICATE: &str = "duplicate member name";
const NUL: &str = "U+0000 is not allowed in a string or member name";
const RESERVED: &str = "reserved member name";
const CEILING: &str = "more than";

/// The values and non-empty objects one document has held so far, shared by every visitor of one parse.
/// An unbounded tally only counts: the name scan of a stored file builds nothing, and a ceiling must not end it
/// before it reaches a reserved name.
struct Tally {
    values: Cell<usize>,
    objects: Cell<usize>,
    bounded: bool,
}

impl Tally {
    fn new(bounded: bool) -> Self {
        Self { values: Cell::new(0), objects: Cell::new(0), bounded }
    }

    fn value<E: de::Error>(&self) -> Result<(), E> {
        let n = self.values.get() + 1;
        self.values.set(n);
        if self.bounded && n > MAX_JSON_VALUES {
            return Err(de::Error::custom(format!("{CEILING} {MAX_JSON_VALUES} values")));
        }
        Ok(())
    }

    fn object<E: de::Error>(&self) -> Result<(), E> {
        let n = self.objects.get() + 1;
        self.objects.set(n);
        if self.bounded && n > MAX_JSON_OBJECTS {
            return Err(de::Error::custom(format!("{CEILING} {MAX_JSON_OBJECTS} non-empty objects")));
        }
        Ok(())
    }

    fn counts(&self) -> (usize, usize) {
        (self.values.get(), self.objects.get())
    }
}

struct Strict<'t, const REFUSE_NUL: bool>(&'t Tally);

struct StrictVisitor<'t, const REFUSE_NUL: bool>(&'t Tally);

impl<'de, 't, const REFUSE_NUL: bool> Visitor<'de> for StrictVisitor<'t, REFUSE_NUL> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        if REFUSE_NUL && v.contains('\0') {
            return Err(E::custom(NUL));
        }
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        if REFUSE_NUL && v.contains('\0') {
            return Err(E::custom(NUL));
        }
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
        while let Some(v) = seq.next_element_seed(Strict::<REFUSE_NUL>(self.0))? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            if out.is_empty() {
                self.0.object()?;
            }
            if REFUSE_NUL && k.contains('\0') {
                return Err(de::Error::custom(NUL));
            }
            if k == RAW_VALUE_KEY {
                return Err(reserved());
            }
            if out.contains_key(&k) {
                return Err(duplicate(&k));
            }
            let v = map.next_value_seed(Strict::<REFUSE_NUL>(self.0))?;
            out.insert(k, v);
        }
        Ok(Value::Object(out))
    }
}

impl<'de, 't, const REFUSE_NUL: bool> DeserializeSeed<'de> for Strict<'t, REFUSE_NUL> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        self.0.value()?;
        d.deserialize_any(StrictVisitor::<REFUSE_NUL>(self.0))
    }
}

fn parse<const REFUSE_NUL: bool>(body: &[u8]) -> Result<Value, serde_json::Error> {
    let tally = Tally::new(true);
    let mut de = serde_json::Deserializer::from_slice(body);
    let v = Strict::<REFUSE_NUL>(&tally).deserialize(&mut de)?;
    de.end()?;
    Ok(v)
}

/// The allocator block behind `len` bytes of heap: an 8-byte header, 16-byte steps, at least 32.
fn block_bytes(len: usize) -> usize {
    match len {
        0 => 0,
        n => (n.saturating_add(23) & !15).max(32),
    }
}

/// The slots of a parsed array, whose buffer grows by doubling from four.
fn slot_bytes(len: usize) -> usize {
    match len {
        0 => 0,
        n => n
            .checked_next_power_of_two()
            .map_or(usize::MAX, |c| block_bytes(c.max(4).saturating_mul(size_of::<Value>()))),
    }
}

fn node_bytes(members: usize) -> usize {
    let nodes = match members {
        0 => 0,
        1..=NODE_CAPACITY => 1,
        n => n.div_ceil(MEMBERS_PER_NODE),
    };
    nodes.saturating_mul(NODE_BYTES)
}

/// The heap bytes `v` owns itself; its children go on `stack`. A value's own bytes are its parent's slot or node.
fn visit<'a>(v: &'a Value, stack: &mut Vec<&'a Value>) -> usize {
    match v {
        Value::String(s) => block_bytes(s.len()),
        Value::Array(a) => {
            stack.extend(a);
            slot_bytes(a.len())
        }
        Value::Object(m) => {
            let mut size = node_bytes(m.len());
            stack.extend(m.iter().map(|(k, v)| {
                size = size.saturating_add(block_bytes(k.len()));
                v
            }));
            size
        }
        _ => 0,
    }
}

/// An estimate of the bytes `v` takes in memory once parsed, the measure both caps above are in.
pub(crate) fn parsed_size(v: &Value) -> usize {
    let mut stack = vec![v];
    let mut size = size_of::<Value>();
    while let Some(v) = stack.pop() {
        size = size.saturating_add(visit(v, &mut stack));
    }
    size
}

/// [`parsed_size`] of the object that would hold `members`, without building it.
pub(crate) fn parsed_map_size<'a>(members: impl IntoIterator<Item = (&'a str, &'a Value)>) -> usize {
    let mut size = size_of::<Value>();
    let mut stack: Vec<&Value> = members
        .into_iter()
        .map(|(k, v)| {
            size = size.saturating_add(block_bytes(k.len()));
            v
        })
        .collect();
    if stack.is_empty() {
        return size;
    }
    size = size.saturating_add(node_bytes(stack.len()));
    while let Some(v) = stack.pop() {
        size = size.saturating_add(visit(v, &mut stack));
    }
    size
}

/// Refuse `members`, the properties one object would hold, when the object's JSON form would hold more than
/// [`MAX_JSON_VALUES`] values or [`MAX_JSON_OBJECTS`] non-empty objects: the property map counts as one of each, so a
/// stored object's own body is never a document the parsers refuse. Returns the estimated parsed size of that map,
/// for the caller to hold to [`MAX_OBJECT_PARSED_BYTES`] once the counts have passed.
pub(crate) fn check_held<'a>(members: impl IntoIterator<Item = (&'a str, &'a Value)>) -> Result<usize, String> {
    let mut size = size_of::<Value>();
    let mut stack: Vec<&Value> = members
        .into_iter()
        .map(|(k, v)| {
            size = size.saturating_add(block_bytes(k.len()));
            v
        })
        .collect();
    if stack.is_empty() {
        return Ok(size);
    }
    size = size.saturating_add(node_bytes(stack.len()));
    let (mut n_values, mut n_objects) = (1usize, 1usize);
    while let Some(v) = stack.pop() {
        n_values += 1;
        if n_values > MAX_JSON_VALUES {
            return Err(format!("object would hold {CEILING} {MAX_JSON_VALUES} values"));
        }
        if matches!(v, Value::Object(m) if !m.is_empty()) {
            n_objects += 1;
            if n_objects > MAX_JSON_OBJECTS {
                return Err(format!("object would hold {CEILING} {MAX_JSON_OBJECTS} non-empty objects"));
            }
        }
        size = size.saturating_add(visit(v, &mut stack));
    }
    Ok(size)
}

/// Parse a request body to a `Value`, refusing a repeated member name at any depth.
pub(crate) fn from_slice(body: &[u8]) -> Result<Value, serde_json::Error> {
    parse::<true>(body)
}

/// Like [`from_slice`] but admits U+0000: the NUL refusal protects storage, and a verb's output is not stored.
pub(crate) fn from_slice_allow_nul(body: &[u8]) -> Result<Value, serde_json::Error> {
    parse::<false>(body)
}

/// Validates a body without building a value: a unit-valued visitor that keeps only the
/// member names of the object it is inside. It refuses [`RAW_VALUE_KEY`], and a repeated name unless `NAME_ONLY`.
struct Check<'t, const NAME_ONLY: bool>(&'t Tally);

struct CheckVisitor<'t, const NAME_ONLY: bool>(&'t Tally);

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

impl<'de, 't, const NAME_ONLY: bool> Visitor<'de> for CheckVisitor<'t, NAME_ONLY> {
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
        while seq.next_element_seed(Check::<NAME_ONLY>(self.0))?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen: HashSet<Cow<'de, str>> = HashSet::new();
        let mut empty = true;
        while let Some(Key(k)) = map.next_key::<Key>()? {
            if std::mem::take(&mut empty) {
                self.0.object()?;
            }
            if k == RAW_VALUE_KEY {
                return Err(reserved());
            }
            if !NAME_ONLY {
                if seen.contains(&k) {
                    return Err(duplicate(&k));
                }
                seen.insert(k);
            }
            map.next_value_seed(Check::<NAME_ONLY>(self.0))?;
        }
        Ok(())
    }
}

impl<'de, 't, const NAME_ONLY: bool> DeserializeSeed<'de> for Check<'t, NAME_ONLY> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        self.0.value()?;
        d.deserialize_any(CheckVisitor::<NAME_ONLY>(self.0))
    }
}

/// Run the validator over `body`: its verdict and the counts it reached (values, non-empty objects).
fn check<const NAME_ONLY: bool>(body: &[u8]) -> (Result<(), serde_json::Error>, (usize, usize)) {
    let tally = Tally::new(!NAME_ONLY);
    let mut de = serde_json::Deserializer::from_slice(body);
    let verdict = Check::<NAME_ONLY>(&tally).deserialize(&mut de).and_then(|()| de.end());
    (verdict, tally.counts())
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
    Some(crate::http_util::problem(
        axum::http::StatusCode::BAD_REQUEST,
        "invalid-input",
        format!("invalid JSON: {detail}"),
        instance,
    ))
}

/// The U+0000 refusal (400) when `body` holds U+0000 in a string or member name; any other parse
/// error is left to the site's own parse. Lets a handler refuse before an existence check.
pub(crate) fn nul_refusal(body: &[u8], instance: &str) -> Option<axum::response::Response> {
    let e = from_slice(body).err().filter(|e| e.to_string().starts_with(NUL))?;
    Some(crate::http_util::problem(
        axum::http::StatusCode::BAD_REQUEST,
        "invalid-input",
        format!("invalid JSON: {e}"),
        instance,
    ))
}

/// The refusal message when `body` holds the reserved member name [`RAW_VALUE_KEY`], whatever else is in it,
/// so a reader of already-stored JSON can name that one defect without judging the rest.
pub(crate) fn reserved_name_detail(body: &[u8]) -> Option<String> {
    let msg = check::<true>(body).0.err()?.to_string();
    msg.starts_with(RESERVED).then_some(msg)
}

/// The refusal message (`duplicate member name "x"`, the reserved member name, or a ceiling) when `body` repeats a member
/// name, holds [`RAW_VALUE_KEY`] (which anything that builds a `Value` would re-read as raw JSON), or has more values
/// or non-empty objects than [`MAX_JSON_VALUES`] / [`MAX_JSON_OBJECTS`] allow.
pub(crate) fn repeat_detail(body: &[u8]) -> Option<String> {
    scan(body).0
}

/// [`repeat_detail`] plus the counts the validator reached (values, non-empty objects). A document over
/// either ceiling is refused too, with the refusal naming the limit.
pub(crate) fn scan(body: &[u8]) -> (Option<String>, (usize, usize)) {
    let (verdict, counts) = check::<false>(body);
    let detail = verdict
        .err()
        .map(|e| e.to_string())
        .filter(|m| m.contains(DUPLICATE) || m.starts_with(RESERVED) || m.starts_with(CEILING));
    (detail, counts)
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
        let e = repeat_detail(br#"{"p":{"$serde_json::private::RawValue":"{\"a\":1,\"a\":2}"}}"#)
            .expect("the name is flagged by the validator");
        assert!(e.contains("$serde_json::private::RawValue"), "{e}");
        assert!(repeat_detail(br#"{"p":{"$serde_json::private::RawValue2":"x"}}"#).is_none());
        // A repeated member before the name must not hide it from a reader of stored JSON.
        let masked = br#"{"a":1,"a":2,"p":{"$serde_json::private::RawValue":"{\"b\":1}"}}"#;
        assert!(reserved_name_detail(masked).is_some(), "a repeat before the name must not mask it");
        assert!(reserved_name_detail(br#"{"a":1,"a":2}"#).is_none(), "a repeat alone is not the name");
        // Neither ceiling may end the scan before it reaches the name.
        let objects = vec![r#"{"a":0}"#; MAX_JSON_OBJECTS + 1].join(",");
        let many_objects = format!(r#"{{"x":[{objects}],"p":{{"$serde_json::private::RawValue":"{{}}"}}}}"#);
        assert!(
            reserved_name_detail(many_objects.as_bytes()).is_some(),
            "objects past the ceiling must not mask the name"
        );
        let values = vec!["0"; MAX_JSON_VALUES + 1].join(",");
        let many_values = format!(r#"{{"x":[{values}],"p":{{"$serde_json::private::RawValue":"{{}}"}}}}"#);
        assert!(
            reserved_name_detail(many_values.as_bytes()).is_some(),
            "values past the ceiling must not mask the name"
        );
        assert!(reserved_name_detail(many_objects.replace("$serde_json::private::RawValue", "q").as_bytes()).is_none());
    }

    #[test]
    fn a_stored_object_held_to_the_ceiling_parses_back() {
        // The property map counts as one value and one object, so what check_held admits is a document the parsers admit.
        let held = Value::Array(vec![serde_json::json!({"a": 0}); MAX_JSON_OBJECTS - 1]);
        assert!(check_held([("k", &held)]).is_ok());
        let body = serde_json::to_vec(&serde_json::json!({ "k": held })).unwrap();
        assert!(from_slice(&body).is_ok());
        let over = Value::Array(vec![serde_json::json!({"a": 0}); MAX_JSON_OBJECTS]);
        let refusal = check_held([("k", &over)]).unwrap_err();
        assert!(refusal.contains("non-empty objects"), "past both limits the count is named: {refusal}");
        let zeros = Value::Array(vec![Value::from(0); MAX_JSON_VALUES]);
        let refusal = check_held([("k", &zeros)]).unwrap_err();
        assert!(refusal.contains("values"), "{refusal}");
        assert!(from_slice(&serde_json::to_vec(&serde_json::json!({ "k": over })).unwrap()).is_err());
        assert!(check_held(std::iter::empty()).is_ok());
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
