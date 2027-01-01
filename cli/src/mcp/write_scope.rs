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

/// Every built-in tool and its class. A discovered verb's tool is `Send` (`GET`/`POST /act/<obj>:<verb>`).
const CLASSES: &[(&str, Class)] = &[
    (tools::CALL_FUNCTION_TOOL_NAME, Class::Send),
    (tools::CALL_ACTION_TOOL_NAME, Class::Send),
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
    (admin::GET_VERB_ACCESS, Class::Plain),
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

/// The resource methods, in the same table as the tools: listing is `GET /act`, which takes no scope; a read is
/// classed by the shape of its route, see [`resource_read_class`].
const RESOURCE_METHODS: &[(&str, Class)] = &[("resources/list", Class::Plain), ("resources/read", Class::Send)];

/// The class of an MCP resource method.
pub fn resource_method_class(method: &str) -> Option<Class> {
    RESOURCE_METHODS.iter().find(|(m, _)| *m == method).map(|(_, c)| *c)
}

/// The class of a `resources/read`, judged on the path the request will carry after URL normalisation and one decode.
/// `Plain` only for a provable `<obj>:<verb>/<property>`; anything else is `Send`, so a misjudgement costs a host `400`,
/// never an unscoped request (ADR-0203, `spec/decisions/0203-bridge-applies-write-scope-to-every-call.md`).
pub fn resource_read_class(base_url: &str, path_and_query: &str) -> Class {
    let send = resource_method_class("resources/read").unwrap_or(Class::Send);
    let (Ok(base), Ok(url)) = (
        reqwest::Url::parse(base_url),
        reqwest::Url::parse(&format!("{}/act/{path_and_query}", base_url.trim_end_matches('/'))),
    ) else {
        return send;
    };
    let prefix = format!("{}/act/", base.path().trim_end_matches('/'));
    let Some(decoded) = url.path().strip_prefix(prefix.as_str()).and_then(restact::cmdargs::percent_decode) else {
        return send;
    };
    // A percent escape could hide a `:` or `/` from this reading but not from the host's decode, so any escape is `Send`.
    if decoded.contains("/:") || url.path().contains('%') {
        return send;
    }
    match decoded.rsplit_once(':') {
        Some((obj, rest)) if !obj.contains(':') && !obj.is_empty() => {
            let mut parts = rest.split('/');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(verb), Some(prop), None) if !verb.is_empty() && !prop.is_empty() => Class::Plain,
                _ => send,
            }
        }
        _ => send,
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

/// Mark `call` a plain read when the table classes the resource method `method` `Plain`.
pub fn apply_resource_class<'a>(call: HostCall<'a>, method: &str) -> HostCall<'a> {
    if resource_method_class(method) == Some(Class::Plain) {
        call.with_plain_read()
    } else {
        call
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
        // ADR-0187 D11: a hook runs under its registrant, outside any request scope.
        tools::DEPLOY_VERB_TOOL_NAME => " A deploy can register lifecycle hooks, which run under their registrant.",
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
    fn a_resource_read_is_classed_by_the_route_the_host_will_see() {
        let base = "http://127.0.0.1:8080";
        let class = |p: &str| resource_read_class(base, p);
        for (path, want) in [
            ("a/b", Class::Send),
            ("a/b?meta=access", Class::Send),
            ("demo:fn", Class::Send),
            ("demo:act/code", Class::Plain),
            ("a/b:act/policy?x=1", Class::Plain),
            ("a%2Fb:act/history", Class::Send),
            // folded by the URL layer: the wire path is an invocation or an object
            ("x:y/../victim/obj:fn", Class::Send),
            ("a:b/../c:d", Class::Send),
            ("a:b/%2e%2e/c", Class::Send),
            ("a:b/%2E%2E/c:d", Class::Send),
            ("a:b/..\\c:d", Class::Send),
            ("a:b/../c", Class::Send),
            // not provably a verb property
            ("a:b:c", Class::Send),
            ("a%3Ab/c", Class::Send),
            ("demo:fn/", Class::Send),
            ("demo:act/code/extra", Class::Send),
            ("demo:act//code", Class::Send),
            ("a/:fn", Class::Send),
            ("a/:fn/code", Class::Send),
            (":v/code", Class::Send),
            ("agent/notes/a?x=:/y", Class::Send),
            ("agent/notes/a#frag", Class::Send),
            ("demo:fn?x=a/b", Class::Send),
            ("demo:fn#a/b", Class::Send),
        ] {
            assert_eq!(class(path), want, "{path}");
        }
        assert_eq!(resource_read_class("not a url", "a:b/c"), Class::Send);
        assert_eq!(resource_method_class("resources/list"), Some(Class::Plain));
        assert_eq!(resource_method_class("resources/read"), Some(Class::Send));
        assert_eq!(resource_read_class("http://h:1/prefix", "a:b/code"), Class::Plain);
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
