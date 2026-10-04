//! The ONE safe route/URL builder (DESIGN.md D24).
//!
//! Every tool that puts an object path or a verb route into a URL goes through this module,
//! and `host.rs` re-checks at the last step (`HostClient::verb_url` for verb routes,
//! `check_data_url` for the data plane's whitespace trim), so a path that skips a tool-level
//! check still cannot reach the wire. Why: a route is text the model supplies, and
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
//! - a VERB route (`<object>:<verb>`), checked by [`check_route`] / [`verb_route`] /
//!   [`invoke_route`]: object segments are `[A-Za-z0-9._~{}-]` and never a `.` or `..`
//!   segment, the verb is `[A-Za-z0-9_-]+` (the host deploys `[a-z][a-zA-Z0-9]*`);
//! - an object PATH for the data plane, checked by [`data_path`]: no `?`, `#` or `:` (the
//!   host splits a `/v1/` path on its last `:`, so each begins a verb facet or a metadata
//!   channel and has a dedicated tool), no `%`, `\`, control character or dot segment.

use rmcp::ErrorData as McpError;

/// The verb-property facets a route suffix can name.
const VERB_FACETS: [&str; 6] = ["meta", "code", "history", "policy", "props", "rollback"];

/// What the model should use instead of a facet-shaped path or route.
const DEDICATED_TOOLS: &str = "get_verb (descriptor, source, policy), verb_history, \
     rollback_verb, set_verb_policy, set_verb_props, deploy_verb, delete_verb or invoke_verb \
     for a verb, and get_policy for an object's access policy";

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
/// last line of defence, called by every tool-level check and by `host.rs`.
pub(crate) fn check_route(route: &str) -> Result<(), String> {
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
fn drop_empty_segments(object: &str) -> String {
    object
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// The validated route for a tool's `object` + `verb` arguments: `<object>:<verb>` with the
/// object's empty segments dropped. `invalid_params` (nothing sent) for anything
/// [`check_route`] refuses.
pub(crate) fn verb_route(object: &str, verb: &str) -> Result<String, McpError> {
    let route = format!("{}:{verb}", drop_empty_segments(object));
    check_route(&route).map_err(|why| McpError::invalid_params(why, None))?;
    Ok(route)
}

/// The validated route for `invoke_verb`'s single `route` argument. A route ending in a verb
/// facet (`demo:shout/policy`) is refused naming the dedicated tools: `invoke_verb` invokes,
/// it never reaches a verb's code, policy, props, history or rollback.
pub(crate) fn invoke_route(route: &str) -> Result<String, McpError> {
    if let Some((before, tail)) = route.rsplit_once('/') {
        if VERB_FACETS.contains(&tail) && before.contains(':') {
            return Err(McpError::invalid_params(
                format!(
                    "'{route}' ends in the '/{tail}' verb facet, which invoke_verb does not \
                     reach: invoke_verb only invokes a verb. Use {DEDICATED_TOOLS}"
                ),
                None,
            ));
        }
    }
    let (object, verb) = route.rsplit_once(':').unwrap_or(("", route));
    verb_route(object, verb)
}

/// A refused route, as a typed error so `tools::host_failure` can answer it with a tool
/// error (the model can read it) instead of a JSON-RPC internal error.
#[derive(Debug)]
pub(crate) struct UnsafeRoute(pub String);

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
/// channel, so the refusal names the tool that reaches it; `%`, `\`, control characters and
/// dot segments are refused as unaddressable. `field` names the argument in the message.
pub(crate) fn data_path(field: &str, path: &str) -> Result<(), McpError> {
    let lower = path.to_ascii_lowercase();
    let facet = path.contains(['?', '#', ':'])
        || ["%3a", "%3f", "%23"].iter().any(|enc| lower.contains(enc));
    if facet {
        return Err(McpError::invalid_params(
            format!(
                "'{field}' ({path:?}) is not a plain object path: '?', '#' and ':' (even \
                 percent-encoded) begin a verb facet or a metadata channel, which the object \
                 tools never address. Use {DEDICATED_TOOLS}"
            ),
            None,
        ));
    }
    if path.starts_with(char::is_whitespace) || path.ends_with(char::is_whitespace) {
        return Err(McpError::invalid_params(
            format!(
                "'{field}' ({path:?}) starts or ends with whitespace, which the URL layer \
                 trims, so it would address a different object than the one named; nothing \
                 was sent"
            ),
            None,
        ));
    }
    let bad_char = path.contains(['%', '\\']) || path.chars().any(char::is_control);
    let dot_segment = path.split('/').any(|s| s == "." || s == "..");
    if bad_char || dot_segment {
        return Err(McpError::invalid_params(
            format!(
                "'{field}' ({path:?}) holds a character or segment that could address a \
                 different object than the one named ('%', '\\\\', a control character, a '.' \
                 or '..' segment); nothing was sent"
            ),
            None,
        ));
    }
    Ok(())
}

/// The object path a blob tool may address: everything `data_path` refuses, plus any non-ASCII
/// character (the URL layer percent-encodes it, so the host would see a different spelling
/// than the one the caller checked). Typed as `UnsafeRoute` so `tools::host_failure` answers
/// it with a tool error.
pub(crate) fn check_blob_path(path: &str) -> Result<(), UnsafeRoute> {
    if let Err(err) = data_path("path", path) {
        return Err(UnsafeRoute(err.message.to_string()));
    }
    if !path.is_ascii() || path.contains(char::is_whitespace) {
        return Err(UnsafeRoute(format!(
            "'path' ({path:?}) holds a non-ASCII or whitespace character; blob paths are plain \
             ASCII so the host sees the object the caller named; nothing was sent"
        )));
    }
    Ok(())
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
    fn verb_route_drops_empty_segments_and_refuses_a_colon_in_the_object() {
        assert_eq!(
            verb_route("/demo//x/", "v").ok().as_deref(),
            Some("demo/x:v")
        );
        assert!(verb_route("a:b", "v").is_err());
        assert!(verb_route("demo", "v/policy").is_err());
    }

    #[test]
    fn invoke_route_names_the_dedicated_tools_for_a_facet_suffix() {
        for facet in VERB_FACETS {
            let err = invoke_route(&format!("demo:shout/{facet}")).unwrap_err();
            assert!(err.message.contains("get_verb"), "{facet}: {}", err.message);
        }
        // an object NAMED like a facet is not a facet suffix
        assert!(invoke_route("demo/policy:shout").is_ok());
        assert!(invoke_route("policy").is_ok());
    }

    #[test]
    fn data_path_refuses_facets_and_unsafe_characters() {
        for p in [
            "a?b", "a#b", "a:b", "a%3Ab", "a%3fb", "a%23b", "a%2Fb", "a\\b", "a/../b", "a/./b",
            "a\nb",
        ] {
            assert!(data_path("path", p).is_err(), "{p}");
        }
        for p in ["ws/a/b", "ws/a.b/c-d_e", "library/book/1", "a", "ws/"] {
            assert!(data_path("path", p).is_ok(), "{p}");
        }
    }
}
