//! The ONE safe route/URL builder (protocol half).
//!
//! Every client that puts an object path or a verb route into a URL goes through this module,
//! and `host.rs` re-checks at the last step (`HostClient::verb_url` for verb routes,
//! `check_data_url` for the data plane's whitespace trim), so a path that skips a caller-level
//! check still cannot reach the wire. Why: a route is text a model or user supplies, and
//! raw interpolation into `/v1/<route>/code` let a literal `a%2Fb`, `demo/../demo`, `a?b` or
//! `a#b` address a DIFFERENT verb than the one named (the URL layer collapses dot segments,
//! even percent-encoded ones, and `?`/`#` end the path): live runs overwrote and deleted the
//! wrong verb. The rule is a refusal, never an encoding. The host does store and address verbs
//! whose segments hold other characters (a space, `@`, `+`, non-ASCII, a literal `%`), each
//! reachable through a per-segment percent-encoded URL, so this is a recorded NARROWING, not a
//! claim about the host: no consumer needs those characters, a refusal is the smaller trusted
//! surface, and widening is a change to `segment_ok` with a live test per character. Dot
//! segments, and a verb holding `/`, `?` or `#`, must stay refused: no encoding reaches them.
//!
//! Two shapes:
//! - a VERB route (`<object>:<verb>`), checked by [`check_route`]: object segments are
//!   `[A-Za-z0-9._~{}-]` and never a `.` or `..` segment, the verb is `[A-Za-z0-9_-]+` (the
//!   host deploys `[a-z][a-zA-Z0-9]*`);
//! - an object PATH for the data plane, checked by [`check_data_path`]: no `?`, `#` or `:` (the
//!   host splits a `/v1/` path on its last `:`, so each begins a verb facet or a metadata
//!   channel and has a dedicated call), no `%`, `\`, control character or dot segment.
//!
//! The module also holds the route-to-kind lookup over a discovery catalog
//! ([`resolve_route_kind`]), which decides the HTTP method for a route the caller only has as text.

use crate::discovery::VerbKind;

/// What a refusal message points at when the caller supplies no wording of its own: the
/// last-step checks inside [`crate::host::HostClient`] have no caller wording to cite.
pub(crate) const DEFAULT_FACET_HINT: &str = "the dedicated verb and policy calls";

fn segment_ok(segment: &str) -> bool {
    segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-' | '{' | '}'))
}

fn verb_ok(verb: &str) -> bool {
    !verb.is_empty()
        && verb
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn unsafe_route(route: &str, why: &str) -> String {
    format!(
        "the route '{route}' is not addressable safely: {why}. A route here is \
         `<object path>:<verb>` where each object path segment is letters, digits, '.', '_', \
         '-' or '~' (or a {{wildcard}}) and never '.' or '..', and the verb is letters, \
         digits, '_' or '-'; anything else could address a different verb than the one \
         named, so nothing was sent"
    )
}

/// `Err(reason)` when `route` (`<object>:<verb>`, the last `:` splitting the verb as the
/// host does) holds anything the builder will not put in a URL. Pure and total: the shared
/// last line of defence, called by every caller-level check and by `host.rs`.
pub fn check_route(route: &str) -> Result<(), String> {
    let (object, verb) = route.rsplit_once(':').unwrap_or(("", route));
    if !verb_ok(verb) {
        return Err(unsafe_route(
            route,
            &format!("the verb name '{verb}' must be non-empty letters, digits, '_' or '-'"),
        ));
    }
    for segment in object.split('/').filter(|s| !s.is_empty()) {
        if !segment_ok(segment) {
            return Err(unsafe_route(
                route,
                &format!("the object path segment '{segment}' is not allowed"),
            ));
        }
    }
    Ok(())
}

/// The object path with its empty segments dropped (`demo/`, `/demo`, `demo//` are all
/// `demo`, as the host's `split_segments` reads them).
pub fn drop_empty_segments(object: &str) -> String {
    object
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// A refused route, as a typed error so a caller can answer it as the caller's own input
/// problem (a front end can report it as bad input) instead of an internal
/// error.
#[derive(Debug)]
pub struct UnsafeRoute(pub String);

impl std::fmt::Display for UnsafeRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsafeRoute {}

/// The data plane's last-step check (`host.rs`): the URL parser trims leading and trailing
/// whitespace from the whole URL, so an object path (the part before any `?`) that starts or
/// ends with whitespace would address a different object than the one named.
pub(crate) fn check_data_url(path_and_query: &str) -> Result<(), UnsafeRoute> {
    let path = path_and_query.split('?').next().unwrap_or("");
    if path.starts_with(char::is_whitespace) || path.ends_with(char::is_whitespace) {
        return Err(UnsafeRoute(format!(
            "the object path {path:?} starts or ends with whitespace, which the URL layer \
             would trim to a different object; nothing was sent"
        )));
    }
    Ok(())
}

/// The refusal for an object `path` (or `list_objects` `prefix`) the data plane must not
/// carry. A `?`, `#` or `:` (raw or percent-encoded) begins a verb facet or a metadata
/// channel, so the refusal names `hint`, the calls that reach it; `%`, `\`, control
/// characters and dot segments are refused as unaddressable. `field` names the argument in
/// the message.
pub fn check_data_path(field: &str, path: &str, hint: &str) -> Result<(), String> {
    let lower = path.to_ascii_lowercase();
    let facet = path.contains(['?', '#', ':'])
        || ["%3a", "%3f", "%23"].iter().any(|enc| lower.contains(enc));
    if facet {
        return Err(format!(
            "'{field}' ({path:?}) is not a plain object path: '?', '#' and ':' (even \
             percent-encoded) begin a verb facet or a metadata channel, which a plain \
             object path never addresses. Use {hint}"
        ));
    }
    if path.starts_with(char::is_whitespace) || path.ends_with(char::is_whitespace) {
        return Err(format!(
            "'{field}' ({path:?}) starts or ends with whitespace, which the URL layer \
             trims, so it would address a different object than the one named; nothing \
             was sent"
        ));
    }
    let bad_char = path.contains(['%', '\\']) || path.chars().any(char::is_control);
    let dot_segment = path.split('/').any(|s| s == "." || s == "..");
    if bad_char || dot_segment {
        return Err(format!(
            "'{field}' ({path:?}) holds a character or segment that could address a \
             different object than the one named ('%', '\\\\', a control character, a '.' \
             or '..' segment); nothing was sent"
        ));
    }
    Ok(())
}

/// The object path a blob call may address: everything [`check_data_path`] refuses, plus any
/// non-ASCII character (the URL layer percent-encodes it, so the host would see a different
/// spelling than the one the caller checked). Typed as `UnsafeRoute` so a caller can answer
/// it as the caller's own input problem.
pub fn check_blob_path(path: &str, hint: &str) -> Result<(), UnsafeRoute> {
    if let Err(message) = check_data_path("path", path, hint) {
        return Err(UnsafeRoute(message));
    }
    if !path.is_ascii() || path.contains(char::is_whitespace) {
        return Err(UnsafeRoute(format!(
            "'path' ({path:?}) holds a non-ASCII or whitespace character; blob paths are plain \
             ASCII so the host sees the object the caller named; nothing was sent"
        )));
    }
    Ok(())
}

/// One verb of a discovery catalog: which host advertised it, its route text (possibly a
/// `{param}` wildcard template) and whether it is a function or an action.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub host: usize,
    pub route: String,
    pub kind: VerbKind,
    /// The MCP tool wraps the verb input as `{"input": ...}` (ADR-0137 D8).
    pub wrapped_input: bool,
    /// The tool advertises the verb's DECLARED object-rooted `outputSchema` (not an OpenAPI-derived
    /// one), so a non-object body must be a tool error.
    pub declared_output_schema: bool,
}

/// What [`resolve_route_kind`] found for a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteKind {
    /// One kind decides the route.
    Kind(VerbKind),
    /// No exact entry and no wildcard template matches.
    NoMatch,
    /// Two entries that rank equally (the same exact route, or identically shaped templates)
    /// disagree on kind, so the method is not decidable from discovery. Carries both
    /// entries as `(route text, kind)`.
    Conflict {
        first: (String, VerbKind),
        second: (String, VerbKind),
    },
}

impl RouteKind {
    /// The user-facing refusal for a [`RouteKind::Conflict`] on `route`, or `None` for the
    /// other two outcomes.
    pub fn conflict_message(&self, route: &str) -> Option<String> {
        let RouteKind::Conflict { first, second } = self else {
            return None;
        };
        Some(format!(
            "discovery gives '{route}' two different kinds ('{}' as {}, '{}' as {}), so the method \
             cannot be chosen from it; nothing was sent. Pass --get or --post",
            first.0,
            kind_word(first.1),
            second.0,
            kind_word(second.1),
        ))
    }
}

fn kind_word(kind: VerbKind) -> &'static str {
    match kind {
        VerbKind::Function => "function",
        VerbKind::Action => "action",
    }
}

/// Resolve a route to its verb kind on the given host. The lookup is template-aware:
/// `route` may be exactly what discovery advertises (including a wildcard template like
/// `ws/{id}:rowCreate` itself) or a concrete instantiation of one of discovery's wildcard
/// templates (`ws/m11fixture:rowCreate`), the shape a real caller has in hand, since
/// nothing calls a literal `{id}` placeholder. Resolution order:
///
/// 1. Exact `entry.route == route` matches win outright, even over a template that would
///    also structurally match. When they agree on kind that kind is returned; when two
///    exact entries disagree the result is [`RouteKind::Conflict`], never the first one
///    listed.
/// 2. Otherwise, every entry whose route is a wildcard template is tried via
///    [`route_matches_template`] (segment-wise: a `{param}` segment matches any one
///    concrete segment, every other segment and the `:verb` tail must match
///    literally). When several match, the host's precedence picks one: compare the
///    templates segment by segment from the left, and at the first segment where one
///    has a literal and the other a placeholder, the literal wins (`counters/2` beats
///    `counters/{id}`; `ws/1/{id}/{id}` beats `ws/{id}/pages/{id}`). Only that
///    template's `kind` is returned. Identically shaped top templates that disagree on
///    `kind` are a [`RouteKind::Conflict`].
///
/// Discovery's listing order never changes the result. A linear scan over the entries
/// rather than a second route-keyed map: a catalog is rebuilt from scratch on every
/// listing and holds at most a few hundred entries.
pub fn resolve_route_kind<'a>(
    entries: impl IntoIterator<Item = &'a CatalogEntry>,
    host: usize,
    route: &str,
) -> RouteKind {
    match resolve_route_entry(entries, host, route) {
        RouteMatch::Entry(entry) => RouteKind::Kind(entry.kind),
        RouteMatch::NoMatch => RouteKind::NoMatch,
        RouteMatch::Conflict(kind) => kind,
    }
}

/// What [`resolve_route_entry`] found: the entry the host's rules pick, none, or a conflict
/// (carried as the [`RouteKind::Conflict`] it is).
#[derive(Debug)]
pub enum RouteMatch<'a> {
    Entry(&'a CatalogEntry),
    NoMatch,
    Conflict(RouteKind),
}

/// [`resolve_route_kind`]'s rules, returning the winning entry itself.
pub fn resolve_route_entry<'a>(
    entries: impl IntoIterator<Item = &'a CatalogEntry>,
    host: usize,
    route: &str,
) -> RouteMatch<'a> {
    let pair = |a: &CatalogEntry, b: &CatalogEntry| {
        RouteMatch::Conflict(RouteKind::Conflict {
            first: (a.route.clone(), a.kind),
            second: (b.route.clone(), b.kind),
        })
    };
    let mut exact: Option<&CatalogEntry> = None;
    let mut exact_conflict: Option<&CatalogEntry> = None;
    let mut best: Option<&CatalogEntry> = None;
    // An identically shaped match for `best` that disagrees on kind.
    let mut tied: Option<&CatalogEntry> = None;
    for entry in entries.into_iter().filter(|entry| entry.host == host) {
        if entry.route == route {
            match exact {
                None => exact = Some(entry),
                Some(cur) if cur.kind != entry.kind => exact_conflict = Some(entry),
                Some(_) => {}
            }
            continue;
        }
        if exact.is_some() || !route_matches_template(route, &entry.route) {
            continue;
        }
        match best {
            Some(cur) if template_outranks(&cur.route, &entry.route) => {}
            Some(cur) if !template_outranks(&entry.route, &cur.route) => {
                if entry.kind != cur.kind {
                    tied = Some(entry);
                }
            }
            _ => {
                best = Some(entry);
                tied = None;
            }
        }
    }
    if let Some(exact) = exact {
        return match exact_conflict {
            Some(other) => pair(exact, other),
            None => RouteMatch::Entry(exact),
        };
    }
    match (best, tied) {
        (Some(cur), Some(other)) => pair(cur, other),
        (Some(cur), None) => RouteMatch::Entry(cur),
        _ => RouteMatch::NoMatch,
    }
}

/// Whether template `a` outranks template `b` (both already known to match one concrete
/// route, so same length): at the first segment where exactly one is a literal, that one
/// wins. Identical shapes do not outrank each other.
pub(crate) fn template_outranks(a: &str, b: &str) -> bool {
    let (a_segs, _) = route_segments(a);
    let (b_segs, _) = route_segments(b);
    for (x, y) in a_segs.iter().zip(b_segs.iter()) {
        match (is_param_segment(x), is_param_segment(y)) {
            (false, true) => return true,
            (true, false) => return false,
            _ => {}
        }
    }
    false
}

/// Split a REST:ACT route into its object segments and verb name (draft §Addressing:
/// `<object>:<verb>`, where `<object>` may itself contain `/` and is empty for an
/// unbound verb like `:bulkImport`; the verb name itself never contains `:` or `/`, so
/// the split is on the LAST `:`). Shared by [`route_matches_template`]'s two route
/// arguments — both a concrete route and a wildcard template split the same way.
pub fn route_segments(route: &str) -> (Vec<&str>, &str) {
    let (object, verb) = route.rsplit_once(':').unwrap_or((route, ""));
    let segments = if object.is_empty() {
        Vec::new()
    } else {
        object.split('/').collect()
    };
    (segments, verb)
}

/// Whether `segment` is a wildcard placeholder (`{id}`, `{tableId}`, ...) — the brace
/// syntax discovery documents and `openapi.rs`'s `SchemaIndex` both already use for a
/// bound verb's templated object segment (see `openapi.rs`'s module doc). A bare `{}`
/// (no name) is deliberately NOT treated as a placeholder — it can only ever match a
/// concrete segment that is *itself* the literal text `{}`.
pub fn is_param_segment(segment: &str) -> bool {
    segment.len() > 2 && segment.starts_with('{') && segment.ends_with('}')
}

/// Whether `concrete` is a valid instantiation of `candidate` — same segment count,
/// identical `:verb` tail, and each of `candidate`'s segments either matches `concrete`'s
/// same-position segment literally or is a `{param}` placeholder (which matches any
/// single concrete segment, never zero or more than one — REST:ACT routes have no
/// path-spanning wildcard). `candidate` need not actually contain a placeholder: when it
/// doesn't, this degrades to plain route equality, so callers may pass any catalog entry
/// here uniformly without checking for `{` first.
pub fn route_matches_template(concrete: &str, candidate: &str) -> bool {
    let (concrete_segs, concrete_verb) = route_segments(concrete);
    let (candidate_segs, candidate_verb) = route_segments(candidate);
    if concrete_verb != candidate_verb || concrete_segs.len() != candidate_segs.len() {
        return false;
    }
    concrete_segs
        .iter()
        .zip(candidate_segs.iter())
        .all(|(c, t)| is_param_segment(t) || c == t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_routes_pass() {
        for r in [
            "demo:shout",
            "ws/a.b:rowCreate",
            "my-app/x_y:doIt",
            "things/{id}:inc",
            ":bulkPing",
            "noColon",
            "demo//x/:v",
        ] {
            assert!(check_route(r).is_ok(), "{r}");
        }
    }

    #[test]
    fn unsafe_routes_are_refused() {
        for r in [
            "a%2Fb:pol",
            "a\\b:pol",
            "a?b:pol",
            "a#b:pol",
            "demo/./demo:pol",
            "demo/../demo:pol",
            "..:pol",
            ".:pol",
            "demo:pol?x",
            "demo:pol#x",
            "demo:pol/policy",
            "demo:",
            "demo:a b",
            "de mo:v",
        ] {
            assert!(check_route(r).is_err(), "{r}");
        }
    }

    #[test]
    fn data_path_refuses_facets_and_unsafe_characters() {
        for p in [
            "a?b", "a#b", "a:b", "a%3Ab", "a%3fb", "a%23b", "a%2Fb", "a\\b", "a/../b", "a/./b",
            "a\nb",
        ] {
            assert!(
                check_data_path("path", p, DEFAULT_FACET_HINT).is_err(),
                "{p}"
            );
        }
        for p in ["ws/a/b", "ws/a.b/c-d_e", "library/book/1", "a", "ws/"] {
            assert!(
                check_data_path("path", p, DEFAULT_FACET_HINT).is_ok(),
                "{p}"
            );
        }
    }
}
