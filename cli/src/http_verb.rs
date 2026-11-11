//! HTTP-shaped verbs (ADR-0161) in the client core: whose error an HTTP answer is, and the
//! discovery lookup it needs. The command line and the bridge share it.

use crate::discovery::{DiscoveryDoc, VerbDescriptor};
use crate::route::{route_matches_template, template_outranks};

/// The statuses at 400 or more a verb may answer, the same for both kinds.
const VERB_STATUSES: [u16; 7] = [400, 403, 404, 409, 410, 415, 422];

/// Whether an error answer is the verb's own: its discovery entry carries `httpVerb`, the status is
/// one a verb may answer at 400 or more, and the content type is one `httpVerb.produces` lists.
/// Anything else may have come from the server or a proxy in front of it, so it is only "HTTP NNN".
pub fn is_verbs_own_error(
    verb: Option<&VerbDescriptor>,
    status: u16,
    content_type: Option<&str>,
) -> bool {
    let Some(http) = verb.and_then(|v| v.http_verb.as_ref()) else {
        return false;
    };
    if !VERB_STATUSES.contains(&status) {
        return false;
    }
    let Some(ct) = content_type else { return false };
    let base = media_base(ct);
    !base.is_empty() && http.produces.iter().any(|p| media_base(p) == base)
}

fn media_base(ct: &str) -> String {
    ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// The discovery entry for `route`: an exact match, else the best wildcard template it matches.
pub fn find_verb<'a>(doc: &'a DiscoveryDoc, route: &str) -> Option<&'a VerbDescriptor> {
    if let Some(e) = doc.verbs.iter().find(|e| e.route == route) {
        return Some(&e.verb);
    }
    let mut best: Option<&crate::discovery::RouteEntry> = None;
    for e in doc.verbs.iter().filter(|e| route_matches_template(route, &e.route)) {
        if best.is_none_or(|b| template_outranks(&e.route, &b.route)) {
            best = Some(e);
        }
    }
    best.map(|e| &e.verb)
}
