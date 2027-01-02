//! The check-to-document table (D17): every check id with the document of the REST:ACT
//! specification that defines the behaviour it tests, and the section of that document. The
//! printed label is derived from a row (`<slug> §<section>`), and `--profile core` runs the
//! rows whose document is the core. Section titles are headings of the split drafts
//! (`draft-byrd-restact-<doc>-00`) with the anchor and the `(OPTIONAL, feature ...)` marker removed.

use std::collections::HashSet;

/// A document of the specification. No check yet is defined by Connectors. `HttpVerbs` is the HTTP Verbs extension
/// (`draft-byrd-restact-http-verbs-00`) and `Mcp` the Model Context Protocol facet draft (`draft-byrd-restact-mcp-00`).
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Doc {
    Core,
    Objects,
    Events,
    Delegation,
    Connectors,
    Presentation,
    HttpVerbs,
    Mcp,
    /// Behavior of the reference host that no draft defines yet; the section is the feature token.
    Restactd,
}

impl Doc {
    pub fn slug(self) -> &'static str {
        match self {
            Doc::Core => "core",
            Doc::Objects => "objects",
            Doc::Events => "events",
            Doc::Delegation => "delegation",
            Doc::Connectors => "connectors",
            Doc::Presentation => "presentation",
            Doc::HttpVerbs => "http-verbs",
            Doc::Mcp => "mcp",
            Doc::Restactd => "restactd",
        }
    }
}

/// One row of the table.
pub struct CheckDoc {
    pub id: &'static str,
    pub doc: Doc,
    pub section: &'static str,
}

/// The tokens a core-conformant server advertises (the "Core tokens" table of the feature-tokens
/// registry). Under `--profile core` each must be advertised, and a check gated on one runs even
/// when it is not.
pub static CORE_TOKENS: &[&str] = &["query-input"];

/// Which checks a run includes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    /// Every check, each gated on discovery.
    Full,
    /// Only the checks whose defining document is the core.
    Core,
}

impl Profile {
    pub fn includes(self, id: &str) -> bool {
        match self {
            Profile::Full => true,
            Profile::Core => check_doc(id).is_some_and(|r| r.doc == Doc::Core),
        }
    }
}

/// The core tokens `profile` requires that the server did not advertise.
pub fn missing_core_tokens(profile: Profile, advertised: &HashSet<String>) -> Vec<&'static str> {
    match profile {
        Profile::Full => Vec::new(),
        Profile::Core => CORE_TOKENS.iter().copied().filter(|t| !advertised.contains(*t)).collect(),
    }
}

/// Whether a check gated on `token` is skipped as unadvertised. A core token never skips under
/// the core profile: the check runs and fails.
pub fn skips_for_token(profile: Profile, token: &str, advertised: &HashSet<String>) -> bool {
    if profile == Profile::Core && CORE_TOKENS.contains(&token) {
        return false;
    }
    !advertised.contains(token)
}

/// How the report is printed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    /// The human table and summary line.
    Text,
    /// One JSON object per check, one per line (`id`, `result`, `detail`).
    Json,
}

/// Whether the table is coloured: only on a terminal, and not when `NO_COLOR` is set and non-empty
/// (<https://no-color.org>).
pub fn colour(stdout_is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    stdout_is_terminal && no_color.is_none_or(|v| v.is_empty())
}

/// Parse the command line (argv without the program name). The error names the offending text.
pub fn parse_args(args: &[String]) -> Result<(Profile, Format), String> {
    let (mut profile, mut format) = (Profile::Full, Format::Text);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--profile" => match it.next().map(String::as_str) {
                Some("core") => profile = Profile::Core,
                Some(other) => return Err(format!("unknown profile '{other}' (the only profile is 'core')")),
                None => return Err("--profile needs a value (the only profile is 'core')".to_string()),
            },
            "--format" => match it.next().map(String::as_str) {
                Some("text") => format = Format::Text,
                Some("json") => format = Format::Json,
                Some(other) => return Err(format!("unknown format '{other}' (the formats are 'text' and 'json')")),
                None => return Err("--format needs a value ('text' or 'json')".to_string()),
            },
            other => {
                return Err(format!(
                    "unknown argument '{other}' (usage: restact-conformance [--profile core] [--format text|json])"
                ))
            }
        }
    }
    Ok((profile, format))
}

pub fn check_doc(id: &str) -> Option<&'static CheckDoc> {
    CHECK_DOCS.iter().find(|r| r.id == id)
}

/// The label the report prints: `<document slug> §<section>`.
pub fn check_label(id: &str) -> String {
    match check_doc(id) {
        Some(r) => format!("{} §{}", r.doc.slug(), r.section),
        None => "unmapped".to_string(),
    }
}

macro_rules! rows {
    ($($id:literal $doc:ident $sec:literal;)*) => {
        &[$(CheckDoc { id: $id, doc: Doc::$doc, section: $sec }),*]
    };
}

pub static CHECK_DOCS: &[CheckDoc] = rows! {
    "ACL/PROP-MATCHER" Core "Authorization policy";
    "ACL/PROP-MATCHER-LIST" Core "Authorization policy";
    "CORE/CORS-01" Core "Cross-origin scripts";
    "AUTHZ/ANCESTOR-CLAIM" Objects "Object Binding";
    "AUTHZ/ANCESTOR-CLAIM-VERB-FRAME" Objects "Object Binding";
    "AUTHZ/ANCHOR-DELETE" Objects "Prefix-inherited object policy";
    "AUTHZ/ANON-401" Core "Authorization and Identity";
    "AUTHZ/ASYNC-OWNER" Core "Asynchronous Operations";
    "AUTHZ/BADTOKEN-401" Core "Authentication";
    "AUTHZ/BORN-PRIVATE" Core "Verb declaration (deployment profile)";
    "AUTHZ/CAS-NONREADER" Objects "Object Data Access";
    "AUTHZ/UPDATE-NONREADER" Objects "Object Data Access";
    "AUTHZ/UPDATE-COMPARE-ACL" Objects "Object Data Access";
    "AUTHZ/OBJGETMANY-HIDDEN" Objects "Object Data Access";
    "AUTHZ/OBJGETMANY-HIDDEN-PY" Objects "Object Data Access";
    "AUTHZ/CASCADE-FAILCLOSED" Objects "Object Binding";
    "AUTHZ/CASCADE-PARITY" Objects "Object Binding";
    "AUTHZ/CASCADE-REFUSE-PARITY" Objects "Object Binding";
    "AUTHZ/COND-VERB-AUTHZ-FIRST" Objects "Conditional verb management";
    "AUTHZ/COND-VERB-CODE" Objects "Conditional verb management";
    "AUTHZ/COND-VERB-DEPLOY" Objects "Conditional verb management";
    "AUTHZ/COND-VERB-DEPLOY-ABSENT" Objects "Conditional verb management";
    "AUTHZ/COND-VERB-FACETS" Objects "Conditional verb management";
    "AUTHZ/CREATE-ONLY" Objects "Conditional verb management";
    "AUTHZ/DELEG-ACTOR" Delegation "Delegated tokens";
    "AUTHZ/DELEG-ACTOR-NAMED-NOT-BOUND" Delegation "Delegated tokens";
    "AUTHZ/DELEG-ACTOR-NO-MINT" Delegation "Delegated tokens";
    "AUTHZ/DELEG-ACTOR-PY" Delegation "Delegated tokens";
    "AUTHZ/DELEG-BOUND-NOT-FORGEABLE" Delegation "Delegated tokens";
    "AUTHZ/DELEG-CEILING" Delegation "Delegated tokens";
    "AUTHZ/DELEG-CLIENT" Delegation "Client actors";
    "AUTHZ/DELEG-CLIENT-SUBJECT" Delegation "Client actors";
    "AUTHZ/DELEG-ELEVATED-DOOR" Delegation "Delegated tokens";
    "AUTHZ/DELEG-MCP-READONLY" Mcp "Delegated tokens";
    "AUTHZ/DELEG-MCP-REVOKE" Mcp "Delegated tokens";
    "AUTHZ/DELEG-MCP-WRITE" Mcp "Delegated tokens";
    "AUTHZ/DELEG-ELEVATED-DOOR-POLICY" Delegation "Delegated tokens";
    "AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE" Delegation "Delegated tokens";
    "AUTHZ/DELEG-EVENT-ACTOR-FRAMES" Delegation "Delegated tokens";
    "AUTHZ/DELEG-EXCHANGE" Delegation "Delegated tokens";
    "AUTHZ/DELEG-EXCHANGE-MISMATCH" Delegation "Delegated tokens";
    "AUTHZ/DELEG-EXPIRE" Delegation "Delegated tokens";
    "AUTHZ/DELEG-GRANT-ANON" Delegation "Delegated tokens";
    "AUTHZ/DELEG-GRANT-CRUD" Delegation "Delegated tokens";
    "AUTHZ/DELEG-GRANT-NOT-YOURS" Delegation "Delegated tokens";
    "AUTHZ/DELEG-GRANT-SELF-ACTOR" Delegation "Delegated tokens";
    "AUTHZ/DELEG-NO-REDELEGATION" Delegation "Delegated tokens";
    "AUTHZ/DELEG-PREFIXES-REFUSED" Delegation "Delegated tokens";
    "AUTHZ/DELEG-PROVENANCE" Delegation "The provenance facet";
    "AUTHZ/DELEG-READONLY" Delegation "Delegated tokens";
    "AUTHZ/DELEG-REFUSED-SURFACES" Delegation "Delegated tokens";
    "AUTHZ/DELEG-REGISTRATION" Delegation "Delegated tokens";
    "AUTHZ/DELEG-REVOKE" Delegation "Delegated tokens";
    "AUTHZ/DELEG-ROLLBACK-RESTAMP" Delegation "Delegated tokens";
    "AUTHZ/DELEG-SECRET-VALUE" Delegation "Delegated tokens";
    "AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN" Delegation "Delegated tokens";
    "AUTHZ/DELEG-TRACES" Delegation "Delegated tokens";
    "AUTHZ/DELEG-TTL-CLAMP" Delegation "Delegated tokens";
    "AUTHZ/EXEC-PUBLIC" Core "Verb declaration (deployment profile)";
    "AUTHZ/EXEC-STRICT" Core "Verb declaration (deployment profile)";
    "AUTHZ/FRESHKEY-OTHER-403" Objects "Object Binding";
    "AUTHZ/FRESHKEY-WILDCARD-403" Objects "Object Binding";
    "AUTHZ/HOOK-CODE-OWNER-ONLY" Events "Events, Triggers, and Scheduling";
    "AUTHZ/JS-COMPOSE-CALLER" Core "Execution identity";
    "AUTHZ/JS-OTHER-403" Core "Execution identity";
    "AUTHZ/KEEP-ON-REPLACE" Core "Verb declaration (deployment profile)";
    "AUTHZ/MCP-ANON-TOOL-ERROR" Mcp "Model Context Protocol Facet";
    "AUTHZ/MCP-BADTOKEN-401" Mcp "Model Context Protocol Facet";
    "AUTHZ/MCP-OPERATION-OWNER" Mcp "Model Context Protocol Facet";
    "AUTHZ/MCP-SUBTOKEN-REFUSED" Mcp "Model Context Protocol Facet";
    "AUTHZ/DATAPLANE-QUERY" Core "Refusing a caller who may not read";
    "AUTHZ/OBJLIST-FILTER" Objects "Object collection listing";
    "AUTHZ/OBJLIST-PREFIX" Objects "Object collection listing";
    "AUTHZ/NONREADER-PRECONDITION" Core "Refusing a caller who may not read";
    "AUTHZ/OBJPOL-ENFORCE" Core "Authorization policy";
    "AUTHZ/OBJPOL-FOREIGN-LISTS" Core "Authorization policy";
    "AUTHZ/OTHER-403" Core "Authorization and Identity";
    "AUTHZ/OWNER-01" Core "Authorization and Identity";
    "AUTHZ/OWNER-CLIENT-SUBJECT" Core "Ownership is fixed";
    "AUTHZ/OWNER-FIXED-OBJ" Core "Ownership is fixed";
    "AUTHZ/OWNER-FIXED-VERB" Core "Ownership is fixed";
    "AUTHZ/OWNER-GIVER-CODE" Core "Ownership is fixed";
    "AUTHZ/POLICY-NESTED-ANCHOR" Objects "Prefix-inherited object policy";
    "AUTHZ/POLICY-OWNER-ONLY" Core "Authorization policy";
    "AUTHZ/POLICY-READBACK-OWNER" Core "Authorization policy";
    "AUTHZ/OBJPRIVATE-DEFAULT" Core "Authorization policy";
    "AUTHZ/POLICY-REFUSED-FORMS" Core "Authorization policy";
    "AUTHZ/READ-HANDDOWN" Objects "Handing reading down";
    "AUTHZ/READ-HANDDOWN-DELETE" Objects "Handing reading down";
    "AUTHZ/LIST-ONLY" Objects "A separate list permission";
    "AUTHZ/READ-UNLISTED" Objects "A separate list permission";
    "AUTHZ/LIST-HANDDOWN" Objects "A separate list permission";
    "AUTHZ/LIST-REFUSED-FORMS" Objects "A separate list permission";
    "AUTHZ/CREATE-RIGHT-ONLY" Objects "Prefix-inherited object policy";
    "AUTHZ/CREATE-EXACT" Objects "Prefix-inherited object policy";
    "AUTHZ/CREATE-REFUSED-FORMS" Objects "Prefix-inherited object policy";
    "AUTHZ/CREATOR-OWN" Objects "Prefix-inherited object policy";
    "AUTHZ/CREATOR-NOT-OTHERS" Objects "Prefix-inherited object policy";
    "AUTHZ/CREATOR-REFUSED-FORMS" Objects "Prefix-inherited object policy";
    "AUTHZ/CREATOR-NO-VERB" Objects "Prefix-inherited object policy";
    "AUTHZ/VERB-ACCESS" Core "Verb properties (the program itself)";
    "AUTHZ/READ-INHERITED" Objects "Prefix-inherited object policy";
    "AUTHZ/PY-COMPOSE-CALLER" Core "Execution identity";
    "AUTHZ/PY-OTHER-403" Core "Execution identity";
    "AUTHZ/READERS-COMPOSE" Core "Execution identity";
    "AUTHZ/READERS-EXECUTE-LIVE" Core "Authorization policy";
    "AUTHZ/READERS-MATCHER-REFUSED-ELSEWHERE" Core "Authorization policy";
    "AUTHZ/READERS-MATCHER-VERB-POLICY" Core "Authorization policy";
    "AUTHZ/READERS-MGMT-READ" Core "Authorization policy";
    "AUTHZ/READERS-REGISTRATION" Events "Events, Triggers, and Scheduling";
    "AUTHZ/REDEPLOY-GRANTEE" Core "Verb declaration (deployment profile)";
    "AUTHZ/REDEPLOY-MANAGE-403" Core "Verb declaration (deployment profile)";
    "AUTHZ/REDEPLOY-NONGRANTEE-403" Core "Verb declaration (deployment profile)";
    "AUTHZ/REDEPLOY-NONREADER-409" Objects "Refusing a caller who may not read";
    "AUTHZ/ROOT-SCOPE-DEFINE-403" Core "Verbs at Root Scope";
    "AUTHZ/ROOT-SCOPE-REPLACE-403" Core "Verbs at Root Scope";
    "AUTHZ/RUNS-AS-OWNER" Core "Execution identity";
    "AUTHZ/SUBDELIVER-DELETE" Events "Verb subscriptions";
    "AUTHZ/SUBDELIVER-REVOKE" Events "Verb subscriptions";
    "AUTHZ/SUBREG-ATTENUATED" Events "Verb subscriptions";
    "AUTHZ/SUBREG-HIDDEN" Events "Verb subscriptions";
    "AUTHZ/SUBREG-RUNAS" Events "Verb subscriptions";
    "AUTHZ/VND-EXEC" Core "Errors";
    "AUTHZ/VND-EXEC-COMPOSE" Core "Errors";
    "AUTHZ/VND-HIDDEN" Core "Errors";
    "AUTHZ/WRITE-AUTHORITY-OWNER-403" Objects "Object Binding";
    "COMPOSE/CALLS-COMMA" Core "Verb declaration (deployment profile)";
    "COMPOSE/EDGE-KIND" Core "Composition";
    "COMPOSE/PATTERN-RAO" Core "Composition";
    "CONS/ATOMIC-DISCARD" Core "Consistency";
    "CORE/ADDR-01" Core "Addressing";
    "CORE/ADDR-02" Core "Verb Resolution and Inheritance";
    "CORE/ADDR-03" Core "Grammar";
    "CORE/ADDR-04" Core "Grammar";
    "CORE/ADDR-05" Core "Grammar";
    "CORE/ADDR-06" Core "Grammar";
    "CORE/ADDR-07" Core "Grammar";
    "CORE/CALLS-SCHEME-01" Core "Grammar";
    "CORE/PATH-UTF8-01" Core "Grammar";
    "CORE/PATH-UTF8-02" Core "Grammar";
    "CORE/BASE-01" Core "Base URL";
    "CORE/BASE-02" Core "Base URL";
    "CORE/BASE-03" Core "Base URL";
    "CORE/BASE-04" Core "Security Considerations";
    "CORE/CONS-01" Core "Consistency";
    "CORE/DISC-01" Core "Discovery";
    "CORE/DISC-02" Core "Discovery";
    "CORE/DISC-03" Core "Discovery";
    "CORE/DISC-04" Core "Discovery";
    "CORE/ERR-01" Core "Errors";
    "CORE/FNCOND-01" Core "Verb invocation (the bare verb)";
    "OPT/COMPUTE" Core "Resource Limits";
    "OPT/COMPUTE-TREE" Core "Resource Limits";
    "CORE/LIM-01" Core "Resource Limits";
    "CORE/LIM-02" Core "Resource Limits";
    "CORE/LIM-04" Core "Resource Limits";
    "CORE/LIM-05" Core "Resource Limits";
    "CORE/COMPLIMIT-TOKEN" Core "Composition";
    "CORE/META-ENTRY" Core "Verb properties (the program itself)";
    "CORE/METH-01" Core "HTTP Method Semantics";
    "CORE/METH-02" Core "HTTP Method Semantics";
    "CORE/METH-03" Core "HTTP Method Semantics";
    "CORE/QUERY-01" Core "HTTP Method Semantics";
    "CORE/QUERY-02" Core "HTTP Method Semantics";
    "CORE/QUERY-03" Core "HTTP Method Semantics";
    "CORE/QUERY-04" Core "HTTP Method Semantics";
    "CORE/METH-04" Core "HTTP Method Semantics";
    "CORE/METH-05" Core "HTTP Method Semantics";
    "CORE/METH-06" Core "HTTP Method Semantics";
    "CORE/METH-08" Core "HTTP Method Semantics";
    "CORE/METH-09" Core "Verb invocation (the bare verb)";
    "CORE/QINPUT-01" Core "Verb invocation (the bare verb)";
    "CORE/QINPUT-02" Core "Verb invocation (the bare verb)";
    "CORE/RES-01" Core "Verb Resolution and Inheritance";
    "CORE/RES-02" Core "Verb Resolution and Inheritance";
    "CORE/WILDCARD-NAME-01" Core "Grammar";
    "OPT/WILDCARD-PROP-01" Core "Grammar";
    "CORE/RES-03" Core "Verb Resolution and Inheritance";
    "CORE/RES-04" Core "Verb Resolution and Inheritance";
    "CORE/RES-05" Core "Verb Resolution and Inheritance";
    "CORE/RESERVED-DELEG-AUD-01" Core "Extension specifications";
    "CORE/RESERVED-READSET-01" Core "Extension specifications";
    "CORE/VPROP-HEAD" Core "Verb properties (the program itself)";
    "CORE/VPROP-QUERY" Core "Verb properties (the program itself)";
    "DISC/IDENTITY-CONSISTENCY" Core "Caller Identity";
    "DISC/REFERENCE-DEPLOYMENT" Core "Verb declaration (deployment profile)";
    "DISC/VERB-SUB-READ-GATE" Events "Verb subscriptions";
    "DISCOVERY/BADTOKEN-401" Core "Discovery";
    "DISCOVERY/EXEC-ONLY" Core "Discovery";
    "DISCOVERY/FILTERED" Core "Discovery";
    "DISCOVERY/HIDDEN-INVOKE-403" Core "Discovery";
    "DISCOVERY/READERS" Core "Discovery";
    "DISCOVERY/SUBTOKEN-EMPTY" Delegation "Path-scoped sub-tokens";
    "DISCOVERY/VARY" Core "Discovery";
    "IDENT/GROUPS" Core "Caller Identity";
    "IDENT/INVOKER" Core "Caller Identity";
    "IDENT/INVOKER-PY" Core "Caller Identity";
    "IDENT/INVOKER-CHAIN" Core "Caller Identity";
    "IDENT/CLAIM-SUB" Core "Caller Identity";
    "IDENT/CLAIM-SUB-PY" Core "Caller Identity";
    "IDENT/INVOKER-PAIRWISE" Core "Caller Identity";
    "IDENT/INVOKER-PAIRWISE-PY" Core "Caller Identity";
    "IDENT/PAIRWISE" Core "Caller Identity";
    "IDENT/PAIRWISE-PY" Core "Caller Identity";
    "IDENT/REAL" Core "Caller Identity";
    "IDENT/REAL-PY" Core "Caller Identity";
    "IDENT/REQUIRES-REAL" Core "Caller Identity";
    "IDENT/REQUIRES-REAL-PY" Core "Caller Identity";
    "IDENT/SUBJECT-KIND" Core "Caller Identity";
    "IDENT/SUBJECT-KIND-PY" Core "Caller Identity";
    "OBJ/READ-TIER-GET" Objects "The read tier";
    "OBJ/READ-TIER-IMPLIED" Objects "The read tier";
    "OBJ/READ-TIER-WRITE-REFUSED" Objects "The read tier";
    "OBJ/SET-SUBJECT" Objects "Object Data Access";
    "OBJ/SET-SUBJECT-PY" Objects "Object Data Access";
    "OPENAPI/FILTERED" Core "Discovery";
    "OPT/ACCESSOR-CREATE" Objects "Active Properties (Accessor Verbs)";
    "OPT/ACCESSOR-FALLBACK" Objects "Active Properties (Accessor Verbs)";
    "OPT/ACCESSOR-GET" Objects "Active Properties (Accessor Verbs)";
    "OPT/ACCESSOR-KIND" Objects "Active Properties (Accessor Verbs)";
    "OPT/ACCESSOR-LIST" Objects "Active Properties (Accessor Verbs)";
    "OPT/ACCESSOR-PATCH-FALLTHROUGH" Objects "Active Properties (Accessor Verbs)";
    "OPT/ADMIN-CKPT-01" Events "Publishing events";
    "OPT/ADMIN-REOWN-01" Delegation "Operator ownership recovery";
    "OPT/ADMIN-REOWN-02" Delegation "Operator ownership recovery";
    "OPT/ADMIN-RESET-01" Restactd "admin-reset";
    "OPT/ASYNC-01" Core "Asynchronous Operations";
    "OPT/ASYNC-02" Core "Asynchronous Operations";
    "OPT/ASYNC-03" Core "Asynchronous Operations";
    "OPT/ATOMICCOND-01" Core "Consistency";
    "OPT/ATOMICCOND-02" Core "Consistency";
    "OPT/ATOMICCOND-03" Core "Consistency";
    "OPT/CAP-01" Core "Capability Model";
    "OPT/CAS-DEFAULT" Objects "Object Data Access";
    "OPT/CAS-INHERITED" Objects "Object Data Access";
    "OPT/CODE-01" Core "Verb properties (the program itself)";
    "OPT/CODE-02" Core "Verb code: source and executable";
    "OPT/CODE-03" Core "Verb properties (the program itself)";
    "OPT/CODE-04" Core "Verb properties (the program itself)";
    "OPT/CODE-OVERRIDE-01" Core "Verb properties (the program itself)";
    "OPT/CODE-OVERRIDE-02" Core "Verb properties (the program itself)";
    "OPT/CODE-OVERRIDE-03" Core "Verb properties (the program itself)";
    "OPT/CODE-OVERRIDE-04" Core "Verb properties (the program itself)";
    "OPT/CODE-OVERRIDE-05" Core "Verb properties (the program itself)";
    "OPT/CODE-OVERRIDE-06" Core "Verb properties (the program itself)";
    "OPT/COMP-01" Core "Composition";
    "OPT/COMP-02" Core "Composition";
    "OPT/COMP-03" Core "Composition";
    "OPT/COMP-04" Core "Composition";
    "OPT/COMP-05" Core "Composition";
    "OPT/COMP-06" Core "Composition";
    "OPT/COMPLIMIT-FITS" Core "Composition";
    "OPT/COMPLIMIT-FUEL" Core "Composition";
    "OPT/COMPLIMIT-INVALID" Core "Composition";
    "OPT/COMPLIMIT-LAST" Core "Composition";
    "OPT/COMPLIMIT-OWN" Core "Composition";
    "OPT/COMPLIMIT-PASSED-ON" Core "Composition";
    "OPT/COMPLIMIT-TIME" Core "Composition";
    "OPT/COND-01" Core "Consistency";
    "OPT/COND-02" Core "Consistency";
    "OPT/COND-03" Core "Consistency";
    "OPT/ETAG-POLICY-01" Core "Consistency";
    "OPT/ETAG-POLICY-02" Core "Consistency";
    "OPT/ETAG-POLICY-03" Core "Consistency";
    "OPT/ETAG-POLICY-BIN" Core "Consistency";
    "OPT/DATAPLANE-01" Core "Object data (the noun)";
    "OPT/BINARY-01" Objects "Relationship to REST:ACT";
    "OPT/BINARY-02" Objects "Relationship to REST:ACT";
    "OPT/BINARY-03" Objects "Relationship to REST:ACT";
    "OPT/BINARY-04" Objects "Relationship to REST:ACT";
    "OPT/BINARY-COND-01" Objects "Relationship to REST:ACT";
    "OPT/BINARY-COND-02" Objects "Relationship to REST:ACT";
    "OPT/DATAPLANE-CREATE-201" Core "Object data (the noun)";
    "OPT/DATAPLANE-CREATE-201-BLOB" Core "Object data (the noun)";
    "OPT/DATAPLANE-QUERY-01" Core "Object data (the noun)";
    "OPT/DATAPLANE-QUERY-02" Core "Object data (the noun)";
    "OPT/DATAPLANE-QUERY-03" Core "Object data (the noun)";
    "OPT/DATAPLANE-02" Core "Object data (the noun)";
    "OPT/DATAPLANE-03" Core "Object data (the noun)";
    "OPT/DATAPLANE-04" Core "Object data (the noun)";
    "OPT/DATAPLANE-RESERVED-01" Core "Object data (the noun)";
    "OPT/DATAPLANE-RESERVED-02" Objects "Declared Data Properties";
    "OPT/DATAPROP-01" Objects "Declared Data Properties";
    "OPT/DATAPROP-02" Objects "Declared Data Properties";
    "OPT/DATAPROP-03" Objects "Declared Data Properties";
    "OPT/DATAPROP-SHARED-RACE" Objects "Declared Data Properties";
    "OPT/DATAPROP-ABORT-JS" Objects "Declared Data Properties";
    "OPT/DATAPROP-ABORT-PY" Objects "Declared Data Properties";
    "OPT/DATAPROP-ADDUP-01" Objects "Declared Data Properties";
    "OPT/DATAPROP-KEPT-01" Restactd "data-properties";
    "OPT/DATAPROP-MAXBYTES-01" Objects "Declared Data Properties";
    "OPT/DATAPROP-NARROW-01" Objects "Declared Data Properties";
    "OPT/DATAPROP-NARROW-02" Objects "Declared Data Properties";
    "OPT/DATAPROP-NARROW-03" Objects "Declared Data Properties";
    "OPT/DATAPROP-SHAPE-01" Objects "Declared Data Properties";
    "OPT/DATAPROP-SHAPE-02" Objects "Declared Data Properties";
    "OPT/EVENT-BINARY" Objects "Binary values";
    "OPT/EVENT-EPHEMERAL-01" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-EPHEMERAL-02" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-EPHEMERAL-03" Events "Publishing events";
    "OPT/EVENT-EPHEMERAL-04" Events "Verb subscriptions";
    "OPT/EVENT-EPHEMERAL-05" Events "Publishing events";
    "OPT/EVENT-EPHEMERAL-UNKNOWN" Core "HTTP Method Semantics";
    "OPT/EVENT-GAP-FRAME" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-GAP-SIGNAL" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-NAME-RULE" Events "Publishing events";
    "OPT/EVENT-ONDELETE-SUBTREE-GATE" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-ONDELETE-TOPIC-GATE" Restactd "event-subscriptions";
    "OPT/EVENT-PAYLOAD-OBJECT" Events "Publishing events";
    "OPT/EVENT-PUBLISH" Events "Publishing events";
    "OPT/EVENT-PUBLISH-LIST-DEFAULT" Restactd "event-publish-policy";
    "OPT/EVENT-PUBLISH-LIST-FORM" Restactd "event-publish-policy";
    "OPT/EVENT-PUBLISH-LIST-REFUSES" Restactd "event-publish-policy";
    "OPT/EVENT-PUBLISH-LIST-UNKNOWN" Restactd "event-publish-policy";
    "OPT/EVENT-PUBLISHER-ESCAPE" Events "Publishing events";
    "OPT/EVENT-PUBLISHER-SSE" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-PUBLISHER-VERB-SSE" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-REPLAY-AUTHZ-FLOOR" Events "Delivering events to clients (SSE)";
    "OPT/EVENT-PURE-PUBLISH" Events "Publishing events";
    "OPT/JSG-ASYNC-HANDLE" HttpVerbs "The guest contract";
    "OPT/JSG-ASYNC-PENDING" Core "Errors";
    "OPT/JSG-ASYNC-REJECT" Core "Errors";
    "OPT/JSG-ASYNC-VALUE" Core "Verb code: source and executable";
    "OPT/JSG-ERR-CAUGHT" Core "Errors";
    "OPT/JSG-ERR-MALFORMED-CODE" Core "Errors";
    "OPT/JSG-ERR-OWN-CODE" Core "Errors";
    "OPT/JSG-ERR-RETHROW" Core "Errors";
    "OPT/JSG-ERR-SCRIPT-ERROR-CODE" Core "Errors";
    "OPT/JSG-ERR-SERVER-CODE" Core "Errors";
    "OPT/JSG-ERR-THROW" Core "Errors";
    "OPT/JSG-ERR-UNCLOSED-TAG" Core "Errors";
    "OPT/JSG-HANDLE-ABSENT" HttpVerbs "The guest contract";
    "OPT/JSG-HANDLE-APPLY" HttpVerbs "The guest contract";
    "OPT/JSG-HANDLE-NOT-FUNCTION" HttpVerbs "The guest contract";
    "OPT/JSG-HANDLE-REFUSED" HttpVerbs "The guest contract";
    "OPT/JSG-HANDLE-SYMBOL-KEY" HttpVerbs "The guest contract";
    "OPT/JSG-HTTP-HANDLE" HttpVerbs "The guest contract";
    "OPT/JSG-HTTP-INVOKE" HttpVerbs "The guest contract";
    "OPT/JSG-INPUT-EMPTY" Core "Verb code: source and executable";
    "OPT/JSG-INPUT-UTF8" Core "Verb code: source and executable";
    "OPT/JSG-INVOKE" Core "Verb code: source and executable";
    "OPT/JSG-JOBS-AFTER-READ" Core "Errors";
    "OPT/JSG-JOBS-ENTRY-THROWS" Core "Errors";
    "OPT/JSG-JOBS-HANDLE" HttpVerbs "The guest contract";
    "OPT/JSG-JOBS-HANDLED" Core "Verb code: source and executable";
    "OPT/JSG-JOBS-JOB-THROWS" Core "Errors";
    "OPT/JSG-JOBS-ORDER" Core "Errors";
    "OPT/JSG-JOBS-RUN" Core "Verb code: source and executable";
    "OPT/JSG-JOBS-TOP-LEVEL" Core "Verb code: source and executable";
    "OPT/JSG-JOBS-UNHANDLED" Core "Errors";
    "OPT/JSG-PLAIN-HANDLE" HttpVerbs "The guest contract";
    "OPT/JSG-RETURN-BYTES" Core "Verb code: source and executable";
    "OPT/JSG-RETURN-JSON" Core "Verb code: source and executable";
    "OPT/JSG-RETURN-NONE" Core "Verb code: source and executable";
    "OPT/JSG-RETURN-STRING" Core "Verb code: source and executable";
    "OPT/JSG-RETURN-UNSERIALIZABLE" Core "Errors";
    "OPT/PYG-ASYNC-DEF" Core "Verb code: source and executable";
    "OPT/PYG-ERR-CAUGHT" Core "Errors";
    "OPT/PYG-ERR-MALFORMED-CODE" Core "Errors";
    "OPT/PYG-ERR-OWN-CODE" Core "Errors";
    "OPT/PYG-ERR-RETHROW" Core "Errors";
    "OPT/PYG-ERR-SCRIPT-ERROR-CODE" Core "Errors";
    "OPT/PYG-ERR-SERVER-CODE" Core "Errors";
    "OPT/PYG-ERR-THROW" Core "Errors";
    "OPT/PYG-ERR-UNCLOSED-TAG" Core "Errors";
    "OPT/PYG-HANDLE-ABSENT" HttpVerbs "The guest contract";
    "OPT/PYG-HANDLE-APPLY" HttpVerbs "The guest contract";
    "OPT/PYG-HANDLE-REFUSED" HttpVerbs "The guest contract";
    "OPT/PYG-HTTP-HANDLE" HttpVerbs "The guest contract";
    "OPT/PYG-HTTP-INVOKE" HttpVerbs "The guest contract";
    "OPT/PYG-INPUT-EMPTY" Core "Verb code: source and executable";
    "OPT/PYG-INPUT-UTF8" Core "Verb code: source and executable";
    "OPT/PYG-INVOKE" Core "Verb code: source and executable";
    "OPT/PYG-PLAIN-HANDLE" HttpVerbs "The guest contract";
    "OPT/PYG-RETURN-BIG-INT" Core "Verb code: source and executable";
    "OPT/PYG-RETURN-BYTES" Core "Verb code: source and executable";
    "OPT/PYG-RETURN-JSON" Core "Verb code: source and executable";
    "OPT/PYG-RETURN-NONE" Core "Verb code: source and executable";
    "OPT/PYG-RETURN-STRING" Core "Verb code: source and executable";
    "OPT/WSCOPE-ROWS" Core "Invocation write scope";
    "OPT/WSCOPE-INSIDE" Core "Invocation write scope";
    "OPT/WSCOPE-SAME-ANSWER" Core "Invocation write scope";
    "OPT/WSCOPE-SET" Core "Invocation write scope";
    "OPT/WSCOPE-SETAT" Core "Invocation write scope";
    "OPT/WSCOPE-SETATIF" Core "Invocation write scope";
    "OPT/WSCOPE-UPDATEAT" Core "Invocation write scope";
    "OPT/WSCOPE-UPDATEATIF" Core "Invocation write scope";
    "OPT/WSCOPE-REMOVE" Core "Invocation write scope";
    "OPT/WSCOPE-REMOVEAT" Core "Invocation write scope";
    "OPT/WSCOPE-REMOVEATIF" Core "Invocation write scope";
    "OPT/WSCOPE-SETBYTES" Core "Invocation write scope";
    "OPT/WSCOPE-SETBYTESAT" Core "Invocation write scope";
    "OPT/WSCOPE-SETSUBJECT" Core "Invocation write scope";
    "OPT/WSCOPE-SETSUBJECTAT" Core "Invocation write scope";
    "OPT/WSCOPE-CREATE" Core "Invocation write scope";
    "OPT/WSCOPE-SHARED" Core "Invocation write scope";
    "OPT/WSCOPE-PUBLISH" Core "Invocation write scope";
    "OPT/WSCOPE-PUT" Core "Invocation write scope";
    "OPT/WSCOPE-PATCH" Core "Invocation write scope";
    "OPT/WSCOPE-DELETE" Core "Invocation write scope";
    "OPT/WSCOPE-400-SYNTAX" Core "Invocation write scope";
    "OPT/WSCOPE-400-EMPTY" Core "Invocation write scope";
    "OPT/WSCOPE-400-TOO-MANY" Core "Invocation write scope";
    "OPT/WSCOPE-400-ADDRESSABLE" Core "Invocation write scope";
    "OPT/WSCOPE-400-ROUTE" Core "Invocation write scope";
    "OPT/WSCOPE-NONE" Core "Invocation write scope";
    "OPT/WSCOPE-FUNCTION" Core "Invocation write scope";
    "OPT/WSCOPE-COMPOSED" Core "Invocation write scope";
    "OPT/WSCOPE-RUNS-AS-OWN" Core "Invocation write scope";
    "OPT/WSCOPE-RUNS-AS-OTHER" Core "Invocation write scope";
    "OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED" Core "Invocation write scope";
    "OPT/WSCOPE-ECHO" Core "Invocation write scope";
    "OPT/EVENT-RESERVED-NAMES" Core "Grammar";
    "OPT/EVENT-SSE-GATE" Events "Delivering events to clients (SSE)";
    "OPT/FAILDETAIL-ASYNC" Core "Errors";
    "OPT/FAILDETAIL-COMPOSED" Core "Errors";
    "OPT/FAILDETAIL-JS" Core "Errors";
    "OPT/FAILDETAIL-PY" Core "Errors";
    "OPT/FAILDETAIL-TRAP" Core "Errors";
    "OPT/FNCOND-ACCESSOR-01" Objects "Active Properties (Accessor Verbs)";
    "OPT/HOOKNAME-01" Core "Addressing";
    "OPT/HOOK-BINARY" Objects "Binary values";
    "OPT/HOOK-NO-FAIL-TRIGGER" Events "Events, Triggers, and Scheduling";
    "OPT/HOOK-ONCREATE" Events "Events, Triggers, and Scheduling";
    "OPT/HOOK-READ-GATE" Events "Events, Triggers, and Scheduling";
    "OPT/HOOK-CHAIN-BOUND" Events "Events, Triggers, and Scheduling";
    "OPT/HOST-API-ROOT" Core "The API root's path";
    "OPT/HTTPV-ABSENT" HttpVerbs "Feature tokens and absent servers";
    "OPT/HTTPV-ASYNC" HttpVerbs "Other entries";
    "OPT/HTTPV-CACHING" HttpVerbs "Caching and validators";
    "OPT/HTTPV-COMMIT" HttpVerbs "The commit predicate";
    "OPT/HTTPV-COMPOSE" HttpVerbs "Other entries";
    "OPT/HTTPV-CONTENT-TYPE" HttpVerbs "Content type and body";
    "OPT/HTTPV-DEPLOY-PARAMS" HttpVerbs "Deployment parameters";
    "OPT/HTTPV-DISCOVERY-SERVICE" HttpVerbs "Discovery";
    "OPT/HTTPV-DISCOVERY-VERB" HttpVerbs "Discovery";
    "OPT/HTTPV-GUEST-DECL" HttpVerbs "The guest contract";
    "OPT/HTTPV-HEADERS" HttpVerbs "Response header fields";
    "OPT/HTTPV-IDEMPOTENCY" HttpVerbs "Other entries";
    "OPT/HTTPV-LOCATION" HttpVerbs "The Location field";
    "OPT/HTTPV-LOCATION-GRANT" HttpVerbs "The Location field";
    "OPT/HTTPV-LOCATION-RELATIVE" HttpVerbs "The Location field";
    "OPT/HTTPV-MCP-BINARY" HttpVerbs "Other entries";
    "OPT/HTTPV-MCP-RESPONSE" HttpVerbs "Other entries";
    "OPT/HTTPV-REQUEST-ACCESS" HttpVerbs "Request access";
    "OPT/HTTPV-REQUEST-FRAMES" HttpVerbs "Request access";
    "OPT/HTTPV-SCRIPT-NO-HTTP-TRAPS" HttpVerbs "The guest contract";
    "OPT/HTTPV-SETTER-STICKY" HttpVerbs "The guest contract";
    "OPT/HTTPV-QUERY-READ" HttpVerbs "Declared query parameters";
    "OPT/HTTPV-QUERY-REFUSE" HttpVerbs "Declared query parameters";
    "OPT/HTTPV-QUERY-STAR" HttpVerbs "Declared query parameters";
    "OPT/HTTPV-QUERY-DEPLOY" HttpVerbs "Declared query parameters";
    "OPT/HTTPV-QUERY-FRAMES" HttpVerbs "Declared query parameters";
    "OPT/HTTPV-QUERY-DISCOVERY" HttpVerbs "Declared query parameters";
    "OPT/HTTPV-STATUS-BASELINE" HttpVerbs "Status";
    "OPT/HTTPV-STATUS-REFUSED" HttpVerbs "Status";
    "OPT/IDEM-IN-FLIGHT" Core "HTTP Method Semantics";
    "OPT/IDEM-ASYNC" Core "HTTP Method Semantics";
    "OPT/DEPLOY-UNKNOWN-PARAM" Core "The reference upload";
    "OPT/DEPLOY-KIND-REQUIRED" Core "The reference upload";
    "OPT/DEPLOY-LANGUAGE" Core "The reference upload";
    "OPT/JS-COMPOSE-DENY" Core "Composition";
    "OPT/LEADSLASH-MCP" Mcp "Model Context Protocol Facet";
    "OPT/LEADSLASH-TOPIC" Events "Publishing events";
    "OPT/LEADSLASH-VERB" Core "Composition";
    "OPT/MCP-GET-OPERATION" Mcp "Model Context Protocol Facet";
    "OPT/MCP-RESULT-TEXT" Mcp "Model Context Protocol Facet";
    "OPT/MCP-RESULT-UNDECLARED" Mcp "Model Context Protocol Facet";
    "OPT/MCP-TOOLS" Mcp "Model Context Protocol Facet";
    "OPT/MCP-WRONG-KIND" Mcp "Model Context Protocol Facet";
    "OPT/SECRETS-ABSENT" Core "Extension specifications";
    "OPT/SECRETS-BIND-CONNECTOR" Connectors "Using a secret";
    "OPT/SECRETS-BIND-WEBHOOK" Connectors "Using a secret";
    "OPT/SECRETS-BIRTH-POLICY" Connectors "Who may do what";
    "OPT/SECRETS-CODE" Connectors "What cannot reach a secret";
    "OPT/SECRETS-CREATE-AUTHORITY" Connectors "Who may do what";
    "OPT/SECRETS-CREDENTIALS" Connectors "Who may do what";
    "OPT/SECRETS-CRUD" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-FACET" Connectors "What cannot reach a secret";
    "OPT/SECRETS-HIDDEN" Connectors "Who may do what";
    "OPT/SECRETS-INHERITED-USE" Connectors "Using a secret";
    "OPT/SECRETS-LATER-ANCHOR" Connectors "Who may do what";
    "OPT/SECRETS-LIST" Connectors "Listing secrets";
    "OPT/SECRETS-LISTS-CONNECTORS" Connectors "The members of a secret";
    "OPT/SECRETS-LISTS-VERIFIERS" HttpVerbs "The verifiers member";
    "OPT/SECRETS-MERGE" Connectors "The members of a secret";
    "OPT/SECRETS-METHODS" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-NAMES" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-NO-HOOK" Connectors "What cannot reach a secret";
    "OPT/SECRETS-OBJECT-APART" Connectors "Managing secrets";
    "OPT/SECRETS-POLICY-FORMS" Connectors "Who may do what";
    "OPT/SECRETS-PRECONDITION" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-PRECONDITION-NONREADER" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-QUERY" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-REFUSED-BODY" Connectors "The members of a secret";
    "OPT/SECRETS-SUBTOKEN" Connectors "Who may do what";
    "OPT/SECRETS-SYNC" Connectors "Writing, reading and deleting";
    "OPT/SECRETS-UNLISTED" Connectors "What cannot reach a secret";
    "OPT/SECRETS-VALUE-HIDDEN" Connectors "Using a secret";
    "OPT/SECRETS-WSCOPE" Connectors "Writing, reading and deleting";
    "OPT/WEBHOOK-GITHUB" HttpVerbs "Scheme rules";
    "OPT/WEBHOOK-IN-FLIGHT" HttpVerbs "Replay";
    "OPT/WEBHOOK-METHOD" HttpVerbs "Verifying a delivery";
    "OPT/WEBHOOK-SLACK" HttpVerbs "Scheme rules";
    "OPT/WEBHOOK-STANDARD" HttpVerbs "Scheme rules";
    "OPT/WEBHOOK-STRIPE" HttpVerbs "Scheme rules";
    "OPT/JS-OBJECT-DENY" Core "Capability Model";
    "OPT/GRANT-FLAGS" Core "Verb declaration (deployment profile)";
    "OPT/LIM-03" Core "Resource Limits";
    "OPT/OBJACCESS-01" Core "Native representation";
    "OPT/OBJACCESS-02" Core "Native representation";
    "OPT/OBJACCESS-03" Core "Native representation";
    "OPT/OBJACCESS-04" Core "Native representation";
    "OPT/OBJACCESS-05" Core "Native representation";
    "OPT/OBJACCESS-06" Core "Native representation";
    "OPT/OBJACCESS-INHERIT-01" Core "Native representation";
    "OPT/OBJACCESS-SCOPE-01" Core "Native representation";
    "OPT/OBJACCESS-GRANT-01" Core "Native representation";
    "OPT/DELETE-REFUSE-CASCADE" Objects "Object Binding";
    "OPT/OBJBIND-01" Objects "Object Binding";
    "OPT/OBJBIND-CASCADE" Objects "Object Binding";
    "OPT/OBJBIND-ELEVATED-DELETE" Objects "Object Binding";
    "OPT/OBJBIND-GATE" Objects "Object Binding";
    "OPT/OBJBIND-IMPLICIT-DELETE" Objects "Object Binding";
    "OPT/OBJBIND-KEPT-RULE" Restactd "object-binding";
    "OPT/OBJBIND-LEADING-WILDCARD" Objects "Object Binding";
    "OPT/OBJBIND-TOKEN" Objects "Object Binding";
    "OPT/OBJDELETE-01" Objects "Object Data Access";
    "OPT/OBJDELETE-AUTHORITY" Objects "Object Data Access";
    "OPT/OBJDELETE-FUNCTION" Objects "Object Data Access";
    "OPT/OBJDELETE-NOTFOUND" Objects "Object Data Access";
    "OPT/OBJDELETE-PATTERN" Objects "Object Data Access";
    "OPT/OBJDELETE-READ" Objects "Object Data Access";
    "OPT/OBJDELETE-STRICT" Objects "Object Data Access";
    "OPT/OBJGETMANY-01" Objects "Object Data Access";
    "OPT/OBJGETMANY-02" Objects "Object Data Access";
    "OPT/OBJGETMANY-02-PY" Objects "Object Data Access";
    "OPT/OBJLIST-QUERY-01" Objects "Object collection listing";
    "OPT/OBJLIST-01" Objects "Object collection listing";
    "OPT/OBJLIST-PREFIX-01" Objects "Object collection listing";
    "OPT/OBJLIST-PREFIX-02" Objects "Object collection listing";
    "OPT/OBJLIST-TOKEN-01" Objects "Object collection listing";
    "OPT/OBJPOL-READ-01" Core "Native representation";
    "OPT/OBJPOL-READ-02" Core "Native representation";
    "OPT/OBJPOL-READ-03" Core "Native representation";
    "OPT/OBJQUERY-01" Objects "Object collection listing";
    "OPT/OBJQUERY-COMMITTED-01" Objects "Object Data Access";
    "OPT/OBJQUERY-MASK-01" Objects "Object collection listing";
    "OPT/OBJQUERY-ORDER-01" Objects "Object Data Access";
    "OPT/OBJQUERY-ORDER-02" Objects "Object Data Access";
    "OPT/OBJQUERY-PREFIX-01" Objects "Object Data Access";
    "OPT/OBJQUERY-PREFIX-02" Objects "Object Data Access";
    "OPT/OBJQUERY-SELECT-01" Objects "Object Data Access";
    "OPT/OBJREMOVE-01" Objects "Object Data Access";
    "OPT/OBJREMOVEBYTES-01" Objects "Object Data Access";
    "OPT/OBJSHAPE-COMMITTED-01" Objects "Object Data Access";
    "OPT/OBJUPDATE-01" Objects "Object Data Access";
    "OPT/OBJREMOVEIF-01" Objects "Object Data Access";
    "OPT/OBJWRITE-RESERVED-NAME" Objects "Object Data Access";
    "OPT/OPENAPI-01" Core "Discovery";
    "OPT/OPS-LIST-01" Restactd "operations-listing";
    "OPT/OPTS-01" Core "Discovery";
    "OPT/OPTS-02" Core "Discovery";
    "OPT/POL-01" Core "Verb properties (the program itself)";
    "OPT/POL-02" Core "Verb properties (the program itself)";
    "OPT/PRES-KIND-01" Presentation "A presentation verb";
    "OPT/PRES-VIEW-01" Presentation "Discovery";
    "OPT/PRODUCES-01" Core "Verb declaration (deployment profile)";
    "OPT/PROPDEF-01" Objects "Declared Data Properties";
    "OPT/PROPDEF-02" Objects "Declared Data Properties";
    "OPT/PROPDEF-03" Objects "Declared Data Properties";
    "OPT/PUTNULL-01" Objects "Declared Data Properties";
    "OPT/PUTNULL-02" Objects "Declared Data Properties";
    "OPT/PUTNULL-03" Objects "Declared Data Properties";
    "OPT/PUTNULL-04" Objects "Declared Data Properties";
    "OPT/PUTNULL-05" Objects "Declared Data Properties";
    "OPT/PUTNULL-FINAL" Objects "Declared Data Properties";
    "OPT/PY-COMPOSE-DENY" Core "Composition";
    "OPT/PY-OBJECT-DENY" Core "Capability Model";
    "OPT/QINPUT-ACCESSOR-01" Objects "Active Properties (Accessor Verbs)";
    "OPT/ACCESSOR-QUERY-01" Objects "Active Properties (Accessor Verbs)";
    "OPT/REQUIRES-01" Core "Verb declaration (deployment profile)";
    "OPT/TYPED-01" Core "Native representation";
    "OPT/TYPED-02" Core "Native representation";
    "OPT/TYPED-03" Core "Native representation";
    "OPT/VERB-DESCRIPTION" Core "Verb declaration (deployment profile)";
    "OPT/VERB-OWNED-01" Core "Ownership marker";
    "OPT/VERB-OWNED-02" Core "Ownership marker";
    "OPT/VERB-OWNED-03" Core "Ownership marker";
    "OPT/VERB-OWNED-04" Core "Ownership marker";
    "OPT/VERB-SCHEMAS-01" Core "Verb declaration (deployment profile)";
    "OPT/VERB-SCHEMAS-02" Core "Verb declaration (deployment profile)";
    "OPT/VERB-SCHEMAS-03" Core "Verb declaration (deployment profile)";
    "OPT/VND-01" Core "Errors";
    "OPT/VND-02" Core "Errors";
    "OPT/VND-03" Core "Errors";
    "OPT/VND-04" Core "Errors";
    "OPT/VND-05" Core "Errors";
    "OPT/VND-06" Core "Errors";
    "OPT/VND-07" Objects "Active Properties (Accessor Verbs)";
    "OPT/VND-08" Core "Errors";
    "REC/IDEM-01" Core "HTTP Method Semantics";
    "REG/OUTCOMES" Events "Firing outcomes";
    "REG/SCHEDULE-CRUD" Events "Events, Triggers, and Scheduling";
    "REG/SCHEDULE-DUE-AT" Events "Schedules";
    "REG/SCHEDULE-STRICT" Events "Registration resources";
    "REG/SUBSCRIPTION-FIRES" Events "Verb subscriptions";
    "REG/SUBSCRIPTION-PUBLISHER" Events "Verb subscriptions";
    "REG/SUBSCRIPTION-PUBLISHER-HOST" Events "Verb subscriptions";
    "REG/SUBSCRIPTION-STRICT" Events "Registration resources";
};
