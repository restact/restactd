//! M9 bridge tools beyond M2/M7/M8 (DESIGN.md D22): the flag matrix, the tool
//! declarations that hang off it, and the call-time refusal that backs the listing.
//!
//! Which tool is listed under which gate, and that a gated call is refused at call time,
//! never by the listing alone. The bodies live beside their tool family (`verb_admin`,
//! `blobs`, `registrations`, D23-D27); a tool declared here with no body yet answers with
//! a loud `not_implemented` tool error, never a silent no-op.

use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use rmcp::ErrorData as McpError;
use serde_json::{json, Value};

use crate::mcp::tools::Gates;

use restact::discovery::DiscoveryDoc;

pub(crate) const GET_VERB: &str = "get_verb";
pub(crate) const VERB_HISTORY: &str = "verb_history";
pub(crate) const GET_POLICY: &str = "get_policy";
pub(crate) const GET_PROVENANCE: &str = "get_provenance";
pub(crate) const GET_ACCESS: &str = "get_access";
pub(crate) const GET_VERB_ACCESS: &str = "get_verb_access";
pub(crate) const HOST_FEATURES: &str = "host_features";
pub(crate) const LIST_REGISTRATIONS: &str = "list_registrations";
pub(crate) const GET_OPERATION: &str = "get_operation";
pub(crate) const ROLLBACK_VERB: &str = "rollback_verb";
pub(crate) const SET_VERB_POLICY: &str = "set_verb_policy";
pub(crate) const SET_VERB_PROPS: &str = "set_verb_props";
pub(crate) const CREATE_SCHEDULE: &str = "create_schedule";
pub(crate) const CREATE_SUBSCRIPTION: &str = "create_subscription";
pub(crate) const DELETE_REGISTRATION: &str = "delete_registration";
pub(crate) const PUT_BLOB: &str = "put_blob";
pub(crate) const GET_BLOB: &str = "get_blob";

/// Every tool name this module owns, so `tools::RESERVED_NAMES` (which keeps a
/// discovered verb from shadowing a built-in) and `bridge::call_tool`'s reserved-name
/// dispatch both read ONE list.
pub(crate) const ALL: [&str; 17] = [
    GET_VERB,
    VERB_HISTORY,
    GET_POLICY,
    GET_PROVENANCE,
    GET_ACCESS,
    GET_VERB_ACCESS,
    HOST_FEATURES,
    LIST_REGISTRATIONS,
    GET_OPERATION,
    ROLLBACK_VERB,
    SET_VERB_POLICY,
    SET_VERB_PROPS,
    CREATE_SCHEDULE,
    CREATE_SUBSCRIPTION,
    DELETE_REGISTRATION,
    PUT_BLOB,
    GET_BLOB,
];

/// The feature tokens of which any one makes the host enforce `If-Match` on the route
/// `name` writes, or `None` for a tool whose route ignores it. The data plane has
/// `conditional-requests`; the verb plane has `verb-conditional-requests` (ADR-0108 D12) on
/// `DELETE :code`, `POST :rollback`, `PUT :policy` and `PUT :props`. `deploy_verb` writes two
/// routes, `PUT :code` (either of those) and `POST /act/modules` (`verb-conditional-deployment`,
/// D15), so any of the three qualifies here and `deploy_impl` checks the one its route needs.
/// Every other built-in refuses the option rather than send it unenforced.
pub(crate) fn if_match_tokens(name: &str) -> Option<&'static [&'static str]> {
    use restact::host::{CONDITIONAL_REQUESTS, VERB_CONDITIONAL_DEPLOYMENT, VERB_CONDITIONAL_REQUESTS};
    match name {
        crate::mcp::tools::PUT_OBJECT_TOOL_NAME | crate::mcp::tools::DELETE_OBJECT_TOOL_NAME => {
            Some(&[CONDITIONAL_REQUESTS])
        }
        crate::mcp::tools::DEPLOY_VERB_TOOL_NAME => {
            Some(&[CONDITIONAL_REQUESTS, VERB_CONDITIONAL_REQUESTS, VERB_CONDITIONAL_DEPLOYMENT])
        }
        crate::mcp::tools::DELETE_VERB_TOOL_NAME | ROLLBACK_VERB | SET_VERB_POLICY | SET_VERB_PROPS => {
            Some(&[VERB_CONDITIONAL_REQUESTS])
        }
        _ => None,
    }
}

/// The tool error for an `if_match` on a route the host does not enforce it on.
pub(crate) fn if_match_unenforced(what: &str) -> CallToolResult {
    option_unsupported("if_match", "If-Match", what)
}

fn option_unsupported(option: &str, header: &str, what: &str) -> CallToolResult {
    let message = format!(
        "'{option}' is not supported on {what}: the host does not enforce {header} on that \
         route, so the request was not sent (a conditional write that ran unconditionally \
         would be worse than none)"
    );
    let mut result = CallToolResult::structured_error(json!({
        "title": format!("{option} not enforced"),
        "detail": message,
    }));
    result.content = vec![ContentBlock::text(message)];
    result
}

fn given(arguments: Option<&JsonObject>, key: &str) -> bool {
    arguments.and_then(|args| args.get(key)).is_some_and(|v| !v.is_null())
}

/// `Some(tool error)` when `arguments` carry `if_match` and `name` has no route that
/// enforces it, or carry `if_none_match` and `name` is neither `deploy_verb` nor `put_object`,
/// the two writes that can be create-only. Checked at call time by every built-in dispatcher.
pub(crate) fn if_match_refusal(name: &str, arguments: Option<&JsonObject>) -> Option<CallToolResult> {
    if given(arguments, "if_match") && if_match_tokens(name).is_none() {
        return Some(if_match_unenforced(&format!("'{name}'")));
    }
    use crate::mcp::tools::{DEPLOY_VERB_TOOL_NAME, PUT_OBJECT_TOOL_NAME};
    if given(arguments, "if_none_match") && name != DEPLOY_VERB_TOOL_NAME && name != PUT_OBJECT_TOOL_NAME {
        return Some(option_unsupported(
            "if_none_match",
            "If-None-Match",
            &format!("'{name}' (it is create-only for deploy_verb and put_object)"),
        ));
    }
    None
}

/// `deploy_verb` arguments that need `RESTACT_MCP_ALLOW_VERB_ADMIN`.
pub(crate) const VERB_ADMIN_DEPLOY_ARGS: [&str; 3] = ["runs_as", "invoker", "exec"];

pub(crate) fn is_admin_tool(name: &str) -> bool {
    ALL.contains(&name)
}

/// The call-time refusal for a gated tool: `Some(reason)` when `gates` do not open
/// `name`. The listing in `tools/list` uses the same predicate through
/// `tools::build_catalog_with_gates`, but a client can name a tool it never saw listed
/// (a cached list, a guess), so `bridge::call_tool` asks this again.
pub(crate) fn refusal(name: &str, gates: &Gates) -> Option<String> {
    let (open, needs) = match name {
        ROLLBACK_VERB => (gates.allow_deploy, "RESTACT_MCP_ALLOW_DEPLOY"),
        SET_VERB_POLICY | SET_VERB_PROPS => (gates.allow_verb_admin, "RESTACT_MCP_ALLOW_VERB_ADMIN"),
        CREATE_SCHEDULE | CREATE_SUBSCRIPTION | DELETE_REGISTRATION => {
            (gates.allow_registrations, "RESTACT_MCP_ALLOW_REGISTRATIONS")
        }
        PUT_BLOB => {
            if !gates.allow_data_writes {
                return Some(format!("'{name}' is disabled: RESTACT_MCP_ALLOW_DATA_WRITES=false"));
            }
            (gates.file_root, "RESTACT_MCP_FILE_ROOT")
        }
        GET_BLOB => (gates.file_root, "RESTACT_MCP_FILE_ROOT"),
        _ => return None,
    };
    (!open).then(|| format!("'{name}' is disabled: {needs} is not set"))
}

/// The call-time refusal for `deploy_verb`'s admin-only arguments: naming one without
/// `RESTACT_MCP_ALLOW_VERB_ADMIN` is `invalid_params`, whatever `tools/list` showed.
pub(crate) fn check_deploy_args(arguments: Option<&JsonObject>, gates: &Gates) -> Result<(), McpError> {
    let Some(arguments) = arguments else {
        return Ok(());
    };
    for key in VERB_ADMIN_DEPLOY_ARGS {
        if arguments.contains_key(key) && !gates.allow_verb_admin {
            return Err(McpError::invalid_params(
                format!("deploy_verb argument '{key}' is disabled: RESTACT_MCP_ALLOW_VERB_ADMIN is not set"),
                None,
            ));
        }
    }
    // `verify=none` drops the signature check, so it is a verb-admin act; a scheme needs none (a create sets `exec=public`, which a signed receiver requires, D33).
    if arguments.get("verify").and_then(Value::as_str) == Some("none") && !gates.allow_verb_admin {
        return Err(McpError::invalid_params(
            "deploy_verb argument 'verify' = \"none\" is disabled: RESTACT_MCP_ALLOW_VERB_ADMIN is not set",
            None,
        ));
    }
    Ok(())
}

/// The call-time refusal for `get_blob`'s `overwrite: true`: replacing an existing file is
/// a local write, so it needs `RESTACT_MCP_ALLOW_DATA_WRITES` like `put_blob`. Naming it
/// without the switch is `invalid_params`, whatever `tools/list` showed; `false` or absent is fine.
pub(crate) fn check_get_blob_args(arguments: Option<&JsonObject>, gates: &Gates) -> Result<(), McpError> {
    // Anything but an absent, null or `false` overwrite counts as asking for it, so the gate
    // never depends on how strictly the arguments are typed later.
    let asked =
        !matches!(arguments.and_then(|a| a.get("overwrite")), None | Some(Value::Null) | Some(Value::Bool(false)));
    if asked && !gates.allow_data_writes {
        return Err(McpError::invalid_params(
            "get_blob argument 'overwrite' is disabled: RESTACT_MCP_ALLOW_DATA_WRITES=false",
            None,
        ));
    }
    Ok(())
}

/// Which gated tools the catalog lists. `any_host` answers "does at least one host
/// advertise this feature token" (the registration tools need the host's own feature as
/// well as the flag).
pub(crate) fn tools_for(
    gates: &Gates,
    any_host: &dyn Fn(&str) -> bool,
    multi_host: bool,
    host_names: &[&str],
) -> Vec<Tool> {
    let mut out = vec![
        read_tool(
            GET_VERB,
            "Reads a verb: GET <object>:<verb>/meta passed through (`route`, `verb` = the discovery descriptor, `owner`, `grants`, `limits`, `sourceMediaType` for a source verb, `paused` while a paused hook, and `boundVia`, the actor id (the delegated session that acted; never a grant id), when the verb's elevated binding was made by a delegated session), its `policy` (owner and the read/execute/write audiences; a policy this caller may not read is reported as not readable, not an error) and `props` (GET <object>:<verb>/props: the data properties with their defaults and ACLs; `propsUnreadable` names the HTTP status when it cannot be read), read only when the host advertises `data-properties`. A `meta` member already named `policy` or `props` is kept and the read lands under `policyFacet` or `propsFacet`; the other members the bridge adds (`reachable`, `policyUnreadable`, `propsUnreadable`, `source`, `etags`) replace a `meta` member of the same name. With `source: true` it also returns the verb's source TEXT (GET <object>:<verb>/code), up to RESTACT_MCP_MAX_SOURCE_BYTES (default 256 KiB; larger is an error, never a truncation). The route must be listed by the host's discovery document. When the host advertises `verb-conditional-requests` it also returns `etags` {code, policy, props} (a facet whose read carried no ETag is omitted): pass the matching value as `if_match` to delete_verb / rollback_verb (code), set_verb_policy (policy) or set_verb_props (props). When the host advertises `verb-conditional-deployment`, `etags.deployment` is the verb's deployment tag: pass it as `if_match` to a deploy_verb that names an option.",
            props(&[
                ("object", string("The object part of the route.")),
                ("verb", string("The verb name.")),
                ("source", boolean("Also return the verb's source text.")),
            ]),
            &["object", "verb"],
            multi_host,
            host_names,
        ),
        read_tool(
            VERB_HISTORY,
            "Lists a verb's deploy history, newest first, with the current hash (GET <object>:<verb>/history). Each entry's sha256, sourceSha256 and sourceMediaType are what rollback_verb takes. An entry carries `deployedVia`, the actor id (the delegated session that acted; never a grant id), when a delegated session deployed it on someone's behalf; it is absent otherwise.",
            props(&[
                ("object", string("The object part of the route.")),
                ("verb", string("The verb name.")),
            ]),
            &["object", "verb"],
            multi_host,
            host_names,
        ),
        read_tool(
            GET_POLICY,
            "Reads an object's access policy (GET /act/<path>?meta=policy); needs the host's `object-policy-read` feature. Use this, not get_object, for an object's policy.",
            props(&[
                ("path", string("The object's path.")),
                (
                    "raw",
                    boolean("Return the stored policy rather than the effective one (adds raw=1)."),
                ),
            ]),
            &["path"],
            multi_host,
            host_names,
        ),
        read_tool(
            HOST_FEATURES,
            "Returns the host's advertised optional features and service configuration, from a fresh discovery fetch: `{features, serviceConfig}`.",
            props(&[]),
            &[],
            multi_host,
            host_names,
        ),
    ];

    if any_host("schedules") || any_host("verb-subscriptions") {
        out.push(
            read_tool(
                LIST_REGISTRATIONS,
                "Lists the host's schedules and event subscriptions (GET /act/schedules, GET /act/subscriptions), one list per kind the host advertises: `{schedules?, subscriptions?}`. Each entry carries its id, which delete_registration takes with its kind.",
                props(&[]),
                &[],
                multi_host,
                host_names,
            ),
        );
    }
    if any_host(restact::host::OBJECT_PROVENANCE) {
        out.push(read_tool(
            GET_PROVENANCE,
            "Reads who last changed an object and when (GET /act/<path>?meta=provenance): `{created, updated}`, each `{subject, at}`, and either may carry `actor` when a delegated session wrote it on someone's behalf (subject is the person, actor the session that acted). There is no grant id. Read-gated like get_object: a caller who may not read the object gets the same refusal. Needs the host's `object-provenance` feature.",
            props(&[("path", string("The object's path."))]),
            &["path"],
            multi_host,
            host_names,
        ));
    }
    if any_host(restact::host::OBJECT_ACCESS_READ) {
        out.push(read_tool(
            GET_ACCESS,
            "Reads the caller's own access to an object (GET /act/<path>?meta=access): `{read, write, delete, manage}`, each a boolean. `read` is always true for an object you can see; `write`, `delete` and `manage` say whether the host would let this caller change the object, delete it, or change its policy. They are false for an anonymous caller on a host with authentication and under a read-only delegated grant. The answer is advisory: an accessor verb, a precondition or a quota can still refuse a call it allows. A caller who may not read the object gets the same refusal as get_object. Needs the host's `object-access-read` feature.",
            props(&[("path", string("The object's path."))]),
            &["path"],
            multi_host,
            host_names,
        ));
    }
    if any_host(restact::host::VERB_ACCESS_READ) {
        out.push(read_tool(
            GET_VERB_ACCESS,
            "Reads which definition a verb path runs and what the caller may do with it (GET /act/<object>:<verb>/access): `{route, kind, runsAs, invoker, read, execute}`. `route`, `kind` (function or action), `runsAs` (`owner` or `caller`) and `invoker` (whether the verb learns who invoked it) are those of the definition an invocation at that path would run; `route` is as discovery lists it. `read` says whether the caller may read the verb's descriptor, `execute` whether the caller may run it. `execute: true` is not a promise that a call succeeds, and a webhook-signed verb also needs a valid signature. Needs the host's `verb-access-read` feature.",
            props(&[
                ("object", string("The object part of the route.")),
                ("verb", string("The verb name.")),
            ]),
            &["object", "verb"],
            multi_host,
            host_names,
        ));
    }
    if any_host("async-operations") {
        out.push(
            read_tool(
                GET_OPERATION,
                "Reads an async operation's status (GET /operations/<id>), named by the `name` (`operations/<id>`) in a 202 response: `{done, result | error, ...}`. Needs the host's `async-operations` feature.",
                props(&[("name", string("The operation name, exactly `operations/<id>`."))]),
                &["name"],
                multi_host,
                host_names,
            ),
        );
    }

    let verb_conditional = any_host(restact::host::VERB_CONDITIONAL_REQUESTS);
    if gates.allow_deploy {
        out.push(write_tool(
            ROLLBACK_VERB,
            "Restores a prior version of a verb from its history (POST <object>:<verb>/rollback). Take the hashes from verb_history; for a source verb pass the entry's sourceSha256 and sourceMediaType too (its sha256 is the shared runner hash, so sha256 alone cannot name a source version).",
            props(&[
                ("object", string("The object part of the route.")),
                ("verb", string("The verb name.")),
                ("sha256", string("The history entry's hash to restore.")),
                ("sourceSha256", string("The history entry's sourceSha256, when it has one.")),
                (
                    "sourceMediaType",
                    string("The history entry's sourceMediaType, when it has one."),
                ),
            ])
            .with_if_match(
                verb_conditional,
                "the rollback (POST :rollback)",
                "the verb's CURRENT head code (the version the rollback would supersede, not the target's)",
                "code",
            ),
            &["object", "verb", "sha256"],
            multi_host,
            host_names,
        ));
    }
    if gates.allow_verb_admin {
        out.push(write_tool(
            SET_VERB_POLICY,
            "Sets a verb's read/execute/write policy (PUT <object>:<verb>/policy). The merge is per action: an action you leave out keeps its current value, so {\"execute\": [\"owner\"]} changes only execute. `invokerVia` lists the accounts whose verbs may call this one for somebody else and let it read who started the call; it admits nobody. A verb's owner is fixed (no ownership transfer), so an `owner` key is refused.",
            props(&[
                ("object", string("The object part of the route.")),
                ("verb", string("The verb name.")),
                (
                    "policy",
                    json!({
                        "type": "object",
                        "description": "The actions to set; each is a matcher string or an array of matcher strings (e.g. \"public\", \"owner\", \"sub:alice\"), and invokerVia takes only \"sub:<id>\". Name only what should change.",
                        "additionalProperties": false,
                        "minProperties": 1,
                        "properties": {
                            "read": policy_action("Who may read the verb's descriptor, source and history."),
                            "execute": policy_action("Who may invoke the verb."),
                            "write": policy_action("Who may redeploy, roll back and edit the verb."),
                            "invokerVia": policy_action("The accounts whose runs_as=owner verbs may call this verb for somebody else, so that its caller.invoker() answers there: \"sub:<id>\" only, at most 64. Only the verb's owner may set it. An empty array clears it."),
                        },
                    }),
                ),
            ])
            .with_if_match(
                verb_conditional,
                "the policy write (PUT :policy)",
                "the verb's policy",
                "policy",
            ),
            &["object", "verb", "policy"],
            multi_host,
            host_names,
        ));
        out.push(write_tool(
            SET_VERB_PROPS,
            "Replaces a verb's declared data properties (PUT <object>:<verb>/props) with the array you give; send the whole list. Leaving out a property that is shared or not readable by public is refused while objects it may cover are stored.",
            props(&[
                ("object", string("The object part of the route.")),
                ("verb", string("The verb name.")),
                (
                    "dataProperties",
                    json!({
                        "type": "array",
                        "maxItems": 256,
                        "description": "The complete list of declarations (at most 256); an empty array removes them all. The host refuses any member not listed here.",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "name": {"type": "string", "description": "At most 256 bytes; names starting '$' or '@' are reserved."},
                                "scope": {"type": "string", "enum": ["instance", "shared"]},
                                "final": {"type": "boolean"},
                                "type": {"type": "string", "description": "At most 256 bytes."},
                                "default": {"not": {"type": "null"}, "description": "Any JSON value except null, at most 64 KiB."},
                                "maxBytes": {"type": "integer", "minimum": 1, "maximum": 1_048_576, "description": "The most bytes a written value may take: a string's UTF-8 length, any other value's length as canonical JSON. Needs the host feature property-max-bytes; a host without it refuses the member."},
                                "inherit": {"type": "boolean", "description": "Inherit the value up the object's ancestry; instance scope only."},
                                "acl": {
                                    "type": "object",
                                    "description": "Who may read and write the property; an action you leave out keeps the host default (read: public, write: owner).",
                                    "additionalProperties": false,
                                    "properties": {
                                        "read": prop_acl_action(),
                                        "write": prop_acl_action(),
                                    },
                                },
                            },
                            "required": ["name"],
                        },
                    }),
                ),
            ])
            .with_if_match(
                verb_conditional,
                "the props write (PUT :props)",
                "the verb's data-property declarations",
                "props",
            ),
            &["object", "verb", "dataProperties"],
            multi_host,
            host_names,
        ));
    }
    if gates.allow_registrations {
        if any_host("schedules") {
            out.push(write_tool(
                CREATE_SCHEDULE,
                "Creates a schedule (POST /act/schedules): the host invokes the `target` action route every `intervalSeconds` seconds (the host enforces its own minimum). Returns the schedule with its id.",
                props(&[
                    ("target", string("The action route to run, like \"npc:tick\" (<object>:<verb>).")),
                    (
                        "intervalSeconds",
                        json!({"type": "integer", "minimum": 1, "description": "Seconds between runs."}),
                    ),
                ]),
                &["target", "intervalSeconds"],
                multi_host,
                host_names,
            ));
        }
        if any_host("verb-subscriptions") {
            out.push(write_tool(
                CREATE_SUBSCRIPTION,
                "Creates a subscription (POST /act/subscriptions): when `topic` changes the host invokes the `target` action route. Returns the subscription with its id.",
                props(&[
                    ("topic", string("An object path, or a reserved host topic like \"@host/checkpoint\".")),
                    ("target", string("The action route to run, like \"npc:react\" (<object>:<verb>).")),
                    ("event", string("Only this event name; omit it for every event. A data-plane write publishes \"onCreate\" or \"onChange\", a delete \"onDelete\"; any other name fires only if a verb publishes it.")),
                ]),
                &["topic", "target"],
                multi_host,
                host_names,
            ));
        }
        if any_host("schedules") || any_host("verb-subscriptions") {
            out.push(write_tool(
                DELETE_REGISTRATION,
                "Deletes a schedule or a subscription (DELETE /act/schedules/<id> or /act/subscriptions/<id>). `kind` is REQUIRED (\"schedule\" or \"subscription\"): the collection is never guessed from the id. list_registrations shows which collection holds each id.",
                props(&[
                    ("id", string("The registration id.")),
                    (
                        "kind",
                        json!({"type": "string", "enum": ["schedule", "subscription"], "description": "Which collection the id is in."}),
                    ),
                ]),
                &["id", "kind"],
                multi_host,
                host_names,
            ));
        }
    }
    if gates.file_root && any_host("binary-values") {
        if gates.allow_data_writes {
            out.push(write_tool(
                PUT_BLOB,
                "Uploads a file under RESTACT_MCP_FILE_ROOT as an object's binary value (PUT /act/<path> with the raw bytes). The file path is relative to the root and may not climb out of it or follow a symlink out; files over RESTACT_MCP_MAX_BLOB_BYTES are refused before anything is sent.",
                props(&[
                    ("path", string("The object's path.")),
                    ("file", string("A file path under RESTACT_MCP_FILE_ROOT.")),
                    ("content_type", string("The media type to store, like image/png. A JSON type (application/json, text/json, +json) is refused: the host would merge it into the properties; use put_object.")),
                ]),
                &["path", "file", "content_type"],
                multi_host,
                host_names,
            ));
        }
        let mut get_props = vec![
            ("path", string("The object's path.")),
            ("file", string("A file path under RESTACT_MCP_FILE_ROOT.")),
            ("inline", boolean("Return the bytes as base64 (at most 64 KiB) instead of writing the file.")),
        ];
        let description = if gates.allow_data_writes {
            get_props.insert(
                2,
                ("overwrite", boolean("Replace an existing regular file (the replacement is written with mode 0600).")),
            );
            "Downloads an object's binary value to a file under RESTACT_MCP_FILE_ROOT (never overwrites unless overwrite is true, never creates directories). Returns {bytes, contentType, etag}; with inline: true returns base64 instead (at most 64 KiB) and writes no file."
        } else {
            "Downloads an object's binary value to a new file under RESTACT_MCP_FILE_ROOT (never replaces an existing file, never creates directories). Returns {bytes, contentType, etag}; with inline: true returns base64 instead (at most 64 KiB) and writes no file."
        };
        out.push(write_tool(GET_BLOB, description, props(&get_props), &["path", "file"], multi_host, host_names));
    }
    out
}

/// The error a declared-but-unbuilt tool answers a call with.
pub(crate) fn not_implemented(name: &str) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({
        "title": "not implemented",
        "detail": format!("'{name}' is declared but not implemented in this build yet"),
    }));
    result.content = vec![ContentBlock::text(format!("'{name}' is declared but not implemented in this build yet"))];
    result
}

/// `host_features`'s body: `{features, serviceConfig}` from a discovery fetch.
pub(crate) fn host_features_result(doc: &DiscoveryDoc) -> CallToolResult {
    let service_config = serde_json::to_value(&doc.service).unwrap_or(Value::Null);
    crate::mcp::tools::json_success_result(json!({
        "features": doc.service.features,
        "serviceConfig": service_config,
    }))
}

type Props = serde_json::Map<String, Value>;

/// Adds the verb-plane `if_match` property (ADR-0108 D12) to a tool's properties, only when
/// some host advertises `verb-conditional-requests`.
trait WithIfMatch {
    fn with_if_match(self, enabled: bool, what: &str, facet: &str, key: &str) -> Props;
}

impl WithIfMatch for Props {
    fn with_if_match(mut self, enabled: bool, what: &str, facet: &str, key: &str) -> Props {
        if enabled {
            self.insert("if_match".to_string(), crate::mcp::tools::verb_if_match_property(what, facet, key));
        }
        self
    }
}

fn props(entries: &[(&str, Value)]) -> Props {
    entries.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect()
}

fn string(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

fn policy_action(description: &str) -> Value {
    json!({
        "description": description,
        "anyOf": [
            {"type": "string"},
            {"type": "array", "items": {"type": "string"}},
        ],
    })
}

/// The host's per-action matcher bounds (management.rs MAX_MATCHERS_PER_ACTION / MAX_MATCHER_LEN); it refuses an empty list.
fn prop_acl_action() -> Value {
    json!({
        "type": "array",
        "description": "Matcher strings: public, owner, sub:, role:, group:, scope:, claim:k=v or prop:. 1 to 64, at most 512 bytes each.",
        "minItems": 1,
        "maxItems": 64,
        "items": {"type": "string"},
    })
}

fn boolean(description: &str) -> Value {
    json!({"type": "boolean", "description": description})
}

fn tool(
    name: &'static str,
    description: &str,
    mut properties: Props,
    required: &[&str],
    multi_host: bool,
    host_names: &[&str],
    annotations: ToolAnnotations,
) -> Tool {
    if multi_host {
        crate::mcp::tools::insert_host_property(&mut properties, host_names);
    }
    let schema: Arc<JsonObject> = crate::mcp::tools::exact_schema(properties, required);
    Tool::new(name, description.to_string(), schema).annotate(annotations)
}

fn read_tool(
    name: &'static str,
    description: &str,
    properties: Props,
    required: &[&str],
    multi_host: bool,
    host_names: &[&str],
) -> Tool {
    tool(
        name,
        description,
        properties,
        required,
        multi_host,
        host_names,
        ToolAnnotations::new().read_only(true).idempotent(true),
    )
}

fn write_tool(
    name: &'static str,
    description: &str,
    properties: Props,
    required: &[&str],
    multi_host: bool,
    host_names: &[&str],
) -> Tool {
    tool(name, description, properties, required, multi_host, host_names, ToolAnnotations::new().open_world(false))
}

#[cfg(test)]
mod get_blob_overwrite_gate_tests {
    use super::*;
    use serde_json::json;

    fn args(v: serde_json::Value) -> JsonObject {
        v.as_object().unwrap().clone()
    }

    fn gates(allow_data_writes: bool) -> Gates {
        Gates { allow_data_writes, file_root: true, ..Gates::default() }
    }

    /// get_blob stays callable with data writes off: it needs only the file root.
    #[test]
    fn get_blob_is_not_refused_with_data_writes_off_when_the_root_is_set() {
        assert_eq!(refusal(GET_BLOB, &gates(false)), None);
        assert_eq!(refusal(GET_BLOB, &gates(true)), None);
        // put_blob stays refused, naming the switch (unchanged).
        assert!(refusal(PUT_BLOB, &gates(false)).unwrap().contains("RESTACT_MCP_ALLOW_DATA_WRITES"));
    }

    #[test]
    fn overwrite_true_is_invalid_params_naming_the_switch_with_data_writes_off() {
        let a = args(json!({"path": "a/b", "file": "x.bin", "overwrite": true}));
        let err = check_get_blob_args(Some(&a), &gates(false))
            .expect_err("overwrite:true must be refused with data writes off");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("RESTACT_MCP_ALLOW_DATA_WRITES"), "{}", err.message);
        assert!(err.message.contains("overwrite"), "{}", err.message);
    }

    #[test]
    fn non_boolean_overwrite_is_refused_with_data_writes_off() {
        for v in [json!("true"), json!(1)] {
            let a = args(json!({"path": "a/b", "file": "x.bin", "overwrite": v}));
            let err = check_get_blob_args(Some(&a), &gates(false))
                .expect_err("a present non-false overwrite must be refused");
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(err.message.contains("RESTACT_MCP_ALLOW_DATA_WRITES"), "{}", err.message);
        }
        let a = args(json!({"path": "a/b", "file": "x.bin", "overwrite": null}));
        assert!(check_get_blob_args(Some(&a), &gates(false)).is_ok());
    }

    #[test]
    fn overwrite_false_or_absent_is_accepted_with_data_writes_off() {
        for a in [
            Some(args(json!({"path": "a/b", "file": "x.bin", "overwrite": false}))),
            Some(args(json!({"path": "a/b", "file": "x.bin"}))),
            Some(args(json!({"path": "a/b", "file": "x.bin", "inline": true}))),
            None,
        ] {
            assert!(check_get_blob_args(a.as_ref(), &gates(false)).is_ok(), "{a:?}");
        }
    }

    #[test]
    fn overwrite_true_is_accepted_with_data_writes_on() {
        let a = args(json!({"path": "a/b", "file": "x.bin", "overwrite": true}));
        assert!(check_get_blob_args(Some(&a), &gates(true)).is_ok());
    }
}

#[cfg(test)]
mod verify_admin_gate_tests {
    use super::*;
    use rmcp::model::ErrorCode;

    fn args(v: serde_json::Value) -> JsonObject {
        v.as_object().cloned().expect("an object")
    }

    fn gates(allow_verb_admin: bool) -> Gates {
        Gates { allow_deploy: true, allow_verb_admin, ..Gates::default() }
    }

    /// `verify=none` removes the signature check, so it is a verb-admin act like `runs_as`: refused
    /// at call time without `RESTACT_MCP_ALLOW_VERB_ADMIN`, whatever `tools/list` showed.
    #[test]
    fn verify_none_needs_verb_admin() {
        let a = args(json!({"object": "demo", "verb": "hook", "verify": "none"}));
        let err = check_deploy_args(Some(&a), &gates(false)).expect_err("refused without verb admin");
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(
            err.message.contains("verify") && err.message.contains("RESTACT_MCP_ALLOW_VERB_ADMIN"),
            "{}",
            err.message
        );
        check_deploy_args(Some(&a), &gates(true)).expect("allowed with verb admin");
    }

    /// Control: setting a scheme is not admin-gated, and neither is naming the secret.
    #[test]
    fn a_scheme_and_a_secret_need_no_verb_admin() {
        let a = args(json!({"verify": "github", "verify_secret": "ws/1/secrets/k"}));
        check_deploy_args(Some(&a), &gates(false)).expect("a signature gate only narrows who can run the verb");
    }

    /// `runs_as` on a verify-gated verb stays behind verb admin.
    #[test]
    fn runs_as_with_a_scheme_still_needs_verb_admin() {
        let a = args(json!({"verify": "github", "verify_secret": "ws/1/secrets/k", "runs_as": "owner"}));
        assert!(check_deploy_args(Some(&a), &gates(false)).is_err());
        check_deploy_args(Some(&a), &gates(true)).expect("allowed with verb admin");
    }
}
