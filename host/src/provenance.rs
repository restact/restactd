//! ADR-0109 D10: the provenance record of an object (`?meta=provenance`,
//! `object-provenance`).
//!
//! The record is one reserved attribute, [`ATTR`], on the object itself. Every
//! committed mutation writes the object's WHOLE attribute map with one
//! `put_attrs` call (or one `put_attrs_batch` transaction), so stamping the
//! record into that same map is what makes it "committed atomically with the
//! write it describes" on every backend: a refused or failed write never
//! reaches `put_attrs`, so it never moves the record.
//!
//! The stored value IS the facet body: `{"created":{..},"updated":{..}}`, each
//! member `{subject, actor?, at}`. **No grant id is ever stored here** (callers
//! pass the actor only), so the facet cannot disclose one.


use serde_json::{json, Map, Value};

/// The reserved attribute that holds the record. `$`-prefixed, so it is never
/// part of an object's representation and a client write of it is refused
/// (`400`, "reserved system field").
pub(crate) const ATTR: &str = "$provenance";

fn member(subject: Option<&str>, actor: Option<&str>) -> Value {
    let mut m = Map::new();
    // The event payload's `subject` (D10: "the same meaning"): absent for an anonymous
    // write, so a principal literally named `anonymous` stays distinguishable.
    if let Some(s) = subject {
        m.insert("subject".into(), json!(s));
    }
    if let Some(a) = actor {
        m.insert("actor".into(), json!(a));
    }
    m.insert(
        "at".into(),
        json!(crate::secrets::rfc3339_utc(crate::store::now_unix())),
    );
    Value::Object(m)
}

/// Record a committed mutation into `attrs` (the map about to be written back).
/// `subject` is the principal's subject (`None` for an anonymous write, which omits the
/// member, exactly as the event payload's `subject` is null); `actor` is the delegation actor
/// when the write ran under one, else `None`. `created` is true when the write
/// brought the object into existence: only then is `created` set (it is written
/// once and never moves); `updated` is set on every write.
pub(crate) fn stamp(
    attrs: &mut crate::store::Attrs,
    subject: Option<&str>,
    actor: Option<&str>,
    created: bool,
) {
    let mut rec = attrs
        .get(ATTR)
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Map<String, Value>>(s).ok())
        .unwrap_or_default();
    let m = member(subject, actor);
    if created {
        rec.insert("created".into(), m.clone());
    }
    rec.insert("updated".into(), m);
    attrs.insert(ATTR.to_string(), Value::String(Value::Object(rec).to_string()));
}

/// The facet body for `attrs`: the stored record, or `{}` for an object last
/// written before the feature existed.
pub(crate) fn body(attrs: &crate::store::Attrs) -> Value {
    attrs
        .get(ATTR)
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}
