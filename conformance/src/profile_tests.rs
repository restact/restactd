//! RD2 (restact/restactd#811, Refs restact/restact#40): the check-to-document table and
//! `--profile core`. These tests are written ahead of the implementation and do not compile
//! until it exists (the crate has no stub pattern, so a missing API is the failure).
//!
//! The API they pin, all at the crate root (`main.rs`):
//!
//! * `enum Doc { Core, Objects, Events, Delegation, Connectors, Presentation, Mcp, .. }` (`Copy`,
//!   `PartialEq`, `Debug`) with `Doc::slug(self) -> &'static str`: `"core"`, `"objects"`,
//!   `"events"`, `"delegation"`, `"connectors"`, `"presentation"`, `"mcp"`.
//! * `struct CheckDoc { id: &'static str, doc: Doc, section: &'static str }` and
//!   `static CHECK_DOCS: &[CheckDoc]`, one row per check id; `section` is a heading of that
//!   document with the anchor and any `(OPTIONAL, feature ...)` marker removed.
//! * `fn check_doc(id: &str) -> Option<&'static CheckDoc>`.
//! * `fn check_label(id: &str) -> String`: the label the report prints, `"<slug> §<section>"`
//!   (for example `core §Discovery`, `delegation §Delegated tokens`).
//! * `static CORE_TOKENS: &[&str]`: the tokens a core-conformant server advertises.
//! * `fn missing_core_tokens(profile: Profile, advertised: &HashSet<String>) -> Vec<&'static str>`:
//!   the core tokens the profile requires and the server lacks (empty unless `Profile::Core`).
//! * `fn skips_for_token(profile: Profile, token: &str, advertised: &HashSet<String>) -> bool`:
//!   whether a check gated on `token` is skipped as unadvertised (today: `!advertised.contains`).
//! * `enum Profile { Full, Core }` (`Copy`, `PartialEq`, `Debug`), `Profile::includes(self, id)`,
//!   and `fn parse_args(args: &[String]) -> Result<(Profile, Format), String>` (argv without the
//!   program name): no args is `(Full, Text)`; `--profile core` is `Core`; `--format json` is
//!   `Json` (#1447); an unknown profile or format value, a missing value or an unknown flag is an
//!   `Err` that names the offending text.
//!
//! The headings below were generated once from the split drafts at restact/restact commit
//! ac7a73370: every `#`..`####` heading of each
//! `draft-byrd-restact-<doc>-00.md`, outside code fences, minus the `{#anchor}` and the trailing
//! `(OPTIONAL, feature ...)` marker, de-duplicated within a document. A heading added to a draft
//! later is added here with the check that maps to it.

use crate::{
    check_doc, check_label, colour, missing_core_tokens, parse_args, skips_for_token, Doc, Format, Profile, CHECK_DOCS,
    CORE_TOKENS,
};
use std::collections::HashSet;

const SPEC_HEADINGS: &[(&str, &[&str])] = &[
    (
        "core",
        &[
            "Introduction",
            "Design goals",
            "Relationship to REST",
            "Conventions and Terminology",
            "Protocol Overview",
            "Conformance and Feature Discovery",
            "Extension specifications",
            "Addressing",
            "Base URL",
            "Cross-origin scripts",
            "Grammar",
            "The three addressing forms",
            "HTTP Method Semantics",
            "Object data (the noun)",
            "Verb invocation (the bare verb)",
            "Verb properties (the program itself)",
            "Verb Resolution and Inheritance",
            "Representations",
            "Native representation",
            "Refusing a caller who may not read",
            "Verb code: source and executable",
            "Verb declaration (deployment profile)",
            "The reference upload",
            "Capability Model",
            "The guest contract (WIT)",
            "Caller Identity",
            "The API root's path",
            "Resource Limits",
            "Composition",
            "Authorization and Identity",
            "Authentication",
            "Authorization policy",
            "The simple (MOO-style) profile",
            "Ownership is fixed",
            "Execution identity",
            "Invocation write scope",
            "Operator Subjects",
            "Verbs at Root Scope",
            "Consistency",
            "Collections: Listing, Pagination, Filtering, Field Masks",
            "Asynchronous Operations",
            "Listing operations",
            "Errors",
            "Operator Reset",
            "Discovery",
            "Ownership marker",
            "Security Considerations",
            "IANA Considerations",
            "Guest Contract (WIT package `rest-act:plugin`)",
            "Pairwise Subject Test Values",
            "Implementation Status and Experience",
            "Acknowledgments",
        ],
    ),
    (
        "objects",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "Object collection listing",
            "Object Binding",
            "Prefix-inherited object policy",
            "Handing reading down",
            "A separate list permission",
            "Optional JSON:API representation",
            "Deployment history and rollback",
            "Conditional verb management",
            "Object Data Access",
            "The read tier",
            "Sealed subject values",
            "Refusing a caller who may not read",
            "Active Properties (Accessor Verbs)",
            "Declared Data Properties",
            "Binary values",
            "Security Considerations",
            "IANA Considerations",
        ],
    ),
    (
        "events",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "Events, Triggers, and Scheduling",
            "Publishing events",
            "The read set of an invocation",
            "Delivering events to clients (SSE)",
            "Verb subscriptions",
            "The subscription resource",
            "Schedules",
            "Registration resources",
            "Firing outcomes",
            "Security Considerations",
            "IANA Considerations",
        ],
    ),
    (
        "delegation",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "Operator ownership recovery",
            "Path-scoped sub-tokens",
            "Delegated tokens",
            "Client actors",
            "The provenance facet",
            "Security Considerations",
            "IANA Considerations",
        ],
    ),
    (
        "connectors",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "Using a secret",
            "Managing secrets",
            "The members of a secret",
            "Writing, reading and deleting",
            "Who may do what",
            "Listing secrets",
            "What cannot reach a secret",
            "The mediated outbound call",
            "Codes of the mediated call",
            "Model Completion",
            "The budget",
            "Codes and discovery",
            "Webhook Delivery",
            "Security Considerations",
            "IANA Considerations",
        ],
    ),
    (
        "presentation",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "A presentation verb",
            "The media type",
            "The component catalog (the trust boundary)",
            "Conformance requirements",
            "Security model",
            "Discovery",
            "Relationship to other REST:ACT features",
            "Out of scope",
            "Security Considerations",
            "IANA Considerations",
        ],
    ),
    (
        "http-verbs",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "Terminology",
            "Feature tokens and absent servers",
            "The guest contract",
            "Deployment parameters",
            "Request access",
            "Declared query parameters",
            "Response control",
            "Status",
            "Response header fields",
            "The Location field",
            "Content type and body",
            "Caching and validators",
            "The commit predicate",
            "Other entries",
            "Which rules are fixed",
            "Discovery",
            "Codes",
            "Webhook verification",
            "Declaring verification",
            "The verifiers member",
            "Verifying a delivery",
            "Scheme rules",
            "Replay",
            "The entry gate",
            "Cost of a delivery",
            "Failures and audit",
            "Handshakes",
            "Security Considerations",
            "IANA Considerations",
            "Reference-host defaults (informative)",
        ],
    ),
    (
        "mcp",
        &[
            "Introduction",
            "Relationship to REST:ACT",
            "Model Context Protocol Facet",
            "Delegated tokens",
            "Security Considerations",
            "IANA Considerations",
        ],
    ),
];

/// Every check id the runner registered before RD2 (the `r.run`/`r.run_cond`/`r.skip`/`r.fail`
/// sites and the `for id in [...]` skip arrays at the base of this branch), plus the checks main
/// added after it, under the ids main gives them. Main made the two `?input=` checks core
/// (`OPT/QINPUT-0n` became `CORE/QINPUT-0n`); that is main's rename, not one of RD2's three.
const LEGACY_IDS: &[&str] = &[
    "ACL/PROP-MATCHER",
    "ACL/PROP-MATCHER-LIST",
    "AUTHZ/ANCESTOR-CLAIM",
    "AUTHZ/ANCESTOR-CLAIM-VERB-FRAME",
    "AUTHZ/ANCHOR-DELETE",
    "AUTHZ/ANON-401",
    "AUTHZ/ASYNC-OWNER",
    "AUTHZ/BADTOKEN-401",
    "AUTHZ/DATAPLANE-QUERY",
    "OPT/ACCESSOR-QUERY-01",
    "OPT/DATAPLANE-QUERY-01",
    "OPT/DATAPLANE-QUERY-02",
    "OPT/DATAPLANE-QUERY-03",
    "OPT/OBJLIST-QUERY-01",
    "AUTHZ/BORN-PRIVATE",
    "AUTHZ/OBJPRIVATE-DEFAULT",
    "AUTHZ/POLICY-REFUSED-FORMS",
    "AUTHZ/READ-HANDDOWN",
    "AUTHZ/READ-HANDDOWN-DELETE",
    "AUTHZ/LIST-ONLY",
    "AUTHZ/READ-UNLISTED",
    "AUTHZ/LIST-HANDDOWN",
    "AUTHZ/LIST-REFUSED-FORMS",
    "AUTHZ/CREATE-RIGHT-ONLY",
    "AUTHZ/CREATE-EXACT",
    "AUTHZ/CREATE-REFUSED-FORMS",
    "AUTHZ/CREATOR-OWN",
    "AUTHZ/CREATOR-NOT-OTHERS",
    "AUTHZ/CREATOR-REFUSED-FORMS",
    "AUTHZ/CREATOR-NO-VERB",
    "AUTHZ/VERB-ACCESS",
    "AUTHZ/CAS-NONREADER",
    "AUTHZ/UPDATE-NONREADER",
    "AUTHZ/UPDATE-COMPARE-ACL",
    "AUTHZ/OBJGETMANY-HIDDEN",
    "AUTHZ/OBJGETMANY-HIDDEN-PY",
    "AUTHZ/CASCADE-FAILCLOSED",
    "AUTHZ/CASCADE-PARITY",
    "AUTHZ/CASCADE-REFUSE-PARITY",
    "AUTHZ/COND-VERB-AUTHZ-FIRST",
    "AUTHZ/COND-VERB-CODE",
    "AUTHZ/COND-VERB-DEPLOY",
    "AUTHZ/COND-VERB-DEPLOY-ABSENT",
    "AUTHZ/COND-VERB-FACETS",
    "AUTHZ/CREATE-ONLY",
    "AUTHZ/DELEG-ACTOR",
    "AUTHZ/DELEG-ACTOR-NAMED-NOT-BOUND",
    "AUTHZ/DELEG-ACTOR-NO-MINT",
    "AUTHZ/DELEG-ACTOR-PY",
    "AUTHZ/DELEG-BOUND-NOT-FORGEABLE",
    "AUTHZ/DELEG-CEILING",
    "AUTHZ/DELEG-CLIENT",
    "AUTHZ/DELEG-CLIENT-SUBJECT",
    "AUTHZ/DELEG-ELEVATED-DOOR",
    "AUTHZ/DELEG-MCP-READONLY",
    "AUTHZ/DELEG-MCP-REVOKE",
    "AUTHZ/DELEG-MCP-WRITE",
    "AUTHZ/DELEG-ELEVATED-DOOR-POLICY",
    "AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE",
    "AUTHZ/DELEG-EVENT-ACTOR-FRAMES",
    "AUTHZ/DELEG-EXCHANGE",
    "AUTHZ/DELEG-EXCHANGE-MISMATCH",
    "AUTHZ/DELEG-EXPIRE",
    "AUTHZ/DELEG-GRANT-ANON",
    "AUTHZ/DELEG-GRANT-CRUD",
    "AUTHZ/DELEG-GRANT-NOT-YOURS",
    "AUTHZ/DELEG-GRANT-SELF-ACTOR",
    "AUTHZ/DELEG-NO-REDELEGATION",
    "AUTHZ/DELEG-PREFIXES-REFUSED",
    "AUTHZ/DELEG-PROVENANCE",
    "AUTHZ/DELEG-READONLY",
    "AUTHZ/DELEG-REFUSED-SURFACES",
    "AUTHZ/DELEG-REGISTRATION",
    "AUTHZ/DELEG-REVOKE",
    "AUTHZ/DELEG-ROLLBACK-RESTAMP",
    "AUTHZ/DELEG-SECRET-VALUE",
    "AUTHZ/DELEG-SUBTOKEN-NOT-A-PATH-IN",
    "AUTHZ/DELEG-TRACES",
    "AUTHZ/DELEG-TTL-CLAMP",
    "AUTHZ/EXEC-PUBLIC",
    "AUTHZ/EXEC-STRICT",
    "AUTHZ/FRESHKEY-OTHER-403",
    "AUTHZ/FRESHKEY-WILDCARD-403",
    "AUTHZ/HOOK-CODE-OWNER-ONLY",
    "AUTHZ/JS-COMPOSE-CALLER",
    "AUTHZ/JS-OTHER-403",
    "AUTHZ/KEEP-ON-REPLACE",
    "AUTHZ/MCP-ANON-TOOL-ERROR",
    "AUTHZ/MCP-BADTOKEN-401",
    "AUTHZ/MCP-OPERATION-OWNER",
    "AUTHZ/MCP-SUBTOKEN-REFUSED",
    "AUTHZ/OBJLIST-FILTER",
    "AUTHZ/OBJLIST-PREFIX",
    "AUTHZ/NONREADER-PRECONDITION",
    "AUTHZ/OBJPOL-ENFORCE",
    "AUTHZ/OBJPOL-FOREIGN-LISTS",
    "AUTHZ/OTHER-403",
    "AUTHZ/OWNER-01",
    "AUTHZ/OWNER-CLIENT-SUBJECT",
    "AUTHZ/OWNER-FIXED-OBJ",
    "AUTHZ/OWNER-FIXED-VERB",
    "AUTHZ/OWNER-GIVER-CODE",
    "AUTHZ/POLICY-NESTED-ANCHOR",
    "AUTHZ/POLICY-OWNER-ONLY",
    "AUTHZ/POLICY-READBACK-OWNER",
    "AUTHZ/PY-COMPOSE-CALLER",
    "AUTHZ/PY-OTHER-403",
    "AUTHZ/READ-INHERITED",
    "AUTHZ/READERS-COMPOSE",
    "AUTHZ/READERS-EXECUTE-LIVE",
    "AUTHZ/READERS-MATCHER-REFUSED-ELSEWHERE",
    "AUTHZ/READERS-MATCHER-VERB-POLICY",
    "AUTHZ/READERS-MGMT-READ",
    "AUTHZ/READERS-REGISTRATION",
    "AUTHZ/REDEPLOY-GRANTEE",
    "AUTHZ/REDEPLOY-MANAGE-403",
    "AUTHZ/REDEPLOY-NONGRANTEE-403",
    "AUTHZ/REDEPLOY-NONREADER-409",
    "AUTHZ/ROOT-SCOPE-DEFINE-403",
    "OPT/JSG-ASYNC-HANDLE",
    "OPT/JSG-ASYNC-PENDING",
    "OPT/JSG-ASYNC-REJECT",
    "OPT/JSG-ASYNC-VALUE",
    "OPT/JSG-ERR-CAUGHT",
    "OPT/JSG-ERR-MALFORMED-CODE",
    "OPT/JSG-ERR-OWN-CODE",
    "OPT/JSG-ERR-RETHROW",
    "OPT/JSG-ERR-SCRIPT-ERROR-CODE",
    "OPT/JSG-ERR-SERVER-CODE",
    "OPT/JSG-ERR-THROW",
    "OPT/JSG-ERR-UNCLOSED-TAG",
    "OPT/JSG-HANDLE-ABSENT",
    "OPT/JSG-HANDLE-APPLY",
    "OPT/JSG-HANDLE-NOT-FUNCTION",
    "OPT/JSG-HANDLE-REFUSED",
    "OPT/JSG-HANDLE-SYMBOL-KEY",
    "OPT/JSG-HTTP-HANDLE",
    "OPT/JSG-HTTP-INVOKE",
    "OPT/JSG-INPUT-EMPTY",
    "OPT/JSG-INPUT-UTF8",
    "OPT/JSG-INVOKE",
    "OPT/JSG-JOBS-AFTER-READ",
    "OPT/JSG-JOBS-ENTRY-THROWS",
    "OPT/JSG-JOBS-HANDLE",
    "OPT/JSG-JOBS-HANDLED",
    "OPT/JSG-JOBS-JOB-THROWS",
    "OPT/JSG-JOBS-ORDER",
    "OPT/JSG-JOBS-RUN",
    "OPT/JSG-JOBS-TOP-LEVEL",
    "OPT/JSG-JOBS-UNHANDLED",
    "OPT/JSG-PLAIN-HANDLE",
    "OPT/JSG-RETURN-BYTES",
    "OPT/JSG-RETURN-JSON",
    "OPT/JSG-RETURN-NONE",
    "OPT/JSG-RETURN-STRING",
    "OPT/JSG-RETURN-UNSERIALIZABLE",
    "OPT/PYG-ASYNC-DEF",
    "OPT/PYG-ERR-CAUGHT",
    "OPT/PYG-ERR-MALFORMED-CODE",
    "OPT/PYG-ERR-OWN-CODE",
    "OPT/PYG-ERR-RETHROW",
    "OPT/PYG-ERR-SCRIPT-ERROR-CODE",
    "OPT/PYG-ERR-SERVER-CODE",
    "OPT/PYG-ERR-THROW",
    "OPT/PYG-ERR-UNCLOSED-TAG",
    "OPT/PYG-HANDLE-ABSENT",
    "OPT/PYG-HANDLE-APPLY",
    "OPT/PYG-HANDLE-REFUSED",
    "OPT/PYG-HTTP-HANDLE",
    "OPT/PYG-HTTP-INVOKE",
    "OPT/PYG-INPUT-EMPTY",
    "OPT/PYG-INPUT-UTF8",
    "OPT/PYG-INVOKE",
    "OPT/PYG-PLAIN-HANDLE",
    "OPT/PYG-RETURN-BIG-INT",
    "OPT/PYG-RETURN-BYTES",
    "OPT/PYG-RETURN-JSON",
    "OPT/PYG-RETURN-NONE",
    "OPT/PYG-RETURN-STRING",
    "OPT/COMPUTE",
    "OPT/COMPUTE-TREE",
    "OPT/WSCOPE-ROWS",
    "OPT/WSCOPE-INSIDE",
    "OPT/WSCOPE-SAME-ANSWER",
    "OPT/WSCOPE-SET",
    "OPT/WSCOPE-SETAT",
    "OPT/WSCOPE-SETATIF",
    "OPT/WSCOPE-UPDATEAT",
    "OPT/WSCOPE-UPDATEATIF",
    "OPT/WSCOPE-REMOVE",
    "OPT/WSCOPE-REMOVEAT",
    "OPT/WSCOPE-REMOVEATIF",
    "OPT/WSCOPE-SETBYTES",
    "OPT/WSCOPE-SETBYTESAT",
    "OPT/WSCOPE-SETSUBJECT",
    "OPT/WSCOPE-SETSUBJECTAT",
    "OPT/WSCOPE-CREATE",
    "OPT/WSCOPE-SHARED",
    "OPT/WSCOPE-PUBLISH",
    "OPT/WSCOPE-PUT",
    "OPT/WSCOPE-PATCH",
    "OPT/WSCOPE-DELETE",
    "OPT/WSCOPE-400-SYNTAX",
    "OPT/WSCOPE-400-EMPTY",
    "OPT/WSCOPE-400-TOO-MANY",
    "OPT/WSCOPE-400-ADDRESSABLE",
    "OPT/WSCOPE-400-ROUTE",
    "OPT/WSCOPE-NONE",
    "OPT/WSCOPE-FUNCTION",
    "OPT/WSCOPE-COMPOSED",
    "OPT/WSCOPE-RUNS-AS-OWN",
    "OPT/WSCOPE-RUNS-AS-OTHER",
    "OPT/WSCOPE-RUNS-AS-OTHER-COMPOSED",
    "OPT/WSCOPE-ECHO",
    "AUTHZ/ROOT-SCOPE-REPLACE-403",
    "AUTHZ/RUNS-AS-OWNER",
    "AUTHZ/SUBDELIVER-DELETE",
    "AUTHZ/SUBDELIVER-REVOKE",
    "AUTHZ/SUBREG-ATTENUATED",
    "AUTHZ/SUBREG-HIDDEN",
    "AUTHZ/SUBREG-RUNAS",
    "AUTHZ/VND-EXEC",
    "AUTHZ/VND-EXEC-COMPOSE",
    "AUTHZ/VND-HIDDEN",
    "AUTHZ/WRITE-AUTHORITY-OWNER-403",
    "COMPOSE/CALLS-COMMA",
    "COMPOSE/EDGE-KIND",
    "COMPOSE/PATTERN-RAO",
    "CONS/ATOMIC-DISCARD",
    "CORE/ADDR-01",
    "CORE/ADDR-02",
    "CORE/ADDR-03",
    "CORE/ADDR-04",
    "CORE/ADDR-05",
    "CORE/ADDR-06",
    "CORE/ADDR-07",
    "CORE/CALLS-SCHEME-01",
    "CORE/PATH-UTF8-01",
    "CORE/PATH-UTF8-02",
    "CORE/BASE-01",
    "CORE/BASE-02",
    "CORE/BASE-03",
    "CORE/CORS-01",
    "CORE/BASE-04",
    "CORE/CONS-01",
    "CORE/DISC-01",
    "CORE/DISC-02",
    "CORE/DISC-03",
    "CORE/DISC-04",
    "CORE/ERR-01",
    "CORE/FNCOND-01",
    "CORE/LIM-01",
    "CORE/LIM-02",
    "CORE/LIM-04",
    "CORE/LIM-05",
    "CORE/COMPLIMIT-TOKEN",
    "CORE/META-ENTRY",
    "CORE/METH-01",
    "CORE/METH-02",
    "CORE/METH-03",
    "CORE/METH-04",
    "CORE/METH-05",
    "CORE/METH-06",
    "CORE/METH-07",
    "CORE/METH-08",
    "CORE/METH-09",
    "CORE/OBJBIND-IMPLICIT-DELETE",
    "CORE/OBJBIND-TOKEN",
    "CORE/QINPUT-01",
    "CORE/QINPUT-02",
    "CORE/QUERY-01",
    "CORE/QUERY-02",
    "CORE/QUERY-03",
    "CORE/QUERY-04",
    "CORE/RES-01",
    "CORE/RES-02",
    "CORE/WILDCARD-NAME-01",
    "OPT/WILDCARD-PROP-01",
    "CORE/RES-03",
    "CORE/RES-04",
    "CORE/RES-05",
    "CORE/RESERVED-DELEG-AUD-01",
    "CORE/RESERVED-READSET-01",
    "CORE/VPROP-HEAD",
    "CORE/VPROP-QUERY",
    "DISC/IDENTITY-CONSISTENCY",
    "DISC/REFERENCE-DEPLOYMENT",
    "DISC/VERB-SUB-READ-GATE",
    "DISCOVERY/BADTOKEN-401",
    "DISCOVERY/EXEC-ONLY",
    "DISCOVERY/FILTERED",
    "DISCOVERY/HIDDEN-INVOKE-403",
    "DISCOVERY/READERS",
    "DISCOVERY/SUBTOKEN-EMPTY",
    "DISCOVERY/VARY",
    "IDENT/GROUPS",
    "IDENT/INVOKER",
    "IDENT/INVOKER-PY",
    "IDENT/INVOKER-CHAIN",
    "IDENT/CLAIM-SUB",
    "IDENT/CLAIM-SUB-PY",
    "IDENT/INVOKER-PAIRWISE",
    "IDENT/INVOKER-PAIRWISE-PY",
    "IDENT/PAIRWISE",
    "IDENT/PAIRWISE-PY",
    "IDENT/REAL",
    "IDENT/REAL-PY",
    "IDENT/REQUIRES-REAL",
    "IDENT/REQUIRES-REAL-PY",
    "IDENT/SUBJECT-KIND",
    "IDENT/SUBJECT-KIND-PY",
    "OBJ/READ-TIER-GET",
    "OBJ/READ-TIER-IMPLIED",
    "OBJ/READ-TIER-WRITE-REFUSED",
    "OBJ/SET-SUBJECT",
    "OBJ/SET-SUBJECT-PY",
    "OPENAPI/FILTERED",
    "OPT/ACCESSOR-CREATE",
    "OPT/ACCESSOR-FALLBACK",
    "OPT/ACCESSOR-GET",
    "OPT/ACCESSOR-KIND",
    "OPT/ACCESSOR-LIST",
    "OPT/ACCESSOR-PATCH-FALLTHROUGH",
    "OPT/ADMIN-CKPT-01",
    "OPT/ADMIN-REOWN-01",
    "OPT/ADMIN-REOWN-02",
    "OPT/ADMIN-RESET-01",
    "OPT/ASYNC-01",
    "OPT/ASYNC-02",
    "OPT/ASYNC-03",
    "OPT/ATOMICCOND-01",
    "OPT/ATOMICCOND-02",
    "OPT/ATOMICCOND-03",
    "OPT/CAP-01",
    "OPT/CAS-DEFAULT",
    "OPT/CAS-INHERITED",
    "OPT/CODE-01",
    "OPT/CODE-02",
    "OPT/CODE-03",
    "OPT/CODE-04",
    "OPT/CODE-OVERRIDE-01",
    "OPT/CODE-OVERRIDE-02",
    "OPT/CODE-OVERRIDE-03",
    "OPT/CODE-OVERRIDE-04",
    "OPT/CODE-OVERRIDE-05",
    "OPT/CODE-OVERRIDE-06",
    "OPT/COMP-01",
    "OPT/COMP-02",
    "OPT/COMP-03",
    "OPT/COMP-04",
    "OPT/COMP-05",
    "OPT/COMP-06",
    "OPT/COMPLIMIT-FITS",
    "OPT/COMPLIMIT-FUEL",
    "OPT/COMPLIMIT-INVALID",
    "OPT/COMPLIMIT-LAST",
    "OPT/COMPLIMIT-OWN",
    "OPT/COMPLIMIT-PASSED-ON",
    "OPT/COMPLIMIT-TIME",
    "OPT/COND-01",
    "OPT/COND-02",
    "OPT/COND-03",
    "OPT/ETAG-POLICY-01",
    "OPT/ETAG-POLICY-02",
    "OPT/ETAG-POLICY-03",
    "OPT/ETAG-POLICY-BIN",
    "OPT/BINARY-01",
    "OPT/BINARY-02",
    "OPT/BINARY-03",
    "OPT/BINARY-04",
    "OPT/BINARY-COND-01",
    "OPT/BINARY-COND-02",
    "OPT/DATAPLANE-CREATE-201",
    "OPT/DATAPLANE-CREATE-201-BLOB",
    "OPT/DATAPLANE-01",
    "OPT/DATAPLANE-02",
    "OPT/DATAPLANE-03",
    "OPT/DATAPLANE-04",
    "OPT/DATAPLANE-RESERVED-01",
    "OPT/DATAPLANE-RESERVED-02",
    "OPT/DATAPROP-01",
    "OPT/DATAPROP-02",
    "OPT/DATAPROP-03",
    "OPT/DATAPROP-ABORT-JS",
    "OPT/DATAPROP-ABORT-PY",
    "OPT/DATAPROP-ADDUP-01",
    "OPT/DATAPROP-KEPT-01",
    "OPT/DATAPROP-MAXBYTES-01",
    "OPT/DATAPROP-NARROW-01",
    "OPT/DATAPROP-NARROW-02",
    "OPT/DATAPROP-NARROW-03",
    "OPT/DATAPROP-SHAPE-01",
    "OPT/DATAPROP-SHAPE-02",
    "OPT/DATAPROP-SHARED-RACE",
    "OPT/EVENT-BINARY",
    "OPT/EVENT-EPHEMERAL-01",
    "OPT/EVENT-EPHEMERAL-02",
    "OPT/EVENT-EPHEMERAL-03",
    "OPT/EVENT-EPHEMERAL-04",
    "OPT/EVENT-EPHEMERAL-05",
    "OPT/EVENT-EPHEMERAL-UNKNOWN",
    "OPT/EVENT-GAP-FRAME",
    "OPT/EVENT-GAP-SIGNAL",
    "OPT/EVENT-NAME-RULE",
    "OPT/EVENT-ONDELETE-SUBTREE-GATE",
    "OPT/EVENT-ONDELETE-TOPIC-GATE",
    "OPT/EVENT-PAYLOAD-OBJECT",
    "OPT/EVENT-PUBLISH",
    "OPT/EVENT-PUBLISH-LIST-DEFAULT",
    "OPT/EVENT-PUBLISH-LIST-FORM",
    "OPT/EVENT-PUBLISH-LIST-REFUSES",
    "OPT/EVENT-PUBLISH-LIST-UNKNOWN",
    "OPT/EVENT-PUBLISHER-ESCAPE",
    "OPT/EVENT-PUBLISHER-SSE",
    "OPT/EVENT-PUBLISHER-VERB-SSE",
    "OPT/EVENT-REPLAY-AUTHZ-FLOOR",
    "OPT/EVENT-RESERVED-NAMES",
    "OPT/EVENT-SSE-GATE",
    "OPT/FAILDETAIL-ASYNC",
    "OPT/FAILDETAIL-COMPOSED",
    "OPT/FAILDETAIL-JS",
    "OPT/FAILDETAIL-PY",
    "OPT/FAILDETAIL-TRAP",
    "OPT/FNCOND-ACCESSOR-01",
    "OPT/HOOK-BINARY",
    "OPT/HOOK-NO-FAIL-TRIGGER",
    "OPT/HOOK-ONCREATE",
    "OPT/HOOK-READ-GATE",
    "OPT/HOOK-CHAIN-BOUND",
    "OPT/HOOKNAME-01",
    "OPT/HOST-API-ROOT",
    "OPT/HTTPV-ABSENT",
    "OPT/HTTPV-ASYNC",
    "OPT/HTTPV-CACHING",
    "OPT/HTTPV-COMMIT",
    "OPT/HTTPV-COMPOSE",
    "OPT/HTTPV-CONTENT-TYPE",
    "OPT/HTTPV-DEPLOY-PARAMS",
    "OPT/HTTPV-DISCOVERY-SERVICE",
    "OPT/HTTPV-DISCOVERY-VERB",
    "OPT/HTTPV-GUEST-DECL",
    "OPT/HTTPV-HEADERS",
    "OPT/HTTPV-IDEMPOTENCY",
    "OPT/HTTPV-LOCATION",
    "OPT/HTTPV-LOCATION-GRANT",
    "OPT/HTTPV-LOCATION-RELATIVE",
    "OPT/HTTPV-MCP-BINARY",
    "OPT/HTTPV-MCP-RESPONSE",
    "OPT/HTTPV-REQUEST-ACCESS",
    "OPT/HTTPV-QUERY-DEPLOY",
    "OPT/HTTPV-QUERY-DISCOVERY",
    "OPT/HTTPV-QUERY-FRAMES",
    "OPT/HTTPV-QUERY-READ",
    "OPT/HTTPV-QUERY-REFUSE",
    "OPT/HTTPV-QUERY-STAR",
    "OPT/HTTPV-REQUEST-FRAMES",
    "OPT/HTTPV-SCRIPT-NO-HTTP-TRAPS",
    "OPT/HTTPV-SETTER-STICKY",
    "OPT/HTTPV-STATUS-BASELINE",
    "OPT/HTTPV-STATUS-REFUSED",
    "OPT/IDEM-IN-FLIGHT",
    "OPT/IDEM-ASYNC",
    "OPT/DEPLOY-UNKNOWN-PARAM",
    "OPT/DEPLOY-KIND-REQUIRED",
    "OPT/DEPLOY-LANGUAGE",
    "OPT/SECRETS-ABSENT",
    "OPT/SECRETS-BIND-CONNECTOR",
    "OPT/SECRETS-BIND-WEBHOOK",
    "OPT/SECRETS-BIRTH-POLICY",
    "OPT/SECRETS-CODE",
    "OPT/SECRETS-CREATE-AUTHORITY",
    "OPT/SECRETS-CREDENTIALS",
    "OPT/SECRETS-CRUD",
    "OPT/SECRETS-FACET",
    "OPT/SECRETS-HIDDEN",
    "OPT/SECRETS-INHERITED-USE",
    "OPT/SECRETS-LATER-ANCHOR",
    "OPT/SECRETS-LIST",
    "OPT/SECRETS-LISTS-CONNECTORS",
    "OPT/SECRETS-LISTS-VERIFIERS",
    "OPT/SECRETS-MERGE",
    "OPT/SECRETS-METHODS",
    "OPT/SECRETS-NAMES",
    "OPT/SECRETS-NO-HOOK",
    "OPT/SECRETS-OBJECT-APART",
    "OPT/SECRETS-POLICY-FORMS",
    "OPT/SECRETS-PRECONDITION",
    "OPT/SECRETS-PRECONDITION-NONREADER",
    "OPT/SECRETS-QUERY",
    "OPT/SECRETS-REFUSED-BODY",
    "OPT/SECRETS-SUBTOKEN",
    "OPT/SECRETS-SYNC",
    "OPT/SECRETS-UNLISTED",
    "OPT/SECRETS-VALUE-HIDDEN",
    "OPT/SECRETS-WSCOPE",
    "OPT/WEBHOOK-GITHUB",
    "OPT/WEBHOOK-IN-FLIGHT",
    "OPT/WEBHOOK-METHOD",
    "OPT/WEBHOOK-SLACK",
    "OPT/WEBHOOK-STANDARD",
    "OPT/WEBHOOK-STRIPE",
    "OPT/JS-COMPOSE-DENY",
    "OPT/LEADSLASH-MCP",
    "OPT/LEADSLASH-TOPIC",
    "OPT/LEADSLASH-VERB",
    "OPT/MCP-GET-OPERATION",
    "OPT/MCP-RESULT-TEXT",
    "OPT/MCP-RESULT-UNDECLARED",
    "OPT/MCP-TOOLS",
    "OPT/MCP-WRONG-KIND",
    "OPT/JS-OBJECT-DENY",
    "OPT/GRANT-FLAGS",
    "OPT/LIM-03",
    "OPT/OBJACCESS-01",
    "OPT/OBJACCESS-02",
    "OPT/OBJACCESS-03",
    "OPT/OBJACCESS-04",
    "OPT/OBJACCESS-05",
    "OPT/OBJACCESS-06",
    "OPT/OBJACCESS-INHERIT-01",
    "OPT/OBJACCESS-SCOPE-01",
    "OPT/OBJACCESS-GRANT-01",
    "OPT/DELETE-REFUSE-CASCADE",
    "OPT/OBJBIND-01",
    "OPT/OBJBIND-CASCADE",
    "OPT/OBJBIND-ELEVATED-DELETE",
    "OPT/OBJBIND-GATE",
    "OPT/OBJBIND-KEPT-RULE",
    "OPT/OBJBIND-LEADING-WILDCARD",
    "OPT/OBJDELETE-01",
    "OPT/OBJDELETE-AUTHORITY",
    "OPT/OBJDELETE-FUNCTION",
    "OPT/OBJDELETE-NOTFOUND",
    "OPT/OBJDELETE-PATTERN",
    "OPT/OBJDELETE-READ",
    "OPT/OBJDELETE-STRICT",
    "OPT/OBJGETMANY-01",
    "OPT/OBJGETMANY-02",
    "OPT/OBJGETMANY-02-PY",
    "OPT/OBJLIST-01",
    "OPT/OBJLIST-PREFIX-01",
    "OPT/OBJLIST-PREFIX-02",
    "OPT/OBJLIST-TOKEN-01",
    "OPT/OBJPOL-READ-01",
    "OPT/OBJPOL-READ-02",
    "OPT/OBJPOL-READ-03",
    "OPT/OBJQUERY-01",
    "OPT/OBJQUERY-COMMITTED-01",
    "OPT/OBJQUERY-MASK-01",
    "OPT/OBJQUERY-ORDER-01",
    "OPT/OBJQUERY-ORDER-02",
    "OPT/OBJQUERY-PREFIX-01",
    "OPT/OBJQUERY-PREFIX-02",
    "OPT/OBJQUERY-SELECT-01",
    "OPT/OBJREMOVE-01",
    "OPT/OBJREMOVEBYTES-01",
    "OPT/OBJREMOVEIF-01",
    "OPT/OBJSHAPE-COMMITTED-01",
    "OPT/OBJUPDATE-01",
    "OPT/OBJWRITE-RESERVED-NAME",
    "OPT/OPENAPI-01",
    "OPT/OPS-LIST-01",
    "OPT/OPTS-01",
    "OPT/OPTS-02",
    "OPT/POL-01",
    "OPT/POL-02",
    "OPT/PRES-KIND-01",
    "OPT/PRES-VIEW-01",
    "OPT/PRODUCES-01",
    "OPT/PROPDEF-01",
    "OPT/PROPDEF-02",
    "OPT/PROPDEF-03",
    "OPT/PUTNULL-01",
    "OPT/PUTNULL-02",
    "OPT/PUTNULL-03",
    "OPT/PUTNULL-04",
    "OPT/PUTNULL-05",
    "OPT/PUTNULL-FINAL",
    "OPT/PY-COMPOSE-DENY",
    "OPT/PY-OBJECT-DENY",
    "OPT/QINPUT-ACCESSOR-01",
    "OPT/REQUIRES-01",
    "OPT/TYPED-01",
    "OPT/TYPED-02",
    "OPT/TYPED-03",
    "OPT/VERB-DESCRIPTION",
    "OPT/VERB-OWNED-01",
    "OPT/VERB-OWNED-02",
    "OPT/VERB-OWNED-03",
    "OPT/VERB-OWNED-04",
    "OPT/VERB-SCHEMAS-01",
    "OPT/VERB-SCHEMAS-02",
    "OPT/VERB-SCHEMAS-03",
    "OPT/VND-01",
    "OPT/VND-02",
    "OPT/VND-03",
    "OPT/VND-04",
    "OPT/VND-05",
    "OPT/VND-06",
    "OPT/VND-07",
    "OPT/VND-08",
    "REC/IDEM-01",
    "REG/OUTCOMES",
    "REG/SCHEDULE-CRUD",
    "REG/SCHEDULE-DUE-AT",
    "REG/SCHEDULE-STRICT",
    "REG/SUBSCRIPTION-FIRES",
    "REG/SUBSCRIPTION-PUBLISHER",
    "REG/SUBSCRIPTION-PUBLISHER-HOST",
    "REG/SUBSCRIPTION-STRICT",
];

/// RD2 renames exactly these three (the checks that test moving features).
const RENAMED: [&str; 3] = ["CORE/METH-07", "CORE/OBJBIND-TOKEN", "CORE/OBJBIND-IMPLICIT-DELETE"];
/// Their new ids: the extension checks are token-gated, so they take the `OPT/` prefix.
const RENAMED_TO: [(&str, Doc, &str); 3] = [
    ("OPT/EVENT-PURE-PUBLISH", Doc::Events, "CORE/METH-07"),
    ("OPT/OBJBIND-TOKEN", Doc::Objects, "CORE/OBJBIND-TOKEN"),
    ("OPT/OBJBIND-IMPLICIT-DELETE", Doc::Objects, "CORE/OBJBIND-IMPLICIT-DELETE"),
];

fn runner_source() -> String {
    let src = include_str!("main.rs").replace("\r\n", "\n");
    match src.split_once("#[cfg(test)]\nmod tests") {
        // The groups in their own files register ids at their call sites like any other.
        Some((head, _)) => [
            head,
            include_str!("write_scope.rs"),
            include_str!("guest_contract.rs"),
            include_str!("failure_detail.rs"),
            include_str!("compose_limits.rs"),
            include_str!("compute.rs"),
            include_str!("secrets.rs"),
        ]
        .join("\n")
        .replace("\r\n", "\n"),
        None => panic!("the test module marker moved; update runner_source"),
    }
}

/// The ids at the call sites in `src` whose first argument is a string literal.
fn call_ids(src: &str, call: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(at) = rest.find(call) {
        rest = &rest[at + call.len()..];
        if let Some(lit) = rest.trim_start().strip_prefix('"') {
            if let Some(end) = lit.find('"') {
                out.push(lit[..end].to_string());
            }
        }
    }
    out
}

/// Every check id the runner registers: run, conditional-run, skip and fail sites, plus the
/// `for id in [...]` arrays that skip several at once. The table itself is not a call site.
fn registered_ids() -> std::collections::BTreeSet<String> {
    let src = runner_source();
    let mut ids = std::collections::BTreeSet::new();
    for call in ["r.run(", "r.run_cond(", "r.skip(", "r.fail("] {
        ids.extend(call_ids(&src, call));
    }
    let mut rest = src.as_str();
    while let Some(at) = rest.find("for id in [") {
        rest = &rest[at + "for id in [".len()..];
        let Some(end) = rest.find(']') else { break };
        ids.extend(rest[..end].split('"').skip(1).step_by(2).map(String::from));
    }
    ids
}

fn row(id: &str) -> &'static crate::CheckDoc {
    check_doc(id).unwrap_or_else(|| panic!("no table row for check id {id}"))
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

/// Table completeness, heading validity, printed labels, and document span.
#[test]
fn check_docs_table_completeness_headings_and_labels() {
    let registered = registered_ids();
    assert!(registered.len() > 150, "the scan found only {} ids; the call patterns drifted", registered.len());

    // D17: one table maps EVERY check id to its defining document; no duplicates, missing, or orphans.
    let mut seen = std::collections::BTreeMap::<&str, usize>::new();
    for r in CHECK_DOCS {
        *seen.entry(r.id).or_default() += 1;
    }
    let dup: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).map(|(id, _)| *id).collect();
    assert!(dup.is_empty(), "ids with more than one row: {dup:?}");
    let missing: Vec<_> = registered.iter().filter(|id| !seen.contains_key(id.as_str())).collect();
    assert!(missing.is_empty(), "registered checks with no row: {missing:?}");
    let orphans: Vec<_> = seen.keys().filter(|id| !registered.contains(**id)).collect();
    assert!(orphans.is_empty(), "rows for ids no check registers: {orphans:?}");

    // Every non-Restactd row's section exists in SPEC_HEADINGS; printed label derives from row.
    assert!(SPEC_HEADINGS.iter().all(|(slug, _)| *slug != "restactd"));
    let mut bad = Vec::new();
    for r in CHECK_DOCS {
        assert_eq!(check_label(r.id), format!("{} §{}", r.doc.slug(), r.section), "label of {}", r.id);
        if r.doc == Doc::Restactd {
            continue;
        }
        let heads = SPEC_HEADINGS
            .iter()
            .find(|(slug, _)| *slug == r.doc.slug())
            .map(|(_, h)| *h)
            .unwrap_or_else(|| panic!("no heading list for document {}", r.doc.slug()));
        if !heads.contains(&r.section) {
            bad.push(format!("{} -> {} / {:?}", r.id, r.doc.slug(), r.section));
        }
    }
    assert!(bad.is_empty(), "rows whose section is not a heading of their document:\n{}", bad.join("\n"));
    assert_eq!(check_label("CORE/DISC-01"), "core §Discovery");

    // Table spans all covered documents.
    for doc in [Doc::Core, Doc::Objects, Doc::Events, Doc::Delegation, Doc::HttpVerbs, Doc::Mcp] {
        assert!(CHECK_DOCS.iter().any(|r| r.doc == doc), "no check is defined by {}", doc.slug());
    }
}

/// D17: only the three ids that test moving features change, and all three moved out of core.
#[test]
fn renamed_check_ids_and_core_exclusion() {
    for old in RENAMED {
        assert!(check_doc(old).is_none(), "{old} must be renamed away");
        assert!(!registered_ids().contains(old), "{old} is still registered");
    }
    for (new, doc, _) in RENAMED_TO {
        assert!(new.starts_with("OPT/"), "{new}: a token-gated extension check takes the OPT/ prefix");
        assert_eq!(row(new).doc, doc, "{new} belongs to {}", doc.slug());
        assert_ne!(row(new).doc, Doc::Core, "{new} tests an extension's feature");
        assert!(!Profile::Core.includes(new), "--profile core must not run {new}");
        assert!(registered_ids().contains(new), "{new} is not registered");
    }
    let kept: std::collections::BTreeSet<&str> =
        LEGACY_IDS.iter().copied().filter(|id| !RENAMED.contains(id)).collect();
    let now: std::collections::BTreeSet<&str> =
        CHECK_DOCS.iter().map(|r| r.id).filter(|id| !RENAMED_TO.iter().any(|(n, _, _)| n == id)).collect();
    let dropped: Vec<_> = kept.difference(&now).collect();
    let added: Vec<_> = now.difference(&kept).collect();
    assert!(dropped.is_empty(), "ids that vanished or were renamed: {dropped:?}");
    assert!(added.is_empty(), "ids that appeared beyond the three renames: {added:?}");
}

/// Document and section mappings for core, delegation, and moved sections.
#[test]
fn document_and_section_mappings() {
    // Core rows that must be included in `--profile core`.
    let core_cases: &[(&str, &str)] = &[
        ("OPT/EVENT-RESERVED-NAMES", "Grammar"),
        ("AUTHZ/OWNER-FIXED-OBJ", "Ownership is fixed"),
        ("AUTHZ/OWNER-FIXED-VERB", "Ownership is fixed"),
        ("AUTHZ/OWNER-CLIENT-SUBJECT", "Ownership is fixed"),
        ("CORE/BASE-01", "Base URL"),
        ("CORE/BASE-02", "Base URL"),
        ("CORE/BASE-03", "Base URL"),
        ("CORE/BASE-04", "Security Considerations"),
        ("CORE/QINPUT-01", "Verb invocation (the bare verb)"),
        ("CORE/QINPUT-02", "Verb invocation (the bare verb)"),
        ("CORE/META-ENTRY", "Verb properties (the program itself)"),
        ("CORE/VPROP-HEAD", "Verb properties (the program itself)"),
        ("CORE/VPROP-QUERY", "Verb properties (the program itself)"),
        ("CORE/RESERVED-READSET-01", "Extension specifications"),
        ("CORE/RESERVED-DELEG-AUD-01", "Extension specifications"),
        ("CORE/LIM-01", "Resource Limits"),
        ("CORE/LIM-02", "Resource Limits"),
        ("CORE/LIM-04", "Resource Limits"),
        ("CORE/LIM-05", "Resource Limits"),
    ];
    for (id, section) in core_cases {
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::Core, *section), "{id}");
        assert!(Profile::Core.includes(id), "--profile core must run {id}");
    }

    // Delegation rows (34 AUTHZ/DELEG-* ids, three of them Mcp, + 3 recovery/subtoken rows), all excluded from core.
    let deleg: Vec<&str> = LEGACY_IDS.iter().copied().filter(|id| id.starts_with("AUTHZ/DELEG-")).collect();
    assert_eq!(deleg.len(), 34, "the base has 34 AUTHZ/DELEG-* checks");
    for id in deleg {
        let want = match id {
            "AUTHZ/DELEG-CLIENT" | "AUTHZ/DELEG-CLIENT-SUBJECT" => "Client actors",
            "AUTHZ/DELEG-PROVENANCE" => "The provenance facet",
            // The MCP draft defines these three (pinned in the mcp test below).
            "AUTHZ/DELEG-MCP-READONLY" | "AUTHZ/DELEG-MCP-WRITE" | "AUTHZ/DELEG-MCP-REVOKE" => continue,
            _ => "Delegated tokens",
        };
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::Delegation, want), "{id}");
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
    }
    for (id, want) in [
        ("OPT/ADMIN-REOWN-01", "Operator ownership recovery"),
        ("OPT/ADMIN-REOWN-02", "Operator ownership recovery"),
        ("DISCOVERY/SUBTOKEN-EMPTY", "Path-scoped sub-tokens"),
    ] {
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::Delegation, want), "{id}");
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
    }

    // Representative moved sections follow their new document.
    for (id, doc, section) in [
        ("CORE/DISC-01", Doc::Core, "Discovery"),
        ("CORE/ADDR-01", Doc::Core, "Addressing"),
        ("CORE/ADDR-03", Doc::Core, "Grammar"),
        ("CORE/ADDR-04", Doc::Core, "Grammar"),
        ("CORE/ADDR-05", Doc::Core, "Grammar"),
        ("CORE/ADDR-06", Doc::Core, "Grammar"),
        ("CORE/ADDR-07", Doc::Core, "Grammar"),
        ("CORE/CONS-01", Doc::Core, "Consistency"),
        ("CORE/ERR-01", Doc::Core, "Errors"),
        ("OPT/OBJLIST-01", Doc::Objects, "Object collection listing"),
        ("OPT/OBJBIND-GATE", Doc::Objects, "Object Binding"),
        ("OPT/ACCESSOR-GET", Doc::Objects, "Active Properties (Accessor Verbs)"),
        ("OPT/DATAPROP-NARROW-01", Doc::Objects, "Declared Data Properties"),
        ("DISC/VERB-SUB-READ-GATE", Doc::Events, "Verb subscriptions"),
    ] {
        let r = row(id);
        assert_eq!((r.doc, r.section), (doc, section), "{id}");
    }
}

/// The checks whose rule the MCP draft states are labelled with it: the delegated-token cells under
/// its own "Delegated tokens" section, the sub-token refusal under the "Requests" paragraph of the
/// facet section. The HTTP-verb MCP cells test http-verbs' own paragraph and stay there.
const MCP_ROWS: [(&str, &str); 13] = [
    ("AUTHZ/DELEG-MCP-READONLY", "Delegated tokens"),
    ("AUTHZ/DELEG-MCP-REVOKE", "Delegated tokens"),
    ("AUTHZ/DELEG-MCP-WRITE", "Delegated tokens"),
    ("AUTHZ/MCP-ANON-TOOL-ERROR", "Model Context Protocol Facet"),
    ("AUTHZ/MCP-BADTOKEN-401", "Model Context Protocol Facet"),
    ("AUTHZ/MCP-OPERATION-OWNER", "Model Context Protocol Facet"),
    ("AUTHZ/MCP-SUBTOKEN-REFUSED", "Model Context Protocol Facet"),
    ("OPT/LEADSLASH-MCP", "Model Context Protocol Facet"),
    ("OPT/MCP-GET-OPERATION", "Model Context Protocol Facet"),
    ("OPT/MCP-RESULT-TEXT", "Model Context Protocol Facet"),
    ("OPT/MCP-RESULT-UNDECLARED", "Model Context Protocol Facet"),
    ("OPT/MCP-TOOLS", "Model Context Protocol Facet"),
    ("OPT/MCP-WRONG-KIND", "Model Context Protocol Facet"),
];

#[test]
fn mcp_draft_rows_are_labelled_with_the_mcp_document() {
    assert_eq!(Doc::Mcp.slug(), "mcp");
    for (id, section) in MCP_ROWS {
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::Mcp, section), "{id}");
        assert_eq!(check_label(id), format!("mcp §{section}"), "{id}");
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
    }
    let mut got: Vec<&str> = CHECK_DOCS.iter().filter(|r| r.doc == Doc::Mcp).map(|r| r.id).collect();
    got.sort_unstable();
    let want: Vec<&str> = MCP_ROWS.iter().map(|(id, _)| *id).collect();
    assert_eq!(got, want, "the Doc::Mcp rows are exactly these; a new one is pinned here with its reasoning");
    for id in ["OPT/HTTPV-MCP-BINARY", "OPT/HTTPV-MCP-RESPONSE"] {
        assert_eq!(row(id).doc, Doc::HttpVerbs, "{id} tests the http-verbs draft's MCP paragraph");
    }
}

/// An extension's checks never leak into the core profile, and the core's checks all do.
#[test]
fn the_core_profile_selects_exactly_the_core_rows() {
    let core: Vec<&str> = CHECK_DOCS.iter().filter(|r| r.doc == Doc::Core).map(|r| r.id).collect();
    let rest: Vec<&str> = CHECK_DOCS.iter().filter(|r| r.doc != Doc::Core).map(|r| r.id).collect();
    assert!(core.len() >= 20, "only {} core rows; the core has far more checks than that", core.len());
    assert!(rest.len() >= 60, "only {} extension rows", rest.len());
    for id in &core {
        assert!(Profile::Core.includes(id), "{id} is core but the profile skips it");
    }
    for id in &rest {
        assert!(!Profile::Core.includes(id), "{id} is not core but the profile runs it");
    }
    for r in CHECK_DOCS {
        assert!(Profile::Full.includes(r.id), "the default profile runs every check; {} excluded", r.id);
    }
    assert!(!Profile::Core.includes("OPT/NO-SUCH-CHECK"));
}

/// CLI argument parsing (`--profile`, `--format`, errors) and terminal colour detection.
#[test]
fn cli_args_parsing_and_colour_policy() {
    use std::ffi::OsStr;

    let ok_cases: &[(&[&str], (Profile, Format))] = &[
        (&[], (Profile::Full, Format::Text)),
        (&["--profile", "core"], (Profile::Core, Format::Text)),
        (&["--format", "json"], (Profile::Full, Format::Json)),
        (&["--format", "text"], (Profile::Full, Format::Text)),
        (&["--format", "json", "--profile", "core"], (Profile::Core, Format::Json)),
    ];
    for (argv, want) in ok_cases {
        assert_eq!(parse_args(&args(argv)), Ok(*want), "argv={argv:?}");
    }

    let err_cases: &[(&[&str], Option<&str>)] = &[
        (&["--profile", "everything"], Some("everything")),
        (&["--profile"], None),
        (&["--no-such-flag"], Some("--no-such-flag")),
        (&["--format", "xml"], Some("xml")),
        (&["--format"], None),
    ];
    for (argv, must_contain) in err_cases {
        let e = parse_args(&args(argv)).expect_err(&format!("expected error for {argv:?}"));
        if let Some(needle) = must_contain {
            assert!(e.contains(needle), "argv={argv:?}: expected {needle:?} in {e:?}");
        }
    }

    assert!(!colour(false, None), "a pipe gets no colour");
    assert!(colour(true, None), "a terminal gets colour");
    assert!(colour(true, Some(OsStr::new(""))), "an empty NO_COLOR is unset (no-color.org)");
    assert!(!colour(true, Some(OsStr::new("1"))), "a set NO_COLOR turns colour off");
}

// ---- core tokens (#811: the tokens the core requires) -----------------------------------------

/// The `Token` column of the "Core tokens" table in `registries/feature-tokens.md` at
/// restact/restact commit ac7a73370.
const SPEC_CORE_TOKENS: &[&str] = &["query-input"];

fn feats(v: &[&str]) -> HashSet<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn core_tokens_and_token_gating() {
    assert_eq!(CORE_TOKENS, SPEC_CORE_TOKENS);
    assert_eq!(CORE_TOKENS, ["query-input"]);

    assert_eq!(missing_core_tokens(Profile::Core, &feats(&[])), vec!["query-input"]);
    assert_eq!(missing_core_tokens(Profile::Core, &feats(&["event-subscriptions"])), vec!["query-input"]);
    assert!(missing_core_tokens(Profile::Core, &feats(&["query-input"])).is_empty());
    assert!(missing_core_tokens(Profile::Full, &feats(&[])).is_empty());

    let none = feats(&[]);
    assert!(!skips_for_token(Profile::Core, "query-input", &none), "a core-token check must run under --profile core");
    assert!(
        skips_for_token(Profile::Core, "event-subscriptions", &none),
        "a non-core token still gates under the profile"
    );
    assert!(skips_for_token(Profile::Full, "query-input", &none), "the default run still skips an unadvertised token");
    assert!(!skips_for_token(Profile::Full, "query-input", &feats(&["query-input"])));
    assert!(!skips_for_token(Profile::Core, "event-subscriptions", &feats(&["event-subscriptions"])));
    assert!(skips_for_token(Profile::Full, "verb-http-handler", &none));
    assert!(!skips_for_token(Profile::Full, "verb-http-handler", &feats(&["verb-http-handler"])));
}

// ---- restactd-defined checks (behaviour no draft defines yet) ---------------------------------

const RESTACTD_ROWS: [(&str, &str); 9] = [
    ("OPT/ADMIN-RESET-01", "admin-reset"),
    ("OPT/DATAPROP-KEPT-01", "data-properties"),
    ("OPT/OBJBIND-KEPT-RULE", "object-binding"),
    ("OPT/EVENT-ONDELETE-TOPIC-GATE", "event-subscriptions"),
    ("OPT/EVENT-PUBLISH-LIST-DEFAULT", "event-publish-policy"),
    ("OPT/EVENT-PUBLISH-LIST-FORM", "event-publish-policy"),
    ("OPT/EVENT-PUBLISH-LIST-REFUSES", "event-publish-policy"),
    ("OPT/EVENT-PUBLISH-LIST-UNKNOWN", "event-publish-policy"),
    ("OPT/OPS-LIST-01", "operations-listing"),
];

#[test]
fn restactd_defined_rows_allowlist_and_profile_exclusion() {
    assert_eq!(Doc::Restactd.slug(), "restactd");
    let mut got: Vec<(&str, &str)> =
        CHECK_DOCS.iter().filter(|r| r.doc == Doc::Restactd).map(|r| (r.id, r.section)).collect();
    got.sort_unstable();
    let mut want = RESTACTD_ROWS.to_vec();
    want.sort_unstable();
    assert_eq!(got, want);
    for (id, token) in RESTACTD_ROWS {
        assert_eq!(check_label(id), format!("restactd §{token}"));
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
        assert!(Profile::Full.includes(id), "the default run still runs {id}");
    }
}

/// The HTTP Verbs extension's checks, each with the section of `draft-byrd-restact-http-verbs-00`.
const HTTP_VERB_ROWS: [(&str, &str); 29] = [
    ("OPT/HTTPV-ABSENT", "Feature tokens and absent servers"),
    ("OPT/HTTPV-ASYNC", "Other entries"),
    ("OPT/HTTPV-CACHING", "Caching and validators"),
    ("OPT/HTTPV-COMMIT", "The commit predicate"),
    ("OPT/HTTPV-COMPOSE", "Other entries"),
    ("OPT/HTTPV-CONTENT-TYPE", "Content type and body"),
    ("OPT/HTTPV-DEPLOY-PARAMS", "Deployment parameters"),
    ("OPT/HTTPV-DISCOVERY-SERVICE", "Discovery"),
    ("OPT/HTTPV-DISCOVERY-VERB", "Discovery"),
    ("OPT/HTTPV-GUEST-DECL", "The guest contract"),
    ("OPT/HTTPV-HEADERS", "Response header fields"),
    ("OPT/HTTPV-IDEMPOTENCY", "Other entries"),
    ("OPT/HTTPV-LOCATION", "The Location field"),
    ("OPT/HTTPV-LOCATION-GRANT", "The Location field"),
    ("OPT/HTTPV-LOCATION-RELATIVE", "The Location field"),
    ("OPT/HTTPV-MCP-BINARY", "Other entries"),
    ("OPT/HTTPV-MCP-RESPONSE", "Other entries"),
    ("OPT/HTTPV-REQUEST-ACCESS", "Request access"),
    ("OPT/HTTPV-REQUEST-FRAMES", "Request access"),
    ("OPT/HTTPV-QUERY-DEPLOY", "Declared query parameters"),
    ("OPT/HTTPV-QUERY-DISCOVERY", "Declared query parameters"),
    ("OPT/HTTPV-QUERY-FRAMES", "Declared query parameters"),
    ("OPT/HTTPV-QUERY-READ", "Declared query parameters"),
    ("OPT/HTTPV-QUERY-REFUSE", "Declared query parameters"),
    ("OPT/HTTPV-QUERY-STAR", "Declared query parameters"),
    ("OPT/HTTPV-SCRIPT-NO-HTTP-TRAPS", "The guest contract"),
    ("OPT/HTTPV-SETTER-STICKY", "The guest contract"),
    ("OPT/HTTPV-STATUS-BASELINE", "Status"),
    ("OPT/HTTPV-STATUS-REFUSED", "Status"),
];

/// Every verb may read the API root, so its check is core and gated on its own token alone: a server without HTTP
/// verbs still runs it, and one without the token skips it.
#[test]
fn api_root_row_is_core_and_gated_on_its_own_token() {
    let id = "OPT/HOST-API-ROOT";
    let r = row(id);
    assert_eq!((r.doc, r.section), (Doc::Core, "The API root's path"));
    assert!(registered_ids().contains(id), "{id} is in the table but no check registers it");

    let src = runner_source();
    let body = src.split("fn api_root_checks(").nth(1).and_then(|s| s.split("\n}\n").next()).expect("the check moved");
    assert!(body.contains("let api_tok = \"host-api-root\";"), "{body}");
    assert!(body.contains("js_gate(r, has_js, \"OPT/HOST-API-ROOT\", api_tok)"), "{body}");
    assert!(body.contains("r.run(\"OPT/HOST-API-ROOT\", Optional(api_tok)"), "{body}");
    assert!(!body.contains("request-api-root"), "{body}");
    let http_group = src.split("fn http_verb_checks(").nth(1).expect("the HTTP verbs group moved");
    assert!(!http_group.split("\n}\n").next().is_some_and(|g| g.contains(id)), "{id} is inside the HTTP verbs group");
}

const SECRETS_VERIFIERS_ROW: &str = "OPT/SECRETS-LISTS-VERIFIERS";

/// The script guest contracts' `handle` checks, in `guest_contract.rs`.
const SCRIPT_HANDLE_ROWS: [&str; 16] = [
    "OPT/JSG-ASYNC-HANDLE",
    "OPT/JSG-HANDLE-ABSENT",
    "OPT/JSG-HANDLE-APPLY",
    "OPT/JSG-HANDLE-NOT-FUNCTION",
    "OPT/JSG-HANDLE-REFUSED",
    "OPT/JSG-HANDLE-SYMBOL-KEY",
    "OPT/JSG-HTTP-HANDLE",
    "OPT/JSG-HTTP-INVOKE",
    "OPT/JSG-JOBS-HANDLE",
    "OPT/JSG-PLAIN-HANDLE",
    "OPT/PYG-HANDLE-ABSENT",
    "OPT/PYG-HANDLE-APPLY",
    "OPT/PYG-HANDLE-REFUSED",
    "OPT/PYG-HTTP-HANDLE",
    "OPT/PYG-HTTP-INVOKE",
    "OPT/PYG-PLAIN-HANDLE",
];

#[test]
fn script_handle_rows_and_token_gates() {
    let src = runner_source();
    for id in SCRIPT_HANDLE_ROWS {
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::HttpVerbs, "The guest contract"), "{id}");
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
        let gated = src.split(&format!("ready(r, \"{id}\", ")).nth(1).and_then(|s| s.lines().next());
        assert!(gated.is_some_and(|s| s.contains("Some(HTTP_TOKEN)")), "{id} is not gated on verb-http-handler");
    }
    // The cells that obtain a refusal from `compose`.
    for id in ["OPT/JSG-ERR-CAUGHT", "OPT/JSG-ERR-RETHROW", "OPT/PYG-ERR-CAUGHT", "OPT/PYG-ERR-RETHROW"] {
        let gated = src.split(&format!("ready(r, \"{id}\", ")).nth(1).and_then(|s| s.lines().next());
        assert!(gated.is_some_and(|s| s.contains("Some(\"composition\")")), "{id} is not gated on composition");
    }
}

#[test]
fn http_verb_webhook_and_idempotency_rows_and_token_gates() {
    assert_eq!(Doc::HttpVerbs.slug(), "http-verbs");
    let registered = registered_ids();
    let src = runner_source();

    for (id, section) in HTTP_VERB_ROWS {
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::HttpVerbs, section), "{id}");
        assert_eq!(check_label(id), format!("http-verbs §{section}"));
        assert!(registered.contains(id), "{id} is in the table but no check registers it");
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
        assert!(Profile::Full.includes(id), "the default run runs {id}");

        let at = src
            .find(&format!("r.run(\"{id}\""))
            .or_else(|| src.find(&format!("r.run_cond(\"{id}\"")))
            .unwrap_or_else(|| panic!("no run site for {id}"));
        let site = &src[at..at + 160];
        if id == "OPT/HTTPV-ABSENT" {
            assert!(site.contains("run_cond"), "{id} runs only while the token is absent: {site}");
            let body = &src[at..at + 600];
            assert!(
                body.contains("has_token") && body.contains("is advertised"),
                "{id} must skip when the token is advertised"
            );
        } else if id == "OPT/HTTPV-LOCATION-RELATIVE" {
            assert!(site.contains("rel_tok,"), "{id} is not gated on verb-relative-location: {site}");
        } else {
            assert!(
                site.contains("tok,") || site.contains("Optional(\"verb-http-handler\")"),
                "{id} is not gated on verb-http-handler: {site}"
            );
        }
    }

    let rows: Vec<_> = CHECK_DOCS.iter().filter(|r| r.doc == Doc::HttpVerbs).map(|r| r.id).collect();
    for id in &rows {
        assert!(
            HTTP_VERB_ROWS.iter().any(|(i, _)| i == id)
                || WEBHOOK_ROWS.iter().any(|(i, _)| i == id)
                || SCRIPT_HANDLE_ROWS.contains(id)
                || *id == SECRETS_VERIFIERS_ROW,
            "{id} is a Doc::HttpVerbs row that this list does not pin"
        );
    }

    // Webhook rows and gating.
    assert!(src.contains("const WEBHOOK_TOKEN: &str = \"webhook-verification\";"));
    assert!(src.contains("let wtok = Level::Optional(WEBHOOK_TOKEN);"));
    for (id, section) in WEBHOOK_ROWS {
        let r = row(id);
        assert_eq!((r.doc, r.section), (Doc::HttpVerbs, section), "{id}");
        assert!(registered.contains(id), "{id} is in the table but no check registers it");
        assert!(!Profile::Core.includes(id), "--profile core must not run {id}");
        let at = src.find(&format!("r.run(\"{id}\"")).unwrap_or_else(|| panic!("no run site for {id}"));
        let site = &src[at..at + 120];
        assert!(site.contains("wtok,"), "{id} is not gated on the webhook token: {site}");
    }

    // A check of the `verifiers` a secret holds, which needs no webhook to run.
    let r = row(SECRETS_VERIFIERS_ROW);
    assert_eq!((r.doc, r.section), (Doc::HttpVerbs, "The verifiers member"));
    assert!(registered.contains(SECRETS_VERIFIERS_ROW));
    assert!(!Profile::Core.includes(SECRETS_VERIFIERS_ROW));

    // REC/IDEM-01 gating.
    assert!(
        src.contains("r.run(\"REC/IDEM-01\", Level::Optional(\"idempotency-key\")"),
        "REC/IDEM-01 is not gated on idempotency-key"
    );
}

/// An op of the probe fixture that needs more than `verb-http-handler`, with the token that grants it.
const HTTPV_GATED_OPS: [(&str, &str); 10] = [
    ("query", "verb-http-query"),
    ("query-all", "verb-http-query"),
    ("publish", "event-subscriptions"),
    ("set-bytes-at", "object-binary-write"),
    ("set-at-if", "object-cas"),
    ("remove", "object-remove"),
    ("remove-at", "object-remove"),
    ("update-at", "object-update"),
    ("update-at-if", "object-update"),
    ("remove-at-if", "object-remove-if"),
];

/// The sites in `section` (the HTTP verbs checks) that send a gated op without keeping the `verb-http-handler` gate
/// or sitting in an `if` whose whole condition is the op's token (inline, or a `has_x` last bound to exactly that).
fn http_gated_op_violations(section: &str) -> Vec<String> {
    let ascii: String = section.chars().map(|c| if c.is_ascii() { c } else { '?' }).collect();
    let (code, blank) = blank_source(&ascii);
    let keep = |s: &str| -> String {
        s.chars().zip(code.chars()).filter(|(_, o)| !o.is_whitespace()).map(|(c, _)| c).collect()
    };
    let (src, scan) = (keep(&code), keep(&blank));
    let mut out = Vec::new();
    for (op, token) in HTTPV_GATED_OPS {
        for needle in [format!("\"op\":\"{op}\""), format!("\\\"op\\\":\\\"{op}\\\"")] {
            for (at, _) in src.match_indices(&needle) {
                let (run, cond_run) = (src[..at].rfind("r.run("), src[..at].rfind("r.run_cond("));
                let Some(site) = run.max(cond_run) else {
                    out.push(format!("`{op}` is built outside a check's run site"));
                    continue;
                };
                let head = &src[site..src[site..at].find(",|").map_or(at, |i| site + i)];
                if Some(site) == run
                    && !head.ends_with(",tok")
                    && !head.ends_with("Optional(\"verb-http-handler\")")
                    && !head.ends_with("Optional(HTTPV_TOKEN)")
                {
                    out.push(format!("a check sends `{op}` and its run head drops the verb-http-handler gate: {head}"));
                }
                if !enclosing_ifs(&src[..site], &scan[..site]).iter().any(|(c, pos)| cond_names(&src[..*pos], c, token))
                {
                    out.push(format!("a check sends the `{op}` op without gating on `{token}`: {head}"));
                }
            }
        }
    }
    out
}

/// Two same-length copies of the ASCII source `src`: `code` with comments blanked to spaces, and `scan` that also has
/// the contents of string and char literals replaced by `_`, so a brace in a comment or literal is not counted.
fn blank_source(src: &str) -> (String, String) {
    let b = src.as_bytes();
    let (mut code, mut scan) = (b.to_vec(), b.to_vec());
    let mut i = 0;
    while i < b.len() {
        let prev_ident = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        if b[i..].starts_with(b"//") {
            let end = b[i..].iter().position(|c| *c == b'\n').map_or(b.len(), |n| i + n);
            code[i..end].fill(b' ');
            scan[i..end].fill(b' ');
            i = end;
            continue;
        }
        if b[i..].starts_with(b"/*") {
            let (mut depth, mut j) = (0, i);
            while j < b.len() {
                if b[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if b[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            let end = j.min(b.len());
            code[i..end].fill(b' ');
            scan[i..end].fill(b' ');
            i = end;
            continue;
        }
        let raw_at = match b[i] {
            b'r' if !prev_ident => Some(i),
            b'b' if !prev_ident && b.get(i + 1) == Some(&b'r') => Some(i + 1),
            _ => None,
        };
        let (open, close, raw) = if let Some(r) = raw_at {
            let hashes = b[r + 1..].iter().take_while(|c| **c == b'#').count();
            if b.get(r + 1 + hashes) != Some(&b'"') {
                i += 1;
                continue;
            }
            (r + 2 + hashes, format!("\"{}", "#".repeat(hashes)), true)
        } else if b[i] == b'"' {
            (i + 1, "\"".to_string(), false)
        } else if b[i] == b'\'' && (b.get(i + 1) == Some(&b'\\') || b.get(i + 2) == Some(&b'\'')) {
            (i + 1, "'".to_string(), false)
        } else {
            i += 1;
            continue;
        };
        let mut j = open;
        while j < b.len() {
            if !raw && b[j] == b'\\' {
                j += 2;
                continue;
            }
            if b[j..].starts_with(close.as_bytes()) {
                break;
            }
            j += 1;
        }
        let end = j.min(b.len());
        scan[open.min(end)..end].fill(b'_');
        i = end + close.len();
    }
    (String::from_utf8(code).unwrap_or_default(), String::from_utf8(scan).unwrap_or_default())
}

/// The `if .. {` blocks still open at the end of `scan` (the literal-blanked twin of `src`, both whitespace-free):
/// each one's condition and the offset where its `if` starts.
fn enclosing_ifs(src: &str, scan: &str) -> Vec<(String, usize)> {
    let mut stack: Vec<Option<(String, usize)>> = Vec::new();
    let mut start = 0;
    for (i, ch) in scan.char_indices() {
        match ch {
            '{' => {
                stack.push(scan[start..i].strip_prefix("if").map(|_| (src[start + 2..i].to_string(), start)));
                start = i + 1;
            }
            '}' => {
                stack.pop();
                start = i + 1;
            }
            ';' => start = i + 1,
            _ => {}
        }
    }
    stack.into_iter().flatten().collect()
}

/// Whether the `if` condition `cond` is exactly a test for `token`: `r.features.contains("<token>")`, or a `has_x`
/// whose last binding before the `if` (`before` is the source up to it) is exactly that.
fn cond_names(before: &str, cond: &str, token: &str) -> bool {
    let test = format!("r.features.contains(\"{token}\")");
    cond == test
        || (cond.starts_with("has_")
            && before
                .rfind(&format!("let{cond}="))
                .is_some_and(|at| before[at + 4 + cond.len()..].starts_with(&format!("{test};"))))
}

/// A check that sends an op behind a token of its own gates on that token, so a server without it reports the
/// check unavailable instead of refusing the upload and failing. The ops are the probe's (examples/http-probe), and
/// the check's run site is the nearest `r.run(` or `r.run_cond(` above the line that builds the op.
#[test]
fn an_http_verb_check_that_sends_a_gated_op_gates_on_the_ops_token() {
    let src = runner_source();
    let from = src.find("const HTTPV_TOKEN").expect("the HTTP verbs section moved");
    let section = &src[from..];
    let body = section.find("fn http_verb_checks").expect("http_verb_checks moved");
    let end = section[body..].find("\n}\n").map_or(section.len(), |i| body + i);
    let bad = http_gated_op_violations(&section[..end]);
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The checks in `src` whose run site names `event=allow` (directly or through `evt_deploy` or `evt_setup`) with no
/// gate on `event-subscriptions`: in the run head, a `gate`/`js_gate` call on the check's id, or an enclosing `if`.
fn ungated_event_grants(src: &str) -> Vec<String> {
    let ascii: String = src.chars().map(|c| if c.is_ascii() { c } else { '?' }).collect();
    let (code, blank) = blank_source(&ascii);
    let keep = |s: &str| -> String {
        s.chars().zip(code.chars()).filter(|(_, o)| !o.is_whitespace()).map(|(c, _)| c).collect()
    };
    let (code, scan) = (keep(&code), keep(&blank));
    let token = "\"event-subscriptions\"";
    let mut out = Vec::new();
    for call in ["r.run(", "r.run_cond("] {
        for (at, _) in scan.match_indices(call) {
            let mut depth = 0usize;
            let end = scan[at..]
                .char_indices()
                .find_map(|(i, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    (c == ')' && depth == 0).then_some(at + i)
                })
                .unwrap_or(scan.len());
            let site = &code[at..end];
            if !["evt_deploy(", "evt_setup(", "event=allow"].iter().any(|n| site.contains(n)) {
                continue;
            }
            let args = &site[call.len()..];
            let id = args.split(',').next().unwrap_or_default();
            let head = args.split('|').next().unwrap_or_default();
            let level = head.split(',').nth(1).unwrap_or_default();
            let gated = head.contains(token)
                || code.contains(&format!("gate(r,{id},{token})"))
                || code.contains(&format!("js_gate(r,has_js,{id},{token})"))
                || code[..at]
                    .rfind(&format!("let{level}="))
                    .is_some_and(|b| code[b..at].split(';').next().is_some_and(|s| s.contains(token)))
                || enclosing_ifs(&code[..at], &scan[..at]).iter().any(|(c, _)| c.contains(token));
            if !gated {
                out.push(id.to_string());
            }
        }
    }
    out
}

/// A host that lacks the `event` capability refuses a deploy naming `event=allow`, so a check that names it and does
/// not gate on the token fails there for a reason it does not test.
#[test]
fn a_check_that_grants_event_gates_on_event_subscriptions() {
    assert_eq!(ungated_event_grants(&runner_source()), Vec::<String>::new());

    let site = |gate: &str, deploy: &str| {
        format!("if {gate} {{ r.run(\"OPT/X\", Level::Optional(\"composition\"), |c| {{ {deploy}(c, \"x:y\", b\"\")?; Ok(()) }}); }}")
    };
    let other = "js_gate(r, has_js, \"OPT/X\", \"composition\")";
    assert_eq!(ungated_event_grants(&site(other, "evt_deploy")), ["\"OPT/X\""]);
    assert_eq!(ungated_event_grants(&site(other, "evt_setup")), ["\"OPT/X\""]);
    assert!(ungated_event_grants(&site(other, "dp_deploy")).is_empty());
    let events = "js_gate(r, has_js, \"OPT/X\", \"event-subscriptions\")";
    assert!(ungated_event_grants(&site(events, "evt_deploy")).is_empty());
}

/// The guard itself: spacing, raw strings and the `has_x` idiom do not change its verdict, and a run head that
/// drops `verb-http-handler` or the op's token fails.
#[test]
fn the_gated_op_guard_judges_the_cases_it_is_for() {
    let run = |head: &str, op: &str| format!("r.run(\"OPT/HTTPV-X\", {head}, |c| {{ let _x = {op}; Ok(()) }});");
    let spaced = r#"serde_json::json!({"op": "publish", "topic": "t"})"#;
    let tight = r#"serde_json::json!({"op":"publish","topic":"t"})"#;
    let raw = r##"r#"[{"op":"publish","topic":"t"}]"#"##;
    let escaped = r#""[{\"op\":\"publish\"}]""#;
    for op in [spaced, tight, raw, escaped] {
        assert!(!http_gated_op_violations(&run("tok", op)).is_empty(), "an ungated publish passed: {op}");
    }
    let only_events = format!(
        "let has_events = r.features.contains(\"event-subscriptions\");\nif has_events {{ {} }}",
        run("Optional(\"event-subscriptions\")", tight)
    );
    assert!(
        http_gated_op_violations(&only_events).iter().any(|v| v.contains("drops the verb-http-handler gate")),
        "a head gated on the op's token alone passed"
    );
    let wrong = format!("let has_cas = r.features.contains(\"object-cas\");\nif has_cas {{ {} }}", run("tok", tight));
    assert!(!http_gated_op_violations(&wrong).is_empty(), "another op's token is not a gate");
    let idiom = format!(
        "let has_events = r.features.contains(\"event-subscriptions\");\nif has_events {{ {} }}",
        run("tok", spaced)
    );
    assert!(http_gated_op_violations(&idiom).is_empty(), "the has_x idiom is a gate");
    let direct = format!("if r.features.contains(\"event-subscriptions\") {{ {} }}", run("tok", spaced));
    assert!(http_gated_op_violations(&direct).is_empty(), "an inline features test is a gate");
    let unbound = format!("if has_events {{ {} }}", run("tok", spaced));
    assert!(!http_gated_op_violations(&unbound).is_empty(), "a has_x that is not bound to the token is not a gate");
    let closed = format!(
        "let has_events = r.features.contains(\"event-subscriptions\");\nif has_events {{ }}\n{}",
        run("tok", spaced)
    );
    assert!(!http_gated_op_violations(&closed).is_empty(), "a closed block does not gate what follows it");
    let bind = "let has_events = r.features.contains(\"event-subscriptions\");\n";
    let commented = format!("{bind}// Events: publish.\nif has_events {{ {} }}", run("tok", spaced));
    assert!(http_gated_op_violations(&commented).is_empty(), "a comment above the `if` does not change the verdict");
    for cond in [
        "!has_events",
        "!r.features.contains(\"event-subscriptions\")",
        "has_events || has_other",
        "has_events && has_other",
        "r.features.contains(\"object-cas\") || r.features.contains(\"event-subscriptions\")",
        "r.features.contains(\"event-subscriptions\") && other",
    ] {
        let src = format!("{bind}if {cond} {{ {} }}", run("tok", spaced));
        assert!(!http_gated_op_violations(&src).is_empty(), "a negated or compound condition is not a gate: {cond}");
    }
    let compound_bind = format!(
        "let has_events = r.features.contains(\"event-subscriptions\") || other;\nif has_events {{ {} }}",
        run("tok", spaced)
    );
    assert!(!http_gated_op_violations(&compound_bind).is_empty(), "a has_x bound to a compound test is not a gate");
    let rebound = format!(
        "{bind}let has_events = r.features.contains(\"mcp-facet\");\nif has_events {{ {} }}",
        run("tok", spaced)
    );
    assert!(!http_gated_op_violations(&rebound).is_empty(), "only the last binding before the `if` counts");
    let char_brace = format!("{bind}if has_events {{ let _z = \"a\".starts_with('{{'); }}\n{}", run("tok", spaced));
    assert!(!http_gated_op_violations(&char_brace).is_empty(), "a `{{` char literal leaves no block open");
    let one_sided: Vec<(String, &str)> = vec![
        (format!(r###"{bind}if has_events {{ let _z = "{{"; }}"###), "a `{` in a string"),
        (format!(r###"{bind}if has_events {{ let _z = "a\"{{"; }}"###), "a `{` after an escaped quote"),
        (format!(r###"{bind}if has_events {{ let _y = r#"a"b{{"#; }}"###), "a `{` after a quote in a raw string"),
        (format!(r###"{bind}if has_events {{ let _y = r##"x"#{{"##; }}"###), "a `{` after `\"#` in a `##` raw string"),
        (format!(r###"{bind}if has_events {{ let _y = br#"a"b{{"#; }}"###), "a `{` in a raw byte string"),
        (format!("{bind}if has_events {{ // opens {{\n}}"), "a `{` in a line comment"),
        (format!("{bind}if has_events {{ /* {{ */ }}"), "a `{` in a block comment"),
        (format!("{bind}if has_events {{ }}"), "a plain closed block"),
    ];
    for (head, what) in one_sided {
        let src = format!("{head}\n{}", run("tok", spaced));
        assert!(!http_gated_op_violations(&src).is_empty(), "{what} moved a block edge");
    }
    let slashes = format!("{bind}if has_events {{ }} let _u = \"http://x\"; {}", run("tok", spaced));
    assert!(!http_gated_op_violations(&slashes).is_empty(), "a `//` in a string is not a comment");
    let bound_after = format!("if has_events {{ {} }}\n{bind}", run("tok", spaced));
    assert!(!http_gated_op_violations(&bound_after).is_empty(), "a binding after the `if` is not a gate");
    let trailing = format!("{bind}let a = 1; // note\nif has_events {{ {} }}", run("tok", spaced));
    assert!(
        http_gated_op_violations(&trailing).is_empty(),
        "a trailing comment before the `if` does not change the verdict"
    );
    let in_comment = format!("{bind}// {}\n/* {} */", run("tok", spaced), run("tok", spaced));
    assert!(http_gated_op_violations(&in_comment).is_empty(), "an op in a comment is not sent");
    let cond_site = format!("{bind}if has_events {{ r.run(\"OPT/HTTPV-OK\", tok, |c| Ok(())); }}\nr.run_cond(\"OPT/HTTPV-X\", |c| {{ let _x = {spaced}; Ok(None) }});");
    assert!(!http_gated_op_violations(&cond_site).is_empty(), "a `run_cond` site is a run site");
}

/// What the probe's descriptor may name as its world and interfaces (the draft's rule for an HTTP verb).
#[test]
fn the_http_verb_discovery_check_accepts_the_worlds_the_draft_allows() {
    use crate::httpv_descriptor_world as ok;
    use serde_json::json;
    let ifaces = json!(["rest-act:plugin/request", "rest-act:plugin/response", "rest-act:plugin/object"]);
    for w in [
        "plugin-object-compose",
        "plugin-object-compose-event-http-handler",
        "plugin-object-compose-event-llm-http-handler",
        "plugin-object-compose-event-llm-webhook-http-handler",
    ] {
        assert!(ok(&json!({"world": w, "interfaces": ifaces})).is_ok(), "{w} was refused");
    }
    assert!(ok(&json!({"interfaces": ifaces})).is_ok(), "an absent world passes");
    assert!(ok(&json!({"world": null, "interfaces": ifaces})).is_ok(), "a null world passes");
    assert!(ok(&json!({"world": "plugin-object-compose"})).is_err(), "absent interfaces fail");
    for w in [
        json!("plugin-object-http-handler"),
        json!("plugin-object-compose-event"),
        json!("plugin"),
        json!("plugin-bogus-http-handler"),
        json!("garbage"),
        json!(7),
        json!(["plugin-object-compose"]),
    ] {
        assert!(ok(&json!({"world": w, "interfaces": ifaces})).is_err(), "{w} was accepted");
    }
    for bad in [
        json!(["request", "response"]),
        json!(["rest-act:plugin/request"]),
        json!(["xrest-act:plugin/request", "rest-act:plugin/response-x"]),
        json!("rest-act:plugin/request rest-act:plugin/response"),
    ] {
        assert!(ok(&json!({"world": "plugin-object-compose", "interfaces": bad})).is_err(), "{bad} was accepted");
    }
}

/// The webhook verification checks, each with the section of the HTTP Verbs draft that states the scheme's rule.
const WEBHOOK_ROWS: [(&str, &str); 6] = [
    ("OPT/WEBHOOK-IN-FLIGHT", "Replay"),
    ("OPT/WEBHOOK-METHOD", "Verifying a delivery"),
    ("OPT/WEBHOOK-GITHUB", "Scheme rules"),
    ("OPT/WEBHOOK-SLACK", "Scheme rules"),
    ("OPT/WEBHOOK-STANDARD", "Scheme rules"),
    ("OPT/WEBHOOK-STRIPE", "Scheme rules"),
];
