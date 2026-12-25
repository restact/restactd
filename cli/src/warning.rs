//! The `Restact-Warning` response header: a comma-separated list of tokens with parameters.
//! Only the members this client knows are kept, rebuilt from fixed vocabularies, so nothing the
//! server wrote is ever printed or forwarded.

use serde_json::{json, Value};

const ACCESSOR_READ_BOUNDARY: &str = "accessor-read-boundary";
const PROPERTY_OVERLAP: &str = "property-overlap";
// A bound on what one header can make the client examine.
const MAX_HEADER_BYTES: usize = 4096;
const MAX_WARNINGS: usize = 8;

/// A member this client knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warning {
    AccessorReadBoundary(AccessorReadBoundary),
    /// A property declaration was accepted while another verb's declaration of the same name overlaps it.
    PropertyOverlap,
}

impl Warning {
    pub fn code(&self) -> &'static str {
        match self {
            Warning::AccessorReadBoundary(_) => ACCESSOR_READ_BOUNDARY,
            Warning::PropertyOverlap => PROPERTY_OVERLAP,
        }
    }

    pub fn json(&self) -> Value {
        match self {
            Warning::AccessorReadBoundary(w) => w.json(),
            Warning::PropertyOverlap => json!({"code": PROPERTY_OVERLAP}),
        }
    }

    /// One line of text built only from the parsed tokens.
    pub fn text(&self) -> String {
        match self {
            Warning::AccessorReadBoundary(w) => w.text(),
            Warning::PropertyOverlap => "another verb declares a data property of the same name for some of the same \
                 objects, and both rules can apply there. The history of the verb you wrote lists them in `propertyOverlaps`."
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessorVerb {
    Get,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessorTarget {
    Object,
    Instance,
}

/// An accessor's execute policy is narrower than the object's read policy, which is not a read
/// boundary: the object stays readable by its own policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessorReadBoundary {
    pub verb: AccessorVerb,
    pub target: AccessorTarget,
}

impl AccessorReadBoundary {
    pub fn verb_name(&self) -> &'static str {
        match self.verb {
            AccessorVerb::Get => "get",
            AccessorVerb::List => "list",
        }
    }

    pub fn target_name(&self) -> &'static str {
        match self.target {
            AccessorTarget::Object => "object",
            AccessorTarget::Instance => "instance",
        }
    }

    fn json(&self) -> Value {
        json!({"code": ACCESSOR_READ_BOUNDARY, "verb": self.verb_name(), "target": self.target_name()})
    }

    fn text(&self) -> String {
        let scope = match self.target {
            AccessorTarget::Object => "the object it is deployed on",
            AccessorTarget::Instance => "objects created under it without their own policy",
        };
        format!(
            "the `{}` accessor's execute policy is narrower than the read policy of {scope}, \
             which does not make it a read boundary: whoever the read policy admits can still \
             read the data directly. Narrow the object's read policy to restrict reads.",
            self.verb_name()
        )
    }
}

/// The known warnings in the header values, in order, without duplicates. A value that does not
/// parse as a list (an unterminated quote, an oversized header) yields none.
pub fn parse_restact_warnings<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<Warning> {
    let joined = values.into_iter().collect::<Vec<_>>().join(",");
    let mut found = Vec::new();
    if joined.len() > MAX_HEADER_BYTES {
        return found;
    }
    let Some(members) = split_unquoted(&joined, ',') else {
        return found;
    };
    for member in members {
        if let Some(w) = parse_member(member) {
            if !found.contains(&w) && found.len() < MAX_WARNINGS {
                found.push(w);
            }
        }
    }
    found
}

/// Split on `delim` outside quoted strings; `None` when a quote is left open.
fn split_unquoted(s: &str, delim: char) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            c if c == delim && !quoted => {
                out.push(&s[start..i]);
                start = i + delim.len_utf8();
            }
            _ => {}
        }
    }
    if quoted {
        return None;
    }
    out.push(&s[start..]);
    Some(out)
}

fn parse_member(member: &str) -> Option<Warning> {
    let mut parts = split_unquoted(member, ';')?.into_iter();
    match parts.next()?.trim() {
        ACCESSOR_READ_BOUNDARY => {}
        PROPERTY_OVERLAP => return Some(Warning::PropertyOverlap),
        _ => return None,
    }
    let (mut verb, mut target) = (None, None);
    for param in parts {
        // A parameter with no `=` is a Boolean, which a later host may add. Only `verb` and
        // `target` are this client's, so any other key must not cost it the warning.
        let (k, v) = param.split_once('=').unwrap_or((param, ""));
        match (k.trim(), v.trim()) {
            ("verb", "get") => verb = Some(AccessorVerb::Get),
            ("verb", "list") => verb = Some(AccessorVerb::List),
            ("target", "object") => target = Some(AccessorTarget::Object),
            ("target", "instance") => target = Some(AccessorTarget::Instance),
            ("verb" | "target", _) => return None,
            _ => {}
        }
    }
    Some(Warning::AccessorReadBoundary(AccessorReadBoundary { verb: verb?, target: target? }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(v: &str) -> Vec<Warning> {
        parse_restact_warnings([v])
    }

    #[test]
    fn a_known_member_parses_and_unknown_ones_are_dropped() {
        let w = one("future;x=1, accessor-read-boundary;verb=list;target=instance;extra=1");
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].json()["verb"], "list");
        assert_eq!(w[0].json()["target"], "instance");
    }

    #[test]
    fn malformed_or_hostile_values_yield_nothing() {
        for v in [
            "\"accessor-read-boundary;verb=get;target=object\"",
            "\"a, accessor-read-boundary;verb=get;target=object",
            "accessor-read-boundary;verb=x;target=object",
            "accessor-read-boundary;verb=get",
            "accessor-read-boundary;verb",
            "accessor-read-boundary;verb=get;target=object;verb",
            "accessor-read-boundary;verb=get;target=object;target",
            "",
        ] {
            assert!(one(v).is_empty(), "{v}");
        }
        let long = format!("accessor-read-boundary;verb=get;target={}", "A".repeat(5000));
        assert!(one(&long).is_empty());
    }

    #[test]
    fn an_unknown_parameter_never_silences_the_warning() {
        for v in [
            "accessor-read-boundary;verb=get;target=object;flag",
            "accessor-read-boundary;flag;verb=get;target=object",
            "accessor-read-boundary;verb=get;target=object;note=\"a;b\"",
            "accessor-read-boundary;verb=get;note=\"a;target=instance\";target=object",
        ] {
            let w = one(v);
            assert_eq!(w.len(), 1, "{v}");
            assert_eq!(w[0].json()["target"], "object", "{v}");
        }
    }

    #[test]
    fn both_known_members_parse_from_one_header_in_order() {
        let w = one("property-overlap;later=1, accessor-read-boundary;verb=get;target=object, property-overlap");
        let codes: Vec<_> = w.iter().map(|w| w.json()["code"].clone()).collect();
        assert_eq!(codes, ["property-overlap", "accessor-read-boundary"]);
        for v in ["property-overlaps", "\"property-overlap\"", "x=property-overlap", "Property-Overlap"] {
            assert!(one(v).is_empty(), "{v}");
        }
    }

    #[test]
    fn repeated_header_lines_and_duplicates_collapse() {
        let a = "accessor-read-boundary;verb=get;target=object";
        assert_eq!(parse_restact_warnings([a, a]).len(), 1);
    }
}
