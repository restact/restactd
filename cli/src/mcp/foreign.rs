//! The bridge's gate on another principal's stateful actions (ADR-0190, DESIGN.md D34).
//!
//! A verb runs as its caller, so another principal's action can change whatever the caller may
//! write. The bridge decides from the discovery document it reads for every call: a stateful
//! action the host does not mark as the caller's own runs with `Restact-Write-Scope: none`, or is
//! refused where the host cannot honour the scope.

use std::collections::HashSet;

use restact::discovery::VerbKind;
use restact::route::{resolve_route_entry, CatalogEntry, RouteMatch};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::Value;

use crate::mcp::tools::HostDiscovery;

/// `RESTACT_MCP_FOREIGN_ACTIONS`: what the bridge does with a stateful action it cannot show is the
/// caller's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignActions {
    Refuse,
    ReadOnly,
    Allow,
}

/// The variable that sets [`ForeignActions`].
pub const VARIABLE: &str = "RESTACT_MCP_FOREIGN_ACTIONS";

impl ForeignActions {
    /// Parse the variable's value; the error names the variable and never the value.
    pub fn parse(raw: &str) -> Result<ForeignActions, String> {
        match raw {
            "refuse" => Ok(ForeignActions::Refuse),
            "read-only" => Ok(ForeignActions::ReadOnly),
            "allow" => Ok(ForeignActions::Allow),
            _ => Err(format!("{VARIABLE} must be one of refuse, read-only or allow")),
        }
    }
}

#[cfg(test)]
pub use restact::host::WRITE_SCOPE_HEADER;
/// The discovery feature token of the invocation write scope.
pub const WRITE_SCOPE_FEATURE: &str = "invocation-write-scope";
/// The per-route boolean on a discovery verb entry: the caller's own verb.
pub const OWNED_MEMBER: &str = "ownedByCaller";
/// The feature token that advertises [`OWNED_MEMBER`].
pub const OWNED_FEATURE: &str = "verb-owned-by-caller";

/// The scope that allows no writes.
pub const SCOPE_NONE: &str = "none";

const INERT: &[&str] = &["host", "identity", "request", "response"];
const INTERFACE_PREFIX: &str = "rest-act:plugin/";

/// Whether a verb descriptor's capabilities reach nothing stateful: its interfaces, version
/// stripped, are a subset of `rest-act:plugin/` host, identity, request and response. No
/// capabilities, or an unknown interface, is stateful.
#[cfg(test)]
pub fn is_inert(verb: &Value) -> bool {
    inert_capabilities(verb.get("capabilities"))
}

pub(crate) fn inert_capabilities(capabilities: Option<&Value>) -> bool {
    let Some(interfaces) = capabilities.and_then(|c| c.get("interfaces")).and_then(Value::as_array) else {
        return false;
    };
    interfaces.iter().all(|i| {
        i.as_str()
            .and_then(|s| s.strip_prefix(INTERFACE_PREFIX))
            .map(|s| s.split('@').next().unwrap_or(s))
            .is_some_and(|name| INERT.contains(&name))
    })
}

/// One listed route as the gate reads it.
#[derive(Debug, Clone)]
struct Route {
    entry: CatalogEntry,
    owned: bool,
    /// The verb imports `compose` or declares a call graph: its callees resolve at call time and
    /// can be another principal's shadow, so it is not provably the caller's whatever the marker.
    composes: bool,
    inert: bool,
    runs_as_owner: bool,
}

impl Route {
    /// The one predicate that decides "the caller's own".
    fn provably_own(&self) -> bool {
        self.owned && !self.composes
    }
}

fn composes(capabilities: Option<&Value>, call_graph: Option<&Value>) -> bool {
    let imports = capabilities.and_then(|c| c.get("interfaces")).and_then(Value::as_array).is_some_and(|i| {
        i.iter().any(|x| {
            x.as_str()
                .and_then(|s| s.strip_prefix(INTERFACE_PREFIX))
                .is_some_and(|s| s.split('@').next() == Some("compose"))
        })
    });
    let graph = match call_graph {
        None | Some(Value::Null) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(_) => true,
    };
    imports || graph
}

/// A key equal for entries the host ranks equally: parameter names do not matter.
fn shape(route: &str) -> (Vec<String>, String) {
    let (segments, verb) = restact::route::route_segments(route);
    let segs = segments
        .iter()
        .map(|s| if restact::route::is_param_segment(s) { "{}".to_string() } else { (*s).to_string() })
        .collect();
    (segs, verb.to_string())
}

/// What the gate knows of each host's listing for the caller that fetched it.
#[derive(Debug, Default, Clone)]
pub struct ForeignIndex {
    routes: Vec<Route>,
    scope_hosts: HashSet<usize>,
}

/// Whose a route is, as far as the listing shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// A function or an inert action: nothing a scope would bound.
    Free,
    /// The listing marks it the caller's own.
    Own,
    /// Not provably the caller's. `runs_as_owner` is the verb's `runsAs: owner`.
    Foreign { runs_as_owner: bool },
}

impl ForeignIndex {
    pub fn from_docs(docs: &[HostDiscovery]) -> ForeignIndex {
        let mut index = ForeignIndex::default();
        for hd in docs {
            let features = &hd.doc.service;
            if features.has_feature(WRITE_SCOPE_FEATURE) {
                index.scope_hosts.insert(hd.host);
            }
            // An unadvertised marker is absent: every route is then not provably the caller's.
            let marker = features.has_feature(OWNED_FEATURE);
            for e in &hd.doc.verbs {
                index.routes.push(Route {
                    entry: CatalogEntry {
                        host: hd.host,
                        route: e.route.clone(),
                        kind: e.verb.kind,
                        wrapped_input: false,
                        declared_output_schema: false,
                    },
                    owned: marker && e.extra.get(OWNED_MEMBER).and_then(Value::as_bool) == Some(true),
                    composes: composes(e.verb.capabilities.as_ref(), e.verb.call_graph.as_ref()),
                    inert: inert_capabilities(e.verb.capabilities.as_ref()),
                    runs_as_owner: e.verb.runs_as.as_deref() == Some("owner"),
                });
            }
        }
        index
    }

    /// Whether the host advertised `invocation-write-scope`.
    pub fn has_scope(&self, host: usize) -> bool {
        self.scope_hosts.contains(&host)
    }

    /// The verdict on the concrete `route`, matched the way the host matches it. `kind` is what
    /// the caller knows of an unlisted route: a function is never gated.
    pub fn verdict(&self, host: usize, route: &str, kind: Option<VerbKind>) -> Verdict {
        self.listed_verdict(host, route).unwrap_or(match kind {
            Some(VerbKind::Function) => Verdict::Free,
            _ => Verdict::Foreign { runs_as_owner: false },
        })
    }

    /// The verdict on the listing entry that serves `route`, or `None` when none does (or two
    /// disagree on kind): an inherited or unlisted route.
    pub fn listed_verdict(&self, host: usize, route: &str) -> Option<Verdict> {
        // The host decodes percent-encoding before it matches; the bridge does not, so such a route
        // selects nothing here rather than a different entry than the host's.
        if route.contains('%') {
            return None;
        }
        // The host drops empty segments (`notes/:go` is `notes:go`, `a//b` is `a/b`) and the bridge
        // does not, so a template could match here what the host resolves to another entry.
        if let Some((object, _)) = route.rsplit_once(':') {
            if !object.is_empty() && object.split('/').any(str::is_empty) {
                return None;
            }
        }
        let RouteMatch::Entry(entry) = resolve_route_entry(self.routes.iter().map(|r| &r.entry), host, route) else {
            return None;
        };
        let r = self.routes.iter().find(|r| std::ptr::eq(&r.entry, entry))?;
        // Two entries the host ranks equally (a duplicate route) leave the owner unknown.
        let key = shape(&r.entry.route);
        let tied = self
            .routes
            .iter()
            .filter(|o| {
                o.entry.host == host
                    && (o.entry.route == route || restact::route::route_matches_template(route, &o.entry.route))
                    && shape(&o.entry.route) == key
            })
            .count();
        if tied > 1 {
            return None;
        }
        Some(if r.entry.kind == VerbKind::Function || r.inert {
            Verdict::Free
        } else if r.provably_own() {
            Verdict::Own
        } else {
            Verdict::Foreign { runs_as_owner: r.runs_as_owner }
        })
    }
}

/// What a gated call does.
#[derive(Debug)]
pub enum Decision {
    Run,
    Scoped(String),
    Refuse(String),
}

/// The decision for a call on an action `route`; `has_bearer` is whether the call carries one.
pub fn decide(
    mode: ForeignActions,
    index: &ForeignIndex,
    host: usize,
    host_name: &str,
    route: &str,
    kind: VerbKind,
    has_bearer: bool,
) -> Decision {
    if mode == ForeignActions::Allow || kind != VerbKind::Action || !has_bearer {
        return Decision::Run;
    }
    let runs_as_owner = match index.verdict(host, route, Some(kind)) {
        Verdict::Free | Verdict::Own => return Decision::Run,
        Verdict::Foreign { runs_as_owner } => runs_as_owner,
    };
    match mode {
        ForeignActions::Refuse => Decision::Refuse(format!(
            "'{route}' is another principal's action, or not provably yours, and {VARIABLE}=refuse \
             does not run it. Nothing was sent. Set {VARIABLE}=read-only to run it with no write \
             access, or allow to run it as before"
        )),
        _ if !index.has_scope(host) => Decision::Refuse(format!(
            "'{route}' is another principal's action, or not provably yours, and {VARIABLE}=read-only \
             runs it with no write access, which needs the host's `{WRITE_SCOPE_FEATURE}` feature; \
             host '{host_name}' does not advertise it. Nothing was sent. Set {VARIABLE}=allow to run \
             it as before"
        )),
        _ if runs_as_owner => Decision::Refuse(format!(
            "'{route}' is another principal's action that runs as its owner, and the host refuses \
             it under a write scope; {VARIABLE}=read-only does not run it. Nothing was sent"
        )),
        _ => Decision::Scoped(SCOPE_NONE.to_string()),
    }
}

/// The refusal as a tool error.
pub fn refusal(message: String) -> CallToolResult {
    crate::mcp::tools::option_refusal_titled("foreign action refused", &message)
}

/// The line a read-only listing opens a foreign action's description with.
pub const LISTING_NOTE: &str = "Another principal's action: the bridge runs it with no write access \
(Restact-Write-Scope: none), so it can read and return a value but its writes are refused.";

/// After a call that sent `sent` as its write scope: a warning when the answer lacks that echo, and, when
/// ADR-0190 alone chose `none`, a note on a `403`.
pub fn scope_note(invocation: &restact::host::Invocation, sent: &str, from_foreign_actions: bool) -> Option<String> {
    use restact::host::Invocation;
    match invocation {
        Invocation::Ok { write_scope, .. } => {
            let confirmed = write_scope.as_deref().is_some_and(|v| v.trim().eq_ignore_ascii_case(sent));
            (!confirmed).then(|| {
                format!(
                    "Warning: the host's answer does not confirm the write scope (no Restact-Write-Scope: {sent} \
                     echo), so this call may have run without it."
                )
            })
        }
        Invocation::Problem(p) if p.status == Some(403) && from_foreign_actions => Some(format!(
            "This call ran with Restact-Write-Scope: none, because the verb is another principal's \
             ({VARIABLE}). The refusal may be the scope; set {VARIABLE}=allow to run it unscoped."
        )),
        Invocation::Problem(_) => None,
    }
}

/// Append `note` to a tool result's text.
pub fn append_note(result: &mut CallToolResult, note: String) {
    result.content.push(ContentBlock::text(note));
}

/// A Structured Fields String of `path`, the scope that allows writing only that object. The member
/// is the path with its empty segments dropped, the form the draft's grammar accepts.
pub fn path_scope(path: &str) -> String {
    let path = restact::route::drop_empty_segments(path);
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Whether the bridge scopes an object write to its own path, runs it as is, or refuses it. A data
/// request names no verb, so on a host with `invocation-write-scope` the scope is always sent;
/// without it, the accessor (`:update` or `:delete`) its path would resolve to decides.
pub fn decide_object_write(
    mode: ForeignActions,
    index: &ForeignIndex,
    host: usize,
    host_name: &str,
    path: &str,
    accessor: &str,
    has_bearer: bool,
) -> Decision {
    if mode == ForeignActions::Allow || !has_bearer {
        return Decision::Run;
    }
    let scope = index.has_scope(host);
    let foreign = matches!(index.listed_verdict(host, &format!("{path}:{accessor}")), Some(Verdict::Foreign { .. }));
    if scope && !(foreign && mode == ForeignActions::Refuse) {
        return Decision::Scoped(path_scope(path));
    }
    if !foreign {
        return Decision::Run;
    }
    let why = if scope {
        String::new()
    } else {
        format!(" here, because host '{host_name}' does not advertise `{WRITE_SCOPE_FEATURE}`")
    };
    Decision::Refuse(format!(
        "writing '{path}' would run another principal's `{accessor}` accessor, and {VARIABLE}={} \
         does not run it{why}. Nothing was sent. Set {VARIABLE}=allow to write as before",
        if mode == ForeignActions::Refuse { "refuse" } else { "read-only" },
    ))
}

/// The refusal for registering a verb that is not provably the caller's, or `None`.
pub fn registration_refusal(
    mode: ForeignActions,
    index: &ForeignIndex,
    host: usize,
    target: &str,
    has_bearer: bool,
) -> Option<String> {
    if mode == ForeignActions::Allow || !has_bearer {
        return None;
    }
    match index.verdict(host, target, None) {
        Verdict::Foreign { .. } => Some(format!(
            "'{target}' is another principal's action, or not provably yours, and a registered verb \
             fires later as you with no write scope to bound it, so {VARIABLE}={} does not register it. \
             Nothing was registered. Set {VARIABLE}=allow to register it",
            if mode == ForeignActions::Refuse { "refuse" } else { "read-only" },
        )),
        _ => None,
    }
}

#[cfg(test)]
mod classifier_tests {
    use super::*;
    use serde_json::json;

    fn index(verbs: Vec<Value>) -> ForeignIndex {
        let doc: restact::discovery::DiscoveryDoc = serde_json::from_value(json!({
            "service": {"features": [OWNED_FEATURE, WRITE_SCOPE_FEATURE]},
            "verbs": verbs,
        }))
        .unwrap();
        ForeignIndex::from_docs(&[HostDiscovery { host: 0, name: "default", doc: &doc, schemas: None }])
    }

    fn entry(route: &str, owned: Value) -> Value {
        let mut e = json!({
            "route": route,
            "verb": {"name": "go", "kind": "action", "capabilities": {"interfaces": ["rest-act:plugin/object@0.1.0"]}},
        });
        e[OWNED_MEMBER] = owned;
        e
    }

    fn composing(route: &str, interfaces: Value, call_graph: Option<Value>) -> Value {
        let mut e = json!({
            "route": route,
            OWNED_MEMBER: true,
            "verb": {"name": "go", "kind": "action", "capabilities": {"interfaces": interfaces}},
        });
        if let Some(g) = call_graph {
            e["verb"]["callGraph"] = g;
        }
        e
    }

    const FOREIGN: Verdict = Verdict::Foreign { runs_as_owner: false };

    #[test]
    fn a_route_with_a_percent_encoded_octet_selects_no_entry() {
        let i = index(vec![entry("docs/a1:go", json!(true)), entry("docs/{id}:go", json!(true))]);
        assert_eq!(i.verdict(0, "docs/a1:go", None), Verdict::Own);
        for route in ["docs/a%31:go", "docs/%61%31:go", "docs/a1%3Ago", "docs/a%2F1:go"] {
            assert_eq!(i.listed_verdict(0, route), None, "{route}");
            assert_eq!(i.verdict(0, route, Some(VerbKind::Action)), FOREIGN, "{route}");
        }
    }

    #[test]
    fn a_duplicated_route_is_foreign_even_when_every_copy_is_marked_own() {
        let i = index(vec![entry("docs/a1:go", json!(true)), entry("docs/a1:go", json!(true))]);
        assert_eq!(i.verdict(0, "docs/a1:go", None), FOREIGN);
        let t = index(vec![entry("docs/{id}:go", json!(true)), entry("docs/{x}:go", json!(true))]);
        assert_eq!(t.verdict(0, "docs/a1:go", None), FOREIGN, "identically shaped templates tie");
        let one = index(vec![entry("docs/{id}:go", json!(true)), entry("docs/a1:go", json!(true))]);
        assert_eq!(one.verdict(0, "docs/a1:go", None), Verdict::Own, "an exact entry outranks a template, no tie");
    }

    #[test]
    fn the_marker_counts_only_as_the_json_value_true() {
        for owned in
            [json!("true"), json!(1), json!(null), json!("yes"), json!([true]), json!({"a": true}), json!(false)]
        {
            let i = index(vec![entry("demo:go", owned.clone())]);
            assert_eq!(i.verdict(0, "demo:go", None), FOREIGN, "{owned}");
        }
        let absent = index(vec![json!({"route": "demo:go", "verb": {"name": "go", "kind": "action"}})]);
        assert_eq!(absent.verdict(0, "demo:go", None), FOREIGN);
        assert_eq!(index(vec![entry("demo:go", json!(true))]).verdict(0, "demo:go", None), Verdict::Own);
    }

    #[test]
    fn an_own_action_that_composes_is_not_provably_the_callers() {
        let object = "rest-act:plugin/object@0.1.0";
        let compose = "rest-act:plugin/compose@0.1.0";
        let foreign = [
            composing("a:go", json!([object, compose]), None),
            composing("a:go", json!([object]), Some(json!(["other:fn"]))),
            composing("a:go", json!([object]), Some(json!({"calls": ["other:fn"]}))),
        ];
        for e in foreign {
            assert_eq!(index(vec![e.clone()]).verdict(0, "a:go", None), FOREIGN, "{e}");
        }
        for graph in [None, Some(json!(null)), Some(json!([])), Some(json!({}))] {
            let e = composing("a:go", json!([object]), graph.clone());
            assert_eq!(index(vec![e]).verdict(0, "a:go", None), Verdict::Own, "{graph:?}");
        }
    }

    #[test]
    fn a_route_with_an_empty_object_segment_selects_no_entry() {
        let i = index(vec![
            entry("notes/{id}:go", json!(true)),
            entry("docs/{x}/{y}:go", json!(true)),
            entry("{id}:go", json!(true)),
        ]);
        assert_eq!(i.verdict(0, "notes/a:go", None), Verdict::Own);
        for route in ["notes/:go", "/notes:go", "docs//a1:go", "/:go", "//:go"] {
            assert_eq!(i.listed_verdict(0, route), None, "{route}");
            assert_eq!(i.verdict(0, route, Some(VerbKind::Action)), FOREIGN, "{route}");
        }
    }

    #[test]
    fn a_marker_without_the_advertised_token_is_foreign() {
        let doc: restact::discovery::DiscoveryDoc = serde_json::from_value(json!({
            "service": {"features": [WRITE_SCOPE_FEATURE]},
            "verbs": [entry("demo:go", json!(true))],
        }))
        .unwrap();
        let i = ForeignIndex::from_docs(&[HostDiscovery { host: 0, name: "default", doc: &doc, schemas: None }]);
        assert_eq!(i.verdict(0, "demo:go", None), FOREIGN);
    }

    #[test]
    fn a_scalar_call_graph_counts_as_composing() {
        let object = "rest-act:plugin/object@0.1.0";
        for graph in [json!("other:fn"), json!(true), json!(3)] {
            let e = composing("a:go", json!([object]), Some(graph.clone()));
            assert_eq!(index(vec![e]).verdict(0, "a:go", None), FOREIGN, "{graph}");
        }
    }

    #[test]
    fn a_scope_string_escapes_a_quote_and_a_backslash() {
        assert_eq!(path_scope("a/b"), "\"a/b\"");
        assert_eq!(path_scope("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn a_scope_member_has_no_empty_segment() {
        for (path, member) in [("/docs/a1", "docs/a1"), ("ws/", "ws"), ("a//b", "a/b")] {
            assert_eq!(path_scope(path), format!("\"{member}\""), "{path}");
        }
    }
}
