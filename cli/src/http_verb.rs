//! HTTP-shaped verbs (ADR-0161) in the client core: whose error an HTTP answer is, and the
//! discovery lookup it needs. Also which stored `produces` is taken for a script's default. The command
//! line and the bridge share it.

use crate::discovery::{DiscoveryDoc, VerbDescriptor, VerbKind};
use crate::route::{route_matches_template, template_outranks};

/// The statuses at 400 or more a verb may answer, the same for both kinds.
const VERB_STATUSES: [u16; 7] = [400, 403, 404, 409, 410, 415, 422];

/// Whether an error answer is the verb's own: its discovery entry carries `httpVerb`, the status is
/// one a verb may answer at 400 or more, and the content type is one `httpVerb.produces` lists.
/// Anything else may have come from the server or a proxy in front of it, so it is only "HTTP NNN".
pub fn is_verbs_own_error(verb: Option<&VerbDescriptor>, status: u16, content_type: Option<&str>) -> bool {
    let Some(http) = verb.and_then(|v| v.http_verb.as_ref()) else {
        return false;
    };
    if !is_verb_status(status) {
        return false;
    }
    let Some(ct) = content_type else { return false };
    let base = media_base(ct);
    !base.is_empty() && http.produces.iter().any(|p| media_base(p) == base)
}

/// Whether a verb may answer `status` as an error (400 or more).
pub fn is_verb_status(status: u16) -> bool {
    VERB_STATUSES.contains(&status)
}

/// Whether a `302` or `303` is the verb's own answer: a `302` from a function and a `303` from an
/// action, and only when its `httpVerb` grants redirects (HTTP Verbs draft, Status).
pub fn redirect_admitted(verb: &VerbDescriptor, status: u16) -> bool {
    let Some(h) = verb.http_verb.as_ref() else { return false };
    if h.redirects.as_deref().is_none_or(|r| r == "none") {
        return false;
    }
    matches!((status, verb.kind), (302, VerbKind::Function) | (303, VerbKind::Action))
}

/// Whether a stored verb's `produces` is taken for the script default when code in `new_language`
/// replaces it. Discovery shows a script's default `application/json` like a declared one, so exactly
/// that value counts, and only from a script to a script: a component's default type is another one.
pub fn is_script_default_produces(verb: &serde_json::Value, new_language: &str) -> bool {
    let script = |l: &str| matches!(l, "text/javascript" | "text/x-python");
    let text = |k: &str| verb.get(k).and_then(serde_json::Value::as_str);
    text("produces") == Some("application/json") && text("sourceMediaType").is_some_and(script) && script(new_language)
}

/// The media type before any `;` parameter, lowercased.
pub fn media_base(ct: &str) -> String {
    ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// The discovery entry for `route`: an exact match, else the best wildcard template it matches.
pub fn find_verb<'a>(doc: &'a DiscoveryDoc, route: &str) -> Option<&'a VerbDescriptor> {
    find_in(doc.verbs.iter().map(|e| (e.route.as_str(), &e.verb)), route)
}

/// [`find_verb`] over any listing of `(route text, value)` pairs.
pub fn find_in<'a, T>(entries: impl IntoIterator<Item = (&'a str, T)>, route: &str) -> Option<T> {
    let mut best: Option<(&str, T)> = None;
    for (text, value) in entries {
        if text == route {
            return Some(value);
        }
        if !route_matches_template(route, text) {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| template_outranks(text, b)) {
            best = Some((text, value));
        }
    }
    best.map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(routes: &[(&str, &str)]) -> DiscoveryDoc {
        let verbs: Vec<_> = routes
            .iter()
            .map(|(r, tag)| {
                json!({"route": r, "verb": {"name": "recv", "kind": "action", "description": tag,
                    "httpVerb": {"requestHeaders": [], "produces": ["text/plain"], "redirects": "none"}}})
            })
            .collect();
        serde_json::from_value(json!({"verbs": verbs})).unwrap()
    }

    fn tag(v: Option<&VerbDescriptor>) -> Option<&str> {
        v.and_then(|v| v.description.as_deref())
    }

    #[test]
    fn a_template_matches_a_concrete_id() {
        let d = doc(&[("hooks/{id}:recv", "template")]);
        assert_eq!(tag(find_verb(&d, "hooks/7:recv")), Some("template"));
        assert_eq!(tag(find_verb(&d, "hooks/7:other")), None);
    }

    #[test]
    fn a_literal_outranks_a_template_in_any_listing_order() {
        for routes in [
            [("hooks/{id}:recv", "template"), ("hooks/special:recv", "literal")],
            [("hooks/special:recv", "literal"), ("hooks/{id}:recv", "template")],
        ] {
            let d = doc(&routes);
            assert_eq!(tag(find_verb(&d, "hooks/special:recv")), Some("literal"));
            assert_eq!(tag(find_verb(&d, "hooks/7:recv")), Some("template"));
        }
    }

    #[test]
    fn a_redirect_needs_the_kind_and_the_grant() {
        let v = |kind: &str, redirects: &str| -> VerbDescriptor {
            serde_json::from_value(json!({"name": "n", "kind": kind,
                "httpVerb": {"requestHeaders": [], "produces": [], "redirects": redirects}}))
            .unwrap()
        };
        assert!(redirect_admitted(&v("function", "same-origin"), 302));
        assert!(redirect_admitted(&v("action", "same-origin"), 303));
        assert!(!redirect_admitted(&v("action", "same-origin"), 302));
        assert!(!redirect_admitted(&v("function", "same-origin"), 303));
        assert!(!redirect_admitted(&v("function", "none"), 302));
        let plain: VerbDescriptor = serde_json::from_value(json!({"name": "n", "kind": "action"})).unwrap();
        assert!(!redirect_admitted(&plain, 303));
    }
}
