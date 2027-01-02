//! Pure types and helpers for the executor — no Wasmtime/`bindgen!` coupling.
//!
//! Everything here is side-effect-free and unit-testable in isolation: the
//! capability set, the verb taxonomy, deploy/invoke error taxonomies, resource
//! limits, the deploy-options bundle, and the route/import/path validators. The
//! Wasmtime-coupled execution core lives in the parent module
//! ([`crate::wasm_exec`]); these are re-exported from there so existing
//! `crate::wasm_exec::{InvokeError, VerbKind, …}` paths keep resolving.

use std::collections::HashSet;

use crate::policy::Policy;
use crate::registry::Refused;

pub use crate::compile_child::CompileLimit;

/// The attenuable capability set for an invocation (Milestone E-3). `host`
/// (logging) is always present; `compose` is the gated capability. The
/// effective set flows DOWN a composition tree as the intersection of each
/// node's GRANTED capabilities, so a descendant never exceeds an ancestor.
/// (With only `compose` today the intersection reduces to the per-node grant;
/// it generalizes to future capabilities — egress/kv — where a parent's lack
/// genuinely narrows a child.)
#[derive(Clone, Copy, Debug)]
pub struct CapSet {
    pub compose: bool,
    /// Object-graph data access (the `object` interface; ADR-0023).
    pub data: bool,
    /// Event publish (the `event` interface; ADR-0039).
    pub event: bool,
    /// Typed-connector `llm.complete` (the `llm` interface; ADR-0095). Like
    /// `event`, EFFECTFUL — a `function` frame never carries this true in
    /// practice (deploy refuses a `function` that imports `llm`; ADR-0095 D4)
    /// but the attenuation still flows down a composition tree exactly like
    /// `compose`/`data`/`event` so a descendant never exceeds an ancestor.
    pub llm: bool,
}

impl CapSet {
    /// The full host grant (the ceiling for a request root).
    pub fn all() -> Self {
        Self { compose: true, data: true, event: true, llm: true }
    }
    pub fn intersect(self, other: CapSet) -> Self {
        Self {
            compose: self.compose && other.compose,
            data: self.data && other.data,
            event: self.event && other.event,
            llm: self.llm && other.llm,
        }
    }
}

/// Is `import` the interface `name`? Matched whole, less any `@version`, so a longer name is refused as the unknown
/// interface it is.
pub(crate) fn is_interface(import: &str, name: &str) -> bool {
    import.split('@').next() == Some(name)
}

/// Does this import set declare the (gated) compose capability?
pub(crate) fn declares_compose(imports: &[String]) -> bool {
    imports.iter().any(|i| is_interface(i, "rest-act:plugin/compose"))
}

/// Does this import set declare the (gated) object-data capability (ADR-0023)?
pub(crate) fn declares_data(imports: &[String]) -> bool {
    imports.iter().any(|i| is_interface(i, "rest-act:plugin/object"))
}

/// Does this import set declare the (gated) event-publish capability (ADR-0039)?
pub(crate) fn declares_event(imports: &[String]) -> bool {
    imports.iter().any(|i| is_interface(i, "rest-act:plugin/event"))
}

/// Does this import set declare the (gated) `llm` typed-connector capability
/// (ADR-0095 D1/D3)?
pub(crate) fn declares_llm(imports: &[String]) -> bool {
    imports.iter().any(|i| is_interface(i, "rest-act:plugin/llm"))
}

/// The gated capabilities an import set declares, by grant flag (ADR-0205).
pub(crate) fn declared_caps(imports: &[String]) -> crate::registry::HeldGrants {
    crate::registry::HeldGrants {
        compose: declares_compose(imports),
        data: declares_data(imports),
        event: declares_event(imports),
        llm: declares_llm(imports),
    }
}

/// The capabilities `rec` holds a grant decision for; a record written before the list existed holds one for each
/// capability its code imports.
pub(crate) fn held_grants(rec: &crate::store::DeploymentRecord) -> crate::registry::HeldGrants {
    match &rec.grants_held {
        Some(names) => crate::registry::HeldGrants::from_names(names),
        None => declared_caps(&rec.imports),
    }
}

/// What `rec` is granted of the gated interfaces that act with a caller's authority (ADR-0205).
pub(crate) fn effective_grants(rec: &crate::store::DeploymentRecord) -> ScriptGrants {
    ScriptGrants {
        compose: rec.granted_compose && declares_compose(&rec.imports),
        object: rec.granted_data && declares_data(&rec.imports),
        event: super::effective_event_grant(rec.kind, rec.granted_event && declares_event(&rec.imports)),
        // Never effective for a function (ADR-0095 D4), though the record holds the declared grant.
        llm: super::effective_llm_grant(rec.kind, &rec.imports, rec.granted_llm),
    }
}

/// Is this one import the HTTP `request` or `response` interface?
pub(crate) fn is_http_import(import: &str) -> bool {
    is_interface(import, "rest-act:plugin/request") || is_interface(import, "rest-act:plugin/response")
}

/// Per-object data caps (ADR-0023 / review H-sec3): bound how much an object's
/// data plane can hold so an (anonymous) caller can't fill the store unbounded.
pub(crate) const MAX_OBJECT_KEYS: usize = 1024;
pub(crate) const MAX_OBJECT_BYTES: usize = 1024 * 1024; // 1 MiB of serialized attrs per object

/// The longest object path the host stores or addresses, in bytes. An object's path is also its
/// event topic, so this is the topic cap (`events::MAX_TOPIC_BYTES`); the store's index keys
/// stay well inside their limits at this length.
pub const MAX_OBJECT_PATH_BYTES: usize = 1024;

/// The most segments a NEW object's path may have; each segment is a level the ancestor walks read.
/// An object already stored deeper stays usable, and rows that are not objects are not held to it.
pub const MAX_NEW_OBJECT_SEGMENTS: usize = 32;

/// The `invalid-input` detail for a new object that breaks the character rule (ADR-0234).
pub(crate) const HIDDEN_NEW_OBJECT_DETAIL: &str =
    "a new object's path may hold no control, format or blank character, and no segment may start or end with a space";

/// The same rule for the object path of a verb route or a `calls` entry.
pub(crate) const HIDDEN_ROUTE_DETAIL: &str = "a verb's object path may hold no control, format or blank character, \
     and no segment may start or end with a space";

/// Whether `path` breaks the character rule for a new path (ADR-0234).
pub(crate) fn hidden_path_char(path: &str) -> bool {
    if path.split('/').any(|s| s.starts_with(' ') || s.ends_with(' ')) {
        return true;
    }
    // A joiner passes only directly after a visible character above ASCII, a selector that passes included.
    let mut joinable = false;
    for (c, unseen) in crate::invisible::with_unseen(path) {
        let joiner = joinable && matches!(c, '\u{200c}' | '\u{200d}');
        if c.is_control() || (c.is_whitespace() && c != ' ') || (unseen && !joiner) {
            return true;
        }
        joinable = !unseen && !c.is_ascii();
    }
    false
}

/// The refusal text for a new object at `path`, if any. The segment limit answers first.
pub(crate) fn new_object_path_refusal(path: &str) -> Option<String> {
    if path.split('/').nth(MAX_NEW_OBJECT_SEGMENTS).is_some() {
        return Some(format!("a new object's path may have at most {MAX_NEW_OBJECT_SEGMENTS} segments"));
    }
    hidden_path_char(path).then(|| HIDDEN_NEW_OBJECT_DETAIL.to_string())
}

/// Call only where nothing is stored at `path`, before the first ancestor or policy walk.
pub(crate) fn refuse_new_object_path(path: &str) -> std::result::Result<(), InvokeError> {
    match new_object_path_refusal(path) {
        Some(detail) => Err(InvokeError::BadRequest(detail)),
        None => Ok(()),
    }
}

/// The `invalid-input` detail for a path over the cap. Names the cap, never the path.
pub(crate) fn path_cap_detail() -> String {
    format!("object path is longer than {MAX_OBJECT_PATH_BYTES} bytes")
}

/// `BadRequest` for a path over the cap, so every write path refuses it alike.
pub(crate) fn refuse_over_cap(path: &str) -> std::result::Result<(), InvokeError> {
    if path.len() > MAX_OBJECT_PATH_BYTES {
        return Err(InvokeError::BadRequest(path_cap_detail()));
    }
    Ok(())
}

/// Is `path` a client-addressable object path? Rejects a path over [`MAX_OBJECT_PATH_BYTES`], the
/// empty path, any path with a `.` or `..` segment, any path with a segment in the reserved `@`-namespace (the internal `@shared/<def>`
/// storage keys), and any path with an empty segment. This is the confinement
/// boundary for the data plane and `object.get-at`: a client/verb must never name
/// an internal storage key directly and thereby bypass the declaring property's ACL
/// (review C1/C2). MOD-S10: the `@` check is per-SEGMENT (not just leading), so a
/// path like `foo/@bar` is rejected too; a path containing U+0000 is refused (#863) — matching the draft's "a segment beginning
/// with `@`" rule and removing any reserved-namespace ambiguity below the root.
pub fn is_addressable_object_path(path: &str) -> bool {
    path.len() <= MAX_OBJECT_PATH_BYTES && has_addressable_shape(path)
}

/// A route or object path as it was given, without the one leading '/' a sender may write (the draft's "A
/// leading / in a name"). Applied where a name enters the host, before any check, comparison or store; a
/// second '/' stays and the path rules refuse it. Internal callers pass names that never carry one.
pub fn without_leading_slash(name: &str) -> &str {
    name.strip_prefix('/').unwrap_or(name)
}

/// [`without_leading_slash`] for an owned name.
pub(crate) fn strip_leading_slash(mut name: String) -> String {
    if name.starts_with('/') {
        name.remove(0);
    }
    name
}

/// [`is_addressable_object_path`] without the length cap: a listing prefix longer than any
/// path simply matches nothing, so it is judged on shape alone.
pub(crate) fn has_addressable_shape(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.split('/').any(|seg| seg.is_empty() || seg.starts_with('@') || seg == "." || seg == "..")
}

/// ADR-0048: the host-reserved event namespace. Guests can never publish here
/// (`is_addressable_object_path` rejects `@` segments, so `event.publish` and
/// the data plane both refuse these paths); worlds may SUBSCRIBE — verb
/// subscriptions and the SSE endpoint carve the namespace in, consume-only.
/// The host itself publishes lifecycle announcements here (`@host/checkpoint`).
pub fn is_host_topic(topic: &str) -> bool {
    topic.starts_with("@host/") && topic.len() > "@host/".len()
}

/// A verb's invocation taxonomy (draft §HTTP Method Semantics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerbKind {
    /// No observable side effects — invoked with `GET`, cacheable.
    Function,
    /// Possible side effects — invoked with `POST`.
    Action,
}

impl VerbKind {
    /// The HTTP method a verb of this kind is invoked with.
    pub fn method(self) -> &'static str {
        match self {
            VerbKind::Function => "GET",
            VerbKind::Action => "POST",
        }
    }

    /// The lower-case token used on the wire and in persisted records.
    pub const fn as_str(self) -> &'static str {
        match self {
            VerbKind::Function => "function",
            VerbKind::Action => "action",
        }
    }

    /// The one reading of a kind token, for the upload, the seed and a stored record; anything else is no kind.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "function" => Some(VerbKind::Function),
            "action" => Some(VerbKind::Action),
            _ => None,
        }
    }
}

/// Why a stored kind is refused. It holds no stored text (ADR-0100 D10).
pub(crate) const UNKNOWN_KIND: &str = "a verb record's kind is neither 'function' nor 'action'";

impl serde::Serialize for VerbKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for VerbKind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let token = String::deserialize(d)?;
        VerbKind::parse(&token).ok_or_else(|| serde::de::Error::custom(UNKNOWN_KIND))
    }
}

/// The kind a reserved representation-accessor name REQUIRES (ADR-0012, draft
/// §Active Properties / ADR-0031): the read accessors `get`/`list` are functions
/// (GET-safe, cacheable); the mutating accessors `create`/`update`/`set`/`delete`
/// are actions. `None` for any other (application) verb name, which is
/// unconstrained. Used both to validate a deploy and to dispatch a bare CRUD
/// request to the matching accessor.
pub fn accessor_required_kind(verb: &str) -> Option<VerbKind> {
    match verb {
        "get" | "list" => Some(VerbKind::Function),
        "create" | "update" | "set" | "delete" => Some(VerbKind::Action),
        _ => None,
    }
}

/// The reserved lifecycle-hook verb names (ADR-0035): the host invokes one after a
/// data-plane mutation of the bound object. All are side-effecting → actions.
pub const HOOK_ON_CREATE: &str = "onCreate";
pub const HOOK_ON_CHANGE: &str = "onChange";
pub const HOOK_ON_DELETE: &str = "onDelete";

/// Is `verb` a reserved lifecycle-hook name (ADR-0035)? A hook must be deployed as
/// an action (enforced at deploy); the data plane invokes it on the matching
/// `onCreate`/`onChange`/`onDelete` event.
pub fn is_lifecycle_hook(verb: &str) -> bool {
    matches!(verb, HOOK_ON_CREATE | HOOK_ON_CHANGE | HOOK_ON_DELETE)
}

/// Is `verb` a lifecycle-hook NAME (#1092; draft §Addressing)? Every `on` + ASCII uppercase
/// letter + anything name: legal as an action, refused as a function, tagged `lifecycle-hook`
/// in discovery. Deliberately broader than [`is_lifecycle_hook`], which stays the three CRUD
/// hooks the host fires (and the only ones that gain firing, owner elevation and the root gate).
pub fn is_hook_name(verb: &str) -> bool {
    verb.strip_prefix("on").and_then(|r| r.chars().next()).is_some_and(|c| c.is_ascii_uppercase())
}

/// Whether a refusal invites the caller to send the request again. A 503 carries `Retry-After` only when the
/// repeat is safe and can succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    Invited,
    Withheld,
}

impl Retry {
    /// `InvalidData` is the store's verdict on what it holds (a damaged manifest), which only a restore clears.
    pub(crate) fn of(e: &std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::InvalidData {
            Retry::Withheld
        } else {
            Retry::Invited
        }
    }
}

/// Why a deploy was rejected. Mapped to HTTP by the management plane.
#[derive(Debug)]
pub enum DeployError {
    /// The bytes are not a valid WebAssembly component.
    InvalidComponent(String),
    /// The component imports an interface outside the allow-list.
    DisallowedImport(String),
    /// The durable store could not persist the module or record.
    Io(String, Retry),
    /// A property declaration conflicts with another verb's on the same object
    /// (ADR-0023 / review M-sec1) → 409.
    Conflict(String),
    /// A check the write depends on could not be completed (a store read failed) → 503, nothing written.
    Unavailable(String, Retry),
    /// The supplied source language has no registered runtime on this host
    /// (ADR-0010 / ADR-0024) → 415.
    UnsupportedLanguage(String),
    /// The uploaded source failed the compile-only validation at deploy (e.g. a
    /// JavaScript syntax error; ADR-0024) → 422. Carries the engine's message.
    InvalidSource(String),
    /// Compile-only validation hit the operator's `RESTACT_SOURCE_VALIDATE_WALL_MS`
    /// window. Not a verdict on the source → 503 `unavailable` + `Retry-After`,
    /// nothing stored (restact#491, ADR-0123).
    ValidationTimeout,
    /// The runner failed in a way that does not describe the source (restact#1150): a server fault, 500 `internal`.
    Internal(String),
    /// A reserved representation-accessor name (`get`/`list`/`create`/`update`/
    /// `set`/`delete`, ADR-0012/ADR-0031) was deployed with the wrong kind — a read
    /// accessor must be a function, a mutating one an action → 400.
    InvalidAccessor(String),
    /// A record whose HTTP shape breaks an invariant (ADR-0161 D9, D22) → 400.
    InvalidInput(InputRefusal),
    /// A `function` declared a call edge to a (currently-deployed) action, which
    /// the function-purity rule forbids — "a function MUST NOT invoke an action"
    /// (C2, draft §HTTP Method Semantics) → 400.
    InvalidCallGraph(String),
    /// D4 (ADR-0095): a `function`'s declared imports include the EFFECTIVE
    /// `rest-act:plugin/llm` typed-connector capability — `llm.complete` spends
    /// money, is non-deterministic, and leaves the prompt with a counterparty,
    /// so no connector `purity` member can make it safe for a `function` (a
    /// `GET`, cacheable, side-effect-free by the draft's §HTTP Method
    /// Semantics). Carries the reserved code `forbidden-side-effect` (D8) → 400.
    FunctionEffectfulImport(String),
    /// The host is busy compiling, or the verb changed between a write's planning and its commit → 503 with
    /// `Retry-After`; nothing was written (ADR-0164 D4, D6).
    Busy(String),
    /// The caller already has the most compiles it may have waiting → 429 `quota` with `Retry-After`.
    QueueFull(String),
    /// The compile outlived the request's deadline → 504 `timeout`.
    CompileTimeout(String),
}

/// Which query parameter of an upload a refusal comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamCause {
    /// This one, carried or not: the request has to state it.
    Always(&'static str),
    /// The first of these the request carries, in the order the detail names them. With none carried, the value at
    /// fault is one kept from the stored verb, so the refusal names no parameter.
    Sent(&'static [&'static str]),
}

impl ParamCause {
    /// No one parameter is at fault.
    pub(crate) const NONE: ParamCause = ParamCause::Sent(&[]);

    /// The parameter to name, where `sent` says whether the request carries one.
    pub(crate) fn name(self, sent: impl Fn(&str) -> bool) -> Option<&'static str> {
        match self {
            ParamCause::Always(name) => Some(name),
            ParamCause::Sent(names) => names.iter().copied().find(|n| sent(n)),
        }
    }
}

/// A refused input: the problem `detail` and the parameter at fault. It reads as its detail.
#[derive(Debug)]
pub struct InputRefusal {
    pub detail: String,
    pub cause: ParamCause,
}

impl InputRefusal {
    pub(crate) fn new(cause: ParamCause, detail: impl Into<String>) -> Self {
        InputRefusal { detail: detail.into(), cause }
    }
}

impl std::ops::Deref for InputRefusal {
    type Target = str;

    fn deref(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for InputRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

/// Why a trusted runner could not be registered: the deploy error, plus the compile limit that ended its compile
/// when one did, so the boot line can name it. Only a runner registration returns it; a deploy answers with the
/// plain [`DeployError`].
#[derive(Debug)]
pub struct RunnerRegisterError {
    pub limit: Option<CompileLimit>,
    pub error: DeployError,
}

impl From<DeployError> for RunnerRegisterError {
    fn from(error: DeployError) -> Self {
        RunnerRegisterError { limit: None, error }
    }
}

impl std::fmt::Display for RunnerRegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// The lead the management plane puts before an `invalid-component` detail.
pub const INVALID_COMPONENT_LEAD: &str = "not a valid WebAssembly component: ";

/// Cap, in characters, on the whole `invalid-component` problem `detail` (lead included).
pub const INVALID_COMPONENT_DETAIL_CAP: usize = 512;

/// Text an upload controls, made safe to quote in a problem detail or a log line: the characters
/// a reader would not see (`invisible.rs`) are dropped, control
/// characters and the line and paragraph separators become a space, runs of spaces collapse,
/// and the result is cut on a character boundary with an ellipsis to at most `budget` chars.
pub(crate) fn clean_untrusted_text(raw: &str, budget: usize) -> String {
    let mut text = String::new();
    for (c, unseen) in crate::invisible::with_unseen(raw) {
        if unseen {
            continue;
        }
        let c = if c.is_control() || c == '\u{2028}' || c == '\u{2029}' { ' ' } else { c };
        if c == ' ' && text.ends_with(' ') {
            continue;
        }
        text.push(c);
    }
    if text.chars().count() > budget {
        let mut cut: String = text.chars().take(budget.saturating_sub(1)).collect();
        cut.push('\u{2026}');
        cut
    } else {
        text
    }
}

const FORBIDDEN_INTERFACE_LEAD: &str = "module imports forbidden interface '";
const DISALLOWED_IMPORT_LEAD: &str = "disallowed import: ";

/// The management detail for a refused import, held to [`INVALID_COMPONENT_DETAIL_CAP`] whole,
/// lead and closing quote included, as `invalid_component` holds its own.
pub(crate) fn forbidden_interface_detail(name: &str) -> String {
    let budget = INVALID_COMPONENT_DETAIL_CAP.saturating_sub(FORBIDDEN_INTERFACE_LEAD.chars().count() + 1);
    format!("{FORBIDDEN_INTERFACE_LEAD}{}'", clean_untrusted_text(name, budget))
}

impl DeployError {
    /// The error for a refused store call.
    pub(crate) fn store(e: &std::io::Error) -> Self {
        DeployError::Io(e.to_string(), Retry::of(e))
    }

    /// The upload parameter this refusal comes from, for a deploy's answer.
    pub(crate) fn param_cause(&self) -> ParamCause {
        match self {
            DeployError::InvalidAccessor(_) => ParamCause::Sent(&["verb"]),
            DeployError::InvalidCallGraph(_) => ParamCause::Sent(&["calls"]),
            DeployError::UnsupportedLanguage(_) => ParamCause::Sent(&["lang"]),
            DeployError::InvalidInput(r) => r.cause,
            _ => ParamCause::NONE,
        }
    }

    /// An `InvalidComponent` built from a wasmtime parse or validation error, so the refusal
    /// names the rejected feature (`exceptions proposal not enabled`). The text is the error
    /// chain. It can quote the upload (an export or import name, the first bytes of a non-wasm
    /// file) and the engine's own limits (a memory ceiling), but never a host path: the
    /// compiled-component cache reports its own faults separately. The chain is cleaned by
    /// [`clean_untrusted_text`] so the whole problem detail (the management lead plus `context`)
    /// stays within [`INVALID_COMPONENT_DETAIL_CAP`]. Callers: `compile_code` (a
    /// `Component::from_binary` error) and the verb-world check at deploy.
    pub(crate) fn invalid_component(context: &str, e: &dyn std::fmt::Display) -> Self {
        // `{:#}` renders the whole chain on both anyhow and wasmtime errors.
        let budget = INVALID_COMPONENT_DETAIL_CAP
            .saturating_sub(INVALID_COMPONENT_LEAD.chars().count() + context.chars().count());
        let body = clean_untrusted_text(&format!("{e:#}"), budget);
        DeployError::InvalidComponent(format!("{context}{body}"))
    }
}

impl std::fmt::Display for DeployError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeployError::InvalidComponent(m) => write!(f, "invalid component: {m}"),
            DeployError::DisallowedImport(i) => {
                let budget = INVALID_COMPONENT_DETAIL_CAP.saturating_sub(DISALLOWED_IMPORT_LEAD.chars().count());
                write!(f, "{DISALLOWED_IMPORT_LEAD}{}", clean_untrusted_text(i, budget))
            }
            DeployError::Io(m, _) => write!(f, "store error: {m}"),
            DeployError::Conflict(m) => write!(f, "conflict: {m}"),
            DeployError::Unavailable(m, _) => write!(f, "unavailable: {m}"),
            DeployError::UnsupportedLanguage(l) => write!(f, "unsupported source language: {l}"),
            DeployError::InvalidSource(m) => write!(f, "invalid source: {m}"),
            DeployError::ValidationTimeout => write!(f, "source validation timed out"),
            DeployError::Internal(m) => write!(f, "internal: {m}"),
            DeployError::InvalidAccessor(m) => write!(f, "invalid accessor: {m}"),
            DeployError::InvalidInput(m) => write!(f, "invalid input: {m}"),
            DeployError::InvalidCallGraph(m) => write!(f, "invalid call graph: {m}"),
            DeployError::FunctionEffectfulImport(m) => write!(f, "forbidden side effect: {m}"),
            DeployError::Busy(m) => write!(f, "busy: {m}"),
            DeployError::QueueFull(m) => write!(f, "too many compiles waiting: {m}"),
            DeployError::CompileTimeout(m) => write!(f, "compile timed out: {m}"),
        }
    }
}

impl std::error::Error for DeployError {}

/// Result of a successful deploy.
pub struct DeployInfo {
    pub sha256: String,
    pub imports: Vec<String>,
    /// A source-language verb's effective grants from THIS deploy (its `imports`
    /// are the shared runner's superset); `None` for a wasm component.
    pub script_grants: Option<ScriptGrants>,
}

/// The gated interfaces a source-language verb effectively holds.
#[derive(Debug, Clone, Copy)]
pub struct ScriptGrants {
    pub compose: bool,
    pub object: bool,
    pub event: bool,
    pub llm: bool,
}

impl ScriptGrants {
    /// Whether the gated interface `gate` (`compose`, `object`, `event`, `llm`) is held;
    /// any other name is ungated.
    pub fn holds(&self, gate: &str) -> bool {
        match gate {
            "compose" => self.compose,
            "object" => self.object,
            "event" => self.event,
            "llm" => self.llm,
            _ => true,
        }
    }
}

/// How a deploy decides the kinds of a verb's declared call edges (ADR-0043).
pub(crate) enum EdgeKinds {
    /// A write that carries code or declarations: resolve each edge now.
    Record,
    /// A write that restates the stored verb (a policy write): carry the stored action edges and the owners
    /// each exact edge reached forward (ADR-0197). The third part is the `invokerVia` list the write sets
    /// (ADR-0084 rule 7); `None` keeps the stored one, as every other write does.
    Keep(std::collections::HashSet<String>, std::collections::BTreeMap<String, String>, Option<Vec<String>>),
}

/// Inputs to [`deploy`](crate::wasm_exec::WasmtimeExecutor::deploy), bundled into
/// one struct so the `Executor` seam stays stable as new deploy-time knobs are
/// added (capability grants, output media type, …) — a positional-arg signature
/// would otherwise grow without bound across the trait, both backends, and every
/// call site.
#[derive(Clone)]
pub struct DeployOptions {
    pub kind: VerbKind,
    pub limits: Limits,
    pub allowed_calls: HashSet<String>,
    /// Source language the code was authored in (MIME; ADR-0010).
    pub source_media_type: String,
    pub policy: Policy,
    /// Grant the (gated) compose capability if the component declares it (a
    /// grant can only WITHHOLD a declared capability, never add one).
    pub grant_compose: bool,
    /// Grant the (gated) object-data capability if the component declares it
    /// (ADR-0023). Same rule: a grant only ever withholds, never adds.
    pub grant_data: bool,
    /// Grant the (gated) event-publish capability if the component declares it
    /// (ADR-0039). Same rule: a grant only ever withholds, never adds.
    pub grant_event: bool,
    /// Grant the (gated) `llm` typed-connector capability if the component
    /// declares it (ADR-0095). Same rule: a grant only ever withholds a
    /// declared capability, never adds one — and D4's deploy-time purity check
    /// runs BEFORE this ever matters for a `function` (a `function` that
    /// declares `llm` is refused regardless of this flag).
    pub grant_llm: bool,
    /// The output media type the author declared (e.g. `text/html`); `None` when none was, so the
    /// default follows the code's language (ADR-0198).
    pub produces: Option<String>,
    /// Deployer-authored description (ADR-0102): prose for people and models,
    /// documentation only — no effect on invocation, authorization, or any
    /// other property. Reflected verbatim (never redacted) in discovery,
    /// `:meta`, `/openapi.json` and the facet's `list_verbs`. Bounded (1024
    /// bytes after decoding) and validated at the management plane
    /// (`upload_module`), so this is always either absent or already valid by
    /// the time it reaches `deploy`/`deploy_source`.
    pub description: Option<String>,
    /// Feature tokens the verb needs, declared at deploy (`?requires=`); already validated
    /// against the advertised features at the management plane.
    pub requires: Vec<String>,
    /// Declared input/output JSON Schemas (ADR-0137): documentation only, already
    /// validated at the management plane.
    pub schemas: crate::registry::VerbSchemas,
    /// Runs-as-owner (ADR-0044): deploy the verb to execute with its OWNER's
    /// authority (setuid-style opt-in via `?runs_as=owner`). Default false.
    pub runs_as_owner: bool,
    /// The invoker grant (ADR-0084): deploy the verb able to read
    /// `identity.invoker()` — the frame originator of an authority-switched
    /// invocation — opted in via `?invoker=1`. Deny-by-default; absent/false
    /// means `invoker()` is refused in every frame this verb runs in.
    /// Descriptor-visible (`invoker: true`) so a caller can inspect the grant
    /// before invoking. Default false.
    pub invoker_grant: bool,
    /// ADR-0111 D4: the `paused` value to write. Every caller states it: `false`
    /// (clear) for an owner code act, the prior value (carry) for a policy rewrite.
    pub paused: bool,
    /// The authenticated subject performing THIS `deploy`/`deploy_source` call
    /// (ADR-0089 D1/D2) — `None` for an anonymous or bootstrap-time deploy.
    /// Recorded as `DeploymentRecord::deployed_by` only if the effective hash
    /// triple actually changes; otherwise ignored (the prior record's value is
    /// carried forward — see `DeploymentRecord::apply_history`), so a caller
    /// that is merely rewriting policy/props may pass its own identity here
    /// without it corrupting the CODE's attribution.
    pub deployed_by: Option<String>,
    /// The HTTP-verb declaration (ADR-0161 D4); `None` for a verb that is not one.
    pub http: Option<crate::http_verb::HttpDecl>,
    /// ADR-0109 D6 c: the delegation this write was made under, and the
    /// rollback target's provenance. Default (no delegation, not a rollback)
    /// for every write except a delegated one and a rollback.
    pub stamp: crate::store::StampCtx,
}

/// The draft §Addressing verb name, `lalpha *( ALPHA / DIGIT )`.
pub(crate) fn is_verb_name(verb: &str) -> bool {
    let mut chars = verb.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_alphanumeric())
}

/// Split a route id into `(object_path, verb)` on the LAST colon. `demo:run` →
/// `("demo", "run")`; `docs/1:wordCount` → `("docs/1", "wordCount")`;
/// `:bulkImport` → `("", "bulkImport")` (unbound, service root).
// MIRRORED by `cli/src/mcp/forge.rs::canonical_route` (a copy: the bridge does not depend on this crate); change both together.
pub fn split_route(route: &str) -> (&str, &str) {
    match route.rsplit_once(':') {
        Some((path, verb)) => (path, verb),
        None => ("", route),
    }
}

/// Is `target` admitted by the declared call list (ADR-0043)? An exact route
/// hit, or — for a declared `*:<verbName>` pattern — ANY route whose verb-name
/// part is `<verbName>` (whole-object-path wildcard, fixed verb name; the only
/// pattern form). Deny-by-default is preserved: a wildcard is itself an explicit
/// deploy-time declaration.
pub fn call_allowed(allowed: &std::collections::HashSet<String>, target: &str) -> bool {
    // `a/:x` names the route `a:x`; the declared entries are canonical from deploy.
    let target = crate::registry::join_verb_alias(target);
    let target = target.as_ref();
    if allowed.contains(target) {
        return true;
    }
    let (_path, verb) = split_route(target);
    !verb.is_empty() && allowed.contains(&format!("*:{verb}"))
}

/// The advertised consistency level (ADR-0013): `conditional` (the default) or
/// `atomic-invocation` when `RESTACT_CONSISTENCY` selects it (ADR-0046). Read by
/// the engine (commit strategy) and by discovery (the advertised value) from the
/// same source, so the advert can't drift from the behavior. An unrecognized
/// value falls back to the default (never claim a level the host doesn't provide).
pub fn consistency_from_env() -> &'static str {
    match std::env::var("RESTACT_CONSISTENCY").as_deref().map(str::trim) {
        Ok("atomic-invocation") => "atomic-invocation",
        _ => "conditional",
    }
}

/// Is prefix-inherited object policy enabled (ADR-0062, `RESTACT_POLICY_INHERITANCE
/// =1/true`)? Read from ONE source by both the engine (the policy resolver's
/// `ExecCtx::policy_inheritance`) and discovery (the `object-policy-inheritance`
/// feature token) so the advert can't drift from the behavior. Off by default →
/// the resolver never walks ancestors and discovery omits the token, so an
/// unconfigured host is byte-identical to pre-ADR-0062.
pub fn policy_inheritance_from_env() -> bool {
    matches!(std::env::var("RESTACT_POLICY_INHERITANCE").ok().as_deref().map(str::trim), Some("1") | Some("true"))
}

/// Is the governed-creation gate enabled (ADR-0085, `RESTACT_GOVERNED_CREATION
/// =1/true`)? Read from ONE source by both the engine (`ExecCtx::governed_creation`,
/// consulted inside `check_creation_gate`) and discovery (the `governed-creation`
/// feature token) so the advert can't drift from the behavior. Off by default →
/// `check_creation_gate`'s ungoverned branch stays today's unconditional
/// first-writer-owns, so an unconfigured host is byte-identical to before this
/// ADR. The variable is on the worker allowlist, so parent and worker resolve
/// identically — no separate mirroring is needed.
pub fn governed_creation_from_env() -> bool {
    matches!(std::env::var("RESTACT_GOVERNED_CREATION").ok().as_deref().map(str::trim), Some("1") | Some("true"))
}

/// Is `token` a syntactically valid `*:<verbName>` compose pattern (ADR-0043)?
/// The verb name follows the same camelCase grammar as a deployable verb name.
pub fn is_valid_call_pattern(token: &str) -> bool {
    match token.strip_prefix("*:") {
        None => false,
        Some(name) => {
            let mut chars = name.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_alphanumeric())
        }
    }
}

/// Interface-id prefixes a verb may import: our own interfaces, plus the WASI
/// interfaces Rust std pulls in (linked; filesystem populated empty -> no
/// authority, but clocks and random are the host's real ones, see restact#306).
/// Authority-granting interfaces (`wasi:sockets`, `wasi:http`, ...) are absent,
/// so a module importing them is rejected at upload.
pub const ALLOWED_IMPORT_PREFIXES: &[&str] =
    &["rest-act:plugin/", "wasi:cli/", "wasi:io/", "wasi:clocks/", "wasi:filesystem/", "wasi:random/"];

/// The interfaces the host defines under `rest-act:plugin/`, one per interface in the WIT
/// package. The linker accepts an import whose instance type is empty even when the host defines
/// nothing under that name, so an unknown interface under the allowed prefix is refused by name.
pub const HOST_INTERFACES: &[&str] =
    &["types", "host", "compose", "object", "event", "identity", "llm", "request", "response"];

/// Reject a module that imports any interface outside the allow-list. Returns
/// the offending interface id on rejection.
pub fn check_imports(names: &[String]) -> std::result::Result<(), String> {
    for name in names {
        let iface = name.split('@').next().unwrap_or(name); // strip @version
        if !ALLOWED_IMPORT_PREFIXES.iter().any(|p| iface.starts_with(p)) {
            return Err(name.clone());
        }
    }
    Ok(())
}

/// Resource limits for a single invocation (executor-native units).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// CPU budget in Wasmtime fuel units.
    pub fuel: u64,
    /// Max linear memory in bytes.
    pub memory_bytes: usize,
    /// Wall-clock budget in milliseconds (enforced via epoch interruption).
    pub wall_clock_ms: u64,
}

/// What one limited call may use (`compose.invoke-limited`, ADR-0231): at least one member, none zero.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallLimits {
    /// Fuel of the called verb and everything it calls.
    pub fuel: Option<u64>,
    /// Milliseconds from the moment the called verb starts to run.
    pub wall_ms: Option<u32>,
}

/// Which of a call's own limits ended it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallLimit {
    Fuel,
    Time,
}

/// The code of a call that met one of its own limits. Only the verb that set the limits reads it.
pub(crate) const CALL_LIMIT_CODE: &str = "call-limit";

/// A verb's default fuel budget; the webhook account's fuel default is a count of these.
pub const DEFAULT_VERB_FUEL: u64 = 200_000_000;

/// Fuel one core can burn per MICROsecond (the docs say per nanosecond: 120 per ns), above any measured rate.
/// After a trap the store's reading is stale, so a trapped frame's quota forfeit is capped at this times its own
/// run time (ADR-0022 item 12). Too low reopens a quota evasion; too high lets a wall stop overcharge more.
pub(crate) const FUEL_PER_US_CEILING: u64 = 120_000;

/// The most fuel a frame can burn in `ran` of wall time.
pub(crate) fn fuel_burnable_in(ran: std::time::Duration) -> u64 {
    let fuel = ran.as_nanos().saturating_mul(u128::from(FUEL_PER_US_CEILING)) / 1_000;
    u64::try_from(fuel).unwrap_or(u64::MAX)
}

impl Default for Limits {
    fn default() -> Self {
        Limits { fuel: DEFAULT_VERB_FUEL, memory_bytes: 32 * 1024 * 1024, wall_clock_ms: 2_000 }
    }
}

/// Default server-side ceilings for uploader-requested per-verb limits (M1). A
/// malicious upload may name any `fuel`/`mem_mb`/`wall_ms`; the management plane
/// clamps each to these (env-overridable) ceilings so a verb can't self-grant
/// unbounded resources — the per-verb confinement central to the threat model.
/// Generous for legitimate heavy verbs; the outer request timeout backstops wall.
/// The fuel ceiling is deliberately high (the per-frame WALL deadline, capped at
/// `DEFAULT_MAX_VERB_WALL_MS`, is the real CPU-time bound — fuel mainly guards the
/// metering-game/overflow surface), so an epoch-dominant verb that requests lots of
/// fuel to let the wall deadline fire first still works. A wall stop is charged on the quota up to
/// `FUEL_PER_US_CEILING` per microsecond of wall, so a request past what the wall can burn buys nothing.
pub const DEFAULT_MAX_VERB_FUEL: u64 = 100_000_000_000; // 500× the default 200M
/// The webhook account's default per-window caps (ADR-0161 D20), for each of calls and fuel the operator leaves
/// unset: 65536 calls, and 65536 default verbs' worth of fuel, over a day.
pub const DEFAULT_WEBHOOK_ACCOUNT_CALLS: u64 = 65_536;
pub const DEFAULT_WEBHOOK_ACCOUNT_FUEL: u64 = DEFAULT_WEBHOOK_ACCOUNT_CALLS * DEFAULT_VERB_FUEL;
pub const DEFAULT_WEBHOOK_ACCOUNT_WINDOW_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_MAX_VERB_MEMORY_BYTES: usize = 512 * 1024 * 1024; // 16× the default 32 MiB
pub const DEFAULT_MAX_VERB_WALL_MS: u64 = 30_000; // under the 60s request timeout
/// The default of `RESTACT_MAX_WASM_INFLIGHT`, which also sizes the instance pool.
pub const DEFAULT_MAX_WASM_INFLIGHT: u64 = 256;
/// The default of `RESTACT_REQUEST_TIMEOUT_MS`.
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 60_000;

/// The effective per-verb memory ceiling in bytes: `RESTACT_MAX_VERB_MEMORY_MB`
/// if set (saturating), else [`DEFAULT_MAX_VERB_MEMORY_BYTES`]. The ONE source
/// both consumers read, so they cannot drift: the management plane clamps an
/// uploader-requested `?mem_mb=` to it, and the engine sizes the pooling
/// allocator's per-slot memory reservation from it — a granted budget the pool
/// cannot back would let the guest's allocation trap INSIDE its grant.
pub fn max_verb_memory_bytes() -> usize {
    std::env::var("RESTACT_MAX_VERB_MEMORY_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|m| m.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_MAX_VERB_MEMORY_BYTES)
}

impl Limits {
    /// Clamp each field down to `ceiling`: an uploader-requested limit may
    /// never exceed the server's per-verb ceiling, so a malicious upload can't
    /// self-grant unbounded fuel/memory/wall.
    pub fn clamped_to(self, ceiling: &Limits) -> Limits {
        Limits {
            fuel: self.fuel.min(ceiling.fuel),
            memory_bytes: self.memory_bytes.min(ceiling.memory_bytes),
            wall_clock_ms: self.wall_clock_ms.min(ceiling.wall_clock_ms),
        }
    }
}

/// The detail of the 503 a fenced verb answers when its code blob read failed.
pub(crate) const STORE_FAULT_DETAIL: &str = "the verb's stored code could not be read; retry";
/// The detail of the 503 a fenced verb answers when its code blob is missing.
pub(crate) const BLOB_MISSING_DETAIL: &str =
    "the verb's stored code is missing or damaged; an operator must restore it, or its owner must redeploy it";

/// The detail of the 503 for a `Decision::Unknown`. It names no path and no matcher.
pub(crate) const UNDECIDED_DETAIL: &str = "a store read needed to decide this request failed; retry";

/// The retryable refusal a `Decision::Unknown` answers (ADR-0108 D7).
pub(crate) fn undecided_error() -> InvokeError {
    InvokeError::Busy { detail: UNDECIDED_DETAIL.to_string(), retry_after_secs: 1 }
}

/// The detail of the 503 every request gets while the deployments cannot be listed: no one verb is at fault.
pub(crate) const LIST_FAULT_DETAIL: &str = "the list of deployed verbs could not be read; retry";

/// The refusal over an unreadable deployment list (ADR-0016).
pub(crate) fn list_fault_error() -> InvokeError {
    InvokeError::Busy { detail: LIST_FAULT_DETAIL.to_string(), retry_after_secs: 1 }
}

/// The detail of the 503 for a governing policy that cannot be read.
pub(crate) const POLICY_UNRESOLVED_DETAIL: &str = "the governing policy could not be resolved";

/// The detail of the 503 a reset causes.
pub(crate) const RESET_DETAIL: &str = "the host is being reset; retry";

/// The detail of the 503 a look-up answers when the verbs changed around it and no reset is running.
pub(crate) const CHANGED_DETAIL: &str = "the deployed verbs changed while this request was answered; retry";

impl From<crate::registry::Unready> for InvokeError {
    fn from(why: crate::registry::Unready) -> Self {
        match why {
            crate::registry::Unready::Rebuilding => {
                InvokeError::Busy { detail: RESET_DETAIL.to_string(), retry_after_secs: 1 }
            }
            crate::registry::Unready::ListUnread => list_fault_error(),
        }
    }
}

/// The refusal a fenced verb answers: a failed read is retryable, a missing blob needs an operator.
pub(crate) fn code_fault_error(fault: crate::registry::CodeFault) -> InvokeError {
    match fault {
        crate::registry::CodeFault::ReadError => {
            InvokeError::Busy { detail: STORE_FAULT_DETAIL.to_string(), retry_after_secs: 1 }
        }
        crate::registry::CodeFault::Missing => InvokeError::Unavailable(BLOB_MISSING_DETAIL.to_string()),
    }
}

/// The limit a script frame stopped at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptLimit {
    Cpu,
    Memory,
}

impl ScriptLimit {
    /// Ask only of a script frame's code: a compiled or native frame's codes are the verb's own.
    pub(crate) fn of_code(code: &str) -> Option<Self> {
        match code {
            "cpu-budget" => Some(Self::Cpu),
            "memory-limit" => Some(Self::Memory),
            _ => None,
        }
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Cpu => "cpu-budget",
            Self::Memory => "memory-limit",
        }
    }
}

/// Why an invocation ended without a normal value.
#[derive(Debug)]
pub enum InvokeError {
    /// Wall-clock (epoch) deadline exceeded.
    Timeout,
    /// Linear-memory cap exceeded (the limiter denied growth).
    OutOfMemory,
    /// This invocation's fuel was exhausted.
    OutOfFuel,
    /// The shared request budget (across the composition tree) was exhausted.
    BudgetExhausted,
    /// A composition rule was violated (undeclared edge, cycle, depth/fan-out).
    Composition(String),
    /// An object or an unaddressable route was not found (never an absent verb: see
    /// [`Self::VerbNotDeployed`]).
    NotFound,
    /// The route resolves to no verb definition (ADR-0138), so no verb ran for it. Minted only by
    /// the host's own resolution; a verb that ran never passes it up (`invoke_core` answers it
    /// `not-found`).
    VerbNotDeployed,
    /// A request the host refuses as malformed with the data plane's own `400 invalid-input`. Minted by the host in the parent only.
    BadRequest(String),
    /// A query parameter the call may not carry (restactd#2206): `400 invalid-input` whose problem names
    /// `parameter` as its source. Minted by the host in the parent only; it never crosses the worker wire.
    BadParameter { parameter: String, detail: String },
    /// The guest returned a structured error.
    Guest { code: String, message: String },
    /// A script frame's `cpu-budget` or `memory-limit`, answered as the guest code it came as. Its runner refuses
    /// a script's forgery of either, and one it passes on means the call tree hit a limit too (ADR-0161 D9).
    ScriptLimit { limit: ScriptLimit, detail: String },
    /// The HTTP method does not match the resolved verb's kind (function/action).
    MethodMismatch(VerbKind),
    /// The (anonymous) caller lacks credentials for a protected verb → 401.
    Unauthorized,
    /// The authenticated caller lacks permission for the verb → 403.
    Forbidden(String),
    /// A declared data property's `acl` refused a write → 403 `forbidden`. Apart from [`Self::Forbidden`] so the
    /// frame that asked can end with it (restactd#2480).
    PropertyForbidden(String),
    /// A write to a `final` (write-once) data property that is already set → 409.
    PropertyFinal(String),
    /// A value over a declared property's `maxBytes` → 413 `object-too-large` (ADR-0238). Apart from
    /// [`Self::TooLarge`], the object's own cap: this one is a declared property's refusal.
    PropertyTooLarge(String),
    /// An `If-Match` (data plane) or `set-at-if` compare-and-swap (verb tier,
    /// ADR-0061) precondition did not match the object's current committed state →
    /// 412 `precondition-failed`. Evaluated INSIDE the object's write lock, so the
    /// check-and-write is one atomic step (feature `atomic-conditional`).
    PreconditionFailed(String),
    /// The caller's per-tenant quota is exhausted → 429. Carries which
    /// dimension tripped + the window rollover for the response (ADR-0057).
    Quota(crate::quota::QuotaHit),
    /// An object-data write exceeds a per-object size/key cap → 413 (ADR-0023).
    TooLarge(String),
    /// A `function` verb attempted a side effect — an object write
    /// (`object.set`/`set-at`), an event publish, or invoking an action through
    /// composition. Forbidden so `GET` stays safe and cacheable (draft §HTTP
    /// Method Semantics: "a function MUST NOT mutate observable state / invoke an
    /// action") → 403 `forbidden-side-effect` (C2).
    FunctionSideEffect(String),
    /// A pre-mapped failure from an isolated worker process (carries the HTTP
    /// status + restact_code + detail the worker already computed). `over_limit` is set only by
    /// the parent, when it refused a worker reply for its size; nothing a worker sends reaches it.
    Remote { status: u16, code: String, detail: String, over_limit: bool },
    /// The guest trapped, or instantiation failed.
    Trap(String),
    /// Something the call needs could not be reached or read (the store, the secrets backend): `503`. The text
    /// never carries a secret's value or a backend's own words.
    Unavailable(String),
    /// The host cannot serve the call right now (a compile it needs is waiting on load, or a property's declaration
    /// changed under it) → `503` with `Retry-After: retry_after_secs`.
    Busy { detail: String, retry_after_secs: u64 },
    /// An isolated worker found the verb's deployment changed between the parent's resolution and its
    /// own, so it ran nothing and committed nothing (ADR-0161 D13) → `503 unavailable` with
    /// `Retry-After: 1`. The one error a caller may treat as "the verb never ran".
    Superseded(String),
    /// The host's own stored data is damaged (a `$blob` reference whose bytes are missing, or fail
    /// content-address verification) → `500`. The message is a fixed sentence: the sha and the
    /// store error go to the log, never the caller (restact#999).
    Internal(String),
    /// An object delete would remove a verb that runs as its owner or has the invoker grant (ADR-0217) → `409
    /// object-binding`. `verbs` is the sorted, bounded list the problem body carries as `restact_blocking_verbs`;
    /// only the data plane's delete mints it, so it never crosses the worker wire.
    BlockedByVerbs { detail: String, verbs: Vec<String> },
    /// A HOST-side rule refused the operation (a write, or since ADR-0071 A5 a read: an unissued
    /// query cursor), naming its own reserved
    /// `restact_code` (ADR-0094's creating-write rule is the first: an object
    /// born under the declared connector prefix without its own owner-only
    /// `$policy`). Distinct from [`Self::Guest`], which carries a code the GUEST
    /// chose; the status comes from the same reserved code→status table either
    /// way, so a host rule with its own registered code does not need a bespoke
    /// variant per rule.
    Refused { code: String, detail: String },
    /// A verb stopped with a trap, or a script raised an error it did not handle (ADR-0214).
    /// `Trap` is only the host's own fault.
    VerbFailed(Box<crate::failure::Failure>),
}

impl std::fmt::Display for InvokeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvokeError::Timeout => write!(f, "wall-clock deadline exceeded"),
            InvokeError::OutOfMemory => write!(f, "memory limit exceeded"),
            InvokeError::OutOfFuel => write!(f, "CPU budget exhausted"),
            InvokeError::BudgetExhausted => write!(f, "shared request compute budget exhausted"),
            InvokeError::Composition(m) => write!(f, "composition error: {m}"),
            InvokeError::NotFound => write!(f, "not found"),
            InvokeError::VerbNotDeployed => write!(f, "no verb deployed"),
            InvokeError::Guest { code, message } => write!(f, "{code}: {message}"),
            InvokeError::ScriptLimit { limit, detail } => write!(f, "{}: {detail}", limit.code()),
            InvokeError::MethodMismatch(k) => write!(f, "method does not match verb kind {k:?}"),
            InvokeError::Unauthorized => write!(f, "authentication required"),
            InvokeError::Forbidden(m) | InvokeError::PropertyForbidden(m) => write!(f, "forbidden: {m}"),
            InvokeError::PropertyFinal(m) => write!(f, "property-final: {m}"),
            InvokeError::PreconditionFailed(m) => write!(f, "precondition-failed: {m}"),
            InvokeError::Quota(hit) => write!(f, "{}", hit.detail()),
            InvokeError::TooLarge(m) | InvokeError::PropertyTooLarge(m) => write!(f, "object too large: {m}"),
            InvokeError::FunctionSideEffect(m) => write!(f, "function side effect forbidden: {m}"),
            InvokeError::Remote { status, code, detail, .. } => write!(f, "remote {status} {code}: {detail}"),
            InvokeError::BadRequest(m) => write!(f, "invalid-input: {m}"),
            InvokeError::BadParameter { detail, .. } => write!(f, "invalid-input: {detail}"),
            InvokeError::Trap(m) => write!(f, "trap: {m}"),
            InvokeError::Unavailable(m) | InvokeError::Superseded(m) => write!(f, "unavailable: {m}"),
            InvokeError::Busy { detail, .. } => write!(f, "unavailable: {detail}"),
            InvokeError::Internal(m) => write!(f, "internal: {m}"),
            InvokeError::BlockedByVerbs { detail, .. } => write!(f, "object-binding: {detail}"),
            InvokeError::Refused { code, detail } => write!(f, "{code}: {detail}"),
            InvokeError::VerbFailed(failure) => failure.fmt(f),
        }
    }
}

impl InvokeError {
    pub(crate) fn refused_property(refused: Refused, name: &str) -> Self {
        let detail = refused.detail(name);
        match refused {
            Refused::List => Self::PropertyForbidden(detail),
            Refused::Final => Self::PropertyFinal(detail),
            Refused::Size(_) => Self::PropertyTooLarge(detail),
        }
    }

    /// Whether a declared property's own rule refused the write.
    pub(crate) fn is_property_rule_refusal(&self) -> bool {
        matches!(self, Self::PropertyForbidden(_) | Self::PropertyFinal(_) | Self::PropertyTooLarge(_))
    }

    /// Refused after the property's write lists admitted the caller: the member list is still asked before it, and
    /// a compare-and-swap of a value the caller may not read answers `precondition-failed` instead (ADR-0061).
    pub(crate) fn passed_property_lists(&self) -> bool {
        matches!(self, Self::PropertyFinal(_) | Self::PropertyTooLarge(_))
    }

    /// The text for the operator's log, which alone may hold what the runtime said.
    pub(crate) fn log_line(&self) -> String {
        match self {
            InvokeError::VerbFailed(failure) => format!("{}: {}", failure.code(), failure.log_text()),
            other => other.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// restact#1067 review I1: the detail drops every character that can reorder, hide or split
    /// text in a log or a client, and keeps ordinary text including non-ASCII letters.
    #[test]
    fn invalid_component_detail_drops_format_and_control_characters() {
        let mut hostile = String::new();
        let ranges: [(u32, u32); 9] = [
            (0x202A, 0x202E),
            (0x2066, 0x2069),
            (0x200B, 0x200F),
            (0x2060, 0x2060),
            (0xFEFF, 0xFEFF),
            (0xE0000, 0xE007F),
            (0x2028, 0x2029),
            (0x00, 0x1F),
            (0x7F, 0x9F),
        ];
        for (lo, hi) in ranges {
            for cp in lo..=hi {
                hostile.push('x');
                hostile.push(char::from_u32(cp).unwrap());
            }
        }
        let e = format!("import name `caf\u{e9} \u{65e5}\u{672c}{hostile}end`");
        let DeployError::InvalidComponent(m) = DeployError::invalid_component("lead: ", &e) else {
            panic!("not InvalidComponent")
        };
        for c in m.chars() {
            let cp = c as u32;
            let bad = c.is_control()
                || matches!(cp, 0x202A..=0x202E | 0x2066..=0x2069 | 0x200B..=0x200F | 0x2060 | 0xFEFF | 0xE0000..=0xE007F | 0x2028 | 0x2029);
            assert!(!bad, "U+{cp:04X} survived: {m:?}");
        }
        assert!(m.contains("caf\u{e9} \u{65e5}\u{672c}"), "ordinary text lost: {m:?}");
        assert!(m.starts_with("lead: ") && m.contains("end"), "{m:?}");
    }

    /// The text a render keeps of the character between two ordinary marker letters.
    fn kept_between_markers(rendered: &str) -> String {
        let (Some(a), Some(z)) = (rendered.find('Q'), rendered.rfind('Z')) else {
            return format!("<markers lost: {rendered:?}>");
        };
        rendered[a + 1..z].to_string()
    }

    /// A `DisallowedImport` name is cleaned by the same rule as `invalid_component`: for every
    /// scalar value, both keep or drop exactly the same text, so there is one character set.
    #[test]
    fn disallowed_import_display_cleans_the_same_characters_as_invalid_component() {
        let mut diverged = Vec::new();
        for cp in 0..=0x10FFFFu32 {
            let Some(c) = char::from_u32(cp) else { continue };
            let name = format!("Q{c}Z");
            let DeployError::InvalidComponent(want) = DeployError::invalid_component("", &name) else {
                panic!("not InvalidComponent")
            };
            let got = DeployError::DisallowedImport(name).to_string();
            if kept_between_markers(&got) != kept_between_markers(&want) {
                diverged.push(format!("U+{cp:04X}"));
                if diverged.len() >= 20 {
                    break;
                }
            }
        }
        assert!(diverged.is_empty(), "DisallowedImport renders these differently from invalid_component: {diverged:?}");
    }

    #[test]
    fn disallowed_import_display_drops_control_and_format_characters_but_keeps_the_name() {
        let hostile = "url=<\u{1b}[31m\u{202e}EVIL\n\u{2028}\u{2029}\u{200b}\u{e0041}>";
        let shown = DeployError::DisallowedImport(hostile.to_string()).to_string();
        for c in shown.chars() {
            let cp = c as u32;
            let bad = c.is_control()
                || crate::invisible::is_format_char(c)
                || matches!(cp, 0x2060..=0x206F | 0xE0000..=0xE007F | 0x2028 | 0x2029);
            assert!(!bad, "U+{cp:04X} survived: {shown:?}");
        }
        assert!(shown.contains("EVIL") && shown.contains("url="), "the name must stay readable: {shown:?}");
        assert!(shown.starts_with("disallowed import: "), "{shown:?}");
    }

    #[test]
    fn disallowed_import_display_drops_characters_drawn_as_nothing() {
        let name = "im\u{3164}po\u{34f}rt\u{2800}\u{fe0f}\u{2065} \u{2764}\u{fe0f}";
        assert_eq!(
            DeployError::DisallowedImport(name.to_string()).to_string(),
            "disallowed import: import \u{2764}\u{fe0f}"
        );
    }

    #[test]
    fn disallowed_import_display_is_capped_like_invalid_component() {
        let long = format!("Q{}Z", "x".repeat(5000));
        let shown = DeployError::DisallowedImport(long).to_string();
        assert!(
            shown.chars().count() <= INVALID_COMPONENT_DETAIL_CAP + 64,
            "an over-long name must be cut, got {} chars",
            shown.chars().count()
        );
        assert!(!shown.contains('Z'), "the tail of an over-long name is cut");
    }

    /// The whole management detail, lead and closing quote included, is held to the cap exactly;
    /// a name that just fits is quoted whole.
    #[test]
    fn forbidden_interface_detail_is_bounded_exactly() {
        let long = forbidden_interface_detail(&"x".repeat(1000));
        assert_eq!(long.chars().count(), INVALID_COMPONENT_DETAIL_CAP);
        assert!(long.ends_with("\u{2026}'"), "{long:?}");
        let room = INVALID_COMPONENT_DETAIL_CAP - FORBIDDEN_INTERFACE_LEAD.chars().count() - 1;
        let fits = forbidden_interface_detail(&"x".repeat(room));
        assert_eq!(fits.chars().count(), INVALID_COMPONENT_DETAIL_CAP);
        assert!(fits.ends_with("x'") && !fits.contains('\u{2026}'), "{fits:?}");
    }

    #[test]
    fn disallowed_import_display_is_bounded_exactly() {
        let shown = DeployError::DisallowedImport("x".repeat(1000)).to_string();
        let lead = "disallowed import: ".chars().count();
        assert_eq!(shown.chars().count(), INVALID_COMPONENT_DETAIL_CAP);
        assert!(shown.ends_with('\u{2026}'), "{shown:?}");
        let fits = DeployError::DisallowedImport("x".repeat(INVALID_COMPONENT_DETAIL_CAP - lead)).to_string();
        assert!(fits.ends_with('x') && !fits.contains('\u{2026}'), "{fits:?}");
    }

    /// restact#1067 review I2: a cut that lands inside a multi-byte character is still a valid
    /// string, ends with the ellipsis, and the whole detail respects the cap (counted in chars,
    /// as the helper counts them).
    #[test]
    fn invalid_component_detail_cut_inside_a_multibyte_char() {
        for ch in ['\u{20ac}', '\u{65e5}', '\u{1F600}'] {
            let e: String = std::iter::repeat_n(ch, 2000).collect();
            let DeployError::InvalidComponent(m) = DeployError::invalid_component("", &e) else {
                panic!("not InvalidComponent")
            };
            let total = INVALID_COMPONENT_LEAD.chars().count() + m.chars().count();
            assert_eq!(total, INVALID_COMPONENT_DETAIL_CAP, "{ch:?}: a cut detail fills the cap exactly");
            assert!(m.ends_with('\u{2026}'), "{ch:?}: no ellipsis");
        }
        // Text exactly at the budget is kept whole; one more character is cut.
        let budget = INVALID_COMPONENT_DETAIL_CAP - INVALID_COMPONENT_LEAD.chars().count();
        let fits: String = std::iter::repeat_n('\u{65e5}', budget).collect();
        let DeployError::InvalidComponent(m) = DeployError::invalid_component("", &fits) else {
            panic!("not InvalidComponent")
        };
        assert_eq!(m, fits, "text at the budget must not be cut");
        let over = format!("{fits}x");
        let DeployError::InvalidComponent(m) = DeployError::invalid_component("", &over) else {
            panic!("not InvalidComponent")
        };
        assert!(m.ends_with('\u{2026}') && m.chars().count() == budget, "{m:?}");
    }

    #[test]
    fn call_allowed_exact_and_wildcard() {
        let allowed: std::collections::HashSet<String> =
            ["box:put".to_string(), "*:accept".to_string()].into_iter().collect();
        // Exact hit.
        assert!(call_allowed(&allowed, "box:put"));
        // Wildcard: any object path with the fixed verb name — incl. nested and
        // unbound routes.
        assert!(call_allowed(&allowed, "rooms/tavern:accept"));
        assert!(call_allowed(&allowed, "box:accept"));
        assert!(call_allowed(&allowed, ":accept"));
        // A colon-less target splits as ("", verb) — the same route the unbound
        // ":accept" names — so it matches the pattern, consistent with resolution.
        assert!(call_allowed(&allowed, "accept"));
        // Deny-by-default: a different verb name never matches the pattern.
        assert!(!call_allowed(&allowed, "rooms/tavern:enter"));
        assert!(!call_allowed(&allowed, "box:putx"));
        let empty: std::collections::HashSet<String> = std::collections::HashSet::new();
        assert!(!call_allowed(&empty, "box:accept"));
    }

    #[test]
    fn call_pattern_grammar_is_strict() {
        assert!(is_valid_call_pattern("*:accept"));
        assert!(is_valid_call_pattern("*:onEnter2"));
        // Not patterns / malformed.
        assert!(!is_valid_call_pattern("box:accept"));
        assert!(!is_valid_call_pattern("*:"));
        assert!(!is_valid_call_pattern("*:Accept")); // uppercase start
        assert!(!is_valid_call_pattern("*:a-b")); // separators
        assert!(!is_valid_call_pattern("*:a:b"));
        assert!(!is_valid_call_pattern("*accept"));
        assert!(!is_valid_call_pattern("*"));
        assert!(!is_valid_call_pattern("rooms/*:accept")); // partial-path globs unsupported
    }

    #[test]
    fn is_http_import_matches_the_interface_name_exactly() {
        for yes in ["rest-act:plugin/request", "rest-act:plugin/request@0.1.0", "rest-act:plugin/response@0.2.0"] {
            assert!(is_http_import(yes), "{yes}");
        }
        for no in ["rest-act:plugin/requests@0.1.0", "rest-act:plugin/responsex", "rest-act:plugin/request-log"] {
            assert!(!is_http_import(no), "{no}");
        }
    }

    #[test]
    fn declares_compose_detects_capability() {
        assert!(declares_compose(&["rest-act:plugin/compose@0.1.0".to_string()]));
        assert!(declares_compose(&["rest-act:plugin/host".to_string(), "rest-act:plugin/compose".to_string(),]));
        assert!(!declares_compose(&["rest-act:plugin/host".to_string()]));
        assert!(!declares_compose(&[]));
    }

    #[test]
    fn capset_intersection_narrows() {
        assert!(CapSet::all().compose);
        assert!(CapSet::all().data);
        assert!(CapSet::all().event);
        assert!(CapSet::all().llm);
        let denied = CapSet::all().intersect(CapSet { compose: false, data: false, event: false, llm: false });
        assert!(!denied.compose);
        assert!(!denied.data);
        assert!(!denied.event);
        assert!(!denied.llm);
        assert!(CapSet::all().intersect(CapSet::all()).compose);
        assert!(CapSet::all().intersect(CapSet::all()).data);
        assert!(CapSet::all().intersect(CapSet::all()).event);
        assert!(CapSet::all().intersect(CapSet::all()).llm);
        // A parent that lacks `llm` narrows a child that has it granted — the
        // attenuation E-3 describes, exercised on the new capability (ADR-0095
        // D1 rule 2: "a callee never holds a typed interface its caller's frame
        // lacks").
        let parent_no_llm = CapSet { compose: true, data: true, event: true, llm: false };
        let child_has_llm = CapSet::all();
        assert!(!parent_no_llm.intersect(child_has_llm).llm);
    }

    /// A capability check matches the whole interface name, less any `@version`.
    fn assert_whole_name(check: fn(&[String]) -> bool, name: &str, look_alikes: &[&str]) {
        for version in ["", "@0.1.0"] {
            let yes = format!("rest-act:plugin/{name}{version}");
            assert!(check(std::slice::from_ref(&yes)), "{yes}");
            for other in look_alikes {
                let no = format!("rest-act:plugin/{other}{version}");
                assert!(!check(std::slice::from_ref(&no)), "{no}");
            }
        }
    }

    #[test]
    fn declares_compose_matches_the_whole_name() {
        assert_whole_name(declares_compose, "compose", &["composex"]);
    }

    #[test]
    fn declares_data_matches_the_whole_name() {
        assert_whole_name(declares_data, "object", &["objects", "object-store"]);
    }

    #[test]
    fn declares_event_matches_the_whole_name() {
        assert_whole_name(declares_event, "event", &["events"]);
    }

    #[test]
    fn declares_llm_matches_the_whole_name() {
        assert_whole_name(declares_llm, "llm", &["llms"]);
    }

    #[test]
    fn declares_event_detects_event_import() {
        assert!(declares_event(&["rest-act:plugin/event@0.1.0".to_string()]));
        assert!(!declares_event(&["rest-act:plugin/object@0.1.0".to_string()]));
        assert!(!declares_event(&[]));
    }

    #[test]
    fn declares_llm_detects_llm_import() {
        assert!(declares_llm(&["rest-act:plugin/llm@0.1.0".to_string()]));
        assert!(declares_llm(&["rest-act:plugin/host".to_string(), "rest-act:plugin/llm".to_string(),]));
        assert!(!declares_llm(&["rest-act:plugin/event@0.1.0".to_string()]));
        assert!(!declares_llm(&["rest-act:plugin/object@0.1.0".to_string()]));
        assert!(!declares_llm(&[]));
    }

    #[test]
    fn declares_data_detects_object_import() {
        assert!(declares_data(&["rest-act:plugin/object@0.1.0".to_string()]));
        assert!(!declares_data(&["rest-act:plugin/host@0.1.0".to_string()]));
        assert!(!declares_data(&[]));
    }

    #[test]
    fn addressable_object_path_rejects_reserved_and_malformed() {
        // Addressable object nouns.
        assert!(is_addressable_object_path("things/1"));
        assert!(is_addressable_object_path("a/b/c"));
        assert!(is_addressable_object_path("docs"));
        // Reserved internal namespace + malformed paths (review C1/C2).
        assert!(!is_addressable_object_path(""));
        assert!(!is_addressable_object_path("@shared/vault"));
        assert!(!is_addressable_object_path("@"));
        assert!(!is_addressable_object_path("a//b"));
        assert!(!is_addressable_object_path("a/"));
        assert!(!is_addressable_object_path("/a"));
    }

    #[test]
    fn host_topic_is_the_reserved_at_host_namespace() {
        // ADR-0048: `@host/…` is subscribable-but-unspoofable — it must NEVER
        // also be addressable (that would re-open guest publish).
        assert!(is_host_topic("@host/checkpoint"));
        assert!(!is_addressable_object_path("@host/checkpoint"));
        assert!(!is_host_topic("@host/"));
        assert!(!is_host_topic("@host"));
        assert!(!is_host_topic("host/checkpoint"));
        assert!(!is_host_topic("@shared/vault"));
    }

    #[test]
    fn split_route_splits_on_last_colon() {
        assert_eq!(split_route("demo:run"), ("demo", "run"));
        assert_eq!(split_route("docs/1:wordCount"), ("docs/1", "wordCount"));
        // Unbound (service-root) verb: empty object path.
        assert_eq!(split_route(":bulkImport"), ("", "bulkImport"));
        // No colon → the whole string is the verb on the empty object path.
        assert_eq!(split_route("noColon"), ("", "noColon"));
        // Splits on the LAST colon, so a colon in the object path is preserved.
        assert_eq!(split_route("a:b:c"), ("a:b", "c"));
    }

    #[test]
    fn check_imports_allows_listed_and_rejects_others() {
        // Allow-listed interfaces (our own + the WASI std pulls in), version stripped.
        assert!(check_imports(&[
            "rest-act:plugin/host@0.1.0".to_string(),
            "rest-act:plugin/object@0.1.0".to_string(),
            "wasi:io/streams@0.2.6".to_string(),
            "wasi:cli/environment@0.2.6".to_string(),
        ])
        .is_ok());
        // Authority-granting interfaces are absent from the list → rejected,
        // and the offending id is returned verbatim.
        assert_eq!(check_imports(&["wasi:sockets/tcp@0.2.6".to_string()]), Err("wasi:sockets/tcp@0.2.6".to_string()));
        assert_eq!(
            check_imports(&["wasi:http/outgoing-handler@0.2.6".to_string()]),
            Err("wasi:http/outgoing-handler@0.2.6".to_string())
        );
        assert!(check_imports(&[]).is_ok());
    }

    #[test]
    fn verb_kind_method_token_and_roundtrip() {
        assert_eq!(VerbKind::Function.method(), "GET");
        assert_eq!(VerbKind::Action.method(), "POST");
        assert_eq!(VerbKind::Function.as_str(), "function");
        assert_eq!(VerbKind::Action.as_str(), "action");
        // The persisted form reads back, and nothing else reads as a kind.
        for kind in [VerbKind::Function, VerbKind::Action] {
            assert_eq!(VerbKind::parse(kind.as_str()), Some(kind));
            let stored = serde_json::to_value(kind).expect("serializes");
            assert_eq!(stored, serde_json::json!(kind.as_str()));
            assert_eq!(serde_json::from_value::<VerbKind>(stored).ok(), Some(kind));
        }
        for other in ["whatever", "Function", "ACTION", "", " action", "action\n"] {
            assert_eq!(VerbKind::parse(other), None, "{other:?}");
            let refused = serde_json::from_value::<VerbKind>(serde_json::json!(other)).expect_err("no kind");
            assert_eq!(refused.to_string(), UNKNOWN_KIND);
        }
    }

    #[test]
    fn limits_clamped_to_ceiling() {
        // M1: each field is clamped DOWN to the ceiling; values already under it
        // pass through unchanged.
        let ceiling = Limits { fuel: 1_000, memory_bytes: 2_048, wall_clock_ms: 100 };
        let huge = Limits { fuel: u64::MAX, memory_bytes: usize::MAX, wall_clock_ms: u64::MAX };
        let c = huge.clamped_to(&ceiling);
        assert_eq!(c.fuel, 1_000);
        assert_eq!(c.memory_bytes, 2_048);
        assert_eq!(c.wall_clock_ms, 100);
        let small = Limits { fuel: 10, memory_bytes: 20, wall_clock_ms: 5 };
        let c = small.clamped_to(&ceiling);
        assert_eq!((c.fuel, c.memory_bytes, c.wall_clock_ms), (10, 20, 5));
    }

    #[test]
    fn limits_default_matches_published_budget() {
        // Pins the default invocation budget; a change here is a deliberate
        // protocol/quota decision, not an accident.
        let d = Limits::default();
        assert_eq!(d.fuel, 200_000_000);
        assert_eq!(d.memory_bytes, 32 * 1024 * 1024);
        assert_eq!(d.wall_clock_ms, 2_000);
    }

    #[test]
    fn error_displays_carry_their_detail() {
        // Display impls feed log lines / error chains, so pin that the payloads
        // surface rather than being swallowed.
        assert!(InvokeError::Forbidden("nope".into()).to_string().contains("nope"));
        assert!(InvokeError::Guest { code: "bad".into(), message: "boom".into() }.to_string().contains("boom"));
        assert!(DeployError::DisallowedImport("wasi:sockets/tcp".into()).to_string().contains("wasi:sockets/tcp"));
        assert!(DeployError::UnsupportedLanguage("text/x-ruby".into()).to_string().contains("text/x-ruby"));
    }
}
