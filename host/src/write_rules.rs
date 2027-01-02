//! The checks a write shares across its doors (ADR-0193 D15): `POST /act/modules`, the data-plane
//! `PUT` and startup seeding all refuse the same input for the same reason, so one rule has one body.
//! The write core shares the `$policy` rule, so every writer through it meets it.
//!
//! What stays in each handler is what only that door has: the caller's authority, M3, raw-query decoding,
//! quotas, preconditions and the binding gate's HTTP mapping. The constructor reads the environment (the
//! per-verb ceilings), so this file is in `SERVER_ONLY_SOURCES`: a worker reaches only the `$policy` text
//! check, through its write core, and that reads no variable.

use crate::*;

use crate::management::{MAX_MATCHERS_PER_ACTION, MAX_MATCHER_LEN};
use crate::policy::Subject;
use crate::registry::DeclaredGrants;
use std::collections::{BTreeMap, BTreeSet};

/// A refused write: the answer a handler gives, and the text a seed plan reports.
pub(crate) struct Refusal {
    pub(crate) status: StatusCode,
    pub(crate) code: &'static str,
    pub(crate) detail: String,
    /// The `instance` of the problem document (the route or object path, or empty).
    pub(crate) instance: String,
    /// The `POST /act/modules` query parameter at fault, when the rule judges one.
    parameter: Option<&'static str>,
}

impl Refusal {
    fn invalid(detail: impl Into<String>, instance: &str) -> Self {
        Refusal {
            status: StatusCode::BAD_REQUEST,
            code: "invalid-input",
            detail: detail.into(),
            instance: instance.to_string(),
            parameter: None,
        }
    }

    fn about(mut self, parameter: &'static str) -> Self {
        self.parameter = Some(parameter);
        self
    }

    /// The answer to a write that is not an upload. It names no parameter: the rules are shared, the upload's
    /// query is not.
    pub(crate) fn into_response(self) -> Response {
        problem(self.status, self.code, self.detail, &self.instance)
    }

    /// The answer to `POST /act/modules`, naming the parameter at fault.
    pub(crate) fn into_upload_response(self) -> Response {
        problem_naming(self.status, self.code, self.detail, &self.instance, self.parameter)
    }
}

/// The bound on a declared verb `description` (ADR-0102 D1): a constant, not a configuration knob, since the
/// schema itself carries no `maxLength` (another server may accept longer text and still validate).
const MAX_DESCRIPTION_BYTES: usize = 1024;

/// The most `calls` entries one upload may declare, counted as supplied (non-empty after trim, before
/// de-duplication). Each entry is also bounded by `RESTACT_MAX_ROUTE_BYTES`.
const MAX_DECLARED_CALLS: usize = 256;

/// The longest `produces` value, in bytes as received (query-decoded).
pub(crate) const MAX_PRODUCES_BYTES: usize = 256;

/// The settings a write is judged by. Built from the running server (`from_state`), per request, so a
/// ceiling changed in the environment applies to the next upload.
pub(crate) struct WriteRules {
    /// `RESTACT_MAX_ROUTE_BYTES`.
    pub(crate) max_route_bytes: usize,
    /// The `RESTACT_MAX_VERB_*` ceilings an uploader-requested limit is clamped to.
    ceiling: Limits,
    /// Whether the host offers `llm-connector`, which a script verb needs to be granted `llm`.
    llm_connector: bool,
    /// The object-binding mode.
    pub(crate) binding: ObjectBinding,
    /// Whether the host applies folder rules (`RESTACT_POLICY_INHERITANCE`).
    pub(crate) folder_rules: bool,
}

/// The grant flags a deploy stated; `None` is an omitted flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Grants {
    pub(crate) compose: Option<bool>,
    pub(crate) data: Option<bool>,
    pub(crate) event: Option<bool>,
    pub(crate) llm: Option<bool>,
}

impl Grants {
    /// The grants to record (ADR-0205). A stated flag decides. An omitted one keeps what `prior` holds for a
    /// capability some deployment declared; otherwise `compose` and `object` are granted and the others, which
    /// spend money, send data out or reach subscribers, are withheld.
    pub(crate) fn resolve(&self, prior: Option<DeclaredGrants>) -> DeclaredGrants {
        let kept = |held: fn(&DeclaredGrants) -> (bool, bool)| {
            prior.as_ref().map(held).and_then(|(is_held, value)| is_held.then_some(value))
        };
        DeclaredGrants {
            compose: self.compose.or(kept(|p| (p.held.compose, p.compose))).unwrap_or(true),
            data: self.data.or(kept(|p| (p.held.data, p.data))).unwrap_or(true),
            event: self.event.or(kept(|p| (p.held.event, p.event))).unwrap_or(false),
            llm: self.llm.or(kept(|p| (p.held.llm, p.llm))).unwrap_or(false),
            held: Default::default(),
            settled: true,
        }
    }
}

/// The members of an object write, split into values to set and names to remove.
pub(crate) struct Members {
    pub(crate) incoming: BTreeMap<String, serde_json::Value>,
    pub(crate) removals: BTreeSet<String>,
}

/// The server-side ceiling for uploader-requested per-verb limits (M1), read from the environment
/// (`RESTACT_MAX_VERB_FUEL` / `RESTACT_MAX_VERB_MEMORY_MB` / `RESTACT_MAX_VERB_WALL_MS`) with the published defaults.
fn verb_limit_ceiling() -> Limits {
    let env_u64 = |k: &str, d: u64| std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d);
    Limits {
        fuel: env_u64("RESTACT_MAX_VERB_FUEL", crate::wasm_exec::DEFAULT_MAX_VERB_FUEL),
        // The same value sizes the pooling allocator's per-slot reservation, so a clamp-approved grant is
        // always one the pool can back.
        memory_bytes: crate::wasm_exec::max_verb_memory_bytes(),
        wall_clock_ms: env_u64("RESTACT_MAX_VERB_WALL_MS", crate::wasm_exec::DEFAULT_MAX_VERB_WALL_MS),
    }
}

/// Parse the `kind` upload param: `function` or `action`, with no default, so an upload never deploys a verb that
/// may write without saying so.
pub(crate) fn parse_kind(kind: Option<&str>, verb: &str) -> Result<VerbKind, Refusal> {
    let Some(token) = kind else {
        return Err(Refusal::invalid("kind is required: 'function' or 'action'", verb).about("kind"));
    };
    VerbKind::parse(token).ok_or_else(|| {
        Refusal::invalid(format!("kind must be 'function' or 'action' (got '{token}')"), verb).about("kind")
    })
}

/// A route's object path must be canonical. The registry ignores empty segments, so
/// `/x`, `x/`, `a//b` and `/` (also after percent decoding) all alias a different spelling's registration; refuse
/// them on the verb-defining and verb-property routes, for every caller. The empty object path (the service
/// root, `:verb`) is canonical. A `:` is refused here and not in the shared path check: no request can name such a
/// route, but a verb may store an object whose name holds one.
pub(crate) fn non_canonical_object_path(route: &str) -> bool {
    let (object_path, _verb) = crate::wasm_exec::split_route(route);
    !object_path.is_empty()
        && (object_path.contains(':')
            || object_path.split('/').any(|s| s.is_empty() || s == "." || s == ".." || s.starts_with('@')))
}

pub(crate) fn check_canonical_route(route: &str) -> Result<(), Refusal> {
    if non_canonical_object_path(route) {
        return Err(Refusal::invalid(
            "the object path must be canonical: no empty, '.', '..' or '@' segment, no ':' and no leading or trailing '/'",
            route,
        )
        .about("verb"));
    }
    Ok(())
}

/// Whether `route` names a verb on an object path that takes no new code (ADR-0234).
pub(crate) fn hidden_route(route: &str) -> bool {
    crate::wasm_exec::hidden_path_char(crate::wasm_exec::split_route(route).0)
}

/// Asked wherever a request would store new code at `route`, whether or not a verb is there.
pub(crate) fn check_new_code_route(route: &str) -> Result<(), Refusal> {
    if hidden_route(route) {
        return Err(Refusal::invalid(crate::wasm_exec::HIDDEN_ROUTE_DETAIL, route).about("verb"));
    }
    Ok(())
}

/// The route bound (#862), in decoded UTF-8 bytes of the longer of the request route and its stored (`{x}` -> `{id}`)
/// form: every discovery surface repeats the route.
fn route_len(route: &str) -> usize {
    route.len().max(crate::registry::canonical_route(route).len())
}

/// A declared entry in the one spelling a discovery entry writes: the `/a/:x` alias joined as a route's is, then the
/// object path without empty segments (so `a/:x` and `/a:x` are `a:x`), `:`, the verb name. A `*:` pattern
/// (`*/:x` joins to `*:x`) and an entry with no `:` are otherwise left as written; `{x}` is kept, since on a
/// concrete entry it names an object (ADR-0043).
pub(crate) fn canonical_call_entry(e: &str) -> String {
    let e = &*crate::registry::join_verb_alias(e);
    if e.starts_with('*') || !e.contains(':') {
        return e.to_string();
    }
    let (path, verb) = crate::wasm_exec::split_route(e);
    let path: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    format!("{}:{verb}", path.join("/"))
}

/// Whether some call could name the concrete entry `e`: its object path is empty (the service root) or addressable,
/// without a `:` and within the character rule (ADR-0234), and its verb name is one a definition may have.
fn is_callable_entry(e: &str) -> bool {
    let e = canonical_call_entry(e);
    let (path, verb) = crate::wasm_exec::split_route(&e);
    (path.is_empty() || (crate::wasm_exec::is_addressable_object_path(path) && !path.contains(':')))
        && !hidden_route(&e)
        && crate::wasm_exec::is_verb_name(verb)
}

/// The start of an entry, enough to find it in the request without repeating a long one, with what a reader
/// would not see escaped. An entry within the character rule (ADR-0234) is shown as written.
fn shown_entry(e: &str) -> String {
    let (start, cut) = match e.char_indices().nth(64) {
        Some((cut, _)) => (&e[..cut], "…"),
        None => (e, ""),
    };
    if !crate::wasm_exec::hidden_path_char(start) {
        return format!("{start}{cut}");
    }
    let mut shown = String::new();
    for (c, unseen) in crate::invisible::with_unseen(start) {
        if unseen || c.is_control() || (c.is_whitespace() && c != ' ') {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown + cut
}

/// The most placeholder entries one deploy's warnings name; the rest are counted.
const MAX_NAMED_PLACEHOLDERS: usize = 8;

/// One warning for each distinct entry with a `{…}` segment. It names the object called that, which is valid but
/// rarely what the author of a `{id}` route meant.
pub(crate) fn placeholder_call_warnings(entries: &[String]) -> Vec<String> {
    let mut distinct: BTreeSet<String> = entries.iter().map(|e| canonical_call_entry(e)).collect();
    distinct.retain(|e| !e.contains('*') && crate::registry::has_wild_segment(crate::wasm_exec::split_route(e).0));
    let mut out: Vec<String> = distinct
        .iter()
        .take(MAX_NAMED_PLACEHOLDERS)
        .map(|e| {
            format!(
                "calls entry '{}' names one object: a '{{...}}' segment here is matched as written, not as a pattern; list \
                 the route of each object, or in an action that is not an HTTP verb declare '*:{}' to call any object's",
                shown_entry(e),
                shown_entry(crate::wasm_exec::split_route(e).1)
            )
        })
        .collect();
    if let Some(more @ 1..) = distinct.len().checked_sub(MAX_NAMED_PLACEHOLDERS) {
        out.push(format!("{more} more calls entries with a '{{...}}' segment are matched as written too"));
    }
    out
}

/// Whether `s` begins with a URI scheme and `://` (RFC 3986 scheme grammar, any letter case).
fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once("://") else { return false };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Bound the declared `produces` value; never truncates.
pub(crate) fn check_produces_len(produces: Option<&str>, verb: &str) -> Result<(), Refusal> {
    match produces {
        Some(pr) if pr.len() > MAX_PRODUCES_BYTES => {
            let detail = format!("produces exceeds {MAX_PRODUCES_BYTES} bytes (got {})", pr.len());
            Err(Refusal::invalid(detail, verb).about("produces"))
        }
        _ => Ok(()),
    }
}

/// The type a verb answers: the declared one, else JSON for a script, the type its runner hands back (ADR-0198), else
/// none. Worked out from the current code at each read and never stored, so a default follows a code replacement.
pub(crate) fn effective_produces(declared: Option<&str>, source_media_type: &str) -> Option<String> {
    match declared {
        Some(p) => Some(p.to_string()),
        None if matches!(source_media_type, "text/javascript" | "text/x-python") => {
            Some("application/json".to_string())
        }
        None => None,
    }
}

/// `produces` is a header value naming exactly one ASCII media type, so a bad value fails visibly at deploy (a 201 and a
/// silently dropped header otherwise).
pub(crate) fn check_produces_media(produces: &str, verb: &str) -> Result<(), Refusal> {
    // Exactly one media type (#977): a list or a slash-less value could be read by a browser as a
    // script-capable type the host's classifier did not see. It runs first so a non-ASCII value gets
    // this message, not the bare header-value one.
    if !produces.is_ascii() || !crate::http_util::is_single_media_type(produces) {
        return Err(Refusal::invalid(
            "produces must be exactly one ASCII media type (type/subtype with optional parameters; no comma list)",
            verb,
        )
        .about("produces"));
    }
    // A control character in a parameter passes the type test above but is not a header value.
    if HeaderValue::from_str(produces).is_err() {
        return Err(Refusal::invalid("produces is not a valid media type", verb).about("produces"));
    }
    Ok(())
}

/// Only a function may answer with the presentation media type, by `produces` or any `http_produces` entry
/// (restact#279). Shared by the deploy handler and the seed plan, which deploy without it.
pub(crate) fn check_presentation_kind(
    kind: VerbKind,
    produces: Option<&str>,
    http_produces: &[String],
    verb: &str,
) -> Result<(), Refusal> {
    if kind != VerbKind::Action {
        return Ok(());
    }
    let ui = crate::discovery::is_presentation_type;
    let param = if produces.is_some_and(ui) {
        "produces"
    } else if http_produces.iter().any(|t| ui(t)) {
        "http_produces"
    } else {
        return Ok(());
    };
    Err(Refusal::invalid(
        format!(
            "{param} names {}, which only a function may answer with (kind=function)",
            crate::discovery::PRESENTATION_MEDIA_TYPE
        ),
        verb,
    )
    .about(param))
}

/// Bound a decoded verb description; over the bound is refused, never truncated (the deployer's own text).
pub(crate) fn check_description_len(description: &str, verb: &str) -> Result<(), Refusal> {
    if description.len() > MAX_DESCRIPTION_BYTES {
        return Err(Refusal::invalid(
            format!("description exceeds {MAX_DESCRIPTION_BYTES} bytes (got {})", description.len()),
            verb,
        )
        .about("description"));
    }
    Ok(())
}

/// ADR-0108 D1/D2: `exec` is strict (`public` | `owner`, anything else refused) and sets `execute` only.
pub(crate) fn parse_exec(exec: Option<&str>, verb: &str) -> Result<Option<Subject>, Refusal> {
    match exec {
        None => Ok(None),
        Some("public") => Ok(Some(Subject::Public)),
        Some("owner") => Ok(Some(Subject::Owner)),
        Some(other) => {
            Err(Refusal::invalid(format!("exec must be 'public' or 'owner' (got '{other}')"), verb).about("exec"))
        }
    }
}

fn policy_shape_refusal(e: impl std::fmt::Display) -> String {
    format!(
        "'$policy' must be an object with read/write/delete arrays of subject tokens and an optional publish \
         list: {e}"
    )
}

/// The `$policy` rule every writer meets (ADR-0031): known members, `read` named, and in each list sent 1 to 64 known
/// matchers, and only an `inherit` this host applies (`folder_rules`: `RESTACT_POLICY_INHERITANCE`). `Ok` is the
/// canonical text to store, `Err` the refusal detail, which names the list or member.
fn canonical_policy(v: &serde_json::Value, folder_rules: bool) -> Result<String, String> {
    if let Some(m) = store::policy_unknown_member(v) {
        return Err(format!(
            "'$policy' has an unknown member '{m}'; the members are read, list, write, delete, create, publish and inherit"
        ));
    }
    // Ahead of the record parse, so the refusal names the list and the entry rather than the policy's shape.
    if let Some(list) = v.get("publish") {
        crate::policy::PublishList::from_value(list).map_err(|e| format!("'$policy' {e}"))?;
    }
    let rec: store::ObjectPolicyRecord = serde_json::from_value(v.clone()).map_err(|e| match mistyped_member(v) {
        Some(m) => policy_shape_refusal(format!("'{m}': {e}")),
        None => policy_shape_refusal(e),
    })?;
    // serde also reads a struct from an array, by position.
    if !v.is_object() {
        return Err(policy_shape_refusal("an array is not a policy"));
    }
    // A rule that leaves `read` out could open an object its writer meant to keep closed.
    if v.get("read").is_none() {
        return Err("'$policy' must name 'read', the list of who may read".to_string());
    }
    let folder = rec.inherit == store::Inherit::Folder;
    for (name, list) in [("read", &rec.read), ("write", &rec.write), ("delete", &rec.delete)] {
        if let Some(fault) = v.get(name).and_then(|_| list_fault(name, list, folder)) {
            return Err(format!("'$policy' list '{name}' {fault}"));
        }
    }
    if rec.create.is_some() && !folder {
        return Err("'$policy' list 'create' needs \"inherit\": true; without it the list decides nothing".to_string());
    }
    for (name, list) in [("list", &rec.list), ("create", &rec.create)] {
        if let Some(fault) = list.as_deref().and_then(|list| exact_list_fault(name, list, folder)) {
            return Err(format!("'$policy' list '{name}' {fault}"));
        }
    }
    // A marker the host does not apply would tell its writer that the folder's rule protects what is below.
    if rec.inherit == store::Inherit::Folder && !folder_rules {
        return Err("'$policy' inherit: true needs RESTACT_POLICY_INHERITANCE, which is off on this host; to let \
                    the folder's readers read what is below it, send inherit [\"read\"]"
            .to_string());
    }
    Ok(serde_json::to_string(&rec).unwrap_or_default())
}

/// [`canonical_policy`] for a secret (ADR-0087), which governs nothing below it, has no topic and no subject property.
/// The refusals are fixed texts, since the body they are about may hold a value.
pub(crate) fn secret_policy(v: &serde_json::Value) -> Result<String, &'static str> {
    const DETAIL: &str =
        "'$policy' of a secret must be an object that names 'read', and may name 'write' and 'delete', \
                          each an array of 1 to 64 known subject matchers";
    for (name, member) in v.as_object().ok_or(DETAIL)? {
        match name.as_str() {
            "read" | "write" | "delete" => {
                let mut words = member.as_array().into_iter().flatten().filter_map(serde_json::Value::as_str);
                if words.any(crate::policy::is_creator_word) {
                    return Err(match name.as_str() {
                        "read" => "'$policy' of a secret: 'read' does not take 'creator'; use 'owner'",
                        "write" => "'$policy' of a secret: 'write' does not take 'creator'; use 'owner'",
                        _ => "'$policy' of a secret: 'delete' does not take 'creator'; use 'owner'",
                    });
                }
            }
            "create" => return Err("'$policy' of a secret takes no 'create': it governs nothing below it"),
            "inherit" if *member == serde_json::Value::Bool(false) => {}
            "inherit" => {
                return Err("'$policy' of a secret takes 'inherit' only as false: it governs nothing below it")
            }
            "list" | "publish" => return Err("'$policy' of a secret takes neither 'list' nor 'publish'"),
            _ => return Err(DETAIL),
        }
    }
    let text = canonical_policy(v, false).map_err(|_| DETAIL)?;
    let rec: store::ObjectPolicyRecord = serde_json::from_str(&text).map_err(|_| DETAIL)?;
    for word in rec.read.iter().chain(&rec.write).chain(&rec.delete) {
        if matches!(Subject::try_parse(word), Some(Subject::Prop(_))) {
            return Err("'$policy' of a secret takes no 'prop:' matcher: a secret has no subject property");
        }
        if word.contains('\0') {
            return Err(DETAIL);
        }
    }
    Ok(text)
}

/// Why a `$policy` is refused from a writer who does not own the object (ADR-0031): the lists it leaves out.
/// `None` when it names all three. `text` is the canonical form, which holds no list that was not sent.
pub(crate) fn unnamed_lists_refusal(text: &str) -> Option<String> {
    let rule: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let missing: Vec<String> =
        ["read", "write", "delete"].iter().filter(|l| rule.get(**l).is_none()).map(|l| format!("'{l}'")).collect();
    (!missing.is_empty()).then(|| {
        format!(
            "'$policy' on an object that somebody else owns must name {}; 'owner' in it is the object's owner, not the caller",
            missing.join(" and ")
        )
    })
}

/// The first member of a `$policy` object whose value has the wrong JSON type.
fn mistyped_member(v: &serde_json::Value) -> Option<&'static str> {
    let strings = |x: &serde_json::Value| x.as_array().is_some_and(|a| a.iter().all(serde_json::Value::is_string));
    let list =
        ["read", "list", "write", "delete", "create"].into_iter().find(|n| v.get(*n).is_some_and(|x| !strings(x)));
    let inherit = |x: &serde_json::Value| <store::Inherit as serde::Deserialize>::deserialize(x).is_err();
    list.or_else(|| v.get("inherit").is_some_and(inherit).then_some("inherit"))
}

/// What is wrong with the list `name` that a `$policy` sends. Only the `read` list may hold `inherited` (ADR-0062).
fn list_fault(name: &str, list: &[String], folder: bool) -> Option<String> {
    if list.is_empty() {
        return Some("is empty; [\"owner\"] admits nobody else".to_string());
    }
    if list.len() > MAX_MATCHERS_PER_ACTION {
        return Some(format!("has {} matchers; the limit is {MAX_MATCHERS_PER_ACTION}", list.len()));
    }
    list.iter().find_map(|word| {
        if word.len() > MAX_MATCHER_LEN {
            Some(format!("holds a matcher of {} bytes; the limit is {MAX_MATCHER_LEN}", word.len()))
        } else if word.trim() == "inherited" {
            (name != "read").then(|| "holds 'inherited', which only 'read' may hold".to_string())
        } else if crate::policy::is_creator_word(word) {
            (!(folder && matches!(name, "write" | "delete")))
                .then(|| "does not take 'creator'; use 'owner'".to_string())
        } else if !Subject::accepted_in_list(word) {
            Some(
                "holds an unrecognized subject matcher, or one without its name \
                 (use public/owner/sub:/role:/group:/scope:/claim:/prop:)"
                    .to_string(),
            )
        } else {
            None
        }
    })
}

/// [`list_fault`] for an exact list (`list`, `create`), which names the two words another list in the host takes and
/// these do not.
fn exact_list_fault(name: &str, list: &[String], folder: bool) -> Option<String> {
    let foreign = |word: &String| {
        if word == "inherited" {
            Some("'inherited'")
        } else if word.starts_with("readers:") {
            Some("'readers:'")
        } else {
            None
        }
    };
    match list.iter().find_map(foreign) {
        Some(word) => Some(format!("does not take {word} (use public/owner/sub:/role:/group:/scope:/claim:/prop:)")),
        None => list_fault(name, list, folder),
    }
}

/// [`canonical_policy`] for the write core, which is handed JSON text. It is read as a request body is, so a
/// repeated member or a U+0000 is refused as on the data plane.
pub(crate) fn canonical_policy_text(text: &str, folder_rules: bool) -> Result<String, String> {
    let v = crate::strict_json::from_slice(text.as_bytes()).map_err(policy_shape_refusal)?;
    canonical_policy(&v, folder_rules)
}

/// The members of an object write (the data plane's per-member rules): `$policy` validated and stored canonical
/// (ADR-0031), `$owner` a restatement (ADR-0111 D1, decided in `check_object_write`), every other `$`/`@` name refused
/// (ADR-0023), a top-level `null` a removal, every value normalised (ADR-0136 D6). A removal needs the authority that
/// sets the member, and the authority to set `$policy` is the object's write policy, both enforced in `object_put`.
pub(crate) fn check_members(
    obj: &serde_json::Map<String, serde_json::Value>,
    object_path: &str,
    folder_rules: bool,
) -> Result<Members, Refusal> {
    let mut incoming = BTreeMap::new();
    let mut removals = BTreeSet::new();
    for (k, v) in obj {
        if k == "$policy" && v.is_null() {
            removals.insert(k.clone());
            continue;
        }
        if k == "$policy" {
            let stored = canonical_policy(v, folder_rules).map_err(|detail| Refusal::invalid(detail, object_path))?;
            incoming.insert(k.clone(), stored.into());
            continue;
        }
        if k == "$owner" {
            match v.as_str().map(str::trim) {
                Some(s) if !s.is_empty() => {
                    incoming.insert(k.clone(), s.into());
                    continue;
                }
                _ => return Err(Refusal::invalid("'$owner' must be a non-empty subject string", object_path)),
            }
        }
        if crate::wasm_exec::props::is_reserved_property(k) {
            return Err(Refusal::invalid(format!("'{k}' is in a reserved namespace and cannot be set"), object_path));
        }
        if v.is_null() {
            removals.insert(k.clone());
            continue;
        }
        match crate::canonical_json::normalize_value(v.clone()) {
            Ok(nv) => {
                incoming.insert(k.clone(), nv);
            }
            Err(e) => return Err(Refusal::invalid(format!("property '{k}': {e}"), object_path)),
        }
    }
    Ok(Members { incoming, removals })
}

/// A client-addressable object path: within the cap, not empty, no reserved `@` segment. The detail names the cap,
/// never the path.
pub(crate) fn check_object_path(object_path: &str) -> Result<(), Refusal> {
    if is_addressable_object_path(object_path) {
        return Ok(());
    }
    Err(Refusal::invalid(
        if object_path.len() > MAX_OBJECT_PATH_BYTES {
            path_cap_detail()
        } else {
            "object path is empty or uses the reserved '@' namespace".into()
        },
        "",
    ))
}

/// The route bound (#862). Applied where a route can be created (deploy, `PUT :code`/`:policy`), never to stored
/// verbs, reads or deletes, so an over-long stored verb still loads and can go.
pub(crate) fn check_route_len(max: usize, route: &str) -> Result<(), Refusal> {
    // The object part is capped whatever the operator's route bound: a longer one could be deployed but
    // never addressed again. Counted as the route bound is: the longer of the request spelling and the
    // stored `{id}` form.
    let stored = crate::registry::canonical_route(route);
    if crate::wasm_exec::split_route(route).0.len().max(crate::wasm_exec::split_route(&stored).0.len())
        > MAX_OBJECT_PATH_BYTES
    {
        return Err(Refusal::invalid(path_cap_detail(), "").about("verb"));
    }
    let n = route_len(route);
    if n > max {
        return Err(Refusal::invalid(format!("route exceeds {max} bytes (got {n})"), route).about("verb"));
    }
    Ok(())
}

impl WriteRules {
    pub(crate) fn from_state(state: &AppState) -> Self {
        WriteRules {
            max_route_bytes: state.max_route_bytes,
            ceiling: verb_limit_ceiling(),
            llm_connector: crate::egress::llm_connector_available(state.egress.as_ref()),
            binding: state.object_binding,
            folder_rules: state.policy_inheritance,
        }
    }

    /// Rules for an offline command, from the server's own environment (ADR-0193 D7). `llm-connector` cannot be known
    /// offline, so a script verb keeps the `llm` grant it asks for; the audit tolerates a narrower stored one.
    pub(crate) fn from_env(binding: ObjectBinding) -> Result<Self, String> {
        Ok(WriteRules {
            max_route_bytes: crate::management::parse_max_route_bytes(
                std::env::var_os("RESTACT_MAX_ROUTE_BYTES").as_deref(),
            )?,
            ceiling: verb_limit_ceiling(),
            llm_connector: true,
            binding,
            folder_rules: crate::wasm_exec::policy_inheritance_from_env(),
        })
    }

    /// Rules for a unit test: no connector, the default ceilings and a 512-byte route bound.
    #[cfg(test)]
    pub(crate) fn for_tests(binding: ObjectBinding) -> Self {
        WriteRules {
            max_route_bytes: 512,
            ceiling: verb_limit_ceiling(),
            llm_connector: false,
            binding,
            folder_rules: false,
        }
    }

    /// [`check_route_len`] at this host's `RESTACT_MAX_ROUTE_BYTES`.
    pub(crate) fn check_route_len(&self, route: &str) -> Result<(), Refusal> {
        check_route_len(self.max_route_bytes, route)
    }

    /// A seed's object path: what the data plane accepts, within the character rule (ADR-0234) and without a `:`.
    /// The segment limit alone is left to the apply, since an object already stored deeper stays seedable.
    pub(crate) fn check_seed_object_path(&self, path: &str) -> Result<(), Refusal> {
        check_object_path(path)?;
        let refusal = crate::wasm_exec::new_object_path_refusal(path);
        if let Some(detail) = refusal.filter(|_| crate::wasm_exec::hidden_path_char(path)) {
            return Err(Refusal::invalid(detail, ""));
        }
        if path.contains(':') {
            return Err(Refusal::invalid("object path may not contain ':'", ""));
        }
        Ok(())
    }

    /// A seed's verb route: canonical, within the route bound, naming a verb on a concrete object path (the root
    /// scope and a leading wildcard are operator-gated over HTTP and are never seeded), on an anchor an object entry
    /// could name.
    pub(crate) fn check_seed_route(&self, route: &str) -> Result<(), Refusal> {
        if hidden_route(route) {
            return Err(Refusal::invalid(crate::wasm_exec::HIDDEN_ROUTE_DETAIL, ""));
        }
        if route.chars().any(char::is_control) {
            return Err(Refusal::invalid("route may not contain a control character", ""));
        }
        check_canonical_route(route)?;
        self.check_route_len(route)?;
        let (object_path, verb) = crate::wasm_exec::split_route(route);
        if !route.contains(':') || verb.is_empty() {
            return Err(Refusal::invalid("a verb route is '<object path>:<verb>'", ""));
        }
        if object_path.is_empty() {
            return Err(Refusal::invalid("a verb at the root scope cannot be seeded", ""));
        }
        let first = object_path.split('/').next().unwrap_or("");
        if first.starts_with('{') || first == "*" {
            return Err(Refusal::invalid("a verb anchored at a leading wildcard cannot be seeded", ""));
        }
        // The anchor is an object path: whatever an object entry may not be, a verb's anchor may not be.
        self.check_seed_object_path(object_path)
    }

    /// The declared `calls`: no URI scheme (the grammar reserves that form for calls to other servers, so a scheme
    /// entry names no verb here), each entry within the route bound, at most 256 of them, and none that no call can
    /// match. An entry with a `*` is a pattern, which the call-graph check judges.
    pub(crate) fn check_calls(&self, entries: &[String], verb: &str) -> Result<(), Refusal> {
        if let Some(e) = entries.iter().find(|e| has_uri_scheme(e)) {
            let shown = shown_entry(e);
            return Err(Refusal::invalid(
                format!("calls entry '{shown}' begins with a URI scheme; a calls entry names a route on this host"),
                verb,
            )
            .about("calls"));
        }
        let max = self.max_route_bytes;
        let mut count = 0usize;
        for e in entries {
            count += 1;
            if e.len() > max {
                let detail = format!("calls entry exceeds {max} bytes (got {})", e.len());
                return Err(Refusal::invalid(detail, verb).about("calls"));
            }
        }
        if count > MAX_DECLARED_CALLS {
            let detail = format!("calls exceeds {MAX_DECLARED_CALLS} entries (got {count})");
            return Err(Refusal::invalid(detail, verb).about("calls"));
        }
        if let Some(e) = entries.iter().find(|e| !e.contains('*') && !is_callable_entry(e)) {
            let why = if hidden_route(&canonical_call_entry(e)) {
                crate::wasm_exec::HIDDEN_ROUTE_DETAIL.to_string()
            } else {
                format!(
                    "an entry is '<object path>:<verb>', the path without a ':' or a '.', '..' or '@' segment and at most \
                     {} bytes, the verb camelCase ([a-z][a-zA-Z0-9]*); entries are separated by a ',' that is not \
                     percent-encoded",
                    crate::wasm_exec::MAX_OBJECT_PATH_BYTES
                )
            };
            let detail = format!("calls entry '{}' names no route a verb can have: {why}", shown_entry(e));
            return Err(Refusal::invalid(detail, verb).about("calls"));
        }
        Ok(())
    }

    /// M1.1: each uploader-requested limit is clamped to the server ceiling, so a malicious upload cannot
    /// self-grant unbounded fuel, memory or wall time. `mem_mb` is attacker-controlled: an overflowing byte
    /// count is refused rather than wrapped (M1.2). A 0 is refused: a call ends on it at once, and the x-restact
    /// schema has no `maxDurationSeconds` of 0.
    pub(crate) fn limits(
        &self,
        fuel: Option<u64>,
        mem_mb: Option<usize>,
        wall_ms: Option<u64>,
        verb: &str,
    ) -> Result<Limits, Refusal> {
        for (name, zero) in [("fuel", fuel == Some(0)), ("mem_mb", mem_mb == Some(0)), ("wall_ms", wall_ms == Some(0))]
        {
            if zero {
                let detail = format!("{name} must be at least 1 (got 0); omit it for the default");
                return Err(Refusal::invalid(detail, verb).about(name));
            }
        }
        let d = Limits::default();
        let memory_bytes = match mem_mb {
            Some(m) => match m.checked_mul(1024 * 1024) {
                Some(b) => b,
                None => {
                    return Err(Refusal::invalid(format!("mem_mb={m} overflows the byte count"), verb).about("mem_mb"))
                }
            },
            None => d.memory_bytes,
        };
        Ok(Limits { fuel: fuel.unwrap_or(d.fuel), memory_bytes, wall_clock_ms: wall_ms.unwrap_or(d.wall_clock_ms) }
            .clamped_to(&self.ceiling))
    }

    /// The ceiling a definition copied from another is clamped to, as an upload's limits are.
    pub(crate) fn ceiling(&self) -> Limits {
        self.ceiling
    }

    /// Whether this host implements the `llm` capability (it offers `llm-connector`).
    pub(crate) fn llm_offered(&self) -> bool {
        self.llm_connector
    }

    /// Each grant parameter is exactly `allow` or `deny`: a typo must not grant a capability the deployer meant to
    /// withhold. `deny` is accepted for all five; `webhook=allow` is refused, since this host has no `webhook`
    /// capability and the deployer must learn the verb cannot work here (ADR-0205).
    pub(crate) fn grants(
        &self,
        compose: Option<&str>,
        object: Option<&str>,
        event: Option<&str>,
        llm: Option<&str>,
        webhook: Option<&str>,
        verb: &str,
    ) -> Result<Grants, Refusal> {
        let flags = [("compose", compose), ("object", object), ("event", event), ("llm", llm), ("webhook", webhook)];
        for (name, value) in flags {
            if let Some(other) = value.filter(|v| !matches!(*v, "allow" | "deny")) {
                let shown: String = other.chars().flat_map(char::escape_default).take(64).collect();
                let detail = format!("{name} must be 'allow' or 'deny' (got '{shown}')");
                return Err(Refusal::invalid(detail, verb).about(name));
            }
        }
        if webhook == Some("allow") {
            return Err(Refusal::invalid(unimplemented_grant_detail("webhook"), verb).about("webhook"));
        }
        let stated = |v: Option<&str>| v.map(|v| v == "allow");
        Ok(Grants { compose: stated(compose), data: stated(object), event: stated(event), llm: stated(llm) })
    }
}

/// The detail of the `400` for `<name>=allow` on a host that does not implement the capability.
pub(crate) fn unimplemented_grant_detail(name: &str) -> String {
    format!("{name}=allow: this server does not implement the {name} capability, so the verb cannot hold it here; send {name}=deny or omit the parameter")
}

#[cfg(test)]
mod tests {
    use super::{canonical_call_entry, effective_produces};

    /// A script with no declared `produces` answers JSON; a declared type and a component are untouched.
    #[test]
    fn a_script_deploy_defaults_produces_to_json() {
        let json = Some("application/json".to_string());
        assert_eq!(effective_produces(None, "text/javascript"), json);
        assert_eq!(effective_produces(None, "text/x-python"), json);
        assert_eq!(effective_produces(None, "application/wasm"), None);
        assert_eq!(effective_produces(Some("text/plain"), "text/javascript").as_deref(), Some("text/plain"));
        assert_eq!(effective_produces(Some("text/html"), "application/wasm").as_deref(), Some("text/html"));
    }

    /// A pattern written in the alias spelling, `*/:x`, is the pattern `*:x`; the concrete rows are guards.
    #[test]
    fn call_entries_join_the_verb_alias() {
        for (raw, want) in
            [("a/:x", "a:x"), ("/a/b/:x", "a/b:x"), ("*/:x", "*:x"), ("*:x", "*:x"), ("a:x", "a:x"), ("x", "x")]
        {
            assert_eq!(canonical_call_entry(raw), want, "{raw:?}");
        }
    }
}
