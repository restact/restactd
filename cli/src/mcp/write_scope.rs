//! The write scope the bridge puts on its host requests (`RESTACT_MCP_WRITE_SCOPE`, ADR-0187).
//!
//! The host takes `Restact-Write-Scope` only on the object and invocation routes, so each tool has one
//! [`Class`]: its requests carry the scope, go without it (a safe read elsewhere), or are refused
//! because the host cannot bound them. `CLASSES` is the only place that says which; a built-in tool
//! missing from it fails the test below, and the client core refuses a request that is neither scoped
//! nor marked a plain read (`HostClient::with_default_write_scope`).

use restact::cmdargs::{parse_write_scope_wire, WireScope};
use restact::host::HostCall;
use rmcp::model::CallToolResult;

use crate::mcp::admin_tools as admin;
use crate::mcp::foreign::WRITE_SCOPE_FEATURE;
use crate::mcp::tools;

/// The variable that sets the scope.
pub const VARIABLE: &str = "RESTACT_MCP_WRITE_SCOPE";

/// A configured write scope: the Token `none` or 1 to 16 object-path prefixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteScope {
    wire: WireScope,
}

impl WriteScope {
    /// Parse the variable's value. The error names the variable and never the value.
    pub fn parse(raw: &str) -> Result<WriteScope, String> {
        parse_write_scope_wire(raw).map(|wire| WriteScope { wire }).map_err(|why| format!("{VARIABLE} {why}"))
    }

    /// The one serialisation sent: `none`, or the members quoted and joined by `, `.
    pub fn header_value(&self) -> &str {
        match &self.wire {
            WireScope::None => "none",
            WireScope::Prefixes { canonical, .. } => canonical,
        }
    }

    /// Whether an object at `path` lies at or beneath a member.
    fn covers(&self, path: &str) -> bool {
        match &self.wire {
            WireScope::None => false,
            WireScope::Prefixes { members, .. } => {
                let path = restact::route::drop_empty_segments(path);
                members.iter().any(|m| path == *m || path.strip_prefix(m.as_str()).is_some_and(|r| r.starts_with('/')))
            }
        }
    }

    /// The scope for a data write that ADR-0190 would bound to its own path (`own`): the narrower of
    /// that and this one. A path outside every member must not be admitted, so it gets this scope.
    pub fn narrow_object_write(&self, own: String, path: &str) -> String {
        if self.covers(path) {
            own
        } else {
            self.header_value().to_string()
        }
    }

    /// The stderr line that states the scope in force.
    pub fn startup_line(&self) -> String {
        format!("restact mcp: write scope in force on requests that can carry one: {}", self.header_value())
    }
}

/// How a tool's host requests relate to the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// An object or invocation route: the request carries the scope.
    Send,
    /// A safe read on a route the host takes no scope on: sent without it.
    Plain,
    /// An unsafe request on such a route: refused, nothing sent.
    Refuse,
    /// Reads discovery only.
    Local,
}

/// Every built-in tool and its class. A discovered verb's tool is `Send` (`GET`/`POST /v1/<obj>:<verb>`).
const CLASSES: &[(&str, Class)] = &[
    (tools::INVOKE_VERB_TOOL_NAME, Class::Send),
    (tools::PUT_OBJECT_TOOL_NAME, Class::Send),
    (tools::DELETE_OBJECT_TOOL_NAME, Class::Send),
    (tools::GET_OBJECT_TOOL_NAME, Class::Send),
    (admin::GET_PROVENANCE, Class::Send),
    (admin::GET_ACCESS, Class::Send),
    (admin::GET_POLICY, Class::Send),
    (admin::PUT_BLOB, Class::Send),
    (admin::GET_BLOB, Class::Send),
    (tools::LIST_OBJECTS_TOOL_NAME, Class::Plain),
    (admin::GET_VERB, Class::Plain),
    (admin::VERB_HISTORY, Class::Plain),
    (admin::LIST_REGISTRATIONS, Class::Plain),
    (admin::GET_OPERATION, Class::Plain),
    (tools::DEPLOY_VERB_TOOL_NAME, Class::Refuse),
    (tools::DELETE_VERB_TOOL_NAME, Class::Refuse),
    (admin::ROLLBACK_VERB, Class::Refuse),
    (admin::SET_VERB_POLICY, Class::Refuse),
    (admin::SET_VERB_PROPS, Class::Refuse),
    (admin::CREATE_SCHEDULE, Class::Refuse),
    (admin::CREATE_SUBSCRIPTION, Class::Refuse),
    (admin::DELETE_REGISTRATION, Class::Refuse),
    (admin::HOST_FEATURES, Class::Local),
];

/// The class of a built-in tool, or `None` for any other name.
pub fn class_of(name: &str) -> Option<Class> {
    CLASSES.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

/// The class of `name`: a name that is no built-in is a discovered verb's tool.
pub fn tool_class(name: &str) -> Class {
    class_of(name).unwrap_or(Class::Send)
}

/// The resource methods, in the same table as the tools: listing is `GET /v1`, which takes no scope; a read is
/// classed by the shape of its route, see [`resource_read_class`].
const RESOURCE_METHODS: &[(&str, Class)] = &[("resources/list", Class::Plain), ("resources/read", Class::Send)];

/// The class of an MCP resource method.
pub fn resource_method_class(method: &str) -> Option<Class> {
    RESOURCE_METHODS.iter().find(|(m, _)| *m == method).map(|(_, c)| *c)
}

/// The class of one `resources/read` of `path_and_query` (what follows `/v1/`): an object (with or without `?meta`)
/// or an invocation `<obj>:<verb>` is `Send`; a verb property `<obj>:<verb>/<property>` is a route the host
/// refuses the field on, so `Plain`.
pub fn resource_read_class(path_and_query: &str) -> Class {
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    match path.split_once(':') {
        Some((_, after)) if after.contains('/') => Class::Plain,
        _ => resource_method_class("resources/read").unwrap_or(Class::Send),
    }
}

/// The warning for an answer that did not echo the `sent` scope.
pub fn unconfirmed_text(sent: &str) -> String {
    format!(
        "Warning: the host's answer does not confirm the write scope (no matching Restact-Write-Scope: {sent} \
         echo), so this call may have run without it."
    )
}

/// Append the unconfirmed-echo warning to `result` when `report` holds one.
pub fn add_echo_warning(result: &mut CallToolResult, report: &restact::host::EchoReport) {
    if let Some(sent) = report.unconfirmed() {
        result.content.push(rmcp::model::ContentBlock::text(unconfirmed_text(&sent)));
    }
}

/// Mark `call` a plain read when `name` is classed `Plain`.
pub fn apply_class<'a>(call: HostCall<'a>, name: &str) -> HostCall<'a> {
    if class_of(name) == Some(Class::Plain) {
        call.with_plain_read()
    } else {
        call
    }
}

/// The refusal text for a host that cannot apply the scope.
pub fn missing_feature_text(what: &str, host: &str) -> String {
    format!(
        "'{what}' is refused: {VARIABLE} is set and host '{host}' does not advertise the `{WRITE_SCOPE_FEATURE}` \
         feature, so the host cannot apply the scope. Nothing was sent. Unset {VARIABLE} to call it unbounded"
    )
}

/// The refusal for a host that cannot apply the scope.
pub fn missing_feature(tool: &str, host: &str) -> CallToolResult {
    tools::option_refusal_titled("write scope refused", &missing_feature_text(tool, host))
}

/// What a refused tool's request does beyond changing state, where that is true of it.
fn consequence(tool: &str) -> &'static str {
    match tool {
        admin::CREATE_SCHEDULE | admin::CREATE_SUBSCRIPTION => {
            " A schedule or subscription fires later with no request scope."
        }
        tools::DEPLOY_VERB_TOOL_NAME => {
            " A deploy can register lifecycle hooks, which run under their registrant (ADR-0187 D11)."
        }
        _ => "",
    }
}

/// The refusal for a request on a route the host takes no scope on.
pub fn cannot_bound(tool: &str) -> CallToolResult {
    tools::option_refusal_titled(
        "write scope refused",
        &format!(
            "'{tool}' is refused: {VARIABLE} is set and the host cannot bound this request. It takes no write scope \
             on this route (it refuses the field there rather than accept a bound it has no rule for), so the request \
             would change state outside the scope.{} Nothing was sent. Unset {VARIABLE} to call it",
            consequence(tool)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reserved_tool_name_has_a_class() {
        let unclassified: Vec<_> = tools::reserved_names().into_iter().filter(|n| class_of(n).is_none()).collect();
        assert!(unclassified.is_empty(), "classify these in CLASSES: {unclassified:?}");
        let stale: Vec<_> = CLASSES.iter().map(|(n, _)| *n).filter(|n| !tools::reserved_names().contains(*n)).collect();
        assert!(stale.is_empty(), "classified but not a built-in tool: {stale:?}");
    }

    #[test]
    fn a_resource_read_is_classed_by_its_route() {
        for (path, class) in [
            ("a/b", Class::Send),
            ("a/b?meta=access", Class::Send),
            ("demo:fn", Class::Send),
            ("demo:act/code", Class::Plain),
            ("a/b:act/policy?x=1", Class::Plain),
        ] {
            assert_eq!(resource_read_class(path), class, "{path}");
        }
        assert_eq!(resource_method_class("resources/list"), Some(Class::Plain));
    }

    #[test]
    fn a_refusal_gives_the_tool_specific_consequence_only_where_true() {
        let text = |r: &CallToolResult| format!("{:?}", r.content);
        assert!(text(&cannot_bound("create_schedule")).contains("fires later"));
        assert!(text(&cannot_bound("deploy_verb")).contains("lifecycle hooks"));
        for tool in ["set_verb_policy", "delete_verb", "rollback_verb"] {
            let t = text(&cannot_bound(tool));
            assert!(
                !t.contains("fires later") && !t.contains("lifecycle") && t.contains("cannot bound"),
                "{tool}: {t}"
            );
        }
    }

    #[test]
    fn a_discovered_verb_tool_is_sent() {
        assert_eq!(tool_class("demo__act"), Class::Send);
    }

    #[test]
    fn a_value_is_sent_in_one_canonical_form() {
        let ws = WriteScope::parse("  \"a/b\" ,\"c\"\t").unwrap();
        assert_eq!(ws.header_value(), "\"a/b\", \"c\"");
        assert_eq!(WriteScope::parse(" none ").unwrap().header_value(), "none");
    }

    #[test]
    fn a_write_outside_the_members_gets_the_configured_scope_and_one_inside_its_own_path() {
        let ws = WriteScope::parse("\"agent/notes\"").unwrap();
        let own = |p: &str| crate::mcp::foreign::path_scope(p);
        assert_eq!(ws.narrow_object_write(own("agent/other/x"), "agent/other/x"), "\"agent/notes\"");
        assert_eq!(ws.narrow_object_write(own("agent/notes-x"), "agent/notes-x"), "\"agent/notes\"");
        assert_eq!(ws.narrow_object_write(own("agent/notes/x"), "agent/notes/x"), "\"agent/notes/x\"");
        assert_eq!(ws.narrow_object_write(own("agent/notes"), "agent/notes"), "\"agent/notes\"");
        let none = WriteScope::parse("none").unwrap();
        assert_eq!(none.narrow_object_write(own("a/b"), "a/b"), "none");
    }

    #[test]
    fn a_bad_value_names_the_variable_not_the_value() {
        let msg = WriteScope::parse("\"a/../secret\"").unwrap_err();
        assert!(msg.contains(VARIABLE) && !msg.contains("secret"), "{msg}");
    }
}
