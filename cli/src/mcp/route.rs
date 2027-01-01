//! The MCP half of the safe route builder (DESIGN.md D24).
//!
//! The rules live in `restact::route` (the client core re-checks them at the last step, so a
//! path that skips a tool-level check still cannot reach the wire). This module adds what is
//! MCP-specific: `invalid_params` errors that name the bridge's dedicated tools, and the
//! generic invokers' facet refusal. Every tool that puts an object path or a verb route in a URL
//! goes through here.

use rmcp::ErrorData as McpError;

use restact::route::{check_data_path, drop_empty_segments};
pub(crate) use restact::route::{check_route, UnsafeRoute};

/// The verb-property facets a route suffix can name.
const VERB_FACETS: [&str; 7] = ["meta", "code", "history", "policy", "props", "rollback", "access"];

/// What the model should use instead of a facet-shaped path or route.
const DEDICATED_TOOLS: &str = "get_verb (descriptor, source, policy), verb_history, \
     get_verb_access (which definition a path runs and whether the caller may run it), \
     rollback_verb, set_verb_policy, set_verb_props, deploy_verb, delete_verb, \
     call_function or call_action \
     for a verb, get_policy for an object's access policy, get_provenance for who changed it and get_access for the caller's own access";

/// The validated route for a tool's `object` + `verb` arguments: `<object>:<verb>` with the
/// object's empty segments dropped. `invalid_params` (nothing sent) for anything
/// [`check_route`] refuses.
pub(crate) fn verb_route(object: &str, verb: &str) -> Result<String, McpError> {
    let route = format!("{}:{verb}", drop_empty_segments(object));
    check_route(&route).map_err(|why| McpError::invalid_params(why, None))?;
    Ok(route)
}

/// The validated route for the single `route` argument of `call_function` and `call_action`. A route ending in a verb
/// facet (`demo:shout/policy`) is refused naming the dedicated tools: these two invoke,
/// it never reaches a verb's code, policy, props, history or rollback.
pub(crate) fn invoke_route(route: &str) -> Result<String, McpError> {
    if let Some((before, tail)) = route.rsplit_once('/') {
        if VERB_FACETS.contains(&tail) && before.contains(':') {
            return Err(McpError::invalid_params(
                format!(
                    "'{route}' ends in the '/{tail}' verb facet, which call_function and \
                     call_action do not reach: they only invoke a verb. Use {DEDICATED_TOOLS}"
                ),
                None,
            ));
        }
    }
    let (object, verb) = route.rsplit_once(':').unwrap_or(("", route));
    verb_route(object, verb)
}

/// The refusal for an object `path` (or `list_objects` `prefix`) the data plane must not
/// carry. A `?`, `#` or `:` (raw or percent-encoded) begins a verb facet or a metadata
/// channel, so the refusal names the tool that reaches it; `%`, `\\`, control characters and
/// dot segments are refused as unaddressable. `field` names the argument in the message.
pub(crate) fn data_path(field: &str, path: &str) -> Result<(), McpError> {
    check_data_path(field, path, DEDICATED_TOOLS).map_err(|message| McpError::invalid_params(message, None))
}

/// The object path a blob tool may address: everything `data_path` refuses, plus any non-ASCII
/// character. Typed as `UnsafeRoute` so `tools::host_failure` answers it with a tool error.
pub(crate) fn check_blob_path(path: &str) -> Result<(), UnsafeRoute> {
    restact::route::check_blob_path(path, DEDICATED_TOOLS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verb_route_drops_empty_segments_and_refuses_a_colon_in_the_object() {
        assert_eq!(verb_route("/demo//x/", "v").ok().as_deref(), Some("demo/x:v"));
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
        for p in ["a?b", "a#b", "a:b", "a%3Ab", "a%3fb", "a%23b", "a%2Fb", "a\\b", "a/../b", "a/./b", "a\nb"] {
            assert!(data_path("path", p).is_err(), "{p}");
        }
        for p in ["ws/a/b", "ws/a.b/c-d_e", "library/book/1", "a", "ws/"] {
            assert!(data_path("path", p).is_ok(), "{p}");
        }
    }
}
