//! Data-plane `If-Match` / `If-None-Match` handling: one parser and one value
//! type shared by `GET`, `PUT` (JSON and binary), `DELETE` (the secrets mount's included) and the
//! executor write paths (RFC 9110 sections 8.8.3, 13.1.1, 13.1.2).

use axum::http::{HeaderMap, HeaderName};

use crate::wasm_exec::{InvokeError, MALFORMED_PRECONDITION};

/// One entity-tag: `"opaque"` or `W/"opaque"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityTag {
    /// True for a weak (`W/`) tag, which only the weak comparison matches.
    pub weak: bool,
    /// The tag text between the quotes.
    pub opaque: String,
}

/// The parsed value of an `If-Match` or `If-None-Match` header: `*`, or a list
/// of entity-tags. Repeated header lines combine as one comma list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntityTags {
    /// The `*` form, matching any current representation.
    Star,
    /// An explicit list of tags.
    Tags(Vec<EntityTag>),
}

/// A header value the shared parser refused (`400 invalid-input`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidPrecondition(pub String);

/// The opaque part of a serialized entity-tag such as `"abc"` or `W/"abc"`.
fn opaque_of(etag: &str) -> &str {
    etag.strip_prefix("W/").unwrap_or(etag).trim_matches('"')
}

impl EntityTags {
    /// Strong comparison (`If-Match`): `*` admits any current representation; a
    /// tag list admits it when `etag` is not weak and a non-weak member equals it.
    pub fn admits_strong(&self, etag: &str) -> bool {
        match self {
            EntityTags::Star => true,
            EntityTags::Tags(tags) => {
                let o = opaque_of(etag);
                !etag.starts_with("W/") && tags.iter().any(|t| !t.weak && t.opaque == o)
            }
        }
    }

    /// Weak comparison (`If-None-Match`): `W/` is ignored on both sides.
    pub fn matches_weak(&self, etag: &str) -> bool {
        match self {
            EntityTags::Star => true,
            EntityTags::Tags(tags) => {
                let o = opaque_of(etag);
                tags.iter().any(|t| t.opaque == o)
            }
        }
    }

    /// Parse the (possibly repeated) header `name`. `Ok(None)` when absent.
    pub fn from_headers(headers: &HeaderMap, name: &HeaderName) -> Result<Option<EntityTags>, InvalidPrecondition> {
        let mut joined: Vec<u8> = Vec::new();
        let mut seen = false;
        for v in headers.get_all(name) {
            if seen {
                joined.push(b',');
            }
            seen = true;
            joined.extend_from_slice(v.as_bytes());
        }
        if !seen {
            return Ok(None);
        }
        Self::parse(name.as_str(), &joined).map(Some)
    }

    fn parse(name: &str, raw: &[u8]) -> Result<EntityTags, InvalidPrecondition> {
        let bad = |why: &str| InvalidPrecondition(format!("malformed {name} header: {why}"));
        if raw.iter().any(|&b| !(b == b'\t' || (0x20..=0x7e).contains(&b))) {
            return Err(bad("non-visible-ASCII bytes"));
        }
        let ows = |b: u8| b == b' ' || b == b'\t';
        let mut i = 0;
        let mut star = false;
        let mut tags: Vec<EntityTag> = Vec::new();
        loop {
            while i < raw.len() && (ows(raw[i]) || raw[i] == b',') {
                i += 1;
            }
            if i >= raw.len() {
                break;
            }
            if raw[i] == b'*' {
                star = true;
                i += 1;
            } else {
                let weak = raw[i..].starts_with(b"W/");
                if weak {
                    i += 2;
                }
                if raw.get(i) != Some(&b'"') {
                    return Err(bad("an entity-tag must be a quoted string"));
                }
                i += 1;
                let start = i;
                while i < raw.len() && raw[i] != b'"' {
                    // etagc: %x21 / %x23-7E (no space, no DQUOTE)
                    if raw[i] == b' ' || raw[i] == b'\t' {
                        return Err(bad("whitespace inside an entity-tag"));
                    }
                    i += 1;
                }
                if i >= raw.len() {
                    return Err(bad("unterminated entity-tag"));
                }
                let opaque = String::from_utf8_lossy(&raw[start..i]).into_owned();
                i += 1;
                tags.push(EntityTag { weak, opaque });
            }
            // After an element: OWS then a comma or the end.
            while i < raw.len() && ows(raw[i]) {
                i += 1;
            }
            if i < raw.len() && raw[i] != b',' {
                return Err(bad("expected a comma between entity-tags"));
            }
        }
        match (star, tags.is_empty()) {
            (true, true) => Ok(EntityTags::Star),
            (true, false) => Err(bad("'*' cannot be combined with entity-tags")),
            (false, false) => Ok(EntityTags::Tags(tags)),
            (false, true) => Err(bad("no entity-tag")),
        }
    }
}

/// How a read's preconditions came out when they did not pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReadPrecondition {
    /// A header failed to parse: `400 invalid-input`.
    Invalid(String),
    /// `If-Match` did not hold: `412`.
    Failed,
    /// `If-None-Match` matched: `304`.
    NotModified,
}

/// The write preconditions of one request, parsed once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preconditions {
    /// The parsed `If-Match` header, when sent.
    pub if_match: Option<EntityTags>,
    /// The parsed `If-None-Match` header, when sent.
    pub if_none_match: Option<EntityTags>,
    /// Set when a header failed to parse. The refusal (`400`) is deferred to
    /// the point where the caller's authority has been checked, so a caller
    /// without authority gets `403` and never learns the header was bad
    /// (RFC 9110 13.2.1).
    pub invalid: Option<String>,
    /// Set when the query is refused: the parameter's name. `invalid` then holds the refusal's detail, so it
    /// is answered where a malformed header is, after the caller's authority (ADR-0216).
    pub refused_parameter: Option<String>,
    /// Set on an object `DELETE` that asks to remove no verb with it (`_cascade=refuse`, ADR-0219).
    pub refuse_cascade: bool,
}

impl Preconditions {
    /// Parse both headers with the shared parser.
    pub fn from_headers(headers: &HeaderMap) -> Result<Preconditions, InvalidPrecondition> {
        Ok(Preconditions {
            if_match: EntityTags::from_headers(headers, &axum::http::header::IF_MATCH)?,
            if_none_match: EntityTags::from_headers(headers, &axum::http::header::IF_NONE_MATCH)?,
            invalid: None,
            refused_parameter: None,
            refuse_cascade: false,
        })
    }

    /// The `400` this request carries, for a caller whose authority is established.
    pub(crate) fn refusal(&self) -> Option<InvokeError> {
        let detail = self.invalid.clone()?;
        Some(match &self.refused_parameter {
            Some(parameter) => InvokeError::BadParameter { parameter: parameter.clone(), detail },
            None => InvokeError::Refused { code: MALFORMED_PRECONDITION.into(), detail },
        })
    }

    /// Parse both headers; a malformed value is carried in `invalid` instead
    /// of failing, for the caller to refuse once authority is established.
    pub fn from_headers_deferred(headers: &HeaderMap) -> Preconditions {
        match Preconditions::from_headers(headers) {
            Ok(p) => p,
            Err(InvalidPrecondition(m)) => Preconditions { invalid: Some(m), ..Preconditions::default() },
        }
    }

    /// An `If-Match` from an already-known ETag string (`"sha"`) or `*`; used by
    /// host-internal writers that read the ETag back from the store.
    #[cfg(test)]
    pub(crate) fn if_match_value(etag: &str) -> Preconditions {
        let t = etag.trim();
        let tags = if t == "*" {
            EntityTags::Star
        } else {
            EntityTags::Tags(vec![EntityTag { weak: t.starts_with("W/"), opaque: opaque_of(t).to_string() }])
        };
        Preconditions { if_match: Some(tags), ..Preconditions::default() }
    }

    /// `If-None-Match: *` alone.
    #[cfg(test)]
    pub(crate) fn create_only() -> Preconditions {
        Preconditions { if_none_match: Some(EntityTags::Star), ..Preconditions::default() }
    }

    /// True when either header is present, whatever its value.
    pub fn any_header(headers: &HeaderMap) -> bool {
        headers.contains_key(axum::http::header::IF_MATCH) || headers.contains_key(axum::http::header::IF_NONE_MATCH)
    }

    /// Evaluate both headers against the representation a read just produced.
    /// `etag` is its tag, weak or strong, or `None` when the representation has none (a
    /// tag list then never matches; `*` still sees the representation exist).
    /// `If-Match` is checked first (RFC 9110 13.2.2), so a failed one is `412`
    /// even when `If-None-Match` would have answered `304`.
    pub(crate) fn evaluate_read(&self, etag: Option<&str>) -> Result<(), ReadPrecondition> {
        if let Some(m) = &self.invalid {
            return Err(ReadPrecondition::Invalid(m.clone()));
        }
        if let Some(want) = &self.if_match {
            let ok = match want {
                EntityTags::Star => true,
                tags => etag.is_some_and(|t| tags.admits_strong(t)),
            };
            if !ok {
                return Err(ReadPrecondition::Failed);
            }
        }
        if let Some(want) = &self.if_none_match {
            let hit = match want {
                EntityTags::Star => true,
                tags => etag.is_some_and(|t| tags.matches_weak(t)),
            };
            if hit {
                return Err(ReadPrecondition::NotModified);
            }
        }
        Ok(())
    }

    /// True when `If-None-Match: *` is the only condition.
    pub fn is_create_only(&self) -> bool {
        self.invalid.is_none() && self.if_match.is_none() && self.if_none_match == Some(EntityTags::Star)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn hm(vals: &[&[u8]]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in vals {
            h.append("if-none-match", HeaderValue::from_bytes(v).unwrap());
        }
        h
    }
    fn p(vals: &[&[u8]]) -> Result<Option<EntityTags>, InvalidPrecondition> {
        EntityTags::from_headers(&hm(vals), &axum::http::header::IF_NONE_MATCH)
    }

    #[test]
    fn star_tags_and_repeated_lines() {
        assert_eq!(p(&[]).unwrap(), None);
        assert_eq!(p(&[b"*"]).unwrap(), Some(EntityTags::Star));
        let t = p(&[b"\"a\", W/\"b,c\"", b"\"d\""]).unwrap().unwrap();
        assert!(t.matches_weak("\"b,c\"") && t.matches_weak("\"a\"") && t.matches_weak("\"d\""));
        assert!(t.admits_strong("\"a\"") && !t.admits_strong("\"b,c\""));
    }

    #[test]
    fn a_weak_current_tag_passes_only_star_in_if_match() {
        let t = p(&[b"\"a\", W/\"a\""]).unwrap().unwrap();
        assert!(t.admits_strong("\"a\"") && !t.admits_strong("W/\"a\""));
        assert!(t.matches_weak("W/\"a\""));
        assert!(EntityTags::Star.admits_strong("W/\"a\""));
    }

    #[test]
    fn malformed_values_are_invalid() {
        for bad in [&b"*, \"x\""[..], b"abc", b"\"\xff\"", b"\"a", b"\"a\" \"b\"", b"", b",", b"\"a b\""] {
            assert!(p(&[bad]).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }
}
